<script setup lang="ts">
/**
 * 页面头部（终版设计 prototype-v2 的 .pagehead）。
 * 标题 28px + 说明 13px + 右侧操作区；窄屏自动换行。
 */
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'

const props = defineProps<{
  /** 标题 i18n 键。 */
  titleKey: string
  /** 说明 i18n 键（可选）：**一句话**，不要在页头写长解释。 */
  subtitleKey?: string
  /** 详细说明 i18n 键（可选）：作为标题 tooltip，长句放这里而不是副标题。 */
  hintKey?: string
}>()

const { t } = useI18n({ useScope: 'global' })

const title = computed(() => t(props.titleKey))
const subtitle = computed(() => (props.subtitleKey ? t(props.subtitleKey) : ''))
const hint = computed(() => (props.hintKey ? t(props.hintKey) : ''))
</script>

<template>
  <header class="k-pagehead">
    <h1 :title="hint">{{ title }}</h1>
    <div v-if="subtitle" class="sub">{{ subtitle }}</div>
    <span class="k-spacer" />
    <div class="k-pagehead__actions">
      <slot name="actions" />
    </div>
  </header>
</template>

<style scoped>
.k-pagehead__actions {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
}
</style>
