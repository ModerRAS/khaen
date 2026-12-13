#!/usr/bin/env node
/**
 * 设备 WebUI 只读巡检（2026-12-13 WebUI 端到端巡检）。
 *
 * 目的：在**真实设备**上确认每个页面能渲染、导航/刷新/抽屉/折叠/表单校验这类
 * 「不改设备状态」的交互能走到底，并记录 HTTP 状态、daemon code/message、页面可见反馈。
 *
 * 安全设计（硬约束，周日全禁出声 + 不许写设备状态）：
 *  - 所有写方法（POST/PUT/PATCH/DELETE）在**浏览器网络层被拦住**（page.route -> abort），
 *    根本到不了设备 —— 即使某个控件意外触发了写请求，设备状态也不会变；
 *    被拦下的请求照实记进结果（method/path），作为「这个控件会写设备」的证据。
 *  - 例外：`/api/auth/login`、`/api/auth/setup`、`/api/auth/session` 放行（只影响本脚本自己的会话）。
 *  - 不点任何出声/解静音/应用/开始按钮：命中关键词的控件直接跳过并记 reason。
 *
 * 凭据：只从环境变量读（KHAEN_DEPLOY_PASSWORD），不落盘、不打印、不进截图。
 */
import { chromium } from 'playwright'
import fs from 'node:fs/promises'
import path from 'node:path'

const BASE = process.env.KHAEN_DEVICE_BASE ?? 'http://192.168.63.222'
const PASSWORD = process.env.KHAEN_DEPLOY_PASSWORD ?? ''
const EVIDENCE = process.env.KHAEN_EVIDENCE_DIR ?? 'C:/WorkSpace/Audio/HANDOFF/20261213-khaen-webui-e2e/evidence/device'

const PAGES = [
  { route: '/', name: 'overview' },
  { route: '/volume', name: 'volume' },
  { route: '/plan', name: 'plan' },
  { route: '/devices', name: 'devices' },
  { route: '/attrs', name: 'attrs' },
  { route: '/format', name: 'format' },
  { route: '/aes67', name: 'aes67' },
  { route: '/routing', name: 'routing' },
  { route: '/calibration', name: 'calibration' },
  { route: '/system', name: 'system' },
  { route: '/system/logs', name: 'logs' }
]

// 出声 / 会改设备状态的按钮关键词：不点（命中即跳过并记录）。
const DANGER = [
  'mute', 'unmute', '静音', '解除静音', '应用', 'apply', '保存', 'save', '提交', 'commit',
  '回滚', 'rollback', '测试音', 'speaker', 'test tone', '开始', 'start', '停止', 'stop',
  '校准', 'calibrate', '重启', 'restart', '更新', 'update', '安装', 'install', '删除', 'delete',
  '断开', 'disconnect', '上传', 'upload', '解除', '启用', 'enable', '关闭引擎', '启动引擎'
]

const WRITE_METHOD_ALLOW = new Set(['/api/auth/login', '/api/auth/setup', '/api/auth/session'])

function isDanger(text) {
  const lower = (text || '').toLowerCase()
  return DANGER.some((word) => lower.includes(word.toLowerCase()))
}

