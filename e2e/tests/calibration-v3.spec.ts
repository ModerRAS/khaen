/**
 * 校准四步页（V3）真实浏览器验收（D-031 几何判据）。
 *
 * 覆盖（3 个视口 × 3 个引擎）：
 *   1) 第 1 步关键控件可见（安全提示 / 工程 / 通道 / 出声授权 / 开始按钮），
 *      开始按钮在未授权前是禁用的（不发出任何测量请求）；
 *   2) 第 2 步：组来自后端（select 有 option）、画板圆点可见且键盘可改增益、保存按钮可见；
 *   3) 第 3/4 步：真按钮（求解/应用）存在且可点；点求解必须出现后端 job 或 daemon 原文，
 *      不许"点完没反应"、不许假成功；没有可应用方案时第 4 步给出原因 + 可点的「去第 3 步」；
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

const STEP3_ELEMENTS: KeyElementSpec[] = [
  ...PAGE_BASE,
  { name: '求解面板', selector: '[data-testid="solve-panel"]', required: true },
  { name: '求解组下拉', selector: '.c3-solve-group', required: true },
  { name: '求解曲线下拉', selector: '.c3-solve-curve', required: true },
  { name: '求解按钮', selector: '.c3-solve', required: true }
]

const STEP4_ELEMENTS: KeyElementSpec[] = [
  ...PAGE_BASE,
  { name: '应用面板', selector: '[data-testid="apply-panel"]', required: true },
  { name: '可应用方案或空态说明', selector: '.c3-apply-plan, .c3-apply-empty', required: true }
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

      const startButton = page.locator('.c3-start')
      const startDisabledBefore = await startButton.isDisabled()
      if (!startDisabledBefore) failures.push('[step1] 开始按钮在未勾选出声授权时未禁用（会发出静默测量请求）')
      await page.locator('.c3-audible').check()
      // T380：第 1 步默认闭环（目标 80 dB SPL + 低音炮带限）。闭环要逐通道配平，
      // 没有「通道」后台一定 400，所以按钮这时必须仍禁用 —— 这是如实禁用，不是接线断了。
      if (!(await startButton.isDisabled())) {
        failures.push('[step1] 默认闭环下没填「通道」时开始按钮不该可点（会发一个注定 400 的请求）')
      }
      const groupChannels = await page.evaluate(async () => {
        const response = await fetch('/api/calibration/groups', { credentials: 'include' })
        if (!response.ok) return [] as number[]
        const payload = (await response.json()) as { groups?: Array<{ channels?: number[] }> }
        const seen = new Set<number>()
        for (const group of payload.groups ?? []) for (const channel of group.channels ?? []) seen.add(channel)
        return [...seen].sort((left, right) => left - right)
      })
      if (groupChannels.length === 0) {
        failures.push('[step1] 后台 /groups 没有派生通道：默认闭环无处可配平（页面会一直禁用开始按钮）')
      } else {
        await page.locator('.c3-channels').fill(groupChannels.join(','))
        if (await startButton.isDisabled()) failures.push('[step1] 勾选出声授权并填好通道后开始按钮仍禁用')
      }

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

      // ---- 第 3 步：真求解按钮（不再是占位卡）----
      await page.locator('.c3-step[data-step="3"]').click()
      await page.locator('[data-testid="solve-panel"]').waitFor({ state: 'visible', timeout: 8000 })
      const step3Audit = await auditPage(page, STEP3_ELEMENTS, '/calibration#3')
      audits.step3 = step3Audit
      failures.push(...step3Audit.failures.map((item) => '[step3:' + item.kind + '] ' + item.detail))

      // 选一条曲线（第 2 步刚保存过；并行跑时可能有多条，显式选第一条而不是指望自动选中）。
      const curveSelect = page.locator('.c3-solve-curve')
      const curveOptionCount = await curveSelect.locator('option').count()
      if (curveOptionCount <= 1) {
        failures.push('[step3] 曲线下拉没有可选曲线（第 2 步刚保存过一条，说明列表没刷新）')
      } else {
        await curveSelect.selectOption({ index: 1 })
      }
      const solveButton = page.locator('.c3-solve')
      if ((await solveButton.count()) === 0) {
        failures.push('[step3] 没有求解按钮（真按钮缺失）')
      } else if (await solveButton.isDisabled()) {
        failures.push('[step3] 选好组/曲线后求解按钮仍被禁用')
      } else {
        await solveButton.click()
      }
      // 真实写路径：必须出现后端 job 或 daemon 原文，绝不允许"点完没反应"。
      await page.locator('.c3-solve-job, .c3-solve-error').first().waitFor({ state: 'visible', timeout: 20000 })
      await page
        .locator('.c3-solve-summary, .c3-solve-error, .c3-solve-job .c3-stage')
        .first()
        .waitFor({ state: 'visible', timeout: 25000 })
      const solvePanelText = await page.locator('[data-testid="solve-panel"]').innerText()
      const solveJobVisible = (await page.locator('.c3-solve-job').count()) > 0
      const solveSummaryVisible = (await page.locator('.c3-solve-summary').count()) > 0
      const solveErrorVisible = (await page.locator('.c3-solve-error').count()) > 0
      if (!solveJobVisible && !solveErrorVisible) {
        failures.push('[step3] 点了求解既没有 job 也没有 daemon 错误')
      }
      if (solveErrorVisible && !/E_SOLVE_[A-Z_]+|switch_busy|not_wired|E_CAL_/.test(solvePanelText)) {
        failures.push('[step3] 失败时没有原样显示 daemon 稳定码')
      }
      if (solveSummaryVisible && !/PREDICTED_ONLY/.test(solvePanelText)) {
        failures.push('[step3] 求解摘要没有显示 PREDICTED_ONLY')
      }
      if (solveSummaryVisible && !/[0-9a-f]{64}/.test(solvePanelText)) {
        failures.push('[step3] 求解摘要没有显示 plan sha256')
      }
      await shot(page, 'calib-v3-' + engine + '-' + viewportId + '-step3')

      // ---- 第 4 步：真应用按钮（有方案）或空态 + 可点「去第 3 步」----
      await page.locator('.c3-step[data-step="4"]').click()
      await page.locator('[data-testid="apply-panel"]').waitFor({ state: 'visible', timeout: 8000 })
      const step4Audit = await auditPage(page, STEP4_ELEMENTS, '/calibration#4')
      audits.step4 = step4Audit
      failures.push(...step4Audit.failures.map((item) => '[step4:' + item.kind + '] ' + item.detail))

      const applyButton = page.locator('.c3-apply')
      const applyEmpty = page.locator('.c3-apply-empty')
      if ((await applyButton.count()) > 0) {
        // 有可应用方案：按钮可点；已应用时必须禁用且给出回执，不许禁用得没理由。
        if (await applyButton.isDisabled()) {
          const appliedFacts = await page.locator('.c3-apply-applied-facts').count()
          if (appliedFacts === 0) failures.push('[step4] 应用按钮被禁用但没有已应用回执/原因')
        } else {
          await applyButton.click()
          await page.locator('.c3-apply-receipt, .c3-apply-error').first().waitFor({ state: 'visible', timeout: 20000 })
        }
      } else if ((await applyEmpty.count()) > 0) {
        // 真实栈里求解会失败（没有测量工程）：空态必须给原因，并提供一个可点的真按钮。
        const emptyText = (await applyEmpty.innerText()).trim()
        if (emptyText.length === 0) failures.push('[step4] 空态没有说明为什么不能应用')
        const gotoStep3 = page.locator('.c3-goto-step3')
        if ((await gotoStep3.count()) === 0) {
          failures.push('[step4] 空态没有「去第 3 步」真按钮')
        } else {
          await gotoStep3.click()
          await page.locator('[data-testid="solve-panel"]').waitFor({ state: 'visible', timeout: 8000 })
        }
      } else {
        failures.push('[step4] 既没有应用按钮也没有空态（面板坏了）')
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
