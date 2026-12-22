<script setup lang="ts">
/**
 * 校准页四步重写（D-034，T39 起四步全部接真后端）：
 *   第 1 步 测量（只录，single_point_measure job，真实后端状态 + report.json 产物摘要）
 *   第 2 步 按组目标曲线（组来自 GET /groups，画板可拖动 + 键盘，保存/读取/新版本走 target-curves CRUD）
 *   第 3 步 求解（calibration_solve job：选组 + 该组当前目标曲线 -> 轮询真实 job -> solution 摘要/每通道）
 *   第 4 步 应用（主按钮走 POST /api/model/calibration 合并 apply：保留路由/分频/低音管理，一步到位；
 *            raw apply 收进高级/排障折叠区并强制二次确认；回滚同样二次确认）
 *
 * 旧页 CalibrationView.vue 按 D-029 保留，路由见 router/index.ts（/calibration/legacy）。
 *
 * 数据纪律（D-008 / D-031 / D-034）：
 * - 测量/求解的进度/阶段/产物摘要全部来自后端 job（report.json / solution.json）；null 写「后端未上报」，
 *   不画假进度、不补默认值、不把 apply 草稿当生效；
 * - 组不硬编码，直接渲染 /groups 的 groups/reasons；曲线列表只取该组当前版本；
 * - 曲线保存后以服务端回执回填，并把 E_TARGET_CURVE_INVALID 的 details.reason/field/detail 原样展示；
 * - apply 失败原样展示 daemon 的 code/message/details（E_SOLVE_PLAN_MISMATCH 的期望/实际 sha256 在内）。
 */
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { ElMessage } from 'element-plus'
import PageHeader from '@/components/PageHeader.vue'
import RefreshButton from '@/components/RefreshButton.vue'
import CalibV3ComparePanel from '@/components/calibration/CalibV3ComparePanel.vue'
import CalibV3CurveBoard from '@/components/calibration/CalibV3CurveBoard.vue'
import CalibV3ErrorText from '@/components/calibration/CalibV3ErrorText.vue'
import { calibrationErrorText, isI18nKey } from '@/components/calibration/calibV3ErrorText'
import ConfirmDialog from '@/components/common/ConfirmDialog.vue'
import { useConfirmGate } from '@/components/common/useConfirmGate'
import {
  applyErrorTextKey,
  applyRawConfirm,
  applyRetryHintKey,
  applyRollbackConfirm,
  formatApplyAt,
  formatCalibrationLanes,
  formatChannelList,
  mergedArtifactSha,
  mergedModalBands,
  mergedSolutionSha
} from '@/components/calibration/calibV3Apply'
import type { CalibrationErrorInfo, CalibrationJob } from '@/api/calibration'
import { APPLY_ALREADY_APPLIED, E_SOLVE_PLAN_MISMATCH, type CalibV3CurvePoint } from '@/api/calibV3'
import {
  CALIB_V3_STEPS,
  buildMeasureRequest,
  buildSolveRequest,
  calibV3Controller,
  calibV3State,
  draftIsSupersededVersion,
  draftIsVersionOfCurrent,
  levelFieldMode,
  levelSearchFailureKey,
  levelSearchView,
  loadCalibV3Page,
  solveCurvesForGroup,
  solveHasApplicablePlan,
  solveIsApplied,
  stopCalibV3Polling,
  subBandNoteKey,
  subGroupChannels,
  type CalibV3Step
} from '@/stores/calibV3'
import { CURVE_GRID_HZ, DEFAULT_MAX_BOOST_DB, MAX_BOOST_LIMIT_DB, normalizeProject, parseChannelsText } from '@/components/calibration/calibV3Curve'
import { formatNumericText, readNumericDraft } from '@/lib/numericDraft'
import { readMaxBoostDraft } from '@/lib/controlDrafts'

const { t } = useI18n({ useScope: 'global' })
const state = calibV3State
/** 本地输入校验错误（没有发出请求，所以没有后端 code）。 */
const localMeasureError = ref<string | null>(null)
const sampleRateOptions = [44100, 48000, 88200, 96000] as const

const steps = computed(() =>
  CALIB_V3_STEPS.map((step) => ({
    step,
    key: stepKey(step),
    label: t('calibV3.steps.' + stepKey(step)),
    current: state.step === step,
    done: step === 1 && state.measure.phase === 'succeeded'
  }))
)

function stepKey(step: CalibV3Step): 'measure' | 'curve' | 'solve' | 'compare' {
  if (step === 1) return 'measure'
  if (step === 2) return 'curve'
  if (step === 3) return 'solve'
  return 'compare'
}

function go(step: CalibV3Step): void {
  calibV3Controller.setStep(step)
  // 第 4 步一进来就读一次三条曲线（只读 GET；失败原因显示在面板里，不额外弹错误）。
  if (step === 4) void calibV3Controller.loadCompare()
}

/**
 * 工程 id 也是第 2/3 步曲线的查询范围（GET /target-curves?project=）。
 * 旧实现只在挂载时读一次：用户把工程改成 B 之后，列表还是 A 的曲线，而保存会写进 B —— 改了不生效。
 * 这里在输入框提交（blur/回车）时按新工程重新读一次；工程非法时不动（输入框下方已有校验提示）。
 */
let loadedProject: string | null = null

function onProjectChange(): void {
  const project = normalizeProject(state.project)
  if (state.project.trim().length > 0 && project === null) {
    // 非法工程：已保存测点不能继续挂在页面上（store 清回 idle 且不发请求）；修正后需要重新装载。
    loadedProject = null
    void calibV3Controller.loadSavedPositions()
    return
  }
  if (project === loadedProject) return
  loadedProject = project
  // T450：换工程 = 换数据来源；旧工程的求解 job/错误不能继续挂在新工程下（活动 job 仍由 store 轮询，不在这里掐断）。
  // T457：轮询因致命读取错误停掉后，旧 detail 的 running 不再算活动 job；此时换工程应清掉旧求解状态。
  if (!solveActive.value) calibV3Controller.clearSolve()
  void calibV3Controller.loadCurves()
  // 工程已保存测点同样按当前工程重读；空/非法工程由 store 清回 idle 且不发请求。
  void calibV3Controller.loadSavedPositions()
  // 换工程 = 换数据来源：清掉对比响应，避免把上一个工程的三条线当成本工程的。
  calibV3Controller.setCompareGroup('')
  if (state.step === 4) void calibV3Controller.loadCompare()
}

/* ------------------------------------------------------------ 第 1 步测量 */

const projectValid = computed(() => state.project.trim().length === 0 || /^[A-Za-z0-9_-]{1,64}$/.test(state.project.trim()))

/** sub 组通道来自后端派生组（组没读到时为空 → 不发带限，页面上会说明）。 */
const subChannels = computed(() => subGroupChannels(state.groups))

const measureCheck = computed(() =>
  buildMeasureRequest({
    audible: state.audible,
    project: state.project,
    channelsText: state.channelsText,
    levelText: state.levelText,
    sampleRate: state.sampleRate,
    targetSplEnabled: state.targetSplEnabled,
    targetSplText: state.targetSplText,
    subBandEnabled: state.subBandEnabled,
    subChannels: subChannels.value,
    channelLevels: state.channelLevelsText,
    probeSecondsText: state.probeSecondsText,
    probeRepeatsText: state.probeRepeatsText,
    positionIdText: state.positionIdText,
    positionLabelText: state.positionLabelText,
    positionRole: state.positionRole,
    positionWeightText: state.positionWeightText
  })
)
const measureActive = computed(() => {
  const status = state.measure.job?.status
  return state.measure.polling || status === 'queued' || status === 'running' || state.measure.starting
})
/** 测点队列非空时，开始按钮按队列首项的元数据校验；其余输入仍来自当前草稿。 */
const queueStartCheck = computed(() => {
  const first = state.measure.positionQueue[0]
  if (first === undefined) return measureCheck.value
  return buildMeasureRequest({
    audible: state.audible,
    project: state.project,
    channelsText: state.channelsText,
    levelText: state.levelText,
    sampleRate: state.sampleRate,
    targetSplEnabled: state.targetSplEnabled,
    targetSplText: state.targetSplText,
    subBandEnabled: state.subBandEnabled,
    subChannels: subChannels.value,
    channelLevels: state.channelLevelsText,
    probeSecondsText: state.probeSecondsText,
    probeRepeatsText: state.probeRepeatsText,
    positionIdText: first.position_id,
    positionLabelText: first.position_label ?? '',
    positionRole: first.position_role,
    positionWeightText: first.position_weight === undefined ? '' : String(first.position_weight)
  })
})
const queueLocked = computed(
  () => state.measure.starting || state.measure.polling || state.measure.queueStatus === 'running' || state.measure.cancelling
)
const queueCurrent = computed(() => {
  const index = state.measure.queueIndex
  return index >= 0 && index < state.measure.positionQueue.length ? state.measure.positionQueue[index] : null
})
const queueRemaining = computed(() => {
  const status = state.measure.queueStatus
  if (status !== 'running' && status !== 'failed' && status !== 'cancelled') return []
  return state.measure.queueIndex >= 0 ? state.measure.positionQueue.slice(state.measure.queueIndex + 1) : []
})
const queueRemainingText = computed(() =>
  queueRemaining.value.map((item) => item.position_label ? `${item.position_id} (${item.position_label})` : item.position_id).join(', ')
)
const canStartMeasure = computed(
  () => state.audible && projectValid.value && (state.measure.positionQueue.length > 0 ? queueStartCheck.value.ok : measureCheck.value.ok) && !measureActive.value && !state.measure.cancelling
)

const jobStatusLabel = computed(() => {
  const status = state.measure.job?.status ?? null
  if (status === null) return state.measure.polling ? t('calibV3.jobStatus.queued') : t('calibV3.notReported')
  return t('calibV3.jobStatus.' + status)
})

const progressPercent = computed<number | null>(() => {
  const progress = state.measure.job?.progress ?? null
  if (progress === null || !Number.isFinite(progress)) return null
  return Math.round(Math.min(Math.max(progress, 0), 1) * 100)
})

const measureSteps = computed(() => state.measure.job?.steps ?? [])

const report = computed(() => state.measure.report)

/** 最新测量报告中登记的测点（项目索引累积；旧单点报告没有 position_id，自然为空）。 */
const measuredPositions = computed(() => {
  const grouped = new Map<string, { id: string; label: string | null; role: string; weight: number | null; channels: number[] }>()
  for (const capture of report.value?.captures ?? []) {
    const id = typeof capture.position_id === 'string' && capture.position_id.length > 0 ? capture.position_id : null
    if (id === null) continue
    let item = grouped.get(id)
    if (item === undefined) {
      item = {
        id,
        label: typeof capture.position_label === 'string' && capture.position_label.length > 0 ? capture.position_label : null,
        role: capture.position_role === 'validation' ? 'validation' : 'design',
        weight: typeof capture.position_weight === 'number' ? capture.position_weight : null,
        channels: []
      }
      grouped.set(id, item)
    }
    if (typeof capture.channel === 'number' && !item.channels.includes(capture.channel)) item.channels.push(capture.channel)
  }
  return Array.from(grouped.values())
})

/** 工程已保存测点（GET /api/calibration/measurement/positions）：仅来自 savedPositions.data，不本地拼造。 */
const savedPositions = computed(() => state.savedPositions.data)

/** 纯函数的翻译入口（store 里的文案函数不依赖 Vue/i18n 实例，便于单测）。 */
const translate = (key: string, params?: Record<string, unknown>): string =>
  params === undefined ? t(key) : t(key, params)

/** 闭环逐通道配平：每一轮实测 → 页面上的一行（没走闭环时 null）。 */
const levelSearch = computed(() => levelSearchView(report.value?.level_search ?? null, translate))

/** 没走闭环时后台给的原因原文（原样展示，不翻译）。 */
const levelSearchNote = computed<string | null>(() => report.value?.level_search_note ?? null)

/** 闭环失败时的中文主句（后台的 code/message 仍原样显示在它下面）。 */
const levelSearchFailureHint = computed<string | null>(() => {
  const key = levelSearchFailureKey(state.measure.job?.error?.code ?? null)
  return key === null ? null : t(key)
})

function capNumber(value: number | null): string {
  return value === null ? t('calibV3.notReported') : String(value)
}

function capRate(value: number | null): string {
  return value === null ? t('calibV3.notReported') : String(value) + ' Hz'
}

/**
 * 错误行的**中文主句**（2026-12-13 验收修）：
 * 原来这里返回 `code · detail`，而 detail 对解析失败是前端自己拼的英文，用户读到的是英文内部原因；
 * `error.calibration.*` 的中文主句早就写好了却一次都没用上。原文（code/message）仍原样保留，
 * 由 `<CalibV3ErrorText>` 渲染成第二行 mono 小字。
 */
function errorLine(error: CalibrationErrorInfo | null): string {
  return calibrationErrorText(error, (key: string) => t(key)).main
}

/**
 * 本地校验/守卫错误的文案（status=0，没有后端 code）：
 * detail 是 i18n 键（`calibV3.*`）就翻译成人话——否则只会拿到通用主句，
 * 把「任务正在创建中」说成「请求不合法」，用户读到的是与事实不符的失败提示。
 * detail 不是键（英文内部说明）时仍退回通用主句，不把开发话术印到界面上。
 */
function localGuardText(error: CalibrationErrorInfo | null): string {
  const detail = error?.detail ?? ''
  return isI18nKey(detail) ? t(detail) : errorLine(error)
}

/**
 * 把 job.error（daemon 的 code + message）包成错误对象：
 * 主句用固定的中文说明，原文（code · message）照旧显示 —— 失败原因不能被翻译掉。
 */
function jobErrorInfo(job: CalibrationJob | null): CalibrationErrorInfo | null {
  if (job === null || job.error === null) return null
  return {
    category: 'server',
    status: 500,
    code: job.error.code,
    i18nKey: 'calibV3.jobFailedMain',
    detail: job.error.message,
    retryable: false
  }
}

async function startMeasure(): Promise<void> {
  localMeasureError.value = null
  // T452：输入校验统一交给 store（startMeasurement 会在任何守卫之前清掉旧 jobError）；
  // 服务端/网络失败由 state.measure.jobError 经统一 CalibV3ErrorText 显示「主句 + code · message」，
  // 这里只在 store 没记录 jobError（本地守卫错误）时兜底，绝不重复显示第二份本地主句。
  const result = await calibV3Controller.startMeasurement()
  if (result.ok) {
    ElMessage.success(t('calibV3.step1.job') + ' ' + result.value.job_id)
    return
  }
  if (state.measure.jobError === null) localMeasureError.value = localGuardText(result.error)
}

async function cancelMeasure(): Promise<void> {
  localMeasureError.value = null
  const result = await calibV3Controller.cancelMeasurement()
  if (!result.ok && state.measure.jobError === null) localMeasureError.value = localGuardText(result.error)
}

function clearMeasure(): void {
  localMeasureError.value = null
  calibV3Controller.clearMeasurement()
}

