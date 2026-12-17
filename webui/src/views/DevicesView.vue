<script setup lang="ts">
/**
 * 设备与映射页（/devices）—— prototype-v2/outputs.html 的三段式：
 * ① 输入汇（可加入的采集设备 + 已加入汇总表：输入汇 / 通道 / 内容声道 / 名称）
 * ② 可加入的输出设备（daemon 探测到的设备 + 加入状态）
 * ③ 已加入的输出汇（设备 chip + 布局预设 + 角色表）
 *
 * 纪律：
 * - 布局预设来自前端唯一的 api/audioProfile.ts:LAYOUT_PRESETS（daemon 没有预设表，只校验角色上限）；
 * - 应用走 audio-profile 两阶段（prepare → apply），失败不假成功；
 * - 字段缺失一律「未上报/未知」，不补 0、不猜。
 */
import { computed, ref, watch } from 'vue'
import { cloneValue, useResource } from '@/composables/useResource'
import { useI18n } from 'vue-i18n'
import { ElMessage } from 'element-plus'
import RefreshButton from '@/components/RefreshButton.vue'
import ChangeList from '@/components/ChangeList.vue'
import MobileGroup from '@/components/layout/MobileGroup.vue'
import { useCollapsedGroups } from '@/components/layout/useCollapsedGroups'
import { setPendingLayer, clearPendingLayer } from '@/stores/pending'
import { useStatusPolling } from '@/composables/useStatusPolling'
import { useMotuPolling } from '@/components/motu/useMotuPolling'
import {
  LAYOUT_PRESETS,
  SPEAKER_ROLES,
  describeProfileReadback,
  isSpeakerRole,
  applyLayoutPreset,
  type AudioProfile,
  type SpeakerRole
} from '@/api/audioProfile'
import {
  applyAudioProfileChain,
  audioProfileState,
  loadAudioProfile
} from '@/stores/audioProfile'
import {
  daemonProfile,
  emptyDraftState,
  profileRowsOf,
  restoreStoredDraft,
  roleChanges
} from '@/components/devices/profileInitial'
import { loadRouting, routingState } from '@/stores/routing'
import { apiClient } from '@/stores/session'
import { fetchRoutingReadback, type RoutingReadback } from '@/api/routingReadback'
import {
  describeReconcileDiffs,
  mergeReconcileDiffs,
  reconcileProfileApply,
  type ReconcileDiff,
  type ReconcileNote,
  type ReconcileResult
} from '@/api/profileReconcile'
import { formatInteger } from '@/utils/format'
import { useDraftInspectorStore } from '@/stores/drafts'

const { t, locale } = useI18n({ useScope: 'global' })
const localeId = computed(() => (locale.value === 'en-US' ? 'en-US' : 'zh-CN'))
const { state: statusState, refresh: refreshStatus } = useStatusPolling()
const { state: motuState, refresh: refreshMotu } = useMotuPolling()

void loadRouting()
void loadAudioProfile()

const status = computed(() => statusState.data)
const motu = computed(() => motuState.status)
const channels = computed(() => routingState.channels)
const refreshing = computed(() => statusState.refreshing || motuState.refreshing || routingState.refreshing)

/** 已应用的实际通道数（输出汇通道）；null = 未上报。 */
const outputChannels = computed<number | null>(() => channels.value?.output.channels ?? null)
const deviceName = computed<string | null>(() => motu.value?.model ?? null)

/** 内容声道映射：只回显 daemon 给的 map；缺失即「未上报」。 */
const contentMapText = computed<string>(() => {
  const map = channels.value?.input.map ?? null
  if (map === null || map.length === 0) return t('common.dash')
  return map.map((slot) => (slot === null ? '—' : String(slot))).join(',')
})
const rateText = computed<string>(() => {
  const rate = motu.value?.state?.sample_rate_hz ?? null
  return rate === null ? t('common.dash') : formatInteger(rate, localeId.value) + ' Hz'
})

/* ---------------------------------------------------------------- 角色与预设 */
/**
 * daemon 真值（GET /api/audio-profile 的 profile：已存或模型派生）。
 * null = daemon 没有上报 profile —— 页面显示「未知」，**不**用前端 createDefaultProfile() 填。
 */
