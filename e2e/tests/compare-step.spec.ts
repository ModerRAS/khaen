/**
 * 四步校准第 4 步「对比」的浏览器 E2E（T68：GET /api/calibration/compare + CalibV3ComparePanel /
 * CalibV3CompareChart）。
 *
 * 为什么用路由 mock：真 daemon 栈（e2e/playwright.config.ts）里凑不出「三曲线齐全 / 只有 measured /
 * 400 / 500」这四种响应（要真测量、真求解，还得造坏文件），而本轮要验的正是这四种状态在前端的表现。
 * 这里跑的是**真前端源码 + 真 Chromium + 真 vite dev**，只把 /api/calibration/... 用 page.route 替换
 * （e2e/lib/calib-mock.ts 的组/曲线 + e2e/lib/calib-compare-mock.ts 的对比端点），其余 /api/... 仍由
 * webui/scripts/mock-auth-server.mjs 提供（认证/状态/元信息要真，否则页面根本进不去）。
 *
 * 三条判据（本轮要求）：
 *   ① 三条线**真的画出来**：SVG 里 polyline[data-series] 命中 measured / target / predicted，且有点串
 *      （只看「对比面板存在」不算通过 —— 那是假绿）；
 *   ② 缺失态显示 daemon 的**稳定原因码原文**而不是空白：compare-reason-code 的文本必须是
 *      target_missing / solution_missing，缺失行的状态列非空且不出现 i18n 键名（漏翻译）。
 *   ③ 失败响应（400 / 500）把 daemon 的 code + message 原样显示（CalibV3ErrorText 第二行），
 *      不许吞成「未知错误」，也不许留着上一次的图冒充这一次的结果。
 *
 * 跑法：
 *   cd e2e
 *   npx playwright test --config=playwright.compare.config.ts tests/compare-step.spec.ts
 */
import { expect, test, type Page } from '@playwright/test'
import { installCalibV3Mock } from '../lib/calib-mock'
import { installCompareMock, type CompareMockOptions } from '../lib/calib-compare-mock'

/**
 * 管理员密码：**整份文件用同一个常量**。
 *
 * 为什么不能每个用例随机一个：mock-auth-server 是**一个长命进程**，第一个用例走「初始化密码」
 * 把它配置好之后，后面的用例只能「用同一个密码登录」（再带两个密码框的初始化表单不存在了，
 * 页面给的是 signin 单框）。每个用例现编密码会让第 2 个用例起 401 卡在登录页。
 */
const ADMIN_PASSWORD = 'CompareE2e-Khaen9-pw'

/** 组/曲线（calib-mock）与对比端点（calib-compare-mock）两套 mock，一起装、一起撤。 */
interface CompareMocks {
  /** 对比端点的调用记录与场景切换（断言用）。 */
  compare: Awaited<ReturnType<typeof installCompareMock>>
  close(): Promise<void>
}

async function installMocks(page: Page, options: CompareMockOptions = {}): Promise<CompareMocks> {
  // 先装 calib-mock（组/曲线/job；它的 pattern 是 /api/calibration/**），
  // 再装 compare（pattern 更具体的 /api/calibration/compare**）—— 后注册的 handler 先命中，
  // 所以 compare 请求进 compare mock，其余仍走 calib-mock。
  const calib = await installCalibV3Mock(page)
  const compare = await installCompareMock(page, options)
  return {
    compare,
    async close(): Promise<void> {
      await compare.close()
      await calib.close()
    }
  }
}

/**
 * 登录：mock 进程启动时「未配置管理员密码」，第一个用例走页面自己的初始化流程（两个密码框），
 * 之后的用例走普通登录（一个密码框）。两条路径都用同一个 ADMIN_PASSWORD。
 */
async function signIn(page: Page): Promise<void> {
  await page.goto('/login', { waitUntil: 'domcontentloaded' })
  await page.waitForSelector('.login-card', { timeout: 30_000 })
  const passwordInputs = page.locator('.login-card input[type=password]')
  await passwordInputs.first().waitFor({ state: 'visible', timeout: 30_000 })
  await passwordInputs.nth(0).fill(ADMIN_PASSWORD)
  if ((await passwordInputs.count()) >= 2) await passwordInputs.nth(1).fill(ADMIN_PASSWORD)
  await page.locator('.login-card__submit').first().click()
  await page.waitForFunction(() => location.pathname !== '/login', undefined, { timeout: 30_000 })
}

