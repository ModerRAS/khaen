/**
 * 第 1 步「目标声压 / 低音炮带限 / 逐通道电平 / 闭环进度」（T377）的测试。
 *
 * 背景（2026-12-14 真机实测）：同一条 -24 dBFS 扫频下各声道峰值声压是 前置 93 / 顶置 98–101 /
 * 低音炮 107.9 dB SPL —— 同一数字电平在声道之间差 13 dB 以上，用户要求峰值不得超过 80 dB SPL，
 * 且明确「不许预测声压，要从低电平闭环往上调」。daemon 侧已经实现（target_spl_db / levels /
 * bands / probe + report.json 的 level_search），本文件锁住网页这一侧的契约：
 *
 * 1. 一个字段都不填时请求与旧版**逐字一致**（既有 E2E 与旧 daemon 都还按这条走）；
 * 2. 填了目标声压才发 target_spl_db，且旧「电平（dBFS）」不再发（避免两个来源打架）；
 * 3. 低音炮带限只落在「sub 组通道 ∩ 本次通道」上，且固定 20–200 Hz；
 * 4. 逐通道电平只发填了值的通道；
 * 5. level_search 的每一轮实测渲染成人话（收敛 / 失败两种都锁）。
 */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { ApiError } from '../src/api/client.ts'
import {
  CALIB_V3_SUB_BAND_END_HZ,
  CALIB_V3_SUB_BAND_START_HZ,
  E_LEVEL_SEARCH_IMPOSSIBLE,
  E_LEVEL_SEARCH_NOT_CONVERGED,
  parseLevelSearch,
  parseMeasureReport,
  type CalibV3GroupsResponse,
  type CalibV3LevelSearch
} from '../src/api/calibV3.ts'
import {
  buildMeasureRequest,
  hasChannelLevel,
  levelFieldMode,
  levelRoundStatusText,
  levelSearchFailureKey,
  levelSearchView,
  parseChannelLevels,
  parseProbeText,
  parseTargetSplText,
  subBandEntries,
  subBandNoteKey,
  subGroupChannels,
  type TranslateFn
} from '../src/stores/calibV3.ts'
import zhMessages from '../src/i18n/messages/calibV3.zh-CN.ts'
import enMessages from '../src/i18n/messages/calibV3.en-US.ts'

/* --------------------------------------------------------------- i18n 辅助 */

type Messages = Record<string, unknown>

function lookup(messages: Messages, path: string): unknown {
  let node: unknown = messages
  for (const part of path.split('.')) {
    if (typeof node !== 'object' || node === null) return undefined
    node = (node as Record<string, unknown>)[part]
  }
  return node
}

/** 用真实的中文文案渲染（缺键直接报错：文案不许靠页面兜底）。 */
function makeT(messages: Messages): TranslateFn {
  return (key, params) => {
    const template = lookup(messages, key)
    if (typeof template !== 'string') throw new Error('missing i18n key: ' + key)
    if (params === undefined) return template
    return template.replace(/\{(\w+)\}/g, (match, name: string) => (name in params ? String(params[name]) : match))
  }
}

const t = makeT(zhMessages as Messages)
const tEn = makeT(enMessages as Messages)

/* ---------------------------------------------------------------- 组 fixture */

/** 后端派生组（sub 的通道来自后端，测试里故意放在 7，确认前端没写死）。 */
function groups(overrides: Partial<CalibV3GroupsResponse> = {}): CalibV3GroupsResponse {
  return {
    schema: 'khaen-calibration-groups/v1',
    layout: '7.1.4',
    source: 'audio_profile',
    groups: [
      { id: 'all', roles: ['L', 'R', 'C'], channels: [0, 1, 2, 3, 4, 5, 6, 7], inherits: null },
      { id: 'front', roles: ['L', 'R', 'C'], channels: [0, 1, 2], inherits: 'all' },
      { id: 'sub', roles: ['LFE'], channels: [7], inherits: 'all' }
    ],
    reasons: {},
    ...overrides
  }
}

/* ------------------------------------------------- 1. 默认请求逐字一致（回归） */

