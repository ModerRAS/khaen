/**
 * 校准四步（V3）API 层测试：
 * - 组/曲线/测量报告解析（runtime 校验）
 * - 端点封装（请求体精确、查询参数、CSRF 头、错误 details.reason 原样保留）
 */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { ApiClient, ApiError } from '../src/api/client.ts'
import {
  CALIB_V3_GROUPS_SCHEMA,
  CALIB_V3_CURVES_SCHEMA,
  CALIB_V3_CURVE_SCHEMA,
  CALIB_V3_SOLVE_JOB_KIND,
  CALIB_V3_SOLUTION_SCHEMA,
  E_SOLVE_PLAN_MISMATCH,
  E_TARGET_CURVE_INVALID,
  curveRejection,
  daemonErrorFrom,
  findReportArtifact,
  parseCurvesResponse,
  parseCurveDetail,
  parseGroupsResponse,
  parseMeasureReport,
  parseSolution,
  parseSolveExtras,
  createCalibV3Api,
  type CalibV3CurveWriteRequest
} from '../src/api/calibV3.ts'
import { createRecordingFetch, jsonResponse } from '../scripts/mock-test-support.mjs'

function groupsBody(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    ok: true,
    schema: CALIB_V3_GROUPS_SCHEMA,
    layout: '4.1.2',
    source: 'audio_profile',
    groups: [
      { id: 'all', roles: ['L', 'R', 'C', 'Ls', 'Rs', 'Tfl', 'Tfr', 'LFE'], channels: [0, 1, 2, 3, 4, 5, 6, 7], inherits: null },
      { id: 'front', roles: ['L', 'R', 'C'], channels: [0, 1, 2], inherits: 'all' },
      { id: 'sub', roles: ['LFE'], channels: [7], inherits: 'all' }
    ],
    reasons: { layout: 'custom speakers are not counted in the layout label' },
    ...overrides
  }
}

function curveBody(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    ok: true,
    schema: CALIB_V3_CURVE_SCHEMA,
    project: 'default',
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
    name: 'front-night',
    note: null,
    points: [
      { hz: 20, db: -6 },
      { hz: 1000, db: 0 },
      { hz: 20000, db: -2 }
    ],
    point_count: 3,
    interpolation: 'log_frequency_linear',
    edge_policy: 'hold',
    normalization: 'ref_1k',
    normalization_offset_db: 0,
    reference_gain_db: 0,
    applied_offset_db: 0,
    coverage: { min_hz: 20, max_hz: 20000, covers_20_20k: true, at_20hz: -6, at_20khz: -2 },
    boost: { computed_db: 0, warning: false },
    max_boost_db: 6,
    curtains: null,
    points_sha256: 'b'.repeat(64),
    family: 'magnitude_only',
    source: 'user',
    base_id: null,
    reasons: {},
    ...overrides
  }
}

function reportBody(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    ok: true,
    schema: 'khaen-calibration-measure-report/v1',
    job_id: 'job-0001',
    kind: 'single_point_measure',
    project: 'default',
    project_dir: '/var/lib/khaen/projects/default',
    measurement_dir: '/var/lib/khaen/projects/default/measurement',
    tool: 'khaen-measure-worker',
    tool_version: '1',
    frames: 96000,
    total_bytes: 384044,
    points: 1,
    captures: [
      {
        channel: 0,
        sample_rate_hz: 48000,
        channels: 1,
        frames: 96000,
        recorded_unix: 1764600000,
        bytes: 384044,
        sha256: 'c'.repeat(64),
        artifact: 'capture/ch0.wav'
      }
    ],
    verdict: null,
    applied: false,
    ...overrides
  }
}

test('parseGroupsResponse keeps backend-derived groups and reasons verbatim', () => {
  const parsed = parseGroupsResponse(groupsBody())
  assert.equal(parsed.layout, '4.1.2')
  assert.equal(parsed.source, 'audio_profile')
  assert.deepEqual(parsed.groups.map((group) => group.id), ['all', 'front', 'sub'])
  assert.deepEqual(parsed.groups[1].channels, [0, 1, 2])
  assert.equal(parsed.reasons.layout, 'custom speakers are not counted in the layout label')
})

