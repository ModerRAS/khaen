<script setup lang="ts">
/**
 * 页头刷新圆钮 —— 12 页唯一外观（中性描边、仅图标）。
 *
 * 规则来自 daemon 2026-12-10 的裁定：工具类操作（刷新/展开/下载）用中性描边，
 * 只有主操作（准备/应用/保存）才用实心强调色。页面不得再自己拼刷新按钮。
 */
import { Refresh } from '@element-plus/icons-vue'
import { useI18n } from 'vue-i18n'

const props = defineProps<{
  /** 正在刷新：按钮禁用并转圈。 */
  busy?: boolean
  /** 额外禁用（例如页面还没拿到数据）。 */
  disabled?: boolean
  /** 无障碍/悬停文案，缺省用 common.refresh。 */
  label?: string
}>()

const emit = defineEmits<{
  (event: 'click'): void
}>()

const { t } = useI18n({ useScope: 'global' })

function text(): string {
  return props.label !== undefined && props.label.length > 0 ? props.label : t('common.refresh')
}
</script>

<template>
  <button
    class="k-iconbtn"
    type="button"
    :disabled="props.busy === true || props.disabled === true"
    :aria-label="text()"
    :title="text()"
    @click="emit('click')"
  >
    <el-icon :class="{ 'k-spin': props.busy === true }"><Refresh /></el-icon>
  </button>
</template>
