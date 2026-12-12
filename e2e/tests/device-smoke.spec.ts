/**
 * 部署门禁 · 第三段（D-042）：装机后 · **浏览器侧**，BASE_URL 指向**设备**。
 *
 * 为什么要单独有这一段：前两段（发布件/CI、verify-deploy.sh 的设备侧探针）只能证明
 * 「文件对、进程对、接口回得出 JSON」。历史上有四条低级错误是这样漏出去的：整页白屏、
 * 用户一点就 403、侧栏折叠压住内容、路由矩阵表头压格子 —— 单测与类型检查全绿，
 * 因为它们是**渲染后的几何事实**与**真实写请求**，不在逻辑层。
 *
 * 判据（与 D-042 第 3 段逐条对应）：
 *   1. 逐个路由（路由表从 webui/src/router/index.ts 读，不手抄）都渲染出主内容；
 *   2. 每个路由 console error = 0、pageerror = 0、资源 404 = 0；
 *   3. 写路径：在 /volume 真的用鼠标点一次滑杆（页面自己的 client 发请求）→ 非 403；
 *      2xx 且回读一致；最后还原原值并确认；
 *   4. 折叠侧栏后侧栏与主内容矩形不相交；
 *   5. 路由矩阵横向滚动 0 / 中 / 最大三处：表头单元格不与数据格相交。
 *
 * 纪律（照实失败，不放宽）：
 *   - 控件被禁用、页面是空状态、路由解析不出来 —— 都算**红**，不写 test.skip；
 *     唯一的 skip 是「没给设备凭据」，因为那时根本不是一次设备验收。
 *   - 不点静音开关：设备上解除静音属于「出声前置动作」（工作区 AGENTS.md 5.1），
 *     门禁脚本不许顺手把设备解除静音。软件总音量是数字域增益（D-030），改它不出声。
 *   - 凭据只从环境变量读，不落盘、不进报告。
 *
 * 跑法：
 *   BASE_URL=http://192.168.63.222 KHAEN_DEPLOY_PASSWORD='...' \
 *     npx playwright test --config=playwright.device.config.ts
 *   （或 cd e2e && npm run test:device）
 */
import { expect, test, type BrowserContext, type Page } from '@playwright/test'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { shot, writeResult } from '../lib/run'

const HERE = path.dirname(fileURLToPath(import.meta.url))
const REPO_ROOT = path.resolve(HERE, '..', '..')
/** 路由表的唯一事实源：不许在测试里手抄路由清单。 */
const ROUTER_FILE = path.join(REPO_ROOT, 'webui', 'src', 'router', 'index.ts')

/** 被测设备（默认 N150 的 daemon）。 */
const BASE_URL = (process.env.BASE_URL ?? process.env.KHAEN_DEVICE_BASE_URL ?? 'http://192.168.63.222').replace(/\/+$/, '')
/** 存管理员密码的环境变量名（与 deploy/verify-deploy.sh 的 --password-env 同一套习惯）。 */
const PASSWORD_ENV = process.env.KHAEN_DEVICE_PASSWORD_ENV ?? 'KHAEN_DEPLOY_PASSWORD'
const PASSWORD = process.env[PASSWORD_ENV] ?? process.env.KHAEN_DEVICE_PASSWORD ?? ''

/** 设备上的控制台视口（桌面浏览器；与手机端 E2E 的矩阵是两回事）。 */
const VIEWPORT = {
  width: Number(process.env.KHAEN_DEVICE_VIEWPORT_WIDTH ?? 1440),
  height: Number(process.env.KHAEN_DEVICE_VIEWPORT_HEIGHT ?? 900)
}

interface RouteEntry {
  /** 完整路径（以 / 开头）。 */
  path: string
  /** 路由名（解析不到为 null）。 */
  name: string | null
}

