import { test } from 'node:test'
import assert from 'node:assert/strict'
import { ApiError } from '../src/api/client.ts'
import type { ApiClient } from '../src/api/client.ts'
import {
  applyRoutingPreset,
  mergeCells,
  putRouting,
  writeCellsRebase,
  ROUTING_PATH,
  ROUTING_PRESET_PATH
} from '../src/api/routingMatrix.ts'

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

test('整表合并写入：409 后重新 GET，只重放本次 delta，别人的改动必须还在', async () => {
  // 第一次 GET：version 7，表里有 A/B 两条；PUT 时服务端已变成 version 8（别人加了 C）→ 409
  // 第二次 GET：version 8，表里 A/B/C；PUT 应带上 A/B/C + 本次 delta（改 A 的增益）
  let gets = 0
  let puts = 0
  const otherCell = { connected: true, gain_db: -12, in_channel: 'c2', out_channel: 'motu:2' }
  const client = {
    async request(method: string, path: string, options?: { body?: { cells?: unknown[]; expected_version?: number } }) {
      if (method === 'GET') {
        gets += 1
        const cells = gets === 1
          ? [
              { connected: true, gain_db: 0, in_channel: 'c0', out_channel: 'motu:0' },
              { connected: true, gain_db: -6.5, in_channel: 'c1', out_channel: 'motu:1' }
            ]
          : [
              { connected: true, gain_db: 0, in_channel: 'c0', out_channel: 'motu:0' },
              { connected: true, gain_db: -6.5, in_channel: 'c1', out_channel: 'motu:1' },
              otherCell
            ]
        return { cells, inputs: [], outputs: [], version: gets === 1 ? 7 : 8, graph_id_status: 'active', reasons: {} }
      }
      puts += 1
      const body = options?.body ?? {}
      if (puts === 1) {
        assert.equal(body.expected_version, 7)
        throw new ApiError({ status: 409, code: 'version_conflict', message: 'expected 7 != current 8' })
      }
      return { version: 9, apply_at: 'block_boundary', changed: 1, cells: body.cells }
    }
  } as unknown as import('../src/api/client.ts').ApiClient

  const delta = [{ in_channel: 'c0', out_channel: 'motu:0', gain_db: -3, connected: true }]
  const { result, attempts } = await writeCellsRebase(client, delta, {
    requestId: (attempt) => 'req-a' + attempt
  })
  assert.equal(attempts, 2)   // 第二次尝试
  assert.equal(gets, 2)       // 409 后必须重新 GET
  const sent = result.cells as Array<{ in_channel: string; out_channel: string; gain_db: number }>
  assert.equal(sent.length, 3)                       // 别人的 C 还在
  assert.equal(sent.find((c) => c.out_channel === 'motu:2')?.gain_db, -12)
  assert.equal(sent.find((c) => c.out_channel === 'motu:0')?.gain_db, -3)  // 本次 delta 生效
})

test('PUT 只发三个顶层字段（daemon 对未知顶层字段一律 422）', async () => {
  const { client, calls } = recordingClient({ version: 2, apply_at: 'block_boundary', changed: 1, cells: [] })
  await putRouting(client, {
    expected_version: 1,
    request_id: 'req-keys',
    cells: [{ in_channel: 'c0', out_channel: 'motu:0', gain_db: -3, connected: true }]
  })
  const body = calls[0].body as Record<string, unknown>
  assert.deepEqual(Object.keys(body).sort(), ['cells', 'expected_version', 'request_id'])
})