test('buildMeasureRequest: 新字段一个都不填时，请求与旧版逐字一致', () => {
  const minimal = buildMeasureRequest({ audible: true, project: '', channelsText: '', levelText: '', sampleRate: null })
  assert.deepEqual(minimal, { ok: true, request: { kind: 'single_point_measure', inputs: { audible: true } } })

  // 旧字段全填：键集必须还是旧那一套（没有 target_spl_db/levels/bands/probe）。
  const full = buildMeasureRequest({ audible: true, project: ' default ', channelsText: '0, 1', levelText: '-24', sampleRate: 48000 })
  assert.deepEqual(full, {
    ok: true,
    request: {
      kind: 'single_point_measure',
      inputs: { audible: true, project: 'default', channels: [0, 1], level_dbfs: -24, sample_rate_hz: 48000 }
    }
  })
  // 显式传空的新字段 = 同一条旧请求（T380 后页面上要显式**取消勾选**两个开关才回到这条路）。
  const explicitEmpty = buildMeasureRequest({
    audible: true,
    project: '',
    channelsText: '0,1',
    levelText: '',
    sampleRate: null,
    targetSplEnabled: false,
    targetSplText: '80',
    subBandEnabled: false,
    subChannels: [7],
    channelLevels: {},
    probeSecondsText: '',
    probeRepeatsText: ''
  })
  assert.deepEqual(explicitEmpty, { ok: true, request: { kind: 'single_point_measure', inputs: { audible: true, channels: [0, 1] } } })
})

/* ---------------------------------------------------------- 2. 目标声压闭环 */

test('目标声压：勾了才发 target_spl_db，旧电平字段不再发；越界/缺通道本地就拦', () => {
  const check = buildMeasureRequest({
    audible: true,
    project: '',
    channelsText: '0,1,7',
    levelText: '-24',
    sampleRate: null,
    targetSplEnabled: true,
    targetSplText: '80'
  })
  assert.deepEqual(check, {
    ok: true,
    request: { kind: 'single_point_measure', inputs: { audible: true, channels: [0, 1, 7], target_spl_db: 80 } }
  })
  if (!check.ok) return
  // 「电平（dBFS）」不能再出现：两个来源同时给会打架。
  assert.equal('level_dbfs' in check.request.inputs, false)
  // 页面据此把电平框禁用。
  assert.equal(levelFieldMode({ targetSplEnabled: true, channelLevels: {} }), 'target')
  assert.equal(levelFieldMode({ targetSplEnabled: false, channelLevels: {} }), 'manual')

  // 60..=95：55 / 96 / 非数字都拦住（daemon 会 400，前端先给人话）。
  for (const bad of ['55', '96', '', 'loud']) {
    assert.deepEqual(
      buildMeasureRequest({
        audible: true,
        project: '',
        channelsText: '0',
        levelText: '',
        sampleRate: null,
        targetSplEnabled: true,
        targetSplText: bad
      }),
      { ok: false, reasonKey: 'calibV3.step1.targetInvalid' },
      '目标声压 ' + JSON.stringify(bad)
    )
  }
  assert.equal(parseTargetSplText('95'), 95)
  assert.equal(parseTargetSplText('60'), 60)
  assert.equal(parseTargetSplText('80.5'), 80.5)

  // 闭环要按通道逐个配平：没有 channels 后端一定 400（E_MEASURE_CHANNEL）。
  assert.deepEqual(
    buildMeasureRequest({
      audible: true,
      project: '',
      channelsText: '',
      levelText: '',
      sampleRate: null,
      targetSplEnabled: true,
      targetSplText: '80'
    }),
    { ok: false, reasonKey: 'calibV3.step1.targetNeedsChannels' }
  )
})

/* --------------------------------------------------------- 3. 低音炮低频带限 */

