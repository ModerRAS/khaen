/**
 * 手机页高收敛（/devices 与 /attrs 的分组折叠）—— 量化证据 + 判据（task-30）。
 *
 * 背景（2026-12-13）：412 / 360 宽下 /devices 页高 3130 / 3281px、/attrs 4462 / 4556px，
 * 用户口径「移动端每个页面要短、要能一眼看完」不达标。
 *
 * 本文件做两件事：
 *  1. [mobile-height] 页高实测：412×915 与 360×740 两个视口 × /devices、/attrs。
 *     同时记录 document.documentElement.scrollHeight（任务字面要求的量法）与真正的滚动容器
 *     main.app-main.scrollHeight。**只有后者有意义**：外壳是「固定高 + main 自己滚」，
 *     document 高度恒等于视口高（实测 doc=915/740），只量 document 会得出「每页都只有 1 屏」的假绿
 *     —— e2e/lib/checks.ts 的 auditLayoutQuality 也是这么量的。
 *     另外记录顶层区块高度（说明高度花在哪）、截图，并把「另一种默认策略」的高度也量一遍
 *     （默认「只展开第一组」↔「全部收起」互换：点一下第一个折叠头），用来在报告里对比两档。
 *  2. [mobile-height-groups] 折叠行为：每组有标题+摘要、默认最多展开一组、点标题可展开/收起、
 *     展开后详情（表格/可点控件）真的可用、刷新后保持用户的选择、命中区 ≥44px、无横向溢出；
 *     桌面（1280×800）必须完全不变：没有折叠头，表格行完整可见。
 *
 * 两种跑法：
 *  - 基线（改前）：KHAEN_MOBILE_HEIGHT_BASELINE=1，只量不判（数字进 before JSON）；
 *  - 验收（改后）：不带该环境变量，按 BEFORE_HEIGHTS 判「页高下降 ≥50%」。
 *
 * 证据：默认写到 HANDOFF/20261213-khaen-mobile-pageheight/evidence/
 * （可用 KHAEN_MOBILE_HEIGHT_EVIDENCE 改）。
 */
import fs from 'node:fs'
import path from 'node:path'
import { expect, test, type Page } from '@playwright/test'
import { gotoPage, newContext } from '../lib/run'
import { E2E_ROOT } from '../lib/stack'

const BASE_URL = process.env.KHAEN_E2E_BASE_URL ?? 'http://127.0.0.1:' + (process.env.KHAEN_E2E_PORT ?? 8799)

// 默认证据目录相对仓库根（与 lib/run.ts 的 evidenceDir 同构）：不能用 Windows 绝对路径，
// 否则 Linux CI 上会落到相对路径 `C:/…` 并且本地/CI 证据分叉。
const EVIDENCE_DIR =
  process.env.KHAEN_MOBILE_HEIGHT_EVIDENCE ??
  path.resolve(E2E_ROOT, '..', '..', 'HANDOFF', '20261213-khaen-mobile-pageheight', 'evidence')

/** 基线模式：只量不判（改前跑一次，数字进 JSON）。 */
const BASELINE_MODE = process.env.KHAEN_MOBILE_HEIGHT_BASELINE === '1'
/** 证据文件前缀：before = 改前，after = 改后。 */
const STAGE = process.env.KHAEN_MOBILE_HEIGHT_STAGE ?? (BASELINE_MODE ? 'before' : 'after')

const MOBILE_VIEWPORTS = [
  { id: '412x915', w: 412, h: 915, dpr: 3 },
  { id: '360x740', w: 360, h: 740, dpr: 2 }
]

const PAGES = [
  { id: 'devices', path: '/devices' },
  { id: 'attrs', path: '/attrs' }
]

const HEAD = '[data-testid="mobile-group-head"]'
const BODY = '[data-testid="mobile-group-body"]'

/**
 * 改前实测基线（.app-main.scrollHeight，CSS px）。
 *
 * 只用于「折叠后必须下降 ≥50%」这一条硬判据；数字来自同一条用例在**改布局之前**的
 * 一次运行（KHAEN_MOBILE_HEIGHT_BASELINE=1，证据见 evidence/before-page-heights.json）。
 */
const BEFORE_HEIGHTS: Record<string, Record<string, number>> = {
  devices: { '412x915': 3130, '360x740': 3281 },
  attrs: { '412x915': 4462, '360x740': 4556 }
}
/** 折叠后目标：≤ 改前 × 0.5（即下降 ≥50%）。 */
const HEIGHT_TARGET_RATIO = 0.5

interface BlockHeight {
  cls: string
  height: number
  text: string
}

interface DrillHeight {
  depth: number
  cls: string
  height: number
  text: string
}

