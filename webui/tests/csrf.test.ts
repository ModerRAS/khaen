import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { ApiClient } from '../src/api/client.ts'

const here = dirname(fileURLToPath(import.meta.url))

/**
 * CSRF 回归（这里出了一个真事故：统一应用层用裸 ApiClient 发写请求，daemon 回 403 forbidden）。
 * - 写请求必须带 X-KHAEN-CSRF；
 * - 视图/组件禁止自己 new ApiClient()（那样拿不到 csrfToken）。
 */
test('write request sends X-KHAEN-CSRF when the client is wired to the session token', async () => {
  const seen: Array<Record<string, string>> = []
  const fetchImpl = async (_input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
    seen.push((init?.headers ?? {}) as Record<string, string>)
    return new Response(JSON.stringify({ ok: true }), { status: 200, headers: { 'content-type': 'application/json' } })
  }
  const wired = new ApiClient({ fetchImpl, csrfToken: () => 'tok-123' })
  await wired.put('/api/routing', { expected_version: 7, cells: [] })
  const headers = seen[0] ?? {}
  assert.equal(headers['X-KHAEN-CSRF'], 'tok-123', 'PUT must carry the session CSRF token')

  const bare = new ApiClient({ fetchImpl })
  await bare.put('/api/routing', { expected_version: 7, cells: [] })
  assert.equal(seen[1]?.['X-KHAEN-CSRF'], undefined, 'a bare client has no token: this is exactly the 403 forbiddden path')
})

test('views and components never construct their own ApiClient', () => {
  const files = [
    'src/views/RoutingView.vue',
    'src/views/ChannelAttrsView.vue',
    'src/views/DevicesView.vue',
    'src/views/PlanView.vue',
    'src/views/SystemView.vue',
    'src/views/BassView.vue',
    'src/components/channelAttrs/ChannelAttrsEditor.vue',
    'src/components/channelAttrs/SpeakerTestCard.vue'
  ]
  for (const file of files) {
    const text = readFileSync(resolve(here, '..', file), 'utf8')
    assert.equal(text.includes('new ApiClient('), false, file + ' must use the shared apiClient (CSRF + 401 handling)')
  }
})
