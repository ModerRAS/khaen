import { test } from 'node:test'
import assert from 'node:assert/strict'
import {
  GROUP_STORAGE_PREFIX,
  groupStorageKey,
  initialOpenGroups,
  isGroupOpen,
  parseStoredGroups,
  reconcileOpenGroups,
  serializeOpenGroups,
  toggleOpenGroup
} from '../src/components/layout/collapsedGroups.ts'

/**
 * 手机端分组折叠的语义单测（task-30，2026-12-13）。
 *
 * 缺陷背景：/devices 与 /attrs 在 412 宽下 3100–4500px 高（用户口径「移动端要短」不达标）。
 * 折叠本身在 MobileGroup.vue 里渲染，但「哪些组该展开」必须是可测的纯函数：
 * 否则最容易坏的两件事——刷新后把用户收起的组重新撑开、后端多一组就把页面撑长——只能靠人眼发现。
 */

const DEVICES = ['input', 'output', 'mapping']
const ATTRS = ['table', 'speaker', 'notes']

test('首次加载（openFirst）：只展开第一组，绝不全部展开', () => {
  const state = initialOpenGroups(DEVICES)
  assert.deepEqual([...state.open], ['input'])
  assert.deepEqual([...state.known], DEVICES)
})

test('首次加载（全部收起策略）：open 为空，但 known 仍是全部组', () => {
  const state = initialOpenGroups(ATTRS, false)
  assert.deepEqual([...state.open], [])
  assert.deepEqual([...state.known], ATTRS)
})

test('首次加载：空组列表不产生任何展开项（页面没有分组时不能凭空造一个）', () => {
  assert.deepEqual([...initialOpenGroups([]).open], [])
  assert.deepEqual([...initialOpenGroups([], false).known], [])
})

test('storage：没有记录 / 空串 / 坏 JSON / 不是数组 → 一律 null（回退首次加载策略）', () => {
  assert.equal(parseStoredGroups(null, DEVICES), null)
  assert.equal(parseStoredGroups('   ', DEVICES), null)
  assert.equal(parseStoredGroups('{oops', DEVICES), null)
  assert.equal(parseStoredGroups('{"open":["input"]}', DEVICES), null)
})

test('storage：「用户全折叠」与「没有记录」必须区分开（[] !== null）', () => {
  const collapsed = parseStoredGroups('[]', DEVICES)
  assert.notEqual(collapsed, null)
  assert.deepEqual([...collapsed!.open], [])
  // 用户全折叠后刷新：仍然是全折叠，不能被首次加载策略重新撑开
  const reloaded = parseStoredGroups(serializeOpenGroups(collapsed!.open), DEVICES)
  assert.deepEqual([...reloaded!.open], [])
})

test('storage：序列化 → 解析 往返一致，且同一集合序列化结果稳定（排序）', () => {
  const open = new Set(['mapping', 'input'])
  const raw = serializeOpenGroups(open)
  assert.equal(raw, serializeOpenGroups(new Set(['input', 'mapping'])))
  const parsed = parseStoredGroups(raw, DEVICES)
  assert.deepEqual([...parsed!.open].sort(), ['input', 'mapping'])
})

test('storage：丢弃未知 id（旧版本遗留的组名）与非字符串项', () => {
  const parsed = parseStoredGroups(JSON.stringify(['input', 'ghost', 42, null]), DEVICES)
  assert.deepEqual([...parsed!.open], ['input'])
})

test('刷新：已存在的组原样沿用用户选择（不新增、不减少）', () => {
  const first = initialOpenGroups(DEVICES)
  const userCollapsedInput = toggleOpenGroup(first.open, 'input') // 用户把第一组也收起来了
  assert.deepEqual([...userCollapsedInput], [])
  const userOpenedMapping = toggleOpenGroup(userCollapsedInput, 'mapping')
  const reloaded = reconcileOpenGroups(userOpenedMapping, first.known, DEVICES)
  assert.deepEqual([...reloaded.open], ['mapping'])
  assert.deepEqual([...reloaded.known], DEVICES)
})

test('刷新：新出现的组默认收起（后端多给一组不会把手机页面撑长）', () => {
  const first = initialOpenGroups(['input'].concat([]))
  const reloaded = reconcileOpenGroups(first.open, first.known, ['input', 'output', 'mapping'])
  assert.deepEqual([...reloaded.open], ['input'])
  // 新组已经进 known：下次刷新它就是「已知组」了
  assert.deepEqual([...reloaded.known], DEVICES)
})

test('刷新：消失的组从展开集合删掉但留在 known，回来时仍按用户当时的选择（收起）', () => {
  const first = initialOpenGroups(DEVICES)
  const user = toggleOpenGroup(first.open, 'input') // 全收起
  const shrunk = reconcileOpenGroups(user, first.known, ['input', 'output'])
  assert.deepEqual([...shrunk.open], [])
  const back = reconcileOpenGroups(shrunk.open, shrunk.known, DEVICES)
  // 'mapping' 从未被用户展开过：回来时默认收起，而不是被当成新组打开
  assert.deepEqual([...back.open], [])
})

test('toggle 只切换一个 id，不改入参集合，且可逆', () => {
  const base = new Set(['input'])
  const opened = toggleOpenGroup(base, 'mapping')
  assert.deepEqual([...opened], ['input', 'mapping'])
  assert.deepEqual([...base], ['input'])
  const closed = toggleOpenGroup(opened, 'input')
  assert.deepEqual([...closed], ['mapping'])
})

test('isGroupOpen：纯查询，不改变集合', () => {
  const open = new Set(['speaker'])
  assert.equal(isGroupOpen(open, 'speaker'), true)
  assert.equal(isGroupOpen(open, 'table'), false)
  assert.deepEqual([...open], ['speaker'])
})

test('存储键：带 schema 版本前缀，按页面隔离（devices / attrs 互不影响）', () => {
  assert.ok(groupStorageKey('devices').startsWith(GROUP_STORAGE_PREFIX))
  assert.notEqual(groupStorageKey('devices'), groupStorageKey('attrs'))
  assert.equal(groupStorageKey('devices'), GROUP_STORAGE_PREFIX + 'devices')
})
