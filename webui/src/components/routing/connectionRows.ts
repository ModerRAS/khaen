/**
 * 手机「连接编辑器」的纯数据层（无 Vue / DOM 依赖，可被 node --test 直接跑）。
 *
 * 为什么单独一层：手机不用矩阵（412px 上矩阵一屏只露出 1 列，行标题吃掉 60% 宽度 —— 用户实测
 * 根本无法编辑）。改成「按输入 / 按输出」两个列表，每行是该输入（或输出）的连接清单。
 * 视图只负责渲染与弹面板；行/连接的组装、已连接计数、草稿标记、可添加候选都在这里，
 * 于是它能被单测覆盖，而不用起浏览器。
 *
 * 事实来源纪律（与 DesktopView / api/routingMatrix.ts 一致）：
 * - 行 key 只用稳定 id（input.id / output id），绝不按下标或槽位；
 * - 读数一律「草稿优先」（调用方传 shown），但「当前值回读」另外由 server 状态给；
 * - 断开后的 cell 在 daemon 里仍然存在（gain_db 是最后连接值），所以这里要区分
 *   「没连接」与「草稿里刚被断开」——后者必须留在列表里，否则用户没法反悔。
 */
import {
  inputChannelIndex,
  inputStreamKey,
  type RoutingCell,
  type RoutingInput,
  type RoutingMatrix
} from '../../api/routingMatrix.ts'

/** 草稿键：与 RoutingView 的 pending map 同一形状（禁止另起一套）。 */
export function draftKey(inputId: string, outputId: string): string {
  return inputId + '|' + outputId
}

/** 取一格的显示读数（草稿优先由调用方实现）。 */
export type ShownFn = (inputId: string, outputId: string) => { gain: number | null; connected: boolean }

/** 一条连接（手机列表里的一行）。 */
export interface LinkView {
  /** 对端 id：按输入视图里是 output id，按输出视图里是 input id。 */
  peerId: string
  /** 短标签（中性、不含文案）：例如 `7 LFE`、`ch3`。 */
  peerShort: string
  /** 完整标识（进 title 属性）：例如 `motu:7 · LFE`、`s:239.69.69.1:5004/3`。 */
  peerTitle: string
  /** 显示增益（dB）；未连接时是最后连接值（不编 0）。 */
  gainDb: number
  /** 草稿视图里是否还连着。 */
  connected: boolean
  /** 本地草稿是否动过这一格（未提交）。 */
  drafted: boolean
}

/** 一行（一个输入 / 一个输出）。 */
export interface RowView {
  /** 稳定 id（input.id 或 output id）。 */
  key: string
  /** 短名：输入是 `ch0`，输出是 `7 LFE`。 */
  short: string
  /** 副标题：流的显示名（拿不到就是流键），输出模式是 `motu:7`。 */
  subtitle: string
  /** 完整名称（进 title，超长时由 CSS 省略号截断）。 */
  title: string
  links: LinkView[]
  /** 其中仍连着的条数（顶部「已连 N」用它）。 */
  connectedCount: number
  /** 其中被草稿动过的条数。 */
  draftedCount: number
}

/** 选择器里的一个候选（父组件按输出列/输入行组装好，组件不碰矩阵）。 */
export interface PeerPick {
  id: string
  label: string
  sub: string
}

export interface BuildContext {
  matrix: RoutingMatrix
  /** 输出角色代码（L/R/C/LFE/...）；拿不到给 null，不编。 */
  roleOf: (outputId: string) => string | null
  /** 流的显示名（AES67 输入设置里的 name）；拿不到给 null。 */
  streamNameOf: (streamKey: string | null) => string | null
  /** 显示读数（草稿优先）。 */
  shown: ShownFn
  /** 有本地草稿的格（draftKey 的形状）。 */
  drafted: ReadonlySet<string>
}

/** 输出列号：`motu:7` → 7；解析不出来给 null（不按下标猜）。 */
export function outputIndex(outputId: string): number | null {
  const at = outputId.lastIndexOf(':')
  if (at < 0) return null
  const value = Number(outputId.slice(at + 1))
  return Number.isInteger(value) && value >= 0 ? value : null
}

/** 输入的短名：流内通道号 → `ch3`；没有通道号就不编，退回标签/ id。 */
export function inputShortName(input: RoutingInput): string {
  const channel = inputChannelIndex(input)
  if (channel !== null) return 'ch' + String(channel)
  return input.label.length > 0 ? input.label : input.id
}

/** 输入的副标题：流显示名优先，其次流键，最后 source（都拿不到就不写）。 */
export function inputSubtitle(input: RoutingInput, streamNameOf: (key: string | null) => string | null): string {
  const key = inputStreamKey(input)
  const name = streamNameOf(key)
  if (name !== null && name.length > 0) return name
  if (key !== null && key.length > 0) return key
  return input.source
}

/** 输入完整名称（title 属性）：标签 + 流信息，便于长按/悬停核对。 */
export function inputTitle(input: RoutingInput, subtitle: string): string {
  const parts = [input.label]
  if (subtitle.length > 0 && input.label !== subtitle) parts.push(subtitle)
  parts.push(input.id)
  return parts.join(' · ')
}

