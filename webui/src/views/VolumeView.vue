<script setup lang="ts">
/**
 * 音量页（D-030）：**一个滑块 + 当前 dB + 静音开关**，外加一块「静音恢复状态」。
 *
 * 语义（硬约束）：
 * - 软件内总音量，与声卡/功放硬件音量无关（设备音量不在这页，也不写 CueMix）；
 * - 范围 −60…0 dB，上限恒为 0（只减不增）；−60 及以下视作静音；
 * - 与每通道增益相乘：通道增益管校准/平衡，这里管“现在多大声”；
 * - 静音开关复用既有 program_mute（`muted` 字段），和总音量是两件事。
 *
 * 交互纪律：
 * - 拖动只改本地值；松手（change）或点“应用”才下发；
 * - 下发成功后**用回读值刷新**（不是只弹一个成功提示）；
 * - 失败显示 daemon 原始 code + message（不写“未知错误”）；
 * - 当前值不可读时显示 daemon 给的具体原因，不拿 0 dB 冒充（D-008）。
 *
 * 静音恢复状态（T44，docs/API.md §14）：rt-host 重启后 daemon 按用户上次的静音意图恢复，
 * 本页显示事实（状态 / 原因 / 期望与实测是否一致），**不加警告样式、不加感叹号**
 * （D-026：显示状态而不是警告）；字段全部来自 /api/status，缺字段显示「未上报」。
 */
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { ElMessage } from 'element-plus'
import PageHeader from '@/components/PageHeader.vue'
import PanelCard from '@/components/PanelCard.vue'
import RefreshButton from '@/components/RefreshButton.vue'
import ConfirmDialog from '@/components/common/ConfirmDialog.vue'
import { muteConfirm } from '@/components/common/confirmGate'
import { useConfirmGate } from '@/components/common/useConfirmGate'
import { formatDaemonError } from '@/api/daemonError'
import { fetchMuteRestoreStatus, type MuteRestoreView } from '@/api/muteRestore'
import {
  VOLUME_DB_MAX,
  VOLUME_DB_MIN,
  VOLUME_DB_STEP,
  fetchVolume,
  formatDb,
  isSilentDb,
  putVolumeDb,
  putVolumeMuted,
  type VolumeSnapshot
} from '@/api/volume'
import { apiClient } from '@/stores/session'
import { formatInteger, formatTimestamp } from '@/utils/format'

const { t, locale } = useI18n({ useScope: 'global' })

/** 最近一次读到的音量状态（null = 还没读到）。 */
const snapshot = ref<VolumeSnapshot | null>(null)
/** 滑块上的本地值：拖动只改它，未下发前不代表运行态。 */
const draftDb = ref<number>(VOLUME_DB_MAX)
const loading = ref(false)
const busy = ref(false)
/** 本页最近一次失败（daemon 原始 code + message；没有就 null）。 */
const errorText = ref<string | null>(null)

/** 静音恢复状态（/api/status §14；null = 还没读到）。 */
const restore = ref<MuteRestoreView | null>(null)
const restoreLoading = ref(false)
/** 最近一次读取静音恢复状态的失败（daemon 原文；成功后清空）。 */
const restoreError = ref<string | null>(null)

/** 静音恢复状态的轮询间隔（毫秒）：与概览页 /api/status 同频；页面隐藏时不发请求。 */
const RESTORE_POLL_INTERVAL_MS = 5000

const localeId = computed(() => (locale.value === 'en-US' ? 'en-US' : 'zh-CN'))

const appliedDb = computed<number | null>(() => snapshot.value?.db ?? null)
const muted = computed<boolean | null>(() => snapshot.value?.muted ?? null)
const available = computed(() => snapshot.value?.available === true && appliedDb.value !== null)
const dirty = computed(
  () => appliedDb.value !== null && Math.abs(draftDb.value - appliedDb.value) > 0.001
)
const silentAtDraft = computed(() => isSilentDb(draftDb.value))
const appliedSilent = computed(() => appliedDb.value !== null && isSilentDb(appliedDb.value))
const reasonText = computed<string | null>(() => {
  const current = snapshot.value
  if (current === null) return null
  if (current.reason !== null) return current.reason
  if (current.db === null) return current.reasons.db ?? null
  if (current.muted === null) return current.reasons.muted ?? null
  return null
})

