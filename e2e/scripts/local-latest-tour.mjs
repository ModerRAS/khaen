/**
 * 最新前端源码 × 真 daemon 全链路点击巡检（2026-12-13 WebUI 端到端巡检 · C 层）。
 *
 * 与 e2e/tests/write-path.spec.ts 的区别：那边打的是 daemon 内嵌 dist（发版时的旧前端），
 * 这边打的是 npm run build 出来的当前 webui/src（vite preview + /api 代理转给同一个真 daemon），
 * 因此能验证「本轮改的前端 + T48/T49/T50 新页面」在真 CSRF 下也成立。
 *
 * 判据（每条写请求）：
 *   1. 请求头必须带 X-KHAEN-CSRF（由页面自己的 ApiClient 加，测试不自建 client）；
 *   2. 非 2xx 时响应体必须是 daemon 结构化错误（error.code + error.message），
 *      且 2s 内该 code 出现在页面可见文本里（不许吞成「未知错误」）；
 *   3. 2xx 时写请求之后必须出现 GET 回读（同页 3s 内）；
 *   4. 任何缺 CSRF / csrf_invalid 一律记 FAIL；403 unsupported 属预期能力缺失，单独记账。
 *
 * 本地 daemon 是一次性状态目录、无音频设备（引擎/测试音会 403/503 —— 这正是要验的失败面），
 * 所以这里放开写请求也不会有声音，且不涉及任何真实设备。
 */
import { chromium } from 'playwright'
import { spawn } from 'node:child_process'
import fs from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'

const ROOT = path.resolve(path.dirname(new URL(import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, '$1')), '..', '..')
const DAEMON = process.env.KHAEN_DAEMON_BIN ?? path.join(ROOT, 'target', 'debug', process.platform === 'win32' ? 'khaen-daemon.exe' : 'khaen-daemon')
const API_PORT = Number(process.env.KHAEN_TOUR_API_PORT ?? 8811)
const WEB_PORT = Number(process.env.KHAEN_TOUR_WEB_PORT ?? 8812)
const EVIDENCE = process.env.KHAEN_EVIDENCE_DIR ?? 'C:/WorkSpace/Audio/HANDOFF/20261213-khaen-webui-e2e/evidence/local'
const PASSWORD = 'tour-' + Math.random().toString(36).slice(2, 10)
const WRITE = new Set(['POST', 'PUT', 'PATCH', 'DELETE'])

const ONLY = (process.env.KHAEN_TOUR_PAGES ?? '').split(',').map((x) => x.trim()).filter(Boolean)
const PAGES_ALL = [
  { route: '/', name: 'overview' }, { route: '/volume', name: 'volume' }, { route: '/plan', name: 'plan' },
  { route: '/devices', name: 'devices' }, { route: '/attrs', name: 'attrs' }, { route: '/format', name: 'format' },
  { route: '/aes67', name: 'aes67' }, { route: '/routing', name: 'routing' }, { route: '/calibration', name: 'calibration' },
  { route: '/system', name: 'system' }, { route: '/system/logs', name: 'logs' }
]
const PAGES = ONLY.length > 0 ? PAGES_ALL.filter((p) => ONLY.includes(p.name)) : PAGES_ALL

const sleep = (ms) => new Promise((r) => setTimeout(r, ms))

async function waitHttp(url, timeoutMs = 30000) {
  const deadline = Date.now() + timeoutMs
  let last = ''
  while (Date.now() < deadline) {
    try { const r = await fetch(url); if (r.ok || r.status === 401) return true; last = 'HTTP ' + r.status } catch (e) { last = String(e.message) }
    await sleep(250)
  }
  throw new Error('not ready: ' + url + ' (' + last + ')')
}

