/**
 * AES67 输入设置 / SAP 发现 REST 客户端。
 *
 * 契约来源：crates/daemon/src/aes67.rs（本仓库实现）与 docs/API.md §5.6。
 * - GET  /api/aes67/input -> khaen-aes67-input/v1 快照：path/exists/config/sha256/
 *   validation/apply（是否允许自动重启 rt-host）；文件不存在时 config=null + reason。
 * - PUT  /api/aes67/input {config, apply} -> 保存回执；apply=true 且守护进程允许重启时
 *   重启 khaen-rt-host（输入流拓扑变化需要重启数据面；运行期多流热重配未实现）。
 *   保存成功但重启失败时 ok=false + saved=true，前端不得显示“已生效”。
 * - GET  /api/aes67/sap -> khaen-aes67-sap/v1：SAP 发现的会话 + SDP 输入描述符。
 *   SAP 只做发现，不自动应用。
 *
 * 纪律：所有响应运行时校验；缺失字段保持 null，不伪造 group/port/map。
 */
import type { ApiClient } from './client.ts'

/** 输入设置 schema。 */
export const AES67_INPUT_SCHEMA = 'khaen-aes67-input/v1'
/** SAP 发现响应 schema。 */
export const AES67_SAP_SCHEMA = 'khaen-aes67-sap/v1'
/** 输入缓冲（自适应抖动的实时状态）响应 schema。 */
export const AES67_INPUT_BUFFERS_SCHEMA = 'khaen-aes67-input-buffers/v1'
/** 路径。 */
export const AES67_PATHS = {
  input: '/api/aes67/input',
  inputBuffers: '/api/aes67/input-buffers',
  sap: '/api/aes67/sap'
} as const

/** 槽位来源：auto = 流内从 0 起、总线按流顺序拼接；explicit = 所有流都给出 map。 */
export type Aes67SlotSource = 'auto' | 'explicit'

/** 缓冲模式：fixed（每路自锚）或 adaptive（控制器按到达偏差调整目标）。 */
export type Aes67BufferMode = 'fixed' | 'adaptive'

/** 设置文件里的一路流。map 可选：缺省 = 自动分配（不能和显式 map 混用）。 */
export interface Aes67StreamSettings {
  group: string
  port: number
  payload_type: number
  channels: number
  map?: number[]
  jitter_frames?: number | null
  /**
   * 缓冲模式；缺省（不写 / null）= 后端缺省 **adaptive**（T311e：默认开自适应）。
   *
   * 单个流字段：`mode_source` 的 `default` 就是这个含义（跑缺省值，不是用户配的）。
   */
  mode?: Aes67BufferMode | null
  /** 目标缓冲延迟（毫秒，1.0–50.0）；缺省 = jitter_frames 或 rt-host 默认。 */
  latency_ms?: number | null
  name?: string | null
}

/** 后端为每条流解析出的实际总线槽位（slot_source=auto 时也会给）。 */
export interface Aes67InputStream {
  slots: number[] | null
}

/** 完整设置文件。 */
export interface Aes67InputSettings {
  schema: string
  streams: Aes67StreamSettings[]
}

/** 校验结果。 */
export interface Aes67Validation {
  ok: boolean
  errors: string[]
}

/** 自动应用能力（来自 daemon 的 KHAEN_ALLOW_RESTART）。 */
export interface Aes67ApplyPolicy {
  allowed: boolean
  reason: string | null
  target: string
}

/** GET /api/aes67/input。 */
export interface Aes67InputSnapshot {
  schema: string
  available: boolean
  path: string
  exists: boolean
  config: Aes67InputSettings | null
  sha256: string | null
  validation: Aes67Validation
  apply: Aes67ApplyPolicy
  reason: string | null
  /** 后端上报的槽位来源；未上报为 null。 */
  slot_source: Aes67SlotSource | null
  /** 后端按流解析出的实际槽位；顺序与 config.streams 一致，未上报为 null。 */
  input_streams: Aes67InputStream[]
}

/** 重启回执。 */
export interface Aes67RestartReceipt {
  ok: boolean
  target: string
  reason?: string | null
  restarted_at?: string | null
}

