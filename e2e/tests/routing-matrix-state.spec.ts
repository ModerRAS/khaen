/**
 * 路由矩阵页三条真机缺陷的回归（2026-12-13，用户原话见任务）：
 *
 * ① 展开状态被 load() 重置：只有第一条流展开；改一格 → 应用成功 → load() 后变回折叠。
 *    期望：首屏全部展开；之后刷新**原样保留**用户折叠/展开（集合完全相同）。
 * ② 矩阵不铺满可用宽高：容器写死 max-height:470px，页面比它高 → 下面一大片空白；
 *    表格宽度按内容算，列少时不铺满。期望：桌面高度链铺到内容区底、溢出由容器内部滚；
 *    列少时表格铺满容器宽，列多时容器横向可滚且真的滚得动。
 * ③ 滤波「不启用」靠频率留空暗示：期望改成显式开关——
 *    关 = 写 filter:null 且保留已填频率；开 + 空频率 = 拦截应用。
 *
 * 数据：GET/PUT /api/routing 全部由 page.route 顶替（设备 model.json 派生的同形夹具），
 * 不碰真设备/真 daemon 的路由表；PUT 按 daemon 的整表替换语义落地并回写 version。
 */
import { expect, test, type TestInfo } from '@playwright/test'
import fs from 'node:fs'
import path from 'node:path'
import type { Page } from '@playwright/test'
import { E2E_ROOT } from '../lib/stack'
import { collectConsole, gotoPage, newContext, shot, writeResult } from '../lib/run'

const BASE_URL = process.env.KHAEN_E2E_BASE_URL ?? 'http://127.0.0.1:' + (process.env.KHAEN_E2E_PORT ?? 8799)

/** T422：三引擎都跑；非 chromium 的截图/JSON 加引擎后缀，避免并行互相覆盖（chromium 文件名不变）。 */
function engineSuffix(testInfo: TestInfo): string {
  return testInfo.project.name === 'chromium' ? '' : '-' + testInfo.project.name
}

/** 与 routing-pin/routing-mobile-edit 同一份只读夹具：10 输入（2 条流） / 22 输出 / 4 格点。 */
const FIXTURE = JSON.parse(fs.readFileSync(path.join(E2E_ROOT, 'fixtures', 'device-routing.json'), 'utf8')) as Fixture

interface FixtureCell {
  in_channel: string
  out_channel: string
  gain_db: number
  connected: boolean
  filter?: unknown
}

interface Fixture {
  version: number
  inputs: Array<{ id: string; source?: string; label: string }>
  outputs: string[]
  cells: FixtureCell[]
  [key: string]: unknown
}

interface RoutingPut {
  expected_version: number
  request_id: string
  cells: FixtureCell[]
}

interface FakeRouting {
  version: number
  cells: FixtureCell[]
  puts: RoutingPut[]
  gets: number
}

/**
 * 假路由后端：GET 回当前状态；PUT 按 daemon 语义整表替换 + version+1，并回写快照。
 * 这样页面应用后的 load() 读到的是「写后的状态」，回读核对不是假绿。
 */
async function mockRouting(page: Page, fixture: Fixture = FIXTURE): Promise<FakeRouting> {
  const state: FakeRouting = {
    version: fixture.version,
    cells: JSON.parse(JSON.stringify(fixture.cells)) as FixtureCell[],
    puts: [],
    gets: 0
  }
  const snapshot = (): Record<string, unknown> => ({
    ...fixture,
    version: state.version,
    config_version: state.version,
    cells: state.cells,
    empty: state.cells.length === 0
  })

  await page.route('**/api/routing', async (route) => {
    const request = route.request()
    if (request.method() === 'GET') {
      state.gets += 1
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(snapshot()) })
      return
    }
    if (request.method() !== 'PUT') {
      await route.continue()
      return
    }
    const body = JSON.parse(request.postData() ?? '{}') as Partial<RoutingPut>
    if (Array.isArray(body.cells)) {
      state.puts.push({
        expected_version: Number(body.expected_version ?? 0),
        request_id: String(body.request_id ?? ''),
        cells: body.cells
      })
      state.cells = body.cells
      state.version += 1
    }
    await route.fulfill({
      status: 200,
      contentType: 'application/json',
      body: JSON.stringify({
        ok: true,
        version: state.version,
        config_version: state.version,
        apply_at: 'block_boundary',
        changed: state.cells.length,
        graph_id: fixture.graph_id ?? null,
        cells: state.cells
      })
    })
  })
  return state
}

