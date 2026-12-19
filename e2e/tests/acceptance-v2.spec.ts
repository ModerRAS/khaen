/**
 * WebUI prototype-v2 **逐页验收**（真实 Chromium + 契约 mock 后端 + 四步校准路由 mock）。
 *
 * 三个用例对应验收的三个维度：
 *   1. [accept-layout] 11 页 × 3 视口（1440×900 / 412×915 / 360×880）逐页取布局判据 + 截图；
 *   2. [accept-calib-four-step] 四步校准主链路（测量只录 → 按组曲线 → 求解 → 对比应用/回滚）；
 *   3. [accept-calib-failure] 四步的失败路径必须显示 daemon 的 code + message 原文。
 *
 * 纪律：mock 后端 + 路由 mock，全程不出声、不碰设备；不做任何写真实设备的请求。
 */
import fs from 'node:fs'
import path from 'node:path'
import { expect, test, type Page } from '@playwright/test'
import { collectLayout, type LayoutReport } from '../lib/accept-layout'
import { installCalibV3Mock, FLAT_CURVE_ID, SOLVE_PLAN_SHA } from '../lib/calib-mock'
import { installCompareMock } from '../lib/calib-compare-mock'
import { E2E_ROOT } from '../lib/stack'

const EVIDENCE_DIR =
  process.env.KHAEN_ACCEPT_EVIDENCE ??
  path.resolve(E2E_ROOT, '..', '..', 'HANDOFF', '20261213-khaen-webui-prototype-v2-acceptance', 'evidence')

interface PageSpec {
  route: string
  id: string
  label: string
}

/** 11 个真实路由（与 webui/src/router/index.ts 的 navItems 一致）。 */
const PAGES: PageSpec[] = [
  { route: '/', id: 'overview', label: '概览' },
  { route: '/volume', id: 'volume', label: '音量与静音' },
  { route: '/plan', id: 'plan', label: '方案与声道' },
  { route: '/aes67', id: 'aes67', label: 'AES67 输入' },
  { route: '/devices', id: 'devices', label: '设备与映射' },
  { route: '/routing', id: 'routing', label: '路由矩阵' },
  { route: '/attrs', id: 'attrs', label: '通道属性' },
  { route: '/format', id: 'format', label: '音频格式' },
  { route: '/calibration', id: 'calibration', label: '校准' },
  { route: '/system', id: 'system', label: '系统信息' },
  { route: '/system/logs', id: 'system-logs', label: '日志' }
]

const VIEWPORTS = [
  { id: '1440x900', width: 1440, height: 900, mobile: false },
  { id: '412x915', width: 412, height: 915, mobile: true },
  { id: '360x880', width: 360, height: 880, mobile: true }
]

interface PageRecord {
  page: string
  route: string
  viewport: string
  mobile: boolean
  layout: LayoutReport
  consoleErrors: string[]
  networkErrors?: string[]
}

/** 证据名按引擎隔离：chromium 原名不变，webkit/firefox 加 -<engine> 后缀（T425 三引擎并行前）。 */
function evidenceFile(name: string): string {
  const engine = test.info().project.name
  const suffix = engine === 'chromium' ? '' : '-' + engine
  const ext = path.extname(name)
  return path.join(EVIDENCE_DIR, name.slice(0, name.length - ext.length) + suffix + ext)
}

function writeJson(name: string, payload: unknown): void {
  fs.mkdirSync(EVIDENCE_DIR, { recursive: true })
  fs.writeFileSync(evidenceFile(name), JSON.stringify(payload, null, 2), 'utf8')
}

/**
 * 会话建立：**走 API 建会话再塞 cookie**，不走登录页。
 *
 * 为什么（实测踩坑）：mock 后端的密码是进程内存态。第一个用例在登录页做「初始化密码」之后，
 * 后面用例再走登录页会有各种时序问题（表单状态、重定向、密码不匹配），表现为卡在 /login 60s。
 * 直接 POST /api/auth/setup|login 拿 khaen_session cookie 再 addCookies，与 e2e/lib/stack.ts
 * 起真栈时的做法一致，确定性最好。登录页本身的验收由已有 control-tour 用例覆盖。
 */
const MOCK_ORIGIN = 'http://127.0.0.1:' + String(process.env.KHAEN_ACCEPT_MOCK_PORT ?? 8931)
/**
 * 固定密码（不是随机）：
 * Playwright 在用例失败后会**重启 worker 进程**，模块级变量随之清空；如果密码是随机的，
 * 重启后的 worker 会拿着新密码去登录一个已经配置好旧密码的 mock → 401 wrong password，
 * 于是后面的用例全红（本轮实测踩到）。mock 只活在本次运行里，固定字符串没有泄露风险。
 */
const ADMIN_PASSWORD = 'Accept-2026-12-13-Khaen9'
let SESSION_COOKIE: string | null = null

function password(): string {
  return ADMIN_PASSWORD
}

async function sessionCookie(): Promise<string> {
  if (SESSION_COOKIE !== null) return SESSION_COOKIE
  const body = JSON.stringify({ password: password(), confirm: password() })
  const headers = { 'content-type': 'application/json' }
  let response = await fetch(MOCK_ORIGIN + '/api/auth/setup', { method: 'POST', headers, body })
  if (!response.ok) {
    response = await fetch(MOCK_ORIGIN + '/api/auth/login', { method: 'POST', headers, body })
  }
  if (!response.ok) throw new Error('auth failed: HTTP ' + String(response.status) + ' ' + (await response.text()).slice(0, 200))
  const cookies = response.headers.getSetCookie?.() ?? []
  const found = cookies.map((cookie) => cookie.split(';')[0] ?? '').find((cookie) => cookie.startsWith('khaen_session='))
  if (found === undefined) throw new Error('no khaen_session cookie in ' + JSON.stringify(cookies))
  SESSION_COOKIE = found.slice('khaen_session='.length)
  return SESSION_COOKIE
}

/** 给当前上下文装上会话 cookie（每个用例一个新 context，所以每次都要装）。 */
async function login(page: Page): Promise<void> {
  const token = await sessionCookie()
  await page.context().addCookies([
    {
      name: 'khaen_session',
      value: token,
      domain: '127.0.0.1',
      path: '/',
      expires: Math.floor(Date.now() / 1000) + 3600,
      httpOnly: true,
      secure: false,
      sameSite: 'Strict'
    }
  ])
}

/** 等页面把数据都拉完：加载指示消失 + 350ms 无在飞 /api 请求。 */
async function settle(page: Page): Promise<void> {
  await page.waitForLoadState('domcontentloaded')
  const deadline = Date.now() + 20_000
  let lastPending = 0
  let quietSince = 0
  while (Date.now() < deadline) {
    const pending = await page.evaluate(() => {
      const bar = document.querySelector('.app-busy, .el-loading-mask')
      return bar === null ? 0 : 1
    })
    lastPending = pending
    if (pending === 0) {
      quietSince += 1
      if (quietSince >= 3) break
    } else {
      quietSince = 0
    }
    await page.waitForTimeout(150)
  }
  void lastPending
  await page.waitForTimeout(250)
}

