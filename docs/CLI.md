# CLI —— `khaen` 统一入口

> 依据：决策 **D-040**（入口统一：发布件只出 3 个可执行，测试工具收进 `khaen dev`）、
> **D-041**（`khaen measure` 编排 + 隐藏的 `khaen measure-worker`）、**D-042**（部署门禁）。
> 决策原文在仓库外的 `HANDOFF/20261127-khaen-requirements-alignment/DECISIONS.md`。
>
> 本文只写**代码里真实存在**的行为：每条命令都注明「真的做了什么」，以及「拿不到时怎么报」。
> 本机（Windows 开发机）验过的：参数解析、帮助、`dev list`、`dev sound` 的 17 个子命令
> （库路径进程内执行，含 `gate` / `inspect` / `status` 的输出与退出码；外部 `khaen-sound` 兜底路径
> 仍有单元测试覆盖）、隐藏子命令 `measure-worker` 的识别与 `measure` 子命令的产物链（fake 后端全链
> + 没有 ALSA 时如实失败的负向用例；**真机出声测量是 NOT_RUN**）。
> **设备上（N150）的实测是 NOT_RUN**：本机没有 rt-host 控制 socket，也没有 ALSA。
> 谁在机器上保证这些规则不被绕过，见 §7。

## 1. 发布件里只有三个可执行（D-040 硬规则）

`/opt/khaen/current/bin` 里**只允许**这三个文件：

| 可执行 | 角色 | 只做什么 | 不做什么 |
| --- | --- | --- | --- |
| `khaen` | 统一入口（薄客户端 + 运维入口），crate `crates/cli` | 把用户/运维动作翻译成**对 rt-host 控制 socket 的一行 JSON**、对 daemon `/healthz` 的只读探活；用 `dev` 命名空间给开发期工具留一个入口 | crate 本身**不碰声卡**（没有 ALSA 依赖）；唯一会间接出声的是 `khaen dev sound`（进程内跑 `khaen_sound` 库，由它先过闸门再 spawn `aplay`/`arecord`，见 §3.2）；不做 DSP / 测量 / 求解，不复制 rt-host 与 daemon 的业务逻辑；不另造状态源——拿不到就报「不可用 + 原因」，**不补 0、不假成功** |
| `khaen-daemon` | 控制面，crate `crates/daemon` | REST API + 内嵌 WebUI（编译期 `include_bytes!` 打进 `webui/dist`）、校准/求解/应用的 job 编排、状态持久化（`/var/lib/khaen`）、经控制 socket 与 rt-host 通信 | 不跑实时音频线程（`deploy/khaen-daemon.service`：实时侧由 rt-host 负责）；**不为测量独占声卡**——测量由专用工具做（D-038），daemon 只负责停/启 rt-host 并调用工具；ALSA 只用于只读的设备能力枚举（`/api/device/*`） |
| `khaen-rt-host` | 实时数据面，crate `crates/rt-host` | AES67 RTP 输入 → 方案图 → ALSA `S24_3LE` 播放；**独占** ALSA 设备；控制 socket 一行一个 JSON op（CLI 用到的是 `status` / `master_volume` / `mute`，完整 op 表见 `docs/CONTRACTS.md` 的主机控制协议） | 不跑离线数学（求解 / 质量门 / 测量编排都不在 rt-host 里，D-037；迁移表见 `docs/OBSOLETE.md` §6）；实时路径不做文件 IO、不分配、不加锁（`crates/rt-check` 的 RT 契约检查盯着） |

其余研发期工具（`khaen-sound`、`khaen-analyze`、`khaen-cal-tools` 下的 13 个 CLI、`khaen-sweep`、
`khaen-render`、`khaen-measure`、`khaen-closed-loop*`、`rt-check` …）**在工作区仍然可以
`cargo build`，但不随发布件分发**；要用它们就走 `khaen dev …`（§3）。

本文件自身随发布件分发：`.github/workflows/release.yml` 把 `docs/CLI.md` 拷进发布件的
`docs/` 目录（与 `CLOSED-LOOP.md` / `PTP.md` / `DEPLOY-GATE.md` 一起）。

## 2. 产品命令（发布件对用户/运维的唯一界面）

| 命令 | 作用 | 真的做了什么 |
| --- | --- | --- |
| `khaen status [--json]` | 运行时状态 | 经 rt-host 控制 socket 发 `{"op":"status"}`；daemon `/healthz` 只回答「控制面还活着吗」。**退出码只看 rt-host**：拿不到 rt-host 状态 → 1 |
| `khaen doctor [--json]` | 只读自检 | 五项：platform、rt-host socket、daemon `/healthz`、`KHAEN_CONTROL_SOCKET`/`KHAEN_RT_SOCKET` 一致性、发布件目录布局。有 `fail` → 1；`warn` 不影响退出码 |
| `khaen volume [get] [--json]` | 读软件总音量 | rt-host `status` 回读的 `master_volume_db` / `requested` / `gain` / 静音；缺字段一律 `null` + 说明 |
| `khaen volume set <dB> [--dry-run]` | 设软件总音量 | 校验 `[-60, 0] dB` → 发 `{"op":"master_volume","db":…}`，回执原样打印；越界是用法错误（2） |
| `khaen volume mute` / `unmute [--dry-run]` | 静音开关 | 发 `{"op":"mute","mute":true/false}`（即 `program_mute`） |
| `khaen project` | 占位 | **未实现**，退出码 4，打印缺什么 |
| `khaen measure` | 占位 | **未实现**（产品测量链路在 daemon 编排里，见 §4；CLI 还没接） |
| `khaen solve` | 占位 | **未实现**（在 daemon 的 `/api/calibration/*` 里，CLI 还没接） |
| `khaen apply` | 占位 | **未实现**（prepare/commit/abort 还没转发） |

约定（三条都不许破）：

- **不编数**：拿不到的字段打印 `null` + 原因，不补 0、不猜默认值；
- **不假成功**：连不上 / 被拒 / 自检有失败项一律非 0；
- `--dry-run` 只打印将要发送的那一行 JSON，不碰控制面。

