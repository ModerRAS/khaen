/**
 * 路由页手机（<768px）连接编辑器 + 桌面矩阵可读性：**硬判据 E2E**（T50）。
 *
 * 背景：用户 412x915 真机实测——矩阵行标题占 60% 宽度，右边只露出一列输出且只有一个数字，
 * 格子在屏幕外，只能在一条约 2cm 宽的缝里点；页面顶部那句「左右滑动看更多输出」等于承认
 * 手机不可用。所以手机改成「按输入 / 按输出」列表 + 底部面板增删改，桌面矩阵保留但收窄行标题。
 *
 * 判据（五条，逐条断言，不放宽）：
 *   1. 手机打开路由页：不横向滚动就能看到 >= 8 个输入行（夹具 10 个输入）；
 *   2. 完整编辑流程：添加连接 -> 设增益 -6.0 -> 变更清单 1 项 -> 提交 -> 写请求 2xx 非 403 +
 *      回读一致（界面显示「已生效（回读一致）」，且假后端状态真的改了）；
 *   3. 编辑已有连接：改增益 -> 提交 -> 回读一致；
 *   4. 断开连接：提交 -> 回读该格为空（未连接）；
 *   5. 页面无横向滚动；无一字一行（宽 < 60px 且行数 > 3）的元素；页面高度 <= 6 屏。
 *   桌面 1440x960：矩阵仍可用，行标题列宽 <= 320px，横向滚动到 0 时可见输出列 >= 6，点任一格能开设置面板。
 *
 * 为什么写路径用假后端：本地 E2E 栈没有 rt-host，/api/routing 返回空表（没有内容声道），
 * 手机上就没有行可编辑。这里用设备 model.json 派生的同形夹具顶替 **GET**，PUT 则用一个
 * **按 daemon 同一条鉴权**的假后端：缺 X-KHAEN-CSRF 一律 403（页面真忘了带 CSRF，这条用例会红），
 * 否则校验 expected_version 乐观锁、整表替换、version+1，并把 PUT 后的状态回给下一次 GET
 * （于是页面的回读核对是真的在读「写后的状态」）。真实 daemon 侧另有一条负向断言：
 * 不带 CSRF 的写请求必须 403（见第 4 条用例）。
 */
import { expect, test, type TestInfo } from '@playwright/test'
import fs from 'node:fs'
import path from 'node:path'
import type { Page } from '@playwright/test'
import { E2E_ROOT, readStackInfo } from '../lib/stack'
import { collectConsole, gotoPage, newContext, shot, writeResult } from '../lib/run'

const BASE_URL = process.env.KHAEN_E2E_BASE_URL ?? 'http://127.0.0.1:' + (process.env.KHAEN_E2E_PORT ?? 8799)

/** T422：三引擎都跑；非 chromium 的截图/JSON 加引擎后缀，避免并行互相覆盖（chromium 文件名不变）。 */
function engineSuffix(testInfo: TestInfo): string {
  return testInfo.project.name === 'chromium' ? '' : '-' + testInfo.project.name
}

/** 与 routing-pin.spec.ts 同一份只读夹具（10 输入 / 22 输出 / 4 格点，与真机同形）。 */
const FIXTURE = JSON.parse(fs.readFileSync(path.join(E2E_ROOT, 'fixtures', 'device-routing.json'), 'utf8')) as {
  version: number
  inputs: Array<{ id: string; label: string }>
  outputs: string[]
  cells: FakeCell[]
  [key: string]: unknown
}

interface FakeCell {
  in_channel: string
  out_channel: string
  gain_db: number
  connected: boolean
  filter?: unknown
}

interface Mutation {
  method: string
  path: string
  status: number
  csrf: string | null
  bodyText: string
}

interface FakeBackend {
  version: number
  cells: FakeCell[]
  mutations: Mutation[]
  gets: number
  forbidden: number
}

/**
 * 假后端：GET 返回「当前状态」，PUT 按 daemon 的语义落地（缺 CSRF -> 403；
 * expected_version 不符 -> 409；整表替换 + version+1）。写请求始终由页面自己的 ApiClient 发出。
 */