interface ConsoleCapture {
  /** 真正的 JS 异常（pageerror / 运行期抛错）。 */
  js: string[]
  /** 网络层失败（mock 不实现的端点会 404/405）——记证据，不当页面缺陷。 */
  network: string[]
}

/**
 * Firefox 的 EventSource 怪癖：测试用 page.goto 整页切路由时，上一页的 /api/events SSE 被中断，
 * Firefox 会把「连接中断/无法建立」打成 JS Error（Chromium/WebKit 不报）；四个步骤用 SPA 内部切换时不会出现。
 * 这是测试导航方式 + Firefox 的组合，不是页面运行期缺陷；只在 firefox project 里把这类消息归到 network 记录，
 * 其余任何 JS 异常仍照常判红（不放宽判据）。T425 实测：mock 没有 /api/events 时是 can’t establish，补了 SSE 后是 interrupted。
 */
function isFirefoxEventSourceNavNoise(message: string): boolean {
  if (!/\/api\/events/.test(message)) return false
  return (
    /Firefox can’t establish a connection to the server/.test(message) ||
    /The connection to .*\/api\/events was interrupted while the page was loading/.test(message)
  )
}

function attachConsole(page: Page, capture: ConsoleCapture): void {
  const engine = test.info().project.name
  page.on('console', (message) => {
    if (message.type() !== 'error') return
    const text = message.text()
    if (/favicon/i.test(text)) return
    if (engine === 'firefox' && isFirefoxEventSourceNavNoise(text)) {
      capture.network.push('firefox-sse-nav: ' + text.slice(0, 200))
      return
    }
    // Chromium 把 4xx/5xx 的资源加载失败也记成 console error：那是后端/mock 的问题，不是页面缺陷。
    if (/^Failed to load resource/i.test(text)) {
      capture.network.push(text.slice(0, 200))
      return
    }
    capture.js.push(text.slice(0, 300))
  })
  page.on('pageerror', (error) => {
    if (engine === 'firefox' && isFirefoxEventSourceNavNoise(error.message)) {
      capture.network.push('firefox-sse-nav-pageerror: ' + error.message.slice(0, 200))
      return
    }
    capture.js.push('pageerror: ' + error.message.slice(0, 300))
  })
}

test('[accept-layout] 11 页 × 3 视口：布局判据 + 截图', async ({ page }) => {
  test.setTimeout(600_000)
  const records: PageRecord[] = []
  const capture: ConsoleCapture = { js: [], network: [] }
  attachConsole(page, capture)
  await login(page)

  for (const viewport of VIEWPORTS) {
    await page.setViewportSize({ width: viewport.width, height: viewport.height })
    for (const spec of PAGES) {
      capture.js.length = 0
      capture.network.length = 0
      await page.goto(spec.route, { waitUntil: 'domcontentloaded' })
      await page.waitForSelector('.app-shell', { timeout: 30_000 })
      await settle(page)
      const layout = (await page.evaluate(collectLayout)) as LayoutReport
      const shot = evidenceFile('v2-' + spec.id + '-' + viewport.id + '.png')
      fs.mkdirSync(EVIDENCE_DIR, { recursive: true })
      await page.screenshot({ path: shot, fullPage: false })
      records.push({
        page: spec.id,
        route: spec.route,
        viewport: viewport.id,
        mobile: viewport.mobile,
        layout,
        consoleErrors: [...capture.js],
        networkErrors: [...capture.network]
      })
    }
  }

  const counts = {
    pages: records.length,
    horizontalScroll: records.filter((record) => record.layout.doc.scrollsHorizontally).length,
    offenders: records.reduce((sum, record) => sum + record.layout.offenders.length, 0),
    truncated: records.reduce((sum, record) => sum + record.layout.truncated.length, 0),
    covered: records.reduce((sum, record) => sum + record.layout.covered.length, 0),
    smallTargets: records.reduce((sum, record) => sum + record.layout.smallTargets.length, 0),
    consoleErrors: records.reduce((sum, record) => sum + record.consoleErrors.length, 0),
    networkErrors: records.reduce((sum, record) => sum + (record.networkErrors?.length ?? 0), 0)
  }
  writeJson('layout-sweep.json', { generatedAt: new Date().toISOString(), counts, records })

  // 硬判据：文档级横向滚动 = 移动端必坏
  const scrolling = records.filter((record) => record.layout.doc.scrollsHorizontally)
  expect(
    scrolling.map((record) => record.page + '@' + record.viewport + ' sw=' + record.layout.doc.scrollWidth + ' cw=' + record.layout.doc.clientWidth),
    '文档级横向滚动'
  ).toEqual([])

  // 硬判据：console 不允许报错（白屏/运行期异常的先兆）
  const noisy = records.filter((record) => record.consoleErrors.length > 0)
  expect(
    noisy.map((record) => record.page + '@' + record.viewport + ': ' + record.consoleErrors.join(' | ')),
    'console 报错'
  ).toEqual([])

  // 软判据（记录，不判红——人工复核后裁决）
  expect(counts.pages).toBe(PAGES.length * VIEWPORTS.length)
})

async function openCalibrationWithMock(page: Page, options: Parameters<typeof installCalibV3Mock>[1] = {}) {
  // running 阶段多留几轮轮询：否则「进度条 40%」这类断言会和 succeeded 抢时间（实测第一版就撞了）。
  const mock = await installCalibV3Mock(page, { runningPolls: 3, ...options })
  // T415：第 4 步的「三条曲线对比」走单独端点（GET /api/calibration/compare）；以前没装它，
  // 成功链路的第 4 步一直挂着「读取对比失败 · unmocked」。装复用 mock，让验收走完整成功路径。
  const compare = await installCompareMock(page)
  await page.goto('/calibration', { waitUntil: 'domcontentloaded' })
  await page.waitForSelector('.c3-steps', { timeout: 30_000 })
  await settle(page)
  return {
    ...mock,
    compare,
    async close() {
      await compare.close()
      await mock.close()
    }
  }
}

/**
 * 某组的通道列表，**从后台 GET /api/calibration/groups 取**。
 *
 * 为什么不能写死通道号：低音炮通道取决于布局（契约 mock 里 sub=[3]，真机 5.1 里是 7），
 * 写死就等于把断言绑在夹具上 —— 换布局/换夹具时用例照样绿，但页面可能压根没落在 sub 组上。
 * 页面 fetch 走同源请求，所以契约 mock 的 page.route 一样会命中。
 */
async function backendGroupChannels(page: Page, groupId: string): Promise<number[]> {
  const payload = (await page.evaluate(async () => {
    const response = await fetch('/api/calibration/groups', { credentials: 'include' })
    return response.ok ? await response.json() : null
  })) as { groups?: Array<{ id?: string; channels?: number[] }> } | null
  const group = payload?.groups?.find((entry) => entry.id === groupId)
  return (group?.channels ?? []).slice().sort((left, right) => left - right)
}

