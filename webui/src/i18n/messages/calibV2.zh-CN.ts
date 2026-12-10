/** i18n 分片：calibV2（zh-CN）—— 终版设计的 5 步校准向导。 */

const messages = {
  calibV2: {
    title: '校准向导',
    sub: '测一次真实的房间响应，再决定要听成什么样',
    running: '运行中',
    idle: '空闲',
    unknown: '未知',
    unreported: '未上报',
    step: { type: '类型', audible: '可闻授权', params: '阶段与参数', run: '运行', result: '结果' },
    next: '下一步',
    back: '上一步',
    cancel: '取消',
    needAudible: '请先勾选「我确认现在可以出声」——真实测量会发声，daemon 也拒绝静默请求',
    badChannels: '通道号必须是 0–21 的整数，逗号分隔',
    badLevel: '电平必须在 −60 到 −1 dBFS 之间',
    startFailed: '开始失败：{reason}',
    started: '已开始测量（job {id}）',
    cancelled: '已取消',
    cancelFailed: '取消失败：{reason}',
    muted: '已静音（软件静音）',
    notMuted: '未静音',
    s1: {
      title: '第 1 步 · 选择类型',
      hint: '同一时刻只允许一个 active job；冲突返回 409 并回显现有 job',
      targetNote: '目标曲线不在这里选：先测完，再在第 5 步对着实测结果画一条你想听的曲线。'
    },
    kindFull: '完整 full',
    kindRetest: '复测 retest',
    kindEmperor: 'emperor 多阶段',
    retestWhy: 'daemon 只提供 single_point_offline / single_point_rt_host 两种 job kind，没有 retest，不假装有',
    emperorWhy: 'emperor 多阶段 job 尚未在 daemon 落地（没有对应 kind 与阶段表），不假装有',
    label: '标签',
    labelPlaceholder: '例如 客厅-夜间（仅备注，不上传）',
    s2: {
      title: '第 2 步 · 可闻扫频授权',
      hint: 'real_audio=true · backend=alsa · 每段 ≤ 10 s，段间静音',
      muteNow: '当前静音',
      after: '结束后',
      jobs: '已有任务',
      confirm: '我确认现在可以出声（audible_sweep_authorized）',
      restore: '恢复静音（原样）',
      busy: '已有任务在跑（{id}）：daemon 会回 409，先等它结束或取消。'
    },
    s3: {
      title: '第 3 步 · 阶段与参数',
      hint: 'rt-host 单点测量：validate → sweep_capture → quality_check → solve_g → compile → bundle',
      stages: '将运行',
      estimate: '预计时长',
      channels: '测量通道（可选，0–21，逗号分隔）',
      level: '扫频电平 dBFS（可选）',
      levelAuto: '留空 = rt-host 自己决定',
      start: '开始校准'
    },
    starting: '正在开始…',
    s4: {
      loadingDetail: '正在读取任务详情（{id}）…',
      title: '第 4 步 · 运行中',
      hint: '步骤如实映射 daemon 的阶段，不允许跳过步骤直接成功',
      noJob: '还没有任务：回到第 3 步开始',
      singlePoint: 'daemon 的 rt-host job 是一次单点测量：没有逐点添加 / 重测 / 删除的 API，所以这里不画点位。',
      toResult: '完成，查看结果'
    },
    s5: {
      title: '第 5 步 · 结果',
      hint: 'verdict 来自真实计算；FAIL 不掩盖',
      restart: '重新开始'
    },
    jobId: '任务',
    jobKind: '类型',
    colEngine: '引擎',
    colStatus: '状态',
    colId: '任务',
    colCreated: '创建',
    history: '历史任务（{count}）',
    historyEmpty: '还没有任务'
  }
}

export default messages