async function main() {
  await fs.mkdir(EVIDENCE, { recursive: true })
  const stateDir = path.join(os.tmpdir(), 'khaen-tour-' + Date.now())
  await fs.mkdir(stateDir, { recursive: true })
  const logFd = await fs.open(path.join(EVIDENCE, 'daemon.log'), 'w')
  const daemon = spawn(DAEMON, [], {
    env: { ...process.env, KHAEN_STATE_DIR: stateDir, KHAEN_BIND: '127.0.0.1:' + API_PORT, KHAEN_ALLOW_RESTART: '', KHAEN_ALLOW_ENGINE_CONTROL: '' },
    stdio: ['ignore', logFd.fd, logFd.fd]
  })
  const apiBase = 'http://127.0.0.1:' + API_PORT
  const webBase = 'http://127.0.0.1:' + WEB_PORT
  let preview = null
  const result = { webBase, pages: [], writes: [], fixes: {}, consoleErrors: [] }

  try {
    await waitHttp(apiBase + '/api/auth/status')
    const setup = await fetch(apiBase + '/api/auth/setup', {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ password: PASSWORD, confirm: PASSWORD })
    })
    if (!setup.ok) throw new Error('setup failed ' + setup.status + ' ' + (await setup.text()))
    const cookieHeader = (setup.headers.getSetCookie?.() ?? []).map((c) => c.split(';')[0]).find((c) => c.startsWith('khaen_session=')) ?? ''
    const sessionToken = cookieHeader.replace('khaen_session=', '')

    preview = spawn('npm', ['run', 'preview', '--', '--port', String(WEB_PORT), '--strictPort'], {
      cwd: path.join(ROOT, 'webui'),
      env: { ...process.env, KHAEN_DEV_API: apiBase },
      shell: true,
      stdio: ['ignore', logFd.fd, logFd.fd]
    })
    await waitHttp(webBase + '/')

    const browser = await chromium.launch()
    const context = await browser.newContext({
      storageState: {
        cookies: [{ name: 'khaen_session', value: sessionToken, domain: '127.0.0.1', path: '/', expires: Math.floor(Date.now() / 1000) + 3600, httpOnly: true, secure: false, sameSite: 'Strict' }],
        origins: []
      }
    })
    const page = await context.newPage()
    page.on('console', (msg) => { if (msg.type() === 'error') result.consoleErrors.push(msg.text().slice(0, 200)) })
    page.on('pageerror', (err) => result.consoleErrors.push('pageerror: ' + err.message.slice(0, 200)))

    for (const item of PAGES) {
      const record = { page: item.name, route: item.route, status: null, requests: [], clicks: 0, errors: [] }
      const writes = []
      const onRequest = (request) => {
        let url
        try { url = new URL(request.url()) } catch { return }
        if (!url.pathname.startsWith('/api/')) return
        const method = request.method().toUpperCase()
        record.requests.push({ method, path: url.pathname })
        if (!WRITE.has(method)) return
        writes.push({ method, path: url.pathname, csrf: request.headers()['x-khaen-csrf'] ?? null, status: null, code: null, message: null, readback: null })
      }
      const onResponse = async (response) => {
        if (!WRITE.has(response.request().method().toUpperCase())) return
        const pending = writes.filter((w) => w.status === null)
        const entry = pending.length > 0 ? pending[0] : null
        if (entry === null) return
        entry.status = response.status()
        try {
          const body = await response.json()
          const err = body && body.error ? body.error : null
          if (err) { entry.code = err.code ?? null; entry.message = err.message ?? null }
        } catch { /* non-JSON body */ }
      }
      const onReadback = (response) => {
        if (response.request().method().toUpperCase() !== 'GET') return
        let p = ''
        try { p = new URL(response.url()).pathname } catch { p = response.url() }
        if (!p.startsWith('/api/')) return
        for (const w of writes) { if (w.status !== null && w.status < 400 && w.readback === null) w.readback = p }
      }
      page.on('request', onRequest)
      page.on('response', onResponse)
      page.on('response', onReadback)

      const response = await page.goto(webBase + item.route, { waitUntil: 'domcontentloaded', timeout: 25000 })
      record.status = response ? response.status() : null
      await page.waitForTimeout(1800)
      record.visibleTextLength = (await page.locator('body').innerText().catch(() => '')).trim().length

      const probes = await page.evaluate(() => {
        const nodes = [...document.querySelectorAll('button, [role="button"], [role="tab"], [role="switch"], .k-tab, .k-chip, .el-select__wrapper')]
        return nodes.slice(0, 160).map((node, index) => {
          node.setAttribute('data-tour-probe', String(index))
          const text = (node.innerText || node.getAttribute('aria-label') || '').trim().slice(0, 50)
          return { index, text }
        })
      })
      const candidates = probes.filter((p) => p.text.length > 0).slice(0, 14)
      for (const control of candidates) {
        const before = writes.length
        try { await page.locator('[data-tour-probe="' + control.index + '"]').first().click({ timeout: 2500, force: true }) } catch (error) {
          record.errors.push('click-failed ' + control.text + ': ' + String(error.message).slice(0, 80)); continue
        }
        record.clicks += 1
        await page.waitForTimeout(900)
        const afterText = (await page.locator('body').innerText().catch(() => '')).trim()
        for (const w of writes.slice(before)) {
          if (w.csrf === null) record.errors.push('missing X-KHAEN-CSRF on ' + w.method + ' ' + w.path)
          if (w.code === 'csrf_invalid' || w.status === 403 && w.code === 'forbidden') record.errors.push('CSRF failure on ' + w.method + ' ' + w.path)
          if (w.status !== null && w.status >= 400 && w.code && !afterText.includes(w.code)) {
            record.errors.push('daemon code ' + w.code + ' not visible after ' + w.method + ' ' + w.path + ' (' + w.status + ')')
          }
        }
        await page.keyboard.press('Escape').catch(() => {})
      }

      for (const w of writes) {
        if (w.status !== null && w.status < 400 && w.readback === null) record.errors.push('no readback GET after ' + w.method + ' ' + w.path)
      }
      result.writes.push(...writes.map((w) => ({ page: item.name, ...w })))
      result.pages.push(record)
      await page.screenshot({ path: path.join(EVIDENCE, item.name + '.png') }).catch(() => {})
      page.off('request', onRequest); page.off('response', onResponse); page.off('response', onReadback)
    }

    // 定点复验 ①：/plan「在新标签打开历史」必须走 apiClient + blob 新标签
    {
      await page.goto(webBase + '/plan', { waitUntil: 'domcontentloaded' })
      await page.waitForTimeout(1500)
      const historyRequests = []
      const onReq = (r) => { try { if (new URL(r.url()).pathname === '/api/plan/history') historyRequests.push(r.method()) } catch { /* ignore */ } }
      page.on('request', onReq)
      const popupPromise = page.waitForEvent('popup', { timeout: 4000 }).catch(() => null)
      await page.locator('button', { hasText: /在新标签|Open history/ }).first().click({ timeout: 3000 }).catch(() => {})
      const popup = await popupPromise
      await page.waitForTimeout(1200)
      let popupUrl = null
      try { popupUrl = popup === null ? null : popup.url() } catch { popupUrl = null }
      page.off('request', onReq)
      result.fixes.planHistory = {
        requests: historyRequests,
        popupOpened: popup !== null,
        popupUrlKind: popupUrl === null ? null : (popupUrl.startsWith('blob:') ? 'blob' : popupUrl.slice(0, 60)),
        ok: historyRequests.length > 0 && popup !== null && popupUrl !== null && popupUrl.startsWith('blob:')
      }
      if (popup !== null) await popup.close().catch(() => {})
    }
    // 定点复验 ②：/volume 静音开关的禁用状态与 dB 可读性解耦
    {
      await page.goto(webBase + '/volume', { waitUntil: 'domcontentloaded' })
      await page.waitForTimeout(1800)
      const muteSwitch = page.locator('.mute .el-switch').first()
      const classes = (await muteSwitch.getAttribute('class').catch(() => '')) ?? ''
      result.fixes.muteSwitch = { found: (await muteSwitch.count()) > 0, disabled: classes.includes('is-disabled'), classes: classes.slice(0, 120) }
    }

    await context.close()
    await browser.close()
  } finally {
    if (preview !== null) { try { preview.kill() } catch { /* ignore */ } }
    try { daemon.kill() } catch { /* ignore */ }
    await logFd.close().catch(() => {})
    await fs.rm(stateDir, { recursive: true, force: true }).catch(() => {})
  }

  result.finishedAt = new Date().toISOString()
  await fs.writeFile(path.join(EVIDENCE, 'local-latest-tour.json'), JSON.stringify(result, null, 2), 'utf8')
  console.log(JSON.stringify({
    pages: result.pages.map((p) => ({ page: p.page, status: p.status, clicks: p.clicks, api: p.requests.length, errors: p.errors.length })),
    writes: result.writes.map((w) => ({ page: w.page, method: w.method, path: w.path, status: w.status, code: w.code, csrf: w.csrf !== null, readback: w.readback })),
    fixes: result.fixes,
    totalErrors: result.pages.reduce((n, p) => n + p.errors.length, 0),
    consoleErrors: result.consoleErrors.length
  }, null, 2))
}

main().catch((error) => { console.error('tour failed: ' + (error && error.message)); process.exitCode = 1 })
