import { test } from 'node:test'
import assert from 'node:assert/strict'
import { presetConfirmTexts } from '../src/components/routing/presetConfirm.ts'

test('T367 有未保存改动时，预设确认沿用「丢弃草稿」那套文案', () => {
  const texts = presetConfirmTexts(3)
  assert.equal(texts.discardsDrafts, true)
  assert.equal(texts.messageKey, 'routingV2.discardDraftsConfirm')
  assert.equal(texts.titleKey, 'routingV2.discardDraftsConfirmTitle')
  assert.equal(texts.okKey, 'routingV2.discardDraftsConfirmOk')
})

test('T367 没有草稿时，预设确认也要弹，文案是「立刻写入并生效」而不是一上来就写', () => {
  const texts = presetConfirmTexts(0)
  assert.equal(texts.discardsDrafts, false)
  assert.equal(texts.messageKey, 'routingV2.presetConfirm')
  assert.equal(texts.titleKey, 'routingV2.presetConfirmTitle')
  assert.equal(texts.okKey, 'routingV2.presetConfirmOk')
})

test('T367 两类文案互不重叠（不会出现「没草稿却说会丢弃」）', () => {
  const dirty = presetConfirmTexts(1)
  const clean = presetConfirmTexts(0)
  assert.notEqual(dirty.messageKey, clean.messageKey)
  assert.notEqual(dirty.okKey, clean.okKey)
})
