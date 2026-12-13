/**
 * 数字输入草稿状态机（src/lib/numericDraft.ts）单测。
 *
 * 锁住四条口径（与 HANDOFF/20261213-khaen-webui-input-audit 的判据一一对应）：
 * 1. 中间态（`-`、`-.`、`1e`）保留原文，不被清空、不被改写成别的数；
 * 2. 越界值给 out_of_range + clamped（提示用），不静默当 ok；
 * 3. 非法字符给 invalid，且 commit 为 undefined（调用方不得静默回退成旧值）；
 * 4. 空草稿是独立状态（是否等于撤销由调用方决定）。
 */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import {
  applyNumericInput,
  clampToRange,
  draftTextOf,
  draftBlocksCommit,
  formatNumericText,
  isInRange,
  isPendingNumericText,
  readNumericDraft
} from '../src/lib/numericDraft.ts'

test('中间态不写模型、也不改写原文（「输了就消失」的根因）', () => {
  // 注意：'-0.' / '0.' 都是完整数字（Number('0.') === 0），不在中间态里
  for (const pending of ['-', '+', '.', '-.', '1e', '1e+']) {
    const draft = readNumericDraft(pending)
    assert.equal(draft.text, pending, 'draft text must be the raw typed text: ' + pending)
    assert.notEqual(draft.status, 'ok', 'an intermediate keystroke is not a committed number: ' + pending)
    assert.equal(draft.value, null)
  }
  // '-' 是负数输入的第一步：它既不是 invalid 的终态，也不该被当成 0
  assert.equal(readNumericDraft('-').status, 'invalid')
  assert.equal(isPendingNumericText('-'), true)
  assert.equal(isPendingNumericText('-12.5'), false)
  assert.equal(isPendingNumericText(''), false)
})

test('完整数字解析成 ok，负数/小数/指数都认', () => {
  assert.deepEqual(readNumericDraft('-12.5'), { text: '-12.5', status: 'ok', value: -12.5, raw: null, clamped: null })
  assert.equal(readNumericDraft('0').value, 0)
  assert.equal(readNumericDraft('1e3').value, 1000)
  assert.equal(readNumericDraft(' 7 ').value, 7, 'surrounding spaces are tolerated, text is preserved')
  assert.equal(readNumericDraft(' 7 ').text, ' 7 ')
})

test('越界给 out_of_range + clamped，不当成功也不改原文', () => {
  const high = readNumericDraft('999', { min: 1, max: 50 })
  assert.equal(high.status, 'out_of_range')
  assert.equal(high.raw, 999)
  assert.equal(high.clamped, 50)
  assert.equal(high.value, null)
  assert.equal(high.text, '999', 'the typed text is kept so the user can see and fix it')
  const low = readNumericDraft('-60.5', { min: -60, max: 0 })
  assert.equal(low.status, 'out_of_range')
  assert.equal(low.clamped, -60)
  // 整数边界不算越界
  assert.equal(readNumericDraft('50', { min: 1, max: 50 }).status, 'ok')
})

test('非法字符给 invalid，commit 为空（不得静默回退到旧值）', () => {
  const outcome = applyNumericInput('12abc', { min: -60, max: 0 })
  assert.equal(outcome.status, 'invalid')
  assert.equal(outcome.commit, undefined)
  assert.equal(outcome.notice, 'invalid')
  assert.equal(outcome.text, '12abc')
  assert.equal(readNumericDraft('abc').status, 'invalid')
  assert.equal(readNumericDraft('1.2.3').status, 'invalid')
})

test('越界默认夹取写入（并提示），调用方也可以选择不写', () => {
  const clamp = applyNumericInput('999', { min: 1, max: 50 })
  assert.equal(clamp.status, 'out_of_range')
  assert.equal(clamp.commit, 50)
  assert.equal(clamp.notice, 'out_of_range')
  const reject = applyNumericInput('999', { min: 1, max: 50 }, false)
  assert.equal(reject.commit, undefined)
  assert.equal(reject.notice, 'out_of_range')
  const ok = applyNumericInput('-12.5', { min: -60, max: 0 })
  assert.equal(ok.commit, -12.5)
  assert.equal(ok.notice, null)
})

test('空草稿是独立状态：提示交给调用方，脏标记只管 invalid', () => {
  const empty = applyNumericInput('')
  assert.equal(empty.status, 'empty')
  assert.equal(empty.commit, undefined)
  assert.equal(empty.notice, null)
  assert.equal(draftBlocksCommit('invalid'), true)
  assert.equal(draftBlocksCommit('out_of_range'), false)
  assert.equal(draftBlocksCommit('empty'), false)
})

test('draftTextOf：有草稿用原文，没草稿才用模型值（这就是「中间态留在框里」的落点）', () => {
  assert.equal(draftTextOf('-', 7), '-', 'an active draft wins over the model value')
  assert.equal(draftTextOf(undefined, 7), '7')
  assert.equal(draftTextOf(undefined, null), '')
  assert.equal(draftTextOf(undefined, 0), '0')
  assert.equal(draftTextOf('', 7), '', 'an explicit empty draft is not the same as "no draft"')
})

test('格式化与夹取只作用于展示，不制造数值', () => {
  assert.equal(formatNumericText(12.5), '12.5')
  assert.equal(formatNumericText(12), '12')
  assert.equal(formatNumericText(null), '')
  assert.equal(formatNumericText(Number.NaN), '')
  assert.equal(formatNumericText(1 / 3, 2), '0.33')
  assert.equal(clampToRange(5, { min: 0, max: 3 }), 3)
  assert.equal(clampToRange(-5, { min: 0, max: 3 }), 0)
  assert.equal(clampToRange(2, {}), 2)
  assert.equal(isInRange(2, { min: 0, max: 3 }), true)
  assert.equal(isInRange(3.0001, { min: 0, max: 3 }), false)
  assert.equal(isInRange(Number.NaN, { min: 0, max: 3 }), false)
})
