/**
 * WebUI prototype-v2 验收（**真实 daemon 数据**）配置：本地临时栈 + 最新前端源码。
 *
 * 为什么还要一份：mock 后端不实现 /api/routing、/api/bass、/api/channels 的部分读端点（405），
 * 那些页面在 mock 下只能看见错误态，看不到真实布局 —— 逐页走查必须用真数据。
 * 这里起的是 e2e/lib/stack.ts 的**一次性** khaen-daemon（临时状态目录 + 随机密码 + 设备夹具拷贝）：
 * 本机没有声卡/网卡 → 音频相关端点会如实降级（503 / not_wired），正好验证页面对失败的显示；
 * 全程不碰真实设备、不出声。
 */
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { defineConfig, devices } from '@playwright/test'

const HERE = path.dirname(fileURLToPath(import.meta.url))
const WEBUI_DIR = path.resolve(HERE, '..', 'webui')
const WEB_PORT = Number(process.env.KHAEN_ACCEPT_DAEMON_WEB_PORT ?? 8942)

export default defineConfig({
  testDir: './tests',
  testMatch: '**/acceptance-v2-daemon.spec.ts',
  fullyParallel: false,
  workers: 1,
  retries: 0,
  forbidOnly: true,
  timeout: 600_000,
  expect: { timeout: 10_000 },
  reporter: [['list'], ['json', { outputFile: path.join(HERE, '.tmp', 'acceptance-daemon-report.json') }]],
  globalSetup: path.join(HERE, 'global-setup.ts'),
  globalTeardown: path.join(HERE, 'global-teardown.ts'),
  use: {
    baseURL: 'http://127.0.0.1:' + WEB_PORT,
    viewport: { width: 1440, height: 900 },
    locale: 'zh-CN',
    timezoneId: 'Asia/Shanghai',
    reducedMotion: 'reduce',
    storageState: path.join(HERE, '.tmp', 'storage.json'),
    actionTimeout: 10_000,
    navigationTimeout: 30_000,
    screenshot: 'off',
    trace: 'off',
    video: 'off'
  },
  projects: [{ name: 'chromium', use: { ...devices['Desktop Chrome'], viewport: { width: 1440, height: 900 } } }],
  webServer: [
    {
      name: 'vite',
      command: 'npm run dev -- --port ' + WEB_PORT + ' --strictPort',
      cwd: WEBUI_DIR,
      env: { KHAEN_DEV_API: 'http://127.0.0.1:' + String(process.env.KHAEN_E2E_PORT ?? 8799) },
      url: 'http://127.0.0.1:' + WEB_PORT + '/login',
      timeout: 240_000,
      reuseExistingServer: false,
      stdout: 'pipe',
      stderr: 'pipe'
    }
  ]
})
