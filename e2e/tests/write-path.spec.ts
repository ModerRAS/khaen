/**
 * Phase 4：写路径 E2E（真实浏览器 + 页面自身的 API client + 真实 CSRF）。
 *
 * 为什么要有这一层：0.2.13 的「/volume 写请求漏带 CSRF → 403」之所以漏出去，
 * 就是因为 E2E 只读不写。只读用例永远碰不到 ApiClient 的写分支，也就永远测不到 CSRF。
 *
 * 判据设计（关键：CI 栈里没有 rt-host，很多写接口本来就会 409/503 —— 这是**正常**的）：
 *   1. **绝不允许 403 forbidden / 401 unauthorized** —— 这正是缺 CSRF / 未认证的表现；
 *   2. 非 2xx 时，响应体必须是 daemon 的**结构化错误**（有 code + message），
 *      且调用方拿到的就是原始 code（不是"未知错误"）；
 *   3. 2xx 时**必须回读一致**（写完用真实 daemon 回读一次，字段值相同）；
 *   4. 每条都记录：页面 → 控件 → 方法+路径 → 状态码 → code/message → 回读结果。
 *
 * 实现纪律：
 *   - **写请求必须由页面自己的 client 发出**（点真实控件），测试里绝不新建 ApiClient，
 *     否则 CSRF 头就不会由被测代码添加，等于没测；
 *   - 回读用 `page.request`（走同一 Cookie 罐、但**绕过 page.route**），拿到的是 daemon 真实状态，
 *     不会被"为了让控件可点而做的读接口 mock"污染；
 *   - 控件若被门控禁用，记为 `disabled`（附原因）而不是静默跳过；
 *   - 控件找不到 → **FAIL**（说明接线断了）。
 */
import { expect, test, type Page } from '@playwright/test'
import { collectConsole, gotoPage, newContext, shot, writeResult } from '../lib/run'

/**
 * T367：路由预设现在**总是**先弹确认框（有草稿说会丢几项，没草稿说会立刻写入并生效）。
 * E2E 要像用户一样把确认框点掉，否则「没发出写请求」会被判成写路径没接线。
 * 返回是否真的弹出了确认框（没弹 = 契约变了，调用方应当报错）。
 */
async function acceptPresetConfirm(page: Page): Promise<boolean> {
  const confirmButton = page.locator('.el-message-box__btns button.el-button--primary').first()
  try {
    await confirmButton.waitFor({ state: 'visible', timeout: 3000 })
  } catch {
    return false
  }
  await confirmButton.click({ timeout: 3000 })
  return true
}


const BASE_URL = process.env.KHAEN_E2E_BASE_URL ?? 'http://127.0.0.1:' + (process.env.KHAEN_E2E_PORT ?? 8799)
/** 非 chromium 的引擎在证据名后加后缀，避免三引擎共用证据目录时互相覆盖（T423）。 */
function engineSuffix(projectName: string): string {
  return projectName === 'chromium' ? '' : '-' + projectName
}
const WRITE_METHODS = new Set(['POST', 'PUT', 'PATCH', 'DELETE'])

interface RawMutation {
  method: string
  path: string
  status: number
  bodyText: string
}

interface WriteRecord {
  page: string
  control: string
  method: string
  path: string
  status: number
  code: string | null
  message: string | null
  structured: boolean
  readback: { attempted: boolean; consistent: boolean | null; detail: string }
  bodySnippet: string
}

/** 挂一个只收集「写方法 + /api/*」的响应监听器。 */
function watchWrites(page: import('@playwright/test').Page): RawMutation[] {
  const records: RawMutation[] = []
  page.on('response', (response) => {
    const request = response.request()
    if (!WRITE_METHODS.has(request.method())) return
    let pathname = ''
    try {
      pathname = new URL(response.url()).pathname
    } catch {
      return
    }
    if (!pathname.startsWith('/api/')) return
    const entry: RawMutation = { method: request.method(), path: pathname, status: response.status(), bodyText: '' }
    records.push(entry)
    void response
      .text()
      .then((text) => {
        entry.bodyText = text
      })
      .catch(() => {
        entry.bodyText = ''
      })
  })
  return records
}

/** daemon 错误体的两种形状：{error:{code,message}} 或 {ok:false,error:"code",message}。 */
function parseDaemonError(bodyText: string): { code: string | null; message: string | null; structured: boolean } {
  if (bodyText.trim().length === 0) return { code: null, message: null, structured: false }
  let parsed: unknown
  try {
    parsed = JSON.parse(bodyText)
  } catch {
    return { code: null, message: null, structured: false }
  }
  if (typeof parsed !== 'object' || parsed === null) return { code: null, message: null, structured: false }
  const record = parsed as Record<string, unknown>
  const nested = record.error
  if (typeof nested === 'object' && nested !== null && !Array.isArray(nested)) {
    const inner = nested as Record<string, unknown>
    const code = typeof inner.code === 'string' ? inner.code : null
    const message = typeof inner.message === 'string' ? inner.message : null
    return { code, message, structured: code !== null && message !== null }
  }
  const code = typeof record.error === 'string' ? record.error : null
  const message = typeof record.message === 'string' ? record.message : null
  return { code, message, structured: code !== null && message !== null }
}

/** 等待写请求把响应体读回来（response.text() 是异步的）。 */
async function settle(page: import('@playwright/test').Page, ms = 900): Promise<void> {
  await page.waitForTimeout(ms)
}

/** 真实 daemon 回读（绕过 page.route，避免被读接口 mock 污染）。 */
async function readBack(
  page: import('@playwright/test').Page,
  path: string,
  expected: Array<{ key: string; value: unknown }>
): Promise<{ attempted: boolean; consistent: boolean | null; detail: string }> {
  try {
    const response = await page.request.get(BASE_URL + path)
    const text = await response.text()
    if (!response.ok()) return { attempted: true, consistent: null, detail: 'HTTP ' + response.status() }
    const body = JSON.parse(text) as Record<string, unknown>
    const mismatches: string[] = []
    for (const item of expected) {
      const actual = body[item.key]
      if (JSON.stringify(actual) !== JSON.stringify(item.value)) {
        mismatches.push(item.key + ': 期望 ' + JSON.stringify(item.value) + ' 实得 ' + JSON.stringify(actual))
      }
    }
    return { attempted: true, consistent: mismatches.length === 0, detail: mismatches.length === 0 ? 'ok' : mismatches.join('; ') }
  } catch (error) {
    return { attempted: true, consistent: null, detail: '回读异常: ' + String(error).slice(0, 160) }
  }
}

interface CaseSpec {
  id: string
  page: string
  control: string
  /** 让控件可达所需的读接口 mock（只影响读，写路径永远是真的）。 */
  prepare?: (page: import('@playwright/test').Page) => Promise<void>
  run: (page: import('@playwright/test').Page) => Promise<void>
  /** 2xx 时的回读：路径 + 期望字段。 */
  readback?: { path: string; expected: Array<{ key: string; value: unknown }> }
  /** true = 这个 case 必须有至少一条写请求（接线必须存在）。 */
  required: boolean
}

/**
 * /volume 的门控：本地栈没有 rt-host，GET /api/volume 返回 available:false，
 * 于是滑块/开关/应用按钮全被禁用——**写路径根本走不到**。
 * 这里只 mock **读**接口让控件可达；PUT 仍然打到真实 daemon、由页面自己的 client 发出，
 * CSRF 头也照旧由被测代码添加。这是本地无引擎时唯一能覆盖 /volume 写路径的办法。
 */
async function mockVolumeAvailable(page: import('@playwright/test').Page): Promise<void> {
  await page.route('**/api/volume', async (route) => {
    if (route.request().method() !== 'GET') {
      await route.continue()
      return
    }
    await route.fulfill({
      status: 200,
      contentType: 'application/json',
      body: JSON.stringify({
        ok: true,
        available: true,
        db: -6,
        muted: false,
        persisted_db: -6,
        applied_block: null,
        reason: null,
        reasons: {}
      })
    })
  })
}