test('parseGroupsResponse accepts source=unavailable with no groups (no guessing)', () => {
  const parsed = parseGroupsResponse(groupsBody({ layout: null, source: 'unavailable', groups: [], reasons: { groups: 'no speaker role' } }))
  assert.equal(parsed.source, 'unavailable')
  assert.deepEqual(parsed.groups, [])
  assert.equal(parsed.reasons.groups, 'no speaker role')
})

test('parseGroupsResponse rejects malformed payloads with invalid_response', () => {
  for (const body of [
    { schema: 'wrong', layout: null, source: 'unavailable', groups: [], reasons: {} },
    { schema: CALIB_V3_GROUPS_SCHEMA, layout: null, source: 'unavailable', groups: 'nope', reasons: {} },
    { schema: CALIB_V3_GROUPS_SCHEMA, layout: null, source: 'unavailable', groups: [{ id: 'all' }], reasons: {} }
  ]) {
    assert.throws(
      () => parseGroupsResponse(body),
      (error: unknown) => error instanceof ApiError && error.code === 'invalid_response'
    )
  }
})

test('parseCurveDetail parses points and current-layout readback', () => {
  const parsed = parseCurveDetail(curveBody())
  assert.equal(parsed.id, 'a'.repeat(64))
  assert.equal(parsed.group, 'front')
  assert.equal(parsed.points.length, 3)
  assert.equal(parsed.layout_matches_current, true)
  assert.deepEqual(parsed.group_channels, [0, 1, 2])
  assert.equal(parsed.boost.computed_db, 0)
})

test('parseCurvesResponse reads summaries and total', () => {
  const summary = curveBody()
  delete summary.points
  const parsed = parseCurvesResponse({
    ok: true,
    schema: CALIB_V3_CURVES_SCHEMA,
    project: 'default',
    total: 1,
    limit: 20,
    offset: 0,
    curves: [summary],
    reasons: { curves: 'none yet' }
  })
  assert.equal(parsed.total, 1)
  assert.equal(parsed.curves[0].point_count, 3)
  assert.equal(parsed.reasons.curves, 'none yet')
})

test('parseMeasureReport exposes captures with channel/WAV/sha256, no invented fields', () => {
  const parsed = parseMeasureReport(reportBody())
  assert.equal(parsed.frames, 96000)
  assert.equal(parsed.captures.length, 1)
  assert.equal(parsed.captures[0].artifact, 'capture/ch0.wav')
  assert.equal(parsed.captures[0].sha256, 'c'.repeat(64))
  assert.equal(parsed.captures[0].channel, 0)
  assert.throws(
    () => parseMeasureReport(reportBody({ captures: null })),
    (error: unknown) => error instanceof ApiError && error.code === 'invalid_response'
  )
})

test('curveRejection exposes details.reason/field/detail verbatim', () => {
  const error = new ApiError({
    status: 400,
    code: E_TARGET_CURVE_INVALID,
    message: 'target curve rejected by the designer target rules (E_TGT_POINTS)',
    details: { reason: 'E_TGT_POINTS', field: 'points', detail: 'at least 2 points are required' }
  })
  const rejection = curveRejection(error)
  assert.notEqual(rejection, null)
  assert.equal(rejection?.code, E_TARGET_CURVE_INVALID)
  assert.equal(rejection?.reason, 'E_TGT_POINTS')
  assert.equal(rejection?.field, 'points')
  assert.equal(rejection?.detail, 'at least 2 points are required')
  assert.equal(curveRejection(new ApiError({ status: 500, code: 'boom', message: 'x' })), null)
})

test('findReportArtifact only accepts the report.json artifact name', () => {
  const job = {
    id: 'job-1',
    artifacts: [
      { name: 'capture-index.json', sha256: null, bytes: 10, content_type: null, downloadable: true },
      { name: 'report.json', sha256: 'd'.repeat(64), bytes: 20, content_type: 'application/json', downloadable: true }
    ]
  }
  const found = findReportArtifact(job as never)
  assert.equal(found?.name, 'report.json')
  assert.equal(found?.sha256, 'd'.repeat(64))
})

