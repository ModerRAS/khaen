import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { ApiError, type ApiClient } from '../src/api/client.ts'
import { DEFAULT_LIMITS, fetchLimits, LIMITS_PATH } from '../src/api/limits.ts'
import { ensureLimits, limitsFromDefault, limitsState, limitsValue, resetLimits } from '../src/stores/limits.ts'
import zhSys from '../src/i18n/messages/sysV2.zh-CN.ts'
import enSys from '../src/i18n/messages/sysV2.en-US.ts'

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const STORE_SOURCE = readFileSync(join(ROOT, 'src', 'stores', 'limits.ts'), 'utf8')
const SYSTEM_SOURCE = readFileSync(join(ROOT, 'src', 'views', 'SystemView.vue'), 'utf8')

/**
 * D-12 回归：fetchLimits 把失败伪装成内置默认上限。
 *
 * 现场：catch 里 return DEFAULT_LIMITS，ApiError 的 code/details 全丢；调用点还是无参
 * fetchLimits()（默认 client：不带会话/CSRF，401 也不跳登录）。页面于是把「默认上限」
 * 当成设备能力继续渲染。
 * 现在：失败保留默认值但带 reason（daemon 原始 code · message）+ error 对象，
 * 并且上限状态由共享 client 读取、页面能显示「上限来自默认值，读取失败：…」。
 */

const REAL = { ok: true, max_lanes: 22, crossover_taps_default: 2048 }

function fakeClient(handler: () => Promise<unknown>, calls?: string[]): ApiClient {
  return {
    request: async (method: string, path: string) => {
      calls?.push(method + ' ' + path)
      return await handler()
    }
  } as unknown as ApiClient
}

test('D-12: a failed read returns the defaults WITH the daemon reason and the error object', async () => {
  const failure = new ApiError({
    status: 503,
    code: 'limits_unavailable',
    message: 'cannot compose limits: runtime status unavailable',
    details: { field: 'block_frames' }
  })
  const result = await fetchLimits(fakeClient(async () => { throw failure }))
  assert.equal(result.source, 'default')
  assert.deepEqual(result.limits, DEFAULT_LIMITS, 'the defaults are still returned for degraded rendering')
  assert.equal(result.limits.sample_rate, null, 'runtime fields must never be fabricated')
  assert.equal(result.error, failure, 'the caller must get the error object itself')
  assert.match(result.reason ?? '', /limits_unavailable/)
  assert.match(result.reason ?? '', /cannot compose limits/)
})

test('D-12: a non-Api failure also reports a reason instead of pretending it read limits', async () => {
  const result = await fetchLimits(fakeClient(async () => { throw new Error('boom') }))
  assert.equal(result.source, 'default')
  assert.equal(result.reason, 'boom')
  assert.equal(result.error, null)
})

test('D-12: a successful read keeps source=server and no error', async () => {
  const result = await fetchLimits(fakeClient(async () => REAL))
  assert.equal(result.source, 'server')
  assert.equal(result.reason, null)
  assert.equal(result.error, null)
  assert.equal(result.limits.max_lanes, 22)
})

test('D-12: the store keeps the failure and exposes it (source, reason, error)', async () => {
  resetLimits()
  const calls: string[] = []
  const failure = new ApiError({ status: 403, code: 'forbidden', message: 'csrf token mismatch' })
  await ensureLimits(false, fakeClient(async () => { throw failure }, calls))
  assert.equal(limitsState.phase, 'ready')
  assert.equal(limitsState.source, 'default')
  assert.equal(limitsFromDefault(), true)
  assert.equal(limitsState.error?.code, 'forbidden', 'the store keeps the daemon code')
  assert.match(limitsState.reason ?? '', /forbidden/)
  assert.equal(limitsValue().max_lanes, DEFAULT_LIMITS.max_lanes)
  assert.deepEqual(calls, ['GET ' + LIMITS_PATH], 'the read must go through the injected (shared) client')
})

test('D-12: a later successful read clears the failure and caches it', async () => {
  resetLimits()
  let served = 0
  const client = fakeClient(async () => {
    served += 1
    return REAL
  })
  await ensureLimits(false, client)
  assert.equal(limitsState.source, 'server')
  assert.equal(limitsState.error, null)
  assert.equal(limitsFromDefault(), false)
  assert.equal(limitsValue().max_lanes, 22)
  await ensureLimits(false, client)
  assert.equal(served, 1, 'the 60s cache must keep the second call off the wire')
  resetLimits()
})

test('D-12: the store reads limits through the shared client, not a bare default one', () => {
  assert.ok(
    STORE_SOURCE.includes('fetchLimits(client)'),
    'fetchLimits must receive the client (session/CSRF/401 handling)'
  )
  assert.ok(
    STORE_SOURCE.includes("import { apiClient } from './session.ts'"),
    'the store must default to the shared apiClient'
  )
  assert.ok(!/fetchLimits\(\)/.test(STORE_SOURCE), 'a bare fetchLimits() would bypass the session client')
})

test('D-12: the page can say "limits came from the built-in defaults; reading failed: …"', () => {
  assert.ok(SYSTEM_SOURCE.includes("t('sysV2.limitsFallback'"), 'the system page must render the fallback notice')
  assert.ok(SYSTEM_SOURCE.includes("t('sysV2.limitsSource'"), 'the page must show where the limits came from')
  assert.ok(SYSTEM_SOURCE.includes('ensureLimits('), 'the page must actually load the limits')
  assert.ok(zhSys.sysV2.limitsFallback.includes('{reason}'), 'zh-CN fallback copy must interpolate the reason')
  assert.ok(enSys.sysV2.limitsFallback.includes('{reason}'), 'en-US fallback copy must interpolate the reason')
})