const CASES: CaseSpec[] = [
  {
    id: 'volume-db',
    page: '/volume',
    control: '输出电平滑块 + 应用按钮（PUT /api/volume {db}）',
    prepare: mockVolumeAvailable,
    required: true,
    run: async (page) => {
      const slider = page.locator('input[type=range]').first()
      await slider.fill('-12')
      const apply = page.locator('.app-content button', { hasText: '应用' }).first()
      await apply.click({ timeout: 5000 })
    },
    readback: { path: '/api/volume', expected: [{ key: 'db', value: -12 }] }
  },
  {
    id: 'volume-mute',
    page: '/volume',
    control: '静音开关（PUT /api/volume {muted}）',
    prepare: mockVolumeAvailable,
    required: true,
    run: async (page) => {
      await page.locator('.app-content .el-switch').first().click({ timeout: 5000 })
    }
  },
  {
    id: 'aes67-input-save',
    page: '/aes67',
    control: '「保存缓冲设置」按钮',
    required: true,
    run: async (page) => {
      // T49：缓冲设置进了折叠面板，且只有改动后才出现「保存缓冲设置」按钮。
      const fold = page.locator('details[data-testid="buffer-settings"]')
      if ((await fold.count()) === 0) throw new Error('CONTROL_DISABLED: 页面没有「缓冲设置」折叠面板')
      await fold.locator('summary').first().click({ timeout: 5000 })
      const rows = fold.locator('[data-testid="buffer-setting-row"]')
      const rowCount = await rows.count()
      if (rowCount === 0) throw new Error('CONTROL_DISABLED: 缓冲设置里没有可编辑的流')
      // 第一路是 fixed（设置文件里显式写的），第二路没写 mode ⇒ 默认 adaptive；点第二路的「固定」制造草稿。
      const target = rows.nth(Math.min(1, rowCount - 1))
      const fixed = target.locator('.el-radio-button', { hasText: '固定' }).first()
      if ((await fixed.count()) === 0) throw new Error('CONTROL_DISABLED: 缓冲设置里没有模式选择')
      await fixed.click({ timeout: 5000 })
      const button = fold.locator('button', { hasText: '保存缓冲设置' }).first()
      await button.waitFor({ state: 'visible', timeout: 5000 })
      await button.click({ timeout: 5000 })
    }
  },
  {
    id: 'routing-preset',
    page: '/routing',
    control: '「中置并入 L/R（−3 dB）」预设按钮（POST /api/routing:preset）',
    required: true,
    run: async (page) => {
      const button = page.locator('.app-content button', { hasText: '中置并入' }).first()
      await button.click({ timeout: 5000 })
      // T367：预设总是先确认（这也是判据的一部分：不能一点就改整机路由）
      const confirmed = await acceptPresetConfirm(page)
      if (!confirmed) throw new Error('CONTROL_DISABLED: 点预设没有弹出确认框（T367 契约变了）')
    }
  },
  {
    id: 'routing-apply',
    page: '/routing',
    control: '「应用」矩阵草稿（PUT /api/routing）',
    required: true,
    run: async (page) => {
      // 本地栈有 model.json 夹具（4 格/10 输入/22 输出），但预设写接口在无 rt-host 时失败、
      // 不会留下草稿。要验证「改一格 → 应用」按钮真的接线，必须像用户一样改草稿：
      // 悬停第一行第 3 格滚轮 -0.5 dB → 出现变更清单 → 点工具条「应用」。
      await page.waitForSelector('.k-mx-wrap td.c', { timeout: 12_000 })
      const cell = page.locator('.k-mx-wrap td.c').nth(2)
      await cell.scrollIntoViewIfNeeded()
      await cell.hover()
      await page.mouse.wheel(0, 120)
      const change = page.locator('.change-list tbody tr').first()
      // 桌面端变更清单默认折叠（tr 在 DOM 里但 hidden），attached 即可证明草稿已产生。
      await change.waitFor({ state: 'attached', timeout: 5000 })
      const apply = page.locator('.toolbar button.primary').first()
      if ((await apply.count()) === 0) throw new Error('CONTROL_DISABLED: 路由页没有「应用」按钮')
      if (await apply.isDisabled()) throw new Error('CONTROL_DISABLED: 改出草稿后「应用」仍被禁用')
      await apply.click({ timeout: 5000 })
      // 本地无 rt-host：daemon 一定回 503 device_offline（结构化）。桌面端错误以 ElMessage 提示，
      // 必须带原始 code+message，不能只显示 message 或「未知错误」（B5：code 被吞）。
      // 成功路径（写后回读）由真设备巡检/其它用例覆盖。
      const toast = page.locator('.el-message--error').first()
      await toast.waitFor({ state: 'visible', timeout: 8000 })
      const text = await toast.innerText()
      if (!text.includes('device_offline')) {
        throw new Error('APPLY_ERROR_LOST_CODE: 应用失败提示没有 daemon code（应为 device_offline）：' + text.slice(0, 240))
      }
    }
  },
  {
    id: 'attrs-channel',
    page: '/attrs',
    control: '通道属性编辑 + 应用（PUT /api/channels/{id}，批量串行）',
    required: false,
    run: async (page) => {
      // 先制造一处草稿：把第一个可编辑数字输入改掉
      // 2026-12-13 输入审计后 attr 输入改为 type="text" + inputmode="decimal"（负数可输入），
      // 旧选择器 input[type=number] 已失效，导致此用例一直被误记为「无输入框被禁用」。
      const input = page.locator('.app-content input.edit-input').first()
      if ((await input.count()) === 0) throw new Error('CONTROL_DISABLED: 通道属性页没有可编辑数字输入')
      if (await input.isDisabled()) throw new Error('CONTROL_DISABLED: 通道属性输入被禁用')
      const current = await input.inputValue()
      const next = String(Number(current) + 1)
      await input.fill(next)
      await input.blur()
      const apply = page.locator('.app-content button.k-btn.primary', { hasText: '应用' }).first()
      if ((await apply.count()) === 0) throw new Error('CONTROL_DISABLED: 通道属性页没有「应用」按钮')
      if (await apply.isDisabled()) throw new Error('CONTROL_DISABLED: 通道属性「应用」被禁用（草稿未生效）')
      await apply.click({ timeout: 5000 })
      // 本地无 rt-host：PUT /api/channels/{id} 返回 503 device_offline；页面必须显示 daemon 原文。
      const alert = page.locator('.app-content [role="alert"]').first()
      await alert.waitFor({ state: 'visible', timeout: 8000 })
      const text = await alert.innerText()
      if (!text.includes('device_offline')) {
        throw new Error('APPLY_ERROR_LOST_CODE: 通道属性失败提示没有 daemon code（应为 device_offline）：' + text.slice(0, 240))
      }
    }
  },
  {
    id: 'devices-apply',
    page: '/devices',
    control: '预设 chip + 应用（PUT /api/audio-profile）',
    required: false,
    run: async (page) => {
      const chip = page.locator('.app-content .k-chip', { hasText: '5.1' }).first()
      await chip.click({ timeout: 5000 })
      const apply = page.locator('.app-content button', { hasText: '应用' }).first()
      if ((await apply.count()) === 0) throw new Error('CONTROL_DISABLED: 设备页没有可见的「应用」按钮')
      if (await apply.isDisabled()) throw new Error('CONTROL_DISABLED: 设备页「应用」按钮被禁用')
      await apply.click({ timeout: 5000 })
    }
  },
  {
    id: 'calibration-target-curve',
    page: '/calibration',
    control: '第 2 步目标曲线保存（POST /api/calibration/target-curves）',
    required: true,
    run: async (page) => {
      const step2 = page.locator('.c3-step[data-step="2"]')
      if ((await step2.count()) === 0) throw new Error('CONTROL_DISABLED: 新校准页没有步骤 2 按钮')
      await step2.click({ timeout: 5000 })
      const save = page.locator('.c3-save')
      await save.waitFor({ state: 'visible', timeout: 8000 })
      // 组来自 GET /groups，异步到达后才能保存；等它可用（不 mock，写请求打到真实 daemon）。
      for (let attempt = 0; attempt < 40; attempt += 1) {
        if (!(await save.isDisabled())) break
        await page.waitForTimeout(250)
      }
      if (await save.isDisabled()) throw new Error('CONTROL_DISABLED: 保存按钮被禁用（组不可用或画板为空）')
      await save.click({ timeout: 5000 })
    },
    // 写后真实回读：曲线列表 total 必须 >= 1（本次 stack 是全新状态目录）。
    readback: { path: '/api/calibration/target-curves', expected: [{ key: 'total', value: 1 }] }
  },
  {
    id: 'calibration-measure',
    page: '/calibration',
    control: '第 1 步开始测量（POST /api/calibration/jobs single_point_measure，默认闭环：audible:true + target_spl_db:80）',
    required: true,
    run: async (page) => {
      const audible = page.locator('.c3-audible')
      if ((await audible.count()) === 0) throw new Error('CONTROL_DISABLED: 新校准页没有出声授权勾选项')
      await audible.check({ timeout: 5000 })
      // T380：第 1 步默认闭环（目标 80 dB SPL），闭环按通道逐个配平 —— 没有「通道」按钮就该禁用
      // （那是新默认的正确行为，不是接线断了）。通道从后台 /groups 派生结果取，不写死通道号。
      const groupsResponse = await page.request.get(BASE_URL + '/api/calibration/groups')
      if (!groupsResponse.ok()) {
        throw new Error('CONTROL_DISABLED: GET /api/calibration/groups HTTP ' + groupsResponse.status())
      }
      const groupsBody = (await groupsResponse.json()) as { groups?: Array<{ channels?: number[] }> }
      const measured = new Set<number>()
      for (const group of groupsBody.groups ?? []) for (const channel of group.channels ?? []) measured.add(channel)
      const channels = [...measured].sort((left, right) => left - right)
      if (channels.length === 0) {
        throw new Error('CONTROL_DISABLED: 后台 /groups 没有派生通道，默认闭环无处可配平')
      }
      await page.locator('.c3-channels').fill(channels.join(','))
      const start = page.locator('.c3-start')
      await start.waitFor({ state: 'visible', timeout: 8000 })
      for (let attempt = 0; attempt < 40; attempt += 1) {
        if (!(await start.isDisabled())) break
        await page.waitForTimeout(250)
      }
      if (await start.isDisabled()) throw new Error('CONTROL_DISABLED: 填好通道与出声授权后开始测量按钮仍被禁用')
      await start.click({ timeout: 5000 })
    },
    // 写后真实回读：job 列表 total 必须 >= 1（创建回执被 daemon 接受并落盘）。
    readback: { path: '/api/calibration/jobs', expected: [{ key: 'total', value: 1 }] }
  },
  {
    id: 'calibration-solve',
    page: '/calibration',
    control: '第 3 步求解（POST /api/calibration/jobs {kind:calibration_solve, inputs.group_curves}）',
    required: true,
    run: async (page) => {
      // 先读真实曲线列表（读接口；写请求仍由页面自己的 client 发出）。
      const response = await page.request.get(BASE_URL + '/api/calibration/target-curves')
      if (!response.ok()) throw new Error('CONTROL_DISABLED: GET /api/calibration/target-curves HTTP ' + response.status())
      const body = (await response.json()) as { curves?: Array<{ id: string; group: string; superseded_by: string | null }> }
      const current = (body.curves ?? []).filter((curve) => curve.superseded_by === null)
      if (current.length === 0) {
        throw new Error('CONTROL_DISABLED: 还没有目标曲线（第 2 步目标曲线写路径用例必须先保存一条）')
      }
      const target = current[0] as { id: string; group: string; superseded_by: string | null }
      const step3 = page.locator('.c3-step[data-step="3"]')
      if ((await step3.count()) === 0) throw new Error('CONTROL_DISABLED: 新校准页没有步骤 3 按钮')
      await step3.click({ timeout: 5000 })
      await page.locator('[data-testid="solve-panel"]').waitFor({ state: 'visible', timeout: 8000 })
      const groupSelect = page.locator('.c3-solve-group')
      const groupIds = await groupSelect
        .locator('option')
        .evaluateAll((nodes) => nodes.map((node) => (node as HTMLOptionElement).value))
      if (groupIds.includes(target.group)) await groupSelect.selectOption(target.group)
      await page.locator('.c3-solve-curve').selectOption(target.id)
      const solveButton = page.locator('.c3-solve')
      for (let attempt = 0; attempt < 40; attempt += 1) {
        if (!(await solveButton.isDisabled())) break
        await page.waitForTimeout(250)
      }
      if (await solveButton.isDisabled()) {
        throw new Error('CONTROL_DISABLED: 选好组/曲线后求解按钮仍被禁用')
      }
      await solveButton.click({ timeout: 5000 })
      // 真后端：必须出现 job 或 daemon 原文（求解失败也要原样显示，不许静默）。
      await page.locator('.c3-solve-job, .c3-solve-error').first().waitFor({ state: 'visible', timeout: 20000 })
    }
  }
]

