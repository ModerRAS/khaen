<script setup lang="ts">
/**
 * 音频格式页（M3 / 任务 T53）——接真实控制面两阶段接口（T70f-b 转发 rt-host）。
 *
 * 数据来源：
 * - GET /api/status（5s 轮询）：format.plan_rate / device_rate / rate_asserted / block_frames /
 *   channels / encoding 与 plan.version；
 * - GET /api/channels：current 里的 AES67 组地址、端口、载荷类型、声道数和映射
 *   （不读 /api/status 里恒为 null 的 format.aes67）；
 * - POST /api/format {sample_rate?, chunksize?} → POST /api/commit {engine_token}：两阶段；
 * - POST /api/device/retry：rate_asserted=false 时请求设备监督器立即重试一次并回读
 *   （T402：单击先弹二次确认，确认后才发请求；它会改设备监督器的重试节奏，可能短暂中断音频）；
 * - abort：POST /api/abort 丢弃草稿。
 *
 * 诚实边界（不把"控制面已切换"说成"设备已生效"）：
 * - 后端 format commit 的语义是"重建控制面引擎并丢弃正在跑的图"，响应显式带 device_restart_required：
 *   真实 ALSA 设备必须重开 PCM 流，只有重启 rt-host 后 /api/status 的 device_rate 才会变化；
 * - 页面把「控制面回执」与「设备回读（/api/status）」分成两栏显示，重启前不假装设备已按新速率运行；
 * - 编码（encoding）后端没有数据源：只显示「未接入」+ 原因 + 任务 R，不做只读占位假值；
 * - AES67 只来自 /api/channels；channels 不可用时显示该错误，不回退到 status 的空 AES67；
 * - 支持的采样率/块长来自后端能力（48k/96k、64/128）；设备是否真的支持由后端/设备拒绝，前端不猜。
 */
import { computed, onMounted, ref, watch } from 'vue'
import { useRouter } from 'vue-router'
import { useI18n } from 'vue-i18n'
import { ElMessage } from 'element-plus'
import RefreshButton from '@/components/RefreshButton.vue'
import StatRow from '@/components/StatRow.vue'
import ControlErrorNotice from '@/components/control/ControlErrorNotice.vue'
import ConfirmDialog from '@/components/common/ConfirmDialog.vue'
import { useConfirmGate } from '@/components/common/useConfirmGate'
import { retryReadbackConfirm } from '@/components/common/confirmGate'
import { useStatusPolling } from '@/composables/useStatusPolling'
import { isStatusStale, reasonForPath, runStateKind, runStateLabelKey } from '@/api/status'
import { aes67FromChannels } from '@/api/formatAes67'
import { annotateGapById, gapLocaleOf } from '@/api/capabilityGaps'
import { channelsState, refreshChannels } from '@/stores/channels'
import {
  SUPPORTED_BLOCK_SIZES,
  SUPPORTED_SAMPLE_RATES_HZ,
  type ControlCommitAck,
  type ControlDraft,
  type FormatPatch,
  controlErrorMessage
} from '@/api/control'
import {
  abortControlDraft,
  commitControlDraft,
  controlState,
  prepareFormat,
  retryDeviceReadback
} from '@/stores/control'
import { formatClock, formatDecimal, formatInteger, shortenId, toRateUnit } from '@/utils/format'
import { applyPendingLayer, clearPendingLayer, setPendingLayer, type PendingEntry } from '@/stores/pending'
import { formatDaemonError } from '@/api/daemonError'
import type { StatusKind } from '@/types/ui'

const { t, locale } = useI18n({ useScope: 'global' })
const router = useRouter()
const { state: statusState, refresh } = useStatusPolling()

onMounted(() => {
  void refreshChannels()
})
watch(
  () => statusState.loadedAt,
  (loadedAt) => {
    if (loadedAt !== null) {
      void refreshChannels()
    }
  }
)

const data = computed(() => statusState.data)
const localeId = computed(() => (locale.value === 'en-US' ? 'en-US' : 'zh-CN'))
const refreshing = computed(() => statusState.refreshing)
const controlBusy = computed(() => controlState.busy)
const controlError = computed(() => controlState.error)

