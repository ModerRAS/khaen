/**
 * 结构化安全故障（rt-host control status / cal_status 顶层 `fault`；契约 docs/CONTRACTS.md B.1.1）。
 *
 * 为什么单独成模块：`/api/status` 顶层 fault 与校准 job 详情（【加法】字段）是同一个形状，
 * UI 需要同一套「如实展示」规则。恢复语义（能不能自动恢复 / 该做什么 / 能否被校准绕过）由后端给，
 * 前端只翻译，不自己推断，也不把「可恢复」写成「已恢复」。
 *
 * 纪律：
 * - 解析**宽容**：未知枚举值原样透传（不猜含义）；缺字段 = null（UI 显示「—」）；叶子类型不符也按 null
 *   处理（不因一个加数字段异常就让整页报错）；只有「fault 既不是 null 也不是对象」这种整体畸形才进
 *   malformed —— 明确告知无法解析，绝不假装「没有故障」。
 * - 四种视图状态必须分开：reported（有锁存故障）/ none（后端明确上报 null = 无锁存故障）/
 *   unreported（后端没给这个字段，旧 rt-host 或 file 回退）/ malformed（给了但结构不对）。
 *   「未上报」不等于「无故障」。
 * - `recoverable` 只是 `recoverability` 的布尔投影；`calibration_bypassable` 只对
 *   scope=input + action=enter_calibration_or_resume_input 为 true，均原样透传，不二次推导。
 */
import type { TruthKind } from '../types/ui.ts'

/** `scope` 已知取值 -> i18n 键（未知值原样显示，不加猜测）。 */
export const FAULT_SCOPE_KEYS: Record<string, string> = {
  input: 'fault.scope.input',
  output: 'fault.scope.output',
  processor: 'fault.scope.processor',
  device: 'fault.scope.device',
  plan: 'fault.scope.plan',
  config: 'fault.scope.config'
}

/** `recoverability` 已知取值 -> i18n 键。 */
export const FAULT_RECOVERABILITY_KEYS: Record<string, string> = {
  automatic: 'fault.recoverability.automatic',
  control_plane: 'fault.recoverability.controlPlane',
  restart_required: 'fault.recoverability.restartRequired',
  hardware_required: 'fault.recoverability.hardwareRequired'
}

/** `recoverability` 的人话解释（「谁能让故障消失」）。 */
export const FAULT_RECOVERABILITY_HINT_KEYS: Record<string, string> = {
  automatic: 'fault.recoverabilityHint.automatic',
  control_plane: 'fault.recoverabilityHint.controlPlane',
  restart_required: 'fault.recoverabilityHint.restartRequired',
  hardware_required: 'fault.recoverabilityHint.hardwareRequired'
}

/** `action` 已知取值 -> i18n 键。 */
export const FAULT_ACTION_KEYS: Record<string, string> = {
  enter_calibration_or_resume_input: 'fault.action.enterCalibrationOrResumeInput',
  retry_device: 'fault.action.retryDevice',
  reload_plan: 'fault.action.reloadPlan',
  restart_process: 'fault.action.restartProcess',
  manual_only: 'fault.action.manualOnly'
}

/** 后端上报的一条结构化故障（字段缺失为 null，不补默认值）。 */
export interface FaultRecord {
  /** 稳定原因枚举（underrun / overrun / processor_fault / commit_failed / internal）；未知值原样保留。 */
  reason: string | null
  /** 故障归属：input / output / processor / device / plan / config。 */
  scope: string | null
  /** 恢复类别：automatic / control_plane / restart_required / hardware_required。 */
  recoverability: string | null
  /** recoverability 的布尔投影（automatic/control_plane = true）。 */
  recoverable: boolean | null
  /** 推荐动作：enter_calibration_or_resume_input / retry_device / reload_plan / restart_process / manual_only。 */
  action: string | null
  /** 仅 scope=input 且 action=enter_calibration_or_resume_input 时为 true。 */
  calibration_bypassable: boolean | null
  /** 首次发现的块号；null = 未上报。 */
  block: number | null
  /** 人读描述（后端原文，不承诺稳定，不做本地化）。 */
  message: string | null
}

