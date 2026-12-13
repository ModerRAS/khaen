<script setup lang="ts">
/**
 * 手机「编辑已有连接」底部面板：增益滑杆（−60…0 dB）+ 数字框 + 断开 + 当前值回读。
 *
 * 语义（与桌面格子一致，只是更明确）：
 * - **当前值回读**单独显示：它来自 daemon 的 GET /api/routing（不是本地草稿），
 *   用户能看出「设备上现在是多少」和「我要改成多少」；
 * - 保存 / 断开都只写本地草稿（进「变更清单」），点「提交」才真正下发。
 */
import { computed, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import Sheet from '@/components/Sheet.vue'
import { formatNumericText } from '@/lib/numericDraft'
import { readGainDraft } from '@/lib/controlDrafts'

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

/** 数值模型：滑杆与保存都用它（永远是有限数，避免 `.toFixed` 之类在中间态炸掉）。 */
function clampGain(value: number): number {
  if (!Number.isFinite(value)) return props.gainDb
  return Math.min(0, Math.max(-60, Math.round(value * 10) / 10))
}

const gain = ref<number>(clampGain(props.gainDb))
/**
 * 数字框里**用户键入的原文**（2026-12-13 输入缺陷清扫）：
 * 旧实现 `:value="clampGain(gain)"` + `@input` 回写数值——键入 `-`（负数第一步）时
 * Number('-') 不是有限数，clampGain 回退到当前增益，渲染再把 DOM 值改回去，
 * 手机面板上**根本打不进负增益**。现在中间态只留在字面草稿，非法文本标红并拦住保存。
 */
const gainText = ref<string>(formatNumericText(clampGain(props.gainDb), 1))
const gainDraft = computed(() => readGainDraft(gainText.value))
const gainStatus = computed(() => gainDraft.value.status)
const gainNotice = computed<string | null>(() => {
  const draft = gainDraft.value
  if (draft.notice === 'invalid') return t('routingV2.draftGainInvalid')
  if (draft.notice === 'out_of_range') {
    return t('routingV2.draftGainClamped', {
      raw: formatNumericText(draft.raw, 1),
      clamped: formatNumericText(draft.clamped, 1)
    })
  }
  return null
})

function syncGain(next: number): void {
  gain.value = clampGain(next)
  gainText.value = formatNumericText(gain.value, 1)
}

function onSlider(event: Event): void {
  const target = event.target
  if (!(target instanceof HTMLInputElement)) return
  syncGain(Number(target.value))
}

/** 数字框键入：原文留在框里；能解析成有限数才写模型；越界夹取并**显式提示**。 */
function onNumber(event: Event): void {
  const target = event.target
  if (!(target instanceof HTMLInputElement)) return
  const text = target.value
  gainText.value = text
  // 规则见 lib/controlDrafts.ts：能解析就写模型；越界夹取（同时提示）；不是数字就只标红。
  const draft = readGainDraft(text)
  if (draft.commit !== undefined) gain.value = clampGain(draft.commit)
  // invalid / 空：不改数值模型，等用户改正（保存按钮已禁用）
}

const canSave = computed(() => gainStatus.value !== 'invalid')
</script>

<template>
  <Sheet :title="title" :close-label="t('routingV2.mobilePickerClose')" @close="emit('close')">
    <p class="edit-readback" data-testid="edit-readback">{{ readbackText }}</p>

    <label class="edit-field">
      <span>{{ t('routingV2.mobileGain') }}</span>
      <b class="k-mono">{{ clampGain(gain).toFixed(1) }} dB</b>
    </label>
    <input
      class="gain-range"
      type="range"
      min="-60"
      max="0"
      step="0.5"
      :value="clampGain(gain)"
      :aria-label="t('routingV2.mobileGain')"
      data-testid="edit-gain-range"
      @input="onSlider"
    />
    <!--
      type="text" + inputmode="decimal": a type="number" input sanitises "-" to an
      empty .value, so a negative gain can never be typed; text keeps the intermediate
      keystrokes and only a parseable value reaches the numeric model.
    -->
    <input
      class="gain-number"
      :class="{ 'gain-number--bad': gainStatus === 'invalid' }"
      type="text"
      inputmode="decimal"
      autocomplete="off"
      :value="gainText"
      :aria-label="t('routingV2.mobileGain')"
      :aria-invalid="gainStatus === 'invalid' ? 'true' : undefined"
      data-testid="edit-gain-number"
      @input="onNumber"
    />
    <p v-if="gainNotice !== null" class="edit-notice" role="status" data-testid="edit-gain-notice">
      {{ gainNotice }}
    </p>

    <template #actions>
      <button
        class="k-btn ghost"
        type="button"
        :disabled="!canSave"
        data-testid="edit-disconnect"
        @click="emit('save', { gainDb: clampGain(gain), connected: false })"
      >
        {{ t('routingV2.mobileDisconnect') }}
      </button>
      <button
        class="k-btn primary"
        type="button"
        :disabled="!canSave"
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

.gain-number--bad {
  border-color: var(--khaen-danger);
  color: var(--khaen-danger);
}

.edit-notice {
  margin: 0;
  font-size: var(--khaen-font-aux);
  color: var(--khaen-warning);
  overflow-wrap: anywhere;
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