test('低音炮带限：只落在 sub 组 ∩ 本次通道上，且固定 20–200 Hz', () => {
  const subChannels = subGroupChannels(groups())
  // 通道号来自后端派生组（fixture 里是 7），前端不写死。
  assert.deepEqual(subChannels, [7])
  assert.deepEqual(subBandEntries(subChannels, [0, 1, 7]), [
    { channel: 7, start_hz: CALIB_V3_SUB_BAND_START_HZ, end_hz: CALIB_V3_SUB_BAND_END_HZ }
  ])
  assert.deepEqual(subBandEntries(subChannels, [0, 1]), [])
  assert.deepEqual(subBandEntries([], [0, 1, 7]), [])
  // 组派生不出来 → 空数组（页面据此不发 bands，也不瞎猜通道）。
  assert.deepEqual(subGroupChannels(groups({ source: 'unavailable', groups: [] })), [])

  const withBand = buildMeasureRequest({
    audible: true,
    project: '',
    channelsText: '0,1,7',
    levelText: '',
    sampleRate: null,
    subBandEnabled: true,
    subChannels
  })
  assert.deepEqual(withBand, {
    ok: true,
    request: {
      kind: 'single_point_measure',
      inputs: { audible: true, channels: [0, 1, 7], bands: [{ channel: 7, start_hz: 20, end_hz: 200 }] }
    }
  })

  // 本次通道里没有低音炮 → 不发 bands（发出去会被 400 拒：bands ⊄ channels）。
  const noSub = buildMeasureRequest({
    audible: true,
    project: '',
    channelsText: '0,1',
    levelText: '',
    sampleRate: null,
    subBandEnabled: true,
    subChannels
  })
  assert.deepEqual(noSub, { ok: true, request: { kind: 'single_point_measure', inputs: { audible: true, channels: [0, 1] } } })

  // 勾了带限却没填通道 → 本地拦住并说清楚（不让它看起来生效）。
  assert.deepEqual(
    buildMeasureRequest({
      audible: true,
      project: '',
      channelsText: '',
      levelText: '',
      sampleRate: null,
      subBandEnabled: true,
      subChannels
    }),
    { ok: false, reasonKey: 'calibV3.step1.bandNeedsChannels' }
  )

  // 三种「勾了但没生效」的实话文案（页面直接渲染）。
  assert.deepEqual(subBandNoteKey({ enabled: false, subChannels, channelsText: '0,1,7' }), null)
  assert.equal(subBandNoteKey({ enabled: true, subChannels, channelsText: '0,1,7' })?.key, 'calibV3.step1.subBandActive')
  assert.equal(subBandNoteKey({ enabled: true, subChannels, channelsText: '0,1' })?.key, 'calibV3.step1.subBandNotMeasured')
  assert.equal(subBandNoteKey({ enabled: true, subChannels, channelsText: '' })?.key, 'calibV3.step1.subBandNeedsChannels')
  assert.equal(subBandNoteKey({ enabled: true, subChannels: [], channelsText: '0,1' })?.key, 'calibV3.step1.subBandNoGroups')
})

/* ------------------------------------------------------------ 4. 逐通道电平 */

test('逐通道电平：只发填了值的通道，且优先于目标声压（同 daemon 的「电平优先」）', () => {
  assert.equal(hasChannelLevel({ 0: ' ', 1: '' }), false)
  assert.equal(hasChannelLevel({ 0: '-40' }), true)
  assert.deepEqual(parseChannelLevels({ 0: '-40', 1: '', 2: '-35.5' }, [0, 1, 2]), {
    ok: true,
    levels: [
      { channel: 0, level_dbfs: -40 },
      { channel: 2, level_dbfs: -35.5 }
    ]
  })
  assert.deepEqual(parseChannelLevels({ 0: ' ', 1: '' }, [0, 1]), { ok: true, levels: undefined })

  const check = buildMeasureRequest({
    audible: true,
    project: '',
    channelsText: '0,1,2',
    levelText: '-24',
    sampleRate: null,
    targetSplEnabled: true,
    targetSplText: '80',
    channelLevels: { 0: '-40', 1: '', 2: '-35' }
  })
  assert.deepEqual(check, {
    ok: true,
    request: {
      kind: 'single_point_measure',
      inputs: {
        audible: true,
        channels: [0, 1, 2],
        levels: [
          { channel: 0, level_dbfs: -40 },
          { channel: 2, level_dbfs: -35 }
        ]
      }
    }
  })
  if (check.ok) {
    // 填了逐通道电平就不再闭环，也不再发旧的 level_dbfs。
    assert.equal('target_spl_db' in check.request.inputs, false)
    assert.equal('level_dbfs' in check.request.inputs, false)
  }
  assert.equal(levelFieldMode({ targetSplEnabled: true, channelLevels: { 0: '-40' } }), 'channelLevels')

  // 越界 / 通道不在本次测量里 / 没有通道：本地拦（后端分别是 E_LEVEL_SEARCH_INVALID 与 E_MEASURE_CHANNEL）。
  assert.deepEqual(parseChannelLevels({ 0: '5' }, [0]), { ok: false, reasonKey: 'calibV3.step1.levelInvalid', channel: 0 })
  assert.deepEqual(parseChannelLevels({ 9: '-40' }, [0, 1]), { ok: false, reasonKey: 'calibV3.step1.channelNotMeasured', channel: 9 })
  assert.deepEqual(parseChannelLevels({ 0: '-40' }, undefined), { ok: false, reasonKey: 'calibV3.step1.levelNeedsChannels', channel: null })
})

/* ------------------------------------------------------------ 5. 探针参数 */