/** 展开的流分组标签（顺序与 DOM 一致），用来断言「刷新前后展开集合完全相同」。 */
async function openGroupLabels(page: Page): Promise<string[]> {
  return await page.evaluate(() =>
    Array.from(document.querySelectorAll('.k-mx tr.grow.open .gpin b')).map((node) => (node.textContent ?? '').trim())
  )
}

/** 矩阵几何：容器/表格/卡片/内容区 + 列数。 */
async function matrixGeometry(page: Page): Promise<{
  wrapClientW: number
  wrapClientH: number
  wrapScrollW: number
  wrapScrollH: number
  tableW: number
  tableScrollW: number
  cardBottom: number
  wrapBottom: number
  mainBottom: number
  mainPadBottom: number
  mainClientH: number
  mainScrollH: number
  pageScrollW: number
  innerW: number
  cols: number
}> {
  return await page.evaluate(() => {
    const wrap = document.querySelector('.k-mx-wrap') as HTMLElement
    const table = document.querySelector('.k-mx') as HTMLTableElement
    const card = document.querySelector('.routing-v2 > .matrix-card') as HTMLElement
    const main = document.querySelector('main.app-main') as HTMLElement
    const mainStyle = getComputedStyle(main)
    const wrapRect = wrap.getBoundingClientRect()
    return {
      wrapClientW: wrap.clientWidth,
      wrapClientH: wrap.clientHeight,
      wrapScrollW: wrap.scrollWidth,
      wrapScrollH: wrap.scrollHeight,
      tableW: +table.getBoundingClientRect().width.toFixed(1),
      tableScrollW: table.scrollWidth,
      cardBottom: +card.getBoundingClientRect().bottom.toFixed(1),
      wrapBottom: +wrapRect.bottom.toFixed(1),
      mainBottom: +main.getBoundingClientRect().bottom.toFixed(1),
      mainPadBottom: Number.parseFloat(mainStyle.paddingBottom) || 0,
      mainClientH: main.clientHeight,
      mainScrollH: main.scrollHeight,
      pageScrollW: document.documentElement.scrollWidth,
      innerW: window.innerWidth,
      cols: document.querySelectorAll('.k-mx thead tr:nth-child(2) th.oh').length
    }
  })
}

