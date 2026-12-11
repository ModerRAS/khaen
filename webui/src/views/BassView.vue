<script setup lang="ts">
/**
 * 低音分配页（/bass）——通道对分频 + 角色级设计 + 低音关系，数据来自 /api/bass。
 *
 * 纪律：
 * - 采样率未知（sample_rate: null）时，任何“样本→毫秒”的换算都不做，延迟显示「待定」；
 * - taps→ms 优先查 /api/limits 的对照表（后端按当前 plan_rate 算），查不到也显示「待定」，
 *   不用 (taps−1)/2/fs 自己算（两处舍入会不一致）；
 * - 空数组是合法状态（还没有配置），不是故障；
 * - 本页只读：写入（PUT /api/bass）尚未接入，明确标注，不放假按钮。
 */
import { computed, onMounted, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import RefreshButton from '@/components/RefreshButton.vue'
import { ElMessage } from 'element-plus'
import { ApiError } from '@/api/client'
import { apiClient } from '@/stores/session'
import { fetchBass, writeBassRebase, type BassRelation, type BassSnapshot } from '@/api/bass'
import { fetchChannelAttrs } from '@/api/channelAttrs'
import { clearPendingLayer, setPendingLayer, type PendingEntry } from '@/stores/pending'

const { t } = useI18n({ useScope: 'global' })

const client = apiClient
const snapshot = ref<BassSnapshot | null>(null)
const savingKey = ref<string | null>(null)
const loading = ref(false)
const error = ref<string | null>(null)
/** 本地草稿：改动只落这里，统一由顶栏「应用」下发，不再逐项写。 */
const draft = ref<BassSnapshot | null>(null)
const view = computed<BassSnapshot | null>(() => draft.value ?? snapshot.value)

const channelLatency = ref(new Map<string, number | null>())
const sampleRateUnknown = computed(() => snapshot.value !== null && snapshot.value.sampleRate === null)

function modeText(mode: string | null): string {
  if (mode === null) {
    return t('bassPage.dash')
  }
  return mode === 'iir' ? t('bassPage.mode.iir') : mode === 'fir' ? t('bassPage.mode.fir') : mode
}

function bandText(band: { family: string | null; order: number | null } | null): string {
  if (band === null || band.family === null) {
    return t('bassPage.dash')
  }
  return t('bassPage.pairs.band', { family: band.family, order: band.order ?? '' })
}

/**
 * 群延迟：**只显示后端给的 attr.latency_ms**，不按 taps 推算。
 * 原因：taps 是**单侧**设计长度；同一通道 hpf+lpf 同时启用时实际卷积长度是 2×taps−1、群延迟约翻倍，
 * 用 taps 查表会少显示一半（DSP 实测：1024 taps 双侧 → 2047 长度、D=1023）。
 */
function pairLatency(low: string | null, high: string | null): string {
  const values = [low, high]
    .map((channel) => (channel === null ? null : channelLatency.value.get(channel) ?? null))
    .filter((value): value is number => typeof value === 'number')
  if (values.length === 0) {
    return t('bassPage.roles.latencyPending')
  }
  return Math.max(...values).toFixed(1) + ' ms'
}

function pairLatencyPending(low: string | null, high: string | null): boolean {
  return [low, high].every((channel) => channel === null || channelLatency.value.get(channel) == null)
}

function roleLatency(value: number | null): string {
  if (value === null) {
    return t('bassPage.roles.latencyPending')
  }
  return value.toFixed(1) + ' ms'
}

function requestId(tag: string): string {
  return tag + '-' + String(Date.now()) + '-' + Math.random().toString(36).slice(2, 8)
}

/** 关系开关：整表替换 relations（服务端按数组覆盖），带 expected_version，409 自动重读重放。 */
async function toggleRelation(index: number): Promise<void> {
  const current = view.value
  if (current === null || current.relations[index] === undefined) {
    return
  }
  const next: BassRelation[] = current.relations.map((item, position) =>
    position === index ? { ...item, enabled: !(item.enabled ?? true) } : item
  )
  draft.value = { ...current, relations: next }
  publishPending()
}

/** 角色级分频点：本地只校验“非负 + hpf<lpf”，上限交给服务端（不硬编码后端常量）。 */
async function commitRoleHz(index: number, field: 'hpf_hz' | 'lpf_hz', raw: string): Promise<void> {
  const current = view.value
  const role = current?.roleCrossovers[index]
  if (current === null || role === undefined) {
    return
  }
  const value = Number(raw)
  if (!Number.isFinite(value) || value < 0) {
    ElMessage.error(t('bassPage.write.invalidNumber'))
    return
  }
  const nextHpf = field === 'hpf_hz' ? value : role.hpf_hz ?? 0
  const nextLpf = field === 'lpf_hz' ? value : role.lpf_hz ?? 0
  if (nextHpf > 0 && nextLpf > 0 && nextHpf >= nextLpf) {
    ElMessage.error(t('bassPage.write.hpfAboveLpf'))
    return
  }
  const next = current.roleCrossovers.map((item, position) =>
    position === index ? { ...item, [field]: value } : item
  )
  draft.value = { ...current, roleCrossovers: next }
  publishPending()
}

/** 登记到顶栏清单：整表一次写入（relations + roleCrossovers），应用后回读比对。 */
function publishPending(): void {
  const target = draft.value
  const base = snapshot.value
  if (target === null || base === null) {
    clearPendingLayer('bass')
    return
  }
  const entries: PendingEntry[] = []
  target.relations.forEach((relation, index) => {
    const before = base.relations[index]
    if (before !== undefined && (before.enabled ?? true) !== (relation.enabled ?? true)) {
      entries.push({
        key: 'relation.' + String(index),
        label: 'relation ' + String(index + 1),
        from: String(before.enabled ?? true),
        to: String(relation.enabled ?? true)
      })
    }
  })
  target.roleCrossovers.forEach((role, index) => {
    const before = base.roleCrossovers[index]
    if (before === undefined) return
    for (const field of ['hpf_hz', 'lpf_hz'] as const) {
      if ((before[field] ?? null) !== (role[field] ?? null)) {
        entries.push({
          key: 'role.' + String(index) + '.' + field,
          label: role.role + ' · ' + field,
          from: before[field] === null ? t('bassPage.dash') : String(before[field]),
          to: role[field] === null ? t('bassPage.dash') : String(role[field])
        })
      }
    }
  })
  if (entries.length === 0) {
    clearPendingLayer('bass')
    return
  }
  setPendingLayer({
    key: 'bass',
    group: t('nav.bass'),
    entries,
    apply: async (): Promise<void> => {
      await writeBassRebase(client, { relations: target.relations, roleCrossovers: target.roleCrossovers }, { requestId: (attempt) => requestId('bass-apply-a' + attempt) })
      await load()
      const live = snapshot.value
      let bad = 0
      target.relations.forEach((relation, index) => {
        const got = live?.relations[index]
        if (got === undefined || (got.enabled ?? true) !== (relation.enabled ?? true)) bad += 1
      })
      target.roleCrossovers.forEach((role, index) => {
        const got = live?.roleCrossovers[index]
        if (got === undefined || (got.hpf_hz ?? null) !== (role.hpf_hz ?? null) || (got.lpf_hz ?? null) !== (role.lpf_hz ?? null)) bad += 1
      })
      if (bad > 0) throw new Error(t('bassPage.write.readbackMismatch', { count: bad }))
      draft.value = null
    },
    discard: (): void => {
      draft.value = null
      clearPendingLayer('bass')
    }
  })
}

async function load(): Promise<void> {
  loading.value = true
  error.value = null
  try {
    const [bass, channels] = await Promise.all([fetchBass(), fetchChannelAttrs()])
    const map = new Map<string, number | null>()
    for (const row of channels.rows) {
      map.set(row.id, row.attr?.latency_ms ?? null)
    }
    channelLatency.value = map
    snapshot.value = bass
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
    <header class="k-pagehead">
      <h1>{{ t('bassPage.title') }}</h1>
      <div class="sub">{{ t('bassPage.sub') }}</div>
      <span class="k-spacer" />
      <span v-if="sampleRateUnknown" class="k-badge warn">{{ t('bassPage.sampleRateUnknown') }}</span>
      <span class="k-own">{{ t('bassPage.editable') }}</span>
      <RefreshButton :busy="loading" @click="load" />
    </header>

    <p v-if="loading && view === null" class="muted">{{ t('bassPage.loading') }}</p>
    <p v-else-if="error !== null" class="error">{{ t('bassPage.failed', { reason: error }) }}</p>

    <template v-else-if="view !== null">
      <p v-if="sampleRateUnknown" class="notice">{{ t('bassPage.sampleRateHint') }}</p>

      <section class="k-card">
      <h3>{{ t('bassPage.pairs.title') }}</h3>
        <div v-if="view.crossovers.length === 0" class="k-empty">
          <p class="t">{{ t('bassPage.pairs.empty') }}</p>
          <p class="h">{{ t('bassPage.pairs.emptyHint') }}</p>
        </div>
        <div v-else class="scroll">
          <table class="k-table">
            <thead>
              <tr>
                <th>{{ t('bassPage.pairs.fc') }}</th>
                <th>{{ t('bassPage.pairs.low') }}</th>
                <th>{{ t('bassPage.pairs.high') }}</th>
                <th>{{ t('bassPage.pairs.mode') }}</th>
                <th>{{ t('bassPage.pairs.taps') }}</th>
                <th :title="t('bassPage.pairs.latencyHint')">{{ t('bassPage.pairs.latency') }}</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="pair in view.crossovers" :key="pair.id">
                <td>{{ pair.fc_hz === null ? '—' : pair.fc_hz + ' Hz' }}</td>
                <td>
                  {{ pair.low?.channel ?? '—' }}
                  <span class="band">{{ bandText(pair.low) }}</span>
                </td>
                <td>
                  {{ pair.high?.channel ?? '—' }}
                  <span class="band">{{ bandText(pair.high) }}</span>
                </td>
                <td>{{ modeText(pair.high?.mode ?? null) }}</td>
                <td>{{ pair.high?.taps ?? '—' }}</td>
                <td class="muted" :title="pairLatencyPending(pair.low?.channel ?? null, pair.high?.channel ?? null) ? t('bassPage.roles.latencyPendingHint') : ''">
                  {{ pairLatency(pair.low?.channel ?? null, pair.high?.channel ?? null) }}
                </td>
              </tr>
            </tbody>
          </table>
        </div>
      </section>

      <section class="k-card">
      <h3>{{ t('bassPage.roles.title') }}</h3>
        <div v-if="view.roleCrossovers.length === 0" class="k-empty">
          <p class="t">{{ t('bassPage.roles.empty') }}</p>
        </div>
        <div v-else class="scroll">
          <table class="k-table">
            <thead>
              <tr>
                <th>{{ t('bassPage.roles.role') }}</th>
                <th>{{ t('bassPage.pairs.mode') }}</th>
                <th>{{ t('bassPage.roles.hpf') }}</th>
                <th>{{ t('bassPage.roles.lpf') }}</th>
                <th>{{ t('bassPage.roles.autoInvert') }}</th>
                <th>{{ t('bassPage.roles.latency') }}</th>
                <th>{{ t('bassPage.roles.source') }}</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="(role, index) in view.roleCrossovers" :key="role.role ?? index">
                <td>{{ role.role ?? '—' }}</td>
                <td>{{ modeText(role.mode) }}</td>
                <td>
                  <el-input-number
                    :model-value="role.hpf_hz ?? 0"
                    :min="0"
                    :step="5"
                    size="small"
                    controls-position="right"
                    :disabled="savingKey !== null"
                    @change="(value: number | undefined) => commitRoleHz(index, 'hpf_hz', String(value ?? 0))"
                  />
                  <span class="band">{{ role.hpf_type ?? 'LR4' }}</span>
                </td>
                <td>
                  <el-input-number
                    :model-value="role.lpf_hz ?? 0"
                    :min="0"
                    :step="5"
                    size="small"
                    controls-position="right"
                    :disabled="savingKey !== null"
                    @change="(value: number | undefined) => commitRoleHz(index, 'lpf_hz', String(value ?? 0))"
                  />
                  <span class="band">{{ role.lpf_type ?? 'LR4' }}</span>
                </td>
                <td>
                  <span v-if="role.auto_invert === true" class="tag">{{ t('bassPage.roles.autoInvert') }}</span>
                  <span v-else class="muted">—</span>
                </td>
                <td class="muted" :title="role.latency_ms === null ? t('bassPage.roles.latencyPendingHint') : ''">
                  {{ roleLatency(role.latency_ms) }}
                </td>
                <td class="muted">{{ role.source ?? '—' }}</td>
              </tr>
            </tbody>
          </table>
        </div>
      </section>

      <section class="k-card">
      <h3>{{ t('bassPage.relations.title') }}</h3>
        <div v-if="view.relations.length === 0" class="k-empty">
          <p class="t">{{ t('bassPage.relations.empty') }}</p>
          <p class="h">{{ t('bassPage.relations.emptyHint') }}</p>
        </div>
        <div v-else class="scroll">
          <table class="k-table">
            <thead>
              <tr>
                <th>{{ t('bassPage.relations.from') }}</th>
                <th>{{ t('bassPage.relations.to') }}</th>
                <th>{{ t('bassPage.relations.enabled') }}</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="(relation, index) in view.relations" :key="index">
                <td>{{ relation.from_role ?? '—' }}</td>
                <td>{{ relation.to_sub ?? '—' }}</td>
                <td :title="relation.enabled === false ? t('bassPage.relations.disabledHint') : ''">
                  <el-switch
                    :model-value="relation.enabled ?? true"
                    :loading="savingKey === 'relation-' + index"
                    :disabled="savingKey !== null"
                    @change="toggleRelation(index)"
                  />
                  <span v-if="relation.enabled === false" class="tag tag--off">{{ t('bassPage.relations.disabled') }}</span>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
      </section>

      <section class="k-card">
      <h3>{{ t('bassPage.suggestion.title') }}</h3>
        <p class="muted">{{ t('bassPage.suggestion.unavailable') }}</p>
      </section>

      <p class="muted">{{ t('bassPage.write.hint') }}</p>
    </template>
  </div>
</template>

<style scoped>
.page { display: flex; flex-direction: column; gap: 12px; }
.meta { font-size: 12px; color: var(--khaen-text-muted); }
.meta--warn { color: var(--khaen-warning); }
.muted { color: var(--khaen-text-muted); font-size: 12px; }
.notice { margin: 0; padding: 8px 12px; border: 1px solid var(--khaen-warn-line); border-radius: var(--khaen-radius-table); font-size: var(--khaen-font-small); color: var(--khaen-warn-text); background: var(--khaen-warn-bg); }
.error { margin: 0; font-size: var(--khaen-font-small); color: var(--khaen-danger); }
.empty { padding: 14px; border: 1px dashed var(--khaen-border); border-radius: 8px; }
.empty__title { margin: 0 0 4px; font-size: 13px; font-weight: 600; }
.empty__hint { margin: 0; font-size: 12px; color: var(--khaen-text-muted); }
.scroll { overflow-x: auto; }
.tbl { border-collapse: collapse; font-size: 12px; width: 100%; }
.tbl th, .tbl td { border: 1px solid var(--khaen-border); padding: 6px 8px; text-align: center; white-space: nowrap; }
.tbl thead th { background: rgba(255, 255, 255, 0.03); font-weight: 600; }
.band { display: inline-block; margin-left: 6px; color: var(--khaen-text-muted); }
.tag--off { border-color: var(--khaen-border-strong); color: var(--khaen-text-muted); }
.tag { display: inline-block; padding: 0 6px; border-radius: var(--khaen-radius-tag); font-size: var(--khaen-font-micro-xs); border: 1px solid var(--khaen-warn-line); color: var(--khaen-warning); }
</style>
