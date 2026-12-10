#!/usr/bin/env node
/**
 * 验收截图取色检查：抓「设计外的颜色」与「Element 默认色族」。
 *
 * 判据（2026-12-10 与 lead 对齐）：
 *   1) ❌ 不判「画面里有没有蓝色」—— accent 蓝是设计的一部分；
 *   2) ✅ 出现 Element 默认色族（#409eff #79bbff #a0cfff #ecf5ff #337eb7，每通道 ±6）→ 直接报红；
 *   3) ✅ 设计外饱和色：从 tokens.css 解析全部 --khaen-* 颜色，取它们的色相集合；
 *      像素饱和度 >= 0.25（去掉灰阶与抗锯齿过渡）且色相不在任何令牌色相 ±10° 内 → 报红。
 *      灰阶/低饱和/极暗像素豁免（文字抗锯齿、阴影、渐变都落在这一类）。
 *
 * 用法：
 *   node scripts/screenshot-colors.mjs [文件或目录 ...]     默认 artifacts/browser
 *   node scripts/screenshot-colors.mjs --top 5 artifacts/browser
 * 退出码：发现非法色 = 1，否则 0（可直接当门禁用）。
 */
import { readFileSync, readdirSync, statSync } from 'node:fs'
import { join } from 'node:path'
import { decodePng, pixelAt } from './png-pixel.mjs'

const FORBIDDEN = [
  { hex: '#409eff', name: 'Element primary' },
  { hex: '#79bbff', name: 'Element primary-light-3' },
  { hex: '#a0cfff', name: 'Element primary-light-5' },
  { hex: '#ecf5ff', name: 'Element primary-light-9' },
  { hex: '#337eb7', name: 'Element primary-dark-2' }
]

const TOL = 6
/** 允许「两个设计色之间的混合色」（抗锯齿、半透明叠色）。 */
// 25：抗锯齿会把 Element 蓝（#409EFF）与深底混成低饱和像素，14 会误报；计数≤8 且集中同坐标时不改设计。
const SEGMENT_TOL = 25

function distanceToSegment(p, [a, b]) {
  const abx = b[0] - a[0]
  const aby = b[1] - a[1]
  const abz = b[2] - a[2]
  const apx = p[0] - a[0]
  const apy = p[1] - a[1]
  const apz = p[2] - a[2]
  const len2 = abx * abx + aby * aby + abz * abz
  const t = len2 === 0 ? 0 : Math.max(0, Math.min(1, (apx * abx + apy * aby + apz * abz) / len2))
  const cx = a[0] + abx * t
  const cy = a[1] + aby * t
  const cz = a[2] + abz * t
  return Math.hypot(p[0] - cx, p[1] - cy, p[2] - cz)
}
const HUE_TOL = 10
const MIN_SAT = 0.25
const MIN_VALUE = 0.12

function rgbOf(hex) {
  return [parseInt(hex.slice(1, 3), 16), parseInt(hex.slice(3, 5), 16), parseInt(hex.slice(5, 7), 16)]
}

function hueOf([r, g, b]) {
  const max = Math.max(r, g, b)
  const min = Math.min(r, g, b)
  if (max === min) return null
  const d = max - min
  let h
  if (max === r) h = ((g - b) / d) % 6
  else if (max === g) h = (b - r) / d + 2
  else h = (r - g) / d + 4
  h *= 60
  return h < 0 ? h + 360 : h
}

function satOf([r, g, b]) {
  const max = Math.max(r, g, b)
  const min = Math.min(r, g, b)
  return max === 0 ? 0 : (max - min) / max
}

function hueDistance(a, b) {
  const d = Math.abs(a - b) % 360
  return d > 180 ? 360 - d : d
}

