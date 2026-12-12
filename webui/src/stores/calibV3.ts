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
  createCalibV3Api,
  curveRejection,
  findReportArtifact,
  parseMeasureReport,
  type CalibV3Api,
  type CalibV3CurveDetail,
  type CalibV3CurvePoint,
  type CalibV3CurveRejection,
  type CalibV3CurvesResponse,
  type CalibV3GroupsResponse,
  type CalibV3MeasureJobRequest,
  type CalibV3MeasureReport
} from '../api/calibV3.ts'
import type { CalibrationJob } from '../api/calibration.ts'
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
    }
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
  setStep(step: CalibV3Step): void
}

export function createCalibV3Controller(state: CalibV3State, deps: CalibV3ControllerDeps): CalibV3Controller {
  const schedule = deps.schedule ?? ((callback: () => void, delayMs: number): TimerHandle => setTimeout(callback, delayMs))
  const cancelTimer = deps.cancel ?? ((handle: TimerHandle): void => clearTimeout(handle as ReturnType<typeof setTimeout>))
  const intervalMs = deps.intervalMs ?? 1000
  let timer: TimerHandle | null = null
  let pollingJobId: string | null = null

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

  function setStep(step: CalibV3Step): void {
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

/** 页面卸载/切步时停轮询（测量 job 仍由 daemon 继续跑，只是不再轮询）。 */
export function stopCalibV3Polling(): void {
  calibV3Controller.stopPolling()
}
