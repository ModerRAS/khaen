import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { ApiError } from '../src/api/client.ts'
import {
  applyLayoutPreset,
  createDefaultProfile,
  type AudioProfile,
  type AudioProfileApi
} from '../src/api/audioProfile.ts'
import {
  ProfileApplyChainError,
  createAudioProfileController,
  createInitialAudioProfileState
} from '../src/stores/audioProfile.ts'
import { parseRoutingReadback, dacOfOutChannel } from '../src/api/routingReadback.ts'
import {
  describeReconcileDiffs,
  mergeReconcileDiffs,
  reconcileProfileApply
} from '../src/api/profileReconcile.ts'

const HERE = dirname(fileURLToPath(import.meta.url))
const STORE_SOURCE = readFileSync(resolve(HERE, '..', 'src', 'stores', 'audioProfile.ts'), 'utf8')
const VIEW_SOURCE = readFileSync(resolve(HERE, '..', 'src', 'views', 'DevicesView.vue'), 'utf8')

/**
 * D-01 回归：设备与映射页「应用」永远不成功。
 *
 * 现场：视图只 prepare（服务端只存草稿）就让它生成方案，而 daemon 生成方案只读**已提交**的
 * profile（crates/daemon/src/audio_profile/plan.rs），commitAudioProfile() 全仓零调用点
 * → 方案永远是旧角色 → 回读必然 mismatch。
 * 这组测试锁三件事：
 *  1. 链路顺序：prepare_profile → commit_profile → plan → inspect → prepare_plan → commit_plan；
 *  2. 任一步失败立刻停，并保留 daemon 原始 code+message（页面据此报「哪一步 + 什么错」）；
 *  3. 成功后的对账：profile 逐字段比对 + GET /api/routing 的 graph_id / DAC 覆盖核对。
 */

interface Recorder {
  order: string[]
}

function sampleProfile(): AudioProfile {
  return applyLayoutPreset(createDefaultProfile(), '5.1.4')
}

function fakeApi(calls: Recorder, failAt: string | null = null): AudioProfileApi {
  const boobyTrap = (step: string): void => {
    if (failAt === step) {
      throw new ApiError({ status: 409, code: 'step_failed_' + step, message: 'daemon says no at ' + step })
    }
  }
  return {
    fetchProfile: async () => {
      calls.order.push('fetch-profile')
      return {
        schema: 'khaen-audio-profile/v1',
        profile: sampleProfile(),
        validation: { ok: true, errors: [], warnings: [] },
        capability: {
          aes67: { channels: null, map: null, channel_order: null, channel_order_source: null },
          device_inputs: {
            available: false,
            optical_mode: null,
            sample_rate: null,
            channels: null,
            source: null,
            alsa_capture: null,
            reason: 'not wired'
          }
        },
        plan: { lanes: null, enabled_outputs: null, dac_channels: null, graph_id: null },
        reasons: {}
      }
    },
    fetchDeviceInputs: async () => {
      throw new Error('unused')
    },
    fetchDeviceOutputs: async () => {
      throw new Error('unused')
    },
    prepareProfile: async (profile) => {
      calls.order.push('prepare_profile')
      boobyTrap('prepare_profile')
      return {
        stage: 'prepare',
        token: 'draft-token',
        profile,
        validation: { ok: true, errors: [], warnings: [] },
        diff: { outputs_changed: true, inputs_changed: false, downmix_changed: false, fanout_changed: false },
        expires_in_s: 60
      }
    },
    commitProfile: async (token) => {
      calls.order.push('commit_profile')
      assert.equal(token, 'draft-token')
      boobyTrap('commit_profile')
      return { ok: true, applied: true, saved: true, revision: 2, profile: sampleProfile() }
    },
    abortProfile: async () => {
      calls.order.push('abort_profile')
      return { ok: true, aborted: true }
    },
    generatePlan: async () => {
      calls.order.push('plan')
      boobyTrap('plan')
      return {
        ok: true,
        plan_path: '/var/lib/khaen/plans/plan.bin',
        sha256: 'c'.repeat(64),
        lane_count: 6,
        inspect: null,
        folds_preview: [],
        downmix_applied: []
      }
    },
    inspectPlan: async () => {
      calls.order.push('inspect')
      boobyTrap('inspect')
      return { ok: true }
    },
    preparePlan: async () => {
      calls.order.push('prepare_plan')
      boobyTrap('prepare_plan')
      return { engine_token: 'engine-token', planned_version: 3, graph_id: 'graph-new' }
    },
    commitPlan: async () => {
      calls.order.push('commit_plan')
      boobyTrap('commit_plan')
      return { version: 3, graph_id: 'graph-new', applied_block: 11 }
    },
    abortPlan: async () => {
      calls.order.push('abort_plan')
      return { ok: true, aborted: true }
    },
    startSpeakerTest: async () => {
      throw new Error('unused')
    },
    stopSpeakerTest: async () => {
      throw new Error('unused')
    }
  }
}

