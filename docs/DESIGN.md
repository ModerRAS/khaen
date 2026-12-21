# khaen v2 设计说明

## 1. 目标与非目标

**目标**：一套可在 x86 小机上长期稳定运行的实时音频处理栈——内容进去、按编译好的方案处理、按房间校准后的系数出声；校准流程可复现、可验证、可回滚；设备上跑的每个二进制都能从某个提交重建。

**非目标**：不做通用 DAW；不做多房间/网络分发；v2 不实现多点校准（等麦克风可搬运再做）。

## 2. 四条不可谈判约束

1. **仓库只放源码、规格、构建脚本**。测量证据、报告、截图一律放仓库外的交接目录。
2. **设备上跑的东西必须能从某个提交重建**：CI 构建 → release 目录带 manifest + sha256 → 原子切换。禁止手改设备、禁止原地覆盖二进制。
3. **控制面只有一个后端**（HostEngine）。拿不到的真实字段返回 null + 原因，不允许用内存模拟值冒充 actual。
4. **执行图允许预编译的矩阵级**（混音只发生在编译期确定的节点），运行期仍然零分配、零锁、无 I/O。

## 3. 分层与链序

运行时（数据面）：

    内容适配 → 分频（切 lane）→ MIMO 矩阵 G → [post_fir（ABI v4，可选）] → 保护（延迟/极性/电平/PEQ/HP-LP）→ 角色到 DAC 路由 → 声卡

- 内容适配：布局映射与中置折叠，在图之前（图内禁止运行期混音）。
- 分频：定义 lane 的物理含义，对角处理。
- 矩阵 G：满矩阵，跨 lane；目标域速率 3 kHz（按 150 Hz 修正带宽选的，非 12 kHz）。
- 保护：最后一层，对角，最小相位，负责不烧单元。
- 控制面（daemon）与数据面（host）分离，只经 Unix socket 通信。

### 3.1 post_fir（ABI v4，可选；引擎已支持，daemon 默认仍走 v3）

**背景**：T403a 的混合相位/零相位 per-lane FIR 设计核要修的是「MIMO 矩阵合并之后的每只喇叭」
（含低音炮、折叠之后）；ABI v3 在 matrix 之后只有 protection 的延迟/极性/增益/PEQ，没有 FIR 槽位。

**备选与否掉的理由**：① 路线 A「pre-matrix 复用 crossover 槽」不动 ABI，但只能修内容声道、修不到矩阵/
低音炮之后（T403a 报告中的 ch7/sub 残差）；② 扩展 protection 塞 FIR 会让既有 PEQ/合并 apply 全部
理解新字段；③ 新开 `PlanV4` 包装则 host/rt-host/admission 都要版本分发，代码重复。

**选择**：新增可选区段 `SectionKind::PostFir = 6`（`matrix → post_fir → protection`），复用 crossover
的 direct/UPOLS 卷积内核；无 post_fir 时仍编码 v3（既有字节 / graph_id 不变），有则编码 v4
（graph_id 用 `khaen-plan/v4` 域）；老 rt-host 收到 v4 `UnsupportedAbi(4)` fail-closed。

**延迟口径**：`post_fir` 统一声明 `latency_samples`（对齐目标，不是 `(taps−1)/2`）；每 lane 冲激峰
不得早于声明值，允许更晚（T403 实测 budget +1..2、低频/超低 +68..123）。准入/图延迟预算按
`max(声明, 各 lane 峰)` = worst-lane 峰位计；`PlanGraph::estimated_latency_samples()` 报 matrix + post_fir。

