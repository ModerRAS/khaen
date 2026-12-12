/**
 * 几何可见性 / 遮挡 / 截断检查（D-031，用户 2026-12-12 追加的核心判据）。
 *
 * 为什么需要这一层：原来的判据只有「元素存在 / 无 console error / 不横向溢出」，
 * 这三条**都查不出「元素被别的元素挡住」**——路由矩阵左侧行标题被推到格子上、
 * 文字盖住格子，在旧判据下全绿，所以这个 bug 活到了用户手上。
 *
 * 这里的判据：
 *  1. 几何可见：rect 非零、与视口有交、checkVisibility({checkOpacity, checkVisibilityCSS})
 *  2. 遮挡（最关键）：元素中心 elementFromPoint 必须命中它自己或后代
 *  3. 区域重叠：指定两块区域 rect 相交即 FAIL
 *  4. 文本未截断：scrollWidth/clientWidth、scrollHeight/clientHeight；相邻文字 rect 相交
 *  5. 固定底栏：页面最后可见内容元素是否被 position:fixed 底栏盖住
 *
 * 纪律：**照实记录，不放宽阈值**。每个 FAIL 都带选择器 + rect 数值，方便直接定位。
 */
import type { Page } from '@playwright/test'

/** 与 DOMRect 对齐的可序列化矩形。 */
export interface Box {
  x: number
  y: number
  width: number
  height: number
  left: number
  top: number
  right: number
  bottom: number
}

export interface Occluder {
  /** 命中的那个元素的选择器描述（tag#id.class + 文本前 40 字）。 */
  selector: string
  rect: Box
  text: string
}

export interface ElementAudit {
  /** 语义名（例如「页面标题」「主容器」）。 */
  name: string
  /** 使用的选择器。 */
  selector: string
  /** 页面上匹配到的数量。 */
  count: number
  /** 该元素是否被找到（count > 0）。 */
  found: boolean
  /** checkVisibility 结果（CSS visibility/display/opacity 综合）。 */
  visible: boolean
  /** rect 与视口有交（滚动到可见后再判断）。 */
  inViewport: boolean
  /** 是否完全在视口内（遮挡判定只对完全可见的点做，避免把"滚出视口"误判成"被遮挡"）。 */
  fullyInViewport: boolean
  rect: Box | null
  /** 中心点被谁挡住（null = 没被挡）。 */
  occludedBy: Occluder | null
  /** 内容比盒子宽（横向被裁）。 */
  truncatedX: boolean
  /** 内容比盒子高（纵向被裁）。 */
  truncatedY: boolean
  /** 高度为 0（本该有文字/边框的元素）。 */
  zeroHeight: boolean
  /** 计算样式 pointer-events: none（装饰元素，跳过遮挡判定但记录）。 */
  pointerEventsNone: boolean
}

export interface Failure {
  kind: 'no-render' | 'console-error' | 'page-error' | 'horizontal-overflow' | 'vertical-overflow' | 'not-visible' | 'occluded' | 'truncated' | 'zero-height' | 'overlap' | 'bottom-bar-covered' | 'pin-overlap'
  /** 人看的说明。 */
  detail: string
  /** 相关元素。 */
  selector?: string
  rect?: Box
  /** 遮挡者/冲突元素。 */
  other?: Occluder
}

export interface PageAudit {
  path: string
  url: string
  documentTitle: string
  innerTextLength: number
  scrollWidth: number
  innerWidth: number
  scrollHeight: number
  innerHeight: number
  mainContainerFound: boolean
  /** 页面主标题文本（.k-pagehead h1）。 */
  pageTitle: string
  elements: ElementAudit[]
  failures: Failure[]
  /** 固定底栏/浮层信息（用于底栏遮挡判定）。 */
  fixedBars: Array<{ selector: string; rect: Box }>
}

/** 页面里要检查的关键元素（按页面）。 */
export interface KeyElementSpec {
  name: string
  selector: string
  /** 最多检查几个（列表/表格用）。 */
  max?: number
  /**
   * true = 这个元素是「用户必须看到才能操作」的，找不到/不可见即 FAIL。
   * false（默认）= 可选元素（页面上不一定有该控件），找不到只记录不判失败。
   */
  required?: boolean
}

/**
 * 在浏览器里跑完整审计。返回结构化结果（可直接 JSON 落盘）。
 *
 * 注意：这个函数被 page.evaluate 序列化后执行，**不能引用外部作用域**。
 */
