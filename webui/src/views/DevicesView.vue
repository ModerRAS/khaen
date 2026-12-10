<script setup lang="ts">
/**
 * 设备与映射页（/devices）——只读：输出汇 / 输入汇 + 通道 → 角色映射。
 *
 * 数据（唯一来源，不读假数据）：
 * - GET /api/motu（共享 5s 轮询）：MOTU 设备识别、物理输出声道数、设备采样率；
 * - GET /api/channels（只读快照复用 stores/routing，含 §12.2 加法字段 speaker_roles）：
 *   输出声道/DAC 映射/输入声道/输入来源 + 每个 DAC 的 canonical 角色；
 * - GET /api/status（共享 5s 轮询）：数据面格式（编码/块长）、plan/device 采样率、AES67 流参数。
 *
 * 只读纪律：
 * - 本页没有任何写入口（设备/映射的编辑由「方案」页与后续里程碑负责）；映射表是只读投影；
 * - 字段缺失分两种，不混用：接口未接入/不可用 = 未接入；响应到了但字段是 null = 未上报（带 reasons 原文）；
 * - 不补 0 / 不猜路由：dac_map 的 null 项是「该 DAC 没有 lane 喂入」（合法形态），不是 0 号 lane；
 * - 角色显示 = canonical 代码 + speakerRole.* 本地化名（复用已有角色表，不新建第二张，避免漂移）。
 */
import { computed } from 'vue'
import { useRouter } from 'vue-router'
import { useI18n } from 'vue-i18n'
import { Refresh } from '@element-plus/icons-vue'
import PageHeader from '@/components/PageHeader.vue'
import PanelCard from '@/components/PanelCard.vue'
import StatRow from '@/components/StatRow.vue'
import TruthTag from '@/components/TruthTag.vue'
import { useStatusPolling } from '@/composables/useStatusPolling'
import { useMotuPolling } from '@/components/motu/useMotuPolling'
import { reasonForPath } from '@/api/status'
import { reasonForRoutingChannelsPath } from '@/api/routing'
import { motuReasonFor } from '@/api/motu'
import { motuOutputLabelKey } from '@/api/channels'
import { SPEAKER_ROLES } from '@/api/audioProfile'
import { loadRouting, refreshRouting, routingState } from '@/stores/routing'
import { formatClock, formatDecimal, formatInteger, shortenId, toRateUnit } from '@/utils/format'
import type { TruthKind } from '@/types/ui'

const { t, locale } = useI18n({ useScope: 'global' })
const router = useRouter()
const { state: statusState, refresh: refreshStatus } = useStatusPolling()
const { state: motuState, refresh: refreshMotu } = useMotuPolling()

void loadRouting()

const localeId = computed(() => (locale.value === 'en-US' ? 'en-US' : 'zh-CN'))

const status = computed(() => statusState.data)
const channels = computed(() => routingState.channels)
const channelsError = computed(() => routingState.channelsError)
const motu = computed(() => motuState.status)
const motuError = computed(() => motuState.error)

const statusFatal = computed(() => statusState.phase === 'error' && status.value === null)
const channelsFatal = computed(
  () => routingState.channelsPhase === 'error' && channels.value === null && channelsError.value !== null
)
const motuFatal = computed(() => motuState.phase === 'error' && motu.value === null && motuError.value !== null)
const refreshing = computed(() => statusState.refreshing || routingState.refreshing || motuState.refreshing)

const lastUpdateText = computed(() => {
  const times = [statusState.loadedAt, routingState.loadedAt, motuState.loadedAt].filter(
    (value): value is number => typeof value === 'number'
  )
  if (times.length === 0) {
    return t('devicesPage.updated.never')
  }
  const time = formatClock(Math.max(...times), localeId.value)
  return t('devicesPage.updated.last', { time: time ?? t('common.dash') })
})

/* ------------------------------------------------------------- 格式化工具 */

function intText(value: number | null | undefined): string | null {
  return formatInteger(value ?? null, localeId.value)
}

function rateText(hz: number | null | undefined): string | null {
  const unit = toRateUnit(hz ?? null)
  if (unit === null) {
    return null
  }
  const value = formatDecimal(unit.value, 2, localeId.value)
  return value === null ? null : value + ' ' + t(unit.unitKey)
}

