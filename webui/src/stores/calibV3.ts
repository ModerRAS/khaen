/**
 * 校准四步（V3）store：测量 job + 按组目标曲线。
 *
 * 数据纪律：
 * - 组只来自 GET /api/calibration/groups（前端不硬编码；unavailable 时原样展示 reasons）；
 * - 测量进度/阶段/产物全部来自后端 job 与 report.json（progress 缺失时不画假进度条）；
 * - 目标曲线保存后必须回读（detail/summary 全部来自服务端回执，不本地拼 sha/boost）；
 * - E_TARGET_CURVE_INVALID 的 details.reason/field/detail 原样放进 rejection，页面不翻译、不改写。
 *
 * 可测试性：createCalibV3Controller(state, deps) 注入 api 与定时器；模块底部用共享 ApiClient 组装单例。
 */
import { reactive } from 'vue'
import { apiClient } from './session.ts'
import { classifyCalibrationError, type CalibrationErrorInfo } from '../api/calibration.ts'
import {
  CALIB_V3_SOLVE_JOB_KIND,
  CALIB_V3_SOLVE_SOLUTION_ARTIFACT,
  createCalibV3Api,
  curveRejection,
  daemonErrorFrom,
  findReportArtifact,
  parseMeasureReport,
  parseSolution,
  type CalibV3Api,
  type CalibV3CurveDetail,
  type CalibV3CurvePoint,
  type CalibV3CurveRejection,
  type CalibV3CurveSummary,
  type CalibV3CurvesResponse,
  type CalibV3GroupsResponse,
  type CalibV3MeasureJobRequest,
  type CalibV3MeasureReport,
  type CalibV3Solution,
  type CalibV3SolveApplyError,
  type CalibV3CompareResponse,
  type CalibV3SolveInputsEcho,
  type CalibV3RollbackReceipt,
  type CalibV3SolveJobDetail,
  type CalibV3SolveJobRequest,
  type CalibV3SolveSummary
} from '../api/calibV3.ts'
import type { CalibrationApplyOutcome, CalibrationJob, CalibrationRollbackOutcome } from '../api/calibration.ts'
import {
  CURVE_GRID_HZ,
  DEFAULT_MAX_BOOST_DB,
  buildCurveWriteRequest,
  createFlatCurve,
  normalizeProject,
  parseChannelsText,
  parseLevelText
} from '../components/calibration/calibV3Curve.ts'

export const CALIB_V3_STEPS = [1, 2, 3, 4] as const
export type CalibV3Step = (typeof CALIB_V3_STEPS)[number]
export type CalibV3Phase = 'loading' | 'ready' | 'error' | 'unavailable'
export type CalibV3MeasurePhase = 'idle' | 'creating' | 'running' | 'succeeded' | 'failed' | 'cancelled'

export interface CalibV3CurveDraftState {
  /** 当前编辑的组（来自后端派生组；空字符串 = 还没有可选组）。 */
  group: string
  points: CalibV3CurvePoint[]
  name: string
  note: string
  maxBoostDb: number
  /** 已读回的曲线 id；保存时若该条仍是当前版本就走 PUT（新版本）。 */
  selectedId: string | null
  detail: CalibV3CurveDetail | null
  saving: boolean
  deleting: boolean
  error: CalibrationErrorInfo | null
  /** daemon 原样拒绝字段（E_TARGET_CURVE_INVALID）；非该错误为 null。 */
  rejection: CalibV3CurveRejection | null
}

export interface CalibV3MeasureState {
  phase: CalibV3MeasurePhase
  job: CalibrationJob | null
  /** 创建任务失败（HTTP 层）的错误；job 内失败看 job.error。 */
  jobError: CalibrationErrorInfo | null
  /** job 成功后读到的 report.json（真实产物摘要）。 */
  report: CalibV3MeasureReport | null
  reportError: CalibrationErrorInfo | null
  reportNote: 'missing' | 'failed' | null
  polling: boolean
  starting: boolean
  cancelling: boolean
}

export type CalibV3SolvePhase = 'idle' | 'creating' | 'running' | 'succeeded' | 'failed' | 'cancelled'

/** apply 成功回执（只用 daemon 回执里的字段；缺失为 null，不补值）。 */
export interface CalibV3ApplyReceipt {
  /** single = 旧单发（prepare+commit 一次完成）；commit = 两阶段 commit。 */
  stage: 'single' | 'commit'
  applied_version: number | null
  previous_version: number | null
  graph_id: string | null
  sha256: string | null
  applied_at: string | null
  /** 控制面回读里的版本（回执没带就是 null）。 */
  readback_version: number | null
}

/**
 * apply 失败原文：daemon 的 code/message/details 原样保留（尤其 E_SOLVE_PLAN_MISMATCH 的
 * 期望/实际 sha256）；非结构化失败（网络/超时）用 status=0 + 本地归类码。
 */
export interface CalibV3ApplyFailure {
  status: number
  code: string
  message: string
  details: Record<string, unknown> | null
}

