/** i18n 分片：volumeV2（zh-CN）—— D-030 软件总音量页（一个滑块 + 静音开关）+ T44 静音恢复状态。 */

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
    restore: {
      title: '静音恢复状态',
      line: '静音恢复：{state}',
      hint: '重启 rt-host 或 daemon 后，daemon 会按你上次的静音开关状态恢复；数据来自 /api/status，拿不到的字段显示「未上报」。',
      state: {
        restored: '已恢复',
        pending: '进行中',
        blocked: '已阻止',
        failed: '失败（重试 {count} 次）',
        failedUnknown: '失败（重试次数未上报）',
        disabled: '已关闭',
        unknown: '未定义取值（原样显示）：{state}',
      },
      mismatch: '期望静音≠当前状态：期望{desired}，当前{actual}；恢复状态：{state}',
      reason: '原因：{reason}',
      restoredAt: '上次恢复：{time}',
      lastAttemptAt: '上次尝试：{time}',
      nextAttemptAt: '下次重试：{time}',
      disabledHint: '自动恢复已关闭（daemon 以 KHAEN_MUTE_RESTORE=0 启动）：重启后不会自动恢复静音开关，需要手动切换。',
      daemonDetail: 'daemon 说明：{detail}',
      loadFailed: '读取静音恢复状态失败：{reason}',
    },
  }
}

export default messages
