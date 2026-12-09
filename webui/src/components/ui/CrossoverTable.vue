<script lang="ts">
/**
 * 分频表：行=通道，列=通道 / 低切 Hz / 斜率 / 低通 Hz / 斜率 / 来源（FRONTEND-PLAN §3、FRONTEND-SPEC L5）。
 *
 * 数据契约（不编数值）：
 * - 频率与斜率都可为 null：null 显示「—」并在「来源」列带 TruthTag（缺省 unreported），
 *   组件不补默认分频点、不假设采样率；
 * - 频率用 NumberField（任意 Hz，不做固定下拉）；斜率固定 LR2/LR4/LR8/BW2/BW4/linear；
 * - readonly 缺省 true 纯展示；readonly=false 时编辑结果经 update:frequency / update:slope 交回调用方，
 *   组件不修改 rows；后端没给值的格子保持不可编辑（先由调用方给出值再开放编辑）；
 * - 本地只做一条校验（FRONTEND-SPEC §5）：低切必须低于低通；不合法时表下给提示，不阻断渲染。
 */
import type { ValueSource } from './ChannelTable.vue'

/** 分频斜率（与方案的 crossover 段一致）。 */
export type CrossoverSlope = 'LR2' | 'LR4' | 'LR8' | 'BW2' | 'BW4' | 'linear'

/** 分频频段。 */
export type CrossoverBand = 'hpf' | 'lpf'

/** 分频表的一行（只读快照；组件不修改它）。 */
export interface CrossoverRow {
  /** 稳定 id（v-for key）。 */
  id: string
  /** 通道显示名（由调用方组装：设备 + 通道号，本组件不改写）。 */
  label: string
  /** 低切（Hz）；null = 后端未上报。 */
  hpfHz: number | null
  /** 低切斜率；null = 后端未上报。 */
  hpfSlope: CrossoverSlope | null
  /** 低通（Hz）；null = 后端未上报。 */
  lpfHz: number | null
  /** 低通斜率；null = 后端未上报。 */
  lpfSlope: CrossoverSlope | null
  /** 分频值来源；null = 后端没有上报来源。 */
  source: ValueSource | null
  /** 缺失字段的真实性；缺省按 unreported 处理。 */
  attrState?: 'unreported' | 'notWired'
  /** 缺失原因（后端 reasons 原样，作 tooltip）。 */
  attrReason?: string | null
}

/** 频率编辑事件负载。 */
export interface CrossoverFrequencyPatch {
  row: CrossoverRow
  band: CrossoverBand
  value: number
}

/** 斜率编辑事件负载。 */
export interface CrossoverSlopePatch {
  row: CrossoverRow
  band: CrossoverBand
  value: CrossoverSlope
}
</script>

<script setup lang="ts">
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import NumberField from '@/components/NumberField.vue'
import SourceTag from '@/components/SourceTag.vue'
import TruthTag from '@/components/TruthTag.vue'
import { formatDecimal } from '@/utils/format'
import EmptyState from './EmptyState.vue'

const props = withDefaults(
  defineProps<{
    rows: readonly CrossoverRow[]
    /** 只读（缺省 true）：纯展示，不产生任何写入。 */
    'readonly'?: boolean
  }>(),
  { 'readonly': true }
)

const emit = defineEmits<{
  'update:frequency': [patch: CrossoverFrequencyPatch]
  'update:slope': [patch: CrossoverSlopePatch]
}>()

const { t, locale } = useI18n({ useScope: 'global' })
const localeId = computed(() => (locale.value === 'en-US' ? 'en-US' : 'zh-CN'))

/** 频段列（顺序即表头顺序：低切频率/斜率、低通频率/斜率）。 */
const BANDS: readonly { band: CrossoverBand; frequencyKey: string; slopeKey: string }[] = [
  { band: 'hpf', frequencyKey: 'ui.crossover.hpf', slopeKey: 'ui.crossover.hpfSlope' },
  { band: 'lpf', frequencyKey: 'ui.crossover.lpf', slopeKey: 'ui.crossover.lpfSlope' }
]

/** 斜率的显示名（canonical 值固定，显示名走 t()）。 */
const SLOPE_OPTIONS: readonly { value: CrossoverSlope; labelKey: string }[] = [
  { value: 'LR2', labelKey: 'ui.crossover.slope.lr2' },
  { value: 'LR4', labelKey: 'ui.crossover.slope.lr4' },
  { value: 'LR8', labelKey: 'ui.crossover.slope.lr8' },
  { value: 'BW2', labelKey: 'ui.crossover.slope.bw2' },
  { value: 'BW4', labelKey: 'ui.crossover.slope.bw4' },
  { value: 'linear', labelKey: 'ui.crossover.slope.linear' }
]

interface BandCell {
  band: CrossoverBand
  frequency: number | null
  slope: CrossoverSlope | null
}

function bandCells(row: CrossoverRow): BandCell[] {
  return BANDS.map((item) => ({
    band: item.band,
    frequency: item.band === 'hpf' ? row.hpfHz : row.lpfHz,
    slope: item.band === 'hpf' ? row.hpfSlope : row.lpfSlope
  }))
}

/** 纯数值文本（不带单位，供提示信息拼接）。 */
function numberText(value: number | null): string {
  const text = formatDecimal(value, 1, localeId.value)
  return text === null ? t('common.dash') : text
}

/** 频率单元格文本（带 Hz 单位）；null 显示「—」。 */
function frequencyText(value: number | null): string {
  const text = formatDecimal(value, 1, localeId.value)
  return text === null ? t('common.dash') : text + ' ' + t('unit.hz')
}

