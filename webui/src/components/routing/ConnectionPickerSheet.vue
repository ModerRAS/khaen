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
const gains = ref<Record<string, number>>({})

const gainLabel = computed(() => t('routingV2.mobileGain'))

function labelOf(id: string): string {
  const found = props.candidates.find((item) => item.id === id)
  return found === undefined ? id : found.label
}

function gainOf(id: string): number {
  const stored = gains.value[id]
  return typeof stored === 'number' && Number.isFinite(stored) ? stored : props.initialGainDb
}

function clampGain(value: number): number {
  if (!Number.isFinite(value)) return props.initialGainDb
  return Math.min(0, Math.max(-60, Math.round(value * 10) / 10))
}

function setGain(id: string, event: Event): void {
  const target = event.target
  if (!(target instanceof HTMLInputElement)) return
  const next = target.value === '' ? props.initialGainDb : Number(target.value)
  gains.value = { ...gains.value, [id]: clampGain(next) }
}

function toGainStage(): void {
  const next: Record<string, number> = {}
  for (const id of selected.value) next[id] = gainOf(id)
  gains.value = next
  stage.value = 'gain'
}

function confirm(): void {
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
            type="number"
            min="-60"
            max="0"
            step="0.5"
            inputmode="decimal"
            :value="gainOf(id)"
            :aria-label="gainLabel"
            :data-peer="id"
            @input="setGain(id, $event)"
          />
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
