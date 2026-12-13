import { test } from 'node:test'
import assert from 'node:assert/strict'
import { ApiError } from '../src/api/client.ts'
import {
  createInitialUpdateState,
  createUpdateController,
  formatUpdateError,
  toUpdateErrorInfo
} from '../src/stores/update.ts'
import { buildUpdateJob, buildUpdateStatus, updateScenario } from './update-fixtures.ts'

/** 可控时钟/定时器：测试自己决定「1.5 s 后轮询」何时发生。 */
function createClock() {
  const timers = []
  return {
    now: () => 1_000_000,
    schedule: (callback, delayMs) => {
      const handle = { callback, delayMs, cancelled: false }
      timers.push(handle)
      return handle
    },
    cancel: (handle) => {
      handle.cancelled = true
    },
    pending: () => timers.filter((handle) => !handle.cancelled),
    fireLast: async () => {
      const handle = timers[timers.length - 1]
      handle.cancelled = true
      await handle.callback()
    }
  }
}

function createFakeApi(queue) {
  const calls = { status: 0, check: 0, apply: 0, rollback: 0 }
  async function next(kind) {
    calls[kind] += 1
    const entry = queue[kind]?.shift()
    if (entry === undefined) {
      throw new Error('no ' + kind + ' fixture left')
    }
    if (entry instanceof Error) {
      throw entry
    }
    if (typeof entry === 'function') {
      return await entry()
    }
    return entry
  }
  return {
    calls,
    api: {
      fetchStatus: () => next('status'),
      check: () => next('check'),
      apply: () => next('apply'),
      rollback: () => next('rollback')
    }
  }
}

test('start() loads the status once and exposes it', async () => {
  const state = createInitialUpdateState()
  const clock = createClock()
  const fake = createFakeApi({ status: [buildUpdateStatus()] })
  const controller = createUpdateController(state, { api: fake.api, ...clock })
  await controller.start()
  assert.equal(fake.calls.status, 1)
  assert.equal(state.phase, 'ready')
  assert.equal(state.data?.current.version, '0.2.19')
  assert.equal(state.loadedAt, 1_000_000)
  assert.equal(state.error, null)
  assert.equal(clock.pending().length, 0, 'no polling without a running job')
})

test('a running job schedules polling and progress stays exactly what the backend said', async () => {
  const state = createInitialUpdateState()
  const clock = createClock()
  const first = updateScenario('downloading')
  const second = updateScenario('downloading')
  const fake = createFakeApi({ status: [first, second] })
  const controller = createUpdateController(state, { api: fake.api, ...clock })
  await controller.start()
  assert.equal(clock.pending().length, 1)
  assert.equal(state.data?.job?.progress, 0.25)
  await clock.fireLast()
  assert.equal(fake.calls.status, 2)
  assert.equal(state.data?.job?.progress, 0.25, 'the controller must not advance progress by itself')
  assert.equal(clock.pending().length, 1, 'still polling while the job is running')
})

test('polling stops at a terminal job', async () => {
  const state = createInitialUpdateState()
  const clock = createClock()
  const fake = createFakeApi({
    status: [updateScenario('downloading'), updateScenario('succeeded')]
  })
  const controller = createUpdateController(state, { api: fake.api, ...clock })
  await controller.start()
  await clock.fireLast()
  assert.equal(state.data?.job?.step, 'succeeded')
  assert.equal(clock.pending().length, 0, 'terminal job must stop the polling timer')
  assert.equal(controller.isPolling(), false)
})

test('apply() takes the 202 snapshot and starts polling', async () => {
  const state = createInitialUpdateState()
  const clock = createClock()
  const fake = createFakeApi({
    status: [buildUpdateStatus()],
    apply: [buildUpdateStatus({ job: buildUpdateJob() })]
  })
  const controller = createUpdateController(state, { api: fake.api, ...clock })
  await controller.start()
  await controller.apply()
  assert.equal(fake.calls.apply, 1)
  assert.equal(state.data?.job?.step, 'downloading')
  assert.equal(state.action, null)
  assert.equal(state.actionError, null)
  assert.equal(clock.pending().length, 1)
})

test('a 409 E_UPDATE_BUSY is kept verbatim as the action error', async () => {
  const state = createInitialUpdateState()
  const clock = createClock()
  const busy = new ApiError({
    status: 409,
    code: 'E_UPDATE_BUSY',
    message: 'another update job is already running: upd-1-0 (update step downloading, 25%)',
    details: { job_id: 'upd-1-0' }
  })
  const fake = createFakeApi({ status: [buildUpdateStatus()], apply: [busy] })
  const controller = createUpdateController(state, { api: fake.api, ...clock })
  await controller.start()
  await controller.apply()
  assert.equal(state.actionError?.code, 'E_UPDATE_BUSY')
  assert.match(String(state.actionError?.message), /another update job is already running/)
  assert.equal(state.actionErrorAction, 'applying')
  assert.equal(
    formatUpdateError(state.actionError),
    'E_UPDATE_BUSY · another update job is already running: upd-1-0 (update step downloading, 25%)'
  )
})

test('check() failures keep daemon code+message and do not wipe the last snapshot', async () => {
  const state = createInitialUpdateState()
  const clock = createClock()
  const failure = new ApiError({
    status: 502,
    code: 'E_UPDATE_NETWORK',
    message: 'cannot reach the update source: connection refused'
  })
  const fake = createFakeApi({ status: [buildUpdateStatus()], check: [failure] })
  const controller = createUpdateController(state, { api: fake.api, ...clock })
  await controller.start()
  await controller.check()
  assert.equal(state.actionErrorAction, 'checking')
  assert.equal(state.actionError?.code, 'E_UPDATE_NETWORK')
  assert.equal(state.data?.current.version, '0.2.19', 'the last successful snapshot is kept')
})

test('a failed poll keeps the last snapshot and records the error', async () => {
  const state = createInitialUpdateState()
  const clock = createClock()
  const fake = createFakeApi({
    status: [updateScenario('downloading'), new Error('network down')]
  })
  const controller = createUpdateController(state, { api: fake.api, ...clock })
  await controller.start()
  await clock.fireLast()
  assert.equal(state.error?.code, 'unknown_error')
  assert.equal(state.error?.message, 'network down')
  assert.equal(state.data?.job?.step, 'downloading')
  assert.equal(state.phase, 'ready')
})

test('network/unknown causes are reported without pretending to be daemon errors', () => {
  assert.deepEqual(toUpdateErrorInfo(new Error('boom')), { code: 'unknown_error', message: 'boom' })
  assert.equal(toUpdateErrorInfo('plain string').message, 'plain string')
  assert.equal(formatUpdateError(null), null)
})

test('repeated actions are ignored while one is in flight', async () => {
  const state = createInitialUpdateState()
  const clock = createClock()
  let resolveApply
  const pending = new Promise((resolve) => {
    resolveApply = resolve
  })
  const fake = createFakeApi({
    status: [buildUpdateStatus()],
    apply: [() => pending]
  })
  const controller = createUpdateController(state, { api: fake.api, ...clock })
  await controller.start()
  const running = controller.apply()
  assert.equal(state.action, 'applying')
  await controller.apply()
  assert.equal(fake.calls.apply, 1, 'a second click while applying must not send another request')
  resolveApply(buildUpdateStatus({ job: buildUpdateJob() }))
  await running
  assert.equal(state.action, null)
})
