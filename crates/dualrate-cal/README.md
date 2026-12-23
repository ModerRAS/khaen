# khaen-dualrate-cal —— 真实 4.1.2 双采样率联合校准（离线设计）

本 crate 实现 **4.1.2（7 内容输入 / 7 扬声器输出）** 的双采样率校准离线设计与导出：

- 索引 0..6 = **L, R, SL, SR, TopL, TopR, Sub**，内容输入 i 与扬声器 i 一一对应；
- **LF 支路**：7×7 全 MIMO FIR @ 3 kHz（taps=512，含 Sub 行/列与交叉项）；
- **HF 支路**：仅前 6 只卫星 @ 48 kHz（FIR 三种相位族或 PEQ），**Sub 只走 LF**，无 HF 校准、无 HF 目标；
- 统一模型：`H_total,m,i(f) = Σ_s H_m,s(f)·[C_LP(f)·W_LF[s,i](f) + C_HP(f)·W_HF[s,i](f)]`，`W_HF` 仅卫星对角；
- 联合求解 `J = J_target + μ·J_spatial + λ·J_reg`：LF MIMO → HF 校准 → 全系统评估 → 阶段 4 块坐标下降 + 线搜索；
- 导出 JSON 滤波器包与 **ABI v3 `.plan`（13 lane）**；不使用 ABI v4，不出现 `post_fir`（`plan.post_fir = None`，仍编码 v3）。

> 状态：离线设计/仿真 + 自动化测试。`cargo test -p khaen-dualrate-cal --offline` 当前 **62 个测试**（56 lib + 6 集成）。
> 所有指标均为**合成 plant 的离线仿真预测**，不是实测；N150 上的 13-lane b128 standalone muted 实时运行已由 lead 实测（见 §11 与 HANDOFF REPORT §14），真实房间测量与端到端 SINAD/THD 仍 NOT_RUN。

## 1. 背景、备选方案与选择

| 决策 | 备选 | 选择与理由 | 代价/边界 |
|---|---|---|---|
| 拓扑采用真实 4.1.2：7 输入/7 输出，6 卫星 + Sub | 旧“5 只全频扬声器”示例；或 4 卫星 + 1 低音炮 | 真实系统是 L/R/SL/SR/TopL/TopR/Sub；Sub 只有 LF 能力。输入 i 对应扬声器 i，LF MIMO 自然覆盖 Sub 与交叉项；HF 只对 6 只卫星对角求解 | 5 声道旧案例仅保留为显式 `SimSpec { n_speakers: 5, n_hf_speakers: 5 }` 兼容测试，**不是默认** |
| Sub 目标 `T_sub = T·C_LP`（HF 目标 0） | 所有输入共用 T；或给 Sub 单独的 HF 目标 | Sub 无 HF 支路，物理上只能复现低通带限系统目标；若把 T 套给 Sub，会要求高频不可实现的目标并污染 HF 求解 | Sub 在 250 Hz 以上不参与 HF/Full 高频指标；仅 LF/交越与 Full 低频段评估 |
| HF 校准 FIR/PEQ 放在 HF lane 的 fold 段 | 新增 ABI v4 `post_fir`（matrix 后逐 DAC FIR） | 现有 ABI v3 的 fold FIR / fold IIR 已能在分频前执行 `W_HF`，LR4 在 crossover 段（LTI 可交换），无需改 ABI/引擎 | 依赖引擎现有 fold FIR/IIR 与 crossover IIR 能力；HF fold FIR 延迟不在 `estimated_latency_samples` 口径内 |
| LF 支路用 7×7 MIMO（含 Sub 与交叉项） | 对角 LF / 4×4 卫星 LF + Sub 独立 | Sub 与卫星同处低频房间模态，房间耦合是 MIMO 的用武之地；交叉项可补偿交越与相位 | 计算量与状态按 7×7 增长；离线估算见 DspCost |
| 设备输入槽位由部署侧传入 | 把某个固定设备槽位映射写进 crate | 本 crate 只定义 7 内容输入；`PlanExportOptions{input_channels, fold_src}`（默认 7 / 0..6）按部署传参 | 设备映射由部署侧负责，本 crate 不内置固定映射 |

