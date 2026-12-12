/**
 * 设备与映射页（/devices）的初始值 —— 纯函数，可在 Node 单测里验证（T323）。
 *
 * 纪律（2026-12-12 真机缺陷）：用户没点预设时，页面必须显示 **daemon 真值**
 * （GET /api/audio-profile 的 profile：已存或模型派生）。不许用前端 createDefaultProfile()
 * 的 2.0 默认布局，也不许预置任何布局预设 —— 否则会出现「下拉框已选 5.1.4（含中置），
 * 但同一行 daemon 回读是未分配」的自相矛盾。daemon 没有真值时显示空/未知，不填假值。
 */
import type { AudioProfile, AudioProfileSnapshot, SpeakerRole } from '@/api/audioProfile'

/** 表格一行（DAC → 角色）。 */
export interface ProfileRow {
  dac: number
  channel: string
  enabled: boolean
  role: SpeakerRole
}

/** 草稿状态：用户点过预设或改过角色才算「动过」。 */
export interface DraftState {
  draft: AudioProfile | null
  presetId: string | null
  touched: boolean
}

/** 角色变更（旧值取 daemon 真值）。 */
export interface RoleChange {
  key: string
  dac: number
  from: SpeakerRole
  to: SpeakerRole
}

/** daemon 真值：快照里带 profile 才算；null = 没有真值（页面显示未知，不填默认）。 */
export function daemonProfile(snapshot: AudioProfileSnapshot | null): AudioProfile | null {
  return snapshot?.profile ?? null
}

/** 首帧草稿：空。不预置预设、不复制前端默认布局（用户没点就什么都不改）。 */
export function emptyDraftState(): DraftState {
  return { draft: null, presetId: null, touched: false }
}

/** 表格行：用户草稿优先，否则 daemon 真值；两者都没有 = 空表（不拿前端默认值填）。 */
export function profileRowsOf(draft: AudioProfile | null, base: AudioProfile | null): ProfileRow[] {
  const profile = draft ?? base
  if (profile === null) return []
  return [...profile.outputs]
    .sort((left, right) => left.dac - right.dac)
    .map((output) => ({
      dac: output.dac,
      channel: String(output.dac + 1),
      enabled: output.enabled,
      role: output.role as SpeakerRole
    }))
}

/**
 * 恢复用户自己存在 localStorage 的草稿（只有用户真改过才会写）。
 * 只覆盖角色/启用状态，其余字段取 daemon 真值；没有真值 / 坏数据 -> null（保持空草稿）。
 */
export function restoreStoredDraft(base: AudioProfile | null, parsed: unknown): DraftState | null {
  if (base === null || !Array.isArray(parsed) || parsed.length === 0) return null
  const outputs = base.outputs.map((output) => ({ ...output }))
  const next: AudioProfile = { ...base, outputs }
  let touched = false
  for (const item of parsed) {
    if (!Array.isArray(item) || item.length < 2) continue
    const [dac, role, enabled] = item as [unknown, unknown, unknown]
    if (typeof dac !== 'number' || typeof role !== 'string') continue
    const target = outputs.find((output) => output.dac === dac)
    if (target === undefined) continue
    target.role = role as SpeakerRole
    target.enabled = enabled === true
    touched = true
  }
  return touched ? { draft: next, presetId: null, touched: true } : null
}

/** 变更清单：只列草稿与 daemon 真值不同的通道（旧值来自 daemon）。 */
export function roleChanges(base: AudioProfile | null, draft: AudioProfile | null): RoleChange[] {
  if (base === null || draft === null) return []
  const items: RoleChange[] = []
  for (const output of draft.outputs) {
    const before = base.outputs.find((item) => item.dac === output.dac)
    if (before === undefined) continue
    if (before.role === output.role && before.enabled === output.enabled) continue
    items.push({
      key: String(output.dac),
      dac: output.dac,
      from: before.role as SpeakerRole,
      to: output.role as SpeakerRole
    })
  }
  return items
}
