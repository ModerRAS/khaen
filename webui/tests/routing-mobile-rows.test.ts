/**
 * 手机连接编辑器（<768px）的数据层单测：行/连接组装、已连接计数、草稿标记、候选过滤。
 *
 * 为什么先测这一层：手机布局改动的核心判据是「每个输入一行、展开能看到它的连接、
 * 断开草稿不能从列表里消失（否则用户没法反悔）」——这些全是纯数据事实，
 * 用 node --test 就能钉住，不必每次上浏览器。真实几何在 e2e/tests/routing-mobile-edit.spec.ts。
 */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { parseRouting, type RoutingCell, type RoutingMatrix } from '../src/api/routingMatrix.ts'
import {
  buildInputRows,
  buildOutputRows,
  candidateInputs,
  candidateOutputs,
  draftKey,
  gainText,
  inputShortName,
  inputSubtitle,
  inputTitle,
  outputIndex,
  outputShortName,
  outputTitle,
  type BuildContext
} from '../src/components/routing/connectionRows.ts'
import zhRouting from '../src/i18n/messages/routingV2.zh-CN.ts'
import enRouting from '../src/i18n/messages/routingV2.en-US.ts'

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')

const STREAM_A = 'NSP-FLP01 flow0 (5.1.2)'

function matrix(): RoutingMatrix {
  return parseRouting({
    version: 24,
    inputs: [
      { id: 's:' + STREAM_A + '/0', source: 's:239.69.69.1:5004', label: STREAM_A + ' ch0', stream_key: STREAM_A, channel_in_stream: 0 },
      { id: 's:' + STREAM_A + '/1', source: 's:239.69.69.1:5004', label: STREAM_A + ' ch1', stream_key: STREAM_A, channel_in_stream: 1 },
      { id: 's:Zidoo/0', source: 's:239.69.67.1:5004', label: 'Zidoo bridge 2ch ch0', stream_key: 'Zidoo bridge 2ch', channel_in_stream: 0 }
    ],
    outputs: ['motu:0', 'motu:1', 'motu:7'],
    cells: [
      { in_channel: 's:' + STREAM_A + '/0', out_channel: 'motu:7', gain_db: -6, connected: true },
      { in_channel: 's:' + STREAM_A + '/0', out_channel: 'motu:0', gain_db: 0, connected: true },
      { in_channel: 's:' + STREAM_A + '/1', out_channel: 'motu:1', gain_db: -12.5, connected: true },
      { in_channel: 's:Zidoo/0', out_channel: 'motu:0', gain_db: 0, connected: false }
    ]
  })
}

function context(options: {
  drafted?: string[]
  /** 草稿里被断开的格（显示值 connected:false）。 */
  disconnected?: string[]
  overrides?: Record<string, number>
} = {}): BuildContext {
  const drafted = new Set(options.drafted ?? [])
  const disconnected = new Set(options.disconnected ?? [])
  const roles = new Map<string, string>([['motu:0', 'L'], ['motu:1', 'R'], ['motu:7', 'SW-A']])
  return {
    matrix: matrix(),
    roleOf: (outputId) => roles.get(outputId) ?? null,
    streamNameOf: (streamKey) => (streamKey === null ? null : streamKey),
    shown: (inputId, outputId) => {
      const key = draftKey(inputId, outputId)
      const server = matrix().cells.find((cell) => cell.in_channel === inputId && cell.out_channel === outputId)
      const base = server === undefined ? { gain: null, connected: false } : { gain: server.gain_db, connected: server.connected }
      if (disconnected.has(key)) return { gain: base.gain, connected: false }
      if (options.overrides !== undefined && Object.prototype.hasOwnProperty.call(options.overrides, key)) {
        return { gain: options.overrides[key], connected: true }
      }
      return base
    },
    drafted: drafted
  }
}

test('按输入：每个输入一行，短名是 chN，副标题是流名，已连接数只数连着的', () => {
  const rows = buildInputRows(context())
  assert.equal(rows.length, 3, '每个输入一行（手机不再按流折叠）')
  assert.deepEqual(rows.map((row) => row.short), ['ch0', 'ch1', 'ch0'])
  assert.equal(rows[0].subtitle, STREAM_A)
  assert.equal(rows[2].subtitle, 'Zidoo bridge 2ch')
  assert.ok(rows[0].title.includes(STREAM_A), '完整名称进 title（列宽收窄后靠它核对）')
  assert.equal(rows[0].connectedCount, 2, 'ch0 连了 2 个输出')
  assert.equal(rows[1].connectedCount, 1)
  // 断开（connected:false）的 cell 不算接线，也不进列表
  assert.equal(rows[2].connectedCount, 0)
  assert.equal(rows[2].links.length, 0, '未连接的输入没有连接行')
})

