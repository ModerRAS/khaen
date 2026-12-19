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

test('求解页：服务端失败原文只显示一份（不重复本地主句），换组/换曲线/换工程必须清掉旧错误与结果', () => {
  const view = read('src/views/CalibrationViewV2.vue')
  const solve = view.slice(
    view.indexOf('const solveLocalError'),
    view.indexOf('/* ------------------------------------------------------- 第 4 步应用')
  )
  assert.ok(!view.includes('solveSubmitError'), '不得再引入第二个错误块：store.jobError 已由 CalibV3ErrorText 显示原文')
  assert.ok(solve.includes('function clearSolveFeedback(): void {'), '必须有一个统一清本地错误的函数')
  const clear = solve.slice(solve.indexOf('function clearSolveFeedback'), solve.indexOf('const solveCheck'))
  assert.ok(clear.includes('solveLocalError.value = null'), 'clearSolveFeedback 必须清本地校验错误')
  const start = solve.slice(solve.indexOf('async function startSolve'), solve.indexOf('async function cancelSolve'))
  assert.ok(start.includes('else if (state.solve.jobError === null)'),
    '只有 store 没记录服务端错误时，才由本地兜底显示；服务端/网络失败交给统一 jobError 块，否则同错显示两遍')
  assert.ok(start.indexOf('state.solve.jobError === null') < start.indexOf('solveLocalError.value = errorLine(result.error)'),
    '本地兜底 errorLine 必须位于 jobError 判空分支内')
  const cancel = solve.slice(solve.indexOf('async function cancelSolve'), solve.indexOf('function clearSolve(): void'))
  assert.ok(cancel.includes('else if (state.solve.jobError === null)'), '取消失败同样不能在 store 已记录 jobError 时重复显示')
  assert.ok(solve.includes('watch([() => state.solve.group, () => state.solve.curveId, () => state.project]'),
    '换组/换曲线/换工程时必须清旧本地求解错误')
  const onGroup = solve.slice(solve.indexOf('function onSolveGroupChange'), solve.indexOf('function onSolveCurveChange'))
  assert.ok(onGroup.includes('clearSolveFeedback()'), '换求解组必须清旧错误')
  const onCurve = solve.slice(solve.indexOf('function onSolveCurveChange'), solve.indexOf('// store 自动同步'))
  assert.ok(onCurve.includes('clearSolveFeedback()'), '换求解曲线必须清旧错误')
  const project = view.slice(view.indexOf('function onProjectChange'), view.indexOf('/* ------------------------------------------------------------ 第 1 步测量'))
  assert.ok(project.includes('calibV3Controller.clearSolve()'), '换工程提交后必须清掉旧工程的求解结果/错误（非活动 job 时）')
  assert.ok(solve.includes('attemptSelection'), '请求在途时用户换了选择，旧失败响应必须被丢弃')
  const store = read('src/stores/calibV3.ts')
  const helper = store.slice(store.indexOf('function clearSolveOutcomeForDraftChange'), store.indexOf('/** 用后端组/曲线同步求解选择'))
  assert.ok(helper.includes('if (state.solve.group === previousGroup && state.solve.curveId === previousCurveId) return'),
    '选择未变时不得无故清掉求解结果')
  assert.ok(helper.includes('if (solveIsActive()) return'), '活动 job 的结果/轮询不能因为换下拉被清掉')
  assert.ok(helper.includes('clearSolveResult()') && helper.includes("state.solve.phase = 'idle'"),
    '非活动 job 换选择必须清空旧 job/错误/方案并回到 idle')
  const setGroup = store.slice(store.indexOf('function setSolveGroup'), store.indexOf('function setSolveCurve'))
  assert.ok(setGroup.includes('clearSolveOutcomeForDraftChange(previousGroup, previousCurveId)'), 'setSolveGroup 必须清旧结果')
  const setCurve = store.slice(store.indexOf('function setSolveCurve'), store.indexOf('function readbackVersion'))
  assert.ok(setCurve.includes('clearSolveOutcomeForDraftChange(previousGroup, previousCurveId)'), 'setSolveCurve 必须清旧结果')
  const sync = store.slice(store.indexOf('function syncSolveSelection'), store.indexOf('function setSolveGroup'))
  assert.ok(sync.includes('clearSolveOutcomeForDraftChange(previousGroup, previousCurveId)'), 'syncSolveSelection 自动改选时也必须清旧结果')
})

