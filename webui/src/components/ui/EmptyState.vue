<script setup lang="ts">
/**
 * 空状态：标题 + 说明 + 默认插槽（放操作按钮）。
 *
 * 文案键由调用方给（titleKey 必填、descKey 可选），组件自己不持有文案键——
 * 空状态说的永远是「这里为什么没有数据 + 去哪补」（FRONTEND-PLAN §3 原则、§7 约束）。
 */
import { computed, useSlots } from 'vue'
import { useI18n } from 'vue-i18n'

const props = defineProps<{
  /** 标题 i18n 键。 */
  titleKey: string
  /** 说明 i18n 键（可选：说清缺什么、去哪补）。 */
  descKey?: string
}>()

const { t } = useI18n({ useScope: 'global' })
const slots = useSlots()

const title = computed(() => t(props.titleKey))
const desc = computed(() =>
  props.descKey !== undefined && props.descKey.length > 0 ? t(props.descKey) : ''
)
</script>

<template>
  <div class="empty-state" role="status" data-testid="empty-state">
    <p class="empty-state__title">{{ title }}</p>
    <p v-if="desc" class="empty-state__desc">{{ desc }}</p>
    <div v-if="slots.default" class="empty-state__actions">
      <slot />
    </div>
  </div>
</template>

<style scoped>
.empty-state {
  display: flex;
  flex-direction: column;
  align-items: flex-start;
  gap: var(--khaen-space-1);
  width: 100%;
  padding: var(--khaen-space-4);
  border: 1px dashed var(--khaen-border);
  border-radius: var(--khaen-radius-panel);
  background: transparent;
}

.empty-state__title {
  color: var(--khaen-text-secondary);
  font-size: var(--khaen-font-body);
  font-weight: 500;
}

.empty-state__desc {
  color: var(--khaen-text-muted);
  font-size: var(--khaen-font-aux);
  line-height: 1.7;
}

.empty-state__actions {
  display: flex;
  align-items: center;
  gap: var(--khaen-space-2);
  margin-top: var(--khaen-space-1);
}
</style>