function addQueuedPosition(): void {
  localMeasureError.value = null
  const result = calibV3Controller.addMeasurementPosition()
  if (!result.ok) localMeasureError.value = localGuardText(result.error)
}

function removeQueuedPosition(index: number): void {
  localMeasureError.value = null
  const result = calibV3Controller.removeMeasurementPosition(index)
  if (!result.ok) localMeasureError.value = localGuardText(result.error)
}

/** T452：改测量草稿（通道/授权/目标声压/电平/采样率/探针）后，上一轮创建失败的旧提示不能粘着；
 *  非活动 job 时连 store.jobError 一起清；活动 job 仍轮询时保留其错误（取消失败仍关乎正在跑的 job）。 */
watch(
  () => [
    state.audible,
    state.project,
    state.channelsText,
    state.levelText,
    state.sampleRate,
    state.targetSplEnabled,
    state.targetSplText,
    state.subBandEnabled,
    Object.values(state.channelLevelsText).join('|'),
    state.probeSecondsText,
    state.probeRepeatsText,
    state.positionIdText,
    state.positionLabelText,
    state.positionRole,
    state.positionWeightText
  ],
  () => {
    localMeasureError.value = null
    if (!measureActive.value) calibV3Controller.clearMeasureError()
  }
)

/**
 * 电平草稿保持**字符串**：中间态（"-"、""）原样留在输入框，解析交给 buildMeasureRequest。
 *
 * 为什么输入框是 type="text" 而不是 type="number"：Vue 3 的 vModelText 对 type=number 会
 * looseToNumber，模型里变成 number；而 parseLevelText(text: string) 直接 .trim() →
 * 用户一填电平就抛 "text.trim is not a function"，Vue 渲染函数整棵树报错、页面不再更新
 * （2026-12-13 验收 E2E 抓到；表现是「点开始测量没反应」）。
 */
function onLevelInput(event: Event): void {
  const target = event.target
  if (!(target instanceof HTMLInputElement)) return
  state.levelText = target.value
}

function onSampleRateChange(event: Event): void {
  const value = (event.target as HTMLSelectElement).value
  state.sampleRate = value === '' ? null : Number(value)
}

/* ------------------------------------ 第 1 步新控件（T377：目标声压/带限/逐通道） */

/** 电平（dBFS）当前归谁管：手填 / 由目标声压配平 / 由逐通道电平决定。 */
const levelMode = computed(() =>
  levelFieldMode({ targetSplEnabled: state.targetSplEnabled, channelLevels: state.channelLevelsText })
)

/** 本次测量涉及的通道（逐通道电平表按它出行；空 = 还没填通道）。 */
const measuredChannels = computed<number[]>(() => parseChannelsText(state.channelsText).channels ?? [])

/** 「低音炮用低频扫频」到底会不会生效、落到哪些通道（勾了才显示）。 */
const subBandNote = computed(() => {
  const note = subBandNoteKey({
    enabled: state.subBandEnabled,
    subChannels: subChannels.value,
    channelsText: state.channelsText
  })
  return note === null ? null : t(note.key, note.params ?? {})
})

/**
 * 「先填通道」类原因（闭环/带限/逐通道电平都需要通道）：
 * T380 起闭环与低音炮带限**默认开**，而通道框默认是空的 —— 这时按钮本来就该禁用
 * （后台不接受没有通道的闭环），但用户一格都还没填就先红一行错误没有意义，也会把
 * 「开始测量」挤出手机首屏。所以通道框还空着时不出错，改用下面的 targetHint 一句说明。
 */
const NEEDS_CHANNELS_KEYS = [
  'calibV3.step1.targetNeedsChannels',
  'calibV3.step1.bandNeedsChannels',
  'calibV3.step1.levelNeedsChannels'
]

/** 第 1 步新控件的本地校验（表单已禁用按钮，这里给一句人话说明为什么）。 */
const measureInputError = computed<string | null>(() => {
  const check = measureCheck.value
  if (check.ok) return null
  // 可闻授权有单独一行提示，不重复。
  if (check.reasonKey === 'calibV3.step1.audibleRequired') return null
  if (state.channelsText.trim().length === 0 && NEEDS_CHANNELS_KEYS.includes(check.reasonKey)) return null
  return t(check.reasonKey)
})

/**
 * 目标声压 / 逐通道电平 / 探针都是**草稿字符串**：中间态原样留在输入框里，解析交给
 * buildMeasureRequest（同 2026-12-13 那批缺陷：受控输入框把中间态改回去，用户键的字被吃掉）。
 */
function onTargetSplInput(event: Event): void {
  const target = event.target
  if (!(target instanceof HTMLInputElement)) return
  state.targetSplText = target.value
}

function channelLevelDraft(channel: number): string {
  return state.channelLevelsText[String(channel)] ?? ''
}

function onChannelLevelInput(channel: number, event: Event): void {
  const target = event.target
  if (!(target instanceof HTMLInputElement)) return
  state.channelLevelsText[String(channel)] = target.value
}

function onProbeSecondsInput(event: Event): void {
  const target = event.target
  if (!(target instanceof HTMLInputElement)) return
  state.probeSecondsText = target.value
}

function onProbeRepeatsInput(event: Event): void {
  const target = event.target
  if (!(target instanceof HTMLInputElement)) return
  state.probeRepeatsText = target.value
}


/* ------------------------------------------------------------ 第 2 步曲线 */

const groups = computed(() => state.groups?.groups ?? [])
const groupsAvailable = computed(() => state.groups !== null && state.groups.source !== 'unavailable' && groups.value.length > 0)
const groupReasons = computed(() => Object.entries(state.groups?.reasons ?? {}))
const curveReasons = computed(() => Object.entries(state.curves?.reasons ?? {}))
const curveList = computed(() => state.curves?.curves ?? [])
const selectedDetail = computed(() => state.curve.detail)
const detailReasons = computed(() => Object.entries(state.curve.detail?.reasons ?? {}))
const savingVersion = computed(() => draftIsVersionOfCurrent(state.curve))
const draftSuperseded = computed(() => draftIsSupersededVersion(state.curve))

function groupOptionLabel(group: { id: string; roles: string[]; channels: number[] }): string {
  const roles = group.roles.length > 0 ? group.roles.join('/') : t('calibV3.unknown')
  const channels = group.channels.length > 0 ? group.channels.join(',') : t('calibV3.step1.pointUnavailable')
  return group.id + ' · ' + roles + ' · ' + channels
}

function onGroupChange(event: Event): void {
  calibV3Controller.selectGroup((event.target as HTMLSelectElement).value)
}

function onPoints(points: CalibV3CurvePoint[]): void {
  state.curve.points = points
}

function shortId(id: string | null): string {
  return id === null ? '—' : id.slice(0, 12)
}

function dateText(value: string | null): string {
  return value === null ? '—' : value.replace('T', ' ').slice(0, 16)
}

async function refreshSavedPositions(): Promise<void> {
  await calibV3Controller.loadSavedPositions()
}

async function refreshGroupsAndCurves(): Promise<void> {
  await Promise.all([loadCalibV3Page(), calibV3Controller.loadSavedPositions()])
}

async function loadCurve(id: string): Promise<void> {
  const result = await calibV3Controller.loadCurve(id)
  if (result.ok) {
    // T448：读回的 maxBoostDb 可能与当前模型相同（例如都是默认 6），watcher 不会触发；
    // 必须按回执显式回填字面草稿并清掉本地校验错误，否则上次非法输入/错误提示会粘在新草稿上。
    adoptMaxBoostText(result.value.max_boost_db)
    ElMessage.success(t('calibV3.step2.loaded', { id: shortId(result.value.id) }))
  }
}

/** T444：勾选/取消「显示被取代版本」时带 include_superseded=true/false 重读列表。 */
function onIncludeSupersededChange(event: Event): void {
  const checked = (event.target as HTMLInputElement).checked
  void calibV3Controller.setCurveListIncludeSuperseded(checked)
}

/**
 * 最大提升（dB）的字面草稿与校验（2026-12-13 输入类缺陷清扫）。
 *
 * 旧实现 `v-model.number="state.curve.maxBoostDb"`：清空输入框时模型变成空串，
 * buildCurveWriteRequest 里的 clamp(roundDb('')) → NaN → 0，于是**静默按 0 dB 保存**；
 * 超上限（例如 25）也被静默夹成 18。现在中间态只留在文本里，非法/越界都显式报错并拦住保存。
 */
const maxBoostText = ref(formatNumericText(state.curve.maxBoostDb, 2))
/** 页面级错误（本地校验失败，没有 daemon code）。 */
const curveLocalError = ref<string | null>(null)

const maxBoostProblem = computed<string | null>(() => {
  const draft = readMaxBoostDraft(maxBoostText.value)
  if (draft.notice === 'invalid') return t('calibV3.step2.maxBoostInvalid')
  if (draft.notice === 'out_of_range') {
    return t('calibV3.step2.maxBoostOutOfRange', {
      raw: formatNumericText(draft.raw, 2),
      min: '0',
      max: String(MAX_BOOST_LIMIT_DB)
    })
  }
  return null
})

function onMaxBoostInput(event: Event): void {
  const target = event.target
  if (!(target instanceof HTMLInputElement)) return
  const text = target.value
  maxBoostText.value = text
  curveLocalError.value = null
  // 规则见 lib/controlDrafts.ts：越界不夹取、空不猜默认值，只有合法数字才写进曲线草稿。
  const draft = readMaxBoostDraft(text)
  if (draft.commit !== undefined) state.curve.maxBoostDb = draft.commit
}

/** T448：模型侧换草稿（新建/读取/删除后重置）时，字面草稿与本地错误一起按新模型对齐。 */
function adoptMaxBoostText(value: number): void {
  maxBoostText.value = formatNumericText(value, 2)
  curveLocalError.value = null
}

/** 读回曲线 / 新建曲线会改模型：文本跟着模型走（用户没在打字时才可能发生）。 */
watch(
  () => state.curve.maxBoostDb,
  (value) => {
    const parsed = readNumericDraft(maxBoostText.value).value
    if (parsed !== value) {
      maxBoostText.value = formatNumericText(value, 2)
      curveLocalError.value = null
    }
  }
)

async function saveCurve(): Promise<void> {
  curveLocalError.value = null
  if (maxBoostProblem.value !== null) {
    curveLocalError.value = maxBoostProblem.value
    ElMessage.error(maxBoostProblem.value)
    return
  }
  const result = await calibV3Controller.saveCurve()
  if (result.ok) {
    ElMessage.success(t('calibV3.step2.saved', { id: shortId(result.value.id), count: result.value.point_count }))
    return
  }
  if (state.curve.rejection === null) ElMessage.error(errorLine(state.curve.error))
}

async function deleteCurve(): Promise<void> {
  const id = state.curve.selectedId
  const result = await calibV3Controller.deleteCurve()
  if (result.ok) {
    // store.deleteCurve() 内部已 newCurve()；若模型值恰好未变，watcher 不会触发，这里显式复位。
    adoptMaxBoostText(DEFAULT_MAX_BOOST_DB)
    ElMessage.success(t('calibV3.step2.deleted', { id: shortId(id) }))
    return
  }
  if (state.curve.error !== null) ElMessage.error(errorLine(state.curve.error))
}

function newCurve(): void {
  calibV3Controller.newCurve()
  // T448：newCurve() 把模型设回默认 6 dB；若此前模型也是 6（非法输入 25 不会提交模型），
  // watcher 不会触发，字面文本会停在 25、inline 错误停着不走 —— 这里显式复位字面草稿并清错。
  adoptMaxBoostText(DEFAULT_MAX_BOOST_DB)
}

function resetFlat(): void {
  calibV3Controller.resetToFlat()
}

/* ------------------------------------------------------- 第 3 步求解 */

/** 本地输入校验错误（没有发出请求，所以没有后端 code）。 */
const solveLocalError = ref<string | null>(null)

function clearSolveFeedback(): void {
  solveLocalError.value = null
}

const solveCheck = computed(() =>
  buildSolveRequest({
    group: state.solve.group,
    curveId: state.solve.curveId,
    project: state.project,
    totalLatencyBudgetText: state.solve.totalLatencyBudgetText
  })
)
const solveGroupOptions = computed(() => groups.value)
const solveCurveOptions = computed(() => solveCurvesForGroup(state.curves?.curves ?? [], state.solve.group))
const solveSummary = computed(() => state.solve.summary)
const solveSolution = computed(() => state.solve.solution)
const solvePlanBytes = computed<number | null>(() => state.solve.solution?.plan.bytes ?? null)
const solveApplied = computed(() => solveIsApplied(state.solve))
const solveLiveStatus = (): boolean => {
  const status = state.solve.job?.status
  // T457：只有 running/creating 阶段里的 queued/running job 才算活；轮询因致命读取错误停掉后
  // phase=failed，旧 detail 的 running 只是陈旧快照，不能再锁住「求解」或让取消按钮去取消一个不存在的 job。
  return (status === 'queued' || status === 'running') && (state.solve.phase === 'running' || state.solve.phase === 'creating')
}
const solveActive = computed(() => state.solve.polling || state.solve.starting || solveLiveStatus())
/** 取消按钮只在"真的有一个可取消的 job"时出现（creating 阶段还没有 id）。 */
const solveCancellable = computed(() => state.solve.polling || solveLiveStatus())
const canSolve = computed(
  () =>
    groupsAvailable.value &&
    solveCurveOptions.value.length > 0 &&
    solveCheck.value.ok &&
    !solveActive.value &&
    !state.solve.cancelling
)

const solveStatusLabel = computed(() => {
  const status = state.solve.job?.status ?? null
  if (status === null) return state.solve.polling ? t('calibV3.jobStatus.queued') : t('calibV3.notReported')
  return t('calibV3.jobStatus.' + status)
})

const solveProgressPercent = computed<number | null>(() => {
  const progress = state.solve.job?.progress ?? null
  if (progress === null || !Number.isFinite(progress)) return null
  return Math.round(Math.min(Math.max(progress, 0), 1) * 100)
})

const solveSteps = computed(() => state.solve.job?.steps ?? [])
const solveSolutionErrorLine = computed(() => errorLine(state.solve.solutionError))

function solveGroupLabel(group: { id: string; roles: string[]; channels: number[] }): string {
  return groupOptionLabel(group)
}

function solveCurveLabel(curve: { id: string; name: string | null; point_count: number; updated_at: string }): string {
  const name = curve.name === null || curve.name.length === 0 ? shortId(curve.id) : curve.name
  return t('calibV3.step3.curveOption', { name, points: curve.point_count, updated: dateText(curve.updated_at) })
}

function onSolveGroupChange(event: Event): void {
  // T450：换组/换曲线是换了一次求解草稿，上一次的本地/服务端失败提示不能粘在新选择上。
  clearSolveFeedback()
  calibV3Controller.setSolveGroup((event.target as HTMLSelectElement).value)
}

