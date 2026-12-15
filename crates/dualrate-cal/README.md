# khaen-dualrate-cal —— 双采样率低频 MIMO + 全频段联合校准（离线设计）

本 crate 把 khaen 的“低频 MIMO + 高频常规校准”从单一位置/预算最大化的设计，升级为
**多测量位置、复数幅相统一建模、LR4 分频器进入求解器、交越区联合优化**的离线设计系统，
并导出实时 DSP 可直接执行的系数包（JSON + 可选 ABI v3 `.plan`）。

> 状态：离线设计/仿真 + 自动化测试；`.plan` 已通过 `khaen-host --example plan_admit` 准入与 `plan_probe` 结构探测。
> **设备侧**：设备版 plan（22 输入通道 / fold src 3..7 / block 128）已由 peer/lead 在 N150 上 standalone（muted，生产 22in/22out 环境）
> **实测跑通**（374.98 blocks/s、xruns=0、延迟 959、CPU 增量 ≈48.5% 单核）；真实房间声学测量、生产 daemon apply、4+1 通道、block 64 仍为 NOT_RUN。
> 详见 `HANDOFF\20261216-dualrate-cal\REPORT.md` §10。
> 默认案例：`cargo run -p khaen-dualrate-cal --release --example dualrate_demo -- --out <dir>`
> 产物（report.md / result.json / filters.json / dualrate.plan / 8 张 SVG）见
> `C:\WorkSpace\Audio\HANDOFF\20261216-dualrate-cal\evidence\demo\`。

## 1. 与现有架构的冲突 / 差距与最小修改方案

| 现状 | 与本方案的冲突/差距 | 最小修改方案（本 crate 已做的 vs 需后续的） |
|---|---|---|
| `crates/mimo-joint`：单点（或单目标）预算分配，目标是 EDC/电平，无多位置空间项；`crates/modal-design` 有 CGLS 但面向模态/单点 | 本方案要求多位置、逐位置/逐频权重、空间方差项、复数目标与 LR4 补偿 | **不改旧 crate**：新 crate 实现多位置 LF CGLS（`lf_mimo.rs`）；旧 `mimo-joint` 可继续服务原 bench/plan 场景 |
| 生产校准只有 IIR PEQ（58 段），无 per-lane 混合相位 FIR 设计入口（`designer::corrected` 已标记 OBSOLETE） | HF 校准需要混合/线性/最小相位 FIR 与 PEQ 两种可选；需要复数多位置目标拟合 | 新 crate 提供 `hf_cal.rs`（Mixed/Linear/MinPhase/PEQ 四模式）与统一的目标/权重模型；后续若上生产，只需把 `HfSolution` 接到校准产物/apply 链路 |
| ABI v3 没有“matrix 之后逐 DAC FIR”槽位 | HF 校准 FIR 必须放在 HF 支路（分频前）才能实现 `H·(C_LP W_LF + C_HP W_HF)` 的统一模型 | `.plan` 导出把 `W_HF` 放进 **HF lane 的 fold FIR**（或 PEQ IIR 段），LR4 放进 **crossover 段**（每 lane 2 个 biquad），`W_LF` 放进 **matrix 低频带**（16× 抽取/插值）；不需要改 ABI/引擎（遵循现有引擎对 fold FIR/IIR、crossover IIR、matrix band 的支持） |
| 现有 plan 对齐经验：主带 δ@L_hf 补偿低频带重采样延迟 | 本方案滤波器 W_LF/W_HF 已包含目标延迟与 LR4/plant 相位补偿；plan 链会再给两支路各加同一延迟 255 | `.plan` 取 `L_hf = 255`（= 重采样器两侧群延迟），使 `plan 响应 = 模型响应·e^{-jω·255}`；LF/HF 相对对齐不变（推导见 §5/§6）。**不改引擎** |
| 现有 plan 的 content 输入映射固定为“5 通道源 / fold src 0..4” | N150 生产引擎 `input_channels=22`，NSP 前 5 路在 slots 3..7 | `PlanExportOptions{input_channels, fold_src}` → demo 参数 `--in-channels 22 --fold-src 3,4,5,6,7`；生成的设备版 plan 已在 `evidence/demo-device/`，`plan_admit` 通过、`plan_probe` 显示源 3..7 正确落到 DAC0/1/2/3/7。也可用 `khaen-host --example plan_remap_content` 对已有 plan 做同语义重映射（peer 已提供） |
| `crates/calibration` 的 `plant.rs` 是单位置/多麦克风结构（`H[mic][speaker][freq]`），`crossover.rs` 有 LR4 定义 | 本 crate 的 `PlantSet` 是位置优先 `positions[p].h[s][k]`，并直接接 48 kHz 设计网格；未复用 calibration 的 plant 结构以避免耦合 | `model.rs` 的 `PlantSet` 可直接由现有测量（多位置复频响）构造；`crossover.rs` 与 calibration 的 LR4 定义一致（同一 RBJ 2 阶 Butterworth ×2，fc 处 −6 dB） |
| 真实系统是 4 卫星 + 1 低音炮（5 路），低音炮无高频 | 本 crate 的 HF 校准按扬声器对角（输入 i → 扬声器 i）；模拟案例假定 5 只全频扬声器 | 模型 `targets[i][p][k]` 支持逐输入目标：低音炮输入通道的 HF 目标设为 0，HF 校准仅对卫星通道生效；LF MIMO 仍 5×5 全耦合。上真机前按实际通道重算 HF 目标即可（`joint.rs` 已支持逐输入残差目标） |
| `mimo-joint` 的 3 kHz 域/矩阵带设计与本 crate 的频率网格口径 | 本 crate 用统一 48 kHz 设计网格 `nfft=16384`，3 kHz 域 FFT 长度 `nfft/16=1024`，两者 Δf 相同（2.93 Hz）→ 3 kHz 响应 bin k 与 48 kHz bin k 对齐（0–1500 Hz） | 无需改旧 crate；这是本 crate 内部的数学对齐约定（`model.rs`） |
| 模拟 plant 的座位间 HF 相位是否相干未定 | 若每个座位独立随机 HF 相位，逐扬声器 FIR 无法同时对齐所有座位，逐位置 HF 复误差会主导目标函数并导致过拟合 | 模拟采用**远场单延迟近似**（同一扬声器对所有座位共用直达延迟，幅度仍按位置距离）→ HF 多位置相位相干；同时 HF 目标函数取**稳健目标**（见 §2/§4.3），真实房间相位不相干时也不会追求不可控的逐座位复相位 |

## 2. 信号链与统一模型

```text
x[n] ─┬─ LR4 LP@fc ─→ 16× 抽取（3 kHz）─→ W_LF[s,i]（S×I FIR）─→ 16× 插值 ─→ 48 kHz ─┐
      └─ LR4 HP@fc ─→ 48 kHz ─────────→ W_HF[s]（S 路 FIR 或 PEQ）─────────────────────┴→ y = y_LF + y_HF
