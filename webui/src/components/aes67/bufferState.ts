/**
 * AES67 输入缓冲（自适应抖动）的纯逻辑：把 daemon 的 /api/aes67/input-buffers 快照变成可渲染
 * 的单元格，并生成 fixed/adaptive + latency_ms 保存时要发出去的设置。
 *
 * 为什么单独成模块：.vue 里的渲染逻辑没法单测，而「null + 原因」恰恰是最容易写错的地方
 * （一个空值合并成 0 就会把「没有数据」显示成「0 次调整」）。这里每个单元格只有三种形态：
 * - value：有真值（已格式化，不含用户可见文案）；
 * - key：要用 t() 渲染的 i18n key（例如 mode 的 fixed/adaptive）；
 * - missing：没有数据，必须同时带上原因（后端原因原文）；UI 不得自行补 0/null。
 *
 * at_ns 是单调钟时刻（不是墙钟）：只能算两条记录之间的先后与间隔，不能显示成日期。
 */
import type {
  Aes67BufferAdjustment,
  Aes67BufferMode,
  Aes67InputBuffer,
  Aes67InputBuffersSnapshot,
  Aes67InputSettings,
  Aes67StreamSettings
} from '../../api/aes67.ts'

/** 目标延迟的合法范围（与 host build_runtime 的校验一致，见 crates/host/src/aes67_settings.rs）。 */
export const BUFFER_LATENCY_MIN_MS = 1
export const BUFFER_LATENCY_MAX_MS = 50

/** 一个单元格的三种形态。 */
export type BufferCell =
  | { kind: 'value'; text: string }
  | { kind: 'key'; key: string }
  | { kind: 'missing'; reason: string | null }

/** 已知的调整原因（rt-host 的 reason 字段）。 */
const ADJUST_REASON_KEYS: Record<string, string> = {
  startup: 'aes67Page.bufferAdjustReasonStartup',
  raise: 'aes67Page.bufferAdjustReasonRaise',
  lower: 'aes67Page.bufferAdjustReasonLower'
}

/**
 * 已知的控制器 cause（host `AdaptiveCause`；T311d 起 rt-host 状态文件会落这个字段）。
 *
 * 未知 cause（上游加了新枚举）原样显示机读字符串，不猜文案、不吞掉。
 */
const ADJUST_CAUSE_KEYS: Record<string, string> = {
  underrun_raise: 'aes67Page.bufferCauseUnderrunRaise',
  deficit_raise: 'aes67Page.bufferCauseDeficitRaise',
  drain_after_stable: 'aes67Page.bufferCauseDrainAfterStable',
  floor_guard: 'aes67Page.bufferCauseFloorGuard'
}

/** 模式文案 key（fixed/adaptive）。 */
export function modeKey(mode: Aes67BufferMode): string {
  return mode === 'adaptive' ? 'aes67Page.bufferModeAdaptive' : 'aes67Page.bufferModeFixed'
}

function valueCell(text: string): BufferCell {
  return { kind: 'value', text }
}

/** 缺失单元格：后端给了原因就原样带着，没给就显示通用的「无数据」（不编原因）。 */
export function missingCell(reason: string | null | undefined): BufferCell {
  return {
    kind: 'missing',
    reason: reason === null || reason === undefined || reason.length === 0 ? null : reason
  }
}

/** 毫秒数格式化（两位小数；不取整，界面要能和帧数对上）。 */
export function formatMs(value: number | null): string | null {
  if (value === null || !Number.isFinite(value)) return null
  return value.toFixed(2) + ' ms'
}

/** 帧 -> 毫秒；采样率未知时返回 null（绝不假定 48000）。 */
export function framesToMs(frames: number | null, sampleRateHz: number | null): number | null {
  if (frames === null || sampleRateHz === null) return null
  if (!Number.isFinite(frames) || !Number.isFinite(sampleRateHz) || sampleRateHz <= 0) return null
  return (frames * 1000) / sampleRateHz
}

/**
 * 帧数单元格：帧 + 毫秒（帧是后端真值，毫秒由这一路自己的采样率换算）。
 *
 * 采样率未知时只显示帧——不假定 48 kHz，也不把 null 变成 0；
 * null 一律 missing + 后端原因（deficit/floor 缺失时正是这样）。
 */