export async function auditPage(page: Page, keyElements: KeyElementSpec[], path: string): Promise<PageAudit> {
  const result = await page.evaluate(
    ({ keyElements: specs }) => {
      const vw = window.innerWidth
      const vh = window.innerHeight

      const box = (node: Element): Box => {
        const r = node.getBoundingClientRect()
        return { x: r.x, y: r.y, width: r.width, height: r.height, left: r.left, top: r.top, right: r.right, bottom: r.bottom }
      }

      const describe = (node: Element | null): string => {
        if (!node) return '<null>'
        const parts: string[] = [node.tagName.toLowerCase()]
        if (node.id) parts.push('#' + node.id)
        const cls = (node.getAttribute('class') ?? '').trim().split(/\s+/).filter(Boolean).slice(0, 4)
        if (cls.length > 0) parts.push('.' + cls.join('.'))
        return parts.join('')
      }

      const textOf = (node: Element | null): string => ((node?.textContent ?? '').replace(/\s+/g, ' ').trim()).slice(0, 60)

      const isVisible = (node: Element): boolean => {
        const anyNode = node as Element & {
          checkVisibility?: (opts?: { checkOpacity?: boolean; checkVisibilityCSS?: boolean }) => boolean
        }
        if (typeof anyNode.checkVisibility === 'function') {
          try {
            return anyNode.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true })
          } catch {
            // 老引擎不支持参数形式，退化为无参调用
          }
        }
        const style = window.getComputedStyle(node)
        if (style.display === 'none' || style.visibility === 'hidden' || Number(style.opacity) === 0) return false
        const r = node.getBoundingClientRect()
        return r.width > 0 && r.height > 0
      }

      const intersects = (a: Box, b: Box): boolean => a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom

      const failures: Failure[] = []
      const elements: ElementAudit[] = []

      // 1) 主容器 / 白屏判定
      const shell = document.querySelector('.app-shell')
      const main = document.querySelector('main.app-main')
      const textLength = (document.body.innerText ?? '').trim().length
      const horizontalOverflow = document.documentElement.scrollWidth > vw + 1
      const verticalOverflow = document.documentElement.scrollHeight > vh + 1

      if (!shell && !main) {
        failures.push({ kind: 'no-render', detail: '未找到 .app-shell / main.app-main（疑似白屏或未挂载）' })
      }
      if (textLength <= 50) {
        failures.push({ kind: 'no-render', detail: 'document.body.innerText 长度 ' + textLength + ' <= 50（疑似白屏）' })
      }
      if (horizontalOverflow) {
        failures.push({
          kind: 'horizontal-overflow',
          detail: '文档横向溢出：scrollWidth=' + document.documentElement.scrollWidth + ' > innerWidth=' + vw
        })
      }
      if (verticalOverflow) {
        failures.push({
          kind: 'vertical-overflow',
          detail: '文档纵向溢出：scrollHeight=' + document.documentElement.scrollHeight + ' > innerHeight=' + vh + '（横屏矮视口尤其危险）'
        })
      }

      // 2) 固定底栏/浮层（供底栏遮挡判定）
      const fixedBars: Array<{ selector: string; rect: Box }> = []
      for (const node of Array.from(document.querySelectorAll('body *'))) {
        const style = window.getComputedStyle(node)
        if (style.position !== 'fixed') continue
        if (style.display === 'none' || style.visibility === 'hidden') continue
        const r = box(node)
        if (r.width <= 0 || r.height <= 0) continue
        if (r.bottom >= vh - 2) fixedBars.push({ selector: describe(node), rect: r })
      }

      // 3) 逐个关键元素审计
      for (const spec of specs) {
        let nodes: Element[] = []
        try {
          nodes = Array.from(document.querySelectorAll(spec.selector))
        } catch {
          nodes = []
        }
        const limit = spec.max ?? 1
        const picked = nodes.slice(0, limit)

        if (picked.length === 0) {
          elements.push({
            name: spec.name,
            selector: spec.selector,
            count: 0,
            found: false,
            visible: false,
            inViewport: false,
            fullyInViewport: false,
            rect: null,
            occludedBy: null,
            truncatedX: false,
            truncatedY: false,
            zeroHeight: false,
            pointerEventsNone: false
          })
          // 可选控件缺失不算失败（页面本来就没有这个控件），只有 required 才 FAIL。
          if (spec.required) {
            failures.push({ kind: 'not-visible', detail: spec.name + ' 未找到（选择器无匹配，required）', selector: spec.selector })
          }
          continue
        }

        picked.forEach((node, index) => {
          const label = picked.length > 1 ? spec.name + '[' + index + ']' : spec.name

          // 滚到可见位置再量：既检查"能不能看到"，也避免把"滚出视口"误判成"被挡住"。
          try {
            node.scrollIntoView({ block: 'nearest', inline: 'nearest' })
          } catch {
            // 某些元素不可滚动，忽略
          }
          const r = box(node)
          const style = window.getComputedStyle(node)
          const pointerEventsNone = style.pointerEvents === 'none'
          const visible = isVisible(node)
          const inViewport = r.right > 0 && r.bottom > 0 && r.left < vw && r.top < vh
          const fullyInViewport = r.left >= -0.5 && r.top >= -0.5 && r.right <= vw + 0.5 && r.bottom <= vh + 0.5

          // 内容被裁：scrollWidth/Height 比 client 大。
          // 注意：overflow:auto/scroll 的容器本来就能滚（scrollHeight > clientHeight 是正常的），
          // 只有「不能滚却装不下」才是真被裁。否则会把所有滚动容器误报成截断。
          // 只有 overflow: hidden/clip 才会把内容真正裁掉；visible = 内容溢出但仍可见（那是别的判据管），
          // auto/scroll = 容器本来能滚。否则行高测量误差 1~2px 会被误报成"文字被裁"。
          const clipsX = style.overflowX === 'hidden' || style.overflowX === 'clip'
          const clipsY = style.overflowY === 'hidden' || style.overflowY === 'clip'
          const truncatedX = clipsX && node.scrollWidth > node.clientWidth + 1 && node.clientWidth > 0
          const truncatedY = clipsY && node.scrollHeight > node.clientHeight + 1 && node.clientHeight > 0
          const hasContent = (node.textContent ?? '').trim().length > 0 || style.borderTopWidth !== '0px'
          const zeroHeight = hasContent && r.height === 0

          // 遮挡：取中心点，命中必须是自己或后代
          let occludedBy: Occluder | null = null
          if (visible && fullyInViewport && r.width > 0 && r.height > 0 && !pointerEventsNone) {
            const cx = Math.min(Math.max(r.left + r.width / 2, 0), vw - 1)
            const cy = Math.min(Math.max(r.top + r.height / 2, 0), vh - 1)
            const hit = document.elementFromPoint(cx, cy)
            const ok = hit !== null && (hit === node || node.contains(hit))
            if (!ok) {
              const hitBox = hit ? box(hit) : ({ x: 0, y: 0, width: 0, height: 0, left: 0, top: 0, right: 0, bottom: 0 } as Box)
              occludedBy = { selector: describe(hit), rect: hitBox, text: textOf(hit) }
              failures.push({
                kind: 'occluded',
                detail: label + ' 中心点 (' + Math.round(cx) + ',' + Math.round(cy) + ') 被 ' + describe(hit) + ' 挡住',
                selector: spec.selector,
                rect: r,
                other: occludedBy
              })
            }
          }

          // 「必须看到才能操作」的元素不可见才算失败；可选控件隐藏（如抽屉里的导航）是正常状态。
          if (spec.required && (!visible || !inViewport)) {
            failures.push({
              kind: 'not-visible',
              detail: label + ' 不可见（visible=' + visible + ', inViewport=' + inViewport + '，required）',
              selector: spec.selector,
              rect: r
            })
          }
          if (truncatedX || truncatedY) {
            failures.push({
              kind: 'truncated',
              detail: label + ' 文字被裁：scroll ' + node.scrollWidth + 'x' + node.scrollHeight + ' > client ' + node.clientWidth + 'x' + node.clientHeight,
              selector: spec.selector,
              rect: r
            })
          }
          if (zeroHeight) {
            failures.push({ kind: 'zero-height', detail: label + ' 高度为 0（本该有内容）', selector: spec.selector, rect: r })
          }

          elements.push({
            name: label,
            selector: spec.selector,
            count: nodes.length,
            found: true,
            visible,
            inViewport,
            fullyInViewport,
            rect: r,
            occludedBy,
            truncatedX,
            truncatedY,
            zeroHeight,
            pointerEventsNone
          })
        })
      }

      // 4) 固定底栏是否盖住主要内容最后一行
      const contentRoot = main ?? shell ?? document.body
      if (fixedBars.length > 0 && contentRoot) {
        const leaves = Array.from(contentRoot.querySelectorAll('*')).filter((node) => {
          const style = window.getComputedStyle(node)
          if (style.position === 'fixed' || style.display === 'none' || style.visibility === 'hidden') return false
          if ((node.textContent ?? '').trim().length === 0) return false
          const r = node.getBoundingClientRect()
          return r.width > 0 && r.height > 0 && r.top < vh
        })
        const last = leaves[leaves.length - 1]
        if (last) {
          const lastBox = box(last)
          for (const bar of fixedBars) {
            if (intersects(lastBox, bar.rect)) {
              failures.push({
                kind: 'bottom-bar-covered',
                detail: '页面最后一段内容 ' + describe(last) + ' 被固定底栏 ' + bar.selector + ' 盖住',
                selector: describe(last),
                rect: lastBox,
                other: { selector: bar.selector, rect: bar.rect, text: textOf(document.querySelector('.app-bottom-bar, [class*=bottom]')) }
              })
              break
            }
          }
        }
      }

      return {
        path: location.pathname,
        url: location.href,
        documentTitle: document.title,
        innerTextLength: textLength,
        scrollWidth: document.documentElement.scrollWidth,
        innerWidth: vw,
        scrollHeight: document.documentElement.scrollHeight,
        innerHeight: vh,
        mainContainerFound: Boolean(shell || main),
        pageTitle: textOf(document.querySelector('.k-pagehead h1')),
        elements,
        failures,
        fixedBars
      } satisfies PageAudit
    },
    { keyElements }
  )
  return { ...result, path }
}

