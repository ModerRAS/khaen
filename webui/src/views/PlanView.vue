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
import RefreshButton from '@/components/RefreshButton.vue'
import { createChannelsApi, type PlanHistoryEntry } from '@/api/channels'
import { fetchChannelAttrs, type ChannelAttrsSnapshot } from '@/api/channelAttrs'
import { createAes67Api, type Aes67StreamSettings } from '@/api/aes67'
import { ApiClient, ApiError } from '@/api/client'
import { refreshStatus, statusState } from '@/stores/status'

const { t } = useI18n({ useScope: 'global' })
const client = new ApiClient()
const api = createChannelsApi(client)

/**
 * 三个 tab 对应 channels-demo.html 的三件事：方案版本 / 结构 / 通道属性。
 * 这里只**读**；编辑各自归 AES67 输入、设备与映射、通道属性三页（单一编辑者原则）。
 */
type PlanTab = 'plan' | 'struct' | 'attr'
const tab = ref<PlanTab>('plan')
const attrs = ref<ChannelAttrsSnapshot | null>(null)
const streams = ref<Aes67StreamSettings[]>([])
const structLoading = ref(false)
const structError = ref<string | null>(null)

const aes67Api = createAes67Api(client)

const usedDacs = computed(() => attrs.value === null ? 0 : attrs.value.rows.filter((row) => row.role !== null).length)
const channelCount = computed(() => attrs.value === null ? null : attrs.value.rows.length)

function polarityText(row: { attr: { polarity_effective: number | null } | null }): string {
  const value = row.attr?.polarity_effective ?? null
  if (value === null) return t('planV2.unknown')
  return value === -1 ? '−1' : '+1'
}

function msText(value: number | null): string {
  return value === null ? t('planV2.unknown') : value.toFixed(1)
}

async function loadKinds(): Promise<void> {
  if (structLoading.value) return
  structLoading.value = true
  structError.value = null
  try {
    const [attrSnapshot, input] = await Promise.all([fetchChannelAttrs(client), aes67Api.getInput()])
    attrs.value = attrSnapshot
    streams.value = input.config === null ? [] : input.config.streams
  } catch (err) {
    structError.value = err instanceof ApiError ? err.message : String(err)
  } finally {
    structLoading.value = false
  }
}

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
  void loadKinds()
})
</script>