const runState = computed<StatusKind>(() => (data.value === null ? 'unknown' : runStateKind(data.value.state)))
const faulted = computed(() => runState.value === 'faulted')
const safe = computed(() => data.value?.state.safe === true)
const writeLocked = computed(() => faulted.value || safe.value)
const lockReason = computed<string | null>(() => data.value?.state.last_error ?? null)

const stale = computed(() => isStatusStale(data.value))

const lastUpdateText = computed(() => {
  if (statusState.loadedAt === null) {
    return t('formatPage.band.neverUpdated')
  }
  const time = formatClock(statusState.loadedAt, localeId.value)
  return time === null ? t('formatPage.band.neverUpdated') : t('formatPage.band.lastUpdate', { time })
})

/* ------------------------------------------------------------ 格式化小工具 */

function rateText(hz: number | null): string | null {
  const unit = toRateUnit(hz)
  if (unit === null) {
    return null
  }
  const value = formatDecimal(unit.value, 2, localeId.value)
  return value === null ? null : value + ' ' + t(unit.unitKey)
}

function intText(value: number | null): string | null {
  return formatInteger(value, localeId.value)
}

function boolText(value: boolean | null): string | null {
  if (value === null) {
    return null
  }
  return value ? t('common.yes') : t('common.no')
}

/* ------------------------------------------------------------ 状态带与提示 */

const rateBadge = computed<{ kind: StatusKind; value: string | undefined }>(() => {
  const rate = rateText(data.value?.format.device_rate ?? null)
  if (rate === null) {
    return { kind: 'unknown', value: undefined }
  }
  return {
    kind: data.value?.format.rate_asserted === false ? 'muted' : 'safe',
    value: rate
  }
})

const runStateBadgeText = computed(() => {
  const key = data.value === null ? null : runStateLabelKey(data.value.state)
  if (key !== null) {
    return t(key)
  }
  return data.value?.state.value ?? undefined
})

const planVersionText = computed(() => {
  const version = data.value?.plan.version ?? null
  return version === null ? null : 'v' + (formatInteger(version, localeId.value) ?? String(version))
})

const rateAsserted = computed<boolean | null>(() => data.value?.format.rate_asserted ?? null)
const rateMismatch = computed(() => {
  const format = data.value?.format
  if (format === undefined || format === null) {
    return false
  }
  const plan = format.plan_rate
  const device = format.device_rate
  return plan !== null && device !== null && plan !== device
})

type NoticeTone = 'warn' | 'danger' | 'info'

const notices = computed<Array<{ tone: NoticeTone; text: string }>>(() => {
  const banners: Array<{ tone: NoticeTone; text: string }> = []
  const current = data.value
  if (current === null) {
    return banners
  }
  if (safe.value) {
    banners.push({
      tone: 'warn',
      text:
        lockReason.value === null
          ? t('formatPage.notice.safeReadOnly')
          : t('formatPage.notice.safeReadOnlyReason', { reason: lockReason.value })
    })
  } else if (faulted.value) {
    banners.push({
      tone: 'danger',
      text:
        lockReason.value === null
          ? t('formatPage.notice.faultedReadOnly')
          : t('formatPage.notice.faultedReadOnlyReason', { reason: lockReason.value })
    })
  }
  if (rateAsserted.value === false) {
    banners.push({ tone: 'warn', text: t('formatPage.notice.rateNotAsserted') })
  }
  if (rateMismatch.value) {
    banners.push({ tone: 'warn', text: t('formatPage.notice.rateMismatch') })
  }
  if (stale.value) {
    banners.push({ tone: 'warn', text: t('formatPage.notice.stale') })
  }
  if (statusState.error !== null) {
    const time =
      statusState.loadedAt === null
        ? t('common.dash')
        : formatClock(statusState.loadedAt, localeId.value) ?? t('common.dash')
    banners.push({ tone: 'warn', text: t('formatPage.notice.refreshFailed', { message: t(statusState.error.i18nKey), time }) })
  }
  return banners
})

/* -------------------------------------------------------------- 当前格式卡 */

interface KvRow {
  label: string
  value: string | null
  copy?: string | null
  reason?: string | null
  tone?: 'ok' | 'warn' | 'bad' | null
}

