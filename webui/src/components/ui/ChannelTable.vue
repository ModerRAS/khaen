<script lang="ts">
/**
 * 通道表：行=通道，列=设备/通道/角色/极性/延迟/电平/HPF/LPF/来源（FRONTEND-PLAN §3 共用组件清单）。
 *
 * 数据契约（不编数值，后端没给就标原因）：
 * - 属性字段全部是 `number | null`：null 时单元格显示「—」，并在「来源」列带 TruthTag
 *   （缺省 unreported；后端明确声明能力未接时调用方传 attrState: 'notWired'），原因走 attrReason（tooltip）；
 * - 延迟以 ms 传入：后端回读字段是 delay_samples，换算需要已知采样率，由调用方换算（组件不假设 48 kHz）；
 * - 极性按后端回读数值解释：1 = 正相、-1 = 反相，其它取值原样显示（不猜语义）；
 * - 通道序号是 0 基（与后端一致），表格显示 +1（与 speakerLayout 的 1 基显示一致）。
 *
 * 单写入口（FRONTEND-SPEC §0「一条数据只有一个写入口」）：
 * - readonly 缺省 true：纯展示，不产生任何写入；
 * - readonly=false 只开放「角色」一列（RoleSelect），经 update:role 交回调用方写入；
 *   组件从不修改 rows（rows 是只读快照）。
 */
import type { TruthKind } from '@/types/ui'

/** 值来源（FRONTEND-SPEC §0 来源标记：default / calibration / manual）。 */
export type ValueSource = 'default' | 'calibration' | 'manual'

/** 属性缺失的真实性种类：未上报 / 未接入（两者不得混用，见 src/types/ui.ts）。 */
export type AttrTruth = Extract<TruthKind, 'unreported' | 'notWired'>

/** 通道表的一行（只读快照；组件不修改它）。 */
export interface ChannelRow {
  /** 稳定 id（v-for key；通常是 dac 号或通道序号）。 */
  id: string
  /** 设备名（输出设备 / AES67 流）；null = 后端未上报。 */
  device: string | null
  /** 通道序号，0 基（与后端一致；表格显示 +1）。 */
  channel: number | null
  /** 角色 canonical 值（如 L / LFE / Tfl）；null = 未分配。 */
  role: string | null
  /** 极性（后端回读数值：1 正相 / -1 反相）；null = 未上报。 */
  polarity: number | null
  /** 延迟（ms）。 */
  delayMs: number | null
  /** 电平（dB）。 */
  levelDb: number | null
  /** 低切（Hz）。 */
  hpfHz: number | null
  /** 低通（Hz）。 */
  lpfHz: number | null
  /** 属性值来源；null = 后端没有上报来源。 */
  source: ValueSource | null
  /** 属性字段缺失的真实性；缺省按 unreported 处理。 */
  attrState?: AttrTruth
  /** 缺失原因（后端 reasons 原样，作 tooltip；不翻译、不改写）。 */
  attrReason?: string | null
}

/** 角色更新事件负载。 */
export interface ChannelRolePatch {
  row: ChannelRow
  role: string | null
}
</script>

<script setup lang="ts">
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import SourceTag from '@/components/SourceTag.vue'
import TruthTag from '@/components/TruthTag.vue'
import { formatDecimal } from '@/utils/format'
import EmptyState from './EmptyState.vue'
import RoleSelect, { type RoleOption } from './RoleSelect.vue'

const props = withDefaults(
  defineProps<{
    rows: readonly ChannelRow[]
    /** 只读（缺省 true）：纯展示，不产生任何写入。 */
    'readonly'?: boolean
    /** 是否显示属性列（极性/延迟/电平/HPF/LPF/来源）。 */
    showAttr?: boolean
    /**
     * 角色下拉选项（readonly=false 时传入；readonly 模式下用于把角色值显示成本地化名称）。
     * 已被其它通道占用的角色由调用方标 disabled（同角色不得重复分配，FRONTEND-SPEC L2）。
     */
    roleOptions?: readonly RoleOption[]
  }>(),
  { 'readonly': true, showAttr: true, roleOptions: () => [] }
)

const emit = defineEmits<{ 'update:role': [patch: ChannelRolePatch] }>()

const { t, te, locale } = useI18n({ useScope: 'global' })
const localeId = computed(() => (locale.value === 'en-US' ? 'en-US' : 'zh-CN'))

/** 属性列（顺序即表头顺序；文案键与单元格一一对应）。 */
const ATTR_COLUMNS: readonly { key: string; labelKey: string }[] = [
  { key: 'polarity', labelKey: 'ui.channelTable.polarityLabel' },
  { key: 'delay', labelKey: 'ui.channelTable.delay' },
  { key: 'level', labelKey: 'ui.channelTable.level' },
  { key: 'hpf', labelKey: 'ui.channelTable.hpf' },
  { key: 'lpf', labelKey: 'ui.channelTable.lpf' }
]

interface AttrCell {
  key: string
  text: string
  numeric: boolean
  /** true = 后端没给该字段（显示「—」而不是 0）。 */
  gap: boolean
}

/** 带单位的数值文本；null（含非有限值）一律给「—」，不给 0 之类的假值。 */
function quantity(value: number | null, digits: number, unitKey: string): string {
  const text = formatDecimal(value, digits, localeId.value)
  if (text === null) {
    return t('common.dash')
  }
  return text + ' ' + t(unitKey)
}