test('createCalibV3Api sends exact measure job body and CSRF header', async () => {
  const { fetch, calls } = createRecordingFetch((call) => {
    if (call.url.endsWith('/api/calibration/jobs')) {
      return jsonResponse(202, { ok: true, job_id: 'job-7', state: 'queued', location: '/api/calibration/jobs/job-7' })
    }
    return jsonResponse(404, { error: { code: 'not_found', message: 'no route' } })
  })
  const client = new ApiClient({ baseUrl: 'http://127.0.0.1:8799', fetchImpl: fetch, csrfToken: () => 'csrf-token' })
  const api = createCalibV3Api(client)
  const created = await api.createMeasureJob({
    kind: 'single_point_measure',
    inputs: { audible: true, project: 'living-room', channels: [0, 1], level_dbfs: -24, sample_rate_hz: 48000 }
  })
  assert.equal(created.job_id, 'job-7')
  const call = calls[0]
  assert.equal(call.method, 'POST')
  assert.equal(call.headers['X-KHAEN-CSRF'], 'csrf-token')
  assert.deepEqual(JSON.parse(String(call.body)), {
    kind: 'single_point_measure',
    inputs: { audible: true, project: 'living-room', channels: [0, 1], level_dbfs: -24, sample_rate_hz: 48000 }
  })
})

test('createCalibV3Api uses documented query/verbs for groups and curves', async () => {
  const seen: Array<{ method: string; url: string; body: string | undefined }> = []
  const { fetch } = createRecordingFetch((call) => {
    seen.push({ method: call.method, url: call.url, body: typeof call.body === 'string' ? call.body : undefined })
    if (call.url.includes('/api/calibration/groups')) return jsonResponse(200, groupsBody())
    if (call.method === 'GET' && call.url.includes('/target-curves?')) {
      return jsonResponse(200, {
        ok: true,
        schema: CALIB_V3_CURVES_SCHEMA,
        project: 'default',
        total: 0,
        limit: 20,
        offset: 0,
        curves: [],
        reasons: {}
      })
    }
    if (call.method === 'GET') return jsonResponse(200, curveBody())
    if (call.method === 'PUT') return jsonResponse(200, curveBody({ id: 'e'.repeat(64), superseded_from: 'a'.repeat(64) }))
    if (call.method === 'POST') return jsonResponse(201, curveBody())
    return new Response(null, { status: 204 })
  })
  const client = new ApiClient({ baseUrl: 'http://127.0.0.1:8799', fetchImpl: fetch, csrfToken: () => 'csrf-token' })
  const api = createCalibV3Api(client)

  await api.getGroups()
  await api.listCurves({ group: 'front', includeSuperseded: true, limit: 5 })
  const request: CalibV3CurveWriteRequest = { group: 'front', points: [{ hz: 20, db: 0 }, { hz: 20000, db: 0 }], max_boost_db: 6 }
  await api.createCurve(request)
  await api.updateCurve('a'.repeat(64), request)
  await api.deleteCurve('a'.repeat(64))

  assert.equal(seen[0].method, 'GET')
  assert.ok(seen[1].url.includes('/api/calibration/target-curves?'))
  assert.ok(seen[1].url.includes('group=front'))
  assert.ok(seen[1].url.includes('include_superseded=true'))
  assert.ok(seen[1].url.includes('limit=5'))
  assert.equal(seen[2].method, 'POST')
  assert.deepEqual(JSON.parse(seen[2].body ?? '{}'), request)
  assert.equal(seen[3].method, 'PUT')
  assert.ok(seen[3].url.endsWith('/api/calibration/target-curves/' + 'a'.repeat(64)))
  assert.equal(seen[4].method, 'DELETE')
})

/* ------------------------------------------------------------ 求解 job（T39） */

const PLAN_SHA = '1'.repeat(64)
const SOLUTION_SHA = '2'.repeat(64)
const MANIFEST_SHA = '3'.repeat(64)
const GRAPH_ID = '0123456789abcdef'
const CURVE_SHA = 'a'.repeat(64)

