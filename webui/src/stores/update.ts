/**
 * 一键自动更新 store（T48）。
 *
 * 两个可独立测试的控制器：
 * - 状态：GET /api/update/status（首次加载 + 手动刷新 + 任务进行中 1.5 s 轮询）；
 * - 动作：check / apply / rollback —— 失败时保留 daemon 原始 code + message（页面原样展示），
 *   不做「未知错误」之类的改写。
 *
 * 进度纪律：job.progress 只取后端响应里的值，控制器**不做任何本地推进/插值**；
 * 轮询失败也不改 data（保留最后一次真实快照），错误进 error/actionError。
 */
import { reactive } from 'vue'
import { isTerminalStep, type UpdateApi, type UpdateStatus } from '../api/update.ts'
import { isApiError } from '../api/client.ts'
import { createUpdateApi } from '../api/update.ts'
import { apiClient } from './session.ts'

/** 任务进行中的轮询间隔（毫秒）。 */
export const UPDATE_POLL_INTERVAL_MS = 1500

export type UpdatePhase = 'idle' | 'loading' | 'ready' | 'error'

/** 正在执行的动作（按钮 loading/禁重入；与后端 job 无关）。 */
export type UpdateAction = 'checking' | 'applying' | 'rolling_back' | null

export interface UpdateErrorInfo {
  /** daemon 稳定码（网络层失败是 network_error / request_timeout）。 */
  code: string
  /** daemon 原文 message（原样展示，不翻译、不概括）。 */
  message: string
}

export interface UpdateState {
  data: UpdateStatus | null
  phase: UpdatePhase
  /** 状态读取/轮询失败（成功后清空）。 */
  error: UpdateErrorInfo | null
  /** 当前动作（check/apply/rollback）；null = 空闲。 */
  action: UpdateAction
  /** 最近一次动作失败（daemon 原文 code+message）；动作成功或重新发起时清空。 */
  actionError: UpdateErrorInfo | null
  /** 失败的动作（页面据此选「检查/更新/回滚失败」前缀，不猜）。 */
  actionErrorAction: UpdateAction
  loadedAt: number | null
}

export function createInitialUpdateState(): UpdateState {
  return {
    data: null,
    phase: 'idle',
    error: null,
    action: null,
    actionError: null,
    actionErrorAction: null,
    loadedAt: null
  }
}

/** 任意异常 -> {code,message}（ApiError 原样；其它异常不冒充 daemon 错误）。 */
export function toUpdateErrorInfo(cause: unknown): UpdateErrorInfo {
  if (isApiError(cause)) {
    return { code: cause.code, message: cause.message }
  }
  if (cause instanceof Error) {
    return { code: 'unknown_error', message: cause.message.length > 0 ? cause.message : cause.name }
  }
  return { code: 'unknown_error', message: String(cause) }
}

/** 一行可读错误（code · message），用于内联提示；不做本地化改写。 */
export function formatUpdateError(info: UpdateErrorInfo | null): string | null {
  if (info === null) {
    return null
  }
  const parts = [info.code.trim(), info.message.trim()].filter((part) => part.length > 0)
  return parts.length === 0 ? null : parts.join(' · ')
}

export type UpdateTimerHandle = unknown

export interface UpdateDeps {
  api: UpdateApi
  now?: () => number
  schedule?: (callback: () => void, delayMs: number) => UpdateTimerHandle
  cancel?: (handle: UpdateTimerHandle) => void
  pollIntervalMs?: number
}

export interface UpdateController {
  /** 首次加载（已有数据时幂等返回）；并按需启动轮询。 */
  start(): Promise<void>
  /** 停止轮询（离开页面）。 */
  stop(): void
  /** 手动刷新状态（并发去重）。 */
  refresh(): Promise<void>
  check(): Promise<void>
  apply(params?: { version?: string; allow_downgrade?: boolean }): Promise<void>
  rollback(): Promise<void>
  isPolling(): boolean
}

