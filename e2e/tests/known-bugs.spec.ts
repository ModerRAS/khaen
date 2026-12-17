/**
 * 用户报的四个已知 bug 的定点复现（矩阵之外的取证）。
 *
 * 说明：路由矩阵那条（bug 1）在 routing-pin.spec.ts 里做满 13 个视口，这里不重复。
 * 本文件覆盖：
 *   bug 2 /devices  —— 用户没选预设，却高亮了预设，且与 daemon 真实角色不一致
 *   bug 3 /aes67    —— 用户报"整页白屏 + 一条 toast"：抓 pageerror 完整堆栈
 *   bug 4 /volume   —— 没有总音量、页面写满开发术语：抓真实 DOM 文本
 */
import { expect, test, type TestInfo } from '@playwright/test'
import { collectConsole, gotoPage, newContext, shot, writeResult } from '../lib/run'

const BASE_URL = process.env.KHAEN_E2E_BASE_URL ?? 'http://127.0.0.1:' + (process.env.KHAEN_E2E_PORT ?? 8799)

/** T422：三引擎都跑；非 chromium 的截图/JSON 加引擎后缀，避免并行互相覆盖（chromium 文件名不变）。 */
function engineSuffix(testInfo: TestInfo): string {
  return testInfo.project.name === 'chromium' ? '' : '-' + testInfo.project.name
}

/** 只在两档代表性视口跑：手机（用户实际设备档）+ 桌面。 */
const VIEWPORTS = [
  { id: '360x880', width: 360, height: 880, dpr: 3.5, touch: true, label: '手机竖（用户机档）' },
  { id: '1440x960', width: 1440, height: 960, dpr: 2, touch: false, label: '桌面 3:2' }
]