async function mockRoutingBackend(page: Page): Promise<FakeBackend> {
  const state: FakeBackend = {
    version: FIXTURE.version,
    cells: JSON.parse(JSON.stringify(FIXTURE.cells)) as FakeCell[],
    mutations: [],
    gets: 0,
    forbidden: 0
  }

  const snapshot = (): Record<string, unknown> => ({
    ...FIXTURE,
    version: state.version,
    config_version: state.version,
    cells: state.cells,
    empty: state.cells.length === 0
  })

  await page.route('**/api/routing', async (route) => {
    const request = route.request()
    const method = request.method()
    if (method === 'GET') {
      state.gets += 1
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(snapshot()) })
      return
    }
    if (method !== 'PUT') {
      await route.continue()
      return
    }
    const csrf = request.headers()['x-khaen-csrf'] ?? null
    const bodyText = request.postData() ?? ''
    const record: Mutation = { method, path: new URL(request.url()).pathname, status: 0, csrf, bodyText }
    state.mutations.push(record)
    if (csrf === null || csrf.trim().length === 0) {
      // 与 daemon 同一条鉴权：否则「页面忘了带 CSRF」会被测成通过。
      state.forbidden += 1
      record.status = 403
      await route.fulfill({
        status: 403,
        contentType: 'application/json',
        body: JSON.stringify({ ok: false, error: { code: 'forbidden', message: 'missing or invalid CSRF token' } })
      })
      return
    }
    let parsed: { expected_version?: number; cells?: FakeCell[] }
    try {
      parsed = JSON.parse(bodyText) as { expected_version?: number; cells?: FakeCell[] }
    } catch {
      record.status = 400
      await route.fulfill({
        status: 400,
        contentType: 'application/json',
        body: JSON.stringify({ ok: false, error: { code: 'invalid_json', message: 'body is not JSON' } })
      })
      return
    }
    if (typeof parsed.expected_version !== 'number' || parsed.expected_version !== state.version) {
      record.status = 409
      await route.fulfill({
        status: 409,
        contentType: 'application/json',
        body: JSON.stringify({
          ok: false,
          error: {
            code: 'version_conflict',
            message: 'expected_version ' + String(parsed.expected_version) + ' != config_version ' + String(state.version)
          }
        })
      })
      return
    }
    state.cells = Array.isArray(parsed.cells) ? parsed.cells : []
    state.version += 1
    record.status = 200
    await route.fulfill({
      status: 200,
      contentType: 'application/json',
      body: JSON.stringify({
        ok: true,
        version: state.version,
        config_version: state.version,
        apply_at: 'block_boundary',
        changed: state.cells.length,
        graph_id: FIXTURE.graph_id ?? null,
        cells: state.cells
      })
    })
  })

  return state
}

function cellOf(backend: FakeBackend, input: string, output: string): FakeCell | undefined {
  return backend.cells.find((cell) => cell.in_channel === input && cell.out_channel === output)
}

function puts(backend: FakeBackend): Mutation[] {
  return backend.mutations.filter((entry) => entry.method === 'PUT')
}

/** 页面几何：横向滚动 / 一字一行 / 页高。 */
async function measureLayout(page: Page): Promise<{
  scrollWidth: number
  clientWidth: number
  innerWidth: number
  scrollHeight: number
  innerHeight: number
  /** 主内容区真实内容高度（app-main 自己滚，document 高度恒等于视口，所以必须量它）。 */
  contentHeight: number
  narrowCount: number
  narrow: Array<{ selector: string; width: number; height: number; lines: number; text: string }>
}> {
  return await page.evaluate(() => {
    const doc = document.documentElement
    const describe = (node: Element): string => {
      const cls = (node.getAttribute('class') ?? '').trim().split(/\s+/).filter(Boolean).slice(0, 3)
      return node.tagName.toLowerCase() + (cls.length > 0 ? '.' + cls.join('.') : '')
    }
    const narrow: Array<{ selector: string; width: number; height: number; lines: number; text: string }> = []
    for (const node of Array.from(document.body.querySelectorAll('*'))) {
      const own = Array.from(node.childNodes).some(
        (child) => child.nodeType === 3 && (child.textContent ?? '').trim().length > 0
      )
      if (!own) continue
      const rect = node.getBoundingClientRect()
      if (rect.width <= 0 || rect.height <= 0) continue
      const style = window.getComputedStyle(node)
      if (style.display === 'none' || style.visibility === 'hidden') continue
      const parsed = Number.parseFloat(style.lineHeight)
      const size = Number.isFinite(parsed) && parsed > 0 ? parsed : Number.parseFloat(style.fontSize) * 1.4
      const lines = size > 0 ? Math.round(rect.height / size) : 1
      if (rect.width < 60 && lines > 3) {
        narrow.push({
          selector: describe(node),
          width: +rect.width.toFixed(1),
          height: +rect.height.toFixed(1),
          lines,
          text: (node.textContent ?? '').replace(/\s+/g, ' ').trim().slice(0, 30)
        })
      }
    }
    // 外壳把滚动交给 main.app-main（document 自身不滚），所以「页面高度」要量内容容器，
    // 否则 doc.scrollHeight === innerHeight 恒成立，这条判据会变成假绿。
    const main = document.querySelector('main.app-main')
    const contentHeight = Math.max(
      doc.scrollHeight,
      main === null ? 0 : main.scrollHeight,
      main === null ? 0 : Math.ceil(main.getBoundingClientRect().height)
    )
    return {
      scrollWidth: doc.scrollWidth,
      clientWidth: doc.clientWidth,
      innerWidth: window.innerWidth,
      scrollHeight: doc.scrollHeight,
      innerHeight: window.innerHeight,
      contentHeight,
      narrowCount: narrow.length,
      narrow: narrow.slice(0, 8)
    }
  })
}