/**
 * 从 webui/src/router/index.ts 的 routes 数组里解析页面路由。
 *
 * 为什么解析源码而不是 import：路由模块 import 了 .vue 组件，Playwright 的 Node 运行时
 * 解不了；而「手抄一份路由清单」正是要避免的事（手抄会和真实路由表漂移）。
 *
 * 规则（与文件实际结构对应；路由表改结构时先改这里）：
 *   - 带 redirect: 的条目是重定向，不是页面 → 跳过；
 *   - 路径含 : 或 * 的是参数/通配路由 → 跳过；
 *   - 子路由写的是相对路径（volume），补成 /volume；空路径（概览）是 /；
 *   - /login 在 AppShell 之外（公开页），不属于控制台路由 → 跳过。
 */
function readRoutesFromRouter(source: string): RouteEntry[] {
  const lines = source.split(/\r?\n/)
  const found: RouteEntry[] = []
  for (let i = 0; i < lines.length; i += 1) {
    const match = lines[i].match(/path:\s*'([^']*)'/)
    if (!match) continue
    const raw = match[1]
    // 收集这个 route 对象的剩余行：到对象自己的结束行（trim 后以 } 开头）为止。
    const chunk: string[] = []
    for (let j = i; j < Math.min(lines.length, i + 14); j += 1) {
      chunk.push(lines[j])
      if (j > i && lines[j].trim().startsWith('}')) break
    }
    const text = chunk.join('\n')
    if (/redirect\s*:/.test(text)) continue
    if (raw.includes(':') || raw.includes('*')) continue
    const nameMatch = text.match(/name:\s*'([^']+)'/)
    const full = raw === '' ? '/' : raw.startsWith('/') ? raw : '/' + raw
    if (full === '/login') continue
    found.push({ path: full, name: nameMatch ? nameMatch[1] : null })
  }
  const seen = new Set<string>()
  const unique: RouteEntry[] = []
  for (const entry of found) {
    if (seen.has(entry.path)) continue
    seen.add(entry.path)
    unique.push(entry)
  }
  return unique
}

/** console / pageerror / 资源 404 采集器（每个路由前 reset）。 */
interface Recorder {
  consoleErrors: string[]
  pageErrors: string[]
  notFound: string[]
  /** 所有非 2xx/3xx 的响应（带 URL+状态），失败时用于定位是哪个端点。 */
  httpErrors: string[]
}

function attachRecorder(page: Page): Recorder {
  const recorder: Recorder = { consoleErrors: [], pageErrors: [], notFound: [], httpErrors: [] }
  page.on('console', (message) => {
    if (message.type() !== 'error') return
    recorder.consoleErrors.push(message.text().slice(0, 400))
  })
  page.on('pageerror', (error: Error) => {
    recorder.pageErrors.push((error.stack ?? error.name + ': ' + error.message).slice(0, 600))
  })
  page.on('response', (response) => {
    const status = response.status()
    if (status >= 400) recorder.httpErrors.push(status + ' ' + response.url())
    if (status === 404) recorder.notFound.push(response.url())
  })
  return recorder
}

function resetRecorder(recorder: Recorder): void {
  recorder.consoleErrors.length = 0
  recorder.pageErrors.length = 0
  recorder.notFound.length = 0
  recorder.httpErrors.length = 0
}

/** 这次是不是一次真正的设备验收（没凭据就不是，直接 skip 而不是假装通过）。 */
function requireDeviceCredentials(): void {
  test.skip(
    PASSWORD.length === 0,
    '需要设备管理员密码：环境变量 ' + PASSWORD_ENV + '（凭据只从环境变量读，不落盘）'
  )
}

/** 用真实 HTTP 登录一次，把会话 cookie 交给浏览器上下文（不在页面里手工塞 token）。 */
async function loginStorageState(playwrightApi: typeof import('@playwright/test').request): Promise<unknown> {
  const api = await playwrightApi.newContext({ baseURL: BASE_URL, ignoreHTTPSErrors: true })
  try {
    const response = await api.post('/api/auth/login', { data: { password: PASSWORD } })
    const text = await response.text()
    expect(
      response.ok(),
      '设备登录失败：HTTP ' + response.status() + ' ' + text.slice(0, 200) + '（401=密码错，429=限速，409=还没 setup）'
    ).toBeTruthy()
    return await api.storageState()
  } finally {
    await api.dispose()
  }
}

