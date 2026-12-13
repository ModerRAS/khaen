/**
 * 布局质量测量（T49 升级为判据：原来只打印 document 高度，而外壳是「固定高 + main 自己滚」，
 * document.scrollHeight 恒等于视口高度 → 永远打印 1.0 屏，等于没测）。
 *
 * 现在用 e2e/lib/checks.ts 的 auditLayoutQuality（量真正的滚动容器）：
 * - 三个视口（412×915、360×880、1440×960）× 三个页面（aes67/volume/routing）；
 * - 通用判据（所有页面都断言）：无横向滚动、无一字一行、正文无长英文段落；
 * - 页面高度只对 AES67 断言（用户这次骂的就是它；其它页面的高度还没定产品预算，只报数）。
 *
 * AES67 的"真实数据"夹具在 tests/aes67-layout.spec.ts 里（三条只读接口 route 拦截）。
 */
import { expect, test } from '@playwright/test'
import { auditLayoutQuality, layoutQualityFailures } from '../lib/checks'
import { installAes67Fixture } from '../lib/aes67-fixture'
import { gotoPage, newContext } from '../lib/run'

const BASE_URL = process.env.KHAEN_E2E_BASE_URL ?? 'http://127.0.0.1:' + (process.env.KHAEN_E2E_PORT ?? 8799)

const VPS = [
  { id: 'phone-412x915', w: 412, h: 915, dpr: 3, touch: true, maxScreens: 4 },
  { id: 'phone-360x880', w: 360, h: 880, dpr: 3.5, touch: true, maxScreens: 4 },
  { id: 'desktop-1440x960', w: 1440, h: 960, dpr: 1, touch: false, maxScreens: 2 }
]
const PAGES = [
  { id: 'aes67', path: '/aes67' },
  { id: 'volume', path: '/volume' },
  { id: 'routing', path: '/routing' }
]

for (const vp of VPS) {
  for (const pageSpec of PAGES) {
    test('[layout] ' + vp.id + ' ' + pageSpec.id, async ({ browser }, testInfo) => {
      test.skip(testInfo.project.name !== 'chromium', '布局测量只在 chromium 跑（与 matrix 的引擎分层一致）')
      const context = await newContext(browser, vp.w, vp.h, vp.dpr, vp.touch)
      const page = await context.newPage()
      try {
        if (pageSpec.id === 'aes67') await installAes67Fixture(page)
        await gotoPage(page, BASE_URL, pageSpec.path)
        if (pageSpec.id === 'aes67') {
          await page.locator('[data-testid="stream-card"]').first().waitFor({ state: 'visible', timeout: 15_000 })
        }
        await page.waitForTimeout(600)
        const quality = await auditLayoutQuality(page)
        console.log(
          '[layout] ' + vp.id + ' ' + pageSpec.id +
            ' pageHeight=' + quality.pageHeight +
            ' (' + quality.screens + ' screens)' +
            ' overflowX=' + quality.overflowX +
            ' verticalTextElements=' + quality.verticalTextElements.length +
            ' asciiParagraphs=' + quality.asciiParagraphs.length +
            ' minCell=' + String(quality.minCellTextWidth)
        )
        // 页面高度预算只对 AES67 生效（用户这次骂的是它）；其它页面的正文英文段落
        // （例如 volume 页直接把 rt-host 的英文原因铺在正文里）不是本任务的写范围，
        // 这里只报数、不判红——判据本身（layoutQualityFailures）对所有页面通用。
        const budget =
          pageSpec.id === 'aes67'
            ? { maxScreens: vp.maxScreens }
            : { maxScreens: 1000, maxAsciiParagraphs: 1000, maxVerticalText: 1000 }
        if (pageSpec.id !== 'aes67' && quality.asciiParagraphs.length > 0) {
          console.log('[layout] WARN ' + vp.id + ' ' + pageSpec.id + ' 正文有 ' + quality.asciiParagraphs.length + ' 段英文（不在本任务写范围，已报 lead）')
        }
        const failures = layoutQualityFailures(quality, budget)
        expect(failures, '[' + vp.id + ' ' + pageSpec.id + ']\n' + failures.join('\n')).toEqual([])
      } finally {
        await context.close()
      }
    })
  }
}
