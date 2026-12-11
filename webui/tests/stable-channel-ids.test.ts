/**
 * 稳定通道身份（T318 前端接线）单测。
 *
 * 覆盖四条硬要求：
 * 1. 矩阵行 key 只用稳定 id（改流宽后 cell 仍指向同一 id，不是下标/槽位）；
 * 2. 孤儿 cell 保留可见、按 id 归组，且**绝不**被接到同 slot 的其它输入；
 * 3. AES67 输入页槽位只读显示只取后端 input_streams[].slots（拿不到就显示未知，不编造）；
 * 4. 改通道数（变宽/变窄）先确认，确认文案区分「新增 N 个输入」与「移除 N 个、接线标记孤儿保留」。
 */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import {
  busSlotUsage,
  classifyChannelResize,
  formatSlotRanges,
  reportedStreamSlots,
  type Aes67InputStream
} from '../src/api/aes67.ts'
import {
  inputChannelIndex,
  inputKey,
  inputStreamKey,
  orphanCells,
  orphanConnectedCells,
  orphanInputRows,
  parseRouting,
  parseStableInputId,
  slotOf
} from '../src/api/routingMatrix.ts'
import zhAes67 from '../src/i18n/messages/aes67.zh-CN.ts'
import enAes67 from '../src/i18n/messages/aes67.en-US.ts'
import zhRouting from '../src/i18n/messages/routingV2.zh-CN.ts'
import enRouting from '../src/i18n/messages/routingV2.en-US.ts'

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')

function read(relativePath: string): string {
  return readFileSync(join(ROOT, relativePath), 'utf8')
}

function flatten(value: unknown, prefix = ''): Map<string, string> {
  const entries = new Map<string, string>()
  if (typeof value !== 'object' || value === null) return entries
  for (const [key, entry] of Object.entries(value as Record<string, unknown>)) {
    const full = prefix === '' ? key : prefix + '.' + key
    if (typeof entry === 'string') entries.set(full, entry)
    else if (typeof entry === 'object' && entry !== null) {
      for (const [childKey, childValue] of flatten(entry, full)) entries.set(childKey, childValue)
    }
  }
  return entries
}

/** 稳定 id 形状：`s:<stream_key>/<ch>`。 */
const STREAM_A = '239.69.16.150:5004'
const STREAM_B = '239.69.16.151:5004'
const idA = (channel: number): string => 's:' + STREAM_A + '/' + String(channel)
const idB = (channel: number): string => 's:' + STREAM_B + '/' + String(channel)

function input(id: string, streamKey: string, channel: number, slot: number | null, extra: Record<string, unknown> = {}) {
  return {
    id,
    source: streamKey + ':' + String(channel),
    label: id,
    stream_key: streamKey,
    channel_in_stream: channel,
    slot,
    ...extra
  }
}

/* ------------------------------------------------------- 1) 稳定 id 作 key */

test('稳定 id 作 key：前面流变宽后，后面流的接线仍指向同一 id（不是下标/slot）', () => {
  const narrow = parseRouting({
    version: 3,
    inputs: [
      input(idA(0), STREAM_A, 0, 0),
      input(idA(1), STREAM_A, 1, 1),
      input(idB(0), STREAM_B, 0, 2)
    ],
    outputs: ['motu:0', 'motu:1', 'motu:2'],
    cells: [
      { in_channel: idB(0), out_channel: 'motu:2', gain_db: -3, connected: true },
      { in_channel: idA(1), out_channel: 'motu:1', gain_db: 0, connected: true }
    ]
  })
  // 流 A 从 2ch 变宽到 3ch：B/0 的槽位 2→3、数组下标 2→3 都变了
  const widened = parseRouting({
    version: 4,
    inputs: [
      input(idA(0), STREAM_A, 0, 0),
      input(idA(1), STREAM_A, 1, 1),
      input(idA(2), STREAM_A, 2, 2),
      input(idB(0), STREAM_B, 0, 3)
    ],
    outputs: ['motu:0', 'motu:1', 'motu:2'],
    cells: [
      { in_channel: idB(0), out_channel: 'motu:2', gain_db: -3, connected: true },
      { in_channel: idA(1), out_channel: 'motu:1', gain_db: 0, connected: true }
    ]
  })

  const findIn = (matrix: typeof narrow, cellId: string) =>
    matrix.inputs.find((item) => inputKey(item) === cellId)
  const beforeB = findIn(narrow, idB(0))
  const afterB = findIn(widened, idB(0))
  assert.ok(beforeB !== undefined && afterB !== undefined, 'cell 的 in_channel 必须仍能按 id 找到输入')
  assert.equal(inputKey(afterB), idB(0), 'cell 的 key 是稳定 id，改流宽不改变它')
  assert.equal(inputStreamKey(afterB), STREAM_B)
  assert.equal(inputChannelIndex(afterB), 0)
  // 下标确实变了：这正是不能用下标当 key 的原因
  assert.equal(narrow.inputs.indexOf(beforeB), 2)
  assert.equal(widened.inputs.indexOf(afterB), 3)

  const view = read('src/views/RoutingView.vue')
  assert.ok(view.includes(':key="input.id"'), '输入行 key 必须是稳定 id')
  assert.ok(!view.includes(':key="index"'), '禁止用数组下标当 key')
  assert.ok(!view.includes(':key="input.slot"'), '禁止用 slot 当 key')
})

