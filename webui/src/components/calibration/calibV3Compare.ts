/**
 * 第 4 步「对比」的前端纯逻辑：三条曲线的数据装配、原因码 -> i18n 键、图表坐标换算。
 *
 * 为什么单独成模块：本仓库的 Node 测试只跑纯函数（没有 DOM 环境），组件只负责渲染；
 * 数据装配（三条曲线 / 缺失态）、原因码映射、SVG 几何都能在这里被单测覆盖。
 *
 * 数据纪律（D-008 / D-031 / D-034）：
 * - 三条曲线全部来自 daemon 的 GET /api/calibration/compare，前端不补点、不插值、不猜；
 * - 缺失项保持空点集 + daemon 的稳定原因码，页面显示原因码对应的文案或原码；
 * - predicted 是预测不是实测：图例与文案必须标注（compareCurvePredictedHint）。
 */
import type { CalibV3CompareResponse, CalibV3CurvePoint } from '../../api/calibV3.ts'

/** 三条曲线的键（顺序 = 图例/表格顺序）。 */
export const COMPARE_SERIES_KEYS = ['measured', 'target', 'predicted'] as const
export type CalibV3CompareSeriesKey = (typeof COMPARE_SERIES_KEYS)[number]

/** daemon 的稳定原因码（与 crates/daemon/src/calibration/compare.rs 同源）。 */
export const CALIB_V3_COMPARE_REASON_CODES = [
  'project_missing',
  'layout_unavailable',
  'measurement_missing',
  'analysis_missing',
  'analysis_unreadable',
  'ir_missing',
  'ir_untrustworthy',
  'measured_unavailable',
  'target_missing',
  'target_unreadable',
  'solution_missing',
  'solution_unreadable',
  'solution_group_missing',
  'predicted_needs_measured',
  'predicted_unavailable'
] as const

const SERIES_LABEL_KEYS: Record<CalibV3CompareSeriesKey, string> = {
  measured: 'calibV3.step4.compareCurveMeasured',
  target: 'calibV3.step4.compareCurveTarget',
  predicted: 'calibV3.step4.compareCurvePredicted'
}

/** 图例/表格用的文案键。 */
export function compareSeriesLabelKey(key: CalibV3CompareSeriesKey): string {
  return SERIES_LABEL_KEYS[key]
}

/**
 * 原因码 -> i18n 键；未知码返回 null（页面显示 daemon 原码，不吞掉）。
 * 键的形状固定在 calibV3.step4.compareReason.*（zh/en 两份必须同键，i18n:check 会把关）。
 */
export function compareReasonKey(code: string | null | undefined): string | null {
  if (code === null || code === undefined || code.length === 0) return null
  return (CALIB_V3_COMPARE_REASON_CODES as readonly string[]).includes(code)
    ? 'calibV3.step4.compareReason.' + code
    : null
}

/** 一条曲线在某通道上的装配结果（缺失时 points 为空，reason 来自 daemon）。 */
export interface CalibV3CompareSeries {
  key: CalibV3CompareSeriesKey
  /** 图例/表格文案键。 */
  labelKey: string
  points: CalibV3CurvePoint[]
  pointCount: number
  freqMinHz: number | null
  freqMaxHz: number | null
  /** 数据来源（daemon 原文，例如 analysis/ir 或 projects/<id>/targets/<id>.json）。 */
  source: string | null
  /** 该曲线缺失时的 daemon 稳定原因码；null = 这条曲线有数据。 */
  missingReason: string | null
  /** 原因码对应的 i18n 键；未知码为 null。 */
  missingReasonKey: string | null
}

