/**
 * WebUI 布局/消息「静态守护」单测（T323）。
 *
 * 为什么要有这一层：CSS 与 vue-i18n 消息字符串的错**不会**被 vue-tsc 和逻辑单测发现，
 * 只有真实浏览器会炸（例：消息里的裸 \@ 让 vue-i18n 运行时编译抛 SyntaxError → /aes67 整页白屏）。
 * 这里把几条必须一直成立的规则钉成断言；真正的几何验证在 e2e/（Playwright，13 视口 × 11 页）。
 */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync, readdirSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { dirname, join } from 'node:path'

const HERE = dirname(fileURLToPath(import.meta.url))
const WEBUI = join(HERE, '..')

function read(relativePath: string): string {
  return readFileSync(join(WEBUI, relativePath), 'utf8')
}

interface CssRule {
  selector: string
  body: string
}

/** 抽平铺 CSS 规则（够用：只关心 .class/带 :where 的单层规则，不解析嵌套）。 */
function cssRules(source: string): CssRule[] {
  const rules: CssRule[] = []
  // 先去掉注释，否则选择器里会混进注释文本
  const pattern = /([^{}]+)\{([^{}]*)\}/g
  const stripped = source.replace(/\/\*[\s\S]*?\*\//g, '')
  let match: RegExpExecArray | null
  while ((match = pattern.exec(stripped)) !== null) {
    rules.push({ selector: match[1].trim().replace(/\s+/g, ' '), body: match[2].replace(/\s+/g, ' ') })
  }
  return rules
}

function findRule(rules: CssRule[], needle: string, declaration: string): CssRule | undefined {
  return rules.find((rule) => rule.selector.includes(needle) && rule.body.includes(declaration))
}

/* ---------------------------------------------------------------- 全局防御 */

test('全局 CSS：表单控件 border-box + 宽度上限 + 可收缩', () => {
  const rules = cssRules(read('src/styles/main.css'))
  const block = rules.find((rule) => rule.selector.includes('input:not([type=') && rule.selector.includes('textarea'))
  assert.notEqual(block, undefined, 'main.css 缺少「表单控件宽度」全局规则')
  for (const declaration of ['box-sizing: border-box', 'width: 100%', 'max-width: 100%', 'min-width: 0']) {
    assert.ok(block?.body.includes(declaration), '全局表单控件规则缺少 ' + declaration)
  }
  // 勾选框/文件框/滑块不能被拉成 100% 宽
  assert.ok(block?.selector.includes(":not([type='checkbox'])"), '全局表单控件规则必须排除 checkbox')
  assert.ok(block?.selector.includes(":not([type='file'])"), '全局表单控件规则必须排除 file')
})

test('全局 CSS：flex/grid 子项允许收缩（min-width: 0）', () => {
  const rules = cssRules(read('src/styles/main.css'))
  const block = findRule(rules, '.k-row', 'min-width: 0')
  assert.notEqual(block, undefined, 'main.css 缺少 flex 子项 min-width: 0 规则')
  for (const container of ['.k-between', '.k-chips', '.k-pagehead', '.actions']) {
    assert.ok(block?.selector.includes(container), 'flex 子项收缩规则缺少容器 ' + container)
  }
})

test('全局 CSS：卡片/分区/矩阵滚动区都有宽度上限', () => {
  const rules = cssRules(read('src/styles/main.css'))
  const block = findRule(rules, '.k-card', 'max-width: 100%')
  assert.notEqual(block, undefined, 'main.css 缺少卡片 max-width: 100%')
  assert.ok(block?.selector.includes('section'), '宽度上限规则应覆盖 section')
  assert.ok(block?.selector.includes('.k-mx-wrap'), '宽度上限规则应覆盖 .k-mx-wrap')
})

test('全局 CSS：长串可断行、按钮行换行、宽表滚动容器', () => {
  const rules = cssRules(read('src/styles/main.css'))
  assert.notEqual(
    rules.find((rule) => rule.body.includes('overflow-wrap: anywhere') && rule.selector.includes('.k-mono')),
    undefined,
    'main.css 缺少长串（sha256/文件名/IP）可断行规则'
  )
  assert.notEqual(
    findRule(rules, '.k-table td', 'overflow-wrap: break-word'),
    undefined,
    'main.css 缺少表格单元格断行规则'
  )
  assert.notEqual(
    rules.find((rule) => rule.selector.includes('.actions') && rule.body.includes('flex-wrap: wrap')),
    undefined,
    'main.css 缺少按钮行换行规则'
  )
  const scroll = rules.find((rule) => rule.body.includes('overflow-x: auto') && rule.selector.includes('.k-scroll-x'))
  assert.notEqual(scroll, undefined, 'main.css 缺少宽表滚动容器 .k-scroll-x')
})

/* ---------------------------------------------------------------- 路由矩阵 */

test('路由矩阵：translateX(--pin) 顶列 hack 已删除（那会把行标题推到格子上）', () => {
  const source = read('src/views/RoutingView.vue')
  for (const forbidden of ['translateX(var(--pin', "setProperty('--pin'", '--pin,', 'onMatrixScroll']) {
    assert.equal(source.includes(forbidden), false, 'RoutingView.vue 仍残留钉列 hack：' + forbidden)
  }
})

test('路由矩阵：行标题列 / 角格是真 sticky 且必须有实心底色', () => {
  const rules = cssRules(read('src/styles/v2.css'))
  for (const selector of ['.k-mx td.rh', '.k-mx th.corner']) {
    const block = rules.find((rule) => rule.selector === selector || rule.selector.startsWith(selector + ','))
    assert.notEqual(block, undefined, 'v2.css 缺少 ' + selector + ' 规则')
    assert.ok(block?.body.includes('position: sticky'), selector + ' 必须是 position: sticky')
    assert.ok(block?.body.includes('left: 0'), selector + ' 必须 left: 0')
    assert.ok(block?.body.includes('z-index'), selector + ' 必须有 z-index（否则会被表头/格子盖住）')
    assert.ok(
      /background:\s*var\(--khaen-(tile|panel|panel-hover)\)/.test(block?.body ?? ''),
      selector + ' 必须是实心底色（透明底会让格子透出来）'
    )
  }
})

test('路由矩阵：横跨整表的分组行用 .gpin 钉住内容（td 本身钉不住）', () => {
  assert.ok(read('src/views/RoutingView.vue').includes('class="gpin"'), 'RoutingView 缺少分组行 .gpin 包裹')
  const rules = cssRules(read('src/styles/v2.css'))
  const block = rules.find((rule) => rule.selector.includes('.k-mx tr.grow .gpin'))
  assert.notEqual(block, undefined, 'v2.css 缺少 .gpin 规则')
  assert.ok(block?.body.includes('position: sticky') && block?.body.includes('left: 0'), '.gpin 必须 sticky left: 0')
})

/* ---------------------------------------------------------------- 侧栏 */

test('折叠侧栏：宽度跟随 64px 轨道，且自身 min-width: 0（否则盖住主内容）', () => {
  const rules = cssRules(read('src/styles/v2.css'))
  const base = rules.find((rule) => rule.selector === '.app-sidebar' && rule.body.includes('min-width: 0'))
  assert.notEqual(base, undefined, 'v2.css 缺少 .app-sidebar 规则')
  assert.ok(base?.body.includes('min-width: 0'), '.app-sidebar 必须 min-width: 0')
  const collapsed = rules.find((rule) => rule.selector === '.app-shell--collapsed .app-sidebar')
  assert.notEqual(collapsed, undefined, 'v2.css 缺少 .app-shell--collapsed .app-sidebar 规则')
  assert.ok(collapsed?.body.includes('width: var(--khaen-sidebar-w-collapsed)'), '折叠侧栏必须收窄到 64px 轨道')
})

/* ---------------------------------------------------------------- 校准页 */

test('校准页：长逗号列表（中心频率）是 2 行 textarea，不是会撑宽的 input', () => {
  const source = read('src/views/CalibrationView.vue')
  assert.equal(/<input[^>]*v-model="centersText"/.test(source), false, 'centersText 仍然是 input（会按内容撑宽）')
  const textarea = source.match(/<textarea[\s\S]*?v-model="centersText"[\s\S]*?\/>/)
  assert.notEqual(textarea, null, 'CalibrationView 缺少 centersText 的 textarea')
  assert.ok(textarea?.[0].includes('rows="2"'), 'centersText textarea 必须 rows="2"')
  assert.ok(source.includes('.field.wide textarea'), 'CalibrationView 缺少 .field.wide textarea 宽度规则')
})

/* ---------------------------------------------------------------- 设备页 */

test('设备页：初始值取 daemon 真值，不预置 5.1.4 预设', () => {
  const source = read('src/views/DevicesView.vue')
  assert.ok(source.includes('daemonProfile('), 'DevicesView 必须用 daemonProfile() 取真值')
  assert.equal(source.includes("applyLayoutPreset(profile, '5.1.4')"), false, 'DevicesView 仍在首帧套用 5.1.4 预设')
  assert.equal(source.includes("ref<string | null>('5.1.4')"), false, 'DevicesView 仍把 5.1.4 当默认选中项')
  assert.ok(source.includes('emptyDraftState()'), 'DevicesView 必须用空草稿初始化')
})

/* ---------------------------------------------------------------- i18n 消息 */

/** 收集所有 i18n 消息字面量（单引号字符串，行首 key: '...' 形式）。 */
function messageLiterals(): Array<{ file: string; line: number; key: string; value: string }> {
  const root = join(WEBUI, 'src', 'i18n')
  const files = [
    { file: join(root, 'zh-CN.ts'), label: 'src/i18n/zh-CN.ts' },
    { file: join(root, 'en-US.ts'), label: 'src/i18n/en-US.ts' },
    ...readdirSync(join(root, 'messages'))
      .filter((name) => name.endsWith('.ts'))
      .map((name) => ({ file: join(root, 'messages', name), label: 'src/i18n/messages/' + name }))
  ]
  const literals: Array<{ file: string; line: number; key: string; value: string }> = []
  for (const entry of files) {
    readFileSync(entry.file, 'utf8')
      .split(/\r?\n/)
      .forEach((text, index) => {
        const match = text.match(/^\s*([A-Za-z0-9_]+):\s*'((?:[^'\\\\]|\\\\.)*)'/)
        if (match === null) return
        literals.push({
          file: entry.label,
          line: index + 1,
          key: match[1],
          value: match[2].replace(/\\\\(['"\\\\])/g, '$1')
        })
      })
  }
  return literals
}

test('i18n 消息里没有裸 @ 或未转义 |（vue-i18n 运行时抛 SyntaxError → 整页白屏）', () => {
  const offenders = messageLiterals().filter((item) => {
    const bare = item.value.replace(/\{'@'\}/g, '')
    return bare.includes('@') || /\|/.test(item.value)
  })
  assert.deepEqual(
    offenders.map((item) => item.file + ':' + item.line + ' ' + item.key + ' = ' + item.value),
    [],
    '这些消息含 vue-i18n 特殊字符（@ 链接消息 / | 复数分隔），必须写成 {\'@\'} 之类'
  )
})

test('i18n 消息插值大括号成对', () => {
  const offenders = messageLiterals().filter((item) => {
    const opens = (item.value.match(/\{/g) ?? []).length
    const closes = (item.value.match(/\}/g) ?? []).length
    return opens !== closes
  })
  assert.deepEqual(offenders.map((item) => item.file + ':' + item.line + ' ' + item.key), [])
})