**边界（2026-12-16 更新）**：ABI v4 已落到 core / plan-builder / admission / host 图，并接到
daemon 的 model 编译（`eb5ee55`，仅当传入 `CompileConfig.post_fir`）、prepare 前 ABI 版本门（`9f1810b`）、
校准产物可选 `fir_lanes` → 编译/合并 apply/启动重放/GET 延迟（`57c87d8`）；FIR 产出方的拼装桥
`attach_fir_lanes_to_artifact` 已加（真实 22-lane 工程离线验证见 T403b real-artifact 报告）；每 lane 质量门/回退决策
`calibration::post_fir`（`design_post_fir_lanes`：`accepted && passed` + f32 有限 + taps 对齐才出 `FirLaneDesign`，
门失败/设计错误的 lane 省略、由拼装桥补 δ@D；真实 full-1215-1004 IR 回放复现 T403a-6 门表：主通道 0/2/5 过、1/3/4 不过，
ch7 平直目标也过门但按 T403a-5 建议由调用方省略）已加；**solve job 现在只在请求显式给 `inputs.fir` 时**调用
`design_post_fir_lanes` 并产出 `solution.fir_lanes` + `solution.fir`、编译 ABI v4 plan（无 `inputs.fir` 仍逐字节 v3）；
`artifact_from_solution` 把 `solution.fir_lanes` 原样带进校准产物并 fail-closed 重解析；合并 apply（`POST /api/model/calibration`
的 artifact 或 `{"job":...}`）据此把 FIR 编进 machine model v4。`inputs.fir` 必填 `taps`/`band_hz`/`latency_samples`/`lanes`
（明确列哪些 DAC lane 设计，其余 lane 一律 δ@D），可选平滑/boost/cut/band_cap/limits/phase_policy（缺省按 MixedPhaseSpec）；
不是默认路线。
**未接**：model v2（未采用，走校准产物加法字段）、离线工程产物流水线/WebUI 的 FIR 显示、设备加载 v4/声学验证。
生产默认仍 v3（无 `inputs.fir` 的请求不设 post_fir、不产出 v4）；待 T403 语义路线拍板。引擎支持 v4 不等于生产启用 v4。

**违背信号**：v4 文件被旧 rt-host 接受并照跑（忽略 FIR）；准入/图用 `(taps−1)/2` 报 post_fir 延迟；
无 post_fir 的 v3 方案字节或 graph_id 变化；daemon 在未拍板前默认产出 v4。

## 4. 模块清单

| 模块 | 处置 | 说明 |
| --- | --- | --- |
| designer（FIR 工具箱） | 迁入 | 纯数学，测试充分 |
| calibration 数学（去卷积、PEQ 拟合、T64/T65/T66） | 迁入 | 校准核心 |
| mimo-design（solve/quality/authority/limits/objective） | 迁入 | v2 新写的求解能力 |
| modal-design / room-sim | 迁入 | 离线设计工具 |
| aoip-aes67（SDP/RTP/抖动缓冲） | 迁入 | 协议细节已踩过坑 |
| rt-check（ABI/禁止调用/析构审计） | 迁入 | 门禁工具 |
| core（方案格式/内核/RT 类型） | 部分重写 | 格式升 v3；卷积内核复用 |
| rt-host（12k 行单文件引擎） | **重写** | 四套逻辑叠加，是混乱源头 |
| control（手写 HTTP + MemoryEngine） | **重写** | 假后端冒充 actual 的源头 |
| webui（Vue 控制台） | 保留 | 与后端解耦，改 API 适配 |
| deploy | **重写** | 改为 CI 构建 + manifest + 原子切换 |

## 5. 契约

三份契约见 `CONTRACTS.md`：方案文件 ABI v3/v4、主机控制协议、校准产物 manifest。

## 6. 工作分解（WBS）

依赖标记：→ 表示前置。估时单位为人日。

### 波次 0：仓库与契约（M0/M1，2 天）