function slopeText(value: CrossoverSlope | null): string {
  if (value === null) {
    return t('common.dash')
  }
  const option = SLOPE_OPTIONS.find((item) => item.value === value)
  return option === undefined ? value : t(option.labelKey)
}

/** 该行是否有分频字段缺失（决定「来源」列是否补 TruthTag）。 */
function hasGap(row: CrossoverRow): boolean {
  return row.hpfHz === null || row.hpfSlope === null || row.lpfHz === null || row.lpfSlope === null
}

function onSlope(row: CrossoverRow, band: CrossoverBand, next: unknown): void {
  const slope = SLOPE_OPTIONS.find((item) => item.value === next)?.value
  if (slope === undefined) {
    return
  }
  emit('update:slope', { row, band, value: slope })
}

/** FRONTEND-SPEC §5：低切必须低于低通（相等也不合法）。 */
const invalidRows = computed(() =>
  props.rows.filter(
    (row) => row.hpfHz !== null && row.lpfHz !== null && row.hpfHz >= row.lpfHz
  )
)
</script>

<template>
  <EmptyState
    v-if="props.rows.length === 0"
    title-key="ui.crossover.empty"
    desc-key="ui.crossover.emptyHint"
  />
  <div v-else class="crossover-table__wrap">
    <table class="crossover-table" data-testid="crossover-table">
      <thead>
        <tr>
          <th class="crossover-table__col-channel">{{ t('ui.crossover.channel') }}</th>
          <template v-for="item in BANDS" :key="item.band">
            <th class="crossover-table__col-num">{{ t(item.frequencyKey) }}</th>
            <th>{{ t(item.slopeKey) }}</th>
          </template>
          <th class="crossover-table__col-source">{{ t('ui.crossover.source') }}</th>
        </tr>
      </thead>
      <tbody>
        <tr v-for="row in props.rows" :key="row.id">
          <td class="crossover-table__col-channel">{{ row.label }}</td>
          <template v-for="cell in bandCells(row)" :key="cell.band">
            <td class="crossover-table__col-num">
              <NumberField
                v-if="!props.readonly && cell.frequency !== null"
                :model-value="cell.frequency"
                :unit="t('unit.hz')"
                :step="1"
                @update:model-value="
                  (value: number) => emit('update:frequency', { row, band: cell.band, value })
                "
              />
              <span v-else :class="{ 'crossover-table__gap': cell.frequency === null }">
                {{ frequencyText(cell.frequency) }}
              </span>
            </td>
            <td class="crossover-table__col-slope">
              <el-select
                v-if="!props.readonly && cell.slope !== null"
                class="crossover-table__select"
                data-testid="crossover-slope"
                size="small"
                :model-value="cell.slope"
                @update:model-value="(value: unknown) => onSlope(row, cell.band, value)"
              >
                <el-option
                  v-for="option in SLOPE_OPTIONS"
                  :key="option.value"
                  :value="option.value"
                  :label="t(option.labelKey)"
                />
              </el-select>
              <span v-else :class="{ 'crossover-table__gap': cell.slope === null }">
                {{ slopeText(cell.slope) }}
              </span>
            </td>
          </template>
          <td class="crossover-table__col-source">
            <SourceTag v-if="row.source !== null" :source="row.source" />
            <TruthTag
              v-if="hasGap(row)"
              :kind="row.attrState ?? 'unreported'"
              :reason="row.attrReason ?? null"
            />
            <span v-if="row.source === null && !hasGap(row)" class="crossover-table__gap">
              {{ t('common.dash') }}
            </span>
          </td>
        </tr>
      </tbody>
    </table>
    <ul v-if="invalidRows.length > 0" class="crossover-table__warn" role="status">
      <li v-for="row in invalidRows" :key="row.id">
        {{
          t('ui.crossover.invalidRange', {
            channel: row.label,
            hpf: numberText(row.hpfHz),
            lpf: numberText(row.lpfHz)
          })
        }}
      </li>
    </ul>
  </div>
</template>

<style scoped>
.crossover-table__wrap {
  width: 100%;
  overflow-x: auto;
}

.crossover-table {
  width: 100%;
  border-collapse: collapse;
  font-size: var(--khaen-font-body);
}

.crossover-table th {
  padding: var(--khaen-space-1) var(--khaen-space-2);
  border-bottom: 1px solid var(--khaen-border);
  color: var(--khaen-text-secondary);
  font-size: var(--khaen-font-aux);
  font-weight: 500;
  text-align: left;
  white-space: nowrap;
}

.crossover-table td {
  padding: var(--khaen-space-1) var(--khaen-space-2);
  border-bottom: 1px solid var(--khaen-border);
  color: var(--khaen-text);
  white-space: nowrap;
}

.crossover-table tbody tr:hover {
  background: var(--khaen-panel-hover);
}

.crossover-table__col-channel {
  min-width: 120px;
}

.crossover-table__col-num {
  text-align: right;
  font-family: var(--khaen-font-mono);
  font-variant-numeric: tabular-nums;
}

.crossover-table th.crossover-table__col-num {
  text-align: right;
}

.crossover-table__col-slope {
  min-width: 96px;
}

.crossover-table__select {
  width: 100%;
  min-width: 96px;
}

.crossover-table__col-source {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: var(--khaen-space-1);
}

.crossover-table__gap {
  color: var(--khaen-text-muted);
}

.crossover-table__warn {
  margin: var(--khaen-space-2) 0 0;
  padding-left: var(--khaen-space-4);
  color: var(--khaen-warning);
  font-size: var(--khaen-font-aux);
  line-height: 1.7;
}
</style>
