# 废弃实现总表（OBSOLETE）

> 建立：2026-12-12。**这些代码不删，只标注**——用户 2026-12-12 的决定：
> 让后来的人一眼看出「这是旧路径，别再往里写」，同时保留作参考实现。
> 本文是唯一入口：动任何一行之前先看该行「删除条件」。行数 = 文件行数（LF 计数，含注释与空行，
> 取 0.2.12 标注前）。
>
> **范围**：本文只收录**模块 / 文件级**的废弃（有 OBSOLETE 模块头或 `#[deprecated]`）。
> **crate 级接线状态**（哪些 crate 没有任何可执行文件引用、哪些是离线研究库）不在本文，见 [CRATES.md](CRATES.md)；
> 离线研究库是仍可运行的算法/原型库，不是废弃代码，不标 OBSOLETE。

## 0. 标注方式（三处，缺一不可）

1. **模块文档头**：仍被标的文件（`corrected` 除外：2026-12-16 已解除废弃，见 §8）第一行起就是
   `⚠️ **OBSOLETE — 不要在这里继续开发**（since 0.2.12）` + 「现状 / 证据 / 处置（删除条件）」三段。
2. **Rust 属性**：
   - `khaen-aoip-aes67`、`khaen-designer`：在 `src/lib.rs` 的 `pub mod <name>;` 上加
     `#[deprecated(since = "0.2.12", note = "…")]`；`deprecated` 会向下覆盖该模块内所有公共项。
     截至 2026-12-16：`khaen-designer` 仍有 7 个模块带该属性；`corrected` 已解除废弃（§8），不再带。
   - ~~`khaen-rt-check`：整个 crate 未接线，用 **crate 级** `#![deprecated(…)]`~~ ——
     **2026-12-12 已接入 CI，crate 级废弃标记已删除**；现状见 §4，规则见
     `crates/rt-check/rt-modules.txt`。
3. **crate 级静默**：`khaen-aoip-aes67` / `khaen-designer` 的 `lib.rs` 顶部有 `#![allow(deprecated)]`。
   原因：本 crate 内部仍有交叉引用（见 §3），不加会让门禁 `-D warnings` 直接红。
   **外部消费者不会被静默**——0.2.12 实测（拿 clippy 产出的 rlib 直接编译探针）：

   ```text
   warning: use of deprecated constant `khaen_aoip_aes67::rtp::RTP_VERSION`: 旧 RTP/L24 解析…
   warning: use of deprecated constant `khaen_designer::linear::MAGNITUDE_FLOOR`: 设计期工具…
   ```

   `khaen-designer` 的 integration test `tests/public_registration.rs` 也加了
   `#![allow(deprecated)]`（它就是这些冻结回归自己的入口，不是新路径）。

   （2026-12-16：`corrected` 解除废弃后，调用它不再产生 deprecation warning；`#![allow(deprecated)]`
   仍为其余 7 个仍被标模块与 `crossover` → `linear` 的 crate 内引用保留，见 §8。）

## 1. 总表