const CHAIN_ORDER = ['prepare_profile', 'commit_profile', 'plan', 'inspect', 'prepare_plan', 'commit_plan']

test('applyChain runs prepare → commit(profile) → plan → inspect → prepare(plan) → commit(plan)', async () => {
  const calls: Recorder = { order: [] }
  const state = createInitialAudioProfileState()
  const controller = createAudioProfileController(state, { api: fakeApi(calls), now: () => 1000 })
  const outcome = await controller.applyChain(sampleProfile())
  assert.equal(outcome.ok, true)
  assert.deepEqual(outcome.steps.map((step) => step.step), CHAIN_ORDER)
  assert.deepEqual(calls.order, CHAIN_ORDER, 'the daemon calls must happen in exactly this order')
  assert.equal(outcome.failedStep, null)
  assert.equal(state.draft, null, 'the profile draft token is consumed by commit')
  assert.equal(state.lastCommit?.revision, 2)
  assert.equal(state.chain?.ok, true)
  assert.equal(calls.order.includes('abort_profile'), false, 'a successful chain must not abort the draft')
})

test('the profile commit happens before the plan is generated (the D-01 root cause)', () => {
  // 只看 applyChain 的实现体：旧 apply() 里也有 generatePlan()，不能拿全文件的下标比。
  const chainStart = STORE_SOURCE.indexOf('async function applyChain(')
  const chainEnd = STORE_SOURCE.indexOf('async function abortApply(')
  assert.ok(chainStart > 0 && chainEnd > chainStart, 'applyChain must exist in the store')
  const chain = STORE_SOURCE.slice(chainStart, chainEnd)
  const prepareAt = chain.indexOf('prepareProfile(')
  const commitProfileAt = chain.indexOf('commitProfile(')
  const planAt = chain.indexOf('generatePlan(')
  const inspectAt = chain.indexOf('inspectPlan(')
  const preparePlanAt = chain.indexOf('preparePlan(')
  const commitPlanAt = chain.indexOf('commitPlan(')
  assert.ok(
    prepareAt > 0 && commitProfileAt > 0 && planAt > 0 && inspectAt > 0 && preparePlanAt > 0 && commitPlanAt > 0,
    'the chain must call all six endpoints'
  )
  assert.ok(prepareAt < commitProfileAt, 'profile prepare must precede profile commit')
  assert.ok(commitProfileAt < planAt, 'profile commit must precede plan generation (only a committed profile is read)')
  assert.ok(planAt < inspectAt && inspectAt < preparePlanAt && preparePlanAt < commitPlanAt)
})

test('every failing step stops the chain and keeps the daemon code + message', async () => {
  for (const [index, step] of CHAIN_ORDER.entries()) {
    const calls: Recorder = { order: [] }
    const state = createInitialAudioProfileState()
    const controller = createAudioProfileController(state, { api: fakeApi(calls, step), now: () => 2000 })
    const outcome = await controller.applyChain(sampleProfile())
    assert.equal(outcome.ok, false, step + ' must fail the chain')
    assert.equal(outcome.failedStep?.step, step)
    assert.equal(outcome.failedStep?.code, 'step_failed_' + step)
    assert.equal(outcome.failedStep?.message, 'daemon says no at ' + step)
    assert.equal(outcome.error?.code, 'step_failed_' + step)
    // 失败即停：后续步骤一律没发出去（尾随的只有 best-effort 的 abort）。
    assert.deepEqual(calls.order.slice(0, index + 1), CHAIN_ORDER.slice(0, index + 1))
    const trailing = calls.order.slice(index + 1)
    assert.ok(
      trailing.every((name) => name === 'abort_profile' || name === 'abort_plan'),
      step + ' must not run later steps, got trailing: ' + trailing.join(', ')
    )
    // 未提交的草稿要释放（token 一次性语义），但不覆盖主错误。
    if (step === 'commit_profile') {
      assert.ok(calls.order.includes('abort_profile'), 'a prepared-but-uncommitted profile draft must be aborted')
    }
    if (step === 'commit_plan') {
      assert.ok(calls.order.includes('abort_plan'), 'a prepared-but-uncommitted plan draft must be aborted')
    }
    if (step === 'prepare_profile') {
      assert.equal(calls.order.includes('abort_profile'), false)
    }
  }
})

