/**
 * 校准四步页（V3）真实浏览器验收（D-031 几何判据）。
 *
 * 覆盖（3 个视口 × 3 个引擎）：
 *   1) 第 1 步关键控件可见（安全提示 / 工程 / 通道 / 出声授权 / 开始按钮），
 *      开始按钮在未授权前是禁用的（不发出任何测量请求）；
 *   2) 第 2 步：组来自后端（select 有 option）、画板圆点可见且键盘可改增益、保存按钮可见；
 *   3) 第 3/4 步：占位可见、写清缺什么、**没有任何假按钮**；
 *   4) 全程 elementFromPoint 遮挡判定 + 区域不重叠（步骤条 vs 面板、画板 vs 侧栏）+ 零 console error。
 *
 * 判据全部用 e2e/lib/checks.ts（auditPage / auditRegions / summarizeAudit），不新造判据。
 */
import { expect, test } from '@playwright/test'
import { auditPage, auditRegions, summarizeAudit, type KeyElementSpec } from '../lib/checks'
import { collectConsole, gotoPage, newContext, shot, writeResult } from '../lib/run'
import { viewportById } from '../lib/viewports'

const BASE_URL = process.env.KHAEN_E2E_BASE_URL ?? 'http://127.0.0.1:' + (process.env.KHAEN_E2E_PORT ?? 8799)
const VIEWPORT_IDS = ['1440x960', '768x1024', '360x880']

const PAGE_BASE: KeyElementSpec[] = [
  { name: '页面标题', selector: '.k-pagehead h1', required: true },
  { name: '主内容区', selector: 'main.app-main', required: true },
  { name: '步骤条', selector: '.c3-step', max: 4, required: true }
]

const STEP1_ELEMENTS: KeyElementSpec[] = [
  ...PAGE_BASE,
  { name: '出声与引擎暂停提示', selector: '.c3-warn', required: true },
  { name: '工程输入', selector: '.c3-project', required: true },
  { name: '通道输入', selector: '.c3-channels', required: true },
  { name: '出声授权勾选', selector: '.c3-audible', required: true },
  { name: '开始测量按钮', selector: '.c3-start', required: true },
  { name: '点位只读说明', selector: '.c3-point', required: true }
]

const STEP2_ELEMENTS: KeyElementSpec[] = [
  ...PAGE_BASE,
  { name: '后端派生组下拉', selector: '.c3-group', required: true },
  { name: '曲线画板', selector: '.c3-board', required: true },
  { name: '画板圆点', selector: '.c3-board__handle', max: 3, required: true },
  { name: '保存按钮', selector: '.c3-save', required: true },
  { name: '已保存曲线区', selector: '.c3-curves', required: true }
]

