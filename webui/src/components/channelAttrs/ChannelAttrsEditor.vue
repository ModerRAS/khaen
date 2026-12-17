<script setup lang="ts">
/**
 * 通道属性编辑器 —— **唯一实现**：方案与声道 tab③ 与「通道属性」导航页都渲染它（单一编辑者原则）。
 * 数据：GET /api/channels 的 channels[].attr。只回显后端值；缺失 = 未上报 + 原因。
 * 极性显示 effective，tooltip 给出 用户 × 分频 → 生效；latency_ms 是引擎内部延迟，只放 tooltip。
 * 写入：PUT /api/channels/{id}（docs/API.md §5，逐通道串行 + 部分失败反向回滚），走共享 apiClient。
 */
import { computed, onMounted, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { useRouter } from 'vue-router'
import {
  CURRENT_IIR_COEFFS_REV,
  fetchChannelAttrs,
  putChannelAttrs,
  isInverted,
  needsRecalc,
  type ChannelAttrRow,
  type ChannelAttrsSnapshot,
  type ChannelAttrPatch
} from '@/api/channelAttrs'
import { ApiError } from '@/api/client'
import { formatDaemonError } from '@/api/daemonError'
import SpeakerTestCard from '@/components/channelAttrs/SpeakerTestCard.vue'
import Sheet from '@/components/Sheet.vue'
import ChangeList from '@/components/ChangeList.vue'
import MobileGroup from '@/components/layout/MobileGroup.vue'
import { useCollapsedGroups } from '@/components/layout/useCollapsedGroups'
import { useViewport } from '@/composables/useViewport'
import { setPendingLayer, clearPendingLayer } from '@/stores/pending'
import { apiClient } from '@/stores/session'
import { applyNumericInput, draftTextOf, type NumericDraftStatus } from '@/lib/numericDraft'

/**
 * collapsible：手机端是否把长内容收成可折叠分组（task-30，只有「通道属性」导航页打开）。
 * 默认 false = 原样渲染 —— 方案页的「通道属性」tab 复用同一个编辑器，那里不改布局，
 * 也不会因为多了折叠头而多出交互层级（单一实现，两种呈现）。
 */
const { collapsible = false } = defineProps<{ collapsible?: boolean }>()

const { t } = useI18n({ useScope: 'global' })
const router = useRouter()
const { isMobile } = useViewport()

const snapshot = ref<ChannelAttrsSnapshot | null>(null)
const loading = ref(false)
const error = ref<string | null>(null)
const showUnassigned = ref(true)

/**
 * 延迟 / 电平的本地草稿：可编辑、可撤销、有「N 项改动」计数。
 * 但 daemon 没有属性写入端点（docs/API.md 无 /api/attrs），所以「应用」如实禁用——
 * 不把本地改动伪装成已生效。
 */
const edits = ref<Record<string, { delay_ms: number | null; level_db: number | null }>>({})

/**
 * 输入框里**用户键入的原文**（key = id:field）。
 *
 * 2026-12-13 输入类缺陷清扫（HANDOFF/20261213-khaen-webui-input-audit）：
 * 旧实现是 `:value="edited(...) ?? ''"` + `@input` 回写**数值**——键入 `-` 这种中间态时
 * Number('-') 不是有限数，函数回退到 daemon 旧值写回草稿，渲染又把 DOM 值改回旧值，
 * 于是「负数打不进去」（电平 dB 只能填正数、延迟也一样）。
 * 现在中间态只留在字面草稿里，只有能解析成有限数时才写 edits；
 * 非法文本（不是数字）标红并**拦住应用**，不静默回退、也不静默跳过。
 */
const drafts = ref<Record<string, string>>({})
const draftStatus = ref<Record<string, NumericDraftStatus>>({})

type AttrField = 'delay_ms' | 'level_db'

function fieldKey(row: ChannelAttrRow, field: AttrField): string {
  return row.id + ':' + field
}

function edited(row: ChannelAttrRow, field: AttrField): number | null {
  const mine = edits.value[row.id]
  if (mine !== undefined) return mine[field]
  return (row.attr?.[field] ?? null)
}

/** 输入框显示值：有字面草稿用草稿原文（中间态因此不会被清空），否则用回读/草稿数值。 */
function draftText(row: ChannelAttrRow, field: AttrField): string {
  return draftTextOf(drafts.value[fieldKey(row, field)], edited(row, field), 3)
}

function statusOf(row: ChannelAttrRow, field: AttrField): NumericDraftStatus | null {
  return draftStatus.value[fieldKey(row, field)] ?? null
}

/** 把一次键入落成状态（中间态只更新文本；合法值才写 edits；非法值只标红）。 */
function onFieldInput(row: ChannelAttrRow, field: AttrField, event: Event): void {
  const target = event.target
  if (!(target instanceof HTMLInputElement)) return
  const key = fieldKey(row, field)
  const outcome = applyNumericInput(target.value, {}, false)
  drafts.value = { ...drafts.value, [key]: outcome.text }
  draftStatus.value = { ...draftStatus.value, [key]: outcome.status }
  if (outcome.status === 'empty') {
    // 清空 = 撤销该字段的本地改动（daemon 没有「清除为未设置」的写接口，见 draftClearHint）
    const mine = edits.value[row.id]
    if (mine === undefined) return
    const next = { ...mine, [field]: null }
    const keep = { ...edits.value, [row.id]: next }
    if (next.delay_ms === (row.attr?.delay_ms ?? null) && next.level_db === (row.attr?.level_db ?? null)) {
      delete keep[row.id]
    }
    edits.value = keep
    persistDraft()
    publishPending()
    return
  }
  if (outcome.status !== 'ok' || outcome.commit === undefined) {
    // 中间态/非法文本：不动 edits（否则会用旧值覆盖用户正在输入的内容）
    return
  }
  const base = edits.value[row.id] ?? {
    delay_ms: row.attr?.delay_ms ?? null,
    level_db: row.attr?.level_db ?? null
  }
  edits.value = { ...edits.value, [row.id]: { ...base, [field]: outcome.commit } }
  persistDraft()
  publishPending()
}

/** 有非法文本的输入框数量：>0 时拦住「应用」，避免静默跳过用户写下的值。 */
const invalidInputCount = computed<number>(
  () => Object.values(draftStatus.value).filter((status) => status === 'invalid').length
)

interface PendingChange {
  id: string
  label: string
  patch: { delay_ms?: number; level_db?: number }
}

const pendingChanges = computed<PendingChange[]>(() => {
  const list: PendingChange[] = []
  for (const row of rows.value) {
    const mine = edits.value[row.id]
    if (mine === undefined) continue
    const patch: PendingChange['patch'] = {}
    if (mine.delay_ms !== (row.attr?.delay_ms ?? null) && mine.delay_ms !== null) patch.delay_ms = mine.delay_ms
    if (mine.level_db !== (row.attr?.level_db ?? null) && mine.level_db !== null) patch.level_db = mine.level_db
    if (Object.keys(patch).length === 0) continue
    list.push({ id: row.id, label: row.name ?? row.id, patch })
  }
  return list
})

const changeCount = computed<number>(() => pendingChanges.value.length)

/** 页内变更清单：按 通道 · 字段 展开，旧值取 daemon 回读。 */
const changeItems = computed(() => {
  const items: { key: string; label: string; from: string; to: string }[] = []
  for (const row of rows.value) {
    const mine = edits.value[row.id]
    if (mine === undefined) continue
    const fields = [
      { key: 'delay_ms' as const, title: t('attrsPanel.colDelay') },
      { key: 'level_db' as const, title: t('attrsPanel.colLevel') }
    ]
    for (const field of fields) {
      const before = row.attr?.[field.key] ?? null
      const after = mine[field.key]
      if (after === null || after === before) continue
      items.push({
        key: row.id + ':' + field.key,
        label: `${row.name ?? row.id} · ${field.title}`,
        from: before === null ? t('attrsPanel.unknown') : String(before),
        to: String(after)
      })
    }
  }
  return items
})

const applying = ref(false)
const progress = ref<{ done: number; total: number } | null>(null)
const applyError = ref<string | null>(null)

const DRAFT_KEY = ['khaen', 'draft', 'v1', 'attrs'].join('.')

/** 草稿落 localStorage（key 带 schema 版本）；只存本地草稿，绝不代表设备已写。 */
function persistDraft(): void {
  try {
    if (Object.keys(edits.value).length === 0) window.localStorage.removeItem(DRAFT_KEY)
    else window.localStorage.setItem(DRAFT_KEY, JSON.stringify(edits.value))
  } catch {
    // 隐私模式/配额不足：失败不影响使用，只是刷新后不恢复
  }
}

function restoreDraft(): void {
  if (Object.keys(edits.value).length > 0) return
  try {
    const raw = window.localStorage.getItem(DRAFT_KEY)
    if (raw === null) return
    const parsed: unknown = JSON.parse(raw)
    if (parsed !== null && typeof parsed === 'object' && !Array.isArray(parsed)) {
      edits.value = parsed as Record<string, { delay_ms: number | null; level_db: number | null }>
      publishPending()
    }
  } catch {
    // 坏草稿直接忽略（不阻塞页面）
  }
}

function undoEdits(): void {
  edits.value = {}
  // 只清 edits 不够：输入框显示优先取 drafts 字面文本（见 draftText），不清会把用户刚改的数字留在框里，
  // 而「撤销改动」已禁用、应用按钮也禁用 → 看起来像撤销失败/保存不了。草稿状态（含 invalid）一并清。
  drafts.value = {}
  draftStatus.value = {}
  applyError.value = null
  persistDraft()
  clearPendingLayer('attrs')
}

/**
 * 批量应用：**逐通道串行** PUT /api/channels/{id}（daemon 会整图重编）。
 *
 * 部分失败语义（lead 2026-12-10 要求）：
 * - 应用前先记下每个通道的**旧值**（来自最近一次 GET 回读）；
 * - 第 n 项失败时，按**相反顺序**把已成功的 n−1 项 PUT 回旧值；
 * - 回滚成功 → 「第 n 项失败（原因），已回滚前 n−1 项，未生效」；
 * - 回滚中途又失败 → 同时写「已应用 a 项且回滚失败（原因）」+ 列出脏通道，请人工核对；
 * - 全程不出现「已全部应用」。
 */
interface AppliedStep {
  id: string
  label: string
  patch: ChannelAttrPatch
  old: Partial<ChannelAttrPatch>
}

async function applyEdits(): Promise<boolean> {
  const list = pendingChanges.value
  if (list.length === 0 || applying.value) return true
  const lookup = new Map(rows.value.map((row) => [row.id, row]))
  applying.value = true
  applyError.value = null
  progress.value = { done: 0, total: list.length }
  const applied: AppliedStep[] = []
  for (const change of list) {
    try {
      await putChannelAttrs(change.id, change.patch, apiClient)
      const row = lookup.get(change.id)
      const old: Partial<ChannelAttrPatch> = {}
      for (const field of Object.keys(change.patch) as (keyof ChannelAttrPatch)[]) {
        old[field] = ((row?.attr as Record<string, number | null> | null | undefined)?.[field] ?? null) as never;
      }
      applied.push({ id: change.id, label: change.label, patch: change.patch, old })
      progress.value = { done: applied.length, total: list.length }
    } catch (cause) {
      // D-10：ApiError 的字段是 {status, code, message, details}。旧代码按
      // `error.detail ?? error.reason ?? error.code` 取，前两个在 ApiError 上永远是 undefined，
      // 界面上就只剩裸 code（例如 channel_busy）。统一走 daemon 原文（code · message · details）。
      const status = cause instanceof ApiError ? cause.status : 0
      const daemonText = formatDaemonError(cause)
      const reasonText = /forbidden/i.test(daemonText)
        ? t('attrsPanel.forbiddenHint') + ' (' + daemonText + ')'
        : daemonText
      const failureText =
        status === 409
          ? t('attrsPanel.applyBusyCode', { busy: t('attrsPanel.applyBusy'), reason: reasonText })
          : t('attrsPanel.applyFailedAt', {
              done: applied.length,
              total: list.length,
              next: applied.length + 1,
              reason: reasonText
            })

      // 回滚已成功的项：反序、逐通道、只用旧值；旧值未知的通道无法恢复，记为脏。
      const dirty: string[] = []
      let rollbackReason: string | null = null
      for (const step of [...applied].reverse()) {
        const restore: ChannelAttrPatch = {}
        for (const field of Object.keys(step.patch) as (keyof ChannelAttrPatch)[]) {
          const value = step.old[field]
          if (value === null || value === undefined) {
            dirty.push(step.label)
            continue
          }
          restore[field] = value as never
        }
        if (Object.keys(restore).length === 0) continue
        try {
          await putChannelAttrs(step.id, restore, apiClient)
        } catch (rollbackCause) {
          rollbackReason = formatDaemonError(rollbackCause)
          dirty.push(step.label)
        }
      }

      progress.value = null
      applying.value = false
      if (dirty.length > 0) {
        applyError.value = t('attrsPanel.applyRollbackFailed', {
          failure: failureText,
          reason: rollbackReason ?? t('attrsPanel.unknown'),
          dirty: dirty.join(', ')
        })
      } else {
        applyError.value = t('attrsPanel.applyRolledBack', {
          failure: failureText,
          rolled: applied.length
        })
      }
      // 无论回滚成败，都回读一次：界面显示以 daemon 为准
      await load()
      return false
    }
  }
  progress.value = null
  applying.value = false
  await load()
  // 回读为准：daemon 接受了不等于生效，逐项比对；不一致就明说，不当成功。
  const after = new Map(rows.value.map((row) => [row.id, row]))
  const mismatched: string[] = []
  for (const step of applied) {
    const row = after.get(step.id)
    for (const field of Object.keys(step.patch) as (keyof ChannelAttrPatch)[]) {
      const expected = step.patch[field]
      const got = ((row?.attr as Record<string, number | null> | null | undefined)?.[field] ?? null) as number | null
      if (expected !== undefined && got !== expected) {
        mismatched.push(step.label)
        break
      }
    }
  }
  if (mismatched.length > 0) {
    applyError.value = t('attrsPanel.attrsReadbackMismatch', { dirty: mismatched.join(', ') })
    persistDraft()
    return false
  }
  edits.value = {}
  // 成功应用后回读刷新 rows；字面草稿与状态也必须清，显示回到 daemon 回读值（而不是用户输入格式）。
  drafts.value = {}
  draftStatus.value = {}
  persistDraft()
  return true
}

/** 把本页草稿登记/更新到跨页清单（编辑时调用；不依赖 watch，避免初始化顺序问题）。 */
function publishPending(): void {
  const items = changeItems.value
  if (items.length === 0) {
    clearPendingLayer('attrs')
    return
  }
  setPendingLayer({
    key: 'attrs',
    group: t('nav.attrs'),
    entries: items,
    apply: async () => {
      const ok = await applyEdits()
      if (!ok) throw new Error(applyError.value ?? 'attrs apply failed')
    },
    discard: () => undoEdits()
  })
}

/** 触屏没有 hover：点单元格用 bottom sheet 展示同一份说明（与 title 文本一致）。 */
const sheet = ref<{ title: string; lines: string[] } | null>(null)

function openSheet(title: string, text: string): void {
  if (text.length === 0) return
  sheet.value = { title, lines: text.split('\n') }
}

const rows = computed<ChannelAttrRow[]>(() => snapshot.value?.rows ?? [])
const visibleRows = computed<ChannelAttrRow[]>(() =>
  showUnassigned.value ? rows.value : rows.value.filter((row) => row.role !== null)
)
const isEmpty = computed(() => snapshot.value !== null && !snapshot.value.channelsMissing && rows.value.length === 0)
const notWired = computed(() => snapshot.value?.channelsMissing === true)

/* ------------------------------------------------ 手机端分组折叠（<768px，task-30）
 * 改前实测（e2e/tests/mobile-page-height.spec.ts 基线）：412 宽下本页 4462px，
 * 其中属性表 2456px（22 行 × 108px）、逐喇叭测试卡 1379px。
 * 做法：<768px 把这两块 + 底部说明收成「折叠头（标题 + 摘要）」。**默认全部收起**
 * （不是「只展开第一组」：第一组就是 2456px 的属性表，展开它省不下 50%——见 HANDOFF 报告里的两档实测）。
 * 工具条（应用/撤销/显示未分配）留在折叠区外，默认视图就能操作。
 */
const ATTRS_GROUPS = ['table', 'speaker', 'notes'] as const
const groups = useCollapsedGroups('attrs', ATTRS_GROUPS, false)

/** 已分配角色（role !== null）的通道数：折叠头摘要里给这个数，不展开也能判断要不要点开。 */
const assignedCount = computed<number>(() => rows.value.filter((row) => row.role !== null).length)
/** 可测通道数（daemon 给了通道号的才有可播的喇叭）。 */
const testableCount = computed<number>(() => rows.value.filter((row) => row.index !== null).length)
const tableGroupSummary = computed<string>(() =>
  t('uiLayout.attrs.tableSummary', { channels: rows.value.length, assigned: assignedCount.value })
)
const speakerGroupSummary = computed<string>(() =>
  t('uiLayout.attrs.speakerSummary', { count: testableCount.value })
)

/**
 * 手机端（且本页启用了折叠时）的三处收尾，目标是「360×740 也一屏放得下」：
 * - 变更清单为空时不占一行（工具条已经写了「0 项改动」）；
 * - 「清空输入框 = 撤销」这条使用说明挪进底部「说明」组（它本来就是说明，不是当页操作）；
 * - 校准横幅里那句「下列极性/延迟/电平为校准结果」也属于说明，一起挪进去。
 * 桌面完全不生效（collapsible 只有「通道属性」导航页打开，且这里还要求 <768px）。
 */
const mobileTidy = computed<boolean>(() => collapsible && isMobile.value)
const hideEmptyChangeList = computed<boolean>(() => mobileTidy.value && changeItems.value.length === 0)
const draftClearHintText = computed<string>(() => t('attrsPanel.draftClearHint'))
const calibratedAt = computed<string | null>(() => snapshot.value?.calibratedAt ?? null)

function deviceOf(row: ChannelAttrRow): string {
  const sink = row.sink_id
  if (sink === null) return t('attrsPanel.unknown')
  const head = sink.split(':')[0]
  return head.length === 0 ? t('attrsPanel.unknown') : head.toUpperCase()
}

function channelOf(row: ChannelAttrRow): string {
  return row.index === null ? row.id : String(row.index + 1)
}

function polarityTooltip(row: ChannelAttrRow): string {
  const attr = row.attr
  if (attr === null) return ''
  return t('attrsPanel.polarityTooltip', {
    user: attr.polarity_user ?? '—',
    crossover: attr.polarity_crossover ?? '—',
    effective: attr.polarity_effective ?? '—'
  })
}

function delayTooltip(row: ChannelAttrRow): string {
  const latency = row.attr?.latency_ms ?? null
  if (latency === null) {
    return 'latency_ms' in row.missingReasons ? t('attrsPanel.latencyPending') : t('attrsPanel.latencyNone')
  }
  return t('attrsPanel.latencyTooltip', { ms: latency.toFixed(1) })
}

/** 输入框占位：值未知时写「未知」，不显示成 0。 */
function editPlaceholder(value: number | null): string {
  return value === null ? t('attrsPanel.unknown') : ''
}

function filterText(type: string | null, hz: number | null): string {
  if (type === null && hz === null) return t('attrsPanel.unknown')
  const hzText = String(hz) + ' Hz'
  if (hz === null) return type ?? t('attrsPanel.unknown')
  return type === null ? hzText : type + ' ' + hzText
}

/** HPF/LPF 的缺失原因单独做成 tooltip：daemon 明确说「ABI v3 只带系数，分频参数无法反推」。 */
function filterTitle(row: ChannelAttrRow, kind: 'hpf' | 'lpf'): string {
  const keys = kind === 'hpf' ? ['hpf_hz', 'hpf_type'] : ['lpf_hz', 'lpf_type']
  const lines = keys.map((key) => row.missingReasons[key]).filter((line): line is string => typeof line === 'string' && line.length > 0)
  return lines.length === 0 ? filterText(row.attr?.[`${kind}_type`] ?? null, row.attr?.[`${kind}_hz`] ?? null) : lines.join('\n')
}

function anyReason(reasons: Record<string, string>): string {
  const keys = Object.keys(reasons)
  return keys.length === 0 ? '' : keys.map((key) => key + ': ' + reasons[key]).join('\n')
}

function goCalibration(): void {
  void router.push({ name: 'calibration' })
}

async function load(): Promise<void> {
  loading.value = true
  error.value = null
  try {
    // B4：必须传共享 apiClient。fetchChannelAttrs 不传参时用的是默认构造的 client，
    // 没有 onUnauthorized/onForbidden —— 会话过期时不会跳登录页，页面只剩「加载失败：unauthorized」。
    snapshot.value = await fetchChannelAttrs(apiClient)
  } catch (cause) {
    snapshot.value = null
    // B5：daemon 的 {code,message,details} 原样展示，不吞成裸 code（同页写路径已如此）。
    const text = formatDaemonError(cause)
    error.value = text.length > 0 ? text : String(cause)
  } finally {
    loading.value = false
  }
}

onMounted(async () => {
  await load()
  restoreDraft()
})
</script>

<template>
  <div class="attrs-panel">
    <div class="calib-banner" role="status">
      <div class="calib-banner__main">
        <strong>{{ t('attrsPanel.bannerTitle') }}</strong>
        <span class="k-small k-dim">
          {{
            calibratedAt === null
              ? t('attrsPanel.bannerUnknown')
              : t('attrsPanel.bannerValue', { time: calibratedAt, version: snapshot?.configVersion ?? '—' })
          }}
        </span>
      </div>
      <p v-if="!mobileTidy" class="k-small k-dim calib-banner__note">{{ t('attrsPanel.bannerNote') }}</p>
      <button class="k-btn k-btn--sm" type="button" @click="goCalibration">{{ t('attrsPanel.gotoCalibration') }}</button>
    </div>

    <div class="toolbar">
      <label class="toggle">
        <input v-model="showUnassigned" type="checkbox" />
        <span>{{ t('attrsPanel.showUnassigned') }}</span>
      </label>
      <span class="k-spacer" />
      <span v-if="progress !== null" class="k-small k-dim">
        {{ t('attrsPanel.applying', { done: progress.done, total: progress.total }) }}
      </span>
      <span v-else class="k-small k-dim">{{ t('attrsPanel.changes', { count: changeCount }) }}</span>
      <button class="k-btn k-btn--sm" type="button" :disabled="changeCount === 0 || applying" @click="undoEdits">
        {{ t('attrsPanel.undo') }}
      </button>
      <button
        class="k-btn primary k-btn--sm"
        type="button"
        :disabled="changeCount === 0 || applying || invalidInputCount > 0"
        @click="applyEdits"
      >
        {{ applying ? t('common.loading') : t('attrsPanel.apply') }}
      </button>
    </div>

    <!-- 非法输入不静默跳过：先拦住应用，并写清楚有几个格子要改。 -->
    <p v-if="invalidInputCount > 0" class="k-small error" role="alert" data-testid="attrs-draft-invalid">
      {{ t('attrsPanel.draftInvalid', { count: invalidInputCount }) }}
    </p>
    <p v-if="!mobileTidy" class="k-small k-dim">{{ draftClearHintText }}</p>

    <ChangeList v-if="!hideEmptyChangeList" :items="changeItems" :open="changeItems.length > 0" />

    <p v-if="applyError !== null" class="k-small error" role="alert">{{ applyError }}</p>

    <p v-if="loading && snapshot === null" class="k-small k-dim">{{ t('attrsPanel.loading') }}</p>
    <p v-else-if="error !== null" class="k-small error">{{ t('attrsPanel.failed', { reason: error }) }}</p>
    <p v-else-if="notWired" class="k-small k-dim">{{ t('attrsPanel.notWired') }}</p>
    <p v-else-if="isEmpty" class="k-small k-dim">{{ t('attrsPanel.empty') }}</p>

    <!--
      * 9 列的属性表在手机上一定比屏幕宽：放进 .k-scroll-x，让表格自己横向滚动，
      * 而不是把卡片和整页顶宽（T323 真机溢出）。
    -->
    <MobileGroup
      v-else
      :title="t('uiLayout.attrs.tableTitle')"
      :summary="tableGroupSummary"
      :enabled="collapsible"
      :panel="true"
      :open="groups.isOpen('table')"
      @toggle="groups.toggle('table')"
    >
    <div class="k-scroll-x">
      <table class="k-table attrs">
      <thead>
        <tr>
          <th>{{ t('attrsPanel.colDevice') }}</th>
          <th>{{ t('attrsPanel.colChannel') }}</th>
          <th>{{ t('attrsPanel.colRole') }}</th>
          <th>{{ t('attrsPanel.colPolarity') }}</th>
          <th>{{ t('attrsPanel.colDelay') }}</th>
          <th>{{ t('attrsPanel.colLevel') }}</th>
          <th>{{ t('attrsPanel.colHpf') }}</th>
          <th>{{ t('attrsPanel.colLpf') }}</th>
          <th>{{ t('attrsPanel.colSource') }}</th>
        </tr>
      </thead>
      <tbody>
        <tr v-for="row in visibleRows" :key="row.id">
          <td>{{ deviceOf(row) }}</td>
          <td class="k-mono">
            {{ channelOf(row) }}
            <span v-if="anyReason(row.missingReasons)" class="tag" :title="anyReason(row.missingReasons)">
              {{ t('attrsPanel.partial') }}
            </span>
            <span
              v-if="row.attr && needsRecalc(row.attr.iir_coeffs_rev)"
              class="tag tag--warn"
              :title="t('attrsPanel.coeffsStaleTitle', { rev: row.attr.iir_coeffs_rev, current: CURRENT_IIR_COEFFS_REV })"
            >
              {{ t('attrsPanel.coeffsStale') }}
            </span>
          </td>
          <td>
            <span v-if="row.role === null" class="k-dim">{{ t('attrsPanel.unassigned') }}</span>
            <span v-else>{{ row.role }}</span>
          </td>
          <td
            :class="[row.attr && isInverted(row.attr.polarity_effective) ? 'pol--inv' : 'pol--pos', 'tap']"
            :title="polarityTooltip(row)"
            @click="openSheet(t('attrsPanel.colPolarity'), polarityTooltip(row))"
          >
            {{ row.attr === null || row.attr.polarity_effective === null ? t('attrsPanel.unknown') : row.attr.polarity_effective > 0 ? '+1' : '−1' }}
          </td>
          <td class="k-mono edit-cell">
            <!--
              type="text" + inputmode="decimal": a type="number" input sanitises an
              intermediate "-" to an empty .value, so a negative level cannot be typed
              (2026-12-13 input audit). Help text stays in the title; clicking the input
              no longer opens the explainer sheet (that used to interrupt typing).
            -->
            <input
              class="edit-input"
              :class="{ 'edit-input--bad': statusOf(row, 'delay_ms') === 'invalid' }"
              type="text"
              inputmode="decimal"
              autocomplete="off"
              :value="draftText(row, 'delay_ms')"
              :placeholder="editPlaceholder(row.attr?.delay_ms ?? null)"
              :title="statusOf(row, 'delay_ms') === 'invalid' ? t('attrsPanel.draftInvalidCell') : delayTooltip(row)"
              :aria-invalid="statusOf(row, 'delay_ms') === 'invalid' ? 'true' : undefined"
              @input="onFieldInput(row, 'delay_ms', $event)"
            />
          </td>
          <td class="k-mono edit-cell">
            <input
              class="edit-input"
              :class="{ 'edit-input--bad': statusOf(row, 'level_db') === 'invalid' }"
              type="text"
              inputmode="decimal"
              autocomplete="off"
              :value="draftText(row, 'level_db')"
              :placeholder="editPlaceholder(row.attr?.level_db ?? null)"
              :title="statusOf(row, 'level_db') === 'invalid' ? t('attrsPanel.draftInvalidCell') : undefined"
              :aria-invalid="statusOf(row, 'level_db') === 'invalid' ? 'true' : undefined"
              @input="onFieldInput(row, 'level_db', $event)"
            />
          </td>
          <td class="k-mono" :title="filterTitle(row, 'hpf')">{{ filterText(row.attr?.hpf_type ?? null, row.attr?.hpf_hz ?? null) }}</td>
          <td class="k-mono" :title="filterTitle(row, 'lpf')">{{ filterText(row.attr?.lpf_type ?? null, row.attr?.lpf_hz ?? null) }}</td>
          <td class="k-dim">{{ row.attr?.source ?? t('attrsPanel.unknown') }}</td>
        </tr>
      </tbody>
      </table>
    </div>
    </MobileGroup>

    <Sheet v-if="sheet !== null" :title="sheet.title" :close-label="t('common.close')" @close="sheet = null">
      <p v-for="(line, index) in sheet.lines" :key="index" class="sheet-line">{{ line }}</p>
    </Sheet>

    <MobileGroup
      :title="t('speakerTestUi.cardTitle')"
      :summary="speakerGroupSummary"
      :enabled="collapsible"
      :panel="true"
      :open="groups.isOpen('speaker')"
      @toggle="groups.toggle('speaker')"
    >
      <SpeakerTestCard :rows="rows" :single-ms="1500" :sweep-ms="1200" />
    </MobileGroup>

    <MobileGroup
      :title="t('uiLayout.attrs.notesTitle')"
      :summary="t('uiLayout.attrs.notesSummary')"
      :enabled="collapsible"
      :panel="true"
      :open="groups.isOpen('notes')"
      @toggle="groups.toggle('notes')"
    >
      <p v-if="mobileTidy" class="k-small k-dim">{{ t('attrsPanel.bannerNote') }}</p>
      <p v-if="mobileTidy" class="k-small k-dim">{{ draftClearHintText }}</p>
      <p class="k-small k-dim foot">{{ t('attrsPanel.footDelay') }}</p>
      <p class="k-small k-dim foot">{{ t('attrsPanel.footFilters') }}</p>
    </MobileGroup>
  </div>
</template>

<style scoped>
.attrs-panel { display: flex; flex-direction: column; gap: 12px; }
.calib-banner {
  display: flex; align-items: center; gap: 12px; flex-wrap: wrap;
  padding: 10px 12px; border-radius: 12px;
  border: 1px solid var(--khaen-border); background: var(--khaen-chip);
}
.calib-banner__main { display: flex; align-items: baseline; gap: 8px; }
.calib-banner__note { margin: 0; flex: 1 1 320px; }
.toolbar { display: flex; align-items: center; gap: 10px; }
.toggle { display: inline-flex; align-items: center; gap: 6px; font-size: 12px; color: var(--khaen-text-secondary); }
.attrs { margin-top: 4px; }
.pol--inv { color: var(--khaen-warning); font-weight: 600; }
.pol--pos { color: var(--khaen-success); font-weight: 600; }
.tag { display: inline-block; margin-left: 6px; padding: 0 6px; border-radius: 999px; font-size: 10px; border: 1px solid var(--khaen-warn-line); color: var(--khaen-warning); }
.tag--warn { border-color: var(--khaen-danger); color: var(--khaen-danger); }
.foot { margin: 0; }
.sheet-line { margin: 0; font-size: 13px; color: var(--khaen-text-secondary); line-height: 1.55; }
.tap { cursor: pointer; }
.edit-cell { padding: 2px 4px; }
.edit-input {
  width: 76px;
  padding: 4px 6px;
  border-radius: 6px;
  border: 1px solid var(--khaen-border);
  background: var(--khaen-bg);
  color: var(--khaen-text);
  font-family: var(--khaen-font-mono);
  font-size: 12px;
  text-align: right;
}
.edit-input:focus { outline: 1px solid var(--khaen-border-strong); }
.edit-input--bad { border-color: var(--khaen-danger); color: var(--khaen-danger); }
.error { color: var(--khaen-danger); }
</style>