/** 输出的短名：`7 LFE` / `7 -`（角色代码是中性标识，不做本地化）。 */
export function outputShortName(outputId: string, role: string | null): string {
  const index = outputIndex(outputId)
  const left = index === null ? outputId : String(index)
  return left + ' ' + (role === null ? '-' : role)
}

/** 输出完整名称：`motu:7 · LFE`。 */
export function outputTitle(outputId: string, role: string | null): string {
  return role === null ? outputId : outputId + ' · ' + role
}

/** 增益文本：一位小数 + dB（`-6.0 dB`）；未连接给破折号，不写 0。 */
export function gainText(gainDb: number, connected: boolean): string {
  if (!connected) return '-'
  const rounded = Math.round(gainDb * 10) / 10
  return rounded.toFixed(1) + ' dB'
}

function byOutputIndex(a: RoutingCell, b: RoutingCell): number {
  const ai = outputIndex(a.out_channel)
  const bi = outputIndex(b.out_channel)
  if (ai !== null && bi !== null && ai !== bi) return ai - bi
  if (ai === null && bi !== null) return 1
  if (ai !== null && bi === null) return -1
  return a.out_channel < b.out_channel ? -1 : a.out_channel > b.out_channel ? 1 : 0
}

/** 一格当前是否还连着（草稿优先；草稿里刚断开的也算「还在列表里」）。 */
function cellVisible(ctx: BuildContext, cell: RoutingCell): boolean {
  const state = ctx.shown(cell.in_channel, cell.out_channel)
  return state.connected || ctx.drafted.has(draftKey(cell.in_channel, cell.out_channel))
}

/** 按输入分组：每行一个输入，行内是它连到的输出（已断开的草稿格也留着）。 */
export function buildInputRows(ctx: BuildContext): RowView[] {
  return ctx.matrix.inputs.map((input) => {
    const subtitle = inputSubtitle(input, ctx.streamNameOf)
    const links: LinkView[] = ctx.matrix.cells
      .filter((cell) => cell.in_channel === input.id && cellVisible(ctx, cell))
      .sort(byOutputIndex)
      .map((cell) => {
        const state = ctx.shown(cell.in_channel, cell.out_channel)
        const role = ctx.roleOf(cell.out_channel)
        return {
          peerId: cell.out_channel,
          peerShort: outputShortName(cell.out_channel, role),
          peerTitle: outputTitle(cell.out_channel, role),
          gainDb: state.gain ?? cell.gain_db,
          connected: state.connected,
          drafted: ctx.drafted.has(draftKey(cell.in_channel, cell.out_channel))
        }
      })
    return {
      key: input.id,
      short: inputShortName(input),
      subtitle,
      title: inputTitle(input, subtitle),
      links,
      connectedCount: links.filter((link) => link.connected).length,
      draftedCount: links.filter((link) => link.drafted).length
    }
  })
}

/** 按输出分组：镜像视图（每个输出收到了哪些输入），方便反过来核对。 */
export function buildOutputRows(ctx: BuildContext): RowView[] {
  return ctx.matrix.outputs.map((outputId) => {
    const role = ctx.roleOf(outputId)
    const links: LinkView[] = ctx.matrix.cells
      .filter((cell) => cell.out_channel === outputId && cellVisible(ctx, cell))
      .map((cell) => {
        const input = ctx.matrix.inputs.find((item) => item.id === cell.in_channel)
        const state = ctx.shown(cell.in_channel, cell.out_channel)
        const short = input === undefined ? cell.in_channel : inputShortName(input)
        const full = input === undefined ? cell.in_channel : inputTitle(input, inputSubtitle(input, ctx.streamNameOf))
        return {
          peerId: cell.in_channel,
          peerShort: short,
          peerTitle: full,
          gainDb: state.gain ?? cell.gain_db,
          connected: state.connected,
          drafted: ctx.drafted.has(draftKey(cell.in_channel, cell.out_channel))
        }
      })
      .sort((a, b) => (a.peerTitle < b.peerTitle ? -1 : a.peerTitle > b.peerTitle ? 1 : 0))
    return {
      key: outputId,
      short: outputShortName(outputId, role),
      subtitle: outputId,
      title: outputTitle(outputId, role),
      links,
      connectedCount: links.filter((link) => link.connected).length,
      draftedCount: links.filter((link) => link.drafted).length
    }
  })
}

/** 某个输入还能连的输出（已连接的排除；顺序跟 columns 一致）。 */
export function candidateOutputs(ctx: BuildContext, inputId: string): string[] {
  return ctx.matrix.outputs.filter((outputId) => !ctx.shown(inputId, outputId).connected)
}

/** 某个输出还能接的输入（按输出视图里添加连接用；顺序跟 inputs 一致）。 */
export function candidateInputs(ctx: BuildContext, outputId: string): string[] {
  return ctx.matrix.inputs
    .filter((input) => !ctx.shown(input.id, outputId).connected)
    .map((input) => input.id)
}

/** 草稿键集合（视图里从 pending map 派生后传进来，避免这里依赖 Vue 的响应式对象）。 */
export function draftedKeys(keys: Iterable<string>): Set<string> {
  return new Set(keys)
}
