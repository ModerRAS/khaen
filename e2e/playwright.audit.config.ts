/**
 * WebUI 全页真实 daemon 审计的 Playwright 配置（T428）：**真 daemon + 真前端 + 真浏览器、零 page.route mock**。
 *
 * 与其它配置的分工：
 *   - playwright.config.ts：本地临时栈，跑布局/写路径/Phase2 等常规 E2E（mock 读接口让控件可达）；
 *   - playwright.audit.config.ts：只跑 webui-audit-vm.spec.ts，12 路由只读巡检 + 控件清点 + 覆盖层/草稿/四步导航/下载；
 *     栈由 global-setup-audit.ts 起：本地临时状态、KHAEN_RT_TARGET=process、KHAEN_MEASURE_BACKEND=fake（不出声）、
 *     KHAEN_SPEAKER_TEST=off、允许重启/引擎对话框（只打开，不发写请求）；一次性口令只进进程环境。
 *
 * 本地/CI（T429 起三引擎）：**逐引擎单独调用**，每次 globalSetup 起一份全新临时栈，证据目录也按引擎分开；
 * 不要一次跑三个 project 共用栈/证据（校准用例会写测量/求解状态，截图/JSON 同名会互相覆盖）：
 *   npx playwright test --config=playwright.audit.config.ts --project=chromium tests/webui-audit-vm.spec.ts
 *   npx playwright test --config=playwright.audit.config.ts --project=webkit  tests/webui-audit-vm.spec.ts
 *   npx playwright test --config=playwright.audit.config.ts --project=firefox tests/webui-audit-vm.spec.ts
 * 证据目录：KHAEN_AUDIT_EVIDENCE（缺省 e2e/.tmp/audit-evidence；CI 按引擎写 test-results/audit-evidence[-webkit|-firefox]，失败随 artifact 上传）。
 * 浏览器差异：WebKit/Firefox 必须每条 afterEach 关闭 context（串行多页 WebKit 会卡 goto）；Firefox 把 /api/events
 * EventSource 的导航中断/连接失败报成 JS 错误，仅在文本命中 /api/events + 那两句时归 eventSourceNoise（其余仍判红）。
 * 已知环境边界：process 目标下 GET /api/volume available=false → 音量写用例显式 skip；
 *   /api/system/logs 在无 journalctl 的机器上 503 logs_unavailable 由 tour 单列（不算 5xx 失败）。
 */
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { defineConfig } from '@playwright/test'

const HERE = path.dirname(fileURLToPath(import.meta.url))

export default defineConfig({
  testDir: './tests',
  testMatch: '**/webui-audit-vm.spec.ts',
  timeout: 180_000,
  expect: { timeout: 10_000 },
  fullyParallel: false,
  workers: 1,
  retries: 0,
  forbidOnly: Boolean(process.env.CI),
  reporter: [['list']],
  outputDir: path.join(HERE, 'test-results', 'audit'),
  globalSetup: './global-setup-audit.ts',
  globalTeardown: './global-teardown-audit.ts',
  use: {
    baseURL: 'http://127.0.0.1:' + (process.env.KHAEN_E2E_PORT ?? '8799'),
    viewport: { width: 1440, height: 960 },
    locale: 'zh-CN',
    timezoneId: 'Asia/Shanghai',
    reducedMotion: 'reduce',
    ignoreHTTPSErrors: true,
    actionTimeout: 20_000,
    navigationTimeout: 30_000,
    screenshot: 'off',
    trace: 'off',
    video: 'off'
  },
  projects: [
    { name: 'chromium', use: { browserName: 'chromium' } },
    { name: 'webkit', use: { browserName: 'webkit' } },
    { name: 'firefox', use: { browserName: 'firefox' } }
  ]
})
