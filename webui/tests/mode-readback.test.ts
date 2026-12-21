import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const MODE = readFileSync(join(ROOT, 'src', 'views', 'ModeView.vue'), 'utf8')
const ZH = readFileSync(join(ROOT, 'src', 'i18n', 'messages', 'mode.zh-CN.ts'), 'utf8')
const EN = readFileSync(join(ROOT, 'src', 'i18n', 'messages', 'mode.en-US.ts'), 'utf8')

/**
 * T485 回归：工作模式页提交成功后必须立即回读 /api/status。
 *
 * 旧实现 onCommit 只记录 commit 回执并弹成功 toast；「当前模式」只认 status.mode，
 * 要等下一次 5s 轮询才更新 → 成功瞬间当前模式展示旧值，且回读失败没有任何提示。
 * 修复后：commit ack 后 await refreshStatus()；statusState.error 存在时在横幅显示
 * daemon 原始 code + detail，不把读取失败静默掉。
 */

test('T485: 模式提交成功后先回读 status，再报成功', () => {
  assert.match(MODE, /const \{ state: statusState, refresh: refreshStatus \} = useStatusPolling\(\)/)
  const start = MODE.indexOf('async function onCommit()')
  const end = MODE.indexOf('async function onAbort()')
  assert.ok(start >= 0 && end > start, 'onCommit/onAbort 函数存在')
  const body = MODE.slice(start, end)
  const receipt = body.indexOf('lastCommit.value = ack')
  const refresh = body.indexOf('await refreshStatus()')
  const toast = body.indexOf("ElMessage.success(t('control.toast.committed'))")
  assert.ok(receipt >= 0, '收到 ack 后记录回执')
  assert.ok(refresh > receipt, '记录回执后立即 await refreshStatus() 回读')
  assert.ok(toast > refresh, '回读发起后再弹成功 toast')
})

test('T485: status 回读失败在横幅显示 daemon 原始 code+detail', () => {
  assert.match(MODE, /if \(statusState\.error !== null\) \{/)
  assert.match(MODE, /code: error\.code,[\s\S]*detail: error\.detail \?\? t\(error\.i18nKey\)/)
  assert.match(MODE, /t\('mode\.notice\.statusReadbackFailed', \{\s*code: error\.code,\s*detail:/)
  for (const [name, source] of [['zh-CN', ZH], ['en-US', EN]] as const) {
    assert.match(source, /statusReadbackFailed:/, name + ' 提供 statusReadbackFailed 文案')
    assert.match(source, /\{code\}/, name + ' 文案保留 code 占位')
    assert.match(source, /\{detail\}/, name + ' 文案保留 detail 占位')
  }
})
