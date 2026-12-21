<script setup lang="ts">
/**
 * 方案页（终版设计 prototype-v2/plan.html）。
 *
 * 只回答「用哪一套方案」，不展示声道结构（那是「设备与映射 / 通道属性」的事）。
 * 数据：GET /api/status.plan（当前生效方案）+ GET /api/plan/history（历史版本）。
 * 写入：上传（POST /api/plan/upload）与回滚（POST /api/rollback + POST /api/commit 两阶段）已接入；
 * 下载走 GET /api/plan/{sha256}（T284：字节原样落盘，不改后缀/mime）；只有拿不到 sha 时按钮才禁用。
 * 每次写完都回读 /api/status.plan 与 /api/plan/history，界面只渲染回读值。
 */
import { computed, onMounted, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { useRoute } from 'vue-router'
import RefreshButton from '@/components/RefreshButton.vue'
import { createChannelsApi, fetchPlanBytes, type PlanHistoryEntry } from '@/api/channels'
import { fetchChannelAttrs, type ChannelAttrsSnapshot } from '@/api/channelAttrs'
import { createAes67Api, type Aes67StreamSettings } from '@/api/aes67'
import ChannelAttrsEditor from '@/components/channelAttrs/ChannelAttrsEditor.vue'
import { formatDaemonError } from '@/api/daemonError'
import { apiClient } from '@/stores/session'
import { ElMessage } from 'element-plus'
import { refreshStatus, statusState } from '@/stores/status'
import ConfirmDialog from '@/components/common/ConfirmDialog.vue'
import { useConfirmGate } from '@/components/common/useConfirmGate'
import { planRollbackConfirm } from '@/components/common/confirmGate'

const { t } = useI18n({ useScope: 'global' })
const route = useRoute()
const client = apiClient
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
/** 方案准入/编译（只读，原文展示）：来源 GET /api/channels 的 admission / compile 组。 */
const admission = ref<Record<string, unknown> | null>(null)
const compile = ref<Record<string, unknown> | null>(null)

const aes67Api = createAes67Api(client)

const usedDacs = computed(() => attrs.value === null ? 0 : attrs.value.rows.filter((row) => row.role !== null).length)
const channelCount = computed(() => attrs.value === null ? null : attrs.value.rows.length)



async function loadKinds(): Promise<void> {
  if (structLoading.value) return
  structLoading.value = true
  structError.value = null
  try {
    const [attrSnapshot, input, channelsInfo] = await Promise.all([fetchChannelAttrs(client), aes67Api.getInput(), client.get<unknown>('/api/channels')])
    attrs.value = attrSnapshot
    streams.value = input.config === null ? [] : input.config.streams
    const raw = typeof channelsInfo === 'object' && channelsInfo !== null ? (channelsInfo as Record<string, unknown>) : {}
    admission.value = typeof raw.admission === 'object' && raw.admission !== null ? (raw.admission as Record<string, unknown>) : null
    compile.value = typeof raw.compile === 'object' && raw.compile !== null ? (raw.compile as Record<string, unknown>) : null
  } catch (err) {
    structError.value = formatDaemonError(err)
  } finally {
    structLoading.value = false
  }
}

/** 上传/回滚串行：同一时刻只允许一个写操作在飞，避免两次 reconfig 交错。 */
const busy = ref(false)
const fileInput = ref<HTMLInputElement | null>(null)
const PLAN_UPLOAD_MAX_BYTES = 4 * 1024 * 1024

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
    // B5：daemon 的 {code,message,details} 原样展示，不吞成裸 code。
    const text = formatDaemonError(cause)
    error.value = text.length > 0 ? text : String(cause)
  } finally {
    loading.value = false
  }
}

function reason(err: unknown): string {
  const text = formatDaemonError(err)
  return text.length > 0 ? text : String(err)
}

/** 上传前本地校验：大小 + KHAENPLN 魔数；ABI 版本由 daemon 解码校验，失败如实回显。 */
function pickPlanFile(): void {
  fileInput.value?.click()
}

async function onPlanFile(event: Event): Promise<void> {
  const input = event.target as HTMLInputElement
  const file = input.files?.[0] ?? null
  input.value = ''
  if (file === null || busy.value) return
  const bytes = new Uint8Array(await file.arrayBuffer())
  if (bytes.byteLength > PLAN_UPLOAD_MAX_BYTES) {
    ElMessage.error(t('planV2.uploadTooBig'))
    return
  }
  const magic = new TextDecoder().decode(bytes.subarray(0, 8))
  if (magic !== 'KHAENPLN') {
    ElMessage.error(t('planV2.uploadBadMagic'))
    return
  }
  busy.value = true
  try {
    const ack = await api.uploadPlan(bytes, file.name)
    ElMessage.success(t('planV2.uploadOk', { sha: ack.sha256.slice(0, 12) }))
    await refreshStatus()
    await load()
  } catch (err) {
    ElMessage.error(t('planV2.uploadFailed', { reason: reason(err) }))
  } finally {
    busy.value = false
  }
}

