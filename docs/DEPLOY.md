# 部署（N150，Ubuntu x86_64）

设备上的 khaen 只允许三类落盘，**不在设备上编译**：

| 路径 | 内容 | 谁写 |
| --- | --- | --- |
| `/opt/khaen/{releases,current}` | 版本化发布；`current` 是指向 `releases/<version>` 的符号链接 | 只有 `install.sh` / `rollback.sh` |
| `/etc/khaen/` | 配置（`daemon.env` 等），由仓库模板渲染 | 部署脚本 + 人 |
| `/var/lib/khaen/` | 唯一状态目录（会话、校准产物索引） | daemon 自己 |

任何"手改设备上的二进制/手改 current"都视为违规：二进制必须能从某个提交重建（CI 产出 + manifest + sha256），切换只走脚本。

## 1. 发布产物

CI（`.github/workflows/release.yml`，打 `v*` 标签触发）产出：

    khaen-<version>-linux-x86_64.tar.gz
    khaen-<version>-linux-x86_64.tar.gz.sha256

包内布局：

    khaen-<version>-linux-x86_64/
      bin/khaen-daemon
      deploy/{install.sh,rollback.sh,khaen-daemon.service}
      SHA256SUMS
      manifest.json

`manifest.json`（schema `khaen-release/v1`）字段：

| 字段 | 含义 |
| --- | --- |
| schema | 固定 `khaen-release/v1` |
| version | 发布版本（来自标签） |
| commit | 构建该二进制的 git 提交（可追溯到源） |
| target | 目标三元组（当前只有 `x86_64-unknown-linux-gnu`） |
| files[] | 每个文件：`path`、`bytes`、`sha256` |

## 2. 安装

    scp khaen-<version>-linux-x86_64.tar.gz* n150:/var/tmp/
    ssh n150
    sudo /var/tmp/... # 解包后执行包内 deploy/install.sh
    sudo ./deploy/install.sh /var/tmp/khaen-<version>-linux-x86_64.tar.gz

脚本顺序：校验 tar.gz 的 sha256 → 解包到临时目录 → 逐文件校验 manifest → 安装到 `releases/<version>`（只读）→ **原子**切换 `current`（`ln -sfn` + `mv -Tf`）→ 安装 systemd unit → `systemctl restart`。任一步失败在切换前中止，设备上不留半成品。

`--no-restart` 只做准备、不重启（用于排练或错峰窗口）。

## 3. 回滚

    sudo ./deploy/rollback.sh              # 回到上一个版本
    sudo ./deploy/rollback.sh 0.1.2        # 回到指定版本

同样只做符号链接原子切换 + 重启，不动 `releases/` 里的任何文件。**在跑的 `khaen-rt-host` 也会被重启**（先 restart rt-host，再 restart daemon），否则 daemon 换了版本而数据面进程还留在旧 release；rt-host 未运行时回滚不会自动把它拉起来（避免意外出声）。

## 4. 运行时

`khaen-daemon.service`：绑定 `127.0.0.1:8730`（`KHAEN_PORT` 可改），只服务本机；公网暴露由前置代理负责。配置走 `/etc/khaen/daemon.env`（`EnvironmentFile`，模板见 `deploy/daemon.env.example`），状态走 `/var/lib/khaen`。

### 4.1 设备监督器（T70c / T70e）

daemon 进程是设备生命周期状态机的**唯一 owner**（`Absent → Enumerated → ControlReady → RateAsserted → Streaming`）；采样率的事实来源是方案（`KHAEN_SAMPLE_RATE`），设备只是被断言 + 回读的对象。

