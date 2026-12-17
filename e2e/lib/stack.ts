/**
 * 本地临时栈：起一个**一次性** khaen-daemon（临时状态目录 + 自设管理员密码），
 * 供 Playwright 打真实 HTTP/真实前端，不碰任何真实设备。
 *
 * 为什么这么设计（方案 E，见 HANDOFF/20261212-khaen-webui-e2e/REPORT.md）：
 * - 设备 N150 上的 daemon 把会话缓存在内存里（AuthStore::load 只在启动时跑一次），
 *   想注入测试会话必须重启设备 daemon → 用户在看视频，不许动；而且设备只有一份，CI 里也不存在。
 * - 本地起栈：干净状态、可重复、零设备风险、CI 里也能跑。
 * - 设备状态夹具（fixtures/device-*.json）是**只读拷贝**，只为让页面拿到与真机同形的数据。
 */
import { spawn, type ChildProcess } from 'node:child_process'
import fs from 'node:fs'
import fsp from 'node:fs/promises'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'

const HERE = path.dirname(new URL(import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, '$1'))
export const E2E_ROOT = path.resolve(HERE, '..')
export const TMP_DIR = path.join(E2E_ROOT, '.tmp')
export const STACK_FILE = path.join(TMP_DIR, 'stack.json')
export const STORAGE_FILE = path.join(TMP_DIR, 'storage.json')
const LOCK_FILE = path.join(TMP_DIR, 'stack.lock')

/** 测试管理员密码：每次运行随机生成，只活在进程内存里，不落仓库、不写报告。 */
export const TEST_PASSWORD = 'e2e-' + Math.random().toString(36).slice(2, 10) + '-' + Date.now().toString(36)

export interface StackInfo {
  baseUrl: string
  port: number
  pid: number
  stateDir: string
  password: string
  csrf: string
  startedAt: number
}

export function defaultPort(): number {
  const fromEnv = Number(process.env.KHAEN_E2E_PORT)
  return Number.isFinite(fromEnv) && fromEnv > 0 ? fromEnv : 8799
}

function daemonBinary(): string {
  const candidates = [
    process.env.KHAEN_DAEMON_BIN,
    // 仓库内默认产物（Windows debug / Linux debug、release）
    path.resolve(E2E_ROOT, '..', 'target', 'debug', process.platform === 'win32' ? 'khaen-daemon.exe' : 'khaen-daemon'),
    path.resolve(E2E_ROOT, '..', 'target', 'release', process.platform === 'win32' ? 'khaen-daemon.exe' : 'khaen-daemon')
  ].filter(Boolean) as string[]
  for (const candidate of candidates) {
    if (fs.existsSync(candidate)) return candidate
  }
  throw new Error(
    'khaen-daemon binary not found. Build it first: cargo build -p khaen-daemon\n  looked for:\n  ' + candidates.join('\n  ')
  )
}

function isPortBusy(port: number): Promise<boolean> {
  return new Promise((resolve) => {
    const socket = net.connect({ host: '127.0.0.1', port }, () => {
      socket.destroy()
      resolve(true)
    })
    socket.on('error', () => resolve(false))
    socket.setTimeout(1500, () => {
      socket.destroy()
      resolve(false)
    })
  })
}

async function waitForHttp(url: string, timeoutMs: number): Promise<void> {
  const deadline = Date.now() + timeoutMs
  let lastError = 'no attempt'
  while (Date.now() < deadline) {
    try {
      const response = await fetch(url)
      if (response.ok) return
      lastError = 'HTTP ' + response.status
    } catch (error) {
      lastError = error instanceof Error ? error.message : String(error)
    }
    await new Promise((r) => setTimeout(r, 250))
  }
  throw new Error('daemon did not become ready in ' + timeoutMs + 'ms: ' + lastError)
}

/** 准备临时状态目录：设备快照拷进去（夹具只读拷贝，不改夹具本身）。 */
async function prepareStateDir(): Promise<string> {
  const stateDir = path.join(os.tmpdir(), 'khaen-e2e-' + Date.now() + '-' + Math.random().toString(36).slice(2, 8))
  await fsp.mkdir(stateDir, { recursive: true })
  const fixtures = path.join(E2E_ROOT, 'fixtures')
  const mapping: Array<[string, string]> = [
    ['device-model.json', 'model.json'],
    ['device-aes67-input.json', 'aes67-input.json']
  ]
  for (const [from, to] of mapping) {
    const src = path.join(fixtures, from)
    if (fs.existsSync(src)) {
      await fsp.copyFile(src, path.join(stateDir, to))
    }
  }
  return stateDir
}

function pidAlive(pid: number): boolean {
  try {
    process.kill(pid, 0)
    return true
  } catch {
    return false
  }
}

/**
 * 单实例锁：两个 Playwright 进程同时起栈会互相踩（一个 409 already_configured、
 * 另一个的 daemon 被对面 teardown 杀掉）。宁可显式报错，不要跑出假结果。
 */
