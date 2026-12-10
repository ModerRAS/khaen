<script setup lang="ts">
/**
 * AES67 输入设置页。
 *
 * - GET /api/aes67/input：当前设置文件（多流 group/port/PT/channels/map）+ 校验 + 是否允许
 *   自动重启 rt-host；文件不存在时显示原因，不伪造配置。
 * - GET /api/aes67/sap：SAP 发现（RFC 2974）的发送端列表；只做发现，用户点“添加”才写入草稿。
 * - PUT /api/aes67/input：保存草稿；“保存并重启”会请求 daemon 重启 khaen-rt-host
 *   （当前运行期多流热重配未实现，流表变化必须重启数据面）。
 * - 所有写操作串行；失败保留草稿并显示后端原因，不显示“已生效”。
 */
import { computed, onMounted, reactive, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { ElMessage, ElMessageBox } from 'element-plus'
import { Refresh, Plus, Delete, Upload } from '@element-plus/icons-vue'
import PageHeader from '@/components/PageHeader.vue'
import PanelCard from '@/components/PanelCard.vue'
import {
  AES67_INPUT_SCHEMA,
  createAes67Api,
  sapProfileText,
  validateSettings,
  type Aes67Issue,
  type Aes67InputSettings,
  type Aes67InputSnapshot,
  type Aes67PutReceipt,
  type Aes67SapSession,
  type Aes67SapSnapshot,
  type Aes67StreamSettings
} from '@/api/aes67.ts'
import { apiClient } from '@/stores/session.ts'

const { t } = useI18n({ useScope: 'global' })
const api = createAes67Api(apiClient)

const snapshot = ref<Aes67InputSnapshot | null>(null)
const receipt = ref<Aes67PutReceipt | null>(null)
const sap = ref<Aes67SapSnapshot | null>(null)
const loading = ref(false)
const saving = ref(false)
const sapLoading = ref(false)
const error = ref<string | null>(null)

/** 编辑中的设置（深拷贝；不直接改 snapshot）。 */
const draft = reactive<Aes67InputSettings>({ schema: AES67_INPUT_SCHEMA, streams: [] })

function cloneStream(stream: Aes67StreamSettings): Aes67StreamSettings {
  return {
    group: stream.group,
    port: stream.port,
    payload_type: stream.payload_type,
    channels: stream.channels,
    map: [...stream.map],
    jitter_frames: stream.jitter_frames ?? null,
    name: stream.name ?? null
  }
}

function fallbackStream(): Aes67StreamSettings {
  return {
    group: '239.69.0.1',
    port: 5004,
    payload_type: 96,
    channels: 2,
    map: [0, 1],
    jitter_frames: null,
    name: t('aes67Page.defaultStreamName')
  }
}

function replaceDraft(settings: Aes67InputSettings | null): void {
  draft.schema = AES67_INPUT_SCHEMA
  draft.streams = settings && settings.streams.length > 0
    ? settings.streams.map(cloneStream)
    : [fallbackStream()]
}

async function loadInput(): Promise<void> {
  loading.value = true
  error.value = null
  try {
    const next = await api.getInput()
    snapshot.value = next
    replaceDraft(next.config)
  } catch (cause) {
    error.value = cause instanceof Error ? cause.message : String(cause)
  } finally {
    loading.value = false
  }
}

async function loadSap(): Promise<void> {
  sapLoading.value = true
  try {
    sap.value = await api.getSap()
  } catch (cause) {
    sap.value = {
      schema: 'khaen-aes67-sap/v1',
      available: false,
      reason: cause instanceof Error ? cause.message : String(cause),
      sessions: [],
      counters: null
    }
  } finally {
    sapLoading.value = false
  }
}

onMounted(() => {
  void loadInput()
  void loadSap()
})

function mapText(stream: Aes67StreamSettings): string {
  return stream.map.join(',')
}

function setMap(stream: Aes67StreamSettings, text: string): void {
  const parts = text
    .split(',')
    .map((part) => part.trim())
    .filter((part) => part.length > 0)
  const slots: number[] = []
  for (const part of parts) {
    const slot = Number(part)
    if (!Number.isInteger(slot) || slot < 0) {
      return
    }
    slots.push(slot)
  }
  stream.map = slots
}

function onChannelsChange(stream: Aes67StreamSettings, value: number | undefined): void {
  const channels = typeof value === 'number' && Number.isFinite(value) ? Math.trunc(value) : 1
  stream.channels = channels
  if (stream.map.length !== channels) {
    const start = nextSlot()
    stream.map = Array.from({ length: channels }, (_, index) => start + index)
  }
}

function nextSlot(): number {
  let slot = 0
  for (const stream of draft.streams) {
    for (const value of stream.map) {
      if (Number.isInteger(value) && value >= slot) {
        slot = value + 1
      }
    }
  }
  return slot
}

function addStream(): void {
  draft.streams.push({
    group: '239.69.0.1',
    port: 5004,
    payload_type: 96,
    channels: 2,
    map: [nextSlot(), nextSlot() + 1],
    jitter_frames: null,
    name: null
  })
}

function removeStream(index: number): void {
  if (draft.streams.length <= 1) {
    ElMessage.warning(t('aes67Page.keepAtLeastOne'))
    return
  }
  draft.streams.splice(index, 1)
}

function addFromSap(session: Aes67SapSession): void {
  const profile = session.profile
  const destination = typeof profile?.destination === 'string' ? profile.destination : null
  const port = typeof profile?.port === 'number' ? profile.port : 5004
  const payloadType = typeof profile?.payload_type === 'number' ? profile.payload_type : 96
  const channels = typeof profile?.channels === 'number' ? profile.channels : 2
  const start = nextSlot()
  draft.streams.push({
    group: destination ?? '239.69.0.1',
    port,
    payload_type: payloadType,
    channels,
    map: Array.from({ length: channels }, (_, index) => start + index),
    jitter_frames: null,
    name: session.name
  })
}

function issueText(issue: Aes67Issue): string {
  const vars: Record<string, string> = {}
  if (issue.index !== undefined) {
    vars.index = String(issue.index + 1)
  }
  if (issue.endpoint !== undefined) {
    vars.endpoint = issue.endpoint
  }
  if (issue.expected !== undefined) {
    vars.expected = issue.expected
  }
  return t('aes67Page.issue.' + issue.code, vars)
}

function localErrors(): string[] {
  return validateSettings(draft).map(issueText)
}

async function save(apply: boolean): Promise<void> {
  const errors = localErrors()
  if (errors.length > 0) {
    ElMessage.error(errors.join('; '))
    return
  }
  if (apply) {
    try {
      await ElMessageBox.confirm(
        t('aes67Page.confirmRestart'),
        t('aes67Page.confirmRestartTitle'),
        { type: 'warning', confirmButtonText: t('aes67Page.confirm'), cancelButtonText: t('common.cancel') }
      )
    } catch {
      return
    }
  }
  saving.value = true
  error.value = null
  try {
    const result = await api.putInput({ schema: draft.schema, streams: draft.streams.map(cloneStream) }, apply)
    receipt.value = result
    if (result.saved) {
      snapshot.value = await api.getInput()
    }
    if (result.applied) {
      ElMessage.success(t('aes67Page.applied'))
    } else if (result.ok) {
      ElMessage.info(t('aes67Page.savedNotApplied'))
    } else {
      ElMessage.error(result.reason ?? t('aes67Page.applyFailed'))
    }
  } catch (cause) {
    error.value = cause instanceof Error ? cause.message : String(cause)
    ElMessage.error(error.value)
  } finally {
    saving.value = false
  }
}

const applyAllowed = computed(() => snapshot.value?.apply.allowed === true)
const applyReason = computed(() => snapshot.value?.apply.reason ?? '')
const validationErrors = computed(() => localErrors())
const draftChanged = computed(() => {
  const current = snapshot.value?.config
  if (current === null || current === undefined) {
    return draft.streams.length > 0
  }
  return JSON.stringify(current) !== JSON.stringify({ schema: draft.schema, streams: draft.streams })
})

function sessionProfileText(session: Aes67SapSession): string {
  const text = sapProfileText(session.profile)
  if (text.length > 0) {
    return text
  }
  return session.profile_error ?? t('aes67Page.profileUnavailable')
}
</script>

<template>
  <div class="aes67-page">
    <PageHeader title-key="aes67Page.title" subtitle-key="aes67Page.subtitle" hint-key="aes67Page.subtitleHint">
      <template #actions>
        <el-button :loading="loading" plain @click="loadInput">
          <el-icon><Refresh /></el-icon>
          <span>{{ t('aes67Page.reload') }}</span>
        </el-button>
      </template>
    </PageHeader>

    <el-alert v-if="error" :title="error" type="error" show-icon :closable="false" />

    <PanelCard title-key="aes67Page.currentTitle" desc-key="aes67Page.currentDesc" truth="actual">
      <template #actions>
        <span class="aes67-path">{{ snapshot?.path ?? '-' }}</span>
      </template>
      <div class="aes67-current">
        <div class="aes67-current__row">
          <span class="aes67-current__label">{{ t('aes67Page.fileState') }}</span>
          <span>{{ snapshot === null ? '-' : snapshot.exists ? t('aes67Page.fileExists') : t('aes67Page.fileMissing') }}</span>
          <span v-if="snapshot?.sha256" class="aes67-current__hash">sha256 {{ snapshot.sha256.slice(0, 16) }}…</span>
        </div>
        <div v-if="snapshot?.reason" class="aes67-current__reason">{{ snapshot.reason }}</div>
        <div class="aes67-current__row">
          <span class="aes67-current__label">{{ t('aes67Page.applyCapability') }}</span>
          <span>{{ applyAllowed ? t('aes67Page.applyAllowed') : t('aes67Page.applyDisabled') }}</span>
          <span v-if="applyReason" class="aes67-current__reason">{{ applyReason }}</span>
        </div>
      </div>
    </PanelCard>

    <PanelCard title-key="aes67Page.streamsTitle" desc-key="aes67Page.streamsDesc" truth="actual">
      <template #actions>
        <el-button plain size="small" @click="addStream">
          <el-icon><Plus /></el-icon>
          <span>{{ t('aes67Page.addStream') }}</span>
        </el-button>
      </template>
      <div class="aes67-streams">
        <div v-for="(stream, index) in draft.streams" :key="index" class="aes67-stream">
          <div class="aes67-stream__head">
            <strong>{{ t('aes67Page.stream') }} {{ index + 1 }}</strong>
            <el-button text type="danger" size="small" @click="removeStream(index)">
              <el-icon><Delete /></el-icon>
              <span>{{ t('aes67Page.remove') }}</span>
            </el-button>
          </div>
          <div class="aes67-stream__grid">
            <label>
              <span>{{ t('aes67Page.group') }}</span>
              <el-input v-model="stream.group" placeholder="239.69.16.150" />
            </label>
            <label>
              <span>{{ t('aes67Page.port') }}</span>
              <el-input-number v-model="stream.port" :min="1" :max="65535" controls-position="right" />
            </label>
            <label>
              <span>{{ t('aes67Page.payloadType') }}</span>
              <el-input-number v-model="stream.payload_type" :min="96" :max="127" controls-position="right" />
            </label>
            <label>
              <span>{{ t('aes67Page.channels') }}</span>
              <el-input-number
                :model-value="stream.channels"
                :min="1"
                :max="8"
                controls-position="right"
                @update:model-value="(value: number | undefined) => onChannelsChange(stream, value)"
              />
            </label>
            <label>
              <span>{{ t('aes67Page.map') }}</span>
              <el-input
                :model-value="mapText(stream)"
                :placeholder="'0,1,2,3'"
                @update:model-value="(value: string) => setMap(stream, value)"
              />
            </label>
            <label>
              <span>{{ t('aes67Page.name') }}</span>
              <el-input v-model="stream.name" :placeholder="t('aes67Page.namePlaceholder')" />
            </label>
          </div>
        </div>
      </div>
      <el-alert
        v-if="validationErrors.length > 0"
        class="aes67-validation"
        :title="validationErrors.join('; ')"
        type="warning"
        show-icon
        :closable="false"
      />
      <div class="aes67-actions">
        <el-button :loading="saving" :disabled="saving" @click="save(false)">
          <el-icon><Upload /></el-icon>
          <span>{{ t('aes67Page.saveDraft') }}</span>
        </el-button>
        <el-button type="primary" :loading="saving" :disabled="saving || !applyAllowed" @click="save(true)">
          <span>{{ t('aes67Page.saveAndRestart') }}</span>
        </el-button>
        <span v-if="draftChanged" class="aes67-dirty">{{ t('aes67Page.unsaved') }}</span>
      </div>
      <el-alert
        v-if="receipt"
        class="aes67-receipt"
        :title="receipt.applied ? t('aes67Page.applied') : receipt.saved ? t('aes67Page.savedNotApplied') : (receipt.reason ?? t('aes67Page.applyFailed'))"
        :type="receipt.applied ? 'success' : 'info'"
        show-icon
        :closable="false"
      />
    </PanelCard>

    <PanelCard title-key="aes67Page.sapTitle" desc-key="aes67Page.sapDesc" truth="actual">
      <template #actions>
        <el-button :loading="sapLoading" plain size="small" @click="loadSap">
          <el-icon><Refresh /></el-icon>
          <span>{{ t('aes67Page.refreshSap') }}</span>
        </el-button>
      </template>
      <el-alert
        v-if="sap && !sap.available"
        :title="sap.reason ?? t('aes67Page.sapUnavailable')"
        type="info"
        show-icon
        :closable="false"
      />
      <el-table v-else-if="sap && sap.sessions.length > 0" :data="sap.sessions" size="small">
        <el-table-column prop="name" :label="t('aes67Page.sapName')" min-width="150" />
        <el-table-column :label="t('aes67Page.sapProfile')" min-width="260">
          <template #default="scope">
            <span>{{ sessionProfileText(scope.row as Aes67SapSession) }}</span>
          </template>
        </el-table-column>
        <el-table-column :label="t('aes67Page.sapKey')" min-width="160">
          <template #default="scope">
            <code>{{ (scope.row as Aes67SapSession).key }}</code>
          </template>
        </el-table-column>
        <el-table-column width="120" align="right">
          <template #default="scope">
            <el-button size="small" @click="addFromSap(scope.row as Aes67SapSession)">
              {{ t('aes67Page.sapAdd') }}
            </el-button>
          </template>
        </el-table-column>
      </el-table>
      <p v-else class="aes67-empty">{{ t('aes67Page.sapEmpty') }}</p>
    </PanelCard>
  </div>
</template>

<style scoped>
.aes67-page {
  display: flex;
  flex-direction: column;
  gap: var(--khaen-space-4);
  min-width: 0;
}

.aes67-path {
  font-family: var(--khaen-font-mono, monospace);
  font-size: 12px;
  color: var(--khaen-text-secondary);
  overflow-wrap: anywhere;
}

.aes67-current {
  display: flex;
  flex-direction: column;
  gap: var(--khaen-space-2);
}

.aes67-current__row {
  display: flex;
  align-items: baseline;
  gap: var(--khaen-space-2);
  flex-wrap: wrap;
}

.aes67-current__label {
  min-width: 140px;
  color: var(--khaen-text-secondary);
}

.aes67-current__hash,
.aes67-current__reason {
  font-size: 12px;
  color: var(--khaen-text-secondary);
}

.aes67-streams {
  display: flex;
  flex-direction: column;
  gap: var(--khaen-space-4);
}

.aes67-stream {
  border: 1px solid var(--khaen-border);
  border-radius: var(--khaen-radius-panel);
  padding: var(--khaen-space-3);
}

.aes67-stream__head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  margin-bottom: var(--khaen-space-2);
}

.aes67-stream__grid {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(180px, 1fr));
  gap: var(--khaen-space-2);
}

.aes67-stream__grid label {
  display: flex;
  flex-direction: column;
  gap: 4px;
  font-size: 12px;
  color: var(--khaen-text-secondary);
}

.aes67-validation,
.aes67-receipt {
  margin-top: var(--khaen-space-3);
}

.aes67-actions {
  display: flex;
  align-items: center;
  gap: var(--khaen-space-2);
  margin-top: var(--khaen-space-3);
  flex-wrap: wrap;
}

.aes67-dirty {
  font-size: 12px;
  color: var(--khaen-warning, #b88230);
}

.aes67-empty {
  color: var(--khaen-text-secondary);
}
</style>
