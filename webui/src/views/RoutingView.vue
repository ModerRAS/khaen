<script setup lang="ts">
/**
 * 路由矩阵页（终版设计 prototype-v2/routing.html）。
 *
 * 结构：页头（可编辑标记）→ 工具条（预设 / 展开 / 折叠 / 还原 / 应用）→ 交互提示 → 矩阵卡片。
 * 矩阵：行按流折叠（点流名展开通道），列按用途分组（主声道 / 低音炮 / 未使用）。
 * 交互：滚轮调增益 · Alt+单击断开 · 右键菜单。
 *
 * 写入纪律（与 API-SPEC 一致）：
 * - 编辑先进本地草稿（pending），点「应用」才一次提交，避免滚轮每档都打网络；
 * - PUT 是**整表替换**：提交时先 GET 全表再合并 delta，带 expected_version；409 自动重读重放；
 * - cells 是唯一事实：没有条目 = 没有路由，空表合法（全静音）。
 */
import { presetConfirmTexts } from '@/components/routing/presetConfirm'
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { ElMessage, ElMessageBox } from 'element-plus'
import { ApiError } from '@/api/client'
import { formatDaemonError } from '@/api/daemonError'
import { apiClient } from '@/stores/session'
import { refreshStatus, statusState } from '@/stores/status'
import {
  applyRoutingPreset,
  fetchRouting,
  inputStreamKey,
  orphanCells,
  orphanInputRows,
  parseRoutingFilter,
  slotOf,
  writeCellsRebase,
  type OrphanInputRow,
  type RoutingCell,
  type RoutingFilter,
  type RoutingInput,
  type RoutingMatrix,
  type RoutingPresetName
} from '@/api/routingMatrix'
import { fetchChannelAttrs } from '@/api/channelAttrs'
import Sheet from '@/components/Sheet.vue'
import ChangeList from '@/components/ChangeList.vue'
import RoutingMobileEditor from '@/components/routing/RoutingMobileEditor.vue'
import ConnectionPickerSheet from '@/components/routing/ConnectionPickerSheet.vue'
import ConnectionEditSheet from '@/components/routing/ConnectionEditSheet.vue'
import { formatNumericText } from '@/lib/numericDraft'
import { readGainDraft } from '@/lib/controlDrafts'
import {
  DEFAULT_TAPS,
  FILTER_ALGOS,
  buildFilterPayload,
  filterDraftFrom,
  filterDraftSnapshot,
  type FilterDraftError,
  type FilterDraftSnapshot,
  type FilterDraftState
} from '@/components/routing/filterDraft'
import {
  initialOpenStreams,
  reconcileOpenStreams,
  toggleOpenStream
} from '@/components/routing/openStreams'
import {
  buildInputRows,
  buildOutputRows,
  candidateInputs,
  candidateOutputs,
  inputShortName,
  inputSubtitle,
  inputTitle,
  outputShortName,
  outputTitle,
  type BuildContext,
  type PeerPick,
  type RowView
} from '@/components/routing/connectionRows'
import { applyPendingLayer, setPendingLayer, clearPendingLayer } from '@/stores/pending'
import { diffFields } from '@/composables/useResource'
import { createAes67Api } from '@/api/aes67'
import { useViewport } from '@/composables/useViewport'

const { t, te } = useI18n({ useScope: 'global' })
const client = apiClient
const { isMobile } = useViewport()
/** 触屏（含横屏/平板）：没有右键，点格子必须能开抽屉。 */
const isTouch = typeof window !== 'undefined' && typeof window.matchMedia === 'function'
  ? window.matchMedia('(pointer: coarse)').matches
  : false

const matrix = ref<RoutingMatrix | null>(null)
const roles = ref(new Map<string, string>())
const loading = ref(false)
const error = ref<string | null>(null)
const applying = ref(false)
/**
 * 展开的流分组。语义见 components/routing/openStreams.ts：
 * 首次加载全部展开；之后每次 load() 只按「消失的流」收缩、不改用户的折叠选择；
 * 只有用户的 toggleStream / expandAll / collapseAll 能改变它。
 */
const openStreams = ref(new Set<string>())
/** 已经出现过的流 id（判断「新出现的流」用；只增不减，见 openStreams.ts 文件头注释）。 */
const knownStreams = ref(new Set<string>())

/* NOTE(T323): 曾经把行标题用「滚动监听 + 位移变量」顶到左边，实际效果是往右滑时标题被
 * 推到格子上、盖住内容（2026-12-12 真机）。现在改成真 sticky
 * （styles/v2.css: .k-mx th.corner / .k-mx td.rh），这里不再需要滚动监听。 */

type CellFilter = RoutingFilter

interface PendingCell {
  in_channel: string
  out_channel: string
  gain_db: number
  connected: boolean
  /** undefined = 未动；null = 清除；对象 = 设置 */
  filter?: CellFilter | null
}

/* 算法下拉 / FIR 常量在 components/routing/filterDraft.ts（与「显式启用开关」的纯逻辑放在一起）。 */
const FILTER_CACHE_KEY = ['khaen', 'filters', 'v2', 'routing'].join('.')
const appliedFilters = ref(new Map<string, CellFilter>())

function readFilter(value: unknown): CellFilter | null {
  return parseRoutingFilter(value)
}

function matrixCell(input: string, output: string): RoutingCell | undefined {
  return matrix.value?.cells.find((cell) => cell.in_channel === input && cell.out_channel === output)
}

/** daemon 真的回显了 filter 键才当作服务端事实；缺键 = 还没上线该字段。 */
function serverFilter(input: string, output: string): CellFilter | null {
  const cell = matrixCell(input, output)
  if (cell === undefined || !Object.prototype.hasOwnProperty.call(cell, 'filter')) return null
  return cell.filter ?? null
}

/** 交点当前滤波：草稿优先（null=已清除），其次本地已应用记录，最后服务端回显。 */
function cellFilter(input: string, output: string): CellFilter | null {
  const key = cellKey(input, output)
  const draft = pending.value.get(key)
  if (draft !== undefined && draft.filter !== undefined) return draft.filter
  const cell = matrixCell(input, output)
  if (cell !== undefined && Object.prototype.hasOwnProperty.call(cell, 'filter')) return cell.filter ?? null
  return appliedFilters.value.get(key) ?? null
}

function filterMark(input: string, output: string): string {
  const filter = cellFilter(input, output)
  if (filter === null) return ''
  const hz = Number.isInteger(filter.hz) ? String(filter.hz) : filter.hz.toFixed(1)
  return (filter.kind === 'low_cut' ? '↓' : '↑') + hz + (filter.mode === 'fir' ? '·F' : '')
}

function filterTitle(input: string, output: string): string {
  const filter = cellFilter(input, output)
  if (filter === null) return ''
  const algo = filter.mode === 'fir' ? 'FIR · ' + filter.filter_type + (filter.taps === null || filter.taps === undefined ? '' : ' · ' + String(filter.taps) + ' taps') : filter.filter_type
  return t(filter.kind === 'low_cut' ? 'routingV2.lowCut' : 'routingV2.highCut') + ' ' + String(filter.hz) + ' Hz · ' + algo
}

function persistAppliedFilters(): void {
  try {
    const rows = [...appliedFilters.value.entries()]
    if (rows.length === 0) window.localStorage.removeItem(FILTER_CACHE_KEY)
    else window.localStorage.setItem(FILTER_CACHE_KEY, JSON.stringify(rows))
  } catch {
    // 忽略隐私模式
  }
}

function restoreAppliedFilters(): void {
  try {
    const raw = window.localStorage.getItem(FILTER_CACHE_KEY)
    if (raw === null) return
    const parsed: unknown = JSON.parse(raw)
    if (!Array.isArray(parsed)) return
    const next = new Map<string, CellFilter>()
    for (const row of parsed) {
      if (!Array.isArray(row) || typeof row[0] !== 'string') continue
      const filter = readFilter(row[1])
      if (filter !== null) next.set(row[0], filter)
    }
    if (next.size > 0) appliedFilters.value = next
  } catch {
    // 坏记录忽略
  }
}

const pending = ref(new Map<string, PendingCell>())

/** 预设按钮顺序与 API 的 preset 名一一对应（不另起名字，避免"按钮名 ≠ 实际写入"）。 */
/** 预设按钮与 API preset 名一一对应（按钮名 = 实际写入的预设，不另起名字）。 */
const PRESETS: Array<{ name: RoutingPresetName; key: string; hint: string }> = [
  { name: 'center_downmix', hint: 'routingV2.presetCenterHint', key: 'routingV2.presetCenter' },
  { name: 'lfe_assign', hint: 'routingV2.presetLfeHint', key: 'routingV2.presetLfe' },
  { name: 'fanout', hint: 'routingV2.presetFanoutHint', key: 'routingV2.presetFanout' }
]

function cellKey(input: string, output: string): string {
  return input + '|' + output
}

/** 服务端值。 */
function serverCell(input: string, output: string): { gain: number | null; connected: boolean } {
  const hit = matrix.value?.cells.find((cell) => cell.in_channel === input && cell.out_channel === output)
  return hit ? { gain: hit.gain_db, connected: hit.connected } : { gain: null, connected: false }
}

/** 显示值 = 草稿优先。 */
function shown(input: string, output: string): { gain: number | null; connected: boolean } {
  const draft = pending.value.get(cellKey(input, output))
  return draft ? { gain: draft.gain_db, connected: draft.connected } : serverCell(input, output)
}

function hasDraft(): boolean {
  return pending.value.size > 0
}

/**
 * D-09：会丢草稿的动作（应用遇到 409 后重读、点下混预设）必须先确认。
 *
 * 确认框把条数写清楚（「将丢弃 N 项未保存改动」），用户取消就返回 false，
 * 调用方必须**保留草稿**（不重读、不套预设）——不许先清空再问。
 */
async function confirmDiscardDrafts(): Promise<boolean> {
  const count = pending.value.size
  if (count === 0) return true
  try {
    await ElMessageBox.confirm(
      t('routingV2.discardDraftsConfirm', { count }),
      t('routingV2.discardDraftsConfirmTitle', { count }),
      {
        type: 'warning',
        confirmButtonText: t('routingV2.discardDraftsConfirmOk'),
        cancelButtonText: t('common.cancel')
      }
    )
    return true
  } catch {
    return false
  }
}

/* --------------------------------------------------------- 孤儿输入 */

/**
 * 矩阵里指向「已不存在的输入」的接线（后端标 orphaned 的也算）。
 *
 * 判定只按 `in_channel` 的稳定 id 精确匹配 inputs[]：同槽位的其它输入**不会**被当成它，
 * 孤儿 cell 也**绝不**自动接到同 slot 的别人身上。
 */
const orphans = computed<OrphanInputRow[]>(() => (matrix.value === null ? [] : orphanInputRows(matrix.value)))

/** 输出也不在 outputs[] 里的孤儿接线：列不存在，单独列出（仍可清除，绝不重接）。 */
const orphanOffGrid = computed<RoutingCell[]>(() => {
  if (matrix.value === null) return []
  return orphanCells(matrix.value).filter((cell) => !matrix.value!.outputs.includes(cell.out_channel))
})

