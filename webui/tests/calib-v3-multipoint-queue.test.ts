import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

import {
  createCalibV3Controller,
  createInitialCalibV3State,
  type CalibV3Api,
  type CalibV3MeasureJobRequest
} from '../src/stores/calibV3.ts'

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')

/** Deterministic fake timer queue: tests decide exactly when a poll happens. */
function makeScheduler() {
  let nextId = 1
  const tasks = new Map<number, () => void>()
  return {
    schedule(callback: () => void) {
      const id = nextId++
      tasks.set(id, callback)
      return id
    },
    cancel(handle: unknown) {
      tasks.delete(handle as number)
    },
    pending() {
      return tasks.size
    },
    async runNext() {
      const entry = tasks.entries().next()
      if (entry.done) throw new Error('no scheduled poll')
      const [id, callback] = entry.value
      tasks.delete(id)
      callback()
      await flush()
    }
  }
}

async function flush(): Promise<void> {
  for (let i = 0; i < 12; i += 1) await Promise.resolve()
  await new Promise<void>((resolveTick) => setImmediate(resolveTick))
}

interface HarnessOptions {
  /** Scripted statuses per job id, one per getJob call; the last value repeats. */
  statuses?: Record<string, Array<'queued' | 'running' | 'succeeded' | 'failed' | 'cancelled'>>
  cancelDelay?: Promise<void>
}

function makeHarness(options: HarnessOptions = {}) {
  const state = createInitialCalibV3State()
  state.audible = true
  state.project = 'default'
  state.channelsText = '0'
  state.levelText = '-20'
  state.targetSplEnabled = false
  state.subBandEnabled = false
  state.positionIdText = ''
  state.positionLabelText = ''
  state.positionRole = 'design'
  state.positionWeightText = ''

  const requests: CalibV3MeasureJobRequest[] = []
  const statusCalls = new Map<string, number>()
  let savedPositionReads = 0
  let cancelCalls = 0
  const api = {
    async createMeasureJob(request: CalibV3MeasureJobRequest) {
      requests.push(request)
      return { job_id: `job-${requests.length}` }
    },
    async getJob(jobId: string) {
      const calls = statusCalls.get(jobId) ?? 0
      statusCalls.set(jobId, calls + 1)
      const script = options.statuses?.[jobId] ?? ['succeeded']
      const status = script[Math.min(calls, script.length - 1)]
      return { job: { id: jobId, status, artifacts: [] } }
    },
    async getMeasurementPositions() {
      savedPositionReads += 1
      return { project: 'default', positions: [] }
    },
    async downloadArtifact(): Promise<never> {
      throw new Error('unexpected artifact download: tests use jobs without report artifacts')
    },
    async cancelJob(jobId: string) {
      cancelCalls += 1
      if (options.cancelDelay !== undefined) await options.cancelDelay
      return { job_id: jobId }
    }
  } as unknown as CalibV3Api
  const scheduler = makeScheduler()
  const controller = createCalibV3Controller(state, {
    api,
    schedule: scheduler.schedule,
    cancel: scheduler.cancel,
    intervalMs: 1000
  })
  return {
    state,
    controller,
    scheduler,
    requests,
    stats: () => ({ savedPositionReads, cancelCalls })
  }
}

function addPosition(controller: ReturnType<typeof createCalibV3Controller>, draft: { id: string; label?: string; role?: string; weight?: string }) {
  controller.setMeasurePositionDraft({
    positionIdText: draft.id,
    positionLabelText: draft.label ?? '',
    positionRole: draft.role ?? 'design',
    positionWeightText: draft.weight ?? ''
  })
  return controller.addMeasurementPosition()
}

