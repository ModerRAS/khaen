/**
 * WebUI 控件动态巡检（契约 mock 后端 + 最新前端源码 + 真实 Chromium / WebKit）。
 *
 * 做什么：走页面自己的「初始化密码」流程登录 mock，然后逐页（共 11 个路由）把**可见可点**的控件逐个点一遍，
 * 每条记录：页面 → 控件 → 请求(method path) → 状态码 → daemon code → 页面可见反馈 → 判定。
 *
 * 三条硬判据（写在本文件里做断言）：
 *   ① 任何写请求（POST/PUT/PATCH/DELETE）401/403 → FAIL（缺 CSRF 或未认证）；写请求缺 X-KHAEN-CSRF 头 → FAIL；
 *   ② 非 2xx 且响应带 daemon 结构化 code，但页面没把 code 显示出来 → FAIL（错误被吞成「未知错误」）；
 *   ③ 点击后 1.5s 内既无请求也无任何可见 DOM 变化 → DEAD（点了没反应）。
 *      允许清单（无请求也不算 DEAD）：原生 select（弹层在 OS 层，DOM 不可见）、文本/数字输入框（仅聚焦）、
 *      复制到剪贴板、上传/文件选择、下载、新标签打开、整页重载、刷新类按钮（同名 GET 不算“变化”）。
 *
 * 纪律：
 *   - 绝不新建 ApiClient / 直接 fetch 断言；一律点页面上的真实控件，让页面自己的 client 发请求，才测得到 CSRF 头；
 *   - 只点不出声/不碰设备的控件：SpeakerTestCard 测试音、audible 开关、真实测量一律记 SKIP_DANGEROUS 并写原因；
 *   - 危险确认框（.el-message-box/.el-dialog）只按 Esc 关掉，**绝不点「确定/确认」**；
 *   - 不用固定 sleep：等可见「加载中」消失 + 连续 350ms 无在飞请求；点击后按 100ms 轮询直到有反应或 1.5s 上限。
 *
 * 产物：默认写到 HANDOFF/20261213-khaen-webui-e2e/evidence/control-tour.json（按 E2E_ROOT 相对定位，
 *       Linux CI 不再落到 Windows 盘符）；可用 KHAEN_CONTROL_TOUR_EVIDENCE 覆盖。
 *       chromium 保持 control-tour.json / control-tour-<page>-<n>.png 原名；
 *       webkit 用 control-tour-webkit.json / control-tour-webkit-<page>-<n>.png，两引擎互不覆盖。
 *       + 每个 FAIL/DEAD 项一张 control-tour[-<engine>]-<page>-<n>.png（同目录）。
 */
import fs from 'node:fs'
import path from 'node:path'
import { expect, test, type Page, type Request as PWRequest } from '@playwright/test'
import { E2E_ROOT } from '../lib/stack'

const EVIDENCE_DIR =
  process.env.KHAEN_CONTROL_TOUR_EVIDENCE ??
  path.resolve(E2E_ROOT, '..', '..', 'HANDOFF', '20261213-khaen-webui-e2e', 'evidence')
const OBSERVE_MS = Number(process.env.KHAEN_CONTROL_TOUR_OBSERVE_MS ?? 1500)
const MAX_PER_PAGE = Number(process.env.KHAEN_CONTROL_TOUR_MAX ?? 20)
const WRITE_METHODS = new Set(['POST', 'PUT', 'PATCH', 'DELETE'])

/** 11 个路由（与 webui/src/router/index.ts 的 navItems 一致）。 */
const PAGES: Array<{ route: string; slug: string; title: string }> = [
  { route: '/', slug: 'overview', title: '概览' },
  { route: '/volume', slug: 'volume', title: '音量与静音' },
  { route: '/plan', slug: 'plan', title: '方案' },
  { route: '/aes67', slug: 'aes67', title: 'AES67 输入' },
  { route: '/devices', slug: 'devices', title: '设备与映射' },
  { route: '/routing', slug: 'routing', title: '路由矩阵' },
  { route: '/attrs', slug: 'attrs', title: '通道属性' },
  { route: '/format', slug: 'format', title: '音频格式' },
  { route: '/calibration', slug: 'calibration', title: '校准' },
  { route: '/system', slug: 'system', title: '系统信息' },
  { route: '/system/logs', slug: 'system-logs', title: '日志' }
]

