<script setup lang="ts">
/**
 * 系统页「一键更新」卡片（T48）。
 *
 * 数据：GET /api/update/status（任务进行中 1.5 s 轮询到终态）；动作：check / apply / rollback。
 * 纪律：
 * - 按钮能不能点由 updateGates()（metaOpState 风格的能力门禁）决定，不能点时把 daemon 原文
 *   原因写在按钮下方，不靠「点一次被 4xx 学到」；
 * - 进度条只画后端给的 job.progress（+ 后端 step_label），**不做本地动画/插值**；
 * - 失败原样显示 daemon 的 code + message（不替换成「未知错误」）；
 * - 成功后提示刷新页面（刷新前在卡片里写明会丢失未保存内容）。
 * - 一键更新 / 回滚会下载、切换版本并重启服务（期间音频中断若干秒）：单击只摆统一确认框
 *   （T402，ConfirmDialog + useConfirmGate），确认后才发一次写请求；只读的「检查更新」不弹确认。
 */
import { computed, onMounted, onUnmounted } from 'vue'
import { useI18n } from 'vue-i18n'
import ConfirmDialog from '@/components/common/ConfirmDialog.vue'
import { useConfirmGate } from '@/components/common/useConfirmGate'
import { updateConfirm } from '@/components/common/confirmGate'
import {
  applyUpdate,
  checkForUpdate,
  formatUpdateError,
  rollbackUpdate,
  startUpdatePolling,
  stopUpdatePolling,
  updateState
} from '@/stores/update'
import {
  jobProgressPercent,
  shouldPromptReload,
  stepLabelKey,
  updateAvailable,
  updateGates,
  type UpdateBlockReason
} from './updateGate'

const { t } = useI18n({ useScope: 'global' })

const status = computed(() => updateState.data)
const job = computed(() => status.value?.job ?? null)
const latest = computed(() => status.value?.latest ?? null)
const gates = computed(() =>
  updateGates({
    status: status.value,
    loading: updateState.phase === 'loading',
    action: updateState.action
  })
)

const currentVersion = computed(() => status.value?.current.version ?? t('update.unknown'))
const commitText = computed(() => {
  const commit = status.value?.current.commit ?? null
  return commit === null ? null : t('update.commit') + ' ' + commit.slice(0, 12)
})
const checkedAtText = computed(() => status.value?.checked_at ?? t('update.neverChecked'))
const latestText = computed(() => latest.value?.version ?? t('update.unknown'))
const latestHint = computed(() => {
  if (latest.value === null) {
    return null
  }
  if (updateAvailable(status.value)) {
    return t('update.newerAvailable', { version: latest.value.version })
  }
  return t('update.upToDate')
})
const publishedText = computed(() => {
  const value = latest.value?.published_at ?? null
  return value === null ? null : t('update.publishedAt') + ' ' + value
})

const stepText = computed(() => {
  const current = job.value
  if (current === null) {
    return null
  }
  const key = stepLabelKey(current.step)
  return key === null ? current.step : t(key)
})
const progressPercent = computed(() => jobProgressPercent(job.value))
const progressText = computed(() => {
  const percent = progressPercent.value
  if (percent === null) {
    return t('update.progressUnknown')
  }
  return t('update.jobProgress') + ' ' + String(percent) + '%'
})
const backendStepLabel = computed(() => {
  const text = job.value?.step_label ?? ''
  return text.length === 0 ? null : text
})
const jobStartedText = computed(() => job.value?.started_at ?? null)
const jobEndedText = computed(() => job.value?.ended_at ?? null)
const jobRollbackText = computed(() => {
  const attempt = job.value?.rollback ?? null
  if (attempt === null) {
    return null
  }
  const parts: string[] = [t('update.jobRollback')]
  if (attempt.target_version !== null) {
    parts.push(attempt.target_version)
  }
  if (attempt.ok === true) {
    parts.push(t('update.rollbackSucceeded'))
  } else if (attempt.ok === false) {
    parts.push(t('update.rollbackFailed'))
  }
  if (attempt.error !== null) {
    parts.push(attempt.error.code + ' · ' + attempt.error.message)
  }
  return parts.join(' · ')
})
const reloadPrompt = computed(() =>
  shouldPromptReload(job.value, status.value?.current.version ?? null)
)
const successVersion = computed(() => job.value?.target_version ?? latest.value?.version ?? t('update.unknown'))
const autoRollbackText = computed(() => {
  if (status.value === null) {
    return null
  }
  return status.value.auto_rollback ? t('update.autoRollbackOn') : t('update.autoRollbackOff')
})