| 路径 | 行数 | 为什么废弃 | 谁取代了它 / 为什么没人用 | 删除条件 | 标注日期 |
| --- | ---: | --- | --- | --- | --- |
| `crates/aoip-aes67/src/rtp.rs` | 379 | 数据面旧实现：RTP 头解析 + L24 打包/解包 | `crates/host/src/aes67_input.rs` 已自带等价解析（RT、零分配）；全仓 `khaen_aoip_aes67::rtp` 外部 0 命中 | host 不再需要逐行对照（或对照写进 host 测试），且本 crate 的 loopback / zero_alloc / adaptive_controller 测试不再回归 | 2026-12-12 |
| `crates/aoip-aes67/src/jitter.rs` | 1741 | 数据面旧实现：预分配环形抖动缓冲 + 原子游标 SPSC | host 侧抖动/环形逻辑已在 `aes67_input.rs` 内实现（RT、零分配）；外部 0 命中 | crate 内 capture / receiver / sender / latency 不再引用其类型与探针，且 host 不再拿它做数值对照 | 2026-12-12 |
| `crates/aoip-aes67/src/receiver.rs` | 1209 | 数据面旧实现：UDP socket + IO 线程 + 抖动缓冲整条接收链路 | `crates/host/src/aes67_input.rs`（RT、零分配）；外部 0 命中（host/rt-host/daemon 都不用） | 先把 `ReceiverConfig` / `ReceiverError` 从本模块解耦（`http_sdp.rs:33`、`rtsp.rs:44` 仍在用），再与 jitter/sender 一并退役 | 2026-12-12 |
| `crates/aoip-aes67/src/sender.rs` | 351 | 只服务旧接收链路 loopback 测试的发送端（模块自述「生产发送端/CLI 不在本 crate 内」） | 生产发送端从来不在本 crate；外部 0 命中，仅 tests/loopback、examples/aes67_loopback、receiver 单测使用 | receiver 与 loopback 测试退役，且不再需要本机 loopback 载荷源 | 2026-12-12 |
| `crates/aoip-aes67/src/clock.rs` | 270 | 媒体时钟旧抽象（`MediaClock`/`UsrvClock`/`MockClock`；`PtpPhcClock` 一直 NOT_WIRED） | RT/capture 路径已不再从这里取时钟；外部 0 命中 | jitter / receiver / capture 退役；板端 PTP 接线走 host 侧，不再回填本模块 | 2026-12-12 |
| `crates/designer/src/linear.rs` | 1779 | 设计期工具：linear 家族设计，家族本身零生产调用方 | 家族设计无调用方；crate 外唯一引用是本 crate 的冻结数值测试（如 `tests/linear_contract/`，经 `tests/public_registration.rs` 注册） | 先把 crossover 仍在用的 5 个测量项（见 §3）抽成独立模块，再让 linear 家族与冻结数值测试一起退役 | 2026-12-12 |
| `crates/designer/src/min_fast.rs` | 1917 | 设计期工具，零生产调用方 | 无替代者，也从未接入运行期；只有本文件尾 `#[cfg(test)] include!` 的自注册测试 | 确认设计器家族不再需要 min_fast 参考实现（host/calibration/daemon 从未使用） | 2026-12-12 |
| `crates/designer/src/min_slow.rs` | 2059 | 设计期工具，零生产调用方 | 同上 | 同上 | 2026-12-12 |
| `crates/designer/src/apodizing.rs` | 2088 | 设计期工具，零生产调用方 | 同上 | 同上 | 2026-12-12 |
| `crates/designer/src/brickwall.rs` | 1733 | 设计期工具，零生产调用方 | 同上 | 同上 | 2026-12-12 |
| `crates/designer/src/nos.rs` | 1572 | 设计期工具，零生产调用方 | 同上 | 同上 | 2026-12-12 |
| `crates/designer/src/report.rs` | 4573 | 家族独立报告器（数值 oracle），零生产调用方 | 报告产物已不被 calibration/daemon 消费；只有模块自注册测试 | 确认设计器家族不再需要独立 oracle（数值对照） | 2026-12-12 |

> `crates/designer/src/corrected.rs` **不在上表**：2026-12-16 用户裁定解除废弃，恢复为在用设计核
> （`mixed_phase::design_mixed_phase` 直接调用；2026-12-17 起 dualrate-cal 的 `hf_mixed_phase` 可选 HF 支路也经 `design_mixed_phase` 接入 corrected，默认 HF 仍用自身 `hf_cal`）；
> 原因、现状、验证与边界见 §8。
>
> `crates/rt-check/` **不在上表**：2026-12-12 已接入 CI，废弃解除；
> 现状、边界与清单规则见 §4 与 §7。

## 2. 复验命令（怀疑某条已过期就跑这三条）

```bash
# A 批：5 个数据面模块在 crate 外应 0 命中（期望：只有 crates/aoip-aes67/ 自己的 tests/examples）
grep -rn "khaen_aoip_aes67::\(rtp\|jitter\|receiver\|sender\|clock\)" crates/

# B 批：其余 7 个 designer 废弃模块在 crate 外应 0 命中（期望：只有 designer 自己的 linear 冻结测试与一条 host 注释）
# （corrected 已于 2026-12-16 解除废弃、移出本表，故不在下面这条 grep 里；见 §8）
grep -rn "khaen_designer::\(linear\|min_fast\|min_slow\|apodizing\|brickwall\|nos\|report\)" crates/

# C 批：rt-check 必须在 CI 里（这是「已接线」的证据）
grep -n "rt-check" .github/workflows/ci.yml
```

