import { test } from 'node:test'
import assert from 'node:assert/strict'
import {
  AES67_INPUT_BUFFERS_SCHEMA,
  AES67_INPUT_SCHEMA,
  createAes67Api,
  type Aes67InputBuffer,
  type Aes67InputBuffersSnapshot,
  type Aes67InputSettings
} from '../src/api/aes67.ts'
import {
  BUFFER_LATENCY_MAX_MS,
  BUFFER_LATENCY_MIN_MS,
  applyBufferEdit,
  bufferRow,
  bufferRows,
  bufferSectionState,
  changedEdit,
  editDirty,
  latencyValid,
  saveErrorInfo,
  streamSampleRate,
  type BufferCell
} from '../src/components/aes67/bufferState.ts'
import { ApiError } from '../src/api/client.ts'
import type { ApiClient } from '../src/api/client.ts'

/** 一路完整的实时缓冲（默认全有值；测试按需覆盖成 null 看渲染）。 */
function liveStream(overrides: Partial<Aes67InputBuffer> = {}): Aes67InputBuffer {
  const base: Aes67InputBuffer = {
    stream_id: '239.69.16.150:5004',
    stream_id_reason: null,
    mode: 'adaptive',
    mode_reason: null,
    mode_source: 'config',
    mode_source_reason: null,
    target_ms: 4,
    target_ms_reason: null,
    latency_frames: 192,
    latency_frames_reason: null,
    starting: false,
    starting_reason: null,
    probe: { min_ms: -0.44, max_ms: 1.12, samples: 92134 },
    probe_reason: null,
    alignment: null,
    alignment_reason: 'PTP is NOT_WIRED in this build',
    adjustments: [],
    adjustments_reason: null,
    adjustments_count: 0,
    adjustments_count_reason: null,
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
    reasons: {}
  }
  return { ...base, ...overrides }
}

function snapshotOf(streams: Aes67InputBuffer[], overrides: Partial<Aes67InputBuffersSnapshot> = {}): Aes67InputBuffersSnapshot {
  const base: Aes67InputBuffersSnapshot = {
    schema: AES67_INPUT_BUFFERS_SCHEMA,
    available: true,
    source: 'rt-host status file',
    path: '/var/lib/khaen/rt-host-status.json',
    status_at: '2026-12-12T02:38:14Z',
    status_age_ms: 4100,
    stale_after_ms: 30000,
    input_mode: 'aes67',
    reason: null,
    streams_reason: null,
    streams,
    reasons: {}
  }
  return { ...base, ...overrides }
}

function settingsOf(modes: Array<'fixed' | 'adaptive' | undefined> = ['fixed']): Aes67InputSettings {
  return {
    schema: AES67_INPUT_SCHEMA,
    streams: modes.map((mode, index) => ({
      group: '239.69.16.15' + String(index),
      port: 5004,
      payload_type: 96,
      channels: 2,
      map: [index * 2, index * 2 + 1],
      jitter_frames: null,
      mode: mode ?? null,
      latency_ms: null,
      name: null
    }))
  }
}

function streamSettings(mode: 'fixed' | 'adaptive' | undefined = 'fixed'): ReturnType<typeof settingsOf>['streams'][number] {
  return settingsOf([mode]).streams[0]
}

function cellKind(cell: BufferCell): string {
  return cell.kind
}

/* ------------------------------------------------------------- null + 原因 */

test('bufferSectionState keeps unavailable and empty apart, with the backend reason', () => {
  assert.deepEqual(bufferSectionState(null), { kind: 'unavailable', reason: null })

  const stale = snapshotOf([], { available: false, reason: 'rt-host status file ... is stale: status_age_ms=31000 > 30000' })
  const staleState = bufferSectionState(stale)
  assert.equal(staleState.kind, 'unavailable')
  assert.match(String(staleState.reason), /stale/)

  const empty = snapshotOf([], { streams_reason: 'input_mode=alsa_capture: no AES67 input stream' })
  const emptyState = bufferSectionState(empty)
  assert.equal(emptyState.kind, 'empty')
  assert.match(String(emptyState.reason), /alsa_capture/)

  assert.deepEqual(bufferSectionState(snapshotOf([liveStream()])), { kind: 'ok' })
})

