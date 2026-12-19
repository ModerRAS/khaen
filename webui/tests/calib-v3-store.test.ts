/**
 * 校准四步（V3）store 测试：测量请求校验、真实 job 轮询/产物摘要、曲线保存回读与拒绝字段。
 */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { ApiError } from '../src/api/client.ts'
import type { CalibrationArtifactDownload, CalibrationJob } from '../src/api/calibration.ts'
import type {
  CalibV3Api,
  CalibV3CurveDetail,
  CalibV3CurveSummary,
  CalibV3CurvesResponse,
  CalibV3GroupsResponse,
  CalibV3MeasureReport,
  CalibV3MergedApplyReceipt,
  CalibV3SolveJobDetail,
  CalibV3SolveSummary
} from '../src/api/calibV3.ts'
import {
  buildMeasureRequest,
  buildSolveRequest,
  createCalibV3Controller,
  createInitialCalibV3State,
  draftIsSupersededVersion,
  draftIsVersionOfCurrent,
  solveCurvesForGroup,
  solveHasApplicablePlan,
  solveIsApplied,
  type CalibV3State
} from '../src/stores/calibV3.ts'
import { DEFAULT_MAX_BOOST_DB } from '../src/components/calibration/calibV3Curve.ts'

function groups(): CalibV3GroupsResponse {
  return {
    schema: 'khaen-calibration-groups/v1',
    layout: '4.1.2',
    source: 'audio_profile',
    groups: [
      { id: 'all', roles: ['L', 'R', 'C'], channels: [0, 1, 2], inherits: null },
      { id: 'front', roles: ['L', 'R', 'C'], channels: [0, 1, 2], inherits: 'all' }
    ],
    reasons: {}
  }
}

function detail(overrides: Partial<CalibV3CurveDetail> = {}): CalibV3CurveDetail {
  return {
    id: 'a'.repeat(64),
    sha256: 'a'.repeat(64),
    created_at: '2026-12-13T01:00:00.000Z',
    updated_at: '2026-12-13T01:00:00.000Z',
    superseded_by: null,
    layout: '4.1.2',
    layout_current: '4.1.2',
    layout_matches_current: true,
    group: 'front',
    group_channels: [0, 1, 2],
    name: 'front',
    note: null,
    points: [{ hz: 20, db: -1 }, { hz: 1000, db: 0 }, { hz: 20000, db: -2 }],
    point_count: 3,
    interpolation: 'log_frequency_linear',
    edge_policy: 'hold',
    normalization: 'ref_1k',
    normalization_offset_db: 0,
    reference_gain_db: 0,
    applied_offset_db: 0,
    coverage: { min_hz: 20, max_hz: 20000, covers_20_20k: true, at_20hz: -1, at_20khz: -2 },
    boost: { computed_db: 1, warning: false },
    max_boost_db: 6,
    curtains: null,
    points_sha256: 'b'.repeat(64),
    family: 'magnitude_only',
    source: 'user',
    base_id: null,
    project: 'default',
    reasons: {},
    ...overrides
  }
}

function emptyCurves(overrides: Partial<CalibV3CurvesResponse> = {}): CalibV3CurvesResponse {
  return {
    schema: 'khaen-calibration-target-curves/v1',
    project: 'default',
    total: 0,
    limit: 20,
    offset: 0,
    curves: [],
    reasons: {},
    ...overrides
  }
}

function fakeApi(overrides: Partial<CalibV3Api> = {}): CalibV3Api {
  const notImplemented = async (): Promise<never> => {
    throw new Error('not implemented in this test')
  }
  return {
    getGroups: async () => groups(),
    listCurves: async () => emptyCurves(),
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
    ...overrides
  }
}

function makeScheduler() {
  const callbacks = new Map<number, () => void>()
  let next = 1
  return {
    schedule: (callback: () => void): unknown => {
      const id = next
      next += 1
      callbacks.set(id, callback)
      return id
    },
    cancel: (handle: unknown): void => {
      callbacks.delete(handle as number)
    },
    pending: (): number => callbacks.size
  }
}

function makeController(state: CalibV3State, api: Partial<CalibV3Api>) {
  const scheduler = makeScheduler()
  const controller = createCalibV3Controller(state, {
    api: fakeApi(api),
    schedule: scheduler.schedule,
    cancel: scheduler.cancel,
    intervalMs: 50
  })
  return { controller, scheduler }
}

function job(overrides: Record<string, unknown> = {}): CalibrationJob {
  return {
    id: 'job-0001',
    kind: 'single_point_measure',
    status: 'running',
    verdict: null,
    created_at: null,
    started_at: null,
    finished_at: null,
    duration_ms: null,
    error: null,
    reason: null,
    created_unix: null,
    updated_unix: null,
    progress: null,
    engine: null,
    step: 'measure',
    apply_state: null,
    applied_version: null,
    steps: [
      { name: 'validate', status: 'succeeded', started_at: null, finished_at: null, sha256: null, detail: null },
      { name: 'measure', status: 'running', started_at: null, finished_at: null, sha256: null, detail: null },
      { name: 'bundle', status: 'pending', started_at: null, finished_at: null, sha256: null, detail: null }
    ],
    artifacts: [],
    inputs: null,
    inputs_rt_host: null,
    result: null,
    apply: null,
    fault: null,
    ...overrides
  } as unknown as CalibrationJob
}

function report(): CalibV3MeasureReport {
  return {
    schema: 'khaen-calibration-measure-report/v1',
    job_id: 'job-0001',
    kind: 'single_point_measure',
    project: 'default',
    project_dir: '/state/projects/default',
    measurement_dir: '/state/projects/default/measurement',
    tool: 'khaen-measure-worker',
    tool_version: '1',
    frames: 48000,
    total_bytes: 192044,
    points: 1,
    captures: [
      {
        channel: 0,
        sample_rate_hz: 48000,
        channels: 1,
        frames: 48000,
        recorded_unix: 1764600000,
        bytes: 192044,
        sha256: 'c'.repeat(64),
        artifact: 'capture/ch0.wav'
      }
    ],
    verdict: null,
    applied: false,
    level_search: null,
    level_search_note: null
  }
}

function artifact(text: string): CalibrationArtifactDownload {
  return {
    job_id: 'job-0001',
    name: 'report.json',
    filename: 'report.json',
    content_type: 'application/json',
    sha256: null,
    status: 200,
    data: new ArrayBuffer(0),
    text,
    byte_length: text.length,
    from_content_disposition: false
  }
}

test('buildMeasureRequest refuses silent measurements and invalid inputs locally', () => {
  assert.deepEqual(buildMeasureRequest({ audible: false, project: '', channelsText: '', levelText: '', sampleRate: null }), {
    ok: false,
    reasonKey: 'calibV3.step1.audibleRequired'
  })
  assert.deepEqual(buildMeasureRequest({ audible: true, project: 'bad/project', channelsText: '', levelText: '', sampleRate: null }), {
    ok: false,
    reasonKey: 'calibV3.step1.projectInvalid'
  })
  assert.deepEqual(buildMeasureRequest({ audible: true, project: 'default', channelsText: '0,x', levelText: '', sampleRate: null }), {
    ok: false,
    reasonKey: 'calibV3.step1.channelsInvalid'
  })
  assert.deepEqual(buildMeasureRequest({ audible: true, project: 'default', channelsText: '', levelText: '0', sampleRate: null }), {
    ok: false,
    reasonKey: 'calibV3.step1.levelInvalid'
  })
  const ok = buildMeasureRequest({ audible: true, project: ' default ', channelsText: '0, 1', levelText: '-24', sampleRate: 48000 })
  assert.deepEqual(ok, {
    ok: true,
    request: {
      kind: 'single_point_measure',
      inputs: { audible: true, project: 'default', channels: [0, 1], level_dbfs: -24, sample_rate_hz: 48000 }
    }
  })
  const minimal = buildMeasureRequest({ audible: true, project: '', channelsText: '', levelText: '', sampleRate: null })
  assert.deepEqual(minimal, { ok: true, request: { kind: 'single_point_measure', inputs: { audible: true } } })
})

/**
 * T380：默认改为闭环。
 *
 * 背景（2026-12-14 真机实测）：同一 -24 dBFS 扫频各声道峰值 93 / 98–101 / 107.9 dB SPL，
 * 用户要求校准声压不得超过 80 dB SPL —— 默认按固定 -24 dBFS 放就违反要求，所以页面默认
 * 勾上「按目标声压自动配平」（80 dB SPL，从 -60 dBFS 探针逐轮往上调）+ 低音炮低频扫频。
 * 这条用例钉住：默认状态的测量请求就是闭环形状（带 target_spl_db / bands，不带 level_dbfs）。
 */
test('默认状态 = 闭环：目标 80 dB SPL + 低音炮带限，请求不带旧的 level_dbfs', () => {
  const state = createInitialCalibV3State()
  assert.equal(state.targetSplEnabled, true, '默认必须按目标声压自动配平')
  assert.equal(state.targetSplText, '80', '默认目标 = 用户要求的 80 dB SPL 上限')
  assert.equal(state.subBandEnabled, true, '低音炮默认用低频扫频（全带宽在真机上测不到）')
  // 其它字段默认保持：探针留空（走后端缺省 1 s × 1 遍）、逐通道电平留空、旧电平留空。
  assert.equal(state.probeSecondsText, '')
  assert.equal(state.probeRepeatsText, '')
  assert.deepEqual(state.channelLevelsText, {})
  assert.equal(state.levelText, '')
  assert.equal(state.channelsText, '')

  state.audible = true
  state.channelsText = '0,1,3'
  const check = buildMeasureRequest({ ...state, subChannels: [3] })
  assert.deepEqual(check, {
    ok: true,
    request: {
      kind: 'single_point_measure',
      inputs: {
        audible: true,
        project: 'default',
        channels: [0, 1, 3],
        target_spl_db: 80,
        bands: [{ channel: 3, start_hz: 20, end_hz: 200 }]
      }
    }
  })
  assert.equal('level_dbfs' in (check as { request: { inputs: object } }).request.inputs, false)

  // 显式取消勾选「自动配平」才回到旧固定电平路径（回归路径必须留着）。
  const legacy = buildMeasureRequest({ ...state, targetSplEnabled: false, subBandEnabled: false, levelText: '-24' })
  assert.deepEqual(legacy, {
    ok: true,
    request: { kind: 'single_point_measure', inputs: { audible: true, project: 'default', channels: [0, 1, 3], level_dbfs: -24 } }
  })
})

