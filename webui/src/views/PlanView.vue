<script setup lang="ts">
/**
 * 方案页（/plan）——只读「方案 = 布局 + 角色 + 通道名」。
 *
 * 数据（唯一来源，不读假数据）：
 * - GET /api/status（共享 5s 轮询）：plan 元数据 + readback（控制面 base_plan 只读回读：
 *   content/crossover/matrix/routing）+ format；
 * - GET /api/channels（只读快照复用 stores/routing，含 §12.2 加法字段 speaker_roles）：
 *   lane → DAC 映射与每个 DAC 的 canonical 角色。
 *
 * 只读纪律：
 * - 本页没有任何写入口：方案编辑（布局/角色/通道名写入）与版本切换尚未接入，入口按钮禁用并标「未接入」；
 * - 字段缺失分两种，不混用：readback 整个加法字段缺失（旧 daemon 没有该字段）= 未接入；
 *   响应到了但字段是 null = 未上报（tooltip 带后端 reasons 原文）；
 * - 角色显示 = canonical 代码 + speakerRole.* 本地化名（复用已有角色表，不新建第二张，避免两套角色表漂移）；
 * - mapping=null 表示当前方案 routing 段未知（不是「已知 0 条路由」），页面不画 lane → DAC、不假设直通。
 */
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { Edit, Refresh } from '@element-plus/icons-vue'
import PageHeader from '@/components/PageHeader.vue'
import PanelCard from '@/components/PanelCard.vue'
import StatRow from '@/components/StatRow.vue'
import TruthTag from '@/components/TruthTag.vue'
import { useStatusPolling } from '@/composables/useStatusPolling'
import { hasAnyValue, reasonForPath } from '@/api/status'
import { laneRows, reasonForRoutingChannelsPath, speakerRoleForDac } from '@/api/routing'
import { SPEAKER_ROLES } from '@/api/audioProfile'
import { loadRouting, refreshRouting, routingState } from '@/stores/routing'
import { formatClock, formatDecimal, formatInteger, formatTimestamp, shortenId, toRateUnit } from '@/utils/format'
import type { TruthKind } from '@/types/ui'

const { t, locale } = useI18n({ useScope: 'global' })
const { state: statusState, refresh: refreshStatus } = useStatusPolling()

void loadRouting()

const localeId = computed(() => (locale.value === 'en-US' ? 'en-US' : 'zh-CN'))

const status = computed(() => statusState.data)
const channels = computed(() => routingState.channels)
const channelsError = computed(() => routingState.channelsError)
const readback = computed(() => status.value?.readback ?? null)

const statusFatal = computed(() => statusState.phase === 'error' && status.value === null)
const channelsFatal = computed(
  () => routingState.channelsPhase === 'error' && channels.value === null && channelsError.value !== null
)
const refreshing = computed(() => statusState.refreshing || routingState.refreshing)

const lastUpdateText = computed(() => {
  const times = [statusState.loadedAt, routingState.loadedAt].filter(
    (value): value is number => typeof value === 'number'
  )
  if (times.length === 0) {
    return t('planPage.updated.never')
  }
  const time = formatClock(Math.max(...times), localeId.value)
  return t('planPage.updated.last', { time: time ?? t('common.dash') })
})

/* ------------------------------------------------------------- 格式化工具 */

function intText(value: number | null | undefined): string | null {
  return formatInteger(value ?? null, localeId.value)
}

function timeText(iso: string | null | undefined): string | null {
  return formatTimestamp(iso ?? null, localeId.value)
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
    reason: reason ?? (available ? t('planPage.reason.notReported') : t('planPage.reason.noSource')),
    truth: available ? 'unreported' : 'notWired',
    ...extra
  }
}

/* --------------------------------------------------------------- 方案元数据 */

const planTruth = computed<TruthKind>(() => {
  const plan = status.value?.plan
  if (status.value === null || plan === undefined) {
    return 'notWired'
  }
  return hasAnyValue([plan.version, plan.graph_id, plan.sha256, plan.latency_samples, plan.applied_at])
    ? 'actual'
    : 'unreported'
})