/** 写 → 应出现回读 GET 的映射（只做记录 + 报告，不作为硬 FAIL）。 */
const READBACK_EXPECT: Record<string, string[]> = {
  '/api/mute': ['/api/status'],
  '/api/surface': ['/api/status', '/api/channels', '/api/plan/history'],
  '/api/format': ['/api/format', '/api/status', '/api/channels'],
  '/api/prepare': ['/api/status', '/api/plan/history'],
  '/api/commit': ['/api/status', '/api/plan/history', '/api/channels'],
  '/api/abort': ['/api/status'],
  '/api/rollback': ['/api/status', '/api/plan/history'],
  '/api/channels': ['/api/channels', '/api/audio-profile'],
  '/api/audio-profile': ['/api/audio-profile', '/api/channels'],
  '/api/plan/upload': ['/api/plan/history'],
  '/api/plan/inspect': ['/api/plan/history'],
  '/api/system/restart': ['/api/system/info', '/api/status'],
  '/api/system/password': ['/api/auth/session'],
  '/api/update': ['/api/update/status'],
  '/api/calibration': ['/api/calibration/jobs'],
  '/api/volume': ['/api/volume', '/api/status'],
  '/api/speaker-test': ['/api/status']
}

interface NetRecord {
  method: string
  path: string
  url: string
  status: number | null
  code: string | null
  message: string | null
  bodyText: string
  csrf: string | null
  at: number
}

class NetMonitor {
  records: NetRecord[] = []
  pending = new Set<PWRequest>()
  /** 空闲采样里出现过的周期性请求（SSE 重连、轮询），不算点击反应。 */
  pollPaths = new Set<string>()

  constructor(page: Page) {
    page.on('request', (request) => {
      this.pending.add(request)
      let pathname = ''
      try {
        pathname = new URL(request.url()).pathname
      } catch {
        return
      }
      if (!pathname.startsWith('/api/')) return
      const record: NetRecord = {
        method: request.method(),
        path: pathname,
        url: request.url(),
        status: null,
        code: null,
        message: null,
        bodyText: '',
        csrf: request.headers()['x-khaen-csrf'] ?? null,
        at: Date.now()
      }
      this.records.push(record)
      request.response().then((response) => {
        if (!response) return
        record.status = response.status()
        response
          .text()
          .then((text) => {
            record.bodyText = text
            const parsed = parseDaemonError(text)
            record.code = parsed.code
            record.message = parsed.message
          })
          .catch(() => undefined)
      }).catch(() => undefined)
    })
    const done = (request: PWRequest): void => {
      this.pending.delete(request)
    }
    page.on('requestfinished', done)
    page.on('requestfailed', done)
  }

  /** 等响应体读回来（response.text() 是异步的）。 */
  async settleBodies(sinceIndex: number, timeoutMs: number): Promise<void> {
    const deadline = Date.now() + timeoutMs
    while (Date.now() < deadline) {
      const pendingBodies = this.records.slice(sinceIndex).filter((r) => r.status !== null && r.bodyText === '')
      if (pendingBodies.length === 0) return
      await new Promise((resolve) => setTimeout(resolve, 60))
    }
  }

  markPolling(): void {
    for (const record of this.records) this.pollPaths.add(record.method + ' ' + record.path)
  }

  isPoll(record: NetRecord, clickAt: number): boolean {
    return this.pollPaths.has(record.method + ' ' + record.path) && record.at - clickAt > 450 && !WRITE_METHODS.has(record.method)
  }
}

/** daemon 错误体的两种形状：{error:{code,message}} 或 {ok:false,error:"code",message}。 */
function parseDaemonError(bodyText: string): { code: string | null; message: string | null } {
  if (bodyText.trim().length === 0) return { code: null, message: null }
  let parsed: unknown
  try {
    parsed = JSON.parse(bodyText)
  } catch {
    return { code: null, message: null }
  }
  if (typeof parsed !== 'object' || parsed === null) return { code: null, message: null }
  const record = parsed as Record<string, unknown>
  const nested = record.error
  if (typeof nested === 'object' && nested !== null && !Array.isArray(nested)) {
    const inner = nested as Record<string, unknown>
    return {
      code: typeof inner.code === 'string' ? inner.code : null,
      message: typeof inner.message === 'string' ? inner.message : null
    }
  }
  return {
    code: typeof record.error === 'string' ? record.error : typeof record.code === 'string' ? record.code : null,
    message: typeof record.message === 'string' ? record.message : null
  }
}

interface Snapshot {
  text: string
  norm: string
  shape: string
  url: string
  theme: string
  height: number
  surfaces: string[]
}

interface RawItem {
  tourId: number
  tag: string
  kind: string
  text: string
  classes: string
  disabled: boolean
  skip: string | null
  key: string
}

