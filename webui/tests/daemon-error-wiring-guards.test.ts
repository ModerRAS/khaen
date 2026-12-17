import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readdirSync, readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { dirname, join, relative } from 'node:path'

/**
 * 守卫：2026-12-13 WebUI 按钮审计里 B4 / B5 的**回归钉**。
 *
 * B4（读路径漏传共享 client）：`fetchChannelAttrs()` 的 client 参数默认是 `new ApiClient()`，
 * 那个实例没有 onUnauthorized/onForbidden —— 会话过期时**不会跳登录页**，页面只显示
 * 「加载失败：unauthorized」。所以读函数也必须显式传共享 `apiClient`。
 *
 * B5（错误提示吞掉 daemon message）：`cause instanceof ApiError ? cause.code : String(cause)`
 * 会把 daemon 的 `{code,message,details}` 压成裸 code（丢掉「哪个字段、范围多少」）。
 * 统一走 `formatDaemonError(cause)`（api/daemonError.ts）。
 *
 * 静态扫描而不是运行时断言：这两类缺陷都是"某一处漏传/漏写"，没有可注入的运行时切面。
 */
const here = dirname(fileURLToPath(import.meta.url))
const srcDir = join(here, '..', 'src')

function sourceFiles(): string[] {
  return readdirSync(srcDir, { recursive: true, encoding: 'utf8' })
    .map((name) => join(srcDir, name))
    .filter((path) => path.endsWith('.ts') || path.endsWith('.vue'))
}

function offenders(pattern: RegExp): string[] {
  const hits: string[] = []
  for (const path of sourceFiles()) {
    const lines = readFileSync(path, 'utf8').split('\n')
    lines.forEach((line, index) => {
      if (/^\s*(\*|\/\/|\/\*|<!--|-->)/.test(line)) return
      if (pattern.test(line)) {
        hits.push(relative(srcDir, path).replace(/\\/g, '/') + ':' + String(index + 1) + ' ' + line.trim())
      }
    })
  }
  return hits
}

test('B4: fetchChannelAttrs 调用点必须显式传共享 client（默认 client 不在 401 时跳登录）', () => {
  // 空参调用 = 落到 new ApiClient()：没有 onUnauthorized，会话过期只会显示「加载失败」。
  assert.deepEqual(offenders(/fetchChannelAttrs\(\s*\)/), [])
  // 通道属性页就是审计里唯一漏传的地方：钉住它传的是共享 apiClient。
  const editor = readFileSync(join(srcDir, 'components', 'channelAttrs', 'ChannelAttrsEditor.vue'), 'utf8')
  assert.match(editor, /fetchChannelAttrs\(apiClient\)/, 'ChannelAttrsEditor 必须把共享 apiClient 传给 fetchChannelAttrs')
})

test('B5: 错误提示不得把 daemon 错误压成裸 code（统一 formatDaemonError）', () => {
  const bareCode = offenders(/instanceof\s+ApiError\s*\?\s*[A-Za-z_$][A-Za-z0-9_$]*\.code\s*:/)
  assert.deepEqual(bareCode, [], '这些位置只显示裸 code，daemon message/details 被吞掉，应改用 formatDaemonError():\n' + bareCode.join('\n'))
})

test('B5b: 错误提示不得只显示 daemon message 而丢掉 code（统一 formatDaemonError）', () => {
  const messageOnly = offenders(/instanceof\s+ApiError\s*\?\s*[A-Za-z_$][A-Za-z0-9_$]*\.message\b/)
  assert.deepEqual(messageOnly, [], '这些位置只显示 daemon message，code/details 被吞掉，应改用 formatDaemonError():\n' + messageOnly.join('\n'))
})

test('B5c: views 不得用 instanceof Error ? x.message 吞掉 ApiError 的 code/details', () => {
  const viewDir = join(srcDir, 'views')
  const hits: string[] = []
  for (const name of readdirSync(viewDir, { encoding: 'utf8' })) {
    if (!name.endsWith('.vue')) continue
    const lines = readFileSync(join(viewDir, name), 'utf8').split('\n')
    lines.forEach((line, index) => {
      if (/^\s*(\*|\/\/|\/\*|<!--|-->)/.test(line)) return
      if (/instanceof\s+Error\s*\?\s*[A-Za-z_$][A-Za-z0-9_$]*\.message\b/.test(line)) {
        hits.push('views/' + name + ':' + String(index + 1) + ' ' + line.trim())
      }
    })
  }
  assert.deepEqual(hits, [], '这些位置是 ApiError 的子类 Error，只取 message 会吞掉 daemon code/details，应改用 formatDaemonError():\n' + hits.join('\n'))
})

test('B5d: FormatView 的 prepare/commit 失败必须用 controlErrorMessage 保留 daemon code/message（T407）', () => {
  const source = readFileSync(join(srcDir, 'views', 'FormatView.vue'), 'utf8')
  // store 的 prepare/commit 失败只把原因放进 controlState.error 并返回 null；若此处再 throw
  // 一句通用文案，toast 与顶栏「应用全部」都会丢掉 daemon 的 code+message。
  assert.match(source, /controlErrorMessage\(controlState\.error\) \?\? t\('formatPage\.apply\.prepareFailed'\)/)
  assert.match(source, /controlErrorMessage\(controlState\.error\) \?\? t\('formatPage\.apply\.commitFailed'\)/)
  assert.equal(source.includes("throw new Error(t('formatPage.apply.prepareFailed'))"), false, '不得再 throw 通用 prepareFailed')
  assert.equal(source.includes("throw new Error(t('formatPage.apply.commitFailed'))"), false, '不得再 throw 通用 commitFailed')
})

