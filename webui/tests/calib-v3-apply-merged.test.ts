/**
 * T401：WebUI 校准第 4 步「安全的一步到位」回归。
 *
 * 背景：旧主按钮调 raw apply（POST /jobs/{id}/apply），会把 plan.bin 的 identity 路由推给引擎，
 * 覆盖 model 的设计路由/低音管理（2026-12-14 真机 apply 后只能立刻 rollback）。
 * 正确路径是 T374 的合并 apply：POST /api/model/calibration {job}，只把模态 EQ 合并进 model
 * 每 lane PEQ 并立即生效，路由/分频/低音管理保留。
 *
 * 本文件钉住：
 *  1) 合并回执解析/映射（fail-closed）+ 错误码 → 可读文案键；
 *  2) raw apply / 回滚的二次确认文案（raw 必须写明 identity 路由覆盖与低音管理丢失）；
 *  3) 新端点只经共享 ApiClient（自动带 CSRF），body 恰为 {"job": ...}；
 *  4) 五条源码守卫：主按钮→merged、raw apply 需确认、错误文案含新码、CSRF 走 client、无 /api 字面量。
 */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

import { ApiClient, ApiError } from '../src/api/client.ts'
import { createCalibV3Api } from '../src/api/calibV3.ts'
import type { CalibV3Api, CalibV3MergedApplyReceipt, CalibV3SolveJobDetail } from '../src/api/calibV3.ts'
import {
  APPLY_ERROR_TEXT_KEYS,
  E_CALIBRATION_ARTIFACT_NOT_MERGEABLE,
  E_CALIBRATION_DAC_OUT_OF_RANGE,
  E_CALIBRATION_FINGERPRINT_MISMATCH,
  E_CALIBRATION_JOB_NOT_SOLVE,
  E_CALIBRATION_MERGE_MISMATCH,
  E_CALIBRATION_SAMPLE_RATE_MISMATCH,
  E_CALIBRATION_SOLUTION_MISSING,
  E_JOB_NOT_SUCCEEDED,
  applyErrorTextKey,
  applyRawConfirm,
  applyRetryHintKey,
  applyRollbackConfirm,
  formatApplyAt,
  formatCalibrationLanes,
  formatChannelList,
  mergedApplySummary,
  mergedArtifactSha,
  mergedModalBands,
  mergedSolutionSha,
  parseMergedApplyReceipt
} from '../src/components/calibration/calibV3Apply.ts'
import type { ConfirmTranslate } from '../src/components/common/confirmGate.ts'
import { createCalibV3Controller, createInitialCalibV3State, type CalibV3State } from '../src/stores/calibV3.ts'
import zhCalibV3 from '../src/i18n/messages/calibV3.zh-CN.ts'
import enCalibV3 from '../src/i18n/messages/calibV3.en-US.ts'

const HERE = dirname(fileURLToPath(import.meta.url))
const WEBUI = join(HERE, '..')

function read(relativePath: string): string {
  return readFileSync(join(WEBUI, relativePath), 'utf8')
}

/** 取源码里的一个函数（从签名到配对的右花括号）。 */
function functionBody(source: string, signature: string): string {
  const start = source.indexOf(signature)
  assert.notEqual(start, -1, '源码里找不到 ' + signature)
  const braceStart = source.indexOf('{', start)
  assert.notEqual(braceStart, -1, signature + ' 没有函数体')
  let depth = 0
  for (let index = braceStart; index < source.length; index += 1) {
    const char = source[index]
    if (char === '{') depth += 1
    else if (char === '}') {
      depth -= 1
      if (depth === 0) return source.slice(start, index + 1)
    }
  }
  return assert.fail(signature + ' 的函数体没有闭合') as never
}

