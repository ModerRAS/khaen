import { test } from 'node:test'
import assert from 'node:assert/strict'
import { ApiError } from '../src/api/client.ts'
import { parseSinks } from '../src/api/sinks.ts'
import { parseBass } from '../src/api/bass.ts'

/** 真机原文（Windows daemon 18730，空模型）。 */
const SINKS = JSON.parse(`{"config_version":0,"device":{"reason":"KHAEN_DEVICE_ID is not set: device supervisor disabled (no probe)","wired":false},"ok":true,"reasons":{"sinks":"the model has no output channels yet and the runtime DAC count is unknown, so no sink can be listed"},"schema":"khaen-sinks/v1","sinks":[]}`)

const BASS = JSON.parse(`{"calibration_suggestion":null,"config_version":0,"crossovers":[],"ok":true,"reasons":{"sample_rate":"the current plan sample rate is unknown, so crossover latency_ms stays null (the daemon does not assume 48000 Hz)"},"relations":[],"sample_rate":null,"schema":"khaen-bass/v1","version":0}`)

test('sinks 空模型：空数组合法，device.wired=false 与原因原样转述', () => {
  const parsed = parseSinks(SINKS)
  assert.deepEqual(parsed.sinks, [])
  assert.equal(parsed.deviceWired, false)
  assert.match(parsed.deviceReason ?? '', /KHAEN_DEVICE_ID is not set/)
  assert.match(parsed.reasons.sinks, /no output channels yet/)
  assert.equal(parsed.configVersion, 0)
})

test('sinks 缺数组（旧 daemon）：sinksMissing=true，不编', () => {
  const parsed = parseSinks({ ok: true })
  assert.equal(parsed.sinksMissing, true)
  assert.deepEqual(parsed.sinks, [])
})

test('bass 空模型：sample_rate=null，不许回落 48000', () => {
  const parsed = parseBass(BASS)
  assert.equal(parsed.sampleRate, null)
  assert.deepEqual(parsed.crossovers, [])
  assert.deepEqual(parsed.relations, [])
  assert.equal(parsed.calibrationSuggestion, null)
  assert.match(parsed.reasons.sample_rate, /does not assume 48000/)
})

test('bass 非空采样率时原样读取', () => {
  const parsed = parseBass({ ...BASS, sample_rate: 48000 })
  assert.equal(parsed.sampleRate, 48000)
})

test('非对象回执抛 invalid_response', () => {
  assert.throws(() => parseSinks(null), (e: unknown) => e instanceof ApiError && e.code === 'invalid_response')
  assert.throws(() => parseBass(null), (e: unknown) => e instanceof ApiError && e.code === 'invalid_response')
})