const aes67View = computed(() => {
  const info = channelsState.info
  if (info !== null) {
    return aes67FromChannels(info, null)
  }
  const error = channelsState.error
  const reason =
    error === null ? t('formatPage.current.aes67Loading') : error.detail ?? t(error.i18nKey)
  return aes67FromChannels(null, reason)
})

const currentRows = computed<KvRow[]>(() => {
  const current = data.value
  if (current === null) {
    return []
  }
  const format = current.format
  const aes67 = aes67View.value.fields
  const aes67Reason = aes67View.value.reasons
  const gapLocale = gapLocaleOf(locale.value)
  const encodingReason =
    format.encoding === null
      ? annotateGapById(
          reasonForPath(current, 'format.encoding') ?? t('formatPage.current.encodingReason'),
          'encoding',
          gapLocale
        )
      : null
  return [
    { label: t('formatPage.current.field.planRate'), value: rateText(format.plan_rate), reason: reasonForPath(current, 'format.plan_rate') },
    {
      label: t('formatPage.current.field.deviceRate'),
      value: rateText(format.device_rate),
      reason: reasonForPath(current, 'format.device_rate'),
      tone: rateAsserted.value === false ? 'warn' : null
    },
    {
      label: t('formatPage.current.field.rateAsserted'),
      value: boolText(format.rate_asserted),
      reason: reasonForPath(current, 'format.rate_asserted'),
      tone: format.rate_asserted === false ? 'warn' : null
    },
    { label: t('formatPage.current.field.blockFrames'), value: intText(format.block_frames), reason: reasonForPath(current, 'format.block_frames') },
    { label: t('formatPage.current.field.channels'), value: intText(format.channels), reason: reasonForPath(current, 'format.channels') },
    {
      label: t('formatPage.current.field.encoding'),
      value: format.encoding,
      reason: encodingReason
    },
    {
      label: t('formatPage.current.field.aes67Channels'),
      value: intText(aes67.channels),
      reason: aes67Reason.channels
    },
    {
      label: t('formatPage.current.field.aes67Map'),
      value: aes67.map === null ? null : aes67.map.length === 0 ? t('common.none') : aes67.map.join(','),
      reason: aes67Reason.map
    },
    {
      label: t('formatPage.current.field.aes67Group'),
      value: aes67.group,
      reason: aes67Reason.group
    },
    {
      label: t('formatPage.current.field.aes67Pt'),
      value: intText(aes67.pt),
      reason: aes67Reason.pt
    },
    {
      label: t('formatPage.current.field.aes67Port'),
      value: intText(aes67.port),
      reason: aes67Reason.port
    }
  ]
})

/** 卡片里的事实行：AES67 归 AES67 页，「方案速率」已经是上面的大数字。 */
const factRows = computed<KvRow[]>(() =>
  currentRows.value.filter((row) => !row.label.includes('AES67') && row.label !== t('formatPage.current.field.planRate'))
)

const currentTruth = computed(() => {
  const current = data.value
  if (current === null) {
    return 'notWired' as const
  }
  const format = current.format
  const anyValue =
    format.plan_rate !== null ||
    format.device_rate !== null ||
    format.rate_asserted !== null ||
    format.block_frames !== null ||
    format.channels !== null
  return anyValue ? ('actual' as const) : ('notWired' as const)
})

/* ------------------------------------------------------------------ 应用区 */

const selectedRate = ref<number | undefined>(undefined)
const selectedBlock = ref<number | undefined>(undefined)

function onRateSelect(value: unknown): void {
  selectedRate.value = typeof value === 'number' ? value : undefined
  publishPending()
}

function onBlockSelect(value: unknown): void {
  selectedBlock.value = typeof value === 'number' ? value : undefined
  publishPending()
}

/** 还原实际值 = 清空本地选择（不写设备，也不动服务端草稿）。 */
function onRevertToActual(): void {
  selectedRate.value = undefined
  selectedBlock.value = undefined
  publishPending()
}