/** 与 vue-i18n 行为一致的极简 t()：按点分 key 取文案并替换 {参数}。 */
function makeT(messages: Record<string, unknown>): ConfirmTranslate {
  return (key: string, params?: Record<string, unknown>): string => {
    let node: unknown = messages
    for (const part of key.split('.')) {
      if (node === null || typeof node !== 'object') return key
      node = (node as Record<string, unknown>)[part]
    }
    if (typeof node !== 'string') return key
    if (params === undefined) return node
    return node.replace(/\{(\w+)\}/g, (_match: string, name: string) => String(params[name] ?? ''))
  }
}

const tZh = makeT(zhCalibV3 as unknown as Record<string, unknown>)
const tEn = makeT(enCalibV3 as unknown as Record<string, unknown>)

const GRAPH_ID = 'e'.repeat(64)
const ARTIFACT_SHA = 'f'.repeat(64)
const SOLUTION_SHA = '9'.repeat(64)

/** docs/API.md §7.6 的 200 合并回执（与 daemon 输出同形）。 */
function mergedReceiptBody(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    ok: true,
    mode: 'merged',
    graph_id: GRAPH_ID,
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
        artifact_install: { sha256: ARTIFACT_SHA, persisted: true }
      },
      modal_eq: { used: true, bands: 3, lanes: [0, 7] },
      artifact: {
        session_id: 'cal-default-1',
        sample_rate: 48000,
        config_fingerprint: 'fnv1a64:abc',
        solution_sha256: SOLUTION_SHA,
        bands: 3,
        lanes: [0, 7],
        channels_without_bands: [3],
        artifact_sha256: ARTIFACT_SHA,
        preview: { used: true }
      }
    },
    model_before: { version: 3, cells: 4, connected_cells: 4 },
    model_routing: { cells: 4, connected_cells: 4, folds_expected: 4, note: 'kept' },
    source: {
      kind: 'solve_job',
      job_id: 'job-0007',
      project: 'default',
      solution_path: 'projects/default/solution/solution.json',
      solution_sha256: SOLUTION_SHA,
      runtime_source: 'rt-host-channels-status',
      runtime_sample_rate: 48000,
      runtime_lanes: 8
    },
    ...overrides
  }
}

function mergedReceipt(): CalibV3MergedApplyReceipt {
  return parseMergedApplyReceipt(mergedReceiptBody())
}

/* ------------------------------------------------------------ 1) 回执解析/映射 */

test('parseMergedApplyReceipt maps the documented 200 merged receipt', () => {
  const receipt = mergedReceipt()
  assert.equal(receipt.ok, true)
  assert.equal(receipt.mode, 'merged')
  assert.equal(receipt.graph_id, GRAPH_ID)
  assert.equal(receipt.model_written, true)
  assert.equal(receipt.applied.version, 4)
  assert.equal(receipt.applied.config_version, 4)
  assert.equal(receipt.applied.dac_channels, 8)
  assert.equal(receipt.applied.apply_at, 11)
  assert.equal(receipt.applied.modal_eq?.used, true)
  assert.equal(receipt.applied.modal_eq?.bands, 3)
  assert.deepEqual(receipt.applied.modal_eq?.lanes, [0, 7])
  assert.equal(receipt.applied.calibration?.modal_bands, 3)
  assert.deepEqual(receipt.applied.calibration?.lanes, [
    { index: 0, channel: 'motu:0', bands: 2 },
    { index: 7, channel: 'motu:7', bands: 1 }
  ])
  assert.equal(receipt.applied.calibration?.artifact_install?.persisted, true)
  assert.equal(receipt.applied.artifact?.artifact_sha256, ARTIFACT_SHA)
  assert.equal(receipt.applied.artifact?.solution_sha256, SOLUTION_SHA)
  assert.deepEqual(receipt.applied.artifact?.channels_without_bands, [3])
  assert.deepEqual(receipt.model_before, { version: 3, cells: 4, connected_cells: 4 })
  assert.equal(receipt.model_routing?.cells, 4)
  assert.equal(receipt.model_routing?.connected_cells, 4)
  assert.equal(receipt.model_routing?.folds_expected, 4)
  assert.equal(receipt.source?.kind, 'solve_job')
  assert.equal(receipt.source?.job_id, 'job-0007')
  assert.equal(receipt.source?.runtime_lanes, 8)
})

