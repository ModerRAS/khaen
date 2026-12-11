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
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { ElMessage } from 'element-plus'
import { ApiError } from '@/api/client'
import { apiClient } from '@/stores/session'
import {
  applyRoutingPreset,
  fetchRouting,
  writeCellsRebase,
  type RoutingCell,
  type RoutingMatrix,
  type RoutingPresetName
} from '@/api/routingMatrix'
import { fetchChannelAttrs } from '@/api/channelAttrs'
import Sheet from '@/components/Sheet.vue'
import ChangeList from '@/components/ChangeList.vue'
import { setPendingLayer, clearPendingLayer } from '@/stores/pending'
import { createAes67Api } from '@/api/aes67'
import { useViewport } from '@/composables/useViewport'

const { t, te } = useI18n({ useScope: 'global' })
const client = apiClient
const { isMobile } = useViewport()

const matrix = ref<RoutingMatrix | null>(null)
const roles = ref(new Map<string, string>())
const loading = ref(false)
const error = ref<string | null>(null)
const applying = ref(false)
const openStreams = ref(new Set<string>())

interface PendingCell {
  in_channel: string
  out_channel: string
  gain_db: number
  connected: boolean
  /** 交点滤波（契约待 daemon 定；字段名与类型先按 HPF/LPF 通用名，集中在本文件，契约到手只改这里） */
  hpf_hz?: number | null
  hpf_type?: string | null
  lpf_hz?: number | null
  lpf_type?: string | null
}

const FILTER_KINDS = ['LR2', 'LR4', 'LR8', 'BW1', 'BW2', 'BW4', 'BUT6', 'BUT8'] as const

function defaultFilters(): { hpf_hz: number | null; hpf_type: string | null; lpf_hz: number | null; lpf_type: string | null } {
  return { hpf_hz: null, hpf_type: null, lpf_hz: null, lpf_type: null }
}

/** 服务端回显的交点滤波（契约未定期间 daemon 可能没有这些字段，缺省即 null）。 */
function serverCellFilters(input: string, output: string): { hpf_hz: number | null; hpf_type: string | null; lpf_hz: number | null; lpf_type: string | null } {
  const hit = matrix.value?.cells.find((cell) => cell.in_channel === input && cell.out_channel === output) as
    | (Record<string, unknown> & { in_channel?: string; out_channel?: string })
    | undefined
  const num = (value: unknown): number | null => (typeof value === 'number' && Number.isFinite(value) ? value : null)
  const str = (value: unknown): string | null => (typeof value === 'string' && value.length > 0 ? value : null)
  return {
    hpf_hz: num(hit?.hpf_hz),
    hpf_type: str(hit?.hpf_type),
    lpf_hz: num(hit?.lpf_hz),
    lpf_type: str(hit?.lpf_type)
  }
}

/**
 * 已应用滤波的本地记录：daemon 尚未给交点滤波契约（字段名待定），
 * 解析层会丢掉未知字段，所以标记暂时靠这份记录；契约到手后改读服务端回显并删掉这段。
 */
const FILTER_CACHE_KEY = ['khaen', 'filters', 'v1', 'routing'].join('.')
const appliedFilters = ref(new Map<string, { hpf_hz: number | null; hpf_type: string | null; lpf_hz: number | null; lpf_type: string | null }>())

function persistAppliedFilters(): void {
  try {
    const rows = [...appliedFilters.value.entries()].map(([key, value]) => [key, value] as const)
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
    const next = new Map<string, { hpf_hz: number | null; hpf_type: string | null; lpf_hz: number | null; lpf_type: string | null }>()
    for (const row of parsed) {
      if (!Array.isArray(row) || typeof row[0] !== 'string') continue
      const value = row[1] as Record<string, unknown>
      next.set(row[0], {
        hpf_hz: typeof value?.hpf_hz === 'number' ? value.hpf_hz : null,
        hpf_type: typeof value?.hpf_type === 'string' ? value.hpf_type : null,
        lpf_hz: typeof value?.lpf_hz === 'number' ? value.lpf_hz : null,
        lpf_type: typeof value?.lpf_type === 'string' ? value.lpf_type : null
      })
    }
    if (next.size > 0) appliedFilters.value = next
  } catch {
    // 坏记录忽略
  }
}

