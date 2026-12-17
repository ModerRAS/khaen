/**
 * 移动端「触控目标」验收（2026-12-13 WebUI 验收 §5.2 的未修项，用户原话「手机上我甚至点不了」）。
 *
 * 判据（e2e/lib/touch-targets.ts）：
 *   - 412×915 / 360×880 两种手机视口；
 *   - 每个**可见、未禁用**的交互元素命中区 ≥ 44×44（命中区 = 元素盒 ∪ 关联 label ∪ ::before/::after 扩张）；
 *   - 正文行内文字链接豁免（强行 44px 会把段落拆散，报告里单列）；
 *   - 页面高度不得因放大命中区显著变长：与本文件里 **改前实测基线** 比，单页涨幅 ≤ 15%。
 *
 * 纪律：mock 后端 + 路由 mock，不碰设备、不出声。
 */
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { expect, test, type Page } from '@playwright/test'
import { collectTouchTargets, type TouchReport } from '../lib/touch-targets'
import { installCalibV3Mock } from '../lib/calib-mock'
import { E2E_ROOT } from '../lib/stack'

const EVIDENCE_DIR =
  process.env.KHAEN_ACCEPT_EVIDENCE ??
  path.resolve(E2E_ROOT, '..', '..', 'HANDOFF', '20261213-khaen-webui-prototype-v2-acceptance', 'evidence')

const PAGES = [
  { route: '/', id: 'overview' },
  { route: '/volume', id: 'volume' },
  { route: '/plan', id: 'plan' },
  { route: '/aes67', id: 'aes67' },
  { route: '/devices', id: 'devices' },
  { route: '/routing', id: 'routing' },
  { route: '/attrs', id: 'attrs' },
  { route: '/format', id: 'format' },
  { route: '/calibration', id: 'calibration' },
  { route: '/system', id: 'system' },
  { route: '/system/logs', id: 'system-logs' }
]

const MOBILE_VIEWPORTS = [
  { id: '412x915', width: 412, height: 915 },
  { id: '360x880', width: 360, height: 880 }
]

/**
 * **改前**（触控改造之前）逐页实测页高（.app-main.scrollHeight，CSS px）。
 *
 * 用途：钉住「放大命中区不得把页面显著拉长」。判定 = 改后 ≤ 基线 × 1.15。
 * 数字来源：同一条用例在**改 CSS 之前**跑出的 touch-targets.json（2026-12-13，mock 后端）。
 * 改后实测（2026-12-13 收尾，见报告 §6）：最大涨幅是校准页 +11.8%（0 输入 21px → 44px 的必然结果），
 * 其余 ≤ 8.3%；没有一页超过 15%。
 */
const BASELINE_HEIGHTS: Record<string, Record<string, number>> = {
  overview: { '412x915': 1390, '360x880': 1409 },
  volume: { '412x915': 973, '360x880': 1012 },
  plan: { '412x915': 1093, '360x880': 1183 },
  aes67: { '412x915': 859, '360x880': 877 },
  devices: { '412x915': 3179, '360x880': 5974 },
  routing: { '412x915': 859, '360x880': 824 },
  attrs: { '412x915': 896, '360x880': 1018 },
  format: { '412x915': 1003, '360x880': 1120 },
  calibration: { '412x915': 910, '360x880': 947 },
  system: { '412x915': 2722, '360x880': 3100 },
  'system-logs': { '412x915': 1181, '360x880': 1220 },
  'calibration-step1': { '412x915': 910, '360x880': 947 },
  'calibration-step2': { '412x915': 1520, '360x880': 1704 },
  'calibration-step3': { '412x915': 859, '360x880': 872 },
  'calibration-step4': { '412x915': 1001, '360x880': 1125 }
}
const HEIGHT_GROWTH_LIMIT = 1.15

const MIN_TARGET = 44

const MOCK_ORIGIN = 'http://127.0.0.1:' + String(process.env.KHAEN_ACCEPT_MOCK_PORT ?? 8931)
const ADMIN_PASSWORD = 'Accept-2026-12-13-Khaen9'
let SESSION_COOKIE: string | null = null

