<script setup lang="ts">
/**
 * 校准向导（终版设计 prototype-v2/calibration-demo3.html）——5 步：类型 / 可闻授权 / 参数 / 运行 / 结果。
 *
 * 数据：GET /api/calibration/jobs + /api/calibration/wizard/state（gate 事实）+ job 详情轮询。
 * 写入：POST /api/calibration/jobs（rt-host 真实测量，audible 必须显式 true）、cancel、apply/rollback。
 *
 * 如实呈现的边界（不是没做，是 daemon 没有）：
 * - job kind 只有 single_point_offline / single_point_rt_host 两种，所以「复测 retest」「emperor 多阶段」禁用并写明原因；
 * - rt-host job 是**一次单点测量**，没有「逐点添加/重测/删除」的 API，第 4 步如实标注，不画假点位；
 * - 预计时长 daemon 不上报 → 显示「未上报」。
 *
 * D-05（真实测量永远起不来）：daemon 建 rt-host 测量 job 前要求**已保存** MicProfile
 * （409 mic_profile_missing），所以第 3 步必须接 PUT /api/calibration/mic（device +
 * orientation + 校准文件 sha256）；只有它保存成功后「开始」才放行，失败显示 daemon 原始
 * code+message。
 */
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { ElMessage } from 'element-plus'
import RefreshButton from '@/components/RefreshButton.vue'
import JobTimeline from '@/components/calibration/JobTimeline.vue'
import JobResultPanel from '@/components/calibration/JobResultPanel.vue'
import ApplyPanel from '@/components/calibration/ApplyPanel.vue'
import {
  calibrationState,
  cancelCalibrationJob,
  createCalibrationRtHostJob,
  loadCalibrationJob,
  loadCalibrationJobs,
  loadCalibrationWizard,
  loadCalibrationWizardState,
  saveCalibrationWizard,
  uploadCalibrationMeasurement,
  uploadCalibrationMicCal,
  createCalibrationJob,
  startCalibrationJobPolling,
  stopCalibrationJobPolling
} from '@/stores/calibration'
import {
  RT_HOST_JOB_STEP_NAMES,
  type CalibrationUploadResult,
  engineTruth as engineTruthOf,
  isJobActive,
  pickCancelTargetId,
  type CalibrationJob,
  type CalibrationJobSummary
} from '@/api/calibration'
import { statusState, refreshStatus } from '@/stores/status'
import { loadMicProfile, loadMicStatus, micState, saveMicProfile } from '@/stores/mic'
import { buildMicProfileUpdate, micProfileReady } from '@/components/calibration/micProfileForm'
import { shortenId } from '@/utils/format'

const { t } = useI18n({ useScope: 'global' })
const state = calibrationState

type Step = 1 | 2 | 3 | 4 | 5
const step = ref<Step>(1)

/**
 * 任务名：本机备忘（daemon 没有该字段）。
 * 2026-12-13：旧实现是纯内存 ref —— 用户输入后切步/刷新即丢失（「值留不住」），
 * 现在落 localStorage，并明确标注不上传。
 */
const LABEL_STORAGE_KEY = 'khaen.calibration.jobLabel'
function readStoredLabel(): string {
  try {
    return window.localStorage.getItem(LABEL_STORAGE_KEY) ?? ''
  } catch {
    return ''
  }
}
const label = ref(readStoredLabel())

watch(label, (value) => {
  try {
    if (value.length === 0) window.localStorage.removeItem(LABEL_STORAGE_KEY)
    else window.localStorage.setItem(LABEL_STORAGE_KEY, value)
  } catch {
    // 隐私模式/配额：不影响使用，只是不跨会话保留
  }
})
const audible = ref(false)
const channelsText = ref('')
const levelText = ref('')
/** 电平保持字符串：type="number" 会让 v-model 变成 number，而下面用 levelText.value.trim() → 崩。 */
function onLevelInput(event: Event): void {
  const target = event.target
  if (target instanceof HTMLInputElement) levelText.value = target.value
}
const starting = ref(false)
const micBusy = ref(false)
const micInput = ref<HTMLInputElement | null>(null)
const baselineInput = ref<HTMLInputElement | null>(null)
const appliedInput = ref<HTMLInputElement | null>(null)
const baselineUpload = ref<CalibrationUploadResult | null>(null)
const appliedUpload = ref<CalibrationUploadResult | null>(null)
const offlineBusy = ref(false)
const saving = ref(false)

/** 已保存的测量设置（daemon 回读；null = 还没读到）。 */
const config = computed(() => state.wizard?.config ?? null)
const orientation = ref<'0deg' | '90deg'>('0deg')
const targetMode = ref<'flat' | 'tilt10'>('flat')
const centersText = ref('63,125,250,500,1000,2000,4000,8000')
const toleranceText = ref('3')
const minBandsText = ref('5')

/* ------------------------------------------------------- 麦克风 profile（D-05） */
/** 麦克风 ALSA 设备：默认取 rt-host cal_status 上报的 umik.device，可手改。 */
const micDevice = ref('')
const micSaving = ref(false)
/** 已保存的 MicProfile 是否满足真实测量前置。 */
const micProfileSaved = computed(() => micProfileReady(micState.profile))
/** rt-host 上报的 UMIK 设备（null = 未上报，不编造）。 */
const micDeclaredDevice = computed(() => micState.status?.rt_host.device ?? null)
/**
 * MicProfile 用的校准文件 sha：**优先向导 config**（刚上传的校准文件就写在这里），
 * 其次已保存 profile。反过来会让「上传了新校准文件却仍用旧 sha 保存」变成静默错误。
 */