const baseProfile = computed<AudioProfile | null>(() => daemonProfile(audioProfileState.snapshot))
/** 初始草稿为空：用户没点预设/没改角色之前，表格显示的就是 daemon 真值。 */
const initialDraft = emptyDraftState()
const presetProfile = ref<AudioProfile | null>(initialDraft.draft)

/** 服务端真值 vs 本地草稿：dirty 是字段级列表，提交后强制回读比对。 */
const draftInspector = useDraftInspectorStore()
/** 回读时记下的 daemon 真值（对账用；不走 useResource 的内部副本）。 */
let lastReadback: AudioProfile | null = null

/**
 * 应用链路（D-01）：prepare → commit(profile) → plan → inspect → prepare(plan) → commit(plan)。
 *
 * 旧实现只 prepare 就生成方案，而 daemon 生成方案只读**已提交**的 profile，
 * 于是方案永远是旧角色、回读永远 mismatch，按钮永远不成功。这里把 commit 补进链路，
 * 任一步失败都抛出 ProfileApplyChainError（携带失败步骤 + daemon 原始 code/message）。
 */
const profileResource = useResource<AudioProfile>({
  read: async () => {
    await loadAudioProfile(true)
    // 回读只认 daemon 真值：没有 profile 就是「回读缺失」，不拿前端默认布局兜底。
    const fresh = daemonProfile(audioProfileState.snapshot)
    if (fresh === null) {
      throw new Error(t('devicesPage.v2.preset.readbackMissing'))
    }
    lastReadback = fresh
    return fresh
  },
  write: async (profile) => {
    const outcome = await applyAudioProfileChain(profile)
    if (outcome.ok) {
      return
    }
    const failed = outcome.failedStep
    if (failed === null) {
      // 没走到 daemon（另有写操作在途）：如实说明，不冒充某个步骤失败。
      throw { code: 'busy', message: t('devicesPage.v2.preset.busy') }
    }
    throw { code: failed.code ?? 'unknown_error', message: failed.message ?? '', step: failed.step }
  },
  data: baseProfile,
  draft: presetProfile,
  report: (dirty) => draftInspector.report('devices.profile', dirty)
})

/** daemon 原始 code · message（不改写成「未知错误」）。 */
function formatCodeMessage(error: { code: string | null; message: string | null }): string {
  if (error.code === null || error.code.length === 0) {
    return error.message === null || error.message.length === 0 ? t('common.unknown') : error.message
  }
  return error.message === null || error.message.length === 0
    ? error.code
    : error.code + ' · ' + error.message
}

/** 失败步骤的界面名（链路步骤 id → 界面文案；两种语言都有）。 */
function stepLabel(step: string): string {
  return t('devicesPage.v2.chain.step.' + step)
}

/**
 * 强制回读 GET /api/routing 并与 profile 回读逐字段对账（D-01 的验收动作）。
 * routing 读失败不判 apply 失败（profile 已落盘）：作为「无法核对」的软提示。
 */
async function reconcileAfterApply(expected: AudioProfile): Promise<ReconcileResult> {
  let routing: RoutingReadback | null = null
  try {
    routing = await fetchRoutingReadback(apiClient)
  } catch {
    routing = null
  }
  const snapshot = audioProfileState.snapshot
  return reconcileProfileApply({
    expected,
    readback: lastReadback,
    profilePlanGraphId: snapshot?.plan.graph_id ?? null,
    routing,
    profileReasons: snapshot?.reasons ?? {}
  })
}

/** 已显示过的对账提示（页面里常驻，不只是 3 秒 toast）。 */
const reconcileNotes = ref<ReconcileNote[]>([])

function noteText(note: ReconcileNote): string {
  return t('devicesPage.v2.reconcile.' + note.kind, note.params ?? {})
}

function showReconcileNotes(notes: readonly ReconcileNote[]): void {
  reconcileNotes.value = notes.map((note) => ({ ...note }))
  for (const note of notes) {
    ElMessage.warning(noteText(note))
  }
}

/** 选中的预设：null = 没选（默认不预选任何预设，否则下拉框会显示用户没点过的布局）。 */
const presetId = ref<string | null>(initialDraft.presetId)
const presetSeeded = ref(false)
/** 用户是否真的动过草稿：只有动过才进「未应用的改动」（默认预设只是预计算，不算改动）。 */
const presetTouched = ref(initialDraft.touched)
const applying = ref(false)
/**
 * 最近一次预设应用失败的原因（步骤 + daemon 原始 code · message，或回读字段差异）。
 * 顶栏「应用全部」复用 applyPreset()，必须拿到这份原始原因（T408）；否则失败面板只剩
 * 「草稿未生效」，daemon code/message 被吞掉。
 */
