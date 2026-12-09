import { test } from 'node:test'
import assert from 'node:assert/strict'
import { ApiError } from '../src/api/client.ts'
import type { ApiClient } from '../src/api/client.ts'
import { applyRoutingPreset, mergeCells, putRouting, ROUTING_PATH, ROUTING_PRESET_PATH } from '../src/api/routingMatrix.ts'

function recordingClient(payload: unknown): { client: ApiClient; calls: Array<{ method: string; path: string; body?: unknown }> } {
  const calls: Array<{ method: string; path: string; body?: unknown }> = []
  const client = {
    async request(method: string, path: string, options?: { body?: unknown }) {
      calls.push({ method, path, body: options?.body })
      return payload
    }
  } as unknown as ApiClient
  return { client, calls }
}

test('putRouting: PUT /api/routing 携带 request_id/expected_version/cells', async () => {
  const { client, calls } = recordingClient({ version: 5, apply_at: 'block_boundary', changed: 1, graph_id: 'g1', cells: [] })
  const result = await putRouting(client, {
    expected_version: 4,
    request_id: 'req-1',
    cells: [{ in_channel: 'c0', out_channel: 'motu:0', gain_db: -3, connected: true }]
  })
  assert.equal(calls.length, 1)
  assert.equal(calls[0].method, 'PUT')
  assert.equal(calls[0].path, ROUTING_PATH)
  const body = calls[0].body as { expected_version: number; request_id: string; mode?: string }
  assert.equal(body.expected_version, 4)
  assert.equal(body.request_id, 'req-1')
  // daemon 的 PUT 没有 mode 字段（整表替换），不要发它
  assert.equal(body.mode, undefined)
  assert.equal(result.version, 5)
})

test('applyRoutingPreset: POST :preset，body 只有 name/expected_version/request_id', async () => {
  const { client, calls } = recordingClient({ version: 6, apply_at: 'block_boundary', changed: 6, cells: [] })
  const result = await applyRoutingPreset(client, { name: 'center_downmix', expected_version: 5, request_id: 'req-2' })
  assert.equal(calls[0].method, 'POST')
  assert.equal(calls[0].path, ROUTING_PRESET_PATH)
  assert.deepEqual(calls[0].body, { request_id: 'req-2', expected_version: 5, name: 'center_downmix' })
  assert.equal(result.changed, 6)
})

test('preset 成功时返回应用后的全量 cells（不是 diff）', async () => {
  const cells = [
    { connected: true, gain_db: -3.0, in_channel: 'c0', out_channel: 'motu:0' },
    { connected: true, gain_db: 0, in_channel: 'c1', out_channel: 'motu:1' }
  ]
  const { client } = recordingClient({ version: 5, apply_at: 'block_boundary', changed: 3, graph_id: 'b1c2', cells })
  const result = await applyRoutingPreset(client, { name: 'lfe_assign', expected_version: 4, request_id: 'req-3' })
  assert.equal(result.cells.length, 2)
  assert.equal(result.cells[1].out_channel, 'motu:1')
  assert.equal(result.version, 5)
})

test('409 版本冲突：抛出 ApiError，绝不把“无 cells”当成功', async () => {
  const client = {
    async request() {
      throw new ApiError({ status: 409, code: 'version_conflict', message: 'expected_version 4 != current 6' })
    }
  } as unknown as ApiClient
  await assert.rejects(
    () => applyRoutingPreset(client, { name: 'fanout', expected_version: 4, request_id: 'req-4' }),
    (error: unknown) => error instanceof ApiError && error.status === 409 && error.code === 'version_conflict'
  )
})

test('mergeCells：改一格必须带上其余格子（PUT 是整表替换，不是 patch）', () => {
  const base = [
    { in_channel: 'c0', out_channel: 'motu:0', gain_db: 0, connected: true },
    { in_channel: 'c0', out_channel: 'motu:1', gain_db: -6.5, connected: true },
    { in_channel: 'c1', out_channel: 'motu:1', gain_db: -6.5, connected: false }
  ]
  const merged = mergeCells(base, [
    { in_channel: 'c0', out_channel: 'motu:0', gain_db: -3, connected: true }
  ])
  assert.equal(merged.length, 3)
  assert.equal(merged.find((c) => c.out_channel === 'motu:0')?.gain_db, -3)
  // 未改动的两条必须还在，否则服务端会把它们删掉
  assert.equal(merged.find((c) => c.out_channel === 'motu:1' && c.in_channel === 'c0')?.gain_db, -6.5)
  assert.equal(merged.find((c) => c.in_channel === 'c1')?.connected, false)
})
