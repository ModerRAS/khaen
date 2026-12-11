import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { ApiError } from '../src/api/client.ts'
import { formatDaemonError } from '../src/api/daemonError.ts'
import zhBase from '../src/i18n/zh-CN.ts'
import enBase from '../src/i18n/en-US.ts'

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const EDITOR_SOURCE = readFileSync(join(ROOT, 'src', 'components', 'channelAttrs', 'ChannelAttrsEditor.vue'), 'utf8')
/** 去掉注释后再断言「旧写法已消失」：说明性注释里还会引用旧代码，不算实现。 */
const EDITOR_CODE = EDITOR_SOURCE.replace(/<!--[\s\S]*?-->/g, '').replace(/\/\/[^\n]*/g, '')

/**
 * D-10 回归：通道属性「应用」失败时 daemon 的 message 被丢。
 *
 * 现场：代码走 `error.detail ?? error.reason ?? error.code`，而 ApiError 的字段是
 * {status, code, message, details} —— detail / reason 永远是 undefined，界面上只剩裸 code
 * （例如 channel_busy），用户看不到 daemon 写的人读原因。
 */

test('D-10: the daemon message survives (the old detail/reason chain only kept the code)', () => {
  const cause = new ApiError({
    status: 409,
    code: 'channel_busy',
    message: 'channel 3 is reconfiguring',
    details: { dac: 3 }
  })
  // 旧写法取到的值：
  const oldChain = (cause as unknown as { detail?: string; reason?: string }).detail ?? 'channel_busy'
  assert.equal(oldChain, 'channel_busy', 'sanity: the old chain really lost the message')
  const text = formatDaemonError(cause)
  assert.ok(text.includes('channel_busy'), text)
  assert.ok(text.includes('channel 3 is reconfiguring'), 'the daemon message must be shown: ' + text)
  assert.ok(text.includes('"dac":3'), 'the daemon details must be shown: ' + text)
})

test('D-10: the editor reads ApiError fields (code/message/details), not detail/reason', () => {
  // 说明性注释里还会提到旧写法，所以只看真正的代码行（赋值 / 取值）。
  assert.ok(!EDITOR_CODE.includes('const rawReason ='), 'the rawReason fallback chain must be gone')
  assert.ok(!/\.detail \?\? [a-zA-Z]+\.reason/.test(EDITOR_CODE), 'no detail ?? reason chain may remain')
  assert.ok(!EDITOR_SOURCE.includes('rollbackError.detail'), 'the rollback path must not read .detail either')
  assert.ok(EDITOR_SOURCE.includes('formatDaemonError(cause)'), 'apply failures must use the shared formatter')
  assert.ok(
    EDITOR_SOURCE.includes('formatDaemonError(rollbackCause)'),
    'rollback failures must use the shared formatter too'
  )
  assert.ok(
    EDITOR_SOURCE.includes('cause instanceof ApiError ? cause.status : 0'),
    'the 409 branch must read the real status off ApiError'
  )
})

test('D-10: the 409 text keeps its hint and appends the daemon original', () => {
  const zh = zhBase.attrsPanel
  const en = enBase.attrsPanel
  assert.ok(zh.applyBusyCode.includes('{reason}'), 'zh-CN applyBusyCode must interpolate the daemon text')
  assert.equal(typeof en.applyBusyCode, 'string')
  assert.ok(en.applyBusyCode.includes('{reason}'), 'en-US applyBusyCode must interpolate the daemon text')
  assert.ok(zh.applyBusyCode.includes('{busy}'), 'zh-CN must keep the existing busy hint')
  assert.ok(EDITOR_SOURCE.includes("t('attrsPanel.applyBusyCode'"), 'the editor must use that key for 409')
})
