<script setup lang="ts">
/**
 * 音量页（D-030）：**一个滑块 + 当前 dB + 静音开关**。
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
 */
import { computed, onMounted, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { ElMessage } from 'element-plus'
import PageHeader from '@/components/PageHeader.vue'
import PanelCard from '@/components/PanelCard.vue'
import RefreshButton from '@/components/RefreshButton.vue'
import { formatDaemonError } from '@/api/daemonError'
import { apiClient } from '@/stores/session'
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

const { t } = useI18n({ useScope: 'global' })

/** 最近一次读到的状态（null = 还没读到）。 */
const snapshot = ref<VolumeSnapshot | null>(null)
/** 滑块上的本地值：拖动只改它，未下发前不代表运行态。 */
const draftDb = ref<number>(VOLUME_DB_MAX)
const loading = ref(false)
const busy = ref(false)
/** 本页最近一次失败（daemon 原始 code + message；没有就 null）。 */
const errorText = ref<string | null>(null)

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

/** 静音开关：复用既有 program_mute，成功后同样用回读值刷新。 */
async function toggleMute(): Promise<void> {
  if (busy.value || muted.value === null) return
  busy.value = true
  errorText.value = null
  try {
    const result = await putVolumeMuted(!muted.value, apiClient)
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
})
</script>

<template>
  <div class="volume-page">
    <PageHeader title-key="volumeV2.title" subtitle-key="volumeV2.subtitle">
      <template #actions>
        <RefreshButton :busy="loading" @click="load" />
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
          {{ t('volumeV2.unavailableReason', { reason: reasonText ?? t('volumeV2.reasonMissing') }) }}
        </p>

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
            :disabled="!available || busy || muted === null"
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
    </div>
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

@media (max-width: 1023px) {
  .span-8,
  .span-4 {
    grid-column: span 12;
  }
}
</style>
