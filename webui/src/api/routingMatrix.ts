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
  /** 稳定 id（T318：`s:<stream_key>/<ch>`）；矩阵行列 key 只用它，不用下标或槽位。 */
  id: string
  /** 祖先兼容字段：`<stream_id>:<channel>`（旧 daemon）或总线名；可能为空串。 */
  source: string
  label: string
  /** T318 稳定流键（`stream_key`）；后端未提供为 null（此时从 id/source 派生只读展示值）。 */
  stream_key: string | null
  /** T318 流内通道号（`channel_in_stream`）；未提供为 null。 */
  channel_in_stream: number | null
  /** T318 运行时总线槽位（`slot`）；孤儿/未上报为 null。**只用于显示，不参与任何判断**。 */
  slot: number | null
  /** T318 后端标记的孤儿输入；字段缺失按 false（孤儿主要由"cell 引用了不存在的 id"判定）。 */
  orphaned: boolean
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
  /** T318：通道已从配置中消失但接线仍被保留（孤儿）；缺键 = 老 daemon 没这个字段。 */
  orphaned?: boolean
  /** T318：该接线当时占用的槽位；孤儿为 null。**只用于显示，不参与任何判断**。 */
  slot?: number | null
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

/** latency.parts：分段延迟。crossover/matrix/protection 是旧三项；align/user 是上一批加法字段；post_fir 是 T403b 加法字段（无 FIR 的旧 daemon / v3 方案不返回，按 null）。 */
export interface LatencyParts {
  crossover_samples: number | null
  matrix_samples: number | null
  protection_samples: number | null
  /** 对齐补偿（= D_max）；与 delay_parts.align_samples 同值，两处都要读得出来。 */
  align_samples: number | null
  /** 最大用户 delay 换算成样本。 */
  user_samples: number | null
  /** T403b：ABI v4 post_fir 的实际延迟（max(声明 D, 各 lane 峰)）；旧 daemon 可能不返回该键。 */
  post_fir_samples: number | null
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
    if (id === null) return []
    // source 是旧字段：新 daemon 可能不再给，缺失时保留空串（id 才是稳定身份）
    const source = str(item.source) ?? ''
    const streamKey = str(item.stream_key)
    const slot = num(item.slot)
    const channel = num(item.channel_in_stream)
    return [{
      id,
      source,
      label: str(item.label) ?? id,
      stream_key: streamKey,
      channel_in_stream: channel !== null && Number.isInteger(channel) && channel >= 0 ? channel : null,
      slot: slot !== null && Number.isInteger(slot) && slot >= 0 ? slot : null,
      orphaned: item.orphaned === true
    }]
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
    const hasOrphaned = Object.prototype.hasOwnProperty.call(item, 'orphaned')
    const slot = num(item.slot)
    return [{
      in_channel: inCh,
      out_channel: outCh,
      // 断开时后端给的是最后连接值；缺失才回落 0，且不改 connected 语义
      gain_db: gain ?? 0,
      connected: item.connected === true,
      // 保留键的存在性：回读比对要靠它判断「daemon 是否回显了 filter」
      ...(hasFilter ? { filter: parseRoutingFilter(item.filter) } : {}),
      // T318 加法字段：缺键 = 后端还没上线，不补 false 冒充
      ...(hasOrphaned ? { orphaned: item.orphaned === true } : {}),
      ...(Object.prototype.hasOwnProperty.call(item, 'slot')
        ? { slot: slot !== null && Number.isInteger(slot) && slot >= 0 ? slot : null }
        : {})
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
      user_samples: num(parts.user_samples),
      post_fir_samples: num(parts.post_fir_samples)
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

/* ------------------------------------------------- 稳定输入 id / 孤儿接线 */

/** 稳定 id（`s:<stream_key>/<ch>`）：stream_key 与流内通道；channel 解析不出时为 null（不猜）。 */
export interface StableInputId {
  streamKey: string
  channel: number | null
}

/** 按分隔符位置切一次：左边是 stream_key、右边是流内通道号（都不是整数就给 channel=null，不猜）。 */
function splitStableInputId(rest: string, at: number): StableInputId {
  const streamKey = rest.slice(0, at)
  const channel = Number(rest.slice(at + 1))
  if (!Number.isInteger(channel) || channel < 0) return { streamKey, channel: null }
  return { streamKey, channel }
}

/**
 * 解析后端稳定 id。
 *
 * **斜杠是规范形式**：`s:<stream_key>/<ch>`（T318c 起 daemon 只产这种）。`stream_key` 自身含
 * 冒号（`group:port`），所以只能用斜杠从**右侧**切一次——用冒号分隔时无法判断最后一段哪部分是
 * 端口，切法是约定而不是语法。
 *
 * **冒号分隔的 `s:<stream_key>:<ch>` 是 0.2.3 之前的旧形式，仅为兼容保留**（0.2.4 尚未发布，
 * 设备上不该再有这种 model；但真的读到旧 daemon 回显时不能把它当成孤儿）。顺序固定：先按 `/` 切，
 * 切不出来才退回最后一个 `:`；两者都切不出通道号时给 `channel: null`。
 *
 * 非该形态（旧 daemon 的 `c0` / `bus:0`）返回 null——调用方退回旧字段，绝不再切分猜流名。
 */
export function parseStableInputId(id: string): StableInputId | null {
  if (!id.startsWith('s:')) return null
  const rest = id.slice(2)
  if (rest.length === 0) return null
  // 1) 规范形式：`/`（规范形式优先，流键里的冒号不参与切分）。
  const slash = rest.lastIndexOf('/')
  if (slash > 0) return splitStableInputId(rest, slash)
  // 2) 旧形式（0.2.3 之前）：最后一个 `:`；仅兼容，切不出通道号就退回「整段都是流键」。
  const colon = rest.lastIndexOf(':')
  if (colon > 0) {
    const legacy = splitStableInputId(rest, colon)
    if (legacy.channel !== null) return legacy
  }
  return { streamKey: rest, channel: null }
}

/** 行列 key：**只用稳定 id**。显式导出避免以后有人误用下标/槽位当 key。 */
export function inputKey(input: RoutingInput): string {
  return input.id
}

/** 输入所属流键：`stream_key` 优先；否则从稳定 id 派生；再否则退回 source 前缀（旧 daemon）。 */
export function inputStreamKey(input: RoutingInput): string | null {
  if (input.stream_key !== null && input.stream_key.length > 0) return input.stream_key
  const parsed = parseStableInputId(input.id)
  if (parsed !== null) return parsed.streamKey
  if (input.source.length === 0) return null
  const colon = input.source.lastIndexOf(':')
  if (colon > 0) return input.source.slice(0, colon)
  return input.source
}

/** 流内通道号：`channel_in_stream` 优先；否则从稳定 id 派生；旧 daemon 给 null（不猜下标）。 */
export function inputChannelIndex(input: RoutingInput): number | null {
  if (input.channel_in_stream !== null) return input.channel_in_stream
  const parsed = parseStableInputId(input.id)
  return parsed === null ? null : parsed.channel
}

/**
 * 一条孤儿接线（cell 指向的输入已不在 `inputs[]` 里，或被后端标了 orphaned）。
 *
 * 判定**只按 id 精确匹配**：同槽位的其它输入不会被当成它，孤儿 cell 也不会被自动重接。
 */
export interface OrphanInputRow {
  /** 稳定 id（来自 cell.in_channel）。行列 key 仍用它。 */
  id: string
  /** 从 id 派生的流键；派生不出为 null。 */
  streamKey: string | null
  /** 从 id 派生的流内通道号；派生不出为 null。 */
  channel: number | null
  /** 后端仍在 inputs[] 里但标了 orphaned 时的标签；否则 null。 */
  label: string | null
  /** 仍指向这个输入的接线（全部，含已断开的——断开的不算「接线」，但要看得到）。 */
  cells: RoutingCell[]
}

/** 哪些 cell 是孤儿：in_channel 不在 inputs[]，或后端显式标了 orphaned:true。 */
export function orphanCells(matrix: RoutingMatrix): RoutingCell[] {
  const byId = new Map(matrix.inputs.map((input) => [input.id, input]))
  return matrix.cells.filter((cell) => {
    const known = byId.get(cell.in_channel)
    if (cell.orphaned === true) return true
    return known === undefined || known.orphaned
  })
}

/** 孤儿接线按输入 id 归组（保持后端顺序；不按槽位重排）。 */
export function orphanInputRows(matrix: RoutingMatrix): OrphanInputRow[] {
  const byId = new Map(matrix.inputs.map((input) => [input.id, input]))
  const rows = new Map<string, OrphanInputRow>()
  for (const cell of orphanCells(matrix)) {
    const parsed = parseStableInputId(cell.in_channel)
    const existing = rows.get(cell.in_channel)
    if (existing !== undefined) {
      existing.cells.push(cell)
      continue
    }
    const known = byId.get(cell.in_channel)
    rows.set(cell.in_channel, {
      id: cell.in_channel,
      streamKey: parsed === null ? (known === undefined ? null : inputStreamKey(known)) : parsed.streamKey,
      channel: parsed === null ? (known === undefined ? null : inputChannelIndex(known)) : parsed.channel,
      label: known === undefined ? null : known.label,
      cells: [cell]
    })
  }
  return [...rows.values()]
}

/** 孤儿接线里仍处于「已连接」的条数（顶部汇总用；断开的不算接线）。 */
export function orphanConnectedCells(matrix: RoutingMatrix): RoutingCell[] {
  return orphanCells(matrix).filter((cell) => cell.connected)
}

/** 显示的占用槽位：input.slot / cell.slot 原样给出；null = 未上报（不推算）。 */
export function slotOf(value: { slot?: number | null } | RoutingInput | null | undefined): number | null {
  if (value === null || value === undefined) return null
  const slot = (value as { slot?: number | null }).slot
  return typeof slot === 'number' && Number.isInteger(slot) && slot >= 0 ? slot : null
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
