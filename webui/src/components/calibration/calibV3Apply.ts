/**
 * 校准第 4 步「合并应用（POST /api/model/calibration）」与 raw apply 的纯逻辑（T401）。
 *
 * 为什么单独一层：
 *  - 合并回执要把 daemon 原文映射成页面能展示的事实（版本 / 图号 / 模态频带 / 路由格子），
 *    并 fail-closed 地拒绝非 `mode:"merged"` 的响应；
 *  - raw apply 会覆盖设计路由/低音管理，二次确认文案必须写清后果；
 *  - 新增稳定错误码 → 可读文案键的映射集中在这里，页面原样展示 code/message 之外再给人话。
 *
 * 纯函数，无 Vue / DOM 依赖；node 单测可直接覆盖（tests/calib-v3-apply-merged.test.ts）。
 */
import { ApiError } from '../../api/client.ts'
import type { ConfirmPrompt, ConfirmTranslate } from '../common/confirmGate.ts'
import type {
  CalibV3MergedApplied,
  CalibV3MergedAppliedCalibration,
  CalibV3MergedApplyReceipt,
  CalibV3MergedArtifact,
  CalibV3MergedCalibrationLane,
  CalibV3MergedModalEq,
  CalibV3MergedModelBefore,
  CalibV3MergedModelRouting,
  CalibV3MergedSource
} from '../../api/calibV3.ts'

/* ------------------------------------------------------------ 稳定错误码 */

/** 产物/求解指纹与当前 model 的候选指纹都不符（409；不写）。 */
export const E_CALIBRATION_FINGERPRINT_MISMATCH = 'calibration_fingerprint_mismatch'
/** 产物/求解采样率与运行期不符，或运行期采样率未知（409；不写）。 */
export const E_CALIBRATION_SAMPLE_RATE_MISMATCH = 'calibration_sample_rate_mismatch'
/** 产物引用的 DAC 序号超出当前 lane 数（409；不写）。 */
export const E_CALIBRATION_DAC_OUT_OF_RANGE = 'calibration_dac_out_of_range'
/** job 记着工程，但 projects/<id>/solution/solution.json 读不到（409；不写）。 */
export const E_CALIBRATION_SOLUTION_MISSING = 'calibration_solution_missing'
/** 该 job 不是 calibration_solve（或没有 solve 摘要）（409；不写）。 */
export const E_CALIBRATION_JOB_NOT_SOLVE = 'calibration_job_not_solve'
/** job 还没成功（409；不写）。 */
export const E_JOB_NOT_SUCCEEDED = 'job_not_succeeded'
/** 预检说会合并、apply 回执说没合并（409；model 已写、图已换；用同一 job 重试）。 */
export const E_CALIBRATION_MERGE_MISMATCH = 'calibration_merge_mismatch'
/** 产物通过解析但编译判据判定不会合并（409；防御性）。 */
export const E_CALIBRATION_ARTIFACT_NOT_MERGEABLE = 'calibration_artifact_not_mergeable'
/** job 不存在（404）。 */
export const E_JOB_NOT_FOUND = 'job_not_found'
/** 请求体形状/字段非法（400）。 */
export const E_BAD_REQUEST = 'bad_request'
/** 产物 JSON 解析或字段校验失败（400/413/422）。 */
export const E_INVALID_CALIBRATION = 'invalid_calibration'
/** 拿不到运行期格式（503；与写路径同一份判据）。 */
export const E_DEVICE_OFFLINE = 'device_offline'

/**
 * 稳定错误码 → i18n 文案键（两份语言都有）。
 * 键值写成字面量：i18n:check 会校验这些键在 zh-CN / en-US 都存在。
 * 未知码返回 null：页面仍原样展示 code + message，不吞成「未知错误」。
 */