const sliderMin = VOLUME_DB_MIN
const sliderMax = VOLUME_DB_MAX
const sliderStep = VOLUME_DB_STEP

/* ---------------------------------------------------------- 静音恢复状态（T44） */

const restoreState = computed<string | null>(() => restore.value?.restoreState ?? null)
const attemptsText = computed<string | null>(() => {
  const attempts = restore.value?.attempts ?? null
  return attempts === null ? null : formatInteger(attempts, localeId.value)
})

/** 恢复状态文案：五种后端取值各一句；未上报 / 未知取值如实显示，不猜。 */
const restoreStateText = computed<string>(() => {
  switch (restoreState.value) {
    case 'restored':
      return t('volumeV2.restore.state.restored')
    case 'pending':
      return t('volumeV2.restore.state.pending')
    case 'blocked':
      return t('volumeV2.restore.state.blocked')
    case 'failed':
      return attemptsText.value === null
        ? t('volumeV2.restore.state.failedUnknown')
        : t('volumeV2.restore.state.failed', { count: attemptsText.value })
    case 'disabled':
      return t('volumeV2.restore.state.disabled')
    case null:
      return t('truth.unreported')
    default:
      return t('volumeV2.restore.state.unknown', { state: restoreState.value })
  }
})

const restoreLine = computed(() => t('volumeV2.restore.line', { state: restoreStateText.value }))
const isFailed = computed(() => restoreState.value === 'failed')
const isDisabled = computed(() => restoreState.value === 'disabled')

const blockedReasonText = computed<string | null>(() => restore.value?.blockedReason ?? null)

/** 期望静音 ≠ 实测：说明两件事的区别，并给出当前恢复状态（数据都来自后端）。 */
const mismatchText = computed<string | null>(() => {
  const view = restore.value
  if (view === null || !view.mismatch) return null
  return t('volumeV2.restore.mismatch', {
    desired: view.desiredMute === true ? t('volumeV2.muted') : t('volumeV2.unmuted'),
    actual: view.actualMute === true ? t('volumeV2.muted') : t('volumeV2.unmuted'),
    state: restoreStateText.value
  })
})

/** 只有 restored 才显示恢复时刻（pending/failed 的旧时刻会误导）。 */
const restoredAtText = computed<string | null>(() => {
  if (restoreState.value !== 'restored') return null
  return formatTimestamp(restore.value?.restoredAt ?? null, localeId.value)
})

const lastAttemptAtText = computed<string | null>(() =>
  formatTimestamp(restore.value?.lastAttemptAt ?? null, localeId.value)
)

/** daemon 的英文说明：blocked 的原因已在 blocked_reason 原样显示时不重复。 */
const daemonDetailText = computed<string | null>(() => {
  const view = restore.value
  if (view === null || view.detail === null) return null
  if (view.restoreState === 'restored') return null
  if (view.restoreState === 'blocked' && view.blockedReason !== null) return null
  return view.detail
})

interface RawDaemonRow {
  label: string
  text: string
}

/** 折叠展示的 daemon 英文原文：blocked_reason 与 detail 相同文本只留一条。 */
const restoreRawRows = computed<RawDaemonRow[]>(() => {
  const rows: RawDaemonRow[] = []
  const seen = new Set<string>()
  const add = (label: string, text: string | null): void => {
    if (text === null || text.trim().length === 0 || seen.has(text)) return
    seen.add(text)
    rows.push({ label, text })
  }
  add(t('volumeV2.restore.reasonLabel'), blockedReasonText.value)
  add(t('volumeV2.restore.detailLabel'), daemonDetailText.value)
  return rows
})

let restoreTimer: ReturnType<typeof setInterval> | null = null

function startRestorePolling(): void {
  if (restoreTimer !== null) return
  restoreTimer = setInterval(() => {
    if (typeof document !== 'undefined' && document.visibilityState === 'hidden') return
    if (restoreLoading.value) return
    void loadRestore()
  }, RESTORE_POLL_INTERVAL_MS)
}

function stopRestorePolling(): void {
  if (restoreTimer === null) return
  clearInterval(restoreTimer)
  restoreTimer = null
}

/** 用一次回读刷新页面（成功后也走这里：不能只显示提示条）。 */
function applySnapshot(next: VolumeSnapshot): void {
  snapshot.value = next
  if (next.db !== null) {
    draftDb.value = next.db
  }
}