test('[routing-matrix] 首屏全部展开；折叠后改一格并应用，展开状态不被 load() 重置', async ({ browser }, testInfo) => {
  // T422：Playwright 的 Firefox（Windows）把 (pointer: coarse) 报成 true（fine=false、touch=0），
  // 页面按触屏语义故意忽略滚轮改增益（onWheel: if isMobile || isTouch return），改走点开面板；
  // 这条桌面「滚轮改一格」判据在 Firefox 不成立，只跑 chromium/webkit；其余矩阵判据仍跑 Firefox。
  test.skip(testInfo.project.name === 'firefox', 'Playwright Firefox 报 pointer:coarse，应用的触屏守卫故意忽略滚轮')
  const context = await newContext(browser, 1440, 900, 1)
  const page = await context.newPage()
  const consoleCollector = collectConsole(page)
  const evidence: Record<string, unknown> = {}
  try {
    const backend = await mockRouting(page)
    await gotoPage(page, BASE_URL, '/routing')
    await page.waitForSelector('.k-mx-wrap td.c', { timeout: 12_000 })

    // 首屏：所有流分组展开（旧实现只开第一个流）。
    const groups = page.locator('.k-mx tr.grow')
    const groupCount = await groups.count()
    const openBefore = await page.locator('.k-mx tr.grow.open').count()
    const childRows = await page.locator('.k-mx tr.child').count()
    evidence.firstLoad = { groupCount, openBefore, childRows }
    expect(groupCount, '夹具应有 2 条输入流').toBe(2)
    expect(openBefore, '首屏必须全部展开（不再只开第一个流）').toBe(groupCount)
    expect(childRows, '首屏展开后应看到全部 10 个输入通道').toBe(FIXTURE.inputs.length)

    // 用户折叠第二条流。
    await groups.nth(1).click()
    expect(await page.locator('.k-mx tr.grow.open').count()).toBe(1)
    const openLabelsBefore = await openGroupLabels(page)
    const childRowsBefore = await page.locator('.k-mx tr.child').count()
    expect(childRowsBefore).toBe(2)
    evidence.afterCollapse = { openLabelsBefore, childRowsBefore }

    // 改一个格子：第一行第 3 个空格子滚轮 -0.5 dB（走用户真实入口，不调用内部函数）。
    const cell = page.locator('.k-mx tr.child td.c').nth(2)
    await cell.scrollIntoViewIfNeeded()
    await cell.hover()
    await page.mouse.wheel(0, 120)
    await expect(page.locator('.change-list tbody tr'), '滚轮应产生一条未应用改动').toHaveCount(1)

    const getsBeforeApply = backend.gets
    await page.locator('.toolbar button.primary').click()
    await expect.poll(() => backend.puts.length, { message: '应用必须真的发出 PUT /api/routing' }).toBeGreaterThan(0)
    await expect(page.locator('.change-list tbody tr'), '应用成功后草稿必须清空').toHaveCount(0, { timeout: 10_000 })
    // 应用成功 → apply() 内部会再 load() 一次（回读）；这个 GET 就是过去冲掉展开状态的那次刷新。
    expect(backend.gets, '应用后必须重新 GET /api/routing（load 回读）').toBeGreaterThan(getsBeforeApply)

    const openAfter = await page.locator('.k-mx tr.grow.open').count()
    const openLabelsAfter = await openGroupLabels(page)
    const childRowsAfter = await page.locator('.k-mx tr.child').count()
    evidence.afterApply = { openAfter, openLabelsAfter, childRowsAfter, puts: backend.puts.length }
    await shot(page, 'routing-matrix-expand-state' + engineSuffix(testInfo))
    await writeResult('routing-matrix-expand-state' + engineSuffix(testInfo), { evidence, consoleErrors: consoleCollector.consoleErrors })

    expect(openAfter, '刷新后展开分组数必须与刷新前相同').toBe(1)
    expect(openLabelsAfter, '刷新后展开的分组必须还是用户展开的那一条').toEqual(openLabelsBefore)
    expect(childRowsAfter, '刷新后可见通道行数必须与刷新前相同').toBe(childRowsBefore)
    expect(consoleCollector.consoleErrors, consoleCollector.consoleErrors.slice(0, 3).join(' | ')).toEqual([])
  } finally {
    await context.close()
  }
})

