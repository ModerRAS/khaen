/**
 * GET /api/routing 的最小回读（设备与映射页「应用」后的对账用，D-01）。
 *
 * 为什么不复用路由矩阵页的 api/routingMatrix.ts：那边是矩阵编辑器的完整模型
 * （inputs/rows/orphans/pending draft…），这里只需要两件事：
 * 1. `graph_id`：**当前生效方案**的 id（与 /api/audio-profile 的 plan.graph_id 同源 live status）；
 * 2. `cells[]`：每格 (in_channel -> out_channel, connected)，用来和 profile 启用的 DAC 对照。
 *
 * 纪律：缺失字段如实 null/空（不补 0、不猜）；body 结构不符 → ApiError(invalid_response)。
 * 只读端点，走共享 ApiClient（统一 401/版本/错误体处理）。
 */
import { ApiError, type ApiClient } from './client.ts'

/** 一格路由（daemon model::cells_json 的形状；id 是字符串 "cN" / "motu:N"）。 */
export interface RoutingCellReadback {
  inChannel: string
  outChannel: string
  connected: boolean
}

export interface RoutingReadback {
  /** 当前生效方案的 graph_id；null = 未上报（不等于「没有方案」）。 */
  graphId: string | null
  /** 模型版本（config_version）；null = 未上报。 */
  version: number | null
  cells: RoutingCellReadback[]
  /** false = body 里没有 cells 数组（整块未接入），此时 cells 记为空数组但不当作「空表」。 */
  cellsReported: boolean
}

function invalid(detail: string): ApiError {
  return new ApiError({ status: 200, code: 'invalid_response', message: 'unexpected routing response: ' + detail })
}

function asRecord(value: unknown): Record<string, unknown> | null {
  if (typeof value !== 'object' || value === null || Array.isArray(value)) {
    return null
  }
  return value as Record<string, unknown>
}

/** "motu:3" → 3（0-based DAC）；不是该形状返回 null（不猜）。 */
export function dacOfOutChannel(outChannel: string): number | null {
  const match = /^motu:(\d+)$/.exec(outChannel)
  if (match === null) {
    return null
  }
  const dac = Number(match[1])
  return Number.isInteger(dac) && dac >= 0 ? dac : null
}

export function parseRoutingReadback(body: unknown): RoutingReadback {
  const root = asRecord(body)
  if (root === null) {
    throw invalid('body must be an object')
  }
  const graphId = typeof root.graph_id === 'string' && root.graph_id.length > 0 ? root.graph_id : null
  const version =
    typeof root.config_version === 'number' && Number.isFinite(root.config_version)
      ? root.config_version
      : typeof root.version === 'number' && Number.isFinite(root.version)
        ? root.version
        : null
  const rawCells = root.cells
  if (rawCells === undefined || rawCells === null) {
    return { graphId, version, cells: [], cellsReported: false }
  }
  if (!Array.isArray(rawCells)) {
    throw invalid('cells must be an array')
  }
  const cells: RoutingCellReadback[] = rawCells.map((item, index) => {
    const record = asRecord(item)
    if (record === null) {
      throw invalid('cells[' + String(index) + '] must be an object')
    }
    if (typeof record.in_channel !== 'string' || typeof record.out_channel !== 'string') {
      throw invalid('cells[' + String(index) + '] must carry string in_channel/out_channel')
    }
    return {
      inChannel: record.in_channel,
      outChannel: record.out_channel,
      connected: record.connected === true
    }
  })
  return { graphId, version, cells, cellsReported: true }
}

/** 读 GET /api/routing（只读；失败原样抛 ApiError，由页面显示 code+message）。 */
export async function fetchRoutingReadback(client: Pick<ApiClient, 'get'>): Promise<RoutingReadback> {
  const body = await client.get<unknown>('/api/routing')
  return parseRoutingReadback(body)
}
