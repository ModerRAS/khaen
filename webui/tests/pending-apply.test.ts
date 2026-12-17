import test from 'node:test'
import assert from 'node:assert/strict'
import { ApiError } from '../src/api/client.ts'
import {
  appliedRecords,
  applyAllPending,
  applyPendingLayer,
  pendingCount,
  resetPendingLayers,
  setPendingLayer
} from '../src/stores/pending.ts'

function layer(key: string, group: string, apply: () => Promise<void>): void {
  setPendingLayer({
    key,
    group,
    entries: [{ key: key + '.level', label: 'level', from: '0.0 dB', to: '-6.0 dB' }],
    apply,
    discard: () => {}
  })
}

test('applyPendingLayer: page button path records applied and clears pending chip', async () => {
  resetPendingLayers()
  let calls = 0
  layer('volume', 'volume', async () => { calls += 1 })
  assert.equal(pendingCount.value, 1)
  assert.equal(await applyPendingLayer('volume'), true)
  assert.equal(calls, 1)
  assert.equal(pendingCount.value, 0, 'chip count must drop to zero after page apply')
  assert.equal(appliedRecords.value.length, 1, 'one applied record (with timestamp) must appear')
  assert.equal(appliedRecords.value[0].group, 'volume')
  assert.equal(typeof appliedRecords.value[0].at, 'number')
})

test('applyPendingLayer: failed apply keeps pending and records nothing', async () => {
  resetPendingLayers()
  layer('routing', 'routing', async () => { throw new Error('daemon said no') })
  await assert.rejects(() => applyPendingLayer('routing'), /daemon said no/)
  assert.equal(pendingCount.value, 1, 'failed layer stays pending for retry')
  assert.equal(appliedRecords.value.length, 0, 'never record a failed apply as applied')
})

test('applyAllPending: batch path reuses the same implementation and records each layer', async () => {
  resetPendingLayers()
  const calls: string[] = []
  layer('routing', 'routing', async () => { calls.push('routing') })
  layer('volume', 'volume', async () => { calls.push('volume') })
  const result = await applyAllPending()
  assert.deepEqual(result, { appliedGroups: ['routing', 'volume'], failedGroup: null, reason: null })
  assert.deepEqual(calls, ['routing', 'volume'], 'fixed apply order')
  assert.equal(pendingCount.value, 0)
  assert.equal(appliedRecords.value.length, 2)
})

test('applyAllPending: failure reason keeps daemon code, message and details (T406)', async () => {
  resetPendingLayers()
  layer('routing', 'routing', async () => {})
  layer('attrs', 'attrs', async () => {
    throw new ApiError({ status: 503, code: 'device_offline', message: 'rt-host is unavailable', details: { socket: '/run/khaen/rt-host.sock' } })
  })
  const result = await applyAllPending()
  assert.deepEqual(result.appliedGroups, ['routing'])
  assert.equal(result.failedGroup, 'attrs')
  assert.equal(result.reason, 'device_offline · rt-host is unavailable · {"socket":"/run/khaen/rt-host.sock"}')
  assert.equal(pendingCount.value, 1, 'failed layer stays pending for retry')
})