function gateText(reason: UpdateBlockReason | null): string | null {
  if (reason === null) {
    return null
  }
  switch (reason.kind) {
    case 'disabled':
      return reason.detail === null
        ? t('update.gate.disabledNoReason')
        : t('update.gate.disabled', { reason: reason.detail })
    case 'unsupported':
      return reason.detail === null
        ? t('update.gate.unsupportedNoReason')
        : t('update.gate.unsupported', { reason: reason.detail })
    case 'busy':
      if (reason.detail === 'applying') {
        return t('update.gate.busyApplying')
      }
      if (reason.detail === 'rolling_back') {
        return t('update.gate.busyRollingBack')
      }
      return t('update.gate.busy', { step: reason.detail ?? t('update.unknown') })
    case 'checking':
      return t('update.gate.busyChecking')
    case 'no_latest':
      return t('update.gate.noLatest')
    case 'no_update':
      return t('update.gate.noUpdate')
    case 'no_rollback':
      return reason.detail === null
        ? t('update.gate.noRollback')
        : t('update.gate.noRollbackReason', { reason: reason.detail })
    case 'unknown':
      return t('update.gate.unknown')
    default:
      return null
  }
}

const checkReason = computed(() => gateText(gates.value.check.reason))
const applyReason = computed(() => gateText(gates.value.apply.reason))
const rollbackReason = computed(() => gateText(gates.value.rollback.reason))

const disabledBanner = computed(() => {
  const current = status.value
  if (current === null || current.enabled) {
    return null
  }
  return current.disabled_reason === null
    ? t('update.disabledBannerNoReason')
    : t('update.disabledBanner', { reason: current.disabled_reason })
})

const loadErrorText = computed(() => {
  const formatted = formatUpdateError(updateState.error)
  return formatted === null ? null : t('update.loadFailed', { reason: formatted })
})

const actionErrorText = computed(() => {
  const formatted = formatUpdateError(updateState.actionError)
  if (formatted === null) {
    return null
  }
  switch (updateState.actionErrorAction) {
    case 'checking':
      return t('update.checkFailed', { reason: formatted })
    case 'rolling_back':
      return t('update.rollbackFailedAction', { reason: formatted })
    default:
      return t('update.applyFailed', { reason: formatted })
  }
})

const jobErrorText = computed(() => {
  const error = job.value?.error ?? null
  return error === null ? null : error.code + ' · ' + error.message
})

const checkLabel = computed(() =>
  updateState.action === 'checking' ? t('update.checking') : t('update.check')
)
const applyLabel = computed(() =>
  updateState.action === 'applying' ? t('update.applying') : t('update.apply')
)
const rollbackLabel = computed(() =>
  updateState.action === 'rolling_back' ? t('update.rollingBack') : t('update.rollback')
)

/* ------------------------------------------ 更新 / 回滚的二次确认门（T402） */

/** 一键更新的确认门：单击只摆确认框（不下载、不切版本、不重启），确认后才执行一次。 */
const {
  prompt: applyConfirm,
  running: applyConfirmRunning,
  ask: askApplyConfirm,
  approve: approveApplyConfirm,
  cancel: cancelApplyConfirm
} = useConfirmGate<null>(async () => {
  await runApply()
})

/** 回滚的确认门：单击只摆确认框，确认后才执行一次。 */
const {
  prompt: rollbackConfirm,
  running: rollbackConfirmRunning,
  ask: askRollbackConfirm,
  approve: approveRollbackConfirm,
  cancel: cancelRollbackConfirm
} = useConfirmGate<null>(async () => {
  await runRollback()
})

