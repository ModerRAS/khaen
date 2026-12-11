<script setup lang="ts">
/**
 * 系统信息（终版设计 prototype-v2/system.html）——模型里的「健康页」：只回答服务/设备/版本正常吗。
 *
 * 数据：GET /api/system/info（版本/服务/设备/控制通道/重启能力）+ GET /api/status（运行态、绑定、运行时间）。
 * 写入：模式 off/aes67（两阶段 prepare+commit），切换后**回读** /api/status 与 /api/system/info，
 *       并把「引擎状态」和「设备通道/速率」显示出来——不能只弹一个 toast 就算切换成功。
 * 诊断：GET /api/coeff（控制面 op，只读）原样下载，标「调试用途」。
 */
import { computed, onMounted, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { ElMessage } from 'element-plus'
import RefreshButton from '@/components/RefreshButton.vue'
import RestartCard from '@/components/system/RestartCard.vue'
import PasswordChangeCard from '@/components/system/PasswordChangeCard.vue'
import { systemInfoState, refreshSystemInfo } from '@/stores/system'
import { statusState, refreshStatus } from '@/stores/status'
import { ensureLimits, limitsState } from '@/stores/limits'
import { ApiError } from '@/api/client'
import { apiClient, ensureSession } from '@/stores/session'
import { setLastApplyNotice } from '@/stores/pending'
import { controlEngine, createSystemApi, fetchCoeffJson, formatVersionLabel, versionConsistency } from '@/api/system'
import { abortControlDraft, commitControlDraft, controlState, prepareMode } from '@/stores/control'
import type { RunMode } from '@/api/control'

const { t } = useI18n({ useScope: 'global' })
const client = apiClient
const api = createSystemApi(client)

const info = computed(() => systemInfoState.data)
const status = computed(() => statusState.data)
const loading = computed(() => systemInfoState.refreshing || systemInfoState.phase === 'loading')
const errorText = computed<string | null>(() => {
  const err = systemInfoState.error
  return err === null ? null : err.detail ?? err.code
})

/** 引擎当前是不是在跑（off = 不播放，fail-closed）。 */
const engineOff = computed(() => status.value?.state?.value === 'off')
const engineState = computed(() => status.value?.state?.value ?? null)

const modeTarget = ref<RunMode | null>(null)
const switching = ref(false)
/** 两步结果分开记：配置一步、引擎一步，半成功时两行都看得到。 */
const stepConfig = ref<string | null>(null)
const stepEngine = ref<string | null>(null)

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
  await Promise.all([refreshSystemInfo(), refreshStatus(), ensureLimits(true)])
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

/** 切模式：prepare 签草稿 → commit 生效 → 回读 status/info（界面必须能看见变化）。 */
async function switchMode(target: RunMode): Promise<void> {
  if (switching.value || target === engineState.value) return
  switching.value = true
  modeTarget.value = target
  const action = target === 'aes67' ? 'start' : 'stop'
  try {
    // 第一步：提交模式配置（两阶段，失败即 abort，不碰引擎）
    const draft = await prepareMode(target)
    if (draft === null) {
      ElMessage.error(t('sysV2.modeFailed', { reason: controlState.error?.detail ?? controlState.error?.code ?? 'prepare' }))
      return
    }
    const ack = await commitControlDraft()
    if (ack === null) {
      await abortControlDraft()
      ElMessage.error(t('sysV2.modeFailed', { reason: controlState.error?.detail ?? controlState.error?.code ?? 'commit' }))
      return
    }
    stepConfig.value = t('sysV2.modeStepConfigDone', { mode: target })
    // 第二步：真正启停 khaen-rt-host；两段都成功才算成功，403 是半成功
    const engineAck = await controlEngine(client, action)
    if (!engineAck.ok) {
      stepEngine.value = t('sysV2.engineFailed', { reason: engineAck.reason ?? t('sysV2.unknown') })
      setLastApplyNotice(t('sysV2.engineFailed', { reason: engineAck.reason ?? t('sysV2.unknown') }))
      ElMessage.error(t('sysV2.engineFailed', { reason: engineAck.reason ?? t('sysV2.unknown') }))
      return
    }
    stepEngine.value = t('sysV2.modeStepEngineDone', { action })
    setLastApplyNotice(null)
    await reload()
    ElMessage.success(t(action === 'start' ? 'sysV2.modeDoneStart' : 'sysV2.modeDoneStop', { mode: target }))
  } catch (cause) {
    await reload()
    if (cause instanceof ApiError && cause.status === 403) {
      const details = typeof cause.details === 'object' && cause.details !== null ? (cause.details as Record<string, unknown>) : {}
      const reason = typeof details.reason === 'string' ? details.reason : cause.message
      stepEngine.value = t('sysV2.engineUnsupported', { reason })
      setLastApplyNotice(t('sysV2.engineUnsupported', { reason }))
      ElMessage.error(t('sysV2.engineUnsupported', { reason }))
    } else if (cause instanceof ApiError) {
      const details = typeof cause.details === 'object' && cause.details !== null ? (cause.details as Record<string, unknown>) : {}
      const reason = typeof details.reason === 'string' ? details.reason : cause.message
      stepEngine.value = t('sysV2.modeStepEngineNot', { reason })
      ElMessage.error(t('sysV2.engineFailed', { reason }))
    } else {
      stepEngine.value = t('sysV2.modeStepEngineNot', { reason: String(cause) })
      ElMessage.error(t('sysV2.engineFailed', { reason: String(cause) }))
    }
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
    ElMessage.error(t('sysV2.coeffFailed', { reason: cause instanceof ApiError ? cause.message : String(cause) }))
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
    ElMessage.error(t('sysV2.diagFailed', { reason: cause instanceof ApiError ? cause.message : String(cause) }))
  } finally {
    diagnosticsBusy.value = false
  }
}

onMounted(() => {
  void reload()
})
</script>

<template>
  <div class="sys-v2">
    <header class="k-pagehead">
      <h1>{{ t('sysV2.title') }}</h1>
      <div class="sub">{{ t('sysV2.sub') }}</div>
      <span class="k-spacer" />
      <span class="k-own">{{ t('sysV2.partialEditable') }}</span>
      <RefreshButton :busy="loading" @click="reload" />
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
          :disabled="switching"
          @click="switchMode('aes67')"
        >
          {{ t('sysV2.modeAes67') }}
        </button>
        <button
          class="k-chip"
          :class="{ on: engineState === 'off' }"
          type="button"
          :disabled="switching"
          @click="switchMode('off')"
        >
          {{ t('sysV2.modeOff') }}
        </button>
      </div>
      <p v-if="stepConfig" class="k-small step">{{ stepConfig }}</p>
      <p v-if="stepEngine" class="k-small step">{{ stepEngine }}</p>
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
      <details>
        <summary>{{ t('sysV2.advanced') }}</summary>
        <PasswordChangeCard @changed="onPasswordChanged" />
      </details>
    </section>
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
