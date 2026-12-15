/**
 * 测试运行期公共件：浏览器上下文、console/pageerror 采集、证据落盘。
 */
import type { Browser, BrowserContext, ConsoleMessage, Page } from '@playwright/test'
import fs from 'node:fs'
import path from 'node:path'
import { E2E_ROOT, STORAGE_FILE } from './stack'

/** 截图/结果落盘目录：交接证据目录（HANDOFF 是工作区唯一交接目录）。 */
export function evidenceDir(): string {
  const fromEnv = process.env.KHAEN_E2E_EVIDENCE
  const dir = fromEnv
    ? path.resolve(fromEnv)
    : path.resolve(E2E_ROOT, '..', '..', 'HANDOFF', '20261212-khaen-webui-e2e', 'evidence')
  fs.mkdirSync(dir, { recursive: true })
  return dir
}

export function resultsDir(): string {
  const dir = path.join(evidenceDir(), 'results')
  fs.mkdirSync(dir, { recursive: true })
  return dir
}

/** 采集 console error / pageerror（页面导航前调用）。 */
export interface ConsoleCollector {
  /** 真正的 JS console.error（前端代码打的，必须一条都没有）。 */
  consoleErrors: string[]
  /** 资源加载失败（浏览器自动打的 error；本地栈上日志端点 503 属于宿主能力缺失，单独统计）。 */
  resourceErrors: string[]
  pageErrors: string[]
}

export function collectConsole(page: Page): ConsoleCollector {
  const collector: ConsoleCollector = { consoleErrors: [], resourceErrors: [], pageErrors: [] }
  page.on('console', (message: ConsoleMessage) => {
    if (message.type() !== 'error') return
    const text = message.text()
    // Chromium 把「HTTP 4xx/5xx 资源」也记成 console error；它没有 JS 堆栈，不代表前端代码报错。
    // 要区分开：前者是后端能力问题，后者才是前端 bug。
    if (/^Failed to load resource/i.test(text)) {
      collector.resourceErrors.push(text)
      return
    }
    collector.consoleErrors.push(text)
  })
  page.on('pageerror', (error: Error) => {
    collector.pageErrors.push(error.stack ?? (error.name + ': ' + error.message))
  })
  return collector
}

/** 新建一个带登录态、指定视口与 DPR 的上下文。 */
export async function newContext(
  browser: Browser,
  width: number,
  height: number,
  dpr: number,
  hasTouch = false
): Promise<BrowserContext> {
  return await browser.newContext({
    viewport: { width, height },
    deviceScaleFactor: dpr,
    // pointer: coarse —— 手机档必须开，否则 RoutingView 里 @media (pointer: coarse) 的
    // --pin hack 不会生效，横屏手机那一档会跑出假绿。
    hasTouch,
    storageState: STORAGE_FILE,
    ignoreHTTPSErrors: true,
    locale: 'zh-CN',
    timezoneId: 'Asia/Shanghai',
    reducedMotion: 'reduce'
  })
}

/** 打开页面并等它稳定（前端有轮询，networkidle 可能永远不来，所以用 domcontentloaded + 等壳）。 */
export async function gotoPage(page: Page, baseUrl: string, routePath: string): Promise<void> {
  await page.goto(baseUrl + routePath, { waitUntil: 'domcontentloaded' })
  // 等 Vue 挂载：出现 .app-shell 或登录页表单；最多等 8 秒，超时也继续（让审计判白屏）。
  await page
    .waitForSelector('.app-shell, .login-card, form', { timeout: 8000 })
    .catch(() => undefined)
  // 给首屏数据请求一点时间（页面挂载后立刻拉 /api/*）
  await page.waitForTimeout(700)
}

/** 写一份组合结果 JSON（每个组合一个文件，避免并发写冲突）。 */
export function writeResult(fileName: string, data: unknown): void {
  const file = path.join(resultsDir(), fileName + '.json')
  fs.writeFileSync(file, JSON.stringify(data, null, 2), 'utf8')
}

/** 截图到证据目录，文件名 <engine>-<viewport>-<page>.png（用户要求可直接翻）。 */
export async function shot(page: Page, name: string): Promise<string> {
  const file = path.join(evidenceDir(), name + '.png')
  let lastError: unknown
  // Chromium 在重 DOM 页面偶发 "Protocol error (Page.captureScreenshot): Unable to capture screenshot"
  // （2026-12-16 CI：chromium 1440x960 /system/logs 一次）。截图是证据采集，不应把一次浏览器
  // 协议抖动判成 UI 缺陷；重试 3 次（退避 250/500/750 ms）。若仍失败照实抛出，不静默丢证据。
  for (let attempt = 0; attempt < 3; attempt++) {
    try {
      await page.screenshot({ path: file, fullPage: false, animations: 'disabled' })
      return file
    } catch (error) {
      lastError = error
      await page.waitForTimeout(250 * (attempt + 1))
    }
  }
  throw lastError
}
