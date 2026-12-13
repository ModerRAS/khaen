/**
 * 静音恢复状态（T44）：读 `/api/status` 的 §14 加法字段（后端见 docs/API.md §14，T42）。
 *
 * 为什么单独一个模块而不是并进 api/status.ts：
 * - api/status.ts 是「概览页唯一数据源」，按 khaen-status/v1 全字段严格校验，任一字段畸形就整体
 *   invalid_response；音量页只想知道「重启后静音有没有恢复」，旧 daemon（没有 §14 字段）不该让
 *   音量页报错，所以这里**宽容解析**：字段缺失 / 类型不对一律 null（页面显示「未上报」）；
 * - 这些字段只给音量页读一块事实，不参与概览页的判定，放独立模块可单独单测、不牵动严格契约。
 *
 * 纪律：
 * - **只读**：这里不发任何控制 op、不改静音状态（恢复是 daemon 看门狗的事，前端只显示事实）；
 * - 不把 null 折成 false、不猜「大概没静音」（D-008）；拿不到就 null + 页面「未上报」；
 * - `desired_mute` 是**用户意图**（model.json 持久值），`actual_mute` 是 rt-host 自报的**实测**，
 *   两件事分开给，不混成一个值；
 * - `restore_state` 是后端稳定字符串（restored / pending / blocked / failed / disabled）；
 *   未知取值原样透传，前端不另造枚举、不猜测含义；
 * - 网络 / 会话错误照旧抛 ApiError，页面原样显示 daemon 的 code + message（不写「未知错误」）。
 */
import { ApiClient, ApiError } from './client.ts'

/** 端点：与概览页同一个只读聚合端点（docs/API.md §3 / §14）。 */
export const MUTE_RESTORE_STATUS_PATH = '/api/status'

/** 读取超时（毫秒）：与概览页轮询的超时一致。 */
export const MUTE_RESTORE_STATUS_TIMEOUT_MS = 8000

/** 后端定义的 restore_state 取值（docs/API.md §14；未知值不在其中，页面原样显示）。 */
export const RESTORE_STATES = ['restored', 'pending', 'blocked', 'failed', 'disabled'] as const

export type RestoreState = (typeof RESTORE_STATES)[number]

/**
 * 一次静音恢复读数的展示模型。
 *
 * 除 mismatch 外全部字段 null = 后端没有上报该字段（旧 daemon / 字段被删）；
 * 页面不得把 null 当成 false / 0，也不得用默认值冒充「已恢复」。
 */
export interface MuteRestoreView {
  /** 持久化的用户意图（null = 用户从没表过态，重启后保持 fail-closed 静音）。 */
  desiredMute: boolean | null
  /** rt-host 自报的静音状态（与顶层 muted 同源；拿不到为 null）。 */
  actualMute: boolean | null
  /** 恢复状态机结论（后端稳定字符串；未上报为 null）。 */
  restoreState: string | null
  /** blocked / failed 的真实原因（后端原文，页面原样显示）。 */
  blockedReason: string | null
  /** 这一轮恢复发过几次请求（failed 时后端报实际值）。 */
  attempts: number | null
  /** 最近一次尝试恢复的时间（RFC3339；未上报为 null）。 */
  lastAttemptAt: string | null
  /** 最近一次成功恢复的时间（RFC3339；没恢复过为 null）。 */
  restoredAt: string | null
  /** daemon 给的人的说明（后端英文原文，页面按「daemon 说明」展示）。 */
  detail: string | null
  /** 期望静音与实测不一致（两者都已知且不同）：页面据此说明「期望静音≠当前状态」。 */
  mismatch: boolean
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function invalidResponse(detail: string): ApiError {
  return new ApiError({
    status: 0,
    code: 'invalid_response',
    message: 'GET /api/status response is not usable: ' + detail
  })
}

function boolOrNull(value: unknown): boolean | null {
  return typeof value === 'boolean' ? value : null
}

/** 非空字符串（去掉首尾空白）；null / 空白 / 非字符串 = 未上报。 */
function textOrNull(value: unknown): string | null {
  if (typeof value !== 'string') {
    return null
  }
  const text = value.trim()
  return text.length > 0 ? text : null
}

/** 非负整数（attempts 之类）；非有限 / 负数 / 非数字 = 未上报。 */
function countOrNull(value: unknown): number | null {
  if (typeof value !== 'number' || !Number.isFinite(value) || value < 0) {
    return null
  }
  return Math.trunc(value)
}

/**
 * 校验并归一化 `/api/status` 响应里与静音恢复有关的字段。
 *
 * 宽容策略（与 api/status.ts 的严格校验相反的取舍，理由见模块注释）：
 * - 响应体不是 JSON 对象 -> ApiError(invalid_response)（这已经是坏响应，不假装成功）；
 * - 单个字段缺失 / 类型不对 -> null（= 未上报），不影响其它字段；
 * - 顶层四个字段优先，`mute_restore` 对象是同一份数据，作为回退来源（后端同时给两份）。
 */
export function parseMuteRestoreStatus(raw: unknown): MuteRestoreView {
  if (!isRecord(raw)) {
    throw invalidResponse('body must be a JSON object')
  }
  const nested = isRecord(raw.mute_restore) ? raw.mute_restore : {}
  const desiredMute = boolOrNull(raw.desired_mute) ?? boolOrNull(nested.desired_mute)
  const actualMute = boolOrNull(raw.actual_mute) ?? boolOrNull(nested.actual_mute)
  const restoreState = textOrNull(raw.restore_state) ?? textOrNull(nested.restore_state)
  const blockedReason = textOrNull(raw.blocked_reason) ?? textOrNull(nested.blocked_reason)
  return {
    desiredMute,
    actualMute,
    restoreState,
    blockedReason,
    attempts: countOrNull(nested.attempts),
    lastAttemptAt: textOrNull(nested.last_attempt_at),
    restoredAt: textOrNull(nested.restored_at),
    detail: textOrNull(nested.detail),
    mismatch: desiredMute !== null && actualMute !== null && desiredMute !== actualMute
  }
}

/** 读一次静音恢复状态（只读；失败抛 ApiError，由页面原样展示 daemon 原文）。 */
export async function fetchMuteRestoreStatus(
  client: ApiClient = new ApiClient()
): Promise<MuteRestoreView> {
  const raw = await client.get<unknown>(MUTE_RESTORE_STATUS_PATH, {
    timeoutMs: MUTE_RESTORE_STATUS_TIMEOUT_MS
  })
  return parseMuteRestoreStatus(raw)
}
