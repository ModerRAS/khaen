import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readdirSync, readFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

/**
 * 守卫：两处「点了没用 / 看不出原因」的接线缺陷（2026-12-13 WebUI 端到端巡检）。
 *
 * 1) 方案页「在新标签打开历史」旧实现是 `window.open('/api/plan/history')`：
 *    那是浏览器裸 GET，绕过 api/client.ts —— 没有 401 → 登录跳转、没有错误体解析，
 *    会话过期时新标签页摊开一坨 `{"error":{"code":"unauthorized"}}` 原始 JSON。
 *    现在必须走 apiClient.getRaw（同源唯一出口）。
 * 2) 音量页静音开关旧禁用条件是 `!available || busy || muted === null`：
 *    `available` 表示「主音量 dB 可读」，与静音状态是两条独立回读字段；
 *    dB 读不到时静音开关被连带禁掉（点不动、也没有原因），属于「按钮禁用条件错」。
 */
const here = dirname(fileURLToPath(import.meta.url))
const ROOT = resolve(here, '..')
const SRC = join(ROOT, 'src')

function walk(dir: string, out: string[] = []): string[] {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = join(dir, entry.name)
    if (entry.isDirectory()) walk(full, out)
    else if (/\.(ts|vue)$/.test(entry.name)) out.push(full)
  }
  return out
}

const PLAN_SOURCE = readFileSync(join(SRC, 'views', 'PlanView.vue'), 'utf8')
const VOLUME_SOURCE = readFileSync(join(SRC, 'views', 'VolumeView.vue'), 'utf8')

test('没有任何视图/组件用 window.open 打裸 /api 路径（必须走 apiClient）', () => {
  const offenders: string[] = []
  for (const file of walk(SRC)) {
    const text = readFileSync(file, 'utf8')
    for (const match of text.matchAll(/window\.open\(\s*['"`]\/api\//g)) {
      offenders.push(file.slice(SRC.length + 1) + ' -> ' + match[0])
    }
  }
  assert.deepEqual(
    offenders,
    [],
    '这些地方绕过 api/client.ts 直接开 /api 链接（没有 401 跳转、没有错误体解析）：\n' + offenders.join('\n')
  )
})

test('方案页「打开历史原文」通过 apiClient.getRaw 取数，失败显示 daemon 原文', () => {
  assert.ok(
    PLAN_SOURCE.includes("client.getRaw('/api/plan/history')"),
    'PlanView must fetch the raw history through apiClient.getRaw'
  )
  assert.ok(!PLAN_SOURCE.includes("window.open('/api/plan/history'"), 'the bare window.open path must be gone')
  assert.ok(
    PLAN_SOURCE.includes('planV2.openHistoryFailed'),
    'a failed raw-history fetch must surface the daemon error text, not a silent no-op'
  )
  assert.ok(
    PLAN_SOURCE.includes('planV2.openHistoryBlocked'),
    'a blocked popup must be explained instead of doing nothing'
  )
  // 反例：window.open(..., 'noopener') 在 Chromium 下返回 null（实测），句柄丢了就变成「开个空白页什么也没做」。
  // 必须先拿句柄、再手动 win.opener = null。
  const start = PLAN_SOURCE.indexOf('async function openHistoryRaw')
  assert.ok(start > 0, 'openHistoryRaw must exist')
  const openHistory = PLAN_SOURCE.slice(start, start + 2000)
  assert.ok(!/window\.open\([^)]*'noopener'/.test(openHistory), "openHistoryRaw must not pass 'noopener' to window.open (the handle would be null)")
  assert.ok(openHistory.includes('win.opener = null'), 'openHistoryRaw must sever the opener reference manually instead')
})

test('方案页错误条不再用「未知: …」前缀，改用专用键包 daemon 原文', () => {
  // 旧写法：{{ t('planV2.unknown') }}: {{ error }} —— daemon 明明给了 code+message，却先被标成「未知」。
  assert.ok(!/\{\{\s*t\('planV2\.unknown'\)\s*\}\}\s*:/.test(PLAN_SOURCE), 'no "unknown:" prefix on error lines')
  assert.ok(PLAN_SOURCE.includes("t('planV2.historyLoadFailed',"), 'history load failure must use its own key with {reason}')
  assert.ok(PLAN_SOURCE.includes("t('planV2.structLoadFailed',"), 'structure load failure must use its own key with {reason}')
})

test('新增的 planV2 键在 zh-CN / en-US 两个分片里都存在', () => {
  const zh = readFileSync(join(SRC, 'i18n', 'messages', 'planV2.zh-CN.ts'), 'utf8')
  const en = readFileSync(join(SRC, 'i18n', 'messages', 'planV2.en-US.ts'), 'utf8')
  for (const key of ['historyLoadFailed', 'structLoadFailed', 'openHistoryBlocked', 'openHistoryFailed']) {
    assert.ok(new RegExp('\\b' + key + '\\s*:').test(zh), 'zh-CN missing ' + key)
    assert.ok(new RegExp('\\b' + key + '\\s*:').test(en), 'en-US missing ' + key)
  }
})

test('音量页静音开关的禁用条件与「dB 可读」解耦（只看 busy 与 muted 是否已知）', () => {
  const switchBlock = VOLUME_SOURCE.slice(VOLUME_SOURCE.indexOf(':model-value="muted === true"'))
  const disabled = switchBlock.slice(0, switchBlock.indexOf('@change'))
  assert.ok(disabled.includes(':disabled="busy || muted === null"'), 'mute switch must be disabled only while busy or when muted is unknown')
  assert.ok(!disabled.includes('!available'), 'mute switch must not be gated on the dB readback availability')
  // 处理函数自身的门禁同理：只要 muted 已知就能切。
  const toggle = VOLUME_SOURCE.slice(VOLUME_SOURCE.indexOf('async function toggleMute'))
  assert.ok(toggle.slice(0, 400).includes('muted.value === null'), 'toggleMute must still refuse when muted is unknown')
  assert.ok(!toggle.slice(0, 400).includes('available.value'), 'toggleMute must not depend on the dB readback')
})
