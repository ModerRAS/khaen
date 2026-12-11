import { test } from 'node:test'
import assert from 'node:assert/strict'
import { ApiClient, ApiError } from '../src/api/client.ts'
import {
  createSystemApi,
  parsePasswordChangeResponse,
  probeWriteSession
} from '../src/api/system.ts'
import { createInitialSessionState, createSessionController } from '../src/stores/session.ts'

/**
 * D-02 回归：改完密码后所有写操作 403。
 *
 * 根因链：POST /api/system/password 回 {csrf, expires_in} + 新 Set-Cookie，并把旧会话全部作废；
 * 前端把响应体丢掉 → 之后所有写请求带旧 csrf → daemon 回 403 forbidden（不是 401，所以不跳登录）。
 * 这里锁四件事：
 *  1. 改密响应里的新 csrf 被解析出来（不再丢）；
 *  2. 会话 store 的 setter 把新 csrf/过期时间写回（写请求立刻用新令牌）；
 *  3. 任何写请求的 403 forbidden 只触发一次会话刷新 + 重试一次，且重试带的是新 csrf；
 *  4. 自检探针：403 = 失败（带 daemon 原始 code/message），其它状态 = 写通路已通过 CSRF 门。
 */

const NOW = Date.parse('2026-12-12T00:00:00.000Z')

function jsonResponse(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json' }
  })
}

function forbidden(message = 'csrf token mismatch'): Response {
  return jsonResponse(403, { error: { code: 'forbidden', message, details: { header: 'X-KHAEN-CSRF' } } })
}

test('parsePasswordChangeResponse keeps the newly issued csrf and expiry', () => {
  assert.deepEqual(parsePasswordChangeResponse({ csrf: 'csrf-new', expires_in: 28800 }), {
    csrf: 'csrf-new',
    expires_in: 28800
  })
  // 旧 daemon / 契约漂移：缺失字段如实 null（调用方必须退回 ensureSession({force:true})）。
  assert.deepEqual(parsePasswordChangeResponse({}), { csrf: null, expires_in: null })
  assert.deepEqual(parsePasswordChangeResponse(null), { csrf: null, expires_in: null })
  assert.deepEqual(parsePasswordChangeResponse({ csrf: '', expires_in: -1 }), { csrf: null, expires_in: null })
})

test('createSystemApi.changePassword returns the new session token from the response body', async () => {
  const seen: Array<{ headers: Record<string, string>; body: string }> = []
  const fetchImpl = async (_input: string, init?: RequestInit): Promise<Response> => {
    seen.push({
      headers: (init?.headers ?? {}) as Record<string, string>,
      body: String(init?.body ?? '')
    })
    return jsonResponse(200, { csrf: 'csrf-rotated', expires_in: 3600 })
  }
  const api = createSystemApi(new ApiClient({ fetchImpl, csrfToken: () => 'csrf-old' }))
  const token = await api.changePassword('old-password', 'new-password')
  assert.deepEqual(token, { csrf: 'csrf-rotated', expires_in: 3600 })
  assert.equal(seen[0].headers['X-KHAEN-CSRF'], 'csrf-old')
  assert.deepEqual(JSON.parse(seen[0].body), { old: 'old-password', new: 'new-password' })
})

test('the session store setter swaps in the new csrf so write requests stop using the old one', () => {
  const state = createInitialSessionState()
  const controller = createSessionController(state, {
    auth: {
      status: async () => ({ configured: true, authenticated: true }),
      session: async () => ({ authenticated: true, csrf: 'csrf-first', expires_at: '2026-12-13T00:00:00.000Z' }),
      login: async () => ({ csrf: 'csrf-login', expires_in: 3600 }),
      setup: async () => ({ csrf: 'csrf-setup', expires_in: 3600 }),
      logout: async () => undefined
    },
    now: () => NOW
  })
  // 初始会话
  state.csrfToken = 'csrf-old'
  state.authenticated = true
  state.status = 'authenticated'
  controller.applySessionToken({ csrf: 'csrf-new', expires_in: 120 })
  assert.equal(state.csrfToken, 'csrf-new')
  assert.equal(state.status, 'authenticated')
  assert.equal(state.expiresAt, new Date(NOW + 120_000).toISOString())
  // csrf 缺失：不动状态（调用方退回 ensureSession({force:true})）
  controller.applySessionToken({ csrf: null, expires_in: 120 })
  assert.equal(state.csrfToken, 'csrf-new')
  controller.applySessionToken({ csrf: '', expires_in: null })
  assert.equal(state.csrfToken, 'csrf-new')
})

