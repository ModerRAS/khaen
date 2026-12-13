import { defineConfig } from '@playwright/test'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

/**
 * AES67 缓冲「目标延迟」输入框的真浏览器回归（2026-12-13 用户实测「输完就消失」）。
 *
 * 为什么单独一份配置：现有 playwright.config.ts 打的是 daemon **内嵌 dist**（发版快照），
 * 验不到当前 webui/src 的改动。这里用同一套本地临时栈（globalSetup 起真 daemon + 随机口令会话），
 * 但页面由 `vite preview` 提供**刚构建**的 dist，`/api` 代理到那个真 daemon ——
 * 于是「输入 → 保存 → 真回读」全部打在真 HTTP/真 CSRF 上，且不碰任何设备。
 */
const HERE = path.dirname(fileURLToPath(import.meta.url))
const API_PORT = Number(process.env.KHAEN_AES67_E2E_API_PORT ?? 8797)
const WEB_PORT = Number(process.env.KHAEN_AES67_E2E_WEB_PORT ?? 4199)

// globalSetup/lib/stack.ts 读 KHAEN_E2E_PORT；在本进程里先钉住，避免和别的 Playwright 进程抢端口。
process.env.KHAEN_E2E_PORT = String(API_PORT)

export default defineConfig({
  testDir: path.join(HERE, 'tests'),
  testMatch: ['webui-aes67-buffer-latency.spec.ts'],
  timeout: 180_000,
  expect: { timeout: 15_000 },
  fullyParallel: false,
  workers: 1,
  retries: 0,
  reporter: [
    ['list'],
    ['json', { outputFile: path.join(HERE, '.tmp', 'playwright-aes67-report.json') }]
  ],
  globalSetup: path.join(HERE, 'global-setup.ts'),
  globalTeardown: path.join(HERE, 'global-teardown.ts'),
  outputDir: path.join(HERE, 'test-results'),
  use: {
    baseURL: 'http://127.0.0.1:' + WEB_PORT,
    storageState: path.join(HERE, '.tmp', 'storage.json'),
    trace: 'off',
    video: 'off',
    screenshot: 'only-on-failure',
    actionTimeout: 20_000,
    navigationTimeout: 30_000
  },
  webServer: {
    command: 'npm run build && npm run preview -- --port ' + WEB_PORT + ' --strictPort',
    cwd: path.join(HERE, '..', 'webui'),
    env: { ...process.env, KHAEN_DEV_API: 'http://127.0.0.1:' + API_PORT },
    url: 'http://127.0.0.1:' + WEB_PORT,
    timeout: 240_000,
    reuseExistingServer: false
  },
  projects: [{ name: 'chromium', use: { browserName: 'chromium' } }]
})
