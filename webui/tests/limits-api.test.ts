import { test } from 'node:test'
import assert from 'node:assert/strict'
import { ApiError, type ApiClient } from '../src/api/client.ts'
import {
  crossoverLatencyMs,
  crossoverTypesFor,
  DEFAULT_LIMITS,
  fetchLimits,
  parseLimits
} from '../src/api/limits.ts'

/** 真实形状（daemon limits.rs compose()，7c9151b）。 */
const REAL = {
  ok: true,
  schema: 'khaen-limits/v1',
  model_schema: 'khaen-model/v1',
  max_plan_bytes: 4194304,
  max_coefficients: 1000000,
  max_matrix_cells: 65536,
  max_matrix_taps_per_cell: 4096,
  max_latency_samples: 8192,
  max_lanes: 22,
  max_input_channels: 256,
  max_dac_channels: 64,
  max_delay_ms: 1000,
  min_level_db: -60,
  max_level_db: 12,
  min_cell_gain_db: -60,
  max_cell_gain_db: 0,
  crossover_modes: ['iir', 'fir'],
  crossover_types: ['LR2', 'LR4', 'LR6', 'LR8', 'BW1', 'BW2', 'BW3', 'BW4', 'BW5', 'BW6', 'BW7', 'BW8'],
  crossover_types_by_mode: {
    iir: ['LR2', 'LR4', 'BW2', 'BW4'],
    fir: ['LR2', 'LR4', 'LR6', 'LR8', 'BW1', 'BW2', 'BW3', 'BW4', 'BW5', 'BW6', 'BW7', 'BW8']
  },
  crossover_taps_min: 8,
  crossover_taps_max: 16384,
  crossover_taps_default: 1024,
  crossover_taps_options: [512, 1024, 2048, 4096],
  crossover_latency_ms: { '512': 5.3, '1024': 10.6, '2048': 21.3, '4096': 42.6 },
  block_frames: 128,
  sample_rate: 48000,
  reasons: {}
}

function fakeClient(handler: () => Promise<unknown>): ApiClient {
  return { request: handler } as unknown as ApiClient
}

test('真实响应：12 个分频类型 + 按模式分表', () => {
  const parsed = parseLimits(REAL)
  assert.equal(parsed.crossover_types.length, 12)
  assert.deepEqual(crossoverTypesFor(parsed, 'iir'), ['LR2', 'LR4', 'BW2', 'BW4'])
  assert.equal(crossoverTypesFor(parsed, 'fir').length, 12)
})

test('真实响应：taps → ms 对照表（512→5.3 …）', () => {
  const parsed = parseLimits(REAL)
  assert.equal(crossoverLatencyMs(parsed, 512), 5.3)
  assert.equal(crossoverLatencyMs(parsed, 4096), 42.6)
  assert.equal(crossoverLatencyMs(parsed, 8192), null)
})

test('运行期字段为 null 时保持 null，不回落 48000/128', () => {
  const parsed = parseLimits({
    ...REAL,
    sample_rate: null,
    block_frames: null,
    crossover_latency_ms: null,
    reasons: { crossover_latency_ms: 'the current plan sample rate is unknown' }
  })
  assert.equal(parsed.sample_rate, null)
  assert.equal(parsed.block_frames, null)
  assert.equal(parsed.crossover_latency_ms, null)
  assert.equal(crossoverLatencyMs(parsed, 1024), null)
  assert.match(parsed.reasons.crossover_latency_ms, /sample rate is unknown/)
})

test('静态上限缺字段才用默认值补齐（来源仍是 server）', () => {
  const parsed = parseLimits({ max_lanes: 16, crossover_taps_default: 2048 })
  assert.equal(parsed.max_lanes, 16)
  assert.equal(parsed.crossover_taps_default, 2048)
  assert.equal(parsed.max_latency_samples, DEFAULT_LIMITS.max_latency_samples)
  // 运行期字段没有就 null —— 不用默认值冒充
  assert.equal(parsed.sample_rate, null)
  assert.equal(parsed.block_frames, null)
})

test('非对象回执抛 invalid_response', () => {
  assert.throws(() => parseLimits(null), (error: unknown) => {
    return error instanceof ApiError && error.code === 'invalid_response'
  })
})

test('fetchLimits: 后端可用时来源为 server', async () => {
  const result = await fetchLimits(fakeClient(async () => REAL))
  assert.equal(result.source, 'server')
  assert.equal(result.limits.max_lanes, 22)
  assert.equal(result.reason, null)
})

test('fetchLimits: 后端未实现时降级为 default 并给出原因', async () => {
  const result = await fetchLimits(
    fakeClient(async () => {
      throw new ApiError({ status: 404, code: 'not_found', message: 'not implemented' })
    })
  )
  assert.equal(result.source, 'default')
  assert.equal(result.limits.max_lanes, DEFAULT_LIMITS.max_lanes)
  assert.equal(result.limits.sample_rate, null)
  assert.match(result.reason ?? '', /not implemented/)
})

/** 逐字真实响应（Windows 本机 daemon 18730，空模型：运行时字段全 null）。 */
const REAL_EMPTY = JSON.parse(`{"block_frames":null,"crossover_latency_ms":null,"crossover_modes":["iir","fir"],"crossover_taps_default":1024,"crossover_taps_max":4096,"crossover_taps_min":8,"crossover_taps_options":[512,1024,2048,4096],"crossover_types":["LR2","LR4","LR6","LR8","BW1","BW2","BW3","BW4","BW5","BW6","BW7","BW8"],"crossover_types_by_mode":{"fir":["LR2","LR4","LR6","LR8","BW1","BW2","BW3","BW4","BW5","BW6","BW7","BW8"],"iir":["LR2","LR4","BW2","BW4"]},"max_cell_gain_db":0.0,"max_coefficients":1000000,"max_dac_channels":64,"max_delay_ms":50.0,"max_input_channels":256,"max_lanes":32,"max_latency_samples":8192,"max_level_db":10.0,"max_matrix_cells":65536,"max_matrix_taps_per_cell":4096,"max_plan_bytes":4194304,"min_cell_gain_db":-60.0,"min_level_db":-30.0,"model_schema":"khaen-model/v1","ok":true,"reasons":{"crossover_latency_ms":"the current plan sample rate is unknown","runtime":"the rt-host channels status is unavailable"},"sample_rate":null,"schema":"khaen-limits/v1"}`)

test('真实空模型 limits：运行时字段全 null，静态上限仍是服务端值', () => {
  const parsed = parseLimits(REAL_EMPTY)
  assert.equal(parsed.sample_rate, null)
  assert.equal(parsed.block_frames, null)
  assert.equal(parsed.crossover_latency_ms, null)
  assert.equal(parsed.max_delay_ms, 50)
  assert.equal(parsed.min_level_db, -30)
  assert.equal(parsed.max_level_db, 10)
  assert.equal(parsed.max_cell_gain_db, 0)
  assert.equal(parsed.model_schema, 'khaen-model/v1')
  assert.match(parsed.reasons.runtime, /rt-host channels status is unavailable/)
})
