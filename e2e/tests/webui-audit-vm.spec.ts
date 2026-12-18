/**
 * WebUI 端到端巡检（离线测试 VM / 真 daemon / 真浏览器）。
 *
 * 目的（用户长期挂账的第七件事）：**把网页版每个按钮按端到端流程走一遍**，确认每个按钮
 * 真能执行到底；并把 CSRF 失败 / 「保存不了 / 点了没反应」这类缺陷钉在证据上。
 *
 * 与 e2e/write-path.spec.ts 的分工：
 *   - write-path 跑本地临时栈（没有 rt-host 时用 page.route **mock 读接口**让控件可达）；
 *   - 本 spec 跑**真设备/真 VM**（BASE_URL 指向设备），全程不 mock：读到什么就是什么，
 *     因此它的 CSRF 与回读结论是「真环境」的，不是契约 mock 的。
 *
 * 判据（与 deploy gate 的「每个按钮执行到底」一致，缺一不可）：
 *   1. 写请求 2xx，且**绝不是** 403 forbidden / 401 unauthorized（那就是缺 CSRF / 未认证）；
 *   2. 写请求**由页面自己的 client 发出**，必须带 X-KHAEN-CSRF（本 spec 记下真实的请求头作证据）；
 *   3. 2xx 后回读与写入一致（不只看 ElMessage 提示条）；
 *   4. 非 2xx 时页面必须显示 daemon 的原始 code + message（不是「未知错误」）；
 *   5. 主按钮一步到位（不需要先点别的才生效）。
 *
 * 安全边界（本 spec 只做这些写操作）：
 *   - /volume 的软件总音量（D-030，数字域，不出声），写完**还原**；
 *   - 校准第 ②步目标曲线（T437 起）：保存/新版本会写 POST/PUT /api/calibration/target-curves，
 *     **只允许跑在本地临时审计栈**（写临时 state 的 project=default，不碰真实设备工程）；
 *   - 校准第 ①步测量 / ③步求解 / ④步对比（VM 里是 fake 后端，不会真出声）；
 *   - 其余写操作（静音开关、角色/路由/方案/格式/引擎启停、重启）**不执行**，
 *     只在报告里记 NOT_RUN + 原因。开关对话框/抽屉/右键菜单是允许的（不发写请求）。
 *
 * 跑法（对 VM）：
 *   cd e2e
 *   BASE_URL=http://127.0.0.1:18730 KHAEN_AUDIT_PASSWORD=... \
 *     npx playwright test --config=.tmp/vm-audit.config.ts tests/webui-audit-vm.spec.ts
 *
 * 本地 / CI（T428 起）：
 *   npx playwright test --config=playwright.audit.config.ts tests/webui-audit-vm.spec.ts
 *   栈由 global-setup-audit.ts 起：本地临时真 daemon（KHAEN_RT_TARGET=process、KHAEN_MEASURE_BACKEND=fake 不出声、
 *   KHAEN_SPEAKER_TEST=off、允许重启/引擎对话框但本 spec 只打开对话框、确认词填错不发写请求）；
 *   一次性口令只进进程环境。process 目标没有软件总音量 → volume 写用例显式 skip（真实写回读由 write-path/device-smoke 负责）；
 *   无 journalctl 的机器 /api/system/logs 503 logs_unavailable 由 tour 单列，不算 5xx（页面仍显示错误）。
 *
 * 证据：截图 + 每次巡检的 JSON 落在 HANDOFF/20261214-khaen-webui-audit-vm/evidence/
 * （可用 KHAEN_AUDIT_EVIDENCE 覆盖）；目录只用 gitignore 挡住的 HANDOFF，不入库。
 */
import { expect, test, type Page } from '@playwright/test'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const HERE = path.dirname(fileURLToPath(import.meta.url))

/** 被测地址：默认就是离线 VM 的 NAT 端口转发（daemon 在 VM 内 8730）。 */
const BASE_URL = (process.env.BASE_URL ?? 'http://127.0.0.1:18730').replace(/\/+$/, '')
/** 管理员密码只从环境变量读，不落盘（与 device-smoke 一致）。 */
const PASSWORD = process.env.KHAEN_AUDIT_PASSWORD ?? ''
/** 证据目录：HANDOFF（工作区交接目录，gitignore 已挡）。 */
const EVIDENCE = process.env.KHAEN_AUDIT_EVIDENCE
  ? path.resolve(process.env.KHAEN_AUDIT_EVIDENCE)
  : path.resolve(HERE, '..', '..', '..', 'HANDOFF', '20261214-khaen-webui-audit-vm', 'evidence')
const RESULTS = path.join(EVIDENCE, 'results')

/** 全部页面路由（与 webui/src/router/index.ts 一致；bass/mode/channels/layout/speakers 已重定向，不重复列）。 */
const ROUTES = [
  { path: '/', name: 'overview' },
  { path: '/volume', name: 'volume' },
  { path: '/plan', name: 'plan' },
  { path: '/aes67', name: 'aes67' },
  { path: '/devices', name: 'devices' },
  { path: '/routing', name: 'routing' },
  { path: '/attrs', name: 'attrs' },
  { path: '/format', name: 'format' },
  { path: '/calibration', name: 'calibration' },
  { path: '/calibration/legacy', name: 'calibration-legacy' },
  { path: '/system', name: 'system' },
  { path: '/system/logs', name: 'logs' }
]

/** 侧栏菜单（顺序即点击顺序）。 */
const NAV = [
  { path: '/', label: 'nav.overview' },
  { path: '/volume', label: 'nav.volume' },
  { path: '/plan', label: 'nav.plan' },
  { path: '/aes67', label: 'nav.aes67' },
  { path: '/devices', label: 'nav.devices' },
  { path: '/routing', label: 'nav.routing' },
  { path: '/attrs', label: 'nav.attrs' },
  { path: '/format', label: 'nav.format' },
  { path: '/calibration', label: 'nav.calibration' },
  { path: '/system', label: 'nav.system' },
  { path: '/system/logs', label: 'nav.logs' }
]

const WRITE_METHODS = new Set(['POST', 'PUT', 'PATCH', 'DELETE'])

interface ApiCall {
  method: string
  path: string
  status: number
  body: string
  csrfHeader: string | null
}

interface ErrorSink {
  /** 真正的 JS `console.error`（前端代码打的）——一条都不许有。 */
  consoleErrors: string[]
  /** 浏览器为 HTTP 4xx/5xx 资源自动打的那条（不是前端代码）：单独统计，不当前端 bug。 */
  resourceErrors: string[]
  /** Firefox 在整页 goto/导航时把 /api/events 长连接中断/拒绝报成的浏览器 JS 级噪声（T425 同口径），单列。 */
  eventSourceNoise: string[]
  pageErrors: string[]
  requestFailures: string[]
}

/** 采集页面发出的 /api/* 请求（含真实请求头里的 CSRF，作为「前端有没有带令牌」的直接证据）。 */
function watchApi(page: Page): ApiCall[] {
  const calls: ApiCall[] = []
  page.on('response', (response) => {
    let pathname = ''
    try {
      pathname = new URL(response.url()).pathname
    } catch {
      return
    }
    if (!pathname.startsWith('/api/')) return
    const request = response.request()
    const entry: ApiCall = { method: request.method(), path: pathname, status: response.status(), body: '', csrfHeader: null }
    calls.push(entry)
    void request
      .allHeaders()
      .then((headers) => {
        entry.csrfHeader = headers['x-khaen-csrf'] ?? null
      })
      .catch(() => undefined)
    void response
      .text()
      .then((text) => {
        entry.body = text
      })
      .catch(() => undefined)
  })
  return calls
}

/** 采集 JS 级错误（console.error 与 pageerror 一条都不许有；资源 4xx/5xx 单列）。 */
function watchErrors(page: Page): ErrorSink {
  const sink: ErrorSink = { consoleErrors: [], resourceErrors: [], eventSourceNoise: [], pageErrors: [], requestFailures: [] }
  page.on('console', (message) => {
    if (message.type() !== 'error') return
    const text = message.text()
    // 与 e2e/lib/run.ts 同一归类：Chromium 把 HTTP 4xx/5xx 资源也记成 console error，
    // 它没有 JS 堆栈、不代表前端代码报错（例如第 4 步对比在「还没有工程」时 daemon 回 404）。
    if (/^Failed to load resource/i.test(text)) {
      sink.resourceErrors.push(text)
      return
    }
    // T429：Firefox 的 EventSource（/api/events 是应用自己的 SSE）在整页导航时会由浏览器
    // 报两条 JS 异常：「...was interrupted while the page was loading」/「cannot establish a
    // connection...」。这是浏览器内置 EventSource 的导航噪声，不是前端代码 console.error；
    // 仅在文本同时命中 /api/events 与这两句时单列，其余 JS 异常仍判红（T425 acceptance 同口径）。
    if (
      /\/api\/events/.test(text) &&
      (/The connection to .*\/api\/events was interrupted while the page was loading/.test(text) ||
        /Firefox can(?:not|’t) establish a connection to the server/.test(text))
    ) {
      sink.eventSourceNoise.push(text)
      return
    }
    sink.consoleErrors.push(text)
  })
  page.on('pageerror', (error: Error) => {
    sink.pageErrors.push(error.stack ?? error.name + ': ' + error.message)
  })
  page.on('requestfailed', (request) => {
    sink.requestFailures.push(request.method() + ' ' + request.url() + ' — ' + (request.failure()?.errorText ?? '?'))
  })
  return sink
}

function writeResult(name: string, data: unknown): void {
  fs.mkdirSync(RESULTS, { recursive: true })
  fs.writeFileSync(path.join(RESULTS, name + '.json'), JSON.stringify(data, null, 2), 'utf8')
}

async function shot(page: Page, name: string): Promise<string> {
  fs.mkdirSync(EVIDENCE, { recursive: true })
  const file = path.join(EVIDENCE, name + '.png')
  await page.screenshot({ path: file, fullPage: false, animations: 'disabled' })
  return file
}

/** 打开页面并等壳挂载（前端有轮询，networkidle 可能永远不来）。 */
async function goto(page: Page, routePath: string): Promise<void> {
  await page.goto(BASE_URL + routePath, { waitUntil: 'domcontentloaded' })
  await page.waitForSelector('.app-shell, .login-card', { timeout: 15_000 })
  await page.waitForTimeout(900)
}

/** 解析 daemon 的两种错误体：{error:{code,message}} 与 {ok:false,error:"code",message}。 */
function daemonError(bodyText: string): { code: string | null; message: string | null; structured: boolean } {
  try {
    const parsed = JSON.parse(bodyText) as Record<string, unknown>
    const nested = parsed.error
    if (typeof nested === 'object' && nested !== null) {
      const inner = nested as Record<string, unknown>
      const code = typeof inner.code === 'string' ? inner.code : null
      const message = typeof inner.message === 'string' ? inner.message : null
      return { code, message, structured: code !== null && message !== null }
    }
    const code = typeof nested === 'string' ? nested : null
    const message = typeof parsed.message === 'string' ? parsed.message : null
    return { code, message, structured: code !== null && message !== null }
  } catch {
    return { code: null, message: null, structured: false }
  }
}

/** 一次「登录态上下文」：API 登录（走真 daemon，Cookie 与页面共用同一罐）。 */
async function newLoggedInPage(
  browser: import('@playwright/test').Browser,
  viewport: { width: number; height: number } = { width: 1440, height: 960 }
): Promise<Page> {
  const context = await browser.newContext({
    viewport,
    locale: 'zh-CN',
    timezoneId: 'Asia/Shanghai',
    reducedMotion: 'reduce',
    ignoreHTTPSErrors: true
  })
  const login = await context.request.post(BASE_URL + '/api/auth/login', { data: { password: PASSWORD } })
  expect(login.status(), 'API 登录必须 200（否则后面全部用例都在未登录态跑，结论无效）').toBe(200)
  const page = await context.newPage()
  return page
}

test.beforeAll(() => {
  expect(PASSWORD.length, '必须通过 KHAEN_AUDIT_PASSWORD 提供设备管理员密码（不落盘）').toBeGreaterThan(0)
  fs.mkdirSync(EVIDENCE, { recursive: true })
})

test.describe.configure({ mode: 'serial' })

// T429：串行每条各自 newContext，却不关闭；WebKit 跑到第 8 条 calibration 时
// page.goto('/calibration') 卡满 30s（单独跑 9.4s 通过），Firefox 同样需防连接/上下文累积。
// 每条结束统一关闭本浏览器打开的全部 context，确保下一引擎/下一条都是干净连接。
test.afterEach(async ({ browser }) => {
  for (const context of browser.contexts()) {
    await context.close().catch(() => undefined)
  }
})

// ---------------------------------------------------------------------------
// 1. 登录按钮：表单登录必须一步到位
// ---------------------------------------------------------------------------
test('login: 表单登录一步到位 + 会话自述一致 + 登录页语言切换与刷新后保持', async ({ browser }) => {
  const context = await browser.newContext({ viewport: { width: 1440, height: 960 }, locale: 'zh-CN' })
  const page = await context.newPage()
  const api = watchApi(page)
  const errors = watchErrors(page)

  await page.goto(BASE_URL + '/login', { waitUntil: 'domcontentloaded' })
  await page.waitForSelector('.login-card__form', { timeout: 15_000 })

  // T438/T439：未登录时语言切换在登录页（.login-card__locale）；登录后用户菜单也补齐 locale:zh-CN / locale:en-US（T439）。
  // 必须真的切到英文、写入 localStorage / <html lang>，整页刷新后仍保持英文，再切回中文登录。
  const localeButton = page.locator('.login-card__locale').first()
  const readLocale = async (): Promise<Record<string, unknown>> => ({
    label: (await page.locator('.login-card__locale').first().innerText().catch(() => '')).trim(),
    submit: (await page.locator('.login-card__submit').first().innerText().catch(() => '')).replace(/\s+/g, ' ').trim(),
    htmlLang: await page.evaluate(() => document.documentElement.lang).catch(() => null),
    stored: await page.evaluate(() => localStorage.getItem('khaen.locale')).catch(() => null)
  })
  const locale: Record<string, unknown> = { buttonCount: await localeButton.count(), initial: await readLocale() }
  if (locale.buttonCount === 1) {
    await localeButton.click()
    await page.waitForTimeout(350)
    locale.afterClickEn = await readLocale()
    await page.reload({ waitUntil: 'domcontentloaded' })
    await page.waitForSelector('.login-card__form', { timeout: 15_000 })
    await page.waitForTimeout(450)
    locale.afterReloadEn = await readLocale()
    await page.locator('.login-card__locale').first().click()
    await page.waitForTimeout(350)
    locale.afterBackZh = await readLocale()
  }
  expect(locale.buttonCount, '登录页必须有语言切换按钮').toBe(1)
  const loc = locale as Record<string, { label?: string; submit?: string; htmlLang?: string | null; stored?: string | null }>
  expect(loc.initial?.label, '默认中文时语言按钮显示当前语言').toBe('简体中文')
  expect(loc.initial?.submit, '默认中文登录按钮应是「登录」').toBe('登录')
  expect(loc.initial?.htmlLang).toBe('zh-CN')
  expect(loc.afterClickEn?.label, '点语言按钮后必须切换为 English').toBe('English')
  expect(loc.afterClickEn?.submit, '切英文后登录按钮文案必须立即变成 Sign in').toBe('Sign in')
  expect(loc.afterClickEn?.htmlLang, '切英文后 <html lang> 必须为 en-US').toBe('en-US')
  expect(loc.afterClickEn?.stored, '切英文后必须写入 localStorage[khaen.locale]').toBe('en-US')
  expect(loc.afterReloadEn?.label, '整页刷新后必须仍是英文').toBe('English')
  expect(loc.afterReloadEn?.submit, '刷新后登录按钮仍应是 Sign in').toBe('Sign in')
  expect(loc.afterReloadEn?.htmlLang).toBe('en-US')
  expect(loc.afterReloadEn?.stored).toBe('en-US')
  expect(loc.afterBackZh?.label, '再点一次必须切回简体中文').toBe('简体中文')
  expect(loc.afterBackZh?.submit).toBe('登录')
  expect(loc.afterBackZh?.htmlLang).toBe('zh-CN')
  expect(loc.afterBackZh?.stored).toBe('zh-CN')

  const password = page.locator('.login-card__form input[type=password]').first()
  await password.fill(PASSWORD)
  // 「主按钮一步到位」：只点提交，不做任何别的操作。
  await page.locator('.login-card__submit').first().click()

  await page.waitForURL((url) => !url.pathname.startsWith('/login'), { timeout: 15_000 })
  await page.waitForSelector('.app-shell', { timeout: 15_000 })
  await shot(page, 'login-after-submit')

  const loginCall = api.find((entry) => entry.path === '/api/auth/login')
  expect(loginCall, 'POST /api/auth/login 必须由页面发出').toBeTruthy()
  expect(loginCall?.status).toBe(200)

  const session = await context.request.get(BASE_URL + '/api/auth/session')
  expect(session.status(), '登录后会话必须有效').toBe(200)
  const sessionBody = (await session.json()) as { authenticated: boolean; csrf: string }
  expect(sessionBody.authenticated).toBe(true)
  expect(typeof sessionBody.csrf).toBe('string')

  expect(errors.pageErrors, 'pageerror 必须为 0').toEqual([])
  expect(errors.consoleErrors, 'console.error 必须为 0').toEqual([])
  writeResult('login', { loginCall, sessionBody: { authenticated: sessionBody.authenticated, csrfLength: sessionBody.csrf.length }, locale, errors })
  await context.close()
})

// ---------------------------------------------------------------------------
// 2. 全路由只读巡检：白屏 / console / pageerror / HTTP 非 2xx
// ---------------------------------------------------------------------------
test('tour: 12 个路由页面都能渲染，且没有前端错误', async ({ browser }) => {
  const page = await newLoggedInPage(browser)
  const errors = watchErrors(page)
  const api = watchApi(page)
  const rows: Array<Record<string, unknown>> = []

  for (const route of ROUTES) {
    api.length = 0
    errors.consoleErrors.length = 0
    errors.resourceErrors.length = 0
    errors.pageErrors.length = 0
    errors.requestFailures.length = 0
    const response = await goto(page, route.path)
    void response
    await page.waitForTimeout(400)
    const text = (await page.locator('main, .app-main, .app-shell').first().innerText().catch(() => '')).trim()
    const file = await shot(page, 'tour-' + route.name)
    const apiFailures = api.filter((entry) => entry.status >= 400)
    rows.push({
      route: route.path,
      name: route.name,
      url: page.url(),
      textLength: text.length,
      consoleErrors: [...errors.consoleErrors],
      resourceErrors: [...errors.resourceErrors],
      pageErrors: [...errors.pageErrors],
      requestFailures: [...errors.requestFailures],
      apiFailures: apiFailures.map((entry) => ({ method: entry.method, path: entry.path, status: entry.status, body: entry.body.slice(0, 200) })),
      screenshot: file
    })
  }
  writeResult('tour-routes', rows)

  const broken = rows.filter((row) => (row.textLength as number) < 50)
  expect(broken.map((row) => row.route), '每页都必须渲染出正文（>50 字符），否则是白屏').toEqual([])
  const pageErrorRoutes = rows.filter((row) => (row.pageErrors as string[]).length > 0)
  expect(pageErrorRoutes.map((row) => row.route), 'pageerror 必须为 0').toEqual([])
  const consoleErrorRoutes = rows.filter((row) => (row.consoleErrors as string[]).length > 0)
  expect(consoleErrorRoutes.map((row) => ({ route: row.route, errors: row.consoleErrors })), 'console.error 必须为 0').toEqual([])
  const resourceErrorRoutes = rows.filter((row) => (row.resourceErrors as string[]).length > 0)
  console.log('[tour] 资源层 4xx/5xx（浏览器 console 的 "Failed to load resource"，单列，不判失败）：' + JSON.stringify(resourceErrorRoutes.map((row) => ({ route: row.route, count: (row.resourceErrors as string[]).length, api: row.apiFailures }))))
  // 环境能力不可用：本地开发机/无 systemd 的 runner 上 journalctl 不可用，/api/system/logs 会如实回
  // 503 logs_unavailable（页面据此显示错误，T411 已验）。它不是 daemon 崩溃；单列，不算 5xx 失败。
  // 其它任何 5xx 仍判红。
  const isLogsUnavailable = (entry: { path: string; status: number; body?: string }): boolean =>
    entry.status === 503 && entry.path === '/api/system/logs' && (entry.body ?? '').includes('"code":"logs_unavailable"')
  const knownUnavailable = rows.flatMap((row) =>
    (row.apiFailures as Array<{ path: string; status: number; body?: string }>)
      .filter((entry) => isLogsUnavailable(entry))
      .map((entry) => row.route + ' → ' + entry.path + ' ' + entry.status)
  )
  console.log('[tour] 环境能力不可用（单列，不判失败）：' + JSON.stringify(knownUnavailable))
  const serverErrors = rows.flatMap((row) =>
    (row.apiFailures as Array<{ path: string; status: number; body?: string }>)
      .filter((entry) => entry.status >= 500 && !isLogsUnavailable(entry))
      .map((entry) => row.route + ' → ' + entry.path + ' ' + entry.status)
  )
  expect(serverErrors, '只读巡检不允许 5xx（daemon 侧崩溃/未实现）').toEqual([])
})

// ---------------------------------------------------------------------------
// 3. 控件矩阵清点：每个页面上的可交互控件（按钮/输入/下拉/开关/折叠/抽屉…）
// ---------------------------------------------------------------------------
test('inventory: 逐页清点可交互控件（含禁用与原因）', async ({ browser }) => {
  const page = await newLoggedInPage(browser)
  const pages: Array<Record<string, unknown>> = []

  for (const route of ROUTES) {
    await goto(page, route.path)
    const controls = await page.evaluate(() => {
      const selector = [
        'button',
        '[role=button]',
        'a[href]',
        'input',
        'select',
        'textarea',
        '[role=switch]',
        '[role=tab]',
        'summary',
        '[data-testid]'
      ].join(',')
      const seen = new Set<Element>()
      const out: Array<Record<string, unknown>> = []
      for (const element of Array.from(document.querySelectorAll(selector))) {
        if (seen.has(element)) continue
        seen.add(element)
        const rect = element.getBoundingClientRect()
        const style = window.getComputedStyle(element)
        const visible = rect.width > 0 && rect.height > 0 && style.visibility !== 'hidden' && style.display !== 'none'
        const label = (
          (element.getAttribute('aria-label') ??
            (element as HTMLElement).innerText ??
            element.getAttribute('placeholder') ??
            element.getAttribute('title') ??
            '') as string
        )
          .replace(/\s+/g, ' ')
          .trim()
          .slice(0, 60)
        out.push({
          tag: element.tagName.toLowerCase(),
          type: element.getAttribute('type'),
          testid: element.getAttribute('data-testid'),
          className: (element.getAttribute('class') ?? '').slice(0, 60),
          label,
          visible,
          disabled: (element as HTMLButtonElement).disabled === true || element.getAttribute('aria-disabled') === 'true'
        })
      }
      return out
    })
    const visible = controls.filter((control) => control.visible === true)
    pages.push({
      route: route.path,
      total: controls.length,
      visible: visible.length,
      enabled: visible.filter((control) => control.disabled !== true).length,
      disabled: visible.filter((control) => control.disabled === true).length,
      controls: visible
    })
  }
  writeResult('inventory-controls', pages)

  const summary = pages.map((entry) => ({
    route: entry.route,
    total: entry.total,
    visible: entry.visible,
    enabled: entry.enabled,
    disabled: entry.disabled
  }))
  console.log('[inventory] ' + JSON.stringify(summary, null, 2))
  expect(summary.length).toBe(ROUTES.length)
})

// ---------------------------------------------------------------------------
// 4. 壳层：侧栏 11 项逐个点开 / 主题 / 折叠 / 语言 / 刷新
// ---------------------------------------------------------------------------
test('shell: 侧栏 11 项逐个点击导航 + 主题/折叠/刷新/语言/改密入口（只读）', async ({ browser }) => {
  const page = await newLoggedInPage(browser)
  const api = watchApi(page)
  const errors = watchErrors(page)
  await goto(page, '/')
  const rows: Array<Record<string, unknown>> = []

  for (const item of NAV) {
    const link = page.locator('.app-shell a[href="' + item.path + '"], .app-shell [data-nav="' + item.path + '"]').first()
    if ((await link.count()) === 0) {
      rows.push({ path: item.path, navigated: false, reason: '菜单项选择器未命中（页面结构变了）' })
      continue
    }
    await link.click()
    await page.waitForTimeout(700)
    const href = new URL(page.url()).pathname
    const rendered = await page.locator('main.app-main, .app-main, main').first().innerText().catch(() => '')
    rows.push({ path: item.path, navigated: href === item.path, href, textLength: rendered.trim().length })
  }
  await shot(page, 'shell-nav-last')
  writeResult('shell-nav', rows)

  const failed = rows.filter((row) => row.navigated === false)
  expect(failed, '侧栏每个菜单项点下去都必须真的切到对应路由').toEqual([])

  // T438：旧用例标题写了主题/折叠/刷新，实际只点了导航。现在真正点这些壳层控件并硬断言效果。
  // (a) 折叠：点 brand__collapse → 壳层 collapsed / 标签消失 / aria 反转 / localStorage 持久化 → reload 保持 → 再点展开。
  const appShell = page.locator('.app-shell').first()
  const collapseBtn = page.locator('.app-sidebar .brand__collapse').first()
  const navLabels = page.locator('.app-sidebar .nav-item__label')
  const sidebarState = async (): Promise<Record<string, unknown>> => ({
    collapsed: await appShell.evaluate((element) => element.classList.contains('app-shell--collapsed')).catch(() => null),
    labels: await navLabels.count(),
    aria: (await page.locator('.app-sidebar .brand__collapse').first().getAttribute('aria-label').catch(() => '')) ?? '',
    stored: await page.evaluate(() => localStorage.getItem('khaen.sidebar')).catch(() => null)
  })
  const collapse: Record<string, unknown> = { buttonCount: await collapseBtn.count(), before: await sidebarState() }
  if (collapse.buttonCount === 1) {
    await collapseBtn.click()
    await page.waitForTimeout(450)
    collapse.afterCollapse = await sidebarState()
    await shot(page, 'shell-collapsed')
    await page.reload({ waitUntil: 'domcontentloaded' })
    await page.waitForSelector('.app-shell', { timeout: 15_000 })
    await page.waitForTimeout(900)
    collapse.afterReload = await sidebarState()
    await page.locator('.app-sidebar .brand__collapse').first().click()
    await page.waitForTimeout(450)
    collapse.afterExpand = await sidebarState()
    await shot(page, 'shell-expanded')
  }
  const cs = collapse as Record<string, Record<string, unknown>>
  expect(collapse.buttonCount, '侧栏必须有折叠按钮').toBe(1)
  expect(cs.before?.collapsed, '1440 宽全新会话默认应展开侧栏').toBe(false)
  expect(cs.before?.labels, '展开时 11 个导航项的可见文字标签应齐全').toBe(NAV.length)
  expect(cs.before?.aria, '展开时折叠按钮 aria 应为「收起侧栏」').toBe('收起侧栏')
  expect(cs.afterCollapse?.collapsed, '点折叠后壳层必须进入 app-shell--collapsed 态').toBe(true)
  expect(cs.afterCollapse?.labels, '折叠后导航文字标签必须消失（只留图标）').toBe(0)
  expect(cs.afterCollapse?.aria, '折叠后 aria 必须变为「展开侧栏」').toBe('展开侧栏')
  expect(cs.afterCollapse?.stored, '折叠状态必须写入 localStorage[khaen.sidebar]').toBe('collapsed')
  expect(cs.afterReload?.collapsed, '整页刷新后折叠状态必须保持').toBe(true)
  expect(cs.afterReload?.labels, '刷新后仍应保持折叠（不能闪回展开）').toBe(0)
  expect(cs.afterReload?.aria).toBe('展开侧栏')
  expect(cs.afterExpand?.collapsed, '再点展开后必须恢复 expanded 态').toBe(false)
  expect(cs.afterExpand?.labels, '展开后 11 个导航文字标签必须回来').toBe(NAV.length)
  expect(cs.afterExpand?.aria, '展开后 aria 必须变回「收起侧栏」').toBe('收起侧栏')
  expect(cs.afterExpand?.stored, '展开状态必须写入 localStorage[khaen.sidebar]').toBe('expanded')

  // (b) 主题：顶栏快捷按钮 + 用户菜单三条命令都要真的改 html[data-theme]/mode、dark class、meta、localStorage。
  const readTheme = async (): Promise<Record<string, unknown>> =>
    page.evaluate(() => ({
      theme: document.documentElement.getAttribute('data-theme'),
      mode: document.documentElement.getAttribute('data-theme-mode'),
      darkClass: document.documentElement.classList.contains('dark'),
      colorScheme: document.documentElement.style.colorScheme,
      meta: document.getElementById('khaen-theme-color')?.getAttribute('content') ?? null,
      stored: localStorage.getItem('khaen.theme')
    })).catch(() => ({ theme: null, mode: null, darkClass: null, colorScheme: null, meta: null, stored: null }))
  const themeBtn = page.locator('.app-sidebar .sidebar-footer button[aria-label="切换深浅色"]').first()
  const theme: Record<string, unknown> = { quickButtonCount: await themeBtn.count(), initial: await readTheme() }
  if (theme.quickButtonCount === 1) {
    await themeBtn.click()
    await page.waitForTimeout(350)
    theme.afterQuickToggle = await readTheme()
    await themeBtn.click()
    await page.waitForTimeout(350)
    theme.afterQuickToggleBack = await readTheme()
  }
  const menuBtn = page.locator('.app-sidebar .sidebar-footer button[aria-label="用户菜单"]').first()
  theme.menuButtonCount = await menuBtn.count()
  theme.menuItems = []
  if (theme.menuButtonCount === 1) {
    const chooseMenu = async (label: string): Promise<void> => {
      await menuBtn.click()
      await page.waitForTimeout(300)
      const item = page.locator('.el-dropdown-menu__item:visible').filter({ hasText: label }).first()
      await item.waitFor({ state: 'visible', timeout: 5000 })
      await item.click()
      await page.waitForTimeout(450)
    }
    await menuBtn.click()
    await page.waitForTimeout(300)
    theme.menuItems = (await page.locator('.el-dropdown-menu__item:visible').allInnerTexts().catch(() => [] as string[])).map((text) => text.replace(/\s+/g, ' ').trim())
    const itemSystem = page.locator('.el-dropdown-menu__item:visible').filter({ hasText: '跟随系统' }).first()
    if (await itemSystem.count()) {
      await itemSystem.click()
      await page.waitForTimeout(350)
      theme.afterMenuSystem = await readTheme()
    }
    await chooseMenu('深色')
    theme.afterMenuDark = await readTheme()
    await chooseMenu('浅色')
    theme.afterMenuLight = await readTheme()
    await chooseMenu('跟随系统')
    theme.afterMenuSystemAgain = await readTheme()
    await shot(page, 'shell-theme-menu')
  }
  const th = theme as Record<string, Record<string, unknown>>
  expect(theme.quickButtonCount, '侧栏必须有深浅色快捷切换按钮').toBe(1)
  expect(['dark', 'light'], '初始 html[data-theme] 必须由运行时解析并写入').toContain(th.initial?.theme)
  expect(th.initial?.mode, '全新会话默认主题模式应为 system').toBe('system')
  expect(th.initial?.stored, '全新会话不应预置 localStorage[khaen.theme]').toBe(null)
  expect(th.afterQuickToggle?.theme, '点深浅色按钮后解析主题必须翻转').not.toBe(th.initial?.theme)
  expect(th.afterQuickToggle?.mode, '快捷切换必须落成显式 dark/light（覆盖 system）').toBe(th.afterQuickToggle?.theme)
  expect(th.afterQuickToggle?.stored).toBe(th.afterQuickToggle?.mode)
  expect(th.afterQuickToggle?.darkClass, 'html.dark 必须与解析主题同步').toBe(th.afterQuickToggle?.theme === 'dark')
  expect(th.afterQuickToggle?.colorScheme).toBe(th.afterQuickToggle?.theme)
  expect(th.afterQuickToggle?.meta, 'theme-color meta 必须跟随主题背景色').toBe(th.afterQuickToggle?.theme === 'dark' ? '#0f1115' : '#f5f7fb')
  expect(th.afterQuickToggleBack?.theme, '再点一次必须回到初始解析主题').toBe(th.initial?.theme)
  expect(th.afterQuickToggleBack?.mode).toBe(th.afterQuickToggleBack?.theme)
  expect(th.afterQuickToggleBack?.stored).toBe(th.afterQuickToggleBack?.mode)
  expect(theme.menuButtonCount, '侧栏必须有用户菜单按钮').toBe(1)
  const menuText = ((theme.menuItems as string[]) ?? []).join(' | ')
  expect(menuText, '用户菜单必须列出三条主题命令、两种语言、修改密码与退出登录').toContain('跟随系统')
  expect(menuText).toContain('深色')
  expect(menuText).toContain('浅色')
  expect(menuText, 'T439：登录后用户菜单必须补上「简体中文」语言入口').toContain('简体中文')
  expect(menuText, 'T439：登录后用户菜单必须补上 English 语言入口').toContain('English')
  expect(menuText, 'T439：用户菜单必须补上「修改密码」入口（menuCommands 已有 system:password 分发）').toContain('修改密码')
  expect(menuText).toContain('退出登录')
  expect(th.afterMenuSystem?.mode, '菜单「跟随系统」必须把 data-theme-mode 设为 system').toBe('system')
  expect(th.afterMenuSystem?.stored).toBe('system')
  expect(th.afterMenuSystem?.theme).toBe(th.initial?.theme)
  expect(th.afterMenuDark?.theme, '菜单「深色」必须把解析主题设为 dark').toBe('dark')
  expect(th.afterMenuDark?.mode).toBe('dark')
  expect(th.afterMenuDark?.stored).toBe('dark')
  expect(th.afterMenuDark?.darkClass).toBe(true)
  expect(th.afterMenuDark?.meta).toBe('#0f1115')
  expect(th.afterMenuLight?.theme, '菜单「浅色」必须把解析主题设为 light').toBe('light')
  expect(th.afterMenuLight?.mode).toBe('light')
  expect(th.afterMenuLight?.stored).toBe('light')
  expect(th.afterMenuLight?.darkClass).toBe(false)
  expect(th.afterMenuLight?.meta).toBe('#f5f7fb')
  expect(th.afterMenuSystemAgain?.mode, '菜单再次「跟随系统」必须恢复 system').toBe('system')
  expect(th.afterMenuSystemAgain?.stored).toBe('system')
  expect(th.afterMenuSystemAgain?.theme).toBe(th.initial?.theme)
  expect(th.afterMenuSystemAgain?.darkClass).toBe(th.initial?.theme === 'dark')

  // (c) 刷新：点侧栏刷新按钮必须真的再发 GET /api/status 并 200，状态点仍渲染；全程零写请求。
  const refreshBtn = page.locator('.app-sidebar .sidebar-footer button[aria-label="刷新"]').first()
  const refresh: Record<string, unknown> = { buttonCount: await refreshBtn.count(), disabledBefore: await refreshBtn.isDisabled().catch(() => null) }
  if (refresh.buttonCount === 1) {
    const statusBefore = api.filter((entry) => entry.method === 'GET' && entry.path === '/api/status').length
    const waitStatus = page
      .waitForResponse((response) => {
        try {
          return response.request().method() === 'GET' && new URL(response.url()).pathname === '/api/status'
        } catch {
          return false
        }
      }, { timeout: 15_000 })
      .catch(() => null)
    await refreshBtn.click()
    const statusResponse = await waitStatus
    await page.waitForTimeout(600)
    refresh.responseStatus = statusResponse?.status() ?? null
    refresh.apiStatusCalls = api.filter((entry) => entry.method === 'GET' && entry.path === '/api/status').slice(statusBefore).map((entry) => entry.status)
    refresh.disabledAfter = await refreshBtn.isDisabled().catch(() => null)
    refresh.statusDotCount = await page.locator('.app-sidebar .sidebar-footer .connection-dot').count()
  }
  const rf = refresh as { buttonCount: number; disabledBefore?: boolean | null; responseStatus?: number | null; apiStatusCalls?: number[]; disabledAfter?: boolean | null; statusDotCount?: number }
  expect(rf.buttonCount, '侧栏必须有刷新状态按钮').toBe(1)
  expect(rf.disabledBefore, '刷新按钮初始必须可用').toBe(false)
  expect(rf.responseStatus, '点刷新必须真的发出 GET /api/status 并收到 200').toBe(200)
  expect((rf.apiStatusCalls ?? []).length, '点刷新后应观察到新的 GET /api/status 响应').toBeGreaterThan(0)
  expect((rf.apiStatusCalls ?? []).every((status) => status === 200), '刷新触发的 /api/status 必须全为 200').toBe(true)
  expect(rf.statusDotCount ?? 0, '刷新后侧栏状态点仍必须渲染').toBeGreaterThan(0)
  expect(rf.disabledAfter, '刷新完成后按钮必须恢复可用').toBe(false)

  // (d) T439：登录后的用户菜单补齐语言切换（locale:zh-CN / locale:en-US）。切 English 必须让壳层文案立即变英文
  // 并写 localStorage / <html lang>；再切回简体中文恢复。用结构选择器打开菜单，因为按钮 aria 本身会随语言变。
  const dropdownBtn = page.locator('.app-sidebar .sidebar-footer .el-dropdown button').first()
  const readShellLocale = async (): Promise<Record<string, unknown>> => ({
    htmlLang: await page.evaluate(() => document.documentElement.lang).catch(() => null),
    stored: await page.evaluate(() => localStorage.getItem('khaen.locale')).catch(() => null),
    navLabels: await page.locator('.app-sidebar .nav-item__label').allInnerTexts().catch(() => [] as string[]),
    userMenuAria: (await page.locator('.app-sidebar .sidebar-footer .el-dropdown button').first().getAttribute('aria-label').catch(() => '')) ?? ''
  })
  const chooseDropdown = async (label: string): Promise<void> => {
    await dropdownBtn.click()
    await page.waitForTimeout(300)
    const item = page.locator('.el-dropdown-menu__item:visible').filter({ hasText: label }).first()
    await item.waitFor({ state: 'visible', timeout: 5000 })
    await item.click()
    await page.waitForTimeout(550)
  }
  const menuLocale: Record<string, unknown> = { before: await readShellLocale() }
  await chooseDropdown('English')
  menuLocale.afterEn = await readShellLocale()
  await shot(page, 'shell-locale-en')
  await chooseDropdown('简体中文')
  menuLocale.afterZh = await readShellLocale()
  const ml = menuLocale as Record<string, Record<string, unknown>>
  const beforeNav = (ml.before?.navLabels as string[] | undefined) ?? []
  const enNav = (ml.afterEn?.navLabels as string[] | undefined) ?? []
  const zhNav = (ml.afterZh?.navLabels as string[] | undefined) ?? []
  expect(ml.before?.htmlLang, '初始壳层语言应为 zh-CN').toBe('zh-CN')
  expect(ml.before?.stored, '全新会话不应预置 localStorage[khaen.locale]').toBe(null)
  expect(beforeNav.length, '初始侧栏 11 个导航标签应渲染').toBe(NAV.length)
  expect(beforeNav[0], '初始侧栏首项应为中文「概览」').toBe('概览')
  expect(ml.before?.userMenuAria, '初始用户菜单按钮 aria 应为「用户菜单」').toBe('用户菜单')
  expect(ml.afterEn?.htmlLang, '菜单选 English 后 <html lang> 必须立即变为 en-US').toBe('en-US')
  expect(ml.afterEn?.stored, '菜单选 English 后必须写 localStorage[khaen.locale]=en-US').toBe('en-US')
  expect(enNav.length, '切英文后侧栏 11 个导航标签仍应渲染').toBe(NAV.length)
  expect(enNav[0], '切英文后侧栏首项应变成 Overview（壳层文案立即切换）').toBe('Overview')
  expect(enNav.join('|'), '切英文后导航文案必须整体变英文（含 Calibration/Logs）').toMatch(/Calibration.*Logs/)
  expect(ml.afterEn?.userMenuAria, '切英文后用户菜单按钮 aria 必须同步为 User menu').toBe('User menu')
  expect(ml.afterZh?.htmlLang, '菜单选简体中文后 <html lang> 必须回到 zh-CN').toBe('zh-CN')
  expect(ml.afterZh?.stored).toBe('zh-CN')
  expect(zhNav.length).toBe(NAV.length)
  expect(zhNav[0], '切回中文后侧栏首项应是「概览」').toBe('概览')
  expect(ml.afterZh?.userMenuAria).toBe('用户菜单')

  // (e) T439：菜单「修改密码」（system:password）必须跳到 /system#system-password 并且**真的看得到改密卡片**。
  // card 在系统页 <details> 高级区里；若只改 hash 不展开，用户会以为点了没反应。只看不填、不发 POST。
  await dropdownBtn.click()
  await page.waitForTimeout(300)
  const pwdItems = await page.locator('.el-dropdown-menu__item:visible').allInnerTexts().catch(() => [] as string[])
  const pwdItem = page.locator('.el-dropdown-menu__item:visible').filter({ hasText: '修改密码' }).first()
  const passwordNav: Record<string, unknown> = {
    menuItemVisible: await pwdItem.isVisible().catch(() => false),
    menuItems: pwdItems.map((text) => text.replace(/\s+/g, ' ').trim())
  }
  if (passwordNav.menuItemVisible === true) {
    await pwdItem.click()
    await page.waitForTimeout(1000)
    const pwdCard = page.locator('#system-password').first()
    passwordNav.path = new URL(page.url()).pathname
    passwordNav.hash = new URL(page.url()).hash
    passwordNav.detailsOpen = await pwdCard
      .evaluate((element) => {
        const details = element.closest('details')
        return details === null ? null : (details as HTMLDetailsElement).open
      })
      .catch(() => null)
    passwordNav.cardVisible = await pwdCard.isVisible().catch(() => false)
    passwordNav.cardText = (await pwdCard.innerText().catch(() => '')).replace(/\s+/g, ' ').trim().slice(0, 400)
    passwordNav.inViewport = await pwdCard
      .evaluate((element) => {
        const rect = element.getBoundingClientRect()
        return rect.top >= 0 && rect.top < window.innerHeight && rect.height > 20
      })
      .catch(() => false)
    await shot(page, 'shell-password-nav')
  }
  expect(passwordNav.menuItemVisible, '用户菜单必须列出「修改密码」入口').toBe(true)
  expect(passwordNav.path, '点「修改密码」必须路由到 /system').toBe('/system')
  expect(passwordNav.hash, '必须落到 #system-password 锚点').toBe('#system-password')
  expect(passwordNav.detailsOpen, '改密卡片所在的「高级」折叠 details 必须自动展开（否则卡片被藏起来 = 点了没反应）').toBe(true)
  expect(passwordNav.cardVisible, '路由后 #system-password 改密卡片必须真的可见').toBe(true)
  expect(String(passwordNav.cardText ?? ''), '可见卡片必须含修改密码表单正文').toMatch(/修改密码|当前密码|旧密码|新密码/)
  expect(passwordNav.inViewport, '路由后改密卡片必须滚入视口').toBe(true)

  const writes = api.filter((entry) => WRITE_METHODS.has(entry.method)).map((entry) => entry.method + ' ' + entry.path)
  expect(writes, '壳层只读巡检（导航/折叠/主题/刷新/语言/改密入口）全程不得发出写请求').toEqual([])
  writeResult('shell-controls', { collapse, theme, refresh, menuLocale, passwordNav, writes })

  await shot(page, 'shell-ends')
  expect(errors.pageErrors, 'pageerror 必须为 0').toEqual([])
  expect(errors.consoleErrors, 'console.error 必须为 0').toEqual([])
})