export function createUpdateController(
  state: UpdateState,
  deps: UpdateDeps
): UpdateController {
  const now = deps.now ?? (() => Date.now())
  const schedule =
    deps.schedule ??
    ((callback: () => void, delayMs: number): UpdateTimerHandle => setTimeout(callback, delayMs))
  const cancel =
    deps.cancel ??
    ((handle: UpdateTimerHandle): void => clearTimeout(handle as ReturnType<typeof setTimeout>))
  const pollIntervalMs = deps.pollIntervalMs ?? UPDATE_POLL_INTERVAL_MS

  let started = false
  let timer: UpdateTimerHandle | null = null
  let inflight: Promise<void> | null = null

  function clearTimer(): void {
    if (timer !== null) {
      cancel(timer)
      timer = null
    }
  }

  /** 只有「有任务且未到终态」才继续轮询；终态立即停（不做无意义轮询）。 */
  function scheduleNext(): void {
    clearTimer()
    if (!started) {
      return
    }
    const job = state.data?.job ?? null
    if (job === null || isTerminalStep(job.step)) {
      return
    }
    timer = schedule(() => {
      timer = null
      void refresh()
    }, pollIntervalMs)
  }

  async function runRefresh(): Promise<void> {
    if (state.data === null) {
      state.phase = 'loading'
    }
    try {
      const status = await deps.api.fetchStatus()
      state.data = status
      state.phase = 'ready'
      state.error = null
      state.loadedAt = now()
    } catch (error) {
      state.error = toUpdateErrorInfo(error)
      state.phase = state.data === null ? 'error' : 'ready'
    } finally {
      inflight = null
      scheduleNext()
    }
  }

  function refresh(): Promise<void> {
    if (inflight !== null) {
      return inflight
    }
    const startedLoad = runRefresh()
    inflight = startedLoad
    return startedLoad
  }

  async function runAction(
    action: Exclude<UpdateAction, null>,
    run: () => Promise<UpdateStatus>
  ): Promise<void> {
    if (state.action !== null) {
      return
    }
    state.action = action
    state.actionError = null
    state.actionErrorAction = null
    try {
      const status = await run()
      state.data = status
      state.phase = 'ready'
      state.error = null
      state.loadedAt = now()
    } catch (error) {
      state.actionError = toUpdateErrorInfo(error)
      state.actionErrorAction = action
    } finally {
      state.action = null
      scheduleNext()
    }
  }

  return {
    async start() {
      started = true
      if (state.data === null) {
        await refresh()
      } else {
        scheduleNext()
      }
    },

    stop() {
      started = false
      clearTimer()
      inflight = null
    },

    refresh,

    check() {
      return runAction('checking', () => deps.api.check())
    },

    apply(params = {}) {
      return runAction('applying', () => deps.api.apply(params))
    },

    rollback() {
      return runAction('rolling_back', () => deps.api.rollback())
    },

    isPolling() {
      return timer !== null
    }
  }
}

/* ---------------------------------------------------------------- 单例装配 */

/** 系统页「一键更新」共享状态。 */
export const updateState = reactive<UpdateState>(createInitialUpdateState())

const controller = createUpdateController(updateState, { api: createUpdateApi(apiClient) })

/** 进入页面：加载状态，任务进行中时自动轮询到终态。 */
export function startUpdatePolling(): Promise<void> {
  return controller.start()
}

/** 离开页面：停止轮询（不动已加载的数据）。 */
export function stopUpdatePolling(): void {
  controller.stop()
}

/** 手动刷新状态快照。 */
export function refreshUpdate(): Promise<void> {
  return controller.refresh()
}

/** 检查更新（只读）。 */
export function checkForUpdate(): Promise<void> {
  return controller.check()
}

/** 一键更新（202 开始 job；随后由轮询读真实步骤）。 */
export function applyUpdate(params: { version?: string; allow_downgrade?: boolean } = {}): Promise<void> {
  return controller.apply(params)
}

/** 回滚到上一版本（202 开始 job）。 */
export function rollbackUpdate(): Promise<void> {
  return controller.rollback()
}

/** 测试用：底层控制器（注入假 api/时钟）。 */
export { controller as updateController }
