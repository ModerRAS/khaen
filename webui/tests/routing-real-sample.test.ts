import { test } from 'node:test'
import assert from 'node:assert/strict'
import { parseRouting } from '../src/api/routingMatrix.ts'

/**
 * 逐字真实响应：Windows 本机 daemon（target\\debug\\khaen-daemon.exe，端口 18730）
 * 空模型（状态目录无 model.json），真实 HTTP + 真实认证，不是测试序列化。
 */
const RAW = JSON.parse(`{"cells":[],"columns":[],"config_version":0,"crosspoints":[],"graph_id":null,"graph_id_status":"unknown","inputs":[],"latency":null,"ok":true,"outputs":[],"pending_draft":null,"reasons":{"routing":"尚未配置任何路由","latency":"the rt-host channels status does not report current.plan_rate, so the derived latency cannot be converted to milliseconds with the live plan rate; the daemon does not assume 48000 Hz and reports latency=null instead"},"rows":[],"schema":"khaen-routing/v1","source":null,"version":0}`)

test('真实空模型：全空数组 + latency null + unknown 状态，解析不崩', () => {
  const parsed = parseRouting(RAW)
  assert.deepEqual(parsed.inputs, [])
  assert.deepEqual(parsed.outputs, [])
  assert.deepEqual(parsed.cells, [])
  assert.equal(parsed.empty, true)
  assert.equal(parsed.latency, null)
  assert.equal(parsed.graph_id_status, 'unknown')
  assert.equal(parsed.version, 0)
})

test('真实空模型：reasons 按键路径取原文，不是数组', () => {
  const parsed = parseRouting(RAW)
  assert.equal(parsed.reasons.routing, '尚未配置任何路由')
  assert.match(parsed.reasons.latency, /does not assume 48000/)
})

test('真实响应里没有 in/out 别名，只有 in_channel/out_channel', () => {
  const withCell = parseRouting({
    ...RAW,
    cells: [{ connected: true, gain_db: -6.0, in_channel: 'c0', out_channel: 'motu:0' }]
  })
  assert.equal(withCell.cells.length, 1)
  assert.equal(withCell.cells[0].in_channel, 'c0')
  assert.equal(withCell.cells[0].out_channel, 'motu:0')
})
