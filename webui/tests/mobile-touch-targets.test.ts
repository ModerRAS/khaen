/**
 * 移动端触控目标（2026-12-13 WebUI 验收 §5.2 未修项）的**静态守护**。
 *
 * 真几何验证在 e2e/tests/acceptance-v2-touch.spec.ts（412×915 / 360×880 两种手机视口、
 * 11 页 + 校准四步 + 路由手机编辑器/底部面板，逐个控件量 boundingBox）。
 * 本文件只钉住「规则本身还在、且只在窄屏生效」—— e2e 不在 npm test 里，回归得靠这里。
 *
 * 为什么要钉：
 *   1) 触控层写在 styles/v2.css 末尾的 @media (max-width: 767px) 里，删一条声明不会报错，
 *      但手机上那个控件就又点不中了；
 *   2) 桌面端不许被放大命中区影响（布局会变丑），所以规则必须在移动端媒体查询内；
 *   3) 「用 transform: scale() 假装放大」或「盒子仍 32、只加 ::before」这类做法会让
 *      boundingBox 与真实命中区分家，验收就失明了 —— 直接禁掉。
 */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { dirname, join } from 'node:path'

const HERE = dirname(fileURLToPath(import.meta.url))
const WEBUI = join(HERE, '..')

function read(relativePath: string): string {
  return readFileSync(join(WEBUI, relativePath), 'utf8')
}

/** 取出 styles/v2.css 末尾的移动端触控层（从标记注释后的 @media 块到文件结尾）。 */
function touchLayer(): string {
  const css = read('src/styles/v2.css')
  const marker = '移动端触控目标'
  const start = css.indexOf(marker)
  assert.notEqual(start, -1, 'styles/v2.css 缺少「移动端触控目标」段')
  // 从注释后面那个媒体查询开始截：注释本身（含说明文字）不该进入声明检查。
  const media = css.indexOf('@media (max-width: 767px)', start)
  assert.notEqual(media, -1, '「移动端触控目标」段缺少 @media (max-width: 767px)')
  return css.slice(media)
}

test('触控目标 token：--khaen-touch-min = 44px（移动端下限）', () => {
  const tokens = read('src/styles/tokens.css')
  assert.match(tokens, /--khaen-touch-min:\s*44px;/, 'tokens.css 缺少 --khaen-touch-min: 44px')
})

test('触控层只在窄屏（max-width: 767px）生效，桌面端不许被放大', () => {
  const layer = touchLayer()
  const media = /@media\s*\(max-width:\s*767px\)/.exec(layer)
  assert.equal(media?.index, 0, '触控层的每一条规则都必须包在 @media (max-width: 767px) 里（桌面布局不许被撑大）')
  // 触控层里第一个媒体查询之后的规则都在里面；这里只确认没有 min-width 的反向媒体查询把桌面也带进来。
  assert.equal(/@media\s*\(min-width/.test(layer), false, '触控层里不允许出现 min-width 媒体查询（会在桌面生效）')
})

test('图标圆钮：盒子 44×44，34px 的圆环改由伪元素画（视觉尺寸不变）', () => {
  const layer = touchLayer()
  const rule = /\.k-iconbtn\s*\{([^}]*)\}/.exec(layer)
  assert.notEqual(rule, null, '缺少 .k-iconbtn 的移动端规则')
  const body = rule?.[1] ?? ''
  for (const declaration of ['width: var(--khaen-touch-min)', 'height: var(--khaen-touch-min)']) {
    assert.ok(body.includes(declaration), '.k-iconbtn 移动端规则缺少 ' + declaration)
  }
  assert.ok(/\.k-iconbtn::before\s*\{[^}]*inset:\s*5px/.test(layer), '.k-iconbtn 缺少 34px 圆环伪元素（inset: 5px）')
})

test('表单控件/按钮/滑杆/勾选/面板关闭键都抬到 44', () => {
  const layer = touchLayer()
  const needles: Array<[string, RegExp]> = [
    ['文本/数字/下拉输入', /:where\([\s\S]*?textarea[\s\S]*?\)[^{]*\{[^}]*min-height:\s*var\(--khaen-touch-min\)/],
    ['小按钮（.k-btn--sm/.k-chip/.k-tab）', /\.k-btn--sm,[\s\S]*?min-height:\s*var\(--khaen-touch-min\)/],
    ['勾选框整行 label', /label:has\([^)]*input\[type='checkbox'\][\s\S]*?min-height:\s*var\(--khaen-touch-min\)/],
    ['滑杆', /input\[type='range'\][\s\S]*?min-height:\s*var\(--khaen-touch-min\)/],
    ['底部面板关闭键', /\.k-sheet__close\s*\{[^}]*width:\s*var\(--khaen-touch-min\)/],
    ['抽屉导航项', /\.nav-item,[\s\S]*?min-height:\s*var\(--khaen-touch-min\)/],
    ['Element Plus 输入/下拉壳', /\.el-input__wrapper,[\s\S]*?min-height:\s*var\(--khaen-touch-min\)/],
    ['抽屉/主区按钮兜底', /\.app-main button,[\s\S]*?min-height:\s*var\(--khaen-touch-min\)/],
    ['表格行内操作', /\.k-table \.k-btn[\s\S]*?min-width:\s*var\(--khaen-touch-min\)/]
  ]
  for (const [label, pattern] of needles) {
    assert.match(layer, pattern, '触控层缺少「' + label + '」的 44px 规则')
  }
})

test('不许用 scale() 假装放大命中区（boundingBox 会与真实命中区分家）', () => {
  // 注释里会写这条规则的说明，先剥注释再查声明。
  const layer = touchLayer().replace(/\/\*[\s\S]*?\*\//g, '')
  assert.equal(/transform:\s*scale\(/.test(layer), false, '触控层里出现 transform: scale()：命中区没有被真的放大')
})

test('路由手机编辑器的视图切换按钮是 44（原先 40）', () => {
  const source = read('src/components/routing/RoutingMobileEditor.vue')
  const rule = /\.rmob-seg__btn\s*\{([^}]*)\}/.exec(source)
  assert.notEqual(rule, null, 'RoutingMobileEditor 缺少 .rmob-seg__btn 规则')
  assert.ok((rule?.[1] ?? '').includes('min-height: var(--khaen-touch-min)'), '.rmob-seg__btn 必须是 44 高')
})

test('验收用 E2E 存在且跑两种手机视口（回归入口不能被删）', () => {
  const spec = readFileSync(join(WEBUI, '..', 'e2e', 'tests', 'acceptance-v2-touch.spec.ts'), 'utf8')
  assert.ok(spec.includes("412x915") && spec.includes("360x880"), '触控 E2E 缺少 412×915 / 360×880 两种视口')
  assert.ok(spec.includes('accept-touch-targets'), '触控 E2E 缺少 accept-touch-targets 用例')
  assert.ok(spec.includes('BASELINE_HEIGHTS'), '触控 E2E 缺少页高基线（无法判断「不能显著变长」）')
})