| 环境变量 | 含义 | 不设置时 |
| --- | --- | --- |
| `KHAEN_DEVICE_ID` | 设备标识，在 `/sys/class/sound/card*/id` 里按子串匹配；先只读确认（`aplay -l` / `cat /proc/asound/cards`），N150 上 v1 审查记录的 id 是 `UltraLitemk5` | `device.wired=false` + 原因 |
| `KHAEN_RATE_READ` | 读速率命令（打印一个整数） | 同上（fail-closed，不猜速率） |
| `KHAEN_RATE_ASSERT` | 写速率命令（`{rate}` 占位符） | 同上 |
| `KHAEN_CONTROL_COMMAND` | 可选：拉起控制通道命令 | 走 ALSA 控制节点只读检查 |
| `KHAEN_DEVICE_POLL_MS` | 轮询间隔（默认 500） | 500 |

- 状态查询：`GET /api/device`（`state/plan_rate/device_rate/rate_asserted/attempts/last_error/safety`）；`POST /api/device/retry` 只清退避与锁存，**不会**自动解除安全静音。
- 结构化故障：`GET /api/status.fault`（socket 主路径；`null` = 明确无锁存故障）给
  `reason/scope/recoverability/recoverable/action/calibration_bypassable/block/message`，
  直接说明“哪些能恢复、下一步做什么”。输入域 underrun/overrun（`ERR_RUNTIME_INPUT_UNDERRUN`）
  在 `cal_enter` 时会先暂停输入再清除，因此没有 AES67 输入也能做本地校准测量；
  其它 scope 的故障仍 fail-closed。契约见 `docs/CONTRACTS.md` B.1.1。
- 安全联动 fail-closed：监督器锁存后 `safety.requires_mute=true`，daemon 每次轮询重新下发静音；用户在锁存期间解除静音也会在下一轮被压回去，恢复必须先把链路拉回 `Streaming`。
- 真实 MOTU 辅助脚本（读/写速率、拉起控制通道）属于装机产物，**当前仓库未提供，设备侧为 NOT_RUN**；本机测试覆盖的是监督器语义 + daemon 接线（假组件）。

### 4.2 控制面冒烟测试（只读 + 一次登录）

    KHAEN_SMOKE_PASSWORD='<管理员密码>' bash deploy/smoke-test.sh
    KHAEN_SMOKE_PASSWORD='<管理员密码>' bash deploy/smoke-test.sh http://127.0.0.1:8730 1
    # 也可用会话 token：KHAEN_SMOKE_TOKEN='<token>' bash deploy/smoke-test.sh

（Windows 检出把脚本记成 644，没有执行位；用 `bash` 调用即可。）

脚本先匿名 GET `/healthz` 与 `/api/auth/status`；认证未初始化时提示去 WebUI 走 setup 并以 0 退出。随后用 `KHAEN_SMOKE_PASSWORD` 登录（只建会话）或用 `KHAEN_SMOKE_TOKEN`，再带会话 GET `/api/meta` / `/api/status`（`khaen-status/v1`）/ `/api/device` / `/api/coeff`，校验结构与 API 版本。**不做任何设备写入、不 prepare/commit、不出声**；`device.wired=false` 或 rt-host 未连接属合法状态，只打印原因。

### 4.3 实时主机进程 `khaen-rt-host`（T70f）

与 daemon 分属两个进程：daemon 是控制面（REST + 设备监督器），`khaen-rt-host` 是数据面（AES67 收包 → 方案图 → ALSA PCM）。前者不打开音频流，后者不做 REST。

    sudo systemctl stop tspi-rt-host tspi-motu-48k-keeper 2>/dev/null || true   # 先让 v1/keeper 让出设备
    # card id 必须先只读确认（aplay -l / cat /proc/asound/cards）；N150 上 v1 记录是 UltraLitemk5，不是 MOTU。
    KHAEN_ALSA_DEVICE=hw:CARD=UltraLitemk5,DEV=0 \
    KHAEN_SAMPLE_RATE=48000 KHAEN_BLOCK_FRAMES=128 KHAEN_CHANNELS=2 \
    KHAEN_AES67_GROUP=239.69.67.1 KHAEN_AES67_PORT=5004 KHAEN_AES67_PAYLOAD_TYPE=97 \
    KHAEN_AES67_CHANNELS=2 KHAEN_AES67_MAP=0,1 KHAEN_JITTER_FRAMES=192 \
    KHAEN_PLAN=/var/lib/khaen/test.plan \
    KHAEN_RUN_SECONDS=1800 KHAEN_STATS_EVERY_BLOCKS=4000 \
    /opt/khaen/current/bin/khaen-rt-host