interface ControlRecord {
  page: string
  pageTitle: string
  index: number
  control: string
  kind: string
  classes: string
  disabled: boolean
  verdict: 'OK' | 'OK_ALLOWED' | 'DEAD' | 'FAIL' | 'NOT_CLICKABLE' | 'SKIP_DISABLED' | 'SKIP_DANGEROUS'
  requests: Array<{
    method: string
    path: string
    status: number | null
    code: string | null
    message: string | null
    csrf: boolean
    poll: boolean
    atMs: number
  }>
  reaction: { kinds: string[]; detail: string }
  readback: { expected: string[]; observed: string[]; ok: boolean | null }
  allowlist: string | null
  notes: string[]
  screenshot: string | null
}

const records: ControlRecord[] = []
const screenshots: string[] = []
let ADMIN_PASSWORD = ''

function evidencePath(name: string): string {
  fs.mkdirSync(EVIDENCE_DIR, { recursive: true })
  return path.join(EVIDENCE_DIR, name)
}

async function snapshot(page: Page): Promise<Snapshot> {
  return await page.evaluate(() => {
    const isVisible = (el: Element): boolean => {
      const rect = el.getBoundingClientRect()
      if (rect.width <= 0 || rect.height <= 0) return false
      const cs = getComputedStyle(el)
      return cs.visibility !== 'hidden' && cs.display !== 'none' && Number(cs.opacity) !== 0
    }
    const text = (document.body.innerText || '').replace(/\s+/g, ' ').trim()
    const root = document.querySelector('.app-main') ?? document.body
    const shapeParts: string[] = []
    const nodes = root.querySelectorAll('*')
    for (let i = 0; i < nodes.length && i < 4000; i++) {
      const el = nodes[i]
      const cls = typeof el.className === 'string' ? el.className.replace(/\s+/g, '.') : ''
      const flags = ['aria-expanded', 'aria-selected', 'aria-checked', 'aria-pressed', 'aria-disabled', 'disabled', 'open', 'value']
        .map((attr) => el.getAttribute(attr))
        .filter((value) => value !== null && value !== '')
        .join(',')
      const liveValue = el.tagName === 'INPUT' || el.tagName === 'SELECT' ? String((el as HTMLInputElement).value ?? '') : ''
      shapeParts.push(el.tagName + '|' + cls + '|' + flags + '|' + liveValue)
    }
    const surfaceSelector =
      '.el-message-box, .el-dialog, .el-drawer, .el-message, .el-notification, .pending-panel, .pending-mask, .el-select-dropdown, [role=dialog], [role=alert], [role=listbox], .el-loading-mask'
    const surfaces = [...document.querySelectorAll(surfaceSelector)]
      .filter(isVisible)
      .map((el) => (el.textContent ?? '').replace(/\s+/g, ' ').trim().slice(0, 200))
    return {
      text,
      norm: text.replace(/[\d,.:;·\-+%/()]/g, ''),
      shape: shapeParts.join('\n'),
      url: location.pathname + location.search,
      theme:
        (document.documentElement.getAttribute('class') ?? '') +
        '|' +
        (document.documentElement.getAttribute('style') ?? '') +
        '|' +
        (document.documentElement.dataset.theme ?? ''),
      height: document.body.scrollHeight,
      surfaces
    }
  })
}

function diffSnapshots(before: Snapshot, after: Snapshot): string[] {
  const kinds: string[] = []
  if (before.url !== after.url) kinds.push('url')
  if (before.theme !== after.theme) kinds.push('theme')
  if (before.surfaces.join('\n') !== after.surfaces.join('\n')) kinds.push('surface')
  if (Math.abs(before.height - after.height) > 4) kinds.push('layout')
  if (before.norm !== after.norm) kinds.push('text')
  if (before.shape !== after.shape) kinds.push('dom')
  return kinds
}

