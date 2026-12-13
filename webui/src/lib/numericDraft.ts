/**
 * 数字输入框的「草稿文本」状态机（2026-12-13 输入类缺陷清扫）。
 *
 * 为什么需要它（这一类缺陷的共同根因）：
 * 受控输入框把 DOM 值从数值模型重新推导（ `:value="n" + @input` 回写数值），
 * 一旦用户键入的是**中间态**（`-`、`-.`、`1e`）或**越界值**，数值模型拿不到数，
 * 于是模型回退到旧值/默认值 → 重新渲染又把 DOM 值改回去 → 用户键进去的字被吃掉
 * （Aes67 目标延迟「输完就消失」是同一类）。另一种坏法是越界值被 clamp 后静默写成别的数，
 * 界面上没有任何提示。
 *
 * 本模块的口径（四条，与清扫任务一致）：
 * 1. 输入框里**永远显示用户键入的原文**（`text`），中间态不清空、不重写；
 * 2. 只有能解析成有限数时才把数值交给模型（`value`），中间态只标记状态；
 * 3. 越界给出 `out_of_range` + `clamped`，由调用方**显式提示**后再决定写不写，绝不静默改；
 * 4. 清空是「空草稿」状态（`empty`），是否等于撤销草稿由调用方决定。
 *
 * 纯函数、无 DOM 依赖 → Node 单测直接覆盖（webui/tests/numeric-draft.test.ts）。
 */

/** 数值范围（缺省 = 该侧不限制）。 */
export interface NumericRange {
  min?: number
  max?: number
}

/** 一次键入后的草稿状态。 */
export type NumericDraftStatus = 'empty' | 'invalid' | 'out_of_range' | 'ok'

export interface NumericDraft {
  /** 输入框里应当显示的文本：**原样**保留用户键入的内容（含 `-` 这种中间态）。 */
  text: string
  status: NumericDraftStatus
  /** status === 'ok' 时为解析出的数值；其它状态为 null。 */
  value: number | null
  /** status === 'out_of_range' 时为越界前的原始数值（用于提示「999 → 50」）。 */
  raw: number | null
  /** status === 'out_of_range' 时夹到范围内的值；其它状态为 null。 */
  clamped: number | null
}

const NUMERIC_TEXT = /^[+-]?(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][+-]?\d+)?$/

/** 文本是否可能还要继续输入（中间态）：`-`、`10.`、`1e` 等，用于控制「保存」是否可点而不清空输入框。 */
export function isPendingNumericText(text: string): boolean {
  const trimmed = text.trim()
  if (trimmed.length === 0) return false
  if (NUMERIC_TEXT.test(trimmed)) return false
  // 中间态：只由数字、符号、小数点、指数标记组成，且还不是一个完整数字。
  return /^[+-]?[\d.eE+\-]*$/.test(trimmed)
}

/** 把数值格式化成输入框文本（null → 空串）；不补 0，不造值。 */
export function formatNumericText(value: number | null | undefined, decimals = 2): string {
  if (value === null || value === undefined || !Number.isFinite(value)) return ''
  if (Number.isInteger(value)) return String(value)
  const factor = Math.pow(10, Math.max(0, Math.min(6, decimals)))
  const rounded = Math.round(value * factor) / factor
  return String(rounded)
}

/** 夹到 [min, max]；NaN 不夹（交给状态机判断），只处理有限值。 */
export function clampToRange(value: number, range: NumericRange): number {
  if (!Number.isFinite(value)) return value
  let next = value
  if (typeof range.min === 'number' && next < range.min) next = range.min
  if (typeof range.max === 'number' && next > range.max) next = range.max
  return next
}

export function isInRange(value: number, range: NumericRange): boolean {
  if (!Number.isFinite(value)) return false
  if (typeof range.min === 'number' && value < range.min) return false
  if (typeof range.max === 'number' && value > range.max) return false
  return true
}

/**
 * 读一次草稿文本 → 状态。纯函数：同样的输入永远同样的输出（单测锁定四种状态）。
 * 注意：**不**把 text 规范化（不改写用户的原文），调用方直接把它绑回输入框即可阻止「打字被吃掉」。
 */
export function readNumericDraft(text: string, range: NumericRange = {}): NumericDraft {
  const raw = text
  const trimmed = text.trim()
  if (trimmed.length === 0) {
    return { text: raw, status: 'empty', value: null, raw: null, clamped: null }
  }
  if (!NUMERIC_TEXT.test(trimmed)) {
    return { text: raw, status: 'invalid', value: null, raw: null, clamped: null }
  }
  const value = Number(trimmed)
  if (!Number.isFinite(value)) {
    return { text: raw, status: 'invalid', value: null, raw: null, clamped: null }
  }
  if (!isInRange(value, range)) {
    return { text: raw, status: 'out_of_range', value: null, raw: value, clamped: clampToRange(value, range) }
  }
  return { text: raw, status: 'ok', value, raw: null, clamped: null }
}

/**
 * 输入框下一次应当显示的文本。
 *
 * 这是「中间态不清空」的落点：有草稿文本就用草稿原文；没有草稿才用模型值格式化。
 * 因为渲染值 === 用户键入值，Vue 的 `:value` patch 不会改 DOM，用户的中间态就留住了。
 */
export function draftTextOf(draft: string | undefined, modelValue: number | null | undefined, decimals = 2): string {
  if (draft !== undefined) return draft
  return formatNumericText(modelValue ?? null, decimals)
}

/** 一次键入的处理结果：给调用方决定「写不写模型」。 */
export interface NumericInputOutcome {
  /** 保留在输入框里的文本（永远是键入原文）。 */
  text: string
  status: NumericDraftStatus
  /** 应写入模型的值：ok → 数值；out_of_range + 调用方接受夹取 → clamped；其它 → undefined（不要写）。 */
  commit: number | undefined
  /** 需要展示的提示种类（调用方映射 i18n），null = 无提示。 */
  notice: 'invalid' | 'out_of_range' | null
}

/**
 * 键入处理（把 readNumericDraft 的结果翻成「写不写 + 提不提示」）。
 *
 * @param acceptClamp true = 越界时按夹取后的值写入模型（调用方同时展示 out_of_range 提示）；
 *                    false = 越界时不写模型，只提示（例如电平/提升量这类允许用户改正的字段）。
 */
export function applyNumericInput(text: string, range: NumericRange = {}, acceptClamp = true): NumericInputOutcome {
  const draft = readNumericDraft(text, range)
  if (draft.status === 'ok') {
    return { text, status: 'ok', commit: draft.value ?? undefined, notice: null }
  }
  if (draft.status === 'out_of_range') {
    return {
      text,
      status: 'out_of_range',
      commit: acceptClamp ? draft.clamped ?? undefined : undefined,
      notice: 'out_of_range'
    }
  }
  if (draft.status === 'invalid') {
    return { text, status: 'invalid', commit: undefined, notice: 'invalid' }
  }
  return { text, status: 'empty', commit: undefined, notice: null }
}

/** 是否处于「用户已经键入了不该保存的东西」状态（用于禁用保存/应用）。 */
export function draftBlocksCommit(status: NumericDraftStatus): boolean {
  return status === 'invalid'
}