/** 第 3 步求解 + 第 4 步应用的状态（全部字段来自 daemon；缺失为 null，不造假）。 */
export interface CalibV3SolveState {
  /** 当前选择的组（来自后端派生组）。 */
  group: string
  /** 当前选择的目标曲线 id（必须是该组的当前版本）。 */
  curveId: string
  phase: CalibV3SolvePhase
  job: CalibrationJob | null
  /** 创建/轮询/刷新失败（HTTP 层）；job 内失败看 job.error。 */
  jobError: CalibrationErrorInfo | null
  /** inputs_solve 回显（原始请求形状；daemon 未上报为 null）。 */
  inputs: CalibV3SolveInputsEcho | null
  /** solve 摘要（求解完成后才有；缺失为 null）。 */
  summary: CalibV3SolveSummary | null
  /** 下载并解析后的 solution.json（工程目录唯一产物；缺失为 null）。 */
  solution: CalibV3Solution | null
  /** 'missing' = 产物列表里没有 solution.json；'failed' = 下载/解析失败。 */
  solutionNote: 'missing' | 'failed' | null
  solutionError: CalibrationErrorInfo | null
  polling: boolean
  starting: boolean
  cancelling: boolean
  applying: boolean
  /** 回滚进行中（POST /jobs/{id}/rollback 未返回）。 */
  rollingBack: boolean
  /** 本次 apply 的成功回执。 */
  applyReceipt: CalibV3ApplyReceipt | null
  /** 本次 rollback 的成功回执（daemon 事实：回滚后用它的 restored_version）。 */
  rollbackReceipt: CalibV3RollbackReceipt | null
  /** 最近一次 rollback 的失败原文（daemon code/message/details 原样）。 */
  rollbackFailure: CalibV3ApplyFailure | null
  /** 最近一次 apply 的失败原文（本次会话）。 */
  applyFailure: CalibV3ApplyFailure | null
  /** job 详情里记录的 apply.error（daemon 侧留痕；只有 code/message）。 */
  applyErrorPersisted: CalibV3SolveApplyError | null
  /** 方案是否已应用（daemon 事实）。 */
  applied: boolean
  /** 应用时刻（daemon 回执或 job.apply.applied_at）。 */
  appliedAt: string | null
}

export type CalibV3ComparePhase = 'idle' | 'loading' | 'ready' | 'error'

/**
 * 第 4 步对比状态（GET /api/calibration/compare 的只读视图）。
 * 缺失项由 daemon 的 reasons 表达（页面显示原因码文案），前端不补曲线。
 */
export interface CalibV3CompareState {
  /** 当前对比的组（来自后端派生组；空 = 还没选，loadCompare 用求解组兜底）。 */
  group: string
  phase: CalibV3ComparePhase
  response: CalibV3CompareResponse | null
  error: CalibrationErrorInfo | null
  loading: boolean
}

export interface CalibV3State {
  step: CalibV3Step
  project: string
  audible: boolean
  channelsText: string
  levelText: string
  /** null = 由测量工具决定。 */
  sampleRate: number | null
  groups: CalibV3GroupsResponse | null
  groupsPhase: CalibV3Phase
  groupsError: CalibrationErrorInfo | null
  curves: CalibV3CurvesResponse | null
  curvesPhase: CalibV3Phase
  curvesError: CalibrationErrorInfo | null
  curve: CalibV3CurveDraftState
  measure: CalibV3MeasureState
  solve: CalibV3SolveState
  compare: CalibV3CompareState
}

export function createInitialCalibV3State(): CalibV3State {
  return {
    step: 1,
    project: 'default',
    audible: false,
    channelsText: '',
    levelText: '',
    sampleRate: null,
    groups: null,
    groupsPhase: 'loading',
    groupsError: null,
    curves: null,
    curvesPhase: 'loading',
    curvesError: null,
    curve: {
      group: '',
      points: createFlatCurve(),
      name: '',
      note: '',
      maxBoostDb: DEFAULT_MAX_BOOST_DB,
      selectedId: null,
      detail: null,
      saving: false,
      deleting: false,
      error: null,
      rejection: null
    },
    measure: {
      phase: 'idle',
      job: null,
      jobError: null,
      report: null,
      reportError: null,
      reportNote: null,
      polling: false,
      starting: false,
      cancelling: false
    },
    solve: createInitialSolveState(),
    compare: createInitialCompareState()
  }
}

/** 第 4 步对比段的初始状态（组为空：loadCompare 用求解组兜底）。 */
export function createInitialCompareState(): CalibV3CompareState {
  return {
    group: '',
    phase: 'idle',
    response: null,
    error: null,
    loading: false
  }
}

/** 求解/应用段的初始状态（选择为空：由 syncSolveSelection 用后端组/曲线补默认值）。 */
export function createInitialSolveState(): CalibV3SolveState {
  return {
    group: '',
    curveId: '',
    phase: 'idle',
    job: null,
    jobError: null,
    inputs: null,
    summary: null,
    solution: null,
    solutionNote: null,
    solutionError: null,
    polling: false,
    starting: false,
    cancelling: false,
    applying: false,
    rollingBack: false,
    applyReceipt: null,
    rollbackReceipt: null,
    rollbackFailure: null,
    applyFailure: null,
    applyErrorPersisted: null,
    applied: false,
    appliedAt: null
  }
}

export type CalibV3Result<T> = { ok: true; value: T } | { ok: false; error: CalibrationErrorInfo }

/** 本地输入校验失败也走 CalibrationErrorInfo（页面统一显示 code + message）。 */
function localError(code: string, message: string): CalibrationErrorInfo {
  return { category: 'invalid_request', status: 0, code, i18nKey: 'error.calibration.invalidRequest', detail: message, retryable: false }
}

function failure(error: unknown): { ok: false; error: CalibrationErrorInfo } {
  return { ok: false, error: classifyCalibrationError(error) }
}

export type MeasureInputCheck =
  | { ok: true; request: CalibV3MeasureJobRequest }
  | { ok: false; reasonKey: string }

