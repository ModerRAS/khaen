/**
 * GET /api/bass（khaen-bass/v1）——低音分配页的唯一数据源。
 *
 * 真实响应（daemon 真进程 + seed 模型）已逐字进测试，形状要点：
 * - `crossovers[]` 是**通道对**：`{id:"motu:0|motu:1", fc_hz, low{channel,family,mode,order,taps}, high{...}}`；
 * - `role_crossovers[]` 是**角色级设计**：含 `auto_invert` / `latency_ms` / `mode` / `taps`；
 * - `relations[]` 是**低音关系**：`{from_role:"L", to_sub:"SW-A", enabled}`；
 * - `sample_rate: null` = 运行期未知 ⇒ 分频延迟只能显示「待定」，**不假设 48000**；
 * - `calibration_suggestion` 目前恒为 null（未实现入口）。
 */
import { ApiClient, ApiError } from './client.ts'

export const BASS_PATH = '/api/bass'

export interface BassBand {
  channel: string | null
  family: string | null
  mode: string | null
  order: number | null
  taps: number | null
}

export interface BassCrossover {
  id: string
  fc_hz: number | null
  low: BassBand | null
  high: BassBand | null
}

export interface BassRoleCrossover {
  role: string | null
  channel_id: string | null
  mode: string | null
  taps: number | null
  hpf_hz: number | null
  hpf_type: string | null
  lpf_hz: number | null
  lpf_type: string | null
  dc_blocker_hz: number | null
  latency_ms: number | null
  auto_invert: boolean | null
  source: string | null
}

export interface BassRelation {
  from_role: string | null
  to_sub: string | null
  enabled: boolean | null
}

