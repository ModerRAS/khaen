import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { ApiClient, type ApiError } from '../src/api/client.ts'
import {
  AUDIO_PROFILE_PATHS,
  classifyAudioProfileError,
  createAudioProfileApi,
  createDefaultProfile
} from '../src/api/audioProfile.ts'
import { createRecordingFetch, jsonResponse } from '../scripts/mock-test-support.mjs'

/**
 * Speaker Layout 契约补充测试（task-73 / docs/API.md §12）：
 * - 文档确实声明了本页使用的所有端点（防止单边漂移）；
 * - 401 走会话统一处理（onUnauthorized），不静默吞掉；
 * - 503 not_wired / 403 sound_window_closed / 409 busy 归类为 UI 稳定类别；
 * - 写请求都带 CSRF（与 client 统一策略一致）。
 */

const HERE = dirname(fileURLToPath(import.meta.url))
const DOC = readFileSync(resolve(HERE, '..', '..', 'docs', 'API.md'), 'utf8')

async function captureError(run: () => Promise<unknown>): Promise<ApiError> {
  try {
    await run()
  } catch (error) {
    assert.ok(error instanceof Error)
    return error as ApiError
  }
  return assert.fail('expected the call to reject') as never
}

test('docs/API.md §12 declares every speaker-layout endpoint', () => {
  for (const path of [
    '/api/audio-profile',
    '/api/audio-profile/plan',
    '/api/device/inputs',
    '/api/speaker-test',
    '/api/speaker-test/stop'
  ]) {
    assert.match(DOC, new RegExp(path.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')), path + ' must be documented')
  }
  assert.match(DOC, /kHAEN_SPEAKER_TEST/i)
  assert.match(DOC, /audible/)
  assert.match(DOC, /confirm/)
})

test('401 on the audio profile endpoint reaches the shared unauthorized handler', async () => {
  const seen: number[] = []
  const recording = createRecordingFetch(() =>
    jsonResponse(401, { error: { code: 'not_authenticated', message: 'session expired' } })
  )
  const client = new ApiClient({
    baseUrl: 'http://mock.local',
    fetchImpl: recording.fetch,
    onUnauthorized: (error) => seen.push(error.status)
  })
  const api = createAudioProfileApi(client)
  const error = await captureError(() => api.fetchProfile())
  assert.equal(error.status, 401)
  assert.deepEqual(seen, [401])
})

test('speaker test failures keep their stable codes (403 window / 409 busy / 503 not_wired)', async () => {
  const cases: Array<[number, Record<string, unknown>, string]> = [
    [403, { error: { code: 'sound_window_closed', message: 'outside the sound window' } }, 'sound_window_closed'],
    [409, { error: { code: 'busy', message: 'calibration is running' } }, 'busy'],
    [503, { error: { code: 'not_wired', message: 'test tone is not wired' } }, 'not_wired']
  ]
  for (const [status, body, expected] of cases) {
    const recording = createRecordingFetch(() => jsonResponse(status, body))
    const client = new ApiClient({ baseUrl: 'http://mock.local', fetchImpl: recording.fetch })
    const api = createAudioProfileApi(client)
    const error = await captureError(() =>
      api.startSpeakerTest({ dac: 0, ms: 1000, kind: 'noise', db: -30, audible: true, confirm: true })
    )
    assert.equal(error.code, expected)
    const info = classifyAudioProfileError(error)
    assert.equal(info.code, expected)
    assert.match(info.i18nKey, /^speakerLayout\.error\./)
  }
})

test('profile writes carry CSRF and the exact two-phase bodies', async () => {
  const bodies: unknown[] = []
  const calls: Array<{ method: string; path: string; csrf: string | undefined }> = []
  const recording = createRecordingFetch((call) => {
    const path = String(call.url).replace('http://mock.local', '')
    calls.push({ method: call.method, path, csrf: call.headers['X-KHAEN-CSRF'] })
    bodies.push(JSON.parse(String(call.body)))
    if (path === AUDIO_PROFILE_PATHS.profile) {
      return jsonResponse(200, {
        ok: true,
        stage: 'prepare',
        profile: createDefaultProfile(),
        validation: { ok: true, errors: [], warnings: [] },
        diff: {},
        token: 't1'
      })
    }
    return jsonResponse(200, { ok: true, aborted: true })
  })
  const client = new ApiClient({ baseUrl: 'http://mock.local', fetchImpl: recording.fetch, csrfToken: () => 'csrf-1' })
  const api = createAudioProfileApi(client)
  await api.prepareProfile(createDefaultProfile())
  await api.commitProfile('t1')
  await api.abortProfile('t1')
  assert.equal(calls.length, 3)
  assert.deepEqual(calls.map((call) => [call.method, call.path, call.csrf]), [
    ['PUT', AUDIO_PROFILE_PATHS.profile, 'csrf-1'],
    ['PUT', AUDIO_PROFILE_PATHS.profile, 'csrf-1'],
    ['PUT', AUDIO_PROFILE_PATHS.profile, 'csrf-1']
  ])
  assert.deepEqual((bodies[0] as any).stage, 'prepare')
  assert.deepEqual(bodies[1], { stage: 'commit', token: 't1' })
  assert.deepEqual(bodies[2], { stage: 'abort', token: 't1' })
})

// T479：409 可能是校准忙或流程锁等待失败；卡片的错误提示必须保留 daemon 原始 code+message，
// 不能只显示旧的本地位“正在校准”。（与 403/503 分支的 errorReasonWithCode 同口径。）
test('T479: speaker-test 409 busy feedback keeps the daemon code and message in both locales', () => {
  const card = readFileSync(
    resolve(HERE, '..', 'src', 'components', 'channelAttrs', 'SpeakerTestCard.vue'),
    'utf8'
  )
  assert.match(
    card,
    /error\.status === 409\) return t\('speakerTestUi\.busy', \{ reason: errorReasonWithCode\(error\) \}\)/,
    '409 busy branch must pass the formatted daemon error as {reason}'
  )
  for (const locale of ['zh-CN', 'en-US']) {
    const source = readFileSync(resolve(HERE, '..', 'src', 'i18n', `${locale}.ts`), 'utf8')
    const block = source.match(/speakerTestUi: \{[\s\S]*?\n  \},/)?.[0] ?? ''
    assert.match(block, /busy: '[^']*\{reason\}[^']*'/, `${locale} speakerTestUi.busy must interpolate {reason}`)
  }
})

// T480：停止测试音失败（503/409/网络等）不能把本地 activeDac 清掉冒充已停；
// 必须保留停止按钮/「全部停止」可重试，并把 daemon 原文显示在卡片 inline 提示。
test('T480: speaker-test stop failure keeps the tone active until a confirmed stop and shows daemon feedback', () => {
  const card = readFileSync(
    resolve(HERE, '..', 'src', 'components', 'channelAttrs', 'SpeakerTestCard.vue'),
    'utf8'
  )
  assert.match(card, /const stopped = await stopSpeakerTest\(\)/)
  assert.match(
    card,
    /if \(stopped === null\) \{\s*inline\.value = errorText\(\)\s*return false\s*\}/,
    'a failed/idle stop must show the daemon error and return false without clearing activeDac'
  )
  assert.match(
    card,
    /if \(activeDac\.value !== null\) \{\s*const stopped = await stop\(\)\s*if \(!stopped\) return false\s*\}/,
    'starting another tone must abort if stopping the previous one failed'
  )
  assert.match(card, /if \(stopped\) runningAll\.value = false/, 'failed stopAll must keep the retryable stop state')
  const store = readFileSync(resolve(HERE, '..', 'src', 'stores', 'audioProfile.ts'), 'utf8')
  assert.match(store, /stopTest\(\): Promise<boolean \| null>/, 'stopTest must distinguish failure (null) from idempotent stopped=false')
  assert.match(
    store,
    /catch \(error\) \{\s*fail\(error\)\s*return null\s*\}/,
    'stopTest failures must return null and keep the classified daemon error'
  )
})


// T481：依次测在间隔等待时被停止；停止成功必须唤醒 sweepWaitResolve，失败则保留等待与停止态由重试成功继续唤醒。
// 否则 startAll 的 Promise 永久悬挂（卸载/成功停止后循环仍挂起）。
test('T481: aborted sweep wait is resumed only by confirmed stop or unmount', () => {
  const card = readFileSync(
    resolve(HERE, '..', 'src', 'components', 'channelAttrs', 'SpeakerTestCard.vue'),
    'utf8'
  )
  assert.match(card, /let sweepWaitResolve: \(\(\) => void\) \| null = null/)
  assert.match(
    card,
    /if \(stopped === null\) \{\s*inline\.value = errorText\(\)\s*return false\s*\}\s*activeDac\.value = null\s*inline\.value = null\s*\/\/[^\n]*\n\s*if \(cancelled\) \{\s*const resumeSweep = sweepWaitResolve\s*sweepWaitResolve = null\s*resumeSweep\?\.\(\)\s*\}/,
    'stop() must resume an aborted sweep only after stop was confirmed and only when cancelled'
  )
  assert.match(
    card,
    /sweepWaitResolve = resolve\s*timer = window\.setTimeout\(\(\) => \{\s*timer = null\s*sweepWaitResolve = null\s*resolve\(\)/,
    'natural sweep timeout must clear its resolver'
  )
  assert.match(
    card,
    /onBeforeUnmount\(\(\) => \{\s*cancelled = true\s*clearTimer\(\)\s*const resumeSweep = sweepWaitResolve\s*sweepWaitResolve = null\s*resumeSweep\?\.\(\)/,
    'unmount must resume the pending sweep wait'
  )
  assert.match(
    card,
    /if \(activeDac\.value === dac\) \{\s*\/\/ T484[^]*?if \(runningAll\.value\) void stopAll\(\)\s*else void stopRow\(\)\s*return\s*\}/,
    'stopping the active lane during a sweep must cancel the whole sweep (not just clear its timer)'
  )
  assert.match(
    card,
    /if \(runningAll\.value\) return\s*const role =/,
    'starting another single lane while a sweep runs must wait until the sweep is stopped'
  )
})
