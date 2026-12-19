/**
 * 四步校准页（/calibration，CalibrationViewV2）的**契约级路由 mock**。
 *
 * 为什么用 page.route 而不是改 scripts/mock-auth-server.mjs：
 *   - 写入范围只到 e2e/**，不改 webui/scripts（那是别的 agent 的范围）；
 *   - 路由拦截在浏览器侧生效，能精确控制「job 第几次轮询返回什么」，用来验进度/失败/取消三条路径。
 *
 * 全部按 **webui/src/api/calibV3.ts 的解析器** 形状构造（少字段 = 页面报 invalid_response，
 * 那本身是验收缺陷，所以这里必须严格对齐 daemon 的真实契约）：
 *   GET  /api/calibration/groups                       khaen-calibration-groups/v1
 *   GET  /api/calibration/target-curves                khaen-calibration-target-curves/v1
 *   POST /api/calibration/target-curves                khaen-calibration-target-curve/v1
 *   GET  /api/calibration/target-curves/{id}
 *   POST /api/calibration/jobs                         202 {ok,job_id,state,location}
 *   GET  /api/calibration/jobs/{id}                    khaen-calibration-job/v1 + inputs_solve/solve
 *   POST /api/calibration/jobs/{id}/cancel
 *   POST /api/calibration/jobs/{id}/apply | rollback
 *   POST /api/model/calibration                 合并 apply 主路径（T401；返回 mode:"merged" 回执）
 *   GET  /api/calibration/jobs/{id}/artifacts/{name}   report.json / solution.json
 *
 * 纪律：纯内存，不出声、不碰设备。
 */
import type { Page, Route } from '@playwright/test'

export type JobOutcome = 'succeeded' | 'failed' | 'cancelled'

export interface CalibMockOptions {
  /** 测量 job 的终态（默认 succeeded）。 */
  measureOutcome?: JobOutcome
  /** 求解 job 的终态（默认 succeeded）。 */
  solveOutcome?: JobOutcome
  /** apply 的响应：applied（默认）/ mismatch（409 calibration_fingerprint_mismatch）/ failure（500）。 */
  applyOutcome?: 'applied' | 'mismatch' | 'failure'
  /** 仅旧 raw apply（/jobs/{id}/apply）的响应；未指定时沿用 applyOutcome。用于「合并已应用后 raw 失败」场景。 */
  rawApplyOutcome?: 'applied' | 'mismatch' | 'failure'
  /** rollback 的响应：rolled_back（默认）/ failure（409）。 */
  rollbackOutcome?: 'rolled_back' | 'failure'
  /** 曲线保存时 daemon 是否拒绝（E_TARGET_CURVE_INVALID）。 */
  rejectCurveSave?: boolean
  /** 创建 job 时直接返回错误（验证错误展示）。 */
  rejectJobCreate?: { code: string; message: string; status?: number } | null
  /** report.json 产物是否缺失（job 成功但没有摘要 → 页面应显示「产物缺失」）。 */
  reportMissing?: boolean
  /** 每个 job 从创建到终态之间要经历几次 running 轮询（默认 1）。 */
  runningPolls?: number
}

export interface RecordedCall {
  method: string
  path: string
  body: string
  at: number
}

export interface CalibMock {
  calls: RecordedCall[]
  state: {
    measureJobId: string
    solveJobId: string
    measurePolls: number
    solvePolls: number
    solvedCurveId: string
    /** 运行态当前是否已应用（merged/raw 成功都会置 true；rollback 置 false）。 */
    applied: boolean
    /** T455：仅旧 raw apply 的 job 事实；merged apply 不回写 job.apply_state（daemon 事实）。 */
    rawApplied: boolean
    appliedVersion: number
    curves: Array<Record<string, unknown>>
  }
  callsTo(pathFragment: string): RecordedCall[]
  close(): Promise<void>
}

const CURVE_SCHEMA = 'khaen-calibration-target-curve/v1'
const CURVES_SCHEMA = 'khaen-calibration-target-curves/v1'
const GROUPS_SCHEMA = 'khaen-calibration-groups/v1'
const JOB_SCHEMA = 'khaen-calibration-job/v1'

