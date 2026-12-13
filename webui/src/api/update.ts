/**
 * /api/update/* —— 一键自动更新（T48）。
 *
 * 端点（全部需要会话；写接口由共享 ApiClient 自动带 X-KHAEN-CSRF）：
 * - GET  /api/update/status   当前版本 / 最近检查 / 最新版本 / job / 可回滚版本 / 能力
 * - POST /api/update/check    只读检查更新源（200；失败 502/503 + 稳定码）
 * - POST /api/update/apply    {version?, allow_downgrade?} → 202 + 状态快照
 * - POST /api/update/rollback → 202 + 状态快照
 *
 * 纪律：
 * - **不造进度**：job.progress 原样保留后端给的值，前端不做本地动画/猜测；backend 的
 *   step / step_label / error.code / error.message 全部原样展示（步骤文字来自后端）。
 * - 解析做运行时校验：类型漂移 / 缺核心字段 -> ApiError(code=invalid_response)，不静默补值；
 *   可选字段缺失按 null 处理并如实显示（不编造版本/回滚信息）。
 * - 纯函数（解析/版本比较/步骤判定）不依赖 Vue / DOM，Node 单测直接覆盖。
 */
import { ApiError } from './client.ts'
import type { ApiClient } from './client.ts'

/** 状态响应 schema（daemon 的 STATUS_SCHEMA）。 */
export const UPDATE_STATUS_SCHEMA = 'khaen-update/v1'
/** 读取状态超时（毫秒）：轮询端点，不能卡住页面。 */
export const UPDATE_STATUS_TIMEOUT_MS = 8000
/** 检查更新超时（毫秒）：要拉更新源元数据（可能含 .sha256），比状态慢。 */
export const UPDATE_CHECK_TIMEOUT_MS = 30000
/** apply/rollback 超时（毫秒）：202 之前只做同步校验（磁盘/能力/版本），不该慢。 */
export const UPDATE_ACTION_TIMEOUT_MS = 15000

/** 后端 job 步骤（稳定机器码；与 daemon update::step 一致）。 */
export const UPDATE_STEPS = [
  'downloading',
  'verifying',
  'extracting',
  'verifying_manifest',
  'installing',
  'rolling_back',
  'succeeded',
  'failed',
  'rolled_back'
] as const
export type UpdateStep = (typeof UPDATE_STEPS)[number]

/** 终态：不再变化，也不需要继续轮询。 */
export const UPDATE_TERMINAL_STEPS: readonly string[] = ['succeeded', 'failed', 'rolled_back']

export function isUpdateStep(value: unknown): value is UpdateStep {
  return typeof value === 'string' && (UPDATE_STEPS as readonly string[]).includes(value)
}

export function isTerminalStep(step: string | null | undefined): boolean {
  return typeof step === 'string' && UPDATE_TERMINAL_STEPS.includes(step)
}

export interface UpdateJobError {
  code: string
  message: string
}

export interface UpdateRollbackAttempt {
  target_version: string | null
  script: string | null
  started_at: string | null
  ended_at: string | null
  ok: boolean | null
  error: UpdateJobError | null
}

export interface UpdateJob {
  id: string
  /** update | rollback */
  kind: string
  step: string
  /** 后端给的人读步骤文字（原样显示，前端不翻译、不改写）。 */
  step_label: string
  /** 0..1，**只来自后端实测事件**。 */
  progress: number
  started_at: string | null
  ended_at: string | null
  from_version: string | null
  target_version: string | null
  error: UpdateJobError | null
  rollback: UpdateRollbackAttempt | null
  handoff_at: string | null
  log_path: string | null
  archive_path: string | null
}

export interface UpdateLatest {
  version: string
  notes: string | null
  published_at: string | null
  size: number | null
  sha256: string | null
  asset_name: string | null
  asset_url: string
  sha256_url: string | null
  source: string
  fetched_at: string | null
}

export interface UpdateRollbackInfo {
  available: boolean
  version: string | null
  path: string | null
  script: string | null
  reason: string | null
}