最小用法（本机实测过的解析路径；真机数据与设备状态有关）：

```bash
khaen --help                            # 完整帮助（产品命令与 dev 命令分两段）
khaen --version                         # 版本行；本机构建会明说「未注入 KHAEN_BUILD_VERSION」
khaen status                            # 人读状态；rt-host 不可用时退出码 1
khaen status --json                     # 同一份数据的 JSON（rt-host 与 daemon 两块，失败块给 ok:false+reason）
khaen doctor                            # 五项自检；有 fail → 退出码 1
khaen doctor --json                     # [{"name","level","detail"}, …]
khaen volume                            # 等于 khaen volume get
khaen volume get --json                 # 只读四个音量字段 + program_mute
khaen volume set -12.5 --dry-run        # 只打印 {"op":"master_volume","db":-12.5}，不发送
khaen volume set --db -12 --dry-run     # 同一个动作的另一种写法（--db 与位置参数等价）
khaen volume mute --dry-run             # 只打印 {"op":"mute","mute":true}
khaen volume unmute                     # 发 {"op":"mute","mute":false}
khaen project                           # 退出码 4（未实现）
```

## 3. `khaen dev` 命名空间（开发期工具，不用于用户环境）

`khaen dev …` 是**开发期工具**的入口，不是产品入口：这些工具不随发布件分发（§1），
产品链路也不许调用它们（D-040 的违背信号之一）。

### 3.1 `khaen dev list`

```bash
khaen dev            # 等价于 khaen dev list
khaen dev list       # 工具表 + 迁移状态，退出码 0
```

本机实际输出（`crates/cli/src/dev.rs` 的 `list()`；为省篇幅省掉末尾两行「发布件只装三个可执行」的说明，其余逐字）：

```
khaen dev —— 开发期工具（开发期工具，不用于用户环境；不随发布件分发）

  khaen dev sound       原工具 khaen-sound          已接入口：17 个子命令在 khaen 进程内走 khaen-sound 库（与旧 bin 逐字一致）；库不认识时才找外部 khaen-sound
  khaen dev analyze     原工具 khaen-analyze        已接入口：参数与 khaen-analyze 逐字一致（进程内走 khaen-analyze 库）
  khaen dev cal-tools   原工具 khaen-cal-tools      已接入口：13 个工具经 `khaen dev cal-tools <工具>` 逐字调用（进程内走 khaen-cal-tools 库）
  khaen dev render      原工具 khaen-render         已接入口：参数与 khaen-render 逐字一致（进程内走 khaen-render 库）
  khaen dev measure     原工具 khaen-measure        已接入口：参数与 khaen-measure 逐字一致（进程内走 khaen-measure 库）
  khaen dev motu        原工具 khaen-motu           已接入口：参数与 khaen-motu 逐字一致（进程内走 khaen-motu-cuemix 库）
  khaen dev rt-check    原工具 rt-check             已接入口：参数与 rt-check 逐字一致（进程内走 khaen-rt-check 库）
```

### 3.1.1 `khaen dev measure`：参数与旧 `khaen-measure` 逐字一致

- `khaen dev measure <argv…>` 把 argv 原样交给 `khaen_measure::cli`（`crates/measure-tool` 的库），与旧 `khaen-measure` 的 bin 是同一份实现；输出、退出码（0/1/2/3/4）都照工具自己的约定，不假装成功。
- 它只服务研发/排障；daemon 的产品测量链路仍走隐藏子命令 `khaen measure-worker`（D-041），不由 `dev measure` 承担。`khaen dev measure --help` 是测量工具的帮助（转发给库），不是 `khaen dev` 的工具表。
- 发布件仍只装 `khaen` / `khaen-daemon` / `khaen-rt-host` 三个可执行；`khaen-measure` 不分发。

### 3.1.2 `khaen dev motu`：参数与旧 `khaen-motu` 逐字一致

- `khaen dev motu <argv…>` 把 argv 原样交给 `khaen_motu_cuemix::cli::run_with_args`（与旧 `khaen-motu` bin 同一份解析/执行/退出码）；`--help`/`--version`/裸调用也由该库处理。
- CueMix 控制密码仍只从 `KHAEN_CUEMIX_PASSWORD` 读取，不经 argv，也不打印/落盘。它是开发/排障工具：会不会写设备取决于子命令（`info` 只读，`mute`/`volume` 写），生产控制面不走它。
- 发布件仍不装 `khaen-motu`；`khaen-motu-cuemix` 只是 `khaen` 进程内链接的纯 std 库。

### 3.2 `khaen dev sound`：子命令与参数与旧 `khaen-sound` **逐字一致**

工作区 `AGENTS.md` 的出声四步按这些名字写死，所以**不许改名、不许加新参数**。

**「逐字一致」的边界（2026-12-14 审计口径）**：
- **必须逐字一致**：17 个子命令名、位置参数、flag 名与默认值、退出码语义（0 允许 / 3 拒绝 / 2 用法错 / 4 未迁移 / 6 声压上限拒绝）、`inspect`/`status`/`gate` 的**机器可解析输出行**、审计行格式；
- **允许不同（不算违背）**：`-h/--help` 与裸调用的**排版文案**、未知子命令的**提示措辞**、以及**新增的能力**（例如 `--allow-loud`，它增加的是越权开关而不是改名）；
- 实测基线（2026-12-14）：17/17 名字、31 项默认值、12 个子命令 usage 逐字一致；差异只有 `--allow-loud` 与 3 条文案（`-h`、裸调用、未知子命令）。核对脚本与证据见 `HANDOFF/20261214-khaen-cli-surface/`。

**实现（2026-12-13 起）**：命令行实现本体在库 `khaen_sound::cli`（`crates/sound-tool/src/cli.rs`），
`khaen-sound` 那个 bin 只是它的薄壳（`src/main.rs`）。`khaen dev sound …` 把 argv **逐字**交给这份
库，在 `khaen` 进程内执行：发布件里没有 `khaen-sound` 二进制，也不需要第 4 个可执行（D-040）。

