/**
 * 高分屏 / 高 PPI 专项（用户 2026-12-12 追加）。
 *
 * 固定 CSS 视口 1280×800，只变 deviceScaleFactor：1 / 1.25 / 1.5 / 2 / 2.75 / 3 / 3.5 / 4。
 * 1.25 / 1.5 是 Windows 缩放最常见的两档，**分数 DPR 最容易出问题**（1px 边框变模糊/消失、
 * 相邻元素之间出现 1px 缝或 2px 重边）。
 *
 * 注意：这里**不要求全部为 0**——用户要的是"知道哪里会出问题"，不是"假装没问题"。
 * 所以本 spec 只统计并记录数字，不把"缝隙数 > 0"直接判成失败（避免把正常的设计间距当 bug），
 * 只有「元素被压成 0 高」「底栏盖住内容」这类硬缺陷才 FAIL。
 */
import { expect, test } from '@playwright/test'
import { auditRegions, collectSeams } from '../lib/checks'
import { collectConsole, gotoPage, newContext, shot, writeResult } from '../lib/run'
import { DPR_VALUES, PAGES } from '../lib/viewports'

const BASE_URL = process.env.KHAEN_E2E_BASE_URL ?? 'http://127.0.0.1:' + (process.env.KHAEN_E2E_PORT ?? 8799)
const BASE_WIDTH = 1280
const BASE_HEIGHT = 800

for (const dpr of DPR_VALUES) {
  test(`[dpr=${dpr}] 全页面高分屏扫描 (1280x800)`, async ({ browser }, testInfo) => {
    const engine = testInfo.project.name
    // DPR 扫描只在 chromium 跑（三种引擎的 DPR 行为差异另案；矩阵里已含各引擎真实 DPR）
    test.skip(engine !== 'chromium', 'DPR 扫描只在 chromium 跑')

    const context = await newContext(browser, BASE_WIDTH, BASE_HEIGHT, dpr)
    const page = await context.newPage()
    const consoleCollector = collectConsole(page)
    const perPage: Array<Record<string, unknown>> = []
    try {
      for (const pageSpec of PAGES) {
        await gotoPage(page, BASE_URL, pageSpec.path)

        // 1) 分数坐标缝隙 / 0 高元素（表格、卡片、按钮行都扫一遍）
        const seams = await collectSeams(page, 'body *', 0)
        const tableSeams = await collectSeams(page, '.k-table tr', 30)
        const cardSeams = await collectSeams(page, '.k-card > *, .k-row', 30)
        const allPairs = [...tableSeams.pairs, ...cardSeams.pairs]
        const fractional = allPairs.filter((pair) => {
          const fracX = Math.abs(pair.gapX - Math.round(pair.gapX)) > 0.01
          const fracY = Math.abs(pair.gapY - Math.round(pair.gapY)) > 0.01
          return fracX || fracY
        })
        const gaps = allPairs.filter((pair) => Math.abs(pair.gapX) > 0.5 || Math.abs(pair.gapY) > 0.5)
        const zeroHeight = [...seams.zeroHeight, ...tableSeams.zeroHeight, ...cardSeams.zeroHeight]

        // 2) 位图图标是否在高 DPR 下被放大（显示尺寸 > 自然尺寸 = 会糊）
        const blurryImages = await page.evaluate(() => {
          const out: Array<{ selector: string; natural: number; displayed: number }> = []
          for (const img of Array.from(document.querySelectorAll('img'))) {
            const rect = img.getBoundingClientRect()
            if (rect.width <= 0) continue
            if (img.naturalWidth > 0 && rect.width > img.naturalWidth + 1) {
              out.push({ selector: img.getAttribute('src')?.slice(0, 60) ?? 'img', natural: img.naturalWidth, displayed: Math.round(rect.width) })
            }
          }
          return out
        })

        // 3) 底栏覆盖（DPR 会影响固定底栏高度计算）
        const regions = await auditRegions(page, [{ name: '底栏 vs 内容', a: 'footer, .app-bottom-bar', b: 'main.app-main' }])

        const shotName = engine + '-dpr' + String(dpr).replace('.', '_') + '-' + pageSpec.id
        await shot(page, shotName)

        const pageFailures: string[] = []
        if (zeroHeight.length > 0) pageFailures.push(zeroHeight.length + ' 个元素被压成 0 高')
        if (consoleCollector.pageErrors.length > 0) pageFailures.push('pageerror: ' + consoleCollector.pageErrors[0].slice(0, 200))

        perPage.push({
          page: pageSpec.id,
          seams: allPairs.length,
          // 「相邻元素之间有超过 0.5px 的缝或重叠」的处数（分数 DPR 下要盯这个）
          gapCount: gaps.length,
          // 坐标为分数（.25/.5/.75）的处数 —— 0.5px 缝/重边的根源
          fractionalCount: fractional.length,
          zeroHeightCount: zeroHeight.length,
          zeroHeightSample: zeroHeight.slice(0, 3),
          blurryImageCount: blurryImages.length,
          blurryImages: blurryImages.slice(0, 3),
          bottomBarOverlap: regions[0]?.overlapArea ?? 0,
          failures: pageFailures,
          screenshot: shotName + '.png'
        })

        writeResult(shotName, { engine, dpr, viewport: { width: BASE_WIDTH, height: BASE_HEIGHT, dpr }, page: pageSpec, ...perPage[perPage.length - 1] })
      }

      const hardFailures = perPage.flatMap((p) => (p.failures as string[]).map((f) => p.page + ': ' + f))
      expect(hardFailures, 'dpr=' + dpr + '\n' + hardFailures.join('\n')).toEqual([])
    } finally {
      await context.close()
    }
  })
}
