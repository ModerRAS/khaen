/**
 * daemon 错误的原样展示（统一要求：失败提示必须带 daemon 原始 code + message，禁止「未知错误」）。
 *
 * 为什么单独一个模块：ApiClient 的 ApiError 字段是 {status, code, message, details}，
 * 但仓库里有用调用点按 `error.detail ?? error.reason ?? error.code` 取（D-10）——
 * detail/reason 在 ApiError 上永远是 undefined，界面上就只剩裸 code。这里只做一件事：
 * 把 ApiError（或任意异常）摊平成一行纯文本，纯函数、无 Vue/DOM 依赖，Node 单测直接覆盖。
 *
 * 纪律：
 * - code 在前、message 在中、details 在后，三段都不吞；
 * - 非 ApiError（代码 bug / 字符串）如实给 message，不冒充 daemon 错误；
 * - 不做本地化：这是「daemon 原文」，主文案由页面按 i18n 包一层（「应用失败：{reason}」）。
 */
import { isApiError } from './client.ts'

/** 摊平后的 daemon 错误三段（code 可能为 null，例如纯异常）。 */
export interface DaemonErrorInfo {
  code: string | null
  message: string | null
  details: unknown
}

/** details 可能代表对象、字符串、数组；压成一行，空值返回空串（不打印 "{}" 噪声）。 */
function detailsText(details: unknown): string {
  if (details === null || details === undefined) return ''
  if (typeof details === 'string') return details.trim()
  if (typeof details === 'number' || typeof details === 'boolean') return String(details)
  try {
    const text = JSON.stringify(details)
    if (text === undefined) return ''
    return text === '{}' || text === '[]' ? '' : text
  } catch {
    return ''
  }
}

/** 把 code / message / details 拼成一行：`code · message · details`（缺哪段就少哪段）。 */
export function formatDaemonErrorInfo(info: DaemonErrorInfo): string {
  const code = (info.code ?? '').trim()
  const message = (info.message ?? '').trim()
  const details = detailsText(info.details)
  const parts = [code, message, details].filter((part) => part.length > 0)
  return parts.join(' · ')
}

/**
 * 任意异常 → 一行可读文本。
 *
 * ApiError 给 `code · message · details`；其它 Error 给 message（空则给 name）；
 * 余下给 String(cause)。返回值可能为空串（调用方此时应给「控制面正忙」这类**具体**原因，
 * 而不是「未知错误」）。
 */
export function formatDaemonError(cause: unknown): string {
  if (isApiError(cause)) {
    return formatDaemonErrorInfo({ code: cause.code, message: cause.message, details: cause.details })
  }
  if (cause instanceof Error) {
    return cause.message.length > 0 ? cause.message : cause.name
  }
  if (cause === null || cause === undefined) return ''
  return String(cause)
}
