/**
 * 校准四步（V3）REST 客户端：测量 job（single_point_measure）+ 按组目标曲线 CRUD。
 *
 * 契约（docs/API.md §7，后端已实现并被 daemon 测试锁定；本模块只做形状校验，不编数据）：
 *   GET    /api/calibration/groups?layout=            -> {schema:"khaen-calibration-groups/v1", layout, source, groups:[{id,roles,channels,inherits}], reasons}
 *   POST   /api/calibration/target-curves             -> 201 曲线详情（同内容幂等 200）
 *   GET    /api/calibration/target-curves             -> {schema:"khaen-calibration-target-curves/v1", project,total,limit,offset,curves,reasons}
 *   GET    /api/calibration/target-curves/{id}        -> 曲线详情（含 layout_current / group_channels）
 *   PUT    /api/calibration/target-curves/{id}        -> 语义 = 新版本（新 id + 旧条目 superseded_by）
 *   DELETE /api/calibration/target-curves/{id}        -> 204
 *   POST   /api/calibration/jobs {kind:"single_point_measure",inputs:{audible,...}} -> 202
 *   GET    /api/calibration/jobs/{id}                 -> 复用旧 job 解析器（kind/steps/artifacts 原样接收）
 *   GET    /api/calibration/jobs/{id}/artifacts/report.json -> 测量报告（captures[] 含通道/WAV/sha256）
 *
 * 纪律：
 * - 组只能来自 GET /groups（前端不硬编码组）；派生不出时 source="unavailable" + reasons 原样展示。
 * - 语义错误（400 E_TARGET_CURVE_INVALID）的 details.reason/field/detail 原样保留，交给页面展示。
 * - 测量 job 的进度/阶段/产物完全来自后端；缺失字段为 null，不补 0、不造假进度。
 * - 写请求走共享 ApiClient（自动带 X-KHAEN-CSRF，缺省 client 参数不允许，见 api-write-client-guard 的单测）。
 */
import { ApiClient, ApiError } from './client.ts'
import {
  createCalibrationApi,
  parseCreateJobResponse,
  parseJobResponse,
  type CalibrationApplyOutcome,
  type CalibrationArtifactDownload,
  type CalibrationCreateJobResult,
  type CalibrationJob,
  type CalibrationJobResponse,
  type CalibrationJobStatus,
  type CalibrationRollbackOutcome
} from './calibration.ts'
import { parseMergedApplyReceipt } from '../components/calibration/calibV3Apply.ts'

/** 组派生 schema。 */
export const CALIB_V3_GROUPS_SCHEMA = 'khaen-calibration-groups/v1'
/** 曲线列表 schema。 */
export const CALIB_V3_CURVES_SCHEMA = 'khaen-calibration-target-curves/v1'
/** 单条曲线 schema。 */
export const CALIB_V3_CURVE_SCHEMA = 'khaen-calibration-target-curve/v1'
/** measure-only job kind。 */
export const CALIB_V3_MEASURE_JOB_KIND = 'single_point_measure'
/** 测量报告 schema。 */
export const CALIB_V3_MEASURE_REPORT_SCHEMA = 'khaen-calibration-measure-report/v1'
/** 工程已保存测点列表 schema。 */
export const CALIB_V3_MEASURE_POSITIONS_SCHEMA = 'khaen-calibration-measure-positions/v1'
/** 后端曲线语义错误码（details.reason 原样展示）。 */
export const E_TARGET_CURVE_INVALID = 'E_TARGET_CURVE_INVALID'
/** 曲线读/写请求超时（毫秒）。 */
export const CALIB_V3_TIMEOUT_MS = 12000
/** 测量 job 轮询间隔（毫秒）。 */
export const CALIB_V3_JOB_POLL_INTERVAL_MS = 1000

/* ------------------------------------------- T377 测量电平（目标声压/逐通道/带限） */

/**
 * 目标声压允许范围（dB SPL）：与 daemon §7.2.1.1 的 60..=95 同口径。
 * 前端先拦一次是为了让用户看到人话；后端仍会 400 复核（details.field=inputs.target_spl_db）。
 */
export const CALIB_V3_TARGET_SPL_MIN_DB = 60
/** 目标声压上限（dB SPL）。 */
export const CALIB_V3_TARGET_SPL_MAX_DB = 95
/** 目标声压默认值：用户要求峰值不得超过 80 dB SPL（真机同电平各声道差 13 dB，所以只能闭环）。 */
export const CALIB_V3_TARGET_SPL_DEFAULT_DB = 80
/** 低音炮带限下界（Hz）：真机实测全带宽扫过炮后几乎全静音（分析报 E_ANALYSIS_ONSET）。 */
export const CALIB_V3_SUB_BAND_START_HZ = 20
/** 低音炮带限上界（Hz）。 */
export const CALIB_V3_SUB_BAND_END_HZ = 200
/** 逐通道电平下限（dBFS；与 worker 的驱动电平范围一致）。 */
export const CALIB_V3_LEVEL_MIN_DBFS = -60
/** 逐通道电平上限（dBFS）。 */
export const CALIB_V3_LEVEL_MAX_DBFS = -1
/** 探针单遍时长下限（秒）。 */
export const CALIB_V3_PROBE_MIN_SECONDS = 0.25
/** 探针单遍时长上限（秒）。 */
export const CALIB_V3_PROBE_MAX_SECONDS = 5
/** 探针重复遍数下限。 */
export const CALIB_V3_PROBE_MIN_REPEATS = 1
/** 探针重复遍数上限。 */
export const CALIB_V3_PROBE_MAX_REPEATS = 8

/**
 * 闭环电平搜索的稳定错误码（job 失败时 `error.code`）。
 * 页面**原样**展示 code + message（`error.message` 里带着每一轮的实测 SPL），不翻译、不改写。
 */
export const E_LEVEL_SEARCH_NOT_CONVERGED = 'E_LEVEL_SEARCH_NOT_CONVERGED'
/** 目标不可达（顶到电平边界 / 通道集合不符 / 探针没声音）。 */
export const E_LEVEL_SEARCH_IMPOSSIBLE = 'E_LEVEL_SEARCH_IMPOSSIBLE'
/** 配置非法（目标越界等调用方错误）。 */
export const E_LEVEL_SEARCH_INVALID = 'E_LEVEL_SEARCH_INVALID'
/** 创建期 400：`levels`/`bands` 的通道不是本次 `channels` 的子集（稳定码写在 message 首段）。 */
export const E_MEASURE_CHANNEL = 'E_MEASURE_CHANNEL'

/* ------------------------------------------------------------------ 组 */

export interface CalibV3Group {
  /** 组 id（后端派生，例如 all/front/surround/height/sub/custom）。 */
  id: string
  /** 该组包含的 canonical 角色。 */
  roles: string[]
  /** 该组的 DAC 通道。 */
  channels: number[]
  /** 继承来源；all 为 null。 */
  inherits: string | null
}

export interface CalibV3GroupsResponse {
  schema: typeof CALIB_V3_GROUPS_SCHEMA
  /** 布局标签（G.S.H）；派生不出来为 null。 */
  layout: string | null
  /** "audio_profile" 或 "unavailable"（其它值原样透传，不猜）。 */
  source: string
  groups: CalibV3Group[]
  /** 后端原因（键 = JSON 路径），原样展示。 */
  reasons: Record<string, string>
}

/* ------------------------------------------------------------------ 曲线 */

export interface CalibV3CurvePoint {
  hz: number
  db: number
}

export interface CalibV3Curtains {
  lo_hz: number
  hi_hz: number
}

export interface CalibV3Coverage {
  min_hz: number | null
  max_hz: number | null
  covers_20_20k: boolean | null
  at_20hz: number | null
  at_20khz: number | null
}

export interface CalibV3Boost {
  computed_db: number | null
  warning: boolean | null
}

/** 列表里的曲线摘要（daemon curve_summary_map）。 */
export interface CalibV3CurveSummary {
  id: string
  sha256: string
  created_at: string
  updated_at: string
  superseded_by: string | null
  layout: string
  group: string
  name: string | null
  note: string | null
  point_count: number
  interpolation: string
  edge_policy: string
  normalization: string
  max_boost_db: number
  curtains: CalibV3Curtains | null
  coverage: CalibV3Coverage
  boost: CalibV3Boost
  points_sha256: string
  family: string
  source: string
  base_id: string | null
}

/** 单条曲线详情（在摘要上增加 points 与当前布局核对）。 */
export interface CalibV3CurveDetail extends CalibV3CurveSummary {
  project: string
  layout_current: string | null
  layout_matches_current: boolean | null
  group_channels: number[] | null
  points: CalibV3CurvePoint[]
  normalization_offset_db: number
  reference_gain_db: number
  applied_offset_db: number
  reasons: Record<string, string>
}

export interface CalibV3CurvesResponse {
  schema: typeof CALIB_V3_CURVES_SCHEMA
  project: string
  total: number
  limit: number
  offset: number
  curves: CalibV3CurveSummary[]
  reasons: Record<string, string>
}

/** 写曲线请求（与 daemon CurveRequest 对应；未给的可选字段由 daemon 用默认值）。 */
export interface CalibV3CurveWriteRequest {
  project?: string
  layout?: string
  group: string
  points: CalibV3CurvePoint[]
  interpolation?: string
  edge_policy?: string
  normalization?: string
  reference_gain_db?: number
  curtains?: CalibV3Curtains | null
  max_boost_db?: number
  name?: string
  note?: string
  base_id?: string
}

/** 后端拒绝曲线时原样展示的字段（E_TARGET_CURVE_INVALID）。 */
export interface CalibV3CurveRejection {
  status: number
  code: string
  reason: string | null
  field: string | null
  detail: string | null
  message: string
}

/* --------------------------------------------------------------- 测量 job */

/** 一条显式逐通道电平（`inputs.levels[]`；给了就不再闭环搜索，电平优先）。 */
export interface CalibV3MeasureChannelLevel {
  channel: number
  level_dbfs: number
}

/** 一条逐通道带限（`inputs.bands[]`；低音炮必须带限，否则扫频几乎全静音）。 */
export interface CalibV3MeasureChannelBand {
  channel: number
  start_hz: number
  end_hz: number
}

/** 探针扫频形状（`inputs.probe`；只在闭环里用，正式测量固定 5 s × 3 遍）。 */
export interface CalibV3MeasureProbe {
  seconds?: number
  repeats?: number
}