test('parseMergedApplyReceipt is fail-closed: non-merged / malformed 200 is rejected', () => {
  const reject = (body: unknown, label: string): void => {
    assert.throws(
      () => parseMergedApplyReceipt(body),
      (error: unknown) => error instanceof ApiError && error.code === 'invalid_response',
      label
    )
  }
  reject(mergedReceiptBody({ mode: 'raw' }), 'mode must be merged')
  reject(mergedReceiptBody({ ok: false }), 'ok must be true')
  reject(mergedReceiptBody({ graph_id: '' }), 'graph_id must be non-empty')
  reject(mergedReceiptBody({ applied: null }), 'applied must be an object')
  reject(mergedReceiptBody({ model_written: 'yes' }), 'model_written must be boolean')
  const withoutRouting = mergedReceiptBody()
  delete withoutRouting.model_routing
  // 缺失 model_routing 时不伪造路由事实：允许为 null，但解析仍成功（页面显示未上报）。
  const parsed = parseMergedApplyReceipt(withoutRouting)
  assert.equal(parsed.model_routing, null)
})

test('merged receipt maps to the existing receipt shape and display helpers', () => {
  const receipt = mergedReceipt()
  const summary = mergedApplySummary(receipt)
  assert.equal(summary.stage, 'merged')
  assert.equal(summary.applied_version, 4)
  assert.equal(summary.previous_version, 3)
  assert.equal(summary.graph_id, GRAPH_ID)
  assert.equal(summary.sha256, null, '合并回执没有 plan sha，不能拿产物 sha 冒充')
  assert.equal(summary.applied_at, null, '块号 11 不是时刻，不能当时刻填')
  assert.equal(summary.readback_version, null)
  assert.equal(formatApplyAt(11), '11')
  assert.equal(formatApplyAt('next-block-boundary'), 'next-block-boundary')
  assert.equal(formatApplyAt(null), null)
  const withStringApplyAt = parseMergedApplyReceipt(
    mergedReceiptBody({
      applied: { ...(mergedReceiptBody().applied as Record<string, unknown>), apply_at: '2026-12-15T02:43:00Z' }
    })
  )
  assert.equal(mergedApplySummary(withStringApplyAt).applied_at, '2026-12-15T02:43:00Z')
  assert.equal(mergedModalBands(receipt), 3)
  assert.equal(mergedArtifactSha(receipt), ARTIFACT_SHA)
  assert.equal(mergedSolutionSha(receipt), SOLUTION_SHA)
  assert.equal(formatChannelList([0, 7]), '0, 7')
  assert.equal(formatChannelList([]), null)
  assert.equal(formatCalibrationLanes(receipt.applied.calibration?.lanes ?? []), '0×2, 7×1')
})

/* ------------------------------------------------------------ 2) 错误码 → 文案 */

const REQUIRED_NEW_CODES = [
  E_CALIBRATION_FINGERPRINT_MISMATCH,
  E_CALIBRATION_SAMPLE_RATE_MISMATCH,
  E_CALIBRATION_DAC_OUT_OF_RANGE,
  E_CALIBRATION_SOLUTION_MISSING,
  E_CALIBRATION_JOB_NOT_SOLVE,
  E_JOB_NOT_SUCCEEDED,
  E_CALIBRATION_MERGE_MISMATCH
] as const