/** 校验并构造测量请求（audible 必须显式 true；空输入 = 不传该字段）。 */
export function buildMeasureRequest(input: {
  audible: boolean
  project: string
  channelsText: string
  levelText: string
  sampleRate: number | null
}): MeasureInputCheck {
  if (!input.audible) return { ok: false, reasonKey: 'calibV3.step1.audibleRequired' }
  const project = normalizeProject(input.project)
  if (input.project.trim().length > 0 && project === null) return { ok: false, reasonKey: 'calibV3.step1.projectInvalid' }
  const channels = parseChannelsText(input.channelsText)
  if (channels.channels === null) return { ok: false, reasonKey: 'calibV3.step1.channelsInvalid' }
  const level = parseLevelText(input.levelText)
  if (level === null) return { ok: false, reasonKey: 'calibV3.step1.levelInvalid' }
  const inputs: CalibV3MeasureJobRequest['inputs'] = { audible: true }
  if (project !== null) inputs.project = project
  if (channels.channels !== undefined) inputs.channels = channels.channels
  if (level !== undefined) inputs.level_dbfs = level
  if (input.sampleRate !== null) inputs.sample_rate_hz = input.sampleRate
  return { ok: true, request: { kind: 'single_point_measure', inputs } }
}

/** 当前草案是否还能作为「新版本」提交（选中的曲线仍是当前版本）。 */
export function draftIsVersionOfCurrent(draft: CalibV3CurveDraftState): boolean {
  return draft.selectedId !== null && draft.detail !== null && draft.detail.superseded_by === null
}

/**
 * 已读回曲线的点：原样保留后端的频率网格（升序），不重采样。
 * 从旧曲线读回后编辑时若把点吸附到默认 17 点网格，会静默改动用户曲线，所以这里不做映射。
 */
export function pointsFromDetail(detail: CalibV3CurveDetail): CalibV3CurvePoint[] {
  return detail.points
    .map((point) => ({ hz: point.hz, db: point.db }))
    .sort((left, right) => left.hz - right.hz)
}
/* ------------------------------------------------------------ 第 3/4 步纯逻辑 */

/** 某组当前版本的目标曲线（被取代的旧版本不参与求解；空列表 = 该组还没有曲线）。 */
export function solveCurvesForGroup(
  curves: readonly CalibV3CurveSummary[],
  group: string
): CalibV3CurveSummary[] {
  if (group.length === 0) return []
  return curves.filter((curve) => curve.group === group && curve.superseded_by === null)
}

/**
 * 求解默认组：优先沿用当前选择（仍存在时），其次第 2 步的组，再次 all，最后第一个派生组。
 * 组只能来自后端派生结果（不硬编码组 id 的含义）。
 */
export function defaultSolveGroup(groups: CalibV3GroupsResponse | null, preferred: string): string {
  const ids = groups?.groups.map((group) => group.id) ?? []
  if (preferred.length > 0 && ids.includes(preferred)) return preferred
  if (ids.includes('all')) return 'all'
  return ids[0] ?? ''
}

export type SolveInputCheck =
  | { ok: true; request: CalibV3SolveJobRequest }
  | { ok: false; reasonKey: string }

/**
 * 校验并构造求解请求（daemon §7.3：group_curves 必填至少一条，曲线 id 是内容 sha256）。
 * 本地校验失败也走 i18n 键，页面显示原因而不是发一个注定 400 的请求。
 */
export function buildSolveRequest(input: {
  group: string
  curveId: string
  project: string
}): SolveInputCheck {
  const project = normalizeProject(input.project)
  if (input.project.trim().length > 0 && project === null) {
    return { ok: false, reasonKey: 'calibV3.step1.projectInvalid' }
  }
  if (input.group.length === 0) return { ok: false, reasonKey: 'calibV3.step3.groupRequired' }
  if (input.curveId.length === 0) return { ok: false, reasonKey: 'calibV3.step3.curveRequired' }
  if (!/^[0-9a-f]{64}$/.test(input.curveId)) {
    return { ok: false, reasonKey: 'calibV3.step3.curveIdInvalid' }
  }
  const inputs: CalibV3SolveJobRequest['inputs'] = { group_curves: { [input.group]: input.curveId } }
  if (project !== null) inputs.project = project
  return { ok: true, request: { kind: CALIB_V3_SOLVE_JOB_KIND, inputs } }
}

/** 方案是否已应用：只认 daemon 事实（apply 回执 / job.apply_state / solve.applied），不乐观推断。 */
export function solveIsApplied(solve: CalibV3SolveState): boolean {
  if (solve.applied) return true
  if (solve.summary !== null && solve.summary.applied) return true
  return solve.job !== null && solve.job.apply_state === 'applied'
}

/** 第 4 步是否有可应用的方案（求解成功且 daemon 给了 plan 摘要）。 */
export function solveHasApplicablePlan(solve: CalibV3SolveState): boolean {
  return solve.phase === 'succeeded' && solve.summary !== null && solve.summary.plan.sha256.length > 0
}

export type TimerHandle = unknown

export interface CalibV3ControllerDeps {
  api: CalibV3Api
  schedule?: (callback: () => void, delayMs: number) => TimerHandle
  cancel?: (handle: TimerHandle) => void
  intervalMs?: number
}