## 3. 已知的 crate 内部残留依赖（**删之前必须先解耦**）

| 残留引用 | 说明 |
| --- | --- |
| `crates/aoip-aes67/src/http_sdp.rs:33`、`src/rtsp.rs:44` | 控制面模块用 `receiver::{ReceiverConfig, ReceiverError}`。控制面本次不动，所以 receiver 不能直接删 |
| `crates/aoip-aes67/src/capture.rs:12-13,172-174` | `CaptureBlockSource` 建立在 `clock` + `jitter` 之上（参考实现，本 crate 内部用） |
| `crates/aoip-aes67/src/latency.rs:65,764` | latency 用 `jitter::ProbeWindow` 等（latency 本身**不**废弃，host 在用） |
| `crates/designer/src/crossover.rs:93` | 在用的 crossover 引用 `linear::{group_delay_at, response_at, FreqResponse, WindowKind, MAGNITUDE_FLOOR}`——**这就是 linear 不能直接删的原因** |

这些是 crate 内部依赖，不影响「外部 0 给用」的结论；crate 级 `#![allow(deprecated)]` 正是为它们加的。

## 4. rt-check 的现状（2026-12-12 起：已接 CI）

`crates/rt-check` 已从废弃表移除：`.github/workflows/ci.yml` 的 `RT contract checks` 步骤现在跑
`abi-layout` / `forbid`（host、rt-host、core）/ `drop-audit`（host、rt-host、core）/ `coverage`，
F-/D- 规则因此重新有了自动门禁。旧文本「forbid/drop-audit 从未进 CI、没有任何自动检查在跑」是
**历史事实，不再是现状**。

边界（2026-12-12 本机实测，别把 PASS 读成「这条路径已被逐行检查」）：

- `forbid` / `drop-audit` 只检查**文件头写了 `RT-MODULE` 标记**的 `.rs`：`crates/core/src/kernels/`
  的 5 个模块会被真正逐行扫描；`crates/host` 与 `crates/rt-host` 目前**没有任何文件带该标记**，
  所以这两条命令对它们只计数、不判违规（PASS = 没有命中规则，不等于 RT 路径被检查过）。
- 为此增加 `rt-check coverage` + `crates/rt-check/rt-modules.txt`：host/rt-host 下每个 `.rs`
  必须显式归入 `[scan]`（RT 规则对象）或 `[exclude]`（带理由）；新增文件不归类、清单条目失效、
  排除不写理由、条目重复/越界都会 FAIL。它挡的是「新模块默认免检」，**不**替代给 RT 模块写标记。
- root 必须限定（`crates/host` / `crates/rt-host` / `crates/core`）：`forbid --root crates` 会命中
  `crates/rt-check/fixtures/**/negative/` 的 12 条故意反例——那是 fixture，不是违规。

## 5. 未标废弃的模块（防误伤）

- `crates/aoip-aes67`：`capture` / `group` / `http_sdp` / `iface` / `input_profile` / `latency` /
  `listen` / `mdns` / `rtsp` / `sap` / `sdp` / `sdp_write`（控制面与 host 在用的数据面配置）。
- `crates/designer`：`crossover` / `modal_peq` / `targets` / `phase`——**这四个绝对不要标废弃**，
  calibration / cal-tools / daemon / modal-design 都在用。`corrected` 亦为在用模块（2026-12-16 解除
  废弃，见 §8；`mixed_phase::design_mixed_phase` 直接调用），**同样不要标废弃**。

## 6. 边界

- 本次改动只有注释与属性：`git diff --numstat` 合计 **234 insertions(+), 0 deletions(-)**，26 个文件。
- 门禁（0.2.12 本机 Windows）：`cargo fmt` / `cargo clippy --all-targets -D warnings` /
  `cargo test` / `cargo check --workspace` 全绿。
- Linux 专有行为（SCHED_FIFO、`/dev/ptp0` PHC）与真机链路仍是 NOT_RUN，与本次标注无关。

## 7. 2026-12-12：rt-check 接进 CI（解除废弃）

用户批准后做的三件事（本机实测全绿）：