test('every new stable error code has readable zh-CN and en-US copy', () => {
  const zhRoot = zhCalibV3 as unknown as Record<string, unknown>
  const enRoot = enCalibV3 as unknown as Record<string, unknown>
  for (const code of [...REQUIRED_NEW_CODES, E_CALIBRATION_ARTIFACT_NOT_MERGEABLE]) {
    const key = applyErrorTextKey(code)
    assert.notEqual(key, null, code + ' 必须映射到可读文案键')
    const zh = tZh(key as string)
    const en = tEn(key as string)
    assert.notEqual(zh, key, code + ' 缺少 zh-CN 文案')
    assert.notEqual(en, key, code + ' 缺少 en-US 文案')
    assert.ok(zh.length > 0 && en.length > 0)
    assert.notEqual(zh, en, code + ' 中英文案不能相同（缺一份）')
  }
  // 所有映射到的键在两种语言里都存在（i18n:check 之外再钉一次新码）。
  for (const [code, key] of Object.entries(APPLY_ERROR_TEXT_KEYS)) {
    assert.notEqual(tZh(key), key, 'zh-CN missing ' + key + ' (' + code + ')')
    assert.notEqual(tEn(key), key, 'en-US missing ' + key + ' (' + code + ')')
  }
  assert.ok(Object.keys(zhRoot).includes('calibV3'))
  assert.ok(Object.keys(enRoot).includes('calibV3'))
})

test('calibration_merge_mismatch tells the user to retry with the same job', () => {
  const key = applyErrorTextKey(E_CALIBRATION_MERGE_MISMATCH)
  assert.notEqual(key, null)
  assert.match(tZh(key as string), /同一 job/)
  assert.match(tEn(key as string), /same job/i)
  assert.equal(applyRetryHintKey(E_CALIBRATION_MERGE_MISMATCH), 'calibV3.step4.retrySameJobHint')
  assert.match(tZh('calibV3.step4.retrySameJobHint'), /同一 job/)
  assert.match(tEn('calibV3.step4.retrySameJobHint'), /same job/i)
  assert.equal(applyErrorTextKey('some_unknown_code'), null, '未知码不编文案，页面原样显示 code/message')
  assert.equal(applyRetryHintKey('some_unknown_code'), null)
})

/* ------------------------------------------------------------ 3) 确认文案 */

test('raw apply confirmation spells out identity routing overwrite and bass management loss', () => {
  const zh = applyRawConfirm(tZh)
  const en = applyRawConfirm(tEn)
  for (const text of [zh.title, zh.message, zh.ok]) {
    assert.ok(text.length > 0)
  }
  assert.match(zh.title, /覆盖路由/)
  assert.match(zh.message, /identity/i)
  assert.match(zh.message, /覆盖/)
  assert.match(zh.message, /低音管理/)
  assert.match(zh.message, /低音炮/)
  assert.match(zh.message, /全频/)
  assert.match(zh.message, /确认/)
  assert.match(en.message, /identity/i)
  assert.match(en.message, /overwrites?/i)
  assert.match(en.message, /bass management/i)
  assert.match(en.message, /subwoofer/i)
  assert.match(en.message, /full-range/i)
})

test('rollback confirmation says it swaps the plan/version and interrupts audio', () => {
  const zh = applyRollbackConfirm(tZh)
  const en = applyRollbackConfirm(tEn)
  assert.match(zh.title, /回滚/)
  assert.match(zh.message, /版本/)
  assert.match(zh.message, /方案/)
  assert.match(zh.message, /回滚/)
  assert.match(en.message, /version/i)
  assert.match(en.message, /plan/i)
  assert.match(en.message, /history/i)
  assert.match(en.message, /audio/i)
})

/* ------------------------------------------------------------ 4) API：CSRF + body */