test('[accept-calib-four-step] 四步主链路：测量只录 → 按组曲线 → 求解 → 对比应用/回滚', async ({ page }) => {
  test.setTimeout(300_000)
  const capture: ConsoleCapture = { js: [], network: [] }
  attachConsole(page, capture)
  await login(page)
  // T454/T455：合并 apply 仍正常；只让旧 raw apply（排障入口）失败，验证失败不抹掉已生效的合并回执。
  const mock = await openCalibrationWithMock(page, { rawApplyOutcome: 'mismatch' })

  // ---------- 第 1 步：测量（只录） ----------
  await expect(page.locator('.c3-steps .c3-step')).toHaveCount(4)
  await expect(page.locator('h3')).toContainText('测量')
  // 未勾可闻授权时开始按钮必须禁用（不出声的硬门）
  const startButton = page.locator('.c3-start')
  await expect(startButton).toBeDisabled()
  // T380：第 1 步默认就是闭环 —— 目标声压 80 dB SPL（用户要求峰值不超过 80）+ 低音炮低频扫频。
  await expect(page.locator('.c3-target-toggle'), '默认必须勾上「自动配平」').toBeChecked()
  await expect(page.locator('.c3-target-spl')).toHaveValue('80')
  await page.locator('.c3-audible').check()
  // 闭环要逐通道配平：还没填「通道」时按钮仍禁用（后台不接受没有通道的闭环，页面如实禁用）。
  await expect(startButton).toBeDisabled()
  // 通道全部来自后台 /groups：front 组 + sub 组（低音炮通道号不写死，随布局变）。
  const subChannels = await backendGroupChannels(page, 'sub')
  const frontChannels = await backendGroupChannels(page, 'front')
  expect(subChannels.length, '后台 /groups 必须派生 sub 组（带限要落在它上面）').toBeGreaterThan(0)
  expect(frontChannels.length, '后台 /groups 必须派生 front 组').toBeGreaterThan(0)
  const measuredChannels = [...new Set([...frontChannels, ...subChannels])].sort((left, right) => left - right)
  await page.locator('.c3-channels').fill(measuredChannels.join(','))
  await expect(startButton).toBeEnabled()
  await startButton.click()

  // 进度条来自 job.progress（running 阶段 0.4 → 40%）
  await expect(page.locator('.c3-progress')).toBeVisible({ timeout: 30_000 })
  await expect(page.locator('.c3-progress .c3-bar')).toBeVisible({ timeout: 30_000 })
  await expect(page.locator('.c3-progress')).toContainText('40', { timeout: 30_000 })
  // 阶段列表原样显示 daemon 的 step 名与状态
  await expect(page.locator('.c3-stage-list')).toContainText('sweep_capture')

  // 终态：report.json 摘要（frames/bytes/采集表）
  await expect(page.locator('.c3-summary'), '测量成功后应显示 report.json 摘要').toBeVisible({ timeout: 60_000 })
  await expect(page.locator('.c3-captures')).toContainText('ir-0.wav')
  await expect(page.locator('.c3-progress')).toContainText('已成功')

  const createCall = mock.callsTo('/api/calibration/jobs').find((call) => call.method === 'POST')
  expect(createCall, '测量应 POST /api/calibration/jobs').toBeTruthy()
  const createBody = JSON.parse(createCall?.body ?? '{}') as { kind?: string; inputs?: Record<string, unknown> }
  expect(createBody.kind).toBe('single_point_measure')
  const measureInputs = createBody.inputs ?? {}
  expect(measureInputs.audible, '测量必须是显式 audible:true（不出声的静默测量不收）').toBe(true)
  // T380 默认闭环：发目标声压，绝不能再发旧的固定电平（两个来源同时给会打架）。
  expect(measureInputs.target_spl_db, '默认闭环：目标 80 dB SPL').toBe(80)
  expect('level_dbfs' in measureInputs, '闭环时不许再带旧的 level_dbfs').toBe(false)
  expect(measureInputs.channels, '闭环要对本次每个通道逐个配平').toEqual(measuredChannels)
  // 低音炮带限必须落在后台 /groups 的 sub 组通道上（20–200 Hz），通道号来自后端而不是写死。
  expect(measureInputs.bands, '低音炮默认带限：落在 sub 组通道上').toEqual(
    subChannels.map((channel) => ({ channel, start_hz: 20, end_hz: 200 }))
  )

  // ---------- 第 2 步：按组目标曲线 ----------
  await page.locator('.c3-step[data-step="2"]').click()
  await expect(page.locator('.c3-group')).toBeVisible()
  // 组来自 GET /groups（mock 给了 3 个）
  await expect(page.locator('.c3-group option')).toHaveCount(3)
  await page.locator('.c3-group').selectOption('front')
  await expect(page.locator('.c3-board__svg')).toBeVisible()

  // 手画：键盘调整一个点（role=slider，可聚焦）
  const handle = page.locator('.c3-board__handle').nth(5)
  await handle.focus()
  await handle.press('ArrowUp')
  await expect(page.locator('.c3-board__readout')).not.toHaveText('')

  // 最大提升越界：本地校验必须拦住保存并给出提示（不发请求）
  await page.locator('[data-testid=maxboost-input]').fill('99')
  await expect(page.locator('[data-testid=maxboost-invalid]')).toBeVisible()
  const saveButton = page.locator('.c3-save')
  await saveButton.click()
  await expect(page.locator('[data-testid=curve-local-error]')).toBeVisible()
  expect(mock.callsTo('/api/calibration/target-curves').filter((call) => call.method === 'POST')).toHaveLength(0)

  // 合法值 + 保存 → 回读（id/点数/boost 全部来自服务端回执）
  await page.locator('[data-testid=maxboost-input]').fill('6')
  await page.locator('.c3-name').fill('客厅-2026-12-13')
  await saveButton.click()
  await expect(page.locator('.c3-readback')).toBeVisible({ timeout: 30_000 })
  await expect(page.locator('.c3-curve-table tbody tr')).toHaveCount(2, { timeout: 30_000 })
  const saved = mock.callsTo('/api/calibration/target-curves').filter((call) => call.method === 'POST')
  expect(saved).toHaveLength(1)
  expect(saved[0]?.body).toContain('"group":"front"')

  // ---------- 第 3 步：求解 ----------
  await page.locator('.c3-step[data-step="3"]').click()
  await expect(page.locator('[data-testid=solve-panel]')).toBeVisible()
  await page.locator('.c3-solve-group').selectOption('front')
  // 曲线下拉只列该组当前版本
  await expect(page.locator('.c3-solve-curve option')).toHaveCount(2)
  const curveId = mock.state.curves[0]?.id as string
  await page.locator('.c3-solve-curve').selectOption(curveId)
  await expect(page.locator('.c3-solve')).toBeEnabled()
  await page.locator('.c3-solve').click()

  await expect(page.locator('.c3-solve-job')).toBeVisible({ timeout: 30_000 })
  await expect(page.locator('.c3-solve-summary'), '求解完成应显示 solution 摘要').toBeVisible({ timeout: 60_000 })
  await expect(page.locator('.c3-solve-summary')).toContainText(SOLVE_PLAN_SHA)
  // 通道表列是 DAC / 组 / 曲线 / PEQ 频带 / 残差 / headroom（页面不显示通道名，别按名字断言）。
  await expect(page.locator('.c3-solve-channels')).toContainText('front')
  await expect(page.locator('.c3-solve-channels')).toContainText('-3.50 dB')
  const solveCall = mock.callsTo('/api/calibration/jobs').filter((call) => call.method === 'POST').at(-1)
  expect(solveCall?.body).toContain('"kind":"calibration_solve"')
  expect(solveCall?.body).toContain('"group_curves"')

  // ---------- 第 4 步：对比应用 ----------
  await page.locator('.c3-step[data-step="4"]').click()
  await expect(page.locator('[data-testid=apply-panel]')).toBeVisible()
  // 第 4 步「对比」：三条曲线（实测/目标/预测）都来自 mock 后端，正常态不得出错误提示。
  await expect(page.locator('[data-testid="calib-compare-panel"]')).toBeVisible({ timeout: 15_000 })
  await expect(page.locator('[data-testid="compare-chart"] polyline[data-series]')).toHaveCount(3)
  await expect(page.locator('[data-testid="compare-state"]')).toHaveClass(/tone-ok/)
  await expect(page.locator('[data-testid="compare-error"]')).toHaveCount(0)
  await expect(page.locator('.c3-apply-plan')).toContainText(SOLVE_PLAN_SHA)
  await expect(page.locator('.c3-apply')).toBeEnabled()
  // T456：第 4 步「刷新」读取求解 job 失败一次（503）后再点一次成功；读取成功必须清掉旧 jobError，
  // 切回第 3 步不得再挂着上一轮读取失败，同时当前方案仍可继续应用。
  let failSolveRead = true
  const solveReadPattern = '**/api/calibration/jobs/job-acc-solve-1'
  await page.route(solveReadPattern, async (route) => {
    if (route.request().method() === 'GET' && failSolveRead) {
      failSolveRead = false
      await route.fulfill({
        status: 503,
        contentType: 'application/json',
        body: JSON.stringify({ error: { code: 'overloaded', message: 'temporary solve read failure' } })
      })
      return
    }
    await route.fallback()
  })
  const isSolveRead = (response: { url: () => string; request: () => { method: () => string } }) =>
    response.request().method() === 'GET' && response.url().endsWith('/api/calibration/jobs/job-acc-solve-1')
  const [failedRefresh] = await Promise.all([
    page.waitForResponse(isSolveRead),
    page.locator('.c3-apply-refresh').click()
  ])
  expect(failedRefresh.status(), 'T456：第一次刷新应命中注入的 503').toBe(503)
  const [okRefresh] = await Promise.all([
    page.waitForResponse(isSolveRead),
    page.locator('.c3-apply-refresh').click()
  ])
  expect(okRefresh.status(), 'T456：第二次刷新应重新读到 200').toBe(200)
  await page.unroute(solveReadPattern)
  await page.locator('.c3-step[data-step="3"]').click()
  await expect(page.locator('[data-testid=solve-panel]')).toBeVisible()
  await expect(page.locator('.c3-solve-error'), 'T456：刷新成功后上一轮读取失败提示必须消失').toHaveCount(0)
  await page.locator('.c3-step[data-step="4"]').click()
  await expect(page.locator('[data-testid=apply-panel]')).toBeVisible()
  await expect(page.locator('.c3-apply')).toBeEnabled()
  await page.locator('.c3-apply').click()
  await expect(page.locator('.c3-apply-receipt')).toBeVisible({ timeout: 30_000 })
  await expect(page.locator('.c3-apply-receipt')).toContainText('7')
  await expect(page.locator('.c3-apply-receipt')).toContainText('graph-acc-1')
  // 应用后按钮不得再可点（不许重复应用）
  await expect(page.locator('.c3-apply')).toBeDisabled()
  // T401：主按钮走合并 apply（POST /api/model/calibration，body 恰一个 job），不再走旧 raw apply。
  const mergedApply = mock.callsTo('/api/model/calibration').find((call) => call.method === 'POST')
  expect(mergedApply, '应用主按钮应 POST /api/model/calibration').toBeTruthy()
  expect(JSON.parse(mergedApply?.body ?? '{}')).toEqual({ job: 'job-acc-solve-1' })
  expect(mock.calls.filter((call) => call.method === 'POST' && call.path.endsWith('/apply')), '主路径不应再调用旧 raw apply').toHaveLength(0)

  // T454：合并已应用后，排障入口 raw apply 失败 —— 页面必须原样显示 daemon 的 code/message，
  // 且上一轮合并回执与回滚入口仍在（raw 失败并没有覆盖/回退正在生效的合并方案）。
  await page.locator('.c3-raw-apply summary').click()
  await page.locator('.c3-apply-raw').click()
  const rawConfirm = page.locator('.k-confirm__btn--ok').first()
  await expect(rawConfirm, '点 raw apply 必须弹出二次确认').toBeVisible()
  await expect(page.locator('.k-confirm'), 'raw 确认必须说明 identity 路由覆盖与低音管理丢失').toContainText('identity')
  await expect(page.locator('.k-confirm')).toContainText('低音管理丢失')
  expect(mock.calls.filter((call) => call.method === 'POST' && call.path.endsWith('/apply')), '未确认前不得发 raw apply').toHaveLength(0)
  await rawConfirm.click()
  await expect(page.locator('.c3-apply-error'), 'raw 失败必须显示 daemon 原始错误').toBeVisible({ timeout: 30_000 })
  await expect(page.locator('.c3-apply-error')).toContainText('E_SOLVE_PLAN_MISMATCH')
  await expect(page.locator('.c3-apply-error')).toContainText('plan on disk does not match the solved plan')
  await expect(page.locator('.c3-apply-error')).toContainText('actual_sha256')
  await expect(page.locator('.c3-apply-receipt'), 'T454：raw 失败后上一轮合并回执必须仍在').toContainText('graph-acc-1')
  await expect(page.locator('.c3-rollback'), 'T454：raw 失败后仍必须能回滚上一轮合并应用').toBeVisible()
  await expect(page.locator('.c3-rollback')).toBeEnabled()
  await expect(page.locator('.c3-apply'), '合并方案仍生效，主按钮不得重新变成可应用').toBeDisabled()
  const rawFailed = mock.callsTo('/api/calibration/jobs/job-acc-solve-1/apply').filter((call) => call.method === 'POST')
  expect(rawFailed, '确认后只发一次旧 raw apply').toHaveLength(1)
  expect(JSON.parse(rawFailed[0]?.body ?? '{}')).toEqual({})

  // ---------- 第 4 步：回滚（应用后觉得不对要能退回） ----------
  await expect(page.locator('.c3-rollback'), '应用后必须提供回滚入口').toBeVisible()
  await page.locator('.c3-rollback').click()
  // T401：回滚会换方案/版本，必须先过二次确认；未确认前不得发 rollback 请求。
  const rollbackConfirm = page.locator('.k-confirm__btn--ok').first()
  await expect(rollbackConfirm, '点回滚应弹出确认框').toBeVisible()
  expect(mock.calls.filter((call) => call.method === 'POST' && call.path.endsWith('/rollback')), '确认前不应发 rollback 请求').toHaveLength(0)
  await rollbackConfirm.click()
  await expect(page.locator('.c3-rollback-receipt'), '回滚成功应显示 daemon 回执').toBeVisible({ timeout: 30_000 })
  await expect(page.locator('.c3-rollback-receipt')).toContainText('6')
  const rollbackCall = mock.calls.find((call) => call.path.endsWith('/rollback'))
  expect(rollbackCall?.method, '回滚应 POST /jobs/{id}/rollback').toBe('POST')
  // 回滚后回到"可应用"状态，回滚按钮消失
  await expect(page.locator('.c3-rollback')).toHaveCount(0)
  await expect(page.locator('.c3-apply')).toBeEnabled()
  // T453：回滚成功即旧应用回执作废 —— 不能同时显示「已应用」的旧合并回执与「已回滚」新回执。
  await expect(page.locator('.c3-apply-receipt'), 'T453：回滚成功后上一轮「已应用」回执必须消失').toHaveCount(0)
  await expect(page.locator('.c3-apply-error'), 'T455：回滚成功后上一轮 raw apply 失败提示必须消失').toHaveCount(0)
  // T453：再应用一次；上一轮「已回滚」回执必须清掉，不能挂在新「已应用」回执旁。
  await page.locator('.c3-apply').click()
  await expect(page.locator('.c3-apply-receipt')).toBeVisible({ timeout: 30_000 })
  await expect(page.locator('.c3-apply-receipt')).toContainText('7')
  await expect(page.locator('.c3-rollback-receipt'), 'T453：重新应用成功后上一轮「已回滚」回执必须消失').toHaveCount(0)
  await expect(page.locator('.c3-rollback'), 'T453：重新应用后回滚入口必须再次出现').toBeVisible()

  writeJson('calib-four-step.json', {
    generatedAt: new Date().toISOString(),
    calls: mock.calls.map((call) => ({ method: call.method, path: call.path, body: call.body.slice(0, 400) })),
    consoleErrors: capture.js
  })
  expect(capture.js, '四步链路 JS 异常').toEqual([])
})

