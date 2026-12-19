/**
 * 第 4 步「对比」（GET /api/calibration/compare）的前端测试：
 * - 响应解析（三条曲线 / null + 原因码，类型漂移拒绝）
 * - 端点封装（查询参数、URL、daemon 错误原样）
 * - 三条曲线的数据绑定与缺失态（channel 装配、原因码 -> i18n 键、图表几何）
 * - i18n 键在 zh/en 两份里都存在（含 14 个稳定原因码）
 * - 组件/页面源码守卫（面板真的绑三条曲线、错误用 CalibV3ErrorText、第 4 步接 loadCompare）
 */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { dirname, join } from 'node:path'
import { ApiClient, ApiError } from '../src/api/client.ts'
import {
  CALIB_V3_COMPARE_SCHEMA,
  createCalibV3Api,
  parseCompareResponse,
  type CalibV3Api,
  type CalibV3CompareResponse
} from '../src/api/calibV3.ts'
import {
  createCalibV3Controller,
  createInitialCalibV3State,
  type CalibV3State
} from '../src/stores/calibV3.ts'
import {
  CALIB_V3_COMPARE_REASON_CODES,
  COMPARE_CHART_EMPTY_RANGE,
  compareChartRange,
  compareChannelOptions,
  compareDbTicks,
  compareDefaultChannel,
  compareDelta,
  compareHzTicks,
  comparePolyline,
  compareReasons,
  compareReasonKey,
  compareSeriesForChannel,
  compareX,
  compareY,
  type CalibV3CompareSeries
} from '../src/components/calibration/calibV3Compare.ts'
import zhMessages from '../src/i18n/messages/calibV3.zh-CN.ts'
import enMessages from '../src/i18n/messages/calibV3.en-US.ts'
import { createRecordingFetch, jsonResponse } from '../scripts/mock-test-support.mjs'

const HERE = dirname(fileURLToPath(import.meta.url))
const WEBUI = join(HERE, '..')

function read(relative: string): string {
  return readFileSync(join(WEBUI, relative), 'utf8')
}

const CURVE_ID = 'a'.repeat(64)
const SOLUTION_SHA = 'b'.repeat(64)
const PLAN_SHA = 'd'.repeat(64)

function irRef(channel: number): Record<string, unknown> {
  return {
    artifact: 'analysis/ir/ch' + String(channel) + '.f32',
    sha256: 'c'.repeat(64),
    frames: 4096,
    sample_rate_hz: 48000
  }
}

function measuredChannel(dac: number, db: number[]): Record<string, unknown> {
  const points = db.map((value, index) => ({ hz: [20, 1000, 20000][index], db: value }))
  return {
    dac,
    point_count: points.length,
    freq_min_hz: 20,
    freq_max_hz: 20000,
    sample_rate_hz: 48000,
    response_sha256: 'e'.repeat(64),
    ir: irRef(dac),
    points
  }
}

function predictedChannel(dac: number, db: number[]): Record<string, unknown> {
  const points = db.map((value, index) => ({ hz: [20, 1000, 20000][index], db: value }))
  return {
    dac,
    point_count: points.length,
    freq_min_hz: 20,
    freq_max_hz: 20000,
    sample_rate_hz: 48000,
    peq_band_count: 2,
    fit: { modal_residual_after_p: { rms_after_db: 0.4, max_after_db: 1.1 }, headroom_db: 6, headroom_pass: true },
    points
  }
}

function measuredCurve(): Record<string, unknown> {
  return {
    source: 'analysis/ir',
    unit: 'dB re 1 kHz',
    channel_count: 2,
    point_count: 3,
    freq_min_hz: 20,
    freq_max_hz: 20000,
    sample_rate_hz: 48000,
    missing_channels: [],
    channels: [measuredChannel(0, [-1, 0, 2]), measuredChannel(1, [-2, 0, 3])]
  }
}

function targetCurve(): Record<string, unknown> {
  return {
    source: 'projects/demo/targets/' + CURVE_ID + '.json',
    curve_id: CURVE_ID,
    sha256: CURVE_ID,
    points_sha256: 'f'.repeat(64),
    created_at: '2026-12-13T00:00:00Z',
    updated_at: '2026-12-13T00:00:00Z',
    superseded_by: null,
    layout: '2.0',
    group: 'front',
    name: 'front-night',
    note: null,
    interpolation: 'log_frequency_linear',
    edge_policy: 'hold',
    normalization: 'ref_1k',
    reference_gain_db: 0,
    curtains: null,
    point_count: 3,
    freq_min_hz: 20,
    freq_max_hz: 20000,
    family: 'magnitude_only',
    curve_source: 'user',
    points: [
      { hz: 20, db: 0 },
      { hz: 1000, db: 0 },
      { hz: 20000, db: -2 }
    ]
  }
}