1. **库路径（发布件里的真实路径，优先）**：17 个名字全部在库里实现，进程内执行。参数、输出、
   退出码、闸门判定与审计行与旧 `khaen-sound` 逐字一致——`cargo test -p khaen-cli` 的
   `tests/dev_sound.rs` 跑真实 `khaen` 可执行，逐条断言 17 个名字都被识别、`inspect` 输出与旧 bin
   逐字相同（含 SPL 预测行）、`gate` 的 0/3 与审计行、`status` 的配额输出；`cargo test -p khaen-sound`
   再对照旧 bin 自身（用法 / 退出码 / 分发）。
2. **外部路径（只有工作区可能遇到）**：库里没有那个名字（例如旧工具以后加了新子命令、库还没搬）
   才按「同目录 → `PATH`」找 `khaen-sound` 逐字转发、退出码原样返回；两处都没有就如实报
   「未迁移」并返回 4，不假装成功。

| 子命令 | 做什么 | 参数（与 `khaen-sound` 逐字一致） | 库路径下（发布件） |
| --- | --- | --- | --- |
| `gate` | 问权限：现在能不能出声（不出声） | 无 | 库实现：0=允许 / 3=拒绝，审计行照写 |
| `inspect <WAV>` | 看文件响多久、最长连续几秒（不播放、不过闸门） | `<WAV>` | 库实现：同一套包络 + SPL 预测（链路增益 131.9 dB，±5 dB） |
| `status` | 看今日已用配额与时间窗 | 无 | 库实现：0 |
| `log` | 读审计日志 | `[--since YYYY-MM-DD] [--last N]` | 库实现：0（还没有审计文件也 0，只说「还没有」） |
| `play <WAV>` | 干跑 / 真出声 | `[--device DEV] [--dry-run] [--allow-loud]` | 库实现：`--dry-run` 不出声；真跑必须过闸门（0 播 / 3 策略拒 / **6 声压拒**），`--allow-loud` 显式越权并留痕，`aplay` 起不来或失败 = 1 |
| `measure` | 播放 + 录音（测量） | `--wav <WAV> --out <DIR> --tag <NAME> [--lead 2.5] [--tail 3.5] [--gain-db 0] [--dry-run] [--device DEV] [--mic DEV] [--allow-loud]` | 库实现：先过闸门（含**声压上限 80 dB SPL**，预测超了退 6）；真跑调 `arecord` + `aplay`（要设备与时段，本机 NOT_RUN） |
| `campaign` | 一次跑完整套方案：逐条 `measure` + 末尾 bench-compare | `[--wav-dir DIR] [--out DIR] [--schemes a,b,c] [--gain-db 0] [--pause 3] [--runsheet JSON]` | 库实现：缺方案文件逐条报错，有失败 = 2 |
| `music` | 立体声音乐 → MIMO 五路 → 22 声道播放文件（只写文件） | `--in <立体声WAV> [--plants DIR] [--support on/off] [--start 0] [--dur 60] [--peak-dbfs -52] [--lookahead 100] [--out <WAV>] [--match-band-rms <dB>]` | 库实现：只写文件、不出声 |
| `decay` | 录音的带内余振衰减（只读文件） | `--raw <录音.raw> [--at <秒>] [--lo 50] [--hi 200] [--target-db 30] [--profile]` | 库实现：只读 |
| `banddecay` | 逐频带、逐次 kick 的衰减时间 | `--raw <录音.raw> [--drop 20] [--ref <源WAV>] [--ref-start <秒>]` | 库实现：只读 |
| `abkick` | 源文件触发的 A/B 拖尾对比 | `--src <源WAV> --off <off录音.raw> --on <on录音.raw> [--drop 20]` | 库实现：只读 |
| `modelerr` | 模型误差：实测 vs 按 plant 预测（增益/相位/相干） | `--wav <22ch播放文件> --rec <umik.raw> --plants <DIR> [--rec-skip 1.0]` | 库实现：只读 |
| `music-ab` | 音乐 A/B：渲染两版 → 放 + 录 → 逐带逐 kick 对比 | `--in <立体声WAV> [--plants DIR] [--out DIR] [--start 60] [--dur 60] [--peak-dbfs -52] [--drop 20] [--free-device]` | 库实现：渲染只写文件；放 + 录要设备与时段（本机 NOT_RUN） |
| `lab` | 低频支援实验链路（设计/激励/被控对象/校验/版本登记，纯计算与落盘，不开音频设备） | 由 `khaen-sound-lab` 定义（库实现里转给 `khaen_sound_lab`） | 库实现：纯计算与落盘 |
| `help` / `-h` / `--help` | 打印 `dev sound` 用法 | 无 | CLI 自己打印，0 |
| （裸调用） | 打印 `dev sound` 用法 | 无 | CLI 自己打印，2（与旧 bin 裸调用一致） |

> 记一条旧工具的文案缺陷（不改旧行为，写在这里免得踩第二次）：`khaen-sound decay` 的用法行写的是
> `--band 50 200`，但代码实际解析的是 `--lo` / `--hi`（`crates/sound-tool/src/cli.rs`，随搬迁原样保留）。
> `khaen dev sound` 走同一份库代码，因此以**代码**为准。

退出码与审计：`gate` 0=允许 / 3=拒绝；其余子命令沿用旧工具的退出码（0=成功、1=运行失败如 `aplay`/文件读写失败、2=用法错误、3=策略闸门拒绝），
外加 **6 = 声压上限拒绝**（`measure` / `play` 预测峰值超过 80 dB SPL）。