/* --------------------------------------------------------- 2) 孤儿输入 */

test('孤儿 cell 保留可见、按 id 归组，且不会被同 slot 的其它输入接走', () => {
  // 现状：A 从 3ch 变窄到 2ch；C/0 占用了 A/2 原来的 slot 2。
  const matrix = parseRouting({
    version: 5,
    inputs: [
      input(idA(0), STREAM_A, 0, 0),
      input(idA(1), STREAM_A, 1, 1),
      input('s:' + STREAM_B + '/0', STREAM_B, 0, 2)
    ],
    outputs: ['motu:0', 'motu:1', 'motu:2'],
    cells: [
      // 已有接线：正常连接
      { in_channel: idA(0), out_channel: 'motu:0', gain_db: 0, connected: true },
      // 孤儿接线：A/2 已不存在，接线保留（后端 T318 标 orphaned + slot:null）
      { in_channel: idA(2), out_channel: 'motu:2', gain_db: -6, connected: true, orphaned: true, slot: null }
    ]
  })

  assert.ok(!matrix.inputs.some((item) => item.id === idA(2)), '孤儿输入已不在 inputs[] 里')
  const rows = orphanInputRows(matrix)
  assert.equal(rows.length, 1, '孤儿 cell 必须保留为一条可显示的输入行')
  assert.equal(rows[0].id, idA(2), '孤儿行按稳定 id 归组')
  assert.equal(rows[0].streamKey, STREAM_A)
  assert.equal(rows[0].channel, 2)
  assert.equal(rows[0].cells.length, 1)
  assert.equal(rows[0].cells[0].out_channel, 'motu:2')

  // 关键：同 slot 的其它输入不会被当成它
  const sameSlot = matrix.inputs.filter((item) => slotOf(item) === 2)
  assert.deepEqual(sameSlot.map((item) => item.id), ['s:' + STREAM_B + '/0'])
  assert.ok(rows[0].id !== sameSlot[0].id, '孤儿不能被接到同 slot 的其它输入')
  assert.equal(orphanCells(matrix).length, 1)
  assert.equal(orphanConnectedCells(matrix).length, 1, '仍连接的孤儿线才算「接线」')

  // 断开之后：cell 仍可见（保留），但不再计入「接线」条数
  const disconnected = parseRouting({
    version: 6,
    inputs: matrix.inputs.map((item) => ({ ...item })),
    outputs: matrix.outputs,
    cells: [{ in_channel: idA(2), out_channel: 'motu:2', gain_db: -6, connected: false, orphaned: true, slot: null }]
  })
  assert.equal(orphanInputRows(disconnected).length, 1, '断开后孤儿 cell 仍保留可见')
  assert.equal(orphanConnectedCells(disconnected).length, 0)

  // 老 daemon（没有 orphaned/slot 字段）：按「id 不在 inputs[]」同样能判出孤儿
  const legacy = parseRouting({
    version: 7,
    inputs: matrix.inputs.map((item) => ({ id: item.id, source: item.source, label: item.label })),
    outputs: matrix.outputs,
    cells: [{ in_channel: idA(2), out_channel: 'motu:2', gain_db: -6, connected: true }]
  })
  assert.equal(orphanInputRows(legacy).length, 1, '字段缺失时仍按 id 判孤儿（特性检测）')
  assert.equal(Object.prototype.hasOwnProperty.call(legacy.cells[0], 'orphaned'), false, '缺键不补假字段')

  const view = read('src/views/RoutingView.vue')
  assert.ok(view.includes("t('routingV2.orphanSummary'"), '顶部必须有一条孤儿汇总')
  assert.ok(view.includes("t('routingV2.orphanClearCell'"), '孤儿 cell 必须提供「清除该接线」')
  assert.ok(view.includes('orphanOnly'), '汇总必须可点击过滤到孤儿')
  assert.ok(view.includes('clearAllOrphans'), '必须提供批量清除')
  assert.ok(view.includes('ElMessageBox.confirm'), '批量清除必须二次确认')
})

