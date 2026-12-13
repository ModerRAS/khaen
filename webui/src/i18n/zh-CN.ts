/**
 * zh-CN —— **源语言**（唯一事实来源）。
 *
 * 规则（PLAN §12.2）：
 * - 键命名 <scope>.<page|component>.<key>，全部界面文案必须走这里，不在 .vue 里硬编码；
 * - en-US 必须与本文件键集完全对等（scripts/i18n-check.mjs 强制，vue-tsc 也用 Messages 类型把关）；
 * - 后端稳定错误码（如 E_DEVICE_RATE_MISMATCH）在前端映射成本地化文案，原始 message 只作详情。
 */
const messages = {
  speakerTestUi: {
    kind: '测试音类型',
    kindSine: '正弦 1 kHz',
    kindNoise: '噪声',
    cardTitle: '逐喇叭测试',
    cardHint: '每行点一次播 1.5 秒 −30 dBFS，确认这只喇叭接的是哪个口；同一时刻只响一只。',
    testAll: '全部依次测',
    stopAll: '停止',
    play: '播放',
    stop: '停止',
    unassigned: '未分配',
    busy: '正在校准，稍后再试',
    notWired: '后端未接入喇叭测试：{reason}',
    noReason: 'daemon 未给出原因',
    capabilityUnknown: '能力快照里没有测试音状态（/api/meta 未上报 speaker_test）：能不能播只能由一次请求确定，失败会显示 daemon 原文。',
    gateDenied: '出声门禁拒绝：{reason}',
    failed: '测试失败',
    failedReason: '测试失败：{reason}'
  },
  attrsPanel: {
    editable: '可编辑',
    bannerTitle: '最近一次校准',
    bannerValue: '{time} · 版本 {version}',
    bannerUnknown: 'daemon 未上报校准时间',
    bannerNote: '下列极性/延迟/电平为校准算出的结果；手动改动会标记并作为下次校准的起点。',
    gotoCalibration: '去校准 →',
    showUnassigned: '显示未分配通道',
    changes: '{count} 项改动',
    undo: '撤销改动',
    apply: '应用',
    applying: '应用中 {done}/{total}',
    applyBusy: '引擎正忙（409）：稍后再点应用，已应用的通道不会回滚',
    applyBusyCode: '{busy}；daemon 原文：{reason}',
    applyRolledBack: '{failure}；已按相反顺序回滚前 {rolled} 项，未生效。',
    applyRollbackFailed: '{failure}；且已应用的部分**回滚失败**（{reason}）：请刷新后人工核对脏通道：{dirty}',
        attrsReadbackMismatch: '回读与预期不一致：{dirty}（daemon 接受了写入，但回读不是这个值；草稿保留，可核对后重试）。',
applyFailedAt: '已应用 {done}/{total}，第 {next} 项失败：{reason}',
    forbiddenHint: '会话令牌失效（CSRF 头缺失）：刷新页面重新登录后再试',
    colDevice: '设备',
    colChannel: '通道',
    colRole: '角色',
    colPolarity: '极性',
    colDelay: '延迟 ms',
    colLevel: '电平 dB',
    colHpf: 'HPF',
    colLpf: 'LPF',
    colSource: '来源',
    colTest: '测试',
    polarityTooltip: '用户 {user} × 分频 {crossover} → 生效 {effective}',
    latencyTooltip: '引擎内部延迟 {ms} ms',
    latencyPending: '引擎延迟待定（采样率未知）',
    latencyNone: '无固定延迟',
    unknown: '未知',
    unassigned: '未分配',
    partial: '部分缺失',
    coeffsStale: '系数待重算',
    coeffsStaleTitle: '该通道用旧版系数（rev {rev}，当前 {current}）',
    loading: '正在读取 /api/channels…',
    failed: '读取通道属性失败：{reason}',
    notWired: 'daemon 未上报 channels[]，通道属性不可用。',
    empty: '当前没有通道。',
    footDelay: '延迟按声速折算：1 ms ≈ 34.3 cm（20 °C 空气中 343 m/s）。',
    footFilters: 'HPF、LPF 由「低音分配」决定，这里只读。',
    draftInvalid: '有 {count} 个输入不是有效数字：先改正再应用（应用按钮已拦住，不会静默跳过这些值）。',
    draftInvalidCell: '不是有效的数字：改正后才能应用；清空输入框 = 撤销该字段的本地改动。',
    draftClearHint: '清空输入框 = 撤销该字段的本地改动（daemon 没有「清除为未设置」的写接口）。'
  },
  app: {
    name: 'khaen',
    tagline: '实时音频 DSP 引擎控制台',
    version: '版本 {version}'
  },
  common: {
    dash: '—',
    notWired: '未接入',
    refresh: '刷新',
    cancel: '取消',
    confirm: '确认',
    close: '关闭',
    loading: '加载中',
    unknown: '未知',
    yes: '是',
    no: '否',
    none: '无',
    retry: '重试',
    gapTask: '（任务 {task}）'
  },
  nav: {
    overview: '概览',
    volume: '音量与静音',
    plan: '方案',
    devices: '设备与映射',
    bass: '低音分配',
    attrs: '通道属性',
    mode: '工作模式',
    channels: '方案与声道',
    aes67: 'AES67 输入',
    routing: '路由矩阵',
    layout: '内容布局',
    speakers: "音频映射",
    format: '音频格式',
    calibration: '校准',
    system: '系统信息',
    logs: '日志'
  },
  navGroup: {
    main: '主功能',
    system: '系统'
  },
  pages: {
    pendingDesc: '页面骨架已就位，等待后端接口接入。数据归属与联动见 HANDOFF FRONTEND-SPEC。',
    pendingTruth: '待接入',
  },
  ui: {
    channelTable: {
      device: '设备',
      channel: '通道',
      role: '角色',
      polarityLabel: '极性',
      delay: '延迟',
      level: '电平',
      hpf: 'HPF（低切）',
      lpf: 'LPF（低通）',
      source: '来源',
      empty: '没有通道数据',
      emptyHint: '先到「设备与映射」确认输出设备与通道：通道清单由 daemon 探测决定，前端不补。',
      polarity: { normal: '正相', inverted: '反相' },
    },
    role: { unassigned: '未分配' },
    crossover: {
      channel: '通道',
      hpf: '低切 Hz',
      hpfSlope: '低切斜率',
      lpf: '低通 Hz',
      lpfSlope: '低通斜率',
      source: '来源',
      invalidRange: '{channel}：低切（{hpf} Hz）不得高于低通（{lpf} Hz）',
      empty: '没有分频配置',
      emptyHint: '分频表跟随「低音分配」的保存结果；先在那里建立谁的低音进哪只炮，再填低切/低通。',
      slope: { lr2: 'LR2', lr4: 'LR4', lr8: 'LR8', bw2: 'BW2', bw4: 'BW4', linear: '线性相位' },
    },
  },
  valueSource: {
    calibration: '校准',
    manual: '手动',
    default: '默认',
  },
  applyBar: {
    dirty: '{n} 项改动',
    undo: '撤销',
    reset: '恢复原值',
    waiting: '等待生效…',
    apply: '应用',
  },
  shell: {
    collapse: '收起侧栏',
    expand: '展开侧栏',
    menu: '打开导航',
    hostLinkNotWired: '控制通道未接入',
    hostLinkConnected: '控制通道已连接',
    hostLinkStale: '控制通道状态过期',
    footerWeb: 'web {version}',
    footerDaemon: 'daemon {version}',
    footerDaemonUnknown: 'daemon —',
    upgradeAvailable: '有新版本，点此刷新',
  },
  topbar: {
    runState: '运行状态',
    plan: '方案版本',
    deviceRate: '设备速率',
    changePassword: '修改密码',
    logout: '退出登录',
    userMenu: '用户菜单',
    themeToggle: '切换深浅色',
    version: '版本',
    versionHint: 'release 版本（来自 daemon /healthz）；未知时不显示数值'
  },
  theme: {
    label: '主题',
    system: '跟随系统',
    dark: '深色',
    light: '浅色',
    toggleToDark: '切换到深色',
    toggleToLight: '切换到浅色'
  },
  locale: {
    label: '语言',
    zhCN: '简体中文',
    enUS: 'English'
  },
  status: {
    running: '运行中',
    faulted: '故障',
    muted: '已静音',
    safe: '安全态',
    unknown: '未知'
  },
  truth: {
    actual: '实测',
    demo: '示意',
    notWired: '未接入',
    unreported: '未上报'
  },
  fault: {
    title: '运行时故障',
    desc: '来自 /api/status 顶层 fault（rt-host 结构化安全故障）；null = rt-host 明确上报当前没有锁存故障。',
    wizardTitle: '运行时故障（/api/status）',
    wizardDesc:
      '本步测量所处的运行时故障：字段来自 /api/status 顶层 fault（不是本 job 的回执）；「可恢复」只表示恢复类别，不代表已恢复。',
    jobTitle: '本 job 上报的故障',
    jobDesc: '来自本 job 详情顶层 fault 字段；后端未上报该字段时改用 /api/status 的运行时故障。',
    none: '无锁存故障（rt-host 明确上报 fault = null）。',
    unreportedReason: '故障未上报：{reason}',
    unreportedNoReason: '故障未上报：后端没有提供结构化 fault（旧 rt-host 或 file 回退）；这不等于「没有故障」。',
    malformed: '故障字段结构异常，无法解析（{detail}）；不据此推断是否发生过故障。',
    unknownValueHint: '（后端未定义的取值，原样显示）',
    recoverableNote: '「可恢复」只表示恢复类别，故障此刻尚未清除——不写成「已恢复」。',
    field: {
      scope: '作用域',
      recoverability: '恢复类别',
      recoverable: '可恢复',
      action: '建议动作',
      bypass: '可由校准绕过',
      block: '首次发现块号',
      reason: '原因码',
      message: '后端说明'
    },
    scope: {
      input: '输入',
      output: '输出',
      processor: '处理器',
      device: '设备',
      plan: '方案',
      config: '配置'
    },
    recoverability: {
      automatic: '自动恢复',
      controlPlane: '需控制面操作',
      restartRequired: '需重启进程',
      hardwareRequired: '需人工处理硬件'
    },
    recoverabilityHint: {
      automatic: '数据面条件恢复后自动清除（例如输入重新有流、欠载计数归零）。',
      controlPlane: '需要控制面显式动作才能清除（例如重试设备或重载方案）。',
      restartRequired: '需要改配置/方案并重启进程。',
      hardwareRequired: '需要硬件/现场人工处理（例如设备不在位）。'
    },
    action: {
      enterCalibrationOrResumeInput: '进入校准或恢复输入后继续',
      retryDevice: '重试设备',
      reloadPlan: '重载方案',
      restartProcess: '重启进程',
      manualOnly: '只能人工处理'
    },
    recoverable: {
      yes: '可恢复（尚未恢复）',
      no: '不可自动恢复'
    },
    bypass: {
      yes: '是：校准会先暂停输入并清掉仅输入域的锁存故障',
      no: '否：校准不会绕过该故障（保持 fail-closed）'
    }
  },
  login: {
    pageTitle: '登录',
    title: {
      setup: '初始化管理员密码',
      login: '登录 khaen'
    },
    desc: {
      setup: '首次使用：设置管理员密码（至少 {min} 个字符），保存后自动进入控制台。',
      login: '输入管理员密码进入控制台。'
    },
    field: {
      password: '密码',
      confirm: '再次输入密码'
    },
    placeholder: {
      password: '请输入密码',
      confirm: '请再次输入密码'
    },
    action: {
      submitSetup: '设置密码并进入',
      submitLogin: '登录',
      retry: '重试'
    },
    state: {
      checking: '正在检查认证状态…',
      unavailable: '无法连接 daemon'
    },
    validation: {
      required: '请输入密码',
      tooShort: '密码至少 {min} 个字符',
      mismatch: '两次输入的密码不一致'
    },
    notice: {
      sessionExpired: '会话已过期，请重新登录。',
      alreadyConfigured: '管理员密码已设置，请直接登录。',
      passwordChanged: '密码已修改，所有会话已失效；请用新密码重新登录。'
    },
    footer: {
      version: '版本 {version}',
      build: '构建 {id}'
    }
  },
  error: {
    auth: {
      invalidCredentials: '密码错误，请重试',
      invalidCurrentPassword: '当前密码不正确',
      rateLimited: '尝试次数过多（每分钟最多 5 次），请稍后再试',
      alreadyConfigured: '管理员密码已设置，请直接登录',
      notConfigured: '服务端尚未初始化管理员密码，请刷新页面重试',
      csrfInvalid: '请求校验失败，请刷新页面后重试',
      validation: '提交内容不合法',
      unauthenticated: '请先登录',
      sessionExpired: '会话已过期，请重新登录',
      network: '无法连接 daemon（后端未启动或网络中断），请检查后重试',
      server: '服务器错误，请稍后重试',
      unknown: '未知错误，请重试'
    },
    status: {
      network: '无法获取状态：daemon 不可达（后端未启动或网络中断），请检查后重试。',
      timeout: '获取状态超时，请重试。',
      unauthorized: '会话已过期，请重新登录。',
      server: 'daemon 返回服务器错误，请稍后重试。',
      invalidResponse: 'daemon 返回的状态结构不合法（不是 khaen-status/v1），已拒绝显示。',
      unknown: '获取状态失败，请重试。'
    },
    calibration: {
      network: '无法连接 daemon（后端未启动或网络中断），请检查后重试。',
      timeout: '校准请求超时，请重试。',
      unauthorized: '会话已过期，请重新登录。',
      notWired: '校准后端尚未接入：该操作不可用（不展示假数据/假成功）。',
      busy: '已有校准 job 正在进行，请等待完成或取消后再试。',
      conflict: '当前状态不允许该操作（可能已应用/已回滚/未满足前置条件），请刷新后重试。',
      notFound: '目标不存在（job/上传/产物可能已被删除）。',
      invalidRequest: '请求参数不合法，请检查表单后重试。',
      uploadTooLarge: '上传文件超过大小上限（64 MiB）。',
      unsupportedFormat: '不支持的文件格式：校准输入要求 48 kHz / 16–24 bit / 单声道或双声道 WAV。',
      server: 'daemon 返回服务器错误，请稍后重试。',
      invalidResponse: 'daemon 返回的校准数据结构不合法，已拒绝显示。',
      unknown: '校准操作失败，请重试。'
    },
    system: {
      network: '无法获取系统信息：daemon 不可达（后端未启动或网络中断），请检查后重试。',
      timeout: '获取系统信息超时，请重试。',
      unauthorized: '会话已过期，请重新登录。',
      invalidResponse: 'daemon 返回的系统信息结构不合法，已拒绝显示。',
      disabled: '后端未允许该操作（如需重启，daemon 需以 KHAEN_ALLOW_RESTART=1 启动）。',
      unavailable: '后端未接入该能力（journalctl / systemctl 不可用或尚未实现）：不展示假数据。',
      validation: '提交内容不合法，请检查后重试。',
      server: '服务器错误，请稍后重试。',
      unknown: '系统信息操作失败，请重试。'
    },
    control: {
      network: '无法连接 daemon（后端未启动或网络中断），请检查后重试。',
      timeout: '控制请求超时，请重试。',
      unauthorized: '会话已过期，请重新登录。',
      hostLinkUnavailable:
        'daemon 与 rt-host 的控制通道不可用（控制 socket 不可达）：写操作未发送，页面不会显示假成功。',
      unsupported: '后端明确不支持该操作（unsupported）：不会假装成功。',
      notWired: '该能力尚未接入 daemon（not_wired）：不展示假数据。',
      noBasePlan: '还没有已生效的方案可作为音量补丁的基线（no_base_plan）：请先在方案页应用一份方案。',
      tokenInvalid: 'engine_token 无效或草稿已被替换（engine_token_invalid）：请重新准备。',
      admissionRejected: '方案补丁被准入拒绝（admission_rejected）：请调整增益后重试。',
      noHistory: '没有可回滚的历史版本（no_history）。',
      notFound: '找不到目标资源（后端可能尚未实现该端点）。',
      invalidRequest: '请求参数不合法（bad_request）：请检查输入后重试。',
      conflict: '当前状态不允许该操作（冲突），请刷新后重试。',
      server: 'daemon 返回服务器错误，请稍后重试。',
      invalidResponse: 'daemon 返回的控制面结构不合法，已拒绝显示（不把畸形响应当成功）。',
      unknown: '控制面操作失败，请重试。'
    },
    channels: {
      shaMismatch: '客户端与服务端计算的 sha256 不一致：已拒绝继续（不信任任何一侧）。',
      shaUnavailable: '浏览器不支持 WebCrypto SHA-256：无法完成上传校验（不支持降级为不校验）。',
      planPathUnavailable:
        '上传回执没有 plan_path（stored_path）：daemon 未返回方案的落盘路径，无法调用 POST /api/plan/inspect 或 /api/prepare；页面不猜路径、不伪造预览/草稿。',
    }
  },
  overview: {
    title: '概览',
    subtitle:
      '运行状态、输入/输出统计、当前方案与控制通道。数据来自 daemon 的 /api/status 聚合，5 秒轮询，页面隐藏时暂停。',
    error: {
      title: '无法获取运行状态'
    },
    band: {
      runState: '运行状态',
      lastError: '最近错误',
      hostLink: '控制通道',
      lastUpdate: '最后更新 {time}',
      neverUpdated: '尚未刷新',
      noError: '无'
    },
    hostLink: {
      connected: '已连接',
      stale: '已过期',
      disconnected: '已断开',
      disconnectedStale: '已断开（状态过期）'
    },
    notice: {
      stale: '控制通道状态过期（连接={connected}，新鲜度={age}）；当前显示的是最后一次成功获取的数据。',
      hostLinkNotWired: '控制通道不可用：host_link 字段全部为 null；变更控制需要 daemon 与 rt-host 的控制通道恢复。',
      hostLinkNotWiredReason: '控制通道不可用：{reason}',
      refreshFailed: '刷新失败：{message}（最后成功更新 {time}）。仍在显示最后一次成功获取的数据。'
    },
    uptime: {
      withDays: '{d} 天 {h} 时 {m} 分 {s} 秒',
      withoutDays: '{h} 时 {m} 分 {s} 秒'
    },
    calibration: {
      none: '尚无记录'
    },
    device: {
      present: '在位',
      absent: '不在位'
    },
    plan: {
      source: {
        upload: '上传',
        calibration: '校准'
      }
    },
    copy: {
      action: '复制',
      copied: '已复制',
      failed: '复制失败（浏览器未允许访问剪贴板）'
    },
    notWiredList: {
      title: '未接入项（daemon 上报）',
      desc: '以下能力由 /api/status 的 not_wired 如实上报为未接入，页面不展示假数据。'
    },
    card: {
      runtime: {
        title: '运行状态',
        desc: 'rt-host 块引擎状态与 uptime',
        field: {
          state: '状态',
          muted: '静音',
          safe: '安全态',
          blocks: '已处理块数',
          uptime: '运行时长'
        }
      },
      input: {
        title: '输入统计',
        desc: 'AES67 接收端计数与欠载',
        field: {
          packets: '收包数',
          underruns: '欠载次数',
          underrunRate: '欠载率',
          jitterFill: '抖动缓冲填充',
          ssrc: 'SSRC',
          queueFullDrops: '队列满丢弃',
          recvErrors: '接收错误'
        }
      },
      output: {
        title: '输出统计',
        desc: 'ALSA 播放计数与 xrun',
        field: {
          blocks: '播放块数',
          xruns: 'xrun',
          errors: '输出错误',
          bytes: '输出字节'
        }
      },
      plan: {
        title: '当前方案',
        desc: '已应用的方案文件与版本',
        field: {
          graphId: 'graph_id',
          sha256: 'sha256',
          version: '版本',
          latencySamples: '延迟（samples）',
          appliedAt: '应用时间',
          source: '来源'
        }
      },
      format: {
        title: '格式与设备',
        desc: '方案速率、设备回读与实际输出格式',
        field: {
          planRate: '方案速率',
          deviceRate: '设备速率',
          rateAsserted: '速率已确认',
          blockFrames: '块长',
          channels: '声道数',
          encoding: '编码',
          deviceId: '设备 id',
          deviceState: '设备状态',
          deviceCard: 'ALSA 卡',
          rateReadback: '速率回读'
        }
      },
      aoip: {
        title: 'AES67',
        desc: 'AoIP 接收参数与通道映射',
        field: {
          group: '组播地址',
          port: '端口',
          pt: 'payload type',
          channels: '接收声道',
          map: '通道映射'
        }
      },
      calibration: {
        title: '最近校准',
        desc: '最近一次校准 job 与结论',
        field: {
          lastJob: '最近 job',
          verdict: '结论',
          activeJob: '进行中 job'
        },
        stub: '本卡只读展示 daemon /api/calibration/jobs 上报的最近一次 job；拿不到数据时显示未接入原因，不展示假数据。'
      },
      control: {
        title: '控制通道',
        desc: 'daemon ↔ rt-host 控制链路',
        field: {
          connected: '已连接',
          statusAgeMs: '状态新鲜度',
          since: '连接起始时间',
          socket: 'socket 路径'
        },
        notWiredHint: '控制通道不可用：host_link 字段为 null，变更控制需要控制通道恢复。'
      }
    }
  },
  calibration: {
    review: {
      applyState: '应用状态',
      appliedVersion: '已应用版本',
      before: '应用前（当前运行方案）',
      after: '应用后（job 产物）',
      beforeHint: '应用前快照：失败时回滚到该版本。',
      snapshot: '应用前快照',
      version: '版本',
      graphId: 'graph_id',
      sha256: 'sha256',
      apply: '应用校准方案',
      rollback: '回滚到应用前版本',
      noJob: '没有可应用的 job。',
      exportConfig: '导出配置 JSON',
      applyReceipt: '最近应用回执',
      rollbackReceipt: '最近回滚回执',
      appliedAt: '应用时间',
      restoredVersion: '恢复版本',
      ack: '回执类型',
      ackActual: 'actual（真实生效）',
      ackSynthetic: 'synthetic（模拟提交）',
      confirmApply: {
        title: '应用校准方案？',
        message: '将把 job 产出的方案 prepare → commit 到运行方案；应用前会记录快照（当前版本 {version}），失败可回滚。',
        ok: '确认应用'
      },
      confirmRollback: {
        title: '回滚到应用前版本？',
        message: '将把运行方案恢复到应用前版本 {version}（graph_id {graphId}）。',
        ok: '确认回滚'
      },
      appliedToast: '已应用校准方案',
      rolledBackToast: '已回滚到应用前版本',
      blocked: {
        noJob: '没有可应用的 job：先在向导里跑完一次校准，第 5 步需要 job 详情才能判断方案工件。',
        notSucceeded: 'job 还没成功（当前 {status}）：只有 succeeded 的 job 才有可应用的方案。',
        noPlan: 'job 里没有 {artifact} 工件：compile 阶段没有产出可验证的方案，重新跑一次 job 再应用。',
        alreadyApplied: '该方案已经应用过（apply_state=applied）：需要换版本请先用「回滚」，不要重复应用。'
      }
    },
    wizard: {
      pageTitle: '校准向导',
      subtitle:
        'Dirac 式 8 步校准向导。每步门禁由 daemon 的 /api/calibration/wizard/state 判定；第 5 步可发起 rt-host 真实测量（C3b1，会出声），solve/design/apply 属 C3b2；缺失能力（多点/ART 等）灰态明示，不伪造进度与结果。',
      stepNav: '向导步骤',
      stepShort: '第 {step} 步',
      stepOf: '第 {current} / {total} 步',
      backToList: '返回校准列表',
      previous: '上一步',
      next: '下一步',
      nextSkip: '下一步（此步未接入）',
      finish: '完成',
      cancelWizard: '取消向导',
      confirmCancel: {
        title: '退出向导？',
        message: '向导配置、测量上传与已完成的步骤会保留在后端；可以随时回来继续。',
        ok: '退出向导'
      },
      unavailable: {
        title: '校准后端未接入',
      },
      error: {
        title: '无法读取向导状态'
      },
      actionError: '操作失败：{message}',
      toast: {
        saved: '校准设置已保存',
        uploaded: '上传完成',
        jobCreated: '分析 job 已创建',
        measurementStarted: '真实测量 job 已创建',
        jobCancelled: 'job 已取消'
      },
      device: {
        desc: '数据来自 /api/status（设备 / 格式 / 控制通道），本步门禁由 daemon 判定。',
        device: '设备',
        deviceState: '设备状态',
        deviceCard: 'ALSA 卡',
        deviceRate: '设备速率',
        rateAsserted: '速率已确认',
        hostLink: '控制通道',
        hostLinkAge: '状态新鲜度',
        runState: '运行状态',
        channels: '输出声道数',
        encoding: '编码',
        noStatus: '尚未获取 /api/status 数据（后端未接入或请求失败），本步不显示任何数值。',
        statusError: '无法获取 /api/status：{message}'
      },
      channels: {
        desc: '只读展示 /api/status 与 /api/channels 的格式/声道事实；当前值拿不到时显示未接入原因，不展示假数据。',
        notAvailable: '/api/channels 不可用：本步只读展示，写入请使用「方案与声道」页的热重配两阶段。',
        noMapping: '不展示也不伪造声道映射：只显示 daemon 上报的 mapping；未知时显示原因。',
        readOnly: '本步只读，不产生任何配置。',
        planRate: '方案速率',
        deviceRate: '设备速率',
        channels: '输出声道数',
        encoding: '编码',
        aes67Channels: 'AES67 接收声道',
        aes67Map: 'AES67 声道映射',
        aes67Group: 'AES67 组播地址',
        aes67Port: 'AES67 端口',
        task: '缺失能力'
      },
      mic: {
        desc: '上传麦克风校准文件、选择朝向与目标曲线、设置单点参数；保存后由 daemon 判定本步门禁。',
        file: '麦克风校准文件',
        fileHint: 'UMIK-1 校准 txt（≤ 1 MiB）；上传后显示服务端计算的 SHA-256。',
        fileSelect: '选择校准文件',
        fileTooLarge: '校准文件超过 1 MiB 上限',
        savedSha: '已保存 SHA-256',
        filename: '文件名',
        device: '麦克风采集设备',
        deviceHint: 'ALSA 设备名（如 hw:CARD=U18dB,DEV=0）；只允许本机真实设备，不伪造枚举。',
        serial: '麦克风序列号',
        serialHint: '必须与校准文件首行 SERNO 一致；上传后自动预填，可修改。',
        parsed: '服务端解析',
        parsedValue: 'SERNO {serno} · {points} 点',
        rtHost: 'rt-host UMIK 状态',
        rtHostAvailable: 'rt-host 已声明并可用 UMIK（真实测量就绪）',
        orientation: '麦克风朝向',
        orientation0: '0°（指向声源）',
        orientation90: '90°（指向天花板）',
        targetMode: '目标曲线',
        targetFlat: 'flat（平坦）',
        targetTilt10: 'tilt10（−10 dB 于 20 kHz）',
        centers: '中心频率（Hz，逗号分隔）',
        centersHint: '1/3-oct 中心频率，最多 64 个；默认 25 Hz–20 kHz（30 个）。',
        tolerance: '容差（dB）',
        minBands: '最少频段数',
        save: '保存设置',
        saving: '正在保存…',
        savedAt: '已保存（{time}）',
        notSaved: '尚未保存',
        validation: {
          deviceRequired: '请填写麦克风采集设备（ALSA 设备名）',
          serialRequired: '请填写麦克风序列号',
          micRequired: '请先上传麦克风校准文件',
          orientationRequired: '请选择麦克风朝向',
          targetRequired: '请选择目标曲线',
          centersRange: '中心频率必须是 1–24000 Hz 的数字（逗号/空格分隔）',
          centersTooMany: '最多 64 个中心频率',
          toleranceRange: '容差必须在 0.1–24 dB 之间',
          minBandsRange: '最少频段数必须是 1–64 的整数'
        }
      },
      positions: {
        desc: 'khaen P1 只支持单点（皇帝位）；多点与 ART 不在本版本目标内。',
        single: '单点（皇帝位）',
        singleDesc: '固定主听音位；本版本唯一支持的测点方案。',
        selected: '已确认',
        notSelected: '待确认（需先保存第 3 步设置）',
        multi: '多点测量',
        multiReason: 'khaen 目标不含多点：需要多点测量后端。',
        art: 'ART（主动房间处理）',
        artReason: 'ART 需要多点测量与支持组，khaen 当前没有对应后端。'
      },
      measure: {
        desc: '第 5 步有两条互不替代的路径：rt-host 真实测量（主路径，C3b1，会出声，需显式 audible 授权）与离线 WAV 上传（离线/CI）。',
        baseline: 'baseline（校准前）',
        applied: 'applied（校准后）',
        hint: '48 kHz / 16–24 bit / 单声道或双声道；≤ 64 MiB。',
        select: '选择 WAV',
        format: '格式',
        duration: '时长',
        formatValue: '{rate} / {bits} bit / {channels} ch',
        savedBaseline: '已保存 baseline',
        savedApplied: '已保存 applied',
        availability: {
          micProfile: 'MicProfile（第 3 步保存）',
          profileValue: '{device} · SERNO {serial}',
          profileMissing: '尚未保存 MicProfile（真实测量会被 daemon 拒绝：409 mic_profile_missing）',
          profileReason: 'daemon 未保存 profile 的原因',
          rtHost: 'rt-host UMIK 状态',
          available: 'rt-host 可用（真实测量就绪）',
          unavailable: 'rt-host 不可用',
          notLoaded: '尚未获取 rt-host 状态（点击刷新重试）',
          unavailableTitle: 'rt-host 真实测量不可用',
          statusErrorTitle: '无法获取 rt-host 状态',
          refresh: '刷新状态'
        },
        realtime: {
          title: 'rt-host 真实测量（single_point_rt_host）',
          desc: '由 rt-host 在真实设备上播放扫频、由 UMIK 采集；进度与产物全部来自 daemon 的真实 job（无假进度）。',
          audibleHint: '会出声：开始前必须确认 audible 授权（P08）。',
          audibleConfirmTitle: '确认开始真实测量？',
          audibleConfirmMessage: '真实测量会让 rt-host 通过设备播放可闻扫频，并由 UMIK 采集。请确认当前在允许出声的时间窗内、现场安全，再继续。',
          audibleConfirmOk: '确认出声并开始',
          start: '开始真实测量',
          starting: '正在创建 job…',
          creating: '已发出创建请求，正在获取真实 job 状态…',
          advanced: '高级设置（默认省略，由 rt-host 配置决定）',
          channels: '测量通道（逗号分隔）',
          channelsPlaceholder: '留空 = rt-host 的 KHAEN_CAL_CHANNELS',
          channelsHint: '非空、≤22 项、非负整数、不重复；留空则由 rt-host 配置决定。',
          channelsInvalid: '测量通道不合法：需要非空、≤22 项、非负整数且不重复（或留空省略）。',
          levelDbfs: '扫频电平（dBFS）',
          levelHint: '留空 = rt-host 自己的电平；显式值必须在 -60 … -1 dBFS。',
          levelInvalid: '扫频电平不合法：必须在 -60 … -1 dBFS 之间（或留空省略）。',
          omittedHint: '留空即省略该字段，由 rt-host 配置决定；页面不会替 daemon 编造默认值。',
          jobId: 'job id',
          kind: 'job 类型',
          progress: '真实进度',
          currentStep: '当前步骤',
          engine: '引擎',
          cancel: '取消测量',
          cancelConfirmTitle: '取消真实测量？',
          cancelConfirmMessage: '将取消进行中的测量 job {id}；daemon 会协作式停止并调用 cal_leave，已完成步骤保留。',
          jobFailedTitle: '真实测量失败',
          jobCancelledTitle: '真实测量已取消',
          jobCancelledDesc: '已恢复到校准前模式；可重新发起测量。',
          succeededTitle: '真实测量完成',
          failedTitle: '真实测量请求失败',
          errorCode: '稳定错误码',
          artifacts: '产物（可下载）',
          noArtifacts: '该 job 没有产物（失败/取消或后端未产出）。',
          download: '下载',
          c3b2Note: '真实测量 job 现在包含 solve_g 与 compile：design/plan 标 PREDICTED_ONLY（不是实测 PASS，未做 remeasure/holdout）；应用需手动两阶段 prepare→commit，不会自动生效。',
          noPassNote: 'job verdict 为 null 是如实结果（quality.json 记录 available:false + 原因），不是失败。',
          solveUnavailable:
            'rt-host 真实测量 job 现在包含 validate → sweep_capture → quality_check → solve_g → compile → bundle；design/plan 产物标 PREDICTED_ONLY。analysis/design/apply 的 gate 由后端 job/artifact 驱动，apply 仍是用户显式两阶段。'
        },
        offline: {
          title: '离线 WAV（离线 / CI 闭环）',
          badge: '离线 / CI',
          desc: '这是 single_point_offline 路径：上传 baseline/applied 两段 WAV 后由第 6 步创建离线闭环 job；它不会驱动 rt-host 真实测量，两条路径互不替代。'
        },
        errors: {
          micProfileMissing: '请先在第 3 步保存 MicProfile（设备 / 序列号 / 校准文件）。',
          busy: '已有校准 job 正在运行：先等待完成或取消它。',
          notWired: 'daemon 明确报告校准后端未接入：不展示假进度/假结果。'
        },
        parseError: '文件不是可用的 WAV：{message}',
        formatError: '格式不符合校准要求：{message}',
        pairError: '两段录音结构不一致：{message}',
        wavErrors: {
          file_too_large: '文件超过 64 MiB 上限',
          file_too_small: '文件太小，不是有效 WAV',
          not_riff: '不是 RIFF 容器（缺 RIFF 头）',
          not_wave: '不是 WAVE 格式',
          missing_fmt: '缺少 fmt chunk',
          missing_data: '缺少 data chunk',
          unsupported_codec: '不支持的编码（只接受 PCM）',
          bad_sample_rate: '采样率必须是 48 kHz',
          bad_bits: '位深必须是 16 或 24 bit',
          bad_channels: '声道数必须是 1 或 2',
          bad_block_align: 'blockAlign 与声道/位深不一致',
          bad_data_length: 'data chunk 长度非法或被截断',
          format_mismatch: '两段录音的采样率/声道/位深不一致',
          length_mismatch: '两段录音长度不一致（±1 帧以内才接受）'
        }
      },
      analysis: {
        desc: '创建单点离线 job；进度与结果全部来自 daemon 的真实 job 状态（无假进度条）。',
        planSha: '当前方案 sha256（来自 /api/status）',
        planMissing: '当前没有已应用的方案（status.plan.sha256 为 null）',
        uploadsMissing: '需要先在第 5 步上传 baseline / applied 两段 WAV',
        settingsMissing: '需要先在第 3 步保存校准设置',
        start: '开始分析',
        starting: '正在创建 job…',
        retry: '用相同输入重试',
        cancel: '取消 job',
        jobId: 'job id',
        noJob: '尚未创建分析 job。',
        failedTitle: '分析失败',
        cancelledTitle: '分析已取消',
        cancelledDesc: '可重试或返回上一步。',
        errorCode: '稳定错误码',
        cancelConfirm: {
          title: '取消分析 job？',
          message: '将取消进行中的 job {id}；已完成的步骤保留。',
        }
      },
      design: {
        desc: '展示 job 产出的方案摘要、设计残留（FULL / PARTIAL / NONE）与准入结果。',
        noResult: 'job 尚未成功，没有设计产物。',
        nextBlocked: '没有可应用的产物：下一步被门禁阻止。'
      },
      review: {
        desc: '应用前展示 before / after 与快照；应用与回滚都需要二次确认，回执来自 daemon 的真实 commit 结果。'
      }
    },
    pageTitle: '校准',
    subtitle: '只回答「房间调好了吗」',
    subtitleHint:
      '校准 job 列表与 8 步向导。数据来自 daemon 的校准 REST（/api/calibration/*）；后端未接入时该功能静默禁用，不展示假数据。',
    verdict: {
      none: '—'
    },
    engine: {
      label: '引擎：{engine}',
      unreportedReason:
        '引擎来源未上报：daemon 只在 job 成功终态从 measurement.json 回填 engine，运行中或失败时为 null；这不表示校准引擎未接入。'
    },
    jobStatus: {
      queued: '排队中',
      running: '运行中',
      succeeded: '成功',
      failed: '失败',
      cancelled: '已取消'
    },
    jobKind: {
      single_point_offline: '离线闭环（single_point_offline）',
      single_point_rt_host: 'rt-host 真实测量（single_point_rt_host）'
    },
    jobStepStatus: {
      pending: '等待',
      running: '进行中',
      succeeded: '完成',
      failed: '失败',
      cancelled: '已取消',
      skipped: '已跳过'
    },
    applyState: {
      not_applied: '未应用',
      applied: '已应用',
      rolled_back: '已回滚'
    },
    list: {
      title: '校准 job',
      newWizard: '新建校准向导',
      engine: '引擎真实性',
      engineUnknown: '未上报',
      summary: {
        lastJob: '最近 job',
        wizard: '向导状态',
        uploads: '测量上传',
        none: '尚无校准 job',
        backendNotWired: '校准后端未接入',
        wizardStep: '当前第 {step} / 8 步',
        gatesPassed: '门禁通过 {passed} / {total} 步',
        openWizard: '打开向导',
        baseline: 'baseline',
        applied: 'applied'
      },
      emptyTitle: '暂无校准 job',
      emptyDesc: '还没有运行过校准分析；从 8 步向导开始（P1 只支持离线 WAV 闭环）。',
      emptyUnavailableTitle: '校准后端未接入，暂无 job 数据',
      table: {
        id: 'job id',
        kind: '类型',
        status: '状态',
        verdict: '结论',
        created: '创建时间',
        duration: '耗时',
        actions: '操作'
      },
      action: {
        detail: '详情',
        cancel: '取消'
      },
      cancelConfirm: {
        title: '取消校准 job？',
        message: '将取消进行中的 job {id}；已完成的步骤保留，可重新发起分析。',
        ok: '取消 job',
        done: 'job 已取消'
      },
      pageInfo: '第 {page} / {pages} 页 · 共 {total} 条',
      pager: {
        prev: '上一页',
        next: '下一页'
      }
    },
    job: {
      pageTitle: '校准 job 详情',
      back: '返回校准列表',
      created: '创建时间',
      started: '开始时间',
      finished: '结束时间',
      duration: '耗时',
      status: '状态',
      engine: '引擎',
      applyState: '应用状态',
      steps: '状态时间线',
      artifacts: '产物',
      noArtifacts: '该 job 没有产物（失败/取消或后端未产出）。',
      inputs: '输入参数',
      inputsPlanSha: 'plan sha256',
      inputsBaseline: 'baseline 上传',
      inputsApplied: 'applied 上传',
      inputsCenters: '中心频率（Hz）',
      inputsTolerance: '容差（dB）',
      inputsMinBands: '最少频段数',
      error: '失败原因',
      resultTitle: '分析结果',
      applyTitle: '应用 / 回滚',
      loadError: '无法获取 job 详情',
      notFound: 'job 不存在或已被删除；请返回列表重试。'
    },
    step: {
      names: {
        device_check: '设备检查',
        layout_channels: '布局与声道',
        mic_settings: '麦克风与校准设置',
        positions: '测点',
        measurement: '测量',
        analysis: '分析',
        design: '设计',
        review_apply: '回顾 / 应用 / 回滚'
      },
      jobNames: {
        compile: '编译方案',
        levels: '电平/预测',
        closed_loop: '闭环分析',
        validate: '前置校验',
        sweep_capture: '扫频采集',
        quality_check: '质量检查',
        solve_g: '求解设计（PREDICTED_ONLY）',
        bundle: '产物打包'
      }
    },
    gate: {
      title: '门禁',
      passed: '门禁通过',
      blocked: '门禁未通过',
      not_available: '能力未接入',
      missing: '缺少门禁数据',
      lockedStep: '未解锁的步骤',
      task: '后续任务：{task}',
      canContinue: '可以进入下一步。',
      mustFix: '完成本步后进入下一步；原因见上方。',
      canSkip: '该步能力未接入：不产生数据，可继续（灰态步骤）。',
      reason: '原因：{reason}',
      failClosed: 'daemon 未上报本步门禁，按不可继续处理（fail closed）。'
    },
    result: {
      syntheticHint: '当前 job 的引擎为 {engine}：以下数值标为「示意」，不是 khaen 实测。',
      jobVerdictMismatch: 'job 摘要 verdict={job}，result.verdict={result}（以 result 为准）',
      maxDelta: '最大偏差',
      comparedBands: '比较频段',
      missingBands: '缺失频段',
      violations: '违规项',
      bands: '频段明细',
      noBands: '没有频段数据',
      bandHz: '频率（Hz）',
      predicted: '预测（dB）',
      observed: '实测（dB）',
      delta: '偏差（dB）',
      missing: '缺失',
      empty: 'job 尚无结果（result: null）。'
    },
    design: {
      title: '设计摘要',
      residual: '设计残留',
      admission: '准入结果',
      admitted: '已通过准入',
      rejected: '准入未通过',
      planSha: '产物 plan sha256',
      graphId: '产物 graph_id'
    },
    upload: {
      replace: '重新选择',
      uploading: '正在上传…',
      sha256: 'SHA-256',
      bytes: '字节数'
    }
  },
  system: {
    pageTitle: '系统信息',
    logsPageTitle: '日志',
    subtitle:
      '版本与构建、主机、服务、设备、控制通道、日志、诊断与维护。数据来自 daemon 的 /api/system/*；缺失字段如实显示「未接入」，不展示假数据。',
    logsSubtitle:
      'daemon / rt-host 的 journalctl 最近 N 行（只读）。数据来自 daemon 的 /api/system/logs；journalctl 不可用时如实显示「未接入」。',
    actions: {
      refresh: '刷新',
      downloadDiagnostics: '下载诊断 JSON',
      downloading: '正在生成诊断包…',
      openLogs: '打开完整日志',
      backToSystem: '返回系统信息',
      retry: '重试'
    },
    notices: {
      refreshFailed: '刷新失败：{message}（显示的是最后一次成功获取的数据，最后成功更新 {time}）',
      lastUpdate: '最后更新 {time}',
      neverUpdated: '尚未刷新',
      degraded: '后端有 {count} 个字段未上报（null + 原因）：页面如实显示「未接入」，不展示假数据。',
      partialUnavailable: '{count} 项能力未接入（原因见各字段）'
    },
    error: {
      title: '无法获取系统信息'
    },
    version: {
      title: '版本与构建',
      desc: '区分 crate 版本（编译进二进制）、release 版本（部署发布）与 commit；不一致时页面顶部醒目提示。',
      consistent: 'crate 与 release 一致',
      unknown: '无法判定版本一致性（crate 或 release 版本缺失）',
      mismatchBadge: '版本不一致',
      mismatchTitle: '版本不一致：crate {crate} ≠ release {release}',
      mismatchDesc:
        'crate 版本是编译进二进制的 Cargo 版本，release 版本才是实际部署发布的版本。/healthz 与系统信息必须如实区分；请检查发布流程是否注入了 KHAEN_BUILD_VERSION / KHAEN_BUILD_COMMIT。',
      localBuild: '本地构建（release 版本未知）',
      field: {
        crateVersion: 'crate 版本',
        releaseVersion: 'release 版本',
        commit: 'commit',
        buildProfile: '构建 profile',
        rustc: 'rustc',
        target: 'target',
        webuiBuild: 'webui 构建'
      }
    },
    host: {
      title: '主机',
      desc: 'hostname / 内核 / 系统 / uptime / 监听地址（只读采集）。',
      field: {
        hostname: 'hostname',
        kernel: '内核',
        os: '操作系统',
        uptime: '运行时长',
        bind: '监听地址'
      }
    },
    services: {
      title: '服务',
      desc: 'systemd 服务状态（daemon / rt-host）：active / enabled / PID；命令失败如实显示未接入。',
      daemon: 'daemon',
      rtHost: 'rt-host',
      field: {
        active: 'active',
        enabled: 'enabled',
        pid: 'PID'
      }
    },
    devices: {
      title: '设备',
      desc: '/proc/asound 声卡列表；MOTU 设备单独标出。',
      motu: 'MOTU',
      empty: 'daemon 未上报任何声卡（/proc/asound 不可读或未接入）。',
      field: {
        cardId: 'card id',
        driver: '驱动',
        model: '型号',
        channels: '声道',
        rates: '支持速率'
      },
      noRates: '未上报'
    },
    hostLink: {
      title: '控制通道',
      desc: 'daemon → rt-host 控制链路（与概览页 host_link 同源）。',
      field: {
        connected: '已连接',
        statusAgeMs: '状态新鲜度',
        since: '连接起始时间',
        socket: 'socket 路径'
      }
    },
    restart: {
      title: '维护：重启 rt-host',
      desc: '仅当 daemon 以 KHAEN_ALLOW_RESTART=1 启动且后端允许时显示操作；前端负责二次确认（输入确认词）。',
      disabledTitle: '后端未允许重启',
      disabledReason: 'daemon 未启用重启（需要 KHAEN_ALLOW_RESTART=1）：{reason}',
      button: '重启 rt-host',
      running: '正在请求重启…',
      confirmTitle: '重启 rt-host？',
      confirmDesc:
        '将请求 daemon 执行 systemctl restart khaen-rt-host；重启会中断当前播放（约 1–3 秒），状态文件与会话会重新建立。输入下方确认词后提交。',
      confirmWordLabel: '确认词',
      confirmWord: 'restart',
      confirmWordPlaceholder: '输入 {word} 以确认',
      confirm: '确认重启',
      cancel: '取消',
      confirmMismatch: '确认词不正确，操作未提交',
      success: '已请求重启 rt-host',
      lastRestartedAt: '最近重启请求时间',
      daemonTitle: 'daemon 自身重启',
      daemonReason: '不提供 daemon 自身重启（后端未实现，会返回 501）；请通过 systemd/systemctl 在主机上手动操作。'
    },
    password: {
      title: '修改密码',
      desc: '需要当前密码；修改成功后所有会话失效，必须用新密码重新登录。',
      field: {
        old: '当前密码',
        new: '新密码',
        confirm: '再次输入新密码'
      },
      submit: '修改密码',
      busy: '正在修改…',
      success: '密码已修改：会话令牌已更新，用新密码重新登录不会丢改动。',
      writeCheckOk: '已确认改密后写操作可用（新 CSRF 已生效，daemon 正常拒绝了这个空校验请求）。',
      writeCheckFailed: '密码已改，但写操作自检仍然失败：{reason}。请刷新页面用新密码重新登录后再试。',
      validation: {
        required: '请输入当前密码',
        tooShort: '新密码至少 {min} 个字符',
        mismatch: '两次输入的新密码不一致'
      }
    },
    logs: {
      title: '日志',
      desc: 'journalctl -u <unit> -n <N> --no-pager（只读最近 N 行；N 最多 500）。',
      unit: '单元',
      lines: '行数',
      autoRefresh: '自动刷新',
      copy: '复制日志',
      copied: '已复制日志',
      copyFailed: '复制失败（浏览器未允许访问剪贴板）',
      copyEmpty: '没有可复制的日志',
      empty: '日志为空（daemon 没有返回任何行）。',
      unavailableTitle: '日志不可用',
      unavailableReason: 'daemon 无法读取日志：{reason}',
      source: '来源：{source}',
      requested: '请求 {lines} 行',
      truncated: '已截断',
      lastUpdate: '最后更新 {time}',
      loading: '正在读取日志…',
      errorTitle: '无法获取日志'
    },
    diagnostics: {
      success: '诊断包已下载：{filename}',
      failed: '诊断下载失败',
      notWired: '诊断不可用：{reason}'
    }
  },
  control: {
    error: {
      title: '控制面操作失败'
    },
    actions: {
      prepare: '准备（prepare）',
      commit: '提交（commit）',
      committing: '正在提交…',
      abort: '丢弃草稿（abort）',
      aborting: '正在丢弃…',
      retry: '重试'
    },
    toast: {
      committed: '已提交：控制面已生效（设备回读见 /api/status）',
      aborted: '草稿已丢弃'
    },
    surface: {
      volume: '音量（逐 lane 增益）',
      mode: '工作模式',
      format: '音频格式',
      plan: '方案',
      rollback: '回滚'
    },
    receipt: {
      title: '两阶段回执',
      desc: 'prepare 只准备草稿，commit 才在块边界生效，abort 丢弃。回执来自 daemon 控制面转发的 rt-host 结果，不是页面推断。',
      draftTitle: '草稿（已准备）',
      empty: '尚未准备任何草稿。',
      commitTitle: '提交回执',
      commitEmpty: '尚无提交回执。',
      surface: '界面（surface）',
      engineToken: 'engine_token',
      plannedVersion: '计划版本',
      changed: '是否有变化',
      graphId: 'graph_id',
      mode: '目标模式',
      format: '目标格式',
      deviceRestart: '需要重启设备',
      rolledBackTo: '回滚目标版本',
      note: '后端说明',
      version: '生效版本',
      appliedBlock: '生效块号',
      allAck: '全部确认（all_ack）',
      graphDropped: '旧图已丢弃',
      historyCleared: '历史已清空',
      at: '回执时间',
      commitHint: '提交会在下一个块边界原子应用；失败时保留草稿，可重试或丢弃（abort）。'
    },
    format: {
      summary: '{rate} Hz / {block} frames / {channels} ch'
    },
    deviceRestart: {
      title: '需要重启 rt-host 才能在真实设备生效',
      desc: '控制面引擎已按新格式重建；真实 ALSA 设备必须重开 PCM 流（重启 rt-host）后 device_rate 才会变化。页面不会把「控制面已切换」当成「设备已生效」。',
      goto: '去系统页重启 rt-host'
    },
    history: {
      title: '最近操作',
      empty: '暂无操作记录。',
      ok: '成功',
      failed: '失败',
      action: {
        mute: '静音',
        prepare: '准备',
        commit: '提交',
        abort: '丢弃',
        retry: '设备重试'
      }
    }
  },
  volume: {
    pageTitle: '音量与静音',
    subtitle:
      '静音（POST /api/mute，立即生效并回读）与逐 lane 保护增益（POST /api/surface volume → POST /api/commit，两阶段）。控制协议没有主音量与当前逐 lane 增益的读接口，页面如实显示「未接入」，不编数值。',
    actions: {
      refresh: '刷新'
    },
    error: {
      title: '无法获取运行状态'
    },
    band: {
      mute: '静音',
      mutedOn: '已静音',
      mutedOff: '未静音',
      runState: '运行状态',
      planVersion: '方案版本',
      lastUpdate: '最后更新 {time}',
      neverUpdated: '尚未刷新'
    },
    notice: {
      safeReadOnly: '安全态：音量/模式写入已禁用（只保留静音开关作为恢复路径）。',
      safeReadOnlyReason: '安全态：音量/模式写入已禁用（只保留静音开关作为恢复路径）。原因：{reason}',
      faultedReadOnly: '故障态：音量/模式写入已禁用（只保留静音开关作为恢复路径）。',
      faultedReadOnlyReason: '故障态：音量/模式写入已禁用（只保留静音开关作为恢复路径）。原因：{reason}',
      stale: '控制通道状态过期：当前显示的是最后一次成功获取的数据。',
      refreshFailed: '刷新失败：{message}（最后成功更新 {time}）。仍在显示最后一次成功获取的数据。',
      muteUnknown: '无法读取当前静音状态（/api/status state.muted 为 null）：不显示猜测值。'
    },
    mute: {
      title: '静音',
      desc: 'POST /api/mute 立即生效（安全操作）；成功后刷新 /api/status 回读，不显示本地猜测。',
      on: '已静音',
      off: '未静音',
      switch: '静音开关',
      field: {
        readback: '回读（/api/status state.muted）',
        runState: '运行状态',
        appliedBlock: '回执生效块号'
      },
      noReceipt: '尚无静音回执',
      successMuted: '已静音（回读见 /api/status）',
      successUnmuted: '已取消静音（回读见 /api/status）',
      recoveryNote:
        '设备安全锁存后的恢复路径就是显式取消静音：因此故障/安全态下静音开关仍然可用，其它写入被禁用。'
    },
    master: {
      title: '主音量（NOT_AVAILABLE）',
      desc: '控制协议里没有 master volume op',
      reason:
        '控制面没有主音量：/api/surface volume 只接受逐 lane 保护增益 （lane, gain_db），没有单一主音量的字段、存储或回读接口。把「写所有 lane」伪装成主音量会覆盖逐 lane 修剪，因此页面不提供主音量控件，改为逐 lane 增益草稿。',
      field: {
        source: '数据来源',
        task: '对应任务',
        readback: '当前主音量回读'
      },
      sourceValue: 'daemon 控制面（转发 rt-host）',
      taskValue: 'R',
      replacedBy: '替代方案：用右侧「逐 lane 增益」逐个设置并提交；当前实际增益不可读（无读接口）。'
    },
    gains: {
      title: '逐 lane 增益草稿',
      desc: 'POST /api/surface （surface: "volume", data: gains_db） → POST /api/commit，两阶段。当前实际保护增益来自 /api/status.readback（base_plan）；草稿仍从 0 dB 中性值开始，勾选要提交的 lane。',
      readbackAvailable: '当前实际逐 lane 保护增益：来自 base_plan 回读（source={source}）',
      readbackMissing: '当前实际逐 lane 保护增益：未接入（控制协议没有读取 per-lane gains 的 op；不编造 0 dB）',
      current: '当前实际值',
      noLanes: '无法生成逐 lane 滑杆：/api/status 未上报 format.channels（原因：{reason}）。',
      noLanesReasonUnknown: 'daemon 未给出原因',
      toolbar: {
        uniform: '统一值',
        applyUniform: '应用到草稿',
        includeAll: '全选',
        clear: '全部归零'
      },
      count: '共 {count} 个 lane（优先 readback.protection.lanes，拿不到时退回 format.channels）',
      include: '参与本次提交',
      lane: 'lane {lane} 增益',
      patchSummary: '将提交 {count} 个 lane 的增益（未勾选的 lane 保持原值）',
      validation: {
        empty: '请先调整并勾选至少一个 lane',
        lane: 'lane 下标越界或重复',
        gain: '增益必须是 -150…+50 dB 之间的有限数'
      },
      lockedHint: '故障/安全态下禁止写入音量',
      emptyPatchHint: '先拖动滑杆或设置统一值，然后勾选要提交的 lane',
      draftReady: '草稿已准备（计划版本 {version}）：在下方「两阶段回执」提交或丢弃',
      prepared: '音量草稿已准备'
    }
  },
  formatPage: {
    pageTitle: '音频格式',
    subtitle: '只回答「采样率和块长对吗」',
    subtitleHint:
      '当前实际格式来自 /api/status；改格式走 prepare → commit 两阶段。commit 会重建引擎并丢弃正在运行的图，真实设备需重启 rt-host 重开 PCM 后才按新速率运行。',
    actions: {
      refresh: '刷新'
    },
    error: {
      title: '无法获取运行状态'
    },
    band: {
      runState: '运行状态',
      deviceRate: '设备速率',
      rateAsserted: '速率已确认',
      planVersion: '方案版本',
      lastUpdate: '最后更新 {time}',
      neverUpdated: '尚未刷新'
    },
    notice: {
      safeReadOnly: '安全态：格式写入已禁用（避免在安全态继续改配置）。',
      safeReadOnlyReason: '安全态：格式写入已禁用。原因：{reason}',
      faultedReadOnly: '故障态：格式写入已禁用，请先恢复设备。',
      faultedReadOnlyReason: '故障态：格式写入已禁用，请先恢复设备。原因：{reason}',
      rateNotAsserted: '设备速率尚未确认（rate_asserted=false）：设备可能未按方案速率运行。',
      rateMismatch: '方案速率与设备回读速率不一致：设备未按方案速率运行（重启 rt-host 后回读）。',
      stale: '控制通道状态过期：当前显示的是最后一次成功获取的数据。',
      refreshFailed: '刷新失败：{message}（最后成功更新 {time}）。仍在显示最后一次成功获取的数据。'
    },
    current: {
      titleV2: '当前实际',
      asserted: '已断言',
      notAsserted: '未断言',
      title: '当前格式（/api/status）',
      desc: '方案速率、设备速率回读、块长与声道数来自 /api/status。AES67 组地址、端口、载荷类型和映射来自 /api/channels.current。编码没有数据源。',
      sourceHint: '速率与块长来自 /api/status；AES67 来自 /api/channels.current（不读 status 里恒为空的 format.aes67）。',
      aes67Loading: '正在读取 /api/channels，AES67 当前值尚未到达。',
      encodingReason: 'daemon 未上报编码（预留字段，无数据源，留到读回阶段补源）',
      rateNotAsserted: '设备速率尚未确认（rate_asserted=false）',
      retryReadback: '重试回读',
      retryOk: '已请求设备监督器重试并回读',
      retryStillUnasserted: '设备速率仍未确认（rate_asserted 仍为 false）',
      field: {
        planRate: '方案速率',
        deviceRate: '设备速率',
        rateAsserted: '速率已确认',
        blockFrames: '块长',
        channels: '声道数',
        encoding: '编码',
        aes67Channels: 'AES67 接收声道',
        aes67Map: 'AES67 声道映射',
        aes67Group: 'AES67 组播地址',
        aes67Pt: 'AES67 payload type',
        aes67Port: 'AES67 端口'
      }
    },
    apply: {
      commitFailed: '提交失败：daemon 没有返回提交回执，本页草稿仍保留。',
      prepareFailed: '准备失败：daemon 没有返回草稿。',
      applyAction: '应用（立即生效）',
      applied: '已应用（立即生效）',
      applyFailed: '应用失败：{reason}',
      readbackMismatch: '回读与预期不一致：期望 {rate} Hz / {block} 帧，daemon 回读 {gotRate} Hz / {gotBlock} 帧。',
      titleV2: '应用',
      src: '只支持 48k / 96k 与 64 / 128',
      editable: '可编辑',
      prepareAction: '准备格式',
      revert: '还原实际值',
      twoPhaseNote: '点「应用」一步生效（内部先 prepare 再 commit）；不再需要手动「准备」。',
      title: '应用格式',
      desc: 'prepare → commit；后端返回 changed / device_restart_required 如实显示。',
      field: {
        sampleRate: '采样率',
        block: '块长',
        controlFormat: '控制面回执格式'
      },
      frames: 'frames',
      note: '支持的采样率 48k/96k、块长 64/128（后端能力集合）；设备是否真的支持由后端校验，被拒绝时显示稳定错误码。',
      prepared: '格式草稿已准备',
      selectHint: '请选择采样率或块长（至少一项）',
      lockedHint: '故障/安全态下禁止写入',
      restartTitle: '需要重启 rt-host 才能在真实设备生效',
      restartDesc:
        '控制面引擎已按新格式重建，正在跑的图已丢弃；真实 ALSA 设备必须重开 PCM 流（重启 rt-host）后 device_rate 才会变化，重启前页面不把控制面回执当成设备已生效。',
      noControlReceipt: '尚未提交过格式变更（无控制面回执）'
    }
  },
  channels: {
    pageTitle: '方案与声道',
    actions: {
      refresh: '刷新'
    },
    updated: {
      last: '最后更新 {time}',
      never: '尚未刷新'
    },
    band: {
      runState: '运行状态',
      planVersion: '方案版本',
      outputChannels: '输出声道',
      inputChannels: '输入声道'
    },
    notice: {
      refreshFailed: '刷新失败：{message}（显示的是最后一次成功获取的声道数据）',
      statusRefreshFailed: '/api/status 刷新失败：{message}（最后成功更新 {time}）',
      historyUnavailable: '方案历史不可用：{message}',
      inspectUnavailable: '方案预览（/api/plan/inspect）不可用：只显示上传摘要，不伪造段列表/延迟'
    },
    plan: {
      title: '当前方案',
      desc: '来自 /api/status 的 plan 元数据与 /api/plan/history 的当前版本；缺失字段显示「未接入」+ 原因。',
      field: {
        graphId: 'graph_id',
        sha256: 'sha256',
        version: '版本',
        latency: '延迟（samples）',
        appliedAt: '应用时间',
        source: '来源'
      },
      noPlan: '尚无已应用的方案',
      shaUnavailable: '/api/status 不包含 sha256（无数据源）',
      prepared: '方案草稿已准备',
      committed: '方案已提交（回执见下方两阶段卡）'
    },
    output: {
      title: '输出通道与 MOTU 物理映射',
      desc: '来自 /api/channels（rt-host 实际配置 + 当前方案 routing 段）；已知位置才标注 L/R/SL/SR/TF/TFR/LFE，未知位置显示输出序号。',
      field: {
        channels: '输出通道数',
        contentChannels: '输入宽度（plan content）',
        dacMap: 'DAC 映射（0-based）',
        knownLabels: '已知位置标签'
      },
      table: {
        lane: 'lane',
        physical: 'MOTU 输出',
        label: '标签'
      },
      unknownLabel: 'OUT {channel}',
      empty: 'daemon 未上报输出通道/映射（/api/channels 未接入或 rt-host 状态不可用）。',
      mappingUnknown:
        '当前方案的 routing 段未知（mapping=null）：daemon 关联不到已生效方案的路由，页面不画 lane → DAC 映射、不假设直通。'
    },
    input: {
      title: '输入（AES67 / ALSA 采集）',
      desc: '来自 /api/channels.input：mode 说明当前输入是 AES67 收包还是本机 ALSA 采集；AES67 模式下 sdp_sha256 用于核对输入描述符版本，采集模式显示采集块/帧/欠载/xrun 统计。',
      field: {
        channels: '接收声道数',
        map: '通道映射',
        source: '输入来源',
        sdpSha: 'SDP sha256',
        streams: 'AES67 流数',
        mode: '输入模式',
        capture: 'ALSA 采集',
        captureError: '采集最近错误'
      },
      mode: {
        aes67: 'AES67 收包',
        capture: 'ALSA 采集（本机 PCM）'
      },
      captureValue: '{blocks} 块 / {frames} 帧 / {underruns} 欠载 / {xruns} xrun',
      source: {
        sdp: 'SDP 描述符（sdp）',
        settings: '设置文件',
        manual: '手工配置（manual）'
      },
      streamsValue: '{count} 路',
      streamLabel: 'AES67 流 {index}',
      streamSummary: '{group}:{port} · {channels}ch · {packets} 包 / {underruns} 欠载',
      streamSummaryNoStats: '{group}:{port} · {channels}ch · 统计未上报'
    },
    inspect: {
      title: '方案预览（/api/plan/inspect）',
      unavailable: '方案预览不可用：只显示上传摘要（sha/graph_id/段数/延迟），不伪造段列表。',
      accepted: '已通过准入',
      rejected: '准入未通过',
      field: {
        sampleRate: '采样率（Hz）',
        blockSize: '块长（frames）',
        inChannels: '输入声道',
        lanes: 'lane 数',
        dacChannels: 'DAC 声道',
        latency: '编译延迟（samples）',
        compiled: '图编译',
        admission: '准入'
      }
    },
    upload: {
      title: '方案上传（plan ABI v3）',
      desc: '原始 plan 字节（≤ 4 MiB）→ 浏览器算 sha256 → 服务端校验后返回 graph_id/区段名/段数/延迟/落盘路径（stored_path）→ inspect → prepare → commit。上传不会自动应用。',
      select: '选择 plan 文件',
      noFile: '尚未选择文件',
      tooLarge: '文件超过上传上限 {limit}',
      clientSha: '客户端 sha256',
      upload: '上传并校验',
      uploaded: 'plan 已上传并通过 sha256 校验',
      prepare: '准备应用（prepare）',
      ackTitle: '上传回执（服务端）',
      versionUnavailable: '真实 daemon 的上传回执不含目标版本（版本号在 commit 回执 / 历史里产生）。',
      segmentsUnavailable: '该后端只回报区段数（segments 为数字），不回报区段名：不拿数字伪造区段列表。',
      field: {
        sha256: 'sha256（服务端）',
        graphId: 'graph_id',
        version: '目标版本',
        segments: '区段（sections）',
        segmentCount: '区段数',
        latency: '延迟（samples）'
      }
    },
    history: {
      title: '历史与回滚',
      desc: '/api/plan/history 的已生效版本；回滚会创建一个新版本（历史不改写），且必须先 commit 才生效。',
      current: '当前',
      rollback: '回滚到此版本',
      empty: '尚无已生效的历史版本。',
      noSource: '历史接口没有可用数据源（daemon 未上报当前版本/可用版本）：不编造历史。',
      rollbackNote: '回滚 = 版本号递增的新提交：历史保留，回滚后仍需在「两阶段」卡提交（commit）才生效。',
      rollbackPrepared: '已准备回滚到 v{version} 的草稿：提交后生效',
      table: {
        version: '版本',
        graphId: 'graph_id',
        appliedAt: '应用时间',
        source: '来源',
        actions: '操作'
      },
      confirmRollback: {
        title: '回滚到旧版本？',
        message: '将准备回滚到 v{version} 的草稿（版本号递增，历史不改写）；仍需提交（commit）才生效。',
        ok: '准备回滚'
      }
    },
    draft: {
      desc: 'prepare 只准备草稿（含 engine_token/预览），commit 才生效，abort 丢弃；回执来自 daemon 控制面。',
      empty: '尚无方案草稿：上传 plan 并点「准备应用」，或在历史里回滚到旧版本。',
      planHint: '上传方案草稿：提交后 graph_id / 版本号会变化。',
      rollbackHint: '回滚草稿：来自 v{version}（版本号递增，历史不改写）；提交后生效。',
      confirmCommitTitle: '提交方案？',
      confirmCommitMessage: '将把草稿提交为 v{version}（块边界原子换图，apply 后 graph_id 变化）。',
      confirmRollbackTitle: '提交回滚？',
      confirmRollbackMessage: '将把回滚到 v{version} 的草稿提交生效（创建新版本，历史保留）。'
    },
    label: {
      l: 'L',
      r: 'R',
      sl: 'SL',
      sr: 'SR',
      tf: 'TF',
      tfr: 'TFR',
      lfe: 'LFE'
    }
  },
  routing: {
    pageTitle: '路由矩阵',
    lanes: {
      unknownLabel: 'OUT {channel}'
    },
    actions: {
      refresh: '刷新'
    },
    updated: {
      last: '最后更新 {time}',
      never: '尚未刷新'
    },
    band: {
      hostLink: '控制通道',
      hostLinkOk: '已连接',
      hostLinkStale: '状态过期',
      hostLinkUnknown: '未接入',
      runState: '运行状态',
      planVersion: '方案版本',
      matrixLanes: '矩阵 lane',
      outputChannels: 'DAC 输出',
      routedLanes: '已路由 lane'
    },
    notice: {
      statusRefreshFailed: '/api/status 刷新失败：{message}（显示的是最后一次成功数据）',
      channelsRefreshFailed: '/api/channels 刷新失败：{message}（显示的是最后一次成功数据）',
      historyUnavailable: '方案历史不可用：{message}（当前版本/latency 回退来源缺失）',
      hostLinkDown:
        '控制通道不可达或状态过期：rt-host 数据面事实无法回读，本页只显示最后成功快照；路由写入口也不会因此变得可用。',
      noPlan: '尚未读到已应用的方案：矩阵域/输出路由没有事实来源（本页不猜直通映射）。'
    },
    statusUnavailable: '/api/status 未接入：路由页拿不到输入/格式/控制通道事实；请检查会话与 daemon。',
    chain: {
      title: '当前路由链（输入 → 矩阵域 → DAC 输出）',
      desc: '只读诊断：AES67 输入（/api/status.format.aes67）→ 矩阵域（lane 数随 format.channels）→ DAC 物理输出（/api/channels.output + mapping）。没有数据源的字段显示「未接入」+ 原因，不假设 lane i → DAC i 的直通映射。',
      input: {
        title: '输入 · AES67',
        channels: '接收声道数',
        map: '通道映射',
        source: '输入来源',
        sourceSdp: 'SDP 描述符（sdp）',
        sourceManual: '手工配置（manual）'
      },
      matrix: {
        title: '矩阵域',
        lanes: 'lane 数',
        routedLanes: '已路由 lane',
        routes: '路由条目'
      },
      output: {
        title: '输出 · DAC',
        channels: 'DAC 声道数',
        dacMap: 'DAC 映射（0-based）',
        knownLabels: '已知物理位置',
        knownLabelsValue: '{count} 个已知标签位置'
      },
      note: '矩阵域 lane 数来自数据面格式（/api/status.format.channels）；输出声道/DAC 映射来自 /api/channels（rt-host 实际配置 + 当前方案 routing 段）。两者都缺失时本页不画「直通」。'
    },
    plan: {
      title: '计划内 routing 段摘要',
      desc: '组合 /api/status.plan 与 /api/plan/history；routing 段明细来自 /api/channels（mapping / dac_channels）。',
      field: {
        version: '方案版本',
        latency: '延迟（samples）',
        segments: '区段数（segments）',
        graphId: 'graph_id',
        appliedAt: '应用时间',
        source: '方案来源',
        historyCurrent: '历史当前版本'
      },
      versionReason: '运行中方案版本不可读（/api/status 与 /api/plan/history 都没有值）',
      latencyReason: '方案延迟不可读（status 与历史都没有值）',
      historyReason: '方案历史尚未读取或不可用',
      segmentsReason:
        '当前生效方案的区段清单/区段数没有任何只读接口上报：daemon 只在 POST /api/plan/upload 的回执里报告 segments/segment_count，/api/status 与 /api/plan/history 都不含它。本页不把路由条目数冒充区段数；上传/查看入口在 /channels。',
    },
    notWired: {
      title: '后端上报的未接入能力',
      desc: '来自 /api/channels.not_wired 与 /api/status.not_wired 的原始条目（daemon 自己声明的能力缺口）。',
      empty: '后端没有上报未接入条目。',
      source: {
        channels: '/api/channels',
        status: '/api/status'
      }
    }
  },
  planPage: {
    subtitle: '只读展示当前方案：布局、通道角色与通道名。数据来自 GET /api/status 与 GET /api/channels；本页没有任何写入口。',
    actions: {
      refresh: '刷新'
    },
    updated: {
      last: '最后更新 {time}',
      never: '尚未刷新'
    },
    notice: {
      statusUnavailable: '/api/status 不可用：方案与布局信息无法读取（不用旧值冒充当前值）。',
      channelsUnavailable: '/api/channels 不可用：通道角色与 lane 映射无法读取。',
      statusStale: '/api/status 刷新失败：{message}（显示的是最后一次成功数据）',
      channelsStale: '/api/channels 刷新失败：{message}（显示的是最后一次成功数据）'
    },
    reason: {
      notReported: '后端没有上报该字段（reasons 也没有给出原因）',
      noSource: '该接口没有返回数据（未接入或不可用）'
    },
    plan: {
      title: '方案',
      desc: '来自 /api/status.plan 的方案元数据；缺失字段显示「未上报」并带后端原因，不编数值。',
      field: {
        version: '方案版本',
        graphId: 'graph_id',
        sha256: 'sha256',
        latency: '延迟（samples）',
        appliedAt: '应用时间',
        source: '方案来源',
        channelsVersion: '通道接口上报的版本',
        channelsGraphId: '通道接口上报的 graph_id'
      }
    },
    layout: {
      title: '布局',
      desc: '来自 /api/status.readback（控制面 base_plan 的只读回读）：内容布局、分频、矩阵与 DAC 路由；加法字段缺失标「未接入」，字段为 null 标「未上报」。',
      laneSuffix: 'lane',
      foldsValue: '{count} 项',
      matrixValue: '{rows} × {cols}',
      field: {
        sampleRate: '采样率',
        blockFrames: '块长',
        inChannels: '输入声道数',
        outLanes: '输出 lane 数',
        folds: '折叠项（folds）',
        crossoverLanes: '分频 lane 数',
        crossoverFilters: '分频滤波器数',
        matrix: '矩阵（rows × cols）',
        dacChannels: 'DAC 声道数',
        routes: '路由条目',
        source: '回读来源'
      },
      unavailableTitle: '没有布局回读数据',
      unavailableDesc: '该 daemon 的 /api/status 不含 readback 加法字段（旧版本或链路降级）：页面不拿默认布局或上次值冒充当前布局。',
      notAvailableReason: '布局回读不可用：{reason}'
    },
    channel: {
      title: '角色与通道名',
      desc: 'lane → DAC → 角色：lane/DAC 来自 /api/channels.mapping，角色来自 §12.2 加法字段 speaker_roles（canonical 代码 + speakerRole.* 本地化名）。只读。',
      count: '{count} 条通道',
      table: {
        lane: 'lane',
        dac: 'DAC（0-based）',
        output: 'MOTU 物理输出',
        name: '通道名（角色）',
        enabled: '启用'
      },
      roleText: '{code} {name}',
      outputValue: '{label} · OUT {channel}',
      unknownOutput: 'OUT {channel}',
      roleUnreported: '后端未上报角色（/api/channels.speaker_roles 缺失）',
      roleMissing: '该 DAC 没有角色记录（speaker_roles 未包含它）',
      mappingUnknown: '当前方案的 routing 段未知（mapping=null）：不画 lane → DAC 映射，也不假设直通。',
      dacMapFallback: 'mapping 未上报：lane → DAC 取自 output.dac_map（同一路由的 DAC 视角），不是页面推测的直通。',
      empty: '当前方案没有 lane → DAC 映射条目。'
    },
    edit: {
      title: '编辑入口',
      desc: '布局、角色与通道名的写入口尚未接入；本页保持只读，不渲染假操作。',
      action: '编辑方案',
      pending: '待接入：方案编辑（布局、角色、通道名写入）与版本切换接口尚未接入。'
    }
  },
  devicesPage: {
    v2: {
      editable: '可编辑',
      input: {
        title: '输入汇',
        candidates: '可加入多个采集设备（ALSA 卡 / AES67 流）',
        desc: '一块多通道声卡通常有十几路输入；加入后每个输入通道都会出现在内容声道映射里',
        colPool: '输入汇',
        colChannels: '通道',
        colContent: '内容声道',
        colName: '名称',
        nameHint: 'daemon 未提供重命名接口',
        aes67: 'AES67 输入流 · {count} 声道',
        deviceUnknown: '设备未识别'
      },
      output: {
        title: '可加入的输出设备',
        source: '后端探测到的 ALSA 设备',
        unknown: '未识别设备',
        channelsRate: '· {channels} 通道 · {rate}',
        joined: '已加入',
        moreNote: '当前 daemon 只管理一台输出设备；添加第二台需要后端先提供设备发现接口。',
        joinedCount: '已加入 {used} / {total} 通道'
      },
      mapping: {
        title: '已加入的输出汇',
        desc: '选一个布局预设自动填角色，之后可逐行改；改角色要热重配',
        colPool: '输出汇',
        colChannel: '通道（DAC）',
        colRole: '角色',
        colName: '名称',
        nameHint: '角色由音频映射决定',
        noProfile: 'daemon 尚未上报通道布局（GET /api/audio-profile 没有 profile）：这里显示「未知」，不用前端默认布局冒充。',
      changeLabel: 'DAC {dac} · 角色',
      roleAria: 'DAC {dac} 的角色',
      readback: 'daemon：{role}',
        colTest: '测试',
        unassigned: '未分配'
      },
      preset: {
      readbackMismatch: '回读与预期不一致：{count} 个输出未按写入生效（daemon 收下了，但回读角色/启用状态不是这个值；草稿已保留，可核对后重试）。',
        label: '布局预设',
        clear: '清空角色',
        changes: '{count} 项改动',
        apply: '应用并热重配',
        discard: '放弃',
        applied: '已应用（{count} 项改动）',
        prepareFailed: '准备失败：后端没有给出草稿',
        applyFailed: '应用失败：草稿未生效',
        applyFailedDetail: '应用失败：{reason}',
        readbackMissing: '回读失败：daemon 没有返回可用的 audio profile。',
        readbackFields: '回读与预期不一致：{fields}',
        busy: '另一个写操作正在进行（store 互斥），本次应用没有发出去。',
      },
      readback: {
        title: '回读来源',
        fromSaved: '当前回读来自已保存的 audio profile（daemon 已存；apply → GET 往返一致）。',
        fromDerived: '当前回读来自模型派生 / 首次运行默认值：这是 daemon 的兜底回读，不是「设备已应用状态」。',
        fromUnknown: 'daemon 没有说明回读来源（未上报 saved，也没有 reasons.profile）。',
        reasonCount: '{count} 条 reasons',
        reasonsEmpty: 'daemon 没有给 reasons。'
      },
      chain: {
        step: {
          prepare_profile: '① profile prepare',
          commit_profile: '② profile commit（落盘）',
          plan: '③ 生成方案',
          inspect: '④ inspect 方案',
          prepare_plan: '⑤ prepare 方案',
          commit_plan: '⑥ commit 方案（生效）'
        }
      },
      reconcile: {
        title: '回读对账（GET /api/audio-profile + GET /api/routing）',
        modelDrift: 'daemon 提示：已存 profile 与通道模型（model.json）分叉 —— {reason}',
        routingDacsDiffer: '路由表与 profile 启用的 DAC 不一致（profile：{profile} / 路由表已连接：{routing}；profile 有、路由表没有：{missing}；路由表有、profile 没启用：{extra}）。profile 应用不改写 model.json，需要让路由表跟上请去「路由矩阵」应用。',
        routingEmpty: '路由表为空（daemon 说空表是合法空态）：无法据此核对 DAC 覆盖，不代表写失败。',
        routingUnavailable: 'GET /api/routing 没有给出可核对的数据：本次只核对了 profile 回读。',
        graphIdUnknown: 'plan.graph_id 有一侧未上报（daemon 没有生效方案或不上报 graph_id）：无法核对两侧是否同一个图。',
        profileUnavailable: 'GET /api/audio-profile 没有返回 profile：无法核对本次写入。'
      }
    },
    subtitle: '只回答「有哪些设备、各几路」',
    subtitleHint: '只读：输出汇（MOTU 物理输出）与输入汇（AES67 接收）的通道数、格式与采样率，以及通道 → 角色映射。数据来自 GET /api/motu、GET /api/channels 与 GET /api/status。',
    actions: {
      refresh: '刷新'
    },
    updated: {
      last: '最后更新 {time}',
      never: '尚未刷新'
    },
    notice: {
      statusUnavailable: '/api/status 不可用：格式、采样率与 AES67 参数无法读取。',
      motuUnavailable: '/api/motu 不可用：设备识别与物理输出声道数无法读取。',
      channelsUnavailable: '/api/channels 不可用：输出与输入声道、角色映射无法读取。',
      statusStale: '/api/status 刷新失败：{message}（显示的是最后一次成功数据）',
      motuStale: '/api/motu 刷新失败：{message}（显示的是最后一次成功数据）',
      channelsStale: '/api/channels 刷新失败：{message}（显示的是最后一次成功数据）'
    },
    reason: {
      notReported: '后端没有上报该字段（reasons 也没有给出原因）',
      sourceUnavailable: '该接口没有返回数据（未接入或不可用）'
    },
    output: {
      title: '输出汇（MOTU 物理输出）',
      desc: '设备侧来自 GET /api/motu（识别、物理输出声道数、设备采样率）；数据面侧来自 GET /api/channels（输出声道、DAC 映射）与 GET /api/status.format（编码、块长、采样率）。',
      field: {
        detected: '设备识别',
        model: '设备型号',
        controlReachable: '控制通道可达',
        physicalChannels: 'MOTU 物理输出声道数',
        dataPlaneChannels: '数据面输出声道数',
        fedDacs: '已喂入 DAC',
        deviceRate: '设备采样率',
        planRate: '数据面采样率（plan）',
        encoding: '编码格式',
        blockFrames: '块长'
      },
      fedDacsValue: '{count} 个',
      detected: {
        yes: '已识别',
        no: '未识别'
      },
      reachable: {
        yes: '可达',
        no: '不可达'
      }
    },
    input: {
      title: '输入汇（AES67 接收）',
      desc: '接收声道、通道映射与输入来源来自 GET /api/channels.input；组播组、端口、载荷类型来自 GET /api/status.format.aes67；运行模式来自 /api/status.mode。',
      field: {
        source: '输入来源',
        channels: '接收声道数',
        map: '通道映射',
        sdpSha: 'SDP sha256',
        group: '组播组',
        port: '端口',
        payloadType: '载荷类型（PT）',
        aes67Channels: 'AES67 声道数',
        aes67Map: 'AES67 通道映射',
        mode: '运行模式'
      },
      source: {
        sdp: 'SDP 描述符（sdp）',
        manual: '手工配置（manual）'
      }
    },
    mapping: {
      title: '通道 → 角色映射（只读）',
      desc: '来自 /api/channels 的 speaker_roles（dac → canonical 角色）与 output.dac_map（每个 DAC 被哪条 lane 喂入）。角色显示 = canonical 代码 + 本地化名；无 lane 喂入是合法形态，不补 0。',
      count: '{count} 个 DAC',
      openPlan: '去方案页',
      table: {
        dac: 'DAC（0-based）',
        output: 'MOTU 物理输出',
        role: '角色',
        lane: '喂入 lane',
        enabled: '启用'
      },
      roleText: '{code} {name}',
      outputValue: '{label} · OUT {channel}',
      unknownOutput: 'OUT {channel}',
      roleUnreported: '后端未上报角色（/api/channels.speaker_roles 缺失）：映射表不显示角色，不编造。',
      roleMissing: '该 DAC 没有角色记录（speaker_roles 未包含它）',
      laneNone: '无 lane 喂入',
      laneUnreported: '后端未上报 DAC 映射（dac_map 缺失）',
      empty: 'daemon 未上报输出声道或角色（/api/channels 未接入或不可用）。'
    }
  },
  unit: {
    db: 'dB',
    hz: 'Hz',
    khz: 'kHz',
    mhz: 'MHz',
    ms: 'ms',
    s: 's',
    percent: '%',
    blocks: '块',
    packets: '包',
    channels: '声道',
    bytes: 'B',
    kib: 'KiB',
    mib: 'MiB',
    gib: 'GiB',
    tib: 'TiB',
    samples: 'samples'
  }
}

export type Messages = typeof messages
export default messages