export interface BassSnapshot {
  crossovers: BassCrossover[]
  roleCrossovers: BassRoleCrossover[]
  relations: BassRelation[]
  calibrationSuggestion: unknown | null
  sampleRate: number | null
  version: number | null
  configVersion: number | null
  reasons: Record<string, string>
  listsMissing: boolean
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function num(value: unknown): number | null {
  return typeof value === 'number' && Number.isFinite(value) ? value : null
}

function str(value: unknown): string | null {
  return typeof value === 'string' && value.length > 0 ? value : null
}

function bool(value: unknown): boolean | null {
  return typeof value === 'boolean' ? value : null
}

function bandOf(value: unknown): BassBand | null {
  if (!isRecord(value)) {
    return null
  }
  return {
    channel: str(value.channel),
    family: str(value.family),
    mode: str(value.mode),
    order: num(value.order),
    taps: num(value.taps)
  }
}

function reasonsOf(value: unknown): Record<string, string> {
  if (!isRecord(value)) {
    return {}
  }
  const out: Record<string, string> = {}
  for (const [key, text] of Object.entries(value)) {
    const parsed = str(text)
    if (parsed !== null) {
      out[key] = parsed
    }
  }
  return out
}

function parseCrossover(value: unknown): BassCrossover | null {
  if (!isRecord(value)) {
    return null
  }
  return {
    id: str(value.id) ?? '',
    fc_hz: num(value.fc_hz),
    low: bandOf(value.low),
    high: bandOf(value.high)
  }
}

function parseRoleCrossover(value: unknown): BassRoleCrossover | null {
  if (!isRecord(value)) {
    return null
  }
  return {
    role: str(value.role),
    channel_id: str(value.channel_id),
    mode: str(value.mode),
    taps: num(value.taps),
    hpf_hz: num(value.hpf_hz),
    hpf_type: str(value.hpf_type),
    lpf_hz: num(value.lpf_hz),
    lpf_type: str(value.lpf_type),
    dc_blocker_hz: num(value.dc_blocker_hz),
    latency_ms: num(value.latency_ms),
    auto_invert: bool(value.auto_invert),
    source: str(value.source)
  }
}

function parseRelation(value: unknown): BassRelation | null {
  if (!isRecord(value)) {
    return null
  }
  return {
    from_role: str(value.from_role),
    to_sub: str(value.to_sub),
    enabled: bool(value.enabled)
  }
}

export function parseBass(raw: unknown): BassSnapshot {
  if (!isRecord(raw)) {
    throw new ApiError({ status: 0, code: 'invalid_response', message: '/api/bass response is not an object' })
  }
  const crossovers = Array.isArray(raw.crossovers) ? raw.crossovers : null
  const relations = Array.isArray(raw.relations) ? raw.relations : null
  const roleCrossovers = Array.isArray(raw.role_crossovers) ? raw.role_crossovers : []
  return {
    crossovers: (crossovers ?? []).map(parseCrossover).filter((item): item is BassCrossover => item !== null),
    roleCrossovers: roleCrossovers
      .map(parseRoleCrossover)
      .filter((item): item is BassRoleCrossover => item !== null),
    relations: (relations ?? []).map(parseRelation).filter((item): item is BassRelation => item !== null),
    calibrationSuggestion: raw.calibration_suggestion ?? null,
    sampleRate: num(raw.sample_rate),
    version: num(raw.version),
    configVersion: num(raw.config_version),
    reasons: reasonsOf(raw.reasons),
    listsMissing: crossovers === null || relations === null
  }
}

export async function fetchBass(client: ApiClient = new ApiClient()): Promise<BassSnapshot> {
  const raw = await client.request<unknown>('GET', BASS_PATH, { timeoutMs: 10000 })
  return parseBass(raw)
}

/**
 * PUT /api/bass —— **整表替换**（daemon bass.rs:114-271 源码确认）：
 * - 顶层只允许 `relations` / `role_crossovers` / `expected_version` / `request_id`；
 * - **`crossovers` 已被显式拒绝**（它是 GET 的通道对字段，不是写入字段）：传了会 422 并说明；
 * - 必须先 GET 再改（读-改-写），带 `expected_version` 做乐观锁，409 后重新 GET 再重放。
 */
export interface BassWriteBody {
  relations?: unknown[]
  role_crossovers?: BassRoleCrossover[]
  expected_version: number
  request_id: string
}

export interface BassWriteResult {
  version: number | null
  config_version: number | null
  role_crossovers: unknown[]
  relations: unknown[]
}

/** 写入时只发这四个顶层字段之一/几，绝不多发（daemon 对未知 key 一律 422）。 */
export function bassWritePayload(body: BassWriteBody): Record<string, unknown> {
  const payload: Record<string, unknown> = {
    expected_version: body.expected_version,
    request_id: body.request_id
  }
  if (body.relations !== undefined) {
    payload.relations = body.relations
  }
  if (body.role_crossovers !== undefined) {
    payload.role_crossovers = body.role_crossovers
  }
  return payload
}

export async function putBass(client: ApiClient, body: BassWriteBody): Promise<BassWriteResult> {
  const raw = await client.request<unknown>('PUT', BASS_PATH, {
    body: bassWritePayload(body),
    timeoutMs: 15000
  })
  if (!isRecord(raw)) {
    throw new ApiError({ status: 0, code: 'invalid_response', message: '/api/bass write response is not an object' })
  }
  return {
    version: num(raw.version),
    config_version: num(raw.config_version),
    role_crossovers: Array.isArray(raw.role_crossovers) ? raw.role_crossovers : [],
    relations: Array.isArray(raw.relations) ? raw.relations : []
  }
}

/** PUT 只接受这些字段（bass.rs:262-400 校验）；额外字段不发，避免被 422 或静默忽略。 */
export interface RoleCrossoverPayload {
  role: string
  hpf_hz: number
  hpf_type: string
  lpf_hz: number
  lpf_type: string
  mode: 'iir' | 'fir'
  taps: number | null
}

export function toRoleCrossoverPayload(item: BassRoleCrossover): RoleCrossoverPayload | null {
  if (item.role === null) {
    return null
  }
  const mode = item.mode === 'fir' ? 'fir' : 'iir'
  return {
    role: item.role,
    hpf_hz: item.hpf_hz ?? 0,
    hpf_type: item.hpf_type ?? 'LR4',
    lpf_hz: item.lpf_hz ?? 0,
    lpf_type: item.lpf_type ?? 'LR4',
    mode,
    // iir 必须为 null（daemon 对 iir + 非 null taps 直接 422）
    taps: mode === 'fir' ? item.taps ?? 1024 : null
  }
}

/**
 * 读-改-写低音表：GET → 应用本次 patch（数组按键合并）→ PUT(带 expected_version)。
 * 409 → 重新 GET 新表 → 在新表上重放同一个 patch；不拿旧表重发（否则覆盖别人的改动）。
 */
export async function writeBassRebase(
  client: ApiClient,
  patch: { relations?: BassRelation[]; roleCrossovers?: BassRoleCrossover[] },
  options: { requestId: (attempt: number) => string; maxAttempts?: number }
): Promise<BassWriteResult> {
  const maxAttempts = options.maxAttempts ?? 2
  let attempt = 0
  for (;;) {
    attempt += 1
    const current = await fetchBass(client)
    const version = current.version
    if (version === null) {
      throw new ApiError({ status: 0, code: 'invalid_response', message: 'bass version is unknown; refusing to write' })
    }
    const body: BassWriteBody = { expected_version: version, request_id: options.requestId(attempt) }
    if (patch.relations !== undefined) {
      body.relations = patch.relations.map((relation) => ({
        from_role: relation.from_role,
        to_sub: relation.to_sub,
        enabled: relation.enabled ?? true
      }))
    }
    if (patch.roleCrossovers !== undefined) {
      body.role_crossovers = patch.roleCrossovers
        .map(toRoleCrossoverPayload)
        .filter((item): item is RoleCrossoverPayload => item !== null) as unknown as BassRoleCrossover[]
    }
    try {
      return await putBass(client, body)
    } catch (error) {
      const conflict = error instanceof ApiError && error.status === 409
      if (!conflict || attempt >= maxAttempts) {
        throw error
      }
    }
  }
}
