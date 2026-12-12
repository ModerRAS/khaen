/**
 * 校准四步（V3）REST 客户端：测量 job（single_point_measure）+ 按组目标曲线 CRUD。
 *
 * 契约（docs/API.md §7，后端已实现并被 daemon 测试锁定；本模块只做形状校验，不编数据）：
 *   GET    /api/calibration/groups?layout=            -> {schema:"khaen-calibration-groups/v1", layout, source, groups:[{id,roles,channels,inherits}], reasons}
 *   POST   /api/calibration/target-curves             -> 201 曲线详情（同内容幂等 200）
 *   GET    /api/calibration/target-curves             -> {schema:"khaen-calibration-target-curves/v1", project,total,limit,offset,curves,reasons}
 *   GET    /api/calibration/target-curves/{id}        -> 曲线详情（含 layout_current / group_channels）
 *   PUT    /api/calibration/target-curves/{id}        -> 语义 = 新版本（新 id + 旧条目 superseded_by）
 *   DELETE /api/calibration/target-curves/{id}        -> 204
 *   POST   /api/calibration/jobs {kind:"single_point_measure",inputs:{audible,...}} -> 202
 *   GET    /api/calibration/jobs/{id}                 -> 复用旧 job 解析器（kind/steps/artifacts 原样接收）
 *   GET    /api/calibration/jobs/{id}/artifacts/report.json -> 测量报告（captures[] 含通道/WAV/sha256）
 *
 * 纪律：
 * - 组只能来自 GET /groups（前端不硬编码组）；派生不出时 source="unavailable" + reasons 原样展示。
 * - 语义错误（400 E_TARGET_CURVE_INVALID）的 details.reason/field/detail 原样保留，交给页面展示。
 * - 测量 job 的进度/阶段/产物完全来自后端；缺失字段为 null，不补 0、不造假进度。
 * - 写请求走共享 ApiClient（自动带 X-KHAEN-CSRF，缺省 client 参数不允许，见 api-write-client-guard 的单测）。
 */
import { ApiClient, ApiError } from './client.ts'
import {
  createCalibrationApi,
  parseCreateJobResponse,
  parseJobResponse,
  type CalibrationArtifactDownload,
  type CalibrationCreateJobResult,
  type CalibrationJob,
  type CalibrationJobResponse,
  type CalibrationJobStatus
} from './calibration.ts'

/** 组派生 schema。 */
export const CALIB_V3_GROUPS_SCHEMA = 'khaen-calibration-groups/v1'
/** 曲线列表 schema。 */
export const CALIB_V3_CURVES_SCHEMA = 'khaen-calibration-target-curves/v1'
/** 单条曲线 schema。 */
export const CALIB_V3_CURVE_SCHEMA = 'khaen-calibration-target-curve/v1'
/** measure-only job kind。 */
export const CALIB_V3_MEASURE_JOB_KIND = 'single_point_measure'
/** 测量报告 schema。 */
export const CALIB_V3_MEASURE_REPORT_SCHEMA = 'khaen-calibration-measure-report/v1'
/** 后端曲线语义错误码（details.reason 原样展示）。 */
export const E_TARGET_CURVE_INVALID = 'E_TARGET_CURVE_INVALID'
/** 曲线读/写请求超时（毫秒）。 */
export const CALIB_V3_TIMEOUT_MS = 12000
/** 测量 job 轮询间隔（毫秒）。 */
export const CALIB_V3_JOB_POLL_INTERVAL_MS = 1000

/* ------------------------------------------------------------------ 组 */

export interface CalibV3Group {
  /** 组 id（后端派生，例如 all/front/surround/height/sub/custom）。 */
  id: string
  /** 该组包含的 canonical 角色。 */
  roles: string[]
  /** 该组的 DAC 通道。 */
  channels: number[]
  /** 继承来源；all 为 null。 */
  inherits: string | null
}

