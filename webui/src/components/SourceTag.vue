<script setup lang="ts">
/** 值来源标签：校准 / 手动 / 默认（FRONTEND-SPEC §0 来源标记）。 */
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'

const props = defineProps<{ source: 'default' | 'calibration' | 'manual' }>()
const { t } = useI18n({ useScope: 'global' })

const labelKey = computed(() => `valueSource.${props.source}`)
</script>

<template>
  <span class="source-tag" :class="`source-tag--${props.source}`">{{ t(labelKey) }}</span>
</template>

<style scoped>
.source-tag {
  display: inline-flex;
  align-items: center;
  padding: 1px 8px;
  border-radius: 8px;
  font-size: 11px;
  line-height: 18px;
  border: 1px solid transparent;
}
.source-tag--calibration { color: var(--khaen-ok-text); background: var(--khaen-ok-bg); border-color: var(--khaen-ok-line); }
.source-tag--manual { color: var(--khaen-warn-text); background: var(--khaen-warn-bg); border-color: var(--khaen-warn-line); }
.source-tag--default { color: var(--khaen-text-secondary); background: var(--khaen-tile); border-color: var(--khaen-border); }
</style>