function textOrNull(value: string | null | undefined): string | null {
  return typeof value === 'string' && value.length > 0 ? value : null
}

/** 通道映射数组 → "0, 1"；null 项显示「—」（不编造 0）。 */
function mapText(map: ReadonlyArray<number | null> | null | undefined): string | null {
  if (map === null || map === undefined || map.length === 0) {
    return null
  }
  return map.map((value) => (value === null ? t('common.dash') : String(value))).join(', ')
}

function statusReason(path: string): string | null {
  return reasonForPath(status.value, path)
}

function channelsReason(path: string): string | null {
  return reasonForRoutingChannelsPath(channels.value, path)
}

/** 单行事实：有值 = 原样显示；无值 = 「—」+ 未接入/未上报（带原因），绝不补 0/默认值。 */
interface FactRow {
  label: string
  value: string | null
  suffix?: string | null
  copy?: string | null
  reason?: string | null
  truth?: TruthKind | null
}

function fact(
  label: string,
  value: string | null,
  available: boolean,
  reason: string | null,
  extra: { suffix?: string | null; copy?: string | null } = {}
): FactRow {
  if (value !== null) {
    return { label, value, ...extra }
  }
  return {
    label,
    value: null,
    reason: reason ?? (available ? t('devicesPage.reason.notReported') : t('devicesPage.reason.sourceUnavailable')),
    truth: available ? 'unreported' : 'notWired',
    ...extra
  }
}

/* --------------------------------------------------------------- 输出汇 */

const detectedText = computed<string | null>(() => {
  const status = motu.value
  if (status === null || status.detected === null) {
    return null
  }
  return status.detected ? t('devicesPage.output.detected.yes') : t('devicesPage.output.detected.no')
})

const reachableText = computed<string | null>(() => {
  const status = motu.value
  if (status === null || status.control_reachable === null) {
    return null
  }
  return status.control_reachable
    ? t('devicesPage.output.reachable.yes')
    : t('devicesPage.output.reachable.no')
})

/** dac_map 里真正被喂入的 DAC 条数；dac_map 缺失为 null（不是 0）。 */
const fedDacCount = computed<number | null>(() => {
  const info = channels.value
  if (info === null || info.output.dac_map === null) {
    return null
  }
  return info.output.dac_map.filter((lane) => lane !== null).length
})

const outputTruth = computed<TruthKind>(() => {
  if (motu.value !== null || channels.value !== null) {
    return 'actual'
  }
  return status.value === null ? 'notWired' : 'unreported'
})

const outputRows = computed<FactRow[]>(() => {
  const m = motu.value
  const info = channels.value
  const st = status.value
  const motuReady = m !== null
  const channelsReady = info !== null
  const statusReady = st !== null
  const deviceRate = rateText(m?.state?.sample_rate_hz ?? null)
  const planRate = rateText(st?.format.plan_rate ?? null)
  const deviceModel = textOrNull(m?.state?.device?.name ?? null) ?? textOrNull(m?.model ?? null)
  const fed = fedDacCount.value
  return [
    fact(t('devicesPage.output.field.detected'), detectedText.value, motuReady, motuReasonFor(m, 'detected')),
    fact(t('devicesPage.output.field.model'), deviceModel, motuReady, motuReasonFor(m, 'model')),
    fact(t('devicesPage.output.field.controlReachable'), reachableText.value, motuReady, motuReasonFor(m, 'control_reachable')),
    fact(t('devicesPage.output.field.physicalChannels'), intText(m?.channel_count ?? null), motuReady, motuReasonFor(m, 'channel_count'), {
      suffix: t('unit.channels')
    }),
    fact(t('devicesPage.output.field.dataPlaneChannels'), intText(info?.output.channels ?? null), channelsReady, channelsReason('output.channels'), {
      suffix: t('unit.channels')
    }),
    fact(
      t('devicesPage.output.field.fedDacs'),
      fed === null ? null : t('devicesPage.output.fedDacsValue', { count: intText(fed) ?? t('common.dash') }),
      channelsReady,
      channelsReason('output.dac_map')
    ),
    fact(t('devicesPage.output.field.deviceRate'), deviceRate, motuReady, motuReasonFor(m, 'state')),
    fact(t('devicesPage.output.field.planRate'), planRate, statusReady, statusReason('format.plan_rate')),
    fact(t('devicesPage.output.field.encoding'), textOrNull(st?.format.encoding ?? null), statusReady, statusReason('format.encoding')),
    fact(t('devicesPage.output.field.blockFrames'), intText(st?.format.block_frames ?? null), statusReady, statusReason('format.block_frames'), {
      suffix: t('unit.samples')
    })
  ]
})