- **输入/输出宽度**：`KHAEN_CHANNELS` 同时作为输入与输出宽度的缺省值；IO I1 起可用 `KHAEN_INPUT_CHANNELS` / `KHAEN_OUTPUT_CHANNELS` 分开（例如 2 输入 → 22 路 MOTU 输出）。`KHAEN_AES67_MAP` 的槽位必须落在输入宽度内；方案里的 `content.in_channels` / `routing.dac_channels` 必须分别等于这两个宽度，否则 `prepare` fail-closed 拒绝。
- **SDP 输入（IO I2a/I2b）**：`KHAEN_AES67_SDP=/path/to/rx.sdp` 可选，启动时解析 SDP 得到目的地址/端口/PT/通道并隐式映射 `i -> i`。组播 SDP 走 join，单播 SDP 直接 bind `c=` 本端地址；ptime 2ms/4ms、缺 `ts-refclk` 等只给 conformance warning，不拒收。若同时显式设置 `KHAEN_AES67_GROUP/PORT/PAYLOAD_TYPE/CHANNELS/MAP` 且与 SDP 不一致，启动 fail-closed（不静默让 env 覆盖 SDP）。启动来源会通过 rt-host `channels_status.input_source` 上报（`sdp` + 原文 sha256，或 `manual`），daemon `/api/channels.input.source/sdp_sha256` 只读透传，便于核对“当前收流参数是哪份 SDP 来的”。
- **多路 AES67（IO I3c）**：`KHAEN_AES67_ADDITIONAL_STREAMS=/path/streams.json` 可选，JSON 数组；每项 `{group, port, payload_type, channels, map, jitter_frames?, ssrc?}`，宽度/块长/采样率继承主流，`map` 槽位必须 < `KHAEN_INPUT_CHANNELS`。**Linux 支持多个组播组共用同一个 UDP 端口**（NSP 生产是 `239.69.16.150/151:5004`、各 8ch、PT96）：主流的 `KHAEN_AES67_GROUP/PORT/...` 与 additional 可同端口；每路 socket 用 `SO_REUSEADDR` 绑定并只接收自己 join 的组。非 Linux 平台不承诺同端口多组。多流按各自 `map` 稀疏混入同一条输入总线（f64 求和不自动限幅，断流贡献 0 且不 gate），流数上限 15（+主流共 16）。端点（group:port）不得与主流或彼此重复；未知字段/类型错误/槽位越界启动 fail-closed。**多流热重配尚未实现**：多流运行时 `channels_prepare/commit` 会被 rt-host fail-closed 拒绝，改流表需重启。`channels_status.input_streams` 只读上报流表（第一项 `primary:true`），daemon `/api/channels.input.streams` 透传。
- **AES67 设置文件（运行时设置）**：`KHAEN_AES67_INPUT_FILE=/var/lib/khaen/aes67-input.json` 可选；文件 schema `khaen-aes67-input/v1`，`streams` 数组第一项是主流、其余是额外流（`group/port/payload_type/channels/map/jitter_frames?/name?`）。设置由 daemon 的 `GET/PUT /api/aes67/input` 读写（Web UI「AES67 输入」页），`PUT apply=true` 在 `KHAEN_ALLOW_RESTART=1` 时重启 `khaen-rt-host` 生效；当前运行期多流热重配未实现，改流表必须重启数据面。设置文件存在时优先于标量 `KHAEN_AES67_*` env；与 `KHAEN_AES67_SDP`/`KHAEN_AES67_ADDITIONAL_STREAMS` 同时设置会 fail-closed。daemon 的 SAP 发现（`GET /api/aes67/sap`）只做发现，不自动应用。
- **ALSA 采集输入（IO I4b）**：`KHAEN_ALSA_CAPTURE=hw:CARD=...,DEV=0` 可选；设置后用本机 PCM capture 代替 AES67 收包（两者互斥，与 `KHAEN_AES67_SDP`/`KHAEN_AES67_ADDITIONAL_STREAMS` 同时设置按配置错误拒绝）。`KHAEN_ALSA_CAPTURE_CHANNELS` 默认等于 `KHAEN_INPUT_CHANNELS`（采集设备通道数），`KHAEN_ALSA_CAPTURE_MAP` 描述设备通道 → 输入 slot（默认 `i -> i`，长度必须等于采集通道数），`KHAEN_ALSA_CAPTURE_PENDING_BLOCKS` 默认 4。采集格式固定 S24_3LE，采样率/块长/输入宽度继承方案；采集线程独立于块线程，块队列积压时只交付最新块（旧块计 `blocks_skipped`），无块计 `underruns`；采集模式没有真实 UDP 收包，status 文件 `receiver` 恒 0 且 `input_mode="alsa_capture"`。**采集输入热重配未实现**（channels prepare/commit fail-closed，改配置需重启）；真实 ALSA capture 打开/长稳仍 NOT_RUN。
- **独占设备**：运行前确认没有 keeper / `prod_bridge.py` / aplay 占着 PCM；运行中不要从别的进程打开同一设备。
- **方案**：手工直启时启动读一次 `KHAEN_PLAN`（ABI v3，`prepare` 的准入与图编译在这里复用）。运行期换图**已实现**（T70f-b/T70f-c）：rt-host 默认 `KHAEN_CONTROL=on` 开控制 socket（`/run/khaen/rt-host.sock`），daemon 在 `KHAEN_RT_TARGET=rt-host`（默认）时经 `KHAEN_RT_SOCKET` 把 `prepare/commit/abort/mute` 真实下发到 rt-host；若手工直启时设了 `KHAEN_CONTROL=off`，就没有运行期换图入口，脚本不要假设。
- **未加载方案**时默认 `KHAEN_UNLOADED=silence`（fail-closed）；联调链路可用 `passthrough`。
- **启动静音**：`KHAEN_START_MUTED` 默认 `1`（1/true/on），rt-host 启动后、设备/块循环开始前立即登记应用软件静音；这是部署/重启的安全默认，避免 AES67 热流一到就出声。只有确认安全且需要开机即输出时才显式设 `0`（0/false/off）；非法值启动 fail-closed。静音是 OutputStage 的 program mute，不写 MOTU/CueMix。
- 设备监督器默认不装配（`SupervisorOptions::enabled=false`，状态如实 `absent`）；给齐 `KHAEN_DEVICE_ID`/`KHAEN_RATE_READ`/`KHAEN_RATE_ASSERT` 才装配真实监督器。
- 监控与 supervise 轮询目前在块线程上（每 `KHAEN_STATS_EVERY_BLOCKS` 块），**这是验证工具的让步，不是 RT 认证形态**；生产形态见 `docs/DESIGN.md` 的线程模型。低水位（≤8 ms）调试时先把 `KHAEN_STATS_EVERY_BLOCKS` 设 0/加大，避免把状态 I/O 误判成接收 underrun。
- **RT 调度（opt-in）**：`KHAEN_RT_PRIORITY=1..99` 给块线程 `SCHED_FIFO`，`KHAEN_RX_RT_PRIORITY=1..99` 给 AES67 收包线程，`KHAEN_MLOCK=1` 调 `mlockall`。未设置时完全保持原普通调度；设置后若权限不足只在启动日志报错并继续，不会阻断数据面。unit 已加 `LimitRTPRIO=95`/`LimitMEMLOCK=infinity`，真机 SCHED_FIFO/xrun 长稳仍为 **NOT_RUN**。
- 本仓库不提供 MOTU 读写速率的辅助脚本；在设备侧跑之前需要部署方提供（与 daemon 的 `daemon.env.example` 同一批产物），因此真机 30 分钟/8 小时验证仍为 **NOT_RUN**。
- **systemd 形态**：发布包内含 `deploy/khaen-rt-host.service` 与 `deploy/rt-host.env.example`；`install.sh` 只安装 unit、**不 enable、不启动**（数据面独占 ALSA 设备，出声需要窗口与许可），配置文件复制到 `/etc/khaen/rt-host.env` 且不覆盖已有文件。
- unit 里用 `Conflicts=tspi-rt-host.service tspi-motu-48k-keeper.service` 保证与 v1/keeper 互斥：设备被占时宁可起不来，也不和旧链路抢设备。
 - **`/run/khaen` 由 unit 自己创建**（2026-12-15 N150 重启实测）：`/run` 是 tmpfs，重启后目录不存在，缺它时 `ProtectSystem=strict` + `ReadWritePaths=/run/khaen` 会让 rt-host 以 `226/NAMESPACE` 起不来。unit 已带 `RuntimeDirectory=khaen` + `RuntimeDirectoryPreserve=yes`，不依赖设备上的 drop-in。
 - **legacy keeper 让位**（2026-12-15 N150 重启实测）：`Conflicts=` 只在 keeper 正在运行时挡住 rt-host；v1 的 udev 规则会在 MOTU USB add 时 `systemctl --no-block restart tspi-motu-48k-keeper.service`，开机时 keeper 先起，rt-host 就被跳过（journal 里可能一行都没有，daemon 报 startup apply FAILED）。`deploy/install.sh` 收敛状态时会 `systemctl disable --now` legacy keeper 的 service/timer、把 `/etc/udev/rules.d/*tspi-motu-48k-keeper*.rules` 改名为 `*.disabled-by-khaen`（保留原文件）并 `udevadm control --reload-rules`；`tspi-motu-net.service` 与其 udev 规则不动（MOTU CueMix 控制需要）。恢复 v1：把规则改回原名并 `systemctl enable --now tspi-motu-48k-keeper.timer`。
