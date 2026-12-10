/** i18n 分片：planV2（zh-CN）—— 终版设计的「方案」页。 */

const messages = {
  planV2: {
    writable: '可写：上传与回滚',
  downloadUnavailable: 'daemon 没有方案下载端点（只有上传/历史/预览）',
  uploadTooBig: '文件超过 4 MiB 上限，未上传',
  uploadBadMagic: '不是 khaen 方案文件（缺少 KHAENPLN 头），未上传',
  uploadOk: '已上传并落盘（sha256 {sha}…），尚未生效',
  uploadFailed: '上传失败：{reason}',
  rollbackHint: '回滚会创建一个新版本，历史保留',
  rollbackOk: '已回滚：新版本基于 v{version}，历史保留',
  rollbackFailed: '回滚失败：{reason}',
    tab: {
      plan: '方案',
      struct: '结构',
      attr: '通道属性'
    },
    struct: {
      inputs: '输入通道',
      outputs: '输出通道',
      readonlyHint: '只读：编辑在 AES67 输入页',
      noStreams: '当前没有 AES67 输入流',
      group: '组播地址',
      port: '端口',
      channels: '声道',
      map: '映射起点',
      name: '名称',
      summary: '共 {streams} 条流 · {channels} 声道',
      editHint: '改这些要热重配：请到「AES67 输入」页修改，本页不重复提供编辑入口（单一编辑者）。',
      usedHint: '已用 {used} / {total}',
      unassigned: '未分配',
      outputEditHint: 'DAC 角色在「设备与映射」页分配；改角色同样要热重配。'
    },
    attr: {
    sharedHint: '与「通道属性」页共用同一份实现',
      title: '通道属性',
      readonlyHint: '只读：编辑在通道属性页',
      unavailable: 'daemon 未上报 channels[]，通道属性不可用',
      label: '标签',
      polarity: '极性',
      delay: '延迟 ms',
      level: '电平 dB',
      unassigned: '未分配',
      editHint: '极性与滤波改动在块边界生效、不需要热重配：编辑入口在「通道属性」页。'
    },
    title: '方案',
    sub: '只回答「用哪一套处理方案」',
    readonly: '只读',
    current: '当前方案',
    sourceTag: '来源 {source}',
    graphId: 'graph_id',
    version: '版本',
    latency: '延迟样本',
    segments: '段数',
    noPlan: '还没有已生效方案',
    download: '下载 plan',
    upload: '上传方案…',
    openHistory: '在新标签打开历史',
    history: '历史与回滚',
    historyHint: '回滚创建新版本，不删除历史',
    colVersion: '版本',
    colSource: '来源',
    colTime: '时间',
    colAction: '操作',
    currentRow: '现役',
    rollback: '回滚',
    notAvailable: '该操作尚未接入',
    unknown: '未知',
    refresh: '刷新',
    empty: '没有历史版本'
  }
}

export default messages