function predictedCurve(): Record<string, unknown> {
  return {
    source: 'solution/solution.json + analysis/ir',
    basis: 'predicted(f) = measured(f) + peq(f) - peq(1 kHz)',
    anchor_hz: 1000,
    channel_count: 2,
    point_count: 3,
    freq_min_hz: 20,
    freq_max_hz: 20000,
    solution: {
      path: 'solution/solution.json',
      sha256: SOLUTION_SHA,
      plan_sha256: PLAN_SHA,
      plan_graph_id: 'graph-1',
      plan_sample_rate_hz: 48000,
      verdict: 'PREDICTED_ONLY'
    },
    channels: [predictedChannel(0, [-0.5, 0, 1]), predictedChannel(1, [-1, 0, 2])]
  }
}

function summaryOf(curve: unknown): Record<string, unknown> | null {
  if (typeof curve !== 'object' || curve === null) return null
  const record = curve as Record<string, unknown>
  return {
    channel_count: record.channel_count ?? null,
    point_count: record.point_count ?? null,
    freq_min_hz: record.freq_min_hz ?? null,
    freq_max_hz: record.freq_max_hz ?? null
  }
}

function compareBody(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  const curves = (overrides.curves as Record<string, unknown> | undefined) ?? {
    measured: measuredCurve(),
    target: targetCurve(),
    predicted: predictedCurve()
  }
  return {
    ok: true,
    schema: CALIB_V3_COMPARE_SCHEMA,
    project: 'demo',
    group: 'front',
    layout: '2.0',
    channels: [0, 1],
    available: true,
    summary: {
      measured: summaryOf(curves.measured),
      target: summaryOf(curves.target),
      predicted: summaryOf(curves.predicted)
    },
    curves,
    reasons: {},
    reason_details: {},
    notes: ['read-only'],
    ...overrides
  }
}

function measuredOnlyBody(): Record<string, unknown> {
  return compareBody({
    available: false,
    curves: { measured: measuredCurve(), target: null, predicted: null },
    reasons: { target: 'target_missing', predicted: 'solution_missing' },
    reason_details: { predicted: 'the project has no solution/solution.json: run the solve job (step 3) first' }
  })
}

function parsed(body: Record<string, unknown> = compareBody()): CalibV3CompareResponse {
  return parseCompareResponse(body)
}

/* ------------------------------------------------------------ 响应解析 */

test('parseCompareResponse reads the three curves verbatim', () => {
  const response = parsed()
  assert.equal(response.schema, CALIB_V3_COMPARE_SCHEMA)
  assert.equal(response.project, 'demo')
  assert.equal(response.group, 'front')
  assert.equal(response.layout, '2.0')
  assert.deepEqual(response.channels, [0, 1])
  assert.equal(response.available, true)
  assert.deepEqual(response.reasons, {})
  assert.equal(response.notes.length, 1)

  // 顶层速览：三条曲线的点数/频率范围（缺失字段为 null，不补值）。
  assert.equal(response.summary.measured?.point_count, 3)
  assert.equal(response.summary.measured?.channel_count, 2)
  assert.equal(response.summary.measured?.freq_min_hz, 20)
  assert.equal(response.summary.target?.channel_count, null)
  assert.equal(response.summary.predicted?.channel_count, 2)

  const measured = response.curves.measured
  assert.ok(measured)
  assert.equal(measured.source, 'analysis/ir')
  assert.equal(measured.unit, 'dB re 1 kHz')
  assert.equal(measured.channel_count, 2)
  assert.equal(measured.channels.length, 2)
  assert.equal(measured.channels[0]?.dac, 0)
  assert.deepEqual(measured.channels[0]?.points, [
    { hz: 20, db: -1 },
    { hz: 1000, db: 0 },
    { hz: 20000, db: 2 }
  ])
  assert.equal(measured.channels[0]?.ir?.sha256, 'c'.repeat(64))
  assert.equal(measured.channels[0]?.response_sha256, 'e'.repeat(64))

  const target = response.curves.target
  assert.ok(target)
  assert.equal(target.curve_id, CURVE_ID)
  assert.equal(target.group, 'front')
  assert.equal(target.normalization, 'ref_1k')
  assert.equal(target.points.length, 3)

  const predicted = response.curves.predicted
  assert.ok(predicted)
  assert.equal(predicted.anchor_hz, 1000)
  assert.match(predicted.basis ?? '', /peq\(1 kHz\)/)
  assert.equal(predicted.solution.sha256, SOLUTION_SHA)
  assert.equal(predicted.solution.plan_sample_rate_hz, 48000)
  assert.equal(predicted.channels[0]?.peq_band_count, 2)
  assert.equal(predicted.channels[0]?.fit?.['headroom_pass'], true)
})

