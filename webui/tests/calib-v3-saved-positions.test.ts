/**
 * 已保存测量位置（只读，GET /api/calibration/measurement/positions）：
 * - 解析器：legacy / multipoint、null 元数据原样保留、未知 mode / 缺字段 / 非法类型 fail-closed；
 * - API 客户端：共享 ApiClient GET + project 查询参数（URL 编码）；
 * - store：成功写入、错误分类、空/非法工程不发请求、旧工程/旧请求响应不覆盖；
 * - 视图：挂载/换工程/刷新/测量成功后重读，独立区域 data-testid=saved-measure-positions，旧报告区保留。
 */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { dirname, join } from 'node:path'
import { ApiClient, ApiError } from '../src/api/client.ts'
import {
  CALIB_V3_MEASURE_POSITIONS_SCHEMA,
  createCalibV3Api,
  parseMeasurementPositionsResponse,
  type CalibV3Api,
  type CalibV3MeasurementPositionsResponse
} from '../src/api/calibV3.ts'
import {
  createCalibV3Controller,
  createInitialCalibV3State,
  type CalibV3State
} from '../src/stores/calibV3.ts'
import { createRecordingFetch, jsonResponse } from '../scripts/mock-test-support.mjs'

const HERE = dirname(fileURLToPath(import.meta.url))
const WEBUI = join(HERE, '..')
const ENDPOINT = '/api/calibration/measurement/positions'

function read(relative: string): string {
  return readFileSync(join(WEBUI, relative), 'utf8')
}

function multipointBody(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    ok: true,
    schema: CALIB_V3_MEASURE_POSITIONS_SCHEMA,
    project: 'default',
    mode: 'multipoint',
    positions: [
      { position_id: 'seat', label: 'Listening seat', role: 'design', weight: 1, channels: [0, 1], capture_count: 3 },
      { position_id: 'door', label: null, role: 'validation', weight: 0.25, channels: [2], capture_count: 1 },
      { position_id: 'corner', label: null, role: null, weight: null, channels: [3], capture_count: 0 }
    ],
    unpositioned_channels: [4, 5],
    ...overrides
  }
}

function legacyBody(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    ok: true,
    schema: CALIB_V3_MEASURE_POSITIONS_SCHEMA,
    project: 'default',
    mode: 'legacy',
    positions: [],
    unpositioned_channels: [0, 1],
    ...overrides
  }
}

function deferred<T>() {
  let resolve!: (value: T) => void
  let reject!: (reason: unknown) => void
  const promise = new Promise<T>((res, rej) => {
    resolve = res
    reject = rej
  })
  return { promise, resolve, reject }
}

function fakeApi(overrides: Partial<CalibV3Api> = {}): CalibV3Api {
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
    applyMergedSolve: notImplemented,
    rollbackJob: notImplemented,
    cancelJob: notImplemented,
    downloadArtifact: notImplemented,
    getCompare: notImplemented,
    getMeasurementPositions: notImplemented,
    ...overrides
  }
}

function makeController(state: CalibV3State, api: Partial<CalibV3Api>) {
  const scheduler = {
    schedule: (): unknown => 1,
    cancel: (): void => {}
  }
  return createCalibV3Controller(state, { api: fakeApi(api), schedule: scheduler.schedule, cancel: scheduler.cancel })
}

/* ------------------------------------------------------------------ 解析器 */

test('parser accepts multipoint positions and preserves full and null metadata as sent', () => {
  const parsed = parseMeasurementPositionsResponse(multipointBody())
  assert.equal(parsed.ok, true)
  assert.equal(parsed.schema, CALIB_V3_MEASURE_POSITIONS_SCHEMA)
  assert.equal(parsed.project, 'default')
  assert.equal(parsed.mode, 'multipoint')
  assert.deepEqual(parsed.unpositioned_channels, [4, 5])
  assert.deepEqual(parsed.positions, [
    { position_id: 'seat', label: 'Listening seat', role: 'design', weight: 1, channels: [0, 1], capture_count: 3 },
    { position_id: 'door', label: null, role: 'validation', weight: 0.25, channels: [2], capture_count: 1 },
    { position_id: 'corner', label: null, role: null, weight: null, channels: [3], capture_count: 0 }
  ])
  // null 不得被补成默认值（不是 'design'、不是 1、不是 []）。
  assert.equal(parsed.positions[2].role, null)
  assert.equal(parsed.positions[2].weight, null)
  assert.equal(parsed.positions[1].label, null)
})

