<script setup lang="ts">
/**
 * 第 4 步对比图（只读 SVG）：同一 DAC 通道上的三条曲线（measured / target / predicted）。
 *
 * 为什么是 SVG 而不是 canvas：与 CalibV3CurveBoard 同一风格（D-031：图元要被几何检查命中），
 * polyline 是真实元素，截图/读屏/测试都能落到具体 series 上；这里没有拖动/键盘编辑。
 * 数据纪律：点全部来自 props（daemon 原样点集），组件不插值、不补点、不猜纵轴范围。
 */
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import {
  COMPARE_CHART_HEIGHT,
  COMPARE_CHART_PLOT_BOTTOM,
  COMPARE_CHART_PLOT_LEFT,
  COMPARE_CHART_PLOT_RIGHT,
  COMPARE_CHART_PLOT_TOP,
  COMPARE_CHART_WIDTH,
  compareChartRange,
  compareDbTicks,
  compareHzTicks,
  comparePolyline,
  compareSeriesLabelKey,
  compareX,
  compareY,
  type CalibV3CompareSeries
} from './calibV3Compare'

const props = defineProps<{
  series: CalibV3CompareSeries[]
  channelLabel: string
}>()

const { t } = useI18n({ useScope: 'global' })
const range = computed(() => compareChartRange(props.series))
const dbTicks = computed(() => compareDbTicks(range.value))
const hzTicks = computed(() => compareHzTicks(range.value))
/** 每条线的渲染数据（空点集 = 这条曲线缺失：不画假线，图例里标 missing）。 */
const lines = computed(() =>
  props.series.map((series) => ({
    key: series.key,
    label: t(compareSeriesLabelKey(series.key)),
    points: comparePolyline(series.points, range.value),
    present: series.missingReason === null && series.points.length > 0
  }))
)

function hzTickLabel(hz: number): string {
  return hz >= 1000 ? String(hz / 1000) + 'k' : String(hz)
}
</script>

<template>
  <div class="c3-compare-chart">
    <div class="c3-compare-chart__meta">
      <span class="c3-compare-chart__channel" data-testid="compare-chart-channel">{{ props.channelLabel }}</span>
      <span class="c3-compare-chart__range">
        {{ t('calibV3.step4.compareAxisDb') }} {{ range.minDb.toFixed(1) }}…{{ range.maxDb.toFixed(1) }}
        · {{ t('calibV3.step4.compareAxisHz') }}
      </span>
    </div>
    <ul class="c3-compare-chart__legend">
      <li
        v-for="line in lines"
        :key="'legend-' + line.key"
        class="c3-compare-chart__legend-item"
        :class="'c3-compare-chart__legend-item--' + line.key"
      >
        <span class="c3-compare-chart__swatch" aria-hidden="true"></span>
        <span>{{ line.label }}</span>
        <span v-if="!line.present" class="c3-compare-chart__legend-missing">{{ t('calibV3.step4.compareMissing') }}</span>
      </li>
    </ul>
    <svg
      class="c3-compare-chart__svg"
      data-testid="compare-chart"
      :viewBox="'0 0 ' + COMPARE_CHART_WIDTH + ' ' + COMPARE_CHART_HEIGHT"
      role="img"
      :aria-label="t('calibV3.step4.compareChartLabel')"
    >
      <rect
        :x="COMPARE_CHART_PLOT_LEFT"
        :y="COMPARE_CHART_PLOT_TOP"
        :width="COMPARE_CHART_PLOT_RIGHT - COMPARE_CHART_PLOT_LEFT"
        :height="COMPARE_CHART_PLOT_BOTTOM - COMPARE_CHART_PLOT_TOP"
        class="c3-compare-chart__plot"
      />
      <g class="c3-compare-chart__grid">
        <line
          v-for="db in dbTicks"
          :key="'db-' + db"
          :x1="COMPARE_CHART_PLOT_LEFT"
          :x2="COMPARE_CHART_PLOT_RIGHT"
          :y1="compareY(db, range)"
          :y2="compareY(db, range)"
        />
        <line
          v-for="hz in hzTicks"
          :key="'hz-' + hz"
          :x1="compareX(hz, range)"
          :x2="compareX(hz, range)"
          :y1="COMPARE_CHART_PLOT_TOP"
          :y2="COMPARE_CHART_PLOT_BOTTOM"
        />
      </g>
      <g class="c3-compare-chart__labels" aria-hidden="true">
        <text
          v-for="db in dbTicks"
          :key="'db-label-' + db"
          :x="COMPARE_CHART_PLOT_LEFT - 8"
          :y="compareY(db, range) + 4"
          text-anchor="end"
        >
          {{ db }}
        </text>
        <text
          v-for="hz in hzTicks"
          :key="'hz-label-' + hz"
          :x="compareX(hz, range)"
          :y="COMPARE_CHART_PLOT_BOTTOM + 16"
          text-anchor="middle"
        >
          {{ hzTickLabel(hz) }}
        </text>
      </g>
      <polyline
        v-for="line in lines"
        :key="'line-' + line.key"
        class="c3-compare-chart__line"
        :class="'c3-compare-chart__line--' + line.key"
        :points="line.points"
        :data-series="line.key"
      />
    </svg>
  </div>