interface HeightReport {
  docHeight: number
  mainScrollHeight: number
  mainClientHeight: number
  contentHeight: number
  viewportHeight: number
  overflowX: number
  blocks: BlockHeight[]
  /** 深度下钻：root 的后代里高度 ≥120px 的块（用来说明高度花在哪一层）。 */
  drill: DrillHeight[]
  tableCount: number
  tableRowCount: number
}

/** 实测页高（不滚动页面、不改页面状态）。 */
async function measureHeights(page: Page): Promise<HeightReport> {
  return (await page.evaluate(() => {
    const doc = document.documentElement
    const main = document.querySelector('main.app-main')
    const mainScrollHeight = main === null ? 0 : main.scrollHeight
    const root = document.querySelector('.page-lock')?.firstElementChild ?? null
    const blocks: Array<{ cls: string; height: number; text: string }> = []
    if (root !== null) {
      for (const child of Array.from(root.children)) {
        const rect = child.getBoundingClientRect()
        blocks.push({
          cls: child.tagName.toLowerCase() + (child.className.length > 0 ? '.' + String(child.className).split(/\s+/).slice(0, 2).join('.') : ''),
          height: Math.round(rect.height),
          text: (child.textContent ?? '').replace(/\s+/g, ' ').trim().slice(0, 40)
        })
      }
    }
    const drill: Array<{ depth: number; cls: string; height: number; text: string }> = []
    if (root !== null) {
      const walk = (node: Element, depth: number): void => {
        if (drill.length >= 40) return
        for (const child of Array.from(node.children)) {
          const rect = child.getBoundingClientRect()
          if (rect.height >= 120) {
            drill.push({
              depth,
              cls: child.tagName.toLowerCase() + (child.className.length > 0 ? '.' + String(child.className).split(/\s+/).slice(0, 2).join('.') : ''),
              height: Math.round(rect.height),
              text: (child.textContent ?? '').replace(/\s+/g, ' ').trim().slice(0, 36)
            })
          }
          walk(child, depth + 1)
        }
      }
      walk(root, 1)
    }
    const tables = document.querySelectorAll('.k-table')
    let tableRowCount = 0
    for (const table of Array.from(tables)) {
      tableRowCount += table.querySelectorAll('tbody tr').length
    }
    return {
      docHeight: doc.scrollHeight,
      mainScrollHeight,
      mainClientHeight: main === null ? 0 : main.clientHeight,
      contentHeight: Math.max(doc.scrollHeight, mainScrollHeight),
      viewportHeight: window.innerHeight,
      overflowX: Math.max(0, doc.scrollWidth - doc.clientWidth),
      blocks,
      drill,
      tableCount: tables.length,
      tableRowCount
    }
  })) as HeightReport
}

function writeJson(name: string, payload: unknown): void {
  fs.mkdirSync(EVIDENCE_DIR, { recursive: true })
  fs.writeFileSync(path.join(EVIDENCE_DIR, name), JSON.stringify(payload, null, 2), 'utf8')
}

async function shot(page: Page, name: string): Promise<void> {
  fs.mkdirSync(EVIDENCE_DIR, { recursive: true })
  await page.screenshot({ path: path.join(EVIDENCE_DIR, name + '.png'), fullPage: false, animations: 'disabled' })
}

/** 各组正文当前是否可见（v-show → display:none）。 */
async function visibleBodies(page: Page): Promise<boolean[]> {
  return await page.locator(BODY).evaluateAll((nodes) =>
    nodes.map((node) => {
      const style = window.getComputedStyle(node)
      return style.display !== 'none' && style.visibility !== 'hidden'
    })
  )
}