export function framesWithMsCell(
  frames: number | null,
  sampleRateHz: number | null,
  reason: string | null
): BufferCell {
  if (frames === null) return missingCell(reason)
  const ms = framesToMs(frames, sampleRateHz)
  return valueCell(
    ms === null ? String(frames) + ' frames' : String(frames) + ' frames (' + ms.toFixed(2) + ' ms)'
  )
}

/**
 * 从这一路自己的 target_ms / latency_frames 反解采样率。
 *
 * rt-host 的 target_ms 就是 latency_frames * 1000 / plan_rate 算出来的，所以两个真值同时存在
 * 时这个比值是精确的；拿不到就返回 null，绝不假定 48000。
 */
export function streamSampleRate(stream: Aes67InputBuffer | null): number | null {
  if (stream === null) return null
  const frames = stream.latency_frames
  const ms = stream.target_ms
  if (frames === null || ms === null) return null
  if (!Number.isFinite(frames) || !Number.isFinite(ms) || frames <= 0 || ms <= 0) return null
  const rate = Math.round((frames * 1000) / ms)
  return Number.isFinite(rate) && rate > 0 ? rate : null
}

/** 一路流里的逐字段原因（daemon 的 stream.reasons 映射）。 */
function fieldReason(stream: Aes67InputBuffer, key: string): string | null {
  const reason = stream.reasons[key]
  return typeof reason === 'string' && reason.length > 0 ? reason : null
}

/** 一次调整的展示行。 */
export interface BufferAdjustmentRow {
  index: number
  /** 变化方向文案 key（startup/raise/lower；未知原因走 Unknown）。 */
  reasonKey: string
  reasonRaw: string | null
  beforeFrames: number | null
  afterFrames: number | null
  beforeMs: number | null
  afterMs: number | null
  /** 前后帧数 + 毫秒（毫秒拿不到时只显示帧）。 */
  delta: BufferCell
  /** 控制器 cause：已知 cause 走 key、未知非空串原样显示、null 显示原因。 */
  cause: BufferCell
  /** 本次决策依据的缺口（帧 + 毫秒；null 显示后端原因，不填 0）。 */
  deficit: BufferCell
  /** 失败记忆下限（帧 + 毫秒；0 是「还没有欠载证据」这个事实，不是缺失）。 */
  floor: BufferCell
  /** 时刻：相对最新一条的间隔（单调钟）；最新一条显示「最新」；拿不到显示原因。 */
  at: BufferCell
}

/** 一路缓冲的展示行。 */
export interface BufferRow {
  /** 本页顺序（0 基）。 */
  index: number
  /** 设置文件里的序号；这条流不在设置文件里时为 null。 */
  settingsIndex: number | null
  /** 实时快照里的序号；这条流没有实时数据时为 null。 */
  liveIndex: number | null
  settings: Aes67StreamSettings | null
  live: Aes67InputBuffer | null
  /** 行标题：name -> stream_id -> group:port。 */
  label: string
  streamId: string | null
  /** 实时模式（live）；未知为 null。 */
  mode: Aes67BufferMode | null
  /**
   * 设置文件里的**生效**模式（没写 mode ⇒ 缺省 adaptive，与 rt-host 的缺省语义一致）。
   *
   * 与 `mode`（实时快照里的值）不同：这一列是"重启后会跑的模式"。
   */
  configuredMode: Aes67BufferMode
  /** 模式是不是设置文件显式写的；false = 跑的是缺省值（界面要说明"默认值"）。 */
  modeExplicit: boolean
  configuredLatencyMs: number | null
  /** 已保存的设置与正在运行的模式不一致（需要重启 rt-host 才生效）。 */
  pendingRestart: boolean
  modeCell: BufferCell
  targetCell: BufferCell
  framesCell: BufferCell
  startingCell: BufferCell
  probeCell: BufferCell
  adjustmentsCountCell: BufferCell
  adjustments: BufferAdjustmentRow[]
  adjustmentsReason: string | null
  underrunsCell: BufferCell
  underrunsAfterDecreaseCell: BufferCell
  alignmentCell: BufferCell
  /** daemon 上报的逐字段缺失原因（正常为空）。 */
  missingReasons: Array<{ field: string; reason: string }>
}

/**
 * 设置文件没写 `mode` 时 rt-host 采用的缺省缓冲模式（T311e：默认开自适应，初始目标 4 ms）。
 *
 * 单一事实来源是 rt-host 的 `app::DEFAULT_BUFFER_MODE`（crates/rt-host/src/main.rs）；
 * 前端与它不同 crate，只能按同一契约各留一份常量，两边都有测试锁住。
 */