const lastPresetFailure = ref<string | null>(null)

/**
 * D-13：回读来源 + daemon 的 reasons。
 *
 * daemon 在没有已存 profile 时用模型派生（model.json）或首次运行 2.0 默认兜底，并把原因写进
 * reasons.profile；页面必须把这件事显示出来，不能把兜底回读当成「设备已应用状态」。
 */
const readbackInfo = computed(() => describeProfileReadback(audioProfileState.snapshot))
const readbackSource = computed(() => readbackInfo.value.source)
const readbackReasons = computed(() => readbackInfo.value.reasons)
/** 快照还没回来时不下结论（否则首屏会闪一句「daemon 没有说明回读来源」）。 */
const readbackKnown = computed(() => audioProfileState.snapshot !== null)
const readbackSourceText = computed<string>(() => {
  if (readbackSource.value === 'saved') return t('devicesPage.v2.readback.fromSaved')
  if (readbackSource.value === 'derived') return t('devicesPage.v2.readback.fromDerived')
  return t('devicesPage.v2.readback.fromUnknown')
})

/** 表格行：用户草稿优先，否则 daemon 真值；两者都没有 = 空表（不拿前端默认布局填）。 */
const profileRows = computed(() =>
  profileRowsOf(presetProfile.value, baseProfile.value).map((row) => ({
    ...row,
    roleText: row.role === 'None' ? null : roleLabel(row.role)
  }))
)

function roleLabel(role: SpeakerRole): string {
  if (!SPEAKER_ROLES.includes(role)) return role
  const key = 'speakerRole.' + role
  const text = t(key)
  return text === key ? role : text
}

const presetChanges = computed<number>(() => {
  const base = baseProfile.value
  const draft = presetProfile.value
  if (base === null || draft === null) return 0
  let count = 0
  for (const output of draft.outputs) {
    const before = base.outputs.find((item) => item.dac === output.dac)
    if (before === undefined || before.role !== output.role || before.enabled !== output.enabled) count += 1
  }
  return count
})

/** 页内变更清单：角色变更（旧值取 daemon 回读 profile）。 */
const changeItems = computed(() => {
  if (!presetTouched.value) return []
  return roleChanges(baseProfile.value, presetProfile.value).map((change) => ({
    key: change.key,
    label: t('devicesPage.v2.mapping.changeLabel', { dac: change.dac }),
    from: change.from === 'None' ? t('devicesPage.v2.mapping.unassigned') : roleLabel(change.from),
    to: change.to === 'None' ? t('devicesPage.v2.mapping.unassigned') : roleLabel(change.to)
  }))
})

// 跨页清单：角色/预设草稿登记给「未应用的改动」。
watch(changeItems, (items) => {
  if (items.length === 0) {
    clearPendingLayer('profile')
    return
  }
  setPendingLayer({
    key: 'profile',
    group: t('nav.devices'),
    entries: items,
    apply: async () => {
      const ok = await applyPreset()
      if (!ok) throw new Error(lastPresetFailure.value ?? t('devicesPage.v2.preset.applyFailed'))
    },
    discard: () => discardPreset()
  })
}, { immediate: true })

const usedCount = computed(() => profileRows.value.filter((row) => row.enabled).length)

/* ------------------------------------------------- 手机端分组折叠（<768px，task-30）
 * 改前实测（e2e/tests/mobile-page-height.spec.ts 基线）：412 宽下本页 3130px，
 * 其中「声道映射」表格 1976px（22 行 × 86px）、预设 chip 行 144px。
 * 做法：<768px 三张卡片收成「折叠头（标题 + 摘要）」，**默认全部收起**：
 * 实测 360×740 全部收起 = 684px（正好一屏），只展开第①组 = 819px（1.2 屏，还要滚 135px），
 * 既然用户口径是「一眼能看完」，取「全部收起」；每组的摘要已经说明「几路输入/几路输出/几个已映射」。
 * 折叠状态用 useCollapsedGroups 落 localStorage，刷新后保持用户的选择。
 * 桌面（≥768px）MobileGroup 只渲染原页头 + 正文，DOM 与改造前完全一致（还是完整表格）。
 */
