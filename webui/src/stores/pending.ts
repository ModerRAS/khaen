/**
 * 跨页「未应用的改动」登记处（OpenWrt 式批量提交，P2 必做）。
 *
 * 规则（lead 2026-12-10 定死）：
 * - **任何写操作都不许逐格提交**：编辑只落本地草稿，统一由顶栏「应用全部」串行下发；
 * - khaen 的两阶段没有「保存但未生效」这一档（commit 同时生效+落盘），所以文案只有
 *   「应用（立即生效）」/「放弃」，不出现「保存」；
 * - 放弃全部时，若某页已经 prepare 过（拿到 engine_token 未 commit），必须 abort 释放。
 *
 * 每页向这里登记一个 layer：{ key, group, entries, apply, discard }。
 * 页面主按钮也走 applyPendingLayer(key)：和右下角面板共用同一条 commit 路径；
 * 成功后该层从「待提交」移到「已生效记录」（带时间），角标立刻清零。
 * - entries 是给人看的：位置 · 旧值 → 新值；
 * - apply 是真正写设备那一步（页内已有的 prepare→commit 逻辑），失败要 throw；
 * - discard 清本地草稿（不写设备）。
 */
import { computed, reactive, ref } from 'vue'
import { formatDaemonError } from '../api/daemonError.ts'

export interface PendingEntry {
  /** 稳定键（同页内唯一） */
  key: string
  /** 位置：例如「L · 延迟 ms」 */
  label: string
  /** 旧值（daemon 回读） */
  from: string
  /** 新值（本地草稿） */
  to: string
}

export interface PendingLayer {
  /** 层标识（页面 id） */
  key: string
  /** 分组标题（页名） */
  group: string
  entries: PendingEntry[]
  /** 真正写设备；失败必须 throw（message 会显示在清单里） */
  apply: () => Promise<void>
  /** 清掉本地草稿 */
  discard: () => void
}

const layers = reactive(new Map<string, PendingLayer>())

/** 页面登记/更新自己的草稿层；entries 为空时自动移除。 */
export function setPendingLayer(layer: PendingLayer): void {
  if (layer.entries.length === 0) {
    layers.delete(layer.key)
    return
  }
  layers.set(layer.key, layer)
}

export function clearPendingLayer(key: string): void {
  layers.delete(key)
}

export const pendingLayers = computed(() => [...layers.values()])
export const pendingCount = computed(() => pendingLayers.value.reduce((sum, layer) => sum + layer.entries.length, 0))
/** 按页分组给清单渲染用。 */
export const pendingGroups = computed(() =>
  pendingLayers.value.map((layer) => ({ key: layer.key, group: layer.group, entries: layer.entries }))
)

export interface ApplyAllResult {
  appliedGroups: string[]
  failedGroup: string | null
  reason: string | null
}

/**
 * 应用顺序写死（lead 2026-12-10）：routing → attrs → profile → 其余 → mode。
 * mode 单列最后，因为它可能触发引擎启停，失败语义与配置不同。
 */
const APPLY_ORDER = ['routing', 'attrs', 'profile', 'format', 'bass', 'volume'] as const

function orderIndex(key: string): number {
  const index = (APPLY_ORDER as readonly string[]).indexOf(key)
  return index < 0 ? APPLY_ORDER.length + 1 : index
}

/** 最近一次应用结果（半成功要留痕，不能只靠 toast；关掉弹窗后仍可在顶栏看到）。 */
const LAST_RESULT_KEY = 'khaen.lastResult.v1'
function readLastResult(): string | null {
  if (typeof window === 'undefined') return null
  try {
    return window.localStorage.getItem(LAST_RESULT_KEY)
  } catch {
    return null
  }
}

export const lastApplyNotice = ref<string | null>(readLastResult())

export function setLastApplyNotice(text: string | null): void {
  lastApplyNotice.value = text
  if (typeof window === 'undefined') return
  try {
    if (text === null) window.localStorage.removeItem(LAST_RESULT_KEY)
    else window.localStorage.setItem(LAST_RESULT_KEY, text)
  } catch {
    // localStorage 不可用（隐私模式）时只保留内存态
  }
}

/** 应用进行中：页面据此锁住编辑（禁止改一个正在应用的层）。 */
export const pendingApplying = ref(false)

/** 已生效记录（本次会话）：面板里给用户看「什么时候、哪一页、改了什么、已生效」。 */
export interface AppliedRecord {
  key: string
  group: string
  entries: PendingEntry[]
  /** 生效时间（毫秒时间戳） */
  at: number
}

const MAX_APPLIED_RECORDS = 20
export const appliedRecords = ref<AppliedRecord[]>([])

function recordApplied(layer: PendingLayer): void {
  appliedRecords.value = [
    { key: layer.key, group: layer.group, entries: layer.entries, at: Date.now() },
    ...appliedRecords.value
  ].slice(0, MAX_APPLIED_RECORDS)
}

async function applyLayer(layer: PendingLayer): Promise<void> {
  await layer.apply()
  recordApplied(layer)
  layers.delete(layer.key)
}

/**
 * 应用单层（页面主按钮 / 右下角面板共用）：
 * 成功 → 记一条「已生效」并清掉待提交；失败 → 保留该层（可重试），不写记录。
 */
export async function applyPendingLayer(key: string): Promise<boolean> {
  const layer = layers.get(key)
  if (layer === undefined) {
    return false
  }
  pendingApplying.value = true
  try {
    await applyLayer(layer)
    return true
  } finally {
    pendingApplying.value = false
  }
}

/** 串行应用全部层；遇到失败即停（已应用的组如实报，不显示全部成功）。 */
export async function applyAllPending(onProgress?: (group: string, index: number, total: number) => void): Promise<ApplyAllResult> {
  const order = [...layers.values()].sort((a, b) => orderIndex(a.key) - orderIndex(b.key))
  pendingApplying.value = true
  const applied: string[] = []
  for (let index = 0; index < order.length; index += 1) {
    const layer = order[index]
    onProgress?.(layer.group, index + 1, order.length)
    try {
      await applyLayer(layer)
      applied.push(layer.group)
    } catch (cause) {
      pendingApplying.value = false
      // 失败原因必须原样带出 daemon 的 code · message · details（T406）；只取 Error.message
      // 会把 ApiError.code/details 吞掉，顶栏「应用全部」的失败提示只剩一句人话。
      const text = formatDaemonError(cause)
      return { appliedGroups: applied, failedGroup: layer.group, reason: text.length > 0 ? text : String(cause) }
    }
  }
  pendingApplying.value = false
  return { appliedGroups: applied, failedGroup: null, reason: null }
}

/** 放弃全部：先让每层清草稿（含 abort 已 prepare 的 token），再清登记表。 */
export async function discardAllPending(): Promise<void> {
  for (const layer of [...layers.values()]) {
    try {
      layer.discard()
    } catch {
      // 放弃失败不回滚其它层；登记表仍会清掉，避免界面撒谎说还有改动
    }
  }
  layers.clear()
}

/** 仅用于测试/登出清理。 */
export function resetPendingLayers(): void {
  layers.clear()
  appliedRecords.value = []
}
