import { test } from 'node:test'
import assert from 'node:assert/strict'
import { ApiClient, ApiError } from '../src/api/client.ts'
import {
  UPDATE_STATUS_SCHEMA,
  compareVersions,
  createUpdateApi,
  isNewerVersion,
  isTerminalStep,
  isUpdateStep,
  normalizeVersion,
  parseUpdateStatus
} from '../src/api/update.ts'
import { buildUpdateJob, buildUpdateStatus, updateScenario } from './update-fixtures.ts'
import { createRecordingFetch, jsonResponse } from '../scripts/mock-test-support.mjs'

const CSRF = 'csrf-update-test'

function clientFor(handler) {
  const recording = createRecordingFetch(handler)
  const client = new ApiClient({
    baseUrl: 'http://daemon.test',
    fetchImpl: recording.fetch,
    csrfToken: () => CSRF
  })
  return { api: createUpdateApi(client), calls: recording.calls }
}

async function captureError(run) {
  try {
    await run()
  } catch (error) {
    assert.ok(error instanceof ApiError, 'expected ApiError, got ' + String(error))
    return error
  }
  return assert.fail('expected the call to reject')
}

test('parseUpdateStatus keeps every field the card displays', () => {
  const status = parseUpdateStatus(buildUpdateStatus())
  assert.equal(status.schema, UPDATE_STATUS_SCHEMA)
  assert.equal(status.enabled, true)
  assert.equal(status.current.version, '0.2.19')
  assert.equal(status.current.commit?.slice(0, 7), '0123456')
  assert.equal(status.latest?.version, '0.3.0')
  assert.equal(status.latest?.size, 4194304)
  assert.equal(status.latest?.sha256?.length, 64)
  assert.equal(status.update_available, true)
  assert.equal(status.checked_at, '2026-12-13T10:00:00Z')
  assert.equal(status.job, null)
  assert.equal(status.rollback.available, true)
  assert.equal(status.rollback.version, '0.2.9')
  assert.equal(status.capability.available, true)
  assert.equal(status.auto_rollback, true)
  assert.equal(status.install_timeout_ms, 180000)
  assert.deepEqual(status.reasons, {})
})

test('parseUpdateStatus keeps the job step label/progress/error verbatim', () => {
  const status = parseUpdateStatus(updateScenario('failed'))
  assert.ok(status.job !== null)
  assert.equal(status.job.step, 'failed')
  assert.equal(status.job.progress, 0.4)
  assert.equal(status.job.step_label, 'failed: sha256 mismatch for khaen-0.3.0-linux-x86_64.tar.gz')
  assert.equal(status.job.error?.code, 'E_UPDATE_SHA_MISMATCH')
  assert.match(String(status.job.error?.message), /sha256 mismatch/)
})

test('parseUpdateStatus clamps progress but never invents it', async () => {
  const tooBig = parseUpdateStatus(buildUpdateStatus({ job: buildUpdateJob({ progress: 3 }) }))
  assert.equal(tooBig.job?.progress, 1)
  const tooSmall = parseUpdateStatus(buildUpdateStatus({ job: buildUpdateJob({ progress: -2 }) }))
  assert.equal(tooSmall.job?.progress, 0)
  const missing = await captureError(async () =>
    parseUpdateStatus(buildUpdateStatus({ job: { id: 'x', step: 'downloading' } }))
  )
  assert.equal(missing.code, 'invalid_response')
  assert.match(missing.message, /job\.progress/)
})

test('parseUpdateStatus rejects structural drift instead of guessing', async () => {
  const noCurrent = await captureError(async () =>
    parseUpdateStatus(buildUpdateStatus({ current: null }))
  )
  assert.equal(noCurrent.code, 'invalid_response')
  const noEnabled = await captureError(async () =>
    parseUpdateStatus(buildUpdateStatus({ enabled: 'yes' }))
  )
  assert.match(noEnabled.message, /enabled/)
  const noCapability = await captureError(async () =>
    parseUpdateStatus(buildUpdateStatus({ capability: null }))
  )
  assert.match(noCapability.message, /capability/)
})