test('[write-path] 写接口全覆盖：无 403/401 + 结构化错误 + 2xx 回读一致', async ({ browser }, testInfo) => {
  const suffix = engineSuffix(testInfo.project.name)
  const context = await newContext(browser, 1440, 960, 1)
  const page = await context.newPage()
  const rows: WriteRecord[] = []
  const failures: string[] = []
  const skipped: Array<{ page: string; control: string; reason: string }> = []

  try {
    for (const spec of CASES) {
      // Firefox 在 Playwright 下 matchMedia('(pointer: coarse)')=true；路由矩阵的滚轮改格会被
      // 应用自身触屏守卫忽略（T422 同因）。只跳过这一格，其余写路径照跑；路由写由 Firefox
      // 的 routing-mobile-edit 用例覆盖。
      if (testInfo.project.name === 'firefox' && spec.id === 'routing-apply') {
        skipped.push({ page: spec.page, control: spec.control, reason: 'Firefox 在 Playwright 下 pointer:coarse：滚轮改格被触屏守卫忽略（路由写路径由 routing-mobile-edit 的 Firefox 用例覆盖）' })
        rows.push({ page: spec.page, control: spec.control, method: '-', path: '-', status: 0, code: null, message: null, structured: false, readback: { attempted: false, consistent: null, detail: 'Firefox 触屏守卫跳过滚轮建草稿' }, bodySnippet: 'SKIPPED_FIREFOX_POINTER_COARSE' })
        continue
      }
      const mutations = watchWrites(page)
      await page.unrouteAll({ behavior: 'ignoreErrors' }).catch(() => undefined)
      if (spec.prepare) await spec.prepare(page)
      await gotoPage(page, BASE_URL, spec.page)
      // 页面挂载期自己也可能发写请求（例如自动保存），这些同样要检查
      await settle(page, 600)

      let actionError: string | null = null
      try {
        await spec.run(page)
      } catch (error) {
        actionError = error instanceof Error ? error.message : String(error)
      }
      await settle(page, 1200)
      await shot(page, 'writepath-' + spec.id + suffix)

      const relevant = mutations.filter((entry) => entry.method !== 'GET')
      if (actionError !== null) {
        if (actionError.startsWith('CONTROL_DISABLED:')) {
          // 控件存在但被门控禁用：如实记录，不判失败（但必须出现在报告里）
          skipped.push({ page: spec.page, control: spec.control, reason: actionError.replace('CONTROL_DISABLED: ', '') })
          rows.push({
            page: spec.page, control: spec.control, method: '-', path: '-', status: 0,
            code: null, message: null, structured: false,
            readback: { attempted: false, consistent: null, detail: '控件被禁用，未发出写请求' },
            bodySnippet: actionError
          })
          if (relevant.length === 0 && spec.required) {
            failures.push(spec.id + ': 必需控件被禁用且没有发出任何写请求 —— ' + actionError)
          }
          await page.unrouteAll({ behavior: 'ignoreErrors' }).catch(() => undefined)
          continue
        }
        failures.push(spec.id + ': 控件操作失败（选择器/接线问题）—— ' + actionError)
      }

      if (relevant.length === 0) {
        if (spec.required && actionError === null) {
          failures.push(spec.id + ': 点了控件但**没有发出任何写请求**（写路径没接线）')
        } else if (actionError === null) {
          skipped.push({ page: spec.page, control: spec.control, reason: '点击后未产生写请求（可能只改本地草稿）' })
        }
        rows.push({
          page: spec.page, control: spec.control, method: '-', path: '-', status: 0,
          code: null, message: null, structured: false,
          readback: { attempted: false, consistent: null, detail: '未发出写请求' }, bodySnippet: ''
        })
        await page.unrouteAll({ behavior: 'ignoreErrors' }).catch(() => undefined)
        continue
      }

      for (const mutation of relevant) {
        const parsed = parseDaemonError(mutation.bodyText)
        let readback: WriteRecord['readback'] = { attempted: false, consistent: null, detail: '非 2xx，不需要回读' }
        // daemon 的「接受但未落盘」降级：响应体自报 persisted:false + persist_reason，
        // 此时回读本来就该是旧值 —— 这是如实降级，不是回读不一致。
        const writeBody = (() => {
          try {
            return JSON.parse(mutation.bodyText) as Record<string, unknown>
          } catch {
            return null
          }
        })()
        const acceptedNotPersisted = writeBody !== null && writeBody.persisted === false
        if (mutation.status >= 200 && mutation.status < 300 && acceptedNotPersisted) {
          const reason = typeof writeBody.persist_reason === 'string' ? writeBody.persist_reason : '(无 persist_reason)'
          readback = { attempted: false, consistent: null, detail: 'daemon 自报 persisted:false → 未落盘，原因：' + reason }
        } else if (mutation.status >= 200 && mutation.status < 300 && spec.readback) {
          readback = await readBack(page, spec.readback.path, spec.readback.expected)
        } else if (mutation.status >= 200 && mutation.status < 300) {
          readback = { attempted: false, consistent: null, detail: '该接口未定义回读期望' }
        }
        rows.push({
          page: spec.page,
          control: spec.control,
          method: mutation.method,
          path: mutation.path,
          status: mutation.status,
          code: parsed.code,
          message: parsed.message,
          structured: parsed.structured,
          readback,
          bodySnippet: mutation.bodyText.replace(/\s+/g, ' ').slice(0, 220)
        })

        // 判据 1：绝不 403 / 401
        if (mutation.status === 403 || mutation.status === 401) {
          failures.push(
            spec.id + ' → ' + mutation.method + ' ' + mutation.path + ' 返回 ' + mutation.status + ' ' + (parsed.code ?? '?') +
            '（' + (parsed.message ?? '') + '）—— 这正是缺 CSRF / 未认证的表现'
          )
        }
        // 判据 2：非 2xx 必须是结构化错误
        if (mutation.status >= 400 && !parsed.structured) {
          failures.push(spec.id + ' → ' + mutation.method + ' ' + mutation.path + ' 返回 ' + mutation.status + ' 但响应体不是结构化错误（缺 code/message）：' + mutation.bodyText.slice(0, 160))
        }
        // 判据 3：2xx 必须回读一致
        if (mutation.status >= 200 && mutation.status < 300 && readback.consistent === false) {
          failures.push(spec.id + ' → ' + mutation.method + ' ' + mutation.path + ' 2xx 但回读不一致：' + readback.detail)
        }
      }
      await page.unrouteAll({ behavior: 'ignoreErrors' }).catch(() => undefined)
    }

    writeResult('write-path' + suffix, { rows, failures, skipped })
    expect(skipped, '被禁用的控件（必须出现在报告里，不算通过）').toBeDefined()
    expect(failures, failures.join('\n')).toEqual([])
  } finally {
    await context.close()
  }
})