| ID | 任务 | 依赖 | 验收 |
| --- | --- | --- | --- |
| T00 | 分支整理：历史留在 `legacy/pre-rewrite`，`main` 从骨架重开 | — | 两条分支都可拉取；main 无旧历史 |
| T01 | 设计说明（本文件）+ 三份契约 | — | 评审通过，契约含字段级定义 |
| T02 | cargo workspace 骨架（空 crate 可编译） | T01 | `cargo check --workspace` 通过 |
| T03 | CI：fmt / clippy(D) / test / 门禁 | T02 | CI 绿；未过则合并被挡 |
| T04 | 证据外置规则 + .gitignore | T01 | 仓库内无 evidence/artifacts |

### 波次 1：数学库迁入（M2，4 天）

| ID | 任务 | 依赖 | 验收 |
| --- | --- | --- | --- |
| T10 | core：方案文件 v3 + 卷积内核 + RT 类型 | T02 | 解析/序列化往返一致；内核与旧实现逐样本一致（对拍） |
| T11 | designer 迁入 | T02 | 原测试全绿 |
| T12 | calibration 数学迁入（去掉仓库外证据依赖） | T02 | 原测试全绿；无外部路径引用 |
| T13 | mimo-design 迁入（含 quality/authority/limits） | T02 | 2699 基线对应用例全绿 |
| T14 | modal-design / room-sim 迁入 | T02 | 原测试全绿 |
| T15 | aoip-aes67 迁入 | T02 | 原测试全绿 |
| T16 | rt-check 迁入 + 接 CI | T03 | 门禁可跑；故意违规能红 |

### 波次 2：新 host 引擎（M3，6 天）

| ID | 任务 | 依赖 | 验收 |
| --- | --- | --- | --- |
| T20 | 块引擎骨架：单设备 owner、128 帧、SPSC、零分配门禁 | T03 | 假后端跑通；RT 路径零分配/零锁有测试 |
| T21 | 图执行器：content → crossover → matrix → protection | T10,T20 | identity 系数下逐样本等价于直通 |
| T22 | 矩阵级：3 kHz 域、卷积方式可选（直接/分区）、块边界切换 | T21 | 频响与离线参考一致；延迟实测上报 |
| T23 | 准入：内存/延迟/系数预算 | T22 | 超预算 fail-closed |
| T24 | 故障隔离：last-good / safe-mute / xrun 处理 | T20 | 故障注入后进安全态，不崩 |
| T25 | 主机控制 socket：status/mute/prepare/commit/abort/coeff | T20 | 协议一致性测试；未知 op 拒绝 |
| T26 | 性能与 RT 门禁：延迟、CPU、xrun 长稳 | T22,T25 | 8 小时无 xrun；延迟在预算内 |

### 波次 3：daemon 与界面（M4/M5，5 天）

| ID | 任务 | 依赖 | 验收 |
| --- | --- | --- | --- |
| T30 | daemon 骨架 + HostEngine（唯一后端） | T25 | 无 MemoryEngine；能力上报真实 |
| T31 | REST 契约实现（null + 原因规则） | T30 | 每个字段有来源；假值零容忍 |
| T32 | 单点校准作业编排（测量→设计→编译→apply） | T13,T31 | 端到端跑通；产物带 manifest |
| T66（v2 部分） | 设计产物 → plan ABI v3 编译：`khaen_calibration::plan_compile` 把 `PeqDesign` 的模态 PEQ 链编译成保护段 + 身份 lane 链，输出**确定性** bytes/sha256/graph_id，测试证明往返、可复现、host 准入与图编译接受 | T32 | 测量→设计→编译一段已接通；capture/apply/remeasure 仍是 v1 遗留，标 NOT_RUN |
| T66v3 | 单点可复现 artifact 包（`single_point_bundle`）：params/report/plan/manifest + 整包 sha256，不可变写入与磁盘校验 | T66（v2） | 同输入同字节/同摘要；删改可检测；包内方案被 host 接受 |
| T66v4 | artifact 包进校准 job 证据链（`single_point_job`）：类别映射、幂等、不可变、Prepared 阶段磁盘复核 | T66v3 | job 终态 manifest 含四类 artifact；篡改在 Prepared 被稳定码抓住 |
| T66v5 | 单点场景作业桥（`single_point_scene`）：`khaen-mimo-design` 场景级单点求解（质量门 4.1 / 权威加权 4.4 / 安全钳位三态 4.4）→ report/metrics/FIR artifact 登记进 job | T66v4 | 三态与 `measured/applied=false` 原样透传；同输入逐字节复现；job 证据链可复核 |
| T66v5a | CLI 入口 `khaen-cal-tools::khaen-single-point`：场景 JSON → `report/metrics/fir + manifest + summary`，三态映射退出码（0/3/4），输入/运行错误稳定码 | T66v5 | 同输入逐字节相同；manifest 可独立复核；坏输入 2、运行错误 1 |
| T33 | webui 适配 + 单点向导 | T31 | 向导可点完；无 not_wired 假徽标 |
| T34 | 认证与会话（沿用 v1 契约） | T30 | 登录/重启持久/错密码拒绝 |