export interface UpdateCapability {
  available: boolean
  reason: string | null
}

export interface UpdateCurrent {
  version: string
  commit: string | null
  crate_version: string | null
  release_version: string | null
}

export interface UpdateStatus {
  ok: boolean
  schema: string
  enabled: boolean
  disabled_reason: string | null
  current: UpdateCurrent
  latest: UpdateLatest | null
  /** 后端算好的「有新版」；前端另用版本比较兜底（见 isNewerVersion）。 */
  update_available: boolean
  checked_at: string | null
  job: UpdateJob | null
  rollback: UpdateRollbackInfo
  capability: UpdateCapability
  source: string
  deploy_root: string | null
  updates_dir: string | null
  auto_rollback: boolean
  install_timeout_ms: number
  /** 字段路径 -> 原因（例如状态文件损坏）；原样显示。 */
  reasons: Record<string, string>
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function invalidResponse(message: string): ApiError {
  return new ApiError({ status: 200, code: 'invalid_response', message: 'update status: ' + message })
}

function asRecord(value: unknown): Record<string, unknown> | null {
  return isRecord(value) ? value : null
}

function stringOrNull(value: unknown, field: string, where: string): string | null {
  if (value === null || value === undefined) {
    return null
  }
  if (typeof value !== 'string') {
    throw invalidResponse(where + '.' + field + ' must be a string')
  }
  return value
}

function requiredString(value: unknown, field: string, where: string): string {
  const text = stringOrNull(value, field, where)
  if (text === null || text.length === 0) {
    throw invalidResponse(where + '.' + field + ' is missing')
  }
  return text
}

function numberOrNull(value: unknown, field: string, where: string): number | null {
  if (value === null || value === undefined) {
    return null
  }
  if (typeof value !== 'number' || !Number.isFinite(value)) {
    throw invalidResponse(where + '.' + field + ' must be a number')
  }
  return value
}

function booleanField(value: unknown, field: string, where: string): boolean {
  if (typeof value !== 'boolean') {
    throw invalidResponse(where + '.' + field + ' must be a boolean')
  }
  return value
}

function parseJobError(value: unknown): UpdateJobError | null {
  const record = asRecord(value)
  if (record === null) {
    return null
  }
  return {
    code: requiredString(record.code, 'code', 'job.error'),
    message: requiredString(record.message, 'message', 'job.error')
  }
}

function parseRollbackAttempt(value: unknown): UpdateRollbackAttempt | null {
  const record = asRecord(value)
  if (record === null) {
    return null
  }
  return {
    target_version: stringOrNull(record.target_version, 'target_version', 'job.rollback'),
    script: stringOrNull(record.script, 'script', 'job.rollback'),
    started_at: stringOrNull(record.started_at, 'started_at', 'job.rollback'),
    ended_at: stringOrNull(record.ended_at, 'ended_at', 'job.rollback'),
    ok: typeof record.ok === 'boolean' ? record.ok : null,
    error: parseJobError(record.error)
  }
}

function parseJob(value: unknown): UpdateJob | null {
  const record = asRecord(value)
  if (record === null) {
    return null
  }
  const progress = numberOrNull(record.progress, 'progress', 'job')
  if (progress === null) {
    throw invalidResponse('job.progress is missing')
  }
  return {
    id: requiredString(record.id, 'id', 'job'),
    kind: typeof record.kind === 'string' ? record.kind : 'update',
    step: requiredString(record.step, 'step', 'job'),
    step_label: typeof record.step_label === 'string' ? record.step_label : '',
    // 只夹到 0..1 防越界渲染，绝不自行推进/补间。
    progress: Math.min(1, Math.max(0, progress)),
    started_at: stringOrNull(record.started_at, 'started_at', 'job'),
    ended_at: stringOrNull(record.ended_at, 'ended_at', 'job'),
    from_version: stringOrNull(record.from_version, 'from_version', 'job'),
    target_version: stringOrNull(record.target_version, 'target_version', 'job'),
    error: parseJobError(record.error),
    rollback: parseRollbackAttempt(record.rollback),
    handoff_at: stringOrNull(record.handoff_at, 'handoff_at', 'job'),
    log_path: stringOrNull(record.log_path, 'log_path', 'job'),
    archive_path: stringOrNull(record.archive_path, 'archive_path', 'job')
  }
}

function parseLatest(value: unknown): UpdateLatest | null {
  const record = asRecord(value)
  if (record === null) {
    return null
  }
  return {
    version: requiredString(record.version, 'version', 'latest'),
    notes: stringOrNull(record.notes, 'notes', 'latest'),
    published_at: stringOrNull(record.published_at, 'published_at', 'latest'),
    size: numberOrNull(record.size, 'size', 'latest'),
    sha256: stringOrNull(record.sha256, 'sha256', 'latest'),
    asset_name: stringOrNull(record.asset_name, 'asset_name', 'latest'),
    asset_url: requiredString(record.asset_url, 'asset_url', 'latest'),
    sha256_url: stringOrNull(record.sha256_url, 'sha256_url', 'latest'),
    source: typeof record.source === 'string' ? record.source : '',
    fetched_at: stringOrNull(record.fetched_at, 'fetched_at', 'latest')
  }
}

function parseRollbackInfo(value: unknown): UpdateRollbackInfo {
  const record = asRecord(value)
  if (record === null) {
    return { available: false, version: null, path: null, script: null, reason: null }
  }
  return {
    available: record.available === true,
    version: stringOrNull(record.version, 'version', 'rollback'),
    path: stringOrNull(record.path, 'path', 'rollback'),
    script: stringOrNull(record.script, 'script', 'rollback'),
    reason: stringOrNull(record.reason, 'reason', 'rollback')
  }
}

function parseReasons(value: unknown): Record<string, string> {
  const record = asRecord(value)
  const reasons: Record<string, string> = {}
  if (record === null) {
    return reasons
  }
  for (const [key, entry] of Object.entries(record)) {
    if (typeof entry === 'string' && entry.length > 0) {
      reasons[key] = entry
    }
  }
  return reasons
}

/** 把 GET /api/update/status 的响应体解析成结构（类型漂移抛 invalid_response）。 */
export function parseUpdateStatus(body: unknown): UpdateStatus {
  const record = asRecord(body)
  if (record === null) {
    throw invalidResponse('body must be a JSON object')
  }
  const current = asRecord(record.current)
  if (current === null) {
    throw invalidResponse('current is missing')
  }
  const capability = asRecord(record.capability)
  if (capability === null) {
    throw invalidResponse('capability is missing')
  }
  return {
    ok: record.ok !== false,
    schema: typeof record.schema === 'string' ? record.schema : UPDATE_STATUS_SCHEMA,
    enabled: booleanField(record.enabled, 'enabled', 'status'),
    disabled_reason: stringOrNull(record.disabled_reason, 'disabled_reason', 'status'),
    current: {
      version: requiredString(current.version, 'version', 'current'),
      commit: stringOrNull(current.commit, 'commit', 'current'),
      crate_version: stringOrNull(current.crate_version, 'crate_version', 'current'),
      release_version: stringOrNull(current.release_version, 'release_version', 'current')
    },
    latest: parseLatest(record.latest),
    update_available: record.update_available === true,
    checked_at: stringOrNull(record.checked_at, 'checked_at', 'status'),
    job: parseJob(record.job),
    rollback: parseRollbackInfo(record.rollback),
    capability: {
      available: booleanField(capability.available, 'available', 'capability'),
      reason: stringOrNull(capability.reason, 'reason', 'capability')
    },
    source: typeof record.source === 'string' ? record.source : '',
    deploy_root: stringOrNull(record.deploy_root, 'deploy_root', 'status'),
    updates_dir: stringOrNull(record.updates_dir, 'updates_dir', 'status'),
    auto_rollback: record.auto_rollback !== false,
    install_timeout_ms:
      typeof record.install_timeout_ms === 'number' ? record.install_timeout_ms : 0,
    reasons: parseReasons(record.reasons)
  }
}

/* ----------------------------------------------------------- 版本比较 */

/** 归一化版本号：去空白、去前导 v/V（与 daemon update::normalize_version 同语义）。 */
export function normalizeVersion(value: string | null | undefined): string {
  if (typeof value !== 'string') {
    return ''
  }
  return value.trim().replace(/^[vV]+/, '').trim()
}

interface VersionParts {
  numbers: number[]
  pre: string | null
}

function versionParts(value: string): VersionParts {
  const normalized = normalizeVersion(value)
  const dash = normalized.indexOf('-')
  const core = dash >= 0 ? normalized.slice(0, dash) : normalized
  const pre = dash >= 0 ? normalized.slice(dash + 1) : null
  const numbers = core.split('.').map((part) => {
    const digits = /^\d+/.exec(part)
    return digits === null ? 0 : Number(digits[0])
  })
  return { numbers, pre }
}

/**
 * 语义化版本比较（与 daemon 一致）：逐段比数字（缺段按 0）；数字全等时预发布版本更旧。
 * 返回负数/0/正数（sort 可直接用）。
 */
export function compareVersions(left: string, right: string): number {
  const a = versionParts(left)
  const b = versionParts(right)
  const length = Math.max(a.numbers.length, b.numbers.length)
  for (let index = 0; index < length; index += 1) {
    const leftPart = a.numbers[index] ?? 0
    const rightPart = b.numbers[index] ?? 0
    if (leftPart !== rightPart) {
      return leftPart < rightPart ? -1 : 1
    }
  }
  if (a.pre === null && b.pre === null) {
    return 0
  }
  if (a.pre === null) {
    return 1
  }
  if (b.pre === null) {
    return -1
  }
  return a.pre === b.pre ? 0 : a.pre < b.pre ? -1 : 1
}

/** candidate 是否比 current 新（任一为空 -> false，不猜）。 */
export function isNewerVersion(
  candidate: string | null | undefined,
  current: string | null | undefined
): boolean {
  if (typeof candidate !== 'string' || typeof current !== 'string') {
    return false
  }
  if (candidate.trim().length === 0 || current.trim().length === 0) {
    return false
  }
  return compareVersions(candidate, current) > 0
}

/* ------------------------------------------------------------- 端点封装 */

export interface UpdateApi {
  fetchStatus(options?: { signal?: AbortSignal }): Promise<UpdateStatus>
  check(options?: { signal?: AbortSignal }): Promise<UpdateStatus>
  apply(
    params?: { version?: string; allow_downgrade?: boolean },
    options?: { signal?: AbortSignal }
  ): Promise<UpdateStatus>
  rollback(options?: { signal?: AbortSignal }): Promise<UpdateStatus>
}

/** 用共享 client 构造更新 API（单测注入 baseUrl/fetchImpl 即可脱离网络）。 */
export function createUpdateApi(client: ApiClient): UpdateApi {
  return {
    async fetchStatus(options = {}) {
      const body = await client.get<unknown>('/api/update/status', {
        signal: options.signal,
        timeoutMs: UPDATE_STATUS_TIMEOUT_MS
      })
      return parseUpdateStatus(body)
    },

    async check(options = {}) {
      const body = await client.post<unknown>('/api/update/check', undefined, {
        signal: options.signal,
        timeoutMs: UPDATE_CHECK_TIMEOUT_MS
      })
      return parseUpdateStatus(body)
    },

    async apply(params = {}, options = {}) {
      const body = await client.post<unknown>('/api/update/apply', params, {
        signal: options.signal,
        timeoutMs: UPDATE_ACTION_TIMEOUT_MS
      })
      return parseUpdateStatus(body)
    },

    async rollback(options = {}) {
      const body = await client.post<unknown>('/api/update/rollback', undefined, {
        signal: options.signal,
        timeoutMs: UPDATE_ACTION_TIMEOUT_MS
      })
      return parseUpdateStatus(body)
    }
  }
}
