/**
 * GET /api/sinks（khaen-sinks/v1，daemon 真机空模型原文见测试）。
 *
 * 空模型真实响应：
 * `{config_version:0, device:{reason,wired:false}, ok:true, reasons:{sinks:"..."}, schema, sinks:[]}`
 *
 * 纪律：
 * - `sinks: []` 是合法空态（模型没有输出通道 + 运行期 DAC 数未知），不是错误；
 * - `device.wired=false` + `device.reason` 要原样转述（设备 supervisor 未启用）；
 * - 元素结构尚未定稿：本模块**只解析顶层**，元素按 unknown 透传，页面在形状确定前不渲染列。
 */
import { ApiClient, ApiError } from './client.ts'

export const SINKS_PATH = '/api/sinks'

export interface SinksSnapshot {
  sinks: unknown[]
  configVersion: number | null
  deviceWired: boolean | null
  deviceReason: string | null
  reasons: Record<string, string>
  /** sinks 数组缺失（旧 daemon）时为 true。 */
  sinksMissing: boolean
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function num(value: unknown): number | null {
  return typeof value === 'number' && Number.isFinite(value) ? value : null
}

function str(value: unknown): string | null {
  return typeof value === 'string' && value.length > 0 ? value : null
}

function reasonsOf(value: unknown): Record<string, string> {
  if (!isRecord(value)) {
    return {}
  }
  const out: Record<string, string> = {}
  for (const [key, text] of Object.entries(value)) {
    const parsed = str(text)
    if (parsed !== null) {
      out[key] = parsed
    }
  }
  return out
}

export function parseSinks(raw: unknown): SinksSnapshot {
  if (!isRecord(raw)) {
    throw new ApiError({ status: 0, code: 'invalid_response', message: '/api/sinks response is not an object' })
  }
  const list = Array.isArray(raw.sinks) ? raw.sinks : null
  const device = isRecord(raw.device) ? raw.device : null
  return {
    sinks: list ?? [],
    configVersion: num(raw.config_version),
    deviceWired: typeof device?.wired === 'boolean' ? device.wired : null,
    deviceReason: device === null ? null : str(device.reason),
    reasons: reasonsOf(raw.reasons),
    sinksMissing: list === null
  }
}

export async function fetchSinks(client: ApiClient = new ApiClient()): Promise<SinksSnapshot> {
  const raw = await client.request<unknown>('GET', SINKS_PATH, { timeoutMs: 10000 })
  return parseSinks(raw)
}
