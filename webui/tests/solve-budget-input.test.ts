import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { buildSolveRequest } from '../src/stores/calibV3.ts'

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const id = 'a'.repeat(64)

test('solve request omits budget when empty and forwards a positive value', () => {
  const empty = buildSolveRequest({ group: 'all', curveId: id, project: 'p1', totalLatencyBudgetText: '  ' })
  assert.equal(empty.ok, true)
  if (empty.ok) assert.equal(Object.prototype.hasOwnProperty.call(empty.request.inputs, 'total_latency_budget_ms'), false)
  const set = buildSolveRequest({ group: 'all', curveId: id, project: 'p1', totalLatencyBudgetText: ' 200 ' })
  assert.equal(set.ok, true)
  if (set.ok) assert.equal(set.request.inputs.total_latency_budget_ms, 200)
  const decimal = buildSolveRequest({ group: 'all', curveId: id, project: 'p1', totalLatencyBudgetText: '123.5' })
  assert.equal(decimal.ok, true)
  if (decimal.ok) assert.equal(decimal.request.inputs.total_latency_budget_ms, 123.5)
})

test('solve request rejects non-positive and non-numeric latency budgets locally', () => {
  for (const text of ['0', '-5', 'abc', '1e3', 'Infinity', 'NaN', '.']) {
    const r = buildSolveRequest({ group: 'all', curveId: id, project: 'p1', totalLatencyBudgetText: text })
    assert.equal(r.ok, false, text)
    if (!r.ok) assert.equal(r.reasonKey, 'calibV3.step3.budgetInvalid')
  }
})

test('calibration view exposes the budget input and passes it to the request builder', () => {
  const view = readFileSync(join(ROOT, 'src', 'views', 'CalibrationViewV2.vue'), 'utf8')
  assert.match(view, /class="c3-solve-budget"/)
  assert.match(view, /@input="onSolveBudgetInput"/)
  assert.match(view, /calibV3Controller\.setSolveBudgetText\(\(event\.target as HTMLInputElement\)\.value\)/)
  assert.match(view, /totalLatencyBudgetText: state\.solve\.totalLatencyBudgetText/)
  const api = readFileSync(join(ROOT, 'src', 'api', 'calibV3.ts'), 'utf8')
  assert.match(api, /total_latency_budget_ms\?: number/)
  assert.match(api, /total_latency_budget_ms: readNumber\(record, 'total_latency_budget_ms'/)
  for (const file of ['calibV3.zh-CN.ts', 'calibV3.en-US.ts']) {
    const i18n = readFileSync(join(ROOT, 'src', 'i18n', 'messages', file), 'utf8')
    for (const key of ['budget:', 'budgetHint:', 'budgetInvalid:']) assert.ok(i18n.includes(key), file + ' ' + key)
  }
})