test('a stream without probe/probe counters renders missing cells with the exact reason (never zero)', () => {
  const stream = liveStream({
    mode: null,
    mode_reason: 'input_buffers[0].mode is null in the rt-host status file, so it is null instead of being invented',
    probe: null,
    probe_reason: 'no probe window yet: the arrival-deviation probe has no samples',
    target_ms: null,
    target_ms_reason: 'input_buffers[0].target_ms is missing',
    latency_frames: null,
    latency_frames_reason: 'input_buffers[0].latency_frames is missing',
    counters: {
      underruns: null,
      underruns_reason: 'input_buffers[0].counters.underruns is missing',
      underruns_after_decrease: null,
      underruns_after_decrease_reason: 'no adaptive snapshot',
      not_due: null,
      not_due_reason: 'no not-due status on this path',
      skips: null,
      skips_reason: 'no skipped setpoint on this path'
    }
  })
  const row = bufferRow(stream, streamSettings('adaptive'), { index: 0, settingsIndex: 0, liveIndex: 0 })

  assert.equal(cellKind(row.modeCell), 'missing')
  assert.match(String(row.modeCell.kind === 'missing' ? row.modeCell.reason : ''), /mode is null/)
  assert.equal(cellKind(row.targetCell), 'missing')
  assert.equal(cellKind(row.framesCell), 'missing')
  assert.equal(cellKind(row.probeCell), 'missing')
  assert.match(String(row.probeCell.kind === 'missing' ? row.probeCell.reason : ''), /no probe window yet/)
  assert.equal(cellKind(row.underrunsCell), 'missing')
  assert.match(String(row.underrunsCell.kind === 'missing' ? row.underrunsCell.reason : ''), /underruns is missing/)
  assert.equal(cellKind(row.underrunsAfterDecreaseCell), 'missing')
  // 有值的字段照常显示，不被相邻的缺失影响。
  // starting=false -> 已开始调节（不是预热中）
  assert.deepEqual(row.startingCell, { kind: 'key', key: 'aes67Page.' + 'bufferStarted' })
  assert.equal(row.alignmentCell.kind, 'missing')
  assert.match(String(row.alignmentCell.kind === 'missing' ? row.alignmentCell.reason : ''), /PTP is NOT_WIRED/)
})

test('a configured stream without live data still renders rows (settings-only) and says why', () => {
  const settings = settingsOf(['fixed', 'adaptive'])
  const rows = bufferRows(snapshotOf([], { available: false, reason: 'status file is stale' }), settings)
  assert.equal(rows.length, 2)
  assert.equal(rows[0].live, null)
  assert.equal(rows[0].settingsIndex, 0)
  assert.equal(rows[1].configuredMode, 'adaptive')
  assert.equal(rows[1].modeExplicit, true, '设置文件写了 mode ⇒ 不是缺省值')
  for (const row of rows) {
    assert.equal(cellKind(row.probeCell), 'missing')
    assert.equal(row.pendingRestart, false)
  }
})

test('a stream without an explicit mode is adaptive by default (and says so)', () => {
  // 设置文件里没写 mode：生效模式是缺省 adaptive，且必须标"非显式"（界面要说明默认值）。
  const settings = settingsOf([undefined])
  const rows = bufferRows(
    snapshotOf([liveStream({ mode: 'adaptive', mode_source: 'default' })]),
    settings
  )
  assert.equal(rows[0].configuredMode, 'adaptive', '缺省模式是 adaptive，不是 fixed')
  assert.equal(rows[0].modeExplicit, false, '没写 mode ⇒ 界面必须说明这是默认值')
  // 实时快照的 mode_source=default 含义与上面一致（跑的是缺省值）。
  assert.equal(rows[0].live?.mode_source, 'default')
  assert.equal(rows[0].pendingRestart, false)

  // 实时还是 fixed、保存的是缺省 adaptive：说明 rt-host 没重读设置文件 → 等重启。
  const stale = bufferRows(snapshotOf([liveStream({ mode: 'fixed', mode_source: 'config' })]), settings)
  assert.equal(stale[0].pendingRestart, true)

  // 切换控件保持可用：改 fixed 是真改动（会写出显式 mode），改回 adaptive 则不是。
  assert.deepEqual(changedEdit(settings, 0, { mode: 'fixed', latencyMs: null }), { mode: 'fixed' })
  assert.equal(editDirty(settings, 0, { mode: 'fixed' }), true)
  assert.equal(editDirty(settings, 0, { mode: 'adaptive' }), false)
  assert.equal(changedEdit(settings, 0, { mode: 'adaptive', latencyMs: null }), null)
})

/* --------------------------------------------------------------- 调整记录 */

