/**
 * T402 回归：「一键更新 / 回滚 / 重试回读」三个会换版本、会中断音频、会动设备的按钮
 * 统一二次确认门（沿用 T378 的 ConfirmDialog + useConfirmGate 先例）。
 *
 * 背景（HANDOFF/20261215-khaen-webui-e2e/STATIC-DIFF.md §6.2/§7 的 F4/F5/F8 遗留）：
 * 1) /system 更新卡「一键更新」（POST /api/update/apply）与「回滚」（POST /api/update/rollback）
 *    会下载校验、切换版本并重启服务，音频中断若干秒；
 * 2) /format「重试回读」（POST /api/device/retry）会让设备监督器立刻重读设备速率/状态
 *    （可能短暂中断），不改配置；
 * 3) 「检查更新」（POST /api/update/check）是只读检查：不弹确认、仍直接发请求。
 *
 * 本文件钉五件事：
 *   1) 文案：后果写清楚（下载校验/切版本/重启/音频中断；设备监督器重读/可能短暂中断/不改配置），
 *      zh/en 同键；
 *   2) 确认门语义：单击只摆确认框（0 写请求）、取消不发、确认后只发一次、busy 时不可重复触发；
 *   3) 失败不吞错：一键更新/回滚保留 daemon 的 code · message，重试回读保留 code 与 message；
 *   4) 源码守卫：两个入口单击处理函数都先 ask 再发请求，检查更新不经过确认门（防回退）；
 *   5) 复用现有 ConfirmDialog / useConfirmGate，不新造确认 UI。
 */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

import zhBase from '../src/i18n/zh-CN.ts'
import enBase from '../src/i18n/en-US.ts'
import zhConfirmGate from '../src/i18n/messages/confirmGate.zh-CN.ts'
import enConfirmGate from '../src/i18n/messages/confirmGate.en-US.ts'
import zhUpdate from '../src/i18n/messages/update.zh-CN.ts'
import enUpdate from '../src/i18n/messages/update.en-US.ts'
import {
  retryReadbackConfirm,
  updateConfirm,
  type ConfirmTranslate
} from '../src/components/common/confirmGate.ts'
import { useConfirmGate } from '../src/components/common/useConfirmGate.ts'
import { ApiError } from '../src/api/client.ts'
import type { ControlApi } from '../src/api/control.ts'
import { createControlController, createInitialControlState } from '../src/stores/control.ts'
import { formatUpdateError, toUpdateErrorInfo } from '../src/stores/update.ts'

const HERE = dirname(fileURLToPath(import.meta.url))
const WEBUI = join(HERE, '..')
const CJK = /[\u3000-\u303f\u3400-\u4dbf\u4e00-\u9fff\uff00-\uffef]/

function read(relativePath: string): string {
  return readFileSync(join(WEBUI, relativePath), 'utf8')
}

/** 取源码里的一个函数（从签名到配对的右花括号）：用于「单击处理函数里不许直接发请求」的静态守护。 */
function functionBody(source: string, signature: string): string {
  const start = source.indexOf(signature)
  assert.notEqual(start, -1, '源码里找不到 ' + signature)
  const braceStart = source.indexOf('{', start)
  assert.notEqual(braceStart, -1, signature + ' 没有函数体')
  let depth = 0
  for (let index = braceStart; index < source.length; index += 1) {
    const char = source[index]
    if (char === '{') depth += 1
    else if (char === '}') {
      depth -= 1
      if (depth === 0) return source.slice(start, index + 1)
    }
  }
  return assert.fail(signature + ' 的函数体没有闭合') as never
}

/** 与 vue-i18n 行为一致的极简 t()：按点分 key 取文案，并替换 {参数}。 */
function makeT(messages: Record<string, unknown>): ConfirmTranslate {
  return (key: string, params?: Record<string, unknown>): string => {
    let node: unknown = messages
    for (const part of key.split('.')) {
      if (node === null || typeof node !== 'object') return key
      node = (node as Record<string, unknown>)[part]
    }
    if (typeof node !== 'string') return key
    if (params === undefined) return node
    return node.replace(/\{(\w+)\}/g, (_match: string, name: string) => String(params[name] ?? ''))
  }
}