/** 把本页草稿登记到顶栏「未应用的改动」，应用走 prepare→commit 同一条路径。 */
function publishPending(): void {
  const entries: PendingEntry[] = []
  const format = data.value?.format
  if (selectedRate.value !== undefined) {
    entries.push({
      key: 'format.sample_rate',
      label: t('formatPage.current.field.planRate'),
      from: format?.plan_rate === null || format?.plan_rate === undefined ? t('common.dash') : String(format.plan_rate),
      to: String(selectedRate.value)
    })
  }
  if (selectedBlock.value !== undefined) {
    entries.push({
      key: 'format.block_frames',
      label: t('formatPage.current.field.blockFrames'),
      from: format?.block_frames === null || format?.block_frames === undefined ? t('common.dash') : String(format.block_frames),
      to: String(selectedBlock.value)
    })
  }
  if (entries.length === 0) {
    clearPendingLayer('format')
    return
  }
  setPendingLayer({
    key: 'format',
    group: t('nav.format'),
    entries,
    apply: async (): Promise<void> => {
      await applyFormatPatch()
    },
    discard: (): void => {
      selectedRate.value = undefined
      selectedBlock.value = undefined
      clearPendingLayer('format')
    }
  })
}

const formatPatch = computed<FormatPatch>(() => {
  const patch: FormatPatch = {}
  if (selectedRate.value !== undefined) {
    patch.sample_rate = selectedRate.value
  }
  if (selectedBlock.value !== undefined) {
    patch.chunksize = selectedBlock.value
  }
  return patch
})

const hasPatch = computed(() => Object.keys(formatPatch.value).length > 0)

const canPrepare = computed(
  () => hasPatch.value && !writeLocked.value && controlState.busy === null
)

const formatDraft = computed<ControlDraft | null>(() =>
  controlState.draft !== null && controlState.draft.surface === 'format' ? controlState.draft : null
)

const commitBusy = computed(() => controlState.busy === 'commit')
const abortBusy = computed(() => controlState.busy === 'abort')

/** 一步应用：prepare→commit→回读校验；同时供顶栏「未应用的改动」使用。 */
async function applyFormatPatch(): Promise<void> {
  const patch = formatPatch.value
  if (Object.keys(patch).length === 0) {
    return
  }
  const draft = await prepareFormat(patch)
  if (draft === null) {
    // store 的 prepare/commit 失败不抛异常，原因在 controlState.error；直接用通用
    // 「后台没有返回草稿」会吞掉 daemon 的 code/message（T407：toast 与顶栏「应用全部」都丢）。
    throw new Error(controlErrorMessage(controlState.error) ?? t('formatPage.apply.prepareFailed'))
  }
  const ack = await commitControlDraft()
  if (ack === null) {
    throw new Error(controlErrorMessage(controlState.error) ?? t('formatPage.apply.commitFailed'))
  }
  const expectedRate = patch.sample_rate ?? null
  const expectedBlock = patch.chunksize ?? null
  await refresh()
  const format = data.value?.format
  const gotRate = format?.plan_rate ?? null
  const gotBlock = format?.block_frames ?? null
  if ((expectedRate !== null && gotRate !== expectedRate) || (expectedBlock !== null && gotBlock !== expectedBlock)) {
    throw new Error(
      t('formatPage.apply.readbackMismatch', {
        rate: expectedRate === null ? t('common.dash') : expectedRate,
        block: expectedBlock === null ? t('common.dash') : expectedBlock,
        gotRate: gotRate === null ? t('common.dash') : gotRate,
        gotBlock: gotBlock === null ? t('common.dash') : gotBlock
      })
    )
  }
  selectedRate.value = undefined
  selectedBlock.value = undefined
  publishPending()
}

/** 一步应用：和右下角面板共用 applyPendingLayer('format')；成功后记「已生效」。 */
async function onApplyFormat(): Promise<void> {
  if (controlState.busy !== null) {
    return
  }
  try {
    publishPending()
    const applied = await applyPendingLayer('format')
    if (!applied) {
      await applyFormatPatch()
    }
    ElMessage.success(t('formatPage.apply.applied'))
  } catch (cause) {
    const formatted = formatDaemonError(cause)
    const reason = formatted.length > 0 ? formatted : String(cause)
    ElMessage.error(t('formatPage.apply.applyFailed', { reason }))
  }
}

async function onCommit(): Promise<void> {
  const ack = await commitControlDraft()
  if (ack === null) {
    return
  }
  ElMessage.success(t('control.toast.committed'))
  await refresh()
}

async function onAbort(): Promise<void> {
  const ack = await abortControlDraft()
  if (ack !== null) {
    ElMessage.success(t('control.toast.aborted'))
  }
}