test('loadGroups stores backend groups and picks the all group; unavailable stays unavailable', async () => {
  const state = createInitialCalibV3State()
  const { controller } = makeController(state, { getGroups: async () => groups() })
  const result = await controller.loadGroups()
  assert.ok(result.ok)
  assert.equal(state.groupsPhase, 'ready')
  assert.equal(state.curve.group, 'all')

  const unavailable: CalibV3GroupsResponse = {
    schema: 'khaen-calibration-groups/v1',
    layout: null,
    source: 'unavailable',
    groups: [],
    reasons: { groups: 'no speaker role' }
  }
  const second = createInitialCalibV3State()
  const { controller: controller2 } = makeController(second, { getGroups: async () => unavailable })
  await controller2.loadGroups()
  assert.equal(second.groupsPhase, 'unavailable')
  assert.equal(second.curve.group, '')
})

/**
 * T444：「显示被取代版本」开关。
 * 默认请求必须仍只带 project（不改变既有行为）；打开后带 includeSuperseded=true 重读旧版本 + 当前版本，
 * 关闭后恢复不带该参数。历史旧版可见/可清理依赖这条 GET 参数真正发出去。
 */
test('T444: include-superseded toggle sends include_superseded=true only when enabled and reloads history', async () => {
  const state = createInitialCalibV3State()
  assert.equal(state.curvesIncludeSuperseded, false, '默认不显示被取代旧版本')
  const oldCurve = curveSummary({ id: 'a'.repeat(64), name: 'old version', superseded_by: 'b'.repeat(64) })
  const newCurve = curveSummary({ id: 'b'.repeat(64), name: 'current version', superseded_by: null })
  const seen: Array<Record<string, unknown>> = []
  const { controller } = makeController(state, {
    listCurves: async (params = {}) => {
      seen.push(params as Record<string, unknown>)
      const include = (params as { includeSuperseded?: boolean }).includeSuperseded === true
      return include
        ? emptyCurves({ total: 2, curves: [oldCurve, newCurve] })
        : emptyCurves({ total: 1, curves: [newCurve] })
    }
  })
  const first = await controller.loadCurves()
  assert.ok(first.ok)
  assert.deepEqual(seen[0], { project: 'default' }, '默认请求不能多带 includeSuperseded')
  assert.equal('includeSuperseded' in seen[0], false)
  assert.equal(state.curves?.total, 1)
  assert.equal(state.curves?.curves[0]?.id, newCurve.id)
  const on = await controller.setCurveListIncludeSuperseded(true)
  assert.ok(on.ok)
  assert.equal(state.curvesIncludeSuperseded, true)
  assert.deepEqual(seen[1], { project: 'default', includeSuperseded: true }, '打开开关必须带 include_superseded=true')
  assert.equal(state.curves?.total, 2)
  assert.deepEqual(state.curves?.curves.map((curve) => curve.superseded_by), ['b'.repeat(64), null], '旧版本 + 当前版本都进入列表')
  assert.equal(state.curvesPhase, 'ready')
  const off = await controller.setCurveListIncludeSuperseded(false)
  assert.ok(off.ok)
  assert.equal(state.curvesIncludeSuperseded, false)
  assert.deepEqual(seen[2], { project: 'default' }, '关闭开关后恢复原请求')
  assert.equal(state.curves?.total, 1)
})

test('T444: include-superseded reload failure shows curves error and does not drop the previous list', async () => {
  const state = createInitialCalibV3State()
  const current = curveSummary({ id: 'b'.repeat(64), name: 'current version', superseded_by: null })
  let calls = 0
  const { controller } = makeController(state, {
    listCurves: async () => {
      calls += 1
      if (calls === 1) return emptyCurves({ total: 1, curves: [current] })
      throw new ApiError({ status: 500, code: 'E_INTERNAL', message: 'list failed' })
    }
  })
  await controller.loadCurves()
  assert.equal(state.curvesPhase, 'ready')
  const result = await controller.setCurveListIncludeSuperseded(true)
  assert.equal(result.ok, false)
  assert.equal(state.curvesIncludeSuperseded, true, '开关保留用户选择')
  assert.equal(state.curvesPhase, 'error', '失败必须显式进入 error 态（不显示假成功列表）')
  assert.equal(state.curvesError?.status, 500)
  assert.equal(state.curves?.total, 1, '失败时不清掉最后一次成功的列表，页面用错误块提示重试')
})

test('saveCurve exposes E_TARGET_CURVE_INVALID details.reason verbatim', async () => {
  const state = createInitialCalibV3State()
  state.curve.group = 'front'
  const error = new ApiError({
    status: 400,
    code: 'E_TARGET_CURVE_INVALID',
    message: 'target curve rejected by the designer target rules (E_TGT_BOOST)',
    details: { reason: 'E_TGT_BOOST', field: 'points', detail: 'the curve boosts 9.5 dB relative to 1 kHz' }
  })
  const { controller } = makeController(state, {
    createCurve: async () => {
      throw error
    }
  })
  const result = await controller.saveCurve()
  assert.equal(result.ok, false)
  assert.equal(state.curve.rejection?.reason, 'E_TGT_BOOST')
  assert.equal(state.curve.rejection?.field, 'points')
  assert.equal(state.curve.rejection?.detail, 'the curve boosts 9.5 dB relative to 1 kHz')
  assert.equal(state.curve.error, null)
})

test('saving a loaded current curve creates a new version via PUT and applies the readback', async () => {
  const state = createInitialCalibV3State()
  state.curve.group = 'front'
  state.curve.points = [{ hz: 20, db: -3 }, { hz: 1000, db: 0 }]
  state.curve.selectedId = 'a'.repeat(64)
  state.curve.detail = detail({ points: state.curve.points })
  state.curve.maxBoostDb = DEFAULT_MAX_BOOST_DB

  const calls: string[] = []
  const { controller } = makeController(state, {
    createCurve: async () => {
      calls.push('create')
      return detail()
    },
    updateCurve: async (id, request) => {
      calls.push('update:' + id + ':' + request.points.length)
      return detail({ id: 'd'.repeat(64), superseded_from: 'a'.repeat(64) } as Partial<CalibV3CurveDetail>)
    },
    listCurves: async () => emptyCurves({ total: 1 })
  })
  const result = await controller.saveCurve()
  assert.ok(result.ok)
  assert.deepEqual(calls, ['update:' + 'a'.repeat(64) + ':2'])
  assert.equal(state.curve.selectedId, 'd'.repeat(64))
  assert.equal(state.curve.points.length, 3, 'readback points replace the draft')
  assert.equal(state.curve.rejection, null)
})

test('draft version flags distinguish current from superseded loaded curves', () => {
  const state = createInitialCalibV3State()
  assert.equal(draftIsVersionOfCurrent(state.curve), false)
  assert.equal(draftIsSupersededVersion(state.curve), false)
  state.curve.selectedId = 'a'.repeat(64)
  state.curve.detail = detail({ superseded_by: 'b'.repeat(64) })
  assert.equal(draftIsVersionOfCurrent(state.curve), false)
  assert.equal(draftIsSupersededVersion(state.curve), true)
  state.curve.detail = detail()
  assert.equal(draftIsVersionOfCurrent(state.curve), true)
  assert.equal(draftIsSupersededVersion(state.curve), false)
})

test('saving a loaded superseded curve creates a new current curve via POST without touching the old version', async () => {
  const state = createInitialCalibV3State()
  state.curve.group = 'front'
  state.curve.name = 'saved copy'
  state.curve.points = [{ hz: 20, db: -3 }, { hz: 1000, db: 0 }]
  state.curve.selectedId = 'a'.repeat(64)
  state.curve.detail = detail({ points: state.curve.points, superseded_by: 'b'.repeat(64) })
  state.curve.maxBoostDb = DEFAULT_MAX_BOOST_DB

  const calls: string[] = []
  const { controller } = makeController(state, {
    createCurve: async (request) => {
      calls.push('create:' + request.name + ':' + request.points.length)
      return detail({ id: 'c'.repeat(64), name: request.name })
    },
    updateCurve: async () => {
      calls.push('update')
      throw new Error('a superseded version must not be updated through PUT')
    },
    listCurves: async () => emptyCurves({ total: 1, curves: [curveSummary({ id: 'c'.repeat(64), name: 'saved copy', superseded_by: null })] })
  })
  const result = await controller.saveCurve()
  assert.ok(result.ok)
  assert.deepEqual(calls, ['create:saved copy:2'], '保存旧版必须走 POST 新建，而不是 PUT 修改旧版/当前版')
  assert.equal(state.curve.selectedId, 'c'.repeat(64), '保存后选中的是新当前曲线')
  assert.equal(state.curve.detail?.superseded_by, null, '新曲线是当前版本')
  assert.equal(draftIsSupersededVersion(state.curve), false)
  assert.equal(draftIsVersionOfCurrent(state.curve), true)
})

/**
 * T446：同组出现两条当前版本时，求解选择必须跟随第 2 步刚保存的当前版本（新副本），
 * 不能停留在保存前只有一条当前曲线时自动补上的旧当前版本；没有选中当前版本时不得替用户猜。
 */
