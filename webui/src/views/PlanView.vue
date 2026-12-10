<script setup lang="ts">
/**
 * 方案页（终版设计 prototype-v2/plan.html）。
 *
 * 只回答「用哪一套方案」，不展示声道结构（那是「设备与映射 / 通道属性」的事）。
 * 数据：GET /api/status.plan（当前生效方案）+ GET /api/plan/history（历史版本）。
 * 写入：回滚/上传/下载尚未接入 —— 按终版纪律**静默禁用 + tooltip**，不在页面上写说明文。
 */
import { computed, onMounted, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { Refresh } from '@element-plus/icons-vue'
import { createChannelsApi, type PlanHistoryEntry } from '@/api/channels'
import { ApiClient, ApiError } from '@/api/client'
import { refreshStatus, statusState } from '@/stores/status'

const { t } = useI18n({ useScope: 'global' })
const client = new ApiClient()
const api = createChannelsApi(client)

const history = ref<PlanHistoryEntry[]>([])
const loading = ref(false)
const error = ref<string | null>(null)

const plan = computed(() => statusState.data?.plan ?? null)
const graphId = computed(() => plan.value?.graph_id ?? null)
const version = computed(() => plan.value?.version ?? null)
const latency = computed(() => plan.value?.latency_samples ?? null)
const source = computed(() => plan.value?.source ?? null)

const shortGraph = computed(() => {
  const id = graphId.value
  if (id === null) return t('planV2.unknown')
  return id.length > 12 ? id.slice(0, 8) + '…' + id.slice(-4) : id
})

function timeText(entry: PlanHistoryEntry): string {
  const raw = (entry as { recorded_at?: string | null }).recorded_at ?? null
  if (raw === null) return t('planV2.unknown')
  return raw.replace('T', ' ').slice(5, 16)
}

async function load(): Promise<void> {
  loading.value = true
  error.value = null
  try {
    const result = await api.fetchPlanHistory()
    history.value = result.versions
  } catch (cause) {
    history.value = []
    error.value = cause instanceof ApiError ? cause.code : String(cause)
  } finally {
    loading.value = false
  }
}

onMounted(() => {
  void refreshStatus()
  void load()
})
</script>

<template>
  <div class="plan-v2">
    <header class="k-pagehead">
      <h1>{{ t('planV2.title') }}</h1>
      <div class="sub">{{ t('planV2.sub') }}</div>
      <span class="k-spacer" />
      <span class="k-own k-own--readonly">{{ t('planV2.readonly') }}</span>
      <button class="k-btn k-btn--sm ghost" type="button" :disabled="loading" @click="load">
        <el-icon><Refresh /></el-icon>
      </button>
    </header>

    <section class="k-card">
      <div class="k-between">
        <h3>{{ t('planV2.current') }}</h3>
        <span class="k-badge">{{ t('planV2.sourceTag', { source: source ?? t('planV2.unknown') }) }}</span>
      </div>

      <p v-if="version === null" class="k-empty solo">
        <span class="t">{{ t('planV2.noPlan') }}</span>
      </p>

      <div v-else class="k-grid c4 facts">
        <div>
          <div class="t">{{ t('planV2.graphId') }}</div>
          <div class="k-mono">{{ shortGraph }}</div>
        </div>
        <div>
          <div class="t">{{ t('planV2.version') }}</div>
          <div class="v">v{{ version }}</div>
        </div>
        <div>
          <div class="t">{{ t('planV2.latency') }}</div>
          <div class="v">{{ latency === null ? t('planV2.unknown') : latency.toLocaleString('en-US') }}</div>
        </div>
        <div>
          <div class="t">{{ t('planV2.segments') }}</div>
          <div class="v">{{ t('planV2.unknown') }}</div>
        </div>
      </div>

      <div class="k-row actions">
        <button class="k-btn ghost" type="button" disabled :title="t('planV2.notAvailable')">
          {{ t('planV2.download') }}
        </button>
        <button class="k-btn ghost" type="button" disabled :title="t('planV2.notAvailable')">
          {{ t('planV2.upload') }}
        </button>
        <button class="k-btn ghost" type="button" disabled :title="t('planV2.notAvailable')">
          {{ t('planV2.openHistory') }}
        </button>
      </div>
    </section>

    <section class="k-card">
      <div class="k-between">
        <h3>{{ t('planV2.history') }}</h3>
        <span class="k-small k-dim">{{ t('planV2.historyHint') }}</span>
      </div>

      <p v-if="error !== null" class="k-small k-dim error">{{ t('planV2.unknown') }}: {{ error }}</p>
      <p v-else-if="history.length === 0" class="k-small k-dim empty">{{ t('planV2.empty') }}</p>

      <table v-else class="k-table history">
        <thead>
          <tr>
            <th>{{ t('planV2.colVersion') }}</th>
            <th>{{ t('planV2.colSource') }}</th>
            <th>{{ t('planV2.colTime') }}</th>
            <th>{{ t('planV2.colAction') }}</th>
          </tr>
        </thead>
        <tbody>
          <tr v-for="entry in history" :key="entry.version">
            <td class="s">v{{ entry.version }}</td>
            <td>{{ entry.source ?? t('planV2.unknown') }}</td>
            <td class="k-mono">{{ timeText(entry) }}</td>
            <td>
              <span v-if="entry.version === version" class="k-badge ok">{{ t('planV2.currentRow') }}</span>
              <button v-else class="k-btn k-btn--sm ghost" type="button" disabled :title="t('planV2.notAvailable')">
                {{ t('planV2.rollback') }}
              </button>
            </td>
          </tr>
        </tbody>
      </table>
    </section>
  </div>
</template>

<style scoped>
.plan-v2 {
  display: flex;
  flex-direction: column;
  gap: 16px;
}

.facts {
  margin-top: 14px;
  gap: 16px;
}

.facts .t {
  font-size: var(--khaen-font-small);
  color: var(--khaen-text-dim);
}

.facts .v {
  margin-top: 6px;
  font-size: var(--khaen-font-body);
  font-weight: 600;
  color: var(--khaen-text);
}

.actions {
  margin-top: 16px;
  gap: 10px;
  flex-wrap: wrap;
}

.solo {
  margin-top: 14px;
}

.history {
  margin-top: 12px;
}

.empty,
.error {
  margin-top: 12px;
}
</style>