export const DEFAULT_BUFFER_MODE: Aes67BufferMode = 'adaptive'

/** 一路流**生效的**配置模式：设置文件写了就用它，没写就是缺省 adaptive。 */
export function configuredModeOf(settings: Aes67StreamSettings | null): Aes67BufferMode {
  return settings?.mode === 'fixed' || settings?.mode === 'adaptive'
    ? settings.mode
    : DEFAULT_BUFFER_MODE
}

/**
 * 模式是不是设置文件**显式**写的。
 *
 * false = 这一路跑的是缺省值：界面必须说明"这是默认值"，否则用户会以为自适应是自己配的。
 */
export function configuredModeExplicit(settings: Aes67StreamSettings | null): boolean {
  return settings?.mode === 'fixed' || settings?.mode === 'adaptive'
}

/**
 * 已保存的设置是否还没进数据面。
 *
 * 自适应模式下目标延迟本来就会动（控制器的职责），所以只有「模式不一致」算待生效；
 * fixed 模式目标延迟应当等于配置的 latency_ms，不一致才说明 rt-host 还没重读设置文件。
 */
export function pendingRestart(
  live: Aes67InputBuffer | null,
  configuredMode: Aes67BufferMode,
  configuredLatencyMs: number | null
): boolean {
  if (live === null) return false
  if (live.mode !== null && live.mode !== configuredMode) return true
  if (configuredMode === 'fixed' && configuredLatencyMs !== null && live.target_ms !== null) {
    return Math.abs(live.target_ms - configuredLatencyMs) > 0.01
  }
  return false
}

function deltaCell(
  beforeFrames: number | null,
  afterFrames: number | null,
  sampleRateHz: number | null
): BufferCell {
  if (beforeFrames === null || afterFrames === null) {
    return missingCell('the adjustment record does not report both before_frames and after_frames')
  }
  const beforeMs = framesToMs(beforeFrames, sampleRateHz)
  const afterMs = framesToMs(afterFrames, sampleRateHz)
  const frames = String(beforeFrames) + ' -> ' + String(afterFrames) + ' frames'
  if (beforeMs === null || afterMs === null) {
    return valueCell(frames)
  }
  return valueCell(frames + ' (' + beforeMs.toFixed(2) + ' -> ' + afterMs.toFixed(2) + ' ms)')
}

function causeCell(adjustment: Aes67BufferAdjustment): BufferCell {
  const cause = adjustment.cause
  if (cause === null || cause.length === 0) {
    return missingCell(adjustment.cause_reason)
  }
  const key = ADJUST_CAUSE_KEYS[cause]
  return key === undefined ? valueCell(cause) : { kind: 'key', key }
}

function atCell(
  adjustment: Aes67BufferAdjustment,
  newestNs: number | null,
  missingReason: string | null = null
): BufferCell {
  if (adjustment.at_ns === null) {
    return missingCell(missingReason)
  }
  if (newestNs === null || adjustment.at_ns >= newestNs) {
    return { kind: 'key', key: 'aes67Page.' + 'bufferAdjustNewest' }
  }
  const seconds = (newestNs - adjustment.at_ns) / 1e9
  return valueCell('-' + seconds.toFixed(2) + ' s')
}

