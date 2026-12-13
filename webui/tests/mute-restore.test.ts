/**
 * T44 静音恢复状态（/api/status §14 加法字段）单测。
 *
 * 覆盖：
 * - 解析：字段齐 -> 全读出；旧 daemon 缺字段 -> 全 null（未上报，不编值）；类型漂移 -> 该字段 null 不抛；
 *   desired_mute 与 actual_mute 不一致 -> mismatch=true；非对象响应 -> ApiError(invalid_response)；
 * - 读取：GET /api/status（只读，不带 body），超时/错误码原样抛给页面；
 * - i18n：volumeV2 分片中英键集对等、restore 键齐全、没有裸 @ 或未转义 |；
 * - 页面守护：VolumeView 真的显示五种状态 / 原因 / 期望≠实测 / restored_at / 重试信息，
 *   且不加警告样式（D-026：显示状态而不是警告）。
 */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { ApiClient, ApiError } from '../src/api/client.ts'
import {
  MUTE_RESTORE_STATUS_PATH,
  RESTORE_STATES,
  fetchMuteRestoreStatus,
  parseMuteRestoreStatus
} from '../src/api/muteRestore.ts'
import { createRecordingFetch, jsonResponse } from '../scripts/mock-test-support.mjs'
import zhVolume from '../src/i18n/messages/volumeV2.zh-CN.ts'
import enVolume from '../src/i18n/messages/volumeV2.en-US.ts'
import zhBase from '../src/i18n/zh-CN.ts'
import enBase from '../src/i18n/en-US.ts'

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')

function read(relativePath: string): string {
  return readFileSync(join(ROOT, relativePath), 'utf8')
}

/** daemon 真实的 §14 形态（crates/daemon/src/mute_restore.rs 的 to_json + status.rs 顶层四字段）。 */
function restoreBody(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    ok: true,
    schema: 'khaen-status/v1',
    desired_mute: false,
    actual_mute: true,
    restore_state: 'pending',
    blocked_reason: null,
    mute_restore: {
      desired_mute: false,
      actual_mute: true,
      restore_state: 'pending',
      blocked_reason: null,
      attempts: 0,
      last_attempt_at: null,
      restored_at: null,
      enabled: true,
      interval_ms: 1000,
      detail: 'waiting for the daemon plan to land on the engine before unmuting'
    },
    ...overrides
  }
}

function flatten(value: unknown, prefix = ''): Map<string, string> {
  const entries = new Map<string, string>()
  if (typeof value !== 'object' || value === null) {
    return entries
  }
  for (const [key, entry] of Object.entries(value as Record<string, unknown>)) {
    const full = prefix === '' ? key : prefix + '.' + key
    if (typeof entry === 'string') {
      entries.set(full, entry)
    } else if (typeof entry === 'object' && entry !== null) {
      for (const [childKey, childValue] of flatten(entry, full)) {
        entries.set(childKey, childValue)
      }
    }
  }
  return entries
}

/* ---------------------------------------------------------------- 解析 */

test('parseMuteRestoreStatus reads every §14 field and never invents values', () => {
  const view = parseMuteRestoreStatus(restoreBody())
  assert.equal(view.desiredMute, false)
  assert.equal(view.actualMute, true)
  assert.equal(view.restoreState, 'pending')
  assert.equal(view.blockedReason, null)
  assert.equal(view.attempts, 0)
  assert.equal(view.lastAttemptAt, null)
  assert.equal(view.restoredAt, null)
  assert.equal(view.detail, 'waiting for the daemon plan to land on the engine before unmuting')
  // 期望未静音、实测已静音：页面要说明「期望静音≠当前状态」。
  assert.equal(view.mismatch, true)
})

test('parseMuteRestoreStatus reads the failed/blocked shape with attempts and timestamps', () => {
  const view = parseMuteRestoreStatus(
    restoreBody({
      desired_mute: false,
      actual_mute: true,
      restore_state: 'failed',
      blocked_reason: 'the mute receipt does not confirm mute=false (receipt.mute=missing)',
      mute_restore: {
        desired_mute: false,
        actual_mute: true,
        restore_state: 'failed',
        blocked_reason: 'the mute receipt does not confirm mute=false (receipt.mute=missing)',
        attempts: 3,
        last_attempt_at: '2026-12-13T04:00:00Z',
        restored_at: null,
        enabled: true,
        interval_ms: 1000,
        detail: 'could not restore the user mute intent (mute=false) after 3 attempts: receipt did not confirm (retrying in 2000 ms)'
      }
    })
  )
  assert.equal(view.restoreState, 'failed')
  assert.equal(view.attempts, 3)
  assert.equal(view.lastAttemptAt, '2026-12-13T04:00:00Z')
  assert.equal(view.restoredAt, null)
  assert.match(view.blockedReason ?? '', /receipt does not confirm/)
  assert.match(view.detail ?? '', /retrying in 2000 ms/)
})

