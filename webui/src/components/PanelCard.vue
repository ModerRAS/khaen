<script setup lang="ts">
/**
 * 面板卡片（终版设计 prototype-v2 的 .card）。
 *
 * 纪律：终版界面**不在卡片上挂「实测/未接入」徽标**——能力没有就静默禁用 + tooltip，
 * 不把内部状态写成一排标签给用户看。truth 参数保留只为兼容旧调用点，不参与渲染。
 */
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import type { TruthKind } from '@/types/ui'

const props = defineProps<{
  /** 标题 i18n 键。 */
  titleKey: string
  /** 说明 i18n 键（可选，显示在标题下）。 */
  descKey?: string
  /** 旧参数：保留兼容，不再渲染徽标。 */
  truth?: TruthKind
  /** 右侧「详情」链接文案键（可选）。 */
  detailKey?: string
}>()

const { t } = useI18n({ useScope: 'global' })

const title = computed(() => t(props.titleKey))
/** 说明键缺失时 t() 会回显键名：这种情况按「没有说明」处理，不把键名印到界面上。 */
const desc = computed(() => {
  if (!props.descKey) return ''
  const text = t(props.descKey)
  return text === props.descKey ? '' : text
})
</script>

<template>
  <section class="k-card">
    <div class="k-between">
      <h3>{{ title }}</h3>
      <slot name="actions" />
    </div>
    <p v-if="desc" class="hint">{{ desc }}</p>
    <div class="k-card__body">
      <slot />
    </div>
  </section>
</template>

<style scoped>
.k-card__body {
  display: flex;
  flex-direction: column;
  gap: 8px;
  margin-top: 12px;
}
</style>
