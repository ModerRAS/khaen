/**
 * 校准四步（V3）目标曲线的前端纯逻辑：网格、键盘/指针换算、请求体构造。
 *
 * 为什么单独成模块：画板的几何换算与键盘步进是纯函数（Node 单测直接覆盖），
 * 不依赖 DOM；组件只负责渲染与事件接线。
 *
 * 网格约定（与后端 designer 校验一致）：
 * - 频率 20 Hz 到 20 kHz 严格递增（后端要求覆盖 20-20 kHz，否则 400 E_TGT_*）；
 * - 固定 17 个对数等距点：前端只让用户改增益，不允许移动到非法频率。
 */
import type { CalibV3CurvePoint, CalibV3CurveWriteRequest } from '../../api/calibV3.ts'

/** 画板 viewBox 尺寸。 */
export const BOARD_WIDTH = 640
export const BOARD_HEIGHT = 280
/** 绘图区（viewBox 坐标）：左边留 dB 轴标签，底部留频率轴标签。 */
export const BOARD_PLOT_LEFT = 52
export const BOARD_PLOT_RIGHT = 620
export const BOARD_PLOT_TOP = 16
export const BOARD_PLOT_BOTTOM = 232
/** 增益范围（dB）；后端硬上限是 +18，画板只是编辑窗口。 */
export const BOARD_MIN_DB = -18
export const BOARD_MAX_DB = 12
/** 默认最大提升（dB）；显式写进请求，超过时由后端拒绝而不是静默裁剪。 */
export const DEFAULT_MAX_BOOST_DB = 6
/** 后端硬上限（展示值；输入框上限）。 */
export const MAX_BOOST_LIMIT_DB = 18
/** 键盘步进（dB）。 */
export const KEY_STEP_DB = 0.5
export const KEY_SHIFT_STEP_DB = 0.1
export const KEY_PAGE_STEP_DB = 2

/** 固定对数网格（含 20 与 20000 两个端点，满足后端 20-20k 覆盖要求）。 */
export function buildLogGrid(loHz = 20, hiHz = 20000, count = 17): number[] {
  if (!(loHz > 0) || !(hiHz > loHz) || !Number.isInteger(count) || count < 2) {
    throw new Error('buildLogGrid: invalid arguments')
  }
  const ratio = Math.pow(hiHz / loHz, 1 / (count - 1))
  const grid: number[] = []
  for (let index = 0; index < count; index += 1) {
    grid.push(Math.round(loHz * Math.pow(ratio, index) * 100) / 100)
  }
  grid[count - 1] = hiHz
  return grid
}

/** 画板频率网格（只读）。 */
export const CURVE_GRID_HZ: readonly number[] = buildLogGrid()

/** 平直曲线（所有点为 0 dB）。 */
export function createFlatCurve(): CalibV3CurvePoint[] {
  return CURVE_GRID_HZ.map((hz) => ({ hz, db: 0 }))
}

export function clamp(value: number, min: number, max: number): number {
  if (!Number.isFinite(value)) return min
  return Math.min(Math.max(value, min), max)
}

/** 增益统一保留两位小数，避免拖拽浮点噪声写进内容寻址 id。 */
export function roundDb(value: number): number {
  return Math.round(value * 100) / 100
}

/** 修改一个点的增益并夹到画板范围；返回新数组（不改入参）。 */
export function setPointDb(points: readonly CalibV3CurvePoint[], index: number, db: number): CalibV3CurvePoint[] {
  if (index < 0 || index >= points.length) return points.slice()
  return points.map((point, current) =>
    current === index ? { hz: point.hz, db: roundDb(clamp(db, BOARD_MIN_DB, BOARD_MAX_DB)) } : { ...point }
  )
}
/** 键盘步进对应的 dB 增量；null = 该键不改变增益（Tab 等交给浏览器）。 */
export function keyboardDbDelta(key: string, shiftKey = false, altKey = false): number | null {
  const step = shiftKey ? KEY_SHIFT_STEP_DB : altKey ? KEY_PAGE_STEP_DB : KEY_STEP_DB
  switch (key) {
    case 'ArrowUp':
    case 'ArrowRight':
      return step
    case 'ArrowDown':
    case 'ArrowLeft':
      return -step
    case 'PageUp':
      return KEY_PAGE_STEP_DB
    case 'PageDown':
      return -KEY_PAGE_STEP_DB
    default:
      return null
  }
}

