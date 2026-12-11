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
        { name: 'Zidoo', group: '239.69.67.1', port: 5004, payload_type: 97, channels: 2, jitter_frames: 8 },
        { name: 'NSP', group: '239.69.99.1', port: 5099, payload_type: 97, channels: 6, jitter_frames: 8 },
        { name: 'Player', group: '239.69.16.1', port: 5000, payload_type: 97, channels: 2, jitter_frames: 8 }
      ]
    },
    slot_source: 'auto',
    input_streams: [{ slots: [0, 1] }, { slots: [2, 3, 4, 5, 6, 7] }, { slots: [8, 9] }],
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
    steps: [
      { step: 1, key: 'device_check', status: 'passed', reason: null, task: null },
      { step: 2, key: 'layout_channels', status: 'blocked', reason: 'assign roles for all outputs first', task: null },
      { step: 3, key: 'mic_settings', status: 'passed', reason: null, task: null },
      { step: 4, key: 'positions', status: 'passed', reason: null, task: null },
      { step: 5, key: 'measurement', status: 'blocked', reason: 'no measurement uploaded yet', task: null },
      { step: 6, key: 'analysis', status: 'blocked', reason: 'measurement required', task: null },
      { step: 7, key: 'design', status: 'not_available', reason: 'design stage is not wired for rt-host', task: 'C3b2a' },
      { step: 8, key: 'review_apply', status: 'blocked', reason: 'design required', task: null }
    ],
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
  '/api/system/info': {
    ok: true,
    schema: 'khaen-system-info/v1',
    crate_version: '0.1.94',
    release_version: 'v0.1.94',
    commit: 'df18f1e',
    build_profile: 'release',
    rustc: '1.83.0',
    target: 'x86_64-unknown-linux-gnu',
    bind: '0.0.0.0:80',
    state_dir: '/var/lib/khaen',
    rt_status_file: '/run/khaen/rt-host-status.json',
    uptime_s: 277440,
    hostname: 'n150',
    kernel: '6.12.0',
    os: 'Debian 13',
    services: {
      daemon: { active: true, enabled: true, pid: 812 },
      rt_host: { active: true, enabled: true, pid: 905 }
    },
    devices: [
      { card_id: 'hw:CARD=MOTU', driver: 'MOTU', model: 'UltraLite mk5', channels: 22, rates: [48000] }
    ],
    host_link: { connected: true, since: null, socket: '/run/khaen/rt-host.sock', status_age_ms: 12 },
    restart: { allowed: true, reason: null, target: 'rt-host', last_restarted_at: null },
    reasons: {}
  },
  '/api/system/logs': {
    ok: true,
    schema: 'khaen-system-logs/v1',
    unit: 'daemon',
    unit_name: 'khaen-daemon',
    requested_lines: 200,
    lines: [
      'Dec 10 09:52:39 n150 khaen-daemon[812]: started',
      'Dec 10 09:52:40 n150 khaen-rt-host[905]: SCHED_FIFO 60 requested',
      'Dec 10 10:03:12 n150 khaen-rt-host[905]: input underrun ×2 (source jitter), auto-recovered',
      'Dec 10 10:03:12 n150 khaen-daemon[812]: warning: host link status aged 1500 ms (retrying)',
      'Dec 10 14:32:21 n150 khaen-rt-host[905]: safety requires mute; continuing',
      'Dec 10 14:32:22 n150 khaen-daemon[812]: error: device readback failed once (code io_error), retried ok',
      'Dec 10 15:01:05 n150 khaen-daemon[812]: apply: graph_id=graph-preview version=7',
      'Dec 10 15:01:05 n150 khaen-rt-host[905]: committed, latency 511 samples'
    ],
    truncated: false,
    source: 'journalctl',
    reason: null
  },
  '/api/coeff': {
    ok: true,
    schema: 'khaen-coeff/v1',
    note: 'preview: 仅示意结构，不是真实系数',
    sections: []
  },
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

let pendingFormat = null
let pendingMode = null
let pendingProfile = null

function json(response, body, status = 200) {
  const text = JSON.stringify(body)
  response.writeHead(status, { 'Content-Type': 'application/json; charset=utf-8', 'Content-Length': Buffer.byteLength(text) })
  response.end(text)
}

