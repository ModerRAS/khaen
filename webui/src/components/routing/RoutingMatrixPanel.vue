<script setup lang="ts">
/**
 * 新路由矩阵面板（GET /api/routing，API-SPEC v33）——content 通道 → DAC 的真相视图。
 *
 * 纪律：
 * - cells 是唯一事实：没有条目 = 没有路由；空表合法（全部静音），不补直通；
 * - 断开连接保留最后一次 gain_db（后端如此返回），显示为灰行并注明；
 * - 延迟只显示 total_ms（物理），准入是另一口径，不混用、不用「≈2×D_max」估算；
 * - latency=null 时写「后端未上报」，不编 48000；
 * - 写入口只做预设套用（POST /api/routing:preset，expected_version 必带）：
 *   成功用响应里的全量 cells 直接重画；409 走错误分支，绝不把空 cells 当成功。
 */
import { computed, onMounted, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { ElMessage } from 'element-plus'
import { Refresh } from '@element-plus/icons-vue'
import { ApiClient, ApiError } from '@/api/client'
import {
  applyRoutingPreset,
  fetchRouting,
  type RoutingMatrix,
  type RoutingPresetName
} from '@/api/routingMatrix'

const { t } = useI18n({ useScope: 'global' })
const client = new ApiClient()

const matrix = ref<RoutingMatrix | null>(null)
const loading = ref(false)
const error = ref<string | null>(null)
const applying = ref<RoutingPresetName | null>(null)

const PRESETS: RoutingPresetName[] = ['center_downmix', 'lfe_assign', 'fanout']

const canWrite = computed(() => matrix.value !== null && matrix.value.version !== null)
const isEmpty = computed(() => matrix.value !== null && matrix.value.empty)

const cellMap = computed(() => {
  const map = new Map<string, { gain: number | null; connected: boolean }>()
  for (const cell of matrix.value?.cells ?? []) {
    map.set(cell.in_channel + '|' + cell.out_channel, { gain: cell.gain_db, connected: cell.connected })
  }
  return map
})

function cellFor(input: string, output: string): { gain: number | null; connected: boolean } {
  return cellMap.value.get(input + '|' + output) ?? { gain: null, connected: false }
}

function gainText(gain: number | null): string {
  if (gain === null) {
    return t('routingMatrix.table.none')
  }
  return t('routingMatrix.table.gain', { gain: gain.toFixed(1) })
}

function cellTitle(input: string, output: string): string {
  const cell = cellFor(input, output)
  if (cell.connected || cell.gain === null) {
    return ''
  }
  return t('routingMatrix.table.disconnected', { gain: cell.gain.toFixed(1) })
}

async function load(): Promise<void> {
  loading.value = true
  error.value = null
  try {
    matrix.value = await fetchRouting(client)
  } catch (cause) {
    matrix.value = null
    error.value = cause instanceof ApiError ? cause.code : String(cause)
  } finally {
    loading.value = false
  }
}

async function applyPreset(name: RoutingPresetName): Promise<void> {
  const current = matrix.value
  if (current === null || current.version === null || applying.value !== null) {
    return
  }
  applying.value = name
  try {
    const result = await applyRoutingPreset(client, {
      name,
      expected_version: current.version,
      request_id: 'preset-' + name + '-' + String(Date.now())
    })
    matrix.value = {
      ...current,
      cells: result.cells,
      version: result.version ?? current.version,
      empty: result.cells.length === 0
    }
    ElMessage.success(t('routingMatrix.presetApplied', { changed: result.changed ?? result.cells.length }))
  } catch (cause) {
    if (cause instanceof ApiError && cause.status === 409) {
      ElMessage.error(t('routingMatrix.presetConflict'))
    } else {
      ElMessage.error(t('routingMatrix.failed', { reason: cause instanceof ApiError ? cause.code : String(cause) }))
    }
  } finally {
    applying.value = null
  }
}

onMounted(load)
</script>

<template>
  <section class="rm" aria-live="polite">
    <header class="rm__head">
      <h3 class="rm__title">{{ t('routingMatrix.title') }}</h3>
      <div class="rm__meta">
        <span v-if="matrix && matrix.version !== null" class="rm__chip">
          {{ t('routingMatrix.version', { version: matrix.version }) }}
        </span>
        <span v-if="matrix" class="rm__chip" :class="'rm__chip--' + matrix.graph_id_status">
          {{
            matrix.graph_id_status === 'active'
              ? t('routingMatrix.graphActive')
              : matrix.graph_id_status === 'stale'
                ? t('routingMatrix.graphStale')
                : t('routingMatrix.graphUnknown')
          }}
        </span>
        <el-button size="small" :loading="loading" @click="load">
          <el-icon v-if="!loading"><Refresh /></el-icon>
          <span>{{ t('routingMatrix.refresh') }}</span>
        </el-button>
      </div>
    </header>

    <p class="rm__sub">{{ t('routingMatrix.subtitle') }}</p>

    <p v-if="loading && matrix === null" class="rm__muted">{{ t('routingMatrix.loading') }}</p>
    <p v-else-if="error !== null" class="rm__error">{{ t('routingMatrix.failed', { reason: error }) }}</p>

    <template v-else-if="matrix !== null">
      <div v-if="isEmpty" class="rm__empty">
        <p class="rm__empty-title">{{ t('routingMatrix.emptyTitle') }}</p>
        <p class="rm__empty-hint">{{ t('routingMatrix.emptyHint') }}</p>
      </div>

      <div class="rm__presets">
        <span class="rm__label">{{ t('routingMatrix.presetLabel') }}</span>
        <el-button
          v-for="preset in PRESETS"
          :key="preset"
          size="small"
          :disabled="!canWrite || applying !== null"
          :loading="applying === preset"
          @click="applyPreset(preset)"
        >
          {{ t('routingMatrix.preset.' + preset) }}
        </el-button>
      </div>

      <div v-if="!isEmpty" class="rm__scroll">
        <table class="rm__table">
          <thead>
            <tr>
              <th scope="col">{{ t('routingMatrix.table.input') }}</th>
              <th v-for="output in matrix.outputs" :key="output" scope="col">{{ output }}</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="input in matrix.inputs" :key="input.id">
              <th scope="row">
                <span class="rm__in-label">{{ input.label || input.id }}</span>
                <span v-if="input.source" class="rm__in-source">{{ input.source }}</span>
              </th>
              <td
                v-for="output in matrix.outputs"
                :key="input.id + '|' + output"
                :class="{ 'rm__cell--off': !cellFor(input.id, output).connected }"
                :title="cellTitle(input.id, output)"
              >
                {{ gainText(cellFor(input.id, output).gain) }}
              </td>
            </tr>
          </tbody>
        </table>
      </div>

      <footer class="rm__foot">
        <span v-if="matrix.latency">
          {{ t('routingMatrix.latency.total', { ms: matrix.latency.total_ms.toFixed(1) }) }}
          <span class="rm__muted">
            ·
            {{ t('routingMatrix.latency.admission', {
              used: matrix.latency.admission_samples ?? '—',
              budget: matrix.latency.budget_samples ?? '—'
            }) }}
          </span>
        </span>
        <span v-else class="rm__muted">{{ t('routingMatrix.latency.unknown') }}</span>
        <span class="rm__muted">· {{ t('routingMatrix.editNotWired') }}</span>
      </footer>
    </template>
  </section>
</template>

<style scoped>
.rm { display: flex; flex-direction: column; gap: 10px; padding: 14px 16px; border: 1px solid var(--khaen-border, #2a3542); border-radius: 10px; background: var(--khaen-panel, #131a22); }
.rm__head { display: flex; align-items: center; justify-content: space-between; gap: 12px; flex-wrap: wrap; }
.rm__title { margin: 0; font-size: 14px; font-weight: 600; }
.rm__meta { display: flex; align-items: center; gap: 8px; }
.rm__chip { font-size: 12px; padding: 2px 8px; border-radius: 999px; border: 1px solid var(--khaen-border, #2a3542); color: var(--khaen-text-muted, #8a96a3); }
.rm__chip--active { color: #5ec27a; border-color: rgba(94, 194, 122, 0.4); }
.rm__chip--stale { color: #d8a03a; border-color: rgba(216, 160, 58, 0.4); }
.rm__sub { margin: 0; font-size: 12px; line-height: 1.6; color: var(--khaen-text-muted, #8a96a3); }
.rm__muted { color: var(--khaen-text-muted, #8a96a3); font-size: 12px; }
.rm__error { margin: 0; font-size: 12px; color: #e06c75; }
.rm__empty { padding: 14px; border: 1px dashed var(--khaen-border, #2a3542); border-radius: 8px; }
.rm__empty-title { margin: 0 0 4px; font-size: 13px; font-weight: 600; }
.rm__empty-hint { margin: 0; font-size: 12px; color: var(--khaen-text-muted, #8a96a3); }
.rm__presets { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
.rm__label { font-size: 12px; color: var(--khaen-text-muted, #8a96a3); }
.rm__scroll { overflow-x: auto; }
.rm__table { border-collapse: collapse; font-size: 12px; }
.rm__table th, .rm__table td { border: 1px solid var(--khaen-border, #2a3542); padding: 6px 8px; text-align: center; white-space: nowrap; }
.rm__table thead th { background: rgba(255, 255, 255, 0.03); font-weight: 600; }
.rm__table tbody th { text-align: left; font-weight: 500; }
.rm__in-label { display: block; }
.rm__in-source { display: block; font-size: 11px; color: var(--khaen-text-muted, #8a96a3); }
.rm__cell--off { color: var(--khaen-text-muted, #8a96a3); opacity: 0.55; }
.rm__foot { display: flex; gap: 8px; flex-wrap: wrap; font-size: 12px; }
</style>
