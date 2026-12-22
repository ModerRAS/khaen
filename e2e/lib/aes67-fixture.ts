/**
 * AES67 页的**真实形态**夹具。
 *
 * 为什么必须 route 拦截：本地 E2E 栈里没有 rt-host 状态文件，/api/aes67/input-buffers 恒
 * "不可用、0 路流"，于是 AES67 页只剩空状态——用户看到的那些长英文原因、多列挤压、一字一行
 * **从来没被渲染过**，所以"测过"也发现不了。这里按真机状态文件的形状造数据：
 * - >= 2 路流：一路完整（含 6 条调整记录），一路大量 null 字段 + 长英文原因；
 * - 超长流名（一个不含空格的超长 token，逼出换行）；
 * - adjustments 记录、缺失字段、页面级 reasons 都带后端原文。
 *
 * 只读：这些是只读 GET 的响应，不碰任何写接口。
 */
import type { Page } from '@playwright/test'

/** 一段真实出现过的长英文原因（用户截图里被铺到正文的就是它）。 */
export const LONG_ALIGNMENT_REASON =
  'cross-stream alignment needs per-stream SDP ts-refclk/mediaclk plus a locked PTP clock; the runtime input table carries neither (PTP is NOT_WIRED in this build), so no group is invented'

/** 缺失字段原因（同样是后端原文）。 */
export const MISSING_MODE_REASON =
  'the rt-host status file (khaen-rt-status/v1) does not report this stream mode: the running rt-host predates the T311/T311b per-stream buffer snapshot, so mode is null instead of being inferred from the settings file'

export const MISSING_TARGET_REASON =
  'the rt-host status file (khaen-rt-status/v1) does not report target_ms for this stream, so the value is null instead of being derived from latency_frames'

export const MISSING_PROBE_REASON =
  'no probe window yet: the arrival probe only reports after the first statistics flush'

export const MISSING_ADJUSTMENTS_REASON =
  'the snapshot keeps the most recent <=16 adjustment records and can drop one while it is being overwritten; with adjustments_count > 0 and no records in this snapshot the list cannot be reconstructed, so it is null instead of being synthesized'

/** 一条自适应调整记录（字段形状与 rt-host 快照一致）。 */
export interface AdjustmentFixture {
  before_frames: number | null
  after_frames: number | null
  reason: string | null
  at_ns: number | null
  cause: string | null
  cause_reason: string | null
  deficit_frames: number | null
  deficit_frames_reason: string | null
  floor_frames: number | null
  floor_frames_reason: string | null
}

const BASE_NS = 1_000_000_000

/** 6 条调整记录：增大 3 次、回收 2 次、启动 1 次（全部带 cause/deficit/floor）。 */
export function adjustments(): AdjustmentFixture[] {
  const rows: AdjustmentFixture[] = [
    { before: 192, after: 240, reason: 'startup', cause: 'startup', deficit: 0, floor: 240 },
    { before: 240, after: 288, reason: 'raise', cause: 'underrun_raise', deficit: 48, floor: 288 },
    { before: 288, after: 336, reason: 'raise', cause: 'deficit_raise', deficit: 96, floor: 336 },
    { before: 336, after: 384, reason: 'raise', cause: 'underrun_raise', deficit: 120, floor: 384 },
    { before: 384, after: 360, reason: 'lower', cause: 'drain_after_stable', deficit: 0, floor: 384 },
    { before: 360, after: 336, reason: 'lower', cause: 'drain_after_stable', deficit: 0, floor: 384 }
  ]
  return rows.map((row, index) => ({
    before_frames: row.before,
    after_frames: row.after,
    reason: row.reason,
    at_ns: BASE_NS + index * 30_000_000_000,
    cause: row.cause,
    cause_reason: null,
    deficit_frames: row.deficit,
    deficit_frames_reason: null,
    floor_frames: row.floor,
    floor_frames_reason: null
  }))
}

/** GET /api/aes67/input 的夹具（两路流；第二路是超长流名）。 */
export function inputFixture(): Record<string, unknown> {
  return {
    schema: 'khaen-aes67-input/v1',
    available: true,
    path: '/var/lib/khaen/aes67-input.json',
    exists: true,
    config: {
      schema: 'khaen-aes67-input/v1',
      streams: [
        {
          group: '239.69.16.150',
          port: 5004,
          payload_type: 98,
          channels: 6,
          jitter_frames: null,
          mode: 'adaptive',
          latency_ms: null,
          name: 'NSP-FLP01 flow0 (5.1.2)'
        },
        {
          group: '239.69.16.151',
          port: 5004,
          payload_type: 98,
          channels: 2,
          jitter_frames: null,
          mode: 'fixed',
          latency_ms: 8,
          name: 'NSP-FLP01-flow3-auxiliary-return-primary-stage-receiver-with-an-extremely-long-name'
        },
        {
          group: '239.69.16.153',
          port: 5004,
          payload_type: 98,
          channels: 2,
          jitter_frames: null,
          mode: null,
          latency_ms: null,
          name: 'flow3'
        }
      ]
    },
    sha256: 'a'.repeat(64),
    validation: { ok: true, errors: [] },
    apply: {
      allowed: false,
      reason: 'KHAEN_ALLOW_RESTART is not set: saving writes the settings file, but restarting khaen-rt-host is not permitted',
      target: 'khaen-rt-host'
    },
    reason: null,
    slot_source: 'auto',
    input_streams: [{ slots: [0, 1, 2, 3, 4, 5] }, { slots: [6, 7] }, { slots: [8, 9] }]
  }
}