test('parseCompareResponse keeps missing curves null and their reason codes', () => {
  const response = parsed(measuredOnlyBody())
  assert.equal(response.available, false)
  assert.ok(response.curves.measured)
  assert.equal(response.curves.target, null)
  assert.equal(response.curves.predicted, null)
  assert.equal(response.summary.target, null)
  assert.equal(response.summary.predicted, null)
  assert.deepEqual(response.reasons, { target: 'target_missing', predicted: 'solution_missing' })
  assert.match(response.reason_details['predicted'] ?? '', /step 3/)
})

test('an unmeasured project is a 200 missing state, not a 404', () => {
  // T379：daemon 对"工程还没测过"给 200 + available:false + reasons.project = project_missing，
  // 不再 404 E_COMPARE_PROJECT_NOT_FOUND（旧实现在这里会抛 ApiError，页面显示"请求失败"）。
  const body = compareBody({
    project: 'absent',
    available: false,
    layout: null,
    channels: [],
    curves: { measured: null, target: null, predicted: null },
    summary: { measured: null, target: null, predicted: null },
    reasons: {
      project: 'project_missing',
      layout: 'layout_unavailable',
      measured: 'layout_unavailable',
      predicted: 'layout_unavailable',
      target: 'target_missing'
    },
    reason_details: {
      project:
        'project "absent" has no measurement results yet: the project directory does not exist; run the measure-only job (step 1) first'
    }
  })
  // 解析成功本身就是断言：缺失态走正常响应，不走错误分支。
  const response = parseCompareResponse(body)
  assert.equal(response.available, false)
  assert.equal(response.curves.measured, null)
  assert.equal(response.curves.target, null)
  assert.equal(response.curves.predicted, null)
  assert.equal(response.reasons['project'], 'project_missing')
  assert.match(response.reason_details['project'] ?? '', /step 1/)

  // 原因码原样上到页面行（daemon 的 code/detail 不被吞掉、不被改写）。
  const entries = compareReasons(response)
  const project = entries.find((entry) => entry.key === 'project')
  assert.equal(project?.code, 'project_missing')
  // T379 的新原因码必须在前端白名单 + i18n 里（否则页面行显示「未知原因码：project_missing」）。
  assert.equal(project?.textKey, 'calibV3.step4.compareReason.project_missing')
  assert.match(project?.detail ?? '', /step 1/)
})

test('parseCompareResponse rejects type drift instead of coercing it', () => {
  const wrongSchema = compareBody()
  wrongSchema.schema = 'khaen-calibration-compare/v0'
  assert.throws(
    () => parseCompareResponse(wrongSchema),
    (error: unknown) => error instanceof ApiError && error.code === 'invalid_response'
  )
  const badMeasured = compareBody()
  ;(badMeasured.curves as Record<string, unknown>).measured = 'nope'
  assert.throws(
    () => parseCompareResponse(badMeasured),
    (error: unknown) => error instanceof ApiError && error.code === 'invalid_response'
  )
  const badPoints = compareBody()
  const channels = (badPoints.curves as Record<string, unknown>).target as Record<string, unknown>
  channels.points = [{ hz: 20 }]
  assert.throws(
    () => parseCompareResponse(badPoints),
    (error: unknown) => error instanceof ApiError && error.code === 'invalid_response'
  )
  const badAvailable = compareBody()
  badAvailable.available = 'yes'
  assert.throws(
    () => parseCompareResponse(badAvailable),
    (error: unknown) => error instanceof ApiError && error.code === 'invalid_response'
  )
  const missingSummary = compareBody()
  delete missingSummary.summary
  assert.throws(
    () => parseCompareResponse(missingSummary),
    (error: unknown) => error instanceof ApiError && error.code === 'invalid_response'
  )
})

/* ------------------------------------------------------------ 端点封装 */