test('按输入：连接按输出列号排序，增益是草稿优先的显示值', () => {
  const rows = buildInputRows(context({ overrides: { ['s:' + STREAM_A + '/0|motu:7']: -3, ['s:' + STREAM_A + '/0|motu:0']: -1 } }))
  assert.deepEqual(rows[0].links.map((link) => link.peerId), ['motu:0', 'motu:7'], '按输出列号 0 < 7 排序')
  assert.deepEqual(rows[0].links.map((link) => link.gainDb), [-1, -3], '读数取草稿值')
  assert.equal(rows[0].links[1].peerShort, '7 SW-A')
  assert.ok(rows[0].links[1].peerTitle.includes('motu:7'))
})

test('草稿里刚断开的连接仍留在列表里（带「将断开」标记），否则用户没法反悔', () => {
  const key = 's:' + STREAM_A + '/0|motu:0'
  const rows = buildInputRows(context({ drafted: [key], disconnected: [key] }))
  assert.equal(rows[0].links.length, 2, '断开草稿不让连接行消失')
  const disconnectedLink = rows[0].links.find((link) => link.peerId === 'motu:0')
  assert.ok(disconnectedLink !== undefined)
  assert.equal(disconnectedLink?.connected, false)
  assert.equal(disconnectedLink?.drafted, true)
  assert.equal(rows[0].connectedCount, 1, '已连接数不含被断开的')
  assert.equal(rows[0].draftedCount, 1, '草稿条数单列统计')
})

test('按输出是镜像视图：给出这个输出收到了哪些输入', () => {
  const rows = buildOutputRows(context())
  assert.equal(rows.length, 3)
  assert.equal(rows[0].short, '0 L')
  assert.equal(rows[1].short, '1 R')
  assert.equal(rows[2].short, '7 SW-A')
  // motu:0 收到 ch0（ch1 没连它）；Zidoo 那条是断开状态，不算
  assert.deepEqual(rows[0].links.map((link) => link.peerId), ['s:' + STREAM_A + '/0'])
  assert.equal(rows[0].links[0].peerShort, 'ch0')
  assert.equal(rows[0].connectedCount, 1)
  assert.deepEqual(rows[2].links.map((link) => link.gainDb), [-6])
})

test('候选：已连接的对端不再出现在「添加连接」里（两种视图都一样）', () => {
  const ctx = context()
  assert.deepEqual(candidateOutputs(ctx, 's:' + STREAM_A + '/0'), ['motu:1'])
  assert.deepEqual(candidateOutputs(ctx, 's:Zidoo/0'), ['motu:0', 'motu:1', 'motu:7'])
  assert.deepEqual(candidateInputs(ctx, 'motu:0'), ['s:' + STREAM_A + '/1', 's:Zidoo/0'])
  assert.deepEqual(candidateInputs(ctx, 'motu:1'), ['s:' + STREAM_A + '/0', 's:Zidoo/0'])
})

test('短名/标题/增益文本：不编数值，未连接给破折号', () => {
  const parsed = matrix()
  assert.equal(inputShortName(parsed.inputs[0]), 'ch0')
  assert.equal(inputSubtitle(parsed.inputs[0], () => null), STREAM_A, '拿不到显示名就退回流键')
  assert.ok(inputTitle(parsed.inputs[0], STREAM_A).includes(parsed.inputs[0].id), 'title 里必须有稳定 id')
  assert.equal(outputIndex('motu:7'), 7)
  assert.equal(outputIndex('nonsense'), null, '解析不出来给 null，不按下标猜')
  assert.equal(outputShortName('motu:7', 'SW-A'), '7 SW-A')
  assert.equal(outputShortName('motu:7', null), '7 -')
  assert.equal(outputTitle('motu:7', 'SW-A'), 'motu:7 · SW-A')
  assert.equal(gainText(-6, true), '-6.0 dB')
  assert.equal(gainText(-6, false), '-', '未连接不写 0 dB')
  assert.equal(gainText(-12.46, true), '-12.5 dB', '一位小数')
})

/* ------------------------------------------------ 视图结构（静态守护） */