## 2. 信号链与统一模型

```text
x[n] ──┬─ LR4 LP@200 Hz ─→ 16× 抽取（3 kHz）─→ W_LF[s,i]（7×7 FIR，512 tap）─→ 16× 插值 ─→ 48 kHz ─┐
       └─ LR4 HP@200 Hz ─→ 48 kHz ───────────→ W_HF[i]（前 6 只卫星，FIR 或 PEQ）───────────────────→ 48 kHz ─→ y = y_LF + y_HF
Sub（输入/输出 6）：只有 LF 支路；W_HF[6] 不存在，HF 贡献 = 0。
```

- 设计网格：`nfft=16384` @48 kHz（Δf≈2.9297 Hz，bins 0..=8192）；3 kHz 域 FFT 长度 `nfft/16=1024`，前 512 bin（0–1500 Hz）与 48 kHz 网格对齐。
- `W_LF`：`filters[s][i][t]`，s=0..6（扬声器），i=0..6（内容输入），taps=512；求解结果包含 Sub 行/列与所有交叉项。
- `W_HF`：`fir[i][t]`（taps=1536）或 `peq[i]`（PeqBand 级联），i=0..5（仅卫星）；Sub 不参与 HF。
- `C_LP / C_HP`：LR4 LP/HP biquad 复响应（fc=200 Hz，各自 2 个 RBJ biquad）；`C_LP + C_HP` 为全通。

### 目标分摊（关键）

```text
卫星 i=0..5：T_LF = T·C_LP/(C_LP+C_HP)，T_HF = T·C_HP/(C_LP+C_HP)，T_LF+T_HF = T
Sub  i=6   ：T_sub = T·C_LP（系统目标；HF 目标 = 0，不生成 HF 目标、不进入 HF 求解）
```

- `model::input_targets` 给出逐输入系统目标（卫星 T，Sub T_sub）；`model::lf_branch_targets` 给出逐输入 LF 分支目标（卫星 T_LF，Sub T_sub）。
- 目标曲线 `T(f) = 10^(gain_db/20)·e^{-jω·target_delay}`；平坦 0 dB、`target_delay=1024`（21.33 ms）；LF/HF 共用同一目标延迟。
- 总响应：`total_response` 只对 `i < n_hf_speakers` 加 HF 贡献；`HfSolution` 路数必须等于 `n_hf_speakers`（4.1.2 为 6）；Sub 的 `hf[p][6][k] ≡ 0`。

### 统一目标函数

```text
J = J_target + μ·J_spatial + λ·J_reg
J_target = J_mag + J_phase
J_mag    = Σ_{p,i,k} wp·wj[k]·( sqrt(Σ_p wp·|H_i|²) − |T_i[k]| )² / Σ_{i,k} wj[k]·|T_i[k]|²
J_phase  = Σ_{i,k} wj[k]·|H_ref,i[k] − T_i[k]|² / Σ_{i,k} wj[k]·|T_i[k]|²
J_spatial= Σ_{p,i,k} wp·ws[k]·|H_total[p,i,k] − ȳ_i[k]|² / Σ_{i,k} wj[k]·|T_i[k]|²
```

- `T_i`：卫星 T，Sub T_sub=T·C_LP；`H_i` 为 `total_response.total`。
- 联合权重 `wj`：25–150 Hz=1，**150–250 Hz 交越区升到 2.0**，>250 Hz=1，>18 kHz 衰减；空间权重 LF 25–150，150→300 衰减。
- `λ`（Tikhonov）在各分支求解器内部按有效算子增益归一化；`μ` 默认 LF 0.8、联合 0.6、HF 0。
- 增益 cap：LF 24 dB（20–1400 Hz），HF 18 dB（100–20k Hz）；IRLS 外圈，最终仍超限则报错（不静默违反）。
- HF 用**稳健目标**：`W_ideal_p = (T − LF_contrib[p]) / (C_HP·H[p,s])`，幅度取位置加权功率平均、相位取参考位，再用 `targets' = C_HP·H·W_t` 交给求解器；**仅对 s=0..5 卫星构造**。

