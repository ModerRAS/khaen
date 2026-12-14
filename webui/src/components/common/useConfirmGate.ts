/**
 * 「先确认、再执行」的单飞确认门（T378）。
 *
 * 视图里点危险按钮时只调用 ask()：它只把确认框摆出来，**绝不**执行 run。
 * 只有用户点确认后 approve() 才执行一次 run；执行期间再次 approve() / cancel() 都不生效
 * （双击确认不会发第二个请求）。run 抛错会向上传播，调用方的动作函数自己负责显示错误
 * （与三个页面的现状一致：失败都落在页面自己的 errorText / inline 上）。
 *
 * 为什么不用 ElMessageBox：它的 autofocus 默认落在确认按钮上（回车即确认），
 * 且按钮不在本仓库的 44px 触控层里；详见 components/common/ConfirmDialog.vue 的头注释。
 */
import { ref, type Ref } from 'vue'
import type { ConfirmPrompt } from './confirmGate'

export interface ConfirmGate<P> {
  /** 当前待确认的提示（null = 没有确认框）。 */
  prompt: Ref<ConfirmPrompt | null>
  /** 已确认的动作正在执行（确认按钮忙碌态 + 防重复触发）。 */
  running: Ref<boolean>
  /** 摆出确认框（不执行动作）。已有待确认或正在执行时返回 false。 */
  ask(prompt: ConfirmPrompt, payload: P): boolean
  /** 执行待确认的动作，只执行一次；没有待确认动作时返回 false。 */
  approve(): Promise<boolean>
  /** 放弃待确认的动作（不执行）。 */
  cancel(): void
}

export function useConfirmGate<P>(run: (payload: P) => Promise<void>): ConfirmGate<P> {
  const prompt = ref<ConfirmPrompt | null>(null)
  const running = ref(false)
  let pending: { prompt: ConfirmPrompt; payload: P } | null = null

  function ask(next: ConfirmPrompt, payload: P): boolean {
    if (running.value || pending !== null) return false
    pending = { prompt: next, payload }
    prompt.value = next
    return true
  }

  async function approve(): Promise<boolean> {
    if (running.value || pending === null) return false
    const action = pending
    pending = null
    running.value = true
    try {
      await run(action.payload)
      return true
    } finally {
      running.value = false
      prompt.value = null
    }
  }

  function cancel(): void {
    if (running.value) return
    pending = null
    prompt.value = null
  }

  return { prompt, running, ask, approve, cancel }
}