test('applyMergedSolve POSTs exactly {"job": ...} to /api/model/calibration via ApiClient with CSRF', async () => {
  const calls: Array<{ url: string; method: string; headers: Record<string, string>; body: string }> = []
  const fetchImpl = async (url: string, init?: RequestInit): Promise<Response> => {
    const headers: Record<string, string> = {}
    const rawHeaders = (init?.headers ?? {}) as Record<string, string>
    for (const [key, value] of Object.entries(rawHeaders)) headers[key] = String(value)
    calls.push({ url, method: init?.method ?? 'GET', headers, body: typeof init?.body === 'string' ? init.body : '' })
    return new Response(JSON.stringify(mergedReceiptBody()), {
      status: 200,
      headers: { 'Content-Type': 'application/json' }
    })
  }
  const client = new ApiClient({
    baseUrl: 'http://127.0.0.1:8799',
    fetchImpl: fetchImpl as never,
    csrfToken: () => 'csrf-token-t401'
  })
  const api = createCalibV3Api(client)
  const receipt = await api.applyMergedSolve('job-0007')
  assert.equal(receipt.mode, 'merged')
  assert.equal(receipt.graph_id, GRAPH_ID)
  assert.equal(calls.length, 1)
  assert.equal(calls[0].method, 'POST')
  assert.ok(calls[0].url.endsWith('/api/model/calibration'), calls[0].url)
  assert.equal(calls[0].headers['X-KHAEN-CSRF'], 'csrf-token-t401', '写请求必须经共享 ApiClient 自动带 CSRF')
  const body = JSON.parse(calls[0].body) as Record<string, unknown>
  assert.deepEqual(body, { job: 'job-0007' })
  assert.deepEqual(Object.keys(body), ['job'], 'body 恰一个 job 字段（多出字段会被 400）')
})

test('applyMergedSolve surfaces daemon errors verbatim (code/message/details)', async () => {
  const fetchImpl = async (): Promise<Response> =>
    new Response(
      JSON.stringify({
        error: {
          code: E_CALIBRATION_MERGE_MISMATCH,
          message: 'the calibration artifact was written and graph x was committed, but the compile did not merge its modal EQ',
          details: { model_written: true, graph_id: GRAPH_ID, version: 4 }
        }
      }),
      { status: 409, headers: { 'Content-Type': 'application/json' } }
    )
  const client = new ApiClient({ baseUrl: 'http://127.0.0.1:8799', fetchImpl: fetchImpl as never, csrfToken: () => 't' })
  const api = createCalibV3Api(client)
  await assert.rejects(
    () => api.applyMergedSolve('job-0007'),
    (error: unknown) => {
      assert.ok(error instanceof ApiError)
      assert.equal(error.status, 409)
      assert.equal(error.code, E_CALIBRATION_MERGE_MISMATCH)
      assert.match(error.message, /did not merge its modal EQ/)
      assert.deepEqual(error.details, { model_written: true, graph_id: GRAPH_ID, version: 4 })
      return true
    }
  )
})

/* ------------------------------------------------------------ 5) store 行为 */

function solvedJob(): CalibV3SolveJobDetail['response']['job'] {
  return {
    id: 'job-0007',
    kind: 'calibration_solve',
    status: 'succeeded',
    verdict: null,
    created_at: null,
    started_at: null,
    finished_at: null,
    duration_ms: null,
    error: null,
    reason: null,
    created_unix: null,
    updated_unix: null,
    progress: 1,
    engine: null,
    step: null,
    apply_state: null,
    applied_version: null,
    steps: [],
    artifacts: [],
    inputs: null,
    inputs_rt_host: null,
    result: null,
    apply: null,
    fault: null
  } as unknown as CalibV3SolveJobDetail['response']['job']
}

function solveDetail(): CalibV3SolveJobDetail {
  return {
    response: { schema: 'khaen-calibration-job/v1', job: solvedJob(), reasons: {} },
    extras: {
      inputs_solve: null,
      solve: {
        project: 'default',
        solution: { name: 'solution.json', artifact: 'projects/<project>/solution/solution.json', sha256: SOLUTION_SHA },
        plan: { name: 'plan.bin', artifact: 'projects/<project>/plan/plan.bin', sha256: '1'.repeat(64), graph_id: '0123456789abcdef' },
        manifest_sha256: '3'.repeat(64),
        channels: [0, 7],
        admission_accepted: true,
        verdict: 'PREDICTED_ONLY',
        fit_warnings: 0,
        applied: false,
        note: 'predicted only'
      },
      apply_error: null
    }
  }
}