// ---------------------------------------------------------------------------
// 4b. 移动端抽屉（T440）：此前所有真 daemon 审计都在 1440 桌面视口，<768 的头部「打开导航」按钮、
//     抽屉、遮罩、Escape、导航后自动收起在真浏览器里从未被点过（acceptance 手机用例只验布局/触控尺寸）。
// ---------------------------------------------------------------------------
test('mobile-drawer: 390×844 抽屉打开/关闭 + footer 三按钮真实点击 + 导航后自动收起（只读）', async ({ browser }) => {
  const page = await newLoggedInPage(browser, { width: 390, height: 844 })
  const api = watchApi(page)
  const errors = watchErrors(page)
  await goto(page, '/')

  type DrawerState = {
    mobileClass: boolean | null
    drawerOpen: boolean | null
    headerVisible: boolean
    menuButtonCount: number
    menuButtonVisible: boolean
    sidebarCount: number
    backdropCount: number
    url: string
  }
  const readDrawerState = async (): Promise<DrawerState> => {
    const shell = page.locator('.app-shell').first()
    const menuBtn = page.locator('.app-header button[aria-label="打开导航"]').first()
    return {
      mobileClass: await shell.evaluate((element) => element.classList.contains('app-shell--mobile')).catch(() => null),
      drawerOpen: await shell.evaluate((element) => element.classList.contains('is-drawer-open')).catch(() => null),
      headerVisible: await page.locator('.app-header').first().isVisible().catch(() => false),
      menuButtonCount: await menuBtn.count(),
      menuButtonVisible: await menuBtn.isVisible().catch(() => false),
      sidebarCount: await page.locator('.app-sidebar').count(),
      backdropCount: await page.locator('.drawer-backdrop').count(),
      url: new URL(page.url()).pathname
    }
  }
  const record: Record<string, unknown> = { initial: await readDrawerState() }
  const initial = record.initial as DrawerState
  const menuButton = page.locator('.app-header button[aria-label="打开导航"]').first()
  if (initial.menuButtonCount === 1) {
    await menuButton.click()
    await page.waitForTimeout(500)
    record.afterOpen = await readDrawerState()
    const sidebar = page.locator('.app-sidebar').first()
    record.sidebarVisibleAfterOpen = await sidebar.isVisible().catch(() => false)
    record.sidebarBoxAfterOpen = await sidebar.boundingBox().catch(() => null)
    record.drawerNavCount = await page.locator('.app-sidebar a.nav-item').count()
    record.drawerNavLabels = await page.locator('.app-sidebar .nav-item__label').allInnerTexts().catch(() => [] as string[])
    record.drawerBrandVisible = await page.locator('.app-sidebar .brand__name').first().isVisible().catch(() => false)
    record.brandCollapseCount = await page.locator('.app-sidebar .brand__collapse').count()
    record.footerButtonsVisible = await page
      .locator('.app-sidebar .sidebar-footer button')
      .evaluateAll((nodes) => nodes.filter((node) => { const rect = node.getBoundingClientRect(); return rect.width > 0 && rect.height > 0 }).length)
      .catch(() => 0)
    // T440：不仅要有尺寸——抽屉底部三个按钮必须真的落在 390×844 视口里。v2.css 的 height:100vh 叠在
    // main.css 移动抽屉 top:56px 上会把侧栏底边推到 y=900（屏外 56px），footer 按钮就点不到了。
    record.footerButtons = await page
      .locator('.app-sidebar .sidebar-footer button')
      .evaluateAll((nodes) =>
        nodes.map((node) => {
          const rect = node.getBoundingClientRect()
          return {
            label: node.getAttribute('aria-label') ?? '',
            top: Math.round(rect.top),
            bottom: Math.round(rect.bottom),
            left: Math.round(rect.left),
            right: Math.round(rect.right),
            inViewport: rect.top >= 0 && rect.bottom <= window.innerHeight && rect.left >= 0 && rect.right <= window.innerWidth
          }
        })
      )
      .catch(() => [] as Array<Record<string, unknown>>)
    record.sidebarMetrics = await sidebar
      .evaluate((element) => {
        const rect = element.getBoundingClientRect()
        return {
          clientHeight: element.clientHeight,
          scrollHeight: element.scrollHeight,
          scrollTop: element.scrollTop,
          rectTop: Math.round(rect.top),
          rectBottom: Math.round(rect.bottom),
          innerHeight: window.innerHeight
        }
      })
      .catch(() => null)
    record.backdropVisible = await page.locator('.drawer-backdrop').first().isVisible().catch(() => false)
    await shot(page, 'mobile-drawer-open')
    // 遮罩露在抽屉右边的区域（抽屉宽 232，点在 x=360）→ 点击必须关闭抽屉。
    await page.locator('.drawer-backdrop').first().click({ position: { x: 360, y: 400 } })
    await page.waitForTimeout(500)
    record.afterBackdropClick = await readDrawerState()
    const afterBackdrop = record.afterBackdropClick as DrawerState
    if (afterBackdrop.menuButtonCount === 1) {
      await menuButton.click()
      await page.waitForTimeout(400)
      record.reopenedForEsc = await readDrawerState()
      await page.keyboard.press('Escape')
      await page.waitForTimeout(450)
      record.afterEscape = await readDrawerState()
    }
    const afterEscape = record.afterEscape as DrawerState | undefined
    if (afterEscape?.menuButtonCount === 1) {
      await menuButton.click()
      await page.waitForTimeout(400)
      const formatLink = page.locator('.app-sidebar a.nav-item[href="/format"]').first()
      record.drawerLinkVisible = await formatLink.isVisible().catch(() => false)
      await formatLink.click()
      await page.waitForTimeout(900)
      record.afterNavClick = await readDrawerState()
      record.formatHeading = (await page.locator('.app-main').first().innerText().catch(() => '')).replace(/\s+/g, ' ').trim().slice(0, 200)
      await shot(page, 'mobile-drawer-after-nav')
      // T441：T440 只验证了 footer 三按钮在视口里可见；本轮在移动抽屉打开态下真的逐个点击：
      // 主题（亮→暗→亮）、刷新（新发 GET /api/status 200）、用户菜单（切 English → Change password）。
      const afterNavState = record.afterNavClick as DrawerState
      if (afterNavState.menuButtonCount === 1) {
        await menuButton.click()
        await page.waitForTimeout(500)
        record.drawerReopenedForFooter = await readDrawerState()
        const readTheme = async (): Promise<Record<string, unknown>> =>
          page.evaluate(() => ({
            theme: document.documentElement.getAttribute('data-theme'),
            mode: document.documentElement.getAttribute('data-theme-mode'),
            darkClass: document.documentElement.classList.contains('dark'),
            stored: localStorage.getItem('khaen.theme')
          })).catch(() => ({ theme: null, mode: null, darkClass: null, stored: null }))
        const footerThemeBtn = page.locator('.app-sidebar .sidebar-footer button[aria-label="切换深浅色"]').first()
        record.footerThemeBefore = await readTheme()
        await footerThemeBtn.click()
        await page.waitForTimeout(400)
        record.footerThemeAfter = await readTheme()
        await footerThemeBtn.click()
        await page.waitForTimeout(400)
        record.footerThemeRestored = await readTheme()

        const footerRefreshBtn = page.locator('.app-sidebar .sidebar-footer button[aria-label="刷新"]').first()
        const statusBefore = api.filter((entry) => entry.method === 'GET' && entry.path === '/api/status').length
        const waitStatus = page
          .waitForResponse((response) => {
            try {
              return response.request().method() === 'GET' && new URL(response.url()).pathname === '/api/status'
            } catch {
              return false
            }
          }, { timeout: 15_000 })
          .catch(() => null)
        await footerRefreshBtn.click()
        const footerStatusResponse = await waitStatus
        await page.waitForTimeout(600)
        record.footerRefresh = {
          status: footerStatusResponse?.status() ?? null,
          apiStatusCalls: api.filter((entry) => entry.method === 'GET' && entry.path === '/api/status').slice(statusBefore).map((entry) => entry.status),
          drawerStillOpen: (await readDrawerState()).drawerOpen
        }
        await shot(page, 'mobile-drawer-footer-actions')

        const drawerMenuBtn = page.locator('.app-sidebar .sidebar-footer .el-dropdown button').first()
        await drawerMenuBtn.click()
        await page.waitForTimeout(300)
        record.footerMenuItems = (await page.locator('.el-dropdown-menu__item:visible').allInnerTexts().catch(() => [] as string[])).map((text) => text.replace(/\s+/g, ' ').trim())
        const mobileEn = page.locator('.el-dropdown-menu__item:visible').filter({ hasText: 'English' }).first()
        await mobileEn.waitFor({ state: 'visible', timeout: 5000 })
        await mobileEn.click()
        await page.waitForTimeout(550)
        record.afterMobileLocaleEn = {
          after: await readDrawerState(),
          htmlLang: await page.evaluate(() => document.documentElement.lang).catch(() => null),
          stored: await page.evaluate(() => localStorage.getItem('khaen.locale')).catch(() => null),
          navLabels: await page.locator('.app-sidebar .nav-item__label').allInnerTexts().catch(() => [] as string[]),
          userMenuAria: (await page.locator('.app-sidebar .sidebar-footer .el-dropdown button').first().getAttribute('aria-label').catch(() => '')) ?? ''
        }
        await shot(page, 'mobile-drawer-locale-en')

        await drawerMenuBtn.click()
        await page.waitForTimeout(300)
        const mobilePwdItem = page.locator('.el-dropdown-menu__item:visible').filter({ hasText: 'Change password' }).first()
        record.mobilePwdItemVisible = await mobilePwdItem.isVisible().catch(() => false)
        if (record.mobilePwdItemVisible === true) {
          await mobilePwdItem.click()
          await page.waitForTimeout(1000)
        }
        const mobilePwdCard = page.locator('#system-password').first()
        const mobilePwdState = await readDrawerState()
        record.afterMobilePasswordNav = {
          drawerOpen: mobilePwdState.drawerOpen,
          sidebarCount: mobilePwdState.sidebarCount,
          backdropCount: mobilePwdState.backdropCount,
          path: new URL(page.url()).pathname,
          hash: new URL(page.url()).hash,
          detailsOpen: await mobilePwdCard
            .evaluate((element) => {
              const details = element.closest('details')
              return details === null ? null : (details as HTMLDetailsElement).open
            })
            .catch(() => null),
          cardVisible: await mobilePwdCard.isVisible().catch(() => false),
          inViewport: await mobilePwdCard
            .evaluate((element) => {
              const rect = element.getBoundingClientRect()
              return rect.top >= 0 && rect.top < window.innerHeight && rect.height > 20
            })
            .catch(() => false),
          cardText: (await mobilePwdCard.innerText().catch(() => '')).replace(/\s+/g, ' ').trim().slice(0, 300)
        }
        await shot(page, 'mobile-drawer-password')
      }
    }
  }
  const writes = api.filter((entry) => WRITE_METHODS.has(entry.method)).map((entry) => entry.method + ' ' + entry.path)
  record.writes = writes
  writeResult('mobile-drawer', record)

  const afterOpen = record.afterOpen as DrawerState | undefined
  const afterBackdrop = record.afterBackdropClick as DrawerState | undefined
  const afterEscape = record.afterEscape as DrawerState | undefined
  const afterNav = record.afterNavClick as DrawerState | undefined
  const drawerBox = record.sidebarBoxAfterOpen as { x: number; y: number; width: number; height: number } | null
  expect(initial.mobileClass, '390 宽必须进入 app-shell--mobile（<768 断点）').toBe(true)
  expect(initial.drawerOpen, '初始不应是抽屉打开态').toBe(false)
  expect(initial.headerVisible, '移动端必须显示带菜单按钮的 .app-header').toBe(true)
  expect(initial.menuButtonCount, '移动端头部必须有「打开导航」按钮').toBe(1)
  expect(initial.menuButtonVisible, '「打开导航」按钮必须可见').toBe(true)
  expect(initial.sidebarCount, '抽屉关闭时不应渲染侧栏').toBe(0)
  expect(initial.backdropCount, '抽屉关闭时不应渲染遮罩').toBe(0)
  expect(afterOpen, '点「打开导航」后必须有读回状态').toBeDefined()
  expect(afterOpen?.mobileClass).toBe(true)
  expect(afterOpen?.drawerOpen, '点「打开导航」后必须进入 is-drawer-open').toBe(true)
  expect(afterOpen?.sidebarCount, '抽屉打开后必须渲染侧栏').toBe(1)
  expect(afterOpen?.backdropCount, '抽屉打开后必须渲染遮罩').toBe(1)
  expect(record.sidebarVisibleAfterOpen, '抽屉打开后侧栏必须可见').toBe(true)
  expect(drawerBox !== null && drawerBox.x >= 0 && drawerBox.x + drawerBox.width <= 390, '抽屉必须滑入 390 宽视口内（不能仍被 translateX(-100%) 留在屏外）').toBe(true)
  expect(record.drawerNavCount, '抽屉必须列出 11 个导航项').toBe(NAV.length)
  expect(((record.drawerNavLabels as string[]) ?? []).length, '抽屉展开态应显示 11 个导航文字标签').toBe(NAV.length)
  expect(record.drawerBrandVisible, '抽屉必须显示品牌名').toBe(true)
  expect(record.brandCollapseCount, '移动端抽屉没有桌面侧栏的折叠按钮').toBe(0)
  expect(Number(record.footerButtonsVisible ?? 0), '抽屉底部刷新/主题/用户菜单三个按钮必须可见').toBe(3)
  const footerButtons = (record.footerButtons as Array<{ label?: string; inViewport?: boolean }> | undefined) ?? []
  const sidebarMetrics = record.sidebarMetrics as { rectTop?: number; rectBottom?: number; innerHeight?: number } | null
  expect(footerButtons.length, '抽屉底部应捕到刷新/主题/用户菜单三个按钮').toBe(3)
  expect(footerButtons.every((button) => button.inViewport === true), '抽屉底部三个按钮必须全部落在视口内（不能被 100vh+56px 推到屏外）: ' + JSON.stringify(footerButtons)).toBe(true)
  expect(Number(sidebarMetrics?.rectBottom ?? 9999), '抽屉下边缘不得超出视口底部: ' + JSON.stringify(sidebarMetrics)).toBeLessThanOrEqual(Number(sidebarMetrics?.innerHeight ?? 0) + 1)
  expect(Number(sidebarMetrics?.rectTop ?? 0), '抽屉上边缘应紧贴 56px 头部下方').toBe(56)
  expect(record.backdropVisible, '抽屉打开后遮罩必须可见').toBe(true)
  expect(afterBackdrop?.drawerOpen, '点遮罩后抽屉必须关闭').toBe(false)
  expect(afterBackdrop?.sidebarCount, '点遮罩后侧栏必须卸载').toBe(0)
  expect(afterBackdrop?.backdropCount, '点遮罩后遮罩必须消失').toBe(0)
  expect((record.reopenedForEsc as DrawerState | undefined)?.drawerOpen, '遮罩关闭后再次点菜单必须能重新打开').toBe(true)
  expect(afterEscape?.drawerOpen, '按 Escape 后抽屉必须关闭').toBe(false)
  expect(afterEscape?.sidebarCount).toBe(0)
  expect(afterEscape?.backdropCount).toBe(0)
  expect(record.drawerLinkVisible, '抽屉内导航链接必须可点（/format）').toBe(true)
  expect(afterNav, '抽屉内点导航后必须有读回状态').toBeDefined()
  expect(afterNav?.drawerOpen, '抽屉里点导航后必须自动收起（不能留在页面上挡住内容）').toBe(false)
  expect(afterNav?.sidebarCount).toBe(0)
  expect(afterNav?.backdropCount).toBe(0)
  expect(afterNav?.url, '点抽屉里的「音频格式」必须路由到 /format').toBe('/format')
  expect(String(record.formatHeading ?? ''), '导航后主内容区必须真的渲染音频格式页').toContain('音频格式')
  expect((record.drawerReopenedForFooter as DrawerState | undefined)?.drawerOpen, '点完抽屉导航后必须能再次打开抽屉点 footer').toBe(true)
  const footerThemeBefore = record.footerThemeBefore as Record<string, unknown> | undefined
  const footerThemeAfter = record.footerThemeAfter as Record<string, unknown> | undefined
  const footerThemeRestored = record.footerThemeRestored as Record<string, unknown> | undefined
  expect(['light', 'dark']).toContain(footerThemeBefore?.theme)
  expect(footerThemeAfter?.theme, '移动抽屉 footer「切换深浅色」必须真的翻转主题').not.toBe(footerThemeBefore?.theme)
  expect(footerThemeAfter?.darkClass).toBe(footerThemeAfter?.theme === 'dark')
  expect(footerThemeAfter?.stored).toBe(footerThemeAfter?.mode)
  expect(footerThemeRestored?.theme, '再点一次 footer 主题按钮必须恢复初始解析主题').toBe(footerThemeBefore?.theme)
  const footerRefresh = record.footerRefresh as { status?: number | null; apiStatusCalls?: number[]; drawerStillOpen?: boolean | null } | undefined
  expect(footerRefresh?.status, '移动抽屉 footer「刷新」必须真的发出 GET /api/status 并 200').toBe(200)
  expect((footerRefresh?.apiStatusCalls ?? []).length).toBeGreaterThan(0)
  expect((footerRefresh?.apiStatusCalls ?? []).every((status) => status === 200)).toBe(true)
  expect(footerRefresh?.drawerStillOpen, '点 footer 刷新后抽屉应保持打开（不能莫名其妙收起）').toBe(true)
  const footerMenuItems = (record.footerMenuItems as string[] | undefined) ?? []
  expect(footerMenuItems.join(' | '), '移动抽屉 footer 用户菜单必须列出全部 7 项（含语言/修改密码）').toMatch(/跟随系统.*深色.*浅色.*简体中文.*English.*修改密码.*退出登录/)
  const mobileLocale = record.afterMobileLocaleEn as { after?: DrawerState; htmlLang?: string | null; stored?: string | null; navLabels?: string[]; userMenuAria?: string } | undefined
  expect(mobileLocale?.after?.drawerOpen, '移动抽屉菜单切 English 后抽屉应保持打开，让用户看到即时翻译').toBe(true)
  expect(mobileLocale?.htmlLang, '移动端切 English 后 <html lang> 必须为 en-US').toBe('en-US')
  expect(mobileLocale?.stored).toBe('en-US')
  expect((mobileLocale?.navLabels ?? []).length).toBe(NAV.length)
  expect((mobileLocale?.navLabels ?? [])[0], '移动端切 English 后抽屉导航首项应变为 Overview').toBe('Overview')
  expect(mobileLocale?.userMenuAria).toBe('User menu')
  const mobilePassword = record.afterMobilePasswordNav as { drawerOpen?: boolean | null; sidebarCount?: number; backdropCount?: number; path?: string; hash?: string; detailsOpen?: boolean | null; cardVisible?: boolean; inViewport?: boolean; cardText?: string } | undefined
  expect(record.mobilePwdItemVisible, 'English 用户菜单必须出现 Change password 可点项').toBe(true)
  expect(mobilePassword?.path, '移动端点「修改密码」必须路由到 /system').toBe('/system')
  expect(mobilePassword?.hash, '移动端改密必须落到 #system-password').toBe('#system-password')
  expect(mobilePassword?.drawerOpen, '点「修改密码」后移动抽屉必须自动收起').toBe(false)
  expect(mobilePassword?.sidebarCount).toBe(0)
  expect(mobilePassword?.detailsOpen, '移动端跳到改密 hash 后所在 details 必须自动展开').toBe(true)
  expect(mobilePassword?.cardVisible, '移动端 #system-password 改密卡片必须真的可见').toBe(true)
  expect(mobilePassword?.inViewport, '移动端改密卡片必须滚入 390×844 视口').toBe(true)
  expect(String(mobilePassword?.cardText ?? ''), '移动端可见改密卡片正文必须是英文 Change password 表单').toMatch(/Change password|current password|new password/i)
  expect(writes, '移动抽屉只读巡检（打开/遮罩/Esc/导航/footer 主题/刷新/语言/改密入口）全程不得发出写请求').toEqual([])
  expect(errors.pageErrors, 'pageerror 必须为 0').toEqual([])
  expect(errors.consoleErrors, 'console.error 必须为 0').toEqual([])
})

// ---------------------------------------------------------------------------
// 5. 总音量：滑杆一步写入 + CSRF 头 + 回读 + 还原
// ---------------------------------------------------------------------------
test('volume: 滑杆写入 → CSRF → 2xx → 回读一致 → 还原', async ({ browser }) => {
  const page = await newLoggedInPage(browser)
  const api = watchApi(page)
  const errors = watchErrors(page)
  await goto(page, '/volume')

  const before = (await (await page.request.get(BASE_URL + '/api/volume')).json()) as {
    available: boolean
    db: number | null
    muted: boolean | null
    reason: string | null
  }
  test.skip(before.available !== true, '设备未上报可用总音量（GET /api/volume available:false）——写路径不可达，如实跳过')

  const slider = page.locator('.volume-slider').first()
  await expect(slider).toBeVisible()
  const originalDb = before.db ?? 0
  // 选一个与当前值不同的目标值，且保持在范围内
  const targetDb = originalDb > -20 ? originalDb - 4 : originalDb + 4
  const min = Number(await slider.getAttribute('min') ?? '-60')
  const max = Number(await slider.getAttribute('max') ?? '0')
  const clamped = Math.min(Math.max(targetDb, min), max)

  api.length = 0
  // 直接操作滑杆并触发 change（页面在 @change 上一步提交，不需要先点别的）
  await slider.evaluate((element, value) => {
    const input = element as HTMLInputElement
    input.value = String(value)
    input.dispatchEvent(new Event('input', { bubbles: true }))
    input.dispatchEvent(new Event('change', { bubbles: true }))
  }, clamped)
  await page.waitForTimeout(1500)

  const put = api.find((entry) => entry.method === 'PUT' && entry.path === '/api/volume')
  const mode = put ? 'slider-change' : 'none'

  if (!put) {
    // 退回：改数值后点「应用」
    const apply = page.locator('.volume-page .actions button').first()
    if ((await apply.count()) > 0 && !(await apply.isDisabled())) {
      await apply.click()
      await page.waitForTimeout(1500)
    }
  }

  const writes = api.filter((entry) => WRITE_METHODS.has(entry.method) && entry.path === '/api/volume')
  const record: Record<string, unknown> = {
    before,
    targetDb: clamped,
    mode,
    writes: writes.map((entry) => ({
      method: entry.method,
      path: entry.path,
      status: entry.status,
      csrfPresent: entry.csrfHeader !== null,
      body: entry.body.slice(0, 300)
    })),
    errors
  }
  await shot(page, 'volume-after-write')

  expect(writes.length, '拉滑杆必须直接发出 PUT /api/volume（「主按钮一步到位」）').toBeGreaterThan(0)
  const write = writes[writes.length - 1] as ApiCall
  expect([403, 401], '写请求绝不能 403/401（缺 CSRF / 未认证）').not.toContain(write.status)
  expect(write.csrfHeader, '写请求必须带 X-KHAEN-CSRF（页面 client 自动附加）').toBeTruthy()
  expect(write.status, 'PUT /api/volume 必须 2xx').toBeGreaterThanOrEqual(200)
  expect(write.status).toBeLessThan(300)

  // 回读：daemon 真实值必须等于写入值
  await page.waitForTimeout(300)
  const after = (await (await page.request.get(BASE_URL + '/api/volume')).json()) as { db: number | null }
  record.readback = { expected: clamped, actual: after.db }
  const shown = (await page.locator('.level__value').first().innerText().catch(() => '')).trim()
  record.shown = shown
  expect(Math.abs((after.db ?? Number.NaN) - clamped), '回读 db 必须等于写入值（不能只看提示条）').toBeLessThanOrEqual(0.11)
  expect(shown.length, '页面必须显示回读电平值').toBeGreaterThan(0)

  // 还原
  api.length = 0
  await slider.evaluate((element, value) => {
    const input = element as HTMLInputElement
    input.value = String(value)
    input.dispatchEvent(new Event('input', { bubbles: true }))
    input.dispatchEvent(new Event('change', { bubbles: true }))
  }, originalDb)
  await page.waitForTimeout(1500)
  const restored = (await (await page.request.get(BASE_URL + '/api/volume')).json()) as { db: number | null }
  record.restored = { expected: originalDb, actual: restored.db }
  await shot(page, 'volume-restored')
  writeResult('volume-write', record)

  expect(Math.abs((restored.db ?? Number.NaN) - originalDb), '必须把音量还原成巡检前的值').toBeLessThanOrEqual(0.11)
  expect(errors.pageErrors, 'pageerror 必须为 0').toEqual([])
  expect(errors.consoleErrors, 'console.error 必须为 0').toEqual([])
})