// 注意：**导航传进来的 page**，不要自己 newPage。否则调用方手里的 page 还是 about:blank，
// 判据会对着空白页跑（2026-12-13 本地栈实测踩到：aside 找不到、矩阵找不到，全因为看错了 page）。
async function openDevicePage(page: Page, routePath: string): Promise<void> {
  await page.goto(BASE_URL + routePath, { waitUntil: 'domcontentloaded' })
  // 前端有轮询，networkidle 可能永不到来：等壳挂上 + 一点首屏数据时间。
  await page.waitForSelector('.app-shell', { timeout: 15_000 }).catch(() => undefined)
  await page.waitForTimeout(800)
}

interface VolumeRead {
  status: number
  available: boolean
  db: number | null
  muted: boolean | null
  source: string | null
  reason: string | null
}

async function readVolume(page: Page): Promise<VolumeRead> {
  const response = await page.request.get(BASE_URL + '/api/volume')
  const text = await response.text()
  let body: Record<string, unknown> = {}
  try {
    body = JSON.parse(text) as Record<string, unknown>
  } catch {
    body = {}
  }
  const num = (value: unknown): number | null => (typeof value === 'number' && Number.isFinite(value) ? value : null)
  return {
    status: response.status(),
    available: body.available === true,
    db: num(body.db),
    muted: typeof body.muted === 'boolean' ? body.muted : null,
    source: typeof body.source === 'string' ? body.source : null,
    reason: typeof body.reason === 'string' ? body.reason : null
  }
}

/** GET /api/auth/session 拿 CSRF（写请求必须带；还原就用它精确回写）。 */
async function sessionCsrf(page: Page): Promise<string> {
  const response = await page.request.get(BASE_URL + '/api/auth/session')
  const text = await response.text()
  expect(response.ok(), 'GET /api/auth/session 失败：HTTP ' + response.status() + ' ' + text.slice(0, 200)).toBeTruthy()
  const body = JSON.parse(text) as { csrf?: unknown }
  expect(typeof body.csrf, 'session 响应没有 csrf').toBe('string')
  return body.csrf as string
}

/** 浏览器上下文：带设备登录态 + 固定视口（真机验收要可复现）。 */
async function deviceContext(
  browser: import('@playwright/test').Browser,
  storageState: unknown
): Promise<BrowserContext> {
  return await browser.newContext({
    viewport: VIEWPORT,
    storageState: storageState as never,
    locale: 'zh-CN',
    timezoneId: 'Asia/Shanghai',
    reducedMotion: 'reduce',
    ignoreHTTPSErrors: true
  })
}

// ---------------------------------------------------------------- 用例 1
test('[device] 路由表取自 webui/src/router（不是手抄）：解析出页面路由', async () => {
  expect(fs.existsSync(ROUTER_FILE), '找不到路由表：' + ROUTER_FILE).toBeTruthy()
  const routes = readRoutesFromRouter(fs.readFileSync(ROUTER_FILE, 'utf8'))
  writeResult('device-smoke-routes-parsed', { routerFile: ROUTER_FILE, target: BASE_URL, routes })
  // 解析器坏掉时必须是红，而不是「零个路由、零个失败」的假绿。
  expect(routes.length, '解析出的页面路由太少（路由表结构变了？）：' + JSON.stringify(routes)).toBeGreaterThanOrEqual(10)
  expect(new Set(routes.map((route) => route.path)).size, '路由路径有重复').toBe(routes.length)
  for (const route of routes) {
    expect(route.path.startsWith('/'), '路由路径必须以 / 开头：' + route.path).toBeTruthy()
  }
})