const tZh = makeT({ ...zhBase, ...zhConfirmGate, ...zhUpdate } as Record<string, unknown>)
const tEn = makeT({ ...enBase, ...enConfirmGate, ...enUpdate } as Record<string, unknown>)

/* ------------------------------------------------------------ 1) 确认文案 */

test('一键更新确认文案：写清下载校验、切换版本、重启服务与音频中断', () => {
  const apply = updateConfirm(tZh, { action: 'apply' })
  assert.match(apply.title, /更新/, '标题要说清是一键更新')
  for (const pattern of [/下载/, /校验/, /切换版本/, /重启服务/, /音频/, /中断/, /若干秒/]) {
    assert.match(apply.message, pattern, '一键更新必须写清后果（' + pattern + '）：' + apply.message)
  }
  assert.ok(apply.ok.trim().length > 0)
  assert.notEqual(apply.ok, '确定', '确认按钮要写清动作，不用笼统的「确定」')
})

test('回滚确认文案：写清切回上一版本、重启服务与音频中断', () => {
  const rollback = updateConfirm(tZh, { action: 'rollback' })
  assert.match(rollback.title, /回滚/)
  for (const pattern of [/切回/, /上一个版本/, /重启服务/, /音频/, /中断/]) {
    assert.match(rollback.message, pattern, '回滚必须写清后果（' + pattern + '）：' + rollback.message)
  }
  const apply = updateConfirm(tZh, { action: 'apply' })
  assert.notEqual(apply.title, rollback.title, '一键更新与回滚的标题必须区分（不写成同一个笼统确认）')
  assert.notEqual(apply.ok, rollback.ok, '两个动作的确认按钮文案必须区分')
})

test('重试回读确认文案：写清设备监督器重读设备速率/状态、可能短暂中断且不改配置', () => {
  const retry = retryReadbackConfirm(tZh)
  assert.match(retry.title, /回读/, '标题要说清是重试回读')
  for (const pattern of [/设备监督器/, /重读/, /速率/, /状态/, /可能短暂中断/, /不会修改配置/]) {
    assert.match(retry.message, pattern, '重试回读必须写清后果（' + pattern + '）：' + retry.message)
  }
  assert.ok(retry.ok.trim().length > 0)
  assert.notEqual(retry.ok, '确定')
})

test('确认文案构造使用既有 i18n 键；zh/en 同键、同义且英文不夹中文', () => {
  const seen: string[] = []
  const fakeT: ConfirmTranslate = (key: string): string => {
    seen.push(key)
    return key
  }
  updateConfirm(fakeT, { action: 'apply' })
  updateConfirm(fakeT, { action: 'rollback' })
  retryReadbackConfirm(fakeT)
  assert.deepEqual(seen, [
    'update.confirm.applyTitle',
    'update.confirm.applyMessage',
    'update.confirm.applyOk',
    'update.confirm.rollbackTitle',
    'update.confirm.rollbackMessage',
    'update.confirm.rollbackOk',
    'confirmGate.retryReadbackTitle',
    'confirmGate.retryReadbackMessage',
    'confirmGate.retryReadbackOk'
  ])

  const zhConfirmKeys = Object.keys(zhUpdate.update.confirm).sort()
  const enConfirmKeys = Object.keys(enUpdate.update.confirm).sort()
  assert.deepEqual(enConfirmKeys, zhConfirmKeys, '中英 update.confirm 键集必须对等')
  const zhGateKeys = Object.keys(zhConfirmGate.confirmGate).sort()
  const enGateKeys = Object.keys(enConfirmGate.confirmGate).sort()
  assert.deepEqual(enGateKeys, zhGateKeys, '中英 confirmGate 键集必须对等')

  for (const key of seen) {
    const zhText = tZh(key)
    const enText = tEn(key)
    assert.notEqual(zhText, key, 'zh-CN 缺文案：' + key)
    assert.notEqual(enText, key, 'en-US 缺文案：' + key)
    assert.ok(zhText.trim().length > 0, 'zh-CN 文案为空：' + key)
    assert.ok(enText.trim().length > 0, 'en-US 文案为空：' + key)
    assert.equal(CJK.test(enText), false, '英文文案夹了中文：' + key)
  }

  const applyEn = updateConfirm(tEn, { action: 'apply' })
  for (const pattern of [/download/i, /verif/i, /version/i, /restart/i, /audio/i, /interrupt/i]) {
    assert.match(applyEn.message, pattern, '英文一键更新必须写清后果：' + applyEn.message)
  }
  const rollbackEn = updateConfirm(tEn, { action: 'rollback' })
  for (const pattern of [/previous release/i, /restart/i, /audio/i, /interrupt/i]) {
    assert.match(rollbackEn.message, pattern, '英文回滚必须写清后果：' + rollbackEn.message)
  }
  const retryEn = retryReadbackConfirm(tEn)
  for (const pattern of [/device supervisor/i, /re-read/i, /rate\/state/i, /briefly/i, /No configuration is changed/i]) {
    assert.match(retryEn.message, pattern, '英文重试回读必须写清后果：' + retryEn.message)
  }
})