/** 相邻同级元素的缝隙/重叠（分数 DPR 专项；返回原始数值供统计，不直接判 FAIL）。 */
export async function collectSeams(page: Page, selector: string, maxParents = 40): Promise<{
  pairs: Array<{ parent: string; a: string; b: string; gapX: number; gapY: number }>
  zeroHeight: Array<{ selector: string; rect: Box }>
}> {
  return await page.evaluate(
    ({ selector: sel, maxParents: maxP }) => {
      const box = (node: Element) => {
        const r = node.getBoundingClientRect()
        return { x: r.x, y: r.y, width: r.width, height: r.height, left: r.left, top: r.top, right: r.right, bottom: r.bottom }
      }
      const describe = (node: Element): string => {
        const cls = (node.getAttribute('class') ?? '').trim().split(/\s+/).filter(Boolean).slice(0, 3)
        return node.tagName.toLowerCase() + (cls.length ? '.' + cls.join('.') : '')
      }
      const pairs: Array<{ parent: string; a: string; b: string; gapX: number; gapY: number }> = []
      const zeroHeight: Array<{ selector: string; rect: Box }> = []
      const parents = Array.from(document.querySelectorAll(sel)).slice(0, maxP)

      for (const parent of parents) {
        const kids = Array.from(parent.children).filter((kid) => {
          const style = window.getComputedStyle(kid)
          return style.display !== 'none' && style.visibility !== 'hidden'
        })
        for (const kid of kids) {
          const r = box(kid)
          if (r.height === 0 && (kid.textContent ?? '').trim().length > 0) zeroHeight.push({ selector: describe(kid), rect: r })
        }
        for (let i = 0; i + 1 < kids.length; i += 1) {
          const a = box(kids[i])
          const b = box(kids[i + 1])
          pairs.push({ parent: describe(parent), a: describe(kids[i]), b: describe(kids[i + 1]), gapX: b.left - a.right, gapY: b.top - a.bottom })
        }
      }
      return { pairs, zeroHeight }
    },
    { selector, maxParents }
  )
}

