/** i18n 分片：logsV2（zh-CN）—— 终版设计的「日志」页。 */

const messages = {
  logsV2: {
    title: '日志',
    sub: '模型里的「诊断页」：只回答「出了什么事」',
    readonly: '只读',
    cardTitle: '系统日志',
    filterNote: 'daemon 只返回 journalctl 原始行，不带级别：warn / error 是按文本关键字过滤，不是日志级别。',
    filter: { all: '全部', warn: 'warn', error: 'error' },
    unit: '单元',
    autoRefresh: '自动刷新',
    autoOn: '自动刷新中（5s）',
    empty: '没有日志行（journalctl 可能需要权限，或该单元没有输出）',
    unavailable: '日志不可用',
    count: '显示 {count} / {total} 行',
    // T49：AES67 页的「查看日志」会带 ?q=khaen-aes67-adapt 进来，这里做最小关键字过滤。
    queryLabel: '关键字',
    queryPlaceholder: '按关键字过滤（例：khaen-aes67-adapt）',
    queryClear: '清空',
    queryActive: '已按「{q}」过滤',
    refreshFailed: '刷新失败：{reason}（显示的是最后一次成功的日志）'
  }
}

export default messages