/* ------------------------------------------------------------ 2) 确认门语义 */

test('一键更新：单击只摆确认框（0 写请求）；取消不发；确认后只发一次（双击不重复）', async () => {
  let applyCalls = 0
  let release: (() => void) | null = null
  const gate = useConfirmGate<null>(async () => {
    applyCalls += 1
    await new Promise<void>((resolve) => {
      release = resolve
    })
  })
  const prompt = updateConfirm(tZh, { action: 'apply' })
  assert.equal(gate.ask(prompt, null), true)
  assert.notEqual(gate.prompt.value, null, '单击必须摆出确认框')
  assert.match(gate.prompt.value?.message ?? '', /重启服务/)
  assert.equal(applyCalls, 0, '用户点确认之前不能发 POST /api/update/apply')
  gate.cancel()
  assert.equal(gate.prompt.value, null)
  assert.equal(applyCalls, 0, '取消后一个请求都不发')
  assert.equal(await gate.approve(), false, '取消后确认也不会补发')
  assert.equal(applyCalls, 0)
  assert.equal(gate.ask(prompt, null), true)
  const first = gate.approve()
  const second = gate.approve()
  assert.equal(gate.running.value, true, '执行期间必须处于忙碌态（确认按钮禁用）')
  assert.notEqual(gate.prompt.value, null, '执行期间确认框保持打开、按钮 busy')
  assert.equal(applyCalls, 1, '双击确认只能发一次')
  release?.()
  assert.deepEqual(await Promise.all([first, second]), [true, false], '第二次确认必须被拒绝')
  assert.equal(applyCalls, 1)
  assert.equal(gate.prompt.value, null, '动作结束后确认框关闭')
})

test('回滚：单击只摆确认框（0 写请求）；取消不发；确认后只回滚一次', async () => {
  let rollbackCalls = 0
  const gate = useConfirmGate<null>(async () => {
    rollbackCalls += 1
  })
  const prompt = updateConfirm(tZh, { action: 'rollback' })
  assert.equal(gate.ask(prompt, null), true)
  assert.match(gate.prompt.value?.message ?? '', /上一个版本/)
  assert.equal(rollbackCalls, 0, '用户点确认之前不能发 POST /api/update/rollback')
  gate.cancel()
  assert.equal(rollbackCalls, 0, '取消后一个请求都不发')
  assert.equal(gate.ask(prompt, null), true)
  assert.equal(await gate.approve(), true)
  assert.equal(rollbackCalls, 1)
  assert.equal(gate.prompt.value, null)
})