test('parser accepts legacy mode with empty positions and unpositioned channel truthfully', () => {
  const parsed = parseMeasurementPositionsResponse(legacyBody())
  assert.equal(parsed.mode, 'legacy')
  assert.deepEqual(parsed.positions, [])
  assert.deepEqual(parsed.unpositioned_channels, [0, 1])
})

test('parser accepts zero positions with no unpositioned channels in multipoint mode', () => {
  const parsed = parseMeasurementPositionsResponse(multipointBody({ positions: [], unpositioned_channels: [] }))
  assert.equal(parsed.mode, 'multipoint')
  assert.deepEqual(parsed.positions, [])
  assert.deepEqual(parsed.unpositioned_channels, [])
})

test('parser is strict: unknown mode, bad schema/ok and malformed fields throw invalid_response', () => {
  const cases: Array<[string, () => unknown]> = [
    ['ok not true', () => multipointBody({ ok: false })],
    ['schema missing', () => multipointBody({ schema: undefined })],
    ['schema wrong', () => multipointBody({ schema: 'khaen-calibration-measure-positions/v2' })],
    ['mode unknown', () => multipointBody({ mode: 'hybrid' })],
    ['mode missing', () => multipointBody({ mode: undefined })],
    ['positions not array', () => multipointBody({ positions: {} })],
    ['positions missing', () => multipointBody({ positions: undefined })],
    ['position item not object', () => multipointBody({ positions: ['seat'] })],
    ['position_id empty', () => multipointBody({ positions: [{ position_id: '', label: null, role: null, weight: null, channels: [], capture_count: 0 }] })],
    ['position_id missing', () => multipointBody({ positions: [{ label: null, role: null, weight: null, channels: [], capture_count: 0 }] })],
    ['label wrong type', () => multipointBody({ positions: [{ position_id: 'a', label: 7, role: null, weight: null, channels: [], capture_count: 0 }] })],
    ['role unknown', () => multipointBody({ positions: [{ position_id: 'a', label: null, role: 'reference', weight: null, channels: [], capture_count: 0 }] })],
    ['weight string', () => multipointBody({ positions: [{ position_id: 'a', label: null, role: null, weight: '1', channels: [], capture_count: 0 }] })],
    ['channels not array', () => multipointBody({ positions: [{ position_id: 'a', label: null, role: null, weight: null, channels: 0, capture_count: 0 }] })],
    ['channels negative', () => multipointBody({ positions: [{ position_id: 'a', label: null, role: null, weight: null, channels: [-1], capture_count: 0 }] })],
    ['channels non-integer', () => multipointBody({ positions: [{ position_id: 'a', label: null, role: null, weight: null, channels: [0.5], capture_count: 0 }] })],
    ['channels string item', () => multipointBody({ positions: [{ position_id: 'a', label: null, role: null, weight: null, channels: ['0'], capture_count: 0 }] })],
    ['capture_count negative', () => multipointBody({ positions: [{ position_id: 'a', label: null, role: null, weight: null, channels: [], capture_count: -1 }] })],
    ['capture_count missing', () => multipointBody({ positions: [{ position_id: 'a', label: null, role: null, weight: null, channels: [] }] })],
    ['unpositioned_channels not array', () => multipointBody({ unpositioned_channels: 2 })],
    ['unpositioned_channels negative', () => multipointBody({ unpositioned_channels: [-2] })],
    ['unpositioned_channels missing', () => multipointBody({ unpositioned_channels: undefined })],
    ['project missing', () => multipointBody({ project: undefined })]
  ]
  for (const [name, make] of cases) {
    assert.throws(
      () => parseMeasurementPositionsResponse(make()),
      (error: unknown) => error instanceof ApiError && error.code === 'invalid_response',
      name + ' must be rejected as invalid_response'
    )
  }
})

test('parser reads absent nullable metadata as null (same semantics as existing readString/readNumber helpers)', () => {
  const body = multipointBody({
    positions: [{ position_id: 'bare', channels: [1], capture_count: 2 }]
  })
  const parsed = parseMeasurementPositionsResponse(body)
  assert.deepEqual(parsed.positions[0], {
    position_id: 'bare', label: null, role: null, weight: null, channels: [1], capture_count: 2
  })
})

test('parser rejects non-finite weight as invalid_response', () => {
  const body = multipointBody({
    positions: [{ position_id: 'a', label: null, role: null, weight: Number.NaN, channels: [], capture_count: 0 }]
  })
  assert.throws(() => parseMeasurementPositionsResponse(body), (error: unknown) => error instanceof ApiError && error.code === 'invalid_response')
})

/* ------------------------------------------------------------------ 客户端 */

