import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { dirname, resolve } from 'node:path'
import type { Aes67InputBuffer, Aes67InputBuffersSnapshot } from '../src/api/aes67.ts'
import { bufferRow, type BufferRow } from '../src/components/aes67/bufferState.ts'
import {
  CATEGORY_KEYS,
  DIAGNOSTIC_RAW_LIMIT,
  categoryOf,
  countText,
  deviationText,
  fieldLabelKey,
  framesText,
  humanizeReason,
  lastAdjustOf,
  msText,
  pageDiagnostics,
  rateText,
  streamCard,
  streamCards,
  streamStatus
} from '../src/components/aes67/display.ts'
import zh from '../src/i18n/messages/aes67.zh-CN.ts'
import en from '../src/i18n/messages/aes67.en-US.ts'

const HERE = dirname(fileURLToPath(import.meta.url))

/** 一条完整的实时缓冲（默认全有值；按需覆盖成 null 看渲染）。 */
function live(overrides: Partial<Aes67InputBuffer> = {}): Aes67InputBuffer {
  const base: Aes67InputBuffer = {
    stream_id: '239.69.16.150:5004',
    stream_id_reason: null,
    mode: 'adaptive',
    mode_reason: null,
    mode_source: 'config',
    mode_source_reason: null,
    target_ms: 4,
    target_ms_reason: null,
    latency_frames: 192,
    latency_frames_reason: null,
    starting: false,
    starting_reason: null,
    probe: { min_ms: -0.44, max_ms: 1.12, samples: 92134 },
    probe_reason: null,
    alignment: null,
    alignment_reason:
      'cross-stream alignment needs per-stream SDP ts-refclk/mediaclk plus a locked PTP clock; the runtime input table carries neither (PTP is NOT_WIRED in this build), so no group is invented',
    adjustments: [],
    adjustments_reason: null,
    adjustments_count: 0,
    adjustments_count_reason: null,
    counters: {
      underruns: 2,
      underruns_reason: null,
      underruns_after_decrease: 0,
      underruns_after_decrease_reason: null,
      not_due: null,
      not_due_reason: 'no not-due status on this path',
      skips: null,
      skips_reason: 'no skipped setpoint on this path'
    },
    counters_reason: null,
    reasons: {
      alignment:
        'cross-stream alignment needs per-stream SDP ts-refclk/mediaclk plus a locked PTP clock; the runtime input table carries neither (PTP is NOT_WIRED in this build), so no group is invented'
    }
  }
  return { ...base, ...overrides }
}

function settingsStream(name = 'NSP-FLP01 flow0') {
  return {
    group: '239.69.16.150',
    port: 5004,
    payload_type: 98,
    channels: 6,
    jitter_frames: null,
    mode: 'adaptive' as const,
    latency_ms: null,
    name
  }
}

function rowWith(live_: Aes67InputBuffer | null, name?: string): BufferRow {
  return bufferRow(live_, settingsStream(name), { index: 0, settingsIndex: 0, liveIndex: 0 })
}

/* --------------------------------------------------- 原因原文 -> 人话（核心纪律） */

test('categoryOf: every known backend reason family lands in a registered category', () => {
  const cases: Array<[string, string]> = [
    ['PTP is NOT_WIRED in this build', 'ptp'],
    ['cross-stream alignment needs per-stream SDP ts-refclk ... locked PTP clock', 'ptp'],
    ['the running rt-host predates the T311d adjustment-record fields', 'version'],
    ['the rt-host status file reports an unsupported schema khaen-rt-status/v2', 'version'],
    ['the calibration backend is disabled by configuration (KHAEN_CAL_BACKEND=off)', 'unsupported'],
    ['this op is not implemented in this build', 'unsupported'],
    ['the rt-host status file /var/lib/khaen/rt-host-status.json is stale: status_age_ms=31000 > 30000', 'stale'],
    ['the rt-host status file does not report input_buffers', 'missing'],
    ['no probe window yet', 'pending'],
    ['', 'unknown'],
    ['something entirely new from a future upstream', 'unknown']
  ]
  for (const [raw, expected] of cases) {
    assert.equal(categoryOf(raw), expected, 'category of ' + JSON.stringify(raw))
  }
})

test('humanizeReason: returns a registered short-phrase key and keeps the original text', () => {
  const long =
    'cross-stream alignment needs per-stream SDP ts-refclk/mediaclk plus a locked PTP clock; the runtime input table carries neither (PTP is NOT_WIRED in this build), so no group is invented'
  const human = humanizeReason(long)
  assert.equal(human.category, 'ptp')
  assert.equal(human.key, CATEGORY_KEYS.ptp)
  assert.equal(human.raw, long)

  const empty = humanizeReason(null)
  assert.equal(empty.key, CATEGORY_KEYS.unknown)
  assert.equal(empty.raw, null)
})

