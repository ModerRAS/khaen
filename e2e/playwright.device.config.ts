/**
 * 部署门禁 · 第三段（D-042）：对**设备**跑的 Playwright 配置。
 *
 * 与 playwright.config.ts 的区别（这个区别是本文件存在的理由）：
 *   - **没有 globalSetup**：那份 globalSetup 会起一个本地临时栈（127.0.0.1:8799），
 *     而这一层要验的是**设备**，绝不能拿本地栈顶替；
 *   - testMatch 只收 device-smoke.spec.ts，不把本地矩阵用例拖到设备上跑；
 *   - 单 worker 串行：设备只有一台，写路径（/volume）是共享状态，并发会互相踩。
 *
 * 用法：
 *   BASE_URL=http://192.168.63.222 KHAEN_DEPLOY_PASSWORD='<管理员密码>' \
 *     npx playwright test --config=playwright.device.config.ts
 *   或：npm run test:device
 */
import { defineConfig } from '@playwright/test'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const HERE = path.dirname(fileURLToPath(import.meta.url))
const BASE_URL = (process.env.BASE_URL ?? process.env.KHAEN_DEVICE_BASE_URL ?? 'http://192.168.63.222').replace(/\/+$/, '')

export default defineConfig({
  testDir: path.join(HERE, 'tests'),
  testMatch: /device-smoke\.spec\.ts/,
  timeout: 180_000,
  expect: { timeout: 10_000 },
  fullyParallel: false,
  forbidOnly: false,
  retries: 0,
  workers: 1,
  reporter: [
    ['list'],
    ['json', { outputFile: path.join(HERE, '.tmp', 'device-report.json') }],
    ['html', { outputFolder: path.join(HERE, 'playwright-report-device'), open: 'never' }]
  ],
  outputDir: path.join(HERE, 'test-results-device'),
  use: {
    baseURL: BASE_URL,
    trace: 'off',
    video: 'off',
    // 门禁失败要能直接看：失败截图比日志有用（D-031 的教训）。
    screenshot: 'only-on-failure',
    actionTimeout: 15_000,
    navigationTimeout: 30_000
  },
  projects: [
    {
      name: 'device-chromium',
      use: { browserName: 'chromium', launchOptions: { args: ['--font-render-hinting=none'] } }
    }
  ]
})