test('重试回读：单击只摆确认框（0 请求）；取消不发；确认后只发一次；busy 时拒绝重复触发', async () => {
  let retryCalls = 0
  let release: (() => void) | null = null
  const gate = useConfirmGate<null>(async () => {
    retryCalls += 1
    await new Promise<void>((resolve) => {
      release = resolve
    })
  })
  const prompt = retryReadbackConfirm(tZh)
  assert.equal(gate.ask(prompt, null), true)
  assert.match(gate.prompt.value?.message ?? '', /设备监督器/)
  assert.equal(retryCalls, 0, '用户点确认之前不能发 POST /api/device/retry')
  assert.equal(gate.ask(prompt, null), false, '已有待确认时重复点击不能再叠一个确认框')
  gate.cancel()
  assert.equal(gate.prompt.value, null)
  assert.equal(retryCalls, 0, '取消后一个请求都不发')
  assert.equal(gate.ask(prompt, null), true)
  const run = gate.approve()
  assert.equal(gate.running.value, true, '执行期间必须处于忙碌态（确认按钮禁用）')
  assert.equal(gate.ask(prompt, null), false, 'busy 时不能再排队一个确认')
  gate.cancel()
  assert.notEqual(gate.prompt.value, null, 'busy 期间取消无效（确认框保持、按钮禁用）')
  assert.equal(retryCalls, 1)
  release?.()
  assert.equal(await run, true)
  assert.equal(retryCalls, 1, '确认后只发一次')
  assert.equal(gate.prompt.value, null)
})

/* ------------------------------------------------------------ 3) 失败不吞错 */

test('失败不吞错：一键更新/回滚保留 daemon 原始 code · message', () => {
  const error = new ApiError({
    status: 502,
    code: 'update_download_failed',
    message: 'release asset download failed: HTTP 502'
  })
  const info = toUpdateErrorInfo(error)
  assert.equal(info.code, 'update_download_failed')
  assert.equal(info.message, 'release asset download failed: HTTP 502')
  assert.equal(formatUpdateError(info), 'update_download_failed · release asset download failed: HTTP 502')

  const card = read('src/components/system/UpdateCard.vue')
  assert.ok(
    card.includes('formatUpdateError(updateState.actionError)'),
    '动作失败必须仍用 formatUpdateError 展示 daemon 原始 code · message'
  )
  assert.ok(card.includes("t('update.applyFailed', { reason: formatted })"), '一键更新失败有明确前缀并带原始原因')
  assert.ok(card.includes("t('update.rollbackFailedAction', { reason: formatted })"), '回滚失败有明确前缀并带原始原因')
  assert.equal(/actionError[\s\S]{0,80}未知错误/.test(card), false, '不能把 daemon 失败吞成「未知错误」')
})

test('失败不吞错：重试回读失败保留 daemon 原始 code 与 message（ControlErrorNotice 原样显示）', async () => {
  const state = createInitialControlState()
  let calls = 0
  const controller = createControlController(state, {
    api: {
      retryDevice: async (): Promise<never> => {
        calls += 1
        throw new ApiError({
          status: 503,
          code: 'device_retry_failed',
          message: 'device supervisor retry rejected'
        })
      }
    } as unknown as ControlApi
  })
  const ack = await controller.retryDevice()
  assert.equal(ack, null)
  assert.equal(calls, 1)
  assert.equal(state.error?.code, 'device_retry_failed', '不能把 daemon 的 code 改写成 unknown_error')
  assert.equal(state.error?.detail, 'device supervisor retry rejected', 'daemon 的 message 必须原样保留')
  assert.equal(state.busy, null, '失败后必须释放忙碌态')

  const view = read('src/views/FormatView.vue')
  assert.ok(
    view.includes('<ControlErrorNotice :error="controlError"'),
    '失败仍由 ControlErrorNotice 展示（code + message 详情）'
  )
  const run = functionBody(view, 'async function runRetryReadback(')
  assert.equal(/unknown_error|未知错误/.test(run), false, '重试失败不能吞成未知错误')
  assert.ok(run.includes('retryDeviceReadback()'), '失败链路仍走原来的 retryDeviceReadback')
})

