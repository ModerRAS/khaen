/**
 * AES67 页面正文的展示模型：正文只放人话（i18n key + 参数），后端英文原文只出现在
 * 「诊断」折叠里或 title 属性上。
 *
 * 为什么单独成模块（T49）：.vue 模板里一句 {{ reason }} 就能把一整段英文内部诊断
 * 铺到页面上（用户截图里就是这么炸的：一段 PTP/alignment 的英文原因被塞进窄单元格，
 * 变成一行一个单词、撑出整屏空白）。把「原文 -> 人话」的映射收在一个可单测的纯函数里，
 * 模板就只能用 humanizeReason() 的结果；原文随后端字段走诊断折叠。
 *
 * 纪律：
 * - 任何原因类字段显示前必须过 humanizeReason()；未登记的原因落成分类短句，原文进诊断；
 * - 拿不到的字段显示 —，不解释（理由进诊断），不编数值；
 * - 本文件不出现任何中文文案（i18n-check 会判红），文案全部是 aes67Page.* 的 key。
 */
import type { Aes67BufferAdjustment, Aes67InputBuffer, Aes67InputBuffersSnapshot } from '../../api/aes67.ts'
import { streamSampleRate, type BufferRow } from './bufferState.ts'

/** 一条 i18n 消息：模板用 t(key, params) 渲染。 */
export interface Msg {
  key: string
  params?: Record<string, string | number>
}

/** 原因分类（每类对应一句不超过 12 字的中文短语）。 */
export type ReasonCategory = 'unsupported' | 'missing' | 'pending' | 'stale' | 'version' | 'ptp' | 'unknown'

/** 分类 -> 短句 key（唯一映射；新增分类必须同时加 i18n 两份）。 */
export const CATEGORY_KEYS: Record<ReasonCategory, string> = {
  unsupported: 'aes67Page.reasonUnsupported',
  missing: 'aes67Page.reasonMissing',
  pending: 'aes67Page.reasonPending',
  stale: 'aes67Page.reasonStale',
  version: 'aes67Page.reasonVersion',
  ptp: 'aes67Page.reasonPtp',
  unknown: 'aes67Page.reasonUnknown'
}

/**
 * 关键词 -> 分类。顺序有意义：先判"本版本未接"，再判版本，再判缺失。
 *
 * 这些关键词来自 daemon/rt-host 的既有英文原因原文（例如 "PTP is NOT_WIRED in this build"、
 * "the running rt-host predates ..."、"the rt-host status file ... is stale"）。
 * 没登记的原文不会消失：分类是 unknown，原文照样进诊断折叠。
 */
const CATEGORY_PATTERNS: Array<{ category: ReasonCategory; pattern: RegExp }> = [
  { category: 'ptp', pattern: /\bptp\b/i },
  { category: 'version', pattern: /predate|older rt-host|unsupported schema|not supported by this build/i },
  { category: 'unsupported', pattern: /not[_ ]wired|not implemented|unsupported|disabled by configuration/i },
  { category: 'stale', pattern: /stale|out of date|too old/i },
  { category: 'pending', pattern: /no [a-z0-9_ ]+ yet|not (ready|produced)|waiting for/i },
  {
    category: 'missing',
    pattern: /does not (report|include|carry)|missing|absent|not available|unavailable|not reported|no .* status/i
  }
]

/** 原因原文 -> 分类；空原文归 unknown（不会显示，调用方用 — ）。 */
export function categoryOf(raw: string | null | undefined): ReasonCategory {
  const text = raw === null || raw === undefined ? '' : raw.trim()
  if (text.length === 0) return 'unknown'
  for (const entry of CATEGORY_PATTERNS) {
    if (entry.pattern.test(text)) return entry.category
  }
  return 'unknown'
}

/** 人话原因：短句 key + 原文（原文只允许进诊断折叠/title）。 */
export interface HumanReason {
  category: ReasonCategory
  key: string
  raw: string | null
}

/** 统一的「原文 -> 人话」入口（守卫测试：正文渲染 reason 必须先过这里）。 */
export function humanizeReason(raw: string | null | undefined): HumanReason {
  const text = raw === null || raw === undefined ? '' : raw.trim()
  const category = categoryOf(text)
  return { category, key: CATEGORY_KEYS[category], raw: text.length === 0 ? null : text }
}