**声压上限（2026-12-14）**：`measure` / `play`（含 `khaen dev sound` 的同一条库实现）
在**打开设备之前**按 `predict_spl(峰值 + --gain-db)` 算预测麦克风峰值；超过 **80.0 dB SPL** 即拒绝执行、
退出码 **6**，stderr 同时给出预测值、上限、把预测压回 80.0 所需的 `--gain-db`（例：`--gain-db -27.4`）
与越权开关。为什么不是 3：3 是时段/时长/配额这类**策略**拒绝（等一等就行），6 是**声压安全**拒绝
（只能降增益）；为什么不是 4：4 是「未实现」（上层据此判能力缺失），而声压拒绝是「实现了但拒绝执行」；
为什么不是 5：sound-lab 的 `lab bench` 预算不守、`lab stim --cancel` 夹断已占用 5。
口径与 `predict_spl` / `CHAIN_GAIN_DB = 131.9` 一致（±5 dB 不确定度），闸门按预测值判、不做事后修正；
`measure` 优先用**测量段**峰值（`--segment` / 同目录 `stim.json`），推不出才退全文件峰值（只会更严）。
`--dry-run` 与真跑走**同一处判定**：干跑说会被拒，真跑一定退 6。
`--allow-loud` 是唯一越权口：stdout 打 `WARN 用户显式越权（--allow-loud）`，审计行写
`"status":"overridden"` + `"note":"用户显式越权…"`；`play` 本身不做衰减，所以它的建议是「先按该增益重新渲染」。
常量：`khaen_cli::EXIT_SPL_CEILING`（`crates/cli/src/lib.rs`）与
`khaen_sound::cli::EXIT_SPL_CEILING`（`crates/sound-tool/src/cli.rs`）——依赖方向是
`khaen-cli → khaen-sound`，所以库自带同名常量，CLI 侧用 `const assert` 在编译期钉死两者相等；
`measure-tool` 用库常量做 `rc=6 → Denied(声压上限)` 的映射。
所有尝试（允许或拒绝）都写审计日志（`KHAEN_SOUND_AUDIT`，默认 `/var/lib/khaen-sound/audit.jsonl`）——库路径照写，
配额统计与 `khaen dev sound log` / `status` 读的就是这份文件。

```bash
khaen dev sound -h
khaen dev sound gate                                     # 0 才继续；3 = 现在不许出声
khaen dev sound inspect /var/lib/khaen/lab/play_x.wav    # 不出声，先看连续时长
khaen dev sound play /var/lib/khaen/lab/play_x.wav --dry-run
khaen dev sound measure --wav /var/lib/khaen/lab/play_x.wav --out /var/lib/khaen/lab/rec --tag baseline --dry-run
khaen dev sound status                                   # 今日配额与时间窗（库路径，只读）
```

出声四步照旧：`gate`（0 才继续）→ `play --dry-run` → 限时真出声（单次连续 ≤ 10 分钟）→
立刻恢复静音（`khaen volume mute`，或直接给控制 socket 发 `{"op":"mute","mute":true}`）。

### 3.3 其余 dev 工具（全部已接入口）

| `khaen dev …` | 原可执行 | 是什么（crate 的 description） | 现状 |
| --- | --- | --- | --- |
| `analyze` | `khaen-analyze` | WAV 频谱 / 包络 / 频段电平对比（纯 Rust，确定性 JSON） | 已接入口（见下） |
| `cal-tools` | `khaen-cal-tools`（crate；13 个 CLI：`khaen-single-point`、`khaen-closed-loop`、`khaen-closed-loop-run`、`khaen-plan-levels`、`khaen-band-levels`、`khaen-fir-plan`、`khaen-scene-plan`、`khaen-sweep`、`khaen-cal-step`、`khaen-cal-metrics`、`khaen-cal-plant`、`khaen-level-ramp`、`khaen-render-levels`） | 离线校准 CLI（单点 scene job、闭环判决、各级电平、扫频、plant 拟合…） | 组入口，已接入口（见下） |
| `render` | `khaen-render` | 由 FIR 系数 + SPL 校准产物合成 MOTU 22 声道测量 WAV（唤醒前奏、逐路增益、峰值上限） | 已接入口（见下） |
| `measure` | `khaen-measure` | 测量编排：多点/多麦计划、受闸门控制的 burst、流偏移、只读设备快照 | 已接入口（见 §3.1.1） |
| `motu` | `khaen-motu`（crate `khaen-motu-cuemix`） | MOTU UltraLite-mk5 CueMix 5 控制：WS datastore、单键写 + 立即回读 | 已接入口（见 §3.1.2） |
| `rt-check` | `rt-check` | 离线 RT 契约检查：ABI 布局、禁止调用、析构审计、RT 模块清单覆盖、依赖方向 | 已接入口（见下） |

注意 `khaen measure`（产品命令，占位）与 `khaen dev measure`（开发期工具 `khaen-measure`）**同名不同物**：
前者是产品测量链路，后者是旧的测量编排工具。

关于 `rt-check`：它是**工作区**里的门禁工具，CI 与常规用法是

```bash
cargo run -q -p khaen-rt-check -- abi-layout
cargo run -q -p khaen-rt-check -- forbid --root crates/host
cargo run -q -p khaen-rt-check -- drop-audit --root crates/host
cargo run -q -p khaen-rt-check -- coverage
cargo run -q -p khaen-rt-check -- deps
```

也可以在 `khaen dev rt-check` 下逐字调用（与旧 `rt-check` 同一份库入口）；退出码是
**0=PASS / 1=检查失败 / 2=用法或 IO 错误 / 3=子命令尚未实现**（`plan-hash`、`state-machine`
目前是 3）。CI 的 `RT contract checks` 步骤仍直接跑 `cargo run`，不经过 `khaen dev`。

关于 `analyze`：`khaen dev analyze` 把 argv 逐字交给 `khaen_analyze::cli`（与旧 `khaen-analyze`
同一份实现），四个子命令 `spectrum` / `envelope` / `compare` / `band-snr` 全部在 `khaen`
进程内执行；只读 WAV、只写 JSON，不碰设备、不联网。退出码 0 成功 / 2 输入或用法错误 /
1 写输出失败；stdout 一行 JSON 摘要（含输出文件 sha256），错误写 stderr 一行 `<CODE>: <message>`。