/**
 * 顶栏「未应用的改动 → 应用全部」是跨页批量提交的主入口；失败原因以前只取 Error.message，
 * 把 ApiError 的 code/details 吞掉（T406）。这里用真实 daemon 造一个 routing 草稿，
 * 从顶栏面板应用（不是页面工具条），确认：① 请求仍由页面 client 带 CSRF 发出；
 * ② 失败面板显示 daemon 原始 `device_offline · 人话`，不是只剩人话或「未知错误」。
 */
test('[write-path] 顶栏「应用全部」失败保留 daemon code+message（T406）', async ({ browser }, testInfo) => {
  test.skip(testInfo.project.name === 'firefox', 'Firefox 在 Playwright 下 pointer:coarse：滚轮建路由草稿被触屏守卫忽略；T406 在 chromium/webkit 跑，路由写路径另有 routing-mobile-edit Firefox 用例')
  const suffix = engineSuffix(testInfo.project.name)
  const context = await newContext(browser, 1440, 960, 1)
  const page = await context.newPage()
  const writes = watchWrites(page)
  try {
    await gotoPage(page, BASE_URL, '/routing')
    await page.waitForSelector('.k-mx-wrap td.c', { timeout: 12_000 })
    const cell = page.locator('.k-mx-wrap td.c').nth(2)
    await cell.scrollIntoViewIfNeeded()
    await cell.hover()
    await page.mouse.wheel(0, 120)
    await page.locator('.change-list tbody tr').first().waitFor({ state: 'attached', timeout: 5000 })
    await page.locator('.pending-chip').click({ timeout: 5000 })
    const panel = page.locator('.pending-panel')
    await panel.waitFor({ state: 'visible', timeout: 5000 })
    const requestPromise = page.waitForRequest((request) => {
      if (request.method() !== 'PUT') return false
      try { return new URL(request.url()).pathname === '/api/routing' } catch { return false }
    })
    await panel.locator('.pending-actions button.primary').first().click({ timeout: 5000 })
    const request = await requestPromise
    const csrf = request.headers()['x-khaen-csrf'] ?? null
    const error = panel.locator('.pending-error')
    await error.waitFor({ state: 'visible', timeout: 10_000 })
    const text = await error.innerText()
    await settle(page, 400)
    await shot(page, 'writepath-pending-apply-all' + suffix)
    const put = writes.find((entry) => entry.method === 'PUT' && entry.path === '/api/routing')
    const result = { csrf: csrf !== null, status: put?.status ?? null, text, body: put?.bodyText ?? '' }
    writeResult('write-path-pending-apply-all' + suffix, result)
    expect(csrf, '顶栏应用全部也必须经页面 ApiClient 带 X-KHAEN-CSRF').not.toBeNull()
    expect(put?.status, '本地无 rt-host，PUT /api/routing 应为 503').toBe(503)
    expect(text, '顶栏失败面板必须保留 daemon 原始 code + message').toContain('device_offline · ')
    expect(text).toContain('rt-host')
  } finally {
    await context.close()
  }
})

/**
 * 设备与映射页的预设也走顶栏「未应用的改动 → 应用全部」。它的 applyPreset() 以前失败时只 toast
 * 详细原因、返回 false，pending 层再 throw 一句通用「应用失败：草稿未生效」；于是顶栏失败面板
 * 把链路的步骤 + code · message 吞掉（T408，和 T406/T407 同一类缺陷）。这里从顶栏发起，
 * 让链路停在 POST /api/plan/inspect 的 503，断言面板保留 daemon 原始 code。
 */
test('[write-path] 设备预设经顶栏「应用全部」失败保留 daemon code+message（T408）', async ({ browser }, testInfo) => {
  const suffix = engineSuffix(testInfo.project.name)
  const context = await newContext(browser, 1440, 960, 1)
  const page = await context.newPage()
  const writes = watchWrites(page)
  try {
    await gotoPage(page, BASE_URL, '/devices')
    // 前面的 devices-apply 用例已经应用过 5.1；这里选不同的预设，保证在整套顺序运行时
    // 也一定产生「未应用的改动」层（单独跑时 7.1.4 同样不同于初始 profile）。
    const chip = page.locator('.app-content .k-chip', { hasText: '7.1.4' }).first()
    await chip.waitFor({ state: 'visible', timeout: 12_000 })
    await chip.click({ timeout: 5000 })
    await page.locator('.pending-chip').click({ timeout: 5000 })
    const panel = page.locator('.pending-panel')
    await panel.waitFor({ state: 'visible', timeout: 5000 })
    const requestPromise = page.waitForRequest((request) => {
      if (request.method() !== 'POST') return false
      try { return new URL(request.url()).pathname === '/api/plan/inspect' } catch { return false }
    })
    await panel.locator('.pending-actions button.primary').first().click({ timeout: 5000 })
    const request = await requestPromise
    const csrf = request.headers()['x-khaen-csrf'] ?? null
    const error = panel.locator('.pending-error')
    await error.waitFor({ state: 'visible', timeout: 15_000 })
    const text = await error.innerText()
    await settle(page, 400)
    await shot(page, 'writepath-devices-pending-apply-all' + suffix)
    const inspect = writes.find((entry) => entry.method === 'POST' && entry.path === '/api/plan/inspect')
    writeResult('write-path-devices-pending-apply-all' + suffix, { csrf: csrf !== null, status: inspect?.status ?? null, text, body: inspect?.bodyText ?? '' })
    expect(csrf, '设备预设应用全部必须经页面 ApiClient 带 X-KHAEN-CSRF').not.toBeNull()
    expect(inspect?.status, '本地无 rt-host，POST /api/plan/inspect 应为 503').toBe(503)
    expect(text, '顶栏失败面板必须保留步骤 + daemon 原始 code · message').toContain('host_link_unavailable · ')
    expect(text, '不得只剩通用「草稿未生效」').not.toContain('草稿未生效')
  } finally {
    await context.close()
  }
})