function seriesFor(
  key: CalibV3CompareSeriesKey,
  response: CalibV3CompareResponse | null,
  measuredOrPredicted: { points: CalibV3CurvePoint[]; pointCount: number; freqMinHz: number | null; freqMaxHz: number | null } | null,
  source: string | null,
  present: boolean
): CalibV3CompareSeries {
  const reason = response === null ? null : response.reasons[key] ?? null
  return {
    key,
    labelKey: SERIES_LABEL_KEYS[key],
    points: measuredOrPredicted?.points ?? [],
    pointCount: measuredOrPredicted?.pointCount ?? 0,
    freqMinHz: measuredOrPredicted?.freqMinHz ?? null,
    freqMaxHz: measuredOrPredicted?.freqMaxHz ?? null,
    source,
    missingReason: present ? null : reason,
    missingReasonKey: present ? null : compareReasonKey(reason)
  }
}

/**
 * 三条曲线在某一个 DAC 通道上的装配（target 与通道无关）。
 *
 * 为什么按通道：measured/predicted 是逐通道的真实数据，把多通道平均成一条会造出
 * 不存在的曲线；页面用通道选择器切换，图上永远是"这个通道的三条线"。
 * dac 为 null 时 measured/predicted 给空点集（页面提示没有可画的通道）。
 */
export function compareSeriesForChannel(
  response: CalibV3CompareResponse | null,
  dac: number | null
): CalibV3CompareSeries[] {
  const measuredCurve = response?.curves.measured ?? null
  const predictedCurve = response?.curves.predicted ?? null
  const targetCurve = response?.curves.target ?? null
  const measuredChannel =
    measuredCurve === null || dac === null ? undefined : measuredCurve.channels.find((channel) => channel.dac === dac)
  const predictedChannel =
    predictedCurve === null || dac === null ? undefined : predictedCurve.channels.find((channel) => channel.dac === dac)
  const measured = measuredChannel === undefined
    ? null
    : {
        points: measuredChannel.points,
        pointCount: measuredChannel.point_count,
        freqMinHz: measuredChannel.freq_min_hz,
        freqMaxHz: measuredChannel.freq_max_hz
      }
  const predicted = predictedChannel === undefined
    ? null
    : {
        points: predictedChannel.points,
        pointCount: predictedChannel.point_count,
        freqMinHz: predictedChannel.freq_min_hz,
        freqMaxHz: predictedChannel.freq_max_hz
      }
  const target = targetCurve === null
    ? null
    : {
        points: targetCurve.points,
        pointCount: targetCurve.point_count,
        freqMinHz: targetCurve.freq_min_hz,
        freqMaxHz: targetCurve.freq_max_hz
      }
  return [
    seriesFor('measured', response, measured, measuredCurve?.source ?? null, measuredCurve !== null && measured !== null),
    seriesFor('target', response, target, targetCurve?.source ?? null, targetCurve !== null),
    seriesFor('predicted', response, predicted, predictedCurve?.source ?? null, predictedCurve !== null && predicted !== null)
  ]
}

/** 可选的通道（measured ∪ predicted 的 DAC，升序）。 */
export function compareChannelOptions(response: CalibV3CompareResponse | null): number[] {
  if (response === null) return []
  const dacs = new Set<number>()
  for (const channel of response.curves.measured?.channels ?? []) dacs.add(channel.dac)
  for (const channel of response.curves.predicted?.channels ?? []) dacs.add(channel.dac)
  return [...dacs].sort((left, right) => left - right)
}

/** 默认通道：优先第一个有实测数据的通道（实测是三条线里最真实的那条）。 */
export function compareDefaultChannel(response: CalibV3CompareResponse | null): number | null {
  const measured = response?.curves.measured?.channels[0]?.dac
  if (measured !== undefined) return measured
  const options = compareChannelOptions(response)
  return options.length > 0 ? options[0] ?? null : null
}

/** 页面上「为什么缺这条曲线」的一行（原因码 + i18n 键 + daemon 人读细节）。 */
export interface CalibV3CompareReasonEntry {
  key: string
  code: string
  textKey: string | null
  detail: string | null
}

/** reasons（BTreeMap 已按 key 排序）+ reason_details 合成可渲染的行。 */
export function compareReasons(response: CalibV3CompareResponse | null): CalibV3CompareReasonEntry[] {
  if (response === null) return []
  return Object.entries(response.reasons).map(([key, code]) => ({
    key,
    code,
    textKey: compareReasonKey(code),
    detail: response.reason_details[key] ?? null
  }))
}