function stateForApply(): CalibV3State {
  const state = createInitialCalibV3State()
  state.solve.phase = 'succeeded'
  state.solve.job = solvedJob()
  state.solve.summary = solveDetail().extras.solve
  return state
}

test('store applySolve calls only merged apply and preserves the merged receipt', async () => {
  const state = stateForApply()
  let mergedCalls = 0
  let rawCalls = 0
  const api = {
    applyMergedSolve: async (jobId: string) => {
      assert.equal(jobId, 'job-0007')
      mergedCalls += 1
      return mergedReceipt()
    },
    applyJob: async () => {
      rawCalls += 1
      throw new Error('raw apply must not run from the main path')
    },
    getSolveJob: async () => solveDetail()
  } as unknown as CalibV3Api
  const controller = createCalibV3Controller(state, { api, intervalMs: 50 })
  const result = await controller.applySolve()
  assert.ok(result.ok)
  assert.equal(mergedCalls, 1)
  assert.equal(rawCalls, 0)
  assert.equal(state.solve.applyReceipt?.stage, 'merged')
  assert.equal(state.solve.applyReceipt?.applied_version, 4)
  assert.equal(state.solve.applyReceipt?.previous_version, 3)
  assert.equal(state.solve.applyReceipt?.graph_id, GRAPH_ID)
  assert.equal(state.solve.mergedReceipt?.model_routing?.cells, 4)
  assert.equal(state.solve.mergedReceipt?.applied.modal_eq?.bands, 3)
  assert.equal(state.solve.applied, true)
  assert.equal(state.solve.applyFailure, null)
  assert.equal(state.solve.applyFailureMode, null)
})

test('store merged failure keeps daemon code/message/details and marks mode merged', async () => {
  const state = stateForApply()
  const error = new ApiError({
    status: 409,
    code: E_CALIBRATION_MERGE_MISMATCH,
    message: 'the compile did not merge its modal EQ (the model changed)',
    details: { model_written: true, graph_id: GRAPH_ID, version: 4 }
  })
  const api = {
    applyMergedSolve: async () => {
      throw error
    },
    applyJob: async () => {
      throw new Error('raw apply must not run from the main path')
    },
    getSolveJob: async () => solveDetail()
  } as unknown as CalibV3Api
  const controller = createCalibV3Controller(state, { api, intervalMs: 50 })
  const result = await controller.applySolve()
  assert.equal(result.ok, false)
  assert.equal(state.solve.applyFailure?.code, E_CALIBRATION_MERGE_MISMATCH)
  assert.equal(state.solve.applyFailure?.status, 409)
  assert.match(state.solve.applyFailure?.message ?? '', /did not merge its modal EQ/)
  assert.equal(state.solve.applyFailure?.details?.model_written, true)
  assert.equal(state.solve.applyFailureMode, 'merged')
  assert.equal(state.solve.mergedReceipt, null)
  assert.equal(state.solve.applyReceipt, null)
  assert.equal(state.solve.applied, false)
})

test('store applyRawSolve is the only caller of applyJob and maps the raw receipt', async () => {
  const state = stateForApply()
  let mergedCalls = 0
  let rawCalls = 0
  const api = {
    applyMergedSolve: async () => {
      mergedCalls += 1
      return mergedReceipt()
    },
    applyJob: async (jobId: string) => {
      rawCalls += 1
      assert.equal(jobId, 'job-0007')
      return {
        kind: 'applied',
        stage: 'single',
        applied: true,
        job_id: jobId,
        applied_version: 2,
        previous_version: 1,
        graph_id: '0123456789abcdef',
        sha256: '1'.repeat(64),
        snapshot: null,
        ack: null,
        readback: { version: 2 },
        applied_at: '2026-12-15T02:45:00Z',
        job: null,
        reasons: {}
      }
    },
    getSolveJob: async () => solveDetail()
  } as unknown as CalibV3Api
  const controller = createCalibV3Controller(state, { api, intervalMs: 50 })
  const result = await controller.applyRawSolve()
  assert.ok(result.ok)
  assert.equal(rawCalls, 1)
  assert.equal(mergedCalls, 0)
  assert.equal(state.solve.applyReceipt?.stage, 'single')
  assert.equal(state.solve.mergedReceipt, null)
  assert.equal(state.solve.appliedAt, '2026-12-15T02:45:00Z')
  assert.equal(state.solve.applyFailureMode, null)
})