// ---------------------------------------------------------------- 用例 2
test('[device] 每个路由：主内容渲染 + console/pageerror 0 + 资源 404 = 0', async ({ browser, playwright }) => {
  requireDeviceCredentials()
  const context = await deviceContext(browser, await loginStorageState(playwright.request))
  const routes = readRoutesFromRouter(fs.readFileSync(ROUTER_FILE, 'utf8'))
  const page = await context.newPage()
  const recorder = attachRecorder(page)
  const failures: string[] = []
  const rows: Array<Record<string, unknown>> = []
  try {
    for (const route of routes) {
      resetRecorder(recorder)
      const started = Date.now()
      await page.goto(BASE_URL + route.path, { waitUntil: 'domcontentloaded' })
      await page.waitForSelector('.app-shell', { timeout: 15_000 }).catch(() => undefined)
      await page.waitForTimeout(800)

      const facts = await page.evaluate(() => {
        const main = document.querySelector('main.app-main')
        const content = document.querySelector('.app-content')
        const rect = main ? main.getBoundingClientRect() : null
        const contentRect = content ? content.getBoundingClientRect() : null
        return {
          url: location.href,
          path: location.pathname,
          bodyTextLength: (document.body.innerText ?? '').trim().length,
          mainHeight: rect ? rect.height : 0,
          mainWidth: rect ? rect.width : 0,
          contentHeight: contentRect ? contentRect.height : 0,
          pageTitle: (document.querySelector('.k-pagehead h1')?.textContent ?? '').trim()
        }
      })

      const routeFailures: string[] = []
      if (facts.bodyTextLength === 0) routeFailures.push('document.body 文本为空（白屏）')
      if (!(facts.mainHeight > 0)) routeFailures.push('main.app-main 高度为 0（实测 ' + facts.mainHeight + '）')
      if (!(facts.mainWidth > 0)) routeFailures.push('main.app-main 宽度为 0（实测 ' + facts.mainWidth + '）')
      if (recorder.consoleErrors.length > 0) {
        const hints = recorder.httpErrors.length > 0 ? '（本轮非 2xx 响应：' + recorder.httpErrors.slice(0, 4).join(' | ') + '）' : ''
        routeFailures.push(recorder.consoleErrors.length + ' 条 console.error：' + recorder.consoleErrors.slice(0, 3).join(' | ') + hints)
      }
      if (recorder.pageErrors.length > 0) {
        routeFailures.push(recorder.pageErrors.length + ' 条 pageerror：' + recorder.pageErrors.slice(0, 2).join(' | '))
      }
      if (recorder.notFound.length > 0) {
        routeFailures.push(recorder.notFound.length + ' 个资源 404：' + recorder.notFound.slice(0, 3).join(' | '))
      }
      // 登录态丢了会被导到 /login：那也是红（真机上说明会话/鉴权坏了）。
      if (facts.path === '/login') routeFailures.push('被重定向到 /login（会话无效或鉴权坏了）')
      else if (route.path !== facts.path) routeFailures.push('期望路径 ' + route.path + '，实际 ' + facts.path)

      await shot(page, 'device-' + String(route.name ?? route.path.replace(/\//g, '_')).replace(/[^A-Za-z0-9_-]/g, '_'))
      rows.push({ route: route.path, name: route.name, elapsedMs: Date.now() - started, facts, consoleErrors: recorder.consoleErrors.slice(0, 5), pageErrors: recorder.pageErrors.slice(0, 3), notFound: recorder.notFound.slice(0, 5), httpErrors: recorder.httpErrors.slice(0, 10), failures: routeFailures })
      for (const item of routeFailures) failures.push(route.path + ': ' + item)
    }
    writeResult('device-smoke-routes', { target: BASE_URL, viewport: VIEWPORT, routes, rows, failures })
    expect(failures, failures.join('\n')).toEqual([])
  } finally {
    await context.close()
  }
})

// ---------------------------------------------------------------- 用例 3
test('[device] 写路径 /volume：真的点一次滑杆 → 非 403 + 回读一致 + 还原', async ({ browser, playwright }) => {
  requireDeviceCredentials()
  const context = await deviceContext(browser, await loginStorageState(playwright.request))
  const page = await context.newPage()
  const writes: Array<{ method: string; path: string; status: number; body: string }> = []
  page.on('response', (response) => {
    const request = response.request()
    if (request.method() === 'GET') return
    let pathname = ''
    try {
      pathname = new URL(response.url()).pathname
    } catch {
      return
    }
    if (!pathname.startsWith('/api/')) return
    const entry = { method: request.method(), path: pathname, status: response.status(), body: '' }
    writes.push(entry)
    void response
      .text()
      .then((text) => {
        entry.body = text
      })
      .catch(() => undefined)
  })
  const record: Record<string, unknown> = { target: BASE_URL }
  try {
    await openDevicePage(page, '/volume')
    const before = await readVolume(page)
    record.before = before
    // available=false 不 skip：设备上 /api/volume 不可回读本身就是数据面没接线，必须红。
    expect(
      before.available,
      '/api/volume 不可回读（available=false, source=' + String(before.source) + ', reason=' + String(before.reason) +
        '）：设备上 rt-host 数据面没接线，写路径无法验收'
    ).toBeTruthy()
    expect(typeof before.db, '/api/volume 的 db 不是数字（不编数值，也不跳过）').toBe('number')
    const original = before.db as number

    const slider = page.locator('input.volume-slider[type=range]').first()
    await expect(slider, '/volume 页找不到音量滑杆（控件接线断了）').toHaveCount(1)
    await expect(slider, '音量滑杆被禁用（available=false 或 busy）').toBeEnabled()

    const min = Number((await slider.getAttribute('min')) ?? '-60')
    const max = Number((await slider.getAttribute('max')) ?? '0')
    // 把 dB 值换成滑轨上的 x 比例：用真鼠标点在轨道上，走页面自己的 v-model + @change。
    const ratioFor = (db: number): number => {
      if (!(max > min)) return 0.5
      return Math.min(0.98, Math.max(0.02, (db - min) / (max - min)))
    }
    // 目标值离原值足够远：滑杆有 step 量化，取太近会「写成功但没变化」，那条写路径就没被证明。
    const target = original <= -30 ? Math.min(max, -6) : -30
    const box = await slider.boundingBox()
    expect(box, '拿不到滑杆几何（不可见？）').toBeTruthy()
    const track = box as { x: number; y: number; width: number; height: number }

    const putPromise = page.waitForResponse(
      (response) => response.request().method() === 'PUT' && new URL(response.url()).pathname === '/api/volume',
      { timeout: 15_000 }
    )
    await page.mouse.click(track.x + track.width * ratioFor(target), track.y + track.height / 2)
    const putResponse = await putPromise
    await page.waitForTimeout(900)
    const actual = Number(await slider.inputValue())
    record.control = { kind: 'mouse-click-on-slider', min, max, target, actual, box: track }
    record.put = { status: putResponse.status(), body: (await putResponse.text()).slice(0, 400) }

    const nonGet = writes.filter((entry) => entry.method !== 'GET')
    record.writes = nonGet
    const forbidden = nonGet.filter((entry) => entry.status === 403 || entry.status === 401)
    expect(
      forbidden.length,
      '写请求出现 403/401（缺 CSRF / 未认证，用户一点就失败的正是这个）：' + JSON.stringify(forbidden.slice(0, 3))
    ).toBe(0)
    expect(putResponse.status(), 'PUT /api/volume 不是 2xx：HTTP ' + putResponse.status()).toBeLessThan(300)
    expect(actual, '点的位置没把滑杆改到目标附近（实测 ' + actual + '，目标 ' + target + '）').not.toBe(original)

    const after = await readVolume(page)
    record.after = after
    expect(after.db, 'PUT 之后回读不到 db').not.toBeNull()
    expect(
      Math.abs((after.db as number) - actual),
      '回读 ' + String(after.db) + ' 与滑杆/写入值 ' + actual + ' 不符'
    ).toBeLessThan(0.01)

    // 还原：用精确值回写（滑杆有 step 量化，未必能精确落回原值），必须回读确认。
    const csrf = await sessionCsrf(page)
    const restore = await page.request.put(BASE_URL + '/api/volume', {
      headers: { 'X-KHAEN-CSRF': csrf },
      data: { db: original }
    })
    const restoreText = await restore.text()
    record.restore = { status: restore.status(), body: restoreText.slice(0, 400) }
    expect(restore.status(), '还原失败：HTTP ' + restore.status() + ' ' + restoreText.slice(0, 200)).toBeLessThan(300)
    const restored = await readVolume(page)
    record.restored = restored
    expect(
      restored.db !== null && Math.abs((restored.db as number) - original) < 0.01,
      '还原后回读 ' + String(restored.db) + ' != 原值 ' + original + '（设备音量可能被留在非默认值）'
    ).toBeTruthy()

    await shot(page, 'device-volume-write')
  } finally {
    writeResult('device-smoke-write-path', record)
    await context.close()
  }
})

// ---------------------------------------------------------------- 用例 4
test('[device] 折叠侧栏：侧栏与主内容矩形不相交', async ({ browser, playwright }) => {
  requireDeviceCredentials()
  const context = await deviceContext(browser, await loginStorageState(playwright.request))
  const page = await context.newPage()
  const record: Record<string, unknown> = { target: BASE_URL, viewport: VIEWPORT }
  try {
    await openDevicePage(page, '/')
    interface Box {
      left: number
      right: number
      top: number
      bottom: number
      width: number
      height: number
    }
    const geometry = async (): Promise<{ sidebar: Box | null; main: Box | null; position: string }> =>
      await page.evaluate(() => {
        const rectOf = (node: Element | null) => {
          if (node === null) return null
          const rect = node.getBoundingClientRect()
          return { left: rect.left, right: rect.right, top: rect.top, bottom: rect.bottom, width: rect.width, height: rect.height }
        }
        const sidebar = document.querySelector('aside.app-sidebar')
        return {
          sidebar: rectOf(sidebar),
          main: rectOf(document.querySelector('main.app-main')),
          position: sidebar === null ? 'missing' : window.getComputedStyle(sidebar).position
        }
      })

    const before = await geometry()
    record.before = before
    expect(before.sidebar, '页面上没有 aside.app-sidebar（壳没渲染？）').not.toBeNull()
    expect(before.main, '页面上没有 main.app-main').not.toBeNull()

    const toggle = page.locator('.brand__collapse').first()
    await expect(toggle, '找不到折叠按钮 .brand__collapse').toHaveCount(1)
    await toggle.click()
    await page.waitForTimeout(500)

    const after = await geometry()
    record.after = after
    expect(after.sidebar, '折叠后侧栏消失了（不是折叠？）').not.toBeNull()
    // 折叠必须真的发生，否则「不相交」是空的通过。
    expect(
      (after.sidebar as Box).width,
      '点了折叠按钮但侧栏宽度没变（' + (before.sidebar as Box).width + ' → ' + (after.sidebar as Box).width + '）'
    ).toBeLessThan((before.sidebar as Box).width)

    const a = after.sidebar as Box
    const b = after.main as Box
    const overlapWidth = Math.min(a.right, b.right) - Math.max(a.left, b.left)
    const overlapHeight = Math.min(a.bottom, b.bottom) - Math.max(a.top, b.top)
    const overlapArea = Math.max(0, overlapWidth) * Math.max(0, overlapHeight)
    record.overlapArea = overlapArea
    record.sidebarPosition = after.position
    if (after.position !== 'fixed') {
      // 抽屉式侧栏（position: fixed）本来就是浮层、故意盖住内容；桌面布局必须不相交。
      expect(
        overlapArea,
        '折叠后侧栏与主内容相交 ' + Math.round(overlapArea) + ' px²（侧栏 right=' + a.right + '，主内容 left=' + b.left + '）'
      ).toBeLessThanOrEqual(1)
    }

    await shot(page, 'device-sidebar-collapse')
    // 收尾：展开回来（旧 bug 正是「折叠后压住内容」，展开态也要能回到原样）。
    await toggle.click().catch(() => undefined)
    await page.waitForTimeout(300)
    const expandedAgain = await geometry()
    record.expandedAgain = expandedAgain
    if (!(before.sidebar === null)) {
      record.expandRestoredWidth = (expandedAgain.sidebar as Box | null)?.width ?? null
    }
  } finally {
    writeResult('device-smoke-sidebar', record)
    await context.close()
  }
})

// ---------------------------------------------------------------- 用例 5
test('[device] 路由矩阵横向滚动 0/中/最大：表头单元格不与数据格相交', async ({ browser, playwright }) => {
  requireDeviceCredentials()
  const context = await deviceContext(browser, await loginStorageState(playwright.request))
  const page = await context.newPage()
  const record: Record<string, unknown> = { target: BASE_URL, viewport: VIEWPORT }
  try {
    await openDevicePage(page, '/routing')
    const wrap = page.locator('.k-mx-wrap').first()
    await expect(wrap, '/routing 没有 .k-mx-wrap（矩阵是空状态或没接线）').toHaveCount(1)

    const range = await wrap.evaluate((node) => ({ scrollWidth: node.scrollWidth, clientWidth: node.clientWidth }))
    record.scrollRange = range
    const maxScroll = Math.max(0, range.scrollWidth - range.clientWidth)
    const steps: Array<{ label: string; left: number }> = [
      { label: '0', left: 0 },
      { label: 'mid', left: Math.round(maxScroll / 2) },
      { label: 'max', left: maxScroll }
    ]

    const failures: string[] = []
    const rows: Array<Record<string, unknown>> = []
    for (const step of steps) {
      await wrap.evaluate((node, left) => {
        node.scrollLeft = left
      }, step.left)
      await page.waitForTimeout(250)
      const measured = await page.evaluate(() => {
        const rects = (selector: string, limit: number) =>
          Array.from(document.querySelectorAll(selector))
            .slice(0, limit)
            .map((node) => {
              const rect = node.getBoundingClientRect()
              return {
                text: (node.textContent ?? '').replace(/\s+/g, ' ').trim().slice(0, 24),
                left: rect.left,
                right: rect.right,
                top: rect.top,
                bottom: rect.bottom
              }
            })
        const wrapNode = document.querySelector('.k-mx-wrap')
        return {
          scrollLeft: wrapNode === null ? -1 : Math.round(wrapNode.scrollLeft),
          headers: rects('.k-mx thead th', 120),
          cells: rects('.k-mx tbody td.c', 400)
        }
      })
      const overlaps: string[] = []
      for (const header of measured.headers) {
        for (const cell of measured.cells) {
          const w = Math.min(header.right, cell.right) - Math.max(header.left, cell.left)
          const h = Math.min(header.bottom, cell.bottom) - Math.max(header.top, cell.top)
          if (w > 1 && h > 1) {
            overlaps.push('表头「' + header.text + '」压住数据格「' + cell.text + '」重叠 ' + Math.round(w * h) + ' px²')
            if (overlaps.length >= 5) break
          }
        }
        if (overlaps.length >= 5) break
      }
      rows.push({
        step: step.label,
        requestedLeft: step.left,
        scrollLeft: measured.scrollLeft,
        headers: measured.headers.length,
        cells: measured.cells.length,
        overlaps
      })
      for (const item of overlaps) failures.push('scroll ' + step.label + ': ' + item)
    }
    record.rows = rows
    // 矩阵没有表头/数据格 = 没测到东西，不能算通过。
    expect(rows[0].cells as number, '矩阵里没有数据格（td.c）：没有可判定的内容，不能算通过').toBeGreaterThan(0)
    expect(rows[0].headers as number, '矩阵里没有表头单元格（thead th）').toBeGreaterThan(0)
    expect(failures, failures.join('\n')).toEqual([])
    await shot(page, 'device-matrix-scroll')
  } finally {
    writeResult('device-smoke-matrix', record)
    await context.close()
  }
})