/**
 * T410：系统信息加载失败（GET /api/system/info 非 2xx）旧代码只显示 `detail ?? code`，
 * 有 message 时就丢掉 daemon code。这里用假后端返回结构化 503（带 details），真实浏览器里
 * 断言页面「加载失败」行保留 `code · message · details` 三段。
 */
test('[write-path] 系统信息加载失败保留 daemon code/message/details（T410）', async ({ browser }, testInfo) => {
  const suffix = engineSuffix(testInfo.project.name)
  const context = await newContext(browser, 1280, 800, 1)
  const page = await context.newPage()
  const body = JSON.stringify({
    ok: false,
    error: {
      code: 'host_link_unavailable',
      message: 'synthetic system info failure for T410',
      details: { reason: 'e2e-details' }
    }
  })
  try {
    await page.route('**/api/system/info', async (route) => {
      if (route.request().method() !== 'GET') {
        await route.continue()
        return
      }
      await route.fulfill({ status: 503, contentType: 'application/json', body })
    })
    await gotoPage(page, BASE_URL, '/system')
    const failed = page.locator('.sys-v2 p.warn', { hasText: '读取失败' }).first()
    await failed.waitFor({ state: 'visible', timeout: 12_000 })
    const text = await failed.innerText()
    await settle(page, 300)
    await shot(page, 'writepath-system-info-load-failed' + suffix)
    writeResult('write-path-system-info-load-failed' + suffix, { status: 503, body, text })
    expect(text, '读取失败必须带 daemon code').toContain('host_link_unavailable · ')
    expect(text, '读取失败必须保留 daemon message').toContain('synthetic system info failure for T410')
    expect(text, '读取失败必须保留 daemon details').toContain('{"reason":"e2e-details"}')
  } finally {
    await context.close()
  }
})


/**
 * T411：日志加载失败（GET /api/system/logs 非 2xx 且不是 logs_unavailable）。旧日志页只处理
 * unavailable，其它错误落到「没有日志行」= 静默失败；系统页内嵌面板只显示 detail（丢 code）。
 * 这里用假后端返回结构化 500（带 details），真浏览器断言日志页与系统页面板都显示
 * `code · message · details`。
 */
test('[write-path] 日志加载失败保留 daemon code/message/details（T411）', async ({ browser }, testInfo) => {
  const suffix = engineSuffix(testInfo.project.name)
  const context = await newContext(browser, 1440, 960, 1)
  const page = await context.newPage()
  const body = JSON.stringify({
    ok: false,
    error: {
      code: 'internal_error',
      message: 'synthetic logs failure for T411',
      details: { reason: 'e2e-logs-details' }
    }
  })
  try {
    await page.route('**/api/system/logs**', async (route) => {
      if (route.request().method() !== 'GET') {
        await route.continue()
        return
      }
      await route.fulfill({ status: 500, contentType: 'application/json', body })
    })
    await gotoPage(page, BASE_URL, '/system/logs')
    const failed = page.locator('.logs-v2 p.warn[role="alert"]').first()
    await failed.waitFor({ state: 'visible', timeout: 12_000 })
    const text = await failed.innerText()
    await settle(page, 300)
    await shot(page, 'writepath-logs-load-failed' + suffix)
    writeResult('write-path-logs-load-failed' + suffix, { status: 500, body, text })
    expect(text, '日志页加载失败必须带 daemon code').toContain('internal_error · ')
    expect(text, '日志页加载失败必须保留 daemon message').toContain('synthetic logs failure for T411')
    expect(text, '日志页加载失败必须保留 daemon details').toContain('{"reason":"e2e-logs-details"}')
  } finally {
    await context.close()
  }
})

/**
 * 负向用例：**故意不带 CSRF 的写请求必须 403**。
 *
 * 为什么要有：如果哪天 daemon 的鉴权被放松了，或者写路径判据写错了，
 * 这条会立刻变红。它用裸 fetch（不经过 ApiClient），故意不发送 X-KHAEN-CSRF。
 */
test('[write-path] 负向：不带 CSRF 的写请求必须被 daemon 403 拒绝', async ({ browser }, testInfo) => {
  const suffix = engineSuffix(testInfo.project.name)
  const context = await newContext(browser, 1280, 800, 1)
  const page = await context.newPage()
  try {
    await gotoPage(page, BASE_URL, '/')
    const outcome = await page.evaluate(async () => {
      const response = await fetch('/api/mute', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        credentials: 'include',
        body: JSON.stringify({ muted: true })
        // 故意不带 X-KHAEN-CSRF
      })
      return { status: response.status, body: await response.text() }
    })
    writeResult('write-path-csrf-negative' + suffix, outcome)
    expect(outcome.status, '不带 CSRF 的写请求必须被拒绝（否则鉴权被放松了）：' + outcome.body.slice(0, 200)).toBe(403)
    const parsed = parseDaemonError(outcome.body)
    expect(parsed.code, '403 的稳定错误码应为 forbidden').toBe('forbidden')
  } finally {
    await context.close()
  }
})
/* ===========================================================================
 * 校准第 3/4 步（求解 / 应用）：假后端确定性路径
 *
 * 为什么用假后端：本地 E2E 栈没有任何测量工程（projects/<id>/measurement/ 不存在），
 * 真实 calibration_solve 一定在 validate 阶段失败 —— 那能覆盖"失败如实显示"，但覆盖不到
 * "求解成功 -> 摘要 -> 应用成功 -> applied 变真" 这条真功能路径。这里用 page.route 做
 * **只读+写回执**的确定性假后端，断言页面真的发出带 CSRF 的写请求、真的按回执更新 UI；
 * 真实 daemon 的失败原文另由 CASES 里的 calibration-solve 用例覆盖。
 * =========================================================================== */

const SOLVE_CURVE_ID = 'a'.repeat(64)
const SOLVE_PLAN_SHA = '1'.repeat(64)
const SOLVE_PLAN_GRAPH_ID = '0123456789abcdef'
const SOLVE_SOLUTION_SHA = '2'.repeat(64)
const SOLVE_MANIFEST_SHA = '3'.repeat(64)
const SOLVE_TAMPERED_PLAN_SHA = '9'.repeat(64)
const SOLVE_APPLIED_AT = '2026-12-13T01:02:03Z'

interface SolveMutation {
  method: string
  path: string
  bodyText: string
  csrf: string | null
}

interface FakeSolveBackend {
  mutations: SolveMutation[]
}

function fakeGroupsBody(): Record<string, unknown> {
  return {
    ok: true,
    schema: 'khaen-calibration-groups/v1',
    layout: '2.0',
    source: 'audio_profile',
    groups: [{ id: 'all', roles: ['L', 'R'], channels: [0, 1], inherits: null }],
    reasons: {}
  }
}

function fakeCurveSummary(): Record<string, unknown> {
  return {
    id: SOLVE_CURVE_ID,
    sha256: SOLVE_CURVE_ID,
    created_at: '2026-12-13T01:00:00.000Z',
    updated_at: '2026-12-13T01:00:00.000Z',
    superseded_by: null,
    layout: '2.0',
    group: 'all',
    name: 'flat',
    note: null,
    point_count: 17,
    interpolation: 'log_frequency_linear',
    edge_policy: 'hold',
    normalization: 'ref_1k',
    max_boost_db: 6,
    curtains: null,
    coverage: { min_hz: 20, max_hz: 20000, covers_20_20k: true, at_20hz: 0, at_20khz: 0 },
    boost: { computed_db: 0, warning: false },
    points_sha256: 'b'.repeat(64),
    family: 'magnitude_only',
    source: 'user',
    base_id: null
  }
}

