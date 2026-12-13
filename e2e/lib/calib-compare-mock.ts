/**
 * 四步校准第 4 步「对比」端点（GET /api/calibration/compare）的**契约级路由 mock**。
 *
 * 为什么单独一个文件、且只拦 compare：
 *   - 已有的 e2e/lib/calib-mock.ts 覆盖 /api/calibration/** 的组/曲线/job（那份 mock 对本端点回
 *     404 unmocked）。本轮要验的是 T68 新增的对比视图，三曲线齐全 / 只有 measured / 失败响应这三种
 *     状态在真 daemon 上没法按需造出来，所以用 page.route 精确替换**这一个**端点；
 *   - 匹配模式是 '/api/calibration/compare' 前缀（比 calib-mock 的 '/api/calibration/' 前缀更具体），
 *     两套 mock 注册顺序无关、互不覆盖。
 *
 * 响应形状严格按 webui/src/api/calibV3.ts 的 parseCompareResponse()：缺字段/类型不符会让页面报
 * invalid_response，那本身就是验收缺陷（解析器比 mock 严是对的，mock 必须对齐 daemon 真实契约）。
 * 全部纯内存：不出声、不碰设备、不写盘。
 */
import type { Page, Route } from '@playwright/test'
import { hex64 } from './calib-mock'

export type CompareScenario =
  | 'full'
  | 'measured-only'
  | 'all-missing'

/** 失败响应（daemon 的 M1 错误体：{error:{code,message,details?}}）。 */
export interface CompareFailure {
  status: number
  code: string
  message: string
  details?: Record<string, unknown>
}

export interface CompareMockOptions {
  /** 三条曲线的可用情况（默认 full）。 */
  scenario?: CompareScenario
  /** 非空时每个请求都直接返回这个错误（验「失败时原样显示 code+message」）。 */
  failure?: CompareFailure | null
  project?: string
}

export interface CompareCall {
  path: string
  group: string
  at: number
}

export interface CompareMock {
  calls: CompareCall[]
  scenario(): CompareScenario
  setScenario(next: CompareScenario): void
  setFailure(next: CompareFailure | null): void
  close(): Promise<void>
}

const SCHEMA = 'khaen-calibration-compare/v1'
const LAYOUT = '5.1'
/** 与 daemon 的求解器同族的对数网格（点集只影响图上折线的点数，不参与任何判定）。 */
const GRID_HZ = [20, 50, 100, 200, 500, 1000, 2000, 5000, 10000, 20000]
const TARGET_CURVE_ID = hex64('target-curve-compare')

function gridPoints(offsetDb: number, swingDb: number): Array<{ hz: number; db: number }> {
  return GRID_HZ.map((hz, index) => ({
    hz,
    db: Number((offsetDb + (index % 3 === 0 ? swingDb : -swingDb / 2)).toFixed(3))
  }))
}

function measuredChannel(dac: number): Record<string, unknown> {
  const offset = dac === 0 ? 0 : dac === 1 ? 1.5 : -1.5
  const channelPoints = gridPoints(offset, 1.2)
  return {
    dac,
    point_count: channelPoints.length,
    freq_min_hz: 20,
    freq_max_hz: 20000,
    sample_rate_hz: 48000,
    response_sha256: hex64('measured-response-' + String(dac)),
    ir: {
      artifact: 'ir/ch' + String(dac) + '.f32',
      sha256: hex64('ir-' + String(dac)),
      frames: 48000,
      sample_rate_hz: 48000
    },
    points: channelPoints
  }
}

function measuredCurve(project: string): Record<string, unknown> {
  const channels = [0, 1, 2].map((dac) => measuredChannel(dac))
  return {
    source: 'projects/' + project + '/analysis/report.json -> analysis/ir/ch<N>.f32',
    unit: 'dB re 1 kHz',
    channel_count: channels.length,
    point_count: GRID_HZ.length,
    freq_min_hz: 20,
    freq_max_hz: 20000,
    sample_rate_hz: 48000,
    missing_channels: [],
    channels
  }
}

function predictedCurve(project: string, measured: Record<string, unknown>): Record<string, unknown> {
  const measuredChannels = measured.channels as Array<{ dac: number; points: Array<{ hz: number; db: number }> }>
  const channels = measuredChannels.map((channel) => {
    // predicted = measured + peq - peq(1kHz)：mock 里就表现为同一网格上 +0.7 dB。
    const channelPoints = channel.points.map((point) => ({ hz: point.hz, db: Number((point.db + 0.7).toFixed(3)) }))
    return {
      dac: channel.dac,
      point_count: channelPoints.length,
      freq_min_hz: 20,
      freq_max_hz: 20000,
      sample_rate_hz: 48000,
      peq_band_count: 7,
      fit: {
        modal_residual_after_p: { rms_after_db: -1.25, max_after_db: 2.5 },
        trim_db: 0,
        headroom_db: -3.5,
        headroom_pass: true
      },
      points: channelPoints
    }
  })
  return {
    source: 'projects/' + project + '/solution/solution.json + projects/' + project + '/analysis/report.json',
    basis: 'predicted(f) = measured(f) + peq(f) - peq(1 kHz)',
    anchor_hz: 1000,
    channel_count: channels.length,
    point_count: GRID_HZ.length,
    freq_min_hz: 20,
    freq_max_hz: 20000,
    solution: {
      path: 'solution/solution.json',
      sha256: hex64('solution'),
      plan_sha256: hex64('plan'),
      plan_graph_id: 'graph-acc-1',
      plan_sample_rate_hz: 48000,
      verdict: 'PREDICTED_ONLY'
    },
    channels
  }
}