async function sessionCookie(): Promise<string> {
  if (SESSION_COOKIE !== null) return SESSION_COOKIE
  const body = JSON.stringify({ password: ADMIN_PASSWORD, confirm: ADMIN_PASSWORD })
  const headers = { 'content-type': 'application/json' }
  let response = await fetch(MOCK_ORIGIN + '/api/auth/setup', { method: 'POST', headers, body })
  if (!response.ok) {
    response = await fetch(MOCK_ORIGIN + '/api/auth/login', { method: 'POST', headers, body })
  }
  if (!response.ok) throw new Error('auth failed: HTTP ' + String(response.status))
  const cookies = response.headers.getSetCookie?.() ?? []
  const found = cookies.map((cookie) => cookie.split(';')[0] ?? '').find((cookie) => cookie.startsWith('khaen_session='))
  if (found === undefined) throw new Error('no khaen_session cookie')
  SESSION_COOKIE = found.slice('khaen_session='.length)
  return SESSION_COOKIE
}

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

async function settle(page: Page): Promise<void> {
  await page.waitForLoadState('domcontentloaded')
  const deadline = Date.now() + 20_000
  let quiet = 0
  while (Date.now() < deadline) {
    const pending = await page.evaluate(() => {
      const bar = document.querySelector('.app-busy, .el-loading-mask')
      return bar === null ? 0 : 1
    })
    if (pending === 0) {
      quiet += 1
      if (quiet >= 3) break
    } else {
      quiet = 0
    }
    await page.waitForTimeout(150)
  }
  await page.waitForTimeout(250)
}

interface SizeSummary {
  count: number
  minWidth: number
  minHeight: number
}

interface Sample {
  page: string
  viewport: string
  docHeight: number
  interactiveCount: number
  inlineLinkExempt: number
  undersized: TouchReport['undersized']
  svgHandles: Array<{ label: string; width: number; height: number }>
  sizes?: Record<string, SizeSummary>
}

