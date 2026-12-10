<script setup lang="ts">
/**
 * 通道属性页（/attrs）——回显 /api/channels 的 channels[].attr（API-SPEC v37 §3.9）。
 *
 * 只读纪律：
 * - 前端不推导属性，只显示后端算出来的值；缺失就是「未上报」，不回落默认值；
 * - **极性三列都要显示**：user / crossover / effective。
 *   LR2 自动反相(−1) 叠加用户手动反相(−1) = effective +1（同相），只显示结果会被以为「我的反相没生效」；
 * - `latency_ms` 为 null = 没有固定延迟要补偿（IIR），显示「无固定延迟」，不写成 0 ms；
 * - 区分两种缺失：没有 channels 数组 = 旧 daemon（未接入）；attr: null + 原因 = 已接入但该通道没算。
 */
import { computed, onMounted, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { Refresh } from '@element-plus/icons-vue'
import PageHeader from '@/components/PageHeader.vue'
import PanelCard from '@/components/PanelCard.vue'
import { ApiError } from '@/api/client'
import {
  CURRENT_IIR_COEFFS_REV,
  fetchChannelAttrs,
  isInverted,
  needsRecalc,
  type ChannelAttrRow,
  type ChannelAttrsSnapshot
} from '@/api/channelAttrs'

const { t } = useI18n({ useScope: 'global' })

const snapshot = ref<ChannelAttrsSnapshot | null>(null)
const loading = ref(false)
const error = ref<string | null>(null)

const rows = computed<ChannelAttrRow[]>(() => snapshot.value?.rows ?? [])
const isEmpty = computed(() => snapshot.value !== null && !snapshot.value.channelsMissing && rows.value.length === 0)
const notWired = computed(() => snapshot.value?.channelsMissing === true)

function polarityText(value: 1 | -1 | null): string {
  if (value === null) {
    return t('attrsPage.missing')
  }
  return isInverted(value) ? t('attrsPage.polarity.inverted') : t('attrsPage.polarity.normal')
}

function numText(value: number | null, digits = 1): string {
  return value === null ? '—' : value.toFixed(digits)
}

function filterText(type: string | null, hz: number | null): string {
  if (type === null && hz === null) {
    return '—'
  }
  if (hz === null) {
    return type ?? '—'
  }
  return type === null ? String(hz) : t('attrsPage.filterCell', { type, hz })
}

/**
 * latency_ms 的三种真实取值（daemon 确认）：
 * - `0`：IIR 有设计，已知没有固定延迟；
 * - `null` + missingReasons.latency_ms：FIR 有设计但采样率未知（待定，不是“无”）；
 * - `null` 且没有原因：没有分频设计（无）。
 */
function latencyText(value: number | null, reasons: Record<string, string>): string {
  if (value === null) {
    return 'latency_ms' in reasons ? t('attrsPage.latencyPending') : t('attrsPage.missing')
  }
  if (value === 0) {
    return t('attrsPage.latencyZero', { value: '0.0' })
  }
  return numText(value) + ' ms'
}

function reasonFor(reasons: Record<string, string>, field: string): string {
  return reasons[field] ?? ''
}

function anyReason(reasons: Record<string, string>): string {
  const keys = Object.keys(reasons)
  if (keys.length === 0) {
    return ''
  }
  return keys.map((key) => key + ': ' + reasons[key]).join('\n')
}

function channelLabel(row: ChannelAttrRow): string {
  return row.name ?? row.id
}

function channelMeta(row: ChannelAttrRow): string {
  const parts: string[] = []
  if (row.role !== null) {
    parts.push(row.role)
  }
  if (row.sink_id !== null) {
    parts.push(row.sink_id)
  }
  return parts.join(' · ')
}

async function load(): Promise<void> {
  loading.value = true
  error.value = null
  try {
    snapshot.value = await fetchChannelAttrs()
  } catch (cause) {
    snapshot.value = null
    error.value = cause instanceof ApiError ? cause.code : String(cause)
  } finally {
    loading.value = false
  }
}

onMounted(load)
</script>

<template>
  <div class="page">
    <PageHeader title-key="nav.attrs" subtitle-key="attrsPage.subtitle" hint-key="attrsPage.subtitleHint">
      <template #actions>
        <span v-if="snapshot && snapshot.configVersion !== null" class="meta">
          {{ t('attrsPage.version', { version: snapshot.configVersion }) }}
        </span>
        <span v-if="snapshot && snapshot.calibratedAt" class="meta">
          {{ t('attrsPage.calibratedAt', { time: snapshot.calibratedAt }) }}
        </span>
        <el-button size="small" :loading="loading" @click="load">
          <el-icon v-if="!loading"><Refresh /></el-icon>
          <span>{{ t('attrsPage.refresh') }}</span>
        </el-button>
      </template>
    </PageHeader>

    <PanelCard :title-key="'nav.attrs'" truth="actual">
      <p v-if="loading && snapshot === null" class="muted">{{ t('attrsPage.loading') }}</p>
      <p v-else-if="error !== null" class="error">{{ t('attrsPage.failed', { reason: error }) }}</p>

      <div v-else-if="notWired" class="empty">
        <p class="empty__title">{{ t('attrsPage.notWiredTitle') }}</p>
        <p class="empty__hint">{{ t('attrsPage.notWiredHint') }}</p>
      </div>

      <div v-else-if="isEmpty" class="empty">
        <p class="empty__title">{{ t('attrsPage.emptyTitle') }}</p>
        <p class="empty__hint">{{ t('attrsPage.emptyHint') }}</p>
      </div>

      <div v-else class="scroll">
        <table class="attr-table">
          <thead>
            <tr>
              <th scope="col">{{ t('attrsPage.table.channel') }}</th>
              <th scope="col">{{ t('attrsPage.table.polarityUser') }}</th>
              <th scope="col">{{ t('attrsPage.table.polarityCrossover') }}</th>
              <th scope="col">{{ t('attrsPage.table.polarityEffective') }}</th>
              <th scope="col">{{ t('attrsPage.table.delay') }}</th>
              <th scope="col">{{ t('attrsPage.table.level') }}</th>
              <th scope="col">{{ t('attrsPage.table.hpf') }}</th>
              <th scope="col">{{ t('attrsPage.table.lpf') }}</th>
              <th scope="col">{{ t('attrsPage.table.latency') }}</th>
              <th scope="col">{{ t('attrsPage.table.source') }}</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="row in rows" :key="row.id">
              <th scope="row">
                <span class="chan">{{ channelLabel(row) }}</span>
                <span v-if="channelMeta(row)" class="chan__meta">{{ channelMeta(row) }}</span>
                <span
                  v-if="anyReason(row.missingReasons)"
                  class="tag"
                  :title="anyReason(row.missingReasons)"
                >
                  {{ t('attrsPage.partial') }}
                </span>
                <span
                  v-if="row.attr && needsRecalc(row.attr.iir_coeffs_rev)"
                  class="tag tag--warn"
                  :title="t('attrsPage.coeffsStaleTitle', {
                    rev: row.attr.iir_coeffs_rev,
                    current: CURRENT_IIR_COEFFS_REV
                  })"
                >
                  {{ t('attrsPage.coeffsStale') }}
                </span>
              </th>
              <template v-if="row.attr">
                <td :title="row.attr.polarity_raw === null ? '' : t('attrsPage.rawPolarity', { value: row.attr.polarity_raw })">
                  {{ polarityText(row.attr.polarity_user) }}
                </td>
                <td>
                  {{ polarityText(row.attr.polarity_crossover) }}
                  <span v-if="row.attr.polarity_auto_inverted" class="tag">{{ t('attrsPage.autoInverted') }}</span>
                </td>
                <td :class="isInverted(row.attr.polarity_effective) ? 'pol--inv' : 'pol--pos'">
                  {{ polarityText(row.attr.polarity_effective) }}
                </td>
                <td>{{ numText(row.attr.delay_ms, 2) }}</td>
                <td>{{ numText(row.attr.level_db, 1) }}</td>
                <td :title="reasonFor(row.missingReasons, 'hpf_hz')">
                  {{ filterText(row.attr.hpf_type, row.attr.hpf_hz) }}
                </td>
                <td :title="reasonFor(row.missingReasons, 'lpf_hz')">
                  {{ filterText(row.attr.lpf_type, row.attr.lpf_hz) }}
                </td>
                <td class="muted">{{ latencyText(row.attr.latency_ms, row.missingReasons) }}</td>
                <td class="muted">{{ row.attr.source ?? '—' }}</td>
              </template>
              <td v-else :colspan="9" class="missing">
                {{ anyReason(row.missingReasons) || t('attrsPage.reasonTitle') }}
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </PanelCard>
  </div>