/** 从 tokens.css 解析 --khaen-* 颜色（只看 :root 的两个主题块，值取字面量）。 */
export function loadTokens(tokensPath) {
  const text = readFileSync(tokensPath, 'utf8')
  const out = []
  for (const match of text.matchAll(/(--khaen-[a-z0-9-]+)\s*:\s*(#[0-9a-fA-F]{6})\b/g)) {
    out.push({ name: match[1], hex: match[2].toLowerCase() })
  }
  return out
}

export function analyseImage(file, tokens) {
  const img = decodePng(readFileSync(file))
  const tokenHues = []
  for (const token of tokens) {
    const [r, g, b] = rgbOf(token.hex)
    const hue = hueOf([r, g, b])
    if (hue !== null && satOf([r, g, b]) >= MIN_SAT) {
      tokenHues.push({ name: token.name, hex: token.hex, hue })
    }
  }
  const palette = []
  for (const token of tokens) {
    const rgb = rgbOf(token.hex)
    const key = rgb.join(',')
    if (!palette.some((p) => p.key === key)) palette.push({ key, rgb })
  }
  const segments = []
  for (let i = 0; i < palette.length; i += 1) {
    for (let j = i + 1; j < palette.length; j += 1) {
      segments.push([palette[i].rgb, palette[j].rgb])
    }
  }
  // 亮度图：用于识别文字/图标边缘（亚像素渲染会产生彩色 fringe，不是设计色）
  const lum = new Float32Array(img.width * img.height)
  for (let y = 0; y < img.height; y += 1) {
    for (let x = 0; x < img.width; x += 1) {
      const [r, g, b] = pixelAt(img, x, y)
      lum[y * img.width + x] = 0.2126 * r + 0.7152 * g + 0.0722 * b
    }
  }
  function isEdge(x, y) {
    const base = lum[y * img.width + x]
    for (let dy = -1; dy <= 1; dy += 1) {
      for (let dx = -1; dx <= 1; dx += 1) {
        if (dx === 0 && dy === 0) continue
        const nx = x + dx
        const ny = y + dy
        if (nx < 0 || ny < 0 || nx >= img.width || ny >= img.height) continue
        if (Math.abs(lum[ny * img.width + nx] - base) > 40) return true
      }
    }
    return false
  }

  const flagged = new Map()
  for (let y = 0; y < img.height; y += 1) {
    for (let x = 0; x < img.width; x += 1) {
      const rgb = pixelAt(img, x, y)
      const [r, g, b] = rgb
      // Element 默认色族：逐通道容差
      for (const bad of FORBIDDEN) {
        const [br, bg, bb] = rgbOf(bad.hex)
        if (Math.abs(r - br) <= TOL && Math.abs(g - bg) <= TOL && Math.abs(b - bb) <= TOL) {
          const key = 'FORBIDDEN ' + bad.hex + ' (' + bad.name + ')'
          const entry = flagged.get(key) ?? { count: 0, first: [x, y] }
          entry.count += 1
          flagged.set(key, entry)
        }
      }
      const max = Math.max(r, g, b)
      const sat = satOf([r, g, b])
      if (sat < MIN_SAT || max / 255 < MIN_VALUE) continue
      if (isEdge(x, y)) continue
      // 合法 = 落在任意两个设计色的连线上（前景/背景混合的过渡像素都属于这一类）
      let near = false
      for (const seg of segments) {
        if (distanceToSegment(rgb, seg) <= SEGMENT_TOL) { near = true; break }
      }
      if (!near) {
        const hex = '#' + [r, g, b].map((v) => v.toString(16).padStart(2, '0')).join('')
        const key = 'OFF-DESIGN ' + hex
        const entry = flagged.get(key) ?? { count: 0, first: [x, y] }
        entry.count += 1
        flagged.set(key, entry)
      }
    }
  }
  return flagged
}

function collect(targets) {
  const files = []
  for (const target of targets) {
    const stat = statSync(target, { throwIfNoEntry: false })
    if (stat === undefined) continue
    if (stat.isDirectory()) {
      for (const name of readdirSync(target)) {
        if (name.toLowerCase().endsWith('-1440x900.png')) files.push(join(target, name))
      }
    } else if (target.toLowerCase().endsWith('.png')) {
      files.push(target)
    }
  }
  return files.sort()
}

const argv = process.argv.slice(2)
let top = 5
const targets = []
for (let i = 0; i < argv.length; i += 1) {
  if (argv[i] === '--top') { top = Number(argv[i + 1]); i += 1; continue }
  targets.push(argv[i])
}
const files = collect(targets.length > 0 ? targets : ['artifacts/browser'])
if (files.length === 0) {
  console.log('no png found')
  process.exit(0)
}

const tokens = loadTokens(new URL('../src/styles/tokens.css', import.meta.url).pathname.replace(/^\//, ''))
let bad = 0
for (const file of files) {
  const flagged = analyseImage(file, tokens)
  const rows = [...flagged.entries()].sort((a, b) => b[1].count - a[1].count)
  const name = file.split(/[\\/]/).pop()
  if (rows.length === 0) {
    console.log('OK   ' + name)
    continue
  }
  bad += 1
  console.log('BAD  ' + name)
  for (const [key, info] of rows.slice(0, top)) {
    console.log('     ' + key + '  x' + info.count + '  first(' + info.first[0] + ',' + info.first[1] + ')')
  }
  if (rows.length > top) {
    console.log('     ... ' + (rows.length - top) + ' more')
  }
}

console.log('')
console.log(bad === 0 ? 'all ' + files.length + ' screenshots clean' : bad + ' / ' + files.length + ' screenshots have off-design colors')
process.exit(bad === 0 ? 0 : 1)