关于 `render`：`khaen dev render` 把 argv 逐字交给 `khaen_render::cli`（与旧 `khaen-render`
同一份实现），`render`（spec → 22 声道测量 WAV）/ `inspect`（回读自检）/ `bands`（量频段电平）
全部在 `khaen` 进程内执行，**只做离线文件生成与回读，不碰 ALSA、不播放、不访问设备**。
退出码 0 成功 / 2 用法或输入错误 / 3 渲染完成但未达目标 SPL（那份文件不可用于测量）。

关于 `cal-tools`：`khaen dev cal-tools <工具> [参数…]` 把 `<工具>` 之后的 argv 逐字交给对应的旧
离线校准 CLI 实现（13 个实现都在 `khaen-cal-tools` 库的 `tools::*` 模块里，旧 `khaen-*`
二进制只是同一份实现的薄壳，不进发布件）。工具名可写旧可执行全名（`khaen-sweep`）或去掉
`khaen-` 的短名（`sweep`）：

```bash
khaen dev cal-tools list                  # 13 个工具（全名 + 短名）
khaen dev cal-tools sweep --help
khaen dev cal-tools cal-step --help
khaen dev cal-tools khaen-sweep --help    # 与 `sweep --help` 等价
```

`list` / `help` / 裸调用是组入口自己的行为（exit 0）；未知工具 exit 2。其余输出、退出码与旧
`khaen-*` 逐字一致（0 成功、2 用法/输入错误、1 写失败或判据未过、3 未通过/写失败等，按各工具
原语义）。全部是离线计算，**不打开声卡、不发声、不联网**；`cal-step l1 --cmd` 仅在显式给出时
执行现场录音命令。

### 3.4 还没收进 `khaen dev` 的可执行目标（诚实清单）

D-040 的目标是「现有测试/实验工具**全部**收进 `khaen dev <name>`」。上表的 7 个名字现在全部
已接入口（`sound` 17 个子命令；`cal-tools` 以组入口覆盖 13 个旧 CLI）。下面这些目标仍然只在
工作区里、没有对应的 `khaen dev` 入口：

| 目标 | 说明 |
| --- | --- |
| `khaen-admm-design --example admm-parity` / `khaen-td-design --example td-parity` / `khaen-mimo-controller --example mimo-parity` / `khaen-budget --example budget-parity` | 各设计算法与参考实现的**对照示例**（Cargo examples，不是 bin）。这四个 crate 是离线研究库，未接入任何 bin，接线与用法见 [CRATES.md](CRATES.md) |
| `xtask` | `cargo xtask` 的构建辅助（如 `ui`），不是运行期工具 |
| `khaen-bench` | 性能基线 **bin**（`khaen-bench [选项]`，见 [crates/khaen-bench/README.md](../crates/khaen-bench/README.md)）；未收进 `khaen dev`，不随发布件分发 |
| `khaen-sound-lab` | 库（无 bin）；它的能力通过 `khaen dev sound lab` 暴露 |

另外：D-040 正文举例的 `khaen dev sweep`、`khaen dev cal-step` 这种**逐个名字**的入口仍不存在，
现在统一走 `khaen dev cal-tools sweep` / `khaen dev cal-tools cal-step`。这属于「还没做完」，不是「已经做完」。

**核对结论：截至本文，`khaen dev` 下的 7 个工具（`sound` 17 个子命令；`cal-tools` 13 个旧 CLI）
全部已接入口，没有 exit 4 占位；但 §3.4 表里的 parity 示例 / xtask / khaen-bench / khaen-sound-lab 等目标仍只在工作区，且
`khaen dev sweep` 这类逐个短名入口尚未提供。**

## 4. 隐藏子命令（D-041）：`khaen measure-worker` —— 已实现真实测量（只录，不判）

D-041 定的是「同一个 `khaen` 二进制，多角色」：

1. **用户 / 网页入口**：`POST /api/projects/{id}/measure`（网页「开始校准」按钮）或
   `khaen measure --project <id>`，两者都只是**请求 daemon 编排**；
2. **daemon 编排**：停 rt-host（释放 ALSA）→ spawn
   `<bin>/khaen measure-worker measure --project <id> --output-dir <dir> --audible … --json` →
   等退出 → 启回 rt-host（`plan_watch` 重推方案）→ 校验产物 sha256 → 写 job 记录；
3. **worker 是隐藏子命令**：**不出现在 `khaen --help` 的产品命令表里**，也不在 `khaen dev`
   下（不面向用户手动调用）；它独占 ALSA、播预生成扫频、录回、写逐通道 WAV + 回执（元数据 +
   sha256）、用退出码表达结果，`--json` 时 stdout 只留一行 JSON 结果；
4. 两者只通过**命令行参数、输出文件、退出码、JSON 报告**通信，不共享内存、不额外开 socket。

**代码现状（2026-12-13，已实现）**：

- `measure` 子命令落在 `crates/measure-tool/src/measure.rs`（`khaen_measure::cli` 的第五个
  子命令，与旧 `khaen-measure` 可执行同一份实现）。`khaen measure-worker <参数…>` 仍把 argv
  **原样**交给它，所以 `khaen measure-worker measure …` 就是 daemon 真正调到的那条命令；
  `khaen --help` 里不列 `measure-worker`（`crates/cli/src/help.rs` 的测试盯着这一点）。
- daemon 侧（`crates/daemon/src/calibration/measure_tool.rs`）默认程序是**同目录的 `khaen`**
  加子命令 `measure-worker`；`KHAEN_CAL_MEASURE_PROGRAM` 显式覆盖仍按旧用法（**不加**子命令）。
  `KHAEN_CAL_MEASURE_TOOL=fake` 仍只给 daemon 的测试用，`KHAEN_CAL_MEASURE_RT_HOST_UNIT` 仍可
  覆盖停/启的 systemd 单元，调用前后由 daemon 停/启 rt-host。