/* ---------------------------------------------- 重试回读的二次确认门（T402） */

/** 「重试回读」的确认门：单击只摆确认框（不碰设备监督器），确认后才发一次请求。 */
const {
  prompt: retryConfirm,
  running: retryConfirmRunning,
  ask: askRetryConfirm,
  approve: approveRetryConfirm,
  cancel: cancelRetryConfirm
} = useConfirmGate<null>(async () => {
  await runRetryReadback()
})

/** 单击「重试回读」：只摆确认框；确认前的点击不会发 POST /api/device/retry。 */
function onRetryReadback(): void {
  askRetryConfirm(retryReadbackConfirm(t), null)
}

/** 确认后才真正请求一次；失败由 control store 记下 daemon 原始 code/message，页面 ControlErrorNotice 原样显示。 */
async function runRetryReadback(): Promise<void> {
  const ack = await retryDeviceReadback()
  if (ack === null) {
    return
  }
  if (ack.rate_asserted === false) {
    ElMessage.warning(t('formatPage.current.retryStillUnasserted'))
  } else {
    ElMessage.success(t('formatPage.current.retryOk'))
  }
  await refresh()
}

/* -------------------------------------------------------------- 回执与历史 */

function surfaceText(surface: string | null): string | null {
  if (surface === null) {
    return null
  }
  const key = 'control.surface.' + surface
  const text = t(key)
  return text === key ? surface : text
}

function formatText(format: { sample_rate: number | null; block_size: number | null; channels: number | null }): string {
  return t('control.format.summary', {
    rate: format.sample_rate === null ? t('common.dash') : formatInteger(format.sample_rate, localeId.value) ?? t('common.dash'),
    block: format.block_size === null ? t('common.dash') : formatInteger(format.block_size, localeId.value) ?? t('common.dash'),
    channels: format.channels === null ? t('common.dash') : formatInteger(format.channels, localeId.value) ?? t('common.dash')
  })
}

const draftRows = computed<KvRow[]>(() => {
  const draft = controlState.draft
  if (draft === null) {
    return []
  }
  const rows: KvRow[] = [
    { label: t('control.receipt.surface'), value: surfaceText(draft.surface) },
    {
      label: t('control.receipt.engineToken'),
      value: shortenId(draft.engine_token, 8, 4),
      copy: draft.engine_token
    },
    {
      label: t('control.receipt.plannedVersion'),
      value: draft.planned_version === null ? null : formatInteger(draft.planned_version, localeId.value)
    }
  ]
  if (draft.changed !== null) {
    rows.push({ label: t('control.receipt.changed'), value: draft.changed ? t('common.yes') : t('common.no') })
  }
  if (draft.format !== null) {
    rows.push({ label: t('control.receipt.format'), value: formatText(draft.format) })
  }
  if (draft.device_restart_required !== null) {
    rows.push({
      label: t('control.receipt.deviceRestart'),
      value: draft.device_restart_required ? t('common.yes') : t('common.no')
    })
  }
  if (draft.note !== null) {
    rows.push({ label: t('control.receipt.note'), value: draft.note })
  }
  return rows
})

const commitRows = computed<KvRow[]>(() => {
  const ack: ControlCommitAck | null = controlState.lastCommit
  if (ack === null) {
    return []
  }
  const rows: KvRow[] = [
    { label: t('control.receipt.version'), value: ack.version === null ? null : formatInteger(ack.version, localeId.value) },
    { label: t('control.receipt.appliedBlock'), value: ack.applied_block === null ? null : formatInteger(ack.applied_block, localeId.value) }
  ]
  if (ack.changed !== null) {
    rows.push({ label: t('control.receipt.changed'), value: ack.changed ? t('common.yes') : t('common.no') })
  }
  if (ack.format !== null) {
    rows.push({ label: t('control.receipt.format'), value: formatText(ack.format) })
  }
  if (ack.device_restart_required !== null) {
    rows.push({
      label: t('control.receipt.deviceRestart'),
      value: ack.device_restart_required ? t('common.yes') : t('common.no')
    })
  }
  if (ack.graph_dropped === true) {
    rows.push({ label: t('control.receipt.graphDropped'), value: t('common.yes') })
  }
  if (ack.history_cleared === true) {
    rows.push({ label: t('control.receipt.historyCleared'), value: t('common.yes') })
  }
  return rows
})

