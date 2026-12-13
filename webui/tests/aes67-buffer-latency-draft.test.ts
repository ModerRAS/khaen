import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import {
  BUFFER_LATENCY_MAX_MS,
  BUFFER_LATENCY_MIN_MS,
  changedEdit,
  latencyInputOutcome,
  latencyValid
} from '../src/components/aes67/bufferState.ts'
import type { Aes67InputSettings } from '../src/api/aes67.ts'

/**
 * 回归：AES67「缓冲设置 → 目标延迟（ms）输完就消失」（用户 2026-12-13 实测）。
 *
 * 根因：输入框当时绑定「单向 :value + 每次 @update:model-value 回写草稿」，
 * el-input-number 在输入中间态会 emit null/undefined，草稿被写成 null，:value 立刻把输入框清空。
 *
 * 现在锁死三件事：
 *  1. 输入中间态（null/undefined/NaN）**不写草稿**（latencyInputOutcome -> keep）；
 *  2. 越界输入夹到 1–50 ms，并置 clamped=true 让页面给可见提示（不许静默改）；
 *  3. 提交时机是 @change（失焦/回车/步进），不是每次按键；清空必须走显式的「用自适应默认」按钮。
 */
const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const VIEW = readFileSync(join(ROOT, 'src', 'views', 'Aes67View.vue'), 'utf8')

function latencyInputBlock(): string {
  const start = VIEW.indexOf('data-testid="buffer-latency-input"')
  assert.ok(start > 0, 'the buffer latency input must carry data-testid="buffer-latency-input"')
  return VIEW.slice(start, start + 900)
}

test('输入中间态（null/undefined/NaN）不写草稿：keep 而不是清空', () => {
  for (const raw of [null, undefined, Number.NaN, Number.POSITIVE_INFINITY, Number.NEGATIVE_INFINITY]) {
    const outcome = latencyInputOutcome(raw as number | null | undefined)
    assert.equal(outcome.kind, 'keep', 'raw=' + String(raw) + ' must not touch the draft')
  }
})

test('正常值原样写入草稿（12.5 这种 0.5 步进值不许被取整）', () => {
  const outcome = latencyInputOutcome(12.5)
  assert.deepEqual(outcome, { kind: 'set', value: 12.5, clamped: false })
  assert.equal(latencyValid(12.5), true)
})

test('越界输入夹到边界并置 clamped（供页面显示可见提示，不静默改）', () => {
  assert.deepEqual(latencyInputOutcome(999), { kind: 'set', value: BUFFER_LATENCY_MAX_MS, clamped: true })
  assert.deepEqual(latencyInputOutcome(0.5), { kind: 'set', value: BUFFER_LATENCY_MIN_MS, clamped: true })
  assert.deepEqual(latencyInputOutcome(-3), { kind: 'set', value: BUFFER_LATENCY_MIN_MS, clamped: true })
  // 边界本身不算越界
  assert.deepEqual(latencyInputOutcome(BUFFER_LATENCY_MIN_MS), { kind: 'set', value: BUFFER_LATENCY_MIN_MS, clamped: false })
  assert.deepEqual(latencyInputOutcome(BUFFER_LATENCY_MAX_MS), { kind: 'set', value: BUFFER_LATENCY_MAX_MS, clamped: false })
})

test('串起来：中间态不动草稿，随后 12.5 进草稿，保存只发这一路 latency_ms', () => {
  const draft = { mode: 'fixed' as const, latencyMs: 8 }
  const intermediate = latencyInputOutcome(null)
  if (intermediate.kind === 'set') draft.latencyMs = intermediate.value
  assert.equal(draft.latencyMs, 8, 'clearing the input widget must not wipe the draft')

  const typed = latencyInputOutcome(12.5)
  assert.equal(typed.kind, 'set')
  if (typed.kind === 'set') draft.latencyMs = typed.value

  const settings: Aes67InputSettings = {
    schema: 'khaen-aes67-input/v1',
    streams: [
      { group: '239.1.1.1', port: 5004, payload_type: 96, channels: 2, map: [0, 1], jitter_frames: 192, mode: 'fixed', latency_ms: 8, name: 'a' },
      { group: '239.1.1.2', port: 5004, payload_type: 96, channels: 2, map: [0, 1], jitter_frames: 192, mode: 'fixed', latency_ms: 8, name: 'b' }
    ]
  } as unknown as Aes67InputSettings
  const edit = changedEdit(settings, 0, draft)
  assert.deepEqual(edit, { latencyMs: 12.5 }, 'only the touched stream/field may travel to PUT /api/aes67/input')
})

