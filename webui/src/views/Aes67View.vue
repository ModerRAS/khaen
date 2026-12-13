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
import { computed, onMounted, reactive, ref, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { ElMessage, ElMessageBox } from 'element-plus'
import RefreshButton from '@/components/RefreshButton.vue'
import {
  AES67_INPUT_SCHEMA,
  busSlotUsage,
  classifyChannelResize,
  createAes67Api,
  formatSlotRanges,
  reportedStreamSlots,
  validateSettings,
  type Aes67BufferMode,
  type Aes67InputBuffersSnapshot,
  type Aes67Issue,
  type Aes67InputSettings,
  type Aes67InputSnapshot,
  type Aes67PutReceipt,
  type Aes67SapSession,
  type Aes67SapSnapshot,
  type Aes67StreamSettings
} from '@/api/aes67.ts'
import {
  BUFFER_LATENCY_MAX_MS,
  BUFFER_LATENCY_MIN_MS,
  DEFAULT_BUFFER_MODE,
  applyBufferEdit,
  bufferRows,
  bufferSectionState,
  changedEdit,
  editDirty,
  latencyInputOutcome,
  latencyValid,
  saveErrorInfo
} from '@/components/aes67/bufferState.ts'
import {
  countText,
  deviationText,
  framesText,
  msText,
  pageDiagnostics,
  rateText,
  streamCards as buildStreamCards,
  type DiagnosticLine,
  type LastAdjust,
  type StreamCard
} from '@/components/aes67/display.ts'
import { ApiError } from '@/api/client'
import { apiClient } from '@/stores/session.ts'
import { refreshStatus, statusState } from '@/stores/status'

const { t } = useI18n({ useScope: 'global' })
const api = createAes67Api(apiClient)

const snapshot = ref<Aes67InputSnapshot | null>(null)
const receipt = ref<Aes67PutReceipt | null>(null)
const sap = ref<Aes67SapSnapshot | null>(null)
const loading = ref(false)
const saving = ref(false)
const sapLoading = ref(false)
const error = ref<string | null>(null)

// 输入缓冲（自适应抖动）：实时状态来自 GET /api/aes67/input-buffers，编辑草稿是设置文件字段。
const buffers = ref<Aes67InputBuffersSnapshot | null>(null)
const buffersLoading = ref(false)
const bufferSaving = ref(false)
const bufferSaveError = ref<string | null>(null)
/** 最近一次保存的结果（"已保存，重启后生效"这类如实说明）。 */
const bufferResult = ref<string | null>(null)
/** 每路（按设置文件顺序）待保存的 mode/latency_ms。 */
const bufferDrafts = ref<Array<{ mode: Aes67BufferMode; latencyMs: number | null }>>([])
/**
 * 每行的输入提示（越界夹取 / 已清除）。只做**展示**，不参与保存：
 * 越界输入必须让用户看见「被夹到多少」，不许静默改值。
 */
const bufferLatencyNotice = ref<Record<number, string>>({})
/**
 * 每行最近一次**原始键入**的文本。
 *
 * 为什么需要：el-input-number 自己会按 :min/:max 先把值夹好再 emit @change，
 * 所以 @change 拿到的 999 已经变成 50 —— 只看它就永远发现不了「用户输入越界」，
 * 会变成静默改值。@input 给的是原始文本，留一份用来判定并给出可见提示。
 */
const bufferLatencyRawInput = ref<Record<number, string>>({})

/** 编辑中的设置（深拷贝；不直接改 snapshot）。 */
const draft = reactive<Aes67InputSettings>({ schema: AES67_INPUT_SCHEMA, streams: [] })

function cloneStream(stream: Aes67StreamSettings): Aes67StreamSettings {
  return {
    group: stream.group,
    port: stream.port,
    payload_type: stream.payload_type,
    channels: stream.channels,
    ...(stream.map === undefined ? {} : { map: [...stream.map] }),
    jitter_frames: stream.jitter_frames ?? null,
    // 缓冲设置（mode/latency_ms）也是设置文件字段：编辑流表时原样带走，
    // 否则"保存流表"会把用户显式写的 fixed 悄悄改回缺省（T311e 缺省是 adaptive）。
    mode: stream.mode ?? null,
    latency_ms: stream.latency_ms ?? null,
    name: stream.name ?? null
  }
}

function fallbackStream(): Aes67StreamSettings {
  return {
    group: '239.69.0.1',
    port: 5004,
    payload_type: 96,
    channels: 2,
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
    // 后端 slot_source 优先；旧 daemon 没有该字段时按文件里有没有 map 判模式。
    advancedSlots.value = next.slot_source === 'explicit'
      || (next.slot_source === null && (next.config?.streams.some((stream) => stream.map !== undefined) ?? false))
    if (!advancedSlots.value) {
      for (const stream of draft.streams) delete stream.map
    }
    resetBufferDrafts()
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

/* ------------------------------------------------- 输入缓冲 / 自适应（T311） */

/** 实时缓冲快照：拿不到时后端给 available=false + 原因，界面照原因显示，不补 0。 */
async function loadBuffers(): Promise<void> {
  buffersLoading.value = true
  try {
    buffers.value = await api.getInputBuffers()
  } catch (cause) {
    // 端点本身恒 200；只有网络/会话问题会走到这里——同样必须显示原因，不静默。
    const info = saveErrorInfo(cause)
    buffers.value = {
      schema: 'khaen-aes67-input-buffers/v1',
      available: false,
      source: null,
      path: '',
      status_at: null,
      status_age_ms: null,
      stale_after_ms: null,
      input_mode: null,
      reason: info.code !== null ? info.code + ' · ' + info.message : info.message,
      streams_reason: null,
      streams: [],
      reasons: {}
    }
  } finally {
    buffersLoading.value = false
  }
}

/** 草稿 = 设置文件里的 mode/latency_ms（保存后可回读成新值）。 */
function resetBufferDrafts(): void {
  // 草稿一重置，行内的夹取/清除提示与原始键入记录就过期了（保存成功后回读的是真值，提示必须消失）。
  bufferLatencyNotice.value = {}
  bufferLatencyRawInput.value = {}
  const streams = snapshot.value?.config?.streams ?? []
  bufferDrafts.value = streams.map((stream) => ({
    // 没写 mode 的流生效模式是缺省 adaptive（与 rt-host 同口径），草稿必须显示生效值。
    mode: stream.mode === 'fixed' ? 'fixed' : DEFAULT_BUFFER_MODE,
    latencyMs: stream.latency_ms ?? null
  }))
}

/** 某一路的草稿是否与设置文件不同。 */
function bufferDirty(settingsIndex: number | null): boolean {
  if (settingsIndex === null) return false
  const draft = bufferDrafts.value[settingsIndex]
  if (draft === undefined) return false
  return editDirty(snapshot.value?.config ?? null, settingsIndex, {
    mode: draft.mode,
    latencyMs: draft.latencyMs
  })
}

const bufferAnyDirty = computed(() => bufferDrafts.value.some((_, index) => bufferDirty(index)))

/** 草稿里的模式（没有草稿时按设置文件的缺省 adaptive 显示）。 */
function draftMode(settingsIndex: number | null): Aes67BufferMode {
  if (settingsIndex === null) return DEFAULT_BUFFER_MODE
  return bufferDrafts.value[settingsIndex]?.mode ?? DEFAULT_BUFFER_MODE
}

/** 草稿里的目标延迟（null = 不显式指定）。 */
function draftLatency(settingsIndex: number | null): number | null {
  if (settingsIndex === null) return null
  return bufferDrafts.value[settingsIndex]?.latencyMs ?? null
}

function onBufferMode(settingsIndex: number | null, value: string | number | boolean | undefined): void {
  if (settingsIndex === null) return
  const draft = bufferDrafts.value[settingsIndex]
  if (draft === undefined) return
  // 切换控件保持可用：两个方向都写进草稿（保存时由 changedEdit 判断是否真改了）。
  draft.mode = value === 'fixed' ? 'fixed' : 'adaptive'
}

/**
 * 目标延迟输入（提交时机 = change：失焦 / 回车 / 步进，**不是每次按键**）。
 *
 * 旧实现绑 `@update:model-value` 并直接 `draft.latencyMs = value ?? null`：
 * el-input-number 在输入中间态会 emit null，草稿被清成 null，`:value` 又把输入框清空，
 * 于是「输完就消失」（用户 2026-12-13 实测报告）。现在：
 * - 中间态（null/undefined/NaN）→ 保持草稿原值（`latencyInputOutcome` 的 keep 分支）；
 * - 越界 → 夹到 1–50 ms 并在行内显示可见提示，不静默改；
 * - 要清掉显式延迟 → 点「用自适应默认」按钮（明确的清除操作，见 clearBufferLatency）。
 */
function onBufferLatency(settingsIndex: number | null, value: number | null | undefined): void {
  if (settingsIndex === null) return
  const draft = bufferDrafts.value[settingsIndex]
  if (draft === undefined) return
  const outcome = latencyInputOutcome(value)
  if (outcome.kind === 'keep') return
  draft.latencyMs = outcome.value
  // 原始键入值（@input 记录）才是判断「越界」的依据：el-input-number 在 emit 前已经夹过一次。
  const typed = Number.parseFloat(bufferLatencyRawInput.value[settingsIndex] ?? '')
  const typedOutOfRange =
    Number.isFinite(typed) && (typed < BUFFER_LATENCY_MIN_MS || typed > BUFFER_LATENCY_MAX_MS)
  if (outcome.clamped || typedOutOfRange) {
    bufferLatencyNotice.value = {
      ...bufferLatencyNotice.value,
      [settingsIndex]: t('aes67Page.bufferLatencyClamped', {
        raw: String(Number.isFinite(typed) ? typed : value),
        min: BUFFER_LATENCY_MIN_MS,
        max: BUFFER_LATENCY_MAX_MS,
        value: outcome.value
      })
    }
  } else {
    const next = { ...bufferLatencyNotice.value }
    delete next[settingsIndex]
    bufferLatencyNotice.value = next
  }
}

/** 记下这一行最近一次原始键入（只用于越界提示，不写草稿）。 */
function onBufferLatencyTyping(settingsIndex: number | null, value: string | number | null | undefined): void {
  if (settingsIndex === null) return
  bufferLatencyRawInput.value = {
    ...bufferLatencyRawInput.value,
    [settingsIndex]: value === null || value === undefined ? '' : String(value)
  }
}

/**
 * 显式清掉这一路的目标延迟（回到「不指定」= 由 jitter_frames / 自适应决定）。
 *
 * 为什么要单独一个按钮：既然「删空输入框」不再写草稿（那是输入中间态），
 * 用户就必须有一个**明确**的清除入口，否则会变成「想清掉却清不掉」。
 */
function clearBufferLatency(settingsIndex: number | null): void {
  if (settingsIndex === null) return
  const draft = bufferDrafts.value[settingsIndex]
  if (draft === undefined) return
  draft.latencyMs = null
  bufferLatencyNotice.value = {
    ...bufferLatencyNotice.value,
    [settingsIndex]: t('aes67Page.bufferLatencyCleared')
  }
}

/** 保存缓冲设置：走既有 PUT /api/aes67/input（整份 config），apply=true 才会重启 rt-host。 */
async function saveBuffers(apply: boolean): Promise<void> {
  const current = snapshot.value
  if (current === null || current.config === null) {
    bufferSaveError.value = t('aes67Page.bufferNoSettings')
    return
  }
  for (const draft of bufferDrafts.value) {
    if (!latencyValid(draft.latencyMs)) {
      bufferSaveError.value = t('aes67Page.bufferLatencyRange', {
        min: BUFFER_LATENCY_MIN_MS,
        max: BUFFER_LATENCY_MAX_MS
      })
      return
    }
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
  let next = current.config
  bufferDrafts.value.forEach((draft, settingsIndex) => {
    // 只发真正改过的字段：未动的流不能被写成显式 mode:"fixed"（那会把 default 变成 config）。
    const edit = changedEdit(current.config, settingsIndex, draft)
    if (edit !== null) next = applyBufferEdit(next, settingsIndex, edit)
  })
  bufferSaving.value = true
  bufferSaveError.value = null
  bufferResult.value = null
  try {
    const result = await api.putInput(next, apply)
    receipt.value = result
    if (result.applied) {
      bufferResult.value = t('aes67Page.applied')
    } else if (result.saved && result.buffers?.restart_required !== false) {
      bufferResult.value = t('aes67Page.bufferSaved')
    }
    if (result.saved) {
      const readback = await api.getInput()
      snapshot.value = readback
      resetBufferDrafts()
      void loadBuffers()
    }
    if (result.applied) {
      ElMessage.success(t('aes67Page.applied'))
    } else if (result.buffers?.restart_required === true) {
      // 文件已写但数据面没重启：如实说"重启后生效"，不说"已生效"。
      ElMessage.info(t('aes67Page.bufferSaved'))
    } else if (result.ok) {
      ElMessage.info(t('aes67Page.savedNotApplied'))
    } else {
      const detail = result.reason ?? t('aes67Page.applyFailed')
      bufferSaveError.value = detail
      ElMessage.error(detail)
    }
  } catch (cause) {
    const info = saveErrorInfo(cause)
    const text = info.code !== null ? info.code + ' · ' + info.message : info.message
    bufferSaveError.value = text
    ElMessage.error(t('aes67Page.bufferSaveFailed', { message: text }))
  } finally {
    bufferSaving.value = false
  }
}

/** 逐行：设置文件的流 +（按 stream_id 对齐的）实时状态；实时独有的流追加在后面。 */
const bufferRowList = computed(() => bufferRows(buffers.value, snapshot.value?.config ?? null))

/** 整块状态：不可用 / 空 / 有数据（不可用和"没有流"是两件事）。 */
const bufferSection = computed(() => bufferSectionState(buffers.value))

/** 保存按钮的禁用条件：保存中、没有设置文件、草稿里的延迟越界。 */
const bufferSaveBlocked = computed(
  () =>
    bufferSaving.value ||
    snapshot.value?.config == null ||
    bufferDrafts.value.some((draft) => !latencyValid(draft.latencyMs))
)

/* ------------------------------------------------- T49：正文只放人话 */
// 纪律：正文里任何「原因」类文字都必须来自 display.ts 的 humanizeReason()（短句 key），
// 后端英文原文只允许出现在「诊断」折叠里（<code>）或 title 属性上。

/** 调整日志的过滤词（daemon 侧 journal 行的前缀；跳转日志页时带上）。 */
const ADJUST_LOG_FILTER = 'khaen-aes67-adapt'

/** 「查看日志」的跳转目标（/system/logs?q=khaen-aes67-adapt）。 */
const logsTarget = { name: 'logs', query: { q: ADJUST_LOG_FILTER } } as const

/** 每路流的正文模型（正文只有短句；英文原文在 diagnostics 里）。 */
const streamCardList = computed(() => buildStreamCards(bufferRowList.value, sampleRate.value))

/** 诊断折叠的内容（页面级原因 + 每路缺失字段原因 + 最近调整原文）。 */
const diagnostics = computed(() => pageDiagnostics(buffers.value, streamCardList.value))

/** 整块状态的一句话（不把后端 reason 原文铺在正文）。 */
const bufferSectionNoteKey = computed<string | null>(() => {
  const state = bufferSection.value
  if (state.kind === 'unavailable') return 'aes67Page.statusUnavailable'
  if (state.kind === 'empty') return 'aes67Page.statusEmpty'
  return null
})

/**
 * 「缓冲设置」折叠里的空状态说明。
 *
 * 为什么需要（2026-12-14 巡检）：AES67 首次运行/设置文件缺失时，`GET /api/aes67/input-buffers`
 * 回 available:false、设置文件也不存在，于是这一格既没有可编辑的行、也不出现「保存缓冲设置」
 * 按钮——面板读起来像坏了（用户报的「保存不了/点了没反应」就是这种形态），而页面只在别处
 * 说「不可用」，没解释为什么这里是空的。这里把已经翻译好的既有文案按三种真实状态显示出来，
 * 不编造原因、不把缺失折成 0。
 */
const bufferSettingsNoteKey = computed<string | null>(() => {
  if (snapshot.value?.config == null) return 'aes67Page.bufferNoSettings'
  const state = bufferSection.value
  if (state.kind === 'unavailable') return 'aes67Page.statusUnavailable'
  if (state.kind === 'empty') return 'aes67Page.statusEmpty'
  if (bufferRowList.value.length === 0) return 'aes67Page.bufferNoRows'
  return null
})

/** 状态文件年龄（毫秒 -> 一句短句；未知就说未知）。 */
const diagAgeText = computed<string>(() =>
  diagnostics.value.ageMs === null
    ? t('aes67Page.bufferAgeUnknown')
    : t('aes67Page.bufferAge', { age: diagnostics.value.ageMs })
)

/** 过期阈值（未知就说未知）。 */
const diagStaleText = computed<string>(() =>
  diagnostics.value.staleAfterMs === null
    ? t('aes67Page.unknown')
    : t('aes67Page.bufferStaleHint', { ms: diagnostics.value.staleAfterMs })
)

/** 一路的「声道 · 采样率」（拿不到显示 —）。 */
function channelsRateLine(card: StreamCard): string {
  return t('aes67Page.cardChannelsRate', {
    channels: countText(card.channelCount),
    rate: rateText(card.rateHz)
  })
}

/** 一路的「缓冲 {ms} · {frames} 帧（{mode}）」（拿不到显示 —，不编数值）。 */
function bufferLine(card: StreamCard): string {
  return t('aes67Page.cardBuffer', {
    buffer: msText(card.targetMs),
    frames: framesText(card.latencyFrames),
    mode: card.modeKey === null ? t('aes67Page.unknown') : t(card.modeKey)
  })
}

/** 一路的「欠载 N · 偏差 min…max ms」。 */
function countersLine(card: StreamCard): string {
  return t('aes67Page.cardCounters', {
    underruns: countText(card.underruns),
    deviation: deviationText(card.probeMinMs, card.probeMaxMs)
  })
}

/** 最近一次调整的一行摘要（时间用相对秒数：状态文件只有单调钟 at_ns，不编墙钟时间）。 */
function lastAdjustLine(adjust: LastAdjust): string {
  const when =
    adjust.whenSeconds === null
      ? t('aes67Page.whenUnknown')
      : adjust.whenSeconds <= 0.5
        ? t('aes67Page.whenJustNow')
        : t('aes67Page.secondsAgo', { n: Math.max(1, Math.round(adjust.whenSeconds)) })
  return t('aes67Page.cardLastAdjust', {
    when,
    dir: t(adjust.dirKey),
    from: framesText(adjust.fromFrames),
    to: framesText(adjust.toFrames),
    why: t(adjust.whyKey)
  })
}

/** 诊断行的中文短名（未登记字段显示字段路径本身：那是代码标识，不是文案）。 */
function diagnosticName(line: DiagnosticLine): string {
  return line.nameKey === null ? line.field : t(line.nameKey)
}

/** 缓冲设置面板里的「当前生效值」（索引对不上就说未知，不张冠李戴）。 */
function currentBufferText(index: number): string {
  const card = streamCardList.value[index]
  return card === undefined ? t('aes67Page.unknown') : bufferLine(card)
}

onMounted(() => {
  // 采样率来自 /api/status：SDP 需要它，所以进页面就拉一次（不靠别的页面预热）
  void refreshStatus()
  void loadInput()
  void loadSap()
  void loadBuffers()
})

function mapText(stream: Aes67StreamSettings): string {
  return (stream.map ?? []).join(',')
}

/** 输入总线宽度（槽位上限 = 宽度-1）；/api/status 没上报就是未知，不补 22。 */
const busWidth = computed<number | null>(() => {
  const channels = statusState.data?.format.channels
  return typeof channels === 'number' && channels > 0 ? channels : null
})

const slotRangeHint = computed<string>(() => {
  const width = busWidth.value
  return width === null
    ? t('aes67Page.slotRangeUnknown')
    : t('aes67Page.slotRangeHint', { max: width - 1, bus: width })
})

/** 通道映射输入框的原始文本（允许中间态非法，不静默吞掉）。 */
const mapDraftText = ref('')
const mapInputError = ref<string | null>(null)

/** 某条流之外的已占用槽位。 */
function usedSlots(except: Aes67StreamSettings | null): Set<number> {
  const used = new Set<number>()
  for (const stream of draft.streams) {
    if (stream === except) continue
    for (const slot of stream.map ?? []) used.add(slot)
  }
  return used
}

/** 在总线内找第一段能放下 channels 个连续槽位的空闲区间；null = 放不下。 */
function findFreeRun(channels: number, except: Aes67StreamSettings | null = null): number | null {
  const width = busWidth.value
  const used = usedSlots(except)
  if (width === null) {
    let max = 0
    for (const slot of used) if (slot >= max) max = slot + 1
    return max
  }
  const limit = width - channels
  for (let start = 0; start <= limit; start += 1) {
    let free = true
    for (let offset = 0; offset < channels; offset += 1) {
      if (used.has(start + offset)) {
        free = false
        break
      }
    }
    if (free) return start
  }
  return null
}

/** 总线内还剩多少个空槽位（排除 except 自己）；宽度未知时返回 null。 */
function freeSlotCount(except: Aes67StreamSettings | null = null): number | null {
  const width = busWidth.value
  if (width === null) return null
  const used = usedSlots(except)
  let free = 0
  for (let slot = 0; slot < width; slot += 1) {
    if (!used.has(slot)) free += 1
  }
  return free
}

/** 槽位列表压缩成区间文本（0–1, 3–10）；实现集中在 api/aes67.ts 便于单测。 */
function rangeText(slots: readonly number[]): string {
  return formatSlotRanges(slots)
}

function streamLabel(stream: Aes67StreamSettings, index: number): string {
  const name = stream.name === null || stream.name === undefined || stream.name.trim().length === 0
    ? t('aes67Page.unnamed')
    : stream.name
  return name + ' · ' + t('aes67Page.streamIndex', { index: index + 1 })
}

/** 跨流冲突：这个槽位已经被哪条（别的）流占用。 */
function conflictAt(stream: Aes67StreamSettings, slot: number): { other: Aes67StreamSettings; index: number } | null {
  const self = draft.streams.indexOf(stream)
  for (let index = 0; index < draft.streams.length; index += 1) {
    if (index === self) continue
    const other = draft.streams[index]
    if ((other.map ?? []).includes(slot)) {
      return { other, index }
    }
  }
  return null
}

const usedSlotList = computed<number[]>(() => {
  const used = new Set<number>()
  draft.streams.forEach((_stream, index) => {
    for (const slot of slotsFor(index) ?? []) {
      if (Number.isInteger(slot) && slot >= 0) used.add(slot)
    }
  })
  return [...used].sort((a, b) => a - b)
})

/** 自动/显式槽位模式：默认自动；后端 slot_source=explicit 或文件里已有 map 时进入显式。 */
const advancedSlots = ref(false)

/**
 * 后端上报的每条流实际槽位（顺序与配置一致）。
 *
 * 纪律：只读后端事实。未上报、形状不合法、或长度与声道数不符（草稿改了宽度还没保存）
 * 一律给 null，由界面显示「未知（后端未上报）」——**绝不按流顺序拼接推算**槽位。
 */
const backendSlots = computed<(number[] | null)[]>(() => {
  const reported = snapshot.value?.input_streams ?? []
  return draft.streams.map((stream, index) => reportedStreamSlots(reported, index, stream.channels))
})

/** 自动模式下是否至少有一条流拿到了后端槽位（拿不到就整行隐藏总线总览，不编造）。 */
const hasReportedSlots = computed(() => backendSlots.value.some((slots) => slots !== null))

/** 草稿里有没有改过通道数（后端 slots 对应旧宽度，改过就提示"保存后由 daemon 重排"）。 */
const channelsDirty = computed<boolean>(() => {
  const current = snapshot.value?.config
  if (current === null || current === undefined) return false
  if (current.streams.length !== draft.streams.length) return true
  return current.streams.some((stream, index) => stream.channels !== draft.streams[index]?.channels)
})

/** 某条流显示的槽位：显式模式看草稿 map；自动模式只看后端 input_streams[].slots。 */
function slotsFor(index: number): number[] | null {
  const stream = draft.streams[index]
  if (stream === undefined) return null
  if (advancedSlots.value) return stream.map ?? null
  return backendSlots.value[index] ?? null
}

/** 表格/参数区的槽位文本：自动模式带「占」，未上报如实说未知（不编造）。 */
function slotCellText(index: number): string {
  const slots = slotsFor(index)
  if (slots === null) {
    return advancedSlots.value ? t('common.dash') : t('aes67Page.slotUnknown')
  }
  const range = formatSlotRanges(slots)
  if (range.length === 0) return t('common.dash')
  return advancedSlots.value ? range : t('aes67Page.slotUsed', { range })
}

/**
 * 「已用 0–1, 2–9 / 空闲 10–21」。
 *
 * 数据只取 input_streams[].slots（自动模式）或用户显式填的 map（显式模式）；
 * 都拿不到就给 null，模板整行不渲染——不编造总线占用。
 */
const busUsageText = computed<string | null>(() => {
  if (!advancedSlots.value && !hasReportedSlots.value) return null
  const usage = busSlotUsage(busWidth.value, usedSlotList.value)
  if (usage === null) {
    // 总线宽度未知（/api/status 没上报）：仍能列出已用槽位，但绝不猜空闲区间
    if (usedSlotList.value.length === 0) return null
    return t('aes67Page.busUsageUsedOnly', { used: rangeText(usedSlotList.value) })
  }
  return t('aes67Page.busUsage', {
    bus: usage.width,
    used: rangeText(usage.used) || t('aes67Page.busNone'),
    free: rangeText(usage.free) || t('aes67Page.busNone')
  })
})

function setMap(stream: Aes67StreamSettings, slots: number[]): void {
  stream.map = slots
  mapDraftText.value = slots.join(',')
  mapInputError.value = null
}

/** 通道数输入框的重挂计数：取消确认后强制重挂，避免 el-input-number 内部留着未提交值。 */
const channelsFieldKey = ref(0)

/**
 * 改声道数：**先确认再改**（这是重点，不要静默改宽度）。
 *
 * - 变宽：新增 N 个输入，已有接线不变（cell 引用稳定 id，不受槽位移动影响）；
 * - 变窄：移除 N 个输入，这些输入上的接线会被标记为 ⚠ 孤儿并保留；
 * - 取消：草稿保持原样（连 map 也不动）。
 */
async function onChannelsChange(stream: Aes67StreamSettings, value: number | undefined): Promise<void> {
  const previous = stream.channels
  const next = typeof value === 'number' && Number.isFinite(value)
    ? Math.max(1, Math.min(8, Math.trunc(value)))
    : previous
  if (next === previous) return
  const resize = classifyChannelResize(previous, next)
  const message = resize.kind === 'widen'
    ? t('aes67Page.confirmChannelsWiden', { count: resize.added })
    : t('aes67Page.confirmChannelsNarrow', { count: resize.removed })
  try {
    await ElMessageBox.confirm(message, t('aes67Page.confirmChannelsTitle'), {
      type: 'warning',
      confirmButtonText: t('common.confirm'),
      cancelButtonText: t('common.cancel')
    })
  } catch {
    // 取消/关闭：不修改本地草稿，只把输入框重挂回原值
    channelsFieldKey.value += 1
    return
  }
  stream.channels = next
  mapInputError.value = null
  if (!advancedSlots.value) {
    mapDraftText.value = ''
    return
  }
  // 显式模式：保留这条流自己的首槽位，只延长/截断，绝不重新找起点
  if (stream.map !== undefined && stream.map.length === next) {
    mapDraftText.value = mapText(stream)
    return
  }
  const start = stream.map !== undefined && stream.map.length > 0 ? stream.map[0] : (findFreeRun(next, stream) ?? 0)
  setMap(stream, Array.from({ length: next }, (_, index) => start + index))
}

/** 输入框里的文本：非法字符立刻高亮（不静默丢弃），合法才写回草稿。 */
function onMapTextChange(text: string): void {
  const stream = selectedStream.value
  mapDraftText.value = text
  if (stream === null) return
  if (!/^[0-9,\s]*$/.test(text)) {
    mapInputError.value = t('aes67Page.mapSyntaxError')
    return
  }
  const parts = text.split(',').map((part) => part.trim()).filter((part) => part.length > 0)
  const slots: number[] = []
  for (const part of parts) {
    const slot = Number(part)
    if (!Number.isInteger(slot) || slot < 0) {
      mapInputError.value = t('aes67Page.mapSyntaxError')
      return
    }
    slots.push(slot)
  }
  mapInputError.value = null
  stream.map = slots
}

/** 当前选中的流（原型是「点表格行 → 下方参数跟着变」）。 */
const selectedIndex = ref(0)

const selectedStream = computed<Aes67StreamSettings | null>(
  () => draft.streams[selectedIndex.value] ?? null
)

watch(
  () => draft.streams.length,
  (length) => {
    if (selectedIndex.value >= length) {
      selectedIndex.value = length === 0 ? 0 : length - 1
    }
  }
)

/** 切换流/映射被程序改写时同步输入框；用户正在输入的非法文本不受影响。 */
watch(
  [selectedIndex, () => draft.streams.map((stream) => (stream.map ?? []).join(',')).join('|')],
  () => {
    const stream = selectedStream.value
    mapDraftText.value = stream === null ? '' : mapText(stream)
    mapInputError.value = null
  },
  { immediate: true }
)

/**
 * 每条流的状态：**只看 SAP 有没有同一目的地址的在线通告**。
 * 有 = 在线（发送端正在播并通告）；没有 = 等待数据。
 * 不拿「配置文件里有这条」冒充在线。
 */
function streamOnline(stream: Aes67StreamSettings): boolean {
  const sessions = sap.value?.sessions ?? []
  return sessions.some((session) => {
    const profile = session.profile
    if (profile === null) return false
    const destination = typeof profile.destination === 'string' ? profile.destination : null
    const port = typeof profile.port === 'number' ? profile.port : null
    return destination === stream.group && port === stream.port
  })
}

/** 参数 → SDP 单向派生：改参数这里立刻重算，SDP 不能反向编辑。 */
/** 采样率取 /api/status 的方案速率（拿不到再取设备速率）；都没有就是 null。 */
const sampleRate = computed<number | null>(() => {
  const format = statusState.data?.format ?? null
  if (format === null) return null
  return format.plan_rate ?? format.device_rate ?? null
})

const sdpText = computed<string>(() => {
  const stream = selectedStream.value
  if (stream === null) return ''
  // 采样率取 /api/status 的当前值；拿不到就如实标注未上报（不在这里写死 48000 冒充真值）
  const rate = sampleRate.value
  const channels = Math.max(1, Math.min(8, stream.channels))
  const rateText = rate === null ? null : 'L24/' + String(rate) + '/' + String(channels)
  const lines: string[] = [
    'v=0',
    'o=- ' + sdpSessionId(stream) + ' ' + sdpSessionId(stream) + ' IN IP4 ' + stream.group,
    's=' + (stream.name === null || stream.name === undefined || stream.name.length === 0 ? 'khaen stream' : stream.name),
    'c=IN IP4 ' + stream.group + '/32',
    't=0 0',
    'm=audio ' + String(stream.port) + ' RTP/AVP ' + String(stream.payload_type)
  ]
  if (rateText !== null) {
    lines.push('a=rtpmap:' + String(stream.payload_type) + ' ' + rateText)
  }
  lines.push('a=ptime:1');
  'a=mediaclk:direct=0'
  return lines.join('\n')
})

/**
 * SDP 的 session id：由 group:port 确定性派生（同一路流每次生成结果一致）。
 * 这是**本地生成的标识**，不是从设备读来的——不冒充 daemon 的 session id。
 */
function sdpSessionId(stream: Aes67StreamSettings): string {
  let hash = 0
  const text = stream.group + ':' + String(stream.port)
  for (let index = 0; index < text.length; index += 1) {
    hash = (hash * 31 + text.charCodeAt(index)) % 4294967291
  }
  return String(hash)
}

const copied = ref(false)
async function copySdp(): Promise<void> {
  try {
    await navigator.clipboard.writeText(sdpText.value)
    copied.value = true
    window.setTimeout(() => { copied.value = false }, 1200)
  } catch {
    copied.value = false
  }
}

const selectedName = computed<string>(() => {
  const stream = selectedStream.value
  if (stream === null) return t('aes67Page.paramsTitleEmpty')
  return stream.name === null || stream.name === undefined || stream.name.length === 0 ? t('aes67Page.unnamed') : stream.name
})

function removeSelected(): void {
  removeStream(selectedIndex.value)
}

function sessionField(session: Aes67SapSession, key: string): string | number | null {
  const profile = session.profile
  if (profile === null || profile === undefined) return null
  const value = profile[key]
  return typeof value === 'string' || typeof value === 'number' ? value : null
}

function sessionSource(session: Aes67SapSession): string {
  const destination = sessionField(session, 'destination')
  const port = sessionField(session, 'port')
  if (destination === null) return t('aes67Page.unknown')
  return port === null ? String(destination) : String(destination) + ':' + String(port)
}

/** SAP 通告里的 PT（a=rtpmap 的第一个参数）；没解析出来就如实「未知」。 */
function sessionPt(session: Aes67SapSession): string {
  const pt = sessionField(session, 'payload_type')
  return pt === null ? t('aes67Page.unknown') : String(pt)
}

function sessionChannels(session: Aes67SapSession): string {
  const channels = sessionField(session, 'channels')
  return channels === null ? t('aes67Page.unknown') : String(channels)
}

/** SAP 会话是否已经在草稿里（按 目的地址:端口 判重）。 */
function streamFromSession(session: Aes67SapSession): boolean {
  const destination = sessionField(session, 'destination')
  const port = sessionField(session, 'port')
  if (destination === null || port === null) return false
  return draft.streams.some((stream) => stream.group === String(destination) && stream.port === Number(port))
}

const sapCounters = computed<string>(() => {
  const counters = sap.value?.counters ?? null
  if (counters === null) return t('aes67Page.sapCountersUnknown')
  return t('aes67Page.sapCounters', {
    accepted: counters.accepted,
    announcements: counters.announcements,
    expired: counters.expired
  })
})

/**
 * 单条流的本地校验：长度、重复、越界（对照 /api/status 的输入总线宽度）。
 * 用内联红字显示，并在应用前挡住，不等 daemon 返回 400。
 */
function streamProblem(stream: Aes67StreamSettings): string | null {
  // 自动模式：槽位由 daemon 按流顺序拼接，前端不再校验/提示冲突。
  if (!advancedSlots.value) return null
  if (stream.map === undefined) return t('aes67Page.mapMissingInExplicit')
  if (stream.map.length !== stream.channels) {
    return t('aes67Page.mapLengthMismatch', { count: stream.map.length, channels: stream.channels })
  }
  const seen = new Set<number>()
  for (const slot of stream.map) {
    if (!Number.isInteger(slot) || slot < 0) {
      return t('aes67Page.mapSyntaxError')
    }
    if (seen.has(slot)) {
      return t('aes67Page.mapDupSlot', { slot })
    }
    seen.add(slot)
    const width = busWidth.value
    if (width !== null && slot >= width) {
      return t('aes67Page.slotOutOfRange', { slot, max: width - 1, bus: width })
    }
    const conflict = conflictAt(stream, slot)
    if (conflict !== null) {
      return t('aes67Page.conflictWith', {
        name: streamLabel(conflict.other, conflict.index),
        slot,
        range: rangeText(conflict.other.map ?? []) || t('common.dash')
      })
    }
  }
  return null
}

const selectedStreamProblem = computed<string | null>(() => {
  const stream = selectedStream.value
  return stream === null ? null : streamProblem(stream)
})

/** 当前流的第一个跨流冲突（用于显示「自动顺延」按钮）。 */
const selectedConflict = computed<{ slot: number; other: Aes67StreamSettings; index: number } | null>(() => {
  if (!advancedSlots.value) return null
  const stream = selectedStream.value
  if (stream === null) return null
  for (const slot of stream.map ?? []) {
    const hit = conflictAt(stream, slot)
    if (hit !== null) return { slot, ...hit }
  }
  return null
})

/** 一键顺延：找第一段放得下的空闲区间；放不下就如实说差多少。 */
function relocateSelected(): void {
  const stream = selectedStream.value
  if (stream === null) return
  const channels = Math.max(1, stream.channels)
  const start = findFreeRun(channels, stream)
  if (start === null) {
    const free = freeSlotCount(stream)
    mapInputError.value = t('aes67Page.noFreeSpace', { need: channels, free: free === null ? t('aes67Page.unknown') : free })
    ElMessage.error(mapInputError.value)
    return
  }
  setMap(stream, Array.from({ length: channels }, (_, index) => start + index))
  ElMessage.success(t('aes67Page.relocated', { range: rangeText(stream.map ?? []) }))
}

/**
 * 切到显式模式：用后端上报的真实槽位预填每条流的 map；拿不到就留空（由用户填，不编造）。
 * 切回自动模式：把 map 从草稿里删掉——提交时也省略（不是填空数组）。
 */
function onAdvancedToggle(enabled: boolean): void {
  advancedSlots.value = enabled
  mapInputError.value = null
  if (!enabled) {
    for (const stream of draft.streams) delete stream.map
    mapDraftText.value = ''
    return
  }
  draft.streams.forEach((stream, index) => {
    if (stream.map !== undefined) return
    const reported = backendSlots.value[index]
    if (reported !== null && reported !== undefined) {
      stream.map = [...reported]
    }
  })
  const selected = selectedStream.value
  mapDraftText.value = selected?.map === undefined ? '' : mapText(selected)
}

const validationErrors = computed(() => localErrors())

const draftChanged = computed(() => {
  const current = snapshot.value?.config
  if (current === null || current === undefined) {
    return draft.streams.length > 0
  }
  return JSON.stringify(current) !== JSON.stringify({ schema: draft.schema, streams: draft.streams })
})

function addStream(): void {
  const channels = 2
  if (!advancedSlots.value) {
    draft.streams.push({
      group: '239.69.0.1',
      port: 5004,
      payload_type: 96,
      channels,
      jitter_frames: null,
      name: null
    })
    selectedIndex.value = draft.streams.length - 1
    return
  }
  const start = findFreeRun(channels)
  if (start === null) {
    const free = freeSlotCount()
    ElMessage.error(t('aes67Page.noFreeSpace', { need: channels, free: free === null ? t('aes67Page.unknown') : free }))
    return
  }
  draft.streams.push({
    group: '239.69.0.1',
    port: 5004,
    payload_type: 96,
    channels,
    map: Array.from({ length: channels }, (_, index) => start + index),
    jitter_frames: null,
    name: null
  })
  selectedIndex.value = draft.streams.length - 1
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
  if (!advancedSlots.value) {
    draft.streams.push({
      group: destination ?? '239.69.0.1',
      port,
      payload_type: payloadType,
      channels,
      jitter_frames: null,
      name: session.name
    })
    selectedIndex.value = draft.streams.length - 1
    return
  }
  const start = findFreeRun(channels)
  if (start === null) {
    const free = freeSlotCount()
    ElMessage.error(t('aes67Page.noFreeSpace', { need: channels, free: free === null ? t('aes67Page.unknown') : free }))
    return
  }
  draft.streams.push({
    group: destination ?? '239.69.0.1',
    port,
    payload_type: payloadType,
    channels,
    map: Array.from({ length: channels }, (_, index) => start + index),
    jitter_frames: null,
    name: session.name
  })
  selectedIndex.value = draft.streams.length - 1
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
  const errors = validateSettings(draft).map(issueText)
  draft.streams.forEach((stream, index) => {
    const problem = streamProblem(stream)
    if (problem !== null) {
      errors.push(t('aes67Page.streamPrefix', { index: index + 1 }) + problem)
    }
  })
  return errors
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
    const streams = draft.streams.map((stream) => {
      const copy = cloneStream(stream)
      if (!advancedSlots.value) delete copy.map
      return copy
    })
    const result = await api.putInput({ schema: draft.schema, streams }, apply)
    receipt.value = result
    if (result.saved) {
      // 回读对账：以 daemon 的真实快照为准，sha256 不一致就是没按预期落盘
      const readback = await api.getInput()
      snapshot.value = readback
      if (readback.sha256 !== null && result.sha256.length > 0 && readback.sha256 !== result.sha256) {
        error.value = t('aes67Page.readbackMismatch', { expected: result.sha256, actual: readback.sha256 })
        ElMessage.error(error.value)
        return
      }
    }
    if (result.applied) {
      ElMessage.success(t('aes67Page.applied'))
    } else if (result.ok) {
      ElMessage.info(t('aes67Page.savedNotApplied'))
    } else {
      // 后端拒绝（例如总宽超上限）：原样显示 daemon 的 reason / validation errors，
      // 不吞成「保存失败」。daemon 的 message 里带「已用 N / 上限 M」。
      const detail = result.reason
        ?? (result.validation.errors.length > 0 ? result.validation.errors.join('; ') : null)
        ?? t('aes67Page.applyFailed')
      error.value = detail
      ElMessage.error(detail)
    }
  } catch (cause) {
    // daemon 的跨流冲突等错误原样显示（code + message），不吞成通用错误
    error.value = cause instanceof ApiError
      ? (cause.message ? cause.code + ' · ' + cause.message : cause.code)
      : cause instanceof Error ? cause.message : String(cause)
    ElMessage.error(error.value)
  } finally {
    saving.value = false
  }
}

const applyAllowed = computed(() => snapshot.value?.apply.allowed === true)

/** 本地校验不通过就禁用写按钮，不把越界映射发给 daemon。 */
const formInvalid = computed(() => validationErrors.value.length > 0)

/**
 * 「仅保存（不重启）」：**永远可用**（除保存中/表单非法），不受 apply.allowed 限制。
 * 默认部署（没有 KHAEN_ALLOW_RESTART=1）下这是唯一能落盘的入口。
 */
const saveOnlyBlocked = computed(() => saving.value || formInvalid.value)

/** 「应用（热重配）」：除了表单合法，还要 daemon 允许自动重启 rt-host。 */
const applyBlocked = computed(() => saving.value || !applyAllowed.value || formInvalid.value)

/** 应用按钮被后端能力挡住时，按钮旁必须写明 daemon 给的原因（不写"未知"当已知）。 */
const applyDisabledReason = computed<string | null>(() => {
  if (applyAllowed.value) return null
  const reason = snapshot.value?.apply.reason ?? null
  return t('aes67Page.applyDisabledReason', {
    reason: reason !== null && reason.length > 0 ? reason : t('aes67Page.applyDisabledReasonUnknown')
  })
})

</script>

<template>
  <div class="aes67-v2">
    <header class="k-pagehead">
      <h1>{{ t('aes67Page.title') }}</h1>
      <div class="sub">{{ t('aes67Page.subtitle') }}</div>
      <span class="k-spacer" />
      <span class="k-own" :class="{ 'k-own--readonly': !applyAllowed }">{{ t('aes67Page.editable') }}</span>
      <router-link class="k-btn k-btn--sm" data-testid="logs-link" :to="logsTarget">{{ t('aes67Page.viewLogs') }}</router-link>
      <RefreshButton :busy="loading" :label="t('aes67Page.reload')" @click="loadInput" />
    </header>

    <el-alert v-if="error" :title="error" type="error" show-icon :closable="false" />
    <p v-if="validationErrors.length > 0" class="banner banner--warn" role="status">
      {{ validationErrors.join('; ') }}
    </p>

    <!-- T49：一个流 = 一块（手机）/ 一行（桌面）；正文最多三行短文本，长句一律进「诊断」。 -->
    <section class="k-card stream-status" data-testid="stream-status">
      <div class="k-between">
        <h3>
          {{ t('aes67Page.streamStatusTitle') }}
          <span v-if="streamCardList.length > 0" class="k-small k-dim count">
            {{ t('aes67Page.streamCount', { count: streamCardList.length }) }}
          </span>
        </h3>
        <div class="k-row tools">
          <RefreshButton :busy="buffersLoading" :label="t('aes67Page.bufferReload')" @click="loadBuffers" />
        </div>
      </div>

      <p v-if="bufferSectionNoteKey !== null" class="k-small k-dim" data-testid="stream-status-note">
        {{ t(bufferSectionNoteKey) }}
      </p>

      <div class="stream-table">
        <div class="stream-table__head" aria-hidden="true">
          <span>{{ t('aes67Page.colStream') }}</span>
          <span>{{ t('aes67Page.colStatus') }}</span>
          <span>{{ t('aes67Page.colChannelsRate') }}</span>
          <span>{{ t('aes67Page.colBuffer') }}</span>
          <span>{{ t('aes67Page.colCounters') }}</span>
          <span>{{ t('aes67Page.colActions') }}</span>
        </div>
        <ul class="stream-rows">
          <li v-for="card in streamCardList" :key="card.index" class="stream-row" data-testid="stream-card">
            <div class="sf sf--stream">
              <span class="sf__k">{{ t('aes67Page.colStream') }}</span>
              <span class="sf__v stream-name" :title="card.rawTitle ?? undefined">{{ card.label }}</span>
            </div>
            <div class="sf sf--status">
              <span class="sf__k">{{ t('aes67Page.colStatus') }}</span>
              <span class="sf__v status-pill" :class="'status-pill--' + card.statusTone" data-testid="stream-status-badge">
                <span class="dot" aria-hidden="true"></span>{{ t(card.statusKey) }}
              </span>
            </div>
            <div class="sf sf--channels">
              <span class="sf__k">{{ t('aes67Page.colChannelsRate') }}</span>
              <span class="sf__v">{{ channelsRateLine(card) }}</span>
            </div>
            <div class="sf sf--buffer">
              <span class="sf__k">{{ t('aes67Page.colBuffer') }}</span>
              <span class="sf__v">{{ bufferLine(card) }}</span>
            </div>
            <div v-if="card.lastAdjust !== null" class="sf sf--adjust" data-testid="stream-last-adjust">
              <span class="sf__v sf__v--sub">{{ lastAdjustLine(card.lastAdjust) }}</span>
            </div>
            <div class="sf sf--counters">
              <span class="sf__k">{{ t('aes67Page.colCounters') }}</span>
              <span class="sf__v">{{ countersLine(card) }}</span>
            </div>
            <div class="sf sf--actions">
              <span class="sf__k">{{ t('aes67Page.colActions') }}</span>
              <router-link class="inline-link" data-testid="stream-log-link" :to="logsTarget">{{ t('aes67Page.viewLogs') }}</router-link>
            </div>
          </li>
        </ul>
        <p v-if="streamCardList.length === 0" class="k-small k-dim">{{ t('aes67Page.bufferNoRows') }}</p>
      </div>
    </section>

    <details class="k-card fold" data-testid="streams-fold">
      <summary class="fold__summary">{{ t('aes67Page.foldStreams') }}</summary>
      <div class="fold__body">
      <div class="k-between">
        <h3>
          {{ t('aes67Page.listTitle') }}
          <span class="k-small k-dim count">{{ t('aes67Page.streamCount', { count: draft.streams.length }) }}</span>
        </h3>
        <div class="k-row tools">
          <label class="slot-mode k-small">
            <span>{{ t('aes67Page.slotAdvanced') }}</span>
            <el-switch :model-value="advancedSlots" @change="(value) => onAdvancedToggle(value === true)" />
          </label>
          <button class="k-btn k-btn--sm" type="button" @click="addStream">+ {{ t('aes67Page.addStream') }}</button>
          <button class="k-btn k-btn--sm" type="button" :disabled="sapLoading" @click="loadSap">
            {{ t('aes67Page.scanSap') }}
          </button>
        </div>
      </div>

      <div class="table-scroll">
      <table class="k-table streams">
        <thead>
          <tr>
            <th>{{ t('aes67Page.name') }}</th>
            <th>{{ t('aes67Page.group') }}</th>
            <th>{{ t('aes67Page.port') }}</th>
            <th>{{ t('aes67Page.payloadType') }}</th>
            <th>{{ t('aes67Page.channels') }}</th>
            <th>{{ t('aes67Page.slotInterval') }}</th>
            <th>{{ t('aes67Page.status') }}</th>
          </tr>
        </thead>
        <tbody>
          <tr
            v-for="(stream, index) in draft.streams"
            :key="index"
            :class="{ on: selectedIndex === index }"
            @click="selectedIndex = index"
          >
            <td>{{ stream.name === null || stream.name === undefined || stream.name.length === 0 ? t('aes67Page.unnamed') : stream.name }}</td>
            <td class="k-mono">{{ stream.group }}</td>
            <td class="k-mono">{{ stream.port }}</td>
            <td class="k-mono">{{ stream.payload_type }}</td>
            <td class="k-mono">{{ stream.channels }}</td>
            <td class="k-mono" :class="{ 'slot-bad': advancedSlots && streamProblem(stream) !== null }">
              {{ slotCellText(index) }}
            </td>
            <td>
              <span class="k-chip" :class="{ on: streamOnline(stream) }">
                {{ streamOnline(stream) ? t('aes67Page.statusOnline') : t('aes67Page.statusWaiting') }}
              </span>
            </td>
          </tr>
          <tr v-if="draft.streams.length === 0">
            <td colspan="7" class="k-dim">{{ t('aes67Page.streamEmpty') }}</td>
          </tr>
        </tbody>
      </table>
      </div>

      <div class="k-between foot k-small">
        <span v-if="busUsageText !== null" class="bus-usage">{{ busUsageText }}</span>
        <span v-if="!advancedSlots && channelsDirty" class="slot-preview">{{ t('aes67Page.slotPreviewHint') }}</span>
        <span v-else-if="selectedConflict !== null" class="conflict-note">{{ t('aes67Page.conflictHint') }}</span>
      </div>
      <div class="k-between foot k-small k-dim">
        <span class="k-mono">{{ snapshot?.path ?? t('aes67Page.unknown') }}</span>
        <span>{{ snapshot === null || !snapshot.exists ? t('aes67Page.fileMissing') : t('aes67Page.fileExists') }}</span>
      </div>
      </div>
    </details>

    <details class="k-card fold" data-testid="params-fold">
      <summary class="fold__summary">{{ t('aes67Page.foldParams') }}</summary>
      <section class="k-grid c2">
      <div class="k-card">
        <h3>{{ t('aes67Page.paramsTitle', { name: selectedName }) }}</h3>

        <div v-if="selectedStream === null" class="k-empty solo">
          <span class="t">{{ t('aes67Page.selectStream') }}</span>
        </div>

        <template v-else>
          <div class="fields">
            <label>
              <span>{{ t('aes67Page.name') }}</span>
              <el-input v-model="selectedStream.name" :placeholder="t('aes67Page.namePlaceholder')" />
            </label>
            <label>
              <span>{{ t('aes67Page.group') }}</span>
              <el-input v-model="selectedStream.group" placeholder="239.69.16.150" />
            </label>
            <label>
              <span>{{ t('aes67Page.port') }}</span>
              <el-input-number v-model="selectedStream.port" :min="1" :max="65535" controls-position="right" />
            </label>
            <label>
              <span>{{ t('aes67Page.payloadType') }}</span>
              <el-input-number v-model="selectedStream.payload_type" :min="96" :max="127" controls-position="right" />
            </label>
            <label>
              <span>{{ t('aes67Page.channels') }}</span>
              <el-input-number
                :key="'channels-' + selectedIndex + '-' + channelsFieldKey"
                :model-value="selectedStream.channels"
                :min="1"
                :max="8"
                controls-position="right"
                @update:model-value="(value: number | undefined) => onChannelsChange(selectedStream as Aes67StreamSettings, value)"
              />
            </label>
            <div v-if="advancedSlots" class="map-field map-field--explicit" :class="{ 'has-error': mapInputError !== null || selectedStreamProblem !== null }">
              <span>{{ t('aes67Page.map') }}</span>
              <el-input
                v-model="mapDraftText"
                placeholder="0,1,2,3"
                @update:model-value="onMapTextChange"
              />
              <p v-if="mapInputError !== null" class="field-error" role="alert">{{ mapInputError }}</p>
              <p v-else-if="selectedStreamProblem !== null" class="field-error" role="alert">{{ selectedStreamProblem }}</p>
              <p v-else class="k-small k-dim field-hint">{{ slotRangeHint }}</p>
              <button
                v-if="selectedStreamProblem !== null"
                class="k-btn k-btn--sm relocate"
                type="button"
                @click="relocateSelected"
              >
                {{ t('aes67Page.relocate') }}
              </button>
            </div>
            <div v-else class="map-field map-field--auto">
              <span>{{ t('aes67Page.map') }}</span>
              <p class="slot-readonly">
                {{ t('aes67Page.slotReadonly', { range: rangeText(slotsFor(selectedIndex) ?? []) || t('aes67Page.slotUnknown') }) }}
              </p>
              <p class="k-small k-dim field-hint">{{ t('aes67Page.slotAutoHint') }}</p>
            </div>
          </div>

          <div class="k-row actions">
            <button class="k-btn primary" type="button" :disabled="applyBlocked" @click="save(true)">
              {{ saving ? t('common.loading') : t('aes67Page.applyHot') }}
            </button>
            <button class="k-btn ghost" type="button" :disabled="saveOnlyBlocked" @click="save(false)">
              {{ saving ? t('common.loading') : t('aes67Page.saveOnly') }}
            </button>
            <button class="k-btn ghost" type="button" :disabled="draft.streams.length <= 1" @click="removeSelected">
              {{ t('aes67Page.removeThis') }}
            </button>
            <span v-if="draftChanged" class="k-small k-dim">{{ t('aes67Page.unsaved') }}</span>
          </div>
          <p v-if="applyDisabledReason !== null" class="k-small k-dim apply-reason" role="status">
            {{ applyDisabledReason }}
          </p>
        </template>
      </div>

      <div class="k-card">
        <div class="k-between">
          <h3>{{ t('aes67Page.sdpTitle') }}</h3>
          <div class="k-row tools">
            <span class="k-badge">{{ t('aes67Page.sdpAuto') }}</span>
            <button class="k-btn k-btn--sm" type="button" :disabled="sdpText.length === 0" @click="copySdp">
              {{ copied ? t('aes67Page.sdpCopied') : t('aes67Page.sdpCopy') }}
            </button>
          </div>
        </div>
        <p class="k-small k-dim derive">{{ t('aes67Page.sdpDerive') }}</p>
        <p class="k-small k-dim derive">{{ t('aes67Page.sdpNoRefclk') }}</p>
        <p v-if="sampleRate === null" class="k-small k-dim derive">{{ t('aes67Page.sdpNoRate') }}</p>
        <pre class="sdp k-mono">{{ sdpText === '' ? t('aes67Page.selectStream') : sdpText }}</pre>
      </div>
      </section>
    </details>

    <details class="k-card fold" data-testid="buffer-settings">
      <summary class="fold__summary">
        {{ t('aes67Page.bufferSettingsTitle') }}
        <span v-if="bufferAnyDirty" class="fold__badge">{{ t('aes67Page.bufferDirtyShort') }}</span>
      </summary>
      <div class="fold__body">
        <p class="k-small k-dim">{{ t('aes67Page.bufferNote') }}</p>
        <!-- 空/不可用时必须说清「为什么这里没有可改的行」，否则看起来像按钮丢了（2026-12-14 巡检）。 -->
        <p
          v-if="bufferSettingsNoteKey !== null"
          class="k-small k-dim"
          data-testid="buffer-settings-note"
          role="status"
        >
          {{ t(bufferSettingsNoteKey) }}
        </p>

        <ul class="buffer-settings">
          <li v-for="row in bufferRowList" :key="row.index" class="buffer-setting" data-testid="buffer-setting-row">
            <span class="buffer-setting__name">{{ row.label }}</span>
            <template v-if="row.settingsIndex !== null">
              <el-radio-group
                size="small"
                :model-value="draftMode(row.settingsIndex)"
                @update:model-value="(value: string | number | boolean | undefined) => onBufferMode(row.settingsIndex, value)"
              >
                <el-radio-button value="fixed">{{ t('aes67Page.bufferModeFixed') }}</el-radio-button>
                <el-radio-button value="adaptive">{{ t('aes67Page.bufferModeAdaptive') }}</el-radio-button>
              </el-radio-group>
              <!-- Commit on @change (blur/enter/step), not on every keystroke: an intermediate null
                   from el-input-number must not clear the draft (see onBufferLatency docstring). -->
              <el-input-number
                size="small"
                data-testid="buffer-latency-input"
                :min="BUFFER_LATENCY_MIN_MS"
                :max="BUFFER_LATENCY_MAX_MS"
                :step="0.5"
                :model-value="draftLatency(row.settingsIndex)"
                :placeholder="t('aes67Page.bufferLatencyPlaceholder')"
                controls-position="right"
                @input="(value: string | number | null | undefined) => onBufferLatencyTyping(row.settingsIndex, value)"
                @change="(value: number | null | undefined) => onBufferLatency(row.settingsIndex, value)"
              />
              <button
                class="k-btn k-btn--sm ghost"
                type="button"
                data-testid="buffer-latency-clear"
                :disabled="draftLatency(row.settingsIndex) === null"
                :title="t('aes67Page.bufferLatencyClearHint')"
                @click="clearBufferLatency(row.settingsIndex)"
              >
                {{ t('aes67Page.bufferLatencyClear') }}
              </button>
              <span class="k-small k-dim">{{ t('aes67Page.bufferCurrent', { value: currentBufferText(row.index) }) }}</span>
              <span
                v-if="bufferLatencyNotice[row.settingsIndex] !== undefined"
                class="k-small buffer-latency-notice"
                data-testid="buffer-latency-notice"
                role="status"
              >
                {{ bufferLatencyNotice[row.settingsIndex] }}
              </span>
            </template>
            <span v-else class="k-small k-dim">{{ t('aes67Page.bufferLiveOnly') }}</span>
            <span v-if="bufferDirty(row.settingsIndex)" class="k-small dirty-note">{{ t('aes67Page.bufferDirty') }}</span>
          </li>
        </ul>

        <p v-if="bufferSaveError !== null" class="k-small field-error" role="alert">{{ bufferSaveError }}</p>
        <div class="k-row actions">
          <button v-if="bufferAnyDirty" class="k-btn primary" type="button" data-testid="buffer-save" :disabled="bufferSaveBlocked" @click="saveBuffers(false)">
            {{ bufferSaving ? t('aes67Page.bufferSaving') : t('aes67Page.bufferSave') }}
          </button>
          <button v-if="bufferAnyDirty" class="k-btn ghost" type="button" :disabled="bufferSaveBlocked || !applyAllowed" @click="saveBuffers(true)">
            {{ t('aes67Page.saveAndRestart') }}
          </button>
          <span v-if="bufferResult !== null" class="k-small pending-note">{{ bufferResult }}</span>
        </div>
        <p class="k-small k-dim">{{ t('aes67Page.bufferRestartNote') }}</p>
      </div>
    </details>

    <details class="k-card fold" data-testid="diagnostics">
      <summary class="fold__summary">{{ t('aes67Page.diagnosticsTitle') }}</summary>
      <div class="fold__body">
        <dl class="diag__facts">
          <dt>{{ t('aes67Page.diagSource') }}</dt>
          <dd class="k-mono diag__path" data-testid="diag-source">{{ buffers === null || buffers.path.length === 0 ? t('aes67Page.unknown') : buffers.path }}</dd>
          <dt>{{ t('aes67Page.diagAge') }}</dt>
          <dd>{{ diagAgeText }}</dd>
          <dt>{{ t('aes67Page.diagStale') }}</dt>
          <dd>{{ diagStaleText }}</dd>
        </dl>
        <ul v-if="diagnostics.lines.length > 0" class="diag__list">
          <li v-for="line in diagnostics.lines" :key="line.key" class="diag__item">
            <span class="diag__name">{{ diagnosticName(line) }}</span>
            <span class="diag__short">{{ t(line.shortKey) }}</span>
            <code v-if="line.raw !== null" class="diag__raw" :title="t('aes67Page.diagRawTitle')">{{ line.raw }}</code>
          </li>
        </ul>
        <p v-else class="k-small k-dim">{{ t('aes67Page.diagNone') }}</p>
        <router-link class="inline-link" data-testid="diag-log-link" :to="logsTarget">{{ t('aes67Page.viewLogs') }}</router-link>
      </div>
    </details>

    <details class="k-card fold" data-testid="sap-fold">
      <summary class="fold__summary">{{ t('aes67Page.foldSap') }}</summary>
      <div class="fold__body">
      <div class="k-between">
        <h3>{{ t('aes67Page.sapTitle') }}</h3>
        <RefreshButton :busy="sapLoading" :label="t('aes67Page.refreshSap')" @click="loadSap" />
      </div>
      <p class="k-small k-dim">{{ t('aes67Page.sapDesc') }}</p>

      <table class="k-table sap">
        <thead>
          <tr>
            <th>{{ t('aes67Page.sapName') }}</th>
            <th>{{ t('aes67Page.sapSource') }}</th>
            <th>{{ t('aes67Page.channels') }}</th>
            <th>PT</th>
            <th>{{ t('aes67Page.sapAction') }}</th>
          </tr>
        </thead>
        <tbody>
          <tr v-for="session in sap === null ? [] : sap.sessions" :key="session.key">
            <td>{{ session.name }}</td>
            <td class="k-mono">{{ sessionSource(session) }}</td>
            <td class="k-mono">{{ sessionChannels(session) }}</td>
            <td class="k-mono">{{ sessionPt(session) }}</td>
            <td>
              <span v-if="streamFromSession(session)" class="k-chip on">{{ t('aes67Page.sapAdded') }}</span>
              <button v-else class="k-btn k-btn--sm" type="button" @click="addFromSap(session)">{{ t('aes67Page.sapJoin') }}</button>
            </td>
          </tr>
          <tr v-if="sap !== null && sap.sessions.length === 0">
            <td colspan="5" class="k-dim">{{ t('aes67Page.sapEmpty') }}</td>
          </tr>
        </tbody>
      </table>

      <div class="k-between foot k-small k-dim">
        <span>{{ sapCounters }}</span>
        <span class="k-mono">GET /api/aes67/sap</span>
      </div>
      </div>
    </details>

    <p v-if="receipt" class="banner" :class="receipt.applied ? 'banner--ok' : 'banner--info'" role="status">
      {{ receipt.applied ? t('aes67Page.applied') : receipt.saved ? t('aes67Page.savedNotApplied') : (receipt.reason ?? t('aes67Page.applyFailed')) }}
    </p>
  </div>
</template>

<style scoped>
.field-error {
  margin: 4px 0 0;
  color: var(--khaen-danger);
  font-size: 12px;
  line-height: 1.4;
}
.field-hint {
  margin: 4px 0 0;
}
.slot-bad { color: var(--khaen-danger); }
.table-scroll { width: 100%; overflow-x: auto; -webkit-overflow-scrolling: touch; }
.streams th, .streams td { white-space: nowrap; }
@media (max-width: 767px) {
  /* 7 列在 390px 里放不下：表格自己横向滚动，不挤成每格一行一个字 */
  .streams { min-width: 600px; }
  .k-card .k-between { flex-wrap: wrap; }
  .slot-mode { white-space: nowrap; }
}
.slot-preview { color: var(--khaen-text-muted); }
.slot-mode { display: inline-flex; align-items: center; gap: 6px; color: var(--khaen-text-secondary); }
.slot-readonly { margin: 6px 0 0; font-family: var(--khaen-font-mono); font-size: 15px; }
.map-field { display: flex; flex-direction: column; gap: 4px; }
.bus-usage { color: var(--khaen-text-secondary); }
.conflict-note { color: var(--khaen-danger); }
.relocate { margin-top: 6px; }
.map-field.has-error :deep(.el-input__wrapper) {
  box-shadow: 0 0 0 1px var(--khaen-danger) inset;
}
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

/* ---------------------------------------------------------------- T49：瘦身布局 */
/* 一个流 = 一块：桌面是 6 列紧凑表格（每列 >= 96px，列不够就减列不缩列），
 * 手机（<768px）折叠成卡片，字段名: 值竖排；两种形态共用同一份 DOM，
 * 不靠 display:none 藏一整张表（隐藏的表格行会被几何审计误判成 0 高）。 */
.stream-table__head,
.stream-row {
  display: grid;
  grid-template-columns: repeat(6, minmax(96px, 1fr));
  gap: 10px;
  align-items: start;
  min-width: 0;
}
.stream-table__head {
  padding: 6px 10px;
  font-size: 12px;
  color: var(--khaen-text-secondary);
  border-bottom: 1px solid var(--khaen-border);
}
.stream-rows { list-style: none; margin: 0; padding: 0; }
.stream-row { padding: 10px; border-bottom: 1px solid var(--khaen-border); }
.stream-row:last-child { border-bottom: 0; }
/* 「最近调整」的一行摘要：桌面放在缓冲列下面（第二行第 4 列），不占别的列。 */
.sf--adjust { grid-column: 4; grid-row: 2; }
.sf__v--sub { font-size: 12px; color: var(--khaen-text-secondary); }
.sf { display: flex; flex-direction: column; gap: 2px; min-width: 0; }
.sf__k { display: none; font-size: 11px; color: var(--khaen-text-secondary); }
.sf__v { min-width: 0; font-size: 13px; overflow-wrap: anywhere; }
.sf__sub { font-size: 12px; color: var(--khaen-text-secondary); overflow-wrap: anywhere; }
.stream-name { overflow-wrap: anywhere; word-break: break-word; }
.status-pill { display: inline-flex; align-items: center; gap: 6px; font-size: 13px; white-space: nowrap; }
.status-pill .dot { width: 8px; height: 8px; border-radius: 50%; background: var(--khaen-text-secondary); }
.status-pill--ok .dot { background: var(--khaen-ok-line, #3c9); }
.status-pill--warn .dot { background: var(--khaen-warning); }
.status-pill--idle .dot { background: var(--khaen-text-secondary); opacity: 0.45; }
.inline-link { font-size: 12px; color: var(--khaen-accent, #4a90d9); text-decoration: underline; overflow-wrap: anywhere; }

/* 折叠面板（默认收起：诊断/缓冲设置/流表/参数/SAP）。 */
.fold { padding: 0; overflow: hidden; }
.fold__summary {
  cursor: pointer;
  padding: 12px 14px;
  font-size: 15px;
  font-weight: 600;
  display: flex;
  align-items: center;
  gap: 8px;
  list-style: none;
}
.fold__summary::-webkit-details-marker { display: none; }
.fold__summary::before { content: '▸'; font-size: 12px; color: var(--khaen-text-secondary); }
.fold[open] > .fold__summary::before { content: '▾'; }
.fold__badge {
  font-size: 11px;
  font-weight: 400;
  padding: 1px 8px;
  border-radius: 999px;
  border: 1px solid var(--khaen-warning);
  color: var(--khaen-warning);
}
.fold__body { padding: 0 14px 14px; display: flex; flex-direction: column; gap: 10px; min-width: 0; }

.buffer-settings { list-style: none; margin: 0; padding: 0; display: flex; flex-direction: column; gap: 10px; }
.buffer-setting { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; min-width: 0; }
.buffer-setting__name { font-size: 13px; min-width: 140px; max-width: 100%; overflow-wrap: anywhere; }
/* 行内提示（越界夹取 / 已清除）：必须看得见，不许静默改用户输入。 */
.buffer-latency-notice { color: var(--khaen-warning, #b8860b); overflow-wrap: anywhere; }

.diag__facts { display: grid; grid-template-columns: max-content minmax(0, 1fr); gap: 4px 12px; margin: 0; font-size: 12px; }
.diag__facts dt { color: var(--khaen-text-secondary); }
.diag__facts dd { margin: 0; min-width: 0; overflow-wrap: anywhere; }
.diag__path { font-size: 11px; }
.diag__list { list-style: none; margin: 0; padding: 0; display: flex; flex-direction: column; gap: 8px; }
.diag__item { display: flex; flex-wrap: wrap; gap: 6px; align-items: baseline; font-size: 12px; min-width: 0; }
.diag__name { color: var(--khaen-text-secondary); min-width: 72px; }
.diag__raw {
  font-family: var(--khaen-font-mono);
  font-size: 11px;
  color: var(--khaen-text-secondary);
  overflow-wrap: anywhere;
  word-break: break-word;
  user-select: text;
}

@media (max-width: 767px) {
  /* 手机：一个流一张卡，三行正事（用户线框）：
   *   ① 名字 + 状态点   ② 声道·采样率 / 缓冲   ③ 欠载·偏差（有调整时多一行摘要）
   * 两列都是 minmax(0, 1fr)：每栏固定分到一半宽度，超长流名只会换行，
   * 不会把某一栏挤到几十像素（那就是"一字一行"的成因，CSS 里绝不能拿内容算列宽）。 */
  .stream-table__head { display: none; }
  .stream-row {
    display: grid;
    grid-template-columns: minmax(0, 1fr) minmax(0, 1fr);
    gap: 3px 10px;
    align-items: baseline;
    padding: 10px 2px;
    border-bottom: 1px solid var(--khaen-border);
  }
  .sf { flex-direction: row; gap: 4px; min-width: 0; }
  .sf__k { display: none; }
  .sf__v { min-width: 0; }
  .sf--stream { grid-column: 1; grid-row: 1; }
  .sf--status { grid-column: 2; grid-row: 1; justify-self: end; }
  .sf--channels { grid-column: 1; grid-row: 2; }
  .sf--buffer { grid-column: 2; grid-row: 2; justify-self: end; text-align: right; }
  .sf--adjust { grid-column: 1 / -1; grid-row: 3; }
  .sf--counters { grid-column: 1 / -1; grid-row: 4; }
  /* 手机不占一行「操作」：查看日志在页头与「诊断」里（用户线框：诊断里放查看日志）。 */
  .sf--actions { display: none; }
}
</style>