test('adjustment rows carry reason, before/after frames + ms, cause, deficit/floor and monotonic time', () => {
  const stream = liveStream({
    adjustments_count: 3,
    adjustments: [
      {
        before_frames: 192,
        after_frames: 288,
        reason: 'raise',
        at_ns: 3_000_000_000,
        // 旧 rt-host 没落这三列：null + 后端原因原文，UI 原样显示。
        cause: null,
        cause_reason: 'the running rt-host predates the adjustment-record fields',
        deficit_frames: null,
        deficit_frames_reason: 'the running rt-host predates the adjustment-record fields',
        floor_frames: null,
        floor_frames_reason: 'the running rt-host predates the adjustment-record fields'
      },
      {
        before_frames: 288,
        after_frames: 384,
        reason: 'lower',
        at_ns: 8_000_000_000,
        cause: 'underrun_raise',
        cause_reason: null,
        deficit_frames: 384,
        deficit_frames_reason: null,
        floor_frames: 320,
        floor_frames_reason: null
      },
      {
        before_frames: 384,
        after_frames: 320,
        reason: 'weird-reason',
        at_ns: 10_500_000_000,
        cause: 'weird-cause',
        cause_reason: null,
        deficit_frames: null,
        deficit_frames_reason: null,
        floor_frames: null,
        floor_frames_reason: null
      }
    ]
  })
  // 192 帧 / 4 ms = 48000 Hz：毫秒由这一路自己的真值反解，不假定采样率。
  assert.equal(streamSampleRate(stream), 48000)
  const row = bufferRow(stream, streamSettings('adaptive'), { index: 0, settingsIndex: 0, liveIndex: 0 })
  assert.equal(row.adjustments.length, 3)
  assert.deepEqual(row.adjustmentsCountCell, { kind: 'value', text: '3' })

  const newestFirst = row.adjustments[2]
  assert.deepEqual(newestFirst.delta, { kind: 'value', text: '384 -> 320 frames (8.00 -> 6.67 ms)' })
  assert.equal(newestFirst.reasonKey, 'aes67Page.bufferAdjustReasonUnknown')
  assert.equal(newestFirst.reasonRaw, 'weird-reason')
  assert.deepEqual(newestFirst.at, { kind: 'key', key: 'aes67Page.' + 'bufferAdjustNewest' })
  // 未知的 cause 原样显示（不编文案、不吞掉）
  assert.deepEqual(newestFirst.cause, { kind: 'value', text: 'weird-cause' })

  const first = row.adjustments[0]
  assert.equal(first.reasonKey, 'aes67Page.bufferAdjustReasonRaise')
  assert.deepEqual(first.delta, { kind: 'value', text: '192 -> 288 frames (4.00 -> 6.00 ms)' })
  assert.equal(first.beforeMs, 4)
  assert.equal(first.afterMs, 6)
  // 旧 rt-host 没落 cause：显示"无数据"+ 后端原因（不从 reason 反推）
  assert.equal(first.cause.kind, 'missing')
  assert.match(String(first.cause.kind === 'missing' ? first.cause.reason : ''), /predates the adjustment-record fields/)
  // 单调钟只能给相对间隔：-7.50 s = 距最新一条
  assert.deepEqual(first.at, { kind: 'value', text: '-7.50 s' })

  // 已知 cause 走 i18n key
  assert.deepEqual(row.adjustments[1].cause, {
    kind: 'key',
    key: 'aes67Page.' + 'bufferCauseUnderrunRaise'
  })

  // deficit/floor 是后端真值 -> 帧 + 毫秒（采样率由这一路 192 帧 / 4 ms 反解）。
  assert.deepEqual(row.adjustments[1].deficit, { kind: 'value', text: '384 frames (8.00 ms)' })
  assert.deepEqual(row.adjustments[1].floor, { kind: 'value', text: '320 frames (6.67 ms)' })
  // 上游没有这两列：missing + 后端原因（绝不填 0）。
  assert.equal(row.adjustments[0].deficit.kind, 'missing')
  assert.match(
    String(row.adjustments[0].deficit.kind === 'missing' ? row.adjustments[0].deficit.reason : ''),
    /predates the adjustment-record fields/
  )
  assert.equal(row.adjustments[0].floor.kind, 'missing')
  assert.match(
    String(row.adjustments[0].floor.kind === 'missing' ? row.adjustments[0].floor.reason : ''),
    /predates the adjustment-record fields/
  )
  // 没有原因的 null 就是 missing + reason=null（UI 显示「无数据」，不编原因）。
  assert.deepEqual(row.adjustments[2].deficit, { kind: 'missing', reason: null })
  assert.deepEqual(row.adjustments[2].floor, { kind: 'missing', reason: null })
})