/**
 * T457：求解轮询第一次读取遇到瞬时 503 —— 不能把仍在运行的求解标成失败或停掉轮询。
 * 页面必须原样显示 daemon 错误，但任务卡仍在、取消仍可用、不出现「求解失败」提示；
 * 下一轮读取成功后错误自动消失、摘要出现，第 4 步可应用（不需要用户先点清空再重开）。
 */
test('[accept-calib-poll-retry] 求解轮询首次读取 503 后自动恢复，不把运行中任务标成失败', async ({ page }) => {
  test.setTimeout(180_000)
  const capture: ConsoleCapture = { js: [], network: [] }
  attachConsole(page, capture)
  await login(page)
  const mock = await openCalibrationWithMock(page)
  await page.locator('.c3-step[data-step="3"]').click()
  await expect(page.locator('[data-testid=solve-panel]')).toBeVisible()
  await page.locator('.c3-solve-group').selectOption('all')
  const curveId = mock.state.curves[0]?.id as string
  await page.locator('.c3-solve-curve').selectOption(curveId)
  await expect(page.locator('.c3-solve')).toBeEnabled()
  let failNextRead = true
  await page.route('**/api/calibration/jobs/job-acc-solve-1', async (route) => {
    if (route.request().method() === 'GET' && failNextRead) {
      failNextRead = false
      await route.fulfill({
        status: 503,
        contentType: 'application/json',
        body: JSON.stringify({ error: { code: 'overloaded', message: 'temporary solve poll failure' } })
      })
      return
    }
    await route.fallback()
  })
  await page.locator('.c3-solve').click()
  await expect(page.locator('.c3-solve-error'), 'T457：第一次轮询 503 必须原样显示 daemon 错误').toBeVisible({ timeout: 30_000 })
  await expect(page.locator('.c3-solve-error')).toContainText('overloaded')
  await expect(page.locator('.c3-solve'), 'T457：仍在轮询时不得允许重复发起求解').toBeDisabled()
  await expect(page.locator('.c3-solve-cancel'), 'T457：瞬时读取失败后仍必须能取消正在跑的任务').toBeVisible()
  await expect(page.getByText('求解失败：下面保留后台返回的原始错误码和说明', { exact: false }), 'T457：读取失败不得显示成后台求解失败').toHaveCount(0)
  // 自动重试（下一轮）成功后：旧读取错误消失、摘要出现、job 卡显示已成功。
  await expect(page.locator('.c3-solve-error'), 'T457：自动重试成功后旧读取错误必须消失').toHaveCount(0, { timeout: 60_000 })
  await expect(page.locator('.c3-solve-summary'), 'T457：自动重试成功后应拿到 solve 摘要').toBeVisible({ timeout: 60_000 })
  await expect(page.locator('.c3-solve-job')).toContainText('已成功')
  await page.locator('.c3-step[data-step="4"]').click()
  await expect(page.locator('[data-testid=apply-panel]')).toBeVisible()
  await expect(page.locator('.c3-apply'), 'T457：自愈后第 4 步应可直接应用').toBeEnabled()
  expect(capture.js, 'T457 求解轮询自愈 JS 异常').toEqual([])
})