export interface CalibV3MeasureInputs {
  /** 必须显式 true：真实测量会出声，daemon 拒绝静默请求。 */
  audible: true
  project?: string
  /**
   * 可选测量位置 ID（去首尾空白后 ASCII [A-Za-z0-9_-]，1..64）：
   * 同一次校准里用不同 position_id 重复测量即可留下多个测点；缺省 = 旧单点行为。
   */
  position_id?: string
  /** 可选测量位置显示名（去首尾空白后 1..128）；不能脱离 position_id 单独提供。 */
  position_label?: string
  /** 可选位置角色：design（设计位）或 validation（验证位）；缺省按 design。 */
  position_role?: 'design' | 'validation'
  /** 可选位置权重（0.05..=2.0，有限数）；不填 = 不发字段，由后端缺省。 */
  position_weight?: number
  /** 闭环/逐通道电平/带限都要求它非空（缺省会被后端 400 拒绝）。 */
  channels?: number[]
  level_dbfs?: number
  sample_rate_hz?: number
  /**
   * 目标峰值声压（dB SPL，60..=95）：给了就走 daemon 的闭环逐通道配平
   * （从最低电平往上逐轮逼近，收敛后才用配平电平跑正式测量）。
   * **必须**同时给 `channels`（每一路单独配平，不能退回测量工具的缺省单通道）。
   */
  target_spl_db?: number
  /** 显式逐通道电平：给了就不再搜索（`target_spl_db` 同时给也不再搜索，电平优先）。 */
  levels?: CalibV3MeasureChannelLevel[]
  /** 逐通道带限：与闭环相互独立；通道必须是 `channels` 的子集。 */
  bands?: CalibV3MeasureChannelBand[]
  /** 探针扫频形状：只传用户实际填了的键，缺省用 daemon 的 1 s × 1 遍。 */
  probe?: CalibV3MeasureProbe
}

export interface CalibV3MeasureJobRequest {
  kind: typeof CALIB_V3_MEASURE_JOB_KIND
  inputs: CalibV3MeasureInputs
}

/** report.json 里的一条采集记录（daemon 逐字节重算 sha256 后写入）。 */
export interface CalibV3MeasureCapture {
  channel: number | null
  sample_rate_hz: number | null
  channels: number | null
  frames: number | null
  recorded_unix: number | null
  bytes: number
  sha256: string
  artifact: string
  /** 可选测量位置元数据（仅新版 daemon 的多测点 capture 带；旧报告为 null）。 */
  position_id?: string | null
  position_label?: string | null
  position_role?: string | null
  position_weight?: number | null
}

/** 一轮探针里某通道的实测（`level_search.rounds[].probes[]`）。 */
export interface CalibV3LevelProbe {
  channel: number
  /** 这一轮**实际使用**的驱动电平（dBFS）。 */
  level_dbfs: number
  /** 这一轮实测的峰值声压（dB SPL）。 */
  spl_peak_db: number
}

/** 一条逐通道电平（`next_levels` / `final_levels` 的形状一致）。 */
export interface CalibV3LevelLevel {
  channel: number
  level_dbfs: number
}

/** 一轮的判决状态（daemon 用 snake_case；未知值原样保留，不猜）。 */
export type CalibV3LevelRoundStatus = 'continue' | 'converged' | 'exhausted' | 'impossible'

/** 一轮探针的完整记录（`level_search.rounds[]`）。 */
export interface CalibV3LevelSearchRound {
  round: number
  probes: CalibV3LevelProbe[]
  status: string
  /** 下一轮每通道电平；终态轮是空数组（绝不用最后一轮冒充收敛结果）。 */
  next_levels: CalibV3LevelLevel[]
  elapsed_seconds: number
  /** 稳定错误码（continue/converged 为 null）。 */
  code: string | null
  /** 非收敛终态的人读原因（后台原文）。 */
  reason: string | null
}

/**
 * 闭环电平搜索的全过程（`report.json` 的 `level_search` 段；没走闭环时该段是 null，
 * 原因在 `level_search_note`）。
 */
export interface CalibV3LevelSearch {
  target_spl_db: number
  tolerance_db: number
  start_level_dbfs: number
  max_step_db: number
  max_rounds: number
  probe: { seconds: number; repeats: number }
  rounds: CalibV3LevelSearchRound[]
  /** 收敛后的逐通道电平（失败时是空数组，绝不用最后一轮冒充）。 */
  final_levels: CalibV3LevelLevel[]
  converged: boolean
  total_elapsed_seconds: number
}
export interface CalibV3MeasureReport {
  schema: string
  job_id: string
  kind: string
  project: string
  project_dir: string | null
  measurement_dir: string | null
  tool: string | null
  tool_version: string | null
  frames: number | null
  total_bytes: number | null
  points: number | null
  captures: CalibV3MeasureCapture[]
  verdict: string | null
  applied: boolean
  /** 闭环逐通道配平的全过程；null = 这次没走闭环（旧版 daemon 也给 null）。 */
  level_search: CalibV3LevelSearch | null
  /** `level_search` 为 null 时的后台说明（原文，不翻译）。 */
  level_search_note: string | null
}

/* ------------------------------------------------- 已保存测量位置（只读） */

export type CalibV3SavedPositionMode = 'legacy' | 'multipoint'
export type CalibV3SavedPositionRole = 'design' | 'validation'

export interface CalibV3SavedPosition {
  position_id: string
  label: string | null
  role: CalibV3SavedPositionRole | null
  weight: number | null
  channels: number[]
  capture_count: number
}

export interface CalibV3MeasurementPositionsResponse {
  ok: true
  schema: typeof CALIB_V3_MEASURE_POSITIONS_SCHEMA
  project: string
  mode: CalibV3SavedPositionMode
  positions: CalibV3SavedPosition[]
  unpositioned_channels: number[]
}

/* --------------------------------------------------------------- 求解 job */

/**
 * 求解 job（docs/API.md §7.3）：只吃工程目录里已落盘的测量/分析产物 + 按组目标曲线，
 * 不测量、不开设备、不出声；产物是 projects/<id>/solution/solution.json 与 plan/plan.bin，
 * 判定恒 PREDICTED_ONLY（不是实测 PASS）。
 */
export const CALIB_V3_SOLVE_JOB_KIND = 'calibration_solve'
/** solution.json 的 schema。 */
export const CALIB_V3_SOLUTION_SCHEMA = 'khaen-calibration-solution/v1'
/** 方案对账失败的稳定码（apply 前四方对账；details 带期望/实际 sha256）。 */
export const E_SOLVE_PLAN_MISMATCH = 'E_SOLVE_PLAN_MISMATCH'
/** 同一 job 已应用过再 apply 的稳定码（details.receipt 给既有回执）。 */
export const APPLY_ALREADY_APPLIED = 'apply_already_applied'
/** 求解 job 的 solution 产物名（工程目录文件的只读视图；下载后逐字节重算 sha）。 */
export const CALIB_V3_SOLVE_SOLUTION_ARTIFACT = 'solution.json'

/** POST /jobs 的求解输入（只写有值的可选字段；group_curves 至少一条）。 */
export interface CalibV3SolveInputs {
  /** 1..=64 位 ASCII 字母/数字/-/_；缺省 = daemon 的默认工程。 */
  project?: string
  /** {组 id: 曲线 id}；曲线 id 是 target-curves 的内容 sha256。 */
  group_curves: Record<string, string>
  /** 扫频声明（本页不提供，保留形状供以后扩展；缺省 = 分析默认）。 */
  stimulus?: Record<string, unknown>
  /** 方案块长（缺省 = ABI 默认块长）。 */
  block_size?: number
  /** 方案 DAC 宽度（缺省 = 最大被处理通道 + 1）。 */
  channels?: number
  /** 用户可配置总延迟预算（ms；整条链路数字延迟合计，不含声传播）；缺省不发送。 */
  total_latency_budget_ms?: number
}

export interface CalibV3SolveJobRequest {
  kind: typeof CALIB_V3_SOLVE_JOB_KIND
  inputs: CalibV3SolveInputs
}

/** GET /jobs/{id} 的 inputs_solve 回显（原始请求形状，daemon 不补默认值）。 */
export interface CalibV3SolveInputsEcho {
  project: string | null
  group_curves: Record<string, string>
  stimulus: Record<string, unknown> | null
  block_size: number | null
  channels: number | null
  total_latency_budget_ms?: number | null
}

/** solve 摘要里的 solution 身份（工程目录文件）。 */
export interface CalibV3SolveSolutionRef {
  name: string
  artifact: string
  sha256: string
}

/** solve 摘要里的 plan 身份（ABI v3 方案字节）。 */
export interface CalibV3SolvePlanRef {
  name: string
  artifact: string
  sha256: string
  graph_id: string
}

/**
 * GET /jobs/{id} 的 solve 摘要（求解完成后才有；缺失 = null，不补值）。
 * admission_accepted 不通过时求解不会落产物；fit_warnings 是求解器 warnings 的**条数**。
 */
export interface CalibV3SolveSummary {
  project: string
  solution: CalibV3SolveSolutionRef
  plan: CalibV3SolvePlanRef
  manifest_sha256: string
  channels: number[]
  admission_accepted: boolean
  /** 求解判定（恒 PREDICTED_ONLY；不是实测 PASS）。 */
  verdict: string
  /** warnings 条数（具体文本在 solution.json 的 fit.warnings 里）。 */
  fit_warnings: number
  /** apply 段是否已生效（daemon 事实，T38 起如实）。 */
  applied: boolean
  note: string
}

/**
 * rollback 成功回执（只搬运 daemon 回执里的字段；缺失为 null，不补值）。
 *
 * 为什么只有「回滚」而没有「取消应用」：daemon 的语义就是 POST /jobs/{id}/rollback
 * （api.rs:1632 → prepare/commit，与 apply 同一套两阶段控制面），旧页也有这个入口；
 * 四步页最初没接它，属于**缺控件**（不是后端没实现）。
 */
export interface CalibV3RollbackReceipt {
  /** single = 旧单发；commit = 两阶段 commit。 */
  stage: 'single' | 'commit'
  /** 回滚后控制面的版本（daemon 的 restored_version）。 */
  restored_version: number | null
  /** 回滚前生效的版本（daemon 的 applied_version）。 */
  applied_version: number | null
  graph_id: string | null
  sha256: string | null
  rolled_back_at: string | null
  /** 控制面回读里的版本（回执没带就是 null）。 */
  readback_version: number | null
}