test('T446: solve selection follows the just-saved current copy and does not guess between two currents', async () => {
  const state = createInitialCalibV3State()
  state.project = 'default'
  state.groups = groups()
  state.groupsPhase = 'ready'
  state.curve.group = 'front'
  state.solve.group = 'front'
  state.solve.curveId = 'b'.repeat(64) // 保存前该组只有一条当前曲线，syncSolveSelection 自动选中了它
  state.curve.name = 'saved copy'
  state.curve.points = [{ hz: 20, db: -3 }, { hz: 1000, db: 0 }]
  state.curve.selectedId = 'a'.repeat(64)
  state.curve.detail = detail({ group: 'front', points: state.curve.points, superseded_by: 'b'.repeat(64) })
  state.curve.maxBoostDb = DEFAULT_MAX_BOOST_DB
  const current = curveSummary({ id: 'b'.repeat(64), group: 'front', name: 'T445 draft current', superseded_by: null })
  const copy = curveSummary({ id: 'c'.repeat(64), group: 'front', name: 'saved copy', superseded_by: null })
  const { controller } = makeController(state, {
    createCurve: async (request) => detail({ id: copy.id, group: 'front', name: request.name, superseded_by: null }),
    updateCurve: async () => {
      throw new Error('a superseded version must not be updated through PUT')
    },
    listCurves: async () => emptyCurves({ total: 2, curves: [copy, current] })
  })
  const result = await controller.saveCurve()
  assert.ok(result.ok)
  assert.equal(state.curve.selectedId, copy.id, '保存后第 2 步选中的是新副本')
  assert.equal(state.solve.curveId, copy.id, 'T446：第 3 步求解选择必须跟随刚保存的当前副本，而不是旧当前版本')
  assert.equal(solveCurvesForGroup(state.curves?.curves ?? [], 'front').length, 2, '同组现在有两条当前版本')
  // 没有「选中的当前草案」且有多条当前版本时，加载列表不得替用户猜（保持未选，由 UI 禁用求解并提示选择）。
  state.curve.selectedId = null
  state.curve.detail = null
  state.solve.curveId = ''
  const reloaded = await controller.loadCurves()
  assert.ok(reloaded.ok)
  assert.equal(state.solve.curveId, '', '多条当前版本且未选中任何当前草案时不得自动选中')
})

/**
 * T447：用户在第 3 步显式选了另一条当前曲线后，切到第 4 步看对比再回第 3 步，
 * 选择必须保持原样；不得因为第 2 步仍选中着一条当前草案，就在每次 setStep(3|4) 时被覆盖回去。
 */
test('T447: explicit solve curve choice survives step 3→4→3 navigation', async () => {
  const state = createInitialCalibV3State()
  state.project = 'default'
  state.groups = groups()
  state.groupsPhase = 'ready'
  state.curve.group = 'front'
  state.solve.group = 'front'
  const current = curveSummary({ id: 'b'.repeat(64), group: 'front', name: 'original current', superseded_by: null })
  const copy = curveSummary({ id: 'c'.repeat(64), group: 'front', name: 'saved copy', superseded_by: null })
  state.curves = emptyCurves({ total: 2, curves: [copy, current] })
  state.curvesPhase = 'ready'
  state.curve.selectedId = copy.id
  state.curve.detail = detail({ id: copy.id, group: 'front', name: 'saved copy', superseded_by: null })
  const { controller } = makeController(state, {})
  controller.syncSolveSelection()
  assert.equal(state.solve.curveId, copy.id, 'T446：默认仍跟随第 2 步选中的当前副本')
  controller.setStep(3)
  controller.setSolveCurve(current.id)
  assert.equal(state.solve.curveId, current.id, 'T447：第 3 步显式选择原当前曲线')
  controller.setStep(4)
  assert.equal(state.solve.curveId, current.id, 'T447：切到第 4 步不得把显式选择重置回第 2 步当前草案')
  controller.setStep(3)
  assert.equal(state.solve.curveId, current.id, 'T447：回到第 3 步后显式选择必须仍在')
  // 若之后再明确切回副本，选择仍按用户操作生效。
  controller.setSolveCurve(copy.id)
  assert.equal(state.solve.curveId, copy.id)
  // 切组（换求解组）仍是显式重置：清空后按新组重算默认，不回退到旧组选择。
  controller.setSolveGroup('front')
  assert.equal(state.solve.group, 'front')
})

test('measurement polling shows real backend progress and loads report.json on success', async () => {
  const state = createInitialCalibV3State()
  state.audible = true
  state.project = 'default'
  state.channelsText = '0,1'
  const jobs: CalibrationJob[] = [
    job({ status: 'running', progress: 0.6 }),
    job({
      status: 'succeeded',
      progress: 1,
      step: null,
      artifacts: [
        { name: 'report.json', sha256: 'c'.repeat(64), bytes: 1234, content_type: 'application/json', downloadable: true }
      ]
    })
  ]
  let index = 0
  const { controller, scheduler } = makeController(state, {
    createMeasureJob: async () => ({ job_id: 'job-0001', location: '/api/calibration/jobs/job-0001', status: 'queued' }),
    getJob: async () => ({ schema: 'khaen-calibration-job/v1', job: jobs[Math.min(index, jobs.length - 1)], reasons: {} }),
    downloadArtifact: async () => artifact(JSON.stringify(report()))
  })
  const started = await controller.startMeasurement()
  assert.ok(started.ok)
  assert.equal(state.measure.polling, true)
  assert.equal(scheduler.pending(), 1)

  await controller.pollOnce('job-0001')
  assert.equal(state.measure.phase, 'running')
  assert.equal(state.measure.job?.progress, 0.6)
  assert.equal(scheduler.pending(), 1)

  index = 1
  await controller.pollOnce('job-0001')
  assert.equal(state.measure.phase, 'succeeded')
  assert.equal(state.measure.polling, false)
  assert.equal(state.measure.report?.captures[0].artifact, 'capture/ch0.wav')
  assert.equal(state.measure.report?.captures[0].sha256, 'c'.repeat(64))
  assert.equal(state.measure.reportNote, null)
})

test('measurement failure keeps daemon code/message and create not_wired is surfaced', async () => {
  const state = createInitialCalibV3State()
  state.audible = true
  // T380 默认闭环，闭环按通道逐个配平：不填通道本地就拦住了（走不到 daemon 失败路径）。
  state.channelsText = '0,1'
  const failed = job({ status: 'failed', progress: 1, error: { code: 'E_MEASURE_TOOL', message: 'systemctl stop khaen-rt-host cannot be executed: program not found' } })
  const { controller } = makeController(state, {
    createMeasureJob: async () => ({ job_id: 'job-0002', location: null, status: 'queued' }),
    getJob: async () => ({ schema: 'khaen-calibration-job/v1', job: failed, reasons: {} })
  })
  await controller.startMeasurement()
  await controller.pollOnce('job-0002')
  assert.equal(state.measure.phase, 'failed')
  assert.equal(state.measure.job?.error?.code, 'E_MEASURE_TOOL')
  assert.match(state.measure.job?.error?.message ?? '', /program not found/)

  const blocked = createInitialCalibV3State()
  blocked.audible = true
  blocked.channelsText = '0,1'
  const notWired = new ApiError({
    status: 503,
    code: 'not_wired',
    message: 'single_point_measure jobs are not wired to a measurement tool in this daemon configuration'
  })
  const { controller: controller2 } = makeController(blocked, {
    createMeasureJob: async () => {
      throw notWired
    }
  })
  const result = await controller2.startMeasurement()
  assert.equal(result.ok, false)
  assert.equal(blocked.measure.phase, 'failed')
  assert.equal(blocked.measure.jobError?.code, 'not_wired')
  assert.match(blocked.measure.jobError?.detail ?? '', /not wired/)
})

test('T452：测量新尝试先清旧 jobError；cancel 失败/重试清旧错且 clearMeasureError 不清 job/报告', async () => {
  const state = createInitialCalibV3State()
  state.audible = true
  state.channelsText = '0,1'
  const conflict = new ApiError({ status: 409, code: 'switch_busy', message: 'another calibration job is active: job-t452-fixture' })
  let createCalls = 0
  let cancelCalls = 0
  const { controller } = makeController(state, {
    createMeasureJob: async () => {
      createCalls += 1
      if (createCalls === 1) throw conflict
      return { job_id: 'job-t452', location: null, status: 'queued' }
    },
    getJob: async () => ({ schema: 'khaen-calibration-job/v1', job: job({ id: 'job-t452', status: cancelCalls === 0 ? 'running' : 'cancelled', progress: 0.5 }), reasons: {} }),
    cancelJob: async () => {
      cancelCalls += 1
      if (cancelCalls === 1) throw new ApiError({ status: 500, code: 'E_MEASURE_TOOL', message: 'cancel failed: simulated' })
      return { job_id: 'job-t452', status: 'cancelled' }
    }
  })
  const failed = await controller.startMeasurement()
  assert.equal(failed.ok, false)
  assert.equal(state.measure.jobError?.code, 'switch_busy')
  // 改草稿但仍不合法（清空必填通道）：发起新尝试时 store 必须先清旧 409，不能让它和新守卫错误一起显示。
  state.channelsText = ''
  const blocked = await controller.startMeasurement()
  assert.equal(blocked.ok, false)
  assert.equal(state.measure.jobError, null, 'T452：被本地守卫拦下的新尝试也必须先清旧 jobError')
  assert.equal(blocked.ok ? -1 : blocked.error.status, 0, 'T452：本地守卫错误 status=0（由视图本地兜底显示）')
  // 合法草稿重试成功 → 正在轮询；第一次取消失败写 jobError，第二次取消成功必须清掉上次取消失败。
  state.channelsText = '0,1'
  const created = await controller.startMeasurement()
  assert.equal(created.ok, true)
  assert.equal(state.measure.jobError, null)
  const cancelFailed = await controller.cancelMeasurement()
  assert.equal(cancelFailed.ok, false)
  assert.equal(state.measure.jobError?.code, 'E_MEASURE_TOOL')
  assert.match(state.measure.jobError?.detail ?? '', /cancel failed: simulated/)
  const cancelOk = await controller.cancelMeasurement()
  assert.equal(cancelOk.ok, true, 'T452：cancel 重试成功（成功前先清掉旧取消失败）')
  assert.equal(state.measure.jobError, null, 'T452：取消成功不得再残留上次 jobError')
  assert.equal(state.measure.phase, 'cancelled')
  assert.equal(state.measure.polling, false)
  // clearMeasureError 只清请求错误，不动当前 job 事实。
  const keptJob = state.measure.job
  state.measure.jobError = { category: 'server', status: 500, code: 'E_MEASURE_TOOL', i18nKey: 'error.calibration.invalidRequest', detail: 'old', retryable: false }
  controller.clearMeasureError()
  assert.equal(state.measure.jobError, null)
  assert.equal(state.measure.job, keptJob, 'T452：clearMeasureError 必须保留当前 job')
  assert.equal(state.measure.phase, 'cancelled', 'T452：clearMeasureError 不得重置 phase/报告')
})

