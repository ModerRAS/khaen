/**
 * 外壳用户菜单的命令分发（AppShell 唯一的 @command 入口）。
 *
 * 为什么单独拆成纯函数：菜单项的 `command` 字符串与处理逻辑写在同一个 .vue 里时，
 * 两边漂移不会报错、也不会在测试里暴露——D-03 就是这样丢了「退出登录」
 * （模板发 command="logout"，handler 只认 'auth:logout'，落到函数末尾静默 return）。
 * 拆出来后：命令名与分发逻辑可以单测，AppShell 只负责把 deps 组装起来。
 *
 * 纪律：
 * - 未识别的命令返回 'ignored'（调用方不得静默吞掉用户动作——已知命令必须处理）；
 * - 退出登录同时接受 'auth:logout'（canonical）与 'logout'（旧模板/书签兼容），
 *   两个名字都指向同一段退出逻辑，避免再次出现「点了没反应」。
 */

/** 主题命令集合（与 composables/useTheme 的 ThemeMode 对齐）。 */
export type MenuThemeMode = 'system' | 'dark' | 'light'

/** 语言命令集合（与 i18n 的 Locale 对齐）。 */
export type MenuLocale = 'zh-CN' | 'en-US'

/** 退出登录命令（canonical 在前；旧名保留兼容）。 */
export const LOGOUT_COMMANDS = ['auth:logout', 'logout'] as const

/** 分发结果：测试与调用方都用它区分「处理了」与「未识别」。 */
export type MenuCommandResult = 'logout' | 'theme' | 'locale' | 'password' | 'ignored'

export interface MenuCommandDeps {
  /** 退出登录（清本地会话态 + 跳登录页）。 */
  signOut: () => void
  setThemeMode: (mode: MenuThemeMode) => void
  setLocale: (locale: MenuLocale) => void
  /** 跳到系统页的「修改密码」卡片。 */
  gotoPassword: () => void
}

function isLogoutCommand(command: string): boolean {
  return (LOGOUT_COMMANDS as readonly string[]).includes(command)
}

function themeModeOf(command: string): MenuThemeMode | null {
  if (command === 'theme:system') return 'system'
  if (command === 'theme:dark') return 'dark'
  if (command === 'theme:light') return 'light'
  return null
}

function localeOf(command: string): MenuLocale | null {
  if (command === 'locale:zh-CN') return 'zh-CN'
  if (command === 'locale:en-US') return 'en-US'
  return null
}

/**
 * 执行一条用户菜单命令。非字符串/空字符串一律 'ignored'（Element Plus 在无 command
 * 的 item 上会传 null，这不是错误）。
 */
export function dispatchMenuCommand(command: unknown, deps: MenuCommandDeps): MenuCommandResult {
  if (typeof command !== 'string' || command.length === 0) {
    return 'ignored'
  }
  if (isLogoutCommand(command)) {
    deps.signOut()
    return 'logout'
  }
  const theme = themeModeOf(command)
  if (theme !== null) {
    deps.setThemeMode(theme)
    return 'theme'
  }
  const locale = localeOf(command)
  if (locale !== null) {
    deps.setLocale(locale)
    return 'locale'
  }
  if (command === 'system:password') {
    deps.gotoPassword()
    return 'password'
  }
  return 'ignored'
}
