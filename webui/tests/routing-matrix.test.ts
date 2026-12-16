import { test } from 'node:test'
import assert from 'node:assert/strict'
import { ApiError } from '../src/api/client.ts'
import { parseRouting } from '../src/api/routingMatrix.ts'

/** 真实响应（daemon 03ba083 测试导出，不是 mock）。 */
const REAL = {
  ok: true,
  schema: 'khaen-routing/v1',
  source: 'rt-host-channels-status',
  graph_id: 'graph-demo',
  version: 0,
  config_version: 0,
  rows: [{ id: 'L', label: 'L' }, { id: 'R', label: 'R' }],
  columns: [{ id: 0, label: 'DAC 0' }, { id: 1, label: 'DAC 1' }],
  inputs: [{ id: 'c0', label: 'L', source: 'aes67-1:0' }],
  outputs: ['motu:0', 'motu:1'],
  cells: [
    { connected: true, gain_db: -6.0, in_channel: 'c0', out_channel: 'motu:0' },
    { connected: false, gain_db: -3.0, in_channel: 'c0', out_channel: 'motu:1' }
  ],
  crosspoints: [],
  pending_draft: null,
  latency: {
    total_samples: 511,
    total_ms: 10.6,
    admission_samples: 1022,
    budget_samples: 8192,
    parts: { crossover_samples: 511, matrix_samples: 0, protection_samples: 511 },
    delay_parts: { user_ms: 0.0, align_samples: 511, total_samples: 511 }
  },
  reasons: { crosspoints: 'legacy field' }
}

test('真实响应：物理延迟与预算延迟是两个数（511 / 1022）', () => {
  const parsed = parseRouting(REAL)
  assert.equal(parsed.latency?.total_samples, 511)
  assert.equal(parsed.latency?.admission_samples, 1022)
  assert.equal(parsed.latency?.total_ms, 10.6)
  assert.equal(parsed.latency?.parts.crossover_samples, 511)
  assert.equal(parsed.latency?.delay_parts?.align_samples, 511)
})

test('真实响应：connected:false 保留最后一次增益（−3.0，不是 null）', () => {
  const parsed = parseRouting(REAL)
  const off = parsed.cells.find((cell) => cell.out_channel === 'motu:1')
  assert.ok(off)
  assert.equal(off.connected, false)
  assert.equal(off.gain_db, -3.0)
})

test('真实响应：inputs.source 与 label 都可用，cells 非空', () => {
  const parsed = parseRouting(REAL)
  // 老 daemon 没有 T318 的稳定身份字段：保留 null/false（不编造 slot/stream_key）
  assert.deepEqual(parsed.inputs, [{
    id: 'c0',
    source: 'aes67-1:0',
    label: 'L',
    stream_key: null,
    channel_in_stream: null,
    slot: null,
    orphaned: false
  }])
  assert.equal(parsed.empty, false)
  assert.deepEqual(parsed.outputs, ['motu:0', 'motu:1'])
})

test('空表：cells:[] 是合法空态，latency 仍可存在', () => {
  const parsed = parseRouting({ ...REAL, cells: [], reasons: { routing: '尚未配置任何路由' } })
  assert.equal(parsed.empty, true)
  assert.equal(parsed.reasons.routing, '尚未配置任何路由')
  assert.equal(parsed.latency?.total_samples, 511)
})

test('latency 为 null（拿不到 plan_rate）时不编数，状态 unknown', () => {
  const parsed = parseRouting({ ...REAL, latency: null, graph_id_status: undefined })
  assert.equal(parsed.latency, null)
  assert.equal(parsed.graph_id_status, 'unknown')
})

test('非对象回执抛 invalid_response', () => {
  assert.throws(() => parseRouting(null), (error: unknown) => {
    return error instanceof ApiError && error.code === 'invalid_response'
  })
})

test('源码事实（compile.rs:126-145）：parts 五个键与 delay_parts 同时存在', () => {
  const parsed = parseRouting({
    cells: [],
    inputs: [],
    outputs: [],
    version: 1,
    latency: {
      total_samples: 991,
      total_ms: 20.6,
      admission_samples: 2047,
      budget_samples: 8192,
      parts: {
        crossover_samples: 1023,
        matrix_samples: 0,
        protection_samples: 1023,
        align_samples: 1023,
        user_samples: 0
      },
      delay_parts: { user_ms: 0.0, align_samples: 1023, total_samples: 991 }
    }
  })
  assert.equal(parsed.latency?.parts.align_samples, 1023)
  assert.equal(parsed.latency?.parts.user_samples, 0)
  assert.equal(parsed.latency?.delay_parts?.align_samples, 1023)
})

test('只给三个键的旧形状也能解析（不崩，缺的为 null）', () => {
  const parsed = parseRouting({
    cells: [], inputs: [], outputs: [], version: 1,
    latency: { total_samples: 511, total_ms: 10.6, admission_samples: 1022, budget_samples: 8192,
      parts: { crossover_samples: 511, matrix_samples: 0, protection_samples: 511 } }
  })
  assert.equal(parsed.latency?.parts.align_samples, null)
  assert.equal(parsed.latency?.parts.post_fir_samples, null)
  assert.equal(parsed.latency?.delay_parts, null)
})

test('T403b：ABI v4 的 post_fir_samples 是加法字段（缺失为 null，出现时读数）', () => {
  const withFir = parseRouting({
    cells: [], inputs: [], outputs: [], version: 1,
    latency: { total_samples: 991, total_ms: 20.6, admission_samples: 2047, budget_samples: 8192,
      parts: { crossover_samples: 0, matrix_samples: 31, protection_samples: 0, align_samples: 480, user_samples: 0, post_fir_samples: 480 } }
  })
  assert.equal(withFir.latency?.total_samples, 991)
  assert.equal(withFir.latency?.parts.post_fir_samples, 480)
  const v3 = parseRouting(REAL)
  assert.equal(v3.latency?.parts.post_fir_samples, null)
})


