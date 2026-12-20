import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import zhMotu from '../src/i18n/messages/motu.zh-CN.ts'
import enMotu from '../src/i18n/messages/motu.en-US.ts'
import zhBase from '../src/i18n/zh-CN.ts'
import enBase from '../src/i18n/en-US.ts'

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')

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

function read(relativePath: string): string {
  return readFileSync(join(ROOT, relativePath), 'utf8')
}

const zhKeys = flatten(zhMotu)
const enKeys = flatten(enMotu)

test('motu i18n shards exist for both locales with identical key sets', () => {
  assert.ok(zhKeys.size > 80, 'expected a substantial MOTU key set, got ' + zhKeys.size)
  assert.deepEqual([...enKeys.keys()].sort(), [...zhKeys.keys()].sort())
  for (const [key, value] of zhKeys) {
    assert.ok(key.startsWith('motu.'), 'shard key outside the motu namespace: ' + key)
    assert.ok(value.trim().length > 0, 'empty zh-CN value for ' + key)
  }
  for (const [key, value] of enKeys) {
    assert.ok(value.trim().length > 0, 'empty en-US value for ' + key)
  }
})

test('motu shard never redefines a base i18n key', () => {
  const zhBaseKeys = flatten(zhBase)
  const enBaseKeys = flatten(enBase)
  for (const key of zhKeys.keys()) {
    assert.ok(!zhBaseKeys.has(key), 'zh-CN shard duplicates base key ' + key)
  }
  for (const key of enKeys.keys()) {
    assert.ok(!enBaseKeys.has(key), 'en-US shard duplicates base key ' + key)
  }
})

