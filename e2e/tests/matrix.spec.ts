/**
 * Phase 1 / Phase 2：视口 × 引擎 × 页面 全矩阵。
 *
 * 判据（用户 2026-12-12 追加的「必须真的看得见」）：
 *   渲染 + console/pageerror + 横向/纵向溢出 + 几何可见 + **遮挡（elementFromPoint）**
 *   + 文本截断 + 固定底栏覆盖
 *
 * 纪律：断言照实失败，不为跑绿放宽阈值。
 */
import { expect, test } from '@playwright/test'
import { auditPage, auditRegions, findOverlappingText, summarizeAudit } from '../lib/checks'
import { keyElementsFor } from '../lib/key-elements'
import { collectConsole, gotoPage, newContext, shot, writeResult } from '../lib/run'
import { PAGES, PHASE2_VIEWPORT_IDS, VIEWPORTS } from '../lib/viewports'

const BASE_URL = process.env.KHAEN_E2E_BASE_URL ?? 'http://127.0.0.1:' + (process.env.KHAEN_E2E_PORT ?? 8799)

/** Phase 2：webkit/firefox 只跑代表性视口（用户定的 4 档），不铺满 14 档。 */
const PHASE2_ENGINES = ['webkit', 'firefox']

for (const viewport of VIEWPORTS) {
  for (const pageSpec of PAGES) {
    test(`[${viewport.id}] ${pageSpec.id} (${viewport.ratio} ${viewport.orientation})`, async ({ browser }, testInfo) => {
      const engine = testInfo.project.name
      // 引擎分层：非 chromium 只跑代表性视口
      test.skip(
        PHASE2_ENGINES.includes(engine) && !PHASE2_VIEWPORT_IDS.includes(viewport.id),
        engine + ' 只跑 Phase 2 代表性视口'
      )

      const context = await newContext(browser, viewport.width, viewport.height, viewport.dpr)
      const page = await context.newPage()
      const consoleCollector = collectConsole(page)
      const started = Date.now()
      try {
        await gotoPage(page, BASE_URL, pageSpec.path)
        const audit = await auditPage(page, pageElements(pageSpec.id), pageSpec.path)
        const elapsedMs = Date.now() - started

        // console error / pageerror 也算 FAIL（用户要求一条都不许有）
        const failures = [...audit.failures]

        // 相邻区域重叠：侧栏 vs 主内容（移动端抽屉式侧栏是浮层，故意覆盖，跳过）
        const layoutRegions = await auditRegions(page, [{ name: '侧栏 vs 主内容', a: '.app-sidebar', b: 'main.app-main' }])
        for (const region of layoutRegions) {
          if (region.overlapArea <= 1 || !region.rectA || !region.rectB) continue
          const fixedDrawer = await page.evaluate(() => {
            const sidebar = document.querySelector('.app-sidebar')
            if (!sidebar) return false
            return window.getComputedStyle(sidebar).position === 'fixed'
          })
          if (fixedDrawer) continue
          failures.push({
            kind: 'overlap',
            detail:
              region.name + ' 区域重叠 ' + Math.round(region.overlapArea) + ' px²（' +
              region.selectorA + ' left=' + Math.round(region.rectA.left) + ' right=' + Math.round(region.rectA.right) +
              '，' + region.selectorB + ' left=' + Math.round(region.rectB.left) + ' right=' + Math.round(region.rectB.right) + '）',
            selector: region.selectorA,
            rect: region.rectA
          })
        }

        // 表格行内叠字：相邻文字 rect 相交（行标题压格子那类）
        const overlaps = await findOverlappingText(page, '.k-table tbody tr', 20)
        for (const overlap of overlaps.slice(0, 3)) {
          failures.push({
            kind: 'overlap',
            detail: '表格行内文字重叠：' + overlap.a + ' × ' + overlap.b,
            rect: overlap.overlap
          })
        }
        if (consoleCollector.consoleErrors.length > 0) {
          failures.push({
            kind: 'console-error',
            detail: consoleCollector.consoleErrors.length + ' 条 console.error：' + consoleCollector.consoleErrors.slice(0, 3).join(' | ').slice(0, 400)
          })
        }
        if (consoleCollector.pageErrors.length > 0) {
          failures.push({
            kind: 'page-error',
            detail: consoleCollector.pageErrors.length + ' 条 pageerror：' + consoleCollector.pageErrors.slice(0, 2).join(' | ').slice(0, 500)
          })
        }

        const shotName = engine + '-' + viewport.id + '-' + pageSpec.id
        const screenshot = await shot(page, shotName)
        writeResult(shotName, {
          engine,
          viewport,
          page: pageSpec,
          elapsedMs,
          summary: summarizeAudit({ ...audit, failures }),
          failures,
          consoleErrors: consoleCollector.consoleErrors,
          resourceErrors: consoleCollector.resourceErrors,
          pageErrors: consoleCollector.pageErrors,
          audit,
          screenshot
        })

        expect(failures, `${engine} ${viewport.id} ${pageSpec.id}\n` + failures.map((f) => ' - [' + f.kind + '] ' + f.detail).join('\n')).toEqual([])
      } finally {
        await context.close()
      }
    })
  }
}

function pageElements(pageId: string) {
  return keyElementsFor(pageId)
}