/** job.apply.error（daemon 记录的上一次 apply 对账失败；成功 apply 后为 null）。 */
export interface CalibV3SolveApplyError {
  code: string
  message: string
}

/** 求解 job 详情里的【加法】字段（顶层 inputs_solve / solve + job.apply.error）。 */
export interface CalibV3SolveExtras {
  inputs_solve: CalibV3SolveInputsEcho | null
  solve: CalibV3SolveSummary | null
  apply_error: CalibV3SolveApplyError | null
}

/** solution.json 里的方案身份与几何（daemon 编译并复核过的 ABI v3 方案）。 */
export interface CalibV3SolutionPlan {
  path: string | null
  sha256: string
  bytes: number
  graph_id: string
  sample_rate_hz: number | null
  block_size: number | null
  channels: number | null
  lanes: number | null
}

/** solution.json 的每通道拟合摘要（字段只搬运 daemon 已写出的值，缺失为 null）。 */
export interface CalibV3SolutionChannel {
  dac: number
  name: string | null
  group: string | null
  curve: string | null
  /** PEQ 频带数（peq.band_count）。 */
  band_count: number | null
  /** 拟合后 modal 残差 rms / max（dB）。 */
  modal_rms_db: number | null
  modal_max_db: number | null
  headroom_db: number | null
  headroom_pass: boolean | null
}

export interface CalibV3SolutionAdmission {
  accepted: boolean
  rejections: Array<{ code: string; detail: string }>
}

/** 下载并解析后的 solution.json（schema khaen-calibration-solution/v1）。 */
export interface CalibV3Solution {
  schema: string
  project: string
  /** verdict.status（恒 PREDICTED_ONLY）。 */
  verdict_status: string | null
  /** daemon 是否声明本步未应用（恒 true；缺失为 null）。 */
  not_applied: boolean | null
  plan: CalibV3SolutionPlan
  channels: CalibV3SolutionChannel[]
  admission: CalibV3SolutionAdmission
  /** 求解器 warnings 原文（空数组 = 没有 warning）。 */
  fit_warnings: string[]
}

/** 求解 job 详情（job 本体 + 求解加法字段）。 */
export interface CalibV3SolveJobDetail {
  response: CalibrationJobResponse
  extras: CalibV3SolveExtras
}

/* ------------------------------------------------------- 第 4 步对比 */

/** 对比响应 schema（GET /api/calibration/compare）。 */
export const CALIB_V3_COMPARE_SCHEMA = 'khaen-calibration-compare/v1'

/** 对比请求参数：group 必填（后端按组给出三条曲线）。 */
export interface CalibV3CompareParams {
  project?: string
  group: string
}

/** IR 产物引用（analysis/report.json 记录的 sha256，端点读 IR 时会复核）。 */
export interface CalibV3CompareIrRef {
  artifact: string
  sha256: string
  frames: number
  sample_rate_hz: number
}

/** measured 的逐通道曲线（dB re 1 kHz，与求解器同一网格）。 */
export interface CalibV3CompareMeasuredChannel {
  dac: number
  point_count: number
  freq_min_hz: number | null
  freq_max_hz: number | null
  sample_rate_hz: number | null
  response_sha256: string | null
  ir: CalibV3CompareIrRef | null
  points: CalibV3CurvePoint[]
}

/** measured 段：每通道一条曲线（point_count/freq_* 为跨通道聚合）。 */
export interface CalibV3CompareMeasuredCurve {
  source: string
  unit: string | null
  channel_count: number
  point_count: number
  freq_min_hz: number | null
  freq_max_hz: number | null
  sample_rate_hz: number | null
  missing_channels: number[]
  channels: CalibV3CompareMeasuredChannel[]
}

/** target 段：该组当前版本的目标曲线（点集逐点原样，不重采样）。 */
export interface CalibV3CompareTargetCurve {
  source: string
  curve_id: string
  sha256: string
  points_sha256: string | null
  created_at: string | null
  updated_at: string | null
  superseded_by: string | null
  layout: string | null
  group: string
  name: string | null
  note: string | null
  interpolation: string | null
  edge_policy: string | null
  normalization: string | null
  reference_gain_db: number | null
  curtains: CalibV3Curtains | null
  point_count: number
  freq_min_hz: number | null
  freq_max_hz: number | null
  family: string | null
  curve_source: string | null
  points: CalibV3CurvePoint[]
}

/** predicted 的逐通道曲线（measured + solution.json 的 PEQ 级联，锚在 1 kHz）。 */
export interface CalibV3ComparePredictedChannel {
  dac: number
  point_count: number
  freq_min_hz: number | null
  freq_max_hz: number | null
  sample_rate_hz: number | null
  peq_band_count: number
  fit: Record<string, unknown> | null
  points: CalibV3CurvePoint[]
}

/** predicted 段引用的 solution.json 身份（只搬运 daemon 写出的字段）。 */
export interface CalibV3CompareSolutionRef {
  path: string | null
  sha256: string
  plan_sha256: string | null
  plan_graph_id: string | null
  plan_sample_rate_hz: number | null
  verdict: string | null
}

/** predicted 段：预测（不是实测），basis 明说算法口径。 */
export interface CalibV3ComparePredictedCurve {
  source: string
  basis: string | null
  anchor_hz: number | null
  channel_count: number
  point_count: number
  freq_min_hz: number | null
  freq_max_hz: number | null
  solution: CalibV3CompareSolutionRef
  channels: CalibV3ComparePredictedChannel[]
}

/** 一条曲线的顶层速览（点数 / 频率范围 / 通道数；缺失字段为 null）。 */
export interface CalibV3CompareCurveSummary {
  channel_count: number | null
  point_count: number | null
  freq_min_hz: number | null
  freq_max_hz: number | null
}

/**
 * GET /api/calibration/compare 的响应：三条曲线各自可能为 null（缺失项见 reasons）。
 *
 * 缺失态一律是 200 + `available:false` + reasons（**不是 404**）：包括"工程还没测过"
 * （`reasons.project = 'project_missing'`，T379 之前这里是 404 E_COMPARE_PROJECT_NOT_FOUND）。
 * 真正的请求错误（缺 group / 非法 project / 组不在布局里）仍由 ApiError 抛出，本类型不覆盖。
 */
export interface CalibV3CompareResponse {
  schema: typeof CALIB_V3_COMPARE_SCHEMA
  project: string
  group: string
  layout: string | null
  channels: number[]
  available: boolean
  /** 三条曲线的点数/频率范围速览（与 curves 同源；缺失项为 null）。 */
  summary: {
    measured: CalibV3CompareCurveSummary | null
    target: CalibV3CompareCurveSummary | null
    predicted: CalibV3CompareCurveSummary | null
  }
  curves: {
    measured: CalibV3CompareMeasuredCurve | null
    target: CalibV3CompareTargetCurve | null
    predicted: CalibV3ComparePredictedCurve | null
  }
  /** 缺失项的稳定原因码（键 = project/layout/measured/target/predicted；值是 daemon 的稳定码原文）。 */
  reasons: Record<string, string>
  /** 同键的人读细节（daemon 原文，展示时原样保留）。 */
  reason_details: Record<string, string>
  notes: string[]
}

/** 后端错误体原样字段（apply 失败时展示 code/message/details，不改写）。 */
export interface CalibV3DaemonError {
  status: number
  code: string
  message: string
  details: Record<string, unknown> | null
}

/* ------------------------------------------- 第 4 步合并 apply（T374 / T401） */

/** 合并 apply 写请求的超时（毫秒）：daemon 要现编译 model 再提交，比只读超时宽松。 */
export const CALIB_V3_MERGED_APPLY_TIMEOUT_MS = 30000

/** POST /api/model/calibration 的请求体：恰一个 job 字段（多出字段会被 400）。 */
export interface CalibV3MergedApplyRequest {
  job: string
}

/** 合并回执 applied.calibration.lanes[]（每 lane 合并的段数）。 */
export interface CalibV3MergedCalibrationLane {
  index: number
  channel: string | null
  bands: number
}

/** 合并回执 applied.calibration.artifact_install（校准产物落盘事实）。 */
export interface CalibV3MergedArtifactInstall {
  sha256: string | null
  persisted: boolean | null
}

/** 合并回执 applied.calibration（配置里实际生效的校准回执）。 */
export interface CalibV3MergedAppliedCalibration {
  used: boolean
  session_id: string | null
  config_fingerprint: string | null
  modal_bands: number | null
  lanes: CalibV3MergedCalibrationLane[]
  artifact_install: CalibV3MergedArtifactInstall | null
}

/** 合并回执 applied.modal_eq（预检/编译的合并摘要）。 */
export interface CalibV3MergedModalEq {
  used: boolean
  bands: number | null
  lanes: number[]
}

/** 合并回执 applied.artifact（由求解 job 现算出的校准产物；直接送产物时为 null）。 */
export interface CalibV3MergedArtifact {
  session_id: string | null
  sample_rate: number | null
  config_fingerprint: string | null
  solution_sha256: string | null
  bands: number | null
  lanes: number[]
  channels_without_bands: number[]
  artifact_sha256: string | null
  preview: Record<string, unknown> | null
}

/** 合并回执 applied 段（daemon 写路径回执原文；apply_at 可能是块号或字符串）。 */
export interface CalibV3MergedApplied {
  version: number | null
  config_version: number | null
  dac_channels: number | null
  apply_at: string | number | null
  latency: Record<string, unknown> | null
  calibration: CalibV3MergedAppliedCalibration | null
  modal_eq: CalibV3MergedModalEq | null
  artifact: CalibV3MergedArtifact | null
}

export interface CalibV3MergedModelBefore {
  version: number | null
  cells: number | null
  connected_cells: number | null
}

export interface CalibV3MergedModelRouting {
  cells: number | null
  connected_cells: number | null
  folds_expected: number | null
  note: string | null
}

export interface CalibV3MergedSource {
  kind: string | null
  job_id: string | null
  project: string | null
  solution_path: string | null
  solution_sha256: string | null
  runtime_source: string | null
  runtime_sample_rate: number | null
  runtime_lanes: number | null
}

