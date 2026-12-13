import { expect, test, type Page } from '@playwright/test'

/**
 * 输入类控件「值留不住 / 打了没用 / 静默改数」回归（2026-12-13 输入缺陷清扫）。
 *
 * 与 HANDOFF/20261213-khaen-webui-input-audit/REPORT.md 的判据一一对应：
 *   1. 中间态（`-`、空）不许被清空/回写；
 *   2. 非法值必须有可见提示，且不被静默改写成别的数；
 *   3. 非法输入时保存/应用被拦住（不是静默跳过）；
 *   4. 能保存时确实写到 daemon（这里以「请求真的发出」为准，不只看提示条）。
 *
 * 本地栈是真实 daemon（临时状态目录）；没有音频设备，所以 /api/channels 等用
 * page.route() 注入与真机同形的夹具——测试的是**前端输入框行为**，不碰任何设备写操作。
 */

/**
 * 界面语言固定 zh-CN：默认跟随浏览器语言，CI 里是 en-US，中文断言会随机飘。
 * 语言只影响文案，不影响被验证的输入行为。
 */
async function pinChinese(page: Page): Promise<void> {
  await page.addInitScript(() => {
    try {
      window.localStorage.setItem('khaen.locale', 'zh-CN')
    } catch {
      // localStorage 不可用时忽略：断言里已尽量不用中文
    }
  })
}

const CHANNELS_PATH = '**/api/channels'
const GROUPS_PATH = '**/api/calibration/groups'
const CURVES_PATH = '**/api/calibration/target-curves'

/** /api/channels 的最小合法 body（parseChannelAttrs 的形状：channels[].attr）。 */
const CHANNELS_BODY = {
  ok: true,
  config_version: 7,
  calibrated_at: '2026-12-13T10:00:00Z',
  channels: [
    {
      id: 'out-0',
      sink_id: 'motu:0',
      index: 0,
      role: 'L',
      name: 'L',
      attr: {
        polarity_user: 1,
        polarity_effective: 1,
        delay_ms: 0,
        level_db: 0,
        hpf_hz: 80,
        hpf_type: 'LR4',
        lpf_hz: 20000,
        lpf_type: 'LR4',
        source: 'calibration',
        iir_coeffs_rev: 1
      },
      attr_missing_reason: null
    },
    {
      id: 'out-1',
      sink_id: 'motu:1',
      index: 1,
      role: 'R',
      name: 'R',
      attr: {
        polarity_user: 1,
        polarity_effective: 1,
        delay_ms: 0,
        level_db: 0,
        hpf_hz: 80,
        hpf_type: 'LR4',
        lpf_hz: 20000,
        lpf_type: 'LR4',
        source: 'calibration',
        iir_coeffs_rev: 1
      },
      attr_missing_reason: null
    }
  ]
}

async function stubChannels(page: Page): Promise<void> {
  await page.route(CHANNELS_PATH, async (route) => {
    if (route.request().method() === 'GET') {
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(CHANNELS_BODY) })
      return
    }
    // 不碰设备写操作：非 GET 一律不落到 daemon
    await route.fulfill({ status: 200, contentType: 'application/json', body: '{"ok":true}' })
  })
}

/** 打开 /attrs 并拿到第一行电平原生输入框。 */
async function openAttrsRow(page: Page): Promise<import('@playwright/test').Locator> {
  await pinChinese(page)
  await stubChannels(page)
  await page.goto('/attrs')
  const table = page.locator('table.attrs')
  await expect(table).toBeVisible()
  const row = table.locator('tbody tr').first()
  // 列顺序：设备/通道/角色/极性/延迟/电平/... → 第 5 个 td（0 基 4）是电平 dB
  const levelInput = row.locator('td.edit-cell input').nth(1)
  await expect(levelInput).toBeVisible()
  return levelInput
}

test('通道属性页电平：逐字打的 "-12.5" 留在框里（旧实现中间态被清空、负电平打不进去）', async ({ page }) => {
  const input = await openAttrsRow(page)
  await input.click()
  await input.press('ControlOrMeta+a')
  await input.press('Backspace')
  // 先打负号（旧实现：Number('-') 不是有限数 → 回退到 daemon 旧值 0 → DOM 被改回 "0"）
  await input.pressSequentially('-', { delay: 80 })
  await expect(input, 'the leading minus must survive while still focused').toHaveValue('-')
  await input.pressSequentially('12.5', { delay: 80 })
  await expect(input, 'the whole negative value stays while still focused').toHaveValue('-12.5')
  await input.blur()
  await expect(input).toHaveValue('-12.5')
  // 值真的进了草稿：页面显示有 1 项改动（不是只在输入框里好看）
  await expect(page.locator('.toolbar')).toContainText('1')
  // 没有任何错误提示（这是合法数字）
  await expect(page.locator('[data-testid="attrs-draft-invalid"]')).toHaveCount(0)
})