- **实时调度（opt-in，尚未真机认证）**：代码通过 `KHAEN_RT_PRIORITY`/`KHAEN_RX_RT_PRIORITY`/`KHAEN_MLOCK` 设置块线程/收包线程 `SCHED_FIFO` 与内存锁；unit 提供 `LimitRTPRIO=95`/`LimitMEMLOCK=infinity`。默认不启用，真机 RT 调度与 xrun 长稳仍是 **NOT_RUN**；状态写盘/控制轮询移出块线程也未完成。
- **静音**：`Runtime::request_mute(bool)` 是块边界生效的用户静音；它与安全静音相互独立——用户解除静音不会清除安全故障，锁存期间 `run_block` 仍整块清零（fail-closed）。跨进程静音**已实现**（T70f-b）：daemon 的 `/api/mute` 在 `target=rt-host` 时经控制 socket 下发 `mute` op；`target=process` 只作用于 daemon 进程内引擎（离线测试），不会伪装成已作用于 rt-host。
- **无人值守取证**：设置 `KHAEN_STATUS_FILE=/var/lib/khaen/rt-status.json` 后每统计周期原子写一行 JSON（schema `khaen-rt-status/v1`：blocks/state/muted/safe/plan_rate/device_rate/rate_asserted/input/output/receiver/graph_id/last_error/input_streams/input_mode/capture/speaker_test），soak 结束直接拷文件即可，不需要人盯控制台。