/* ------------------------------------------------------ 第 3/4 步求解/应用 */

const CURVE_ID = 'a'.repeat(64)
const PLAN_SHA = '1'.repeat(64)
const GRAPH_ID = '0123456789abcdef'

function curveSummary(overrides: Partial<CalibV3CurveSummary> = {}): CalibV3CurveSummary {
  return { ...(detail() as CalibV3CurveSummary), ...overrides }
}

function solveJob(overrides: Record<string, unknown> = {}): CalibrationJob {
  return job({
    id: 'job-solve-1',
    kind: 'calibration_solve',
    status: 'running',
    step: 'solve_g',
    progress: 0.4,
    steps: [
      { name: 'validate', status: 'succeeded', started_at: null, finished_at: null, sha256: null, detail: null },
      { name: 'solve_g', status: 'running', started_at: null, finished_at: null, sha256: null, detail: null },
      { name: 'bundle', status: 'pending', started_at: null, finished_at: null, sha256: null, detail: null }
    ],
    artifacts: [
      { name: 'solution.json', sha256: '2'.repeat(64), bytes: 4096, content_type: 'application/json', downloadable: true },
      { name: 'report.json', sha256: '4'.repeat(64), bytes: 1024, content_type: 'application/json', downloadable: true }
    ],
    ...overrides
  })
}

function solveSummary(overrides: Partial<CalibV3SolveSummary> = {}): CalibV3SolveSummary {
  return {
    project: 'default',
    solution: { name: 'solution.json', artifact: 'projects/<project>/solution/solution.json', sha256: '2'.repeat(64) },
    plan: { name: 'plan.bin', artifact: 'projects/<project>/plan/plan.bin', sha256: PLAN_SHA, graph_id: GRAPH_ID },
    manifest_sha256: '3'.repeat(64),
    channels: [0, 1],
    admission_accepted: true,
    verdict: 'PREDICTED_ONLY',
    fit_warnings: 1,
    applied: false,
    note: 'predicted only',
    ...overrides
  }
}

/** solution.json 的**文件形状**（解析后的类型是 CalibV3Solution；这里直接给字节视图）。 */
function solutionFile(): Record<string, unknown> {
  return {
    schema: 'khaen-calibration-solution/v1',
    kind: 'calibration_solve',
    project: 'default',
    verdict: { status: 'PREDICTED_ONLY', applied: false, reason: 'predicted only' },
    not_applied: true,
    plan: {
      path: 'plan/plan.bin',
      sha256: PLAN_SHA,
      bytes: 2048,
      graph_id: GRAPH_ID,
      sample_rate_hz: 48000,
      block_size: 128,
      channels: 2,
      lanes: 2
    },
    channels: [
      {
        dac: 0,
        name: 'CH0',
        group: 'front',
        curve: CURVE_ID,
        peq: { band_count: 6, bands: [] },
        fit: { band_count: 6, headroom_db: 3.5, headroom_pass: true, modal_residual_after_p: { rms_after_db: 0.8, max_after_db: 1.9 } }
      }
    ],
    admission: { accepted: true, rejections: [] },
    fit: { peq_fit: 'khaen-peq-fit/v1', target_source: 'user_curve', warnings: ['boost limit near 150 Hz'] }
  }
}

function solveDetail(
  solveJobValue: CalibrationJob,
  extras: Partial<CalibV3SolveJobDetail['extras']> = {}
): CalibV3SolveJobDetail {
  return {
    response: { schema: 'khaen-calibration-job/v1', job: solveJobValue, reasons: {} },
    extras: {
      inputs_solve: {
        project: 'default',
        group_curves: { front: CURVE_ID },
        stimulus: null,
        block_size: null,
        channels: null
      },
      solve: null,
      apply_error: null,
      ...extras
    }
  }
}

function selectSolve(state: CalibV3State): void {
  state.solve.group = 'front'
  state.solve.curveId = CURVE_ID
  state.project = 'default'
}

/** T401：POST /api/model/calibration 的 200 合并回执（与 docs/API.md §7.6 同形）。 */
function mergedReceipt(overrides: Partial<CalibV3MergedApplyReceipt> = {}): CalibV3MergedApplyReceipt {
  return {
    ok: true,
    mode: 'merged',
    graph_id: 'e'.repeat(64),
    model_written: true,
    applied: {
      version: 4,
      config_version: 4,
      dac_channels: 8,
      apply_at: 11,
      latency: { total_ms: 1.25 },
      calibration: {
        used: true,
        session_id: 'cal-default-1',
        config_fingerprint: 'fnv1a64:abc',
        modal_bands: 3,
        lanes: [
          { index: 0, channel: 'motu:0', bands: 2 },
          { index: 7, channel: 'motu:7', bands: 1 }
        ],
        artifact_install: { sha256: 'f'.repeat(64), persisted: true }
      },
      modal_eq: { used: true, bands: 3, lanes: [0, 7] },
      artifact: {
        session_id: 'cal-default-1',
        sample_rate: 48000,
        config_fingerprint: 'fnv1a64:abc',
        solution_sha256: '9'.repeat(64),
        bands: 3,
        lanes: [0, 7],
        channels_without_bands: [3],
        artifact_sha256: 'f'.repeat(64),
        preview: { used: true }
      }
    },
    model_before: { version: 3, cells: 4, connected_cells: 4 },
    model_routing: { cells: 4, connected_cells: 4, folds_expected: 4, note: 'kept' },
    source: {
      kind: 'solve_job',
      job_id: 'job-solve-1',
      project: 'default',
      solution_path: 'projects/default/solution/solution.json',
      solution_sha256: '9'.repeat(64),
      runtime_source: 'rt-host-channels-status',
      runtime_sample_rate: 48000,
      runtime_lanes: 8
    },
    ...overrides
  }
}

test('buildSolveRequest validates group/curve/project locally (no doomed requests)', () => {
  assert.deepEqual(buildSolveRequest({ group: '', curveId: '', project: '' }), {
    ok: false,
    reasonKey: 'calibV3.step3.groupRequired'
  })
  assert.deepEqual(buildSolveRequest({ group: 'front', curveId: '', project: '' }), {
    ok: false,
    reasonKey: 'calibV3.step3.curveRequired'
  })
  assert.deepEqual(buildSolveRequest({ group: 'front', curveId: 'not-a-sha', project: '' }), {
    ok: false,
    reasonKey: 'calibV3.step3.curveIdInvalid'
  })
  assert.deepEqual(buildSolveRequest({ group: 'front', curveId: CURVE_ID, project: 'bad/project' }), {
    ok: false,
    reasonKey: 'calibV3.step1.projectInvalid'
  })
  assert.deepEqual(buildSolveRequest({ group: 'front', curveId: CURVE_ID, project: '' }), {
    ok: true,
    request: { kind: 'calibration_solve', inputs: { group_curves: { front: CURVE_ID } } }
  })
  assert.deepEqual(buildSolveRequest({ group: 'front', curveId: CURVE_ID, project: ' living-room ' }), {
    ok: true,
    request: { kind: 'calibration_solve', inputs: { project: 'living-room', group_curves: { front: CURVE_ID } } }
  })
})

test('solveCurvesForGroup keeps only the current version of that group', () => {
  const curves = [
    curveSummary({ id: 'b'.repeat(64), group: 'front', superseded_by: null }),
    curveSummary({ id: 'c'.repeat(64), group: 'front', superseded_by: 'd'.repeat(64) }),
    curveSummary({ id: 'e'.repeat(64), group: 'sub', superseded_by: null })
  ]
  assert.deepEqual(solveCurvesForGroup(curves, 'front').map((curve) => curve.id), ['b'.repeat(64)])
  assert.deepEqual(solveCurvesForGroup(curves, 'sub').map((curve) => curve.id), ['e'.repeat(64)])
  assert.deepEqual(solveCurvesForGroup(curves, ''), [])
})

test('startSolve polls the real job and loads solution.json on success', async () => {
  const state = createInitialCalibV3State()
  selectSolve(state)
  const downloaded: string[] = []
  let status: 'running' | 'succeeded' = 'running'
  const { controller, scheduler } = makeController(state, {
    createSolveJob: async () => ({ job_id: 'job-solve-1', location: null, status: 'queued' }),
    getSolveJob: async () => {
      if (status === 'running') return solveDetail(solveJob())
      return solveDetail(
        solveJob({ status: 'succeeded', step: null, progress: 1, steps: [], artifacts: [
          { name: 'solution.json', sha256: '2'.repeat(64), bytes: 4096, content_type: 'application/json', downloadable: true }
        ] }),
        { solve: solveSummary() }
      )
    },
    downloadArtifact: async (_jobId, name) => {
      downloaded.push(name)
      return artifact(JSON.stringify(solutionFile()))
    }
  })

  const started = await controller.startSolve()
  assert.ok(started.ok)
  assert.equal(state.solve.polling, true)
  assert.equal(state.solve.inputs, null)
  assert.equal(scheduler.pending(), 1)

  await controller.pollSolveOnce('job-solve-1')
  assert.equal(state.solve.phase, 'running')
  assert.equal(state.solve.job?.status, 'running')
  assert.equal(state.solve.summary, null)
  assert.equal(scheduler.pending(), 1)

  status = 'succeeded'
  await controller.pollSolveOnce('job-solve-1')
  assert.equal(state.solve.phase, 'succeeded')
  assert.equal(state.solve.polling, false)
  assert.equal(state.solve.summary?.plan.graph_id, GRAPH_ID)
  assert.equal(state.solve.summary?.admission_accepted, true)
  assert.deepEqual(downloaded, ['solution.json'])
  assert.equal(state.solve.solution?.channels.length, 1)
  assert.deepEqual(state.solve.solution?.fit_warnings, ['boost limit near 150 Hz'])
  assert.equal(state.solve.solutionNote, null)
  assert.equal(solveIsApplied(state.solve), false)
  assert.equal(solveHasApplicablePlan(state.solve), true)
})