/** 交点的滤波 = 草稿优先，其次本地已应用记录，最后服务端回显（契约后有值就用它）。 */
function cellFilters(input: string, output: string): { hpf_hz: number | null; hpf_type: string | null; lpf_hz: number | null; lpf_type: string | null } {
  const key = cellKey(input, output)
  const draft = pending.value.get(key)
  const applied = appliedFilters.value.get(key)
  const server = serverCellFilters(input, output)
  return {
    hpf_hz: draft !== undefined ? draft.hpf_hz ?? null : applied?.hpf_hz ?? server.hpf_hz,
    hpf_type: draft !== undefined ? draft.hpf_type ?? null : applied?.hpf_type ?? server.hpf_type,
    lpf_hz: draft !== undefined ? draft.lpf_hz ?? null : applied?.lpf_hz ?? server.lpf_hz,
    lpf_type: draft !== undefined ? draft.lpf_type ?? null : applied?.lpf_type ?? server.lpf_type
  }
}

function filterMark(input: string, output: string): string {
  const filters = cellFilters(input, output)
  const hasH = filters.hpf_hz !== null && filters.hpf_hz > 0
  const hasL = filters.lpf_hz !== null && filters.lpf_hz > 0
  return hasH && hasL ? 'HP+LP' : hasH ? 'HP' : hasL ? 'LP' : ''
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

const DRAFT_KEY = ['khaen', 'draft', 'v1', 'routing'].join('.')

/** 草稿落 localStorage（仅本地草稿，不代表设备已写）。 */
function persistDraft(): void {
  try {
    const cells = [...pending.value.values()].map((cell) => ({ i: cell.in_channel, o: cell.out_channel, g: cell.gain_db, c: cell.connected, h: cell.hpf_hz ?? null, ht: cell.hpf_type ?? null, l: cell.lpf_hz ?? null, lt: cell.lpf_type ?? null }))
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
      const c = item as { i?: unknown; o?: unknown; g?: unknown; c?: unknown; h?: unknown; ht?: unknown; l?: unknown; lt?: unknown }
      if (typeof c.i !== 'string' || typeof c.o !== 'string' || typeof c.g !== 'number' || typeof c.c !== 'boolean') continue
      next.set(cellKey(c.i, c.o), { in_channel: c.i, out_channel: c.o, gain_db: c.g, connected: c.c, hpf_hz: typeof c.h === 'number' ? c.h : null, hpf_type: typeof c.ht === 'string' ? c.ht : null, lpf_hz: typeof c.l === 'number' ? c.l : null, lpf_type: typeof c.lt === 'string' ? c.lt : null })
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
    ...defaultFilters(),
    ...(previous ?? {}),
    ...next,
    in_channel: next.in_channel,
    out_channel: next.out_channel,
    gain_db: next.gain_db,
    connected: next.connected
  })
  pending.value = copy
  persistDraft()
}

function clearDraft(): void {
  pending.value = new Map()
  persistDraft()
}

/* ------------------------------------------------------------ 行：按流 */

