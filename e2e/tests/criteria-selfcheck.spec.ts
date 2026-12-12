/**
 * 判据自检（防止"为了跑绿而放宽判据"）。
 *
 * 背景：为了让 E2E 不再误报 sticky 冻结列，遮挡判据加了两种「可数的跳过」。
 * 一旦判据被改松，最危险的后果是**真正被挡住也不再报**。所以这里用人工注入的遮挡物
 * 做反向证明：如果检测手段还活着，这些注入必须被抓到。
 *
 * 这三条不依赖 khaen 的任何业务逻辑，只依赖 checks.ts 本身。
 */
import { expect, test } from '@playwright/test'
import { auditPage } from '../lib/checks'
import { gotoPage, newContext } from '../lib/run'

const BASE_URL = process.env.KHAEN_E2E_BASE_URL ?? 'http://127.0.0.1:' + (process.env.KHAEN_E2E_PORT ?? 8799)

test('[selfcheck] 真遮挡必须被抓到（注入全屏浮层）', async ({ browser }, testInfo) => {
  test.skip(testInfo.project.name !== 'chromium', '自检只在 chromium 跑')
  const context = await newContext(browser, 1280, 800, 1)
  const page = await context.newPage()
  try {
    await gotoPage(page, BASE_URL, '/')
    // 注入一个真正盖住整页的不透明浮层
    await page.evaluate(() => {
      const overlay = document.createElement('div')
      overlay.id = 'e2e-occluder'
      overlay.style.cssText = 'position:fixed;left:0;top:0;right:0;bottom:0;z-index:99999;background:rgb(20,20,20)'
      document.body.appendChild(overlay)
    })
    const audit = await auditPage(page, [{ name: '页面标题', selector: '.k-pagehead h1', required: true }], '/')
    const occluded = audit.failures.filter((failure) => failure.kind === 'occluded')
    expect(occluded.length, '注入全屏浮层后必须报 occluded，否则说明遮挡判据被改松了').toBeGreaterThan(0)
    expect(occluded[0].other?.selector ?? '').toContain('e2e-occluder')
  } finally {
    await context.close()
  }
})

test('[selfcheck] 未被遮挡的元素不许报 occluded（防误报）', async ({ browser }, testInfo) => {
  test.skip(testInfo.project.name !== 'chromium', '自检只在 chromium 跑')
  const context = await newContext(browser, 1280, 800, 1)
  const page = await context.newPage()
  try {
    await gotoPage(page, BASE_URL, '/')
    const audit = await auditPage(page, [{ name: '页面标题', selector: '.k-pagehead h1', required: true }], '/')
    const title = audit.elements[0]
    expect(title.found, '页面标题应存在').toBe(true)
    expect(title.skippedSelfScroll, '首页标题不该被跳过').toBe(false)
    expect(title.occludedBy, '首页标题不该被判遮挡').toBeNull()
  } finally {
    await context.close()
  }
})
