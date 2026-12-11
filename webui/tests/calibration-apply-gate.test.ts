import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { applyGate, PLAN_ARTIFACT_NAME } from '../src/components/calibration/applyGate.ts'
import zhCN from '../src/i18n/zh-CN.ts'
import enUS from '../src/i18n/en-US.ts'
import { parseJobResponse } from '../src/api/calibration.ts'

const HERE = dirname(fileURLToPath(import.meta.url))
const PANEL_SOURCE = readFileSync(
  resolve(HERE, '..', 'src', 'components', 'calibration', 'ApplyPanel.vue'),
  'utf8'
)

/**
 * D-06 回归：校准第 5 步「应用」对真实 rt-host job 永久灰掉。
 *
 * 现场：canApply 要求 job.result.plan !== null，而 rt-host 真实测量 job 的 result
 * 按契约恒为 null（只有 design.json/measurement.json/quality.json/plan.bin 等工件），
 * 于是「应用」永远不可点、方案永远下发不了。
 * 新门禁：plan 工件（artifacts[].name === 'plan.bin'）存在 + apply_state !== 'applied'，
 * 且禁用时必须给出具体原因（按钮旁边显示，不是灰着不说）。
 */

const PLAN_SHA = 'a'.repeat(64)

/** 真实形态的 job 详情（与 daemon calibration/api.rs::job_json 同形）。 */
function rtHostJob(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    id: '00000000-0000-0000-0000-000000000042',
    kind: 'single_point_rt_host',
    status: 'succeeded',
    step: null,
    verdict: null,
    created_at: '2026-12-12T00:00:00Z',
    created_unix: 1765500000,
    started_at: '2026-12-12T00:00:01Z',
    finished_at: '2026-12-12T00:00:09Z',
    updated_unix: 1765500010,
    progress: 1,
    duration_ms: 8000,
    engine: 'alsa-real',
    steps: [],
    artifacts: [
      { name: 'measurement.json', sha256: 'b'.repeat(64), bytes: 10, content_type: 'application/json', downloadable: true },
      { name: 'quality.json', sha256: 'c'.repeat(64), bytes: 10, content_type: 'application/json', downloadable: true },
      { name: 'design.json', sha256: 'd'.repeat(64), bytes: 10, content_type: 'application/json', downloadable: true },
      { name: PLAN_ARTIFACT_NAME, sha256: PLAN_SHA, bytes: 2048, content_type: 'application/octet-stream', downloadable: true },
      { name: 'compile-report.json', sha256: 'e'.repeat(64), bytes: 10, content_type: 'application/json', downloadable: true },
      { name: 'report.json', sha256: 'f'.repeat(64), bytes: 10, content_type: 'application/json', downloadable: true }
    ],
    inputs: null,
    inputs_rt_host: { audible: true, channels: [0, 1], level_dbfs: -12 },
    result: null,
    error: null,
    reason: null,
    apply_state: 'not_applied',
    applied_version: null,
    apply: { state: 'not_applied', applied_version: null, previous_version: null, applied_at: null, plan_sha256: null },
    ...overrides
  }
}

/** 解析成前端真实类型（和页面拿到的完全同一条路径）。 */
function jobOf(overrides: Record<string, unknown> = {}) {
  return parseJobResponse({
    schema: 'khaen-calibration-job/v1',
    job: rtHostJob(overrides),
    reasons: {}
  }).job
}

test('a succeeded rt-host job with a plan.bin artifact can be applied (result stays null)', () => {
  const job = jobOf()
  assert.equal(job.result, null, 'rt-host jobs must keep the contract: result is null')
  const gate = applyGate(job)
  assert.equal(gate.canApply, true, 'the apply button must be enabled: plan.bin exists and nothing was applied')
  assert.equal(gate.reasonKey, null)
  assert.equal(gate.hasPlanArtifact, true)
  assert.equal(gate.planSha256, PLAN_SHA, 'the plan artifact sha is the after-plan evidence for rt-host jobs')
})

test('a succeeded job without a plan.bin artifact is blocked with a concrete reason', () => {
  const job = jobOf({
    artifacts: [
      { name: 'measurement.json', sha256: 'b'.repeat(64), bytes: 10, content_type: 'application/json', downloadable: true },
      { name: 'quality.json', sha256: 'c'.repeat(64), bytes: 10, content_type: 'application/json', downloadable: true }
    ]
  })
  const gate = applyGate(job)
  assert.equal(gate.canApply, false)
  assert.equal(gate.reasonKey, 'calibration.review.blocked.noPlan')
  assert.equal(gate.hasPlanArtifact, false)
  assert.equal(gate.planSha256, null)
})

test('unfinished jobs are blocked with the status reason, not silently greyed out', () => {
  for (const status of ['queued', 'running', 'failed', 'cancelled']) {
    const gate = applyGate(jobOf({ status }))
    assert.equal(gate.canApply, false, status + ' must not be applicable')
    assert.equal(gate.reasonKey, 'calibration.review.blocked.notSucceeded')
  }
})

test('an already applied plan is blocked and points at rollback instead', () => {
  const gate = applyGate(jobOf({ apply_state: 'applied', applied_version: 7 }))
  assert.equal(gate.canApply, false)
  assert.equal(gate.reasonKey, 'calibration.review.blocked.alreadyApplied')
})

test('a rolled_back job can be applied again (apply_state rolled_back != applied)', () => {
  const gate = applyGate(jobOf({ apply_state: 'rolled_back' }))
  assert.equal(gate.canApply, true)
})

test('no job means no apply, with its own reason', () => {
  const gate = applyGate(null)
  assert.equal(gate.canApply, false)
  assert.equal(gate.reasonKey, 'calibration.review.blocked.noJob')
})

function message(messages: unknown, key: string): string | null {
  let node: unknown = messages
  for (const segment of key.split('.')) {
    if (typeof node !== 'object' || node === null) {
      return null
    }
    node = (node as Record<string, unknown>)[segment]
  }
  return typeof node === 'string' ? node : null
}

test('every block reason has zh-CN and en-US copy (the reason is shown to the user)', () => {
  const keys = [
    'calibration.review.blocked.noJob',
    'calibration.review.blocked.notSucceeded',
    'calibration.review.blocked.noPlan',
    'calibration.review.blocked.alreadyApplied'
  ]
  for (const key of keys) {
    for (const [locale, messages] of [
      ['zh-CN', zhCN],
      ['en-US', enUS]
    ] as const) {
      const text = message(messages, key)
      assert.equal(typeof text, 'string', locale + ' is missing ' + key)
      assert.ok((text as string).trim().length > 0, locale + ' ' + key + ' is empty')
    }
  }
})

test('ApplyPanel gates on the plan artifact instead of result.plan and shows the reason', () => {
  assert.ok(
    PANEL_SOURCE.includes('applyGate('),
    'ApplyPanel must use the tested gate instead of an inline result.plan check'
  )
  assert.equal(
    /afterPlan\.value !== null\s*&&\s*props\.job\.apply_state !== 'applied'/.test(PANEL_SOURCE),
    false,
    'the old result.plan gate must be gone'
  )
  assert.ok(
    PANEL_SOURCE.includes('applyBlockReason'),
    'the disabled button must display its reason next to it'
  )
  assert.ok(
    PANEL_SOURCE.includes('planSha256') || PANEL_SOURCE.includes('afterPlanSha256'),
    'the after-plan sha must fall back to the plan artifact for rt-host jobs'
  )
})