/**
 * POST /api/model/calibration 的 200 回执（docs/API.md §7.6）。
 *
 * `mode` 必须是 `merged`：非合并响应不能被当成合并成功（解析器 fail-closed）。
 * 字段全部搬运 daemon 回执，缺失为 null，不补值。
 */
export interface CalibV3MergedApplyReceipt {
  ok: true
  mode: 'merged'
  graph_id: string
  model_written: boolean
  applied: CalibV3MergedApplied
  model_before: CalibV3MergedModelBefore | null
  model_routing: CalibV3MergedModelRouting | null
  source: CalibV3MergedSource | null
}

/* --------------------------------------------------------------- 解析辅助 */

function invalid(endpoint: string, detail: string): ApiError {
  return new ApiError({ status: 200, code: 'invalid_response', message: 'unexpected response from ' + endpoint + ': ' + detail })
}

function asRecord(value: unknown, endpoint: string, path: string): Record<string, unknown> {
  if (typeof value !== 'object' || value === null || Array.isArray(value)) {
    throw invalid(endpoint, path + ' must be a JSON object')
  }
  return value as Record<string, unknown>
}

function readString(record: Record<string, unknown>, field: string, endpoint: string, path: string): string | null {
  const value = record[field]
  if (value === null || value === undefined) return null
  if (typeof value !== 'string') throw invalid(endpoint, path + '.' + field + ' must be a string or null')
  return value
}

function requireString(record: Record<string, unknown>, field: string, endpoint: string, path: string): string {
  const value = readString(record, field, endpoint, path)
  if (value === null || value.length === 0) throw invalid(endpoint, path + '.' + field + ' must be a non-empty string')
  return value
}

function readNumber(record: Record<string, unknown>, field: string, endpoint: string, path: string): number | null {
  const value = record[field]
  if (value === null || value === undefined) return null
  if (typeof value !== 'number' || !Number.isFinite(value)) throw invalid(endpoint, path + '.' + field + ' must be a finite number or null')
  return value
}

function requireNumber(record: Record<string, unknown>, field: string, endpoint: string, path: string): number {
  const value = readNumber(record, field, endpoint, path)
  if (value === null) throw invalid(endpoint, path + '.' + field + ' must be a finite number')
  return value
}

function readBoolean(record: Record<string, unknown>, field: string, endpoint: string, path: string): boolean | null {
  const value = record[field]
  if (value === null || value === undefined) return null
  if (typeof value !== 'boolean') throw invalid(endpoint, path + '.' + field + ' must be a boolean or null')
  return value
}

function requireBoolean(record: Record<string, unknown>, field: string, endpoint: string, path: string): boolean {
  const value = readBoolean(record, field, endpoint, path)
  if (value === null) throw invalid(endpoint, path + '.' + field + ' must be a boolean')
  return value
}

function readNumberArray(record: Record<string, unknown>, field: string, endpoint: string, path: string): number[] {
  const value = record[field]
  if (value === null || value === undefined) return []
  if (!Array.isArray(value)) throw invalid(endpoint, path + '.' + field + ' must be an array of numbers')
  return value.map((item, index) => {
    if (typeof item !== 'number' || !Number.isFinite(item)) throw invalid(endpoint, path + '.' + field + '[' + index + '] must be a finite number')
    return item
  })
}

function readNullableNumberArray(record: Record<string, unknown>, field: string, endpoint: string, path: string): number[] | null {
  const value = record[field]
  if (value === null || value === undefined) return null
  return readNumberArray(record, field, endpoint, path)
}

function readStringArray(record: Record<string, unknown>, field: string, endpoint: string, path: string): string[] {
  const value = record[field]
  if (value === null || value === undefined) return []
  if (!Array.isArray(value)) throw invalid(endpoint, path + '.' + field + ' must be an array of strings')
  return value.map((item, index) => {
    if (typeof item !== 'string') throw invalid(endpoint, path + '.' + field + '[' + index + '] must be a string')
    return item
  })
}

function parseReasons(value: unknown, endpoint: string): Record<string, string> {
  if (value === null || value === undefined) return {}
  const record = asRecord(value, endpoint, 'reasons')
  const reasons: Record<string, string> = {}
  for (const [key, item] of Object.entries(record)) {
    if (typeof item === 'string') reasons[key] = item
  }
  return reasons
}

function parseCurtains(value: unknown, endpoint: string, path: string): CalibV3Curtains | null {
  if (value === null || value === undefined) return null
  const record = asRecord(value, endpoint, path)
  return { lo_hz: requireNumber(record, 'lo_hz', endpoint, path), hi_hz: requireNumber(record, 'hi_hz', endpoint, path) }
}

function parseCoverage(value: unknown, endpoint: string, path: string): CalibV3Coverage {
  const record = asRecord(value, endpoint, path)
  return {
    min_hz: readNumber(record, 'min_hz', endpoint, path),
    max_hz: readNumber(record, 'max_hz', endpoint, path),
    covers_20_20k: readBoolean(record, 'covers_20_20k', endpoint, path),
    at_20hz: readNumber(record, 'at_20hz', endpoint, path),
    at_20khz: readNumber(record, 'at_20khz', endpoint, path)
  }
}

function parseBoost(value: unknown, endpoint: string, path: string): CalibV3Boost {
  const record = asRecord(value, endpoint, path)
  return { computed_db: readNumber(record, 'computed_db', endpoint, path), warning: readBoolean(record, 'warning', endpoint, path) }
}

function parseCurvePoint(value: unknown, endpoint: string, path: string): CalibV3CurvePoint {
  const record = asRecord(value, endpoint, path)
  return { hz: requireNumber(record, 'hz', endpoint, path), db: requireNumber(record, 'db', endpoint, path) }
}

function parseCurveSummary(value: unknown, endpoint: string, path: string): CalibV3CurveSummary {
  const record = asRecord(value, endpoint, path)
  return {
    id: requireString(record, 'id', endpoint, path),
    sha256: requireString(record, 'sha256', endpoint, path),
    created_at: requireString(record, 'created_at', endpoint, path),
    updated_at: requireString(record, 'updated_at', endpoint, path),
    superseded_by: readString(record, 'superseded_by', endpoint, path),
    layout: requireString(record, 'layout', endpoint, path),
    group: requireString(record, 'group', endpoint, path),
    name: readString(record, 'name', endpoint, path),
    note: readString(record, 'note', endpoint, path),
    point_count: requireNumber(record, 'point_count', endpoint, path),
    interpolation: requireString(record, 'interpolation', endpoint, path),
    edge_policy: requireString(record, 'edge_policy', endpoint, path),
    normalization: requireString(record, 'normalization', endpoint, path),
    max_boost_db: requireNumber(record, 'max_boost_db', endpoint, path),
    curtains: parseCurtains(record.curtains, endpoint, path + '.curtains'),
    coverage: parseCoverage(record.coverage, endpoint, path + '.coverage'),
    boost: parseBoost(record.boost, endpoint, path + '.boost'),
    points_sha256: requireString(record, 'points_sha256', endpoint, path),
    family: requireString(record, 'family', endpoint, path),
    source: requireString(record, 'source', endpoint, path),
    base_id: readString(record, 'base_id', endpoint, path)
  }
}

/** 解析组派生响应（GET /api/calibration/groups）。 */
export function parseGroupsResponse(body: unknown): CalibV3GroupsResponse {
  const endpoint = '/api/calibration/groups'
  const root = asRecord(body, endpoint, 'body')
  if (root.schema !== CALIB_V3_GROUPS_SCHEMA) {
    throw invalid(endpoint, 'schema must be "' + CALIB_V3_GROUPS_SCHEMA + '"')
  }
  const groupsRaw = root.groups
  if (!Array.isArray(groupsRaw)) throw invalid(endpoint, 'groups must be an array')
  return {
    schema: CALIB_V3_GROUPS_SCHEMA,
    layout: readString(root, 'layout', endpoint, 'body'),
    source: requireString(root, 'source', endpoint, 'body'),
    groups: groupsRaw.map((item, index) => {
      const path = 'groups[' + index + ']'
      const record = asRecord(item, endpoint, path)
      if (!Array.isArray(record.roles)) throw invalid(endpoint, path + '.roles must be an array')
      if (!Array.isArray(record.channels)) throw invalid(endpoint, path + '.channels must be an array')
      return {
        id: requireString(record, 'id', endpoint, path),
        roles: readStringArray(record, 'roles', endpoint, path),
        channels: readNumberArray(record, 'channels', endpoint, path),
        inherits: readString(record, 'inherits', endpoint, path)
      }
    }),
    reasons: parseReasons(root.reasons, endpoint)
  }
}

/** 解析单条曲线详情（POST/PUT/GET detail 共用）。 */
export function parseCurveDetail(body: unknown): CalibV3CurveDetail {
  const endpoint = '/api/calibration/target-curves'
  const record = asRecord(body, endpoint, 'body')
  if (record.schema !== CALIB_V3_CURVE_SCHEMA) throw invalid(endpoint, 'schema must be "' + CALIB_V3_CURVE_SCHEMA + '"')
  const summary = parseCurveSummary(record, endpoint, 'curve')
  const pointsRaw = record.points
  if (!Array.isArray(pointsRaw)) throw invalid(endpoint, 'curve.points must be an array')
  return {
    ...summary,
    project: requireString(record, 'project', endpoint, 'curve'),
    layout_current: readString(record, 'layout_current', endpoint, 'curve'),
    layout_matches_current: readBoolean(record, 'layout_matches_current', endpoint, 'curve'),
    group_channels: readNullableNumberArray(record, 'group_channels', endpoint, 'curve'),
    points: pointsRaw.map((item, index) => parseCurvePoint(item, endpoint, 'curve.points[' + index + ']')),
    normalization_offset_db: requireNumber(record, 'normalization_offset_db', endpoint, 'curve'),
    reference_gain_db: requireNumber(record, 'reference_gain_db', endpoint, 'curve'),
    applied_offset_db: requireNumber(record, 'applied_offset_db', endpoint, 'curve'),
    reasons: parseReasons(record.reasons, endpoint)
  }
}