test('探针：只在闭环里发，且只发填了的键（0.25–5 秒 / 1–8 遍）', () => {
  assert.deepEqual(parseProbeText('', ''), {})
  assert.deepEqual(parseProbeText('2', ''), { seconds: 2 })
  assert.deepEqual(parseProbeText('', '3'), { repeats: 3 })
  assert.deepEqual(parseProbeText('0.5', '2'), { seconds: 0.5, repeats: 2 })
  for (const bad of [['0.1', ''], ['9', ''], ['', '0'], ['', '9'], ['abc', '']]) {
    assert.equal(parseProbeText(bad[0], bad[1]), null, JSON.stringify(bad))
  }

  const closed = buildMeasureRequest({
    audible: true,
    project: '',
    channelsText: '0,1',
    levelText: '',
    sampleRate: null,
    targetSplEnabled: true,
    targetSplText: '80',
    probeSecondsText: '2',
    probeRepeatsText: '3'
  })
  assert.deepEqual(closed, {
    ok: true,
    request: {
      kind: 'single_point_measure',
      inputs: { audible: true, channels: [0, 1], target_spl_db: 80, probe: { seconds: 2, repeats: 3 } }
    }
  })

  // 没走闭环：探针根本不进请求（填了也不发，避免用户以为它影响正式测量）。
  const plain = buildMeasureRequest({
    audible: true,
    project: '',
    channelsText: '0,1',
    levelText: '-24',
    sampleRate: null,
    probeSecondsText: '2',
    probeRepeatsText: '3'
  })
  assert.deepEqual(plain, {
    ok: true,
    request: { kind: 'single_point_measure', inputs: { audible: true, channels: [0, 1], level_dbfs: -24 } }
  })

  // 非法探针只在闭环里报错（不出声的路径上不打扰用户）。
  assert.deepEqual(
    buildMeasureRequest({
      audible: true,
      project: '',
      channelsText: '0',
      levelText: '',
      sampleRate: null,
      targetSplEnabled: true,
      targetSplText: '80',
      probeSecondsText: '9'
    }),
    { ok: false, reasonKey: 'calibV3.step1.probeInvalid' }
  )
})

/* ------------------------------------------------- 6. level_search 的解析 */

function levelSearchFixture(overrides: Partial<CalibV3LevelSearch> = {}): CalibV3LevelSearch {
  return {
    target_spl_db: 80,
    tolerance_db: 1,
    start_level_dbfs: -60,
    max_step_db: 12,
    max_rounds: 6,
    probe: { seconds: 1, repeats: 1 },
    rounds: [
      {
        round: 1,
        probes: [
          { channel: 0, level_dbfs: -60, spl_peak_db: 57 },
          { channel: 7, level_dbfs: -60, spl_peak_db: 77.9 }
        ],
        status: 'continue',
        next_levels: [
          { channel: 0, level_dbfs: -48 },
          { channel: 7, level_dbfs: -57.9 }
        ],
        elapsed_seconds: 16.4,
        code: null,
        reason: null
      }
    ],
    final_levels: [],
    converged: false,
    total_elapsed_seconds: 38.9,
    ...overrides
  }
}

test('report.json 的 level_search：缺失是 null（旧后台也能解析），畸形按 invalid_response 拒绝', () => {
  // 旧版 report.json 没有这两段：不编造空对象。
  assert.equal(parseLevelSearch(undefined), null)
  assert.equal(parseLevelSearch(null), null)
  const legacy = parseMeasureReport({
    schema: 'khaen-calibration-measure-report/v1',
    job_id: 'job-0001',
    kind: 'single_point_measure',
    project: 'default',
    captures: [],
    verdict: null,
    applied: false
  })
  assert.equal(legacy.level_search, null)
  assert.equal(legacy.level_search_note, null)

  const parsed = parseLevelSearch(levelSearchFixture())
  assert.equal(parsed?.rounds.length, 1)
  assert.deepEqual(parsed?.rounds[0]?.probes[1], { channel: 7, level_dbfs: -60, spl_peak_db: 77.9 })
  assert.deepEqual(parsed?.rounds[0]?.next_levels[0], { channel: 0, level_dbfs: -48 })
  assert.equal(parsed?.probe.seconds, 1)

  for (const bad of [{ rounds: 'nope' }, { rounds: [], converged: 'yes' }]) {
    assert.throws(
      () => parseLevelSearch(bad),
      (error: unknown) => error instanceof ApiError && error.code === 'invalid_response'
    )
  }
})

/* ------------------------------------------- 7. 闭环进度渲染（收敛 / 失败） */