/** 求解成功的 GET /jobs/{id} 响应（daemon §7.3 实际形状）。 */
function solveDetailBody(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    ok: true,
    schema: 'khaen-calibration-job/v1',
    job: {
      id: 'job-solve-1',
      kind: CALIB_V3_SOLVE_JOB_KIND,
      status: 'succeeded',
      verdict: null,
      step: null,
      created_at: '2026-12-13T01:00:00.000Z',
      started_at: '2026-12-13T01:00:01.000Z',
      finished_at: '2026-12-13T01:00:02.000Z',
      progress: 1,
      steps: [
        { name: 'validate', status: 'succeeded', started_at: null, finished_at: null, sha256: null, detail: null },
        { name: 'solve_g', status: 'succeeded', started_at: null, finished_at: null, sha256: null, detail: null },
        { name: 'bundle', status: 'succeeded', started_at: null, finished_at: null, sha256: null, detail: null }
      ],
      artifacts: [
        { name: 'solution.json', sha256: SOLUTION_SHA, bytes: 4096, content_type: 'application/json', downloadable: true },
        { name: 'plan.bin', sha256: PLAN_SHA, bytes: 2048, content_type: 'application/octet-stream', downloadable: true },
        { name: 'report.json', sha256: '4'.repeat(64), bytes: 1024, content_type: 'application/json', downloadable: true }
      ],
      apply_state: 'not_applied',
      applied_version: null,
      applied: false,
      apply: { state: 'not_applied', applied_version: null, previous_version: null, applied_at: null, plan_sha256: null, error: null },
      inputs: null,
      result: null,
      error: null
    },
    inputs_solve: {
      project: 'default',
      group_curves: { front: CURVE_SHA },
      stimulus: null,
      block_size: null,
      channels: null
    },
    solve: {
      project: 'default',
      solution: { name: 'solution.json', artifact: 'projects/<project>/solution/solution.json', sha256: SOLUTION_SHA },
      plan: {
        name: 'plan.bin',
        artifact: 'projects/<project>/plan/plan.bin',
        sha256: PLAN_SHA,
        graph_id: GRAPH_ID
      },
      manifest_sha256: MANIFEST_SHA,
      channels: [0, 1, 2],
      admission_accepted: true,
      verdict: 'PREDICTED_ONLY',
      fit_warnings: 2,
      applied: false,
      note: 'PREDICTED_ONLY is not a measured PASS'
    },
    reasons: {},
    ...overrides
  }
}

/** 工程目录 solution.json 的实际形状（T28 写盘、T38 只读视图下载）。 */
function solutionBody(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    schema: CALIB_V3_SOLUTION_SCHEMA,
    kind: CALIB_V3_SOLVE_JOB_KIND,
    project: 'default',
    verdict: { status: 'PREDICTED_ONLY', applied: false, measured_pass: false, reason: 'predicted only' },
    not_applied: true,
    plan: {
      path: 'plan/plan.bin',
      sha256: PLAN_SHA,
      bytes: 2048,
      graph_id: GRAPH_ID,
      schema: 'khaen-plan/v3',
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
        curve: CURVE_SHA,
        peq: {
          band_count: 6,
          bands: [{ type: 'peq', freq_hz: 1000, q: 1.4, gain_db: -2.5, b: [1, 0, 0], a: [1, 0, 0] }]
        },
        fit: {
          band_count: 6,
          headroom_db: 3.5,
          headroom_pass: true,
          modal_residual_after_p: { rms_after_db: 0.8, max_after_db: 1.9 }
        }
      },
      {
        dac: 1,
        name: 'CH1',
        group: 'front',
        curve: CURVE_SHA,
        peq: { band_count: 4, bands: [] },
        fit: null
      }
    ],
    admission: { accepted: true, rejections: [], budget: { plan_bytes: 2048 } },
    fit: { peq_fit: 'khaen-peq-fit/v1', target_source: 'user_curve', require_design_quality: false, warnings: ['boost limit near 150 Hz', 'wide band residual 1.9 dB'] },
    ...overrides
  }
}