/** 枚举作用域内「可见、可交互」的控件；危险/出声控件不点但带 skip 原因返回。 */
async function enumerate(page: Page, scopeSelector: string): Promise<RawItem[]> {
  return await page.evaluate((scope) => {
    const root = document.querySelector(scope)
    if (!root) return []
    const isVisible = (el: Element): boolean => {
      const rect = el.getBoundingClientRect()
      if (rect.width <= 0 || rect.height <= 0) return false
      const cs = getComputedStyle(el)
      if (cs.visibility === 'hidden' || cs.display === 'none' || Number(cs.opacity) === 0) return false
      if (cs.pointerEvents === 'none') return false
      const winHeight = window.innerHeight
      return rect.top < winHeight * 8 && rect.bottom > -winHeight * 2
    }
    const selector =
      'button, a[href], summary, select, input, [role=button], [role=tab], [role=switch], [role=radio], [role=checkbox], .el-switch, .el-checkbox, .el-radio-button, .el-tabs__item, .k-chip'
    for (const stale of root.querySelectorAll('[data-khaen-tour]')) stale.removeAttribute('data-khaen-tour')
    const items: Array<{
      tourId: number
      tag: string
      kind: string
      text: string
      classes: string
      disabled: boolean
      skip: string | null
      key: string
    }> = []
    let tourId = 0
    for (const el of root.querySelectorAll(selector)) {
      if (!isVisible(el)) continue
      const tag = el.tagName.toLowerCase()
      // 纯展示 chip（span 且无 role）不算可点控件
      if (tag === 'span' && !el.getAttribute('role')) continue
      const className = typeof el.className === 'string' ? el.className : ''
      const classes = className
        .split(/\s+/)
        .filter((item) => item.length > 0 && !item.startsWith('el-icon') && !item.startsWith('touch-target'))
        .slice(0, 4)
        .join('.')
      const input = el as HTMLInputElement
      const text = ((el as HTMLElement).innerText || input.value || el.getAttribute('aria-label') || input.placeholder || '')
        .replace(/\s+/g, ' ')
        .trim()
        .slice(0, 48)
      let kind = 'click'
      if (tag === 'a') kind = 'link'
      else if (tag === 'summary') kind = 'fold'
      else if (tag === 'select') kind = 'select'
      else if (tag === 'input') kind = (input.type || 'text').toLowerCase()
      else if (className.includes('k-tab') || el.getAttribute('role') === 'tab') kind = 'tab'
      else if (className.includes('k-chip')) kind = 'chip'
      else if (className.includes('el-switch') || el.getAttribute('role') === 'switch') kind = 'switch'
      else if (tag === 'button') kind = 'button'
      const disabled =
        input.disabled === true ||
        el.getAttribute('aria-disabled') === 'true' ||
        className.split(/\s+/).includes('is-disabled')
      // 危险/出声控件：不点，只记原因
      let skip: string | null = null
      if (el.closest('.speaker-test')) skip = 'SpeakerTestCard 测试音（会出声）'
      else if (className.includes('c3-audible') || el.closest('.c3-audible')) skip = 'audible 开关（测量会出声）'
      else if (/开始真实测量|开始测量|真实测量|测试音|依次测|播放/.test(text)) skip = '真实测量/测试音（会出声）'
      else if (/退出登录|注销/.test(text)) skip = '会结束会话'
      const assignedId = tourId
      if (skip === null) {
        el.setAttribute('data-khaen-tour', String(assignedId))
        tourId += 1
      }
      items.push({ tourId: assignedId, tag, kind, text, classes, disabled, skip, key: tag + '|' + classes + '|' + text })
    }
    return items
  }, scopeSelector)
}

async function waitNetworkQuiet(page: Page, monitor: NetMonitor, quietMs: number, timeoutMs: number): Promise<void> {
  const deadline = Date.now() + timeoutMs
  let quietSince = Date.now()
  while (Date.now() < deadline) {
    if (monitor.pending.size === 0) {
      if (Date.now() - quietSince >= quietMs) return
    } else {
      quietSince = Date.now()
    }
    await page.waitForTimeout(80)
  }
}

/** 等首屏数据加载完：等可见的「加载中」消失 + 网络静默。 */
async function waitReady(page: Page, monitor: NetMonitor): Promise<void> {
  await page.waitForSelector('.app-shell', { state: 'visible', timeout: 30_000 })
  await page
    .waitForFunction(
      () => {
        const pattern = /加载中|正在加载|读取中|Loading\.\.\.|Loading…/
        for (const el of document.querySelectorAll('body *')) {
          if (el.children.length > 0) continue
          if (!pattern.test(el.textContent ?? '')) continue
          const rect = el.getBoundingClientRect()
          const cs = getComputedStyle(el)
          if (rect.width > 0 && rect.height > 0 && cs.visibility !== 'hidden' && cs.display !== 'none') return false
        }
        return true
      },
      undefined,
      { timeout: 20_000 }
    )
    .catch(() => undefined)
  await waitNetworkQuiet(page, monitor, 350, 10_000)
  await page.waitForTimeout(250)
}