**T66v5 的依赖与诚实边界**：`khaen-calibration` 现在依赖 `khaen-mimo-design`，后者是**合成场景沙盒**（其 lib 文档与报告都写 SIMULATED / UNPROVEN）。桥只做"场景结论 → 证据链文件"，不把 predicted 写成 measured（`judgement.measured/applied` 透传，恒 false），也不自己判定 FULL/PARTIAL/NONE。真实测量输入、apply 到设备、闭环复测仍属 T42/v1 遗留，标 **NOT_RUN**，需要出声窗口。

### 波次 4：部署与闭环（M6，4 天）

| ID | 任务 | 依赖 | 验收 |
| --- | --- | --- | --- |
| T40 | 构建流水线：CI → release 目录 + manifest + sha256 | T03 | 产物可从提交重建；manifest 可校验 |
| T41 | 设备安装/回滚脚本（原子切换） | T40 | 安装与回滚各演练一次 |
| T42 | 单点闭环复测（需出声窗口） | T32,T33 | 预测 vs 实测 ≤2 dB；失败如实记录 |
| T43 | 交接与文档 | 全部 | HANDOFF 完整；CHANGE-LOG 追加 |

## 7. 里程碑

| 里程碑 | 内容 | 出口判据 |
| --- | --- | --- |
| M0 | 契约定稿 | 三份契约可评审 |
| M1 | 骨架 + CI | CI 绿、空仓可编译 |
| M2 | 数学库就位 | 数学 crate 测试全绿 |
| M3 | 新 host 可出声 | 假后端 + 真 ALSA 各跑通一次 |
| M4 | 控制面可用 | 五个页面无 not_wired |
| M5 | 单点向导可用 | 向导端到端可点完 |
| M6 | 闭环验证 | 预测 vs 实测 ≤2 dB、可复现、可回滚 |

## 8. 风险

| 风险 | 影响 | 应对 |
| --- | --- | --- |
| 数学库迁移带入旧依赖（外部证据路径） | 新仓不可独立构建 | 迁移时逐个 crate 断外部依赖，测试用合成夹具 |
| 3 kHz 矩阵域重解算 | 系数不兼容 | 重新求解，不复用 12 kHz 库 |
| 真实闭环依赖出声窗口 | 排期不确定 | 离线部分先行，窗口只用于 T42 |
| 未来源码与部署再次漂移 | 回到今天的困境 | 约束 2 用 CI + manifest 强制 |


## 设备生命周期与采样率归属（T70，系统级，不靠补丁）

### 为什么定这一节

MOTU UltraLite-mk5 的采样率是**设备自身保存的状态**：空闲或 USB 重枚举后回落到上次速率（历史现场是 192 kHz），而 192 kHz 下 TOSLink 带不动 PCM、AES67/桥接链路也可能整体错位。v1 的做法是"48k keeper 定时灌 1 秒静音"+"面板把默认值改成 48k"，这两者都是**补丁**：

