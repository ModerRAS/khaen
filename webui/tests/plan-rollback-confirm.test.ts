/**
 * T486 回归：方案页历史「回滚」单击只摆确认框，确认后才 POST /api/rollback + /api/commit。
 *
 * 背景：PlanView 的回滚会切回旧方案、引擎按新方案重配（可能短暂中断音频），
 * 旧实现 @click="rollbackTo(entry)" 一次点击直接创建草稿并 commit；而 T378/T402 的
 * 统一二次确认门已覆盖出声/解静音/引擎启停/更新回滚/重试回读。这里补上方案回滚。
 */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

import zhBase from '../src/i18n/zh-CN.ts'
import enBase from '../src/i18n/en-US.ts'
import zhConfirmGate from '../src/i18n/messages/confirmGate.zh-CN.ts'
import enConfirmGate from '../src/i18n/messages/confirmGate.en-US.ts'
import { planRollbackConfirm, type ConfirmTranslate } from '../src/components/common/confirmGate.ts'

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const PLAN = readFileSync(join(ROOT, 'src', 'views', 'PlanView.vue'), 'utf8')
const CJK = /[\u3000-\u303f\u3400-\u4dbf\u4e00-\u9fff\uff00-\uffef]/

function makeT(messages: Record<string, unknown>): ConfirmTranslate {
  return (key: string, params?: Record<string, unknown>): string => {
    let node: unknown = messages
    for (const part of key.split('.')) {
      if (node === null || typeof node !== 'object') return key
      node = (node as Record<string, unknown>)[part]
    }
    if (typeof node !== 'string') return key
    if (params === undefined) return node
    return node.replace(/\{(\w+)\}/g, (_m: string, name: string) => String(params[name] ?? ''))
  }
}
const tZh = makeT({ ...zhBase, ...zhConfirmGate } as Record<string, unknown>)
const tEn = makeT({ ...enBase, ...enConfirmGate } as Record<string, unknown>)

function functionBody(source: string, signature: string): string {
  const start = source.indexOf(signature)
  assert.notEqual(start, -1, '找不到 ' + signature)
  const braceStart = source.indexOf('{', start)
  assert.notEqual(braceStart, -1, signature + ' 没有函数体')
  let depth = 0
  for (let index = braceStart; index < source.length; index += 1) {
    const char = source[index]
    if (char === '{') depth += 1
    else if (char === '}') {
      depth -= 1
      if (depth === 0) return source.slice(start, index + 1)
    }
  }
  return assert.fail(signature + ' 函数体未闭合') as never
}

test('T486: 方案回滚确认文案写清版本、切回旧方案、历史保留与音频可能短暂中断（zh/en）', () => {
  const zh = planRollbackConfirm(tZh, { version: 3 })
  assert.match(zh.title, /v3/)
  assert.match(zh.message, /v3/)
  assert.match(zh.message, /历史/)
  assert.match(zh.message, /中断/)
  assert.match(zh.ok, /回滚/)
  assert.ok(!CJK.test(JSON.stringify(planRollbackConfirm(tEn, { version: 3 }))), 'en 文案不得含中文')
  const en = planRollbackConfirm(tEn, { version: 3 })
  assert.match(en.title, /v3/)
  assert.match(en.message, /history/i)
  assert.match(en.message, /interrupt/i)
})

test('T486: PlanView 回滚单击只摆确认框，确认回调才执行 rollbackTo', () => {
  assert.match(PLAN, /import ConfirmDialog from '@\/components\/common\/ConfirmDialog\.vue'/)
  assert.match(PLAN, /import \{ useConfirmGate \} from '@\/components\/common\/useConfirmGate'/)
  assert.match(PLAN, /import \{[^}]*planRollbackConfirm[^}]*\} from '@\/components\/common\/confirmGate'/)
  assert.match(PLAN, /} = useConfirmGate<PlanHistoryEntry>\(async \(entry\) => \{\s*await rollbackTo\(entry\)\s*\}\)/)
  const click = functionBody(PLAN, 'function requestRollback(')
  assert.ok(click.includes('askRollbackConfirm(planRollbackConfirm(t, { version: entry.version }), entry)'), '单击只摆回滚确认框')
  assert.ok(!click.includes('rollbackPlan') && !click.includes('commit('), '单击处理函数不得直接发写请求')
  assert.ok(!PLAN.includes('@click="rollbackTo(entry)"'), '模板不得直接绑定执行函数')
  assert.match(PLAN, /@click="requestRollback\(entry\)"/)
  assert.match(PLAN, /<ConfirmDialog[\s\S]*?:open="rollbackConfirm !== null"[\s\S]*?@confirm="approveRollbackConfirm"[\s\S]*?@cancel="cancelRollbackConfirm"/)
})