for (const viewportId of VIEWPORT_IDS) {
  test('[calibration-v3] ' + viewportId + ' 四步关键控件可见、不遮挡、不重叠', async ({ browser }, testInfo) => {
    const engine = testInfo.project.name
    const viewport = viewportById(viewportId)
    const context = await newContext(browser, viewport.width, viewport.height, viewport.dpr, viewport.touch === true)
    const page = await context.newPage()
    const consoleCollector = collectConsole(page)
    const failures: string[] = []
    const audits: Record<string, unknown> = {}

    try {
      await gotoPage(page, BASE_URL, '/calibration')

      // ---- 第 1 步 ----
      const step1 = await auditPage(page, STEP1_ELEMENTS, '/calibration#1')
      audits.step1 = step1
      failures.push(...step1.failures.map((item) => '[step1:' + item.kind + '] ' + item.detail))

      const startDisabledBefore = await page.locator('.c3-start').isDisabled()
      if (!startDisabledBefore) failures.push('[step1] 开始按钮在未勾选出声授权时未禁用（会发出静默测量请求）')
      await page.locator('.c3-audible').check()
      const startDisabledAfter = await page.locator('.c3-start').isDisabled()
      if (startDisabledAfter) failures.push('[step1] 勾选出声授权后开始按钮仍禁用')

      // ---- 第 2 步 ----
      await page.locator('.c3-step[data-step="2"]').click()
      await page.locator('.c3-board').waitFor({ state: 'visible', timeout: 8000 })
      const groupOptions = await page.locator('.c3-group option').count()
      if (groupOptions < 1) failures.push('[step2] 组下拉没有任何 option（后端 /groups 未接或前端硬编码失败）')

      const step2 = await auditPage(page, STEP2_ELEMENTS, '/calibration#2')
      audits.step2 = step2
      failures.push(...step2.failures.map((item) => '[step2:' + item.kind + '] ' + item.detail))

      const regions = await auditRegions(page, [
        { name: '步骤条 vs 面板', a: '.c3-steps', b: '.c3-panel' },
        { name: '画板 vs 曲线参数栏', a: '.c3-board', b: '.c3-meta-wrap' }
      ])
      audits.regions = regions
      for (const region of regions) {
        if (region.rectA === null || region.rectB === null) continue
        if (region.overlapArea > 1) {
          failures.push('[regions] ' + region.name + ' 重叠 ' + Math.round(region.overlapArea) + ' px²')
        }
      }

      // 键盘可用性：聚焦第一个圆点，ArrowUp 必须真的改增益
      const handle = page.locator('.c3-board__handle').first()
      await handle.focus()
      const before = Number(await handle.getAttribute('aria-valuenow'))
      await handle.press('ArrowUp')
      const after = Number(await handle.getAttribute('aria-valuenow'))
      if (!(after > before)) failures.push('[step2] 圆点键盘 ArrowUp 未改增益：' + before + ' -> ' + after)
      const readoutText = (await page.locator('[data-testid="curve-readout"]').innerText()).trim()
      if (readoutText.length === 0) failures.push('[step2] 画板没有当前点读数')

      // 后端拒绝路径：把 20 Hz 抬到 +12 dB 后保存，daemon 的 E_TARGET_CURVE_INVALID
      // 必须把 details.reason 原样显示出来（本轮要求的核心判据之一）。
      await handle.focus()
      for (let press = 0; press < 6; press += 1) await handle.press('PageUp')
      await page.locator('.c3-save').click()
      const rejection = page.locator('.c3-reject')
      await rejection.waitFor({ state: 'visible', timeout: 8000 })
      const rejectionText = await rejection.innerText()
      if (!rejectionText.includes('E_TARGET_CURVE_INVALID')) failures.push('[step2] 拒绝区没有显示 E_TARGET_CURVE_INVALID')
      if (!/E_TGT_[A-Z_]+/.test(rejectionText)) failures.push('[step2] 拒绝区没有原样显示 details.reason（E_TGT_*）')
      await shot(page, 'calib-v3-' + engine + '-' + viewportId + '-rejected')

      // 回读路径：重置为平直后保存，页面必须显示服务端回执（id / 当前布局匹配）并刷新列表。
      await page.locator('.c3-reset').click()
      await page.locator('.c3-save').click()
      await page.locator('.c3-readback').waitFor({ state: 'visible', timeout: 8000 })
      const readbackText = await page.locator('.c3-readback').innerText()
      if (readbackText.length === 0) failures.push('[step2] 保存后没有回读区')
      const savedRows = await page.locator('.c3-curve-table tbody tr').count()
      if (savedRows < 1) failures.push('[step2] 保存成功后已保存曲线列表仍为空（未回读/未刷新）')

      await shot(page, 'calib-v3-' + engine + '-' + viewportId + '-step2')

      // ---- 第 3 / 4 步占位 ----
      for (const step of [3, 4] as const) {
        await page.locator('.c3-step[data-step="' + step + '"]').click()
        const placeholder = page.locator('[data-testid="placeholder-' + (step === 3 ? 'solve' : 'compare') + '"]')
        await placeholder.waitFor({ state: 'visible', timeout: 5000 })
        const placeholderAudit = await auditPage(
          page,
          [
            ...PAGE_BASE,
            { name: '占位卡片', selector: '[data-testid^="placeholder-"]', required: true },
            { name: '能力缺口说明', selector: '.c3-warn', required: true }
          ],
          '/calibration#' + step
        )
        audits['step' + step] = placeholderAudit
        failures.push(...placeholderAudit.failures.map((item) => '[step' + step + ':' + item.kind + '] ' + item.detail))
        const fakeButtons = await placeholder.locator('button').count()
        if (fakeButtons > 0) failures.push('[step' + step + '] 占位卡片里有 ' + fakeButtons + ' 个按钮（不许放假按钮）')
        const noteText = (await placeholder.locator('[data-testid$="-note"]').innerText()).trim()
        if (noteText.length === 0) failures.push('[step' + step + '] 缺少「缺什么」说明')
      }

      await shot(page, 'calib-v3-' + engine + '-' + viewportId + '-step4')

      if (consoleCollector.consoleErrors.length > 0) {
        failures.push('[console] ' + consoleCollector.consoleErrors.slice(0, 3).join(' | ').slice(0, 400))
      }
      if (consoleCollector.pageErrors.length > 0) {
        failures.push('[pageerror] ' + consoleCollector.pageErrors.slice(0, 2).join(' | ').slice(0, 500))
      }

      writeResult('calibration-v3-' + engine + '-' + viewportId, {
        engine,
        viewport,
        failures,
        consoleErrors: consoleCollector.consoleErrors,
        pageErrors: consoleCollector.pageErrors,
        summary: {
          step1: summarizeAudit(step1),
          step2: summarizeAudit(step2)
        },
        audits
      })

      expect(failures, engine + ' ' + viewportId + '\n' + failures.join('\n')).toEqual([])
    } finally {
      await context.close()
    }
  })
}
