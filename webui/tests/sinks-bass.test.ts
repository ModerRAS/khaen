import { test } from 'node:test'
import assert from 'node:assert/strict'
import { ApiError } from '../src/api/client.ts'
import { parseBass } from '../src/api/bass.ts'

/** daemon 真进程 + seed 模型，逐字响应。 */
const SEEDED = JSON.parse(`{"calibration_suggestion":null,"config_version":7,"crossovers":[{"fc_hz":80.0,"high":{"channel":"motu:1","family":"LR","mode":"iir","order":4,"taps":null},"id":"motu:0|motu:1","low":{"channel":"motu:0","family":"LR","mode":"iir","order":4,"taps":null}},{"fc_hz":80.0,"high":{"channel":"motu:3","family":"LR","mode":"fir","order":4,"taps":1024},"id":"motu:0|motu:3","low":{"channel":"motu:0","family":"LR","mode":"iir","order":4,"taps":null}}],"ok":true,"reasons":{"sample_rate":"the current plan sample rate is unknown, so crossover latency_ms stays null (the daemon does not assume 48000 Hz)"},"relations":[{"enabled":true,"from_role":"L","to_sub":"SW-A"}],"role_crossovers":[{"auto_invert":true,"channel_id":null,"dc_blocker_hz":null,"hpf_hz":80.0,"hpf_type":"LR4","latency_ms":null,"lpf_hz":0.0,"lpf_type":"LR4","mode":"iir","role":"C","source":"manual","taps":null}],"sample_rate":null,"schema":"khaen-bass/v1","version":7}`)

test('真实响应：crossovers 是通道对（id=low|high），fir 带 taps、iir 为 null', () => {
  const parsed = parseBass(SEEDED)
  assert.equal(parsed.crossovers.length, 2)
  const fir = parsed.crossovers.find((item) => item.id === 'motu:0|motu:3')
  assert.ok(fir)
  assert.equal(fir.fc_hz, 80)
  assert.equal(fir.high?.mode, 'fir')
  assert.equal(fir.high?.taps, 1024)
  assert.equal(fir.low?.taps, null)
})

test('真实响应：role_crossovers 带 auto_invert 与 latency_ms(null=待定)', () => {
  const parsed = parseBass(SEEDED)
  const role = parsed.roleCrossovers[0]
  assert.equal(role.role, 'C')
  assert.equal(role.auto_invert, true)
  assert.equal(role.latency_ms, null)
  assert.equal(role.hpf_hz, 80)
})

test('真实响应：relations 用角色名；sample_rate 为 null 不回落 48000', () => {
  const parsed = parseBass(SEEDED)
  assert.deepEqual(parsed.relations, [{ from_role: 'L', to_sub: 'SW-A', enabled: true }])
  assert.equal(parsed.sampleRate, null)
  assert.match(parsed.reasons.sample_rate, /does not assume 48000/)
})

test('空模型：三个数组为空、sample_rate null，仍可解析', () => {
  const parsed = parseBass({ crossovers: [], relations: [], role_crossovers: [], sample_rate: null, version: 0 })
  assert.deepEqual(parsed.crossovers, [])
  assert.deepEqual(parsed.relations, [])
  assert.equal(parsed.sampleRate, null)
})

test('非对象回执抛 invalid_response', () => {
  assert.throws(() => parseBass(null), (e: unknown) => e instanceof ApiError && e.code === 'invalid_response')
})
