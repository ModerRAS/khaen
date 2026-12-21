/**
 * GET /api/limits —— 上限的唯一来源（API-SPEC v37 §3.16，daemon 7c9151b）。
 *
 * 纪律：
 * - 前端**不得硬编码**这些数值；静态上限拿不到时用 DEFAULT_LIMITS 兜底并把 source 标成 'default'，
 *   页面必须显示「上限未上报，使用内置默认值」，不许伪装成后端值；
 * - **运行期字段（block_frames / sample_rate / crossover_latency_ms）随快照可能为 null**：
 *   这时保留 null，绝不回落到默认 48000 / 128 —— 那是编数据；
 * - 缓存 60s（页面切换不重复打接口）；
 * - 结构不合法 → ApiError(invalid_response)，不当成"能力齐全"。
 */
import { ApiClient, ApiError } from './client.ts'

export const LIMITS_PATH = '/api/limits'
export const LIMITS_TTL_MS = 60_000

export type CrossoverMode = 'iir' | 'fir'
/** 分频类型（daemon 的 FilterType::ALL；iir 可用集合见 crossover_types_by_mode）。 */
export type CrossoverSlopeType =
  | 'LR2' | 'LR4' | 'LR6' | 'LR8'
  | 'BW1' | 'BW2' | 'BW3' | 'BW4' | 'BW5' | 'BW6' | 'BW7' | 'BW8'

export interface DaemonLimits {
  /** model.json 的 schema 常量（判断模型兼容性，不必再拉 /api/routing）。 */
  model_schema: string | null
  max_plan_bytes: number
  max_coefficients: number
  max_matrix_cells: number
  max_matrix_taps_per_cell: number
  max_latency_samples: number
  max_lanes: number
  max_input_channels: number
  max_dac_channels: number
  max_delay_ms: number
  min_level_db: number
  max_level_db: number
  min_cell_gain_db: number
  max_cell_gain_db: number
  crossover_modes: string[]
  crossover_types: string[]
  /** 模式 → 允许的类型（iir 目前只有 LR2/LR4/BW2/BW4；fir 有 12 个）。 */
  crossover_types_by_mode: Record<string, string[]>
  crossover_taps_min: number
  crossover_taps_max: number
  crossover_taps_default: number
  crossover_taps_options: number[]
  /** taps → ms 对照（按当前 plan_rate 算）；拿不到采样率时为 null + reasons。 */
  crossover_latency_ms: Record<string, number> | null
  block_frames: number | null
  sample_rate: number | null
  reasons: Record<string, string>
}

/** 内置默认值：**只用于后端没有 /api/limits 的降级显示**，且运行期字段保持 null。 */
export const DEFAULT_LIMITS: DaemonLimits = {
  model_schema: null,
  max_plan_bytes: 4194304,
  max_coefficients: 1_000_000,
  max_matrix_cells: 65536,
  max_matrix_taps_per_cell: 4096,
  max_latency_samples: 16384,
  max_lanes: 32,
  max_input_channels: 256,
  max_dac_channels: 64,
  max_delay_ms: 50,
  min_level_db: -30,
  max_level_db: 10,
  min_cell_gain_db: -60,
  max_cell_gain_db: 0,
  crossover_modes: ['iir', 'fir'],
  crossover_types: ['LR2', 'LR4', 'LR6', 'LR8', 'BW1', 'BW2', 'BW3', 'BW4', 'BW5', 'BW6', 'BW7', 'BW8'],
  crossover_types_by_mode: {
    iir: ['LR2', 'LR4', 'BW2', 'BW4'],
    fir: ['LR2', 'LR4', 'LR6', 'LR8', 'BW1', 'BW2', 'BW3', 'BW4', 'BW5', 'BW6', 'BW7', 'BW8']
  },
  crossover_taps_min: 8,
  crossover_taps_max: 4096,
  crossover_taps_default: 1024,
  crossover_taps_options: [512, 1024, 2048, 4096],
  crossover_latency_ms: null,
  block_frames: null,
  sample_rate: null,
  reasons: {}
}