test('getCompare uses the documented query and parses the body', async () => {
  const { fetch, calls } = createRecordingFetch(() => jsonResponse(200, compareBody()))
  const client = new ApiClient({ baseUrl: 'http://127.0.0.1:8799', fetchImpl: fetch, csrfToken: () => 'csrf-token' })
  const api = createCalibV3Api(client)
  const response = await api.getCompare({ project: 'demo', group: 'front' })
  assert.equal(response.available, true)
  assert.equal(calls.length, 1)
  const url = new URL(calls[0]!.url)
  assert.equal(url.pathname, '/api/calibration/compare')
  assert.equal(url.searchParams.get('project'), 'demo')
  assert.equal(url.searchParams.get('group'), 'front')
})

test('getCompare keeps the daemon error code and message', async () => {
  const { fetch } = createRecordingFetch(() =>
    jsonResponse(404, { error: { code: 'E_COMPARE_GROUP_NOT_FOUND', message: 'group "surround" does not exist', details: { groups: ['all', 'front'] } } })
  )
  const client = new ApiClient({ baseUrl: 'http://127.0.0.1:8799', fetchImpl: fetch, csrfToken: () => 'csrf-token' })
  const api = createCalibV3Api(client)
  await assert.rejects(
    () => api.getCompare({ group: 'surround' }),
    (error: unknown) =>
      error instanceof ApiError &&
      error.code === 'E_COMPARE_GROUP_NOT_FOUND' &&
      /does not exist/.test(error.message)
  )
})

/* -------------------------------------------------- 三条曲线的数据绑定 */

test('compareSeriesForChannel binds all three curves for one channel', () => {
  const series = compareSeriesForChannel(parsed(), 0)
  assert.equal(series.length, 3)
  assert.deepEqual(series.map((item) => item.key), ['measured', 'target', 'predicted'])
  const measured = series[0]!
  assert.equal(measured.missingReason, null)
  assert.equal(measured.pointCount, 3)
  assert.deepEqual(measured.points.map((point) => point.db), [-1, 0, 2])
  assert.equal(measured.source, 'analysis/ir')
  const target = series[1]!
  assert.equal(target.points.length, 3)
  assert.equal(target.source, 'projects/demo/targets/' + CURVE_ID + '.json')
  const predicted = series[2]!
  assert.deepEqual(predicted.points.map((point) => point.db), [-0.5, 0, 1])
  assert.equal(predicted.source, 'solution/solution.json + analysis/ir')
  // 三条线的标签键都指向 calibV3.step4。
  for (const item of series) {
    assert.match(item.labelKey, /^calibV3\.step4\.compareCurve/)
  }
})

test('compareSeriesForChannel picks the requested channel and keeps missing state', () => {
  const channelOne = compareSeriesForChannel(parsed(), 1)
  assert.deepEqual(channelOne[0]?.points.map((point) => point.db), [-2, 0, 3])

  const missing = compareSeriesForChannel(parsed(measuredOnlyBody()), 0)
  assert.equal(missing[0]?.missingReason, null)
  assert.equal(missing[0]?.points.length, 3)
  assert.equal(missing[1]?.points.length, 0)
  assert.equal(missing[1]?.missingReason, 'target_missing')
  assert.equal(missing[1]?.missingReasonKey, 'calibV3.step4.compareReason.target_missing')
  assert.equal(missing[2]?.missingReason, 'solution_missing')
  assert.equal(missing[2]?.missingReasonKey, 'calibV3.step4.compareReason.solution_missing')

  const nullResponse = compareSeriesForChannel(null, null)
  assert.equal(nullResponse.length, 3)
  assert.equal(nullResponse[0]?.points.length, 0)
  assert.equal(nullResponse[0]?.missingReason, null)
})

test('channel options and the default channel come from the payload', () => {
  const response = parsed()
  assert.deepEqual(compareChannelOptions(response), [0, 1])
  assert.equal(compareDefaultChannel(response), 0)
  assert.deepEqual(compareChannelOptions(null), [])
  assert.equal(compareDefaultChannel(null), null)

  // 没有 measured 时退到 predicted 的第一个通道；两个都没有就是 null。
  const predictedOnly = compareBody({
    curves: { measured: null, target: targetCurve(), predicted: predictedCurve() },
    reasons: { measured: 'analysis_missing' }
  })
  assert.equal(compareDefaultChannel(parsed(predictedOnly)), 0)
  const empty = compareBody({
    curves: { measured: null, target: null, predicted: null },
    reasons: { measured: 'analysis_missing', target: 'target_missing', predicted: 'solution_missing' }
  })
  assert.deepEqual(compareChannelOptions(parsed(empty)), [])
  assert.equal(compareDefaultChannel(parsed(empty)), null)
})