## 3. 四阶段联合求解（`joint.rs`）

0. **基线**：`W_LF=I`、`W_HF=I`（6 路）；卫星 H·(C_LP+C_HP)，Sub C_LP·H（无 HF）。
1. **LF MIMO 初始**：7×7 全 MIMO；卫星目标 T_LF，Sub 目标 T_sub=T·C_LP；LF 权重 25–150 Hz（150→260 衰减）；HF 保持 identity。
2. **HF 校准**：仅在 6 只卫星上求解 W_HF；目标为 `T − LF 支路当前贡献` 的稳健目标；LF 在交越区的残余由 HF 补足；Sub 不参与。
3. **全系统评估**：统一 J 与四频带指标（LF 25–150、Xover 150–250、HF 250–16k、Full 25–16k）；Sub 仅进 LF/交越/Full 低频段。
4. **联合调整**（块坐标下降 + 线搜索）：
   - LF 更新：逐输入目标 = `T_i − 当前 HF 贡献`（卫星 T−HF；Sub T_sub−0 = T·C_LP），联合权重（交越 ×2，空间项 μ=0.6）；
   - 线搜索 `α∈{0,0.25,0.5,0.75,1}` 混合旧/新 LF，取统一 `J` 最小；
   - HF 更新：仅 6 只卫星，稳健目标由 `T − LF 当前贡献` 构造；线搜索混合同理（PEQ 只在 {0,1}）；
   - 每轮记录指标、α、增益与耗时。

## 4. 模块结构

| 模块 | 职责 |
|---|---|
| `model` | 配置、PlantSet（含 `n_hf_speakers`）、目标分摊 `split_targets`/`input_targets`/`lf_branch_targets`、`total_response`、HfSolution/LfSolution |
| `crossover` | LR4（2 阶 Butterworth×2）与 peaking biquad |
| `linalg` | rustfft 封装、实数 FIR 频响、实数 CGLS |
| `lf_mimo` | 7×7 LF MIMO：逐输入列 CGLS、位置/频率权重、空间项、增益 cap IRLS |
| `hf_cal` | 仅前 n_hf 只卫星：Mixed/Linear/MinPhase FIR 与 PEQ；维度要求 targets 路数 == n_hf_speakers |
| `joint` | 四阶段联合优化、稳健 HF 目标、统一 J、分支指标 `branch_metrics`（逐输入目标） |
| `hf_mixed_phase` | **实验** HF 混合相位设计核：把 `khaen_designer::mixed_phase` 混合相位核用于 HF 支路（输入 `C_HP·H`，输出 `HfSolution.fir` → ABI v3 fold FIR，无 post_fir）；质量档 Low/Standard/High、多位置稳健目标/绝对缩放等诊断；**默认不走此路径** |
| `metrics` | 四频带指标；逐输入目标（Sub T_sub）；Sub 只在 ≤250 Hz 进入指标，相位/群延迟仅卫星 |
| `sim` | 可复现 4.1.2 合成 plant（默认 7 扬声器×5 位置，seed=20261216）；Sub 250 Hz 低通 LF plant；旧 5 声道兼容 |
| `verify` | Test 1 LR4 验证（频域 + 真实 `RationalResampler` 时域抗混叠） |
| `plot` | 纯 Rust SVG 折线图 |
| `export` | JSON 滤波器包 + ABI v3 `.plan`（13 lane）结构编码；alignment/DspCost |

## 5. 导出：ABI v3 `.plan`（13 lane，无 post_fir）

默认 `PlanExportOptions`：`block_size=256`，`dac_channels=22`，`dac_routes=[0,1,2,3,4,5,7]`，`input_channels=7`，`fold_src=[0,1,2,3,4,5,6]`，`main_taps=None`（→ `max(L_hf+1,256)=256`）。