test('测点队列：只接受有效且带 ID 的草稿，加入存快照，可删除一项', () => {
  const { state, controller } = makeHarness()

  // 空草稿不能加入队列（仍保持普通单次测量）。
  assert.equal(controller.addMeasurementPosition().ok, false)
  assert.equal(state.measure.positionQueue.length, 0)

  // 非法权重拒绝，不改队列。
  assert.equal(addPosition(controller, { id: 'seat1', weight: '9' }).ok, false)
  assert.equal(state.measure.positionQueue.length, 0)

  // 填了名称但没 ID 也拒绝。
  controller.setMeasurePositionDraft({ positionIdText: '', positionLabelText: '前排', positionRole: 'design', positionWeightText: '' })
  assert.equal(controller.addMeasurementPosition().ok, false)
  assert.equal(state.measure.positionQueue.length, 0)

  assert.equal(addPosition(controller, { id: 'seat1', label: '前排', role: 'design', weight: '1.5' }).ok, true)
  // 加入后继续编辑草稿，已加入的队列项保持不变。
  controller.setMeasurePositionDraft({ positionIdText: 'draft-edited', positionLabelText: 'changed', positionRole: 'validation', positionWeightText: '0.5' })
  assert.equal(controller.addMeasurementPosition().ok, true)
  // 上面这个 add 加的是编辑后的草稿；队列第一项必须是第一次加入时的快照。
  assert.deepEqual(state.measure.positionQueue[0], {
    position_id: 'seat1',
    position_label: '前排',
    position_role: 'design',
    position_weight: 1.5
  })
  assert.equal(state.measure.positionQueue.length, 2)
  assert.deepEqual(state.measure.positionQueue[1], {
    position_id: 'draft-edited',
    position_label: 'changed',
    position_role: 'validation',
    position_weight: 0.5
  })

  // 删除第一项后剩下第二项；越界删除无效。
  assert.equal(controller.removeMeasurementPosition(0).ok, true)
  assert.deepEqual(state.measure.positionQueue.map((item) => item.position_id), ['draft-edited'])
  assert.equal(controller.removeMeasurementPosition(9).ok, false)
  assert.equal(state.measure.positionQueue.length, 1)
})

test('测点队列：按顺序逐个创建 single_point_measure，仅在 succeeded 后启动下一个', async () => {
  const { state, controller, scheduler, requests, stats } = makeHarness({
    statuses: {
      'job-1': ['running', 'succeeded'],
      'job-2': ['succeeded']
    }
  })
  assert.equal(addPosition(controller, { id: 'seat1', label: '前排', role: 'design', weight: '1.5' }).ok, true)
  assert.equal(addPosition(controller, { id: 'seat2', label: '后排', role: 'validation', weight: '0.8' }).ok, true)

  const started = await controller.startMeasurement()
  assert.equal(started.ok, true)
  assert.equal(requests.length, 1, '只创建第一个测点的任务')
  assert.equal(state.measure.queueStatus, 'running')
  assert.equal(state.measure.queueIndex, 0)
  assert.equal(requests[0].kind, 'single_point_measure')
  assert.equal(requests[0].inputs.audible, true)
  assert.equal(requests[0].inputs.position_id, 'seat1')
  assert.equal(requests[0].inputs.position_label, '前排')
  assert.equal(requests[0].inputs.position_role, 'design')
  assert.equal(requests[0].inputs.position_weight, 1.5)

  // 第一次轮询仍 running：不能提前创建第二个任务，调度下一次读取。
  await scheduler.runNext()
  assert.equal(state.measure.queueIndex, 0)
  assert.equal(requests.length, 1)
  assert.equal(scheduler.pending(), 1)

  // 第一次 succeeded：才创建第二个任务，并切换草稿元数据。
  await scheduler.runNext()
  assert.equal(requests.length, 2, '第一个测点 succeeded 后才创建第二个')
  assert.equal(state.measure.queueIndex, 1)
  assert.equal(state.measure.queueCompleted, 1)
  assert.equal(state.measure.queueStatus, 'running')
  assert.equal(state.measure.phase, 'running')
  assert.equal(requests[1].kind, 'single_point_measure')
  assert.equal(requests[1].inputs.position_id, 'seat2')
  assert.equal(requests[1].inputs.position_label, '后排')
  assert.equal(requests[1].inputs.position_role, 'validation')
  assert.equal(requests[1].inputs.position_weight, 0.8)
  assert.deepEqual({ id: state.positionIdText, label: state.positionLabelText, role: state.positionRole, weight: state.positionWeightText }, {
    id: 'seat2', label: '后排', role: 'validation', weight: '0.8'
  })
  assert.equal(stats().savedPositionReads, 1, '每个 succeeded 后都重读已保存测点')
  assert.equal(scheduler.pending(), 1)

  // 第二个 succeeded：整体成功，不再创建任务。
  await scheduler.runNext()
  assert.equal(requests.length, 2)
  assert.equal(state.measure.queueStatus, 'succeeded')
  assert.equal(state.measure.phase, 'succeeded')
  assert.equal(state.measure.queueIndex, 1)
  assert.equal(state.measure.queueCompleted, 2)
  assert.equal(state.measure.polling, false)
  assert.equal(scheduler.pending(), 0)
})