const DEVICES_GROUPS = ['input', 'output', 'mapping'] as const
const groups = useCollapsedGroups('devices', DEVICES_GROUPS, false)

/** 输入汇摘要：「MOTU 1248 · 12 路输入」（设备/通道都缺失时给「—」，不编数）。 */
const inputGroupSummary = computed<string>(() =>
  t('uiLayout.devices.inputSummary', {
    device: deviceName.value ?? t('devicesPage.v2.input.deviceUnknown'),
    channels: channels.value?.input.channels ?? t('common.dash')
  })
)
/** 输出汇摘要：「12 路输出 · 48 000 Hz」。 */
const outputGroupSummary = computed<string>(() =>
  t('uiLayout.devices.outputSummary', {
    channels: outputChannels.value ?? t('common.dash'),
    rate: rateText.value
  })
)
/** 声道映射摘要：「22 个通道 · 7 个已映射」——不展开也能知道有多少要改。 */
const mappingGroupSummary = computed<string>(() =>
  t('uiLayout.devices.mappingSummary', {
    channels: profileRows.value.length,
    mapped: usedCount.value
  })
)

/**
 * 首次拿到 daemon 真值：只恢复用户自己存过的草稿。
 * **不**预计算任何布局预设 —— 用户没点预设时表格必须原样显示 daemon 的角色（T323）。
 */
watch(baseProfile, (profile) => {
  if (profile === null || presetSeeded.value) return
  presetSeeded.value = true
  restoreDraft(profile)
}, { immediate: true })

const DRAFT_KEY = ['khaen', 'draft', 'v1', 'profile'].join('.')

/** 草稿落 localStorage（仅本地草稿，不代表设备已写）。 */
function persistDraft(): void {
  try {
    const draft = presetProfile.value
    if (draft === null || !presetTouched.value) {
      window.localStorage.removeItem(DRAFT_KEY)
      return
    }
    const roles = draft.outputs.map((output) => [output.dac, output.role, output.enabled] as const)
    window.localStorage.setItem(DRAFT_KEY, JSON.stringify(roles))
  } catch {
    // 忽略隐私模式/配额问题
  }
}

function restoreDraft(base: AudioProfile): void {
  try {
    const raw = window.localStorage.getItem(DRAFT_KEY)
    if (raw === null) return
    const restored = restoreStoredDraft(base, JSON.parse(raw) as unknown)
    if (restored === null) return
    presetProfile.value = restored.draft
    presetTouched.value = restored.touched
    presetId.value = restored.presetId
  } catch {
    // 坏草稿忽略
  }
}

function pickPreset(id: string): void {
  const base = baseProfile.value
  if (base === null) return
  presetTouched.value = true
  presetId.value = id
  presetProfile.value = applyLayoutPreset(base, id)
}

function clearRoles(): void {
  const base = baseProfile.value
  if (base === null) return
  presetTouched.value = true
  presetId.value = null
  presetProfile.value = {
    ...base,
    outputs: base.outputs.map((output) => ({ ...output, enabled: false, role: 'None' as const }))
  }
  persistDraft()
}

/** daemon 回读的角色（当前实际值，不拿草稿冒充）。 */
function readbackRole(dac: number): SpeakerRole | null {
  const base = baseProfile.value
  if (base === null) return null
  const hit = base.outputs.find((output) => output.dac === dac)
  return hit === undefined ? null : (hit.role as SpeakerRole)
}

/**
 * 逐通道改角色：写进同一个 audio-profile 草稿，走 prepare → apply 两阶段（与预设同一条路径）。
 * 预设只能表达标准布局；真实房间里某只炮/环绕位置不对时必须能单独改。
 */
function setRole(dac: number, value: string): void {
  const base = baseProfile.value
  if (base === null) return
  presetTouched.value = true
  if (!isSpeakerRole(value)) return
  const current = presetProfile.value ?? { ...base, outputs: base.outputs.map((output) => ({ ...output })) }
  presetProfile.value = {
    ...current,
    outputs: current.outputs.map((output) =>
      output.dac === dac ? { ...output, role: value, enabled: value !== 'None' } : output
    )
  }
  presetId.value = null
  persistDraft()
}

function discardPreset(): void {
  presetProfile.value = null
  presetId.value = null
  presetTouched.value = false
  lastPresetFailure.value = null
  persistDraft()
}

