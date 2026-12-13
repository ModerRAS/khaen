/**
 * 移动端「触控目标」判据（2026-12-13 验收 §5.2 的机器可读版本）。
 *
 * 背景：用户在手机上反馈「甚至点不了」。验收报告量到 `k-iconbtn` 34px、校准页数值输入
 * 19–21px、attrs 页勾选 13px —— 移动端可点区域远小于 44×44 的常用下限。
 *
 * 判据（本篇只做能自动判定的部分）：
 *   1) **命中区**（hit box）≥ min×min。命中区定义：
 *      - 元素自身的 border box；
 *      - 复选框/单选框：再并上关联 <label> 的盒（HTML 里点 label = 点它，这才是真实可点区域）；
 *      - 元素 ::before / ::after 若用绝对定位 + 负 inset 撑大命中区，也并进来；
 *   2) 只算**可见、未禁用**的控件（禁用控件点不动，不构成触控缺陷；但仍记录在 all 里）；
 *   3) 闭着的 <details> 内容不算可见（Chromium 仍给布局盒，会误报）；
 *   4) 页面高度一并记录（放大命中区不得把页面显著拉长 —— 报告里给改前/改后对比）。
 *
 * 不判的（由报告人工说明）：
 *   - 正文行内文字链接（display:inline 且父级是段落）：「点不中」不是目标尺寸问题，
 *     强行 min-height:44 会把正文拆散；
 *   - 视觉美观（命中区变大后有没有变丑）—— 主观项。
 */

export interface TouchTarget {
  /** button / input / select / textarea / link / checkbox / radio / range / switch / slider / other */
  kind: string
  tag: string
  /** 前 3 个类名，便于 grep 回溯。 */
  cls: string
  /** 可读文本（aria-label > title > textContent）。 */
  label: string
  /** 命中区（已并 label / ::before）。 */
  width: number
  height: number
  /** 元素自身 border box（对照用：::before 撑大时它可能更小）。 */
  ownWidth: number
  ownHeight: number
  /** 是否并入了 label / 伪元素。 */
  expandedBy: string
  display: string
  disabled: boolean
  /** 最近的 data-testid（若有），定位问题用。 */
  testid: string | null
}

export interface TouchReport {
  viewport: { width: number; height: number }
  /** .app-main 的滚动高度（与验收报告的「页高」同口径）。 */
  docHeight: number
  interactiveCount: number
  /** 全部可见控件（限 400 条，避免证据文件过大）。 */
  all: TouchTarget[]
  /** 命中区不足 min 的可见未禁用控件。 */
  undersized: TouchTarget[]
  /** 因行内文字链接而豁免的数量（只计数，附前 10 条样例）。 */
  inlineLinkExempt: number
  inlineLinkSample: Array<{ label: string; width: number; height: number }>
}

export interface TouchOptions {
  /** 判据下限（CSS px）。 */
  min?: number
  /** 量哪块：默认主内容区；底部面板/对话框传 '.k-sheet' 之类。 */
  root?: string
}