test('getMeasurementPositions GETs the read-only endpoint with the project query param encoded and parses the body', async () => {
  const seen: Array<{ method: string; url: string }> = []
  const { fetch } = createRecordingFetch((call) => {
    seen.push({ method: call.method, url: call.url })
    return jsonResponse(200, multipointBody({ project: 'room a/b' }))
  })
  const client = new ApiClient({ baseUrl: 'http://127.0.0.1:8799', fetchImpl: fetch, csrfToken: () => 'csrf-token' })
  const api = createCalibV3Api(client)
  const parsed = await api.getMeasurementPositions({ project: 'room a/b' })
  assert.equal(seen.length, 1)
  assert.equal(seen[0].method, 'GET')
  const url = new URL(seen[0].url, 'http://127.0.0.1:8799')
  assert.equal(url.pathname, ENDPOINT)
  assert.equal(url.searchParams.get('project'), 'room a/b')
  assert.ok(!seen[0].url.includes('room a/b'), 'project must be URL-encoded in the query string')
  assert.equal(parsed.project, 'room a/b')
  assert.equal(parsed.positions.length, 3)
  assert.deepEqual(parsed.positions[2].role, null)
  assert.deepEqual(parsed.unpositioned_channels, [4, 5])
})

/* --------------------------------------------------------------------- store */

test('store loadSavedPositions success fills ready/data for the current project', async () => {
  const state = createInitialCalibV3State()
  state.project = 'default'
  const requested: string[] = []
  const controller = makeController(state, {
    getMeasurementPositions: async (params) => {
      requested.push(params.project)
      return parseMeasurementPositionsResponse(multipointBody())
    }
  })
  const result = await controller.loadSavedPositions()
  assert.equal(result.ok, true)
  assert.deepEqual(requested, ['default'])
  assert.equal(state.savedPositions.phase, 'ready')
  assert.equal(state.savedPositions.error, null)
  assert.equal(state.savedPositions.data?.mode, 'multipoint')
  assert.equal(state.savedPositions.data?.positions.length, 3)
  assert.equal(state.savedPositions.data?.positions[2].role, null)
})

test('store loadSavedPositions error keeps classification, data null and does not invent positions', async () => {
  const state = createInitialCalibV3State()
  state.project = 'default'
  const controller = makeController(state, {
    getMeasurementPositions: async () => {
      throw new ApiError({ status: 400, code: 'E_MEASURE_POSITIONS_UNREADABLE', message: 'positions index is unreadable' })
    }
  })
  const result = await controller.loadSavedPositions()
  assert.equal(result.ok, false)
  assert.equal(state.savedPositions.phase, 'error')
  assert.equal(state.savedPositions.data, null)
  assert.equal(state.savedPositions.error?.code, 'E_MEASURE_POSITIONS_UNREADABLE')
  assert.equal(state.savedPositions.error?.status, 400)
  assert.equal(state.savedPositions.error?.category, 'invalid_request')
  assert.ok(state.savedPositions.error?.detail?.includes('positions index is unreadable'))
})

test('store loadSavedPositions clears to idle without a request for empty or invalid projects', async () => {
  let calls = 0
  const state = createInitialCalibV3State()
  state.project = 'default'
  state.savedPositions.phase = 'ready'
  state.savedPositions.data = parseMeasurementPositionsResponse(multipointBody())
  const controller = makeController(state, {
    getMeasurementPositions: async () => {
      calls += 1
      return parseMeasurementPositionsResponse(multipointBody())
    }
  })
  for (const project of ['', '   ', 'bad project!', '../escape']) {
    state.project = project
    const result = await controller.loadSavedPositions()
    assert.equal(result.ok, true)
    assert.equal(result.ok ? result.value : 'x', null)
    assert.equal(calls, 0, 'project ' + JSON.stringify(project) + ' must not issue a request')
    assert.equal(state.savedPositions.phase, 'idle')
    assert.equal(state.savedPositions.data, null)
    assert.equal(state.savedPositions.error, null)
  }
})

test('store loadSavedPositions ignores a stale project response (older request resolves last)', async () => {
  const state = createInitialCalibV3State()
  state.project = 'alpha'
  const first = deferred<CalibV3MeasurementPositionsResponse>()
  const second = deferred<CalibV3MeasurementPositionsResponse>()
  const requested: string[] = []
  const controller = makeController(state, {
    getMeasurementPositions: (params) => {
      requested.push(params.project)
      return requested.length === 1 ? first.promise : second.promise
    }
  })
  const pendingAlpha = controller.loadSavedPositions()
  state.project = 'beta'
  const pendingBeta = controller.loadSavedPositions()
  assert.deepEqual(requested, ['alpha', 'beta'])
  second.resolve(parseMeasurementPositionsResponse(multipointBody({ project: 'beta', positions: [], unpositioned_channels: [0] })))
  const betaResult = await pendingBeta
  assert.equal(betaResult.ok, true)
  first.resolve(parseMeasurementPositionsResponse(multipointBody({ project: 'alpha' })))
  const alphaResult = await pendingAlpha
  assert.equal(alphaResult.ok, false)
  assert.equal(alphaResult.ok ? '' : alphaResult.error.code, 'positions_superseded')
  assert.equal(state.savedPositions.phase, 'ready')
  assert.equal(state.savedPositions.data?.project, 'beta')
  assert.deepEqual(state.savedPositions.data?.positions, [])
})