/** 顶部汇总只看仍连着的接线；已断开的孤儿 cell 仍可见，但不再算「接线」。 */
const orphanConnectedCount = computed<number>(() =>
  orphans.value
    .flatMap((row) => row.cells)
    .filter((cell) => shown(cell.in_channel, cell.out_channel).connected)
    .length
)

/** 孤儿输入按流键分组（只影响显示）。 */
const orphanGroups = computed<OrphanGroup[]>(() => {
  const groups = new Map<string, OrphanGroup>()
  for (const row of orphans.value) {
    const key = row.streamKey ?? 'orphan'
    const existing = groups.get(key)
    if (existing !== undefined) {
      existing.rows.push(row)
      continue
    }
    groups.set(key, {
      id: key,
      label: key === 'orphan' ? t('routingV2.orphanUnknownStream') : t('routingV2.orphanStreamName', { stream: key }),
      rows: [row]
    })
  }
  return [...groups.values()]
})

/** 顶部汇总点击后的过滤：只看孤儿（纯显示过滤，不改数据）。 */
const orphanOnly = ref(false)

function toggleOrphanOnly(): void {
  orphanOnly.value = !orphanOnly.value
}

/** 孤儿行标签：有 label 用 label，否则能派生通道号就显示 chN（原始稳定 id 放 title 里可追溯）。 */
function orphanLabel(row: OrphanInputRow): string {
  if (row.label !== null) return row.label
  if (row.channel !== null) return 'ch' + String(row.channel)
  return row.id
}

/** 孤儿行的通道辅助信息（从稳定 id 派生）；标签已经是 chN 时不重复。 */
function orphanChannelMeta(row: OrphanInputRow): string {
  if (row.channel === null || row.label === null) return ''
  return t('routingV2.channelIndex', { index: row.channel })
}

/** 单条孤儿接线：只写入本地草稿（断开），点「应用」才提交；不接到任何其它输入。 */
function clearOrphanCell(input: string, output: string): void {
  const current = shown(input, output)
  if (!current.connected) return
  markDraft({ in_channel: input, out_channel: output, gain_db: current.gain ?? 0, connected: false })
  ElMessage.info(t('routingV2.orphanClearedOne'))
}

/** 批量清除孤儿接线：二次确认后才写入草稿（不会借用同槽位的其它输入）。 */
async function clearAllOrphans(): Promise<void> {
  const targets = orphans.value
    .flatMap((row) => row.cells)
    .filter((cell) => shown(cell.in_channel, cell.out_channel).connected)
  if (targets.length === 0) return
  try {
    await ElMessageBox.confirm(
      t('routingV2.orphanClearConfirm', { count: targets.length }),
      t('routingV2.orphanClearConfirmTitle'),
      { type: 'warning', confirmButtonText: t('common.confirm'), cancelButtonText: t('common.cancel') }
    )
  } catch {
    return
  }
  for (const cell of targets) {
    const current = shown(cell.in_channel, cell.out_channel)
    if (!current.connected) continue
    markDraft({ in_channel: cell.in_channel, out_channel: cell.out_channel, gain_db: current.gain ?? 0, connected: false })
  }
  ElMessage.success(t('routingV2.orphanCleared', { count: targets.length }))
}

const DRAFT_KEY = ['khaen', 'draft', 'v1', 'routing'].join('.')

/** 草稿落 localStorage（仅本地草稿，不代表设备已写）。 */
function persistDraft(): void {
  try {
    const cells = [...pending.value.values()].map((cell) => ({ i: cell.in_channel, o: cell.out_channel, g: cell.gain_db, c: cell.connected, f: cell.filter === undefined ? 'keep' : cell.filter }))
    if (cells.length === 0) window.localStorage.removeItem(DRAFT_KEY)
    else window.localStorage.setItem(DRAFT_KEY, JSON.stringify(cells))
  } catch {
    // 忽略隐私模式/配额问题
  }
}

function restoreDraft(): void {
  try {
    const raw = window.localStorage.getItem(DRAFT_KEY)
    if (raw === null || pending.value.size > 0) return
    const parsed: unknown = JSON.parse(raw)
    if (!Array.isArray(parsed)) return
    const next = new Map<string, PendingCell>()
    for (const item of parsed) {
      if (item === null || typeof item !== 'object') continue
      const c = item as { i?: unknown; o?: unknown; g?: unknown; c?: unknown; f?: unknown }
      if (typeof c.i !== 'string' || typeof c.o !== 'string' || typeof c.g !== 'number' || typeof c.c !== 'boolean') continue
      next.set(cellKey(c.i, c.o), { in_channel: c.i, out_channel: c.o, gain_db: c.g, connected: c.c, filter: c.f === 'keep' ? undefined : readFilter(c.f) })
    }
    if (next.size > 0) pending.value = next
  } catch {
    // 坏草稿忽略
  }
}

function markDraft(next: PendingCell): void {
  const copy = new Map(pending.value)
  const key = cellKey(next.in_channel, next.out_channel)
  const previous = copy.get(key)
  copy.set(key, {
    in_channel: next.in_channel,
    out_channel: next.out_channel,
    gain_db: next.gain_db,
    connected: next.connected,
    filter: next.filter !== undefined ? next.filter : previous?.filter
  })
  pending.value = copy
  applyReceipt.value = null
  persistDraft()
}

function clearDraft(): void {
  pending.value = new Map()
  persistDraft()
}

/* ------------------------------------------------------------ 行：按流 */

interface StreamGroup {
  /** 流键（`stream_key` 优先；旧 daemon 退回 source 前缀）；只用于折叠分组，不参与 cell 匹配。 */
  id: string
  label: string
  source: string
  /** 整条输入对象：行 key 用 `input.id`（稳定 id），禁止下标/槽位。 */
  inputs: RoutingInput[]
}

/** 一条孤儿输入的显示行（cell 指向的 id 已不在 inputs[] 里，或后端标了 orphaned）。 */
interface OrphanGroup {
  id: string
  label: string
  rows: OrphanInputRow[]
}

/**
 * 流名称/PT 来自 AES67 输入设置（GET /api/aes67/input）。
 * 本页自己拉，不依赖「别的页面预热过的全局状态」；拉不到就只显示 组播:端口，不猜名字。
 */
interface StreamInfo {
  name: string | null
  pt: number | null
  channels: number | null
}
const streamInfo = ref<Map<string, StreamInfo>>(new Map())
const aes67Api = createAes67Api(client)

async function loadStreamInfo(): Promise<void> {
  try {
    const input = await aes67Api.getInput()
    const next = new Map<string, StreamInfo>()
    for (const stream of input.config?.streams ?? []) {
      const name = typeof stream.name === 'string' && stream.name.length > 0 ? stream.name : null
      next.set(`${stream.group}:${stream.port}`, { name, pt: stream.payload_type ?? null, channels: stream.channels ?? null })
    }
    streamInfo.value = next
  } catch {
    streamInfo.value = new Map()
  }
}

/** 折叠行标题：有名字用名字，没有就老老实实显示 组播:端口。 */
function streamTitle(group: StreamGroup): string {
  const info = streamInfo.value.get(group.id)
  return info?.name ?? group.label
}

/** 折叠行副标题：声道数 · 组播:端口 · PT（缺什么就不写什么）。 */
function streamMetaText(group: StreamGroup): string {
  const info = streamInfo.value.get(group.id)
  const channels = info?.channels ?? group.inputs.length
  const parts = [`${channels} ch`]
  if (info?.name != null) {
    parts.push(group.id)
  }
  if (info?.pt != null) {
    parts.push(`PT ${info.pt}`)
  }
  return parts.join(' · ')
}

/** 占用位置 slot：**只显示**，不参与任何判断；未上报就不写（不编造）。 */
function slotMeta(input: RoutingInput): string {
  const slot = slotOf(input)
  return slot === null ? '' : t('routingV2.slotIndex', { slot })
}

const streams = computed<StreamGroup[]>(() => {
  const groups = new Map<string, StreamGroup>()
  for (const input of matrix.value?.inputs ?? []) {
    // 流键优先用后端的 stream_key（T318）；旧 daemon 退回 source 前缀。
    // 分组只影响折叠显示——cell 与输入的对应关系永远按 input.id。
    const id = inputStreamKey(input) ?? 'content'
    const existing = groups.get(id)
    if (existing) {
      existing.inputs.push(input)
    } else {
      groups.set(id, {
        id,
        label: id === 'content' ? t('routingV2.noStream') : id,
        source: input.source,
        inputs: [input]
      })
    }
  }
  return [...groups.values()]
})

function streamConnected(group: StreamGroup): number {
  let count = 0
  for (const input of group.inputs) {
    for (const output of matrix.value?.outputs ?? []) {
      if (shown(input.id, output).connected) {
        count += 1
      }
    }
  }
  return count
}

function toggleStream(id: string): void {
  openStreams.value = toggleOpenStream(openStreams.value, id)
}

function expandAll(): void {
  openStreams.value = new Set(streams.value.map((group) => group.id))
}

function collapseAll(): void {
  openStreams.value = new Set()
}

/* --------------------------------------------------------- 列：按用途 */

type ColumnGroup = 'main' | 'sub' | 'unused'

interface Column {
  id: string
  index: number
  label: string
  role: string | null
  group: ColumnGroup
}

const columns = computed<Column[]>(() =>
  (matrix.value?.outputs ?? []).map((output) => {
    const dac = output.includes(':') ? Number(output.split(':').pop()) : NaN
    const role = roles.value.get(output) ?? null
    const group: ColumnGroup = role === null ? 'unused' : role.toUpperCase().startsWith('SW') ? 'sub' : 'main'
    return {
      id: output,
      index: Number.isFinite(dac) ? dac : 0,
      label: role ?? '—',
      role,
      group
    }
  })
)

interface ColumnBand {
  group: ColumnGroup
  label: string
  count: number
  columns: Column[]
}

const orderedColumns = computed<Column[]>(() => bands.value.flatMap((band) => band.columns))

/** 页内变更清单：旧值一律取 daemon 回读（serverCell），新值取本地草稿。 */
const changeItems = computed(() => {
  const items: { key: string; label: string; from: string; to: string }[] = []
  for (const [key, cell] of pending.value) {
    const before = serverCell(cell.in_channel, cell.out_channel)
    const known = matrix.value?.inputs.find((input) => input.id === cell.in_channel)
    const inputLabel = known === undefined ? '⚠ ' + cell.in_channel : known.label
    const column = orderedColumns.value.find((item) => item.id === cell.out_channel)
    const outLabel = column === undefined ? cell.out_channel : `${column.index} ${column.label}`
    items.push({
      key,
      label: `${inputLabel} → ${outLabel}`,
      from: before.connected ? `${(before.gain ?? 0).toFixed(1)} dB` : t('routingV2.unconnected'),
      to: cell.connected ? `${cell.gain_db.toFixed(1)} dB` : t('routingV2.unconnected')
    })
    if (cell.filter !== undefined) {
      const before = serverFilter(cell.in_channel, cell.out_channel)
      const describe = (value: CellFilter | null): string => {
        if (value === null) return t('common.dash')
        const algo = value.mode === 'fir' ? 'FIR · ' + value.filter_type + (value.taps === null || value.taps === undefined ? '' : ' · ' + String(value.taps) + ' taps') : value.filter_type
        return (value.kind === 'low_cut' ? t('routingV2.lowCut') : t('routingV2.highCut')) + ' ' + String(value.hz) + ' Hz · ' + algo
      }
      const same = diffFields(before, cell.filter).length === 0
      if (!same) {
        items.push({ key: key + '.filter', label: outLabel, from: describe(before), to: describe(cell.filter) })
      }
    }
  }
  return items
})

