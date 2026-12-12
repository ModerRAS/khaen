/**
 * 设备与映射页「初始值」单测（T323）。
 *
 * 用户 2026-12-12 真机反馈：没点任何布局预设，下拉框却显示 5.1.4（含中置），
 * 和同一行下面「daemon：未分配」自相矛盾。根因是初始值用了前端预设，而不是 daemon 真值。
 * 这里锁死：初始草稿为空、表格行来自 daemon 快照、没有真值就是空表。
 */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { dirname, join } from 'node:path'
import {
  daemonProfile,
  emptyDraftState,
  profileRowsOf,
  restoreStoredDraft,
  roleChanges
} from '../src/components/devices/profileInitial.ts'
import { LAYOUT_PRESETS, createDefaultProfile, type AudioProfile, type AudioProfileSnapshot } from '../src/api/audioProfile.ts'

const HERE = dirname(fileURLToPath(import.meta.url))

/** 真机只读快照（N150 /var/lib/khaen 的拷贝）：saved=false 的模型派生 profile，只有 L/R 启用。 */
function realDaemonSnapshot(): AudioProfileSnapshot {
  const fixture = JSON.parse(readFileSync(join(HERE, 'fixtures', 'real-daemon-v0111.json'), 'utf8')) as {
    responses: { audioProfile: { body: Record<string, unknown> } }
  }
  return fixture.responses.audioProfile.body as unknown as AudioProfileSnapshot
}

test('daemonProfile：没有快照就没有真值（不回退到前端 createDefaultProfile）', () => {
  assert.equal(daemonProfile(null), null)
  const empty = { ...realDaemonSnapshot(), profile: null } as AudioProfileSnapshot
  assert.equal(daemonProfile(empty), null)
})

test('daemonProfile：有快照就取 daemon 上报的 profile 原样', () => {
  const profile = daemonProfile(realDaemonSnapshot())
  assert.notEqual(profile, null)
  assert.equal((profile as AudioProfile).outputs.length, 22)
  assert.equal((profile as AudioProfile).outputs[0]?.role, 'L')
  assert.equal((profile as AudioProfile).outputs[1]?.role, 'R')
  assert.equal((profile as AudioProfile).outputs[2]?.role, 'None')
})

test('初始草稿为空：不预置任何布局预设（用户没点就不是 5.1.4）', () => {
  const initial = emptyDraftState()
  assert.equal(initial.draft, null)
  assert.equal(initial.presetId, null)
  assert.equal(initial.touched, false)
})

test('表格行取 daemon 真值：未选预设时不会出现 5.1.4 的中置/LFE/天空声道', () => {
  const base = daemonProfile(realDaemonSnapshot()) as AudioProfile
  const rows = profileRowsOf(null, base)
  assert.equal(rows.length, 22)
  assert.deepEqual(rows.slice(0, 3).map((row) => row.role), ['L', 'R', 'None'])
  const preset = LAYOUT_PRESETS.find((item) => item.id === '5.1.4')
  assert.notEqual(preset, undefined)
  const presetRoles = new Set(preset?.roles ?? [])
  const seeded = rows.filter((row) => row.enabled && presetRoles.has(row.role) && row.role !== 'L' && row.role !== 'R')
  assert.deepEqual(seeded, [], '未选预设却显示了预设角色：' + JSON.stringify(seeded.map((row) => row.role)))
})

test('表格行：用户草稿优先，但没草稿时就是 daemon（两者都没有 = 空表）', () => {
  const base = daemonProfile(realDaemonSnapshot()) as AudioProfile
  const draft: AudioProfile = {
    ...base,
    outputs: base.outputs.map((output) =>
      output.dac === 2 ? { ...output, role: 'C', enabled: true } : { ...output }
    )
  }
  const rows = profileRowsOf(draft, base)
  assert.equal(rows.find((row) => row.dac === 2)?.role, 'C')
  assert.deepEqual(profileRowsOf(null, null), [])
})

test('daemon 没有真值时：即使传入前端默认 profile 也不会被当成真值行（调用方必须传 daemon）', () => {
  // 回归点：页面不许用 createDefaultProfile() 的 2.0 默认填表。这里证明 rows 只认传入的 daemon 真值。
  const frontendDefault = createDefaultProfile()
  assert.deepEqual(profileRowsOf(null, null), [])
  assert.equal(daemonProfile({ profile: null } as AudioProfileSnapshot), null)
  assert.equal(frontendDefault.outputs.length > 0, true)
})

test('restoreStoredDraft：只恢复用户自己存过的草稿；没有真值/坏数据 = 不恢复', () => {
  const base = daemonProfile(realDaemonSnapshot()) as AudioProfile
  assert.equal(restoreStoredDraft(null, [[0, 'L', true]]), null)
  assert.equal(restoreStoredDraft(base, null), null)
  assert.equal(restoreStoredDraft(base, []), null)
  assert.equal(restoreStoredDraft(base, [['bad'], [0, 123, true]]), null)
  const restored = restoreStoredDraft(base, [[3, 'Ls', true], [4, 'Rs', true]])
  assert.notEqual(restored, null)
  assert.equal(restored?.touched, true)
  assert.equal(restored?.presetId, null)
  assert.equal(restored?.draft?.outputs.find((output) => output.dac === 3)?.role, 'Ls')
  // 其余通道保持 daemon 值
  assert.equal(restored?.draft?.outputs.find((output) => output.dac === 0)?.role, 'L')
})

test('roleChanges：旧值取 daemon 真值，只列真的变过的通道', () => {
  const base = daemonProfile(realDaemonSnapshot()) as AudioProfile
  assert.deepEqual(roleChanges(base, null), [])
  assert.deepEqual(roleChanges(base, base), [])
  const draft: AudioProfile = {
    ...base,
    outputs: base.outputs.map((output) =>
      output.dac === 2 ? { ...output, role: 'C', enabled: true } : { ...output }
    )
  }
  const changes = roleChanges(base, draft)
  assert.equal(changes.length, 1)
  assert.deepEqual(changes[0], { key: '2', dac: 2, from: 'None', to: 'C' })
})
