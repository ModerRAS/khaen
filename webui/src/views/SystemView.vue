<script setup lang="ts">
/**
 * 系统信息（终版设计 prototype-v2/system.html）——模型里的「健康页」：只回答服务/设备/版本正常吗。
 *
 * 数据：GET /api/system/info（版本/服务/设备/控制通道/重启能力）+ GET /api/status（运行态、绑定、运行时间）。
 * 写入：模式 off/aes67（两阶段 prepare+commit），切换后**回读** /api/status 与 /api/system/info，
 *       并把「引擎状态」和「设备通道/速率」显示出来——不能只弹一个 toast 就算切换成功。
 * 诊断：GET /api/coeff（控制面 op，只读）原样下载，标「调试用途」。
 */
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { useRoute } from 'vue-router'
import { ElMessage } from 'element-plus'
import RefreshButton from '@/components/RefreshButton.vue'
import ConfirmDialog from '@/components/common/ConfirmDialog.vue'
import { engineConfirm } from '@/components/common/confirmGate'
import { useConfirmGate } from '@/components/common/useConfirmGate'
import RestartCard from '@/components/system/RestartCard.vue'
import PasswordChangeCard from '@/components/system/PasswordChangeCard.vue'
import UpdateCard from '@/components/system/UpdateCard.vue'
import { systemInfoState, refreshSystemInfo } from '@/stores/system'
import { statusState, refreshStatus } from '@/stores/status'
import { ensureLimits, limitsState } from '@/stores/limits'
import { ApiError } from '@/api/client'
import { formatDaemonError } from '@/api/daemonError'
import { apiClient, ensureSession } from '@/stores/session'
import { setLastApplyNotice } from '@/stores/pending'
import {
  controlEngine,
  createSystemApi,
  fetchCoeffJson,
  formatSystemErrorText,
  formatVersionLabel,
  versionConsistency,
  type EngineAction
} from '@/api/system'
import { abortControlDraft, commitControlDraft, controlState, prepareMode } from '@/stores/control'
import { daemonReason, engineControlCapability, isEnginePolicyDenial } from '@/components/system/engineGate'
import { ensureMeta, metaCapabilityReason, metaOpState, metaState, refreshMeta } from '@/stores/meta'
import { controlErrorMessage, type RunMode } from '@/api/control'

const { t } = useI18n({ useScope: 'global' })
const route = useRoute()
const client = apiClient
const api = createSystemApi(client)

const info = computed(() => systemInfoState.data)
const status = computed(() => statusState.data)
const loading = computed(() => systemInfoState.refreshing || systemInfoState.phase === 'loading')
const errorText = computed<string | null>(() => {
  const err = systemInfoState.error
  // 失败提示必须保留 daemon 原始 code · message · details，不能只取 detail（丢了 code）。
  return err === null ? null : formatSystemErrorText(err)
})

/** 引擎当前是不是在跑（off = 不播放，fail-closed）。 */
const engineOff = computed(() => status.value?.state?.value === 'off')
const engineState = computed(() => status.value?.state?.value ?? null)

const modeTarget = ref<RunMode | null>(null)
const switching = ref(false)
/**
 * 两步结果分开记：引擎一步、配置一步（顺序见 switchMode），半成功时两行都看得到。
 * 注意顺序：**引擎先、配置后**（B2）—— 能力未上报的部署被 403 拒绝时，配置一步都还没动。
 */
const stepConfig = ref<string | null>(null)
const stepEngine = ref<string | null>(null)

/** 引擎控制能力在 /api/meta 里的 op 名（daemon 以后登记进 not_wired/ops 即自动生效）。 */
const ENGINE_CONTROL_OP = 'engine.control'

/**
 * 本会话从 403 unsupported 学到的拒绝原因（daemon 原文）。
 * 用途：预禁用按钮 —— 默认部署第一次点击后立刻变灰并写明原因，而不是每次都点。
 * 手动刷新（RefreshButton）/ 重载页面会清空它（部署可能被改过）。
 */
