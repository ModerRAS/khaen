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
import { readFile } from 'node:fs/promises'
import { extname, join, normalize } from 'node:path'
import { fileURLToPath } from 'node:url'
import { channels, limits, routing } from './preview-data.mjs'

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
    crossovers: [],
    role_crossovers: [],
    relations: [],
    calibration_suggestion: null,
    sample_rate: 48000,
    reasons: {}
  },
  '/api/sinks': { ok: true, schema: 'khaen-sinks/v1', sinks: [], config_version: 7, device: { wired: false, reason: 'preview' } },
  '/api/status': {
    ok: true,
    daemon: { version: 'preview', uptime_s: 1, bind: '127.0.0.1' },
    host_link: { connected: true, mode: 'socket', target: 'preview', age_ms: 0 },
    format: { sample_rate: 48000, block_frames: 128, encoding: 'pcm24' },
    muted: false,
    safe: false,
    not_wired: [],
    reasons: {}
  },
  '/api/meta': { ok: true, version: 'preview', schema: 'khaen-meta/v1' },
  '/healthz': { ok: true, version: 'preview' }
}

function json(response, body) {
  const text = JSON.stringify(body)
  response.writeHead(200, { 'Content-Type': 'application/json; charset=utf-8', 'Content-Length': Buffer.byteLength(text) })
  response.end(text)
}

const server = createServer(async (request, response) => {
  const url = new URL(request.url ?? '/', 'http://localhost')
  if (url.pathname in API) {
    json(response, API[url.pathname])
    return
  }
  if (url.pathname.startsWith('/api/')) {
    response.writeHead(404, { 'Content-Type': 'application/json' })
    response.end(JSON.stringify({ ok: false, error: { code: 'not_found', message: 'preview stub' } }))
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