test('a write rejected with 403 forbidden refreshes the session once and retries with the new csrf', async () => {
  let csrf = 'csrf-old'
  let refreshed = 0
  const attempts: Array<string | undefined> = []
  const fetchImpl = async (_input: string, init?: RequestInit): Promise<Response> => {
    const headers = (init?.headers ?? {}) as Record<string, string>
    attempts.push(headers['X-KHAEN-CSRF'])
    if (headers['X-KHAEN-CSRF'] === 'csrf-old') {
      return forbidden()
    }
    return jsonResponse(200, { ok: true })
  }
  const client = new ApiClient({
    fetchImpl,
    csrfToken: () => csrf,
    onForbidden: () => {
      refreshed += 1
      csrf = 'csrf-refreshed'
    }
  })
  const result = await client.put('/api/routing', { cells: [] })
  assert.deepEqual(result, { ok: true })
  assert.equal(refreshed, 1, 'exactly one session refresh per rejected write')
  assert.deepEqual(attempts, ['csrf-old', 'csrf-refreshed'], 'the retry must carry the refreshed csrf')
})

test('the retry happens only once: a second 403 is surfaced with the daemon code', async () => {
  let refreshed = 0
  let count = 0
  const client = new ApiClient({
    fetchImpl: async () => {
      count += 1
      return forbidden('still rejecting')
    },
    csrfToken: () => 'csrf-old',
    onForbidden: () => {
      refreshed += 1
    }
  })
  const error = await client.post('/api/commit', { engine_token: 'stale' }).then(
    () => null,
    (cause: unknown) => cause
  )
  assert.ok(error instanceof ApiError)
  assert.equal(error.status, 403)
  assert.equal(error.code, 'forbidden')
  assert.equal(error.message, 'still rejecting')
  assert.equal(refreshed, 1)
  assert.equal(count, 2)
})

test('other 403 codes (sound window / policy) are never retried', async () => {
  let refreshed = 0
  let count = 0
  const client = new ApiClient({
    fetchImpl: async () => {
      count += 1
      return jsonResponse(403, { error: { code: 'sound_window_closed', message: 'outside the audible window' } })
    },
    csrfToken: () => 'csrf-old',
    onForbidden: () => {
      refreshed += 1
    }
  })
  const error = await client.post('/api/speaker-test', { dac: 0 }).then(
    () => null,
    (cause: unknown) => cause
  )
  assert.ok(error instanceof ApiError)
  assert.equal(error.code, 'sound_window_closed')
  assert.equal(refreshed, 0)
  assert.equal(count, 1)
})

test('an idle GET is never retried on 403', async () => {
  let refreshed = 0
  let count = 0
  const client = new ApiClient({
    fetchImpl: async () => {
      count += 1
      return forbidden()
    },
    onForbidden: () => {
      refreshed += 1
    }
  })
  await client.get('/api/routing').catch(() => null)
  assert.equal(count, 1)
  assert.equal(refreshed, 0)
})

test('probeWriteSession reports 403 as a failure and any handler-level status as usable', async () => {
  const failing = await probeWriteSession({
    post: async () => {
      throw new ApiError({ status: 403, code: 'forbidden', message: 'csrf token mismatch' })
    }
  })
  assert.equal(failing.ok, false)
  assert.equal(failing.status, 403)
  assert.equal(failing.code, 'forbidden')
  assert.equal(failing.message, 'csrf token mismatch')

  const reachedHandler = await probeWriteSession({
    post: async () => {
      throw new ApiError({ status: 400, code: 'invalid_request', message: 'field engine_token must be a string' })
    }
  })
  assert.equal(reachedHandler.ok, true)
  assert.equal(reachedHandler.code, 'invalid_request')

  const unauthorized = await probeWriteSession({
    post: async () => {
      throw new ApiError({ status: 401, code: 'not_authenticated', message: 'no session' })
    }
  })
  assert.equal(unauthorized.ok, false)

  const ok = await probeWriteSession({ post: async () => ({ ok: true }) })
  assert.equal(ok.ok, true)
})