/* ------------------------------------------------------------ 6) 五条源码守卫 */

test('源码守卫 1：第 4 步主按钮只接合并 apply，raw 不是主路径', () => {
  const view = read('src/views/CalibrationViewV2.vue')
  const store = read('src/stores/calibV3.ts')
  const mergedButton = /<button[^>]*data-testid="calib-apply-merged"[^>]*>/.exec(view)
  assert.notEqual(mergedButton, null, '主按钮必须有 data-testid="calib-apply-merged"')
  assert.match(mergedButton?.[0] ?? '', /@click="applyMergedSolve"/)
  assert.ok(!/@click="applySolve"/.test(view), '视图不能再把 raw apply 函数挂在按钮上')
  const mergedHandler = functionBody(view, 'async function applyMergedSolve')
  assert.ok(mergedHandler.includes('calibV3Controller.applySolve()'), '主按钮处理函数必须走 store 的合并 apply')
  assert.ok(!mergedHandler.includes('applyRawSolve'), '主按钮不得调用 raw apply')
  assert.ok(!mergedHandler.includes('applyJob'), '主按钮不得调用 raw apply')
  const storeApply = functionBody(store, 'async function applySolve')
  assert.ok(storeApply.includes('deps.api.applyMergedSolve('), 'applySolve 必须调合并 apply')
  assert.ok(!storeApply.includes('deps.api.applyJob('), 'applySolve 不得发 raw apply')
})

test('源码守卫 2：raw apply 与回滚都必须先经确认门，单击只摆确认框', () => {
  const view = read('src/views/CalibrationViewV2.vue')
  const rawButton = /<button[^>]*data-testid="calib-apply-raw"[^>]*>/.exec(view)
  assert.notEqual(rawButton, null, 'raw apply 入口必须有 data-testid="calib-apply-raw"')
  assert.match(rawButton?.[0] ?? '', /@click="onRawApplyClick"/)
  const advIndex = view.indexOf('data-testid="calib-apply-raw-advanced"')
  const rawIndex = view.indexOf('data-testid="calib-apply-raw"')
  assert.ok(advIndex >= 0 && rawIndex > advIndex, 'raw apply 必须收在折叠的高级/排障区里')
  const rawClick = functionBody(view, 'function onRawApplyClick')
  assert.ok(rawClick.includes('askRawConfirm(applyRawConfirm(t), null)'), '单击只能摆确认框')
  assert.ok(!rawClick.includes('calibV3Controller.applyRawSolve'), '单击处理函数不能直接发 raw apply')
  assert.ok(!rawClick.includes('applyJob'), '单击处理函数不能直接发 raw apply')
  const runRaw = functionBody(view, 'async function runRawApply')
  assert.ok(runRaw.includes('calibV3Controller.applyRawSolve()'), '只有确认后的 runRawApply 才发 raw apply')
  assert.ok(view.includes('useConfirmGate'), '必须复用现有确认门 useConfirmGate')
  assert.ok(view.includes('<ConfirmDialog'), '必须复用现有确认框 ConfirmDialog')
  assert.match(view, /:open="rawConfirmRequest !== null"/)
  assert.match(view, /:open="rollbackConfirmRequest !== null"/)
  assert.ok(view.includes('@confirm="approveRawConfirm"'))
  assert.ok(view.includes('@confirm="approveRollbackConfirm"'))
  const rollbackButton = /<button[^>]*data-testid="calib-rollback"[^>]*>/.exec(view)
  assert.notEqual(rollbackButton, null, '回滚按钮必须有 data-testid="calib-rollback"')
  assert.match(rollbackButton?.[0] ?? '', /@click="onRollbackClick"/)
  const rollbackClick = functionBody(view, 'function onRollbackClick')
  assert.ok(rollbackClick.includes('askRollbackConfirm(applyRollbackConfirm(t), null)'))
  assert.ok(!rollbackClick.includes('rollbackSolve'), '回滚单击不能直接发请求')
})

