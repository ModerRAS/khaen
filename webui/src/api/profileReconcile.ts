/**
 * 「应用」成功后的对账（D-01）：强制回读 GET /api/audio-profile 与 GET /api/routing，逐字段比对。
 *
 * 为什么需要它（现场）：旧实现 prepare 完就直接生成方案 —— daemon 读的是**已提交**的 profile，
 * 于是方案永远是旧角色，「应用」永远报「回读不一致」。修好链路后仍要证明确实生效：
 * 只弹一个 toast 不算成功，必须拿回读值逐字段对。
 *
 * 比对分两类（都是纯函数，Node 单测覆盖）：
 *
 * 1. **硬差异（diffs）→ 应用算失败**，逐字段给出具体路径：
 *    - profile.outputs[dac=N].role / .enabled（daemon 回读 vs 本次写入）；
 *    - profile.device.channels；
 *    - plan.graph_id（/api/audio-profile 的 plan.graph_id vs /api/routing 的 graph_id，
 *      两者都来自 live status，同一次 commit 后必须一致）。
 *
 * 2. **软提示（notes）→ 显示给用户但不判失败**：这些差异是 daemon 侧的既有事实，不是本次写入失败：
 *    - /api/audio-profile 的 reasons.profile.model_drift：daemon 自己说「已存 profile 与
 *      model.json 分叉」，并说明 model.json 由 /api/channels 写；
 *    - 路由表（model.json 的 cells）与 profile 启用的 DAC 不一致：profile 应用**不改写**
 *      model.json（daemon audio_profile commit 只落 profile），所以这里如实提示而不是判失败；
 *    - graph_id 任一侧未上报 / cells 未上报：无法核对，如实说明（不冒充「一致」）。
 */
import type { AudioProfile } from './audioProfile.ts'
import { dacOfOutChannel, type RoutingReadback } from './routingReadback.ts'

/** 一条字段级差异（expected = 本次写入值，actual = 回读值）。 */
export interface ReconcileDiff {
  path: string
  expected: unknown
  actual: unknown
}

/** 软提示：kind 由页面映射成 i18n 文案；params 是代入值。 */
export type ReconcileNoteKind =
  | 'modelDrift'
  | 'routingDacsDiffer'
  | 'routingEmpty'
  | 'routingUnavailable'
  | 'graphIdUnknown'
  | 'profileUnavailable'

export interface ReconcileNote {
  kind: ReconcileNoteKind
  params?: Record<string, string | number>
}

export interface ReconcileResult {
  /** true = 回读与预期逐字段一致（没有硬差异）。 */
  ok: boolean
  diffs: ReconcileDiff[]
  notes: ReconcileNote[]
}

export interface ReconcileInput {
  /** 本次写入的 profile（草稿）。 */
  expected: AudioProfile
  /** GET /api/audio-profile 回读的 profile；null = 读不到（无法核对）。 */
  readback: AudioProfile | null
  /** GET /api/audio-profile 的 plan.graph_id（live status）。 */
  profilePlanGraphId?: string | null
  /** GET /api/routing 的回读；null = 请求失败（无法核对）。 */
  routing: RoutingReadback | null
  /** GET /api/audio-profile 的 reasons（daemon 自己的解释）。 */
  profileReasons?: Record<string, string>
}

function dacList(values: readonly number[]): string {
  return values.length === 0 ? '-' : values.join(', ')
}