/**
 * T458：对比读取并发顺序 —— 初始组 all 的响应被闸门扣住，用户切到 sub 并先拿到 sub 数据后，
 * 才放行旧 all 响应。旧响应不得覆盖当前 sub 的对比，也不得让页面出现 error。
 */
test('[accept-calib-compare-race] 快速切换对比组时旧组慢响应不得覆盖新组', async ({ page }) => {
  test.setTimeout(180_000)
  const capture: ConsoleCapture = { js: [], network: [] }
  attachConsole(page, capture)
  await login(page)
  const mock = await openCalibrationWithMock(page)
  const comparePayload = (group: string): string => JSON.stringify({
    ok: true,
    schema: 'khaen-calibration-compare/v1',
    project: 'default',
    group,
    layout: '4.1.2',
    channels: [0, 1],
    available: false,
    summary: { measured: null, target: null, predicted: null },
    curves: { measured: null, target: null, predicted: null },
    reasons: { measured: 'measurement_missing' },
    reason_details: {},
    notes: ['compare-group:' + group]
  })
  let releaseAll!: () => void
  const allGate = new Promise<void>((resolve) => {
    releaseAll = resolve
  })
  let noteAllSeen!: () => void
  const allSeen = new Promise<void>((resolve) => {
    noteAllSeen = resolve
  })
  const hits: string[] = []
  const compareHandler = async (route: import('@playwright/test').Route): Promise<void> => {
    const url = new URL(route.request().url())
    const group = url.searchParams.get('group') ?? 'all'
    hits.push(group)
    if (group === 'all') {
      noteAllSeen()
      await allGate
      await route.fulfill({ status: 200, contentType: 'application/json', body: comparePayload('all') })
      return
    }
    if (group === 'sub') {
      await route.fulfill({ status: 200, contentType: 'application/json', body: comparePayload('sub') })
      return
    }
    await route.fallback()
  }
  await page.route('**/api/calibration/compare**', compareHandler)
  await page.locator('.c3-step[data-step="3"]').click()
  await expect(page.locator('[data-testid=solve-panel]')).toBeVisible()
  await page.locator('.c3-solve-group').selectOption('all')
  const curveId = mock.state.curves[0]?.id as string
  await page.locator('.c3-solve-curve').selectOption(curveId)
  await expect(page.locator('.c3-solve')).toBeEnabled()
  await page.locator('.c3-solve').click()
  await expect(page.locator('.c3-solve-summary')).toBeVisible({ timeout: 60_000 })
  const isCompare = (response: { url: () => string; request: () => { method: () => string } }): boolean =>
    response.request().method() === 'GET' && response.url().includes('/api/calibration/compare')
  const allResponse = page.waitForResponse((response) => isCompare(response) && response.url().includes('group=all'))
  await page.locator('.c3-step[data-step="4"]').click()
  await expect(page.locator('[data-testid=calib-compare-panel]')).toBeVisible()
  await allSeen
  const subResponse = page.waitForResponse((response) => isCompare(response) && response.url().includes('group=sub'))
  await page.locator('[data-testid=compare-group]').selectOption('sub')
  await subResponse
  await expect(page.locator('[data-testid=compare-notes]')).toContainText('compare-group:sub')
  // 现在才放行旧 all 的响应（此时 sub 已经是当前选择且数据已落地）。
  releaseAll()
  await allResponse
  await page.waitForTimeout(300)
  await expect(page.locator('[data-testid=compare-notes]'), 'T458：旧组 all 的慢响应不得覆盖当前 sub 的对比').toContainText('compare-group:sub')
  await expect(page.locator('[data-testid=compare-notes]')).not.toContainText('compare-group:all')
  await expect(page.locator('[data-testid=compare-error]'), 'T458：旧组响应到达后不得把页面打成错误态').toHaveCount(0)
  await expect(page.locator('[data-testid=compare-group]'), 'T458：对比组下拉必须保持用户选择的 sub').toHaveValue('sub')
  expect(hits.filter((group) => group === 'all')).toHaveLength(1)
  expect(hits.filter((group) => group === 'sub')).toHaveLength(1)
  await page.unroute('**/api/calibration/compare**', compareHandler)
  expect(capture.js, 'T458 对比切组并发 JS 异常').toEqual([])
})