test('a failed solve keeps the daemon code/message and reports the missing plan honestly', async () => {
  const state = createInitialCalibV3State()
  selectSolve(state)
  const { controller } = makeController(state, {
    createSolveJob: async () => ({ job_id: 'job-solve-2', location: null, status: 'queued' }),
    getSolveJob: async () =>
      solveDetail(
        solveJob({
          status: 'failed',
          progress: 1,
          step: null,
          artifacts: [],
          error: { code: 'E_SOLVE_MEASUREMENT', message: 'the project has no measurement index at projects/default/measurement/measurement.json' }
        })
      )
  })
  await controller.startSolve()
  await controller.pollSolveOnce('job-solve-2')
  assert.equal(state.solve.phase, 'failed')
  assert.equal(state.solve.job?.error?.code, 'E_SOLVE_MEASUREMENT')
  assert.match(state.solve.job?.error?.message ?? '', /measurement index/)
  assert.equal(state.solve.summary, null)
  assert.equal(state.solve.solution, null)
  assert.equal(state.solve.solutionNote, 'missing')
  assert.equal(solveIsApplied(state.solve), false)
  assert.equal(solveHasApplicablePlan(state.solve), false)
})

test('T450: changing solve curve/group clears a finished job error/result but keeps an active job', () => {
  const state = createInitialCalibV3State()
  state.groups = groups()
  state.groupsPhase = 'ready'
  state.curves = emptyCurves({ total: 2, curves: [curveSummary({ id: CURVE_ID, group: 'front', superseded_by: null }), curveSummary({ id: 'b'.repeat(64), group: 'front', superseded_by: null })] })
  state.curvesPhase = 'ready'
  selectSolve(state)
  const { controller } = makeController(state, {})
  state.solve.phase = 'failed'
  state.solve.jobError = { category: 'conflict', status: 409, code: 'switch_busy', i18nKey: 'error.calibration.invalidRequest', detail: 'another calibration job is active', retryable: true }
  state.solve.job = solveJob({ status: 'failed', error: { code: 'switch_busy', message: 'another calibration job is active' } })
  controller.setSolveCurve('b'.repeat(64))
  assert.equal(state.solve.curveId, 'b'.repeat(64))
  assert.equal(state.solve.jobError, null, 'T450：换曲线后旧 job 错误必须清掉')
  assert.equal(state.solve.job, null, 'T450：换曲线后旧 job 面板数据必须清掉')
  assert.equal(state.solve.phase, 'idle', 'T450：换曲线后求解阶段回到 idle')
  state.solve.phase = 'failed'
  state.solve.jobError = { category: 'conflict', status: 409, code: 'switch_busy', i18nKey: 'error.calibration.invalidRequest', detail: 'another calibration job is active', retryable: true }
  controller.setSolveGroup('all')
  assert.equal(state.solve.group, 'all')
  assert.equal(state.solve.jobError, null, 'T450：换组后旧 job 错误必须清掉')
  state.solve.polling = true
  state.solve.phase = 'running'
  state.solve.jobError = { category: 'conflict', status: 409, code: 'switch_busy', i18nKey: 'error.calibration.invalidRequest', detail: 'another calibration job is active', retryable: true }
  state.solve.job = solveJob({ status: 'running' })
  controller.setSolveCurve('b'.repeat(64))
  assert.equal(state.solve.curveId, 'b'.repeat(64))
  assert.notEqual(state.solve.jobError, null, 'T450：活动 job 期间换下拉不得清掉正在轮询的结果/错误')
  assert.notEqual(state.solve.job, null, 'T450：活动 job 期间保留 job 面板')
  state.solve.polling = false
})

test('applySolve (T401) sends the merged apply and maps its receipt', async () => {
  const state = createInitialCalibV3State()
  selectSolve(state)
  state.solve.phase = 'succeeded'
  state.solve.job = solveJob({ status: 'succeeded', step: null, progress: 1 })
  state.solve.summary = solveSummary()
  const mergedCalls: string[] = []
  let rawCalls = 0
  const { controller } = makeController(state, {
    applyMergedSolve: async (jobId) => {
      mergedCalls.push(jobId)
      return mergedReceipt()
    },
    applyJob: async () => {
      rawCalls += 1
      throw new Error('raw apply must not be called by the main path')
    },
    // 合并应用不动 job.apply_state：refresh 后仍按本次回执保持「已应用」。
    getSolveJob: async () => solveDetail(solveJob({ status: 'succeeded', step: null, progress: 1 }), { solve: solveSummary() })
  })
  const result = await controller.applySolve()
  assert.ok(result.ok)
  assert.deepEqual(mergedCalls, ['job-solve-1'])
  assert.equal(rawCalls, 0, '主路径不能发 raw apply')
  assert.equal(state.solve.applyReceipt?.stage, 'merged')
  assert.equal(state.solve.applyReceipt?.applied_version, 4)
  assert.equal(state.solve.applyReceipt?.previous_version, 3)
  assert.equal(state.solve.applyReceipt?.graph_id, 'e'.repeat(64))
  assert.equal(state.solve.applyReceipt?.readback_version, null)
  assert.equal(state.solve.applyReceipt?.sha256, null, '合并回执没有 plan sha，不拿产物 sha 冒充')
  assert.equal(state.solve.mergedReceipt?.applied.modal_eq?.bands, 3)
  assert.equal(state.solve.mergedReceipt?.model_routing?.cells, 4)
  assert.equal(state.solve.mergedReceipt?.model_routing?.folds_expected, 4)
  assert.equal(state.solve.applyFailureMode, null)
  // apply_at=11 是块号不是时刻：applied_at 保持 null，不把块号当时刻。
  assert.equal(state.solve.appliedAt, null)
  assert.equal(state.solve.applyFailure, null)
  assert.equal(solveIsApplied(state.solve), true)
  assert.equal(state.solve.job?.apply_state, null, '合并 apply 不回写 job.apply_state（daemon 事实）')
})

test('T456: a successful refresh clears the stale solve.jobError left by a failed read', async () => {
  const state = createInitialCalibV3State()
  selectSolve(state)
  state.solve.phase = 'succeeded'
  state.solve.job = solveJob({ status: 'succeeded', step: null, progress: 1 })
  state.solve.summary = solveSummary()
  let reads = 0
  const { controller } = makeController(state, {
    getSolveJob: async () => {
      reads += 1
      if (reads === 1) {
        throw new ApiError({ status: 503, code: 'overloaded', message: 'temporary solve read failure' })
      }
      return solveDetail(solveJob({ status: 'succeeded', step: null, progress: 1 }), { solve: solveSummary() })
    }
  })
  const failed = await controller.refreshSolveJob()
  assert.equal(failed.ok, false)
  assert.equal(state.solve.jobError?.code, 'overloaded')
  const recovered = await controller.refreshSolveJob()
  assert.equal(recovered.ok, true)
  assert.equal(state.solve.jobError, null, 'T456：刷新成功必须清掉上一轮读取失败留下的旧 jobError')
  assert.equal(state.solve.phase, 'succeeded')
})

test('T456: a successful poll clears the stale solve.jobError left by a failed read', async () => {
  const state = createInitialCalibV3State()
  selectSolve(state)
  state.solve.phase = 'failed'
  state.solve.job = solveJob({ status: 'running' })
  state.solve.jobError = {
    category: 'network',
    status: 503,
    code: 'overloaded',
    i18nKey: 'error.calibration.network',
    detail: 'temporary solve poll failure',
    retryable: true
  }
  const { controller } = makeController(state, {
    getSolveJob: async () => solveDetail(solveJob({ status: 'running' }))
  })
  await controller.pollSolveOnce('job-solve-1')
  assert.equal(state.solve.jobError, null, 'T456：轮询成功必须清掉上一轮读取失败留下的旧 jobError')
  assert.equal(state.solve.phase, 'running', '轮询读到 running 应恢复为 running（不能停在旧 failed）')
})

test('T457: a transient solve poll failure keeps polling and self-heals on the next read', async () => {
  const state = createInitialCalibV3State()
  selectSolve(state)
  let reads = 0
  let status: 'running' | 'succeeded' = 'running'
  const { controller, scheduler } = makeController(state, {
    createSolveJob: async () => ({ job_id: 'job-solve-1', location: null, status: 'queued' }),
    getSolveJob: async () => {
      reads += 1
      if (reads === 1) {
        throw new ApiError({ status: 503, code: 'overloaded', message: 'temporary solve poll failure' })
      }
      if (status === 'running') return solveDetail(solveJob())
      return solveDetail(
        solveJob({ status: 'succeeded', step: null, progress: 1, steps: [], artifacts: [
          { name: 'solution.json', sha256: '2'.repeat(64), bytes: 4096, content_type: 'application/json', downloadable: true }
        ] }),
        { solve: solveSummary() }
      )
    },
    downloadArtifact: async () => artifact(JSON.stringify(solutionFile()))
  })
  const started = await controller.startSolve()
  assert.ok(started.ok)
  assert.equal(scheduler.pending(), 1)
  await controller.pollSolveOnce('job-solve-1')
  assert.equal(state.solve.jobError?.code, 'overloaded')
  assert.equal(state.solve.polling, true, 'T457：瞬时读取失败不得停止轮询')
  assert.equal(state.solve.phase, 'running', 'T457：读取失败不能把仍在运行的求解标成 failed')
  assert.equal(scheduler.pending(), 1, 'T457：失败后必须继续排下一次读取')
  await controller.pollSolveOnce('job-solve-1')
  assert.equal(state.solve.jobError, null, 'T457：下一次读取成功必须清掉旧读取错误')
  assert.equal(state.solve.job?.status, 'running')
  assert.equal(state.solve.phase, 'running')
  assert.equal(scheduler.pending(), 1)
  status = 'succeeded'
  await controller.pollSolveOnce('job-solve-1')
  assert.equal(state.solve.phase, 'succeeded')
  assert.equal(state.solve.polling, false)
  assert.equal(state.solve.summary?.plan.graph_id, GRAPH_ID)
  assert.equal(state.solve.solution?.channels.length, 1)
})

