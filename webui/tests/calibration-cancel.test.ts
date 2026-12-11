import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { isJobActive, pickCancelTargetId } from '../src/api/calibration.ts'
import zhCalib from '../src/i18n/messages/calibV2.zh-CN.ts'
import enCalib from '../src/i18n/messages/calibV2.en-US.ts'

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const VIEW_SOURCE = readFileSync(join(ROOT, 'src', 'views', 'CalibrationView.vue'), 'utf8')

/**
 * D-14 回归：校准第 4 步在 job 详情未载入时无法取消。
 *
 * 现场：running 依赖 state.job（详情），取消按钮 :disabled="!running"，而整组按钮又在
 * <template v-else>（job !== null）里 —— 列表里有 running job、详情还没载入时，
 * 用户只看到一行「正在载入详情」，既不能取消也没有返回。
 */

function sliceBetween(source: string, startMarker: string, endMarker: string): string {
  const start = source.indexOf(startMarker)
  assert.ok(start >= 0, 'missing marker: ' + startMarker)
  const end = source.indexOf(endMarker, start + startMarker.length)
  assert.ok(end > start, 'missing end marker: ' + endMarker)
  return source.slice(start, end)
}

test('D-14: a job still running in the list is cancellable even before its detail loads', () => {
  assert.equal(pickCancelTargetId(null, { id: 'job-from-list' }), 'job-from-list')
  assert.equal(pickCancelTargetId({ id: 'job-detail', status: 'running' }, { id: 'job-detail' }), 'job-detail')
  assert.equal(pickCancelTargetId({ id: 'job-detail', status: 'queued' }, null), 'job-detail')
})

test('D-14: finished or missing jobs give no cancel target', () => {
  assert.equal(pickCancelTargetId(null, null), null)
  assert.equal(pickCancelTargetId({ id: 'job-done', status: 'succeeded' }, null), null)
  assert.equal(pickCancelTargetId({ id: 'job-failed', status: 'failed' }, null), null)
  // 详情是历史终态、列表另有一条活跃 job：仍可取消那条活跃的。
  assert.equal(pickCancelTargetId({ id: 'job-old', status: 'cancelled' }, { id: 'job-live' }), 'job-live')
  assert.equal(isJobActive('running'), true)
  assert.equal(isJobActive('succeeded'), false)
})

test('D-14: step 4 always renders cancel/back, regardless of the job detail', () => {
  const stepFour = sliceBetween(VIEW_SOURCE, '<!-- 第 4 步 -->', '<!-- 第 5 步 -->')
  assert.ok(VIEW_SOURCE.includes('pickCancelTargetId('), 'the view must use the tested helper')
  assert.ok(stepFour.includes('cancelTargetId'), 'the cancel button must target the resolved job')
  assert.ok(
    !stepFour.includes(':disabled="!running"'),
    'cancel must not depend on the detail-loaded running flag'
  )
  assert.ok(/:disabled="cancelTargetId === null \|\| cancelling"/.test(stepFour), 'cancel is enabled whenever a job is active')
  assert.ok(stepFour.includes('@click="go(3)"'), 'step 4 must keep a working "back" action')
  assert.ok(
    stepFour.includes("t('calibV2.s4.nothingRunning')"),
    'when nothing is running the button explains it instead of silently vanishing'
  )
})

test('D-14: cancel() cancels the resolved job and reports daemon failures verbatim', () => {
  const cancelBody = sliceBetween(VIEW_SOURCE, 'async function cancel()', '/** 重新开始：')
  assert.ok(cancelBody.includes('const id = cancelTargetId.value'), 'cancel must use the resolved target id')
  assert.ok(cancelBody.includes('cancelCalibrationJob(id)'), 'the request must use the resolved id')
  assert.ok(
    !cancelBody.includes('if (job.value === null) return'),
    'cancel must not require the loaded job detail'
  )
  assert.ok(cancelBody.includes('errorReason(result.error)'), 'cancel failures must show the daemon code + message')
})

test('D-14: the "nothing running" copy exists in both languages', () => {
  assert.ok(zhCalib.calibV2.s4.nothingRunning.trim().length > 0)
  assert.equal(typeof enCalib.calibV2.s4.nothingRunning, 'string')
  assert.ok(enCalib.calibV2.s4.nothingRunning.trim().length > 0)
})
