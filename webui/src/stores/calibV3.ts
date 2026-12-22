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
import { ApiError } from '../api/client.ts'
import {
  CALIB_V3_LEVEL_MAX_DBFS,
  CALIB_V3_LEVEL_MIN_DBFS,
  CALIB_V3_PROBE_MAX_REPEATS,
  CALIB_V3_PROBE_MAX_SECONDS,
  CALIB_V3_PROBE_MIN_REPEATS,
  CALIB_V3_PROBE_MIN_SECONDS,
  CALIB_V3_SOLVE_JOB_KIND,
  CALIB_V3_SOLVE_SOLUTION_ARTIFACT,
  CALIB_V3_SUB_BAND_END_HZ,
  CALIB_V3_SUB_BAND_START_HZ,
  CALIB_V3_TARGET_SPL_DEFAULT_DB,
  CALIB_V3_TARGET_SPL_MAX_DB,
  CALIB_V3_TARGET_SPL_MIN_DB,
  E_LEVEL_SEARCH_IMPOSSIBLE,
  E_LEVEL_SEARCH_INVALID,
  E_LEVEL_SEARCH_NOT_CONVERGED,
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
  type CalibV3LevelSearch,
  type CalibV3MeasureChannelBand,
  type CalibV3MeasureChannelLevel,
  type CalibV3MeasureJobRequest,
  type CalibV3MeasureProbe,
  type CalibV3MeasureReport,
  type CalibV3MeasurementPositionsResponse,
  type CalibV3MergedApplyReceipt,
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
import { mergedApplySummary } from '../components/calibration/calibV3Apply.ts'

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

export type CalibV3MeasureQueueStatus = 'idle' | 'running' | 'succeeded' | 'failed' | 'cancelled'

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
  /** 可选测点队列（加入时校验后的快照）。非空时「开始测量」按顺序逐个执行。 */
  positionQueue: CalibV3PositionMetadata[]
  /** 队列当前（或最后停在）的 0 基下标；-1 = 尚未运行或已清空。 */
  queueIndex: number
  /** 队列中已经成功完成的测点数。 */
  queueCompleted: number
  queueStatus: CalibV3MeasureQueueStatus
}

export type CalibV3SavedPositionsPhase = 'idle' | 'loading' | 'ready' | 'error'

/** 工程已保存测点（GET /api/calibration/measurement/positions，只读）：data 仅在 ready 时非空。 */
export interface CalibV3SavedPositionsState {
  phase: CalibV3SavedPositionsPhase
  data: CalibV3MeasurementPositionsResponse | null
  error: CalibrationErrorInfo | null
}

export type CalibV3SolvePhase = 'idle' | 'creating' | 'running' | 'succeeded' | 'failed' | 'cancelled'

/** apply 成功回执（只用 daemon 回执里的字段；缺失为 null，不补值）。 */
export interface CalibV3ApplyReceipt {
  /**
   * merged = 合并 apply（POST /api/model/calibration，保留路由/分频/低音管理，T401 主路径）；
   * single = raw apply 旧单发（prepare+commit 一次完成）；commit = 两阶段 commit。
   */
  stage: 'merged' | 'single' | 'commit'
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
  /** 求解总延迟预算草稿文本（ms；空=不发送，使用默认/已保存设置）。 */
  totalLatencyBudgetText: string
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
  /** 本次合并 apply 的完整回执（T374：版本/图号/模态频带/路由格子/产物落盘；raw apply 时为 null）。 */
  mergedReceipt: CalibV3MergedApplyReceipt | null
  /** 本次 rollback 的成功回执（daemon 事实：回滚后用它的 restored_version）。 */
  rollbackReceipt: CalibV3RollbackReceipt | null
  /** 最近一次 rollback 的失败原文（daemon code/message/details 原样）。 */
  rollbackFailure: CalibV3ApplyFailure | null
  /** 最近一次 apply 的失败原文（本次会话）。 */
  applyFailure: CalibV3ApplyFailure | null
  /** 最近一次 apply 失败来自哪条路径（merged = 主按钮合并应用；raw = 高级里的直接应用）。 */
  applyFailureMode: 'merged' | 'raw' | null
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
  /**
   * 按目标声压自动配平（T377）。**默认开**（T380）：
   * 2026-12-14 真机实测同一 -24 dBFS 扫频的峰值是 93 / 98–101 / 107.9 dB SPL，而用户要求的
   * 校准声压不得超过 80 dB SPL —— 默认按 -24 dBFS 放就是直接违反该要求，所以默认从很低的
   * 探针电平逐轮往上调；用户显式取消勾选才回到旧的固定电平路径。
   */
  targetSplEnabled: boolean
  /** 目标声压草稿文本（默认 80，用户要求峰值不超过 80 dB SPL）。 */
  targetSplText: string
  /**
   * 低音炮用低频扫频（只对后端派生出的 sub 组通道生效，其它组不默认带限）。
   * **默认开**（T380）：真机上低音炮用全带宽扫频几乎测不到（20–200 Hz 之外全是噪声/invalid 样本），
   * 默认开才符合实际；sub 组没派生出来或通道不含 sub 时不发 `bands`（页面会说明）。
   */
  subBandEnabled: boolean
  /** 逐通道电平草稿（键 = 通道号）；空串 = 该通道不指定（走闭环/测量工具缺省）。 */
  channelLevelsText: Record<string, string>
  /** 探针单遍时长（秒）草稿；空 = daemon 缺省 1 s。 */
  probeSecondsText: string
  /** 探针重复遍数草稿；空 = daemon 缺省 1 遍。 */
  probeRepeatsText: string
  /**
   * 可选测量位置草稿（多点测量用）：全部留空 = 不发任何 position_* 字段，单点请求与旧版一致。
   * 填了 positionIdText 才把 label/role/weight 一起发出去（role 默认 design）。
   */
  positionIdText: string
  positionLabelText: string
  positionRole: 'design' | 'validation'
  positionWeightText: string
  /** null = 由测量工具决定。 */
  sampleRate: number | null
  groups: CalibV3GroupsResponse | null
  groupsPhase: CalibV3Phase
  groupsError: CalibrationErrorInfo | null
  curves: CalibV3CurvesResponse | null
  curvesPhase: CalibV3Phase
  curvesError: CalibrationErrorInfo | null
  /** T444：是否在已保存曲线列表里显示被取代的旧版本（GET include_superseded=true）。 */
  curvesIncludeSuperseded: boolean
  curve: CalibV3CurveDraftState
  measure: CalibV3MeasureState
  /** 工程保存的测点列表（刷新/换工程/测量成功后读取；不依赖最新报告）。 */
  savedPositions: CalibV3SavedPositionsState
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
    // T380：默认闭环（目标 80 dB SPL）+ 低音炮默认低频扫频；其余字段保持原默认（探针/逐通道电平留空）。
    targetSplEnabled: true,
    targetSplText: String(CALIB_V3_TARGET_SPL_DEFAULT_DB),
    subBandEnabled: true,
    channelLevelsText: {},
    probeSecondsText: '',
    probeRepeatsText: '',
    positionIdText: '',
    positionLabelText: '',
    positionRole: 'design',
    positionWeightText: '',
    sampleRate: null,
    groups: null,
    groupsPhase: 'loading',
    groupsError: null,
    curves: null,
    curvesPhase: 'loading',
    curvesError: null,
    curvesIncludeSuperseded: false,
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
      cancelling: false,
      positionQueue: [],
      queueIndex: -1,
      queueCompleted: 0,
      queueStatus: 'idle'
    },
    savedPositions: { phase: 'idle', data: null, error: null },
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
    totalLatencyBudgetText: '',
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
    mergedReceipt: null,
    rollbackReceipt: null,
    rollbackFailure: null,
    applyFailure: null,
    applyFailureMode: null,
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

/** 校验通过的测量位置元数据（只含用户实际提供的字段；role 有 id 时按选择发送）。 */
export interface CalibV3PositionMetadata {
  position_id: string
  position_label?: string
  position_role?: 'design' | 'validation'
  position_weight?: number
}

export type PositionDraftCheck =
  | { ok: true; metadata: CalibV3PositionMetadata | null }
  | { ok: false; reasonKey: string }