export interface LimitsResult {
  limits: DaemonLimits
  /** server = 后端上报；default = 后端未接入，用的内置值。 */
  source: 'server' | 'default'
  /**
   * 失败原因（`code · message`，daemon 原始文本）。source='default' 时页面必须显示
   * 「上限来自默认值，读取失败：…」，不把内置值当成设备能力（D-12）。
   */
  reason: string | null
  /**
   * 失败对象（ApiError，保留 code / status / details）——**调用方要能拿到错误本身**，
   * 不是只有一行字符串：401 跳登录、403 刷新会话、超时重试都由上层决定。成功时为 null。
   */
  error: ApiError | null
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function num(value: unknown): number | null {
  return typeof value === 'number' && Number.isFinite(value) ? value : null
}

function str(value: unknown): string | null {
  return typeof value === 'string' && value.length > 0 ? value : null
}

function numArray(value: unknown): number[] {
  return Array.isArray(value)
    ? value.filter((item): item is number => typeof item === 'number' && Number.isFinite(item))
    : []
}

function strArray(value: unknown): string[] {
  return Array.isArray(value)
    ? value.filter((item): item is string => typeof item === 'string' && item.length > 0)
    : []
}

function typesByMode(value: unknown): Record<string, string[]> {
  if (!isRecord(value)) {
    return {}
  }
  const out: Record<string, string[]> = {}
  for (const [mode, types] of Object.entries(value)) {
    out[mode] = strArray(types)
  }
  return out
}

function latencyTable(value: unknown): Record<string, number> | null {
  if (!isRecord(value)) {
    return null
  }
  const out: Record<string, number> = {}
  for (const [taps, ms] of Object.entries(value)) {
    const parsed = num(ms)
    if (parsed !== null) {
      out[taps] = parsed
    }
  }
  return Object.keys(out).length > 0 ? out : null
}

function reasonsOf(value: unknown): Record<string, string> {
  if (!isRecord(value)) {
    return {}
  }
  const out: Record<string, string> = {}
  for (const [key, text] of Object.entries(value)) {
    const parsed = str(text)
    if (parsed !== null) {
      out[key] = parsed
    }
  }
  return out
}

/**
 * 解析 /api/limits 回执。
 * 静态上限缺字段时用默认值补齐（来源仍是 server，因为其余字段确实来自后端）；
 * 运行期字段缺失 → 保持 null，不编数值。
 */
export function parseLimits(raw: unknown): DaemonLimits {
  if (!isRecord(raw)) {
    throw new ApiError({ status: 0, code: 'invalid_response', message: '/api/limits response is not an object' })
  }
  const modes = strArray(raw.crossover_modes)
  const types = strArray(raw.crossover_types)
  const byMode = typesByMode(raw.crossover_types_by_mode)
  const options = numArray(raw.crossover_taps_options)
  return {
    model_schema: str(raw.model_schema) ?? DEFAULT_LIMITS.model_schema,
    max_plan_bytes: num(raw.max_plan_bytes) ?? DEFAULT_LIMITS.max_plan_bytes,
    max_coefficients: num(raw.max_coefficients) ?? DEFAULT_LIMITS.max_coefficients,
    max_matrix_cells: num(raw.max_matrix_cells) ?? DEFAULT_LIMITS.max_matrix_cells,
    max_matrix_taps_per_cell: num(raw.max_matrix_taps_per_cell) ?? DEFAULT_LIMITS.max_matrix_taps_per_cell,
    max_latency_samples: num(raw.max_latency_samples) ?? DEFAULT_LIMITS.max_latency_samples,
    max_lanes: num(raw.max_lanes) ?? DEFAULT_LIMITS.max_lanes,
    max_input_channels: num(raw.max_input_channels) ?? DEFAULT_LIMITS.max_input_channels,
    max_dac_channels: num(raw.max_dac_channels) ?? DEFAULT_LIMITS.max_dac_channels,
    max_delay_ms: num(raw.max_delay_ms) ?? DEFAULT_LIMITS.max_delay_ms,
    min_level_db: num(raw.min_level_db) ?? DEFAULT_LIMITS.min_level_db,
    max_level_db: num(raw.max_level_db) ?? DEFAULT_LIMITS.max_level_db,
    min_cell_gain_db: num(raw.min_cell_gain_db) ?? DEFAULT_LIMITS.min_cell_gain_db,
    max_cell_gain_db: num(raw.max_cell_gain_db) ?? DEFAULT_LIMITS.max_cell_gain_db,
    crossover_modes: modes.length > 0 ? modes : DEFAULT_LIMITS.crossover_modes,
    crossover_types: types.length > 0 ? types : DEFAULT_LIMITS.crossover_types,
    crossover_types_by_mode:
      Object.keys(byMode).length > 0 ? byMode : DEFAULT_LIMITS.crossover_types_by_mode,
    crossover_taps_min: num(raw.crossover_taps_min) ?? DEFAULT_LIMITS.crossover_taps_min,
    crossover_taps_max: num(raw.crossover_taps_max) ?? DEFAULT_LIMITS.crossover_taps_max,
    crossover_taps_default: num(raw.crossover_taps_default) ?? DEFAULT_LIMITS.crossover_taps_default,
    crossover_taps_options: options.length > 0 ? options : DEFAULT_LIMITS.crossover_taps_options,
    // 运行期字段：null 就是 null，不回落。
    crossover_latency_ms: latencyTable(raw.crossover_latency_ms),
    block_frames: num(raw.block_frames),
    sample_rate: num(raw.sample_rate),
    reasons: reasonsOf(raw.reasons)
  }
}

/** 某模式下可选的分频类型（拿不到 by_mode 时退回全集，但调用方应标注来源）。 */
export function crossoverTypesFor(limits: DaemonLimits, mode: CrossoverMode): string[] {
  const listed = limits.crossover_types_by_mode[mode]
  if (Array.isArray(listed) && listed.length > 0) {
    return listed
  }
  return limits.crossover_types
}

/**
 * taps → ms（**单侧估算**）。
 *
 * 只对“某通道只开 HPF 或只开 LPF”成立。同一通道 hpf 与 lpf 同时存在时，两侧 FIR 卷积后长度是
 * `2*taps-1`、群延迟近似翻倍（seed 实例：hpf 80 + lpf 20000 + 1024 taps → 2047 系数、D=1023）。
 * **实际每通道延迟以 channels[].attr.latency_ms 为准**，本函数只用于单侧估算或展示上限。
 */
export function crossoverLatencyMs(limits: DaemonLimits, taps: number): number | null {
  const table = limits.crossover_latency_ms
  if (table === null) {
    return null
  }
  const hit = table[String(taps)]
  return typeof hit === 'number' && Number.isFinite(hit) ? hit : null
}

/**
 * 拉取上限；404/503/网络错误返回 default 来源 + **原因 + 错误对象**，不抛出（页面降级显示）。
 *
 * D-12：失败绝不能伪装成「内置默认上限就是设备能力」。reason 带 daemon 原始 code + message，
 * error 原样带回（401/403/超时由上层决定怎么处理）；页面必须显示「上限来自默认值，读取失败：…」。
 * 注意默认 client 没有会话/CSRF，调用方应传共享 client（stores/limits.ts 已传 apiClient）。
 */
export async function fetchLimits(client: ApiClient = new ApiClient()): Promise<LimitsResult> {
  try {
    const raw = await client.request<unknown>('GET', LIMITS_PATH, { timeoutMs: 8000 })
    return { limits: parseLimits(raw), source: 'server', reason: null, error: null }
  } catch (error) {
    if (error instanceof ApiError) {
      const code = error.code.length > 0 ? error.code : 'http_' + String(error.status)
      const reason = error.message.length > 0 ? code + ' · ' + error.message : code
      return { limits: { ...DEFAULT_LIMITS }, source: 'default', reason, error }
    }
    const message = error instanceof Error && error.message.length > 0 ? error.message : 'failed to read /api/limits'
    return { limits: { ...DEFAULT_LIMITS }, source: 'default', reason: message, error: null }
  }
}