const learnedEngineDenial = ref<string | null>(null)

/**
 * 引擎启停能力（B2 门禁）：system/info.engine -> 本会话学到的 403 -> meta not_wired。
 * unknown = daemon 没上报该能力：不禁用（否则会把「开关都开」的部署误伤），但如实标注。
 */
const engineCapability = computed(() =>
  engineControlCapability({
    info: info.value?.engine ?? null,
    meta: metaOpState(ENGINE_CONTROL_OP),
    metaReason: metaCapabilityReason({ op: ENGINE_CONTROL_OP }),
    learnedDenialReason: learnedEngineDenial.value
  })
)
const engineBlocked = computed(() => engineCapability.value.state === 'not_wired')
/** 禁用原因（daemon 原文优先；没有原文也要说清楚，不许只说「不可用」）。 */
const engineBlockedReason = computed<string | null>(() => {
  if (!engineBlocked.value) return null
  const reason = engineCapability.value.reason
  return reason === null ? t('sysV2.engineGateBlockedNoReason') : t('sysV2.engineGateBlocked', { reason })
})
/** 能力未上报时的诚实标注（不是错误，也不冒充可用）。 */
const engineUnknownHint = computed<string | null>(() =>
  engineCapability.value.state === 'unknown' && metaState.phase !== 'loading'
    ? t('sysV2.engineCapabilityUnknown')
    : null
)

const versionText = computed(() => {
  const value = info.value?.release_version ?? info.value?.crate_version ?? null
  return formatVersionLabel(value) ?? t('sysV2.unknown')
})
const consistency = computed(() =>
  info.value === null ? null : versionConsistency(info.value.crate_version, info.value.release_version)
)

const uptimeText = computed(() => {
  const seconds = info.value?.uptime_s ?? status.value?.daemon?.uptime_s ?? null
  if (seconds === null) return t('sysV2.unknown')
  const days = Math.floor(seconds / 86400)
  const hours = Math.floor((seconds % 86400) / 3600)
  return days > 0 ? t('sysV2.uptimeDays', { days, hours }) : t('sysV2.uptimeHours', { hours })
})
const bindText = computed(() => info.value?.bind ?? status.value?.daemon?.bind ?? t('sysV2.unknown'))
const webVersion = computed(() => import.meta.env.VITE_KHAEN_WEBUI_VERSION ?? t('sysV2.unknown'))

const services = computed(() => {
  const value = info.value?.services
  if (value === undefined) return []
  return [
    { name: 'khaen-daemon', state: value.daemon },
    { name: 'khaen-rt-host', state: value.rt_host }
  ]
})

const devices = computed(() => info.value?.devices ?? [])

/** khaen-rt-host 进程的真实状态（来自 /api/system/info.services），null 表示没上报。 */
const engineProcess = computed<string>(() => {
  const state = info.value?.services?.rt_host
  if (state === undefined || state === null || state.active === null) return t('sysV2.unknown')
  return state.active ? 'active' : 'inactive'
})

/** 设备行：没运行时不展示通道/速率，显示「未运行」——避免把上一次的数值当成现在的。 */
function deviceChannels(device: { channels: number | null; rates: number[] | null }): string {
  if (engineOff.value) return t('sysV2.notRunning')
  if (device.channels === null) return t('sysV2.unknown')
  const rate = device.rates !== null && device.rates.length > 0 ? device.rates[0] : null
  return rate === null ? String(device.channels) : `${device.channels} · ${rate.toLocaleString('en-US')} Hz`
}

/*
 * 能力上限（D-12）：/api/limits 读失败时，页面必须显示「上限来自默认值，读取失败：…」，
 * 不能把内置默认值当成设备能力。limitsState 由 stores/limits 维护（失败保留 error + reason）。
 */