test('deficit/floor keep the real zero and never guess a sample rate', () => {
  const zerosAndMissing = liveStream({
    adjustments_count: 2,
    adjustments: [
      {
        before_frames: 192,
        after_frames: 448,
        reason: 'raise',
        at_ns: 3_000_000_000,
        cause: 'underrun_raise',
        cause_reason: null,
        deficit_frames: 384,
        deficit_frames_reason: null,
        // floor=0 是「还没有欠载证据」这个事实，不是缺失。
        floor_frames: 0,
        floor_frames_reason: null
      },
      {
        before_frames: 448,
        after_frames: 512,
        reason: 'raise',
        at_ns: 9_000_000_000,
        cause: 'deficit_raise',
        cause_reason: null,
        deficit_frames: null,
        deficit_frames_reason: 'the running rt-host predates the adjustment-record fields',
        floor_frames: null,
        floor_frames_reason: 'the running rt-host predates the adjustment-record fields'
      }
    ]
  })
  const row = bufferRow(zerosAndMissing, streamSettings('adaptive'), {
    index: 0,
    settingsIndex: 0,
    liveIndex: 0
  })
  assert.deepEqual(row.adjustments[0].deficit, { kind: 'value', text: '384 frames (8.00 ms)' })
  assert.deepEqual(row.adjustments[0].floor, { kind: 'value', text: '0 frames (0.00 ms)' })
  assert.equal(row.adjustments[1].deficit.kind, 'missing')
  assert.match(
    String(row.adjustments[1].deficit.kind === 'missing' ? row.adjustments[1].deficit.reason : ''),
    /predates the adjustment-record fields/
  )
  assert.equal(row.adjustments[1].floor.kind, 'missing')

  // 采样率未知（latency_frames / target_ms 都拿不到）：只显示帧，不假定 48 kHz。
  const noRate = liveStream({
    latency_frames: null,
    latency_frames_reason: 'input_buffers[0].latency_frames is missing',
    target_ms: null,
    target_ms_reason: 'input_buffers[0].target_ms is missing',
    adjustments_count: 1,
    adjustments: [
      {
        before_frames: 192,
        after_frames: 448,
        reason: 'raise',
        at_ns: 3_000_000_000,
        cause: 'underrun_raise',
        cause_reason: null,
        deficit_frames: 384,
        deficit_frames_reason: null,
        floor_frames: 448,
        floor_frames_reason: null
      }
    ]
  })
  assert.equal(streamSampleRate(noRate), null)
  const noRateRow = bufferRow(noRate, streamSettings('adaptive'), {
    index: 0,
    settingsIndex: 0,
    liveIndex: 0
  })
  assert.deepEqual(noRateRow.adjustments[0].deficit, { kind: 'value', text: '384 frames' })
  assert.deepEqual(noRateRow.adjustments[0].floor, { kind: 'value', text: '448 frames' })
  assert.deepEqual(noRateRow.adjustments[0].delta, { kind: 'value', text: '192 -> 448 frames' })
})

/* ------------------------------------------------------------ mode 切换 */

test('applyBufferEdit only touches the edited stream and keeps the rest byte-identical', () => {
  const settings = settingsOf(['fixed', 'fixed'])
  const next = applyBufferEdit(settings, 0, { mode: 'adaptive', latencyMs: 8 })
  assert.equal(next.streams[0].mode, 'adaptive')
  assert.equal(next.streams[0].latency_ms, 8)
  // 没编辑的流（含 map）原样保留，对不上就是悄悄改了别的设置
  assert.deepEqual(next.streams[1], settings.streams[1])
  assert.deepEqual(next.streams[0].map, settings.streams[0].map)
  assert.notEqual(next.streams[0], settings.streams[0], '必须返回新对象，不能改 snapshot')
  assert.equal(editDirty(settings, 0, { mode: 'adaptive' }), true)
  assert.equal(editDirty(settings, 0, { mode: 'fixed' }), false)
  assert.equal(editDirty(settings, 1, { latencyMs: 8 }), true)

  // 缺省（没写 mode）的流：生效模式就是 adaptive，所以"草稿 adaptive"不是改动；
  // 只有真的切到 fixed 才算（缺省从 fixed 改成 adaptive）。
  const defaulted = settingsOf([undefined])
  assert.equal(editDirty(defaulted, 0, { mode: 'adaptive' }), false)
  assert.equal(editDirty(defaulted, 0, { mode: 'fixed' }), true)

  // 清空 latency_ms = 交回 jitter_frames/默认
  const cleared = applyBufferEdit(next, 0, { latencyMs: null })
  assert.equal(cleared.streams[0].latency_ms, null)
  assert.equal(cleared.streams[0].mode, 'adaptive')
})