test('测点队列：失败立即停止，不创建下一个测点，也不宣称成功', async () => {
  const { state, controller, scheduler, requests } = makeHarness({
    statuses: {
      'job-1': ['succeeded'],
      'job-2': ['failed']
    }
  })
  for (const id of ['seat1', 'seat2', 'seat3']) assert.equal(addPosition(controller, { id }).ok, true)

  assert.equal((await controller.startMeasurement()).ok, true)
  await scheduler.runNext() // job-1 succeeded -> job-2 created
  assert.equal(requests.length, 2)
  assert.equal(requests[1].inputs.position_id, 'seat2')

  await scheduler.runNext() // job-2 failed
  assert.equal(state.measure.phase, 'failed')
  assert.equal(state.measure.queueStatus, 'failed')
  assert.equal(state.measure.queueIndex, 1, '停在失败项，不前进到 seat3')
  assert.equal(state.measure.queueCompleted, 1, '只计已完成项')
  assert.equal(requests.length, 2, '失败后绝不能创建 seat3 的任务')
  assert.equal(state.measure.polling, false)
  assert.equal(scheduler.pending(), 0)
})

test('测点队列：取消后即使轮询返回 succeeded 也不再启动下一项', async () => {
  let releaseCancel!: () => void
  const cancelDelay = new Promise<void>((resolveCancel) => { releaseCancel = resolveCancel })
  const { state, controller, scheduler, requests } = makeHarness({
    statuses: { 'job-1': ['running', 'running', 'succeeded'] },
    cancelDelay
  })
  assert.equal(addPosition(controller, { id: 'seat1' }).ok, true)
  assert.equal(addPosition(controller, { id: 'seat2' }).ok, true)
  assert.equal((await controller.startMeasurement()).ok, true)
  await scheduler.runNext() // first running

  // 第一个取消请求在途：再次点击取消不会重复发请求。
  const firstCancel = controller.cancelMeasurement()
  const secondCancel = await controller.cancelMeasurement()
  assert.equal(secondCancel.ok, false)
  releaseCancel()
  await firstCancel
  assert.equal(state.measure.queueStatus, 'cancelled')
  assert.equal(state.measure.phase, 'cancelled', '取消已受理的排队运行不能显示成功')
  assert.equal(state.measure.polling, false, '取消后停止轮询')
  assert.equal(scheduler.pending(), 0, '取消后不得再排下一轮轮询')
  assert.equal(requests.length, 1)
  assert.equal(state.measure.queueCompleted, 0)
})

test('空队列保持旧单次测量行为：位置全空时不发 position_*，且不进入队列状态', async () => {
  const { state, controller, scheduler, requests } = makeHarness({ statuses: { 'job-1': ['succeeded'] } })
  const started = await controller.startMeasurement()
  assert.equal(started.ok, true)
  assert.equal(requests.length, 1)
  assert.equal(requests[0].kind, 'single_point_measure')
  assert.equal(requests[0].inputs.audible, true)
  assert.equal(requests[0].inputs.project, 'default')
  assert.deepEqual(requests[0].inputs.channels, [0])
  assert.equal(requests[0].inputs.level_dbfs, -20)
  for (const key of ['position_id', 'position_label', 'position_role', 'position_weight']) {
    assert.equal(Object.prototype.hasOwnProperty.call(requests[0].inputs, key), false, `单点空草稿不得发送 ${key}`)
  }
  assert.equal(state.measure.queueStatus, 'idle')
  await scheduler.runNext()
  assert.equal(state.measure.phase, 'succeeded')
  assert.equal(state.measure.queueStatus, 'idle')
  assert.equal(requests.length, 1)
})

test('空队列时单点草稿里的位置元数据仍按旧路径发送', async () => {
  const { state, controller, scheduler, requests } = makeHarness({ statuses: { 'job-1': ['succeeded'] } })
  controller.setMeasurePositionDraft({ positionIdText: 'solo', positionLabelText: '', positionRole: 'validation', positionWeightText: '1.25' })
  assert.equal((await controller.startMeasurement()).ok, true)
  assert.equal(requests[0].inputs.position_id, 'solo')
  assert.equal(requests[0].inputs.position_role, 'validation')
  assert.equal(requests[0].inputs.position_weight, 1.25)
  assert.equal(state.measure.positionQueue.length, 0)
  await scheduler.runNext()
  assert.equal(state.measure.queueStatus, 'idle')
  assert.equal(state.measure.phase, 'succeeded')
})