test('ProfileApplyChainError carries the step so the page can say which step failed', () => {
  const error = new ProfileApplyChainError('commit_profile', 'token_invalid', 'the draft token expired')
  assert.equal(error.step, 'commit_profile')
  assert.equal(error.code, 'token_invalid')
  assert.equal(error.message, 'token_invalid · the draft token expired')
  assert.equal(new ProfileApplyChainError('plan', 'plan_unavailable', null).message, 'plan_unavailable')
})

/* ------------------------------------------------------------ 回读对账（D-01 验收） */

function profileWithRoles(roles: Record<number, [string, boolean]>): AudioProfile {
  const profile = createDefaultProfile()
  profile.outputs = profile.outputs.map((row) => {
    const override = roles[row.dac]
    return override === undefined ? { ...row, enabled: false, role: 'None' } : { ...row, role: override[0], enabled: override[1] }
  })
  return profile as AudioProfile
}

function routingWith(cells: Array<[number, boolean]>, graphId: string | null = 'graph-new') {
  return parseRoutingReadback({
    graph_id: graphId,
    config_version: 9,
    cells: cells.map(([dac, connected]) => ({
      in_channel: 'c0',
      out_channel: 'motu:' + String(dac),
      gain_db: 0,
      connected,
      filter: null
    }))
  })
}

test('a matching profile readback and routing table reconcile cleanly', () => {
  const expected = profileWithRoles({ 0: ['L', true], 1: ['R', true] })
  const result = reconcileProfileApply({
    expected,
    readback: profileWithRoles({ 0: ['L', true], 1: ['R', true] }),
    profilePlanGraphId: 'graph-new',
    routing: routingWith([[0, true], [1, true]])
  })
  assert.deepEqual(result.diffs, [])
  assert.deepEqual(result.notes, [])
  assert.equal(result.ok, true)
})

test('role/enabled differences are reported field by field, not as one vague mismatch', () => {
  const expected = profileWithRoles({ 0: ['L', true], 2: ['C', true], 3: ['LFE', true] })
  // 回读：DAC0 角色没生效、DAC2 启用状态没生效、DAC3 整行缺失。
  const readback = profileWithRoles({ 0: ['R', true], 2: ['C', false] })
  readback.outputs = readback.outputs.filter((row) => row.dac !== 3)
  const result = reconcileProfileApply({
    expected,
    readback,
    profilePlanGraphId: null,
    routing: routingWith([[0, true], [2, true], [3, true]], null)
  })
  assert.equal(result.ok, false)
  const paths = result.diffs.map((diff) => diff.path)
  assert.ok(paths.includes('outputs[dac=0].role'), 'got: ' + paths.join(','))
  assert.ok(paths.includes('outputs[dac=2].enabled'))
  assert.ok(paths.includes('outputs[dac=3].present'))
  const roleDiff = result.diffs.find((diff) => diff.path === 'outputs[dac=0].role')
  assert.deepEqual(roleDiff, { path: 'outputs[dac=0].role', expected: 'L', actual: 'R' })
  assert.ok(describeReconcileDiffs(result.diffs).includes('outputs[dac=0].role: L → R'))
})

test('a graph_id mismatch between the profile plan and the routing table is a hard difference', () => {
  const expected = profileWithRoles({ 0: ['L', true] })
  const result = reconcileProfileApply({
    expected,
    readback: profileWithRoles({ 0: ['L', true] }),
    profilePlanGraphId: 'graph-new',
    routing: routingWith([[0, true]], 'graph-old')
  })
  assert.equal(result.ok, false)
  assert.deepEqual(result.diffs, [{ path: 'plan.graph_id', expected: 'graph-new', actual: 'graph-old' }])
})

test('routing DAC coverage differences are surfaced as a note, not a failure', () => {
  const expected = profileWithRoles({ 0: ['L', true], 1: ['R', true] })
  const result = reconcileProfileApply({
    expected,
    readback: profileWithRoles({ 0: ['L', true], 1: ['R', true] }),
    profilePlanGraphId: 'graph-new',
    routing: routingWith([[0, true], [5, true]])
  })
  assert.equal(result.ok, true, 'profile write already took effect: routing table drift is not an apply failure')
  const note = result.notes.find((item) => item.kind === 'routingDacsDiffer')
  assert.ok(note !== undefined)
  assert.equal(note?.params?.missing, '1')
  assert.equal(note?.params?.extra, '5')
})