const micCalSha = computed<string | null>(() => config.value?.mic_cal_sha256 ?? micState.profile?.cal_sha256 ?? null)

/** daemon 原始 code（+ message）——不把失败改写成「未知错误」。 */
function errorReason(info: { code: string; detail?: string | null } | null | undefined): string {
  if (info === null || info === undefined) {
    return t('calibV2.unknown')
  }
  const detail = info.detail ?? ''
  return detail.length === 0 ? info.code : info.code + ' · ' + detail
}

/**
 * 设备名预填：已保存 profile > rt-host 上报值。
 *
 * 2026-12-13 输入缺陷清扫：旧守卫是「值非空就不覆盖」——用户**主动清空**输入框后，
 * 下一次回读（micState 变化）又会把设备名填回去（静默重置）。
 * 现在用「用户是否动过」的标记：动过就永不自动覆盖，清空就是清空。
 */
const micDeviceTouched = ref(false)

function onMicDeviceInput(): void {
  micDeviceTouched.value = true
}

watch(
  [micDeclaredDevice, () => micState.profile?.device ?? null],
  ([declared, saved]) => {
    if (micDeviceTouched.value || micDevice.value.trim().length > 0) return
    const next = saved ?? declared
    if (next !== null) micDevice.value = next
  },
  { immediate: true }
)

/**
 * 保存 MicProfile —— 真实测量的硬前置。
 * 校验（缺设备/缺校准 sha）走 micProfileForm 的纯函数；失败时把 daemon 原始 code+message 显示出来。
 */
async function saveMicProfileNow(): Promise<boolean> {
  if (micSaving.value) return false
  const plan = buildMicProfileUpdate({
    device: micDevice.value,
    orientation: orientation.value,
    calSha256: micCalSha.value
  })
  if (!plan.ok) {
    ElMessage.error(t(plan.reasonKey))
    return false
  }
  micSaving.value = true
  try {
    const result = await saveMicProfile(plan.update)
    if (!result.ok) {
      ElMessage.error(t('calibV2.micProfileFailed', { reason: errorReason(result.error) }))
      return false
    }
    micDevice.value = result.value.device
    ElMessage.success(t('calibV2.micProfileSavedToast', { sha: result.value.cal_sha256.slice(0, 12) }))
    await loadMicStatus()
    return true
  } finally {
    micSaving.value = false
  }
}

/**
 * 用户是否改过向导设置但还没保存（2026-12-13 输入类缺陷清扫）。
 *
 * 旧实现是「config 一变就把回读值写回输入框」：上传麦克风校准文件也会重新拉一次 wizard，
 * 于是用户正在编辑的中心频率/容差/最小频段被 daemon 回读值**静默覆盖**（输入框自己变回旧值）。
 * 现在只有用户没动过、或刚保存成功（force=true）时才用回读值填充。
 */
const settingsTouched = ref(false)

function markSettingsTouched(): void {
  settingsTouched.value = true
}

function syncSettingsFromDaemon(force = false): void {
  const value = config.value
  if (value === null) return
  if (!force && settingsTouched.value) return
  if (value.orientation !== null) orientation.value = value.orientation
  if (value.target_mode !== null) targetMode.value = value.target_mode
  if (value.single_point.centers_hz.length > 0) centersText.value = value.single_point.centers_hz.join(',')
  toleranceText.value = String(value.single_point.tolerance_db)
  minBandsText.value = String(value.single_point.min_bands)
  settingsTouched.value = false
}

function parseCenters(): number[] | null {
  const parts = centersText.value.split(',').map((part) => part.trim()).filter((part) => part.length > 0)
  const values = parts.map((part) => Number(part))
  if (values.length === 0 || values.some((value) => !Number.isFinite(value) || value <= 0)) return null
  return values
}

/** 保存测量设置：麦克风朝向 / 目标曲线 / 单点测量频段，都是向导 config 的真实字段。 */
async function saveSettings(): Promise<void> {
  if (saving.value) return
  const centers = parseCenters()
  if (centers === null) { ElMessage.error(t('calibV2.badCenters')); return }
  const tolerance = Number(toleranceText.value)
  const minBands = Number(minBandsText.value)
  if (!Number.isFinite(tolerance) || tolerance <= 0 || !Number.isInteger(minBands) || minBands <= 0) {
    ElMessage.error(t('calibV2.badNumbers'))
    return
  }
  saving.value = true
  try {
    const base = config.value
    const result = await saveCalibrationWizard({
      mic_cal_sha256: base?.mic_cal_sha256 ?? null,
      mic_cal_filename: base?.mic_cal_filename ?? null,
      orientation: orientation.value,
      target_mode: targetMode.value,
      single_point: { centers_hz: centers, tolerance_db: tolerance, min_bands: minBands }
    })
    if (!result.ok) {
      ElMessage.error(t('calibV2.saveFailed', { reason: result.error.detail ?? result.error.code }))
      return
    }
    ElMessage.success(t('calibV2.savedFields', { fields: result.value.set_fields.join(', ') || t('calibV2.unknown') }))
    // 回读为准：保存成功后用 daemon 回读值覆盖草稿（这是唯一允许覆盖用户输入的时机）。
    await loadCalibrationWizard()
    syncSettingsFromDaemon(true)
  } finally {
    saving.value = false
  }
}