test('开始测量后排队期间重复点击不会创建第二个任务；未勾选可听确认时连队列也不启动', async () => {
  const { state, controller, scheduler, requests } = makeHarness({ statuses: { 'job-1': ['running', 'succeeded'] } })
  assert.equal(addPosition(controller, { id: 'seat1' }).ok, true)
  state.audible = false
  const blocked = await controller.startMeasurement()
  assert.equal(blocked.ok, false)
  assert.equal(requests.length, 0, '未确认可听前不得发出任何任务')
  assert.equal(state.measure.queueStatus, 'idle', '本地守卫拦下时队列尚未开始')

  state.audible = true
  assert.equal((await controller.startMeasurement()).ok, true)
  const duplicate = await controller.startMeasurement()
  assert.equal(duplicate.ok, false)
  assert.equal(requests.length, 1, '运行中重复点击必须被挡住')
  await scheduler.runNext() // running
  await scheduler.runNext() // succeeded
  assert.equal(state.measure.queueStatus, 'succeeded')
})

test('第 1 步页面绑定测点队列入口、列表、移除、开始按钮与进度文案', () => {
  const view = readFileSync(join(ROOT, 'src/views/CalibrationViewV2.vue'), 'utf8')
  assert.ok(view.includes('calibV3Controller.addMeasurementPosition()'), '加入测点列表必须调用 store 校验')
  assert.ok(view.includes('calibV3Controller.removeMeasurementPosition(index)'), '每个队列项必须可移除')
  assert.ok(view.includes('state.measure.positionQueue.length > 0'), '界面必须区分队列模式与单次模式')
  assert.ok(view.includes('v-for="(item, index) in state.measure.positionQueue"'), '必须列出队列项')
  assert.ok(view.includes('item.position_role'), '队列项必须显示角色')
  assert.ok(view.includes('item.position_weight'), '队列项必须显示权重')
  assert.ok(view.includes('item.position_label'), '队列项必须显示名称')
  assert.ok(view.includes("t('calibV3.step1.queueProgress'"), '运行中必须显示第 N/M 个测点进度')
  assert.ok(view.includes("t('calibV3.step1.queueAllSucceeded'"), '全部完成必须显示成功状态')
  assert.ok(view.includes("t('calibV3.step1.queueFailed'"), '任一失败必须显示失败状态')
  assert.ok(view.includes("t('calibV3.step1.queueCancelled'"), '取消必须显示取消状态')
  assert.ok(view.includes(':disabled="!canStartMeasure"'), '队列模式下继续用同一个开始按钮及守卫')
  assert.ok(view.includes('calibV3Controller.startMeasurement()'), '开始按钮仍只调用 store.startMeasurement')
  assert.ok(view.includes('v-model="state.positionIdText"'), '原有可选测点草稿绑定必须保留')
  assert.ok(view.includes('state.audible'), '可听确认仍由原有状态控制')
})

test('中英文案包含队列入口、进度、状态、剩余项与忙碌提示', () => {
  const zh = readFileSync(join(ROOT, 'src/i18n/messages/calibV3.zh-CN.ts'), 'utf8')
  const en = readFileSync(join(ROOT, 'src/i18n/messages/calibV3.en-US.ts'), 'utf8')
  for (const key of ['queueAdd', 'queueEmpty', 'queueRemove', 'queueProgress', 'queueAllSucceeded', 'queueFailed', 'queueCancelled', 'queueRemaining', 'queueBusy']) {
    assert.ok(zh.includes(`${key}:`), `zh-CN 缺少 ${key}`)
    assert.ok(en.includes(`${key}:`), `en-US 缺少 ${key}`)
  }
  assert.match(zh, /加入测点列表/)
  assert.match(en, /Add position to list/)
  assert.match(zh, /正在测量第 \{current\}\/\{total\} 个测点：\{id\}/)
  assert.match(en, /Measuring position \{current\} of \{total\}: \{id\}/)
  assert.match(zh, /尚未开始（\{count\} 个）/)
  assert.match(en, /Not started yet \(\{count\}\)/)
})