test('every reason/category key exists in both zh-CN and en-US', () => {
  const allKeys = [
    ...Object.values(CATEGORY_KEYS),
    'aes67Page.modeShortAdaptive',
    'aes67Page.modeShortFixed',
    'aes67Page.statusFlowing',
    'aes67Page.statusStarting',
    'aes67Page.statusNoData',
    'aes67Page.whyUnderrun',
    'aes67Page.whyDeficit',
    'aes67Page.whyDrain',
    'aes67Page.whyFloor',
    'aes67Page.whyStartup',
    'aes67Page.whyUnknown',
    'aes67Page.bufferAdjustReasonStartup',
    'aes67Page.bufferAdjustReasonRaise',
    'aes67Page.bufferAdjustReasonLower',
    'aes67Page.bufferAdjustReasonUnknown',
    'aes67Page.cardChannelsRate',
    'aes67Page.cardBuffer',
    'aes67Page.cardCounters',
    'aes67Page.cardLastAdjust',
    'aes67Page.secondsAgo',
    'aes67Page.whenJustNow',
    'aes67Page.whenUnknown',
    'aes67Page.viewLogs'
  ]
  const flatten = (node: unknown, prefix = ''): Set<string> => {
    const out = new Set<string>()
    if (typeof node !== 'object' || node === null) return out
    for (const [key, value] of Object.entries(node as Record<string, unknown>)) {
      const path = prefix.length === 0 ? key : prefix + '.' + key
      if (typeof value === 'string') out.add(path)
      else for (const child of flatten(value, path)) out.add(child)
    }
    return out
  }
  const zhKeys = flatten(zh)
  const enKeys = flatten(en)
  for (const key of allKeys) {
    assert.ok(zhKeys.has(key), 'zh-CN 缺 key ' + key)
    assert.ok(enKeys.has(key), 'en-US 缺 key ' + key)
  }
})

test('fieldLabelKey: known daemon field paths get a Chinese name key, unknown ones stay raw', () => {
  assert.equal(fieldLabelKey('alignment'), 'aes67Page.fieldAlignment')
  assert.equal(fieldLabelKey('counters.underruns'), 'aes67Page.fieldUnderruns')
  assert.equal(fieldLabelKey('adjustments[0].at_ns'), 'aes67Page.fieldAdjustments')
  assert.equal(fieldLabelKey('some_future_field'), null)
})

/* ------------------------------------------------------------- 卡片正文模型 */

test('streamCard: live stream becomes a short three-line card, raw English only in diagnostics', () => {
  const card = streamCard(rowWith(live()), 48000)
  assert.equal(card.statusKey, 'aes67Page.statusFlowing')
  assert.equal(card.statusTone, 'ok')
  assert.equal(card.channelCount, 6)
  assert.equal(card.rateHz, 48000)
  assert.equal(card.modeKey, 'aes67Page.modeShortAdaptive')
  assert.equal(card.underruns, 2)
  // 正文里没有英文原文（原文只可能在 diagnostics / title）
  const body = [card.label, String(card.channelCount), String(card.rateHz), String(card.underruns)].join(' ')
  assert.ok(!/cross-stream alignment/.test(body))
  // 诊断里有中文短名 + 中文短句 + 原文
  assert.ok(card.diagnostics.length >= 1)
  const alignment = card.diagnostics.find((line) => line.field === 'alignment')
  assert.ok(alignment !== undefined)
  assert.equal(alignment?.nameKey, 'aes67Page.fieldAlignment')
  assert.equal(alignment?.shortKey, CATEGORY_KEYS.ptp)
  assert.ok((alignment?.raw ?? '').includes('cross-stream alignment'))
})

test('streamCard: no live data -> status 无数据, every value unknown, no explanation in body', () => {
  const card = streamCard(rowWith(null, 'flow3'), 48000)
  assert.equal(card.statusKey, 'aes67Page.statusNoData')
  assert.equal(card.statusTone, 'idle')
  assert.equal(card.targetMs, null)
  assert.equal(card.latencyFrames, null)
  assert.equal(card.underruns, null)
  assert.equal(card.lastAdjust, null)
  assert.equal(card.diagnostics[0]?.shortKey, CATEGORY_KEYS.missing)
})

test('streamStatus: starting is 预热中, missing is 无数据, otherwise 收流中', () => {
  assert.equal(streamStatus(live({ starting: true })).key, 'aes67Page.statusStarting')
  assert.equal(streamStatus(live()).key, 'aes67Page.statusFlowing')
  assert.equal(streamStatus(null).key, 'aes67Page.statusNoData')
  // 有这条流但核心字段全缺：不许用绿点「收流中」骗人
  assert.equal(
    streamStatus(live({ mode: null, target_ms: null, latency_frames: null, starting: null })).key,
    'aes67Page.statusPartial'
  )
})