const limitsSource = computed<string>(() => {
  if (limitsState.phase !== 'ready') return t('sysV2.unknown')
  return limitsState.source === 'server' ? t('sysV2.limitsFromServer') : t('sysV2.limitsFromDefault')
})
const limitsReason = computed<string | null>(() =>
  limitsState.source === 'default' ? limitsState.reason ?? t('sysV2.unknown') : null
)

async function reload(): Promise<void> {
  // ensureMeta 用缓存（AppShell 预热过）：普通回读不需要再打一次 /api/meta。
  await Promise.all([refreshSystemInfo(), refreshStatus(), ensureMeta(), ensureLimits(true)])
}

/**
 * 手动刷新（顶栏 RefreshButton）：除了重取数据，还**强制重取能力快照并忘掉本会话学到的引擎拒绝**——
 * 部署的 KHAEN_ALLOW_ENGINE_CONTROL 可能刚被改过，能力不能一直粘在「上次被拒」。
 */
async function refreshAll(): Promise<void> {
  learnedEngineDenial.value = null
  await refreshMeta()
  await reload()
}

/**
 * 改密成功后（PasswordChangeCard 的 changed 事件）：
 * daemon 会作废旧会话并签发新 csrf —— 卡片已经把它写回 session store，
 * 这里再强制重取一次会话（以 /api/auth/session 为唯一真相）并刷新系统信息，
 * 保证页面后续的写按钮用的是新令牌（D-02：改完密码一切写操作 403）。
 */
async function onPasswordChanged(): Promise<void> {
  await ensureSession({ force: true })
  await reload()
}

/**
 * 点引擎 chip：先确认，再动设备（T378）。
 *
 * 2026-12-14 巡检 F3：旧实现单击 chip 就 POST /api/system/engine —— 停/起 khaen-rt-host，
 * 音频链立刻中断几秒。现在单击只摆确认框（文案写清会中断几秒），确认后才走 runSwitchMode。
 */
function switchMode(target: RunMode): void {
  if (switching.value || target === engineState.value) return
  // 门禁兜底（按钮已禁用）：任何入口都不允许「先改配置再发现引擎不让动」。
  if (engineBlocked.value) {
    stepEngine.value = engineBlockedReason.value ?? t('sysV2.engineGateBlockedNoReason')
    ElMessage.error(stepEngine.value)
    return
  }
  const action: EngineAction = target === 'aes67' ? 'start' : 'stop'
  askEngineConfirm(engineConfirm(t, { action }), target)
}

/** 引擎启停的确认门（T378）：确认后才执行，执行期间重复点击不会发第二次。 */
const {
  prompt: engineConfirmRequest,
  running: engineConfirmRunning,
  ask: askEngineConfirm,
  approve: approveEngineConfirm,
  cancel: cancelEngineConfirm
} = useConfirmGate<RunMode>(async (target) => {
  await runSwitchMode(target)
})

/**
 * 真正切模式：**先引擎启停，后模式配置**（B2 的安全顺序），两步都成功才算成功。
 *
 * 为什么不是旧顺序（先 prepare+commit 再动引擎）：默认部署没有 KHAEN_ALLOW_ENGINE_CONTROL=1 时
 * 引擎那一步必然 403，旧顺序会先把模式配置真的改掉，界面停在「配置已改、引擎没启停」的半成功。
 * 现在引擎被拒时配置一步都没动（可原样重试），并且 403 unsupported 会被记住 -> 按钮立刻预禁用。
 */
