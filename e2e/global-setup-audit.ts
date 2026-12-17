/**
 * WebUI 全页真实 daemon 审计的 globalSetup（T428）：起本地临时栈，并把连接信息/一次性口令
 * 只通过进程环境传给测试 worker（不落仓库、不写报告）。
 *
 * 与普通 E2E 栈的差别：审计要打开「重启确认词」与引擎控制对话框（只打开、确认词故意填错、不发写请求），
 * 还要走第 1 步测量/第 3 步求解的 fake 后端（不出声）——所以给 daemon 显式开允许位 + fake 后端。
 * 音量写路径在 KHAEN_RT_TARGET=process 下 available=false，审计会如实 skip（真实写回读由 write-path/device-smoke 负责）。
 */
import path from 'node:path'
import { startStack, TMP_DIR } from './lib/stack'

export default async function globalSetup(): Promise<void> {
  const info = await startStack({
    KHAEN_RT_TARGET: 'process',
    KHAEN_MEASURE_BACKEND: 'fake',
    KHAEN_SPEAKER_TEST: 'off',
    KHAEN_ALLOW_RESTART: '1',
    KHAEN_ALLOW_ENGINE_CONTROL: '1'
  })
  process.env.BASE_URL = info.baseUrl
  process.env.KHAEN_AUDIT_PASSWORD = info.password
  process.env.KHAEN_AUDIT_EVIDENCE ??= path.join(TMP_DIR, 'audit-evidence')
  process.stdout.write('[audit] local real-daemon stack up: ' + info.baseUrl + ' (pid ' + info.pid + ', state ' + info.stateDir + ')\n')
}