test('T457: a first-poll network failure keeps the job id so cancel still works', async () => {
  const state = createInitialCalibV3State()
  selectSolve(state)
  let reads = 0
  const cancelled: string[] = []
  const { controller, scheduler } = makeController(state, {
    createSolveJob: async () => ({ job_id: 'job-solve-1', location: null, status: 'queued' }),
    getSolveJob: async () => {
      reads += 1
      if (reads === 1) throw new ApiError({ status: 0, code: 'network_error', message: 'daemon temporarily unreachable' })
      return solveDetail(solveJob({ status: 'cancelled', step: null, progress: null, steps: [] }))
    },
    cancelJob: async (jobId: string) => {
      cancelled.push(jobId)
    }
  })
  const started = await controller.startSolve()
  assert.ok(started.ok)
  await controller.pollSolveOnce('job-solve-1')
  assert.equal(state.solve.job, null, '首次读取失败时还没有 job detail')
  assert.equal(state.solve.polling, true, 'T457：首次读取瞬时失败仍必须保持轮询（不能丢掉刚创建的 job id）')
  assert.equal(state.solve.phase, 'running')
  assert.equal(scheduler.pending(), 1)
  const cancel = await controller.cancelSolve()
  assert.ok(cancel.ok)
  assert.deepEqual(cancelled, ['job-solve-1'], 'T457：轮询仍在，取消必须还能找到 job id')
  assert.equal(state.solve.phase, 'cancelled')
  assert.equal(state.solve.polling, false)
})

test('T457: a fatal solve read error stops polling instead of retrying forever', async () => {
  const state = createInitialCalibV3State()
  selectSolve(state)
  const { controller, scheduler } = makeController(state, {
    createSolveJob: async () => ({ job_id: 'job-solve-1', location: null, status: 'queued' }),
    getSolveJob: async () => {
      throw new ApiError({ status: 404, code: 'not_found', message: 'solve job no longer exists' })
    }
  })
  const started = await controller.startSolve()
  assert.ok(started.ok)
  await controller.pollSolveOnce('job-solve-1')
  assert.equal(state.solve.jobError?.category, 'not_found')
  assert.equal(state.solve.polling, false, 'T457：not_found 读取失败必须停止轮询')
  assert.equal(state.solve.phase, 'failed')
  assert.equal(scheduler.pending(), 0)
})

test('applyRawSolve failure keeps E_SOLVE_PLAN_MISMATCH code/message/details verbatim', async () => {
  const state = createInitialCalibV3State()
  selectSolve(state)
  state.solve.phase = 'succeeded'
  state.solve.job = solveJob({ status: 'succeeded', step: null, progress: 1 })
  state.solve.summary = solveSummary()
  const actual = '9'.repeat(64)
  const error = new ApiError({
    status: 409,
    code: 'E_SOLVE_PLAN_MISMATCH',
    message: 'plan sha256 mismatch: expected ' + PLAN_SHA + ', actual ' + actual,
    details: { step: 'plan_sha256', expected_sha256: PLAN_SHA, actual_sha256: actual, expected_bytes: 2048, actual_bytes: 2048 }
  })
  const { controller } = makeController(state, {
    applyJob: async () => {
      throw error
    },
    getSolveJob: async () =>
      solveDetail(
        solveJob({
          status: 'succeeded',
          step: null,
          progress: 1,
          apply: {
            state: 'not_applied',
            applied_version: null,
            previous_version: null,
            applied_at: null,
            plan_sha256: null,
            error: { code: 'E_SOLVE_PLAN_MISMATCH', message: error.message }
          }
        }),
        { solve: solveSummary(), apply_error: { code: 'E_SOLVE_PLAN_MISMATCH', message: error.message } }
      )
  })
  const result = await controller.applyRawSolve()
  assert.equal(result.ok, false)
  assert.equal(state.solve.applyFailure?.code, 'E_SOLVE_PLAN_MISMATCH')
  assert.equal(state.solve.applyFailure?.status, 409)
  assert.equal(state.solve.applyFailureMode, 'raw')
  assert.match(state.solve.applyFailure?.message ?? '', /expected .* actual/)
  assert.equal(state.solve.applyFailure?.details?.step, 'plan_sha256')
  assert.equal(state.solve.applyFailure?.details?.actual_sha256, actual)
  assert.equal(state.solve.applyReceipt, null)
  assert.equal(solveIsApplied(state.solve), false)
  assert.equal(state.solve.applyErrorPersisted?.code, 'E_SOLVE_PLAN_MISMATCH')
})

test('a prepare receipt is never treated as an applied plan', async () => {
  const state = createInitialCalibV3State()
  selectSolve(state)
  state.solve.phase = 'succeeded'
  state.solve.job = solveJob({ status: 'succeeded', step: null, progress: 1 })
  state.solve.summary = solveSummary()
  const { controller } = makeController(state, {
    applyJob: async () => ({
      kind: 'prepare',
      stage: 'prepare',
      job_id: 'job-solve-1',
      engine_token: 'token',
      plan_sha256: PLAN_SHA,
      previous_version: null,
      target_version: null,
      job: null,
      reasons: {},
      raw: {}
    }),
    getSolveJob: async () => solveDetail(solveJob({ status: 'succeeded', step: null, progress: 1 }), { solve: solveSummary() })
  })
  const result = await controller.applyRawSolve()
  assert.equal(result.ok, false)
  assert.equal(state.solve.applyReceipt, null)
  assert.equal(state.solve.applied, false)
  assert.equal(solveIsApplied(state.solve), false)
  assert.match(state.solve.applyFailure?.message ?? '', /not a commit receipt/)
  assert.equal(state.solve.applyFailureMode, 'raw')
})

/* ------------------------------------------- T454：合并已应用后 raw 失败不得抹掉回执/回滚 */

test('T454: raw apply failure after a merged apply keeps the merged receipt, applied state and rollback', async () => {
  const state = createInitialCalibV3State()
  selectSolve(state)
  state.solve.phase = 'succeeded'
  state.solve.job = solveJob({ status: 'succeeded', step: null, progress: 1 })
  state.solve.summary = solveSummary()
  const merged = mergedReceipt()
  let rawCalls = 0
  let rollbackCalls = 0
  const actual = '9'.repeat(64)
  const rawError = new ApiError({
    status: 409,
    code: 'E_SOLVE_PLAN_MISMATCH',
    message: 'plan sha256 mismatch: expected ' + PLAN_SHA + ', actual ' + actual,
    details: { step: 'plan_sha256', expected_sha256: PLAN_SHA, actual_sha256: actual }
  })
  const { controller } = makeController(state, {
    applyMergedSolve: async () => merged,
    applyJob: async () => {
      rawCalls += 1
      throw rawError
    },
    getSolveJob: async () => solveDetail(solveJob({ status: 'succeeded', step: null, progress: 1 }), { solve: solveSummary() }),
    rollbackJob: async (jobId) => {
      rollbackCalls += 1
      return {
        kind: 'rolled_back',
        stage: 'commit',
        rolled_back: true,
        job_id: jobId,
        restored_version: 3,
        applied_version: 4,
        graph_id: merged.graph_id,
        sha256: null,
        readback: { version: 3 },
        rolled_back_at: '2026-12-19T02:10:00Z',
        job: null,
        reasons: {}
      }
    }
  })
  const first = await controller.applySolve()
  assert.ok(first.ok, '前置：合并应用成功')
  const mergedBefore = state.solve.mergedReceipt
  const receiptBefore = state.solve.applyReceipt
  const appliedAtBefore = state.solve.appliedAt
  assert.equal(state.solve.applied, true)
  assert.equal(state.solve.job?.apply_state, null, '合并 apply 不回写 job.apply_state')

  const raw = await controller.applyRawSolve()
  assert.equal(raw.ok, false)
  assert.equal(rawCalls, 1)
  assert.equal(state.solve.applyFailureMode, 'raw')
  assert.equal(state.solve.applyFailure?.code, 'E_SOLVE_PLAN_MISMATCH')
  assert.equal(state.solve.applyFailure?.details?.step, 'plan_sha256')
  assert.equal(state.solve.mergedReceipt, mergedBefore, 'T454：raw 失败不得清掉仍在生效的合并回执')
  assert.equal(state.solve.applyReceipt, receiptBefore, 'T454：raw 失败不得丢失原合并应用回执')
  assert.equal(state.solve.applied, true, 'T454：raw 失败后仍为已应用（模型未被覆盖/回退）')
  assert.equal(state.solve.appliedAt, appliedAtBefore)
  assert.equal(solveIsApplied(state.solve), true, 'T454：回滚入口的条件必须保持为真')

  const rolled = await controller.rollbackSolve()
  assert.ok(rolled.ok, 'T454：raw 失败后用户仍能回滚上一次合并应用')
  assert.equal(rollbackCalls, 1)
  assert.equal(state.solve.applied, false)
  assert.equal(state.solve.mergedReceipt, null)
  assert.equal(state.solve.applyReceipt, null)
  assert.notEqual(state.solve.rollbackReceipt, null)
})