/** 一路缓冲的展示行（live 为 null = 这条流只有设置、没有实时快照）。 */
export function bufferRow(
  live: Aes67InputBuffer | null,
  settings: Aes67StreamSettings | null,
  indices: { index: number; settingsIndex: number | null; liveIndex: number | null }
): BufferRow {
  const sampleRate = streamSampleRate(live)
  const configuredMode = configuredModeOf(settings)
  const modeExplicit = configuredModeExplicit(settings)
  const configuredLatencyMs = settings?.latency_ms ?? null
  const streamId = live?.stream_id ?? null
  const name = settings?.name ?? null
  const label =
    name !== null && name.length > 0
      ? name
      : settings !== null
        ? settings.group + ':' + String(settings.port)
        : streamId ?? ''

  const adjustmentRows: BufferAdjustmentRow[] = []
  if (live !== null && live.adjustments !== null) {
    const rawAdjustments = live.adjustments
    const newestNs = rawAdjustments.reduce<number | null>(
      (acc, item) =>
        item.at_ns === null ? acc : acc === null ? item.at_ns : Math.max(acc, item.at_ns),
      null
    )
    rawAdjustments.forEach((item, index) => {
      const rawReason = item.reason
      const knownKey = rawReason === null ? undefined : ADJUST_REASON_KEYS[rawReason]
      adjustmentRows.push({
        index,
        reasonKey: knownKey ?? 'aes67Page.bufferAdjustReasonUnknown',
        reasonRaw: rawReason,
        beforeFrames: item.before_frames,
        afterFrames: item.after_frames,
        beforeMs: framesToMs(item.before_frames, sampleRate),
        afterMs: framesToMs(item.after_frames, sampleRate),
        delta: deltaCell(item.before_frames, item.after_frames, sampleRate),
        cause: causeCell(item),
        deficit: framesWithMsCell(item.deficit_frames, sampleRate, item.deficit_frames_reason),
        floor: framesWithMsCell(item.floor_frames, sampleRate, item.floor_frames_reason),
        at: atCell(item, newestNs, fieldReason(live, 'adjustments[' + String(index) + '].at_ns'))
      })
    })
  }

  const missingReasons =
    live === null
      ? []
      : Object.entries(live.reasons).map(([field, reason]) => ({ field, reason }))

  const modeCell: BufferCell =
    live === null
      ? missingCell(null)
      : live.mode !== null
        ? { kind: 'key', key: modeKey(live.mode) }
        : missingCell(live.mode_reason)

  const targetText = live === null ? null : formatMs(live.target_ms)
  const targetCell: BufferCell =
    live === null
      ? missingCell(null)
      : targetText !== null
        ? valueCell(targetText)
        : missingCell(live.target_ms_reason)

  const framesCell: BufferCell =
    live === null
      ? missingCell(null)
      : live.latency_frames !== null
        ? valueCell(String(live.latency_frames) + ' frames')
        : missingCell(live.latency_frames_reason)

  const startingCell: BufferCell =
    live === null || live.starting === null
      ? missingCell(live === null ? null : live.starting_reason)
      : {
          kind: 'key',
          key: live.starting ? 'aes67Page.' + 'bufferStarting' : 'aes67Page.' + 'bufferStarted'
        }

  const probeCell: BufferCell =
    live === null
      ? missingCell(null)
      : live.probe !== null
        ? valueCell(
            live.probe.min_ms.toFixed(2) +
              ' ... ' +
              live.probe.max_ms.toFixed(2) +
              ' ms / ' +
              String(live.probe.samples) +
              ' samples'
          )
        : missingCell(live.probe_reason)

  const adjustmentsCountCell: BufferCell =
    live === null
      ? missingCell(null)
      : live.adjustments_count !== null
        ? valueCell(String(live.adjustments_count))
        : missingCell(live.adjustments_count_reason)

  const underrunsCell: BufferCell =
    live === null
      ? missingCell(null)
      : live.counters.underruns !== null
        ? valueCell(String(live.counters.underruns))
        : missingCell(live.counters.underruns_reason ?? live.counters_reason)

  const underrunsAfterDecreaseCell: BufferCell =
    live === null
      ? missingCell(null)
      : live.counters.underruns_after_decrease !== null
        ? valueCell(String(live.counters.underruns_after_decrease))
        : missingCell(
            live.counters.underruns_after_decrease_reason ?? live.counters_reason
          )

  const alignmentCell: BufferCell =
    live === null
      ? missingCell(null)
      : live.alignment !== null
        ? valueCell(JSON.stringify(live.alignment))
        : missingCell(live.alignment_reason)

  return {
    index: indices.index,
    settingsIndex: indices.settingsIndex,
    liveIndex: indices.liveIndex,
    settings,
    live,
    label,
    streamId,
    mode: live?.mode ?? null,
    configuredMode,
    modeExplicit,
    configuredLatencyMs,
    pendingRestart: pendingRestart(live, configuredMode, configuredLatencyMs),
    modeCell,
    targetCell,
    framesCell,
    startingCell,
    probeCell,
    adjustmentsCountCell,
    adjustments: adjustmentRows,
    adjustmentsReason: live === null ? null : live.adjustments_reason,
    underrunsCell,
    underrunsAfterDecreaseCell,
    alignmentCell,
    missingReasons
  }
}