- keeper 是定时器，抓不住"刚枚举、还没开流"的窗口；
- 面板默认值是人工状态，换设备/换人/恢复出厂就丢；
- 两者都没有把"速率"纳入系统的准入与观测，出错时是静默的。

### 设计：宿主拥有速率，设备只是执行者

1. **速率是方案数据**：`Plan.sample_rate`（ABI v3 已有）是唯一事实来源；daemon 在 `prepare` 时校验"方案速率 == 播放链路速率 == AES67 流速率"，不一致直接 `admission_rejected`，不允许靠重采样掩盖配置错误。
2. **设备监督器（device supervisor）持有设备**：khaen-host 内唯一所有者，监听 USB/网络设备事件（udev/netlink 或轮询 + 去抖），而不是等定时器。
3. **状态机（每一步都有进入条件与失败码）**：

   | 状态 | 进入条件 | 失败码 |
   | --- | --- | --- |
   | Absent | 设备不在总线上 | `device_absent` |
   | Enumerated | USB 音频设备出现 | `device_open_failed` |
   | ControlReady | 控制通道可用（MOTU：CDC 网口 up + 地址 + ping/WS；ALSA：控制项可读） | `control_channel_unavailable` |
   | RateAsserted | **写入/设置速率并回读一致** | `rate_assert_failed` |
   | Streaming | 按方案速率打开音频流 | `stream_open_failed` |

4. **每次枚举都重新断言速率**：`RateAsserted` 不是一次性动作；设备事件触发后自动重跑。速率写不进去就 **fail-closed**（进安全静音 + 状态上报），**绝不静默接受设备保存的旧速率**。
5. **控制通道归监督器管**：v1 的 `motu-net-up` 本质就是这一步，但它挂在 oneshot unit 上、不在设备事件上触发，所以每次重插都要人工补 —— 这是"补丁感"的根源。v2 把它并进监督器状态机。
6. **观测**：`status` 必须暴露 `device_rate` / `plan_rate` / `rate_asserted` / 失败原因；出现不一致时上报 `rate_mismatch`，而不是让用户靠面板去猜。
7. **不保底也不猜**：没有"保持 48k 静音流"这类隐藏动作；需要占住设备时由监督器的 `Streaming` 状态显式声明（例如 idle 时保持一条静音流，理由与状态一起上报）。

### 与现有 v1 部署的关系

v1 的 `tspi-motu-48k-keeper` 与 `tspi-motu-net.service` 在 v2 里被**监督器取代**，不再是独立服务；迁移期保留它们作为只读诊断（`WRITE_BACK=0`），不再靠它们保证正确性。

### T70 子项进度（如实）

| 子项 | 内容 | 状态 |
| --- | --- | --- |
| T70a | ALSA 输出后端（真实 PCM 播放 + xrun 恢复），平台无关逻辑 + 可注入 PCM | 已提交 `9b0604d`；真实 ALSA 播放 **NOT_RUN**（Linux 上待设备窗口） |
| T70b | AES67 输入后端（RTP/L24 收包 + jitter + SSRC 切换） | 已提交 `ae825e1`；真实 UDP 收包在 `Runtime` 里接线（T70d） |
| T70c | 设备监督器状态机（枚举→控制通道→速率断言→流式 + 插拔自恢复） | 已提交 `291a263` |
| T70d | 单进程运行时：AES67 收包线程 → SPSC → SlotEngine → ALSA 输出 | 已提交 `af72fff`（13 个运行时测试，含零分配块路径）；真实 UDP/ALSA 出声 **NOT_RUN** |
| T70f | `khaen-rt-host` 进程：把 T70d 的 `Runtime` 做成可执行文件（环境变量配置、方案文件加载、统计输出） | 已提交；Windows 只能编译（stub），Linux 真机运行 **NOT_RUN** |
| T70e | daemon 接线：`/api/device`、`/api/device/retry`、安全锁存 fail-closed 静音、`Box<dyn>` 组件注入 | 已提交 `22cc206` |