/* --------------------------------------------------------------- 输入汇 */

const inputSourceText = computed<string | null>(() => {
  const source = channels.value?.input.source ?? null
  if (source === 'sdp') {
    return t('devicesPage.input.source.sdp')
  }
  if (source === 'manual') {
    return t('devicesPage.input.source.manual')
  }
  return null
})

const inputTruth = computed<TruthKind>(() => {
  return channels.value !== null || status.value !== null ? 'actual' : 'notWired'
})

const inputRows = computed<FactRow[]>(() => {
  const info = channels.value
  const st = status.value
  const channelsReady = info !== null
  const statusReady = st !== null
  const aes67 = st?.format.aes67 ?? null
  return [
    fact(t('devicesPage.input.field.source'), inputSourceText.value, channelsReady, channelsReason('input.source')),
    fact(t('devicesPage.input.field.channels'), intText(info?.input.channels ?? null), channelsReady, channelsReason('input.channels'), {
      suffix: t('unit.channels')
    }),
    fact(t('devicesPage.input.field.map'), mapText(info?.input.map ?? null), channelsReady, channelsReason('input.map')),
    fact(t('devicesPage.input.field.sdpSha'), shortenId(info?.input.sdp_sha256 ?? null), channelsReady, channelsReason('input.sdp_sha256'), {
      copy: textOrNull(info?.input.sdp_sha256 ?? null)
    }),
    fact(t('devicesPage.input.field.group'), textOrNull(aes67?.group ?? null), statusReady, statusReason('format.aes67.group')),
    fact(t('devicesPage.input.field.port'), intText(aes67?.port ?? null), statusReady, statusReason('format.aes67.port')),
    fact(t('devicesPage.input.field.payloadType'), intText(aes67?.pt ?? null), statusReady, statusReason('format.aes67.pt')),
    fact(t('devicesPage.input.field.aes67Channels'), intText(aes67?.channels ?? null), statusReady, statusReason('format.aes67.channels'), {
      suffix: t('unit.channels')
    }),
    fact(t('devicesPage.input.field.aes67Map'), mapText(aes67?.map ?? null), statusReady, statusReason('format.aes67.map')),
    fact(t('devicesPage.input.field.mode'), textOrNull(st?.mode ?? null), statusReady, statusReason('mode'))
  ]
})

/* ------------------------------------------------- 通道 → 角色映射（只读） */

interface RoleRow {
  dac: number
  outputText: string
  roleText: string | null
  roleReason: string | null
  laneText: string | null
  laneReason: string | null
  enabledText: string | null
}

/** 角色显示：canonical 代码 + speakerRole.* 本地化名；未知代码原样显示（不猜）。 */
function displayRole(role: string): string {
  if (!(SPEAKER_ROLES as readonly string[]).includes(role)) {
    return role
  }
  return t('devicesPage.mapping.roleText', { code: role, name: t('speakerRole.' + role) })
}

function outputLabel(physical: number): string {
  const key = motuOutputLabelKey(physical)
  return key === null
    ? t('devicesPage.mapping.unknownOutput', { channel: physical })
    : t('devicesPage.mapping.outputValue', { label: t(key), channel: physical })
}

const rolesKnown = computed(() => channels.value !== null && channels.value.speaker_roles !== null)

const mappingTruth = computed<TruthKind>(() => {
  if (channels.value === null) {
    return 'notWired'
  }
  return rolesKnown.value ? 'actual' : 'unreported'
})