function targetCurve(project: string, group: string): Record<string, unknown> {
  const targetPoints = GRID_HZ.map((hz, index) => ({
    hz,
    db: index === 0 ? 3 : index % 2 === 0 ? 1.5 : -1.5
  }))
  return {
    source: 'projects/' + project + '/targets/',
    curve_id: TARGET_CURVE_ID,
    sha256: TARGET_CURVE_ID,
    points_sha256: hex64('points-' + group),
    created_at: '2026-12-13T01:02:03.000Z',
    updated_at: '2026-12-13T01:02:03.000Z',
    superseded_by: null,
    layout: LAYOUT,
    group,
    name: 'mock target curve',
    note: null,
    interpolation: 'log_linear',
    edge_policy: 'hold',
    normalization: 'reference_1khz',
    reference_gain_db: 0,
    curtains: { lo_hz: 20, hi_hz: 20000 },
    point_count: targetPoints.length,
    freq_min_hz: 20,
    freq_max_hz: 20000,
    family: 'user',
    curve_source: 'user',
    points: targetPoints
  }
}

function summaryOf(channelCount: number): Record<string, unknown> {
  return { channel_count: channelCount, point_count: GRID_HZ.length, freq_min_hz: 20, freq_max_hz: 20000 }
}

function fullPayload(project: string, group: string): unknown {
  const measured = measuredCurve(project)
  const predicted = predictedCurve(project, measured)
  const target = targetCurve(project, group)
  return {
    ok: true,
    schema: SCHEMA,
    project,
    group,
    layout: LAYOUT,
    channels: [0, 1, 2],
    available: true,
    summary: { measured: summaryOf(3), target: summaryOf(1), predicted: summaryOf(3) },
    curves: { measured, target, predicted },
    reasons: {},
    reason_details: {},
    notes: ['predicted is a prediction: no remeasure, no holdout']
  }
}

function measuredOnlyPayload(project: string, group: string): unknown {
  return {
    ok: true,
    schema: SCHEMA,
    project,
    group,
    layout: LAYOUT,
    channels: [0, 1, 2],
    available: false,
    summary: { measured: summaryOf(3), target: null, predicted: null },
    curves: { measured: measuredCurve(project), target: null, predicted: null },
    // daemon 的 reasons 是 BTreeMap（按键排序），所以 predicted 在前、target 在后。
    reasons: { predicted: 'solution_missing', target: 'target_missing' },
    reason_details: {
      predicted: 'projects/' + project + '/solution/solution.json does not exist',
      target: 'projects/' + project + '/targets/ has no current curve for group ' + group
    },
    notes: ['missing curves stay null: the frontend fills nothing in']
  }
}

function allMissingPayload(project: string, group: string): unknown {
  return {
    ok: true,
    schema: SCHEMA,
    project,
    group,
    layout: LAYOUT,
    channels: [0, 1, 2],
    available: false,
    summary: { measured: null, target: null, predicted: null },
    curves: { measured: null, target: null, predicted: null },
    reasons: { measured: 'measurement_missing', predicted: 'predicted_needs_measured', target: 'target_missing' },
    reason_details: { measured: 'projects/' + project + '/measurements/ is empty' },
    notes: []
  }
}

export async function installCompareMock(page: Page, options: CompareMockOptions = {}): Promise<CompareMock> {
  const calls: CompareCall[] = []
  const project = options.project ?? 'default'
  let scenario: CompareScenario = options.scenario ?? 'full'
  let failure: CompareFailure | null = options.failure ?? null

  const handler = async (route: Route): Promise<void> => {
    const url = new URL(route.request().url())
    const group = url.searchParams.get('group') ?? 'all'
    calls.push({ path: url.pathname + url.search, group, at: Date.now() })
    if (failure !== null) {
      const body = JSON.stringify({
        error: {
          code: failure.code,
          message: failure.message,
          ...(failure.details === undefined ? {} : { details: failure.details })
        }
      })
      await route.fulfill({ status: failure.status, contentType: 'application/json', body })
      return
    }
    const payload =
      scenario === 'measured-only'
        ? measuredOnlyPayload(project, group)
        : scenario === 'all-missing'
          ? allMissingPayload(project, group)
          : fullPayload(project, group)
    await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(payload) })
  }

  await page.route('**/api/calibration/compare**', handler)

  return {
    calls,
    scenario: () => scenario,
    setScenario(next: CompareScenario): void {
      scenario = next
    },
    setFailure(next: CompareFailure | null): void {
      failure = next
    },
    async close(): Promise<void> {
      await page.unroute('**/api/calibration/compare**', handler)
    }
  }
}