export interface CalibV3Controller {
  loadGroups(): Promise<CalibV3Result<CalibV3GroupsResponse>>
  loadCurves(): Promise<CalibV3Result<CalibV3CurvesResponse>>
  loadCurve(id: string): Promise<CalibV3Result<CalibV3CurveDetail>>
  newCurve(): void
  resetToFlat(): void
  selectGroup(groupId: string): void
  saveCurve(): Promise<CalibV3Result<CalibV3CurveDetail>>
  deleteCurve(): Promise<CalibV3Result<null>>
  startMeasurement(): Promise<CalibV3Result<{ job_id: string }>>
  cancelMeasurement(): Promise<CalibV3Result<null>>
  pollOnce(jobId: string): Promise<void>
  stopPolling(): void
  clearMeasurement(): void
  setSolveGroup(groupId: string): void
  setSolveCurve(curveId: string): void
  syncSolveSelection(): void
  startSolve(): Promise<CalibV3Result<{ job_id: string }>>
  cancelSolve(): Promise<CalibV3Result<null>>
  pollSolveOnce(jobId: string): Promise<void>
  refreshSolveJob(): Promise<CalibV3Result<null>>
  stopSolvePolling(): void
  clearSolve(): void
  applySolve(): Promise<CalibV3Result<CalibV3ApplyReceipt>>
  rollbackSolve(): Promise<CalibV3Result<CalibV3RollbackReceipt>>
  /** 第 4 步：读一次三条曲线对比（只读；缺失项在响应里 null + reasons）。 */
  loadCompare(): Promise<CalibV3Result<CalibV3CompareResponse>>
  /** 切换对比的组（清掉旧响应，避免把上一个组的数据当成本组）。 */
  setCompareGroup(groupId: string): void
  setStep(step: CalibV3Step): void
}