// 跨页清单：把本页草稿登记给「未应用的改动」，统一由顶栏串行应用。
watch(changeItems, (items) => {
  if (items.length === 0) {
    clearPendingLayer('routing')
    return
  }
  setPendingLayer({
    key: 'routing',
    group: t('routingV2.title'),
    entries: items,
    apply: async () => {
      const ok = await apply()
      if (!ok) throw new Error(lastApplyError.value ?? 'routing apply failed')
    },
    discard: () => clearDraft()
  })
}, { immediate: true })

const bands = computed<ColumnBand[]>(() => {
  const order: ColumnGroup[] = ['main', 'sub', 'unused']
  const labels: Record<ColumnGroup, string> = {
    main: t('routingV2.groupMain'),
    sub: t('routingV2.groupSub'),
    unused: t('routingV2.groupUnused')
  }
  return order
    .map((group) => {
      const cols = columns.value.filter((column) => column.group === group)
      return { group, label: labels[group], count: cols.length, columns: cols }
    })
    .filter((band) => band.count > 0)
})

/* ------------------------------------------- 手机（<768px）连接编辑器 */

/** 手机视图：按输入（默认）/ 按输出（镜像核对，方便反过来查）。 */
const mobileMode = ref<'input' | 'output'>('input')

/** 手机「添加连接」选择器针对的那一行（按输入时是 input.id，按输出时是 output id）。 */
const picker = ref<{ key: string } | null>(null)

/** 手机「编辑已有连接」面板的目标格。 */
const linkEditor = ref<{ input: string; output: string } | null>(null)

/** 最近一次提交的结果（「已生效（回读一致）」或 daemon 原始错误）。 */
const applyReceipt = ref<{ ok: boolean; text: string } | null>(null)

/** 桌面矩阵滚动区：首次加载后把横向滚动位置钉回 0（格子必须默认可见）。 */
const matrixWrap = ref<HTMLElement | null>(null)

/** 流的显示名（AES67 输入设置里的 name）；拿不到给 null，由调用方退回流键。 */
function streamDisplayName(streamKey: string | null): string | null {
  if (streamKey === null) return null
  return streamInfo.value.get(streamKey)?.name ?? null
}

/**
 * 纯数据层的上下文：行/连接的组装、已连接计数、草稿标记都在 connectionRows.ts 里，
 * 这里只把「当前事实」（matrix / roles / 流名 / 草稿优先读数 / 草稿键）递进去。
 */
function mobileContext(): BuildContext | null {
  const current = matrix.value
  if (current === null) return null
  return {
    matrix: current,
    roleOf: (outputId) => roles.value.get(outputId) ?? null,
    streamNameOf: streamDisplayName,
    shown: (inputId, outputId) => shown(inputId, outputId),
    drafted: new Set([...pending.value.keys()])
  }
}

const mobileRows = computed<RowView[]>(() => {
  const ctx = mobileContext()
  if (ctx === null) return []
  return mobileMode.value === 'input' ? buildInputRows(ctx) : buildOutputRows(ctx)
})

const pickerCandidates = computed<PeerPick[]>(() => {
  const target = picker.value
  const ctx = mobileContext()
  if (target === null || ctx === null) return []
  if (mobileMode.value === 'input') {
    return candidateOutputs(ctx, target.key).map((outputId) => {
      const column = orderedColumns.value.find((item) => item.id === outputId)
      const role = column?.role ?? roles.value.get(outputId) ?? null
      return { id: outputId, label: outputShortName(outputId, role), sub: outputTitle(outputId, role) }
    })
  }
  return candidateInputs(ctx, target.key).map((inputId) => {
    const input = ctx.matrix.inputs.find((item) => item.id === inputId)
    if (input === undefined) return { id: inputId, label: inputId, sub: inputId }
    const subtitle = inputSubtitle(input, streamDisplayName)
    return { id: inputId, label: inputShortName(input), sub: inputTitle(input, subtitle) }
  })
})

const pickerTitle = computed(() =>
  mobileMode.value === 'input' ? t('routingV2.mobilePickerTitleOutput') : t('routingV2.mobilePickerTitleInput')
)

function openPicker(rowKey: string): void {
  if (readonly.value) return
  picker.value = { key: rowKey }
}

function closePicker(): void {
  picker.value = null
}

/** 选择器确认：每选中的对端都写进本地草稿（还不下发，用户点「提交」才写）。 */
function confirmPicker(links: Array<{ id: string; gainDb: number }>): void {
  const target = picker.value
  if (target === null) return
  for (const link of links) {
    const inputId = mobileMode.value === 'input' ? target.key : link.id
    const outputId = mobileMode.value === 'input' ? link.id : target.key
    markDraft({ in_channel: inputId, out_channel: outputId, gain_db: clamp(link.gainDb), connected: true })
  }
  picker.value = null
}

const linkEditorTitle = computed(() => {
  const target = linkEditor.value
  if (target === null) return ''
  const input = matrix.value?.inputs.find((item) => item.id === target.input)
  const column = orderedColumns.value.find((item) => item.id === target.output)
  const left = input === undefined ? target.input : inputShortName(input)
  const right = column === undefined ? target.output : outputShortName(column.id, column.role)
  return t('routingV2.mobileEditTitle') + ' · ' + left + ' → ' + right
})

/** 面板里的当前显示值（草稿优先；用于初始化滑杆）。 */
const linkEditorGain = computed(() => {
  const target = linkEditor.value
  if (target === null) return 0
  const current = shown(target.input, target.output)
  if (current.connected) return current.gain ?? 0
  return serverCell(target.input, target.output).gain ?? 0
})

const linkEditorConnected = computed(() => {
  const target = linkEditor.value
  if (target === null) return false
  return shown(target.input, target.output).connected
})

/** 面板里的「当前值（daemon 回读）」：来自 GET /api/routing，不是草稿。 */
const linkEditorReadback = computed(() => {
  const target = linkEditor.value
  if (target === null) return ''
  const server = serverCell(target.input, target.output)
  const column = orderedColumns.value.find((item) => item.id === target.output)
  const out = column === undefined ? target.output : column.index + ' ' + column.label
  const value = (server.gain ?? 0).toFixed(1) + ' dB'
  const text = server.connected
    ? t('routingV2.mobileReadback', { value })
    : t('routingV2.mobileReadbackDisconnected', { value })
  return out + ' · ' + text
})

/** 手机编辑面板要显示的当前滤波（草稿优先，与桌面抽屉同一来源）。 */
const linkEditorFilter = computed<CellFilter | null>(() => {
  const target = linkEditor.value
  return target === null ? null : cellFilter(target.input, target.output)
})

/** 手机编辑面板要沿用的「上次填过、开关关掉」字段。 */
const linkEditorCachedFilter = computed<FilterDraftSnapshot | null>(() => {
  const target = linkEditor.value
  return target === null ? null : filterDraftCache.value.get(cellKey(target.input, target.output)) ?? null
})

/** 频率上限用计划采样率；拿不到就给 null（不编数）。 */
const planRate = computed<number | null>(() => statusState.data?.format.plan_rate ?? null)

function openLinkEditor(payload: { input: string; output: string }): void {
  if (readonly.value) return
  linkEditor.value = { input: payload.input, output: payload.output }
}

function closeLinkEditor(): void {
  linkEditor.value = null
}

/**
 * 编辑面板保存：只写本地草稿（进「变更清单」），点「提交」才下发。
 *
 * 2026-12-14：手机这条编辑面板补了「高低切」，filter 与桌面抽屉同一份 payload 语义
 * （开关关 = filter:null，filtersDraftCache 保留已填字段，下次打开还在）。
 */
function saveLink(payload: {
  gainDb: number
  connected: boolean
  filter: CellFilter | null
  filterSnapshot: FilterDraftSnapshot
}): void {
  const target = linkEditor.value
  if (target === null) return
  const next = new Map(filterDraftCache.value)
  next.set(cellKey(target.input, target.output), payload.filterSnapshot)
  filterDraftCache.value = next
  markDraft({
    in_channel: target.input,
    out_channel: target.output,
    gain_db: clamp(payload.gainDb),
    connected: payload.connected,
    filter: payload.filter
  })
  linkEditor.value = null
}

/* ------------------------------------------------------------- 交互 */

/** 列头第二行：角色代号 + 本地化名字（名字缺失就只显示代号，不编）。 */
function roleText(column: Column): string {
  const role = column.role
  if (role === null) {
    return '—'
  }
  const key = `routingV2.roleNames.${role}`
  return te(key) ? `${role} ${t(key)}` : role
}

function gainText(gain: number | null, connected: boolean): string {
  if (!connected || gain === null) {
    return ''
  }
  return gain.toFixed(1)
}

function adjust(input: string, output: string, delta: number): void {
  const current = shown(input, output)
  const base = current.connected ? current.gain ?? 0 : 0
  const nextGain = Math.min(0, Math.max(-60, Math.round((base + delta) * 10) / 10))
  markDraft({ in_channel: input, out_channel: output, gain_db: nextGain, connected: true })
}

function onWheel(event: WheelEvent, input: string, output: string): void {
  // 触屏没有滚轮语义：靠点开面板输入，避免误触改增益。
  if (isMobile.value || isTouch) {
    return
  }
  event.preventDefault()
  adjust(input, output, event.deltaY < 0 ? 0.5 : -0.5)
}

function onAltClick(event: MouseEvent, input: string, output: string): void {
  if (isMobile.value || isTouch) {
    if (longPressFired.value) {
      longPressFired.value = false
      return
    }
    openSheet(input, output)
    return
  }
  if (!event.altKey) {
    // 点格子打开设置面板（增益 / 滤波 / 连接与断开）：桌面与触屏同一入口。
    openSheet(input, output)
    return
  }
  const current = shown(input, output)
  if (!current.connected) {
    return
  }
  markDraft({ in_channel: input, out_channel: output, gain_db: current.gain ?? 0, connected: false })
}

const menu = ref<{ x: number; y: number; input: string; output: string } | null>(null)