/** 上传麦克风校准文件；成功后把 sha/文件名写进向导 config（daemon 回读为准）。 */
async function onMicCalFile(event: Event): Promise<void> {
  const input = event.target as HTMLInputElement
  const file = input.files?.[0] ?? null
  input.value = ''
  if (file === null || micBusy.value) return
  micBusy.value = true
  try {
    const bytes = await file.arrayBuffer()
    const result = await uploadCalibrationMicCal({ bytes, filename: file.name, contentType: file.type || 'text/plain' })
    if (!result.ok) {
      ElMessage.error(t('calibV2.micFailed', { reason: result.error.detail ?? result.error.code }))
      return
    }
    const save = await saveCalibrationWizard({
      mic_cal_sha256: result.value.sha256,
      mic_cal_filename: file.name,
      orientation: orientation.value,
      target_mode: targetMode.value,
      single_point: {
        centers_hz: parseCenters() ?? [],
        tolerance_db: Number(toleranceText.value),
        min_bands: Number(minBandsText.value)
      }
    })
    if (!save.ok) {
      ElMessage.error(t('calibV2.saveFailed', { reason: save.error.detail ?? save.error.code }))
      return
    }
    ElMessage.success(t('calibV2.micOk', { sha: result.value.sha256.slice(0, 12) }))
    await loadCalibrationWizard()
    // 只上传了校准文件 ≠ 用户要丢弃自己正在改的设置：这里不覆盖未保存的草稿。
    syncSettingsFromDaemon()
    // D-05：只把 sha 写进 wizard config 不足以起真实测量——daemon 建 job 前要求**已保存**的
    // MicProfile（409 mic_profile_missing）。这里立刻把设备/朝向/校准 sha 提交成 MicProfile。
    if (micDevice.value.trim().length === 0) {
      ElMessage.warning(t('calibV2.micProfileUploadedNoSave'))
    } else {
      await saveMicProfileNow()
    }
  } finally {
    micBusy.value = false
  }
}

const list = computed<CalibrationJobSummary[]>(() => state.jobs?.jobs ?? [])
const activeJob = computed<CalibrationJobSummary | null>(() => list.value.find((job) => isJobActive(job.status)) ?? null)
const lastJob = computed<CalibrationJobSummary | null>(() => list.value.find((job) => !isJobActive(job.status)) ?? null)
/** 详情视角的 job：只有轮询/载入过详情才有 steps/result，列表行不含这些字段。 */
const job = computed<CalibrationJob | null>(() => state.job)
/** 列表里最新的那条（可能只有摘要），用于「有没有任务在跑」的判断。 */
const latest = computed<CalibrationJobSummary | null>(() => activeJob.value ?? lastJob.value)
/** 详情视角的 job 是否仍在跑（详情里的 steps 才有意义）。 */
const running = computed(() => job.value !== null && isJobActive(job.value.status))
/** 页头状态：只要列表里有活跃 job 也算「运行中」（详情没载入时页面不能显示「空闲」）。 */
const anyRunning = computed(() => running.value || activeJob.value !== null)
/**
 * D-14：可取消的 job id —— 详情优先，其次**列表摘要**里的活跃 job。
 *
 * 现场：第 4 步只有一行「正在载入详情」，取消按钮 :disabled="!running"，而 running 依赖详情；
 * 列表里有 running job、详情又没载入时，用户被卡住（无法取消、也没有返回）。
 */
const cancelTargetId = computed<string | null>(() => pickCancelTargetId(job.value, activeJob.value))
const cancelling = ref(false)
const engineTruth = computed(() => (job.value === null ? null : engineTruthOf(job.value.engine)))
/** 软件静音状态：可闻授权这一步必须让用户看到「现在会不会出声」。 */
const muted = computed(() => statusState.data?.state?.muted ?? null)
const jobCount = computed(() => state.jobs?.total ?? list.value.length)

const steps = computed<{ id: Step; n: string; title: string; state: 'done' | 'now' | 'todo' }[]>(() => {
  const now = step.value
  return ([
    { id: 1 as Step, n: 'STEP 1', title: t('calibV2.step.type') },
    { id: 2 as Step, n: 'STEP 2', title: t('calibV2.step.audible') },
    { id: 3 as Step, n: 'STEP 3', title: t('calibV2.step.params') },
    { id: 4 as Step, n: 'STEP 4', title: t('calibV2.step.run') },
    { id: 5 as Step, n: 'STEP 5', title: t('calibV2.step.result') }
  ]).map((item) => ({ ...item, state: item.id < now ? 'done' : item.id === now ? 'now' : 'todo' }))
})

function go(target: Step): void {
  step.value = target
}

/** 「下一步」只在可前进时有效：类型必须是 full（另外两种 daemon 没有）。 */
function next(): void {
  if (step.value === 1) go(2)
  else if (step.value === 2) go(3)
}

