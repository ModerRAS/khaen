/** i18n 分片：bassPage（zh-CN）。顶层命名空间独占。 */

const messages = {
  bassPage: {
    title: '低音分配',
    sub: '只回答「谁的低音进哪只炮」，以及分频点、低切在哪',
    editable: '可编辑',
    subtitle:
      '低音分配：通道对分频、角色级设计、低音关系。数据来自 /api/bass；采样率未知时延迟一律显示「待定」，不假设 48 kHz。本页当前只读，写入尚未接入。',
    version: '配置版本 {version}',
    sampleRate: '采样率 {hz} Hz',
    sampleRateUnknown: '采样率未上报',
    sampleRateHint: '运行期采样率未知，分频延迟无法换算成毫秒——显示「待定」，不按 48 kHz 估算。',
    loading: '正在读取低音分配…',
    failed: '读取失败：{reason}',
    notWiredTitle: '后端未上报低音数据',
    notWiredHint: '当前 daemon 的 /api/bass 没有 crossovers/relations 数组（旧版本）。',
    readOnly: '只读：写入（改分频点/套用校准建议）尚未接入',
    pairs: {
      title: '通道对分频',
      empty: '还没有通道对分频',
      emptyHint: '分频对由「低音分配」写入；还没有配置时这里是空的。',
      low: '低音通道',
      high: '高音通道',
      fc: '分频点',
      type: '类型',
      mode: '模式',
      taps: 'taps',
      latency: '群延迟',
      latencyHint: '取两条通道 attr.latency_ms 的较大值（后端已按实际卷积长度算：双侧滤波时是 2×taps−1）。拿不到就是「待定」——不按 taps 推算，那会少一半。',
      band: '{family}{order}'
    },
    roles: {
      title: '角色级设计',
      empty: '还没有角色级设计',
      role: '角色',
      hpf: 'HPF',
      lpf: 'LPF',
      autoInvert: '自动反相',
      source: '来源',
      latency: '延迟',
      latencyPending: '待定（采样率未知）',
      latencyPendingHint: '待定 ≠ 0：这是“后端没能给出数值”（例如采样率未知），不是“没有延迟”。'
    },
    relations: {
      title: '低音关系',
      empty: '还没有低音关系',
      emptyHint: '关系形如「L 的低音送到 SW-A」；没有配置时为空，不是故障。',
      from: '来源角色',
      to: '低音单元',
      enabled: '启用',
      disabled: '保留但不生效',
      disabledHint: '这条关系还在，但当前不生效（与路由里 connected:false 同性质）。',
    },
    suggestion: {
      title: '校准建议',
      unavailable: '本期未实现：后端该字段恒为 null，没有计算逻辑，页面不做入口。'
    },
    write: {
    readbackMismatch: '回读与预期不一致：{count} 项未按写入生效（daemon 收下了，但回读不是这个值；草稿已保留，可核对后重试）。',
      hint: '可编辑项：低音关系开关、角色级分频点。保存会整表提交并带版本锁；409 会自动重读重放本次改动。',
      saved: '已保存',
      conflict: '版本冲突：已重新读取最新配置，请再试一次',
      invalidNumber: '请输入非负数字',
      hpfAboveLpf: '下限（HPF）必须低于上限（LPF）'
    },
    mode: { iir: 'IIR', fir: 'FIR' },
    off: '关闭',
    dash: '—'
  }
}

export default messages