function fakeSolveSolutionBody(): Record<string, unknown> {
  return {
    schema: 'khaen-calibration-solution/v1',
    kind: 'calibration_solve',
    project: 'default',
    verdict: { status: 'PREDICTED_ONLY', applied: false, reason: 'predicted only' },
    not_applied: true,
    plan: {
      path: 'plan/plan.bin',
      sha256: SOLVE_PLAN_SHA,
      bytes: 4096,
      graph_id: SOLVE_PLAN_GRAPH_ID,
      sample_rate_hz: 48000,
      block_size: 128,
      channels: 2,
      lanes: 2
    },
    channels: [
      {
        dac: 0,
        name: 'CH0',
        group: 'all',
        curve: SOLVE_CURVE_ID,
        peq: { band_count: 6, bands: [] },
        fit: { band_count: 6, headroom_db: 3.5, headroom_pass: true, modal_residual_after_p: { rms_after_db: 0.8, max_after_db: 1.9 } }
      },
      {
        dac: 1,
        name: 'CH1',
        group: 'all',
        curve: SOLVE_CURVE_ID,
        peq: { band_count: 4, bands: [] },
        fit: { band_count: 4, headroom_db: 4.5, headroom_pass: true, modal_residual_after_p: { rms_after_db: 0.6, max_after_db: 1.4 } }
      }
    ],
    admission: { accepted: true, rejections: [] },
    fit: { peq_fit: 'khaen-peq-fit/v1', target_source: 'user_curve', warnings: ['boost limit near 150 Hz'] }
  }
}

function fakeSolveJobDetail(running: boolean, applied: boolean): Record<string, unknown> {
  const job: Record<string, unknown> = {
    id: 'job-solve-1',
    kind: 'calibration_solve',
    status: running ? 'running' : 'succeeded',
    verdict: null,
    step: running ? 'solve_g' : null,
    created_at: '2026-12-13T01:00:00.000Z',
    started_at: '2026-12-13T01:00:01.000Z',
    finished_at: running ? null : '2026-12-13T01:00:02.000Z',
    progress: running ? 0.4 : 1,
    steps: [
      { name: 'validate', status: 'succeeded', started_at: null, finished_at: null, sha256: null, detail: null },
      {
        name: 'solve_g',
        status: running ? 'running' : 'succeeded',
        started_at: null,
        finished_at: null,
        sha256: running ? null : SOLVE_SOLUTION_SHA,
        detail: null
      },
      { name: 'bundle', status: running ? 'pending' : 'succeeded', started_at: null, finished_at: null, sha256: null, detail: null }
    ],
    artifacts: running
      ? []
      : [
          { name: 'solution.json', sha256: SOLVE_SOLUTION_SHA, bytes: 4096, content_type: 'application/json', downloadable: true },
          { name: 'plan.bin', sha256: SOLVE_PLAN_SHA, bytes: 4096, content_type: 'application/octet-stream', downloadable: true },
          { name: 'report.json', sha256: '4'.repeat(64), bytes: 1024, content_type: 'application/json', downloadable: true }
        ],
    apply_state: applied ? 'applied' : 'not_applied',
    applied_version: applied ? 2 : null,
    applied,
    apply: applied
      ? {
          state: 'applied',
          applied_version: 2,
          previous_version: 1,
          applied_at: SOLVE_APPLIED_AT,
          plan_sha256: SOLVE_PLAN_SHA,
          error: null
        }
      : { state: 'not_applied', applied_version: null, previous_version: null, applied_at: null, plan_sha256: null, error: null },
    inputs: null,
    result: null,
    error: null
  }
  return {
    ok: true,
    schema: 'khaen-calibration-job/v1',
    job,
    inputs_solve: { project: 'default', group_curves: { all: SOLVE_CURVE_ID }, stimulus: null, block_size: null, channels: null },
    solve: running
      ? null
      : {
          project: 'default',
          solution: { name: 'solution.json', artifact: 'projects/<project>/solution/solution.json', sha256: SOLVE_SOLUTION_SHA },
          plan: {
            name: 'plan.bin',
            artifact: 'projects/<project>/plan/plan.bin',
            sha256: SOLVE_PLAN_SHA,
            graph_id: SOLVE_PLAN_GRAPH_ID
          },
          manifest_sha256: SOLVE_MANIFEST_SHA,
          channels: [0, 1],
          admission_accepted: true,
          verdict: 'PREDICTED_ONLY',
          fit_warnings: 1,
          applied,
          note: 'PREDICTED_ONLY is not a measured PASS'
        },
    reasons: {}
  }
}

/**
 * 确定性假后端：组/曲线列表、求解 job 轮询、solution.json 下载、apply 回执。
 * 写请求仍然由页面自己的 ApiClient 发出（CSRF 头由被测代码添加），这里只替换网络回执。
 */
async function mockSolveBackend(
  page: import('@playwright/test').Page,
  mode: 'success' | 'mismatch'
): Promise<FakeSolveBackend> {
  const backend: FakeSolveBackend = { mutations: [] }
  let polls = 0
  let applied = false

  await page.route('**/api/calibration/groups**', async (route) => {
    await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(fakeGroupsBody()) })
  })
  await page.route('**/api/calibration/target-curves**', async (route) => {
    await route.fulfill({
      status: 200,
      contentType: 'application/json',
      body: JSON.stringify({
        ok: true,
        schema: 'khaen-calibration-target-curves/v1',
        project: 'default',
        total: 1,
        limit: 20,
        offset: 0,
        curves: [fakeCurveSummary()],
        reasons: {}
      })
    })
  })
  await page.route('**/api/calibration/jobs**', async (route) => {
    const request = route.request()
    const pathname = new URL(request.url()).pathname
    const method = request.method()
    if (method === 'POST' && pathname === '/api/calibration/jobs') {
      backend.mutations.push({ method, path: pathname, bodyText: request.postData() ?? '', csrf: request.headers()['x-khaen-csrf'] ?? null })
      await route.fulfill({
        status: 202,
        contentType: 'application/json',
        body: JSON.stringify({ ok: true, job_id: 'job-solve-1', state: 'queued', location: '/api/calibration/jobs/job-solve-1' })
      })
      return
    }
    if (method === 'GET' && pathname === '/api/calibration/jobs/job-solve-1') {
      polls += 1
      // 第一次轮询报 running（覆盖真实进度/阶段展示），之后报 succeeded。
      const running = polls <= 1 && !applied
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(fakeSolveJobDetail(running, applied)) })
      return
    }
    if (method === 'GET' && pathname.endsWith('/artifacts/solution.json')) {
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(fakeSolveSolutionBody()) })
      return
    }
    if (method === 'POST' && pathname === '/api/calibration/jobs/job-solve-1/apply') {
      backend.mutations.push({ method, path: pathname, bodyText: request.postData() ?? '', csrf: request.headers()['x-khaen-csrf'] ?? null })
      if (mode === 'mismatch') {
        await route.fulfill({
          status: 409,
          contentType: 'application/json',
          body: JSON.stringify({
            ok: false,
            error: {
              code: 'E_SOLVE_PLAN_MISMATCH',
              message:
                'the plan on disk does not reconcile with solution.json (job job-solve-1): expected sha256 ' +
                SOLVE_PLAN_SHA +
                ', actual ' +
                SOLVE_TAMPERED_PLAN_SHA,
              details: {
                job_id: 'job-solve-1',
                step: 'plan_sha256',
                expected_sha256: SOLVE_PLAN_SHA,
                actual_sha256: SOLVE_TAMPERED_PLAN_SHA,
                expected_bytes: 4096,
                actual_bytes: 4096,
                expected_source: 'solution.json plan.sha256',
                actual_source: 'plan/plan.bin bytes'
              }
            }
          })
        })
        return
      }
      applied = true
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          ok: true,
          applied: true,
          job_id: 'job-solve-1',
          applied_version: 2,
          applied_block: 128,
          graph_id: SOLVE_PLAN_GRAPH_ID,
          sha256: SOLVE_PLAN_SHA,
          snapshot: { version: 1, graph_id: 'fedcba9876543210', sha256: null },
          ack: { synthetic: false, actual: true },
          readback: { version: 2, graph_id: SOLVE_PLAN_GRAPH_ID },
          applied_at: SOLVE_APPLIED_AT,
          reasons: {}
        })
      })
      return
    }
    await route.continue()
  })
  // T401：第 4 步「应用」主按钮现在走合并 apply（POST /api/model/calibration {job}）。
  // 这里按 daemon 契约（docs/API.md §7.6）回执：success 回 mode:"merged" 的完整回执；
  // mismatch 回 409 calibration_fingerprint_mismatch（带 config_fingerprint 详情）。
  await page.route('**/api/model/calibration**', async (route) => {
    const request = route.request()
    const pathname = new URL(request.url()).pathname
    backend.mutations.push({ method: request.method(), path: pathname, bodyText: request.postData() ?? '', csrf: request.headers()['x-khaen-csrf'] ?? null })
    if (mode === 'mismatch') {
      await route.fulfill({
        status: 409,
        contentType: 'application/json',
        body: JSON.stringify({
          ok: false,
          error: {
            code: 'calibration_fingerprint_mismatch',
            message: 'the calibration artifact fingerprint does not match the current model (job job-solve-1)',
            details: {
              config_fingerprint: 'fnv1a64:mock-model',
              job_id: 'job-solve-1',
              project: 'default',
              solution_sha256: SOLVE_PLAN_SHA
            }
          }
        })
      })
      return
    }
    applied = true
    await route.fulfill({
      status: 200,
      contentType: 'application/json',
      body: JSON.stringify({
        ok: true,
        mode: 'merged',
        graph_id: SOLVE_PLAN_GRAPH_ID,
        model_written: true,
        applied: {
          version: 3,
          config_version: 3,
          dac_channels: 8,
          apply_at: SOLVE_APPLIED_AT,
          latency: {},
          calibration: {
            used: true,
            session_id: 'cal-mock-1',
            config_fingerprint: 'fnv1a64:mock-model',
            modal_bands: 2,
            lanes: [
              { index: 0, channel: 'motu:0', bands: 1 },
              { index: 1, channel: 'motu:1', bands: 1 }
            ],
            artifact_install: { sha256: SOLVE_PLAN_SHA, persisted: true }
          },
          modal_eq: { used: true, bands: 2, lanes: [0, 1] },
          artifact: {
            session_id: 'cal-mock-1',
            sample_rate: 48000,
            config_fingerprint: 'fnv1a64:mock-model',
            solution_sha256: SOLVE_PLAN_SHA,
            bands: 2,
            lanes: [0, 1],
            channels_without_bands: [],
            artifact_sha256: SOLVE_PLAN_SHA,
            preview: { used: true }
          }
        },
        model_before: { version: 2, cells: 4, connected_cells: 4 },
        model_routing: { cells: 4, connected_cells: 4, folds_expected: 4, note: 'mock' },
        source: {
          kind: 'solve_job',
          job_id: 'job-solve-1',
          project: 'default',
          solution_path: '',
          solution_sha256: SOLVE_PLAN_SHA,
          runtime_source: 'mock',
          runtime_sample_rate: 48000,
          runtime_lanes: 8
        }
      })
    })
  })
  return backend
}