const planRows = computed<FactRow[]>(() => {
  const plan = status.value?.plan ?? null
  const remote = channels.value?.plan ?? null
  const statusReady = status.value !== null
  const channelsReady = channels.value !== null
  return [
    fact(t('planPage.plan.field.version'), intText(plan?.version ?? null), statusReady, statusReason('plan.version')),
    fact(t('planPage.plan.field.graphId'), shortenId(plan?.graph_id ?? null), statusReady, statusReason('plan.graph_id'), {
      copy: textOrNull(plan?.graph_id ?? null)
    }),
    fact(t('planPage.plan.field.sha256'), shortenId(plan?.sha256 ?? null), statusReady, statusReason('plan.sha256'), {
      copy: textOrNull(plan?.sha256 ?? null)
    }),
    fact(t('planPage.plan.field.latency'), intText(plan?.latency_samples ?? null), statusReady, statusReason('plan.latency_samples')),
    fact(t('planPage.plan.field.appliedAt'), timeText(plan?.applied_at ?? null), statusReady, statusReason('plan.applied_at')),
    fact(t('planPage.plan.field.source'), textOrNull(plan?.source ?? null), statusReady, statusReason('plan.source')),
    fact(
      t('planPage.plan.field.channelsVersion'),
      intText(remote?.version ?? null),
      channelsReady,
      channelsReason('plan.version')
    ),
    fact(
      t('planPage.plan.field.channelsGraphId'),
      shortenId(remote?.graph_id ?? null),
      channelsReady,
      channelsReason('plan.graph_id'),
      { copy: textOrNull(remote?.graph_id ?? null) }
    )
  ]
})

/* ------------------------------------------------------------------- 布局 */

const layoutTruth = computed<TruthKind>(() => {
  if (status.value === null) {
    return 'notWired'
  }
  const rb = readback.value
  if (rb === null) {
    return 'notWired'
  }
  return rb.available ? 'actual' : 'unreported'
})

const readbackUnavailableReason = computed<string | null>(() => {
  const rb = readback.value
  if (rb === null || rb.available) {
    return null
  }
  return rb.reason
})

const layoutRows = computed<FactRow[]>(() => {
  const rb = readback.value
  if (rb === null) {
    return []
  }
  const content = rb.content
  const crossover = rb.crossover
  const matrix = rb.matrix
  const routing = rb.routing
  const reason = rb.available ? null : rb.reason
  const folds = content === null ? null : t('planPage.layout.foldsValue', {
    count: intText(content.folds.length) ?? t('common.dash')
  })
  const matrixText =
    matrix === null
      ? null
      : t('planPage.layout.matrixValue', {
          rows: intText(matrix.rows) ?? t('common.dash'),
          cols: intText(matrix.cols) ?? t('common.dash')
        })
  return [
    fact(t('planPage.layout.field.sampleRate'), rateText(rb.sample_rate), true, reason),
    fact(t('planPage.layout.field.blockFrames'), intText(rb.block_size), true, reason, {
      suffix: t('unit.samples')
    }),
    fact(t('planPage.layout.field.inChannels'), intText(content?.in_channels ?? null), true, reason, {
      suffix: t('unit.channels')
    }),
    fact(t('planPage.layout.field.outLanes'), intText(content?.out_lanes ?? null), true, reason, {
      suffix: t('planPage.layout.laneSuffix')
    }),
    fact(t('planPage.layout.field.folds'), folds, true, reason),
    fact(t('planPage.layout.field.crossoverLanes'), intText(crossover?.lanes ?? null), true, reason),
    fact(t('planPage.layout.field.crossoverFilters'), intText(crossover === null ? null : crossover.filters.length), true, reason),
    fact(t('planPage.layout.field.matrix'), matrixText, true, reason),
    fact(t('planPage.layout.field.dacChannels'), intText(routing?.dac_channels ?? null), true, reason, {
      suffix: t('unit.channels')
    }),
    fact(t('planPage.layout.field.routes'), intText(routing === null ? null : routing.routes.length), true, reason),
    fact(t('planPage.layout.field.source'), textOrNull(rb.source), true, reason)
  ]
})

/* ------------------------------------------------------- 角色与通道名（只读） */

interface ChannelRow {
  lane: number
  dac: number | null
  output: string | null
  roleText: string | null
  enabledText: string | null
  reason: string | null
}

function outputText(physical: number, labelKey: string | null): string {
  return labelKey === null
    ? t('planPage.channel.unknownOutput', { channel: physical })
    : t('planPage.channel.outputValue', { label: t(labelKey), channel: physical })
}

/** 角色显示：canonical 代码 + speakerRole.* 本地化名；未知代码原样显示（不猜）。 */
function displayRole(role: string): string {
  if (!(SPEAKER_ROLES as readonly string[]).includes(role)) {
    return role
  }
  return t('planPage.channel.roleText', { code: role, name: t('speakerRole.' + role) })
}