/** 解析曲线列表（GET /api/calibration/target-curves）。 */
export function parseCurvesResponse(body: unknown): CalibV3CurvesResponse {
  const endpoint = '/api/calibration/target-curves'
  const root = asRecord(body, endpoint, 'body')
  if (root.schema !== CALIB_V3_CURVES_SCHEMA) throw invalid(endpoint, 'schema must be "' + CALIB_V3_CURVES_SCHEMA + '"')
  const curvesRaw = root.curves
  if (!Array.isArray(curvesRaw)) throw invalid(endpoint, 'curves must be an array')
  return {
    schema: CALIB_V3_CURVES_SCHEMA,
    project: requireString(root, 'project', endpoint, 'body'),
    total: requireNumber(root, 'total', endpoint, 'body'),
    limit: requireNumber(root, 'limit', endpoint, 'body'),
    offset: requireNumber(root, 'offset', endpoint, 'body'),
    curves: curvesRaw.map((item, index) => parseCurveSummary(item, endpoint, 'curves[' + index + ']')),
    reasons: parseReasons(root.reasons, endpoint)
  }
}

/* ------------------------------------------------- 闭环电平搜索解析（T377） */

function parseLevelLevel(value: unknown, endpoint: string, path: string): CalibV3LevelLevel {
  const record = asRecord(value, endpoint, path)
  return { channel: requireNumber(record, 'channel', endpoint, path), level_dbfs: requireNumber(record, 'level_dbfs', endpoint, path) }
}

/** 逐通道电平数组（`next_levels`/`final_levels`）：缺失/null = 空数组（终态轮本来就不给下一轮）。 */
function parseLevelLevels(value: unknown, endpoint: string, path: string): CalibV3LevelLevel[] {
  if (value === null || value === undefined) return []
  if (!Array.isArray(value)) throw invalid(endpoint, path + ' must be an array of {channel,level_dbfs}')
  return value.map((item, index) => parseLevelLevel(item, endpoint, path + '[' + index + ']'))
}

function parseLevelProbe(value: unknown, index: number, endpoint: string): CalibV3LevelProbe {
  const path = 'level_search.rounds[].probes[' + index + ']'
  const record = asRecord(value, endpoint, path)
  return {
    channel: requireNumber(record, 'channel', endpoint, path),
    level_dbfs: requireNumber(record, 'level_dbfs', endpoint, path),
    spl_peak_db: requireNumber(record, 'spl_peak_db', endpoint, path)
  }
}

function parseLevelSearchRound(value: unknown, index: number, endpoint: string): CalibV3LevelSearchRound {
  const path = 'level_search.rounds[' + index + ']'
  const record = asRecord(value, endpoint, path)
  const probes = record.probes
  if (!Array.isArray(probes)) throw invalid(endpoint, path + '.probes must be an array')
  return {
    round: requireNumber(record, 'round', endpoint, path),
    probes: probes.map((item, probeIndex) => parseLevelProbe(item, probeIndex, endpoint)),
    status: requireString(record, 'status', endpoint, path),
    next_levels: parseLevelLevels(record.next_levels, endpoint, path + '.next_levels'),
    elapsed_seconds: requireNumber(record, 'elapsed_seconds', endpoint, path),
    code: readString(record, 'code', endpoint, path),
    reason: readString(record, 'reason', endpoint, path)
  }
}

/**
 * 解析 report.json 的 `level_search` 段（每轮每通道实测 SPL + 下一轮电平 + 收敛电平）。
 *
 * 缺失/null = 本次没走闭环（没给目标声压，或给了显式逐通道电平），原因在 `level_search_note`：
 * 这里返回 null 而不是造一个空对象 ——「没走闭环」与「走了但一轮都没有」是两件事。
 */
export function parseLevelSearch(value: unknown): CalibV3LevelSearch | null {
  const endpoint = 'report.json'
  const record = optionalObject(value, endpoint, 'level_search')
  if (record === null) return null
  const rounds = record.rounds
  if (!Array.isArray(rounds)) throw invalid(endpoint, 'level_search.rounds must be an array')
  const probe = optionalObject(record.probe, endpoint, 'level_search.probe')
  return {
    target_spl_db: requireNumber(record, 'target_spl_db', endpoint, 'level_search'),
    tolerance_db: requireNumber(record, 'tolerance_db', endpoint, 'level_search'),
    start_level_dbfs: requireNumber(record, 'start_level_dbfs', endpoint, 'level_search'),
    max_step_db: requireNumber(record, 'max_step_db', endpoint, 'level_search'),
    max_rounds: requireNumber(record, 'max_rounds', endpoint, 'level_search'),
    probe: {
      seconds: probe === null ? 0 : requireNumber(probe, 'seconds', endpoint, 'level_search.probe'),
      repeats: probe === null ? 0 : requireNumber(probe, 'repeats', endpoint, 'level_search.probe')
    },
    rounds: rounds.map((item, index) => parseLevelSearchRound(item, index, endpoint)),
    final_levels: parseLevelLevels(record.final_levels, endpoint, 'level_search.final_levels'),
    converged: requireBoolean(record, 'converged', endpoint, 'level_search'),
    total_elapsed_seconds: requireNumber(record, 'total_elapsed_seconds', endpoint, 'level_search')
  }
}

/** 解析测量报告 report.json（job 产物；captures 是页面摘要的唯一来源）。 */
export function parseMeasureReport(body: unknown): CalibV3MeasureReport {
  const endpoint = 'report.json'
  const root = asRecord(body, endpoint, 'body')
  const capturesRaw = root.captures
  if (!Array.isArray(capturesRaw)) throw invalid(endpoint, 'captures must be an array')
  return {
    schema: requireString(root, 'schema', endpoint, 'body'),
    job_id: requireString(root, 'job_id', endpoint, 'body'),
    kind: requireString(root, 'kind', endpoint, 'body'),
    project: requireString(root, 'project', endpoint, 'body'),
    project_dir: readString(root, 'project_dir', endpoint, 'body'),
    measurement_dir: readString(root, 'measurement_dir', endpoint, 'body'),
    tool: readString(root, 'tool', endpoint, 'body'),
    tool_version: readString(root, 'tool_version', endpoint, 'body'),
    frames: readNumber(root, 'frames', endpoint, 'body'),
    total_bytes: readNumber(root, 'total_bytes', endpoint, 'body'),
    points: readNumber(root, 'points', endpoint, 'body'),
    captures: capturesRaw.map((item, index) => {
      const record = asRecord(item, endpoint, 'captures[' + index + ']')
      return {
        channel: readNumber(record, 'channel', endpoint, 'captures[' + index + ']'),
        sample_rate_hz: readNumber(record, 'sample_rate_hz', endpoint, 'captures[' + index + ']'),
        channels: readNumber(record, 'channels', endpoint, 'captures[' + index + ']'),
        frames: readNumber(record, 'frames', endpoint, 'captures[' + index + ']'),
        recorded_unix: readNumber(record, 'recorded_unix', endpoint, 'captures[' + index + ']'),
        bytes: requireNumber(record, 'bytes', endpoint, 'captures[' + index + ']'),
        sha256: requireString(record, 'sha256', endpoint, 'captures[' + index + ']'),
        artifact: requireString(record, 'artifact', endpoint, 'captures[' + index + ']'),
        position_id: readString(record, 'position_id', endpoint, 'captures[' + index + ']'),
        position_label: readString(record, 'position_label', endpoint, 'captures[' + index + ']'),
        position_role: readString(record, 'position_role', endpoint, 'captures[' + index + ']'),
        position_weight: readNumber(record, 'position_weight', endpoint, 'captures[' + index + ']')
      }
    }),
    verdict: readString(root, 'verdict', endpoint, 'body'),
    applied: readBoolean(root, 'applied', endpoint, 'body') ?? false,
    level_search: parseLevelSearch(root.level_search),
    level_search_note: readString(root, 'level_search_note', endpoint, 'body')
  }
}

function requireChannelNumber(record: Record<string, unknown>, field: string, endpoint: string, path: string): number[] {
  // 这两个字段是响应契约的必填数组：缺失/null 不算空数组（readNumberArray 的缺省 [] 是给可选字段的）。
  if (!Array.isArray(record[field])) throw invalid(endpoint, path + '.' + field + ' must be an array of numbers')
  const value = readNumberArray(record, field, endpoint, path)
  for (const channel of value) {
    if (!Number.isInteger(channel) || channel < 0) {
      throw invalid(endpoint, path + '.' + field + ' must contain non-negative integers')
    }
  }
  return value
}

function readPositionRole(record: Record<string, unknown>, endpoint: string, path: string): CalibV3SavedPositionRole | null {
  const value = readString(record, 'role', endpoint, path)
  if (value === null || value === 'design' || value === 'validation') return value
  throw invalid(endpoint, path + '.role must be one of "design", "validation" or null')
}

function readNonNegativeInteger(record: Record<string, unknown>, field: string, endpoint: string, path: string): number {
  const value = requireNumber(record, field, endpoint, path)
  if (!Number.isInteger(value) || value < 0) {
    throw invalid(endpoint, path + '.' + field + ' must be a non-negative integer')
  }
  return value
}

/** 解析工程已保存测点（GET /api/calibration/measurement/positions）；null 元数据原样保留，不补默认。 */
export function parseMeasurementPositionsResponse(body: unknown): CalibV3MeasurementPositionsResponse {
  const endpoint = '/api/calibration/measurement/positions'
  const root = asRecord(body, endpoint, 'body')
  if (root.ok !== true) throw invalid(endpoint, 'ok must be true')
  if (root.schema !== CALIB_V3_MEASURE_POSITIONS_SCHEMA) {
    throw invalid(endpoint, 'schema must be "' + CALIB_V3_MEASURE_POSITIONS_SCHEMA + '"')
  }
  const mode = root.mode
  if (mode !== 'legacy' && mode !== 'multipoint') {
    throw invalid(endpoint, 'mode must be one of "legacy", "multipoint"')
  }
  const positionsRaw = root.positions
  if (!Array.isArray(positionsRaw)) throw invalid(endpoint, 'positions must be an array')
  const positions = positionsRaw.map((item, index): CalibV3SavedPosition => {
    const path = 'positions[' + index + ']'
    const record = asRecord(item, endpoint, path)
    return {
      position_id: requireString(record, 'position_id', endpoint, path),
      label: readString(record, 'label', endpoint, path),
      role: readPositionRole(record, endpoint, path),
      weight: readNumber(record, 'weight', endpoint, path),
      channels: requireChannelNumber(record, 'channels', endpoint, path),
      capture_count: readNonNegativeInteger(record, 'capture_count', endpoint, path)
    }
  })
  return {
    ok: true,
    schema: CALIB_V3_MEASURE_POSITIONS_SCHEMA,
    project: requireString(root, 'project', endpoint, 'body'),
    mode,
    positions,
    unpositioned_channels: requireChannelNumber(root, 'unpositioned_channels', endpoint, 'body')
  }
}