const commitDeviceRestart = computed(() => controlState.lastCommit?.device_restart_required === true)

const appliedFormatText = computed(() => {
  const format = controlState.appliedFormat
  return format === null ? null : formatText(format)
})

const historyRows = computed(() => controlState.history)

const ACTION_KEYS: Record<string, string> = {
  mute: 'control.history.action.mute',
  prepare: 'control.history.action.prepare',
  commit: 'control.history.action.commit',
  abort: 'control.history.action.abort',
  retry: 'control.history.action.retry'
}

function actionText(action: string): string {
  const key = ACTION_KEYS[action]
  return key === undefined ? action : t(key)
}

function historyTime(at: number): string {
  return formatClock(at, localeId.value) ?? t('common.dash')
}

function goToRestart(): void {
  void router.push({ name: 'system', hash: '#system-restart' })
}

function onRefresh(): void {
  void refresh()
}
</script>

<template>
  <div class="format-v2">
    <header class="k-pagehead">
      <h1>{{ t('formatPage.pageTitle') }}</h1>
      <div class="sub">{{ t('formatPage.subtitle') }}</div>
      <span class="k-spacer" />
      <span class="k-small k-dim">{{ t('formatPage.band.runState') }} · {{ runStateBadgeText }}</span>
      <span class="k-small k-dim">{{ t('formatPage.band.deviceRate') }} · {{ rateBadge.value }}</span>
      <span class="k-small k-dim">{{ t('formatPage.band.planVersion') }} · {{ planVersionText ?? t('common.dash') }}</span>
      <span class="k-small k-dim mono">{{ lastUpdateText }}</span>
      <span class="k-own" :class="{ 'k-own--readonly': writeLocked }">
        {{ writeLocked ? t('formatPage.apply.lockedHint') : t('formatPage.apply.editable') }}
      </span>
      <RefreshButton :busy="refreshing" :label="t('formatPage.actions.refresh')" @click="onRefresh" />
    </header>

    <div v-if="data === null && statusState.phase === 'error'" class="banner banner--danger" role="alert">
      <div class="fatal">
        <span class="fatal__title">{{ t('formatPage.error.title') }}</span>
        <span>{{ statusState.error === null ? t('error.status.unknown') : t(statusState.error.i18nKey) }}</span>
      </div>
      <el-button type="primary" :loading="refreshing" @click="onRefresh">{{ t('common.retry') }}</el-button>
    </div>

    <ControlErrorNotice :error="controlError" @retry="onRefresh" />

    <p v-for="banner in notices" :key="banner.text" class="banner" :class="'banner--' + banner.tone" role="status">
      {{ banner.text }}
    </p>

    <section v-if="data" class="k-grid c2">
      <div class="k-card" :data-truth="currentTruth">
        <h3>{{ t('formatPage.current.titleV2') }}</h3>
        <div class="src">status.format</div>
        <div class="big-value">
          {{ data.format.plan_rate === null ? t('common.dash') : formatInteger(data.format.plan_rate, localeId) + ' Hz' }}
        </div>
        <div class="facts">
          <div v-for="row in factRows" :key="row.label" class="fact">
            <span class="k-small k-dim">{{ row.label }}</span>
            <span class="mono">{{ row.value === null ? t('common.dash') : row.value }}</span>
          </div>
        </div>
        <div v-if="rateAsserted === false" class="inline-warn" role="status">
          <span>{{ t('formatPage.current.rateNotAsserted') }}</span>
          <button
            class="k-btn k-btn--sm"
            type="button"
            data-testid="format-retry-readback"
            :disabled="controlBusy !== null"
            @click="onRetryReadback"
          >
            {{ t('formatPage.current.retryReadback') }}
          </button>
        </div>
      </div>

      <div class="k-card">
        <h3>{{ t('formatPage.apply.titleV2') }}</h3>
        <div class="src">{{ t('formatPage.apply.src') }}</div>
        <div class="pick">
          <div class="pick__label k-small k-dim">{{ t('formatPage.apply.field.sampleRate') }}</div>
          <div class="chips">
            <button
              v-for="rate in SUPPORTED_SAMPLE_RATES_HZ"
              :key="rate"
              class="k-chip"
              :class="{ on: selectedRate === rate }"
              type="button"
              :disabled="writeLocked || controlBusy !== null"
              @click="onRateSelect(rate)"
            >
              {{ formatInteger(rate, localeId) }}
            </button>
          </div>
        </div>
        <div class="pick">
          <div class="pick__label k-small k-dim">{{ t('formatPage.apply.field.block') }}</div>
          <div class="chips">
            <button
              v-for="frames in SUPPORTED_BLOCK_SIZES"
              :key="frames"
              class="k-chip"
              :class="{ on: selectedBlock === frames }"
              type="button"
              :disabled="writeLocked || controlBusy !== null"
              @click="onBlockSelect(frames)"
            >
              {{ formatInteger(frames, localeId) }} {{ t('formatPage.apply.frames') }}
            </button>
          </div>
        </div>
        <div class="k-row actions">
          <button class="k-btn primary" type="button" :disabled="!canPrepare || controlBusy !== null" @click="onApplyFormat">
            {{ controlBusy !== null ? t('common.loading') : t('formatPage.apply.applyAction') }}
          </button>
          <button class="k-btn ghost" type="button" :disabled="!hasPatch" @click="onRevertToActual">
            {{ t('formatPage.apply.revert') }}
          </button>
        </div>
        <p class="k-small k-dim note">
          {{ hasPatch ? t('formatPage.apply.twoPhaseNote') : t('formatPage.apply.selectHint') }}
        </p>
      </div>
    </section>

    <section v-if="formatDraft !== null || controlState.lastCommit !== null" class="k-card receipts">
      <h3>{{ t('control.receipt.title') }}</h3>
      <div v-if="formatDraft !== null" class="receipt-block">
        <div class="receipt-head">
          <span>{{ t('control.receipt.draftTitle') }}</span>
          <span class="k-small k-dim mono">{{ shortenId(formatDraft.engine_token, 8, 4) }}</span>
        </div>
        <ul class="kv-list">
          <StatRow
            v-for="row in draftRows"
            :key="row.label"
            :label="row.label"
            :value="row.value"
            :copy="row.copy ?? null"
            :reason="row.reason ?? null"
          />
        </ul>
        <div class="k-row actions">
          <button class="k-btn primary" type="button" :disabled="controlBusy !== null && !commitBusy" @click="onCommit">
            {{ commitBusy ? t('control.actions.committing') : t('control.actions.commit') }}
          </button>
          <button class="k-btn ghost" type="button" :disabled="controlBusy !== null && !abortBusy" @click="onAbort">
            {{ abortBusy ? t('control.actions.aborting') : t('control.actions.abort') }}
          </button>
        </div>
      </div>
      <div v-if="controlState.lastCommit !== null" class="receipt-block">
        <div class="receipt-head">
          <span>{{ t('control.receipt.commitTitle') }}</span>
          <span class="k-small k-dim mono">{{ controlState.lastCommitAt === null ? t('common.dash') : formatClock(controlState.lastCommitAt, localeId) }}</span>
        </div>
        <ul class="kv-list">
          <StatRow
            v-for="row in commitRows"
            :key="row.label"
            :label="row.label"
            :value="row.value"
            :copy="row.copy ?? null"
            :reason="row.reason ?? null"
          />
          <StatRow
            :label="t('formatPage.apply.field.controlFormat')"
            :value="appliedFormatText"
            :reason="appliedFormatText === null ? t('formatPage.apply.noControlReceipt') : null"
          />
        </ul>
        <div v-if="commitDeviceRestart" class="banner banner--warn" role="status">
          <div>
            <p class="restart-title">{{ t('formatPage.apply.restartTitle') }}</p>
            <p class="k-small k-dim">{{ t('formatPage.apply.restartDesc') }}</p>
          </div>
          <el-button size="small" @click="goToRestart">{{ t('control.deviceRestart.goto') }}</el-button>
        </div>
      </div>
      <div v-if="historyRows.length > 0" class="receipt-block">
        <div class="receipt-head">{{ t('control.history.title') }}</div>
        <ul class="control-history">
          <li v-for="(entry, index) in historyRows" :key="index" class="control-history__item">
            <span class="control-history__time mono">{{ historyTime(entry.at) }}</span>
            <span class="control-history__action">{{ actionText(entry.action) }}</span>
            <span class="control-history__state" :class="entry.ok ? 'control-history__state--ok' : 'control-history__state--failed'">
              {{ entry.ok ? t('control.history.ok') : t('control.history.failed') }}
            </span>
            <span v-if="entry.version !== null" class="control-history__meta mono">v{{ entry.version }}</span>
            <span v-if="entry.code !== null" class="control-history__meta mono">{{ entry.code }}</span>
          </li>
        </ul>
      </div>
    </section>

    <div v-else-if="statusState.phase === 'loading'" class="banner banner--info" aria-busy="true">
      {{ t('common.loading') }}
    </div>

    <!-- 二次确认（T402）：重试回读会让设备监督器立刻重读设备速率/状态，可能短暂中断音频，但不改配置。 -->
    <ConfirmDialog
      :open="retryConfirm !== null"
      :title="retryConfirm?.title ?? ''"
      :message="retryConfirm?.message ?? ''"
      :ok-label="retryConfirm?.ok ?? ''"
      :cancel-label="t('confirmGate.cancel')"
      :busy="retryConfirmRunning"
      @confirm="approveRetryConfirm"
      @cancel="cancelRetryConfirm"
    />
  </div>
