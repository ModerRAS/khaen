<script setup lang="ts">
/**
 * 新路由矩阵面板（GET/PUT /api/routing，API-SPEC v35）——content 通道 → DAC 的真相视图 + 逐格编辑。
 *
 * 纪律：
 * - cells 是唯一事实：没有条目 = 没有路由；空表合法（全部静音），不补直通；
 * - 断开连接保留最后一次 gain_db（后端如此返回），显示为灰行并注明；
 * - 延迟只显示 total_ms（物理），准入是另一口径，不混用、不用「≈2×D_max」估算；
 * - latency=null 时写「后端未上报」，不编 48000；
 * - 写入一律带 expected_version + request_id：成功用响应里的全量 cells 重画（不是本地 diff 猜测）；
 *   409 走版本冲突提示，绝不把空 cells 当成功；不做乐观更新（写失败要能看出来）。
 */
import { computed, nextTick, onMounted, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { ElMessage } from 'element-plus'
import { Close, Refresh } from '@element-plus/icons-vue'
import { ApiClient, ApiError } from '@/api/client'
import {
  applyRoutingPreset,
  fetchRouting,
  mergeCells,
  putRouting,
  type RoutingCell,
  type RoutingMatrix,
  type RoutingPresetName
} from '@/api/routingMatrix'

const { t } = useI18n({ useScope: 'global' })
const client = new ApiClient()

const matrix = ref<RoutingMatrix | null>(null)
const loading = ref(false)
const error = ref<string | null>(null)
const applying = ref<RoutingPresetName | null>(null)
const editing = ref<{ key: string; gain: number | null } | null>(null)
const editInput = ref<HTMLInputElement | null>(null)
const saving = ref<string | null>(null)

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

function cellKey(input: string, output: string): string {
  return input + '|' + output
}

function cellFor(input: string, output: string): { gain: number | null; connected: boolean } {
  return cellMap.value.get(cellKey(input, output)) ?? { gain: null, connected: false }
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

function requestId(prefix: string): string {
  return prefix + '-' + String(Date.now()) + '-' + Math.random().toString(36).slice(2, 8)
}

function reportWriteError(cause: unknown): void {
  if (cause instanceof ApiError && cause.status === 409) {
    ElMessage.error(t('routingMatrix.presetConflict'))
  } else {
    ElMessage.error(t('routingMatrix.failed', { reason: cause instanceof ApiError ? cause.code : String(cause) }))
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
      request_id: requestId('preset-' + name)
    })
    matrix.value = {
      ...current,
      cells: result.cells,
      version: result.version ?? current.version,
      empty: result.cells.length === 0
    }
    ElMessage.success(t('routingMatrix.presetApplied', { changed: result.changed ?? result.cells.length }))
  } catch (cause) {
    reportWriteError(cause)
  } finally {
    applying.value = null
  }
}

/** 点格子：断开的先连上（用上次增益，没有就 0 dB），已连的直接进入编辑。 */
function beginEdit(input: string, output: string): void {
  if (!canWrite.value || saving.value !== null) {
    return
  }
  const cell = cellFor(input, output)
  if (!cell.connected) {
    void writeCells([{ in_channel: input, out_channel: output, gain_db: cell.gain ?? 0, connected: true }], 'connect')
    return
  }
  editing.value = { key: cellKey(input, output), gain: cell.gain }
  void nextTick(() => {
    editInput.value?.focus()
    editInput.value?.select()
  })
}

function setEditInput(el: unknown): void {
  editInput.value = (el as HTMLInputElement | null) ?? null
}

function cancelEdit(): void {
  editing.value = null
}

async function commitEdit(input: string, output: string): Promise<void> {
  const current = editing.value
  if (current === null) {
    return
  }
  const value = Number(current.gain)
  if (!Number.isFinite(value)) {
    cancelEdit()
    return
  }
  editing.value = null
  await writeCells([{ in_channel: input, out_channel: output, gain_db: clampGain(value), connected: true }], 'gain')
}

function clampGain(value: number): number {
  return Math.min(0, Math.max(-60, value))
}

async function writeCells(
  cells: Array<{ in_channel: string; out_channel: string; gain_db: number; connected: boolean }>,
  tag: string
): Promise<void> {
  const current = matrix.value
  if (current === null || current.version === null) {
    return
  }
  const target = cellKey(cells[0].in_channel, cells[0].out_channel)
  saving.value = target
  try {
    // PUT 是整表替换：把改动合并进当前全表，避免“改一格，其余全被删”。
    const merged: RoutingCell[] = mergeCells(current.cells, cells as RoutingCell[])
    const result = await putRouting(client, {
      expected_version: current.version,
      request_id: requestId(tag),
      cells: merged
    })
    matrix.value = {
      ...current,
      cells: result.cells,
      version: result.version ?? current.version,
      empty: result.cells.length === 0
    }
    ElMessage.success(t('routingMatrix.cellSaved'))
  } catch (cause) {
    reportWriteError(cause)
  } finally {
    saving.value = null
  }
}

/** 断开：connected:false 但把当前增益带回去，后端会保留它作为“最后一次连接值”。 */
async function disconnect(input: string, output: string): Promise<void> {
  const cell = cellFor(input, output)
  if (!cell.connected) {
    return
  }
  await writeCells(
    [{ in_channel: input, out_channel: output, gain_db: cell.gain ?? 0, connected: false }],
    'disconnect'
  )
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
                :key="cellKey(input.id, output)"
                class="rm__cell"
                :class="{
                  'rm__cell--off': !cellFor(input.id, output).connected,
                  'rm__cell--busy': saving === cellKey(input.id, output)
                }"
                :title="cellTitle(input.id, output)"
                @click="beginEdit(input.id, output)"
              >
                <input
                  v-if="editing !== null && editing.key === cellKey(input.id, output)"
                  :ref="setEditInput"
                  v-model="editing.gain"
                  class="rm__input"
                  type="number"
                  min="-60"
                  max="0"
                  step="0.5"
                  @click.stop
                  @keydown.enter.prevent="commitEdit(input.id, output)"
                  @keydown.esc.prevent="cancelEdit"
                  @blur="commitEdit(input.id, output)"
                />
                <template v-else>
                  <span>{{ gainText(cellFor(input.id, output).gain) }}</span>
                  <button
                    v-if="cellFor(input.id, output).connected && canWrite"
                    class="rm__cut"
                    type="button"
                    :title="t('routingMatrix.table.disconnect')"
                    @click.stop="disconnect(input.id, output)"
                  >
                    <el-icon><Close /></el-icon>
                  </button>
                </template>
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
        <span class="rm__muted">· {{ t('routingMatrix.editHint') }}</span>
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
.rm__cell { cursor: pointer; position: relative; min-width: 72px; }
.rm__cell:hover { background: rgba(255, 255, 255, 0.05); }
.rm__cell--off { color: var(--khaen-text-muted, #8a96a3); opacity: 0.55; }
.rm__cell--busy { opacity: 0.4; }
.rm__cut { position: absolute; top: 1px; right: 1px; display: none; border: 0; background: transparent; color: #e06c75; cursor: pointer; padding: 0; line-height: 1; }
.rm__cell:hover .rm__cut { display: inline-flex; }
.rm__input { width: 64px; background: #0d1319; color: inherit; border: 1px solid #3a4c60; border-radius: 4px; padding: 2px 4px; font: inherit; text-align: center; }
.rm__foot { display: flex; gap: 8px; flex-wrap: wrap; font-size: 12px; }
</style>