const MOBILE_VIEWPORTS = [
  { id: '412x915', width: 412, height: 915, dpr: 2 },
  { id: '360x880', width: 360, height: 880, dpr: 3.5 }
] as const

for (const viewport of MOBILE_VIEWPORTS) {
  test('[routing-mobile] ' + viewport.id + ' 不横向滚动就能看到 >=8 个输入行（无矩阵/无一字一行/<=6 屏）', async ({ browser }, testInfo) => {
    const context = await newContext(browser, viewport.width, viewport.height, viewport.dpr, true)
    const page = await context.newPage()
    const consoleCollector = collectConsole(page)
    const failures: string[] = []
    const evidence: Record<string, unknown> = { viewport }
    try {
      const backend = await mockRoutingBackend(page)
      await gotoPage(page, BASE_URL, '/routing')
      // 真实 daemon（同一份设备夹具派生）也必须真有 >=8 个输入 —— 否则「8 个输入行」这条判据
      // 只是在测假数据。page.request 绕开 page.route，拿到的是 daemon 真实状态。
      const realResponse = await page.request.get(BASE_URL + '/api/routing')
      const realBody = (await realResponse.json()) as { inputs?: unknown[]; outputs?: unknown[]; version?: number }
      const realInputs = (realBody.inputs ?? []).length
      evidence.realDaemon = { status: realResponse.status(), inputs: realInputs, outputs: (realBody.outputs ?? []).length, version: realBody.version ?? null }
      if (realResponse.ok() && realInputs > 0 && realInputs < 8) {
        failures.push('真实 daemon 的 /api/routing 只有 ' + realInputs + ' 个输入（< 8），夹具与真机不同形')
      }
      const list = page.locator('[data-testid="routing-mobile"]')
      await expect(list, '手机没有渲染列表式连接编辑器（<768px 不许用矩阵）').toHaveCount(1, { timeout: 12_000 })
      // 矩阵在手机上必须完全不出现
      if ((await page.locator('.k-mx-wrap').count()) > 0) {
        failures.push('手机上仍然渲染了矩阵 .k-mx-wrap（应只走列表编辑器）')
      }
      const rows = page.locator('[data-testid="routing-mobile"] .rmob-row')
      const rowCount = await rows.count()
      evidence.rowCount = rowCount
      evidence.inputs = FIXTURE.inputs.length
      if (rowCount < 8) failures.push('可见输入行 ' + rowCount + ' < 8（夹具 ' + FIXTURE.inputs.length + ' 个输入）')
      // 行必须整行在屏幕内（不靠横向滚动）
      const boxes = await page.evaluate(() =>
        Array.from(document.querySelectorAll('[data-testid="routing-mobile"] .rmob-row'))
          .slice(0, 8)
          .map((node) => {
            const rect = node.getBoundingClientRect()
            return { left: +rect.left.toFixed(1), right: +rect.right.toFixed(1), width: +rect.width.toFixed(1) }
          })
      )
      evidence.rowBoxes = boxes
      for (const box of boxes) {
        if (box.left < -0.5 || box.right > viewport.width + 0.5) {
          failures.push('输入行横向出界：left=' + box.left + ' right=' + box.right + '（视口 ' + viewport.width + '）')
        }
      }
      // 分段控件默认「按输入」
      const seg = page.locator('[data-testid="routing-mobile"] [data-seg="input"]')
      if ((await seg.getAttribute('aria-selected')) !== 'true') failures.push('默认视图不是「按输入」')

      // 展开第一行：必须列出它的已连接输出（输出名 + 增益 dB + 状态点）
      const firstRow = rows.first()
      await firstRow.locator('.rmob-head').click()
      const links = firstRow.locator('.rmob-link')
      const linkCount = await links.count()
      evidence.linkCount = linkCount
      if (linkCount === 0) failures.push('展开第一行后没有任何已连接输出（夹具里这条输入连了 2 个）')
      for (let index = 0; index < Math.min(linkCount, 3); index += 1) {
        const link = links.nth(index)
        const gain = ((await link.locator('.rmob-gain').innerText()) ?? '').trim()
        if (!/^-?\d+\.\d dB$/.test(gain)) failures.push('连接行第 ' + index + ' 条的增益文本不是「N.N dB」：' + gain)
        if ((await link.locator('.rmob-dot.on').count()) === 0) failures.push('连接行第 ' + index + ' 条没有状态点')
      }

      // 按输出视图：镜像（输出 -> 收到哪些输入），行数 = 输出数
      await page.locator('[data-testid="routing-mobile"] [data-seg="output"]').click()
      await page.waitForTimeout(150)
      const mirrorRows = page.locator('[data-testid="routing-mobile"] .rmob-row')
      const mirrorCount = await mirrorRows.count()
      evidence.mirrorRowCount = mirrorCount
      evidence.outputCount = FIXTURE.outputs.length
      if (mirrorCount !== FIXTURE.outputs.length) {
        failures.push('按输出视图有 ' + mirrorCount + ' 行，应为 ' + FIXTURE.outputs.length + ' 个输出')
      }
      // 输出 0 收到 ch0（夹具），展开后必须能看到输入短名
      const mirrorFirst = mirrorRows.first()
      await mirrorFirst.locator('.rmob-head').click()
      const mirrorText = (await mirrorFirst.innerText()).replace(/\s+/g, ' ')
      evidence.mirrorFirstText = mirrorText.slice(0, 120)
      if (mirrorText.includes('ch0') === false) failures.push('按输出视图第一行没有列出收到它的输入（期望含 ch0）：' + mirrorText)
      await page.locator('[data-testid="routing-mobile"] [data-seg="input"]').click()
      await page.waitForTimeout(150)

      const layout = await measureLayout(page)
      evidence.layout = layout
      if (layout.scrollWidth > layout.innerWidth + 1) {
        failures.push('页面横向滚动：scrollWidth=' + layout.scrollWidth + ' > innerWidth=' + layout.innerWidth)
      }
      if (layout.narrowCount > 0) {
        failures.push('存在一字一行的元素 ' + layout.narrowCount + ' 个：' + JSON.stringify(layout.narrow))
      }
      if (layout.contentHeight > layout.innerHeight * 6) {
        failures.push('页面内容高度 ' + layout.contentHeight + ' > 6 屏（' + layout.innerHeight * 6 + '）')
      }
      if (backend.forbidden > 0) failures.push('只读浏览期间出现了 403（' + backend.forbidden + ' 次）')
      await shot(page, 'routing-mobile-' + viewport.id + '-list' + engineSuffix(testInfo))
      await writeResult('routing-mobile-' + viewport.id + '-layout' + engineSuffix(testInfo), { failures, evidence, consoleErrors: consoleCollector.consoleErrors })
      expect(failures, failures.join('\n')).toEqual([])
    } finally {
      await context.close()
    }
  })

  test('[routing-mobile] ' + viewport.id + ' 添加 / 改增益 / 断开 全流程：提交 2xx 非 403 + 回读一致', async ({ browser }, testInfo) => {
    const context = await newContext(browser, viewport.width, viewport.height, viewport.dpr, true)
    const page = await context.newPage()
    const consoleCollector = collectConsole(page)
    const failures: string[] = []
    const steps: Array<Record<string, unknown>> = []
    try {
      const backend = await mockRoutingBackend(page)
      await gotoPage(page, BASE_URL, '/routing')
      await page.locator('[data-testid="routing-mobile"]').waitFor({ state: 'visible', timeout: 12_000 })

      const firstRow = page.locator('[data-testid="routing-mobile"] .rmob-row').first()
      const inputId = await firstRow.getAttribute('data-key')
      if (inputId === null) throw new Error('第一行没有 data-key（稳定 id 没渲染出来）')
      await firstRow.locator('.rmob-head').click()

      /* -------- 1) 添加连接：选择输出 -> 设增益 -6.0 -> 变更清单 1 项 -------- */
      const addButton = firstRow.locator('[data-testid="connect-add"]')
      await expect(addButton, '展开后没有「连接到输出…」按钮').toHaveCount(1)
      await addButton.click()
      await page.locator('[data-testid="picker-list"]').waitFor({ state: 'visible', timeout: 8000 })
      const candidates = page.locator('[data-testid="picker-list"] input[type=checkbox]')
      const candidateCount = await candidates.count()
      if (candidateCount === 0) throw new Error('选择器里没有可连接的输出（夹具里的输出都被排除了？）')
      const firstCandidate = candidates.first()
      const outputId = await firstCandidate.getAttribute('data-peer')
      if (outputId === null) throw new Error('候选没有 data-peer')
      await firstCandidate.check()
      await page.locator('[data-testid="picker-next"]').click()
      await page.locator('[data-testid="picker-gains"]').waitFor({ state: 'visible', timeout: 8000 })
      const gainNumbers = page.locator('[data-testid="picker-gains"] .gain-number')
      await expect(gainNumbers, '第二步没有逐条增益输入框').toHaveCount(1)
      await gainNumbers.first().fill('-6')
      await page.locator('[data-testid="picker-confirm"]').click()
      await expect(page.locator('.change-list tbody tr'), '变更清单必须出现 1 项').toHaveCount(1, { timeout: 8000 })
      await shot(page, 'routing-mobile-' + viewport.id + '-changelist' + engineSuffix(testInfo))

      const putsBefore = puts(backend).length
      await page.locator('[data-testid="commit-apply"]').click()
      const receipt = page.locator('[data-testid="apply-receipt"]')
      await receipt.waitFor({ state: 'visible', timeout: 20_000 })
      const receiptText = (await receipt.innerText()).trim()
      await expect(page.locator('.change-list tbody tr'), '提交成功后草稿必须清空').toHaveCount(0, { timeout: 10_000 })

      const addPut = puts(backend).slice(putsBefore).at(-1)
      if (addPut === undefined) failures.push('[add] 点「提交」后没有发出 PUT /api/routing（写路径没接线）')
      if (addPut !== undefined) {
        if (addPut.status !== 200) failures.push('[add] 写请求状态 ' + addPut.status + '（要求 2xx）')
        if (addPut.status === 403) failures.push('[add] 写请求 403 —— 缺会话 / CSRF')
        if (addPut.csrf === null || addPut.csrf.trim().length === 0) failures.push('[add] 写请求没有带 X-KHAEN-CSRF')
      }
      if (receiptText.includes('已生效') === false || receiptText.includes('回读一致') === false) {
        failures.push('[add] 界面没有显示「已生效（回读一致）」：' + receiptText)
      }
      const added = cellOf(backend, inputId, outputId)
      if (added === undefined) failures.push('[add] 假后端状态里没有新连接 ' + inputId + ' -> ' + outputId)
      else {
        if (added.gain_db !== -6) failures.push('[add] 回读增益 ' + added.gain_db + ' != -6')
        if (added.connected !== true) failures.push('[add] 回读 connected != true')
      }
      steps.push({ step: 'add', inputId, outputId, receipt: receiptText, put: addPut, cell: added })

      /* ------------------- 2) 编辑已有连接：改增益 -> 提交 -> 回读一致 ------------------- */
      const linkSelector = '.rmob-row[data-key="' + inputId + '"] .rmob-link[data-peer="' + outputId + '"]'
      const link = page.locator(linkSelector)
      await expect(link, '提交后列表里看不到刚添加的连接').toHaveCount(1, { timeout: 10_000 })
      await link.click()
      const editGain = page.locator('[data-testid="edit-gain-number"]')
      await editGain.waitFor({ state: 'visible', timeout: 8000 })
      const readbackText = (await page.locator('[data-testid="edit-readback"]').innerText()).trim()
      if (readbackText.includes('-6.0') === false) {
        failures.push('[edit] 面板没有显示 daemon 回读的当前值（期望含 -6.0）：' + readbackText)
      }
      await editGain.fill('-12')
      await page.locator('[data-testid="edit-save"]').click()
      await expect(page.locator('.change-list tbody tr'), '[edit] 保存后变更清单应为 1 项').toHaveCount(1, { timeout: 8000 })
      const putsBeforeEdit = puts(backend).length
      await page.locator('[data-testid="commit-apply"]').click()
      await receipt.waitFor({ state: 'visible', timeout: 20_000 })
      const editReceipt = (await receipt.innerText()).trim()
      await expect(page.locator('.change-list tbody tr'), '[edit] 提交成功后草稿必须清空').toHaveCount(0, { timeout: 10_000 })
      const editPut = puts(backend).slice(putsBeforeEdit).at(-1)
      if (editPut === undefined) failures.push('[edit] 没有发出写请求')
      else if (editPut.status !== 200) failures.push('[edit] 写请求状态 ' + editPut.status + '（要求 2xx）')
      if (editReceipt.includes('回读一致') === false) failures.push('[edit] 界面没有显示回读一致：' + editReceipt)
      const edited = cellOf(backend, inputId, outputId)
      if (edited === undefined || edited.gain_db !== -12) {
        failures.push('[edit] 回读增益 ' + JSON.stringify(edited) + '，期望 -12')
      }
      steps.push({ step: 'edit', receipt: editReceipt, put: editPut, cell: edited })

      /* ---------------------- 3) 断开连接：提交 -> 回读该格为空 ---------------------- */
      await link.click()
      await page.locator('[data-testid="edit-disconnect"]').click()
      await expect(page.locator('.change-list tbody tr'), '[disconnect] 断开后变更清单应为 1 项').toHaveCount(1, { timeout: 8000 })
      const putsBeforeDisconnect = puts(backend).length
      await page.locator('[data-testid="commit-apply"]').click()
      await receipt.waitFor({ state: 'visible', timeout: 20_000 })
      const disconnectReceipt = (await receipt.innerText()).trim()
      await expect(page.locator('.change-list tbody tr'), '[disconnect] 提交成功后草稿必须清空').toHaveCount(0, { timeout: 10_000 })
      const disconnectPut = puts(backend).slice(putsBeforeDisconnect).at(-1)
      if (disconnectPut === undefined) failures.push('[disconnect] 没有发出写请求')
      else if (disconnectPut.status !== 200) failures.push('[disconnect] 写请求状态 ' + disconnectPut.status + '（要求 2xx）')
      if (disconnectReceipt.includes('回读一致') === false) {
        failures.push('[disconnect] 界面没有显示回读一致：' + disconnectReceipt)
      }
      const afterDisconnect = cellOf(backend, inputId, outputId)
      if (afterDisconnect !== undefined && afterDisconnect.connected !== false) {
        failures.push('[disconnect] 回读后该格仍连接：' + JSON.stringify(afterDisconnect))
      }
      // 列表里这条连接必须消失（未连接 = 不再列出）
      await expect(page.locator(linkSelector), '[disconnect] 断开后列表里仍显示该连接').toHaveCount(0, { timeout: 10_000 })
      steps.push({ step: 'disconnect', receipt: disconnectReceipt, put: disconnectPut, cell: afterDisconnect })

      /* ------------------------- 4) 页面几何（提交后再量一次） ------------------------- */
      const layout = await measureLayout(page)
      if (layout.scrollWidth > layout.innerWidth + 1) {
        failures.push('编辑流程后页面横向滚动：' + layout.scrollWidth + ' > ' + layout.innerWidth)
      }
      if (layout.narrowCount > 0) failures.push('编辑流程后出现一字一行：' + JSON.stringify(layout.narrow))
      if (layout.contentHeight > layout.innerHeight * 6) {
        failures.push('编辑流程后页面内容高度 ' + layout.contentHeight + ' > 6 屏')
      }
      if (backend.forbidden > 0) failures.push('假后端收到不带 CSRF 的写请求 ' + backend.forbidden + ' 次（403）')
      if (consoleCollector.consoleErrors.length > 0) {
        failures.push('[console] ' + consoleCollector.consoleErrors.slice(0, 3).join(' | ').slice(0, 400))
      }
      if (consoleCollector.pageErrors.length > 0) {
        failures.push('[pageerror] ' + consoleCollector.pageErrors.slice(0, 2).join(' | ').slice(0, 400))
      }
      expect(backend.gets > 0, '页面必须真的读过 GET /api/routing').toBe(true)
      await shot(page, 'routing-mobile-' + viewport.id + '-after-submit' + engineSuffix(testInfo))
      await writeResult('routing-mobile-' + viewport.id + '-flow' + engineSuffix(testInfo), {
        viewport,
        failures,
        steps,
        layout,
        mutations: backend.mutations,
        version: backend.version
      })
      expect(failures, failures.join('\n')).toEqual([])
    } finally {
      await context.close()
    }
  })
}

