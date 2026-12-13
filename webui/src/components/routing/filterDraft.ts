/**
 * 交点滤波（分频）草稿的纯逻辑（2026-12-13 用户缺陷：显式启用开关）。
 *
 * 旧语义：**频率输入框空着 = 不启用**（隐式约定，见旧文案「留空表示不启用」）。
 * 用户明确不要这种隐式语义，要一个显式的「启用滤波 / 分频」开关：
 * - 开关关：不校验频率，照样允许应用；写盘仍是 `filter: null`（后端契约不变），
 *   但已填的频率 / 类型 / 算法要保留，下次打开还在；
 * - 开关开：频率必填；空着就报错拦住应用，不再拿「留空」当不启用。
 *
 * 本文件只做纯计算（不碰 DOM / i18n），返回错误码，由视图翻译成用户文案：
 * `hz_required` / `hz_invalid` / `hz_too_high` / `taps_invalid`。
 */
import type { RoutingFilter } from '../../api/routingMatrix.ts'

/** 滤波家族（FIR 用 LR4 的幅度目标 + 抽头数）。 */
export const FILTER_ALGOS = ['LR2', 'LR4', 'BW2', 'BW4', 'FIR'] as const
export const FIR_TYPE = 'LR4'
export const DEFAULT_TAPS = 1024

/** 交点滤波草稿：频率保留用户键入的原文（`type=number` 会把 `-` 之类中间态净化成空串）。 */
export interface FilterDraftState {
  /** 显式启用开关。 */
  enabled: boolean
  kind: 'low_cut' | 'high_cut'
  /** 频率原文（空串 = 还没填；启用时不再等于「不启用」）。 */
  hzText: string
  algo: string
  /** 抽头数原文（只有 algo=FIR 用）。 */
  tapsText: string
}

/** 关掉开关时保留下来、下次打开接着用的字段（不含 enabled）。 */
export type FilterDraftSnapshot = Pick<FilterDraftState, 'kind' | 'hzText' | 'algo' | 'tapsText'>

export type FilterDraftError = 'hz_required' | 'hz_invalid' | 'hz_too_high' | 'taps_invalid'

export interface FilterPayloadResult {
  ok: boolean
  /** 写入草稿的 filter（ok 且未启用时是 null；不 ok 时也恒为 null，调用方不得提交）。 */
  filter: RoutingFilter | null
  error?: FilterDraftError
}

/** 把已有滤波（daemon 回读 / 本地记录）还原成草稿；没有则 enabled=false 并沿用上次填过的值。 */
export function filterDraftFrom(filter: RoutingFilter | null, cached: FilterDraftSnapshot | null): FilterDraftState {
  const kind = filter?.kind ?? cached?.kind ?? 'low_cut'
  const algo = filter === null ? cached?.algo ?? 'LR4' : filter.mode === 'fir' ? 'FIR' : filter.filter_type
  return {
    enabled: filter !== null,
    kind,
    hzText: filter === null ? cached?.hzText ?? '' : String(filter.hz),
    algo,
    tapsText: filter?.taps === null || filter?.taps === undefined ? cached?.tapsText ?? String(DEFAULT_TAPS) : String(filter.taps)
  }
}

/** 把当前草稿里「要保留的值」存起来（开关关掉后下次打开要能看到）。 */
export function filterDraftSnapshot(draft: FilterDraftState): FilterDraftSnapshot {
  // 统一成字符串存：v-model + type=number 会给出 number，缓存里不要混类型。
  return { kind: draft.kind, hzText: String(draft.hzText ?? ''), algo: draft.algo, tapsText: String(draft.tapsText ?? '') }
}

/** 只改开关，其它字段原样保留（「关掉再开，频率还在」）。 */
export function withFilterEnabled(draft: FilterDraftState, enabled: boolean): FilterDraftState {
  return { ...draft, enabled }
}

/**
 * 草稿 → 写入 payload。
 *
 * - 开关关：直接 `filter: null`，**不校验**频率/抽头（空着、写着非法值都允许应用）；
 * - 开关开：频率必填且为正数、必须小于采样率一半（采样率未知时不做上限判断，不编数），
 *   FIR 还要正整数的抽头数。
 */
export function buildFilterPayload(
  draft: FilterDraftState,
  planRate: number | null
): FilterPayloadResult {
  if (!draft.enabled) {
    return { ok: true, filter: null }
  }
  // 视图里频率用 v-model 绑在 type=number 输入框上，Vue 会把可解析的值转成 number
  // （运行时 hzText 可能是 80 而不是 '80'）：纯函数这里统一按字符串处理，避免 .trim 抛 TypeError。
  const hzText = String(draft.hzText ?? '').trim()
  if (hzText === '') {
    return { ok: false, filter: null, error: 'hz_required' }
  }
  const hz = Number(hzText)
  if (!Number.isFinite(hz) || hz <= 0) {
    return { ok: false, filter: null, error: 'hz_invalid' }
  }
  if (planRate !== null && Number.isFinite(planRate) && hz >= planRate / 2) {
    return { ok: false, filter: null, error: 'hz_too_high' }
  }
  const isFir = draft.algo === 'FIR'
  let taps: number | null = null
  if (isFir) {
    const tapsText = String(draft.tapsText ?? '').trim()
    if (!/^\d+$/.test(tapsText) || Number(tapsText) <= 0) {
      return { ok: false, filter: null, error: 'taps_invalid' }
    }
    taps = Number(tapsText)
  }
  return {
    ok: true,
    filter: {
      kind: draft.kind,
      hz,
      filter_type: isFir ? FIR_TYPE : draft.algo,
      mode: isFir ? 'fir' : 'iir',
      taps
    }
  }
}