test('源码守卫 3：新增错误码都有可读文案，合并冲突提示同一 job 重试', () => {
  const helper = read('src/components/calibration/calibV3Apply.ts')
  const view = read('src/views/CalibrationViewV2.vue')
  const zh = read('src/i18n/messages/calibV3.zh-CN.ts')
  const en = read('src/i18n/messages/calibV3.en-US.ts')
  for (const code of REQUIRED_NEW_CODES) {
    assert.ok(helper.includes(code), '错误码表缺 ' + code)
    assert.ok(zh.includes('errorText') && zh.includes(code + ':'), 'zh-CN 缺 ' + code + ' 的可读文案')
    assert.ok(en.includes(code + ':'), 'en-US 缺 ' + code + ' 的可读文案')
    assert.notEqual(applyErrorTextKey(code), null, code + ' 缺文案键')
  }
  assert.match(tZh('calibV3.step4.errorText.calibration_merge_mismatch'), /同一 job/)
  assert.ok(view.includes('applyErrorTextKey'), '错误块必须把错误码映射成可读文案')
  assert.ok(view.includes('applyRetryHintKey'), '合并冲突必须显示「用同一 job 重试」提示')
  assert.ok(view.includes('calib-apply-error-text'))
  assert.ok(view.includes('calib-apply-retry-hint'))
  assert.ok(!/code: 'unknown_error'.*未知错误/.test(view), '不能把 daemon 错误吞成「未知错误」')
})

test('源码守卫 4：合并 apply 走共享 ApiClient（CSRF），视图/store/纯逻辑不直接 fetch', () => {
  const api = read('src/api/calibV3.ts')
  const view = read('src/views/CalibrationViewV2.vue')
  const store = read('src/stores/calibV3.ts')
  const helper = read('src/components/calibration/calibV3Apply.ts')
  const start = api.indexOf('async applyMergedSolve')
  const end = api.indexOf('async rollbackJob', start)
  const impl = api.slice(start, end)
  assert.ok(impl.includes("client.post<unknown>('/api/model/calibration', { job: jobId }"), '必须经 client.post 发恰一个 job 字段')
  assert.ok(!impl.includes('fetch('), 'API 层不得绕过 ApiClient 直接 fetch')
  assert.ok(!impl.includes('new ApiClient'), '必须用注入的共享 client（带 CSRF）')
  for (const [name, source] of [
    ['view', view],
    ['store', store],
    ['helper', helper]
  ] as const) {
    assert.ok(!/\bfetch\s*\(/.test(source), name + ' 不得直接 fetch')
    assert.ok(!/client\.(post|put|patch|delete)\s*\(/.test(source), name + ' 不得绕过 API 层发写请求')
  }
})

test('源码守卫 5：视图/store/纯逻辑不出现 /api 端点字面量', () => {
  for (const relativePath of [
    'src/views/CalibrationViewV2.vue',
    'src/stores/calibV3.ts',
    'src/components/calibration/calibV3Apply.ts'
  ]) {
    const source = read(relativePath)
    assert.ok(
      !/['"`]\/api\//.test(source),
      relativePath + ' 不得出现 /api 路径字面量（端点只允许在 src/api/ 层）'
    )
  }
})