/** 手机端：点格子从底部弹出该交点的完整设置（增益/滤波/断开），改完一次应用。 */
interface SheetState {
  input: string
  output: string
  /** 数值模型（-60…0，永远是有限数）。 */
  gain: number
  /**
   * 数字框里用户键入的原文（2026-12-13 输入缺陷清扫）。
   * 旧实现是 `v-model.number="sheet.gain"` + 模板里 `sheet.gain.toFixed(1)`：
   * 清空输入框时 v-model.number 给出空串，`.toFixed` 直接抛 TypeError（面板渲染崩），
   * 点「应用」又会把空串 clamp 成 0 dB（静默改成最大音量）。
   */
  gainText: string
  connected: boolean
  /**
   * 显式「启用滤波 / 分频」开关（2026-12-13 用户要求）。
   * 开关关 = 不启用，写盘 filter:null；**不再用「频率留空」暗示不启用**。
   */
  filterEnabled: boolean
  kind: 'low_cut' | 'high_cut'
  /** 频率保持字面文本（\`type=number\` 的 .value 会把 \`-\` 之类中间态净化成空串）。 */
  hz: string
  algo: string
  taps: string
}

const sheet = ref<SheetState | null>(null)
/**
 * 关掉开关时保留的频率/类型/算法/抽头（key = cellKey）。
 * 用户要求「关掉开关后已填的频率下次打开还在」——草稿只存最终 filter（关 = null），
 * 所以这里单独留一份最近一次填过的值；只在本地内存，不冒充设备状态。
 */
const filterDraftCache = ref(new Map<string, FilterDraftSnapshot>())
/** 抽屉里的频率校验：输入时不打扰，失焦/回车（change）才校验。 */
const sheetHzError = ref<string | null>(null)
/** 抽屉里的抽头数校验（FIR 才用它；旧实现 `Number(taps) || DEFAULT_TAPS` 会把 0 静默换成默认值）。 */
const sheetTapsError = ref<string | null>(null)

function sheetGainText(value: number): string {
  return formatNumericText(Math.min(0, Math.max(-60, Math.round(value * 10) / 10)), 1)
}

function openSheet(input: string, output: string): void {
  sheetHzError.value = null
  sheetTapsError.value = null
  const current = shown(input, output)
  const gain = current.connected ? current.gain ?? 0 : 0
  // 已有滤波 → 开关默认开、频率回填；没有 → 开关默认关，并沿用上次填过的值（下次打开还在）。
  const draft = filterDraftFrom(cellFilter(input, output), filterDraftCache.value.get(cellKey(input, output)) ?? null)
  sheet.value = {
    input,
    output,
    gain,
    gainText: sheetGainText(gain),
    connected: current.connected,
    filterEnabled: draft.enabled,
    kind: draft.kind,
    hz: draft.hzText,
    algo: draft.algo,
    taps: draft.tapsText
  }
}

/** 抽屉标题旁的增益标签：只读数值模型，永不在中间态上调用 `.toFixed`。 */
function sheetGainLabel(): string {
  const target = sheet.value
  return target === null ? '0.0' : sheetGainText(clamp(target.gain))
}

/** 抽屉增益提示：越界/非数字都要显式说出来（不静默改写）。 */
function sheetGainNotice(): string | null {
  const target = sheet.value
  if (target === null) return null
  const draft = readGainDraft(target.gainText)
  if (draft.notice === 'invalid') return t('routingV2.draftGainInvalid')
  if (draft.notice === 'out_of_range') {
    return t('routingV2.draftGainClamped', {
      raw: formatNumericText(draft.raw, 1),
      clamped: formatNumericText(draft.clamped, 1)
    })
  }
  return null
}

function onSheetGainSlider(event: Event): void {
  const target = sheet.value
  const input = event.target
  if (target === null || !(input instanceof HTMLInputElement)) return
  const next = Number(input.value)
  if (!Number.isFinite(next)) return
  sheet.value = { ...target, gain: clamp(next), gainText: sheetGainText(clamp(next)) }
}

/** 增益数字框键入：原文留在框里；能解析才更新数值模型（越界夹取 + 提示；非法文本标红并拦住应用）。 */
function onSheetGainInput(event: Event): void {
  const target = sheet.value
  const input = event.target
  if (target === null || !(input instanceof HTMLInputElement)) return
  const text = input.value
  const draft = readGainDraft(text)
  const nextGain = draft.commit !== undefined ? clamp(draft.commit) : target.gain
  sheet.value = { ...target, gainText: text, gain: nextGain }
}

/** 采样率上限校验（菜单与抽屉共用）。开关关时不校验；空值在「应用」时按必填报错。 */
function onSheetHzChange(): void {
  const target = sheet.value
  if (target === null) return
  if (!target.filterEnabled) {
    sheetHzError.value = null
    return
  }
  const text = String(target.hz).trim()
  sheetHzError.value = text === '' ? null : hzValidationError(Number(text))
}

/** 纯逻辑错误码 → 用户文案（中英双语在 routingV2 分片里）。 */
function filterErrorText(error: FilterDraftError): string {
  if (error === 'hz_required') return t('routingV2.filterHzRequired')
  if (error === 'taps_invalid') return t('routingV2.draftTapsInvalid')
  if (error === 'hz_too_high') {
    const rate = statusState.data?.format.plan_rate ?? null
    return t('routingV2.filterHzTooHigh', { limit: String(rate === null ? '' : rate / 2) })
  }
  return t('routingV2.filterInvalidNumber')
}

/** 把「当前草稿 + 采样率」变成 payload；不合法时把错误落到对应输入框并返回 null。 */
function filterPayloadFromDraft(
  draft: FilterDraftState,
  hzError: { value: string | null },
  tapsError: { value: string | null }
): { filter: CellFilter | null } | null {
  const result = buildFilterPayload(draft, statusState.data?.format.plan_rate ?? null)
  if (!result.ok) {
    const error = result.error ?? 'hz_invalid'
    const text = filterErrorText(error)
    if (error === 'taps_invalid') tapsError.value = text
    else hzError.value = text
    ElMessage.error(text)
    return null
  }
  return { filter: result.filter }
}

/** 记住本格填过的频率/类型/算法/抽头（开关关掉后下次打开还在）。 */
function rememberFilterDraft(draft: FilterDraftState, input: string, output: string): void {
  const next = new Map(filterDraftCache.value)
  next.set(cellKey(input, output), filterDraftSnapshot(draft))
  filterDraftCache.value = next
}

function hzValidationError(hz: number): string | null {
  if (!Number.isFinite(hz) || hz <= 0) return t('routingV2.filterInvalidNumber')
  const rate = statusState.data?.format.plan_rate ?? null
  const limit = rate === null ? null : rate / 2
  if (limit !== null && hz >= limit) return t('routingV2.filterHzTooHigh', { limit: String(limit) })
  return null
}

function closeSheet(): void {
  sheet.value = null
}

/** 抽屉里切换「启用滤波」：只清校验提示，已填的频率/算法/抽头一律保留。 */
function onSheetFilterToggle(): void {
  const target = sheet.value
  if (target === null) return
  sheetHzError.value = null
  sheetTapsError.value = null
  if (target.filterEnabled) onSheetHzChange()
}

function sheetTitle(): string {
  const target = sheet.value
  if (target === null) return ''
  const inputLabel = matrix.value?.inputs.find((item) => item.id === target.input)?.label ?? target.input
  const column = orderedColumns.value.find((item) => item.id === target.output)
  return inputLabel + ' → ' + (column === undefined ? target.output : column.index + ' ' + column.label)
}

function onSheetAlgoChange(event: Event): void {
  const target = sheet.value
  const select = event.target
  if (target === null || !(select instanceof HTMLSelectElement)) return
  sheetTapsError.value = null
  sheet.value = { ...target, algo: select.value }
}

function sheetToggleConnect(): void {
  const target = sheet.value
  if (target === null) return
  sheet.value = { ...target, connected: !target.connected }
}

/** 抽屉里的「应用」：先把本格草稿写入 pending，再走统一应用；成功后关抽屉。 */
function sheetApply(): void {
  const target = sheet.value
  if (target === null) return
  // 增益：非数字就拦住（不静默按 0 dB 写入）；越界已夹取，提示在面板里显示。
  if (readGainDraft(target.gainText).status === 'invalid') {
    ElMessage.error(t('routingV2.draftGainInvalid'))
    return
  }
  // 显式开关：关 = 不校验频率、写 filter:null；开 = 频率必填（留空不再表示不启用）。
  const draftState: FilterDraftState = {
    enabled: target.filterEnabled,
    kind: target.kind,
    hzText: target.hz,
    algo: target.algo,
    tapsText: target.taps
  }
  const payload = filterPayloadFromDraft(draftState, sheetHzError, sheetTapsError)
  if (payload === null) return
  rememberFilterDraft(draftState, target.input, target.output)
  markDraft({
    in_channel: target.input,
    out_channel: target.output,
    gain_db: clamp(target.gain),
    connected: target.connected,
    filter: payload.filter
  })
  void applyThroughRegistry().then((ok) => {
    if (ok) sheet.value = null
  })
}

function clamp(value: number): number {
  return Math.min(0, Math.max(-60, Math.round(value * 10) / 10))
}

function onContextMenu(event: MouseEvent, input: string, output: string): void {
  event.preventDefault()
  menu.value = { x: event.clientX, y: event.clientY, input, output }
  openMenuFilterState()
}

/** 长按 = 右键的等价物（手机快捷方式，不是唯一入口；单击仍开抽屉）。 */
const longPressFired = ref(false)
let pressTimer: number | null = null

function onCellPointerDown(event: PointerEvent, input: string, output: string): void {
  if (!isMobile.value && !isTouch) return
  longPressFired.value = false
  cancelLongPress()
  pressTimer = window.setTimeout(() => {
    pressTimer = null
    longPressFired.value = true
    menu.value = { x: event.clientX, y: event.clientY, input, output }
    openMenuFilterState()
  }, 500)
}

function cancelLongPress(): void {
  if (pressTimer !== null) {
    window.clearTimeout(pressTimer)
    pressTimer = null
  }
}

function closeMenu(): void {
  menu.value = null
}

function menuDisconnect(): void {
  const target = menu.value
  menu.value = null
  if (target === null) return
  const current = shown(target.input, target.output)
  if (!current.connected) return
  markDraft({ in_channel: target.input, out_channel: target.output, gain_db: current.gain ?? 0, connected: false })
}

function menuSetGain(gain: number): void {
  const target = menu.value
  menu.value = null
  if (target === null) return
  markDraft({ in_channel: target.input, out_channel: target.output, gain_db: gain, connected: true })
}

const menuStage = ref<'menu' | 'editor'>('menu')
/** 右键菜单的滤波校验错误（与抽屉一样只在应用时拦，不静默改值）。 */
const menuFilterError = ref<string | null>(null)
/** 右键菜单里的显式「启用滤波」开关（与抽屉同一语义，见 filterDraft.ts）。 */
const menuFilterEnabled = ref(false)
const menuKind = ref<'low_cut' | 'high_cut'>('low_cut')
const menuHz = ref<string>('')
const menuAlgo = ref<string>('LR4')
const menuTaps = ref<string>(String(DEFAULT_TAPS))

function openMenuFilterState(): void {
  const target = menu.value
  menuStage.value = 'menu'
  menuFilterError.value = null
  if (target === null) return
  const draft = filterDraftFrom(cellFilter(target.input, target.output), filterDraftCache.value.get(cellKey(target.input, target.output)) ?? null)
  menuFilterEnabled.value = draft.enabled
  menuKind.value = draft.kind
  menuHz.value = draft.hzText
  menuAlgo.value = draft.algo
  menuTaps.value = draft.tapsText
}