```

多位置 m、内容输入 i、频率 f 的统一复数模型：

```text
H_total,m,i(f) = Σ_s H_m,s(f) · [ C_LP(f)·W_LF[s,i](f) + C_HP(f)·W_HF[s,i](f) ]
```

- 同一扬声器/位置直接使用同一实际声学路径 `H`（LF/HF 不各自独立测量）；
- 交叉耦合（扬声器间通过房间模态）由 `Σ_s H_m,s·W_LF[s,i]` 表达；HF 校准为逐扬声器对角 `W_HF[i]`；
- `C_LP / C_HP` 为 LR4 低通/高通数字 biquad 的复响应（fc 处各 −6.02 dB、同相；和为全通，幅度 1）；
- 目标曲线 `T(f)` = 幅度 dB + 整体延迟 `target_delay`（`T = 10^(gain_db/20)·e^{-jω·target_delay}`）。

### 目标分摊（关键）

```text
T_LF(f) = T(f)·C_LP(f) / (C_LP(f)+C_HP(f))
T_HF(f) = T(f)·C_HP(f) / (C_LP(f)+C_HP(f))
T_LF + T_HF = T      （C_LP + C_HP 为全通）
```

- 两分支目标之和恒为 T；LF 解 `C_LP·Σ H W_LF ≈ T_LF` 等价于要求 LF 分支在交越区贡献 `T_LF`（含 LR4 的 −6 dB 与相位），**不会**在 200 Hz 叠出 +6 dB；
- 200 Hz 处 `T_LF = T_HF = 0.5·T`（各 −6 dB），两分支同相相加为 T；
- `W_LF` 与 `W_HF` 因此都自然带上 LR4 全通相位的逆（“求解器连着 LR4 一起考虑”）。

### 统一目标函数（最终定义）

```text
J = J_target + μ·J_spatial
J_target = J_mag + J_phase
J_mag    = Σ_{p,i,k} wp·wj[k]·( |ȳ_i[k]| − |T[k]| )² / Σ wp·wj[k]·|T[k]|²
J_phase  = Σ_{i,k} wi·wj[k]·| H_total[p_ref][i][k] − T[k] |² / Σ wp·wj[k]·|T[k]|²
J_spatial= Σ_{p,i,k} wp·ws[k]·| H_total[p][i][k] − ȳ_i[k] |² / Σ wp·wj[k]·|T[k]|²
ȳ_i[k]   = Σ_p wp·H_total[p][i][k] / Σ_p wp      （位置加权平均；|ȳ_i| 进入 J_mag）
```

- `wp`：位置权重（归一化）；`p_ref`：参考位（最大位置权重，默认皇帝位）；`wi`：输入权重（默认均 1）；
- `wj`：联合频率权重（25–150 Hz：1；**150–250 Hz 交越区升到 2.0**；>250 Hz：1；<10 Hz/>18 kHz 余弦衰减）；
- `ws`：联合空间权重（25–150 Hz 为 1，150→300 Hz 余弦降 0）；`μ = joint_spatial_weight`（默认 0.6）；
- 正则化 `λ`（Tikhonov，`reg` 默认 0.01）在各分支求解器内按有效算子增益归一化；
- **为什么这样定义**：HF 处座位间路径差可能 > λ/4，逐扬声器 HF 滤波器无法同时对齐所有座位的 HF 相位；把逐位置复误差直接放进 `J` 会被不可控量主导。`J_mag` 约束全位置目标曲线，`J_phase` 约束听音位相位/延迟/交越，`J_spatial` 约束 LF 空间一致性。
- 是否平坦**不是**唯一判据：同时看四频带复数误差、幅度偏差、相位误差、跨位置 std、群延迟与增益上限。

## 3. 模块结构

| 模块 | 职责 | 关键 API |
|---|---|---|
| `model` | 配置、plant 集合、目标曲线、权重、滤波器解、总响应评估、目标分摊 | `DualRateConfig`、`PlantSet`、`TargetCurve`、`Weights`、`LfSolution`、`HfSolution`、`split_targets`、`total_response` |
| `crossover` | LR4 分频（RBJ 2 阶 Butterworth×2）频域/时域/群延迟；peaking biquad | `Crossover::lr4`、`responses`、`process`、`group_delay_ms`、`peaking_biquad` |
| `linalg` | rustfft 封装、实数 FIR 频域评估、实数 CGLS（支持阻尼） | `Fft`、`fir_response`、`cgls`、`CglsOptions` |
| `lf_mimo` | 多位置 LF MIMO 求解：逐输入列 CGLS + 逐位置/逐频权重 + 空间项 + 增益上限 IRLS | `solve_lf_mimo`、`LfMimoOptions`、`LfMimoResult` |
| `hf_cal` | HF 校准：Mixed（直接残差）/Linear/MinPhase 三种 FIR 相位族 + PEQ（10 段贪心 peaking） | `solve_hf_cal`、`HfCalOptions`、`HfCalResult` |
| `joint` | 四阶段联合优化、稳健 HF 目标、统一目标 J、分支指标 | `run_joint_calibration`、`JointOptions`、`JointResult`、`robust_hf_targets`、`solve_hf_only`、`branch_metrics`、`objective_from_total` |
| `metrics` | 四频带指标：逐位置/参考位复误差、平均幅度偏差、逐位置幅度偏差、相位误差、空间 std、群延迟；Markdown 表 | `evaluate_system`、`evaluate_band`、`metrics_table`、`reference_position`、`unwrap_phase` |
| `sim` | 可复现合成案例：5 扬声器 × 5 位置（直达 + 5 个低频模态 + 扬声器染色；远场单延迟近似；1.8× 尺度） | `synthetic_plants`、`synthetic_target`、`SimSpec`、`SimTruth` |
| `verify` | Test 1 纯 LR4 验证（频域 + 真实 `RationalResampler` 时域抗混叠） | `lr4_report`、`decimate_interpolate` |
| `plot` | 纯 Rust SVG 折线图（线性/对数轴、图例、裁剪、抽稀） | `line_plot_svg`、`write_svg`、`Series`、`PlotOptions` |
| `export` | JSON 滤波器包 + ABI v3 `.plan` 构造/编码；对齐与计算量估计；输入槽位/设备映射 | `build_filter_package`、`build_plan`、`write_filter_package`、`write_plan`、`PlanExportOptions` |

## 4. 关键算法

### 4.1 频率网格对齐（3 kHz ↔ 48 kHz）

设计网格：`nfft = 16384` @48 kHz（Δf = 2.9297 Hz，bins 0..=8192）。
3 kHz 域 FFT 长度 `M = nfft/16 = 1024`（Δf = 3000/1024 = 2.9297 Hz，bins 0..=512 即 0–1500 Hz）。
因此：`W_LF`（3 kHz 抽头，补零到 1024）的 rfft 第 k bin 与 48 kHz 网格第 k bin 频率**完全相同**（k ≤ 512）；
更高 bin 记 0（3 kHz 域不可表示，且 LR4 LP 在 1.5 kHz 处 ≤ −70 dB）。默认 `lf_taps = 512 ≤ 1024`。

### 4.2 LF MIMO（`lf_mimo.rs`）

- 每个输入列 `i` 独立：未知 `x = [W_LF[0..S][i][0..T]] ∈ R^{S·T}`；
- `W_s[k] = rfft(x_s)`（M 点），`y_p[k] = C_LP[k]·Σ_s H[p][s][k]·W_s[k]`；
- 目标残差 `sqrt(wp·wf[k])·(T_LF[i][p][k] − y_p[k])`；空间残差 `sqrt(μ·wp·wsp[k])·(y_p[k] − ȳ[k])`；
- 用实数 CGLS 解 `min ||A x − b||² + λ||x||²`（`linalg::cgls`）；伴随用 rfft 的对偶恒等式 `adj_x = M·Re(IFFT_M(G_pad))`，测试用点积 `<Ax,r>=<x,A^T r>` 校验；
- 只计算活跃 bin（权重非零且 ≤ M/2）；
- 正则尺度 `λ = reg · mean_{k: wf>0}( wf[k]·|C_LP[k]|²·mean_p Σ_s |H[p][s][k]|² ) · M`（M 补偿 FFT 未归一化）；
- **最大增益上限**：CGLS 后评估 cap_band（默认 20–1400 Hz）内 `|W_s[k]|`，超限 bin 加惩罚行 `sqrt(λg[k])·W_s[k]≈0`（IRLS 外周 `gain_rounds` 轮），最终 `max_gain_db ≤ 上限 + 0.2 dB`，否则报错（不静默违反）。

### 4.3 HF 校准与稳健目标（`hf_cal.rs` + `joint::robust_hf_targets`）

**稳健 HF 目标**（阶段 2 与阶段 4 的 HF 更新共用）：对扬声器 s、频点 k，先由残差目标 `T_total − LF_contrib[p][s]` 求各位置理想滤波器
`W_ideal_p = (T_total − LF_contrib[p]) / (C_HP·H[p][s])`，然后取
`|W_t| = min( sqrt(Σ_p wp·|W_ideal_p|²), cap )`（位置加权功率平均幅度），
`arg W_t = arg W_ideal[p_ref]`（参考位相位）；最后喂给 HF 求解器 `targets'[s][p][k] = a_p[k]·W_t[k]`（`a_p = C_HP·H[p][s]`）。
含义：所有位置按同一目标滤波器 `W_t` 拟合，幅度由位置加权平均决定（目标曲线），相位由参考位/主听位决定（延迟与交越协调）；避免逐位置复数平均在相位不相干场景下的过拟合（逐座位幅度被拉平/深谷）。