async function runSwitchMode(target: RunMode): Promise<void> {
  if (switching.value || target === engineState.value) return
  switching.value = true
  modeTarget.value = target
  const action: EngineAction = target === 'aes67' ? 'start' : 'stop'
  stepConfig.value = null
  stepEngine.value = null
  try {
    // ① 引擎启停：真正动 khaen-rt-host（独占声卡的进程）；被拒时下面两段都没跑过。
    const engineAck = await controlEngine(client, action)
    if (!engineAck.ok) {
      stepEngine.value = t('sysV2.engineRefusedNoConfig', { reason: engineAck.reason ?? t('sysV2.unknown') })
      setLastApplyNotice(stepEngine.value)
      ElMessage.error(stepEngine.value)
      return
    }
    stepEngine.value = t('sysV2.modeStepEngineDone', { action })
    // ② 模式配置（两阶段：prepare 只签草稿；失败即 abort，绝不把「未生效」显示成已切换）
    const draft = await prepareMode(target)
    if (draft === null) {
      await abortControlDraft()
      stepConfig.value = t('sysV2.engineDoneConfigFailed', {
        action,
        reason: controlErrorMessage(controlState.error) ?? 'prepare'
      })
      setLastApplyNotice(stepConfig.value)
      ElMessage.error(stepConfig.value)
      return
    }
    const ack = await commitControlDraft()
    if (ack === null) {
      await abortControlDraft()
      stepConfig.value = t('sysV2.engineDoneConfigFailed', {
        action,
        reason: controlErrorMessage(controlState.error) ?? 'commit'
      })
      setLastApplyNotice(stepConfig.value)
      ElMessage.error(stepConfig.value)
      return
    }
    stepConfig.value = t('sysV2.modeStepConfigDone', { mode: target })
    setLastApplyNotice(null)
    await reload()
    ElMessage.success(t(action === 'start' ? 'sysV2.modeDoneStart' : 'sysV2.modeDoneStop', { mode: target }))
  } catch (cause) {
    if (cause instanceof ApiError && isEnginePolicyDenial(cause)) {
      // 部署策略未开：把 daemon 原文记成本会话能力，按钮立刻预禁用（不是「点了才失败」循环）。
      learnedEngineDenial.value = daemonReason(cause)
      stepEngine.value = t('sysV2.engineRefusedNoConfig', {
        reason: learnedEngineDenial.value ?? formatDaemonError(cause)
      })
    } else if (cause instanceof ApiError && cause.status === 403) {
      // S1：403 不都是「引擎控制没开」—— CSRF/会话失效也会 403，指错排查方向最糟。
      stepEngine.value = t('sysV2.engineForbidden', { code: cause.code, reason: formatDaemonError(cause) })
    } else {
      stepEngine.value = t('sysV2.engineCallFailed', { reason: formatDaemonError(cause) })
    }
    setLastApplyNotice(stepEngine.value)
    ElMessage.error(stepEngine.value)
    await reload()
  } finally {
    switching.value = false
    modeTarget.value = null
  }
}

const coeffBusy = ref(false)

/** 导出当前系数：只读诊断数据，原样落盘（文件名带时间戳）。 */
async function downloadCoeff(): Promise<void> {
  if (coeffBusy.value) return
  coeffBusy.value = true
  try {
    const body = await fetchCoeffJson(client)
    const text = JSON.stringify(body, null, 2)
    const blob = new Blob([text], { type: 'application/json' })
    const url = URL.createObjectURL(blob)
    const link = document.createElement('a')
    link.href = url
    link.download = `khaen-coeff-${new Date().toISOString().replace(/[:.]/g, '-')}.json`
    link.click()
    URL.revokeObjectURL(url)
  } catch (cause) {
    ElMessage.error(t('sysV2.coeffFailed', { reason: formatDaemonError(cause) }))
  } finally {
    coeffBusy.value = false
  }
}

const diagnosticsBusy = ref(false)

async function downloadDiagnostics(): Promise<void> {
  if (diagnosticsBusy.value) return
  diagnosticsBusy.value = true
  try {
    const result = await api.fetchDiagnostics()
    const blob = new Blob([result.text], { type: 'application/json' })
    const url = URL.createObjectURL(blob)
    const link = document.createElement('a')
    link.href = url
    link.download = result.filename ?? `khaen-diagnostics-${Date.now()}.json`
    link.click()
    URL.revokeObjectURL(url)
  } catch (cause) {
    ElMessage.error(t('sysV2.diagFailed', { reason: formatDaemonError(cause) }))
  } finally {
    diagnosticsBusy.value = false
  }
}

