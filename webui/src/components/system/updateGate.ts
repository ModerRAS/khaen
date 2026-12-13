/**
 * 「一键更新」按钮门禁（T48）。
 *
 * 为什么单独一个纯函数模块：与 components/system/engineGate.ts 同一风格——页面不靠
 * 「点一次被 4xx 学到」，而是先按 daemon 上报的能力/状态决定按钮能不能点，并把原因
 * （daemon 原文，不编）写在按钮旁边。
 *
 * 证据来源（全部来自 GET /api/update/status）：
 * - enabled=false + disabled_reason：更新开关被 KHAEN_UPDATE=0 关掉；
 * - capability.available=false + reason：宿主不能脱离生命周期执行（无 systemd-run / 非 Linux）；
 * - job（非终态）：已有任务在跑，任何写动作都 409 E_UPDATE_BUSY；
 * - latest=null：还没 check 过；
 * - update_available=false：已是最新（版本比较兜底，后端没算时前端自己比）；
 * - rollback.available=false：没有别的 release 可回滚（带 reason）。
 *
 * 纯函数，无 Vue/DOM 依赖，Node 单测直接覆盖。
 */
import {
  compareVersions,
  isNewerVersion,
  isTerminalStep,
  type UpdateJob,
  type UpdateStatus
} from '../../api/update.ts'

export type UpdateGateState = 'available' | 'blocked'

export type UpdateBlockKind =
  | 'disabled'
  | 'unsupported'
  | 'busy'
  | 'checking'
  | 'no_latest'
  | 'no_update'
  | 'no_rollback'
  | 'unknown'

export interface UpdateBlockReason {
  kind: UpdateBlockKind
  /** daemon 原文（job.step_label / disabled_reason / capability.reason / rollback.reason）；可为 null。 */
  detail: string | null
}

export interface UpdateGate {
  enabled: boolean
  state: UpdateGateState
  reason: UpdateBlockReason | null
}

export interface UpdateGates {
  capability: UpdateGate
  check: UpdateGate
  apply: UpdateGate
  rollback: UpdateGate
}

/** 正在执行的动作（与 stores/update.ts 的 UpdateAction 同义；这里独立声明保持纯函数）。 */
export type UpdateActionName = 'checking' | 'applying' | 'rolling_back' | null

export interface UpdateGateInput {
  status: UpdateStatus | null
  /** 首次读取状态在途。 */
  loading: boolean
  action: UpdateActionName
}

function available(): UpdateGate {
  return { enabled: true, state: 'available', reason: null }
}

function blocked(kind: UpdateBlockKind, detail: string | null = null): UpdateGate {
  return { enabled: false, state: 'blocked', reason: { kind, detail } }
}

/** 是否有任务正在跑（非终态）。 */
export function isJobRunning(job: UpdateJob | null | undefined): boolean {
  return job !== null && job !== undefined && !isTerminalStep(job.step)
}

/** 是否有可用新版：后端 update_available 或前端版本比较任一为真（都来自真实版本号）。 */
export function updateAvailable(status: UpdateStatus | null): boolean {
  if (status === null || status.latest === null) {
    return false
  }
  return status.update_available || isNewerVersion(status.latest.version, status.current.version)
}

/** 后端 progress -> 百分比整数（0..100）；没有 job 返回 null（前端不造进度）。 */
export function jobProgressPercent(job: UpdateJob | null | undefined): number | null {
  if (job === null || job === undefined || !Number.isFinite(job.progress)) {
    return null
  }
  return Math.round(Math.min(1, Math.max(0, job.progress)) * 100)
}

/** 成功后是否该提示刷新：daemon 已跑目标版本，而页面上的当前版本还是旧的。 */
export function shouldPromptReload(
  job: UpdateJob | null | undefined,
  currentVersion: string | null | undefined
): boolean {
  if (job === null || job === undefined || job.step !== 'succeeded') {
    return false
  }
  if (typeof job.target_version !== 'string' || job.target_version.trim().length === 0) {
    return false
  }
  if (typeof currentVersion !== 'string' || currentVersion.trim().length === 0) {
    return true
  }
  return compareVersions(job.target_version, currentVersion) !== 0
}

/** 步骤 -> i18n key（字面量集中在这里，i18n:check 会逐条校验存在性；未知 step 返回 null）。 */
export const STEP_LABEL_KEYS: Record<string, string> = {
  downloading: 'update.step.downloading',
  verifying: 'update.step.verifying',
  extracting: 'update.step.extracting',
  verifying_manifest: 'update.step.verifying_manifest',
  installing: 'update.step.installing',
  rolling_back: 'update.step.rolling_back',
  succeeded: 'update.step.succeeded',
  failed: 'update.step.failed',
  rolled_back: 'update.step.rolled_back'
}

export function stepLabelKey(step: string | null | undefined): string | null {
  if (typeof step !== 'string') {
    return null
  }
  return STEP_LABEL_KEYS[step] ?? null
}

function actionBusyReason(action: UpdateActionName): UpdateBlockReason | null {
  switch (action) {
    case 'checking':
      return { kind: 'checking', detail: null }
    case 'applying':
      return { kind: 'busy', detail: 'applying' }
    case 'rolling_back':
      return { kind: 'busy', detail: 'rolling_back' }
    default:
      return null
  }
}

/** 纯函数：四项门禁（capability/check/apply/rollback）。 */
export function updateGates(input: UpdateGateInput): UpdateGates {
  const status = input.status
  const capability: UpdateGate = (() => {
    if (status === null) {
      return input.loading ? blocked('checking') : blocked('unknown')
    }
    if (!status.enabled) {
      return blocked('disabled', status.disabled_reason)
    }
    if (!status.capability.available) {
      return blocked('unsupported', status.capability.reason)
    }
    return available()
  })()
  const job = status?.job ?? null
  const jobRunning = isJobRunning(job)
  const busy = actionBusyReason(input.action)

  const check: UpdateGate = (() => {
    if (capability.state === 'blocked') {
      return capability
    }
    if (busy !== null) {
      return blocked(busy.kind, busy.detail)
    }
    if (jobRunning) {
      return blocked('busy', job?.step_label ?? null)
    }
    return available()
  })()

  const apply: UpdateGate = (() => {
    if (capability.state === 'blocked') {
      return capability
    }
    if (busy !== null) {
      return blocked(busy.kind, busy.detail)
    }
    if (jobRunning) {
      return blocked('busy', job?.step_label ?? null)
    }
    if (status === null || status.latest === null) {
      return blocked('no_latest')
    }
    if (!updateAvailable(status)) {
      return blocked('no_update')
    }
    return available()
  })()

  const rollback: UpdateGate = (() => {
    if (capability.state === 'blocked') {
      return capability
    }
    if (busy !== null) {
      return blocked(busy.kind, busy.detail)
    }
    if (jobRunning) {
      return blocked('busy', job?.step_label ?? null)
    }
    if (status === null) {
      return blocked('unknown')
    }
    if (!status.rollback.available) {
      return blocked('no_rollback', status.rollback.reason)
    }
    return available()
  })()

  return { capability, check, apply, rollback }
}