### 4.4 v1.2 运行时开关（daemon / rt-host）

| 环境变量 | 进程 | 含义 | 不设置/默认 |
| --- | --- | --- | --- |
| `KHAEN_RT_TARGET` | daemon | 控制 op 目标：`rt-host`（默认，经 UNIX socket）或 `process`（仅离线测试） | `rt-host` |
| `KHAEN_RT_SOCKET` | daemon | rt-host 控制 socket 路径，必须与 rt-host 的 `KHAEN_CONTROL_SOCKET` 一致 | `/run/khaen/rt-host.sock` |
| `KHAEN_RT_TIMEOUT_MS` | daemon | 单次往返超时（毫秒），必须大于 5 s 块边界 ack 上限 | `10000` |
| `KHAEN_CAL_BACKEND` | daemon | 校准 job 后端：`off/0` 关闭（如实 `not_wired`）；`offline` 只跑离线闭环 job；`rt-host` 真实 rt-host 测量 job；`auto` 启动时探测一次，失败降级 offline 并写真实原因。生产真实测量建议显式 `rt-host`（需 `KHAEN_RT_TARGET=rt-host` 且 control socket 可用） | `offline` |
| `KHAEN_ALLOW_RESTART` | daemon | 允许 `/api/system/restart` 经 systemctl 重启 rt-host | 关（403） |
| `KHAEN_SPEAKER_TEST` | daemon | 通道识别测试音开关；`on` 才允许 `/api/speaker-test` | 关 |
| `KHAEN_SOUND_WINDOW` | daemon | 测试音出声窗口（`HH:MM-HH:MM` 逗号分隔，本地时间） | 不限（仍受开关约束） |
| `KHAEN_CAL` | rt-host | 进程内校准播放/采集开关；`off/0` 关闭 | 开 |
| `KHAEN_START_MUTED` | rt-host | 启动后立即请求应用软件静音（`1/true/on`）；`0/false/off` 才允许启动即输出 | `1`（安全默认） |
| `KHAEN_BUFFER_PERIODS` | rt-host | ALSA 缓冲 period 数（2..=8）：`buffer_frames = periods × block_frames`；2 = 双缓冲低延迟档，设备接受度需实测（以 hw_params 回读为准，不接受则 fail-closed） | `4` |
| `KHAEN_CONTENT_WORKERS` | rt-host | **实验**：content 段 HF FIR 的 worker 线程数；只有 `1` 启用，其他/非法值 → 0（单线程）。默认关。**启动 `KHAEN_PLAN` 与运行期控制面 prepare/commit 共用同一份进程级配置**（启动不再落到单线程）。worker 每块后短自旋约 0.5 ms 即 park（连续流也如此），下一块由主线程 unpark；无块调用时 500 ms 实测进程 CPU 增量 0.000 ms（打印 0.00%）。**T404b 起单线程 content 长 FIR 复用 crossover 的 SIMD/UPOLS 内核**：Windows host 真实 plan 整图 p50 从 932 µs→196 µs（dualrate b128，4.8×）、4399 µs→403 µs（T403 b256，10.9×），无需 worker；在此之上 worker 只再快约 1.04–1.09×（逐位相同）。N150 0.2.56 muted 真实流启动 plan 实测（2026-12-17）：worker 能按启动配置生成并绑 CPU2，但单线程 fast-FIR 下 worker 只增开销——block 线程 CPU 26.2%→30.8%，worker 另占 46.7% CPU2（合计约 2×），块时序/wall 无改善；**不建议启用**，同核 PTP/IRQ 仍无结论；换图/停止在控制路径 join | `0`（单线程） |
| `KHAEN_CONTENT_WORKER_CPU` | rt-host | **实验**：workers=1 时 worker 绑定的 CPU（`sched_setaffinity`）；缺省/空 = 2（与 PTP 同核，影响未测）；非法值 → 关闭 workers；绑核失败 → 编译失败（不静默未绑运行） | `2` |
| `KHAEN_JITTER_FRAMES` | rt-host | 自适应输入缓冲初始目标/固定模式延迟（媒体帧；0 = 不预填） | `192`（4 ms @48k） |
| `KHAEN_JITTER_MIN_FRAMES` | rt-host | 自适应目标**下限**（媒体帧）：目标不会被下调到该值以下，初始目标低于它会被夹到它；0 = 不设（按一块）；合法 0 或 `block_frames..=1536`，实际还会被该流环上限 `max_frames` 夹取（见状态 `input_buffers`） | `0` |
| `KHAEN_CAL_DIR` | rt-host | 校准产物目录 | `/var/lib/khaen/cal` |
| `KHAEN_UMIK_DEVICE/SERIAL/CAL_FILE/CAL_SHA256` | rt-host | UMIK 采集声明（必填项缺失即 `mic_declaration_missing`，不猜） | 未声明 |
| `KHAEN_CAL_CAPTURE_CHANNELS` | rt-host | 采集读块通道数（1ch 设备设 1） | `2` |
| `KHAEN_CAL_CHANNELS` / `KHAEN_CAL_LAYOUT` / `KHAEN_CAL_LEVEL_DBFS` | rt-host | 播放通道/布局/驱动电平 | `0,1,2,3,4,5,7` / `4.1.2` / `-12` |