/**
 * T439：改密卡片（#system-password）在「高级」折叠 details 里。只把 hash 改成 #system-password 不会展开 details，
 * 用户从菜单点「修改密码」会落在折叠的卡片上（看起来点了没反应）。路由 hash 到位、或 AppShell 广播打开事件时：
 * 展开 details 并在 nextTick 后把卡片滚进视口（只展开这一个卡片，不改其它布局）。
 */
const advancedDetails = ref<HTMLDetailsElement | null>(null)
const PASSWORD_REVEAL_EVENT = 'khaen:open-password-card'
function revealPasswordCard(): void {
  if (route.hash !== '#system-password') return
  if (advancedDetails.value !== null) advancedDetails.value.open = true
  void nextTick(() => {
    document.getElementById('system-password')?.scrollIntoView({ block: 'start' })
  })
}
watch(() => route.hash, () => {
  revealPasswordCard()
})

onMounted(() => {
  // 能力快照通常已由 AppShell 预热；直接深链进入 /system 时这里保证也有数据（B2 门禁要用）。
  void ensureMeta()
  void reload()
  window.addEventListener(PASSWORD_REVEAL_EVENT, revealPasswordCard)
  revealPasswordCard()
})
onBeforeUnmount(() => {
  window.removeEventListener(PASSWORD_REVEAL_EVENT, revealPasswordCard)
})
</script>

