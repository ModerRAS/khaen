/**
 * 第 4 步「对比」E2E 的 Playwright 配置：**契约 mock 后端 + 最新前端源码 + 三种引擎（chromium / webkit / firefox）**。
 * T425 起扩到三引擎：compare 面板的 SVG 坐标/缺失态/失败态必须在 Safari、Firefox 内核下同样成立；
 * workers=1 串行跑，mock 进程只初始化一次密码（固定 ADMIN_PASSWORD，后续用例走普通登录）。
 *
 * 为什么不复用 playwright.mock.config.ts：那份配置的 testMatch 只收 webui-controls.spec.ts
 * （控件动态巡检是长跑、单用例，混进来会让两件事互相拖慢/互相影响）；也不需要
 * playwright.config.ts 的 globalSetup（那要 cargo build 真 daemon，而本轮验的端点用 page.route
 * 精确 mock 就够，真 daemon 里反倒造不出「三曲线齐全 / 只有 measured / 400 / 500」这四种状态）。
 *
 * 起两个进程（webServer 数组，与 mock 配置同形）：
 *   1) node scripts/mock-auth-server.mjs --port <MOCK_PORT>   （cwd = webui，内存态契约 mock）
 *   2) npm run dev -- --port <WEB_PORT> --strictPort          （cwd = webui，KHAEN_DEV_API 指向 mock）
 *      vite.config.ts 把 /api、/__mock、/healthz 代理到 KHAEN_DEV_API，页面本身不改一行。
 *
 * reuseExistingServer: false —— 用例依赖 mock 每次都是「未配置密码」的新进程（走初始化流程登录），
 * 复用旧的已配置密码进程会让登录步骤假红，所以端口被占时宁可直接报错。
 *
 * 端口可覆盖：KHAEN_COMPARE_MOCK_PORT（默认 8941）/ KHAEN_COMPARE_WEB_PORT（默认 8942）。
 */
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { defineConfig, devices } from '@playwright/test'

const HERE = path.dirname(fileURLToPath(import.meta.url))
/** webui 包根（scripts/、vite.config.ts、package.json 都在这）。 */
const WEBUI_DIR = path.resolve(HERE, '..', 'webui')

const MOCK_PORT = Number(process.env.KHAEN_COMPARE_MOCK_PORT ?? 8941)
const WEB_PORT = Number(process.env.KHAEN_COMPARE_WEB_PORT ?? 8942)
const MOCK_ORIGIN = 'http://127.0.0.1:' + MOCK_PORT
const WEB_ORIGIN = 'http://127.0.0.1:' + WEB_PORT

export default defineConfig({
  testDir: './tests',
  /** 只跑对比第 4 步：其它历史 spec 依赖真 daemon 的 globalSetup，不能混跑。 */
  testMatch: '**/compare-step.spec.ts',
  fullyParallel: false,
  workers: 1,
  retries: 0,
  forbidOnly: true,
  timeout: 180_000,
  expect: { timeout: 10_000 },
  reporter: [['list'], ['json', { outputFile: path.join(HERE, '.tmp', 'compare-step-report.json') }]],
  use: {
    baseURL: WEB_ORIGIN,
    viewport: { width: 1600, height: 1100 },
    locale: 'zh-CN',
    timezoneId: 'Asia/Shanghai',
    reducedMotion: 'reduce',
    ignoreHTTPSErrors: true,
    actionTimeout: 8_000,
    navigationTimeout: 25_000,
    screenshot: 'off',
    trace: 'off',
    video: 'off'
  },
  projects: [
    {
      name: 'chromium',
      use: { ...devices['Desktop Chrome'], viewport: { width: 1600, height: 1100 } }
    },
    {
      name: 'webkit',
      use: { ...devices['Desktop Safari'], viewport: { width: 1600, height: 1100 } }
    },
    {
      name: 'firefox',
      use: { ...devices['Desktop Firefox'], viewport: { width: 1600, height: 1100 } }
    }
  ],
  webServer: [
    {
      name: 'mock',
      command: 'node scripts/mock-auth-server.mjs --port ' + MOCK_PORT,
      cwd: WEBUI_DIR,
      url: MOCK_ORIGIN + '/healthz',
      timeout: 120_000,
      reuseExistingServer: false,
      stdout: 'pipe',
      stderr: 'pipe'
    },
    {
      name: 'vite',
      command: 'npm run dev -- --port ' + WEB_PORT + ' --strictPort',
      cwd: WEBUI_DIR,
      env: { KHAEN_DEV_API: MOCK_ORIGIN },
      url: WEB_ORIGIN + '/login',
      timeout: 240_000,
      reuseExistingServer: false,
      stdout: 'pipe',
      stderr: 'pipe'
    }
  ]
})