/** 按「标签.首个类名」汇总本页命中区的最小尺寸（报告里做改前→改后对照）。 */
function summarizeSizes(report: TouchReport): Record<string, SizeSummary> {
  const out: Record<string, SizeSummary> = {}
  for (const target of report.all) {
    if (target.disabled) continue
    const key = target.tag + (target.cls.length === 0 ? '' : '.' + target.cls.split('.')[0])
    const entry = out[key] ?? { count: 0, minWidth: 9999, minHeight: 9999 }
    entry.count += 1
    entry.minWidth = Math.min(entry.minWidth, target.width)
    entry.minHeight = Math.min(entry.minHeight, target.height)
    out[key] = entry
  }
  return out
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

/** SVG 里的曲线圆点（role=slider）：密集数据编辑器，单独记录、不进 44px 断言（报告里说明原因）。 */
function splitSvgHandles(report: TouchReport): { others: TouchReport['undersized']; svg: Array<{ label: string; width: number; height: number }> } {
  const svg: Array<{ label: string; width: number; height: number }> = []
  const others: TouchReport['undersized'] = []
  for (const target of report.undersized) {
    const isSvgHandle = target.kind === 'slider' && target.tag === 'circle'
    if (isSvgHandle) {
      svg.push({ label: target.label, width: target.width, height: target.height })
      continue
    }
    others.push(target)
  }
  return { others, svg }
}

test('[accept-touch-targets] 手机视口每个交互元素命中区 ≥44×44 + 页高不显著变长', async ({ page }) => {
  test.setTimeout(600_000)
  await login(page)
  const samples: Sample[] = []

  for (const viewport of MOBILE_VIEWPORTS) {
    await page.setViewportSize({ width: viewport.width, height: viewport.height })
    for (const spec of PAGES) {
      await page.goto(spec.route, { waitUntil: 'domcontentloaded' })
      await page.waitForSelector('.app-shell', { timeout: 30_000 })
      await settle(page)
      const report = (await page.evaluate(collectTouchTargets, { min: MIN_TARGET })) as TouchReport
      const split = splitSvgHandles(report)
      samples.push({
        page: spec.id,
        viewport: viewport.id,
        docHeight: report.docHeight,
        interactiveCount: report.interactiveCount,
        inlineLinkExempt: report.inlineLinkExempt,
        undersized: split.others,
        svgHandles: split.svg,
        sizes: summarizeSizes(report)
      })
      fs.mkdirSync(EVIDENCE_DIR, { recursive: true })
      await page.screenshot({ path: evidenceFile('touch-' + spec.id + '-' + viewport.id + '.png'), fullPage: false })
    }

    // 校准四步：每步都量（第 2 步画板、第 3 步求解、第 4 步应用/回滚的控件都不同）
    const mock = await installCalibV3Mock(page, { runningPolls: 2 })
    await page.goto('/calibration', { waitUntil: 'domcontentloaded' })
    await page.waitForSelector('.c3-steps', { timeout: 30_000 })
    await settle(page)
    for (const step of [1, 2, 3, 4]) {
      await page.locator('.c3-step[data-step="' + String(step) + '"]').click()
      await settle(page)
      const report = (await page.evaluate(collectTouchTargets, { min: MIN_TARGET })) as TouchReport
      const split = splitSvgHandles(report)
      samples.push({
        page: 'calibration-step' + String(step),
        viewport: viewport.id,
        docHeight: report.docHeight,
        interactiveCount: report.interactiveCount,
        inlineLinkExempt: report.inlineLinkExempt,
        undersized: split.others,
        svgHandles: split.svg,
        sizes: summarizeSizes(report)
      })
    }
    await mock.close()
  }

  const undersized = samples.flatMap((sample) =>
    sample.undersized.map((target) => ({
      key: sample.page + '@' + sample.viewport,
      kind: target.kind,
      cls: target.cls,
      label: target.label,
      size: target.width + '×' + target.height,
      own: target.ownWidth + '×' + target.ownHeight,
      expandedBy: target.expandedBy,
      testid: target.testid
    }))
  )

  const heights: Record<string, Record<string, number>> = {}
  for (const sample of samples) {
    heights[sample.page] = heights[sample.page] ?? {}
    heights[sample.page][sample.viewport] = sample.docHeight
  }

  writeJson('touch-targets.json', {
    generatedAt: new Date().toISOString(),
    minTarget: MIN_TARGET,
    growthLimit: HEIGHT_GROWTH_LIMIT,
    samples: samples.map((sample) => ({
      page: sample.page,
      viewport: sample.viewport,
      docHeight: sample.docHeight,
      interactiveCount: sample.interactiveCount,
      inlineLinkExempt: sample.inlineLinkExempt,
      undersizedCount: sample.undersized.length,
      svgHandles: sample.svgHandles,
      sizes: sample.sizes
    })),
    undersized,
    heights,
    svgHandleSample: samples.flatMap((sample) =>
      sample.svgHandles.slice(0, 3).map((handle) => ({ key: sample.page + '@' + sample.viewport, ...handle }))
    )
  })

  // ① 硬判据：没有命中区不足 44×44 的可点控件
  expect(
    undersized.map(
      (item) => item.key + ' ' + item.kind + '.' + item.cls + ' 「' + item.label + '」 ' + item.size + '（元素 ' + item.own + '）'
    ),
    '移动端命中区 < 44×44 的控件'
  ).toEqual([])

  // ② 硬判据：页高不显著变长（与改前基线比）
  const grown = Object.entries(heights).flatMap(([pageId, byViewport]) =>
    Object.entries(byViewport)
      .filter(([viewportId, docHeight]) => {
        const baseline = BASELINE_HEIGHTS[pageId]?.[viewportId]
        return typeof baseline === 'number' && docHeight > baseline * HEIGHT_GROWTH_LIMIT
      })
      .map(([viewportId, docHeight]) => {
        const baseline = BASELINE_HEIGHTS[pageId]?.[viewportId] ?? 0
        return pageId + '@' + viewportId + ' ' + String(baseline) + ' → ' + String(docHeight) + ' (+' + String(Math.round(((docHeight - baseline) / baseline) * 100)) + '%)'
      })
  )
  expect(grown, '放大命中区后页高涨幅超过 ' + String(Math.round((HEIGHT_GROWTH_LIMIT - 1) * 100)) + '%').toEqual([])
})

/* ------------------------------------------------------------------ 路由页手机编辑器 + 底部面板 */

/**
 * 路由页在契约 mock 下没有数据（mock 不实现 /api/routing），手机上只会看到错误态 ——
 * 而「抽屉里的滑杆把手」正是用户点名要修的地方。这里用 e2e/fixtures/device-routing.json
 * （与 routing-mobile-edit.spec.ts 同一份只读夹具）在浏览器侧拦 GET /api/routing，
 * 让手机编辑器与两个底部面板真的渲染出来，再量命中区。写请求一律不放行（本用例只读）。
 */
test('[accept-touch-targets-routing] 路由手机编辑器 + 底部面板（滑杆/勾选/按钮）命中区 ≥44×44', async ({ page }) => {
  test.setTimeout(300_000)
  await login(page)

  const fixturePath = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', 'fixtures', 'device-routing.json')
  const fixture = JSON.parse(fs.readFileSync(fixturePath, 'utf8')) as Record<string, unknown> & { version?: number }

  await page.route('**/api/routing', async (route) => {
    if (route.request().method() !== 'GET') {
      await route.abort()
      return
    }
    await route.fulfill({
      status: 200,
      contentType: 'application/json',
      body: JSON.stringify({
        ...fixture,
        version: fixture.version ?? 1,
        config_version: fixture.version ?? 1,
        empty: Array.isArray(fixture.cells) ? (fixture.cells as unknown[]).length === 0 : true
      })
    })
  })

  const samples: Array<{ viewport: string; where: string; docHeight: number; undersized: TouchReport['undersized']; interactiveCount: number }> = []

  for (const viewport of MOBILE_VIEWPORTS) {
    await page.setViewportSize({ width: viewport.width, height: viewport.height })
    await page.goto('/routing', { waitUntil: 'domcontentloaded' })
    await page.waitForSelector('[data-testid="routing-mobile"]', { timeout: 30_000 })
    await settle(page)

    const measure = async (where: string, root?: string): Promise<void> => {
      const options: { min: number; root?: string } = { min: MIN_TARGET }
      if (root !== undefined) options.root = root
      const report = (await page.evaluate(collectTouchTargets, options)) as TouchReport
      const split = splitSvgHandles(report)
      samples.push({
        viewport: viewport.id,
        where,
        docHeight: report.docHeight,
        undersized: split.others,
        interactiveCount: report.interactiveCount,
        sizes: summarizeSizes(report)
      })
    }

    await measure('page')

    // 展开第一行 → 「+ 添加连接」→ 选择面板（勾选框列表）→ 下一步（滑杆 + 数字框）
    const firstRow = page.locator('[data-testid="routing-mobile"] .rmob-row').first()
    await firstRow.locator('.rmob-head').click()
    await measure('editor-row')
    await firstRow.locator('[data-testid="connect-add"]').click()
    await page.waitForSelector('.k-sheet', { timeout: 15_000 })
    await measure('sheet-select', '.k-sheet')
    const pickItem = page.locator('.k-sheet .pick-item').first()
    if ((await pickItem.count()) > 0) {
      await pickItem.click()
      await page.locator('[data-testid="picker-next"]').click()
      await page.waitForSelector('[data-testid="picker-gains"]', { timeout: 15_000 })
      await measure('sheet-gain', '.k-sheet')
    }
    await page.locator('.k-sheet__close').click()
    await page.waitForSelector('.k-sheet', { state: 'detached', timeout: 15_000 })

    // 编辑已有连接（增益滑杆 + 数字框 + 断开/保存）
    const link = page.locator('[data-testid="routing-mobile"] .rmob-link').first()
    if ((await link.count()) > 0) {
      await link.click()
      await page.waitForSelector('.k-sheet', { timeout: 15_000 })
      await measure('sheet-edit', '.k-sheet')
      await page.locator('.k-sheet__close').click()
      await page.waitForSelector('.k-sheet', { state: 'detached', timeout: 15_000 })
    }
  }

  const undersized = samples.flatMap((sample) =>
    sample.undersized.map((target) => ({
      key: sample.where + '@' + sample.viewport,
      kind: target.kind,
      cls: target.cls,
      label: target.label,
      size: target.width + '×' + target.height,
      own: target.ownWidth + '×' + target.ownHeight
    }))
  )

  writeJson('touch-targets-routing.json', {
    generatedAt: new Date().toISOString(),
    minTarget: MIN_TARGET,
    samples: samples.map((sample) => ({
      viewport: sample.viewport,
      where: sample.where,
      interactiveCount: sample.interactiveCount,
      undersizedCount: sample.undersized.length
    })),
    undersized
  })

  expect(
    undersized.map((item) => item.key + ' ' + item.kind + '.' + item.cls + ' 「' + item.label + '」 ' + item.size),
    '路由手机编辑器/底部面板里命中区 < 44×44 的控件'
  ).toEqual([])
})