/* ------------------------------------------------------------ 求解解析辅助 */

function optionalObject(value: unknown, endpoint: string, path: string): Record<string, unknown> | null {
  if (value === null || value === undefined) return null
  return asRecord(value, endpoint, path)
}

function parseGroupCurves(value: unknown, endpoint: string, path: string): Record<string, string> {
  const groupCurves: Record<string, string> = {}
  if (value === null || value === undefined) return groupCurves
  const record = asRecord(value, endpoint, path)
  for (const [group, curve] of Object.entries(record)) {
    if (typeof curve !== 'string' || curve.length === 0) {
      throw invalid(endpoint, path + '.' + group + ' must be a non-empty string')
    }
    groupCurves[group] = curve
  }
  return groupCurves
}

function parseSolveInputsEcho(value: unknown): CalibV3SolveInputsEcho | null {
  const endpoint = '/api/calibration/jobs/{id}'
  const record = optionalObject(value, endpoint, 'inputs_solve')
  if (record === null) return null
  return {
    project: readString(record, 'project', endpoint, 'inputs_solve'),
    group_curves: parseGroupCurves(record.group_curves, endpoint, 'inputs_solve.group_curves'),
    stimulus: optionalObject(record.stimulus, endpoint, 'inputs_solve.stimulus'),
    block_size: readNumber(record, 'block_size', endpoint, 'inputs_solve'),
    channels: readNumber(record, 'channels', endpoint, 'inputs_solve'),
    total_latency_budget_ms: readNumber(record, 'total_latency_budget_ms', endpoint, 'inputs_solve')
  }
}

function parseSolveSolutionRef(value: unknown, endpoint: string, path: string): CalibV3SolveSolutionRef {
  const record = asRecord(value, endpoint, path)
  return {
    name: requireString(record, 'name', endpoint, path),
    artifact: requireString(record, 'artifact', endpoint, path),
    sha256: requireString(record, 'sha256', endpoint, path)
  }
}

function parseSolvePlanRef(value: unknown, endpoint: string, path: string): CalibV3SolvePlanRef {
  const record = asRecord(value, endpoint, path)
  return {
    name: requireString(record, 'name', endpoint, path),
    artifact: requireString(record, 'artifact', endpoint, path),
    sha256: requireString(record, 'sha256', endpoint, path),
    graph_id: requireString(record, 'graph_id', endpoint, path)
  }
}

/** 解析 GET /jobs/{id} 的 solve 摘要（缺失 = null；类型漂移按 invalid_response 拒绝）。 */
export function parseSolveSummary(value: unknown): CalibV3SolveSummary | null {
  const endpoint = '/api/calibration/jobs/{id}'
  const record = optionalObject(value, endpoint, 'solve')
  if (record === null) return null
  return {
    project: requireString(record, 'project', endpoint, 'solve'),
    solution: parseSolveSolutionRef(record.solution, endpoint, 'solve.solution'),
    plan: parseSolvePlanRef(record.plan, endpoint, 'solve.plan'),
    manifest_sha256: requireString(record, 'manifest_sha256', endpoint, 'solve'),
    channels: readNumberArray(record, 'channels', endpoint, 'solve'),
    admission_accepted: requireBoolean(record, 'admission_accepted', endpoint, 'solve'),
    verdict: requireString(record, 'verdict', endpoint, 'solve'),
    fit_warnings: requireNumber(record, 'fit_warnings', endpoint, 'solve'),
    applied: requireBoolean(record, 'applied', endpoint, 'solve'),
    note: readString(record, 'note', endpoint, 'solve') ?? ''
  }
}

function parseApplyError(value: unknown): CalibV3SolveApplyError | null {
  const endpoint = '/api/calibration/jobs/{id}'
  const record = optionalObject(value, endpoint, 'job.apply.error')
  if (record === null) return null
  return {
    code: requireString(record, 'code', endpoint, 'job.apply.error'),
    message: readString(record, 'message', endpoint, 'job.apply.error') ?? ''
  }
}

/**
 * 解析求解 job 详情的【加法】字段：顶层 inputs_solve / solve 与 job.apply.error。
 * 它们缺失是正常的（job 还没跑完/不是求解 job），缺失一律 null，不补默认值。
 */
export function parseSolveExtras(body: unknown): CalibV3SolveExtras {
  const endpoint = '/api/calibration/jobs/{id}'
  const root = asRecord(body, endpoint, 'body')
  const jobRecord = optionalObject(root.job, endpoint, 'job')
  const applyRecord = jobRecord === null ? null : optionalObject(jobRecord.apply, endpoint, 'job.apply')
  return {
    inputs_solve: parseSolveInputsEcho(root.inputs_solve),
    solve: parseSolveSummary(root.solve),
    apply_error: applyRecord === null ? null : parseApplyError(applyRecord.error)
  }
}

function parseSolutionChannel(value: unknown, index: number): CalibV3SolutionChannel {
  const endpoint = CALIB_V3_SOLVE_SOLUTION_ARTIFACT
  const path = 'channels[' + index + ']'
  const record = asRecord(value, endpoint, path)
  const peq = optionalObject(record.peq, endpoint, path + '.peq')
  const fit = optionalObject(record.fit, endpoint, path + '.fit')
  const modal = fit === null ? null : optionalObject(fit.modal_residual_after_p, endpoint, path + '.fit.modal_residual_after_p')
  return {
    dac: requireNumber(record, 'dac', endpoint, path),
    name: readString(record, 'name', endpoint, path),
    group: readString(record, 'group', endpoint, path),
    curve: readString(record, 'curve', endpoint, path),
    band_count: peq === null ? null : readNumber(peq, 'band_count', endpoint, path + '.peq'),
    modal_rms_db: modal === null ? null : readNumber(modal, 'rms_after_db', endpoint, path + '.fit.modal_residual_after_p'),
    modal_max_db: modal === null ? null : readNumber(modal, 'max_after_db', endpoint, path + '.fit.modal_residual_after_p'),
    headroom_db: fit === null ? null : readNumber(fit, 'headroom_db', endpoint, path + '.fit'),
    headroom_pass: fit === null ? null : readBoolean(fit, 'headroom_pass', endpoint, path + '.fit')
  }
}

function parseSolutionPlan(value: unknown): CalibV3SolutionPlan {
  const endpoint = CALIB_V3_SOLVE_SOLUTION_ARTIFACT
  const record = asRecord(value, endpoint, 'plan')
  return {
    path: readString(record, 'path', endpoint, 'plan'),
    sha256: requireString(record, 'sha256', endpoint, 'plan'),
    bytes: requireNumber(record, 'bytes', endpoint, 'plan'),
    graph_id: requireString(record, 'graph_id', endpoint, 'plan'),
    sample_rate_hz: readNumber(record, 'sample_rate_hz', endpoint, 'plan'),
    block_size: readNumber(record, 'block_size', endpoint, 'plan'),
    channels: readNumber(record, 'channels', endpoint, 'plan'),
    lanes: readNumber(record, 'lanes', endpoint, 'plan')
  }
}

function parseSolutionAdmission(value: unknown): CalibV3SolutionAdmission {
  const endpoint = CALIB_V3_SOLVE_SOLUTION_ARTIFACT
  const record = asRecord(value, endpoint, 'admission')
  const rejectionsRaw = record.rejections
  if (rejectionsRaw !== null && rejectionsRaw !== undefined && !Array.isArray(rejectionsRaw)) {
    throw invalid(endpoint, 'admission.rejections must be an array or null')
  }
  return {
    accepted: requireBoolean(record, 'accepted', endpoint, 'admission'),
    rejections: Array.isArray(rejectionsRaw)
      ? rejectionsRaw.map((item, index) => {
          const path = 'admission.rejections[' + index + ']'
          const rejection = asRecord(item, endpoint, path)
          return {
            code: requireString(rejection, 'code', endpoint, path),
            detail: readString(rejection, 'detail', endpoint, path) ?? ''
          }
        })
      : []
  }
}

/**
 * 解析 solution.json（工程目录里的唯一求解产物；下载视图与磁盘逐字节相同）。
 * 只搬运 daemon 写出的字段：schema/plan/channels/admission/fit.warnings/verdict。
 */
export function parseSolution(body: unknown): CalibV3Solution {
  const endpoint = CALIB_V3_SOLVE_SOLUTION_ARTIFACT
  const root = asRecord(body, endpoint, 'body')
  const schema = requireString(root, 'schema', endpoint, 'body')
  if (schema !== CALIB_V3_SOLUTION_SCHEMA) {
    throw invalid(endpoint, 'schema must be "' + CALIB_V3_SOLUTION_SCHEMA + '"')
  }
  const channelsRaw = root.channels
  if (!Array.isArray(channelsRaw)) throw invalid(endpoint, 'channels must be an array')
  const verdict = optionalObject(root.verdict, endpoint, 'verdict')
  const fit = optionalObject(root.fit, endpoint, 'fit')
  return {
    schema,
    project: requireString(root, 'project', endpoint, 'body'),
    verdict_status: verdict === null ? null : readString(verdict, 'status', endpoint, 'verdict'),
    not_applied: readBoolean(root, 'not_applied', endpoint, 'body'),
    plan: parseSolutionPlan(root.plan),
    channels: channelsRaw.map((item, index) => parseSolutionChannel(item, index)),
    admission: parseSolutionAdmission(root.admission),
    fit_warnings: fit === null ? [] : readStringArray(fit, 'warnings', endpoint, 'fit')
  }
}

/* --------------------------------------------------------- 第 4 步对比解析 */

function parseComparePoint(value: unknown, endpoint: string, path: string): CalibV3CurvePoint {
  const record = asRecord(value, endpoint, path)
  return { hz: requireNumber(record, 'hz', endpoint, path), db: requireNumber(record, 'db', endpoint, path) }
}

function parseComparePoints(value: unknown, endpoint: string, path: string): CalibV3CurvePoint[] {
  if (!Array.isArray(value)) throw invalid(endpoint, path + ' must be an array of {hz,db} points')
  return value.map((item, index) => parseComparePoint(item, endpoint, path + '[' + index + ']'))
}