async function acquireLock(): Promise<void> {
  await fsp.mkdir(TMP_DIR, { recursive: true })
  try {
    const raw = await fsp.readFile(LOCK_FILE, 'utf8')
    const holder = Number(JSON.parse(raw).pid)
    if (Number.isFinite(holder) && holder > 0 && pidAlive(holder)) {
      throw new Error(
        'another e2e stack is already running (pid ' + holder + '). 同一个端口不能同时跑两个 Playwright 进程；' +
          '等它结束，或删掉 ' + LOCK_FILE + '（确认那个进程已退出）后再跑。'
      )
    }
  } catch (error) {
    if (error instanceof Error && error.message.startsWith('another e2e stack')) throw error
    // 锁文件不存在/损坏：直接覆盖
  }
  await fsp.writeFile(LOCK_FILE, JSON.stringify({ pid: process.pid, at: new Date().toISOString() }), 'utf8')
}

/**
 * 起栈 + 建会话 + 写 storageState。返回栈信息。
 * envOverrides：给特殊用途的本地真实栈加环境（例如 WebUI 全页审计要允许重启/引擎对话框、fake 测量后端）；
 * 默认不传 = 只读/写路径 E2E 的原有环境，逐字不变。
 */
export async function startStack(envOverrides: Record<string, string> = {}): Promise<StackInfo> {
  const port = defaultPort()
  await acquireLock()
  if (await isPortBusy(port)) {
    throw new Error('port ' + port + ' is already in use; set KHAEN_E2E_PORT to a free port')
  }
  await fsp.mkdir(TMP_DIR, { recursive: true })
  const stateDir = await prepareStateDir()
  const binary = daemonBinary()
  const logPath = path.join(TMP_DIR, 'daemon.log')
  const logFd = fs.openSync(logPath, 'w')

  const child: ChildProcess = spawn(binary, [], {
    env: {
      ...process.env,
      KHAEN_STATE_DIR: stateDir,
      KHAEN_BIND: '127.0.0.1:' + port,
      // 引擎/设备都不可用是**预期**的：本地栈只验前端渲染，不验音频。
      KHAEN_ALLOW_RESTART: '',
      KHAEN_ALLOW_ENGINE_CONTROL: '',
      ...envOverrides
    },
    stdio: ['ignore', logFd, logFd],
    detached: false
  })
  child.on('error', (error) => {
    process.stderr.write('[stack] spawn failed: ' + error.message + '\n')
  })

  const baseUrl = 'http://127.0.0.1:' + port
  await waitForHttp(baseUrl + '/api/auth/status', 30000)

  // 全新状态目录 = 未配置密码 → setup 一次拿到会话（比改 auth.json 干净）。
  const setup = await fetch(baseUrl + '/api/auth/setup', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ password: TEST_PASSWORD, confirm: TEST_PASSWORD })
  })
  if (!setup.ok) {
    const text = await setup.text()
    throw new Error('auth setup failed: HTTP ' + setup.status + ' ' + text)
  }
  const { csrf } = (await setup.json()) as { csrf: string }
  const setCookies = setup.headers.getSetCookie ? setup.headers.getSetCookie() : []
  const sessionCookie = setCookies.map((c) => c.split(';')[0]).find((c) => c.startsWith('khaen_session='))
  if (!sessionCookie) throw new Error('setup did not return a khaen_session cookie: ' + JSON.stringify(setCookies))
  const token = sessionCookie.slice('khaen_session='.length)

  // Playwright storageState：浏览器上下文启动即带登录态。
  const storage = {
    cookies: [
      {
        name: 'khaen_session',
        value: token,
        domain: '127.0.0.1',
        path: '/',
        expires: Math.floor(Date.now() / 1000) + 3600,
        httpOnly: true,
        secure: false,
        sameSite: 'Strict' as const
      }
    ],
    origins: []
  }
  await fsp.writeFile(STORAGE_FILE, JSON.stringify(storage, null, 2), 'utf8')

  const info: StackInfo = {
    baseUrl,
    port,
    pid: child.pid ?? -1,
    stateDir,
    password: TEST_PASSWORD,
    csrf,
    startedAt: Date.now()
  }
  await fsp.writeFile(STACK_FILE, JSON.stringify(info, null, 2), 'utf8')
  return info
}

/** 停栈 + 删临时目录（幂等；cleanup 失败不影响测试结论，但要写进日志）。 */
export async function stopStack(info: StackInfo | null): Promise<void> {
  try {
    await fsp.rm(LOCK_FILE, { force: true })
  } catch {
    // 忽略：锁文件不存在也无所谓
  }
  if (info && info.pid > 0) {
    try {
      process.kill(info.pid)
    } catch {
      // 已退出
    }
    // 等进程真正退出，避免 Windows 上 %TEMP% 目录被占用删不掉。
    const deadline = Date.now() + 5000
    while (Date.now() < deadline) {
      try {
        process.kill(info.pid, 0)
        await new Promise((r) => setTimeout(r, 100))
      } catch {
        break
      }
    }
  }
  if (info?.stateDir) {
    try {
      await fsp.rm(info.stateDir, { recursive: true, force: true, maxRetries: 3, retryDelay: 100 })
    } catch (error) {
      process.stderr.write('[stack] cannot remove state dir ' + info.stateDir + ': ' + String(error) + '\n')
    }
  }
}

export async function readStackInfo(): Promise<StackInfo | null> {
  try {
    return JSON.parse(await fsp.readFile(STACK_FILE, 'utf8')) as StackInfo
  } catch {
    return null
  }
}
