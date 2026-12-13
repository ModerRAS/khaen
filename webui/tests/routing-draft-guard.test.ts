import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import zhRouting from '../src/i18n/messages/routingV2.zh-CN.ts'
import enRouting from '../src/i18n/messages/routingV2.en-US.ts'

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const ROUTING_SOURCE = readFileSync(join(ROOT, 'src', 'views', 'RoutingView.vue'), 'utf8')

/**
 * D-09 回归：路由矩阵的版本冲突 / 点预设会静默丢掉未保存改动。
 *
 * 现场（旧实现）：
 * - PUT /api/routing 回 409 → catch 里直接 await load()，而 load() 末尾 clearDraft()
 *   → 用户全部格子改动无声消失；
 * - 预设成功后同样 clearDraft()，点之前不问一句。
 * 现在两处都必须先过 confirmDiscardDrafts()，确认框写明「将丢弃 N 项未保存改动」，
 * 用户取消时保留草稿（不重读、不套预设）。
 */

function sliceBetween(source: string, startMarker: string, endMarker: string): string {
  const start = source.indexOf(startMarker)
  assert.ok(start >= 0, 'missing marker: ' + startMarker)
  const end = source.indexOf(endMarker, start + startMarker.length)
  assert.ok(end > start, 'missing end marker: ' + endMarker)
  return source.slice(start, end)
}

test('D-09: the conflict path confirms before load() (which clears the draft)', () => {
  const applyBody = sliceBetween(ROUTING_SOURCE, 'async function apply()', 'async function applyPreset(')
  const conflict = applyBody.indexOf('cause.status === 409')
  const confirm = applyBody.indexOf('confirmDiscardDrafts()', conflict)
  const reload = applyBody.indexOf('await load()', confirm)
  assert.ok(conflict > 0, 'the 409 branch must exist')
  assert.ok(confirm > conflict, 'a 409 must ask before anything is discarded')
  assert.ok(reload > confirm, 'load() (which clears the draft) must only run after the confirmation')
  assert.ok(
    applyBody.includes("t('routingV2.discardDraftsKept'"),
    'a cancelled confirmation must keep the draft and say so'
  )
})

test('D-09/T367: clicking a preset always asks first (draft count picks the wording)', () => {
  const presetBody = sliceBetween(ROUTING_SOURCE, 'async function applyPreset(', 'const readonly = computed')
  const texts = presetBody.indexOf('presetConfirmTexts(')
  const confirm = presetBody.indexOf('ElMessageBox.confirm(')
  const request = presetBody.indexOf('applyRoutingPreset(')
  assert.ok(texts > 0, 'the confirmation wording must be picked by the draft count (T367)')
  assert.ok(confirm > texts, 'the user must be asked before anything is written')
  assert.ok(request > confirm, 'no preset request may be sent before the confirmation')
  assert.ok(
    presetBody.includes("t('routingV2.discardDraftsKept'"),
    'a cancelled preset click with drafts must say the draft was kept'
  )
})

test('T367: the "writes immediately" wording exists in both languages', () => {
  for (const messages of [zhRouting.routingV2, enRouting.routingV2]) {
    for (const key of ['presetConfirmTitle', 'presetConfirm', 'presetConfirmOk'] as const) {
      assert.ok(
        typeof messages[key] === 'string' && messages[key].length > 0,
        'missing non-empty ' + key
      )
    }
  }
})

test('D-09: the confirmation helper counts the draft and lets the user cancel', () => {
  const helper = sliceBetween(ROUTING_SOURCE, 'async function confirmDiscardDrafts()', '/* ------------------------------------------------------------ 行：按流 */')
  assert.ok(helper.includes('pending.value.size'), 'the count must come from the real draft map')
  assert.ok(helper.includes('ElMessageBox.confirm'), 'the user must be asked')
  assert.ok(helper.includes("t('routingV2.discardDraftsConfirm', { count })"), 'the body must carry the count')
  assert.ok(/catch \{[\s\S]*?return false/.test(helper), 'cancelling must return false (keep the draft)')
  assert.ok(helper.includes("t('common.cancel')"), 'the cancel button must exist')
})

test('D-09: the discard message states the number of unsaved changes in both languages', () => {
  const zh = zhRouting.routingV2
  const en = enRouting.routingV2
  for (const key of ['discardDraftsConfirmTitle', 'discardDraftsConfirm', 'discardDraftsConfirmOk', 'discardDraftsKept'] as const) {
    assert.ok(zh[key].length > 0, 'zh-CN is missing ' + key)
    assert.equal(typeof en[key], 'string', 'en-US is missing ' + key)
  }
  assert.ok(zh.discardDraftsConfirm.includes('{count}'), 'the zh-CN body must show the count')
  assert.ok(en.discardDraftsConfirm.includes('{count}'), 'the en-US body must show the count')
  assert.ok(zh.discardDraftsConfirm.includes('丢弃'), 'the zh-CN body must say the changes get discarded')
  assert.ok(en.discardDraftsConfirm.includes('discard'), 'the en-US body must say the changes get discarded')
  assert.ok(zh.discardDraftsKept.includes('{count}'), 'the kept-notice must show the count')
})
