import { expect, test } from '@playwright/test'

/**
 * AES67 → 折叠「缓冲设置」→ 目标延迟（ms）：真打字回归（2026-12-13 用户实测「输完就消失」）。
 *
 * 根因：输入框「单向 :value + 每次 update:model-value 回写草稿」，el-input-number 在输入中间态
 * emit null → 草稿被清空 → :value 回写 null → 输入框自己变空。
 *
 * 覆盖四条判据：
 *   1. 清空后逐字输入 12.5，**不失焦**时值仍在（旧实现这里已经空了）；
 *   2. 失焦提交后值仍是 12.5（0.5 步进不被取整），并出现「有未保存改动」；
 *   3. 点保存 → PUT /api/aes67/input 非 403/401 → **直接问 daemon 回读** latency_ms === 12.5（不只看提示条）；
 *   4. 越界 999 被夹到 50 且**有可见提示**（el-input-number 会先夹再 emit，所以提示来自原始键入值）；
 *      另加「用自适应默认」按钮的显式清空。
 *
 * 真 daemon 是本地一次性栈（临时状态目录）；写的是设置文件，不碰任何设备。
 */
const LATENCY_INPUT = '[data-testid="buffer-latency-input"] input'
const NOTICE = '[data-testid="buffer-latency-notice"]'
const CLEAR = '[data-testid="buffer-latency-clear"]'
const SAVE = '[data-testid="buffer-save"]'

/**
 * 基线配置：设备快照夹具里第二路 8ch 的 map 槽位超出本机 2ch 总线（PUT 会被 daemon 400），
 * 所以每个用例先写一份**合法**的单流基线，保证保存那一步真的能到 2xx。
 */
const BASELINE = {
  schema: 'khaen-aes67-input/v1',
  streams: [
    {
      group: '239.69.67.1',
      port: 5004,
      payload_type: 97,
      channels: 2,
      map: [0, 1],
      name: 'e2e latency baseline',
      mode: 'fixed',
      latency_ms: 10
    }
  ]
}

/** page.request 不经过页面的 ApiClient，所以要自己带 CSRF（daemon 对写请求强校验）。 */
async function csrfFromSession(page: import('@playwright/test').Page): Promise<string> {
  const response = await page.request.get('/api/auth/session')
  expect(response.ok(), 'GET /api/auth/session must be 2xx (storageState 会话有效)').toBeTruthy()
  const body = (await response.json()) as { csrf?: string }
  expect(body.csrf, 'session must expose a csrf token').toBeTruthy()
  return body.csrf as string
}

async function bootstrap(page: import('@playwright/test').Page): Promise<void> {
  const csrf = await csrfFromSession(page)
  const response = await page.request.put('/api/aes67/input', {
    data: { config: BASELINE, apply: false },
    headers: { 'X-KHAEN-CSRF': csrf }
  })
  expect(response.status(), 'baseline PUT must be 2xx: ' + (await response.text()).slice(0, 240)).toBeLessThan(300)
}

async function openBufferSettings(page: import('@playwright/test').Page): Promise<void> {
  await page.goto('/aes67')
  const fold = page.locator('details[data-testid="buffer-settings"]')
  await expect(fold).toBeVisible()
  const isOpen = await fold.evaluate((node) => (node as HTMLDetailsElement).open)
  if (!isOpen) await fold.locator('summary').first().click()
  await expect(page.locator(LATENCY_INPUT).first()).toBeVisible()
}

/** 直接问 daemon：这一路的 latency_ms 真值（绕过页面，避免被 UI 骗）。 */
async function readLatencyFromDaemon(page: import('@playwright/test').Page, index = 0): Promise<number | null> {
  const response = await page.request.get('/api/aes67/input')
  expect(response.ok(), 'GET /api/aes67/input must be 2xx').toBeTruthy()
  const body = (await response.json()) as { config?: { streams?: Array<{ latency_ms?: number | null }> } }
  const stream = body.config?.streams?.[index]
  expect(stream, 'baseline must expose at least one aes67 stream').toBeTruthy()
  return stream?.latency_ms ?? null
}

test('目标延迟：输入 12.5 不清空、保存后真回读 12.5', async ({ page }) => {
  await bootstrap(page)
  await openBufferSettings(page)

  const input = page.locator(LATENCY_INPUT).first()
  expect(await readLatencyFromDaemon(page)).toBe(10)

  // ① 中间态：先清空输入框（旧实现在这一步就把草稿写成 null 了）
  await input.click()
  await input.press('ControlOrMeta+a')
  await input.press('Backspace')
  // ② 逐字输入 12.5，不 blur —— 旧实现此刻输入框已变空
  await input.pressSequentially('12.5', { delay: 80 })
  await expect(input, 'the typed value must survive while still focused').toHaveValue('12.5')

  // ③ 失焦提交（@change）：值留在框里，且草稿真的写了（出现「有未保存改动」）
  await input.blur()
  await expect(input).toHaveValue('12.5')
  await expect(page.locator('.dirty-note').first()).toBeVisible()

  // ④ 保存 → PUT 落地 → 再直接问 daemon 回读
  const putResponse = page.waitForResponse(
    (response) => response.request().method() === 'PUT' && new URL(response.url()).pathname === '/api/aes67/input'
  )
  await page.locator(SAVE).first().click()
  const put = await putResponse
  const putBody = await put.text()
  expect(put.status(), 'PUT /api/aes67/input must be 2xx (not 403/401): ' + putBody.slice(0, 300)).toBeLessThan(300)

  await expect
    .poll(async () => readLatencyFromDaemon(page), { timeout: 20_000, message: 'the daemon must read back 12.5' })
    .toBe(12.5)
  // 保存成功、草稿重置后输入框仍是回读值（不是空、不是旧值）
  await expect(input).toHaveValue('12.5')
})

test('目标延迟：越界 999 夹到 50 并且提示可见（不静默改）', async ({ page }) => {
  await bootstrap(page)
  await openBufferSettings(page)
  const input = page.locator(LATENCY_INPUT).first()
  await input.click()
  await input.press('ControlOrMeta+a')
  await input.pressSequentially('999', { delay: 60 })
  await input.blur()
  await expect(input, 'el-input-number clamps to :max=50').toHaveValue('50')
  await expect(page.locator(NOTICE).first(), 'clamping must be announced, not silent').toBeVisible()
  await expect(page.locator(NOTICE).first()).toContainText('999')
  await expect(page.locator(NOTICE).first()).toContainText('50')
})

test('目标延迟：清除按钮显式清空（不是靠删空输入框）', async ({ page }) => {
  await bootstrap(page)
  await openBufferSettings(page)
  const input = page.locator(LATENCY_INPUT).first()
  await input.click()
  await input.press('ControlOrMeta+a')
  await input.pressSequentially('7.5', { delay: 60 })
  await input.blur()
  await expect(input).toHaveValue('7.5')
  await page.locator(CLEAR).first().click()
  await expect(input).toHaveValue('')
  await expect(page.locator(NOTICE).first()).toBeVisible()
})