1. `.github/workflows/ci.yml` 新增 `RT contract checks` 步骤（在 Format/Clippy/Test 之后）：
   `abi-layout`、`forbid --root crates/{host,rt-host,core}`、`drop-audit --root crates/{host,rt-host,core}`、
   `coverage`；root 必须限定，避开 `crates/rt-check/fixtures/**/negative/`。
2. 新增「RT 模块清单覆盖」规则：`crates/rt-check/rt-modules.txt`（`[scan]` 22 项 / `[exclude]` 22 项，
   覆盖 host/src 25 + rt-host/src 19 = 44 个 `.rs`）+ `rt-check coverage` 子命令。**反例实测**：
   在 `crates/host/src/` 放一个未归类文件 → `FAIL coverage [C-UNLISTED] 未归类: host/src/…
   —— 请决定加入扫描清单或排除清单（排除必须写理由）`，退出码 1。
3. 删除 `crates/rt-check` 的 crate 级 `#![deprecated]` 与 bin/tests 的 `#![allow(deprecated)]`，
   本表移除该行；`crates/aoip-aes67` 与 `crates/designer` 的废弃标注**未动**。

复验（仓库根）：

```bash
cargo run -q -p khaen-rt-check -- coverage                    # PASS coverage scanned=44 scan=22 exclude=22
cargo run -q -p khaen-rt-check -- forbid --root crates/core   # PASS forbid scanned=22
cargo run -q -p khaen-rt-check -- drop-audit --root crates/core  # PASS drop-audit scanned=44
```

## 6. 校准旧链路（2026-12-13 起被四步重写替换；D-034/D-035/D-038）

> 触发：用户裁决"校准页整体重写"。下表**一行都不删**，只是把"别在这条路上继续写"标清楚。
> 新链路：`khaen measure-worker` 独占声卡只录 → daemon 离线分析（IR+质量门）→ 按组目标曲线 → 求解 job → apply。
> 判断"旧链路是否真的死了"的标准：新四步在 CI + 设备验收连续两版通过，且旧端点日志里连续两版 0 调用。

| 路径 | 行数 | 为什么废弃 | 谁取代了它 | 删除条件 | 标注日期 |
| --- | ---: | --- | --- | --- | --- |
| `webui/src/views/CalibrationView.vue` | 834 | 五步向导把"测量"和"求解"绑在一个 job 里，用户画的目标曲线进不了求解器（写死 `target:"flat"`）；第 5 步只能显示表格 | 新的四步页面（测量只录 / 按组画曲线 / 求解 / 对比应用） | 新页面 E2E 全绿且连续两版无回退 | 2026-12-13 |
| `webui/src/stores/calibration.ts` | 822 | 同上；状态机与旧 job kind 强耦合 | 新四步 store | 同上 | 2026-12-13 |
| `webui/src/api/calibration.ts` | 1801 | 旧端点封装（含已废弃的 wizard/rt-host job 形状） | 新 API 封装（measure job / groups / target-curves / solve / apply） | 同上 | 2026-12-13 |
| `crates/daemon/src/calibration/rt_host_backend.rs` | 2051 | 在 rt-host 内部做测量+求解+编译一条龙；IR 字节从未离开 rt-host，导致"测完不能决定" | `measure_job.rs` + `measure_tool.rs` + `analysis.rs` + 求解 job（daemon 离线） | 新链路跑通且旧 job kind 标记 deprecated 一版 | 2026-12-13 |
| `crates/daemon/src/calibration/wizard.rs` | 1725 | 八步向导状态机只为旧页面服务 | 四步页面的状态由 job 状态 + 目标曲线 CRUD 直接派生 | 新页面不再调用 wizard 端点一版 | 2026-12-13 |
| `crates/rt-host/src/control/cal/solve.rs` | 226 | 求解放在实时进程里（非 RT 数学），违背 D-037 | daemon 侧求解 job（`crates/calibration` 的 fit 入口） | rt-host 的 `cal_solve` op 从控制面契约移除 | 2026-12-13 |
| `crates/rt-host/src/control/cal/mod.rs`（求解/质量门部分） | 2863 | 同上：测量编排与质量门应在离线侧；rt-host 只该"播预生成信号 + 交回 WAV" | `khaen measure-worker` + daemon `analysis.rs` | 同上 | 2026-12-13 |
| `crates/rt-host/src/control/cal/engine.rs`（求解 seam） | 620 | 校准引擎 seam 指向旧链路 | measure-worker 适配器（`MeasureTool`） | 同上 | 2026-12-13 |