const rolesKnown = computed(() => channels.value !== null && channels.value.speaker_roles !== null)

const channelTruth = computed<TruthKind>(() => {
  if (channels.value === null) {
    return 'notWired'
  }
  return rolesKnown.value ? 'actual' : 'unreported'
})

const channelRows = computed<ChannelRow[]>(() => {
  const info = channels.value
  if (info === null) {
    return []
  }
  return laneRows(info).map((row) => {
    const role = row.dac === null ? null : speakerRoleForDac(info, row.dac)
    const enabled = role === null ? null : role.enabled
    return {
      lane: row.lane,
      dac: row.dac,
      output: row.physical === null ? null : outputText(row.physical, row.labelKey),
      roleText: role === null ? null : displayRole(role.role),
      enabledText: enabled === null ? null : enabled ? t('common.yes') : t('common.no'),
      reason:
        role !== null
          ? null
          : rolesKnown.value
            ? t('planPage.channel.roleMissing')
            : t('planPage.channel.roleUnreported')
    }
  })
})

/** routing 段未知且没有 dac_map 兜底时才不画表（dac_map 是同一路由的 DAC 视角，可以画）。 */
const mappingUnknown = computed(() => {
  const info = channels.value
  return info !== null && info.mapping === null && info.output.dac_map === null
})
const mappingUnknownReason = computed(() => channelsReason('mapping') ?? t('planPage.channel.mappingUnknown'))
/** mapping 缺失但有 dac_map：表格来自 dac_map 兜底，页面必须说明来源（不是推测直通）。 */
const mappingFallback = computed(() => {
  const info = channels.value
  return info !== null && info.mapping === null && info.output.dac_map !== null
})

/* ---------------------------------------------------------------- 告示文本 */

const statusStaleText = computed(() => {
  const error = statusState.error
  return error === null || status.value === null
    ? null
    : t('planPage.notice.statusStale', { message: t(error.i18nKey) })
})

const channelsStaleText = computed(() => {
  const error = channelsError.value
  return error === null || channels.value === null
    ? null
    : t('planPage.notice.channelsStale', { message: t(error.i18nKey) })
})

/* ------------------------------------------------------------------ 操作 */

function onRefresh(): void {
  void refreshStatus()
  void refreshRouting()
}
</script>