/**
 * 进 /calibration 并切到第 4 步。
 *
 * 必须先等 /api/calibration/groups 回来：对比用的组来自 groups 派生的默认组，组还没到时
 * loadCompare() 走本地校验错误（no_group），页面显示的是**本地**错误而不是 compare 的响应 ——
 * 那是「等数据」和「等渲染」混在一起造成的假红。
 */
async function gotoCompareStep(page: Page): Promise<void> {
  const groupsLoaded = page.waitForResponse(
    (response) => response.url().includes('/api/calibration/groups') && response.status() === 200,
    { timeout: 30_000 }
  )
  await page.goto('/calibration', { waitUntil: 'domcontentloaded' })
  await page.locator('.c3-steps').waitFor({ state: 'visible', timeout: 30_000 })
  await groupsLoaded
  await page.locator('.c3-step[data-step="4"]').click()
  await page.locator('[data-testid="calib-compare-panel"]').waitFor({ state: 'visible', timeout: 15_000 })
}

/** 对比图里的某条折线（data-series = measured / target / predicted）。 */
function chartLine(page: Page, key: string) {
  return page.locator('[data-testid="compare-chart"] polyline[data-series="' + key + '"]')
}

/** polyline 的 points 属性里有几个坐标对（空串 = 这条线没点，不画假线）。 */
function pointPairs(points: string | null): number {
  const trimmed = (points ?? '').trim()
  return trimmed.length === 0 ? 0 : trimmed.split(/\s+/).length
}