test('parseMuteRestoreStatus treats an old daemon without §14 fields as unreported (all null)', () => {
  const view = parseMuteRestoreStatus({ ok: true, schema: 'khaen-status/v1' })
  assert.deepEqual(
    {
      desiredMute: view.desiredMute,
      actualMute: view.actualMute,
      restoreState: view.restoreState,
      blockedReason: view.blockedReason,
      attempts: view.attempts,
      lastAttemptAt: view.lastAttemptAt,
      restoredAt: view.restoredAt,
      detail: view.detail,
      mismatch: view.mismatch
    },
    {
      desiredMute: null,
      actualMute: null,
      restoreState: null,
      blockedReason: null,
      attempts: null,
      lastAttemptAt: null,
      restoredAt: null,
      detail: null,
      mismatch: false
    }
  )
})

test('parseMuteRestoreStatus tolerates type drift per field instead of failing the volume page', () => {
  const view = parseMuteRestoreStatus({
    desired_mute: 'false',
    actual_mute: 1,
    restore_state: 42,
    blocked_reason: '',
    mute_restore: {
      attempts: '3',
      last_attempt_at: 0,
      restored_at: {},
      detail: '   '
    }
  })
  assert.equal(view.desiredMute, null)
  assert.equal(view.actualMute, null)
  assert.equal(view.restoreState, null)
  assert.equal(view.blockedReason, null)
  assert.equal(view.attempts, null)
  assert.equal(view.lastAttemptAt, null)
  assert.equal(view.restoredAt, null)
  assert.equal(view.detail, null)
  assert.equal(view.mismatch, false)
})

test('parseMuteRestoreStatus falls back to the nested mute_restore object', () => {
  const view = parseMuteRestoreStatus({
    ok: true,
    mute_restore: {
      desired_mute: true,
      actual_mute: false,
      restore_state: 'blocked',
      blocked_reason: 'the output device is absent (device_state=absent, safe_mode=true)'
    }
  })
  assert.equal(view.desiredMute, true)
  assert.equal(view.actualMute, false)
  assert.equal(view.restoreState, 'blocked')
  assert.match(view.blockedReason ?? '', /device is absent/)
  assert.equal(view.mismatch, true)
})

test('parseMuteRestoreStatus rejects a non-object body as invalid_response', () => {
  for (const body of [null, 'not json', [1, 2, 3], 42]) {
    assert.throws(
      () => parseMuteRestoreStatus(body),
      (error: unknown) =>
        error instanceof ApiError && error.code === 'invalid_response'
    )
  }
})

test('RESTORE_STATES pins the five documented restore_state values', () => {
  assert.deepEqual([...RESTORE_STATES], ['restored', 'pending', 'blocked', 'failed', 'disabled'])
})

/* ---------------------------------------------------------------- 读取 */

test('fetchMuteRestoreStatus is a read-only GET /api/status', async () => {
  const recording = createRecordingFetch(() => jsonResponse(200, restoreBody()))
  const client = new ApiClient({ fetchImpl: recording.fetch })
  const view = await fetchMuteRestoreStatus(client)
  assert.equal(view.restoreState, 'pending')
  assert.equal(recording.calls.length, 1)
  assert.equal(recording.calls[0].method, 'GET')
  assert.ok(recording.calls[0].url.includes(MUTE_RESTORE_STATUS_PATH))
  assert.equal(recording.calls[0].body, undefined)
})

test('fetchMuteRestoreStatus surfaces daemon errors verbatim', async () => {
  const recording = createRecordingFetch(() =>
    jsonResponse(503, { error: { code: 'host_link_unavailable', message: 'control socket unavailable' } })
  )
  const client = new ApiClient({ fetchImpl: recording.fetch })
  await assert.rejects(
    () => fetchMuteRestoreStatus(client),
    (error: unknown) =>
      error instanceof ApiError &&
      error.code === 'host_link_unavailable' &&
      error.message === 'control socket unavailable'
  )
})

/* ---------------------------------------------------------------- i18n */

const zhKeys = flatten(zhVolume)
const enKeys = flatten(enVolume)