/** 相邻文字 rect 是否相交（叠字）。返回 FAIL 列表。 */
export async function findOverlappingText(page: Page, rowSelector: string, maxRows = 40): Promise<Array<{ row: string; a: string; b: string; overlap: Box }>> {
  return await page.evaluate(
    ({ rowSelector: sel, maxRows: maxR }) => {
      const out: Array<{ row: string; a: string; b: string; overlap: Box }> = []
      const describe = (node: Element): string => {
        const cls = (node.getAttribute('class') ?? '').trim().split(/\s+/).filter(Boolean).slice(0, 3)
        return node.tagName.toLowerCase() + (cls.length ? '.' + cls.join('.') : '') + ' "' + (node.textContent ?? '').replace(/\s+/g, ' ').trim().slice(0, 24) + '"'
      }
      const rows = Array.from(document.querySelectorAll(sel)).slice(0, maxR)
      for (const row of rows) {
        const texts = Array.from(row.querySelectorAll('*')).filter((node) => {
          if (node.children.length > 0) return false
          if ((node.textContent ?? '').trim().length === 0) return false
          const style = window.getComputedStyle(node)
          if (style.display === 'none' || style.visibility === 'hidden' || Number(style.opacity) === 0) return false
          const r = node.getBoundingClientRect()
          return r.width > 1 && r.height > 1
        })
        for (let i = 0; i < texts.length; i += 1) {
          for (let j = i + 1; j < texts.length; j += 1) {
            const ra = texts[i].getBoundingClientRect()
            const rb = texts[j].getBoundingClientRect()
            const left = Math.max(ra.left, rb.left)
            const right = Math.min(ra.right, rb.right)
            const top = Math.max(ra.top, rb.top)
            const bottom = Math.min(ra.bottom, rb.bottom)
            const w = right - left
            const h = bottom - top
            // 只报「真的叠在一起」：两轴都超过 2px，避免行内文字包围盒正常相接被误报
            if (w > 2 && h > 2) {
              out.push({
                row: describe(row),
                a: describe(texts[i]),
                b: describe(texts[j]),
                overlap: { x: left, y: top, width: w, height: h, left, top, right, bottom }
              })
            }
          }
        }
      }
      return out
    },
    { rowSelector, maxRows }
  )
}