/** GET /api/aes67/input-buffers 的夹具（一路完整 + 一路大面积缺失）。 */
export function buffersFixture(): Record<string, unknown> {
  return {
    schema: 'khaen-aes67-input-buffers/v1',
    available: true,
    source: 'file',
    path: '/var/lib/khaen/rt-host-status.json',
    status_at: '2026-12-13T02:55:00Z',
    status_age_ms: 776,
    stale_after_ms: 30000,
    input_mode: 'aes67',
    reason: null,
    streams_reason: null,
    reasons: {},
    streams: [
      {
        stream_id: '239.69.16.150:5004',
        stream_id_reason: null,
        mode: 'adaptive',
        mode_reason: null,
        mode_source: 'config',
        mode_source_reason: null,
        target_ms: 7,
        target_ms_reason: null,
        latency_frames: 336,
        latency_frames_reason: null,
        starting: false,
        starting_reason: null,
        probe: { min_ms: -0.44, max_ms: 1.12, samples: 92134 },
        probe_reason: null,
        alignment: null,
        alignment_reason: LONG_ALIGNMENT_REASON,
        adjustments: adjustments(),
        adjustments_reason: null,
        adjustments_count: 6,
        counters: {
          underruns: 2,
          underruns_reason: null,
          underruns_after_decrease: 0,
          underruns_after_decrease_reason: null,
          not_due: null,
          not_due_reason: 'no not-due status on this path',
          skips: null,
          skips_reason: 'no skipped setpoint on this path'
        },
        counters_reason: null,
        reasons: {
          alignment: LONG_ALIGNMENT_REASON,
          'counters.not_due': 'no not-due status on this path',
          'counters.skips': 'no skipped setpoint on this path'
        }
      },
      {
        stream_id: '239.69.16.151:5004',
        stream_id_reason: null,
        mode: null,
        mode_reason: MISSING_MODE_REASON,
        mode_source: null,
        mode_source_reason: null,
        target_ms: null,
        target_ms_reason: MISSING_TARGET_REASON,
        latency_frames: null,
        latency_frames_reason: MISSING_TARGET_REASON,
        starting: null,
        starting_reason: MISSING_MODE_REASON,
        probe: null,
        probe_reason: MISSING_PROBE_REASON,
        alignment: null,
        alignment_reason: LONG_ALIGNMENT_REASON,
        adjustments: null,
        adjustments_reason: MISSING_ADJUSTMENTS_REASON,
        adjustments_count: 3,
        counters: {
          underruns: null,
          underruns_reason: MISSING_MODE_REASON,
          underruns_after_decrease: null,
          underruns_after_decrease_reason: MISSING_MODE_REASON,
          not_due: null,
          not_due_reason: 'no not-due status on this path',
          skips: null,
          skips_reason: 'no skipped setpoint on this path'
        },
        counters_reason: null,
        reasons: {
          mode: MISSING_MODE_REASON,
          target_ms: MISSING_TARGET_REASON,
          latency_frames: MISSING_TARGET_REASON,
          probe: MISSING_PROBE_REASON,
          adjustments: MISSING_ADJUSTMENTS_REASON,
          'counters.underruns': MISSING_MODE_REASON
        }
      }
    ]
  }
}

/** 把 AES67 的三个只读接口都接上夹具（input / input-buffers / sap）。 */
export async function installAes67Fixture(page: Page): Promise<void> {
  await page.route('**/api/aes67/input-buffers', async (route) => {
    await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(buffersFixture()) })
  })
  await page.route('**/api/aes67/input', async (route) => {
    if (route.request().method() !== 'GET') {
      await route.continue()
      return
    }
    await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(inputFixture()) })
  })
  await page.route('**/api/aes67/sap', async (route) => {
    await route.fulfill({
      status: 200,
      contentType: 'application/json',
      body: JSON.stringify({
        schema: 'khaen-aes67-sap/v1',
        available: false,
        reason: 'SAP listener is not available in this stack: no multicast socket was opened',
        sessions: [],
        counters: null
      })
    })
  })
}