for (const viewport of [
  { id: '1440x900', width: 1440, height: 900 },
  { id: '1920x1080', width: 1920, height: 1080 }
] as const) {
  test('[routing-matrix] ' + viewport.id + '：矩阵铺满可用宽高（不是写死 470px、表格不铺满）', async ({ browser }, testInfo) => {
    const context = await newContext(browser, viewport.width, viewport.height, 1)
    const page = await context.newPage()
    const consoleCollector = collectConsole(page)
    try {
      await mockRouting(page)
      await gotoPage(page, BASE_URL, '/routing')
      await page.waitForSelector('.k-mx-wrap td.c', { timeout: 12_000 })
      const geo = await matrixGeometry(page)
      const contentBottom = geo.mainBottom - geo.mainPadBottom
      await shot(page, 'routing-matrix-fill-' + viewport.id + engineSuffix(testInfo))
      await writeResult('routing-matrix-fill-' + viewport.id + engineSuffix(testInfo), { viewport, geo, contentBottom, consoleErrors: consoleCollector.consoleErrors })

      expect(geo.cols, '夹具应有 22 个输出列').toBe(22)
      // 多列：容器必须横向可滚，而且真的滚得动（不是被裁掉看不全）。
      expect(geo.wrapScrollW, '22 列时表格应比容器宽（横向滚动）').toBeGreaterThan(geo.wrapClientW + 1)
      const moved = await page.evaluate(() => {
        const wrap = document.querySelector('.k-mx-wrap') as HTMLElement
        wrap.scrollLeft = wrap.scrollWidth
        return wrap.scrollLeft
      })
      expect(moved, '矩阵容器必须能滚到最右（横向滚动可操作）').toBeGreaterThan(0)

      // 纵向：容器吃掉内容区剩余高度，自己纵向滚动；旧实现写死 max-height:470px（实测只有 229px）。
      expect(geo.wrapClientH, '矩阵容器高度应铺满可用高度（>470px 的旧上限）').toBeGreaterThan(470)
      expect(geo.mainScrollH, '矩阵内部滚动，页面本身不应被顶出纵向滚动条').toBeLessThanOrEqual(geo.mainClientH + 2)
      expect(geo.cardBottom, '矩阵卡片底部应贴到内容区底部（下面不再留一大片空白）').toBeGreaterThanOrEqual(contentBottom - 8)
      // 卡片里矩阵容器下面还有「变更清单 + 页脚」两行（实测 ~95px），矩阵容器本身应贴着它们上沿。
      expect(geo.cardBottom - geo.wrapBottom, '矩阵容器应占满卡片里除变更清单/页脚之外的剩余高度').toBeLessThanOrEqual(110)

      // 页面整体不横向滚动（横向滚动只发生在矩阵容器里）。
      expect(geo.pageScrollW).toBeLessThanOrEqual(geo.innerW + 1)
      expect(consoleCollector.consoleErrors, consoleCollector.consoleErrors.slice(0, 3).join(' | ')).toEqual([])
    } finally {
      await context.close()
    }
  })
}

test('[routing-matrix] 列少时表格铺满容器宽度（按内容宽留白是缺陷）', async ({ browser }, testInfo) => {
  const context = await newContext(browser, 1440, 900, 1)
  const page = await context.newPage()
  try {
    const slimOutputs = FIXTURE.outputs.slice(0, 3)
    const slimFixture: Fixture = {
      ...FIXTURE,
      outputs: slimOutputs,
      cells: FIXTURE.cells.filter((cell) => slimOutputs.includes(cell.out_channel))
    }
    await mockRouting(page, slimFixture)
    await gotoPage(page, BASE_URL, '/routing')
    await page.waitForSelector('.k-mx-wrap td.c', { timeout: 12_000 })
    const geo = await matrixGeometry(page)
    const cellWidth = await page.evaluate(() => {
      const cell = document.querySelector('.k-mx tr.child td.c') as HTMLElement
      return +cell.getBoundingClientRect().width.toFixed(1)
    })
    await shot(page, 'routing-matrix-fill-few-cols' + engineSuffix(testInfo))
    await writeResult('routing-matrix-fill-few-cols' + engineSuffix(testInfo), { geo, cellWidth })

    expect(geo.cols).toBe(3)
    expect(Math.abs(geo.tableW - geo.wrapClientW), '列少时表格宽度应铺满容器').toBeLessThanOrEqual(2)
    expect(geo.tableScrollW, '列少时不应出现横向滚动').toBeLessThanOrEqual(geo.wrapClientW + 1)
    expect(cellWidth, '列少时单元格应自适应拉伸，而不是固定 50px 留白').toBeGreaterThan(50)
    expect(geo.pageScrollW).toBeLessThanOrEqual(geo.innerW + 1)
  } finally {
    await context.close()
  }
})

