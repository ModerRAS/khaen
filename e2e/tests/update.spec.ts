/**
 * 一键更新（T48）写路径 E2E：真实前端 + 假更新后端（page.route 拦截 /api/update/*）。
 *
 * 判据：
 * 1. 点「一键更新」真的发出 POST /api/update/apply（带 X-KHAEN-CSRF），响应非 403 且为 202；
 * 2. 进度条/步骤文字只显示后端给的值：后端停在 20% 时，两个轮询周期后仍是 20%（无假进度）；
 * 3. 后端把任务推进到 succeeded 后，页面出现「已更新到 0.3.0 + 刷新页面」提示。
 *
 * 为什么用假后端：真更新会 systemctl restart，本地栈没有设备/端口/权限；本用例只验前端写路径与
 * 渲染纪律。只跑 chromium（与其它写路径用例一致，避免三引擎重复）。
 */
import { expect, test } from '@playwright/test'

const COMMIT = '0123456789abcdef0123456789abcdef01234567'

function buildStatus(job: unknown, overrides: Record<string, unknown> = {}) {
  const now = '2026-12-13T10:00:00Z'
  return {
    ok: true,
    schema: 'khaen-update/v1',
    enabled: true,
    disabled_reason: null,
    current: { version: '0.2.19', commit: COMMIT, crate_version: '0.2.19', release_version: '0.2.19' },
    latest: {
      version: '0.3.0',
      notes: 'e2e release notes',
      published_at: now,
      size: 4194304,
      sha256: 'a'.repeat(64),
      asset_name: 'khaen-0.3.0-linux-x86_64.tar.gz',
      asset_url: 'https://example.test/khaen-0.3.0-linux-x86_64.tar.gz',
      sha256_url: 'https://example.test/khaen-0.3.0-linux-x86_64.tar.gz.sha256',
      source: 'https://example.test/releases',
      fetched_at: now
    },
    update_available: true,
    checked_at: now,
    job,
    rollback: { available: true, version: '0.2.9', path: '/opt/khaen/releases/0.2.9', script: '/opt/khaen/current/deploy/rollback.sh', reason: null },
    capability: { available: true, reason: null },
    source: 'https://example.test/releases',
    deploy_root: '/opt/khaen',
    updates_dir: '/var/lib/khaen/updates',
    auto_rollback: true,
    install_timeout_ms: 180000,
    reasons: {},
    ...overrides
  }
}

function buildJob(overrides: Record<string, unknown> = {}) {
  return {
    id: 'upd-e2e-1',
    kind: 'update',
    step: 'downloading',
    step_label: 'downloading (1048576 of 4194304 bytes)',
    progress: 0.2,
    started_at: '2026-12-13T10:00:00Z',
    ended_at: null,
    from_version: '0.2.19',
    target_version: '0.3.0',
    error: null,
    rollback: null,
    handoff_at: null,
    log_path: null,
    archive_path: null,
    ...overrides
  }
}

test('one-click update: 202 -> backend progress -> succeeded prompt (no fake progress)', async ({ page }, testInfo) => {
  test.skip(testInfo.project.name !== 'chromium', 'write-path e2e runs on chromium only')

  // 假后端状态机：idle -> (apply) downloading 20% 持续 4 次轮询 -> succeeded。
  let downloadingPolls = 0
  let phase: 'idle' | 'downloading' | 'succeeded' = 'idle'
  let applyRequests = 0
  let statusRequests = 0
  let applyStatus = 0
  const pageErrors: string[] = []
  page.on('pageerror', (error) => pageErrors.push(String(error)))

  const idle = buildStatus(null)
  const downloading = buildStatus(buildJob())
  const succeeded = buildStatus(
    buildJob({ step: 'succeeded', step_label: 'update succeeded: the daemon is running 0.3.0', progress: 1, ended_at: '2026-12-13T10:01:00Z' })
  )

  await page.route('**/api/update/status', async (route) => {
    statusRequests += 1
    if (phase === 'idle') {
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(idle) })
      return
    }
    if (phase === 'downloading') {
      downloadingPolls += 1
      if (downloadingPolls <= 4) {
        await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(downloading) })
        return
      }
      phase = 'succeeded'
    }
    await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(succeeded) })
  })

  await page.route('**/api/update/apply', async (route) => {
    applyRequests += 1
    // 模拟 daemon 的 CSRF 守卫：写请求没带 X-KHAEN-CSRF 一律 403（前端必须真的带上）。
    const csrf = route.request().headers()['x-khaen-csrf'] ?? ''
    if (csrf.length === 0) {
      applyStatus = 403
      await route.fulfill({
        status: 403,
        contentType: 'application/json',
        body: JSON.stringify({ error: { code: 'forbidden', message: 'missing X-KHAEN-CSRF', details: {} } })
      })
      return
    }
    applyStatus = 202
    phase = 'downloading'
    await route.fulfill({
      status: 202,
      contentType: 'application/json',
      body: JSON.stringify(buildStatus(buildJob({ progress: 0.05, step_label: 'downloading (0 of 4194304 bytes)' })))
    })
  })

  await page.goto('/system')
  const card = page.getByTestId('update-card')
  await expect(card).toBeVisible()
  await expect(page.getByTestId('update-current')).toContainText('0.2.19')
  await expect(page.getByTestId('update-latest')).toContainText('0.3.0')
  const applyButton = page.getByTestId('update-apply')
  await expect(applyButton).toBeEnabled()
  expect(await page.getByTestId('update-check').isEnabled()).toBe(true)
  expect(await page.getByTestId('update-rollback').isEnabled()).toBe(true)

  const responsePromise = page.waitForResponse((response) => response.url().includes('/api/update/apply'))
  await applyButton.click()
  // T402：一键更新现在先弹二次确认（ConfirmDialog，.k-confirm）；确认前不得发出写请求。
  const applyConfirm = page.locator('.k-confirm[role="alertdialog"]')
  await expect(applyConfirm).toBeVisible({ timeout: 5000 })
  expect(applyRequests).toBe(0)
  await page.locator('.k-confirm__btn--ok').click()
  const response = await responsePromise
  expect(response.status()).toBe(202)
  expect(response.status()).not.toBe(403)
  expect(applyRequests).toBe(1)
  expect(applyStatus).toBe(202)

  // 步骤/进度来自后端：20% + 后端 step_label 原样显示。
  const progress = page.getByTestId('update-progress')
  await expect(progress).toHaveAttribute('aria-valuenow', '20')
  await expect(page.getByTestId('update-progress-text')).toContainText('20%')
  await expect(page.getByTestId('update-step-label')).toContainText('1048576 of 4194304 bytes')
  await expect(page.getByTestId('update-job-step')).toBeVisible()
  await expect(page.getByTestId('update-action-error')).toHaveCount(0)

  // 后端连续两次给同一个 20%：两个轮询周期后仍是 20%（前端不自己涨进度）。
  const beforeWaiting = statusRequests
  await page.waitForTimeout(3300)
  expect(statusRequests).toBeGreaterThanOrEqual(beforeWaiting + 2)
  await expect(progress).toHaveAttribute('aria-valuenow', '20')
  await expect(page.getByTestId('update-progress-text')).toContainText('20%')

  // 后端推进到 succeeded -> 成功提示 + 刷新按钮（刷新前先给提示）。
  await expect(page.getByTestId('update-success')).toBeVisible({ timeout: 20000 })
  await expect(page.getByTestId('update-reload')).toBeVisible()
  await expect(page.getByTestId('update-progress')).toHaveAttribute('aria-valuenow', '100')
  expect(pageErrors, pageErrors.join(' | ')).toEqual([])
})