test('volumeV2 i18n shards are paired and never redefine a base key', () => {
  assert.deepEqual([...enKeys.keys()].sort(), [...zhKeys.keys()].sort())
  const zhBaseKeys = flatten(zhBase)
  const enBaseKeys = flatten(enBase)
  for (const key of zhKeys.keys()) {
    assert.equal(zhBaseKeys.has(key), false, 'zh-CN shard duplicates base key ' + key)
  }
  for (const key of enKeys.keys()) {
    assert.equal(enBaseKeys.has(key), false, 'en-US shard duplicates base key ' + key)
  }
})

test('every restore key is present in both locales and none is empty', () => {
  const restoreKeys = [...zhKeys.keys()].filter((key) => key.startsWith('volumeV2.restore.'))
  assert.ok(restoreKeys.length >= 16, 'expected the restore status keys, got ' + restoreKeys.length)
  for (const key of restoreKeys) {
    assert.ok(key.startsWith('volumeV2.restore.'), 'restore shard key outside the namespace: ' + key)
    assert.ok((zhKeys.get(key) ?? '').trim().length > 0, 'empty zh-CN value for ' + key)
    assert.ok((enKeys.get(key) ?? '').trim().length > 0, 'empty en-US value for ' + key)
  }
  for (const state of RESTORE_STATES) {
    assert.ok(zhKeys.has('volumeV2.restore.state.' + state), 'zh-CN misses state ' + state)
    assert.ok(enKeys.has('volumeV2.restore.state.' + state), 'en-US misses state ' + state)
  }
})

test('restore messages contain no bare @ or unescaped | (vue-i18n would throw at runtime)', () => {
  for (const [key, value] of zhKeys) {
    const bare = value.replace(/\{'@'\}/g, '')
    assert.equal(bare.includes('@'), false, 'zh-CN ' + key + ' has a bare @: ' + value)
    assert.equal(value.includes('|'), false, 'zh-CN ' + key + ' has |: ' + value)
    assert.equal((value.match(/\{/g) ?? []).length, (value.match(/\}/g) ?? []).length, 'unbalanced braces: ' + key)
  }
  for (const [key, value] of enKeys) {
    const bare = value.replace(/\{'@'\}/g, '')
    assert.equal(bare.includes('@'), false, 'en-US ' + key + ' has a bare @: ' + value)
    assert.equal(value.includes('|'), false, 'en-US ' + key + ' has |: ' + value)
    assert.equal((value.match(/\{/g) ?? []).length, (value.match(/\}/g) ?? []).length, 'unbalanced braces: ' + key)
  }
})

/* ---------------------------------------------------------------- 页面守护 */

test('VolumeView displays the mute restore facts without warning styling', () => {
  const view = read('src/views/VolumeView.vue')
  assert.ok(view.includes('fetchMuteRestoreStatus'), 'the page must read the daemon mute restore status')
  assert.ok(view.includes('loadRestore()'), 'the page must load the restore status')
  assert.ok(view.includes('setInterval'), 'the restore status must refresh while the page is open')
  assert.ok(view.includes('visibilityState'), 'polling must pause while the tab is hidden')

  const referenced = new Set<string>()
  for (const match of view.matchAll(/['"](volumeV2\.restore\.[A-Za-z0-9_.]+)['"]/g)) {
    referenced.add(match[1])
  }
  assert.ok(referenced.size >= 14, 'expected many restore key references, got ' + referenced.size)
  for (const key of referenced) {
    assert.ok(zhKeys.has(key), 'zh-CN shard misses referenced key ' + key)
    assert.ok(enKeys.has(key), 'en-US shard misses referenced key ' + key)
  }

  // 五种状态都必须有分支；缺字段显示「未上报」。
  for (const key of [
    'volumeV2.restore.line',
    'volumeV2.restore.state.restored',
    'volumeV2.restore.state.pending',
    'volumeV2.restore.state.blocked',
    'volumeV2.restore.state.failed',
    'volumeV2.restore.state.disabled',
    'volumeV2.restore.mismatch',
    'volumeV2.restore.reason',
    'volumeV2.restore.restoredAt',
    'volumeV2.restore.lastAttemptAt',
    'volumeV2.restore.nextAttemptAt'
  ]) {
    assert.ok(view.includes(key), 'VolumeView must reference ' + key)
  }
  assert.ok(view.includes("t('truth.unreported')"), 'missing fields must be shown as not reported')

  // D-026：显示状态而不是警告——恢复块里没有红色 banner / role=alert。
  const card = view.slice(view.indexOf('volumeV2.restore.title'))
  assert.equal(card.includes('banner--danger'), false, 'the restore card must not use the danger banner')
  assert.equal(card.includes('role="alert"'), false, 'the restore card must not use role=alert')
})