async function applyPreset(): Promise<boolean> {
  const draft = presetProfile.value
  if (draft === null || applying.value) return true
  applying.value = true
  lastPresetFailure.value = null
  lastReadback = null
  reconcileNotes.value = []
  const expected = cloneValue(draft)
  try {
    const result = await profileResource.commit()
    if (result.error !== null) {
      // 逐步骤报告：哪一步失败 + daemon 原始 code/message（从 store 的链路结果取步骤名）。
      const failed = audioProfileState.chain?.failedStep ?? null
      const detail = failed === null
        ? formatCodeMessage(result.error)
        : stepLabel(failed.step) + ' · ' + formatCodeMessage({ code: failed.code, message: failed.message })
      lastPresetFailure.value = detail
      ElMessage.error(t('devicesPage.v2.preset.applyFailedDetail', { reason: detail }))
      return false
    }
    // 强制回读 profile（read 里已 force）+ routing，逐字段对账；不符就报具体字段。
    // useResource 的整对象差异也并进来：那是 role/enabled 之外的字段（downmix/fanout/inputs…）。
    const resourceDiffs: ReconcileDiff[] = result.mismatch.map((item) => ({
      path: item.path,
      expected: item.from,
      actual: item.to
    }))
    const reconcile = await reconcileAfterApply(expected)
    const diffs = mergeReconcileDiffs(resourceDiffs, reconcile.diffs)
    if (diffs.length > 0) {
      const readbackFailure = t('devicesPage.v2.preset.readbackFields', { fields: describeReconcileDiffs(diffs) })
      lastPresetFailure.value = readbackFailure
      ElMessage.error(readbackFailure)
      showReconcileNotes(reconcile.notes)
      return false
    }
    const count = presetChanges.value
    showReconcileNotes(reconcile.notes)
    ElMessage.success(t('devicesPage.v2.preset.applied', { count }))
    discardPreset()
    return true
  } finally {
    applying.value = false
  }
}

function onRefresh(): void {
  void refreshStatus()
  void refreshMotu()
  void loadRouting()
  void loadAudioProfile(true)
}
</script>