/**
 * 两块相邻区域的 rect 相交检测（用户判据 3）。
 *
 * 为什么单独做：遮挡检测查的是「元素中心点被谁命中」，而「左侧行标题列压住格子」这种是
 * **成片元素互相重叠**——中心点可能还好巧不巧落在缝隙里，必须直接算面积相交。
 */
export interface RegionSpec {
  name: string
  /** 区域 A 的选择器（例如左侧行标题列）。 */
  a: string
  /** 区域 B 的选择器（例如矩阵格子区域）。 */
  b: string
  /** 允许的最大相交面积（px²）；默认 1（等于不允许相交）。 */
  tolerance?: number
}

export async function auditRegions(page: Page, regions: RegionSpec[]): Promise<Array<{ name: string; overlapArea: number; rectA: Box | null; rectB: Box | null; selectorA: string; selectorB: string }>> {
  return await page.evaluate(
    ({ regions: specs }) => {
      const box = (node: Element): Box => {
        const r = node.getBoundingClientRect()
        return { x: r.x, y: r.y, width: r.width, height: r.height, left: r.left, top: r.top, right: r.right, bottom: r.bottom }
      }
      const out: Array<{ name: string; overlapArea: number; rectA: Box | null; rectB: Box | null; selectorA: string; selectorB: string }> = []
      for (const spec of specs) {
        const a = document.querySelector(spec.a)
        const b = document.querySelector(spec.b)
        if (!a || !b) {
          out.push({ name: spec.name, overlapArea: 0, rectA: a ? box(a) : null, rectB: b ? box(b) : null, selectorA: spec.a, selectorB: spec.b })
          continue
        }
        const ra = box(a)
        const rb = box(b)
        const left = Math.max(ra.left, rb.left)
        const right = Math.min(ra.right, rb.right)
        const top = Math.max(ra.top, rb.top)
        const bottom = Math.min(ra.bottom, rb.bottom)
        const w = Math.max(0, right - left)
        const h = Math.max(0, bottom - top)
        out.push({ name: spec.name, overlapArea: w * h, rectA: ra, rectB: rb, selectorA: spec.a, selectorB: spec.b })
      }
      return out
    },
    { regions }
  )
}

/** 把 audit 结果压成一行摘要（报告/日志用）。 */
export function summarizeAudit(audit: PageAudit): string {
  if (audit.failures.length === 0) return 'PASS'
  const kinds = new Map<string, number>()
  for (const failure of audit.failures) kinds.set(failure.kind, (kinds.get(failure.kind) ?? 0) + 1)
  return 'FAIL ' + Array.from(kinds.entries()).map(([k, n]) => k + 'x' + n).join(' ')
}