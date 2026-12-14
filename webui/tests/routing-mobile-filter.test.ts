import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { join, resolve } from 'node:path'

const HERE = resolve(new URL('.', import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, '$1'))
const ROOT = resolve(HERE, '..')
const SHEET = readFileSync(join(ROOT, 'src', 'components', 'routing', 'ConnectionEditSheet.vue'), 'utf8')
const VIEW = readFileSync(join(ROOT, 'src', 'views', 'RoutingView.vue'), 'utf8')
const ZH = readFileSync(join(ROOT, 'src', 'i18n', 'messages', 'routingV2.zh-CN.ts'), 'utf8')
const EN = readFileSync(join(ROOT, 'src', 'i18n', 'messages', 'routingV2.en-US.ts'), 'utf8')

// 2026-12-14 用户反馈「高低切没了」：手机列表编辑器点开连接后，面板里只有增益与断开，
// 没有「启用滤波 + 低切/高切 + 频率 + 算法 + 抽头」——桌面矩阵抽屉有，手机这条却没有。

test('手机编辑面板要有高低切控件（启用开关 / 低切高切 / 频率 / 算法 / 抽头）', () => {
  for (const id of ['edit-filter-enabled', 'edit-filter-kind', 'edit-filter-hz', 'edit-filter-algo', 'edit-filter-taps']) {
    assert.ok(SHEET.includes('data-testid="' + id + '"'), 'missing control: ' + id)
  }
  assert.ok(SHEET.includes('value="low_cut"'), 'missing low_cut option (低切)')
  assert.ok(SHEET.includes('value="high_cut"'), 'missing high_cut option (高切)')
})

test('手机面板的滤波走同一份纯逻辑（filterDraft.ts），不另起一套语义', () => {
  assert.ok(SHEET.includes('buildFilterPayload'), 'must validate through buildFilterPayload')
  assert.ok(SHEET.includes('filterDraftFrom'), 'must restore existing filter through filterDraftFrom')
  assert.ok(SHEET.includes('filterDraftSnapshot'), 'must hand back the keep-values snapshot')
  // 显式开关 + 关掉保留字段的文案必须仍在（不许退回「留空=不启用」的隐式语义）
  assert.ok(SHEET.includes("routingV2.filterDisabledHint"), 'disabled hint must stay')
})

test('保存时把滤波一起写进草稿（不能只写增益）', () => {
  const from = VIEW.indexOf('function saveLink')
  const to = VIEW.indexOf('function roleText')
  assert.ok(from > 0 && to > from, 'saveLink region not found')
  const save = VIEW.slice(from, to)
  assert.ok(save.includes('filter: payload.filter'), 'saveLink must pass filter into markDraft')
  assert.ok(save.includes('filterDraftCache'), 'saveLink must keep the per-cell filter cache')
  assert.ok(VIEW.includes(':filter="linkEditorFilter"'), 'mobile sheet must receive current filter')
  assert.ok(VIEW.includes(':plan-rate="planRate"'), 'mobile sheet must receive plan rate for hz limit')
})

test('高低切的界面文案中英都在', () => {
  for (const key of ['sheetFilter', 'filterEnabled', 'filterKind', 'lowCut', 'highCut', 'freqHz', 'filterAlgo', 'filterTaps']) {
    assert.ok(ZH.includes(key + ':'), 'zh-CN missing ' + key)
    assert.ok(EN.includes(key + ':'), 'en-US missing ' + key)
  }
})