/** 逐字段比对（纯函数）。 */
export function reconcileProfileApply(input: ReconcileInput): ReconcileResult {
  const diffs: ReconcileDiff[] = []
  const notes: ReconcileNote[] = []
  const { expected, readback } = input

  // ---- 1) profile 回读：逐 DAC 比 role/enabled + 通道数 ----
  if (readback === null) {
    notes.push({ kind: 'profileUnavailable' })
  } else {
    if (readback.device.channels !== expected.device.channels) {
      diffs.push({
        path: 'device.channels',
        expected: expected.device.channels,
        actual: readback.device.channels
      })
    }
    const readbackByDac = new Map<number, { role: string; enabled: boolean }>()
    for (const row of readback.outputs) {
      readbackByDac.set(row.dac, { role: row.role, enabled: row.enabled })
    }
    for (const row of expected.outputs) {
      const actual = readbackByDac.get(row.dac)
      if (actual === undefined) {
        diffs.push({ path: 'outputs[dac=' + String(row.dac) + '].present', expected: true, actual: false })
        continue
      }
      if (actual.role !== row.role) {
        diffs.push({
          path: 'outputs[dac=' + String(row.dac) + '].role',
          expected: row.role,
          actual: actual.role
        })
      }
      if (actual.enabled !== row.enabled) {
        diffs.push({
          path: 'outputs[dac=' + String(row.dac) + '].enabled',
          expected: row.enabled,
          actual: actual.enabled
        })
      }
    }
    for (const row of readback.outputs) {
      if (!expected.outputs.some((candidate) => candidate.dac === row.dac)) {
        diffs.push({ path: 'outputs[dac=' + String(row.dac) + '].present', expected: false, actual: true })
      }
    }
  }

  // ---- 2) routing 回读：graph_id 一致 + DAC 覆盖（软提示）----
  const routing = input.routing
  const profileGraphId = input.profilePlanGraphId ?? null
  if (routing === null) {
    notes.push({ kind: 'routingUnavailable' })
  } else {
    if (profileGraphId !== null && routing.graphId !== null) {
      if (profileGraphId !== routing.graphId) {
        diffs.push({ path: 'plan.graph_id', expected: profileGraphId, actual: routing.graphId })
      }
    } else {
      notes.push({ kind: 'graphIdUnknown' })
    }
    if (!routing.cellsReported) {
      notes.push({ kind: 'routingUnavailable' })
    } else if (routing.cells.length === 0) {
      // 空 cells 是合法空态（daemon 明确说空表不是错误）：不当作「路由被清空」。
      notes.push({ kind: 'routingEmpty' })
    } else {
      const routingDacs = new Set<number>()
      for (const cell of routing.cells) {
        if (!cell.connected) continue
        const dac = dacOfOutChannel(cell.outChannel)
        if (dac !== null) routingDacs.add(dac)
      }
      const enabledDacs = expected.outputs.filter((row) => row.enabled).map((row) => row.dac)
      const missing = enabledDacs.filter((dac) => !routingDacs.has(dac))
      const extra = [...routingDacs].filter((dac) => !enabledDacs.includes(dac)).sort((a, b) => a - b)
      if (missing.length > 0 || extra.length > 0) {
        notes.push({
          kind: 'routingDacsDiffer',
          params: { profile: dacList(enabledDacs), routing: dacList([...routingDacs].sort((a, b) => a - b)), missing: dacList(missing), extra: dacList(extra) }
        })
      }
    }
  }

  // ---- 3) daemon 自己的分叉说明（model.json vs 已存 profile）----
  const drift = input.profileReasons?.['profile.model_drift']
  if (typeof drift === 'string' && drift.length > 0) {
    notes.push({ kind: 'modelDrift', params: { reason: drift } })
  }

  return { ok: diffs.length === 0, diffs, notes }
}

/**
 * 合并两组差异（去掉完全重复的 path+expected+actual）。
 *
 * 用途：useResource 已经做过一遍整对象字段比对（覆盖 role/enabled 之外的
 * downmix/fanout/inputs 等字段），本模块的核对只补充 profile 关注字段与 routing；
 * 两组都报给用户，才叫「逐字段比对」。
 */
export function mergeReconcileDiffs(
  first: readonly ReconcileDiff[],
  second: readonly ReconcileDiff[]
): ReconcileDiff[] {
  const seen = new Set<string>()
  const merged: ReconcileDiff[] = []
  for (const diff of [...first, ...second]) {
    const key = diff.path + '|' + JSON.stringify(diff.expected) + '|' + JSON.stringify(diff.actual)
    if (seen.has(key)) {
      continue
    }
    seen.add(key)
    merged.push(diff)
  }
  return merged
}

/** 把差异渲染成「字段: 期望 → 实际」的可读串（页面 toast / 错误行用；最多 6 条）。 */
export function describeReconcileDiffs(diffs: readonly ReconcileDiff[]): string {
  return diffs
    .slice(0, 6)
    .map((diff) => diff.path + ': ' + String(diff.expected) + ' → ' + String(diff.actual))
    .join('; ')
}