function menuOpenFilterEditor(): void {
  menuStage.value = 'editor'
}

/**
 * 编辑器保存：与抽屉共用同一套「显式启用」语义。
 * 开关关 = 写 filter:null（不校验频率）；开关开 = 频率必填 + 采样率上限 + FIR 抽头校验。
 * 只提示配对，不自动改别的格子。
 */
function menuSaveFilter(): void {
  const target = menu.value
  if (target === null) return
  const draftState: FilterDraftState = {
    enabled: menuFilterEnabled.value,
    kind: menuKind.value,
    hzText: menuHz.value,
    algo: menuAlgo.value,
    tapsText: menuTaps.value
  }
  const payload = filterPayloadFromDraft(draftState, menuFilterError, menuFilterError)
  if (payload === null) return
  rememberFilterDraft(draftState, target.input, target.output)
  const current = shown(target.input, target.output)
  markDraft({
    in_channel: target.input,
    out_channel: target.output,
    gain_db: current.gain ?? 0,
    connected: current.connected,
    filter: payload.filter
  })
  menu.value = null
  ElMessage.info(payload.filter === null ? t('routingV2.filterDisabledNote') : t('routingV2.filterTwinHint'))
}
function menuClearFilter(): void {
  const target = menu.value
  if (target === null) return
  const current = shown(target.input, target.output)
  markDraft({
    in_channel: target.input,
    out_channel: target.output,
    gain_db: current.gain ?? 0,
    connected: current.connected,
    filter: null
  })
  menu.value = null
}

/* ------------------------------------------------------------- 数据 */

async function load(): Promise<void> {
  loading.value = true
  error.value = null
  const firstLoad = matrix.value === null
  try {
    const [routing, channels] = await Promise.all([fetchRouting(client), fetchChannelAttrs(client)])
    matrix.value = routing
    const map = new Map<string, string>()
    for (const row of channels.rows) {
      if (row.sink_id !== null && row.role !== null) {
        map.set(row.sink_id, row.role)
      }
    }
    roles.value = map
    // 展开状态语义（2026-12-13 用户缺陷，勿改回「只开第一个流」）：
    // - 首次加载：全部展开（流少，用户要看每个流的通道）；
    // - 之后任何 load()（应用成功后刷新 / 409 重读）：保留用户当前的展开状态，
    //   只把数据里已消失的流从集合里删掉；仍存在的流不新增、不减少。
    //   旧实现无条件重置成 new Set([第一个流])，用户改一个格子后就被迫折叠。
    const streamIds = streams.value.map((group) => group.id)
    const nextOpen = firstLoad
      ? initialOpenStreams(streamIds)
      : reconcileOpenStreams(openStreams.value, knownStreams.value, streamIds)
    openStreams.value = nextOpen.open
    knownStreams.value = nextOpen.known
    clearDraft()
    if (firstLoad) {
      // 格子必须先可见：首屏把横向滚动位置钉回 0（不依赖浏览器上一帧的残留位置）。
      void nextTick(() => {
        if (matrixWrap.value !== null) matrixWrap.value.scrollLeft = 0
      })
    }
  } catch (cause) {
    matrix.value = null
    // B5：daemon 的 {code,message,details} 原样展示（吞成裸 code 会丢掉「哪个字段/范围多少」）。
    const text = formatDaemonError(cause)
    error.value = text.length > 0 ? text : String(cause)
  } finally {
    loading.value = false
  }
  restoreDraft()
}

function requestId(tag: string): string {
  return tag + '-' + String(Date.now()) + '-' + Math.random().toString(36).slice(2, 8)
}

const lastApplyError = ref<string | null>(null)

/** 页面「应用」与右下角面板走同一条 applyPendingLayer('routing')；成功后登记「已生效」。 */
async function applyThroughRegistry(): Promise<boolean> {
  try {
    if (await applyPendingLayer('routing')) {
      return true
    }
  } catch {
    // apply() 已经弹过 daemon 原文；这里只把结果告诉调用方
    return false
  }
  return apply()
}

async function apply(): Promise<boolean> {
  const drafts = [...pending.value.values()]
  if (drafts.length === 0) {
    return true
  }
  lastApplyError.value = null
  applyReceipt.value = null
  applying.value = true
  try {
    // delta 永远带 filter 键：缺键会被 daemon 当成「无滤波」，改增益时会把已设滤波静默清掉
    const delta: Array<RoutingCell & { filter: CellFilter | null }> = drafts.map((cell) => ({
      in_channel: cell.in_channel,
      out_channel: cell.out_channel,
      gain_db: cell.gain_db,
      connected: cell.connected,
      filter: cell.filter !== undefined ? cell.filter : cellFilter(cell.in_channel, cell.out_channel)
    }))
    await writeCellsRebase(client, delta, {
      requestId: (attempt) => requestId('apply-a' + attempt)
    })
    await load()
    // 回读为准：按 daemon 回读的矩阵逐格比对，不一致就报错并保留草稿（可重试）
    const live = new Map((matrix.value?.cells ?? []).map((cell) => [cell.in_channel + ':' + cell.out_channel, cell]))
    const mismatched = drafts.filter((draft) => {
      const cell = live.get(draft.in_channel + ':' + draft.out_channel)
      return cell === undefined || cell.gain_db !== draft.gain_db || cell.connected !== draft.connected
    })
    if (mismatched.length > 0) {
      const fields = mismatched.flatMap((draft) => {
        const cell = live.get(draft.in_channel + ':' + draft.out_channel)
        const diffs = cell === undefined
          ? [{ path: 'cell', from: 'present', to: 'missing' }]
          : diffFields(
              { gain_db: draft.gain_db, connected: draft.connected },
              { gain_db: cell.gain_db, connected: cell.connected }
            )
        return diffs.map((diff) => draft.in_channel + '→' + draft.out_channel + '.' + diff.path + ': ' + String(diff.from) + ' → ' + String(diff.to))
      })
      lastApplyError.value = t('routingV2.readbackFields', { fields: fields.slice(0, 6).join('; ') })
      applyReceipt.value = { ok: false, text: lastApplyError.value }
      ElMessage.error(lastApplyError.value)
      return false
    }
    // 滤波回读：只有 daemon 真回显了 filter 键才比对；未上线时保持本地记录（不制造假失败）
    const expectedFilters = new Map(delta.map((cell) => [cell.in_channel + ':' + cell.out_channel, cell.filter]))
    const filterMismatched = drafts.filter((draft) => {
      const cell = live.get(draft.in_channel + ':' + draft.out_channel)
      if (cell === undefined) return false
      // 老 daemon 不回该键：跳过比对，不制造假失败
      if (!Object.prototype.hasOwnProperty.call(cell, 'filter')) return false
      return diffFields(cell.filter ?? null, expectedFilters.get(draft.in_channel + ':' + draft.out_channel) ?? null).length > 0
    })
    if (filterMismatched.length > 0) {
      const fields = filterMismatched.flatMap((draft) => {
        const cell = live.get(draft.in_channel + ':' + draft.out_channel)
        const diffs = diffFields(
          cell?.filter ?? null,
          expectedFilters.get(draft.in_channel + ':' + draft.out_channel) ?? null
        )
        return diffs.map((diff) => draft.in_channel + '→' + draft.out_channel + '.filter.' + diff.path + ': ' + String(diff.from) + ' → ' + String(diff.to))
      })
      lastApplyError.value = t('routingV2.filterReadbackFields', { fields: fields.slice(0, 6).join('; ') })
      applyReceipt.value = { ok: false, text: lastApplyError.value }
      ElMessage.error(lastApplyError.value)
      return false
    }
    for (const draft of drafts) {
      if (draft.filter === undefined) continue
      const key = cellKey(draft.in_channel, draft.out_channel)
      const cell = live.get(draft.in_channel + ':' + draft.out_channel)
      const echoed = cell !== undefined && Object.prototype.hasOwnProperty.call(cell, 'filter')
      if (echoed) appliedFilters.value.delete(key)
      else if (draft.filter === null) appliedFilters.value.delete(key)
      else appliedFilters.value.set(key, draft.filter)
    }
    persistAppliedFilters()
    clearDraft()
    // 回读已经逐格比对通过：这就是「已生效（回读一致）」，界面上要能看见。
    applyReceipt.value = { ok: true, text: t('routingV2.mobileSubmitOk', { count: drafts.length }) }
    ElMessage.success(t('routingV2.toastApply', { count: drafts.length }))
    return true
  } catch (cause) {
    if (cause instanceof ApiError && cause.status === 409) {
      // D-09：load() 末尾会 clearDraft() —— 冲突后重读等于丢掉用户全部改动，
      // 必须先确认（确认框写明条数）；用户取消就保留草稿、不重读。
      const count = drafts.length
      if (!(await confirmDiscardDrafts())) {
        lastApplyError.value = t('routingV2.discardDraftsKept', { count })
        applyReceipt.value = { ok: false, text: lastApplyError.value }
        ElMessage.warning(lastApplyError.value)
        return false
      }
      await load()
      lastApplyError.value = t('routingV2.toastConflict', { reason: formatDaemonError(cause) })
      applyReceipt.value = { ok: false, text: lastApplyError.value }
      ElMessage.error(lastApplyError.value)
    } else {
      // 4xx 一律显示 daemon message（400/422 都可能在用，不硬编码状态码或 code）
      lastApplyError.value = cause instanceof ApiError ? cause.message : String(cause)
      applyReceipt.value = { ok: false, text: lastApplyError.value }
      ElMessage.error(t('routingV2.failed', { reason: lastApplyError.value }))
    }
    return false
  } finally {
    applying.value = false
  }
}

async function applyPreset(name: RoutingPresetName): Promise<void> {
  const current = matrix.value
  if (current === null || current.version === null) return
  // T367：预设是立刻写入并生效的动作（不是草稿），所以**总是**先确认：
  // 有草稿时告诉用户会丢几项，没草稿时告诉用户会立刻写入并生效。取消就一句话都不发。
  const draftCount = pending.value.size
  const texts = presetConfirmTexts(draftCount)
  try {
    await ElMessageBox.confirm(
      t(texts.messageKey, { count: draftCount }),
      t(texts.titleKey, { count: draftCount }),
      {
        type: 'warning',
        confirmButtonText: t(texts.okKey),
        cancelButtonText: t('common.cancel')
      }
    )
  } catch {
    if (draftCount > 0) ElMessage.warning(t('routingV2.discardDraftsKept', { count: draftCount }))
    return
  }
  try {
    const result = await applyRoutingPreset(client, {
      name,
      expected_version: current.version,
      request_id: requestId('preset-' + name)
    })
    matrix.value = { ...current, cells: result.cells, version: result.version ?? current.version }
    clearDraft()
    ElMessage.success(t('routingV2.toastApply', { count: result.changed ?? result.cells.length }))
  } catch (cause) {
    // B5 同类：预设应用失败也只显示裸 code，daemon message 被吞掉。
    const text = formatDaemonError(cause)
    ElMessage.error(t('routingV2.failed', { reason: text.length > 0 ? text : String(cause) }))
  }
}

