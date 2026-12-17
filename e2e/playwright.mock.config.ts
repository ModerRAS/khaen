/**
 * WebUI 控件动态巡检的 Playwright 配置：**契约 mock 后端 + 最新前端源码 + 真实 Chromium**。
 *
 * 为什么单独一份配置（而不是复用 playwright.config.ts）：
 *   - 那份配置的 globalSetup 起的是**真 daemon 二进制**（cargo build + 真设备模型），要构建、要端口、
 *     本地栈里没有 /volume、/format、/events 等能力，无法覆盖写路径；
 *   - 本配置要的是「今天可以点、不出声、不碰设备」：mock 是纯本地进程（webui/scripts/mock-auth-server.mjs，
 *     内存态、契约形状、未接线一律 503/未上报），点它的写接口不会碰真设备；
 *   - mock 每次进程重启都回到「未配置密码」，所以巡检用页面自己的「初始化密码」流程建立会话。
 *
 * 起两个进程（webServer 数组）：
 *   1) node scripts/mock-auth-server.mjs --port <MOCK_PORT>   （cwd = webui）
 *   2) npm run dev -- --port <WEB_PORT> --strictPort          （cwd = webui，KHAEN_DEV_API 指向 mock）
 *      vite.config.ts 把 /api、/__mock、/healthz 代理到 KHAEN_DEV_API，页面本身不做任何改动。
 *
 * reuseExistingServer: false —— 巡检断言「mock 默认未配置密码 → 走初始化流程」，
 * 复用一个旧 mock 进程（已配置过密码）会让登录用例假红，所以这里宁可端口被占时**直接报错**。
 *
 * project：chromium + webkit（T426 起 webkit 也跑巡检，证 Safari 内核下按钮/保存链路同样工作；
 *   firefox 暂不纳入——巡检是功能级点击，不做跨引擎渲染对比，Firefox 的 pointer:coarse 差异在 e2e.sh 的专项里已覆盖）。
 * 不挂 globalSetup / storageState：每个用例自己通过页面登录，避免把会话塞进 context 里掩盖认证缺陷。
 */
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { defineConfig, devices } from '@playwright/test'

const HERE = path.dirname(fileURLToPath(import.meta.url))
/** webui 包根（scripts/、vite.config.ts、package.json 都在这）。 */
const WEBUI_DIR = path.resolve(HERE, '..', 'webui')

const MOCK_PORT = Number(process.env.KHAEN_CONTROL_TOUR_MOCK_PORT ?? 8801)
const WEB_PORT = Number(process.env.KHAEN_CONTROL_TOUR_WEB_PORT ?? 8802)
const MOCK_ORIGIN = 'http://127.0.0.1:' + MOCK_PORT
const WEB_ORIGIN = 'http://127.0.0.1:' + WEB_PORT

export default defineConfig({
  testDir: './tests',
  /** 只跑巡检 spec：不与其它历史 spec 混跑（它们依赖真 daemon 的 globalSetup）。 */
  testMatch: '**/webui-controls.spec.ts',
  fullyParallel: false,
  workers: 1,
  retries: 0,
  forbidOnly: true,
  timeout: 240_000,
  expect: { timeout: 10_000 },
  reporter: [['list'], ['json', { outputFile: path.join(HERE, '.tmp', 'control-tour-report.json') }]],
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