export interface CalibV3GroupsResponse {
  schema: typeof CALIB_V3_GROUPS_SCHEMA
  /** 布局标签（G.S.H）；派生不出来为 null。 */
  layout: string | null
  /** "audio_profile" 或 "unavailable"（其它值原样透传，不猜）。 */
  source: string
  groups: CalibV3Group[]
  /** 后端原因（键 = JSON 路径），原样展示。 */
  reasons: Record<string, string>
}

/* ------------------------------------------------------------------ 曲线 */

export interface CalibV3CurvePoint {
  hz: number
  db: number
}

export interface CalibV3Curtains {
  lo_hz: number
  hi_hz: number
}

export interface CalibV3Coverage {
  min_hz: number | null
  max_hz: number | null
  covers_20_20k: boolean | null
  at_20hz: number | null
  at_20khz: number | null
}

export interface CalibV3Boost {
  computed_db: number | null
  warning: boolean | null
}

/** 列表里的曲线摘要（daemon curve_summary_map）。 */
export interface CalibV3CurveSummary {
  id: string
  sha256: string
  created_at: string
  updated_at: string
  superseded_by: string | null
  layout: string
  group: string
  name: string | null
  note: string | null
  point_count: number
  interpolation: string
  edge_policy: string
  normalization: string
  max_boost_db: number
  curtains: CalibV3Curtains | null
  coverage: CalibV3Coverage
  boost: CalibV3Boost
  points_sha256: string
  family: string
  source: string
  base_id: string | null
}

/** 单条曲线详情（在摘要上增加 points 与当前布局核对）。 */
export interface CalibV3CurveDetail extends CalibV3CurveSummary {
  project: string
  layout_current: string | null
  layout_matches_current: boolean | null
  group_channels: number[] | null
  points: CalibV3CurvePoint[]
  normalization_offset_db: number
  reference_gain_db: number
  applied_offset_db: number
  reasons: Record<string, string>
}

export interface CalibV3CurvesResponse {
  schema: typeof CALIB_V3_CURVES_SCHEMA
  project: string
  total: number
  limit: number
  offset: number
  curves: CalibV3CurveSummary[]
  reasons: Record<string, string>
}

/** 写曲线请求（与 daemon CurveRequest 对应；未给的可选字段由 daemon 用默认值）。 */
export interface CalibV3CurveWriteRequest {
  project?: string
  layout?: string
  group: string
  points: CalibV3CurvePoint[]
  interpolation?: string
  edge_policy?: string
  normalization?: string
  reference_gain_db?: number
  curtains?: CalibV3Curtains | null
  max_boost_db?: number
  name?: string
  note?: string
  base_id?: string
}

/** 后端拒绝曲线时原样展示的字段（E_TARGET_CURVE_INVALID）。 */
export interface CalibV3CurveRejection {
  status: number
  code: string
  reason: string | null
  field: string | null
  detail: string | null
  message: string
}

/* --------------------------------------------------------------- 测量 job */

export interface CalibV3MeasureInputs {
  /** 必须显式 true：真实测量会出声，daemon 拒绝静默请求。 */
  audible: true
  project?: string
  channels?: number[]
  level_dbfs?: number
  sample_rate_hz?: number
}

export interface CalibV3MeasureJobRequest {
  kind: typeof CALIB_V3_MEASURE_JOB_KIND
  inputs: CalibV3MeasureInputs
}

/** report.json 里的一条采集记录（daemon 逐字节重算 sha256 后写入）。 */
export interface CalibV3MeasureCapture {
  channel: number | null
  sample_rate_hz: number | null
  channels: number | null
  frames: number | null
  recorded_unix: number | null
  bytes: number
  sha256: string
  artifact: string
}

export interface CalibV3MeasureReport {
  schema: string
  job_id: string
  kind: string
  project: string
  project_dir: string | null
  measurement_dir: string | null
  tool: string | null
  tool_version: string | null
  frames: number | null
  total_bytes: number | null
  points: number | null
  captures: CalibV3MeasureCapture[]
  verdict: string | null
  applied: boolean
}