```text
content:   in_channels=7, out_lanes=13, folds=13
           - 输入 i (0..6) → LF lane i，无滤波（LR4 LP 在 crossover 段）
           - 卫星 i (0..5) → HF lane 7+i，fold 滤波 = W_HF[i]：FIR 模式为 taps=1536 的 FIR；
             PEQ 模式为 W_HF[i] 的 peaking biquad 段（IIR）。Sub 无 HF fold。
crossover: lanes=13, filters=13
           - lane 0..6  = LR4 LP@200 Hz（各 2 个 IIR biquad）
           - lane 7..12 = LR4 HP@200 Hz（各 2 个 IIR biquad）
matrix:    rows=7, cols=13
           - 主带（全速率）：taps=256（≥ max(255+1,256)），仅 (j, 7+j) j=0..5 在 tap 255 放 δ=1；
             Sub 行（j=6）没有任何主带 δ。
           - 低频带：decimation=16, interpolation=16, taps=512；仅 LF 列 0..6 填 W_LF[j][i]
             （7×7 全 MIMO，含 Sub 行/列与交叉项）；HF 列 7..12 全 0。
routing:   routes=(j, dac_routes[j]) j=0..6，默认 [0,1,2,3,4,5,7]（Sub→DAC7）。
post_fir:  None；编码头 ABI 版本 = 3。
```

**为什么不需要 post_fir**：`W_HF[i]` 已在 HF lane 的 fold FIR/PEQ 中执行（分频前），`W_LF` 在 matrix 的 LF 列中执行，LR4 在 crossover 段执行；三者满足 `H·(C_LP·W_LF + C_HP·W_HF)`，无需在 matrix 之后再加逐 DAC FIR。ABI v3 已有 fold FIR、fold IIR 与 crossover IIR 即可表达，因此 `post_fir=None` 并保持 ABI v3（不引入 v4）。

对齐：`W_LF/W_HF` 已含 `target_delay` 与分频/plant 相位补偿；plan 在两条支路各加同一 `L_hf=255`（重采样器两侧 / 主带 δ@255），故 `plan 响应 = 模型响应·e^{-jω·255}`，LF/HF 相对对齐不变。引擎 `estimated_latency_samples()` 口径 = `max(L_hf, 255 + peak_tap(W_LF)·16)`；HF fold FIR 延迟不在该口径内（A/V 对齐以实际到达为准）。

**部署输入槽位**：`PlanExportOptions.input_channels` 与 `fold_src` 默认 7 / `[0..6]`；设备实际输入通道数与每路内容输入的槽位由部署侧给出，通过 `--in-channels N --fold-src ...` 传入。本 crate 不内置固定设备槽位映射。

计算量/内存（`DspCost`，离线估算非实测）：LF 7×7×512@3 kHz；HF 6×1536@48 kHz（FIR）；LR4 26 biquad（13 lane×2）；矩阵带 7×13×512@3 kHz；重采样器 2×13 实例；状态按 7×13 矩阵带 + 6 路 HF fold + 26 biquad 等估算。

## 6. 模拟案例（`sim.rs`）

- 默认 `SimSpec { n_speakers: 7, n_hf_speakers: 6, n_positions: 5, seed: 20261216 }`；相同 seed 逐 bit 可复现。
- 布局：L(-1.8,1.8)、R(1.8,1.8)、SL(-1.7,-1.0)、SR(1.7,-1.0)、TopL(-1.3,0.8)、TopR(1.3,0.8)、Sub(0,-1.5)；5 位置 = 皇帝位/左移/右移/前移/后移（权重 1.0/0.7/0.7/0.6/0.6）。
- 卫星：直达 + 房间 5 模态 + 染色 + 延迟；Sub：同样含直达/模态/延迟，但**不叠染色**，并乘 `1/sqrt(1+(f/250)^4)` 的 2 阶低通幅度（无附加相移），因此只在 LF 有内容。
- 旧 5 声道全频案例（`n_speakers=5, n_hf_speakers=5`）保留兼容测试，不作为默认；旧 5 路染色/模态表按名称仍映射到 L/R/C/SL/SR。
- `SimTruth` 含 `n_hf_speakers`、扬声器角色、模态/染色表与自动生成说明；`plant_stats` 的 HF 统计只计前 n_hf 只卫星。
- 合成目标 `synthetic_target(cfg)`：平坦 0 dB、延迟 `target_delay`。

