<script setup lang="ts">
/**
 * 目标曲线画板（SVG）：拖动圆点改增益 + 完整键盘操作。
 *
 * 为什么是 SVG 而不是 canvas：D-031 的几何判据要求元素能被 elementFromPoint 命中；
 * SVG 圆点是真实可聚焦元素（role=slider），键盘/读屏/几何检查都能落到具体元素上。
 *
 * 键盘：圆点获得焦点后，上下左右 = ±0.5 dB，Shift = ±0.1 dB，PageUp/PageDown = ±2 dB。
 * 指针：按住圆点纵向拖动；频率由后端已校验的网格固定，本组件只改增益。
 */
import { computed, ref, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import type { CalibV3CurvePoint } from '../../api/calibV3.ts'
import {
  BOARD_HEIGHT,
  BOARD_MAX_DB,
  BOARD_MIN_DB,
  BOARD_PLOT_BOTTOM,
  BOARD_PLOT_LEFT,
  BOARD_PLOT_RIGHT,
  BOARD_PLOT_TOP,
  BOARD_WIDTH,
  dbToY,
  formatDb,
  formatHz,
  hzToX,
  keyboardDbDelta,
  polylinePoints,
  setPointDb,
  yToDb
} from './calibV3Curve.ts'

const props = defineProps<{
  points: CalibV3CurvePoint[]
  disabled?: boolean
}>()

const emit = defineEmits<{
  (event: 'update:points', points: CalibV3CurvePoint[]): void
}>()

const { t } = useI18n({ useScope: 'global' })
const svgEl = ref<SVGSVGElement | null>(null)
const activeIndex = ref(0)
let dragIndex: number | null = null

const dbTicks = [-18, -12, -6, 0, 6, 12]
const hzTicks = [
  { hz: 20, label: '20' },
  { hz: 100, label: '100' },
  { hz: 1000, label: '1k' },
  { hz: 10000, label: '10k' },
  { hz: 20000, label: '20k' }
]

const readoutPoint = computed<CalibV3CurvePoint | null>(() => {
  const index = Math.min(Math.max(activeIndex.value, 0), props.points.length - 1)
  return props.points[index] ?? null
})

const readout = computed(() => {
  const point = readoutPoint.value
  if (point === null) return ''
  return t('calibV3.board.readout', { hz: formatHz(point.hz), db: formatDb(point.db) })
})

const blocked = computed(() => props.disabled === true)

watch(
  () => props.points.length,
  (length) => {
    if (length === 0) {
      activeIndex.value = 0
      return
    }
    if (activeIndex.value >= length) activeIndex.value = length - 1
  }
)

function emitPoints(points: CalibV3CurvePoint[]): void {
  emit('update:points', points)
}

function onKeydown(event: KeyboardEvent, index: number): void {
  if (blocked.value) return
  const delta = keyboardDbDelta(event.key, event.shiftKey, event.altKey)
  if (delta === null) return
  event.preventDefault()
  activeIndex.value = index
  const point = props.points[index]
  if (point === undefined) return
  emitPoints(setPointDb(props.points, index, point.db + delta))
}

function onPointerDown(event: PointerEvent, index: number): void {
  if (blocked.value) return
  activeIndex.value = index
  dragIndex = index
  const target = event.currentTarget as Element
  if (typeof target.setPointerCapture === 'function') {
    try {
      target.setPointerCapture(event.pointerId)
    } catch {
      // 某些引擎对未激活指针会抛错：拖动仍由 pointermove 处理
    }
  }
  event.preventDefault()
}

function onPointerMove(event: PointerEvent): void {
  if (dragIndex === null || blocked.value || svgEl.value === null) return
  const rect = svgEl.value.getBoundingClientRect()
  if (rect.height <= 0) return
  const y = ((event.clientY - rect.top) / rect.height) * BOARD_HEIGHT
  emitPoints(setPointDb(props.points, dragIndex, yToDb(y)))
}

function onPointerUp(): void {
  dragIndex = null
}
</script>

<template>
  <div class="c3-board" :class="{ 'c3-board--blocked': blocked }">
    <div class="c3-board__meta">
      <span class="c3-board__readout" data-testid="curve-readout">{{ readout }}</span>
      <span class="c3-board__range">{{ t('calibV3.board.axisDb') }} {{ BOARD_MIN_DB }}…{{ BOARD_MAX_DB }}</span>
    </div>
    <svg
      ref="svgEl"
      class="c3-board__svg"
      :viewBox="'0 0 ' + BOARD_WIDTH + ' ' + BOARD_HEIGHT"
      role="group"
      :aria-label="t('calibV3.board.label', { count: points.length })"
      @pointermove="onPointerMove"
      @pointerup="onPointerUp"
      @pointercancel="onPointerUp"
      @pointerleave="onPointerUp"
    >
      <rect :x="BOARD_PLOT_LEFT" :y="BOARD_PLOT_TOP" :width="BOARD_PLOT_RIGHT - BOARD_PLOT_LEFT" :height="BOARD_PLOT_BOTTOM - BOARD_PLOT_TOP" class="c3-board__plot" />
      <g class="c3-board__grid">
        <line v-for="db in dbTicks" :key="'db-' + db" :x1="BOARD_PLOT_LEFT" :x2="BOARD_PLOT_RIGHT" :y1="dbToY(db)" :y2="dbToY(db)" />
        <line v-for="tick in hzTicks" :key="'hz-' + tick.hz" :x1="hzToX(tick.hz)" :x2="hzToX(tick.hz)" :y1="BOARD_PLOT_TOP" :y2="BOARD_PLOT_BOTTOM" />
      </g>
      <g class="c3-board__labels" aria-hidden="true">
        <text v-for="db in dbTicks" :key="'db-label-' + db" :x="BOARD_PLOT_LEFT - 8" :y="dbToY(db) + 4" text-anchor="end">{{ db }}</text>
        <text v-for="tick in hzTicks" :key="'hz-label-' + tick.hz" :x="hzToX(tick.hz)" :y="BOARD_PLOT_BOTTOM + 16" text-anchor="middle">{{ tick.label }}</text>
      </g>
      <polyline class="c3-board__line" :points="polylinePoints(points)" />
      <circle
        v-for="(point, index) in points"
        :key="'p-' + point.hz"
        class="c3-board__handle"
        :class="{ 'c3-board__handle--active': index === activeIndex }"
        :cx="hzToX(point.hz)"
        :cy="dbToY(point.db)"
        r="8"
        role="slider"
        :tabindex="blocked ? -1 : 0"
        :aria-label="t('calibV3.board.handleLabel', { hz: formatHz(point.hz), db: formatDb(point.db) })"
        :aria-valuemin="BOARD_MIN_DB"
        :aria-valuemax="BOARD_MAX_DB"
        :aria-valuenow="point.db"
        :aria-valuetext="formatDb(point.db) + ' dB'"
        @pointerdown="onPointerDown($event, index)"
        @keydown="onKeydown($event, index)"
        @focus="activeIndex = index"
      />
    </svg>
  </div>
</template>
<style scoped>
.c3-board {
  display: flex;
  flex-direction: column;
  gap: 8px;
  min-width: 0;
}

.c3-board__meta {
  display: flex;
  align-items: baseline;
  justify-content: space-between;
  gap: 8px;
  flex-wrap: wrap;
  min-width: 0;
}

.c3-board__readout {
  font-family: var(--khaen-font-mono);
  font-size: 13px;
  color: var(--khaen-text);
}

.c3-board__range {
  font-size: 11px;
  color: var(--khaen-text-muted);
}

.c3-board__svg {
  display: block;
  width: 100%;
  max-width: 100%;
  height: auto;
  border-radius: 10px;
  background: var(--khaen-panel-hover);
  border: 1px solid var(--khaen-border);
  overflow: visible;
}

.c3-board--blocked .c3-board__svg {
  opacity: 0.6;
}

.c3-board__plot {
  fill: var(--khaen-bg);
  stroke: var(--khaen-border);
  stroke-width: 1;
}

.c3-board__grid line {
  stroke: var(--khaen-border);
  stroke-width: 1;
  opacity: 0.55;
}

.c3-board__labels text {
  fill: var(--khaen-text-muted);
  font-size: 11px;
  font-family: var(--khaen-font-mono);
}

.c3-board__line {
  fill: none;
  stroke: var(--khaen-ok-text);
  stroke-width: 2;
  stroke-linejoin: round;
}

.c3-board__handle {
  fill: var(--khaen-ok-text);
  stroke: var(--khaen-bg);
  stroke-width: 2;
  cursor: grab;
  touch-action: none;
}

.c3-board__handle--active {
  fill: var(--khaen-warning, #f0a020);
  cursor: grabbing;
}

.c3-board__handle:focus {
  outline: none;
  stroke: var(--khaen-text);
  stroke-width: 3;
}

.c3-board__handle:focus-visible {
  stroke: var(--khaen-text);
  stroke-width: 3;
}
</style>
