# khaen-measure —— 测量编排层（Python `run_p5.py` 的 Rust 移植）

> 状态：**已在开发机（Windows）编译、clippy 干净、83 个库测试 + 5 个集成测试全绿**；**未在真机验证**（见文末 NOT_RUN）。

## 1. 这是什么 / 为什么要有它

`run_p5.py`（设备端 `/var/tmp/meas_next/run_p5.py`，1201 行）是「三麦 x 5 个听音位 x 若干 setup」
的低频传递函数测量编排脚本。它的**数学**已经全部搬进 Rust（`khaen-calibration`：反卷积、
S24_3LE 读写、扫频相位、SNR/门限数值口径、plant 反解）。缺的只有**编排层**，也就是本 crate：

| 原 Python 段 | 本 crate 位置 |
| --- | --- |
| `tetra_offsets` / `SPEAKERS_DEFAULT` / `MICS` / `STREAMS` / `SETUPS_DEFAULT` / `build_plan` / `print_plan`（80-130、503-571） | `src/plan.rs` |
| `analyze_group` / `gate_group`（309-341） | `src/gates.rs` |
| `DeviceState`（352-497） | `src/device.rs`（**只读版**，见下） |
| `run_measure`（577-832） | `src/run.rs` |
| `estimate_stream_offsets`（835-865） | `src/offsets.rs` |
| `sweep_signal` / WAV 与 raw 落盘（162-209） | `src/sweep.rs` |
| `dryrun_synth`（934-1091） | `src/synth.rs` |
| `Recorder` 的播放+采集（224-303） | `src/emit.rs` |

### 为什么不是「直接调脚本」

- 脚本层的守卫靠自觉。2026-12-09 13:32 那次「以为不出声其实把 39 s 文件推给了功放」，
  根因就是设备上跑的是旧脚本、没有入口守卫，而调用方用字符串替换去「禁用入口」没命中。
  出声闸门因此被做进了 `khaen-sound` 二进制。本 crate 的每一条发声路径都经过它。
- 脚本没有可测的纯逻辑边界：几何错、计划展开错、门限边界错，只能靠真测发现（每次要发声、
  要等工作日时段）。本 crate 把这些做成纯函数，开发机可全测。

### 否决掉的备选方案

| 方案 | 为什么不选 |
| --- | --- |
| 保留 Python，Rust 只做数学 | 设备上 numpy 与交叉编译链不可兼得；脚本层守卫已被证明靠不住 |
| 把编排也塞进 `khaen-calibration` | calibration 是纯离线数学，「不碰设备」是它的承诺；编排要起进程、看时间窗 |
| 自己再写一套反卷积/门限 | 两份判定 = 两个真相源，正是事故的形状 |

## 2. 硬约束（本 crate 遵守的边界）

1. **只新增 `crates/measure-tool/`**：不改 `crates/calibration`、`crates/sound-tool`、根
   `Cargo.toml`、根 `lib.rs`。
2. **零外部依赖**：只用 std + `khaen-calibration` / `khaen-sound` 的 path 依赖，
   便于交叉编译到 N150（与 `sound-tool` 同一策略）。
3. **发声必须走闸门**：只用 `khaen-sound` 的二进制出口（`measure` 或 `play`），
   **绝不自己起 aplay**。闸门常量（`WINDOWS` / `MAX_CONTINUOUS_S` / `DAILY_BUDGET_S`）
   只在 `khaen_sound::gate` 里有一份，本 crate 不复制、不放宽。
4. **CueMix 只读，永不写设备**：见 §3。
5. **纯逻辑与 IO 解耦**：计划/门限/偏移/JSON 全部无 IO，开发机可测。

## 3. CueMix 与设备状态：只读，没有「恢复」

工作区规则（仓库外的工作区级 `AGENTS.md` §5.1，用户 2026-11-25 立）：
- 未经用户明确授权不得写设备状态（CueMix 静音/推子/采样率/路由、ALSA 音量、任何
  `kCUEMIX` 类属性）；
- **禁止批量写 CueMix**：当日实测，批量写数百个属性之后 MOTU 的 USB-CDC 控制网口会失联，
  只能重新插拔或重绑 `cdc_ether`；
- 只读诊断（快照、状态查询）允许。

所以 Python 版里的 `--allow-writes` / `--unmute-before-run` / `restore_and_report` 的**写回路径
全部删除**。本 crate：