test('every motu.* key literal in the MOTU sources exists in both shards', () => {
  const sources = [
    'src/views/VolumeView.vue',
    'src/api/motu.ts',
    'src/stores/motu.ts',
    'src/components/motu/format.ts',
    'src/components/motu/useMotuPolling.ts',
    'src/components/motu/MotuDeviceCard.vue',
    'src/components/motu/MotuVolumeReadback.vue',
    'src/components/motu/MotuVolumeControl.vue',
    'src/components/motu/MotuDraftReceipt.vue',
    'src/components/motu/MotuWriteReceipt.vue',
    'src/components/motu/MotuErrorNotice.vue'
  ]
  const referenced = new Set<string>()
  for (const source of sources) {
    const text = read(source)
    for (const match of text.matchAll(/['"](motu\.[A-Za-z0-9_.]+)['"]/g)) {
      referenced.add(match[1])
    }
    for (const match of text.matchAll(/'(motu\.[A-Za-z0-9_]+)\.' \+/g)) {
      // 动态前缀（本区域不使用；显式失败以便人工处理）
      assert.fail(source + ' uses a dynamic motu key prefix: ' + match[1])
    }
  }
  assert.ok(referenced.size > 40, 'expected many MOTU key references, got ' + referenced.size)
  for (const key of referenced) {
    assert.ok(zhKeys.has(key), 'zh-CN shard misses referenced key ' + key)
    assert.ok(enKeys.has(key), 'en-US shard misses referenced key ' + key)
  }
})

test('VolumeView is the D-030 software master volume page: MOTU hardware volume is not mixed in', () => {
  const view = read('src/views/VolumeView.vue')
  // D-030：音量页只回答「软件总音量 + 是否静音」，MOTU 设备音量（硬件 CueMix）与它无关，不挂在这页。
  assert.ok(!view.includes('<MotuDeviceCard'), 'the volume page must not mount the MOTU device card')
  assert.ok(!view.includes('<MotuVolumeReadback'), 'the volume page must not mount the MOTU readback card')
  assert.ok(!view.includes('<MotuVolumeControl'), 'the volume page must not mount the MOTU volume control')
  assert.ok(!view.includes('useMotuPolling'), 'the volume page must not poll MOTU')
  assert.ok(!view.includes('motu.gainsSeparation'), 'the old explanatory note must be gone')
  // 旧的逐 lane 两阶段草稿也不再属于这页。
  assert.ok(!view.includes('<DraftReview'), 'the per-lane draft review must be gone')
  assert.ok(!view.includes('prepareVolume'), 'the per-lane two-phase volume must be gone')
  assert.ok(!view.includes('surface'), 'the page must not talk about the surface protocol')
  // 软件总音量 + 静音开关走新的 /api/volume。
  assert.ok(view.includes('fetchVolume'), 'the page must read GET /api/volume')
  assert.ok(view.includes('putVolumeDb'), 'the page must write the master volume')
  assert.ok(view.includes('putVolumeMuted'), 'the mute switch must reuse the existing mute op')
  // 读回后刷新（不是只弹提示条）：成功路径调用 applySnapshot(回执)。
  assert.ok(/applySnapshot\(result\)/.test(view), 'a successful write must refresh from the readback')
})

test('MOTU device volume stays implemented in components/api (kept for a future page, D-029 no deletion)', () => {
  // 组件与 API 保留（D-029：不预判删码）；本测试只锁它们仍然存在且没被改坏。
  for (const file of [
    'src/components/motu/MotuDeviceCard.vue',
    'src/components/motu/MotuVolumeReadback.vue',
    'src/components/motu/MotuVolumeControl.vue'
  ]) {
    assert.ok(read(file).includes('motu.'), 'MOTU component must keep its i18n usage: ' + file)
  }
  assert.ok(read('src/api/motu.ts').includes('MOTU_VOLUME_PATH'), 'the MOTU API must stay in the tree')
})
test('MOTU volume control only exposes 1/2/both (no >2 channel batch) and uses local cancel + TTL copy', () => {
  const control = read('src/components/motu/MotuVolumeControl.vue')
  assert.ok(control.includes(':value="1"'))
  assert.ok(control.includes(':value="2"'))
  assert.ok(control.includes('value="both"'))
  // 没有“取消/abort 请求”：取消是本地动作，文案明确服务端草稿按 TTL 过期。
  assert.ok(control.includes('cancelMotuVolumeDraft'))
  assert.ok(control.includes('motu.draft.cancelNote'), 'cancel note explains the server-side TTL')
  assert.ok(control.includes('localCancelText'), 'the local cancel notice must be rendered')
  const draft = read('src/components/motu/MotuDraftReceipt.vue')
  assert.ok(draft.includes('motu.draft.cancelNote'))
  assert.ok(draft.includes('motu.draft.noAbortNote'))
  assert.ok(draft.includes('writes_device'), 'draft must show writes_device honestly')
})

test('MOTU API module is PUT-only for the two stages and has no abort endpoint', () => {
  const api = read('src/api/motu.ts')
  assert.ok(api.includes("client.put<unknown>(MOTU_VOLUME_PATH, buildMotuVolumePrepareBody(selection, db))"))
  assert.ok(api.includes("client.put<unknown>(MOTU_VOLUME_PATH, buildMotuVolumeCommitBody(engineToken))"))
  assert.ok(!api.includes('/api/motu/abort'), 'the MOTU endpoint has no abort')
  assert.ok(!/abort\s*\(/.test(api), 'the MOTU API must not expose abort()')
  const store = read('src/stores/motu.ts')
  assert.ok(!store.includes('/api/motu/abort'), 'the MOTU store must not call an abort endpoint')
  // 轮询间隔 5s + visibilitychange 由 composable 接线。
  assert.ok(store.includes('MOTU_POLL_INTERVAL_MS = 5000'))
  const polling = read('src/components/motu/useMotuPolling.ts')
  assert.ok(polling.includes('visibilitychange'))
  assert.ok(polling.includes('onBeforeUnmount'))
  assert.ok(polling.includes('stopMotuPolling'))
})

test('MOTU error handling shows the stable codes / details / completed channels and never success on failure', () => {
  const notice = read('src/components/motu/MotuErrorNotice.vue')
  assert.ok(notice.includes('motu.error.completed'))
  assert.ok(notice.includes('motu.error.deviceCode'))
  assert.ok(notice.includes('motu.error.details'))
  assert.ok(notice.includes('motu.error.partial'))
  const api = read('src/api/motu.ts')
  assert.ok(api.includes('motu_not_detected'))
  assert.ok(api.includes('motu_control_unreachable'))
  assert.ok(api.includes('motu_control_disabled'))
  assert.ok(api.includes('motu_batch_rejected'))
  assert.ok(api.includes('engine_token_invalid'))
  const store = read('src/stores/motu.ts')
  assert.ok(store.includes("info.category === 'token_invalid' || info.draftConsumed === true"))
  assert.ok(store.includes('state.lastCommit = ack'), 'lastCommit only set on success')
})
// T483：MOTU 音量 prepare/commit 失败 toast 不能只显示固定本地文案；必须附 daemon 原始 code + detail。
// MotuErrorNotice 仍保留完整 details/设备码，本契约只防“toast 吞掉错误详情”回退。
test('T483: MOTU volume prepare/commit failure toasts keep daemon code and detail', () => {
  const control = read('src/components/motu/MotuVolumeControl.vue')
  assert.match(control, /function failureToast\(error: MotuErrorInfo \| null, fallbackKey: string\): string/)
  assert.ok(control.includes('return `\${t(fallbackKey)} [\${error.code}\${detail}]`'), 'toast must append [code: detail] to the localized action message')
  assert.ok(control.includes(': `: \${error.detail.trim()}`'))
  assert.equal(
    (control.match(/ElMessage\.error\(failureToast\(motuVolumeState\.error, 'motu\.control\.prepareFailed'\)\)/g) ?? []).length,
    2,
    'both one-step apply and explicit prepare must keep the daemon failure in the toast'
  )
  assert.equal(
    (control.match(/ElMessage\.error\(failureToast\(motuVolumeState\.error, 'motu\.control\.commitFailed'\)\)/g) ?? []).length,
    1,
    'commit failure toast must keep the daemon failure'
  )
  assert.doesNotMatch(control, /ElMessage\.error\(t\('motu\.control\.(prepareFailed|commitFailed)'\)\)/)
})