const PROJECT = 'default'
const LAYOUT = '5.1'

/** 17 点固定网格（与 webui/src/components/calibration/calibV3Curve.ts 的 CURVE_GRID_HZ 同族）。 */
export const GRID_HZ = [20, 31.5, 50, 80, 125, 200, 315, 500, 630, 800, 1000, 1250, 1600, 2000, 3150, 5000, 8000, 12500, 20000]

export function hex64(seed: string): string {
  let out = ''
  for (let i = 0; i < 64; i += 1) {
    const code = seed.charCodeAt(i % seed.length) + i * 31
    out += (code % 16).toString(16)
  }
  return out
}

export const FLAT_CURVE_ID = hex64('flat-curve')
export const SOLVE_PLAN_SHA = hex64('solve-plan')
export const SOLVE_SOLUTION_SHA = hex64('solve-solution')
export const SOLVE_MANIFEST_SHA = hex64('solve-manifest')

function groupsPayload(): unknown {
  return {
    schema: GROUPS_SCHEMA,
    layout: LAYOUT,
    source: 'audio_profile',
    groups: [
      { id: 'all', roles: ['FL', 'FR', 'C', 'LFE', 'SL', 'SR'], channels: [0, 1, 2, 3, 4, 5], inherits: null },
      { id: 'front', roles: ['FL', 'FR', 'C'], channels: [0, 1, 2], inherits: 'all' },
      { id: 'sub', roles: ['LFE'], channels: [3], inherits: null }
    ],
    reasons: {}
  }
}

function curveSummary(overrides: Record<string, unknown>): Record<string, unknown> {
  const points = (overrides.points as Array<{ hz: number; db: number }> | undefined) ?? GRID_HZ.map((hz) => ({ hz, db: 0 }))
  return {
    id: FLAT_CURVE_ID,
    sha256: FLAT_CURVE_ID,
    created_at: '2026-12-13T01:02:03.000Z',
    updated_at: '2026-12-13T01:02:03.000Z',
    superseded_by: null,
    layout: LAYOUT,
    group: 'all',
    name: '平直',
    note: null,
    point_count: points.length,
    interpolation: 'log_linear',
    edge_policy: 'hold',
    normalization: 'reference_1khz',
    max_boost_db: 6,
    curtains: { lo_hz: 20, hi_hz: 20000 },
    coverage: { min_hz: 20, max_hz: 20000, covers_20_20k: true, at_20hz: 0, at_20khz: 0 },
    boost: { computed_db: 0, warning: false },
    points_sha256: hex64('points-flat'),
    family: 'user',
    source: 'user',
    base_id: null,
    points,
    ...overrides
  }
}

function curveDetail(overrides: Record<string, unknown>): unknown {
  return {
    schema: CURVE_SCHEMA,
    project: PROJECT,
    ...curveSummary(overrides),
    layout_current: LAYOUT,
    layout_matches_current: true,
    group_channels: [0, 1, 2, 3, 4, 5],
    normalization_offset_db: 0,
    reference_gain_db: 0,
    applied_offset_db: 0,
    reasons: {}
  }
}

function jobDetail(options: {
  id: string
  kind: string
  status: string
  progress: number | null
  step: string | null
  steps: Array<Record<string, unknown>>
  artifacts: Array<Record<string, unknown>>
  error?: { code: string; message: string } | null
  extras?: Record<string, unknown>
  applyState?: string
  appliedVersion?: number | null
}): unknown {
  const running = options.status === 'running' || options.status === 'queued'
  const job: Record<string, unknown> = {
    id: options.id,
    kind: options.kind,
    status: options.status,
    verdict: null,
    created_at: '2026-12-13T01:00:00.000Z',
    started_at: '2026-12-13T01:00:01.000Z',
    finished_at: running ? null : '2026-12-13T01:00:09.000Z',
    duration_ms: running ? null : 8000,
    progress: options.progress,
    step: options.step,
    engine: 'real',
    apply_state: options.applyState ?? 'not_applied',
    applied_version: options.appliedVersion ?? null,
    steps: options.steps,
    artifacts: options.artifacts,
    inputs: null,
    inputs_rt_host: null,
    result: null,
    error: options.error ?? null,
    reason: null,
    reasons: {}
  }
  return {
    ok: true,
    schema: JOB_SCHEMA,
    job,
    result: null,
    artifacts: options.artifacts,
    error: options.error ?? null,
    reasons: {},
    ...(options.extras ?? {})
  }
}

