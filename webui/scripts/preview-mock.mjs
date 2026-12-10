/**
 * 设计预览用静态服务器（**只用于视觉核对，不参与生产**）。
 *
 * 用途：把 dist/ 与一组假 API 一起端起来，让 Playwright 能在没有 daemon 的机器上
 * 截出与 prototype-v2 对齐的页面图。
 *
 * 用法：node scripts/preview-mock.mjs [--port 5180]
 * 纪律：假数据只放在 scripts/preview-data.mjs，页面代码不认识它。
 */
import { createServer } from 'node:http'
import { createHash } from 'node:crypto'
import { readFile } from 'node:fs/promises'
import { extname, join, normalize } from 'node:path'
import { fileURLToPath } from 'node:url'
import { calibrationJobDetails, calibrationJobs, channels, limits, routing } from './preview-data.mjs'

const root = join(fileURLToPath(new URL('..', import.meta.url)), 'dist')
const portArg = process.argv.indexOf('--port')
const port = portArg > 0 ? Number(process.argv[portArg + 1]) : 5180

const MIME = {
  '.html': 'text/html; charset=utf-8',
  '.js': 'text/javascript; charset=utf-8',
  '.css': 'text/css; charset=utf-8',
  '.json': 'application/json; charset=utf-8',
  '.svg': 'image/svg+xml',
  '.png': 'image/png',
  '.woff2': 'font/woff2'
}

