/**
 * 测量位置（position_id/label/role/weight）前端测试：
 * - 全空保持旧单点请求逐字不变（不发任何 position_* 键）；
 * - 合法草稿 trim 后转发；
 * - 非法输入给出明确 reasonKey；
 * - store startMeasurement 将草稿透传到 createMeasureJob，非法时本地拦截不发请求；
 * - 页面模板与中英文案包含可选输入与说明。
 */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { dirname, join } from 'node:path'
import { parseMeasureReport } from '../src/api/calibV3.ts'
import type { CalibV3Api, CalibV3MeasureJobRequest } from '../src/api/calibV3.ts'
import type { CalibrationJobResponse } from '../src/api/calibration.ts'
import {
  buildMeasureRequest,
  createCalibV3Controller,
  createInitialCalibV3State,
  parsePositionDraft,
  type MeasureRequestInput
} from '../src/stores/calibV3.ts'

const ROOT = join(dirname(fileURLToPath(import.meta.url)), '..')

function baseInput(overrides: Partial<MeasureRequestInput> = {}): MeasureRequestInput {
  return {
    audible: true,
    project: 'default',
    channelsText: '0,1',
    levelText: '',
    sampleRate: null,
    targetSplEnabled: false,
    subBandEnabled: false,
    ...overrides
  }
}

test('未填测点：旧单点请求不含任何 position_* 键', () => {
  const check = buildMeasureRequest(baseInput())
  assert.equal(check.ok, true)
  if (!check.ok) return
  assert.deepEqual(check.request, {
    kind: 'single_point_measure',
    inputs: { audible: true, project: 'default', channels: [0, 1] }
  })
  assert.deepEqual(Object.keys(check.request.inputs).filter((key) => key.startsWith('position_')), [])

  // 默认 role='design' 但其余全空（页面的初始状态）仍视为未填写，不发位置字段。
  for (const role of ['', 'design', 'validation']) {
    const blank = buildMeasureRequest(baseInput({
      positionIdText: '   ',
      positionLabelText: '  ',
      positionRole: role as 'design' | 'validation',
      positionWeightText: ' '
    }))
    if (role === 'validation') {
      assert.deepEqual(blank, { ok: false, reasonKey: 'calibV3.step1.positionNeedsId' })
    } else {
      assert.equal(blank.ok, true)
      if (blank.ok) {
        assert.deepEqual(Object.keys(blank.request.inputs).filter((key) => key.startsWith('position_')), [])
      }
    }
  }
})

test('合法测点：trim 后转发 id/label/role/weight', () => {
  const check = buildMeasureRequest(baseInput({
    positionIdText: '  center_left-1  ',
    positionLabelText: '  主听位  ',
    positionRole: 'validation',
    positionWeightText: ' 1.25 '
  }))
  assert.equal(check.ok, true)
  if (!check.ok) return
  assert.equal(check.request.inputs.position_id, 'center_left-1')
  assert.equal(check.request.inputs.position_label, '主听位')
  assert.equal(check.request.inputs.position_role, 'validation')
  assert.equal(check.request.inputs.position_weight, 1.25)

  // 有 id 但 role 未选：默认 design 并发送；未填 label/weight 则不发送这两个键。
  const minimal = buildMeasureRequest(baseInput({ positionIdText: 'seat_a' }))
  assert.equal(minimal.ok, true)
  if (minimal.ok) {
    assert.equal(minimal.request.inputs.position_id, 'seat_a')
    assert.equal(minimal.request.inputs.position_role, 'design')
    assert.equal('position_label' in minimal.request.inputs, false)
    assert.equal('position_weight' in minimal.request.inputs, false)
  }
  const emptyRole = parsePositionDraft('seat_a', '', '', '')
  assert.deepEqual(emptyRole, {
    ok: true,
    metadata: { position_id: 'seat_a', position_role: 'design' }
  })
})

