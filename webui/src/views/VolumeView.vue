<script setup lang="ts">
/**
 * 音量与静音页（终版设计 prototype-v2/volume.html）。
 *
 * 与原型的一处差异（已在页面注明）：控制协议**没有 master volume**，所以这里的
 * 「输出电平」写的是**逐 lane 保护增益**（surface=volume → prepare → commit），不是设备主音量。
 *
 * 纪律：
 * - 静音走 /api/mute，立即生效，回读来自 /api/status.state.muted，不做本地猜测；
 * - 电平两阶段：准备只生成草稿，应用才在块边界生效，放弃丢弃；
 * - 拿不到当前值就写明「不可读（daemon 未提供逐 lane 回读）」，绝不显示 0.0 dB 冒充（D-08）；
 * - 无改动时「应用」按钮禁用并说明「没有需要应用的改动」，点了也给提示，不许静默 return（D-07）；
 * - 失败提示一律带 daemon 原始 code + message（控制面 store 不抛异常，原因在 controlState.error）。
 */
import { computed, onMounted, ref, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import RefreshButton from '@/components/RefreshButton.vue'
import { ElMessage } from 'element-plus'
import {
  abortControlDraft,
  commitControlDraft,
  prepareVolume,
  setControlMute
} from '@/stores/control'
import { controlErrorMessage, volumeApplyGate } from '@/api/control'
import { formatDaemonError } from '@/api/daemonError'
import { refreshStatus, statusState } from '@/stores/status'
import { controlState } from '@/stores/control'
import DraftReview from '@/components/control/DraftReview.vue'
import MotuDeviceCard from '@/components/motu/MotuDeviceCard.vue'
import MotuVolumeReadback from '@/components/motu/MotuVolumeReadback.vue'
import MotuVolumeControl from '@/components/motu/MotuVolumeControl.vue'
import { useMotuPolling } from '@/components/motu/useMotuPolling'
import type { GainEntry } from '@/api/control'
import { applyPendingLayer, clearPendingLayer, setPendingLayer, type PendingEntry } from '@/stores/pending'

const { t } = useI18n({ useScope: 'global' })

const draftDb = ref(0)
/**
 * 已知的「已应用」值：daemon **没有逐 lane 增益回读**（docs/API.md 的 G3），所以进页面时是 null。
 * 只有本会话成功应用一次后，才知道控制面收下的目标值（也仅是本会话的记录，不是设备回读）。
 */
const appliedDb = ref<number | null>(null)
const busy = ref(false)

// MOTU 设备音量：设备侧音量（dB）与逐 lane 保护增益是两个东西，页面上必须分开显示。
const { state: motuState, refresh: refreshMotu } = useMotuPolling()

/** 只认 surface=volume 的草稿，别的页面留下的草稿不在这里渲染。 */
const volumeDraft = computed(() =>
  controlState.draft !== null && controlState.draft.surface === 'volume' ? controlState.draft : null
)

function onRefreshMotu(): void {
  void refreshMotu()
}

function onRefreshPage(): void {
  void refreshStatus()
  void refreshMotu()
}

const data = computed(() => statusState.data)
const muted = computed<boolean | null>(() => data.value?.state.muted ?? null)
const laneCount = computed(() => data.value?.format.channels ?? null)
/**
 * 「应用」门禁（D-07）：无改动 / lane 数未知 / 进行中 三态都收在纯函数里（api/control.ts 的
 * volumeApplyGate），按钮据此禁用，点击也给出具体原因——不再静默 return。
 * 有草稿的判定沿用「appliedDb=null 时以 0 dB 为起点」：否则用户拖了滑块也永远不算改动。
 */
const gate = computed(() =>
  volumeApplyGate({
    draftDb: draftDb.value,
    appliedDb: appliedDb.value,
    laneCount: laneCount.value,
    busy: busy.value
  })
)
const draftActive = computed(() => gate.value.dirty)
/** 按钮被禁用时的 title：说清到底缺什么（不是「未知错误」）。 */
const applyHint = computed<string | null>(() => {
  if (gate.value.block === 'busy') return t('volumeV2.controlBusy')
  if (gate.value.block === 'no_changes') return t('volumeV2.noChanges')
  if (gate.value.block === 'lanes_unknown') return t('volumeV2.lanesUnknown')
  return null
})

function fmt(db: number): string {
  return (db === 0 ? '0.0' : db.toFixed(1).replace('-', '−')) + ' dB'
}

const fullScaleText = computed(() =>
  draftDb.value === 0 ? t('volumeV2.fullScale') : t('volumeV2.belowFull', { db: Math.abs(draftDb.value).toFixed(1) })
)

const draftText = computed(() =>
  draftActive.value ? t('volumeV2.draftValue', { db: fmt(draftDb.value) }) : t('volumeV2.draftNone')
)

function buildGains(): GainEntry[] {
  const count = laneCount.value
  if (count === null) {
    return []
  }
  return Array.from({ length: count }, (_, lane) => ({ lane, gain_db: draftDb.value }))
}

/**
 * 一步应用：和右下角「未应用的改动」面板走**同一条** applyPendingLayer('volume')
 * （内部 prepare→commit），成功后该层立刻变成「已生效记录」，角标清零。
 */
async function onApply(): Promise<void> {
  // D-07：三种拦下原因各有明确文案，绝不静默 return。
  const state = gate.value
  if (state.block === 'busy') return
  if (state.block === 'no_changes') {
    ElMessage.info(t('volumeV2.noChanges'))
    return
  }
  if (state.block === 'lanes_unknown') {
    ElMessage.error(t('volumeV2.lanesUnknown'))
    return
  }
  busy.value = true
  try {
    publishPending()
    const applied = await applyPendingLayer('volume')
    if (!applied) {
      // 登记层被并发清掉（例如另一处「放弃」）时也要说明，不做无声空操作。
      ElMessage.info(t('volumeV2.noChanges'))
      return
    }
    ElMessage.success(t('volumeV2.applyDone'))
  } catch (cause) {
    ElMessage.error(t('volumeV2.applyFailed', { reason: formatDaemonError(cause) }))
  } finally {
    busy.value = false
  }
}

async function onDrop(): Promise<void> {
  if (busy.value) return
  busy.value = true
  try {
    await abortControlDraft()
    appliedDb.value = null
    ElMessage.success(t('volumeV2.dropDone'))
  } catch (cause) {
    ElMessage.error(t('volumeV2.applyFailed', { reason: formatDaemonError(cause) }))
  } finally {
    busy.value = false
  }
}

async function onToggleMute(): Promise<void> {
  if (busy.value || muted.value === null) return
  busy.value = true
  try {
    // D-11：控制面 store 的写操作**不抛异常**，失败返回 null 并把原因留在 controlState.error
    // （code + 后端 message）。这里必须把它显示出来，不能只弹「未知错误」。
    const ack = await setControlMute(!muted.value)
    if (ack === null) {
      ElMessage.error(t('volumeV2.muteFailed', { reason: controlErrorMessage(controlState.error) ?? t('volumeV2.controlBusy') }))
      return
    }
    await refreshStatus()
  } catch (cause) {
    ElMessage.error(t('volumeV2.muteFailed', { reason: formatDaemonError(cause) }))
  } finally {
    busy.value = false
  }
}

/** 电平草稿登记到顶栏清单：应用 = prepare(volume) → commit，两步都在这里，避免两个入口分叉。 */
function publishPending(): void {
  if (laneCount.value === null || !draftActive.value) {
    clearPendingLayer('volume')
    return
  }
  const entry: PendingEntry = {
    key: 'level',
    label: t('volumeV2.levelTitle'),
    from: appliedDb.value === null ? t('volumeV2.unknown') : fmt(appliedDb.value),
    to: fmt(draftDb.value)
  }
  setPendingLayer({
    key: 'volume',
    group: t('nav.volume'),
    entries: [entry],
    apply: async (): Promise<void> => {
      // prepare/commit 失败都不抛异常（store 记 state.error 并返回 null）：这里把 daemon 的
      // code · message 原样抛给「未应用的改动」面板，别让用户只看到「未知错误」。
      const draft = await prepareVolume(buildGains())
      if (draft === null) {
        throw new Error(controlErrorMessage(controlState.error) ?? t('volumeV2.controlBusy'))
      }
      const ack = await commitControlDraft()
      if (ack === null) {
        throw new Error(controlErrorMessage(controlState.error) ?? t('volumeV2.controlBusy'))
      }
      appliedDb.value = draftDb.value
      await refreshStatus()
    },
    discard: (): void => {
      draftDb.value = appliedDb.value ?? 0
      clearPendingLayer('volume')
    }
  })
}

watch([draftDb, appliedDb, laneCount], () => {
  publishPending()
})

onMounted(() => {
  void refreshStatus()
})
</script>

<template>
  <div class="volume-v2">
    <header class="k-pagehead">
      <h1>{{ t('volumeV2.title') }}</h1>
      <div class="sub">{{ t('volumeV2.sub') }}</div>
      <span class="k-spacer" />
      <span class="k-own">{{ t('volumeV2.editable') }}</span>
      <RefreshButton :busy="statusState.refreshing" @click="onRefreshPage" />
    </header>

    <section class="k-grid c2">
      <div class="k-card">
        <h3>{{ t('volumeV2.levelTitle') }}</h3>
        <div class="src">{{ t('volumeV2.levelSrc') }}</div>

        <!-- D-08：当前值没有回读来源 → 明说「不可读」，绝不把草稿的 0.0 dB 冒充成当前值。 -->
        <div class="level-value" :class="{ 'is-unknown': appliedDb === null }">
          {{ appliedDb === null ? t('volumeV2.noReadback') : fmt(appliedDb) }}
        </div>
        <div class="k-small k-dim">
          {{ appliedDb === null ? t('volumeV2.noReadbackHint') : t('volumeV2.controlAckHint') }}
        </div>

        <input
          v-model.number="draftDb"
          class="level-slider"
          type="range"
          min="-60"
          max="0"
          step="0.5"
          :aria-label="t('volumeV2.handle')"
        />

        <p class="k-small k-dim draft-target">{{ t('volumeV2.draftTarget', { db: fmt(draftDb) }) }}</p>
        <p class="k-small k-dim">{{ fullScaleText }}</p>

        <div class="k-row actions">
          <button
            class="k-btn primary"
            type="button"
            :disabled="busy || !gate.canApply"
            :title="applyHint ?? undefined"
            @click="onApply"
          >
            {{ t('volumeV2.apply') }}
          </button>
          <button class="k-btn ghost" type="button" :disabled="busy || !draftActive" @click="onDrop">
            {{ t('volumeV2.drop') }}
          </button>
        </div>

        <p class="k-small k-dim draft">{{ draftText }}</p>
        <p class="k-small k-dim deviation">{{ t('volumeV2.levelDeviation') }}</p>
      </div>

      <div class="k-card">
        <h3>{{ t('volumeV2.muteTitle') }}</h3>
        <div class="src">{{ t('volumeV2.muteSrc') }}</div>

        <div class="mute-state" :class="muted === true ? 'is-muted' : ''">
          {{ muted === null ? t('volumeV2.unknown') : muted ? t('volumeV2.muted') : t('volumeV2.unmuted') }}
        </div>

        <button
          class="k-btn mute-btn"
          :class="muted === true ? 'primary' : 'danger'"
          type="button"
          :disabled="busy || muted === null"
          @click="onToggleMute"
        >
          {{ muted === true ? t('volumeV2.unmuteAction') : t('volumeV2.muteAction') }}
        </button>

        <div class="k-between k-small readback">
          <span class="k-muted">{{ t('volumeV2.readback') }}</span>
          <span class="k-mono">
            {{ t('volumeV2.readbackValue', { value: muted === null ? t('volumeV2.unknown') : String(muted) }) }}
          </span>
        </div>

        <div class="k-between k-small">
          <span class="k-muted">{{ t('volumeV2.lanes') }}</span>
          <span class="k-mono">{{ laneCount === null ? t('volumeV2.unknown') : laneCount }}</span>
        </div>
      </div>
    </section>

    <section class="k-card motu">
      <h3>{{ t('volumeV2.deviceTitle') }}</h3>
      <p class="k-small k-dim motu-note">{{ t('motu.gainsSeparation') }}</p>
      <MotuDeviceCard
        :status="motuState.status"
        :error="motuState.error"
        :loaded-at="motuState.loadedAt"
        :busy="motuState.refreshing"
        @refresh="onRefreshMotu"
      />
      <MotuVolumeReadback :status="motuState.status" />
      <MotuVolumeControl :status="motuState.status" />
    </section>

    <DraftReview
      v-if="volumeDraft !== null"
      :draft="volumeDraft"
      :busy="busy"
      @commit="onApply"
      @abort="onDrop"
    />
  </div>
</template>

<style scoped>
.volume-v2 {
  display: flex;
  flex-direction: column;
  gap: 16px;
}

.src {
  margin-top: 6px;
  font-family: var(--khaen-font-mono);
  font-size: var(--khaen-font-micro);
  color: var(--khaen-text-muted);
}

.level-value {
  margin-top: 14px;
  font-size: 44px;
  font-weight: 700;
  color: var(--khaen-text);
  font-variant-numeric: tabular-nums;
}

/* 没有回读源时大号字显示的是说明句，按正文尺寸排，别用 44px 摆一句「不可读」。 */
.level-value.is-unknown {
  font-size: 16px;
  font-weight: 600;
  line-height: 1.4;
  color: var(--khaen-text-secondary);
}

.draft-target {
  margin-top: 8px;
}

.level-slider {
  width: 100%;
  margin-top: 14px;
  accent-color: var(--khaen-success);
}

.actions {
  margin-top: 12px;
  gap: 10px;
}

.draft {
  margin-top: 10px;
}

.deviation {
  margin-top: 14px;
  padding-top: 12px;
  border-top: 1px solid var(--khaen-border);
}

.mute-state {
  margin-top: 16px;
  font-size: 28px;
  font-weight: 700;
  color: var(--khaen-text);
}

.mute-state.is-muted {
  color: var(--khaen-danger);
}

.motu {
  display: flex;
  flex-direction: column;
  gap: 12px;
}

.motu-note {
  margin: 0;
}

.mute-btn {
  margin-top: 14px;
  min-height: 48px;
  min-width: 140px;
}

.readback {
  margin-top: 16px;
}

@media (max-width: 767px) {
  .volume-v2 .k-grid.c2 {
    grid-template-columns: minmax(0, 1fr);
  }
}
</style>