<template>
  <div class="devices-v2">
    <header class="k-pagehead">
      <h1>{{ t('nav.devices') }}</h1>
      <div class="sub">{{ t('devicesPage.subtitle') }}</div>
      <span class="k-spacer" />
      <span class="k-own" :class="{ 'k-own--readonly': presetChanges === 0 }">{{ t('devicesPage.v2.editable') }}</span>
      <RefreshButton :busy="refreshing" :label="t('devicesPage.actions.refresh')" @click="onRefresh" />
    </header>

    <section class="k-card">
      <MobileGroup
        :title="t('devicesPage.v2.input.title')"
        :summary="inputGroupSummary"
        step="①"
        :open="groups.isOpen('input')"
        @toggle="groups.toggle('input')"
      >
        <template #head>
          <div class="k-between">
            <h3><span class="step">①</span> {{ t('devicesPage.v2.input.title') }}</h3>
            <span class="k-small k-dim">{{ t('devicesPage.v2.input.candidates') }}</span>
          </div>
        </template>
      <div class="src">{{ t('devicesPage.v2.input.desc') }}</div>

      <div class="k-chips cands">
        <span class="k-chip on">
          {{ deviceName ?? t('devicesPage.v2.input.deviceUnknown') }}
          <span class="k-dim"> · {{ channels?.input.channels ?? t('common.dash') }} ch</span>
        </span>
        <span class="k-chip">{{ t('devicesPage.v2.input.aes67', { count: status?.format.aes67?.channels ?? 0 }) }}</span>
      </div>

      <table class="k-table pool">
        <thead>
          <tr>
            <th>{{ t('devicesPage.v2.input.colPool') }}</th>
            <th>{{ t('devicesPage.v2.input.colChannels') }}</th>
            <th>{{ t('devicesPage.v2.input.colContent') }}</th>
            <th>{{ t('devicesPage.v2.input.colName') }}</th>
          </tr>
        </thead>
        <tbody>
          <tr>
            <td>{{ deviceName ?? t('devicesPage.v2.input.deviceUnknown') }}</td>
            <td class="k-mono">{{ channels?.input.channels ?? t('common.dash') }}</td>
            <td class="k-mono">{{ contentMapText }}</td>
            <td class="k-dim">{{ t('devicesPage.v2.input.nameHint') }}</td>
          </tr>
        </tbody>
      </table>
      </MobileGroup>
    </section>

    <section class="k-card">
      <MobileGroup
        :title="t('devicesPage.v2.output.title')"
        :summary="outputGroupSummary"
        step="②"
        :open="groups.isOpen('output')"
        @toggle="groups.toggle('output')"
      >
        <template #head>
          <div class="k-between">
            <h3><span class="step">②</span> {{ t('devicesPage.v2.output.title') }}</h3>
            <span class="k-small k-dim">{{ t('devicesPage.v2.output.source') }}</span>
          </div>
        </template>

        <div class="detected">
        <div class="detected__row">
          <div>
            <strong>{{ deviceName ?? t('devicesPage.v2.output.unknown') }}</strong>
            <span class="k-small k-dim">
              {{ t('devicesPage.v2.output.channelsRate', { channels: outputChannels ?? t('common.dash'), rate: rateText }) }}
            </span>
          </div>
          <span class="k-chip on">{{ t('devicesPage.v2.output.joined') }}</span>
        </div>
        <p class="k-small k-dim">{{ t('devicesPage.v2.output.moreNote') }}</p>
        </div>
      </MobileGroup>
    </section>

    <section class="k-card">
      <MobileGroup
        :title="t('devicesPage.v2.mapping.title')"
        :summary="mappingGroupSummary"
        step="③"
        :open="groups.isOpen('mapping')"
        @toggle="groups.toggle('mapping')"
      >
        <template #head>
          <div class="k-between">
            <h3><span class="step">③</span> {{ t('devicesPage.v2.mapping.title') }}</h3>
            <span class="k-small k-dim">{{ t('devicesPage.v2.output.joinedCount', { used: usedCount, total: profileRows.length }) }}</span>
          </div>
        </template>
      <div class="src">{{ t('devicesPage.v2.mapping.desc') }}</div>

      <!-- D-13：回读来源（已存 profile / 模型派生 / 未知）+ daemon reasons，折叠区可展开。 -->
      <template v-if="readbackKnown">
        <p v-if="readbackSource !== 'saved'" class="k-small warn readback-warn" role="status">
          {{ readbackSourceText }}
        </p>
        <details class="readback-details">
          <summary>
            {{ t('devicesPage.v2.readback.title') }} · {{ readbackSourceText }}
            <span class="k-dim">({{ t('devicesPage.v2.readback.reasonCount', { count: readbackReasons.length }) }})</span>
          </summary>
          <ul v-if="readbackReasons.length > 0" class="readback-reasons">
            <li v-for="reason in readbackReasons" :key="reason.key" class="k-small">
              <span class="k-mono">{{ reason.key }}</span>
              <span class="k-dim"> · {{ reason.text }}</span>
            </li>
          </ul>
          <p v-else class="k-small k-dim">{{ t('devicesPage.v2.readback.reasonsEmpty') }}</p>
        </details>
      </template>

      <div class="k-row preset">
        <span class="k-small k-dim">{{ t('devicesPage.v2.preset.label') }}</span>
        <div class="k-chips">
          <button
            v-for="preset in LAYOUT_PRESETS"
            :key="preset.id"
            class="k-chip"
            :class="{ on: presetId === preset.id }"
            type="button"
            :disabled="baseProfile === null"
            @click="pickPreset(preset.id)"
          >
            {{ preset.id }}
          </button>
        </div>
        <span class="k-spacer" />
        <button class="k-btn k-btn--sm" type="button" :disabled="baseProfile === null" @click="clearRoles">
          {{ t('devicesPage.v2.preset.clear') }}
        </button>
      </div>

      <!-- daemon 没上报 profile 时如实显示「未知」，不拿前端默认布局填（T323）。 -->
      <p v-if="profileRows.length === 0" class="k-empty">{{ t('devicesPage.v2.mapping.noProfile') }}</p>
      <div v-else class="k-scroll-x">
        <table class="k-table pool">
          <thead>
            <tr>
              <th>{{ t('devicesPage.v2.mapping.colPool') }}</th>
              <th>{{ t('devicesPage.v2.mapping.colChannel') }}</th>
              <th>{{ t('devicesPage.v2.mapping.colRole') }}</th>
              <th>{{ t('devicesPage.v2.mapping.colName') }}</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="row in profileRows" :key="row.dac">
              <td>{{ deviceName ?? t('devicesPage.v2.output.unknown') }}</td>
              <td class="k-mono">{{ row.dac }}</td>
              <td class="role-cell">
                <select
                  class="role-select"
                  :value="row.role"
                  :aria-label="t('devicesPage.v2.mapping.roleAria', { dac: row.dac })"
                  :disabled="baseProfile === null || applying"
                  @change="setRole(row.dac, ($event.target as HTMLSelectElement).value)"
                >
                  <option v-for="role in SPEAKER_ROLES" :key="role" :value="role">
                    {{ role === 'None' ? t('devicesPage.v2.mapping.unassigned') : roleLabel(role) }}
                  </option>
                </select>
                <div class="k-small k-dim readback">{{ t('devicesPage.v2.mapping.readback', { role: readbackRole(row.dac) === null ? t('common.dash') : readbackRole(row.dac) === 'None' ? t('devicesPage.v2.mapping.unassigned') : roleLabel(readbackRole(row.dac) as SpeakerRole) }) }}</div>
              </td>
              <td class="k-dim">{{ t('devicesPage.v2.mapping.nameHint') }}</td>
            </tr>
          </tbody>
        </table>
      </div>

      <ChangeList :items="changeItems" :open="changeItems.length > 0" />

      <div v-if="reconcileNotes.length > 0" class="reconcile-notes" role="status" aria-live="polite">
        <div class="reconcile-notes__title">{{ t('devicesPage.v2.reconcile.title') }}</div>
        <ul>
          <li v-for="(note, index) in reconcileNotes" :key="index" class="k-small">
            {{ noteText(note) }}
          </li>
        </ul>
      </div>

      <div v-if="presetChanges > 0" class="k-between summary">
        <span class="k-small">{{ t('devicesPage.v2.preset.changes', { count: presetChanges }) }}</span>
        <div class="k-row">
          <button class="k-btn ghost" type="button" :disabled="applying" @click="discardPreset">
            {{ t('devicesPage.v2.preset.discard') }}
          </button>
          <button class="k-btn primary" type="button" :disabled="applying" @click="applyPreset">
            {{ applying ? t('common.loading') : t('devicesPage.v2.preset.apply') }}
          </button>
        </div>
      </div>
      </MobileGroup>
    </section>
  </div>