/**
 * predicted − measured 的差值统计（只比较**两边同频**的点，不插值）。
 *
 * 为什么不做"目标 vs 实测"的差值：目标曲线的频点是用户自己画的网格，和求解器网格不一致；
 * 要算差就得插值，那就等于为了显示好看造数据。这里只给同频点（measured 与 predicted 由
 * 后端保证同一网格），网格不同时用 gridsDiffer 明说"只比了同频点"。
 */
export interface CalibV3CompareDelta {
  /** 参与比较的同频点数（0 = 没有可比点）。 */
  pointsCompared: number
  /** 最大绝对差值（dB）；没有可比点时 null。 */
  maxAbsDb: number | null
  /** 最大绝对差值出现的频率（Hz）；没有可比点时 null。 */
  maxAbsHz: number | null
  /** 同频点差值的 RMS（dB）；没有可比点时 null。 */
  rmsDb: number | null
  /** 两边网格不完全一致（没有插值，只比了同频点）。 */
  gridsDiffer: boolean
}

export function compareDelta(
  left: CalibV3CompareSeries | null,
  right: CalibV3CompareSeries | null
): CalibV3CompareDelta {
  const empty: CalibV3CompareDelta = {
    pointsCompared: 0,
    maxAbsDb: null,
    maxAbsHz: null,
    rmsDb: null,
    gridsDiffer: false
  }
  if (left === null || right === null || left.points.length === 0 || right.points.length === 0) {
    return empty
  }
  const rightByHz = new Map<number, number>()
  for (const point of right.points) rightByHz.set(point.hz, point.db)
  let compared = 0
  let maxAbs = 0
  let maxHz: number | null = null
  let sumSquares = 0
  for (const point of left.points) {
    const other = rightByHz.get(point.hz)
    if (other === undefined) continue
    const delta = other - point.db
    compared += 1
    sumSquares += delta * delta
    if (Math.abs(delta) >= maxAbs) {
      maxAbs = Math.abs(delta)
      maxHz = point.hz
    }
  }
  const gridsDiffer = compared < left.points.length || compared < right.points.length
  return {
    pointsCompared: compared,
    maxAbsDb: compared > 0 ? maxAbs : null,
    maxAbsHz: compared > 0 ? maxHz : null,
    rmsDb: compared > 0 ? Math.sqrt(sumSquares / compared) : null,
    gridsDiffer
  }
}

/* ------------------------------------------------------------ 图表几何 */

/** 图表 viewBox 尺寸（与目标曲线画板同尺度，页面风格一致）。 */
export const COMPARE_CHART_WIDTH = 640
export const COMPARE_CHART_HEIGHT = 280
/** 绘图区（左边留 dB 轴标签，底部留频率轴标签）。 */
export const COMPARE_CHART_PLOT_LEFT = 52
export const COMPARE_CHART_PLOT_RIGHT = 620
export const COMPARE_CHART_PLOT_TOP = 16
export const COMPARE_CHART_PLOT_BOTTOM = 232
/** dB 轴上下留白与最小跨度（曲线很平时也不至于把噪声放大成"山"）。 */
export const COMPARE_CHART_DB_PAD = 2
export const COMPARE_CHART_MIN_DB_SPAN = 12

/** 图表的坐标范围：频率取三条线的包络（对数轴），dB 取包络 + 留白。 */
export interface CalibV3CompareChartRange {
  loHz: number
  hiHz: number
  minDb: number
  maxDb: number
}

/** 空数据时的稳定范围（20 Hz - 20 kHz / -12..6 dB），只用于占位，不画点。 */
export const COMPARE_CHART_EMPTY_RANGE: CalibV3CompareChartRange = {
  loHz: 20,
  hiHz: 20000,
  minDb: -12,
  maxDb: 6
}

