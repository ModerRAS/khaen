import { test } from 'node:test'
import assert from 'node:assert/strict'
import { buildUpdateJob, buildUpdateStatus, updateScenario } from './update-fixtures.ts'
import {
  isJobRunning,
  jobProgressPercent,
  shouldPromptReload,
  stepLabelKey,
  updateAvailable,
  updateGates
} from '../src/components/system/updateGate.ts'

test('no status yet: everything is blocked with an honest reason', () => {
  const gates = updateGates({ status: null, loading: true, action: null })
  assert.equal(gates.capability.enabled, false)
  assert.equal(gates.capability.reason.kind, 'checking')
  assert.equal(gates.apply.enabled, false)
  assert.equal(gates.rollback.enabled, false)
  const settled = updateGates({ status: null, loading: false, action: null })
  assert.equal(settled.apply.reason.kind, 'unknown')
})

test('the applied gates use daemon capability evidence, not optimistic defaults', () => {
  const gates = updateGates({ status: updateScenario('unsupported'), loading: false, action: null })
  assert.equal(gates.capability.enabled, false)
  assert.equal(gates.capability.reason.kind, 'unsupported')
  assert.match(String(gates.capability.reason.detail), /systemd-run/)
  assert.equal(gates.apply.enabled, false)
  assert.equal(gates.apply.reason.kind, 'unsupported')
})

test('the disabled switch blocks every write action and shows the daemon reason', () => {
  const gates = updateGates({ status: updateScenario('disabled'), loading: false, action: null })
  assert.equal(gates.capability.reason.kind, 'disabled')
  assert.match(String(gates.capability.reason.detail), /KHAEN_UPDATE=0/)
  assert.equal(gates.check.enabled, false)
  assert.equal(gates.apply.enabled, false)
  assert.equal(gates.rollback.enabled, false)
})

test('a running job blocks apply/rollback/check with the backend step label', () => {
  const status = updateScenario('downloading')
  const gates = updateGates({ status, loading: false, action: null })
  assert.equal(gates.check.reason.kind, 'busy')
  assert.equal(gates.apply.reason.kind, 'busy')
  assert.equal(gates.apply.reason.detail, status.job?.step_label)
  assert.equal(gates.rollback.reason.kind, 'busy')
  assert.equal(isJobRunning(status.job), true)
})

test('apply needs a checked source and a newer version', () => {
  const never = updateGates({ status: updateScenario('never-checked'), loading: false, action: null })
  assert.equal(never.apply.reason.kind, 'no_latest')
  const current = updateGates({ status: updateScenario('up-to-date'), loading: false, action: null })
  assert.equal(current.apply.reason.kind, 'no_update')
  assert.equal(current.check.enabled, true)
})

test('rollback is only enabled when the daemon reports another release', () => {
  const noRollback = updateGates({ status: updateScenario('no-rollback'), loading: false, action: null })
  assert.equal(noRollback.rollback.reason.kind, 'no_rollback')
  assert.match(String(noRollback.rollback.reason.detail), /no other release/)
  const available = updateGates({ status: buildUpdateStatus(), loading: false, action: null })
  assert.equal(available.rollback.enabled, true)
  assert.equal(available.apply.enabled, true)
  assert.equal(available.check.enabled, true)
})

test('in-flight actions disable the buttons without inventing a job', () => {
  const applying = updateGates({ status: buildUpdateStatus(), loading: false, action: 'applying' })
  assert.equal(applying.apply.enabled, false)
  assert.equal(applying.apply.reason.kind, 'busy')
  assert.equal(applying.apply.reason.detail, 'applying')
  const checking = updateGates({ status: buildUpdateStatus(), loading: false, action: 'checking' })
  assert.equal(checking.check.reason.kind, 'checking')
})

test('updateAvailable prefers the backend flag and falls back to real version compare', () => {
  assert.equal(updateAvailable(buildUpdateStatus()), true)
  const flagOff = buildUpdateStatus({ update_available: false })
  assert.equal(updateAvailable(flagOff), true)
  const sameVersion = buildUpdateStatus({ update_available: false, latest: { ...buildUpdateStatus().latest, version: '0.2.19' } })
  assert.equal(updateAvailable(sameVersion), false)
  assert.equal(updateAvailable(null), false)
})

test('jobProgressPercent only echoes the backend progress (no animation, no guess)', () => {
  assert.equal(jobProgressPercent(null), null)
  assert.equal(jobProgressPercent(buildUpdateJob({ progress: 0 })), 0)
  assert.equal(jobProgressPercent(buildUpdateJob({ progress: 0.25 })), 25)
  assert.equal(jobProgressPercent(buildUpdateJob({ progress: 0.905 })), 91)
  assert.equal(jobProgressPercent(buildUpdateJob({ progress: 1 })), 100)
  assert.equal(jobProgressPercent(buildUpdateJob({ progress: 7 })), 100)
})

test('shouldPromptReload only fires when the daemon already runs the target version', () => {
  const succeeded = buildUpdateJob({ step: 'succeeded', progress: 1 })
  assert.equal(shouldPromptReload(succeeded, '0.2.19'), true)
  assert.equal(shouldPromptReload(succeeded, '0.3.0'), false)
  assert.equal(shouldPromptReload(buildUpdateJob({ step: 'installing', progress: 0.9 }), '0.2.19'), false)
  assert.equal(shouldPromptReload(null, '0.2.19'), false)
})

test('stepLabelKey maps every daemon step code and rejects unknown ones', () => {
  assert.equal(stepLabelKey('downloading'), 'update.step.downloading')
  assert.equal(stepLabelKey('verifying_manifest'), 'update.step.verifying_manifest')
  assert.equal(stepLabelKey('rolled_back'), 'update.step.rolled_back')
  assert.equal(stepLabelKey('rebooting'), null)
  assert.equal(stepLabelKey(null), null)
})