test('store loadSavedPositions ignores a response that arrives after the project changed without a new request', async () => {
  const state = createInitialCalibV3State()
  state.project = 'alpha'
  const first = deferred<CalibV3MeasurementPositionsResponse>()
  const controller = makeController(state, { getMeasurementPositions: () => first.promise })
  const pending = controller.loadSavedPositions()
  state.project = 'beta'
  first.resolve(parseMeasurementPositionsResponse(multipointBody({ project: 'alpha' })))
  const result = await pending
  assert.equal(result.ok, false)
  assert.equal(result.ok ? '' : result.error.code, 'positions_superseded')
  assert.notEqual(state.savedPositions.phase, 'ready')
  assert.equal(state.savedPositions.data, null)
})

test('store loadSavedPositions rejects a response whose project field differs from the requested project', async () => {
  const state = createInitialCalibV3State()
  state.project = 'default'
  const controller = makeController(state, {
    getMeasurementPositions: async () => parseMeasurementPositionsResponse(multipointBody({ project: 'other' }))
  })
  const result = await controller.loadSavedPositions()
  assert.equal(result.ok, false)
  assert.equal(state.savedPositions.phase, 'error')
  assert.equal(state.savedPositions.data, null)
  assert.equal(state.savedPositions.error?.code, 'invalid_response')
})

/* ---------------------------------------------------------------------- view */

test('view reloads saved positions on project change, mount and refresh button together with groups/curves', () => {
  const view = read('src/views/CalibrationViewV2.vue')
  const changeStart = view.indexOf('function onProjectChange')
  const changeEnd = view.indexOf('第 1 步测量', changeStart)
  const changeBlock = view.slice(changeStart, changeEnd)
  assert.ok(changeBlock.includes('calibV3Controller.loadSavedPositions()'), 'project change must reload saved positions')
  assert.ok(changeBlock.includes('calibV3Controller.loadCurves()'), 'project change still reloads curves')
  assert.ok(changeBlock.includes('state.step === 4') || changeBlock.includes('loadCurves'), 'project change block must remain the real function')

  const mountStart = view.indexOf('onMounted(() => {')
  const mountBlock = view.slice(mountStart, mountStart + 260)
  assert.ok(mountBlock.includes('loadCalibV3Page()'), 'mount still loads groups/curves')
  assert.ok(mountBlock.includes('loadSavedPositions()'), 'mount must load saved positions')

  const refreshStart = view.indexOf('async function refreshGroupsAndCurves')
  const refreshBlock = view.slice(refreshStart, refreshStart + 220)
  assert.ok(refreshBlock.includes('loadCalibV3Page()'), 'refresh still reloads groups/curves')
  assert.ok(refreshBlock.includes('loadSavedPositions()'), 'refresh button must reload saved positions')

  const savedRefreshStart = view.indexOf('async function refreshSavedPositions')
  const savedRefreshBlock = view.slice(savedRefreshStart, savedRefreshStart + 140)
  assert.ok(savedRefreshBlock.includes('calibV3Controller.loadSavedPositions()'), 'dedicated saved-positions refresh must call store')
})

test('store pollOnce reloads saved positions after a succeeded measurement report is loaded', () => {
  const store = read('src/stores/calibV3.ts')
  const pollStart = store.indexOf('async function pollOnce(jobId: string)')
  const pollBlock = store.slice(pollStart, store.indexOf('async function startMeasurement', pollStart))
  assert.ok(pollBlock.includes('await loadReport(jobId)'), 'measurement success still loads the report')
  assert.ok(pollBlock.includes('await loadSavedPositions()'), 'measurement success must refresh saved positions')
  assert.ok(pollBlock.indexOf('await loadSavedPositions()') > pollBlock.indexOf('await loadReport(jobId)'), 'saved positions refresh happens after report load')
})