## 7. 默认参数

| 项 | 默认值 |
|---|---|
| fs / lf_factor / fc | 48000 Hz / 16（3 kHz） / 200 Hz |
| nfft | 16384（bins 8193，Δf≈2.93 Hz） |
| LF taps / HF taps / target_delay | 512 / 1536 / 1024 样本（21.33 ms） |
| 重采样器 | 每相 16 抽头，cutoff 0.9；两侧延迟 255 |
| LF 目标权重 | 10→25 升到 1，25–150=1，150→260 余弦降 0 |
| LF 空间权重 / μ | 10→25 升到 1，25–150=1，150→280 降 0；μ=0.8（联合 0.6） |
| HF 目标权重 | <80=0，80→300 升到 1，18k→20k 降 0（软过渡） |
| 联合权重 | 25–150=1，150–250 升到 2.0，>250=1；>18 kHz 衰减 |
| 正则 / cap | lf_reg=hf_reg=0.01；LF 24 dB（20–1400 Hz），HF 18 dB（100–20k Hz） |
| joint_rounds / CGLS | 2 轮；LF ≤120 迭代，HF ≤100 迭代；容差 1e-4；增益外圈 4 轮 |
| 模拟 | 7 扬声器（6 卫星 + Sub）× 5 位置，seed=20261216 |

## 8. 测试映射（69 passed + 1 ignored = 61 lib + 6 pipeline 集成 + 2 HF 混合相位分支集成）

| 测试 | 位置 | 覆盖 |
|---|---|---|
| Test 1 纯 LR4 | `src/crossover.rs`、`src/verify.rs`、`tests/pipeline_tests.rs::test1_pure_lr4_chain` | fc 处 ±6 dB/同相/和为 0 dB；20 Hz–20 kHz 全通偏差；群延迟；抗混叠 |
| Test 2 仅 LF MIMO | `tests/pipeline_tests.rs::test2_lf_mimo_only_spatial_and_crossover`、`src/lf_mimo.rs` 单测 | 7×7 LF 分支（含 Sub）误差/空间 std 改善；交越分支不被破坏；增益上限 |
| Test 3 仅 HF 校准 | `tests/pipeline_tests.rs::test3_hf_only_and_phase_families`、`src/hf_cal.rs` 单测 | 仅 6 只卫星 HF 求解；平均幅度/参考位/逐位置改善；Mixed/Linear/MinPhase/PEQ；增益上限 |
| Test 4 联合优化 | `tests/pipeline_tests.rs::test4_joint_pipeline_stages_and_comparison`、`src/joint.rs` 单测 | 四方案（原始/仅 LF/LF+HF/联合）；J 不升；目标延迟；cap；LF 7×7 / HF 6 路；Sub HF 贡献恒 0 |
| 方案测试 1–4 | 同上 | 纯 LR4、仅 LF、仅 HF、完整联合四方案均覆盖 |
| Plan 结构与 roundtrip | `src/export.rs::plan_roundtrips_and_has_expected_structure` | ABI v3 版本字段=3；13 lane；folds=13；crossover=13；matrix 7×13；主带 δ@255 仅 6 卫星（Sub 行无 δ）；band 仅 LF 列 0..6 且含 (6,6)；routing [0..5,7]；post_fir None |
| Plan PEQ / 设备槽位 / 非法配置 | `src/export.rs` 单测 | PEQ fold IIR 段（6 卫星）；部署传入 `input_channels/fold_src`；超界/缺项被拒 |
| Sub 无 HF 贡献 / T_sub 分摊 | `src/model.rs::sub_input_has_t_sub_target_no_hf_branch`、`src/sim.rs::f412_targets_split_sub_only_lf`、Test4 | 卫星目标 T/T_LF；Sub 系统与 LF 分支目标均为 T·C_LP；Sub `hf` 贡献=0；HfSolution 路数必须等于 n_hf |
| sim 4.1.2 可复现 | `src/sim.rs` 单测 | 默认 7ch/6HF/5pos；相同 seed 逐 bit 一致；不同 seed 小幅扰动；Sub 高频低通；旧 5 声道兼容；坏维度报错 |
| 时域多速率链 | `tests/pipeline_tests.rs::test_time_domain_multirate_chain_alignment_and_reconstruction` | 真实 `RationalResampler` 48k→3k→W_LF→48k 与 HF 支路（含 255 对齐）→ plant IR；总峰 1279±4；带内重建误差 |
| 指标/目标/权重 | `src/metrics.rs`、`src/model.rs`、`tests/pipeline_tests.rs::test_config_weights_and_target_split` | 权重软过渡/交越 ×2；目标分摊和=T；基线指标合理；Sub 只进 ≤250 Hz 指标 |
| HF 混合相位支路（实验） | `tests/hf_mixed_phase_branch.rs`（2 passed, 1 ignored）+ `src/hf_mixed_phase.rs` 单测 | 质量档/相位策略、系统目标延迟对齐、与 ABI v3 fold FIR 的衔接；ignored 为真实 IR/耗时实验，默认不进快速门禁 |

