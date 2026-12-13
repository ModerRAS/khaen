<script setup lang="ts">
/**
 * 手机「编辑已有连接」底部面板：增益滑杆（−60…0 dB）+ 数字框 + 断开 + 当前值回读。
 *
 * 语义（与桌面格子一致，只是更明确）：
 * - **当前值回读**单独显示：它来自 daemon 的 GET /api/routing（不是本地草稿），
 *   用户能看出「设备上现在是多少」和「我要改成多少」；
 * - 保存 / 断开都只写本地草稿（进「变更清单」），点「提交」才真正下发。
 */
import { ref } from 'vue'
import { useI18n } from 'vue-i18n'
import Sheet from '@/components/Sheet.vue'

const props = defineProps<{
  title: string
  /** daemon 回读的当前值文本（未连接也照实写）。 */
  readbackText: string
  /** 当前显示增益（草稿优先）。 */
  gainDb: number
  /** 当前显示是否连接。 */
  connected: boolean
}>()

const emit = defineEmits<{
  (event: 'close'): void
  (event: 'save', payload: { gainDb: number; connected: boolean }): void
}>()

const { t } = useI18n({ useScope: 'global' })

const gain = ref<number>(props.gainDb)

function clampGain(value: number): number {
  if (!Number.isFinite(value)) return props.gainDb
  return Math.min(0, Math.max(-60, Math.round(value * 10) / 10))
}

function onNumber(event: Event): void {
  const target = event.target
  if (!(target instanceof HTMLInputElement)) return
  gain.value = clampGain(target.value === '' ? props.gainDb : Number(target.value))
}
</script>

<template>
  <Sheet :title="title" :close-label="t('routingV2.mobilePickerClose')" @close="emit('close')">
    <p class="edit-readback" data-testid="edit-readback">{{ readbackText }}</p>

    <label class="edit-field">
      <span>{{ t('routingV2.mobileGain') }}</span>
      <b class="k-mono">{{ clampGain(gain).toFixed(1) }} dB</b>
    </label>
    <input
      v-model.number="gain"
      class="gain-range"
      type="range"
      min="-60"
      max="0"
      step="0.5"
      :aria-label="t('routingV2.mobileGain')"
      data-testid="edit-gain-range"
    />
    <input
      class="gain-number"
      type="number"
      min="-60"
      max="0"
      step="0.5"
      inputmode="decimal"
      :value="clampGain(gain)"
      :aria-label="t('routingV2.mobileGain')"
      data-testid="edit-gain-number"
      @input="onNumber"
    />

    <template #actions>
      <button
        class="k-btn ghost"
        type="button"
        data-testid="edit-disconnect"
        @click="emit('save', { gainDb: clampGain(gain), connected: false })"
      >
        {{ t('routingV2.mobileDisconnect') }}
      </button>
      <button
        class="k-btn primary"
        type="button"
        data-testid="edit-save"
        @click="emit('save', { gainDb: clampGain(gain), connected: true })"
      >
        {{ t('routingV2.mobileSave') }}
      </button>
    </template>
  </Sheet>
</template>

<style scoped>
.edit-readback {
  margin: 0;
  padding: 8px 10px;
  border-radius: 10px;
  border: 1px solid var(--khaen-border);
  background: var(--khaen-tile);
  font-family: var(--khaen-font-mono);
  font-size: 12px;
  color: var(--khaen-text-secondary);
  overflow-wrap: anywhere;
}

.edit-field {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  font-size: 13px;
  color: var(--khaen-text-secondary);
}

.gain-range {
  width: 100%;
  min-width: 0;
  height: 44px;
  accent-color: var(--khaen-accent);
}

.gain-number {
  width: 100%;
  max-width: 160px;
  height: 44px;
  padding: 0 10px;
  border-radius: 10px;
  border: 1px solid var(--khaen-border-strong);
  background: var(--khaen-bg);
  color: var(--khaen-text);
  font-family: var(--khaen-font-mono);
  text-align: right;
}
</style>
