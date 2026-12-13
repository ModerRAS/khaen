/**
 * Phase 3：路由矩阵横向滚动专项（用户实际踩到的 bug —— 左侧行标题列跟着往右跑、压住格子）。
 *
 * 实现事实（RoutingView.vue / styles/v2.css）：
 *   - 容器：div.k-mx-wrap（ref="matrixWrap"），@scroll 时把 --pin 设成 scrollLeft（像素）
 *   - 行标题列：.k-mx td.rh —— **本来就是** position: sticky; left: 0（v2.css:450），
 *     即 sticky 对这张表是有效的
 *   - 但 RoutingView.vue:1579-1584 在 max-width:767px / pointer:coarse 下又加了一条
 *     transform: translateX(var(--pin, 0px))，于是被 sticky 钉住的列**又被平移了 scrollLeft**
 *
 * 判据（精确到数值，不靠"看起来对不对"）：
 *   把行标题左边缘换算成「相对滚动容器左边缘的偏移 rel」。
 *   - 正确（sticky 生效）  ：rel 恒等于 ~0，与 scrollLeft 无关
 *   - 本 bug（双重位移）   ：rel ≈ scrollLeft，即跟着滚动一起往右跑
 *   同时检查格子中心是否被行标题命中（elementFromPoint），这是用户看到的"压住格子"。
 *
 * 注意：只统计**窄的**行标题单元格（<=280px）。
 *   tr.child 里的 td.rh 带 colspan，宽度跟整张表一样（1600+px），量它不是"行标题列"。
 */
import { expect, test } from '@playwright/test'
import fs from 'node:fs'
import path from 'node:path'
import { auditRegions } from '../lib/checks'
import { E2E_ROOT } from '../lib/stack'
import { collectConsole, gotoPage, newContext, shot, writeResult } from '../lib/run'
import { PHASE2_VIEWPORT_IDS, VIEWPORTS } from '../lib/viewports'

const BASE_URL = process.env.KHAEN_E2E_BASE_URL ?? 'http://127.0.0.1:' + (process.env.KHAEN_E2E_PORT ?? 8799)
const PHASE2_ENGINES = ['webkit', 'firefox']

/**
 * 路由矩阵夹具：本地 daemon 在 Windows 上没有 rt-host 控制通道，/api/routing 返回空表，
 * 页面只渲染空态，复现不了行标题错位。这里用设备 model.json 只读快照派生的同形 payload
 * 顶替 GET /api/routing（10 条内容流 / 22 个 DAC / 4 个格点，与真机同形）。
 */
const ROUTING_FIXTURE = JSON.parse(fs.readFileSync(path.join(E2E_ROOT, 'fixtures', 'device-routing.json'), 'utf8')) as unknown

interface RowProbe {
  rowClass: string
  text: string
  /** 行标题左边缘 - 滚动容器左边缘（px）。正确应恒 ≈ 0。 */
  rel: number
  width: number
  transform: string
  background: string
  /** 与行标题 rect 相交的格子数。 */
  overlappedCells: number
  /** 中心点被行标题命中的格子数（= 用户看到的"压住"）。 */
  coveredCells: number
  firstCovered: { cellRect: { left: number; right: number }; hit: string; hitText: string } | null
}

interface PosProbe {
  scrollLeft: number
  maxScroll: number
  pin: string
  wrapLeft: number
  rows: RowProbe[]
}