test('测点边界：id 1..64 ASCII、label <=128、weight 0.05..=2.0', () => {
  const id64 = 'a'.repeat(64)
  assert.equal(parsePositionDraft(id64).ok, true)
  assert.equal(parsePositionDraft('AZaz09_-').ok, true)
  assert.equal(parsePositionDraft('a'.repeat(65)).ok, false)

  const label128 = '名'.repeat(128)
  const full = parsePositionDraft('seat', label128, 'validation', '0.05')
  assert.equal(full.ok, true)
  const upper = parsePositionDraft('seat', '', 'design', '2.0')
  assert.deepEqual(upper, {
    ok: true,
    metadata: { position_id: 'seat', position_role: 'design', position_weight: 2 }
  })

  const reasonOf = (overrides: Partial<MeasureRequestInput>): string | null => {
    const check = buildMeasureRequest(baseInput(overrides))
    return check.ok ? null : check.reasonKey
  }
  assert.equal(reasonOf({ positionIdText: 'bad id' }), 'calibV3.step1.positionIdInvalid')
  assert.equal(reasonOf({ positionIdText: 'seat#1' }), 'calibV3.step1.positionIdInvalid')
  assert.equal(reasonOf({ positionIdText: '测点1' }), 'calibV3.step1.positionIdInvalid')
  assert.equal(reasonOf({ positionIdText: 'a'.repeat(65) }), 'calibV3.step1.positionIdInvalid')
  assert.equal(reasonOf({ positionIdText: 'seat', positionLabelText: '名'.repeat(129) }), 'calibV3.step1.positionLabelInvalid')
  assert.equal(reasonOf({ positionIdText: 'seat', positionRole: 'admin' as 'design' }), 'calibV3.step1.positionRoleInvalid')
  assert.equal(reasonOf({ positionIdText: 'seat', positionWeightText: '0.049' }), 'calibV3.step1.positionWeightInvalid')
  assert.equal(reasonOf({ positionIdText: 'seat', positionWeightText: '2.01' }), 'calibV3.step1.positionWeightInvalid')
  assert.equal(reasonOf({ positionIdText: 'seat', positionWeightText: 'abc' }), 'calibV3.step1.positionWeightInvalid')
  assert.equal(reasonOf({ positionIdText: 'seat', positionWeightText: 'NaN' }), 'calibV3.step1.positionWeightInvalid')
  assert.equal(reasonOf({ positionIdText: 'seat', positionWeightText: 'Infinity' }), 'calibV3.step1.positionWeightInvalid')
})

test('孤立位置元数据（没有 id）：label/weight/validation 都被拦下', () => {
  for (const overrides of [
    { positionLabelText: '主听位' },
    { positionWeightText: '1.0' },
    { positionRole: 'validation' as const }
  ]) {
    const check = buildMeasureRequest(baseInput(overrides))
    assert.deepEqual(check, { ok: false, reasonKey: 'calibV3.step1.positionNeedsId' })
  }
})

test('初始 store 位置字段为空/design', () => {
  const state = createInitialCalibV3State()
  assert.equal(state.positionIdText, '')
  assert.equal(state.positionLabelText, '')
  assert.equal(state.positionRole, 'design')
  assert.equal(state.positionWeightText, '')
})

test('store startMeasurement 透传位置草稿；非法草稿本地拦截且不发请求', async () => {
  const state = createInitialCalibV3State()
  state.audible = true
  state.channelsText = '0,1'
  const requests: CalibV3MeasureJobRequest[] = []
  const api = {
    createMeasureJob: async (request: CalibV3MeasureJobRequest) => {
      requests.push(request)
      return { job_id: 'job-pos-1', location: '/api/calibration/jobs/job-pos-1', status: 'queued' }
    }
  } as unknown as CalibV3Api
  const controller = createCalibV3Controller(state, {
    api,
    intervalMs: 1000,
    schedule: () => 1,
    cancel: () => {}
  })

  controller.setMeasurePositionDraft({
    positionIdText: ' seat_a ',
    positionLabelText: ' Seat A ',
    positionRole: 'validation',
    positionWeightText: '0.5'
  })
  assert.equal(state.positionIdText, ' seat_a ')
  assert.equal(state.positionLabelText, ' Seat A ')
  assert.equal(state.positionRole, 'validation')
  assert.equal(state.positionWeightText, '0.5')

  const created = await controller.startMeasurement()
  assert.equal(created.ok, true)
  assert.equal(requests.length, 1)
  const inputs = requests[0].inputs
  assert.equal(inputs.position_id, 'seat_a')
  assert.equal(inputs.position_label, 'Seat A')
  assert.equal(inputs.position_role, 'validation')
  assert.equal(inputs.position_weight, 0.5)
  assert.equal(inputs.project, 'default')
  assert.deepEqual(inputs.channels, [0, 1])
  assert.equal(state.measure.phase, 'running')
  assert.equal(state.measure.starting, false)
  controller.stopPolling()

  // 非法草稿：store 守卫返回本地错误、不发 createMeasureJob，jobError 保留为空。
  state.positionIdText = ''
  state.positionLabelText = '孤立名称'
  const blocked = await controller.startMeasurement()
  assert.equal(blocked.ok, false)
  if (!blocked.ok) {
    assert.equal(blocked.error.status, 0)
    assert.equal(blocked.error.code, 'invalid_measure_inputs')
    assert.equal(blocked.error.detail, 'calibV3.step1.positionNeedsId')
  }
  assert.equal(requests.length, 1)
  assert.equal(state.measure.jobError, null)
})