/** 开始校准：rt-host 单点测量；audible 必须为 true（daemon 拒绝静默请求）。 */
async function start(): Promise<void> {
  if (starting.value) return
  if (!audible.value) {
    ElMessage.warning(t('calibV2.needAudible'))
    return
  }
  // D-05：MicProfile 未保存时 daemon 必回 409 mic_profile_missing —— 先拦住并说明原因。
  if (micState.phase === 'ready' && !micProfileSaved.value) {
    ElMessage.error(t('calibV2.micProfileRequired'))
    go(3)
    return
  }
  const channels = channelsText.value
    .split(',')
    .map((part) => part.trim())
    .filter((part) => part.length > 0)
    .map((part) => Number(part))
  if (channels.some((value) => !Number.isInteger(value) || value < 0 || value > 21)) {
    ElMessage.error(t('calibV2.badChannels'))
    return
  }
  const level = levelText.value.trim().length === 0 ? null : Number(levelText.value)
  if (level !== null && (!Number.isFinite(level) || level > -1 || level < -60)) {
    ElMessage.error(t('calibV2.badLevel'))
    return
  }
  starting.value = true
  try {
    const result = await createCalibrationRtHostJob({
      audible: true,
      ...(channels.length > 0 ? { channels } : {}),
      ...(level !== null ? { level_dbfs: level } : {})
    })
    if (!result.ok) {
      ElMessage.error(t('calibV2.startFailed', { reason: result.error.detail ?? result.error.code }))
      return
    }
    go(4)
    await loadCalibrationJob(result.value.job_id)
    startCalibrationJobPolling(result.value.job_id)
    ElMessage.success(t('calibV2.started', { id: shortenId(result.value.job_id) }))
  } finally {
    starting.value = false
  }
}

/**
 * 取消进行中的任务（D-14）：用 cancelTargetId（详情 → 列表摘要），详情未载入也能取消；
 * 失败时显示 daemon 原始 code + message。
 */
async function cancel(): Promise<void> {
  const id = cancelTargetId.value
  if (id === null || cancelling.value) return
  cancelling.value = true
  try {
    const result = await cancelCalibrationJob(id)
    if (!result.ok) {
      ElMessage.error(t('calibV2.cancelFailed', { reason: errorReason(result.error) }))
      return
    }
    ElMessage.success(t('calibV2.cancelled'))
    await loadCalibrationJobs()
    // 详情已载入就回读同一 job，避免「已取消」但时间线还停在运行中。
    if (job.value !== null && job.value.id === id) {
      await loadCalibrationJob(id)
    }
  } finally {
    cancelling.value = false
  }
}

/** 重新开始：停轮询、清选择，回到第 1 步；历史 job 仍在下方列表里。 */
function restart(): void {
  stopCalibrationJobPolling()
  audible.value = false
  channelsText.value = ''
  levelText.value = ''
  // 任务名是「本机备忘」，重新开始一个 job 不该把它删掉（用户会以为值又丢了）
  go(1)
}

/** 点历史行：载入详情并跳到结果页（只读回看）。 */
async function openJob(id: string): Promise<void> {
  await loadCalibrationJob(id)
  go(5)
}

/** 向导 gate 事实：device_check / layout_channels 的当前状态（daemon 判定，前端只展示）。 */
const gateFacts = computed(() => {
  const gates = state.wizardState?.steps ?? []
  return ['device_check', 'layout_channels']
    .map((key) => gates.find((gate) => gate.key === key) ?? null)
    .filter((gate): gate is NonNullable<typeof gate> => gate !== null)
})

const planSha = computed(() => statusState.data?.plan?.sha256 ?? null)

async function uploadMeasurementFile(event: Event, role: 'baseline' | 'applied'): Promise<void> {
  const input = event.target as HTMLInputElement
  const file = input.files?.[0] ?? null
  input.value = ''
  if (file === null || offlineBusy.value) return
  offlineBusy.value = true
  try {
    const bytes = await file.arrayBuffer()
    const result = await uploadCalibrationMeasurement({ bytes, filename: file.name, contentType: file.type || 'audio/wav', role })
    if (!result.ok) {
      ElMessage.error(t('calibV2.measureUploadFailed', { reason: result.error.detail ?? result.error.code }))
      return
    }
    if (role === 'baseline') baselineUpload.value = result.value
    else appliedUpload.value = result.value
    ElMessage.success(t('calibV2.measureUploadOk', { sha: result.value.sha256.slice(0, 12) }))
    await saveMeasurementDraft()
  } finally {
    offlineBusy.value = false
  }
}

/** 把两段上传写进向导 measurement 草稿（daemon 会在 state.measurement 里回读）。 */
async function saveMeasurementDraft(): Promise<void> {
  const base = config.value
  if (base === null) return
  const result = await saveCalibrationWizard(base, {
    baseline_upload_id: baselineUpload.value?.upload_id ?? null,
    applied_upload_id: appliedUpload.value?.upload_id ?? null,
    plan_sha: planSha.value
  })
  if (!result.ok) {
    ElMessage.error(t('calibV2.saveFailed', { reason: result.error.detail ?? result.error.code }))
  }
}

/** 离线 job：用两段录音 + 方案 sha 起 compile→levels→closed_loop→bundle，不发声。 */
async function startOffline(): Promise<void> {
  if (offlineBusy.value) return
  const centers = parseCenters()
  const tolerance = Number(toleranceText.value)
  const minBands = Number(minBandsText.value)
  const baseline = baselineUpload.value
  const applied = appliedUpload.value
  const sha = planSha.value
  if (centers === null || baseline === null || applied === null || sha === null) {
    ElMessage.warning(t('calibV2.offlineMissing'))
    return
  }
  offlineBusy.value = true
  try {
    const result = await createCalibrationJob({
      plan_sha: sha,
      baseline_upload_id: baseline.upload_id,
      applied_upload_id: applied.upload_id,
      centers_hz: centers,
      tolerance_db: tolerance,
      min_bands: minBands
    })
    if (!result.ok) {
      ElMessage.error(t('calibV2.startFailed', { reason: result.error.detail ?? result.error.code }))
      return
    }
    go(4)
    await loadCalibrationJob(result.value.job_id)
    startCalibrationJobPolling(result.value.job_id)
    ElMessage.success(t('calibV2.started', { id: shortenId(result.value.job_id) }))
  } finally {
    offlineBusy.value = false
  }
}