for (const viewport of VIEWPORTS) {
  test(`[routing-pin] ${viewport.id} 横向滚动 ${viewport.ratio} ${viewport.orientation}`, async ({ browser }, testInfo) => {
    const engine = testInfo.project.name
    test.skip(PHASE2_ENGINES.includes(engine) && !PHASE2_VIEWPORT_IDS.includes(viewport.id), engine + ' 只跑 Phase 2 代表性视口')
    // T50：手机（<768px）不再渲染矩阵（改成「按输入/按输出」列表式连接编辑器），横向钉列行为只对
    // **桌面矩阵**有意义。手机端的等价判据（不横向滚动、至少 8 个输入行、增/改/断全流程）在
    // routing-mobile-edit.spec.ts；这里跳过是设计变化，不是放宽阈值。
    test.skip(viewport.width < 768, '手机不渲染矩阵（T50：列表式连接编辑器；判据见 routing-mobile-edit.spec.ts）')

    const context = await newContext(browser, viewport.width, viewport.height, viewport.dpr, viewport.touch === true)
    await context.route('**/api/routing', async (route) => {
      if (route.request().method() !== 'GET') {
        await route.continue()
        return
      }
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(ROUTING_FIXTURE) })
    })
    const page = await context.newPage()
    const consoleCollector = collectConsole(page)
    const failures: Array<{ kind: string; detail: string }> = []
    const positions: PosProbe[] = []
    try {
      await gotoPage(page, BASE_URL, '/routing')
      const hasMatrix = await page
        .waitForSelector('.k-mx-wrap td.c', { timeout: 12_000 })
        .then(() => true)
        .catch(() => false)

      if (!hasMatrix) {
        failures.push({ kind: 'no-render', detail: '路由矩阵没有渲染出 .k-mx td.c（矩阵为空或页面进错误态）' })
      } else {
        for (const target of ['0', '200', 'max'] as const) {
          // 两步：先设置 scrollLeft，等浏览器派发 scroll 事件让 Vue 的 --pin 生效并重排，
          // 再测量。合成事件 + 立即测量会读到上一帧的 transform（会把 bug 测成"没触发"）。
          await page.evaluate((target) => {
            const wrap = document.querySelector('.k-mx-wrap') as HTMLElement
            if (target === '0') wrap.scrollLeft = 0
            else if (target === '200') wrap.scrollLeft = 200
            else wrap.scrollLeft = wrap.scrollWidth - wrap.clientWidth
          }, target)
          await page.waitForTimeout(220)
          const probe = await page.evaluate(() => {
            const wrap = document.querySelector('.k-mx-wrap') as HTMLElement
            const wr = wrap.getBoundingClientRect()

            const describe = (node: Element | null): string => {
              if (!node) return '<null>'
              const cls = (node.getAttribute('class') ?? '').trim().split(/\s+/).filter(Boolean).slice(0, 3)
              return node.tagName.toLowerCase() + (cls.length ? '.' + cls.join('.') : '')
            }

            const rows: RowProbe[] = []
            for (const row of Array.from(wrap.querySelectorAll('.k-mx tr'))) {
              const header = row.querySelector('td.rh')
              if (!header) continue
              const hb = header.getBoundingClientRect()
              // colspan 组行（宽度跟整表一样）不是"行标题列"
              if (hb.width > 280 || hb.width <= 0) continue
              const style = window.getComputedStyle(header)
              let overlappedCells = 0
              let coveredCells = 0
              let firstCovered: RowProbe['firstCovered'] = null
              for (const cell of Array.from(row.querySelectorAll('td.c'))) {
                const cb = cell.getBoundingClientRect()
                if (cb.width <= 0) continue
                const overlapW = Math.min(hb.right, cb.right) - Math.max(hb.left, cb.left)
                if (overlapW > 1) overlappedCells += 1
                const cx = cb.left + cb.width / 2
                const cy = Math.min(Math.max(cb.top + cb.height / 2, 0), window.innerHeight - 1)
                if (cx < 0 || cx > window.innerWidth) continue
                const hit = document.elementFromPoint(cx, cy)
                if (hit !== null && (hit === header || header.contains(hit))) {
                  coveredCells += 1
                  if (!firstCovered) {
                    firstCovered = {
                      cellRect: { left: +cb.left.toFixed(1), right: +cb.right.toFixed(1) },
                      hit: describe(hit),
                      hitText: ((hit.textContent ?? '').replace(/\s+/g, ' ').trim()).slice(0, 30)
                    }
                  }
                }
              }
              rows.push({
                rowClass: row.className || '(none)',
                text: ((header.textContent ?? '').replace(/\s+/g, ' ').trim()).slice(0, 34),
                rel: +(hb.left - wr.left).toFixed(1),
                width: +hb.width.toFixed(0),
                transform: style.transform,
                background: style.backgroundColor,
                overlappedCells,
                coveredCells,
                firstCovered
              })
              if (rows.length >= 4) break
            }
            return {
              scrollLeft: wrap.scrollLeft,
              maxScroll: wrap.scrollWidth - wrap.clientWidth,
              pin: getComputedStyle(wrap).getPropertyValue('--pin').trim() || '(empty)',
              wrapLeft: +wr.left.toFixed(1),
              rows
            }
          }, target)
          positions.push(probe)
          const shotName = engine + '-' + viewport.id + '-routing-scroll-' + target
          await shot(page, shotName)

          // 判据 A：行标题相对容器左边缘的偏移是否 ≈ 0（sticky 正确）
          for (const row of probe.rows) {
            if (row.rel > 2) {
              failures.push({
                kind: 'pin-drift',
                detail:
                  'scrollLeft=' + probe.scrollLeft + ' 时行标题「' + row.text + '」相对容器左边缘偏移 rel=' + row.rel +
                  'px（应 ≈ 0）；transform=' + row.transform + '（--pin=' + probe.pin + '）'
              })
            }
            // 注意（避免误判）：行标题本身是 position:sticky 的冻结列，横向滚动时**本来就该**
            // 压住从它下面滚过去的格子——那是正常冻结列行为。所以 coveredCells 只作为观测数据记录，
            // 不单独判失败；真正的缺陷信号是上面那条 rel 漂移。
          }
        }

        // 判据 B：0 与 200 两档同一行的 rel 之差（位移量）——直接把"跟着往右跑"量化
        const at0 = positions.find((p) => p.scrollLeft === 0)
        const at200 = positions.find((p) => p.scrollLeft === 200)
        if (at0 && at200 && at0.rows.length > 0 && at200.rows.length > 0) {
          const drift = at200.rows[0].rel - at0.rows[0].rel
          writeResult(engine + '-' + viewport.id + '-routing-pin', {
            engine,
            viewport,
            driftPx: drift,
            expectedDriftPx: 0,
            positions,
            failures
          })
        }
      }

      if (consoleCollector.pageErrors.length > 0) {
        failures.push({ kind: 'page-error', detail: 'pageerror：' + consoleCollector.pageErrors.slice(0, 2).join(' | ').slice(0, 400) })
      }
      if (consoleCollector.consoleErrors.length > 0) {
        failures.push({ kind: 'console-error', detail: 'console.error：' + consoleCollector.consoleErrors.slice(0, 3).join(' | ').slice(0, 400) })
      }

      writeResult(engine + '-' + viewport.id + '-routing-pin', { engine, viewport, positions, failures, touch: viewport.touch === true })
      expect(failures, engine + ' ' + viewport.id + '\n' + failures.slice(0, 8).map((f) => ' - [' + f.kind + '] ' + f.detail).join('\n')).toEqual([])
    } finally {
      await context.close()
    }
  })
}