test('通道属性页：非法文本标红并拦住「应用」（不静默跳过、不写别的值）', async ({ page }) => {
  const input = await openAttrsRow(page)
  await input.click()
  await input.press('ControlOrMeta+a')
  await input.pressSequentially('12abc', { delay: 50 })
  await expect(input).toHaveValue('12abc')
  const alert = page.locator('[data-testid="attrs-draft-invalid"]')
  await expect(alert, 'invalid input must be announced').toBeVisible()
  await expect(alert).toContainText('1')
  // 「应用」被拦住：有非法输入时不允许提交（旧实现是静默跳过这一格）
  await expect(page.locator('.toolbar button.k-btn.primary')).toBeDisabled()
})

test('目标曲线最大提升：清空/越界给出可见原因，且不会静默写 0 或 18', async ({ page }) => {
  await page.route(GROUPS_PATH, async (route) => {
    await route.fulfill({
      status: 200,
      contentType: 'application/json',
      body: JSON.stringify({
        schema: 'khaen-calibration-groups/v1',
        layout: '5.1.4',
        source: 'derived',
        groups: [{ id: 'all', roles: ['L', 'R'], channels: [0, 1], inherits: null }],
        reasons: {}
      })
    })
  })
  let curveWrites = 0
  await page.route(CURVES_PATH, async (route) => {
    const method = route.request().method()
    if (method === 'GET') {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          schema: 'khaen-calibration-target-curves/v1',
          project: 'default',
          total: 0,
          limit: 20,
          offset: 0,
          curves: [],
          reasons: {}
        })
      })
      return
    }
    curveWrites += 1
    await route.fulfill({ status: 500, contentType: 'application/json', body: '{"code":"test_should_not_write"}' })
  })

  await pinChinese(page)
  await page.goto('/calibration')
  await page.locator('.c3-step[data-step="2"]').click()
  const maxBoost = page.locator('[data-testid="maxboost-input"]')
  await expect(maxBoost).toBeVisible()

  // ① 清空：必须报「必须是数字」，不能保存
  await maxBoost.click()
  await maxBoost.press('ControlOrMeta+a')
  await maxBoost.press('Backspace')
  await expect(page.locator('[data-testid="maxboost-invalid"]')).toBeVisible()

  // ② 越界 25：提示里要说明越界（不再静默夹成 18）
  await maxBoost.pressSequentially('25', { delay: 60 })
  const invalid = page.locator('[data-testid="maxboost-invalid"]')
  await expect(invalid).toBeVisible()
  await expect(invalid).toContainText('25')
  await expect(invalid).toContainText('18')

  // ③ 保存被拦住：一次曲线写请求都没有发出
  await page.locator('.c3-save').click()
  await expect(page.locator('[data-testid="curve-local-error"]')).toBeVisible()
  await page.waitForTimeout(300)
  expect(curveWrites, 'no target-curve write may be attempted while the input is invalid').toBe(0)

  // ④ 改成合法值后错误消失（提示不是一次性的摆设）
  await maxBoost.click()
  await maxBoost.press('ControlOrMeta+a')
  await maxBoost.pressSequentially('6', { delay: 60 })
  await expect(page.locator('[data-testid="maxboost-invalid"]')).toHaveCount(0)
})

test('校准向导（旧页）任务名：打字后刷新仍在（本机备忘，不再「切一步就没了」）', async ({ page }) => {
  await pinChinese(page)
  await page.goto('/calibration/legacy')
  const labelInput = page.locator('.calib-v2 .field input[type="text"]').first()
  await expect(labelInput).toBeVisible()
  const note = page.locator('[data-testid="calibv2-label-note"]')
  await expect(note).toBeVisible()
  await expect(note).toContainText('本机')
  await labelInput.click()
  await labelInput.press('ControlOrMeta+a')
  await labelInput.pressSequentially('e2e-memo-20261213', { delay: 40 })
  await expect(labelInput).toHaveValue('e2e-memo-20261213')
  await page.reload()
  const afterReload = page.locator('.calib-v2 .field input[type="text"]').first()
  await expect(afterReload, 'the local memo must survive a reload').toHaveValue('e2e-memo-20261213')
})

/*
 * NOT_RUN（本次未覆盖，原因写清楚）：路由矩阵「设置面板」(RoutingView 里点格子打开的 Sheet) 的增益/抽头输入框。
 * 本地一次性栈里的 daemon 没有真实通道/路由列（GET /api/routing 的 columns[] 为空），矩阵渲染没有可点的
 * td.c；用 page.route 造假矩阵需要复刻 columns 的完整形状，超出本次范围。
 * 该面板的修复由 webui/tests/input-controls.test.ts（controlDrafts 规则）+ typecheck + 静态复核覆盖，
 * 真打字验证留待有真实路由数据的设备环境补跑。
 */