interface StreamGroup {
  id: string
  label: string
  source: string
  inputs: Array<{ id: string; label: string; index: number | null }>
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

const streams = computed<StreamGroup[]>(() => {
  const groups = new Map<string, StreamGroup>()
  for (const input of matrix.value?.inputs ?? []) {
    const source = input.source ?? ''
    const streamId = source.includes(':') ? source.slice(0, source.lastIndexOf(':')) : source
    const id = streamId.length > 0 ? streamId : 'content'
    const existing = groups.get(id)
    const entry = { id: input.id, label: input.label ?? input.id, index: null as number | null }
    if (existing) {
      existing.inputs.push(entry)
    } else {
      groups.set(id, {
        id,
        label: id === 'content' ? t('routingV2.noStream') : id,
        source,
        inputs: [entry]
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
  const next = new Set(openStreams.value)
  if (next.has(id)) {
    next.delete(id)
  } else {
    next.add(id)
  }
  openStreams.value = next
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
    const inputLabel = matrix.value?.inputs.find((input) => input.id === cell.in_channel)?.label ?? cell.in_channel
    const column = orderedColumns.value.find((item) => item.id === cell.out_channel)
    const outLabel = column === undefined ? cell.out_channel : `${column.index} ${column.label}`
    items.push({
      key,
      label: `${inputLabel} → ${outLabel}`,
      from: before.connected ? `${(before.gain ?? 0).toFixed(1)} dB` : t('routingV2.unconnected'),
      to: cell.connected ? `${cell.gain_db.toFixed(1)} dB` : t('routingV2.unconnected')
    })
    const where = outLabel
    const hz = (value: number | null | undefined): string => (value === null || value === undefined || value <= 0 ? t('common.dash') : String(value) + ' Hz')
    if ((cell.hpf_hz ?? null) !== null) {
      items.push({ key: key + '.hpf', label: where + ' · ' + t('routingV2.filterHpf'), from: t('common.dash'), to: hz(cell.hpf_hz) + (cell.hpf_type === null || cell.hpf_type === undefined ? '' : ' · ' + cell.hpf_type) })
    }
    if ((cell.lpf_hz ?? null) !== null) {
      items.push({ key: key + '.lpf', label: where + ' · ' + t('routingV2.filterLpf'), from: t('common.dash'), to: hz(cell.lpf_hz) + (cell.lpf_type === null || cell.lpf_type === undefined ? '' : ' · ' + cell.lpf_type) })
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

function onCellClick(input: string, output: string): void {
  const current = shown(input, output)
  if (!current.connected) {
    markDraft({ in_channel: input, out_channel: output, gain_db: 0, connected: true })
  }
}

function onWheel(event: WheelEvent, input: string, output: string): void {
  // 触屏没有滚轮语义：手机上靠点开面板输入，避免误触改增益。
  if (isMobile.value) {
    return
  }
  event.preventDefault()
  adjust(input, output, event.deltaY < 0 ? 0.5 : -0.5)
}

function onAltClick(event: MouseEvent, input: string, output: string): void {
  if (isMobile.value) {
    openSheet(input, output)
    return
  }
  if (!event.altKey) {
    onCellClick(input, output)
    return
  }
  const current = shown(input, output)
  if (!current.connected) {
    return
  }
  markDraft({ in_channel: input, out_channel: output, gain_db: current.gain ?? 0, connected: false })
}

const menu = ref<{ x: number; y: number; input: string; output: string } | null>(null)

/** 手机端：点格子弹出面板（代替滚轮调增益 / Alt 断开 / 右键菜单）。 */
const sheet = ref<{ input: string; output: string; gain: number } | null>(null)

function openSheet(input: string, output: string): void {
  const current = shown(input, output)
  sheet.value = { input, output, gain: current.connected ? current.gain ?? 0 : 0 }
}

function closeSheet(): void {
  sheet.value = null
}

function sheetConnect(): void {
  const target = sheet.value
  if (target === null) return
  markDraft({ in_channel: target.input, out_channel: target.output, gain_db: clamp(target.gain), connected: true })
  sheet.value = null
}

function sheetDisconnect(): void {
  const target = sheet.value
  if (target === null) return
  const current = shown(target.input, target.output)
  if (current.connected) {
    markDraft({ in_channel: target.input, out_channel: target.output, gain_db: current.gain ?? 0, connected: false })
  }
  sheet.value = null
}

function clamp(value: number): number {
  return Math.min(0, Math.max(-60, Math.round(value * 10) / 10))
}

const menuHpf = ref('')
const menuHpfType = ref('')
const menuLpf = ref('')
const menuLpfType = ref('')

function onContextMenu(event: MouseEvent, input: string, output: string): void {
  event.preventDefault()
  menu.value = { x: event.clientX, y: event.clientY, input, output }
  const filters = cellFilters(input, output)
  menuHpf.value = filters.hpf_hz === null ? '' : String(filters.hpf_hz)
  menuHpfType.value = filters.hpf_type ?? ''
  menuLpf.value = filters.lpf_hz === null ? '' : String(filters.lpf_hz)
  menuLpfType.value = filters.lpf_type ?? ''
}

/** 右键菜单里保存交点滤波：低切必须小于低通；空=不启用。 */
function menuSaveFilters(): void {
  const target = menu.value
  if (target === null) return
  const read = (raw: string | number): number | null => {
    const text = typeof raw === 'number' ? String(raw) : raw.trim()
    if (text === '') return null
    const value = Number(text)
    return Number.isFinite(value) && value >= 0 ? value : Number.NaN
  }
  const hpf = read(menuHpf.value)
  const lpf = read(menuLpf.value)
  if (Number.isNaN(hpf) || Number.isNaN(lpf)) {
    ElMessage.error(t('routingV2.filterInvalidNumber'))
    return
  }
  if (hpf !== null && lpf !== null && hpf > 0 && lpf > 0 && hpf >= lpf) {
    ElMessage.error(t('routingV2.filterInvalid'))
    return
  }
  const current = shown(target.input, target.output)
  const existing = pending.value.get(cellKey(target.input, target.output))
  markDraft({
    in_channel: target.input,
    out_channel: target.output,
    gain_db: current.gain ?? 0,
    connected: current.connected,
    hpf_hz: hpf,
    hpf_type: menuHpfType.value === '' ? null : menuHpfType.value,
    lpf_hz: lpf,
    lpf_type: menuLpfType.value === '' ? null : menuLpfType.value,
    ...(existing === undefined ? {} : {})
  })
  menu.value = null
}

function menuClearFilters(): void {
  const target = menu.value
  if (target === null) return
  const current = shown(target.input, target.output)
  markDraft({
    in_channel: target.input,
    out_channel: target.output,
    gain_db: current.gain ?? 0,
    connected: current.connected,
    ...defaultFilters()
  })
  menu.value = null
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

/* ------------------------------------------------------------- 数据 */

async function load(): Promise<void> {
  loading.value = true
  error.value = null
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
    openStreams.value = new Set(routing.inputs.length > 0 ? [streams.value[0]?.id ?? ''] : [])
    clearDraft()
  } catch (cause) {
    matrix.value = null
    error.value = cause instanceof ApiError ? cause.code : String(cause)
  } finally {
    loading.value = false
  }
  restoreDraft()
}

function requestId(tag: string): string {
  return tag + '-' + String(Date.now()) + '-' + Math.random().toString(36).slice(2, 8)
}

const lastApplyError = ref<string | null>(null)

async function apply(): Promise<boolean> {
  const drafts = [...pending.value.values()]
  if (drafts.length === 0) {
    return true
  }
  lastApplyError.value = null
  applying.value = true
  try {
    const delta: Array<RoutingCell & { hpf_hz?: number | null; hpf_type?: string | null; lpf_hz?: number | null; lpf_type?: string | null }> = drafts.map((cell) => ({
      in_channel: cell.in_channel,
      out_channel: cell.out_channel,
      gain_db: cell.gain_db,
      connected: cell.connected,
      hpf_hz: cell.hpf_hz ?? null,
      hpf_type: cell.hpf_type ?? null,
      lpf_hz: cell.lpf_hz ?? null,
      lpf_type: cell.lpf_type ?? null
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
      lastApplyError.value = t('routingV2.readbackMismatch', { count: mismatched.length })
      ElMessage.error(lastApplyError.value)
      return false
    }
    for (const draft of drafts) {
      const key = cellKey(draft.in_channel, draft.out_channel)
      appliedFilters.value.set(key, {
        hpf_hz: draft.hpf_hz ?? null,
        hpf_type: draft.hpf_type ?? null,
        lpf_hz: draft.lpf_hz ?? null,
        lpf_type: draft.lpf_type ?? null
      })
    }
    persistAppliedFilters()
    clearDraft()
    ElMessage.success(t('routingV2.toastApply', { count: drafts.length }))
    return true
  } catch (cause) {
    if (cause instanceof ApiError && cause.status === 409) {
      ElMessage.error(t('routingV2.toastConflict'))
      await load()
    } else {
      lastApplyError.value = cause instanceof ApiError ? cause.code : String(cause)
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
    ElMessage.error(t('routingV2.failed', { reason: cause instanceof ApiError ? cause.code : String(cause) }))
  }
}

const readonly = computed(() => matrix.value === null || matrix.value.version === null)

onMounted(() => {
  restoreAppliedFilters()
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

    <div class="k-row toolbar">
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
      <button class="k-btn k-btn--sm primary" type="button" :disabled="!hasDraft() || applying" @click="apply">
        {{ t('routingV2.apply') }}
      </button>
    </div>

    <p v-if="isMobile" class="mobile-hint">{{ t('routingV2.mobileHint') }}</p>

    <div v-if="!isMobile" class="k-kbar">
      <span class="k-kb">🖱 <b>{{ t('routingV2.kbarWheel') }}</b>{{ t('routingV2.kbarWheelRest') }}</span>
      <span class="k-kb">⌥ <b>{{ t('routingV2.kbarAlt') }}</b>{{ t('routingV2.kbarAltRest') }}</span>
      <span class="k-kb">☰ <b>{{ t('routingV2.kbarMenu') }}</b>{{ t('routingV2.kbarMenuRest') }}</span>
    </div>

    <p v-if="loading && matrix === null" class="k-small k-dim">{{ t('routingV2.loading') }}</p>
    <p v-else-if="error !== null" class="error">{{ t('routingV2.failed', { reason: error }) }}</p>

    <div v-else-if="matrix !== null" class="k-card">
      <div v-if="matrix.inputs.length === 0" class="k-empty">
        <div class="t">{{ t('routingV2.emptyTitle') }}</div>
        <div class="h">{{ t('routingV2.emptyHint') }}</div>
      </div>

      <div v-else class="k-mx-wrap">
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
            <template v-for="group in streams" :key="group.id">
              <tr class="grow" :class="{ open: openStreams.has(group.id) }" @click="toggleStream(group.id)">
                <td class="rh gname" :colspan="orderedColumns.length + 1">
                  <span class="car">▸</span><b>{{ streamTitle(group) }}</b>
                  <span class="meta">{{ streamMetaText(group) }}</span>
                  <span class="sum">{{ t('routingV2.streamSum', { count: streamConnected(group) }) }}</span>
                </td>
              </tr>
              <template v-if="openStreams.has(group.id)">
                <tr v-for="input in group.inputs" :key="input.id" class="child">
                  <td class="rh"><b>{{ input.label }}</b><span class="ci">{{ t('routingV2.channelIndex', { index: input.id }) }}</span></td>
                  <td
                    v-for="column in orderedColumns"
                    :key="column.id"
                    class="c"
                    :class="{ sel: pending.has(cellKey(input.id, column.id)) }"
                    @click="onAltClick($event, input.id, column.id)"
                    @wheel="onWheel($event, input.id, column.id)"
                    @contextmenu="onContextMenu($event, input.id, column.id)"
                  >
                    <span v-if="filterMark(input.id, column.id) !== ''" class="fmark" :title="filterMark(input.id, column.id)">{{ filterMark(input.id, column.id) }}</span>
                    <b v-if="shown(input.id, column.id).connected" :class="{ n: (shown(input.id, column.id).gain ?? 0) <= -60 }">
                      {{ gainText(shown(input.id, column.id).gain, shown(input.id, column.id).connected) }}
                    </b>
                    <span v-else class="e">·</span>
                  </td>
                </tr>
              </template>
            </template>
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

    <Sheet
      v-if="sheet !== null"
      :title="`${sheet.input} → ${sheet.output}`"
      :close-label="t('routingV2.sheetClose')"
      @close="closeSheet"
    >
      <label class="sheet-field">
        <span>{{ t('routingV2.sheetGain') }}</span>
        <input v-model.number="sheet.gain" type="number" min="-60" max="0" step="0.5" inputmode="decimal" />
      </label>
      <template #actions>
        <button type="button" class="k-btn primary" @click="sheetConnect">{{ t('routingV2.sheetConnect') }}</button>
        <button type="button" class="k-btn danger" @click="sheetDisconnect">{{ t('routingV2.sheetDisconnect') }}</button>
      </template>
    </Sheet>

    <div
      v-if="menu !== null"
      class="ctxmenu"
      :style="{ left: menu.x + 'px', top: menu.y + 'px' }"
      @click.stop
    >
      <div class="ctxfilter">
        <div class="row"><span>{{ t('routingV2.filterHpf') }}</span>
          <input v-model="menuHpf" type="number" min="0" step="1" placeholder="Hz" />
          <select v-model="menuHpfType"><option value="">—</option><option v-for="kind in FILTER_KINDS" :key="kind" :value="kind">{{ kind }}</option></select>
        </div>
        <div class="row"><span>{{ t('routingV2.filterLpf') }}</span>
          <input v-model="menuLpf" type="number" min="0" step="1" placeholder="Hz" />
          <select v-model="menuLpfType"><option value="">—</option><option v-for="kind in FILTER_KINDS" :key="kind" :value="kind">{{ kind }}</option></select>
        </div>
        <button type="button" class="primary" @click="menuSaveFilters">{{ t('routingV2.filterApply') }}</button>
        <button type="button" @click="menuClearFilters">{{ t('routingV2.filterClear') }}</button>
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
.ctxfilter { border-top: 1px solid var(--khaen-line); margin-top: 4px; padding-top: 4px; display: grid; gap: 4px; }
.ctxfilter .row { display: flex; align-items: center; gap: 4px; }
.ctxfilter .row span { min-width: 48px; font-size: 11px; color: var(--khaen-muted); }
.ctxfilter input, .ctxfilter select { width: 64px; background: var(--khaen-chip); color: var(--khaen-text); border: 1px solid var(--khaen-line); border-radius: 4px; font-size: 11px; padding: 2px 4px; }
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
    max-height: 60vh;
  }

  .k-mx tr.child td.c {
    width: 56px;
    height: 44px;
    font-size: 13px;
  }

  .k-mx td.rh {
    min-width: 120px;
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
</style>
