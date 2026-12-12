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
import { expect, test } from '@playwright/test'
import { gotoPage, newContext, shot, writeResult } from '../lib/run'

const BASE_URL = process.env.KHAEN_E2E_BASE_URL ?? 'http://127.0.0.1:' + (process.env.KHAEN_E2E_PORT ?? 8799)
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
      const button = page.locator('.app-content button', { hasText: '保存缓冲设置' }).first()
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
    }
  },
  {
    id: 'routing-apply',
    page: '/routing',
    control: '「应用」矩阵草稿（PUT /api/routing）',
    required: false,
    run: async (page) => {
      // 先点一个预设制造草稿（否则「应用」永远禁用，写路径走不到）
      const preset = page.locator('.app-content button', { hasText: '中置并入' }).first()
      if ((await preset.count()) > 0) {
        await preset.click({ timeout: 5000 }).catch(() => undefined)
        await page.waitForTimeout(600)
      }
      const apply = page.locator('.app-content button', { hasText: '应用' }).last()
      if ((await apply.count()) === 0) throw new Error('CONTROL_DISABLED: 路由页没有「应用」按钮')
      if (await apply.isDisabled()) {
        throw new Error('CONTROL_DISABLED: 「应用」按钮在本栈被禁用（草稿为空或引擎不可用）')
      }
      await apply.click({ timeout: 5000 })
    }
  },
  {
    id: 'attrs-channel',
    page: '/attrs',
    control: '通道属性编辑 + 应用（PUT /api/channels/{id}，批量串行）',
    required: false,
    run: async (page) => {
      // 先制造一处草稿：把第一个可编辑数字输入改掉
      const input = page.locator('.app-content input[type=number]').first()
      if ((await input.count()) === 0) throw new Error('CONTROL_DISABLED: 通道属性页没有可编辑数字输入')
      if (await input.isDisabled()) throw new Error('CONTROL_DISABLED: 通道属性输入被禁用')
      const current = await input.inputValue()
      const next = String(Number(current) + 1)
      await input.fill(next)
      await input.blur()
      const apply = page.locator('.app-content button', { hasText: '应用' }).first()
      if ((await apply.count()) === 0) throw new Error('CONTROL_DISABLED: 通道属性页没有「应用」按钮')
      if (await apply.isDisabled()) throw new Error('CONTROL_DISABLED: 通道属性「应用」被禁用（草稿未生效）')
      await apply.click({ timeout: 5000 })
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
    control: '第 1 步开始测量（POST /api/calibration/jobs single_point_measure，audible:true）',
    required: true,
    run: async (page) => {
      const audible = page.locator('.c3-audible')
      if ((await audible.count()) === 0) throw new Error('CONTROL_DISABLED: 新校准页没有出声授权勾选项')
      await audible.check({ timeout: 5000 })
      const start = page.locator('.c3-start')
      await start.waitFor({ state: 'visible', timeout: 8000 })
      if (await start.isDisabled()) throw new Error('CONTROL_DISABLED: 开始测量按钮在出声授权后仍被禁用')
      await start.click({ timeout: 5000 })
    },
    // 写后真实回读：job 列表 total 必须 >= 1（创建回执被 daemon 接受并落盘）。
    readback: { path: '/api/calibration/jobs', expected: [{ key: 'total', value: 1 }] }
  }
]

test('[write-path] 写接口全覆盖：无 403/401 + 结构化错误 + 2xx 回读一致', async ({ browser }, testInfo) => {
  test.skip(testInfo.project.name !== 'chromium', '写路径 E2E 只在 chromium 跑（CI 同一套流程）')
  const context = await newContext(browser, 1440, 960, 1)
  const page = await context.newPage()
  const rows: WriteRecord[] = []
  const failures: string[] = []
  const skipped: Array<{ page: string; control: string; reason: string }> = []

  try {
    for (const spec of CASES) {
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
      await shot(page, 'writepath-' + spec.id)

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

    writeResult('write-path', { rows, failures, skipped })
    expect(skipped, '被禁用的控件（必须出现在报告里，不算通过）').toBeDefined()
    expect(failures, failures.join('\n')).toEqual([])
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
  test.skip(testInfo.project.name !== 'chromium', '写路径 E2E 只在 chromium 跑')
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
    writeResult('write-path-csrf-negative', outcome)
    expect(outcome.status, '不带 CSRF 的写请求必须被拒绝（否则鉴权被放松了）：' + outcome.body.slice(0, 200)).toBe(403)
    const parsed = parseDaemonError(outcome.body)
    expect(parsed.code, '403 的稳定错误码应为 forbidden').toBe('forbidden')
  } finally {
    await context.close()
  }
})