补充两条不删但改定位的：

| 路径 | 行数 | 新定位 | 说明 | 日期 |
| --- | ---: | --- | --- | --- |
| `crates/sound-tool`（bin `khaen-sound`） | 见 crate | **开发期工具**，发布件不再包含；入口改为 `khaen dev sound`（子命令与参数逐字一致） | 时间窗/配额是 agent 测试纪律，不是产品功能（D-039） | 2026-12-13 |
| `deploy/closed-loop-verdict.sh` | 见文件 | 不再进发布件（依赖已不发布的 `khaen-closed-loop-run`），仓库内保留 | 打包清单已移除 | 2026-12-13 |

## 8. corrected 设计器解除废弃（2026-12-16）

> 决定：用户 2026-12-16 裁定——`corrected` 当年（0.2.12）被标 OBSOLETE 只是「看着没人用就这么标了」，
> 不是「不应再用」；要求去掉 OBSOLETE 并把模块完善到可用。混合相位设计核（`khaen_designer::mixed_phase::design_mixed_phase`）
> 已直接把它作为生产设计核使用；它是可复用的显式幅相 FIR 设计核（当时 dualrate-cal 的 HF 设计仍用自身
> `hf_cal`，该轮未接入 corrected；2026-12-17 已由 `hf_mixed_phase` 可选接入，见 §8.5）。
> **其余 7 个 designer 废弃模块与 `aoip-aes67` 的 5 个废弃模块均未动。**

### 8.1 为什么解除（原废弃理由与事实变化）

- 原 §1 旧行（2026-12-12，已从总表移除，理由保留在此不删）：「设计期工具：corrected/lowdelay 显式幅相族，
  零生产调用方」；「外部唯一提及是 `crates/host/tests/mixed_phase_fir.rs:183` 的一行注释
  （`#[ignore]` 测试内说明文字，未编译引用）」；删除条件「确认 host 混合相位 FIR 不需要『显式复数目标』
  参考实现」。
- 事实变化：混合相位设计核 `khaen_designer::mixed_phase::design_mixed_phase` 从 2026-12-16（`66c79ee`；带边 taper 修复
  `787f519`）起把 `corrected::design` 作为混合相位 FIR 设计核直接使用——先由实测 IR + 幅度目标生成
  `phase_ref=delay_removed` 的显式复目标，再调用 `corrected` 做加权 LS 设计与质量门；混合相位设计核是
  `corrected` 当前唯一已编译的直接调用方。
- 混合相位设计核已接入 plan v4 `post_fir`（`1e4554a`/`2177a8c`/`7cea6ef`；ABI v4 引擎/准入/图与
  控制面 inspect/readback 验收，真实 7 通道混合相位系数离线过 plan v4 准入与图）。此外 dualrate-cal 已于
  `0073de9`（2026-12-16）按真实 4.1.2 重做求解器与 ABI v3 导出；**当时的记录（2026-12-16）** dualrate-cal 的
  `Cargo.toml` 仍不依赖 `khaen-designer`，HF 支路 FIR/PEQ 仍由自有 `src/hf_cal.rs`（CGLS）设计，
  未接入 `corrected` 与混合相位设计核。**2026-12-17 已接入**：`hf_mixed_phase` 作为可选实验 HF 支路（`--hf-mixed-phase`，默认关），
  默认仍联合 `hf_cal`，见 §8.5。
- 所以原删除条件不成立：不是「不需要显式复数目标参考实现」，而是正要把它生产化。按 D-029「不预判删码，
  标状态可逆」恢复为在用模块，而不是继续留在废弃表。

### 8.2 本次改动（只动 designer/docs；不改数值算法）

- `crates/designer/src/lib.rs`：`pub mod corrected;` 去掉 `#[deprecated(...)]`；顶部注释由「8 个模块
  （7 个家族设计器 + 报告器）已无生产调用方」改为「其余 7 个模块（6 个家族设计器 + 报告器）」，注明
  corrected 于 2026-12-16 解除废弃、`crossover`/`modal_peq`/`targets`/`phase`/`corrected` 在用；
  `#![allow(deprecated)]` 保留（`crossover` 仍引用 `linear`，其余 7 个仍带 `#[deprecated]`，见 §3）。