/* ------------------------------------------------------------ 4) 源码守卫 */

test('源码守卫：UpdateCard 的一键更新/回滚先 ask 再发请求；检查更新不经过确认门', () => {
  const card = read('src/components/system/UpdateCard.vue')
  assert.ok(card.includes('ConfirmDialog'), '更新卡必须挂上统一确认框')
  assert.ok(card.includes('useConfirmGate<'), '必须走统一确认门（单飞确认，防双击重复触发）')
  assert.ok(card.includes("import { updateConfirm } from '@/components/common/confirmGate'"))

  // 检查更新：只读检查，单击直接发请求，不弹确认。
  const checkButton = /<button[^>]*data-testid="update-check"[^>]*>/.exec(card)
  assert.notEqual(checkButton, null, '检查更新按钮必须保留 data-testid="update-check"')
  assert.match(checkButton?.[0] ?? '', /@click="onCheck"/)
  const onCheck = functionBody(card, 'function onCheck(')
  assert.ok(onCheck.includes('checkForUpdate()'), '检查更新（只读）单击仍直接发请求')
  for (const forbidden of ['ask', 'updateConfirm', 'Confirm']) {
    assert.equal(onCheck.includes(forbidden), false, '检查更新不能走确认门：' + forbidden)
  }

  // 一键更新：单击只摆确认框，确认后才发 POST /api/update/apply。
  const applyButton = /<button[^>]*data-testid="update-apply"[^>]*>/.exec(card)
  assert.notEqual(applyButton, null, '一键更新按钮必须保留 data-testid="update-apply"')
  assert.match(applyButton?.[0] ?? '', /@click="onApply"/)
  assert.match(applyButton?.[0] ?? '', /:disabled="!gates\.apply\.enabled"/, 'busy/门禁时按钮必须禁用')
  const onApply = functionBody(card, 'function onApply(')
  assert.ok(onApply.includes("askApplyConfirm(updateConfirm(t, { action: 'apply' }), null)"), '单击只摆一键更新确认框')
  for (const forbidden of ['applyUpdate(', 'rollbackUpdate(', 'checkForUpdate(']) {
    assert.equal(onApply.includes(forbidden), false, '一键更新单击处理函数不能直接发请求：' + forbidden)
  }
  const runApply = functionBody(card, 'async function runApply(')
  assert.ok(runApply.includes('applyUpdate()'), '确认后的执行路径必须还在')

  // 回滚：单击只摆确认框，确认后才发 POST /api/update/rollback。
  const rollbackButton = /<button[^>]*data-testid="update-rollback"[^>]*>/.exec(card)
  assert.notEqual(rollbackButton, null, '回滚按钮必须保留 data-testid="update-rollback"')
  assert.match(rollbackButton?.[0] ?? '', /@click="onRollback"/)
  assert.match(rollbackButton?.[0] ?? '', /:disabled="!gates\.rollback\.enabled"/, 'busy/门禁时按钮必须禁用')
  const onRollback = functionBody(card, 'function onRollback(')
  assert.ok(onRollback.includes("askRollbackConfirm(updateConfirm(t, { action: 'rollback' }), null)"), '单击只摆回滚确认框')
  for (const forbidden of ['rollbackUpdate(', 'applyUpdate(', 'checkForUpdate(']) {
    assert.equal(onRollback.includes(forbidden), false, '回滚单击处理函数不能直接发请求：' + forbidden)
  }
  const runRollback = functionBody(card, 'async function runRollback(')
  assert.ok(runRollback.includes('rollbackUpdate()'), '确认后的执行路径必须还在')

  assert.match(card, /:open="applyConfirm !== null"/)
  assert.match(card, /:open="rollbackConfirm !== null"/)
  assert.ok(card.includes('@confirm="approveApplyConfirm"'))
  assert.ok(card.includes('@confirm="approveRollbackConfirm"'))
  assert.ok(card.includes('@cancel="cancelApplyConfirm"'))
  assert.ok(card.includes('@cancel="cancelRollbackConfirm"'))
  assert.ok(card.includes(':busy="applyConfirmRunning"'), '确认按钮 busy 时禁用')
  assert.ok(card.includes(':busy="rollbackConfirmRunning"'), '确认按钮 busy 时禁用')
  assert.match(card, /:cancel-label="t\('confirmGate\.cancel'\)"/)
  assert.equal((card.match(/<ConfirmDialog/g) ?? []).length, 2, '一键更新与回滚各一个确认框；只读的检查更新没有确认框')
})