onMounted(() => {
  void loadCalibrationJobs()
  void loadCalibrationWizardState()
  void loadCalibrationWizard()
  void refreshStatus()
  // D-05：MicProfile 是真实测量的前置，进页面就回读（未保存时 daemon 给 reasons）。
  void loadMicProfile()
  void loadMicStatus()
})

watch(config, () => syncSettingsFromDaemon(), { immediate: true })

onBeforeUnmount(() => {
  stopCalibrationJobPolling()
})

const summaryFields = computed(() => [
  { key: 'calibV2.jobId', value: job.value === null ? t('calibV2.unknown') : job.value.id },
  { key: 'calibV2.jobKind', value: job.value?.kind ?? t('calibV2.unknown') },
  { key: 'calibV2.colEngine', value: job.value?.engine ?? t('calibV2.unreported') },
  { key: 'calibV2.colStatus', value: job.value?.status ?? t('calibV2.unknown') }
])

function stepNames(): readonly string[] {
  return RT_HOST_JOB_STEP_NAMES
}
</script>

<template>
  <div class="calib-v2">
    <header class="k-pagehead">
      <h1>{{ t('calibV2.title') }}</h1>
      <div class="sub">{{ t('calibV2.sub') }}</div>
      <span class="k-spacer" />
      <span class="k-own" :class="{ 'k-own--readonly': !anyRunning }">
        {{ anyRunning ? t('calibV2.running') : t('calibV2.idle') }}
      </span>
      <RefreshButton :busy="state.jobsPhase === 'loading'" @click="loadCalibrationJobs()" />
    </header>

    <nav class="k-steps" role="list">
      <div v-for="item in steps" :key="item.id" class="k-step" :class="item.state" role="listitem">
        <div class="n">{{ item.n }}</div>
        <div class="t">{{ item.title }}</div>
      </div>
    </nav>

    <!-- 第 1 步 -->
    <section v-if="step === 1" class="k-card">
      <h3>{{ t('calibV2.s1.title') }}</h3>
      <p class="k-small k-dim">{{ t('calibV2.s1.hint') }}</p>
      <div class="k-row chips">
        <span class="k-chip on">{{ t('calibV2.kindFull') }}</span>
        <span class="k-chip off" :title="t('calibV2.retestWhy')">{{ t('calibV2.kindRetest') }}</span>
        <span class="k-chip off" :title="t('calibV2.emperorWhy')">{{ t('calibV2.kindEmperor') }}</span>
      </div>
      <!--
        Job name input (2026-12-13 input audit): the daemon's job creation endpoint has no
        label field, so the old code simply dropped what the user typed (gone after a step
        change or reload = a value that does not stick). It is now an explicit local memo:
        stored in localStorage (survives a reload) and never uploaded.
      -->
      <label class="field">
        <span>{{ t('calibV2.label') }}</span>
        <input
          v-model="label"
          type="text"
          :placeholder="t('calibV2.labelPlaceholder')"
          maxlength="60"
          :aria-describedby="'calibv2-label-note'"
        />
      </label>
      <p id="calibv2-label-note" class="k-small k-dim" data-testid="calibv2-label-note">
        {{ t('calibV2.labelLocalOnly') }}
      </p>
      <p class="k-small k-dim">{{ t('calibV2.s1.targetNote') }}</p>
      <div class="k-row actions">
        <span class="k-spacer" />
        <button class="k-btn primary" type="button" @click="next">{{ t('calibV2.next') }}</button>
      </div>
    </section>

    <!-- 第 2 步 -->
    <section v-else-if="step === 2" class="k-card">
      <h3>{{ t('calibV2.s2.title') }}</h3>
      <p class="k-small k-dim">{{ t('calibV2.s2.hint') }}</p>
      <div class="facts">
        <div>
          <div class="t">{{ t('calibV2.s2.muteNow') }}</div>
          <div class="v">{{ muted === null ? t('calibV2.unreported') : muted ? t('calibV2.muted') : t('calibV2.notMuted') }}</div>
        </div>
        <div>
          <div class="t">{{ t('calibV2.s2.after') }}</div>
          <div class="v">{{ t('calibV2.s2.restore') }}</div>
        </div>
        <div>
          <div class="t">{{ t('calibV2.s2.jobs') }}</div>
          <div class="v">{{ jobCount }}</div>
        </div>
      </div>
      <label class="check">
        <input v-model="audible" type="checkbox" />
        <span>{{ t('calibV2.s2.confirm') }}</span>
      </label>
      <p v-if="activeJob !== null" class="k-small warn">{{ t('calibV2.s2.busy', { id: activeJob.id }) }}</p>
      <div class="k-row actions">
        <button class="k-btn ghost" type="button" @click="go(1)">{{ t('calibV2.back') }}</button>
        <span class="k-spacer" />
        <button class="k-btn primary" type="button" :disabled="!audible" @click="next">{{ t('calibV2.next') }}</button>
      </div>
    </section>

    <!-- 第 3 步 -->
    <section v-else-if="step === 3" class="k-card">
      <h3>{{ t('calibV2.s3.title') }}</h3>
      <p class="k-small k-dim">{{ t('calibV2.s3.hint') }}</p>
      <div v-if="gateFacts.length > 0" class="k-row chips gate-facts">
        <span v-for="gate in gateFacts" :key="gate.key" class="k-chip" :class="{ on: gate.status === 'passed' }" :title="gate.reason ?? ''">
          {{ gate.key }} · {{ gate.status }}
        </span>
      </div>
      <div class="facts">
        <div>
          <div class="t">{{ t('calibV2.s3.stages') }}</div>
          <div class="k-row chips tight">
            <span v-for="name in stepNames()" :key="name" class="k-chip">{{ t('calibration.step.jobNames.' + name) }}</span>
          </div>
        </div>
        <div>
          <div class="t">{{ t('calibV2.s3.estimate') }}</div>
          <div class="v">{{ t('calibV2.unreported') }}</div>
        </div>
      </div>
      <div class="k-row inputs">
        <label class="field">
          <span>{{ t('calibV2.s3.channels') }}</span>
          <input v-model="channelsText" type="text" inputmode="numeric" placeholder="0,1,2" />
        </label>
        <label class="field">
          <span>{{ t('calibV2.s3.level') }}</span>
          <input type="text" inputmode="decimal" :value="levelText" :placeholder="t('calibV2.s3.levelAuto')" @input="onLevelInput" />
        </label>
      </div>
      <details class="settings">
        <summary>{{ t('calibV2.s3.settingsTitle') }}</summary>
        <p class="k-small k-dim">{{ t('calibV2.s3.settingsHint') }}</p>
        <div class="facts">
          <div>
            <div class="t">{{ t('calibV2.s3.micCal') }}</div>
            <div class="v k-mono">{{ config?.mic_cal_filename ?? t('calibV2.unreported') }}</div>
            <div class="k-small k-dim">{{ config?.mic_cal_sha256 === null || config?.mic_cal_sha256 === undefined ? '' : config.mic_cal_sha256.slice(0, 12) }}</div>
          </div>
          <div>
            <div class="t">{{ t('calibV2.s3.orientation') }}</div>
            <select v-model="orientation" class="small-select" @change="markSettingsTouched()">
              <option value="0deg">0°</option>
              <option value="90deg">90°</option>
            </select>
          </div>
          <div>
            <div class="t">{{ t('calibV2.s3.targetMode') }}</div>
            <select v-model="targetMode" class="small-select" @change="markSettingsTouched()">
              <option value="flat">{{ t('calibV2.s3.targetFlat') }}</option>
              <option value="tilt10">{{ t('calibV2.s3.targetTilt') }}</option>
            </select>
          </div>
        </div>
        <div class="k-row inputs">
          <!--
            * 中心频率是一长串逗号数字（默认 30 个）：单行 input 会按内容撑宽并溢出卡片，
            * 所以用 2 行 textarea（可换行、可纵向拉高），并且始终不超过容器宽。
          -->
          <label class="field wide">
            <span>{{ t('calibV2.s3.centers') }}</span>
            <textarea
              v-model="centersText"
              class="centers"
              rows="2"
              inputmode="numeric"
              spellcheck="false"
              autocomplete="off"
              @input="markSettingsTouched()"
            />
          </label>
          <label class="field narrow">
            <span>{{ t('calibV2.s3.tolerance') }}</span>
            <input v-model="toleranceText" type="number" step="0.5" min="0.5" @input="markSettingsTouched()" />
          </label>
          <label class="field narrow">
            <span>{{ t('calibV2.s3.minBands') }}</span>
            <input v-model="minBandsText" type="number" step="1" min="1" @input="markSettingsTouched()" />
          </label>
        </div>
        <div class="k-row actions">
          <button class="k-btn ghost" type="button" :disabled="micBusy" @click="micInput?.click()">
            {{ micBusy ? t('calibV2.s3.uploading') : t('calibV2.s3.micChoose') }}
          </button>
          <input ref="micInput" class="hidden-file" type="file" accept=".txt,.cal,.csv" @change="onMicCalFile" />
          <span class="k-spacer" />
          <button class="k-btn ghost" type="button" :disabled="saving" @click="saveSettings">
            {{ saving ? t('calibV2.saving') : t('calibV2.s3.save') }}
          </button>
        </div>
      </details>

      <div class="mic-profile">
        <div class="k-between">
          <strong>{{ t('calibV2.micProfileTitle') }}</strong>
          <span class="k-small k-dim">
            {{ micProfileSaved ? t('calibV2.micProfileStateSaved') : t('calibV2.micProfileStateMissing') }}
          </span>
        </div>
        <p class="k-small k-dim">{{ t('calibV2.micProfileHint') }}</p>
        <p v-if="micState.profile" class="k-small k-mono mic-profile__saved">
          {{ t('calibV2.micProfileSavedLine', {
            device: micState.profile.device,
            serial: micState.profile.serial,
            orientation: micState.profile.orientation,
            sha: micState.profile.cal_sha256.slice(0, 12)
          }) }}
        </p>
        <p v-else-if="micState.reasons.length > 0" class="k-small warn">
          {{ t('calibV2.micProfileReasons', { reasons: micState.reasons.join('; ') }) }}
        </p>
        <p v-else-if="micState.phase === 'error'" class="k-small warn">
          {{ t('calibV2.micProfileLoadFailed', { reason: errorReason(micState.error) }) }}
        </p>
        <p class="k-small k-dim">
          {{ micDeclaredDevice === null ? t('calibV2.micDeviceUndeclared') : t('calibV2.micDeviceDeclared', { device: micDeclaredDevice }) }}
        </p>
        <div class="k-row inputs">
          <label class="field wide">
            <span>{{ t('calibV2.micDevice') }}</span>
            <input
              v-model="micDevice"
              type="text"
              :placeholder="micDeclaredDevice ?? 'hw:CARD=…'"
              @input="onMicDeviceInput()"
            />
          </label>
          <span class="k-spacer" />
          <button class="k-btn ghost" type="button" :disabled="micSaving" @click="saveMicProfileNow()">
            {{ micSaving ? t('calibV2.micSaving') : t('calibV2.micSave') }}
          </button>
        </div>
      </div>

      <details class="settings offline">
        <summary>{{ t('calibV2.s3.offlineTitle') }}</summary>
        <p class="k-small k-dim">{{ t('calibV2.s3.offlineHint') }}</p>
        <div class="facts">
          <div>
            <div class="t">{{ t('calibV2.s3.planSha') }}</div>
            <div class="v k-mono">{{ planSha === null ? t('calibV2.unreported') : planSha.slice(0, 12) + '…' }}</div>
          </div>
          <div>
            <div class="t">{{ t('calibV2.s3.baseline') }}</div>
            <div class="v k-mono">{{ baselineUpload === null ? t('calibV2.unreported') : baselineUpload.sha256.slice(0, 12) + '…' }}</div>
          </div>
          <div>
            <div class="t">{{ t('calibV2.s3.applied') }}</div>
            <div class="v k-mono">{{ appliedUpload === null ? t('calibV2.unreported') : appliedUpload.sha256.slice(0, 12) + '…' }}</div>
          </div>
        </div>
        <div class="k-row actions">
          <button class="k-btn ghost" type="button" :disabled="offlineBusy" @click="baselineInput?.click()">
            {{ t('calibV2.s3.uploadBaseline') }}
          </button>
          <input ref="baselineInput" class="hidden-file" type="file" accept=".wav,audio/wav" @change="uploadMeasurementFile($event, 'baseline')" />
          <button class="k-btn ghost" type="button" :disabled="offlineBusy" @click="appliedInput?.click()">
            {{ t('calibV2.s3.uploadApplied') }}
          </button>
          <input ref="appliedInput" class="hidden-file" type="file" accept=".wav,audio/wav" @change="uploadMeasurementFile($event, 'applied')" />
          <span class="k-spacer" />
          <button class="k-btn primary" type="button" :disabled="offlineBusy" @click="startOffline">
            {{ t('calibV2.s3.startOffline') }}
          </button>
        </div>
      </details>

      <div class="k-row actions">
        <button class="k-btn ghost" type="button" @click="go(2)">{{ t('calibV2.back') }}</button>
        <span class="k-spacer" />
        <button
          class="k-btn primary"
          type="button"
          :disabled="starting || (micState.phase === 'ready' && !micProfileSaved)"
          :title="micState.phase === 'ready' && !micProfileSaved ? t('calibV2.micProfileRequired') : undefined"
          @click="start"
        >
          {{ starting ? t('calibV2.starting') : t('calibV2.s3.start') }}
        </button>
      </div>
      <p v-if="micState.phase === 'ready' && !micProfileSaved" class="k-small warn mic-profile__required">
        {{ t('calibV2.micProfileRequired') }}
      </p>
    </section>

    <!-- 第 4 步 -->
    <section v-else-if="step === 4" class="k-card">
      <div class="k-between">
        <h3>{{ t('calibV2.s4.title') }}</h3>
        <span class="k-small k-dim">{{ job?.status ?? latest?.status ?? t('calibV2.unknown') }}</span>
      </div>
      <p class="k-small k-dim">{{ t('calibV2.s4.hint') }}</p>

      <p v-if="job === null" class="k-small k-dim">{{ latest === null ? t('calibV2.s4.noJob') : t('calibV2.s4.loadingDetail', { id: latest.id }) }}</p>
      <template v-else>
        <JobTimeline :steps="job.steps" :truth="engineTruth ?? 'unreported'" />
        <p class="k-small k-dim">{{ t('calibV2.s4.singlePoint') }}</p>
      </template>

      <!-- D-14：取消/返回不依赖详情是否载入（取消用 cancelTargetId：详情 → 列表摘要）。 -->
      <div class="k-row actions">
        <button class="k-btn ghost" type="button" @click="go(3)">{{ t('calibV2.back') }}</button>
        <span class="k-spacer" />
        <button
          class="k-btn danger"
          type="button"
          :disabled="cancelTargetId === null || cancelling"
          :title="cancelTargetId === null ? t('calibV2.s4.nothingRunning') : undefined"
          @click="cancel"
        >
          {{ cancelling ? t('common.loading') : t('calibV2.cancel') }}
        </button>
        <button
          class="k-btn primary"
          type="button"
          :disabled="job === null || running"
          @click="go(5)"
        >
          {{ t('calibV2.s4.toResult') }}
        </button>
      </div>
    </section>

    <!-- 第 5 步 -->
    <section v-else class="k-card">
      <div class="k-between">
        <h3>{{ t('calibV2.s5.title') }}</h3>
        <span class="k-small k-dim">{{ t('calibV2.s5.hint') }}</span>
      </div>
      <p v-if="job === null" class="k-small k-dim">{{ t('calibV2.s4.noJob') }}</p>
      <template v-else>
        <div class="facts">
          <div v-for="field in summaryFields" :key="field.key">
            <div class="t">{{ t(field.key) }}</div>
            <div class="v k-mono">{{ field.value }}</div>
          </div>
        </div>
        <JobResultPanel :job="job" :show-design="true" />
        <ApplyPanel :job="job" :before-plan="null" />
        <div class="k-row actions">
          <button class="k-btn ghost" type="button" @click="restart">{{ t('calibV2.s5.restart') }}</button>
        </div>
      </template>
    </section>

    <section class="k-card history">
      <details>
        <summary>{{ t('calibV2.history', { count: jobCount }) }}</summary>
        <p v-if="list.length === 0" class="k-small k-dim">{{ t('calibV2.historyEmpty') }}</p>
        <table v-else class="k-table">
          <thead>
            <tr>
              <th>{{ t('calibV2.colId') }}</th>
              <th>{{ t('calibV2.jobKind') }}</th>
              <th>{{ t('calibV2.colStatus') }}</th>
              <th>{{ t('calibV2.colCreated') }}</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="entry in list" :key="entry.id" class="rowlink" @click="openJob(entry.id)">
              <td class="k-mono">{{ shortenId(entry.id) }}</td>
              <td>{{ entry.kind }}</td>
              <td>{{ entry.status }}</td>
              <td class="k-mono">{{ entry.created_at === null ? t('calibV2.unknown') : entry.created_at.replace('T', ' ').slice(5, 16) }}</td>
            </tr>
          </tbody>
        </table>
      </details>
    </section>
  </div>