<template>
  <div class="plan-page">
    <PageHeader title-key="nav.plan" subtitle-key="planPage.subtitle">
      <template #actions>
        <span class="plan-page__updated">{{ lastUpdateText }}</span>
        <el-button disabled :title="t('planPage.edit.pending')">
          <el-icon><Edit /></el-icon>
          <span>{{ t('planPage.edit.action') }}</span>
        </el-button>
        <el-button
          type="primary"
          plain
          :loading="refreshing"
          :disabled="refreshing"
          :aria-label="t('planPage.actions.refresh')"
          @click="onRefresh"
        >
          <el-icon v-if="!refreshing"><Refresh /></el-icon>
          <span>{{ t('planPage.actions.refresh') }}</span>
        </el-button>
      </template>
    </PageHeader>

    <div v-if="statusFatal" class="banner banner--danger" role="alert">
      <span>{{ t('planPage.notice.statusUnavailable') }}</span>
      <el-button size="small" @click="onRefresh">{{ t('common.retry') }}</el-button>
    </div>
    <div v-if="channelsFatal" class="banner banner--warn" role="status">
      <span>{{ t('planPage.notice.channelsUnavailable') }}</span>
      <span v-if="channelsError !== null" class="mono aux-text">{{ channelsError?.code }}</span>
      <el-button size="small" @click="onRefresh">{{ t('common.retry') }}</el-button>
    </div>
    <p v-if="statusStaleText !== null" class="banner banner--warn" role="status">{{ statusStaleText }}</p>
    <p v-if="channelsStaleText !== null" class="banner banner--warn" role="status">{{ channelsStaleText }}</p>

    <div class="grid-12 plan-page__grid">
      <PanelCard
        class="plan-page__span-6"
        title-key="planPage.plan.title"
        desc-key="planPage.plan.desc"
        :truth="planTruth"
      >
        <ul class="kv-list">
          <StatRow
            v-for="row in planRows"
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
        class="plan-page__span-6"
        title-key="planPage.layout.title"
        desc-key="planPage.layout.desc"
        :truth="layoutTruth"
      >
        <div v-if="readback === null" class="banner banner--warn" role="status">
          <div class="plan-page__banner-text">
            <strong>{{ t('planPage.layout.unavailableTitle') }}</strong>
            <span>{{ t('planPage.layout.unavailableDesc') }}</span>
          </div>
          <TruthTag kind="notWired" />
        </div>
        <p v-else-if="!readback.available" class="banner banner--warn" role="status">
          {{ t('planPage.layout.notAvailableReason', { reason: readbackUnavailableReason ?? t('planPage.reason.notReported') }) }}
        </p>
        <ul v-if="readback !== null" class="kv-list">
          <StatRow
            v-for="row in layoutRows"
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
        class="plan-page__span-12"
        title-key="planPage.channel.title"
        desc-key="planPage.channel.desc"
        :truth="channelTruth"
      >
        <template #actions>
          <span class="aux-text">{{ t('planPage.channel.count', { count: channelRows.length }) }}</span>
        </template>

        <div v-if="channels === null" class="banner banner--warn" role="status">
          <span>{{ t('planPage.notice.channelsUnavailable') }}</span>
          <el-button size="small" @click="onRefresh">{{ t('common.retry') }}</el-button>
        </div>
        <p v-else-if="mappingUnknown" class="banner banner--warn" role="status">
          {{ mappingUnknownReason }}
        </p>
        <p v-else-if="mappingFallback" class="aux-text">{{ t('planPage.channel.dacMapFallback') }}</p>

        <div v-if="channelRows.length > 0" class="plan-page__table-wrap">
          <table class="plan-table">
            <thead>
              <tr>
                <th>{{ t('planPage.channel.table.lane') }}</th>
                <th>{{ t('planPage.channel.table.dac') }}</th>
                <th>{{ t('planPage.channel.table.output') }}</th>
                <th>{{ t('planPage.channel.table.name') }}</th>
                <th>{{ t('planPage.channel.table.enabled') }}</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="row in channelRows" :key="row.lane">
                <td class="mono">{{ row.lane }}</td>
                <td class="mono">{{ row.dac ?? t('common.dash') }}</td>
                <td class="mono">{{ row.output ?? t('common.dash') }}</td>
                <td>
                  <span class="mono">{{ row.roleText ?? t('common.dash') }}</span>
                  <TruthTag v-if="row.roleText === null" kind="unreported" :reason="row.reason" />
                </td>
                <td class="mono">{{ row.enabledText ?? t('common.dash') }}</td>
              </tr>
            </tbody>
          </table>
        </div>
        <p v-else-if="channels !== null" class="aux-text">{{ t('planPage.channel.empty') }}</p>
      </PanelCard>

      <PanelCard
        class="plan-page__span-12"
        title-key="planPage.edit.title"
        desc-key="planPage.edit.desc"
        truth="notWired"
      >
        <p class="aux-text">{{ t('planPage.edit.pending') }}</p>
        <div class="plan-page__actions">
          <el-button disabled :title="t('planPage.edit.pending')">
            <el-icon><Edit /></el-icon>
            <span>{{ t('planPage.edit.action') }}</span>
          </el-button>
          <TruthTag kind="notWired" :reason="t('planPage.edit.pending')" />
        </div>
      </PanelCard>
    </div>
  </div>
</template>

<style scoped>
.plan-page {
  display: flex;
  flex-direction: column;
  gap: var(--khaen-space-4);
  min-width: 0;
}

.plan-page__updated {
  color: var(--khaen-text-muted);
  font-size: var(--khaen-font-aux);
  font-family: var(--khaen-font-mono);
  white-space: nowrap;
}

.plan-page__grid {
  min-width: 0;
}

.plan-page__span-6 {
  grid-column: span 6;
}

.plan-page__span-12 {
  grid-column: span 12;
}

@media (max-width: 767px) {
  .plan-page__span-6,
  .plan-page__span-12 {
    grid-column: span 12;
  }
}

.plan-page__banner-text {
  display: flex;
  flex-direction: column;
  gap: 2px;
  min-width: 0;
}

.plan-page__table-wrap {
  overflow-x: auto;
}

.plan-table {
  width: 100%;
  border-collapse: collapse;
  font-size: var(--khaen-font-aux);
}

.plan-table th,
.plan-table td {
  padding: 6px 8px;
  border-bottom: 1px solid var(--khaen-border);
  text-align: left;
  white-space: nowrap;
}

.plan-table th {
  color: var(--khaen-text-secondary);
  font-weight: 500;
}

.plan-table td .truth-tag {
  margin-left: var(--khaen-space-1);
}

.plan-page__actions {
  display: flex;
  align-items: center;
  gap: var(--khaen-space-2);
  flex-wrap: wrap;
}
</style>
