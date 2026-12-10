/** i18n 分片：pending（zh-CN）—— 跨页「未应用的改动」。 */

const messages = {
  pending: {
    chip: '未应用的改动 {count}',
    open: '打开未应用的改动（{count}）',
    title: '未应用的改动',
    hint: '所有编辑只落本地草稿；点「应用（立即生效）」才按页串行下发。khaen 没有「保存但未生效」这一档。',
    apply: '应用（立即生效）',
    applying: '正在应用…',
    discard: '放弃全部',
    progress: '正在应用 {group}（{index}/{total}）…',
    partial: '已应用 {applied}/{total} 组，{group} 失败：{reason}',
    done: '已应用 {count} 组改动',
    discarded: '已放弃全部改动'
  }
}

export default messages