HF 求解器四种模式共用 `targets`/权重/上限：
- **FIR Mixed（默认）**：直接对残差 `targets − C_HP·H·W` 做加权多位置 CGLS（逐位置权重、逐频权重、Tikhonov、增益上限 IRLS）。`W_t` 的相位即参考位相位（含目标延迟与分频相位补偿）。
- **FIR Linear**：以 `W_t` 幅度 + 线性相位 `e^{-jω·(taps−1)/2}` 为目标，加权复数 LS 拟合后强制对称化；峰值在 (taps−1)/2。
- **FIR MinPhase**：`|W_t|` 经实倒谱法得最小相位复目标，再 LS 拟合 FIR；能量前倾、几乎不增加延迟。
- **PEQ**：用 `peq_bands`（默认 10）段 peaking biquad 的 dB 域贪心+坐标下降拟合 `|W_t|`；`HfSolution{mode: Peq, phase: MinPhase}`。
- 三种 FIR 相位族与 PEQ 共享同一 `targets`/权重/上限；**都检查 cap_band 内 `|W|` 上限**。
- 同一稳健目标下，四模式拟合的幅度几乎相同（HF 平均幅度偏差 0.48–0.73 dB），差别只在相位/延迟：Mixed 参考位复误差 −27.1 dB；Linear 目标延迟 ≈22.5 ms 与 21.33 ms 失配（+1.2 ms）；MinPhase/PEQ 无附加延迟、相位失配 ~104°。

