/**
 * 出声 / 解除静音 / 引擎启停的统一二次确认（T378）回归。
 *
 * 背景：2026-12-14 真机只读巡检（HANDOFF/20261214-khaen-webui-e2e/REPORT.md §3/§4 的 F1/F2/F3/F8）
 * 抓到三处「一单击就动设备、没有二次确认」：逐喇叭测试音（22 个通道 + 全部依次测）、
 * 音量页解除静音、系统页引擎启停 chip；三处单击都直接发写请求。路由预设（T367）已有先例：
 * 点一下只弹确认层、0 写请求。本文件钉住四个面：
 *   1) 确认门的语义：ask 只摆确认框、绝不执行动作；确认后只执行一次；取消不执行；
 *   2) 文案：通道名 / 通道数 / 后果（中断几秒）写清楚，中英都有；
 *   3) 三个入口的单击处理函数里不能再直接发请求（静态守护，防止以后又被「顺手」改回去）；
 *   4) 确认框本身：默认焦点在取消、回车不会直接确认、按钮 ≥44px（静态守护）。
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
import {
  engineConfirm,
  formatSeconds,
  muteConfirm,
  speakerSweepConfirm,
  speakerTestConfirm,
  type ConfirmTranslate
} from '../src/components/common/confirmGate.ts'
import { useConfirmGate } from '../src/components/common/useConfirmGate.ts'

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

const tZh = makeT({ ...zhBase, ...zhConfirmGate } as Record<string, unknown>)
const tEn = makeT({ ...enBase, ...enConfirmGate } as Record<string, unknown>)

const SINGLE_PROMPT = speakerTestConfirm(tZh, { role: '左前', ms: 1500 })

/* ------------------------------------------------------------ 1) 确认门语义 */

test('播放单个通道测试音：单击只摆确认框，一个请求都不发', () => {
  const calls: number[] = []
  const gate = useConfirmGate<number>(async (dac) => {
    calls.push(dac)
  })
  const asked = gate.ask(SINGLE_PROMPT, 3)
  assert.equal(asked, true)
  assert.notEqual(gate.prompt.value, null, '单击必须摆出确认框')
  assert.match(gate.prompt.value?.message ?? '', /左前/, '确认框必须写清是哪只喇叭')
  assert.deepEqual(calls, [], '用户点确认之前不能执行任何动作（旧实现单击就发 POST /api/speaker-test）')
})

test('确认之后才执行，而且只执行一次（双击确认不会发第二个请求）', async () => {
  const calls: string[] = []
  let release: (() => void) | null = null
  const gate = useConfirmGate<string>(async (payload) => {
    calls.push(payload)
    await new Promise<void>((resolve) => {
      release = resolve
    })
  })
  gate.ask(SINGLE_PROMPT, 'dac-3')
  const first = gate.approve()
  const second = gate.approve()
  assert.equal(gate.running.value, true, '动作执行期间必须处于忙碌态')
  assert.notEqual(release, null, '确认后 run 必须已经开始')
  release?.()
  const results = await Promise.all([first, second])
  assert.deepEqual(results, [true, false], '第二次确认必须被拒绝（不能发第二个请求）')
  assert.deepEqual(calls, ['dac-3'])
  assert.equal(gate.prompt.value, null, '动作结束后确认框关闭')
  assert.equal(await gate.approve(), false, '没有待确认动作时 approve 不再执行')
  assert.deepEqual(calls, ['dac-3'])
})

test('取消不执行动作，确认框关闭；之后确认也不会补发', async () => {
  const calls: number[] = []
  const gate = useConfirmGate<number>(async (dac) => {
    calls.push(dac)
  })
  gate.ask(SINGLE_PROMPT, 1)
  gate.cancel()
  assert.equal(gate.prompt.value, null)
  assert.deepEqual(calls, [])
  assert.equal(await gate.approve(), false)
  assert.deepEqual(calls, [])
})

/* ------------------------------------------------------------ 2) 文案 */

test('解除静音需要确认；静音方向（只会变安静）不需要', () => {
  assert.equal(muteConfirm(tZh, { nextMuted: true }), null, '打开静音不弹确认：它只会让房间更安静')
  const unmute = muteConfirm(tZh, { nextMuted: false })
  assert.notEqual(unmute, null)
  assert.match(unmute?.message ?? '', /解除静音/)
  assert.match(unmute?.message ?? '', /声音会立刻出来/, '必须写清后果：声音会立刻出来')
})

test('引擎启动与停止都要确认，文案写明会中断音频几秒', () => {
  const start = engineConfirm(tZh, { action: 'start' })
  const stop = engineConfirm(tZh, { action: 'stop' })
  for (const prompt of [start, stop]) {
    assert.notEqual(prompt.title, '')
    assert.match(prompt.message, /中断几秒/, '两个方向都要写清音频会断几秒：' + prompt.message)
  }
  assert.notEqual(start.title, stop.title, '启动与停止的标题必须区分（不写成同一个笼统确认）')
})

test('文案写清通道名 / 通道数 / 时长（不说「确定吗」了事）', () => {
  assert.equal(formatSeconds(1500), '1.5')
  assert.equal(formatSeconds(1200), '1.2')
  assert.equal(formatSeconds(2000), '2')
  const single = speakerTestConfirm(tZh, { role: '环绕右', ms: 1500 })
  assert.match(single.message, /环绕右/)
  assert.match(single.message, /1\.5 秒/)
  const sweep = speakerSweepConfirm(tZh, { count: 22, ms: 1200 })
  assert.match(sweep.message, /22 个通道/, '全部依次测必须写清会依次响几个通道：' + sweep.message)
  assert.match(sweep.message, /约 \d+ 秒/, '还要给出大致的连续出声时长')
  assert.match(sweep.message, /房间会连续出声/, '必须写清房间会连续出声')
})