test('测量页：服务端失败只在 store 无 jobError 时本地兜底；新尝试/改草稿清旧错且不重复显示', () => {
  const view = read('src/views/CalibrationViewV2.vue').replace(/<!--[\s\S]*?-->/g, '').replace(/\/\*[\s\S]*?\*\//g, '')
  const between = (start: string, end: string): string => {
    const a = view.indexOf(start)
    const b = view.indexOf(end, a + start.length)
    assert.ok(a >= 0 && b > a, `找不到代码区段 ${start} … ${end}`)
    return view.slice(a, b)
  }
  const start = between('async function startMeasure', 'async function cancelMeasure')
  assert.ok(start.includes('calibV3Controller.startMeasurement()'), '开始测量必须由 store 统一校验/请求')
  assert.ok(!start.includes('measureCheck.value'), '开始测量不得在视图重复守卫（否则旧 jobError 不会被 store 开头清掉）')
  assert.ok(start.includes('state.measure.jobError === null'), '服务端/网络失败已写入 store.jobError 时不得再写本地主句')
  assert.ok(start.indexOf('state.measure.jobError === null') < start.indexOf('localMeasureError.value = localGuardText(result.error)'), '本地兜底必须在 jobError 判空分支内')
  const cancel = between('async function cancelMeasure', 'function clearMeasure')
  assert.ok(cancel.includes('localMeasureError.value = null'), '每次取消尝试开头必须清掉上次本地错误')
  assert.ok(cancel.includes('!result.ok && state.measure.jobError === null'), '取消失败同样只在 store 无 jobError 时本地兜底')
  assert.ok(cancel.indexOf('state.measure.jobError === null') < cancel.indexOf('localMeasureError.value = localGuardText(result.error)'), 'cancel 本地兜底必须在 jobError 判空分支内')
  const clear = between('function clearMeasure', 'watch(')
  assert.ok(clear.includes('calibV3Controller.clearMeasurement()'), '清空结果仍必须清 store 测量状态')
  const watcherAt = view.indexOf('watch(\n  () => [')
  assert.ok(watcherAt >= 0, '找不到测量草稿 watch')
  const watcher = view.slice(watcherAt, watcherAt + 1600)
  assert.ok(watcher.includes('localMeasureError.value = null'), '改测量草稿必须清本地错误')
  assert.ok(watcher.includes('Object.values(state.channelLevelsText)') || watcher.includes('state.channelLevelsText'), '逐通道电平变化也要触发清理')
  assert.ok(watcher.includes('if (!measureActive.value) calibV3Controller.clearMeasureError()'), '非活动 job 时改草稿必须清 store.jobError（活动 job 的错误保留）')
  const store = read('src/stores/calibV3.ts').replace(/\/\*[\s\S]*?\*\//g, '')
  const startIdx = store.indexOf('async function startMeasurement')
  const clearAtStart = store.indexOf('state.measure.jobError = null', startIdx)
  const firstStartGuard = store.indexOf('if (state.measure.starting)', startIdx)
  assert.ok(clearAtStart >= 0 && clearAtStart < firstStartGuard, 'startMeasurement 必须在任何守卫之前先清旧 jobError')
  const cancelIdx = store.indexOf('async function cancelMeasurement')
  const clearAtCancel = store.indexOf('state.measure.jobError = null', cancelIdx)
  const cancelNoJob = store.indexOf('if (jobId === null', cancelIdx)
  assert.ok(clearAtCancel >= 0 && clearAtCancel < cancelNoJob, 'cancelMeasurement 必须在守卫/请求之前先清旧 jobError')
  const clearFn = store.slice(store.indexOf('function clearMeasureError'), store.indexOf('function clearMeasureError') + 140)
  assert.ok(clearFn.includes('state.measure.jobError = null'), 'clearMeasureError 必须清请求错误')
  assert.ok(!clearFn.includes('state.measure.job ='), 'clearMeasureError 不得清当前 job 事实')
  assert.ok(/return \{[\s\S]*?clearMeasureError,/.test(store), 'controller 必须导出 clearMeasureError 供视图调用')
})

test('第 4 步：重新应用/回滚后旧 apply/rollback 回执与旧回滚失败必须清掉（T453）', () => {
  const store = read('src/stores/calibV3.ts')
  const applySolve = store.slice(store.indexOf('async function applySolve('), store.indexOf('async function applyRawSolve('))
  const rawApply = store.slice(store.indexOf('async function applyRawSolve('), store.indexOf('async function rollbackSolve('))
  const rollback = store.slice(store.indexOf('async function rollbackSolve('), store.indexOf('function resolveCompareGroup('))
  for (const [name, body] of [['applySolve', applySolve], ['applyRawSolve', rawApply]] as const) {
    assert.ok(body.includes('state.solve.rollbackReceipt = null'), name + ' 必须在大功告成前清掉上一轮回滚回执（成功后不能挂旧已回滚回执）')
    assert.ok(body.includes('state.solve.rollbackFailure = null'), name + ' 必须清掉上一轮回滚失败（新回执旁不能挂旧失败）')
    assert.ok(body.indexOf('state.solve.applying = true') < body.indexOf('state.solve.rollbackReceipt = null'), name + ' 必须在真正开始新一轮应用时清旧回滚状态')
  }
  assert.ok(rollback.includes('state.solve.mergedReceipt = null'), 'rollbackSolve 成功后必须清掉旧 mergedReceipt（不能同时显示已应用旧回执与已回滚）')
  assert.ok(rollback.indexOf('state.solve.mergedReceipt = null') < rollback.indexOf('return { ok: true, value: receipt }'), '清 mergedReceipt 必须在回滚成功返回前')
})

test('第 4 步：raw apply 失败不得抹掉仍在生效的合并应用（T454）', () => {
  const store = read('src/stores/calibV3.ts')
  const rawApply = store.slice(store.indexOf('async function applyRawSolve('), store.indexOf('async function rollbackSolve('))
  const requestAt = rawApply.indexOf('await deps.api.applyJob(job.id)')
  const clearMergedAt = rawApply.indexOf('state.solve.mergedReceipt = null')
  assert.ok(requestAt >= 0, 'raw apply 必须调用 deps.api.applyJob')
  assert.ok(clearMergedAt > requestAt, 'T454：mergedReceipt 只能在 raw apply 成功拿到回执后清，请求前/失败路径不得清')
  assert.ok(!rawApply.includes('state.solve.applied = false'), 'T454：raw 失败不得把仍生效的合并应用写成未应用（否则回滚入口被误关）')
  assert.ok(rawApply.includes('state.solve.applied = true'), 'raw apply 成功仍必须标为已应用')
})

test('第 3 步：收到 daemon detail 必须清掉上一轮读取失败的旧 solve.jobError（T456）', () => {
  const store = read('src/stores/calibV3.ts')
  const sync = store.slice(store.indexOf('function applySolveDetail('), store.indexOf('function stopSolvePolling('))
  const clearAt = sync.indexOf('state.solve.jobError = null')
  assert.ok(clearAt >= 0, 'applySolveDetail 必须清掉旧 solve.jobError（刷新/轮询成功后不能继续挂着旧读取错误）')
  assert.ok(clearAt < sync.indexOf('state.solve.job = job'), '必须先清旧错，再写入这次读到的 daemon 事实')
  const poll = store.slice(store.indexOf('async function pollSolveOnce('), store.indexOf('function startSolvePolling('))
  const refresh = store.slice(store.indexOf('async function refreshSolveJob('), store.indexOf('function clearSolve('))
  for (const [name, body] of [['pollSolveOnce', poll], ['refreshSolveJob', refresh]] as const) {
    assert.ok(body.includes('applySolveDetail(detail)'), name + ' 收到 detail 必须走统一的 applySolveDetail（清旧 jobError 才能生效）')
  }
})

test('第 3 步：轮询读失败只有致命错误才停，其余保持 running 并继续重试（T457）', () => {
  const store = read('src/stores/calibV3.ts')
  const poll = store.slice(store.indexOf('async function pollSolveOnce('), store.indexOf('function startSolvePolling('))
  const catchAt = poll.indexOf('} catch (error) {')
  assert.ok(catchAt >= 0, '找不到 pollSolveOnce 的 catch')
  const catchBody = poll.slice(catchAt)
  assert.ok(catchBody.includes("info.category === 'not_found'") && catchBody.includes("info.category === 'unauthorized'") && catchBody.includes("info.category === 'not_wired'"), '只有 not_found / unauthorized / not_wired 才允许停止轮询')
  assert.ok(catchBody.includes('scheduleSolveNext(jobId)'), '瞬时读取失败必须继续排下一次读取')
  assert.ok(catchBody.includes('return') && catchBody.indexOf('stopSolvePolling()') < catchBody.indexOf('return'), '致命分支才 stopSolvePolling 并返回')
  const view = read('src/views/CalibrationViewV2.vue')
  assert.ok(view.includes("v-if=\"state.solve.job?.status === 'failed'\" class=\"k-small k-dim\">{{ t('calibV3.step3.jobFailedHint') }}"), '「求解失败」提示只能由 daemon 的 job.status=failed 触发，不能由读取失败相位触发')
  assert.ok(!view.includes("v-if=\"state.solve.phase === 'failed'\" class=\"k-small k-dim\">{{ t('calibV3.step3.jobFailedHint') }}"), '读取失败不得显示成后台求解失败')
  assert.ok(view.includes('const solveLiveStatus = (): boolean =>'), '取消/活动判定必须区分仍在轮询与陈旧 running 快照')
  assert.ok(view.includes('const solveActive = computed(() => state.solve.polling || state.solve.starting || solveLiveStatus())'), 'solveActive 必须走 phase-aware 的 solveLiveStatus')
})