### 4.4 四阶段联合优化（`joint.rs`）

0. **基线**：`W_LF=I`、`W_HF=I` → 总响应 `H·(C_LP+C_HP)`（LR4 全通）；
1. **LF MIMO 初始**：目标 `T_LF`、LF 权重（25–150 Hz 为主，150→260 余弦降 0）、LF 空间项 μ=0.8、增益上限；HF 保持 identity；
2. **HF 校准**：稳健目标（`T_total − LF 支路贡献` → 功率平均幅度 + 参考位相位），HF 权重（<80 Hz 0，80→300 余弦升到 1，软过渡不硬切 200 Hz）；
3. **全系统评估**：统一 `J` 分量 + 四频带指标（LF / 交越 150–250 / HF / Full）；
4. **联合调整**（块坐标下降，`joint_rounds` 默认 2）：
   - LF 更新：目标 = `T_total − HF 支路当前贡献`；权重 = 联合权重（交越 150–250 ×2，空间项 μ=0.6 保护 LF 空间结果）；
   - 线搜索 `α∈{0,0.25,0.5,0.75,1}`：`W_LF ← (1−α)·旧 + α·新`，取使统一 `J` 最小者（限制对 LF 空间/目标的破坏）；
   - HF 更新：稳健目标由 `T_total − LF 支路当前贡献` 构造；联合权重；线搜索混合（PEQ 只在 α∈{0,1} 取）；
   - 每轮记录指标、`α`、增益与耗时。