## 9. 复现与 demo

```powershell
cd C:\WorkSpace\Audio\khaen
cargo fmt -p khaen-dualrate-cal
cargo clippy -p khaen-dualrate-cal --offline --all-targets -- -D warnings
cargo test -p khaen-dualrate-cal --offline
cargo build -p khaen-dualrate-cal --offline --example dualrate_demo
cargo run -p khaen-dualrate-cal --offline --example dualrate_demo -- --out <dir>
```

demo 默认：4.1.2 7 声道/5 位置；保留参数 `--hf-mode fir|peq`、`--hf-phase mixed|linear|minphase`、`--joint-rounds`、`--no-phase-compare`、`--plan/--no-plan`、`--in-channels`、`--fold-src`、`--block-size`、`--out`、`--seed`；输出 `report.md`、`result.json`、`filters.json`、`dualrate.plan`（ABI v3）与 8 张 SVG。报告区分 6 只卫星 HF（6 路）与 Sub 只 LF（T_sub=T·C_LP，无 HF 目标），并注明 `post_fir=None`、13 lane、`content.in_channels`/`fold_src`。

**HF 混合相位实验入口（可选，默认关闭）**：`--hf-mixed-phase` 用 `hf_mixed_phase` 设计核替换 HF 支路；相关实验参数 `--hf-mixed-phase-profile low|standard|high`（1024/2048/4096 taps，质量档不是系统延迟档）、`--hf-mixed-phase-robust`（多位置稳健目标 + 绝对增益缩放）、`--hf-mixed-phase-multi`/`--hf-mixed-phase-multi-align`（旧的多位置平均实验，默认关）、`--hf-mixed-phase-band-lo`、`--hf-mixed-phase-low-cap-db`、`--hf-mixed-phase-policy zero|budget|minphase`（诊断，默认 zero）、`--hf-mixed-phase-budget-frac`/`--hf-mixed-phase-budget-frac-lo`。**默认/生产候选仍是联合 HF（`hf_cal`）**：HF 混合相位稳健高档仅在合成 5 位置把 HF/Full 追到接近联合解；单点平直/多位置平均仍明显不足，真实多位置与真实 LF 解联合 NOT_RUN；旧 `budget`/`minphase` 诊断不改善交越，不要当默认。详见 HANDOFF `20261216-khaen-t403-branch-fir/`、`20261217-khaen-t403-robust-target/`。

设备槽位示例（仅示意传参，槽位由部署侧决定）：
```powershell
cargo run -p khaen-dualrate-cal --offline --example dualrate_demo -- --out <dir> --in-channels <N> --fold-src <s0,s1,s2,s3,s4,s5,s6> --block-size 128 --no-phase-compare
```

## 10. 限制与边界

