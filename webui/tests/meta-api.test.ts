import { test } from 'node:test'
import assert from 'node:assert/strict'
import { ApiClient } from '../src/api/client.ts'
import {
  META_PATH,
  capabilityReason,
  createMetaApi,
  opState,
  parseMeta,
  speakerTestReason,
  speakerTestState,
  surfaceState
} from '../src/api/meta.ts'
import { createRecordingFetch, jsonResponse } from '../scripts/mock-test-support.mjs'

const META = {
  // 真实 daemon /api/meta 的 api_version 是整数（mock 之前用字符串，两边都接受）。
  api_version: 1,
  web_version: '0.3.0',
  ops: ['status', 'mute', 'prepare', 'commit', 'abort', 'coeff', 'surface', 'inspect', 'rollback'],
  surfaces: ['volume', 'routing', 'layout', 'format', 'mode'],
  calibration: { wired: false, reason: 'calibration job backend is not wired' },
  host_link: { target: 'rt-host', mode: 'socket', connected: true, socket: '/run/khaen/host.sock' },
  not_wired: [
    { op: 'calibration.jobs', reason: 'calibration job backend is not wired' }
  ]
}

test('parseMeta reads the real capability document (no ok field required)', () => {
  const meta = parseMeta(META)
  assert.equal(meta.apiVersion, '1')
  // 旧/mock 形态给字符串时也归一化成 string（同一能力文档两种历史形状都接受）。
  assert.equal(parseMeta({ ...META, api_version: '1' }).apiVersion, '1')
  assert.equal(meta.webVersion, '0.3.0')
  assert.deepEqual(meta.surfaces, ['volume', 'routing', 'layout', 'format', 'mode'])
  assert.deepEqual(meta.surfaceStates, {})
  assert.equal(meta.calibration.wired, false)
  assert.equal(meta.calibration.reason, META.calibration.reason)
  assert.equal(meta.hostLink?.connected, true)
  assert.equal(meta.notWired.length, 1)
  assert.equal(meta.notWired[0].op, 'calibration.jobs')
  assert.equal(meta.notWired[0].surface, null)
  assert.equal(meta.notWired[0].reason, META.not_wired[0].reason)
  for (const surface of ['volume', 'routing', 'layout', 'format', 'mode']) {
    assert.equal(surfaceState(meta, surface), 'wired', surface)
  }
  assert.equal(opState(meta, 'surface'), 'wired')
  assert.equal(opState(meta, 'calibration.jobs'), 'not_wired')
})

test('parseMeta accepts the object surfaces shape and surface-scoped not_wired entries', () => {
  const meta = parseMeta({
    surfaces: { volume: true, routing: false, layout: true },
    ops: [],
    not_wired: [{ surface: 'routing', reason: 'plan graph editor is not wired' }]
  })
  assert.deepEqual(meta.surfaces, ['volume', 'layout'])
  assert.equal(meta.surfaceStates.routing, false)
  assert.equal(surfaceState(meta, 'routing'), 'not_wired')
  assert.equal(surfaceState(meta, 'layout'), 'wired')
  assert.equal(surfaceState(meta, 'mode'), 'unknown')
  assert.equal(capabilityReason(meta, { surface: 'routing' }), 'plan graph editor is not wired')
  assert.equal(capabilityReason(meta, { op: 'surface' }), null)
})

test('capability states are unknown (not wired) when the snapshot is missing', () => {
  assert.equal(surfaceState(null, 'volume'), 'unknown')
  assert.equal(opState(null, 'surface'), 'unknown')
  assert.equal(capabilityReason(null, { surface: 'volume' }), null)
})

test('parseMeta rejects type drift instead of treating it as full capability', () => {
  assert.throws(() => parseMeta(null), /body must be an object/)
  assert.throws(() => parseMeta({ surfaces: [1] }), /surfaces entries must be strings/)
  assert.throws(() => parseMeta({ surfaces: { volume: 'yes' } }), /must be a boolean/)
  assert.throws(() => parseMeta({ not_wired: [{ reason: 'no key' }] }), /must carry op or surface/)
  assert.throws(() => parseMeta({ ops: 'status' }), /ops must be an array/)
})

test('parseMeta reads the speaker_test capability block and gates the tone buttons (B3)', () => {
  // 开关打开 + rt-host 广播 test_tone：唯一允许点「测试音」的状态。
  const wired = parseMeta({
    ...META,
    speaker_test: {
      configured: true,
      wired: true,
      code: null,
      window: { configured: true, spec: '09:00-11:00,15:00-17:00' },
      reason: null
    }
  })
  assert.equal(wired.speakerTest?.wired, true)
  assert.equal(wired.speakerTest?.windowSpec, '09:00-11:00,15:00-17:00')
  assert.equal(speakerTestState(wired), 'wired')
  assert.equal(speakerTestReason(wired), null)

  // 默认部署（KHAEN_SPEAKER_TEST 未开）：预先禁用并给出 daemon 原文原因。
  const blocked = parseMeta({
    ...META,
    not_wired: [{ op: 'speaker_test', reason: 'KHAEN_SPEAKER_TEST is not enabled' }],
    speaker_test: {
      configured: false,
      wired: false,
      code: 'not_wired',
      window: { configured: false, spec: null },
      reason: 'KHAEN_SPEAKER_TEST is not enabled'
    }
  })
  assert.equal(speakerTestState(blocked), 'not_wired')
  assert.equal(speakerTestReason(blocked), 'KHAEN_SPEAKER_TEST is not enabled')

  // 老 daemon 没有 speaker_test 块，但 not_wired 里有 op 条目：同样能禁用 + 显示原因。
  const legacy = parseMeta({ ...META, not_wired: [{ op: 'speaker_test', reason: 'not enabled by configuration' }] })
  assert.equal(legacy.speakerTest, null)
  assert.equal(speakerTestState(legacy), 'not_wired')
  assert.equal(speakerTestReason(legacy), 'not enabled by configuration')

  // 什么都没上报：unknown（不冒充可用，也不倒过来禁用），且没有原因可显示。
  const silent = parseMeta(META)
  assert.equal(silent.speakerTest, null)
  assert.equal(speakerTestState(silent), 'unknown')
  assert.equal(speakerTestReason(silent), null)
  assert.equal(speakerTestState(null), 'unknown')
})

test('parseMeta rejects speaker_test type drift instead of assuming the tone is wired', () => {
  assert.throws(() => parseMeta({ speaker_test: { wired: 'yes' } }), /wired must be a boolean/)
  assert.throws(() => parseMeta({ speaker_test: { window: { configured: 1 } } }), /configured must be a boolean/)
  assert.throws(() => parseMeta({ speaker_test: 'on' }), /speaker_test must be an object or null/)
})

test('meta API fetches GET /api/meta with credentials and no CSRF', async () => {
  const recording = createRecordingFetch(() => jsonResponse(200, META))
  const client = new ApiClient({ baseUrl: 'http://mock.local', fetchImpl: recording.fetch, csrfToken: () => 'csrf-test' })
  const api = createMetaApi(client)
  const meta = await api.fetch()
  assert.equal(meta.apiVersion, '1')
  assert.equal(recording.calls.length, 1)
  const call = recording.calls[0]
  assert.equal(String(call.url), 'http://mock.local' + META_PATH)
  assert.equal(call.method, 'GET')
  assert.equal(call.credentials, 'include')
  assert.equal(call.headers['X-KHAEN-CSRF'], undefined)
})