/**
 * 方案历史回滚的确认门（T486）：单击只摆确认框（不创建草稿、不 commit）；
 * 确认后才走 rollbackTo() 的 POST /api/rollback + POST /api/commit 两阶段。
 * 背景：回滚会切回旧方案并让引擎按新方案重配（可能短暂中断音频），与 T378/T402 的统一确认门一致。
 */
const {
  prompt: rollbackConfirm,
  running: rollbackConfirmRunning,
  ask: askRollbackConfirm,
  approve: approveRollbackConfirm,
  cancel: cancelRollbackConfirm
} = useConfirmGate<PlanHistoryEntry>(async (entry) => {
  await rollbackTo(entry)
})

/** 单击历史行的「回滚」：只摆确认框，不直接发写请求。 */
function requestRollback(entry: PlanHistoryEntry): void {
  if (busy.value || rollbackConfirmRunning.value) return
  askRollbackConfirm(planRollbackConfirm(t, { version: entry.version }), entry)
}

/** 回滚 = daemon 创建一个新版本（历史不删）；草稿签发 token，commit 才生效。 */
async function rollbackTo(entry: PlanHistoryEntry): Promise<void> {
  if (busy.value) return
  busy.value = true
  try {
    const draft = await api.rollbackPlan(entry.version)
    await api.commit(draft.engine_token)
    ElMessage.success(t('planV2.rollbackOk', { version: entry.version }))
    await refreshStatus()
    await load()
  } catch (err) {
    ElMessage.error(t('planV2.rollbackFailed', { reason: reason(err) }))
  } finally {
    busy.value = false
  }
}

/** 方案字节下载（T284）：只认 64 位小写十六进制 sha；字节原样落盘，不改后缀/mime。 */
const planSha = computed<string | null>(() => {
  const sha = plan.value?.sha256 ?? null
  return sha !== null && /^[0-9a-f]{64}$/.test(sha) ? sha : null
})

async function downloadPlan(): Promise<void> {
  const sha = planSha.value
  if (sha === null) return
  try {
    const bytes = await fetchPlanBytes(client, sha)
    const blob = new Blob([bytes], { type: 'application/octet-stream' })
    const url = URL.createObjectURL(blob)
    const link = document.createElement('a')
    link.href = url
    link.download = 'plan-' + sha.slice(0, 8) + '.plan'
    link.click()
    URL.revokeObjectURL(url)
    ElMessage.success(t('planV2.downloadDone', { file: link.download }))
  } catch (cause) {
    ElMessage.error(t('planV2.downloadFailed', { reason: reason(cause) }))
  }
}

/**
 * 「在新标签打开历史」：必须走 apiClient（全仓唯一 HTTP 出口），不能 window.open 裸 GET。
 *
 * 旧实现是把 '/api/plan/history' 直接交给 window.open（浏览器裸 GET），绕过 api/client.ts：
 * - 没有 401 → 登录跳转：会话过期时新标签页摊开的是 `{"error":{"code":"unauthorized"...}}` 原始 JSON，
 *   用户看到的是「点了打不开」；
 * - 没有错误体解析：502/503 同样摊原始 JSON，不带 code 之外的任何解释。
 * 现在先用 apiClient.getRaw 取原文（统一带会话/401/错误体/超时处理），成功后写进 blob URL 打开。
 * 注意：窗口必须**同步预开**——await 之后再 window.open 会被浏览器当弹窗拦掉（返回 null）。
 */
async function openHistoryRaw(): Promise<void> {
  // 注意：**不能**在 features 里写 'noopener' —— Chromium 规范下带 noopener 的 window.open 返回 null
  // （实测 2026-12-13：withNoopenerIsNull=true），那就拿不到窗口句柄，等于「开了个空白页 + 什么也没做」。
  // 正确做法：先拿到句柄，再手动把 opener 置空（安全等价），最后把 blob 地址写进去。
  const win = window.open('', '_blank')
  if (win === null) {
    ElMessage.error(t('planV2.openHistoryBlocked'))
    return
  }
  try {
    win.opener = null
    const raw = await client.getRaw('/api/plan/history')
    const blob = new Blob([raw.body], { type: 'application/json' })
    const url = URL.createObjectURL(blob)
    win.location.href = url
    // 新标签页读完即释放；给足 60s 再回收，避免过快 revoke 让标签页空白。
    window.setTimeout(() => URL.revokeObjectURL(url), 60_000)
  } catch (cause) {
    try {
      win.close()
    } catch {
      // 用户可能已经手动关掉新标签页；关不掉不影响提示。
    }
    ElMessage.error(t('planV2.openHistoryFailed', { reason: formatDaemonError(cause) }))
  }
}

