# CLI —— `khaen` 统一入口

> 依据：决策 **D-040**（入口统一：发布件只出 3 个可执行，测试工具收进 `khaen dev`）、
> **D-041**（`khaen measure` 编排 + 隐藏的 `khaen measure-worker`）、**D-042**（部署门禁）。
> 决策原文在仓库外的 `HANDOFF/20261127-khaen-requirements-alignment/DECISIONS.md`。
>
> 本文只写**代码里真实存在**的行为：每条命令都注明「真的做了什么」，以及「拿不到时怎么报」。
> 本机（Windows 开发机）验过的：参数解析、帮助、`dev list`、`dev sound` 的两条路（转发 / 兜底）、
> 隐藏子命令 `measure-worker` 的识别与参数逐字透传（不发声、不碰设备）。
> **设备上（N150）的实测是 NOT_RUN**：本机没有 rt-host 控制 socket，也没有 ALSA。
> 谁在机器上保证这些规则不被绕过，见 §7。

## 1. 发布件里只有三个可执行（D-040 硬规则）

`/opt/khaen/current/bin` 里**只允许**这三个文件：

| 可执行 | 角色 | 只做什么 | 不做什么 |
| --- | --- | --- | --- |
| `khaen` | 统一入口（薄客户端 + 运维入口），crate `crates/cli` | 把用户/运维动作翻译成**对 rt-host 控制 socket 的一行 JSON**、对 daemon `/healthz` 的只读探活；用 `dev` 命名空间给开发期工具留一个入口 | **不碰声卡**（crate 没有 ALSA 依赖，也不出声）；不做 DSP / 测量 / 求解，不复制 rt-host 与 daemon 的业务逻辑；不另造状态源——拿不到就报「不可用 + 原因」，**不补 0、不假成功** |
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

  khaen dev sound       原工具 khaen-sound          已接入口：子命令/参数与 khaen-sound 逐字一致（逐字转发；没有该二进制时 gate/inspect 走库兜底）
  khaen dev analyze     原工具 khaen-analyze        未迁移
  khaen dev cal-tools   原工具 khaen-cal-tools      未迁移
  khaen dev render      原工具 khaen-render         未迁移
  khaen dev measure     原工具 khaen-measure        未迁移
  khaen dev motu        原工具 khaen-motu           未迁移
  khaen dev rt-check    原工具 rt-check             未迁移