/* ------------------------------------------------------ 3) 槽位只读渲染 */

test('槽位只读：区间文本/总线占用只来自后端 input_streams[].slots，拿不到给未知', () => {
  assert.equal(formatSlotRanges([0, 1]), '0–1')
  assert.equal(formatSlotRanges([1, 0, 2, 5, 6]), '0–2, 5–6')
  assert.equal(formatSlotRanges([3]), '3')
  assert.equal(formatSlotRanges([]), '')

  const usage = busSlotUsage(22, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9])
  assert.ok(usage !== null)
  assert.equal(formatSlotRanges(usage.used), '0–9')
  assert.equal(formatSlotRanges(usage.free), '10–21')
  assert.equal(busSlotUsage(null, [0, 1]), null, '总线宽度未知时不算占用（不假定 22）')

  const reported: Aes67InputStream[] = [{ slots: [0, 1] }, { slots: null }]
  assert.deepEqual(reportedStreamSlots(reported, 0, 2), [0, 1])
  assert.equal(reportedStreamSlots(reported, 1, 8), null, '后端起报为 null 时如实未知')
  assert.equal(reportedStreamSlots(reported, 5, 2), null, '没上报的流给 null，不按流顺序推算')
  assert.equal(reportedStreamSlots([{ slots: [0, 1] }], 0, 3), null, '草稿改了宽度、后端 slots 对不上时给 null')

  const view = read('src/views/Aes67View.vue')
  assert.ok(view.includes('reportedStreamSlots'), '槽位必须取自后端 input_streams[].slots')
  assert.ok(!view.includes('autoConcatSlots'), '禁止按流顺序拼接推算槽位（不编造）')
  assert.ok(view.includes("t('aes67Page.slotUnknown')"), '拿不到时要显示「未知（后端未上报）」')
  assert.ok(view.includes("t('aes67Page.slotUsed'"), '只读结果要显示「占 0–1」')
  assert.ok(view.includes('busSlotUsage(busWidth.value, usedSlotList.value)'), '总线总览由已用槽位算')
  assert.ok(view.includes("v-if=\"busUsageText !== null\""), '拿不到数据时总线总览整行不显示')
})

/* ---------------------------------------------------- 4) 变窄确认框逻辑 */

