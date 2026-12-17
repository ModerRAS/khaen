/**
 * WebUI prototype-v2 验收（逐页走查 + 四步校准）的 Playwright 配置。
 *
 * 为什么不复用其它两份配置：
 *   - playwright.config.ts  的 globalSetup 起**真 daemon 二进制**（要 cargo build），四步校准页的
 *     groups/target-curves/measure/solve 端点在本机没有设备时会走 503，无法覆盖成功路径；
 *   - playwright.mock.config.ts 的契约 mock（webui/scripts/mock-auth-server.mjs）**没有实现**
 *     /api/calibration/groups 与 /api/calibration/target-curves（四步 v3 端点），
 *     四步页第二步会显示「组不可用」，第三步没有曲线可选 —— 只能验空态，验不了主链路。
 *
 * 所以本配置 = mock-auth-server（页面其它 10 页的契约数据）+ 本 spec 内 `page.route` 拦截
 * 四步校准的 v3 端点（groups / target-curves / jobs / artifacts / compare / 合并 apply / rollback）。
 * 好处：路由拦截在浏览器侧生效，不依赖 mock 进程实现，也不碰任何真设备。
 *
 * 纪律：全程不发声、不改设备状态（mock + 路由 mock 都是纯内存）。
 */
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { defineConfig, devices } from '@playwright/test'

const HERE = path.dirname(fileURLToPath(import.meta.url))
const WEBUI_DIR = path.resolve(HERE, '..', 'webui')

// 端口刻意远离其它 E2E 配置（8799 真栈 / 8801-8802 control tour），避免和工作机上别人在跑的
// vite preview 撞车（实测 8812 被别人占用过）。
const MOCK_PORT = Number(process.env.KHAEN_ACCEPT_MOCK_PORT ?? 8931)
const WEB_PORT = Number(process.env.KHAEN_ACCEPT_WEB_PORT ?? 8932)
const MOCK_ORIGIN = 'http://127.0.0.1:' + MOCK_PORT
const WEB_ORIGIN = 'http://127.0.0.1:' + WEB_PORT

export default defineConfig({
  testDir: './tests',
  // acceptance-v2 = 逐页/四步验收；acceptance-v2-touch = 移动端触控目标（2026-12-13 §5.2 未修项）
  testMatch: ['**/acceptance-v2.spec.ts', '**/acceptance-v2-touch.spec.ts', '**/acceptance-v2-confirm.spec.ts'],
  fullyParallel: false,
  workers: 1,
  retries: 0,
  forbidOnly: true,
  timeout: 600_000,
  expect: { timeout: 10_000 },
  reporter: [
    ['list'],
    ['json', { outputFile: path.join(HERE, '.tmp', 'acceptance-report.json') }]
  ],
  use: {
    baseURL: WEB_ORIGIN,
    viewport: { width: 1440, height: 900 },
    locale: 'zh-CN',
    timezoneId: 'Asia/Shanghai',
    reducedMotion: 'reduce',
    ignoreHTTPSErrors: true,
    actionTimeout: 10_000,
    navigationTimeout: 30_000,
    screenshot: 'off',
    trace: 'off',
    video: 'off'
  },
  projects: [
    {
      name: 'chromium',
      use: { ...devices['Desktop Chrome'], viewport: { width: 1440, height: 900 } }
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