test('页面与中英文案包含可选测点输入和说明', () => {
  const view = readFileSync(join(ROOT, 'src/views/CalibrationViewV2.vue'), 'utf8')
  const zh = readFileSync(join(ROOT, 'src/i18n/messages/calibV3.zh-CN.ts'), 'utf8')
  const en = readFileSync(join(ROOT, 'src/i18n/messages/calibV3.en-US.ts'), 'utf8')

  assert.ok(view.includes('v-model="state.positionIdText"'), '页面必须绑定测点 ID')
  assert.ok(view.includes('v-model="state.positionLabelText"'), '页面必须绑定测点名称')
  assert.ok(view.includes('v-model="state.positionRole"'), '页面必须绑定位置角色')
  assert.ok(view.includes('v-model="state.positionWeightText"'), '页面必须绑定位置权重')
  assert.ok(view.includes('positionIdText: state.positionIdText'), 'measureCheck 必须把测点草稿送进 buildMeasureRequest')
  assert.ok(view.includes('positionWeightText: state.positionWeightText'), 'measureCheck 必须把权重草稿送进 buildMeasureRequest')
  assert.ok(view.includes('positionHint'), '页面必须显示可选测点说明')
  assert.ok(/c3-position-role[\s\S]*?value="design"/.test(view), '角色下拉必须提供 design')
  assert.ok(/c3-position-role[\s\S]*?value="validation"/.test(view), '角色下拉必须提供 validation')
  assert.ok(/c3-position-weight[\s\S]*?inputmode="decimal"/.test(view), '权重输入必须用 text + inputmode=decimal')

  for (const [name, src] of [['zh-CN', zh], ['en-US', en]] as const) {
    for (const key of [
      'positionTitle',
      'positionHint',
      'positionId',
      'positionLabel',
      'positionRole',
      'positionRoleDesign',
      'positionRoleValidation',
      'positionWeight',
      'positionNeedsId',
      'positionIdInvalid',
      'positionLabelInvalid',
      'positionRoleInvalid',
      'positionWeightInvalid'
    ]) {
      assert.ok(src.includes(key + ':'), name + ' 缺少文案 ' + key)
    }
  }
  assert.ok(zh.includes('全部留空 = 保持原来的单点测量不变'), '中文必须说明全空保持单点行为')
  assert.ok(zh.includes('不同的测点 ID'), '中文必须说明换测点 ID 重复测量')
  assert.ok(en.includes('Leave everything blank to keep the original single-point measurement'), '英文必须说明全空保持单点行为')
  assert.ok(en.includes('different position ID'), '英文必须说明换测点 ID 重复测量')
})

function reportWithCapture(captureExtra: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    schema: 'khaen-calibration-measure-report/v1',
    job_id: 'job-1',
    kind: 'single_point_measure',
    project: 'default',
    captures: [{
      channel: 0, sample_rate_hz: 48000, channels: 1, frames: 48000, recorded_unix: 1,
      bytes: 100, sha256: 'a'.repeat(64), artifact: 'captures/ch0.wav',
      ...captureExtra
    }]
  }
}

test('测量报告解析保留新版测点元数据，并兼容旧报告缺失字段', () => {
  const legacy = parseMeasureReport(reportWithCapture())
  assert.equal(legacy.captures[0].position_id, null)
  assert.equal(legacy.captures[0].position_label, null)
  assert.equal(legacy.captures[0].position_role, null)
  assert.equal(legacy.captures[0].position_weight, null)
  const positioned = parseMeasureReport(reportWithCapture({ position_id: 'seat_left', position_label: 'Left seat', position_role: 'validation', position_weight: 0.75 }))
  assert.equal(positioned.captures[0].position_id, 'seat_left')
  assert.equal(positioned.captures[0].position_label, 'Left seat')
  assert.equal(positioned.captures[0].position_role, 'validation')
  assert.equal(positioned.captures[0].position_weight, 0.75)
})

test('测量摘要页面包含已登记测点汇总与中英文案', () => {
  const view = readFileSync(join(ROOT, 'src/views/CalibrationViewV2.vue'), 'utf8')
  assert.match(view, /data-testid="measured-positions"/)
  assert.match(view, /measuredPositions/)
  const zh = readFileSync(join(ROOT, 'src/i18n/messages/calibV3.zh-CN.ts'), 'utf8')
  const en = readFileSync(join(ROOT, 'src/i18n/messages/calibV3.en-US.ts'), 'utf8')
  assert.match(zh, /已登记的测量位置/)
  assert.match(en, /Registered measurement positions/)
})


test('多点测点区默认折叠在后面，不挤占手机首屏的开始测量', () => {
  const view = readFileSync(join(ROOT, 'src/views/CalibrationViewV2.vue'), 'utf8')
  const start = view.indexOf('class="k-btn primary c3-start"')
  const details = view.indexOf('data-testid="measure-position-more"')
  const role = view.indexOf('class="c3-position-role"')
  assert.ok(start >= 0 && details > start && role > details, '折叠测点区必须位于开始测量按钮之后')
  assert.ok(view.includes('data-testid="measure-position-more"') && /<details[^>]*measure-position-more[\s\S]*?<summary>/.test(view), '测点区必须是带摘要的默认折叠 details')
  assert.ok(!/<details[^>]*measure-position-more[^>]*\bopen\b/.test(view), '测点区不能默认展开')
})
