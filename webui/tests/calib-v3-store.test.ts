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
  CalibV3CurvesResponse,
  CalibV3GroupsResponse,
  CalibV3MeasureReport
} from '../src/api/calibV3.ts'
import {
  buildMeasureRequest,
  createCalibV3Controller,
  createInitialCalibV3State,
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
    cancelJob: notImplemented,
    downloadArtifact: notImplemented,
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
    applied: false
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