export const APPLY_ERROR_TEXT_KEYS: Readonly<Record<string, string>> = {
  [E_CALIBRATION_FINGERPRINT_MISMATCH]: 'calibV3.step4.errorText.calibration_fingerprint_mismatch',
  [E_CALIBRATION_SAMPLE_RATE_MISMATCH]: 'calibV3.step4.errorText.calibration_sample_rate_mismatch',
  [E_CALIBRATION_DAC_OUT_OF_RANGE]: 'calibV3.step4.errorText.calibration_dac_out_of_range',
  [E_CALIBRATION_SOLUTION_MISSING]: 'calibV3.step4.errorText.calibration_solution_missing',
  [E_CALIBRATION_JOB_NOT_SOLVE]: 'calibV3.step4.errorText.calibration_job_not_solve',
  [E_JOB_NOT_SUCCEEDED]: 'calibV3.step4.errorText.job_not_succeeded',
  [E_CALIBRATION_MERGE_MISMATCH]: 'calibV3.step4.errorText.calibration_merge_mismatch',
  [E_CALIBRATION_ARTIFACT_NOT_MERGEABLE]: 'calibV3.step4.errorText.calibration_artifact_not_mergeable',
  [E_JOB_NOT_FOUND]: 'calibV3.step4.errorText.job_not_found',
  [E_BAD_REQUEST]: 'calibV3.step4.errorText.bad_request',
  [E_INVALID_CALIBRATION]: 'calibV3.step4.errorText.invalid_calibration',
  [E_DEVICE_OFFLINE]: 'calibV3.step4.errorText.device_offline',
  calibration_solution_unreadable: 'calibV3.step4.errorText.calibration_solution_unreadable',
  calibration_solution_schema: 'calibV3.step4.errorText.calibration_solution_schema',
  calibration_solution_channels: 'calibV3.step4.errorText.calibration_solution_channels',
  calibration_solution_dac: 'calibV3.step4.errorText.calibration_solution_dac',
  calibration_solution_dac_out_of_range: 'calibV3.step4.errorText.calibration_solution_dac_out_of_range',
  calibration_solution_peq: 'calibV3.step4.errorText.calibration_solution_peq',
  calibration_solution_band: 'calibV3.step4.errorText.calibration_solution_band',
  calibration_solution_sample_rate: 'calibV3.step4.errorText.calibration_solution_sample_rate',
  calibration_solution_empty: 'calibV3.step4.errorText.calibration_solution_empty'
}

/** 稳定错误码 → 可读文案键；未知码返回 null（页面仍原样展示 code/message）。 */
export function applyErrorTextKey(code: string | null | undefined): string | null {
  if (typeof code !== 'string' || code.length === 0) return null
  return APPLY_ERROR_TEXT_KEYS[code] ?? null
}

/** 需要额外提示「用同一 job 重试」的错误码（calibration_merge_mismatch）。 */
export function applyRetryHintKey(code: string | null | undefined): string | null {
  if (code === E_CALIBRATION_MERGE_MISMATCH) return 'calibV3.step4.retrySameJobHint'
  return null
}

/* ------------------------------------------------------------ 确认文案构造 */

/** raw apply（会覆盖路由/低音管理）的二次确认文案：写清 identity 路由覆盖与低音管理丢失。 */
export function applyRawConfirm(t: ConfirmTranslate): ConfirmPrompt {
  return {
    title: t('calibV3.step4.confirmRaw.title'),
    message: t('calibV3.step4.confirmRaw.message'),
    ok: t('calibV3.step4.confirmRaw.ok')
  }
}

/** 回滚（会换方案/版本）的二次确认文案。 */
export function applyRollbackConfirm(t: ConfirmTranslate): ConfirmPrompt {
  return {
    title: t('calibV3.step4.confirmRollback.title'),
    message: t('calibV3.step4.confirmRollback.message'),
    ok: t('calibV3.step4.confirmRollback.ok')
  }
}

/* ------------------------------------------------------------ 合并回执解析 */

function invalid(detail: string): ApiError {
  return new ApiError({
    status: 200,
    code: 'invalid_response',
    message: 'unexpected response from the merged calibration apply: ' + detail
  })
}

