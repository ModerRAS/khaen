import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import {
  daemonReason,
  engineControlCapability,
  isEnginePolicyDenial
} from '../src/components/system/engineGate.ts'

const HERE = dirname(fileURLToPath(import.meta.url))
const SYSTEM_SOURCE = readFileSync(resolve(HERE, '..', 'src', 'views', 'SystemView.vue'), 'utf8')

/**
 * /system 引擎启停的能力门禁（B2，2026-12-13）。
 *
 * 老页面两个 chip 只有 `disabled=switching`：默认部署（没有 KHAEN_ALLOW_ENGINE_CONTROL=1）点一下
 * 会先把模式配置 commit 掉，再在 POST /api/system/engine 上拿到 403 —— 半成功且不可预知。
 * 这些用例钉住门禁的判定组合与「原因必须能显示出来」。
 */

test('info 明确 allowed=false 时禁用并带 daemon 原因', () => {
  const cap = engineControlCapability({
    info: { allowed: false, reason: 'KHAEN_ALLOW_ENGINE_CONTROL is not set' },
    meta: 'unknown',
    metaReason: null,
    learnedDenialReason: null
  })
  assert.equal(cap.state, 'not_wired')
  assert.equal(cap.source, 'info')
  assert.equal(cap.reason, 'KHAEN_ALLOW_ENGINE_CONTROL is not set')
})

test('info 明确 allowed=true 时放行（wired）', () => {
  const cap = engineControlCapability({
    info: { allowed: true, reason: null },
    meta: 'unknown',
    metaReason: null,
    learnedDenialReason: null
  })
  assert.equal(cap.state, 'wired')
  assert.equal(cap.source, 'info')
  assert.equal(cap.reason, null)
})

test('daemon 没上报能力时是 unknown：不禁用也不冒充可用', () => {
  const cap = engineControlCapability({ info: null, meta: 'unknown', metaReason: null, learnedDenialReason: null })
  assert.equal(cap.state, 'unknown')
  assert.equal(cap.source, 'none')
  assert.equal(cap.reason, null)
})

test('本会话学到的 403 拒绝优先于「未上报」，并保留 daemon 原文', () => {
  const cap = engineControlCapability({
    info: null,
    meta: 'unknown',
    metaReason: null,
    learnedDenialReason: 'KHAEN_ALLOW_ENGINE_CONTROL is not set: starting/stopping the engine is disabled'
  })
  assert.equal(cap.state, 'not_wired')
  assert.equal(cap.source, 'learned')
  assert.match(cap.reason ?? '', /KHAEN_ALLOW_ENGINE_CONTROL/)
})

test('实测拒绝比乐观的 info.allowed=true 更可信（先禁用，等部署改好再刷新）', () => {
  const cap = engineControlCapability({
    info: { allowed: true, reason: null },
    meta: 'unknown',
    metaReason: null,
    learnedDenialReason: 'denied by policy'
  })
  assert.equal(cap.state, 'not_wired')
  assert.equal(cap.source, 'learned')
})

test('meta not_wired 条目作为过渡来源生效，并带原因', () => {
  const cap = engineControlCapability({
    info: null,
    meta: 'not_wired',
    metaReason: 'engine control is disabled by KHAEN_ALLOW_ENGINE_CONTROL',
    learnedDenialReason: null
  })
  assert.equal(cap.state, 'not_wired')
  assert.equal(cap.source, 'meta')
  assert.equal(cap.reason, 'engine control is disabled by KHAEN_ALLOW_ENGINE_CONTROL')
})

test('空白的拒绝原因不会伪造成一条原因（reason 保持 null）', () => {
  const cap = engineControlCapability({
    info: null,
    meta: 'not_wired',
    metaReason: '   ',
    learnedDenialReason: '  '
  })
  assert.equal(cap.state, 'not_wired')
  assert.equal(cap.source, 'meta')
  assert.equal(cap.reason, null)
})

test('isEnginePolicyDenial 只认 403 + unsupported（CSRF 403 不算）', () => {
  assert.equal(isEnginePolicyDenial({ status: 403, code: 'unsupported' }), true)
  assert.equal(isEnginePolicyDenial({ status: 403, code: 'forbidden' }), false)
  assert.equal(isEnginePolicyDenial({ status: 403, code: 'csrf_invalid' }), false)
  assert.equal(isEnginePolicyDenial({ status: 503, code: 'unsupported' }), false)
})

test('B2: /system 的两个引擎 chip 由能力门禁禁用，并在旁边显示 daemon 原因', () => {
  assert.ok(SYSTEM_SOURCE.includes('engineControlCapability('), 'SystemView must gate on the capability, not only on busy')
  const gated = SYSTEM_SOURCE.match(/:disabled="switching \|\| engineBlocked"/g) ?? []
  assert.equal(gated.length, 2, 'both engine chips (aes67 / off) must be disabled when the capability forbids it')
  assert.ok(SYSTEM_SOURCE.includes('engineBlockedReason'), 'a disabled chip must show the daemon reason next to it')
})

test('B2: switchMode 先启停引擎、后改模式配置（被拒时配置一步都没动）', () => {
  const engineAt = SYSTEM_SOURCE.indexOf('controlEngine(client, action)')
  const configAt = SYSTEM_SOURCE.indexOf('prepareMode(target)')
  assert.ok(engineAt > 0, 'SystemView must call the engine endpoint')
  assert.ok(configAt > 0, 'SystemView must prepare the mode draft')
  assert.ok(
    engineAt < configAt,
    'the engine call must happen before prepareMode: otherwise a policy-refused engine call leaves a committed mode config behind (the B2 half-success)'
  )
})

test('daemonReason 取 details.reason 优先，其次 message，都没有给 null', () => {
  assert.equal(
    daemonReason({ message: 'starting/stopping the engine is disabled', details: { reason: 'policy reason' } }),
    'policy reason'
  )
  assert.equal(daemonReason({ message: 'plain message', details: null }), 'plain message')
  assert.equal(daemonReason({ message: '   ', details: null }), null)
  assert.equal(daemonReason({ message: '', details: { reason: 42 } }), null)
})