/* --------------------------------------------------------------- 解析辅助 */

function invalid(endpoint: string, detail: string): ApiError {
  return new ApiError({ status: 200, code: 'invalid_response', message: 'unexpected response from ' + endpoint + ': ' + detail })
}

function asRecord(value: unknown, endpoint: string, path: string): Record<string, unknown> {
  if (typeof value !== 'object' || value === null || Array.isArray(value)) {
    throw invalid(endpoint, path + ' must be a JSON object')
  }
  return value as Record<string, unknown>
}

function readString(record: Record<string, unknown>, field: string, endpoint: string, path: string): string | null {
  const value = record[field]
  if (value === null || value === undefined) return null
  if (typeof value !== 'string') throw invalid(endpoint, path + '.' + field + ' must be a string or null')
  return value
}

function requireString(record: Record<string, unknown>, field: string, endpoint: string, path: string): string {
  const value = readString(record, field, endpoint, path)
  if (value === null || value.length === 0) throw invalid(endpoint, path + '.' + field + ' must be a non-empty string')
  return value
}

function readNumber(record: Record<string, unknown>, field: string, endpoint: string, path: string): number | null {
  const value = record[field]
  if (value === null || value === undefined) return null
  if (typeof value !== 'number' || !Number.isFinite(value)) throw invalid(endpoint, path + '.' + field + ' must be a finite number or null')
  return value
}

function requireNumber(record: Record<string, unknown>, field: string, endpoint: string, path: string): number {
  const value = readNumber(record, field, endpoint, path)
  if (value === null) throw invalid(endpoint, path + '.' + field + ' must be a finite number')
  return value
}

function readBoolean(record: Record<string, unknown>, field: string, endpoint: string, path: string): boolean | null {
  const value = record[field]
  if (value === null || value === undefined) return null
  if (typeof value !== 'boolean') throw invalid(endpoint, path + '.' + field + ' must be a boolean or null')
  return value
}

function readNumberArray(record: Record<string, unknown>, field: string, endpoint: string, path: string): number[] {
  const value = record[field]
  if (value === null || value === undefined) return []
  if (!Array.isArray(value)) throw invalid(endpoint, path + '.' + field + ' must be an array of numbers')
  return value.map((item, index) => {
    if (typeof item !== 'number' || !Number.isFinite(item)) throw invalid(endpoint, path + '.' + field + '[' + index + '] must be a finite number')
    return item
  })
}

function readNullableNumberArray(record: Record<string, unknown>, field: string, endpoint: string, path: string): number[] | null {
  const value = record[field]
  if (value === null || value === undefined) return null
  return readNumberArray(record, field, endpoint, path)
}

function readStringArray(record: Record<string, unknown>, field: string, endpoint: string, path: string): string[] {
  const value = record[field]
  if (value === null || value === undefined) return []
  if (!Array.isArray(value)) throw invalid(endpoint, path + '.' + field + ' must be an array of strings')
  return value.map((item, index) => {
    if (typeof item !== 'string') throw invalid(endpoint, path + '.' + field + '[' + index + '] must be a string')
    return item
  })
}

function parseReasons(value: unknown, endpoint: string): Record<string, string> {
  if (value === null || value === undefined) return {}
  const record = asRecord(value, endpoint, 'reasons')
  const reasons: Record<string, string> = {}
  for (const [key, item] of Object.entries(record)) {
    if (typeof item === 'string') reasons[key] = item
  }
  return reasons
}

function parseCurtains(value: unknown, endpoint: string, path: string): CalibV3Curtains | null {
  if (value === null || value === undefined) return null
  const record = asRecord(value, endpoint, path)
  return { lo_hz: requireNumber(record, 'lo_hz', endpoint, path), hi_hz: requireNumber(record, 'hi_hz', endpoint, path) }
}