- **MOTU/CueMix 写入边界（硬规则）**：只允许 4 类用途——切采样率、切光口模式（ADAT↔Toslink）、整体静音、整体音量；不做 per-channel 写入，不给未使用 DAC 静音。
- **测试音安全**：默认关；开启后仍要求 `audible:true`+`confirm:true`、单次 ≤10 s（默认 1 s、-30 dBFS）、自动恢复节目输出、`/api/mute` 可立即打断；真机出声验证需白天窗口与用户许可。
- **深度诊断**：`GET /api/status` 加法 `mode`（rt-host socket 主路径有真值；file/process/不可用 → null+reason）；`GET /api/meta` 加法 `speaker_test` 能力三态。

### 4.5 低延迟档与 MIMO/dualrate 档参数建议（2026-12-16 N150 实测）

| 档位 | `KHAEN_BLOCK_FRAMES` | `KHAEN_BUFFER_PERIODS` | `KHAEN_JITTER_FRAMES` | `KHAEN_JITTER_MIN_FRAMES` | 适用与实测 |
| --- | --- | --- | --- | --- | --- |
| 缺省（当前生产） | 128 | 4 | 1024 | 0（不设） | 稳态自适应零调整；MIMO/dualrate 方案在此档实测通过 |
| 低延迟 | 128 | 2 | 384 | 384 | 生产形态 20 s 流 + 5 min 与 12 min 满速 2-period soak：xruns=0；12 min soak 全程仅启动首窗一次 4.41 ms（over4ms=1），其后 142 窗 max ≤3.12 ms、目标锁 384 零调整（>300 s 未下调）；下限锁 384 防止稳定期下调回 192 后遇迟到峰值再抬升 |
| MIMO / dualrate | 128 | 4 | 1024 | 0 | MIMO 5×LR4 单核增量 ≈0.9 ms/块（≈33% 单核预算）；dualrate（5×10 tap/band、LR4 IIR、HF fold FIR）≈1.29 ms/块（≈48% 单核预算）；均 xruns/underrun/stall=0 |
| 低延迟 + MIMO/dualrate（block 64） | 64 | 2 或 4 | 384（2p）/ 1024（4p） | 384（2p）/ 0（4p） | 需 block 64 方案（`plan_set_block` / `plan_remap_content` 副本）；N150 实测 MIMO 51% 单核、dualrate 67% 单核（相对 b128 每核占用几乎不变）；24 s × 4 case、120 s 与 10 min soak（2p，dualrate b64）均 xruns=0、over4ms=0；2-period 下 dualrate 最坏块 2.10–2.11 ms vs 缓冲 2.67 ms（余量 ~0.56 ms） |

