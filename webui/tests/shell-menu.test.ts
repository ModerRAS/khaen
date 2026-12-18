import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import {
  LOGOUT_COMMANDS,
  dispatchMenuCommand,
  type MenuCommandDeps
} from '../src/components/shell/menuCommands.ts'

const HERE = dirname(fileURLToPath(import.meta.url))
const SHELL_SOURCE = readFileSync(resolve(HERE, '..', 'src', 'components', 'AppShell.vue'), 'utf8')

/**
 * D-03 回归：右上角用户菜单「退出登录」点了没反应。
 *
 * 现场：AppShell 模板发 command="logout"，onMenuCommand 只认 'auth:logout'，
 * 落到函数末尾静默 return（无请求、无跳转、无提示）。
 * 这组测试锁三件事：
 *  1. dispatchMenuCommand('auth:logout' | 'logout') 确实调用退出逻辑（点击 = 调退出）；
 *  2. 模板里每个 el-dropdown-item 的 command 都是分发器认得的值（命令名漂移立刻失败）；
 *  3. AppShell 真的把菜单事件接到了分发器上（不是留着旧 handler）。
 *  4. T439：分发器支持的每类用户菜单命令（主题 / 语言 / 修改密码 / 退出登录）都必须真有入口；
 *     menuCommands 能分发但模板漏渲染 = 功能不可达，用户找不到。
 */

interface Recorder {
  events: string[]
  deps: MenuCommandDeps
}

function makeRecorder(): Recorder {
  const events: string[] = []
  return {
    events,
    deps: {
      signOut: () => events.push('signOut'),
      setThemeMode: (mode) => events.push('theme:' + mode),
      setLocale: (locale) => events.push('locale:' + locale),
      gotoPassword: () => events.push('gotoPassword')
    }
  }
}

test('the logout command runs the sign-out logic (both names)', () => {
  for (const command of LOGOUT_COMMANDS) {
    const recorder = makeRecorder()
    const result = dispatchMenuCommand(command, recorder.deps)
    assert.equal(result, 'logout', command + ' must be routed as a logout command')
    assert.deepEqual(recorder.events, ['signOut'], command + ' must call signOut exactly once')
  }
})

test('theme, locale and password commands dispatch to their own handler', () => {
  const cases: Array<[string, string]> = [
    ['theme:system', 'theme:system'],
    ['theme:dark', 'theme:dark'],
    ['theme:light', 'theme:light'],
    ['locale:zh-CN', 'locale:zh-CN'],
    ['locale:en-US', 'locale:en-US'],
    ['system:password', 'gotoPassword']
  ]
  for (const [command, expected] of cases) {
    const recorder = makeRecorder()
    dispatchMenuCommand(command, recorder.deps)
    assert.deepEqual(recorder.events, [expected], command + ' must dispatch to ' + expected)
  }
})

test('unknown or empty commands are reported as ignored and do nothing', () => {
  for (const command of [null, undefined, 42, '', 'auth:logout:typo']) {
    const recorder = makeRecorder()
    assert.equal(dispatchMenuCommand(command, recorder.deps), 'ignored')
    assert.deepEqual(recorder.events, [])
  }
})

/** 模板里所有 el-dropdown-item 的 command 字面量（菜单 = 用户唯一能看到的外壳命令面）。 */
function menuCommandsInTemplate(source: string): string[] {
  const commands: string[] = []
  for (const match of source.matchAll(/<el-dropdown-item[^>]*\bcommand="([^"]+)"/g)) {
    commands.push(match[1])
  }
  return commands
}

test('every dropdown command in the shell template is handled by the dispatcher', () => {
  const commands = menuCommandsInTemplate(SHELL_SOURCE)
  assert.ok(commands.length >= 3, 'expected the user menu to keep its items, got ' + commands.length)
  assert.ok(
    commands.includes('auth:logout'),
    'the logout item must emit the canonical auth:logout command, got: ' + commands.join(', ')
  )
  for (const command of commands) {
    const recorder = makeRecorder()
    const result = dispatchMenuCommand(command, recorder.deps)
    assert.notEqual(result, 'ignored', 'menu command "' + command + '" has no handler (silent dead button)')
    assert.equal(recorder.events.length, 1, 'menu command "' + command + '" must trigger exactly one action')
  }
})

test('the user menu exposes all handled command families: theme, locale, password and logout', () => {
  const commands = menuCommandsInTemplate(SHELL_SOURCE)
  const expected = [
    'theme:system',
    'theme:dark',
    'theme:light',
    'locale:zh-CN',
    'locale:en-US',
    'system:password',
    'auth:logout'
  ]
  for (const command of expected) {
    assert.ok(commands.includes(command), 'user menu must expose ' + command + ', got: ' + commands.join(', '))
  }
  assert.equal(commands.length, expected.length, 'each handled menu command must appear exactly once: ' + commands.join(', '))
})

test('AppShell routes its dropdown event through dispatchMenuCommand', () => {
  assert.ok(
    SHELL_SOURCE.includes("from '@/components/shell/menuCommands'"),
    'AppShell must reuse the tested dispatcher instead of an inline command switch'
  )
  assert.ok(
    /@command="onMenuCommand"/.test(SHELL_SOURCE),
    'the dropdown must keep @command wired to the dispatcher handler'
  )
  assert.ok(
    SHELL_SOURCE.includes('await logout()'),
    'sign-out must actually call the session logout (POST /api/auth/logout)'
  )
  assert.ok(
    /router\.replace\(\{ name: 'login' \}\)/.test(SHELL_SOURCE),
    'sign-out must navigate to the login page'
  )
})