test('view renders a dedicated saved positions area with state bindings and keeps the report-derived measured positions area', () => {
  const view = read('src/views/CalibrationViewV2.vue')
  const savedStart = view.indexOf('data-testid="saved-measure-positions"')
  const reportStart = view.indexOf('data-testid="measured-positions"')
  assert.ok(savedStart > 0, 'saved-measure-positions testid must exist')
  assert.ok(reportStart > savedStart, 'existing report-derived measured-positions area must be preserved separately')
  const saved = view.slice(savedStart, reportStart)
  assert.ok(saved.includes("state.savedPositions.phase === 'idle'"), 'idle state must render')
  assert.ok(saved.includes("state.savedPositions.phase === 'loading'"), 'loading state must render')
  assert.ok(saved.includes("state.savedPositions.phase === 'error'"), 'error state must render')
  assert.ok(saved.includes('state.savedPositions.error'), 'error must come from savedPositions state')
  assert.ok(saved.includes('saved-measure-positions') || saved.includes('savedPositions'), 'saved area must bind saved state')
  assert.ok(saved.includes('v-for="position in savedPositions.positions"'), 'saved positions must be listed from savedPositions.positions')
  assert.ok(saved.includes('position.position_id'), 'position_id must be displayed')
  assert.ok(saved.includes('position.label'), 'optional label must be displayed')
  assert.ok(saved.includes('positionRoleDesign') && saved.includes('positionRoleValidation'), 'design/validation roles must be mapped to distinct i18n keys')
  assert.ok(saved.includes('savedPositionsRoleUnspecified'), 'null role must render unspecified')
  assert.ok(saved.includes('position.weight !== null'), 'weight rendered only when present')
  assert.ok(saved.includes('position.channels'), 'channels must be displayed')
  assert.ok(saved.includes('position.capture_count') || saved.includes('savedPositionsCaptureCount'), 'capture_count must be displayed')
  assert.ok(saved.includes('savedPositionsSingleHint'), 'legacy/single-point mode must show truthful single-point hint')
  assert.ok(saved.includes('savedPositionsSingleEmpty'), 'legacy/single-point empty list must show truthful text')
  assert.ok(saved.includes('savedPositionsMultipointEmpty'), 'multipoint empty list must show truthful text')
  assert.ok(saved.includes('savedPositionsUnpositioned'), 'unpositioned channels must be mentioned')
  assert.ok(saved.includes('savedPositionsRefresh') && saved.includes('refreshSavedPositions'), 'dedicated refresh button must exist')
  assert.ok(saved.includes('CalibV3ErrorText'), 'error should use the existing error rendering helper')
  assert.ok(view.includes('data-testid="measured-positions"'), 'report-derived measured positions area stays intact')
})

test('zh/en i18n define all saved positions keys; user-facing strings avoid daemon/legacy jargon and null role is unspecified', () => {
  const zh = read('src/i18n/messages/calibV3.zh-CN.ts')
  const en = read('src/i18n/messages/calibV3.en-US.ts')
  const keys = [
    'savedPositionsTitle', 'savedPositionsRefresh', 'savedPositionsIdle', 'savedPositionsLoading',
    'savedPositionsSingleHint', 'savedPositionsMultipointHint', 'savedPositionsSingleEmpty', 'savedPositionsMultipointEmpty',
    'savedPositionsUnpositioned', 'savedPositionsRole', 'savedPositionsRoleUnspecified', 'savedPositionsCaptureCount'
  ]
  for (const key of keys) {
    assert.ok(zh.includes(key + ':'), 'zh must define ' + key)
    assert.ok(en.includes(key + ':'), 'en must define ' + key)
  }
  assert.ok(zh.includes('设计位') && zh.includes('验证位'), 'zh role labels must distinguish design/validation')
  assert.ok(en.includes('Design position') && en.includes('Validation position'), 'en role labels must distinguish design/validation')
  assert.ok(zh.includes("savedPositionsRoleUnspecified: '未指定'"), 'zh null role must say 未指定')
  assert.ok(en.includes("savedPositionsRoleUnspecified: 'Not specified'"), 'en null role must say Not specified')
  assert.ok(zh.includes('单点'), 'zh must tell users about older single-point measurement')
  assert.ok(en.includes('single-point'), 'en must tell users about older single-point measurement')
  const savedBlock = (source: string): string => {
    const start = source.indexOf('savedPositionsTitle:')
    const end = source.indexOf('savedPositionsCaptureCount:', start)
    return source.slice(start, end + 90)
  }
  for (const [name, source] of [['zh', zh], ['en', en]] as const) {
    const block = savedBlock(source)
    assert.ok(!/\bdaemon\b/i.test(block), name + ' saved positions user text must not say daemon')
    assert.ok(!/\blegacy\b/i.test(block), name + ' saved positions user text must not say legacy')
  }
})
