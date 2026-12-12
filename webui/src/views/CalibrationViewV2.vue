<script setup lang="ts">
/**
 * 校准页四步重写（D-034）第 1 期：
 *   第 1 步 测量（只录，single_point_measure job，真实后端状态 + report.json 产物摘要）
 *   第 2 步 按组目标曲线（组来自 GET /groups，画板可拖动 + 键盘，保存/读取/新版本走 target-curves CRUD）
 *   第 3/4 步 占位（写清缺什么，不放任何假按钮）
 *
 * 旧页 CalibrationView.vue 按 D-029 保留，路由见 router/index.ts（/calibration/legacy）。
 *
 * 数据纪律（D-008 / D-031 / D-034）：
 * - 测量进度/阶段/产物摘要全部来自后端 job 与 report.json；progress=null 时写「未上报」，不画假进度；
 * - 组不硬编码，直接渲染 /groups 的 groups/reasons；
 * - 曲线保存后以服务端回执回填（id/sha/boost/coverage），并把 E_TARGET_CURVE_INVALID 的
 *   details.reason/field/detail 原样展开展示；
 * - 第 3/4 步没有端点就只写缺什么，不放保存/应用按钮。
 */
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { ElMessage } from 'element-plus'
import PageHeader from '@/components/PageHeader.vue'
import RefreshButton from '@/components/RefreshButton.vue'
import CalibV3CurveBoard from '@/components/calibration/CalibV3CurveBoard.vue'
import type { CalibrationErrorInfo, CalibrationJob } from '@/api/calibration'
import type { CalibV3CurvePoint } from '@/api/calibV3'
import {
  CALIB_V3_STEPS,
  buildMeasureRequest,
  calibV3Controller,
  calibV3State,
  draftIsVersionOfCurrent,
  loadCalibV3Page,
  stopCalibV3Polling,
  type CalibV3Step
} from '@/stores/calibV3'
import { CURVE_GRID_HZ } from '@/components/calibration/calibV3Curve'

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
}

/* ------------------------------------------------------------ 第 1 步测量 */