test('parseSolveExtras reads inputs_solve and the solve summary without inventing values', () => {
  const extras = parseSolveExtras(solveDetailBody())
  assert.equal(extras.inputs_solve?.project, 'default')
  assert.deepEqual(extras.inputs_solve?.group_curves, { front: CURVE_SHA })
  assert.equal(extras.inputs_solve?.stimulus, null)
  assert.equal(extras.inputs_solve?.block_size, null)
  assert.equal(extras.solve?.project, 'default')
  assert.equal(extras.solve?.plan.sha256, PLAN_SHA)
  assert.equal(extras.solve?.plan.graph_id, GRAPH_ID)
  assert.deepEqual(extras.solve?.channels, [0, 1, 2])
  assert.equal(extras.solve?.admission_accepted, true)
  assert.equal(extras.solve?.verdict, 'PREDICTED_ONLY')
  assert.equal(extras.solve?.fit_warnings, 2)
  assert.equal(extras.solve?.applied, false)
  assert.equal(extras.apply_error, null)
})

test('parseSolveExtras keeps a running job null (no solve summary yet) and reads job.apply.error', () => {
  const running = solveDetailBody()
  running.solve = null
  running.inputs_solve = null
  ;(running.job as Record<string, unknown>).status = 'running'
  ;(running.job as Record<string, unknown>).progress = 0.4
  const extras = parseSolveExtras(running)
  assert.equal(extras.solve, null)
  assert.equal(extras.inputs_solve, null)

  const failedApply = solveDetailBody()
  ;(failedApply.job as Record<string, unknown>).apply = {
    state: 'not_applied',
    applied_version: null,
    previous_version: null,
    applied_at: null,
    plan_sha256: null,
    error: { code: E_SOLVE_PLAN_MISMATCH, message: 'expected 1 actual 2' }
  }
  const failed = parseSolveExtras(failedApply)
  assert.equal(failed.apply_error?.code, E_SOLVE_PLAN_MISMATCH)
  assert.match(failed.apply_error?.message ?? '', /expected 1 actual 2/)
})

test('parseSolveExtras rejects type drift instead of coercing it', () => {
  const drift = solveDetailBody()
  ;(drift.solve as Record<string, unknown>).admission_accepted = 'yes'
  assert.throws(
    () => parseSolveExtras(drift),
    (error: unknown) => error instanceof ApiError && error.code === 'invalid_response'
  )
  const missing = solveDetailBody()
  delete (missing.solve as Record<string, unknown>).plan
  assert.throws(
    () => parseSolveExtras(missing),
    (error: unknown) => error instanceof ApiError && error.code === 'invalid_response'
  )
})

test('parseSolution reads plan identity, per-channel fit and fit warnings verbatim', () => {
  const solution = parseSolution(solutionBody())
  assert.equal(solution.schema, CALIB_V3_SOLUTION_SCHEMA)
  assert.equal(solution.project, 'default')
  assert.equal(solution.verdict_status, 'PREDICTED_ONLY')
  assert.equal(solution.not_applied, true)
  assert.equal(solution.plan.sha256, PLAN_SHA)
  assert.equal(solution.plan.bytes, 2048)
  assert.equal(solution.plan.graph_id, GRAPH_ID)
  assert.equal(solution.plan.lanes, 2)
  assert.equal(solution.channels.length, 2)
  assert.equal(solution.channels[0].dac, 0)
  assert.equal(solution.channels[0].band_count, 6)
  assert.equal(solution.channels[0].modal_rms_db, 0.8)
  assert.equal(solution.channels[0].headroom_pass, true)
  assert.equal(solution.channels[1].band_count, 4)
  assert.equal(solution.channels[1].headroom_db, null)
  assert.equal(solution.admission.accepted, true)
  assert.deepEqual(solution.fit_warnings, ['boost limit near 150 Hz', 'wide band residual 1.9 dB'])
})

test('parseSolution rejects an unknown schema and malformed admission', () => {
  assert.throws(
    () => parseSolution(solutionBody({ schema: 'khaen-plan/v3' })),
    (error: unknown) => error instanceof ApiError && error.code === 'invalid_response'
  )
  const drift = solutionBody()
  ;(drift.admission as Record<string, unknown>).accepted = 'true'
  assert.throws(
    () => parseSolution(drift),
    (error: unknown) => error instanceof ApiError && error.code === 'invalid_response'
  )
})

