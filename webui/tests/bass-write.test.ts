import { test } from 'node:test'
import assert from 'node:assert/strict'
import type { ApiClient } from '../src/api/client.ts'
import { ApiError } from '../src/api/client.ts'
import { bassWritePayload, putBass, writeBassRebase } from '../src/api/bass.ts'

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

test('PUT /api/bass：只发 role_crossovers + expected_version + request_id，绝不带 crossovers', async () => {
  const { client, calls } = recordingClient({ version: 8, config_version: 8, role_crossovers: [], relations: [] })
  await putBass(client, {
    expected_version: 7,
    request_id: 'bass-1',
    role_crossovers: [
      {
        role: 'C',
        channel_id: null,
        mode: 'iir',
        taps: null,
        hpf_hz: 80,
        hpf_type: 'LR4',
        lpf_hz: null,
        lpf_type: null,
        dc_blocker_hz: null,
        latency_ms: 0,
        auto_invert: true,
        source: 'manual'
      }
    ]
  })
  const body = calls[0].body as Record<string, unknown>
  assert.deepEqual(Object.keys(body).sort(), ['expected_version', 'request_id', 'role_crossovers'])
  assert.equal('crossovers' in body, false)
  assert.equal(body.expected_version, 7)
})

test('bassWritePayload：relations 只在显式给定时出现（避免误清空）', () => {
  const payload = bassWritePayload({ expected_version: 3, request_id: 'r' })
  assert.deepEqual(Object.keys(payload).sort(), ['expected_version', 'request_id'])

  const withRelations = bassWritePayload({ expected_version: 3, request_id: 'r', relations: [] })
  assert.deepEqual(Object.keys(withRelations).sort(), ['expected_version', 'relations', 'request_id'])
})

const BASS_EMPTY = { crossovers: [], role_crossovers: [], relations: [], sample_rate: null, version: 7 }

test('writeBassRebase：409 后重新 GET 再重放，别人的改动必须还在', async () => {
  let gets = 0
  let puts = 0
  const client = {
    async request(method: string, _path: string, options?: { body?: { relations?: unknown[] } }) {
      if (method === 'GET') {
        gets += 1
        return gets === 1
          ? { ...BASS_EMPTY, relations: [{ from_role: 'L', to_sub: 'SW-A', enabled: true }] }
          : { ...BASS_EMPTY, version: 8, relations: [
              { from_role: 'L', to_sub: 'SW-A', enabled: true },
              { from_role: 'R', to_sub: 'SW-B', enabled: true }
            ] }
      }
      puts += 1
      if (puts === 1) {
        throw new ApiError({ status: 409, code: 'version_conflict', message: 'expected 7 != current 8' })
      }
      return { version: 9, config_version: 9, relations: options?.body?.relations ?? [], role_crossovers: [] }
    }
  } as unknown as import('../src/api/client.ts').ApiClient

  const result = await writeBassRebase(client, {
    relations: [
      { from_role: 'L', to_sub: 'SW-A', enabled: false },
      { from_role: 'R', to_sub: 'SW-B', enabled: true }
    ]
  }, { requestId: (attempt) => 'bass-a' + attempt })

  assert.equal(gets, 2)
  assert.equal(puts, 2)
  const sent = result.relations as Array<{ from_role: string; enabled: boolean }>
  assert.equal(sent.length, 2)
  assert.equal(sent.find((r) => r.from_role === 'L')?.enabled, false)
  assert.equal(sent.find((r) => r.from_role === 'R')?.enabled, true)
})