test('lastAdjustOf: newest adjustment becomes one short line (seconds, direction, frames, cause)', () => {
  const card = streamCard(
    rowWith(
      live({
        adjustments: [
          {
            before_frames: 192,
            after_frames: 240,
            reason: 'raise',
            at_ns: 1_000_000_000,
            cause: 'underrun_raise',
            cause_reason: null,
            deficit_frames: 48,
            deficit_frames_reason: null,
            floor_frames: 240,
            floor_frames_reason: null
          },
          {
            before_frames: 240,
            after_frames: 288,
            reason: 'raise',
            at_ns: 1_700_000_000,
            cause: 'deficit_raise',
            cause_reason: null,
            deficit_frames: 96,
            deficit_frames_reason: null,
            floor_frames: 288,
            floor_frames_reason: null
          }
        ],
        adjustments_count: 2
      })
    ),
    48000
  )
  assert.ok(card.lastAdjust !== null)
  assert.equal(card.lastAdjust?.dirKey, 'aes67Page.bufferAdjustReasonRaise')
  assert.equal(card.lastAdjust?.fromFrames, 240)
  assert.equal(card.lastAdjust?.toFrames, 288)
  assert.equal(card.lastAdjust?.whyKey, 'aes67Page.whyDeficit')
  // 单调钟只有相对秒数：最新一条是 0，不编墙钟时间
  assert.equal(card.lastAdjust?.whenSeconds, 0)
})

test('diagnostics are capped: raw original text never floods the page', () => {
  const reasons: Record<string, string> = {}
  for (let index = 0; index < 9; index += 1) reasons['field' + String(index)] = 'the rt-host status file does not report field' + String(index)
  const card = streamCard(rowWith(live({ reasons })), 48000)
  assert.ok(card.diagnostics.length <= DIAGNOSTIC_RAW_LIMIT)
})

test('pageDiagnostics: page-level reasons are short phrases with raw kept for the fold', () => {
  const snapshot: Aes67InputBuffersSnapshot = {
    schema: 'khaen-aes67-input-buffers/v1',
    available: false,
    source: 'file',
    path: '/var/lib/khaen/rt-host-status.json',
    status_at: null,
    status_age_ms: 776,
    stale_after_ms: 30000,
    input_mode: 'aes67',
    reason: 'the rt-host status file (khaen-rt-status/v1) does not report input_buffers',
    streams_reason: null,
    streams: [],
    reasons: {}
  }
  const result = pageDiagnostics(snapshot, [])
  assert.equal(result.ageMs, 776)
  assert.equal(result.staleAfterMs, 30000)
  assert.equal(result.lines.length, 1)
  assert.equal(result.lines[0]?.shortKey, CATEGORY_KEYS.missing)
  assert.ok((result.lines[0]?.raw ?? '').includes('does not report input_buffers'))
})

test('unknown values render as an em dash, never as an invented number', () => {
  assert.equal(msText(null), '—')
  assert.equal(framesText(null), '—')
  assert.equal(rateText(null), '—')
  assert.equal(countText(null), '—')
  assert.equal(deviationText(null, 1.2), '—')
  assert.equal(msText(4), '4.00 ms')
  assert.equal(rateText(48000), '48 kHz')
  assert.equal(deviationText(-0.44, 1.12), '-0.44…1.12 ms')
})

test('streamCards keeps every stream (configured + live-only) in order', () => {
  const rows = [
    bufferRow(live(), settingsStream('a'), { index: 0, settingsIndex: 0, liveIndex: 0 }),
    bufferRow(live({ stream_id: '239.69.16.151:5004' }), null, { index: 1, settingsIndex: null, liveIndex: 1 })
  ]
  const cards = streamCards(rows, 48000)
  assert.equal(cards.length, 2)
  assert.equal(cards[0]?.settingsIndex, 0)
  assert.equal(cards[1]?.settingsIndex, null)
})

/* ------------------------------------------------------- 模板守卫（不许裸原文） */

test('guard: Aes67View body never interpolates a raw reason; raw text only inside the diagnostics fold', () => {
  const template = readFileSync(resolve(HERE, '..', 'src', 'views', 'Aes67View.vue'), 'utf8')
  const diagAt = template.indexOf('data-testid="diagnostics"')
  assert.ok(diagAt > 0, '页面必须有「诊断」折叠（data-testid="diagnostics"）')
  const body = template.slice(0, diagAt)
  // 正文（诊断折叠之前）不许出现 reason/raw 的插值
  const forbidden = [/\{\{[^}]*\bcellReason\b/, /\{\{[^}]*\breasonRaw\b/, /\{\{[^}]*\braw\b/, /\{\{[^}]*\.adjustments\b/]
  for (const pattern of forbidden) {
    assert.equal(pattern.test(body), false, '正文出现了原文插值：' + pattern)
  }
  // 原文只允许出现在诊断折叠内（诊断之后）
  const after = template.slice(diagAt)
  assert.ok(after.includes('line.raw'), '诊断折叠里要能看到后端原文')
  // 流名原文只允许进 title 属性
  assert.equal(/\{\{\s*card\.rawTitle/.test(template), false)
})

test('guard: the recent-adjustment column is gone (no table cell for it)', () => {
  const template = readFileSync(resolve(HERE, '..', 'src', 'views', 'Aes67View.vue'), 'utf8')
  assert.equal(template.includes('aes67Page.bufferAdjustments'), false, '「最近调整」整列必须删除')
  assert.equal(template.includes('visibleAdjustments'), false, '不能再铺调整历史')
})
