/**
 * 上限状态（API-SPEC v13 §3.16）：GET /api/limits 的唯一来源 + 60s 缓存。
 *
 * 纪律（D-12）：
 * - 页面**不得硬编码**上限；value 在 source='default' 时必须提示「上限来自默认值，读取失败：{reason}」，
 *   不许当成后端值对外宣称；
 * - 读取失败时 **error 原样保留**（ApiError：code / status / details 都在），页面能显示原因，
 *   上层也能按 401/403/超时决定后续动作——不是只留一行字符串；
 * - 请求走共享 client（apiClient）：带会话/CSRF/401 跳登录与 403 刷新重试；
 *   默认 new ApiClient() 不带 csrf，也不触发 onUnauthorized，等于绕过统一出口。
 */
import { reactive } from 'vue'
import { ApiError } from '../api/client.ts'
import { DEFAULT_LIMITS, fetchLimits, LIMITS_TTL_MS, type DaemonLimits, type LimitsResult } from '../api/limits.ts'
import { apiClient } from './session.ts'

export interface LimitsState {
  data: DaemonLimits | null
  source: LimitsResult['source'] | null
  reason: string | null
  /** 读取失败的错误对象（成功为 null）。 */
  error: ApiError | null
  phase: 'idle' | 'loading' | 'ready'
  loadedAt: number | null
}

export function createInitialLimitsState(): LimitsState {
  return { data: null, source: null, reason: null, error: null, phase: 'idle', loadedAt: null }
}

export const limitsState = reactive<LimitsState>(createInitialLimitsState())

let inflight: Promise<void> | null = null

/**
 * 读取上限：命中 60s 缓存直接返回；并发调用合并为一次请求。
 *
 * client 默认用共享 apiClient（会话/CSRF/401 统一处理）；单测可注入假 client。
 */
export async function ensureLimits(force = false, client = apiClient): Promise<void> {
  const fresh = limitsState.loadedAt !== null && Date.now() - limitsState.loadedAt < LIMITS_TTL_MS
  if (!force && limitsState.phase === 'ready' && fresh) return
  if (inflight) return inflight
  limitsState.phase = 'loading'
  inflight = (async () => {
    const result = await fetchLimits(client)
    limitsState.data = result.limits
    limitsState.source = result.source
    limitsState.reason = result.reason
    limitsState.error = result.error
    limitsState.loadedAt = Date.now()
    limitsState.phase = 'ready'
  })().finally(() => {
    inflight = null
  })
  return inflight
}

/** 当前可用上限（未加载时给内置默认值；调用方应配合 limitsState.source 标注来源）。 */
export function limitsValue(): DaemonLimits {
  return limitsState.data ?? DEFAULT_LIMITS
}

/** 来源说明：'server' = 后端上报；'default' = 读取失败，用内置默认值（页面必须显示原因）。 */
export function limitsFromDefault(): boolean {
  return limitsState.source === 'default'
}

/** 测试用：重置状态。 */
export function resetLimits(): void {
  Object.assign(limitsState, createInitialLimitsState())
  inflight = null
}