test('parseUpdateStatus accepts the never-checked and disabled shapes', () => {
  const never = parseUpdateStatus(updateScenario('never-checked'))
  assert.equal(never.latest, null)
  assert.equal(never.checked_at, null)
  const disabled = parseUpdateStatus(updateScenario('disabled'))
  assert.equal(disabled.enabled, false)
  assert.match(String(disabled.disabled_reason), /KHAEN_UPDATE=0/)
})

test('version comparison matches the daemon semantics', () => {
  assert.equal(normalizeVersion(' v0.3.0 '), '0.3.0')
  assert.equal(compareVersions('0.3.0', '0.2.19'), 1)
  assert.equal(compareVersions('0.2.9', '0.2.19'), -1)
  assert.equal(compareVersions('v0.2.19', '0.2.19'), 0)
  assert.equal(compareVersions('0.3.0', '0.3.0-rc1'), 1)
  assert.equal(compareVersions('0.10.0', '0.9.9'), 1)
  assert.equal(isNewerVersion('0.3.0', '0.2.19'), true)
  assert.equal(isNewerVersion('0.2.19', '0.2.19'), false)
  assert.equal(isNewerVersion(null, '0.2.19'), false)
})

test('step helpers know the daemon step codes and terminal states', () => {
  assert.equal(isUpdateStep('downloading'), true)
  assert.equal(isUpdateStep('installing'), true)
  assert.equal(isUpdateStep('rebooting'), false)
  assert.equal(isTerminalStep('succeeded'), true)
  assert.equal(isTerminalStep('rolled_back'), true)
  assert.equal(isTerminalStep('installing'), false)
  assert.equal(isTerminalStep(null), false)
})

test('the api module calls the documented paths/methods and parses 202 bodies', async () => {
  const status = buildUpdateStatus()
  const { api, calls } = clientFor((call) => {
    if (call.url.endsWith('/api/update/apply')) {
      return jsonResponse(202, buildUpdateStatus({ job: buildUpdateJob() }))
    }
    return jsonResponse(200, status)
  })

  await api.fetchStatus()
  assert.equal(calls[0].method, 'GET')
  assert.equal(calls[0].url, 'http://daemon.test/api/update/status')

  await api.check()
  assert.equal(calls[1].method, 'POST')
  assert.equal(calls[1].url, 'http://daemon.test/api/update/check')
  assert.equal(calls[1].headers['X-KHAEN-CSRF'], CSRF)

  const applied = await api.apply({ version: '0.3.0', allow_downgrade: false })
  assert.equal(calls[2].method, 'POST')
  assert.equal(calls[2].url, 'http://daemon.test/api/update/apply')
  assert.equal(calls[2].headers['X-KHAEN-CSRF'], CSRF)
  assert.deepEqual(JSON.parse(String(calls[2].body)), { version: '0.3.0', allow_downgrade: false })
  assert.equal(applied.job?.step, 'downloading')
  assert.equal(applied.job?.progress, 0.25)

  await api.rollback()
  assert.equal(calls[3].method, 'POST')
  assert.equal(calls[3].url, 'http://daemon.test/api/update/rollback')
})

test('daemon error codes/messages pass through unchanged (no local rewording)', async () => {
  const { api } = clientFor(() =>
    jsonResponse(409, {
      error: {
        code: 'E_UPDATE_BUSY',
        message: 'another update job is already running: upd-1-0 (update step downloading, 25%)',
        details: { job_id: 'upd-1-0' }
      }
    })
  )
  const error = await captureError(async () => api.apply())
  assert.equal(error.status, 409)
  assert.equal(error.code, 'E_UPDATE_BUSY')
  assert.match(error.message, /another update job is already running/)
})

test('check failures keep the stable code and the real message', async () => {
  const { api } = clientFor(() =>
    jsonResponse(502, {
      error: {
        code: 'E_UPDATE_NETWORK',
        message: 'cannot reach the update source: cannot connect to 127.0.0.1:9 for https://example.test',
        details: {}
      }
    })
  )
  const error = await captureError(async () => api.check())
  assert.equal(error.code, 'E_UPDATE_NETWORK')
  assert.match(error.message, /cannot connect to 127\.0\.0\.1:9/)
})