/* -------------------------------------------------------- 原因码映射 */

test('every daemon reason code maps to a step-4 i18n key and unknown codes do not', () => {
  // 15 = compare.rs 的 15 个稳定原因码（T379 前是 14 个，缺 project_missing）。
  assert.equal(CALIB_V3_COMPARE_REASON_CODES.length, 15)
  for (const code of CALIB_V3_COMPARE_REASON_CODES) {
    assert.equal(compareReasonKey(code), 'calibV3.step4.compareReason.' + code)
  }
  assert.equal(compareReasonKey('made_up_code'), null)
  assert.equal(compareReasonKey(null), null)
  assert.equal(compareReasonKey(''), null)
})

test('compareReasons joins reason codes with the daemon detail text', () => {
  const entries = compareReasons(parsed(measuredOnlyBody()))
  assert.equal(entries.length, 2)
  const predicted = entries.find((entry) => entry.key === 'predicted')
  assert.ok(predicted)
  assert.equal(predicted.code, 'solution_missing')
  assert.equal(predicted.textKey, 'calibV3.step4.compareReason.solution_missing')
  assert.match(predicted.detail ?? '', /step 3/)
  assert.deepEqual(compareReasons(null), [])
})

/* ---------------------------------------------------------- 图表几何 */

test('compareChartRange covers the three curves and keeps a minimum dB span', () => {
  const series = compareSeriesForChannel(parsed(), 0)
  const range = compareChartRange(series)
  assert.equal(range.loHz, 20)
  assert.equal(range.hiHz, 20000)
  // 三条线的 dB 包络是 -1..2，加留白后覆盖它。
  assert.ok(range.minDb <= -1)
  assert.ok(range.maxDb >= 2)
  assert.ok(range.maxDb - range.minDb >= 12)
  const empty = compareChartRange(compareSeriesForChannel(null, null))
  assert.deepEqual(empty, COMPARE_CHART_EMPTY_RANGE)
})

test('compareX/compareY/comparePolyline are pure geometry over the range', () => {
  const series = compareSeriesForChannel(parsed(), 0)
  const range = compareChartRange(series)
  const x20 = compareX(20, range)
  const x1k = compareX(1000, range)
  const x20k = compareX(20000, range)
  assert.ok(x20 < x1k && x1k < x20k)
  const yLow = compareY(range.minDb, range)
  const yHigh = compareY(range.maxDb, range)
  assert.ok(yLow > yHigh, 'a lower dB value is drawn lower on the screen')
  const line = comparePolyline(series[0]!.points, range)
  assert.equal(line.split(' ').length, 3)
  assert.match(line, /^[0-9.]+,[0-9.]+ [0-9.]+,[0-9.]+ [0-9.]+,[0-9.]+$/)
  assert.equal(comparePolyline([], range), '')
  assert.ok(compareDbTicks(range).length > 0)
  assert.deepEqual(compareHzTicks(range), [20, 100, 1000, 10000, 20000])
})

test('compareDelta differences predicted against measured on shared frequencies only', () => {
  const series = compareSeriesForChannel(parsed(), 0)
  const measured = series.find((item) => item.key === 'measured') ?? null
  const predicted = series.find((item) => item.key === 'predicted') ?? null
  const delta = compareDelta(measured, predicted)
  assert.equal(delta.pointsCompared, 3)
  assert.equal(delta.gridsDiffer, false)
  assert.equal(delta.maxAbsDb, 1)
  assert.equal(delta.maxAbsHz, 20000)
  assert.ok(delta.rmsDb !== null && Math.abs(delta.rmsDb - Math.sqrt(1.25 / 3)) < 1e-9)

  // 网格不同：只比同频点，不插值（gridsDiffer 明说）。
  const left: CalibV3CompareSeries = {
    key: 'measured',
    labelKey: 'calibV3.step4.compareCurveMeasured',
    points: [{ hz: 20, db: 0 }, { hz: 1000, db: 1 }],
    pointCount: 2,
    freqMinHz: 20,
    freqMaxHz: 1000,
    source: null,
    missingReason: null,
    missingReasonKey: null
  }
  const right: CalibV3CompareSeries = {
    ...left,
    key: 'predicted',
    points: [{ hz: 20, db: 2 }, { hz: 2000, db: 5 }]
  }
  const differing = compareDelta(left, right)
  assert.equal(differing.pointsCompared, 1)
  assert.equal(differing.gridsDiffer, true)
  assert.equal(differing.maxAbsDb, 2)
  assert.equal(differing.maxAbsHz, 20)

  const empty = compareDelta(null, null)
  assert.deepEqual(empty, { pointsCompared: 0, maxAbsDb: null, maxAbsHz: null, rmsDb: null, gridsDiffer: false })
  assert.deepEqual(compareDelta(left, null), empty)
})

