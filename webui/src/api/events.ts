/**
 * 实时状态流（daemon 0.1.97：GET /api/events，text/event-stream，每秒一帧 event: status）。
 *
 * 纪律（lead 2026-12-11）：
 * - 只用于「会变的数字」；配置类数据（方案/通道/路由/设备）仍走原来的 HTTP 拉取；
 * - EventSource 自动同源带 cookie，**不能设自定义头**；失败不 500，帧内字段是降级值；
 * - 未连接/重连交给浏览器，onerror 只上报给 UI，不自行轮询兜底（避免两套数据源打架）。
 */
export interface StatusStreamHandlers {
  onStatus: (data: unknown) => void
  onOpen?: () => void
  onError?: () => void
}

export interface StatusStreamHandle {
  close: () => void
}

/** EventSource 不可用（Node 单测 / 老浏览器）时返回 null，调用方据此保持「轮询态」。 */
export function openStatusStream(handlers: StatusStreamHandlers, url = '/api/events'): StatusStreamHandle | null {
  if (typeof EventSource === 'undefined') {
    return null
  }
  const source = new EventSource(url)
  source.addEventListener('status', (event) => {
    const message = event as MessageEvent<string>
    try {
      handlers.onStatus(JSON.parse(message.data))
    } catch {
      // 单帧坏掉就丢弃这一帧，不中断连接（与 daemon「失败帧是降级值」的约定一致）
    }
  })
  source.addEventListener('open', () => handlers.onOpen?.())
  source.addEventListener('error', () => handlers.onError?.())
  return { close: () => source.close() }
}