/** 字段路径 -> i18n key；未登记返回 null（调用方显示字段路径本身，它是代码标识不是文案）。 */
const FIELD_KEYS: Array<{ pattern: RegExp; key: string }> = [
  { pattern: /^stream_id/, key: 'aes67Page.fieldStreamId' },
  { pattern: /^mode_source/, key: 'aes67Page.fieldModeSource' },
  { pattern: /^mode$|^mode\./, key: 'aes67Page.fieldMode' },
  { pattern: /^target_ms/, key: 'aes67Page.fieldTargetMs' },
  { pattern: /^latency_frames/, key: 'aes67Page.fieldLatencyFrames' },
  { pattern: /^starting/, key: 'aes67Page.fieldStarting' },
  { pattern: /^probe/, key: 'aes67Page.fieldProbe' },
  { pattern: /^alignment/, key: 'aes67Page.fieldAlignment' },
  { pattern: /^adjustments_count/, key: 'aes67Page.fieldAdjustmentsCount' },
  { pattern: /^adjustments/, key: 'aes67Page.fieldAdjustments' },
  { pattern: /^counters\.underruns_after_decrease/, key: 'aes67Page.fieldUnderrunsAfterDecrease' },
  { pattern: /^counters\.underruns/, key: 'aes67Page.fieldUnderruns' },
  { pattern: /^counters\.not_due/, key: 'aes67Page.fieldNotDue' },
  { pattern: /^counters\.skips/, key: 'aes67Page.fieldSkips' },
  { pattern: /^counters/, key: 'aes67Page.fieldCounters' }
]

/** 字段路径 -> 中文短名的 i18n key（未登记 -> null）。 */
export function fieldLabelKey(field: string): string | null {
  for (const entry of FIELD_KEYS) {
    if (entry.pattern.test(field)) return entry.key
  }
  return null
}

/** 调整方向（rt-host 的 reason 枚举）-> i18n key。 */
const DIRECTION_KEYS: Record<string, string> = {
  startup: 'aes67Page.bufferAdjustReasonStartup',
  raise: 'aes67Page.bufferAdjustReasonRaise',
  lower: 'aes67Page.bufferAdjustReasonLower'
}

/** 控制器 cause 枚举 -> 短中文 key（业务主语短句，不是技术枚举名）。 */
const CAUSE_KEYS: Record<string, string> = {
  underrun_raise: 'aes67Page.whyUnderrun',
  deficit_raise: 'aes67Page.whyDeficit',
  drain_after_stable: 'aes67Page.whyDrain',
  floor_guard: 'aes67Page.whyFloor',
  startup: 'aes67Page.whyStartup'
}

/** 最近一次调整（正文一行摘要）。 */
export interface LastAdjust {
  /** 距最新一条调整的秒数（0 = 最新一条；null = 单调钟缺失，不编墙钟时间）。 */
  whenSeconds: number | null
  dirKey: string
  fromFrames: number | null
  toFrames: number | null
  whyKey: string
}

/** 诊断折叠里的一行：中文短名 + 中文短句 + 后端原文。 */
export interface DiagnosticLine {
  key: string
  field: string
  nameKey: string | null
  shortKey: string
  raw: string | null
}

/** 一路流的卡片（正文 + 诊断）。 */
export interface StreamCard {
  index: number
  settingsIndex: number | null
  label: string
  statusKey: string
  statusTone: 'ok' | 'warn' | 'idle'
  channelCount: number | null
  rateHz: number | null
  targetMs: number | null
  latencyFrames: number | null
  modeKey: string | null
  underruns: number | null
  probeMinMs: number | null
  probeMaxMs: number | null
  lastAdjust: LastAdjust | null
  diagnostics: DiagnosticLine[]
  /** title 属性用原文（hover 才看见，不进正文）。 */
  rawTitle: string | null
}

/** 状态：收流中 / 预热中 / 无数据（最多 3 个字，颜色点由样式给）。 */
export function streamStatus(live: Aes67InputBuffer | null): { key: string; tone: 'ok' | 'warn' | 'idle' } {
  if (live === null) return { key: 'aes67Page.statusNoData', tone: 'idle' }
  // rt-host 报了这条流，但模式/目标延迟/帧数一个都没上报（旧 rt-host 或半写入的状态文件）：
  // 这不是"收流中"，别用绿点骗人。
  if (live.mode === null && live.target_ms === null && live.latency_frames === null) {
    return { key: 'aes67Page.statusPartial', tone: 'warn' }
  }
  if (live.starting === true) return { key: 'aes67Page.statusStarting', tone: 'warn' }
  return { key: 'aes67Page.statusFlowing', tone: 'ok' }
}