function asRecord(value: unknown, path: string): Record<string, unknown> {
  if (typeof value !== 'object' || value === null || Array.isArray(value)) {
    throw invalid(path + ' must be a JSON object')
  }
  return value as Record<string, unknown>
}

function optionalRecord(value: unknown, path: string): Record<string, unknown> | null {
  if (value === null || value === undefined) return null
  return asRecord(value, path)
}

function readString(record: Record<string, unknown>, field: string, path: string): string | null {
  const value = record[field]
  if (value === null || value === undefined) return null
  if (typeof value !== 'string') throw invalid(path + '.' + field + ' must be a string or null')
  return value
}

function requireString(record: Record<string, unknown>, field: string, path: string): string {
  const value = readString(record, field, path)
  if (value === null || value.length === 0) throw invalid(path + '.' + field + ' must be a non-empty string')
  return value
}

function readNumber(record: Record<string, unknown>, field: string, path: string): number | null {
  const value = record[field]
  if (value === null || value === undefined) return null
  if (typeof value !== 'number' || !Number.isFinite(value)) throw invalid(path + '.' + field + ' must be a finite number or null')
  return value
}

function requireNumber(record: Record<string, unknown>, field: string, path: string): number {
  const value = readNumber(record, field, path)
  if (value === null) throw invalid(path + '.' + field + ' must be a finite number')
  return value
}

function requireBoolean(record: Record<string, unknown>, field: string, path: string): boolean {
  const value = record[field]
  if (typeof value !== 'boolean') throw invalid(path + '.' + field + ' must be a boolean')
  return value
}

function readBoolean(record: Record<string, unknown>, field: string, path: string): boolean | null {
  const value = record[field]
  if (value === null || value === undefined) return null
  if (typeof value !== 'boolean') throw invalid(path + '.' + field + ' must be a boolean or null')
  return value
}

function readApplyAt(record: Record<string, unknown>, field: string, path: string): string | number | null {
  const value = record[field]
  if (value === null || value === undefined) return null
  if (typeof value === 'string') return value
  if (typeof value === 'number' && Number.isFinite(value)) return value
  throw invalid(path + '.' + field + ' must be a string, a finite number or null')
}

function readNumberArray(record: Record<string, unknown>, field: string, path: string): number[] | null {
  const value = record[field]
  if (value === null || value === undefined) return null
  if (!Array.isArray(value)) throw invalid(path + '.' + field + ' must be an array of numbers')
  return value.map((item, index) => {
    if (typeof item !== 'number' || !Number.isFinite(item)) {
      throw invalid(path + '.' + field + '[' + index + '] must be a finite number')
    }
    return item
  })
}

function parseCalibrationLane(value: unknown, index: number): CalibV3MergedCalibrationLane {
  const path = 'applied.calibration.lanes[' + index + ']'
  const record = asRecord(value, path)
  return {
    index: requireNumber(record, 'index', path),
    channel: readString(record, 'channel', path),
    bands: requireNumber(record, 'bands', path)
  }
}

function parseCalibration(value: unknown): CalibV3MergedAppliedCalibration | null {
  const record = optionalRecord(value, 'applied.calibration')
  if (record === null) return null
  const lanesRaw = record.lanes
  if (lanesRaw !== undefined && lanesRaw !== null && !Array.isArray(lanesRaw)) {
    throw invalid('applied.calibration.lanes must be an array')
  }
  const installRecord = optionalRecord(record.artifact_install, 'applied.calibration.artifact_install')
  return {
    used: requireBoolean(record, 'used', 'applied.calibration'),
    session_id: readString(record, 'session_id', 'applied.calibration'),
    config_fingerprint: readString(record, 'config_fingerprint', 'applied.calibration'),
    modal_bands: readNumber(record, 'modal_bands', 'applied.calibration'),
    lanes: Array.isArray(lanesRaw) ? lanesRaw.map((item, index) => parseCalibrationLane(item, index)) : [],
    artifact_install: installRecord === null
      ? null
      : {
          sha256: readString(installRecord, 'sha256', 'applied.calibration.artifact_install'),
          persisted: readBoolean(installRecord, 'persisted', 'applied.calibration.artifact_install')
        }
  }
}

