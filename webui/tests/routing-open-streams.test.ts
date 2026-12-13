import { test } from 'node:test'
import assert from 'node:assert/strict'
import {
  initialOpenStreams,
  reconcileOpenStreams,
  toggleOpenStream
} from '../src/components/routing/openStreams.ts'

/**
 * 缺陷（2026-12-13 真机）：改一个格子 → 应用成功 → load() 把展开集合重置成「只开第一个流」，
 * 用户看到「配置一下它自己就变回折叠」。这里锁住的语义：
 * 首次加载全部展开；任何后续 load() 不新增/不减少仍存在的流；只有用户操作能改折叠状态。
 */

test('首次加载：所有流默认展开', () => {
  const state = initialOpenStreams(['stream-a', 'stream-b'])
  assert.deepEqual([...state.open], ['stream-a', 'stream-b'])
  assert.deepEqual([...state.known], ['stream-a', 'stream-b'])
})

test('二次 load（改一格后的刷新）：仍存在的流展开状态完全相同（不新增、不减少）', () => {
  const first = initialOpenStreams(['stream-a', 'stream-b'])
  // 用户手动折叠 stream-a，只留 stream-b
  const afterUser = toggleOpenStream(first.open, 'stream-a')
  assert.deepEqual([...afterUser], ['stream-b'])
  // 应用成功后 load() 重跑，流集合没变
  const reloaded = reconcileOpenStreams(afterUser, first.known, ['stream-a', 'stream-b'])
  assert.deepEqual([...reloaded.open], [...afterUser])
  assert.deepEqual([...reloaded.known], [...first.known])
})

test('二次 load 不会把用户折叠的流重新打开，也不会把用户展开的流折叠', () => {
  const first = initialOpenStreams(['s1', 's2', 's3'])
  const user = new Set(['s1', 's3']) // 用户折叠了 s2
  const reloaded = reconcileOpenStreams(user, first.known, ['s1', 's2', 's3'])
  assert.deepEqual([...reloaded.open], ['s1', 's3'])
})

test('消失的流只从展开集合删掉，不整集合重置', () => {
  const first = initialOpenStreams(['s1', 's2'])
  const reloaded = reconcileOpenStreams(first.open, first.known, ['s1'])
  assert.deepEqual([...reloaded.open], ['s1'])
  // id 留在 known 里：流再回来时保持用户折叠状态，而不是被当成新流强制展开
  const back = reconcileOpenStreams(reloaded.open, reloaded.known, ['s1', 's2'])
  assert.deepEqual([...back.open], ['s1'])
})

test('新出现的流默认展开（与首次加载一致），但不会动已有的流', () => {
  const first = initialOpenStreams(['s1'])
  const reloaded = reconcileOpenStreams(first.open, first.known, ['s1', 's2'])
  assert.deepEqual([...reloaded.open], ['s1', 's2'])
})

test('用户从「全部折叠」状态刷新后仍然全部折叠', () => {
  const first = initialOpenStreams(['s1', 's2'])
  const collapsed = new Set<string>()
  const reloaded = reconcileOpenStreams(collapsed, first.known, ['s1', 's2'])
  assert.deepEqual([...reloaded.open], [])
})

test('toggleOpenStream 只切换一个 id，不改其它 id，也不改入参集合', () => {
  const base = new Set(['s1', 's2'])
  const closed = toggleOpenStream(base, 's1')
  assert.deepEqual([...closed], ['s2'])
  assert.deepEqual([...base], ['s1', 's2'])
  const reopened = toggleOpenStream(closed, 's1')
  assert.deepEqual([...reopened], ['s2', 's1'])
})
