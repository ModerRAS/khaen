import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readdirSync, readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { dirname, join } from 'node:path'

/**
 * 守卫：`webui/src/api/**` 里的**写**接口（put/post/patch/delete）不得给 `client` 参数
 * 默认值 `new ApiClient()`。
 *
 * 为什么：默认构造的 ApiClient **不带 csrf token**，写请求会被 daemon 以 403 forbidden
 * 拒绝（用户看到的就是「CSRF 错误」）。2026-12-12 的 /volume 页面就是这么坏的：
 * `putVolumeDb(target)` 用了默认 client，静音开关一点就 403。
 * 结构上的修法是让写接口的 client 变成**必填**参数（类型检查即拦截），本测试再钉一遍。
 */
const here = dirname(fileURLToPath(import.meta.url))
const apiDir = join(here, '..', 'src', 'api')

const WRITE_FN = /export\s+async\s+function\s+(put|post|patch|delete|set|apply)[A-Za-z0-9_]*\s*\(/
const DEFAULT_CLIENT = /client\s*:\s*ApiClient\s*=\s*new\s+ApiClient\(\)/

test('api 写接口不得给 client 默认值（默认 client 没有 csrf，写请求必然 403）', () => {
  const offenders: string[] = []
  for (const name of readdirSync(apiDir)) {
    if (!name.endsWith('.ts')) continue
    const text = readFileSync(join(apiDir, name), 'utf8')
    const lines = text.split('\n')
    lines.forEach((line, index) => {
      if (!WRITE_FN.test(line)) return
      // 函数签名可能跨行：向后看 6 行内的 client 默认值
      const window = lines.slice(index, index + 7).join('\n')
      if (DEFAULT_CLIENT.test(window)) {
        offenders.push(`${name}:${index + 1} ${line.trim()}`)
      }
    })
  }
  assert.deepEqual(
    offenders,
    [],
    '这些写接口把 client 默认成了 new ApiClient()，调用方漏传就会 403 forbidden（CSRF）：\n' +
      offenders.join('\n')
  )
})