async function load(): Promise<void> {
  loading.value = true
  errorText.value = null
  try {
    applySnapshot(await fetchVolume(apiClient))
  } catch (cause) {
    errorText.value = formatDaemonError(cause)
  } finally {
    loading.value = false
  }
}

/**
 * 读静音恢复状态：失败不打断音量页（音量仍可正常操作），只在本块里显示 daemon 原文。
 * 保留上一次成功的数据，避免刷新失败时把事实清空。
 */
async function loadRestore(): Promise<void> {
  restoreLoading.value = true
  restoreError.value = null
  try {
    restore.value = await fetchMuteRestoreStatus(apiClient)
  } catch (cause) {
    restoreError.value = formatDaemonError(cause)
  } finally {
    restoreLoading.value = false
  }
}

/** 刷新按钮：音量与静音恢复一起读（两块都是只读回读）。 */
function refreshAll(): void {
  void load()
  void loadRestore()
}

/** 下发当前滑块值（松手 / 点“应用”）：成功后用回读值刷新。 */
async function commitDb(): Promise<void> {
  if (busy.value || !available.value) return
  const target = draftDb.value
  if (appliedDb.value !== null && Math.abs(target - appliedDb.value) <= 0.001) {
    return
  }
  busy.value = true
  errorText.value = null
  try {
    const result = await putVolumeDb(target, apiClient)
    applySnapshot(result)
    if (result.persisted === false && result.persistReason !== null) {
      errorText.value = result.persistReason
    } else {
      ElMessage.success(t('volumeV2.applied'))
    }
  } catch (cause) {
    errorText.value = formatDaemonError(cause)
  } finally {
    busy.value = false
  }
}

/**
 * 静音开关：复用既有 program_mute，成功后同样用回读值刷新。
 *
 * 禁用条件只看 `muted` 与 `busy`，不看 `available`：`available` 表示「主音量 dB 可读」，
 * 与静音状态是两条独立回读字段（`volume.ts` 的 reasons 也逐字段给）。旧写法把两者绑在一起，
 * 一旦 dB 读不到（例如引擎未起来、只报了 muted）整个静音开关就被禁掉——用户点不动又看不出原因。
 */
async function toggleMute(value?: string | number | boolean): Promise<void> {
  if (busy.value || muted.value === null) return
  const next = typeof value === 'boolean' ? value : !muted.value
  // T378：打开静音（true）只会变安静，直接下发；解除静音（false）会让声音立刻出来，必须先确认。
  const prompt = muteConfirm(t, { nextMuted: next })
  if (prompt === null) {
    await commitMute(next)
    return
  }
  askMuteConfirm(prompt, next)
}

/**
 * 解除静音的确认门（T378）：2026-12-14 巡检 F2 —— 旧实现单击开关就 PUT {muted:false}，
 * 等于把「是否出声」的总闸直接打开。确认框文案写清「声音会立刻出来」。
 */
const {
  prompt: confirmMuteRequest,
  running: confirmMuteRunning,
  ask: askMuteConfirm,
  approve: approveMuteConfirm,
  cancel: cancelMuteConfirm
} = useConfirmGate<boolean>(async (nextMuted) => {
  await commitMute(nextMuted)
})

/** 真正下发静音状态（用户点确认后才走到这里；静态单测钉这条）。 */
async function commitMute(nextMuted: boolean): Promise<void> {
  busy.value = true
  errorText.value = null
  try {
    const result = await putVolumeMuted(nextMuted, apiClient)
    applySnapshot(result)
    ElMessage.success(t('volumeV2.muteApplied'))
  } catch (cause) {
    errorText.value = formatDaemonError(cause)
  } finally {
    busy.value = false
  }
}

onMounted(() => {
  void load()
  void loadRestore()
  startRestorePolling()
})

onBeforeUnmount(() => {
  stopRestorePolling()
})
</script>