## 5. 速率转换、执行与对齐

- 降采样：48 kHz → LR4 LP（主抗混叠，1.5 kHz 处 ≤ −70 dB）→ `RationalResampler(16,1,16,0.9)` 抽取到 3 kHz；
- 3 kHz 域：`W_LF` 512 抽头/格，S×I 全 MIMO；
- 升采样：`RationalResampler(1,16,16,0.9)` 插值回 48 kHz；
- **不是零插值/重复抽头**：引擎矩阵带的 `MatrixBand{decimation:16, interpolation:16}` 就是“抽取器 + 3 kHz 域 FIR + 插值器”，`W_LF` 原样作为 3 kHz 域系数；
- HF 支路：`W_HF`（48 kHz FIR/PEQ）→ LR4 HP → 主带 δ@255；
- 对齐（模型侧）：`W_LF`/`W_HF` 都针对同一个 `T = e^{-jω·target_delay}` 设计，并各自吸收 `C_LP`/`C_HP` 与 plant 延迟；所以两分支在麦克风处的到达时间一致（≈ `target_delay` = 1024 样本），无需额外延迟差；
- 对齐（plan 侧）：两条支路各加同一延迟 `L_hf = 255`（重采样器两侧群延迟 = P×F−1 = 255；HF 主带 δ@255），所以 `plan 响应 = 模型响应·e^{-jω·255}`，相对对齐不变；
- 引擎 `estimated_latency_samples()` 只含 crossover FIR + matrix 段：`max(L_hf, 255 + peak_tap(W_LF)·16)`（与 `host::graph::matrix::latency_samples` 同口径：跨所有格子取最慢到达的主抽头）。本演示 `W_LF` 主抽头 44 → **959 样本**，与 `plan_admit` 输出一致；`W_HF` 主抽头 758 不在该口径内（A/V 对齐以模型 `target_delay+255 = 1279` 为准）。
- 时域验证（集成测试，真实 `RationalResampler`）：总脉冲峰值 **1279** = target_delay 1024 + 255（与期望完全一致），LF 支路峰 1290、HF 支路峰 1279；20 Hz–16 kHz 带内重建误差 **−32.7 dB**（基线 +2.7 dB），20 Hz–20 kHz 为 −20.3 dB。

## 6. 导出

### 6.1 `filters.json`（`FilterPackage`）

`format = "khaen-dualrate-cal.filters.v1"`；字段：`config`、`crossover`（LP/HP 各 2 个 biquad）、`lf`（taps + `filters[S][I][taps]` 3 kHz 域）、`hf`（mode/phase + FIR taps 或 PEQ 段）、`target`、`weights`、`alignment`、`dsp_cost`、`notes`。本演示约 1.34 MB。

### 6.2 ABI v3 `.plan`（`build_plan`，5 扬声器默认）

```text
content:   输入 i → lane i（LF，无滤波）；输入 i → lane S+i（HF，fold FIR = W_HF[i] 或 fold IIR = PEQ 段）
           content.in_channels = S（默认 5）或设备值（N150：22）；fold src 默认 0..S（设备：3..7）
crossover: lane i = LR4 LP（2 biquad）；lane S+i = LR4 HP（2 biquad）
matrix:    rows=S, cols=2S；主带（全速率）δ@255 在 (j, S+j)；低频带 16×/16×，列 0..S-1 放 W_LF[s][i]（3 kHz taps），列 S..2S-1 为 0
routing:   lane j → DAC（默认 [0,1,2,3,7]）；block_size 默认 256，dac_channels 22
```

默认 `S=5, lf_taps=512, hf_taps=1536`：主带 5×10×256 = 12,800 系数 + 低频带 5×10×512 = 25,600 系数 + crossover 20 biquad×5 = 100 → **38,500 系数**；plan **185,154 B**；`plan_admit` 延迟 **959 样本**、常驻 0.37 MiB、准入**通过**；`plan_probe` 确认：源 0..4 各自只主驱动 DAC0/1/2/3/7（峰 921–1023，E 0.56–1.44），串扰 E≤0.002；源 5..9 同理驱动同一 DAC（HF 支路）。`--block-size` 只改 `content.block_size`（系数/路由/大小不变）。

