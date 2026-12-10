/**
 * i18n 分片：routingMatrix（zh-CN）—— 新路由矩阵（/api/routing）面板文案。
 *
 * 顶层命名空间由本区域独占：routingMatrix.*（其它分片/基础文件不得再定义）。
 * 旧 routing.* / routingEdit.* 键保留不动（旧页仍在用）。
 */

const messages = {
  routingMatrix: {
    title: '路由矩阵（内容通道 → DAC）',
    subtitle:
      '来源 GET /api/routing：cells 是唯一事实——没有条目就是没有路由，空表 = 全部静音（合法状态，不是故障）。增益只显示 dB；断开连接的通道保留最后一次增益，显示为灰行。',
    sourceServer: '来自 daemon',
    graphActive: '图与延迟同一快照',
    graphStale: '图已过期',
    graphUnknown: '后端未上报',
    version: '配置版本 {version}',
    loading: '正在读取路由…',
    failed: '读取路由失败：{reason}',
    emptyTitle: '还没有任何路由',
    emptyHint: '当前所有输出都是静音。套用一个预设作为起点，或稍后手动连接。',
    presetLabel: '套用预设',
    preset: {
      center_downmix: '中置并入 L/R（−3 dB）',
      lfe_assign: 'L/R 并入低音炮',
      fanout: '全通（每个输入送所有已分配输出）',
    },
    presetApplied: '预设已生效：改动 {changed} 条',
    presetConflict: '版本冲突：页面上的版本已过期，请刷新后重试',
    presetBusy: '正在套用…',
    table: {
      input: '输入',
      output: '输出',
      none: '—',
      disconnected: '未连接（保留最后一次增益 {gain} dB）',
      gain: '{gain} dB',
      disconnect: '断开（保留当前增益）',
    },
    latency: {
      title: '延迟',
      total: '总延迟 {ms}',
      admission: '准入预算 {used} / {budget} samples',
      unknown: '后端未上报延迟',
    },
    editNotWired: '逐格编辑增益尚未接入',
    editHint: '点格子改增益，右上角 × 断开',
    cellSaved: '已保存',
    refresh: '刷新',
  },
}

export default messages
