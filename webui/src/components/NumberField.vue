<script setup lang="ts">
/** 数字输入（带单位与范围钳制）——替换固定频率下拉，任意 Hz 可填。 */
import { computed } from 'vue'

const props = defineProps<{
  modelValue: number
  unit?: string
  min?: number
  max?: number
  step?: number
  disabled?: boolean
}>()
const emit = defineEmits<{ 'update:modelValue': [value: number] }>()

const value = computed({
  get: () => props.modelValue,
  set: (raw: number) => {
    const n = Number.isFinite(raw) ? raw : 0
    const lo = props.min ?? 0
    const hi = props.max ?? 100000
    emit('update:modelValue', Math.min(hi, Math.max(lo, n)))
  }
})
</script>

<template>
  <span class="number-field">
    <el-input-number
      v-model="value"
      :min="props.min ?? 0"
      :max="props.max ?? 100000"
      :step="props.step ?? 1"
      :disabled="props.disabled"
      size="small"
      controls-position="right"
      style="width: 104px"
    />
    <span v-if="props.unit" class="number-field__unit">{{ props.unit }}</span>
  </span>
</template>

<style scoped>
.number-field { display: inline-flex; align-items: center; gap: 6px; }
.number-field__unit { color: var(--khaen-text-muted); font-size: var(--khaen-font-micro); }
</style>