test('[routing-mobile] 真实 daemon：读到真矩阵，但本机没有 rt-host 时 PUT 是结构化 503（这就是 2xx 写路径必须用假后端的原因）', async ({ browser }, testInfo) => {
  const context = await newContext(browser, 412, 915, 2, true)
  const page = await context.newPage()
  try {
    await gotoPage(page, BASE_URL, '/routing')
    const stack = await readStackInfo()
    expect(stack, 'e2e 栈信息缺失（globalSetup 没写 .tmp/stack.json）').not.toBeNull()
    const read = await page.request.get(BASE_URL + '/api/routing')
    const matrix = (await read.json()) as {
      version?: number
      inputs?: unknown[]
      outputs?: unknown[]
      cells?: Array<{ in_channel: string; out_channel: string; gain_db: number; connected: boolean; filter?: unknown }>
    }
    const record: Record<string, unknown> = {
      read: { status: read.status(), version: matrix.version ?? null, inputs: (matrix.inputs ?? []).length, outputs: (matrix.outputs ?? []).length, cells: (matrix.cells ?? []).length }
    }
    // 读：本机栈用设备模型的只读夹具派生真矩阵（10 输入 / 22 输出 / version 24）。
    expect(record.read, '真实 daemon 读不到路由矩阵（栈没起来？）').toMatchObject({ status: 200 })
    expect((record.read as { inputs: number }).inputs, '真实矩阵应有 10 个输入').toBeGreaterThanOrEqual(8)
    // 写（带会话 Cookie + CSRF，与页面同一条鉴权）：本机没有 rt-host ⇒ 运行期格式未知 ⇒
    // daemon 明确 503 device_offline（结构化错误，不是 403）。这就是「2xx 写路径只能用假后端」的原因。
    const put = await page.request.put(BASE_URL + '/api/routing', {
      headers: { 'x-khaen-csrf': stack!.csrf },
      data: { expected_version: matrix.version ?? 0, request_id: 't50-real-put', cells: matrix.cells ?? [] }
    })
    const putBody = (await put.json()) as { error?: { code?: string; message?: string } }
    record.write = { status: put.status(), code: putBody.error?.code ?? null, message: (putBody.error?.message ?? '').slice(0, 160) }
    writeResult('routing-mobile-real-daemon' + engineSuffix(testInfo), record)
    expect(record.write, '本机无 rt-host 时真 daemon 的 PUT 必须是结构化 503（不是 403/2xx）').toMatchObject({ status: 503, code: 'device_offline' })
  } finally {
    await context.close()
  }
})