- `crates/designer/src/corrected.rs`：文件头 OBSOLETE 警告段（第一行警告 + 现状/证据/处置删除条件）替换为
  现行模块说明（用途、`CorrectedSpec::corrected`/`design`/`design_strict`/`verify` 入口、使用方、
  2026-12-16 解除废弃）；原 spec/fir-toolbox 设计、算法与 A1–A4 裁决说明保留原样；源码中不再含
  `OBSOLETE`/`不要在这里继续开发`/`删除条件` 字样（grep 复验见 §8.3）。数值路径未改。
- `crates/designer/src/mixed_phase.rs`：头部把「corrected（OBSOLETE 参考实现）」「尚未接入生产计划/ABI v4」
  更新为：corrected 已解除废弃并作为设计核在用、`design_mixed_phase` 为当前唯一已编译直接调用方、混合相位设计核
  已接入 plan v4 `post_fir`；dualrate-cal 当时未接入（仍用自身 `hf_cal`；2026-12-17 起已由 `hf_mixed_phase` 接入，见 §8.5）；语义说明保留。
- `crates/designer/src/corrected.rs`（`design`/`design_strict`/`CorrectedSpec::corrected` 文档）：
  给 `design` 补完整文档与可运行 doctest（显式幅相目标 → `import_json_bytes` → `design`/
  `design_strict`/`verify`），写明输入须显式相位、未达门 `design` 仍 `Ok` 而 `design_strict` fail-closed。
- `crates/designer/tests/corrected_cases/corrected_cases.rs` + `tests/corrected_cases/README.md`：新增 1 个单测（`phase_ref=absolute` 显式
  复目标：幅度 shelf + 总相位 `−360·f·D/fs + wave10`，经导入接口读入，`design`/`design_strict`/`verify`；
  accepted/passed、系数有限、两次设计逐位一致、`verify` 同过）。不改算法；corrected 私有测试 24 → 25。
- 本表 §0/§1/§2/§5 同步，其余模块内容不动。

### 8.3 验证（2026-12-16 本机实测，仓库根）

- `cargo fmt -p khaen-designer` → 退出码 **0**。
- `cargo clippy -p khaen-designer --offline --all-targets -- -D warnings` → 退出码 **0**（0 warnings）。
- `cargo test -p khaen-designer --offline` → 退出码 **0**：
  - lib 单测：340 个（**338 passed, 0 failed, 2 ignored**；2 个 ignored 是既有
    `t39_xover_error_codes_align_spec`、`t11_targets_phase_real_ownership`，非本次引入）；
  - integration `tests/public_registration.rs`：**34 passed**；
  - doctest：**1 passed**（`corrected::design` 文档示例）；
  - 合计 **373 passed, 0 failed, 2 ignored**。其中 `corrected` 私有测试 25 个全过、混合相位设计核单测 6 个全过。
- grep 复验（本机 `rg`）：
  - `rg -n "OBSOLETE|不要在这里继续开发|删除条件" crates/designer/src/corrected.rs` → **0 命中**（exit 1）；
  - `rg -n "khaen_designer::corrected|crate::corrected" crates/` → 仅 `crates/designer/src/mixed_phase.rs`
    （唯一编译引用）、`crates/designer/src/corrected.rs`（doctest）与 `crates/host/tests/mixed_phase_fir.rs`
    （一行 `#[ignore]` 测试注释）；crate 外无编译调用；
  - `rg -n "khaen_designer::(linear|min_fast|min_slow|apodizing|brickwall|nos|report)" crates/` → 命中都在
    `crates/designer` 内（linear 冻结测试、各模块头注释、public_registration 注释），crate 外 0 命中；
  - `rg -n "#\[deprecated" crates/designer/src/lib.rs` → 7 个 `#[deprecated(...)]` 属性
    （apodizing/brickwall/linear/min_fast/min_slow/nos/report；另有 1 行注释提及），corrected 上已无。
