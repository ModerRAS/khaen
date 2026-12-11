/**
 * GET /api/routing —— 纯路由矩阵（API-SPEC v29 §3.2/§3.3）。
 *
 * 关键语义（不要自行"补全"）：
 * - `cells` 是唯一真相：没有 cell 的 (in,out) 就是没有路由；空表 200 + cells:[] + reasons.routing 是**合法空态**，
 *   不是 404/故障；空表 ⇒ 全静音；
 * - `cells[].gain_db` 在 connected:false 时是**最后一次连接的值**（不是 null）；
 * - `latency` 整体可为 null（拿不到 status 快照）：此时必须看 `graph_id_status`，不许用默认 48000 编数；
 * - 旧字段（rows/columns/crosspoints/source/ok）保留但不由本模块解释，前端不再依赖。
 */
import { ApiError, type ApiClient } from './client.ts'

export const ROUTING_PATH = '/api/routing'
export const ROUTING_PRESET_PATH = '/api/routing:preset'

export interface RoutingInput {
  id: string
  source: string
  label: string
}

/** 交点滤波（daemon 契约 2026-12-11）：无 filter 字段 = 无滤波；filter:null 与缺省等价。 */
export interface RoutingFilter {
  kind: 'low_cut' | 'high_cut'
  hz: number
  filter_type: string
  mode: 'iir' | 'fir'
  taps: number | null
}

export interface RoutingCell {
  in_channel: string
  out_channel: string
  gain_db: number
  connected: boolean
  /** 只有 daemon 真的下发/回显 filter 时才带这个键（缺键 = 老方案无滤波）。 */
  filter?: RoutingFilter | null
}

/** 解析 daemon 的 filter 字段；形状不合法返回 null（不猜、不补默认）。 */
export function parseRoutingFilter(raw: unknown): RoutingFilter | null {
  if (!isRecord(raw)) return null
  const kind = raw.kind
  const hz = num(raw.hz)
  const type = str(raw.filter_type)
  if (kind !== 'low_cut' && kind !== 'high_cut') return null
  if (hz === null || hz <= 0) return null
  if (type === null) return null
  const mode = raw.mode === 'fir' ? 'fir' : 'iir'
  const taps = num(raw.taps)
  return { kind, hz, filter_type: type, mode, taps }
}

export type GraphIdStatus = 'active' | 'stale' | 'unknown'

/** latency.parts：三段（真实响应只有这三项）。 */
export interface LatencyParts {
  crossover_samples: number | null
  matrix_samples: number | null
  protection_samples: number | null
  /** 对齐补偿（= D_max）；与 delay_parts.align_samples 同值，两处都要读得出来。 */
  align_samples: number | null
  /** 最大用户 delay 换算成样本。 */
  user_samples: number | null
}

/** latency.delay_parts：per-lane 拆分（与 parts 不同层，真实响应如此）。 */
export interface LatencyDelayParts {
  user_ms: number | null
  align_samples: number | null
  total_samples: number | null
}

export interface LatencyInfo {
  total_samples: number
  admission_samples: number
  budget_samples: number
  total_ms: number
  parts: LatencyParts
  delay_parts: LatencyDelayParts | null
}

