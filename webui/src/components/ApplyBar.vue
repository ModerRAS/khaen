<script setup lang="ts">
/** 改动条：N 项改动 + 撤销 + 应用（块边界生效，FRONTEND-SPEC §4）。 */
import { useI18n } from 'vue-i18n'

const props = defineProps<{ dirty: number; applying?: boolean; disabled?: boolean; pending?: boolean }>()
const emit = defineEmits<{ apply: []; undo: []; reset: [] }>()
const { t } = useI18n({ useScope: 'global' })
</script>

<template>
  <div class="apply-bar">
    <span class="apply-bar__count">{{ t('applyBar.dirty', { n: props.dirty }) }}</span>
    <span v-if="props.pending" class="apply-bar__pending">{{ t('applyBar.waiting') }}</span>
    <el-button size="small" :disabled="props.disabled || props.dirty === 0" @click="emit('undo')">
      {{ t('applyBar.undo') }}
    </el-button>
    <el-button size="small" :disabled="props.disabled || props.dirty === 0" @click="emit('reset')">
      {{ t('applyBar.reset') }}
    </el-button>
    <el-button
      size="small"
      type="primary"
      :loading="props.applying"
      :disabled="props.disabled || props.dirty === 0 || props.pending === true"
      @click="emit('apply')"
    >
      {{ t('applyBar.apply') }}
    </el-button>
  </div>
</template>

<style scoped>
.apply-bar { display: flex; align-items: center; gap: 8px; }
.apply-bar__count { color: var(--khaen-text-secondary); font-size: var(--khaen-font-small); }
.apply-bar__pending { color: var(--khaen-warning); font-size: var(--khaen-font-small); }
</style>