test('B5e: DevicesView 顶栏「应用全部」必须复用 applyPreset 的 daemon 原始失败原因（T408）', () => {
  const source = readFileSync(join(srcDir, 'views', 'DevicesView.vue'), 'utf8')
  // applyPreset() 失败时把详细原因放进 lastPresetFailure；pending 层的 apply 若仍 throw 通用
  // 「草稿未生效」，顶栏失败面板就只剩人话，丢掉步骤 + code · message。
  assert.match(source, /lastPresetFailure\.value = detail/)
  assert.match(source, /if \(!ok\) throw new Error\(lastPresetFailure\.value \?\? t\('devicesPage\.v2\.preset\.applyFailed'\)\)/)
  assert.equal(source.includes("if (!ok) throw new Error(t('devicesPage.v2.preset.applyFailed'))"), false, '不得再 throw 通用 applyFailed')
  assert.match(source, /lastPresetFailure\.value = readbackFailure/)
})

test('B5f: SystemView 切模式的配置阶段失败必须用 controlErrorMessage 保留 code/details（T409）', () => {
  const source = readFileSync(join(srcDir, 'views', 'SystemView.vue'), 'utf8')
  // controlState.error.detail 只有 daemon message，没有 code/details；旧写法把配置失败
  // 说成只剩人话（或裸 code），顶栏「最近一次应用」也一起丢 daemon 原文。
  assert.match(source, /reason: controlErrorMessage\(controlState\.error\) \?\? 'prepare'/)
  assert.match(source, /reason: controlErrorMessage\(controlState\.error\) \?\? 'commit'/)
  assert.equal(source.includes('controlState.error?.detail ?? controlState.error?.code'), false, '不得再只取 detail 或裸 code')
})

test('B5g: 旧校准页 / 系统加载失败 / 扬声器测试错误提示必须保留 daemon code（T410）', () => {
  const legacy = readFileSync(join(srcDir, 'views', 'CalibrationView.vue'), 'utf8')
  assert.equal(legacy.includes('result.error.detail ?? result.error.code'), false, '旧校准页不得用 detail ?? code 吞 code')
  assert.equal(legacy.includes('save.error.detail ?? save.error.code'), false, '旧校准页不得用 detail ?? code 吞 code')
  assert.ok((legacy.match(/errorReason\((?:result|save)\.error\)/g) ?? []).length >= 6, '旧校准页的失败提示应统一走 errorReason(code · detail)')
  const job = readFileSync(join(srcDir, 'components', 'calibration', 'JobResultPanel.vue'), 'utf8')
  assert.equal(job.includes('download.error.detail ?? download.error.code'), false, '产物下载失败不得用 detail ?? code 吞 code')
  assert.match(job, /formatDaemonErrorInfo\(\{ code: download\.error\.code, message: download\.error\.detail \?\? null, details: null \}\)/)
  const system = readFileSync(join(srcDir, 'views', 'SystemView.vue'), 'utf8')
  assert.equal(system.includes('err.detail ?? err.code'), false, '系统信息加载失败不得用 detail ?? code 吞 code')
  assert.match(system, /formatSystemErrorText\(err\)/)
  const speaker = readFileSync(join(srcDir, 'components', 'channelAttrs', 'SpeakerTestCard.vue'), 'utf8')
  assert.match(speaker, /function errorReasonWithCode\(error: AudioProfileErrorInfo\): string/)
  assert.equal(speaker.includes('error.reason ?? error.detail ?? error.code'), false, '扬声器测试不得丢掉 code')
  assert.equal(speaker.includes('error.detail ?? error.code'), false, '扬声器测试不得用 detail ?? code 吞 code')
})

test('B5h: 系统日志/重启/改密错误提示必须保留 daemon code（T411）', () => {
  const logsView = readFileSync(join(srcDir, 'views', 'SystemLogsView.vue'), 'utf8')
  assert.match(logsView, /formatSystemErrorText\(state\.error\)/)
  assert.equal(logsView.includes('state.error?.reason ?? state.error?.detail'), false, '日志页不得只取 reason/detail 吞 code')
  assert.match(logsView, /v-else-if="state\.phase === 'error'"[\s\S]{0,160}system\.logs\.errorTitle/, '日志页非 unavailable 的加载失败不得静默落到「没有日志行」')
  const panel = readFileSync(join(srcDir, 'components', 'system', 'SystemLogsPanel.vue'), 'utf8')
  assert.match(panel, /formatSystemErrorText\(state\.error\)/)
  assert.equal(panel.includes('state.error?.detail'), false, '日志面板不得只显示 detail 吞 code')
  assert.equal(panel.includes('state.error?.reason ?? state.error?.detail'), false, '日志面板不得只取 reason/detail 吞 code')
  const restart = readFileSync(join(srcDir, 'components', 'system', 'RestartCard.vue'), 'utf8')
  assert.match(restart, /formatSystemErrorText\(info\)/)
  assert.equal(restart.includes('info.reason ?? info.detail'), false, '重启卡不得只取 reason/detail 吞 code')
  const password = readFileSync(join(srcDir, 'components', 'system', 'PasswordChangeCard.vue'), 'utf8')
  assert.match(password, /formatDaemonErrorInfo\(\{ code: info\.rawCode \?\? null, message: info\.detail \?\? null, details: null \}\)/)
  assert.equal(password.includes("errorDetail.value = info.detail ?? ''"), false, '改密卡不得只取 detail 吞 rawCode')
})