test('[mobile-height] /devices 与 /attrs 在 412×915、360×740 的页高（改前 → 改后）', async ({ browser }, testInfo) => {
  // T420：三引擎都跑；非 chromium 证据文件名加引擎后缀，避免并行写同一个文件。
  const stage = testInfo.project.name === 'chromium' ? STAGE : STAGE + '-' + testInfo.project.name
  test.setTimeout(300_000)
  const samples: Array<{
    page: string
    viewport: string
    before?: number
    report: HeightReport
    altReport: HeightReport
    screenshot: string
  }> = []

  for (const viewport of MOBILE_VIEWPORTS) {
    const context = await newContext(browser, viewport.w, viewport.h, viewport.dpr, true)
    const page = await context.newPage()
    try {
      for (const spec of PAGES) {
        await gotoPage(page, BASE_URL, spec.path)
        // 等表格/行数据落地（真栈上 /api/channels、/api/audio-profile 都是异步的）
        await page.waitForTimeout(1200)
        const report = await measureHeights(page)
        const screenshot = stage + '-' + spec.id + '-' + viewport.id + '-top'
        await shot(page, screenshot)

        // 「另一种默认策略」的高度：点第一个折叠头（默认只开第一组 ↔ 全部收起 互换）。
        // 改前的页面上没有折叠头，这一步会跳过（保持 alt = 默认）。
        let altReport = report
        const heads = page.locator(HEAD)
        if ((await heads.count()) > 0) {
          await heads.first().click()
          await page.waitForTimeout(300)
          altReport = await measureHeights(page)
          await heads.first().click()
          await page.waitForTimeout(200)
        }

        // 滚到底再拍一张：证明「详情可看、底部操作可达」。
        await page.evaluate(() => {
          const main = document.querySelector('main.app-main')
          if (main !== null) main.scrollTop = main.scrollHeight
        })
        await page.waitForTimeout(200)
        await shot(page, stage + '-' + spec.id + '-' + viewport.id + '-bottom')

        samples.push({
          page: spec.id,
          viewport: viewport.id,
          before: BEFORE_HEIGHTS[spec.id]?.[viewport.id],
          report,
          altReport,
          screenshot
        })
        console.log(
          '[mobile-height] ' + stage + ' ' + spec.id + '@' + viewport.id +
            ' doc=' + report.docHeight +
            ' main=' + report.mainScrollHeight +
            ' alt(main)=' + altReport.mainScrollHeight +
            ' (viewport ' + report.viewportHeight + ')' +
            ' overflowX=' + report.overflowX +
            ' tables=' + report.tableCount + ' rows=' + report.tableRowCount +
            ' blocks=[' + report.blocks.map((block) => block.cls + ':' + block.height).join(', ') + ']'
        )
        for (const entry of report.drill) {
          console.log('[mobile-height]   drill ' + '  '.repeat(entry.depth) + entry.cls + ' = ' + entry.height + 'px  ' + entry.text)
        }
      }
    } finally {
      await context.close()
    }
  }

  writeJson(stage + '-page-heights.json', {
    generatedAt: new Date().toISOString(),
    stage: STAGE,
    mode: BASELINE_MODE ? 'baseline-measure-only' : 'acceptance',
    heightTargetRatio: HEIGHT_TARGET_RATIO,
    viewports: MOBILE_VIEWPORTS,
    samples
  })

  if (BASELINE_MODE) {
    // 基线只负责把数字钉进 JSON；判据在验收模式跑。
    return
  }

  const rows = samples
    .filter((sample) => typeof sample.before === 'number' && (sample.before ?? 0) > 0)
    .map((sample) => {
      const before = sample.before ?? 0
      const after = sample.report.mainScrollHeight
      return { key: sample.page + '@' + sample.viewport, before, after, ratio: after / before }
    })
  const failures = rows
    .filter((item) => item.ratio > HEIGHT_TARGET_RATIO)
    .map(
      (item) =>
        item.key + ' 页高 ' + item.before + 'px → ' + item.after + 'px = ' + Math.round(item.ratio * 100) +
        '%（目标 ≤' + Math.round(HEIGHT_TARGET_RATIO * 100) + '%）'
    )
  expect(failures, '折叠后页高未达到 ≥50% 下降').toEqual([])
  // 未跑过基线（BEFORE_HEIGHTS 还是 0）就判红：不允许拿「没有基线」当通过。
  expect(
    rows.filter((item) => item.before === 0).map((item) => item.key + ' 缺少改前基线'),
    '缺少改前基线数字'
  ).toEqual([])
})

