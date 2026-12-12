/**
 * 第 5 步「应用」的门禁判定（D-06）。
 *
 * 背景：旧门禁要求 `job.result.plan !== null`。但 rt-host 真实测量 job 的 `result`
 * 按契约**恒为 null**（docs/API.md §7；daemon 的 rt_host_backend 不写 JobResult，
 * 只把测量证据写进 artifacts），于是「应用」对真实 job 永久灰掉，方案永远下发不了。
 *
 * 现门禁（不改后端契约）：**plan 工件存在** + `apply_state !== 'applied'`：
 * - 工件存在性用现有接口 GET /api/calibration/jobs/{id} 里已有的
 *   `artifacts[].name === 'plan.bin'` 判断（daemon 的 calibration/backend.rs::apply
 *   也是按 job 目录里的 plan.bin + compile 记录做 apply，语义一致）；
 * - 不满足时必须给出**具体原因码**，由页面用 i18n 显示在按钮旁（灰着不说 = 用户没法自救）。
 *
 * 回滚门禁（B1，2026-12-13）：回滚只能撤销**已应用**的方案 → `apply_state === 'applied'`。
 * 它与 apply 共用同一个 job 快照，所以放在同一处算：两个按钮必须同时依据 daemon 回读，
 * 不能一个看 props.job、另一个看本地回执（旧代码就是因此「应用后回滚永远灰」）。
 *
 * 不属于本模块：apply/rollback 的两阶段状态机（stores/calibration.ts 已有）。
 */
import type { CalibrationJob } from '../../api/calibration.ts'

/** daemon 在 job.artifacts 里登记的方案工件名（rt_host_backend::PLAN_ARTIFACT_NAME）。 */
export const PLAN_ARTIFACT_NAME = 'plan.bin'

/** 禁用原因（i18n 键，两种语言都必须有）。 */
export type ApplyBlockReasonKey =
  | 'calibration.review.blocked.noJob'
  | 'calibration.review.blocked.notSucceeded'
  | 'calibration.review.blocked.noPlan'
  | 'calibration.review.blocked.alreadyApplied'

/** 回滚禁用原因（i18n 键，两种语言都必须有）。 */
export type RollbackBlockReasonKey =
  | 'calibration.review.blocked.noJob'
  | 'calibrationEdit.rollback.blockedNotApplied'

export interface ApplyGateResult {
  /** true = 「应用」可点。 */
  canApply: boolean
  /** 不可点时的具体原因；可点时 null。 */
  reasonKey: ApplyBlockReasonKey | null
  /** true = 「回滚」可点（只有 daemon 回读的 apply_state === 'applied' 才允许）。 */
  canRollback: boolean
  /** 回滚不可点时的具体原因；可点时 null。 */
  rollbackReasonKey: RollbackBlockReasonKey | null
  /** plan 工件的 sha256（rt-host job 的 result.plan 恒 null，展示用它兜底）。 */
  planSha256: string | null
  /** plan 工件是否真的存在（= compile 产出了可 apply 的方案）。 */
  hasPlanArtifact: boolean
}

function artifactOf(job: CalibrationJob | null): { sha256: string | null } | null {
  if (job === null || !Array.isArray(job.artifacts)) {
    return null
  }
  for (const artifact of job.artifacts) {
    if (artifact.name === PLAN_ARTIFACT_NAME) {
      return { sha256: typeof artifact.sha256 === 'string' && artifact.sha256.length > 0 ? artifact.sha256 : null }
    }
  }
  return null
}

/** 纯函数：给定 job 详情返回 apply / rollback 的可点性与禁用原因。 */
export function applyGate(job: CalibrationJob | null): ApplyGateResult {
  const artifact = artifactOf(job)
  const hasPlanArtifact = artifact !== null
  const planSha256 = artifact === null ? null : artifact.sha256
  // 回滚门禁只认 daemon 的 apply_state：本地回执（lastApply）不算数。
  const canRollback = job !== null && job.apply_state === 'applied'
  const rollbackReasonKey: RollbackBlockReasonKey | null =
    job === null ? 'calibration.review.blocked.noJob' : canRollback ? null : 'calibrationEdit.rollback.blockedNotApplied'
  if (job === null) {
    return { canApply: false, reasonKey: 'calibration.review.blocked.noJob', canRollback, rollbackReasonKey, planSha256, hasPlanArtifact }
  }
  if (job.status !== 'succeeded') {
    return { canApply: false, reasonKey: 'calibration.review.blocked.notSucceeded', canRollback, rollbackReasonKey, planSha256, hasPlanArtifact }
  }
  if (job.apply_state === 'applied') {
    return { canApply: false, reasonKey: 'calibration.review.blocked.alreadyApplied', canRollback, rollbackReasonKey, planSha256, hasPlanArtifact }
  }
  if (!hasPlanArtifact) {
    return { canApply: false, reasonKey: 'calibration.review.blocked.noPlan', canRollback, rollbackReasonKey, planSha256, hasPlanArtifact }
  }
  return { canApply: true, reasonKey: null, canRollback, rollbackReasonKey, planSha256, hasPlanArtifact }
}
