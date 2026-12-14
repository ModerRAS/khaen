import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { join, resolve } from 'node:path'

const HERE = resolve(new URL('.', import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, '$1'))
const ROOT = resolve(HERE, '..')
const VIEW = readFileSync(join(ROOT, 'src', 'views', 'RoutingView.vue'), 'utf8')
const ZH = readFileSync(join(ROOT, 'src', 'i18n', 'messages', 'routingV2.zh-CN.ts'), 'utf8')
const EN = readFileSync(join(ROOT, 'src', 'i18n', 'messages', 'routingV2.en-US.ts'), 'utf8')

test('手机路由页要有预设入口（2026-12-14 用户反馈「移动端功能变少了」）', () => {
  const block = VIEW.match(/<div v-if="isMobile"[^>]*data-testid="mob-presets"[\s\S]*?<\/div>/)?.[0] ?? ''
  assert.ok(block.length > 0, 'mobile preset block is missing')
  assert.ok(block.includes('v-for="preset in PRESETS"'), 'block must render the same PRESETS list as desktop')
  assert.ok(block.includes('@click="applyPreset(preset.name)"'), 'block must go through applyPreset (confirm gate)')
})

test('桌面工具条仍然只在桌面显示（补手机入口不能把桌面工具条铺到手机）', () => {
  assert.ok(VIEW.includes('<div v-if="!isMobile" class="k-row toolbar">'), 'desktop toolbar lost its !isMobile guard')
})

test('预设的界面文案 zh-CN / en-US 都存在', () => {
  for (const key of ['preset:', 'presetCenter:', 'presetLfe:', 'presetFanout:', 'presetCenterHint:', 'presetLfeHint:', 'presetFanoutHint:']) {
    assert.ok(ZH.includes(key), `zh-CN missing ${key}`)
    assert.ok(EN.includes(key), `en-US missing ${key}`)
  }
})