test('unreported right-hand data is explained instead of being passed off as a match', () => {
  const expected = profileWithRoles({ 0: ['L', true] })
  const noRouting = reconcileProfileApply({
    expected,
    readback: profileWithRoles({ 0: ['L', true] }),
    profilePlanGraphId: null,
    routing: null
  })
  assert.ok(noRouting.notes.some((note) => note.kind === 'routingUnavailable'))
  assert.equal(noRouting.ok, true, 'a readback that cannot be cross-checked is a note, not a false mismatch')

  // routing 回答了但两侧 graph_id 都缺：明说无法核对同一个图（不冒充一致）。
  const noGraph = reconcileProfileApply({
    expected,
    readback: profileWithRoles({ 0: ['L', true] }),
    profilePlanGraphId: null,
    routing: routingWith([[0, true]], null)
  })
  assert.ok(noGraph.notes.some((note) => note.kind === 'graphIdUnknown'))

  const emptyRouting = reconcileProfileApply({
    expected,
    readback: profileWithRoles({ 0: ['L', true] }),
    profilePlanGraphId: null,
    routing: routingWith([], null)
  })
  assert.ok(emptyRouting.notes.some((note) => note.kind === 'routingEmpty'))

  const drift = reconcileProfileApply({
    expected,
    readback: profileWithRoles({ 0: ['L', true] }),
    profilePlanGraphId: 'graph-new',
    routing: routingWith([[0, true]]),
    profileReasons: { 'profile.model_drift': 'saved profile differs from the channel model on DAC(s) [3]' }
  })
  const driftNote = drift.notes.find((note) => note.kind === 'modelDrift')
  assert.ok(driftNote !== undefined)
  assert.equal(driftNote?.params?.reason, 'saved profile differs from the channel model on DAC(s) [3]')
})

test('routing cell ids map to 0-based DACs and malformed bodies are rejected', () => {
  assert.equal(dacOfOutChannel('motu:0'), 0)
  assert.equal(dacOfOutChannel('motu:21'), 21)
  assert.equal(dacOfOutChannel('c3'), null)
  assert.equal(dacOfOutChannel('motu:x'), null)

  const parsed = parseRoutingReadback({
    graph_id: 'graph-1',
    config_version: 7,
    cells: [{ in_channel: 'c0', out_channel: 'motu:4', connected: true }]
  })
  assert.equal(parsed.graphId, 'graph-1')
  assert.equal(parsed.version, 7)
  assert.deepEqual(parsed.cells, [{ inChannel: 'c0', outChannel: 'motu:4', connected: true }])

  const noCells = parseRoutingReadback({ graph_id: null })
  assert.equal(noCells.cellsReported, false)
  assert.deepEqual(noCells.cells, [])

  for (const broken of [null, [], { cells: 'nope' }, { cells: [{ in_channel: 1, out_channel: 'motu:0' }] }]) {
    assert.throws(() => parseRoutingReadback(broken), (error: unknown) => {
      assert.ok(error instanceof ApiError)
      assert.equal(error.code, 'invalid_response')
      return true
    }, 'must reject ' + JSON.stringify(broken))
  }
})

test('mergeReconcileDiffs keeps the whole-object diffs and drops exact duplicates', () => {
  const roleDiff = { path: 'outputs[dac=0].role', expected: 'L', actual: 'R' }
  const gainDiff = { path: 'downmix.center.gain_db', expected: -3, actual: -6 }
  const merged = mergeReconcileDiffs([roleDiff, gainDiff], [roleDiff])
  assert.deepEqual(merged, [roleDiff, gainDiff])
})

test('the devices view drives the chain and reconciles both readbacks', () => {
  assert.ok(VIEW_SOURCE.includes('applyAudioProfileChain('), 'the view must call the full chain')
  assert.ok(
    VIEW_SOURCE.includes('fetchRoutingReadback('),
    'the view must force-read GET /api/routing for reconciliation'
  )
  assert.ok(VIEW_SOURCE.includes('reconcileProfileApply('), 'the view must compare field by field')
  assert.ok(VIEW_SOURCE.includes('describeReconcileDiffs'), 'mismatches must list the concrete fields')
  assert.ok(VIEW_SOURCE.includes('failedStep'), 'failures must say which chain step failed')
  assert.ok(
    /loadAudioProfile\(true\)/.test(VIEW_SOURCE),
    'the profile readback must be forced (not served from cache)'
  )
})