test('daemonErrorFrom keeps code/message/details verbatim and ignores non-API errors', () => {
  const error = new ApiError({
    status: 409,
    code: E_SOLVE_PLAN_MISMATCH,
    message: 'plan sha256 mismatch: expected ' + PLAN_SHA + ', actual ' + '9'.repeat(64),
    details: { step: 'plan_sha256', expected_sha256: PLAN_SHA, actual_sha256: '9'.repeat(64), expected_bytes: 2048, actual_bytes: 2048 }
  })
  const daemon = daemonErrorFrom(error)
  assert.equal(daemon?.status, 409)
  assert.equal(daemon?.code, E_SOLVE_PLAN_MISMATCH)
  assert.equal(daemon?.details?.step, 'plan_sha256')
  assert.equal(daemon?.details?.expected_sha256, PLAN_SHA)
  assert.equal(daemon?.details?.actual_sha256, '9'.repeat(64))
  assert.equal(daemonErrorFrom(new Error('boom')), null)
})

test('createCalibV3Api sends the exact solve job body (kind + group_curves) and CSRF header', async () => {
  const { fetch, calls } = createRecordingFetch((call) => {
    if (call.url.endsWith('/api/calibration/jobs')) {
      return jsonResponse(202, { ok: true, job_id: 'job-solve-9', state: 'queued', location: '/api/calibration/jobs/job-solve-9' })
    }
    return jsonResponse(404, { error: { code: 'not_found', message: 'no route' } })
  })
  const client = new ApiClient({ baseUrl: 'http://127.0.0.1:8799', fetchImpl: fetch, csrfToken: () => 'csrf-token' })
  const api = createCalibV3Api(client)
  const created = await api.createSolveJob({
    kind: CALIB_V3_SOLVE_JOB_KIND,
    inputs: { project: 'default', group_curves: { front: CURVE_SHA } }
  })
  assert.equal(created.job_id, 'job-solve-9')
  assert.equal(calls[0].method, 'POST')
  assert.equal(calls[0].headers['X-KHAEN-CSRF'], 'csrf-token')
  assert.deepEqual(JSON.parse(String(calls[0].body)), {
    kind: 'calibration_solve',
    inputs: { project: 'default', group_curves: { front: CURVE_SHA } }
  })
})

test('createCalibV3Api getSolveJob returns the job plus solve extras from one GET; applyJob POSTs {}', async () => {
  const seen: Array<{ method: string; url: string; body: string | undefined }> = []
  const { fetch } = createRecordingFetch((call) => {
    seen.push({ method: call.method, url: call.url, body: typeof call.body === 'string' ? call.body : undefined })
    if (call.method === 'GET') return jsonResponse(200, solveDetailBody())
    return jsonResponse(200, {
      applied: true,
      job_id: 'job-solve-1',
      applied_version: 2,
      graph_id: GRAPH_ID,
      sha256: PLAN_SHA,
      snapshot: { version: null, graph_id: null, sha256: null },
      ack: { synthetic: false, actual: true },
      readback: { version: 2 },
      applied_at: '2026-12-13T01:02:03Z',
      reasons: {}
    })
  })
  const client = new ApiClient({ baseUrl: 'http://127.0.0.1:8799', fetchImpl: fetch, csrfToken: () => 'csrf-token' })
  const api = createCalibV3Api(client)
  const detail = await api.getSolveJob('job-solve-1')
  assert.equal(detail.response.job.id, 'job-solve-1')
  assert.equal(detail.response.job.apply_state, 'not_applied')
  assert.equal(detail.extras.solve?.plan.graph_id, GRAPH_ID)
  assert.equal(seen[0].method, 'GET')
  assert.ok(seen[0].url.endsWith('/api/calibration/jobs/job-solve-1'))

  const outcome = await api.applyJob('job-solve-1')
  assert.equal(outcome.kind, 'applied')
  assert.equal(seen[1].method, 'POST')
  assert.ok(seen[1].url.endsWith('/api/calibration/jobs/job-solve-1/apply'))
  assert.deepEqual(JSON.parse(seen[1].body ?? '{}'), {})
})