- 发布件仍然是**恰好三个可执行**（§1、§7）：worker 是 `khaen` 的第二个角色，不是第 4 个二进制。

**参数表**（`khaen-measure measure --help` 是权威列表；daemon 只会传前 6 行那几个）：

| 参数 | 语义 | 缺省 |
| --- | --- | --- |
| `--project ID` | 工程 id（写进回执） | **必填** |
| `--output-dir DIR` | 输出目录；**必须已存在**（daemon 建 `<project>/measurement`），worker 只往里写 | **必填** |
| `--audible` | 可闻扫频授权（P08） | **必填**；缺了退出码 3，不写任何文件、不出声 |
| `--channels 0,2` | 要测的播放通道，每通道一次独立会话 | `0` |
| `--level-dbfs -30` | 驱动电平（dBFS，允许 −60..=−1） | `−30`（声学口径） |
| `--sample-rate-hz 48000` | 采样率 | `48000`；只支持 48000/96000 |
| `--sweep-seconds` / `--repeats` / `--pre-seconds` / `--post-seconds` | 扫频时长、遍数、前/后静音 | `5.0` / `3` / `1.5` / `1.5`（rt-host 校准常量） |
| `--playback-device` / `--capture-device` | ALSA 设备名 | `$KHAEN_ALSA_DEVICE` → `default`；`$KHAEN_UMIK_DEVICE` → `hw:0,0`（与 rt-host 当前用的那对一致） |
| `--playback-channels` / `--capture-channels` | 播放宽度 / 采集读块通道数 | `$KHAEN_OUTPUT_CHANNELS`/`$KHAEN_CHANNELS` → 2（仍被抬到 ≥ max(channel)+1）；`$KHAEN_CAL_CAPTURE_CHANNELS` → 2 |
| `--backend alsa\|fake` | `alsa` = 真设备；`fake` = 合成采集（只给单测） | `alsa` |
| `--json` | stdout 只留一行 JSON（其余日志走 stderr） | 无 |

**产物（daemon 只认文件，逐字节校验）**：

- `capture/ch<ch>.wav`：每通道 24-bit PCM WAV，采样率 = `--sample-rate-hz`，通道数 = 采集设备
  宽度（daemon 的 RIFF 解析器只接受 1..=8 通道；单文件 ≤64 MiB、总计 ≤256 MiB）；
- `tool-receipt.json`（schema `khaen-measure-tool-receipt/v1`）：`tool` / `tool_version` /
  `recorded_unix` / `audible` / `project` / `sample_rate_hz`，以及每份采集的 `channel` /
  `path`（绝对路径，必须落在 `--output-dir` 内）/ `sha256` / `bytes` / `sample_rate_hz` /
  `channels` / `frames` / `recorded_unix`。daemon 会重算每份 WAV 的 sha256、解析 RIFF 头，
  任何不一致都按 `E_MEASURE_CAPTURE` 失败——所以这些字段必须写成 JSON **整数**（写成 `3.0`
  会被 daemon 的 `as_u64` 读成 null）。
- 回执里另有 `backend` / `simulated` / `devices` / `sweep` / `quality_gate` / `warnings`
  （daemon 忽略未知键；这些是给人排障用的）。

**真实路径怎么走（不经过 `khaen-sound`，D-039）**：复用 khaen-calibration 的
`SweepConfig` / `SweepPlayer` / `TimelinePlaybackSource` 渲染该通道的对数扫频（20 Hz–20 kHz、
fade、前后静音、峰值门），`ToolsEngine` 用 `arecord` + `aplay` 以 S24_3LE 打开
`--playback-device` / `--capture-device`（采集先起、settle 1200 ms、逐通道一次会话），采回的
设备字节原样写成 WAV。独占靠「daemon 先停 rt-host + 直接打开 `hw:` 设备」；设备名配成
`default` / `plughw:` 这类 plugin 时，回执与 JSON 的 `warnings` 会点出排他性不再由 worker 保证。
本机（Windows）没有 ALSA：真路径会如实失败（`E_MEASURE_DEVICE`，退出码 4），不会退化成假测量。

**质量门（如实标注：没做就不写做了）**：worker 只录——不做 IR 提取、不做 SNR/削波/onset 门、
不做白噪声电平校准。回执与 JSON 里是 `"quality_gate": {"performed": false, "reason": …}`；
daemon 的 measure-only report 也仍然是 `verdict: null`（它本来就不判 PASS）。

**`fake` 后端（只给单测）**：`--backend fake` 走 khaen-calibration 的 `FakeEngine` 合成采集，
与真路径共用同一条「采集字节 → WAV → 回执」链路；回执与 JSON 标 `"backend": "fake"`、
`"simulated": true`，不会被当成真设备测量。生产配置里不该出现它。

**退出码与稳定码**（daemon 只看退出码，非 0 时把 stderr 当失败原因）：

- `0` 成功；`2` 用法/配置错误（目录不存在、通道越界、采样率不支持…）；`3` 缺少
  `--audible` 授权；`4` 设备或运行错误（`1` 不由 `measure` 产生，见 §5）；
- 稳定码：`E_MEASURE_USAGE` / `E_MEASURE_AUTHORIZATION` / `E_MEASURE_OUTPUT_DIR` /
  `E_MEASURE_OUTPUT_NOT_WRITABLE` / `E_MEASURE_CHANNEL` / `E_MEASURE_DEVICE` /
  `E_MEASURE_CAPTURE_INCOMPLETE` / `E_MEASURE_RECEIPT`（stderr 形如
  `E_MEASURE_DEVICE: …`）。

**NOT_RUN**：真机出声测量（要授权窗口，还要先停 rt-host 让出设备）。本机只验证了 fake 后端的
整条产物链（WAV + 回执 + daemon 口径的 sha256/RIFF 校验）与「没有 ALSA 时如实失败」的负向用例。

