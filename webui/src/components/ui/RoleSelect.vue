<script lang="ts">
/**
 * 角色下拉：modelValue / options / disabled，空值显示「未分配」（FRONTEND-PLAN §3）。
 *
 * 选项契约：
 * - labelKey 优先（由调用方给 i18n 键，常见是 speakerRole.*），否则用 label 原文，最后退到 value；
 * - disabled：调用方把已被占用的角色标灰（同角色不得重复分配，FRONTEND-SPEC L2）；
 * - 空值归一为 null：选中「未分配」= 清空，不会写入空字符串。
 */
export interface RoleOption {
  /** 角色 canonical 值（如 L / LFE / Tfl）。 */
  value: string
  /** 显示名 i18n 键（优先）。 */
  labelKey?: string
  /** 显示名原文（labelKey 缺省时使用，例如 "L"）。 */
  label?: string
  /** 不可选原因（例如该角色已被其它通道占用）。 */
  disabled?: boolean
}
</script>

<script setup lang="ts">
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'

const props = withDefaults(
  defineProps<{
    modelValue: string | null
    options: readonly RoleOption[]
    disabled?: boolean
  }>(),
  { disabled: false }
)

const emit = defineEmits<{ 'update:modelValue': [value: string | null] }>()

const { t } = useI18n({ useScope: 'global' })

/** 空值用空字符串占位：el-select 需要有对应 option 才能显示「未分配」，而不是占位符。 */
const current = computed(() => props.modelValue ?? '')

function labelOf(option: RoleOption): string {
  if (option.labelKey !== undefined) {
    return t(option.labelKey)
  }
  return option.label ?? option.value
}

function onChange(next: unknown): void {
  const text = typeof next === 'string' ? next : ''
  emit('update:modelValue', text === '' ? null : text)
}
</script>

<template>
  <el-select
    class="role-select"
    data-testid="role-select"
    size="small"
    :model-value="current"
    :disabled="props.disabled"
    :placeholder="t('ui.role.unassigned')"
    @update:model-value="onChange"
  >
    <el-option :value="''" :label="t('ui.role.unassigned')" />
    <el-option
      v-for="option in props.options"
      :key="option.value"
      :value="option.value"
      :label="labelOf(option)"
      :disabled="option.disabled === true"
    />
  </el-select>
</template>

<style scoped>
.role-select {
  width: 100%;
  min-width: 132px;
}
</style>
