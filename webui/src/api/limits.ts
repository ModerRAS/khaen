/**
 * GET /api/limits —— 上限的唯一来源（API-SPEC v13 §3.16）。
 *
 * 纪律：
 * - 前端**不得硬编码**这些数值；拿不到时用 DEFAULT_LIMITS 兜底，但必须把 source 标成 'default'，
 *   页面要显示「上限未上报，使用内置默认值」，不许伪装成后端值；
 * - 缓存 60s（页面切换不重复打接口）；
 * - 结构不合法 → ApiError(invalid_response)，不当成"能力齐全"。
 */
import { ApiClient, ApiError } from './client.ts'

export const LIMITS_PATH = '/api/limits'
export const LIMITS_TTL_MS = 60_000

export type CrossoverMode = 'iir' | 'fir'
export type CrossoverSlopeType = 'LR2' | 'LR4' | 'BW2' | 'BW4'

export interface DaemonLimits {
  max_lanes: number
  max_input_channels: number
  max_dac_channels: number
  max_plan_bytes: number
  max_coefficients: number
  max_matrix_cells: number
  max_matrix_taps_per_cell: number
  max_latency_samples: number
  crossover_taps_min: number
  crossover_taps_max: number
  crossover_taps_default: number
  crossover_modes: CrossoverMode[]
  crossover_types: CrossoverSlopeType[]
  crossover_taps_options: number[]
  crossover_latency_ms: Record<string, number>
  block_frames: number
  sample_rate: number
}

/** 内置默认值（仅在后端未实现 /api/limits 时使用，必须标注来源）。 */
export const DEFAULT_LIMITS: DaemonLimits = {
  max_lanes: 32,
  max_input_channels: 256,
  max_dac_channels: 64,
  max_plan_bytes: 4194304,
  max_coefficients: 1_000_000,
  max_matrix_cells: 65536,
  max_matrix_taps_per_cell: 4096,
  max_latency_samples: 8192,
  crossover_taps_min: 8,
  crossover_taps_max: 16384,
  crossover_taps_default: 1024,
  crossover_modes: ['iir', 'fir'],
  crossover_types: ['LR2', 'LR4', 'BW2', 'BW4'],
  crossover_taps_options: [512, 1024, 2048, 4096],
  crossover_latency_ms: { '512': 5.3, '1024': 10.6, '2048': 21.3, '4096': 42.6 },
  block_frames: 128,
  sample_rate: 48000
}

export interface LimitsResult {
  limits: DaemonLimits
  /** server = 后端上报；default = 后端未接入，用的内置值。 */
  source: 'server' | 'default'
  reason: string | null
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function num(value: unknown): number | null {
  return typeof value === 'number' && Number.isFinite(value) ? value : null
}

/** 解析 /api/limits 回执：缺字段用默认值补齐，但整体来源仍是 server。 */
export function parseLimits(raw: unknown): DaemonLimits {
  if (!isRecord(raw)) {
    throw new ApiError({ status: 0, code: 'invalid_response', message: '/api/limits response is not an object' })
  }
  const pick = <K extends keyof DaemonLimits>(key: K, fallback: DaemonLimits[K]): DaemonLimits[K] => {
    const value = raw[key as string]
    if (Array.isArray(value) || isRecord(value)) return value as DaemonLimits[K]
    if (typeof value === 'number' || typeof value === 'string') return value as DaemonLimits[K]
    return fallback
  }
  const merged: DaemonLimits = {
    max_lanes: num(raw.max_lanes) ?? DEFAULT_LIMITS.max_lanes,
    max_input_channels: num(raw.max_input_channels) ?? DEFAULT_LIMITS.max_input_channels,
    max_dac_channels: num(raw.max_dac_channels) ?? DEFAULT_LIMITS.max_dac_channels,
    max_plan_bytes: num(raw.max_plan_bytes) ?? DEFAULT_LIMITS.max_plan_bytes,
    max_coefficients: num(raw.max_coefficients) ?? DEFAULT_LIMITS.max_coefficients,
    max_matrix_cells: num(raw.max_matrix_cells) ?? DEFAULT_LIMITS.max_matrix_cells,
    max_matrix_taps_per_cell: num(raw.max_matrix_taps_per_cell) ?? DEFAULT_LIMITS.max_matrix_taps_per_cell,
    max_latency_samples: num(raw.max_latency_samples) ?? DEFAULT_LIMITS.max_latency_samples,
    crossover_taps_min: num(raw.crossover_taps_min) ?? DEFAULT_LIMITS.crossover_taps_min,
    crossover_taps_max: num(raw.crossover_taps_max) ?? DEFAULT_LIMITS.crossover_taps_max,
    crossover_taps_default: num(raw.crossover_taps_default) ?? DEFAULT_LIMITS.crossover_taps_default,
    crossover_modes: pick('crossover_modes', DEFAULT_LIMITS.crossover_modes),
    crossover_types: pick('crossover_types', DEFAULT_LIMITS.crossover_types),
    crossover_taps_options: pick('crossover_taps_options', DEFAULT_LIMITS.crossover_taps_options),
    crossover_latency_ms: pick('crossover_latency_ms', DEFAULT_LIMITS.crossover_latency_ms),
    block_frames: num(raw.block_frames) ?? DEFAULT_LIMITS.block_frames,
    sample_rate: num(raw.sample_rate) ?? DEFAULT_LIMITS.sample_rate
  }
  return merged
}

/** 拉取上限；404/网络错误返回 default 来源 + 原因，不抛出（页面降级显示）。 */
export async function fetchLimits(client: ApiClient = new ApiClient()): Promise<LimitsResult> {
  try {
    const raw = await client.request<unknown>('GET', LIMITS_PATH, { timeoutMs: 8000 })
    return { limits: parseLimits(raw), source: 'server', reason: null }
  } catch (error) {
    const reason = error instanceof ApiError ? error.message : 'failed to read /api/limits'
    return { limits: { ...DEFAULT_LIMITS }, source: 'default', reason }
  }
}
