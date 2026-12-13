/**
 * 输入类控件修复的规则测试（2026-12-13 输入缺陷清扫）。
 *
 * 每个用例对应一个被修掉的控件（file:line 见 HANDOFF/20261213-khaen-webui-input-audit/REPORT.md）：
 * - 通道属性页 延迟/电平输入 —— src/components/channelAttrs/ChannelAttrsEditor.vue
 * - 手机「编辑连接」增益面板 —— src/components/routing/ConnectionEditSheet.vue
 * - 手机「添加连接」增益 —— src/components/routing/ConnectionPickerSheet.vue
 * - 路由抽屉增益 / FIR 抽头 —— src/views/RoutingView.vue
 * - 目标曲线最大提升 —— src/views/CalibrationViewV2.vue
 *
 * 组件本身没有 DOM 测试设施（仓库用 node --test 跑纯逻辑），所以规则被抽到
 * src/lib/controlDrafts.ts，这里锁住这些规则；真打字的行为由
 * e2e/tests/webui-inputs-stick.spec.ts 在浏览器里验证。
 */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { applyNumericInput, readNumericDraft } from '../src/lib/numericDraft.ts'
import {
  GAIN_RANGE_DB,
  MAX_BOOST_RANGE_DB,
  TAPS_MIN,
  gainDraftBlocksSave,
  readGainDraft,
  readMaxBoostDraft,
  readTapsDraft
} from '../src/lib/controlDrafts.ts'

/* ---------------------------------------------- 通道属性页：延迟 / 电平 */

test('通道属性页延迟/电平：键入 "-" 不清空、不写模型（旧实现把旧值写回框里）', () => {
  // ChannelAttrsEditor 用的就是 readNumericDraft(text, {}, false) 这条路径
  for (const field of ['delay_ms', 'level_db']) {
    const outcome = applyNumericInput('-', {}, false)
    assert.equal(outcome.text, '-', field + ': the typed "-" must stay in the box')
    assert.equal(outcome.commit, undefined, field + ': an intermediate state must not be committed')
    assert.equal(outcome.notice, 'invalid')
  }
  // 负电平（−12.5 dB）必须真的能写进草稿
  const negative = applyNumericInput('-12.5', {}, false)
  assert.equal(negative.status, 'ok')
  assert.equal(negative.commit, -12.5)
})

test('通道属性页：清空输入框 = 撤销该字段草稿（不是静默回退成旧值）', () => {
  const empty = applyNumericInput('', {}, false)
  assert.equal(empty.status, 'empty')
  assert.equal(empty.commit, undefined)
  assert.equal(empty.notice, null, 'clearing is an explicit undo, not an error')
})

/* ------------------------------------------------- 路由增益（三个入口共用） */

test('路由增益：负增益可以输入（"-" 中间态不打断）', () => {
  for (const step of ['-', '-6', '-6.5']) {
    const draft = readGainDraft(step)
    assert.equal(draft.text, step, 'typed text is preserved: ' + step)
  }
  assert.equal(readGainDraft('-').commit, undefined)
  assert.equal(readGainDraft('-').status, 'invalid')
  assert.equal(readGainDraft('-6.5').commit, -6.5)
})

test('路由增益：越界夹取并给提示（不静默改数）', () => {
  const high = readGainDraft('5')
  assert.equal(high.status, 'out_of_range')
  assert.equal(high.commit, 0)
  assert.equal(high.raw, 5)
  assert.equal(high.clamped, 0)
  assert.equal(high.notice, 'out_of_range')
  assert.equal(high.text, '5', 'the user can still see what they typed')
  const low = readGainDraft('-60.5')
  assert.equal(low.commit, -60)
  assert.equal(low.notice, 'out_of_range')
})

test('路由增益：「不是数字」才拦住保存（越界会夹取所以不拦）', () => {
  assert.equal(gainDraftBlocksSave('--'), true)
  assert.equal(gainDraftBlocksSave('abc'), true)
  assert.equal(gainDraftBlocksSave('5'), false, 'out of range is clamped, not blocked')
  assert.equal(gainDraftBlocksSave(''), false)
  assert.equal(GAIN_RANGE_DB.min, -60)
  assert.equal(GAIN_RANGE_DB.max, 0)
})

/* ------------------------------------------------------- 路由 FIR 抽头 */

test('路由 FIR 抽头：0 / 空 / 小数拦住，不再静默换成默认 512', () => {
  for (const bad of ['0', '', '  ', '1.5', '-8', 'abc']) {
    const draft = readTapsDraft(bad)
    assert.notEqual(draft.status, 'ok', 'invalid taps must not pass: ' + JSON.stringify(bad))
    assert.equal(draft.commit, undefined)
  }
  assert.equal(readTapsDraft('512').commit, 512)
  assert.equal(readTapsDraft('1').commit, 1)
  assert.equal(TAPS_MIN, 1)
})

/* --------------------------------------------- 目标曲线最大提升（V2） */

test('最大提升：空/非数字报错且不写模型（旧实现空串 → 0 dB 静默保存）', () => {
  for (const bad of ['', '  ', '-1', '19', '25', 'abc']) {
    const draft = readMaxBoostDraft(bad)
    assert.notEqual(draft.status, 'ok', 'invalid max boost must not pass: ' + JSON.stringify(bad))
    assert.equal(draft.commit, undefined, 'nothing is silently written for ' + JSON.stringify(bad))
    assert.notEqual(draft.notice, null, 'the page must show a reason for ' + JSON.stringify(bad))
  }
  assert.equal(readMaxBoostDraft('18').commit, 18)
  assert.equal(readMaxBoostDraft('6').commit, 6)
  assert.equal(readMaxBoostDraft('0').commit, 0)
  assert.equal(MAX_BOOST_RANGE_DB.min, 0)
  assert.equal(MAX_BOOST_RANGE_DB.max, 18)
})

test('最大提升：越界不夹取（曲线会写进 daemon，静默裁剪等于改了用户曲线）', () => {
  const over = readMaxBoostDraft('25')
  assert.equal(over.status, 'out_of_range')
  assert.equal(over.commit, undefined, 'out of range must not be clamped into the curve')
  assert.equal(over.clamped, 18, 'the clamped value is only for the message')
  assert.equal(over.notice, 'out_of_range')
})

/**
 * 回归说明性用例：把「旧写法为什么会吃掉输入」钉成断言。
 * 旧实现把数值模型当唯一真相：解析不出有限数就回退到旧值/默认值，再被 :value 写回 DOM。
 */
test('旧写法复现：中间态的 Number() 不是有限数 → 回退旧值（新实现不写模型）', () => {
  const oldStyle = (raw: string, previous: number): number => {
    const parsed = Number(raw)
    return Number.isFinite(parsed) ? parsed : previous
  }
  assert.equal(oldStyle('-', 0), 0, 'a leading minus was rewritten to the previous value (the DOM then showed 0)')
  assert.equal(oldStyle('12abc', -6), -6, 'unparseable text silently kept the old value')
  // 新实现：中间态不写模型（草稿原文留在框里），非法文本只标红
  assert.equal(applyNumericInput('-', {}, false).commit, undefined)
  assert.equal(applyNumericInput('12abc', {}, false).commit, undefined)
})

test('通用：readNumericDraft 对空/中间态/非数字的四种状态不混淆', () => {
  assert.equal(readNumericDraft('').status, 'empty')
  assert.equal(readNumericDraft('-').status, 'invalid')
  assert.equal(readNumericDraft('7').status, 'ok')
  assert.equal(readNumericDraft('7', { min: 8 }).status, 'out_of_range')
})
