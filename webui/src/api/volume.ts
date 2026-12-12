/**
 * D-030 软件总音量：`GET/PUT /api/volume`（daemon 端点见 docs/API.md §13）。
 *
 * 纪律：
 * - `db`/`muted`/`applied_block` 是 **rt-host 回读**；拿不到就是 null（daemon 同时给 reason），
 *   这里不把 null 折成 0 / false 冒充当前值（D-008）；
 * - `db` 是软件内总音量（与每通道增益相乘），与声卡/功放硬件音量无关；
 * - 范围恒为 −60…0 dB，上限 0（软件内只减不增）；−60 及以下 = 静音；
 * - 失败一律抛 ApiError（带 daemon 原始 code + message），由页面原样展示，不做“未知错误”。
 */
import { ApiClient, ApiError } from './client.ts'

/** 端点。 */
export const VOLUME_PATH = '/api/volume'

/** 总音量下限（dB）；该值及以下 = 静音。 */
export const VOLUME_DB_MIN = -60
/** 总音量上限（dB）：恒为 0，任何路径都不得更大（D-030）。 */
export const VOLUME_DB_MAX = 0
/** 滑块的 dB 步进。 */
export const VOLUME_DB_STEP = 0.5

/** 一次读数/回读（GET /api/volume 与 PUT 的公共字段）。 */
export interface VolumeSnapshot {
  /** 当前生效的软件总音量（dB；不可读 = null）。 */
  db: number | null
  /** 静音开关（= 既有 program_mute；不可读 = null）。 */
  muted: boolean | null
  /** 最近一次音量生效的块号（不可读 = null）。 */
  appliedBlock: number | null
  /** rt-host 是否真的给出了回读（false 时 db/muted 恒 null）。 */
  available: boolean
  /** 不可用的具体原因（daemon 原文；可用时为 null）。 */
  reason: string | null
  /** 数据来源：rt-host / daemon-process。 */
  source: string | null
  /** daemon 持久化的用户设置（重启恢复用；与回读值分别显示，不混成一个数）。 */
  persistedDb: number | null
  /** 逐字段缺失原因（daemon 原文）。 */
  reasons: Record<string, string>
}

/** PUT 的回执（receipt + 回读值）。 */
export interface VolumeWriteResult extends VolumeSnapshot {
  /** 真正下发成功的控制 op。 */
  op: 'master_volume' | 'mute' | string
  /** 是否因为值已相同而没有排队。 */
  idempotent: boolean | null
  /** db 这次是否写进了 model.json（null = mute 请求不涉及持久化）。 */
  persisted: boolean | null
  /** 没能持久化的具体原因（persisted=false 时非空）。 */
  persistReason: string | null
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function numOrNull(value: unknown): number | null {
  return typeof value === 'number' && Number.isFinite(value) ? value : null
}

function boolOrNull(value: unknown): boolean | null {
  return typeof value === 'boolean' ? value : null
}

function strOrNull(value: unknown): string | null {
  return typeof value === 'string' && value.trim().length > 0 ? value : null
}

function reasonsOf(value: unknown): Record<string, string> {
  const out: Record<string, string> = {}
  if (isRecord(value)) {
    for (const [key, entry] of Object.entries(value)) {
      const text = strOrNull(entry)
      if (text !== null) out[key] = text
    }
  }
  return out
}

function invalidResponse(detail: string): ApiError {
  return new ApiError({
    status: 0,
    code: 'invalid_response',
    message: 'GET /api/volume response is not usable: ' + detail
  })
}

function parseSnapshot(raw: unknown): VolumeSnapshot {
  if (!isRecord(raw)) throw invalidResponse('not a JSON object')
  if (raw.ok !== true) throw invalidResponse('ok is not true')
  return {
    db: numOrNull(raw.db),
    muted: boolOrNull(raw.muted),
    appliedBlock: numOrNull(raw.applied_block),
    available: raw.available === true,
    reason: strOrNull(raw.reason),
    source: strOrNull(raw.source),
    persistedDb: numOrNull(raw.persisted_db),
    reasons: reasonsOf(raw.reasons)
  }
}

function parseWriteResult(raw: unknown): VolumeWriteResult {
  const snapshot = parseSnapshot(raw)
  const body = raw as Record<string, unknown>
  return {
    ...snapshot,
    op: strOrNull(body.op) ?? 'unknown',
    idempotent: boolOrNull(body.idempotent),
    persisted: boolOrNull(body.persisted),
    persistReason: strOrNull(body.persist_reason)
  }
}

/** 读当前总音量（不可读时 db=null + reason，不抛错）。 */
export async function fetchVolume(client: ApiClient = new ApiClient()): Promise<VolumeSnapshot> {
  const raw = await client.request<unknown>('GET', VOLUME_PATH, { timeoutMs: 10000 })
  return parseSnapshot(raw)
}

/** 设置软件总音量（dB；daemon 会拒绝 [−60, 0] 之外的值）。 */
export async function putVolumeDb(
  db: number,
  client: ApiClient = new ApiClient()
): Promise<VolumeWriteResult> {
  const raw = await client.request<unknown>('PUT', VOLUME_PATH, { body: { db }, timeoutMs: 10000 })
  return parseWriteResult(raw)
}

/** 设置静音开关（= 既有 program_mute，不另造状态）。 */
export async function putVolumeMuted(
  muted: boolean,
  client: ApiClient = new ApiClient()
): Promise<VolumeWriteResult> {
  const raw = await client.request<unknown>('PUT', VOLUME_PATH, { body: { muted }, timeoutMs: 10000 })
  return parseWriteResult(raw)
}

/** 展示用的 dB 文本：0 → "0.0 dB"，−6 → "−6.0 dB"（真减号 U+2212，不用连字符）。 */
export function formatDb(db: number): string {
  if (!Number.isFinite(db)) return '—'
  const rounded = Math.abs(db) < 0.05 ? 0 : db
  const text = Math.abs(rounded).toFixed(1)
  return (rounded < 0 ? '\u2212' + text : text) + ' dB'
}

/** 是否等于静音下限（−60 dB 及以下视作静音）。 */
export function isSilentDb(db: number): boolean {
  return Number.isFinite(db) && db <= VOLUME_DB_MIN
}