/**
 * AES67 页的布局质量判据（T49，用户三条反馈的验收）。
 *
 * 用户原话：
 * - 「这个页面设计的是不是有点抽象了 为什么这么长」——手机上整页太长，表被压成一字一行；
 * - 「变更记录这种东西你就不能写在日志里吗」——调整历史不该铺在页面里；
 * - 「到底在写什么东西」「不能理解你的审美」——后端英文内部原因被直接铺到正文。
 *
 * 判据（全部实测，不拍脑袋）：
 *   1. 页面高度 <= 4 屏（手机）/ 2 屏（桌面）；
 *   2. 无横向滚动（scrollWidth - clientWidth <= 1）；
 *   3. 一字一行元素 = 0（宽 < 60px 且行数 > 3）；
 *   4. 正文长英文段落 = 0（连续 >= 6 个英文单词；折叠详情里的不算）；
 *   5. 一个流 = 一块（>= 2 块）、状态短句、无「最近调整」列、「查看日志」链接带 q=khaen-aes67-adapt；
 *   6. 「诊断」默认收起，展开后能看到后端原文。
 */
import { expect, test } from '@playwright/test'
import { auditLayoutQuality, layoutQualityFailures } from '../lib/checks'
import { installAes67Fixture } from '../lib/aes67-fixture'
import { gotoPage, newContext, shot, writeResult } from '../lib/run'

const BASE_URL = process.env.KHAEN_E2E_BASE_URL ?? 'http://127.0.0.1:' + (process.env.KHAEN_E2E_PORT ?? 8799)

const VIEWPORTS = [
  { id: 'phone-412x915', width: 412, height: 915, dpr: 3, touch: true, maxScreens: 4 },
  { id: 'phone-360x880', width: 360, height: 880, dpr: 3.5, touch: true, maxScreens: 4 },
  { id: 'desktop-1440x960', width: 1440, height: 960, dpr: 1, touch: false, maxScreens: 2 }
]

for (const vp of VIEWPORTS) {
  test('[aes67-layout] ' + vp.id + ' 真实夹具下：页面高度/横向滚动/一字一行/正文英文', async ({ browser }, testInfo) => {
    test.skip(testInfo.project.name !== 'chromium', '布局判据只跑 chromium（其余引擎由 matrix 的代表视口覆盖）')
    const context = await newContext(browser, vp.width, vp.height, vp.dpr, vp.touch)
    const page = await context.newPage()
    try {
      await installAes67Fixture(page)
      await gotoPage(page, BASE_URL, '/aes67')
      await page.locator('[data-testid="stream-card"]').first().waitFor({ state: 'visible', timeout: 15_000 })
      await page.waitForTimeout(400)

      const quality = await auditLayoutQuality(page)
      const failures = layoutQualityFailures(quality, { maxScreens: vp.maxScreens })
      const evidence = {
        viewport: vp,
        pageHeight: quality.pageHeight,
        viewportHeight: quality.viewportHeight,
        screens: quality.screens,
        overflowX: quality.overflowX,
        verticalTextElements: quality.verticalTextElements,
        asciiParagraphs: quality.asciiParagraphs,
        minCellTextWidth: quality.minCellTextWidth
      }
      console.log('[aes67-layout] ' + vp.id + ' ' + JSON.stringify({
        pageHeight: quality.pageHeight,
        screens: quality.screens,
        overflowX: quality.overflowX,
        vertical: quality.verticalTextElements.length,
        ascii: quality.asciiParagraphs.length,
        minCell: quality.minCellTextWidth
      }))
      writeResult('aes67-layout-' + vp.id, evidence)
      await shot(page, 'aes67-layout-' + vp.id)
      expect(failures, '[' + vp.id + ']\n' + failures.join('\n')).toEqual([])
    } finally {
      await context.close()
    }
  })
}

test('[aes67-layout] 桌面列宽 >= 96px：6 列紧凑表格，列不够就减列不缩列', async ({ browser }, testInfo) => {
  test.skip(testInfo.project.name !== 'chromium', '只看 chromium')
  const context = await newContext(browser, 1440, 960, 1, false)
  const page = await context.newPage()
  try {
    await installAes67Fixture(page)
    await gotoPage(page, BASE_URL, '/aes67')
    await page.locator('[data-testid="stream-card"]').first().waitFor({ state: 'visible', timeout: 15_000 })
    const widths = await page.$$eval('[data-testid="stream-status"] .stream-row .sf', (nodes) =>
      nodes.map((node) => Math.round(node.getBoundingClientRect().width))
    )
    expect(widths.length).toBeGreaterThanOrEqual(12)
    const tooNarrow = widths.filter((width) => width < 96)
    expect(tooNarrow, '每个字段列都 >= 96px，实测：' + JSON.stringify(widths)).toEqual([])
  } finally {
    await context.close()
  }
})

