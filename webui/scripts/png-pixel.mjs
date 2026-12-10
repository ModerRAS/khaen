#!/usr/bin/env node
/**
 * 采样 PNG 像素（无第三方依赖）。
 *
 * 用途：验收「按钮默认态像素」这类判据——不靠肉眼、不靠截图工具，
 * 直接从产物里读 RGB，避免再出现「看着像蓝/像绿」的误判。
 *
 * 用法: node scripts/png-pixel.mjs <file.png> <x> <y> [<x2> <y2> ...]
 * 输出: 每点一行 hex + rgb
 */
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { inflateSync } from 'node:zlib'

export function decodePng(buf) {
  if (buf.readUInt32BE(0) !== 0x89504e47) throw new Error('not a png')
  let pos = 8
  let width = 0
  let height = 0
  let bitDepth = 0
  let colorType = 0
  const idat = []
  while (pos < buf.length) {
    const len = buf.readUInt32BE(pos)
    const type = buf.toString('ascii', pos + 4, pos + 8)
    const data = buf.subarray(pos + 8, pos + 8 + len)
    if (type === 'IHDR') {
      width = data.readUInt32BE(0)
      height = data.readUInt32BE(4)
      bitDepth = data[8]
      colorType = data[9]
    } else if (type === 'IDAT') {
      idat.push(data)
    } else if (type === 'IEND') {
      break
    }
    pos += 12 + len
  }
  if (bitDepth !== 8) throw new Error('only 8-bit pngs supported, got ' + bitDepth)
  const channels = colorType === 6 ? 4 : colorType === 2 ? 3 : colorType === 0 ? 1 : 0
  if (channels === 0) throw new Error('unsupported color type ' + colorType)
  const raw = inflateSync(Buffer.concat(idat))
  const stride = width * channels
  const out = Buffer.alloc(height * stride)
  let prev = Buffer.alloc(stride)
  for (let y = 0; y < height; y += 1) {
    const filter = raw[y * (stride + 1)]
    const line = raw.subarray(y * (stride + 1) + 1, (y + 1) * (stride + 1))
    const cur = Buffer.from(line)
    for (let x = 0; x < stride; x += 1) {
      const a = x >= channels ? cur[x - channels] : 0
      const b = prev[x]
      const c = x >= channels ? prev[x - channels] : 0
      if (filter === 1) cur[x] = (cur[x] + a) & 0xff
      else if (filter === 2) cur[x] = (cur[x] + b) & 0xff
      else if (filter === 3) cur[x] = (cur[x] + ((a + b) >> 1)) & 0xff
      else if (filter === 4) {
        const p = a + b - c
        const pa = Math.abs(p - a)
        const pb = Math.abs(p - b)
        const pc = Math.abs(p - c)
        const pr = pa <= pb && pa <= pc ? a : pb <= pc ? b : c
        cur[x] = (cur[x] + pr) & 0xff
      }
    }
    cur.copy(out, y * stride)
    prev = cur
  }
  return { width, height, channels, data: out }
}

export function pixelAt(img, x, y) {
  const i = (y * img.width + x) * img.channels
  return [img.data[i], img.data[i + 1], img.data[i + 2]]
}

const isMain = process.argv[1] !== undefined && fileURLToPath(import.meta.url) === process.argv[1]
const args = isMain ? process.argv.slice(2) : []
if (args.length >= 3) {
  const img = decodePng(readFileSync(args[0]))
  for (let i = 1; i + 1 < args.length; i += 2) {
    const x = Number(args[i])
    const y = Number(args[i + 1])
    const [r, g, b] = pixelAt(img, x, y)
    const hex = '#' + [r, g, b].map((v) => v.toString(16).padStart(2, '0')).join('')
    console.log(x + ',' + y + ' ' + hex + ' rgb(' + r + ',' + g + ',' + b + ')')
  }
}