</template>

<style scoped>
.role-cell { white-space: nowrap; }
.role-select {
  padding: 4px 8px;
  border-radius: 8px;
  border: 1px solid var(--khaen-border);
  background: var(--khaen-bg);
  color: var(--khaen-text);
  font-size: 12px;
}
.readback { margin-top: 2px; font-size: 10px; }

.devices-v2 {
  display: flex;
  flex-direction: column;
  gap: 16px;
}

.step {
  color: var(--khaen-text-muted);
  margin-right: 6px;
}

.cands {
  margin-top: 12px;
}

.pool {
  margin-top: 12px;
}

.detected__row {
  display: flex;
  align-items: baseline;
  justify-content: space-between;
  gap: 12px;
  margin-top: 12px;
}

.detected__row span {
  margin-left: 8px;
}

.summary {
  margin-top: 14px;
  padding-top: 12px;
  border-top: 1px solid var(--khaen-border);
}

.readback-warn {
  margin: 10px 0 0;
}

.readback-details {
  margin-top: 10px;
  font-size: 12px;
  color: var(--khaen-text-secondary);
}

.readback-details summary {
  cursor: pointer;
}

.readback-reasons {
  margin: 8px 0 0;
  padding-left: 18px;
}

.readback-reasons li {
  margin-top: 4px;
  overflow-wrap: anywhere;
}

/* 对账提示常驻在页面上（不是只弹一次 toast）：用户要能复查「回读到底哪里不一样」。 */
.reconcile-notes {
  margin-top: 12px;
  padding: 10px 12px;
  border: 1px solid var(--khaen-warning);
  border-radius: 10px;
  background: var(--khaen-panel);
}

.reconcile-notes__title {
  font-size: 12px;
  font-weight: 600;
  color: var(--khaen-warning);
  margin-bottom: 4px;
}

.reconcile-notes ul {
  margin: 0;
  padding-left: 18px;
  display: flex;
  flex-direction: column;
  gap: 2px;
}
</style>
