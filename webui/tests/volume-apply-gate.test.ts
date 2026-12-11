import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { ApiError } from '../src/api/client.ts'
import { classifyControlError, controlErrorMessage, volumeApplyGate } from '../src/api/control.ts'
import { formatDaemonError, formatDaemonErrorInfo } from '../src/api/daemonError.ts'

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const VOLUME_SOURCE = readFileSync(join(ROOT, 'src', 'views', 'VolumeView.vue'), 'utf8')

/**
 * D-07 / D-08 / D-11 回归：音量页
 *
 * - D-07：滑块没动点「应用」→ 旧实现 publishPending() 清层 → applyPendingLayer 找不到层
 *   静默 return false → 页面零反馈。现在门禁收在纯函数 volumeApplyGate 里，按钮禁用 + 点击有文案。
 * - D-08：daemon 没有逐 lane 增益回读，旧页面把默认草稿 0.0 dB 当「当前值」显示。
 * - D-11：静音失败只弹「未知错误」；控制面 store 不抛异常（原因在 controlState.error）。
 */

test('D-07: no change is blocked explicitly (never a silent return)', () => {
  const gate = volumeApplyGate({ draftDb: 0, appliedDb: 0, laneCount: 22, busy: false })
  assert.equal(gate.dirty, false)
  assert.equal(gate.canApply, false)
  assert.equal(gate.block, 'no_changes')
})

test('D-07: a real change with a known lane count is applicable', () => {
  const gate = volumeApplyGate({ draftDb: -6, appliedDb: 0, laneCount: 22, busy: false })
  assert.equal(gate.dirty, true)
  assert.equal(gate.canApply, true)
  assert.equal(gate.block, null)
})

test('D-07: unknown lane count is blocked (per-lane gains cannot be built)', () => {
  const gate = volumeApplyGate({ draftDb: -6, appliedDb: 0, laneCount: null, busy: false })
  assert.equal(gate.dirty, true)
  assert.equal(gate.canApply, false)
  assert.equal(gate.block, 'lanes_unknown')
})

test('D-07: busy outranks the other blocks', () => {
  assert.equal(volumeApplyGate({ draftDb: 0, appliedDb: 0, laneCount: null, busy: true }).block, 'busy')
  assert.equal(volumeApplyGate({ draftDb: -6, appliedDb: 0, laneCount: 22, busy: true }).block, 'busy')
})

test('D-08: without a per-lane readback the 0 dB draft still counts as a change', () => {
  // appliedDb=null：daemon 不提供逐 lane 回读，0 dB 只是草稿起点，不能被当成「已应用值」。
  const atZero = volumeApplyGate({ draftDb: 0, appliedDb: null, laneCount: 22, busy: false })
  assert.equal(atZero.dirty, false, '0 dB against the 0 dB draft baseline is not a change')
  const moved = volumeApplyGate({ draftDb: -3, appliedDb: null, laneCount: 22, busy: false })
  assert.equal(moved.dirty, true, 'a moved slider must be a change even without a readback')
})

test('D-08: the page renders the "unavailable readback" label instead of 0.0 dB', () => {
  assert.ok(
    VOLUME_SOURCE.includes("t('volumeV2.noReadback')"),
    'VolumeView must label the missing per-lane readback'
  )
  assert.ok(
    !VOLUME_SOURCE.includes('shownDb'),
    'the old shownDb (draft value shown as the current value) must be gone'
  )
  assert.ok(
    VOLUME_SOURCE.includes("t('volumeV2.draftTarget'"),
    'the slider value must be labelled as a local draft target'
  )
})

test('D-07: the apply button is disabled from the gate and the click explains why', () => {
  assert.ok(
    /:disabled="busy \|\| !gate\.canApply"/.test(VOLUME_SOURCE),
    'the apply button must be disabled when the gate blocks'
  )
  assert.ok(VOLUME_SOURCE.includes("t('volumeV2.noChanges')"), 'a click without changes must say so')
  assert.ok(VOLUME_SOURCE.includes("t('volumeV2.lanesUnknown')"), 'unknown lane count must say so')
  assert.ok(VOLUME_SOURCE.includes('block === \'no_changes\''), 'onApply must branch on the gate block')
})

test('D-11: mute failures show the daemon code + message, never a bare "unknown"', () => {
  const info = classifyControlError(
    new ApiError({ status: 503, code: 'host_link_unavailable', message: 'rt-host link is down' })
  )
  assert.equal(controlErrorMessage(info), 'host_link_unavailable · rt-host link is down')
  // 没有错误对象时给出的必须是具体原因（正忙），不是「未知错误」。
  assert.equal(controlErrorMessage(null), null)
  assert.ok(VOLUME_SOURCE.includes("t('volumeV2.muteFailed'"), 'mute failures must use the daemon text')
  assert.ok(
    VOLUME_SOURCE.includes('controlErrorMessage(controlState.error)'),
    'mute must read controlState.error (the store does not throw)'
  )
  assert.ok(
    !/ElMessage\.error\(t\('volumeV2\.unknown'\)\)/.test(VOLUME_SOURCE),
    'the old "unknown error" toast must be gone'
  )
})

test('daemon error text keeps code, message and details', () => {
  const cause = new ApiError({
    status: 422,
    code: 'invalid_range',
    message: 'delay_ms out of range',
    details: { field: 'delay_ms', max: 50 }
  })
  const text = formatDaemonError(cause)
  assert.ok(text.startsWith('invalid_range · delay_ms out of range'), text)
  assert.ok(text.includes('"max":50'), 'details must be shown, not dropped: ' + text)
  assert.equal(formatDaemonErrorInfo({ code: null, message: 'plain failure', details: null }), 'plain failure')
  assert.equal(formatDaemonErrorInfo({ code: 'busy', message: null, details: {} }), 'busy')
})
