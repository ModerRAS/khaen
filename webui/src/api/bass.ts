/**
 * GET /api/bass（khaen-bass/v1）。真机空模型原文已进测试。
 *
 * 空模型：`{calibration_suggestion:null, config_version:0, crossovers:[], ok:true, reasons:{sample_rate}, relations:[], sample_rate:null, schema, version:0}`
 *
 * 纪律：
 * - `sample_rate: null` = 运行期采样率未知 ⇒ **taps→ms 与分频延迟一律不显示数字**，写「未上报」；
 * - `crossovers` / `relations` 元素结构未定稿：本模块只解析顶层，元素透传；
 * - `calibration_suggestion` 恒为 null（当前不实现入口），非 null 时页面也不解析，避免编字段。
 */
import { ApiClient, ApiError } from './client.ts'

export const BASS_PATH = '/api/bass'

export interface BassSnapshot {
  crossovers: unknown[]
  relations: unknown[]
  calibrationSuggestion: unknown | null
  sampleRate: number | null
  version: number | null
  configVersion: number | null
  reasons: Record<string, string>
  /** crossovers/relations 数组缺失（旧 daemon）时为 true。 */
  listsMissing: boolean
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

export function parseBass(raw: unknown): BassSnapshot {
  if (!isRecord(raw)) {
    throw new ApiError({ status: 0, code: 'invalid_response', message: '/api/bass response is not an object' })
  }
  const crossovers = Array.isArray(raw.crossovers) ? raw.crossovers : null
  const relations = Array.isArray(raw.relations) ? raw.relations : null
  return {
    crossovers: crossovers ?? [],
    relations: relations ?? [],
    calibrationSuggestion: raw.calibration_suggestion ?? null,
    sampleRate: num(raw.sample_rate),
    version: num(raw.version),
    configVersion: num(raw.config_version),
    reasons: reasonsOf(raw.reasons),
    listsMissing: crossovers === null || relations === null
  }
}

export async function fetchBass(client: ApiClient = new ApiClient()): Promise<BassSnapshot> {
  const raw = await client.request<unknown>('GET', BASS_PATH, { timeoutMs: 10000 })
  return parseBass(raw)
}
