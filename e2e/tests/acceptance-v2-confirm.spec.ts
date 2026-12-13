/**
 * 重启卡的二次确认词（2026-12-13 WebUI 验收 §5.2 未修项）。
 *
 * 缺陷：中文界面要求用户输入英文单词 `restart` 才能重启（i18n 里 zh-CN 的
 * system.restart.confirmWord 也写的是 'restart'）。
 *
 * 修法：确认词取 i18n（中文界面「重启」、英文界面 restart），校验只有
 * src/lib/confirmWord.ts 一处实现（RestartCard.vue 调用）。
 *
 * 本用例在**中文界面**下钉住：
 *   1. 提示里给出的确认词是中文「重启」；
 *   2. 输英文 restart → 本地拦住、**不发请求**、显示「确认词不正确」；
 *   3. 输中文「重启」→ 真的 POST /api/system/restart {target:"rt-host"} 并显示成功。
 *
 * 纪律：mock 后端（纯内存），不碰设备、不出声。
 */
import { expect, test, type Page } from '@playwright/test'

const MOCK_ORIGIN = 'http://127.0.0.1:' + String(process.env.KHAEN_ACCEPT_MOCK_PORT ?? 8931)
const ADMIN_PASSWORD = 'Accept-2026-12-13-Khaen9'
let SESSION_COOKIE: string | null = null

async function sessionCookie(): Promise<string> {
  if (SESSION_COOKIE !== null) return SESSION_COOKIE
  const body = JSON.stringify({ password: ADMIN_PASSWORD, confirm: ADMIN_PASSWORD })
  const headers = { 'content-type': 'application/json' }
  let response = await fetch(MOCK_ORIGIN + '/api/auth/setup', { method: 'POST', headers, body })
  if (!response.ok) {
    response = await fetch(MOCK_ORIGIN + '/api/auth/login', { method: 'POST', headers, body })
  }
  if (!response.ok) throw new Error('auth failed: HTTP ' + String(response.status))
  const cookies = response.headers.getSetCookie?.() ?? []
  const found = cookies.map((cookie) => cookie.split(';')[0] ?? '').find((cookie) => cookie.startsWith('khaen_session='))
  if (found === undefined) throw new Error('no khaen_session cookie')
  SESSION_COOKIE = found.slice('khaen_session='.length)
  return SESSION_COOKIE
}

async function login(page: Page): Promise<void> {
  const token = await sessionCookie()
  await page.context().addCookies([
    {
      name: 'khaen_session',
      value: token,
      domain: '127.0.0.1',
      path: '/',
      expires: Math.floor(Date.now() / 1000) + 3600,
      httpOnly: true,
      secure: false,
      sameSite: 'Strict'
    }
  ])
}

test('[accept-restart-confirm-word] 中文界面用中文确认词「重启」才能提交重启', async ({ page }) => {
  test.setTimeout(180_000)
  await login(page)
  const restartRequests: string[] = []
  page.on('request', (request) => {
    if (request.url().endsWith('/api/system/restart')) restartRequests.push(request.postData() ?? '')
  })

  await page.goto('/system', { waitUntil: 'domcontentloaded' })
  await page.waitForSelector('.app-shell', { timeout: 30_000 })
  await page.waitForSelector('#system-restart', { timeout: 30_000 })

  // 卡片标题/按钮不再说内部名词「rt-host」
  const card = page.locator('#system-restart')
  await expect(card).toContainText('重启音频引擎')

  await card.locator('.restart-card__body button').click()
  const dialog = page.locator('.el-dialog')
  await expect(dialog).toBeVisible({ timeout: 15_000 })
  // 确认词提示必须是中文词（改前是英文 restart）
  await expect(dialog.locator('.restart-card__word')).toContainText('重启')
  await expect(dialog.locator('.restart-card__word')).not.toContainText('restart')

  const input = dialog.locator('input')
  const confirmButton = dialog.locator('.el-dialog__footer button').last()

  // 输英文 restart：本地拦住，不发请求
  await input.fill('restart')
  await confirmButton.click()
  await expect(dialog.locator('.restart-card__error')).toContainText('确认词不正确')
  expect(restartRequests, '确认词不匹配时不允许发重启请求').toHaveLength(0)

  // 输中文「重启」：真的提交
  await input.fill('重启')
  await confirmButton.click()
  await expect(dialog).toBeHidden({ timeout: 15_000 })
  expect(restartRequests, '中文确认词必须能提交重启请求').toHaveLength(1)
  expect(restartRequests[0]).toContain('"target":"rt-host"')
  await expect(page.locator('.el-message')).toContainText('已请求重启音频引擎')
})