const API = {
  '/api/auth/status': { ok: true, configured: true, authenticated: true },
  '/api/auth/session': { authenticated: true, csrf: 'preview-csrf', expires_at: '2027-01-01T00:00:00Z' },
  '/api/routing': routing,
  '/api/channels': channels,
  '/api/limits': limits,
  '/api/bass': {
    ok: true,
    schema: 'khaen-bass/v1',
    version: 7,
    config_version: 7,
    crossovers: [
      {
        id: 'motu:0|motu:1',
        fc_hz: 80,
        low: { channel: 'motu:0', family: 'LR', mode: 'iir', order: 4, taps: null },
        high: { channel: 'motu:1', family: 'LR', mode: 'iir', order: 4, taps: null }
      },
      {
        id: 'motu:0|motu:3',
        fc_hz: 80,
        low: { channel: 'motu:0', family: 'LR', mode: 'iir', order: 4, taps: null },
        high: { channel: 'motu:3', family: 'LR', mode: 'fir', order: 4, taps: 1024 }
      }
    ],
    role_crossovers: [
      {
        role: 'C', channel_id: null, mode: 'iir', taps: null,
        hpf_hz: 80, hpf_type: 'LR4', lpf_hz: 0, lpf_type: 'LR4',
        dc_blocker_hz: null, latency_ms: null, auto_invert: true, source: 'manual'
      }
    ],
    relations: [
      { from_role: 'L', to_sub: 'SW-A', enabled: true },
      { from_role: 'R', to_sub: 'SW-B', enabled: true },
      { from_role: 'C', to_sub: 'SW-A', enabled: false }
    ],
    calibration_suggestion: null,
    sample_rate: 48000,
    reasons: {}
  },
  '/api/sinks': { ok: true, schema: 'khaen-sinks/v1', sinks: [], config_version: 7, device: { wired: false, reason: 'preview' } },
  '/api/aes67/input': {
    ok: true,
    schema: 'khaen-aes67-input/v1',
    available: true,
    path: '/var/lib/khaen/aes67-input.json',
    exists: true,
    sha256: 'a1b2c3d4e5f60718',
    config: {
      schema: 'khaen-aes67-input/v1',
      streams: [
        { name: 'Zidoo', group: '239.69.67.1', port: 5004, payload_type: 97, channels: 2, map: [0, 1], jitter_frames: 8 },
        { name: 'NSP 8ch', group: '239.69.99.1', port: 5099, payload_type: 97, channels: 8, map: [2, 3, 4, 5, 6, 7, 8, 9], jitter_frames: 8 }
      ]
    },
    validation: { ok: true, errors: [] },
    apply: { allowed: true, reason: null, target: 'rt-host' },
    reason: null
  },
  '/api/aes67/sap': {
    ok: true,
    schema: 'khaen-aes67-sap/v1',
    available: true,
    reason: null,
    counters: { datagrams: 18422, announcements: 96, deletions: 2, accepted: 4, rejected: 0, parse_errors: 0, expired: 1 },
    sessions: [
      {
        key: 'sap-1', name: 'Zidoo AES67', sdp_sha256: '11aa22bb33cc44dd',
        received_ms: 420, announce_period_ms: 30000,
        profile: { destination: '239.69.67.1', port: 5004, payload_type: 97, channels: 2, encoding: 'L24', sample_rate_hz: 48000, effective_ptime_us: 1000 }
      },
      {
        key: 'sap-2', name: 'NSP 8ch', sdp_sha256: '55ee66ff77008899',
        received_ms: 810, announce_period_ms: 30000,
        profile: { destination: '239.69.99.1', port: 5099, payload_type: 97, channels: 8, encoding: 'L24', sample_rate_hz: 48000, effective_ptime_us: 1000 }
      }
    ]
  },
  '/api/calibration/jobs': calibrationJobs,
  '/api/calibration/wizard': {
    ok: true,
    schema: 'khaen-calibration-wizard/v1',
    available: true,
    config: null,
    defaults: null,
    saved: false,
    updated_at: null,
    reasons: {}
  },
  '/api/calibration/wizard/state': {
    ok: true,
    schema: 'khaen-calibration-wizard-state/v1',
    current_step: 1,
    steps: [],
    active_job_id: null,
    last_job_id: null,
    measurement: null,
    snapshot: null,
    updated_at: null,
    reasons: {}
  },
  '/api/motu': {
    ok: true,
    schema: 'khaen-motu/v1',
    detected: true,
    model: 'UltraLite mk5',
    card_id: 'UL5L-0123',
    card_index: 0,
    control_reachable: true,
    reason: 'detected',
    reason_detail: 'ready',
    channel_count: 2,
    channels: [
      { channel: 1, name: 'Main 1', datastore: { key: 'koBusFader', index: 0 } },
      { channel: 2, name: 'Main 2', datastore: { key: 'koBusFader', index: 1 } }
    ],
    mute: false,
    vol: [
      { channel: 1, name: 'Main 1', datastore: { key: 'koBusFader', index: 0 }, linear: 1, db: 0 },
      { channel: 2, name: 'Main 2', datastore: { key: 'koBusFader', index: 1 }, linear: 0.5, db: -6.020599913279624 }
    ],
    state: {
      sample_rate_hz: 48000,
      main_trim: 31,
      main_bus_mute: false,
      device: { model_id: 'UL5L', name: 'UltraLite mk5', version: '1.0.0', api_version: 10 },
      missing: []
    },
    read_error: null,
    write: {
      status: 'wired',
      single_key: true,
      readback: true,
      two_phase: true,
      batch: false,
      max_channels_per_request: 2,
      reason: null
    },
    not_wired: [],
    reasons: {},
    cache: { age_ms: 400, stale: false, last_error: null }
  },
  '/api/status': {
    ok: true,
    schema: 'khaen-status/v1',
    daemon: { version: 'preview', uptime_s: 3600, bind: '127.0.0.1' },
    host_link: { connected: true, since: null, socket: '/run/khaen/rt-host.sock', status_age_ms: 12 },
    state: { value: 'running', muted: false, safe: false, last_error: null },
    plan: { graph_id: 'graph-preview', sha256: null, version: 7, latency_samples: 511, applied_at: null, source: 'rt-host' },
    format: {
      plan_rate: 48000,
      device_rate: 48000,
      rate_asserted: true,
      block_frames: 128,
      channels: 22,
      encoding: 'pcm24',
      aes67: { channels: 10, map: null, pt: 97, group: '239.69.67.1', port: 5004 }
    },
    input: { packets: 89591290, underruns: 0, jitter_fill: 263, ssrc: null, queue_full_drops: 0, recv_errors: 0 },
    output: { blocks: 2912040, xruns: 0, out_errors: 0, bytes_written: null },
    not_wired: [],
    reasons: {}
  },
  '/api/meta': { ok: true, version: 'preview', schema: 'khaen-meta/v1' },
  '/api/plan/history': {
    ok: true,
    schema: 'khaen-plan-history/v1',
    current: { version: 7, graph_id: 'graph-preview' },
    available_versions: [4, 5, 6],
    entries: [
      { version: 7, source: 'commit', recorded_at: '2026-12-09T21:14:03Z', graph_id: 'graph-preview', latency_samples: 511 },
      { version: 6, source: 'commit', recorded_at: '2026-12-09T19:02:41Z', graph_id: 'graph-preview', latency_samples: 511 },
      { version: 5, source: 'commit', recorded_at: '2026-12-08T16:44:10Z', graph_id: 'graph-preview', latency_samples: 511 }
    ]
  },
  '/healthz': { ok: true, version: 'preview' }
}