export function createCalibV3Controller(state: CalibV3State, deps: CalibV3ControllerDeps): CalibV3Controller {
  const schedule = deps.schedule ?? ((callback: () => void, delayMs: number): TimerHandle => setTimeout(callback, delayMs))
  const cancelTimer = deps.cancel ?? ((handle: TimerHandle): void => clearTimeout(handle as ReturnType<typeof setTimeout>))
  const intervalMs = deps.intervalMs ?? 1000
  let timer: TimerHandle | null = null
  let pollingJobId: string | null = null
  let solveTimer: TimerHandle | null = null
  let solvePollingJobId: string | null = null

  function clearTimer(): void {
    if (timer !== null) {
      cancelTimer(timer)
      timer = null
    }
  }

  function chooseGroup(groups: CalibV3GroupsResponse): string {
    const ids = groups.groups.map((group) => group.id)
    if (ids.includes(state.curve.group)) return state.curve.group
    if (ids.includes('all')) return 'all'
    return ids[0] ?? ''
  }

  async function loadGroups(): Promise<CalibV3Result<CalibV3GroupsResponse>> {
    state.groupsPhase = 'loading'
    state.groupsError = null
    try {
      const response = await deps.api.getGroups()
      state.groups = response
      state.curve.group = chooseGroup(response)
      state.groupsPhase = response.source === 'unavailable' || response.groups.length === 0 ? 'unavailable' : 'ready'
      syncSolveSelection()
      return { ok: true, value: response }
    } catch (error) {
      state.groupsPhase = 'error'
      state.groupsError = classifyCalibrationError(error)
      return failure(error)
    }
  }

  async function loadCurves(): Promise<CalibV3Result<CalibV3CurvesResponse>> {
    state.curvesPhase = 'loading'
    state.curvesError = null
    try {
      const project = normalizeProject(state.project)
      const response = await deps.api.listCurves(project === null ? {} : { project })
      state.curves = response
      state.curvesPhase = 'ready'
      syncSolveSelection()
      return { ok: true, value: response }
    } catch (error) {
      state.curvesPhase = 'error'
      state.curvesError = classifyCalibrationError(error)
      return failure(error)
    }
  }

  function applyDetail(detail: CalibV3CurveDetail): void {
    state.curve.selectedId = detail.id
    state.curve.detail = detail
    state.curve.group = detail.group
    state.curve.points = detail.points.map((point) => ({ hz: point.hz, db: point.db }))
    state.curve.name = detail.name ?? ''
    state.curve.note = detail.note ?? ''
    state.curve.maxBoostDb = detail.max_boost_db
    state.curve.rejection = null
    state.curve.error = null
  }

  async function loadCurve(id: string): Promise<CalibV3Result<CalibV3CurveDetail>> {
    state.curve.error = null
    state.curve.rejection = null
    try {
      const project = normalizeProject(state.project)
      const detail = await deps.api.getCurve(id, project === null ? {} : { project })
      applyDetail(detail)
      return { ok: true, value: detail }
    } catch (error) {
      state.curve.error = classifyCalibrationError(error)
      return failure(error)
    }
  }

  function newCurve(): void {
    state.curve.selectedId = null
    state.curve.detail = null
    state.curve.points = createFlatCurve()
    state.curve.name = ''
    state.curve.note = ''
    state.curve.maxBoostDb = DEFAULT_MAX_BOOST_DB
    state.curve.error = null
    state.curve.rejection = null
  }

  function resetToFlat(): void {
    state.curve.points = CURVE_GRID_HZ.map((hz) => ({ hz, db: 0 }))
    state.curve.error = null
    state.curve.rejection = null
  }

  function selectGroup(groupId: string): void {
    state.curve.group = groupId
  }

  async function saveCurve(): Promise<CalibV3Result<CalibV3CurveDetail>> {
    if (state.curve.saving) return { ok: false, error: localError('curve_save_in_progress', 'curve save already in progress') }
    const project = normalizeProject(state.project)
    if (state.project.trim().length > 0 && project === null) {
      return { ok: false, error: localError('invalid_project', 'project id is invalid') }
    }
    if (state.curve.group.length === 0) {
      return { ok: false, error: localError('no_group', 'no derived group is available, so a target curve cannot be saved') }
    }
    const request = buildCurveWriteRequest({
      project,
      group: state.curve.group,
      points: state.curve.points,
      name: state.curve.name,
      note: state.curve.note,
      maxBoostDb: state.curve.maxBoostDb
    })
    state.curve.saving = true
    state.curve.error = null
    state.curve.rejection = null
    try {
      const detail = draftIsVersionOfCurrent(state.curve) && state.curve.selectedId !== null
        ? await deps.api.updateCurve(state.curve.selectedId, request)
        : await deps.api.createCurve(request)
      applyDetail(detail)
      await loadCurves()
      return { ok: true, value: detail }
    } catch (error) {
      const rejection = curveRejection(error)
      if (rejection !== null) {
        state.curve.rejection = rejection
      } else {
        state.curve.error = classifyCalibrationError(error)
      }
      return failure(error)
    } finally {
      state.curve.saving = false
    }
  }

  async function deleteCurve(): Promise<CalibV3Result<null>> {
    const id = state.curve.selectedId
    if (id === null || state.curve.deleting) return { ok: false, error: localError('no_curve_selected', 'no target curve is selected') }
    state.curve.deleting = true
    try {
      const project = normalizeProject(state.project)
      await deps.api.deleteCurve(id, project === null ? {} : { project })
      newCurve()
      await loadCurves()
      return { ok: true, value: null }
    } catch (error) {
      state.curve.error = classifyCalibrationError(error)
      return failure(error)
    } finally {
      state.curve.deleting = false
    }
  }

  async function loadReport(jobId: string): Promise<void> {
    const job = state.measure.job
    const artifact = job === null ? null : findReportArtifact(job)
    if (artifact === null) {
      state.measure.report = null
      state.measure.reportNote = 'missing'
      return
    }
    try {
      const download = await deps.api.downloadArtifact(jobId, artifact.name)
      const parsed: unknown = JSON.parse(download.text)
      state.measure.report = parseMeasureReport(parsed)
      state.measure.reportError = null
      state.measure.reportNote = null
    } catch (error) {
      state.measure.report = null
      state.measure.reportError = classifyCalibrationError(error)
      state.measure.reportNote = 'failed'
    }
  }

  function stopPolling(): void {
    clearTimer()
    pollingJobId = null
    state.measure.polling = false
  }

  function scheduleNext(jobId: string): void {
    clearTimer()
    if (pollingJobId !== jobId) return
    timer = schedule(() => {
      timer = null
      void pollOnce(jobId)
    }, intervalMs)
  }

  async function pollOnce(jobId: string): Promise<void> {
    try {
      const response = await deps.api.getJob(jobId)
      state.measure.job = response.job
      const status = response.job.status
      if (status === 'queued' || status === 'running') {
        state.measure.phase = 'running'
        scheduleNext(jobId)
        return
      }
      stopPolling()
      if (status === 'succeeded') {
        state.measure.phase = 'succeeded'
        await loadReport(jobId)
      } else if (status === 'cancelled') {
        state.measure.phase = 'cancelled'
      } else {
        state.measure.phase = 'failed'
      }
    } catch (error) {
      state.measure.jobError = classifyCalibrationError(error)
      state.measure.phase = 'failed'
      stopPolling()
    }
  }

  function startJobPolling(jobId: string): void {
    stopPolling()
    pollingJobId = jobId
    state.measure.polling = true
    scheduleNext(jobId)
  }

  async function startMeasurement(): Promise<CalibV3Result<{ job_id: string }>> {
    if (state.measure.starting) return { ok: false, error: localError('measure_start_in_progress', 'measurement is already starting') }
    const check = buildMeasureRequest(state)
    if (!check.ok) return { ok: false, error: localError('invalid_measure_inputs', check.reasonKey) }
    state.measure.starting = true
    state.measure.jobError = null
    state.measure.report = null
    state.measure.reportError = null
    state.measure.reportNote = null
    try {
      const created = await deps.api.createMeasureJob(check.request)
      state.measure.phase = 'running'
      state.measure.job = null
      startJobPolling(created.job_id)
      return { ok: true, value: { job_id: created.job_id } }
    } catch (error) {
      state.measure.phase = 'failed'
      state.measure.jobError = classifyCalibrationError(error)
      return failure(error)
    } finally {
      state.measure.starting = false
    }
  }

  async function cancelMeasurement(): Promise<CalibV3Result<null>> {
    const jobId = pollingJobId ?? state.measure.job?.id ?? null
    if (jobId === null || state.measure.cancelling) {
      return { ok: false, error: localError('no_active_job', 'there is no active measurement job to cancel') }
    }
    state.measure.cancelling = true
    try {
      await deps.api.cancelJob(jobId)
      await pollOnce(jobId)
      return { ok: true, value: null }
    } catch (error) {
      state.measure.jobError = classifyCalibrationError(error)
      return failure(error)
    } finally {
      state.measure.cancelling = false
    }
  }

  function clearMeasurement(): void {
    stopPolling()
    state.measure = {
      phase: 'idle',
      job: null,
      jobError: null,
      report: null,
      reportError: null,
      reportNote: null,
      polling: false,
      starting: false,
      cancelling: false
    }
  }


  /* -------------------------------------------------------- 第 3/4 步求解/应用 */

  /** 用后端组/曲线同步求解选择（组必须存在；曲线必须属于该组且是当前版本）。 */
  function syncSolveSelection(): void {
    const preferred = state.solve.group.length > 0 ? state.solve.group : state.curve.group
    state.solve.group = defaultSolveGroup(state.groups, preferred)
    const options = solveCurvesForGroup(state.curves?.curves ?? [], state.solve.group)
    if (state.solve.curveId.length > 0 && !options.some((curve) => curve.id === state.solve.curveId)) {
      state.solve.curveId = ''
    }
    // 只有一条曲线时直接选中（多条时让用户自己选，不替他猜）。
    if (state.solve.curveId.length === 0 && options.length === 1 && options[0] !== undefined) {
      state.solve.curveId = options[0].id
    }
  }

  function setSolveGroup(groupId: string): void {
    state.solve.group = groupId
    state.solve.curveId = ''
    syncSolveSelection()
  }

  function setSolveCurve(curveId: string): void {
    state.solve.curveId = curveId
  }

  function readbackVersion(readback: Record<string, unknown> | null): number | null {
    if (readback === null) return null
    const value = readback['version']
    return typeof value === 'number' && Number.isFinite(value) ? value : null
  }

  function receiptFromOutcome(outcome: CalibrationApplyOutcome): CalibV3ApplyReceipt {
    if (outcome.kind !== 'applied') {
      // prepare/abort 只是草稿/丢弃，**没有生效**：调用方必须按未应用处理。
      throw new Error('apply outcome is not a commit receipt (stage=' + outcome.kind + ')')
    }
    return {
      stage: outcome.stage,
      applied_version: outcome.applied_version,
      previous_version: outcome.previous_version,
      graph_id: outcome.graph_id,
      sha256: outcome.sha256,
      applied_at: outcome.applied_at,
      readback_version: readbackVersion(outcome.readback)
    }
  }

  /**
   * rollback 回执映射：只接受 rolled_back === true 的回执（prepare/abort 只是草稿，没生效）。
   * 语义与 receiptFromOutcome 对称：不把"未生效"当成功。
   */
  function rollbackReceiptFromOutcome(outcome: CalibrationRollbackOutcome): CalibV3RollbackReceipt {
    if (outcome.kind !== 'rolled_back') {
      throw new Error('rollback outcome is not a commit receipt (stage=' + outcome.kind + ')')
    }
    return {
      stage: outcome.stage,
      restored_version: outcome.restored_version,
      applied_version: outcome.applied_version,
      graph_id: outcome.graph_id,
      sha256: outcome.sha256,
      rolled_back_at: outcome.rolled_back_at,
      readback_version: readbackVersion(outcome.readback)
    }
  }

  /** 把 detail 的 daemon 事实写进 state（job / 输入回显 / solve 摘要 / apply 段）。 */
  function applySolveDetail(detail: CalibV3SolveJobDetail): void {
    const job = detail.response.job
    state.solve.job = job
    state.solve.inputs = detail.extras.inputs_solve
    state.solve.summary = detail.extras.solve
    state.solve.applyErrorPersisted = detail.extras.apply_error
    state.solve.applied = solveIsApplied(state.solve)
    const appliedAt = job.apply?.applied_at ?? null
    if (appliedAt !== null) state.solve.appliedAt = appliedAt
  }

  function stopSolvePolling(): void {
    if (solveTimer !== null) {
      cancelTimer(solveTimer)
      solveTimer = null
    }
    solvePollingJobId = null
    state.solve.polling = false
  }

  function scheduleSolveNext(jobId: string): void {
    if (solveTimer !== null) {
      cancelTimer(solveTimer)
      solveTimer = null
    }
    if (solvePollingJobId !== jobId) return
    solveTimer = schedule(() => {
      solveTimer = null
      void pollSolveOnce(jobId)
    }, intervalMs)
  }

  async function loadSolution(jobId: string): Promise<void> {
    state.solve.solution = null
    state.solve.solutionError = null
    state.solve.solutionNote = null
    const job = state.solve.job
    const artifact = job?.artifacts.find((item) => item.name === CALIB_V3_SOLVE_SOLUTION_ARTIFACT) ?? null
    if (artifact === null) {
      state.solve.solutionNote = 'missing'
      return
    }
    try {
      const download = await deps.api.downloadArtifact(jobId, artifact.name)
      const parsed: unknown = JSON.parse(download.text)
      state.solve.solution = parseSolution(parsed)
    } catch (error) {
      state.solve.solutionError = classifyCalibrationError(error)
      state.solve.solutionNote = 'failed'
    }
  }

  async function pollSolveOnce(jobId: string): Promise<void> {
    try {
      const detail = await deps.api.getSolveJob(jobId)
      applySolveDetail(detail)
      const status = detail.response.job.status
      if (status === 'queued' || status === 'running') {
        state.solve.phase = 'running'
        scheduleSolveNext(jobId)
        return
      }
      stopSolvePolling()
      if (status === 'succeeded') {
        state.solve.phase = 'succeeded'
        await loadSolution(jobId)
        return
      }
      state.solve.phase = status === 'cancelled' ? 'cancelled' : 'failed'
      // 终态但不是 succeeded：没有 solution 产物（如实标 missing，不保留旧结果冒充）。
      state.solve.solution = null
      state.solve.solutionError = null
      state.solve.solutionNote = 'missing'
    } catch (error) {
      state.solve.jobError = classifyCalibrationError(error)
      state.solve.phase = 'failed'
      stopSolvePolling()
    }
  }

  function startSolvePolling(jobId: string): void {
    stopSolvePolling()
    solvePollingJobId = jobId
    state.solve.polling = true
    scheduleSolveNext(jobId)
  }

  function clearSolveResult(): void {
    state.solve.job = null
    state.solve.jobError = null
    state.solve.inputs = null
    state.solve.summary = null
    state.solve.solution = null
    state.solve.solutionNote = null
    state.solve.solutionError = null
    state.solve.applyReceipt = null
    state.solve.applyFailure = null
    state.solve.applyErrorPersisted = null
    state.solve.rollbackReceipt = null
    state.solve.rollbackFailure = null
    state.solve.applied = false
    state.solve.appliedAt = null
  }

  function solveIsActive(): boolean {
    const status = state.solve.job?.status
    return state.solve.polling || state.solve.starting || status === 'queued' || status === 'running'
  }

  async function startSolve(): Promise<CalibV3Result<{ job_id: string }>> {
    if (state.solve.starting) {
      return { ok: false, error: localError('solve_start_in_progress', 'a solve job is already starting') }
    }
    if (solveIsActive()) {
      return { ok: false, error: localError('solve_job_active', 'a solve job is already running; wait for it or cancel it') }
    }
    const check = buildSolveRequest({
      group: state.solve.group,
      curveId: state.solve.curveId,
      project: state.project
    })
    if (!check.ok) {
      return { ok: false, error: localError('invalid_solve_inputs', check.reasonKey) }
    }
    state.solve.starting = true
    state.solve.phase = 'creating'
    stopSolvePolling()
    clearSolveResult()
    try {
      const created = await deps.api.createSolveJob(check.request)
      state.solve.phase = 'running'
      startSolvePolling(created.job_id)
      return { ok: true, value: { job_id: created.job_id } }
    } catch (error) {
      state.solve.phase = 'failed'
      state.solve.jobError = classifyCalibrationError(error)
      return failure(error)
    } finally {
      state.solve.starting = false
    }
  }

  async function cancelSolve(): Promise<CalibV3Result<null>> {
    const jobId = solvePollingJobId ?? state.solve.job?.id ?? null
    if (jobId === null || state.solve.cancelling) {
      return { ok: false, error: localError('no_active_solve_job', 'there is no active solve job to cancel') }
    }
    state.solve.cancelling = true
    try {
      await deps.api.cancelJob(jobId)
      await pollSolveOnce(jobId)
      return { ok: true, value: null }
    } catch (error) {
      state.solve.jobError = classifyCalibrationError(error)
      return failure(error)
    } finally {
      state.solve.cancelling = false
    }
  }

  async function refreshSolveJob(): Promise<CalibV3Result<null>> {
    const jobId = state.solve.job?.id ?? solvePollingJobId
    if (jobId === null) {
      return { ok: false, error: localError('no_solve_job', 'there is no solve job to refresh') }
    }
    try {
      const detail = await deps.api.getSolveJob(jobId)
      applySolveDetail(detail)
      return { ok: true, value: null }
    } catch (error) {
      state.solve.jobError = classifyCalibrationError(error)
      return failure(error)
    }
  }

  function clearSolve(): void {
    stopSolvePolling()
    state.solve.phase = 'idle'
    state.solve.starting = false
    state.solve.cancelling = false
    state.solve.applying = false
    clearSolveResult()
  }

  /**
   * 应用方案：POST /jobs/{id}/apply 旧单发（{}）——prepare+commit 一次完成，只有 applied:true 才算成功。
   * 失败时把 daemon 的 code/message/details **原样**留在 applyFailure 里（不改写、不降级成"未知错误"），
   * 并回读一次 job（daemon 会把对账失败写进 job.apply.error）。
   */
  async function applySolve(): Promise<CalibV3Result<CalibV3ApplyReceipt>> {
    if (state.solve.applying) {
      return { ok: false, error: localError('solve_apply_in_progress', 'apply is already running') }
    }
    const job = state.solve.job
    if (job === null || job.status !== 'succeeded') {
      return { ok: false, error: localError('solve_not_applicable', 'there is no succeeded solve job to apply') }
    }
    if (state.solve.summary === null) {
      return { ok: false, error: localError('solve_plan_unknown', 'the daemon has not reported a solve summary, so the plan is unknown') }
    }
    if (solveIsApplied(state.solve)) {
      return { ok: false, error: localError('solve_already_applied', 'this solve job is already applied') }
    }
    state.solve.applying = true
    state.solve.applyFailure = null
    try {
      const outcome = await deps.api.applyJob(job.id)
      const receipt = receiptFromOutcome(outcome)
      state.solve.applyReceipt = receipt
      state.solve.applied = true
      state.solve.appliedAt = receipt.applied_at
      await refreshSolveJob()
      return { ok: true, value: receipt }
    } catch (error) {
      const daemon = daemonErrorFrom(error)
      state.solve.applyFailure =
        daemon ??
        {
          status: 0,
          code: 'unknown_error',
          message: error instanceof Error ? error.message : String(error),
          details: null
        }
      state.solve.applied = false
      await refreshSolveJob()
      return failure(error)
    } finally {
      state.solve.applying = false
    }
  }

  /**
   * 回滚到应用前（POST /jobs/{id}/rollback，旧单发 {}，与 apply 同一条控制面）。
   *
   * 为什么四步页需要它：daemon 的 rollback 端点一直在（api.rs:1632），旧页也有入口，
   * 四步页重写时漏了这个控件 —— 用户应用完发现不对就没有退回的路（验收缺陷）。
   * 失败时把 daemon 的 code/message/details 原样留在 rollbackFailure，不降级成"未知错误"。
   */
  async function rollbackSolve(): Promise<CalibV3Result<CalibV3RollbackReceipt>> {
    if (state.solve.rollingBack) {
      return { ok: false, error: localError('solve_rollback_in_progress', 'rollback is already running') }
    }
    const job = state.solve.job
    if (job === null || job.status !== 'succeeded') {
      return { ok: false, error: localError('solve_not_rollbackable', 'there is no succeeded solve job to roll back') }
    }
    if (!solveIsApplied(state.solve)) {
      return { ok: false, error: localError('solve_not_applied', 'this plan is not applied, so there is nothing to roll back') }
    }
    state.solve.rollingBack = true
    state.solve.rollbackFailure = null
    try {
      const outcome = await deps.api.rollbackJob(job.id)
      const receipt = rollbackReceiptFromOutcome(outcome)
      state.solve.rollbackReceipt = receipt
      // 回滚后 daemon 事实：不再生效；apply 回执也失效（版本已经变了）。
      state.solve.applied = false
      state.solve.appliedAt = null
      state.solve.applyReceipt = null
      await refreshSolveJob()
      return { ok: true, value: receipt }
    } catch (error) {
      const daemon = daemonErrorFrom(error)
      state.solve.rollbackFailure =
        daemon ??
        {
          status: 0,
          code: 'unknown_error',
          message: error instanceof Error ? error.message : String(error),
          details: null
        }
      await refreshSolveJob()
      return failure(error)
    } finally {
      state.solve.rollingBack = false
    }
  }

  /* -------------------------------------------------------- 第 4 步对比 */

  /** 对比用哪个组：显式选择优先，其次第 3 步求解的组，最后第 2 步正在画的组。 */
  function resolveCompareGroup(): string {
    if (state.compare.group.length > 0) return state.compare.group
    if (state.solve.group.length > 0) return state.solve.group
    return state.curve.group
  }

  function setCompareGroup(groupId: string): void {
    state.compare.group = groupId
    state.compare.response = null
    state.compare.error = null
    state.compare.phase = 'idle'
  }

  /**
   * 读三条曲线对比（GET /api/calibration/compare，只读）。
   *
   * 纪律：响应缺失项由 daemon 的 reasons 表达，本函数**不补曲线**；请求失败时保留 daemon 的
   * code/message（页面原样展示），响应置 null（不拿上一次的旧数据冒充这一次）。
   */
  async function loadCompare(): Promise<CalibV3Result<CalibV3CompareResponse>> {
    const group = resolveCompareGroup()
    if (group.length === 0) {
      const error = localError('no_group', 'no derived group is available, so there is nothing to compare')
      state.compare.phase = 'error'
      state.compare.error = error
      state.compare.response = null
      return { ok: false, error }
    }
    const project = normalizeProject(state.project)
    if (state.project.trim().length > 0 && project === null) {
      const error = localError('invalid_project', 'project id is invalid')
      state.compare.phase = 'error'
      state.compare.error = error
      state.compare.response = null
      return { ok: false, error }
    }
    state.compare.group = group
    state.compare.loading = true
    state.compare.phase = 'loading'
    state.compare.error = null
    try {
      const response = await deps.api.getCompare(project === null ? { group } : { project, group })
      state.compare.response = response
      state.compare.phase = 'ready'
      return { ok: true, value: response }
    } catch (error) {
      state.compare.response = null
      state.compare.error = classifyCalibrationError(error)
      state.compare.phase = 'error'
      return failure(error)
    } finally {
      state.compare.loading = false
    }
  }

  function setStep(step: CalibV3Step): void {
    if (step === 3 || step === 4) syncSolveSelection()
    state.step = step
  }

  return {
    loadGroups,
    loadCurves,
    loadCurve,
    newCurve,
    resetToFlat,
    selectGroup,
    saveCurve,
    deleteCurve,
    startMeasurement,
    cancelMeasurement,
    pollOnce,
    stopPolling,
    clearMeasurement,
    setSolveGroup,
    setSolveCurve,
    syncSolveSelection,
    startSolve,
    cancelSolve,
    pollSolveOnce,
    refreshSolveJob,
    stopSolvePolling,
    clearSolve,
    applySolve,
    rollbackSolve,
    loadCompare,
    setCompareGroup,
    setStep
  }
}
/* --------------------------------------------------------------- 单例装配 */

/** 页面共享状态（Vue reactive）。 */
export const calibV3State = reactive<CalibV3State>(createInitialCalibV3State())

/** 用共享 ApiClient（Cookie 会话 + CSRF）装配的单例控制器。 */
export const calibV3Controller = createCalibV3Controller(calibV3State, {
  api: createCalibV3Api(apiClient),
  intervalMs: 1000
})

/**
 * 页面挂载时并行读组与曲线。
 * 组失败不阻塞曲线列表（两者是独立资源）；页面分别显示各自错误。
 */
export async function loadCalibV3Page(): Promise<void> {
  await Promise.all([calibV3Controller.loadGroups(), calibV3Controller.loadCurves()])
}

/** 页面卸载/切步时停轮询（测量/求解 job 仍由 daemon 继续跑，只是不再轮询）。 */
export function stopCalibV3Polling(): void {
  calibV3Controller.stopPolling()
  calibV3Controller.stopSolvePolling()
}