/** 关弹层：先 Esc，再点关闭 X（绝不点确认）。 */
async function dismissOverlays(page: Page): Promise<void> {
  for (let attempt = 0; attempt < 3; attempt += 1) {
    const open = await page.evaluate(() => {
      const selectors = [
        '.el-message-box',
        '.el-dialog',
        '.el-drawer',
        '.el-select-dropdown',
        '.el-overlay-dialog',
        '.pending-mask',
        // T378：出声 / 解除静音 / 引擎启停改成本仓库自己的二次确认框（ConfirmDialog）。
        // 它的纪律是「焦点默认在取消、Esc 等于取消、绝不把回车当确认」——
        // 所以这里只按 Esc（或点遮罩），**绝不点确认按钮**（那会把设备动起来）。
        '.k-confirm',
        '.k-confirm-mask'
      ]
      for (const selector of selectors) {
        for (const el of document.querySelectorAll(selector)) {
          const rect = el.getBoundingClientRect()
          const cs = getComputedStyle(el)
          if (rect.width > 0 && rect.height > 0 && cs.visibility !== 'hidden' && cs.display !== 'none') return true
        }
      }
      return false
    })
    if (!open) return
    await page.keyboard.press('Escape').catch(() => undefined)
    await page.waitForTimeout(120)
  }
  const closeButton = page.locator('.el-message-box__headerbtn, .el-dialog__headerbtn, .el-drawer__close-btn').first()
  if ((await closeButton.count()) > 0) await closeButton.click({ timeout: 1000 }).catch(() => undefined)
  await page.waitForTimeout(120)
}

function allowlistReason(kind: string, text: string, classes: string): string | null {
  const classList = classes.split('.')
  if (classList.includes('on') || classList.includes('c3-step--current')) return '已处于选中态（点已选项本就不该有变化）'
  if (kind === 'select') return '原生 select：弹层在 OS 层，DOM 不可见'
  if (['text', 'password', 'number', 'search', 'range', 'checkbox', 'radio', 'email', 'tel', 'time', 'date'].includes(kind)) {
    return '输入框（kind=' + kind + '）：点击只是聚焦/本地下拉，DOM 不一定变'
  }
  if (/复制/.test(text)) return '复制到剪贴板（不产生请求，DOM 不变）'
  if (/上传方案|选择文件|上传/.test(text)) return '打开文件选择器（DOM 不变）'
  if (/下载|导出/.test(text)) return '触发下载（DOM 不变）'
  if (/在新标签打开|打开历史/.test(text)) return '新标签打开（当前页 DOM 不变）'
  if (/重载|刷新|重新读取/.test(text)) return '刷新类按钮：同名 GET 重发不算 DOM 变化'
  if (/切换深浅色|深浅色/.test(text)) return '主题切换'
  return null
}