test('[routing-mobile] 真实 daemon 负向：不带 CSRF 的写请求必须 403（证明手机提交链路的鉴权不是摆设）', async ({ browser }, testInfo) => {
  const context = await newContext(browser, 412, 915, 2, true)
  const page = await context.newPage()
  try {
    await gotoPage(page, BASE_URL, '/routing')
    const outcome = await page.evaluate(async () => {
      const response = await fetch('/api/routing', {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        credentials: 'include',
        body: JSON.stringify({ expected_version: 0, request_id: 'no-csrf-probe', cells: [] })
        // 故意不带 X-KHAEN-CSRF：这正是页面写路径必须避免的 403 形态
      })
      return { status: response.status, body: await response.text() }
    })
    writeResult('routing-mobile-csrf-negative' + engineSuffix(testInfo), outcome)
    expect(outcome.status, '不带 CSRF 的 PUT 必须被 daemon 拒绝：' + outcome.body.slice(0, 200)).toBe(403)
  } finally {
    await context.close()
  }
})

test('[routing-mobile] 桌面 1440x960：行标题列 <=320px、首屏露出 >=6 列输出、点格子开设置面板', async ({ browser }, testInfo) => {
  const context = await newContext(browser, 1440, 960, 1)
  const page = await context.newPage()
  const consoleCollector = collectConsole(page)
  const failures: string[] = []
  try {
    await mockRoutingBackend(page)
    await gotoPage(page, BASE_URL, '/routing')
    await page.waitForSelector('.k-mx-wrap td.c', { timeout: 12_000 })
    if ((await page.locator('[data-testid="routing-mobile"]').count()) > 0) {
      failures.push('桌面仍然渲染了手机列表（断点是 <768px）')
    }
    const probe = await page.evaluate(() => {
      const wrap = document.querySelector('.k-mx-wrap') as HTMLElement
      const wrapRect = wrap.getBoundingClientRect()
      const headerCells = Array.from(document.querySelectorAll('.k-mx tr.child td.rh')).slice(0, 6).map((node) => {
        const rect = node.getBoundingClientRect()
        return { width: +rect.width.toFixed(1), text: (node.textContent ?? '').replace(/\s+/g, ' ').trim().slice(0, 20) }
      })
      const headerRight = headerCells.length > 0 ? wrapRect.left + headerCells[0].width : wrapRect.left
      const columns = Array.from(document.querySelectorAll('.k-mx thead tr:nth-child(2) th.oh')).map((node) => {
        const rect = node.getBoundingClientRect()
        return { left: rect.left, right: rect.right }
      })
      const visibleColumns = columns.filter(
        (column) => column.left >= headerRight - 0.5 && column.right <= wrapRect.left + wrap.clientWidth + 0.5
      ).length
      const firstRowCells = Array.from(document.querySelectorAll('.k-mx tr.child td.c')).slice(0, 3).map((node) => ({
        text: (node.textContent ?? '').replace(/\s+/g, ' ').trim().slice(0, 12),
        width: +node.getBoundingClientRect().width.toFixed(1)
      }))
      const rowTitle = document.querySelector('.k-mx tr.child td.rh .rh-in') as HTMLElement | null
      return {
        scrollLeft: Math.round(wrap.scrollLeft),
        wrapWidth: Math.round(wrap.clientWidth),
        headerCells,
        visibleColumns,
        totalColumns: columns.length,
        firstRowCells,
        rowHeaderTitle: rowTitle === null ? null : rowTitle.getAttribute('title')
      }
    })
    if (probe.scrollLeft !== 0) failures.push('初始横向滚动位置 ' + probe.scrollLeft + ' != 0（格子必须先可见）')
    for (const header of probe.headerCells) {
      if (header.width > 320.5) failures.push('行标题列宽 ' + header.width + ' > 320px（「' + header.text + '」）')
    }
    if (probe.visibleColumns < 6) {
      failures.push('横向滚动到 0 时可见输出列 ' + probe.visibleColumns + ' < 6（共 ' + probe.totalColumns + ' 列）')
    }
    // 格子里只有 dB 或破折号，不塞长文本
    for (const cell of probe.firstRowCells) {
      if (cell.text.length > 8) failures.push('格子里塞了长文本：「' + cell.text + '」（只允许 dB 或破折号）')
    }
    // 完整名称进 title
    if (probe.rowHeaderTitle === null || probe.rowHeaderTitle.length === 0) {
      failures.push('行标题没有 title（完整名称无处可查）')
    }

    // 点任一格子必须打开设置面板（桌面与触屏同一入口）
    const cells = page.locator('.k-mx tr.child td.c')
    for (const index of [1, 3, 5]) {
      await cells.nth(index).click()
      const sheet = page.locator('.k-sheet')
      await sheet.waitFor({ state: 'visible', timeout: 8000 }).catch(() => undefined)
      if ((await sheet.count()) === 0) {
        failures.push('点第 ' + index + ' 个格子没有打开设置面板')
        continue
      }
      if ((await page.locator('.k-sheet .sheet-slider').count()) === 0) {
        failures.push('设置面板里没有增益控件')
      }
      await page.locator('.k-sheet__close').click()
      await page.waitForTimeout(150)
    }
    if (consoleCollector.consoleErrors.length > 0) {
      failures.push('[console] ' + consoleCollector.consoleErrors.slice(0, 3).join(' | ').slice(0, 400))
    }
    await shot(page, 'routing-desktop-1440x960-matrix' + engineSuffix(testInfo))
    await writeResult('routing-mobile-desktop' + engineSuffix(testInfo), { probe, failures, consoleErrors: consoleCollector.consoleErrors })
    expect(failures, failures.join('\n')).toEqual([])
  } finally {
    await context.close()
  }
})
