import { test } from 'node:test'
import assert from 'node:assert/strict'
import { parseRouting, parseRoutingFilter } from '../src/api/routingMatrix.ts'

/**
 * 交点滤波契约（2026-12-11）：
 * - 无 filter 键 = 老方案无滤波（键不出现，回读比对据此判断 daemon 是否上线）；
 * - filter:null 与缺省等价，但键存在（daemon 明确回了 null）；
 * - 形状不合法 → null，不猜默认值。
 */
function matrixWith(cellExtra: Record<string, unknown>): unknown {
  return {
    schema: 'khaen-routing/v1',
    graph_id: 'g1',
    cells: [
      { in_channel: 'c0', out_channel: 'motu:0', gain_db: 0, connected: true, ...cellExtra }
    ]
  }
}

test('routing cell keeps a valid filter', () => {
  const matrix = parseRouting(matrixWith({ filter: { kind: 'low_cut', hz: 63.5, filter_type: 'LR4', mode: 'iir' } }))
  const cell = matrix.cells[0]
  assert.ok(cell)
  assert.deepEqual(cell.filter, { kind: 'low_cut', hz: 63.5, filter_type: 'LR4', mode: 'iir', taps: null })
})

test('no filter key stays without the key (old plans untouched)', () => {
  const cell = parseRouting(matrixWith({})).cells[0]
  assert.ok(cell)
  assert.equal(Object.prototype.hasOwnProperty.call(cell, 'filter'), false)
})

test('filter:null is kept as an explicit null', () => {
  const cell = parseRouting(matrixWith({ filter: null })).cells[0]
  assert.ok(cell)
  assert.equal(Object.prototype.hasOwnProperty.call(cell, 'filter'), true)
  assert.equal(cell.filter, null)
})

test('malformed filter parses to null without inventing values', () => {
  assert.equal(parseRoutingFilter({ kind: 'bandpass', hz: 60, filter_type: 'LR4' }), null)
  assert.equal(parseRoutingFilter({ kind: 'low_cut', hz: -1, filter_type: 'LR4' }), null)
  assert.equal(parseRoutingFilter({ kind: 'low_cut', hz: 60 }), null)
  const cell = parseRouting(matrixWith({ filter: { kind: 'low_cut' } })).cells[0]
  assert.ok(cell)
  assert.equal(cell.filter, null)
})