- 测量前后各拍一次**只读**快照（`amixer -c N contents` + `cuemix_client.py --read --save`）；
- 比对时把「随流变化」的属性（`VOLATILE_KEYS`）单独列出、不算成「被改过」；
- 只报告差异，**不写回**。「自动恢复」就是自动写入，所以不做；
- 开发机没有 `amixer` / `cuemix_client.py` 时优雅降级为「不可用 + 原因」，不 panic。

有测试盯着这件事：`device::tests::readonly_command_never_contains_write_flags`
断言只读命令行里没有 `--set` / `--yes`。

## 4. 用法

`<`bash
# 只看计划（不碰设备、不发声、不写文件）
khaen-measure plan

# 只看闸门判定（退出码 0 允许 / 3 拒绝）；不发声
khaen-measure gate

# 只读设备状态快照
khaen-measure snapshot --out /var/tmp/khaen-measure

# 合成 dry-run：造假采集，走完整分析链，不发声（开发机可跑）
khaen-measure run --outdir /var/tmp/synth --dry-run synth --channels 0,2 --sweep-T 0.3 --nfft 131072 --f-max 500 --no-keep-raw

# 真测（必须显式 --execute；出声经 khaen-sound）
khaen-measure run --outdir /var/tmp/p5_run --execute
khaen-measure run --outdir /var/tmp/p5_run --execute --emitter play   # MOTU 大缓冲
`<`


### 库入口：`khaen measure-worker` 与旧 bin 共用同一份实现

命令行实现住在库的 `src/cli.rs`（`khaen_measure::cli::run` / `exit_code`），`src/main.rs` 只是
薄壳。发布件里的 `khaen`（D-040：只出三个可执行）用**隐藏子命令**
`khaen measure-worker <参数…>` 调用同一个入口（D-041），因此两条路线的参数、输出与退出码
不会漂移；本 crate 的 bin 仍然只在工作区构建、不进发布件。改了本文件或 `cli.rs` 的参数口径，
等于同时改 `khaen measure-worker`——`tests/cli_entry.rs` 盯着薄壳的退出码与用法文本。

常用参数：`--config FILE`（JSON 覆盖 speakers/positions/setups/mics/streams/lis）、
`--channels 0,1,2`、`--names L,R,SUB`、`--mics UMIK-1`、`--lis 2.5,3.0,1.2`、
`--sweep-T` / `--lead` / `--tail` / `--min-gap` / `--f-max` / `--nfft`、`--peak-min` / `--snr-min`、`--no-keep-raw`。

### 两个出口，都过闸门

| `--emitter` | 播放 | 采集 | 用它的理由 |
| --- | --- | --- | --- |
| `measure`（默认） | `khaen-sound measure`（闸门+审计） | 同一进程内的 arecord（2ch UMIK + 20ch MOTU） | 一步到位，最少活动部件 |
| `play` | `khaen-sound play`（闸门+审计） | 本 crate 起 arecord，带 `--period-size=1024 --buffer-size=16384` | `measure` 的 arecord 参数固定，MOTU 20ch 在默认小缓冲下可能整段录成全零（REPORT 2026-12-04 §2.4） |

两个出口都**不自己起 aplay**；`arecord` 只是录制，不产生可听声。

## 5. 产物

| 文件 | 内容 |
| --- | --- |
| `run_log.txt` | 全程日志（每行带相对启动的秒数） |
| `H_measured.bin` | `pos x speaker x bin` 的复数，逐元素小端 `(f32 re, f32 im)` |
| `H_measured.meta.json` | schema、fs/nfft/n_bins/f_step、扫频与门限参数、位置/喇叭/麦/摆位、valid/h_count/snr_db/cap_peak/peak_idx/peak_ir、流偏移 |
| `groups.json` | 全部组的 status/reasons/指标 |
| `failures.json` | 只含失败组（与 Python 的命名一致） |
| `captures/` | 原始采集（`--no-keep-raw` 时不保留） |

### 与 Python 产物的差别（有意为之）

- **不写 `.npz`**：npz 是 zip 容器，为零依赖不复刻；改用 `.bin` + `.meta.json`，形状/频率轴
  （`f_step_hz`，第 k 个 bin = k · f_step）/名称/门限都给全了。需要 npz 的下游要么读这两个
  文件，要么由 lead 决定是否补一个导出层。
