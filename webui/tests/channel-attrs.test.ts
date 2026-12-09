import { test } from 'node:test'
import assert from 'node:assert/strict'
import { ApiError } from '../src/api/client.ts'
import { CURRENT_IIR_COEFFS_REV, isInverted, needsRecalc, parseChannelAttrs } from '../src/api/channelAttrs.ts'

/** daemon seeded 真响应里的一条：没有分频设计，attr 仍是对象、分频字段为 null + 按字段名组织的原因。 */
const NO_DESIGN = {
  id: 'motu:2',
  index: 2,
  name: '',
  role: null,
  sink_id: 'motu',
  attr: {
    delay_ms: 0,
    hpf_hz: null,
    hpf_type: null,
    iir_coeffs_rev: null,
    latency_ms: null,
    level_db: 0,
    lpf_hz: null,
    lpf_type: null,
    mode: null,
    polarity: 1,
    polarity_auto_inverted: false,
    polarity_crossover: 1,
    polarity_effective: 1,
    polarity_user: 1,
    source: 'default',
    taps: null
  },
  attr_missing_reason: {
    hpf_hz: 'no crossover design parameters are stored for this channel; null means unknown - 0 would mean off',
    latency_ms: 'no crossover design parameters are stored for this channel'
  }
}

/** 双反相抵消：用户 −1，LR 自动 −1，effective +1。 */
const DOUBLE_INVERT = {
  id: 'motu:0',
  index: 0,
  name: 'L',
  role: 'L',
  sink_id: 'motu',
  attr: {
    delay_ms: 2.9,
    hpf_hz: 80,
    hpf_type: 'LR4',
    iir_coeffs_rev: 2,
    latency_ms: 0,
    level_db: -1.5,
    lpf_hz: null,
    lpf_type: null,
    mode: 'iir',
    polarity: -1,
    polarity_auto_inverted: false,
    polarity_crossover: -1,
    polarity_effective: 1,
    polarity_user: -1,
    source: 'calibration',
    taps: null
  },
  attr_missing_reason: {}
}

test('attr 永远不是 null：没设计时是对象 + 按字段名组织的原因', () => {
  const parsed = parseChannelAttrs({ channels: [NO_DESIGN] })
  const row = parsed.rows[0]
  assert.ok(row.attr)
  assert.equal(row.attr.hpf_hz, null)
  assert.match(row.missingReasons.hpf_hz, /null means unknown/)
  assert.match(row.missingReasons.latency_ms, /no crossover design/)
})

test('双反相：user=−1、crossover=−1、effective=+1，且保留原始 polarity', () => {
  const parsed = parseChannelAttrs({ channels: [DOUBLE_INVERT] })
  const attr = parsed.rows[0].attr
  assert.ok(attr)
  assert.equal(attr.polarity_user, -1)
  assert.equal(attr.polarity_crossover, -1)
  assert.equal(attr.polarity_effective, 1)
  assert.equal(attr.polarity_raw, -1)
  assert.equal(isInverted(attr.polarity_effective), false)
})

test('⚠️ 真值陷阱：−1 必须判“反相”，不能被 Boolean(−1)=true 读成正相', () => {
  assert.equal(Boolean(-1), true)
  assert.equal(isInverted(-1), true)
  assert.equal(isInverted(1), false)
  assert.equal(isInverted(null), false)
})

test('latency_ms：IIR=0 是已知零；没设计是 null（两者不合并）', () => {
  const iir = parseChannelAttrs({ channels: [DOUBLE_INVERT] }).rows[0].attr
  assert.equal(iir?.latency_ms, 0)
  const none = parseChannelAttrs({ channels: [NO_DESIGN] }).rows[0].attr
  assert.equal(none?.latency_ms, null)
})

test('iir_coeffs_rev：显式 null=没有设计（不提示），缺失=1（旧设计，提示），2=当前', () => {
  const noDesign = parseChannelAttrs({ channels: [NO_DESIGN] }).rows[0].attr
  assert.equal(noDesign?.iir_coeffs_rev, null)
  assert.equal(needsRecalc(noDesign?.iir_coeffs_rev ?? null), false)

  const legacy = parseChannelAttrs({ channels: [{ id: 'c', attr: { latency_ms: 0 } }] }).rows[0].attr
  assert.equal(legacy?.iir_coeffs_rev, 1)
  assert.equal(needsRecalc(legacy?.iir_coeffs_rev ?? null), true)

  const current = parseChannelAttrs({ channels: [DOUBLE_INVERT] }).rows[0].attr
  assert.equal(current?.iir_coeffs_rev, CURRENT_IIR_COEFFS_REV)
  assert.equal(needsRecalc(current?.iir_coeffs_rev ?? null), false)
})

test('极性只接受 ±1，其它值不猜（0 / 2 / 字符串都当缺失）', () => {
  const parsed = parseChannelAttrs({
    channels: [{ id: 'c', attr: { polarity_user: 0, polarity_crossover: 2, polarity_effective: '-1' } }]
  })
  const attr = parsed.rows[0].attr
  assert.ok(attr)
  assert.equal(attr.polarity_user, null)
  assert.equal(attr.polarity_crossover, null)
  assert.equal(attr.polarity_effective, null)
})

test('旧 daemon 没有 channels 数组：channelsMissing=true，不编行', () => {
  const parsed = parseChannelAttrs({ ok: true })
  assert.equal(parsed.channelsMissing, true)
  assert.deepEqual(parsed.rows, [])
})

test('非对象回执抛 invalid_response', () => {
  assert.throws(() => parseChannelAttrs(null), (error: unknown) => {
    return error instanceof ApiError && error.code === 'invalid_response'
  })
})

test('真实形状：attr 永远是对象，判「未配置分频」看字段为 null 而不是 attr === null', () => {
  const parsed = parseChannelAttrs({ channels: [NO_DESIGN] })
  const row = parsed.rows[0]
  assert.notEqual(row.attr, null)
  assert.equal(typeof row.attr, 'object')
  // 判据：分频相关字段为 null + 有对应原因
  assert.equal(row.attr?.mode, null)
  assert.equal(row.attr?.hpf_hz, null)
  assert.ok(row.attr?.hpf_hz === null && 'hpf_hz' in row.missingReasons)
})

test('只有旧 daemon 完全没有 attr 键时 attr 才为 null（防御分支，真机不出现）', () => {
  const parsed = parseChannelAttrs({ channels: [{ id: 'c', index: 0 }] })
  const row = parsed.rows[0]
  assert.equal(row.attr, null)
  assert.equal(row.attrWired, false)
})