function onSolveCurveChange(event: Event): void {
  clearSolveFeedback()
  calibV3Controller.setSolveCurve((event.target as HTMLSelectElement).value)
}

function onSolveBudgetInput(event: Event): void {
  clearSolveFeedback()
  calibV3Controller.setSolveBudgetText((event.target as HTMLInputElement).value)
}

// store 自动同步选择（例如从第 2 步新建/读取曲线回来）或换工程时也清掉旧错误。
watch([() => state.solve.group, () => state.solve.curveId, () => state.project], () => {
  clearSolveFeedback()
})
watch(() => state.solve.totalLatencyBudgetText, () => {
  clearSolveFeedback()
})

function admissionText(accepted: boolean | null): string {
  if (accepted === null) return t('calibV3.notReported')
  return accepted ? t('calibV3.step3.admissionAccepted') : t('calibV3.step3.admissionRejected')
}

function channelsText(channels: readonly number[] | null): string {
  if (channels === null || channels.length === 0) return t('calibV3.notReported')
  return channels.join(',')
}

function fitWarningsText(): string {
  const summary = solveSummary.value
  if (summary === null) return t('calibV3.notReported')
  return String(summary.fit_warnings)
}

async function startSolve(): Promise<void> {
  clearSolveFeedback()
  const check = solveCheck.value
  if (!check.ok) {
    solveLocalError.value = t(check.reasonKey)
    return
  }
  const attemptSelection = JSON.stringify([state.project, state.solve.group, state.solve.curveId])
  const result = await calibV3Controller.startSolve()
  if (result.ok) {
    ElMessage.success(t('calibV3.jobCard.job') + ' ' + result.value.job_id)
    return
  }
  // 请求在途时用户已换了选择：旧响应的错误不属于当前草稿，直接丢弃（watch 已清过）。
  if (JSON.stringify([state.project, state.solve.group, state.solve.curveId]) !== attemptSelection) return
  const detail = result.error.detail ?? ''
  if (detail.startsWith('calibV3.')) {
    solveLocalError.value = t(detail)
  } else if (state.solve.jobError === null) {
    // T450：服务端/网络失败已由 store 写入 jobError，并由页面统一 CalibV3ErrorText 显示主句 + code·message 原文；
    // 这里原来又写一条只有主句的 solveLocalError，导致同一失败显示两遍。只有 store 没记录错误（本地早退）才由本地兜底。
    solveLocalError.value = errorLine(result.error)
  }
}

async function cancelSolve(): Promise<void> {
  const result = await calibV3Controller.cancelSolve()
  if (!result.ok) {
    const detail = result.error.detail ?? ''
    if (detail.startsWith('calibV3.')) solveLocalError.value = t(detail)
    else if (state.solve.jobError === null) solveLocalError.value = errorLine(result.error)
  }
}

function clearSolve(): void {
  clearSolveFeedback()
  calibV3Controller.clearSolve()
}

/* ------------------------------------------------------- 第 4 步应用 */

const applyReceipt = computed(() => state.solve.applyReceipt)
const mergedReceipt = computed(() => state.solve.mergedReceipt)
const applyFailure = computed(() => state.solve.applyFailure)
const applyFailureMode = computed(() => state.solve.applyFailureMode)
const applyErrorPersisted = computed(() => state.solve.applyErrorPersisted)
const hasApplicablePlan = computed(() => solveHasApplicablePlan(state.solve))
const canApply = computed(
  () =>
    hasApplicablePlan.value &&
    !solveApplied.value &&
    !state.solve.applying &&
    !state.solve.rollingBack &&
    solveSummary.value !== null
)
/** raw apply（高级/排障）：只按 daemon 的 raw apply 事实判重；合并应用成功不挡排障入口。 */
const rawAlreadyApplied = computed(
  () => state.solve.job?.apply_state === 'applied' || state.solve.summary?.applied === true
)
const canApplyRaw = computed(
  () =>
    hasApplicablePlan.value &&
    !rawAlreadyApplied.value &&
    !state.solve.applying &&
    !state.solve.rollingBack
)

/** 稳定错误码 → 可读主句（daemon 的 code/message/details 仍原样在下方展示）。 */
const applyErrorText = computed<string | null>(() => {
  const key = applyErrorTextKey(applyFailure.value?.code)
  return key === null ? null : t(key)
})
const applyRetryHint = computed<string | null>(() => {
  const key = applyRetryHintKey(applyFailure.value?.code)
  return key === null ? null : t(key)
})
const applyPersistedErrorText = computed<string | null>(() => {
  const key = applyErrorTextKey(applyErrorPersisted.value?.code)
  return key === null ? null : t(key)
})

/* -------- 合并回执映射（纯函数在 components/calibration/calibV3Apply.ts） -------- */

const mergedModalBandsValue = computed<number | null>(() =>
  mergedReceipt.value === null ? null : mergedModalBands(mergedReceipt.value)
)
const mergedModalLanesText = computed(
  () => formatChannelList(mergedReceipt.value?.applied.modal_eq?.lanes ?? []) ?? t('calibV3.notReported')
)
const mergedCalibrationLanesText = computed(
  () => formatCalibrationLanes(mergedReceipt.value?.applied.calibration?.lanes ?? []) ?? t('calibV3.notReported')
)
const mergedArtifactShaText = computed(
  () => (mergedReceipt.value === null ? null : mergedArtifactSha(mergedReceipt.value)) ?? t('calibV3.notReported')
)
const mergedSolutionShaText = computed(
  () => (mergedReceipt.value === null ? null : mergedSolutionSha(mergedReceipt.value)) ?? t('calibV3.notReported')
)
const mergedApplyAtText = computed(
  () => formatApplyAt(mergedReceipt.value?.applied.apply_at ?? null) ?? t('calibV3.notReported')
)

function mergedRoutingValue(key: 'cells' | 'connected_cells' | 'folds_expected'): string {
  const routing = mergedReceipt.value?.model_routing ?? null
  if (routing === null) return t('calibV3.notReported')
  const value = routing[key]
  return value === null ? t('calibV3.notReported') : String(value)
}

function mergedVersionText(value: number | null | undefined): string {
  return value === null || value === undefined ? t('calibV3.notReported') : String(value)
}

function mergedYesNo(value: boolean | null | undefined): string {
  if (value === null || value === undefined) return t('calibV3.notReported')
  return value ? t('calibV3.step4.mergedYes') : t('calibV3.step4.mergedNo')
}

/** apply 失败 details 的键值对（原样，不翻译、不挑字段：期望/实际 sha256 也在里面）。 */
const applyFailureDetails = computed<Array<[string, string]>>(() => {
  const details = applyFailure.value?.details ?? null
  if (details === null) return []
  return Object.entries(details).map(([key, value]) => [key, detailValueText(value)])
})

function detailValueText(value: unknown): string {
  if (typeof value === 'string') return value
  if (value === null) return 'null'
  if (typeof value === 'number' || typeof value === 'boolean') return String(value)
  try {
    return JSON.stringify(value)
  } catch {
    return String(value)
  }
}

const applyMismatch = computed(() => applyFailure.value?.code === E_SOLVE_PLAN_MISMATCH)
const applyAlreadyApplied = computed(() => applyFailure.value?.code === APPLY_ALREADY_APPLIED)
const applyErrorPersistedMismatch = computed(
  () => applyErrorPersisted.value?.code === E_SOLVE_PLAN_MISMATCH
)

/* ------------------------------------------------ 第 4 步：回滚（应用后退回） */

const rollbackReceipt = computed(() => state.solve.rollbackReceipt)
const rollbackFailure = computed(() => state.solve.rollbackFailure)
const canRollback = computed(
  () => solveApplied.value && !state.solve.rollingBack && !state.solve.applying
)
/** rollback 失败 details 的键值对（原样，不挑字段）。 */
const rollbackFailureDetails = computed<Array<[string, string]>>(() => {
  const details = rollbackFailure.value?.details ?? null
  if (details === null) return []
  return Object.entries(details).map(([key, value]) => [key, detailValueText(value)])
})

async function runRollback(): Promise<void> {
  const result = await calibV3Controller.rollbackSolve()
  if (result.ok) {
    ElMessage.success(t('calibV3.step4.rollbackDone'))
    return
  }
  if (rollbackFailure.value === null) ElMessage.error(errorLine(result.error))
}

const appliedAtText = computed(() => {
  const fromReceipt = applyReceipt.value?.applied_at ?? null
  const fromState = state.solve.appliedAt
  return fromReceipt ?? fromState ?? t('calibV3.notReported')
})

const appliedVersionText = computed(() => {
  const value = applyReceipt.value?.applied_version ?? state.solve.job?.apply?.applied_version ?? state.solve.job?.applied_version ?? null
  return value === null ? t('calibV3.notReported') : String(value)
})

const receiptStageText = computed(() => {
  const stage = applyReceipt.value?.stage ?? null
  if (stage === null) return t('calibV3.notReported')
  if (stage === 'merged') return t('calibV3.step4.receiptStageMerged')
  return stage === 'commit' ? t('calibV3.step4.receiptStageCommit') : t('calibV3.step4.receiptStageSingle')
})

/** 第 4 步主按钮：一步合并 apply（POST /api/model/calibration，保留路由/分频/低音管理）。 */
async function applyMergedSolve(): Promise<void> {
  const result = await calibV3Controller.applySolve()
  if (result.ok) {
    ElMessage.success(t('calibV3.step4.mergedAppliedDone'))
    return
  }
  if (applyFailure.value === null) ElMessage.error(errorLine(result.error))
}

/* ------------------------------------------------ 第 4 步：raw apply / 回滚 确认门（T401） */

/** raw apply 的确认门：单击只摆确认框（不写），用户确认后才执行一次。 */
const {
  prompt: rawConfirmRequest,
  running: rawConfirmRunning,
  ask: askRawConfirm,
  approve: approveRawConfirm,
  cancel: cancelRawConfirm
} = useConfirmGate<null>(async () => {
  await runRawApply()
})

/** 回滚的确认门：回滚会换方案/版本，确认后才执行一次。 */
const {
  prompt: rollbackConfirmRequest,
  running: rollbackConfirmRunning,
  ask: askRollbackConfirm,
  approve: approveRollbackConfirm,
  cancel: cancelRollbackConfirm
} = useConfirmGate<null>(async () => {
  await runRollback()
})

function onRawApplyClick(): void {
  // 只摆确认框：绝不直接调用 controller.applyRawSolve()（raw 方案会覆盖设计路由）。
  askRawConfirm(applyRawConfirm(t), null)
}

function onRollbackClick(): void {
  askRollbackConfirm(applyRollbackConfirm(t), null)
}

async function runRawApply(): Promise<void> {
  const result = await calibV3Controller.applyRawSolve()
  if (result.ok) {
    ElMessage.success(t('calibV3.step4.rawApplied'))
    return
  }
  if (applyFailure.value === null) ElMessage.error(errorLine(result.error))
}

async function refreshSolve(): Promise<void> {
  const result = await calibV3Controller.refreshSolveJob()
  if (!result.ok) ElMessage.error(errorLine(result.error))
}

/* ------------------------------------------------ 第 4 步：三曲线对比 */

/** 面板里的「重新读取」：失败时弹出 daemon 原文（面板里同时保留 code/message）。 */
async function reloadCompare(): Promise<void> {
  const result = await calibV3Controller.loadCompare()
  // T458：已被更新选择取代的旧对比读取不弹错误（新请求的结果/错误由它自己落地）。
  if (!result.ok && result.error.code !== 'compare_superseded') ElMessage.error(errorLine(result.error))
}

/** 切换对比组：先清旧响应再读，绝不把上一个组的曲线留成"当前组"。 */
function onCompareGroupChange(groupId: string): void {
  calibV3Controller.setCompareGroup(groupId)
  void reloadCompare()
}

/* -------------------------------------------------------------- 生命周期 */

onMounted(() => {
  loadedProject = normalizeProject(state.project)
  void loadCalibV3Page()
  void calibV3Controller.loadSavedPositions()
})

onBeforeUnmount(() => {
  stopCalibV3Polling()
})

