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
  /**
   * true = 这个元素的遮挡判定被**跳过**了（不是通过，也不是失败）。
   *
   * 为什么会有跳过：审计为了把元素滚进视口，可能需要横向滚动它所在的容器；
   * 一旦横向滚动了（例如路由矩阵），内容就会滑进 position: sticky 的冻结列下面，
   * 此时 elementFromPoint 命中的是冻结列——那是**冻结列的正常行为**，不是缺陷。
   * 跳过必须可数，所以这里显式记录，并在页面级 `skippedSelfScrollCount` 里汇总。
   */
  skippedSelfScroll: boolean
  /** 跳过的原因（人可读）。 */
  skipReason: string | null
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
  /** 因「审计自身横向滚动了容器」而跳过遮挡判定的元素数（必须可数，不许静默丢）。 */
  skippedSelfScrollCount: number
  /** 因「元素被滚动/裁剪祖先裁掉、可见区域为 0、或命中落在祖先上」而跳过遮挡判定的元素数。 */
  skippedClippedCount: number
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

      // --- 滚动容器的快照 / 还原 ---
      // 纪律：审计**不许**改变被检查页面的滚动状态。否则一个元素为了可见而滚动容器，
      // 会把后面元素的几何全部带偏（路由矩阵就是这样：横向滚了之后格子滑到 sticky 冻结列下面）。
      const scrollingElement = document.scrollingElement ?? document.documentElement
      const scrollContainers: Element[] = [scrollingElement]
      for (const candidate of Array.from(document.querySelectorAll('*'))) {
        if (candidate === scrollingElement) continue
        if (candidate.scrollWidth > candidate.clientWidth + 1 || candidate.scrollHeight > candidate.clientHeight + 1) {
          scrollContainers.push(candidate)
        }
      }
      const snapshotScroll = (): Array<{ el: Element; left: number; top: number }> =>
        scrollContainers.map((el) => ({ el, left: el.scrollLeft, top: el.scrollTop }))
      const restoreScroll = (snapshot: Array<{ el: Element; left: number; top: number }>): void => {
        for (const entry of snapshot) {
          if (entry.el.scrollLeft !== entry.left) entry.el.scrollLeft = entry.left
          if (entry.el.scrollTop !== entry.top) entry.el.scrollTop = entry.top
        }
      }

      const failures: Failure[] = []
      const elements: ElementAudit[] = []
      let skippedSelfScrollCount = 0
      let skippedClippedCount = 0

      /**
       * 元素**实际被绘制的可见区域**：自身 rect 与所有会裁剪的祖先（overflow != visible）以及视口求交。
       *
       * 为什么必须算这个：表格/滚动容器里的元素，其 getBoundingClientRect() 会包含已被容器裁掉的部分。
       * 直接取 rect 中心做 elementFromPoint，那个点可能根本没画这个元素——命中的是背景卡片，
       * 于是被误判成"被遮挡"。判据必须只对"真的被画出来的那片区域"生效。
       */
      const visibleClipRect = (node: Element) => {
        const own = node.getBoundingClientRect()
        let left = own.left
        let top = own.top
        let right = own.right
        let bottom = own.bottom
        let ancestor = node.parentElement
        while (ancestor) {
          const style = window.getComputedStyle(ancestor)
          if (style.overflowX !== 'visible' || style.overflowY !== 'visible') {
            const box2 = ancestor.getBoundingClientRect()
            if (style.overflowX !== 'visible') {
              left = Math.max(left, box2.left)
              right = Math.min(right, box2.right)
            }
            if (style.overflowY !== 'visible') {
              top = Math.max(top, box2.top)
              bottom = Math.min(bottom, box2.bottom)
            }
          }
          ancestor = ancestor.parentElement
        }
        left = Math.max(left, 0)
        top = Math.max(top, 0)
        right = Math.min(right, vw)
        bottom = Math.min(bottom, vh)
        return { left, top, right, bottom, width: Math.max(0, right - left), height: Math.max(0, bottom - top) }
      }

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
            pointerEventsNone: false,
            skippedSelfScroll: false,
            skipReason: null
          })
          // 可选控件缺失不算失败（页面本来就没有这个控件），只有 required 才 FAIL。
          if (spec.required) {
            failures.push({ kind: 'not-visible', detail: spec.name + ' 未找到（选择器无匹配，required）', selector: spec.selector })
          }
          continue
        }

        picked.forEach((node, index) => {
          const label = picked.length > 1 ? spec.name + '[' + index + ']' : spec.name

          // 每个元素测之前先快照所有滚动容器；测完立刻还原，保证不影响下一个元素。
          const scrollSnapshot = snapshotScroll()
          const beforeBox = box(node)
          const fullyVisibleBefore =
            beforeBox.left >= -0.5 && beforeBox.top >= -0.5 && beforeBox.right <= vw + 0.5 && beforeBox.bottom <= vh + 0.5

          // 只有在确实看不到时才滚动（sticky 冻结列的遮挡判定依赖这一点）。
          let selfScrolledHorizontally = false
          if (!fullyVisibleBefore) {
            try {
              node.scrollIntoView({ block: 'nearest', inline: 'nearest' })
            } catch {
              // 某些元素不可滚动，忽略
            }
            // 判定：这次 scrollIntoView 有没有横向滚动某个容器？
            // 有 → 内容被推进 sticky 冻结列下方，此时的 elementFromPoint 结果不成立。
            for (const entry of scrollSnapshot) {
              if (entry.el.scrollLeft !== entry.left) {
                selfScrolledHorizontally = true
                break
              }
            }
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
          // T49：折叠 <details> 里的内容不参与布局（rect 全 0），那不是"被压成 0 高"。
          // 判据只对"真的被渲染出来、宽度有占位但高度为 0"的元素生效，否则折叠面板里的表格行会被误报。
          const zeroHeight = hasContent && r.width > 0 && r.height === 0 && visible

          // 遮挡：取中心点，命中必须是自己或后代。
          //
          // 例外（必须显式记账，不许静默放过）：如果为了看见这个元素，审计自己横向滚动了容器，
          // 那么它此刻"被挡住"是因为内容滑到了 position: sticky 冻结列下面——冻结列本来就该盖住
          // 从它下方滚过去的内容，这是正确行为，不是缺陷。这种元素记为 skippedSelfScroll。
          let occludedBy: Occluder | null = null
          let skipReason: string | null = null
          if (selfScrolledHorizontally) {
            skipReason =
              '审计为让该元素进入视口而横向滚动了容器；横向滚动会把内容推进 sticky 冻结列下方，' +
              '此时的"被遮挡"是冻结列的正常行为，不能判为缺陷'
            skippedSelfScrollCount += 1
          } else if (visible && r.width > 0 && r.height > 0 && !pointerEventsNone) {
            // 只在「真的被画出来的那片区域」上做命中测试，并且必须已经在视口内。
            const clip = visibleClipRect(node)
            const cx = Math.min(Math.max((clip.left + clip.right) / 2, 0), vw - 1)
            const cy = Math.min(Math.max((clip.top + clip.bottom) / 2, 0), vh - 1)
            if (clip.width < 2 || clip.height < 2 || !fullyInViewport) {
              skipReason =
                '元素被滚动/裁剪祖先裁掉（可见区域 ' + Math.round(clip.width) + 'x' + Math.round(clip.height) +
                '，视口内完全可见=' + fullyInViewport + '），没有可判定的绘制点'
              skippedClippedCount += 1
            } else {
              const hit = document.elementFromPoint(cx, cy)
              const hitIsSelfOrDescendant = hit !== null && (hit === node || node.contains(hit))
              const hitIsAncestor = hit !== null && !hitIsSelfOrDescendant && hit.contains(node)
              if (hitIsSelfOrDescendant) {
                // 正常：命中的是它自己或后代。
              } else if (hitIsAncestor) {
                // 命中的是**祖先**：CSS 绘制顺序里祖先永远在自己的后代之下，
                // 祖先不可能盖住后代 ⇒ 这个点其实没画该元素（裁剪/合成伪影），不算遮挡。
                skipReason = '命中落在祖先 ' + describe(hit) + ' 上：祖先不可能覆盖后代，说明该点未绘制该元素（裁剪伪影）'
                skippedClippedCount += 1
              } else {
                const hitBox = hit ? box(hit) : ({ x: 0, y: 0, width: 0, height: 0, left: 0, top: 0, right: 0, bottom: 0 } as Box)
                occludedBy = { selector: describe(hit), rect: hitBox, text: textOf(hit) }
                failures.push({
                  kind: 'occluded',
                  detail: label + ' 绘制点 (' + Math.round(cx) + ',' + Math.round(cy) + ') 被 ' + describe(hit) + ' 挡住',
                  selector: spec.selector,
                  rect: r,
                  other: occludedBy
                })
              }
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
            pointerEventsNone,
            skippedSelfScroll: skipReason !== null,
            skipReason
          })

          // 还原滚动状态：下一个元素必须从同一个"干净"状态开始测量。
          restoreScroll(scrollSnapshot)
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
        fixedBars,
        skippedSelfScrollCount,
        skippedClippedCount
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
          // 只统计「有布局盒子但被压扁」的元素。
          // rect 宽高全为 0 的元素根本没有被渲染（v-if 关掉的区块、display:none 的段），
          // 把它算成"被压成 0 高"是度量错误，不是缺陷。
          const rendered = r.width > 0 && kid.getClientRects().length > 0
          if (rendered && r.height === 0 && (kid.textContent ?? '').trim().length > 0) {
            zeroHeight.push({ selector: describe(kid), rect: r })
          }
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
  // 跳过数必须出现在摘要里：一个页面不允许"看着 PASS 但其实少查了几项"。
  const skipParts: string[] = []
  if (audit.skippedSelfScrollCount > 0) skipParts.push('self-scroll=' + audit.skippedSelfScrollCount)
  if (audit.skippedClippedCount > 0) skipParts.push('clipped=' + audit.skippedClippedCount)
  const skipped = skipParts.length > 0 ? ' (skipped ' + skipParts.join(' ') + ')' : ''
  if (audit.failures.length === 0) return 'PASS' + skipped
  const kinds = new Map<string, number>()
  for (const failure of audit.failures) kinds.set(failure.kind, (kinds.get(failure.kind) ?? 0) + 1)
  return 'FAIL ' + Array.from(kinds.entries()).map(([k, n]) => k + 'x' + n).join(' ') + skipped
}
/* ------------------------------------------------------------------ 布局质量门禁 */
/**
 * 布局质量的通用判据（T49 用户复盘后固化，所有页面都能用，不只 AES67）。
 *
 * 背景：用户手机上看到 AES67 页被压成"一字一行"、一屏只看到半张表，而旧 E2E 判据
 * （元素存在 / 无 console error / 不横向溢出）**一条都抓不到**——因为旧栈里那页根本没数据，
 * 长文本从来没被渲染过。所以这里补三条：页面高度（几屏）、一字一行的文本元素、正文长英文段落。
 *
 * 纪律：阈值不按页面放宽；要过就改布局，不是改判据。
 */
export interface VerticalTextHit {
  tag: string
  cls: string
  width: number
  height: number
  lines: number
  text: string
}

export interface LayoutQuality {
  pageHeight: number
  viewportHeight: number
  /** 页面高度 / 视口高度（"几屏"）。 */
  screens: number
  /** document.scrollWidth - clientWidth（>1 即横向滚动）。 */
  overflowX: number
  /**
   * 「一字一行」候选：有自有文本、可见、宽度 < 60px 且行数 > 3 的元素。
   * 中文被挤到一列宽时就是这个形态（用户截图里的「调/整/次/数」）。
   */
  verticalTextElements: VerticalTextHit[]
  /**
   * 正文里的长英文段落：连续 6 个及以上空格分隔的英文单词。
   * 后端内部原因原文（例如 PTP/alignment 的英文诊断）不许出现在正文，只许进折叠详情。
   */
  asciiParagraphs: string[]
  /** 可见表格单元格的最小文本宽度（px；页面没有表格 = null）。 */
  minCellTextWidth: number | null
}

/** 在浏览器里实测布局质量（不修改页面、不滚动页面）。 */
export async function auditLayoutQuality(page: Page): Promise<LayoutQuality> {
  return await page.evaluate(() => {
    const vw = window.innerWidth
    const vh = window.innerHeight
    const doc = document.documentElement
    const vertical: VerticalTextHit[] = []

    const isVisible = (node: Element): boolean => {
      const anyNode = node as Element & {
        checkVisibility?: (opts?: { checkOpacity?: boolean; checkVisibilityCSS?: boolean }) => boolean
      }
      if (typeof anyNode.checkVisibility === 'function') {
        try {
          if (!anyNode.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true })) return false
        } catch {
          // 老引擎：退化为手写判断
        }
      }
      const style = window.getComputedStyle(node)
      if (style.display === 'none' || style.visibility === 'hidden' || Number(style.opacity) === 0) return false
      const rect = node.getBoundingClientRect()
      return rect.width > 0 && rect.height > 0
    }

    const describe = (node: Element): string =>
      node.tagName.toLowerCase() +
      (node.id.length > 0 ? '#' + node.id : '') +
      (typeof node.className === 'string' && node.className.trim().length > 0 ? '.' + node.className.trim().split(/\s+/).slice(0, 3).join('.') : '')

    // 一字一行：只统计"自己直接持有文本节点"的元素，避免把整个容器算进去。
    for (const node of Array.from(document.body.querySelectorAll('*'))) {
      const ownText = Array.from(node.childNodes)
        .filter((child) => child.nodeType === 3)
        .map((child) => (child.textContent ?? '').trim())
        .join('')
        .trim()
      if (ownText.length < 4) continue
      if (!isVisible(node)) continue
      const rect = node.getBoundingClientRect()
      const style = window.getComputedStyle(node)
      const fontSize = Number.parseFloat(style.fontSize) || 14
      const lineHeight = Number.parseFloat(style.lineHeight) || fontSize * 1.4
      const lines = lineHeight > 0 ? rect.height / lineHeight : 0
      if (rect.width < 60 && lines > 3) {
        vertical.push({
          tag: node.tagName,
          cls: describe(node),
          width: Math.round(rect.width),
          height: Math.round(rect.height),
          lines: Math.round(lines * 10) / 10,
          text: ownText.slice(0, 40)
        })
      }
    }

    // 正文长英文段落：innerText 只包含**可见**文本（折叠的 details 内容不算），
    // 所以"原文只允许出现在折叠详情里"这条要求正好由这条判据守着。
    const bodyText = (document.body.innerText ?? '').replace(/\s+/g, ' ')
    const paragraphs: string[] = []
    const word = "[A-Za-z][A-Za-z'-]*"
    const paragraphRe = new RegExp(word + "(?:\\s+" + word + "){5,}", "g")
    for (const match of bodyText.matchAll(paragraphRe)) {
      paragraphs.push(match[0].slice(0, 120))
    }

    // 表格单元格文本最小宽度（本判据只对"单元格里的文本"负责，不是列宽）。
    let minCellTextWidth: number | null = null
    for (const cell of Array.from(document.querySelectorAll('.k-table td, .k-table th'))) {
      if (!isVisible(cell)) continue
      const rect = cell.getBoundingClientRect()
      if (rect.width <= 0) continue
      minCellTextWidth = minCellTextWidth === null ? rect.width : Math.min(minCellTextWidth, rect.width)
    }

    // 外壳是「固定高 + main.app-main 自己滚」：document.scrollHeight 恒等于视口高度，
    // 直接量它会得出"所有页面都只有 1 屏"的假绿。内容高度要量真正的滚动容器。
    const scroller = document.querySelector('main.app-main') as HTMLElement | null
    const contentHeight = Math.max(doc.scrollHeight, scroller === null ? 0 : scroller.scrollHeight)
    const contentOverflowX =
      doc.scrollWidth - doc.clientWidth + (scroller === null ? 0 : Math.max(0, scroller.scrollWidth - scroller.clientWidth))

    return {
      pageHeight: contentHeight,
      viewportHeight: vh,
      screens: Math.round((contentHeight / vh) * 10) / 10,
      overflowX: contentOverflowX,
      verticalTextElements: vertical,
      asciiParagraphs: paragraphs,
      minCellTextWidth: minCellTextWidth === null ? null : Math.round(minCellTextWidth * 10) / 10
    } satisfies LayoutQuality
  })
}