```

### 3.2 `khaen dev sound`：子命令与参数与旧 `khaen-sound` **逐字一致**

工作区 `AGENTS.md` 的出声四步按这些名字写死，所以**不许改名、不许加新参数**。实现是两条路，
对调用方行为一致：

1. **转发**（找得到 `khaen-sound`）：按「同目录 → `PATH`」查找，找到就把 argv **逐字**交给它，
   stdio 继承、退出码原样返回。因此输出、审计行、电平上限与旧工具完全相同。
2. **兜底**（发布件里没有 `khaen-sound`）：`gate` / `inspect` 用 `khaen_sound` 库的同一套判定
   （闸门常量、WAV 包络、审计行照写）；**要开播放设备的子命令一律报「未迁移」并返回 4**，
   不假装能播。

| 子命令 | 做什么 | 参数（与 `khaen-sound` 逐字一致） | 没有 `khaen-sound` 时 |
| --- | --- | --- | --- |
| `gate` | 问权限：现在能不能出声（不出声） | 无 | 库兜底，0=允许 / 3=拒绝 |
| `inspect <WAV>` | 看文件响多久、最长连续几秒（不播放、不过闸门） | `<WAV>` | 库兜底（同一套包络；**不打印 SPL 预测**——链路增益常数在旧 bin 里） |
| `status` | 看今日已用配额与时间窗 | 无 | 4（未迁移） |
| `log` | 读审计日志 | `[--since YYYY-MM-DD] [--last N]` | 4 |
| `play <WAV>` | 干跑 / 真出声 | `[--device DEV] [--dry-run]` | 4 |
| `measure` | 播放 + 录音（测量） | `--wav <WAV> --out <DIR> --tag <NAME> [--lead 2.5] [--tail 3.5] [--gain-db 0] [--dry-run] [--device DEV] [--mic DEV]` | 4 |
| `campaign` | 一次跑完整套方案：逐条 `measure` + 末尾 bench-compare | `[--wav-dir DIR] [--out DIR] [--schemes a,b,c] [--gain-db 0] [--pause 3] [--runsheet JSON]` | 4 |
| `music` | 立体声音乐 → MIMO 五路 → 22 声道播放文件（只写文件） | `--in <立体声WAV> [--plants DIR] [--support on/off] [--start 0] [--dur 60] [--peak-dbfs -52] [--lookahead 100] [--out <WAV>] [--match-band-rms <dB>]` | 4 |
| `decay` | 录音的带内余振衰减（只读文件） | `--raw <录音.raw> [--at <秒>] [--lo 50] [--hi 200] [--target-db 30] [--profile]` | 4 |
| `banddecay` | 逐频带、逐次 kick 的衰减时间 | `--raw <录音.raw> [--drop 20] [--ref <源WAV>] [--ref-start <秒>]` | 4 |
| `abkick` | 源文件触发的 A/B 拖尾对比 | `--src <源WAV> --off <off录音.raw> --on <on录音.raw> [--drop 20]` | 4 |
| `modelerr` | 模型误差：实测 vs 按 plant 预测（增益/相位/相干） | `--wav <22ch播放文件> --rec <umik.raw> --plants <DIR> [--rec-skip 1.0]` | 4 |
| `music-ab` | 音乐 A/B：渲染两版 → 放 + 录 → 逐带逐 kick 对比 | `--in <立体声WAV> [--plants DIR] [--out DIR] [--start 60] [--dur 60] [--peak-dbfs -52] [--drop 20] [--free-device]` | 4 |
| `lab` | 低频支援实验链路（设计/激励/被控对象/校验/版本登记，纯计算与落盘，不开音频设备） | 由 `khaen-sound-lab` 定义（CLI 只转发） | 4 |
| `help` / `-h` / `--help` | 打印 `dev sound` 用法 | 无 | CLI 自己打印，0 |

> 记一条旧工具的文案缺陷（不改旧行为，写在这里免得踩第二次）：`khaen-sound decay` 的用法行写的是
> `--band 50 200`，但代码实际解析的是 `--lo` / `--hi`（`crates/sound-tool/src/main.rs`）。
> `khaen dev sound` 只转发，因此以**代码**为准。

退出码与审计：`gate` 0=允许 / 3=拒绝；其余子命令沿用旧工具的退出码（2=用法、3=闸门拒绝、0=成功）。
所有尝试（允许或拒绝）都写审计日志（`KHAEN_SOUND_AUDIT`，默认 `/var/lib/khaen-sound/audit.jsonl`）。

```bash
khaen dev sound -h
khaen dev sound gate                                     # 0 才继续；3 = 现在不许出声
khaen dev sound inspect /var/lib/khaen/lab/play_x.wav    # 不出声，先看连续时长
khaen dev sound play /var/lib/khaen/lab/play_x.wav --dry-run
khaen dev sound measure --wav /var/lib/khaen/lab/play_x.wav --out /var/lib/khaen/lab/rec --tag baseline --dry-run
khaen dev sound status                                   # 今日配额（需要 khaen-sound 二进制）
```

出声四步照旧：`gate`（0 才继续）→ `play --dry-run` → 限时真出声（单次连续 ≤ 10 分钟）→
立刻恢复静音（`khaen volume mute`，或直接给控制 socket 发 `{"op":"mute","mute":true}`）。

### 3.3 其余 dev 工具（现在是占位：报「未迁移」+ 原可执行名，退出码 4）

| `khaen dev …` | 原可执行 | 是什么（crate 的 description） | 现状 |
| --- | --- | --- | --- |
| `analyze` | `khaen-analyze` | WAV 频谱 / 包络 / 频段电平对比（纯 Rust，确定性 JSON） | 未迁移（4） |
| `cal-tools` | `khaen-cal-tools`（crate；13 个 CLI：`khaen-single-point`、`khaen-closed-loop`、`khaen-closed-loop-run`、`khaen-plan-levels`、`khaen-band-levels`、`khaen-fir-plan`、`khaen-scene-plan`、`khaen-sweep`、`khaen-cal-step`、`khaen-cal-metrics`、`khaen-cal-plant`、`khaen-level-ramp`、`khaen-render-levels`） | 离线校准 CLI（单点 scene job、闭环判决、各级电平、扫频、plant 拟合…） | 组入口，未迁移（4） |
| `render` | `khaen-render` | 由 FIR 系数 + SPL 校准产物合成 MOTU 22 声道测量 WAV（唤醒前奏、逐路增益、峰值上限） | 未迁移（4） |
| `measure` | `khaen-measure` | 测量编排：多点/多麦计划、受闸门控制的 burst、流偏移、只读设备快照 | 未迁移（4） |
| `motu` | `khaen-motu`（crate `khaen-motu-cuemix`） | MOTU UltraLite-mk5 CueMix 5 控制：WS datastore、单键写 + 立即回读 | 未迁移（4） |
| `rt-check` | `rt-check` | 离线 RT 契约检查：ABI 布局、禁止调用、析构审计、RT 模块清单覆盖、依赖方向 | 未迁移（4） |

注意 `khaen measure`（产品命令，占位）与 `khaen dev measure`（开发期工具 `khaen-measure`）**同名不同物**：
前者是产品测量链路，后者是旧的测量编排工具。

关于 `rt-check`：它是**工作区**里的门禁工具，真正的用法是

```bash
cargo run -q -p khaen-rt-check -- abi-layout
cargo run -q -p khaen-rt-check -- forbid --root crates/host
cargo run -q -p khaen-rt-check -- drop-audit --root crates/host
cargo run -q -p khaen-rt-check -- coverage
cargo run -q -p khaen-rt-check -- deps
```

`rt-check` 自己的退出码是 **0=PASS / 1=检查失败 / 2=用法或 IO 错误 / 3=子命令尚未实现**
（`plan-hash`、`state-machine` 目前是 3）。`khaen dev rt-check` 只是把它登记进 dev 命名空间，
**还没有转发**——现在调用它得到的是 4（未迁移）。CI 的 `RT contract checks` 步骤直接跑 `cargo run`，
不经过 `khaen dev`。

### 3.4 还没收进 `khaen dev` 的 bin（诚实清单）

D-040 的目标是「现有测试/实验工具**全部**收进 `khaen dev <name>`」。当前实际只落了上表的 7 个名字，
下面这些 bin 仍然只在工作区里、没有对应的 `khaen dev` 入口：

| bin | 说明 |
| --- | --- |
| `admm-parity` / `td-parity` / `mimo-parity` / `budget-parity` | 各设计算法与参考实现的对照测试 |
| `xtask` | `cargo xtask` 的构建辅助（如 `ui`），不是运行期工具 |
| `khaen-bench` | 性能基线 bench（库目标，不是命令行工具） |
| `khaen-sound-lab` | 库；它的能力通过 `khaen dev sound lab` 暴露 |

另外：`khaen dev cal-tools` 用一个组名覆盖了 13 个 CLI，D-040 正文举例的 `khaen dev sweep`、
`khaen dev cal-step` 这种**逐个名字**的入口还不存在。这两条都属于「还没做完」，不是「已经做完」。

**核对结论：截至本文，测试工具没有全部收进 `khaen dev`——只有 `sound` 是半可用（§3.2），
其余 6 个是纯占位（4）。**

## 4. 隐藏子命令（D-041）：`khaen measure-worker` —— 已接好，等真实测量实现

D-041 定的是「同一个 `khaen` 二进制，多角色」：

1. **用户 / 网页入口**：`POST /api/projects/{id}/measure`（网页「开始校准」按钮）或
   `khaen measure --project <id>`，两者都只是**请求 daemon 编排**；
2. **daemon 编排**：停 rt-host（释放 ALSA）→ spawn
   `<bin>/khaen measure-worker measure --project <id> --output-dir <dir> --audible … --json` →
   等退出 → 启回 rt-host（`plan_watch` 重推方案）→ 校验产物 sha256 → 写 job 记录；
3. **worker 是隐藏子命令**：**不出现在 `khaen --help` 的产品命令表里**，也不在 `khaen dev`
   下（不面向用户手动调用）；它打开 ALSA、播预生成扫频、录回、写 WAV + 元数据 + sha256、
   按 JSONL 报进度、用退出码表达结果；
4. 两者只通过**命令行参数、输出文件、退出码、JSON 报告**通信，不共享内存、不额外开 socket。

**代码现状（2026-12-13）**：

- `khaen measure-worker <参数…>` **已存在**：`crates/cli/src/args.rs` 把 argv **原样**交给
  `khaen_measure::cli`（`crates/measure-tool/src/cli.rs`，与旧 `khaen-measure` 可执行同一份
  实现），因此参数、输出、退出码与 `khaen-measure` **逐字一致**；CLI 不重新解析测量参数，
  也不复制判定逻辑。`khaen --help` 里不列它（`crates/cli/src/help.rs` 的测试盯着这一点）。
- daemon 侧（`crates/daemon/src/calibration/measure_tool.rs`）默认程序已改成**同目录的
  `khaen`**（取不到时退回 PATH 里的 `khaen`）+ 子命令 `measure-worker`；实际拼出来的是
  `khaen measure-worker measure --project … --output-dir … --audible … --json`。
  `KHAEN_CAL_MEASURE_PROGRAM` **显式覆盖仍然有效**：此时按旧用法处理，**不加**子命令
  （兼容老部署、把工具装到别处、以及测试脚本）。程序找不到时的错误信息点名发布件的真实
  形状 `<bin>/khaen measure-worker`，不再让人去装已经不再分发的 `khaen-measure`。
  `KHAEN_CAL_MEASURE_TOOL=fake` 仍只给测试用，`KHAEN_CAL_MEASURE_RT_HOST_UNIT` 仍可覆盖
  停/启的 systemd 单元，调用前后由 daemon 停/启 rt-host。
- 发布件仍然是**恰好三个可执行**（§1、§7）：worker 是 `khaen` 的第二个角色，不是第 4 个
  二进制；`khaen-measure` 的 bin 仍只存在于工作区构建里。

**还没打通的一段（如实写，不许在文档里假装能测）：** daemon 调的是 `measure` 子命令，并要求
工具写 `capture/ch<ch>.wav` + `tool-receipt.json` 回执；而 `khaen-measure` 只有 `plan` /
`gate` / `snapshot` / `run`，没有 `measure` 子命令、也不写回执；它的真测量出口还要 spawn
`khaen-sound`（也不在发布件里）。所以**发布件设备上「开始校准」目前仍会失败**
（`E_MEASURE_TOOL`），只是失败位置从「找不到程序」变成「worker 收到未知子命令（退出码 2）」。
要让设备真的能测，还需要裁决两件事：① worker 的参数契约与产物契约（回执 + 逐通道 WAV；
D-041 正文写的是 `--config/--out/--points`，与 daemon 现在这套 `--project/--output-dir` 不是
同一形状）；② 直接 ALSA 的播放 + 采集实现（按 D-039 不得经过 `khaen-sound`）。这不是配置
问题，也不是接线问题。

实现之后要守的约定：不列进 `khaen --help`、只由 daemon 编排调用、独占 ALSA、退出码表达结果。

## 5. 退出码

`khaen`：

| 退出码 | 含义 |
| --- | --- |
| 0 | 成功 |
| 1 | 运行失败（连不上控制通道、契约不符、自检有失败项） |
| 2 | 用法错误（未知子命令、参数不认识、`volume set` 越界、`dev sound` 裸调用） |
| 3 | 出声闸门拒绝（`khaen dev sound gate`，与 `khaen-sound gate` 一致） |
| 4 | 未实现（产品占位命令、未迁移的 dev 工具、没有 `khaen-sound` 时的 `dev sound` 播放类子命令） |

转发路径下 `dev sound` 的退出码来自旧工具（0/2/3 …），CLI 原样返回，不改写。

隐藏子命令 `khaen measure-worker` 同样**不改写**退出码：原样返回 `khaen-measure` 的取值
（0 全部通过 / 1 有失败组 / 2 用法或配置错误 / 3 被闸门拒绝 / 4 运行错误）。daemon 只按
0 / 非 0 判成败，非 0 时把 worker 的 stderr 作为失败原因写进 job error（不伪造测量数据）。

`rt-check`（工作区工具，不是 `khaen` 的子命令）：0=PASS / 1=检查失败 / 2=用法或 IO 错误 / 3=尚未实现。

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

## 7. 机器检查（断言）：谁保证 §1 与 §3.2 不靠自觉

| 位置 | 检查 | 触发方式 |
| --- | --- | --- |
| `deploy/build-release.sh` | 断言 1：三个可执行都构建出来；断言 2：release 目录里没有混进别的 `khaen*` / `rt-check` / `khaen-lab*` 可执行 | 构建配方变了就红（exit 1） |
| `deploy/install.sh` | manifest / BUILD / 版本一致性；`bin/` 的**名字集合恰好三个**（多一个、少一个都 exit 1） | 发布件里混进研发工具或缺件 |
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

- `khaen dev` 下除 `sound` 外的 6 个工具仍是占位（4）；`sound` 里的播放/测量类子命令在没有
  `khaen-sound` 二进制时也是 4（只有 `gate` / `inspect` 有库兜底）。
- `khaen measure-worker` 已接好（隐藏子命令，argv 原样交给 `khaen-measure` 的库入口）；但它的
  **真实测量契约**（`measure` 子命令 + `tool-receipt.json`）与直接 ALSA 的播放/采集实现都还没
  落地，所以发布件设备上的测量 job 仍会失败（`E_MEASURE_TOOL`，§4）。`khaen measure` 仍是占位。
- D-040 正文里点名的 `info` 子命令没有单独实现：同类信息现在由 `khaen status` / `khaen doctor` 提供；
  是否需要 `info` 这个名字另行决定。
- 产品命令 `project` / `measure` / `solve` / `apply` 仍是占位（4）。
- **NOT_RUN**：设备（N150 / 泰山派）上的 `khaen status` / `doctor` / `volume` / `dev sound gate`
  实测没在本机跑（Windows 开发机没有 Unix socket、没有 ALSA）；设备侧的机器检查靠
  `deploy/verify-deploy.sh`（它的 `--self-test` 不连设备也能验证解析逻辑）。
