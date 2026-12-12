/**
 * 引擎启停（POST /api/system/engine）的能力门禁（B2，2026-12-13 审计）。
 *
 * 背景：默认部署没有 `KHAEN_ALLOW_ENGINE_CONTROL=1` 时，daemon 对 engine 端点回
 * **403 + code=unsupported + details.reason**。旧页面没有任何能力门禁：点一下会先
 * `prepareMode + commit`（真的改了模式配置），再在引擎那一步失败 —— 界面停在「半成功」。
 *
 * 为什么门禁要分来源：现有契约里**没有**专门的引擎能力字段（system/info 只报 restart，
 * meta 的 not_wired 也没有引擎），所以按证据强度拼：
 * 1. `system/info.engine.allowed === false`：daemon 明确说不行（最权威）；
 * 2. 本会话实测到的 `403 unsupported`：经验证据，比「没上报」强，也比乐观的 allowed=true 强；
 * 3. `system/info.engine.allowed === true`：daemon 明确说行；
 * 4. `/api/meta` 的 not_wired 条目 `op='engine.control'`：过渡方案，daemon 登记后自动生效；
 * 5. `/api/meta` 的 ops 含 `engine.control`：同上（wired）。
 * 都没有 -> `unknown`：不冒充可用，也不倒过来禁用（页面必须如实标注「daemon 未上报」）。
 *
 * 纯函数，无 Vue/DOM 依赖，Node 单测直接覆盖。
 */

/** 能力三态（与 stores/meta.ts 的 CapabilityState 同义；这里独立声明避免 api 层依赖 store）。 */
export type EngineControlState = 'wired' | 'not_wired' | 'unknown'

/** 结论来自哪里（UI 用来解释「为什么禁用」，不编造）。 */
export type EngineControlSource = 'info' | 'learned' | 'meta' | 'none'

export interface EngineControlCapability {
  state: EngineControlState
  /** daemon 原文原因（只有 not_wired 才有；wired / unknown 为 null）。 */
  reason: string | null
  source: EngineControlSource
}

export interface EngineControlInput {
  /** GET /api/system/info 的 engine 块（老 daemon 缺失 = null）。 */
  info: { allowed: boolean | null; reason: string | null } | null
  /** `metaOpState('engine.control')` 的结果。 */
  meta: EngineControlState
  /** `metaCapabilityReason({op:'engine.control'})` 的原因（可空）。 */
  metaReason: string | null
  /** 本会话从 403 unsupported 学到的 daemon 原文原因（没学到 = null）。 */
  learnedDenialReason: string | null
}

function trimmed(value: string | null): string | null {
  if (value === null) {
    return null
  }
  const text = value.trim()
  return text.length > 0 ? text : null
}

/** 纯函数：按证据强度决定引擎启停能不能点。 */
export function engineControlCapability(input: EngineControlInput): EngineControlCapability {
  const info = input.info
  if (info !== null && info.allowed === false) {
    return { state: 'not_wired', reason: trimmed(info.reason), source: 'info' }
  }
  const learned = trimmed(input.learnedDenialReason)
  if (learned !== null) {
    return { state: 'not_wired', reason: learned, source: 'learned' }
  }
  if (info !== null && info.allowed === true) {
    return { state: 'wired', reason: null, source: 'info' }
  }
  if (input.meta === 'not_wired') {
    return { state: 'not_wired', reason: trimmed(input.metaReason), source: 'meta' }
  }
  if (input.meta === 'wired') {
    return { state: 'wired', reason: null, source: 'meta' }
  }
  return { state: 'unknown', reason: null, source: 'none' }
}

/** 403 是否是「引擎控制被策略关掉」（daemon 用 code=unsupported；其它 403 是 CSRF/会话问题）。 */
export function isEnginePolicyDenial(error: { status: number; code: string }): boolean {
  return error.status === 403 && error.code === 'unsupported'
}

/**
 * 从 403 的 ApiError 里取 daemon 原文原因（details.reason 优先，退回 message）。
 * 只用于展示与「本会话已学到」的标记；取不到就返回 null（页面回退通用文案）。
 */
export function daemonReason(cause: { message: string; details: unknown }): string | null {
  const details = cause.details
  if (typeof details === 'object' && details !== null && !Array.isArray(details)) {
    const reason = (details as Record<string, unknown>).reason
    if (typeof reason === 'string' && reason.trim().length > 0) {
      return reason.trim()
    }
  }
  return trimmed(cause.message)
}
