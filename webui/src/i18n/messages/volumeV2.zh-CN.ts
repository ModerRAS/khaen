/** i18n 分片：volumeV2（zh-CN）—— D-030 软件总音量页（一个滑块 + 静音开关）。 */

const messages = {
  volumeV2: {
    title: '音量',
    subtitle: '软件内总音量，最大 0 dB（只减不增）',
    cardTitle: '输出音量',
    handle: '拖动滑块调整输出音量',
    scaleMin: '−60 dB（静音）',
    scaleMax: '0 dB（满）',
    unreadable: '不可读',
    silent: '静音',
    unavailableReason: '读不到当前音量：{reason}',
    reasonMissing: 'daemon 没有给出原因',
    pending: '待应用：{db}',
    apply: '应用',
    applied: '已应用',
    failed: '操作失败：{reason}',
    muteTitle: '静音',
    muted: '已静音',
    unmuted: '未静音',
    muteUnknown: '静音状态不可读',
    muteHint: '打开开关即静音输出（不影响上面保存的音量值）',
    unmuteHint: '关闭开关恢复输出，音量按上面保存的值',
    muteApplied: '静音状态已更新',
  }
}

export default messages