function parseCoverage(value: unknown, endpoint: string, path: string): CalibV3Coverage {
  const record = asRecord(value, endpoint, path)
  return {
    min_hz: readNumber(record, 'min_hz', endpoint, path),
    max_hz: readNumber(record, 'max_hz', endpoint, path),
    covers_20_20k: readBoolean(record, 'covers_20_20k', endpoint, path),
    at_20hz: readNumber(record, 'at_20hz', endpoint, path),
    at_20khz: readNumber(record, 'at_20khz', endpoint, path)
  }
}

function parseBoost(value: unknown, endpoint: string, path: string): CalibV3Boost {
  const record = asRecord(value, endpoint, path)
  return { computed_db: readNumber(record, 'computed_db', endpoint, path), warning: readBoolean(record, 'warning', endpoint, path) }
}

function parseCurvePoint(value: unknown, endpoint: string, path: string): CalibV3CurvePoint {
  const record = asRecord(value, endpoint, path)
  return { hz: requireNumber(record, 'hz', endpoint, path), db: requireNumber(record, 'db', endpoint, path) }
}

function parseCurveSummary(value: unknown, endpoint: string, path: string): CalibV3CurveSummary {
  const record = asRecord(value, endpoint, path)
  return {
    id: requireString(record, 'id', endpoint, path),
    sha256: requireString(record, 'sha256', endpoint, path),
    created_at: requireString(record, 'created_at', endpoint, path),
    updated_at: requireString(record, 'updated_at', endpoint, path),
    superseded_by: readString(record, 'superseded_by', endpoint, path),
    layout: requireString(record, 'layout', endpoint, path),
    group: requireString(record, 'group', endpoint, path),
    name: readString(record, 'name', endpoint, path),
    note: readString(record, 'note', endpoint, path),
    point_count: requireNumber(record, 'point_count', endpoint, path),
    interpolation: requireString(record, 'interpolation', endpoint, path),
    edge_policy: requireString(record, 'edge_policy', endpoint, path),
    normalization: requireString(record, 'normalization', endpoint, path),
    max_boost_db: requireNumber(record, 'max_boost_db', endpoint, path),
    curtains: parseCurtains(record.curtains, endpoint, path + '.curtains'),
    coverage: parseCoverage(record.coverage, endpoint, path + '.coverage'),
    boost: parseBoost(record.boost, endpoint, path + '.boost'),
    points_sha256: requireString(record, 'points_sha256', endpoint, path),
    family: requireString(record, 'family', endpoint, path),
    source: requireString(record, 'source', endpoint, path),
    base_id: readString(record, 'base_id', endpoint, path)
  }
}

/** 解析组派生响应（GET /api/calibration/groups）。 */
export function parseGroupsResponse(body: unknown): CalibV3GroupsResponse {
  const endpoint = '/api/calibration/groups'
  const root = asRecord(body, endpoint, 'body')
  if (root.schema !== CALIB_V3_GROUPS_SCHEMA) {
    throw invalid(endpoint, 'schema must be "' + CALIB_V3_GROUPS_SCHEMA + '"')
  }
  const groupsRaw = root.groups
  if (!Array.isArray(groupsRaw)) throw invalid(endpoint, 'groups must be an array')
  return {
    schema: CALIB_V3_GROUPS_SCHEMA,
    layout: readString(root, 'layout', endpoint, 'body'),
    source: requireString(root, 'source', endpoint, 'body'),
    groups: groupsRaw.map((item, index) => {
      const path = 'groups[' + index + ']'
      const record = asRecord(item, endpoint, path)
      if (!Array.isArray(record.roles)) throw invalid(endpoint, path + '.roles must be an array')
      if (!Array.isArray(record.channels)) throw invalid(endpoint, path + '.channels must be an array')
      return {
        id: requireString(record, 'id', endpoint, path),
        roles: readStringArray(record, 'roles', endpoint, path),
        channels: readNumberArray(record, 'channels', endpoint, path),
        inherits: readString(record, 'inherits', endpoint, path)
      }
    }),
    reasons: parseReasons(root.reasons, endpoint)
  }
}