**出声出口（2026-12-14 审计澄清）**：`measure-worker` 的出声与采集走
`khaen_calibration::stage_backend::ToolsEngine`（直接 arecord/aplay 驱动 `hw:` 设备，含独占与
period/buffer 参数），**不经过 `khaen-sound`、也不经过 `khaen dev`**。仓库里另一处会 spawn
`khaen-sound` 的是 `crates/measure-tool/src/emit.rs`，它属于旧 `khaen-measure` 工具（dev-only，
不随发布件分发的第三个角色之外的历史工具）的出口，**不是产品测量链路**；读到这里时不要把它
当成「产品还在依赖一个已不存在的二进制」的证据。

## 5. 退出码

`khaen`：

| 退出码 | 含义 |
| --- | --- |
| 0 | 成功 |
| 1 | 运行失败（连不上控制通道、契约不符、自检有失败项） |
| 2 | 用法错误（未知子命令、参数不认识、`volume set` 越界、`dev sound` 裸调用） |
| 3 | 策略闸门拒绝（`khaen dev sound gate`：时段 / 连续时长 / 日配额；与 `khaen-sound gate` 一致） |
| 6 | **声压上限拒绝**（`khaen dev sound measure` / `play` 预测峰值 > 80 dB SPL。与 3 分开：3 等一等就行，6 只能降 `--gain-db` / 重新渲染，或显式 `--allow-loud` 越权） |
| 4 | 未实现（产品占位命令；`khaen dev` 的 7 个工具全部已接入口，`dev sound` 只有「库不认识该子命令且找不到外部 `khaen-sound`」才会 4——17 个名字都已在库里实现） |

`dev sound` 的退出码来自库实现（0/1/2/3 与旧 `khaen-sound` 逐字一致；现多一个 **6 = 声压上限拒绝**），CLI 原样返回、不改写；
只有退回外部二进制那条路（库不认识该子命令）才换成旧工具的退出码。

隐藏子命令 `khaen measure-worker` 同样**不改写**退出码：原样返回 `khaen-measure` 的取值。
`measure` 子命令用 0 / 2 / 3 / 4（0 成功 / 2 用法或配置错误 / 3 缺少 `--audible` 授权 /
4 设备或运行错误，见 §4），其余子命令沿用 0 / 1 / 2 / 3 / 4（1 = 有失败组）。daemon 只按
0 / 非 0 判成败，非 0 时把 worker 的 stderr 作为失败原因写进 job error（不伪造测量数据）。

`rt-check`（工作区工具；也经 `khaen dev rt-check` 逐字调用）：0=PASS / 1=检查失败 / 2=用法或 IO 错误 / 3=尚未实现。

## 6. 环境变量

| 变量 | 用在哪 | 默认 |
| --- | --- | --- |
| `KHAEN_CONTROL_SOCKET` | rt-host 侧的控制 socket 路径（CLI 优先读它） | `/run/khaen/rt-host.sock` |
| `KHAEN_RT_SOCKET` | daemon 侧的同一条 socket（CLI 在缺前者时读它） | 同上 |
| `KHAEN_DAEMON_URL` | daemon 基地址（只用于 `/healthz` 探活） | `http://127.0.0.1:8730` |
| `KHAEN_SOUND_AUDIT` | `dev sound` 的出声审计日志 | `/var/lib/khaen-sound/audit.jsonl` |
| `KHAEN_BUILD_VERSION` | 构建期版本注入（`deploy/build-release.sh` 设置）；未注入时 `--version` 明说 | 未注入 |
| `KHAEN_CAL_MEASURE_PROGRAM` | daemon 的测量**程序**覆盖（§4）；显式设置时**不加** `measure-worker` 子命令（旧用法） | 未设置 = 同目录 `khaen` + 子命令 `measure-worker` |
| `KHAEN_CAL_MEASURE_TOOL` | daemon 的测量适配器选择（`external` / `fake`） | `external` |
| `KHAEN_CAL_MEASURE_RT_HOST_UNIT` | 测量前后由 daemon 停/启的 systemd 单元（`off`=不管理） | `khaen-rt-host` |
| `KHAEN_MEASURE_BACKEND` | `measure` worker 的后端缺省（`alsa` / `fake`；`fake` 只给单测，见 §4） | `alsa` |
| `KHAEN_ALSA_DEVICE` / `KHAEN_UMIK_DEVICE` / `KHAEN_CAL_CAPTURE_CHANNELS` / `KHAEN_OUTPUT_CHANNELS` | `measure` worker 的设备与通道宽度缺省（与 rt-host 当前用的那对一致，见 §4） | `default` / `hw:0,0` / `2` / `2` |

## 7. 机器检查（断言）：谁保证 §1 与 §3.2 不靠自觉

| 位置 | 检查 | 触发方式 |
| --- | --- | --- |
| `deploy/build-release.sh` | 断言 1：三个可执行都构建出来；断言 2：release 目录里没有混进别的 `khaen*` / `rt-check` / `khaen-lab*` 可执行 | 构建配方变了就红（exit 1） |
| `deploy/install.sh` | manifest / BUILD / 版本一致性；`bin/` 的**名字集合恰好三个**（多一个、少一个都 exit 1） | 发布件里混进研发工具或缺件 |
| `deploy/release.sh` | 解包后、`install.sh` **之前**，先在本机解包目录上断言 `bin/` 恰好三个可执行（`STEP_OK package-bins`；不符 exit 17） | 发布件里混进研发工具（在落到设备之前就拦） |
| `deploy/smoke-test.sh` | 设备侧 `KHAEN_BIN_DIR`（默认 `/opt/khaen/current/bin`）名字集合恰好三个；`KHAEN_REQUIRE_RELEASE=1` 时目录缺失也算失败 | 装机目录不对 / 发布件不完整 |
| `deploy/verify-deploy.sh` | 第 1 项：`current/bin` 恰好三个；第 1b 项：**执行** `current/bin/khaen dev list`，必须带全部 dev 入口，且 `khaen dev sound` 用法里列出 gate / inspect / play / measure（执行二进制判断，不是 grep 帮助文本） | dev 入口缺一个就红 |
| `.github/workflows/ci.yml` | 用**最新已发布 release 包**真跑 `deploy/install.sh`，断言 `current/bin` 文件数 == 3 且三个都可执行 | 发布包不完整 / 权限丢了 |
| `khaen doctor` | 运行时：自身目录里出现 `DEV_TOOLS` 的原可执行名 → `release-layout` = warn（不判 fail：开发机构建本来就混着） | 发布件目录里混进研发工具 |

