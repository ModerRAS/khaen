<script setup lang="ts">
/**
 * 数据真实性标签（PLAN §11.5）：实测 / 示意 / 未接入 / 未上报。非实测数据必须带；null 字段用 reason 说明原因。
 *
 * 「未接入」= daemon 明确声明能力未接（wired=false / 503 not_wired）；
 * 「未上报」= 后端没有给该字段（例如 job 未到成功终态时 engine=null）。两者不得混用。
 */
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import type { TruthKind } from '@/types/ui'

const props = defineProps<{
  /** 真实性种类。 */
  kind: TruthKind
  /** 缺失原因（displayed as tooltip；来自 /api/status 的 reasons 映射）。 */
  reason?: string | null
}>()

const { t } = useI18n({ useScope: 'global' })

const LABEL_KEYS: Record<TruthKind, string> = {
  actual: 'truth.actual',
  demo: 'truth.demo',
  notWired: 'truth.notWired',
  unreported: 'truth.unreported'
}

/**
 * 终版纪律：**能力没有就静默禁用 + tooltip，不在界面上写「未接入 / 未上报」这类标签**。
 * 只有「示意数据」必须保留可见（防止把 mock 当成实测），所以 demo 仍然渲染。
 */
const hidden = computed(() => props.kind === 'notWired' || props.kind === 'unreported')

const label = computed(() => t(LABEL_KEYS[props.kind]))
const tooltip = computed(() => {
  if (typeof props.reason === 'string' && props.reason.length > 0) {
    return label.value + ': ' + props.reason
  }
  return label.value
})
</script>

<template>
  <span v-if="hidden" class="truth-hidden" :title="tooltip" aria-hidden="true" />
  <span v-else class="truth-tag" :class="'truth-tag--' + props.kind" :title="tooltip">{{ label }}</span>
</template>

<style scoped>
.truth-hidden {
  display: inline-block;
  width: 0;
  height: 20px;
}

.truth-tag {
  display: inline-flex;
  align-items: center;
  height: 20px;
  padding: 0 6px;
  border-radius: var(--khaen-radius-tag);
  border: 1px solid var(--khaen-border);
  font-size: 11px;
  font-weight: 500;
  white-space: nowrap;
  flex: none;
}

.truth-tag--actual {
  border-color: color-mix(in srgb, var(--khaen-success) 45%, transparent);
  background: var(--khaen-success-soft);
  color: var(--khaen-success);
}

.truth-tag--demo {
  border-color: color-mix(in srgb, var(--khaen-warning) 45%, transparent);
  background: var(--khaen-warning-soft);
  color: var(--khaen-warning);
}

.truth-tag--notWired {
  border-color: var(--khaen-border);
  background: var(--khaen-muted-soft);
  color: var(--khaen-muted);
}

/* 未上报：虚线边框 + 次文本色，与「未接入」的实线灰底区分（不是同一件事）。 */
.truth-tag--unreported {
  border-style: dashed;
  border-color: var(--khaen-border-strong);
  background: transparent;
  color: var(--khaen-text-secondary);
}
</style>