export function compareChartRange(seriesList: readonly CalibV3CompareSeries[]): CalibV3CompareChartRange {
  let loHz = Number.POSITIVE_INFINITY
  let hiHz = Number.NEGATIVE_INFINITY
  let minDb = Number.POSITIVE_INFINITY
  let maxDb = Number.NEGATIVE_INFINITY
  let points = 0
  for (const series of seriesList) {
    for (const point of series.points) {
      if (!Number.isFinite(point.hz) || point.hz <= 0 || !Number.isFinite(point.db)) continue
      points += 1
      loHz = Math.min(loHz, point.hz)
      hiHz = Math.max(hiHz, point.hz)
      minDb = Math.min(minDb, point.db)
      maxDb = Math.max(maxDb, point.db)
    }
  }
  if (points === 0 || !Number.isFinite(loHz) || !Number.isFinite(hiHz) || hiHz <= loHz) {
    return { ...COMPARE_CHART_EMPTY_RANGE }
  }
  let low = minDb - COMPARE_CHART_DB_PAD
  let high = maxDb + COMPARE_CHART_DB_PAD
  if (high - low < COMPARE_CHART_MIN_DB_SPAN) {
    const centre = (high + low) / 2
    low = centre - COMPARE_CHART_MIN_DB_SPAN / 2
    high = centre + COMPARE_CHART_MIN_DB_SPAN / 2
  }
  return { loHz, hiHz, minDb: low, maxDb: high }
}

function clamp(value: number, min: number, max: number): number {
  if (!Number.isFinite(value)) return min
  return Math.min(Math.max(value, min), max)
}

/** 频率 -> viewBox x（对数轴）。 */
export function compareX(hz: number, range: CalibV3CompareChartRange): number {
  const lo = Math.log(range.loHz)
  const hi = Math.log(range.hiHz)
  if (!(hi > lo)) return COMPARE_CHART_PLOT_LEFT
  const clamped = clamp(hz, range.loHz, range.hiHz)
  const ratio = (Math.log(clamped) - lo) / (hi - lo)
  return COMPARE_CHART_PLOT_LEFT + ratio * (COMPARE_CHART_PLOT_RIGHT - COMPARE_CHART_PLOT_LEFT)
}

/** 增益 -> viewBox y（线性轴；越界夹到绘图区）。 */
export function compareY(db: number, range: CalibV3CompareChartRange): number {
  const span = range.maxDb - range.minDb
  if (!(span > 0)) return COMPARE_CHART_PLOT_TOP
  const ratio = (range.maxDb - clamp(db, range.minDb, range.maxDb)) / span
  return COMPARE_CHART_PLOT_TOP + ratio * (COMPARE_CHART_PLOT_BOTTOM - COMPARE_CHART_PLOT_TOP)
}

/** 折线点串（SVG polyline points 属性）；空点集返回空串（不画假线）。 */
export function comparePolyline(
  points: readonly CalibV3CurvePoint[],
  range: CalibV3CompareChartRange
): string {
  return points
    .map((point) => compareX(point.hz, range).toFixed(2) + ',' + compareY(point.db, range).toFixed(2))
    .join(' ')
}

/** dB 轴刻度（从 range 推出 5 条，取整到 3 dB 的倍数，避免刻度数字抖动）。 */
export function compareDbTicks(range: CalibV3CompareChartRange): number[] {
  const span = range.maxDb - range.minDb
  if (!(span > 0)) return [0]
  const step = Math.max(3, Math.round(span / 5 / 3) * 3)
  const ticks: number[] = []
  const first = Math.ceil(range.minDb / step) * step
  for (let value = first; value <= range.maxDb + 1e-9; value += step) {
    ticks.push(Number(value.toFixed(6)))
  }
  return ticks.length > 0 ? ticks : [Number(range.maxDb.toFixed(6))]
}

/** 频率轴刻度（固定 20/100/1k/10k/20k，落在 range 内的才显示）。 */
export function compareHzTicks(range: CalibV3CompareChartRange): number[] {
  return [20, 100, 1000, 10000, 20000].filter((hz) => hz >= range.loHz && hz <= range.hiHz)
}
