<script setup lang="ts">
/**
 * 校准四步页的错误行：中文主句 + 后端原文（code · detail）。
 * 原文只用 mono 小字放在第二行，不再当唯一解释。
 */
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import type { CalibrationErrorInfo } from '@/api/calibration'
import { calibrationErrorText } from './calibV3ErrorText'

const props = defineProps<{ error: CalibrationErrorInfo | null; testid?: string }>()
const { t } = useI18n({ useScope: 'global' })
const text = computed(() => calibrationErrorText(props.error, (key: string) => t(key)))
</script>

<template>
  <span class="c3-errtext" :data-testid="testid">
    <span class="c3-errtext__main">{{ text.main }}</span>
    <span v-if="text.original !== null" class="c3-errtext__orig k-mono">{{ text.original }}</span>
  </span>
</template>

<style scoped>
.c3-errtext {
  display: flex;
  flex-direction: column;
  gap: 2px;
  min-width: 0;
}

.c3-errtext__main {
  font-size: 12px;
  line-height: 1.45;
  overflow-wrap: anywhere;
}

.c3-errtext__orig {
  font-size: 11px;
  opacity: 0.85;
  overflow-wrap: anywhere;
}
</style>