/** 设置文件里的一路流对应的实时快照（按 stream_id = group:port 对齐；对不上就 null）。 */
export function matchLive(
  settings: Aes67StreamSettings | null,
  streams: readonly Aes67InputBuffer[]
): { stream: Aes67InputBuffer; index: number } | null {
  if (settings === null) return null
  const wanted = settings.group + ':' + String(settings.port)
  for (let index = 0; index < streams.length; index += 1) {
    if (streams[index].stream_id === wanted) {
      return { stream: streams[index], index }
    }
  }
  return null
}

/**
 * 页面行：先按设置文件的顺序，再把「实时有、设置文件没有」的流追加在后面（不隐藏任何数据）。
 *
 * 这样 rt-host 停着也能改设置（模式是设置文件字段），而实时列如实显示「无数据 + 原因」。
 */
export function bufferRows(
  snapshot: Aes67InputBuffersSnapshot | null,
  settings: Aes67InputSettings | null
): BufferRow[] {
  const streams = snapshot?.streams ?? []
  const configured = settings?.streams ?? []
  const used = new Set<number>()
  const rows: BufferRow[] = []
  configured.forEach((stream, settingsIndex) => {
    const matched = matchLive(stream, streams)
    if (matched !== null) used.add(matched.index)
    rows.push(
      bufferRow(matched === null ? null : matched.stream, stream, {
        index: rows.length,
        settingsIndex,
        liveIndex: matched === null ? null : matched.index
      })
    )
  })
  streams.forEach((stream, liveIndex) => {
    if (used.has(liveIndex)) return
    rows.push(bufferRow(stream, null, { index: rows.length, settingsIndex: null, liveIndex }))
  })
  return rows
}

/** 整块的空状态：不可用 / 空 / 有数据。 */
export type BufferSectionState =
  | { kind: 'ok' }
  | { kind: 'unavailable'; reason: string | null }
  | { kind: 'empty'; reason: string | null }

/** 快照的整体状态（不可用与「没有流」是两件事，必须分开）。 */
export function bufferSectionState(snapshot: Aes67InputBuffersSnapshot | null): BufferSectionState {
  if (snapshot === null) return { kind: 'unavailable', reason: null }
  if (!snapshot.available) return { kind: 'unavailable', reason: snapshot.reason }
  if (snapshot.streams.length === 0) return { kind: 'empty', reason: snapshot.streams_reason }
  return { kind: 'ok' }
}

/* --------------------------------------------------------------- 保存设置 */

/** 一次编辑（只带要改的字段；latencyMs 为 null = 清掉显式毫秒，交给 jitter_frames/默认）。 */
export interface BufferEdit {
  mode?: Aes67BufferMode
  latencyMs?: number | null
}

/** 目标延迟是否在 1–50 ms 内（与 host 校验一致，越界不让发给后端）。 */
export function latencyValid(value: number | null): boolean {
  if (value === null) return true
  return Number.isFinite(value) && value >= BUFFER_LATENCY_MIN_MS && value <= BUFFER_LATENCY_MAX_MS
}

/**
 * 数字输入框的一次输入 → 草稿该写什么（B-fix 2026-12-13「输完就消失」）。
 *
 * 用户报的现象：AES67 页 → 折叠「缓冲设置」→ 输入目标延迟，**输完数字自己消失**。
 * 根因是输入框当时写的是「单向值 + 每次 update:model-value 都回写草稿」：
 * el-input-number 在输入中间态（清空、只输了小数点、光标过程中）会 emit null/undefined，
 * 草稿被写成 null，:value 立刻把输入框清空 —— 用户看到的就是「输完就没了」。
 *
 * 语义（三种情况必须分开，不能一律赋值）：
 * - null / undefined / NaN（输入中间态、被清空）→ **keep**：保持草稿原值，不写；
 *   用户要清掉显式延迟，走「用自适应默认」这个明确操作（clear 路径），而不是靠删空输入框。
 * - 有限且在 [MIN, MAX] → set，原样写。
 * - 有限但越界 → set 成夹取后的边界值，并置 clamped=true，调用方**必须**给出可见提示
 *   （静默改用户输入是最糟的一种「不假成功」）。
 */
export type LatencyInputOutcome =
  | { kind: 'keep'; reason: 'intermediate' }
  | { kind: 'set'; value: number; clamped: boolean }

