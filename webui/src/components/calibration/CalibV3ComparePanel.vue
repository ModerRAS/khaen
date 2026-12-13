<script setup lang="ts">
/**
 * 第 4 步「对比」面板：三条曲线（measured / target / predicted）+ 每项缺失原因 + 数据来源表。
 *
 * 数据纪律（D-008 / D-031 / D-034）：
 * - 三条曲线全部来自 daemon 的 GET /api/calibration/compare（本组件不发请求、不补点、不插值）；
 * - 缺数据时保持空点集 + 原因为空，页面显示 daemon 的稳定原因码文案（未知码显示原码）；
 * - predicted 明说是预测：图例文案 + comparePredictedHint 都标注（不是实测 PASS）；
 * - 请求失败时原样展示 daemon 的 code + message（CalibV3ErrorText 第二行 mono 原文）。
 */
import { computed, ref, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import type { CalibrationErrorInfo } from '@/api/calibration'
import type { CalibV3CompareResponse, CalibV3Group } from '@/api/calibV3'
import { formatDb, formatHz } from './calibV3Curve'
import {
  compareChannelOptions,
  compareDefaultChannel,
  compareDelta,
  compareReasons,
  compareSeriesForChannel
} from './calibV3Compare'
import CalibV3CompareChart from './CalibV3CompareChart.vue'
import CalibV3ErrorText from './CalibV3ErrorText.vue'

const props = defineProps<{
  compare: CalibV3CompareResponse | null
  error: CalibrationErrorInfo | null
  group: string
  groups: readonly CalibV3Group[]
  loading: boolean
}>()

const emit = defineEmits<{
  (event: 'reload'): void
  (event: 'changeGroup', group: string): void
}>()

const { t } = useI18n({ useScope: 'global' })
const selectedDac = ref<number | null>(null)

const channelOptions = computed(() => compareChannelOptions(props.compare))
const series = computed(() => compareSeriesForChannel(props.compare, selectedDac.value))
const reasons = computed(() => compareReasons(props.compare))
const chartable = computed(() => series.value.some((item) => item.points.length > 0))

/** predicted − measured 的同频点差值（不插值；没有可比点时为 null 文案）。 */
const delta = computed(() => {
  const measured = series.value.find((item) => item.key === 'measured') ?? null
  const predicted = series.value.find((item) => item.key === 'predicted') ?? null
  return compareDelta(measured, predicted)
})
const deltaText = computed<string | null>(() => {
  const value = delta.value
  if (value.pointsCompared === 0 || value.maxAbsDb === null || value.maxAbsHz === null) return null
  return t('calibV3.step4.compareDelta', {
    count: value.pointsCompared,
    max: formatDb(value.maxAbsDb),
    hz: formatHz(value.maxAbsHz)
  })
})
const channelLabel = computed(() => {
  const dac = selectedDac.value
  return dac === null ? t('calibV3.step4.compareChartLabel') : t('calibV3.step4.compareChannelValue', { dac })
})

/** 每个通道只在当前数据里存在时才保留选择；换工程/组后按默认通道重选。 */
watch(
  () => props.compare,
  (value) => {
    const options = compareChannelOptions(value)
    if (selectedDac.value !== null && options.includes(selectedDac.value)) return
    selectedDac.value = compareDefaultChannel(value)
  },
  { immediate: true }
)

watch(channelOptions, (options) => {
  if (selectedDac.value !== null && options.includes(selectedDac.value)) return
  selectedDac.value = options.length > 0 ? options[0] ?? null : null
})

interface CompareRow {
  key: string
  labelKey: string
  pointCount: number
  rangeText: string
  source: string
  statusText: string
  missing: boolean
}

const rows = computed<CompareRow[]>(() =>
  series.value.map((item) => {
    const missing = item.missingReason !== null || item.points.length === 0
    const min = item.freqMinHz
    const max = item.freqMaxHz
    return {
      key: item.key,
      labelKey: item.labelKey,
      pointCount: item.points.length,
      rangeText:
        min === null || max === null
          ? t('calibV3.step4.compareMissing')
          : t('calibV3.step4.compareRangeValue', { min: formatHz(min), max: formatHz(max) }),
      source: item.source ?? t('calibV3.notReported'),
      statusText: missing
        ? item.missingReasonKey !== null
          ? t(item.missingReasonKey)
          : item.missingReason ?? t('calibV3.step4.compareMissing')
        : t('calibV3.step4.comparePointsValue', { count: item.points.length }),
      missing
    }
  })
)

function onGroupChange(event: Event): void {
  const target = event.target
  if (!(target instanceof HTMLSelectElement)) return
  emit('changeGroup', target.value)
}

function onChannelChange(event: Event): void {
  const target = event.target
  if (!(target instanceof HTMLSelectElement)) return
  const value = Number(target.value)
  selectedDac.value = Number.isFinite(value) ? value : null
}
</script>

<template>
  <section class="c3-compare" data-testid="calib-compare-panel">
    <header class="c3-compare__head">
      <div>
        <h4 class="c3-compare__title">{{ t('calibV3.step4.compareTitle') }}</h4>
        <p class="k-small k-dim">{{ t('calibV3.step4.compareHint') }}</p>
      </div>
      <div class="c3-compare__controls">
        <label class="c3-compare__field">
          <span>{{ t('calibV3.step4.compareGroup') }}</span>
          <select :value="props.group" data-testid="compare-group" @change="onGroupChange">
            <option v-for="item in props.groups" :key="'cg-' + item.id" :value="item.id">{{ item.id }}</option>
          </select>
        </label>
        <button
          type="button"
          class="k-btn ghost"
          data-testid="compare-reload"
          :disabled="props.loading"
          @click="emit('reload')"
        >
          {{ props.loading ? t('calibV3.step4.compareLoading') : t('calibV3.step4.compareReload') }}
        </button>
      </div>
    </header>

    <p v-if="props.error !== null" class="c3-compare__error" role="alert" data-testid="compare-error">
      <span class="k-small">{{ t('calibV3.step4.compareErrorHint') }}</span>
      <CalibV3ErrorText :error="props.error" testid="compare-error-text" />
    </p>

    <p v-else-if="props.compare === null" class="c3-compare__empty" data-testid="compare-empty">
      {{ props.loading ? t('calibV3.step4.compareLoading') : t('calibV3.step4.compareEmpty') }}
    </p>

    <template v-else>
      <p
        class="c3-compare__state"
        :class="props.compare.available ? 'tone-ok' : 'tone-warn'"
        data-testid="compare-state"
      >
        {{ props.compare.available ? t('calibV3.step4.compareAvailable') : t('calibV3.step4.compareIncomplete') }}
      </p>

      <dl class="c3-compare__facts">
        <div class="c3-compare__fact">
          <dt>{{ t('calibV3.step4.compareLayout') }}</dt>
          <dd class="mono">{{ props.compare.layout ?? t('calibV3.notReported') }}</dd>
        </div>
        <div class="c3-compare__fact">
          <dt>{{ t('calibV3.step4.compareGroupChannels') }}</dt>
          <dd class="mono">
            {{ props.compare.channels.length > 0 ? props.compare.channels.join(',') : t('calibV3.notReported') }}
          </dd>
        </div>
        <div class="c3-compare__fact">
          <dt>{{ t('calibV3.step4.compareTargetCurve') }}</dt>
          <dd class="mono">
            {{ props.compare.curves.target === null ? t('calibV3.step4.compareMissing') : props.compare.curves.target.curve_id.slice(0, 12) }}
          </dd>
        </div>
      </dl>

      <section v-if="reasons.length > 0" class="c3-compare__reasons" data-testid="compare-reasons">
        <h5>{{ t('calibV3.step4.compareReasonsTitle') }}</h5>
        <ul>
          <li v-for="entry in reasons" :key="'reason-' + entry.key">
            <span class="mono">{{ entry.key }}</span>
            <span class="c3-compare__reason-code mono" data-testid="compare-reason-code">{{ entry.code }}</span>
            <span>{{ entry.textKey !== null ? t(entry.textKey) : t('calibV3.step4.compareReasonUnknown', { code: entry.code }) }}</span>
            <span v-if="entry.detail !== null" class="k-small k-dim c3-compare__reason-detail">{{ entry.detail }}</span>
          </li>
        </ul>
      </section>

      <label v-if="channelOptions.length > 0" class="c3-compare__field">
        <span>{{ t('calibV3.step4.compareChannel') }}</span>
        <select :value="selectedDac === null ? '' : String(selectedDac)" data-testid="compare-channel" @change="onChannelChange">
          <option v-for="dac in channelOptions" :key="'cd-' + dac" :value="String(dac)">{{ dac }}</option>
        </select>
      </label>

      <CalibV3CompareChart v-if="chartable" :series="series" :channel-label="channelLabel" />
      <p v-else class="c3-compare__empty" data-testid="compare-no-points">{{ t('calibV3.step4.compareNoPoints') }}</p>

      <p v-if="deltaText !== null" class="k-small k-dim" data-testid="compare-delta">{{ deltaText }}</p>
      <p v-else class="k-small k-dim" data-testid="compare-delta-empty">{{ t('calibV3.step4.compareDeltaUnavailable') }}</p>

      <table class="c3-compare__table" data-testid="compare-table">
        <thead>
          <tr>
            <th scope="col">{{ t('calibV3.step4.compareColCurve') }}</th>
            <th scope="col">{{ t('calibV3.step4.compareColPoints') }}</th>
            <th scope="col">{{ t('calibV3.step4.compareColRange') }}</th>
            <th scope="col">{{ t('calibV3.step4.compareColSource') }}</th>
            <th scope="col">{{ t('calibV3.step4.compareColStatus') }}</th>
          </tr>
        </thead>
        <tbody>
          <tr v-for="row in rows" :key="'row-' + row.key" :class="{ 'c3-compare__row--missing': row.missing }">
            <th scope="row">{{ t(row.labelKey) }}</th>
            <td class="mono">{{ row.pointCount }}</td>
            <td class="mono">{{ row.rangeText }}</td>
            <td class="mono c3-compare__source">{{ row.source }}</td>
            <td>{{ row.statusText }}</td>
          </tr>
        </tbody>
      </table>

      <p class="k-small k-dim" data-testid="compare-predicted-hint">{{ t('calibV3.step4.comparePredictedHint') }}</p>
      <p v-if="props.compare.curves.predicted !== null && props.compare.curves.predicted.basis !== null" class="k-small k-dim mono c3-compare__basis">
        {{ props.compare.curves.predicted.basis }}
      </p>
      <ul v-if="props.compare.notes.length > 0" class="k-small k-dim c3-compare__notes" data-testid="compare-notes">
        <li v-for="note in props.compare.notes" :key="'note-' + note">{{ note }}</li>
      </ul>
    </template>
  </section>
</template>

<style scoped>
.c3-compare {
  display: flex;
  flex-direction: column;
  gap: var(--khaen-space-2);
  padding: var(--khaen-space-3);
  border: 1px solid var(--khaen-border);
  border-radius: var(--khaen-radius-panel);
  background: var(--khaen-panel);
  min-width: 0;
}

.c3-compare__head {
  display: flex;
  align-items: flex-start;
  justify-content: space-between;
  gap: var(--khaen-space-3);
  flex-wrap: wrap;
}

.c3-compare__title {
  font-size: var(--khaen-font-card-title);
  font-weight: 600;
}

.c3-compare__controls {
  display: flex;
  align-items: flex-end;
  gap: var(--khaen-space-2);
  flex-wrap: wrap;
}

.c3-compare__field {
  display: flex;
  flex-direction: column;
  gap: 4px;
  font-size: 12px;
  color: var(--khaen-text-secondary);
}

.c3-compare__field select {
  min-width: 120px;
}

.c3-compare__error {
  display: flex;
  flex-direction: column;
  gap: 4px;
  padding: var(--khaen-space-2);
  border: 1px solid var(--khaen-error-border, var(--khaen-danger));
  border-radius: var(--khaen-radius-panel);
  color: var(--khaen-danger);
}

.c3-compare__empty {
  color: var(--khaen-text-muted);
  font-size: var(--khaen-font-aux);
}

.c3-compare__state {
  font-weight: 600;
  font-size: var(--khaen-font-aux);
}

.tone-ok {
  color: var(--khaen-ok-text);
}

.tone-warn {
  color: var(--khaen-warning);
}

.c3-compare__facts {
  display: flex;
  flex-wrap: wrap;
  gap: var(--khaen-space-3);
  margin: 0;
}

.c3-compare__fact {
  display: flex;
  flex-direction: column;
  gap: 2px;
  font-size: var(--khaen-font-aux);
}

.c3-compare__fact dt {
  color: var(--khaen-text-secondary);
}

.c3-compare__fact dd {
  margin: 0;
}

.c3-compare__reasons {
  border: 1px solid var(--khaen-border);
  border-radius: var(--khaen-radius-panel);
  padding: var(--khaen-space-2);
}

.c3-compare__reasons h5 {
  font-size: var(--khaen-font-aux);
  font-weight: 600;
  margin-bottom: var(--khaen-space-1);
}

.c3-compare__reasons ul {
  display: flex;
  flex-direction: column;
  gap: 4px;
  margin: 0;
  padding: 0;
  list-style: none;
  font-size: var(--khaen-font-aux);
}

.c3-compare__reason-code {
  color: var(--khaen-warning);
  margin: 0 6px;
}

.c3-compare__reason-detail {
  display: block;
  overflow-wrap: anywhere;
}

.c3-compare__table {
  width: 100%;
  border-collapse: collapse;
  font-size: var(--khaen-font-aux);
}

.c3-compare__table th,
.c3-compare__table td {
  text-align: left;
  padding: 4px 8px;
  border-bottom: 1px dashed var(--khaen-border);
  vertical-align: top;
}

.c3-compare__source {
  overflow-wrap: anywhere;
  max-width: 280px;
}

.c3-compare__row--missing td,
.c3-compare__row--missing th {
  color: var(--khaen-text-muted);
}

.c3-compare__basis,
.c3-compare__notes {
  overflow-wrap: anywhere;
}

.c3-compare__notes {
  margin: 0;
  padding-left: 18px;
}
</style>
