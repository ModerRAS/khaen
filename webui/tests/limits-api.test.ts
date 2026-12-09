import { test } from 'node:test'
import assert from 'node:assert/strict'
import { ApiError, type ApiClient } from '../src/api/client.ts'
import { DEFAULT_LIMITS, fetchLimits, parseLimits } from '../src/api/limits.ts'

function fakeClient(handler: () => Promise<unknown>): ApiClient {
  return { request: handler } as unknown as ApiClient
}

test('parseLimits: 缺字段用默认补齐，但整体仍算 server 值', () => {
  const parsed = parseLimits({ max_lanes: 16, crossover_taps_default: 2048 })
  assert.equal(parsed.max_lanes, 16)
  assert.equal(parsed.crossover_taps_default, 2048)
  assert.equal(parsed.max_latency_samples, DEFAULT_LIMITS.max_latency_samples)
  assert.deepEqual(parsed.crossover_modes, DEFAULT_LIMITS.crossover_modes)
})

test('parseLimits: 非对象回执抛 invalid_response', () => {
  assert.throws(() => parseLimits(null), (error: unknown) => {
    return error instanceof ApiError && error.code === 'invalid_response'
  })
})

test('fetchLimits: 后端可用时来源为 server', async () => {
  const result = await fetchLimits(fakeClient(async () => ({ max_lanes: 8 })))
  assert.equal(result.source, 'server')
  assert.equal(result.limits.max_lanes, 8)
  assert.equal(result.reason, null)
})

test('fetchLimits: 后端未实现时降级为 default 并给出原因', async () => {
  const result = await fetchLimits(
    fakeClient(async () => {
      throw new ApiError({ status: 404, code: 'not_found', message: 'not implemented' })
    })
  )
  assert.equal(result.source, 'default')
  assert.equal(result.limits.max_lanes, DEFAULT_LIMITS.max_lanes)
  assert.match(result.reason ?? '', /not implemented/)
})
