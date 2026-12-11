import { test } from 'node:test'
import assert from 'node:assert/strict'
import {
  AES67_INPUT_SCHEMA,
  AES67_SAP_SCHEMA,
  createAes67Api,
  defaultMap,
  sapProfileText,
  validateSettings,
  type Aes67InputSettings
} from '../src/api/aes67.ts'
import type { ApiClient } from '../src/api/client.ts'

function settings(): Aes67InputSettings {
  return {
    schema: AES67_INPUT_SCHEMA,
    streams: [
      { group: '239.69.16.150', port: 5004, payload_type: 96, channels: 8, map: [0, 1, 2, 3, 4, 5, 6, 7] },
      { group: '239.69.16.151', port: 5004, payload_type: 96, channels: 8, map: [8, 9, 10, 11, 12, 13, 14, 15] }
    ]
  }
}

test('validateSettings accepts two same-port streams and their maps', () => {
  assert.deepEqual(validateSettings(settings()), [])
})

test('validateSettings: map is optional (auto mode); mixing map and no-map is rejected', () => {
  const auto = settings()
  delete auto.streams[0].map
  delete auto.streams[1].map
  assert.deepEqual(validateSettings(auto), [])

  const mixed = settings()
  delete mixed.streams[1].map
  assert.ok(validateSettings(mixed).some((issue) => issue.code === 'mapMixed'))
})

test('validateSettings rejects duplicate endpoints and map/channel mismatch', () => {
  const duplicate = settings()
  duplicate.streams[1].group = duplicate.streams[0].group
  assert.ok(validateSettings(duplicate).some((issue) => issue.code === 'duplicateEndpoint'))

  const badMap = settings()
  badMap.streams[0].map.pop()
  assert.ok(validateSettings(badMap).some((issue) => issue.code === 'mapLength'))

  const badGroup = settings()
  badGroup.streams[0].group = '239.69.16'
  assert.ok(validateSettings(badGroup).some((issue) => issue.code === 'group'))
})

test('validateSettings never carries user-visible prose: only codes and params', () => {
  const empty = settings()
  empty.streams = []
  empty.schema = 'wrong/v0'
  const issues = validateSettings(empty)
  assert.ok(issues.length >= 2)
  const allowed = new Set(['code', 'index', 'endpoint', 'expected'])
  for (const issue of issues) {
    for (const key of Object.keys(issue)) {
      assert.ok(allowed.has(key), 'unexpected issue field: ' + key)
    }
    assert.equal(typeof issue.code, 'string')
  }
})

test('defaultMap and SAP profile text never invent a stream map', () => {
  assert.deepEqual(defaultMap(3), [0, 1, 2])
  assert.deepEqual(defaultMap(0), [])
  assert.equal(
    sapProfileText({
      destination: '239.69.16.150',
      port: 5004,
      channels: 8,
      encoding: 'L24',
      sample_rate_hz: 48000,
      effective_ptime_us: 1000
    }),
    '239.69.16.150 / 5004 / 8ch / L24 / 48000Hz / 1000us'
  )
  assert.equal(sapProfileText(null), '')
})

test('createAes67Api GET parses slot_source and backend input_streams slots (map optional)', async () => {
  const fake = {
    get: async () => ({
      schema: AES67_INPUT_SCHEMA,
      available: true,
      path: '/var/lib/khaen/aes67-input.json',
      exists: true,
      config: {
        schema: AES67_INPUT_SCHEMA,
        streams: [
          { group: '239.69.16.150', port: 5004, payload_type: 96, channels: 2 },
          { group: '239.69.16.151', port: 5004, payload_type: 96, channels: 8 }
        ]
      },
      sha256: 'a'.repeat(64),
      validation: { ok: true, errors: [] },
      apply: { allowed: true, reason: null, target: 'khaen-rt-host' },
      reason: null,
      slot_source: 'auto',
      input_streams: [{ slots: [0, 1] }, { slots: [2, 3, 4, 5, 6, 7, 8, 9] }]
    })
  } as unknown as ApiClient
  const snapshot = await createAes67Api(fake).getInput()
  assert.equal(snapshot.slot_source, 'auto')
  assert.deepEqual(snapshot.input_streams[1].slots, [2, 3, 4, 5, 6, 7, 8, 9])
  assert.equal(snapshot.config?.streams[0].map, undefined)
})

test('createAes67Api PUT sends config + apply and parses the receipt', async () => {
  const calls: Array<{ path: string; body: unknown }> = []
  const receipt = {
    schema: AES67_INPUT_SCHEMA,
    ok: true,
    saved: true,
    changed: true,
    requested_apply: true,
    applied: true,
    path: '/var/lib/khaen/aes67-input.json',
    sha256: 'a'.repeat(64),
    config: settings(),
    validation: { ok: true, errors: [] },
    restart: { ok: true, target: 'khaen-rt-host', restarted_at: '2026-11-29T08:00:00Z' },
    reason: null
  }
  const fake = {
    get: async (path: string) => {
      calls.push({ path, body: null })
      return {
        schema: AES67_SAP_SCHEMA,
        available: true,
        reason: null,
        sessions: [],
        counters: null
      }
    },
    put: async (path: string, body: unknown) => {
      calls.push({ path, body })
      return receipt
    }
  } as unknown as ApiClient
  const api = createAes67Api(fake)
  const result = await api.putInput(settings(), true)
  assert.equal(result.applied, true)
  assert.equal(result.saved, true)
  assert.deepEqual(calls, [
    {
      path: '/api/aes67/input',
      body: { config: settings(), apply: true }
    }
  ])
})

test('createAes67Api GET parses SAP sessions and keeps profile_error', async () => {
  const fake = {
    get: async () => ({
      schema: AES67_SAP_SCHEMA,
      available: true,
      reason: null,
      sessions: [
        {
          key: '192.0.2.63:1a2b',
          name: 'NSP 8ch',
          sdp_sha256: 'b'.repeat(64),
          received_ms: 12,
          announce_period_ms: 30000,
          profile: { destination: '239.69.16.150', port: 5004, channels: 8 },
          profile_error: 'E_INPUT_PROFILE_BAD_SDP'
        }
      ],
      counters: { datagrams: 1, announcements: 1, deletions: 0, accepted: 1, rejected: 0, parse_errors: 0, expired: 0 }
    })
  } as unknown as ApiClient
  const snapshot = await createAes67Api(fake).getSap()
  assert.equal(snapshot.sessions.length, 1)
  assert.equal(snapshot.sessions[0].name, 'NSP 8ch')
  assert.equal(snapshot.sessions[0].profile_error, 'E_INPUT_PROFILE_BAD_SDP')
  assert.equal(snapshot.counters?.datagrams, 1)
})