/* --------------------------------------------------------------- i18n */

function flattenKeys(value: unknown, prefix: string, out: string[]): void {
  if (typeof value !== 'object' || value === null) {
    out.push(prefix)
    return
  }
  for (const [key, child] of Object.entries(value as Record<string, unknown>)) {
    flattenKeys(child, prefix.length === 0 ? key : prefix + '.' + key, out)
  }
}

test('compare i18n keys exist in both locales with the same shape', () => {
  const zh = (zhMessages as Record<string, unknown>).calibV3 as Record<string, Record<string, unknown>>
  const en = (enMessages as Record<string, unknown>).calibV3 as Record<string, Record<string, unknown>>
  const zhKeys: string[] = []
  const enKeys: string[] = []
  flattenKeys(zh.step4, 'step4', zhKeys)
  flattenKeys(en.step4, 'step4', enKeys)
  const compareZh = zhKeys.filter((key) => key.startsWith('step4.compare'))
  const compareEn = enKeys.filter((key) => key.startsWith('step4.compare'))
  assert.ok(compareZh.length > 30, 'the compare panel needs its keys in zh: ' + compareZh.length)
  assert.deepEqual(compareZh, compareEn)
  for (const code of CALIB_V3_COMPARE_REASON_CODES) {
    assert.ok(compareZh.includes('step4.compareReason.' + code), 'missing zh key for ' + code)
  }
  // 曲线标签键也必须在两份里存在（组件通过 SERIES_LABEL_KEYS 间接使用）。
  for (const key of ['step4.compareCurveMeasured', 'step4.compareCurveTarget', 'step4.compareCurvePredicted']) {
    assert.ok(compareZh.includes(key), 'missing ' + key)
    assert.ok(compareEn.includes(key), 'missing en ' + key)
  }
})

/* ------------------------------------------------------------ 源码守卫 */

test('the compare panel renders the three curves from daemon data only', () => {
  const panel = read('src/components/calibration/CalibV3ComparePanel.vue')
  assert.match(panel, /data-testid="calib-compare-panel"/)
  assert.match(panel, /<CalibV3CompareChart/)
  assert.match(panel, /:series="series"/)
  assert.match(panel, /compareSeriesForChannel/)
  assert.match(panel, /compareReasons/)
  assert.match(panel, /CalibV3ErrorText/)
  assert.match(panel, /data-testid="compare-reasons"/)
  assert.match(panel, /compareReasonUnknown/)
  // 差值列（同频点、不插值）：预测 − 实测。
  assert.match(panel, /compareDelta/)
  assert.match(panel, /data-testid="compare-delta"/)
  // 缺失态文案（不是空白）：表格用 compareMissing / 原因码文案。
  assert.match(panel, /compareMissing/)
  const chart = read('src/components/calibration/CalibV3CompareChart.vue')
  assert.match(chart, /data-testid="compare-chart"/)
  assert.match(chart, /:data-series="line.key"/)
  assert.match(chart, /comparePolyline/)
})