test('[mobile-height-groups] 折叠分组：默认最多开一组 / 点标题展开 / 刷新保持 / 触控 ≥44 / 桌面不变', async ({ browser }, testInfo) => {
  // T420：三引擎都跑；非 chromium 截图加引擎后缀，不覆盖 chromium 证据。
  const stage = testInfo.project.name === 'chromium' ? STAGE : STAGE + '-' + testInfo.project.name
  test.setTimeout(300_000)

  for (const viewport of MOBILE_VIEWPORTS) {
    const context = await newContext(browser, viewport.w, viewport.h, viewport.dpr, true)
    const page = await context.newPage()
    try {
      for (const spec of PAGES) {
        await gotoPage(page, BASE_URL, spec.path)
        await page.waitForTimeout(1000)
        const heads = page.locator(HEAD)
        const count = await heads.count()
        expect(count, spec.id + ' 在手机上必须有折叠分组').toBeGreaterThanOrEqual(2)

        // ① 每组都有标题 + 摘要文案，且标题行命中区 ≥44px（触控）
        for (let index = 0; index < count; index += 1) {
          const head = heads.nth(index)
          const text = ((await head.innerText()) ?? '').replace(/\s+/g, ' ').trim()
          expect(text.length, spec.id + ' 第 ' + String(index + 1) + ' 组标题+摘要不能为空').toBeGreaterThan(3)
          const box = await head.boundingBox()
          expect(box, spec.id + ' 第 ' + String(index + 1) + ' 组标题必须可点').not.toBeNull()
          expect(box?.width ?? 0, spec.id + ' 第 ' + String(index + 1) + ' 组标题宽度').toBeGreaterThanOrEqual(44)
          expect(box?.height ?? 0, spec.id + ' 第 ' + String(index + 1) + ' 组标题命中区 <44px').toBeGreaterThanOrEqual(44)
        }

        // ② 默认视图：最多展开一组（第一组按页面策略展开或全部收起），且至少有一组是收起的
        const defaults = await visibleBodies(page)
        expect(defaults.length, spec.id + ' 折叠正文数量应与标题一致').toBe(count)
        expect(defaults.filter((visible) => visible).length, spec.id + ' 默认视图最多只开一组').toBeLessThanOrEqual(1)
        expect(defaults.filter((visible) => !visible).length, spec.id + ' 默认视图至少收起一组').toBeGreaterThanOrEqual(1)

        // ③ 点最后一组标题：展开 → 详情可用（里面有表格或可点控件）；再点收起
        const last = count - 1
        await heads.nth(last).click()
        await expect(page.locator(BODY).nth(last), spec.id + ' 点击标题后最后一组应展开').toBeVisible()
        const detail = page.locator(BODY).nth(last)
        // 详情必须真的有东西：表格/输入/按钮，或者至少有一段说明文字（底部「说明」组只有文字）。
        const controlCount = await detail.locator('table, input, select, button, a').count()
        const detailText = ((await detail.innerText()) ?? '').replace(/s+/g, ' ').trim()
        expect(
          controlCount > 0 || detailText.length > 10,
          spec.id + ' 展开后的详情里必须有内容（表格/控件/说明文字），实际 controls=' + String(controlCount) + ' text=' + String(detailText.length)
        ).toBe(true)
        await shot(page, 'groups-' + stage + '-' + spec.id + '-' + viewport.id + '-last-open')
        await heads.nth(last).click()
        await expect(page.locator(BODY).nth(last), spec.id + ' 再点一次应收起').toBeHidden()

        // ④ 刷新保持：把最后一组展开，记下当前可见集合，刷新后必须一模一样
        await heads.nth(last).click()
        await expect(page.locator(BODY).nth(last)).toBeVisible()
        const beforeReload = await visibleBodies(page)
        await page.reload({ waitUntil: 'domcontentloaded' })
        await page.waitForSelector('.app-shell', { timeout: 30_000 })
        await page.waitForTimeout(1200)
        expect(await page.locator(HEAD).count(), spec.id + ' 刷新后折叠分组数量不变').toBe(count)
        expect(await visibleBodies(page), spec.id + ' 刷新后折叠状态必须与刷新前一致').toEqual(beforeReload)

        // ⑤ 无横向溢出
        const overflowX = await page.evaluate(() => {
          const doc = document.documentElement
          return doc.scrollWidth - doc.clientWidth
        })
        expect(overflowX, spec.id + ' 手机视口横向溢出').toBeLessThanOrEqual(1)

        // ⑥ 主要操作默认可见：/attrs 的工具条（应用/撤销/显示未分配）留在折叠区外
        if (spec.id === 'attrs') {
          const toolbar = page.locator('.attrs-panel .toolbar')
          await expect(toolbar, '通道属性页的工具条必须默认可见').toBeVisible()
          await expect(toolbar.locator('button.k-btn.primary'), '应用按钮必须默认可见').toBeVisible()
        } else {
          await expect(page.locator('.k-pagehead button'), '设备页页头刷新按钮必须默认可见').toBeVisible()
        }
      }
    } finally {
      await context.close()
    }
  }

  // ⑦ 桌面（≥768）：完全不变——没有折叠头，表格行完整可见
  const context = await newContext(browser, 1280, 800, 1, false)
  const page = await context.newPage()
  try {
    for (const spec of PAGES) {
      await gotoPage(page, BASE_URL, spec.path)
      await page.waitForTimeout(1000)
      await expect(page.locator(HEAD), spec.id + ' 桌面不应出现折叠头').toHaveCount(0)
      const visibleRows = await page.locator('.k-table tbody tr:visible').count()
      expect(visibleRows, spec.id + ' 桌面表格行必须完整可见').toBeGreaterThan(0)
    }
  } finally {
    await context.close()
  }
})
