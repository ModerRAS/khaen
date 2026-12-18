/**
 * 2026-12-13 验收修的**静态守护**：这几条都是"改回去不会报错、但用户会踩到"的回归。
 *
 * 对应验收报告（HANDOFF/20261213-khaen-webui-prototype-v2-acceptance）里的：
 *  - overview 故障原文被 ellipsis 截断 + status.* JSON 路径上屏；
 *  - 360 屏页头副标题 nowrap 截断；
 *  - /plan 结构页 7 列表格在手机上被压成一字一行；
 *  - 四步校准页缺回滚入口、失败只显示英文内部原因；
 *  - 内部任务号（R/C）与英文枚举（NOT_AVAILABLE）出现在用户可见文案里。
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

test('概览：故障原文允许换行（不能被 nowrap/ellipsis 截成一行）', () => {
  const view = read('src/views/OverviewView.vue')
  assert.ok(view.includes("'v--wrap': hasFault"), '故障值必须带可换行类（否则 daemon 原文被省略号吃掉）')
  const css = view.slice(view.indexOf('<style'))
  assert.ok(/\.v--wrap\s*\{[^}]*white-space:\s*normal/.test(css), '.v--wrap 必须覆盖 white-space: nowrap')
  assert.ok(/\.v--wrap\s*\{[^}]*text-overflow:\s*clip/.test(css), '.v--wrap 必须关掉 ellipsis')
})

test('概览：模板里不出现 status.* 这类内部 JSON 路径', () => {
  const view = read('src/views/OverviewView.vue')
  const template = view.slice(view.indexOf('<template>'), view.lastIndexOf('</template>'))
  assert.ok(!/status\.[a-z_]+\b/.test(template), '概览模板里不允许直接印 status.* 路径（用户看到的是人话来源）')
  const zh = read('src/i18n/messages/overviewV2.zh-CN.ts')
  assert.ok(!/src[A-Za-z]+: 'status\./.test(zh), '中文本地化里不允许把 status.* 当来源文案')
  assert.ok(zh.includes('srcInput:') && zh.includes('srcOutput:'), '输入/输出卡的来源行也要走 i18n')
})

test('360 屏：页头副标题允许折行（nowrap 会截断）', () => {
  const css = read('src/styles/v2.css')
  const idx = css.indexOf('.k-pagehead .sub')
  assert.ok(idx >= 0, 'v2.css 里应有 .k-pagehead .sub 规则')
  const narrow = css.slice(idx)
  assert.ok(/@media \(max-width: 767px\)[\s\S]*?\.k-pagehead \.sub\s*\{[^}]*white-space:\s*normal/.test(narrow),
    '窄屏必须给 .k-pagehead .sub 开 white-space: normal')
})

test('/plan 结构表：7 列宽表必须包在横向滚动容器里', () => {
  const view = read('src/views/PlanView.vue')
  const idx = view.indexOf('struct__table')
  assert.ok(idx >= 0, 'PlanView 应有 struct__table')
  const around = view.slice(Math.max(0, idx - 400), idx + 200)
  assert.ok(around.includes('k-scroll-x'), '结构表必须在 .k-scroll-x 里（否则 360 屏每列 ~23px 折成一字一行）')
  assert.ok(/\.struct__table\s*\{[^}]*min-width:\s*\d+px/.test(view), '结构表需要最小宽度，才能让滚动容器生效')
})

test('四步校准：第 4 步有回滚入口（daemon 的 rollback 端点一直被漏接）', () => {
  const view = read('src/views/CalibrationViewV2.vue')
  assert.ok(view.includes('c3-rollback'), '第 4 步必须有回滚按钮')
  assert.ok(view.includes('c3-rollback-receipt'), '回滚成功要有回执块')
  assert.ok(view.includes('c3-rollback-error'), '回滚失败要有原文块')
  const store = read('src/stores/calibV3.ts')
  assert.ok(store.includes('async function rollbackSolve'), 'store 必须有 rollbackSolve')
  assert.ok(store.includes("outcome.kind !== 'rolled_back'"), 'prepare/abort 回执不能被当成已回滚')
})

test('四步校准：失败行先给中文主句，daemon 原文只作第二行', () => {
  const view = read('src/views/CalibrationViewV2.vue')
  assert.ok(view.includes('CalibV3ErrorText'), '错误行必须用统一组件（主句 + 原文两段）')
  assert.ok(!/return error\.code \+ ' · ' \+ error\.detail/.test(view), 'errorLine 不允许再把 code · detail 当唯一文案')
  const helper = read('src/components/calibration/calibV3ErrorText.ts')
  assert.ok(helper.includes('calibrationErrorText'), '错误文案逻辑必须在可单测的纯函数里')
})

test('用户可见文案里不出现内部任务号与英文枚举前缀', () => {
  const zh = read('src/i18n/zh-CN.ts')
  const gapLine = zh.split('\n').find((line) => line.includes('gapTask:')) ?? ''
  assert.ok(!gapLine.includes('{task}'), '任务号占位符不能再出现在用户文案里：' + gapLine.trim())
  const restart = read('src/components/system/RestartCard.vue')
  assert.ok(!restart.includes('NOT_AVAILABLE ·'), 'system 页标题里不允许硬编码 NOT_AVAILABLE 前缀')
})
test('校准页：数值输入不能用 v-model + type="number"（模型会被 Vue 转成 number → .trim() 崩）', () => {
  // 实测缺陷：第 1 步「电平」输入框用 v-model + type="number"，Vue 3 对 type=number 会
  // looseToNumber，模型里是 number，而 buildMeasureRequest/parseLevelText 按字符串处理 →
  // 一填电平就 "text.trim is not a function"，整页渲染挂掉（E2E 抓到，用户点了没反应）。
  const v2 = read('src/views/CalibrationViewV2.vue')
  // 去掉注释后再断言，避免把说明文字当成代码。
  const code = v2.replace(/<!--[\s\S]*?-->/g, '').replace(/\/\*[\s\S]*?\*\//g, '')
  assert.ok(!/type="number"/.test(code), '四步校准页不允许出现 type="number" 输入框（会拿到 number 模型）')
  // 旧深链页 /calibration/legacy 的「电平」也踩过同一个坑（levelText.value.trim()）。
  const legacy = read('src/views/CalibrationView.vue')
  assert.ok(!/v-model="levelText"[^>]*type="number"/.test(legacy), '旧校准页电平输入也不能用 v-model + type=number')
})

test('校准页：换草稿（读取/新建/删除）必须同步复位「最大提升」字面草稿并清掉本地校验错误', () => {
  // T448 实测缺陷：非法输入 25 被保存前校验拦住后点「新建曲线」，模型 6→6 不触发 watcher，
  // 输入框停在 25、inline 错误与本地 error 块都残留；点「读取」另一条回执 12 dB 时输入框更新了，
  // 但本地 error 块仍显示旧错误。三条换草稿路径都必须显式按新模型回填文本并清 error。
  const view = read('src/views/CalibrationViewV2.vue')
  // 去掉注释后再定位，避免把说明文字当成代码。
  const code = view.replace(/<!--[\s\S]*?-->/g, '').replace(/\/\*[\s\S]*?\*\//g, '')
  const between = (start: string, end: string): string => {
    const a = code.indexOf(start)
    const b = code.indexOf(end, a + start.length)
    assert.ok(a >= 0 && b > a, `找不到代码区段 ${start} … ${end}`)
    return code.slice(a, b)
  }
  assert.ok(code.includes('DEFAULT_MAX_BOOST_DB') && code.includes('DEFAULT_MAX_BOOST_DB,'), '必须从 calibV3Curve 引入默认最大提升')
  const helper = between('function adoptMaxBoostText', 'watch(')
  assert.ok(helper.includes('maxBoostText.value = formatNumericText(value, 2)'), 'adoptMaxBoostText 必须回填字面草稿')
  assert.ok(helper.includes('curveLocalError.value = null'), 'adoptMaxBoostText 必须清掉本地校验错误')
  const load = between('async function loadCurve', 'function onIncludeSupersededChange')
  assert.ok(load.includes('adoptMaxBoostText(result.value.max_boost_db)'), '读取成功必须按回执 max_boost_db 回填并清错（同值回执 watcher 不会触发）')
  const del = between('async function deleteCurve', 'function newCurve')
  assert.ok(del.includes('if (result.ok) {'), '删除成功分支应存在')
  assert.ok(del.indexOf('if (result.ok) {') < del.indexOf('adoptMaxBoostText(DEFAULT_MAX_BOOST_DB)'), '删除成功后才复位字面草稿与错误')
  const fresh = between('function newCurve', 'function resetFlat')
  assert.ok(fresh.includes('calibV3Controller.newCurve()'), '新建仍由 store 重置曲线草稿')
  assert.ok(fresh.includes('adoptMaxBoostText(DEFAULT_MAX_BOOST_DB)'), '新建必须显式复位字面草稿并清错（模型同为 6 时 watcher 不触发）')
  const watcher = between('() => state.curve.maxBoostDb', 'async function saveCurve')
  assert.ok(watcher.includes('curveLocalError.value = null'), '模型驱动的 maxBoost 变化也要清掉旧本地错误')
})