## 进程与线程模型

当前形态（T70d 交付的最小可运行单元）：**一个 `Runtime` 对象**把三段串起来，线程布局如下。

| 线程 | 职责 | 实时约束 |
| --- | --- | --- |
| 收包线程（非 RT） | `UdpSocket` 组播 join → `Aes67Input::feed_packet` → SPSC producer | 允许分配/IO，但不碰引擎与设备 |
| 实时块线程（RT） | `Runtime::run_block`：SPSC consumer → SlotEngine（含方案图）→ ALSA 输出 | 零分配/零锁/无 IO/不 panic；缓冲全部构造期分配 |
| daemon 轮询线程（非 RT） | 设备监督器 `poll`、安全锁存联动 | 不碰 RT 缓冲；锁只保护控制面 |

约束与未决：

1. **设备单一 owner**：设备监督器在 daemon 里（`/api/device` 是其快照）；实时侧打开 PCM 之前，必须由监督器把设备推进到 `Streaming` 且速率已回读断言——否则 fail-closed。
2. **进程边界（T70f）**：`Runtime` 与 daemon 同机分进程；方案切换通道已由 T70f-b/T70f-c 以 **UNIX socket 控制通道**落地（rt-host 默认 `KHAEN_CONTROL=on`，daemon `KHAEN_RT_TARGET=rt-host` 时转发 prepare/commit/abort/mute 到 rt-host；socket 不可用时如实 503 + reason，不宣称已生效）。共享内存 ring 方案未采用；`KHAEN_RT_TARGET=process` 只作用于 daemon 进程内 `SlotEngine`，`/api/status` 会按真实目标如实标注，不把进程内状态报成已影响出声的 `Runtime`。
3. **单进程模式可行**：若短期先要一处出声，可把 `Runtime` 跑在独占设备的进程里、daemon 只做只读观测；这条路径不需要 IPC，但方案切换要重启该进程（UX 上明确标注）。

## 五个语义界面（surface）进度（如实）

| 界面 | 状态 | 说明 |
| --- | --- | --- |
| 音量 | **两阶段接通**（`surface=volume`） | 以最近一次 commit 生效的方案为基线，patch protection 逐 lane 增益；commit 在块边界生效 |
| 路由 | **两阶段接通**（`surface=routing`） | patch lane→DAC 路由与 dac_channels |
| 内容布局 | **两阶段接通**（`surface=layout`） | patch content 的 in_channels / out_lanes / folds |
| 格式 | **两阶段接通**（`format` op，`surface=format` 委托同一实现） | 校验 sample_rate/chunksize ∈ 运行时集合 → 草稿；commit 重建控制面执行器、丢弃旧图并清空回滚历史；`device_restart_required=true` 如实上报（真实声卡需重开 PCM 流；本控制面不碰设备） |
| 模式 | **两阶段接通**（`surface=mode`） | `off` = 块边界静音整链；`on`/`aes67` = 解除静音（当前唯一实现的输入源是 aes67）。`toslink`/`dante` 等采集源未实现，显式拒绝；真实采集源切换属数据面/设备监督层（T70g 未实现） |

`status` 的 `surfaces` / `surface_reasons` 逐项如实上报；未接通的界面不得返回假成功。

## 输出级与软件静音（2026-11-28）

数据流在原有 DSP 图之后、ALSA `playout` 之前增加一个 **OutputStage**：

```
AES67/采集输入 -> 输入总线 -> DSP 图（content/crossover/matrix/protection/routing）
              -> OutputStage（program mute / calibration bypass / hard mute）
              -> AlsaOutputBackend::playout
```