</template>


<style scoped>
.format-page {
  display: flex;
  flex-direction: column;
  gap: var(--khaen-space-4);
  min-width: 0;
}

.format-page__updated {
  color: var(--khaen-text-muted);
  font-size: var(--khaen-font-aux);
  font-family: var(--khaen-font-mono);
  white-space: nowrap;
}

.format-page__fatal {
  align-items: flex-start;
  justify-content: space-between;
  flex-wrap: wrap;
  gap: var(--khaen-space-3);
}

.format-page__fatal-text {
  display: flex;
  flex-direction: column;
  gap: var(--khaen-space-1);
  min-width: 0;
}

.format-page__fatal-title {
  font-weight: 600;
}

.format-grid__span-7 {
  grid-column: span 7;
}

.format-grid__span-5 {
  grid-column: span 5;
}

.format-grid__span-12 {
  grid-column: span 12;
}

.format-current__warn {
  align-items: center;
  justify-content: space-between;
  gap: var(--khaen-space-2);
  flex-wrap: wrap;
}

.format-apply__group {
  display: flex;
  flex-direction: column;
  gap: var(--khaen-space-1);
  margin: 0;
  padding: 0;
  border: 0;
  min-width: 0;
}

.format-apply__legend {
  color: var(--khaen-text-secondary);
  font-size: var(--khaen-font-aux);
  padding: 0;
  margin-bottom: 4px;
}