function json(response, body) {
  const text = JSON.stringify(body)
  response.writeHead(200, { 'Content-Type': 'application/json; charset=utf-8', 'Content-Length': Buffer.byteLength(text) })
  response.end(text)
}

const server = createServer(async (request, response) => {
  const url = new URL(request.url ?? '/', 'http://localhost')
  // 只读端点固定返回 fixture；写方法必须落到下面的处理器（否则 POST 会被 GET 睁眼说 200）。
  if ((request.method === 'GET' || request.method === 'HEAD') && url.pathname in API) {
    json(response, API[url.pathname])
    return
  }
  // 单通道写入（docs/API.md §5 PUT /api/channels/{id}）：预览里回 idempotent 成功
  if (url.pathname.startsWith('/api/channels/') && request.method === 'PUT') {
    const id = url.pathname.slice('/api/channels/'.length)
    json(response, {
      ok: true,
      channel: { id },
      version: 8,
      config_version: 8,
      apply_at: new Date().toISOString(),
      graph_id: 'graph-preview'
    })
    return
  }
  // 方案上传 / 回滚 / 共享 commit：预览里全部回「真实形状」的成功回执
  if (url.pathname === '/api/plan/upload' && request.method === 'POST') {
    const chunks = []
    for await (const chunk of request) chunks.push(chunk)
    const bytes = Buffer.concat(chunks)
    const sha = createHash('sha256').update(bytes).digest('hex')
    json(response, {
      ok: true,
      sha256: sha,
      stored_path: '/var/lib/khaen/plans/' + sha + '.bin',
      dedup: false,
      graph_id: null,
      segments: ['content', 'crossover', 'matrix', 'protection', 'routing'],
      segment_count: 5,
      latency_samples: 511
    })
    return
  }
  if (url.pathname === '/api/calibration/jobs' && request.method === 'POST') {
    response.writeHead(202, { 'Content-Type': 'application/json', Location: '/api/calibration/jobs/cal-2026-12-10-a1' })
    response.end(JSON.stringify({ ok: true, job_id: 'cal-2026-12-10-a1', location: '/api/calibration/jobs/cal-2026-12-10-a1' }))
    return
  }
  if (url.pathname === '/api/rollback' && request.method === 'POST') {
    json(response, {
      ok: true,
      surface: 'rollback',
      engine_token: 'preview-rollback-token',
      planned_version: 8,
      rolled_back_to: 6,
      changed: true,
      graph_id: 'graph-preview'
    })
    return
  }
  if (url.pathname === '/api/commit' && request.method === 'POST') {
    json(response, { ok: true, applied: true, version: 8, graph_id: 'graph-preview' })
    return
  }
  if (url.pathname.startsWith('/api/calibration/jobs/')) {
    const id = url.pathname.slice('/api/calibration/jobs/'.length)
    const detail = calibrationJobDetails[id]
    if (detail !== undefined) {
      json(response, detail)
      return
    }
  }
  if (url.pathname.startsWith('/api/')) {
    response.writeHead(404, { 'Content-Type': 'application/json' })
    response.end(JSON.stringify({ ok: false, error: { code: 'not_found', message: 'endpoint not provided by this preview' } }))
    return
  }
  const relative = normalize(url.pathname === '/' ? '/index.html' : url.pathname).replace(/^([/\\])+/, '')
  try {
    const body = await readFile(join(root, relative))
    response.writeHead(200, { 'Content-Type': MIME[extname(relative)] ?? 'application/octet-stream' })
    response.end(body)
  } catch {
    const fallback = await readFile(join(root, 'index.html'))
    response.writeHead(200, { 'Content-Type': MIME['.html'] })
    response.end(fallback)
  }
})

server.listen(port, '127.0.0.1', () => {
  console.log('preview listening on http://127.0.0.1:' + port)
})