test('改通道数先确认：变宽说「新增 N 个、接线不变」，变窄说「移除 N 个、孤儿保留」', () => {
  const widen = classifyChannelResize(2, 5)
  assert.equal(widen.kind, 'widen')
  assert.equal(widen.added, 3)
  assert.equal(widen.removed, 0)
  assert.equal(widen.delta, 3)

  const narrow = classifyChannelResize(8, 5)
  assert.equal(narrow.kind, 'narrow')
  assert.equal(narrow.removed, 3)
  assert.equal(narrow.added, 0)
  assert.equal(narrow.delta, 3)

  assert.equal(classifyChannelResize(8, 8).kind, 'same')
  assert.equal(classifyChannelResize(8, 8).delta, 0)

  const view = read('src/views/Aes67View.vue')
  const confirmAt = view.indexOf('ElMessageBox.confirm(message')
  const commitAt = view.indexOf('stream.channels = next')
  assert.ok(confirmAt > 0, '改通道数必须弹确认框')
  assert.ok(commitAt > confirmAt, '必须先确认、确认后才修改草稿')
  assert.ok(view.includes('channelsFieldKey.value += 1'), '取消后必须把输入框恢复原值（不改草稿）')
  assert.ok(view.includes("t('aes67Page.confirmChannelsWiden', { count: resize.added })"))
  assert.ok(view.includes("t('aes67Page.confirmChannelsNarrow', { count: resize.removed })"))

  const zh = flatten(zhAes67)
  const en = flatten(enAes67)
  assert.ok(zh.get('aes67Page.confirmChannelsWiden')?.includes('已有接线不变'))
  assert.ok(zh.get('aes67Page.confirmChannelsNarrow')?.includes('孤儿'))
  assert.ok(zh.get('aes67Page.confirmChannelsNarrow')?.includes('保留'))
  assert.ok(en.get('aes67Page.confirmChannelsWiden')?.toLowerCase().includes('unchanged'))
  assert.ok(en.get('aes67Page.confirmChannelsNarrow')?.toLowerCase().includes('orphan'))
})

/* ------------------------------------------- 5) i18n 双语键集与占位符对等 */

test('新增文案中英成对：键集一致、占位符一致、无空串', () => {
  for (const [zhShard, enShard, namespace] of [
    [zhAes67, enAes67, 'aes67Page.'],
    [zhRouting, enRouting, 'routingV2.']
  ] as const) {
    const zh = flatten(zhShard)
    const en = flatten(enShard)
    assert.deepEqual([...en.keys()].sort(), [...zh.keys()].sort(), namespace + ' 中英键集必须一致')
    for (const [key, value] of zh) {
      assert.ok(key.startsWith(namespace), '分片键必须在 ' + namespace + ' 命名空间内：' + key)
      assert.ok(value.trim().length > 0, 'zh-CN 空文案：' + key)
      assert.ok((en.get(key) ?? '').trim().length > 0, 'en-US 空文案：' + key)
      const placeholders = (text: string): string[] =>
        [...text.matchAll(/\{(\w+)\}/g)].map((match) => match[1]).sort()
      assert.deepEqual(placeholders(en.get(key) ?? ''), placeholders(value), '占位符不一致：' + key)
    }
  }
  const zh = flatten(zhRouting)
  const en = flatten(enRouting)
  assert.ok(zh.get('routingV2.orphanSummary')?.includes('{count}'))
  assert.ok(en.get('routingV2.orphanSummary')?.includes('{count}'))
  assert.ok(zh.get('routingV2.orphanClearConfirm')?.includes('同槽位'), '批量清除说明不能重接同槽位输入')
  assert.ok(en.get('routingV2.orphanClearConfirm')?.toLowerCase().includes('slot'))
})
/* ---------------------------------------- 6) 默认部署可用：仅保存（不重启） */

test('默认部署也能落盘：仅保存按钮不受 apply.allowed 限制，应用按钮受限时写明原因', () => {
  const view = read('src/views/Aes67View.vue')
  assert.ok(view.includes('@click="save(false)"'), '必须有「仅保存（不重启）」按钮调用 save(false)')
  assert.ok(view.includes('@click="save(true)"'), '应用按钮仍然调用 save(true)')
  // 两个禁用条件分开：saveOnlyBlocked 不看 apply.allowed，applyBlocked 看
  const saveOnly = view.slice(view.indexOf('const saveOnlyBlocked'), view.indexOf('const applyBlocked'))
  assert.ok(!saveOnly.includes('applyAllowed'), '仅保存不能被 apply.allowed 禁用（默认部署下也要能落盘）')
  const applyBlocked = view.slice(view.indexOf('const applyBlocked'), view.indexOf('const applyDisabledReason'))
  assert.ok(applyBlocked.includes('applyAllowed'), '应用按钮必须受 apply.allowed 限制')
  // 受限时按钮旁写 daemon 的原始 reason
  assert.ok(view.includes("t('aes67Page.applyDisabledReason'"), '应用受限时必须显示原因文案')
  assert.ok(view.includes('snapshot.value?.apply.reason'), '原因必须来自 daemon 的 apply.reason')
  // 仅保存成功后回读对账（sha256）并提示「尚未应用」
  assert.ok(view.includes('readback.sha256 !== result.sha256'), '保存后必须回读 sha256 对账')
  assert.ok(view.includes("t('aes67Page.savedNotApplied')"))

  const zh = flatten(zhAes67)
  const en = flatten(enAes67)
  for (const key of ['aes67Page.saveOnly', 'aes67Page.applyDisabledReason', 'aes67Page.applyDisabledReasonUnknown', 'aes67Page.readbackMismatch']) {
    assert.ok((zh.get(key) ?? '').length > 0, 'zh-CN 缺少 ' + key)
    assert.ok((en.get(key) ?? '').length > 0, 'en-US 缺少 ' + key)
  }
  assert.ok(zh.get('aes67Page.savedNotApplied')?.includes('尚未应用'))
  assert.ok(en.get('aes67Page.savedNotApplied')?.toLowerCase().includes('not applied'))
})

