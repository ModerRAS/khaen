import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { ApiError } from '../src/api/client.ts'
import { classifyControlError, controlErrorMessage, volumeApplyGate } from '../src/api/control.ts'
import { formatDaemonError, formatDaemonErrorInfo } from '../src/api/daemonError.ts'
import { VOLUME_DB_MAX, VOLUME_DB_MIN, formatDb, isSilentDb } from '../src/api/volume.ts'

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

test('D-030: the page is one master-volume slider + mute switch (no per-lane draft, no protocol jargon)', () => {
  // 一个 range 滑块，范围由 api/volume 的常量给出（-60…0，上限恒为 0）。
  assert.ok(
    VOLUME_SOURCE.includes('type="range"'),
    'the page must render exactly one master-volume slider'
  )
  assert.ok(
    VOLUME_SOURCE.includes(':min="sliderMin"') && VOLUME_SOURCE.includes(':max="sliderMax"'),
    'the slider bounds must come from the shared -60…0 dB constants'
  )
  // 旧页面形态与协议术语必须消失。
  for (const gone of [
    'prepareVolume',
    'commitControlDraft',
    'surface',
    'DraftReview',
    'volumeV2.noReadback',
    'volumeV2.draftTarget',
    'volumeV2.levelDeviation',
    'volumeV2.lanesUnknown'
  ]) {
    assert.ok(!VOLUME_SOURCE.includes(gone), 'the old per-lane draft machinery must be gone: ' + gone)
  }
  // 静音是独立开关（复用既有 program_mute），不是音量 0。
  assert.ok(
    VOLUME_SOURCE.includes("t('volumeV2.muteTitle')") && VOLUME_SOURCE.includes('putVolumeMuted'),
    'the mute switch must go through the existing mute op'
  )
})

test('D-030: the shared range is exactly -60…0 dB and never above 0 anywhere', () => {
  // 上限恒为 0（软件内只减不增）；下限 -60（该值及以下 = 静音）。
  assert.equal(VOLUME_DB_MAX, 0, 'the master volume ceiling is a fixed 0 dB')
  assert.equal(VOLUME_DB_MIN, -60, 'the master volume floor is -60 dB')
  assert.ok(VOLUME_DB_MAX <= 0, 'no path may expose a positive dB limit')
  // 页面导入的就是这两个常量（不在页面里另写一份魔数）。
  assert.ok(/import \{[^}]*VOLUME_DB_MIN[^}]*\} from '@\/api\/volume'/.test(VOLUME_SOURCE))
})

test('D-08: an unreadable readback is labelled, never shown as 0.0 dB', () => {
  // 大字只有当回读存在时才格式化；不可读时显示明确的“不可读”，不是 0.0 dB。
  assert.ok(
    VOLUME_SOURCE.includes("appliedDb === null ? t('volumeV2.unreadable') : formatDb(appliedDb)"),
    'the big value must branch on the readback, not fall back to 0 dB'
  )
  assert.ok(
    VOLUME_SOURCE.includes("t('volumeV2.unavailableReason'"),
    'the daemon reason must be shown next to the unreadable value'
  )
  // 滑块在没有回读时禁用（不能拿默认值假装是当前值）。
  assert.ok(
    /:disabled="!available \|\| busy"/.test(VOLUME_SOURCE),
    'the slider must be disabled while the current value is unreadable'
  )
})

test('dB text is exact: 0 dB, minus sign, and -60 dB silence', () => {
  assert.equal(formatDb(0), '0.0 dB')
  assert.equal(formatDb(-6), '\u22126.0 dB', 'the display must use a real minus sign (U+2212)')
  assert.equal(formatDb(-60), '\u221260.0 dB')
  assert.equal(formatDb(-60.4), '\u221260.4 dB')
  assert.equal(formatDb(Number.NaN), '—')
  assert.equal(isSilentDb(-60), true, '-60 dB and below is silence')
  assert.equal(isSilentDb(-60.4), true)
  assert.equal(isSilentDb(-59.9), false)
  assert.equal(isSilentDb(0), false)
})
test('D-07/D-030: the apply button is disabled unless there is a local change', () => {
  assert.ok(
    /:disabled="!available \|\| busy \|\| !dirty"/.test(VOLUME_SOURCE),
    'the apply button must be disabled when there is nothing to apply or the value is unreadable'
  )
  assert.ok(
    VOLUME_SOURCE.includes(':loading="busy"'),
    'the apply button must show the in-flight state'
  )
})