/** 第 3 步：选曲线 -> 求解 -> 等摘要；返回是否有摘要。 */
async function solveToSummary(
  page: import('@playwright/test').Page,
  failures: string[]
): Promise<boolean> {
  await page.locator('.c3-step[data-step="3"]').click()
  try {
    await page.locator('[data-testid="solve-panel"]').waitFor({ state: 'visible', timeout: 8000 })
    await page.locator('.c3-solve-curve').selectOption(SOLVE_CURVE_ID, { timeout: 5000 })
  } catch (error) {
    failures.push('[solve] 第 3 步控件不可用：' + String(error).slice(0, 160))
    return false
  }
  const solveButton = page.locator('.c3-solve')
  if (await solveButton.isDisabled()) {
    failures.push('[solve] 选好组/曲线后求解按钮仍被禁用')
    return false
  }
  await solveButton.click()
  try {
    await page.locator('.c3-solve-summary').waitFor({ state: 'visible', timeout: 25000 })
  } catch {
    failures.push('[solve] 25s 内没有出现求解摘要（假后端已经返回 succeeded）')
    return false
  }
  const summaryText = await page.locator('.c3-solve-summary').innerText()
  for (const expected of [SOLVE_PLAN_SHA, SOLVE_PLAN_GRAPH_ID, 'PREDICTED_ONLY']) {
    if (!summaryText.includes(expected)) failures.push('[solve] 摘要缺少 ' + expected)
  }
  if (!/4 ?096|4096/.test(summaryText)) failures.push('[solve] 摘要没有显示 plan 字节数 4096')
  const channelRows = await page.locator('.c3-solve-channels tbody tr').count()
  if (channelRows !== 2) failures.push('[solve] 每通道表 ' + channelRows + ' 行（solution.json 有 2 个通道）')
  return true
}

test('[write-path] 校准求解/应用（假后端：真按钮 + 摘要 + 应用回执 + CSRF）', async ({ browser }, testInfo) => {
  const suffix = engineSuffix(testInfo.project.name)
  const context = await newContext(browser, 1440, 960, 1)
  const page = await context.newPage()
  const consoleCollector = collectConsole(page)
  const failures: string[] = []
  const rows: Array<Record<string, unknown>> = []
  try {
    const backend = await mockSolveBackend(page, 'success')
    await gotoPage(page, BASE_URL, '/calibration')
    const solved = await solveToSummary(page, failures)
    if (solved) {
      await shot(page, 'writepath-calibration-solve-summary' + suffix)
      await page.locator('.c3-step[data-step="4"]').click()
      await page.locator('[data-testid="apply-panel"]').waitFor({ state: 'visible', timeout: 8000 })
      const planText = (await page.locator('.c3-apply-plan').innerText()).trim()
      if (!planText.includes(SOLVE_PLAN_SHA)) failures.push('[apply] 「将应用的方案」没有 plan sha256')
      if (!planText.includes(SOLVE_PLAN_GRAPH_ID)) failures.push('[apply] 「将应用的方案」没有 graph_id')
      const applyButton = page.locator('.c3-apply')
      if ((await applyButton.count()) === 0) failures.push('[apply] 没有应用按钮')
      else if (await applyButton.isDisabled()) failures.push('[apply] 有方案时应用按钮仍被禁用')
      else await applyButton.click()
      await page.locator('.c3-apply-receipt, .c3-apply-error').first().waitFor({ state: 'visible', timeout: 20000 })
      const receipt = page.locator('.c3-apply-receipt')
      if ((await receipt.count()) === 0) {
        failures.push('[apply] 成功回执没有显示：' + (await page.locator('.c3-apply-error').innerText()).slice(0, 200))
      } else {
        const receiptText = (await receipt.innerText()).trim()
        if (!receiptText.includes(SOLVE_APPLIED_AT)) failures.push('[apply] 回执没有应用时刻')
        if (!receiptText.includes('3')) failures.push('[apply] 回执没有应用版本（合并回执 applied.version=3）')
        if (!receiptText.includes(SOLVE_PLAN_GRAPH_ID)) failures.push('[apply] 合并回执没有 graph_id')
        if ((await page.locator('[data-testid="calib-merged-route-kept"]').count()) === 0) failures.push('[apply] 合并回执没有「路由已保留」提示')
        if (!(await page.locator('.c3-apply').isDisabled())) failures.push('[apply] 应用成功后按钮未禁用')
        const appliedText = (await page.locator('.c3-apply').innerText()).trim()
        if (!appliedText.includes('已应用')) failures.push('[apply] 应用成功后按钮文案不是「已应用」：' + appliedText)
      }
      rows.push({
        solve: { status: 'succeeded', summaryVisited: true },
        apply: { applied: (await page.locator('.c3-apply-receipt').count()) > 0, disabled: await page.locator('.c3-apply').isDisabled() },
        mutations: backend.mutations
      })
      await shot(page, 'writepath-calibration-apply-receipt' + suffix)
    }

    // 写请求必须带 CSRF（缺 CSRF 就是 403 —— 0.2.13 的漏测点）。
    const solvePost = backend.mutations.find((entry) => entry.method === 'POST' && entry.path === '/api/calibration/jobs')
    if (solvePost === undefined) {
      failures.push('[solve] 页面上没有发出 POST /api/calibration/jobs（写路径没接线）')
    } else {
      if (solvePost.csrf === null || solvePost.csrf.length === 0) failures.push('[solve] 求解 POST 没有带 X-KHAEN-CSRF')
      const body = JSON.parse(solvePost.bodyText || '{}') as {
        kind?: string
        inputs?: { project?: string; group_curves?: Record<string, string> }
      }
      if (body.kind !== 'calibration_solve') failures.push('[solve] 请求 kind 不是 calibration_solve：' + body.kind)
      if (body.inputs?.project !== 'default') failures.push('[solve] 请求没有带 project=default：' + JSON.stringify(body.inputs))
      if (body.inputs?.group_curves?.all !== SOLVE_CURVE_ID) {
        failures.push('[solve] 请求 group_curves 不对：' + JSON.stringify(body.inputs?.group_curves))
      }
    }
    const applyPost = backend.mutations.find((entry) => entry.method === 'POST' && entry.path === '/api/model/calibration')
    if (applyPost === undefined) {
      failures.push('[apply] 页面上没有发出合并 apply POST /api/model/calibration（T401 没接线）')
    } else {
      if (applyPost.csrf === null || applyPost.csrf.length === 0) failures.push('[apply] 应用 POST 没有带 X-KHAEN-CSRF')
      const mergedBody = JSON.parse(applyPost.bodyText || '{}') as Record<string, unknown>
      if (mergedBody.job !== 'job-solve-1') failures.push('[apply] 合并 apply 请求体 job 不对：' + applyPost.bodyText)
      if (Object.keys(mergedBody).length !== 1) failures.push('[apply] 合并 apply 请求体只能有 job 一个字段：' + applyPost.bodyText)
    }

    if (consoleCollector.consoleErrors.length > 0) {
      failures.push('[console] ' + consoleCollector.consoleErrors.slice(0, 3).join(' | ').slice(0, 400))
    }
    if (consoleCollector.pageErrors.length > 0) {
      failures.push('[pageerror] ' + consoleCollector.pageErrors.slice(0, 2).join(' | ').slice(0, 400))
    }

    writeResult('write-path-calibration-solve' + suffix, { failures, rows, mutations: backend.mutations })
    expect(failures, failures.join('\n')).toEqual([])
  } finally {
    await context.close()
  }
})

