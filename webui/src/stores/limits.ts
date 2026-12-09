/**
 * 上限状态（API-SPEC v13 §3.16）：GET /api/limits 的唯一来源 + 60s 缓存。
 *
 * 纪律：页面**不得硬编码**上限；这里的 value 在 source='default' 时必须提示
 * 「上限未上报，使用内置默认值」，不许当成后端值对外宣称。
 */
import { reactive } from 'vue'
import { DEFAULT_LIMITS, fetchLimits, LIMITS_TTL_MS, type DaemonLimits, type LimitsResult } from '@/api/limits.ts'

export interface LimitsState {
  data: DaemonLimits | null
  source: LimitsResult['source'] | null
  reason: string | null
  phase: 'idle' | 'loading' | 'ready'
  loadedAt: number | null
}

export function createInitialLimitsState(): LimitsState {
  return { data: null, source: null, reason: null, phase: 'idle', loadedAt: null }
}

export const limitsState = reactive<LimitsState>(createInitialLimitsState())

let inflight: Promise<void> | null = null

/** 读取上限：命中 60s 缓存直接返回；并发调用合并为一次请求。 */
export async function ensureLimits(force = false): Promise<void> {
  const fresh = limitsState.loadedAt !== null && Date.now() - limitsState.loadedAt < LIMITS_TTL_MS
  if (!force && limitsState.phase === 'ready' && fresh) return
  if (inflight) return inflight
  limitsState.phase = 'loading'
  inflight = (async () => {
    const result = await fetchLimits()
    limitsState.data = result.limits
    limitsState.source = result.source
    limitsState.reason = result.reason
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

/** 测试用：重置状态。 */
export function resetLimits(): void {
  Object.assign(limitsState, createInitialLimitsState())
  inflight = null
}
