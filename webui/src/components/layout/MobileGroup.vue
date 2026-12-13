<script setup lang="ts">
/**
 * 手机端可折叠分组（task-30）：<768px 时把一屏放不下的长内容收成「标题 + 摘要 + 展开」。
 *
 * 三条硬约束（改动前先读）：
 * 1. **桌面（≥768px）一处不改**：本组件在桌面只渲染 head/默认两个 slot，不额外套任何容器，
 *    所以桌面 DOM 与改造前完全一致（还是完整表格）。
 * 2. 折叠正文用 v-show（display:none）而不是 v-if：DOM 保留，页面里已有的
 *    「表格行/预设 chip」证据用例（e2e known-bugs、写路径用例按 DOM 取数）不会因为默认收起而失明。
 * 3. 折叠头是 <button>，宽度撑满、min-height 44（触控 ≥44），点整行都能展开/收起。
 */
import { useI18n } from 'vue-i18n'
import { useViewport } from '@/composables/useViewport'

const props = withDefaults(
  defineProps<{
    /** 折叠头标题（手机端显示；桌面端由 head slot 里的原页头显示）。 */
    title: string
    /** 折叠头摘要：手机端一眼能看完的关键数字（例如「12 个通道 · 8 个已映射」）。 */
    summary: string
    /** 当前是否展开（状态由页面的 useCollapsedGroups 持有，本组件不自己存）。 */
    open: boolean
    /** false = 不启用折叠（同一个组件在别的页面按原样渲染，例如方案页的通道属性 tab）。 */
    enabled?: boolean
    /** 手机端折叠头前缀的步骤序号（①②③，纯视觉；桌面页头里有自己的序号）。 */
    step?: string
    /** 手机端是否自带卡片外框（页面里原本没有卡片包裹的内容用它；已包在 .k-card 里时用 false）。 */
    panel?: boolean
  }>(),
  { enabled: true, step: '', panel: false }
)

const emit = defineEmits<{ (event: 'toggle'): void }>()

const { t } = useI18n({ useScope: 'global' })
const { isMobile } = useViewport()

function headAria(): string {
  return t('uiLayout.group.toggleAria', { title: props.title })
}
</script>

<template>
  <!-- 桌面（≥768px）或未启用折叠：head 与正文原样渲染，不套任何容器（桌面 DOM 不变）。 -->
  <template v-if="!enabled || !isMobile">
    <slot name="head" />
    <slot />
  </template>
  <div v-else class="m-group" :class="{ 'm-group--panel': panel, 'm-group--closed': !open }">
    <button
      type="button"
      class="m-group__head"
      data-testid="mobile-group-head"
      :aria-expanded="open ? 'true' : 'false'"
      :aria-label="headAria()"
      @click="emit('toggle')"
    >
      <span v-if="step.length > 0" class="m-group__step" aria-hidden="true">{{ step }}</span>
      <span class="m-group__title">{{ title }}</span>
      <span class="m-group__summary">{{ summary }}</span>
      <span class="m-group__chev" :class="{ 'm-group__chev--open': open }" aria-hidden="true">▾</span>
    </button>
    <div v-show="open" class="m-group__body" data-testid="mobile-group-body">
      <slot />
    </div>
  </div>
</template>