export interface RoutingMatrix {
  graph_id: string | null
  graph_id_status: GraphIdStatus
  version: number | null
  config_version: number | null
  inputs: RoutingInput[]
  outputs: string[]
  cells: RoutingCell[]
  latency: LatencyInfo | null
  reasons: Record<string, string>
  /** 空表 = 合法空态（不是故障）。 */
  empty: boolean
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function str(value: unknown): string | null {
  return typeof value === 'string' && value.length > 0 ? value : null
}

function num(value: unknown): number | null {
  return typeof value === 'number' && Number.isFinite(value) ? value : null
}

function parseInputs(raw: unknown): RoutingInput[] {
  if (!Array.isArray(raw)) return []
  return raw.flatMap((item) => {
    if (!isRecord(item)) return []
    const id = str(item.id)
    const source = str(item.source)
    if (id === null || source === null) return []
    return [{ id, source, label: str(item.label) ?? id }]
  })
}

function parseCells(raw: unknown): RoutingCell[] {
  if (!Array.isArray(raw)) return []
  return raw.flatMap((item) => {
    if (!isRecord(item)) return []
    const inCh = str(item.in_channel)
    const outCh = str(item.out_channel)
    if (inCh === null || outCh === null) return []
    const gain = num(item.gain_db)
    const hasFilter = Object.prototype.hasOwnProperty.call(item, 'filter')
    return [{
      in_channel: inCh,
      out_channel: outCh,
      // 断开时后端给的是最后连接值；缺失才回落 0，且不改 connected 语义
      gain_db: gain ?? 0,
      connected: item.connected === true,
      // 保留键的存在性：回读比对要靠它判断「daemon 是否回显了 filter」
      ...(hasFilter ? { filter: parseRoutingFilter(item.filter) } : {})
    }]
  })
}

function parseLatency(raw: unknown): LatencyInfo | null {
  if (!isRecord(raw)) return null
  const total = num(raw.total_samples)
  const totalMs = num(raw.total_ms)
  if (total === null || totalMs === null) return null
  const parts = isRecord(raw.parts) ? raw.parts : {}
  const delayParts = isRecord(raw.delay_parts) ? raw.delay_parts : null
  return {
    total_samples: total,
    admission_samples: num(raw.admission_samples) ?? total,
    budget_samples: num(raw.budget_samples) ?? 0,
    total_ms: totalMs,
    parts: {
      crossover_samples: num(parts.crossover_samples),
      matrix_samples: num(parts.matrix_samples),
      protection_samples: num(parts.protection_samples),
      align_samples: num(parts.align_samples),
      user_samples: num(parts.user_samples)
    },
    delay_parts: delayParts === null
      ? null
      : {
          user_ms: num(delayParts.user_ms),
          align_samples: num(delayParts.align_samples),
          total_samples: num(delayParts.total_samples)
        }
  }
}

export function parseRouting(raw: unknown): RoutingMatrix {
  if (!isRecord(raw)) {
    throw new ApiError({ status: 0, code: 'invalid_response', message: '/api/routing response is not an object' })
  }
  const cells = parseCells(raw.cells)
  const outputs = Array.isArray(raw.outputs) ? raw.outputs.filter((v): v is string => typeof v === 'string') : []
  const reasonsRaw = isRecord(raw.reasons) ? raw.reasons : {}
  const reasons: Record<string, string> = {}
  for (const [key, value] of Object.entries(reasonsRaw)) {
    if (typeof value === 'string') reasons[key] = value
  }
  return {
    graph_id: str(raw.graph_id),
    graph_id_status: raw.graph_id_status === 'active' || raw.graph_id_status === 'stale'
      ? raw.graph_id_status
      : 'unknown',
    version: num(raw.version),
    config_version: num(raw.config_version),
    inputs: parseInputs(raw.inputs),
    outputs,
    cells,
    latency: parseLatency(raw.latency),
    reasons,
    empty: cells.length === 0
  }
}

export async function fetchRouting(client: ApiClient): Promise<RoutingMatrix> {
  const raw = await client.request<unknown>('GET', ROUTING_PATH, { timeoutMs: 10000 })
  return parseRouting(raw)
}

/** 预设名（API-SPEC v29 §3.3.1）。 */
export type RoutingPresetName = 'center_downmix' | 'lfe_assign' | 'fanout'

export interface RoutingWriteResult {
  version: number | null
  config_version: number | null
  apply_at: string
  changed: number | null
  graph_id: string | null
  cells: RoutingCell[]
}

/**
 * PUT /api/routing 的**整表替换**语义（daemon routing.rs:614-627 源码确认）：
 * - 服务端把 `cells` 当作**完整路由表**写入，不是增量 patch；
 * - 因此改一格必须带上其余所有格子，否则未出现的格子会被删除；
 * - body 里没有 `mode` 字段（传了也被忽略），只有 `cells` / `expected_version` / `request_id`。
 */
export interface RoutingWriteBody {
  expected_version: number
  request_id: string
  cells: RoutingCell[]
}

/**
 * 把一次改动合并进整表：同 (in_channel, out_channel) **按字段合并**，未提供的字段保持原值。
 * 不能整格替换：delta 省略 filter 时，整格替换会把已存的滤波静默清掉（daemon 语义缺键=无滤波）。
 */
export function mergeCells(base: RoutingCell[], changed: RoutingCell[]): RoutingCell[] {
  const key = (cell: { in_channel: string; out_channel: string }): string =>
    cell.in_channel + '|' + cell.out_channel
  const next = new Map<string, RoutingCell>()
  for (const cell of base) {
    next.set(key(cell), { ...cell })
  }
  for (const cell of changed) {
    const existing = next.get(key(cell))
    if (existing === undefined) {
      next.set(key(cell), { ...cell })
      continue
    }
    const merged: RoutingCell = { ...existing, in_channel: cell.in_channel, out_channel: cell.out_channel }
    // 只覆盖调用方真正提供的字段；undefined 视为「没提供」
    if (cell.gain_db !== undefined) merged.gain_db = cell.gain_db
    if (cell.connected !== undefined) merged.connected = cell.connected
    if (Object.prototype.hasOwnProperty.call(cell, 'filter') && cell.filter !== undefined) merged.filter = cell.filter
    next.set(key(cell), merged)
  }
  return [...next.values()]
}

function parseWriteResult(raw: unknown): RoutingWriteResult {
  if (!isRecord(raw)) {
    throw new ApiError({ status: 0, code: 'invalid_response', message: 'routing write response is not an object' })
  }
  return {
    version: num(raw.version),
    config_version: num(raw.config_version),
    apply_at: str(raw.apply_at) ?? 'block_boundary',
    changed: num(raw.changed),
    graph_id: str(raw.graph_id),
    cells: parseCells(raw.cells)
  }
}

/** PUT /api/routing：patch 只改给出的格子；未出现在 cells 里的保持不变。 */
export async function putRouting(client: ApiClient, body: RoutingWriteBody): Promise<RoutingWriteResult> {
  const raw = await client.request<unknown>('PUT', ROUTING_PATH, {
    body: { expected_version: body.expected_version, request_id: body.request_id, cells: body.cells },
    timeoutMs: 15000
  })
  return parseWriteResult(raw)
}

/** POST /api/routing:preset：把预设条目写进 cells，返回与 PUT 同形状。 */
export async function applyRoutingPreset(
  client: ApiClient,
  args: { name: RoutingPresetName; expected_version: number; request_id: string }
): Promise<RoutingWriteResult> {
  const raw = await client.request<unknown>('POST', ROUTING_PRESET_PATH, {
    body: { request_id: args.request_id, expected_version: args.expected_version, name: args.name },
    timeoutMs: 15000
  })
  return parseWriteResult(raw)
}

/**
 * 读-改-写（整表替换）+ 冲突重放。
 *
 * 为什么必须这样：
 * - PUT 是整表替换，若不带 `expected_version`，就是“最后写入者赢”，别人的改动会被静默覆盖；
 * - 409 之后**不能拿旧 base 重发**（那等于把握手冲突又覆盖一次，而且这次不报错）；
 * - 正确顺序：409 → 重新 GET 全表 → 在**新表**上只重放用户那一次 delta → 再 PUT（带新 expected_version）。
 */
export async function writeCellsRebase(
  client: ApiClient,
  delta: RoutingCell[],
  options: { requestId: (attempt: number) => string; maxAttempts?: number }
): Promise<{ matrix: RoutingMatrix; result: RoutingWriteResult; attempts: number }> {
  const maxAttempts = options.maxAttempts ?? 2
  let attempt = 0
  for (;;) {
    attempt += 1
    const matrix = await fetchRouting(client)
    if (matrix.version === null) {
      throw new ApiError({ status: 0, code: 'invalid_response', message: 'routing version is unknown; refusing to write' })
    }
    try {
      const result = await putRouting(client, {
        expected_version: matrix.version,
        request_id: options.requestId(attempt),
        cells: mergeCells(matrix.cells, delta)
      })
      return { matrix, result, attempts: attempt }
    } catch (error) {
      const conflict = error instanceof ApiError && error.status === 409
      if (!conflict || attempt >= maxAttempts) {
        throw error
      }
      // 回到循环顶部：重新 GET 新表，再在新表上重放同一个 delta。
    }
  }
}