/** 解析单条曲线详情（POST/PUT/GET detail 共用）。 */
export function parseCurveDetail(body: unknown): CalibV3CurveDetail {
  const endpoint = '/api/calibration/target-curves'
  const record = asRecord(body, endpoint, 'body')
  if (record.schema !== CALIB_V3_CURVE_SCHEMA) throw invalid(endpoint, 'schema must be "' + CALIB_V3_CURVE_SCHEMA + '"')
  const summary = parseCurveSummary(record, endpoint, 'curve')
  const pointsRaw = record.points
  if (!Array.isArray(pointsRaw)) throw invalid(endpoint, 'curve.points must be an array')
  return {
    ...summary,
    project: requireString(record, 'project', endpoint, 'curve'),
    layout_current: readString(record, 'layout_current', endpoint, 'curve'),
    layout_matches_current: readBoolean(record, 'layout_matches_current', endpoint, 'curve'),
    group_channels: readNullableNumberArray(record, 'group_channels', endpoint, 'curve'),
    points: pointsRaw.map((item, index) => parseCurvePoint(item, endpoint, 'curve.points[' + index + ']')),
    normalization_offset_db: requireNumber(record, 'normalization_offset_db', endpoint, 'curve'),
    reference_gain_db: requireNumber(record, 'reference_gain_db', endpoint, 'curve'),
    applied_offset_db: requireNumber(record, 'applied_offset_db', endpoint, 'curve'),
    reasons: parseReasons(record.reasons, endpoint)
  }
}

/** 解析曲线列表（GET /api/calibration/target-curves）。 */
export function parseCurvesResponse(body: unknown): CalibV3CurvesResponse {
  const endpoint = '/api/calibration/target-curves'
  const root = asRecord(body, endpoint, 'body')
  if (root.schema !== CALIB_V3_CURVES_SCHEMA) throw invalid(endpoint, 'schema must be "' + CALIB_V3_CURVES_SCHEMA + '"')
  const curvesRaw = root.curves
  if (!Array.isArray(curvesRaw)) throw invalid(endpoint, 'curves must be an array')
  return {
    schema: CALIB_V3_CURVES_SCHEMA,
    project: requireString(root, 'project', endpoint, 'body'),
    total: requireNumber(root, 'total', endpoint, 'body'),
    limit: requireNumber(root, 'limit', endpoint, 'body'),
    offset: requireNumber(root, 'offset', endpoint, 'body'),
    curves: curvesRaw.map((item, index) => parseCurveSummary(item, endpoint, 'curves[' + index + ']')),
    reasons: parseReasons(root.reasons, endpoint)
  }
}

/** 解析测量报告 report.json（job 产物；captures 是页面摘要的唯一来源）。 */
export function parseMeasureReport(body: unknown): CalibV3MeasureReport {
  const endpoint = 'report.json'
  const root = asRecord(body, endpoint, 'body')
  const capturesRaw = root.captures
  if (!Array.isArray(capturesRaw)) throw invalid(endpoint, 'captures must be an array')
  return {
    schema: requireString(root, 'schema', endpoint, 'body'),
    job_id: requireString(root, 'job_id', endpoint, 'body'),
    kind: requireString(root, 'kind', endpoint, 'body'),
    project: requireString(root, 'project', endpoint, 'body'),
    project_dir: readString(root, 'project_dir', endpoint, 'body'),
    measurement_dir: readString(root, 'measurement_dir', endpoint, 'body'),
    tool: readString(root, 'tool', endpoint, 'body'),
    tool_version: readString(root, 'tool_version', endpoint, 'body'),
    frames: readNumber(root, 'frames', endpoint, 'body'),
    total_bytes: readNumber(root, 'total_bytes', endpoint, 'body'),
    points: readNumber(root, 'points', endpoint, 'body'),
    captures: capturesRaw.map((item, index) => {
      const record = asRecord(item, endpoint, 'captures[' + index + ']')
      return {
        channel: readNumber(record, 'channel', endpoint, 'captures[' + index + ']'),
        sample_rate_hz: readNumber(record, 'sample_rate_hz', endpoint, 'captures[' + index + ']'),
        channels: readNumber(record, 'channels', endpoint, 'captures[' + index + ']'),
        frames: readNumber(record, 'frames', endpoint, 'captures[' + index + ']'),
        recorded_unix: readNumber(record, 'recorded_unix', endpoint, 'captures[' + index + ']'),
        bytes: requireNumber(record, 'bytes', endpoint, 'captures[' + index + ']'),
        sha256: requireString(record, 'sha256', endpoint, 'captures[' + index + ']'),
        artifact: requireString(record, 'artifact', endpoint, 'captures[' + index + ']')
      }
    }),
    verdict: readString(root, 'verdict', endpoint, 'body'),
    applied: readBoolean(root, 'applied', endpoint, 'body') ?? false
  }
}