test('源码守卫：FormatView 的重试回读先 ask 再发请求；busy 禁用且不吞错', () => {
  const view = read('src/views/FormatView.vue')
  assert.ok(view.includes('ConfirmDialog'), '格式页必须挂上统一确认框')
  assert.ok(view.includes('useConfirmGate<'), '必须走统一确认门（单飞确认，防双击重复触发）')
  assert.ok(view.includes("import { retryReadbackConfirm } from '@/components/common/confirmGate'"))

  const retryButton = /<button[^>]*data-testid="format-retry-readback"[^>]*>/.exec(view)
  assert.notEqual(retryButton, null, '重试回读按钮必须有 data-testid="format-retry-readback"')
  assert.match(retryButton?.[0] ?? '', /@click="onRetryReadback"/)
  assert.match(retryButton?.[0] ?? '', /:disabled="controlBusy !== null"/, 'busy 时按钮必须禁用')
  assert.ok(view.includes("t('formatPage.current.retryReadback')"), '按钮文案保持原来的键')

  const onClick = functionBody(view, 'function onRetryReadback(')
  assert.ok(onClick.includes('askRetryConfirm(retryReadbackConfirm(t), null)'), '单击只摆重试回读确认框')
  for (const forbidden of ['retryDeviceReadback(', 'refresh(', 'ElMessage']) {
    assert.equal(onClick.includes(forbidden), false, '重试回读单击处理函数不能直接发请求/提示结果：' + forbidden)
  }
  const run = functionBody(view, 'async function runRetryReadback(')
  assert.ok(run.includes('retryDeviceReadback()'), '确认后的执行路径必须还在')
  assert.ok(run.includes('await refresh()'), '回读成功后仍刷新状态')

  assert.match(view, /:open="retryConfirm !== null"/)
  assert.ok(view.includes('@confirm="approveRetryConfirm"'))
  assert.ok(view.includes('@cancel="cancelRetryConfirm"'))
  assert.ok(view.includes(':busy="retryConfirmRunning"'), '确认按钮 busy 时禁用')
  assert.match(view, /:cancel-label="t\('confirmGate\.cancel'\)"/)
  assert.equal((view.match(/<ConfirmDialog/g) ?? []).length, 1, '只有重试回读需要确认框')
})

test('源码守卫：复用现有 ConfirmDialog（role=alertdialog）而不是新造确认 UI', () => {
  for (const path of ['src/components/system/UpdateCard.vue', 'src/views/FormatView.vue']) {
    const source = read(path)
    assert.ok(source.includes("from '@/components/common/ConfirmDialog.vue'"), path + ' 必须复用统一确认框组件')
    assert.ok(source.includes("from '@/components/common/useConfirmGate'"), path + ' 必须复用统一确认门')
    assert.equal(source.includes('role="alertdialog"'), false, path + ' 不能自己再画一套 alertdialog')
    assert.equal(/ElMessageBox|el-message-box/.test(source), false, path + ' 不能退回 ElMessageBox（默认焦点在确认上）')
  }
  const dialog = read('src/components/common/ConfirmDialog.vue')
  assert.ok(dialog.includes('role="alertdialog"') && dialog.includes('aria-modal="true"'))
  assert.ok(dialog.includes('@keydown.esc="onCancel"'), 'Esc 等于取消（安全方向）')
  assert.ok(dialog.includes('cancelRef.value?.focus()'), '默认焦点在取消（回车=取消）')
})