/** 指针纵坐标（viewBox 坐标）到增益；越界夹到画板范围。 */
export function yToDb(y: number): number {
  const span = BOARD_PLOT_BOTTOM - BOARD_PLOT_TOP
  if (span <= 0) return 0
  const ratio = clamp((y - BOARD_PLOT_TOP) / span, 0, 1)
  return clamp(roundDb(BOARD_MAX_DB - ratio * (BOARD_MAX_DB - BOARD_MIN_DB)), BOARD_MIN_DB, BOARD_MAX_DB)
}

/** 增益到 viewBox 的 y 坐标。 */
export function dbToY(db: number): number {
  const span = BOARD_PLOT_BOTTOM - BOARD_PLOT_TOP
  const ratio = (BOARD_MAX_DB - clamp(db, BOARD_MIN_DB, BOARD_MAX_DB)) / (BOARD_MAX_DB - BOARD_MIN_DB)
  return BOARD_PLOT_TOP + ratio * span
}

/** 频率到 viewBox 的 x 坐标（对数轴）。 */
export function hzToX(hz: number): number {
  const lo = CURVE_GRID_HZ[0]
  const hi = CURVE_GRID_HZ[CURVE_GRID_HZ.length - 1]
  const safe = clamp(hz, lo, hi)
  const ratio = Math.log(safe / lo) / Math.log(hi / lo)
  return BOARD_PLOT_LEFT + ratio * (BOARD_PLOT_RIGHT - BOARD_PLOT_LEFT)
}

/** 折线点串（SVG polyline points 属性）。 */
export function polylinePoints(points: readonly CalibV3CurvePoint[]): string {
  return points.map((point) => hzToX(point.hz).toFixed(2) + ',' + dbToY(point.db).toFixed(2)).join(' ')
}

/** 显示用：一位小数。 */
export function formatDb(db: number): string {
  return (Math.round(db * 10) / 10).toFixed(1)
}

/** 显示用：频率（整数 Hz / 1 位小数）。 */
export function formatHz(hz: number): string {
  return hz >= 1000 ? (hz / 1000).toFixed(hz % 1000 === 0 ? 0 : 1) + ' kHz' : hz.toFixed(hz < 100 ? 1 : 0) + ' Hz'
}
/** 工程 id 校验：空 = 用 daemon 默认工程；非空必须 1..=64 位 ASCII 字母/数字/-/_。 */
export function normalizeProject(value: string): string | null {
  const project = value.trim()
  if (project.length === 0) return null
  if (!/^[A-Za-z0-9_-]{1,64}$/.test(project)) return null
  return project
}

export interface ChannelsParseResult {
  /** undefined = 不传 channels（由测量工具决定）；null = 输入非法。 */
  channels: number[] | undefined | null
}

/** 解析逗号/空格分隔的通道输入（去重、保序；空 = 不传）。 */
export function parseChannelsText(text: string): ChannelsParseResult {
  const trimmed = text.trim()
  if (trimmed.length === 0) return { channels: undefined }
  const parts = trimmed.split(/[,\s]+/).filter((part) => part.length > 0)
  if (parts.length === 0) return { channels: undefined }
  const seen = new Set<number>()
  const channels: number[] = []
  for (const part of parts) {
    if (!/^\d+$/.test(part)) return { channels: null }
    const value = Number(part)
    if (!Number.isSafeInteger(value) || value > 4294967295) return { channels: null }
    if (seen.has(value)) continue
    seen.add(value)
    channels.push(value)
  }
  return { channels: channels.length > 0 ? channels : undefined }
}

/** 电平输入：空 = 不传；非法 = null。 */
export function parseLevelText(text: string): number | null | undefined {
  const trimmed = text.trim()
  if (trimmed.length === 0) return undefined
  const value = Number(trimmed)
  if (!Number.isFinite(value) || value < -60 || value > -1) return null
  return value
}

/**
 * 构造写曲线请求体：只写有值的可选字段（不把空字符串当 name）。
 * 保存已有曲线的新版本由 store 走 PUT；baseId 只用于从某条曲线复制。
 */
export function buildCurveWriteRequest(input: {
  project: string | null
  group: string
  points: readonly CalibV3CurvePoint[]
  name: string
  note: string
  maxBoostDb: number
  baseId?: string | null
}): CalibV3CurveWriteRequest {
  const request: CalibV3CurveWriteRequest = {
    group: input.group,
    points: input.points.map((point) => ({ hz: point.hz, db: roundDb(point.db) })),
    max_boost_db: clamp(roundDb(input.maxBoostDb), 0, MAX_BOOST_LIMIT_DB)
  }
  if (input.project !== null && input.project.length > 0) request.project = input.project
  const name = input.name.trim()
  const note = input.note.trim()
  if (name.length > 0) request.name = name
  if (note.length > 0) request.note = note
  if (typeof input.baseId === 'string' && input.baseId.length > 0) request.base_id = input.baseId
  return request
}