// ---------------------------------------------------------------------------
// 6. 抽屉 / 菜单 / 对话框：点开必须真的有东西（不是「点了没反应」）
// ---------------------------------------------------------------------------
test('overlays: 预设 chip / 矩阵右键菜单 / 滤波编辑器 / 历史 / 重启确认词 / 缓冲面板', async ({ browser }) => {
  const page = await newLoggedInPage(browser)
  const api = watchApi(page)
  const errors = watchErrors(page)
  const record: Record<string, unknown> = {}

  // (a) /devices 预设 chip：点一个与当前不同的预设 → 出现草稿回执（不改角色、不提交）→ 放弃还原
  // T432：旧审计固定点 5.1.2（当前就是它 → presetChanges=0，没有回执），且用 .preset .summary 旧结构；
  // 改为先读当前高亮预设、点另一个预设、硬断言选中/摘要/放弃；同时记录是否发出写请求。
  await goto(page, '/devices')
  const presetChips = page.locator('.preset .k-chips .k-chip')
  const presetTexts = (await presetChips.allInnerTexts().catch(() => [] as string[])).map((text) => text.trim())
  const activePreset = page.locator('.preset .k-chips .k-chip.on').first()
  const beforePreset = (await activePreset.innerText().catch(() => '')).trim()
  const targetPresetText = presetTexts.find((text) => text.length > 0 && text !== beforePreset) ?? presetTexts[0] ?? ''
  const targetPreset = presetChips.filter({ hasText: targetPresetText }).first()
  const devicesSummary = page.locator('.devices-v2 .summary').first()
  let devicesRecord: Record<string, unknown> = {
    chipCount: await presetChips.count(),
    presetTexts,
    beforePreset
  }
  if (targetPresetText.length > 0 && (await targetPreset.count()) > 0) {
    const writesBefore = api.filter((entry) => WRITE_METHODS.has(entry.method)).length
    await targetPreset.click()
    await page.waitForTimeout(600)
    const summaryVisible = await devicesSummary.isVisible().catch(() => false)
    const summaryText = summaryVisible ? (await devicesSummary.innerText().catch(() => '')).replace(/\s+/g, ' ').trim() : ''
    const discardButton = devicesSummary.locator('button').filter({ hasText: /放弃|还原|Discard/i }).first()
    devicesRecord = {
      ...devicesRecord,
      clicked: targetPresetText,
      afterActive: (await page.locator('.preset .k-chips .k-chip.on').first().innerText().catch(() => '')).trim(),
      summaryVisible,
      summaryText,
      discardVisible: await discardButton.isVisible().catch(() => false),
      applyVisible: await devicesSummary.locator('button').filter({ hasText: '应用' }).first().isVisible().catch(() => false),
      writesAfterChip: api.filter((entry) => WRITE_METHODS.has(entry.method)).length - writesBefore
    }
    if (await discardButton.isVisible().catch(() => false)) {
      await discardButton.click()
      await page.waitForTimeout(500)
      devicesRecord = {
        ...devicesRecord,
        afterDiscardActive: (await page.locator('.preset .k-chips .k-chip.on').first().innerText().catch(() => '')).trim(),
        summaryVisibleAfterDiscard: await devicesSummary.isVisible().catch(() => false),
        writesAfterDiscard: api.filter((entry) => WRITE_METHODS.has(entry.method)).length - writesBefore
      }
    }
  }
  record.devices = devicesRecord
  await shot(page, 'overlay-devices-chip')

  // (b) /routing 矩阵格点右键 → 上下文菜单；再进「设置滤波器」子面板
  await goto(page, '/routing')
  const cell = page.locator('td.c').first()
  const cellCount = await page.locator('td.c').count()
  const cellBox = await cell.boundingBox()
  if (cellBox) {
    await page.mouse.click(cellBox.x + cellBox.width / 2, cellBox.y + cellBox.height / 2, { button: 'right' })
    await page.waitForTimeout(500)
  }
  const menuVisible = await page.locator('.ctxmenu').first().isVisible().catch(() => false)
  let filterEditorVisible = false
  let filterRowCount = 0
  if (menuVisible) {
    const filterButton = page.locator('.ctxmenu button').filter({ hasText: '设置滤波器' }).first()
    if (await filterButton.count()) {
      await filterButton.click()
      await page.waitForTimeout(400)
      filterEditorVisible = await page.locator('[data-testid="menu-filter-enabled"]').first().isVisible().catch(() => false)
      filterRowCount = await page.locator('.ctxmenu .filter-switch').count()
    }
    await shot(page, 'overlay-routing-contextmenu')
    await page.keyboard.press('Escape')
    await page.mouse.click(5, 5)
    await page.waitForTimeout(300)
  }
  record.routing = { cellCount, menuVisible, filterEditorVisible, filterRowCount }
  await shot(page, 'overlay-routing-after-close')

  // (c) /plan 空态（只读；全新临时栈没有已生效方案与历史版本，空态与禁用原因必须写明，不能是空白/死按钮）
  await goto(page, '/plan')
  const planWritesBefore = api.filter((entry) => WRITE_METHODS.has(entry.method)).length
  const planSection = page.locator('.app-content section.k-card').first()
  const historySection = page.locator('.app-content section.k-card').nth(1)
  const planNoPlan = planSection.locator('p.k-empty.solo').first()
  const historyEmpty = historySection.locator('p.empty').first()
  const downloadPlanBtn = page.locator('.app-content button').filter({ hasText: '下载方案文件' }).first()
  const uploadPlanBtn = page.locator('.app-content button').filter({ hasText: '上传方案' }).first()
  const openHistoryBtn = page.locator('.app-content button').filter({ hasText: '在新标签打开历史' }).first()
  record.plan = {
    noPlanVisible: await planNoPlan.isVisible().catch(() => false),
    noPlanText: (await planNoPlan.innerText().catch(() => '')).trim(),
    historyRows: await page.locator('table.history tbody tr').count(),
    historyEmptyVisible: await historyEmpty.isVisible().catch(() => false),
    historyEmptyText: (await historyEmpty.innerText().catch(() => '')).trim(),
    downloadDisabled: await downloadPlanBtn.isDisabled().catch(() => null),
    downloadTitle: (await downloadPlanBtn.getAttribute('title').catch(() => '')) ?? '',
    uploadDisabled: await uploadPlanBtn.isDisabled().catch(() => null),
    openHistoryDisabled: await openHistoryBtn.isDisabled().catch(() => null),
    writeCalls: api.filter((entry) => WRITE_METHODS.has(entry.method)).length - planWritesBefore
  }
  await shot(page, 'overlay-plan-history')

  // (d) /system 重启确认词：确认词错 → 必须报错且**不发** POST /api/system/restart
  await goto(page, '/system')
  const restartButton = page.locator('#system-restart button').first()
  let restart = { buttonVisible: await restartButton.isVisible().catch(() => false) } as Record<string, unknown>
  if (restart.buttonVisible === true) {
    await restartButton.click()
    await page.waitForTimeout(500)
    const dialog = page.locator('.restart-dialog').first()
    restart.dialogVisible = await dialog.isVisible().catch(() => false)
    const word = (await dialog.locator('.restart-card__word code').first().innerText().catch(() => '')).trim()
    restart.confirmWordShown = word
    const input = dialog.locator('input').first()
    await input.fill('this-is-not-the-word')
    api.length = 0
    const confirm = dialog.locator('button').filter({ hasText: '确认' }).first()
    if (await confirm.count()) {
      await confirm.click()
      await page.waitForTimeout(800)
    }
    restart.errorShown = (await dialog.locator('.restart-card__error').first().innerText().catch(() => '')).trim()
    restart.wroteRestart = api.some((entry) => entry.path === '/api/system/restart')
    await shot(page, 'overlay-restart-dialog')
    const cancel = dialog.locator('button').filter({ hasText: '取消' }).first()
    if (await cancel.count()) await cancel.click()
    await page.waitForTimeout(400)
  }
  record.restart = restart

  // (e) /aes67 缓冲设置折叠面板：展开必须有行或**明确原因**（不能是死按钮）
  await goto(page, '/aes67')
  const fold = page.locator('details[data-testid="buffer-settings"]')
  let aes67: Record<string, unknown> = { foldCount: await fold.count() }
  if ((await fold.count()) > 0) {
    await fold.locator('summary').first().click()
    await page.waitForTimeout(700)
    aes67 = {
      ...aes67,
      rowCount: await fold.locator('[data-testid="buffer-setting-row"]').count(),
      saveButtonVisible: await fold.locator('button').filter({ hasText: '保存缓冲设置' }).first().isVisible().catch(() => false),
      saveButtonDisabled: await fold.locator('button').filter({ hasText: '保存缓冲设置' }).first().isDisabled().catch(() => null),
      text: (await fold.innerText().catch(() => '')).replace(/\s+/g, ' ').slice(0, 300)
    }
  }
  aes67.noteVisible = await fold.locator('[data-testid="buffer-settings-note"]').first().isVisible().catch(() => false)
  aes67.noteText = (await fold.locator('[data-testid="buffer-settings-note"]').first().innerText().catch(() => '')).trim()
  aes67.bufferUnavailable = await page.evaluate(async () => {
    const response = await fetch('/api/aes67/input-buffers', { credentials: 'include' })
    const body = await response.json()
    return { available: body.available, rowsInDom: document.querySelectorAll('[data-testid="buffer-setting-row"]').length }
  })
  // T433：只改草稿验证「保存缓冲设置 / 保存并重启引擎」按钮的出现与消失（不点保存，零写请求）
  const bufferRows = fold.locator('[data-testid="buffer-setting-row"]')
  if ((await bufferRows.count()) > 0) {
    const firstRow = bufferRows.first()
    const bufferSaveBtn = fold.locator('[data-testid="buffer-save"]').first()
    const bufferSaveRestartBtn = fold.locator('.actions button').filter({ hasText: '保存并重启引擎' }).first()
    const dirtyBadge = fold.locator('.fold__badge').first()
    const activeMode = async (): Promise<string> =>
      (await firstRow.locator('.el-radio-button:has(input:checked)').first().innerText().catch(() => '')).trim()
    const modeBefore = await activeMode()
    const fixedRadio = firstRow.locator('.el-radio-button', { hasText: '固定' }).first()
    const adaptiveRadio = firstRow.locator('.el-radio-button', { hasText: '自适应' }).first()
    const bufferWritesBefore = api.filter((entry) => WRITE_METHODS.has(entry.method)).length
    const beforeDraft = {
      activeMode: modeBefore,
      saveVisible: await bufferSaveBtn.isVisible().catch(() => false),
      saveRestartVisible: await bufferSaveRestartBtn.isVisible().catch(() => false),
      dirtyBadgeVisible: await dirtyBadge.isVisible().catch(() => false)
    }
    let bufferDraft: Record<string, unknown> = { ...beforeDraft }
    if (modeBefore.includes('固定') || modeBefore.includes('自适应')) {
      const other = modeBefore.includes('固定') ? adaptiveRadio : fixedRadio
      const original = modeBefore.includes('固定') ? fixedRadio : adaptiveRadio
      await other.click()
      await page.waitForTimeout(400)
      bufferDraft = {
        ...bufferDraft,
        modeAfterClick: await activeMode(),
        saveVisibleAfterClick: await bufferSaveBtn.isVisible().catch(() => false),
        saveDisabledAfterClick: await bufferSaveBtn.isDisabled().catch(() => null),
        saveRestartVisibleAfterClick: await bufferSaveRestartBtn.isVisible().catch(() => false),
        dirtyBadgeVisibleAfterClick: await dirtyBadge.isVisible().catch(() => false),
        dirtyNoteCountAfterClick: await fold.locator('.dirty-note').count(),
        writeCallsAfterClick: api.filter((entry) => WRITE_METHODS.has(entry.method)).length - bufferWritesBefore
      }
      await original.click()
      await page.waitForTimeout(400)
      bufferDraft = {
        ...bufferDraft,
        modeAfterRestore: await activeMode(),
        saveVisibleAfterRestore: await bufferSaveBtn.isVisible().catch(() => false),
        saveRestartVisibleAfterRestore: await bufferSaveRestartBtn.isVisible().catch(() => false),
        dirtyBadgeVisibleAfterRestore: await dirtyBadge.isVisible().catch(() => false),
        writeCallsAfterRestore: api.filter((entry) => WRITE_METHODS.has(entry.method)).length - bufferWritesBefore
      }
    }
    aes67.bufferDraft = bufferDraft
  }
  record.aes67 = aes67
  await shot(page, 'overlay-aes67-buffers')

  // (f) /format 采样率/块大小 chip 只改草稿（不点「应用」，那是写操作）
  // T432：旧选择器 `.app-content button` + hasText '48000' 命中 0 个——页面按 zh-CN 显示 "48,000"（带千分位），
  // 不是页面没有 chip；改为按 .k-chip 文本规律识别（rate 为千分位数字，block 带 帧/frames），并硬断言选中/待应用/还原。
  await goto(page, '/format')
  const formatChips = page.locator('.app-content .pick .chips .k-chip')
  const formatChipTexts = (await formatChips.allInnerTexts().catch(() => [] as string[])).map((text) => text.replace(/\s+/g, ' ').trim())
  const rateChips = formatChips.filter({ hasText: /^\s*\d{1,3}([,，\s]?\d{3})+\s*$/ })
  const rateChipCount = await rateChips.count()
  const blockChipCount = formatChipTexts.filter((text) => /帧|frame/i.test(text)).length
  const rateChip = formatChips.filter({ hasText: /48[,，\s]?000/ }).first()
  const formatActions = page.locator('.app-content .k-row.actions button')
  const applyFormatBtn = formatActions.filter({ hasText: '应用（立即生效）' }).first()
  const revertFormatBtn = formatActions.filter({ hasText: '还原实际值' }).first()
  const pendingChip = page.locator('.pending-chip').first()
  const pendingBefore = await pendingChip.isVisible().catch(() => false)
  let format: Record<string, unknown> = {
    chipTexts: formatChipTexts,
    rateChipCount,
    blockChipCount,
    pendingBefore,
    applyDisabledBefore: await applyFormatBtn.isDisabled().catch(() => null),
    revertDisabledBefore: await revertFormatBtn.isDisabled().catch(() => null)
  }
  if (rateChipCount > 0) {
    const writesBefore = api.filter((entry) => WRITE_METHODS.has(entry.method)).length
    await rateChip.click()
    await page.waitForTimeout(400)
    const pendingVisible = await pendingChip.isVisible().catch(() => false)
    const pendingChipText = pendingVisible ? (await pendingChip.innerText().catch(() => '')).replace(/\s+/g, ' ').trim() : ''
    let pendingPanelText = ''
    if (pendingVisible) {
      await pendingChip.click()
      await page.waitForTimeout(250)
      pendingPanelText = (await page.locator('.pending-panel').innerText().catch(() => '')).replace(/\s+/g, ' ').trim().slice(0, 400)
      const closePending = page.locator('.pending-panel button').filter({ hasText: '×' }).first()
      if (await closePending.count()) await closePending.click().catch(() => undefined)
      await page.waitForTimeout(200)
    }
    format = {
      ...format,
      selectedRateOn: await rateChip.evaluate((element) => element.classList.contains('on')).catch(() => false),
      applyDisabledAfterSelect: await applyFormatBtn.isDisabled().catch(() => null),
      revertDisabledAfterSelect: await revertFormatBtn.isDisabled().catch(() => null),
      pendingVisible,
      pendingChipText,
      pendingPanelText,
      writeCallsAfterSelect: api.filter((entry) => WRITE_METHODS.has(entry.method)).length - writesBefore
    }
    if ((await revertFormatBtn.count()) > 0 && !(await revertFormatBtn.isDisabled())) {
      await revertFormatBtn.click()
      await page.waitForTimeout(400)
      format = {
        ...format,
        selectedRateOnAfterRevert: await rateChip.evaluate((element) => element.classList.contains('on')).catch(() => false),
        applyDisabledAfterRevert: await applyFormatBtn.isDisabled().catch(() => null),
        revertDisabledAfterRevert: await revertFormatBtn.isDisabled().catch(() => null),
        pendingVisibleAfterRevert: await pendingChip.isVisible().catch(() => false),
        writeCallsAfterRevert: api.filter((entry) => WRITE_METHODS.has(entry.method)).length - writesBefore
      }
    }
  }
  record.format = format
  await shot(page, 'overlay-format-chips')

  // (g) /system/logs 过滤下拉（GET /api/system/logs）
  // T433：切到 rt-host 必须真的重发日志请求；503（无 journalctl）必须把 daemon code 原文显示出来，200 时不能是空白。
  await goto(page, '/system/logs')
  const selects = page.locator('.app-content select')
  const logs: Record<string, unknown> = { selectCount: await selects.count() }
  if ((await selects.count()) > 0) {
    const optionValues = await selects.first().locator('option').evaluateAll((nodes) => nodes.map((node) => (node as HTMLOptionElement).value))
    logs.optionValues = optionValues.slice(0, 10)
    if (optionValues.length > 1) {
      api.length = 0
      await selects.first().selectOption(optionValues[1] as string)
      await page.waitForTimeout(900)
      logs.logsCalls = api.filter((entry) => entry.path === '/api/system/logs').map((entry) => entry.status)
      logs.alertText = (await page.locator('.logs-v2 [role="alert"]').allInnerTexts().catch(() => [] as string[])).join(' | ').replace(/\s+/g, ' ').trim()
      logs.alertVisible = await page.locator('.logs-v2 [role="alert"]').first().isVisible().catch(() => false)
      // T433：日志不可用走 role="status"（不是 alert）：503 时页面显示「日志不可用 — logs_unavailable · ...」
      logs.statusText = (await page.locator('.logs-v2 [role="status"]').allInnerTexts().catch(() => [] as string[])).join(' | ').replace(/\s+/g, ' ').trim()
      logs.statusVisible = await page.locator('.logs-v2 [role="status"]').first().isVisible().catch(() => false)
      logs.logLineCount = await page.locator('.logs-v2 .log-lines li').count()
      logs.pageText = (await page.locator('.logs-v2').innerText().catch(() => '')).replace(/\s+/g, ' ').trim().slice(0, 500)
    }
  }
  record.logs = logs
  await shot(page, 'overlay-logs-filter')

  writeResult('overlays', record)
  expect(errors.pageErrors, 'pageerror 必须为 0').toEqual([])
  expect(errors.consoleErrors, 'console.error 必须为 0').toEqual([])

  expect(record.routing, '路由矩阵必须先渲染出格点').toMatchObject({ cellCount: expect.any(Number) })
  expect((record.routing as { cellCount: number }).cellCount, '路由矩阵格点数为 0 = 页面没数据').toBeGreaterThan(0)
  expect((record.routing as { menuVisible: boolean }).menuVisible, '格点右键必须弹出上下文菜单（点了没反应就是这里）').toBe(true)
  // T436：点菜单里的「设置滤波器」后编辑器必须真的出现（不再只记录 filterEditorVisible / filterRowCount）。
  const routingOverlay = record.routing as { filterEditorVisible?: boolean; filterRowCount?: number }
  expect(routingOverlay.filterEditorVisible, '右键菜单点「设置滤波器」必须真的打开滤波编辑器（不能点了没反应）').toBe(true)
  expect(routingOverlay.filterRowCount ?? 0, '滤波编辑器必须渲染滤波开关行').toBeGreaterThan(0)
  expect(restart.dialogVisible, '「重启」对话框必须能打开').toBeTruthy()
  expect(restart.confirmWordShown, '对话框必须显示确认词').toBeTruthy()
  expect(restart.errorShown, '确认词错时必须显示 daemon 的确认词错误（不是静默）').toBeTruthy()
  expect(restart.wroteRestart, '确认词错时绝不能发出 POST /api/system/restart').toBe(false)

  // T432：/devices 预设 chip 必须真的进入草稿态（旧审计固定点当前已选中的 5.1.2，看不到草稿回执）
  const devicesChipRecord = record.devices as {
    chipCount: number
    clicked?: string
    afterActive?: string
    summaryVisible?: boolean
    summaryText?: string
    discardVisible?: boolean
    applyVisible?: boolean
    afterDiscardActive?: string
    summaryVisibleAfterDiscard?: boolean
    writesAfterChip?: number
    writesAfterDiscard?: number
  }
  expect(devicesChipRecord.chipCount, '/devices 预设 chip 必须 >= 5 个（2.0/5.1/5.1.2/5.1.4/7.1.4/9.1.6）').toBeGreaterThanOrEqual(5)
  expect(devicesChipRecord.summaryVisible, '点另一个布局预设后必须出现草稿摘要（改动数量 + 放弃/应用）').toBe(true)
  expect(devicesChipRecord.summaryText ?? '', '布局预设草稿摘要必须写明改动数量').toMatch(/\d/)
  expect(devicesChipRecord.afterActive, '点击的预设 chip 必须成为当前高亮').toBe(devicesChipRecord.clicked)
  expect(devicesChipRecord.discardVisible, '布局预设草稿必须提供「放弃」入口').toBe(true)
  expect(devicesChipRecord.applyVisible, '布局预设草稿必须提供「应用」入口').toBe(true)
  expect(devicesChipRecord.writesAfterChip, '点布局预设 chip 只改草稿，绝不能发出写请求').toBe(0)
  expect(devicesChipRecord.afterDiscardActive, '点「放弃」后必须回到改动前的高亮预设').toBe((record.devices as { beforePreset?: string }).beforePreset ?? '')
  expect(devicesChipRecord.summaryVisibleAfterDiscard, '点「放弃」后草稿摘要必须消失').toBe(false)
  expect(devicesChipRecord.writesAfterDiscard, '「放弃」只清草稿，绝不能发出写请求').toBe(0)

  // T432：/format 的采样率/块大小 chip 必须真的能选（旧审计选择器按无千分位的 48000 查，命中 0 个 = 审计盲区）
  const formatRecord = record.format as {
    rateChipCount: number
    blockChipCount: number
    pendingBefore: boolean
    applyDisabledBefore: boolean | null
    revertDisabledBefore: boolean | null
    pendingChipText?: string
    selectedRateOn?: boolean
    applyDisabledAfterSelect?: boolean | null
    revertDisabledAfterSelect?: boolean | null
    pendingVisible?: boolean
    pendingPanelText?: string
    writeCallsAfterSelect?: number
    selectedRateOnAfterRevert?: boolean
    applyDisabledAfterRevert?: boolean | null
    revertDisabledAfterRevert?: boolean | null
    pendingVisibleAfterRevert?: boolean
    writeCallsAfterRevert?: number
  }
  expect(formatRecord.rateChipCount, '/format 必须有 2 个采样率 chip（48,000 / 96,000，按千分位文本匹配）').toBe(2)
  expect(formatRecord.blockChipCount, '/format 必须有 2 个块大小 chip（64 / 128 帧）').toBe(2)
  expect(formatRecord.pendingBefore, '没有格式草稿时顶栏不应出现「未应用的改动」入口').toBe(false)
  expect(formatRecord.applyDisabledBefore, '没有格式草稿时「应用（立即生效）」必须禁用').toBe(true)
  expect(formatRecord.revertDisabledBefore, '没有格式草稿时「还原实际值」必须禁用').toBe(true)
  expect(formatRecord.selectedRateOn, '点 48,000 chip 后必须高亮（草稿选中态生效）').toBe(true)
  expect(formatRecord.applyDisabledAfterSelect, '选中采样率后「应用（立即生效）」必须可用（只改草稿、不点它）').toBe(false)
  expect(formatRecord.revertDisabledAfterSelect, '选中采样率后「还原实际值」必须可用').toBe(false)
  expect(formatRecord.pendingVisible, '改采样率草稿后顶栏必须出现「未应用的改动」入口').toBe(true)
  expect(String(formatRecord.pendingChipText ?? ''), '顶栏「未应用的改动」入口必须显示草稿数量 1').toMatch(/未应用的改动\s*1/)
  expect(formatRecord.pendingPanelText ?? '', '「未应用的改动」面板必须列出音频格式的 48,000 采样率草稿').toMatch(/48,?000/)
  expect(formatRecord.pendingPanelText ?? '', '「未应用的改动」面板必须标明是采样率/音频格式').toMatch(/采样率|sample rate|音频格式|Audio format/i)
  expect(formatRecord.writeCallsAfterSelect, '选采样率 chip 只改草稿，绝不能发出写请求').toBe(0)
  expect(formatRecord.selectedRateOnAfterRevert, '点「还原实际值」后 48,000 chip 必须不再高亮').toBe(false)
  expect(formatRecord.applyDisabledAfterRevert, '还原后「应用（立即生效）」必须重新禁用').toBe(true)
  expect(formatRecord.revertDisabledAfterRevert, '还原后「还原实际值」必须重新禁用').toBe(true)
  if (formatRecord.pendingBefore === false) {
    expect(formatRecord.pendingVisibleAfterRevert, '还原后顶栏「未应用的改动」入口必须消失').toBe(false)
  }
  expect(formatRecord.writeCallsAfterRevert, '还原实际值只清草稿，绝不能发出写请求').toBe(0)

  // T433：/plan 空态必须写明原因，禁用下载按钮要带 title；上传/打开历史是真可用按钮
  const planRecord = record.plan as {
    noPlanVisible: boolean
    noPlanText: string
    historyRows: number
    historyEmptyVisible: boolean
    historyEmptyText: string
    downloadDisabled: boolean | null
    downloadTitle: string
    uploadDisabled: boolean | null
    openHistoryDisabled: boolean | null
    writeCalls: number
  }
  expect(planRecord.noPlanVisible, '/plan 没有已生效方案时必须显示空态说明，不能白屏').toBe(true)
  expect(planRecord.noPlanText, '/plan 空态必须写明「还没有已生效方案」').toContain('还没有已生效方案')
  expect(planRecord.historyRows, '全新栈不应有历史版本行').toBe(0)
  expect(planRecord.historyEmptyVisible, '/plan 无历史版本时必须显示「没有历史版本」空态').toBe(true)
  expect(planRecord.historyEmptyText, '/plan 历史空态必须写明「没有历史版本」').toContain('没有历史版本')
  expect(planRecord.downloadDisabled, '/plan 没有可下载方案时「下载方案文件」必须禁用').toBe(true)
  expect(planRecord.downloadTitle, '/plan 禁用的「下载方案文件」必须带 title 说明原因').toBeTruthy()
  expect(planRecord.uploadDisabled, '/plan「上传方案…」必须可用').toBe(false)
  expect(planRecord.openHistoryDisabled, '/plan「在新标签打开历史」必须可用').toBe(false)
  expect(planRecord.writeCalls, '/plan 只读巡检不能发出写请求').toBe(0)

  // T433：/aes67 缓冲草稿按钮：无草稿时隐藏，切模式后出现且可点，切回后消失（不点保存、零写请求）
  const aes67Record = record.aes67 as {
    foldCount: number
    rowCount?: number
    saveButtonVisible?: boolean
    noteVisible?: boolean
    bufferUnavailable?: { available: boolean; rowsInDom: number }
    bufferDraft?: {
      activeMode?: string
      saveVisible?: boolean
      saveRestartVisible?: boolean
      dirtyBadgeVisible?: boolean
      modeAfterClick?: string
      saveVisibleAfterClick?: boolean
      saveDisabledAfterClick?: boolean | null
      saveRestartVisibleAfterClick?: boolean
      dirtyBadgeVisibleAfterClick?: boolean
      dirtyNoteCountAfterClick?: number
      writeCallsAfterClick?: number
      modeAfterRestore?: string
      saveVisibleAfterRestore?: boolean
      saveRestartVisibleAfterRestore?: boolean
      dirtyBadgeVisibleAfterRestore?: boolean
      writeCallsAfterRestore?: number
    }
  }
  expect(aes67Record.foldCount, '/aes67 必须有「缓冲设置」折叠面板').toBeGreaterThan(0)
  expect(aes67Record.noteVisible, '/aes67 缓冲设置展开后必须有说明').toBe(true)
  expect(aes67Record.bufferUnavailable?.available, 'process 目标下实时缓冲快照应为 available=false（审计按真实值走）').toBe(false)
  expect(aes67Record.bufferUnavailable?.rowsInDom, '不可用时也必须显示设置文件派生的两路缓冲行').toBe(2)
  const bufferDraft = aes67Record.bufferDraft ?? {}
  expect(bufferDraft.saveVisible, '没有缓冲草稿时「保存缓冲设置」按钮不应出现（与 T49 契约一致）').toBe(false)
  expect(bufferDraft.dirtyBadgeVisible, '没有缓冲草稿时不应出现「未保存」badge').toBe(false)
  expect(bufferDraft.modeAfterClick, '切换缓冲模式 radio 后活动模式必须变化').not.toBe(bufferDraft.activeMode)
  expect(bufferDraft.saveVisibleAfterClick, '有缓冲草稿后「保存缓冲设置」必须出现').toBe(true)
  expect(bufferDraft.saveDisabledAfterClick, '只切模式、延迟未越界时「保存缓冲设置」必须可用').toBe(false)
  expect(bufferDraft.saveRestartVisibleAfterClick, '有缓冲草稿后「保存并重启引擎」必须出现').toBe(true)
  expect(bufferDraft.dirtyBadgeVisibleAfterClick, '有缓冲草稿后折叠头必须显示「未保存」badge').toBe(true)
  expect(bufferDraft.dirtyNoteCountAfterClick ?? 0, '有缓冲草稿后该行必须标「有未保存的缓冲改动」').toBeGreaterThan(0)
  expect(bufferDraft.writeCallsAfterClick, '切换缓冲模式只改草稿，绝不能发出写请求').toBe(0)
  expect(bufferDraft.modeAfterRestore, '切回原模式后活动模式必须恢复').toBe(bufferDraft.activeMode)
  expect(bufferDraft.saveVisibleAfterRestore, '切回原模式后「保存缓冲设置」必须消失').toBe(false)
  expect(bufferDraft.saveRestartVisibleAfterRestore, '切回原模式后「保存并重启引擎」必须消失').toBe(false)
  expect(bufferDraft.dirtyBadgeVisibleAfterRestore, '切回原模式后「未保存」badge 必须消失').toBe(false)
  expect(bufferDraft.writeCallsAfterRestore, '切回原模式只清草稿，绝不能发出写请求').toBe(0)

  // T433：/logs 切到 rt-host 必须重发请求；503 时显示 daemon 的 code；200 时不能是空白
  const logsRecord = record.logs as {
    selectCount: number
    optionValues?: string[]
    logsCalls?: number[]
    alertText?: string
    alertVisible?: boolean
    statusText?: string
    statusVisible?: boolean
    logLineCount?: number
    pageText?: string
  }
  expect(logsRecord.selectCount, '/system/logs 必须有单位与行数两个下拉').toBeGreaterThanOrEqual(2)
  expect(logsRecord.optionValues, '/system/logs 单位下拉必须有 daemon / rt-host').toEqual(['daemon', 'rt-host'])
  expect(logsRecord.logsCalls?.length ?? 0, '切到 rt-host 必须重新请求 GET /api/system/logs').toBeGreaterThan(0)
  expect((logsRecord.logsCalls ?? []).every((status) => status === 200 || status === 503), '日志请求只允许 200 或环境的 503，不能出现 401/403/其它 5xx：' + JSON.stringify(logsRecord.logsCalls)).toBe(true)
  expect(logsRecord.pageText?.length ?? 0, '/system/logs 切换后页面必须有内容（不能空白）').toBeGreaterThan(20)
  if ((logsRecord.logsCalls ?? []).includes(503)) {
    expect(logsRecord.statusVisible, '日志请求 503 时页面必须显示不可用说明（不能静默成空态）').toBe(true)
    expect(logsRecord.statusText ?? '', '日志请求 503 时必须显示 daemon 原始 code（logs_unavailable）').toContain('logs_unavailable')
    expect(logsRecord.statusText ?? '', '日志请求 503 时必须保留 daemon 原始 message 中的原因').toMatch(/journal|logs are unavailable/i)
  } else {
    expect(logsRecord.alertVisible ?? false, '日志请求 200 时不应显示错误条').toBe(false)
    expect(logsRecord.statusVisible ?? false, '日志请求 200 时不应显示不可用说明').toBe(false)
  }
})

// ---------------------------------------------------------------------------
// 6b. 通道属性 / 设备角色 / 路由矩阵：只改草稿的交互（不提交，所以不碰设备行为）
// ---------------------------------------------------------------------------
test('drafts: 通道属性数值输入 + 设备角色下拉 + 矩阵格点点选 + 撤销（全程只改草稿，不提交）', async ({ browser }) => {
  const page = await newLoggedInPage(browser)
  const api = watchApi(page)
  const errors = watchErrors(page)
  const record: Record<string, unknown> = {}

  // (a) /attrs：改一个数值 → 草稿出现 → 撤销清掉（证明「输入-撤销-应用」链路是活的）
  await goto(page, '/attrs')
  const editInputs = page.locator('input.edit-input')
  const undoButton = page.locator('.attrs-panel .toolbar button').filter({ hasText: '撤销改动' }).first()
  const applyButton = page.locator('.attrs-panel .toolbar button').filter({ hasText: '应用' }).first()
  const attrs: Record<string, unknown> = {
    editInputs: await editInputs.count(),
    undoBefore: await undoButton.isDisabled().catch(() => null),
    applyBefore: await applyButton.isDisabled().catch(() => null)
  }
  const firstInput = editInputs.first()
  if ((await editInputs.count()) > 0 && !(await firstInput.isDisabled())) {
    const before = await firstInput.inputValue()
    await firstInput.click()
    await firstInput.fill(before === '' ? '-1.5' : String(Number(before) + 1))
    await page.waitForTimeout(400)
    attrs.undoAfterEdit = await undoButton.isDisabled().catch(() => null)
    attrs.applyAfterEdit = await applyButton.isDisabled().catch(() => null)
    await shot(page, 'drafts-attrs-dirty')
    if (!(await undoButton.isDisabled())) {
      await undoButton.click()
      await page.waitForTimeout(500)
    }
    attrs.undoAfterUndo = await undoButton.isDisabled().catch(() => null)
    attrs.valueRestored = (await firstInput.inputValue().catch(() => null)) === before
  }
  // 非法输入必须被拦住并写清楚（不静默跳过）
  if ((await editInputs.count()) > 0) {
    await firstInput.fill('not-a-number')
    await page.waitForTimeout(300)
    attrs.invalidNotice = (await page.locator('[data-testid="attrs-draft-invalid"]').first().innerText().catch(() => '')).trim()
    attrs.applyWhenInvalid = await applyButton.isDisabled().catch(() => null)
    await firstInput.fill('')
    await page.waitForTimeout(300)
    const undo2 = page.locator('.attrs-panel .toolbar button').filter({ hasText: '撤销改动' }).first()
    if (!(await undo2.isDisabled())) {
      await undo2.click()
      await page.waitForTimeout(400)
    }
  }
  // 逐喇叭测试：VM 未开 KHAEN_SPEAKER_TEST，按钮必须禁用并给出 daemon 原文原因
  // T436：这是 /attrs 唯一发声入口——能力门禁必须预先禁用「全部依次测」与每行「播放」，
  // 并把 daemon 原文原因显示出来；全程不点任何测试音按钮。
  const speakerCard = page.locator('.speaker-test').first()
  const speakerStatus = speakerCard.locator('[role="status"]').first()
  attrs.speakerTestCard = await speakerCard.count()
  attrs.speakerTestStatusVisible = await speakerStatus.isVisible().catch(() => false)
  attrs.speakerTestStatus = (await speakerStatus.innerText().catch(() => '')).replace(/\s+/g, ' ').trim()
  attrs.speakerTestAllDisabled = await speakerCard.locator('.tools button').first().isDisabled().catch(() => null)
  attrs.speakerTestRowButtons = await speakerCard.locator('.speaker-test__list button').count()
  attrs.speakerTestRowsDisabled = await speakerCard
    .locator('.speaker-test__list button')
    .evaluateAll((nodes) => nodes.length > 0 && nodes.every((node) => (node as HTMLButtonElement).disabled))
    .catch(() => null)
  attrs.speakerTestBlockedReason = (await page.locator('.app-content').first().innerText().catch(() => ''))
    .split('\n')
    .filter((line) => /后端未接入喇叭测试|speaker test/i.test(line))
    .slice(0, 2)
  record.attrs = attrs
  await shot(page, 'drafts-attrs-after-undo')

  // (b) /devices：角色是原生 select.role-select；改一个角色 = 只改草稿，然后「放弃」
  await goto(page, '/devices')
  const roleSelects = page.locator('select.role-select')
  const devices: Record<string, unknown> = { roleSelects: await roleSelects.count() }
  const firstRole = roleSelects.first()
  if ((await roleSelects.count()) > 0) {
    const options = await firstRole.locator('option').evaluateAll((nodes) => nodes.map((node) => (node as HTMLOptionElement).value))
    devices.roleOptions = options.slice(0, 12)
    const current = await firstRole.inputValue()
    const next = options.find((option) => option !== current)
    devices.discardBefore = await page.locator('button').filter({ hasText: '放弃' }).first().isVisible().catch(() => false)
    if (next !== undefined) {
      await firstRole.selectOption(next)
      await page.waitForTimeout(600)
      devices.changeSummary = (await page.locator('.summary').first().innerText().catch(() => '')).replace(/\s+/g, ' ').trim()
      devices.discardVisible = await page.locator('button').filter({ hasText: '放弃' }).first().isVisible().catch(() => false)
      devices.applyVisible = await page.locator('button').filter({ hasText: '应用并重启生效' }).first().isVisible().catch(() => false)
      await shot(page, 'drafts-devices-role-changed')
      const discard = page.locator('button').filter({ hasText: '放弃' }).first()
      if (await discard.count()) {
        await discard.click()
        await page.waitForTimeout(600)
      }
      devices.roleRestored = (await firstRole.inputValue()) === current
      devices.discardAfter = await page.locator('button').filter({ hasText: '放弃' }).first().isVisible().catch(() => false)
    }
  }
  record.devices = devices

  // (c) /routing：点一个格点 → 草稿 → 「还原实际」清掉（不点「应用」）
  await goto(page, '/routing')
  const cells = page.locator('td.c')
  const toolbarApply = page.locator('.toolbar button').filter({ hasText: '应用' }).first()
  const toolbarRevert = page.locator('.toolbar button').filter({ hasText: '还原实际' }).first()
  const routing: Record<string, unknown> = {
    cells: await cells.count(),
    applyBefore: await toolbarApply.isDisabled().catch(() => null),
    revertBefore: await toolbarRevert.isDisabled().catch(() => null)
  }
  // 格点 = 打开本格设置面板（桌面与触屏同一入口；普通点击不改草稿）
  const connectedCells = page.locator('td.c:has(b)')
  routing.connectedCells = await connectedCells.count()
  routing.crosspointCount = (await page.evaluate(() => document.querySelectorAll('td.c b').length))
  if ((await cells.count()) > 0) {
    await cells.first().click()
    await page.waitForTimeout(600)
    routing.sheetOpened = await page.locator('.k-sheet').first().isVisible().catch(() => false)
    routing.sheetText = (await page.locator('.k-sheet').first().innerText().catch(() => '')).replace(/\s+/g, ' ').slice(0, 500)
    // 桌面点格子打开的是 RoutingView 内的「本格」面板（增益/滤波/连接开关/应用本格）；
    // 手机上同一入口是 ConnectionEditSheet / ConnectionPickerSheet。
    routing.sheetHasGain = await page.locator('[data-testid="sheet-gain-number"], [data-testid="edit-gain-range"]').count()
    routing.sheetHasFilter = await page.locator('.k-sheet [data-testid="sheet-filter-enabled"]').count()
    routing.sheetHasApply = await page.locator('[data-testid="sheet-apply"]').count()
    await shot(page, 'drafts-routing-cell-sheet')
    if (routing.sheetOpened === true) {
      await page.locator('.k-sheet__close').first().click().catch(() => undefined)
      await page.waitForTimeout(500)
      routing.sheetClosed = !(await page.locator('.k-sheet').first().isVisible().catch(() => true))
    }
    // 无草稿时工具条「应用」「还原实际」必须禁用（有接线也不许凭空可点）。
    // 草稿路径由下面右键滤波编辑器真正走一遍：旧注释写「本 VM /api/routing 0 条接线、无法造草稿」
    // 是 2026-12-14 旧 VM 的状态；现在本地临时栈实测有 4 条接线，必须把这条路径跑起来（T431）。
    routing.applyWithNoDraft = await toolbarApply.isDisabled().catch(() => null)
    routing.revertWithNoDraft = await toolbarRevert.isDisabled().catch(() => null)
  }
  // 草稿路径：右键 → 「设置滤波器」→ 切一次开关（需要时填 80 Hz）→ 保存 = 只进草稿 → 工具条「还原实际」清掉。
  // 不点「应用」、不点工具栏预设（预设是 POST /api/routing:preset 立即写）；全程应保持 writes=[]。
  const cell = cells.first()
  const box = await cell.boundingBox().catch(() => null)
  if (box) {
    await page.mouse.click(box.x + box.width / 2, box.y + box.height / 2, { button: 'right' })
    await page.waitForTimeout(500)
    const filterButton = page.locator('.ctxmenu button').filter({ hasText: '设置滤波器' }).first()
    if (await filterButton.count()) {
      await filterButton.click()
      await page.waitForTimeout(500)
      routing.filterSwitchRows = await page.locator('.ctxmenu .filter-switch').count()
      const toggle = page.locator('[data-testid="menu-filter-enabled"]').first()
      if (await toggle.count()) {
        await toggle.click()
        await page.waitForTimeout(300)
        routing.filterToggled = true
        const enabledNow = await toggle.isChecked().catch(() => false)
        if (enabledNow) {
          const hzInput = page.locator('.ctxmenu .row input[type="number"]').first()
          if (await hzInput.count()) {
            await hzInput.fill('80')
            await page.waitForTimeout(150)
          }
        }
        await shot(page, 'drafts-routing-filter')
        const saveFilter = page.locator('.ctxmenu .actions button.primary').first()
        if ((await saveFilter.count()) > 0) {
          await saveFilter.click()
          await page.waitForTimeout(600)
          routing.draftCreated = !(await toolbarApply.isDisabled().catch(() => true))
          routing.applyWithDraft = await toolbarApply.isDisabled().catch(() => null)
          routing.revertWithDraft = await toolbarRevert.isDisabled().catch(() => null)
          routing.draftCountText = (await page.locator('.footer .k-muted').first().innerText().catch(() => '')).replace(/\s+/g, ' ').trim()
          routing.changeRows = await page.locator('.change-list tbody tr').count().catch(() => null)
          await shot(page, 'drafts-routing-after-filter-save')
          if (routing.draftCreated === true) {
            await toolbarRevert.click()
            await page.waitForTimeout(600)
            routing.applyAfterRevert = await toolbarApply.isDisabled().catch(() => null)
            routing.revertAfterRevert = await toolbarRevert.isDisabled().catch(() => null)
            routing.reverted = (await toolbarApply.isDisabled().catch(() => false)) && (await toolbarRevert.isDisabled().catch(() => false))
            await shot(page, 'drafts-routing-after-revert')
          }
        }
      }
      // 如果编辑器没保存（无接线/无保存按钮的旧环境），仍然把菜单关掉，避免残留遮挡。
      if ((await page.locator('.ctxmenu').count()) > 0) {
        await page.keyboard.press('Escape')
        await page.mouse.click(3, 3)
        await page.waitForTimeout(300)
      }
    }
  }
  record.routing = routing

  const writes = api.filter((entry) => WRITE_METHODS.has(entry.method))
  record.writes = writes.map((entry) => ({ method: entry.method, path: entry.path, status: entry.status }))
  writeResult('drafts', record)

  expect(errors.pageErrors, 'pageerror 必须为 0').toEqual([])
  expect(errors.consoleErrors, 'console.error 必须为 0').toEqual([])
  expect(attrs.editInputs, '/attrs 必须有可编辑的数值输入（delay/level）').toBeGreaterThan(0)
  expect(attrs.undoBefore, '「撤销改动」在无草稿时必须禁用').toBe(true)
  expect(attrs.undoAfterEdit, '改了一个数值后「撤销改动」必须可用（否则就是「点了没反应」）').toBe(false)
  expect(attrs.undoAfterUndo, '点「撤销改动」后必须回到无草稿态').toBe(true)
  expect(attrs.valueRestored, '点「撤销改动」后输入框必须真的恢复原值（只清草稿计数、不恢复输入框 = 假撤销）').toBe(true)
  expect(attrs.invalidNotice, '非法数值必须给出可见提示（不静默）').toBeTruthy()
  expect(attrs.applyWhenInvalid, '非法数值时「应用」必须被禁用').toBe(true)
  expect(attrs.applyBefore, '没有属性草稿时「应用」必须禁用').toBe(true)
  expect(attrs.applyAfterEdit, '改了有效数值后「应用」必须可用（不能改完还按不了）').toBe(false)
  expect(attrs.speakerTestCard, '/attrs 必须有逐喇叭测试卡（唯一发声入口）').toBe(1)
  expect(attrs.speakerTestStatusVisible, 'KHAEN_SPEAKER_TEST=off 时必须显示逐喇叭测试不可用说明').toBe(true)
  expect(String(attrs.speakerTestStatus ?? ''), '逐喇叭测试不可用原因必须显示 daemon 原文，不能是占位').toContain('后端未接入喇叭测试')
  expect(String(attrs.speakerTestStatus ?? ''), '逐喇叭测试不可用原因必须带具体配置原因（KHAEN_SPEAKER_TEST=off）').toMatch(/KHAEN_SPEAKER_TEST=off|disabled by configuration/)
  expect(String(attrs.speakerTestStatus ?? ''), '逐喇叭测试不可用原因不能退化成「后台没有给出原因」').not.toContain('后台没有给出原因')
  expect(attrs.speakerTestAllDisabled, '逐喇叭测试不可用时「全部依次测」必须预先禁用').toBe(true)
  expect(Number(attrs.speakerTestRowButtons ?? 0), '逐喇叭测试必须为每个可测试行渲染播放按钮').toBeGreaterThan(0)
  expect(attrs.speakerTestRowsDisabled, '逐喇叭测试不可用时每行「播放」按钮必须全部预先禁用').toBe(true)
  expect(devices.roleSelects, '/devices 每个通道必须有一个角色下拉').toBeGreaterThan(0)
  expect(devices.discardBefore, '角色无草稿时不应出现「放弃」入口').toBe(false)
  expect(String(devices.changeSummary ?? ''), '改了角色后草稿摘要必须写明 1 项改动与「放弃/应用并重启生效」').toMatch(/1 项改动.*放弃.*应用并重启生效/)
  expect(devices.applyVisible, '改了角色后必须出现「应用并重启生效」入口').toBe(true)
  expect(devices.discardVisible, '改了角色后必须出现「放弃」入口（草稿可见）').toBe(true)
  expect(devices.roleRestored, '「放弃」后角色必须回到原值').toBe(true)
  expect(devices.discardAfter, '「放弃」后草稿入口必须消失').toBe(false)
  expect(routing.sheetOpened, '点一个已接线的格子必须打开设置面板（点了没反应就是这里）').toBe(true)
  expect(routing.sheetClosed, '设置面板的关闭按钮必须能关掉它').toBe(true)
  expect(routing.sheetHasGain, '点格子必须打开带增益输入的面板（点了没反应就是这里）').toBeGreaterThan(0)
  expect(routing.sheetHasFilter, '点格子打开的面板必须有滤波开关').toBeGreaterThan(0)
  expect(routing.sheetHasApply, '点格子打开的面板必须有「应用本格」按钮').toBeGreaterThan(0)
  expect(routing.applyWithNoDraft, '没有草稿时「应用」必须禁用').toBe(true)
  expect(routing.revertWithNoDraft, '没有草稿时「还原实际」必须禁用').toBe(true)
  expect(routing.crosspointCount, '本地审计栈应读到真实接线格（当前 fixture 4 条；为 0 时草稿路径会假 NOT_RUN）').toBeGreaterThan(0)
  expect(routing.draftCreated, '右键滤波编辑器保存后「应用」必须变为可用（矩阵草稿路径没跑起来）').toBe(true)
  expect(routing.applyWithDraft, '有草稿时「应用」必须可用').toBe(false)
  expect(routing.revertWithDraft, '有草稿时「还原实际」必须可用').toBe(false)
  expect(String(routing.draftCountText ?? ''), '草稿计数必须显示为 1').toContain('1')
  expect(routing.reverted, '点「还原实际」后必须回到无草稿态（应用/还原都禁用）').toBe(true)
  expect(routing.filterSwitchRows, '右键「设置滤波器」必须打开带滤波开关的编辑器').toBeGreaterThan(0)
  expect(routing.filterToggled, '滤波编辑器开关必须真的能切换').toBe(true)
  expect(Number(routing.changeRows ?? 0), '滤波草稿必须出现在改动清单中（不能只变按钮不列改动）').toBeGreaterThan(0)
  expect(record.writes, '这一组用例全程不得发出任何写请求').toEqual([])
})