test('[control-tour] 登录（页面初始化密码）并逐页点击全部可见控件', async ({ page }, testInfo) => {
  test.setTimeout(900_000)
  const engine = testInfo.project.name
  const suffix = engine === 'chromium' ? '' : '-' + engine
  // 多 project 同一 worker 时模块级数组会复用：每个引擎从空记录开始，避免把上个引擎的控件带进报告。
  records.length = 0
  screenshots.length = 0

  const monitor = new NetMonitor(page)
  const dialogs: string[] = []
  const fileChoosers: string[] = []
  const downloads: string[] = []
  const popups: string[] = []

  page.on('dialog', (dialog) => {
    dialogs.push(dialog.type() + ': ' + dialog.message().slice(0, 120))
    void dialog.dismiss().catch(() => undefined)
  })
  page.on('filechooser', (chooser) => {
    fileChoosers.push('filechooser')
    void chooser.setFiles([]).catch(() => undefined)
  })
  page.on('download', (download) => {
    downloads.push(download.suggestedFilename())
    void download.delete().catch(() => undefined)
  })
  page.on('popup', (popup) => {
    popups.push(popup.url())
    void popup.close().catch(() => undefined)
  })

  const writeEvidence = (extra: Record<string, unknown> = {}): void => {
    const counts = { OK: 0, OK_ALLOWED: 0, DEAD: 0, FAIL: 0, NOT_CLICKABLE: 0, SKIP_DISABLED: 0, SKIP_DANGEROUS: 0 }
    for (const record of records) counts[record.verdict] += 1
    const payload = {
      generatedAt: new Date().toISOString(),
      engine,
      baseURL: 'http://127.0.0.1:8802',
      mockURL: 'http://127.0.0.1:8801',
      login: { viaSetupFlow: true, passwordUsed: '随机（仅本次运行，未落盘明文之外使用）' },
      observeMs: OBSERVE_MS,
      maxControlsPerPage: MAX_PER_PAGE,
      counts,
      total: records.length,
      screenshots,
      dialogs,
      fileChoosers,
      downloads,
      popups,
      records,
      ...extra
    }
    fs.writeFileSync(evidencePath('control-tour' + suffix + '.json'), JSON.stringify(payload, null, 2), 'utf8')
  }

  // ---- 登录：mock 默认未配置密码 → 走页面自己的「初始化密码」流程 ----
  ADMIN_PASSWORD = 'Tour-' + Math.random().toString(36).slice(2, 10) + '-Khaen9'
  await page.goto('/login', { waitUntil: 'domcontentloaded' })
  await page.waitForSelector('.login-card', { timeout: 30_000 })
  const passwordInputs = page.locator('.login-card input[type=password]')
  await passwordInputs.first().waitFor({ state: 'visible', timeout: 30_000 })
  const isSetupFlow = (await passwordInputs.count()) >= 2
  await passwordInputs.nth(0).fill(ADMIN_PASSWORD)
  if (isSetupFlow) await passwordInputs.nth(1).fill(ADMIN_PASSWORD)
  const loginStart = monitor.records.length
  await page.locator('.login-card__submit').first().click()
  await page.waitForFunction(() => location.pathname !== '/login', undefined, { timeout: 30_000 })
  await waitReady(page, monitor)
  await monitor.settleBodies(loginStart, 3000)
  const loginRequest = monitor.records.slice(loginStart).find((record) => record.path.startsWith('/api/auth/'))
  records.push({
    page: 'login',
    pageTitle: '登录/初始化',
    index: 0,
    control: isSetupFlow ? '初始化密码表单（密码 + 确认 + 提交）' : '登录表单（密码 + 提交）',
    kind: 'form',
    classes: 'login-card__form',
    disabled: false,
    verdict:
      loginRequest && loginRequest.status !== null && loginRequest.status >= 200 && loginRequest.status < 300 && isSetupFlow
        ? 'OK'
        : 'FAIL',
    requests: loginRequest
      ? [
          {
            method: loginRequest.method,
            path: loginRequest.path,
            status: loginRequest.status,
            code: loginRequest.code,
            message: loginRequest.message,
            csrf: loginRequest.csrf !== null,
            poll: false,
            atMs: 0
          }
        ]
      : [],
    reaction: { kinds: [page.url()], detail: '登录后 URL = ' + page.url() },
    readback: { expected: [], observed: [], ok: null },
    allowlist: null,
    notes: isSetupFlow ? ['mock 默认未配置密码 → 走页面初始化流程'] : ['mock 已配置密码 → 走登录流程'],
    screenshot: null
  })
  expect(isSetupFlow, 'mock 应为全新进程（未配置密码），否则说明复用了旧 mock 进程').toBe(true)
  expect(new URL(page.url()).pathname, '登录后应跳到概览页 /').toBe('/')
  await expect(page.locator('.app-shell')).toBeVisible()
  writeEvidence()

  // ---- 逐页巡检 ----
  for (const pageDef of PAGES) {
    await page.goto(pageDef.route, { waitUntil: 'domcontentloaded' })
    await waitReady(page, monitor)
    // 空闲采样：把周期性请求（SSE 重连等）排除出「点击反应」判据
    const idleStart = monitor.records.length
    await page.waitForTimeout(900)
    monitor.records.slice(idleStart).forEach(() => undefined)
    monitor.markPolling()

    const visited = new Set<string>()
    let perPageIndex = 0
    let clickedCount = 0
    for (let step = 0; step < MAX_PER_PAGE * 4; step += 1) {
      const items = await enumerate(page, '.app-main')
      const next = items.find((item) => !visited.has(item.key))
      if (!next) break
      visited.add(next.key)
      perPageIndex += 1
      const label = next.tag + (next.classes.length > 0 ? '.' + next.classes : '') + '「' + next.text + '」'

      if (next.skip !== null) {
        records.push({
          page: pageDef.route,
          pageTitle: pageDef.title,
          index: perPageIndex,
          control: label,
          kind: next.kind,
          classes: next.classes,
          disabled: next.disabled,
          verdict: 'SKIP_DANGEROUS',
          requests: [],
          reaction: { kinds: [], detail: '' },
          readback: { expected: [], observed: [], ok: null },
          allowlist: null,
          notes: ['跳过：' + next.skip],
          screenshot: null
        })
        continue
      }
      if (next.disabled) {
        records.push({
          page: pageDef.route,
          pageTitle: pageDef.title,
          index: perPageIndex,
          control: label,
          kind: next.kind,
          classes: next.classes,
          disabled: true,
          verdict: 'SKIP_DISABLED',
          requests: [],
          reaction: { kinds: [], detail: '' },
          readback: { expected: [], observed: [], ok: null },
          allowlist: null,
          notes: ['禁用：未点击（mock/契约未提供该能力，或草稿为空）'],
          screenshot: null
        })
        continue
      }

      clickedCount += 1
      const before = await snapshot(page)
      const startIndex = monitor.records.length
      const clickStart = Date.now()
      let clickError: string | null = null
      try {
        const locator = page.locator('[data-khaen-tour="' + next.tourId + '"]').first()
        await locator.scrollIntoViewIfNeeded({ timeout: 1500 }).catch(() => undefined)
        await locator.click({ timeout: 5000 })
      } catch (error) {
        clickError = String(error).slice(0, 260)
      }
      // 轮询判定窗口从「点击动作真正完成」起算：WebKit 上 scrollIntoView/可操作性检查可能耗 500ms+，
      // 若从点击前起算（旧写法），按钮自己触发的 GET 会因 >450ms 被误判成后台轮询，进而把有请求的按钮判 DEAD。
      const clickAt = Date.now()

      let after = before
      const deadline = Date.now() + OBSERVE_MS
      while (Date.now() < deadline) {
        await page.waitForTimeout(100)
        after = await snapshot(page)
        const fresh = monitor.records.slice(startIndex)
        const hasReactionRequest = fresh.some((record) => !monitor.isPoll(record, clickAt))
        const changed = diffSnapshots(before, after).length > 0
        if (hasReactionRequest || changed) break
      }
      let requests = monitor.records.slice(startIndex)
      const hasWrite = requests.some((record) => WRITE_METHODS.has(record.method))
      await page.waitForTimeout(hasWrite ? 600 : 120)
      await monitor.settleBodies(startIndex, hasWrite ? 1500 : 800)
      after = await snapshot(page)
      requests = monitor.records.slice(startIndex)

      const reactionKinds = diffSnapshots(before, after)
      const reactionRequests = requests.filter((record) => !monitor.isPoll(record, clickAt))
      if (reactionRequests.length > 0) reactionKinds.unshift('request')
      let allow = allowlistReason(next.kind, next.text, next.classes)
      if (allow === null && pageDef.route === '/routing' && /展开全部|折叠全部/.test(next.text)) {
        allow = '路由矩阵无数据（mock 缺 GET /api/routing → 405）：没有可展开/折叠的行'
      }

      const notes: string[] = []
      const fails: string[] = []
      const writes = requests.filter((record) => WRITE_METHODS.has(record.method))
      /** CSRF/认证类拒绝：401，或 403 且 code/message 指向 csrf/unauthorized。业务性 403（如 restart_disabled）不算。 */
      const isAuthRefusal = (record: NetRecord): boolean => {
        if (record.status === 401) return true
        if (record.status !== 403) return false
        const code = (record.code ?? '').toLowerCase()
        const message = (record.message ?? '').toLowerCase()
        return /csrf|unauthor|forbidden|auth/.test(code) || /csrf|unauthor/.test(message)
      }
      for (const write of writes) {
        if (isAuthRefusal(write)) {
          fails.push(
            '写请求被拒（CSRF/认证）：' + write.method + ' ' + write.path + ' -> ' + write.status + ' code=' + String(write.code) + '（X-KHAEN-CSRF ' + (write.csrf ? '有' : '缺') + '）'
          )
        }
        if (write.status === 403 && !isAuthRefusal(write)) {
          notes.push('daemon 业务性拒绝（不是缺 CSRF）：' + write.method + ' ' + write.path + ' code=' + String(write.code))
        }
        if (write.csrf === null) {
          fails.push('写请求缺 X-KHAEN-CSRF：' + write.method + ' ' + write.path)
        }
      }
      const judged = requests.filter((record) => !monitor.isPoll(record, clickAt))
      /** 页面是否已经用某种方式显示了失败（不一定带 code）。 */
      const failureMarker = /(失败|错误|不可用|未接入|未上报|降级|不支持|failed|error|unavailable|not available|not wired)/i.test(
        after.text + ' ' + after.surfaces.join(' ')
      )
      for (const record of judged) {
        if (record.status === null || (record.status >= 200 && record.status < 300)) continue
        if (isAuthRefusal(record)) {
          fails.push('401/403（认证/CSRF）：' + record.method + ' ' + record.path + ' -> ' + record.status + ' code=' + String(record.code))
          continue
        }
        if (record.code === null) {
          notes.push('非 2xx 但响应没有结构化 code：' + record.method + ' ' + record.path + ' -> ' + record.status)
          continue
        }
        const shown = after.text.includes(record.code) || after.surfaces.join(' ').includes(record.code)
        if (record.status === 404 && record.code === 'not_found') {
          notes.push('WARN(mock 缺口)：' + record.method + ' ' + record.path + ' -> 404 not_found（mock 未实现该端点），页面未显示 code')
          continue
        }
        if (!shown && !failureMarker) {
          fails.push('错误被吞：' + record.method + ' ' + record.path + ' -> ' + record.status + ' code=' + record.code + '，页面既没显示该 code 也没有任何失败提示')
        } else if (!shown) {
          notes.push('WARN：页面有失败提示但未显示 daemon 原文 code=' + record.code + '（' + record.method + ' ' + record.path + ' -> ' + record.status + '）')
        }
      }
      if (/(未知错误|unknown error|Unknown error)/.test(after.text) && judged.some((record) => record.code !== null)) {
        fails.push('页面出现「未知错误/unknown error」兜底文案（daemon 有结构化 code）')
      }

      // 写后回读（记录 + 报告，不作为硬 FAIL）
      const expected: string[] = []
      for (const write of writes) {
        for (const [prefix, paths] of Object.entries(READBACK_EXPECT)) {
          if (write.path.startsWith(prefix)) expected.push(...paths)
        }
      }
      const observed = requests.filter((record) => record.method === 'GET').map((record) => record.path)
      const readbackOk =
        writes.length === 0 || expected.length === 0
          ? null
          : expected.some((candidate) => observed.some((path) => path === candidate || path.startsWith(candidate)))

      const dead = reactionKinds.length === 0 && clickError === null && allow === null
      let verdict: ControlRecord['verdict']
      if (clickError !== null) verdict = 'NOT_CLICKABLE'
      else if (fails.length > 0) verdict = 'FAIL'
      else if (dead) verdict = 'DEAD'
      else if (reactionKinds.length === 0) verdict = 'OK_ALLOWED'
      else verdict = 'OK'

      let screenshot: string | null = null
      if (verdict === 'FAIL' || verdict === 'DEAD') {
        const name = 'control-tour' + suffix + '-' + pageDef.slug + '-' + perPageIndex + '.png'
        try {
          await page.screenshot({ path: evidencePath(name), fullPage: false, animations: 'disabled' })
          screenshot = name
          screenshots.push(name)
        } catch {
          screenshot = null
        }
      }

      records.push({
        page: pageDef.route,
        pageTitle: pageDef.title,
        index: perPageIndex,
        control: label,
        kind: next.kind,
        classes: next.classes,
        disabled: false,
        verdict,
        requests: requests.map((record) => ({
          method: record.method,
          path: record.path,
          status: record.status,
          code: record.code,
          message: record.message,
          csrf: record.csrf !== null,
          poll: monitor.isPoll(record, clickAt),
          atMs: record.at - clickStart
        })),
        reaction: {
          kinds: reactionKinds,
          detail:
            reactionKinds.length === 0
              ? '无反应'
              : '请求=' + (reactionRequests.map((record) => record.method + ' ' + record.path).join(',') || '无') +
                '；DOM=' + diffSnapshots(before, after).join(',')
        },
        readback: { expected: [...new Set(expected)], observed: [...new Set(observed)], ok: readbackOk },
        allowlist: allow,
        notes: [
          ...notes,
          ...fails,
          ...(allow !== null ? ['允许清单：' + allow] : []),
          ...(clickError !== null ? ['点击失败：' + clickError] : [])
        ],
        screenshot
      })

      // 不在循环里断言：先跑完全部控件把证据攒全，最后统一断言（一次运行拿到完整缺陷清单）
      if (clickedCount >= MAX_PER_PAGE) break
      await dismissOverlays(page)
      const pathNow = new URL(page.url()).pathname
      if (pathNow !== pageDef.route) {
        await page.goto(pageDef.route, { waitUntil: 'domcontentloaded' })
        await waitReady(page, monitor)
      }
    }
    writeEvidence()
  }

  writeEvidence()
  const failures = records.filter((record) => record.verdict === 'FAIL' || record.verdict === 'DEAD')
  expect(failures.map((record) => record.page + ' ' + record.control + ' -> ' + record.verdict), 'FAIL/DEAD 清单').toEqual([])
})