</template>

<style scoped>
.c3-compare-chart {
  display: flex;
  flex-direction: column;
  gap: 8px;
  min-width: 0;
}

.c3-compare-chart__meta {
  display: flex;
  align-items: baseline;
  justify-content: space-between;
  gap: 8px;
  flex-wrap: wrap;
  min-width: 0;
}

.c3-compare-chart__channel {
  font-family: var(--khaen-font-mono);
  font-size: 13px;
}

.c3-compare-chart__range {
  font-size: 11px;
  color: var(--khaen-text-muted);
}

.c3-compare-chart__legend {
  display: flex;
  flex-wrap: wrap;
  gap: 12px;
  margin: 0;
  padding: 0;
  list-style: none;
  font-size: 12px;
}

.c3-compare-chart__legend-item {
  display: inline-flex;
  align-items: center;
  gap: 6px;
}

.c3-compare-chart__legend-missing {
  color: var(--khaen-warning);
  font-size: 11px;
}

.c3-compare-chart__swatch {
  display: inline-block;
  width: 14px;
  height: 2px;
  border-radius: 1px;
}

.c3-compare-chart__legend-item--measured .c3-compare-chart__swatch {
  background: var(--khaen-accent);
}

.c3-compare-chart__legend-item--target .c3-compare-chart__swatch {
  background: var(--khaen-ok-text);
}

.c3-compare-chart__legend-item--predicted .c3-compare-chart__swatch {
  background: var(--khaen-warning);
}

.c3-compare-chart__svg {
  display: block;
  width: 100%;
  max-width: 100%;
  height: auto;
  border-radius: 10px;
  background: var(--khaen-panel-hover);
  border: 1px solid var(--khaen-border);
  overflow: visible;
}

.c3-compare-chart__plot {
  fill: var(--khaen-bg);
  stroke: var(--khaen-border);
  stroke-width: 1;
}

.c3-compare-chart__grid line {
  stroke: var(--khaen-border);
  stroke-width: 1;
  opacity: 0.55;
}

.c3-compare-chart__labels text {
  fill: var(--khaen-text-muted);
  font-size: 11px;
  font-family: var(--khaen-font-mono);
}

.c3-compare-chart__line {
  fill: none;
  stroke-width: 2;
  stroke-linejoin: round;
}

.c3-compare-chart__line:empty {
  display: none;
}

.c3-compare-chart__line--measured {
  stroke: var(--khaen-accent);
}

.c3-compare-chart__line--target {
  stroke: var(--khaen-ok-text);
}

.c3-compare-chart__line--predicted {
  stroke: var(--khaen-warning);
  stroke-dasharray: 6 3;
}
</style>