- `program_mute`：用户日常静音的应用软件实现，块边界生效；mute 立即整块清零，unmute 直接恢复（当前未启用淡入淡出，保持既有逐位直通合同）。不依赖声卡型号，不写 MOTU/CueMix/ALSA 音量。
- `calibration_bypass`：校准扫频期间临时放行 program mute；由 `cal_enter` 打开、`cal_leave` 关闭。安全故障的 hard mute 始终优先。
- `hard_mute`：安全监督器 faulted 或输入欠载时立即清零（fail-closed），不推进`gain`、不把输出状态带进恢复块。
- 状态：`RuntimeStatus.muted` 表示“节目当前是否被软件静音”（校准旁路时 false）；`RuntimeStatus.output_stage` 给出 requested/applied/bypass/hard/muted 计数；`RuntimeStatus.input_paused` 表示校准暂停输入。

### 校准期间的输入暂停

`Runtime::pause_input()` 停止并 join 所有 AES67 收包线程，清空 SPSC 与输入总线；暂停期间 `run_block` 写静音，但**不计输入欠载、不触发安全故障**。`Runtime::resume_input()` 用 `SourceFactory` 按当前配置重建收包线程与全新抖动缓冲（预填从零开始）。`cal_enter` 记录进入前的 user mute 后执行 pause+bypass+mute；`cal_leave` 关闭旁路、恢复原 user mute、再 resume 输入。这样外部发送端无需停止，且校准结束不会把用户原本的静音状态改掉。

### MOTU/CueMix 边界

MOTU/CueMix 是同一项目内的**独立可选控制模块**，不是输出链路的一部分：OutputStage/校准/输入暂停路径没有任何 MOTU 调用；`/api/mute` 也不写 CueMix。MOTU 页面只通过 `/api/motu*` 的显式设备操作驱动，遵守既有单通道/单飞/回读约束。两者只共享物理设备的使用时间，不共享软件状态。

## 输入缓冲缺省：自适应默认开启（T311e，2026-12-12）

### 为什么改

自适应抖动控制器（`crates/host/src/input_latency.rs`，T340/T311 起）已经接到 Daemon API + WebUI
（T311c），每次调整的控制器原因也能落盘（T311d）。但它的开关默认关闭：不写 `mode` 的流跑
**fixed**（每路自锚、目标恒定）。用户 2026-12-12 明确要求「默认就开自适应」——现场只有自适应
能在实测到达偏差变化时把目标调到「刚好够」，固定值等于把抖动裕量押在一个拍脑袋的数上。

### 缺省是什么（本次改动的契约）

| 项 | 缺省 | 说明 |
| --- | --- | --- |
| 每流 `mode` | `adaptive` | 设置文件没写 `mode` ⇒ adaptive；只有显式 `"fixed"` 才回退到每路自锚 |
| 初始目标延迟 | 显式 `latency_ms` 优先；否则 `jitter_frames` / `KHAEN_JITTER_FRAMES`；再没有 = **192 帧 = 4 ms @48 kHz** | 4 ms 沿用引入自适应之前的 192 帧默认（128 帧块 + 半块余量），不是新拍的数 |
| `mode_source` | `default` | 该流跑的是缺省值（谁也没配）；`config` = 设置文件显式写了 |
| 引擎侧边界 | **不变** | `AdaptiveConfig::for_ring`：min = 1 块（128）、max = ring−4 块且 ≤ 3/4 ring（4 ms 目标 → ring 1024 → max 512 = 10.67 ms）；初始 192 落在 [128, 512] 内 |

### 备选方案与被否掉的理由

- **A. 改 host 的 `InputSettings::build_runtime` 缺省**（单一事实来源）：最干净，但改的是引擎
  crate 的配置契约；本次写范围与「引擎侧 adaptive 开关与边界不变」的约束都排除 host。
  缺省属于**部署策略**，放在 rt-host 的设置映射里更贴切。
- **B. 只在 daemon 保存设置文件时补写 `mode:"adaptive"`**：文件一落盘就是「显式配置」，
  `mode_source` 会变成 `config` —— 界面会把默认值说成用户配的。否掉。
