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
.source-tag--calibration { color: #4ade80; background: #132a1d; border-color: #2f7d4f; }
.source-tag--manual { color: #fbbf24; background: #2a2310; border-color: #7a5c14; }
.source-tag--default { color: #8a96a3; background: #121820; border-color: #232c36; }
</style>
