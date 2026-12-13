import { test } from 'node:test'
import assert from 'node:assert/strict'
import { ApiClient, setDefaultOnUnauthorized, type ApiError } from '../src/api/client.ts'

/** 401 响应体（daemon 的统一错误形状）。 */
function unauthorizedResponse(): Response {
  return new Response(JSON.stringify({ error: { code: 'unauthorized', message: 'auth required', details: {} } }), {
    status: 401,
    headers: { 'content-type': 'application/json' }
  })
}

test('默认 401 处理器：new ApiClient() 不带 onUnauthorized 时也会被调用', async () => {
  const seen: ApiError[] = []
  setDefaultOnUnauthorized((error) => seen.push(error))
  try {
    const client = new ApiClient({
      fetchImpl: async () => unauthorizedResponse(),
      expectedApiVersion: '1'
    })
    await assert.rejects(() => client.get('/api/status'))
    assert.equal(seen.length, 1, '默认处理器必须收到一次 401')
    assert.equal(seen[0].status, 401)
  } finally {
    setDefaultOnUnauthorized(null)
  }
})

test('显式 onUnauthorized 优先于默认处理器（不重复调用）', async () => {
  const defaults: ApiError[] = []
  const explicit: ApiError[] = []
  setDefaultOnUnauthorized((error) => defaults.push(error))
  try {
    const client = new ApiClient({
      fetchImpl: async () => unauthorizedResponse(),
      expectedApiVersion: '1',
      onUnauthorized: (error) => explicit.push(error)
    })
    await assert.rejects(() => client.get('/api/status'))
    assert.equal(explicit.length, 1)
    assert.equal(defaults.length, 0, '显式处理器给了就不该再走默认')
  } finally {
    setDefaultOnUnauthorized(null)
  }
})

test("探测请求（auth:'probe'）的 401 不触发任何处理器", async () => {
  const defaults: ApiError[] = []
  setDefaultOnUnauthorized((error) => defaults.push(error))
  try {
    const client = new ApiClient({
      fetchImpl: async () => unauthorizedResponse(),
      expectedApiVersion: '1'
    })
    await assert.rejects(() => client.get('/api/auth/session', { auth: 'probe' }))
    assert.equal(defaults.length, 0, '登录/探测类 401 不该把人踢去登录页')
  } finally {
    setDefaultOnUnauthorized(null)
  }
})