test('changedEdit sends only the fields the user actually changed', () => {
  const settings = settingsOf(['fixed', undefined])
  // 显式 fixed 的流没动：不产生编辑。
  assert.equal(changedEdit(settings, 0, { mode: 'fixed', latencyMs: null }), null)
  // 没写 mode 的流生效模式是缺省 adaptive：草稿 adaptive 不产生编辑（否则会把
  // default 悄悄写成显式 adaptive，让 mode_source 变成 config）；切到 fixed 才是改动。
  assert.equal(changedEdit(settings, 1, { mode: 'adaptive', latencyMs: null }), null)
  assert.deepEqual(changedEdit(settings, 1, { mode: 'fixed', latencyMs: null }), { mode: 'fixed' })
  // 只改模式：不再捎带 latency_ms
  assert.deepEqual(changedEdit(settings, 0, { mode: 'adaptive', latencyMs: null }), { mode: 'adaptive' })
  // 只改延迟：不再捎带 mode
  assert.deepEqual(changedEdit(settings, 0, { mode: 'fixed', latencyMs: 8 }), { latencyMs: 8 })
  // 两者都改
  assert.deepEqual(changedEdit(settings, 0, { mode: 'adaptive', latencyMs: 8 }), {
    mode: 'adaptive',
    latencyMs: 8
  })
  assert.equal(changedEdit(null, 0, { mode: 'adaptive', latencyMs: 8 }), null)
})

test('latencyValid enforces the host range 1..=50 ms (no silent clamp in the UI)', () => {
  assert.equal(latencyValid(null), true)
  assert.equal(latencyValid(BUFFER_LATENCY_MIN_MS), true)
  assert.equal(latencyValid(BUFFER_LATENCY_MAX_MS), true)
  assert.equal(latencyValid(BUFFER_LATENCY_MIN_MS - 0.5), false)
  assert.equal(latencyValid(BUFFER_LATENCY_MAX_MS + 0.5), false)
  assert.equal(latencyValid(Number.NaN), false)
})

test('the mode toggle puts the whole config with mode + latency_ms into PUT /api/aes67/input', async () => {
  const calls: Array<{ path: string; body: unknown }> = []
  const client = {
    get: async () => {
      throw new Error('not used')
    },
    put: async (path: string, body: unknown) => {
      calls.push({ path, body })
      return {
        schema: AES67_INPUT_SCHEMA,
        ok: true,
        saved: true,
        changed: true,
        requested_apply: false,
        applied: false,
        path: '/var/lib/khaen/aes67-input.json',
        sha256: 'a'.repeat(64),
        config: settings,
        validation: { ok: true, errors: [] },
        restart: null,
        reason: 'apply=false: settings saved; restart rt-host to load them',
        slot_source: null,
        input_streams: [],
        buffers: {
          schema: 'khaen-aes67-input-buffer-settings/v1',
          applies_at: 'rt-host restart',
          restart_required: true,
          reason: 'the buffer mode (fixed|adaptive) and latency_ms are read when rt-host builds its AES67 input bus at startup',
          streams: [
            {
              index: 0,
              group: '239.69.16.150',
              port: 5004,
              name: null,
              mode: 'adaptive',
              mode_source: 'config',
              latency_ms: 8,
              jitter_frames: null,
              changed: { mode: true, latency_ms: true }
            }
          ]
        }
      }
    }
  } as unknown as ApiClient

  const settings = settingsOf(['fixed', 'fixed'])
  const api = createAes67Api(client)
  const patched = applyBufferEdit(settings, 0, { mode: 'adaptive', latencyMs: 8 })
  const receipt = await api.putInput(patched, false)

  assert.equal(calls.length, 1)
  assert.equal(calls[0].path, '/api/aes67/input')
  const body = calls[0].body as {
    config: Aes67InputSettings
    apply: boolean
  }
  assert.equal(body.apply, false, '缓冲设置不重启数据面：apply 必须是 false')
  assert.equal(body.config.streams[0].mode, 'adaptive')
  assert.equal(body.config.streams[0].latency_ms, 8)
  assert.deepEqual(body.config.streams[0].map, [0, 1], '编辑不能丢 map')
  assert.equal(body.config.streams[1].mode, 'fixed', '没编辑的流保持原设置')
  assert.equal(body.config.streams[1].latency_ms, null)

  // 回执必须如实："已保存，等 rt-host 重启"，不是"已生效"
  assert.equal(receipt.applied, false)
  assert.equal(receipt.buffers?.restart_required, true)
  assert.equal(receipt.buffers?.applies_at, 'rt-host restart')
  assert.match(String(receipt.buffers?.reason), /startup/)
})