const MEASURE_STEPS_RUNNING = [
  { name: 'validate', status: 'succeeded', started_at: null, finished_at: null, sha256: null, detail: null },
  { name: 'sweep_capture', status: 'running', started_at: null, finished_at: null, sha256: null, detail: 'capturing sweep' },
  { name: 'record', status: 'pending', started_at: null, finished_at: null, sha256: null, detail: null },
  { name: 'bundle', status: 'pending', started_at: null, finished_at: null, sha256: null, detail: null }
]

const MEASURE_STEPS_DONE = [
  { name: 'validate', status: 'succeeded', started_at: null, finished_at: null, sha256: null, detail: null },
  { name: 'sweep_capture', status: 'succeeded', started_at: null, finished_at: null, sha256: null, detail: null },
  { name: 'record', status: 'succeeded', started_at: null, finished_at: null, sha256: null, detail: null },
  { name: 'bundle', status: 'succeeded', started_at: null, finished_at: null, sha256: null, detail: null }
]

const REPORT_ARTIFACT = { name: 'report.json', sha256: hex64('report'), bytes: 512, content_type: 'application/json', downloadable: true }
const SOLUTION_ARTIFACT = { name: 'solution.json', sha256: SOLVE_SOLUTION_SHA, bytes: 1024, content_type: 'application/json', downloadable: true }

function measureReport(jobId: string): unknown {
  return {
    schema: 'khaen-calibration-measure-report/v1',
    job_id: jobId,
    kind: 'single_point_measure',
    project: PROJECT,
    project_dir: 'projects/' + PROJECT,
    measurement_dir: 'projects/' + PROJECT + '/measurements/m-1',
    tool: 'khaen measure-worker',
    tool_version: '0.2.21',
    frames: 48000,
    total_bytes: 4096,
    points: 17,
    captures: [
      {
        channel: 0,
        sample_rate_hz: 48000,
        channels: 2,
        frames: 48000,
        recorded_unix: 1790000000,
        bytes: 2048,
        sha256: hex64('ir-0'),
        artifact: 'ir-0.wav'
      }
    ],
    verdict: null,
    applied: false
  }
}

function solveSummary(): Record<string, unknown> {
  return {
    project: PROJECT,
    solution: { name: 'solution.json', artifact: 'solution.json', sha256: SOLVE_SOLUTION_SHA },
    plan: { name: 'plan.bin', artifact: 'plan/plan.bin', sha256: SOLVE_PLAN_SHA, graph_id: 'graph-acc-1' },
    manifest_sha256: SOLVE_MANIFEST_SHA,
    channels: [0, 1, 2],
    admission_accepted: true,
    verdict: 'PREDICTED_ONLY',
    fit_warnings: 1,
    applied: false,
    note: 'predicted only'
  }
}

function solutionJson(): unknown {
  return {
    schema: 'khaen-calibration-solution/v1',
    project: PROJECT,
    verdict: { status: 'PREDICTED_ONLY' },
    not_applied: true,
    plan: {
      path: 'plan/plan.bin',
      sha256: SOLVE_PLAN_SHA,
      bytes: 4096,
      graph_id: 'graph-acc-1',
      sample_rate_hz: 48000,
      block_size: 480,
      channels: 6,
      lanes: 12
    },
    channels: [
      {
        dac: 0,
        name: 'FL',
        group: 'front',
        curve: FLAT_CURVE_ID,
        peq: { band_count: 7 },
        fit: { headroom_db: -3.5, headroom_pass: true, modal_residual_after_p: { rms_after_db: -1.25, max_after_db: 2.5 } }
      },
      {
        dac: 1,
        name: 'FR',
        group: 'front',
        curve: FLAT_CURVE_ID,
        peq: { band_count: 6 },
        fit: { headroom_db: -2.0, headroom_pass: true, modal_residual_after_p: { rms_after_db: -1.5, max_after_db: 3.0 } }
      }
    ],
    admission: { accepted: true, rejections: [] },
    fit: { warnings: ['channel 0: modal residual above target'] }
  }
}