const readonly = computed(() => matrix.value === null || matrix.value.version === null)

onMounted(() => {
  restoreAppliedFilters()
  void refreshStatus()
  void load()
  void loadStreamInfo()
  window.addEventListener('click', closeMenu)
})

onBeforeUnmount(() => {
  window.removeEventListener('click', closeMenu)
})
</script>

<template>
  <div class="routing-v2">
    <header class="k-pagehead">
      <h1>{{ t('routingV2.title') }}</h1>
      <div class="sub">{{ t('routingV2.sub') }}</div>
      <span class="k-spacer" />
      <span class="k-own" :class="{ 'k-own--readonly': readonly }">
        {{ readonly ? t('routingV2.readonly') : t('routingV2.editable') }}
      </span>
    </header>

    <!-- 手机：预设入口（桌面工具条在手机上整条隐藏，T48 起的手机版布局）。 -->
    <!-- 但「预设」在手机上一度没有任何入口（用户 2026-12-14 反馈「功能变少了」）。 -->
    <!-- 这里只补预设三键，撤销/提交仍在底部提交卡，确认框与桌面同一条路径（T367）。 -->
    <div v-if="isMobile" class="k-row toolbar mob-preset" data-testid="mob-presets">
      <span class="k-small k-dim">{{ t('routingV2.preset') }}</span>
      <button
        v-for="preset in PRESETS"
        :key="preset.name"
        class="k-btn k-btn--sm ghost"
        type="button"
        :disabled="readonly"
        :title="t(preset.hint)"
        @click="applyPreset(preset.name)"
      >
        {{ t(preset.key) }}
      </button>
    </div>

    <!-- 桌面工具条：手机不显示（手机的操作入口全在列表 + 底部提交卡里） -->
    <div v-if="!isMobile" class="k-row toolbar">
      <span class="k-small k-dim">{{ t('routingV2.preset') }}</span>
      <button
        v-for="preset in PRESETS"
        :key="preset.name"
        class="k-btn k-btn--sm ghost"
        type="button"
        :disabled="readonly"
        :title="t(preset.hint)"
        @click="applyPreset(preset.name)"
      >
        {{ t(preset.key) }}
      </button>
      <span class="k-spacer" />
      <button class="k-btn k-btn--sm ghost" type="button" @click="expandAll">{{ t('routingV2.expandAll') }}</button>
      <button class="k-btn k-btn--sm ghost" type="button" @click="collapseAll">{{ t('routingV2.collapseAll') }}</button>
      <button class="k-btn k-btn--sm ghost" type="button" :disabled="!hasDraft()" @click="clearDraft">
        {{ t('routingV2.revert') }}
      </button>
      <button class="k-btn k-btn--sm primary" type="button" :disabled="!hasDraft() || applying" @click="applyThroughRegistry">
        {{ t('routingV2.apply') }}
      </button>
    </div>

    <div v-if="!isMobile" class="k-kbar">
      <span class="k-kb">🖱 <b>{{ t('routingV2.kbarWheel') }}</b>{{ t('routingV2.kbarWheelRest') }}</span>
      <span class="k-kb">⌥ <b>{{ t('routingV2.kbarAlt') }}</b>{{ t('routingV2.kbarAltRest') }}</span>
      <span class="k-kb">☰ <b>{{ t('routingV2.kbarMenu') }}</b>{{ t('routingV2.kbarMenuRest') }}</span>
    </div>

    <p v-if="loading && matrix === null" class="k-small k-dim">{{ t('routingV2.loading') }}</p>
    <p v-else-if="error !== null" class="error">{{ t('routingV2.failed', { reason: error }) }}</p>

    <template v-else-if="matrix !== null">
      <!-- 顶部汇总：一条「⚠ N 条接线指向已不存在的输入」；点击过滤到孤儿（纯显示，不改数据）。 -->
      <!-- 两种布局共用：手机也能看到孤儿并一次清除。 -->
      <div
        v-if="orphans.length > 0"
        class="orphan-banner"
        role="button"
        tabindex="0"
        @click="toggleOrphanOnly"
        @keydown.enter.prevent="toggleOrphanOnly"
        @keydown.space.prevent="toggleOrphanOnly"
      >
        <span class="orphan-summary">{{ t('routingV2.orphanSummary', { count: orphanConnectedCount }) }}</span>
        <span class="orphan-switch">{{ orphanOnly ? t('routingV2.orphanFilterOff') : t('routingV2.orphanFilter') }}</span>
        <span class="k-spacer" />
        <button
          v-if="orphanConnectedCount > 0"
          class="k-btn k-btn--sm ghost"
          type="button"
          @click.stop="clearAllOrphans"
        >
          {{ t('routingV2.orphanClearAll') }}
        </button>
      </div>

      <!-- 手机（<768px）：列表式连接编辑器（矩阵在 412px 上只露一列输出、行标题吃掉 60% 宽度）。 -->
      <!-- 那是「没法编辑」，所以手机不用矩阵：按输入/按输出两种列表 + 底部面板增删改。 -->
      <div v-if="isMobile" class="k-card mobile-card">
        <RoutingMobileEditor
          :rows="mobileRows"
          :mode="mobileMode"
          :readonly="readonly"
          @update:mode="mobileMode = $event"
          @add="openPicker"
          @edit="openLinkEditor"
        />
      </div>

      <!-- 桌面（>=768px）：矩阵。matrix-card 是「铺满可用宽高」的高度链锚点（styles/v2.css 矩阵段）。 -->
      <div v-else class="k-card matrix-card">
      <div v-if="matrix.inputs.length === 0 && orphans.length === 0" class="k-empty">
        <div class="t">{{ t('routingV2.emptyTitle') }}</div>
        <div class="h">{{ t('routingV2.emptyHint') }}</div>
      </div>

      <div v-else ref="matrixWrap" class="k-mx-wrap">
        <table class="k-mx">
          <thead>
            <tr>
              <th class="gh corner">{{ t('routingV2.corner') }}</th>
              <th v-for="band in bands" :key="band.group" :colspan="band.count" class="gh">
                {{ band.label }}<span class="cnt">{{ band.count }}</span>
              </th>
            </tr>
            <tr>
              <th class="corner" />
              <th v-for="column in orderedColumns" :key="column.id" class="oh">
                <span class="dn">{{ column.index }}</span>
                <span class="lb">{{ roleText(column) }}</span>
              </th>
            </tr>
          </thead>
          <tbody>
            <template v-if="!orphanOnly">
              <template v-for="group in streams" :key="group.id">
                <tr class="grow" :class="{ open: openStreams.has(group.id) }" @click="toggleStream(group.id)">
                  <!-- 分组行横跨整表：格子本身粘不住（比滚动区还宽），所以把内容包一层 .gpin 让它钉在左缘。 -->
                  <td class="rh gname" :colspan="orderedColumns.length + 1">
                    <div class="gpin">
                      <span class="car">▸</span><b>{{ streamTitle(group) }}</b>
                      <span class="meta">{{ streamMetaText(group) }}</span>
                      <span class="sum">{{ t('routingV2.streamSum', { count: streamConnected(group) }) }}</span>
                    </div>
                  </td>
                </tr>
                <template v-if="openStreams.has(group.id)">
                  <!-- 行 key 用稳定 id（input.id）：改流宽/换槽位后不会串格 -->
                  <tr v-for="input in group.inputs" :key="input.id" class="child">
                    <td class="rh">
                      <!-- 短名为主，流名降为次行小字（超长省略号）；完整名称进 title。整列 <= 320px。 -->
                      <div class="rh-in" :title="inputTitle(input, inputSubtitle(input, streamDisplayName))">
                        <b class="rh-short">{{ inputShortName(input) }}</b>
                        <span class="rh-stream">{{ inputSubtitle(input, streamDisplayName) }}</span>
                      </div>
                      <span v-if="slotMeta(input) !== ''" class="ci slot-tag">{{ slotMeta(input) }}</span>
                    </td>
                    <td
                      v-for="column in orderedColumns"
                      :key="column.id"
                      class="c"
                      :class="{ sel: pending.has(cellKey(input.id, column.id)) }"
                      @click="onAltClick($event, input.id, column.id)"
                      @pointerdown="onCellPointerDown($event, input.id, column.id)"
                      @pointerup="cancelLongPress"
                      @pointercancel="cancelLongPress"
                      @pointerleave="cancelLongPress"
                      @wheel="onWheel($event, input.id, column.id)"
                      @contextmenu="onContextMenu($event, input.id, column.id)"
                    >
                      <span v-if="filterMark(input.id, column.id) !== ''" class="fmark" :title="filterTitle(input.id, column.id)">{{ filterMark(input.id, column.id) }}</span>
                      <b v-if="shown(input.id, column.id).connected" :class="{ n: (shown(input.id, column.id).gain ?? 0) <= -60 }">
                        {{ gainText(shown(input.id, column.id).gain, shown(input.id, column.id).connected) }}
                      </b>
                      <span v-else class="e">—</span>
                    </td>
                  </tr>
                </template>
              </template>
            </template>

            <!-- 孤儿输入：列头/行标签带 ⚠ + 原因；cell 保留可见，只提供「清除该接线」 -->
            <template v-for="group in orphanGroups" :key="'orphan-' + group.id">
              <tr class="grow orphan">
                <td class="rh gname" :colspan="orderedColumns.length + 1">
                  <div class="gpin">
                    <span class="car">▸</span><b>⚠ {{ group.label }}</b>
                    <span class="meta">{{ t('routingV2.orphanGroupMeta', { count: group.rows.length }) }}</span>
                    <span class="sum">{{ t('routingV2.orphanGroupHint') }}</span>
                  </div>
                </td>
              </tr>
              <tr v-for="row in group.rows" :key="row.id" class="child orphan">
                <td class="rh">
                  <b :title="row.id">⚠ {{ orphanLabel(row) }}</b>
                  <span v-if="orphanChannelMeta(row) !== ''" class="ci">{{ orphanChannelMeta(row) }}</span>
                  <span class="ci orphan-reason">{{ t('routingV2.orphanRowReason') }}</span>
                </td>
                <td
                  v-for="column in orderedColumns"
                  :key="column.id"
                  class="c orphan-cell"
                  :class="{ sel: pending.has(cellKey(row.id, column.id)) }"
                  @pointerdown="onCellPointerDown($event, row.id, column.id)"
                  @pointerup="cancelLongPress"
                  @pointercancel="cancelLongPress"
                  @pointerleave="cancelLongPress"
                  @contextmenu="onContextMenu($event, row.id, column.id)"
                >
                  <b v-if="shown(row.id, column.id).connected" :class="{ n: (shown(row.id, column.id).gain ?? 0) <= -60 }">
                    {{ gainText(shown(row.id, column.id).gain, shown(row.id, column.id).connected) }}
                  </b>
                  <span v-else class="e">—</span>
                  <button
                    v-if="shown(row.id, column.id).connected"
                    class="orphan-clear"
                    type="button"
                    :title="t('routingV2.orphanClearCell')"
                    :aria-label="t('routingV2.orphanClearCell')"
                    @click.stop="clearOrphanCell(row.id, column.id)"
                  >
                    ✕
                  </button>
                </td>
              </tr>
            </template>

            <!-- 输出也已不存在的孤儿接线：列不在矩阵里，单独列出并允许清除 -->
            <tr
              v-for="cell in orphanOffGrid"
              :key="'offgrid-' + cell.in_channel + '|' + cell.out_channel"
              class="child orphan"
            >
              <td class="rh">
                <b>⚠ {{ cell.in_channel }}</b>
                <span class="ci orphan-reason">{{ t('routingV2.orphanOffGridReason', { output: cell.out_channel }) }}</span>
              </td>
              <td :colspan="orderedColumns.length" class="c orphan-cell">
                <b v-if="shown(cell.in_channel, cell.out_channel).connected" class="n">
                  {{ gainText(shown(cell.in_channel, cell.out_channel).gain, shown(cell.in_channel, cell.out_channel).connected) }}
                </b>
                <span v-else class="e">—</span>
                <button
                  v-if="shown(cell.in_channel, cell.out_channel).connected"
                  class="orphan-clear"
                  type="button"
                  :title="t('routingV2.orphanClearCell')"
                  :aria-label="t('routingV2.orphanClearCell')"
                  @click.stop="clearOrphanCell(cell.in_channel, cell.out_channel)"
                >
                  ✕
                </button>
              </td>
            </tr>
          </tbody>
        </table>
      </div>

      <ChangeList :items="changeItems" />

      <div class="k-between k-small footer">
        <span class="k-muted">{{ t('routingV2.draft', { count: pending.size }) }}</span>
        <span class="k-mono">
          {{ t('routingV2.summary', { streams: streams.length, channels: matrix.inputs.length, outputs: matrix.outputs.length }) }}
        </span>
      </div>
      </div>

      <!-- 手机：变更清单 + 提交。草稿语义与桌面完全一致：点「提交」才下发。 -->
      <!-- 写请求由共享 ApiClient 发出（会话 Cookie + X-KHAEN-CSRF），提交后逐格回读核对。 -->
      <div v-if="isMobile" class="k-card commit-card" data-testid="commit-card">
        <div class="k-row commit-head">
          <b class="k-small">{{ t('routingV2.draft', { count: pending.size }) }}</b>
          <span class="k-spacer" />
          <button
            class="k-btn ghost"
            type="button"
            :disabled="!hasDraft() || applying"
            @click="clearDraft"
          >
            {{ t('routingV2.revert') }}
          </button>
          <button
            class="k-btn primary"
            type="button"
            data-testid="commit-apply"
            :disabled="!hasDraft() || applying || readonly"
            @click="applyThroughRegistry"
          >
            {{ t('routingV2.mobileSubmit') }}
          </button>
        </div>
        <ChangeList :items="changeItems" :open="true" />
        <p
          v-if="applyReceipt !== null"
          class="receipt"
          :class="{ 'receipt--bad': !applyReceipt.ok }"
          role="status"
          data-testid="apply-receipt"
        >
          {{ applyReceipt.text }}
        </p>
      </div>
    </template>

    <!-- 手机：添加连接选择器（多选对端 → 逐条设增益） -->
    <ConnectionPickerSheet
      v-if="picker !== null"
      :title="pickerTitle"
      :candidates="pickerCandidates"
      :initial-gain-db="0"
      @close="closePicker"
      @confirm="confirmPicker"
    />

    <!-- 手机：编辑已有连接（增益滑杆 + 断开 + 当前值回读） -->
    <ConnectionEditSheet
      v-if="linkEditor !== null"
      :title="linkEditorTitle"
      :readback-text="linkEditorReadback"
      :gain-db="linkEditorGain"
      :connected="linkEditorConnected"
      :filter="linkEditorFilter"
      :cached-filter="linkEditorCachedFilter"
      :plan-rate="planRate"
      @close="closeLinkEditor"
      @save="saveLink"
    />

    <Sheet
      v-if="sheet !== null"
      :title="sheetTitle()"
      :close-label="t('routingV2.sheetClose')"
      @close="closeSheet"
    >
      <label class="sheet-field">
        <span>{{ t('routingV2.sheetGain') }}</span>
        <b class="k-mono">{{ sheetGainLabel() }} dB</b>
      </label>
      <input
        class="sheet-slider"
        type="range"
        min="-60"
        max="0"
        step="0.5"
        :value="clamp(sheet.gain)"
        :aria-label="t('routingV2.sheetGain')"
        @input="onSheetGainSlider"
      />
      <label class="sheet-field">
        <span>{{ t('routingV2.sheetGainNumber') }}</span>
        <input
          type="text"
          inputmode="decimal"
          autocomplete="off"
          :value="sheet.gainText"
          :aria-label="t('routingV2.sheetGainNumber')"
          data-testid="sheet-gain-number"
          @input="onSheetGainInput"
        />
      </label>
      <p v-if="sheetGainNotice() !== null" class="field-error" role="status" data-testid="sheet-gain-notice">
        {{ sheetGainNotice() }}
      </p>

      <div class="sheet-divider">{{ t('routingV2.sheetFilter') }}</div>
      <div class="sheet-grid">
        <!-- 显式开关：关掉 = 不启用（写 filter:null），不再用「频率留空」暗示；已填字段保留。 -->
        <label class="sheet-field filter-switch">
          <span>{{ t('routingV2.filterEnabled') }}</span>
          <input
            v-model="sheet.filterEnabled"
            type="checkbox"
            role="switch"
            :aria-checked="sheet.filterEnabled ? 'true' : 'false'"
            :aria-label="t('routingV2.filterEnabled')"
            data-testid="sheet-filter-enabled"
            @change="onSheetFilterToggle"
          />
        </label>
        <p v-if="!sheet.filterEnabled" class="k-small k-dim">{{ t('routingV2.filterDisabledHint') }}</p>
        <label class="sheet-field">
          <span>{{ t('routingV2.filterKind') }}</span>
          <select v-model="sheet.kind" :disabled="!sheet.filterEnabled">
            <option value="low_cut">{{ t('routingV2.lowCut') }}</option>
            <option value="high_cut">{{ t('routingV2.highCut') }}</option>
          </select>
        </label>
        <label class="sheet-field">
          <span>{{ t('routingV2.freqHz') }}</span>
          <input
            v-model="sheet.hz"
            data-testid="sheet-hz"
            type="number"
            min="0"
            step="any"
            inputmode="decimal"
            placeholder="Hz"
            :disabled="!sheet.filterEnabled"
            @focus="sheetHzError = null"
            @change="onSheetHzChange"
            @blur="onSheetHzChange"
          />
        </label>
        <p v-if="sheetHzError !== null" class="field-error" role="alert" data-testid="sheet-hz-error">{{ sheetHzError }}</p>
        <label class="sheet-field">
          <span>{{ t('routingV2.filterAlgo') }}</span>
          <select :value="sheet.algo" :disabled="!sheet.filterEnabled" @change="onSheetAlgoChange">
            <option v-for="algo in FILTER_ALGOS" :key="algo" :value="algo">{{ algo }}</option>
          </select>
        </label>
        <label v-if="sheet.algo === 'FIR'" class="sheet-field">
          <span>{{ t('routingV2.filterTaps') }}</span>
          <input
            :value="sheet.taps"
            type="text"
            inputmode="numeric"
            autocomplete="off"
            data-testid="sheet-taps"
            :disabled="!sheet.filterEnabled"
            @input="sheet.taps = ($event.target as HTMLInputElement).value"
          />
        </label>
        <p v-if="sheetTapsError !== null" class="field-error" role="alert">{{ sheetTapsError }}</p>
      </div>
      <p v-if="sheet.filterEnabled" class="k-small k-dim">{{ t('routingV2.filterTwinHint') }}</p>
      <p class="k-small k-dim">{{ t('routingV2.sheetApplyHint') }}</p>

      <template #actions>
        <button type="button" class="k-btn ghost" @click="sheetToggleConnect">
          {{ sheet.connected ? t('routingV2.sheetDisconnect') : t('routingV2.sheetRestore') }}
        </button>
        <button type="button" class="k-btn primary" :disabled="applying" data-testid="sheet-apply" @click="sheetApply">
          {{ t('routingV2.sheetApply') }}
        </button>
        <button type="button" class="k-btn ghost" @click="closeSheet">{{ t('routingV2.sheetClose') }}</button>
      </template>
    </Sheet>

    <div
      v-if="menu !== null"
      class="ctxmenu"
      :style="{ left: menu.x + 'px', top: menu.y + 'px' }"
      @click.stop
    >
      <div class="ctxfilter">
        <template v-if="menuStage === 'menu'">
          <button type="button" class="primary" @click="menuOpenFilterEditor">{{ t('routingV2.setFilter') }}…</button>
          <button type="button" @click="menuClearFilter">{{ t('routingV2.filterClear') }}</button>
        </template>
        <template v-else>
          <div class="row filter-switch filter-switch--menu">
            <span>{{ t('routingV2.filterEnabled') }}</span>
            <input
              v-model="menuFilterEnabled"
              type="checkbox"
              role="switch"
              :aria-checked="menuFilterEnabled ? 'true' : 'false'"
              :aria-label="t('routingV2.filterEnabled')"
              data-testid="menu-filter-enabled"
            />
          </div>
          <p v-if="!menuFilterEnabled" class="hint">{{ t('routingV2.filterDisabledHint') }}</p>
          <div class="row">
            <span>{{ t('routingV2.filterKind') }}</span>
            <select v-model="menuKind" :disabled="!menuFilterEnabled">
              <option value="low_cut">{{ t('routingV2.lowCut') }}</option>
              <option value="high_cut">{{ t('routingV2.highCut') }}</option>
            </select>
          </div>
          <div class="row">
            <span>{{ t('routingV2.freqHz') }}</span>
            <input v-model="menuHz" type="number" min="0" step="any" placeholder="Hz" inputmode="decimal" :disabled="!menuFilterEnabled" />
          </div>
          <div class="row">
            <span>{{ t('routingV2.filterAlgo') }}</span>
            <select v-model="menuAlgo" :disabled="!menuFilterEnabled">
              <option v-for="algo in FILTER_ALGOS" :key="algo" :value="algo">{{ algo }}</option>
            </select>
          </div>
          <div v-if="menuAlgo === 'FIR'" class="row">
            <span>{{ t('routingV2.filterTaps') }}</span>
            <input v-model="menuTaps" type="number" min="1" step="1" :disabled="!menuFilterEnabled" />
          </div>
          <p v-if="menuFilterError !== null" class="hint err" role="alert">{{ menuFilterError }}</p>
          <p v-if="menuFilterEnabled" class="hint">{{ t('routingV2.filterTwinHint') }}</p>
          <div class="row actions">
            <button type="button" class="primary" @click="menuSaveFilter">{{ t('routingV2.filterSave') }}</button>
            <button type="button" @click="menuStage = 'menu'">{{ t('routingV2.filterBack') }}</button>
          </div>
        </template>
      </div>
      <button type="button" @click="menuDisconnect">{{ t('routingV2.menuDisconnect') }}</button>
      <button type="button" @click="menuSetGain(0)">{{ t('routingV2.menuZero') }}</button>
      <button type="button" @click="menuSetGain(-60)">{{ t('routingV2.menuMute') }}</button>
    </div>
  
