/** WebUI 全页真实 daemon 审计的 globalTeardown：停栈 + 删临时状态目录。 */
import { readStackInfo, stopStack } from './lib/stack'

export default async function globalTeardown(): Promise<void> {
  const info = await readStackInfo()
  await stopStack(info)
  process.stdout.write('[audit] stack down' + (info ? ' (pid ' + info.pid + ')' : ' (no stack info)') + '\n')
}
