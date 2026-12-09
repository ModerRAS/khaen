import { test } from 'node:test'
import assert from 'node:assert/strict'
import type { ApiClient } from '../src/api/client.ts'
import { applyRoutingPreset, putRouting, ROUTING_PATH, ROUTING_PRESET_PATH } from '../src/api/routingMatrix.ts'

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
    mode: 'patch',
    expected_version: 4,
    request_id: 'req-1',
    cells: [{ in_channel: 'c0', out_channel: 'motu:0', gain_db: -3, connected: true }]
  })
  assert.equal(calls.length, 1)
  assert.equal(calls[0].method, 'PUT')
  assert.equal(calls[0].path, ROUTING_PATH)
  const body = calls[0].body as { expected_version: number; request_id: string; mode: string }
  assert.equal(body.expected_version, 4)
  assert.equal(body.request_id, 'req-1')
  assert.equal(body.mode, 'patch')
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
