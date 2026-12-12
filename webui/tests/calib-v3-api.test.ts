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
  E_TARGET_CURVE_INVALID,
  curveRejection,
  findReportArtifact,
  parseCurvesResponse,
  parseCurveDetail,
  parseGroupsResponse,
  parseMeasureReport,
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