test('[routing-matrix] 滤波是显式开关：关掉写 filter:null 且频率保留；开启时频率必填', async ({ browser }, testInfo) => {
  const context = await newContext(browser, 1440, 900, 1)
  const page = await context.newPage()
  const consoleCollector = collectConsole(page)
  const evidence: Record<string, unknown> = {}
  try {
    const backend = await mockRouting(page)
    await gotoPage(page, BASE_URL, '/routing')
    await page.waitForSelector('.k-mx-wrap td.c', { timeout: 12_000 })

    // 第一行 ch0 的第 3 个输出（motu:2）：夹具里没有接线，方便干净地测滤波开关。
    const input = FIXTURE.inputs[0]!.id
    const output = FIXTURE.outputs[2]!
    const targetCell = page.locator('.k-mx tr.child').first().locator('td.c').nth(2)
    await targetCell.click()
    const sheet = page.locator('.k-sheet')
    await expect(sheet, '点格子必须打开设置面板').toBeVisible({ timeout: 8000 })
    const toggle = page.locator('[data-testid="sheet-filter-enabled"]')
    const hzInput = page.locator('[data-testid="sheet-hz"]')
    await expect(toggle, '没有滤波的格子：开关默认关').not.toBeChecked()
    await expect(hzInput, '开关关时频率输入框不参与编辑').toBeDisabled()

    // 打开开关 → 填频率 → 再关掉：频率必须保留（不是清空）。
    await toggle.check()
    await hzInput.fill('80')
    await toggle.uncheck()
    await expect(hzInput).toBeDisabled()
    await expect(hzInput, '关掉开关不能丢掉已填的频率').toHaveValue('80')

    const putsBeforeDisabled = backend.puts.length
    await page.locator('[data-testid="sheet-apply"]').click()
    await expect.poll(() => backend.puts.length).toBeGreaterThan(putsBeforeDisabled)
    const disabledPut = backend.puts[backend.puts.length - 1]!
    const disabledCell = disabledPut.cells.find((cell) => cell.in_channel === input && cell.out_channel === output)
    evidence.off = { put: disabledPut, cell: disabledCell }
    expect(disabledCell, '关掉开关也必须写这一格（filter:null），不是跳过').toBeTruthy()
    expect(disabledCell!.filter, '开关关 → 写 filter:null').toBeNull()
    await expect(sheet).toHaveCount(0, { timeout: 8000 })

    // 重新打开：开关仍关，频率还在。
    await targetCell.click()
    await expect(sheet).toBeVisible({ timeout: 8000 })
    await expect(toggle).not.toBeChecked()
    await expect(hzInput, '重新打开要能看到上次填的频率（用户要求「下次打开还在」）').toHaveValue('80')

    // 打开开关 + 频率 80 → 应用：回读 filter 生效，格子上出现滤波标记。
    await toggle.check()
    const putsBeforeEnabled = backend.puts.length
    await page.locator('[data-testid="sheet-apply"]').click()
    await expect.poll(() => backend.puts.length).toBeGreaterThan(putsBeforeEnabled)
    const enabledPut = backend.puts[backend.puts.length - 1]!
    const enabledCell = enabledPut.cells.find((cell) => cell.in_channel === input && cell.out_channel === output)
    evidence.on = { put: enabledPut, cell: enabledCell }
    expect(enabledCell!.filter).toMatchObject({ kind: 'low_cut', hz: 80, mode: 'iir', taps: null })
    await expect(sheet).toHaveCount(0, { timeout: 8000 })
    await expect(targetCell.locator('.fmark'), '应用后格子上应出现滤波标记').toHaveCount(1, { timeout: 8000 })

    // 另一格：打开开关但频率留空 → 拦住应用（不再把「留空」当不启用），且不发 PUT。
    const otherCell = page.locator('.k-mx tr.child').first().locator('td.c').nth(3)
    await otherCell.click()
    await expect(sheet).toBeVisible({ timeout: 8000 })
    await toggle.check()
    await expect(hzInput).toHaveValue('')
    const putsBeforeBlocked = backend.puts.length
    await page.locator('[data-testid="sheet-apply"]').click()
    await expect(page.locator('[data-testid="sheet-hz-error"]'), '启用 + 空频率必须报错').toBeVisible({ timeout: 5000 })
    await page.waitForTimeout(400)
    expect(backend.puts.length, '启用 + 空频率不得发出写请求').toBe(putsBeforeBlocked)
    await expect(sheet, '报错时面板不能关').toBeVisible()
    evidence.blocked = { puts: backend.puts.length, error: await page.locator('[data-testid="sheet-hz-error"]').innerText() }

    await shot(page, 'routing-matrix-filter-switch' + engineSuffix(testInfo))
    await writeResult('routing-matrix-filter-switch' + engineSuffix(testInfo), { evidence, consoleErrors: consoleCollector.consoleErrors })
    expect(consoleCollector.consoleErrors, consoleCollector.consoleErrors.slice(0, 3).join(' | ')).toEqual([])
  } finally {
    await context.close()
  }
})