**block_size 与设备 env**：N150 rt-host env 为 `BLOCK_FRAMES=128`，而本 crate 默认 `block_size=256`。设备版请直接加 `--block-size 128`（与 `plan_set_block` 的 128 副本逐字节相同，sha256 `6b62a80f…`；peer 在 N150 实测的正是该字节流）。`plan_probe` 现支持 `--block-frames N`（host commit 4c64604）；对 b128 plan 用 `--block-frames 128` 探测通过：输入槽 3..7 分别驱动 DAC0/1/2/3/7（主峰 921–1023 样本），lanes 8/9 全零，其余 DAC 仅 ~0.001 量级串扰（低频带/HF fold 泄漏）；见 `evidence/demo-device/plan_probe.txt`。

**设备版导出**（N150 生产：`input_channels=22`，NSP 8ch→slots 3..10，本方案取 NSP 前 5 路 slots 3..7；block 128）：
```powershell
cargo run -p khaen-dualrate-cal --release --example dualrate_demo -- `
  --out <dir> --in-channels 22 --fold-src 3,4,5,6,7 --block-size 128 --no-phase-compare
```
产物在 `evidence/demo-device/dualrate.plan`（185,154 B，b128，sha256 `6b62a80f…`，与 `plan_set_block` 的 128 副本逐字节相同；准入通过，延迟 959；`plan_probe`（b256 同系数）显示输入源 3..7 驱动 DAC0/1/2/3/7，源 0..2 为 0）；与默认 plan 仅 content/fold src/block_size 不同，系数/矩阵/路由一致。**N150 实测**：standalone muted、生产 22in/22out env、folds src 3..7：374.98 blocks/s、mean 2666 µs、max 3048–3079 µs、over4ms=0、xruns/underrun/stall=0、adaptive 1024 零调整；CPU 64.5% 单核（base 16.0% → 增量 ≈48.5% 单核 ≈1.29 ms/块 ≈48% 块预算）。本机 Windows release `plan_bench` p50 734.3 µs（27.5%）、max 1368.6 µs（51.3%）。→ 单线程能跑，余量约 1/3 块预算；比 phase-1 LF MIMO（增量 33%）重约 1.5×；叠加 per-lane 长 FIR / 低延迟 block 64 / 更多 lane 时多核拆分才必要。
`khaen-host --example plan_remap_content <in> <out> 22 3,4,5,6,7` 可对已有 plan 做同语义重映射（peer 提供，已用于 phase-1 plan）。

准入限制（host `admission.rs`）：plan ≤ 4 MiB、系数 ≤ 1e6、每格 taps ≤ 4096、延迟 ≤ 8192、nor/low-rate coupling 规则（低频带不受主轴耦合限制）。
**注意**：真实 4 卫星 + 1 低音炮时，低音炮 HF 通道的 `W_HF` 与目标需按“无高频”处理；上真机前跑 `plan_admit` 与 `plan_probe`。

## 7. 默认参数

| 项 | 默认值 |
|---|---|
| 采样率 fs / 分频 fc / LF 因子 | 48000 Hz / 200 Hz / 16（3 kHz） |
| 设计网格 nfft | 16384（bins 8193，Δf 2.93 Hz） |
| LF taps（3 kHz）/ HF taps（48 kHz）/ target_delay | 512 / 1536 / 1024 样本（21.33 ms） |
| 重采样器 | 每相 16 抽头，cutoff 0.9（与引擎一致）；两侧群延迟 255 |
| LF 目标权重 | 10→25 Hz 升至 1；25–150 Hz = 1；150→260 Hz 余弦降 0 |
| LF 空间权重 / μ | 10→25 升至 1；25–150 = 1；150→280 余弦降 0；μ=0.8 |
| HF 目标权重 | <80 Hz = 0；80→300 余弦升到 1；18k→20k 降 0（软，不硬切） |
| 联合权重 | 25–150 = 1；**150–250 升到 2.0**；>250 = 1；<10/ >18k 余弦衰减 |
| 联合空间权重 / μ | 25–150 = 1；150→300 降 0；μ=0.6 |
| 正则 | lf_reg = hf_reg = 0.01（相对） |
| 增益上限 | LF 24 dB（cap band 20–1400 Hz）；HF 18 dB（100–20k Hz） |
| joint_rounds / CGLS 迭代 | 2 轮 / LF ≤120、HF ≤100；容差 1e-4；增益外周 4 轮 |
| 模拟案例 | 5 扬声器 × 5 位置，seed=20261216；plant 1.8× 尺度；5 个模态 34.5–91 Hz（Q 7–8.5）；染色 ±3–5 dB；**远场单延迟**（同一扬声器对各位置共用直达延迟，幅度按距离）；位置权重 1.0/0.7/0.7/0.6/0.6 |

## 8. 默认案例结果摘要（仿真预测；完整表见 HANDOFF `evidence/demo/report.md`）

| 方案 | LF 逐位置 (dB) | 交越逐位置 (dB) | HF 逐位置 (dB) | HF 参考位 (dB) | HF 平均幅度偏差 (dB) | Full 逐位置 (dB) | Full 参考位 (dB) | J_total |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 原始（未校准） | 5.04 | 3.22 | 3.58 | 3.46 | 1.94 | 3.59 | 3.47 | 2.2470 |
| 仅 LF MIMO | -15.31 | -1.81 | 3.57 | 3.45 | 1.94 | 3.52 | 3.40 | 2.2033 |
| LF MIMO + HF 校准 | -21.78 | -15.83 | -13.67 | -27.21 | 0.56 | -13.71 | -27.12 | 0.0064 |
| 联合优化（最终） | -28.59 | -19.71 | -13.68 | -27.20 | 0.56 | -13.73 | -27.23 | 0.0063 |
| 仅 HF 校准（对照） | 4.61 | -8.36 | -13.67 | -27.11 | 0.58 | -11.80 | -15.90 | 0.0320 |

- LF 空间 std：3.34 → 0.23 dB（最终）；HF 跨位置幅度 std ≈1.66 dB 不变（座椅间距离幅度差的物理下限）；
- 增益：LF 最大 −8.02 dB（上限 24 dB）；HF 最大 5.15 dB（上限 18 dB）；
- 参考位群延迟：最终 21.33–21.69 ms（目标 21.33 ms）；
- 相位族（仅 HF 校准、同一稳健目标）：Mixed 参考位 −27.1 dB / 群延迟 21.3 ms；Linear 3.1 dB / 22.5 ms；MinPhase 3.2 dB / 6.5 ms；PEQ(10 段) 3.3 dB / 6.5 ms；四者平均幅度偏差 0.48–0.73 dB；
- 设计耗时（release，本机）：~0.7 s（基线 9 ms、LF 16 ms、HF 94 ms、联合 2 轮 ~430 ms；PEQ 相位对比额外 ~1.3 s）；
- Test 1 LR4：fc 处各 −6.02 dB、全通偏差 0 dB、通带 100 Hz −0.52 dB、2–15 kHz 音调经 LR4+重采样残余 −146…−262 dB（相对仅重采样器提升 80–133 dB）；
- 时域多速率链：总峰 1279（=1024+255），LF 峰 1290、HF 峰 1279；20–16 kHz 带内重建误差 −32.7 dB（基线 +2.7 dB）；
- 计算量估算（离线估算，非实测）：LF MIMO 直接卷积 0.04 + HF FIR 0.37 + LR4 0.00 + 矩阵带 0.04 + 重采样 0.01 ≈ **0.46 GMAC/s**；状态 ≈ 82.5 KB；
- `.plan`：185,154 B、38,500 系数、准入通过、延迟 959 样本、常驻 0.37 MiB。
- **N150 设备实测（2026-12-16 01:19–01:21，standalone muted，生产 env，b128）**：374.98 blocks/s、mean 2666 µs、max 3048–3079 µs、over4ms=0、xruns=0、underrun=0、stall=0；CPU 64.5% 单核（base 16.0% → 增量 ≈48.5% 单核 ≈1.29 ms/块 ≈48% 块预算）；延迟（admission/图）959；测后恢复生产配置。这是**实时链路运行实测**，不是声学/房间实测。

## 9. 测试映射（`cargo test -p khaen-dualrate-cal --offline`：53 lib + 6 集成，全绿）

| 测试 | 位置 | 覆盖 |
|---|---|---|
| Test 1 纯 LR4 | `src/crossover.rs`、`src/verify.rs`、`tests/pipeline_tests.rs::test1_pure_lr4_chain` | fc 处 −6.02 dB/同相/和为 −1；20 Hz–20 kHz 全通偏差 <0.001 dB；200 Hz 邻域无异常；相位旋转；群延迟；时域正弦 2–15 kHz 经 LR4+重采样残余 < −55 dB 且明显优于仅重采样器 |
| Test 2 仅 LF MIMO | `tests/pipeline_tests.rs::test2_lf_mimo_only_spatial_and_crossover`、`src/lf_mimo.rs` 单测 | LF 分支误差/空间 std 改善；交越区分支与总响应不被破坏且改善；增益上限；权重/正则/伴随点积 |
| Test 3 仅 HF 校准 | `tests/pipeline_tests.rs::test3_hf_only_and_phase_families`、`src/hf_cal.rs` 单测 | HF 平均幅度偏差/参考位/逐位置复误差改善；交越改善；LF 频带基本不变；Mixed/Linear/MinPhase/PEQ 对比；对称性/最小相位能量前倾；PEQ 段数；增益上限 |
| Test 4 联合优化 | `tests/pipeline_tests.rs::test4_joint_pipeline_stages_and_comparison`、`src/joint.rs` 单测 | 四方案（原始/仅 LF/LF+HF/联合）指标单调改善；联合 J 不劣于阶段 2；J 分量；增益/群延迟 21.33 ms；HF 跨位置 std 不被破坏 |
| 时域多速率链 | `tests/pipeline_tests.rs::test_time_domain_multirate_chain_alignment_and_reconstruction` | 真实 `RationalResampler` 48k→3k→W_LF→48k 与 HF 支路（含 255 对齐）→ plant IR；总峰 1279±4、LF/HF 对齐；带内 Parseval 重建误差 < −18 dB 且优于基线 10 dB |
| 导出 | `src/export.rs` 单测 | JSON 往返；plan encode/decode/结构（folds/crossover/matrix δ@255/band 系数/routing）；PEQ 导出；设备映射（22ch/源 3..7）；非法配置拒绝 |
| 模拟/绘图 | `src/sim.rs`、`src/plot.rs` 单测 | 5×5 plant 维度/校验/确定性/基线模态与染色幅度；SVG 合法/对数轴/空数据/抽稀 |

注：`Cargo.toml` 里 `[lib] doctest = false`——文档中的公式/ASCII 图为 `text` 块，无可执行 doctest。

## 10. 复现

```powershell
cd C:\WorkSpace\Audio\khaen
cargo test -p khaen-dualrate-cal --offline
cargo run -p khaen-dualrate-cal --release --example dualrate_demo -- --out <输出目录>
cargo run -p khaen-dualrate-cal --release --example dualrate_demo -- --out <设备输出目录> --in-channels 22 --fold-src 3,4,5,6,7 --block-size 128 --no-phase-compare
cargo run -p khaen-host --offline --example plan_admit -- <输出目录>\dualrate.plan
cargo run -p khaen-host --offline --example plan_probe -- <输出目录>\dualrate.plan
cargo run -p khaen-host --offline --example plan_probe -- <设备输出目录>\dualrate.plan --block-frames 128
```

## 11. 局限 / NOT_RUN

- 算法/指标全部来自**离线仿真预测**；**未做真实房间/UMIK 声学测量**，也**未做端到端 SINAD/THD、A/V 延迟实测**（NOT_RUN）；
- 设备侧：设备版 plan（22ch/fold 3..7/b128）已在 N150 独立 rt-host 上 standalone（muted，生产 env）**实测运行**（§8/§6.2；延迟 959、xruns 0、CPU 增量 ≈48.5% 单核）；**未做**：生产 daemon 路径 apply（`/api/plan/upload`/项目 apply）、真实 4+1 通道（低音炮无高频）重算与实测、低延迟 block 64 下的 dualrate、长时间 soak（NOT_RUN）；
- 模拟 plant 假定 5 只全频扬声器、线性时不变声学、无测量噪声/非线性/时变；真实 4 卫星 + 1 低音炮需按“该通道无高频”重设 HF 目标；
- **模拟假设**：plant 1.8× 尺度；模态沿与直达声相同延迟传播；**远场单延迟近似**（同一扬声器对所有座位共用直达延迟；幅度按距离 1.3–3.2 m 变化）→ HF 相位跨座位相干。真实房间座位间路径差在 HF 处可能 > λ/4，逐扬声器 FIR 不能同时对齐所有座位；HF 稳健目标（功率平均幅度 + 参考位相位）在那种情况下仍稳健，但**逐位置 HF 复误差不会像本仿真一样低**（本仿真 −13.7 dB 含座椅间幅度差）；
- Linear 相位族目标延迟 ≈22.5 ms（(taps−1)/2 + plant 延迟 + GD_HP）与 21.33 ms 失配 → 参考位复误差 3.1 dB；若需 Linear 也精确对齐，可把 `target_delay` 调到 ≈1077 或缩短 HF taps（未改默认）；MinPhase/PEQ 无附加延迟，相位失配 ~104°；Mixed 是唯一同时满足幅度/相位/延迟的相位族；
- `.plan` 的引擎 `estimated_latency_samples` 只统计 crossover + matrix（959），HF fold FIR 延迟（W_HF 峰 758）不在其中；A/V 对齐以模型 `target_delay+255 = 1279` 为准（plan 实测/时域需在设备侧再确认）；
- `.plan` 的中频/高频折叠 FIR 使用现有 engine fold FIR 能力；未在真实 DAW/播放链上做端到端 SINAD/THD 测量；
- 计划中的 ABI v4“matrix 后逐 DAC FIR”与生产校准产物接入不在本 crate 范围（见 §1 差距表）。