/* --------------------------------------------------------------- 错误字段 */

function detailString(details: Record<string, unknown>, key: string): string | null {
  const value = details[key]
  return typeof value === 'string' && value.length > 0 ? value : null
}

/**
 * 取出后端 E_TARGET_CURVE_INVALID 的原始 details.reason/field/detail。
 * 返回 null = 不是曲线语义拒绝（页面按普通 API 错误展示）。
 */
export function curveRejection(error: unknown): CalibV3CurveRejection | null {
  if (!(error instanceof ApiError) || error.code !== E_TARGET_CURVE_INVALID) return null
  const details =
    typeof error.details === 'object' && error.details !== null && !Array.isArray(error.details)
      ? (error.details as Record<string, unknown>)
      : {}
  return {
    status: error.status,
    code: error.code,
    reason: detailString(details, 'reason'),
    field: detailString(details, 'field'),
    detail: detailString(details, 'detail'),
    message: error.message
  }
}

/* --------------------------------------------------------------- 端点封装 */

export interface CalibV3RequestOptions {
  signal?: AbortSignal
}

export interface CalibV3ListCurvesParams {
  project?: string
  group?: string
  includeSuperseded?: boolean
  limit?: number
  offset?: number
}

export interface CalibV3Api {
  getGroups(options?: CalibV3RequestOptions): Promise<CalibV3GroupsResponse>
  listCurves(params?: CalibV3ListCurvesParams, options?: CalibV3RequestOptions): Promise<CalibV3CurvesResponse>
  getCurve(id: string, params?: { project?: string }, options?: CalibV3RequestOptions): Promise<CalibV3CurveDetail>
  createCurve(request: CalibV3CurveWriteRequest, options?: CalibV3RequestOptions): Promise<CalibV3CurveDetail>
  updateCurve(id: string, request: CalibV3CurveWriteRequest, options?: CalibV3RequestOptions): Promise<CalibV3CurveDetail>
  deleteCurve(id: string, params?: { project?: string }, options?: CalibV3RequestOptions): Promise<void>
  createMeasureJob(request: CalibV3MeasureJobRequest, options?: CalibV3RequestOptions): Promise<CalibrationCreateJobResult>
  getJob(jobId: string, options?: CalibV3RequestOptions): Promise<CalibrationJobResponse>
  getMeasureJob(jobId: string, options?: CalibV3RequestOptions): Promise<CalibrationJob>
  cancelJob(jobId: string, options?: CalibV3RequestOptions): Promise<{ job_id: string | null; status: CalibrationJobStatus | null }>
  downloadArtifact(jobId: string, name: string, options?: CalibV3RequestOptions): Promise<CalibrationArtifactDownload>
}

function curvePath(id: string): string {
  return '/api/calibration/target-curves/' + encodeURIComponent(id)
}