test('level_search 渲染：收敛时逐轮实测 + 最终电平与实测 SPL', () => {
  const converged = levelSearchFixture({
    rounds: [
      levelSearchFixture().rounds[0]!,
      {
        round: 2,
        probes: [
          { channel: 0, level_dbfs: -37, spl_peak_db: 79.8 },
          { channel: 7, level_dbfs: -57.9, spl_peak_db: 80.4 }
        ],
        status: 'converged',
        next_levels: [],
        elapsed_seconds: 15.9,
        code: null,
        reason: null
      }
    ],
    final_levels: [
      { channel: 0, level_dbfs: -37 },
      { channel: 7, level_dbfs: -57.9 }
    ],
    converged: true,
    total_elapsed_seconds: 32.3
  })
  const view = levelSearchView(converged, t)
  assert.notEqual(view, null)
  if (view === null) return
  assert.equal(view.converged, true)
  // 「第 N 轮：通道 X 实测 57.0 dB SPL → 下一个电平 -48.0 dBFS」这种一眼能看懂的行。
  assert.equal(
    view.rounds[0]?.line,
    '第 1 轮：通道 0 实测 57.0 dB SPL → 下一个电平 -48.0 dBFS；通道 7 实测 77.9 dB SPL → 下一个电平 -57.9 dBFS'
  )
  assert.equal(view.rounds[0]?.meta, '继续往上调 · 16.4 秒')
  assert.equal(view.rounds[0]?.failed, false)
  // 终态轮没有下一轮电平：不编一个出来。
  assert.equal(view.rounds[1]?.line, '第 2 轮：通道 0 实测 79.8 dB SPL；通道 7 实测 80.4 dB SPL')
  // 收敛后每通道的最终电平 + 实测 SPL。
  assert.deepEqual(view.finalLevels, ['通道 0 → -37.0 dBFS（实测 79.8 dB SPL）', '通道 7 → -57.9 dBFS（实测 80.4 dB SPL）'])
  assert.match(view.targetLine, /目标 80\.0 dB SPL · 容差 ±1\.0 dB · 起始 -60\.0 dBFS · 最多 6 轮/)
  assert.equal(view.totalElapsed, '32.3')
  // 英文侧同一条模板也必须能渲染（否则英文界面会缺键）。
  assert.match(levelSearchView(converged, tEn)?.rounds[0]?.line ?? '', /^Round 1: channel 0 measured 57\.0 dB SPL → next level -48\.0 dBFS/)
})

test('level_search 渲染：没收敛时保留每一轮实测与后台原样错误码，不给最终电平', () => {
  const failed = levelSearchFixture({
    rounds: [
      levelSearchFixture().rounds[0]!,
      {
        round: 2,
        probes: [
          { channel: 0, level_dbfs: -48, spl_peak_db: 68.1 },
          { channel: 7, level_dbfs: -57.9, spl_peak_db: 80.2 }
        ],
        status: 'exhausted',
        next_levels: [],
        elapsed_seconds: 16.2,
        code: E_LEVEL_SEARCH_NOT_CONVERGED,
        reason: 'round 2/6: channel 0 is still 11.9 dB below target 80.0 dB SPL'
      }
    ],
    final_levels: [],
    converged: false
  })
  const view = levelSearchView(failed, t)
  if (view === null) throw new Error('view must render')
  assert.equal(view.converged, false)
  assert.deepEqual(view.finalLevels, [])
  assert.equal(view.rounds[1]?.failed, true)
  assert.equal(view.rounds[1]?.code, E_LEVEL_SEARCH_NOT_CONVERGED)
  assert.match(view.rounds[1]?.reason ?? '', /still 11\.9 dB below target/)
  assert.equal(levelRoundStatusText('exhausted', t), '轮次用完仍未收敛')
  assert.equal(levelRoundStatusText('impossible', t), '目标做不到')
  // 后台将来加了新状态：原样带上，不猜成「未知错误」。
  assert.equal(levelRoundStatusText('stalled', t), '未知状态：stalled')

  // 失败的两条稳定码各有一句中文主句；daemon 的 code/message 仍由页面的错误组件原样渲染。
  assert.equal(levelSearchFailureKey(E_LEVEL_SEARCH_NOT_CONVERGED), 'calibV3.levelSearch.failedHint')
  assert.equal(levelSearchFailureKey(E_LEVEL_SEARCH_IMPOSSIBLE), 'calibV3.levelSearch.failedHint')
  assert.equal(levelSearchFailureKey('E_MEASURE_INPUT'), null)
  assert.equal(levelSearchFailureKey(null), null)
  // 没走闭环时是 null（页面显示 level_search_note 原文，而不是画一个空面板）。
  assert.equal(levelSearchView(null, t), null)
})