function parseCompareIrRef(value: unknown, endpoint: string): CalibV3CompareIrRef | null {
  const path = 'curves.measured.channels[].ir'
  const record = optionalObject(value, endpoint, path)
  if (record === null) return null
  return {
    artifact: requireString(record, 'artifact', endpoint, path),
    sha256: requireString(record, 'sha256', endpoint, path),
    frames: requireNumber(record, 'frames', endpoint, path),
    sample_rate_hz: requireNumber(record, 'sample_rate_hz', endpoint, path)
  }
}

function parseCompareMeasuredChannel(value: unknown, index: number, endpoint: string): CalibV3CompareMeasuredChannel {
  const path = 'curves.measured.channels[' + index + ']'
  const record = asRecord(value, endpoint, path)
  return {
    dac: requireNumber(record, 'dac', endpoint, path),
    point_count: requireNumber(record, 'point_count', endpoint, path),
    freq_min_hz: readNumber(record, 'freq_min_hz', endpoint, path),
    freq_max_hz: readNumber(record, 'freq_max_hz', endpoint, path),
    sample_rate_hz: readNumber(record, 'sample_rate_hz', endpoint, path),
    response_sha256: readString(record, 'response_sha256', endpoint, path),
    ir: parseCompareIrRef(record.ir, endpoint),
    points: parseComparePoints(record.points, endpoint, path + '.points')
  }
}

function parseCompareMeasuredCurve(value: unknown, endpoint: string): CalibV3CompareMeasuredCurve {
  const path = 'curves.measured'
  const record = asRecord(value, endpoint, path)
  const channelsRaw = record.channels
  if (!Array.isArray(channelsRaw)) throw invalid(endpoint, path + '.channels must be an array')
  return {
    source: requireString(record, 'source', endpoint, path),
    unit: readString(record, 'unit', endpoint, path),
    channel_count: requireNumber(record, 'channel_count', endpoint, path),
    point_count: requireNumber(record, 'point_count', endpoint, path),
    freq_min_hz: readNumber(record, 'freq_min_hz', endpoint, path),
    freq_max_hz: readNumber(record, 'freq_max_hz', endpoint, path),
    sample_rate_hz: readNumber(record, 'sample_rate_hz', endpoint, path),
    missing_channels: readNumberArray(record, 'missing_channels', endpoint, path),
    channels: channelsRaw.map((item, index) => parseCompareMeasuredChannel(item, index, endpoint))
  }
}

function parseCompareTargetCurve(value: unknown, endpoint: string): CalibV3CompareTargetCurve {
  const path = 'curves.target'
  const record = asRecord(value, endpoint, path)
  return {
    source: requireString(record, 'source', endpoint, path),
    curve_id: requireString(record, 'curve_id', endpoint, path),
    sha256: requireString(record, 'sha256', endpoint, path),
    points_sha256: readString(record, 'points_sha256', endpoint, path),
    created_at: readString(record, 'created_at', endpoint, path),
    updated_at: readString(record, 'updated_at', endpoint, path),
    superseded_by: readString(record, 'superseded_by', endpoint, path),
    layout: readString(record, 'layout', endpoint, path),
    group: requireString(record, 'group', endpoint, path),
    name: readString(record, 'name', endpoint, path),
    note: readString(record, 'note', endpoint, path),
    interpolation: readString(record, 'interpolation', endpoint, path),
    edge_policy: readString(record, 'edge_policy', endpoint, path),
    normalization: readString(record, 'normalization', endpoint, path),
    reference_gain_db: readNumber(record, 'reference_gain_db', endpoint, path),
    curtains: parseCurtains(record.curtains, endpoint, path + '.curtains'),
    point_count: requireNumber(record, 'point_count', endpoint, path),
    freq_min_hz: readNumber(record, 'freq_min_hz', endpoint, path),
    freq_max_hz: readNumber(record, 'freq_max_hz', endpoint, path),
    family: readString(record, 'family', endpoint, path),
    curve_source: readString(record, 'curve_source', endpoint, path),
    points: parseComparePoints(record.points, endpoint, path + '.points')
  }
}

function parseComparePredictedChannel(value: unknown, index: number, endpoint: string): CalibV3ComparePredictedChannel {
  const path = 'curves.predicted.channels[' + index + ']'
  const record = asRecord(value, endpoint, path)
  return {
    dac: requireNumber(record, 'dac', endpoint, path),
    point_count: requireNumber(record, 'point_count', endpoint, path),
    freq_min_hz: readNumber(record, 'freq_min_hz', endpoint, path),
    freq_max_hz: readNumber(record, 'freq_max_hz', endpoint, path),
    sample_rate_hz: readNumber(record, 'sample_rate_hz', endpoint, path),
    peq_band_count: requireNumber(record, 'peq_band_count', endpoint, path),
    fit: optionalObject(record.fit, endpoint, path + '.fit'),
    points: parseComparePoints(record.points, endpoint, path + '.points')
  }
}

function parseCompareSolutionRef(value: unknown, endpoint: string): CalibV3CompareSolutionRef {
  const path = 'curves.predicted.solution'
  const record = asRecord(value, endpoint, path)
  return {
    path: readString(record, 'path', endpoint, path),
    sha256: requireString(record, 'sha256', endpoint, path),
    plan_sha256: readString(record, 'plan_sha256', endpoint, path),
    plan_graph_id: readString(record, 'plan_graph_id', endpoint, path),
    plan_sample_rate_hz: readNumber(record, 'plan_sample_rate_hz', endpoint, path),
    verdict: readString(record, 'verdict', endpoint, path)
  }
}

function parseComparePredictedCurve(value: unknown, endpoint: string): CalibV3ComparePredictedCurve {
  const path = 'curves.predicted'
  const record = asRecord(value, endpoint, path)
  const channelsRaw = record.channels
  if (!Array.isArray(channelsRaw)) throw invalid(endpoint, path + '.channels must be an array')
  return {
    source: requireString(record, 'source', endpoint, path),
    basis: readString(record, 'basis', endpoint, path),
    anchor_hz: readNumber(record, 'anchor_hz', endpoint, path),
    channel_count: requireNumber(record, 'channel_count', endpoint, path),
    point_count: requireNumber(record, 'point_count', endpoint, path),
    freq_min_hz: readNumber(record, 'freq_min_hz', endpoint, path),
    freq_max_hz: readNumber(record, 'freq_max_hz', endpoint, path),
    solution: parseCompareSolutionRef(record.solution, endpoint),
    channels: channelsRaw.map((item, index) => parseComparePredictedChannel(item, index, endpoint))
  }
}

function parseCompareCurveSummary(value: unknown, endpoint: string, path: string): CalibV3CompareCurveSummary | null {
  const record = optionalObject(value, endpoint, path)
  if (record === null) return null
  return {
    channel_count: readNumber(record, 'channel_count', endpoint, path),
    point_count: readNumber(record, 'point_count', endpoint, path),
    freq_min_hz: readNumber(record, 'freq_min_hz', endpoint, path),
    freq_max_hz: readNumber(record, 'freq_max_hz', endpoint, path)
  }
}

/**
 * 解析 GET /api/calibration/compare 的响应。
 *
 * 缺失项（缺数据）是**正常的**：曲线为 null、原因码在 reasons 里；这里只做形状校验，
 * 不把 null 补成默认曲线、不把缺字段当空数组。
 *
 * `reasons` 原样保留（含 T379 新增的 `project = 'project_missing'`：工程还没测过时 daemon 给
 * 200 + `available:false`，不再是 404，所以这里也没有 404 的特殊分支）。
 */
export function parseCompareResponse(body: unknown): CalibV3CompareResponse {
  const endpoint = '/api/calibration/compare'
  const root = asRecord(body, endpoint, 'body')
  if (root.schema !== CALIB_V3_COMPARE_SCHEMA) {
    throw invalid(endpoint, 'schema must be "' + CALIB_V3_COMPARE_SCHEMA + '"')
  }
  const curvesRaw = asRecord(root.curves, endpoint, 'body.curves')
  const summaryRaw = asRecord(root.summary, endpoint, 'body.summary')
  const measured = curvesRaw.measured
  const target = curvesRaw.target
  const predicted = curvesRaw.predicted
  return {
    schema: CALIB_V3_COMPARE_SCHEMA,
    project: requireString(root, 'project', endpoint, 'body'),
    group: requireString(root, 'group', endpoint, 'body'),
    layout: readString(root, 'layout', endpoint, 'body'),
    channels: readNumberArray(root, 'channels', endpoint, 'body'),
    available: requireBoolean(root, 'available', endpoint, 'body'),
    summary: {
      measured: parseCompareCurveSummary(summaryRaw.measured, endpoint, 'body.summary.measured'),
      target: parseCompareCurveSummary(summaryRaw.target, endpoint, 'body.summary.target'),
      predicted: parseCompareCurveSummary(summaryRaw.predicted, endpoint, 'body.summary.predicted')
    },
    curves: {
      measured: measured === null || measured === undefined ? null : parseCompareMeasuredCurve(measured, endpoint),
      target: target === null || target === undefined ? null : parseCompareTargetCurve(target, endpoint),
      predicted: predicted === null || predicted === undefined ? null : parseComparePredictedCurve(predicted, endpoint)
    },
    reasons: parseReasons(root.reasons, endpoint),
    reason_details: parseReasons(root.reason_details, endpoint),
    notes: readStringArray(root, 'notes', endpoint, 'body')
  }
}

/**
 * 取后端的结构化错误（code/message/details 原样）；非 ApiError（网络/超时/解析异常）返回 null。
 * 页面用它展示 apply 失败原文，尤其 E_SOLVE_PLAN_MISMATCH 的期望/实际 sha256。
 */
export function daemonErrorFrom(error: unknown): CalibV3DaemonError | null {
  if (!(error instanceof ApiError)) return null
  const details =
    typeof error.details === 'object' && error.details !== null && !Array.isArray(error.details)
      ? (error.details as Record<string, unknown>)
      : null
  return { status: error.status, code: error.code, message: error.message, details }
}

/* --------------------------------------------------------------- 错误字段 */

function detailString(details: Record<string, unknown>, key: string): string | null {
  const value = details[key]
  return typeof value === 'string' && value.length > 0 ? value : null
}

/**
 * 取出后端 E_TARGET_CURVE_INVALID 的原始 details.reason/field/detail。
 * 返回 null = 不是曲线语义拒绝（页面按普通 API 错误展示）。
 */