/**
 * T459：目标曲线列表并发顺序 —— 连续把工程从 project-a 改到 project-b；a 的列表响应被闸门扣住，
 * b 先返回并显示。此后放行旧 a 响应，列表必须仍显示 b 工程的曲线，不能被旧响应改回去，也不能出现错误。
 */
test('[accept-calib-curve-list-race] 切换工程时旧工程的慢曲线列表不得覆盖新工程', async ({ page }) => {
  test.setTimeout(180_000)
  const capture: ConsoleCapture = { js: [], network: [] }
  attachConsole(page, capture)
  await login(page)
  const mock = await openCalibrationWithMock(page)
  const baseCurve = mock.state.curves[0]
  expect(baseCurve, '契约 mock 必须提供至少一条目标曲线摘要').toBeTruthy()
  const curveListPayload = (project: string, name: string, id: string): string => JSON.stringify({
    schema: 'khaen-calibration-target-curves/v1',
    project,
    total: 1,
    limit: 20,
    offset: 0,
    curves: [{ ...baseCurve, id, sha256: id, name, group: 'all' }],
    reasons: {}
  })
  let releaseA!: () => void
  const gateA = new Promise<void>((resolve) => {
    releaseA = resolve
  })
  let noteASeen!: () => void
  const seenA = new Promise<void>((resolve) => {
    noteASeen = resolve
  })
  let noteBSeen!: () => void
  const seenB = new Promise<void>((resolve) => {
    noteBSeen = resolve
  })
  const hits: string[] = []
  const curveListHandler = async (route: import('@playwright/test').Route): Promise<void> => {
    const request = route.request()
    const url = new URL(request.url())
    if (request.method() !== 'GET' || !url.pathname.endsWith('/api/calibration/target-curves')) {
      await route.fallback()
      return
    }
    const project = url.searchParams.get('project') ?? ''
    hits.push(project)
    if (project === 'project-a') {
      noteASeen()
      await gateA
      await route.fulfill({ status: 200, contentType: 'application/json', body: curveListPayload('project-a', 'A工程目标曲线', 'a'.repeat(64)) })
      return
    }
    if (project === 'project-b') {
      noteBSeen()
      await route.fulfill({ status: 200, contentType: 'application/json', body: curveListPayload('project-b', 'B工程目标曲线', 'b'.repeat(64)) })
      return
    }
    await route.fallback()
  }
  await page.route('**/api/calibration/target-curves**', curveListHandler)
  const projectInput = page.locator('.c3-project')
  await projectInput.fill('project-a')
  await projectInput.blur()
  await seenA
  await projectInput.fill('project-b')
  await projectInput.blur()
  await seenB
  await page.locator('.c3-step[data-step="2"]').click()
  await expect(page.locator('.c3-curve-table'), 'T459：先落地的 project-b 列表必须显示').toContainText('B工程目标曲线')
  // 此时 b 的列表已落地且是当前列表，才放行旧 a 的响应。
  releaseA()
  await page.waitForTimeout(400)
  await expect(page.locator('.c3-curve-table'), 'T459：旧工程 project-a 的慢响应不得覆盖当前 project-b 的列表').toContainText('B工程目标曲线')
  await expect(page.locator('.c3-curve-table')).not.toContainText('A工程目标曲线')
  await expect(page.locator('[data-testid=curves-error]'), 'T459：被取代的旧列表响应不得把页面打成错误态').toHaveCount(0)
  expect(hits.filter((project) => project === 'project-a')).toHaveLength(1)
  expect(hits.filter((project) => project === 'project-b')).toHaveLength(1)
  await page.unroute('**/api/calibration/target-curves**', curveListHandler)
  expect(capture.js, 'T459 曲线列表并发 JS 异常').toEqual([])
})

/**
 * T460：daemon 回读的终态必须纠正本地粘性「已应用」——先 raw apply 成功，再让 GET job 返回
 * apply_state=rolled_back（模拟另一客户端回滚 / rollback 响应丢失但 daemon 已提交）。点「刷新」后
 * 必须收起回滚入口、撤掉旧 apply 回执、重新允许应用；再应用合并方案也必须成功保留回执。
 */
