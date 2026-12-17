/**
 * 布局质量测量（T49 升级为判据：原来只打印 document 高度，而外壳是「固定高 + main 自己滚」，
 * document.scrollHeight 恒等于视口高度 → 永远打印 1.0 屏，等于没测）。
 *
 * 现在用 e2e/lib/checks.ts 的 auditLayoutQuality（量真正的滚动容器）：
 * - 三个视口（412×915、360×880、1440×960）× 三个页面（aes67/volume/routing）；
 * - T419 起不再锁 chromium：webkit / firefox（Phase 2）跑同一套 DOM 判据；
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
    test('[layout] ' + vp.id + ' ' + pageSpec.id, async ({ browser }) => {
      // T419：布局判据不锁 chromium，Phase 2（webkit/firefox）同样跑（同一套 DOM 判据，多引擎验证）。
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
        // 页面高度预算只对 AES67 生效（用户这次骂的是它）；横向滚动 / 一字一行 / 正文长英文段落
        // 对所有页面都是硬判据（volume 的 daemon 英文原文已收进「后台原文」折叠详情，T418）。
        const budget = pageSpec.id === 'aes67' ? { maxScreens: vp.maxScreens } : { maxScreens: 1000 }
        const failures = layoutQualityFailures(quality, budget)
        expect(failures, '[' + vp.id + ' ' + pageSpec.id + ']\n' + failures.join('\n')).toEqual([])

        // volume：daemon 原文必须仍可展开查看（不是删掉英文，而是只许进折叠详情）。
        if (pageSpec.id === 'volume') {
          const raw = page.locator('details.volume-raw')
          if ((await raw.count()) > 0) {
            const first = raw.first()
            await expect(first, '后台原文默认必须是折叠的').not.toHaveAttribute('open', '')
            await first.locator('summary').click()
            const rawText = (await first.innerText()).trim()
            expect(rawText.length, '展开「后台原文」后必须能看到 daemon 原文').toBeGreaterThan(20)
            expect(rawText, '折叠详情里必须保留 daemon 的原始英文说明').toMatch(/[A-Za-z]{3,}/)
          }
        }
      } finally {
        await context.close()
      }
    })
  }
}