export function latencyInputOutcome(raw: number | null | undefined): LatencyInputOutcome {
  if (raw === null || raw === undefined || typeof raw !== 'number' || !Number.isFinite(raw)) {
    return { kind: 'keep', reason: 'intermediate' }
  }
  if (raw < BUFFER_LATENCY_MIN_MS) return { kind: 'set', value: BUFFER_LATENCY_MIN_MS, clamped: true }
  if (raw > BUFFER_LATENCY_MAX_MS) return { kind: 'set', value: BUFFER_LATENCY_MAX_MS, clamped: true }
  return { kind: 'set', value: raw, clamped: false }
}

/** 深拷贝一路设置（不改动原对象；map 只在存在时复制）。 */
export function cloneStreamSettings(stream: Aes67StreamSettings): Aes67StreamSettings {
  return {
    group: stream.group,
    port: stream.port,
    payload_type: stream.payload_type,
    channels: stream.channels,
    ...(stream.map === undefined ? {} : { map: [...stream.map] }),
    jitter_frames: stream.jitter_frames ?? null,
    mode: stream.mode ?? null,
    latency_ms: stream.latency_ms ?? null,
    name: stream.name ?? null
  }
}

/**
 * 把编辑写进整份设置（返回新对象；PUT /api/aes67/input 要的就是整份 config）。
 *
 * 为什么整份发：设置文件 schema 是 fail-closed 的（deny_unknown_fields），没有逐路打补丁的
 * 接口；整份发也保证其它流（group/channels/map）不被这次编辑悄悄改掉。
 */
export function applyBufferEdit(
  settings: Aes67InputSettings,
  index: number,
  edit: BufferEdit
): Aes67InputSettings {
  const streams = settings.streams.map((stream, streamIndex) => {
    const copy = cloneStreamSettings(stream)
    if (streamIndex !== index) return copy
    if (edit.mode !== undefined) copy.mode = edit.mode
    if (edit.latencyMs !== undefined) copy.latency_ms = edit.latencyMs
    return copy
  })
  return { schema: settings.schema, streams }
}

/**
 * 只包含真正改动字段的编辑（null = 没改）。
 *
 * 为什么要这层：保存时若把草稿里所有流都写回，未动的流会被写进显式的 mode:"fixed"
 * （mode_source 从 default 变成 config），等于悄悄改了别人的设置。只发真正变化的字段，
 * 回执里的改变也才对得上。
 */
export function changedEdit(
  settings: Aes67InputSettings | null,
  index: number,
  draft: { mode: Aes67BufferMode; latencyMs: number | null }
): BufferEdit | null {
  const stream = settings?.streams[index]
  if (settings === null || stream === undefined) return null
  const edit: BufferEdit = {}
  // 与**生效**模式比较：没写 mode 的流缺省就是 adaptive，把它当"已保存 adaptive"，
  // 才不会在用户只改 latency_ms 时顺手写进一个显式 mode（那会把 default 变成 config）。
  if (draft.mode !== configuredModeOf(stream)) edit.mode = draft.mode
  if (draft.latencyMs !== (stream.latency_ms ?? null)) edit.latencyMs = draft.latencyMs
  return edit.mode === undefined && edit.latencyMs === undefined ? null : edit
}

/** 这份编辑与已保存设置是否不同（决定「未保存」标记）。 */
export function editDirty(
  settings: Aes67InputSettings | null,
  index: number,
  edit: BufferEdit
): boolean {
  const stream = settings?.streams[index]
  if (settings === null || stream === undefined) return false
  if (edit.mode !== undefined && edit.mode !== configuredModeOf(stream)) return true
  if (edit.latencyMs !== undefined && edit.latencyMs !== (stream.latency_ms ?? null)) return true
  return false
}

/* ----------------------------------------------------------------- 错误态 */

export interface SaveErrorInfo {
  code: string | null
  message: string
}

/** 把 API/网络错误压成 {code, message}（ApiError 带稳定 code；不允许吞成「未知错误」）。 */
export function saveErrorInfo(cause: unknown): SaveErrorInfo {
  if (typeof cause === 'object' && cause !== null) {
    const record = cause as { code?: unknown; message?: unknown }
    const code = typeof record.code === 'string' && record.code.length > 0 ? record.code : null
    const message = typeof record.message === 'string' ? record.message : ''
    if (code !== null) {
      return { code, message: message.length > 0 ? message : code }
    }
    if (message.length > 0) return { code: null, message }
  }
  if (cause instanceof Error && cause.message.length > 0) {
    return { code: null, message: cause.message }
  }
  return { code: null, message: String(cause) }
}
