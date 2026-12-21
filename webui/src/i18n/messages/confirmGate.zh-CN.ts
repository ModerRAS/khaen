/** i18n 分片：confirmGate（zh-CN）—— 出声 / 解除静音 / 引擎启停 / 重试回读的二次确认框文案（T378 / T402）。 */

const messages = {
  confirmGate: {
    cancel: '取消',
    speakerTitle: '播放测试音？',
    speakerMessage: '将在【{role}】播放 {seconds} 秒测试音，房间会出声。确认吗？',
    speakerOk: '播放测试音',
    sweepTitle: '依次测试全部通道？',
    sweepMessage: '会依次播放 {count} 个通道的测试音（每只 {seconds} 秒、间隔约 0.4 秒），房间会连续出声约 {totalSeconds} 秒。确认吗？',
    sweepOk: '开始依次测试',
    unmuteTitle: '解除静音？',
    unmuteMessage: '将解除静音，声音会立刻出来。确认吗？',
    unmuteOk: '解除静音',
    engineStartTitle: '启动音频引擎？',
    engineStartMessage: '将启动实时音频引擎：启动过程中音频会中断几秒，随后恢复出声。确认吗？',
    engineStartOk: '启动引擎',
    engineStopTitle: '停止音频引擎？',
    engineStopMessage: '将停止实时音频引擎：音频会中断几秒，重新启动前不会出声。确认吗？',
    engineStopOk: '停止引擎',
    retryReadbackTitle: '让设备监督器立刻重试回读？',
    retryReadbackMessage: '会让设备监督器立刻重读设备速率/状态，可能短暂中断音频；不会修改配置。确认吗？',
    retryReadbackOk: '重试回读',
    planRollbackTitle: '回滚到方案 v{version}？',
    planRollbackMessage: '将把当前生效方案切回历史版本 v{version}（daemon 会新建一个回滚版本，历史不删除）；引擎按新方案重配，音频可能短暂中断。确认吗？',
    planRollbackOk: '回滚方案'
  }
}

export default messages