- 仿真 plant 为线性时不变、远场单延迟近似（同一扬声器到各位置共用直达延迟），真实房间的跨位置 HF 相位差不可控；稳健 HF 目标（功率平均幅度 + 参考位相位）因此不追求逐位置 HF 复相位对齐，逐位置 HF 复误差包含物理下限。
- 合成 Sub plant 仅为 2 阶 250 Hz 低通 + 模态/直达的简化模型，不代表真实低音炮与房间耦合；真实房间需实测 plant。
- Linear 相位族的目标延迟与 `target_delay=1024` 有固定失配（线性相位峰在 (taps−1)/2）；Mixed 相位族同时满足幅度/相位/延迟，默认推荐。
- plan 的 `estimated_latency_samples` 不含 HF fold FIR 延迟（A/V 对齐以模型 target_delay+255 为准，设备端需实测确认）。
- 本 crate 不改引擎、不改 host/core/plan-builder、不引入 ABI v4/post_fir、不使用固定设备槽位映射；自 2026-12-17 起依赖 `khaen-designer::mixed_phase` 作为**可选实验** HF 设计核（默认关，默认仍联合 HF `hf_cal`），不改 designer 算法。
- **HF 混合相位实验支路（`--hf-mixed-phase`）的边界**：只接 demo/CLI；daemon model/apply 未接；真实多位置、真实 LF 解联合 NOT_RUN；稳健档是合成 5 位置预测，不能当实测；单参考/旧多位置平均/`budget`/`minphase` 模式有明确退化，不能替代默认联合 HF。
- **HF 模式算力/精度离线对照（合成仿真 + Windows `plan_bench`，非 N150 实测）**：`--hf-mode peq`（10 段/卫星）b128 plan 281,774 B / p50 179.7 µs（6.7% 块预算）vs 默认 Mixed FIR 317,438 B / 916.5 µs（34.4%，PEQ ≈1/5.1 算力）；但 PEQ 仿真最终 HF 参考位 +3.39 dB、相位误差 103.9°、J=2.1364，远差于 Mixed FIR（−20.76 dB / 0.9° / 0.0124），**不能替代默认**。N150 PEQ 实测、缩短 FIR taps / PEQ+FIR / 多核均 NOT_RUN/待拍板（见 HANDOFF REPORT §16、`evidence/demo-412-peq-b128/`）。

## 11. NOT_RUN（未验证项）