test('step 4 of the page is wired to the compare endpoint', () => {
  const view = read('src/views/CalibrationViewV2.vue')
  assert.match(view, /import CalibV3ComparePanel/)
  assert.match(view, /<CalibV3ComparePanel/)
  assert.match(view, /:compare="state\.compare\.response"/)
  assert.match(view, /loadCompare/)
  assert.match(view, /@reload="reloadCompare"/)
  assert.match(view, /@change-group="onCompareGroupChange"/)
  const store = read('src/stores/calibV3.ts')
  assert.match(store, /getCompare\(/)
  assert.match(store, /compare: createInitialCompareState\(\)/)
})

/* ------------------------------------------------------- store 接线 */

function compareApi(getCompare: CalibV3Api['getCompare']): CalibV3Api {
  const notImplemented = async (): Promise<never> => {
    throw new Error('not implemented in this test')
  }
  return {
    getGroups: notImplemented,
    listCurves: notImplemented,
    getCurve: notImplemented,
    createCurve: notImplemented,
    updateCurve: notImplemented,
    deleteCurve: notImplemented,
    createMeasureJob: notImplemented,
    getJob: notImplemented,
    getMeasureJob: notImplemented,
    createSolveJob: notImplemented,
    getSolveJob: notImplemented,
    applyJob: notImplemented,
    rollbackJob: notImplemented,
    cancelJob: notImplemented,
    downloadArtifact: notImplemented,
    getCompare
  }
}

function compareState(overrides: Partial<CalibV3State> = {}): CalibV3State {
  return { ...createInitialCalibV3State(), ...overrides }
}

test('loadCompare reads the comparison for the solve group and stores the daemon response', async () => {
  let requested: { project?: string; group: string } | null = null
  const state = compareState({ project: 'demo' })
  state.solve.group = 'front'
  const controller = createCalibV3Controller(state, {
    api: compareApi(async (params) => {
      requested = params
      return parseCompareResponse(compareBody())
    })
  })
  const result = await controller.loadCompare()
  assert.equal(result.ok, true)
  assert.deepEqual(requested, { project: 'demo', group: 'front' })
  assert.equal(state.compare.group, 'front')
  assert.equal(state.compare.phase, 'ready')
  assert.equal(state.compare.loading, false)
  assert.equal(state.compare.response?.available, true)
})

test('loadCompare keeps the daemon error and never keeps a stale response', async () => {
  const state = compareState()
  state.solve.group = 'front'
  state.compare.response = parseCompareResponse(compareBody())
  const controller = createCalibV3Controller(state, {
    api: compareApi(async () => {
      throw new ApiError({
        status: 404,
        code: 'E_COMPARE_GROUP_NOT_FOUND',
        message: 'group "front" does not exist in the current speaker layout',
        details: { groups: ['all'] }
      })
    })
  })
  const result = await controller.loadCompare()
  assert.equal(result.ok, false)
  assert.equal(state.compare.response, null)
  assert.equal(state.compare.phase, 'error')
  assert.equal(state.compare.error?.code, 'E_COMPARE_GROUP_NOT_FOUND')
})

test('setCompareGroup clears the previous group response and loadCompare needs a group', async () => {
  const state = compareState()
  const controller = createCalibV3Controller(state, { api: compareApi(async () => parseCompareResponse(compareBody())) })
  state.compare.response = parseCompareResponse(compareBody())
  state.compare.group = 'front'
  controller.setCompareGroup('sub')
  assert.equal(state.compare.group, 'sub')
  assert.equal(state.compare.response, null)
  assert.equal(state.compare.phase, 'idle')

  state.compare.group = ''
  state.solve.group = ''
  state.curve.group = ''
  const result = await controller.loadCompare()
  assert.equal(result.ok, false)
  assert.equal(state.compare.error?.code, 'no_group')
  assert.equal(state.compare.response, null)
})

/* ------------------------------------------------- T458：对比读取并发顺序 */

function deferredCompare(): {
  promise: Promise<CalibV3CompareResponse>
  resolve: (value: CalibV3CompareResponse) => void
  reject: (reason?: unknown) => void
} {
  let resolve!: (value: CalibV3CompareResponse) => void
  let reject!: (reason?: unknown) => void
  const promise = new Promise<CalibV3CompareResponse>((res, rej) => {
    resolve = res
    reject = rej
  })
  return { promise, resolve, reject }
}

test('T458: a slow compare response for an older group cannot overwrite the newer group selection', async () => {
  const state = compareState({ project: 'demo' })
  state.solve.group = 'front'
  const first = deferredCompare()
  const second = deferredCompare()
  const requested: string[] = []
  const controller = createCalibV3Controller(state, {
    api: compareApi(async (params) => {
      requested.push(params.group)
      return params.group === 'front' ? first.promise : second.promise
    })
  })
  const firstLoad = controller.loadCompare()
  assert.equal(state.compare.loading, true)
  assert.equal(state.compare.phase, 'loading')
  controller.setCompareGroup('sub')
  assert.equal(state.compare.loading, false, 'T458：切组即作废旧请求，loading 必须由新选择接管')
  const secondLoad = controller.loadCompare()
  assert.equal(state.compare.loading, true)
  second.resolve(parseCompareResponse(compareBody({ group: 'sub' })))
  const fresh = await secondLoad
  assert.equal(fresh.ok, true)
  assert.equal(state.compare.response?.group, 'sub')
  assert.equal(state.compare.phase, 'ready')
  assert.equal(state.compare.loading, false)
  first.resolve(parseCompareResponse(compareBody({ group: 'front', notes: ['stale front response'] })))
  const stale = await firstLoad
  assert.equal(stale.ok, false, 'T458：被更新选择取代的旧响应不能当成功回执')
  assert.equal((stale as { ok: false; error: { code: string } }).error.code, 'compare_superseded')
  assert.equal(state.compare.group, 'sub')
  assert.equal(state.compare.response?.group, 'sub', 'T458：旧组响应后到不得覆盖当前组的对比')
  assert.deepEqual(state.compare.response?.notes, ['read-only'])
  assert.equal(state.compare.phase, 'ready')
  assert.equal(state.compare.error, null)
  assert.equal(state.compare.loading, false)
  assert.deepEqual(requested, ['front', 'sub'])
})

test('T458: a slow failing compare read for an older group cannot wipe the newer group response', async () => {
  const state = compareState({ project: 'demo' })
  state.solve.group = 'front'
  const first = deferredCompare()
  const second = deferredCompare()
  const controller = createCalibV3Controller(state, {
    api: compareApi(async (params) => (params.group === 'front' ? first.promise : second.promise))
  })
  const firstLoad = controller.loadCompare()
  controller.setCompareGroup('sub')
  const secondLoad = controller.loadCompare()
  second.resolve(parseCompareResponse(compareBody({ group: 'sub' })))
  const fresh = await secondLoad
  assert.equal(fresh.ok, true)
  first.reject(new ApiError({ status: 503, code: 'E_COMPARE_UNAVAILABLE', message: 'temporary compare failure' }))
  const stale = await firstLoad
  assert.equal(stale.ok, false)
  assert.equal((stale as { ok: false; error: { code: string } }).error.code, 'compare_superseded')
  assert.equal(state.compare.response?.group, 'sub', 'T458：旧组失败不得清掉新组已拿到的曲线')
  assert.equal(state.compare.error, null, 'T458：旧组失败不得把新组打成 error 态')
  assert.equal(state.compare.phase, 'ready')
  assert.equal(state.compare.loading, false)
})

test('T458: setCompareGroup invalidates an in-flight compare read and clears loading', async () => {
  const state = compareState({ project: 'demo' })
  state.solve.group = 'front'
  const pending = deferredCompare()
  const controller = createCalibV3Controller(state, { api: compareApi(async () => pending.promise) })
  const load = controller.loadCompare()
  assert.equal(state.compare.loading, true)
  controller.setCompareGroup('sub')
  assert.equal(state.compare.group, 'sub')
  assert.equal(state.compare.loading, false, 'T458：切组后旧请求的 loading 必须立刻清掉')
  assert.equal(state.compare.phase, 'idle')
  pending.resolve(parseCompareResponse(compareBody({ group: 'front' })))
  const stale = await load
  assert.equal(stale.ok, false)
  assert.equal((stale as { ok: false; error: { code: string } }).error.code, 'compare_superseded')
  assert.equal(state.compare.response, null, 'T458：已被切组作废的旧响应不得落进新组')
  assert.equal(state.compare.phase, 'idle')
  assert.equal(state.compare.loading, false)
})

test('T458：对比读取带请求序号；旧成功/旧失败/切组作废都不得覆盖当前选择', () => {
  const store = read('src/stores/calibV3.ts')
  assert.ok(store.includes('let compareRequestSeq = 0'), 'controller 必须有单调递增的对比请求序号')
  const load = store.slice(store.indexOf('async function loadCompare('), store.indexOf('function setStep('))
  assert.ok(load.includes('const seq = ++compareRequestSeq'), 'loadCompare 开头必须取新的请求序号')
  assert.ok(load.includes('if (seq !== compareRequestSeq)'), '响应/失败落地前必须比较请求序号')
  assert.ok(load.includes('compare_superseded'), '旧请求必须返回 compare_superseded，不能伪装成功或 daemon 错误')
  assert.ok(load.indexOf('if (seq !== compareRequestSeq)') < load.indexOf('state.compare.response = response'), '成功响应必须先验序号再写 state')
  assert.ok(load.includes('if (seq === compareRequestSeq) state.compare.loading = false'), '只有当前请求可以结束 loading')
  const setGroup = store.slice(store.indexOf('function setCompareGroup('), store.indexOf('async function loadCompare('))
  assert.ok(setGroup.includes('compareRequestSeq += 1'), 'setCompareGroup 必须作废在飞请求')
  assert.ok(setGroup.includes('state.compare.loading = false'), 'setCompareGroup 必须清 loading')
  const view = read('src/views/CalibrationViewV2.vue')
  assert.ok(view.includes("result.error.code !== 'compare_superseded'"), '视图不得把被取代的旧请求弹成错误')
})