/** 最近一条调整；rt-host 的数组按时间追加（新记录在尾部），这里同时按 at_ns 兜底。 */
export function latestAdjustment(live: Aes67InputBuffer | null): Aes67BufferAdjustment | null {
  const list = live === null ? null : live.adjustments
  if (list === null || list.length === 0) return null
  let best = list[list.length - 1]
  for (const item of list) {
    if (item.at_ns !== null && best.at_ns !== null && item.at_ns > best.at_ns) best = item
  }
  return best
}

function secondsSinceNewest(live: Aes67InputBuffer | null, item: Aes67BufferAdjustment): number | null {
  const list = live === null ? null : live.adjustments
  if (list === null || item.at_ns === null) return null
  let newest: number | null = null
  for (const record of list) {
    if (record.at_ns === null) continue
    if (newest === null || record.at_ns > newest) newest = record.at_ns
  }
  if (newest === null) return null
  return Math.max(0, (newest - item.at_ns) / 1e9)
}

/** 一行摘要：{when, dir, from -> to, why}；字段缺失时保留 null，由模板显示 — 。 */
export function lastAdjustOf(live: Aes67InputBuffer | null): LastAdjust | null {
  const item = latestAdjustment(live)
  if (item === null) return null
  const direction = item.reason === null ? null : DIRECTION_KEYS[item.reason]
  const cause = item.cause === null ? null : CAUSE_KEYS[item.cause]
  return {
    whenSeconds: secondsSinceNewest(live, item),
    dirKey: direction ?? 'aes67Page.bufferAdjustReasonUnknown',
    fromFrames: item.before_frames,
    toFrames: item.after_frames,
    whyKey: cause ?? 'aes67Page.whyUnknown'
  }
}

/** 诊断折叠每路最多几条原文（用户要求：最多 3 条、可复制）。 */
export const DIAGNOSTIC_RAW_LIMIT = 3

/** 一路的原始值摘要（诊断里的原文行，不是正文）。 */
function rawAdjustmentText(item: Aes67BufferAdjustment): string {
  const parts = [
    'reason=' + (item.reason ?? 'unknown'),
    'cause=' + (item.cause ?? 'unknown'),
    'before=' + (item.before_frames === null ? 'unknown' : String(item.before_frames)),
    'after=' + (item.after_frames === null ? 'unknown' : String(item.after_frames)),
    'deficit=' + (item.deficit_frames === null ? 'unknown' : String(item.deficit_frames)),
    'floor=' + (item.floor_frames === null ? 'unknown' : String(item.floor_frames))
  ]
  return parts.join(' ')
}

/** 把一路流变成卡片（正文只放短句，原文进诊断）。 */
export function streamCard(row: BufferRow, fallbackRateHz: number | null): StreamCard {
  const live = row.live
  const status = streamStatus(live)
  const rate = streamSampleRate(live) ?? fallbackRateHz
  const diagnostics: DiagnosticLine[] = []
  if (live === null) {
    diagnostics.push({
      key: 'stream-missing',
      field: 'input_buffers',
      nameKey: null,
      shortKey: CATEGORY_KEYS.missing,
      raw: null
    })
  } else {
    for (const [field, reason] of Object.entries(live.reasons)) {
      if (diagnostics.length >= DIAGNOSTIC_RAW_LIMIT) break
      const human = humanizeReason(reason)
      diagnostics.push({
        key: field,
        field,
        nameKey: fieldLabelKey(field),
        shortKey: human.key,
        raw: human.raw
      })
    }
    const item = latestAdjustment(live)
    if (item !== null && diagnostics.length < DIAGNOSTIC_RAW_LIMIT) {
      diagnostics.push({
        key: 'last-adjustment',
        field: 'adjustments',
        nameKey: 'aes67Page.fieldAdjustments',
        shortKey: CAUSE_KEYS[item.cause ?? ''] ?? CATEGORY_KEYS.unknown,
        raw: rawAdjustmentText(item)
      })
    }
  }
  const titleParts = [row.label]
  if (live !== null) {
    for (const reason of Object.values(live.reasons)) titleParts.push(reason)
    if (live.adjustments_reason !== null) titleParts.push(live.adjustments_reason)
  }
  return {
    index: row.index,
    settingsIndex: row.settingsIndex,
    label: row.label,
    statusKey: status.key,
    statusTone: status.tone,
    channelCount: row.settings === null ? null : row.settings.channels,
    rateHz: rate,
    targetMs: live === null ? null : live.target_ms,
    latencyFrames: live === null ? null : live.latency_frames,
    modeKey: live === null || live.mode === null ? null : live.mode === 'adaptive' ? 'aes67Page.modeShortAdaptive' : 'aes67Page.modeShortFixed',
    underruns: live === null ? null : live.counters.underruns,
    probeMinMs: live === null || live.probe === null ? null : live.probe.min_ms,
    probeMaxMs: live === null || live.probe === null ? null : live.probe.max_ms,
    lastAdjust: live === null ? null : lastAdjustOf(live),
    diagnostics,
    rawTitle: live !== null && Object.keys(live.reasons).length > 0 ? titleParts.join(' | ') : null
  }
}

