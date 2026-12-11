/** i18n 分片：volumeV2（zh-CN）—— 终版设计的音量与静音页。 */

const messages = {
  volumeV2: {
    title: '音量与静音',
    sub: '只回答「输出多大、现在静音吗」',
    editable: '可编辑',
    levelTitle: '输出电平',
    levelSrc: '逐 lane 保护增益（surface=volume → prepare → commit）',
    levelDeviation: '控制协议没有 master volume：这里改的是每 lane 的保护增益，不是设备主音量。',
    fullScale: '满刻度（0.0 dB）',
    belowFull: '低于满刻度 {db} dB',
    draftNone: '草稿：无',
    draftValue: '草稿：{db} dB（未应用）',
    prepare: '准备',
    apply: '应用',
    drop: '放弃',
    busy: '处理中…',
    deviceTitle: '设备音量（MOTU）',
    muteTitle: '静音',
    muteSrc: '/api/mute，立即生效',
    muted: '已静音',
    unmuted: '未静音',
    muteAction: '静音',
    unmuteAction: '解除静音',
    readback: '回读',
    readbackValue: 'muted={value}',
    unknown: '未知',
    lanes: '共 {count} lane',
    handle: '拖动滑块调整电平',
    prepareDone: '已准备草稿',
    applyDone: '已应用到系统',
    dropDone: '已放弃草稿',
    commitMissing: '提交失败：daemon 没有返回提交回执。',
    applyFailed: '应用失败：{reason}',
  }
}

export default messages
