/**
 * 逐页布局判据（D-031 的机器可读版本），在浏览器里跑。
 *
 * 判据（与 HANDOFF 里 D-031 一致，只做**能自动判定**的部分）：
 *   1) 文档级不横向滚动：scrollWidth <= clientWidth + 1；
 *   2) 控件不被裁切：可交互元素（button/input/select/a[href]/[role=button]）的矩形四边都在视口内
 *      （左 >= -1 且 右 <= innerWidth + 1），或有横向滚动容器祖先（用户能滚到就不算坏）；
 *   3) 触控目标够大：可交互元素高度 >= 24px（移动端 28px），否则记 smallTarget；
 *   4) 关键文本不被 ellipsis 吃掉：text-overflow:ellipsis 且 scrollWidth > clientWidth + 1 的元素记 truncated；
 *   5) 命中自身：控件中心点 elementFromPoint 必须是它自己或后代（被别的层压住 = 点不到）。
 *
 * 注意：这里只报"客观可判"的东西；"一屏多短"这类主观项由报告里的人工判定给。
 */

export interface LayoutOffender {
  tag: string
  cls: string
  text: string
  left: number
  right: number
  width: number
}

export interface LayoutReport {
  viewport: { width: number; height: number }
  doc: { scrollWidth: number; clientWidth: number; scrollHeight: number; scrollsHorizontally: boolean }
  offenders: LayoutOffender[]
  truncated: Array<{ tag: string; cls: string; text: string; scrollWidth: number; clientWidth: number }>
  smallTargets: Array<{ tag: string; cls: string; text: string; height: number }>
  covered: Array<{ tag: string; cls: string; text: string; hit: string }>
  interactiveCount: number
  h1: string
  /** 首屏可见的控件数（top < viewport height）。 */
  firstScreenInteractive: number
}

export function collectLayout(selectorForRoot = '.app-main'): LayoutReport {
  const vw = window.innerWidth
  const vh = window.innerHeight
  const root = document.querySelector(selectorForRoot) ?? document.body

  const describe = (el: Element): string => {
    const cls = typeof el.className === 'string' ? el.className : el.getAttribute('class') ?? ''
    return cls
      .split(/\s+/)
      .filter((part) => part.length > 0)
      .slice(0, 3)
      .join('.')
  }
  const textOf = (el: Element): string => (el.textContent ?? '').replace(/\s+/g, ' ').trim().slice(0, 60)

  /** 折叠 <details> 里的内容不算可见（Chromium 仍给它布局盒，会误判成「被 summary 压住」）。 */
  const inClosedDetails = (el: Element): boolean => el.closest('details:not([open])') !== null

  const isVisible = (el: Element): boolean => {
    if (inClosedDetails(el)) return false
    const rect = el.getBoundingClientRect()
    if (rect.width < 1 || rect.height < 1) return false
    const style = getComputedStyle(el)
    if (style.visibility === 'hidden' || style.display === 'none' || style.opacity === '0') return false
    return true
  }

  /** 有没有横向滚动容器祖先（有 = 用户能滚到，不算"被裁掉"）。 */
  const inScrollX = (el: Element): boolean => {
    let node: Element | null = el.parentElement
    while (node !== null && node !== document.documentElement) {
      const style = getComputedStyle(node)
      if (/(auto|scroll)/.test(style.overflowX)) return true
      node = node.parentElement
    }
    return false
  }

  const INTERACTIVE = 'button, input, select, textarea, a[href], [role="button"], [tabindex]:not([tabindex="-1"])'
  const interactive = Array.from(root.querySelectorAll(INTERACTIVE)).filter(isVisible)

  const offenders: LayoutOffender[] = []
  const smallTargets: LayoutReport['smallTargets'] = []
  const covered: LayoutReport['covered'] = []
  let firstScreenInteractive = 0

  for (const el of interactive) {
    const rect = el.getBoundingClientRect()
    if (rect.top < vh) firstScreenInteractive += 1
    const style = getComputedStyle(el)
    const disabled = (el as HTMLButtonElement).disabled === true || el.getAttribute('aria-disabled') === 'true'
    if (rect.height < 24 && !disabled && style.display !== 'inline') {
      smallTargets.push({ tag: el.tagName.toLowerCase(), cls: describe(el), text: textOf(el), height: Math.round(rect.height) })
    }
    if ((rect.right > vw + 1 || rect.left < -1) && !inScrollX(el)) {
      offenders.push({
        tag: el.tagName.toLowerCase(),
        cls: describe(el),
        text: textOf(el),
        left: Math.round(rect.left),
        right: Math.round(rect.right),
        width: Math.round(rect.width)
      })
      continue
    }
    // 命中自身（只在完全可见的元素上测；滚动到视口外的不测）
    const cx = Math.round(rect.left + rect.width / 2)
    const cy = Math.round(rect.top + rect.height / 2)
    if (cx > 0 && cx < vw && cy > 0 && cy < vh && !disabled) {
      const hit = document.elementFromPoint(cx, cy)
      if (hit !== null && hit !== el && !el.contains(hit) && !hit.closest('label')?.contains(el)) {
        covered.push({
          tag: el.tagName.toLowerCase(),
          cls: describe(el),
          text: textOf(el),
          hit: hit.tagName.toLowerCase() + '.' + describe(hit)
        })
      }
    }
  }

  const truncated: LayoutReport['truncated'] = []
  for (const el of Array.from(root.querySelectorAll('*')).slice(0, 4000)) {
    const style = getComputedStyle(el)
    if (style.textOverflow !== 'ellipsis' || style.overflowX === 'visible') continue
    if (el.scrollWidth > el.clientWidth + 1 && el.clientWidth > 0) {
      truncated.push({
        tag: el.tagName.toLowerCase(),
        cls: describe(el),
        text: textOf(el),
        scrollWidth: el.scrollWidth,
        clientWidth: el.clientWidth
      })
    }
  }

  const docEl = document.documentElement
  const h1 = document.querySelector('h1')?.textContent?.replace(/\s+/g, ' ').trim() ?? ''

  return {
    viewport: { width: vw, height: vh },
    doc: {
      scrollWidth: docEl.scrollWidth,
      clientWidth: docEl.clientWidth,
      scrollHeight: Math.round(root.scrollHeight),
      scrollsHorizontally: docEl.scrollWidth > docEl.clientWidth + 1
    },
    offenders: offenders.slice(0, 20),
    truncated: truncated.slice(0, 20),
    smallTargets: smallTargets.slice(0, 20),
    covered: covered.slice(0, 20),
    interactiveCount: interactive.length,
    h1,
    firstScreenInteractive
  }
}