/** 检查更新是只读检查：直接发请求，不弹确认框。 */
function onCheck(): void {
  void checkForUpdate()
}
/** 一键更新：单击只摆确认框；确认前的点击不会发 POST /api/update/apply。 */
function onApply(): void {
  askApplyConfirm(updateConfirm(t, { action: 'apply' }), null)
}
/** 回滚：单击只摆确认框；确认前的点击不会发 POST /api/update/rollback。 */
function onRollback(): void {
  askRollbackConfirm(updateConfirm(t, { action: 'rollback' }), null)
}
/** 确认后才真正发请求；失败由 store 记到 actionError（daemon 原始 code + message），页面原样显示。 */
async function runApply(): Promise<void> {
  await applyUpdate()
}
async function runRollback(): Promise<void> {
  await rollbackUpdate()
}
function reloadPage(): void {
  window.location.reload()
}

onMounted(() => {
  void startUpdatePolling()
})
onUnmounted(() => {
  stopUpdatePolling()
})
</script>

<template>
  <section class="k-card update-card" data-testid="update-card">
    <div class="k-between">
      <h3>{{ t('update.title') }}</h3>
      <span class="k-small k-dim">/api/update/status</span>
    </div>
    <p class="k-small k-dim">{{ t('update.sub') }}</p>

    <p v-if="disabledBanner !== null" class="k-small warn" role="status" data-testid="update-disabled">
      {{ disabledBanner }}
    </p>
    <p v-if="loadErrorText !== null" class="k-small warn" role="alert" data-testid="update-load-error">
      {{ loadErrorText }}
    </p>

    <div class="facts">
      <div>
        <div class="t">{{ t('update.current') }}</div>
        <div class="v k-mono" data-testid="update-current">{{ currentVersion }}</div>
        <div v-if="commitText !== null" class="k-small k-dim">{{ commitText }}</div>
      </div>
      <div>
        <div class="t">{{ t('update.checkedAt') }}</div>
        <div class="v" data-testid="update-checked-at">{{ checkedAtText }}</div>
      </div>
      <div>
        <div class="t">{{ t('update.latest') }}</div>
        <div class="v k-mono" data-testid="update-latest">{{ latestText }}</div>
        <div v-if="latestHint !== null" class="k-small k-dim" data-testid="update-latest-hint">{{ latestHint }}</div>
        <div v-if="publishedText !== null" class="k-small k-dim">{{ publishedText }}</div>
      </div>
    </div>

    <div class="k-row actions">
      <button
        class="k-btn ghost"
        type="button"
        data-testid="update-check"
        :disabled="!gates.check.enabled"
        @click="onCheck"
      >
        {{ checkLabel }}
      </button>
      <button
        class="k-btn"
        type="button"
        data-testid="update-apply"
        :disabled="!gates.apply.enabled"
        @click="onApply"
      >
        {{ applyLabel }}
      </button>
      <button
        class="k-btn ghost"
        type="button"
        data-testid="update-rollback"
        :disabled="!gates.rollback.enabled"
        @click="onRollback"
      >
        {{ rollbackLabel }}
      </button>
    </div>
    <p v-if="checkReason !== null && !gates.check.enabled" class="k-small k-dim" data-testid="update-check-reason">
      {{ checkReason }}
    </p>
    <p v-if="applyReason !== null && !gates.apply.enabled" class="k-small k-dim" data-testid="update-apply-reason">
      {{ applyReason }}
    </p>
    <p v-if="rollbackReason !== null && !gates.rollback.enabled" class="k-small k-dim" data-testid="update-rollback-reason">
      {{ rollbackReason }}
    </p>

    <div v-if="job !== null" class="job" data-testid="update-job">
      <div class="k-between">
        <span class="k-small">{{ t('update.jobTitle') }} · <span class="k-mono">{{ job.id }}</span></span>
        <span class="k-small k-mono" data-testid="update-job-step">{{ stepText }}</span>
      </div>
      <div
        class="progress"
        role="progressbar"
        aria-valuemin="0"
        aria-valuemax="100"
        :aria-valuenow="progressPercent ?? 0"
        :aria-valuetext="progressText"
        data-testid="update-progress"
      >
        <div class="bar" :style="{ width: String(progressPercent ?? 0) + '%' }" />
      </div>
      <p class="k-small" data-testid="update-progress-text">{{ progressText }}</p>
      <p v-if="backendStepLabel !== null" class="k-small k-dim" data-testid="update-step-label">
        {{ t('update.jobBackendText') }}: {{ backendStepLabel }}
      </p>
      <p v-if="jobStartedText !== null" class="k-small k-dim">
        {{ t('update.jobStarted') }} {{ jobStartedText }}
      </p>
      <p v-if="jobEndedText !== null" class="k-small k-dim">
        {{ t('update.jobEnded') }} {{ jobEndedText }}
      </p>
      <p v-if="jobErrorText !== null" class="k-small warn" role="alert" data-testid="update-job-error">
        {{ jobErrorText }}
      </p>
      <p v-if="jobRollbackText !== null" class="k-small" data-testid="update-job-rollback">
        {{ jobRollbackText }}
      </p>
    </div>
    <p v-else class="k-small k-dim">{{ t('update.noJob') }}</p>

    <p v-if="actionErrorText !== null" class="k-small warn" role="alert" data-testid="update-action-error">
      {{ actionErrorText }}
    </p>

    <div v-if="reloadPrompt" class="success" data-testid="update-success">
      <p class="k-small"><strong>{{ t('update.successTitle', { version: successVersion }) }}</strong></p>
      <p class="k-small">{{ t('update.successHint') }}</p>
      <button class="k-btn" type="button" data-testid="update-reload" @click="reloadPage">
        {{ t('update.reload') }}
      </button>
    </div>

    <details v-if="latest?.notes" class="notes">
      <summary class="k-small">{{ t('update.notes') }}</summary>
      <pre class="k-small">{{ latest.notes }}</pre>
    </details>
    <p class="k-small k-dim">{{ t('update.cardHint') }}</p>
    <p v-if="autoRollbackText !== null" class="k-small k-dim">{{ autoRollbackText }}</p>

    <!-- 二次确认（T402）：一键更新会下载/校验/切版本并重启服务；回滚会切回上一版并重启。 -->
    <ConfirmDialog
      :open="applyConfirm !== null"
      :title="applyConfirm?.title ?? ''"
      :message="applyConfirm?.message ?? ''"
      :ok-label="applyConfirm?.ok ?? ''"
      :cancel-label="t('confirmGate.cancel')"
      :busy="applyConfirmRunning"
      @confirm="approveApplyConfirm"
      @cancel="cancelApplyConfirm"
    />
    <ConfirmDialog
      :open="rollbackConfirm !== null"
      :title="rollbackConfirm?.title ?? ''"
      :message="rollbackConfirm?.message ?? ''"
      :ok-label="rollbackConfirm?.ok ?? ''"
      :cancel-label="t('confirmGate.cancel')"
      :busy="rollbackConfirmRunning"
      @confirm="approveRollbackConfirm"
      @cancel="cancelRollbackConfirm"
    />
  </section>