test('[accept-calib-apply-rolled-back] 刷新读到 rolled_back 后必须解除已应用并允许重新应用', async ({ page }) => {
  test.setTimeout(180_000)
  const capture: ConsoleCapture = { js: [], network: [] }
  attachConsole(page, capture)
  await login(page)
  const mock = await openCalibrationWithMock(page)
  await page.locator('.c3-step[data-step="3"]').click()
  await expect(page.locator('[data-testid=solve-panel]')).toBeVisible()
  await page.locator('.c3-solve-group').selectOption('all')
  const curveId = mock.state.curves[0]?.id as string
  await page.locator('.c3-solve-curve').selectOption(curveId)
  await expect(page.locator('.c3-solve')).toBeEnabled()
  await page.locator('.c3-solve').click()
  await expect(page.locator('.c3-solve-summary')).toBeVisible({ timeout: 60_000 })
  await page.locator('.c3-step[data-step="4"]').click()
  await expect(page.locator('[data-testid=apply-panel]')).toBeVisible()
  // 走旧 raw apply（唯一会写 job.apply_state 的路径），先得到真实的 applied 状态。
  await page.locator('.c3-raw-apply summary').click()
  await page.locator('.c3-apply-raw').click()
  const rawConfirm = page.locator('.k-confirm__btn--ok').first()
  await expect(rawConfirm, 'raw apply 必须二次确认').toBeVisible()
  await rawConfirm.click()
  await expect(page.locator('.c3-apply-receipt')).toBeVisible({ timeout: 30_000 })
  await expect(page.locator('.c3-rollback')).toBeVisible()
  await expect(page.locator('.c3-apply')).toBeDisabled()
  // 取一份 daemon 当前的 job 详情，只改 apply 段为已回滚，其余字段原样，作为刷新回读。
  const rawDetail = (await page.evaluate(async () => {
    const response = await fetch('/api/calibration/jobs/job-acc-solve-1')
    return await response.json()
  })) as { job: { apply_state: string; applied?: boolean; apply?: { state?: string } }; solve?: { applied: boolean } }
  expect(rawDetail.job.apply_state, '前置：raw apply 后 job.apply_state 必须是 applied').toBe('applied')
  const rolled = JSON.parse(JSON.stringify(rawDetail)) as typeof rawDetail
  rolled.job.apply_state = 'rolled_back'
  rolled.job.applied = false
  if (rolled.job.apply) rolled.job.apply.state = 'rolled_back'
  if (rolled.solve) rolled.solve.applied = false
  const rolledHandler = async (route: import('@playwright/test').Route): Promise<void> => {
    if (route.request().method() === 'GET') {
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(rolled) })
      return
    }
    await route.fallback()
  }
  await page.route('**/api/calibration/jobs/job-acc-solve-1', rolledHandler)
  await page.locator('.c3-apply-refresh').click()
  await expect(page.locator('.c3-rollback'), 'T460：daemon 回读 rolled_back 后刷新必须收起回滚入口').toHaveCount(0)
  await expect(page.locator('.c3-apply'), 'T460：daemon 已回滚后主按钮必须重新可点，不能被粘性 applied 挡住').toBeEnabled()
  await expect(page.locator('.c3-apply-receipt'), 'T460：回滚后旧 raw apply 回执不得继续展示').toHaveCount(0)
  // 回滚对账后重新应用（主路径走合并 apply）；回读仍是旧 rolled_back 记录，但合并回执必须保留为已应用。
  const mergedResponse = page.waitForResponse((response) => response.request().method() === 'POST' && response.url().includes('/api/model/calibration'))
  await page.locator('.c3-apply').click()
  await mergedResponse
  await expect(page.locator('[data-testid=calib-apply-merged-receipt]')).toBeVisible({ timeout: 30_000 })
  await expect(page.locator('.c3-rollback'), 'T460：合并应用成功后回滚入口必须再次出现').toBeVisible()
  await page.unroute('**/api/calibration/jobs/job-acc-solve-1', rolledHandler)
  expect(capture.js, 'T460 回滚回读对账 JS 异常').toEqual([])
})

/**
 * 回归：显式**取消**默认勾上的「自动配平」后，必须回到旧的固定电平路径（level_dbfs，不带 target_spl_db）。
 *
 * 为什么留这条：默认闭环是 T380 的新默认，但旧路径不能被拆掉 —— 已经有电平预算/手动校准习惯的
 * 用户要能显式退回；这条用例保证「取消勾选」这条路真的还通（而不是默认改了、旧路径悄悄死掉）。
 */
test('[accept-calib-legacy-level] 取消「自动配平」后回到旧的固定电平请求（带 level_dbfs）', async ({ page }) => {
  test.setTimeout(180_000)
  const capture: ConsoleCapture = { js: [], network: [] }
  attachConsole(page, capture)
  await login(page)
  const mock = await openCalibrationWithMock(page)

  await page.locator('.c3-audible').check()
  const subChannels = await backendGroupChannels(page, 'sub')
  const frontChannels = await backendGroupChannels(page, 'front')
  // 只测非 sub 通道：这样带限（默认开）与本次通道没有交集，请求里不该出现 bands。
  const nonSubChannels = frontChannels.filter((channel) => !subChannels.includes(channel))
  expect(nonSubChannels.length, 'front 组里必须有非 sub 通道').toBeGreaterThan(0)
  await page.locator('.c3-channels').fill(nonSubChannels.join(','))
  // 显式取消默认勾上的「自动配平」→ 电平框回到可编辑（旧路径）。
  await page.locator('.c3-target-toggle').uncheck()
  await expect(page.locator('.c3-level')).toBeEnabled()
  await page.locator('.c3-level').fill('-24')
  const startButton = page.locator('.c3-start')
  await expect(startButton).toBeEnabled()
  await startButton.click()
  await expect(page.locator('.c3-progress')).toBeVisible({ timeout: 30_000 })

  const createCall = mock.callsTo('/api/calibration/jobs').find((call) => call.method === 'POST')
  expect(createCall, '测量应 POST /api/calibration/jobs').toBeTruthy()
  const createBody = JSON.parse(createCall?.body ?? '{}') as { kind?: string; inputs?: Record<string, unknown> }
  expect(createBody.kind).toBe('single_point_measure')
  const inputs = createBody.inputs ?? {}
  expect(inputs.audible).toBe(true)
  expect(inputs.level_dbfs, '取消自动配平后按旧路径发固定电平').toBe(-24)
  expect('target_spl_db' in inputs, '取消自动配平后不许再发目标声压').toBe(false)
  expect('bands' in inputs, '本次通道里没有低音炮通道 → 不发带限').toBe(false)
  expect(inputs.channels).toEqual(nonSubChannels)

  writeJson('calib-legacy-level.json', {
    generatedAt: new Date().toISOString(),
    inputs,
    consoleErrors: capture.js
  })
  expect(capture.js, '旧电平路径 JS 异常').toEqual([])
})