onMounted(() => {
  const wanted = String(route.query.tab ?? '')
  if (wanted === 'struct' || wanted === 'attr' || wanted === 'plan') {
    tab.value = wanted
  }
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
      <span class="k-own">{{ t('planV2.writable') }}</span>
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
        <button class="k-btn ghost" type="button" :disabled="planSha === null" :title="planSha === null ? t('planV2.downloadUnavailable') : t('planV2.downloadHint')" @click="downloadPlan">
          {{ t('planV2.download') }}
        </button>
        <button class="k-btn ghost" type="button" :disabled="busy" @click="pickPlanFile">
          {{ t('planV2.upload') }}
        </button>
        <button class="k-btn ghost" type="button" @click="openHistoryRaw">
          {{ t('planV2.openHistory') }}
        </button>
        <input ref="fileInput" class="hidden-file" type="file" accept=".bin,.plan" @change="onPlanFile" />
      </div>
    </section>

    <section v-if="tab === 'plan'" class="k-card">
      <div class="k-between">
        <h3>{{ t('planV2.history') }}</h3>
        <span class="k-small k-dim">{{ t('planV2.historyHint') }}</span>
      </div>

      <p v-if="error !== null" class="k-small k-dim error">{{ t('planV2.historyLoadFailed', { reason: error }) }}</p>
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
              <button
                v-else
                class="k-btn k-btn--sm ghost"
                type="button"
                :disabled="busy || rollbackConfirmRunning"
                :title="t('planV2.rollbackHint')"
                @click="requestRollback(entry)"
              >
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

      <p v-if="structError !== null" class="k-small k-dim">{{ t('planV2.structLoadFailed', { reason: structError }) }}</p>
      <p v-else-if="streams.length === 0" class="k-empty solo">
        <span class="t">{{ t('planV2.struct.noStreams') }}</span>
      </p>
      <!-- 7 列宽表：手机（360 屏可用宽约 276px）必须横向滚动，否则每列 ~23px 折成一字一行。 -->
      <div v-else class="k-scroll-x">
      <table class="k-table struct__table">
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
            <td class="k-mono">{{ stream.map === undefined || stream.map.length === 0 ? t('planV2.unknown') : stream.map[0] }}</td>
            <td>{{ stream.name ?? t('planV2.unknown') }}</td>
          </tr>
        </tbody>
      </table>
      </div>

      <p class="k-small k-dim struct__foot">{{ t('planV2.struct.summary', { streams: streams.length, channels: streams.reduce((sum, item) => sum + item.channels, 0) }) }}</p>
      <p class="k-small k-dim">{{ t('planV2.struct.editHint') }}</p>
    </section>

    <section v-if="tab === 'struct'" class="k-card">
      <div class="k-between">
        <h3>{{ t('planV2.tab.adm.title') }}</h3>
        <span class="k-small k-dim">{{ t('planV2.tab.adm.hint') }}</span>
      </div>
      <table class="k-table">
        <tbody>
          <tr>
            <td class="dim">{{ t('planV2.tab.adm.accepted') }}</td>
            <td class="k-mono">{{ admission === null || typeof admission.accepted !== 'boolean' ? t('planV2.unknown') : String(admission.accepted) }}</td>
          </tr>
          <tr>
            <td class="dim">{{ t('planV2.tab.adm.rejections') }}</td>
            <td>
              <p v-if="admission === null || !Array.isArray(admission.rejections) || admission.rejections.length === 0" class="k-small k-dim">{{ t('planV2.tab.adm.none') }}</p>
              <ul v-else class="adm-list">
                <li v-for="(entry, index) in admission.rejections as Array<Record<string, unknown>>" :key="index" class="k-mono k-small">
                  {{ String(entry.code ?? t('planV2.unknown')) }} — {{ String(entry.detail ?? t('planV2.unknown')) }}
                </li>
              </ul>
            </td>
          </tr>
          <tr>
            <td class="dim">{{ t('planV2.tab.adm.compiled') }}</td>
            <td><pre class="k-mono k-small adm-raw">{{ compile === null ? t('planV2.unknown') : JSON.stringify(compile) }}</pre></td>
          </tr>
        </tbody>
      </table>
      <p class="k-small k-dim">{{ t('planV2.tab.adm.noActions') }}</p>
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
        <span class="k-small k-dim">{{ t('planV2.attr.sharedHint') }}</span>
      </div>
      <ChannelAttrsEditor />
    </section>

    <!-- 二次确认（T486）：回滚会切回旧方案并让引擎按新方案重配，可能短暂中断音频；历史不删除。 -->
    <ConfirmDialog
      :open="rollbackConfirm !== null"
      :title="rollbackConfirm?.title ?? ''"
      :message="rollbackConfirm?.message ?? ''"
      :ok-label="rollbackConfirm?.ok ?? ''"
      :cancel-label="t('confirmGate.cancel')"
      :busy="rollbackConfirmRunning"
      @confirm="approveRollbackConfirm"
      @cancel="cancelRollbackConfirm"
    />
  </div>
</template>

<style scoped>
.hidden-file {
  display: none;
}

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

/*
 * 结构表 7 列：给一个最小宽度让列不被压成一字一行（外层 .k-scroll-x 横向滚动）。
 * 2026-12-13 验收在 360 屏实测到表头折行、每行数据 3–4 行。
 */
.struct__table {
  min-width: 620px;
}

.empty,
.error {
  margin-top: 12px;
}
</style>