/** 用共享 ApiClient 构造 V3 API（单测注入 fetchImpl/baseUrl 即可脱离网络）。 */
export function createCalibV3Api(client: ApiClient): CalibV3Api {
  // job 的通用读/取消/产物下载与既有端点同形：直接复用旧 API 的解析器，避免两套 job 解析漂移。
  const jobs = createCalibrationApi(client)
  return {
    async getGroups(options = {}) {
      const body = await client.get<unknown>('/api/calibration/groups', {
        timeoutMs: CALIB_V3_TIMEOUT_MS,
        ...(options.signal ? { signal: options.signal } : {})
      })
      return parseGroupsResponse(body)
    },

    async listCurves(params = {}, options = {}) {
      const body = await client.get<unknown>('/api/calibration/target-curves', {
        timeoutMs: CALIB_V3_TIMEOUT_MS,
        query: {
          project: params.project,
          group: params.group,
          include_superseded: params.includeSuperseded === true ? 'true' : params.includeSuperseded === false ? 'false' : undefined,
          limit: params.limit,
          offset: params.offset
        },
        ...(options.signal ? { signal: options.signal } : {})
      })
      return parseCurvesResponse(body)
    },

    async getCurve(id, params = {}, options = {}) {
      const body = await client.get<unknown>(curvePath(id), {
        timeoutMs: CALIB_V3_TIMEOUT_MS,
        query: { project: params.project },
        ...(options.signal ? { signal: options.signal } : {})
      })
      return parseCurveDetail(body)
    },

    async createCurve(request, options = {}) {
      const body = await client.post<unknown>('/api/calibration/target-curves', request, {
        timeoutMs: CALIB_V3_TIMEOUT_MS,
        ...(options.signal ? { signal: options.signal } : {})
      })
      return parseCurveDetail(body)
    },

    async updateCurve(id, request, options = {}) {
      const body = await client.put<unknown>(curvePath(id), request, {
        timeoutMs: CALIB_V3_TIMEOUT_MS,
        ...(options.signal ? { signal: options.signal } : {})
      })
      return parseCurveDetail(body)
    },

    async deleteCurve(id, params = {}, options = {}) {
      await client.delete<unknown>(curvePath(id), {
        timeoutMs: CALIB_V3_TIMEOUT_MS,
        query: { project: params.project },
        ...(options.signal ? { signal: options.signal } : {})
      })
    },

    async createMeasureJob(request, options = {}) {
      const body = await client.post<unknown>('/api/calibration/jobs', request, {
        timeoutMs: CALIB_V3_TIMEOUT_MS,
        ...(options.signal ? { signal: options.signal } : {})
      })
      return parseCreateJobResponse(body)
    },

    async getJob(jobId, options = {}) {
      const body = await client.get<unknown>('/api/calibration/jobs/' + encodeURIComponent(jobId), {
        timeoutMs: CALIB_V3_TIMEOUT_MS,
        ...(options.signal ? { signal: options.signal } : {})
      })
      return parseJobResponse(body)
    },

    async getMeasureJob(jobId, options = {}) {
      const response = await this.getJob(jobId, options)
      return response.job
    },

    async cancelJob(jobId, options = {}) {
      return await jobs.cancelJob(jobId, options)
    },

    async downloadArtifact(jobId, name, options = {}) {
      return await jobs.downloadArtifact(jobId, name, options)
    }
  }
}

/** 测量 job 是否在跑（轮询继续条件）。 */
export function isMeasureJobActive(status: CalibrationJobStatus | null | undefined): boolean {
  return status === 'queued' || status === 'running'
}

/** 从 job 产物列表里找 report.json（缺失返回 null，不猜路径）。 */
export function findReportArtifact(job: CalibrationJob): { name: string; bytes: number | null; sha256: string | null } | null {
  const found = job.artifacts.find((artifact) => artifact.name === 'report.json')
  if (found === undefined) return null
  return { name: found.name, bytes: found.bytes, sha256: found.sha256 }
}
