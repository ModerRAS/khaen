/** i18n 分片：pending（zh-CN）—— 跨页「未应用的改动」。 */

const messages = {
  pending: {
    chip: '未应用的改动 {count}（本地草稿）',
    chipApplied: '已生效 {count}',
    openApplied: '查看已生效记录（{count}）',
    appliedTitle: '已生效记录（本次会话）',
    appliedBadge: '已生效',
    open: '打开未应用的改动（{count}）',
    title: '未应用的改动',
    titleApplied: '已变更记录',
    hint: '所有编辑先落本地草稿；页面里的「应用」和右下角面板走同一次提交（prepare→commit）。成功后该条移到「已生效记录」并带时间——khaen 没有「保存但未生效」这一档。',
    apply: '应用（立即生效）',
    applying: '正在应用…',
    discard: '放弃全部',
    progress: '正在应用 {group}（{index}/{total}）…',
    partial: '已应用 {applied}/{total} 组，{group} 失败：{reason}',
    done: '已应用 {count} 组改动',
    forbiddenHint: '会话令牌失效（CSRF 头缺失）：刷新页面重新登录后再试',
    locked: '正在应用，先别改；改到一半会和已应用的组对不上。',
      livePaused: '有未应用草稿：实时数字暂停推送，避免把你正在改的字段推回去',
      liveOffline: '实时数据已断开（数字停在最后一次；浏览器会自动重连）',
    discarded: '已放弃全部改动'
  }
}

export default messages