for (const vp of VIEWPORTS) {
  test(`[bug2-devices] ${vp.id} 预设高亮 vs daemon 真实角色`, async ({ browser }, testInfo) => {
    const context = await newContext(browser, vp.width, vp.height, vp.dpr, vp.touch)
    const page = await context.newPage()
    const consoleCollector = collectConsole(page)
    try {
      await gotoPage(page, BASE_URL, '/devices')
      await page.waitForTimeout(1200)

      const data = await page.evaluate(() => {
        const presetRow = document.querySelector('.k-row.preset')
        const chips = Array.from(document.querySelectorAll('.k-row.preset button.k-chip'))
        const onChips = chips.filter((c) => c.classList.contains('on')).map((c) => (c.textContent ?? '').trim())
        const rows = Array.from(document.querySelectorAll('td.role-cell')).map((cell) => {
          const select = cell.querySelector('select')
          const readbackEl = cell.querySelector('.readback')
          const selectedOption = select instanceof HTMLSelectElement ? select.selectedOptions[0] : null
          return {
            ariaLabel: select?.getAttribute('aria-label') ?? null,
            selectValue: select instanceof HTMLSelectElement ? select.value : null,
            selectLabel: selectedOption?.textContent?.trim() ?? null,
            readbackText: (readbackEl?.textContent ?? '').trim()
          }
        })
        return {
          presetLabelText: (presetRow?.querySelector('.k-small.k-dim')?.textContent ?? '').trim(),
          chips: chips.map((c) => ({ id: (c.textContent ?? '').trim(), on: c.classList.contains('on') })),
          onChips,
          rows,
          pageTitle: (document.querySelector('.k-pagehead h1')?.textContent ?? '').trim(),
          hasNativeSelectForPreset: presetRow?.querySelector('select') !== null
        }
      })

      // 回读里的角色中文名（"后台：左环绕" → "左环绕"）。
      // 2026-12-13 T357 把界面文案里的 daemon 换成了「后台服务/后台」，前缀不再是固定词，
      // 所以这里剥掉「任意短前缀 + 冒号」，不再写死 daemon：否则文案一改测试就假红。
      const mismatches = data.rows.filter((row) => {
        const readback = row.readbackText.replace(/^[^:：]{1,12}[:：]\s*/, '').trim()
        if (readback.length === 0 || row.selectLabel === null) return false
        return readback !== row.selectLabel
      })

      const failures: Array<{ kind: string; detail: string }> = []
      if (data.onChips.length > 0) {
        failures.push({
          kind: 'preset-auto-selected',
          detail:
            '用户没有点击任何预设，但有 ' + data.onChips.length + ' 个预设 chip 处于选中态：' +
            JSON.stringify(data.onChips) + '（全部 chip：' + JSON.stringify(data.chips.map((c) => c.id)) + '）'
        })
      }
      if (mismatches.length > 0) {
        failures.push({
          kind: 'preset-vs-daemon-mismatch',
          detail:
            mismatches.length + '/' + data.rows.length + ' 行的「下拉选中角色」与「daemon 真实回读」不一致，前 4 行：' +
            JSON.stringify(mismatches.slice(0, 4).map((m) => ({ select: m.selectLabel, daemon: m.readbackText })))
        })
      }

      const shotName = 'bug2-devices-' + vp.id + engineSuffix(testInfo)
      await shot(page, shotName)
      writeResult(shotName, { viewport: vp, data, mismatches, failures, screenshot: shotName + '.png' })
      expect(failures, vp.id + '\n' + failures.map((f) => ' - [' + f.kind + '] ' + f.detail).join('\n')).toEqual([])
    } finally {
      await context.close()
    }
  })

  test(`[bug4-volume] ${vp.id} 总音量缺失 + 开发术语`, async ({ browser }, testInfo) => {
    const context = await newContext(browser, vp.width, vp.height, vp.dpr, vp.touch)
    const page = await context.newPage()
    const consoleCollector = collectConsole(page)
    try {
      await gotoPage(page, BASE_URL, '/volume')
      await page.waitForTimeout(1200)

      const data = await page.evaluate(() => {
        const text = (document.body.innerText ?? '').replace(/\s+/g, ' ')
        // 用户点名的开发术语 / 内部实现词
        const developerTerms = ['不可读', 'master volume', '逐 lane', 'lane', 'surface=', 'prepare', 'commit', '回读', '草稿', '/api/']
        return {
          pageTitle: (document.querySelector('.k-pagehead h1')?.textContent ?? '').trim(),
          rangeCount: document.querySelectorAll('input[type=range]').length,
          hasMasterControl: /主音量|总音量|master/i.test(text),
          levelValueText: (document.querySelector('.level-value')?.textContent ?? '').trim(),
          deviationText: (document.querySelector('.deviation')?.textContent ?? '').trim(),
          cardTitle: (document.querySelector('.volume-v2 .k-card h3')?.textContent ?? '').trim(),
          foundTerms: developerTerms.filter((term) => text.includes(term)),
          ter2mSamples: developerTerms
            .filter((term) => text.includes(term))
            .map((term) => {
              const index = text.indexOf(term)
              return text.slice(Math.max(0, index - 40), Math.min(text.length, index + 60))
            })
            .slice(0, 6),
          bodyTextLength: text.length
        }
      })

      const shotName = 'bug4-volume-' + vp.id + engineSuffix(testInfo)
      await shot(page, shotName)
      // 这一条**不判 FAIL**：用户的意思是"记录实际 DOM 文本作为待改清单"，
      // 是否是缺陷由 lead/用户裁决（去掉总音量的说法可能是产品决策）。
      writeResult(shotName, { viewport: vp, data, screenshot: shotName + '.png' })
      // 标题文案取当前 shipped i18n（volumeV2.title）。它改过（"音量与静音" → "音量"），
      // 这里断言精确值：用户可见标题被改应当是一次有意识的行为，不该静默漂移。
      expect(data.pageTitle, '音量页标题').toBe('音量')
      expect(consoleCollector.pageErrors, 'pageerror').toEqual([])
    } finally {
      await context.close()
    }
  })

  test(`[bug3-aes67] ${vp.id} 白屏取证 + 两个夹具变体`, async ({ browser }, testInfo) => {
    const context = await newContext(browser, vp.width, vp.height, vp.dpr, vp.touch)
    const page = await context.newPage()
    const consoleCollector = collectConsole(page)
    const results: Array<Record<string, unknown>> = []
    try {
      // --- 变体 0：正常数据（本地栈真实响应） ---
      const variants: Array<{ id: string; mutate: (() => Promise<void>) | null }> = [
        { id: 'baseline', mutate: null },
        {
          id: 'adjustments-null',
          mutate: async () => {
            await page.route('**/api/aes67/input', async (route) => {
              const response = await route.fetch()
              const body = (await response.json()) as Record<string, unknown>
              body.adjustments = null
              await route.fulfill({ response, json: body })
            })
          }
        },
        {
          id: 'no-input-buffers',
          mutate: async () => {
            await page.route('**/api/aes67/input-buffers', async (route) => {
              // T49：按 khaen-aes67-input-buffers/v1 的真实退化形状造（页面只显示中文短句，
              // 后端原文进「诊断」折叠；旧的 {ok,available,buffers} 形状会让解析器报 schema 错误）。
              await route.fulfill({
                status: 200,
                contentType: 'application/json',
                body: JSON.stringify({
                  schema: 'khaen-aes67-input-buffers/v1',
                  available: false,
                  source: null,
                  path: '',
                  status_at: null,
                  status_age_ms: null,
                  stale_after_ms: 30000,
                  input_mode: null,
                  reason: 'the rt-host status file does not report input_buffers',
                  streams_reason: null,
                  streams: [],
                  reasons: {}
                })
              })
            })
          }
        },
        {
          id: 'status-500',
          mutate: async () => {
            await page.route('**/api/status', async (route) => {
              await route.fulfill({ status: 500, contentType: 'application/json', body: JSON.stringify({ error: { code: 'internal_error', message: 'boom', details: {} } }) })
            })
          }
        }
      ]

      for (const variant of variants) {
        await page.unrouteAll({ behavior: 'ignoreErrors' })
        if (variant.mutate) await variant.mutate()
        consoleCollector.pageErrors.length = 0
        consoleCollector.consoleErrors.length = 0
        await gotoPage(page, BASE_URL, '/aes67')
        await page.waitForTimeout(1500)

        const state = await page.evaluate(() => ({
          title: (document.querySelector('.k-pagehead h1')?.textContent ?? '').trim(),
          appShellPresent: document.querySelector('.app-shell') !== null,
          innerTextLength: (document.body.innerText ?? '').trim().length,
          shapes: document.querySelectorAll('.aes67-v2').length,
          visibleText: (document.body.innerText ?? '').replace(/\s+/g, ' ').slice(0, 220)
        }))

        const shotName = 'bug3-aes67-' + variant.id + '-' + vp.id + engineSuffix(testInfo)
        await shot(page, shotName)
        results.push({
          variant: variant.id,
          ...state,
          pageErrors: [...consoleCollector.pageErrors],
          consoleErrors: [...consoleCollector.consoleErrors],
          screenshot: shotName + '.png'
        })
      }

      writeResult('bug3-aes67-' + vp.id + engineSuffix(testInfo), { viewport: vp, results })
      // 白屏判据：既没有 app-shell 也没有正文文本
      const whiteScreens = results.filter((r) => !(r.appShellPresent as boolean) || (r.innerTextLength as number) <= 50)
      expect(whiteScreens, '出现白屏的组合：' + JSON.stringify(whiteScreens.map((r) => r.variant))).toEqual([])
    } finally {
      await context.close()
    }
  })
}