<template>
  <div class="sys-v2">
    <header class="k-pagehead">
      <h1>{{ t('sysV2.title') }}</h1>
      <div class="sub">{{ t('sysV2.sub') }}</div>
      <span class="k-spacer" />
      <span class="k-own">{{ t('sysV2.partialEditable') }}</span>
      <RefreshButton :busy="loading" @click="refreshAll" />
    </header>

    <section class="k-tiles">
      <div class="k-tile">
        <div class="t">{{ t('sysV2.tile.version') }}</div>
        <div class="v">{{ versionText }}</div>
        <div v-if="consistency === 'mismatch'" class="h warn">{{ t('sysV2.versionMismatch') }}</div>
      </div>
      <div class="k-tile">
        <div class="t">{{ t('sysV2.tile.uptime') }}</div>
        <div class="v">{{ uptimeText }}</div>
      </div>
      <div class="k-tile">
        <div class="t">{{ t('sysV2.tile.bind') }}</div>
        <div class="v k-mono">{{ bindText }}</div>
      </div>
      <div class="k-tile">
        <div class="t">{{ t('sysV2.tile.web') }}</div>
        <div class="v k-mono">{{ webVersion }}</div>
      </div>
    </section>

    <p v-if="errorText !== null" class="k-small warn">{{ t('sysV2.loadFailed', { reason: errorText }) }}</p>

    <section class="k-card">
      <div class="k-between">
        <h3>{{ t('sysV2.limitsTitle') }}</h3>
        <span class="k-small k-dim">/api/limits</span>
      </div>
      <p class="k-small" :class="{ warn: limitsReason !== null }">
        {{ t('sysV2.limitsSource', { source: limitsSource }) }}
      </p>
      <p v-if="limitsReason !== null" class="k-small warn" role="alert">
        {{ t('sysV2.limitsFallback', { reason: limitsReason }) }}
      </p>
      <p class="k-small k-dim">{{ t('sysV2.limitsHint') }}</p>
    </section>

    <section class="k-card">
      <div class="k-between">
        <h3>{{ t('sysV2.services') }}</h3>
        <span class="k-small k-dim">/api/system/info</span>
      </div>
      <table class="k-table">
        <thead>
          <tr>
            <th>{{ t('sysV2.serviceName') }}</th>
            <th>{{ t('sysV2.serviceActive') }}</th>
            <th>{{ t('sysV2.serviceEnabled') }}</th>
            <th>{{ t('sysV2.servicePid') }}</th>
          </tr>
        </thead>
        <tbody>
          <tr v-for="service in services" :key="service.name">
            <td class="k-mono">{{ service.name }}</td>
            <td>{{ service.state.active === null ? t('sysV2.unknown') : service.state.active ? t('sysV2.active') : t('sysV2.inactive') }}</td>
            <td>{{ service.state.enabled === null ? t('sysV2.unknown') : service.state.enabled ? t('sysV2.enabled') : t('sysV2.disabled') }}</td>
            <td class="k-mono">{{ service.state.pid === null ? t('sysV2.unknown') : service.state.pid }}</td>
          </tr>
        </tbody>
      </table>
      <RestartCard :info="info" @restarted="reload" />
    </section>

    <section class="k-card">
      <div class="k-between">
        <h3>{{ t('sysV2.devices') }}</h3>
        <span v-if="engineOff" class="k-small warn">{{ t('sysV2.notRunning') }}</span>
      </div>
      <p v-if="devices.length === 0" class="k-small k-dim">{{ t('sysV2.noDevices') }}</p>
      <table v-else class="k-table">
        <thead>
          <tr>
            <th>{{ t('sysV2.colCard') }}</th>
            <th>{{ t('sysV2.colDriver') }}</th>
            <th>{{ t('sysV2.colModel') }}</th>
            <th>{{ t('sysV2.colChannels') }}</th>
          </tr>
        </thead>
        <tbody>
          <tr v-for="device in devices" :key="device.card_id ?? device.model ?? 'unknown'">
            <td class="k-mono">{{ device.card_id ?? t('sysV2.unknown') }}</td>
            <td>{{ device.driver ?? t('sysV2.unknown') }}</td>
            <td>{{ device.model ?? t('sysV2.unknown') }}</td>
            <td class="k-mono">{{ deviceChannels(device) }}</td>
          </tr>
        </tbody>
      </table>
    </section>

    <section class="k-card mode">
      <div class="k-between">
        <h3>{{ t('sysV2.engineCardTitle') }}</h3>
        <span class="k-small k-dim">{{ t('sysV2.modeWritable') }}</span>
      </div>
      <p class="k-small k-dim">{{ t('sysV2.modeHint') }}</p>
      <div class="k-row chips">
        <button
          class="k-chip"
          :class="{ on: engineState === 'aes67' }"
          type="button"
          :disabled="switching || engineBlocked"
          @click="switchMode('aes67')"
        >
          {{ t('sysV2.modeAes67') }}
        </button>
        <button
          class="k-chip"
          :class="{ on: engineState === 'off' }"
          type="button"
          :disabled="switching || engineBlocked"
          @click="switchMode('off')"
        >
          {{ t('sysV2.modeOff') }}
        </button>
      </div>
      <!-- 门禁：不可点时必须在按钮旁写明 daemon 原文原因（灰着不说 = 用户没法自救）。 -->
      <p v-if="engineBlockedReason !== null" class="k-small warn" role="status">{{ engineBlockedReason }}</p>
      <p v-else-if="engineUnknownHint !== null" class="k-small k-dim" role="status">{{ engineUnknownHint }}</p>
      <p v-if="stepEngine" class="k-small step">{{ stepEngine }}</p>
      <p v-if="stepConfig" class="k-small step">{{ stepConfig }}</p>
      <div class="facts">
        <div>
          <div class="t">{{ t('sysV2.engineProcess') }}</div>
          <div class="v">{{ engineProcess }}</div>
        </div>
        <div>
          <div class="t">{{ t('sysV2.engineState') }}</div>
          <div class="v">{{ engineState ?? t('sysV2.unknown') }}</div>
        </div>
        <div>
          <div class="t">{{ t('sysV2.planRate') }}</div>
          <div class="v">{{ status?.format?.plan_rate ?? t('sysV2.unknown') }}</div>
        </div>
        <div>
          <div class="t">{{ t('sysV2.channels') }}</div>
          <div class="v">{{ status?.format?.channels ?? t('sysV2.unknown') }}</div>
        </div>
      </div>
      <p class="k-small k-dim">{{ t('sysV2.modeOffNote') }}</p>
      <p class="k-small k-dim">{{ t('sysV2.engineAudibleNote') }}</p>
    </section>

    <!-- T48 一键自动更新：检查 / 一键更新 / 回滚；进度与错误全部来自 daemon。 -->
    <UpdateCard />

    <section class="k-card">
      <div class="k-between">
        <h3>{{ t('sysV2.diagTitle') }}</h3>
        <span class="k-small k-dim">{{ t('sysV2.diagDebugOnly') }}</span>
      </div>
      <div class="k-row actions">
        <button class="k-btn ghost" type="button" :disabled="coeffBusy" @click="downloadCoeff">{{ t('sysV2.coeff') }}</button>
        <button class="k-btn ghost" type="button" :disabled="diagnosticsBusy" @click="downloadDiagnostics">{{ t('sysV2.diagnostics') }}</button>
      </div>
      <p class="k-small k-dim">{{ t('sysV2.coeffHint') }}</p>
    </section>

    <section class="k-card advanced">
      <details ref="advancedDetails">
        <summary>{{ t('sysV2.advanced') }}</summary>
        <PasswordChangeCard @changed="onPasswordChanged" />
      </details>
    </section>

    <!-- 引擎启停的二次确认（T378）：焦点默认在取消，回车不会直接停/起引擎。 -->
    <ConfirmDialog
      :open="engineConfirmRequest !== null"
      :title="engineConfirmRequest?.title ?? ''"
      :message="engineConfirmRequest?.message ?? ''"
      :ok-label="engineConfirmRequest?.ok ?? ''"
      :cancel-label="t('confirmGate.cancel')"
      :busy="engineConfirmRunning"
      @confirm="approveEngineConfirm"
      @cancel="cancelEngineConfirm"
    />
  </div>