- **C. 缺省仍是 fixed，只在 UI 上显示 adaptive**：界面与数据面不一致，等于骗人。否掉。
- **D（采用）rt-host 在设置映射里把缺省补成显式值，并记下来源**：见下。

### 选择与理由

- `crates/rt-host/src/main.rs::runtime_inputs_from_settings` 先按 `DEFAULT_BUFFER_MODE` 补齐
  `mode`，再交给 host 的 `build_runtime`（host 行为零改动）；同时产出逐流
  `mode_sources`（`default` / `config`）。
- 没有设置文件的路径（`KHAEN_AES67_GROUP` / SDP / `KHAEN_AES67_ADDITIONAL_STREAMS`）同样缺省
  adaptive，来源恒 `default`（这些路径根本没有「每流 mode」旋钮）。
- `mode_sources` 带到两处出口：状态文件 `input_buffers[].mode_source`（写盘线程按启动配置覆盖
  引擎快照——引擎快照只知道「开没开」）与控制通道
  `channels_status.input_streams[].mode_source`（`ChannelsConfig.input_mode_sources`）。
- daemon 的 PUT 回执按同一契约渲染：没写 mode ⇒ `adaptive` + `default`；`changed.mode` 比的是
  **生效模式**（缺省 adaptive 与显式 adaptive 不是改动）。
- WebUI：没写 mode 的流按生效模式显示 adaptive，编辑区标注「这是默认值」，切换控件保持可用；
  `changedEdit` 只发真正变化的字段，不会把默认值顺手写成显式值。

### 代价 / 边界

- 缺省偏向自适应：fixed 只在显式写 `"fixed"` 时出现，**「每路自锚的恒定目标」不再是默认行为**；
  要回到旧行为必须显式配置（有回归测试）。
- 引擎快照自身的 `mode_source` 仍是 `config`（host 侧构造期定死）；rt-host 在渲染边界按启动
  配置覆盖。直读 host 快照的内部调用方看到的仍是 `config`，这条链的出口只有状态文件与控制
  通道，一致性由这两处的测试锁住。
- 4 ms 是**起点**不是结论：预热（3 s）后控制器按实测到达偏差抬/降（抬升要有证据、下降要求
  300 s 无欠载且不破 floor），最终目标可能高于 4 ms；上限由抖动环余量给出（生产 10.67 ms）。
- `latency_ms` 低于一块（如 1 ms = 48 帧）时初始目标被引擎夹到 min_frames = 1 块（128 帧）：
  这是引擎边界（下限不低于一个块），不是静默改配置值。

### 违背信号

- 设置文件没写 `mode`，状态文件却报 `mode_source=config`（来源被推导而不是记下来的）；
- 缺省流跑成 fixed，或界面把缺省显示成「用户指定」；
- 显式 `"fixed"` 无法回退（PUT 之后仍是 adaptive）；
- 初始目标漂到 8 ms 以上却没有任何 `adjustments[]` 证据（说明缺省被改成了「更大的魔法数」）。

### 证据（实测 / NOT_RUN）

- **实测**（Windows 本机 `cargo test -p khaen-rt-host`）：
  `tests::no_config_file_stream_ends_up_adaptive_at_192_frames_from_default` —— 走
  `build_settings()`（没有设置文件）+ 真 `Aes67Input::new()` + 状态文件同一渲染路径，断言
  `mode=adaptive`、`latency_frames=192`、`target_ms=4.0`、`mode_source=default`。
- **实测**：`settings_default_is_adaptive_at_four_ms_with_default_source`、
  `settings_latency_and_explicit_mode_reach_the_runtime_config`（显式 fixed 回退）、daemon
  `buffer_settings_receipt_defaults_to_adaptive_and_still_allows_explicit_fixed`、webui
  `aes67-buffers` 的 default / PUT 用例。
- **NOT_RUN**：真机（N150 + MOTU）上的到达偏差收敛行为本次未重测；Linux ALSA 路径未在 Windows
  上运行（由 CI 覆盖）。
