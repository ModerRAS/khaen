/**
 * T407：格式页「应用（立即生效）」失败时，toast 与顶栏「应用全部」都要保留 daemon 原始 code+message。
 *
 * 根因（2026-12-17 实测）：control store 的 prepare/commit 失败不抛异常，只把原因放进
 * controlState.error 并返回 null；FormatView.applyFormatPatch 当时直接 throw 通用文案
 * 「准备失败：后台没有返回草稿。」，于是 onApplyFormat 的 formatDaemonError 只能看到这句
 * 通用 Error——daemon 的 `host_link_unavailable · rt-host control socket ...` 整条丢失；
 * 顶栏「应用全部」更只剩这句通用文案。修复：null 时用 `controlErrorMessage(controlState.error)`。
 *
 * 本地一次性栈没有 rt-host：POST /api/format 真实返回 503 结构化错误，正好走该失败分支。
 */
import { expect, test } from '@playwright/test'
import { gotoPage, shot, writeResult } from '../lib/run'

const BASE_URL = process.env.KHAEN_E2E_BASE_URL ?? 'http://127.0.0.1:' + (process.env.KHAEN_E2E_PORT ?? 8799)

interface ParsedError { code: string | null; message: string | null }

function parsePayload(bodyText: string): ParsedError {
  try {
    const body = JSON.parse(bodyText) as Record<string, unknown>
    const nested = body.error
    if (typeof nested === 'object' && nested !== null) {
      const inner = nested as Record<string, unknown>
      return {
        code: typeof inner.code === 'string' ? inner.code : null,
        message: typeof inner.message === 'string' ? inner.message : null
      }
    }
    return {
      code: typeof body.error === 'string' ? body.error : null,
      message: typeof body.message === 'string' ? body.message : null
    }
  } catch {
    return { code: null, message: null }
  }
}

async function pick96k(page: import('@playwright/test').Page): Promise<void> {
  await gotoPage(page, BASE_URL, '/format')
  const chips = page.locator('.pick .chips button')
  await expect(chips.nth(2), '格式页必须渲染出 96,000 的采样率 chip').toBeVisible()
  await chips.nth(2).click()
  await expect(page.locator('.pending-chip')).toBeVisible()
}

test('[format] 主按钮应用失败：toast 保留 daemon 原始 code+message（T407）', async ({ page }, testInfo) => {
  // T421：三引擎都跑；非 chromium 的证据文件名加引擎后缀，避免并行互相覆盖。
  const engineSuffix = testInfo.project.name === 'chromium' ? '' : '-' + testInfo.project.name
  await pick96k(page)
  const responsePromise = page.waitForResponse(
    (r) => r.request().method() === 'POST' && new URL(r.url()).pathname === '/api/format'
  )
  await page.locator('.actions button.primary').first().click()
  const response = await responsePromise
  const bodyText = await response.text()
  const parsed = parsePayload(bodyText)
  const csrf = response.request().headers()['x-khaen-csrf'] ?? null
  const toast = page.locator('.el-message--error').last()
  await expect(toast, '失败的 toast 必须可见').toBeVisible()
  const toastText = await toast.innerText()
  const notice = page.locator('.control-error').first()
  await expect(notice, '页面控制面错误条必须可见').toBeVisible()
  const noticeText = await notice.innerText()
  await shot(page, 'format-apply-error' + engineSuffix)
  const result = { csrf: csrf !== null, status: response.status(), code: parsed.code, message: parsed.message, toastText, noticeText }
  writeResult('format-apply-error' + engineSuffix, result)
  expect(csrf, 'POST /api/format 必须由页面 ApiClient 带 X-KHAEN-CSRF').not.toBeNull()
  expect(response.status(), '本地无 rt-host，POST /api/format 应为 503').toBe(503)
  expect(parsed.code).toBe('host_link_unavailable')
  expect(parsed.message ?? '').toContain('rt-host control socket')
  expect(toastText, 'toast 不得只显示通用「准备失败」而吞掉 daemon code').toContain(parsed.code + ' · ')
  expect(toastText).toContain('rt-host control socket')
  expect(toastText, 'toast 不应再是修复前的通用文案').not.toContain('returned no draft')
  expect(toastText).not.toContain('没有返回草稿')
  expect(noticeText).toContain(parsed.code ?? '')
  expect(noticeText).toContain('rt-host control socket')
})

test('[format] 顶栏「应用全部」失败：面板保留 daemon 原始 code+message（T407）', async ({ page }, testInfo) => {
  const engineSuffix = testInfo.project.name === 'chromium' ? '' : '-' + testInfo.project.name
  await pick96k(page)
  await page.locator('.pending-chip').click()
  const panel = page.locator('.pending-panel')
  await expect(panel).toBeVisible()
  const responsePromise = page.waitForResponse(
    (r) => r.request().method() === 'POST' && new URL(r.url()).pathname === '/api/format'
  )
  await panel.locator('.pending-actions button.primary').first().click()
  const response = await responsePromise
  const bodyText = await response.text()
  const parsed = parsePayload(bodyText)
  const csrf = response.request().headers()['x-khaen-csrf'] ?? null
  const err = panel.locator('.pending-error')
  await expect(err, '顶栏面板必须显示失败原因').toBeVisible()
  const panelText = await err.innerText()
  await shot(page, 'format-pending-apply-error' + engineSuffix)
  const result = { csrf: csrf !== null, status: response.status(), code: parsed.code, message: parsed.message, panelText }
  writeResult('format-pending-apply-error' + engineSuffix, result)
  expect(csrf, '顶栏应用全部也必须经页面 ApiClient 带 X-KHAEN-CSRF').not.toBeNull()
  expect(response.status()).toBe(503)
  expect(parsed.code).toBe('host_link_unavailable')
  expect(panelText, '顶栏失败面板必须保留 daemon 原始 code+message').toContain('host_link_unavailable · ')
  expect(panelText).toContain('rt-host control socket')
  expect(panelText).not.toContain('returned no draft')
  expect(panelText).not.toContain('没有返回草稿')
})
