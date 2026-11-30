<script setup lang="ts">
/**
 * 结构化安全故障面板（/api/status 顶层 fault / job 详情顶层 fault 的如实投影；契约 docs/CONTRACTS.md B.1.1）。
 *
 * 纪律：
 * - 四种状态分开渲染：有锁存故障（逐字段）/ 明确无故障（fault=null）/ 未上报（字段缺失 + 原因）/ 畸形；
 * - 「可恢复」只表示 recoverability 的类别，绝不写成「已恢复」；
 * - 未知枚举值原样显示并标注「后端未定义取值」，不猜含义；缺失字段显示「—」；
 * - calibration_bypassable 原样展示（true 只代表「进入校准并暂停输入」能把该类输入故障绕过）。
 */
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import PanelCard from '@/components/PanelCard.vue'
import {
  FAULT_RECOVERABILITY_HINT_KEYS,
  faultActionKey,
  faultBypassKey,
  faultRecoverableKey,
  faultRecoverabilityKey,
  faultScopeKey,
  faultTruthKind,
  type FaultRecord,
  type FaultView
} from '@/api/fault'

const props = defineProps<{
  /** 故障视图（parseFaultView 的结果）。 */
  view: FaultView
  /** 卡片标题 i18n 键。 */
  titleKey: string
  /** 卡片说明 i18n 键（可选）。 */
  descKey?: string
}>()

const { t } = useI18n({ useScope: 'global' })

const truth = computed(() => faultTruthKind(props.view))
const record = computed<FaultRecord | null>(() =>
  props.view.status === 'reported' ? props.view.record : null
)
const unreportedReason = computed<string | null>(() =>
  props.view.status === 'unreported' ? props.view.reason : null
)
const malformedDetail = computed<string>(() =>
  props.view.status === 'malformed' ? props.view.detail : ''
)

interface FaultRow {
  label: string
  value: string
  hint: string | null
}

function enumText(value: string | null, key: string | null, unknownHint: string): string {
  if (value === null) {
    return t('common.dash')
  }
  return key === null ? value + unknownHint : t(key)
}

function boolText(value: boolean | null, key: string | null): string {
  if (value === null || key === null) {
    return t('common.dash')
  }
  return t(key)
}

const rows = computed<FaultRow[]>(() => {
  const current = record.value
  if (current === null) {
    return []
  }
  const unknownHint = t('fault.unknownValueHint')
  const recoverabilityKey = faultRecoverabilityKey(current.recoverability)
  const recoverabilityHintKey =
    current.recoverability === null
      ? null
      : (FAULT_RECOVERABILITY_HINT_KEYS[current.recoverability] ?? null)
  return [
    {
      label: t('fault.field.scope'),
      value: enumText(current.scope, faultScopeKey(current.scope), unknownHint),
      hint: null
    },
    {
      label: t('fault.field.recoverability'),
      value: enumText(current.recoverability, recoverabilityKey, unknownHint),
      hint: recoverabilityHintKey === null ? null : t(recoverabilityHintKey)
    },
    {
      label: t('fault.field.recoverable'),
      value: boolText(current.recoverable, faultRecoverableKey(current.recoverable)),
      hint: null
    },
    {
      label: t('fault.field.action'),
      value: enumText(current.action, faultActionKey(current.action), unknownHint),
      hint: null
    },
    {
      label: t('fault.field.bypass'),
      value: boolText(current.calibration_bypassable, faultBypassKey(current.calibration_bypassable)),
      hint: null
    },
    {
      label: t('fault.field.block'),
      value: current.block === null ? t('common.dash') : String(current.block),
      hint: null
    },
    { label: t('fault.field.reason'), value: current.reason ?? t('common.dash'), hint: null },
    { label: t('fault.field.message'), value: current.message ?? t('common.dash'), hint: null }
  ]
})
</script>

<template>
  <PanelCard :title-key="props.titleKey" :desc-key="props.descKey" :truth="truth">
    <dl v-if="record !== null" class="fault-panel">
      <div v-for="row in rows" :key="row.label" class="fault-panel__row">
        <dt class="fault-panel__label">{{ row.label }}</dt>
        <dd class="fault-panel__value-wrap">
          <span class="fault-panel__value">{{ row.value }}</span>
          <span v-if="row.hint" class="fault-panel__hint">{{ row.hint }}</span>
        </dd>
      </div>
    </dl>
    <p v-else-if="props.view.status === 'none'" class="fault-panel__state">{{ t('fault.none') }}</p>
    <p v-else-if="props.view.status === 'unreported'" class="fault-panel__state">
      {{
        unreportedReason === null
          ? t('fault.unreportedNoReason')
          : t('fault.unreportedReason', { reason: unreportedReason })
      }}
    </p>
    <p v-else class="fault-panel__state fault-panel__state--bad">
      {{ t('fault.malformed', { detail: malformedDetail }) }}
    </p>
    <p class="fault-panel__note">{{ t('fault.recoverableNote') }}</p>
  </PanelCard>
</template>

<style scoped>
.fault-panel {
  display: flex;
  flex-direction: column;
  gap: var(--khaen-space-1);
  margin: 0;
}

.fault-panel__row {
  display: flex;
  gap: var(--khaen-space-3);
  align-items: baseline;
  min-width: 0;
}

.fault-panel__label {
  flex: 0 0 30%;
  max-width: 160px;
  color: var(--khaen-text-muted);
  font-size: var(--khaen-font-aux);
}

.fault-panel__value-wrap {
  display: flex;
  flex-direction: column;
  gap: 2px;
  min-width: 0;
  margin: 0;
}

.fault-panel__value {
  color: var(--khaen-text);
  font-size: var(--khaen-font-body);
  overflow-wrap: anywhere;
}

.fault-panel__hint {
  color: var(--khaen-text-secondary);
  font-size: var(--khaen-font-aux);
  overflow-wrap: anywhere;
}

.fault-panel__state {
  margin: 0;
  color: var(--khaen-text-secondary);
  font-size: var(--khaen-font-body);
  overflow-wrap: anywhere;
}

.fault-panel__state--bad {
  color: var(--khaen-danger);
}

.fault-panel__note {
  margin: 0;
  color: var(--khaen-text-muted);
  font-size: 11px;
}
</style>
