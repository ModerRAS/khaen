import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import {
  MIC_PROFILE_SCHEMA,
  createMicApi,
  parseMicStatusResponse
} from '../src/api/mic.ts'
import { buildMicProfileUpdate, micProfileReady } from '../src/components/calibration/micProfileForm.ts'
import zhCN from '../src/i18n/messages/calibV2.zh-CN.ts'
import enUS from '../src/i18n/messages/calibV2.en-US.ts'

const HERE = dirname(fileURLToPath(import.meta.url))
const VIEW_SOURCE = readFileSync(resolve(HERE, '..', 'src', 'views', 'CalibrationView.vue'), 'utf8')

/**
 * D-05 回归：校准「真实测量」永远起不来（409 mic_profile_missing）。
 *
 * 现场：daemon 建 rt-host 测量 job 前要求已保存的 MicProfile（backend.rs::start_rt_host_job），
 * 而 webui 只把校准文件 sha 写进 wizard config，从不调 PUT /api/calibration/mic
 * （api/mic.ts + stores/mic.ts 是死代码）→ 第 4 步「开始」永远 409。
 * 这组测试锁：表单 → PUT 载荷的校验、rt-host 上报设备的解析、页面确实接上了
 * PUT + 前置门禁（保存成功才放行）。
 */

const SHA = 'a'.repeat(64)

function micStatusBody(rtHost: Record<string, unknown>): Record<string, unknown> {
  return {
    ok: true,
    schema: MIC_PROFILE_SCHEMA,
    profile: null,
    reasons: ['no microphone profile saved yet: PUT /api/calibration/mic'],
    rt_host: rtHost
  }
}

test('rt-host cal_status device is exposed so the form can prefill the ALSA device', () => {
  const available = parseMicStatusResponse(micStatusBody({
    available: true,
    reason: null,
    mode: 'real_audio',
    declared: true,
    open: true,
    device: 'hw:CARD=U18dB,DEV=0',
    declaration_source: 'env',
    reasons: null,
    calibration: { simulated: false, engine: 'alsa-real' }
  }))
  assert.equal(available.rt_host.device, 'hw:CARD=U18dB,DEV=0')

  // 不可用分支没有 device 字段：如实 null（不补默认值、不猜设备名）。
  const unavailable = parseMicStatusResponse(micStatusBody({ available: false, reason: 'link down' }))
  assert.equal(unavailable.rt_host.device, null)
})

test('buildMicProfileUpdate sends exactly device/orientation/cal_sha256', () => {
  const plan = buildMicProfileUpdate({
    device: '  hw:CARD=U18dB,DEV=0  ',
    orientation: '90deg',
    calSha256: SHA.toUpperCase()
  })
  assert.equal(plan.ok, true)
  assert.deepEqual(plan.ok === true ? plan.update : null, {
    device: 'hw:CARD=U18dB,DEV=0',
    orientation: '90deg',
    cal_sha256: SHA
  })
  // 序列号有意不发：daemon 用校准文件里的 SERNO，手填不一致会被 400。
  assert.equal(Object.hasOwn(plan.ok === true ? plan.update : {}, 'serial'), false)
})

test('buildMicProfileUpdate refuses incomplete forms with a concrete reason', () => {
  assert.deepEqual(buildMicProfileUpdate({ device: '   ', orientation: '0deg', calSha256: SHA }), {
    ok: false,
    reasonKey: 'calibV2.micProfileNeedsDevice'
  })
  assert.deepEqual(buildMicProfileUpdate({ device: 'hw/x', orientation: '0deg', calSha256: SHA }), {
    ok: false,
    reasonKey: 'calibV2.micProfileNeedsDevice'
  })
  assert.deepEqual(buildMicProfileUpdate({ device: 'hw:0,0', orientation: '0deg', calSha256: null }), {
    ok: false,
    reasonKey: 'calibV2.micProfileNeedsCal'
  })
  assert.deepEqual(buildMicProfileUpdate({ device: 'hw:0,0', orientation: '0deg', calSha256: 'not-a-sha' }), {
    ok: false,
    reasonKey: 'calibV2.micProfileNeedsCal'
  })
})

test('micProfileReady only accepts a complete saved profile', () => {
  assert.equal(micProfileReady(null), false)
  assert.equal(micProfileReady({ device: 'hw:0,0', orientation: '0deg', cal_sha256: SHA }), true)
  assert.equal(micProfileReady({ device: '  ', orientation: '0deg', cal_sha256: SHA }), false)
  assert.equal(micProfileReady({ device: 'hw:0,0', orientation: 'sideways', cal_sha256: SHA }), false)
  assert.equal(micProfileReady({ device: 'hw:0,0', orientation: '0deg', cal_sha256: 'nope' }), false)
})