<template>
  <div class="volume-page">
    <PageHeader title-key="volumeV2.title" subtitle-key="volumeV2.subtitle">
      <template #actions>
        <RefreshButton :busy="loading || restoreLoading" @click="refreshAll" />
      </template>
    </PageHeader>

    <p v-if="errorText !== null" class="banner banner--danger" role="alert">
      {{ t('volumeV2.failed', { reason: errorText }) }}
    </p>

    <div class="grid-12">
      <PanelCard class="span-8" title-key="volumeV2.cardTitle">
        <div class="level">
          <span class="level__value" :class="{ 'level__value--unknown': !available }">
            {{ appliedDb === null ? t('volumeV2.unreadable') : formatDb(appliedDb) }}
          </span>
          <span v-if="available && appliedSilent" class="level__hint">
            {{ t('volumeV2.silent') }}
          </span>
        </div>
        <p v-if="!available" class="aux-text level__reason" role="status">
          {{
            t('volumeV2.unavailableReason', {
              reason:
                reasonText === null
                  ? t('volumeV2.reasonMissing')
                  : t('volumeV2.reasonSeeDetails')
            })
          }}
        </p>
        <!-- 后端英文原文只许进折叠详情（layout-quality 判据：正文不得出现长英文段落）。 -->
        <details v-if="reasonText !== null" class="volume-raw level__raw">
          <summary>{{ t('volumeV2.rawSummary') }}</summary>
          <p class="volume-raw__text k-mono">{{ reasonText }}</p>
        </details>

        <input
          v-model.number="draftDb"
          class="volume-slider"
          type="range"
          :min="sliderMin"
          :max="sliderMax"
          :step="sliderStep"
          :disabled="!available || busy"
          :aria-label="t('volumeV2.handle')"
          @change="commitDb"
        />
        <div class="scale aux-text">
          <span>{{ t('volumeV2.scaleMin') }}</span>
          <span>{{ t('volumeV2.scaleMax') }}</span>
        </div>

        <div class="actions">
          <el-button
            type="primary"
            :loading="busy"
            :disabled="!available || busy || !dirty"
            @click="commitDb"
          >
            {{ t('volumeV2.apply') }}
          </el-button>
          <span v-if="dirty" class="aux-text">
            {{ t('volumeV2.pending', { db: formatDb(draftDb) }) }}
          </span>
          <span v-else-if="silentAtDraft && !available" class="aux-text">
            {{ t('volumeV2.silent') }}
          </span>
        </div>
      </PanelCard>

      <PanelCard class="span-4" title-key="volumeV2.muteTitle">
        <div class="mute">
          <el-switch
            :model-value="muted === true"
            :disabled="busy || muted === null"
            :aria-label="t('volumeV2.muteTitle')"
            @change="toggleMute"
          />
          <span class="mute__state">
            {{ muted === null ? t('volumeV2.muteUnknown') : muted ? t('volumeV2.muted') : t('volumeV2.unmuted') }}
          </span>
        </div>
        <p class="aux-text">
          {{ muted === true ? t('volumeV2.unmuteHint') : t('volumeV2.muteHint') }}
        </p>
      </PanelCard>

      <PanelCard class="span-12" title-key="volumeV2.restore.title">
        <p class="restore__line">
          <span class="restore__state">{{ restoreLine }}</span>
        </p>
        <p v-if="restoreError !== null" class="restore__note aux-text" role="status">
          {{ t('volumeV2.restore.loadFailed', { reason: restoreError }) }}
        </p>
        <p v-if="blockedReasonText !== null" class="restore__note aux-text">
          {{ t('volumeV2.restore.reason', { reason: t('volumeV2.restore.reasonSeeDetails') }) }}
        </p>
        <p v-if="mismatchText !== null" class="restore__note aux-text">
          {{ mismatchText }}
        </p>
        <div v-if="restoredAtText !== null || isFailed" class="restore__facts">
          <span v-if="restoredAtText !== null" class="restore__fact">
            {{ t('volumeV2.restore.restoredAt', { time: restoredAtText }) }}
          </span>
          <template v-if="isFailed">
            <span class="restore__fact">
              {{ t('volumeV2.restore.lastAttemptAt', { time: lastAttemptAtText ?? t('truth.unreported') }) }}
            </span>
            <!-- 后端只把退避时长写进 detail（没有结构化的下次重试时刻）：有 detail 就不重复，没有才如实说未上报 -->
            <span v-if="daemonDetailText === null" class="restore__fact">
              {{ t('volumeV2.restore.nextAttemptAt', { time: t('truth.unreported') }) }}
            </span>
          </template>
        </div>
        <p v-if="daemonDetailText !== null" class="restore__note aux-text">
          {{ t('volumeV2.restore.daemonDetail', { detail: t('volumeV2.restore.detailSeeDetails') }) }}
        </p>
        <details v-if="restoreRawRows.length > 0" class="volume-raw restore__raw">
          <summary>{{ t('volumeV2.rawSummary') }}</summary>
          <dl class="volume-raw__list">
            <template v-for="row in restoreRawRows" :key="row.label">
              <dt class="volume-raw__label">{{ row.label }}</dt>
              <dd class="volume-raw__text k-mono">{{ row.text }}</dd>
            </template>
          </dl>
        </details>
        <p class="restore__note aux-text">
          {{ isDisabled ? t('volumeV2.restore.disabledHint') : t('volumeV2.restore.hint') }}
        </p>
      </PanelCard>
    </div>

    <!-- 解除静音的二次确认（T378）：静音方向直接下发，只有「解除静音」走这里。 -->
    <ConfirmDialog
      :open="confirmMuteRequest !== null"
      :title="confirmMuteRequest?.title ?? ''"
      :message="confirmMuteRequest?.message ?? ''"
      :ok-label="confirmMuteRequest?.ok ?? ''"
      :cancel-label="t('confirmGate.cancel')"
      :busy="confirmMuteRunning"
      @confirm="approveMuteConfirm"
      @cancel="cancelMuteConfirm"
    />
  </div>