const roleRows = computed<RoleRow[]>(() => {
  const info = channels.value
  if (info === null) {
    return []
  }
  const roles = info.speaker_roles
  const dacs: number[] =
    roles !== null
      ? roles.map((entry) => entry.dac)
      : info.output.channels !== null
        ? Array.from({ length: info.output.channels }, (_unused, index) => index)
        : []
  const unique = Array.from(new Set(dacs)).sort((left, right) => left - right)
  const dacMap = info.output.dac_map
  return unique.map((dac) => {
    const entry = roles === null ? null : roles.find((item) => item.dac === dac) ?? null
    const physical = dac + 1
    let laneText: string | null = null
    let laneReason: string | null = null
    if (dacMap === null) {
      laneReason = t('devicesPage.mapping.laneUnreported')
    } else {
      const lane = dac < dacMap.length ? dacMap[dac] : null
      laneText = lane === null ? t('devicesPage.mapping.laneNone') : String(lane)
    }
    return {
      dac,
      outputText: outputLabel(physical),
      roleText: entry === null ? null : displayRole(entry.role),
      roleReason: entry === null ? (rolesKnown.value ? t('devicesPage.mapping.roleMissing') : t('devicesPage.mapping.roleUnreported')) : null,
      laneText,
      laneReason,
      enabledText:
        entry === null || entry.enabled === null
          ? null
          : entry.enabled
            ? t('common.yes')
            : t('common.no')
    }
  })
})

/* ---------------------------------------------------------------- 告示文本 */

const statusStaleText = computed(() => {
  const error = statusState.error
  return error === null || status.value === null
    ? null
    : t('devicesPage.notice.statusStale', { message: t(error.i18nKey) })
})

const channelsStaleText = computed(() => {
  const error = channelsError.value
  return error === null || channels.value === null
    ? null
    : t('devicesPage.notice.channelsStale', { message: t(error.i18nKey) })
})

const motuStaleText = computed(() => {
  const error = motuError.value
  return error === null || motu.value === null
    ? null
    : t('devicesPage.notice.motuStale', { message: t(error.i18nKey) })
})

/* ------------------------------------------------------------------ 操作 */

function onRefresh(): void {
  void refreshStatus()
  void refreshRouting()
  void refreshMotu()
}

function openPlan(): void {
  void router.push({ name: 'plan' })
}
</script>