function parseModalEq(value: unknown): CalibV3MergedModalEq | null {
  const record = optionalRecord(value, 'applied.modal_eq')
  if (record === null) return null
  return {
    used: requireBoolean(record, 'used', 'applied.modal_eq'),
    bands: readNumber(record, 'bands', 'applied.modal_eq'),
    lanes: readNumberArray(record, 'lanes', 'applied.modal_eq') ?? []
  }
}

function parseArtifact(value: unknown): CalibV3MergedArtifact | null {
  const record = optionalRecord(value, 'applied.artifact')
  if (record === null) return null
  const preview = optionalRecord(record.preview, 'applied.artifact.preview')
  return {
    session_id: readString(record, 'session_id', 'applied.artifact'),
    sample_rate: readNumber(record, 'sample_rate', 'applied.artifact'),
    config_fingerprint: readString(record, 'config_fingerprint', 'applied.artifact'),
    solution_sha256: readString(record, 'solution_sha256', 'applied.artifact'),
    bands: readNumber(record, 'bands', 'applied.artifact'),
    lanes: readNumberArray(record, 'lanes', 'applied.artifact') ?? [],
    channels_without_bands: readNumberArray(record, 'channels_without_bands', 'applied.artifact') ?? [],
    artifact_sha256: readString(record, 'artifact_sha256', 'applied.artifact'),
    preview
  }
}

function parseApplied(value: unknown): CalibV3MergedApplied {
  const record = asRecord(value, 'applied')
  return {
    version: readNumber(record, 'version', 'applied'),
    config_version: readNumber(record, 'config_version', 'applied'),
    dac_channels: readNumber(record, 'dac_channels', 'applied'),
    apply_at: readApplyAt(record, 'apply_at', 'applied'),
    latency: optionalRecord(record.latency, 'applied.latency'),
    calibration: parseCalibration(record.calibration),
    modal_eq: parseModalEq(record.modal_eq),
    artifact: parseArtifact(record.artifact)
  }
}

function parseModelBefore(value: unknown): CalibV3MergedModelBefore | null {
  const record = optionalRecord(value, 'model_before')
  if (record === null) return null
  return {
    version: readNumber(record, 'version', 'model_before'),
    cells: readNumber(record, 'cells', 'model_before'),
    connected_cells: readNumber(record, 'connected_cells', 'model_before')
  }
}

function parseModelRouting(value: unknown): CalibV3MergedModelRouting | null {
  const record = optionalRecord(value, 'model_routing')
  if (record === null) return null
  return {
    cells: requireNumber(record, 'cells', 'model_routing'),
    connected_cells: requireNumber(record, 'connected_cells', 'model_routing'),
    folds_expected: readNumber(record, 'folds_expected', 'model_routing'),
    note: readString(record, 'note', 'model_routing')
  }
}

function parseSource(value: unknown): CalibV3MergedSource | null {
  const record = optionalRecord(value, 'source')
  if (record === null) return null
  return {
    kind: readString(record, 'kind', 'source'),
    job_id: readString(record, 'job_id', 'source'),
    project: readString(record, 'project', 'source'),
    solution_path: readString(record, 'solution_path', 'source'),
    solution_sha256: readString(record, 'solution_sha256', 'source'),
    runtime_source: readString(record, 'runtime_source', 'source'),
    runtime_sample_rate: readNumber(record, 'runtime_sample_rate', 'source'),
    runtime_lanes: readNumber(record, 'runtime_lanes', 'source')
  }
}

/**
 * 解析 POST /api/model/calibration 的 200 回执（docs/API.md §7.6）。
 *
 * fail-closed：`ok` 必须为 true、`mode` 必须为 "merged"、`graph_id` 非空、`applied` 是对象；
 * 不是合并回执就抛 ApiError(invalid_response)，绝不把别的 200 形状当合并成功。
 */
