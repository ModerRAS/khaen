/**
 * 「会出声 / 会中断音频 / 会换版本 / 会动设备」动作的统一二次确认文案（T378 / T402）。
 *
 * 背景（2026-12-14 真机只读巡检 HANDOFF/20261214-khaen-webui-e2e/REPORT.md §3/§4 的 F1/F2/F3/F8）：
 * 三处「一单击就动设备」——逐喇叭测试音（22 个通道 + 全部依次测）、音量页解除静音、
 * 系统页引擎启停 chip——单击即发写请求、没有二次确认；而工作区规则要求出声必须落在
 * 允许的时间窗内且用户当轮明确许可（C:\\WorkSpace\\Audio\\AGENTS.md §5.1）。
 * 先例：路由预设已在 T367 改成「总是先确认」（components/routing/presetConfirm.ts）。
 * T402 补齐静态审计（HANDOFF/20261215-khaen-webui-e2e/STATIC-DIFF.md §6.2/§7 的 F4/F5/F8 遗留）：
 * 系统页「一键更新 / 回滚」（会下载校验、切版本并重启服务，音频中断若干秒）与
 * 格式页「重试回读」（会让设备监督器立刻重读设备速率/状态，可能短暂中断，不改配置）。
 * 只读的「检查更新」不在此列：它不改任何状态，不弹确认。
 *
 * 这里只放**文案构造**：纯函数、无 Vue / DOM 依赖，node 单测直接覆盖。
 * 确认框组件本身是 components/common/ConfirmDialog.vue，单飞语义在 useConfirmGate.ts。
 *
 * 文案原则：
 * - 说清「会发生什么」（哪只喇叭 / 几个通道 / 停几秒），不是笼统的「确定吗」；
 * - 中文、面向用户，不出现内部术语与错误码；
 * - 只有「会变吵 / 会断音频」的方向需要确认：静音（变安静）不弹确认，解除静音才弹。
 */

/** i18n 的 t() 形状（只取两者都支持的调用方式，便于组件与单测共用）。 */
export type ConfirmTranslate = (key: string, params?: Record<string, unknown>) => string

/** 一次确认框要显示的三段文案。 */
export interface ConfirmPrompt {
  title: string
  message: string
  ok: string
}

/** 引擎启停动作（与 api/system.ts 的 EngineAction 同义；这里独立声明避免组件层依赖 api）。 */
export type ConfirmableEngineAction = 'start' | 'stop'

/** 毫秒 → 秒数文本：1500 → "1.5"，2000 → "2"（整数秒不带 ".0"）。 */
export function formatSeconds(ms: number): string {
  if (!Number.isFinite(ms) || ms <= 0) return '0'
  const value = Math.round((ms / 1000) * 10) / 10
  return Number.isInteger(value) ? String(value) : value.toFixed(1)
}

/** 单只喇叭的测试音确认：写清在哪只喇叭、响多久。 */
export function speakerTestConfirm(
  t: ConfirmTranslate,
  input: { role: string; ms: number }
): ConfirmPrompt {
  return {
    title: t('confirmGate.speakerTitle'),
    message: t('confirmGate.speakerMessage', { role: input.role, seconds: formatSeconds(input.ms) }),
    ok: t('confirmGate.speakerOk')
  }
}

/**
 * 「全部依次测」的确认：写清会依次响几个通道、大概连续响多久。
 * 每只耗时 ≈ 单只时长 + 450~500 ms 的间隔与收尾（SpeakerTestCard 的循环实现），
 * 所以总时长按 count × (ms + 500) 估个「约」值，不冒充精确。
 */
export function speakerSweepConfirm(
  t: ConfirmTranslate,
  input: { count: number; ms: number }
): ConfirmPrompt {
  const totalSeconds = Math.max(1, Math.round((input.count * (input.ms + 500)) / 1000))
  return {
    title: t('confirmGate.sweepTitle'),
    message: t('confirmGate.sweepMessage', {
      count: input.count,
      seconds: formatSeconds(input.ms),
      totalSeconds
    }),
    ok: t('confirmGate.sweepOk')
  }
}

/**
 * 静音开关：只有「解除静音」需要确认（声音会立刻出来）。
 * 静音方向（nextMuted = true）只会变安静，返回 null = 不弹确认、直接下发。
 */
export function muteConfirm(
  t: ConfirmTranslate,
  input: { nextMuted: boolean }
): ConfirmPrompt | null {
  if (input.nextMuted) return null
  return {
    title: t('confirmGate.unmuteTitle'),
    message: t('confirmGate.unmuteMessage'),
    ok: t('confirmGate.unmuteOk')
  }
}

/** 引擎启停确认：写清会中断音频几秒（启动与停止的后果不同，文案分开）。 */
export function engineConfirm(
  t: ConfirmTranslate,
  input: { action: ConfirmableEngineAction }
): ConfirmPrompt {
  if (input.action === 'start') {
    return {
      title: t('confirmGate.engineStartTitle'),
      message: t('confirmGate.engineStartMessage'),
      ok: t('confirmGate.engineStartOk')
    }
  }
  return {
    title: t('confirmGate.engineStopTitle'),
    message: t('confirmGate.engineStopMessage'),
    ok: t('confirmGate.engineStopOk')
  }
}

/** 更新卡的两个动作：一键更新（下载/校验/切版本/重启）与回滚（切回上一版/重启）。 */
export type ConfirmableUpdateAction = 'apply' | 'rollback'

/** 一键更新 / 回滚确认：写清会下载校验或切回上一版、重启服务，期间音频会中断。 */
export function updateConfirm(
  t: ConfirmTranslate,
  input: { action: ConfirmableUpdateAction }
): ConfirmPrompt {
  if (input.action === 'apply') {
    return {
      title: t('update.confirm.applyTitle'),
      message: t('update.confirm.applyMessage'),
      ok: t('update.confirm.applyOk')
    }
  }
  return {
    title: t('update.confirm.rollbackTitle'),
    message: t('update.confirm.rollbackMessage'),
    ok: t('update.confirm.rollbackOk')
  }
}

/**
 * 「重试回读」确认：会让设备监督器立刻重读设备速率/状态（可能短暂中断音频），但不改配置。
 */
export function retryReadbackConfirm(t: ConfirmTranslate): ConfirmPrompt {
  return {
    title: t('confirmGate.retryReadbackTitle'),
    message: t('confirmGate.retryReadbackMessage'),
    ok: t('confirmGate.retryReadbackOk')
  }
}

/**
 * 「方案历史回滚」确认（T486）：回滚会切回旧方案并 commit，引擎按新方案重配（可能短暂中断音频）；
 * 历史不删除（daemon 新建一个回滚版本）。沿用 T378/T402 的统一二次确认门。
 */
export function planRollbackConfirm(t: ConfirmTranslate, input: { version: number }): ConfirmPrompt {
  return {
    title: t('confirmGate.planRollbackTitle', { version: input.version }),
    message: t('confirmGate.planRollbackMessage', { version: input.version }),
    ok: t('confirmGate.planRollbackOk')
  }
}