test('toggling a stream that runs on the default mode writes an explicit mode into PUT', async () => {
  const calls: Array<{ path: string; body: unknown }> = []
  const client = {
    get: async () => {
      throw new Error('not used')
    },
    put: async (path: string, body: unknown) => {
      calls.push({ path, body })
      return {
        schema: AES67_INPUT_SCHEMA,
        ok: true,
        saved: true,
        changed: true,
        requested_apply: false,
        applied: false,
        path: '/var/lib/khaen/aes67-input.json',
        sha256: 'b'.repeat(64),
        config: { schema: AES67_INPUT_SCHEMA, streams: [] },
        validation: { ok: true, errors: [] },
        restart: null,
        reason: 'apply=false: settings saved; restart rt-host to load them',
        slot_source: null,
        input_streams: [],
        buffers: null
      }
    }
  } as unknown as ApiClient

  // 两路都**没写 mode**（跑缺省 adaptive）：只把第一路切成显式 fixed。
  const settings = settingsOf([undefined, undefined])
  const edit = changedEdit(settings, 0, { mode: 'fixed', latencyMs: null })
  assert.deepEqual(edit, { mode: 'fixed' })
  const api = createAes67Api(client)
  const patched = applyBufferEdit(settings, 0, edit as { mode: 'fixed' })
  await api.putInput(patched, false)

  assert.equal(calls.length, 1)
  const body = calls[0].body as { config: Aes67InputSettings; apply: boolean }
  assert.equal(body.apply, false, '缓冲设置保存不重启数据面')
  assert.equal(body.config.streams[0].mode, 'fixed', '显式写下的回退必须真的进设置')
  assert.equal(
    body.config.streams[1].mode,
    null,
    '没动的流保持不写 mode（缺省 adaptive 不会被写成显式值）'
  )
})

/* ----------------------------------------------------------------- 错误态 */

test('saveErrorInfo keeps the stable daemon code and message', () => {
  const error = new ApiError({
    status: 400,
    code: 'bad_request',
    message: 'streams[0].mode must be "fixed" or "adaptive", got bogus',
    details: { field: 'config' }
  })
  assert.deepEqual(saveErrorInfo(error), {
    code: 'bad_request',
    message: 'streams[0].mode must be "fixed" or "adaptive", got bogus'
  })
  assert.deepEqual(saveErrorInfo(new Error('socket hang up')), {
    code: null,
    message: 'socket hang up'
  })
  assert.deepEqual(saveErrorInfo('weird'), { code: null, message: 'weird' })
})

test('getInputBuffers never swallows an API error and parses a degraded body as-is', async () => {
  const degraded = {
    schema: AES67_INPUT_BUFFERS_SCHEMA,
    available: false,
    source: 'rt-host status file',
    path: '/var/lib/khaen/rt-host-status.json',
    status_at: null,
    status_age_ms: null,
    stale_after_ms: 30000,
    input_mode: null,
    reason: 'rt-host status file /var/lib/khaen/rt-host-status.json is not available: No such file or directory',
    streams_reason: null,
    streams: [],
    reasons: { streams: 'rt-host status file ... is not available' }
  }
  const okClient = {
    get: async () => degraded,
    put: async () => {
      throw new Error('not used')
    }
  } as unknown as ApiClient
  const parsed = await createAes67Api(okClient).getInputBuffers()
  assert.equal(parsed.available, false)
  assert.match(String(parsed.reason), /not available/)
  assert.deepEqual(parsed.streams, [])

  const failing = new ApiError({ status: 503, code: 'host_link_unavailable', message: 'daemon is down' })
  const badClient = {
    get: async () => {
      throw failing
    },
    put: async () => {
      throw new Error('not used')
    }
  } as unknown as ApiClient
  await assert.rejects(
    () => createAes67Api(badClient).getInputBuffers(),
    (error: unknown) => {
      assert.ok(error instanceof ApiError)
      assert.equal(error.code, 'host_link_unavailable')
      return true
    }
  )
})
