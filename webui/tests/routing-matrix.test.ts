import { test } from 'node:test'
import assert from 'node:assert/strict'
import { ApiError } from '../src/api/client.ts'
import { parseRouting } from '../src/api/routingMatrix.ts'

const EMPTY = {
  graph_id: null,
  graph_id_status: 'unknown',
  version: 0,
  config_version: 0,
  inputs: [],
  outputs: ['motu:0', 'motu:1'],
  cells: [],
  latency: null,
  reasons: { routing: '尚未配置任何路由' }
}

test('空表：cells=[] 合法空态，不抛错，empty=true', () => {
  const parsed = parseRouting(EMPTY)
  assert.equal(parsed.empty, true)
  assert.deepEqual(parsed.cells, [])
  assert.equal(parsed.reasons.routing, '尚未配置任何路由')
  assert.equal(parsed.latency, null)
  assert.equal(parsed.graph_id_status, 'unknown')
})

test('断开的路由保留最后一次增益（不是 null）', () => {
  const parsed = parseRouting({
    ...EMPTY,
    cells: [{ in_channel: 'c0', out_channel: 'motu:0', gain_db: -6.5, connected: false }]
  })
  assert.equal(parsed.cells.length, 1)
  assert.equal(parsed.cells[0].gain_db, -6.5)
  assert.equal(parsed.cells[0].connected, false)
  assert.equal(parsed.empty, false)
})

test('inputs 对象数组 / outputs 字符串数组', () => {
  const parsed = parseRouting({
    ...EMPTY,
    inputs: [{ id: 'c0', source: 'motu:0', label: 'L 左前置' }],
    outputs: ['motu:0']
  })
  assert.deepEqual(parsed.inputs, [{ id: 'c0', source: 'motu:0', label: 'L 左前置' }])
  assert.deepEqual(parsed.outputs, ['motu:0'])
})

test('latency 存在时解析 parts 与两个口径值', () => {
  const parsed = parseRouting({
    ...EMPTY,
    graph_id: 'b1c2',
    graph_id_status: 'active',
    latency: {
      total_samples: 2431,
      total_ms: 50.6,
      admission_samples: 2942,
      budget_samples: 8192,
      parts: { crossover_samples: 511, matrix_samples: 0, protection_samples: 1920, align_samples: 511, user_samples: 1920 }
    }
  })
  assert.equal(parsed.latency?.total_samples, 2431)
  assert.equal(parsed.latency?.admission_samples, 2942)
  assert.equal(parsed.latency?.parts.align_samples, 511)
  assert.equal(parsed.graph_id_status, 'active')
})

test('非对象回执抛 invalid_response', () => {
  assert.throws(() => parseRouting(null), (error: unknown) => {
    return error instanceof ApiError && error.code === 'invalid_response'
  })
})