- **不保存 `H_perm`**（逐麦复数谱）：Python 只拿它调试；默认 f_max=1000 Hz 时也有 ~30 MB。
  逐麦指标（snr/cap_peak/peak_idx/peak_ir/valid）都保留了。

## 6. 对 Python 的偏离清单（全部是「更严」或「换实现」，没有放宽）

1. `--names` 同时查重名（Python 只查数量）；setup 引用不存在的麦/位置直接报错。
2. 未知 `--config` 字段报错，而不是静默忽略（静默忽略会让人以为覆盖生效了）。
3. 闸门**前置**检查整轮预算：开跑前就把「今日已用 + 整轮累计可听」与 `DAILY_BUDGET_S` 比一遍
   （Python 逐次调用，跑一半被拒会留下半轮数据）。强制点仍在 `khaen-sound` 二进制。
4. 变换长度装不下峰位窗时直接拒绝启动（Python 默认 2^19 足够大，所以从未暴露；
   本 crate 允许改 `--nfft`，就必须守住这条）。
5. 声明的失败原因分得更细：`burst_failed` / `empty_capture` 与四条门限分开，便于定位。
6. 门限判定符号与 Python 逐字一致：**等号通过**（Python 用 `` / `>`），有测试盯着。

## 7. 验证状态

**已验证（开发机 Windows，2026-12-10）**

- `cargo build --offline`、`cargo test --offline`、`cargo clippy --all-targets -- -D warnings` 全绿；
- 80 个测试（77 单测 + 3 集成），覆盖：四面体几何（6 条棱、质心、外接球半径、缩放）、
  计划展开计数（42 组）与覆盖、wall 估算、门限边界（等号/削波阈值/峰位窗）、噪声窗夹取、
  S24_3LE 编解码与 WAV 被 `khaen_sound::wav` 解析、扫频相位对照公式、fade 窗与
  `linspace` 逐点相等、中位数/MAD/int 截断、流偏移（受控数据精确恢复 -173）、
  CueMix 只读命令/降级/比对、arecord/play/measure 命令行、measure 输出解析、
  闸门时间窗（含 13:32 那次形状）、日配额与连续时长上限、合成链端到端
  （H 回收相对误差中位 < 5e-2、峰位 +-2 样本、产物尺寸）。
- 开发机上跑通 `plan` / `gate` / `snapshot` / `run --dry-run synth`（12/12 组过门禁），
  以及「不给 `--execute` 就不发声」（退出码 2）。

**NOT_RUN（必须真机 / Linux 才能验，本次未做）**

1. **真发声与真采集**：`khaen-sound measure` / `play` 的实际播放、arecord 采样、闸门在设备
   上的拒绝行为与审计日志落盘；**任何真实测量数据都没有产生**。
2. **MOTU 20ch 采集是否出数**：`play` 出口的大缓冲参数只是按 REPORT 的记录写死，
   在 N150 上仍可能全零（本次移植最大的未验证假设）。
3. **CueMix 客户端真读**：`/usr/local/lib/khaen/cuemix_client.py` 在设备上的 `--read --save`
   输出格式与 `VOLATILE_KEYS` 是否仍然准确（本机只验证了「找不到就降级」）。
4. **ALSA amixer 快照**：`amixer -c 0/1 contents` 在 MOTU 上的实际输出与稳定性（MOTU 只有只读
   `Clock Source Validity` 一项，Python 注释如此）。
5. **`arecord` / `aplay` 的时序**：`play` 出口把「等 lead 再播」做成固定 sleep
   （与 Python 相同的做法），真实设备上的启动抖动、超时回收、残留进程清理都未实测。
6. **交叉编译到 N150**：未跑 `x86_64-unknown-linux-musl` 目标构建。
7. **npz 下游兼容**：产物格式变了（见 §5），下游 `sim_mimo.py` 等是否需要适配未验证。

## 8. workspace 集成说明（临时状态）

本 crate **尚未注册进根 `Cargo.toml` 的 `workspace.members`**（按任务约束，worker 不自己改根
清单）。为了能独立构建/测试，`Cargo.toml` 里带了一个空的 `[workspace]` 表。

集成时（由 lead 做）：

1. 删掉 `crates/measure-tool/Cargo.toml` 末尾的 `[workspace]` 表；
2. 把 `"crates/measure-tool"` 加进根 `Cargo.toml` 的 `members`；
3. 之后在仓库根 `cargo build -p khaen-measure --offline` / `cargo test -p khaen-measure --offline`
   即生效。