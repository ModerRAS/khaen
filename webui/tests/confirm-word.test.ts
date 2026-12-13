/**
 * 危险操作确认词校验（2026-12-13 WebUI 验收 §5.2）。
 *
 * 缺陷：system 页「重启」卡的中文界面也要求输入英文单词 restart（i18n 里 zh-CN 的
 * system.restart.confirmWord 直接写死 'restart'），中文用户按提示打字永远对不上。
 *
 * 现在的口径：确认词来自 i18n（中文「重启」/ 英文 restart），比较逻辑只有一处
 * （src/lib/confirmWord.ts，RestartCard.vue 调用它）。本文件钉三件事：
 *   1. 归一化/严格相等的语义（不模糊、不能空过）；
 *   2. 中英两套 i18n 的确认词符合语言（中文界面是中文词，英文界面是英文词）；
 *   3. 组件没有第二套比较逻辑（静态守护）。
 */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { dirname, join } from 'node:path'
import { matchesConfirmWord, normalizeConfirmInput } from '../src/lib/confirmWord.ts'
import zhMessages from '../src/i18n/zh-CN.ts'
import enMessages from '../src/i18n/en-US.ts'

const HERE = dirname(fileURLToPath(import.meta.url))
const WEBUI = join(HERE, '..')

function confirmWordOf(messages: unknown): string {
  const root = messages as { system?: { restart?: { confirmWord?: unknown } } }
  const word = root.system?.restart?.confirmWord
  return typeof word === 'string' ? word : ''
}

const ZH_WORD = confirmWordOf(zhMessages)
const EN_WORD = confirmWordOf(enMessages)

test('中文界面的确认词是中文词（不是英文 restart）', () => {
  assert.notEqual(ZH_WORD, '', 'zh-CN 缺少 system.restart.confirmWord')
  assert.match(ZH_WORD, /[\u4e00-\u9fff]/, '中文界面的确认词必须是中文：收到 ' + JSON.stringify(ZH_WORD))
  assert.notEqual(ZH_WORD, 'restart', '中文界面仍然要求输入英文 restart（本次要修的缺陷）')
})

test('英文界面的确认词保持英文', () => {
  assert.equal(EN_WORD, 'restart')
})

test('确认词严格相等：中文界面输中文词才通过，输英文 restart 不通过', () => {
  assert.equal(matchesConfirmWord(ZH_WORD, ZH_WORD), true)
  assert.equal(matchesConfirmWord('restart', ZH_WORD), false, '中文界面不该被英文 restart 放行')
  assert.equal(matchesConfirmWord(ZH_WORD, EN_WORD), false, '中文词不能匹配英文确认词')
  assert.equal(matchesConfirmWord(ZH_WORD, ZH_WORD + '了'), false, '不能做前缀/子串匹配')
})

test('归一化：首尾空白与输入法零宽字符不算错，全角空格也能 trim 掉', () => {
  assert.equal(normalizeConfirmInput('  重启  '), '重启')
  assert.equal(normalizeConfirmInput('\u3000重启\u3000'), '重启')
  assert.equal(normalizeConfirmInput('\u200b重启'), '重启')
  assert.equal(matchesConfirmWord(' 重启 ', '重启'), true)
  // 词语中间的空格不归一化：该不通过就不通过（危险操作不放松）
  assert.equal(matchesConfirmWord('重 启', '重启'), false)
})

test('空输入/空期望值一律拒绝（不能空过）', () => {
  assert.equal(matchesConfirmWord('', ZH_WORD), false)
  assert.equal(matchesConfirmWord('   ', ZH_WORD), false)
  assert.equal(matchesConfirmWord('重启', ''), false)
})

test('RestartCard 只调用唯一实现，不再自己比较字符串（静态守护）', () => {
  const source = readFileSync(join(WEBUI, 'src/components/system/RestartCard.vue'), 'utf8')
  assert.ok(source.includes("from '@/lib/confirmWord'"), 'RestartCard 必须用 lib/confirmWord.ts 的校验')
  assert.ok(source.includes("matchesConfirmWord(confirmWord.value, t('system.restart.confirmWord'))"),
    '确认词比较必须走 matchesConfirmWord + i18n 值')
  assert.equal(source.includes("!== 'restart'"), false, 'RestartCard 里还残留写死的 restart 比较')
  assert.equal(/confirmWord\.value\.trim\(\)\s*!==/.test(source), false, 'RestartCard 里还残留旧的 trim 比较')
})

test('其它危险操作没有引入第二套确认词', () => {
  const guard = readFileSync(join(WEBUI, 'src/lib/confirmWord.ts'), 'utf8')
  assert.ok(guard.includes('只能这一份实现') || guard.includes('只有这一份实现'), 'confirmWord.ts 必须写明「唯一实现」的口径')
})