/** 测量位置草稿的局部更新（页面输入控件通过 setMeasurePositionDraft 写回 store）。 */
export interface CalibV3PositionDraftPatch {
  positionIdText?: string
  positionLabelText?: string
  positionRole?: 'design' | 'validation'
  positionWeightText?: string
}

const POSITION_ID_RE = /^[A-Za-z0-9_-]{1,64}$/
/** 十进制/科学计数文本（weight 输入框是 text + inputmode=decimal，不用 type=number）。 */
const DECIMAL_TEXT_RE = /^[+-]?(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?$/
export const CALIB_V3_POSITION_WEIGHT_MIN = 0.05
export const CALIB_V3_POSITION_WEIGHT_MAX = 2.0

/**
 * 校验测量位置草稿（与后端单点测量 inputs 的 position_* 规则同口径）：
 * - 所有位置字段留空（role 为空或仍为默认 design、无 label/weight）=> metadata=null，不发任何位置字段；
 * - 没有（去空白后的）position_id 却给了 label / role / weight => 无效（孤立元数据）；
 * - position_id：去空白后 ASCII [A-Za-z0-9_-]，长度 1..64；
 * - position_label：去空白后非空时长度 1..128，否则不发该字段；
 * - position_role：只接受 design|validation；有 id 且未选时按 design；
 * - position_weight：空白不发；否则必须是 0.05..=2.0 的有限数。
 */
export function parsePositionDraft(
  idText = '',
  labelText = '',
  roleText = '',
  weightText = ''
): PositionDraftCheck {
  const id = idText.trim()
  const label = labelText.trim()
  const role = roleText.trim()
  const weight = weightText.trim()
  if (id.length === 0) {
    const roleIsDefaultOrBlank = role.length === 0 || role === 'design'
    if (label.length > 0 || weight.length > 0 || !roleIsDefaultOrBlank) {
      return { ok: false, reasonKey: 'calibV3.step1.positionNeedsId' }
    }
    return { ok: true, metadata: null }
  }
  if (!POSITION_ID_RE.test(id)) return { ok: false, reasonKey: 'calibV3.step1.positionIdInvalid' }
  if (label.length > 128) return { ok: false, reasonKey: 'calibV3.step1.positionLabelInvalid' }
  const resolvedRole = role.length === 0 ? 'design' : role
  if (resolvedRole !== 'design' && resolvedRole !== 'validation') {
    return { ok: false, reasonKey: 'calibV3.step1.positionRoleInvalid' }
  }
  const metadata: CalibV3PositionMetadata = { position_id: id, position_role: resolvedRole }
  if (label.length > 0) metadata.position_label = label
  if (weight.length > 0) {
    if (!DECIMAL_TEXT_RE.test(weight)) return { ok: false, reasonKey: 'calibV3.step1.positionWeightInvalid' }
    const value = Number(weight)
    if (!Number.isFinite(value) || value < CALIB_V3_POSITION_WEIGHT_MIN || value > CALIB_V3_POSITION_WEIGHT_MAX) {
      return { ok: false, reasonKey: 'calibV3.step1.positionWeightInvalid' }
    }
    metadata.position_weight = value
  }
  return { ok: true, metadata }
}

/** 测量请求的输入（T377 的字段全部可选：都不给时请求与旧版逐字一致）。 */
export interface MeasureRequestInput {
  audible: boolean
  project: string
  channelsText: string
  levelText: string
  sampleRate: number | null
  /** 勾了「按目标声压自动配平」（默认开；显式取消才走旧固定电平路径）。 */
  targetSplEnabled?: boolean
  /** 目标声压草稿文本（dB SPL，60..=95）。 */
  targetSplText?: string
  /** 勾了「低音炮用低频扫频」。 */
  subBandEnabled?: boolean
  /** /groups 里 sub 组的通道（由调用方从后端派生结果取，本函数不碰组语义）。 */
  subChannels?: readonly number[]
  /** 逐通道电平草稿（键 = 通道号；空串 = 该通道不指定）。 */
  channelLevels?: Readonly<Record<string, string>>
  /** 探针单遍时长（秒）草稿；空 = daemon 缺省。 */
  probeSecondsText?: string
  /** 探针重复遍数草稿；空 = daemon 缺省。 */
  probeRepeatsText?: string
  /** 可选测量位置草稿：全空 = 不发任何 position_* 字段（旧单点请求不变）。 */
  positionIdText?: string
  positionLabelText?: string
  positionRole?: string
  positionWeightText?: string
}

/** 目标声压输入：空/非法 = null；合法 = 数值（60..=95）。 */
export function parseTargetSplText(text: string): number | null {
  const trimmed = text.trim()
  if (trimmed.length === 0) return null
  const value = Number(trimmed)
  if (!Number.isFinite(value) || value < CALIB_V3_TARGET_SPL_MIN_DB || value > CALIB_V3_TARGET_SPL_MAX_DB) return null
  return value
}

/** 探针输入：空 = 不传该键（daemon 缺省）；非法 = null。 */
export function parseProbeText(secondsText: string, repeatsText: string): CalibV3MeasureProbe | null {
  const probe: CalibV3MeasureProbe = {}
  const seconds = secondsText.trim()
  if (seconds.length > 0) {
    const value = Number(seconds)
    if (!Number.isFinite(value) || value < CALIB_V3_PROBE_MIN_SECONDS || value > CALIB_V3_PROBE_MAX_SECONDS) return null
    probe.seconds = value
  }
  const repeats = repeatsText.trim()
  if (repeats.length > 0) {
    const value = Number(repeats)
    if (!Number.isInteger(value) || value < CALIB_V3_PROBE_MIN_REPEATS || value > CALIB_V3_PROBE_MAX_REPEATS) return null
    probe.repeats = value
  }
  return probe
}

export type ChannelLevelsParse =
  | { ok: true; levels: CalibV3MeasureChannelLevel[] | undefined }
  | { ok: false; reasonKey: string; channel: number | null }

/**
 * 逐通道电平草稿 → `inputs.levels`。
 *
 * 规则：空白 = 该通道不指定；**只发填了值的通道**（按通道号升序）；通道号必须是本次
 * `channels` 里的（后端要求 levels ⊆ channels，越界会被 400 拒，所以这里先拦一次）。
 */
export function parseChannelLevels(
  levels: Readonly<Record<string, string>>,
  channels: readonly number[] | undefined
): ChannelLevelsParse {
  const filled: Array<[number, string]> = []
  for (const [key, text] of Object.entries(levels)) {
    if (text.trim().length === 0) continue
    const channel = Number(key)
    if (!Number.isSafeInteger(channel) || channel < 0) return { ok: false, reasonKey: 'calibV3.step1.levelInvalid', channel: null }
    filled.push([channel, text])
  }
  if (filled.length === 0) return { ok: true, levels: undefined }
  if (channels === undefined) return { ok: false, reasonKey: 'calibV3.step1.levelNeedsChannels', channel: null }
  filled.sort((left, right) => left[0] - right[0])
  const parsed: CalibV3MeasureChannelLevel[] = []
  for (const [channel, text] of filled) {
    if (!channels.includes(channel)) return { ok: false, reasonKey: 'calibV3.step1.channelNotMeasured', channel }
    const value = Number(text.trim())
    if (!Number.isFinite(value) || value < CALIB_V3_LEVEL_MIN_DBFS || value > CALIB_V3_LEVEL_MAX_DBFS) {
      return { ok: false, reasonKey: 'calibV3.step1.levelInvalid', channel }
    }
    parsed.push({ channel, level_dbfs: value })
  }
  return { ok: true, levels: parsed }
}

/**
 * sub 组通道（从 GET /groups 的派生结果取，**不写死通道号**）。
 * 组派生不出来时返回空数组 —— 调用方据此不发 `bands`（绝不发一个会被 400 拒的请求）。
 */
export function subGroupChannels(groups: CalibV3GroupsResponse | null): number[] {
  const group = groups?.groups.find((entry) => entry.id === 'sub')
  return group === undefined ? [] : [...group.channels].sort((left, right) => left - right)
}

/**
 * 低音炮带限条目（20–200 Hz）：只覆盖「sub 组通道 ∩ 本次测量通道」。
 * 交集为空 = 不发 bands（页面上会说明为什么没生效）。
 */
export function subBandEntries(
  subChannels: readonly number[],
  channels: readonly number[] | undefined
): CalibV3MeasureChannelBand[] {
  if (channels === undefined) return []
  const measured: readonly number[] = channels
  return subChannels
    .filter((channel) => measured.includes(channel))
    .sort((left, right) => left - right)
    .map((channel) => ({ channel, start_hz: CALIB_V3_SUB_BAND_START_HZ, end_hz: CALIB_V3_SUB_BAND_END_HZ }))
}

/**
 * 校验并构造测量请求（audible 必须显式 true；空输入 = 不传该字段）。
 *
 * T377 的加法字段之间有一条优先级，与 daemon 同口径：
 *   逐通道电平 `levels`（给了就不再搜索） > 目标声压 `target_spl_db`（闭环） > 旧 `level_dbfs`。
 *
 * T380 起页面**默认勾上**闭环与低音炮带限，所以不动的默认请求就是
 * `{audible, target_spl_db: 80, channels, bands}`（不带 `level_dbfs`）；
 * 三者都不给 + 没勾带限仍是旧版**逐字一致**的请求，保留为显式取消勾选时的回归路径。
 */
export function buildMeasureRequest(input: MeasureRequestInput): MeasureInputCheck {
  if (!input.audible) return { ok: false, reasonKey: 'calibV3.step1.audibleRequired' }
  const project = normalizeProject(input.project)
  if (input.project.trim().length > 0 && project === null) return { ok: false, reasonKey: 'calibV3.step1.projectInvalid' }
  const channels = parseChannelsText(input.channelsText)
  if (channels.channels === null) return { ok: false, reasonKey: 'calibV3.step1.channelsInvalid' }

  const levels = parseChannelLevels(input.channelLevels ?? {}, channels.channels)
  if (!levels.ok) return { ok: false, reasonKey: levels.reasonKey }

  // 目标声压只在「勾了 + 没有逐通道电平」时生效：两个来源同时给会打架（后端也是电平优先）。
  let target: number | null = null
  if (input.targetSplEnabled === true && levels.levels === undefined) {
    target = parseTargetSplText(input.targetSplText ?? String(CALIB_V3_TARGET_SPL_DEFAULT_DB))
    if (target === null) return { ok: false, reasonKey: 'calibV3.step1.targetInvalid' }
    // 闭环要按通道逐个配平：没有显式通道列表后端一定 400（E_MEASURE_CHANNEL）。
    if (channels.channels === undefined) return { ok: false, reasonKey: 'calibV3.step1.targetNeedsChannels' }
  }

  // 旧「电平（dBFS）」只在闭环和逐通道电平都不生效时才发（保持旧行为）。
  let level: number | undefined
  if (target === null && levels.levels === undefined) {
    const parsed = parseLevelText(input.levelText)
    if (parsed === null) return { ok: false, reasonKey: 'calibV3.step1.levelInvalid' }
    level = parsed
  }

  // 低音炮带限：只对 sub 组通道 ∩ 本次通道生效；交集为空就不发（不替后端编通道）。
  let bands: CalibV3MeasureChannelBand[] = []
  if (input.subBandEnabled === true) {
    const subChannels = input.subChannels ?? []
    if (subChannels.length > 0 && channels.channels === undefined) {
      return { ok: false, reasonKey: 'calibV3.step1.bandNeedsChannels' }
    }
    bands = subBandEntries(subChannels, channels.channels)
  }

  // 探针：只有闭环用得上；全空 = 不传（daemon 缺省 1 s × 1 遍）。
  let probe: CalibV3MeasureProbe | undefined
  if (target !== null) {
    const parsed = parseProbeText(input.probeSecondsText ?? '', input.probeRepeatsText ?? '')
    if (parsed === null) return { ok: false, reasonKey: 'calibV3.step1.probeInvalid' }
    if (parsed.seconds !== undefined || parsed.repeats !== undefined) probe = parsed
  }

  // 可选测量位置：全部留空 => 不加任何 position_* 键（旧请求保持逐字一致）。
  const position = parsePositionDraft(
    input.positionIdText ?? '',
    input.positionLabelText ?? '',
    input.positionRole ?? '',
    input.positionWeightText ?? ''
  )
  if (!position.ok) return { ok: false, reasonKey: position.reasonKey }

  const inputs: CalibV3MeasureJobRequest['inputs'] = { audible: true }
  if (project !== null) inputs.project = project
  if (channels.channels !== undefined) inputs.channels = channels.channels
  if (level !== undefined) inputs.level_dbfs = level
  if (input.sampleRate !== null) inputs.sample_rate_hz = input.sampleRate
  if (target !== null) inputs.target_spl_db = target
  if (levels.levels !== undefined) inputs.levels = levels.levels
  if (bands.length > 0) inputs.bands = bands
  if (probe !== undefined) inputs.probe = probe
  if (position.metadata !== null) {
    inputs.position_id = position.metadata.position_id
    if (position.metadata.position_label !== undefined) inputs.position_label = position.metadata.position_label
    if (position.metadata.position_role !== undefined) inputs.position_role = position.metadata.position_role
    if (position.metadata.position_weight !== undefined) inputs.position_weight = position.metadata.position_weight
  }
  return { ok: true, request: { kind: 'single_point_measure', inputs } }
}

/* -------------------------------------- 第 1 步新控件的派生状态（纯函数） */

/** 翻译函数（与 calibV3ErrorText 同风格：纯函数 + 传入 t，方便单测）。 */
export type TranslateFn = (key: string, params?: Record<string, unknown>) => string

/** 一位小数的显示文本（57 → "57.0"；不补多余的 0）。 */
export function oneDecimal(value: number): string {
  return (Math.round(value * 10) / 10).toFixed(1)
}

/** 「电平（dBFS）」输入框当前归谁管：手填 / 由目标声压配平 / 由逐通道电平决定。 */
export type LevelFieldMode = 'manual' | 'target' | 'channelLevels'

export function levelFieldMode(input: {
  targetSplEnabled: boolean
  channelLevels: Readonly<Record<string, string>>
}): LevelFieldMode {
  if (hasChannelLevel(input.channelLevels)) return 'channelLevels'
  return input.targetSplEnabled ? 'target' : 'manual'
}

/** 逐通道电平草稿里有没有任何非空值。 */
export function hasChannelLevel(levels: Readonly<Record<string, string>>): boolean {
  return Object.values(levels).some((text) => text.trim().length > 0)
}

/**
 * 「低音炮用低频扫频」勾选后给用户的一句实话（null = 没勾，不显示）。
 * 说清楚它到底会不会生效、落到哪些通道上 —— 不让勾选看起来生效但其实没发 bands。
 */
export function subBandNoteKey(input: {
  enabled: boolean
  subChannels: readonly number[]
  channelsText: string
}): { key: string; params?: Record<string, unknown> } | null {
  if (!input.enabled) return null
  if (input.subChannels.length === 0) return { key: 'calibV3.step1.subBandNoGroups' }
  const parsed = parseChannelsText(input.channelsText).channels
  const sub = input.subChannels.join(', ')
  // 通道输入非法（null）也按「还没填通道」提示：通道框自己已经有红字校验。
  if (parsed === undefined || parsed === null) return { key: 'calibV3.step1.subBandNeedsChannels', params: { sub } }
  const measured: readonly number[] = parsed
  const hit = input.subChannels.filter((channel) => measured.includes(channel))
  if (hit.length === 0) {
    return { key: 'calibV3.step1.subBandNotMeasured', params: { sub, channels: measured.join(', ') } }
  }
  return {
    key: 'calibV3.step1.subBandActive',
    params: { channels: hit.join(', '), start: CALIB_V3_SUB_BAND_START_HZ, end: CALIB_V3_SUB_BAND_END_HZ }
  }
}

/* ---------------------------------------- 闭环电平搜索（level_search）文案 */

const LEVEL_ROUND_STATUS_KEYS: Record<string, string> = {
  continue: 'calibV3.levelSearch.status.continue',
  converged: 'calibV3.levelSearch.status.converged',
  exhausted: 'calibV3.levelSearch.status.exhausted',
  impossible: 'calibV3.levelSearch.status.impossible'
}

/** 一轮的状态翻成人话；后台将来加了新状态就原样带上（不猜成「未知错误」）。 */
export function levelRoundStatusText(status: string, t: TranslateFn): string {
  const key = LEVEL_ROUND_STATUS_KEYS[status]
  return key === undefined ? t('calibV3.levelSearch.statusUnknown', { status }) : t(key)
}

/** 闭环失败码 → 页面上那句中文主句（daemon 的 code/message 仍然原样显示在它下面）。 */
export function levelSearchFailureKey(code: string | null | undefined): string | null {
  if (code === E_LEVEL_SEARCH_NOT_CONVERGED || code === E_LEVEL_SEARCH_IMPOSSIBLE) return 'calibV3.levelSearch.failedHint'
  if (code === E_LEVEL_SEARCH_INVALID) return 'calibV3.levelSearch.invalidHint'
  return null
}

/** 渲染后的一轮（页面直接画、测试直接断言，都是**纯字符串**）。 */
export interface CalibV3LevelSearchRoundView {
  round: number
  /** 后台的原始状态名（continue/converged/…）。 */
  statusCode: string
  /** 一行话：第 1 轮：通道 0 实测 57.0 dB SPL → 下一个电平 -48.0 dBFS */
  line: string
  /** 本轮状态与耗时：已收敛 · 16.4 秒 */
  meta: string
  code: string | null
  reason: string | null
  failed: boolean
}

export interface CalibV3LevelSearchView {
  /** 目标/容差/起始电平/最多轮数。 */
  targetLine: string
  rounds: CalibV3LevelSearchRoundView[]
  converged: boolean
  /** 收敛后每通道的电平与实测 SPL（失败时为空数组：daemon 不给 final_levels）。 */
  finalLevels: string[]
  /** 探针阶段总耗时（秒，一位小数）。 */
  totalElapsed: string
}

function lastProbeSpl(search: CalibV3LevelSearch): Map<number, number> {
  const converged = search.rounds.filter((round) => round.status === 'converged')
  const source = converged.length > 0 ? converged[converged.length - 1] : search.rounds[search.rounds.length - 1]
  const spl = new Map<number, number>()
  for (const probe of source?.probes ?? []) spl.set(probe.channel, probe.spl_peak_db)
  return spl
}

/**
 * report.json 的 `level_search` 段 → 页面文案。
 *
 * 每一轮都渲染（包括失败那一轮）：daemon 的口径是「绝不拿最后一轮冒充收敛结果」，页面照抄这个
 * 态度 —— 收敛才显示 final_levels，没收敛就只显示每一轮实测 + 失败原文。
 */
export function levelSearchView(search: CalibV3LevelSearch | null, t: TranslateFn): CalibV3LevelSearchView | null {
  if (search === null) return null
  const separator = t('calibV3.levelSearch.probeSeparator')
  const rounds: CalibV3LevelSearchRoundView[] = search.rounds.map((round) => {
    const next = new Map<number, number>(round.next_levels.map((level) => [level.channel, level.level_dbfs]))
    const probes = round.probes.map((probe) => {
      const nextLevel = next.get(probe.channel)
      const spl = oneDecimal(probe.spl_peak_db)
      return nextLevel === undefined
        ? t('calibV3.levelSearch.probeNoNext', { channel: probe.channel, spl })
        : t('calibV3.levelSearch.probeWithNext', {
            channel: probe.channel,
            spl,
            level: oneDecimal(nextLevel)
          })
    })
    return {
      round: round.round,
      statusCode: round.status,
      line: t('calibV3.levelSearch.roundLine', { round: round.round, probes: probes.join(separator) }),
      meta: t('calibV3.levelSearch.roundMeta', {
        status: levelRoundStatusText(round.status, t),
        elapsed: oneDecimal(round.elapsed_seconds)
      }),
      code: round.code,
      reason: round.reason,
      failed: round.status === 'exhausted' || round.status === 'impossible'
    }
  })
  const spl = lastProbeSpl(search)
  const finalLevels = search.final_levels.map((level) => {
    const measured = spl.get(level.channel)
    const levelText = oneDecimal(level.level_dbfs)
    return measured === undefined
      ? t('calibV3.levelSearch.finalNoSpl', { channel: level.channel, level: levelText })
      : t('calibV3.levelSearch.finalLine', { channel: level.channel, level: levelText, spl: oneDecimal(measured) })
  })
  return {
    targetLine: t('calibV3.levelSearch.targetLine', {
      spl: oneDecimal(search.target_spl_db),
      tolerance: oneDecimal(search.tolerance_db),
      start: oneDecimal(search.start_level_dbfs),
      rounds: search.max_rounds
    }),
    rounds,
    converged: search.converged,
    finalLevels,
    totalElapsed: oneDecimal(search.total_elapsed_seconds)
  }
}

/** 当前草案是否还能作为「新版本」提交（选中的曲线仍是当前版本）。 */
export function draftIsVersionOfCurrent(draft: CalibV3CurveDraftState): boolean {
  return draft.selectedId !== null && draft.detail !== null && draft.detail.superseded_by === null
}

/**
 * T445：选中/读取的是已被取代的旧版本。
 * 这种草案不能走 PUT 新版本（不能修改旧版本）；保存会另存为一条新的当前曲线（POST 新建），
 * 界面必须把按钮文案与保存后果明确告知用户，不能显示成普通的「保存」。
 */
export function draftIsSupersededVersion(draft: CalibV3CurveDraftState): boolean {
  return draft.selectedId !== null && draft.detail !== null && draft.detail.superseded_by !== null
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
  totalLatencyBudgetText?: string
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
  const budgetRaw = (input.totalLatencyBudgetText ?? '').trim()
  let budgetMs: number | null = null
  if (budgetRaw.length > 0) {
    if (!/^(?:\d+(?:\.\d*)?|\.\d+)$/.test(budgetRaw)) {
      return { ok: false, reasonKey: 'calibV3.step3.budgetInvalid' }
    }
    const parsed = Number(budgetRaw)
    if (!Number.isFinite(parsed) || parsed <= 0) {
      return { ok: false, reasonKey: 'calibV3.step3.budgetInvalid' }
    }
    budgetMs = parsed
  }
  const inputs: CalibV3SolveJobRequest['inputs'] = { group_curves: { [input.group]: input.curveId } }
  if (project !== null) inputs.project = project
  if (budgetMs !== null) inputs.total_latency_budget_ms = budgetMs
  return { ok: true, request: { kind: CALIB_V3_SOLVE_JOB_KIND, inputs } }
}

/**
 * 方案是否已应用：只认 daemon 事实 / 成功回执，不乐观推断。
 *
 * T460：job.apply_state='rolled_back' 是 daemon 对 raw apply 的终态事实，必须压过之前成功留下的粘性
 * state.solve.applied —— 否则别的客户端回滚、或 rollback 请求在 commit 后响应丢失时，页面会永久停在
 * 「已应用」，apply 被本地 solve_already_applied 挡住。唯一例外：当前生效的是合并 apply
 * （mergedReceipt !== null）—— 合并路径有意不回写 job.apply_state，从更早 raw apply 遗留的 rolled_back
 * 不能清掉刚成功的合并应用；raw 成功 / 回滚成功 / 新一轮 apply 失败都会清掉 mergedReceipt。
 */
export function solveIsApplied(solve: CalibV3SolveState): boolean {
  if (solve.mergedReceipt !== null) return true
  if (solve.job !== null && (solve.job.apply_state === 'applied' || solve.job.apply_state === 'rolled_back')) {
    return solve.job.apply_state === 'applied'
  }
  if (solve.applied) return true
  if (solve.summary !== null && solve.summary.applied) return true
  return false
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
  /** T444：切换「显示被取代版本」并重读列表（默认 false：只含当前版本）。 */
  setCurveListIncludeSuperseded(value: boolean): Promise<CalibV3Result<CalibV3CurvesResponse>>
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
  /** 读取当前工程已保存的测点（只读）。工程为空/非法时不发请求并清为 idle。 */
  loadSavedPositions(): Promise<CalibV3Result<CalibV3MeasurementPositionsResponse | null>>
  clearMeasurement(): void
  /** T452：只清测量请求/轮询错误（保留当前 job/报告）；草稿变化且无活动 job 时由视图调用。 */
  clearMeasureError(): void
  /** 更新可选测量位置草稿（只覆盖传入字段；全部留空 = 不发 position_*）。 */
  setMeasurePositionDraft(patch: CalibV3PositionDraftPatch): void
  /** 把当前测点草稿加入测点队列（必须有效且带测点 ID；存为快照，之后改草稿不影响已加入项）。 */
  addMeasurementPosition(): CalibV3Result<CalibV3PositionMetadata>
  /** 从测点队列移除一项（测量进行中不允许修改队列）。 */
  removeMeasurementPosition(index: number): CalibV3Result<CalibV3PositionMetadata>
  setSolveGroup(groupId: string): void
  setSolveCurve(curveId: string): void
  /** 更新求解总延迟预算草稿文本（空=不发字段）。 */
  setSolveBudgetText(text: string): void
  syncSolveSelection(): void
  startSolve(): Promise<CalibV3Result<{ job_id: string }>>
  cancelSolve(): Promise<CalibV3Result<null>>
  pollSolveOnce(jobId: string): Promise<void>
  refreshSolveJob(): Promise<CalibV3Result<null>>
  stopSolvePolling(): void
  clearSolve(): void
  applySolve(): Promise<CalibV3Result<CalibV3ApplyReceipt>>
  /** 第 4 步高级/排障：直接应用原始方案（raw apply，会覆盖路由/低音管理；视图必须先二次确认）。 */
  applyRawSolve(): Promise<CalibV3Result<CalibV3ApplyReceipt>>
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
  /** 队列运行中当前已创建并等待终态的 job id；创建/转场间隙为 null。 */
  let activeQueueJobId: string | null = null
  let solveTimer: TimerHandle | null = null
  let solvePollingJobId: string | null = null
  /** T458：对比读取的单调请求序号；只有最新一次请求可以写 state（切组/换工程/重读都作废旧在飞响应）。 */
  let compareRequestSeq = 0
  /** T459：第 2 步列表/详情读取的单调请求序号；只有最新一次请求或更新的本地动作可以写 state。 */
  let groupsRequestSeq = 0
  let curvesRequestSeq = 0
  let curveDetailRequestSeq = 0
  let savedPositionsRequestSeq = 0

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
    const seq = ++groupsRequestSeq
    state.groupsPhase = 'loading'
    state.groupsError = null
    try {
      const response = await deps.api.getGroups()
      if (seq !== groupsRequestSeq) {
        return { ok: false, error: localError('groups_superseded', 'a newer derived-groups request replaced this one') }
      }
      state.groups = response
      state.curve.group = chooseGroup(response)
      state.groupsPhase = response.source === 'unavailable' || response.groups.length === 0 ? 'unavailable' : 'ready'
      syncSolveSelection()
      return { ok: true, value: response }
    } catch (error) {
      if (seq !== groupsRequestSeq) {
        return { ok: false, error: localError('groups_superseded', 'a newer derived-groups request replaced this one') }
      }
      state.groupsPhase = 'error'
      state.groupsError = classifyCalibrationError(error)
      return failure(error)
    }
  }

  async function loadCurves(): Promise<CalibV3Result<CalibV3CurvesResponse>> {
    const seq = ++curvesRequestSeq
    state.curvesPhase = 'loading'
    state.curvesError = null
    try {
      const project = normalizeProject(state.project)
      // 默认请求体保持 { project } 不变；只有用户打开「显示被取代版本」才带 includeSuperseded=true。
      const params: { project?: string; includeSuperseded?: boolean } = project === null ? {} : { project }
      if (state.curvesIncludeSuperseded) params.includeSuperseded = true
      const response = await deps.api.listCurves(params)
      if (seq !== curvesRequestSeq) {
        return { ok: false, error: localError('curves_superseded', 'a newer target-curve list request replaced this one') }
      }
      state.curves = response
      state.curvesPhase = 'ready'
      syncSolveSelection()
      return { ok: true, value: response }
    } catch (error) {
      if (seq !== curvesRequestSeq) {
        return { ok: false, error: localError('curves_superseded', 'a newer target-curve list request replaced this one') }
      }
      state.curvesPhase = 'error'
      state.curvesError = classifyCalibrationError(error)
      return failure(error)
    }
  }

  /**
   * 读取当前工程已保存的测点（只读，GET /api/calibration/measurement/positions）。
   * - 工程为空/非法：不发请求，清回 idle（避免把旧工程的测点留在页面上）。
   * - 响应只在请求序号最新且工程未变时应用；晚到的旧响应返回 superseded，不碰 state。
   * - 任何失败只写 savedPositions（error 分类 + data=null），不编造测点；不影响测量结果。
   */
  async function loadSavedPositions(): Promise<CalibV3Result<CalibV3MeasurementPositionsResponse | null>> {
    const project = normalizeProject(state.project)
    if (project === null) {
      savedPositionsRequestSeq += 1
      state.savedPositions.phase = 'idle'
      state.savedPositions.data = null
      state.savedPositions.error = null
      return { ok: true, value: null }
    }
    const seq = ++savedPositionsRequestSeq
    state.savedPositions.phase = 'loading'
    state.savedPositions.data = null
    state.savedPositions.error = null
    try {
      const response = await deps.api.getMeasurementPositions({ project })
      if (seq !== savedPositionsRequestSeq || normalizeProject(state.project) !== project) {
        return { ok: false, error: localError('positions_superseded', 'a newer saved-positions read replaced this one') }
      }
      if (response.project !== project) {
        // 后端回的是别的工程：宁可报错也不把不属于当前工程的测点挂上来。
        throw new ApiError({ status: 200, code: 'invalid_response', message: 'measurement positions response project mismatch' })
      }
      state.savedPositions.data = response
      state.savedPositions.phase = 'ready'
      state.savedPositions.error = null
      return { ok: true, value: response }
    } catch (error) {
      if (seq !== savedPositionsRequestSeq || normalizeProject(state.project) !== project) {
        return { ok: false, error: localError('positions_superseded', 'a newer saved-positions read replaced this one') }
      }
      state.savedPositions.phase = 'error'
      state.savedPositions.data = null
      state.savedPositions.error = classifyCalibrationError(error)
      return { ok: false, error: state.savedPositions.error }
    }
  }

  async function setCurveListIncludeSuperseded(value: boolean): Promise<CalibV3Result<CalibV3CurvesResponse>> {
    state.curvesIncludeSuperseded = value
    return loadCurves()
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
    // T447：用户刚读取/刚保存了一条当前版本 —— 这是 T446「求解默认跟随第 2 步当前草案」的触发点。
    // 只在这里清空旧的求解选择，让随后 loadCurves()/setStep(3) 的 sync 采纳新草案；
    // 普通步骤切换（setStep）不得反复重跑这条覆盖逻辑，否则会吞掉用户在第 3 步的显式选择。
    // 读取被取代的旧版不清空：旧版不是求解候选，用户原来的显式选择应保留（若仍有效）。
    if (detail.superseded_by === null) state.solve.curveId = ''
  }

  async function loadCurve(id: string): Promise<CalibV3Result<CalibV3CurveDetail>> {
    const seq = ++curveDetailRequestSeq
    const project = normalizeProject(state.project)
    state.curve.error = null
    state.curve.rejection = null
    try {
      const detail = await deps.api.getCurve(id, project === null ? {} : { project })
      // T459：换工程也是更新的用户意图 —— 旧工程在飞的详情读取即使晚到，也不能把旧曲线写进新工程。
      if (seq !== curveDetailRequestSeq || normalizeProject(state.project) !== project) {
        return { ok: false, error: localError('curve_superseded', 'a newer target-curve action replaced this read') }
      }
      applyDetail(detail)
      return { ok: true, value: detail }
    } catch (error) {
      if (seq !== curveDetailRequestSeq || normalizeProject(state.project) !== project) {
        return { ok: false, error: localError('curve_superseded', 'a newer target-curve action replaced this read') }
      }
      state.curve.error = classifyCalibrationError(error)
      return failure(error)
    }
  }

  function newCurve(): void {
    // T459：新建/删除/重置/保存都是比在飞详情读取更新的用户意图，旧响应不得把草案改回去。
    curveDetailRequestSeq += 1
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
    curveDetailRequestSeq += 1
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
    curveDetailRequestSeq += 1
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
    curveDetailRequestSeq += 1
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
    if (pollingJobId !== null && pollingJobId !== jobId) return
    if (state.measure.queueStatus === 'running' && activeQueueJobId !== jobId) return
    try {
      const response = await deps.api.getJob(jobId)
      if (pollingJobId !== null && pollingJobId !== jobId) return
      if (state.measure.queueStatus === 'running' && activeQueueJobId !== jobId) return
      state.measure.job = response.job
      const status = response.job.status
      if (status === 'queued' || status === 'running') {
        if (state.measure.queueStatus === 'cancelled' && activeQueueJobId === jobId) {
          activeQueueJobId = null
          stopPolling()
          state.measure.phase = 'cancelled'
          return
        }
        state.measure.phase = 'running'
        scheduleNext(jobId)
        return
      }
      stopPolling()
      if (status === 'succeeded') {
        if (state.measure.queueStatus === 'cancelled' && activeQueueJobId === jobId) {
          activeQueueJobId = null
          state.measure.phase = 'cancelled'
          return
        }
        // 先摘掉队列对当前 job 的引用：报告/已保存测点读取期间重复的 pollOnce 或取消失败不能重入续跑。
        const queuedRun = state.measure.queueStatus === 'running' && activeQueueJobId === jobId
        if (queuedRun) activeQueueJobId = null
        state.measure.phase = 'succeeded'
        await loadReport(jobId)
        // 测量成功 = 项目索引可能新增/更新了测点：立刻重读（失败只记在 savedPositions，不影响测量结果展示）。
        await loadSavedPositions()
        if (queuedRun) await continuePositionQueue()
      } else if (status === 'cancelled') {
        state.measure.phase = 'cancelled'
        if (state.measure.queueStatus === 'running' && activeQueueJobId === jobId) {
          activeQueueJobId = null
          state.measure.queueStatus = 'cancelled'
        }
      } else {
        state.measure.phase = 'failed'
        if (state.measure.queueStatus === 'running' && activeQueueJobId === jobId) {
          activeQueueJobId = null
          state.measure.queueStatus = 'failed'
        }
      }
    } catch (error) {
      state.measure.jobError = classifyCalibrationError(error)
      state.measure.phase = 'failed'
      stopPolling()
      if (state.measure.queueStatus === 'running' && activeQueueJobId === jobId) {
        activeQueueJobId = null
        state.measure.queueStatus = 'failed'
      }
    }
  }

  function startJobPolling(jobId: string): void {
    stopPolling()
    pollingJobId = jobId
    state.measure.polling = true
    scheduleNext(jobId)
  }

  function buildCurrentMeasureCheck(): MeasureInputCheck {
    // sub 组通道来自后端派生结果（组派生不出来时为空 → 不发 bands，不写死通道号）。
    return buildMeasureRequest({ ...state, subChannels: subGroupChannels(state.groups) })
  }

  function applyPositionMetadataToDraft(metadata: CalibV3PositionMetadata): void {
    state.positionIdText = metadata.position_id
    state.positionLabelText = metadata.position_label ?? ''
    state.positionRole = metadata.position_role === 'validation' ? 'validation' : 'design'
    state.positionWeightText = metadata.position_weight === undefined ? '' : String(metadata.position_weight)
  }

  function queueBusy(): boolean {
    return state.measure.starting || state.measure.polling || state.measure.queueStatus === 'running' || state.measure.cancelling
  }

  function addMeasurementPosition(): CalibV3Result<CalibV3PositionMetadata> {
    if (queueBusy()) {
      return { ok: false, error: localError('measure_queue_busy', 'calibV3.step1.queueBusy') }
    }
    const parsed = parsePositionDraft(
      state.positionIdText,
      state.positionLabelText,
      state.positionRole,
      state.positionWeightText
    )
    if (!parsed.ok) return { ok: false, error: localError('invalid_measure_position', parsed.reasonKey) }
    if (parsed.metadata === null) {
      return { ok: false, error: localError('invalid_measure_position', 'calibV3.step1.queueNeedsId') }
    }
    state.measure.positionQueue.push(parsed.metadata)
    return { ok: true, value: parsed.metadata }
  }

  function removeMeasurementPosition(index: number): CalibV3Result<CalibV3PositionMetadata> {
    if (queueBusy()) {
      return { ok: false, error: localError('measure_queue_busy', 'calibV3.step1.queueBusy') }
    }
    if (!Number.isInteger(index) || index < 0 || index >= state.measure.positionQueue.length) {
      return { ok: false, error: localError('measure_queue_item_missing', 'calibV3.step1.queueItemMissing') }
    }
    const [removed] = state.measure.positionQueue.splice(index, 1)
    return { ok: true, value: removed }
  }

  /** 创建当前测点的一次 single_point_measure 任务。调用方负责已设 starting=true 并通过请求校验。 */
  async function createMeasureJobForRun(
    request: CalibV3MeasureJobRequest,
    queued: boolean
  ): Promise<CalibV3Result<{ job_id: string }>> {
    state.measure.report = null
    state.measure.reportError = null
    state.measure.reportNote = null
    try {
      const created = await deps.api.createMeasureJob(request)
      state.measure.phase = 'running'
      state.measure.job = null
      if (queued) activeQueueJobId = created.job_id
      startJobPolling(created.job_id)
      return { ok: true, value: { job_id: created.job_id } }
    } catch (error) {
      state.measure.phase = 'failed'
      state.measure.jobError = classifyCalibrationError(error)
      if (queued) {
        activeQueueJobId = null
        state.measure.queueStatus = 'failed'
      }
      return failure(error)
    } finally {
      state.measure.starting = false
    }
  }

  /** 上一测点确实 succeeded 后才进入下一项；失败/取消/超界都不创建新 job。 */
  async function continuePositionQueue(): Promise<void> {
    if (state.measure.queueStatus !== 'running') return
    if (state.measure.cancelling) {
      state.measure.queueStatus = 'cancelled'
      return
    }
    const queue = state.measure.positionQueue
    const currentIndex = state.measure.queueIndex
    if (currentIndex < 0 || currentIndex >= queue.length) {
      state.measure.queueStatus = 'failed'
      return
    }
    state.measure.queueCompleted = currentIndex + 1
    const nextIndex = currentIndex + 1
    if (nextIndex >= queue.length) {
      state.measure.queueStatus = 'succeeded'
      return
    }
    state.measure.queueIndex = nextIndex
    applyPositionMetadataToDraft(queue[nextIndex])
    const check = buildCurrentMeasureCheck()
    if (!check.ok) {
      state.measure.phase = 'failed'
      state.measure.jobError = localError('invalid_measure_inputs', check.reasonKey)
      state.measure.queueStatus = 'failed'
      return
    }
    state.measure.starting = true
    await createMeasureJobForRun(check.request, true)
  }

  async function startMeasurement(): Promise<CalibV3Result<{ job_id: string }>> {
    // T452：任何一次新尝试都先清上一轮请求错误——包含随后被本地守卫拦下、根本没发请求的路径；
    // 否则旧的 409/500 原文会和新一次本地校验提示一起留在页面上（或单独残留）。
    state.measure.jobError = null
    // detail 必须是 i18n 键：本地守卫错误的 status=0，页面拿不到后端 code，只能翻 detail
    // （英文内部说明会被丢掉，用户读到的会是「校准请求不合法」——与事实不符）。
    if (state.measure.starting) return { ok: false, error: localError('measure_start_in_progress', 'calibV3.step1.measureStarting') }
    if (state.measure.queueStatus === 'running' || activeQueueJobId !== null) {
      return { ok: false, error: localError('measure_start_in_progress', 'calibV3.step1.measureStarting') }
    }
    if (state.measure.positionQueue.length > 0) {
      const first = state.measure.positionQueue[0]
      applyPositionMetadataToDraft(first)
      const check = buildCurrentMeasureCheck()
      if (!check.ok) {
        // A local validation rejection is not a job result: clear any old queue result and stay idle.
        state.measure.queueIndex = 0
        state.measure.queueCompleted = 0
        state.measure.queueStatus = 'idle'
        state.measure.phase = 'failed'
        const error = localError('invalid_measure_inputs', check.reasonKey)
        state.measure.jobError = error
        return { ok: false, error }
      }
      state.measure.starting = true
      state.measure.queueIndex = 0
      state.measure.queueCompleted = 0
      state.measure.queueStatus = 'running'
      return createMeasureJobForRun(check.request, true)
    }
    // 队列为空：与旧版单点行为一致（直接使用当前草稿的 position_* 字段，全空则不发）。
    state.measure.queueIndex = -1
    state.measure.queueCompleted = 0
    state.measure.queueStatus = 'idle'
    const check = buildCurrentMeasureCheck()
    if (!check.ok) return { ok: false, error: localError('invalid_measure_inputs', check.reasonKey) }
    state.measure.starting = true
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
    // T452：新一次取消尝试先清旧错误；若仍无活动 job 或取消失败，本地/服务端各自重新给出当前失败。
    state.measure.jobError = null
    const jobId = pollingJobId ?? state.measure.job?.id ?? null
    if (jobId === null || state.measure.cancelling) {
      return { ok: false, error: localError('no_active_job', 'calibV3.step1.measureNothingToCancel') }
    }
    if (state.measure.queueStatus === 'running' && activeQueueJobId === null) {
      return { ok: false, error: localError('no_active_job', 'calibV3.step1.measureNothingToCancel') }
    }
    state.measure.cancelling = true
    try {
      await deps.api.cancelJob(jobId)
      // Once cancellation is accepted for a queued run, a later succeeded poll (race with the worker)
      // must not move on to the next position or claim the remaining queue succeeded.
      if (state.measure.queueStatus === 'running') state.measure.queueStatus = 'cancelled'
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
    activeQueueJobId = null
    // 保留用户编排好的测点列表，只把本轮运行进度归零；空队列单点行为不变。
    const keptQueue = state.measure.positionQueue
    state.measure = {
      phase: 'idle',
      job: null,
      jobError: null,
      report: null,
      reportError: null,
      reportNote: null,
      polling: false,
      starting: false,
      cancelling: false,
      positionQueue: keptQueue,
      queueIndex: -1,
      queueCompleted: 0,
      queueStatus: 'idle'
    }
  }

  /** T452：只清测量的请求/轮询错误，不动当前 job、进度与报告（草稿变化且无活动 job 时用）。 */
  function clearMeasureError(): void {
    state.measure.jobError = null
  }

  function setMeasurePositionDraft(patch: CalibV3PositionDraftPatch): void {
    if (patch.positionIdText !== undefined) state.positionIdText = patch.positionIdText
    if (patch.positionLabelText !== undefined) state.positionLabelText = patch.positionLabelText
    if (patch.positionRole === 'design' || patch.positionRole === 'validation') {
      state.positionRole = patch.positionRole
    }
    if (patch.positionWeightText !== undefined) state.positionWeightText = patch.positionWeightText
  }


  /* -------------------------------------------------------- 第 3/4 步求解/应用 */

  /** T450：换求解草稿（组/曲线）或工程换了数据来源时，旧 job 的结果/错误不能粘在新选择上。 */
  function clearSolveOutcomeForDraftChange(previousGroup: string, previousCurveId: string): void {
    if (state.solve.group === previousGroup && state.solve.curveId === previousCurveId) return
    // 正在跑的 job 仍归服务端管，不能因为页面换下拉就丢掉轮询/结果；等终态后用户改选再清。
    if (solveIsActive()) return
    clearSolveResult()
    state.solve.phase = 'idle'
  }

  /** 用后端组/曲线同步求解选择（组必须存在；曲线必须属于该组且是当前版本）。 */
  function syncSolveSelection(): void {
    const previousGroup = state.solve.group
    const previousCurveId = state.solve.curveId
    const preferred = state.solve.group.length > 0 ? state.solve.group : state.curve.group
    state.solve.group = defaultSolveGroup(state.groups, preferred)
    const options = solveCurvesForGroup(state.curves?.curves ?? [], state.solve.group)
    if (state.solve.curveId.length > 0 && !options.some((curve) => curve.id === state.solve.curveId)) {
      state.solve.curveId = ''
    }
    // T446/T447：只有当前没有求解选择时，才用第 2 步刚读取/刚保存的当前版本补默认——否则保存前只有一条当前曲线时
    // 自动补上的旧当前版本会在「另存为新曲线」后继续占着下拉，用户以为在求解新副本实际却用了旧版。
    // 用户在第 3 步显式选的曲线（仍属于当前组且仍是当前版本）必须优先保留；setStep(3|4) 只是导航，不能覆盖它。
    if (state.solve.curveId.length === 0) {
      const selected = state.curve.detail
      if (
        state.curve.selectedId !== null &&
        selected !== null &&
        selected.superseded_by === null &&
        options.some((curve) => curve.id === selected.id)
      ) {
        state.solve.curveId = state.curve.selectedId
      } else if (options.length === 1 && options[0] !== undefined) {
        // 没有选中的当前版本且只有一条候选时直接选中；多条时让用户自己选，不替他猜。
        state.solve.curveId = options[0].id
      }
    }
    clearSolveOutcomeForDraftChange(previousGroup, previousCurveId)
  }

  function setSolveGroup(groupId: string): void {
    const previousGroup = state.solve.group
    const previousCurveId = state.solve.curveId
    state.solve.group = groupId
    state.solve.curveId = ''
    syncSolveSelection()
    clearSolveOutcomeForDraftChange(previousGroup, previousCurveId)
  }

  function setSolveCurve(curveId: string): void {
    const previousGroup = state.solve.group
    const previousCurveId = state.solve.curveId
    state.solve.curveId = curveId
    clearSolveOutcomeForDraftChange(previousGroup, previousCurveId)
  }

  function setSolveBudgetText(text: string): void {
    state.solve.totalLatencyBudgetText = text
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
    // T456：拿到真实 detail 即证明这次读取成功 —— 清掉上一轮轮询/刷新失败留下的旧 jobError；
    // 否则刷新成功后第 3 步仍挂着旧读取错误，主按钮和旧错误同时出现。
    state.solve.jobError = null
    state.solve.job = job
    state.solve.inputs = detail.extras.inputs_solve
    state.solve.summary = detail.extras.solve
    state.solve.applyErrorPersisted = detail.extras.apply_error
    // T460：daemon 回读是 raw apply 的终态事实 —— rolled_back 时清掉本地粘性 applied / 旧时刻 / 旧 apply 回执，
    // 让「已回滚」的 job 可以重新应用；mergedReceipt 非空（合并应用仍生效）时不走这条：合并路径
    // 有意不回写 job.apply_state，更早 raw apply 遗留的 rolled_back 不能清掉刚成功的合并应用。
    if (job.apply_state === 'rolled_back' && state.solve.mergedReceipt === null) {
      state.solve.applied = false
      state.solve.appliedAt = null
      state.solve.applyReceipt = null
    } else {
      state.solve.applied = solveIsApplied(state.solve)
      const appliedAt = job.apply?.applied_at ?? null
      if (appliedAt !== null) state.solve.appliedAt = appliedAt
    }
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
      const info = classifyCalibrationError(error)
      state.solve.jobError = info
      // T457：轮询读失败 ≠ 后台 job 失败。只有 404/401/not_wired 这类再读也不会好的错误才停；
      // 其它（网络中断、超时、5xx、响应不合法…）保持 running 并继续按 interval 读取，
      // 这样首次读取就失败时刚创建的 job id 也不会丢，页面还能取消，后续读成功由 applySolveDetail 清旧错。
      if (info.category === 'not_found' || info.category === 'unauthorized' || info.category === 'not_wired') {
        state.solve.phase = 'failed'
        stopSolvePolling()
        return
      }
      state.solve.phase = 'running'
      scheduleSolveNext(jobId)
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
    state.solve.mergedReceipt = null
    state.solve.applyFailure = null
    state.solve.applyFailureMode = null
    state.solve.applyErrorPersisted = null
    state.solve.rollbackReceipt = null
    state.solve.rollbackFailure = null
    state.solve.applied = false
    state.solve.appliedAt = null
  }

  function solveIsActive(): boolean {
    const status = state.solve.job?.status
    // T457：只有仍在轮询/创建中，或处于 running 阶段的 queued/running job 才挡新求解。
    // 轮询因致命读取错误停掉后（phase=failed），旧 job detail 的 running 只是陈旧事实，不能把新求解也锁死。
    const jobLive = (status === 'queued' || status === 'running') && (state.solve.phase === 'running' || state.solve.phase === 'creating')
    return state.solve.polling || state.solve.starting || jobLive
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
      project: state.project,
      totalLatencyBudgetText: state.solve.totalLatencyBudgetText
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
   * 应用方案（主路径，T401）：POST /api/model/calibration {job} —— T374 合并 apply。
   *
   * 一步到位：daemon 从该 solve job 读 solution.json、按当前 model 现算指纹生成产物，
   * 只把模态 EQ 合并进 model 每 lane PEQ 并立即生效；路由/分频/低音管理保留。
   * 只有 mode:"merged" 才回执成功；失败把 daemon 的 code/message/details **原样**留在
   * applyFailure 里（不改写、不降级成"未知错误"），并回读一次 job。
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
    // T453：开始新一轮应用即清掉上一轮回滚的回执/失败；成功后不能同时显示旧的「已回滚」回执。
    state.solve.rollbackReceipt = null
    state.solve.rollbackFailure = null
    state.solve.applyFailure = null
    state.solve.applyFailureMode = null
    state.solve.mergedReceipt = null
    try {
      const merged = await deps.api.applyMergedSolve(job.id)
      const receipt: CalibV3ApplyReceipt = { ...mergedApplySummary(merged) }
      state.solve.mergedReceipt = merged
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
      state.solve.applyFailureMode = 'merged'
      state.solve.mergedReceipt = null
      state.solve.applied = false
      await refreshSolveJob()
      return failure(error)
    } finally {
      state.solve.applying = false
    }
  }

  /**
   * 直接应用原始方案（高级/排障入口，T401）：POST /jobs/{id}/apply 旧单发（{}）。
   *
   * 警告：raw plan 的 content/crossover/matrix/routing 是 identity，会把设计路由/低音管理覆盖掉；
   * 视图侧必须经二次确认（useConfirmGate + ConfirmDialog）才允许调用本函数。
   * 失败时同样把 daemon 的 code/message/details 原样留在 applyFailure，并回读一次 job。
   */
  async function applyRawSolve(): Promise<CalibV3Result<CalibV3ApplyReceipt>> {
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
    // raw apply 只按 daemon 的 raw apply 事实判重（合并应用成功不算 raw 已应用：排障入口仍可用）。
    const rawAlreadyApplied = job.apply_state === 'applied' || state.solve.summary.applied === true
    if (rawAlreadyApplied) {
      return { ok: false, error: localError('solve_already_applied', 'this solve job has already been applied directly') }
    }
    state.solve.applying = true
    // T453：raw apply 同样是一轮新应用 —— 清掉上一轮回滚回执/失败，避免成功回执旁挂着旧回滚状态。
    state.solve.rollbackReceipt = null
    state.solve.rollbackFailure = null
    state.solve.applyFailure = null
    state.solve.applyFailureMode = null
    // T454：不要在请求前清 mergedReceipt/applied —— 合并已应用时 raw 是排障覆盖入口，
    // 若 raw 失败，上一轮合并应用仍在生效，必须保留其回执与回滚入口；只有 raw 成功才替换。
    try {
      const outcome = await deps.api.applyJob(job.id)
      const receipt = receiptFromOutcome(outcome)
      state.solve.applyReceipt = receipt
      // T454：raw 成功才作废旧的合并回执（raw 的 identity 路由已经覆盖了合并结果）。
      state.solve.mergedReceipt = null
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
      state.solve.applyFailureMode = 'raw'
      // T454：失败不伪造「未应用」。raw 守卫保证此时不可能有 raw-applied job；
      // 但合并应用可能仍然生效（且没有 raw apply 记录），保留原 applied/appliedAt/回执，回滚入口才不会被误关。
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
      // T453：回滚成功即旧应用回执作废；不保留 mergedReceipt，否则页面同时显示「已应用」旧回执与「已回滚」。
      state.solve.mergedReceipt = null
      // T455：回滚成功也表示那一轮应用（含其中的 raw 失败尝试）已结束；旧 applyFailure 不能与新回滚回执同屏。
      state.solve.applyFailure = null
      state.solve.applyFailureMode = null
      state.solve.applyErrorPersisted = null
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
    // T458：换组即作废所有旧在飞读取，旧 loading 归新选择接管（下一次 loadCompare 会重新置 true）。
    compareRequestSeq += 1
    state.compare.group = groupId
    state.compare.response = null
    state.compare.error = null
    state.compare.phase = 'idle'
    state.compare.loading = false
  }

  /**
   * 读三条曲线对比（GET /api/calibration/compare，只读）。
   *
   * 纪律：响应缺失项由 daemon 的 reasons 表达，本函数**不补曲线**；请求失败时保留 daemon 的
   * code/message（页面原样展示），响应置 null（不拿上一次的旧数据冒充这一次）。
   */
  async function loadCompare(): Promise<CalibV3Result<CalibV3CompareResponse>> {
    // T458：每次读取取新序号；成功/失败落地前都验seq。切组后旧组响应再回来既不能覆盖新组曲线，
    // 也不能把新组的 ready 打成 error 或把 loading 关掉。旧请求返回 compare_superseded，由调用方静默丢弃。
    const seq = ++compareRequestSeq
    const superseded = (): CalibV3Result<CalibV3CompareResponse> => ({
      ok: false,
      error: localError('compare_superseded', 'a newer comparison request replaced this one')
    })
    const group = resolveCompareGroup()
    if (group.length === 0) {
      const error = localError('no_group', 'no derived group is available, so there is nothing to compare')
      state.compare.phase = 'error'
      state.compare.error = error
      state.compare.response = null
      state.compare.loading = false
      return { ok: false, error }
    }
    const project = normalizeProject(state.project)
    if (state.project.trim().length > 0 && project === null) {
      const error = localError('invalid_project', 'project id is invalid')
      state.compare.phase = 'error'
      state.compare.error = error
      state.compare.response = null
      state.compare.loading = false
      return { ok: false, error }
    }
    state.compare.group = group
    state.compare.loading = true
    state.compare.phase = 'loading'
    state.compare.error = null
    try {
      const response = await deps.api.getCompare(project === null ? { group } : { project, group })
      if (seq !== compareRequestSeq) return superseded()
      state.compare.response = response
      state.compare.phase = 'ready'
      return { ok: true, value: response }
    } catch (error) {
      if (seq !== compareRequestSeq) return superseded()
      state.compare.response = null
      state.compare.error = classifyCalibrationError(error)
      state.compare.phase = 'error'
      return failure(error)
    } finally {
      if (seq === compareRequestSeq) state.compare.loading = false
    }
  }

  function setStep(step: CalibV3Step): void {
    if (step === 3 || step === 4) syncSolveSelection()
    state.step = step
  }

  return {
    loadGroups,
    loadCurves,
    loadSavedPositions,
    setCurveListIncludeSuperseded,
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
    clearMeasureError,
    setMeasurePositionDraft,
    addMeasurementPosition,
    removeMeasurementPosition,
    setSolveGroup,
    setSolveCurve,
    setSolveBudgetText,
    syncSolveSelection,
    startSolve,
    cancelSolve,
    pollSolveOnce,
    refreshSolveJob,
    stopSolvePolling,
    clearSolve,
    applySolve,
    applyRawSolve,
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