export function curveRejection(error: unknown): CalibV3CurveRejection | null {
  if (!(error instanceof ApiError) || error.code !== E_TARGET_CURVE_INVALID) return null
  const details =
    typeof error.details === 'object' && error.details !== null && !Array.isArray(error.details)
      ? (error.details as Record<string, unknown>)
      : {}
  return {
    status: error.status,
    code: error.code,
    reason: detailString(details, 'reason'),
    field: detailString(details, 'field'),
    detail: detailString(details, 'detail'),
    message: error.message
  }
}

/* --------------------------------------------------------------- 端点封装 */

export interface CalibV3RequestOptions {
  signal?: AbortSignal
}

export interface CalibV3ListCurvesParams {
  project?: string
  group?: string
  includeSuperseded?: boolean
  limit?: number
  offset?: number
}

export interface CalibV3Api {
  getGroups(options?: CalibV3RequestOptions): Promise<CalibV3GroupsResponse>
  listCurves(params?: CalibV3ListCurvesParams, options?: CalibV3RequestOptions): Promise<CalibV3CurvesResponse>
  getCurve(id: string, params?: { project?: string }, options?: CalibV3RequestOptions): Promise<CalibV3CurveDetail>
  createCurve(request: CalibV3CurveWriteRequest, options?: CalibV3RequestOptions): Promise<CalibV3CurveDetail>
  updateCurve(id: string, request: CalibV3CurveWriteRequest, options?: CalibV3RequestOptions): Promise<CalibV3CurveDetail>
  deleteCurve(id: string, params?: { project?: string }, options?: CalibV3RequestOptions): Promise<void>
  createMeasureJob(request: CalibV3MeasureJobRequest, options?: CalibV3RequestOptions): Promise<CalibrationCreateJobResult>
  getJob(jobId: string, options?: CalibV3RequestOptions): Promise<CalibrationJobResponse>
  getMeasureJob(jobId: string, options?: CalibV3RequestOptions): Promise<CalibrationJob>
  createSolveJob(request: CalibV3SolveJobRequest, options?: CalibV3RequestOptions): Promise<CalibrationCreateJobResult>
  /** 求解 job 详情：job 本体 + 【加法】字段（inputs_solve / solve / job.apply.error）。 */
  getSolveJob(jobId: string, options?: CalibV3RequestOptions): Promise<CalibV3SolveJobDetail>
  /** POST /jobs/{id}/apply 旧单发（body {}）：prepare+commit 一次完成，成功才回 applied:true。 */
  applyJob(jobId: string, options?: CalibV3RequestOptions): Promise<CalibrationApplyOutcome>
  /** POST /api/model/calibration {job}：T374 合并 apply（保留路由/分频/低音管理，只合并模态 EQ）。 */
  applyMergedSolve(jobId: string, options?: CalibV3RequestOptions): Promise<CalibV3MergedApplyReceipt>
  /** POST /jobs/{id}/rollback 旧单发（body {}）：回滚到应用前的版本。 */
  rollbackJob(jobId: string, options?: CalibV3RequestOptions): Promise<CalibrationRollbackOutcome>
  cancelJob(jobId: string, options?: CalibV3RequestOptions): Promise<{ job_id: string | null; status: CalibrationJobStatus | null }>
  downloadArtifact(jobId: string, name: string, options?: CalibV3RequestOptions): Promise<CalibrationArtifactDownload>
  /** 工程已保存的测量测点（只读；刷新/换工程后仍可列出，不依赖最新 measure job 报告）。 */
  getMeasurementPositions(params: { project: string }, options?: CalibV3RequestOptions): Promise<CalibV3MeasurementPositionsResponse>
  /** 第 4 步对比：三条曲线（measured / target / predicted）+ 每项稳定原因码（只读）。 */
  getCompare(params: CalibV3CompareParams, options?: CalibV3RequestOptions): Promise<CalibV3CompareResponse>
}

function curvePath(id: string): string {
  return '/api/calibration/target-curves/' + encodeURIComponent(id)
}

/** 用共享 ApiClient 构造 V3 API（单测注入 fetchImpl/baseUrl 即可脱离网络）。 */
export function createCalibV3Api(client: ApiClient): CalibV3Api {
  // job 的通用读/取消/产物下载与既有端点同形：直接复用旧 API 的解析器，避免两套 job 解析漂移。
  const jobs = createCalibrationApi(client)
  return {
    async getGroups(options = {}) {
      const body = await client.get<unknown>('/api/calibration/groups', {
        timeoutMs: CALIB_V3_TIMEOUT_MS,
        ...(options.signal ? { signal: options.signal } : {})
      })
      return parseGroupsResponse(body)
    },

    async listCurves(params = {}, options = {}) {
      const body = await client.get<unknown>('/api/calibration/target-curves', {
        timeoutMs: CALIB_V3_TIMEOUT_MS,
        query: {
          project: params.project,
          group: params.group,
          include_superseded: params.includeSuperseded === true ? 'true' : params.includeSuperseded === false ? 'false' : undefined,
          limit: params.limit,
          offset: params.offset
        },
        ...(options.signal ? { signal: options.signal } : {})
      })
      return parseCurvesResponse(body)
    },

    async getCurve(id, params = {}, options = {}) {
      const body = await client.get<unknown>(curvePath(id), {
        timeoutMs: CALIB_V3_TIMEOUT_MS,
        query: { project: params.project },
        ...(options.signal ? { signal: options.signal } : {})
      })
      return parseCurveDetail(body)
    },

    async createCurve(request, options = {}) {
      const body = await client.post<unknown>('/api/calibration/target-curves', request, {
        timeoutMs: CALIB_V3_TIMEOUT_MS,
        ...(options.signal ? { signal: options.signal } : {})
      })
      return parseCurveDetail(body)
    },

    async updateCurve(id, request, options = {}) {
      const body = await client.put<unknown>(curvePath(id), request, {
        timeoutMs: CALIB_V3_TIMEOUT_MS,
        ...(options.signal ? { signal: options.signal } : {})
      })
      return parseCurveDetail(body)
    },

    async deleteCurve(id, params = {}, options = {}) {
      await client.delete<unknown>(curvePath(id), {
        timeoutMs: CALIB_V3_TIMEOUT_MS,
        query: { project: params.project },
        ...(options.signal ? { signal: options.signal } : {})
      })
    },

    async createMeasureJob(request, options = {}) {
      const body = await client.post<unknown>('/api/calibration/jobs', request, {
        timeoutMs: CALIB_V3_TIMEOUT_MS,
        ...(options.signal ? { signal: options.signal } : {})
      })
      return parseCreateJobResponse(body)
    },

    async getJob(jobId, options = {}) {
      const body = await client.get<unknown>('/api/calibration/jobs/' + encodeURIComponent(jobId), {
        timeoutMs: CALIB_V3_TIMEOUT_MS,
        ...(options.signal ? { signal: options.signal } : {})
      })
      return parseJobResponse(body)
    },

    async getMeasureJob(jobId, options = {}) {
      const response = await this.getJob(jobId, options)
      return response.job
    },

    async createSolveJob(request, options = {}) {
      const body = await client.post<unknown>('/api/calibration/jobs', request, {
        timeoutMs: CALIB_V3_TIMEOUT_MS,
        ...(options.signal ? { signal: options.signal } : {})
      })
      return parseCreateJobResponse(body)
    },

    async getSolveJob(jobId, options = {}) {
      // 求解 job 的加法字段在详情响应**顶层**（inputs_solve / solve），job.apply.error 在 job 内；
      // 一次 GET 同时喂给既有 job 解析器与求解解析器，避免两套 job 解析漂移。
      const body = await client.get<unknown>('/api/calibration/jobs/' + encodeURIComponent(jobId), {
        timeoutMs: CALIB_V3_TIMEOUT_MS,
        ...(options.signal ? { signal: options.signal } : {})
      })
      return { response: parseJobResponse(body), extras: parseSolveExtras(body) }
    },

    async applyJob(jobId, options = {}) {
      return await jobs.applyJob(jobId, null, options)
    },

    async applyMergedSolve(jobId, options = {}) {
      // body 恰一个 job 字段（多出字段 daemon 会 400）；写请求走共享 ApiClient 自动带 CSRF。
      const body = await client.post<unknown>('/api/model/calibration', { job: jobId }, {
        timeoutMs: CALIB_V3_MERGED_APPLY_TIMEOUT_MS,
        ...(options.signal ? { signal: options.signal } : {})
      })
      return parseMergedApplyReceipt(body)
    },

    async rollbackJob(jobId, options = {}) {
      // 与 applyJob 同一条旧单发路径（body {}）；解析器复用旧 API 的 parseRollbackOutcome，
      // 保证「rolled_back 必须为 true」这条语义只有一份实现。
      return await jobs.rollbackJob(jobId, null, options)
    },

    async cancelJob(jobId, options = {}) {
      return await jobs.cancelJob(jobId, options)
    },

    async downloadArtifact(jobId, name, options = {}) {
      return await jobs.downloadArtifact(jobId, name, options)
    },

    async getMeasurementPositions(params, options = {}) {
      const body = await client.get<unknown>('/api/calibration/measurement/positions', {
        timeoutMs: CALIB_V3_TIMEOUT_MS,
        query: { project: params.project },
        ...(options.signal ? { signal: options.signal } : {})
      })
      return parseMeasurementPositionsResponse(body)
    },

    async getCompare(params, options = {}) {
      const body = await client.get<unknown>('/api/calibration/compare', {
        timeoutMs: CALIB_V3_TIMEOUT_MS,
        query: { project: params.project, group: params.group },
        ...(options.signal ? { signal: options.signal } : {})
      })
      return parseCompareResponse(body)
    }
  }
}

/** 测量 job 是否在跑（轮询继续条件）。 */
export function isMeasureJobActive(status: CalibrationJobStatus | null | undefined): boolean {
  return status === 'queued' || status === 'running'
}

/** 从 job 产物列表里找 report.json（缺失返回 null，不猜路径）。 */
export function findReportArtifact(job: CalibrationJob): { name: string; bytes: number | null; sha256: string | null } | null {
  const found = job.artifacts.find((artifact) => artifact.name === 'report.json')
  if (found === undefined) return null
  return { name: found.name, bytes: found.bytes, sha256: found.sha256 }
}