export function parseMergedApplyReceipt(body: unknown): CalibV3MergedApplyReceipt {
  const root = asRecord(body, 'body')
  if (root.ok !== true) throw invalid('body.ok must be true')
  if (root.mode !== 'merged') throw invalid('body.mode must be "merged"')
  return {
    ok: true,
    mode: 'merged',
    graph_id: requireString(root, 'graph_id', 'body'),
    model_written: requireBoolean(root, 'model_written', 'body'),
    applied: parseApplied(root.applied),
    model_before: parseModelBefore(root.model_before),
    model_routing: parseModelRouting(root.model_routing),
    source: parseSource(root.source)
  }
}

/* ------------------------------------------------------------ 回执映射/展示辅助 */

/** 合并回执映射到既有 `CalibV3ApplyReceipt` 形状（stage="merged"；raw 仍是 single/commit）。 */
export interface MergedApplySummary {
  stage: 'merged'
  applied_version: number | null
  previous_version: number | null
  graph_id: string | null
  sha256: string | null
  applied_at: string | null
  readback_version: number | null
}

/** apply_at（块号或字符串）→ 展示文本；null/空串 → null（页面显示「后端未上报」）。 */
export function formatApplyAt(value: string | number | null | undefined): string | null {
  if (typeof value === 'number') return Number.isFinite(value) ? String(value) : null
  if (typeof value === 'string') return value.length > 0 ? value : null
  return null
}

/**
 * 合并回执 → 既有通用回执字段：
 *  - applied_version = applied.version；previous_version = model_before.version；
 *  - graph_id = 按 model 编译出的方案图号；
 *  - sha256 保持 null（合并回执没有 plan sha；校准产物/求解校验值单独展示，不冒充方案指纹）；
 *  - applied_at 只在 daemon 给字符串时填（块号是生效标记，不是时刻）。
 */
export function mergedApplySummary(receipt: CalibV3MergedApplyReceipt): MergedApplySummary {
  return {
    stage: 'merged',
    applied_version: receipt.applied.version,
    previous_version: receipt.model_before?.version ?? null,
    graph_id: receipt.graph_id,
    sha256: null,
    applied_at: typeof receipt.applied.apply_at === 'string' ? receipt.applied.apply_at : null,
    readback_version: null
  }
}

/** 合并进每 lane PEQ 的模态频带总数（modal_eq.bands，回退 calibration.modal_bands / artifact.bands）。 */
export function mergedModalBands(receipt: CalibV3MergedApplyReceipt): number | null {
  return receipt.applied.modal_eq?.bands ?? receipt.applied.calibration?.modal_bands ?? receipt.applied.artifact?.bands ?? null
}

/** 校准产物校验值（artifact.artifact_sha256，回退 artifact_install.sha256）。 */
export function mergedArtifactSha(receipt: CalibV3MergedApplyReceipt): string | null {
  return receipt.applied.artifact?.artifact_sha256 ?? receipt.applied.calibration?.artifact_install?.sha256 ?? null
}

/** 求解结果校验值（artifact.solution_sha256，回退 source.solution_sha256）。 */
export function mergedSolutionSha(receipt: CalibV3MergedApplyReceipt): string | null {
  return receipt.applied.artifact?.solution_sha256 ?? receipt.source?.solution_sha256 ?? null
}

/** 通道列表文本（空数组 → null，页面显示「后端未上报」）。 */
export function formatChannelList(channels: readonly number[]): string | null {
  return channels.length === 0 ? null : channels.join(', ')
}

/** 每 lane 合并段数文本（0,7 的 lanes 与 2+1 段；空数组 → null）。 */
export function formatCalibrationLanes(lanes: readonly CalibV3MergedCalibrationLane[]): string | null {
  if (lanes.length === 0) return null
  return lanes.map((lane) => lane.index + '×' + lane.bands).join(', ')
}