<template>
  <div class="devices-page">
    <PageHeader title-key="nav.devices" subtitle-key="devicesPage.subtitle" hint-key="devicesPage.subtitleHint">
      <template #actions>
        <span class="devices-page__updated">{{ lastUpdateText }}</span>
        <el-button
          type="primary"
          plain
          :loading="refreshing"
          :disabled="refreshing"
          :aria-label="t('devicesPage.actions.refresh')"
          @click="onRefresh"
        >
          <el-icon v-if="!refreshing"><Refresh /></el-icon>
          <span>{{ t('devicesPage.actions.refresh') }}</span>
        </el-button>
      </template>
    </PageHeader>

    <div v-if="statusFatal" class="banner banner--danger" role="alert">
      <span>{{ t('devicesPage.notice.statusUnavailable') }}</span>
      <el-button size="small" @click="onRefresh">{{ t('common.retry') }}</el-button>
    </div>
    <div v-if="motuFatal" class="banner banner--warn" role="status">
      <span>{{ t('devicesPage.notice.motuUnavailable') }}</span>
      <span v-if="motuError !== null" class="mono aux-text">{{ motuError?.code }}</span>
      <el-button size="small" @click="onRefresh">{{ t('common.retry') }}</el-button>
    </div>
    <div v-if="channelsFatal" class="banner banner--warn" role="status">
      <span>{{ t('devicesPage.notice.channelsUnavailable') }}</span>
      <span v-if="channelsError !== null" class="mono aux-text">{{ channelsError?.code }}</span>
      <el-button size="small" @click="onRefresh">{{ t('common.retry') }}</el-button>
    </div>
    <p v-if="statusStaleText !== null" class="banner banner--warn" role="status">{{ statusStaleText }}</p>
    <p v-if="motuStaleText !== null" class="banner banner--warn" role="status">{{ motuStaleText }}</p>
    <p v-if="channelsStaleText !== null" class="banner banner--warn" role="status">{{ channelsStaleText }}</p>

    <div class="grid-12 devices-page__grid">
      <PanelCard
        class="devices-page__span-6"
        title-key="devicesPage.output.title"
        desc-key="devicesPage.output.desc"
        :truth="outputTruth"
      >
        <ul class="kv-list">
          <StatRow
            v-for="row in outputRows"
            :key="row.label"
            :label="row.label"
            :value="row.value"
            :suffix="row.suffix ?? null"
            :copy="row.copy ?? null"
            :reason="row.reason ?? null"
            :truth="row.truth ?? null"
          />
        </ul>
      </PanelCard>

      <PanelCard
        class="devices-page__span-6"
        title-key="devicesPage.input.title"
        desc-key="devicesPage.input.desc"
        :truth="inputTruth"
      >
        <ul class="kv-list">
          <StatRow
            v-for="row in inputRows"
            :key="row.label"
            :label="row.label"
            :value="row.value"
            :suffix="row.suffix ?? null"
            :copy="row.copy ?? null"
            :reason="row.reason ?? null"
            :truth="row.truth ?? null"
          />
        </ul>
      </PanelCard>

      <PanelCard
        class="devices-page__span-12"
        title-key="devicesPage.mapping.title"
        desc-key="devicesPage.mapping.desc"
        :truth="mappingTruth"
      >
        <template #actions>
          <span class="aux-text">{{ t('devicesPage.mapping.count', { count: roleRows.length }) }}</span>
          <el-button size="small" plain @click="openPlan">{{ t('devicesPage.mapping.openPlan') }}</el-button>
        </template>

        <div v-if="channels === null" class="banner banner--warn" role="status">
          <span>{{ t('devicesPage.notice.channelsUnavailable') }}</span>
          <el-button size="small" @click="onRefresh">{{ t('common.retry') }}</el-button>
        </div>
        <div v-else-if="!rolesKnown" class="banner banner--warn" role="status">
          <span>{{ t('devicesPage.mapping.roleUnreported') }}</span>
          <TruthTag kind="unreported" :reason="channelsReason('speaker_roles') ?? t('devicesPage.reason.notReported')" />
        </div>

        <div v-if="roleRows.length > 0" class="devices-page__table-wrap">
          <table class="devices-table">
            <thead>
              <tr>
                <th>{{ t('devicesPage.mapping.table.dac') }}</th>
                <th>{{ t('devicesPage.mapping.table.output') }}</th>
                <th>{{ t('devicesPage.mapping.table.role') }}</th>
                <th>{{ t('devicesPage.mapping.table.lane') }}</th>
                <th>{{ t('devicesPage.mapping.table.enabled') }}</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="row in roleRows" :key="row.dac">
                <td class="mono">{{ row.dac }}</td>
                <td class="mono">{{ row.outputText }}</td>
                <td>
                  <span class="mono">{{ row.roleText ?? t('common.dash') }}</span>
                  <TruthTag v-if="row.roleText === null" kind="unreported" :reason="row.roleReason" />
                </td>
                <td>
                  <span class="mono">{{ row.laneText ?? t('common.dash') }}</span>
                  <TruthTag v-if="row.laneText === null" kind="unreported" :reason="row.laneReason" />
                </td>
                <td class="mono">{{ row.enabledText ?? t('common.dash') }}</td>
              </tr>
            </tbody>
          </table>
        </div>
        <p v-else-if="channels !== null" class="aux-text">{{ t('devicesPage.mapping.empty') }}</p>
      </PanelCard>
    </div>
  </div>
</template>

<style scoped>
.devices-page {
  display: flex;
  flex-direction: column;
  gap: var(--khaen-space-4);
  min-width: 0;
}

.devices-page__updated {
  color: var(--khaen-text-muted);
  font-size: var(--khaen-font-aux);
  font-family: var(--khaen-font-mono);
  white-space: nowrap;
}

.devices-page__grid {
  min-width: 0;
}

.devices-page__span-6 {
  grid-column: span 6;
}

.devices-page__span-12 {
  grid-column: span 12;
}

@media (max-width: 767px) {
  .devices-page__span-6,
  .devices-page__span-12 {
    grid-column: span 12;
  }
}

.devices-page__table-wrap {
  overflow-x: auto;
}

.devices-table {
  width: 100%;
  border-collapse: collapse;
  font-size: var(--khaen-font-aux);
}

.devices-table th,
.devices-table td {
  padding: 6px 8px;
  border-bottom: 1px solid var(--khaen-border);
  text-align: left;
  white-space: nowrap;
}

.devices-table th {
  color: var(--khaen-text-secondary);
  font-weight: 500;
}

.devices-table td .truth-tag {
  margin-left: var(--khaen-space-1);
}
</style>