/** T455：合并已应用 → raw 失败留下 applyFailure → 回滚成功；旧 raw 失败必须随回滚清掉。 */
function mergedAppliedThenRawFailed(): { state: CalibV3State; controller: ReturnType<typeof makeController>['controller'] } {
  const state = createInitialCalibV3State()
  selectSolve(state)
  state.solve.phase = 'succeeded'
  state.solve.job = solveJob({ status: 'succeeded', step: null, progress: 1 })
  state.solve.summary = solveSummary()
  const { controller } = makeController(state, {
    applyMergedSolve: async () => mergedReceipt(),
    applyJob: async () => {
      throw new ApiError({
        status: 409,
        code: 'E_SOLVE_PLAN_MISMATCH',
        message: 'plan on disk does not match the solved plan',
        details: { expected_sha256: PLAN_SHA, actual_sha256: '9'.repeat(64) }
      })
    },
    getSolveJob: async () => solveDetail(solveJob({ status: 'succeeded', step: null, progress: 1 }), { solve: solveSummary() }),
    rollbackJob: async (jobId) => ({
      kind: 'rolled_back',
      stage: 'commit',
      rolled_back: true,
      job_id: jobId,
      restored_version: 3,
      applied_version: 4,
      graph_id: GRAPH_ID,
      sha256: null,
      readback: { version: 3 },
      rolled_back_at: '2026-12-19T02:25:00Z',
      job: null,
      reasons: {}
    })
  })
  return { state, controller }
}

test('T455: rollback success after a failed raw apply clears the old raw applyFailure', async () => {
  const { state, controller } = mergedAppliedThenRawFailed()
  const first = await controller.applySolve()
  assert.ok(first.ok)
  const raw = await controller.applyRawSolve()
  assert.equal(raw.ok, false)
  assert.equal(state.solve.applyFailureMode, 'raw', '前置：raw 失败提示已出现')
  assert.equal(state.solve.applyFailure?.code, 'E_SOLVE_PLAN_MISMATCH')

  const rolled = await controller.rollbackSolve()
  assert.ok(rolled.ok, 'raw 失败后仍可回滚前一轮合并应用')
  assert.notEqual(state.solve.rollbackReceipt, null)
  assert.equal(state.solve.applyFailure, null, 'T455：回滚成功必须清掉旧 raw applyFailure')
  assert.equal(state.solve.applyFailureMode, null, 'T455：回滚成功必须清掉旧 applyFailureMode')
  assert.equal(state.solve.applyErrorPersisted, null, 'T455：回滚成功必须清掉旧持久 apply 错误')
  assert.equal(state.solve.mergedReceipt, null)
  assert.equal(state.solve.applyReceipt, null)
  assert.equal(state.solve.applied, false)
})

test('T454: raw apply success after a merged apply replaces the merged receipt with the raw one', async () => {
  const state = createInitialCalibV3State()
  selectSolve(state)
  state.solve.phase = 'succeeded'
  state.solve.job = solveJob({ status: 'succeeded', step: null, progress: 1 })
  state.solve.summary = solveSummary()
  let rawCalls = 0
  const { controller } = makeController(state, {
    applyMergedSolve: async () => mergedReceipt(),
    applyJob: async (jobId) => {
      rawCalls += 1
      return {
        kind: 'applied',
        stage: 'single',
        applied: true,
        job_id: jobId,
        applied_version: 5,
        previous_version: 4,
        graph_id: GRAPH_ID,
        sha256: PLAN_SHA,
        snapshot: null,
        ack: null,
        readback: { version: 5 },
        applied_at: '2026-12-19T02:12:00Z',
        job: null,
        reasons: {}
      }
    },
    getSolveJob: async () => solveDetail(solveJob({ status: 'succeeded', step: null, progress: 1 }), { solve: solveSummary() })
  })
  const first = await controller.applySolve()
  assert.ok(first.ok)
  assert.notEqual(state.solve.mergedReceipt, null)

  const raw = await controller.applyRawSolve()
  assert.ok(raw.ok)
  assert.equal(rawCalls, 1)
  assert.equal(state.solve.mergedReceipt, null, 'T454：raw 成功后旧的合并回执必须消失')
  assert.equal(state.solve.applyReceipt?.stage, 'single')
  assert.equal(state.solve.applyReceipt?.applied_version, 5)
  assert.equal(state.solve.appliedAt, '2026-12-19T02:12:00Z')
  assert.equal(state.solve.applyFailure, null)
  assert.equal(state.solve.applyFailureMode, null)
})

/* ------------------------------------------------------------ 第 4 步回滚 */

/** 已应用状态（apply 之后）：solveIsApplied 为 true。 */
function appliedState(): CalibV3State {
  const state = createInitialCalibV3State()
  selectSolve(state)
  state.solve.phase = 'succeeded'
  state.solve.job = solveJob({ status: 'succeeded', step: null, progress: 1, apply_state: 'applied', applied_version: 2 })
  state.solve.summary = solveSummary({ applied: true })
  state.solve.applied = true
  state.solve.appliedAt = '2026-12-13T01:02:03Z'
  return state
}

test('rollbackSolve rolls back a committed apply and keeps the daemon receipt', async () => {
  const state = appliedState()
  state.solve.mergedReceipt = mergedReceipt()
  const rollbackCalls: string[] = []
  const { controller } = makeController(state, {
    rollbackJob: async (jobId) => {
      rollbackCalls.push(jobId)
      return {
        kind: 'rolled_back',
        stage: 'commit',
        rolled_back: true,
        job_id: jobId,
        restored_version: 1,
        applied_version: 2,
        graph_id: GRAPH_ID,
        sha256: PLAN_SHA,
        readback: { version: 1 },
        rolled_back_at: '2026-12-13T05:06:07Z',
        job: null,
        reasons: {}
      }
    },
    getSolveJob: async () =>
      solveDetail(solveJob({ status: 'succeeded', step: null, progress: 1 }), { solve: solveSummary() })
  })
  const result = await controller.rollbackSolve()
  assert.ok(result.ok)
  assert.deepEqual(rollbackCalls, ['job-solve-1'])
  assert.equal(state.solve.rollbackReceipt?.restored_version, 1)
  assert.equal(state.solve.rollbackReceipt?.applied_version, 2)
  assert.equal(state.solve.rollbackReceipt?.rolled_back_at, '2026-12-13T05:06:07Z')
  assert.equal(state.solve.rollbackReceipt?.readback_version, 1)
  // 回滚后 daemon 事实：不再生效，apply 回执作废。
  assert.equal(state.solve.applied, false)
  assert.equal(state.solve.appliedAt, null)
  assert.equal(state.solve.applyReceipt, null)
  assert.equal(state.solve.mergedReceipt, null, 'T453：回滚成功后旧合并应用回执必须清掉，不能同时显示已应用与已回滚')
  assert.equal(solveIsApplied(state.solve), false)
  assert.equal(state.solve.rollbackFailure, null)
})

test('T453：回滚后重新应用必须清掉上一轮回滚回执/失败，不能与新的已应用回执同时显示', async () => {
  const state = appliedState()
  state.solve.mergedReceipt = mergedReceipt()
  const { controller } = makeController(state, {
    rollbackJob: async (jobId) => ({
      kind: 'rolled_back',
      stage: 'commit',
      rolled_back: true,
      job_id: jobId,
      restored_version: 1,
      applied_version: 2,
      graph_id: GRAPH_ID,
      sha256: PLAN_SHA,
      readback: { version: 1 },
      rolled_back_at: '2026-12-13T05:06:07Z',
      job: null,
      reasons: {}
    }),
    applyMergedSolve: async () => mergedReceipt(),
    getSolveJob: async () =>
      solveDetail(solveJob({ status: 'succeeded', step: null, progress: 1 }), { solve: solveSummary() })
  })
  const rollback = await controller.rollbackSolve()
  assert.ok(rollback.ok)
  assert.equal(state.solve.mergedReceipt, null, 'T453：回滚成功后旧合并回执必须清掉')
  assert.equal(state.solve.applyReceipt, null, 'T453：回滚成功后旧 applyReceipt 必须清掉')
  assert.notEqual(state.solve.rollbackReceipt, null)
  // 模拟上一轮残留的回滚失败（例如 raw apply 挽救前）；新一轮应用开始/成功后旧失败必须消失。
  state.solve.rollbackFailure = {
    status: 409,
    code: 'rollback_unavailable',
    message: 'job has no rollback target: it was not applied',
    details: null
  }
  const reapply = await controller.applySolve()
  assert.ok(reapply.ok)
  assert.notEqual(state.solve.applyReceipt, null, 'T453：重新应用成功必须有新的 daemon 回执')
  assert.notEqual(state.solve.mergedReceipt, null, 'T453：重新应用成功必须保留新的合并回执')
  assert.equal(state.solve.rollbackReceipt, null, 'T453：重新应用后上一轮回滚回执必须清掉，不能与新的已应用回执同时显示')
  assert.equal(state.solve.rollbackFailure, null, 'T453：重新应用后上一轮回滚失败必须清掉')
})

test('rollback failure keeps the daemon code/message verbatim and does not pretend it rolled back', async () => {
  const state = appliedState()
  const error = new ApiError({
    status: 409,
    code: 'rollback_unavailable',
    message: 'job has no rollback target: it was not applied'
  })
  const { controller } = makeController(state, {
    rollbackJob: async () => {
      throw error
    },
    getSolveJob: async () =>
      solveDetail(
        solveJob({ status: 'succeeded', step: null, progress: 1, apply_state: 'applied', applied_version: 2 }),
        { solve: solveSummary({ applied: true }) }
      )
  })
  const result = await controller.rollbackSolve()
  assert.equal(result.ok, false)
  assert.equal(state.solve.rollbackFailure?.code, 'rollback_unavailable')
  assert.equal(state.solve.rollbackFailure?.status, 409)
  assert.match(state.solve.rollbackFailure?.message ?? '', /no rollback target/)
  assert.equal(state.solve.rollbackReceipt, null)
  // 失败不能把"已应用"改成"已回滚"。
  assert.equal(solveIsApplied(state.solve), true)
})

