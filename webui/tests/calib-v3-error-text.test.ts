/**
 * 四步校准页错误文案（2026-12-13 验收修）：
 * 失败必须给**中文主句**，daemon 的 code/detail 原样作为第二行原文；
 * 本地校验失败（status=0）没有后端 code 可展示，不许把内部 code 印给用户。
 */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import type { CalibrationErrorInfo } from '../src/api/calibration.ts'
import { calibrationErrorText, isI18nKey } from '../src/components/calibration/calibV3ErrorText.ts'

/** 假的 t()：把键原样返回，便于断言"用的是哪个键"。 */
const echo = (key: string): string => 'T(' + key + ')'

function info(overrides: Partial<CalibrationErrorInfo> = {}): CalibrationErrorInfo {
  return {
    category: 'server',
    status: 500,
    code: 'internal',
    i18nKey: 'error.calibration.server',
    retryable: false,
    ...overrides
  }
}

test('daemon error: Chinese main sentence + verbatim code/detail', () => {
  const text = calibrationErrorText(
    info({ status: 409, code: 'E_SOLVE_PLAN_MISMATCH', i18nKey: 'error.calibration.conflict', detail: 'expected sha 1, actual sha 2' }),
    echo
  )
  assert.equal(text.main, 'T(error.calibration.conflict)')
  assert.equal(text.original, 'E_SOLVE_PLAN_MISMATCH · expected sha 1, actual sha 2')
})

test('T443: curve-in-use 409 keeps its specific main line and still shows raw code/message', () => {
  const main = '这条目标曲线仍被引用。请先解除引用或先删除旧版本，再删除它。'
  const text = calibrationErrorText(
    info({
      status: 409,
      code: 'E_TARGET_CURVE_IN_USE',
      i18nKey: 'error.calibration.targetCurveInUse',
      detail: 'target curve abc is referenced by 1 other curve(s)'
    }),
    (key) => (key === 'error.calibration.targetCurveInUse' ? main : echo(key))
  )
  assert.equal(text.main, main)
  assert.equal(text.main.includes('当前状态不允许该操作'), false)
  assert.equal(text.original, 'E_TARGET_CURVE_IN_USE · target curve abc is referenced by 1 other curve(s)')
})

test('local validation error (status 0): no internal code is shown', () => {
  const text = calibrationErrorText(
    info({ status: 0, code: 'invalid_measure_inputs', i18nKey: 'error.calibration.invalidRequest', detail: 'calibV3.step1.channelsInvalid' }),
    echo
  )
  // detail 是 i18n 键 → 直接翻译成人话，而不是把键当说明。
  assert.equal(text.main, 'T(calibV3.step1.channelsInvalid)')
  assert.equal(text.original, null)
})

test('unknown-ish errors still get a main sentence (never a bare code)', () => {
  const text = calibrationErrorText(info({ status: 400, code: 'E_WHATEVER', detail: undefined }), echo)
  assert.equal(text.main, 'T(error.calibration.server)')
  assert.equal(text.original, 'E_WHATEVER')
})

test('null error renders nothing', () => {
  assert.deepEqual(calibrationErrorText(null, echo), { main: '', original: null })
})

test('isI18nKey only accepts our own namespace keys', () => {
  assert.equal(isI18nKey('calibV3.step1.projectInvalid'), true)
  assert.equal(isI18nKey('error.calibration.timeout'), true)
  assert.equal(isI18nKey('unexpected response from /api/x'), false)
  assert.equal(isI18nKey('E_SOLVE_PLAN_MISMATCH'), false)
  assert.equal(isI18nKey(undefined), false)
})
