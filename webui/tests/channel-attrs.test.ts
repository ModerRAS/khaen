import { test } from 'node:test'
import assert from 'node:assert/strict'
import { ApiError } from '../src/api/client.ts'
import { CURRENT_IIR_COEFFS_REV, isInverted, needsRecalc, parseChannelAttrs } from '../src/api/channelAttrs.ts'

/** 形状按 daemon 0552bbf 的说明构造；真实样例到达后替换。 */
const REAL = {
  ok: true,
  config_version: 7,
  calibrated_at: '2026-12-09T18:00:00Z',
  channels: [
    {
      id: 'ch-0',
      sink_id: 'motu:0',
      index: 0,
      role: 'L',
      name: '左主',
      attr: {
        polarity_user: -1,
        polarity_crossover: -1,
        polarity_effective: 1,
        polarity_auto_inverted: true,
        delay_ms: 2.9,
        level_db: -1.5,
        hpf_hz: 60,
        hpf_type: 'LR4',
        lpf_hz: null,
        lpf_type: null,
        latency_ms: 10.6,
        source: 'calibration'
      },
      attr_missing_reason: null
    },
    {
      id: 'ch-1',
      sink_id: 'motu:1',
      index: 1,
      role: 'R',
      name: null,
      attr: null,
      attr_missing_reason: 'no calibration design for this channel'
    }
  ]
}

test('双反相：user=−1 与 crossover=−1 时 effective=+1，三列都要保留', () => {
  const snapshot = parseChannelAttrs(REAL)
  const first = snapshot.rows[0].attr
  assert.ok(first)
  assert.equal(first.polarity_user, -1)
  assert.equal(first.polarity_crossover, -1)
  assert.equal(first.polarity_effective, 1)
  assert.equal(first.polarity_auto_inverted, true)
})

test('IIR 的 latency_ms = 0.0 是已知零，必须保留为 0（不是 null）', () => {
  const snapshot = parseChannelAttrs(REAL)
  assert.equal(snapshot.rows[0].attr?.latency_ms, 10.6)
  const iir = parseChannelAttrs({ channels: [{ id: 'c', attr: { latency_ms: 0 } }] })
  assert.equal(iir.rows[0].attr?.latency_ms, 0)
  // 0 与 null 语义不同：0 = 已知无固定延迟；null = 没有设计/未知
  assert.notEqual(iir.rows[0].attr?.latency_ms, null)
})

test('没有设计时 latency_ms 为 null（unknown，与 IIR 的 0 区分）', () => {
  const noDesign = parseChannelAttrs({ channels: [{ id: 'c', attr: null, attr_missing_reason: 'no design' }] })
  assert.equal(noDesign.rows[0].attr, null)
})

test('attr:null + attr_missing_reason：已接入但未上报，原因保留', () => {
  const snapshot = parseChannelAttrs(REAL)
  const second = snapshot.rows[1]
  assert.equal(second.attr, null)
  assert.equal(second.attrWired, true)
  assert.match(second.missingReason ?? '', /no calibration design/)
})

test('旧 daemon 没有 channels 数组：channelsMissing=true，不编行', () => {
  const snapshot = parseChannelAttrs({ ok: true })
  assert.equal(snapshot.channelsMissing, true)
  assert.deepEqual(snapshot.rows, [])
})

test('极性只接受 ±1，其它值不猜（0 / 2 / "−1" 都当缺失）', () => {
  const snapshot = parseChannelAttrs({
    channels: [{ id: 'c', attr: { polarity_user: 0, polarity_crossover: 2, polarity_effective: '-1' } }]
  })
  const attr = snapshot.rows[0].attr
  assert.ok(attr)
  assert.equal(attr.polarity_user, null)
  assert.equal(attr.polarity_crossover, null)
  assert.equal(attr.polarity_effective, null)
})

test('非对象回执抛 invalid_response', () => {
  assert.throws(() => parseChannelAttrs(null), (error: unknown) => {
    return error instanceof ApiError && error.code === 'invalid_response'
  })
})

test('⚠️ 真值陷阱：−1 必须判“反相”，不能被 Boolean(−1)=true 读成正相', () => {
  // 这条测试就是防 Boolean(polarity) 写法：
  assert.equal(Boolean(-1), true) // 说明为什么不能用 truthiness
  assert.equal(isInverted(-1), true)
  assert.equal(isInverted(1), false)
  assert.equal(isInverted(null), false)
})

test('解析后的极性只可能是 ±1 或 null，不会变成布尔', () => {
  const snapshot = parseChannelAttrs({
    channels: [{ id: 'c', attr: { polarity_user: -1, polarity_effective: -1 } }]
  })
  const attr = snapshot.rows[0].attr
  assert.ok(attr)
  assert.equal(typeof attr.polarity_user, 'number')
  assert.equal(attr.polarity_user, -1)
  assert.equal(isInverted(attr.polarity_effective), true)
})

test('iir_coeffs_rev：缺失按 1 处理（不是 0、不是 null）', () => {
  const parsed = parseChannelAttrs({ channels: [{ id: 'c', attr: { latency_ms: 0 } }] })
  assert.equal(parsed.rows[0].attr?.iir_coeffs_rev, 1)
  assert.equal(needsRecalc(1), true)
})

test('iir_coeffs_rev=2 是当前版本，不提示重算', () => {
  const parsed = parseChannelAttrs({ channels: [{ id: 'c', attr: { iir_coeffs_rev: 2 } }] })
  assert.equal(parsed.rows[0].attr?.iir_coeffs_rev, 2)
  assert.equal(needsRecalc(CURRENT_IIR_COEFFS_REV), false)
})

test('旧设计 rev=1 需要提示重算，但数值原样保留（不自动改）', () => {
  const parsed = parseChannelAttrs({ channels: [{ id: 'c', attr: { iir_coeffs_rev: 1, hpf_hz: 60 } }] })
  const attr = parsed.rows[0].attr
  assert.ok(attr)
  assert.equal(needsRecalc(attr.iir_coeffs_rev), true)
  assert.equal(attr.hpf_hz, 60)
})