function failure(status: number, code: string, message: string, details?: Record<string, unknown>): string {
  return JSON.stringify({ error: { code, message, ...(details ? { details } : {}) } })
}

/** 把 /api/calibration/... 的 pathname 拆成段（避免正则转义坑）。 */
function segments(pathname: string): string[] {
  return pathname.split('/').filter((part) => part.length > 0)
}

export async function installCalibV3Mock(page: Page, options: CalibMockOptions = {}): Promise<CalibMock> {
  const calls: RecordedCall[] = []
  const measureJobId = 'job-acc-measure-1'
  const solveJobId = 'job-acc-solve-1'
  const runningPolls = options.runningPolls ?? 1

  const state: CalibMock['state'] = {
    measureJobId,
    solveJobId,
    measurePolls: 0,
    solvePolls: 0,
    solvedCurveId: FLAT_CURVE_ID,
    applied: false,
    rawApplied: false,
    appliedVersion: 6,
    curves: [curveSummary({})]
  }

  const handler = async (route: Route): Promise<void> => {
    const request = route.request()
    const method = request.method()
    const url = new URL(request.url())
    const pathname = url.pathname
    const body = method === 'GET' || method === 'HEAD' ? '' : request.postData() ?? ''
    calls.push({ method, path: pathname + url.search, body, at: Date.now() })

    const json = async (status: number, payload: unknown): Promise<void> => {
      await route.fulfill({ status, contentType: 'application/json', body: JSON.stringify(payload) })
    }
    const fail = async (status: number, code: string, message: string, details?: Record<string, unknown>): Promise<void> => {
      await route.fulfill({ status, contentType: 'application/json', body: failure(status, code, message, details) })
    }

    const parts = segments(pathname)
    // ['api','calibration', ...rest]
    const rest = parts.slice(2)

    // ---- 组
    if (rest.length === 1 && rest[0] === 'groups' && method === 'GET') {
      await json(200, groupsPayload())
      return
    }

    // ---- 曲线
    if (rest.length === 1 && rest[0] === 'target-curves' && method === 'GET') {
      await json(200, {
        schema: CURVES_SCHEMA,
        project: PROJECT,
        total: state.curves.length,
        limit: 20,
        offset: 0,
        curves: state.curves,
        reasons: {}
      })
      return
    }
    if (rest.length === 1 && rest[0] === 'target-curves' && method === 'POST') {
      if (options.rejectCurveSave === true) {
        await fail(400, 'E_TARGET_CURVE_INVALID', 'target curve rejected by daemon', {
          reason: 'boost_exceeded',
          field: 'points[3].db',
          detail: 'requested boost 9.5 dB exceeds max_boost_db 6'
        })
        return
      }
      const parsed = JSON.parse(body) as { group?: string; points?: Array<{ hz: number; db: number }>; name?: string }
      const id = hex64('curve-' + String(state.curves.length + 1))
      const summary = curveSummary({
        id,
        sha256: id,
        group: parsed.group ?? 'all',
        name: parsed.name ?? null,
        points: parsed.points ?? GRID_HZ.map((hz) => ({ hz, db: 0 })),
        point_count: (parsed.points ?? GRID_HZ).length,
        updated_at: '2026-12-13T02:03:04.000Z'
      })
      state.curves = [summary, ...state.curves]
      state.solvedCurveId = id
      await json(201, curveDetail({ ...summary }))
      return
    }
    if (rest.length === 2 && rest[0] === 'target-curves' && method === 'GET') {
      const id = decodeURIComponent(rest[1] ?? '')
      const found = state.curves.find((curve) => curve.id === id)
      if (found === undefined) {
        await fail(404, 'not_found', 'no such curve')
        return
      }
      await json(200, curveDetail(found))
      return
    }
    if (rest.length === 2 && rest[0] === 'target-curves' && method === 'PUT') {
      const id = decodeURIComponent(rest[1] ?? '')
      const newId = hex64('curve-v2-' + id)
      const summary = curveSummary({ ...state.curves[0], id: newId, sha256: newId, updated_at: '2026-12-13T03:04:05.000Z' })
      state.curves = [summary, ...state.curves]
      await json(200, curveDetail(summary))
      return
    }
    if (rest.length === 2 && rest[0] === 'target-curves' && method === 'DELETE') {
      await route.fulfill({ status: 204, body: '' })
      return
    }

    // ---- 创建 job
    if (rest.length === 1 && rest[0] === 'jobs' && method === 'POST') {
      if (options.rejectJobCreate != null) {
        const rejected = options.rejectJobCreate
        await fail(rejected.status ?? 409, rejected.code, rejected.message)
        return
      }
      const parsed = JSON.parse(body) as { kind?: string }
      const id = parsed.kind === 'calibration_solve' ? solveJobId : measureJobId
      if (id === solveJobId) state.solvePolls = 0
      else state.measurePolls = 0
      await json(202, { ok: true, job_id: id, state: 'queued', location: '/api/calibration/jobs/' + id })
      return
    }

    // ---- job 子资源：/jobs/{id}/{action}
    if (rest.length === 3 && rest[0] === 'jobs' && rest[2] === 'cancel' && method === 'POST') {
      await json(200, { ok: true, job_id: rest[1], status: 'cancelled', state: 'cancelled' })
      return
    }
    if (rest.length === 3 && rest[0] === 'jobs' && rest[2] === 'apply' && method === 'POST') {
      const rawOutcome = options.rawApplyOutcome ?? options.applyOutcome
      if (rawOutcome === 'mismatch') {
        await fail(409, 'E_SOLVE_PLAN_MISMATCH', 'plan on disk does not match the solved plan', {
          expected_sha256: SOLVE_PLAN_SHA,
          actual_sha256: hex64('tampered-plan')
        })
        return
      }
      if (rawOutcome === 'failure') {
        await fail(500, 'E_CONTROL_UNAVAILABLE', 'control plane is not available on this host')
        return
      }
      state.applied = true
      state.rawApplied = true
      state.appliedVersion = 7
      await json(200, {
        ok: true,
        applied: true,
        job_id: solveJobId,
        stage: 'commit',
        applied_version: 7,
        previous_version: 6,
        graph_id: 'graph-acc-1',
        sha256: SOLVE_PLAN_SHA,
        snapshot: { version: 6, graph_id: 'graph-acc-0', sha256: hex64('old-plan') },
        ack: { synthetic: false, actual: true },
        readback: { version: 7, graph_id: 'graph-acc-1' },
        applied_at: '2026-12-13T04:05:06.000Z',
        reasons: {}
      })
      return
    }
    if (rest.length === 3 && rest[0] === 'jobs' && rest[2] === 'rollback' && method === 'POST') {
      if (options.rollbackOutcome === 'failure') {
        await fail(409, 'rollback_unavailable', 'job has no rollback target: it was not applied')
        return
      }
      state.applied = false
      state.rawApplied = false
      await json(200, {
        ok: true,
        rolled_back: true,
        job_id: solveJobId,
        stage: 'commit',
        restored_version: 6,
        applied_version: 7,
        graph_id: 'graph-acc-0',
        sha256: hex64('old-plan'),
        readback: { version: 6 },
        rolled_back_at: '2026-12-13T05:06:07.000Z',
        reasons: {}
      })
      return
    }

    // ---- 产物下载：/jobs/{id}/artifacts/{name}
    if (rest.length === 4 && rest[0] === 'jobs' && rest[2] === 'artifacts' && method === 'GET') {
      const name = decodeURIComponent(rest[3] ?? '')
      if (name === 'report.json') {
        if (options.reportMissing === true) {
          await fail(404, 'not_found', 'artifact not found')
          return
        }
        await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(measureReport(rest[1] ?? '')) })
        return
      }
      if (name === 'solution.json') {
        await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(solutionJson()) })
        return
      }
      await fail(404, 'not_found', 'artifact not found')
      return
    }

    // ---- job 详情
    if (rest.length === 2 && rest[0] === 'jobs' && method === 'GET') {
      const id = decodeURIComponent(rest[1] ?? '')
      if (id === measureJobId) {
        state.measurePolls += 1
        const outcome = options.measureOutcome ?? 'succeeded'
        if (outcome === 'cancelled') {
          await json(200, jobDetail({
            id, kind: 'single_point_measure', status: 'cancelled', progress: null, step: null,
            steps: MEASURE_STEPS_RUNNING, artifacts: []
          }))
          return
        }
        if (outcome === 'failed') {
          await json(200, jobDetail({
            id, kind: 'single_point_measure', status: 'failed', progress: 0.5, step: 'sweep_capture',
            steps: [
              { name: 'validate', status: 'succeeded', started_at: null, finished_at: null, sha256: null, detail: null },
              { name: 'sweep_capture', status: 'failed', started_at: null, finished_at: null, sha256: null, detail: 'mic capture timed out' },
              { name: 'record', status: 'skipped', started_at: null, finished_at: null, sha256: null, detail: null },
              { name: 'bundle', status: 'skipped', started_at: null, finished_at: null, sha256: null, detail: null }
            ],
            artifacts: [],
            error: { code: 'E_CAL_TIMEOUT', message: 'sweep capture did not finish within 30 minutes' }
          }))
          return
        }
        if (state.measurePolls <= runningPolls) {
          await json(200, jobDetail({
            id, kind: 'single_point_measure', status: 'running', progress: 0.4, step: 'sweep_capture',
            steps: MEASURE_STEPS_RUNNING, artifacts: []
          }))
          return
        }
        await json(200, jobDetail({
          id, kind: 'single_point_measure', status: 'succeeded', progress: 1, step: null,
          steps: MEASURE_STEPS_DONE, artifacts: [REPORT_ARTIFACT]
        }))
        return
      }
      if (id === solveJobId) {
        state.solvePolls += 1
        const outcome = options.solveOutcome ?? 'succeeded'
        const extrasRunning = {
          inputs_solve: { project: PROJECT, group_curves: { all: state.solvedCurveId }, stimulus: null, block_size: null, channels: null }
        }
        if (outcome === 'cancelled') {
          await json(200, jobDetail({
            id, kind: 'calibration_solve', status: 'cancelled', progress: null, step: null,
            steps: [{ name: 'load', status: 'cancelled', started_at: null, finished_at: null, sha256: null, detail: null }],
            artifacts: [], extras: extrasRunning
          }))
          return
        }
        if (outcome === 'failed') {
          await json(200, jobDetail({
            id, kind: 'calibration_solve', status: 'failed', progress: 0.3, step: 'fit',
            steps: [{ name: 'fit', status: 'failed', started_at: null, finished_at: null, sha256: null, detail: 'admission rejected' }],
            artifacts: [],
            error: { code: 'E_SOLVE_ADMISSION', message: 'admission rejected: boost budget exceeded on channel 0' },
            extras: extrasRunning
          }))
          return
        }
        if (state.solvePolls <= runningPolls) {
          await json(200, jobDetail({
            id, kind: 'calibration_solve', status: 'running', progress: 0.6, step: 'fit',
            steps: [
              { name: 'load', status: 'succeeded', started_at: null, finished_at: null, sha256: null, detail: null },
              { name: 'fit', status: 'running', started_at: null, finished_at: null, sha256: null, detail: null }
            ],
            artifacts: [], extras: extrasRunning
          }))
          return
        }
        const solve = solveSummary()
        // T455：只有 raw apply 才写 job.apply_state / summary.applied（与 daemon 的 apply_committed 一致）；
        // merged apply 只改运行态，不能把排障入口 raw apply 判成「已直接应用」而禁用。
        if (state.rawApplied) solve.applied = true
        await json(200, jobDetail({
          id, kind: 'calibration_solve', status: 'succeeded', progress: 1, step: null,
          steps: [
            { name: 'load', status: 'succeeded', started_at: null, finished_at: null, sha256: null, detail: null },
            { name: 'fit', status: 'succeeded', started_at: null, finished_at: null, sha256: null, detail: null }
          ],
          artifacts: [SOLUTION_ARTIFACT],
          applyState: state.rawApplied ? 'applied' : 'not_applied',
          appliedVersion: state.rawApplied ? state.appliedVersion : null,
          extras: { ...extrasRunning, solve }
        }))
        return
      }
      await fail(404, 'not_found', 'no such job')
      return
    }

    await fail(404, 'not_found', 'unmocked: ' + method + ' ' + pathname)
  }

 await page.route('**/api/calibration/**', handler)

  // T415：T401 起第 4 步主按钮走「合并 apply」POST /api/model/calibration {job}；
  // 旧 raw apply（/jobs/{id}/apply）只留给高级/排障入口。这里补齐 daemon 契约（docs/API.md §7.6），
  // 否则 acceptance-v2 的 apply/rollback 用例会拿到 unmocked 404 —— 那是测试夹具过期，不是页面回归。
  const mergedApplyHandler = async (route: Route): Promise<void> => {
    const request = route.request()
    const method = request.method()
    const url = new URL(request.url())
    const pathname = url.pathname
    if (method !== 'POST' || pathname !== '/api/model/calibration') {
      await route.fallback()
      return
    }
    const body = request.postData() ?? ''
    calls.push({ method, path: pathname, body, at: Date.now() })
    const json = async (status: number, payload: unknown): Promise<void> => {
      await route.fulfill({ status, contentType: 'application/json', body: JSON.stringify(payload) })
    }
    const fail = async (status: number, code: string, message: string, details?: Record<string, unknown>): Promise<void> => {
      await route.fulfill({ status, contentType: 'application/json', body: failure(status, code, message, details) })
    }
    if (options.applyOutcome === 'mismatch') {
      await fail(409, 'calibration_fingerprint_mismatch', 'the calibration artifact fingerprint does not match the current model (' + solveJobId + ')', {
        config_fingerprint: 'fnv1a64:mock-model',
        job_id: solveJobId,
        project: PROJECT,
        solution_sha256: SOLVE_PLAN_SHA
      })
      return
    }
    if (options.applyOutcome === 'failure') {
      await fail(500, 'E_CONTROL_UNAVAILABLE', 'control plane is not available on this host')
      return
    }
    state.applied = true
    state.appliedVersion = 7
    await json(200, {
      ok: true,
      mode: 'merged',
      graph_id: 'graph-acc-1',
      model_written: true,
      applied: {
        version: 7,
        config_version: 7,
        dac_channels: 8,
        apply_at: '2026-12-13T04:05:06.000Z',
        latency: {},
        calibration: {
          used: true,
          session_id: 'cal-acc-1',
          config_fingerprint: 'fnv1a64:mock-model',
          modal_bands: 2,
          lanes: [
            { index: 0, channel: 'motu:0', bands: 1 },
            { index: 1, channel: 'motu:1', bands: 1 }
          ],
          artifact_install: { sha256: SOLVE_PLAN_SHA, persisted: true }
        },
        modal_eq: { used: true, bands: 2, lanes: [0, 1] },
        artifact: {
          session_id: 'cal-acc-1',
          sample_rate: 48000,
          config_fingerprint: 'fnv1a64:mock-model',
          solution_sha256: SOLVE_PLAN_SHA,
          bands: 2,
          lanes: [0, 1],
          channels_without_bands: [],
          artifact_sha256: SOLVE_PLAN_SHA,
          preview: { used: true }
        }
      },
      model_before: { version: 6, cells: 4, connected_cells: 4 },
      model_routing: { cells: 4, connected_cells: 4, folds_expected: 4, note: 'mock' },
      source: {
        kind: 'solve_job',
        job_id: solveJobId,
        project: PROJECT,
        solution_path: '',
        solution_sha256: SOLVE_PLAN_SHA,
        runtime_source: 'mock',
        runtime_sample_rate: 48000,
        runtime_lanes: 8
      }
    })
  }
  await page.route('**/api/model/calibration**', mergedApplyHandler)

 return {
    calls,
    state,
    callsTo(pathFragment: string) {
      return calls.filter((call) => call.path.includes(pathFragment))
    },
   async close() {
     await page.unroute('**/api/calibration/**', handler)
      await page.unroute('**/api/model/calibration**', mergedApplyHandler)
   }
 }
}