test('[routing-matrix] 右键菜单也是同一套显式开关（关掉 → 写 filter:null，不是靠频率留空）', async ({ browser }, testInfo) => {
  const context = await newContext(browser, 1440, 900, 1)
  const page = await context.newPage()
  try {
    const backend = await mockRouting(page)
    await gotoPage(page, BASE_URL, '/routing')
    await page.waitForSelector('.k-mx-wrap td.c', { timeout: 12_000 })
    const input = FIXTURE.inputs[0]!.id
    const output = FIXTURE.outputs[4]!

    // 右键 → 设置滤波器…（菜单入口与抽屉必须同语义）。
    const cell = page.locator('.k-mx tr.child').first().locator('td.c').nth(4)
    await cell.click({ button: 'right' })
    const menu = page.locator('.ctxmenu')
    await expect(menu).toBeVisible({ timeout: 8000 })
    await menu.getByRole('button', { name: '设置滤波器…' }).click()
    const toggle = page.locator('[data-testid="menu-filter-enabled"]')
    await expect(toggle, '菜单里没有滤波的格子：开关默认关').not.toBeChecked()
    // 开关开 + 填频率，再关掉：频率保留，应用写 filter:null。
    await toggle.check()
    await menu.locator('input[type="number"]').first().fill('100')
    await toggle.uncheck()
    await menu.getByRole('button', { name: '保存' }).click()
    await expect(menu).toHaveCount(0)
    await expect(page.locator('.change-list tbody tr'), '保存后应有一条未应用改动').toHaveCount(1)

    const putsBefore = backend.puts.length
    await page.locator('.toolbar button.primary').click()
    await expect.poll(() => backend.puts.length).toBeGreaterThan(putsBefore)
    const put = backend.puts[backend.puts.length - 1]!
    const written = put.cells.find((item) => item.in_channel === input && item.out_channel === output)
    expect(written, '菜单开关关掉时也必须写这一格').toBeTruthy()
    expect(written!.filter, '菜单开关关掉 → filter:null（不是把留空当不启用）').toBeNull()

    // 再开一次菜单：开关关、频率 100 还在（关掉不丢输入）。
    await cell.click({ button: 'right' })
    await expect(menu).toBeVisible({ timeout: 8000 })
    await menu.getByRole('button', { name: '设置滤波器…' }).click()
    await expect(toggle).not.toBeChecked()
    await expect(menu.locator('input[type="number"]').first(), '重新打开菜单要能看到上次填的频率').toHaveValue('100')
  } finally {
    await context.close()
  }
})

test('[routing-matrix] 手机 390x844：仍走列表式编辑器，不渲染矩阵（铺满高度不能回归到手机）', async ({ browser }, testInfo) => {
  const context = await newContext(browser, 390, 844, 3, true)
  const page = await context.newPage()
  try {
    await mockRouting(page)
    await gotoPage(page, BASE_URL, '/routing')
    await page.waitForSelector('[data-testid="routing-mobile"]', { timeout: 12_000 })
    expect(await page.locator('.k-mx-wrap').count(), '手机上不许出现矩阵').toBe(0)
    const overflow = await page.evaluate(() => ({
      pageScrollW: document.documentElement.scrollWidth,
      innerW: window.innerWidth
    }))
    expect(overflow.pageScrollW).toBeLessThanOrEqual(overflow.innerW + 1)
  } finally {
    await context.close()
  }
})