/** 整页卡片：设置文件顺序 + 实时独有流（不隐藏任何一路）。 */
export function streamCards(rows: readonly BufferRow[], fallbackRateHz: number | null): StreamCard[] {
  return rows.map((row) => streamCard(row, fallbackRateHz))
}

/** 诊断折叠：页面级（数据来源/年龄/阈值）与各路缺失原因汇总。 */
export interface PageDiagnostics {
  /** 状态文件年龄（毫秒；null = 未知，不编）。 */
  ageMs: number | null
  staleAfterMs: number | null
  /** 页面级原因（中文短句 + 原文）。 */
  lines: DiagnosticLine[]
}

/** 页面级诊断：只收集事实，不做判断。 */
export function pageDiagnostics(
  snapshot: Aes67InputBuffersSnapshot | null,
  cards: readonly StreamCard[]
): PageDiagnostics {
  const lines: DiagnosticLine[] = []
  if (snapshot !== null) {
    const push = (field: string, raw: string | null): void => {
      if (raw === null || raw.trim().length === 0) return
      const human = humanizeReason(raw)
      lines.push({ key: 'page:' + field, field, nameKey: fieldLabelKey(field), shortKey: human.key, raw: human.raw })
    }
    push('reason', snapshot.reason)
    push('streams_reason', snapshot.streams_reason)
    for (const [field, reason] of Object.entries(snapshot.reasons)) push(field, reason)
  }
  for (const card of cards) {
    for (const line of card.diagnostics) lines.push({ ...line, key: 'stream' + String(card.index) + ':' + line.key })
  }
  return {
    ageMs: snapshot === null ? null : snapshot.status_age_ms,
    staleAfterMs: snapshot === null ? null : snapshot.stale_after_ms,
    lines
  }
}

/** 毫秒 -> 两位小数字符串（拿不到 -> — ，不编数值）。 */
export function msText(value: number | null | undefined): string {
  return typeof value === 'number' && Number.isFinite(value) ? value.toFixed(2) + ' ms' : '—'
}

/** 帧数 -> 字符串（拿不到 -> — ）。 */
export function framesText(value: number | null | undefined): string {
  return typeof value === 'number' && Number.isFinite(value) ? String(Math.round(value)) : '—'
}

/** 采样率 -> kHz 字符串（拿不到 -> — ）。 */
export function rateText(hz: number | null | undefined): string {
  if (typeof hz !== 'number' || !Number.isFinite(hz) || hz <= 0) return '—'
  return (hz / 1000).toFixed(hz % 1000 === 0 ? 0 : 1) + ' kHz'
}

/** 计数 -> 字符串（拿不到 -> — ）。 */
export function countText(value: number | null | undefined): string {
  return typeof value === 'number' && Number.isFinite(value) ? String(value) : '—'
}

/** 到达偏差 -> min…max ms（任一端拿不到 -> — ，不拿别的字段补）。 */
export function deviationText(min: number | null, max: number | null): string {
  if (min === null || max === null) return '—'
  return min.toFixed(2) + '…' + max.toFixed(2) + ' ms'
}
