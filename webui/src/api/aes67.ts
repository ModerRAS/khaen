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
/** 路径。 */
export const AES67_PATHS = {
  input: '/api/aes67/input',
  sap: '/api/aes67/sap'
} as const

/** 槽位来源：auto = 流内从 0 起、总线按流顺序拼接；explicit = 所有流都给出 map。 */
export type Aes67SlotSource = 'auto' | 'explicit'

/** 设置文件里的一路流。map 可选：缺省 = 自动分配（不能和显式 map 混用）。 */
export interface Aes67StreamSettings {
  group: string
  port: number
  payload_type: number
  channels: number
  map?: number[]
  jitter_frames?: number | null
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
    name
  }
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
    input_streams: parseInputStreams(value.input_streams)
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

/** API 工厂（单测注入假 client）。 */
export interface Aes67Api {
  getInput(): Promise<Aes67InputSnapshot>
  putInput(settings: Aes67InputSettings, apply: boolean): Promise<Aes67PutReceipt>
  getSap(): Promise<Aes67SapSnapshot>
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
    }
  }
}