</div>
</template>

<style scoped>
.fmark { position: absolute; top: 2px; right: 3px; font-size: 9px; line-height: 1; padding: 1px 3px; border-radius: 4px; background: var(--khaen-chip); color: var(--khaen-accent); }
.c { position: relative; }

/* 孤儿输入：只读展示 + 逐格「清除该接线」；绝不自动接到同 slot 的其它输入 */
.orphan-banner {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 8px;
  margin-bottom: 10px;
  padding: 8px 12px;
  border-radius: var(--khaen-radius-table);
  border: 1px solid var(--khaen-warn-line);
  background: var(--khaen-warn-bg);
  color: var(--khaen-warn-text);
  font-size: var(--khaen-font-small);
  cursor: pointer;
}
.orphan-banner:focus-visible { outline: 2px solid var(--khaen-accent); outline-offset: 2px; }
.k-mx td.rh b, .k-mx td.rh .ci { white-space: nowrap; }
.orphan-warn { font-weight: 700; }
.orphan-summary { font-weight: 600; }
.orphan-switch { text-decoration: underline; text-underline-offset: 2px; }
.orphan-banner .k-btn { margin-left: auto; }
tr.orphan .gname { color: var(--khaen-warn-text); }
tr.child.orphan td.rh { color: var(--khaen-warn-text); }
.orphan-reason { display: block; margin-top: 2px; font-size: var(--khaen-font-micro-xs); color: var(--khaen-text-muted); }
.slot-tag { color: var(--khaen-text-muted); }
.orphan-cell { opacity: 0.9; }
.orphan-clear {
  position: absolute;
  top: 1px;
  right: 2px;
  min-width: 22px;
  min-height: 22px;
  padding: 0 4px;
  border: 1px solid var(--khaen-warn-line);
  border-radius: 6px;
  background: var(--khaen-warn-bg);
  color: var(--khaen-warn-text);
  font-size: 11px;
  line-height: 1;
  cursor: pointer;
}
.orphan-clear:hover { filter: brightness(1.15); }
@media (pointer: coarse) {
  .orphan-clear { min-width: 32px; min-height: 32px; font-size: 14px; }
}
.ctxfilter { border-top: 1px solid var(--khaen-line); margin-top: 4px; padding-top: 4px; display: grid; gap: 4px; max-width: 260px; }
.ctxfilter .row { display: flex; align-items: center; gap: 4px; }
.ctxfilter .row span { min-width: 40px; font-size: 11px; color: var(--khaen-muted); }
.ctxfilter input, .ctxfilter select { width: 70px; background: var(--khaen-chip); color: var(--khaen-text); border: 1px solid var(--khaen-line); border-radius: 4px; font-size: 11px; padding: 2px 4px; }
.ctxfilter .actions { flex-wrap: wrap; }
.ctxfilter .actions button { background: var(--khaen-chip); color: var(--khaen-text); border: 1px solid var(--khaen-line); border-radius: 4px; font-size: 11px; padding: 2px 6px; cursor: pointer; }
.ctxfilter .hint { margin: 0; font-size: 10px; color: var(--khaen-muted); line-height: 1.3; }
.routing-v2 {
  display: flex;
  flex-direction: column;
}

