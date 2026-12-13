/** i18n 分片：overviewV2（zh-CN）—— 终版设计的概览页。 */

const messages = {
  overviewV2: {
    title: '概览',
    sub: '只回答「现在正常吗、有事要做吗」',
    readonly: '只读',
    tileRun: '运行',
    tileMuted: '静音',
    tileClock: '时钟',
    tileFault: '故障',
    // 来源行写人话（原来直接印 status.state 这类 JSON 路径，手机主场景上等于英文内部字段泄漏）。
    srcRun: '来源：后端运行状态',
    srcMuted: '来源：后端静音状态',
    srcClock: '来源：后端时钟信息',
    srcFault: '来源：后端最近错误',
    srcInput: '来源：后端输入统计',
    srcOutput: '来源：后端输出统计',
    inputTitle: '输入',
    outputTitle: '输出',
    packets: '收包',
    underruns: '欠载',
    jitter: '抖动缓冲',
    blocks: '块',
    xruns: 'xrun',
    outErrors: '写错误',
    todoTitle: '要不要做事',
    todoNone: '没有待处理项',
    todoHint: '正常时这里为空；只有出现故障、校准失败或设备缺失才会出现一条带动作的提示。',
    todoFault: '有故障需要处理：{reason}',
    todoMuted: '当前处于静音状态',
    actions: '去处理',
    refresh: '刷新',
    loading: '正在读取状态…',
    failed: '读取失败：{reason}',
    unknown: '未知',
    muted: '已静音',
    unmuted: '未静音',
    clockOk: '{rate} 已断言',
    asserted: '已断言',
    notAsserted: '未断言',
    clockUnasserted: '{rate} 未断言',
    noFault: '无',
    frames: '{count} 帧'
  }
}

export default messages