- **有效下限**：host 侧把设定值夹到 `max(block_frames, min(设定, 该流 max_frames))`；`max_frames = min(环容量 - 4×block, 环容量×3/4, 1536)`，环容量 = `next_pow2(max(4×block, jitter+4×block, 512))`。例：block=128、jitter=384 时环 1024、`max_frames=512`，所以 384 合法；block=128、jitter=1024 时环 2048、`max_frames=1536`。实际生效上限看状态 `input_buffers[].adaptive.max_frames`。
- **低延迟档注意**：MOTU 实测接受 `buffer_periods=2` 的 128/256 与 64/128、64/256；block 64 需要对应 `block_frames=64` 的项目方案（当前生产方案是 128 块）。MIMO/dualrate 的 b64 副本在 N150 上实测过：MIMO 51% 单核、dualrate 67% 单核，2-period 下 120 s soak 均 xruns=0、over4ms=0，但 dualrate 最坏块 2.10–2.11 ms / 2.67 ms 缓冲（余量 ~0.56 ms）；10–12 min 长稳已测（xruns=0/over4ms=0），>30 min 长稳与出声仍 NOT_RUN。当前 N150 设备仍跑缺省档（periods=4、jitter=1024、min=0）；何时切低延迟档由用户拍板。
- **环境变量合法性**：`KHAEN_JITTER_MIN_FRAMES` 越界（非 0 且 < block_frames 或 > 1536）或非数字 → 启动 fail-closed（不静默夹取）；设 0/不设 = 旧行为。

