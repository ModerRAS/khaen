/**
 * SSE 实时数字（daemon GET /api/events，每秒一帧 /api/status 同构 JSON）。
 *
 * 规则（lead 2026-12-11 定死）：
 * - **只更新会变的数字**：运行状态、xruns/underruns/blocks/fill、引擎状态、校准进度；
 * - **配置类不从这里更新**：方案/通道/路由/设备仍走各自拉取；
 * - **有未应用草稿时暂停**：否则用户正在改的字段会被推回去；
 * - 断线由 EventSource 自己重连，这里只维护连接状态给 UI 提示。
 */
import { computed, reactive, watch } from 'vue'
import type { StatusResponse } from '../api/status.ts'
import { openStatusStream, type StatusStreamHandle } from '../api/events.ts'
import { statusState } from './status.ts'
import { pendingCount } from './pending.ts'

export interface LiveState {
  /** null = 还没建立过连接；true/false = 当前连接状态。 */
  connected: boolean | null
  /** 最近一帧到达的本地时间（毫秒）。 */
  lastFrameAt: number | null
  /** 有未应用草稿 → 暂停应用帧（连接保持，只是不写进状态）。 */
  paused: boolean
}

export const liveState = reactive<LiveState>({ connected: null, lastFrameAt: null, paused: false })

/** 只允许这些字段被 SSE 覆盖；其余一律保留 HTTP 拉取的配置数据。 */
const INPUT_KEYS = ['underruns', 'jitter_fill', 'blocks', 'dropped'] as const
const OUTPUT_KEYS = ['blocks', 'xruns', 'last_gap_ms'] as const

function asRecord(value: unknown): Record<string, unknown> | null {
  return typeof value === 'object' && value !== null ? (value as Record<string, unknown>) : null
}

function copyNumbers(
  target: Record<string, unknown> | null | undefined,
  source: Record<string, unknown>,
  keys: readonly string[]
): Record<string, unknown> | null | undefined {
  if (target === undefined || target === null) return target
  const next: Record<string, unknown> = { ...target }
  for (const key of keys) {
    if (typeof source[key] === 'number') next[key] = source[key]
  }
  return next
}

/**
 * 把一帧 SSE 数据合并进当前状态：只认数字/运行态，配置不动。
 * 纯函数，供单测直接验证「暂停/配置不被覆盖」语义。
 */
export function applyLiveFrame(current: StatusResponse | null, frame: unknown): StatusResponse | null {
  if (current === null) return null
  const incoming = asRecord(frame)
  if (incoming === null) return current
  if (liveState.paused) return current
  const next: Record<string, unknown> = { ...(current as unknown as Record<string, unknown>) }
  const input = asRecord(incoming.input)
  if (input !== null) {
    const merged = copyNumbers(asRecord(current.input) ?? {}, input, INPUT_KEYS)
    if (merged !== undefined) next.input = merged
  }
  const output = asRecord(incoming.output)
  if (output !== null) {
    const merged = copyNumbers(asRecord(current.output) ?? {}, output, OUTPUT_KEYS)
    if (merged !== undefined) next.output = merged
  }
  // 运行状态与引擎状态：整体替换 state 里这几个键，其余配置键不动
  const state = asRecord(incoming.state)
  if (state !== null) {
    const merged: Record<string, unknown> = { ...(asRecord(current.state) ?? {}) }
    for (const key of ['run_state', 'engine', 'mode', 'muted'] as const) {
      if (key in state) merged[key] = state[key]
    }
    next.state = merged
  }
  // 校准进度：只取 job 进度数字
  const calibration = asRecord(incoming.calibration)
  const currentCalibration = asRecord(current.calibration)
  if (calibration !== null && currentCalibration !== null) {
    const merged: Record<string, unknown> = { ...currentCalibration }
    for (const key of ['progress', 'active_job_id', 'status'] as const) {
      if (key in calibration) merged[key] = calibration[key]
    }
    next.calibration = merged
  }
  return next as unknown as StatusResponse
}

let handle: StatusStreamHandle | null = null
let stopPauseWatch: (() => void) | null = null

/** 启动订阅（幂等）；返回 dispose。 */
export function startLiveStream(): () => void {
  if (handle !== null) {
    return () => undefined
  }
  stopPauseWatch = watch(
    pendingCount,
    (count) => {
      liveState.paused = count > 0
    },
    { immediate: true }
  )
  handle =
    openStatusStream({
      onStatus: (frame) => {
        liveState.connected = true
        liveState.lastFrameAt = Date.now()
        const next = applyLiveFrame(statusState.data, frame)
        if (next !== null) statusState.data = next
      },
      onOpen: () => {
        liveState.connected = true
      },
      onError: () => {
        liveState.connected = false
      }
    }) ?? null
  if (handle === null) {
    liveState.connected = null
  }
  return () => {
    handle?.close()
    handle = null
    stopPauseWatch?.()
    stopPauseWatch = null
    liveState.connected = null
  }
}

export const liveLabel = computed<'live' | 'offline' | 'paused' | 'unsupported'>(() => {
  // 断线优先：即使有草稿，也要先告诉用户「数字已经不动了」
  if (liveState.connected === false) return 'offline'
  if (liveState.paused) return 'paused'
  if (liveState.connected === true) return 'live'
  return 'unsupported'
})