.toolbar {
  flex-wrap: wrap;
  margin-bottom: 12px;
  gap: 10px;
}

.corner {
  text-align: left;
  padding-left: 10px;
  min-width: 150px;
}

.k-mx thead tr:first-child th.gh {
  color: var(--khaen-text-secondary);
}

.cnt {
  margin-left: 6px;
  color: var(--khaen-text-muted);
  font-size: var(--khaen-font-micro-xs);
}

.footer {
  margin-top: 10px;
}

.error {
  margin: 0;
  font-size: var(--khaen-font-small);
  color: var(--khaen-danger);
}

.ctxmenu {
  position: fixed;
  z-index: 3000;
  min-width: 150px;
  padding: 6px;
  display: flex;
  flex-direction: column;
  gap: 2px;
  background: var(--khaen-panel);
  border: 1px solid var(--khaen-border-strong);
  border-radius: 10px;
  box-shadow: 0 8px 24px rgba(0, 0, 0, 0.45);
}

.ctxmenu button {
  padding: 8px 10px;
  text-align: left;
  border: 0;
  border-radius: 7px;
  background: transparent;
  color: var(--khaen-text);
  font-size: var(--khaen-font-small);
  cursor: pointer;
}

.ctxmenu button:hover {
  background: var(--khaen-panel-hover);
}

.mobile-hint {
  margin: 0 0 10px;
  padding: 8px 12px;
  border-radius: var(--khaen-radius-table);
  background: var(--khaen-warn-bg);
  border: 1px solid var(--khaen-warn-line);
  color: var(--khaen-warn-text);
  font-size: var(--khaen-font-small);
}


@media (pointer: coarse) {
  .k-mx-wrap {
    overflow: auto;
    -webkit-overflow-scrolling: touch;
  }
  .k-mx tr.child td.c {
    min-width: 44px;
    min-height: 44px;
    touch-action: manipulation;
  }
}

@media (max-width: 767px) {
  .routing-v2 {
    padding: 0;
  }

  .routing-v2 .k-pagehead {
    margin-bottom: 12px;
  }

  .routing-v2 .k-pagehead .sub {
    display: none;
  }

  .toolbar {
    gap: 8px;
  }

  .toolbar .k-btn {
    min-height: 44px;
  }

  /* 矩阵自身横向滚动，页面不整体溢出 */
  .k-mx-wrap {
    max-width: 100%;
    max-height: 62vh;
    overflow: auto;
    -webkit-overflow-scrolling: touch;
  }

  /* 行标题列钉住由 styles/v2.css 的 sticky 规则负责（这里只调窄屏尺寸）。 */
  .k-mx tr.child td.c {
    min-width: 44px;
    min-height: 44px;
    touch-action: manipulation;
  }

  .fmark {
    font-size: 10px;
    top: 1px;
    right: 2px;
  }

  .k-mx tr.child td.c {
    width: 56px;
    height: 44px;
    font-size: 13px;
  }

  .k-mx td.rh {
    min-width: 150px;
    max-width: 180px;
  }

  .k-mx tr.child.orphan td.rh {
    min-width: 170px;
    max-width: 200px;
  }
}
.sheet-field {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  font-size: var(--khaen-font-small);
  color: var(--khaen-text-secondary);
}

/* 显式「启用滤波 / 分频」开关（2026-12-13 用户要求）：触控高度 44px，轨道 48×26。
 * 关掉只改这个布尔值：频率/类型/算法/抽头全部保留，下次打开还在。 */
.filter-switch {
  min-height: 44px;
}

.filter-switch input[type='checkbox'] {
  appearance: none;
  -webkit-appearance: none;
  flex: none;
  width: 48px;
  height: 26px;
  margin: 0;
  border-radius: 999px;
  border: 1px solid var(--khaen-border-strong);
  background: var(--khaen-chip);
  position: relative;
  cursor: pointer;
  transition: background 0.15s, border-color 0.15s;
}

.filter-switch input[type='checkbox']::after {
  content: '';
  position: absolute;
  top: 3px;
  left: 3px;
  width: 18px;
  height: 18px;
  border-radius: 50%;
  background: var(--khaen-text-muted);
  transition: transform 0.15s, background 0.15s;
}

.filter-switch input[type='checkbox']:checked {
  background: var(--khaen-accent);
  border-color: var(--khaen-accent);
}

.filter-switch input[type='checkbox']:checked::after {
  transform: translateX(22px);
  background: #fff;
}

.filter-switch input[type='checkbox']:focus-visible {
  outline: 2px solid var(--khaen-accent);
  outline-offset: 2px;
}

.filter-switch input[type='checkbox']:disabled {
  opacity: 0.5;
  cursor: not-allowed;
}

/* 右键菜单较窄：同一开关压到 40×24，仍可点。 */
.filter-switch--menu input[type='checkbox'] {
  width: 40px;
  height: 24px;
}

.filter-switch--menu input[type='checkbox']::after {
  width: 16px;
  height: 16px;
}

.filter-switch--menu input[type='checkbox']:checked::after {
  transform: translateX(16px);
}

/* 菜单里的校验错误用危险色（.hint 本身是中性灰）。 */
.ctxfilter .hint.err {
  color: var(--khaen-danger, #f87171);
}

.field-error {
  margin: 0;
  font-size: 12px;
  color: var(--khaen-danger, #f87171);
}
.sheet-slider {
  width: 100%;
  height: 44px;
  accent-color: var(--khaen-accent);
}
.sheet-divider {
  margin-top: 4px;
  font-size: var(--khaen-font-small);
  color: var(--khaen-text-secondary);
  border-top: 1px solid var(--khaen-border);
  padding-top: 8px;
}
.sheet-grid {
  display: grid;
  gap: 8px;
}
.sheet-field select {
  width: 140px;
  height: 44px;
  padding: 0 10px;
  border-radius: 12px;
  border: 1px solid var(--khaen-border-strong);
  background: var(--khaen-bg);
  color: var(--khaen-text);
}
.sheet-field input {
  width: 120px;
  height: 44px;
  padding: 0 12px;
  border-radius: 12px;
  border: 1px solid var(--khaen-border-strong);
  background: var(--khaen-bg);
  color: var(--khaen-text);
  font-family: var(--khaen-font-mono);
  text-align: right;
}
/* ------------------------------- 手机（<768px）列表式连接编辑器：变更清单 + 提交 */
.mobile-card {
  padding: 12px;
  min-width: 0;
  max-width: 100%;
}

.commit-card {
  margin-top: 12px;
  display: flex;
  flex-direction: column;
  gap: 10px;
  min-width: 0;
  max-width: 100%;
}

.commit-head {
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
}

.commit-head .k-btn {
  min-height: 44px;
}

.receipt {
  margin: 0;
  font-size: 13px;
  line-height: 1.5;
  color: var(--khaen-success);
  overflow-wrap: anywhere;
}

.receipt--bad {
  color: var(--khaen-danger, #f87171);
}

/* --------------------------- 桌面矩阵行标题列：短名 + 次行流名，整列不超过 320px */
.k-mx td.rh {
  width: 320px;
  max-width: 320px;
}

.rh-in {
  display: flex;
  flex-direction: column;
  align-items: flex-start;
  gap: 1px;
  max-width: 286px;
  min-width: 0;
}

.rh-short {
  flex: none;
  font-family: var(--khaen-font-mono);
}

.rh-stream {
  max-width: 100%;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-size: var(--khaen-font-micro-xs);
  line-height: 1.25;
  color: var(--khaen-text-muted);
}

.routing-v2 {
  min-width: 0;
  max-width: 100%;
}
</style>