</template>

<style scoped>
.update-card h3 { margin: 0 0 8px; font-size: 15px; }
.facts { display: grid; grid-template-columns: repeat(3, minmax(0, 1fr)); gap: 12px; margin: 12px 0; }
.facts .t { font-size: 11px; color: var(--khaen-text-muted); }
.facts .v { font-size: 14px; color: var(--khaen-text); word-break: break-all; }
.actions { gap: 10px; margin-bottom: 8px; }
.job { border: 1px solid var(--khaen-border); border-radius: 10px; padding: 10px 12px; margin: 10px 0; }
.progress { height: 6px; border-radius: 999px; background: var(--khaen-border); overflow: hidden; margin: 8px 0; }
.progress .bar { height: 100%; background: var(--khaen-ok-line); transition: width 120ms linear; }
.success { border: 1px solid var(--khaen-ok-line); background: var(--khaen-ok-bg); color: var(--khaen-ok-text); border-radius: 10px; padding: 10px 12px; margin: 10px 0; display: flex; flex-direction: column; gap: 6px; align-items: flex-start; }
.notes pre { white-space: pre-wrap; max-height: 200px; overflow: auto; margin: 6px 0 0; }
.notes summary { cursor: pointer; color: var(--khaen-text-secondary); }
.warn { color: var(--khaen-warning); }
@media (max-width: 1023px) {
  .facts { grid-template-columns: repeat(2, minmax(0, 1fr)); }
}
</style>