test('[accept-calib-failure] 失败路径显示 daemon 的 code + message 原文', async ({ page }) => {
  test.setTimeout(300_000)
  const capture: ConsoleCapture = { js: [], network: [] }
  attachConsole(page, capture)
  await login(page)

  // ---- 测量 job 失败：E_CAL_TIMEOUT
  const failed = await openCalibrationWithMock(page, { measureOutcome: 'failed' })
  await page.locator('.c3-audible').check()
  // T380 默认闭环：没有「通道」时开始按钮禁用，先按后台 /groups 派生出的通道填上。
  const failedSubChannels = await backendGroupChannels(page, 'sub')
  const failedFrontChannels = await backendGroupChannels(page, 'front')
  const failedChannels = [...new Set([...failedFrontChannels, ...failedSubChannels])].sort((left, right) => left - right)
  await page.locator('.c3-channels').fill(failedChannels.join(','))
  const failedStart = page.locator('.c3-start')
  await expect(failedStart).toBeEnabled()
  await failedStart.click()
  await expect(page.locator('.c3-error').filter({ hasText: 'E_CAL_TIMEOUT' })).toBeVisible({ timeout: 60_000 })
  await expect(page.locator('.c3-error').filter({ hasText: 'sweep capture did not finish' })).toBeVisible()
  void failed

  // ---- 曲线保存被 daemon 拒绝：E_TARGET_CURVE_INVALID 原样字段
  const rejected = await openCalibrationWithMock(page, { rejectCurveSave: true })
  await page.locator('.c3-step[data-step="2"]').click()
  await expect(page.locator('.c3-group')).toBeVisible({ timeout: 30_000 })
  await page.locator('.c3-save').click()
  await expect(page.locator('.c3-reject')).toBeVisible({ timeout: 30_000 })
  await expect(page.locator('.c3-reject')).toContainText('E_TARGET_CURVE_INVALID')
  await expect(page.locator('.c3-reject')).toContainText('boost_exceeded')
  await expect(page.locator('.c3-reject')).toContainText('points[3].db')
  void rejected

  // ---- 求解 job 失败：E_SOLVE_ADMISSION
  const solveFailed = await openCalibrationWithMock(page, { solveOutcome: 'failed' })
  await page.locator('.c3-step[data-step="3"]').click()
  await expect(page.locator('.c3-solve-group')).toBeVisible({ timeout: 30_000 })
  await page.locator('.c3-solve-group').selectOption('all')
  const curveId = (solveFailed.state.curves[0]?.id as string) ?? FLAT_CURVE_ID
  await page.locator('.c3-solve-curve').selectOption(curveId)
  await page.locator('.c3-solve').click()
  await expect(page.locator('.c3-solve-error').filter({ hasText: 'E_SOLVE_ADMISSION' })).toBeVisible({ timeout: 60_000 })
  await expect(page.locator('.c3-solve-error').filter({ hasText: 'boost budget exceeded' })).toBeVisible()
  // 失败后第 4 步必须显示「没有可应用方案」，不能显示应用按钮
  await page.locator('.c3-step[data-step="4"]').click()
  await expect(page.locator('.c3-apply-empty')).toBeVisible()
  await expect(page.locator('.c3-apply')).toHaveCount(0)

  // ---- apply 对账失败：E_SOLVE_PLAN_MISMATCH + details 原文（期望/实际 sha256）
  const mismatch = await openCalibrationWithMock(page, { applyOutcome: 'mismatch' })
  await page.locator('.c3-step[data-step="3"]').click()
  await page.locator('.c3-solve-group').selectOption('all')
  await page.locator('.c3-solve-curve').selectOption((mismatch.state.curves[0]?.id as string) ?? FLAT_CURVE_ID)
  await page.locator('.c3-solve').click()
  await expect(page.locator('.c3-solve-summary')).toBeVisible({ timeout: 60_000 })
 await page.locator('.c3-step[data-step="4"]').click()
 await page.locator('.c3-apply').click()
 await expect(page.locator('.c3-apply-error')).toBeVisible({ timeout: 30_000 })
  // T401：合并 apply 对账失败回 409 calibration_fingerprint_mismatch，页面原样展示 code + details + 人话。
  await expect(page.locator('.c3-apply-error')).toContainText('calibration_fingerprint_mismatch')
  await expect(page.locator('.c3-apply-error')).toContainText('config_fingerprint')
  await expect(page.locator('.c3-apply-error')).toContainText('fnv1a64:mock-model')
  await expect(page.locator('.c3-apply-error')).toContainText('当前方案配置和求解时的配置对不上')
  await expect(page.locator('.c3-apply-receipt'), '对账失败不得显示成功回执').toHaveCount(0)
  const failedApply = mismatch.callsTo('/api/model/calibration').find((call) => call.method === 'POST')
  expect(JSON.parse(failedApply?.body ?? '{}')).toEqual({ job: 'job-acc-solve-1' })

  writeJson('calib-failures.json', { generatedAt: new Date().toISOString(), consoleErrors: capture.js })
  expect(capture.js, '失败路径 JS 异常').toEqual([])
})

test('[accept-calib-mobile] 校准四步在 412×915 / 360×880 可用', async ({ page }) => {
  test.setTimeout(300_000)
  const capture: ConsoleCapture = { js: [], network: [] }
  attachConsole(page, capture)
  await login(page)

  for (const viewport of VIEWPORTS.filter((item) => item.mobile)) {
    await page.setViewportSize({ width: viewport.width, height: viewport.height })
    const mock = await openCalibrationWithMock(page)
    for (const step of [1, 2, 3, 4]) {
      await page.locator('.c3-step[data-step="' + String(step) + '"]').click()
      await settle(page)
      const layout = (await page.evaluate(collectLayout)) as LayoutReport
      expect(layout.doc.scrollsHorizontally, viewport.id + ' 第 ' + String(step) + ' 步文档横向滚动').toBe(false)
      expect(
        layout.offenders,
        viewport.id + ' 第 ' + String(step) + ' 步有控件被裁到视口外: ' + JSON.stringify(layout.offenders)
      ).toEqual([])
      await page.screenshot({
        path: evidenceFile('calib-step' + String(step) + '-' + viewport.id + '.png'),
        fullPage: false
      })
    }
    // 第 2 步：组选择器 + 画板 + 保存按钮在首屏可达（不需要先滚到底才看见主操作）
    await page.locator('.c3-step[data-step="2"]').click()
    await expect(page.locator('.c3-group')).toBeVisible()
    await expect(page.locator('.c3-board__svg')).toBeVisible()
    await expect(page.locator('.c3-save')).toBeVisible()
    // 第 1 步：主操作按钮在首屏内（移动端要短：不能滚一整屏才看到"开始测量"）
    await page.locator('.c3-step[data-step="1"]').click()
    await settle(page)
    const startBox = await page.locator('.c3-start').boundingBox()
    expect(startBox, '开始测量按钮必须可见').not.toBeNull()
    // 量化证据：默认闭环（T380）后首屏还剩多少余量（写进日志，便于下次改动对比）。
    console.log('[accept-calib-mobile] ' + viewport.id + ' start.y=' + Math.round(startBox!.y) + ' viewport.h=' + viewport.height)
    expect(startBox!.y, '开始测量按钮不能掉出首屏（' + viewport.id + '）').toBeLessThan(viewport.height)
    await mock.close()
  }

  writeJson('calib-mobile.json', { generatedAt: new Date().toISOString(), consoleErrors: capture.js })
  expect(capture.js, '移动端校准 JS 异常').toEqual([])
})