// T465：daemon 的 rollback commit 被拒绝（500 commit_rejected）时，合并应用仍在生效：
// 页面必须保留 mergedReceipt/已应用状态、不得伪造回滚回执，并原样显示 daemon code/message/status。
test('T465: merged rollback commit rejection keeps merged receipt and surfaces daemon code/message verbatim', async () => {
  const state = appliedState()
  state.solve.mergedReceipt = mergedReceipt()
  let rollbackCalls = 0
  const { controller } = makeController(state, {
    rollbackJob: async () => {
      rollbackCalls += 1
      throw new ApiError({
        status: 500,
        code: 'commit_rejected',
        message: 'the control plane refused the commit',
        details: { job_id: state.solve.job?.id ?? 'job-1' }
      })
    },
    getSolveJob: async () =>
      solveDetail(
        solveJob({ status: 'succeeded', step: null, progress: 1, apply_state: 'not_applied' }),
        { solve: solveSummary({ applied: false }) }
      )
  })
  const result = await controller.rollbackSolve()
  assert.equal(result.ok, false)
  assert.equal(rollbackCalls, 1, 'the rollback POST must be attempted exactly once')
  assert.equal(state.solve.rollbackFailure?.code, 'commit_rejected')
  assert.equal(state.solve.rollbackFailure?.status, 500)
  assert.equal(state.solve.rollbackFailure?.message, 'the control plane refused the commit')
  assert.equal(state.solve.rollbackReceipt, null, 'failed rollback must not fabricate a rolled_back receipt')
  assert.notEqual(state.solve.mergedReceipt, null, 'failed rollback leaves the merged plan in effect; keep its receipt')
  assert.equal(state.solve.applied, true)
  assert.equal(solveIsApplied(state.solve), true)
})

test('rollback is refused before anything is applied (no request sent)', async () => {
  const state = createInitialCalibV3State()
  selectSolve(state)
  state.solve.phase = 'succeeded'
  state.solve.job = solveJob({ status: 'succeeded', step: null, progress: 1 })
  state.solve.summary = solveSummary()
  let called = 0
  const { controller } = makeController(state, {
    rollbackJob: async () => {
      called += 1
      throw new Error('must not be called')
    }
  })
  const result = await controller.rollbackSolve()
  assert.equal(result.ok, false)
  assert.equal((result as { ok: false; error: { code: string } }).error.code, 'solve_not_applied')
  assert.equal(called, 0)
})

test('a prepare rollback receipt is never treated as rolled back', async () => {
  const state = appliedState()
  const { controller } = makeController(state, {
    rollbackJob: async () => ({
      kind: 'prepare',
      stage: 'prepare',
      job_id: 'job-solve-1',
      engine_token: 'token',
      plan_sha256: PLAN_SHA,
      previous_version: 2,
      target_version: 1,
      job: null,
      reasons: {},
      raw: {}
    }),
    getSolveJob: async () =>
      solveDetail(solveJob({ status: 'succeeded', step: null, progress: 1, apply_state: 'applied', applied_version: 2 }), {
        solve: solveSummary({ applied: true })
      })
  })
  const result = await controller.rollbackSolve()
  assert.equal(result.ok, false)
  assert.equal(state.solve.rollbackReceipt, null)
  assert.equal(solveIsApplied(state.solve), true)
  assert.match(state.solve.rollbackFailure?.message ?? '', /not a commit receipt/)
})


/* ------------------------------------------- T460：daemon 回读对 applied 事实的纠正 */

/** raw 已应用：job.apply_state=applied、summary.applied=true、本地 applied 与 raw 回执齐全。 */
function rawAppliedState(): CalibV3State {
  const state = appliedState()
  state.solve.appliedAt = '2026-12-19T02:00:00Z'
  state.solve.applyReceipt = {
    stage: 'single',
    applied_version: 2,
    previous_version: 1,
    graph_id: GRAPH_ID,
    sha256: PLAN_SHA,
    applied_at: '2026-12-19T02:00:00Z',
    readback_version: 2
  }
  return state
}

/** daemon 回读：这条 raw apply 已被回滚（job.apply_state=rolled_back、summary.applied=false）。 */
function rolledBackDetail(): CalibV3SolveJobDetail {
  return solveDetail(solveJob({ status: 'succeeded', step: null, progress: 1, apply_state: 'rolled_back', applied_version: 2 }), {
    solve: solveSummary({ applied: false })
  })
}

test('T460: refreshing a raw-applied job that daemon reports rolled_back clears applied state and stale receipt', async () => {
  const state = rawAppliedState()
  const { controller } = makeController(state, { getSolveJob: async () => rolledBackDetail() })
  const result = await controller.refreshSolveJob()
  assert.equal(result.ok, true)
  assert.equal(state.solve.job?.apply_state, 'rolled_back')
  assert.equal(state.solve.applied, false, "T460：daemon 已回滚时本地 applied 不得靠粘性 flag 继续为真")
  assert.equal(solveIsApplied(state.solve), false, "T460：solveIsApplied 必须跟随 daemon 的 rolled_back")
  assert.equal(state.solve.appliedAt, null, "T460：回滚后旧应用时刻必须清掉")
  assert.equal(state.solve.applyReceipt, null, "T460：回滚后旧 apply 回执不得继续展示")
})

test('T460: after daemon-side rollback is reconciled, the same job can be applied again and the merged result survives a stale rolled_back record', async () => {
  const state = rawAppliedState()
  const { controller } = makeController(state, {
    applyMergedSolve: async () => mergedReceipt(),
    getSolveJob: async () => rolledBackDetail()
  })
  assert.equal((await controller.refreshSolveJob()).ok, true)
  assert.equal(solveIsApplied(state.solve), false)
  const again = await controller.applySolve()
  assert.equal(again.ok, true, "T460：daemon 已回滚后同一 job 必须可重新应用，而不能被本地粘性 applied 永久挡住")
  assert.equal(state.solve.applied, true)
  assert.equal(solveIsApplied(state.solve), true)
  assert.notEqual(state.solve.mergedReceipt, null)
  assert.notEqual(state.solve.applyReceipt, null)
})

test('T460: a merged apply is not cleared by a stale rolled_back job record from an earlier raw apply', async () => {
  const state = createInitialCalibV3State()
  selectSolve(state)
  state.solve.phase = 'succeeded'
  state.solve.job = solveJob({ status: 'succeeded', step: null, progress: 1, apply_state: 'rolled_back', applied_version: 2 })
  state.solve.summary = solveSummary({ applied: false })
  const { controller } = makeController(state, {
    applyMergedSolve: async () => mergedReceipt(),
    getSolveJob: async () => rolledBackDetail()
  })
  const applied = await controller.applySolve()
  assert.equal(applied.ok, true)
  assert.notEqual(state.solve.mergedReceipt, null, "T460：合并应用成功必须保留 mergedReceipt")
  assert.equal(state.solve.applied, true, "T460：合并 apply 不回写 job.apply_state，旧的 rolled_back 记录不得清掉刚成功的合并应用")
  assert.equal(solveIsApplied(state.solve), true)
  assert.equal(state.solve.job?.apply_state, 'rolled_back')
})

test('T460: rollback failure reconciles to daemon rolled_back when the commit actually completed', async () => {
  const state = rawAppliedState()
  const { controller } = makeController(state, {
    rollbackJob: async () => {
      throw new ApiError({ status: 503, code: 'E_TEST_ROLLBACK_TIMEOUT', message: 'rollback response lost' })
    },
    getSolveJob: async () => rolledBackDetail()
  })
  const result = await controller.rollbackSolve()
  assert.equal(result.ok, false)
  assert.equal(state.solve.rollbackReceipt, null)
  assert.equal(state.solve.rollbackFailure?.code, 'E_TEST_ROLLBACK_TIMEOUT', 'T460：回执失败原文仍原样保留')
  assert.equal(state.solve.job?.apply_state, 'rolled_back')
  assert.equal(state.solve.applied, false, "T460：回滚请求失败但 daemon 已回滚时，applied 必须被回读纠正")
  assert.equal(solveIsApplied(state.solve), false)
  assert.equal(state.solve.appliedAt, null)
  assert.equal(state.solve.applyReceipt, null)
})

test('T460: rollback failure while daemon still reports applied keeps the raw receipt and applied state', async () => {
  const state = rawAppliedState()
  const { controller } = makeController(state, {
    rollbackJob: async () => {
      throw new ApiError({ status: 409, code: 'rollback_unavailable', message: 'rollback not committed' })
    },
    getSolveJob: async () => solveDetail(
      solveJob({ status: 'succeeded', step: null, progress: 1, apply_state: 'applied', applied_version: 2 }),
      { solve: solveSummary({ applied: true }) }
    )
  })
  const result = await controller.rollbackSolve()
  assert.equal(result.ok, false)
  assert.equal(state.solve.applied, true, "T460：daemon 仍报 applied 时不得误清 applied")
  assert.equal(solveIsApplied(state.solve), true)
  assert.notEqual(state.solve.applyReceipt, null, "T460：仍生效时 raw 回执保留")
  assert.equal(state.solve.appliedAt, '2026-12-19T02:00:00Z')
})

test('T460: merged apply stays applied across a failed rollback refresh carrying a stale rolled_back record', async () => {
  const state = createInitialCalibV3State()
  selectSolve(state)
  state.solve.phase = 'succeeded'
  state.solve.job = solveJob({ status: 'succeeded', step: null, progress: 1, apply_state: 'rolled_back', applied_version: 2 })
  state.solve.summary = solveSummary({ applied: false })
  const { controller } = makeController(state, {
    applyMergedSolve: async () => mergedReceipt(),
    rollbackJob: async () => {
      throw new ApiError({ status: 503, code: 'E_TEST_ROLLBACK_TIMEOUT', message: 'rollback response lost' })
    },
    getSolveJob: async () => rolledBackDetail()
  })
  assert.equal((await controller.applySolve()).ok, true)
  const rolled = await controller.rollbackSolve()
  assert.equal(rolled.ok, false)
  assert.equal(state.solve.applied, true, "T460：合并应用仍在生效（mergedReceipt 未作废），失败的 rollback 回读不得清掉它")
  assert.equal(solveIsApplied(state.solve), true)
  assert.notEqual(state.solve.mergedReceipt, null)
  assert.equal(state.solve.rollbackFailure?.code, 'E_TEST_ROLLBACK_TIMEOUT')
})
