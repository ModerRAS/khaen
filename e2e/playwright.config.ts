/**
 * Playwright 配置：本地临时栈 + 三种浏览器引擎。
 *
 * 引擎分工（用户要求，别静默跳过）：
 * - chromium：Phase 1 全矩阵（14 视口 × 11 页面）+ DPR 扫描 + 路由矩阵专项
 * - webkit  ：Phase 2 代表性视口（模拟 Safari / iOS）
 * - firefox ：Phase 2 代表性视口
 *
 * 跑法见 e2e/README.md。
 */
import { defineConfig } from '@playwright/test'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const HERE = path.dirname(fileURLToPath(import.meta.url))
const PORT = Number(process.env.KHAEN_E2E_PORT ?? 8799)

export default defineConfig({
  testDir: path.join(HERE, 'tests'),
  /**
   * 契约-mock 专用的 spec 不在这份配置里跑：它们用 page.route 精确替换后端响应
   * （compare-step.spec.ts 要造「三曲线齐全 / 只有 measured / 400 / 500」四种状态），
   * 跑在本配置的真 daemon 栈上只会得到假红。对应配置：playwright.compare.config.ts。
   */
  testIgnore: ['**/compare-step.spec.ts'],
  timeout: 90_000,
  expect: { timeout: 10_000 },
  fullyParallel: true,
  forbidOnly: Boolean(process.env.CI),
  retries: 0,
  workers: Number(process.env.KHAEN_E2E_WORKERS ?? (process.env.CI ? 2 : 4)),
  reporter: [
    ['list'],
    ['json', { outputFile: path.join(HERE, '.tmp', 'playwright-report.json') }],
    // 报告/失败产物放 e2e 根下：CI 的 upload-artifact 就抓这两个目录（.github/workflows/ci.yml），
    // 放到 .tmp 里会让 CI 上传到空目录。
    ['html', { outputFolder: path.join(HERE, 'playwright-report'), open: 'never' }]
  ],
  globalSetup: path.join(HERE, 'global-setup.ts'),
  globalTeardown: path.join(HERE, 'global-teardown.ts'),
  outputDir: path.join(HERE, 'test-results'),
  use: {
    baseURL: 'http://127.0.0.1:' + PORT,
    // 登录态：globalSetup 写的 storageState（本地临时栈的会话 Cookie）。
    storageState: path.join(HERE, '.tmp', 'storage.json'),
    trace: 'off',
    video: 'off',
    screenshot: 'off',
    actionTimeout: 15_000,
    navigationTimeout: 30_000
  },
  projects: [
    // 注意：--font-render-hinting 只对 Chromium 有效，别挂到 webkit/firefox 上（会启动失败）。
    { name: 'chromium', use: { browserName: 'chromium', launchOptions: { args: ['--font-render-hinting=none'] } } },
    { name: 'webkit', use: { browserName: 'webkit' } },
    { name: 'firefox', use: { browserName: 'firefox' } }
  ]
})