test('[aes67-layout] 结构判据：一个流一块 + 无「最近调整」列 + 日志链接 + 诊断默认收起', async ({ browser }, testInfo) => {
  test.skip(testInfo.project.name !== 'chromium', '只看 chromium')
  const context = await newContext(browser, 412, 915, 3, true)
  const page = await context.newPage()
  try {
    await installAes67Fixture(page)
    await gotoPage(page, BASE_URL, '/aes67')
    await page.locator('[data-testid="stream-card"]').first().waitFor({ state: 'visible', timeout: 15_000 })

    // 1) 一个流 = 一块（夹具 3 路：2 路有实时数据 + 1 路无数据）
    await expect(page.locator('[data-testid="stream-card"]')).toHaveCount(3)
    // 2) 状态是短句（最多 3 个字），不是长句
    const badges = await page.locator('[data-testid="stream-status-badge"]').allInnerTexts()
    expect(badges.length).toBe(3)
    for (const badge of badges) expect(badge.trim().length).toBeLessThanOrEqual(3)
    // 有流但字段一个都没上报的那一路：状态写「缺数据」（不是绿点「收流中」）
    await expect(page.locator('[data-testid="stream-card"]').nth(1).locator('[data-testid="stream-status-badge"]')).toContainText('缺数据')
    // 没有实时数据的那一路：状态写「无数据」，字段写 —，正文不解释
    const noDataCard = page.locator('[data-testid="stream-card"]').nth(2)
    await expect(noDataCard.locator('[data-testid="stream-status-badge"]')).toContainText('无数据')
    await expect(noDataCard.locator('.sf__v').first()).toContainText('flow3')
    const noDataValues = await noDataCard.locator('.sf--buffer .sf__v, .sf--counters .sf__v').allInnerTexts()
    expect(noDataValues.every((value) => value.includes('—'))).toBe(true)

    // 3) 「最近调整」整列不存在：状态卡里没有表格/单元格
    expect(await page.locator('[data-testid="stream-status"] th').count()).toBe(0)
    expect(await page.locator('.adjustments-cell').count()).toBe(0)
    expect(await page.locator('[data-testid="stream-status"] .k-table').count()).toBe(0)

    // 4) 查看日志链接带过滤词
    const href = await page.locator('[data-testid="logs-link"]').first().getAttribute('href')
    expect(href ?? '').toContain('q=khaen-aes67-adapt')
    expect(href ?? '').toContain('/system/logs')

    // 5) 诊断默认收起；收起时原文不在可见文本里
    const details = page.locator('[data-testid="diagnostics"]')
    const openBefore = await details.evaluate((node) => (node as HTMLDetailsElement).open)
    expect(openBefore, '「诊断」必须默认收起').toBe(false)
    const visibleTextBefore = await page.evaluate(() => document.body.innerText)
    expect(visibleTextBefore.includes('cross-stream alignment')).toBe(false)

    // 6) 展开后能看到原文（只允许出现在折叠详情里）
    await details.locator('summary').click()
    await page.waitForTimeout(200)
    const rawText = await page.locator('[data-testid="diagnostics"] .diag__raw').first().innerText()
    expect(rawText).toContain('cross-stream alignment')
    // 数据来源路径也在诊断里
    await expect(page.locator('[data-testid="diag-source"]')).toContainText('/var/lib/khaen/rt-host-status.json')

    // 7) 超长流名不许被截断（完整渲染、可换行）
    const names = await page.locator('[data-testid="stream-card"] .stream-name').allInnerTexts()
    expect(names.some((name) => name.includes('auxiliary-return-primary-stage-receiver'))).toBe(true)
  } finally {
    await context.close()
  }
})

test('[aes67-layout] 「查看日志」落地页预填 ?q=khaen-aes67-adapt', async ({ browser }, testInfo) => {
  test.skip(testInfo.project.name !== 'chromium', '只看 chromium')
  const context = await newContext(browser, 412, 915, 3, true)
  const page = await context.newPage()
  try {
    await installAes67Fixture(page)
    await gotoPage(page, BASE_URL, '/aes67')
    await page.locator('[data-testid="logs-link"]').first().waitFor({ state: 'visible', timeout: 15_000 })
    await page.locator('[data-testid="logs-link"]').first().click()
    await page.waitForURL('**/system/logs?q=khaen-aes67-adapt', { timeout: 15_000 })
    const input = page.locator('[data-testid="log-query-input"]')
    await input.waitFor({ state: 'visible', timeout: 15_000 })
    expect(await input.inputValue()).toBe('khaen-aes67-adapt')
  } finally {
    await context.close()
  }
})