export function collectTouchTargets(options: TouchOptions = {}): TouchReport {
  const minPx = options.min ?? 44
  const rootSelector = options.root ?? '.app-main'
  const root = document.querySelector(rootSelector) ?? document.body
  const vw = window.innerWidth

  const describe = (el: Element): string => {
    const cls = typeof el.className === 'string' ? el.className : el.getAttribute('class') ?? ''
    return cls
      .split(/\s+/)
      .filter((part) => part.length > 0)
      .slice(0, 3)
      .join('.')
  }

  const labelOf = (el: Element): string => {
    const aria = el.getAttribute('aria-label')
    if (aria !== null && aria.length > 0) return aria.replace(/\s+/g, ' ').trim().slice(0, 60)
    const title = el.getAttribute('title')
    if (title !== null && title.length > 0) return title.replace(/\s+/g, ' ').trim().slice(0, 60)
    return (el.textContent ?? '').replace(/\s+/g, ' ').trim().slice(0, 60)
  }

  const inClosedDetails = (el: Element): boolean => el.closest('details:not([open])') !== null

  const isVisible = (el: Element): boolean => {
    if (inClosedDetails(el)) return false
    const rect = el.getBoundingClientRect()
    if (rect.width < 1 || rect.height < 1) return false
    const style = getComputedStyle(el)
    if (style.visibility === 'hidden' || style.display === 'none' || style.opacity === '0') return false
    if (style.pointerEvents === 'none') return false
    return true
  }

  const kindOf = (el: Element): string => {
    if (el instanceof HTMLInputElement) {
      if (el.type === 'checkbox') return 'checkbox'
      if (el.type === 'radio') return 'radio'
      if (el.type === 'range') return 'range'
      if (el.type === 'hidden') return 'hidden'
      return 'input'
    }
    if (el.tagName === 'SELECT') return 'select'
    if (el.tagName === 'TEXTAREA') return 'textarea'
    if (el instanceof HTMLAnchorElement) return 'link'
    const role = el.getAttribute('role')
    if (role === 'switch') return 'switch'
    if (role === 'slider') return 'slider'
    if (role === 'checkbox') return 'checkbox'
    if (role === 'radio') return 'radio'
    if (role === 'button' || el instanceof HTMLButtonElement) return 'button'
    return 'other'
  }

  /** 并上关联 <label> 的盒：复选框/单选框的真实可点区域就是它。 */
  const labelRectOf = (el: Element): DOMRect | null => {
    const control = el as HTMLInputElement
    if (!(control instanceof HTMLInputElement)) return null
    if (control.type !== 'checkbox' && control.type !== 'radio') return null
    const byClosest = el.closest('label')
    if (byClosest !== null) return byClosest.getBoundingClientRect()
    const id = control.id
    if (id.length > 0) {
      const byFor = document.querySelector('label[for="' + CSS.escape(id) + '"]')
      if (byFor !== null) return byFor.getBoundingClientRect()
    }
    return null
  }

  /** ::before / ::after 若绝对定位且负 inset，命中区比元素本身大。 */
  const pseudoRectOf = (el: Element, pseudo: string): DOMRect | null => {
    const style = getComputedStyle(el, pseudo)
    if (style.content === 'none' || style.content === '' || style.content === 'normal') return null
    if (style.position !== 'absolute') return null
    const own = getComputedStyle(el)
    if (own.position === 'static') return null
    const parse = (value: string): number | null => {
      if (value === 'auto' || value === '') return null
      const num = Number.parseFloat(value)
      return Number.isFinite(num) ? num : null
    }
    const rect = el.getBoundingClientRect()
    const top = parse(style.top)
    const right = parse(style.right)
    const bottom = parse(style.bottom)
    const left = parse(style.left)
    if (top === null && right === null && bottom === null && left === null) return null
    // 只关心「比元素更大」的伪元素：负 inset 等价为向外扩。
    const expandTop = top !== null && top < 0 ? -top : 0
    const expandLeft = left !== null && left < 0 ? -left : 0
    const expandBottom = bottom !== null && bottom < 0 ? -bottom : 0
    const expandRight = right !== null && right < 0 ? -right : 0
    if (expandTop + expandLeft + expandBottom + expandRight === 0) return null
    return new DOMRect(
      rect.left - expandLeft,
      rect.top - expandTop,
      rect.width + expandLeft + expandRight,
      rect.height + expandTop + expandBottom
    )
  }

  const union = (a: DOMRect, b: DOMRect | null): DOMRect => {
    if (b === null) return a
    const left = Math.min(a.left, b.left)
    const top = Math.min(a.top, b.top)
    const right = Math.max(a.right, b.right)
    const bottom = Math.max(a.bottom, b.bottom)
    return new DOMRect(left, top, right - left, bottom - top)
  }

  const INTERACTIVE =
    'button, input, select, textarea, a[href], [role="button"], [role="switch"], [role="slider"], [role="checkbox"], [role="radio"], [tabindex]:not([tabindex="-1"])'

  const all: TouchTarget[] = []
  const undersized: TouchTarget[] = []
  let inlineLinkExempt = 0
  const inlineLinkSample: Array<{ label: string; width: number; height: number }> = []

  for (const el of Array.from(root.querySelectorAll(INTERACTIVE))) {
    if (!isVisible(el)) continue
    const kind = kindOf(el)
    if (kind === 'hidden') continue
    const own = el.getBoundingClientRect()
    const style = getComputedStyle(el)
    const disabled =
      (el as HTMLButtonElement).disabled === true ||
      el.getAttribute('aria-disabled') === 'true' ||
      el.getAttribute('disabled') !== null

    let rect = own
    const expanded: string[] = []
    const labelRect = labelRectOf(el)
    if (labelRect !== null) {
      const before = rect.width * rect.height
      rect = union(rect, labelRect)
      if (rect.width * rect.height > before + 1) expanded.push('label')
    }
    for (const pseudo of ['::before', '::after']) {
      const pseudoRect = pseudoRectOf(el, pseudo)
      if (pseudoRect === null) continue
      const before = rect.width * rect.height
      rect = union(rect, pseudoRect)
      if (rect.width * rect.height > before + 1) expanded.push(pseudo)
    }

    // 正文里的行内文字链接不算触控目标（强行 44px 会把段落拆散）。
    const isInlineProseLink =
      kind === 'link' &&
      style.display === 'inline' &&
      el.closest('p, .hint, .aux-text, .k-small, .foot, li') !== null

    const record: TouchTarget = {
      kind,
      tag: el.tagName.toLowerCase(),
      cls: describe(el),
      label: labelOf(el),
      width: Math.round(rect.width),
      height: Math.round(rect.height),
      ownWidth: Math.round(own.width),
      ownHeight: Math.round(own.height),
      expandedBy: expanded.join('+'),
      display: style.display,
      disabled,
      testid: el.closest('[data-testid]')?.getAttribute('data-testid') ?? null
    }
    if (all.length < 400) all.push(record)

    if (isInlineProseLink) {
      inlineLinkExempt += 1
      if (inlineLinkSample.length < 10) {
        inlineLinkSample.push({ label: record.label, width: record.width, height: record.height })
      }
      continue
    }
    if (disabled) continue
    if (record.width < minPx || record.height < minPx) undersized.push(record)
  }

  const main = document.querySelector('.app-main')
  const docHeight = Math.round(main?.scrollHeight ?? document.body.scrollHeight)

  return {
    viewport: { width: vw, height: window.innerHeight },
    docHeight,
    interactiveCount: all.length,
    all,
    undersized,
    inlineLinkExempt,
    inlineLinkSample
  }
}