test('模板：延迟输入按 @change 提交，且没有 @update:model-value 回写', () => {
  const block = latencyInputBlock()
  assert.ok(block.includes(':model-value="draftLatency('), 'the input must be bound one-way to the draft')
  assert.ok(/@change="\(value: number \| null \| undefined\) => onBufferLatency\(/.test(block), 'commit on @change')
  assert.ok(!block.includes('@update:model-value'), 'per-keystroke writes are exactly what broke this field')
})

test('处理函数对 keep 分支提前返回（不写草稿）；越界走可见提示键', () => {
  const start = VIEW.indexOf('function onBufferLatency(')
  assert.ok(start > 0)
  const body = VIEW.slice(start, start + 1400)
  assert.ok(body.includes('latencyInputOutcome(value)'), 'must go through the pure helper')
  assert.ok(body.includes("if (outcome.kind === 'keep') return"), 'intermediate input must return early')
  assert.ok(body.includes('bufferLatencyClamped'), 'clamping must surface a visible notice')
})

test('越界提示基于**原始键入值**（el-input-number 会先夹再 emit，只看 @change 会变成静默改值）', () => {
  assert.ok(
    VIEW.includes('@input="(value: string | number | null | undefined) => onBufferLatencyTyping('),
    'the raw keystroke text must be recorded on @input'
  )
  const typing = VIEW.slice(VIEW.indexOf('function onBufferLatencyTyping('), VIEW.indexOf('function onBufferLatencyTyping(') + 600)
  assert.ok(typing.includes('bufferLatencyRawInput.value = {'), 'the raw text must be stored per row')
  const handler = VIEW.slice(VIEW.indexOf('function onBufferLatency('), VIEW.indexOf('function onBufferLatency(') + 1600)
  assert.ok(handler.includes('Number.parseFloat(bufferLatencyRawInput.value[settingsIndex]'), 'the clamp detection must read the raw typed number')
  assert.ok(handler.includes('typedOutOfRange'), 'out-of-range detection must be explicit')
  assert.ok(handler.includes('raw: String(Number.isFinite(typed) ? typed : value)'), 'the notice must report what the user actually typed')
})

test('显式的清除入口存在（不能只靠删空输入框）', () => {
  assert.ok(VIEW.includes('function clearBufferLatency('), 'a dedicated clear handler must exist')
  assert.ok(VIEW.includes('data-testid="buffer-latency-clear"'), 'the clear action must be a real button')
  const body = VIEW.slice(VIEW.indexOf('function clearBufferLatency('), VIEW.indexOf('function clearBufferLatency(') + 900)
  assert.ok(body.includes('draft.latencyMs = null'), 'clear means "no explicit latency", not 0')
  assert.ok(body.includes('bufferLatencyCleared'), 'clearing must be confirmed to the user')
})

test('保存成功后草稿重置会清掉行内提示（提示不能滞留）', () => {
  const start = VIEW.indexOf('function resetBufferDrafts(')
  assert.ok(start > 0)
  const body = VIEW.slice(start, start + 600)
  assert.ok(body.includes('bufferLatencyNotice.value = {}'), 'stale clamp/clear notices must be dropped on draft reset')
})

test('新增的 4 个 i18n 键在 zh-CN / en-US 都有（含插值占位）', () => {
  const zh = readFileSync(join(ROOT, 'src', 'i18n', 'messages', 'aes67.zh-CN.ts'), 'utf8')
  const en = readFileSync(join(ROOT, 'src', 'i18n', 'messages', 'aes67.en-US.ts'), 'utf8')
  for (const [file, text] of [['zh', zh], ['en', en]] as const) {
    for (const key of ['bufferLatencyClear', 'bufferLatencyClearHint', 'bufferLatencyCleared']) {
      assert.ok(new RegExp('\\b' + key + '\\s*:').test(text), file + ' missing ' + key)
    }
    assert.ok(/bufferLatencyClamped\s*:\s*'[^']*\{raw\}[^']*\{min\}[^']*\{max\}[^']*\{value\}/.test(text), file + ' clamped message must interpolate raw/min/max/value')
  }
})