test('[write-path] 校准合并应用失败：calibration_fingerprint_mismatch 的 code/详情/人话原样显示（T401）', async ({ browser }, testInfo) => {
  const suffix = engineSuffix(testInfo.project.name)
  const context = await newContext(browser, 1440, 960, 1)
  const page = await context.newPage()
  const failures: string[] = []
  try {
    const backend = await mockSolveBackend(page, 'mismatch')
    await gotoPage(page, BASE_URL, '/calibration')
    const solved = await solveToSummary(page, failures)
    if (solved) {
      await page.locator('.c3-step[data-step="4"]').click()
      await page.locator('[data-testid="apply-panel"]').waitFor({ state: 'visible', timeout: 8000 })
      const applyButton = page.locator('.c3-apply')
      await applyButton.click({ timeout: 5000 })
      const error = page.locator('.c3-apply-error')
      await error.waitFor({ state: 'visible', timeout: 20000 })
      const text = await error.innerText()
      for (const expected of ['calibration_fingerprint_mismatch', 'config_fingerprint', 'fnv1a64:mock-model', '当前方案配置和求解时的配置对不上']) {
        if (!text.includes(expected)) failures.push('[apply-error] daemon 原文缺少 ' + expected)
      }
      if ((await page.locator('.c3-apply-receipt').count()) > 0) failures.push('[apply] 对账失败却显示了回执（假成功）')
      if (await applyButton.isDisabled()) failures.push('[apply] 对账失败后应用按钮被禁用（无法重试）')
      const appliedLabel = (await applyButton.innerText()).trim()
      if (appliedLabel.includes('已应用')) failures.push('[apply] 对账失败却显示「已应用」')
      await shot(page, 'writepath-calibration-apply-mismatch' + suffix)
    }
    const applyPost = backend.mutations.find((entry) => entry.method === 'POST' && entry.path === '/api/model/calibration')
    if (applyPost === undefined) failures.push('[apply] 没有发出 apply 写请求')
    writeResult('write-path-calibration-apply-mismatch' + suffix, { failures, mutations: backend.mutations })
    expect(failures, failures.join('\n')).toEqual([])
  } finally {
    await context.close()
  }
})

/**
 * T409：引擎启停成功后才准备模式配置；prepare 失败时旧代码只把 controlState.error.detail
 * （daemon message，没有 code/details）塞进失败行，顶栏「最近一次应用」也一起丢掉 daemon 原文。
 * 本地栈默认关闭引擎控制（KHAEN_ALLOW_ENGINE_CONTROL 未设）→ 本用例只把 system/info 的
 * engine.allowed 与 POST /api/system/engine 回执 stub 成成功（写请求仍由页面自己的 client 发），
 * 后面的 POST /api/surface 仍打到真实 daemon：没有 rt-host 时 daemon 返回结构化 503，
 * 页面必须把 `code · message` 原样写进配置失败行与顶栏「最近一次应用」。
 * 真实 daemon 这个 503 响应体是扁平的 {error,message,ok}（没有 details）；`details` 的保留由
 * controlErrorMessage 单测与 B5f 静态守卫覆盖。
 */
test('[write-path] 切模式配置失败保留 daemon code/message（T409）', async ({ browser }, testInfo) => {
  const suffix = engineSuffix(testInfo.project.name)
  const context = await newContext(browser, 1440, 960, 1)
  const page = await context.newPage()
  const writes = watchWrites(page)
  try {
    await page.route('**/api/system/info', async (route) => {
      if (route.request().method() !== 'GET') {
        await route.continue()
        return
      }
      const response = await route.fetch()
      const body = (await response.json()) as Record<string, unknown>
      body.engine = { allowed: true, reason: null, source: 'e2e-stub' }
      await route.fulfill({ response, json: body })
    })
    await page.route('**/api/system/engine', async (route) => {
      if (route.request().method() !== 'POST') {
        await route.continue()
        return
      }
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ ok: true, action: 'start', unit: 'khaen-rt-host', changed: true, reason: null })
      })
    })
    await gotoPage(page, BASE_URL, '/system')
    const chip = page.locator('.chips button.k-chip', { hasText: 'aes67' }).first()
    await chip.waitFor({ state: 'visible', timeout: 12_000 })
    await chip.click({ timeout: 5000 })
    const confirm = page.locator('.k-confirm__btn--ok').first()
    await confirm.waitFor({ state: 'visible', timeout: 5000 })
    await confirm.click({ timeout: 5000 })
    // 真实 daemon 的 POST /api/surface 失败（本地无 rt-host）后进入「引擎已启停，配置失败」分支。
    const failed = page.locator('.sys-v2 p.step', { hasText: '模式配置提交失败' }).first()
    await failed.waitFor({ state: 'visible', timeout: 15_000 })
    const text = await failed.innerText()
    const notice = page.locator('.apply-notice').first()
    const noticeText = (await notice.count()) > 0 ? await notice.innerText() : ''
    await settle(page, 300)
    await shot(page, 'writepath-system-mode-config-failed' + suffix)
    const surface = writes.find((entry) => entry.method === 'POST' && entry.path === '/api/surface')
    const engine = writes.find((entry) => entry.method === 'POST' && entry.path === '/api/system/engine')
    writeResult('write-path-system-mode-config-failed' + suffix, {
      status: surface?.status ?? null,
      body: surface?.bodyText ?? '',
      text,
      noticeText,
      engineStatus: engine?.status ?? null
    })
    expect(engine?.status, '引擎启停步骤应由页面 client 发出（本用例只把这一步 stub 成成功）').toBe(200)
    expect(surface?.status, '本地无 rt-host，POST /api/surface 应为结构化 503').toBe(503)
    expect(text, '配置失败行必须带 daemon code（不能只剩 message）').toContain('host_link_unavailable · ')
    expect(text, '配置失败行必须保留 daemon 原始 message').toContain('rt-host')
    expect(noticeText, '顶栏「最近一次应用」也要保留同一份失败原因').toContain('host_link_unavailable · ')
  } finally {
    await context.close()
  }
})
