# crate 总览与接线状态

> 建立：2026-12-27。本文只回答跨 crate 的全局问题：**工作区有哪些 crate、各自被谁用、哪些没有任何可执行文件引用**。
> 每个 crate 的「是什么、边界、怎么调用、怎么测试」写在它自己的 `README.md` 与 `src/lib.rs`（或 `main.rs`）头注释里，本文不复制细节。
>
> 口径（与 `tools/check_crates_docs.py` 一致）：以 main 已提交的 workspace 成员与 `cargo metadata --no-deps` 的 **normal 依赖**为准；
> `dev-dependencies`、`examples`、测试**不算**接线。「可达」也只说明接线，不说明每个模块都在用——模块级废弃见 [OBSOLETE.md](OBSOLETE.md)。
>
> 核对：`python3 tools/check_crates_docs.py`（CI 步骤 `Crate docs wiring check`）。crate 增删或接线变化时脚本会红，按提示改本表即可。

## 1. 一页结论

- 发布件里只有三个可执行：`khaen`（`crates/cli`）、`khaen-daemon`（`crates/daemon`）、`khaen-rt-host`（`crates/rt-host`）。命令与边界见 [CLI.md](CLI.md) §1。
- 30 个 workspace 成员（`crates/` 下 29 个 + `xtask`）分四类：

| 类别 | 数量 |
| --- | ---: |
| 产品运行时链 | 13 |
| 开发期工具 | 8 |
| 独立工作区工具 | 2 |
| 离线研究库 | 7 |

- **「离线研究库」7 行是没有任何可执行文件（bin）引用的 crate**：它们没有接入 `khaen` / `khaen-daemon` / `khaen-rt-host` 的任何链路，改它们不会改变出声或产品行为；`cargo test --workspace` 会编到它们，但这不代表接线。其中 `td-design` / `admm-design` / `budget` / `mimo-controller` 只在这个小圈子内部互相依赖（`mimo-controller`、`metrics`）与自测；`dualrate-cal` / `room-sim` 在 main 已提交的依赖图上没有被任何其它 crate 依赖，只有库 API、示例与测试。
- 它们不是「废弃模块」：没有 OBSOLETE 标注，也没有 `#[deprecated]`；是离线算法/原型库。确认某个 crate 的接线请回到 §2 总表或直接跑核对脚本。

## 2. 总表（30 个成员）

「怎么用」只写入口（命令 / bin / 被谁调用）；详细参数、数学口径与边界看最后一列的 README 与源码文档。

