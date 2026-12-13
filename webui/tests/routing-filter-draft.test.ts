import { test } from 'node:test'
import assert from 'node:assert/strict'
import {
  DEFAULT_TAPS,
  FIR_TYPE,
  buildFilterPayload,
  filterDraftFrom,
  filterDraftSnapshot,
  withFilterEnabled,
  type FilterDraftState
} from '../src/components/routing/filterDraft.ts'

/**
 * 缺陷（2026-12-13 用户）：滤波「不启用」不该由「频率留空」暗示，必须有显式开关。
 * 这里锁住纯逻辑：开关关 → filter:null 且不校验频率；开关开 → 频率必填；开关切换保留已填字段。
 */

function draft(overrides: Partial<FilterDraftState> = {}): FilterDraftState {
  return { enabled: true, kind: 'low_cut', hzText: '80', algo: 'LR4', tapsText: String(DEFAULT_TAPS), ...overrides }
}

test('开关关：不校验频率，payload 就是 filter:null（频率空着也能应用）', () => {
  const result = buildFilterPayload(draft({ enabled: false, hzText: '', tapsText: '' }), 48000)
  assert.deepEqual(result, { ok: true, filter: null })
})

test('开关关：即使频率写着非法值也不拦（照样 filter:null）', () => {
  const result = buildFilterPayload(draft({ enabled: false, hzText: 'abc' }), 48000)
  assert.equal(result.ok, true)
  assert.equal(result.filter, null)
})

test('开关开：频率空着必须报 hz_required（不再拿留空表示不启用）', () => {
  const result = buildFilterPayload(draft({ hzText: '' }), 48000)
  assert.deepEqual(result, { ok: false, filter: null, error: 'hz_required' })
})

test('开关开：非数字 / 0 / 负数都是 hz_invalid', () => {
  for (const hzText of ['abc', '0', '-5', 'NaN']) {
    const result = buildFilterPayload(draft({ hzText }), 48000)
    assert.equal(result.ok, false, hzText)
    assert.equal(result.error, 'hz_invalid', hzText)
  }
})

test('开关开：频率必须小于采样率一半；采样率未知时不做上限判断', () => {
  const high = buildFilterPayload(draft({ hzText: '24000' }), 48000)
  assert.deepEqual(high, { ok: false, filter: null, error: 'hz_too_high' })
  const unknownRate = buildFilterPayload(draft({ hzText: '30000' }), null)
  assert.equal(unknownRate.ok, true)
  assert.equal(unknownRate.filter?.hz, 30000)
})

test('开关开 + IIR：payload 带 kind/hz/filter_type/mode，taps 为 null', () => {
  const result = buildFilterPayload(draft({ kind: 'high_cut', algo: 'BW2', hzText: '120' }), 48000)
  assert.deepEqual(result.filter, { kind: 'high_cut', hz: 120, filter_type: 'BW2', mode: 'iir', taps: null })
})

test('开关开 + FIR：抽头数必须是正整数；合法时 mode=fir / filter_type=LR4', () => {
  for (const tapsText of ['', '0', '-1', '1.5', 'abc']) {
    const bad = buildFilterPayload(draft({ algo: 'FIR', tapsText }), 48000)
    assert.equal(bad.ok, false, tapsText)
    assert.equal(bad.error, 'taps_invalid', tapsText)
  }
  const ok = buildFilterPayload(draft({ algo: 'FIR', tapsText: '2048' }), 48000)
  assert.deepEqual(ok.filter, { kind: 'low_cut', hz: 80, filter_type: FIR_TYPE, mode: 'fir', taps: 2048 })
})

test('频率原文被 v-model 转成 number 时也能正常计算（视图绑的是 type=number）', () => {
  const result = buildFilterPayload(draft({ hzText: 80 as unknown as string }), 48000)
  assert.equal(result.ok, true)
  assert.equal(result.filter?.hz, 80)
  const snapshot = filterDraftSnapshot(draft({ hzText: 90 as unknown as string }))
  assert.equal(typeof snapshot.hzText, 'string')
  assert.equal(snapshot.hzText, '90')
})

test('打开已有滤波：开关默认开，频率/算法/抽头回填', () => {
  const state = filterDraftFrom({ kind: 'high_cut', hz: 63.5, filter_type: 'LR4', mode: 'fir', taps: 512 }, null)
  assert.deepEqual(state, {
    enabled: true,
    kind: 'high_cut',
    hzText: '63.5',
    algo: 'FIR',
    tapsText: '512'
  })
})

test('打开没有滤波的格子：开关默认关，并沿用上次填过的值（下次打开还在）', () => {
  const cached = { kind: 'low_cut' as const, hzText: '90', algo: 'LR4', tapsText: String(DEFAULT_TAPS) }
  const state = filterDraftFrom(null, cached)
  assert.deepEqual(state, { enabled: false, ...cached })
})

test('关掉开关再打开：频率 / 类型 / 算法 / 抽头全部保留', () => {
  const before = draft({ kind: 'high_cut', hzText: '35.5', algo: 'FIR', tapsText: '4096' })
  const saved = filterDraftSnapshot(before)
  const off = withFilterEnabled(before, false)
  assert.deepEqual(filterDraftSnapshot(off), saved)
  const backOn = withFilterEnabled(off, true)
  assert.deepEqual(backOn, before)
  // 关掉后仍然可以应用（写 filter:null），再打开后还是同一组值
  assert.deepEqual(buildFilterPayload(off, 48000), { ok: true, filter: null })
})