test.describe('校准第 4 步「对比」', () => {
  test('三条曲线齐全：三条线都真的画出来', async ({ page }) => {
    const mocks = await installMocks(page, { scenario: 'full' })
    try {
      await signIn(page)
      await gotoCompareStep(page)

      // ① 三条线：data-series 命中三键，且每条都有 > 2 个点（只看面板存在不算通过）
      await expect(page.locator('[data-testid="compare-chart"]')).toBeVisible()
      await expect(page.locator('[data-testid="compare-chart"] polyline[data-series]')).toHaveCount(3)
      for (const key of ['measured', 'target', 'predicted']) {
        const line = chartLine(page, key)
        await expect(line, key + ' 这条线没有画出来').toHaveCount(1)
        const pairs = pointPairs(await line.getAttribute('points'))
        expect(pairs, key + ' 的 polyline 是空线（画了但没有点）').toBeGreaterThan(2)
      }

      // 齐全态：摘要 tone-ok、没有错误块 / 原因块 / 无点占位
      await expect(page.locator('[data-testid="compare-state"]')).toHaveClass(/tone-ok/)
      await expect(page.locator('[data-testid="compare-error"]')).toHaveCount(0)
      await expect(page.locator('[data-testid="compare-no-points"]')).toHaveCount(0)
      await expect(page.locator('[data-testid="compare-reasons"]')).toHaveCount(0)

      // 表格三行都在、点数与 mock 的 10 点网格一致；预测−实测差值块可用（同一网格才有差值）
      const rows = page.locator('[data-testid="compare-table"] tbody tr')
      await expect(rows).toHaveCount(3)
      for (let index = 0; index < 3; index += 1) {
        await expect(rows.nth(index).locator('td').nth(0)).toHaveText('10')
      }
      await expect(page.locator('[data-testid="compare-delta"]')).toBeVisible()
      await expect(page.locator('[data-testid="compare-delta-empty"]')).toHaveCount(0)

      // mock 侧证据：真的发过 compare 请求，且组来自 groups（不是硬编码空串）
      expect(mocks.compare.calls.length).toBeGreaterThanOrEqual(1)
      expect(mocks.compare.calls[0]?.path).toContain('/api/calibration/compare')
      expect((mocks.compare.calls[0]?.group ?? '').length).toBeGreaterThan(0)
    } finally {
      await mocks.close()
    }
  })

  test('只有 measured：缺失的两条不画假线，原因码原文显示出来', async ({ page }) => {
    const mocks = await installMocks(page, { scenario: 'measured-only' })
    try {
      await signIn(page)
      await gotoCompareStep(page)

      // 三条 polyline 仍在 DOM 里，但只有 measured 有点串（缺失项给空串，前端不补点）
      await expect(page.locator('[data-testid="compare-chart"] polyline[data-series]')).toHaveCount(3)
      expect(pointPairs(await chartLine(page, 'measured').getAttribute('points'))).toBeGreaterThan(2)
      for (const key of ['target', 'predicted']) {
        const line = chartLine(page, key)
        await expect(line, key + ' 缺失时不应有点').toHaveCount(1)
        expect(pointPairs(await line.getAttribute('points')), key + ' 缺失时画了假点').toBe(0)
      }

      // ② 缺失态：摘要 tone-warn，原因码是 daemon 的稳定码原文（不是空白、不是 i18n 键名）
      await expect(page.locator('[data-testid="compare-state"]')).toHaveClass(/tone-warn/)
      const codes = page.locator('[data-testid="compare-reason-code"]')
      await expect(codes).toHaveCount(2)
      const codeTexts = (await codes.allInnerTexts()).map((text) => text.trim()).sort()
      expect(codeTexts).toEqual(['solution_missing', 'target_missing'])

      const reasonsBox = page.locator('[data-testid="compare-reasons"]')
      await expect(reasonsBox).toBeVisible()
      const reasonsText = (await reasonsBox.innerText()).trim()
      expect(reasonsText.length, '原因区是空白（原因码被吞了）').toBeGreaterThan(0)
      expect(reasonsText).not.toContain('calibV3.step4.compareReason.')

      // 缺失行必须被标出来，且状态列非空（行首的曲线名是 <th>，所以 td 的第 4 个 = 状态）
      await expect(page.locator('.c3-compare__row--missing')).toHaveCount(2)
      const rows = page.locator('[data-testid="compare-table"] tbody tr')
      await expect(rows).toHaveCount(3)
      for (let index = 0; index < 3; index += 1) {
        const status = (await rows.nth(index).locator('td').nth(3).innerText()).trim()
        expect(status.length, '第 ' + index + ' 行状态列为空（原因被吞成空白）').toBeGreaterThan(0)
      }

      // 没有预测就没有差值：页面必须说「不可用」，不许编一个差值
      await expect(page.locator('[data-testid="compare-delta-empty"]')).toBeVisible()
      await expect(page.locator('[data-testid="compare-delta"]')).toHaveCount(0)
    } finally {
      await mocks.close()
    }
  })

  test('三条都缺失：不画图，给无点占位 + 三条原因码', async ({ page }) => {
    const mocks = await installMocks(page, { scenario: 'all-missing' })
    try {
      await signIn(page)
      await gotoCompareStep(page)

      await expect(page.locator('[data-testid="compare-no-points"]')).toBeVisible()
      await expect(page.locator('[data-testid="compare-chart"]')).toHaveCount(0)
      const codes = page.locator('[data-testid="compare-reason-code"]')
      await expect(codes).toHaveCount(3)
      const codeTexts = (await codes.allInnerTexts()).map((text) => text.trim()).sort()
      expect(codeTexts).toEqual(['measurement_missing', 'predicted_needs_measured', 'target_missing'])
    } finally {
      await mocks.close()
    }
  })

  test('失败响应 400：code + message 原样显示（不吞成未知错误）', async ({ page }) => {
    const mocks = await installMocks(page, {
      failure: {
        status: 400,
        code: 'invalid_request',
        message: 'unknown query parameter: groupx'
      }
    })
    try {
      await signIn(page)
      await gotoCompareStep(page)

      const errorBox = page.locator('[data-testid="compare-error"]')
      await expect(errorBox).toBeVisible()
      await expect(errorBox).toHaveAttribute('role', 'alert')
      const errorText = (await page.locator('[data-testid="compare-error-text"]').innerText()).trim()
      expect(errorText, '没有原样显示 daemon 的 code').toContain('invalid_request')
      expect(errorText, '没有原样显示 daemon 的 message').toContain('unknown query parameter: groupx')

      // 失败时不许留着上一次的图/表格冒充这一次的结果
      await expect(page.locator('[data-testid="compare-chart"]')).toHaveCount(0)
      await expect(page.locator('[data-testid="compare-table"]')).toHaveCount(0)
      await expect(page.locator('[data-testid="compare-state"]')).toHaveCount(0)
    } finally {
      await mocks.close()
    }
  })

  test('失败响应 500：code + message 原样显示', async ({ page }) => {
    const mocks = await installMocks(page, {
      failure: {
        status: 500,
        code: 'E_COMPARE_INTERNAL',
        message: 'analysis report unreadable: projects/default/analysis/report.json'
      }
    })
    try {
      await signIn(page)
      await gotoCompareStep(page)

      const errorText = (await page.locator('[data-testid="compare-error-text"]').innerText()).trim()
      expect(errorText, '没有原样显示 daemon 的 code').toContain('E_COMPARE_INTERNAL')
      expect(errorText, '没有原样显示 daemon 的 message').toContain(
        'analysis report unreadable: projects/default/analysis/report.json'
      )
      await expect(page.locator('[data-testid="compare-error"]')).toBeVisible()
    } finally {
      await mocks.close()
    }
  })
})