</template>

<style scoped>
.volume-page {
  display: flex;
  flex-direction: column;
  gap: var(--khaen-space-4);
  min-width: 0;
}

.span-8 {
  grid-column: span 8;
}

.span-4 {
  grid-column: span 4;
}

.span-12 {
  grid-column: span 12;
}

.level {
  display: flex;
  align-items: baseline;
  gap: var(--khaen-space-2);
  flex-wrap: wrap;
}

.level__value {
  font-size: 48px;
  font-weight: 700;
  line-height: 1.1;
  font-variant-numeric: tabular-nums;
  color: var(--khaen-text);
}

.level__value--unknown {
  font-size: 18px;
  font-weight: 600;
  color: var(--khaen-text-secondary);
}

.level__hint {
  color: var(--khaen-warning);
  font-size: var(--khaen-font-aux);
}

.level__reason {
  margin: 0;
  overflow-wrap: anywhere;
}

.volume-slider {
  width: 100%;
  margin-top: var(--khaen-space-2);
  min-height: 32px;
  accent-color: var(--khaen-success);
}

.scale {
  display: flex;
  justify-content: space-between;
  margin-top: 4px;
}

.actions {
  display: flex;
  align-items: center;
  gap: var(--khaen-space-2);
  flex-wrap: wrap;
  margin-top: var(--khaen-space-2);
}

.mute {
  display: flex;
  align-items: center;
  gap: var(--khaen-space-2);
  flex-wrap: wrap;
}

.mute__state {
  font-size: var(--khaen-font-body);
  font-weight: 600;
}

.restore__line {
  margin: 0;
  font-size: var(--khaen-font-body);
}

.restore__state {
  font-weight: 600;
  overflow-wrap: anywhere;
}

.restore__note {
  margin: 0;
  overflow-wrap: anywhere;
}

.volume-raw {
  font-size: var(--khaen-font-aux);
  color: var(--khaen-text-secondary);
}

.volume-raw > summary {
  cursor: pointer;
  width: fit-content;
}

.level__raw {
  margin-top: 4px;
}

.volume-raw__list {
  display: grid;
  grid-template-columns: max-content minmax(0, 1fr);
  gap: 4px var(--khaen-space-2);
  margin: 6px 0 0;
}

.volume-raw__label,
.volume-raw__text {
  margin: 0;
  overflow-wrap: anywhere;
}

.volume-raw__text {
  white-space: pre-wrap;
}

.restore__facts {
  display: flex;
  flex-wrap: wrap;
  gap: 2px var(--khaen-space-4);
  color: var(--khaen-text-secondary);
  font-size: var(--khaen-font-aux);
}

.restore__fact {
  font-variant-numeric: tabular-nums;
}

@media (max-width: 1023px) {
  .span-8,
  .span-4 {
    grid-column: span 12;
  }
}
</style>