const ROUTING_SOURCE = readFileSync(join(ROOT, 'src', 'views', 'RoutingView.vue'), 'utf8')

test('手机不用矩阵：矩阵只在非手机分支渲染，手机走列表编辑器', () => {
  const editor = readFileSync(join(ROOT, 'src', 'components', 'routing', 'RoutingMobileEditor.vue'), 'utf8')
  assert.ok(editor.includes('data-testid="routing-mobile"'), '手机列表组件必须能被 E2E 定位')
  assert.ok(ROUTING_SOURCE.includes('<RoutingMobileEditor'), '手机分支必须挂列表编辑器')
  assert.ok(ROUTING_SOURCE.includes(':rows="mobileRows"'), '手机列表必须吃连接行数据')
  assert.ok(ROUTING_SOURCE.includes('@add="openPicker"'), '新增连接必须走选择器')
  assert.ok(ROUTING_SOURCE.includes('@edit="openLinkEditor"'), '编辑已有连接必须走面板')
  // 矩阵只在桌面分支（v-else）里；手机分支（<RoutingMobileEditor .../> 那段）里不得出现矩阵表格
  const mobileStart = ROUTING_SOURCE.indexOf('<RoutingMobileEditor')
  const mobileBranch = ROUTING_SOURCE.slice(mobileStart, ROUTING_SOURCE.indexOf('ref="matrixWrap"'))
  assert.ok(mobileStart > 0, 'RoutingView 缺少手机分支')
  assert.equal(mobileBranch.includes('class="k-mx"'), false, '手机分支里不许再出现矩阵表格')
  assert.ok(ROUTING_SOURCE.includes('ref="matrixWrap"'), '桌面矩阵滚动区必须有 ref（首屏把横向滚动钉回 0）')
})

test('提交链路：手机提交按钮走统一 apply（同一套草稿/回读语义），并显示回读结果', () => {
  assert.ok(ROUTING_SOURCE.includes('data-testid="commit-apply"'), '缺少手机提交按钮')
  assert.ok(ROUTING_SOURCE.includes('data-testid="apply-receipt"'), '提交后必须能看见「已生效（回读一致）」或 daemon 原文')
  assert.ok(ROUTING_SOURCE.includes("t('routingV2.mobileSubmitOk'"), '必须显示回读一致的结论')
  // 手机提交与桌面「应用」是同一条路径（不是另起一套写请求）
  const commit = ROUTING_SOURCE.slice(ROUTING_SOURCE.indexOf('data-testid="commit-apply"'))
  assert.ok(commit.slice(0, 400).includes('applyThroughRegistry'), '手机提交必须复用统一应用链路')
})

test('i18n：手机连接编辑器的文案中英双份齐全', () => {
  const zh = zhRouting.routingV2 as Record<string, string>
  const en = enRouting.routingV2 as Record<string, string>
  const keys = [
    'mobileHint',
    'mobileViewByInput',
    'mobileViewByOutput',
    'mobileConnectedCount',
    'mobileFeedsCount',
    'mobileUnconnected',
    'mobileAddConnection',
    'mobileAddSource',
    'mobileSubmit',
    'mobilePickerTitleOutput',
    'mobilePickerTitleInput',
    'mobilePickerEmpty',
    'mobilePickerSelected',
    'mobilePickerNext',
    'mobilePickerConfirm',
    'mobilePickerBack',
    'mobilePickerClose',
    'mobileGain',
    'mobileEditTitle',
    'mobileReadback',
    'mobileReadbackDisconnected',
    'mobileSave',
    'mobileDisconnect',
    'mobileDraftTag',
    'mobilePendingDisconnect',
    'mobileSubmitOk'
  ]
  for (const key of keys) {
    assert.equal(typeof zh[key], 'string', 'zh-CN 缺少 ' + key)
    assert.equal(typeof en[key], 'string', 'en-US 缺少 ' + key)
    assert.ok(zh[key].length > 0, key + ' 的 zh-CN 是空串')
    assert.ok(en[key].length > 0, key + ' 的 en-US 是空串')
  }
  assert.ok(zh.mobileConnectedCount.includes('{count}'), '计数文案必须带 {count}')
  assert.ok(en.mobileConnectedCount.includes('{count}'))
  assert.ok(zh.mobileReadback.includes('{value}'), '回读文案必须带 {value}')
  assert.ok(en.mobileReadback.includes('{value}'))
})