/** 故障视图：四种状态分开，避免把「没报」当成「没有故障」。 */
export type FaultView =
  | { status: 'reported'; record: FaultRecord }
  | { status: 'none' }
  | { status: 'unreported'; reason: string | null }
  | { status: 'malformed'; detail: string }

export interface FaultParseOptions {
  /** 字段路径（畸形文案用；默认 'fault'）。 */
  path?: string
  /** 后端给出的「为什么没有该字段」原因（/api/status 的 reasons.fault）。 */
  reason?: string | null
}

function readString(record: Record<string, unknown>, field: string): string | null {
  const value = record[field]
  return typeof value === 'string' && value.length > 0 ? value : null
}

function readBoolean(record: Record<string, unknown>, field: string): boolean | null {
  const value = record[field]
  return typeof value === 'boolean' ? value : null
}

function readNumber(record: Record<string, unknown>, field: string): number | null {
  const value = record[field]
  return typeof value === 'number' && Number.isFinite(value) ? value : null
}

/**
 * 宽容解析：`undefined`（字段缺失）-> unreported；`null`（后端明确无故障）-> none；
 * 对象 -> reported（叶子类型不符按 null）；其它 -> malformed。永不抛异常。
 */
export function parseFaultView(value: unknown, options: FaultParseOptions = {}): FaultView {
  const path = options.path ?? 'fault'
  if (value === null) {
    return { status: 'none' }
  }
  if (value === undefined) {
    return { status: 'unreported', reason: options.reason ?? null }
  }
  if (typeof value !== 'object' || Array.isArray(value)) {
    return { status: 'malformed', detail: path + ' must be an object or null' }
  }
  const record = value as Record<string, unknown>
  return {
    status: 'reported',
    record: {
      reason: readString(record, 'reason'),
      scope: readString(record, 'scope'),
      recoverability: readString(record, 'recoverability'),
      recoverable: readBoolean(record, 'recoverable'),
      action: readString(record, 'action'),
      calibration_bypassable: readBoolean(record, 'calibration_bypassable'),
      block: readNumber(record, 'block'),
      message: readString(record, 'message')
    }
  }
}

/** 已知枚举值 -> i18n 键；未知（或缺失）返回 null，调用方原样显示后端值。 */
export function faultLabelKey(map: Record<string, string>, value: string | null | undefined): string | null {
  if (typeof value !== 'string' || value.length === 0) {
    return null
  }
  return Object.prototype.hasOwnProperty.call(map, value) ? map[value] : null
}

export function faultScopeKey(scope: string | null | undefined): string | null {
  return faultLabelKey(FAULT_SCOPE_KEYS, scope)
}

export function faultRecoverabilityKey(recoverability: string | null | undefined): string | null {
  return faultLabelKey(FAULT_RECOVERABILITY_KEYS, recoverability)
}

export function faultActionKey(action: string | null | undefined): string | null {
  return faultLabelKey(FAULT_ACTION_KEYS, action)
}

/** `recoverable` 布尔 -> i18n 键（文案必须说「可恢复」而不是「已恢复」）。 */
export function faultRecoverableKey(value: boolean | null | undefined): string | null {
  if (value === null || value === undefined) {
    return null
  }
  return value ? 'fault.recoverable.yes' : 'fault.recoverable.no'
}

/** `calibration_bypassable` 布尔 -> i18n 键。 */
export function faultBypassKey(value: boolean | null | undefined): string | null {
  if (value === null || value === undefined) {
    return null
  }
  return value ? 'fault.bypass.yes' : 'fault.bypass.no'
}

/**
 * 故障面板自身的真实性徽标：
 * - reported / none 都是后端明确上报的事实 -> 实测（actual）；
 * - unreported / malformed -> 未上报（unreported），不冒充实测，也不冒充「无故障」。
 */
export function faultTruthKind(view: FaultView): TruthKind {
  return view.status === 'reported' || view.status === 'none' ? 'actual' : 'unreported'
}
