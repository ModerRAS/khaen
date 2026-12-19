/**
 * 第 2 步目标曲线的读取并发顺序（T459）：
 * - 组 / 曲线列表 / 单条详情各自用单调请求序号，只允许最新一次请求写 state；
 * - 换工程 / 勾选「显示被取代版本」时旧列表的慢成功或慢失败都不得覆盖新列表；
 * - 新建 / 重置 / 保存 / 删除是比在飞详情读取更新的用户意图，旧详情响应不得把草案改回去。
 */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { dirname, join } from 'node:path'
import { ApiError } from '../src/api/client.ts'
import type {
  CalibV3Api,
  CalibV3CurveDetail,
  CalibV3CurvesResponse,
  CalibV3GroupsResponse
} from '../src/api/calibV3.ts'
import {
  createCalibV3Controller,
  createInitialCalibV3State,
  type CalibV3State
} from '../src/stores/calibV3.ts'

const HERE = dirname(fileURLToPath(import.meta.url))
const WEBUI = join(HERE, '..')

function read(relative: string): string {
  return readFileSync(join(WEBUI, relative), 'utf8')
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

function groupsWith(channels: number[]): CalibV3GroupsResponse {
  return {
    schema: 'khaen-calibration-groups/v1',
    layout: '4.1.2',
    source: 'audio_profile',
    groups: [
      { id: 'all', roles: ['L', 'R', 'C'], channels, inherits: null },
      { id: 'front', roles: ['L', 'R', 'C'], channels, inherits: 'all' }
    ],
    reasons: {}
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

function fakeApi(overrides: Partial<CalibV3Api> = {}): CalibV3Api {
  const notImplemented = async (): Promise<never> => {
    throw new Error('not implemented in this test')
  }
  return {
    getGroups: async () => groupsWith([0, 1, 2]),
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

function stateWith(overrides: Partial<CalibV3State> = {}): CalibV3State {
  return { ...createInitialCalibV3State(), ...overrides }
}

function make(state: CalibV3State, api: Partial<CalibV3Api>) {
  return createCalibV3Controller(state, { api: fakeApi(api) })
}

const ID_A = 'a'.repeat(64)
const ID_B = 'b'.repeat(64)
const ID_SAVED = 'c'.repeat(64)

test('T459: a slow older project curve list cannot overwrite the newer project list', async () => {
  const state = stateWith({ project: 'project-a' })
  const listA = deferred<CalibV3CurvesResponse>()
  const listB = deferred<CalibV3CurvesResponse>()
  const requested: string[] = []
  const controller = make(state, {
    listCurves: async (params) => {
      requested.push(params.project ?? '')
      if (params.project === 'project-a') return listA.promise
      if (params.project === 'project-b') return listB.promise
      throw new Error('unexpected project ' + String(params.project))
    }
  })
  const first = controller.loadCurves()
  state.project = 'project-b'
  const second = controller.loadCurves()
  listB.resolve(emptyCurves({ project: 'project-b', total: 7 }))
  const fresh = await second
  assert.equal(fresh.ok, true)
  listA.resolve(emptyCurves({ project: 'project-a', total: 3 }))
  const stale = await first
  assert.equal(stale.ok, false, "旧工程列表的慢成功不得算成功回执")
  assert.equal(stale.ok === false ? stale.error.code : '', 'curves_superseded')
  assert.equal(state.curves?.project, 'project-b', '旧工程响应不得把列表改回去')
  assert.equal(state.curves?.total, 7)
  assert.equal(state.curvesPhase, 'ready')
  assert.equal(state.curvesError, null)
  assert.deepEqual(requested, ['project-a', 'project-b'])
})

test('T459: a slow older project list failure cannot turn the newer project list into an error', async () => {
  const state = stateWith({ project: 'project-a' })
  const listA = deferred<CalibV3CurvesResponse>()
  const listB = deferred<CalibV3CurvesResponse>()
  const controller = make(state, {
    listCurves: async (params) => (params.project === 'project-a' ? listA.promise : listB.promise)
  })
  const first = controller.loadCurves()
  state.project = 'project-b'
  const second = controller.loadCurves()
  listB.resolve(emptyCurves({ project: 'project-b', total: 2 }))
  assert.equal((await second).ok, true)
  listA.reject(new ApiError({ status: 503, code: 'E_TEST_OLD_PROJECT', message: 'old project list failed' }))
  const stale = await first
  assert.equal(stale.ok, false)
  assert.equal(stale.ok === false ? stale.error.code : '', 'curves_superseded')
  assert.equal(state.curves?.project, 'project-b', '旧工程失败不得清掉新工程列表')
  assert.equal(state.curves?.total, 2)
  assert.equal(state.curvesPhase, 'ready')
  assert.equal(state.curvesError, null)
})

test('T459: toggling include-superseded quickly keeps the list from the latest toggle', async () => {
  const state = stateWith({ project: 'project-b' })
  const firstList = deferred<CalibV3CurvesResponse>()
  const secondList = deferred<CalibV3CurvesResponse>()
  let call = 0
  const controller = make(state, {
    listCurves: async () => (++call === 1 ? firstList.promise : secondList.promise)
  })
  const first = controller.setCurveListIncludeSuperseded(true)
  const second = controller.setCurveListIncludeSuperseded(false)
  secondList.resolve(emptyCurves({ project: 'project-b', total: 1 }))
  assert.equal((await second).ok, true)
  firstList.resolve(emptyCurves({ project: 'project-b', total: 99 }))
  const stale = await first
  assert.equal(stale.ok, false)
  assert.equal(stale.ok === false ? stale.error.code : '', 'curves_superseded')
  assert.equal(state.curvesIncludeSuperseded, false)
  assert.equal(state.curves?.total, 1)
  assert.equal(state.curvesPhase, 'ready')
})

test('T459: a slow older groups read cannot overwrite newer derived groups', async () => {
  const state = stateWith()
  const firstGroups = deferred<CalibV3GroupsResponse>()
  const secondGroups = deferred<CalibV3GroupsResponse>()
  let call = 0
  const controller = make(state, {
    getGroups: async () => (++call === 1 ? firstGroups.promise : secondGroups.promise)
  })
  const first = controller.loadGroups()
  const second = controller.loadGroups()
  secondGroups.resolve(groupsWith([0, 1, 2, 3]))
  assert.equal((await second).ok, true)
  firstGroups.resolve(groupsWith([0]))
  const stale = await first
  assert.equal(stale.ok, false)
  assert.equal(stale.ok === false ? stale.error.code : '', 'groups_superseded')
  assert.deepEqual(state.groups?.groups[0]?.channels, [0, 1, 2, 3], '旧组响应不得覆盖新组')
  assert.equal(state.groupsPhase, 'ready')
  assert.equal(state.groupsError, null)
})

test('T459: a slow older groups failure cannot mark the newer groups as failed', async () => {
  const state = stateWith()
  const firstGroups = deferred<CalibV3GroupsResponse>()
  const secondGroups = deferred<CalibV3GroupsResponse>()
  let call = 0
  const controller = make(state, {
    getGroups: async () => (++call === 1 ? firstGroups.promise : secondGroups.promise)
  })
  const first = controller.loadGroups()
  const second = controller.loadGroups()
  secondGroups.resolve(groupsWith([0, 1, 2, 3]))
  assert.equal((await second).ok, true)
  firstGroups.reject(new ApiError({ status: 500, code: 'E_TEST_OLD_GROUPS', message: 'old groups failed' }))
  const stale = await first
  assert.equal(stale.ok, false)
  assert.equal(stale.ok === false ? stale.error.code : '', 'groups_superseded')
  assert.deepEqual(state.groups?.groups[0]?.channels, [0, 1, 2, 3])
  assert.equal(state.groupsPhase, 'ready')
  assert.equal(state.groupsError, null)
})

test('T459: a slow older curve detail cannot overwrite the newer selected curve', async () => {
  const state = stateWith({ project: 'project-b' })
  const readA = deferred<CalibV3CurveDetail>()
  const readB = deferred<CalibV3CurveDetail>()
  const controller = make(state, {
    getCurve: async (id) => (id === ID_A ? readA.promise : readB.promise)
  })
  const first = controller.loadCurve(ID_A)
  const second = controller.loadCurve(ID_B)
  readB.resolve(detail({ id: ID_B, sha256: ID_B, name: 'B 曲线', points: [{ hz: 20, db: 6 }, { hz: 1000, db: 0 }] }))
  assert.equal((await second).ok, true)
  readA.resolve(detail({ id: ID_A, sha256: ID_A, name: 'A 曲线', points: [{ hz: 20, db: -9 }, { hz: 1000, db: -9 }] }))
  const stale = await first
  assert.equal(stale.ok, false, "被更新读取取代的旧详情不能当成功回执")
  assert.equal(stale.ok === false ? stale.error.code : '', 'curve_superseded')
  assert.equal(state.curve.selectedId, ID_B, "旧详情不得把已选曲线改回 A")
  assert.equal(state.curve.detail?.id, ID_B)
  assert.equal(state.curve.name, 'B 曲线')
  assert.equal(state.curve.points[0]?.db, 6)
})

test('T459: a slow older curve detail failure cannot overwrite the newer detail or set its error', async () => {
  const state = stateWith()
  const readA = deferred<CalibV3CurveDetail>()
  const readB = deferred<CalibV3CurveDetail>()
  const controller = make(state, {
    getCurve: async (id) => (id === ID_A ? readA.promise : readB.promise)
  })
  const first = controller.loadCurve(ID_A)
  const second = controller.loadCurve(ID_B)
  readB.resolve(detail({ id: ID_B, sha256: ID_B, name: 'B 曲线' }))
  assert.equal((await second).ok, true)
  readA.reject(new ApiError({ status: 500, code: 'E_TEST_OLD_DETAIL', message: 'old detail failed' }))
  const stale = await first
  assert.equal(stale.ok, false)
  assert.equal(stale.ok === false ? stale.error.code : '', 'curve_superseded')
  assert.equal(state.curve.selectedId, ID_B)
  assert.equal(state.curve.name, 'B 曲线')
  assert.equal(state.curve.error, null)
})

test('T459: a pending curve detail read from the old project cannot apply after the project changes', async () => {
  const state = stateWith({ project: 'project-a' })
  const pending = deferred<CalibV3CurveDetail>()
  const controller = make(state, { getCurve: async () => pending.promise })
  const old = controller.loadCurve(ID_A)
  state.project = 'project-b'
  pending.resolve(detail({ id: ID_A, sha256: ID_A, project: 'project-a', name: '旧工程曲线', points: [{ hz: 20, db: -8 }, { hz: 1000, db: 5 }] }))
  const stale = await old
  assert.equal(stale.ok, false)
  assert.equal(stale.ok === false ? stale.error.code : '', 'curve_superseded')
  assert.equal(state.curve.selectedId, null, '换工程后旧工程的详情不得被选中')
  assert.equal(state.curve.detail, null)
  assert.equal(state.curve.name, '')
})

test('T459: a pending old-project detail failure cannot set an error under the new project', async () => {
  const state = stateWith({ project: 'project-a' })
  const pending = deferred<CalibV3CurveDetail>()
  const controller = make(state, { getCurve: async () => pending.promise })
  const old = controller.loadCurve(ID_A)
  state.project = 'project-b'
  pending.reject(new ApiError({ status: 500, code: 'E_TEST_OLD_PROJECT_DETAIL', message: 'old project detail failed' }))
  const stale = await old
  assert.equal(stale.ok, false)
  assert.equal(stale.ok === false ? stale.error.code : '', 'curve_superseded')
  assert.equal(state.curve.error, null)
})

test('T459: newCurve invalidates a pending detail read so it cannot resurrect the old draft', async () => {
  const state = stateWith()
  const pending = deferred<CalibV3CurveDetail>()
  const controller = make(state, { getCurve: async () => pending.promise })
  const old = controller.loadCurve(ID_A)
  controller.newCurve()
  pending.resolve(detail({ id: ID_A, sha256: ID_A, name: '旧草案', points: [{ hz: 20, db: -8 }, { hz: 1000, db: 5 }] }))
  const stale = await old
  assert.equal(stale.ok, false)
  assert.equal(stale.ok === false ? stale.error.code : '', 'curve_superseded')
  assert.equal(state.curve.selectedId, null, "新建后旧详情不得重新选中曲线")
  assert.equal(state.curve.detail, null)
  assert.equal(state.curve.name, '')
})

test('T459: resetToFlat invalidates a pending detail read so it cannot undo the flat reset', async () => {
  const state = stateWith()
  const pending = deferred<CalibV3CurveDetail>()
  const controller = make(state, { getCurve: async () => pending.promise })
  const old = controller.loadCurve(ID_A)
  controller.resetToFlat()
  pending.resolve(detail({ id: ID_A, sha256: ID_A, points: [{ hz: 20, db: -7 }, { hz: 1000, db: 4 }] }))
  const stale = await old
  assert.equal(stale.ok, false)
  assert.equal(stale.ok === false ? stale.error.code : '', 'curve_superseded')
  assert.ok(state.curve.points.every((point) => point.db === 0), "重置为平坦后旧详情不得把非零增益写回来")
})

test('T459: saveCurve invalidates a pending detail read so the saved receipt remains current', async () => {
  const base = createInitialCalibV3State()
  const state = stateWith({ project: 'project-b', curve: { ...base.curve, group: 'front' } })
  const pending = deferred<CalibV3CurveDetail>()
  const controller = make(state, {
    getCurve: async () => pending.promise,
    createCurve: async () => detail({
      id: ID_SAVED,
      sha256: ID_SAVED,
      name: '保存后的曲线',
      points: [{ hz: 20, db: 3 }, { hz: 1000, db: 1 }]
    }),
    listCurves: async () => emptyCurves({ project: 'project-b' })
  })
  const old = controller.loadCurve(ID_A)
  const saved = await controller.saveCurve()
  assert.equal(saved.ok, true)
  pending.resolve(detail({ id: ID_A, sha256: ID_A, name: '旧草案', points: [{ hz: 20, db: -8 }, { hz: 1000, db: 5 }] }))
  const stale = await old
  assert.equal(stale.ok, false)
  assert.equal(stale.ok === false ? stale.error.code : '', 'curve_superseded')
  assert.equal(state.curve.selectedId, ID_SAVED, "保存回执不得被更早的详情读取覆盖")
  assert.equal(state.curve.name, '保存后的曲线')
  assert.equal(state.curve.points[0]?.db, 3)
})

test('T459: read-order guards cover groups, curves and detail; local draft actions invalidate pending reads', () => {
  const store = read('src/stores/calibV3.ts')
  assert.ok(store.includes('let groupsRequestSeq = 0'))
  assert.ok(store.includes('let curvesRequestSeq = 0'))
  assert.ok(store.includes('let curveDetailRequestSeq = 0'))
  const slice = (start: string, end: string): string => {
    const from = store.indexOf(start)
    const to = store.indexOf(end, from + start.length)
    assert.ok(from >= 0 && to > from, "missing function " + start)
    return store.slice(from, to)
  }
  const groupsFn = slice('async function loadGroups', 'async function loadCurves')
  assert.ok(groupsFn.includes('const seq = ++groupsRequestSeq'))
  assert.ok((groupsFn.match(/if \(seq !== groupsRequestSeq\)/g) ?? []).length >= 2, '组读取成功/失败都必须比较序号')
  assert.ok(groupsFn.includes('groups_superseded'))
  assert.ok(groupsFn.indexOf('if (seq !== groupsRequestSeq)') < groupsFn.indexOf('state.groups = response'), '组响应不得先写 state 再比较序号')
  const curvesFn = slice('async function loadCurves', 'async function setCurveListIncludeSuperseded')
  assert.ok(curvesFn.includes('const seq = ++curvesRequestSeq'))
  assert.ok((curvesFn.match(/if \(seq !== curvesRequestSeq\)/g) ?? []).length >= 2, '列表读取成功/失败都必须比较序号')
  assert.ok(curvesFn.includes('curves_superseded'))
  assert.ok(curvesFn.indexOf('if (seq !== curvesRequestSeq)') < curvesFn.indexOf('state.curves = response'), '列表响应不得先写 state 再比较序号')
  const detailFn = slice('async function loadCurve(', 'function newCurve()')
  assert.ok(detailFn.includes('const seq = ++curveDetailRequestSeq'))
  const detailGuard = 'if (seq !== curveDetailRequestSeq || normalizeProject(state.project) !== project)'
  assert.ok((detailFn.split(detailGuard).length - 1) >= 2, '详情读取成功/失败都必须比较序号并校验工程没变')
  assert.ok(detailFn.includes('curve_superseded'))
  assert.ok(detailFn.indexOf(detailGuard) >= 0 && detailFn.indexOf(detailGuard) < detailFn.indexOf('applyDetail(detail)'), '详情响应不得先 applyDetail 再比较序号/工程')
  for (const [name, next] of [['function newCurve()', 'function resetToFlat()'], ['function resetToFlat()', 'function selectGroup('], ['async function saveCurve()', 'async function deleteCurve()'], ['async function deleteCurve()', 'async function loadReport(']] as const) {
    const block = slice(name, next)
    assert.ok(block.includes('curveDetailRequestSeq += 1'), name + ' 必须作废在飞的旧详情读取')
  }
})

test('T459: no new visible error is introduced for superseded reads (view ignores superseded ok:false)', () => {
  const store = read('src/stores/calibV3.ts')
  assert.ok(store.includes("localError('curves_superseded', 'a newer target-curve list request replaced this one')"))
  const view = read('src/views/CalibrationViewV2.vue')
  assert.ok(view.includes('async function loadCurve(id: string): Promise<void>'))
  assert.ok(view.includes('if (result.ok) {'), '过期的 loadCurve 回执 ok:false，页面不弹成功或错误提示')
  assert.ok(!view.includes('curve_superseded'), '页面不需要也不应展示本地 superseded 码')
})