<template>
  <div class="plan-v2">
    <header class="k-pagehead">
      <h1>{{ t('planV2.title') }}</h1>
      <div class="sub">{{ t('planV2.sub') }}</div>
      <span class="k-spacer" />
      <span class="k-own k-own--readonly">{{ t('planV2.readonly') }}</span>
      <RefreshButton :busy="loading" @click="load" />
    </header>

    <nav class="k-tabs" role="tablist">
      <button
        v-for="item in ([
          { id: 'plan', key: 'planV2.tab.plan' },
          { id: 'struct', key: 'planV2.tab.struct' },
          { id: 'attr', key: 'planV2.tab.attr' }
        ] as const)"
        :key="item.id"
        class="k-tab"
        :class="{ on: tab === item.id }"
        type="button"
        role="tab"
        :aria-selected="tab === item.id"
        @click="tab = item.id"
      >
        {{ t(item.key) }}
      </button>
    </nav>

    <section v-if="tab === 'plan'" class="k-card">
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

    <section v-if="tab === 'plan'" class="k-card">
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
    <section v-if="tab === 'struct'" class="k-card struct">
      <div class="k-between">
        <h3>{{ t('planV2.struct.inputs') }}</h3>
        <span class="k-small k-dim">{{ t('planV2.struct.readonlyHint') }}</span>
      </div>

      <p v-if="structError !== null" class="k-small k-dim">{{ t('planV2.unknown') }}: {{ structError }}</p>
      <p v-else-if="streams.length === 0" class="k-empty solo">
        <span class="t">{{ t('planV2.struct.noStreams') }}</span>
      </p>
      <table v-else class="k-table struct__table">
        <thead>
          <tr>
            <th>#</th>
            <th>{{ t('planV2.struct.group') }}</th>
            <th>{{ t('planV2.struct.port') }}</th>
            <th>PT</th>
            <th>{{ t('planV2.struct.channels') }}</th>
            <th>{{ t('planV2.struct.map') }}</th>
            <th>{{ t('planV2.struct.name') }}</th>
          </tr>
        </thead>
        <tbody>
          <tr v-for="(stream, index) in streams" :key="index">
            <td class="k-mono dim">{{ index + 1 }}</td>
            <td class="k-mono">{{ stream.group }}</td>
            <td class="k-mono">{{ stream.port }}</td>
            <td class="k-mono">{{ stream.payload_type }}</td>
            <td class="k-mono">{{ stream.channels }}</td>
            <td class="k-mono">{{ stream.map.length === 0 ? t('planV2.unknown') : stream.map[0] }}</td>
            <td>{{ stream.name ?? t('planV2.unknown') }}</td>
          </tr>
        </tbody>
      </table>

      <p class="k-small k-dim struct__foot">{{ t('planV2.struct.summary', { streams: streams.length, channels: streams.reduce((sum, item) => sum + item.channels, 0) }) }}</p>
      <p class="k-small k-dim">{{ t('planV2.struct.editHint') }}</p>
    </section>

    <section v-if="tab === 'struct'" class="k-card struct">
      <div class="k-between">
        <h3>{{ t('planV2.struct.outputs') }}</h3>
        <span class="k-small k-dim">{{ t('planV2.struct.usedHint', { used: usedDacs, total: channelCount ?? t('planV2.unknown') }) }}</span>
      </div>
      <div class="k-chips">
        <span v-for="row in attrs ? attrs.rows : []" :key="row.id" class="k-chip" :class="{ on: row.role !== null }">
          {{ row.index === null ? row.id : row.index + ' · ' + (row.role ?? t('planV2.struct.unassigned')) }}
        </span>
      </div>
      <p class="k-small k-dim">{{ t('planV2.struct.outputEditHint') }}</p>
    </section>

    <section v-if="tab === 'attr'" class="k-card struct">
      <div class="k-between">
        <h3>{{ t('planV2.attr.title') }}</h3>
        <span class="k-small k-dim">{{ t('planV2.attr.readonlyHint') }}</span>
      </div>

      <p v-if="attrs === null || attrs.channelsMissing" class="k-empty solo">
        <span class="t">{{ t('planV2.attr.unavailable') }}</span>
      </p>
      <table v-else class="k-table struct__table">
        <thead>
          <tr>
            <th>DAC</th>
            <th>{{ t('planV2.attr.label') }}</th>
            <th>{{ t('planV2.attr.polarity') }}</th>
            <th>{{ t('planV2.attr.delay') }}</th>
            <th>{{ t('planV2.attr.level') }}</th>
            <th>HPF</th>
            <th>LPF</th>
          </tr>
        </thead>
        <tbody>
          <tr v-for="row in attrs.rows" :key="row.id">
            <td class="k-mono dim">{{ row.index ?? t('planV2.unknown') }}</td>
            <td>
              <strong>{{ row.role ?? t('planV2.attr.unassigned') }}</strong>
              <span v-if="row.name" class="k-small k-dim"> {{ row.name }}</span>
            </td>
            <td class="k-mono">{{ polarityText(row) }}</td>
            <td class="k-mono">{{ msText(row.attr?.delay_ms ?? null) }}</td>
            <td class="k-mono">{{ msText(row.attr?.level_db ?? null) }}</td>
            <td class="k-mono">{{ row.attr?.hpf_hz === null || row.attr?.hpf_hz === undefined ? t('common.dash') : row.attr.hpf_hz + ' Hz' }}</td>
            <td class="k-mono">{{ row.attr?.lpf_hz === null || row.attr?.lpf_hz === undefined ? t('common.dash') : row.attr.lpf_hz + ' Hz' }}</td>
          </tr>
        </tbody>
      </table>

      <p class="k-small k-dim">{{ t('planV2.attr.editHint') }}</p>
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