手工验证「故意红」（在 Linux 工作站 / 设备上）：

```bash
VER=0.2.20   # 换成你手上的版本

# 1) 发布件多一个可执行 -> install.sh 红（release contains non-product executables: khaen-analyze）
#    必须**重新打包**：install.sh 校验的是它自己解包出来的 stage，改解包目录不算。
mkdir -p /tmp/red && tar -xzf "khaen-${VER}-linux-x86_64.tar.gz" -C /tmp/red
cp /path/to/khaen-analyze "/tmp/red/khaen-${VER}-linux-x86_64/bin/"
( cd /tmp/red && tar -czf "khaen-${VER}-linux-x86_64.tar.gz" "khaen-${VER}-linux-x86_64" )
sudo bash "/tmp/red/khaen-${VER}-linux-x86_64/deploy/install.sh" \
    "/tmp/red/khaen-${VER}-linux-x86_64.tar.gz" --no-restart

# 2) 「dev 入口缺一个」的判定逻辑：不连设备也能红/绿
bash deploy/verify-deploy.sh --self-test
#    自检里 F 组是真实形状的样本：全齐 -> 0 缺失；删掉 motu -> 点名 motu；删掉 play -> 点名 play

# 3) 设备上真的缺入口 -> verify-deploy.sh 第 1b 项红
#    （第 2 项 sha256 也会红：二进制被换掉了。测完记得把真二进制放回去）
printf '#!/bin/sh\nexit 0\n' | sudo tee /opt/khaen/current/bin/khaen.stub >/dev/null
sudo mv /opt/khaen/current/bin/khaen.stub /opt/khaen/current/bin/khaen
sudo chmod 755 /opt/khaen/current/bin/khaen
KHAEN_DEPLOY_PASSWORD=x bash deploy/verify-deploy.sh --ssh root@192.168.63.222 --expect "${VER}"

# 4) 设备目录多一个文件 -> verify-deploy.sh 第 1 项红
sudo touch /opt/khaen/current/bin/khaen-sound
```

> 提醒：`install.sh` 拒绝覆盖已安装的同版本目录（`refusing to overwrite`），做手工红测试要在
> `/tmp` 里**重新打包**后的 tar.gz 上做（改解包目录不算），别在设备上反复装同一版本。

## 8. 为什么这样做（方案理由）

- **背景**：发布件里混着一堆测试工具（`khaen-sound`、`khaen-sweep`、`khaen-cal-*`、`khaen-render*`…），
  用户分不清哪个是产品入口、哪个会出声、哪个会动设备；2026-12-09 的出声事故正是「靠自觉」失效。
- **备选方案（否掉）**：① 保留这些二进制、只在文档里标注「别用」——靠自觉，事故已经证明不行；
  ② 直接删 crate / 删 bin——开发期能力一起没了，测试与测量没法做。
- **选择**：新建薄客户端 `khaen`（`crates/cli`），产品命令直连既有控制面；研发期工具收进
  `khaen dev` 命名空间，发布件只装三个可执行（D-040）。测量用「同一二进制多角色」：
  用户入口 `khaen measure`（经 daemon 编排）+ 隐藏的 `khaen measure-worker`（D-041）。
- **代价/边界**：`khaen` 不复制业务逻辑（rt-host/daemon 仍是唯一事实源），因此控制面不可用时它
  只能报不可用；迁移没完成的 dev 工具只能报 4（§3.4 是清单）。隐藏子命令 `measure-worker`
  同理只是**复用** `khaen-measure` 的库入口（argv 与退出码逐字转发）：在真测量实现落地之前，
  它只能如实转出工具自己的错误与退出码，不会让发布件「看起来能测」（§4）。
- **违背信号**：发布件里又出现第 4 个可执行；产品命令开始自己编数值；`khaen dev sound` 改名或加参数；
  产品链路（daemon/前端）调用 `khaen dev` 下的任何工具；`khaen-sound` 作为命令名再次出现在用户文档里。

## 9. 还没做的（如实清单）

- `khaen dev` 下 7 个工具（`sound` / `measure` / `motu` / `rt-check` / `analyze` / `render` / `cal-tools`）全部已接入口，没有 exit 4 占位。`khaen dev sound` 的 17 个名字已在库实现、
  发布件里可用（2026-12-13 起）；**真出声类子命令（`play` 真跑 / `measure` / `campaign` / `music-ab`）
  本机 NOT_RUN**：需要设备与出声时段，且 2026-12-13 是周日（全天禁止出声）。
- `khaen measure-worker measure` 已实现（`measure` 子命令 + `capture/ch<ch>.wav` +
  `tool-receipt.json`，复用 khaen-calibration 的扫频/采集引擎，见 §4）；但**真机出声测量是
  NOT_RUN**（要授权窗口并先停 rt-host），本机只跑了 fake 后端全链与「没有 ALSA 时如实失败」。
  `khaen measure` 产品命令仍是占位。
- D-040 正文里点名的 `info` 子命令没有单独实现：同类信息现在由 `khaen status` / `khaen doctor` 提供；
  是否需要 `info` 这个名字另行决定。
- 产品命令 `project` / `measure` / `solve` / `apply` 仍是占位（4）。
- **NOT_RUN**：设备（N150 / 泰山派）上的 `khaen status` / `doctor` / `volume` / `dev sound gate`
  实测没在本机跑（Windows 开发机没有 Unix socket、没有 ALSA）；设备侧的机器检查靠
  `deploy/verify-deploy.sh`（它的 `--self-test` 不连设备也能验证解析逻辑）。