// ---------------------------------------------------------------------------
// 7. 校准四步：步骤导航 / 对比重读 / 测量（fake 后端，允许）
// ---------------------------------------------------------------------------
test('calibration: 四步导航 + 目标曲线保存/新版本 + 求解 job + 测量 job + 对比重读（仅本地临时栈）', async ({ browser }) => {
  // T448 起该用例继续追加「最大提升本地错误重置」交互与截图；原 180 s 余量不足，放宽到 420 s（Windows 本地修复后实测 4.3 m，CI 约 1.1–1.3 m）。
  test.setTimeout(420_000)
  const page = await newLoggedInPage(browser)
  const api = watchApi(page)
  const errors = watchErrors(page)
  await goto(page, '/calibration')

  const record: Record<string, unknown> = {}
  const stepButtons = page.locator('.c3-step')
  record.stepCount = await stepButtons.count()
  const steps: Array<Record<string, unknown>> = []
  for (let step = 1; step <= 4; step += 1) {
    const button = page.locator('.c3-step[data-step="' + step + '"]').first()
    if ((await button.count()) === 0) {
      steps.push({ step, missing: true })
      continue
    }
    await button.click()
    await page.waitForTimeout(900)
    const panelText = (await page.locator('.app-content').first().innerText().catch(() => '')).replace(/\s+/g, ' ')
    steps.push({ step, textLength: panelText.length, snippet: panelText.slice(0, 160) })
    await shot(page, 'calib-step' + step)
  }
  record.steps = steps

  // T437：第 2 步目标曲线 —— 不再只点导航。真实 daemon + 真浏览器下走：
  // 键盘改圆点 → 超上限被 daemon 原样拒绝（E_TARGET_CURVE_INVALID，不静默降级）→ 重置平直 →
  // 保存（POST 201）→ 独立 GET 回读 points/name/id 一致 → 再编辑保存新版本（PUT 200 新 id，旧 id 写 superseded_by）→
  // 新建曲线清草稿 → 「读取」当前版本回读。只写本地临时栈的 project=default 目标曲线，不发声。
  const curve: Record<string, unknown> = {}
  let targetCurveOldId = ''
  let targetCurveV2Id = ''
  const step2Button = page.locator('.c3-step[data-step="2"]').first()
  if ((await step2Button.count()) > 0) {
    await step2Button.click()
    await page.waitForSelector('.c3-board', { timeout: 15_000 })
    await page.waitForTimeout(600)
    const handles = page.locator('.c3-board__handle')
    const saveCurveBtn = page.locator('.c3-save').first()
    const resetBtn = page.locator('.c3-reset').first()
    const deleteBtn = page.locator('.c3-delete').first()
    const groupSelect = page.locator('.c3-group').first()
    const readout = page.locator('[data-testid="curve-readout"]').first()
    curve.handleCount = await handles.count()
    curve.group = await groupSelect.inputValue().catch(() => '')
    curve.saveLabelBefore = (await saveCurveBtn.innerText().catch(() => '')).trim()
    const firstHandle = handles.first()
    await firstHandle.focus()
    await page.waitForTimeout(150)
    curve.readoutBefore = (await readout.innerText().catch(() => '')).trim()
    curve.handleBefore = Number(await firstHandle.getAttribute('aria-valuenow'))
    await firstHandle.press('ArrowUp')
    await page.waitForTimeout(200)
    curve.handleAfterArrowUp = Number(await firstHandle.getAttribute('aria-valuenow'))
    curve.readoutAfterArrowUp = (await readout.innerText().catch(() => '')).trim()
    // 把 20 Hz 点抬到 +12.5 dB（超过默认 max_boost_db=6）：必须被后端拒绝，页面原样显示 code/reason。
    for (let press = 0; press < 6; press += 1) await firstHandle.press('PageUp')
    await page.waitForTimeout(150)
    await page.locator('.c3-name').first().fill('T437 invalid over boost')
    api.length = 0
    const badReqP = page.waitForRequest((request) => request.method() === 'POST' && new URL(request.url()).pathname === '/api/calibration/target-curves', { timeout: 15_000 }).catch(() => null)
    const badRespP = page.waitForResponse((response) => response.request().method() === 'POST' && new URL(response.url()).pathname === '/api/calibration/target-curves', { timeout: 15_000 }).catch(() => null)
    await saveCurveBtn.click()
    const badReq = await badReqP
    const badResp = await badRespP
    const badHeaders = badReq ? await badReq.allHeaders().catch(() => ({} as Record<string, string>)) : ({} as Record<string, string>)
    let badBody: Record<string, unknown> | null = null
    try { badBody = badResp ? ((await badResp.json()) as Record<string, unknown>) : null } catch { badBody = null }
    await page.locator('.c3-reject').first().waitFor({ state: 'visible', timeout: 8000 }).catch(() => undefined)
    await page.waitForTimeout(300)
    const badError = (badBody?.error ?? null) as Record<string, unknown> | null
    curve.invalid = {
      requestBody: badReq?.postData() ?? '',
      postStatus: badResp?.status() ?? null,
      csrf: Boolean((badHeaders as Record<string, string>)['x-khaen-csrf']),
      responseCode: badError?.code ?? null,
      rejectVisible: await page.locator('.c3-reject').first().isVisible().catch(() => false),
      rejectText: (await page.locator('.c3-reject').first().innerText().catch(() => '')).replace(/\s+/g, ' ').trim().slice(0, 600),
      rowsAfterReject: await page.locator('.c3-curve-table tbody tr').count(),
      writesAfterReject: api.filter((entry) => WRITE_METHODS.has(entry.method)).map((entry) => ({ method: entry.method, path: entry.path, status: entry.status, csrf: entry.csrfHeader !== null }))
    }
    // 重置为平直：所有点归零，上一次拒绝提示清掉。
    await resetBtn.click()
    await page.waitForTimeout(350)
    curve.resetValues = await handles.evaluateAll((nodes) => nodes.map((node) => Number(node.getAttribute('aria-valuenow'))))
    curve.rejectVisibleAfterReset = await page.locator('.c3-reject').first().isVisible().catch(() => false)
    curve.deleteDisabledWhenNoSelection = await deleteBtn.isDisabled().catch(() => null)
    // 用户手画：中间点 +1.0 dB（两次 ArrowUp），命名后保存。
    const midHandle = handles.nth(5)
    await midHandle.focus()
    await midHandle.press('ArrowUp')
    await midHandle.press('ArrowUp')
    await page.waitForTimeout(200)
    await page.locator('.c3-name').first().fill('T437 audit target')
    await page.locator('.c3-note').first().fill('T437 real-daemon audit: user-drawn target curve')
    const createReqP = page.waitForRequest((request) => request.method() === 'POST' && new URL(request.url()).pathname === '/api/calibration/target-curves', { timeout: 15_000 }).catch(() => null)
    const createRespP = page.waitForResponse((response) => response.request().method() === 'POST' && new URL(response.url()).pathname === '/api/calibration/target-curves', { timeout: 15_000 }).catch(() => null)
    await saveCurveBtn.click()
    const createReq = await createReqP
    const createResp = await createRespP
    const createHeaders = createReq ? await createReq.allHeaders().catch(() => ({} as Record<string, string>)) : ({} as Record<string, string>)
    let createBody: Record<string, unknown> = {}
    try { createBody = createResp ? ((await createResp.json()) as Record<string, unknown>) : {} } catch { createBody = {} }
    await page.locator('.c3-readback').first().waitFor({ state: 'visible', timeout: 15_000 }).catch(() => undefined)
    await expect.poll(async () => page.locator('.c3-curve-table tbody tr').count(), { timeout: 10_000 }).toBe(1)
    await page.waitForTimeout(300)
    let createReqJson: Record<string, unknown> = {}
    try { createReqJson = JSON.parse(createReq?.postData() ?? '{}') as Record<string, unknown> } catch { createReqJson = {} }
    const createdId = String(createBody.id ?? '')
    targetCurveOldId = createdId
    const readbackOne = createdId.length > 0
      ? await page.evaluate(async (id) => {
          const res = await fetch('/api/calibration/target-curves/' + encodeURIComponent(id) + '?project=default', { credentials: 'include' })
          let body: Record<string, unknown> | null = null
          try { body = (await res.json()) as Record<string, unknown> } catch { body = null }
          return { status: res.status, body }
        }, createdId)
      : null
    const createPoints = Array.isArray(createReqJson.points) ? (createReqJson.points as unknown[]) : []
    const readbackPoints = Array.isArray(readbackOne?.body?.points) ? (readbackOne?.body?.points as unknown[]) : []
    const normalizedPoints = (points: unknown[]): Array<{ hz: number; db: number }> =>
      points.map((point) => {
        const entry = point as { hz?: unknown; db?: unknown }
        return { hz: Number(entry.hz), db: Number(entry.db) }
      })
    curve.created = {
      requestBody: createReq?.postData() ?? '',
      request: {
        group: createReqJson.group ?? null,
        project: createReqJson.project ?? null,
        name: createReqJson.name ?? null,
        note: createReqJson.note ?? null,
        max_boost_db: createReqJson.max_boost_db ?? null,
        points: createPoints.length,
        nonZeroPoints: createPoints.filter((point) => Number((point as { db?: unknown }).db) !== 0)
      },
      postStatus: createResp?.status() ?? null,
      csrf: Boolean((createHeaders as Record<string, string>)['x-khaen-csrf']),
      response: {
        id: createdId,
        group: createBody.group ?? null,
        name: createBody.name ?? null,
        point_count: createBody.point_count ?? null,
        max_boost_db: createBody.max_boost_db ?? null,
        superseded_by: createBody.superseded_by ?? null,
        superseded_from: createBody.superseded_from ?? null,
        points_sha256: createBody.points_sha256 ?? null
      },
      tableRows: await page.locator('.c3-curve-table tbody tr').count(),
      tableTexts: (await page.locator('.c3-curve-table tbody tr').allInnerTexts().catch(() => [] as string[])).map((text) => text.replace(/\s+/g, ' ').trim()),
      readbackText: (await page.locator('.c3-readback').first().innerText().catch(() => '')).replace(/\s+/g, ' ').trim().slice(0, 400),
      saveLabelAfterCreate: (await saveCurveBtn.innerText().catch(() => '')).trim(),
      readback: {
        status: readbackOne?.status ?? null,
        idMatches: readbackOne?.body?.id === createdId,
        name: readbackOne?.body?.name ?? null,
        nameMatches: readbackOne?.body?.name === createReqJson.name,
        pointCount: readbackPoints.length,
        pointsMatchRequest: JSON.stringify(normalizedPoints(readbackPoints)) === JSON.stringify(normalizedPoints(createPoints)),
        normalizeBy: 'hz+db numeric values (daemon serializes object keys alphabetically: db before hz)',
        supersededBy: readbackOne?.body?.superseded_by ?? null,
        points_sha256: readbackOne?.body?.points_sha256 ?? null
      }
    }
    await shot(page, 'calib-step2-curve-saved')
    // 再改一个点 + 改名字 → 保存必须走 PUT 生成新版本（新 id，旧条目 superseded_by=新 id）。
    await midHandle.focus()
    await midHandle.press('PageUp')
    await page.waitForTimeout(150)
    await page.locator('.c3-name').first().fill('T437 audit target v2')
    api.length = 0
    const v2ReqP = page.waitForRequest((request) => request.method() === 'PUT' && new URL(request.url()).pathname === '/api/calibration/target-curves/' + createdId, { timeout: 15_000 }).catch(() => null)
    const v2RespP = page.waitForResponse((response) => response.request().method() === 'PUT' && new URL(response.url()).pathname === '/api/calibration/target-curves/' + createdId, { timeout: 15_000 }).catch(() => null)
    await saveCurveBtn.click()
    const v2Req = await v2ReqP
    const v2Resp = await v2RespP
    const v2Headers = v2Req ? await v2Req.allHeaders().catch(() => ({} as Record<string, string>)) : ({} as Record<string, string>)
    let v2Body: Record<string, unknown> = {}
    try { v2Body = v2Resp ? ((await v2Resp.json()) as Record<string, unknown>) : {} } catch { v2Body = {} }
    const v2Id = String(v2Body.id ?? '')
    targetCurveV2Id = v2Id
    await expect.poll(async () => (await page.locator('.c3-readback').first().innerText().catch(() => '')).includes(v2Id), { timeout: 10_000 }).toBe(true)
    await expect.poll(async () => page.locator('.c3-curve-table tbody tr').count(), { timeout: 10_000 }).toBe(1)
    await page.waitForTimeout(300)
    const oldReadback = createdId.length > 0
      ? await page.evaluate(async (id) => {
          const res = await fetch('/api/calibration/target-curves/' + encodeURIComponent(id) + '?project=default', { credentials: 'include' })
          let body: Record<string, unknown> | null = null
          try { body = (await res.json()) as Record<string, unknown> } catch { body = null }
          return { status: res.status, body }
        }, createdId)
      : null
    const newReadback = v2Id.length > 0
      ? await page.evaluate(async (id) => {
          const res = await fetch('/api/calibration/target-curves/' + encodeURIComponent(id) + '?project=default', { credentials: 'include' })
          let body: Record<string, unknown> | null = null
          try { body = (await res.json()) as Record<string, unknown> } catch { body = null }
          return { status: res.status, body }
        }, v2Id)
      : null
    const lists = await page.evaluate(async () => {
      const read = async (url: string): Promise<Record<string, unknown>> => {
        const res = await fetch(url, { credentials: 'include' })
        let body: Record<string, unknown> | null = null
        try { body = (await res.json()) as Record<string, unknown> } catch { body = null }
        return { status: res.status, body }
      }
      return {
        defaultList: await read('/api/calibration/target-curves?project=default'),
        allList: await read('/api/calibration/target-curves?project=default&include_superseded=true')
      }
    })
    const listIds = (resp: unknown): string[] => {
      const body = (resp as { body?: { curves?: Array<{ id?: string }> } } | null)?.body
      return (body?.curves ?? []).map((entry) => String(entry.id ?? ''))
    }
    let v2ReqJson: Record<string, unknown> = {}
    try { v2ReqJson = JSON.parse(v2Req?.postData() ?? '{}') as Record<string, unknown> } catch { v2ReqJson = {} }
    curve.newVersion = {
      requestBody: v2Req?.postData() ?? '',
      requestName: v2ReqJson.name ?? null,
      requestPoints: Array.isArray(v2ReqJson.points) ? (v2ReqJson.points as unknown[]).length : 0,
      putStatus: v2Resp?.status() ?? null,
      csrf: Boolean((v2Headers as Record<string, string>)['x-khaen-csrf']),
      response: {
        id: v2Id,
        name: v2Body.name ?? null,
        superseded_by: v2Body.superseded_by ?? null,
        superseded_from: v2Body.superseded_from ?? null,
        points_sha256: v2Body.points_sha256 ?? null
      },
      tableRows: await page.locator('.c3-curve-table tbody tr').count(),
      tableTexts: (await page.locator('.c3-curve-table tbody tr').allInnerTexts().catch(() => [] as string[])).map((text) => text.replace(/\s+/g, ' ').trim()),
      readbackHasNewId: (await page.locator('.c3-readback').first().innerText().catch(() => '')).includes(v2Id),
      saveLabelAfterNewVersion: (await saveCurveBtn.innerText().catch(() => '')).trim(),
      oldReadback: { status: oldReadback?.status ?? null, supersededBy: oldReadback?.body?.superseded_by ?? null },
      newReadback: { status: newReadback?.status ?? null, supersededBy: newReadback?.body?.superseded_by ?? null, name: newReadback?.body?.name ?? null },
      listDefault: { status: lists.defaultList.status ?? null, total: lists.defaultList.body?.total ?? null, ids: listIds(lists.defaultList) },
      listAll: { status: lists.allList.status ?? null, total: lists.allList.body?.total ?? null, ids: listIds(lists.allList) },
      calls: api.filter((entry) => WRITE_METHODS.has(entry.method)).map((entry) => ({ method: entry.method, path: entry.path, status: entry.status, csrf: entry.csrfHeader !== null }))
    }
    await shot(page, 'calib-step2-curve-new-version')
    // 新建曲线（清草稿）→ 删除按钮禁用、回读区消失；再点列表里的「读取」恢复已保存当前版本。
    await page.locator('.c3-new').first().click()
    await page.waitForTimeout(350)
    curve.newCurve = {
      readbackVisible: await page.locator('.c3-readback').first().isVisible().catch(() => false),
      deleteDisabled: await deleteBtn.isDisabled().catch(() => null),
      saveLabel: (await saveCurveBtn.innerText().catch(() => '')).trim(),
      tableRows: await page.locator('.c3-curve-table tbody tr').count()
    }
    const loadBtn = page.locator('.c3-curve-table tbody tr .c3-load').first()
    curve.loadButtonCount = await loadBtn.count()
    if ((await loadBtn.count()) > 0) {
      await loadBtn.click()
      await expect.poll(async () => (await page.locator('.c3-readback').first().innerText().catch(() => '')).includes(v2Id), { timeout: 10_000 }).toBe(true)
      await page.waitForTimeout(300)
    }
    curve.loaded = {
      readbackVisible: await page.locator('.c3-readback').first().isVisible().catch(() => false),
      readbackHasNewId: (await page.locator('.c3-readback').first().innerText().catch(() => '')).includes(v2Id),
      deleteDisabled: await deleteBtn.isDisabled().catch(() => null),
      handleCount: await handles.count(),
      nonZeroHandleValues: await handles.evaluateAll((nodes) => nodes.map((node) => Number(node.getAttribute('aria-valuenow'))).filter((value) => value !== 0)),
      tableRows: await page.locator('.c3-curve-table tbody tr').count()
    }
  }
  record.curve = curve

  // T437：第 3 步求解 —— 不再只点导航。用刚保存的当前目标曲线真的点一次「求解」：
  // 断言 POST /api/calibration/jobs（kind=calibration_solve、group_curves 指向该曲线 id、CSRF、202）、
  // 页面出现 job 面板并轮询到终态。本轮此前**没有完成有效测量**（测量 job 放在最后），所以 daemon 必然
  // 以 E_SOLVE_MEASUREMENT 失败（页面原样显示，不伪造方案/摘要）；求解成功/应用路径由 acceptance/calibration-v3/真机覆盖。
  const solve: Record<string, unknown> = {}
  const step3Button = page.locator('.c3-step[data-step="3"]').first()
  if ((await step3Button.count()) > 0) {
    await step3Button.click()
    await page.locator('[data-testid="solve-panel"]').first().waitFor({ state: 'visible', timeout: 8000 }).catch(() => undefined)
    await page.waitForTimeout(700)
    const solveGroup = page.locator('.c3-solve-group').first()
    const solveCurve = page.locator('.c3-solve-curve').first()
    const solveBtn = page.locator('.c3-solve').first()
    const curveOptions = await solveCurve.locator('option').evaluateAll((nodes) => nodes.map((node) => ({ value: (node as HTMLOptionElement).value, text: (node as HTMLOptionElement).textContent?.replace(/\s+/g, ' ').trim() ?? '' }))).catch(() => [] as Array<{ value: string; text: string }>)
    solve.panelVisible = await page.locator('[data-testid="solve-panel"]').first().isVisible().catch(() => false)
    solve.group = await solveGroup.inputValue().catch(() => '')
    solve.curveOptions = curveOptions
    let solveCurveId = await solveCurve.inputValue().catch(() => '')
    if (!solveCurveId) {
      const option = curveOptions.find((entry) => /^[0-9a-f]{64}$/.test(entry.value))
      if (option) {
        await solveCurve.selectOption(option.value)
        await page.waitForTimeout(250)
        solveCurveId = await solveCurve.inputValue().catch(() => '')
      }
    }
    solve.curveId = solveCurveId
    solve.buttonDisabledBeforeClick = await solveBtn.isDisabled().catch(() => null)
    if (solve.buttonDisabledBeforeClick === false) {
      api.length = 0
      const solveReqP = page.waitForRequest((request) => request.method() === 'POST' && new URL(request.url()).pathname === '/api/calibration/jobs', { timeout: 15_000 }).catch(() => null)
      const solveRespP = page.waitForResponse((response) => response.request().method() === 'POST' && new URL(response.url()).pathname === '/api/calibration/jobs', { timeout: 15_000 }).catch(() => null)
      await solveBtn.click()
      const solveReq = await solveReqP
      const solveResp = await solveRespP
      const solveHeaders = solveReq ? await solveReq.allHeaders().catch(() => ({} as Record<string, string>)) : ({} as Record<string, string>)
      let solveRespBody: Record<string, unknown> = {}
      try { solveRespBody = solveResp ? ((await solveResp.json()) as Record<string, unknown>) : {} } catch { solveRespBody = {} }
      let solveReqJson: Record<string, unknown> = {}
      try { solveReqJson = JSON.parse(solveReq?.postData() ?? '{}') as Record<string, unknown> } catch { solveReqJson = {} }
      solve.requestBody = solveReq?.postData() ?? ''
      solve.request = solveReqJson
      solve.postStatus = solveResp?.status() ?? null
      solve.csrf = Boolean((solveHeaders as Record<string, string>)['x-khaen-csrf'])
      solve.responseJobId = solveRespBody.job_id ?? null
      await Promise.race([
        page.locator('.c3-solve-job, .c3-solve-error').first().waitFor({ state: 'visible', timeout: 20_000 }),
        page.locator('.c3-progress.c3-solve-job').first().waitFor({ state: 'visible', timeout: 20_000 })
      ]).catch(() => undefined)
      await page.waitForTimeout(700)
      solve.jobPanelVisible = await page.locator('.c3-solve-job').first().isVisible().catch(() => false)
      solve.jobPanelTextInitial = (await page.locator('.c3-solve-job').first().innerText().catch(() => '')).replace(/\s+/g, ' ').slice(0, 400)
      const shownJobId = String(solve.responseJobId ?? (solve.jobPanelTextInitial.match(/job-\d+/) ?? [''])[0] ?? '')
      solve.jobId = shownJobId
      let jobDetail: { status: number; body: Record<string, unknown> | null } | null = null
      if (shownJobId.length > 0) {
        for (let attempt = 0; attempt < 60; attempt += 1) {
          jobDetail = await page.evaluate(async (id) => {
            const res = await fetch('/api/calibration/jobs/' + encodeURIComponent(id), { credentials: 'include' })
            let body: Record<string, unknown> | null = null
            try { body = (await res.json()) as Record<string, unknown> } catch { body = null }
            return { status: res.status, body }
          }, shownJobId)
          const job = (jobDetail?.body?.job ?? null) as Record<string, unknown> | null
          const st = String(job?.status ?? '')
          if (['succeeded', 'failed', 'cancelled'].includes(st)) break
          await page.waitForTimeout(500)
        }
      }
      const finalJob = (jobDetail?.body?.job ?? null) as Record<string, unknown> | null
      const finalError = (finalJob?.error ?? null) as Record<string, unknown> | null
      solve.terminal = {
        httpStatus: jobDetail?.status ?? null,
        jobId: finalJob?.id ?? null,
        status: finalJob?.status ?? null,
        errorCode: finalError?.code ?? null,
        errorMessage: finalError?.message ?? null
      }
      await page.waitForTimeout(800)
      solve.jobPanelTextFinal = (await page.locator('.c3-solve-job').first().innerText().catch(() => '')).replace(/\s+/g, ' ').slice(0, 900)
      solve.summaryVisible = await page.locator('.c3-solve-summary').first().isVisible().catch(() => false)
      solve.errorVisible = await page.locator('.c3-solve-error').first().isVisible().catch(() => false)
      solve.errorText = (await page.locator('.c3-solve-error').first().innerText().catch(() => '')).replace(/\s+/g, ' ').trim().slice(0, 500)
      solve.calls = api.filter((entry) => WRITE_METHODS.has(entry.method)).map((entry) => ({ method: entry.method, path: entry.path, status: entry.status, csrf: entry.csrfHeader !== null }))
      await shot(page, 'calib-step3-solve-job')
    }
  }
  record.solve = solve

  // 第 4 步：T437 的交互结束后先点回第 4 步；随后对比「重新读取」必须真的再发 GET /api/calibration/compare（T435 硬断言）
  const step4Button = page.locator('.c3-step[data-step="4"]').first()
  if ((await step4Button.count()) > 0) {
    await step4Button.click()
    await page.waitForTimeout(900)
  }
  const compareReload = page.locator('button').filter({ hasText: '重新读取' }).first()
  record.compare = { buttonCount: await compareReload.count() }
  if ((await compareReload.count()) > 0) {
    api.length = 0
    await compareReload.click()
    await page.waitForTimeout(1500)
    record.compare = {
      buttonCount: 1,
      disabled: await compareReload.isDisabled().catch(() => null),
      calls: api.filter((entry) => entry.path === '/api/calibration/compare').map((entry) => entry.status),
      panelText: (await page.locator('.app-content').first().innerText().catch(() => '')).replace(/\s+/g, ' ').slice(0, 400)
    }
  }
  await shot(page, 'calib-step4-after-reload')

  // 第 1 步：测量（VM 是 fake 后端，不出声；允许）
  const step1 = page.locator('.c3-step[data-step="1"]').first()
  if ((await step1.count()) > 0) {
    await step1.click()
    await page.waitForTimeout(700)
    const audible = page.locator('.c3-audible')
    const start = page.locator('.c3-start')
    const measure: Record<string, unknown> = {
      audibleCheckbox: await audible.count(),
      startButton: await start.count(),
      startDisabled: await start.isDisabled().catch(() => null)
    }
    if ((await audible.count()) > 0 && (await start.count()) > 0) {
      await audible.check()
      await page.waitForTimeout(300)
      measure.startDisabledAfterAuth = await start.isDisabled()
      // T435：默认闭环，通道为空时开始按钮必须仍禁用（不能发注定 400 的请求）；从后台 /groups
      // 派生通道填入后必须可点，并真的点到出现后端 job —— 不再因为通道空而整段跳过。
      const groupChannels = await page.evaluate(async () => {
        const response = await fetch('/api/calibration/groups', { credentials: 'include' })
        if (!response.ok) return [] as number[]
        const payload = (await response.json()) as { groups?: Array<{ channels?: number[] }> }
        const seen = new Set<number>()
        for (const group of payload.groups ?? []) for (const channel of group.channels ?? []) seen.add(channel)
        return [...seen].sort((left, right) => left - right)
      })
      measure.groupChannels = groupChannels
      measure.startDisabledEmptyChannels = measure.startDisabledAfterAuth
      if (groupChannels.length > 0) {
        await page.locator('.c3-channels').fill(groupChannels.join(','))
        await page.waitForTimeout(300)
        measure.startDisabledAfterChannels = await start.isDisabled()
        measure.startEnabledAfterChannels = !measure.startDisabledAfterChannels
        if (!measure.startDisabledAfterChannels) {
          api.length = 0
          const jobRequest = page
            .waitForRequest((request) => request.method() === 'POST' && new URL(request.url()).pathname === '/api/calibration/jobs', { timeout: 15_000 })
            .catch(() => null)
          await start.click()
          const capturedJobRequest = await jobRequest
          measure.requestBody = capturedJobRequest?.postData() ?? ''
          // 真 daemon + fake 后端：等实际情况（job 面板出现 / daemon 原文出现；两者都不能“没反应”）
          await Promise.race([
            page.locator('.c3-progress').first().waitFor({ state: 'visible', timeout: 30_000 }),
            page.locator('.c3-error, .error, .k-error, [role=alert]').first().waitFor({ state: 'visible', timeout: 30_000 })
          ]).catch(() => undefined)
          await page.waitForTimeout(1500)
          measure.jobIdShown = (await page.locator('.c3-progress').first().innerText().catch(() => '')).replace(/\s+/g, ' ').slice(0, 300)
          measure.calls = api
            .filter((entry) => WRITE_METHODS.has(entry.method))
            .map((entry) => ({ method: entry.method, path: entry.path, status: entry.status, csrf: entry.csrfHeader !== null, body: entry.body.slice(0, 400) }))
          measure.pageText = (await page.locator('.app-content').first().innerText().catch(() => '')).replace(/\s+/g, ' ').slice(0, 600)
        }
      }
      await shot(page, 'calib-step1-measure')
    }
    record.measure = measure
  }

  // T442：第 2 步「删除选中曲线」不再只验禁用/启用 —— 把新版本真的删掉。PUT 新版本后旧版本记录里
  // superseded_by 指向当前版本；后端把这种前向指针当引用，DELETE 当前版本会 409 E_TARGET_CURVE_IN_USE，
  // 而默认列表只列当前版本，界面上看不到也删不掉旧版本 → 用户永远删不掉更新过的目标曲线。
  // 期望：删当前版本 204，旧版本被提升回「当前」（superseded_by 清空）；再读取并删掉旧版本 204，列表清空。
  // 全程只删本地临时栈 project=default 的目标曲线，不发声；删除后没有任何求解/测量再依赖它。
  const targetDelete: Record<string, unknown> = {}
  const deleteCounts = async (): Promise<Record<string, unknown>> => {
    const readDefaults = async (includeSuperseded: boolean): Promise<Record<string, unknown>> => {
      const query = 'project=default' + (includeSuperseded ? '&include_superseded=true' : '')
      return page.evaluate(async (qs) => {
        const res = await fetch('/api/calibration/target-curves?' + qs, { credentials: 'include' })
        let body: Record<string, unknown> | null = null
        try { body = (await res.json()) as Record<string, unknown> } catch { body = null }
        return { status: res.status, total: body?.total ?? null, ids: Array.isArray(body?.curves) ? (body?.curves as Array<{ id?: unknown }>).map((entry) => entry.id ?? null) : null }
      }, query)
    }
    return {
      rows: await page.locator('.c3-curve-table tbody tr').count(),
      rowTexts: (await page.locator('.c3-curve-table tbody tr').allInnerTexts().catch(() => [] as string[])).map((text) => text.replace(/\s+/g, ' ').trim().slice(0, 220)),
      readbackVisible: await page.locator('.c3-readback').first().isVisible().catch(() => false),
      // 可选区块（回读/错误）用 allInnerTexts：元素 v-if 卸载后 innerText 会等到默认超时才返回。
      readbackText: (await page.locator('.c3-readback').allInnerTexts().catch(() => [] as string[])).join(' ').replace(/\s+/g, ' ').trim().slice(0, 400),
      deleteDisabled: await page.locator('.c3-delete').first().isDisabled().catch(() => null),
      deleteLabel: (await page.locator('.c3-delete').first().innerText().catch(() => '')).trim(),
      saveLabel: (await page.locator('.c3-save').first().innerText().catch(() => '')).trim(),
      errorVisible: await page.locator('.c3-error').first().isVisible().catch(() => false),
      errorText: (await page.locator('.c3-error').allInnerTexts().catch(() => [] as string[])).join(' ').replace(/\s+/g, ' ').trim().slice(0, 500),
      curvesText: (await page.locator('.c3-curves').first().innerText().catch(() => '')).replace(/\s+/g, ' ').trim().slice(0, 500),
      defaultList: await readDefaults(false),
      allList: await readDefaults(true)
    }
  }
  const getCurve = async (id: string): Promise<Record<string, unknown>> => page.evaluate(async (curveId) => {
    const res = await fetch('/api/calibration/target-curves/' + encodeURIComponent(curveId) + '?project=default', { credentials: 'include' })
    let body: Record<string, unknown> | null = null
    try { body = (await res.json()) as Record<string, unknown> } catch { body = null }
    return { status: res.status, id: body?.id ?? null, superseded_by: body !== null && Object.prototype.hasOwnProperty.call(body, 'superseded_by') ? (body.superseded_by ?? null) : 'MISSING', name: body?.name ?? null, base_id: body?.base_id ?? null }
  }, id)
  const step2Back = page.locator('.c3-step[data-step="2"]').first()
  if ((await step2Back.count()) > 0 && targetCurveV2Id.length > 0 && targetCurveOldId.length > 0) {
    await step2Back.click()
    await page.locator('.c3-curve-table').first().waitFor({ state: 'visible', timeout: 15_000 }).catch(() => undefined)
    await page.waitForTimeout(700)
    targetDelete.ids = { old: targetCurveOldId, v2: targetCurveV2Id }
    targetDelete.before = {
      ...(await deleteCounts()),
      oldGet: await getCurve(targetCurveOldId),
      v2Get: await getCurve(targetCurveV2Id)
    }
    const delBtn = page.locator('.c3-delete').first()
    if (!(await delBtn.isDisabled().catch(() => true))) {
      api.length = 0
      const delReqP = page.waitForRequest((request) => request.method() === 'DELETE' && new URL(request.url()).pathname === '/api/calibration/target-curves/' + targetCurveV2Id, { timeout: 15_000 }).catch(() => null)
      const delRespP = page.waitForResponse((response) => response.request().method() === 'DELETE' && new URL(response.url()).pathname === '/api/calibration/target-curves/' + targetCurveV2Id, { timeout: 15_000 }).catch(() => null)
      await delBtn.click()
      const delReq = await delReqP
      const delResp = await delRespP
      const delHeaders = delReq ? await delReq.allHeaders().catch(() => ({} as Record<string, string>)) : ({} as Record<string, string>)
      let delBodyText = ''
      try { delBodyText = delResp ? await delResp.text() : '' } catch { delBodyText = '' }
      await page.waitForTimeout(1200)
      let firstError: Record<string, unknown> | null = null
      try { firstError = (JSON.parse(delBodyText).error ?? null) as Record<string, unknown> | null } catch { firstError = null }
      targetDelete.first = {
        requestMethod: delReq?.method() ?? null,
        requestPath: delReq ? new URL(delReq.url()).pathname : null,
        requestQuery: delReq ? new URL(delReq.url()).search : null,
        csrf: Boolean((delHeaders as Record<string, string>)['x-khaen-csrf']),
        status: delResp?.status() ?? null,
        responseErrorCode: firstError?.code ?? null,
        responseErrorMessage: firstError?.message ?? null,
        responseReferencedBy: ((firstError?.details as Record<string, unknown> | undefined)?.referenced_by ?? null),
        responseBody: delBodyText.slice(0, 1200),
        calls: api.filter((entry) => WRITE_METHODS.has(entry.method)).map((entry) => ({ method: entry.method, path: entry.path, status: entry.status, csrf: entry.csrfHeader !== null })),
        ...(await deleteCounts()),
        oldGet: await getCurve(targetCurveOldId),
        v2Get: await getCurve(targetCurveV2Id)
      }
      await shot(page, 'calib-step2-delete-current')
      if (delResp?.status() === 204) {
        await expect.poll(async () => page.locator('.c3-curve-table tbody tr').count(), { timeout: 10_000 }).toBe(1)
        await expect.poll(async () => (await page.locator('.c3-curve-table tbody tr').first().innerText().catch(() => '')).includes('T437 audit target'), { timeout: 10_000 }).toBe(true)
        const loadBtn = page.locator('.c3-curve-table tbody tr .c3-load').first()
        await loadBtn.click()
        await expect.poll(async () => (await page.locator('.c3-readback').first().innerText().catch(() => '')).includes(targetCurveOldId), { timeout: 10_000 }).toBe(true)
        await page.waitForTimeout(400)
        targetDelete.promotedSelected = await deleteCounts()
        api.length = 0
        const delOldReqP = page.waitForRequest((request) => request.method() === 'DELETE' && new URL(request.url()).pathname === '/api/calibration/target-curves/' + targetCurveOldId, { timeout: 15_000 }).catch(() => null)
        const delOldRespP = page.waitForResponse((response) => response.request().method() === 'DELETE' && new URL(response.url()).pathname === '/api/calibration/target-curves/' + targetCurveOldId, { timeout: 15_000 }).catch(() => null)
        await delBtn.click()
        const delOldReq = await delOldReqP
        const delOldResp = await delOldRespP
        const delOldHeaders = delOldReq ? await delOldReq.allHeaders().catch(() => ({} as Record<string, string>)) : ({} as Record<string, string>)
        let delOldText = ''
        try { delOldText = delOldResp ? await delOldResp.text() : '' } catch { delOldText = '' }
        await expect.poll(async () => page.locator('.c3-curve-table tbody tr').count(), { timeout: 10_000 }).toBe(0)
        await page.waitForTimeout(700)
        targetDelete.second = {
          requestMethod: delOldReq?.method() ?? null,
          requestPath: delOldReq ? new URL(delOldReq.url()).pathname : null,
          csrf: Boolean((delOldHeaders as Record<string, string>)['x-khaen-csrf']),
          status: delOldResp?.status() ?? null,
          responseBody: delOldText.slice(0, 300),
          calls: api.filter((entry) => WRITE_METHODS.has(entry.method)).map((entry) => ({ method: entry.method, path: entry.path, status: entry.status, csrf: entry.csrfHeader !== null })),
          ...(await deleteCounts()),
          oldGet: await getCurve(targetCurveOldId),
          v2Get: await getCurve(targetCurveV2Id)
        }
        await shot(page, 'calib-step2-delete-promoted-and-empty')
      }
    }
  }
  record.targetDelete = targetDelete

  // T443：删除被 base_id 引用的目标曲线 —— 真 daemon 的 409 端到端 UI 反馈。
  // 原缺陷：E_TARGET_CURVE_IN_USE 归到通用 conflict，toast/内联主句说「当前状态不允许该操作（可能已应用/已回滚…）」，
  // 与「被别的曲线当作 base_id」无关。修复后主句说明「仍被引用」，mono 原文行仍保留 daemon code/message。
  // 前置条件：当前 WebUI 没有「派生曲线」入口，无法从按钮造出 base_id 引用；fixture 用同一登录会话的 API 建两条
  // 本地临时栈 project=default 曲线（derived.base_id=base），然后只用 UI 点「读取 base」→「删除选中曲线」，验证 409 后不删数据；
  // 清理 likewise 走 API（先删 derived 再删 base）。这不是声称 UI 能创建派生曲线。
  const baseIdConflict: Record<string, unknown> = {}
  const calibContext = page.context()
  const csrfRead = await calibContext.request.get(BASE_URL + '/api/auth/session')
  const csrfJson = csrfRead.ok() ? ((await csrfRead.json()) as { csrf?: string }) : {}
  const calibCsrf = typeof csrfJson.csrf === 'string' ? csrfJson.csrf : ''
  const fixtureGroup = String(((record.curve ?? {}) as Record<string, any>).group ?? '')
  const flatPoints: Array<{ hz: number; db: number }> = (() => {
    const ratio = Math.pow(20000 / 20, 1 / 16)
    const grid: number[] = []
    for (let index = 0; index < 17; index += 1) grid.push(index === 16 ? 20000 : Math.round(20 * Math.pow(ratio, index) * 100) / 100)
    return grid.map((hz) => ({ hz, db: 0 }))
  })()
  let conflictBaseId = ''
  let conflictDerivedId = ''
  if (calibCsrf.length > 0) {
    const baseResp = await calibContext.request.post(BASE_URL + '/api/calibration/target-curves', {
      headers: { 'X-KHAEN-CSRF': calibCsrf },
      data: { project: 'default', group: fixtureGroup, name: 'T443 referenced base', max_boost_db: 6, points: flatPoints }
    })
    const baseJson = (await baseResp.json().catch(() => ({}))) as Record<string, unknown>
    conflictBaseId = String(baseJson.id ?? '')
    const derivedResp = await calibContext.request.post(BASE_URL + '/api/calibration/target-curves', {
      headers: { 'X-KHAEN-CSRF': calibCsrf },
      data: { project: 'default', group: fixtureGroup, name: 'T443 derived curve', max_boost_db: 6, points: flatPoints, base_id: conflictBaseId }
    })
    const derivedJson = (await derivedResp.json().catch(() => ({}))) as Record<string, unknown>
    conflictDerivedId = String(derivedJson.id ?? '')
    baseIdConflict.fixture = {
      csrfPresent: true,
      baseStatus: baseResp.status(), baseId: conflictBaseId, baseName: baseJson.name ?? null,
      derivedStatus: derivedResp.status(), derivedId: conflictDerivedId, derivedName: derivedJson.name ?? null, derivedBaseId: derivedJson.base_id ?? null
    }
  } else {
    baseIdConflict.fixture = { csrfPresent: false }
  }
  if (conflictBaseId.length > 0 && conflictDerivedId.length > 0) {
    await goto(page, '/calibration')
    const conflictStep2 = page.locator('.c3-step[data-step="2"]').first()
    if ((await conflictStep2.count()) > 0) {
      await conflictStep2.click()
      await page.locator('.c3-curve-table').first().waitFor({ state: 'visible', timeout: 15_000 }).catch(() => undefined)
      await expect.poll(async () => page.locator('.c3-curve-table tbody tr').count(), { timeout: 10_000 }).toBe(2)
      await page.waitForTimeout(400)
      const baseRow = page.locator('.c3-curve-table tbody tr').filter({ hasText: 'T443 referenced base' }).first()
      await baseRow.locator('.c3-load').click()
      await expect.poll(async () => (await page.locator('.c3-readback').first().innerText().catch(() => '')).includes(conflictBaseId), { timeout: 10_000 }).toBe(true)
      await page.waitForTimeout(400)
      baseIdConflict.before = await deleteCounts()
      api.length = 0
      const conflictReqP = page.waitForRequest((request) => request.method() === 'DELETE' && new URL(request.url()).pathname === '/api/calibration/target-curves/' + conflictBaseId, { timeout: 15_000 }).catch(() => null)
      const conflictRespP = page.waitForResponse((response) => response.request().method() === 'DELETE' && new URL(response.url()).pathname === '/api/calibration/target-curves/' + conflictBaseId, { timeout: 15_000 }).catch(() => null)
      await page.locator('.c3-delete').first().click()
      const conflictReq = await conflictReqP
      const conflictResp = await conflictRespP
      const conflictReqHeaders = conflictReq ? await conflictReq.allHeaders().catch(() => ({} as Record<string, string>)) : ({} as Record<string, string>)
      const conflictResponseText = conflictResp ? await conflictResp.text().catch(() => '') : ''
      let conflictError: Record<string, unknown> | null = null
      try { conflictError = (JSON.parse(conflictResponseText).error ?? null) as Record<string, unknown> | null } catch { conflictError = null }
      await page.locator('.c3-error').first().waitFor({ state: 'visible', timeout: 8000 }).catch(() => undefined)
      await page.waitForTimeout(500)
      const toastText = (await page.locator('.el-message').last().innerText().catch(() => '')).replace(/\s+/g, ' ').trim().slice(0, 300)
      baseIdConflict.attempt = {
        requestMethod: conflictReq?.method() ?? null,
        requestPath: conflictReq ? new URL(conflictReq.url()).pathname : null,
        csrf: Boolean((conflictReqHeaders as Record<string, string>)['x-khaen-csrf']),
        status: conflictResp?.status() ?? null,
        responseCode: conflictError?.code ?? null,
        responseMessage: conflictError?.message ?? null,
        referencedBy: ((conflictError?.details as Record<string, unknown> | undefined)?.referenced_by ?? null),
        calls: api.filter((entry) => WRITE_METHODS.has(entry.method)).map((entry) => ({ method: entry.method, path: entry.path, status: entry.status, csrf: entry.csrfHeader !== null })),
        toastText,
        errorMain: (await page.locator('.c3-error .c3-errtext__main').first().innerText().catch(() => '')).replace(/\s+/g, ' ').trim().slice(0, 300),
        errorOriginal: (await page.locator('.c3-error .c3-errtext__orig').first().innerText().catch(() => '')).replace(/\s+/g, ' ').trim().slice(0, 400),
        ...(await deleteCounts()),
        baseGet: await getCurve(conflictBaseId),
        derivedGet: await getCurve(conflictDerivedId)
      }
      await shot(page, 'calib-step2-delete-base-id-409')
      // 清理 fixture：先删引用者（derived），再删被引用者（base）；均为本地临时栈 project=default。
      const cleanupDelete = async (id: string): Promise<number> => {
        const response = await calibContext.request.delete(BASE_URL + '/api/calibration/target-curves/' + id + '?project=default', { headers: { 'X-KHAEN-CSRF': calibCsrf } })
        return response.status()
      }
      const delDerivedStatus = await cleanupDelete(conflictDerivedId)
      const delBaseStatus = await cleanupDelete(conflictBaseId)
      baseIdConflict.cleanup = {
        derivedStatus: delDerivedStatus,
        baseStatus: delBaseStatus,
        list: await page.evaluate(async () => {
          const res = await fetch('/api/calibration/target-curves?project=default&include_superseded=true', { credentials: 'include' })
          let body: Record<string, unknown> | null = null
          try { body = (await res.json()) as Record<string, unknown> } catch { body = null }
          return { status: res.status, total: body?.total ?? null }
        })
      }
      await goto(page, '/calibration')
      const cleanupStep2 = page.locator('.c3-step[data-step="2"]').first()
      if ((await cleanupStep2.count()) > 0) {
        await cleanupStep2.click()
        await page.locator('.c3-curves').first().waitFor({ state: 'visible', timeout: 15_000 }).catch(() => undefined)
        await expect.poll(async () => page.locator('.c3-curve-table tbody tr').count(), { timeout: 10_000 }).toBe(0)
        await page.waitForTimeout(500)
        baseIdConflict.afterCleanup = {
          rows: await page.locator('.c3-curve-table tbody tr').count(),
          curvesText: (await page.locator('.c3-curves').first().innerText().catch(() => '')).replace(/\s+/g, ' ').trim().slice(0, 300)
        }
      }
    }
  }
  record.baseIdConflict = baseIdConflict


  // T444：被取代旧版本可见性。产品改动：第 2 步「已保存曲线」新增「显示被取代版本」开关（GET include_superseded=true）。
  // 原缺口：默认列表只显示当前版本，UI 没有入口查看/清理旧版（T442/T443 均记为盲区）。
  // 历史链 fixture（本地临时栈 project=default）用同一登录会话 API 建 v1 → PUT v2 → PUT v3；
  // 之后全程 UI：重载第 2 步默认 1 行 → 勾选开关（GET 带 include_superseded=true）3 行 → 读取中间版本 v2 →
  // 删除仍有前驱 v1 指向的 v2 → 409 不删数据 → 依次用 UI 删 v1（最旧，204）、v2（不再有前驱，204）、v3（当前，204）→ 空。
  // 不声称 UI 能创建版本链（PUT 新版本由 T437 覆盖；本轮验证历史可见性与清理/409 反馈）。
  const supersededHistory: Record<string, unknown> = {}
  const historyIds = { v1: '', v2: '', v3: '' }
  const historyFixture: Record<string, unknown> = { csrfPresent: calibCsrf.length > 0 }
  if (calibCsrf.length > 0 && fixtureGroup.length > 0) {
    const historyBody = (name: string): Record<string, unknown> => ({ project: 'default', group: fixtureGroup, name, max_boost_db: 6, points: flatPoints })
    const v1Resp = await calibContext.request.post(BASE_URL + '/api/calibration/target-curves', { headers: { 'X-KHAEN-CSRF': calibCsrf }, data: historyBody('T444 superseded oldest') })
    const v1Json = (await v1Resp.json().catch(() => ({}))) as Record<string, unknown>
    historyIds.v1 = String(v1Json.id ?? '')
    let v2Status = 0
    let v2Json: Record<string, unknown> = {}
    if (historyIds.v1.length > 0) {
      const v2Resp = await calibContext.request.put(BASE_URL + '/api/calibration/target-curves/' + historyIds.v1, { headers: { 'X-KHAEN-CSRF': calibCsrf }, data: historyBody('T444 superseded middle') })
      v2Status = v2Resp.status()
      v2Json = (await v2Resp.json().catch(() => ({}))) as Record<string, unknown>
      historyIds.v2 = String(v2Json.id ?? '')
    }
    let v3Status = 0
    let v3Json: Record<string, unknown> = {}
    if (historyIds.v2.length > 0) {
      const v3Resp = await calibContext.request.put(BASE_URL + '/api/calibration/target-curves/' + historyIds.v2, { headers: { 'X-KHAEN-CSRF': calibCsrf }, data: historyBody('T444 current tip') })
      v3Status = v3Resp.status()
      v3Json = (await v3Resp.json().catch(() => ({}))) as Record<string, unknown>
      historyIds.v3 = String(v3Json.id ?? '')
    }
    historyFixture.v1Status = v1Resp.status()
    historyFixture.v1Id = historyIds.v1
    historyFixture.v1Name = v1Json.name ?? null
    historyFixture.v2Status = v2Status
    historyFixture.v2Id = historyIds.v2
    historyFixture.v2Name = v2Json.name ?? null
    historyFixture.v2SupersededFrom = v2Json.superseded_from ?? null
    historyFixture.v3Status = v3Status
    historyFixture.v3Id = historyIds.v3
    historyFixture.v3Name = v3Json.name ?? null
    historyFixture.v3SupersededFrom = v3Json.superseded_from ?? null
  }
  supersededHistory.fixture = historyFixture
  if (historyIds.v1.length > 0 && historyIds.v2.length > 0 && historyIds.v3.length > 0) {
    await goto(page, '/calibration')
    const historyStep2 = page.locator('.c3-step[data-step="2"]').first()
    if ((await historyStep2.count()) > 0) {
      await historyStep2.click()
      await page.locator('.c3-curves').first().waitFor({ state: 'visible', timeout: 15_000 }).catch(() => undefined)
      await expect.poll(async () => page.locator('.c3-curve-table tbody tr').count(), { timeout: 10_000 }).toBe(1)
      await page.waitForTimeout(500)
      const historyToggle = page.locator('.c3-show-superseded__input').first()
      supersededHistory.beforeToggle = {
        ...(await deleteCounts()),
        toggleCount: await historyToggle.count(),
        toggleChecked: await historyToggle.isChecked().catch(() => null),
        toggleLabel: (await page.locator('.c3-show-superseded').first().innerText().catch(() => '')).replace(/\s+/g, ' ').trim()
      }
      if ((await historyToggle.count()) > 0) {
        api.length = 0
        const includeReqP = page.waitForRequest((request) => request.method() === 'GET' && new URL(request.url()).pathname === '/api/calibration/target-curves' && new URL(request.url()).searchParams.get('include_superseded') === 'true', { timeout: 10_000 }).catch(() => null)
        const includeRespP = page.waitForResponse((response) => response.request().method() === 'GET' && new URL(response.url()).pathname === '/api/calibration/target-curves' && new URL(response.url()).searchParams.get('include_superseded') === 'true', { timeout: 10_000 }).catch(() => null)
        await historyToggle.check()
        const includeReq = await includeReqP
        const includeResp = await includeRespP
        await expect.poll(async () => page.locator('.c3-curve-table tbody tr').count(), { timeout: 10_000 }).toBe(3)
        await page.waitForTimeout(500)
        supersededHistory.afterToggle = {
          requestQuery: includeReq ? new URL(includeReq.url()).search : null,
          getStatus: includeResp?.status() ?? null,
          calls: api.filter((entry) => entry.method === 'GET' && entry.path === '/api/calibration/target-curves').map((entry) => entry.status),
          ...(await deleteCounts())
        }
        await shot(page, 'calib-step2-show-superseded')
        const middleRow = page.locator('.c3-curve-table tbody tr').filter({ hasText: 'T444 superseded middle' }).first()
        await middleRow.locator('.c3-load').click()
        await expect.poll(async () => (await page.locator('.c3-readback').first().innerText().catch(() => '')).includes(historyIds.v2), { timeout: 10_000 }).toBe(true)
        await page.waitForTimeout(400)
        supersededHistory.middleSelected = await deleteCounts()
        api.length = 0
        const midReqP = page.waitForRequest((request) => request.method() === 'DELETE' && new URL(request.url()).pathname === '/api/calibration/target-curves/' + historyIds.v2, { timeout: 15_000 }).catch(() => null)
        const midRespP = page.waitForResponse((response) => response.request().method() === 'DELETE' && new URL(response.url()).pathname === '/api/calibration/target-curves/' + historyIds.v2, { timeout: 15_000 }).catch(() => null)
        await page.locator('.c3-delete').first().click()
        const midReq = await midReqP
        const midResp = await midRespP
        const midHeaders = midReq ? await midReq.allHeaders().catch(() => ({} as Record<string, string>)) : ({} as Record<string, string>)
        const midText = midResp ? await midResp.text().catch(() => '') : ''
        let midError: Record<string, unknown> | null = null
        try { midError = (JSON.parse(midText).error ?? null) as Record<string, unknown> | null } catch { midError = null }
        await page.locator('.c3-error').first().waitFor({ state: 'visible', timeout: 8000 }).catch(() => undefined)
        await page.waitForTimeout(500)
        supersededHistory.middleAttempt = {
          requestMethod: midReq?.method() ?? null,
          requestPath: midReq ? new URL(midReq.url()).pathname : null,
          csrf: Boolean((midHeaders as Record<string, string>)['x-khaen-csrf']),
          status: midResp?.status() ?? null,
          responseCode: midError?.code ?? null,
          responseMessage: midError?.message ?? null,
          referencedBy: ((midError?.details as Record<string, unknown> | undefined)?.referenced_by ?? null),
          calls: api.filter((entry) => WRITE_METHODS.has(entry.method)).map((entry) => ({ method: entry.method, path: entry.path, status: entry.status, csrf: entry.csrfHeader !== null })),
          toastText: (await page.locator('.el-message').last().innerText().catch(() => '')).replace(/\s+/g, ' ').trim().slice(0, 300),
          errorMain: (await page.locator('.c3-error .c3-errtext__main').first().innerText().catch(() => '')).replace(/\s+/g, ' ').trim().slice(0, 300),
          errorOriginal: (await page.locator('.c3-error .c3-errtext__orig').first().innerText().catch(() => '')).replace(/\s+/g, ' ').trim().slice(0, 400),
          ...(await deleteCounts()),
          v1Get: await getCurve(historyIds.v1),
          v2Get: await getCurve(historyIds.v2),
          v3Get: await getCurve(historyIds.v3)
        }
        await shot(page, 'calib-step2-delete-superseded-middle-409')
        // 同一页面上开关保持勾选；deleteCurve 后 loadCurves 仍带 include_superseded=true，所以旧版行仍在。
        const uiDeleteHistoryRow = async (name: string, id: string, shotName?: string): Promise<Record<string, unknown>> => {
          const row = page.locator('.c3-curve-table tbody tr').filter({ hasText: name }).first()
          await expect.poll(async () => row.count(), { timeout: 10_000 }).toBe(1)
          await row.locator('.c3-load').click()
          await expect.poll(async () => (await page.locator('.c3-readback').allInnerTexts().catch(() => [] as string[])).join(' ').includes(id), { timeout: 12_000 }).toBe(true)
          await page.waitForTimeout(350)
          api.length = 0
          const delReqP = page.waitForRequest((request) => request.method() === 'DELETE' && new URL(request.url()).pathname === '/api/calibration/target-curves/' + id, { timeout: 15_000 }).catch(() => null)
          const delRespP = page.waitForResponse((response) => response.request().method() === 'DELETE' && new URL(response.url()).pathname === '/api/calibration/target-curves/' + id, { timeout: 15_000 }).catch(() => null)
          await page.locator('.c3-delete').first().click()
          const delReq = await delReqP
          const delResp = await delRespP
          const delHeaders = delReq ? await delReq.allHeaders().catch(() => ({} as Record<string, string>)) : ({} as Record<string, string>)
          await page.waitForTimeout(1200)
          if (shotName) await shot(page, shotName)
          return {
            requestMethod: delReq?.method() ?? null,
            requestPath: delReq ? new URL(delReq.url()).pathname : null,
            csrf: Boolean((delHeaders as Record<string, string>)['x-khaen-csrf']),
            status: delResp?.status() ?? null,
            calls: api.filter((entry) => WRITE_METHODS.has(entry.method)).map((entry) => ({ method: entry.method, path: entry.path, status: entry.status, csrf: entry.csrfHeader !== null })),
            ...(await deleteCounts()),
            v1Get: await getCurve(historyIds.v1),
            v2Get: await getCurve(historyIds.v2),
            v3Get: await getCurve(historyIds.v3)
          }
        }
        supersededHistory.deleteOldest = await uiDeleteHistoryRow('T444 superseded oldest', historyIds.v1, 'calib-step2-superseded-oldest-deleted')
        supersededHistory.deleteMiddle = await uiDeleteHistoryRow('T444 superseded middle', historyIds.v2, 'calib-step2-superseded-middle-deleted')
        supersededHistory.deleteTip = await uiDeleteHistoryRow('T444 current tip', historyIds.v3, 'calib-step2-superseded-cleaned')
      }
    }
  }
  record.supersededHistory = supersededHistory

  // T445：读取被取代旧版本后保存 —— 不能显示成普通「保存」后悄悄另建一条曲线。
  // 预期产品行为：选中已被取代的旧版本时保存按钮改「另存为新曲线」并显示明确提示；
  // 点击后页面发 POST /api/calibration/target-curves（201，带 CSRF）新建一条当前曲线，
  // 不 PUT 旧版本/当前版本、不恢复版本链；旧版链 v1(superseded_by=v2)→v2 保持不变。
  // fixture 用同一登录会话 API 建新链（旧名 T445 draft source → PUT 生成 T445 draft current）；
  // 全程 UI 读取旧版、改名、点保存；清理走 API。
  const supersededSave: Record<string, unknown> = {}
  const branchIds = { old: '', current: '', copy: '' }
  const branchFixture: Record<string, unknown> = { csrfPresent: calibCsrf.length > 0 }
  if (calibCsrf.length > 0 && fixtureGroup.length > 0) {
    const branchBody = (name: string): Record<string, unknown> => ({ project: 'default', group: fixtureGroup, name, max_boost_db: 6, points: flatPoints })
    const oldResp = await calibContext.request.post(BASE_URL + '/api/calibration/target-curves', { headers: { 'X-KHAEN-CSRF': calibCsrf }, data: branchBody('T445 draft source') })
    const oldJson = (await oldResp.json().catch(() => ({}))) as Record<string, unknown>
    branchIds.old = String(oldJson.id ?? '')
    let currentStatus = 0
    let currentJson: Record<string, unknown> = {}
    if (branchIds.old.length > 0) {
      const currentResp = await calibContext.request.put(BASE_URL + '/api/calibration/target-curves/' + branchIds.old, { headers: { 'X-KHAEN-CSRF': calibCsrf }, data: branchBody('T445 draft current') })
      currentStatus = currentResp.status()
      currentJson = (await currentResp.json().catch(() => ({}))) as Record<string, unknown>
      branchIds.current = String(currentJson.id ?? '')
    }
    branchFixture.oldStatus = oldResp.status()
    branchFixture.oldId = branchIds.old
    branchFixture.oldName = oldJson.name ?? null
    branchFixture.currentStatus = currentStatus
    branchFixture.currentId = branchIds.current
    branchFixture.currentName = currentJson.name ?? null
    branchFixture.currentSupersededFrom = currentJson.superseded_from ?? null
  }
  supersededSave.fixture = branchFixture
  if (branchIds.old.length > 0 && branchIds.current.length > 0) {
    await goto(page, '/calibration')
    const branchStep2 = page.locator('.c3-step[data-step="2"]').first()
    if ((await branchStep2.count()) > 0) {
      await branchStep2.click()
      await page.locator('.c3-curves').first().waitFor({ state: 'visible', timeout: 15_000 }).catch(() => undefined)
      await expect.poll(async () => page.locator('.c3-curve-table tbody tr').count(), { timeout: 10_000 }).toBe(1)
      await page.waitForTimeout(400)
      const branchToggle = page.locator('.c3-show-superseded__input').first()
      await expect.poll(async () => branchToggle.count(), { timeout: 10_000 }).toBe(1)
      const beforeSelectSaveLabel = (await page.locator('.c3-save').first().innerText().catch(() => '')).trim()
      const beforeSelectNoticeVisible = await page.locator('.c3-superseded-notice').first().isVisible().catch(() => false)
      await branchToggle.check()
      await expect.poll(async () => page.locator('.c3-curve-table tbody tr').count(), { timeout: 10_000 }).toBe(2)
      await shot(page, 'calib-step2-t445-branch-before')
      const oldRow = page.locator('.c3-curve-table tbody tr').filter({ hasText: 'T445 draft source' }).first()
      await oldRow.locator('.c3-load').click()
      await expect.poll(async () => (await page.locator('.c3-readback').allInnerTexts().catch(() => [] as string[])).join(' ').includes(branchIds.old), { timeout: 10_000 }).toBe(true)
      const oldNotice = page.locator('.c3-superseded-notice').first()
      await oldNotice.waitFor({ state: 'visible', timeout: 8_000 }).catch(() => undefined)
      await page.waitForTimeout(500)
      supersededSave.before = {
        ...(await deleteCounts()),
        beforeSelectSaveLabel,
        beforeSelectNoticeVisible,
        noticeVisible: await oldNotice.isVisible().catch(() => false),
        noticeText: (await oldNotice.allInnerTexts().catch(() => [] as string[])).join(' ').replace(/\s+/g, ' ').trim().slice(0, 500),
        nameValue: await page.locator('.c3-name').first().inputValue().catch(() => '')
      }
      await shot(page, 'calib-step2-t445-superseded-loaded')
      await page.locator('.c3-name').first().fill('T445 draft saved copy')
      await page.waitForTimeout(250)
      api.length = 0
      const postReqP = page.waitForRequest((request) => request.method() === 'POST' && new URL(request.url()).pathname === '/api/calibration/target-curves', { timeout: 15_000 }).catch(() => null)
      const postRespP = page.waitForResponse((response) => response.request().method() === 'POST' && new URL(response.url()).pathname === '/api/calibration/target-curves', { timeout: 15_000 }).catch(() => null)
      await page.locator('.c3-save').first().click()
      const postReq = await postReqP
      const postResp = await postRespP
      const postHeaders = postReq ? await postReq.allHeaders().catch(() => ({} as Record<string, string>)) : ({} as Record<string, string>)
      let postRespBody: Record<string, unknown> = {}
      try { postRespBody = postResp ? ((await postResp.json()) as Record<string, unknown>) : {} } catch { postRespBody = {} }
      let postReqBody: Record<string, unknown> = {}
      try { postReqBody = JSON.parse(postReq?.postData() ?? '{}') as Record<string, unknown> } catch { postReqBody = {} }
      branchIds.copy = String(postRespBody.id ?? '')
      await expect.poll(async () => page.locator('.c3-curve-table tbody tr').count(), { timeout: 15_000 }).toBe(3)
      await page.waitForTimeout(1000)
      await shot(page, 'calib-step2-t445-saved-as-new')
      const afterNotice = page.locator('.c3-superseded-notice').first()
      supersededSave.attempt = {
        requestMethod: postReq?.method() ?? null,
        requestPath: postReq ? new URL(postReq.url()).pathname : null,
        requestQuery: postReq ? new URL(postReq.url()).search : null,
        csrf: Boolean((postHeaders as Record<string, string>)['x-khaen-csrf']),
        status: postResp?.status() ?? null,
        requestName: postReqBody.name ?? null,
        requestProject: postReqBody.project ?? null,
        requestPoints: Array.isArray(postReqBody.points) ? (postReqBody.points as unknown[]).length : null,
        responseId: postRespBody.id ?? null,
        responseName: postRespBody.name ?? null,
        responseSupersededBy: Object.prototype.hasOwnProperty.call(postRespBody, 'superseded_by') ? (postRespBody.superseded_by ?? null) : 'MISSING',
        calls: api.filter((entry) => WRITE_METHODS.has(entry.method)).map((entry) => ({ method: entry.method, path: entry.path, status: entry.status, csrf: entry.csrfHeader !== null })),
        toastText: (await page.locator('.el-message').last().innerText().catch(() => '')).replace(/\s+/g, ' ').trim().slice(0, 300),
        noticeVisible: await afterNotice.isVisible().catch(() => false),
        noticeText: (await afterNotice.allInnerTexts().catch(() => [] as string[])).join(' ').replace(/\s+/g, ' ').trim().slice(0, 400),
        ...(await deleteCounts())
      }
      supersededSave.after = {
        oldGet: await getCurve(branchIds.old),
        currentGet: await getCurve(branchIds.current),
        copyGet: await getCurve(branchIds.copy)
      }
      // T446：同组出现两条当前版本后，第 3 步的求解曲线选择必须跟随"刚保存的当前曲线"（新副本），
      // 不能停留在保存前自动补上的旧当前版本；下拉必须同时列出两条当前版本且绝不包含被取代旧版。
      // 切换下拉只是本地选择（不发写请求）；只有用户明确选择后才让求解按钮可用。
      const multiCurrent: Record<string, unknown> = {}
      const step3T446 = page.locator('.c3-step[data-step="3"]').first()
      if ((await step3T446.count()) > 0) {
        api.length = 0
        await step3T446.click()
        await page.locator('[data-testid="solve-panel"]').first().waitFor({ state: 'visible', timeout: 8000 }).catch(() => undefined)
        await page.waitForTimeout(800)
        const groupSel = page.locator('.c3-solve-group').first()
        const curveSel = page.locator('.c3-solve-curve').first()
        const solveBtn = page.locator('.c3-solve').first()
        const warning = page.locator('.c3-panel p.k-small.warn').first()
        const readOptions = async (): Promise<Array<{ value: string; text: string }>> =>
          curveSel.locator('option').evaluateAll((nodes) => nodes.map((node) => ({ value: (node as HTMLOptionElement).value, text: (node.textContent ?? '').replace(/\s+/g, ' ').trim() })))
        multiCurrent.group = await groupSel.inputValue().catch(() => '')
        multiCurrent.options = await readOptions()
        multiCurrent.initialValue = await curveSel.inputValue().catch(() => '')
        multiCurrent.initialButtonDisabled = await solveBtn.isDisabled().catch(() => null)
        multiCurrent.initialWarningVisible = await warning.isVisible().catch(() => false)
        multiCurrent.initialWarningText = (await warning.innerText().catch(() => '')).replace(/\s+/g, ' ').trim().slice(0, 200)
        await shot(page, 'calib-step3-t446-multi-current-initial')
        await curveSel.selectOption(branchIds.current)
        await page.waitForTimeout(350)
        multiCurrent.afterSelectOriginal = {
          value: await curveSel.inputValue().catch(() => ''),
          buttonDisabled: await solveBtn.isDisabled().catch(() => null),
          warningVisible: await warning.isVisible().catch(() => false)
        }
        // T447：用户显式选了另一条当前曲线后，去第 4 步看对比再回第 3 步；选择必须保持原样，
        // 不得因第 2 步仍选着当前草案就被 setStep(3|4) 的 sync 重置回草案。
        const step4T447 = page.locator('.c3-step[data-step="4"]').first()
        if ((await step4T447.count()) > 0) {
          const step4ReqP = page.waitForRequest((request) => request.method() === 'GET' && new URL(request.url()).pathname === '/api/calibration/compare', { timeout: 10_000 }).catch(() => null)
          await step4T447.click()
          const step4Req = await step4ReqP
          await page.waitForTimeout(900)
          await shot(page, 'calib-step4-t447-before-return')
          await step3T446.click()
          await page.waitForTimeout(900)
          multiCurrent.afterStepRoundtrip = {
            compareRequested: step4Req !== null,
            value: await curveSel.inputValue().catch(() => ''),
            buttonDisabled: await solveBtn.isDisabled().catch(() => null),
            warningVisible: await warning.isVisible().catch(() => false),
            panelVisible: await page.locator('[data-testid="solve-panel"]').first().isVisible().catch(() => false),
            options: await readOptions(),
            writes: api.filter((entry) => WRITE_METHODS.has(entry.method)).map((entry) => ({ method: entry.method, path: entry.path, status: entry.status }))
          }
          await shot(page, 'calib-step3-t447-after-roundtrip')
        }
        await curveSel.selectOption(branchIds.copy)
        await page.waitForTimeout(350)
        multiCurrent.afterSelectCopy = {
          value: await curveSel.inputValue().catch(() => ''),
          buttonDisabled: await solveBtn.isDisabled().catch(() => null),
          warningVisible: await warning.isVisible().catch(() => false)
        }
        multiCurrent.finalValue = await curveSel.inputValue().catch(() => '')
        multiCurrent.writes = api.filter((entry) => WRITE_METHODS.has(entry.method)).map((entry) => ({ method: entry.method, path: entry.path, status: entry.status }))
        await shot(page, 'calib-step3-t446-multi-current-selected')
      }
      supersededSave.multiCurrentSolve = multiCurrent

      // T446：T444/T445 新控件在 390×844 英文界面下可用且不横向溢出（默认 2 行当前 → 勾选 3 行含旧版 → 读旧版）。
      const mobileEnglish: Record<string, unknown> = {}
      const mobile = await newLoggedInPage(browser, { width: 390, height: 844 })
      const mobileErrors = watchErrors(mobile)
      await mobile.addInitScript(() => {
        try { window.localStorage.setItem('khaen.locale', 'en-US') } catch { /* ignore */ }
      })
      await goto(mobile, '/calibration')
      const mobileStep2 = mobile.locator('.c3-step[data-step="2"]').first()
      if ((await mobileStep2.count()) > 0) {
        await mobileStep2.click()
        await mobile.locator('.c3-curves').first().waitFor({ state: 'visible', timeout: 15_000 }).catch(() => undefined)
        await expect.poll(async () => mobile.locator('.c3-curve-table tbody tr').count(), { timeout: 10_000 }).toBe(2)
        await mobile.waitForTimeout(500)
        const mobileToggle = mobile.locator('.c3-show-superseded__input').first()
        mobileEnglish.viewport = { width: 390, height: 844 }
        mobileEnglish.htmlLang = await mobile.evaluate(() => document.documentElement.lang).catch(() => null)
        mobileEnglish.stored = await mobile.evaluate(() => localStorage.getItem('khaen.locale')).catch(() => null)
        mobileEnglish.defaultRows = await mobile.locator('.c3-curve-table tbody tr').count()
        mobileEnglish.toggleLabel = (await mobile.locator('.c3-show-superseded').first().innerText().catch(() => '')).replace(/\s+/g, ' ').trim()
        mobileEnglish.toggleChecked = await mobileToggle.isChecked().catch(() => null)
        if ((await mobileToggle.count()) > 0) {
          await mobileToggle.check()
          await expect.poll(async () => mobile.locator('.c3-curve-table tbody tr').count(), { timeout: 10_000 }).toBe(3)
          await mobile.waitForTimeout(500)
          mobileEnglish.toggledRows = await mobile.locator('.c3-curve-table tbody tr').count()
          await shot(mobile, 'calib-mobile-390x844-en-t446-toggled')
          const oldRowMobile = mobile.locator('.c3-curve-table tbody tr').filter({ hasText: 'T445 draft source' }).first()
          await oldRowMobile.locator('.c3-load').click()
          await expect.poll(async () => (await mobile.locator('.c3-readback').allInnerTexts().catch(() => [] as string[])).join(' ').includes(branchIds.old), { timeout: 10_000 }).toBe(true)
          const mobileNotice = mobile.locator('.c3-superseded-notice').first()
          await mobileNotice.waitFor({ state: 'visible', timeout: 8_000 }).catch(() => undefined)
          await mobileNotice.scrollIntoViewIfNeeded().catch(() => undefined)
          await mobile.waitForTimeout(600)
          mobileEnglish.noticeVisible = await mobileNotice.isVisible().catch(() => false)
          mobileEnglish.noticeRole = await mobileNotice.getAttribute('role').catch(() => null)
          mobileEnglish.noticeText = (await mobileNotice.allInnerTexts().catch(() => [] as string[])).join(' ').replace(/\s+/g, ' ').trim().slice(0, 500)
          mobileEnglish.saveLabel = (await mobile.locator('.c3-save').first().innerText().catch(() => '')).replace(/\s+/g, ' ').trim()
          mobileEnglish.curvesTitle = (await mobile.locator('.c3-curves h4').first().innerText().catch(() => '')).replace(/\s+/g, ' ').trim()
          mobileEnglish.layout = await mobile.evaluate(() => {
            const rect = (selector: string): { left: number; right: number; top: number; bottom: number } | null => {
              const el = document.querySelector(selector)
              if (el === null) return null
              const r = el.getBoundingClientRect()
              return { left: Math.round(r.left), right: Math.round(r.right), top: Math.round(r.top), bottom: Math.round(r.bottom) }
            }
            const selectors = ['.c3-curves > .k-between', '.c3-show-superseded', '.c3-name', '.c3-save', '.c3-superseded-notice']
            const rects: Record<string, { left: number; right: number; top: number; bottom: number } | null> = {}
            const offenders: string[] = []
            for (const selector of selectors) {
              const r = rect(selector)
              rects[selector] = r
              if (r !== null && (r.left < -0.5 || r.right > window.innerWidth + 0.5)) offenders.push(selector)
            }
            const table = rect('.c3-curve-table')
            rects['.c3-curve-table'] = table
            const scrollerEl = document.querySelector('.c3-curves .k-scroll-x')
            const tableScroller = scrollerEl === null ? null : { clientWidth: scrollerEl.clientWidth, scrollWidth: scrollerEl.scrollWidth, overflowX: window.getComputedStyle(scrollerEl).overflowX }
            const notice = rect('.c3-superseded-notice')
            return {
              innerWidth: window.innerWidth,
              innerHeight: window.innerHeight,
              clientWidth: document.documentElement.clientWidth,
              scrollWidth: document.documentElement.scrollWidth,
              offenders,
              rects,
              table,
              tableScroller,
              noticeInViewport: notice !== null && notice.top >= -0.5 && notice.bottom <= window.innerHeight + 0.5
            }
          })
          await shot(mobile, 'calib-mobile-390x844-en-t446-superseded-loaded')
        }
      }
      mobileEnglish.errors = { pageErrors: mobileErrors.pageErrors.slice(), consoleErrors: mobileErrors.consoleErrors.slice() }
      supersededSave.mobileEnglish = mobileEnglish
      await mobile.context().close().catch(() => undefined)
      const cleanupStatuses: Record<string, number | null> = {}
      for (const [key, id] of [['copy', branchIds.copy], ['old', branchIds.old], ['current', branchIds.current]] as Array<[string, string]>) {
        if (id.length === 0) continue
        const cleanupResp = await calibContext.request.delete(BASE_URL + '/api/calibration/target-curves/' + id + '?project=default', { headers: { 'X-KHAEN-CSRF': calibCsrf } })
        cleanupStatuses[key] = cleanupResp.status()
      }
      supersededSave.cleanup = { statuses: cleanupStatuses }
      await goto(page, '/calibration')
      const branchCleanupStep2 = page.locator('.c3-step[data-step="2"]').first()
      if ((await branchCleanupStep2.count()) > 0) {
        await branchCleanupStep2.click()
        await page.locator('.c3-curves').first().waitFor({ state: 'visible', timeout: 15_000 }).catch(() => undefined)
        await expect.poll(async () => page.locator('.c3-curve-table tbody tr').count(), { timeout: 10_000 }).toBe(0)
        await page.waitForTimeout(400)
        supersededSave.cleanup = { statuses: cleanupStatuses, afterReload: await deleteCounts() }
      }
    }
  }
  record.supersededSave = supersededSave

    // T448：最大提升「本地校验错误」在新建/读取替换草稿后必须消失。
    // 缺陷路径：输入 25 → 点保存被本地校验拦住（curveLocalError 显示）→ 点新建（模型回默认 6.00）
    // 或读另一条合法曲线（模型回 12.00）：maxBoost 文本已恢复合法、inline 错误已消失，但 curveLocalError 仍残留旧提示。
    const curveDraftReset: Record<string, unknown> = {}
    if (calibCsrf.length > 0 && fixtureGroup.length > 0) {
      const draftFixtureBody = { project: 'default', group: fixtureGroup, name: 'T448 saved curve', max_boost_db: 12, points: flatPoints }
      const draftFixtureResp = await calibContext.request.post(BASE_URL + '/api/calibration/target-curves', { headers: { 'X-KHAEN-CSRF': calibCsrf }, data: draftFixtureBody })
      const draftFixtureJson = (await draftFixtureResp.json().catch(() => ({}))) as Record<string, unknown>
      const draftFixtureId = String(draftFixtureJson.id ?? '')
      curveDraftReset.fixture = { status: draftFixtureResp.status(), id: draftFixtureId, name: draftFixtureJson.name ?? null, maxBoostDb: draftFixtureJson.max_boost_db ?? null }
      if (draftFixtureId.length > 0) {
        await goto(page, '/calibration')
        const resetStep2 = page.locator('.c3-step[data-step="2"]').first()
        if ((await resetStep2.count()) > 0) {
          await resetStep2.click()
          await page.locator('.c3-curves').first().waitFor({ state: 'visible', timeout: 15_000 }).catch(() => undefined)
          await expect.poll(async () => page.locator('.c3-curve-table tbody tr').count(), { timeout: 10_000 }).toBe(1)
          await page.waitForTimeout(500)
          const maxBoostInput = page.locator('.c3-maxboost').first()
          const saveButton = page.locator('.c3-save').first()
          const newButton = page.locator('.c3-new').first()
          const loadButton = page.locator('.c3-curve-table tbody tr .c3-load').first()
          const inlineInvalid = page.locator('[data-testid="maxboost-invalid"]')
          const localError = page.locator('[data-testid="curve-local-error"]')
          const resetSnap = async (): Promise<Record<string, unknown>> => ({
            maxBoostText: await maxBoostInput.inputValue().catch(() => ''),
            ariaInvalid: await maxBoostInput.getAttribute('aria-invalid').catch(() => null),
            inlineInvalidVisible: await inlineInvalid.first().isVisible().catch(() => false),
            inlineInvalidText: (await inlineInvalid.first().innerText().catch(() => '')).replace(/\s+/g, ' ').trim().slice(0, 240),
            localErrorVisible: await localError.first().isVisible().catch(() => false),
            localErrorText: (await localError.first().innerText().catch(() => '')).replace(/\s+/g, ' ').trim().slice(0, 300),
            errorBlocks: await page.locator('.c3-error').count().catch(() => -1),
            saveLabel: (await saveButton.innerText().catch(() => '')).replace(/\s+/g, ' ').trim(),
            nameValue: await page.locator('.c3-name').first().inputValue().catch(() => ''),
            readbackVisible: await page.locator('.c3-readback').first().isVisible().catch(() => false)
          })
          const resetWrites = async (): Promise<Array<Record<string, unknown>>> => api.filter((entry) => WRITE_METHODS.has(entry.method)).map((entry) => ({ method: entry.method, path: entry.path, status: entry.status }))
          const resetToasts = async (): Promise<string[]> => (await page.locator('.el-message').allInnerTexts().catch(() => [] as string[])).map((text) => text.replace(/\s+/g, ' ').trim().slice(0, 240))
          curveDraftReset.before = await resetSnap()
          await maxBoostInput.fill('25')
          await page.waitForTimeout(300)
          curveDraftReset.afterInvalidInput = await resetSnap()
          api.length = 0
          await saveButton.click()
          await page.waitForTimeout(600)
          curveDraftReset.afterBlockedSave = { ...(await resetSnap()), writes: await resetWrites(), toastTexts: await resetToasts() }
          await shot(page, 'calib-step2-t448-out-of-range-blocked')
          api.length = 0
          await newButton.click()
          await page.waitForTimeout(700)
          curveDraftReset.afterNewCurve = { ...(await resetSnap()), writes: await resetWrites() }
          await shot(page, 'calib-step2-t448-after-new-curve')
          await maxBoostInput.fill('abc')
          await page.waitForTimeout(300)
          api.length = 0
          await saveButton.click()
          await page.waitForTimeout(600)
          curveDraftReset.afterInvalidTextSave = { ...(await resetSnap()), writes: await resetWrites(), toastTexts: await resetToasts() }
          await shot(page, 'calib-step2-t448-invalid-text-blocked')
          api.length = 0
          await loadButton.click()
          await page.waitForTimeout(900)
          curveDraftReset.afterLoadSaved = {
            ...(await resetSnap()),
            readbackText: (await page.locator('.c3-readback').first().innerText().catch(() => '')).replace(/\s+/g, ' ').slice(0, 300),
            rowTexts: await page.locator('.c3-curve-table tbody tr').allInnerTexts().catch(() => [] as string[]),
            writes: await resetWrites()
          }
          await shot(page, 'calib-step2-t448-after-load-saved')
          // 回归：手动把 maxBoost 改成合法值仍应清掉错误（既有 onMaxBoostInput 行为）。
          await maxBoostInput.fill('25')
          await page.waitForTimeout(250)
          await saveButton.click()
          await page.waitForTimeout(450)
          await maxBoostInput.fill('9')
          await page.waitForTimeout(350)
          curveDraftReset.afterManualFix = { ...(await resetSnap()), writes: await resetWrites() }
          await shot(page, 'calib-step2-t448-after-manual-fix')
        }
        const draftCleanup = await calibContext.request.delete(BASE_URL + '/api/calibration/target-curves/' + draftFixtureId + '?project=default', { headers: { 'X-KHAEN-CSRF': calibCsrf } })
        curveDraftReset.cleanup = { status: draftCleanup.status() }
        await goto(page, '/calibration')
        const resetCleanupStep2 = page.locator('.c3-step[data-step="2"]').first()
        if ((await resetCleanupStep2.count()) > 0) {
          await resetCleanupStep2.click()
          await page.locator('.c3-curves').first().waitFor({ state: 'visible', timeout: 15_000 }).catch(() => undefined)
          await expect.poll(async () => page.locator('.c3-curve-table tbody tr').count(), { timeout: 10_000 }).toBe(0)
          await page.waitForTimeout(350)
          curveDraftReset.cleanup = { ...(curveDraftReset.cleanup as Record<string, unknown>), afterReload: await deleteCounts() }
        }
      }
    }
    record.curveDraftReset = curveDraftReset

    // T450：第 3 步求解创建失败时，页面必须显示 daemon 的原始 code+message（不能只剩一句主句）。
    // 失败响应用一次性 page.route 注入 409 switch_busy（POST 仍由真实页面带 CSRF 发出；真实 daemon 契约已由上面求解 job 验证）；
    // 随后换一条曲线，旧错误必须立即消失、不能粘在新草稿上，也不能产生额外 POST。
    const solveFeedback: Record<string, unknown> = {}
    if (calibCsrf.length > 0 && fixtureGroup.length > 0) {
      const createSolveCurve = async (name: string): Promise<{ status: number; id: string }> => {
        const resp = await calibContext.request.post(BASE_URL + '/api/calibration/target-curves', {
          headers: { 'X-KHAEN-CSRF': calibCsrf },
          data: { project: 'default', group: fixtureGroup, name, note: '', max_boost_db: 6, points: flatPoints }
        })
        const body = (await resp.json().catch(() => ({}))) as { id?: string }
        return { status: resp.status(), id: body.id ?? '' }
      }
      const fixA = await createSolveCurve('T450 solve curve A')
      const fixB = await createSolveCurve('T450 solve curve B')
      solveFeedback.fixtures = [fixA, fixB]
      if (fixA.status === 201 && fixB.status === 201 && fixA.id.length > 0 && fixB.id.length > 0) {
        await goto(page, '/calibration')
        const t450Step3 = page.locator('.c3-step[data-step="3"]').first()
        await t450Step3.click()
        await page.locator('[data-testid="solve-panel"]').first().waitFor({ state: 'visible', timeout: 15_000 })
        const curveSel = page.locator('.c3-solve-curve').first()
        await expect.poll(async () => curveSel.locator('option').count(), { timeout: 10_000 }).toBeGreaterThanOrEqual(3)
        await curveSel.selectOption(fixA.id)
        const solveBtn = page.locator('.c3-solve').first()
        solveFeedback.buttonDisabled = await solveBtn.isDisabled()
        let injected = false
        let postCount = 0
        const injectedBody = JSON.stringify({ error: { code: 'switch_busy', message: 'another calibration job is active: job-t450-fixture; wait for it to finish or cancel it', details: { active_job_id: 'job-t450-fixture' } } })
        const t450Handler = async (route: any, request: any): Promise<void> => {
          if (request.method() !== 'POST') { await route.continue(); return }
          postCount += 1
          if (!injected) {
            injected = true
            await route.fulfill({ status: 409, contentType: 'application/json', body: injectedBody })
          } else {
            await route.continue()
          }
        }
        await page.route('**/api/calibration/jobs', t450Handler)
        try {
          const reqP = page.waitForRequest((r) => r.method() === 'POST' && new URL(r.url()).pathname === '/api/calibration/jobs', { timeout: 10_000 })
          const respP = page.waitForResponse((r) => r.request().method() === 'POST' && new URL(r.url()).pathname === '/api/calibration/jobs', { timeout: 10_000 })
          await solveBtn.click()
          const req = await reqP
          const resp = await respP
          const headers = await req.allHeaders().catch(() => ({} as Record<string, string>))
          solveFeedback.request = { method: req.method(), path: new URL(req.url()).pathname, csrf: Boolean(headers['x-khaen-csrf']), body: req.postData() ?? '' }
          solveFeedback.response = { status: resp.status() }
          await expect(page.locator('.c3-solve-error')).toBeVisible({ timeout: 5_000 })
          await page.waitForTimeout(250)
          await shot(page, 'calib-step3-t450-submit-error')
          solveFeedback.errorVisible = await page.locator('.c3-solve-error').first().isVisible()
          solveFeedback.errorText = (await page.locator('.c3-solve-error').first().innerText()).replace(/\s+/g, ' ').trim()
          solveFeedback.errorBlocks = await page.locator('.c3-error[role="alert"], .c3-reject[role="alert"]').count()
          solveFeedback.errorRoleAlert = await page.locator('.c3-solve-error[role="alert"]').count()
          solveFeedback.originalText = (await page.locator('.c3-solve-error .c3-errtext__orig').first().innerText().catch(() => '')).trim()
          solveFeedback.jobPanelBeforeSwitch = await page.locator('.c3-solve-job').count()
          const postBeforeSwitch = postCount
          await curveSel.selectOption(fixB.id)
          await expect.poll(async () => page.locator('.c3-error[role="alert"], .c3-reject[role="alert"], .c3-solve-job').count(), { timeout: 5_000 }).toBe(0)
          await page.waitForTimeout(300)
          await shot(page, 'calib-step3-t450-after-curve-switch')
          solveFeedback.afterSwitch = {
            curveId: await curveSel.inputValue(),
            errorCount: await page.locator('.c3-error[role="alert"], .c3-reject[role="alert"]').count(),
            errorTexts: await page.locator('.c3-error[role="alert"], .c3-reject[role="alert"]').allInnerTexts(),
            jobPanel: await page.locator('.c3-solve-job').count(),
            postCount,
            postBeforeSwitch
          }
        } finally {
          await page.unroute('**/api/calibration/jobs', t450Handler)
        }
        solveFeedback.postCount = postCount
        const cleanupStatuses: Record<string, number | null> = {}
        for (const [key, id] of [['a', fixA.id], ['b', fixB.id]] as Array<[string, string]>) {
          const r = await calibContext.request.delete(BASE_URL + '/api/calibration/target-curves/' + id + '?project=default', { headers: { 'X-KHAEN-CSRF': calibCsrf } })
          cleanupStatuses[key] = r.status()
        }
        solveFeedback.cleanup = { statuses: cleanupStatuses }
        await goto(page, '/calibration')
        const cleanStep2 = page.locator('.c3-step[data-step="2"]').first()
        if ((await cleanStep2.count()) > 0) {
          await cleanStep2.click()
          await page.locator('.c3-curves').first().waitFor({ state: 'visible', timeout: 15_000 }).catch(() => undefined)
          await expect.poll(async () => page.locator('.c3-curve-table tbody tr').count(), { timeout: 10_000 }).toBe(0)
          await page.waitForTimeout(300)
          solveFeedback.cleanup = { statuses: cleanupStatuses, afterReloadRows: await page.locator('.c3-curve-table tbody tr').count() }
        }
      }
    }
    record.solveFeedback = solveFeedback

    // T452：第 1 步测量的服务端失败同样只能显示一份统一错误块（主句 + 原始 code·message），
    // 不能既写 localMeasureError 又保留 jobError；改草稿后旧请求错误必须消失；再次开始测量必须清旧错。
    const measureFeedback: Record<string, unknown> = {}
    if (calibCsrf.length > 0) {
      const baseChannels = ((record.measure as Record<string, unknown> | undefined)?.groupChannels as number[] | undefined) ?? []
      await goto(page, '/calibration')
      const t452Step1 = page.locator('.c3-step[data-step="1"]').first()
      await t452Step1.click()
      const t452Start = page.locator('.c3-start').first()
      await t452Start.waitFor({ state: 'visible', timeout: 15_000 })
      const t452Audible = page.locator('.c3-audible').first()
      const t452Channels = page.locator('.c3-channels').first()
      if ((await t452Audible.count()) > 0 && (await t452Channels.count()) > 0) {
        if (!(await t452Audible.isChecked().catch(() => false))) await t452Audible.check()
        await t452Channels.fill(baseChannels.join(','))
        await expect.poll(async () => t452Start.isDisabled(), { timeout: 15_000 }).toBe(false)
        measureFeedback.fixture = { channels: baseChannels.join(',') }
        const measureSnapshot = async (): Promise<Record<string, unknown>> => {
          await page.waitForTimeout(250)
          const rawBlocks = await page.evaluate(() => Array.from(document.querySelectorAll('.c3-panel .c3-error[role="alert"]')).map((node) => {
            const el = node as HTMLElement
            return {
              tag: el.tagName,
              text: (el.innerText ?? '').replace(/\s+/g, ' ').trim().slice(0, 600),
              hasMeasureError: Boolean(el.querySelector('[data-testid="measure-error"]')),
              hasMeasureJobError: Boolean(el.querySelector('[data-testid="measure-job-error"]')),
              hasSolveError: Boolean(el.querySelector('[data-testid="solve-error"]'))
            }
          }))
          const local = rawBlocks.filter((entry) => entry.tag === 'P' && !entry.hasMeasureError && !entry.hasMeasureJobError && !entry.hasSolveError)
          const topMeasure = rawBlocks.filter((entry) => entry.hasMeasureError)
          return {
            errorBlocks: rawBlocks.length,
            blocks: rawBlocks,
            localErrorVisible: local.length > 0,
            localErrorText: local.map((entry) => entry.text).join(' '),
            measureErrorVisible: await page.locator('[data-testid="measure-error"]').isVisible().catch(() => false),
            measureErrorText: (await page.locator('[data-testid="measure-error"]').allInnerTexts().catch(() => [] as string[])).join(' ').replace(/\s+/g, ' ').trim().slice(0, 800),
            topMeasureBlocks: topMeasure.length,
            startDisabled: await t452Start.isDisabled().catch(() => null),
            pageHasSwitchBusy: ((await page.locator('.app-content').first().innerText().catch(() => '')) ?? '').includes('switch_busy')
          }
        }
        let injectFirst = true
        let t452PostCount = 0
        const t452Body = JSON.stringify({ error: { code: 'switch_busy', message: 'another calibration job is active: job-t452-fixture; wait for it to finish or cancel it', details: { active_job_id: 'job-t452-fixture' } } })
        const t452Handler = async (route: any, request: any): Promise<void> => {
          if (request.method() !== 'POST' || new URL(request.url()).pathname !== '/api/calibration/jobs') { await route.continue(); return }
          t452PostCount += 1
          if (injectFirst) { injectFirst = false; await route.fulfill({ status: 409, contentType: 'application/json', body: t452Body }) } else { await route.continue() }
        }
        await page.route('**/api/calibration/jobs', t452Handler)
        try {
          measureFeedback.before = await measureSnapshot()
          const reqP = page.waitForRequest((r) => r.method() === 'POST' && new URL(r.url()).pathname === '/api/calibration/jobs', { timeout: 10_000 })
          const respP = page.waitForResponse((r) => r.request().method() === 'POST' && new URL(r.url()).pathname === '/api/calibration/jobs', { timeout: 10_000 })
          await t452Start.click()
          const req = await reqP
          const resp = await respP
          const headers = await req.allHeaders().catch(() => ({} as Record<string, string>))
          measureFeedback.request = { method: req.method(), path: new URL(req.url()).pathname, csrf: Boolean(headers['x-khaen-csrf']), body: req.postData() ?? '' }
          measureFeedback.response = { status: resp.status() }
          await expect(page.locator('[data-testid="measure-error"]')).toBeVisible({ timeout: 5_000 })
          await shot(page, 'calib-step1-t452-start-409-error')
          measureFeedback.afterServerError = await measureSnapshot()
          await t452Audible.uncheck()
          await page.waitForTimeout(250)
          measureFeedback.afterDraftEdit = await measureSnapshot()
          await shot(page, 'calib-step1-t452-after-draft-edit')
          await t452Audible.check()
          await expect.poll(async () => t452Start.isDisabled(), { timeout: 10_000 }).toBe(false)
          const retryReqP = page.waitForRequest((r) => r.method() === 'POST' && new URL(r.url()).pathname === '/api/calibration/jobs', { timeout: 10_000 })
          const retryRespP = page.waitForResponse((r) => r.request().method() === 'POST' && new URL(r.url()).pathname === '/api/calibration/jobs', { timeout: 10_000 })
          await t452Start.click()
          const retryReq = await retryReqP
          const retryResp = await retryRespP
          const retryHeaders = await retryReq.allHeaders().catch(() => ({} as Record<string, string>))
          let retryBody: Record<string, unknown> = {}
          try { retryBody = (await retryResp.json()) as Record<string, unknown> } catch { retryBody = {} }
          measureFeedback.retryRequest = { method: retryReq.method(), path: new URL(retryReq.url()).pathname, csrf: Boolean(retryHeaders['x-khaen-csrf']), body: retryReq.postData() ?? '' }
          measureFeedback.retry = { status: retryResp.status(), jobId: String(retryBody.job_id ?? '') }
          await page.waitForTimeout(1800)
          measureFeedback.afterRetry = await measureSnapshot()
          measureFeedback.afterRetryJobText = ((await page.locator('.c3-progress').first().innerText().catch(() => '')) ?? '').replace(/\s+/g, ' ').trim().slice(0, 500)
          await shot(page, 'calib-step1-t452-after-retry')
          const clearBtn = page.locator('.c3-clear').first()
          if ((await clearBtn.count()) > 0) { await clearBtn.click(); await page.waitForTimeout(300); measureFeedback.afterClear = await measureSnapshot() }
        } finally {
          await page.unroute('**/api/calibration/jobs', t452Handler)
        }
        measureFeedback.postCount = t452PostCount
      }
    }
    record.measureFeedback = measureFeedback


  writeResult('calibration', record)
  expect(errors.pageErrors, 'pageerror 必须为 0').toEqual([])
  expect(errors.consoleErrors, 'console.error 必须为 0').toEqual([])
  expect(record.stepCount, '四步导航按钮必须存在').toBeGreaterThanOrEqual(4)
  const missing = steps.filter((entry) => entry.missing === true)
  expect(missing, '四步都必须能点开').toEqual([])
  const shortPanel = steps.filter((entry) => (entry.textLength as number) < 100)
  expect(shortPanel, '每步点开后必须有正文内容').toEqual([])
  // T435：对比「重新读取」与第 1 步「开始测量」不再只记录 —— 必须真的发请求并走到底。
  const compare = record.compare as { buttonCount?: number; disabled?: boolean | null; calls?: number[]; panelText?: string }
  expect(compare.buttonCount, '第 4 步必须有「重新读取对比」按钮').toBe(1)
  expect(compare.disabled, '「重新读取对比」按钮必须可用').toBe(false)
  expect(compare.calls, '点「重新读取对比」必须真发 GET /api/calibration/compare 并 200（无工程时也是结构化缺失态）').toEqual([200])
  expect(String(compare.panelText ?? ''), '重新读取后必须渲染三条曲线对比面板').toContain('三条曲线对比')
  const measure = record.measure as {
    audibleCheckbox?: number
    startButton?: number
    startDisabled?: boolean | null
    startDisabledEmptyChannels?: boolean | null
    groupChannels?: number[]
    startEnabledAfterChannels?: boolean
    jobIdShown?: string
    requestBody?: string
    calls?: Array<{ method: string; path: string; status: number; csrf: boolean; body: string }>
  } | undefined
  expect(measure, '第 1 步测量记录必须存在').toBeDefined()
  expect(measure?.audibleCheckbox, '第 1 步必须有出声授权勾选项').toBe(1)
  expect(measure?.startButton, '第 1 步必须有开始测量按钮').toBe(1)
  expect(measure?.startDisabled, '未勾选出声授权时开始测量必须禁用').toBe(true)
  expect(measure?.startDisabledEmptyChannels, '默认闭环未填通道时开始测量必须仍禁用（不能发注定 400 的请求）').toBe(true)
  expect((measure?.groupChannels ?? []).length, '后台 /api/calibration/groups 必须派生通道给默认闭环').toBeGreaterThan(0)
  expect(measure?.startEnabledAfterChannels, '勾选出声授权并填好后台派生的通道后开始测量必须可用').toBe(true)
  expect(String(measure?.jobIdShown ?? ''), '点开始测量后页面必须显示后端 job 面板（不能点了没反应）').toMatch(/job-|单点|测量|job/i)
  const measurePosts = (measure?.calls ?? []).filter((entry) => entry.method === 'POST' && entry.path === '/api/calibration/jobs')
  expect(measurePosts, '点开始测量必须由页面发出 POST /api/calibration/jobs').toHaveLength(1)
  expect(measurePosts[0]?.status, '创建测量 job 必须 202').toBe(202)
  expect(measurePosts[0]?.csrf, '测量写请求必须带 X-KHAEN-CSRF').toBe(true)
  expect(measurePosts[0]?.body ?? '', '创建测量 job 的回执必须带 job_id 与 ok:true').toMatch(/"job_id":"job-|"ok":true/)
  expect(String(measure?.requestBody ?? ''), '测量请求必须是 single_point_measure 且显式 audible:true（不出声的静默测量不收）').toContain('"audible":true')
  expect(String(measure?.requestBody ?? ''), '测量请求必须是 single_point_measure（kind）').toContain('"kind":"single_point_measure"')
  // 写请求一旦发生：不许 403/401，且必须带 CSRF
  const measureCalls = measure?.calls ?? []
  for (const call of measureCalls) {
    expect([403, 401], '测量写请求不能 403/401').not.toContain(call.status)
    expect(call.csrf, '测量写请求必须带 X-KHAEN-CSRF').toBe(true)
  }

  // T437：第 2 步目标曲线硬断言（用户手画 → daemon 拒绝非法 → 保存回读 → 新版本不覆盖旧版本 → 新建/读取）
  const curveRec = (record.curve ?? {}) as Record<string, any>
  const inv = curveRec.invalid ?? {}
  expect(curveRec.handleCount, '第 2 步画板必须有 17 个可键盘/指针操作的目标曲线圆点').toBe(17)
  expect(Number(curveRec.handleAfterArrowUp), '圆点聚焦后 ArrowUp 必须真的把增益抬高 0.5 dB').toBeCloseTo(Number(curveRec.handleBefore) + 0.5, 5)
  expect(String(curveRec.readoutAfterArrowUp ?? ''), '画板读数必须随键盘编辑更新（不能只改 aria 值）').not.toBe(String(curveRec.readoutBefore ?? ''))
  expect(inv.postStatus, '超上限目标曲线必须被 daemon 以 400 拒绝（不静默裁剪）').toBe(400)
  expect(inv.csrf, '目标曲线写请求必须带 X-KHAEN-CSRF').toBe(true)
  expect(inv.responseCode, '拒绝码必须是 E_TARGET_CURVE_INVALID').toBe('E_TARGET_CURVE_INVALID')
  expect(inv.rejectVisible, '被拒曲线必须显示 .c3-reject 拒绝区（不能静默失败）').toBe(true)
  expect(String(inv.rejectText ?? ''), '拒绝区必须原样显示 E_TARGET_CURVE_INVALID 与 E_TGT_* reason').toMatch(/E_TARGET_CURVE_INVALID[\s\S]*E_TGT_[A-Z_]+/)
  expect(inv.rowsAfterReject, '被拒曲线不得出现在已保存列表').toBe(0)
  expect((inv.writesAfterReject ?? []).every((call: any) => call.status !== 401 && call.status !== 403), '越界保存的写请求不能 401/403（CSRF 必须有效）').toBe(true)
  expect(curveRec.rejectVisibleAfterReset, '点「重置为平直」必须清掉上一次拒绝提示').toBe(false)
  expect((curveRec.resetValues as number[]).every((value) => value === 0), '重置为平直后 17 个点必须都为 0 dB').toBe(true)
  expect(curveRec.deleteDisabledWhenNoSelection, '没有选中已保存曲线时删除按钮必须禁用').toBe(true)
  const created = curveRec.created ?? {}
  const cReq = created.request ?? {}
  const cResp = created.response ?? {}
  const cRb = created.readback ?? {}
  expect(created.postStatus, '保存新目标曲线必须 POST /api/calibration/target-curves 并 201').toBe(201)
  expect(created.csrf, '新建目标曲线写请求必须带 X-KHAEN-CSRF').toBe(true)
  expect(cReq.group, '曲线组必须来自后端派生组').toBe(curveRec.group)
  expect(cReq.project, '请求必须带默认工程 project=default').toBe('default')
  expect(cReq.max_boost_db, '默认 max_boost_db=6 必须显式随请求发送').toBe(6)
  expect(cReq.points, '请求必须带 17 个目标曲线点').toBe(17)
  expect((cReq.nonZeroPoints ?? []).length, '用户手画的一个中间点 +1.0 dB 必须进入请求体').toBe(1)
  expect(cReq.nonZeroPoints?.[0]?.db, '被编辑的中间点增益必须是 +1.0 dB（不是被静默置 0）').toBe(1)
  expect(String(cReq.name ?? ''), 'name 必须进入请求体').toBe('T437 audit target')
  expect(cResp.id, 'POST 回执必须给出 64 位小写 hex 内容 id').toMatch(/^[0-9a-f]{64}$/)
  expect(cResp.name, '回执里的 name 必须与写入一致').toBe('T437 audit target')
  expect(cResp.point_count, '回执 point_count 必须为 17').toBe(17)
  expect(cResp.superseded_by, '新保存曲线的 superseded_by 必须为 null').toBeNull()
  expect(created.tableRows, '保存后已保存曲线列表必须刷新为 1 行').toBe(1)
  expect((created.tableTexts ?? []).join(' '), '列表行必须显示刚保存的曲线名').toContain('T437 audit target')
  expect(String(created.readbackText ?? ''), '页面回读区必须显示服务端返回的完整 id').toContain(cResp.id)
  expect(String(created.saveLabelAfterCreate ?? ''), '保存后已有当前版本，按钮必须变成「保存新版本」').toContain('保存新版本')
  expect(cRb.status, '独立 GET /target-curves/{id} 必须 200').toBe(200)
  expect(cRb.idMatches, '独立回读 id 必须与 POST 回执一致').toBe(true)
  expect(cRb.nameMatches, '独立回读 name 必须与写入一致').toBe(true)
  expect(cRb.pointCount, '独立回读必须返回 17 个点').toBe(17)
  expect(cRb.pointsMatchRequest, '独立回读 points 必须与请求体逐点数值一致（写路径回读判据；按 hz/db 取值比较，不依赖 JSON 键序）').toBe(true)
  expect(cRb.supersededBy, '当前版本 superseded_by 必须为 null').toBeNull()
  const v2 = curveRec.newVersion ?? {}
  const v2Resp = v2.response ?? {}
  expect(v2.putStatus, '保存已有曲线必须走 PUT /target-curves/{id} 返回 200').toBe(200)
  expect(v2.csrf, '新版本写请求必须带 X-KHAEN-CSRF').toBe(true)
  expect(v2.requestName, '新版本请求必须带新名字').toBe('T437 audit target v2')
  expect(v2.requestPoints, '新版本请求必须仍带 17 点').toBe(17)
  expect(v2Resp.id, '新版本必须得到新的 64 位 hex id').toMatch(/^[0-9a-f]{64}$/)
  expect(v2Resp.id, '新版本 id 不能等于旧 id（旧版本不得被覆盖）').not.toBe(cResp.id)
  expect(v2Resp.superseded_from, 'PUT 回执必须标明 superseded_from=旧 id').toBe(cResp.id)
  expect(v2Resp.name, '新版本回执 name 必须为新名字').toBe('T437 audit target v2')
  expect(v2Resp.superseded_by, '新版本自身 superseded_by 必须为 null').toBeNull()
  expect(v2.tableRows, '默认列表只显示当前版本：新版本保存后仍为 1 行').toBe(1)
  expect((v2.tableTexts ?? []).join(' '), '列表行必须更新为新名字').toContain('T437 audit target v2')
  expect(v2.readbackHasNewId, '页面回读区必须更新为新版本 id').toBe(true)
  expect(String(v2.saveLabelAfterNewVersion ?? ''), '新版本保存后按钮仍为「保存新版本」').toContain('保存新版本')
  expect(v2.oldReadback?.status, '按旧 id GET 详情必须仍可读（旧版本不丢）').toBe(200)
  expect(v2.oldReadback?.supersededBy, '旧版本必须记录 superseded_by=新版本 id').toBe(v2Resp.id)
  expect(v2.newReadback?.status, '按新 id GET 详情必须 200').toBe(200)
  expect(v2.newReadback?.supersededBy, '新版本 detail 的 superseded_by 必须为 null').toBeNull()
  expect(v2.listDefault?.total, '默认列表只含当前版本 total=1').toBe(1)
  expect(v2.listDefault?.ids, '默认列表 id 必须只有新版本').toEqual([v2Resp.id])
  expect(v2.listAll?.total, 'include_superseded=true 必须同时列出新旧两个版本').toBe(2)
  expect(v2.listAll?.ids, '带 superseded 列表必须同时包含旧 id 与新 id').toEqual(expect.arrayContaining([cResp.id, v2Resp.id]))
  expect((v2.calls ?? []).some((call: any) => call.method === 'PUT' && call.path === '/api/calibration/target-curves/' + cResp.id && call.status === 200 && call.csrf === true), 'PUT 写请求必须带 CSRF、非 401/403 且 200').toBe(true)
  const newC = curveRec.newCurve ?? {}
  expect(newC.readbackVisible, '点「新建曲线」必须清掉回读区').toBe(false)
  expect(newC.deleteDisabled, '新建曲线未选中已保存曲线时删除按钮必须禁用').toBe(true)
  expect(String(newC.saveLabel ?? ''), '新建曲线后保存按钮恢复为「保存」（不是新版本）').toContain('保存')
  expect(newC.tableRows, '新建草稿不得删除已保存曲线（列表仍 1 行）').toBe(1)
  expect(curveRec.loadButtonCount, '已保存曲线行必须有「读取」按钮').toBe(1)
  const loaded = curveRec.loaded ?? {}
  expect(loaded.readbackVisible, '点「读取」后回读区必须重新可见').toBe(true)
  expect(loaded.readbackHasNewId, '点「读取」必须读回当前版本 id').toBe(true)
  expect(loaded.deleteDisabled, '选中已保存曲线后删除按钮必须可用').toBe(false)
  expect(loaded.handleCount, '读取后画板仍渲染 17 个圆点').toBe(17)
  expect((loaded.nonZeroHandleValues ?? []).length, '读取后画板必须恢复非零用户点（不能读回成平直）').toBeGreaterThan(0)

  // T437：第 3 步求解硬断言（真发 POST → 202 + CSRF → job 面板 → 终态 E_SOLVE_MEASUREMENT 原文）
  const solveRec = (record.solve ?? {}) as Record<string, any>
  expect(solveRec.panelVisible, '第 3 步求解面板必须可见').toBe(true)
  expect(String(solveRec.group ?? ''), '求解组必须由后端派生（非空）').not.toBe('')
  expect(solveRec.curveId, '求解曲线必须自动/显式选中第 2 步保存的当前版本').toBe(v2Resp.id)
  expect((solveRec.curveOptions ?? []).map((option: any) => option.value), '求解曲线下拉必须包含刚保存的当前版本').toContain(v2Resp.id)
  expect(solveRec.buttonDisabledBeforeClick, '有当前目标曲线后「求解」按钮必须可用（不能一直禁用）').toBe(false)
  expect(solveRec.postStatus, '点求解必须由页面发 POST /api/calibration/jobs 并 202').toBe(202)
  expect(solveRec.csrf, '求解写请求必须带 X-KHAEN-CSRF').toBe(true)
  const sReq = solveRec.request ?? {}
  expect(sReq.kind, '求解请求 kind 必须是 calibration_solve').toBe('calibration_solve')
  expect(sReq.inputs?.project, '求解请求必须带 project=default').toBe('default')
  expect(sReq.inputs?.group_curves?.[solveRec.group], '求解请求 group_curves[组] 必须指向刚保存的当前曲线 id').toBe(v2Resp.id)
  expect(solveRec.jobPanelVisible, '点求解后页面必须显示 .c3-solve-job 面板（不能点了没反应）').toBe(true)
  expect(String(solveRec.jobPanelTextFinal ?? ''), '求解 job 面板必须显示后端 job id 与终态').toContain(String(solveRec.jobId))
  expect(solveRec.terminal?.status, '求解 job 必须轮询到终态（queued/running 不可当结果）').toMatch(/^(succeeded|failed|cancelled)$/)
  expect(solveRec.terminal?.errorCode, '本轮未完成有效测量：求解 job 必须以 daemon 稳定码 E_SOLVE_MEASUREMENT 失败（不伪造方案）').toBe('E_SOLVE_MEASUREMENT')
  expect(solveRec.errorVisible, '求解失败时页面必须显示 daemon 错误块（不能静默）').toBe(true)
  expect(String(solveRec.errorText ?? ''), '求解错误块必须原样显示 E_SOLVE_MEASUREMENT 和原因').toMatch(/E_SOLVE_MEASUREMENT[\s\S]*measurement/i)
  expect(solveRec.summaryVisible, '失败时不得出现求解成功摘要/伪造方案').toBe(false)
  const solveCalls = (solveRec.calls ?? []) as Array<{ method: string; path: string; status: number; csrf: boolean }>
  expect(solveCalls.some((call) => call.method === 'POST' && call.path === '/api/calibration/jobs' && call.status === 202 && call.csrf === true), '求解写请求必须带 CSRF、非 401/403 且 202').toBe(true)

  // T442：第 2 步删除当前版本 + 旧版本被提升 + 再删旧版本至空列表。
  // 旧版本记录里的 superseded_by 指向当前版本；后端若把它当作删除阻碍，DELETE 当前版本会 409 E_TARGET_CURVE_IN_USE，
  // 但默认列表又不展示被取代的旧版本，用户永远无法从界面删除更新过的目标曲线。期望删除当前版本时把旧版本提升回当前。
  const targetDeleteRec = (record.targetDelete ?? {}) as Record<string, any>
  const delIds = targetDeleteRec.ids ?? {}
  expect(delIds.v2, '删除记录里的当前版本 id 必须与 PUT 回执一致').toBe(v2Resp.id)
  expect(delIds.old, '删除记录里的旧版本 id 必须与 POST 回执一致').toBe(cResp.id)
  const delBefore = targetDeleteRec.before ?? {}
  expect(delBefore.rows, '删除前默认列表必须只有当前版本 1 行').toBe(1)
  expect(delBefore.readbackVisible, '删除前当前版本必须处于选中回读态').toBe(true)
  expect(String(delBefore.readbackText ?? ''), '删除前回读区必须显示当前版本 id').toContain(v2Resp.id)
  expect(delBefore.deleteDisabled, '删除前当前版本已选中，删除按钮必须可用').toBe(false)
  expect(delBefore.v2Get?.status, '删除前按当前版本 id 回读必须 200').toBe(200)
  expect(delBefore.v2Get?.superseded_by, '删除前当前版本 superseded_by 必须为 null').toBeNull()
  expect(delBefore.oldGet?.status, '删除前旧版本仍可回读 200').toBe(200)
  expect(delBefore.oldGet?.superseded_by, '删除前旧版本的 superseded_by 必须指向当前版本（触发 409 的前向指针）').toBe(v2Resp.id)
  const delFirst = targetDeleteRec.first ?? {}
  expect(delFirst.requestMethod, '点删除必须由页面发出 DELETE').toBe('DELETE')
  expect(delFirst.requestPath, 'DELETE 路径必须指向当前版本 id').toBe('/api/calibration/target-curves/' + v2Resp.id)
  expect(String(delFirst.requestQuery ?? ''), 'DELETE 必须带 project=default').toContain('project=default')
  expect(delFirst.csrf, '删除写请求必须带 X-KHAEN-CSRF').toBe(true)
  expect(delFirst.status, 'T442：删除有旧版本的目标曲线当前版本必须 204 并提升旧版本，不能 409 E_TARGET_CURVE_IN_USE 把界面卡死').toBe(204)
  expect(delFirst.responseErrorCode, '删除当前版本不得返回错误码').toBeNull()
  expect(delFirst.calls, '删除当前版本必须恰好发出一次带 CSRF 的 DELETE 并 204').toEqual([{ method: 'DELETE', path: '/api/calibration/target-curves/' + v2Resp.id, status: 204, csrf: true }])
  expect(delFirst.rows, '删除当前版本后旧版本必须提升为当前：列表仍有 1 行（不能空了或保留已删版本）').toBe(1)
  expect((delFirst.rowTexts ?? []).join(' '), '提升后的行必须显示旧版本名字').toContain('T437 audit target')
  expect((delFirst.rowTexts ?? []).join(' '), '提升后的行不能仍是已删的 v2 名字').not.toContain('T437 audit target v2')
  expect((delFirst.rowTexts ?? []).join(' '), '提升后的唯一行状态必须是「当前」').toContain('当前')
  expect(delFirst.errorVisible, '删除成功时不得显示 .c3-error 错误块').toBe(false)
  expect(delFirst.readbackVisible, '删除后选中必须清空：回读区隐藏').toBe(false)
  expect(delFirst.deleteDisabled, '删除后未选中任何曲线：删除按钮必须禁用').toBe(true)
  expect(String(delFirst.deleteLabel ?? ''), '删除后按钮文字恢复为「删除选中曲线」').toContain('删除选中曲线')
  expect(String(delFirst.saveLabel ?? ''), '删除后按钮恢复为「保存」').toContain('保存')
  expect(String(delFirst.saveLabel ?? ''), '删除后不能再显示「保存新版本」').not.toContain('保存新版本')
  expect(delFirst.oldGet?.status, '被提升的旧版本必须仍可回读 200').toBe(200)
  expect(delFirst.oldGet?.superseded_by, '被提升的旧版本 superseded_by 必须清空（提升回当前版本）').toBeNull()
  expect(delFirst.oldGet?.name, '被提升的旧版本名字必须保持原值').toBe('T437 audit target')
  expect(delFirst.v2Get?.status, '被删的当前版本必须 404').toBe(404)
  expect(delFirst.defaultList?.status, '删除后默认列表 GET 必须 200').toBe(200)
  expect(delFirst.defaultList?.total, '删除后默认列表必须只有被提升的旧版本 total=1').toBe(1)
  expect(delFirst.defaultList?.ids, '删除后默认列表 id 必须等于旧版本 id').toEqual([cResp.id])
  expect(delFirst.allList?.total, '删除后 include_superseded=true 也只能剩旧版本 total=1').toBe(1)
  expect(delFirst.allList?.ids, '删除后带 superseded 列表不得再含已删的 v2').toEqual([cResp.id])
  const delPromotedSelected = targetDeleteRec.promotedSelected ?? {}
  expect(delPromotedSelected.readbackVisible, '点「读取」提升后的旧版本，回读区必须可见').toBe(true)
  expect(String(delPromotedSelected.readbackText ?? ''), '回读区必须显示被提升的旧版本完整 id').toContain(cResp.id)
  expect(delPromotedSelected.deleteDisabled, '读取旧版本后删除按钮必须可用').toBe(false)
  expect((delPromotedSelected.rowTexts ?? []).join(' '), '读取旧版本后列表行仍为「当前」').toContain('当前')
  const delSecond = targetDeleteRec.second ?? {}
  expect(delSecond.requestMethod, '第二次删除旧版本必须由页面发出 DELETE').toBe('DELETE')
  expect(delSecond.requestPath, '第二次 DELETE 必须指向旧版本 id').toBe('/api/calibration/target-curves/' + cResp.id)
  expect(delSecond.csrf, '第二次删除写请求必须带 X-KHAEN-CSRF').toBe(true)
  expect(delSecond.status, '删除被提升的旧版本必须 204').toBe(204)
  expect(delSecond.calls, '第二次删除必须恰好发出一次带 CSRF 的 DELETE 并 204').toEqual([{ method: 'DELETE', path: '/api/calibration/target-curves/' + cResp.id, status: 204, csrf: true }])
  expect(delSecond.rows, '删空后已保存曲线列表必须 0 行').toBe(0)
  expect(delSecond.readbackVisible, '删空后回读区必须隐藏').toBe(false)
  expect(delSecond.deleteDisabled, '删空后删除按钮必须禁用').toBe(true)
  expect(String(delSecond.saveLabel ?? ''), '删空后保存按钮恢复为「保存」').toContain('保存')
  expect(String(delSecond.saveLabel ?? ''), '删空后不能再显示「保存新版本」').not.toContain('保存新版本')
  expect(delSecond.errorVisible, '删除旧版本成功时不得显示错误块').toBe(false)
  expect(String(delSecond.curvesText ?? ''), '删空后必须显示空列表提示「该工程还没有目标曲线。」').toContain('该工程还没有目标曲线。')
  expect(delSecond.defaultList?.total, '删空后默认列表 total=0').toBe(0)
  expect(delSecond.allList?.total, '删空后 include_superseded=true 仍 total=0').toBe(0)
  expect(delSecond.oldGet?.status, '被删的旧版本必须 404').toBe(404)
  expect(delSecond.v2Get?.status, '已删的当前版本必须仍为 404').toBe(404)

  // T443：base_id 引用 409 的 UI 反馈（具体主句 + 原文保留 + 不删数据 + 清理）
  const conflictRec = (record.baseIdConflict ?? {}) as Record<string, any>
  const conflictFixture = conflictRec.fixture ?? {}
  expect(conflictFixture.csrfPresent, 'fixture 必须能从同一登录会话拿到 CSRF').toBe(true)
  expect(conflictFixture.baseStatus, 'fixture base 曲线 API 创建必须 201').toBe(201)
  expect(conflictFixture.baseId, 'fixture base id 必须是 64 位 hex').toMatch(/^[0-9a-f]{64}$/)
  expect(conflictFixture.derivedStatus, 'fixture derived 曲线 API 创建必须 201').toBe(201)
  expect(conflictFixture.derivedId, 'fixture derived id 必须是 64 位 hex').toMatch(/^[0-9a-f]{64}$/)
  expect(conflictFixture.derivedBaseId, 'fixture derived.base_id 必须指向 base').toBe(conflictFixture.baseId)
  const conflictBefore = conflictRec.before ?? {}
  expect(conflictBefore.rows, '409 前列表必须显示 base 与 derived 两条当前曲线').toBe(2)
  expect((conflictBefore.rowTexts ?? []).join(' '), '409 前列表必须含 base 行').toContain('T443 referenced base')
  expect((conflictBefore.rowTexts ?? []).join(' '), '409 前列表必须含 derived 行').toContain('T443 derived curve')
  expect(String(conflictBefore.readbackText ?? ''), '409 前读取 base 后回读区必须显示 base id').toContain(conflictFixture.baseId)
  expect(conflictBefore.deleteDisabled, '409 前 base 已选中，删除按钮必须可用').toBe(false)
  const conflictAttempt = conflictRec.attempt ?? {}
  expect(conflictAttempt.requestMethod, '点删除必须由页面发出 DELETE').toBe('DELETE')
  expect(conflictAttempt.requestPath, 'DELETE 路径必须指向被引用的 base id').toBe('/api/calibration/target-curves/' + conflictFixture.baseId)
  expect(conflictAttempt.csrf, '删除写请求必须带 X-KHAEN-CSRF').toBe(true)
  expect(conflictAttempt.status, '被 base_id 引用的目标曲线删除必须 409（不能删掉）').toBe(409)
  expect(conflictAttempt.responseCode, 'daemon 稳定码必须是 E_TARGET_CURVE_IN_USE').toBe('E_TARGET_CURVE_IN_USE')
  expect(String(conflictAttempt.responseMessage ?? ''), 'daemon 原文必须说明被其他曲线引用').toMatch(/referenced by 1 other curve\(\)?/i)
  expect(conflictAttempt.referencedBy, 'details.referenced_by 必须只列 derived 引用者').toEqual([conflictFixture.derivedId])
  expect(conflictAttempt.calls, '点删除必须恰好发出一次带 CSRF 的 DELETE 并 409').toEqual([{ method: 'DELETE', path: '/api/calibration/target-curves/' + conflictFixture.baseId, status: 409, csrf: true }])
  expect(String(conflictAttempt.toastText ?? ''), 'T443：toast 主句必须直接说明这条目标曲线仍被引用').toContain('仍被引用')
  expect(String(conflictAttempt.toastText ?? ''), 'T443：toast 不得再显示不适用于 base_id 引用的通用「当前状态不允许该操作」').not.toContain('当前状态不允许该操作')
  expect(String(conflictAttempt.errorMain ?? ''), 'T443：内联 .c3-error 主句必须说明仍被引用').toContain('仍被引用')
  expect(String(conflictAttempt.errorMain ?? ''), 'T443：内联主句不得是通用冲突文案').not.toContain('当前状态不允许该操作')
  expect(String(conflictAttempt.errorOriginal ?? ''), '原文行必须保留 daemon code E_TARGET_CURVE_IN_USE').toContain('E_TARGET_CURVE_IN_USE')
  expect(String(conflictAttempt.errorOriginal ?? ''), '原文行必须保留 daemon message（referenced by…）').toMatch(/referenced by 1 other curve/i)
  expect(conflictAttempt.errorVisible, '409 必须显示 .c3-error 错误块（不能静默失败）').toBe(true)
  expect(String(conflictAttempt.errorText ?? ''), '错误块整体必须同时含具体主句与 daemon 原文').toMatch(/仍被引用[\s\S]*E_TARGET_CURVE_IN_USE/)
  expect(conflictAttempt.rows, '409 后列表必须仍有 2 行（base 不得被删）').toBe(2)
  expect(conflictAttempt.readbackVisible, '409 后 base 选中/回读区必须保持可见').toBe(true)
  expect(String(conflictAttempt.readbackText ?? ''), '409 后回读区必须仍显示 base id').toContain(conflictFixture.baseId)
  expect(conflictAttempt.deleteDisabled, '409 后 base 仍在且仍选中，删除按钮必须仍可用以便重试').toBe(false)
  expect(conflictAttempt.baseGet?.status, '409 后独立回读 base 必须仍 200（数据未被删）').toBe(200)
  expect(conflictAttempt.derivedGet?.status, '409 后独立回读 derived 必须仍 200').toBe(200)
  expect(conflictAttempt.derivedGet?.base_id, '独立回读 derived 的 base_id 必须仍指向 base').toBe(conflictFixture.baseId)
  expect(conflictAttempt.defaultList?.total, '409 后默认列表必须仍 total=2').toBe(2)
  expect(conflictAttempt.allList?.total, '409 后含 superseded 列表必须仍 total=2').toBe(2)
  const conflictCleanup = conflictRec.cleanup ?? {}
  expect(conflictCleanup.derivedStatus, '清理：先删 derived 必须 204').toBe(204)
  expect(conflictCleanup.baseStatus, '清理：再删 base 必须 204（解除引用后可删）').toBe(204)
  expect(conflictCleanup.list?.status, '清理后列表 GET 必须 200').toBe(200)
  expect(conflictCleanup.list?.total, '清理后目标曲线列表必须总数为 0').toBe(0)
  const conflictAfterCleanup = conflictRec.afterCleanup ?? {}
  expect(conflictAfterCleanup.rows, '清理后重载第 2 步必须 0 行').toBe(0)
  expect(String(conflictAfterCleanup.curvesText ?? ''), '清理后重载第 2 步必须显示空列表提示').toContain('该工程还没有目标曲线。')

  // T444：被取代旧版本可见性 + 历史版本清理/前向指针 409 硬断言。
  const historyRec = (record.supersededHistory ?? {}) as Record<string, any>
  const histFixture = historyRec.fixture ?? {}
  expect(histFixture.csrfPresent, 'T444 fixture 必须能从同一登录会话拿到 CSRF').toBe(true)
  expect(histFixture.v1Status, 'T444 fixture v1 POST 必须 201').toBe(201)
  expect(histFixture.v1Id, 'T444 fixture v1 id 必须是 64 位 hex').toMatch(/^[0-9a-f]{64}$/)
  expect(histFixture.v2Status, 'T444 fixture PUT v2 必须 200').toBe(200)
  expect(histFixture.v2Id, 'T444 fixture v2 id 必须是 64 位 hex').toMatch(/^[0-9a-f]{64}$/)
  expect(histFixture.v2Id, 'T444 fixture v2 id 不能等于 v1').not.toBe(histFixture.v1Id)
  expect(histFixture.v2SupersededFrom, 'T444 fixture PUT v2 回执 superseded_from 必须为 v1').toBe(histFixture.v1Id)
  expect(histFixture.v3Status, 'T444 fixture PUT v3 必须 200').toBe(200)
  expect(histFixture.v3Id, 'T444 fixture v3 id 必须是 64 位 hex').toMatch(/^[0-9a-f]{64}$/)
  expect(histFixture.v3Id, 'T444 fixture v3 id 不能等于 v2').not.toBe(histFixture.v2Id)
  expect(histFixture.v3SupersededFrom, 'T444 fixture PUT v3 回执 superseded_from 必须为 v2').toBe(histFixture.v2Id)
  const histBefore = historyRec.beforeToggle ?? {}
  expect(histBefore.toggleCount, '第 2 步曲线列表必须有「显示被取代版本」开关').toBe(1)
  expect(histBefore.toggleLabel, '开关文案必须是「显示被取代版本」').toBe('显示被取代版本')
  expect(histBefore.toggleChecked, '默认状态开关必须未勾选（列表默认只看当前版本）').toBe(false)
  expect(histBefore.rows, '默认列表只显示当前版本：v1→v2→v3 链必须只有 1 行').toBe(1)
  expect((histBefore.rowTexts ?? []).join(' '), '默认列表当前版本必须是 T444 current tip').toContain('T444 current tip')
  expect((histBefore.rowTexts ?? []).join(' '), '默认列表当前行状态必须是「当前版本」').toContain('当前版本')
  expect((histBefore.rowTexts ?? []).join(' '), '默认列表不得出现最旧被取代版本').not.toContain('T444 superseded oldest')
  expect((histBefore.rowTexts ?? []).join(' '), '默认列表不得出现中间被取代版本').not.toContain('T444 superseded middle')
  expect(histBefore.defaultList?.total, '默认 GET 列表 total 必须为 1').toBe(1)
  expect(histBefore.defaultList?.ids, '默认 GET 列表只含当前版本 v3').toEqual([histFixture.v3Id])
  expect(histBefore.allList?.total, 'include_superseded=true 的 GET 必须能读到 v1/v2/v3 共 3 条').toBe(3)
  expect(histBefore.allList?.ids, '含 superseded 的 GET 必须包含 v1/v2/v3').toEqual(expect.arrayContaining([histFixture.v1Id, histFixture.v2Id, histFixture.v3Id]))
  const histAfter = historyRec.afterToggle ?? {}
  expect(String(histAfter.requestQuery ?? ''), '勾选开关必须由页面发 GET target-curves 且带 include_superseded=true').toContain('include_superseded=true')
  expect(String(histAfter.requestQuery ?? ''), '勾选开关的 GET 必须仍带 project=default').toContain('project=default')
  expect(histAfter.getStatus, '勾选开关后 GET 必须 200').toBe(200)
  expect(histAfter.calls, '勾选开关必须由页面发出 GET 且 200').toContain(200)
  expect(histAfter.rows, '勾选「显示被取代版本」后列表必须显示 3 行（v1/v2 旧版 + v3 当前）').toBe(3)
  const histRows = (histAfter.rowTexts ?? []) as string[]
  expect(histRows.some((text) => text.includes('T444 superseded oldest') && text.includes('已被取代')), '列表必须显示最旧版本 v1 且标记「已被取代」').toBe(true)
  expect(histRows.some((text) => text.includes('T444 superseded middle') && text.includes('已被取代')), '列表必须显示中间版本 v2 且标记「已被取代」').toBe(true)
  expect(histRows.some((text) => text.includes('T444 current tip') && text.includes('当前版本')), '列表必须仍显示当前版本 v3 且标记「当前版本」').toBe(true)
  expect(histAfter.defaultList?.total, '打开开关不影响默认 GET 列表仍 total=1').toBe(1)
  expect(histAfter.allList?.total, '打开开关后独立 GET include_superseded=true 仍 total=3').toBe(3)
  const histSelected = historyRec.middleSelected ?? {}
  expect(histSelected.readbackVisible, '点中间版本 v2 的「读取」后回读区必须可见').toBe(true)
  expect(String(histSelected.readbackText ?? ''), '回读区必须显示中间版本 v2 的完整 id').toContain(histFixture.v2Id)
  expect(histSelected.deleteDisabled, '选中中间版本 v2 后删除按钮必须可用').toBe(false)
  const histAttempt = historyRec.middleAttempt ?? {}
  expect(histAttempt.requestMethod, '点删除必须由页面发出 DELETE').toBe('DELETE')
  expect(histAttempt.requestPath, 'DELETE 路径必须指向中间版本 v2').toBe('/api/calibration/target-curves/' + histFixture.v2Id)
  expect(histAttempt.csrf, '删除历史中间版本的写请求必须带 X-KHAEN-CSRF').toBe(true)
  expect(histAttempt.status, '删除仍有前驱 v1 指向的历史中间版本必须 409（不能删掉）').toBe(409)
  expect(histAttempt.responseCode, 'daemon 稳定码必须是 E_TARGET_CURVE_IN_USE').toBe('E_TARGET_CURVE_IN_USE')
  expect(String(histAttempt.responseMessage ?? ''), 'daemon 原文必须说明被其他曲线引用').toMatch(/referenced by 1 other curve/i)
  expect(histAttempt.referencedBy, 'details.referenced_by 必须只列前驱 v1').toEqual([histFixture.v1Id])
  expect(histAttempt.calls, '删除历史中间版本必须恰好发出一次带 CSRF 的 DELETE 并 409').toEqual([{ method: 'DELETE', path: '/api/calibration/target-curves/' + histFixture.v2Id, status: 409, csrf: true }])
  expect(String(histAttempt.toastText ?? ''), '409 toast 主句必须直接说明目标曲线仍被引用').toContain('仍被引用')
  expect(String(histAttempt.errorMain ?? ''), '409 内联主句必须直接说明目标曲线仍被引用').toContain('仍被引用')
  expect(String(histAttempt.errorMain ?? ''), '409 内联主句不能再是通用「当前状态不允许该操作」').not.toContain('当前状态不允许该操作')
  expect(String(histAttempt.errorOriginal ?? ''), '原文行必须保留 daemon code E_TARGET_CURVE_IN_USE').toContain('E_TARGET_CURVE_IN_USE')
  expect(String(histAttempt.errorOriginal ?? ''), '原文行必须保留 daemon message（referenced by…）').toMatch(/referenced by 1 other curve/i)
  expect(histAttempt.rows, '409 后历史链必须仍有 3 行（中间版本不得被删）').toBe(3)
  expect(histAttempt.readbackVisible, '409 后 v2 选中/回读区必须保持可见').toBe(true)
  expect(String(histAttempt.readbackText ?? ''), '409 后回读区必须仍显示 v2 id').toContain(histFixture.v2Id)
  expect(histAttempt.deleteDisabled, '409 后 v2 仍在且仍选中，删除按钮必须仍可用以便重试').toBe(false)
  expect(histAttempt.v1Get?.status, '409 后 v1 必须仍 200').toBe(200)
  expect(histAttempt.v2Get?.status, '409 后 v2 必须仍 200（数据未被删）').toBe(200)
  expect(histAttempt.v3Get?.status, '409 后 v3 必须仍 200').toBe(200)
  expect(histAttempt.v1Get?.superseded_by, '409 后 v1.superseded_by 必须仍指向 v2').toBe(histFixture.v2Id)
  expect(histAttempt.v2Get?.superseded_by, '409 后 v2.superseded_by 必须仍指向 v3').toBe(histFixture.v3Id)
  expect(histAttempt.v3Get?.superseded_by, '409 后 v3 必须仍是当前版本（superseded_by=null）').toBeNull()
  const histDelOld = historyRec.deleteOldest ?? {}
  expect(histDelOld.requestMethod, '删除最旧版本 v1 必须由页面发出 DELETE').toBe('DELETE')
  expect(histDelOld.requestPath, '删除最旧版本路径必须指向 v1').toBe('/api/calibration/target-curves/' + histFixture.v1Id)
  expect(histDelOld.csrf, '删除最旧版本写请求必须带 X-KHAEN-CSRF').toBe(true)
  expect(histDelOld.status, '删除最旧被取代版本 v1（无前驱指向它）必须 204').toBe(204)
  expect(histDelOld.calls, '删除 v1 必须恰好发出一次带 CSRF 的 DELETE 并 204').toEqual([{ method: 'DELETE', path: '/api/calibration/target-curves/' + histFixture.v1Id, status: 204, csrf: true }])
  expect(histDelOld.rows, '删 v1 后列表必须还剩 v2/v3 两行').toBe(2)
  expect((histDelOld.rowTexts ?? []).join(' '), '删 v1 后旧版 v2 行必须仍在且标「已被取代」').toMatch(/T444 superseded middle[\s\S]*已被取代/)
  expect((histDelOld.rowTexts ?? []).join(' '), '删 v1 后当前 v3 行必须仍在').toContain('T444 current tip')
  expect((histDelOld.rowTexts ?? []).join(' '), '删 v1 后最旧行必须消失').not.toContain('T444 superseded oldest')
  expect(histDelOld.allList?.total, '删 v1 后独立 include_superseded=true 列表必须 total=2').toBe(2)
  expect(histDelOld.allList?.ids, '删 v1 后独立列表只含 v2/v3').toEqual(expect.arrayContaining([histFixture.v2Id, histFixture.v3Id]))
  expect(histDelOld.v1Get?.status, '删 v1 后 GET v1 必须 404').toBe(404)
  expect(histDelOld.v2Get?.status, '删 v1 后 v2 仍 200（未被连带删除）').toBe(200)
  expect(histDelOld.v2Get?.superseded_by, '删 v1 后 v2 仍标 superseded_by=v3').toBe(histFixture.v3Id)
  expect(histDelOld.readbackVisible, '删 v1 后回读区必须隐藏').toBe(false)
  expect(histDelOld.deleteDisabled, '删 v1 后未选中任何曲线，删除按钮必须禁用').toBe(true)
  expect(histDelOld.errorVisible, '删 v1 成功后不显示错误块').toBe(false)
  const histDelMid = historyRec.deleteMiddle ?? {}
  expect(histDelMid.requestMethod, '删除剩余旧版 v2 必须由页面发出 DELETE').toBe('DELETE')
  expect(histDelMid.requestPath, '删除 v2 路径必须指向 v2').toBe('/api/calibration/target-curves/' + histFixture.v2Id)
  expect(histDelMid.csrf, '删除 v2 写请求必须带 X-KHAEN-CSRF').toBe(true)
  expect(histDelMid.status, 'v1 已删后 v2 无前驱指向它，删除旧版 v2 必须 204').toBe(204)
  expect(histDelMid.calls, '删除 v2 必须恰好发出一次带 CSRF 的 DELETE 并 204').toEqual([{ method: 'DELETE', path: '/api/calibration/target-curves/' + histFixture.v2Id, status: 204, csrf: true }])
  expect(histDelMid.rows, '删 v2 后列表必须只剩当前版本 v3 一行').toBe(1)
  expect((histDelMid.rowTexts ?? []).join(' '), '唯一行必须是 T444 current tip 且为「当前版本」').toMatch(/T444 current tip[\s\S]*当前版本/)
  expect((histDelMid.rowTexts ?? []).join(' '), '删 v2 后不得再出现被取代行').not.toContain('已被取代')
  expect(histDelMid.allList?.total, '删 v2 后独立 include_superseded=true 列表必须 total=1').toBe(1)
  expect(histDelMid.allList?.ids, '删 v2 后独立列表只含 v3').toEqual([histFixture.v3Id])
  expect(histDelMid.v1Get?.status, '删 v2 后 GET v1 仍 404').toBe(404)
  expect(histDelMid.v2Get?.status, '删 v2 后 GET v2 必须 404').toBe(404)
  expect(histDelMid.v3Get?.status, '删 v2 后当前 v3 仍 200').toBe(200)
  expect(histDelMid.v3Get?.superseded_by, '删 v2 后 v3 必须仍是当前版本').toBeNull()
  const histDelTip = historyRec.deleteTip ?? {}
  expect(histDelTip.requestMethod, '删除当前版本 v3 必须由页面发出 DELETE').toBe('DELETE')
  expect(histDelTip.requestPath, '删除当前版本路径必须指向 v3').toBe('/api/calibration/target-curves/' + histFixture.v3Id)
  expect(histDelTip.csrf, '删除当前版本写请求必须带 X-KHAEN-CSRF').toBe(true)
  expect(histDelTip.status, '无前驱时删除当前版本 v3 必须 204').toBe(204)
  expect(histDelTip.calls, '删除 v3 必须恰好发出一次带 CSRF 的 DELETE 并 204').toEqual([{ method: 'DELETE', path: '/api/calibration/target-curves/' + histFixture.v3Id, status: 204, csrf: true }])
  expect(histDelTip.rows, '删 v3 后已保存曲线列表必须 0 行').toBe(0)
  expect(String(histDelTip.curvesText ?? ''), '删空后必须显示空列表提示「该工程还没有目标曲线。」').toContain('该工程还没有目标曲线。')
  expect(histDelTip.allList?.total, '删空后独立 include_superseded=true 列表必须 total=0').toBe(0)
  expect(histDelTip.allList?.ids, '删空后独立列表必须为空').toEqual([])
  expect(histDelTip.defaultList?.total, '删空后默认列表必须 total=0').toBe(0)
  expect(histDelTip.v1Get?.status, '删空后 GET v1 必须 404').toBe(404)
  expect(histDelTip.v2Get?.status, '删空后 GET v2 必须 404').toBe(404)
  expect(histDelTip.v3Get?.status, '删空后 GET v3 必须 404').toBe(404)
  expect(histDelTip.readbackVisible, '删空后回读区必须隐藏').toBe(false)
  expect(histDelTip.deleteDisabled, '删空后删除按钮必须禁用').toBe(true)

  // T445：读取被取代旧版后保存 —— 专用按钮/提示 + POST 新建（不是 PUT）硬断言。
  const saveRec = (record.supersededSave ?? {}) as Record<string, any>
  const saveFix = saveRec.fixture ?? {}
  expect(saveFix.csrfPresent, 'T445 fixture 必须能从同一登录会话拿到 CSRF').toBe(true)
  expect(saveFix.oldStatus, 'T445 fixture 旧版 POST 必须 201').toBe(201)
  expect(saveFix.oldId, 'T445 fixture 旧版 id 必须是 64 位 hex').toMatch(/^[0-9a-f]{64}$/)
  expect(saveFix.currentStatus, 'T445 fixture PUT 当前版本必须 200').toBe(200)
  expect(saveFix.currentId, 'T445 fixture 当前版本 id 必须是 64 位 hex').toMatch(/^[0-9a-f]{64}$/)
  expect(saveFix.currentId, 'T445 fixture 当前版本 id 不能等于旧版').not.toBe(saveFix.oldId)
  expect(saveFix.currentSupersededFrom, 'T445 fixture 当前版本 superseded_from 必须为旧版').toBe(saveFix.oldId)
  const saveBefore = saveRec.before ?? {}
  expect(String(saveBefore.beforeSelectSaveLabel ?? ''), '未读取旧版前保存按钮仍应是普通「保存」').toBe('保存')
  expect(saveBefore.beforeSelectNoticeVisible, '未读取旧版前不应显示旧版提示').toBe(false)
  expect(String(saveBefore.readbackText ?? ''), '读取旧版后回读区必须显示旧版完整 id').toContain(saveFix.oldId)
  expect(String(saveBefore.nameValue ?? ''), '读取旧版后名称输入必须回填旧版名称').toBe('T445 draft source')
  expect(String(saveBefore.saveLabel ?? ''), 'T445：读取已被取代旧版后保存按钮必须改为「另存为新曲线」').toContain('另存为新曲线')
  expect(saveBefore.noticeVisible, 'T445：读取已被取代旧版后必须显示明确提示（不能静默当普通保存）').toBe(true)
  expect(String(saveBefore.noticeText ?? ''), '提示必须说明正在查看旧版本、保存会创建新当前曲线且不修改当前版本/不恢复链').toMatch(/已被取代的旧版本[\s\S]*创建一条新的当前曲线[\s\S]*不会修改当前版本[\s\S]*不会恢复版本链/)
  const saveAttempt = saveRec.attempt ?? {}
  expect(saveAttempt.requestMethod, 'T445：读取旧版后点保存必须发 POST（新建），不能发 PUT').toBe('POST')
  expect(saveAttempt.requestPath, 'T445：保存必须 POST 到 /api/calibration/target-curves').toBe('/api/calibration/target-curves')
  expect(String(saveAttempt.requestQuery ?? ''), 'T445：保存 POST 不应把旧版 id 塞进 query').toBe('')
  expect(saveAttempt.csrf, 'T445：保存 POST 必须带 X-KHAEN-CSRF').toBe(true)
  expect(saveAttempt.status, 'T445：保存唯一新当前曲线必须 201').toBe(201)
  expect(String(saveAttempt.requestName ?? ''), 'T445：改名必须进入 POST 请求体').toBe('T445 draft saved copy')
  expect(saveAttempt.requestProject, 'T445：POST 请求必须带 project=default').toBe('default')
  expect(saveAttempt.requestPoints, 'T445：POST 请求必须带原始 17 个点（读旧版不重采样/不丢点）').toBe(17)
  expect(saveAttempt.responseId, 'T445：POST 回执必须给出新的 64 位 hex id').toMatch(/^[0-9a-f]{64}$/)
  expect(saveAttempt.responseId, 'T445：新曲线 id 不能等于旧版 id').not.toBe(saveFix.oldId)
  expect(saveAttempt.responseId, 'T445：新曲线 id 不能等于原当前版本 id').not.toBe(saveFix.currentId)
  expect(saveAttempt.responseName, 'T445：回执 name 必须为改名后的新名字').toBe('T445 draft saved copy')
  expect(saveAttempt.responseSupersededBy, 'T445：新曲线自身 superseded_by 必须为 null（是一条新的当前曲线）').toBeNull()
  expect(saveAttempt.calls, 'T445：点保存只能发出一次带 CSRF 的 POST 201；不得 PUT/PATCH').toEqual([{ method: 'POST', path: '/api/calibration/target-curves', status: 201, csrf: true }])
  expect(String(saveAttempt.toastText ?? ''), 'T445：保存成功提示应显示新曲线 id/17 点').toMatch(/已保存曲线[\s\S]*17/)
  expect(saveAttempt.noticeVisible, 'T445：保存为新当前曲线后旧版提示必须消失').toBe(false)
  expect(String(saveAttempt.saveLabel ?? ''), 'T445：保存后选中的是新当前版本，按钮应变为「保存新版本」').toContain('保存新版本')
  expect(String(saveAttempt.readbackText ?? ''), 'T445：保存后回读区必须显示新曲线 id').toContain(String(saveAttempt.responseId ?? ''))
  expect(saveAttempt.rows, 'T445：保存后（开关仍勾选）列表应为 3 行：旧版 v1、原当前 v2、新当前副本').toBe(3)
  expect((saveAttempt.rowTexts ?? []).join(' '), 'T445：列表中旧版 v1 必须仍在且仍标「已被取代」').toMatch(/T445 draft source[\s\S]*已被取代/)
  expect((saveAttempt.rowTexts ?? []).join(' '), 'T445：原当前 v2 必须仍在且仍为「当前版本」').toMatch(/T445 draft current[\s\S]*当前版本/)
  expect((saveAttempt.rowTexts ?? []).join(' '), 'T445：新副本必须出现在列表且为「当前版本」').toMatch(/T445 draft saved copy[\s\S]*当前版本/)
  expect(saveAttempt.allList?.total, 'T445：独立 include_superseded=true 列表必须 total=3').toBe(3)
  expect(saveAttempt.allList?.ids, 'T445：含 superseded 列表必须同时含 v1、v2、新副本').toEqual(expect.arrayContaining([saveFix.oldId, saveFix.currentId, saveAttempt.responseId]))
  expect(saveAttempt.defaultList?.total, 'T445：独立默认列表（不含旧版）必须 total=2（原当前 + 新当前副本）').toBe(2)
  expect(saveAttempt.defaultList?.ids, 'T445：默认列表 id 必须为原当前 v2 + 新副本').toEqual(expect.arrayContaining([saveFix.currentId, saveAttempt.responseId]))
  const saveAfter = saveRec.after ?? {}
  expect(saveAfter.oldGet?.status, 'T445：保存后独立 GET 旧版 v1 必须仍 200（没被修改/删除）').toBe(200)
  expect(saveAfter.oldGet?.name, 'T445：保存后旧版 v1 名称必须保持原值（没被 PUT 改名）').toBe('T445 draft source')
  expect(saveAfter.oldGet?.superseded_by, 'T445：保存后旧版 v1 仍指向原当前 v2（版本链不恢复）').toBe(saveFix.currentId)
  expect(saveAfter.currentGet?.status, 'T445：保存后独立 GET 原当前 v2 必须仍 200').toBe(200)
  expect(saveAfter.currentGet?.name, 'T445：原当前 v2 名称必须保持「T445 draft current」（没被覆盖）').toBe('T445 draft current')
  expect(saveAfter.currentGet?.superseded_by, 'T445：原当前 v2 仍为当前版本').toBeNull()
  expect(saveAfter.copyGet?.status, 'T445：保存后独立 GET 新副本必须 200').toBe(200)
  expect(saveAfter.copyGet?.name, 'T445：新副本 name 必须为改名后的值').toBe('T445 draft saved copy')
  expect(saveAfter.copyGet?.superseded_by, 'T445：新副本 detail 的 superseded_by 必须为 null').toBeNull()
  expect(saveAfter.copyGet?.base_id, 'T445：另存新曲线不得悄悄写 base_id 改动请求').toBeNull()
  // T446：同组两条当前曲线时的第 3 步求解选择 + T444/T445 新控件英文/390×844 移动端。
  const multiRec = (saveRec.multiCurrentSolve ?? {}) as Record<string, any>
  const multiOptions = (multiRec.options ?? []) as Array<{ value: string; text: string }>
  expect(multiOptions.length, '求解曲线下拉必须是一个占位 option + 两条当前版本').toBe(3)
  expect(multiOptions[0]?.value, '求解下拉第一个 option 必须是占位空值（先选择…）').toBe('')
  expect(multiOptions.slice(1).map((option) => option.value), '求解下拉必须同时包含原当前版本与新副本').toEqual(expect.arrayContaining([saveFix.currentId, saveAttempt.responseId]))
  expect(multiOptions.slice(1).map((option) => option.value), '求解下拉只能有两条当前版本').toHaveLength(2)
  expect(multiOptions.some((option) => option.value === saveFix.oldId), '被取代旧版即使显示在列表中也绝不能进入求解下拉').toBe(false)
  const multiOptionTexts = (multiOptions.slice(1).map((option) => option.text) ?? []).join(' ')
  expect(multiOptionTexts, '求解下拉文案必须含原当前版本名').toContain('T445 draft current')
  expect(multiOptionTexts, '求解下拉文案必须含另存的新副本名').toContain('T445 draft saved copy')
  expect(String(multiRec.group ?? ''), '求解组必须与第 2 步曲线组一致').toBe(curveRec.group)
  expect(multiRec.initialValue, 'T446：保存新当前副本后第 3 步必须默认选中刚保存的新副本（不能停留在保存前自动补上的旧当前版本）').toBe(saveAttempt.responseId)
  expect(multiRec.initialButtonDisabled, '默认已选中刚保存的当前曲线时求解按钮必须可用').toBe(false)
  expect(multiRec.initialWarningVisible, '已选中曲线时不应显示「先选择目标曲线」警告').toBe(false)
  const selOriginal = multiRec.afterSelectOriginal ?? {}
  expect(selOriginal.value, 'T446：下拉显式切到原当前版本后选择值必须随之改变').toBe(saveFix.currentId)
  expect(selOriginal.buttonDisabled, '选择原当前版本后求解按钮必须可用').toBe(false)
  expect(selOriginal.warningVisible, '选择原当前版本后不应显示未选警告').toBe(false)
  // T447：第 3 步显式选原当前 → 去第 4 步看对比 → 回第 3 步，选择不得被重置成第 2 步的当前草案（新副本）。
  const rt447 = multiRec.afterStepRoundtrip ?? {}
  expect(rt447.value, 'T447：第 3 步显式选原当前后，切到第 4 步再回第 3 步，求解选择必须仍是原当前（不得被重置回第 2 步当前草案）').toBe(saveFix.currentId)
  expect(rt447.buttonDisabled, 'T447：往返后所选原当前仍是有效候选，求解按钮必须可用').toBe(false)
  expect(rt447.warningVisible, 'T447：往返后已有有效选择，不应显示未选警告').toBe(false)
  expect(rt447.panelVisible, 'T447：回到第 3 步后求解面板必须可见').toBe(true)
  const rtOptions = (rt447.options ?? []) as Array<{ value: string; text: string }>
  expect(rtOptions.length, 'T447：往返后求解下拉仍是占位 + 两条当前版本').toBe(3)
  expect(rtOptions.map((option) => option.value), 'T447：往返后求解下拉仍含原当前与副本、不含旧版').toEqual(expect.arrayContaining([saveFix.currentId, saveAttempt.responseId]))
  expect(rtOptions.some((option) => option.value === saveFix.oldId), 'T447：往返后下拉仍不得出现被取代旧版').toBe(false)
  expect(rt447.writes, 'T447：步骤往返只允许读 compare，不得发任何写请求').toEqual([])
  const selCopy = multiRec.afterSelectCopy ?? {}
  expect(selCopy.value, 'T446：再切回新副本后选择值必须为副本 id').toBe(saveAttempt.responseId)
  expect(selCopy.buttonDisabled, '选择新副本后求解按钮必须可用').toBe(false)
  expect(selCopy.warningVisible, '选择新副本后不应显示未选警告').toBe(false)
  expect(multiRec.finalValue, 'T446：最终选择必须保持新副本').toBe(saveAttempt.responseId)
  expect(multiRec.writes, 'T446：第 3 步只切换求解下拉/查看，不得发任何写请求（不替用户触发求解）').toEqual([])
  const mob = (saveRec.mobileEnglish ?? {}) as Record<string, any>
  expect(mob.htmlLang, '移动端英文页 <html lang> 必须为 en-US').toBe('en-US')
  expect(mob.stored, '移动端英文页 localStorage[khaen.locale] 必须为 en-US').toBe('en-US')
  expect(mob.defaultRows, '英文移动端默认列表必须有 2 条当前版本（原当前+新副本）').toBe(2)
  expect(String(mob.toggleLabel ?? ''), '英文开关文案必须是 Show superseded versions').toBe('Show superseded versions')
  expect(mob.toggleChecked, '英文移动端默认开关必须未勾选').toBe(false)
  expect(mob.toggledRows, '英文移动端勾选后列表必须显示 3 行（含已被取代旧版）').toBe(3)
  expect(String(mob.curvesTitle ?? ''), '英文已保存曲线标题必须是 Saved curves').toBe('Saved curves')
  expect(mob.noticeVisible, '英文移动端读取旧版后必须显示另存提示').toBe(true)
  expect(mob.noticeRole, '英文移动端旧版提示必须有 role=status（读屏可感知）').toBe('status')
  expect(String(mob.noticeText ?? ''), '英文提示必须说明查看旧版、保存创建新当前曲线、不改当前版本/不恢复链').toMatch(/superseded version[\s\S]*creates a new current curve[\s\S]*does not modify the current version[\s\S]*restore the version chain/i)
  expect(String(mob.saveLabel ?? ''), '英文移动端读取旧版后保存按钮必须是 Save as new curve').toBe('Save as new curve')
  const mobLayout = (mob.layout ?? {}) as Record<string, any>
  expect(mobLayout.scrollWidth, 'T446：390×844 英文下文档不得横向溢出').toBeLessThanOrEqual(Number(mobLayout.clientWidth ?? 0))
  expect(mobLayout.offenders, 'T446：T444/T445 新控件不得被水平裁到视口外').toEqual([])
  expect(Number(mobLayout.tableScroller?.scrollWidth ?? 0), 'T446：宽曲线表必须在自身横向滚动容器内可滚（不撑破文档）').toBeGreaterThan(Number(mobLayout.tableScroller?.clientWidth ?? 0))
  expect(mobLayout.noticeInViewport, 'T446：滚动到旧版提示后提示必须完整落在 390×844 视口内').toBe(true)
  expect(mob.errors?.pageErrors, '英文移动端页面 pageerror 必须为 0').toEqual([])
  expect(mob.errors?.consoleErrors, '英文移动端页面 console.error 必须为 0').toEqual([])
  const saveCleanup = saveRec.cleanup ?? {}
  expect(saveCleanup.statuses, 'T445 清理：按副本、旧版、原当前顺序 API 删除必须均 204').toEqual({ copy: 204, old: 204, current: 204 })
  const saveCleanupAfter = saveCleanup.afterReload ?? {}
  expect(saveCleanupAfter.rows, 'T445 清理后重载第 2 步必须 0 行').toBe(0)
  expect(saveCleanupAfter.defaultList?.total, 'T445 清理后默认列表必须 total=0').toBe(0)
  expect(saveCleanupAfter.allList?.total, 'T445 清理后含 superseded 列表必须 total=0').toBe(0)

    // T448：最大提升本地校验错误在新建/读取替换草稿后必须清除（不能把旧错误留在新草稿上）。
    const resetRec = (record.curveDraftReset ?? {}) as Record<string, any>
    const resetFix = resetRec.fixture ?? {}
    expect(resetFix.status, 'T448 fixture 曲线必须能通过 API 创建（201）').toBe(201)
    expect(resetFix.id, 'T448 fixture 曲线 id 必须是 64 位 hex').toMatch(/^[0-9a-f]{64}$/)
    expect(resetFix.maxBoostDb, 'T448 fixture 曲线最大提升必须是 12 dB').toBe(12)
    const rBefore = resetRec.before ?? {}
    expect(rBefore.localErrorVisible, 'T448：初始状态不应有本地校验错误块').toBe(false)
    expect(rBefore.inlineInvalidVisible, 'T448：初始状态不应有 inline 最大提升错误').toBe(false)
    const rInvalidInput = resetRec.afterInvalidInput ?? {}
    expect(rInvalidInput.maxBoostText, 'T448：输入 25 后最大提升输入框必须保留用户字面值').toBe('25')
    expect(rInvalidInput.ariaInvalid, 'T448：超范围时最大提升输入必须 aria-invalid=true').toBe('true')
    expect(rInvalidInput.inlineInvalidVisible, 'T448：输入 25 后 inline 最大提升错误必须可见').toBe(true)
    expect(String(rInvalidInput.inlineInvalidText ?? ''), 'T448：inline 错误必须给出 25 与 0…18 范围（不静默裁剪）').toMatch(/最大提升 25(?:\.00)? dB 超出 0…18/)
    expect(rInvalidInput.localErrorVisible, 'T448：只输入非法值还没点保存时，不应显示保存错误块 curve-local-error').toBe(false)
    const rBlocked = resetRec.afterBlockedSave ?? {}
    expect(rBlocked.localErrorVisible, 'T448：点保存被本地校验拦住后必须显示 curve-local-error（不能静默）').toBe(true)
    expect(String(rBlocked.localErrorText ?? ''), 'T448：curve-local-error 必须显示超范围原文').toMatch(/最大提升 25(?:\.00)? dB 超出 0…18/)
    expect(rBlocked.writes, 'T448：本地校验拦住保存时不得发出任何写请求').toEqual([])
    expect((rBlocked.toastTexts ?? []).some((text: string) => text.includes('最大提升')), 'T448：被本地校验拦住时 toast 必须提示最大提升错误').toBe(true)
    const rNew = resetRec.afterNewCurve ?? {}
    expect(rNew.maxBoostText, 'T448：点「新建曲线」后最大提升输入必须回到默认 6').toBe('6')
    expect(rNew.inlineInvalidVisible, 'T448：新建曲线后 inline 最大提升错误必须消失').toBe(false)
    expect(rNew.localErrorVisible, 'T448：点「新建曲线」替换草稿后，旧的本地校验错误提示必须消失（不能残留）').toBe(false)
    expect(rNew.errorBlocks, 'T448：新建曲线后页面上不应残留任何 .c3-error').toBe(0)
    expect(rNew.writes, 'T448：点「新建曲线」不得发写请求').toEqual([])
    const rBad = resetRec.afterInvalidTextSave ?? {}
    expect(rBad.localErrorVisible, 'T448：输入非数字 abc 保存被拦住后必须显示 curve-local-error').toBe(true)
    expect(String(rBad.localErrorText ?? ''), 'T448：非数字错误主句必须是「最大提升必须是 0…18 之间的数字」').toContain('最大提升必须是 0…18 之间的数字')
    expect(rBad.writes, 'T448：非数字最大提升被本地校验拦住时不得发写请求').toEqual([])
    const rLoad = resetRec.afterLoadSaved ?? {}
    expect(rLoad.maxBoostText, 'T448：读取已保存曲线后最大提升必须回填服务端值 12').toBe('12')
    expect(rLoad.nameValue, 'T448：读取已保存曲线后名称必须回填 T448 saved curve').toBe('T448 saved curve')
    expect(rLoad.inlineInvalidVisible, 'T448：读取合法曲线后 inline 最大提升错误必须消失').toBe(false)
    expect(rLoad.localErrorVisible, 'T448：点「读取」已保存曲线替换草稿后，旧的本地校验错误提示必须消失（不能残留）').toBe(false)
    expect(rLoad.errorBlocks, 'T448：读取合法曲线后页面上不应残留任何 .c3-error').toBe(0)
    expect(rLoad.writes, 'T448：读取曲线只应 GET/本地更新，不得发写请求').toEqual([])
    expect(String(rLoad.readbackText ?? ''), 'T448：读取后回读区必须显示 T448 fixture 完整 id').toContain(resetFix.id)
    const rFix = resetRec.afterManualFix ?? {}
    expect(rFix.maxBoostText, 'T448：手动改回合法值 9 后输入框保持 9').toBe('9')
    expect(rFix.inlineInvalidVisible, 'T448：手动改回合法值后 inline 错误必须消失').toBe(false)
    expect(rFix.localErrorVisible, 'T448：手动改回合法值后 curve-local-error 也必须消失（既有 onMaxBoostInput 行为）').toBe(false)
    expect(rFix.errorBlocks, 'T448：手动改回合法值后不应残留 .c3-error').toBe(0)
    expect(rFix.writes, 'T448：手动修改最大提升本身不得发写请求').toEqual([])
    const resetCleanup = resetRec.cleanup ?? {}
    expect(resetCleanup.status, 'T448 清理：API 删除 fixture 曲线必须 204').toBe(204)
    expect(resetCleanup.afterReload?.rows, 'T448 清理：重载第 2 步必须 0 行').toBe(0)

    // T450：求解创建失败保留 daemon 原始 code+message；换曲线后旧错误消失且不发额外请求。
    const sfRec = (record.solveFeedback ?? {}) as Record<string, any>
    const sfFix = sfRec.fixtures ?? []
    expect(sfFix.length, 'T450：两条求解 fixture 曲线都必须通过 API 创建').toBe(2)
    for (const f of sfFix) {
      expect(f.status, 'T450：fixture 曲线创建必须 201').toBe(201)
      expect(f.id, 'T450：fixture 曲线 id 必须是 64 位 hex').toMatch(/^[0-9a-f]{64}$/)
    }
    expect(sfRec.buttonDisabled, 'T450：已选曲线且无活动 job 时求解按钮必须可用').toBe(false)
    expect(sfRec.request?.method, 'T450：点求解必须发出 POST').toBe('POST')
    expect(sfRec.request?.path, 'T450：求解 POST 路径必须是 /api/calibration/jobs').toBe('/api/calibration/jobs')
    expect(sfRec.request?.csrf, 'T450：求解 POST 必须带 X-KHAEN-CSRF').toBe(true)
    expect(String(sfRec.request?.body ?? ''), 'T450：求解 POST 仍必须是真实 calibration_solve 请求体').toContain('"kind":"calibration_solve"')
    expect(sfRec.response?.status, 'T450：页面必须走 409 失败分支（响应由一次性路由注入）').toBe(409)
    expect(sfRec.errorVisible, 'T450：求解创建失败后必须显示可见错误块').toBe(true)
    expect(sfRec.errorBlocks, 'T450：同一次 409 失败只能显示一个错误块（原先本地主句 + jobError 原文重复两遍）').toBe(1)
    expect(sfRec.errorRoleAlert, 'T450：求解创建失败错误块必须 role=alert').toBe(1)
    expect(String(sfRec.errorText ?? ''), 'T450：错误块必须显示 daemon 原始 code（switch_busy）').toContain('switch_busy')
    expect(String(sfRec.errorText ?? ''), 'T450：错误块必须显示 daemon 原始 message（不能只剩泛化主句）').toContain('another calibration job is active: job-t450-fixture')
    expect(String(sfRec.originalText ?? ''), 'T450：第二条原文行必须是 code · message 原样').toMatch(/switch_busy\s*·\s*another calibration job is active: job-t450-fixture/)
    expect(sfRec.jobPanelBeforeSwitch, 'T450：同步 409 失败不应生成假求解 job 面板').toBe(0)
    expect(sfRec.postCount, 'T450：整个失败场景只应点击求解并发出一次 POST').toBe(1)
    expect(sfRec.afterSwitch?.curveId, 'T450：换曲线后下拉必须真的切到第二条 fixture').toBe(sfFix[1]?.id)
    expect(sfRec.afterSwitch?.errorCount, 'T450：换曲线后旧求解错误（本地主句与 jobError 原文）必须全部消失，不能残留').toBe(0)
    expect(sfRec.afterSwitch?.errorTexts, 'T450：换曲线后页面上不应残留任何 role=alert 错误块').toEqual([])
    expect(sfRec.afterSwitch?.jobPanel, 'T450：换曲线后旧 job 面板/结果也不能残留').toBe(0)
    expect(sfRec.afterSwitch?.postCount, 'T450：换曲线只改本地选择，不应自动再发求解 POST').toBe(sfRec.afterSwitch?.postBeforeSwitch)
    expect(sfRec.cleanup?.statuses, 'T450 清理：两条 fixture 曲线 API 删除必须均 204').toEqual({ a: 204, b: 204 })
    expect(sfRec.cleanup?.afterReloadRows, 'T450 清理：重载第 2 步必须 0 行').toBe(0)
    // T452：第 1 步测量创建 409 失败只显示一份统一错误块；改草稿清旧错；再次开始进入新 job 后旧错消失。
    const mfRec = (record.measureFeedback ?? {}) as Record<string, any>
    expect(mfRec.before?.errorBlocks, 'T452：初始第 1 步不应有错误块').toBe(0)
    expect(mfRec.request?.method, 'T452：点开始测量必须发出 POST').toBe('POST')
    expect(mfRec.request?.path, 'T452：测量创建 POST 路径必须是 /api/calibration/jobs').toBe('/api/calibration/jobs')
    expect(mfRec.request?.csrf, 'T452：测量创建 POST 必须带 X-KHAEN-CSRF').toBe(true)
    expect(String(mfRec.request?.body ?? ''), 'T452：测量创建请求仍必须是真实 single_point_measure 体').toContain('"kind":"single_point_measure"')
    expect(mfRec.response?.status, 'T452：首次测量创建失败由一次性 409 注入').toBe(409)
    expect(mfRec.afterServerError?.errorBlocks, 'T452：测量创建 409 只能显示一个错误块（原先本地主句 + jobError 原文重复两遍）').toBe(1)
    expect(mfRec.afterServerError?.localErrorVisible, 'T452：服务端已记录 jobError 时不得再显示本地主句').toBe(false)
    expect(mfRec.afterServerError?.measureErrorVisible, 'T452：测量创建失败必须显示统一 measure-error 块').toBe(true)
    expect(String(mfRec.afterServerError?.measureErrorText ?? ''), 'T452：measure-error 必须显示 daemon 原始 code（switch_busy）').toContain('switch_busy')
    expect(String(mfRec.afterServerError?.measureErrorText ?? ''), 'T452：measure-error 必须显示 daemon 原始 message（不能只剩泛化主句）').toContain('another calibration job is active: job-t452-fixture')
    expect(String(mfRec.afterServerError?.measureErrorText ?? ''), 'T452：错误原文必须保持 code · message 一行').toMatch(/switch_busy\s*·\s*another calibration job is active: job-t452-fixture/)
    expect(mfRec.afterDraftEdit?.errorBlocks, 'T452：改草稿（取消出声授权）后旧的测量创建错误必须立即消失').toBe(0)
    expect(mfRec.afterDraftEdit?.localErrorVisible, 'T452：改草稿后本地错误也不得残留').toBe(false)
    expect(mfRec.afterDraftEdit?.measureErrorVisible, 'T452：改草稿后旧 measure-error 必须消失').toBe(false)
    expect(mfRec.afterDraftEdit?.startDisabled, 'T452：取消出声授权后开始按钮必须禁用').toBe(true)
    expect(mfRec.retryRequest?.method, 'T452：重试测量创建必须发出 POST').toBe('POST')
    expect(mfRec.retryRequest?.csrf, 'T452：重试测量创建 POST 必须仍带 X-KHAEN-CSRF').toBe(true)
    expect(String(mfRec.retryRequest?.body ?? ''), 'T452：重试测量创建仍必须是真实 single_point_measure 请求').toContain('"kind":"single_point_measure"')
    expect(mfRec.retry?.status, 'T452：重试测量创建必须走真实 daemon 并 202').toBe(202)
    expect(String(mfRec.retry?.jobId ?? ''), 'T452：重试必须返回 job id').toMatch(/^job-/)
    expect(mfRec.afterRetry?.topMeasureBlocks, 'T452：再次开始测量进入新 job 后旧 measure-error 顶层块必须为 0').toBe(0)
    expect(mfRec.afterRetry?.measureErrorVisible, 'T452：重试后旧 409 错误不得继续可见').toBe(false)
    expect(mfRec.afterRetry?.localErrorVisible, 'T452：重试后本地错误不得残留').toBe(false)
    expect(mfRec.afterRetry?.pageHasSwitchBusy, 'T452：重试后页面任何位置不得残留旧 switch_busy 文案').toBe(false)
    expect(mfRec.postCount, 'T452：首次注入 409 + 重试真实 POST，共应发出 2 次 POST').toBe(2)
    expect(mfRec.afterClear?.errorBlocks, 'T452：点清空测量结果后不得残留错误块').toBe(0)
    expect(mfRec.afterClear?.measureErrorVisible, 'T452：点清空测量结果后 measure-error 必须消失').toBe(false)


})

// ---------------------------------------------------------------------------
// 8. 下载类 GET：诊断包 / 系数（client.getRaw / getRawBytes 路径）
// ---------------------------------------------------------------------------
test('downloads: 诊断包与系数导出必须真的拿到正确内容（T434 补硬断言）', async ({ browser }) => {
  const page = await newLoggedInPage(browser)
  const errors = watchErrors(page)
  await goto(page, '/system')
  const record: Record<string, unknown> = {}
  const api = watchApi(page)

  // ---- 1) 诊断包（GET /api/system/diagnostics → getRawBytes → blob 下载）
  const diagnostics = page.locator('.app-content button').filter({ hasText: '下载诊断包' }).first()
  record.diagnosticsButton = await diagnostics.count()
  api.length = 0
  let diagnosticsDownloaded = false
  let diagnosticsBytes = 0
  let diagnosticsSchema = ''
  if (record.diagnosticsButton === 1 && !(await diagnostics.isDisabled())) {
    const downloadPromise = page.waitForEvent('download', { timeout: 20_000 }).catch(() => null)
    await diagnostics.click()
    const download = await downloadPromise
    diagnosticsDownloaded = download !== null
    if (download) {
      const target = path.join(EVIDENCE, 'download-diagnostics.bin')
      await download.saveAs(target).catch(() => undefined)
      if (fs.existsSync(target)) {
        diagnosticsBytes = fs.statSync(target).size
        try {
          const parsed = JSON.parse(fs.readFileSync(target, 'utf8')) as { schema?: unknown }
          diagnosticsSchema = String(parsed.schema ?? '')
        } catch {
          diagnosticsSchema = ''
        }
      }
    }
    record.diagnostics = {
      buttonCount: record.diagnosticsButton,
      buttonDisabled: false,
      downloaded: diagnosticsDownloaded,
      filename: download?.suggestedFilename() ?? null,
      calls: api.filter((entry) => entry.path === '/api/system/diagnostics').map((entry) => entry.status),
      bytes: diagnosticsBytes,
      schema: diagnosticsSchema
    }
  } else {
    record.diagnostics = {
      buttonCount: record.diagnosticsButton,
      buttonDisabled: await diagnostics.isDisabled().catch(() => null),
      downloaded: false
    }
  }

  // ---- 2) 当前系数导出（GET /api/coeff → fetchCoeffJson → JSON 原样落盘）
  const coeff = page.locator('.app-content button').filter({ hasText: '导出当前系数' }).first()
  record.coeffButton = await coeff.count()
  api.length = 0
  let coeffDownloaded = false
  let coeffJsonText = ''
  let coeffMatchesApi = false
  if (record.coeffButton === 1 && !(await coeff.isDisabled())) {
    const downloadPromise = page.waitForEvent('download', { timeout: 20_000 }).catch(() => null)
    await coeff.click()
    const download = await downloadPromise
    coeffDownloaded = download !== null
    if (download) {
      const target = path.join(EVIDENCE, 'download-coeff.json')
      await download.saveAs(target).catch(() => undefined)
      if (fs.existsSync(target)) coeffJsonText = fs.readFileSync(target, 'utf8')
    }
    // watchApi 的响应体是异步读的：等 /api/coeff 那条有 body 再比较
    await expect.poll(() => api.find((entry) => entry.path === '/api/coeff')?.body?.length ?? 0, { timeout: 5000 }).toBeGreaterThan(0)
    const coeffCall = api.filter((entry) => entry.path === '/api/coeff').at(-1)
    try {
      coeffMatchesApi =
        coeffCall !== undefined &&
        JSON.stringify(JSON.parse(coeffJsonText)) === JSON.stringify(JSON.parse(coeffCall.body))
    } catch {
      coeffMatchesApi = false
    }
    let topLevelKeys: string[] = []
    try {
      topLevelKeys = Object.keys(JSON.parse(coeffJsonText) as Record<string, unknown>).slice(0, 12)
    } catch {
      topLevelKeys = []
    }
    record.coeff = {
      buttonCount: record.coeffButton,
      buttonDisabled: false,
      downloaded: coeffDownloaded,
      filename: download?.suggestedFilename() ?? null,
      calls: api.filter((entry) => entry.path === '/api/coeff').map((entry) => entry.status),
      bytes: fs.existsSync(path.join(EVIDENCE, 'download-coeff.json'))
        ? fs.statSync(path.join(EVIDENCE, 'download-coeff.json')).size
        : 0,
      matchesApi: coeffMatchesApi,
      topLevelKeys
    }
  } else {
    record.coeff = {
      buttonCount: record.coeffButton,
      buttonDisabled: await coeff.isDisabled().catch(() => null),
      downloaded: false
    }
  }
  record.writeCalls = api
    .filter((entry) => ['POST', 'PUT', 'PATCH', 'DELETE'].includes(entry.method))
    .map((entry) => entry.method + ' ' + entry.path)

  await shot(page, 'downloads-system')
  writeResult('downloads', record)

  // 硬断言（T434）：两个下载入口都必须一步到位给出正确内容
  expect(record.diagnosticsButton, '诊断包按钮必须存在').toBe(1)
  expect(record.coeffButton, '导出当前系数按钮必须存在').toBe(1)
  const diag = record.diagnostics as Record<string, unknown>
  expect(diag.downloaded, '诊断包必须真的触发下载').toBe(true)
  expect(String(diag.filename ?? ''), '诊断包文件名必须以 khaen-diagnostics- 开头 .json 结尾').toMatch(/^khaen-diagnostics-.*\.json$/)
  expect(diag.calls, 'GET /api/system/diagnostics 必须 200').toEqual([200])
  expect(Number(diag.bytes ?? 0), '诊断包文件不能为空').toBeGreaterThan(1000)
  expect(diag.schema, '诊断包必须是 khaen-diagnostics/v1 JSON').toBe('khaen-diagnostics/v1')
  const cf = record.coeff as Record<string, unknown>
  expect(cf.downloaded, '导出当前系数必须真的触发下载').toBe(true)
  expect(String(cf.filename ?? ''), '系数文件名必须以 khaen-coeff- 开头 .json 结尾').toMatch(/^khaen-coeff-.*\.json$/)
  expect(cf.calls, 'GET /api/coeff 必须 200').toEqual([200])
  expect(Number(cf.bytes ?? 0), '系数 JSON 文件不能为空').toBeGreaterThan(2)
  expect(cf.matchesApi, '下载的系数 JSON 必须与 GET /api/coeff 响应体等价').toBe(true)
  expect(record.writeCalls, '下载只读，不得发出写请求').toEqual([])
  expect(errors.pageErrors, 'pageerror 必须为 0').toEqual([])
  expect(errors.consoleErrors, 'console.error 必须为 0').toEqual([])
})