function polarityText(value: number | null): string {
  if (value === null) {
    return t('common.dash')
  }
  if (value === 1) {
    return t('ui.channelTable.polarity.normal')
  }
  if (value === -1) {
    return t('ui.channelTable.polarity.inverted')
  }
  return String(value)
}

function channelText(channel: number | null): string {
  return channel === null ? t('common.dash') : String(channel + 1)
}

/** 角色显示名：选项 labelKey > 选项 label > speakerRole.<role> > 后端原值（不猜显示名）。 */
function roleText(role: string | null): string {
  if (role === null) {
    return t('ui.role.unassigned')
  }
  const option = props.roleOptions.find((item) => item.value === role)
  if (option !== undefined) {
    return option.labelKey !== undefined ? t(option.labelKey) : (option.label ?? role)
  }
  const key = 'speakerRole.' + role
  return te(key) ? t(key) : role
}

function attrCells(row: ChannelRow): AttrCell[] {
  return [
    { key: 'polarity', text: polarityText(row.polarity), numeric: false, gap: row.polarity === null },
    { key: 'delay', text: quantity(row.delayMs, 3, 'unit.ms'), numeric: true, gap: row.delayMs === null },
    { key: 'level', text: quantity(row.levelDb, 1, 'unit.db'), numeric: true, gap: row.levelDb === null },
    { key: 'hpf', text: quantity(row.hpfHz, 1, 'unit.hz'), numeric: true, gap: row.hpfHz === null },
    { key: 'lpf', text: quantity(row.lpfHz, 1, 'unit.hz'), numeric: true, gap: row.lpfHz === null }
  ]
}

/** 该行是否有属性字段缺失（决定「来源」列是否补 TruthTag）。 */
function hasGap(row: ChannelRow): boolean {
  return (
    row.polarity === null ||
    row.delayMs === null ||
    row.levelDb === null ||
    row.hpfHz === null ||
    row.lpfHz === null
  )
}

function onRoleChange(row: ChannelRow, role: string | null): void {
  emit('update:role', { row, role })
}
</script>

<template>
  <EmptyState
    v-if="props.rows.length === 0"
    title-key="ui.channelTable.empty"
    desc-key="ui.channelTable.emptyHint"
  />
  <div v-else class="channel-table__wrap">
    <table class="channel-table" data-testid="channel-table">
      <thead>
        <tr>
          <th class="channel-table__col-device">{{ t('ui.channelTable.device') }}</th>
          <th class="channel-table__col-num">{{ t('ui.channelTable.channel') }}</th>
          <th class="channel-table__col-role">{{ t('ui.channelTable.role') }}</th>
          <template v-if="props.showAttr">
            <th v-for="column in ATTR_COLUMNS" :key="column.key">{{ t(column.labelKey) }}</th>
            <th class="channel-table__col-source">{{ t('ui.channelTable.source') }}</th>
          </template>
        </tr>
      </thead>
      <tbody>
        <tr v-for="row in props.rows" :key="row.id">
          <td class="channel-table__device" :title="row.device ?? undefined">
            {{ row.device ?? t('common.dash') }}
          </td>
          <td class="channel-table__col-num">{{ channelText(row.channel) }}</td>
          <td class="channel-table__col-role">
            <RoleSelect
              v-if="!props.readonly"
              :model-value="row.role"
              :options="props.roleOptions"
              @update:model-value="(role: string | null) => onRoleChange(row, role)"
            />
            <span v-else>{{ roleText(row.role) }}</span>
          </td>
          <template v-if="props.showAttr">
            <td
              v-for="cell in attrCells(row)"
              :key="cell.key"
              :class="{ 'channel-table__col-num': cell.numeric, 'channel-table__gap': cell.gap }"
              :title="cell.gap ? (row.attrReason ?? undefined) : undefined"
            >
              {{ cell.text }}
            </td>
            <td class="channel-table__col-source">
              <SourceTag v-if="row.source !== null" :source="row.source" />
              <TruthTag
                v-if="hasGap(row)"
                :kind="row.attrState ?? 'unreported'"
                :reason="row.attrReason ?? null"
              />
              <span v-if="row.source === null && !hasGap(row)" class="channel-table__gap">
                {{ t('common.dash') }}
              </span>
            </td>
          </template>
        </tr>
      </tbody>
    </table>
  </div>
</template>

<style scoped>
.channel-table__wrap {
  width: 100%;
  overflow-x: auto;
}

.channel-table {
  width: 100%;
  border-collapse: collapse;
  font-size: var(--khaen-font-body);
}

.channel-table th {
  padding: var(--khaen-space-1) var(--khaen-space-2);
  border-bottom: 1px solid var(--khaen-border);
  color: var(--khaen-text-secondary);
  font-size: var(--khaen-font-aux);
  font-weight: 500;
  text-align: left;
  white-space: nowrap;
}

.channel-table td {
  padding: var(--khaen-space-1) var(--khaen-space-2);
  border-bottom: 1px solid var(--khaen-border);
  color: var(--khaen-text);
  white-space: nowrap;
}

.channel-table tbody tr:hover {
  background: var(--khaen-panel-hover);
}

.channel-table__col-num {
  text-align: right;
  font-family: var(--khaen-font-mono);
  font-variant-numeric: tabular-nums;
}

.channel-table th.channel-table__col-num {
  text-align: right;
}

.channel-table__device {
  max-width: 240px;
  overflow: hidden;
  text-overflow: ellipsis;
}

.channel-table__col-role {
  min-width: 132px;
}

.channel-table__col-source {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: var(--khaen-space-1);
}

.channel-table__gap {
  color: var(--khaen-text-muted);
}
</style>