/** 模板里只读用：网格端点（提示「固定 17 点」时用）。 */
const gridLabel = computed(() => CURVE_GRID_HZ[0] + '…' + CURVE_GRID_HZ[CURVE_GRID_HZ.length - 1])
</script><template>
  <div class="calib-v3">
    <PageHeader title-key="calibV3.title" subtitle-key="calibV3.sub">
      <template #actions>
        <span class="k-own" :class="{ 'k-own--readonly': !measureActive }">
          {{ measureActive ? t('calibV3.header.running') : t('calibV3.header.idle') }}
        </span>
        <RefreshButton :busy="state.groupsPhase === 'loading' || state.curvesPhase === 'loading' || state.savedPositions.phase === 'loading'" @click="refreshGroupsAndCurves" />
      </template>
    </PageHeader>

    <nav class="c3-steps" role="list" :aria-label="t('calibV3.title')">
      <div v-for="item in steps" :key="item.step" class="c3-step-wrap" role="listitem">
        <button
          type="button"
          class="c3-step"
          :class="{ 'c3-step--current': item.current, 'c3-step--done': item.done }"
          :data-step="item.step"
          :aria-current="item.current ? 'step' : undefined"
          @click="go(item.step)"
        >
          <span class="c3-step__n">{{ item.step }}</span>
          <span class="c3-step__t">{{ item.label }}</span>
        </button>
      </div>
    </nav>

    <!-- 第 1 步：测量（只录） -->
    <section v-if="state.step === 1" class="k-card c3-panel">
      <h3>{{ t('calibV3.step1.title') }}</h3>

      <div class="c3-warn" role="alert">
        <strong>{{ t('calibV3.step1.safetyTitle') }}</strong>
        <p>{{ t('calibV3.step1.safetyBody') }}</p>
      </div>

      <div class="c3-fields">
        <label class="c3-field">
          <span>{{ t('calibV3.step1.project') }}</span>
          <input
            v-model="state.project"
            class="c3-project"
            type="text"
            maxlength="64"
            autocomplete="off"
            spellcheck="false"
            @change="onProjectChange"
          />
        </label>
        <label class="c3-field">
          <span>{{ t('calibV3.step1.point') }}</span>
          <input class="c3-point" type="text" :value="t('calibV3.step1.pointUnavailable')" readonly disabled />
        </label>
        <label class="c3-field">
          <span>{{ t('calibV3.step1.channels') }}</span>
          <input v-model="state.channelsText" class="c3-channels" type="text" inputmode="numeric" placeholder="0,1,2" autocomplete="off" />
        </label>
        <div class="c3-field c3-field--target">
          <span>{{ t('calibV3.step1.targetTitle') }}</span>
          <div class="c3-target">
            <label class="c3-check c3-target-check">
              <input
                v-model="state.targetSplEnabled"
                class="c3-target-toggle"
                type="checkbox"
                :aria-label="t('calibV3.step1.targetToggle')"
              />
              <span>{{ t('calibV3.step1.targetToggleShort') }}</span>
            </label>
            <input
              class="c3-target-spl"
              type="text"
              inputmode="decimal"
              autocomplete="off"
              :value="state.targetSplText"
              :disabled="!state.targetSplEnabled"
              @input="onTargetSplInput"
            />
          </div>
        </div>
        <label class="c3-field">
          <span>{{ t('calibV3.step1.level') }}</span>
          <!-- text + inputmode, NOT type=number: Vue casts the model to number and .trim() throws (see onLevelInput). -->
          <input
            class="c3-level"
            type="text"
            inputmode="decimal"
            autocomplete="off"
            :value="state.levelText"
            :disabled="levelMode !== 'manual'"
            @input="onLevelInput"
          />
          <!-- T380: with the closed loop on by default this note is always rendered, and on a
               phone it pushes the "start measurement" button out of the first screen (the hard
               acceptance-v2 [accept-calib-mobile] criterion), so it is hidden on narrow screens
               and kept on wide ones; the phone-equivalent note lives in targetHint below. -->
          <span v-if="levelMode === 'target'" class="k-small k-dim c3-level-note">{{ t('calibV3.step1.levelAutoByTarget') }}</span>
          <span v-else-if="levelMode === 'channelLevels'" class="k-small k-dim">{{ t('calibV3.step1.levelAutoByChannels') }}</span>
        </label>
        <label class="c3-field">
          <span>{{ t('calibV3.step1.sampleRate') }}</span>
          <select class="c3-rate" :value="state.sampleRate === null ? '' : String(state.sampleRate)" @change="onSampleRateChange">
            <option value="">{{ t('calibV3.step1.sampleRateTool') }}</option>
            <option v-for="rate in sampleRateOptions" :key="rate" :value="String(rate)">{{ rate }} Hz</option>
          </select>
        </label>
      </div>
      <p class="k-small k-dim c3-target-hint">{{ t('calibV3.step1.targetHint') }}</p>
      <p v-if="!projectValid" class="c3-error" role="alert">{{ t('calibV3.step1.projectInvalid') }}</p>

      <p v-if="measureInputError" class="c3-error" role="alert">{{ measureInputError }}</p>

      <div class="k-row actions c3-measure-actions">
        <label class="c3-check">
          <input v-model="state.audible" class="c3-audible" type="checkbox" />
          <span>{{ t('calibV3.step1.audibleLabel') }}</span>
        </label>
        <button class="k-btn primary c3-start" type="button" :disabled="!canStartMeasure" @click="startMeasure">
          {{ state.measure.starting ? t('calibV3.step1.starting') : t('calibV3.step1.start') }}
        </button>
        <button v-if="measureActive" class="k-btn danger c3-cancel" type="button" :disabled="state.measure.cancelling" @click="cancelMeasure">
          {{ state.measure.cancelling ? t('calibV3.step1.cancelling') : t('calibV3.step1.cancel') }}
        </button>
        <span class="k-spacer" />
        <button v-if="state.measure.phase !== 'idle'" class="k-btn ghost c3-clear" type="button" @click="clearMeasure">
          {{ t('calibV3.step1.clear') }}
        </button>
      </div>
      <p v-if="!state.audible" class="k-small warn">{{ t('calibV3.step1.audibleRequired') }}</p>

      <!-- 说明收进折叠区：手机上「开始测量」必须在首屏内（移动端要短），细节按需展开。 -->
      <details class="c3-more">
        <summary>{{ t('calibV3.step1.more') }}</summary>
        <p class="k-small k-dim">{{ t('calibV3.step1.hint') }}</p>
        <p class="k-small k-dim">{{ t('calibV3.step1.projectHint') }}</p>
        <p class="k-small k-dim">{{ t('calibV3.step1.channelsHint') }} {{ t('calibV3.step1.levelHint') }}</p>
        <p class="k-small k-dim">{{ t('calibV3.step1.pointUnavailableWhy') }}</p>
      </details>

      <!-- 可选/高级：默认折叠，避免把手机上的「开始测量」挤出首屏或撑高页面。 -->
      <details class="c3-more c3-position-details" data-testid="measure-position-more">
        <summary>{{ t('calibV3.step1.positionMore') }}</summary>
        <div class="c3-position">
          <h4>{{ t('calibV3.step1.positionTitle') }}</h4>
          <p class="k-small k-dim">{{ t('calibV3.step1.positionHint') }}</p>
          <div class="c3-fields">
            <label class="c3-field">
              <span>{{ t('calibV3.step1.positionId') }}</span>
              <input
                v-model="state.positionIdText"
                class="c3-position-id"
                type="text"
                maxlength="64"
                autocomplete="off"
                spellcheck="false"
              />
            </label>
            <label class="c3-field">
              <span>{{ t('calibV3.step1.positionLabel') }}</span>
              <input
                v-model="state.positionLabelText"
                class="c3-position-label"
                type="text"
                maxlength="128"
                autocomplete="off"
              />
            </label>
            <label class="c3-field">
              <span>{{ t('calibV3.step1.positionRole') }}</span>
              <select v-model="state.positionRole" class="c3-position-role">
                <option value="design">{{ t('calibV3.step1.positionRoleDesign') }}</option>
                <option value="validation">{{ t('calibV3.step1.positionRoleValidation') }}</option>
              </select>
            </label>
            <label class="c3-field">
              <span>{{ t('calibV3.step1.positionWeight') }}</span>
              <input
                v-model="state.positionWeightText"
                class="c3-position-weight"
                type="text"
                inputmode="decimal"
                autocomplete="off"
              />
            </label>
          </div>
          <div class="c3-position-queue" data-testid="measure-position-queue">
            <div class="k-between">
              <div>
                <h5>{{ t('calibV3.step1.queueTitle') }}</h5>
                <p class="k-small k-dim">{{ t('calibV3.step1.queueHint') }}</p>
              </div>
              <button
                class="k-btn ghost c3-queue-add"
                data-testid="measure-position-queue-add"
                type="button"
                :disabled="queueLocked"
                @click="addQueuedPosition"
              >
                {{ t('calibV3.step1.queueAdd') }}
              </button>
            </div>
            <p v-if="state.measure.positionQueue.length === 0" class="k-small k-dim" data-testid="measure-position-queue-empty">
              {{ t('calibV3.step1.queueEmpty') }}
            </p>
            <ol v-else class="c3-position-queue-list">
              <li
                v-for="(item, index) in state.measure.positionQueue"
                :key="`${item.position_id}-${index}`"
                class="c3-position-queue-item"
                data-testid="measure-position-queue-item"
              >
                <span class="k-mono">{{ item.position_id }}</span>
                <span v-if="item.position_label"> · {{ item.position_label }}</span>
                <span> · {{ t(item.position_role === 'validation' ? 'calibV3.step1.positionRoleValidation' : 'calibV3.step1.positionRoleDesign') }}</span>
                <span v-if="item.position_weight !== undefined"> · {{ t('calibV3.step1.queueWeight', { weight: item.position_weight }) }}</span>
                <button
                  class="k-btn ghost c3-queue-remove"
                  data-testid="measure-position-queue-remove"
                  type="button"
                  :disabled="queueLocked"
                  @click="removeQueuedPosition(index)"
                >
                  {{ t('calibV3.step1.queueRemove') }}
                </button>
              </li>
            </ol>
            <template v-if="state.measure.positionQueue.length > 0">
              <p
                v-if="state.measure.queueStatus === 'running' && queueCurrent"
                class="k-small c3-position-queue-status"
                data-testid="measure-position-queue-status"
                role="status"
              >
                {{ t('calibV3.step1.queueProgress', { current: state.measure.queueIndex + 1, total: state.measure.positionQueue.length, id: queueCurrent.position_id }) }}
              </p>
              <p v-else-if="state.measure.queueStatus === 'succeeded'" class="k-small c3-position-queue-status" data-testid="measure-position-queue-status" role="status">
                {{ t('calibV3.step1.queueAllSucceeded', { total: state.measure.positionQueue.length }) }}
              </p>
              <p v-else-if="state.measure.queueStatus === 'failed'" class="k-small warn c3-position-queue-status" data-testid="measure-position-queue-status" role="status">
                {{ t('calibV3.step1.queueFailed', { current: state.measure.queueIndex + 1, total: state.measure.positionQueue.length, id: queueCurrent?.position_id ?? '' }) }}
              </p>
              <p v-else-if="state.measure.queueStatus === 'cancelled'" class="k-small warn c3-position-queue-status" data-testid="measure-position-queue-status" role="status">
                {{ t('calibV3.step1.queueCancelled', { current: state.measure.queueIndex + 1, total: state.measure.positionQueue.length, id: queueCurrent?.position_id ?? '' }) }}
              </p>
              <p v-if="queueRemaining.length > 0" class="k-small k-dim" data-testid="measure-position-queue-remaining">
                {{ t('calibV3.step1.queueRemaining', { count: queueRemaining.length, ids: queueRemainingText }) }}
              </p>
            </template>
          </div>
        </div>
      </details>

      <!-- 高级（折叠）：逐通道电平 + 探针。手机首屏只留「开始测量」，细节按需展开。 -->
      <details class="c3-more c3-advanced" data-testid="measure-advanced">
        <summary>{{ t('calibV3.step1.advanced') }}</summary>
        <p class="k-small k-dim">{{ t('calibV3.step1.advancedHint') }}</p>
        <label class="c3-check c3-subband">
          <input v-model="state.subBandEnabled" class="c3-subband-toggle" type="checkbox" />
          <span>{{ t('calibV3.step1.subBandLabel') }}</span>
        </label>
        <p v-if="subBandNote !== null" class="k-small k-dim">{{ subBandNote }}</p>
        <p class="k-small k-dim">{{ t('calibV3.step1.channelLevelsHint') }}</p>
        <p v-if="levelMode === 'channelLevels'" class="k-small k-dim">{{ t('calibV3.step1.channelLevelsIgnored') }}</p>
        <p v-if="measuredChannels.length === 0" class="k-small k-dim">{{ t('calibV3.step1.channelLevelsNeedsChannels') }}</p>
        <div v-else class="c3-levels">
          <div class="c3-facts__t">{{ t('calibV3.step1.channelLevelsTitle') }}</div>
          <div class="k-scroll-x">
            <table class="k-table c3-levels__table">
              <thead>
                <tr>
                  <th>{{ t('calibV3.step1.channelLevelsColChannel') }}</th>
                  <th>{{ t('calibV3.step1.channelLevelsColLevel') }}</th>
                </tr>
              </thead>
              <tbody>
                <tr v-for="channel in measuredChannels" :key="channel">
                  <td class="k-mono">{{ channel }}</td>
                  <td>
                    <input
                      class="c3-level-row"
                      :data-channel="channel"
                      type="text"
                      inputmode="decimal"
                      autocomplete="off"
                      :value="channelLevelDraft(channel)"
                      @input="onChannelLevelInput(channel, $event)"
                    />
                  </td>
                </tr>
              </tbody>
            </table>
          </div>
        </div>
        <div class="c3-fields c3-probe">
          <label class="c3-field">
            <span>{{ t('calibV3.step1.probeSeconds') }}</span>
            <input
              class="c3-probe-seconds"
              type="text"
              inputmode="decimal"
              autocomplete="off"
              :value="state.probeSecondsText"
              @input="onProbeSecondsInput"
            />
          </label>
          <label class="c3-field">
            <span>{{ t('calibV3.step1.probeRepeats') }}</span>
            <input
              class="c3-probe-repeats"
              type="text"
              inputmode="numeric"
              autocomplete="off"
              :value="state.probeRepeatsText"
              @input="onProbeRepeatsInput"
            />
          </label>
        </div>
        <p class="k-small k-dim">{{ t('calibV3.step1.probeHint') }}</p>
      </details>

      <p v-if="localMeasureError" class="c3-error" role="alert">{{ localMeasureError }}</p>
      <div v-if="state.measure.jobError" class="c3-error" role="alert">
        <CalibV3ErrorText :error="state.measure.jobError" testid="measure-error" />
        <p v-if="state.measure.jobError.code === 'not_wired'" class="k-small">{{ t('calibV3.step1.notWiredHint') }}</p>
      </div>

      <div v-if="state.measure.job" class="c3-progress">
        <div class="c3-facts">
          <div>
            <div class="c3-facts__t">{{ t('calibV3.step1.job') }}</div>
            <div class="c3-facts__v k-mono">{{ state.measure.job.id }}</div>
          </div>
          <div>
            <div class="c3-facts__t">{{ t('calibV3.step1.jobStatusLabel') }}</div>
            <div class="c3-facts__v">{{ jobStatusLabel }}</div>
          </div>
          <div>
            <div class="c3-facts__t">{{ t('calibV3.step1.jobStep') }}</div>
            <div class="c3-facts__v k-mono">{{ state.measure.job.step ?? t('calibV3.notReported') }}</div>
          </div>
          <div>
            <div class="c3-facts__t">{{ t('calibV3.step1.progress') }}</div>
            <div class="c3-facts__v">
              <template v-if="progressPercent !== null">
                <span class="k-mono">{{ t('calibV3.step1.progressValue', { percent: progressPercent }) }}</span>
                <div
                  class="c3-bar"
                  role="progressbar"
                  :aria-valuemin="0"
                  :aria-valuemax="100"
                  :aria-valuenow="progressPercent"
                >
                  <span class="c3-bar__fill" :style="{ width: progressPercent + '%' }" />
                </div>
              </template>
              <span v-else class="k-small k-dim">{{ t('calibV3.step1.progressUnknown') }}</span>
            </div>
          </div>
        </div>

        <div class="c3-stages">
          <div class="c3-facts__t">{{ t('calibV3.step1.stepsTitle') }}</div>
          <ul v-if="measureSteps.length > 0" class="c3-stage-list">
            <li v-for="stage in measureSteps" :key="stage.name" class="c3-stage" :class="'c3-stage--' + stage.status">
              <span class="k-mono">{{ stage.name }}</span>
              <span class="c3-stage__status">{{ t('calibV3.stepStatus.' + stage.status) }}</span>
              <span v-if="stage.detail" class="k-small k-dim c3-stage__detail">{{ stage.detail }}</span>
            </li>
          </ul>
          <p v-else class="k-small k-dim">{{ t('calibV3.step1.stepsNone') }}</p>
        </div>

        <p v-if="state.measure.job !== null && state.measure.job.error !== null" class="c3-error" role="alert">
          <CalibV3ErrorText :error="jobErrorInfo(state.measure.job)" testid="measure-job-error" />
        </p>
        <p v-if="levelSearchFailureHint !== null" class="k-small k-dim">{{ levelSearchFailureHint }}</p>
        <p v-if="state.measure.phase === 'failed'" class="k-small k-dim">{{ t('calibV3.step1.failedHint') }}</p>

        <div class="c3-position-summary" data-testid="saved-measure-positions">
          <div class="k-between">
            <div class="c3-facts__t">{{ t('calibV3.step1.savedPositionsTitle') }}</div>
            <button type="button" class="k-btn ghost c3-saved-positions-refresh" :disabled="state.savedPositions.phase === 'loading'" @click="refreshSavedPositions">
              {{ t('calibV3.step1.savedPositionsRefresh') }}
            </button>
          </div>
          <p v-if="state.savedPositions.phase === 'idle'" class="k-small k-dim">{{ t('calibV3.step1.savedPositionsIdle') }}</p>
          <p v-else-if="state.savedPositions.phase === 'loading'" class="k-small k-dim">{{ t('calibV3.step1.savedPositionsLoading') }}</p>
          <div v-else-if="state.savedPositions.phase === 'error'" class="c3-error" role="alert">
            <CalibV3ErrorText :error="state.savedPositions.error" testid="saved-positions-error" />
          </div>
          <template v-else-if="savedPositions !== null">
            <p class="k-small k-dim">
              {{ t(savedPositions.mode === 'multipoint' ? 'calibV3.step1.savedPositionsMultipointHint' : 'calibV3.step1.savedPositionsSingleHint') }}
            </p>
            <ul v-if="savedPositions.positions.length > 0" class="c3-position-list">
              <li v-for="position in savedPositions.positions" :key="position.position_id">
                <span class="k-mono">{{ position.position_id }}</span>
                <span v-if="position.label !== null">{{ position.label }}</span>
                <span>{{ t('calibV3.step1.savedPositionsRole', { role: t(position.role === 'validation' ? 'calibV3.step1.positionRoleValidation' : position.role === 'design' ? 'calibV3.step1.positionRoleDesign' : 'calibV3.step1.savedPositionsRoleUnspecified') }) }}</span>
                <span v-if="position.weight !== null">{{ t('calibV3.step1.positionRecordedWeight', { value: position.weight }) }}</span>
                <span class="k-mono">{{ t('calibV3.step1.positionRecordedChannels', { channels: position.channels.join(', ') }) }}</span>
                <span>{{ t('calibV3.step1.savedPositionsCaptureCount', { count: position.capture_count }) }}</span>
              </li>
            </ul>
            <p v-else class="k-small k-dim">{{ t(savedPositions.mode === 'multipoint' ? 'calibV3.step1.savedPositionsMultipointEmpty' : 'calibV3.step1.savedPositionsSingleEmpty') }}</p>
            <p v-if="savedPositions.unpositioned_channels.length > 0" class="k-small k-dim k-mono">{{ t('calibV3.step1.savedPositionsUnpositioned', { channels: savedPositions.unpositioned_channels.join(', ') }) }}</p>
          </template>
        </div>

        <div v-if="state.measure.phase === 'succeeded'" class="c3-summary">
          <div class="k-between">
            <strong>{{ t('calibV3.step1.summaryTitle') }}</strong>
            <span class="k-small k-dim">{{ t('calibV3.step1.summaryHint') }}</span>
          </div>
          <p v-if="state.measure.reportNote === 'missing'" class="k-small warn">{{ t('calibV3.step1.reportMissingArtifact') }}</p>
          <p v-else-if="state.measure.reportNote === 'failed'" class="c3-error" role="alert">
            {{ t('calibV3.step1.reportFailed', { reason: errorLine(state.measure.reportError) }) }}
          </p>
          <template v-if="report !== null">
            <div class="c3-facts">
              <div>
                <div class="c3-facts__t">{{ t('calibV3.step1.summaryProject') }}</div>
                <div class="c3-facts__v k-mono">{{ report.project }}</div>
              </div>
              <div>
                <div class="c3-facts__t">{{ t('calibV3.step1.summaryTool') }}</div>
                <div class="c3-facts__v k-mono">{{ report.tool ?? t('calibV3.notReported') }}</div>
              </div>
              <div>
                <div class="c3-facts__t">{{ t('calibV3.step1.summaryFrames') }}</div>
                <div class="c3-facts__v k-mono">{{ capNumber(report.frames) }}</div>
              </div>
              <div>
                <div class="c3-facts__t">{{ t('calibV3.step1.summaryBytes') }}</div>
                <div class="c3-facts__v k-mono">{{ capNumber(report.total_bytes) }}</div>
              </div>
            </div>
            <div v-if="measuredPositions.length > 0" class="c3-position-summary" data-testid="measured-positions">
              <div class="c3-facts__t">{{ t('calibV3.step1.positionRecordedTitle') }}</div>
              <p class="k-small k-dim">{{ t('calibV3.step1.positionRecordedHint') }}</p>
              <ul class="c3-position-list">
                <li v-for="position in measuredPositions" :key="position.id">
                  <span class="k-mono">{{ position.id }}</span>
                  <span v-if="position.label !== null">{{ position.label }}</span>
                  <span>{{ t(position.role === 'validation' ? 'calibV3.step1.positionRoleValidation' : 'calibV3.step1.positionRoleDesign') }}</span>
                  <span v-if="position.weight !== null">{{ t('calibV3.step1.positionRecordedWeight', { value: position.weight }) }}</span>
                  <span class="k-mono">{{ t('calibV3.step1.positionRecordedChannels', { channels: position.channels.join(', ') }) }}</span>
                </li>
              </ul>
            </div>
            <p v-if="report.captures.length === 0" class="k-small k-dim">{{ t('calibV3.step1.summaryEmpty') }}</p>
            <div v-else class="k-scroll-x">
              <table class="k-table c3-captures">
                <thead>
                  <tr>
                    <th>{{ t('calibV3.step1.colChannel') }}</th>
                    <th>{{ t('calibV3.step1.colArtifact') }}</th>
                    <th>{{ t('calibV3.step1.colBytes') }}</th>
                    <th>{{ t('calibV3.step1.colFrames') }}</th>
                    <th>{{ t('calibV3.step1.colRate') }}</th>
                    <th>{{ t('calibV3.step1.colSha') }}</th>
                  </tr>
                </thead>
                <tbody>
                  <tr v-for="capture in report.captures" :key="capture.artifact">
                    <td class="k-mono">{{ capture.channel === null ? t('calibV3.notReported') : capture.channel }}</td>
                    <td class="k-mono">{{ capture.artifact }}</td>
                    <td class="k-mono">{{ capture.bytes }}</td>
                    <td class="k-mono">{{ capNumber(capture.frames) }}</td>
                    <td class="k-mono">{{ capRate(capture.sample_rate_hz) }}</td>
                    <td class="k-mono">{{ capture.sha256 }}</td>
                  </tr>
                </tbody>
              </table>
            </div>
            <div v-if="levelSearch !== null" class="c3-levelsearch" data-testid="level-search">
              <div class="k-between">
                <strong>{{ t('calibV3.levelSearch.title') }}</strong>
                <span class="k-small k-dim">{{ t('calibV3.levelSearch.hint') }}</span>
              </div>
              <p class="k-small k-dim k-mono">{{ levelSearch.targetLine }}</p>
              <p v-if="levelSearch.rounds.length === 0" class="k-small k-dim">{{ t('calibV3.levelSearch.noRounds') }}</p>
              <ul v-else class="c3-levelsearch__rounds">
                <li
                  v-for="round in levelSearch.rounds"
                  :key="round.round"
                  :class="{ 'c3-levelsearch__round--failed': round.failed }"
                >
                  <div class="k-mono">{{ round.line }}</div>
                  <div class="k-small k-dim">{{ round.meta }}</div>
                  <div v-if="round.code !== null" class="k-small c3-levelsearch__failed">
                    {{ round.code }}<span v-if="round.reason !== null"> · {{ round.reason }}</span>
                  </div>
                </li>
              </ul>
              <p v-if="!levelSearch.converged" class="c3-error" role="alert">{{ t('calibV3.levelSearch.notConverged') }}</p>
              <template v-else>
                <div class="c3-facts__t">{{ t('calibV3.levelSearch.finalLevelsTitle') }}</div>
                <ul class="c3-levelsearch__final">
                  <li v-for="level in levelSearch.finalLevels" :key="level" class="k-mono">{{ level }}</li>
                </ul>
                <p class="k-small k-dim">{{ t('calibV3.levelSearch.convergedHint') }}</p>
              </template>
              <p class="k-small k-dim">{{ t('calibV3.levelSearch.totalElapsed', { elapsed: levelSearch.totalElapsed }) }}</p>
            </div>
            <p v-else-if="levelSearchNote !== null" class="k-small k-dim">
              {{ t('calibV3.levelSearch.notRun') }} <span class="k-mono">{{ levelSearchNote }}</span>
            </p>
            <p class="k-small k-dim">{{ t('calibV3.step1.doneHint') }}</p>
          </template>
        </div>
      </div>
    </section>
    <!-- 第 2 步：按组目标曲线 -->
    <section v-else-if="state.step === 2" class="k-card c3-panel">
      <h3>{{ t('calibV3.step2.title') }}</h3>
      <p class="k-small k-dim">{{ t('calibV3.step2.hint') }}</p>

      <div v-if="!groupsAvailable" class="c3-warn c3-groups-unavailable" role="alert">
        <strong>{{ t('calibV3.step2.unavailableTitle') }}</strong>
        <p>{{ t('calibV3.step2.unavailableWhy') }}</p>
        <p v-if="groupReasons.length > 0" class="k-small">{{ t('calibV3.step2.reasons') }}:</p>
        <ul v-if="groupReasons.length > 0" class="c3-reason-list">
          <li v-for="entry in groupReasons" :key="entry[0]" class="k-mono">{{ entry[0] }}: {{ entry[1] }}</li>
        </ul>
        <CalibV3ErrorText v-if="state.groupsError !== null" :error="state.groupsError" testid="groups-error" class="c3-error" />
      </div>

      <template v-else>
        <div class="c3-facts">
          <div>
            <div class="c3-facts__t">{{ t('calibV3.step2.groupsSource') }}</div>
            <div class="c3-facts__v k-mono">{{ state.groups?.source ?? t('calibV3.notReported') }}</div>
          </div>
          <div>
            <div class="c3-facts__t">{{ t('calibV3.step2.layout') }}</div>
            <div class="c3-facts__v k-mono">{{ state.groups?.layout ?? t('calibV3.notReported') }}</div>
          </div>
          <div>
            <div class="c3-facts__t">{{ t('calibV3.step2.group') }}</div>
            <div class="c3-facts__v">
              <select class="c3-group" :value="state.curve.group" @change="onGroupChange">
                <option v-for="group in groups" :key="group.id" :value="group.id">{{ groupOptionLabel(group) }}</option>
              </select>
            </div>
          </div>
        </div>

        <div class="c3-curve-grid">
          <div class="c3-board-wrap">
            <div class="c3-between">
              <strong>{{ t('calibV3.step2.boardTitle') }}</strong>
              <span class="k-small k-dim k-mono">{{ gridLabel }}</span>
            </div>
            <CalibV3CurveBoard :points="state.curve.points" :disabled="state.curve.saving" @update:points="onPoints" />
            <p class="k-small k-dim">{{ t('calibV3.step2.boardHint') }}</p>
          </div>

          <div class="c3-meta-wrap">
            <label class="c3-field">
              <span>{{ t('calibV3.step2.name') }}</span>
              <input v-model="state.curve.name" class="c3-name" type="text" maxlength="64" :placeholder="t('calibV3.step2.namePlaceholder')" />
            </label>
            <label class="c3-field">
              <span>{{ t('calibV3.step2.note') }}</span>
              <textarea v-model="state.curve.note" class="c3-note" rows="2" maxlength="500" :placeholder="t('calibV3.step2.notePlaceholder')" />
            </label>
            <label class="c3-field">
              <span>{{ t('calibV3.step2.maxBoost') }}</span>
              <input
                class="c3-maxboost"
                :class="{ 'c3-input--bad': maxBoostProblem !== null }"
                type="text"
                inputmode="decimal"
                autocomplete="off"
                :value="maxBoostText"
                :aria-invalid="maxBoostProblem !== null ? 'true' : undefined"
                data-testid="maxboost-input"
                @input="onMaxBoostInput"
              />
            </label>
            <p class="k-small k-dim">{{ t('calibV3.step2.maxBoostHint') }}</p>
            <p v-if="maxBoostProblem !== null" class="c3-error" role="alert" data-testid="maxboost-invalid">
              {{ maxBoostProblem }}
            </p>
            <p v-if="curveLocalError !== null" class="c3-error" role="alert" data-testid="curve-local-error">
              {{ curveLocalError }}
            </p>

            <div class="c3-facts">
              <div>
                <div class="c3-facts__t">{{ t('calibV3.step2.points') }}</div>
                <div class="c3-facts__v k-mono">{{ state.curve.points.length }}</div>
              </div>
              <div>
                <div class="c3-facts__t">{{ t('calibV3.step2.boost') }}</div>
                <div class="c3-facts__v k-mono">
                  {{ selectedDetail === null || selectedDetail.boost.computed_db === null
                    ? t('calibV3.notReported')
                    : t('calibV3.step2.boostValue', { value: selectedDetail.boost.computed_db.toFixed(2) }) }}
                </div>
              </div>
            </div>

            <div class="k-row actions c3-curve-actions">
              <button class="k-btn primary c3-save" type="button" :disabled="state.curve.saving || state.curve.points.length === 0" @click="saveCurve">
                {{ state.curve.saving ? t('calibV3.step2.saving') : savingVersion ? t('calibV3.step2.saveVersion') : draftSuperseded ? t('calibV3.step2.saveAsNew') : t('calibV3.step2.save') }}
              </button>
              <button class="k-btn ghost c3-reset" type="button" :disabled="state.curve.saving" @click="resetFlat">
                {{ t('calibV3.step2.reset') }}
              </button>
              <button class="k-btn ghost c3-new" type="button" :disabled="state.curve.saving" @click="newCurve">
                {{ t('calibV3.step2.newCurve') }}
              </button>
              <button class="k-btn danger c3-delete" type="button" :disabled="state.curve.deleting || state.curve.selectedId === null" @click="deleteCurve">
                {{ state.curve.deleting ? t('calibV3.step2.deleting') : t('calibV3.step2.delete') }}
              </button>
            </div>
            <p v-if="draftSuperseded" class="k-small warn c3-superseded-notice" role="status" data-testid="superseded-draft-notice">
              {{ t('calibV3.step2.supersededDraftNotice') }}
            </p>

            <div v-if="state.curve.rejection !== null" class="c3-reject" role="alert">
              <strong>{{ t('calibV3.step2.rejectedTitle') }}</strong>
              <p class="k-small k-dim">{{ t('calibV3.step2.rejectedHint') }}</p>
              <dl class="c3-reject__list">
                <dt>{{ t('calibV3.step2.rejectedCode') }}</dt>
                <dd class="k-mono">{{ state.curve.rejection.code }}</dd>
                <dt>{{ t('calibV3.step2.rejectedReason') }}</dt>
                <dd class="k-mono">{{ state.curve.rejection.reason ?? '—' }}</dd>
                <dt>{{ t('calibV3.step2.rejectedField') }}</dt>
                <dd class="k-mono">{{ state.curve.rejection.field ?? '—' }}</dd>
                <dt>{{ t('calibV3.step2.rejectedDetail') }}</dt>
                <dd class="k-mono">{{ state.curve.rejection.detail ?? '—' }}</dd>
                <dt>{{ t('calibV3.step2.rejectedMessage') }}</dt>
                <dd class="k-mono">{{ state.curve.rejection.message }}</dd>
              </dl>
            </div>
            <p v-if="state.curve.error !== null" class="c3-error" role="alert">
              <CalibV3ErrorText :error="state.curve.error" testid="curve-error" />
            </p>
          </div>
        </div>

        <div v-if="selectedDetail !== null" class="c3-readback">
          <div class="c3-facts">
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step2.readback') }}</div>
              <div class="c3-facts__v k-mono">{{ selectedDetail.id }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step2.readbackLayout') }}</div>
              <div class="c3-facts__v">
                {{ selectedDetail.layout_matches_current === null
                  ? t('calibV3.notReported')
                  : selectedDetail.layout_matches_current
                    ? t('calibV3.step2.yes')
                    : t('calibV3.step2.no') }}
              </div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step2.readbackChannels') }}</div>
              <div class="c3-facts__v k-mono">{{ selectedDetail.group_channels === null ? t('calibV3.notReported') : selectedDetail.group_channels.join(',') }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step2.readbackPointsSha') }}</div>
              <div class="c3-facts__v k-mono">{{ selectedDetail.points_sha256 }}</div>
            </div>
          </div>
          <p v-if="detailReasons.length > 0" class="k-small k-dim">{{ t('calibV3.step2.reasons') }}:</p>
          <p v-for="entry in detailReasons" :key="entry[0]" class="k-small warn k-mono">
            {{ entry[0] }}: {{ entry[1] }}
          </p>
        </div>

        <section class="c3-curves">
          <div class="k-between">
            <h4>{{ t('calibV3.step2.curvesTitle') }}</h4>
            <div class="c3-curves__tools">
              <label class="c3-check c3-show-superseded">
                <input
                  class="c3-show-superseded__input"
                  type="checkbox"
                  :checked="state.curvesIncludeSuperseded"
                  @change="onIncludeSupersededChange"
                />
                <span>{{ t('calibV3.step2.includeSuperseded') }}</span>
              </label>
              <span class="k-small k-dim">{{ state.curves?.total ?? 0 }}</span>
            </div>
          </div>
          <p class="k-small k-dim">{{ t('calibV3.step2.curvesHint') }}</p>
          <p v-if="curveList.length === 0" class="k-small k-dim">{{ t('calibV3.step2.curvesEmpty') }}</p>
          <div v-else class="k-scroll-x">
            <table class="k-table c3-curve-table">
              <thead>
                <tr>
                  <th>{{ t('calibV3.step2.colId') }}</th>
                  <th>{{ t('calibV3.step2.colGroup') }}</th>
                  <th>{{ t('calibV3.step2.colName') }}</th>
                  <th>{{ t('calibV3.step2.colPoints') }}</th>
                  <th>{{ t('calibV3.step2.colUpdated') }}</th>
                  <th>{{ t('calibV3.step2.colState') }}</th>
                  <th />
                </tr>
              </thead>
              <tbody>
                <tr v-for="curve in curveList" :key="curve.id">
                  <td class="k-mono">{{ shortId(curve.id) }}</td>
                  <td class="k-mono">{{ curve.group }}</td>
                  <td>{{ curve.name ?? '—' }}</td>
                  <td class="k-mono">{{ curve.point_count }}</td>
                  <td class="k-mono">{{ dateText(curve.updated_at) }}</td>
                  <td>{{ curve.superseded_by === null ? t('calibV3.step2.current') : t('calibV3.step2.superseded') }}</td>
                  <td>
                    <button class="k-btn ghost c3-load" type="button" @click="loadCurve(curve.id)">{{ t('calibV3.step2.load') }}</button>
                  </td>
                </tr>
              </tbody>
            </table>
          </div>
          <p v-if="curveReasons.length > 0" class="k-small k-dim">{{ t('calibV3.step2.reasons') }}:</p>
          <ul v-if="curveReasons.length > 0" class="c3-reason-list">
            <li v-for="entry in curveReasons" :key="entry[0]" class="k-mono">{{ entry[0] }}: {{ entry[1] }}</li>
          </ul>
          <p v-if="state.curvesError !== null" class="c3-error" role="alert">
            <CalibV3ErrorText :error="state.curvesError" testid="curves-error" />
          </p>
        </section>
      </template>
    </section>

    <!-- 第 3 步：求解（calibration_solve job，真实后端） -->
    <section v-else-if="state.step === 3" class="k-card c3-panel" data-testid="solve-panel">
      <h3>{{ t('calibV3.step3.title') }}</h3>
      <p class="k-small k-dim">{{ t('calibV3.step3.hint') }}</p>

      <div v-if="!groupsAvailable" class="c3-warn c3-solve-groups" role="alert">
        <strong>{{ t('calibV3.step3.groupsUnavailable') }}</strong>
        <ul v-if="groupReasons.length > 0" class="c3-reason-list">
          <li v-for="entry in groupReasons" :key="entry[0]" class="k-mono">{{ entry[0] }}: {{ entry[1] }}</li>
        </ul>
        <CalibV3ErrorText v-if="state.groupsError !== null" :error="state.groupsError" testid="groups-error" class="c3-error" />
      </div>

      <template v-else>
        <div class="c3-facts">
          <div>
            <div class="c3-facts__t">{{ t('calibV3.step3.group') }}</div>
            <div class="c3-facts__v">
              <select class="c3-solve-group" :value="state.solve.group" @change="onSolveGroupChange">
                <option v-for="group in solveGroupOptions" :key="group.id" :value="group.id">{{ solveGroupLabel(group) }}</option>
              </select>
            </div>
          </div>
          <div>
            <div class="c3-facts__t">{{ t('calibV3.step3.curve') }}</div>
            <div class="c3-facts__v">
              <select
                class="c3-solve-curve"
                :value="state.solve.curveId"
                :disabled="solveCurveOptions.length === 0"
                @change="onSolveCurveChange"
              >
                <option value="">{{ t('calibV3.step3.curveRequired') }}</option>
                <option v-for="curve in solveCurveOptions" :key="curve.id" :value="curve.id">{{ solveCurveLabel(curve) }}</option>
              </select>
            </div>
          </div>
          <div>
            <div class="c3-facts__t">{{ t('calibV3.step3.project') }}</div>
            <div class="c3-facts__v k-mono">{{ state.project.trim().length === 0 ? t('calibV3.unknown') : state.project }}</div>
          </div>
          <div>
            <div class="c3-facts__t">{{ t('calibV3.step3.budget') }}</div>
            <div class="c3-facts__v">
              <input
                class="c3-solve-budget"
                type="text"
                inputmode="decimal"
                :value="state.solve.totalLatencyBudgetText"
                :disabled="solveActive"
                :placeholder="t('calibV3.step3.budgetPlaceholder')"
                :aria-label="t('calibV3.step3.budget')"
                @input="onSolveBudgetInput"
              />
            </div>
          </div>
        </div>
        <p class="k-small k-dim">{{ t('calibV3.step3.curveHint') }}</p>
        <p class="k-small k-dim">{{ t('calibV3.step3.projectHint') }}</p>
        <p class="k-small k-dim c3-solve-budget-hint">{{ t('calibV3.step3.budgetHint') }}</p>
        <p v-if="state.solve.totalLatencyBudgetText.trim().length > 0 && !solveCheck.ok" class="c3-error" role="alert">{{ t(solveCheck.reasonKey) }}</p>

        <div v-if="solveCurveOptions.length === 0" class="c3-warn c3-solve-empty" role="alert">
          <strong>{{ t('calibV3.step3.curveEmptyTitle') }}</strong>
          <p>{{ t('calibV3.step3.curveEmpty') }}</p>
          <div class="k-row actions">
            <button class="k-btn ghost c3-goto-step2" type="button" @click="go(2)">{{ t('calibV3.step3.goStep2') }}</button>
          </div>
        </div>

        <div class="k-row actions">
          <button class="k-btn primary c3-solve" type="button" :disabled="!canSolve" @click="startSolve">
            {{ state.solve.starting ? t('calibV3.step3.solving') : t('calibV3.step3.solve') }}
          </button>
          <button
            v-if="solveCancellable"
            class="k-btn danger c3-solve-cancel"
            type="button"
            :disabled="state.solve.cancelling"
            @click="cancelSolve"
          >
            {{ state.solve.cancelling ? t('calibV3.step3.cancelling') : t('calibV3.step3.cancel') }}
          </button>
          <span class="k-spacer" />
          <button v-if="state.solve.phase !== 'idle'" class="k-btn ghost c3-solve-clear" type="button" @click="clearSolve">
            {{ t('calibV3.step3.clear') }}
          </button>
        </div>
        <p v-if="solveCancellable" class="k-small k-dim">{{ t('calibV3.step3.jobActive') }}</p>
        <p v-if="solveLocalError" class="c3-error" role="alert">{{ solveLocalError }}</p>
        <p v-if="!canSolve && !solveActive && !solveCheck.ok && solveCurveOptions.length > 0" class="k-small warn">
          {{ t(solveCheck.reasonKey) }}
        </p>

        <div v-if="state.solve.jobError" class="c3-error c3-solve-error" role="alert">
          <CalibV3ErrorText :error="state.solve.jobError" testid="solve-error" />
          <p v-if="state.solve.jobError.code === 'not_wired'" class="k-small">{{ t('calibV3.step3.notWiredHint') }}</p>
        </div>

        <div v-if="state.solve.job" class="c3-progress c3-solve-job">
          <div class="c3-facts">
            <div>
              <div class="c3-facts__t">{{ t('calibV3.jobCard.job') }}</div>
              <div class="c3-facts__v k-mono">{{ state.solve.job.id }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.jobCard.status') }}</div>
              <div class="c3-facts__v">{{ solveStatusLabel }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.jobCard.stage') }}</div>
              <div class="c3-facts__v k-mono">{{ state.solve.job.step ?? t('calibV3.notReported') }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.jobCard.progress') }}</div>
              <div class="c3-facts__v">
                <template v-if="solveProgressPercent !== null">
                  <span class="k-mono">{{ t('calibV3.jobCard.progressValue', { percent: solveProgressPercent }) }}</span>
                  <div class="c3-bar" role="progressbar" :aria-valuemin="0" :aria-valuemax="100" :aria-valuenow="solveProgressPercent">
                    <span class="c3-bar__fill" :style="{ width: solveProgressPercent + '%' }" />
                  </div>
                </template>
                <span v-else class="k-small k-dim">{{ t('calibV3.jobCard.progressUnknown') }}</span>
              </div>
            </div>
          </div>

          <div class="c3-stages">
            <div class="c3-facts__t">{{ t('calibV3.jobCard.steps') }}</div>
            <ul v-if="solveSteps.length > 0" class="c3-stage-list">
              <li v-for="stage in solveSteps" :key="stage.name" class="c3-stage" :class="'c3-stage--' + stage.status">
                <span class="k-mono">{{ stage.name }}</span>
                <span class="c3-stage__status">{{ t('calibV3.stepStatus.' + stage.status) }}</span>
                <span v-if="stage.detail" class="k-small k-dim c3-stage__detail">{{ stage.detail }}</span>
              </li>
            </ul>
            <p v-else class="k-small k-dim">{{ t('calibV3.jobCard.stepsNone') }}</p>
          </div>

          <p v-if="state.solve.job !== null && state.solve.job.error !== null" class="c3-error c3-solve-error" role="alert">
            <CalibV3ErrorText :error="jobErrorInfo(state.solve.job)" testid="solve-job-error" />
          </p>
          <p v-if="state.solve.job?.status === 'failed'" class="k-small k-dim">{{ t('calibV3.step3.jobFailedHint') }}</p>

          <div v-if="solveSummary !== null || state.solve.phase === 'succeeded'" class="c3-summary c3-solve-summary">
            <div class="k-between">
              <strong>{{ t('calibV3.step3.summaryTitle') }}</strong>
              <span class="k-small k-dim">{{ t('calibV3.step3.summaryHint') }}</span>
            </div>
            <p v-if="solveSummary === null" class="k-small warn">{{ t('calibV3.step3.summaryMissing') }}</p>
            <template v-else>
              <div class="c3-facts">
                <div>
                  <div class="c3-facts__t">{{ t('calibV3.step3.solutionSha') }}</div>
                  <div class="c3-facts__v k-mono">{{ solveSummary.solution.sha256 }}</div>
                </div>
                <div>
                  <div class="c3-facts__t">{{ t('calibV3.step3.planSha') }}</div>
                  <div class="c3-facts__v k-mono">{{ solveSummary.plan.sha256 }}</div>
                </div>
                <div>
                  <div class="c3-facts__t">{{ t('calibV3.step3.planGraphId') }}</div>
                  <div class="c3-facts__v k-mono">{{ solveSummary.plan.graph_id }}</div>
                </div>
                <div>
                  <div class="c3-facts__t">{{ t('calibV3.step3.planBytes') }}</div>
                  <div class="c3-facts__v k-mono">
                    {{ solvePlanBytes === null ? t('calibV3.notReported') : solvePlanBytes }}
                  </div>
                </div>
                <div>
                  <div class="c3-facts__t">{{ t('calibV3.step3.manifestSha') }}</div>
                  <div class="c3-facts__v k-mono">{{ solveSummary.manifest_sha256 }}</div>
                </div>
                <div>
                  <div class="c3-facts__t">{{ t('calibV3.step3.channels') }}</div>
                  <div class="c3-facts__v k-mono">{{ channelsText(solveSummary.channels) }}</div>
                </div>
                <div>
                  <div class="c3-facts__t">{{ t('calibV3.step3.admission') }}</div>
                  <div class="c3-facts__v">{{ admissionText(solveSummary.admission_accepted) }}</div>
                </div>
                <div>
                  <div class="c3-facts__t">{{ t('calibV3.step3.verdict') }}</div>
                  <div class="c3-facts__v k-mono">{{ solveSummary.verdict }}</div>
                </div>
              </div>
              <p class="k-small k-dim">{{ t('calibV3.step3.verdictNote') }}</p>

              <div>
                <div class="c3-facts__t">{{ t('calibV3.step3.fitWarnings') }}</div>
                <template v-if="solveSolution !== null">
                  <p v-if="solveSolution.fit_warnings.length === 0" class="k-small k-dim">{{ t('calibV3.step3.fitWarningsNone') }}</p>
                  <ul v-else class="c3-reason-list c3-fit-warnings">
                    <li v-for="(warning, index) in solveSolution.fit_warnings" :key="index" class="k-mono">{{ warning }}</li>
                  </ul>
                </template>
                <span v-else class="k-small warn">
                  {{ t('calibV3.step3.fitWarningsUnavailable', { count: fitWarningsText() }) }}
                </span>
              </div>
            </template>

            <p v-if="state.solve.solutionNote === 'missing'" class="k-small warn">{{ t('calibV3.step3.solutionMissingArtifact') }}</p>
            <p v-else-if="state.solve.solutionNote === 'failed'" class="c3-error" role="alert">
              {{ t('calibV3.step3.solutionFailed', { reason: solveSolutionErrorLine }) }}
            </p>
            <template v-if="solveSolution !== null">
              <div class="c3-facts__t">{{ t('calibV3.step3.channelsTitle') }}</div>
              <p v-if="solveSolution.channels.length === 0" class="k-small k-dim">{{ t('calibV3.step3.channelNone') }}</p>
              <div v-else class="k-scroll-x">
                <table class="k-table c3-solve-channels">
                  <thead>
                    <tr>
                      <th>{{ t('calibV3.step3.colDac') }}</th>
                      <th>{{ t('calibV3.step3.colGroup') }}</th>
                      <th>{{ t('calibV3.step3.colCurve') }}</th>
                      <th>{{ t('calibV3.step3.colBands') }}</th>
                      <th>{{ t('calibV3.step3.colResidual') }}</th>
                      <th>{{ t('calibV3.step3.colHeadroom') }}</th>
                    </tr>
                  </thead>
                  <tbody>
                    <tr v-for="channel in solveSolution.channels" :key="channel.dac">
                      <td class="k-mono">{{ channel.dac }}</td>
                      <td class="k-mono">{{ channel.group ?? t('calibV3.notReported') }}</td>
                      <td class="k-mono">{{ channel.curve === null ? t('calibV3.notReported') : shortId(channel.curve) }}</td>
                      <td class="k-mono">{{ channel.band_count === null ? t('calibV3.notReported') : channel.band_count }}</td>
                      <td class="k-mono">
                        {{ channel.modal_rms_db === null || channel.modal_max_db === null
                          ? t('calibV3.notReported')
                          : channel.modal_rms_db.toFixed(2) + ' / ' + channel.modal_max_db.toFixed(2) + ' dB' }}
                      </td>
                      <td class="k-mono">
                        {{ channel.headroom_db === null
                          ? t('calibV3.notReported')
                          : channel.headroom_db.toFixed(2) + ' dB · ' + (channel.headroom_pass === true
                            ? t('calibV3.step2.yes')
                            : channel.headroom_pass === false ? t('calibV3.step2.no') : t('calibV3.notReported')) }}
                      </td>
                    </tr>
                  </tbody>
                </table>
              </div>
            </template>
          </div>
        </div>
      </template>
    </section>

    <!-- 第 4 步：对比/应用（真实两阶段控制面，旧单发 apply） -->
    <section v-else class="k-card c3-panel" data-testid="apply-panel">
      <h3>{{ t('calibV3.step4.title') }}</h3>
      <p class="k-small k-dim">{{ t('calibV3.step4.hint') }}</p>

      <!-- 三条曲线（测量 / 目标 / 求解预测）：只读 GET /api/calibration/compare。 -->
      <CalibV3ComparePanel
        :compare="state.compare.response"
        :error="state.compare.error"
        :group="state.compare.group"
        :groups="groups"
        :loading="state.compare.loading"
        @reload="reloadCompare"
        @change-group="onCompareGroupChange"
      />

      <div v-if="!hasApplicablePlan" class="c3-warn c3-apply-empty" role="alert">
        <strong>{{ t('calibV3.step4.noPlanTitle') }}</strong>
        <p>{{ t('calibV3.step4.noPlan') }}</p>
        <CalibV3ErrorText v-if="state.solve.job !== null && state.solve.job.error !== null" :error="jobErrorInfo(state.solve.job)" testid="apply-job-error" class="c3-error" />
        <CalibV3ErrorText v-if="state.solve.jobError !== null" :error="state.solve.jobError" testid="apply-solve-error" class="c3-error" />
        <div class="k-row actions">
          <button class="k-btn ghost c3-goto-step3" type="button" @click="go(3)">{{ t('calibV3.step4.goStep3') }}</button>
        </div>
      </div>

      <template v-else>
        <div class="c3-summary c3-apply-plan">
          <strong>{{ t('calibV3.step4.planTitle') }}</strong>
          <div class="c3-facts">
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.planSha') }}</div>
              <div class="c3-facts__v k-mono">{{ solveSummary?.plan.sha256 }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.planGraphId') }}</div>
              <div class="c3-facts__v k-mono">{{ solveSummary?.plan.graph_id }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.planBytes') }}</div>
              <div class="c3-facts__v k-mono">{{ solvePlanBytes === null ? t('calibV3.notReported') : solvePlanBytes }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.planChannels') }}</div>
              <div class="c3-facts__v k-mono">{{ solveSolution?.plan.channels ?? t('calibV3.notReported') }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.channels') }}</div>
              <div class="c3-facts__v k-mono">{{ channelsText(solveSummary?.channels ?? null) }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.admission') }}</div>
              <div class="c3-facts__v">
                {{ solveSummary === null
                  ? t('calibV3.notReported')
                  : solveSummary.admission_accepted ? t('calibV3.step4.admissionAccepted') : t('calibV3.step4.admissionRejected') }}
              </div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.verdict') }}</div>
              <div class="c3-facts__v k-mono">{{ solveSummary?.verdict ?? t('calibV3.notReported') }}</div>
            </div>
          </div>
          <p class="k-small k-dim">{{ t('calibV3.step4.verdictNote') }}</p>
        </div>

        <p v-if="solveApplied" class="k-small warn c3-apply-applied">{{ t('calibV3.step4.appliedHint') }}</p>
        <div v-if="solveApplied" class="c3-facts c3-apply-applied-facts">
          <div>
            <div class="c3-facts__t">{{ t('calibV3.step4.appliedAt') }}</div>
            <div class="c3-facts__v k-mono">{{ appliedAtText }}</div>
          </div>
          <div>
            <div class="c3-facts__t">{{ t('calibV3.step4.appliedVersion') }}</div>
            <div class="c3-facts__v k-mono">{{ appliedVersionText }}</div>
          </div>
        </div>

        <div class="k-row actions">
          <button
            class="k-btn primary c3-apply"
            data-testid="calib-apply-merged"
            type="button"
            :disabled="!canApply"
            @click="applyMergedSolve"
          >
            {{ state.solve.applying ? t('calibV3.step4.applying') : solveApplied ? t('calibV3.step4.applied') : t('calibV3.step4.apply') }}
          </button>
          <button
            v-if="solveApplied || state.solve.rollingBack"
            class="k-btn ghost c3-rollback"
            data-testid="calib-rollback"
            type="button"
            :disabled="!canRollback"
            @click="onRollbackClick"
          >
            {{ state.solve.rollingBack ? t('calibV3.step4.rollingBack') : t('calibV3.step4.rollback') }}
          </button>
          <button class="k-btn ghost c3-apply-refresh" type="button" :disabled="state.solve.applying || state.solve.rollingBack" @click="refreshSolve">
            {{ t('calibV3.step4.refresh') }}
          </button>
        </div>
        <p class="k-small k-dim c3-apply-merged-hint">{{ t('calibV3.step4.mergedHint') }}</p>
        <p v-if="solveApplied" class="k-small k-dim">{{ t('calibV3.step4.rollbackHint') }}</p>

        <!-- 高级/排障（折叠）：raw apply 会覆盖设计路由/低音管理，必须二次确认（T401）。 -->
        <details class="c3-more c3-advanced c3-raw-apply" data-testid="calib-apply-raw-advanced">
          <summary>{{ t('calibV3.step4.rawAdvanced') }}</summary>
          <div class="c3-warn c3-raw-apply-warn" role="alert">
            <strong>{{ t('calibV3.step4.rawWarningTitle') }}</strong>
            <p>{{ t('calibV3.step4.rawWarningBody') }}</p>
          </div>
          <div class="k-row actions">
            <button
              class="k-btn ghost c3-apply-raw"
              data-testid="calib-apply-raw"
              type="button"
              :disabled="!canApplyRaw"
              @click="onRawApplyClick"
            >
              {{ state.solve.applying ? t('calibV3.step4.applying') : t('calibV3.step4.rawApply') }}
            </button>
          </div>
          <p v-if="!canApplyRaw && !state.solve.applying && !state.solve.rollingBack" class="k-small k-dim">
            {{ t('calibV3.step4.rawApplyUnavailable') }}
          </p>
        </details>

        <div v-if="rollbackReceipt !== null" class="c3-summary c3-rollback-receipt">
          <strong>{{ t('calibV3.step4.rollbackReceiptTitle') }}</strong>
          <div class="c3-facts">
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.rollbackRestoredVersion') }}</div>
              <div class="c3-facts__v k-mono">
                {{ rollbackReceipt.restored_version === null ? t('calibV3.notReported') : rollbackReceipt.restored_version }}
              </div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.rollbackPreviousVersion') }}</div>
              <div class="c3-facts__v k-mono">
                {{ rollbackReceipt.applied_version === null ? t('calibV3.notReported') : rollbackReceipt.applied_version }}
              </div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.rollbackAt') }}</div>
              <div class="c3-facts__v k-mono">{{ rollbackReceipt.rolled_back_at ?? t('calibV3.notReported') }}</div>
            </div>
          </div>
        </div>

        <div v-if="rollbackFailure !== null" class="c3-reject c3-rollback-error" role="alert">
          <strong>{{ t('calibV3.step4.rollbackErrorTitle') }}</strong>
          <p class="k-small k-dim">{{ t('calibV3.step4.rollbackErrorHint') }}</p>
          <dl class="c3-reject__list">
            <dt>{{ t('calibV3.step4.errorCode') }}</dt>
            <dd class="k-mono">{{ rollbackFailure.code }}</dd>
            <dt>{{ t('calibV3.step4.errorMessage') }}</dt>
            <dd class="k-mono">{{ rollbackFailure.message }}</dd>
            <template v-for="entry in rollbackFailureDetails" :key="'rb-' + entry[0]">
              <dt class="k-mono">{{ t('calibV3.step4.errorDetails') }}.{{ entry[0] }}</dt>
              <dd class="k-mono">{{ entry[1] }}</dd>
            </template>
          </dl>
        </div>

        <div v-if="applyFailure !== null" class="c3-reject c3-apply-error" role="alert">
          <strong>{{ t('calibV3.step4.errorTitle') }}</strong>
          <p v-if="applyFailureMode === 'raw'" class="k-small k-dim">{{ t('calibV3.step4.rawFailureHint') }}</p>
          <p v-if="applyErrorText !== null" class="k-small c3-apply-error-text" data-testid="calib-apply-error-text">{{ applyErrorText }}</p>
          <p class="k-small k-dim">{{ t('calibV3.step4.errorHint') }}</p>
          <dl class="c3-reject__list">
            <dt>{{ t('calibV3.step4.errorCode') }}</dt>
            <dd class="k-mono">{{ applyFailure.code }}</dd>
            <dt>{{ t('calibV3.step4.errorMessage') }}</dt>
            <dd class="k-mono">{{ applyFailure.message }}</dd>
            <template v-for="entry in applyFailureDetails" :key="entry[0]">
              <dt class="k-mono">{{ t('calibV3.step4.errorDetails') }}.{{ entry[0] }}</dt>
              <dd class="k-mono">{{ entry[1] }}</dd>
            </template>
          </dl>
          <p v-if="applyFailureDetails.length === 0" class="k-small k-dim">{{ t('calibV3.step4.errorDetailsEmpty') }}</p>
          <p v-if="applyRetryHint !== null" class="k-small" data-testid="calib-apply-retry-hint">{{ applyRetryHint }}</p>
          <p v-if="applyMismatch" class="k-small">{{ t('calibV3.step4.mismatchHint') }}</p>
          <p v-if="applyAlreadyApplied" class="k-small">{{ t('calibV3.step4.alreadyAppliedHint') }}</p>
        </div>
        <div v-else-if="applyErrorPersisted !== null" class="c3-reject c3-apply-error" role="alert">
          <strong>{{ t('calibV3.step4.errorTitle') }}</strong>
          <p v-if="applyPersistedErrorText !== null" class="k-small c3-apply-error-text">{{ applyPersistedErrorText }}</p>
          <p class="k-small k-dim">{{ t('calibV3.step4.errorPersistedHint') }}</p>
          <dl class="c3-reject__list">
            <dt>{{ t('calibV3.step4.errorCode') }}</dt>
            <dd class="k-mono">{{ applyErrorPersisted.code }}</dd>
            <dt>{{ t('calibV3.step4.errorMessage') }}</dt>
            <dd class="k-mono">{{ applyErrorPersisted.message }}</dd>
          </dl>
          <p v-if="applyErrorPersistedMismatch" class="k-small">{{ t('calibV3.step4.mismatchHint') }}</p>
        </div>

        <div v-if="mergedReceipt !== null" class="c3-summary c3-apply-receipt c3-merged-receipt" data-testid="calib-apply-merged-receipt">
          <strong>{{ t('calibV3.step4.mergedReceiptTitle') }}</strong>
          <p class="c3-route-kept" data-testid="calib-merged-route-kept">{{ t('calibV3.step4.routePreservedHint') }}</p>
          <div class="c3-facts">
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.appliedVersion') }}</div>
              <div class="c3-facts__v k-mono">{{ mergedVersionText(mergedReceipt.applied.version) }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.mergedGraphId') }}</div>
              <div class="c3-facts__v k-mono">{{ mergedReceipt.graph_id }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.mergedModalBands') }}</div>
              <div class="c3-facts__v k-mono">{{ mergedModalBandsValue === null ? t('calibV3.notReported') : mergedModalBandsValue }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.mergedModalLanes') }}</div>
              <div class="c3-facts__v k-mono">{{ mergedModalLanesText }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.mergedApplyAt') }}</div>
              <div class="c3-facts__v k-mono">{{ mergedApplyAtText }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.mergedDacChannels') }}</div>
              <div class="c3-facts__v k-mono">{{ mergedVersionText(mergedReceipt.applied.dac_channels) }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.mergedSourceJob') }}</div>
              <div class="c3-facts__v k-mono">{{ mergedReceipt.source?.job_id ?? t('calibV3.notReported') }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.mergedCalibrationBands') }}</div>
              <div class="c3-facts__v k-mono">{{ mergedVersionText(mergedReceipt.applied.calibration?.modal_bands ?? null) }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.mergedCalibrationLanes') }}</div>
              <div class="c3-facts__v k-mono">{{ mergedCalibrationLanesText }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.mergedModelWritten') }}</div>
              <div class="c3-facts__v">{{ mergedYesNo(mergedReceipt.model_written) }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.mergedArtifactPersisted') }}</div>
              <div class="c3-facts__v">{{ mergedYesNo(mergedReceipt.applied.calibration?.artifact_install?.persisted) }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.mergedArtifactSha') }}</div>
              <div class="c3-facts__v k-mono">{{ mergedArtifactShaText }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.mergedSolutionSha') }}</div>
              <div class="c3-facts__v k-mono">{{ mergedSolutionShaText }}</div>
            </div>
          </div>
          <div class="c3-facts__t">{{ t('calibV3.step4.mergedRoutingTitle') }}</div>
          <div class="c3-facts">
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.mergedRoutingCells') }}</div>
              <div class="c3-facts__v k-mono">{{ mergedRoutingValue('cells') }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.mergedRoutingConnected') }}</div>
              <div class="c3-facts__v k-mono">{{ mergedRoutingValue('connected_cells') }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.mergedRoutingFolds') }}</div>
              <div class="c3-facts__v k-mono">{{ mergedRoutingValue('folds_expected') }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.mergedModelBeforeVersion') }}</div>
              <div class="c3-facts__v k-mono">{{ mergedVersionText(mergedReceipt.model_before?.version ?? null) }}</div>
            </div>
          </div>
        </div>

        <div v-else-if="applyReceipt !== null" class="c3-summary c3-apply-receipt">
          <strong>{{ t('calibV3.step4.receiptTitle') }}</strong>
          <div class="c3-facts">
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.receiptStage') }}</div>
              <div class="c3-facts__v">{{ receiptStageText }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.appliedAt') }}</div>
              <div class="c3-facts__v k-mono">{{ applyReceipt.applied_at ?? t('calibV3.notReported') }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.appliedVersion') }}</div>
              <div class="c3-facts__v k-mono">
                {{ applyReceipt.applied_version === null ? t('calibV3.notReported') : applyReceipt.applied_version }}
              </div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.receiptGraphId') }}</div>
              <div class="c3-facts__v k-mono">{{ applyReceipt.graph_id ?? t('calibV3.notReported') }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.receiptSha') }}</div>
              <div class="c3-facts__v k-mono">{{ applyReceipt.sha256 ?? t('calibV3.notReported') }}</div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.receiptPreviousVersion') }}</div>
              <div class="c3-facts__v k-mono">
                {{ applyReceipt.previous_version === null ? t('calibV3.notReported') : applyReceipt.previous_version }}
              </div>
            </div>
            <div>
              <div class="c3-facts__t">{{ t('calibV3.step4.receiptReadbackVersion') }}</div>
              <div class="c3-facts__v k-mono">
                {{ applyReceipt.readback_version === null ? t('calibV3.notReported') : applyReceipt.readback_version }}
              </div>
            </div>
          </div>
        </div>
      </template>
    </section>

    <!-- 二次确认（T401）：raw apply 会覆盖设计路由/低音管理；回滚会换方案/版本。 -->
    <ConfirmDialog
      :open="rawConfirmRequest !== null"
      :title="rawConfirmRequest?.title ?? ''"
      :message="rawConfirmRequest?.message ?? ''"
      :ok-label="rawConfirmRequest?.ok ?? ''"
      :cancel-label="t('confirmGate.cancel')"
      :busy="rawConfirmRunning"
      @confirm="approveRawConfirm"
      @cancel="cancelRawConfirm"
    />
    <ConfirmDialog
      :open="rollbackConfirmRequest !== null"
      :title="rollbackConfirmRequest?.title ?? ''"
      :message="rollbackConfirmRequest?.message ?? ''"
      :ok-label="rollbackConfirmRequest?.ok ?? ''"
      :cancel-label="t('confirmGate.cancel')"
      :busy="rollbackConfirmRunning"
      @confirm="approveRollbackConfirm"
      @cancel="cancelRollbackConfirm"
    />
  </div>
</template>
<style scoped>
.calib-v3 {
  display: flex;
  flex-direction: column;
  gap: 14px;
  min-width: 0;
}

.c3-steps {
  display: grid;
  grid-template-columns: repeat(4, minmax(0, 1fr));
  gap: 10px;
  min-width: 0;
}

.c3-step-wrap {
  min-width: 0;
}

.c3-step {
  display: flex;
  flex-direction: column;
  align-items: flex-start;
  gap: 2px;
  width: 100%;
  min-width: 0;
  padding: 9px 12px;
  border: 1px solid var(--khaen-border);
  border-radius: 10px;
  background: var(--khaen-panel);
  color: var(--khaen-text);
  text-align: left;
  cursor: pointer;
  font: inherit;
}

.c3-step:hover {
  background: var(--khaen-panel-hover);
}

.c3-step:focus-visible {
  outline: 2px solid var(--khaen-ok-text);
  outline-offset: 2px;
}

.c3-step--current {
  border-color: var(--khaen-ok-text);
  box-shadow: inset 0 0 0 1px var(--khaen-ok-text);
}

.c3-step--done .c3-step__n {
  color: var(--khaen-success);
}

.c3-step__n {
  font-size: 11px;
  color: var(--khaen-text-muted);
  font-family: var(--khaen-font-mono);
}

.c3-step__t {
  font-size: 13px;
  line-height: 1.3;
  overflow-wrap: anywhere;
}

.c3-panel {
  display: flex;
  flex-direction: column;
  gap: 10px;
  min-width: 0;
}

.c3-panel h3 {
  margin: 0;
}

.c3-warn {
  display: flex;
  flex-direction: column;
  gap: 6px;
  padding: 10px 12px;
  border: 1px solid var(--khaen-warn-line);
  border-radius: 10px;
  background: var(--khaen-warn-bg);
  color: var(--khaen-warn-text);
  min-width: 0;
}

.c3-warn p {
  margin: 0;
  font-size: 12px;
  line-height: 1.5;
}

.c3-warn ul {
  margin: 0;
  padding-left: 18px;
  font-size: 12px;
  line-height: 1.55;
}

.c3-fields {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(180px, 1fr));
  gap: 10px;
  min-width: 0;
}

/* 窄屏：输入框按触控目标抬到 44 高之后（styles/v2.css 末尾「移动端触控目标」），
 * 这里把字段间距与安全提示内边距收紧，避免「开始测量」被顶出首屏
 * （acceptance-v2 的 [accept-calib-mobile] 硬判据：按钮 boundingBox.y < 屏高）。 */
@media (max-width: 767px) {
  .c3-fields {
    gap: 6px;
  }

  .c3-field {
    gap: 2px;
  }

  .c3-warn {
    padding: 8px 10px;
  }

  .c3-measure-actions {
    gap: 8px;
  }
}

.c3-field {
  display: flex;
  flex-direction: column;
  gap: 4px;
  min-width: 0;
  font-size: 12px;
  color: var(--khaen-text-secondary);
}

.c3-field input,
.c3-field select,
.c3-field textarea {
  max-width: 100%;
  min-width: 0;
}

.c3-measure-actions {
  flex-wrap: wrap;
  align-items: center;
  gap: 10px;
}

.c3-more {
  font-size: 12px;
  color: var(--khaen-text-secondary);
  min-width: 0;
}

.c3-more summary {
  cursor: pointer;
  padding: 4px 0;
}

.c3-more p {
  margin: 4px 0 0;
}

.c3-check {
  display: flex;
  align-items: flex-start;
  gap: 8px;
  font-size: 12px;
  line-height: 1.5;
  color: var(--khaen-text);
}

.c3-check input {
  margin-top: 2px;
  flex: none;
}

.c3-field__label {
  font-size: 11px;
  color: var(--khaen-text-secondary);
}

.c3-target {
  display: flex;
  align-items: center;
  gap: 6px;
  min-width: 0;
}

.c3-target-check {
  font-size: 12px;
  line-height: 1.35;
}

.c3-target-hint {
  margin: -4px 0 0;
}

/* 禁用态必须看得出来：电平框在「由目标声压配平」时不该看起来还能编辑。 */
.c3-panel input:disabled,
.c3-panel select:disabled {
  opacity: 0.55;
  cursor: not-allowed;
}

/* 默认闭环下「电平」框常驻禁用，说明行也常驻；窄屏隐藏它，把首屏留给「开始测量」
 * （等价说明在 .c3-target-hint 那一句里，acceptance-v2 的 [accept-calib-mobile] 判据）。 */
@media (max-width: 767px) {
  .c3-level-note {
    display: none;
  }
}

.c3-target-spl {
  width: 80px;
  flex: none;
}

@media (max-width: 767px) {
  .c3-target-spl {
    width: 68px;
  }

  .c3-target-check {
    font-size: 11px;
    white-space: nowrap;
  }
}

.c3-levels {
  display: flex;
  flex-direction: column;
  gap: 6px;
  min-width: 0;
}

.c3-levels__table input {
  width: 100%;
  min-width: 88px;
}

/* 闭环逐通道配平：每一轮实测一行（含失败那一轮），失败轮用错误色。 */
.c3-levelsearch {
  display: flex;
  flex-direction: column;
  gap: 6px;
  min-width: 0;
  padding: 10px 12px;
  border: 1px solid var(--khaen-border);
  border-radius: 10px;
  background: var(--khaen-panel);
}

.c3-levelsearch__rounds {
  display: flex;
  flex-direction: column;
  gap: 6px;
  margin: 0;
  padding-left: 18px;
  font-size: 12px;
  line-height: 1.5;
}

.c3-levelsearch__rounds li {
  min-width: 0;
  overflow-wrap: anywhere;
}

.c3-levelsearch__round--failed {
  color: var(--khaen-bad-text);
}

.c3-levelsearch__failed {
  color: var(--khaen-bad-text);
  overflow-wrap: anywhere;
}

.c3-levelsearch__final {
  margin: 0;
  padding-left: 18px;
  font-size: 12px;
  line-height: 1.5;
  overflow-wrap: anywhere;
}

.c3-facts {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(150px, 1fr));
  gap: 8px;
  min-width: 0;
}

.c3-facts__t {
  font-size: 11px;
  color: var(--khaen-text-muted);
}

.c3-facts__v {
  font-size: 13px;
  color: var(--khaen-text);
  overflow-wrap: anywhere;
  min-width: 0;
}

.c3-input--bad {
  border-color: var(--khaen-bad-line);
  color: var(--khaen-bad-text);
}

.c3-error {
  margin: 0;
  padding: 8px 10px;
  border: 1px solid var(--khaen-bad-line);
  border-radius: 8px;
  background: var(--khaen-bad-bg);
  color: var(--khaen-bad-text);
  font-size: 12px;
  overflow-wrap: anywhere;
}

.c3-error p {
  margin: 4px 0 0;
}

.c3-progress,
.c3-summary,
.c3-readback,
.c3-curves {
  display: flex;
  flex-direction: column;
  gap: 8px;
  padding-top: 10px;
  border-top: 1px solid var(--khaen-border);
  min-width: 0;
}

.c3-curves__tools {
  display: flex;
  align-items: center;
  justify-content: flex-end;
  flex-wrap: wrap;
  gap: 10px;
}

.c3-curves__tools .c3-check {
  align-items: center;
  cursor: pointer;
}

.c3-curves__tools .c3-check input {
  margin-top: 0;
}

.c3-bar {
  height: 8px;
  margin-top: 4px;
  border-radius: 999px;
  background: var(--khaen-panel-hover);
  overflow: hidden;
}

.c3-bar__fill {
  display: block;
  height: 100%;
  background: var(--khaen-ok-text);
}

.c3-stage-list {
  list-style: none;
  margin: 0;
  padding: 0;
  display: flex;
  flex-direction: column;
  gap: 4px;
}

.c3-stage {
  display: flex;
  align-items: baseline;
  gap: 8px;
  flex-wrap: wrap;
  font-size: 12px;
}

.c3-stage__status {
  color: var(--khaen-text-secondary);
}

.c3-stage--succeeded .c3-stage__status {
  color: var(--khaen-success);
}

.c3-stage--failed .c3-stage__status {
  color: var(--khaen-danger);
}

.c3-stage--running .c3-stage__status {
  color: var(--khaen-warning);
}

.c3-stage__detail {
  flex-basis: 100%;
  overflow-wrap: anywhere;
}

.c3-curve-grid {
  display: grid;
  grid-template-columns: minmax(0, 1.5fr) minmax(0, 1fr);
  gap: 14px;
  min-width: 0;
}

.c3-board-wrap,
.c3-meta-wrap {
  display: flex;
  flex-direction: column;
  gap: 8px;
  min-width: 0;
}

.c3-meta-wrap textarea {
  padding: 8px 10px;
  border-radius: 8px;
  border: 1px solid var(--khaen-border);
  background: var(--khaen-bg);
  color: var(--khaen-text);
  font-family: var(--khaen-font-mono);
  font-size: 12px;
  resize: vertical;
}

.c3-curve-actions {
  flex-wrap: wrap;
}

.c3-superseded-notice {
  margin: 0;
}

.c3-reject {
  display: flex;
  flex-direction: column;
  gap: 4px;
  padding: 10px 12px;
  border: 1px solid var(--khaen-bad-line);
  border-radius: 10px;
  background: var(--khaen-bad-bg);
  color: var(--khaen-bad-text);
  min-width: 0;
}

.c3-reject p {
  margin: 0;
}

.c3-reject__list {
  display: grid;
  grid-template-columns: minmax(90px, max-content) minmax(0, 1fr);
  gap: 4px 10px;
  margin: 4px 0 0;
  font-size: 12px;
}

.c3-reject__list dt {
  color: var(--khaen-bad-text);
  opacity: 0.85;
}

.c3-reject__list dd {
  margin: 0;
  overflow-wrap: anywhere;
}

.c3-route-kept {
  margin: 0;
  padding: 8px 10px;
  border: 1px solid var(--khaen-ok-line);
  border-radius: 8px;
  background: var(--khaen-ok-bg);
  color: var(--khaen-ok-text);
  font-size: 12px;
  line-height: 1.5;
  overflow-wrap: anywhere;
}

.c3-raw-apply .c3-warn {
  margin: 6px 0;
}

.c3-reason-list {
  margin: 0;
  padding-left: 18px;
  font-size: 12px;
  line-height: 1.5;
  overflow-wrap: anywhere;
}

@media (max-width: 900px) {
  .c3-curve-grid {
    grid-template-columns: minmax(0, 1fr);
  }
}

@media (max-width: 767px) {
  /* 手机：字段两列排（5 个字段 3 行），面板间距收紧 —— 目标是把「开始测量」留在首屏内。 */
  .c3-fields {
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 8px;
  }

  .c3-panel {
    gap: 8px;
  }

  .c3-warn p {
    font-size: 11px;
  }
}

@media (max-width: 640px) {
  /* 四步条在手机上压成一行（4 列）：2 列会把页头下移 ~70px，把第 1 步的「开始测量」顶出首屏。
   * 命中区仍是 44 高（styles/v2.css「移动端触控目标」的按钮兜底），只是内边距与字号收紧。 */
  .c3-steps {
    grid-template-columns: repeat(4, minmax(0, 1fr));
    gap: 6px;
  }

  .c3-step {
    padding: 6px 6px;
    align-items: center;
    gap: 1px;
  }

  .c3-step__t {
    font-size: 11px;
    line-height: 1.2;
    text-align: center;
  }

  .c3-reject__list {
    grid-template-columns: minmax(0, 1fr);
    gap: 2px;
  }
}
</style>