/** 布局质量判据的阈值（所有页面共用；页面要过就改布局）。 */
export interface LayoutBudget {
  /** 允许的最大页面高度（屏数）。 */
  maxScreens: number
  /** 允许的一字一行元素数（默认 0）。 */
  maxVerticalText: number
  /** 允许的正文长英文段落数（默认 0）。 */
  maxAsciiParagraphs: number
  /** 允许的横向溢出（px，默认 0：scrollWidth - clientWidth <= 1）。 */
  maxOverflowX: number
  /** 表格单元格文本的最小宽度（px；默认 60 = 用户判据）。 */
  minCellWidth: number
}

export const DEFAULT_LAYOUT_BUDGET: LayoutBudget = {
  maxScreens: 4,
  maxVerticalText: 0,
  maxAsciiParagraphs: 0,
  maxOverflowX: 1,
  minCellWidth: 60
}

/** 把实测结果按预算判成失败清单（空 = 通过）。 */
export function layoutQualityFailures(quality: LayoutQuality, budget: Partial<LayoutBudget> = {}): string[] {
  const limits = { ...DEFAULT_LAYOUT_BUDGET, ...budget }
  const failures: string[] = []
  if (quality.screens > limits.maxScreens) {
    failures.push('页面高度 ' + quality.pageHeight + 'px = ' + quality.screens + ' 屏 > 上限 ' + limits.maxScreens + ' 屏')
  }
  if (quality.overflowX > limits.maxOverflowX) {
    failures.push('横向滚动 scrollWidth-clientWidth=' + quality.overflowX + 'px > ' + limits.maxOverflowX)
  }
  if (quality.verticalTextElements.length > limits.maxVerticalText) {
    failures.push(
      '一字一行元素 ' + quality.verticalTextElements.length + ' 个（上限 ' + limits.maxVerticalText + '）：' +
        quality.verticalTextElements.slice(0, 5).map((hit) => hit.cls + '(' + hit.width + 'x' + hit.height + ', ' + hit.lines + ' 行)').join(' | ')
    )
  }
  if (quality.asciiParagraphs.length > limits.maxAsciiParagraphs) {
    failures.push(
      '正文长英文段落 ' + quality.asciiParagraphs.length + ' 段（上限 ' + limits.maxAsciiParagraphs + '）：' +
        quality.asciiParagraphs.slice(0, 3).join(' || ')
    )
  }
  if (quality.minCellTextWidth !== null && quality.minCellTextWidth < limits.minCellWidth) {
    failures.push('表格单元格文本最小宽度 ' + quality.minCellTextWidth + 'px < ' + limits.minCellWidth + 'px')
  }
  return failures
}