## 5. 验证状态（如实标注）

| 项 | 状态 |
| --- | --- |
| `cargo build --release -p khaen-daemon` 本机构建 | 实测通过（Windows x86_64） |
| CI release workflow 首次运行 | **NOT_RUN**（需要打 tag 后观察） |
| `install.sh` / `rollback.sh` 在 N150 上演练 | **NOT_RUN**（需要部署窗口；N150 当前仍跑 v1 的 `tspi-rt-host`） |
| 设备上原子切换 + 服务重启 | **NOT_RUN** |
| `khaen-rt-host` Windows 上编译（stub 路径） | 实测通过（`cargo check`，Linux 专属代码不参与） |
| `khaen-rt-host` Linux 编译 | 由 CI 覆盖（本机无 libasound/pkg-config，交叉检查跑不通） |
| `khaen-rt-host` 真机出声（30 min / 8 h） | **NOT_RUN**（需要设备窗口 + 你的许可，且需要部署方提供 MOTU 速率辅助脚本） |
| release 打包 `khaen-rt-host` + 两个 unit + 环境变量模板 | 本次已改 `release.yml`/打包清单；**NOT_RUN**（需下次打 tag 实测） |

| 五个校准命令行工具离线测试（Windows） | 实测通过（`cargo test -p khaen-cal-tools`，含 WAV/判定/运行包） |
| 发布包打包校准工具 + 闭环文档 + 包装脚本 | **NOT_RUN**（本次已改打包清单，需下次打 tag 实测） |
| 真机闭环复测（基线录音 → 下发 → 施加录音 → 判定） | **NOT_RUN**（需要 MOTU ALSA PCM 名 + 出声窗口许可） |

## 6. 校准命令行工具包与闭环复测入口

发布包（`linux-x86_64`）现在除 `khaen-daemon`、`khaen-rt-host` 外，还包含五个离线校准工具：

| 二进制 | 作用 |
| --- | --- |
| `khaen-single-point` | 合成场景单点求解 → 参数/报告/方案/清单 |
| `khaen-plan-levels` | 方案文件 → 预测电平 |
| `khaen-band-levels` | 两段 WAV → 实测相对电平 |
| `khaen-closed-loop` | 两份电平集合 → 三态报告 |
| `khaen-closed-loop-run` | 方案 + 两段 WAV → 四文件证据包 |

包内同时带 `docs/calibration-cli.md`（命令行用法）与 `docs/CLOSED-LOOP.md`（闭环协议与现场手册），以及 `deploy/closed-loop-verdict.sh` 设备侧包装脚本。

现场流程与判据见 `docs/CLOSED-LOOP.md`：只读枚举 → 30 分钟基线 → 8 小时浸泡 → 基线录音 → 下发方案 → 施加录音 → `khaen-closed-loop-run` 判定 → 不通过回滚。

验证状态（如实）：离线工具与判定链路在 Windows 上测试通过；发布包打包与设备上执行 **NOT_RUN**（需要打 tag 与出声窗口）。
