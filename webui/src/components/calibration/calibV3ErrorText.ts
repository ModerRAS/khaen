/**
 * 校准四步页的错误文案：**中文主句 + 后端原文**（2026-12-13 验收修）。
 *
 * 为什么要单独一层：
 *  - 四步页原来用 `error.code + ' · ' + error.detail` 当唯一文案，而 detail 对解析失败是前端自己拼的
 *    英文（`unexpected response from …`）——用户读到的是英文内部原因，而 `error.calibration.*` 里
 *    早就写好了中文主句却一次都没用上（验收报告 copy-audit #1）。
 *  - daemon 的 code/message 仍必须原样可见（数据纪律），所以这里返回两段：主句给人读，原文给人贴给开发者。
 *
 * 纯函数，便于单测（不依赖 Vue / i18n 实例）。
 */
import type { CalibrationErrorInfo } from '../../api/calibration.ts'

export interface CalibrationErrorText {
  /** 中文主句：用户读这一句就够。 */
  main: string
  /** 后端原文（`code · detail`）；本地校验失败（没有后端 code）为 null。 */
  original: string | null
}

/** 表单校验类错误的 detail 是 i18n 键（如 calibV3.step1.channelsInvalid），要翻译成人话。 */
export function isI18nKey(detail: string | undefined): detail is string {
  return typeof detail === 'string' && /^(calibV3|error)\.[A-Za-z0-9_.]+$/.test(detail)
}

/**
 * @param error 校准错误（可能是本地校验错误，也可能是 daemon 结构化错误）
 * @param translate i18n 翻译函数；测试里传 `(key) => key` 即可
 */
export function calibrationErrorText(
  error: CalibrationErrorInfo | null,
  translate: (key: string) => string
): CalibrationErrorText {
  if (error === null) return { main: '', original: null }
  const detail = error.detail
  const main = isI18nKey(detail) ? translate(detail) : translate(error.i18nKey)
  // status === 0：本地校验/网络归类，没有 daemon code 可展示（把 code 印给用户只是噪音）。
  const original = error.status === 0 ? null : error.code + (detail === undefined || detail.length === 0 ? '' : ' · ' + detail)
  return { main, original }
}