</template>

<style scoped>
.sys-v2 { display: flex; flex-direction: column; gap: 14px; }
h3 { margin: 0 0 8px; font-size: 15px; }
.k-tiles { display: grid; grid-template-columns: repeat(4, minmax(0, 1fr)); gap: 12px; }
.k-tile {
  border: 1px solid var(--khaen-border); border-radius: 12px;
  background: var(--khaen-card); padding: 12px 14px;
}
.k-tile .t { font-size: 11px; color: var(--khaen-text-muted); }
.k-tile .v { font-size: 20px; color: var(--khaen-text); margin-top: 4px; word-break: break-all; }
.k-tile .h { margin-top: 4px; }
.chips { gap: 8px; margin: 10px 0; }
.k-chip {
  border: 1px solid var(--khaen-border); border-radius: 999px;
  padding: 6px 14px; background: transparent; color: var(--khaen-text-secondary); cursor: pointer;
}
.k-chip.on { border-color: var(--khaen-ok-line); background: var(--khaen-ok-bg); color: var(--khaen-ok-text); }
.facts { display: grid; grid-template-columns: repeat(3, minmax(0, 1fr)); gap: 12px; margin: 10px 0; }
.facts .t { font-size: 11px; color: var(--khaen-text-muted); }
.facts .v { font-size: 14px; color: var(--khaen-text); }
.actions { gap: 10px; margin-bottom: 8px; }
.warn { color: var(--khaen-warning); }
.advanced summary { cursor: pointer; color: var(--khaen-text-secondary); font-size: 13px; }
@media (max-width: 1023px) {
  .k-tiles { grid-template-columns: repeat(2, minmax(0, 1fr)); }
}
</style>