</template>

<style scoped>
.mic-profile {
  margin-top: 12px;
  padding: 12px;
  border: 1px solid var(--khaen-border);
  border-radius: 12px;
  display: flex;
  flex-direction: column;
  gap: 6px;
}
.mic-profile__saved { overflow-wrap: anywhere; }
.mic-profile__required { margin-top: 6px; }

.hidden-file { display: none; }

/* 文本字段一律不超过容器：窄屏下由全局 :where(input/textarea) 规则兜底，
 * 这里把「内容宽」改成「容器宽」，长逗号列表才不会把卡片顶开。 */
.field input,
.field textarea {
  max-width: 100%;
  min-width: 0;
}
.field.wide {
  flex: 1 1 240px;
  min-width: 0;
}
.field.wide input,
.field.wide textarea {
  width: 100%;
}
.field textarea {
  padding: 9px 12px;
  border-radius: 9px;
  border: 1px solid var(--khaen-border);
  background: var(--khaen-bg);
  color: var(--khaen-text);
  font-family: var(--khaen-font-mono);
  font-size: 12px;
  line-height: 1.45;
  resize: vertical;
}

.calib-v2 { display: flex; flex-direction: column; gap: 14px; }
.k-steps { display: grid; grid-template-columns: repeat(5, minmax(0, 1fr)); gap: 10px; }
.k-step {
  border: 1px solid var(--khaen-border);
  border-radius: 12px;
  background: var(--khaen-panel);
  padding: 10px 12px;
}
.k-step .n { font-size: 10px; letter-spacing: .08em; color: var(--khaen-text-muted); }
.k-step .t { font-size: 13px; color: var(--khaen-text); margin-top: 2px; }
.k-step.now { border-color: var(--khaen-ok-line); box-shadow: inset 0 0 0 1px var(--khaen-ok-line); }
.k-step.done .n { color: var(--khaen-success); }
.k-step.now .t { color: var(--khaen-ok-text); }
h3 { margin: 0 0 4px; font-size: 15px; }
.chips { gap: 8px; margin-top: 10px; flex-wrap: wrap; }
.chips.tight { margin-top: 6px; }
.k-chip { border: 1px solid var(--khaen-border); border-radius: 999px; padding: 4px 10px; font-size: 12px; color: var(--khaen-text-secondary); }
.k-chip.on { border-color: var(--khaen-ok-line); background: var(--khaen-ok-bg); color: var(--khaen-ok-text); }
.k-chip.off { opacity: .45; cursor: not-allowed; }
.field { display: flex; flex-direction: column; gap: 6px; margin-top: 14px; font-size: 12px; color: var(--khaen-text-secondary); }
.field input {
  width: 260px; padding: 9px 12px; border-radius: 9px;
  border: 1px solid var(--khaen-border); background: var(--khaen-bg); color: var(--khaen-text);
  font-family: var(--khaen-font-mono);
}
.inputs { gap: 16px; flex-wrap: wrap; }
.facts { display: grid; grid-template-columns: repeat(auto-fit, minmax(180px, 1fr)); gap: 12px; margin: 14px 0; }
.facts .t { font-size: 11px; color: var(--khaen-text-muted); }
.facts .v { font-size: 13px; color: var(--khaen-text); margin-top: 2px; word-break: break-all; }
.check { display: flex; align-items: center; gap: 10px; font-size: 13px; color: var(--khaen-text-secondary); }
.actions { margin-top: 18px; }
.warn { color: var(--khaen-warning); }
.history summary { cursor: pointer; font-size: 13px; color: var(--khaen-text-secondary); }
.history table { margin-top: 10px; }
.rowlink { cursor: pointer; }
@media (max-width: 767px) {
  .k-steps { grid-template-columns: repeat(2, minmax(0, 1fr)); }
  .field input { width: 100%; }
}
</style>