async function main() {
  await fs.mkdir(EVIDENCE, { recursive: true })
  const browser = await chromium.launch()
  const result = {
    base: BASE,
    startedAt: new Date().toISOString(),
    anonymous: {},
    login: {},
    pages: [],
    blockedWrites: [],
    consoleErrors: [],
    notes: []
  }

  // ---------- 1. 未登录（匿名）表现 ----------
  {
    const context = await browser.newContext({ ignoreHTTPSErrors: true })
    const page = await context.newPage()
    const anonymousErrors = []
    page.on('console', (msg) => { if (msg.type() === 'error') anonymousErrors.push(msg.text()) })
    page.on('pageerror', (err) => anonymousErrors.push('pageerror: ' + err.message))
    const response = await page.goto(BASE + '/', { waitUntil: 'domcontentloaded' })
    await page.waitForTimeout(1500)
    const url = page.url()
    let statusBody = ''
    try {
      const probe = await page.request.get(BASE + '/api/status')
      statusBody = probe.status() + ' ' + (await probe.text()).slice(0, 200)
    } catch (error) {
      statusBody = 'request failed: ' + error.message
    }
    const text = (await page.locator('body').innerText().catch(() => '')).trim()
    await page.screenshot({ path: path.join(EVIDENCE, 'anon-login.png'), fullPage: false })
    result.anonymous = {
      initialStatus: response ? response.status() : null,
      landedUrl: url,
      redirectedToLogin: url.includes('/login'),
      visibleTextLength: text.length,
      visibleTextHead: text.slice(0, 300),
      passwordFieldVisible: await page.locator('input[type="password"]').first().isVisible().catch(() => false),
      apiStatusProbe: statusBody.replace(/khaen_session=[^;]+/g, 'khaen_session=<redacted>'),
      consoleErrors: anonymousErrors.slice(0, 10)
    }
    await context.close()
  }

  // ---------- 2. 登录 + 逐页只读巡检 ----------
  const context = await browser.newContext({ ignoreHTTPSErrors: true })
  const page = await context.newPage()
  const consoleErrors = []
  page.on('console', (msg) => { if (msg.type() === 'error') consoleErrors.push(msg.text().slice(0, 200)) })
  page.on('pageerror', (err) => consoleErrors.push('pageerror: ' + err.message.slice(0, 200)))

  // 写请求硬拦（安全网）：abort + 记账。
  await page.route('**/api/**', async (route) => {
    const request = route.request()
    const method = request.method().toUpperCase()
    let pathname = ''
    try { pathname = new URL(request.url()).pathname } catch { pathname = request.url() }
    if (method === 'POST' || method === 'PUT' || method === 'PATCH' || method === 'DELETE') {
      if (!WRITE_METHOD_ALLOW.has(pathname)) {
        result.blockedWrites.push({ method, path: pathname, body: (request.postData() ?? '').slice(0, 200) })
        await route.abort('blockedbyclient')
        return
      }
    }
    await route.continue()
  })

  // 登录（走页面自己的表单，验证真实登录路径）
  await page.goto(BASE + '/login', { waitUntil: 'domcontentloaded' })
  await page.waitForTimeout(1200)
  const passwordInput = page.locator('input[type="password"]').first()
  const hasPassword = await passwordInput.isVisible().catch(() => false)
  if (!PASSWORD) {
    result.login = { skipped: true, reason: 'KHAEN_DEPLOY_PASSWORD 未设置' }
  } else if (!hasPassword) {
    result.login = { skipped: true, reason: '登录页没有密码输入框（设备已登录/形态不同）', url: page.url() }
  } else {
    // 初始化（首次）与登录两种形态都试：有第二个密码框就是 setup。
    const inputs = await page.locator('input[type="password"]').count()
    for (let i = 0; i < inputs; i += 1) {
      await page.locator('input[type="password"]').nth(i).fill(PASSWORD)
    }
    await page.locator('button[type="submit"], button').filter({ hasText: /./ }).first().click().catch(() => {})
    // 若提交按钮有多个，优先找主按钮
    await page.waitForTimeout(2500)
    const url = page.url()
    result.login = { submitted: true, passwordFields: inputs, landedUrl: url, loggedIn: !url.includes('/login') }
    if (url.includes('/login')) {
      const text = (await page.locator('body').innerText().catch(() => '')).trim()
      result.login.pageText = text.slice(0, 400)
      await page.screenshot({ path: path.join(EVIDENCE, 'login-failed.png'), fullPage: false })
    }
  }

  if (!result.login.loggedIn) {
    result.notes.push('未取得会话：后续逐页巡检按匿名 401 表现记录')
  }

  // 逐页
  for (const item of PAGES) {
    const record = {
      page: item.name,
      route: item.route,
      status: null,
      visibleTextLength: 0,
      scriptErrors: [],
      requests: [],
      clicks: [],
      shot: null
    }
    const responses = []
    const onResponse = (response) => {
      try {
        const url = new URL(response.url())
        if (!url.pathname.startsWith('/api/')) return
        responses.push({ method: response.request().method(), path: url.pathname, status: response.status() })
      } catch { /* ignore */ }
    }
    page.on('response', onResponse)
    try {
      const response = await page.goto(BASE + item.route, { waitUntil: 'domcontentloaded', timeout: 20000 })
      record.status = response ? response.status() : null
      await page.waitForTimeout(2200)
      const body = await page.locator('body').innerText().catch(() => '')
      record.visibleTextLength = body.trim().length
      record.landedUrl = page.url()

      // 采集安全可点控件并逐个点击（最多 12 个/页，避免刷屏）
      const candidates = await page.evaluate(() => {
        const nodes = [...document.querySelectorAll('button, [role="button"], [role="tab"], [role="switch"], a[href^="#"], summary, .k-tab, .k-chip, .el-select__wrapper')]
        return nodes.slice(0, 200).map((node, index) => {
          const text = (node.innerText || node.getAttribute('aria-label') || '').trim().slice(0, 60)
          node.setAttribute('data-e2e-probe', String(index))
          return { index, text, tag: node.tagName.toLowerCase(), disabled: node.disabled === true || node.getAttribute('aria-disabled') === 'true' }
        })
      })
      const safe = candidates.filter((c) => c.text.length > 0 && !c.disabled && !isDanger(c.text)).slice(0, 12)
      // DOM 指纹：文本 + 元素数 + 带状态类/属性的元素快照。只看 innerText 长度会漏掉
      // 「切 tab / 换主题 / 选中 chip」这类只改 class 的本地变化（旧口径会误判成 DEAD）。
      const domSignature = async () => page.evaluate(() => {
        const text = (document.body.innerText || '').replace(/\s+/g, ' ').trim()
        const stateful = [...document.querySelectorAll('[class],[aria-selected],[aria-checked],[data-theme],html')]
          .slice(0, 400)
          .map((node) => node.getAttribute('class') || '').join('|')
        return text.length + ':' + text.slice(0, 200) + ':' + document.querySelectorAll('*').length + ':' + stateful.length + ':' + stateful.slice(0, 2000)
      })
      for (const control of safe) {
        const beforeSig = await domSignature().catch(() => '')
        const beforeResponses = responses.length
        try {
          await page.locator('[data-e2e-probe="' + control.index + '"]').first().click({ timeout: 2500, force: true })
        } catch (error) {
          record.clicks.push({ text: control.text, outcome: 'click-failed', error: String(error.message).slice(0, 120) })
          continue
        }
        await page.waitForTimeout(700)
        const afterSig = await domSignature().catch(() => '')
        record.clicks.push({
          text: control.text,
          tag: control.tag,
          newRequests: responses.slice(beforeResponses),
          textChanged: afterSig !== beforeSig,
          landedUrl: page.url()
        })
        // 抽屉/弹层可能挡住下一个控件：Esc 收一下
        await page.keyboard.press('Escape').catch(() => {})
        await page.waitForTimeout(150)
      }
      record.shot = path.join(EVIDENCE, item.name + '.png')
      await page.screenshot({ path: record.shot, fullPage: false })
    } catch (error) {
      record.error = String(error.message).slice(0, 300)
      try {
        record.shot = path.join(EVIDENCE, item.name + '-error.png')
        await page.screenshot({ path: record.shot, fullPage: false })
      } catch { /* ignore */ }
    } finally {
      page.off('response', onResponse)
    }
    record.requests = responses
    record.writeStatuses = responses.filter((r) => ['POST', 'PUT', 'PATCH', 'DELETE'].includes(r.method))
    result.pages.push(record)
  }

  result.consoleErrors = consoleErrors.slice(0, 40)
  result.finishedAt = new Date().toISOString()
  await fs.writeFile(path.join(EVIDENCE, 'device-readonly-tour.json'), JSON.stringify(result, null, 2), 'utf8')

  // 摘要（不打印任何凭据）
  const summary = result.pages.map((p) => ({
    page: p.page, status: p.status, text: p.visibleTextLength,
    clicks: p.clicks.length, api: p.requests.length, writes: (p.writeStatuses || []).length, error: p.error ?? null
  }))
  console.log(JSON.stringify({ anonymous: result.anonymous, login: { ...result.login, pageText: undefined }, summary, blockedWrites: result.blockedWrites, consoleErrors: result.consoleErrors.length }, null, 2))

  await context.close()
  await browser.close()
}

main().catch((error) => {
  console.error('tour failed: ' + (error && error.message ? error.message : String(error)))
  process.exitCode = 1
})
