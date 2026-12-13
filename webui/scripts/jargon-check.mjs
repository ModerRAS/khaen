#!/usr/bin/env node
/**
 * 用户可见文案「去开发术语」防回归检查（jargon-check）。
 *
 * 背景：界面上的开发话术（daemon / rt-host / prepare+commit / sha256 / graph_id …）被用户
 * 明确点名要求清掉。全量扫 i18n 是错的——诊断详情里（原始回执、sha256 列、graph_id、
 * journalctl 行）就该出现技术词。所以本脚本只扫**用户可见表面**：
 *   1. 导航 label + 每个页面的 title / subtitle / hint（从源码自动推导，新增页面自动覆盖）；
 *   2. 在线页面的命名空间里，key 最后一段像 /title|sub|hint|note|desc|label|empty|.../ 的；
 *   3. scripts/jargon-surface-keys.mjs 里手工列出的按钮/空态/成功提示。
 * 诊断页（/system、/system/logs）与诊断详情 key 不在扫描范围内，见 docs 与本仓库任务报告。
 *
 * 用法：
 *   node scripts/jargon-check.mjs            # 门禁：有命中即非零退出
 *   node scripts/jargon-check.mjs --list     # 打印扫描集合（调试用）
 *   node scripts/jargon-check.mjs --self-test# 自检：确认词表能抓到样本
 * 退出码：0 = 通过；1 = 命中开发术语；2 = 脚本自身错误。
 */