test('the mic API PUTs /api/calibration/mic with the form payload', async () => {
  const calls: Array<{ path: string; body: unknown }> = []
  const api = createMicApi({
    get: async () => micStatusBody({ available: false, reason: 'link down' }),
    put: async (path: string, body: unknown) => {
      calls.push({ path, body })
      return {
        ok: true,
        schema: MIC_PROFILE_SCHEMA,
        profile: {
          schema: MIC_PROFILE_SCHEMA,
          device: 'hw:CARD=U18dB,DEV=0',
          serial: '718-7696',
          orientation: '0deg',
          cal_sha256: SHA,
          cal_filename: 'umik.txt',
          cal_path: '/var/lib/khaen/calibration/mics/' + SHA + '.txt',
          parsed: { serno: '718-7696', sens_factor_db: null, points: 512 },
          updated_at: '2026-12-12T00:00:00Z'
        },
        reasons: []
      }
    },
    postRaw: async () => assert.fail('no upload expected')
  })
  const plan = buildMicProfileUpdate({ device: 'hw:CARD=U18dB,DEV=0', orientation: '0deg', calSha256: SHA })
  assert.equal(plan.ok, true)
  const response = await api.putProfile(plan.ok === true ? plan.update : {})
  assert.equal(calls.length, 1)
  assert.equal(calls[0].path, '/api/calibration/mic')
  assert.deepEqual(calls[0].body, { device: 'hw:CARD=U18dB,DEV=0', orientation: '0deg', cal_sha256: SHA })
  assert.equal(response.profile?.device, 'hw:CARD=U18dB,DEV=0')
})

function message(messages: unknown, key: string): string | null {
  let node: unknown = messages
  for (const segment of key.split('.')) {
    if (typeof node !== 'object' || node === null) {
      return null
    }
    node = (node as Record<string, unknown>)[segment]
  }
  return typeof node === 'string' ? node : null
}

test('every mic-profile message exists in zh-CN and en-US', () => {
  for (const key of [
    'calibV2.micProfileTitle',
    'calibV2.micProfileHint',
    'calibV2.micProfileStateSaved',
    'calibV2.micProfileStateMissing',
    'calibV2.micProfileSavedLine',
    'calibV2.micProfileReasons',
    'calibV2.micProfileLoadFailed',
    'calibV2.micDevice',
    'calibV2.micDeviceDeclared',
    'calibV2.micDeviceUndeclared',
    'calibV2.micSave',
    'calibV2.micSaving',
    'calibV2.micProfileSavedToast',
    'calibV2.micProfileFailed',
    'calibV2.micProfileNeedsDevice',
    'calibV2.micProfileNeedsCal',
    'calibV2.micProfileUploadedNoSave',
    'calibV2.micProfileRequired'
  ]) {
    for (const [locale, messages] of [
      ['zh-CN', zhCN],
      ['en-US', enUS]
    ] as const) {
      assert.equal(typeof message(messages, key), 'string', locale + ' is missing ' + key)
    }
  }
})

test('the wizard step 3 actually saves the MicProfile and gates the real measurement on it', () => {
  assert.ok(VIEW_SOURCE.includes("from '@/stores/mic'"), 'the view must use the mic store (previously dead code)')
  assert.ok(VIEW_SOURCE.includes('saveMicProfile('), 'step 3 must PUT /api/calibration/mic via the store')
  assert.ok(VIEW_SOURCE.includes('loadMicProfile()'), 'the view must read back the saved profile on mount')
  assert.ok(
    /micState\.phase === 'ready' && !micProfileSaved/.test(VIEW_SOURCE),
    'the real-measurement start must be blocked until the profile is saved'
  )
  assert.ok(
    VIEW_SOURCE.includes('calibV2.micProfileRequired'),
    'the blocked start must show why (not a silently disabled button)'
  )
  assert.ok(
    VIEW_SOURCE.includes('micProfileSavedToast'),
    'a successful save must be reported to the user'
  )
  // 失败必须显示 daemon 原始 code+message（errorReason 拼接 code · detail）。
  assert.ok(
    /function errorReason\(/.test(VIEW_SOURCE) && VIEW_SOURCE.includes('.code'),
    'mic profile failures must surface the daemon code/message'
  )
})
