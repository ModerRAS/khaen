/** UI 层共享类型（徽标 / 真实性标签）。 */

/** 运行状态徽标种类。 */
export type StatusKind = 'running' | 'faulted' | 'muted' | 'safe' | 'unknown'

/**
 * 数据真实性标签（PLAN §11.5：所有非实测数据必须带标签）。
 * - actual：后端明确上报的真实数据（例如 engine=real_audio）；
 * - demo：示意（mock/fixture/合成引擎），不得冒充实测；
 * - notWired：daemon 明确声明该能力未接入（wired=false / 503 not_wired）；
 * - unreported：后端**没有上报**该字段（原因随附），既不是实测也不是「未接入」——
 *   例如 rt-host job 还没到成功终态时 engine=null。不得把此项写成 notWired。
 */
export type TruthKind = 'actual' | 'demo' | 'notWired' | 'unreported'
