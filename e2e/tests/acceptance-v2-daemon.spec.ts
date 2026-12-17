/**
 * 逐页走查（**真实 daemon 数据**）：11 页 × 3 视口，取布局判据 + 截图。
 *
 * 与 acceptance-v2.spec.ts 的分工：
 *   - 那份跑 mock 后端，验「四步校准」主链路与失败提示；
 *   - 这份跑 e2e/lib/stack.ts 起的一次性真 daemon，验「其余 10 页在真数据下的布局」。
 *
 * 登录态来自 globalSetup 写的 storageState（临时栈会话），不再走登录页。
 */
import fs from 'node:fs'
import path from 'node:path'
import { expect, test } from '@playwright/test'
import { collectLayout, type LayoutReport } from '../lib/accept-layout'
import { E2E_ROOT } from '../lib/stack'

const EVIDENCE_DIR =
  process.env.KHAEN_ACCEPT_EVIDENCE ??
  path.resolve(E2E_ROOT, '..', '..', 'HANDOFF', '20261213-khaen-webui-prototype-v2-acceptance', 'evidence')

const PAGES = [
  { route: '/', id: 'overview', label: '概览' },
  { route: '/volume', id: 'volume', label: '音量与静音' },
  { route: '/plan', id: 'plan', label: '方案与声道' },
  { route: '/aes67', id: 'aes67', label: 'AES67 输入' },
  { route: '/devices', id: 'devices', label: '设备与映射' },
  { route: '/routing', id: 'routing', label: '路由矩阵' },
  { route: '/attrs', id: 'attrs', label: '通道属性' },
  { route: '/format', id: 'format', label: '音频格式' },
  { route: '/calibration', id: 'calibration', label: '校准' },
  { route: '/system', id: 'system', label: '系统信息' },
  { route: '/system/logs', id: 'system-logs', label: '日志' }
]

const VIEWPORTS = [
  { id: '1440x900', width: 1440, height: 900, mobile: false },
  { id: '412x915', width: 412, height: 915, mobile: true },
  { id: '360x880', width: 360, height: 880, mobile: true }
]

test('[accept-daemon-layout] 真 daemon 数据下 11 页 × 3 视口布局判据 + 截图', async ({ page }, testInfo) => {
  test.setTimeout(600_000)
  // T420：三引擎都跑；非 chromium 的截图/JSON 加引擎后缀，避免并行互相覆盖（chromium 名称不变）。
  const engineSuffix = testInfo.project.name === 'chromium' ? '' : '-' + testInfo.project.name
  const records: Array<Record<string, unknown>> = []
  const jsErrors: string[] = []
  page.on('pageerror', (error) => jsErrors.push(error.message.slice(0, 300)))

  for (const viewport of VIEWPORTS) {
    await page.setViewportSize({ width: viewport.width, height: viewport.height })
    for (const spec of PAGES) {
      await page.goto(spec.route, { waitUntil: 'domcontentloaded' })
      await page.waitForSelector('.app-shell', { timeout: 60_000 })
      await page.waitForTimeout(1200)
      const layout = (await page.evaluate(collectLayout)) as LayoutReport
      fs.mkdirSync(EVIDENCE_DIR, { recursive: true })
      await page.screenshot({
        path: path.join(EVIDENCE_DIR, 'daemon' + engineSuffix + '-' + spec.id + '-' + viewport.id + '.png'),
        fullPage: false
      })
      const text = (await page.locator('.app-main').innerText().catch(() => '')).slice(0, 1500)
      records.push({ page: spec.id, route: spec.route, viewport: viewport.id, mobile: viewport.mobile, layout, text })
    }
  }

  fs.writeFileSync(
    path.join(EVIDENCE_DIR, 'layout-sweep-daemon' + engineSuffix + '.json'),
    JSON.stringify({ generatedAt: new Date().toISOString(), jsErrors, records }, null, 2),
    'utf8'
  )

  const scrolling = records.filter((record) => (record.layout as LayoutReport).doc.scrollsHorizontally)
  expect(
    scrolling.map((record) => record.page + '@' + record.viewport),
    '真 daemon 下文档横向滚动'
  ).toEqual([])
  expect(jsErrors, '真 daemon 下 JS 异常').toEqual([])
})
