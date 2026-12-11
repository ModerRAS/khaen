import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import {
  describeProfileReadback,
  parseAudioProfileSnapshot,
  type AudioProfileSnapshot
} from '../src/api/audioProfile.ts'
import zhBase from '../src/i18n/zh-CN.ts'
import enBase from '../src/i18n/en-US.ts'

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const DEVICES_SOURCE = readFileSync(join(ROOT, 'src', 'views', 'DevicesView.vue'), 'utf8')

/**
 * D-13 回归：设备与映射页的回读可能是 daemon 的默认 / 模型派生 profile，页面不显示原因。
 *
 * 现场：daemon GET /api/audio-profile 在没有已存 profile 时用 model.json 派生（T314）或
 * 首次运行 2.0 默认兜底，并在 reasons.profile 里说明；前端从不渲染 reasons，于是
 * 「从未保存过 profile 的机器」上的一套 2.0 布局被当成「设备已应用状态」。
 */

function snapshot(partial: Partial<AudioProfileSnapshot>): AudioProfileSnapshot {
  return {
    schema: null,
    saved: null,
    profile: null,
    validation: { ok: true, errors: [], warnings: [] },
    capability: {
      aes67: { channels: null, map: null, channel_order: null, channel_order_source: null },
      device_inputs: {
        available: null,
        optical_mode: null,
        sample_rate: null,
        channels: null,
        source: null,
        alsa_capture: null,
        reason: null
      }
    },
    plan: { lanes: null, enabled_outputs: null, dac_channels: null, graph_id: null },
    reasons: {},
    ...partial
  }
}

test('D-13: a saved profile readback is labelled "saved"', () => {
  const info = describeProfileReadback(snapshot({ saved: true }))
  assert.equal(info.source, 'saved')
  assert.deepEqual(info.reasons, [])
})

test('D-13: saved=false means the readback is derived (model / first-run default)', () => {
  const info = describeProfileReadback(
    snapshot({ saved: false, reasons: { profile: 'no audio profile has been saved: derived from model.json' } })
  )
  assert.equal(info.source, 'derived')
  assert.equal(info.reasons.length, 1)
  assert.equal(info.reasons[0].key, 'profile')
  assert.match(info.reasons[0].text, /derived from model\.json/)
})

test('D-13: an old daemon that only sends reasons.profile still counts as derived', () => {
  const info = describeProfileReadback(snapshot({ saved: null, reasons: { profile: 'first-run 2.0 default' } }))
  assert.equal(info.source, 'derived')
})

test('D-13: with no saved flag and no reasons the source stays unknown (never assumed saved)', () => {
  const info = describeProfileReadback(snapshot({ saved: null }))
  assert.equal(info.source, 'unknown')
  assert.equal(describeProfileReadback(null).source, 'unknown')
})

test('D-13: the daemon reasons are exposed as an ordered key/text list', () => {
  const info = describeProfileReadback(
    snapshot({
      saved: false,
      reasons: {
        profile: 'derived from model.json',
        'profile.model': 'model is missing dac rows',
        'profile.device.channels': 'rt-host did not report channels'
      }
    })
  )
  assert.deepEqual(
    info.reasons.map((reason) => reason.key),
    ['profile', 'profile.model', 'profile.device.channels'],
    'the reasons map must be shown verbatim (no filtering, no reordering)'
  )
  assert.match(info.reasons[2].text, /did not report channels/)
})

test('D-13: the snapshot parser keeps the daemon saved flag (missing = null)', () => {
  assert.equal(parseAudioProfileSnapshot({ saved: false, reasons: {} }).saved, false)
  assert.equal(parseAudioProfileSnapshot({ saved: true }).saved, true)
  assert.equal(parseAudioProfileSnapshot({}).saved, null, 'an old daemon without the flag must not be assumed saved')
})

test('D-13: the devices page shows the source and the folded reasons', () => {
  assert.ok(DEVICES_SOURCE.includes('describeProfileReadback('), 'the page must use the tested helper')
  assert.ok(DEVICES_SOURCE.includes('readbackReasons'), 'the daemon reasons must be rendered')
  assert.ok(DEVICES_SOURCE.includes("readbackSource !== 'saved'"), 'a derived/unknown readback must be flagged')
  assert.ok(DEVICES_SOURCE.includes("t('devicesPage.v2.readback.fromDerived')"))
  assert.ok(DEVICES_SOURCE.includes("t('devicesPage.v2.readback.fromSaved')"))
  assert.ok(DEVICES_SOURCE.includes('<details'), 'the reasons live in a collapsible area')

  const zh = zhBase.devicesPage.v2.readback
  const en = enBase.devicesPage.v2.readback
  assert.ok(zh.fromDerived.includes('模型派生'), 'zh-CN must name the model-derived readback')
  assert.ok(zh.fromDerived.includes('不是'), 'zh-CN must say it is not applied state')
  assert.ok(en.fromDerived.includes('derived'), 'en-US must name the model-derived readback')
  assert.deepEqual(Object.keys(en).sort(), Object.keys(zh).sort(), 'the readback copy must be paired')
})