/** PUT /api/aes67/input 回执。 */
export interface Aes67PutReceipt {
  schema: string
  ok: boolean
  saved: boolean
  changed: boolean
  requested_apply: boolean
  applied: boolean
  path: string
  sha256: string
  config: Aes67InputSettings
  validation: Aes67Validation
  restart: Aes67RestartReceipt | null
  reason: string | null
  slot_source: Aes67SlotSource | null
  input_streams: Aes67InputStream[]
  /** 加法块：每路缓冲设置写成了什么、数据面何时才认；旧 daemon 没有这块时为 null。 */
  buffers: Aes67BufferSettingsReceipt | null
}

/** SAP 发现的单个会话（profile 来自 khaen_aoip_aes67::input_profile 的 to_json）。 */
export interface Aes67SapSession {
  key: string
  name: string
  sdp_sha256: string
  received_ms: number
  announce_period_ms: number
  profile: Record<string, unknown> | null
  profile_error?: string
}

/** SAP 发现计数。 */
export interface Aes67SapCounters {
  datagrams: number
  announcements: number
  deletions: number
  accepted: number
  rejected: number
  parse_errors: number
  expired: number
}

/** GET /api/aes67/sap。 */
export interface Aes67SapSnapshot {
  schema: string
  available: boolean
  reason: string | null
  sessions: Aes67SapSession[]
  counters: Aes67SapCounters | null
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function asString(value: unknown): string | null {
  return typeof value === 'string' ? value : null
}

function asNumber(value: unknown): number | null {
  return typeof value === 'number' && Number.isFinite(value) ? value : null
}

function asBoolean(value: unknown): boolean | null {
  return typeof value === 'boolean' ? value : null
}

function parseStream(value: unknown, index: number): Aes67StreamSettings {
  if (!isRecord(value)) {
    throw new Error('aes67 settings streams[' + index + '] is not an object')
  }
  const group = asString(value.group)
  const port = asNumber(value.port)
  const payloadType = asNumber(value.payload_type)
  const channels = asNumber(value.channels)
  if (group === null || port === null || payloadType === null || channels === null) {
    throw new Error('aes67 settings streams[' + index + '] is missing group/port/payload_type/channels')
  }
  let map: number[] | undefined
  if (value.map !== undefined && value.map !== null) {
    if (!Array.isArray(value.map) || value.map.some((item) => typeof item !== 'number')) {
      throw new Error('aes67 settings streams[' + index + '].map must be a number array when present')
    }
    map = value.map.slice() as number[]
  }
  const jitter = asNumber(value.jitter_frames)
  const name = asString(value.name)
  return {
    group,
    port,
    payload_type: payloadType,
    channels,
    ...(map === undefined ? {} : { map }),
    jitter_frames: jitter === null ? null : jitter,
    // mode 只认 fixed/adaptive：后端保证取值合法，出现别的串按"未知"处理（不猜 fixed）。
    mode: parseBufferMode(value.mode),
    latency_ms: asNumber(value.latency_ms),
    name
  }
}

/** 后端上报的缓冲模式；缺省/未知一律 null（不把没报当成 fixed）。 */
export function parseBufferMode(value: unknown): Aes67BufferMode | null {
  return value === 'fixed' || value === 'adaptive' ? value : null
}

function parseSettings(value: unknown): Aes67InputSettings {
  if (!isRecord(value)) {
    throw new Error('aes67 settings is not an object')
  }
  const schema = asString(value.schema)
  if (schema === null) {
    throw new Error('aes67 settings schema is missing')
  }
  if (!Array.isArray(value.streams)) {
    throw new Error('aes67 settings streams is not an array')
  }
  return {
    schema,
    streams: value.streams.map((item, index) => parseStream(item, index))
  }
}

function parseValidation(value: unknown): Aes67Validation {
  if (!isRecord(value)) {
    return { ok: false, errors: [] }
  }
  const ok = asBoolean(value.ok) === true
  const errors = Array.isArray(value.errors)
    ? value.errors.filter((item): item is string => typeof item === 'string')
    : []
  return { ok, errors }
}

function parseApplyPolicy(value: unknown): Aes67ApplyPolicy {
  if (!isRecord(value)) {
    return { allowed: false, reason: null, target: 'khaen-rt-host' }
  }
  return {
    allowed: asBoolean(value.allowed) === true,
    reason: asString(value.reason),
    target: asString(value.target) ?? 'khaen-rt-host'
  }
}

function parseSlotSource(value: unknown): Aes67SlotSource | null {
  return value === 'auto' || value === 'explicit' ? value : null
}

/** input_streams[].slots 或旧形态 .map；缺失给 null（不猜）。 */
function parseInputStreams(value: unknown): Aes67InputStream[] {
  if (!Array.isArray(value)) {
    return []
  }
  return value.map((item: unknown): Aes67InputStream => {
    if (!isRecord(item)) {
      return { slots: null }
    }
    const raw = Array.isArray(item.slots) ? item.slots : Array.isArray(item.map) ? item.map : null
    if (raw === null || raw.some((slot) => typeof slot !== 'number')) {
      return { slots: null }
    }
    return { slots: raw.slice() as number[] }
  })
}

function parseInputSnapshot(value: unknown): Aes67InputSnapshot {
  if (!isRecord(value)) {
    throw new Error('aes67 input response is not an object')
  }
  const schema = asString(value.schema)
  if (schema !== AES67_INPUT_SCHEMA) {
    throw new Error('unexpected aes67 input schema: ' + String(value.schema))
  }
  const configValue = value.config
  const config = configValue === null || configValue === undefined ? null : parseSettings(configValue)
  return {
    schema,
    available: asBoolean(value.available) === true,
    path: asString(value.path) ?? '',
    exists: asBoolean(value.exists) === true,
    config,
    sha256: asString(value.sha256),
    validation: parseValidation(value.validation),
    apply: parseApplyPolicy(value.apply),
    reason: asString(value.reason),
    slot_source: parseSlotSource(value.slot_source),
    input_streams: parseInputStreams(value.input_streams)
  }
}

function parseRestartReceipt(value: unknown): Aes67RestartReceipt | null {
  if (!isRecord(value)) {
    return null
  }
  return {
    ok: asBoolean(value.ok) === true,
    target: asString(value.target) ?? 'khaen-rt-host',
    reason: asString(value.reason),
    restarted_at: asString(value.restarted_at)
  }
}

function parsePutReceipt(value: unknown): Aes67PutReceipt {
  if (!isRecord(value)) {
    throw new Error('aes67 PUT response is not an object')
  }
  const schema = asString(value.schema)
  if (schema !== AES67_INPUT_SCHEMA) {
    throw new Error('unexpected aes67 PUT schema: ' + String(value.schema))
  }
  return {
    schema,
    ok: asBoolean(value.ok) === true,
    saved: asBoolean(value.saved) === true,
    changed: asBoolean(value.changed) === true,
    requested_apply: asBoolean(value.requested_apply) === true,
    applied: asBoolean(value.applied) === true,
    path: asString(value.path) ?? '',
    sha256: asString(value.sha256) ?? '',
    config: parseSettings(value.config),
    validation: parseValidation(value.validation),
    restart: parseRestartReceipt(value.restart),
    reason: asString(value.reason),
    slot_source: parseSlotSource(value.slot_source),
    input_streams: parseInputStreams(value.input_streams),
    buffers: parseBufferSettingsReceipt(value.buffers)
  }
}

function parseProfile(value: unknown): Record<string, unknown> | null {
  return isRecord(value) ? value : null
}

function parseSapSession(value: unknown, index: number): Aes67SapSession {
  if (!isRecord(value)) {
    throw new Error('aes67 SAP sessions[' + index + '] is not an object')
  }
  const key = asString(value.key)
  if (key === null) {
    throw new Error('aes67 SAP sessions[' + index + '].key is missing')
  }
  return {
    key,
    name: asString(value.name) ?? key,
    sdp_sha256: asString(value.sdp_sha256) ?? '',
    received_ms: asNumber(value.received_ms) ?? 0,
    announce_period_ms: asNumber(value.announce_period_ms) ?? 0,
    profile: parseProfile(value.profile),
    profile_error: asString(value.profile_error) ?? undefined
  }
}

function parseCounters(value: unknown): Aes67SapCounters | null {
  if (!isRecord(value)) {
    return null
  }
  return {
    datagrams: asNumber(value.datagrams) ?? 0,
    announcements: asNumber(value.announcements) ?? 0,
    deletions: asNumber(value.deletions) ?? 0,
    accepted: asNumber(value.accepted) ?? 0,
    rejected: asNumber(value.rejected) ?? 0,
    parse_errors: asNumber(value.parse_errors) ?? 0,
    expired: asNumber(value.expired) ?? 0
  }
}

function parseSapSnapshot(value: unknown): Aes67SapSnapshot {
  if (!isRecord(value)) {
    throw new Error('aes67 SAP response is not an object')
  }
  if (asString(value.schema) !== AES67_SAP_SCHEMA) {
    throw new Error('unexpected aes67 SAP schema: ' + String(value.schema))
  }
  const sessions = Array.isArray(value.sessions)
    ? value.sessions.map((item, index) => parseSapSession(item, index))
    : []
  return {
    schema: AES67_SAP_SCHEMA,
    available: asBoolean(value.available) === true,
    reason: asString(value.reason),
    sessions,
    counters: parseCounters(value.counters)
  }
}

/** 后端返回的会话名/端口对 UI 不够时，从 profile 中取标准字段。 */
export function sapProfileText(profile: Record<string, unknown> | null): string {
  if (profile === null) {
    return ''
  }
  const parts: string[] = []
  const destination = asString(profile.destination)
  const port = asNumber(profile.port)
  const channels = asNumber(profile.channels)
  const encoding = asString(profile.encoding)
  const rate = asNumber(profile.sample_rate_hz)
  const ptime = asNumber(profile.effective_ptime_us)
  if (destination !== null) {
    parts.push(destination)
  }
  if (port !== null) {
    parts.push(String(port))
  }
  if (channels !== null) {
    parts.push(String(channels) + 'ch')
  }
  if (encoding !== null) {
    parts.push(encoding)
  }
  if (rate !== null) {
    parts.push(String(rate) + 'Hz')
  }
  if (ptime !== null) {
    parts.push(String(ptime) + 'us')
  }
  return parts.join(' / ')
}

/** 从 SAP profile 生成默认 map（RTP 声道 -> 总线槽位 0..n-1）。 */
export function defaultMap(channels: number): number[] {
  const count = Number.isFinite(channels) && channels > 0 ? Math.min(Math.trunc(channels), 8) : 0
  return Array.from({ length: count }, (_, index) => index)
}

/* ------------------------------------------------------------------ 槽位显示 */

/**
 * 槽位列表压缩成区间文本：`0–1, 3–10`。
 *
 * 只做格式化：非整数丢弃、重复去重、排序后合并连续段；空列表给空串（调用方决定显示什么，
 * 这里绝不补 0 或按流顺序"推算"槽位——槽位是后端事实，前端不编造）。
 */
export function formatSlotRanges(slots: readonly number[]): string {
  const sorted = [...new Set(slots)].filter((slot) => Number.isInteger(slot)).sort((a, b) => a - b)
  if (sorted.length === 0) return ''
  const parts: string[] = []
  let start = sorted[0]
  let prev = sorted[0]
  for (let index = 1; index <= sorted.length; index += 1) {
    const slot = sorted[index]
    if (slot !== undefined && slot === prev + 1) {
      prev = slot
      continue
    }
    parts.push(start === prev ? String(start) : start + '–' + String(prev))
    if (slot !== undefined) {
      start = slot
      prev = slot
    }
  }
  return parts.join(', ')
}

/** 总线占用（已用/空闲槽位）。宽度未知时返回 null：不假定 22 声道。 */
export interface BusSlotUsage {
  width: number
  used: number[]
  free: number[]
}

/** 由已用槽位算总线占用；宽度未知 → null（调用方隐藏该行，不编造总线宽度）。 */
export function busSlotUsage(width: number | null, used: readonly number[]): BusSlotUsage | null {
  if (width === null || !Number.isInteger(width) || width <= 0) return null
  const set = new Set(used.filter((slot) => Number.isInteger(slot) && slot >= 0 && slot < width))
  const usedList = [...set].sort((a, b) => a - b)
  const free: number[] = []
  for (let slot = 0; slot < width; slot += 1) {
    if (!set.has(slot)) free.push(slot)
  }
  return { width, used: usedList, free }
}

/**
 * 后端上报的第 index 条流槽位；未上报 / 形状不合法 / 长度与声道数不符 → null。
 *
 * 长度校验很重要：草稿改了通道数但还没保存时，后端 slots 对应的是旧宽度，
 * 直接拿来显示会"看起来像新宽度"——宁可显示"未知（后端未上报）"。
 */
export function reportedStreamSlots(
  streams: readonly Aes67InputStream[],
  index: number,
  channels: number | null = null
): number[] | null {
  const item = streams[index]
  if (item === undefined || item.slots === null) return null
  if (channels !== null && item.slots.length !== channels) return null
  return [...item.slots]
}

/* ------------------------------------------------------------ 通道数变化 */

/** 通道数变化方向：same = 没变；widen = 变宽；narrow = 变窄。 */
export type ChannelResizeKind = 'same' | 'widen' | 'narrow'

export interface ChannelResize {
  kind: ChannelResizeKind
  previous: number
  next: number
  /** 变化幅度（绝对值）。 */
  delta: number
  /** 变宽时新增的输入数量。 */
  added: number
  /** 变窄时移除的输入数量。 */
  removed: number
}

/**
 * 把「旧通道数 → 新通道数」分类成 same / widen / narrow。
 *
 * 用途：改通道数前必须让用户确认（变宽：新增 N 个输入、已有接线不变；
 * 变窄：移除 N 个输入、其上的接线会被标成孤儿并保留），取消则不得修改草稿。
 * 这里只做纯计算，弹不弹框、取消怎么回滚由视图负责。
 */
export function classifyChannelResize(previous: number, next: number): ChannelResize {
  const before = Number.isFinite(previous) ? Math.max(0, Math.trunc(previous)) : 0
  const after = Number.isFinite(next) ? Math.max(0, Math.trunc(next)) : 0
  const delta = Math.abs(after - before)
  if (after === before) {
    return { kind: 'same', previous: before, next: after, delta: 0, added: 0, removed: 0 }
  }
  if (after > before) {
    return { kind: 'widen', previous: before, next: after, delta, added: delta, removed: 0 }
  }
  return { kind: 'narrow', previous: before, next: after, delta, added: 0, removed: delta }
}

/** 校验问题码：文案由调用方按 i18n 渲染，这里不产出任何用户可见文字。 */
export type Aes67IssueCode =
  | 'schema'
  | 'noStreams'
  | 'group'
  | 'port'
  | 'payloadType'
  | 'channels'
  | 'mapLength'
  | 'mapEntries'
  | 'mapMixed'
  | 'duplicateEndpoint'

export interface Aes67Issue {
  code: Aes67IssueCode
  /** 第几路流（0 基）；schema/noStreams 没有 */
  index?: number
  /** duplicateEndpoint 的端点文本 */
  endpoint?: string
  /** schema 的期望值 */
  expected?: string
}

/** 校验一份设置（UI 本地早期提示；最终以后端 validation 为准）。 */
export function validateSettings(settings: Aes67InputSettings): Aes67Issue[] {
  const issues: Aes67Issue[] = []
  if (settings.schema !== AES67_INPUT_SCHEMA) {
    issues.push({ code: 'schema', expected: AES67_INPUT_SCHEMA })
  }
  if (settings.streams.length === 0) {
    issues.push({ code: 'noStreams' })
  }
  // map 语义：全部缺省 = 自动分配；全部给出 = 显式；混用直接拒绝（daemon 同样会拒）。
  const explicitCount = settings.streams.filter((stream) => stream.map !== undefined).length
  const mixed = explicitCount > 0 && explicitCount < settings.streams.length
  const endpoints = new Set<string>()
  settings.streams.forEach((stream, index) => {
    const octets = stream.group.split('.')
    if (octets.length !== 4 || octets.some((part) => !/^\d+$/.test(part) || Number(part) > 255)) {
      issues.push({ code: 'group', index })
    }
    if (!Number.isInteger(stream.port) || stream.port < 1 || stream.port > 65535) {
      issues.push({ code: 'port', index })
    }
    if (!Number.isInteger(stream.payload_type) || stream.payload_type < 96 || stream.payload_type > 127) {
      issues.push({ code: 'payloadType', index })
    }
    if (!Number.isInteger(stream.channels) || stream.channels < 1 || stream.channels > 8) {
      issues.push({ code: 'channels', index })
    }
    if (mixed) {
      issues.push({ code: 'mapMixed', index })
    }
    if (stream.map !== undefined) {
      if (stream.map.length !== stream.channels) {
        issues.push({ code: 'mapLength', index })
      }
      if (stream.map.some((slot) => !Number.isInteger(slot) || slot < 0)) {
        issues.push({ code: 'mapEntries', index })
      }
    }
    const endpoint = stream.group + ':' + String(stream.port)
    if (endpoints.has(endpoint)) {
      issues.push({ code: 'duplicateEndpoint', index, endpoint })
    }
    endpoints.add(endpoint)
  })
  return issues
}

/* ------------------------------------------------------- 输入缓冲 / 自适应 */

/** 到达偏差探针（毫秒；负 = 早到）。 */
export interface Aes67BufferProbe {
  min_ms: number
  max_ms: number
  samples: number
}

/**
 * 一次自适应调整。
 *
 * before/after/reason 是方向；cause（控制器原因）、deficit_frames（决策依据的缺口）、
 * floor_frames（失败记忆下限）是 rt-host 状态文件里的真值（T311d 起落盘）。只有旧
 * rt-host（升级前写入的状态文件）没落那三列时才是 null，并配 *_reason 说明为什么没有
 * （不许从 reason 反推 cause）。
 * at_ns 是**单调钟**时刻，不是墙钟：只能用来算两条记录之间的先后/间隔。
 */
export interface Aes67BufferAdjustment {
  before_frames: number | null
  after_frames: number | null
  reason: string | null
  at_ns: number | null
  cause: string | null
  cause_reason: string | null
  deficit_frames: number | null
  deficit_frames_reason: string | null
  floor_frames: number | null
  floor_frames_reason: string | null
}

/** 每路缓冲的计数器（拿不到的为 null + *_reason）。 */
export interface Aes67BufferCounters {
  underruns: number | null
  underruns_reason: string | null
  underruns_after_decrease: number | null
  underruns_after_decrease_reason: string | null
  not_due: number | null
  not_due_reason: string | null
  skips: number | null
  skips_reason: string | null
}

/** 一路输入缓冲的实时状态。 */
export interface Aes67InputBuffer {
  stream_id: string | null
  stream_id_reason: string | null
  mode: Aes67BufferMode | null
  mode_reason: string | null
  mode_source: 'default' | 'config' | null
  mode_source_reason: string | null
  target_ms: number | null
  target_ms_reason: string | null
  latency_frames: number | null
  latency_frames_reason: string | null
  starting: boolean | null
  starting_reason: string | null
  probe: Aes67BufferProbe | null
  probe_reason: string | null
  alignment: Record<string, unknown> | null
  alignment_reason: string | null
  adjustments: Aes67BufferAdjustment[] | null
  adjustments_reason: string | null
  adjustments_count: number | null
  adjustments_count_reason: string | null
  counters: Aes67BufferCounters
  counters_reason: string | null
  /** 逐字段缺失原因（路径 -> 原因），正常情况为空。 */
  reasons: Record<string, string>
}

/** GET /api/aes67/input-buffers（恒 200；拿不到就 available=false + reason）。 */
export interface Aes67InputBuffersSnapshot {
  schema: string
  available: boolean
  source: string | null
  path: string
  status_at: string | null
  status_age_ms: number | null
  stale_after_ms: number | null
  input_mode: string | null
  reason: string | null
  streams_reason: string | null
  streams: Aes67InputBuffer[]
  reasons: Record<string, string>
}

/** PUT 回执里每路缓冲设置的回显（配置推导值，不是运行态）。 */
export interface Aes67BufferSettingStream {
  index: number
  group: string
  port: number
  name: string | null
  mode: Aes67BufferMode | null
  mode_source: 'default' | 'config' | null
  latency_ms: number | null
  jitter_frames: number | null
  changed: { mode: boolean | null; latency_ms: boolean | null }
}

/** PUT 回执的 buffers 加法块：写成了什么 + 数据面何时才认。 */
export interface Aes67BufferSettingsReceipt {
  schema: string
  applies_at: string
  restart_required: boolean
  reason: string | null
  streams: Aes67BufferSettingStream[]
}

function asStringRecord(value: unknown): Record<string, string> {
  const out: Record<string, string> = {}
  if (!isRecord(value)) return out
  for (const [key, item] of Object.entries(value)) {
    if (typeof item === 'string') out[key] = item
  }
  return out
}

function parseProbe(value: unknown): Aes67BufferProbe | null {
  if (!isRecord(value)) return null
  const min = asNumber(value.min_ms)
  const max = asNumber(value.max_ms)
  const samples = asNumber(value.samples)
  if (min === null || max === null || samples === null) return null
  return { min_ms: min, max_ms: max, samples }
}

function parseAdjustment(value: unknown): Aes67BufferAdjustment {
  if (!isRecord(value)) {
    return {
      before_frames: null,
      after_frames: null,
      reason: null,
      at_ns: null,
      cause: null,
      cause_reason: null,
      deficit_frames: null,
      deficit_frames_reason: null,
      floor_frames: null,
      floor_frames_reason: null
    }
  }
  return {
    before_frames: asNumber(value.before_frames),
    after_frames: asNumber(value.after_frames),
    reason: asString(value.reason),
    at_ns: asNumber(value.at_ns),
    cause: asString(value.cause),
    cause_reason: asString(value.cause_reason),
    deficit_frames: asNumber(value.deficit_frames),
    deficit_frames_reason: asString(value.deficit_frames_reason),
    floor_frames: asNumber(value.floor_frames),
    floor_frames_reason: asString(value.floor_frames_reason)
  }
}

function parseBufferCounters(value: unknown): Aes67BufferCounters {
  const counters = isRecord(value) ? value : {}
  return {
    underruns: asNumber(counters.underruns),
    underruns_reason: asString(counters.underruns_reason),
    underruns_after_decrease: asNumber(counters.underruns_after_decrease),
    underruns_after_decrease_reason: asString(counters.underruns_after_decrease_reason),
    not_due: asNumber(counters.not_due),
    not_due_reason: asString(counters.not_due_reason),
    skips: asNumber(counters.skips),
    skips_reason: asString(counters.skips_reason)
  }
}

function parseInputBuffer(value: unknown, index: number): Aes67InputBuffer {
  if (!isRecord(value)) {
    throw new Error('aes67 input-buffers streams[' + index + '] is not an object')
  }
  const rawModeSource = asString(value.mode_source)
  return {
    stream_id: asString(value.stream_id),
    stream_id_reason: asString(value.stream_id_reason),
    mode: parseBufferMode(value.mode),
    mode_reason: asString(value.mode_reason),
    mode_source: rawModeSource === 'default' || rawModeSource === 'config' ? rawModeSource : null,
    mode_source_reason: asString(value.mode_source_reason),
    target_ms: asNumber(value.target_ms),
    target_ms_reason: asString(value.target_ms_reason),
    latency_frames: asNumber(value.latency_frames),
    latency_frames_reason: asString(value.latency_frames_reason),
    starting: asBoolean(value.starting),
    starting_reason: asString(value.starting_reason),
    probe: parseProbe(value.probe),
    probe_reason: asString(value.probe_reason),
    alignment: isRecord(value.alignment) ? value.alignment : null,
    alignment_reason: asString(value.alignment_reason),
    adjustments: Array.isArray(value.adjustments)
      ? value.adjustments.map(parseAdjustment)
      : null,
    adjustments_reason: asString(value.adjustments_reason),
    adjustments_count: asNumber(value.adjustments_count),
    adjustments_count_reason: asString(value.adjustments_count_reason),
    counters: parseBufferCounters(value.counters),
    counters_reason: asString(value.counters_reason),
    reasons: asStringRecord(value.reasons)
  }
}

function parseInputBuffersSnapshot(value: unknown): Aes67InputBuffersSnapshot {
  if (!isRecord(value)) {
    throw new Error('aes67 input-buffers response is not an object')
  }
  const schema = asString(value.schema)
  if (schema !== AES67_INPUT_BUFFERS_SCHEMA) {
    throw new Error('unexpected aes67 input-buffers schema: ' + String(value.schema))
  }
  return {
    schema,
    available: asBoolean(value.available) === true,
    source: asString(value.source),
    path: asString(value.path) ?? '',
    status_at: asString(value.status_at),
    status_age_ms: asNumber(value.status_age_ms),
    stale_after_ms: asNumber(value.stale_after_ms),
    input_mode: asString(value.input_mode),
    reason: asString(value.reason),
    streams_reason: asString(value.streams_reason),
    streams: Array.isArray(value.streams)
      ? value.streams.map(parseInputBuffer)
      : [],
    reasons: asStringRecord(value.reasons)
  }
}

function parseBufferSettingStream(value: unknown, index: number): Aes67BufferSettingStream {
  if (!isRecord(value)) {
    throw new Error('aes67 PUT buffers.streams[' + index + '] is not an object')
  }
  const rawSource = asString(value.mode_source)
  const changed = isRecord(value.changed) ? value.changed : {}
  return {
    index: asNumber(value.index) ?? index,
    group: asString(value.group) ?? '',
    port: asNumber(value.port) ?? 0,
    name: asString(value.name),
    mode: parseBufferMode(value.mode),
    mode_source: rawSource === 'default' || rawSource === 'config' ? rawSource : null,
    latency_ms: asNumber(value.latency_ms),
    jitter_frames: asNumber(value.jitter_frames),
    changed: { mode: asBoolean(changed.mode), latency_ms: asBoolean(changed.latency_ms) }
  }
}

function parseBufferSettingsReceipt(value: unknown): Aes67BufferSettingsReceipt | null {
  if (!isRecord(value)) return null
  return {
    schema: asString(value.schema) ?? '',
    applies_at: asString(value.applies_at) ?? '',
    restart_required: asBoolean(value.restart_required) === true,
    reason: asString(value.reason),
    streams: Array.isArray(value.streams)
      ? value.streams.map(parseBufferSettingStream)
      : []
  }
}

/** API 工厂（单测注入假 client）。 */
export interface Aes67Api {
  getInput(): Promise<Aes67InputSnapshot>
  putInput(settings: Aes67InputSettings, apply: boolean): Promise<Aes67PutReceipt>
  getSap(): Promise<Aes67SapSnapshot>
  getInputBuffers(): Promise<Aes67InputBuffersSnapshot>
}

/** 用共享 ApiClient 构造。 */
export function createAes67Api(client: ApiClient): Aes67Api {
  return {
    async getInput(): Promise<Aes67InputSnapshot> {
      const body = await client.get<unknown>(AES67_PATHS.input)
      return parseInputSnapshot(body)
    },
    async putInput(settings: Aes67InputSettings, apply: boolean): Promise<Aes67PutReceipt> {
      const body = await client.put<unknown>(AES67_PATHS.input, { config: settings, apply })
      return parsePutReceipt(body)
    },
    async getSap(): Promise<Aes67SapSnapshot> {
      const body = await client.get<unknown>(AES67_PATHS.sap)
      return parseSapSnapshot(body)
    },
    async getInputBuffers(): Promise<Aes67InputBuffersSnapshot> {
      const body = await client.get<unknown>(AES67_PATHS.inputBuffers)
      return parseInputBuffersSnapshot(body)
    }
  }
}
