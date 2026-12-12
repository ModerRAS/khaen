/** Playwright globalSetup：起本地临时栈（daemon + 会话 + storageState）。 */
import { startStack } from './lib/stack'

export default async function globalSetup(): Promise<void> {
  const info = await startStack()
  process.stdout.write('[e2e] stack up: ' + info.baseUrl + ' (pid ' + info.pid + ', state ' + info.stateDir + ')\n')
}