const projectValid = computed(() => state.project.trim().length === 0 || /^[A-Za-z0-9_-]{1,64}$/.test(state.project.trim()))
const measureCheck = computed(() =>
  buildMeasureRequest({
    audible: state.audible,
    project: state.project,
    channelsText: state.channelsText,
    levelText: state.levelText,
    sampleRate: state.sampleRate
  })
)
const measureActive = computed(() => {
  const status = state.measure.job?.status
  return state.measure.polling || status === 'queued' || status === 'running' || state.measure.starting
})
const canStartMeasure = computed(
  () => state.audible && projectValid.value && measureCheck.value.ok && !measureActive.value && !state.measure.cancelling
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

function capNumber(value: number | null): string {
  return value === null ? t('calibV3.notReported') : String(value)
}

function capRate(value: number | null): string {
  return value === null ? t('calibV3.notReported') : String(value) + ' Hz'
}

function errorLine(error: CalibrationErrorInfo | null): string {
  if (error === null) return ''
  return error.detail === undefined || error.detail.length === 0 ? error.code : error.code + ' · ' + error.detail
}

function jobErrorLine(job: CalibrationJob | null): string {
  if (job === null || job.error === null) return ''
  return job.error.code + ' · ' + job.error.message
}

async function startMeasure(): Promise<void> {
  localMeasureError.value = null
  const check = measureCheck.value
  if (!check.ok) {
    localMeasureError.value = t(check.reasonKey)
    return
  }
  const result = await calibV3Controller.startMeasurement()
  if (result.ok) {
    ElMessage.success(t('calibV3.step1.job') + ' ' + result.value.job_id)
    return
  }
  const detail = result.error.detail ?? ''
  localMeasureError.value = detail.startsWith('calibV3.') ? t(detail) : errorLine(result.error)
}

async function cancelMeasure(): Promise<void> {
  const result = await calibV3Controller.cancelMeasurement()
  if (!result.ok) localMeasureError.value = errorLine(result.error)
}

function clearMeasure(): void {
  localMeasureError.value = null
  calibV3Controller.clearMeasurement()
}

function onSampleRateChange(event: Event): void {
  const value = (event.target as HTMLSelectElement).value
  state.sampleRate = value === '' ? null : Number(value)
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

async function refreshGroupsAndCurves(): Promise<void> {
  await loadCalibV3Page()
}

async function loadCurve(id: string): Promise<void> {
  const result = await calibV3Controller.loadCurve(id)
  if (result.ok) ElMessage.success(t('calibV3.step2.loaded', { id: shortId(result.value.id) }))
}

async function saveCurve(): Promise<void> {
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
    ElMessage.success(t('calibV3.step2.deleted', { id: shortId(id) }))
    return
  }
  if (state.curve.error !== null) ElMessage.error(errorLine(state.curve.error))
}

function newCurve(): void {
  calibV3Controller.newCurve()
}

function resetFlat(): void {
  calibV3Controller.resetToFlat()
}

/* -------------------------------------------------------------- 生命周期 */

onMounted(() => {
  void loadCalibV3Page()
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
        <RefreshButton :busy="state.groupsPhase === 'loading' || state.curvesPhase === 'loading'" @click="refreshGroupsAndCurves" />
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
      <p class="k-small k-dim">{{ t('calibV3.step1.hint') }}</p>

      <div class="c3-warn" role="alert">
        <strong>{{ t('calibV3.step1.safetyTitle') }}</strong>
        <p>{{ t('calibV3.step1.safetyBody') }}</p>
      </div>

      <div class="c3-fields">
        <label class="c3-field">
          <span>{{ t('calibV3.step1.project') }}</span>
          <input v-model="state.project" class="c3-project" type="text" maxlength="64" autocomplete="off" spellcheck="false" />
        </label>
        <label class="c3-field">
          <span>{{ t('calibV3.step1.point') }}</span>
          <input class="c3-point" type="text" :value="t('calibV3.step1.pointUnavailable')" readonly disabled />
        </label>
        <label class="c3-field">
          <span>{{ t('calibV3.step1.channels') }}</span>
          <input v-model="state.channelsText" class="c3-channels" type="text" inputmode="numeric" placeholder="0,1,2" autocomplete="off" />
        </label>
        <label class="c3-field">
          <span>{{ t('calibV3.step1.level') }}</span>
          <input v-model="state.levelText" class="c3-level" type="number" min="-60" max="-1" step="1" autocomplete="off" />
        </label>
        <label class="c3-field">
          <span>{{ t('calibV3.step1.sampleRate') }}</span>
          <select class="c3-rate" :value="state.sampleRate === null ? '' : String(state.sampleRate)" @change="onSampleRateChange">
            <option value="">{{ t('calibV3.step1.sampleRateTool') }}</option>
            <option v-for="rate in sampleRateOptions" :key="rate" :value="String(rate)">{{ rate }} Hz</option>
          </select>
        </label>
      </div>
      <p class="k-small k-dim">{{ t('calibV3.step1.projectHint') }}</p>
      <p v-if="!projectValid" class="c3-error" role="alert">{{ t('calibV3.step1.projectInvalid') }}</p>
      <p class="k-small k-dim">{{ t('calibV3.step1.channelsHint') }} {{ t('calibV3.step1.levelHint') }}</p>
      <p class="k-small k-dim">{{ t('calibV3.step1.pointUnavailableWhy') }}</p>

      <label class="c3-check">
        <input v-model="state.audible" class="c3-audible" type="checkbox" />
        <span>{{ t('calibV3.step1.audibleLabel') }}</span>
      </label>
      <p v-if="!state.audible" class="k-small warn">{{ t('calibV3.step1.audibleRequired') }}</p>

      <div class="k-row actions">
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
      <p v-if="localMeasureError" class="c3-error" role="alert">{{ localMeasureError }}</p>
      <div v-if="state.measure.jobError" class="c3-error" role="alert">
        <span class="k-mono">{{ errorLine(state.measure.jobError) }}</span>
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

        <p v-if="jobErrorLine(state.measure.job) !== ''" class="c3-error" role="alert">
          <span class="k-mono">{{ jobErrorLine(state.measure.job) }}</span>
        </p>
        <p v-if="state.measure.phase === 'failed'" class="k-small k-dim">{{ t('calibV3.step1.failedHint') }}</p>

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
        <p v-if="state.groupsError !== null" class="c3-error k-mono">{{ errorLine(state.groupsError) }}</p>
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
              <input v-model.number="state.curve.maxBoostDb" class="c3-maxboost" type="number" min="0" max="18" step="0.5" />
            </label>
            <p class="k-small k-dim">{{ t('calibV3.step2.maxBoostHint') }}</p>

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
                {{ state.curve.saving ? t('calibV3.step2.saving') : savingVersion ? t('calibV3.step2.saveVersion') : t('calibV3.step2.save') }}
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
              <span class="k-mono">{{ errorLine(state.curve.error) }}</span>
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
          <p v-for="entry in detailReasons" :key="entry[0]" class="k-small warn k-mono">
            {{ entry[0] }}: {{ entry[1] }}
          </p>
        </div>

        <section class="c3-curves">
          <div class="k-between">
            <h4>{{ t('calibV3.step2.curvesTitle') }}</h4>
            <span class="k-small k-dim">{{ state.curves?.total ?? 0 }}</span>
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
            <span class="k-mono">{{ errorLine(state.curvesError) }}</span>
          </p>
        </section>
      </template>
    </section>

    <!-- 第 3 步：求解（占位，写清缺什么） -->
    <section v-else-if="state.step === 3" class="k-card c3-panel c3-placeholder" data-testid="placeholder-solve">
      <h3>{{ t('calibV3.step3.title') }}</h3>
      <p class="k-small k-dim">{{ t('calibV3.step3.hint') }}</p>
      <div class="c3-warn" role="alert">
        <strong>{{ t('calibV3.step3.missingTitle') }}</strong>
        <ul>
          <li>{{ t('calibV3.step3.missing1') }}</li>
          <li>{{ t('calibV3.step3.missing2') }}</li>
          <li>{{ t('calibV3.step3.missing3') }}</li>
        </ul>
      </div>
      <p class="k-small k-dim c3-nobutton-note" data-testid="placeholder-solve-note">{{ t('calibV3.step3.noButtons') }}</p>
    </section>

    <!-- 第 4 步：对比/应用（占位，写清缺什么） -->
    <section v-else class="k-card c3-panel c3-placeholder" data-testid="placeholder-compare">
      <h3>{{ t('calibV3.step4.title') }}</h3>
      <p class="k-small k-dim">{{ t('calibV3.step4.hint') }}</p>
      <div class="c3-warn" role="alert">
        <strong>{{ t('calibV3.step4.missingTitle') }}</strong>
        <ul>
          <li>{{ t('calibV3.step4.missing1') }}</li>
          <li>{{ t('calibV3.step4.missing2') }}</li>
          <li>{{ t('calibV3.step4.missing3') }}</li>
        </ul>
      </div>
      <p class="k-small k-dim c3-nobutton-note" data-testid="placeholder-compare-note">{{ t('calibV3.step4.noButtons') }}</p>
    </section>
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

.c3-reason-list {
  margin: 0;
  padding-left: 18px;
  font-size: 12px;
  line-height: 1.5;
  overflow-wrap: anywhere;
}

.c3-placeholder {
  gap: 12px;
}

.c3-nobutton-note {
  margin: 0;
  padding: 8px 10px;
  border: 1px dashed var(--khaen-border-strong);
  border-radius: 8px;
}

@media (max-width: 900px) {
  .c3-curve-grid {
    grid-template-columns: minmax(0, 1fr);
  }
}

@media (max-width: 640px) {
  .c3-steps {
    grid-template-columns: repeat(2, minmax(0, 1fr));
  }

  .c3-reject__list {
    grid-template-columns: minmax(0, 1fr);
    gap: 2px;
  }
}
</style>