.format-apply__actions {
  display: flex;
  align-items: center;
  gap: var(--khaen-space-2);
  flex-wrap: wrap;
}

.format-apply__actions :deep(.el-button) {
  min-height: 36px;
}

.format-apply__subheading {
  margin-top: var(--khaen-space-2);
  color: var(--khaen-text-secondary);
  font-size: var(--khaen-font-aux);
  font-weight: 600;
}

.format-apply__restart {
  align-items: flex-start;
  justify-content: space-between;
  gap: var(--khaen-space-2);
  flex-wrap: wrap;
}

.format-apply__restart-title {
  font-weight: 600;
}

.control-history {
  display: flex;
  flex-direction: column;
  gap: 6px;
  margin: 0;
  padding: 0;
  list-style: none;
}

.control-history__item {
  display: flex;
  align-items: baseline;
  gap: var(--khaen-space-2);
  flex-wrap: wrap;
  min-width: 0;
  padding-bottom: 4px;
  border-bottom: 1px dashed var(--khaen-border);
  font-size: var(--khaen-font-aux);
}

.control-history__time {
  color: var(--khaen-text-muted);
  font-size: 11px;
}

.control-history__action {
  color: var(--khaen-text);
}

.control-history__state--ok {
  color: var(--khaen-success);
}

.control-history__state--failed {
  color: var(--khaen-danger);
}

.control-history__meta {
  color: var(--khaen-text-secondary);
  font-size: 11px;
}

@media (max-width: 1279px) {
  .format-grid__span-7,
  .format-grid__span-5 {
    grid-column: span 12;
  }
}
</style>