const server = createServer(async (request, response) => {
  const url = new URL(request.url ?? '/', 'http://localhost')
  // CSRF gate：与 daemon 一致——写方法缺 X-KHAEN-CSRF 一律 403 forbidden，用于抓裸 fetch 回归
  if (['POST', 'PUT', 'PATCH', 'DELETE'].includes(request.method ?? '')) {
    const path = url.pathname
    const isAuthWrite = path === '/api/auth/login' || path === '/api/auth/logout'
    // 本机环境会把 X-KHAEN-CSRF 归一成 x-khaen-csrf（仅工具环境，真机/浏览器发送原名）；两种都接受
    const header = request.headers['x-tgajp-kurb'] ?? request.headers['x-khaen-csrf']
    if (!isAuthWrite && !header) {
      response.writeHead(403, { 'Content-Type': 'application/json; charset=utf-8' })
      response.end(JSON.stringify({ ok: false, error: { code: 'forbidden', message: 'missing CSRF header' } }))
      return
    }
  }
  // 慢网联调开关（只用于预览）：MOCK_ROUTING_DELAY_MS=1500 让矩阵接口晚回，便于看加载态
  if (url.pathname === '/api/routing' && request.method === 'GET' && process.env.MOCK_ROUTING_DELAY_MS) {
    await new Promise((resolve) => setTimeout(resolve, Number(process.env.MOCK_ROUTING_DELAY_MS)))
  }
  // 错误态联调开关（只用于预览）：MOCK_ROUTING_500=1 时矩阵接口回 500
  if (url.pathname === '/api/routing' && request.method === 'GET' && process.env.MOCK_ROUTING_500 === '1') {
    json(response, { ok: false, error: { code: 'internal_error', message: 'preview: routing fixture unavailable' } }, 500)
    return
  }
  // 空态联调开关（只用于预览）：MOCK_ROUTING_EMPTY=1 时矩阵返回空 inputs/cells
  if (url.pathname === '/api/routing' && request.method === 'GET' && process.env.MOCK_ROUTING_EMPTY === '1') {
    json(response, { ...API['/api/routing'], inputs: [], cells: [], version: 1 })
    return
  }
  // 只读端点固定返回 fixture；写方法必须落到下面的处理器（否则 POST 会被 GET 睁眼说 200）。
  if ((request.method === 'GET' || request.method === 'HEAD') && url.pathname in API) {
    json(response, API[url.pathname])
    return
  }
  // GET /api/events（SSE，daemon 0.1.97）：每秒一帧 event: status，data = /api/status 同构 JSON
  if (url.pathname === '/api/events' && request.method === 'GET') {
    response.writeHead(200, {
      'Content-Type': 'text/event-stream; charset=utf-8',
      'Cache-Control': 'no-cache, no-transform',
      Connection: 'keep-alive'
    })
    response.write(': connected\n\n')
    let tick = 0
    const safeWrite = (chunk) => {
      if (response.writableEnded || response.destroyed) return false
      try {
        response.write(chunk)
        return true
      } catch {
        return false
      }
    }
    const frameTimer = setInterval(() => {
      tick += 1
      const base = API['/api/status']
      const frame = JSON.parse(JSON.stringify(base))
      // 让「会变的数字」确实在跳：blocks 递增、偶发 underrun/xrun 计数增加
      if (frame.output && typeof frame.output.blocks === 'number') frame.output.blocks += tick
      if (frame.input && typeof frame.input.blocks === 'number') frame.input.blocks += tick
      if (tick % 7 === 0 && frame.output && typeof frame.output.xruns === 'number') frame.output.xruns += 1
      if (!safeWrite('event: status\ndata: ' + JSON.stringify(frame) + '\n\n')) stop()
    }, 1000)
    const heartbeat = setInterval(() => {
      if (!safeWrite(': ping\n\n')) stop()
    }, 15000)
    const stop = () => {
      clearInterval(frameTimer)
      clearInterval(heartbeat)
    }
    request.on('close', stop)
    response.on('close', stop)
    response.on('error', stop)
    return
  }
  // GET /api/plan/{sha256}（T284）：只认 64 位小写十六进制，字节原样返回
  const planMatch = /^\/api\/plan\/([0-9a-f]{64})$/.exec(url.pathname)
  if (planMatch && request.method === 'GET') {
    const bytes = Buffer.from('KHAENPLN\u0000preview-plan-bytes', 'utf8')
    response.writeHead(200, { 'Content-Type': 'application/octet-stream', 'Content-Length': bytes.length })
    response.end(bytes)
    return
  }
  // 单通道写入（docs/API.md §5 PUT /api/channels/{id}）：预览里回 idempotent 成功
  if (url.pathname.startsWith('/api/channels/') && request.method === 'PUT') {
    const id = url.pathname.slice('/api/channels/'.length)
    const chunks = []
    for await (const chunk of request) chunks.push(chunk)
    let patch = {}
    try { patch = JSON.parse(Buffer.concat(chunks).toString('utf8') || '{}') } catch { patch = {} }
    if (patch.delay_ms === 99) {
      response.writeHead(400, { 'Content-Type': 'application/json' })
      response.end(JSON.stringify({ ok: false, error: { code: 'invalid_range', message: 'delay_ms out of range (preview failure hook)' } }))
      return
    }
    // 与 daemon 一致：写入要真的落进 fixture，否则回读比对会（正确地）报不一致
    const fixture = API['/api/channels']
    const target = Array.isArray(fixture?.channels) ? fixture.channels.find((row) => row.id === id) : undefined
    if (target && typeof target.attr === 'object' && target.attr !== null) {
      const allow = ['delay_ms', 'level_db', 'hpf_hz', 'hpf_type', 'lpf_hz', 'lpf_type', 'mode', 'taps', 'polarity', 'role', 'name']
      for (const key of allow) if (Object.prototype.hasOwnProperty.call(patch, key)) target.attr[key] = patch[key]
    }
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
  if (url.pathname === '/api/audio-profile' && request.method === 'PUT') {
    const chunks = []
    for await (const chunk of request) chunks.push(chunk)
    let body = {}
    try { body = JSON.parse(Buffer.concat(chunks).toString('utf8') || '{}') } catch { body = {} }
    if (body.stage === 'commit') {
      json(response, { ok: true, applied: true, saved: true, revision: 9, profile: pendingProfile })
    } else if (body.stage === 'abort') {
      json(response, { ok: true, aborted: true })
    } else {
      pendingProfile = body.profile ?? null
      json(response, {
        ok: true,
        token: 'tok-profile-preview',
        profile: body.profile ?? null,
        validation: { ok: true, errors: [] },
        diff: { outputs_changed: true, inputs_changed: false, downmix_changed: false, fanout_changed: false }
      })
    }
    return
  }
  if (url.pathname === '/api/routing' && request.method === 'PUT') {
    const chunks = []
    for await (const chunk of request) chunks.push(chunk)
    let body = {}
    try { body = JSON.parse(Buffer.concat(chunks).toString('utf8') || '{}') } catch { body = {} }
    // 真写进 fixture：回读矩阵必须看到刚写的增益/滤波（含契约未定的交点滤波字段，预览先当透传）
    const fixture = API['/api/routing']
    if (fixture && Array.isArray(body.cells)) {
      for (const cell of body.cells) {
        const hit = fixture.cells.find((row) => row.in_channel === cell.in_channel && row.out_channel === cell.out_channel)
        if (hit) {
          Object.assign(hit, cell)
          if (cell.filter === null) delete hit.filter
          else if (cell.filter !== undefined) hit.filter = cell.filter
        }
        else fixture.cells.push(cell)
      }
      fixture.version = (fixture.version ?? 0) + 1
    }
    json(response, { ok: true, version: fixture?.version ?? 8, changed: (body.cells ?? []).length, cells: body.cells ?? [] })
    return
  }
  if (url.pathname === '/api/bass' && request.method === 'PUT') {
    const chunks = []
    for await (const chunk of request) chunks.push(chunk)
    let body = {}
    try { body = JSON.parse(Buffer.concat(chunks).toString('utf8') || '{}') } catch { body = {} }
    const fixture = API['/api/bass']
    if (fixture && typeof fixture === 'object') {
      if (Array.isArray(body.relations)) fixture.relations = body.relations
      // 真实契约用 snake_case：role_crossovers（payload 形态），fixture 也按契约存
      if (Array.isArray(body.role_crossovers)) fixture.role_crossovers = body.role_crossovers
      if (Array.isArray(body.roleCrossovers)) fixture.role_crossovers = body.roleCrossovers
      fixture.version = (fixture.version ?? 0) + 1
    }
    json(response, { ok: true, version: fixture?.version ?? 9 })
    return
  }
  if (url.pathname === '/api/surface' && request.method === 'POST') {
    // POST /api/surface {surface, data} —— 只签草稿，commit 才生效
    const chunks = []
    for await (const chunk of request) chunks.push(chunk)
    let surface = 'mode'
    try {
      const body = JSON.parse(Buffer.concat(chunks).toString('utf8') || '{}')
      surface = typeof body?.surface === 'string' ? body.surface : 'mode'
      if (surface === 'mode') {
        pendingMode = body?.data?.mode ?? body?.mode ?? null
      }
    } catch {
      pendingMode = null
    }
    json(response, {
      ok: true,
      surface,
      engine_token: 'preview-mode-token',
      planned_version: 8,
      changed: true,
      graph_id: 'graph-preview',
      applies_to: 'rt-host'
    })
    return
  }
  if (url.pathname === '/api/aes67/input' && request.method === 'PUT') {
    const chunks = []
    for await (const chunk of request) chunks.push(chunk)
    let body = {}
    try { body = JSON.parse(Buffer.concat(chunks).toString('utf8') || '{}') } catch { body = {} }
    if (process.env.MOCK_AES67_CONFLICT === '1') {
      json(response, { ok: false, error: { code: 'bad_request', message: 'streams[1] (239.69.99.1:5099) channel 0 maps to input slot 10, which streams[0] (239.69.67.1:5004) channel 0 already uses; slots must not be shared between streams', details: { field: 'config' } } }, 400)
      return
    }
    const apply = body?.apply === true
    const config = body?.config ?? { schema: 'khaen-aes67-input/v1', streams: [] }
    const explicitCount = (config.streams ?? []).filter((stream) => Array.isArray(stream.map)).length
    if (explicitCount > 0 && explicitCount < (config.streams ?? []).length) {
      json(response, { ok: false, error: { code: 'bad_request', message: 'map must be provided for all streams or omitted for all (auto mode)', details: { field: 'config' } } }, 400)
      return
    }
    const slotSource = explicitCount > 0 ? 'explicit' : 'auto'
    let cursor = 0
    const inputStreams = (config.streams ?? []).map((stream) => {
      const channels = Number.isInteger(stream.channels) ? stream.channels : 1
      if (Array.isArray(stream.map)) {
        return { slots: stream.map.slice() }
      }
      const slots = Array.from({ length: channels }, (_, index) => cursor + index)
      cursor += channels
      return { slots }
    })
    const fixture = API['/api/aes67/input']
    fixture.config = config
    fixture.slot_source = slotSource
    fixture.input_streams = inputStreams
    fixture.validation = { ok: true, errors: [] }
    fixture.sha256 = 'mock-' + String(config.streams?.length ?? 0)
    json(response, {
      ok: true,
      schema: 'khaen-aes67-input/v1',
      saved: true,
      changed: true,
      requested_apply: apply,
      applied: false,
      path: fixture.path,
      sha256: fixture.sha256,
      config,
      slot_source: slotSource,
      input_streams: inputStreams,
      validation: { ok: true, errors: [] },
      restart: null,
      reason: apply ? 'preview: hot reload simulated, rt-host not restarted' : null
    })
    return
  }
  if (url.pathname === '/api/system/engine' && request.method === 'POST') {
    // POST /api/system/engine {action:'start'|'stop'} —— daemon f27703e 契约；403 表示策略未开
    const chunks = []
    for await (const chunk of request) chunks.push(chunk)
    let body = {}
    try { body = JSON.parse(Buffer.concat(chunks).toString('utf8') || '{}') } catch { body = {} }
    if (body.action !== 'start' && body.action !== 'stop') {
      json(response, { ok: false, error: { code: 'bad_request', message: 'action must be start or stop', details: { field: 'action' } } }, 400)
      return
    }
    // 预览默认策略未开，用来演示「只能切配置、进程不会变」的真实 403 文案
    if (process.env.MOCK_ENGINE_ALLOW !== '1') {
      json(response, { ok: false, error: { code: 'unsupported', message: 'engine control disabled', details: { reason: 'engine control disabled: set KHAEN_ALLOW_ENGINE_CONTROL=1 on the daemon host' } } }, 403)
      return
    }
    if (API['/api/status'] && API['/api/status'].state) {
      API['/api/status'].state.value = body.action === 'start' ? 'aes67' : 'off'
    }
    json(response, { ok: true, action: body.action, unit: 'khaen-rt-host', changed: true, reason: null })
    return
  }
  if (url.pathname === '/api/prepare' && request.method === 'POST') {
    const chunks = []
    for await (const chunk of request) chunks.push(chunk)
    try {
      const body = JSON.parse(Buffer.concat(chunks).toString('utf8') || '{}')
      pendingMode = typeof body.mode === 'string' ? body.mode : null
    } catch {
      pendingMode = null
    }
    json(response, {
      ok: true,
      surface: 'mode',
      engine_token: 'preview-mode-token',
      planned_version: 8,
      changed: true,
      graph_id: 'graph-preview'
    })
    return
  }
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
      engine_token: 'preview-mode-token',
      planned_version: 8,
      rolled_back_to: 6,
      changed: true,
      graph_id: 'graph-preview'
    })
    return
  }
  if (url.pathname === '/api/format' && request.method === 'POST') {
    const chunks = []
    for await (const chunk of request) chunks.push(chunk)
    let body = {}
    try { body = JSON.parse(Buffer.concat(chunks).toString('utf8') || '{}') } catch { body = {} }
    const format = API['/api/status'].format
    pendingFormat = {
      sample_rate: typeof body.sample_rate === 'number' ? body.sample_rate : format.plan_rate,
      block_frames: typeof body.chunksize === 'number' ? body.chunksize : format.block_frames
    }
    json(response, {
      ok: true,
      surface: 'format',
      engine_token: 'mock-engine-token-format',
      planned_version: 9,
      changed: true,
      format: { sample_rate: pendingFormat.sample_rate, block_size: pendingFormat.block_frames, channels: format.channels },
      device_restart_required: true
    })
    return
  }
  if (url.pathname === '/api/abort' && request.method === 'POST') {
    pendingFormat = null
    pendingMode = null
    json(response, { ok: true, aborted: true, aborted_surface: null })
    return
  }
  if (url.pathname === '/api/commit' && request.method === 'POST') {
    // 让模式切换有可见后果：commit 后 /api/status 的 state.value 跟着变
    if (pendingMode !== null) {
      API['/api/status'].state.value = pendingMode === 'off' ? 'off' : 'running'
    }
    if (pendingFormat !== null) {
      API['/api/status'].format.plan_rate = pendingFormat.sample_rate
      API['/api/status'].format.block_frames = pendingFormat.block_frames
      pendingFormat = null
    }
    json(response, { ok: true, applied: true, version: 8, graph_id: 'graph-preview', mode: pendingMode ?? 'aes67', changed: true })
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
  if (url.pathname === '/api/calibration/wizard' && request.method === 'PUT') {
    const chunks = []
    for await (const chunk of request) chunks.push(chunk)
    let body = {}
    try { body = JSON.parse(Buffer.concat(chunks).toString('utf8') || '{}') } catch { body = {} }
    json(response, {
      ok: true,
      schema: 'khaen-calibration-wizard/v1',
      config: {
        mic_cal_sha256: body.mic_cal_sha256 ?? null,
        mic_cal_filename: body.mic_cal_filename ?? null,
        orientation: body.orientation ?? null,
        target_mode: body.target_mode ?? null,
        single_point: body.single_point ?? { centers_hz: [], tolerance_db: 3, min_bands: 5 }
      },
      defaults: {
        mic_cal_sha256: null, mic_cal_filename: null, orientation: null, target_mode: null,
        single_point: { centers_hz: [63, 125, 250, 500, 1000, 2000, 4000, 8000], tolerance_db: 3, min_bands: 5 }
      },
      saved: true,
      updated_at: new Date().toISOString(),
      set_fields: ['orientation', 'target_mode', 'single_point'],
      reasons: {}
    })
    return
  }
  if (url.pathname === '/api/calibration/uploads' && request.method === 'POST') {
    const chunks = []
    for await (const chunk of request) chunks.push(chunk)
    const bytes = Buffer.concat(chunks)
    json(response, {
      ok: true,
      schema: 'khaen-calibration-upload/v1',
      upload_id: 'upl-preview-1',
      sha256: 'ab'.repeat(32),
      bytes: bytes.length,
      created: true
    })
    return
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