test('英文文案同一套键、同一套语义，且不夹中文', () => {
  const single = speakerTestConfirm(tEn, { role: 'Front left', ms: 1500 })
  assert.match(single.message, /Front left/)
  const sweep = speakerSweepConfirm(tEn, { count: 22, ms: 1200 })
  assert.match(sweep.message, /22/)
  const enKeys = Object.keys(enConfirmGate.confirmGate).sort()
  const zhKeys = Object.keys(zhConfirmGate.confirmGate).sort()
  assert.deepEqual(enKeys, zhKeys, '中英 confirmGate 键集必须对等')
  for (const key of zhKeys) {
    const zhValue = (zhConfirmGate.confirmGate as Record<string, string>)[key]
    const enValue = (enConfirmGate.confirmGate as Record<string, string>)[key]
    assert.ok(zhValue.trim().length > 0, 'zh-CN 缺文案：' + key)
    assert.ok(enValue.trim().length > 0, 'en-US 缺文案：' + key)
    assert.equal(CJK.test(enValue), false, '英文文案夹了中文：' + key)
    assert.notEqual(tZh('confirmGate.' + key), 'confirmGate.' + key, 't() 取不到文案：' + key)
  }
})

/* ------------------------------------------------------------ 3) 三个入口的静态守护 */

test('SpeakerTestCard：单击处理函数不再直接发测试音请求', () => {
  const card = read('src/components/channelAttrs/SpeakerTestCard.vue')
  assert.ok(card.includes('ConfirmDialog'), '逐喇叭测试卡必须挂上统一确认框')
  assert.ok(card.includes('useConfirmGate<'), '必须走统一确认门（单飞确认，防双击重复触发）')
  const onRow = functionBody(card, 'function onRow(')
  assert.ok(onRow.includes('speakerTestConfirm('), '单击只摆单通道确认框')
  assert.equal(onRow.includes('startSpeakerTest('), false, '单击处理函数里不能直接发测试音请求')
  assert.equal(onRow.includes('play('), false, '单击处理函数里不能直接开始播放')
  const runAll = functionBody(card, 'function runAll(')
  assert.ok(runAll.includes('speakerSweepConfirm('), '「全部依次测」单击只摆确认框')
  assert.equal(runAll.includes('startSpeakerTest('), false)
  // 确认之后才真正播放：原来的 play() 仍在，只是入口换成确认门回调。
  assert.ok(card.includes('await startSpeakerTest({'), '确认后的执行路径必须还在（不能把功能删掉）')
})

test('VolumeView：静音直接下发，解除静音先确认', () => {
  const view = read('src/views/VolumeView.vue')
  assert.ok(view.includes('ConfirmDialog'), '音量页必须挂上统一确认框')
  const toggle = functionBody(view, 'async function toggleMute(')
  assert.ok(toggle.includes('muteConfirm('), '静音开关必须经过确认文案构造')
  assert.equal(toggle.includes('putVolumeMuted('), false, '静音开关的单击处理函数里不能直接下发写请求')
  const commit = functionBody(view, 'async function commitMute(')
  assert.ok(commit.includes('putVolumeMuted('), '确认后的执行路径必须还在')
})

test('SystemView：chip 单击不再直接启停引擎，确认后才走原来的两步流程', () => {
  const sys = read('src/views/SystemView.vue')
  assert.ok(sys.includes('ConfirmDialog'), '系统页必须挂上统一确认框')
  const handler = functionBody(sys, 'function switchMode(')
  assert.ok(handler.includes('engineConfirm('), '单击只摆引擎启停确认框')
  assert.equal(handler.includes('controlEngine('), false, '单击处理函数里不能直接启停引擎')
  const run = functionBody(sys, 'async function runSwitchMode(')
  assert.ok(run.includes('controlEngine(client, action)'), '确认后的执行路径必须还在')
  // B2 顺序不许因为加确认而颠倒：引擎先、模式配置后（engine-capability.test.ts 也钉这条）。
  assert.ok(run.indexOf('controlEngine(client, action)') < run.indexOf('prepareMode(target)'))
})

/* ------------------------------------------------------------ 4) 确认框本身 */

test('确认框：默认焦点在取消、回车不会直接确认、按钮 ≥44px', () => {
  const dialog = read('src/components/common/ConfirmDialog.vue')
  const template = dialog.slice(dialog.indexOf('<template>'))
  assert.ok(dialog.includes('ref="cancelRef"'), '取消按钮必须有 ref（用来设置默认焦点）')
  assert.ok(dialog.includes('cancelRef.value?.focus()'), '打开时焦点必须落在取消（回车 = 取消）')
  assert.equal(template.includes('autofocus'), false, '确认按钮不许 autofocus（否则回车即确认）')
  assert.equal(/@key(?:down|up)\.enter/.test(template), false, '不能把回车映射成确认')
  assert.match(
    dialog,
    /\.k-confirm__btn\s*\{[^}]*min-height:\s*var\(--khaen-touch-min\)/,
    '确认/取消按钮的触控高度必须 ≥44px（--khaen-touch-min）'
  )
  assert.ok(dialog.includes('role="alertdialog"') && dialog.includes('aria-modal="true"'), '无障碍：dialog 语义')
  assert.ok(dialog.includes('@keydown.esc="onCancel"'), 'Esc 必须等于取消（安全方向）')
})