</template>

<style scoped>
.page { display: flex; flex-direction: column; gap: 12px; }
.meta { font-size: 12px; color: var(--khaen-text-muted); }
.muted { color: var(--khaen-text-muted); font-size: 12px; }
.error { margin: 0; font-size: var(--khaen-font-small); color: var(--khaen-danger); }
.empty { padding: 16px; border: 1px dashed var(--khaen-border); border-radius: 8px; }
.empty__title { margin: 0 0 4px; font-size: 13px; font-weight: 600; }
.empty__hint { margin: 0; font-size: 12px; color: var(--khaen-text-muted); }
.scroll { overflow-x: auto; }
.attr-table { border-collapse: collapse; font-size: 12px; width: 100%; }
.attr-table th, .attr-table td { border: 1px solid var(--khaen-border); padding: 6px 8px; text-align: center; white-space: nowrap; }
.attr-table thead th { background: rgba(255, 255, 255, 0.03); font-weight: 600; }
.attr-table tbody th { text-align: left; font-weight: 500; }
.chan { display: block; }
.chan__meta { display: block; font-size: 11px; color: var(--khaen-text-muted); }
.tag--warn { margin-left: 6px; border-color: var(--khaen-danger); color: var(--khaen-danger); }
.tag { display: inline-block; margin-left: 6px; padding: 0 6px; border-radius: var(--khaen-radius-tag); font-size: var(--khaen-font-micro-xs); border: 1px solid var(--khaen-warn-line); color: var(--khaen-warning); }
.pol--inv { color: var(--khaen-warning); font-weight: 600; }
.pol--pos { color: var(--khaen-success); font-weight: 600; }
.missing { text-align: left; color: var(--khaen-text-muted); }
</style>