- **真实房间/UMIK 声学测量**：NOT_RUN（无真实 4.1.2 测量数据；本 crate 仅有合成 plant 离线仿真）。
- **HF 混合相位实验支路（`--hf-mixed-phase`）**：demo/CLI 与单测/集成/ignored 真实 IR 测试已接；但真实多位置测量、真实 LF MIMO 解联合、daemon/model/apply 均 NOT_RUN；默认仍联合 HF（`hf_cal`）。
- **真实设备端到端播放/录制 SINAD/THD/延迟实测**：NOT_RUN（不接触设备声学测量）。
- **设备侧 rt-host 准入与运行**：**已实测（lead，2026-12-16 15:07–15:08，N150 standalone muted，block 128，24 s）**。22in 测试 plan（`--in-channels 22 --fold-src 3,4,5,6,7,8,9`；fold 3..9 仅作 8ch 合成流的负载夹具，不是 4.1.2 生产槽位映射）sha256 `5077DEEE…`、graph `8666762c…`、延迟 1071；preflight OK 后 applied v1：**374.98–375.03 blocks/s、mean 2666.0–2666.3 µs、max 3069–3079 µs、over4ms=0、xruns=0、underrun=0、stall=0、realerr=0、muted=True**；CPU **79.5% 单核**（旧 5ch b128 为 64.5%，+15pt；单线程余量约 20%）。测后生产已恢复（active、muted=True、xruns=0、graph 6435004b…）。详见 HANDOFF `20261216-dualrate-cal/REPORT.md` §14 与 `evidence/demo-412-device22/`。本机 host `plan_admit` / `plan_probe` 对 **block 256** 与 **block 128** 均通过（7×13、317438 B、4 段、ABI v3、准入通过、延迟 1071）；本机 release `plan_bench`：block 256 p50 1898.5 µs（35.6%）/ block 128 p50 927.6 µs（34.8%，max 1564.9 µs = 58.7%），为 Windows 离线估计。**长期 soak 已补（2026-12-17 0.2.56，见本节末更新）**。
- **生产 daemon `/api/plan/upload` 与项目 apply 链路**：NOT_RUN（daemon :80 API 返回 401；部署环境缺登录口令，未绕过；本轮仅 standalone muted，未改生产配置）。
- **真实 4.1.2 房间的 Sub 分频/目标参数调优、真实 5 位置声学测量**：NOT_RUN（UMIK 固定在 MA1；现有真实工程仅单点 IR，需现场移动麦；测量链绕过已应用 plan 的 rt-host 图，不能直接验证应用后声学）。block 64 + periods=2 已于 0.2.56 短测，见本节末更新。**block 64（periods=4）已短测（lead，15:19，24 s，standalone muted）**：22in 测试 plan sha256 `690A94A8…`、graph `8117ed12…`、延迟 1071；749.94–749.95 blocks/s、mean 1333.0 µs、max 1997–2030 µs、over4ms=0、xruns=0、underrun=0、stall=0、realerr=0；CPU **79.4% 单核**（与 b128 的 79.5% 基本同总负载）。证据 HANDOFF REPORT §15 与 `evidence/demo-412-device64/`。
- **设备槽位映射 / 4.1.2 内容来源**：不在本 crate 范围；本 crate 只定义 7 内容输入，实际槽位由部署侧传入。2026-12-17 只读核对 N150 生产 `model.json`（v213）：4.1.2 是**输出/校准布局**（DAC 0,1,2,3,4,5,7 → L,R,Ls,Rs,Tfl,Tfr,Sub，与 `KHAEN_CAL_LAYOUT=4.1.2`/`KHAEN_CAL_CHANNELS=0,1,2,3,4,5,7` 一致）；但当前生产 `content_channels` 是 NSP 5.1.2 8ch + Zidoo 2ch（16 路），**没有 7ch 4.1.2 内容流**。2026-12-17 设备测试的 `fold_src=3..9` 只是 8ch 合成流的负载夹具，不是生产内容映射；4.1.2 内容来源与映射仍 NOT_RUN（详见 HANDOFF REPORT §19）。
- **2026-12-17 0.2.56 更新（取代上文对应的 NOT_RUN 说法）**：
  - N150 0.2.56 fast-FIR 后 b128 **190 s 长稳**（37×5 s 窗，muted standalone + 本机 8ch/1000 pps RTP；测试 plan 同上，sha `5077DEEE…`）：374.98–375.49 blocks/s、mean 2664.6–2665.2 µs、max 3018.4–3180.9 µs、over4ms=0、xruns=0、underrun=0、stall=0；block 线程 **≈48.9% 单核**（较 12-16 旧运行件 79.5% 降约 30pt；与此前长稳报告 49.1% 一致）。见 HANDOFF REPORT §16。
  - **block 64 + periods=2** 短测：hw period_size 64 / buffer_size 128；749.94–750.02 blocks/s、mean 1331.6–1331.8 µs、max 2021–2917 µs、over4ms=0、xruns/stall=0、CPU **≈50.2% 单核**。见 REPORT §17。
  - **仍未做**：真实 5 位置声学测量（UMIK 固定在 MA1，现有真实工程仅单点 IR，需现场移动麦；测量链绕过已应用 plan 图）；生产 daemon `/api/plan/upload`/项目 apply（401 缺登录口令，未绕过）；真实 4.1.2 输入映射（`fold_src 3..9` 仍仅负载夹具）。

## 12. 参考

- 计划/设计背景：工作区 `HANDOFF/` 目录（由 lead 统一维护；本 crate 不写 HANDOFF）。
- ABI 契约：`docs/CONTRACTS.md`（ABI v3 结构）；本 crate 只消费 `khaen_core::plan`，不改契约。