test('D-11: failures show the daemon code + message, never a bare "unknown"', () => {
  const info = classifyControlError(
    new ApiError({ status: 503, code: 'host_link_unavailable', message: 'rt-host link is down' })
  )
  assert.equal(controlErrorMessage(info), 'host_link_unavailable · rt-host link is down')
  // details 也属于 daemon 原文：控制面失败与其它页面一样摊成 code · message · details。
  const withDetails = classifyControlError(
    new ApiError({
      status: 503,
      code: 'host_link_unavailable',
      message: 'rt-host link is down',
      details: { op: 'surface', socket: '/run/khaen/rt-host.sock' }
    })
  )
  assert.equal(
    controlErrorMessage(withDetails),
    'host_link_unavailable · rt-host link is down · {"op":"surface","socket":"/run/khaen/rt-host.sock"}'
  )
  // 没有错误对象时给出的必须是具体原因（正忙），不是「未知错误」。
  assert.equal(controlErrorMessage(null), null)
  // 新页面只用 daemon 原文（formatDaemonError 摊平 code · message），失败提示带 i18n 外壳。
  assert.ok(
    VOLUME_SOURCE.includes("t('volumeV2.failed'"),
    'failures must be rendered with the daemon text'
  )
  assert.ok(
    VOLUME_SOURCE.includes('formatDaemonError(cause)'),
    'the page must keep the daemon code + message text'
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

test('layout-quality: volume daemon English diagnostics live only inside collapsed details', () => {
  // T418：volume 页正文不得出现 daemon 的长英文原文（layout-quality 硬判据），
  // 但原文不能丢（D-11）：可见文案用本地化提示，英文原文只进 <details>。
  const levelStart = VOLUME_SOURCE.indexOf('<p v-if="!available" class="aux-text level__reason"')
  assert.notEqual(levelStart, -1, 'unavailable reason block must exist')
  const levelEnd = VOLUME_SOURCE.indexOf('<input', levelStart)
  const levelBlock = VOLUME_SOURCE.slice(levelStart, levelEnd)
  const levelVisible = levelBlock.slice(0, levelBlock.indexOf('<details'))
  assert.equal(/reasonText\s*\}\}/.test(levelVisible), false, 'visible unavailable reason must not print raw reasonText')
  assert.ok(levelVisible.includes("t('volumeV2.reasonSeeDetails')"), 'visible line must point to the folded details')
  assert.ok(
    levelBlock.includes('<details v-if="reasonText !== null" class="volume-raw level__raw">'),
    'raw reasonText must be inside a details element'
  )
  assert.ok(levelBlock.includes('{{ reasonText }}'), 'raw reasonText must still be shown inside details')

  const restoreStart = VOLUME_SOURCE.indexOf('<PanelCard class="span-12" title-key="volumeV2.restore.title">')
  assert.notEqual(restoreStart, -1, 'restore card must exist')
  const restoreBlock = VOLUME_SOURCE.slice(restoreStart, VOLUME_SOURCE.indexOf('</PanelCard>', restoreStart))
  const rawStart = restoreBlock.indexOf('<details v-if="restoreRawRows.length > 0"')
  assert.notEqual(rawStart, -1, 'restore raw details must exist')
  const restoreVisible = restoreBlock.slice(0, rawStart)
  assert.equal(/blockedReasonText\s*\}\}/.test(restoreVisible), false, 'visible blocked reason must not print raw English')
  assert.equal(/daemonDetailText\s*\}\}/.test(restoreVisible), false, 'visible daemon detail must not print raw English')
  assert.ok(restoreVisible.includes("t('volumeV2.restore.reasonSeeDetails')"))
  assert.ok(restoreVisible.includes("t('volumeV2.restore.detailSeeDetails')"))
  assert.ok(restoreBlock.includes('{{ row.text }}'), 'raw restore texts must be rendered inside details')
  assert.ok(VOLUME_SOURCE.includes("add(t('volumeV2.restore.reasonLabel'), blockedReasonText.value)"))
  assert.ok(VOLUME_SOURCE.includes("add(t('volumeV2.restore.detailLabel'), daemonDetailText.value)"))
})