- **NOT_RUN**：全仓门禁（`cargo fmt --all --check` / `cargo clippy --workspace --all-targets -- -D warnings` /
  `cargo test --workspace`）由 lead 集成时跑；其它并行线正在改 host/rt-host/daemon 测试，本任务只跑
  `-p khaen-designer`。dualrate-cal 接线、daemon 求解/apply 与设备应用均不在本次范围（2026-12-16 后续
  `0073de9` 重做了 dualrate-cal 4.1.2，当时未接入 corrected；2026-12-17 起已接入，见 §8.5）。

### 8.4 边界与后续

- 本次只是解除废弃 + 文档/单测完善，**不改数值算法**；`corrected` 设计与混合相位设计核的数值结果不变。
- **外部调用方传显式复目标的方式**：`TargetCurve` 目前没有公开的 `from_complex` 构造器，只能经以下接口
  导入（`import_json_bytes` / `import_csv_bytes` / builtin）。混合相位设计核的做法是拼 `khaen-target-draft/v1`
  JSON（`phase_ref=delay_removed`）再导入；`design` 文档示例演示了 `phase_ref=absolute` 的同一路径。
  这是当前 API 的便利性缺口而非 bug：若后续 dualrate-cal 接线觉得需要更直接的数组构造器，建议在
  `targets.rs` 另立任务（不在本次写范围），不要各自拼不同 JSON 方言。
- `corrected` 已解除废弃，但 `khaen-designer` crate 级 `#![allow(deprecated)]` 仍需保留：`crossover`
  引用 `linear` 的 5 个测量项（§3），其余 7 个被标模块的自注册测试也在同一 crate；外部消费者若使用那 7 个
  模块仍会收到 deprecation warning（`corrected` 不会再产生）。
- 截至 2026-12-16 本次修改时，dualrate-cal 的接入（加 `khaen-designer` 依赖、HF 支路设计改走 `corrected` 与混合相位设计核）尚未发生：
  当时 dualrate-cal 仍用自身 `hf_cal`（`0073de9`）。**2026-12-17 已接入**（`hf_mixed_phase` 可选 HF 支路，默认关；见 §8.5）。
  本次修改未改 dualrate-cal 任何文件、未改 Cargo.toml/Cargo.lock。


### 8.5 后续更新（2026-12-17）：dualrate-cal 已接入 corrected 与混合相位设计核，作为可选实验 HF 支路

- `crates/dualrate-cal/Cargo.toml` 已加 `khaen-designer = { path = "../designer" }`；新增 `src/hf_mixed_phase.rs`：
  用 `khaen_designer::mixed_phase::design_mixed_phase` 设计 HF 支路 `W_HF`（输入为分频后 `C_HP·H` 的支路响应），输出直接进
  `HfSolution.fir`（即 ABI v3 plan 的 HF lane fold FIR）；**不产生 `post_fir`、不要求 ABI v4**。
- `crates/dualrate-cal/examples/dualrate_demo.rs` 新增 `--hf-mixed-phase` 及实验选项（`--hf-mixed-phase-profile low|standard|high`、
  `--hf-mixed-phase-robust`、`--hf-mixed-phase-multi`/`--hf-mixed-phase-multi-align`、`--hf-mixed-phase-band-lo`、`--hf-mixed-phase-low-cap-db`、
  `--hf-mixed-phase-policy zero|budget|minphase`、`--hf-mixed-phase-budget-frac`/`-lo`）；**默认关**，默认 HF 仍为联合校准 `hf_cal`。
- 相关提交：`43c8ec1`（demo 可选 HF 支路）、`39fba7a`/`2b19dac`（三档/真实 IR）、`4ec0362`/`7efec43`（boost/诊断）、
  `664656e`（多位置稳健目标）、`d2903af`/`d984d28`（budget/minphase 诊断）等；详见
  `HANDOFF/20261216-khaen-t403-branch-fir/`、`HANDOFF/20261217-khaen-t403-robust-target/`。
- **当前定位**：混合相位设计核是可选的实验 HF 设计核；单点平直/旧多位置平均仍不足，`budget`/`minphase` 诊断无改善；
  robust 高档只在合成 5 位置把 HF/Full 追近联合解；真实多位置测量、真实 LF 解联合、daemon model/apply 均 NOT_RUN。
  生产候选/默认仍是联合 HF（`hf_cal`）；README §4/§8/§9/§10/§11 已同步。