import { readdirSync, readFileSync, statSync } from 'node:fs'
import { dirname, join, relative, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import ts from 'typescript'
import { surfaceKeys as curatedSurfaceKeys } from './jargon-surface-keys.mjs'

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const I18N_DIR = join(ROOT, 'src', 'i18n')
const PARTS_DIR = join(I18N_DIR, 'messages')
const LOCALES = ['zh-CN', 'en-US']
const BASE_FILES = { 'zh-CN': 'zh-CN.ts', 'en-US': 'en-US.ts' }
const ROUTER_FILE = join(ROOT, 'src', 'router', 'index.ts')

/* ------------------------------------------------------------------ 词表 */
/**
 * locales 省略 = 中英都禁（daemon / rt-host / sha256 是任何语言界面上的开发话术）；
 * 只禁中文 = 英文界面里该词是正常产品词（plan / prepare / commit / host / payload type
 * 在英文 AES67 语境里是行业术语，不在此列）。
 */
const TERMS = [
  { name: 'daemon', re: /\bdaemon\b/i, hint: '后台服务' },
  { name: 'rt-host', re: /rt[-_ ]?host/i, hint: '实时音频引擎' },
  { name: 'ABI', re: /\bABI\b/, hint: '内部版本' },
  { name: 'manifest', re: /\bmanifest\b/i, hint: '清单' },
  { name: 'sha256', re: /sha-?256/i, hint: '校验值' },
  { name: 'fingerprint', re: /\bfingerprint\b|指纹/i, hint: '校验值' },
  { name: 'schema', re: /\bschema\b/i, hint: '数据格式' },
  { name: 'dump', re: /\bdump\b/i, hint: '导出/快照' },
  { name: 'journalctl', re: /journalctl|\bjournal\b/i, hint: '系统日志' },
  { name: 'PID', re: /\bPID\b/, hint: '进程号' },
  { name: 'socket', re: /\bsocket\b/i, hint: '连接' },
  { name: 'endpoint', re: /\bendpoint\b|端点/i, hint: '接口' },
  { name: 'API', re: /\bAPI\b|\/api\//, hint: '接口调用' },
  { name: 'payload', re: /\bpayload\b|payload_/i, hint: '数据类型', locales: ['zh-CN'] },
  { name: 'token', re: /\btoken\b|令牌/i, hint: '凭据', locales: ['zh-CN'] },
  { name: 'prepare', re: /\bprepare\b/i, hint: '准备', locales: ['zh-CN'] },
  { name: 'commit', re: /\bcommit\b/i, hint: '生效/提交', locales: ['zh-CN'] },
  { name: 'abort', re: /\babort\b/i, hint: '丢弃', locales: ['zh-CN'] },
  { name: 'graph', re: /\bgraph\b|graph_/i, hint: '方案' },
  { name: 'idempotent', re: /幂等|\bidempotent\b/i, hint: '重复提交结果相同' },
  { name: 'hot-reconfig', re: /热重配/, hint: '重新应用' },
  { name: 'control-plane', re: /控制面|数据面/, hint: '直接说设备/后台' },
  { name: 'JSON', re: /\bJSON\b/, hint: '原始数据', locales: ['zh-CN'] },
  { name: 'null', re: /\bnull\b|\bundefined\b/i, hint: '未知', locales: ['zh-CN'] },
  { name: 'host', re: /\bhost\b/i, hint: '设备', locales: ['zh-CN'] }
]

/** 在线页面命名空间（诊断页 sysV2 / logsV2 故意不在内：那是技术细节页）。 */
const LIVE_PAGE_NAMESPACES = new Set([
  'nav', 'navGroup', 'app', 'shell', 'topbar', 'theme', 'common', 'login',
  'overviewV2', 'planV2', 'volumeV2', 'aes67Page', 'attrsPage', 'attrsPanel',
  'devicesPage', 'formatPage', 'routingV2', 'calibV3', 'calibV2', 'calibrationEdit',
  'motu', 'update', 'pending', 'changeList', 'speakerRole', 'ui',
  'fault', 'control', 'overview', 'speakerTestUi'
])

/** key 最后一段属于「标题/说明/按钮」类 → 视为用户可见表面。 */
const SURFACE_SUFFIX = /(title|subtitle|sub|hint|hints|note|desc|label|labels|placeholder|empty|button|btn|action|actions|tab|item|tip|help|banner|toast|msg|message|failed|fixed)$/i

const errors = []
const notes = []

/* ------------------------------------------------------------ 消息解析 */

function messageFiles() {
  const files = new Map(LOCALES.map((locale) => [locale, [join(I18N_DIR, BASE_FILES[locale])]]))
  for (const name of readdirSync(PARTS_DIR)) {
    if (!name.endsWith('.ts')) continue
    const match = /^(.+)\.(zh-CN|en-US)\.ts$/.exec(name)
    if (!match) continue
    files.get(match[2]).push(join(PARTS_DIR, name))
  }
  return files
}

function parseFile(filePath) {
  const text = readFileSync(filePath, 'utf8')
  const source = ts.createSourceFile(filePath, text, ts.ScriptTarget.Latest, true, ts.ScriptKind.TS)
  let root = null
  source.forEachChild((node) => {
    if (ts.isExportAssignment(node) && node.isExportEquals !== true) root = node.expression
  })
  if (root && ts.isIdentifier(root)) {
    const name = root.text
    source.forEachChild((node) => {
      if (!ts.isVariableStatement(node)) return
      for (const declaration of node.declarationList.declarations) {
        if (ts.isIdentifier(declaration.name) && declaration.name.text === name && declaration.initializer) {
          root = declaration.initializer
        }
      }
    })
  }
  const entries = new Map()
  if (!root || !ts.isObjectLiteralExpression(root)) return entries
  const walk = (object, prefix) => {
    for (const property of object.properties) {
      if (!ts.isPropertyAssignment(property)) continue
      if (!ts.isIdentifier(property.name) && !ts.isStringLiteral(property.name)) continue
      const key = prefix ? prefix + '.' + property.name.text : property.name.text
      const value = property.initializer
      if (ts.isObjectLiteralExpression(value)) { walk(value, key); continue }
      if (ts.isStringLiteral(value) || ts.isNoSubstitutionTemplateLiteral(value)) entries.set(key, value.text)
    }
  }
  walk(root, '')
  return entries
}

function loadMessages() {
  const files = messageFiles()
  const messages = new Map()
  for (const locale of LOCALES) {
    const merged = new Map()
    for (const filePath of files.get(locale)) {
      for (const [key, value] of parseFile(filePath)) merged.set(key, value)
    }
    messages.set(locale, merged)
  }
  return messages
}

/* ------------------------------------------------------- 表面 key 推导 */

function walkSourceFiles(dir, predicate) {
  const out = []
  const stack = [dir]
  while (stack.length > 0) {
    const current = stack.pop()
    for (const name of readdirSync(current)) {
      const full = join(current, name)
      if (statSync(full).isDirectory()) { stack.push(full); continue }
      if (predicate(full)) out.push(full)
    }
  }
  return out.sort()
}

function deriveSurfaceKeys(messages) {
  const found = new Map()
  const zh = messages.get('zh-CN')

  let routerSource = ''
  try {
    routerSource = readFileSync(ROUTER_FILE, 'utf8')
  } catch {
    errors.push('src/router/index.ts 不可读，无法推导导航文案')
  }
  for (const match of routerSource.matchAll(/(?:titleKey|labelKey):\s*'([^']+)'/g)) {
    found.set(match[1], 'router')
  }

  for (const file of walkSourceFiles(join(ROOT, 'src'), (f) => f.endsWith('.vue'))) {
    const text = readFileSync(file, 'utf8')
    for (const match of text.matchAll(/(?:title-key|subtitle-key|hint-key)="([^"]+)"/g)) {
      found.set(match[1], relative(ROOT, file).replace(/\\/g, '/'))
    }
    // view 内联页头：class="k-pagehead" 到 </header> 之间的 t('...') 都是页面标题/说明/页头操作。
    for (const block of text.matchAll(/class="k-pagehead"[\s\S]{0,1500}?<\/header>/g)) {
      for (const call of block[0].matchAll(/\bt\(\s*'([A-Za-z][\w.]*)'/g)) {
        found.set(call[1], relative(ROOT, file).replace(/\\/g, '/'))
      }
    }
  }

  const surface = new Map()
  for (const [key, origin] of found) {
    if (zh.has(key)) surface.set(key, origin)
  }
  return surface
}

/* ------------------------------------------------------------------ 主流程 */

const messages = loadMessages()
const surface = deriveSurfaceKeys(messages)

for (const key of curatedSurfaceKeys) {
  if (!messages.get('zh-CN').has(key)) {
    errors.push('jargon-surface-keys.mjs 列了不存在的 key: ' + key)
    continue
  }
  if (!surface.has(key)) surface.set(key, 'curated')
}

for (const key of messages.get('zh-CN').keys()) {
  const namespace = key.split('.')[0]
  if (!LIVE_PAGE_NAMESPACES.has(namespace)) continue
  const last = key.split('.').pop() ?? ''
  if (!SURFACE_SUFFIX.test(last)) continue
  if (!surface.has(key)) surface.set(key, 'rule:' + namespace)
}

const hits = []
function scan(key, locale) {
  const value = messages.get(locale).get(key)
  if (value === undefined) return
  for (const term of TERMS) {
    if (term.locales !== undefined && !term.locales.includes(locale)) continue
    if (!term.re.test(value)) continue
    hits.push({ key, locale, term: term.name, hint: term.hint, value })
  }
}

const selfTest = process.argv.includes('--self-test')
if (selfTest) {
  const samples = ['daemon 未上报', 'rt-host 未启动', 'sha256 不一致', 'prepare 草稿', '热重配不可用']
  for (const sample of samples) {
    const caught = TERMS.some((term) => term.re.test(sample))
    if (!caught) errors.push('self-test: 词表漏抓样本 ' + JSON.stringify(sample))
  }
  const clean = '已保存，尚未生效'
  if (TERMS.some((term) => term.re.test(clean))) errors.push('self-test: 误报正常人话 ' + JSON.stringify(clean))
}

if (process.argv.includes('--list')) {
  for (const [key, origin] of [...surface.entries()].sort()) console.log(key + '\t' + origin)
  console.log('surface keys: ' + surface.size)
  process.exit(errors.length > 0 ? 1 : 0)
}

for (const key of surface.keys()) {
  for (const locale of LOCALES) scan(key, locale)
}

notes.push('surface keys scanned: ' + surface.size + ' × locales ' + LOCALES.join('/') + ' (' + surface.size * LOCALES.length + ' values)')
notes.push('terms watched: ' + TERMS.map((term) => term.name).join(', '))
notes.push('out of scope (diagnostics kept as-is): sysV2, logsV2 and diagnostic detail keys')

if (hits.length > 0) {
  console.error('jargon-check FAILED (' + hits.length + ' hits)')
  for (const hit of hits) {
    console.error('  ✗ ' + hit.locale + ' ' + hit.key + ': 出现开发术语「' + hit.term + '」→ 建议改成「' + hit.hint + '」')
    console.error('      值：' + hit.value)
  }
  console.error('  说明：诊断详情（原始回执 / sha256 列 / graph_id / 日志原文）不在此检查范围内。')
  process.exit(1)
}

if (errors.length > 0) {
  console.error('jargon-check FAILED (' + errors.length + ')')
  for (const error of errors) console.error('  ✗ ' + error)
  process.exit(2)
}

console.log('jargon-check OK')
for (const note of notes) console.log('  · ' + note)
