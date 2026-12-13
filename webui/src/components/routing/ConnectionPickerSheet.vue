<script setup lang="ts">
/**
 * 手机「添加连接」底部选择器（两步）：多选对端 → 逐条设增益 → 加入变更清单。
 *
 * 为什么两步：先把「连到哪些输出」选完，再逐条给增益，避免为每一条单独开一次面板；
 * 增益范围固定 −60…0 dB（与桌面格子 / daemon 的 gain_db 范围一致），滑杆与数字框同时存在，
 * 两者都是原生控件（键盘可用）。
 *
 * 本组件只收集选择，写不写、进不进变更清单由父组件决定（草稿/提交语义不在这里）。
 */
import { computed, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import Sheet from '@/components/Sheet.vue'
import { formatNumericText } from '@/lib/numericDraft'
import { readGainDraft } from '@/lib/controlDrafts'
import type { PeerPick } from './connectionRows.ts'

const props = defineProps<{
  title: string
  candidates: PeerPick[]
  /** 新连接的初始增益（dB），与桌面点格子一致：0 dB。 */
  initialGainDb: number
}>()

const emit = defineEmits<{
  (event: 'close'): void
  (event: 'confirm', links: Array<{ id: string; gainDb: number }>): void
}>()

const { t } = useI18n({ useScope: 'global' })

const stage = ref<'select' | 'gain'>('select')
const selected = ref<string[]>([])
/** 数值模型（滑杆 / 确认时用；永远是有限数）。 */
const gains = ref<Record<string, number>>({})
/**
 * 数字框里用户键入的原文（2026-12-13 输入缺陷清扫）。
 * 旧实现 `:value="gainOf(id)"` + `@input` 回写数值：键入 `-`（负增益第一步）时
 * Number('-') 不是有限数 → 回退到初始 0 dB → 渲染把 DOM 值改回 0，
 * 于是「添加连接」里**设不了负增益**。现在原文留在框里，只有能解析才写模型。
 */
const gainTexts = ref<Record<string, string>>({})

const gainLabel = computed(() => t('routingV2.mobileGain'))

function labelOf(id: string): string {
  const found = props.candidates.find((item) => item.id === id)
  return found === undefined ? id : found.label
}

function clampGain(value: number): number {
  if (!Number.isFinite(value)) return props.initialGainDb
  return Math.min(0, Math.max(-60, Math.round(value * 10) / 10))
}

function gainOf(id: string): number {
  const stored = gains.value[id]
  return typeof stored === 'number' && Number.isFinite(stored) ? stored : clampGain(props.initialGainDb)
}

/** 数字框显示值：有原文用原文（中间态留在框里），否则用数值模型。 */
function gainTextOf(id: string): string {
  const text = gainTexts.value[id]
  if (text !== undefined) return text
  return formatNumericText(gainOf(id), 1)
}

function gainNoticeOf(id: string): string | null {
  const text = gainTexts.value[id]
  if (text === undefined) return null
  const draft = readGainDraft(text)
  if (draft.notice === 'invalid') return t('routingV2.draftGainInvalid')
  if (draft.notice === 'out_of_range') {
    return t('routingV2.draftGainClamped', {
      raw: formatNumericText(draft.raw, 1),
      clamped: formatNumericText(draft.clamped, 1)
    })
  }
  return null
}

/** 该行数字框是不是「不是数字」的非法文本（越界不算非法：越界会被夹取并提示）。 */
function gainInvalidOf(id: string): boolean {
  const text = gainTexts.value[id]
  return text !== undefined && readGainDraft(text).status === 'invalid'
}

/** 任一行的数字框处于非法文本状态 → 拦住确认，避免静默按别的值写入。 */
const hasInvalidGain = computed<boolean>(() => selected.value.some((id) => gainInvalidOf(id)))

function setGain(id: string, event: Event): void {
  const target = event.target
  if (!(target instanceof HTMLInputElement)) return
  gains.value = { ...gains.value, [id]: clampGain(Number(target.value)) }
  gainTexts.value = { ...gainTexts.value, [id]: formatNumericText(gains.value[id] ?? 0, 1) }
}

/** 数字框键入：原文写进字面草稿；能解析才更新数值模型（越界夹取，提示由 gainNoticeOf 给）。 */
function onGainText(id: string, event: Event): void {
  const target = event.target
  if (!(target instanceof HTMLInputElement)) return
  const text = target.value
  gainTexts.value = { ...gainTexts.value, [id]: text }
  const draft = readGainDraft(text)
  if (draft.commit !== undefined) gains.value = { ...gains.value, [id]: clampGain(draft.commit) }
}

function toGainStage(): void {
  const next: Record<string, number> = {}
  const texts: Record<string, string> = {}
  for (const id of selected.value) {
    next[id] = gainOf(id)
    texts[id] = formatNumericText(next[id] ?? 0, 1)
  }
  gains.value = next
  gainTexts.value = texts
  stage.value = 'gain'
}

function confirm(): void {
  if (hasInvalidGain.value) return
  emit(
    'confirm',
    selected.value.map((id) => ({ id, gainDb: clampGain(gainOf(id)) }))
  )
}
</script>

<template>
  <Sheet :title="title" :close-label="t('routingV2.mobilePickerClose')" @close="emit('close')">
    <template v-if="stage === 'select'">
      <p v-if="candidates.length === 0" class="pick-empty">{{ t('routingV2.mobilePickerEmpty') }}</p>
      <ul v-else class="pick-list" data-testid="picker-list">
        <li v-for="item in candidates" :key="item.id">
          <label class="pick-item">
            <input v-model="selected" type="checkbox" :value="item.id" :data-peer="item.id" />
            <span class="pick-label">{{ item.label }}</span>
            <span class="pick-sub" :title="item.sub">{{ item.sub }}</span>
          </label>
        </li>
      </ul>
    </template>

    <template v-else>
      <div class="gain-list" data-testid="picker-gains">
        <div v-for="id in selected" :key="id" class="gain-row">
          <div class="gain-head">
            <span class="gain-name">{{ labelOf(id) }}</span>
            <b class="k-mono">{{ gainOf(id).toFixed(1) }} dB</b>
          </div>
          <input
            class="gain-range"
            type="range"
            min="-60"
            max="0"
            step="0.5"
            :value="gainOf(id)"
            :aria-label="gainLabel"
            :data-peer="id"
            @input="setGain(id, $event)"
          />
          <input
            class="gain-number"
            :class="{ 'gain-number--bad': gainInvalidOf(id) }"
            type="text"
            inputmode="decimal"
            autocomplete="off"
            :value="gainTextOf(id)"
            :aria-label="gainLabel"
            :aria-invalid="gainNoticeOf(id) !== null ? 'true' : undefined"
            :data-peer="id"
            @input="onGainText(id, $event)"
          />
          <p v-if="gainNoticeOf(id) !== null" class="gain-notice" role="status" :data-peer="id">
            {{ gainNoticeOf(id) }}
          </p>
        </div>
      </div>
    </template>

    <template #actions>
      <span class="pick-count k-small k-dim">{{ t('routingV2.mobilePickerSelected', { count: selected.length }) }}</span>
      <button
        v-if="stage === 'gain'"
        class="k-btn ghost"
        type="button"
        data-testid="picker-back"
        @click="stage = 'select'"
      >
        {{ t('routingV2.mobilePickerBack') }}
      </button>
      <button
        v-if="stage === 'select'"
        class="k-btn primary"
        type="button"
        data-testid="picker-next"
        :disabled="selected.length === 0"
        @click="toGainStage"
      >
        {{ t('routingV2.mobilePickerNext') }}
      </button>
      <button
        v-else
        class="k-btn primary"
        type="button"
        data-testid="picker-confirm"
        :disabled="hasInvalidGain"
        @click="confirm"
      >
        {{ t('routingV2.mobilePickerConfirm') }}
      </button>
    </template>
  </Sheet>
</template>

<style scoped>
.pick-empty {
  margin: 0;
  font-size: 13px;
  color: var(--khaen-text-secondary);
}

.pick-list {
  margin: 0;
  padding: 0;
  list-style: none;
  display: flex;
  flex-direction: column;
  gap: 4px;
  max-height: 46vh;
  overflow-y: auto;
  min-width: 0;
}

.pick-item {
  display: flex;
  align-items: center;
  gap: 8px;
  min-height: 44px;
  padding: 4px 8px;
  border-radius: 10px;
  background: var(--khaen-tile);
  cursor: pointer;
  min-width: 0;
}

.pick-item input {
  flex: none;
  width: 20px;
  height: 20px;
  min-width: 20px;
}

.pick-label {
  flex: none;
  font-family: var(--khaen-font-mono);
  font-size: 13px;
  color: var(--khaen-text);
}

.pick-sub {
  flex: 1 1 auto;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-size: 11px;
  color: var(--khaen-text-muted);
}

.gain-list {
  display: flex;
  flex-direction: column;
  gap: 10px;
  max-height: 52vh;
  overflow-y: auto;
  min-width: 0;
}

.gain-row {
  display: grid;
  grid-template-columns: minmax(0, 1fr) 96px;
  grid-template-areas: 'head head' 'range number';
  gap: 6px 8px;
  align-items: center;
  padding: 8px;
  border: 1px solid var(--khaen-border);
  border-radius: 10px;
  background: var(--khaen-tile);
  min-width: 0;
}

.gain-head {
  grid-area: head;
  display: flex;
  align-items: baseline;
  justify-content: space-between;
  gap: 8px;
  min-width: 0;
}

.gain-name {
  font-family: var(--khaen-font-mono);
  font-size: 13px;
  color: var(--khaen-text);
}

.gain-range {
  grid-area: range;
  width: 100%;
  min-width: 0;
  height: 44px;
  accent-color: var(--khaen-accent);
}

.gain-number--bad {
  border-color: var(--khaen-danger);
  color: var(--khaen-danger);
}

.gain-notice {
  grid-column: 1 / -1;
  margin: 0;
  font-size: var(--khaen-font-micro);
  color: var(--khaen-warning);
  overflow-wrap: anywhere;
}

.gain-number {
  grid-area: number;
  width: 96px;
  height: 44px;
  padding: 0 8px;
  border-radius: 10px;
  border: 1px solid var(--khaen-border-strong);
  background: var(--khaen-bg);
  color: var(--khaen-text);
  font-family: var(--khaen-font-mono);
  text-align: right;
}

.pick-count {
  margin-right: auto;
}
</style>
