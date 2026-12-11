/**
 * SSE 实时帧合并（src/stores/live.ts applyLiveFrame）：
 * 只允许「会变的数字/运行态」进入状态；配置类字段必须保持 HTTP 拉取的值；
 * 有未应用草稿（paused）时整帧丢弃；坏帧不得清空现有数据。
 */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { applyLiveFrame, liveState } from '../src/stores/live.ts'
import type { StatusResponse } from '../src/api/status.ts'

function base(): StatusResponse {
  return {
    state: { run_state: 'running', mode: 'aes67' },
    format: { plan_rate: 48000, channels: 8 },
    input: { underruns: 1, jitter_fill: 10, blocks: 100 },
    output: { blocks: 200, xruns: 0 },
    calibration: { status: 'idle', progress: 0 }
  } as unknown as StatusResponse
}

test('live frame updates volatile numbers only', () => {
  liveState.paused = false
  const current = base()
  const next = applyLiveFrame(current, {
    state: { run_state: 'stopped', mode: 'off', extra: 'x' },
    format: { plan_rate: 96000 },
    input: { underruns: 5, jitter_fill: 3, blocks: 150 },
    output: { blocks: 300, xruns: 2 },
    calibration: { progress: 40 }
  })
  assert.ok(next)
  assert.equal(next.state.run_state, 'stopped')
  assert.equal(next.state.mode, 'off')
  assert.equal(next.input.underruns, 5)
  assert.equal(next.output.xruns, 2)
  // 配置字段不被 SSE 覆盖
  assert.equal(next.format.plan_rate, 48000)
  assert.equal(next.format.channels, 8)
})

test('paused drops the frame entirely', () => {
  liveState.paused = true
  const current = base()
  const next = applyLiveFrame(current, { input: { underruns: 99 } })
  assert.equal(next, current)
  assert.equal(next?.input.underruns, 1)
})

test('bad frames keep the last good data', () => {
  liveState.paused = false
  const current = base()
  assert.equal(applyLiveFrame(current, null), current)
  assert.equal(applyLiveFrame(current, 'nope'), current)
  assert.equal(applyLiveFrame(null, { input: {} }), null)
})