| 类别 | 目录 | 包名 | 角色 | 入口 / 怎么用 | 文档 |
| --- | --- | --- | --- | --- | --- |
| 产品运行时链 | `crates/cli` | `khaen-cli` | 统一入口 `khaen`：薄客户端 + 运维命令（status / doctor / volume）+ `dev` 命名空间；不碰声卡、不做 DSP | 发布件 `khaen`；命令表见 [CLI.md](CLI.md) | [README](../crates/cli/README.md) · [CLI.md](CLI.md) |
| 产品运行时链 | `crates/daemon` | `khaen-daemon` | 控制面：REST API + 内嵌 WebUI、校准/求解/应用 job 编排、状态持久化；经控制 socket 与 rt-host 通信 | 发布件 `khaen-daemon`（service 见 [DEPLOY.md](DEPLOY.md)） | [README](../crates/daemon/README.md) · [API.md](API.md) · [CONTRACTS.md](CONTRACTS.md) |
| 产品运行时链 | `crates/rt-host` | `khaen-rt-host` | 实时数据面：AES67 RTP 输入 → 方案图 → ALSA `S24_3LE` 播放；独占声卡；控制 socket 一行一个 JSON op | 发布件 `khaen-rt-host` | [README](../crates/rt-host/README.md) · [CONTRACTS.md](CONTRACTS.md) |
| 产品运行时链 | `crates/host` | `khaen-host` | 块引擎：单设备 owner、SPSC 传输、块边界提交；含 AES67 输入适配 | 库；被 daemon / rt-host 依赖 | [README](../crates/host/README.md) · [DESIGN.md](DESIGN.md) |
| 产品运行时链 | `crates/core` | `khaen-core` | 方案容器格式、实时类型与卷积/分频内核；内核层保持零第三方依赖 | 库；被上层库与工具依赖 | [README](../crates/core/README.md) · [CONTRACTS.md](CONTRACTS.md) |
| 产品运行时链 | `crates/aoip-aes67` | `khaen-aoip-aes67` | AES67 协议栈：SDP 读写、RTP/L24、抖动缓冲、媒体时钟、SAP、RTSP、HTTP-SDP、mDNS | 库；被 host / daemon / rt-host 依赖；examples `aes67_loopback` / `sap_scan` | [README](../crates/aoip-aes67/README.md) · [OBSOLETE.md](OBSOLETE.md) |
| 产品运行时链 | `crates/asrc` | `khaen-asrc` | AES67 输入 ASRC：rubato 异步重采样 + 抖动环漂移控制；环境变量 `KHAEN_ASRC`（默认 off） | 库；被 host 依赖 | [README](../crates/asrc/README.md) |
| 产品运行时链 | `crates/calibration` | `khaen-calibration` | 校准数学：去卷积、扫频时间轴、IR/RT60、PEQ/相位拟合、方案编译；另带工作区 bin `khaen-cal-job` | 库；被 daemon / rt-host 与离线工具依赖；daemon 校准 job 见 [API.md](API.md) §7 | [README](../crates/calibration/README.md) · [API.md](API.md) |
| 产品运行时链 | `crates/designer` | `khaen-designer` | FIR 滤波器工具箱：线性/最小相位、brickwall、apodizing、crossover、corrected、mixed_phase；部分旧模块已废弃 | 库；被 calibration / modal-design / cal-tools / daemon 依赖；examples `mixed_phase_design` 等 | [README](../crates/designer/README.md) · [OBSOLETE.md](OBSOLETE.md) |
| 产品运行时链 | `crates/mimo-design` | `khaen-mimo-design` | 离线低频 MIMO FIR 设计：求解器、测量质量门、authority 权重、安全限幅 | 库；被 calibration / cal-tools 依赖 | [README](../crates/mimo-design/README.md) |
| 产品运行时链 | `crates/modal-design` | `khaen-modal-design` | 模态 MIMO 设计：ingest、时基、目标、求解、验证 | 库；被 calibration / cal-tools 依赖 | [README](../crates/modal-design/README.md) |
| 产品运行时链 | `crates/plan-builder` | `khaen-plan-builder` | 由设计与校准输出组装方案 ABI v3/v4 文件 | 库；被 calibration / daemon 依赖；example `mixed_phase_plan` | [README](../crates/plan-builder/README.md) · [CONTRACTS.md](CONTRACTS.md) |
| 产品运行时链 | `crates/motu-cuemix` | `khaen-motu-cuemix` | MOTU UltraLite-mk5 CueMix 5 控制客户端：WS datastore、单键写 + 立即回读 | 被 daemon 用于设备控制；bin `khaen-motu` 与 `khaen dev motu` 等价 | [README](../crates/motu-cuemix/README.md) |
| 开发期工具 | `crates/analyze` | `khaen-analyze` | WAV 频谱 / 包络 / 频段电平对比；纯 Rust、确定性 JSON、只读 WAV | `khaen dev analyze`（spectrum / envelope / compare / band-snr）；bin `khaen-analyze` | [README](../crates/analyze/README.md) · [ANALYSIS.md](ANALYSIS.md) |
| 开发期工具 | `crates/cal-tools` | `khaen-cal-tools` | 离线校准 CLI 集合（13 个旧 CLI：single-point / closed-loop / sweep / cal-step 等） | `khaen dev cal-tools <工具>` | [README](../crates/cal-tools/README.md) · [CLI.md](CLI.md) §3.3 |
| 开发期工具 | `crates/measure-tool` | `khaen-measure` | 测量编排：多点/多麦计划、受闸门控制的 burst、流偏移、只读设备快照 | `khaen dev measure`（包名 khaen-measure，目录 measure-tool） | [README](../crates/measure-tool/README.md) |
| 开发期工具 | `crates/render` | `khaen-render` | R&D 回放渲染：FIR 系数 + SPL 校准产物 → MOTU 22 声道测量 WAV | `khaen dev render` | [README](../crates/render/README.md) |
| 开发期工具 | `crates/rt-check` | `khaen-rt-check` | 离线 RT 契约检查：ABI 布局、forbid、drop-audit、coverage、deps | CI `RT contract checks` 直接 `cargo run -q -p khaen-rt-check -- <子命令>`；或 `khaen dev rt-check` | [README](../crates/rt-check/README.md) · [OBSOLETE.md](OBSOLETE.md) §4 |
| 开发期工具 | `crates/sound-tool` | `khaen-sound` | R&D 测量/出声工具：唯一获准的出声路径（时间窗、配额、审计） | `khaen dev sound`（17 个子命令） | [README](../crates/sound-tool/README.md) · [CLI.md](CLI.md) §3.2 |
| 开发期工具 | `crates/sound-lab` | `khaen-sound-lab` | 低频支援实验链路（lab）：设计 / 激励 / 被控对象 / 校验 / 版本登记；纯计算，不打开音频设备 | 库；被 sound-tool 依赖；`khaen dev sound lab`；examples `lane_id` 等 | [README](../crates/sound-lab/README.md) |
| 开发期工具 | `crates/mimo-joint` | `khaen-mimo-joint` | 联合求解 + 每路预算约束的低频支援设计器（5 源 × 5 喇叭矩阵） | 库；被 sound-lab 依赖；examples `alloc_compare` / `bottleneck` / `robustness` | [README](../crates/mimo-joint/README.md) |
| 独立工作区工具 | `crates/khaen-bench` | `khaen-bench` | 性能基线：3 kHz matrix 域与标量直接 crossover FIR 的每 128 帧成本；host graph SIMD 派发对照 | 独立 bin `khaen-bench [选项]`；未收进 `khaen dev` | [README](../crates/khaen-bench/README.md) |
| 独立工作区工具 | `xtask` | `xtask` | 构建辅助：把「先 pnpm build 再 cargo build」固化成两条命令，另含版本核对 | `cargo xtask ui / ui-check / versions / check / build` | [README](../xtask/README.md) |
| 离线研究库 | `crates/td-design` | `khaen-td-design` | 时域参数化 MIMO 低频控制器设计：控制器直接参数化为 (l, L) 抽头；Python 原型的 Rust 重写 | **无任何 bin 引用**；库 + example `td-parity`；`cargo test -p khaen-td-design --offline` | [README](../crates/td-design/README.md) · `src/lib.rs` 头注释 |
| 离线研究库 | `crates/admm-design` | `khaen-admm-design` | 带时域支撑约束的 MIMO 低频 FIR 设计（ADMM 分裂）；依赖 mimo-controller / metrics | **无任何 bin 引用**；库 + example `admm-parity` | [README](../crates/admm-design/README.md) |
| 离线研究库 | `crates/budget` | `khaen-budget` | 增益预算受限的低频校正：平滑目标曲线、最小/线性相位实现、晚能量与平坦度评估；依赖 metrics | **无任何 bin 引用**；库 + example `budget-parity` | [README](../crates/budget/README.md) |
| 离线研究库 | `crates/mimo-controller` | `khaen-mimo-controller` | 逐 bin 闭式 MIMO 设计器 `design()`，td-design / admm-design 的参考对照；依赖 metrics | **无任何 bin 引用**；库 + example `mimo-parity` | [README](../crates/mimo-controller/README.md) |
| 离线研究库 | `crates/metrics` | `khaen-metrics` | 离线评估指标库：band / EDC / envelope / FFT / peakdip / preringing / spread / tail | **无任何 bin 引用**；只被 td-design / admm-design / budget / mimo-controller 依赖 | [README](../crates/metrics/README.md) |
| 离线研究库 | `crates/dualrate-cal` | `khaen-dualrate-cal` | 4.1.2 双采样率联合校准（LF 7×7 @ 3 kHz；HF 6 卫星 @ 48 kHz；Sub 只走 LF）；离线设计与 ABI v3 导出 | **无任何 bin 引用**；库 + 12 个 examples；`cargo test -p khaen-dualrate-cal --offline` | [README](../crates/dualrate-cal/README.md) |
| 离线研究库 | `crates/room-sim` | `khaen-room-sim` | 鞋盒房间 image-source 仿真（离线夹具） | **无任何 bin 引用**；库；`cargo test -p khaen-room-sim --offline` | [README](../crates/room-sim/README.md) · [API](../crates/room-sim/API.md) |

## 3. 怎么核对与维护

- 本地核对：`python3 tools/check_crates_docs.py`。它用 `cargo metadata --no-deps` 重新计算可达性，比对本表的 30 行与 §1 的四个计数，并检查本文件 / README / DESIGN / OBSOLETE / CLI / 各 crate README 的相对链接目标是否存在。
- 单点确认某个包是否被任何 bin 用到：`cargo tree -i <包名> --edges normal --offline`；输出只有它自己那一行 = 没有 normal 依赖方。
- **新增 / 删除 workspace crate、增加 bin、改 normal 依赖** 时：只改代码不改本表，CI 的 `Crate docs wiring check` 会红；按错误提示更新 §1 计数与 §2 对应行即可。
- **不要在本表写详细的用法/参数/数学**：那些归 crate 自己的 `README.md` 与源码 `//!`；这里只放入口与状态，避免两处同时过期。
- 维护边界：只统计 main 已提交的成员（脚本按 `git ls-files` 过滤）；别人工作树里未提交的新 crate 不要求先写进本表，合入后再补。