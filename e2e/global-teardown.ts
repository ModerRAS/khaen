/** Playwright globalTeardown：停栈 + 删临时状态目录（token 不留在磁盘上）。 */
import { readStackInfo, stopStack } from './lib/stack'

export default async function globalTeardown(): Promise<void> {
  const info = await readStackInfo()
  await stopStack(info)
  process.stdout.write('[e2e] stack down' + (info ? ' (pid ' + info.pid + ')' : ' (no stack info)') + '\n')
}
