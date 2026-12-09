/**
 * 通道属性（GET /api/channels 的 channels[].attr，daemon 0552bbf / API-SPEC v37 §3.9）。
 *
 * 纪律：
 * - 属性**只回显后端算出的值**，前端不推、不补、不“顺手修正”；
 * - 极性三列都要保留：`polarity_user` / `polarity_crossover` / `polarity_effective`（均 i8 ±1）。
 *   LR2 自动反相(−1) 叠加用户手动(−1) 时 effective=+1 —— 只显示 effective 会让用户以为自己的反相没生效；
 * - `attr` 整体缺失（旧 daemon）与 `attr: null`（当前没算）分开：前者“未接入”，后者“未上报 + 原因”；
 * - IIR 的 `latency_ms` 是 `null`（无固定延迟要补偿），不显示成 0 ms；
 * - 数值缺失一律 null，不回落默认值。
 */
import { ApiClient, ApiError } from './client.ts'

export const CHANNELS_PATH = '/api/channels'

export type Polarity = 1 | -1

export interface ChannelAttr {
  polarity_user: Polarity | null
  polarity_crossover: Polarity | null
  polarity_effective: Polarity | null
  polarity_auto_inverted: boolean | null
  delay_ms: number | null
  level_db: number | null
  hpf_hz: number | null
  hpf_type: string | null
  lpf_hz: number | null
  lpf_type: string | null
  latency_ms: number | null
  /**
   * 该通道保存设计时用的 IIR 系数生成版本。
   * **缺失 = 1**（v34 修 Q 表 bug 之前保存的设计），不是 0/null；当前写入 = 2。
   * rev<2 的通道频响与新版不同（LR4 旧实现 fc 处 −9 dB），UI 提示重算但**不自动改声音**。
   */
  iir_coeffs_rev: number
  source: string | null
}

/**
 * 极性是否为“反相”。
 *
 * ⚠️ 反面模式：不要写 `Boolean(polarity)` 或 `if (polarity)` —— `Boolean(-1) === true`，
 * 会把“反相”判成“正相”，界面看起来一切正常，实际全错。极性是 ±1 的**符号**，不是布尔。
 */
export function isInverted(value: Polarity | null | undefined): boolean {
  return value === -1
}

/** 当前系数生成版本（rev 2 = LR4 修正为两级 Q0.7071 之后的版本）。 */
export const CURRENT_IIR_COEFFS_REV = 2

/** 该通道的系数是否早于当前版本（需要提示重算，但不自动改）。 */
export function needsRecalc(rev: number): boolean {
  return rev < CURRENT_IIR_COEFFS_REV
}

export interface ChannelAttrRow {
  id: string
  sink_id: string | null
  index: number | null
  role: string | null
  name: string | null
  attr: ChannelAttr | null
  /** attr 缺失时的原因（后端原文）；attr 存在时通常为 null。 */
  missingReason: string | null
  /** 响应里是否存在 attr 键：false = 旧 daemon 未接入，true + attr null = 已接入但未算。 */
  attrWired: boolean
}

export interface ChannelAttrsSnapshot {
  rows: ChannelAttrRow[]
  configVersion: number | null
  calibratedAt: string | null
  /** channels 数组缺失（旧 daemon）时为 true。 */
  channelsMissing: boolean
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

function polarity(value: unknown): Polarity | null {
  return value === 1 || value === -1 ? value : null
}

/** attr 可能挂在 channels[i].attr，也可能挂在 design 子对象下；两处都读，取先出现的。 */
function attrSource(channel: Record<string, unknown>): Record<string, unknown> | null {
  if (isRecord(channel.attr)) {
    return channel.attr
  }
  if (isRecord(channel.design)) {
    return channel.design
  }
  return null
}

function parseAttr(source: Record<string, unknown>): ChannelAttr {
  const inner = isRecord(source.attr) ? source.attr : source
  const design = isRecord(source.design) ? source.design : inner
  return {
    polarity_user: polarity(inner.polarity_user ?? design.polarity_user ?? inner.polarity),
    polarity_crossover: polarity(inner.polarity_crossover ?? design.polarity_crossover),
    polarity_effective: polarity(inner.polarity_effective ?? design.polarity_effective ?? inner.polarity),
    polarity_auto_inverted: bool(inner.polarity_auto_inverted ?? design.polarity_auto_inverted),
    delay_ms: num(inner.delay_ms ?? design.delay_ms),
    level_db: num(inner.level_db ?? design.level_db),
    hpf_hz: num(inner.hpf_hz ?? design.hpf_hz),
    hpf_type: str(inner.hpf_type ?? design.hpf_type),
    lpf_hz: num(inner.lpf_hz ?? design.lpf_hz),
    lpf_type: str(inner.lpf_type ?? design.lpf_type),
    latency_ms: num(inner.latency_ms ?? design.latency_ms),
    // 缺失按 1 处理（不是 0、不是 null）：那些是旧版本存下来的设计。
    iir_coeffs_rev: num(inner.iir_coeffs_rev ?? design.iir_coeffs_rev) ?? 1,
    source: str(inner.source ?? design.source)
  }
}

export function parseChannelAttrs(raw: unknown): ChannelAttrsSnapshot {
  if (!isRecord(raw)) {
    throw new ApiError({ status: 0, code: 'invalid_response', message: '/api/channels response is not an object' })
  }
  const list = Array.isArray(raw.channels) ? raw.channels : null
  const rows: ChannelAttrRow[] = (list ?? []).filter(isRecord).map((channel) => {
    const source = attrSource(channel)
    const id = str(channel.id) ?? str(channel.name) ?? '?'
    return {
      id,
      sink_id: str(channel.sink_id),
      index: num(channel.index),
      role: str(channel.role),
      name: str(channel.name),
      attr: source === null ? null : parseAttr(source),
      missingReason: str(channel.attr_missing_reason),
      attrWired: 'attr' in channel || source !== null
    }
  })
  return {
    rows,
    configVersion: num(raw.config_version),
    calibratedAt: str(raw.calibrated_at),
    channelsMissing: list === null
  }
}

export async function fetchChannelAttrs(client: ApiClient = new ApiClient()): Promise<ChannelAttrsSnapshot> {
  const raw = await client.request<unknown>('GET', CHANNELS_PATH, { timeoutMs: 10000 })
  return parseChannelAttrs(raw)
}
