/** i18n 分片：attrsPage（zh-CN）—— 通道属性回显页。顶层命名空间由本分片独占。 */

const messages = {
  attrsPage: {
    subtitle: '只回答「每个通道被设成了什么」',
    subtitleHint:
      '回显后台算出的通道属性，页面不推导、不补值。极性三列都显示：你填的值、分频自动补偿、最终生效值——两处都反相时最终同相。',
    source: '来源',
    version: '配置版本 {version}',
    calibratedAt: '校准时间 {time}',
    loading: '正在读取通道属性…',
    failed: '读取失败：{reason}',
    emptyTitle: '还没有通道',
    emptyHint: '通道由后台探测决定；先到「设备与映射」确认输出设备。',
    notWiredTitle: '后端未上报通道清单',
    notWiredHint: '当前后台版本没有通道列表，页面不编造行。',
    reasonTitle: '该通道没有属性',
    table: {
      channel: '通道',
      polarityUser: '用户极性',
      polarityCrossover: '分频补偿',
      polarityEffective: '生效极性',
      delay: '延迟 ms',
      level: '电平 dB',
      hpf: 'HPF',
      lpf: 'LPF',
      latency: '内部延迟',
      source: '来源'
    },
    polarity: { normal: '正相', inverted: '反相' },
    noFixedLatency: '无固定延迟',
    latencyZero: '{value} ms · 无固定延迟',
    autoInverted: '分频自动反相',
    latencyPending: '待定（采样率未知）',
    partial: '部分字段未上报',
    rawPolarity: '原始热参数极性：{value}',
    coeffsStale: '系数已更新，建议重算',
    coeffsStaleTitle: '这条通道保存的设计用的是第 {rev} 版系数（当前第 {current} 版）。频响与新版不同，重算会更新保存的设计；是否已生效要看配置版本与方案状态，两者独立。',
    filterCell: '{type} {hz} Hz',
    missing: '未上报',
    refresh: '刷新'
  }
}

export default messages
