/**
 * 各控件自己的「草稿 → 能不能写」规则（快门禁）。
 *
 * 为什么单独一层：同一个「输入框中间态」缺陷在多个控件里重演（增益、最大提升、FIR 抽头数），
 * 规则必须只有一份，否则每个页面各写一遍 clamp 就会各自静默改值。这里把规则抽成纯函数，
 * 组件只负责把结果映射成文案与禁用状态，单测直接打这些函数（webui/tests/input-controls.test.ts）。
 */
import { readNumericDraft, type NumericDraftStatus, type NumericRange } from './numericDraft.ts'

/** 增益范围（与 daemon 的 gain_db 一致：−60…0 dB）。 */
export const GAIN_RANGE_DB: NumericRange = { min: -60, max: 0 }
/** 目标曲线最大提升范围（与 daemon 的 max_boost_db 上限一致）。 */
export const MAX_BOOST_RANGE_DB: NumericRange = { min: 0, max: 18 }
/** FIR 抽头数下限。 */
export const TAPS_MIN = 1

/** 一次「草稿 → 提交值」判定的统一形状。 */
export interface ControlDraft {
  /** 输入框里保留的原文。 */
  text: string
  status: NumericDraftStatus
  /** 可以交给模型的数值；undefined = 本次键入不写模型。 */
  commit: number | undefined
  /** 要展示的提示种类（调用方映射 i18n）；null = 无提示。 */
  notice: 'invalid' | 'out_of_range' | null
  /** 越界前的原始数值（提示「999 → 50」用）。 */
  raw: number | null
  /** 夹到范围内的值（提示用；不一定等于 commit）。 */
  clamped: number | null
}

/**
 * 增益（−60…0 dB）：中间态（`-`）不写模型且不算非法终态；越界按夹取提交（并提示）；
 * 「不是数字」才拦住保存。
 */
export function readGainDraft(text: string): ControlDraft {
  const draft = readNumericDraft(text, GAIN_RANGE_DB)
  if (draft.status === 'ok') {
    return { text, status: 'ok', commit: draft.value ?? undefined, notice: null, raw: null, clamped: null }
  }
  if (draft.status === 'out_of_range') {
    return {
      text,
      status: 'out_of_range',
      commit: draft.clamped ?? undefined,
      notice: 'out_of_range',
      raw: draft.raw,
      clamped: draft.clamped
    }
  }
  if (draft.status === 'invalid') {
    return { text, status: 'invalid', commit: undefined, notice: 'invalid', raw: null, clamped: null }
  }
  return { text, status: 'empty', commit: undefined, notice: null, raw: null, clamped: null }
}

/** 增益草稿是否拦住保存：只有「不是数字」才拦（越界会夹取并提示）。 */
export function gainDraftBlocksSave(text: string): boolean {
  return readGainDraft(text).status === 'invalid'
}

/**
 * 目标曲线最大提升（0…18 dB）：**越界不夹取**，直接算非法。
 * 理由：曲线会写进 daemon 并被求解器使用，静默裁剪等于改了用户的曲线；提示比改值安全。
 */
export function readMaxBoostDraft(text: string): ControlDraft {
  const draft = readNumericDraft(text, MAX_BOOST_RANGE_DB)
  if (draft.status === 'ok') {
    return { text, status: 'ok', commit: draft.value ?? undefined, notice: null, raw: null, clamped: null }
  }
  if (draft.status === 'out_of_range') {
    return {
      text,
      status: 'out_of_range',
      commit: undefined,
      notice: 'out_of_range',
      raw: draft.raw,
      clamped: draft.clamped
    }
  }
  if (draft.status === 'invalid' || draft.status === 'empty') {
    // 空 = 没填，同样不能猜一个默认值写进去
    return { text, status: draft.status, commit: undefined, notice: 'invalid', raw: null, clamped: null }
  }
  return { text, status: draft.status, commit: undefined, notice: null, raw: null, clamped: null }
}

/** FIR 抽头数：必须是 ≥1 的整数；0／空／小数都拦住（旧实现会静默换成默认 512）。 */
export function readTapsDraft(text: string): ControlDraft {
  const trimmed = text.trim()
  const draft = readNumericDraft(trimmed, { min: TAPS_MIN })
  if (draft.status === 'ok' && draft.value !== null && Number.isInteger(draft.value)) {
    return { text, status: 'ok', commit: draft.value, notice: null, raw: null, clamped: null }
  }
  if (draft.status === 'out_of_range') {
    return { text, status: 'out_of_range', commit: undefined, notice: 'out_of_range', raw: draft.raw, clamped: draft.clamped }
  }
  if (draft.status === 'empty') {
    return { text, status: 'empty', commit: undefined, notice: 'invalid', raw: null, clamped: null }
  }
  // 非整数也算非法（1.5 个抽头没有意义）
  return { text, status: 'invalid', commit: undefined, notice: 'invalid', raw: null, clamped: null }
}