/* ------------ 7) 稳定 id 分隔符：斜杠是规范形式，冒号（0.2.3 之前）仅兼容 ------------ */

test('稳定 id 只认斜杠为规范形式；冒号是 0.2.3 之前的旧形式，仅为兼容解析', () => {
  // 规范形式 `s:<stream_key>/<ch>`：stream_key 自身含冒号也切得开（从右侧切一次）。
  assert.deepEqual(parseStableInputId('s:' + STREAM_A + '/2'), { streamKey: STREAM_A, channel: 2 })
  assert.deepEqual(parseStableInputId('s:bus/0'), { streamKey: 'bus', channel: 0 })
  // 旧形式（0.2.3 之前的冒号分隔）仅为兼容保留：不能把旧 daemon 的接线当成孤儿。
  assert.deepEqual(parseStableInputId('s:' + STREAM_A + ':2'), { streamKey: STREAM_A, channel: 2 })
  assert.deepEqual(parseStableInputId('s:bus:0'), { streamKey: 'bus', channel: 0 })
  // 不是稳定 id / 通道号解析不出来：不猜（调用方退回旧字段）。
  assert.equal(parseStableInputId('c0'), null)
  assert.equal(parseStableInputId('bus:0'), null)
  assert.equal(parseStableInputId('s:'), null)
  assert.deepEqual(parseStableInputId('s:bus'), { streamKey: 'bus', channel: null })
  assert.deepEqual(parseStableInputId('s:bus/x'), { streamKey: 'bus', channel: null })
  assert.deepEqual(parseStableInputId('s:bus:x'), { streamKey: 'bus:x', channel: null })
})

test('旧 daemon 回显冒号形态时流键/通道号仍可派生（格式退化不失明）', () => {
  const legacy0 = 's:' + STREAM_A + ':0'
  const legacy1 = 's:' + STREAM_A + ':1'
  const matrix = parseRouting({
    version: 2,
    inputs: [
      { id: legacy0, source: STREAM_A + ':0', label: 'A0', stream_key: null, channel_in_stream: null, slot: 0 },
      { id: legacy1, source: STREAM_A + ':1', label: 'A1', stream_key: null, channel_in_stream: null, slot: 1 }
    ],
    outputs: ['motu:0', 'motu:1'],
    cells: [
      { in_channel: legacy0, out_channel: 'motu:0', gain_db: 0, connected: true },
      { in_channel: 's:' + STREAM_A + ':9', out_channel: 'motu:1', gain_db: -3, connected: true }
    ]
  })
  assert.equal(inputStreamKey(matrix.inputs[0]), STREAM_A)
  assert.equal(inputChannelIndex(matrix.inputs[0]), 0)
  assert.equal(inputChannelIndex(matrix.inputs[1]), 1)
  assert.equal(orphanCells(matrix).length, 1, '只有不在 inputs[] 里的那条是孤儿')
  const rows = orphanInputRows(matrix)
  assert.equal(rows[0].streamKey, STREAM_A, '孤儿行也按同一规则派生流键')
  assert.equal(rows[0].channel, 9, '孤儿行也按同一规则派生通道号')
})
