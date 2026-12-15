# 低频协同支援的电平预算分配（MIMO 5 声道）

> 实现：crates/mimo-joint/src/matrix.rs（求解）、crates/sound-lab/src/bench.rs（一条命令跑完）。本文只写为什么这样做与当前证据；实测/预测/NOT_RUN 三级严格标注。

## 1. 背景与前因

五只喇叭（ch0/1/2/3 + ch7 低音炮）同播同一份低频内容时，逐列独立设计需要 +39.3 dB 复合增益——不可实现。用户硬口径：内容按 -38 dBFS 播放，系统上限就是 38 dB（数字顶 0 dBFS）。

## 2. 问题形式

让五路同播的总响应等于参考目标（延迟脉冲）：

~~~
Sum_j H_j(f) * F[j][i](f) = g[i]*T(f) - Sum_{k in pass-through} H_k(f)*g_k[i]*D(f)
~~~

- H_j：第 j 只到麦克风的 plant（实测脉冲响应）
- F[j][i]：第 j 只对第 i 个输入通道的滤波器（矩阵 F[N_A][M]，行=执行器、列=输入通道）
- g[i]：该列整体提升量；直通通道的 H*g*D 在目标式里被固定扣除

## 3. 为什么不能逐路单独缩放（原缺陷）

旧实现解完后取所有 lane 的最大需求做一个全局系数缩放到预算（lib.rs:508/513）。后果：最差的那只决定全体，其余喇叭余量被浪费。实测上 PerLane 比 Global 好 +2.72 dB，说明浪费真实且可回收。

但等式约束决定不能事后逐路缩放（缩放任一路都会破坏等式）。

## 4. 做法：加权伪逆 + IRLS

~~~
F[j][i] ~ conj(H_j)/w_j  /  ( Sum_k |H_k|^2 / w_k )
~~~

外层对 w_j 做 IRLS，使每只峰值需求正好顶到自己的上限。
- 选择理由：不破坏等式的前提下，唯一自由度就是「哪只多出力、哪只少出力」，w_j 正是它。
- 被否掉的备选：① 全局缩放（浪费余量）② 事后逐路限幅（破坏等式，产生可听误差）③ 只解单点最小二乘（不平坦，峰峰值失控）。

## 5. 预算语义（不许靠魔法默认值）

budget_db 与 cap_db 都是复合增益上限，基准是数字顶 0 dBFS：内容 -38 dBFS + 复合增益 <= 38 dB ⇒ 不超 0 dBFS。每路峰值需求 demand_j = max_f |F[j][.]|（正弦稳态最坏），约束 demand_j <= budget。

## 6. 四个能力（objective 要求）

| 能力 | 实现 |
|---|---|
| 逐路预算 | Weighting::PerLane + IRLS（每个 w_j 独立） |
| 逐频段预算 | Allocation.band_caps: Vec<(lo_hz, hi_hz, cap_db)>，CLI --band-cap lo:hi:cap |
| 剔除喇叭（硬失效） | disabled: &[usize]（joint-pl-4lane） |
| 部分支援强度 | support in [0,1]（joint-pl-partial 用 0.6） |

代价边界：--band-cap 压模态区有真实代价——真 plant 离线试验 45:60:0 + 90:120:-6 使可达电平 -4.94 → -41.12 dB、EDC50 -27.58 → -25.12。默认不加 cap。

## 7. 方案表（固定，全部 38 dB 预算）

| id | 前视 | 权重 | support | 剔除 |
|---|---|---|---|---|
| joint-global-100 | 100 ms | Global | 1.0 | — |
| joint-pl-100 | 100 ms | PerLane | 1.0 | — |
| joint-pl-200 | 200 ms | PerLane | 1.0 | — |
| joint-pl-partial | 100 ms | PerLane | 0.6 | — |
| joint-pl-4lane | 100 ms | PerLane | 1.0 | lane 4 |
| joint-pl-64 | 64 ms | PerLane | 1.0 | — |
| baseline-nosupport | — | — | 0 | 对照，不支援 |

> objective 原文最后一个写的是 joint-pl-38db，实现里是 joint-pl-64（12-12 实测 64 ms 约等于 100 ms，只差 0.08 dB，省 36 ms 延迟）。命名差异待用户裁决，未擅自改。

## 8. 证据

### 实测（真机 2026-12-12，80 dB 档，五路同播一次录音）
| 方案 | EDC50 | EDT |
|---|---|---|
| 基线 | -13.84 dB | 43 ms |
| joint-pl-100 | -20.30 dB | 14 ms |
| joint-pl-64 | -20.22 dB | 15 ms |
| joint-pl-200 | -20.38 dB | — |
| joint-global-100 | -17.58 dB | 20 ms |
| joint-pl-4lane | -20.02 dB | 噪声受限 |

逐路比全局好 +2.72 dB。

### 预测（离线，旧 plant 集，2026-12-14 复核，rc=0）
| 方案 | 可达电平 | EDC50 | 起伏 | lane4 余量 |
|---|---|---|---|---|
| joint-global-100 | -7.44 dB | -25.12 dB | 0.14 dB | 0.00 |
| joint-pl-200 | — | -27.69 dB | 0.12 dB | 0.00 |
| baseline | — | -14.91 dB | 19.29 dB | — |

预测的逐路优势 +2.57 dB，与实测 +2.72 dB 一致（差 0.15 dB）。

### NOT_RUN
1. 用修正激励电平后重采的 plant 复核 EDC50 是否回到 -27 dB 量级（15:00 窗口）
2. 7 方案一次录音的实测对比表（渲染文件已预演通过，只等窗口许可）
3. 102 dB 档的 PerLane 复测

## 9. 判据与回归保护

- 判据：新解电平 >= 全局缩放解，且每路满足预算、无一路浪费余量
- 回归测试：crates/mimo-joint/tests/matrix_design.rs::per_lane_allocation_meets_the_objective_criterion（合成 5 条异延时/带限 plant：Global 15.170 vs PerLane 15.990 dB，每路余量 0.11/0.43/0.20/0.18/0.00，lane4 紧约束）
- 违背信号：若 bench 报「全体余量都 >1 dB」，说明分配没生效（退回全局缩放行为）

## 10. 相关历史坑（真机前必读）

| 坑 | 现象 | 结论 |
|---|---|---|
| plant 布局切错 | lane4 全零 / lane2 -176.9 dB | lab plant --single-lane（一路一文件），越界报错不静默切零 |
| 目标激励过低 | 目标 -55.8 dBFS、抵消 -25..-28 dBFS，低音炮不出力 | lab stim --mode seq 默认 solo（目标 -24.5 dBFS，文件峰值=目标峰值，可播不夹断） |
| 低音炮自动待机 | 无前导时 lane4 只测到 56.7 dB SPL | KH 750 需 >5 s 持续信号；唤醒前导默认 6 s（45 Hz、-30 dB、只送目标通道） |
| 前导被当测量段 | 切段从 0 s 起 | measure/plant 读 stim.json 的 measure_offset_s（测试相关峰 1.000000） |
| plant 绝对标度带激励电平 | 两批 plant 幅度差 = 当次激励电平差，看着像"路径变了"（12-12 的 7 dB 假缺口） | 反卷积只除掉扫频的**形状**、不除驱动**电平** ⇒ plant ∝ 10^(target_peak_dbfs/20)·10^(play_gain_db/20)·真实路径。跨会话比幅度**必须先归一**：plant_norm = plant × 10^(−(target_peak_dbfs − REF)/20)（REF 任取，建议 -24.5），并要求 play --gain-db=0、录音链增益不变、stim 的 mode/系数集相同（joint 解还含对角 FIR）。T351 之前的 plant（逐文件按整文件峰值归一、g_k 从未落盘）与任何新集**不可比**，只能重测。账本见 measure.json 的 stim.target_peak_dbfs / stim.measure_offset_s（2026-12-14 T378 起写入） |
| 管道截断让 CI 误判 | exit 101 + panic | 全 CLI 输出走 outln!/out!（BrokenPipe -> exit 0） |

## 11. 当前状态与数据来源（按 docs/algorithms 规则补齐）

**状态**：仿真通过（离线预测有数、判据有回归测试）；真机部分通过（12-12 一轮 7 方案实测），本轮（12-14）重测 **NOT_RUN**。

| 数据 | 来源 | 可追溯标识 |
|---|---|---|
| 12-12 七方案实测 EDC50/EDT | HANDOFF/20261212-mimo-budget-schemes/MEASURED-20261212.md | 设备 /var/lib/khaen/lab/mimo5-20261212/{rec,rec80} |
| 离线预测表（-27.69 / 0.12 dB / +2.57 dB） | HANDOFF/20261214-stim-solo/BENCH-OFFLINE.md | lab bench --plan mimo5-budget（main 上 3fa416c 之后） |
| 判据回归测试 | crates/mimo-joint/tests/matrix_design.rs | 3fa416c（T373） |
| 逐频段预算 CLI | crates/sound-lab/src/cli.rs | d9178e4（T375） |
| 激励/切段/唤醒三坑 | HANDOFF/20261214-stim-solo/{READY-1500,PREFLIGHT-1500-V2}.md | main（d9178e4 之后） |

**未验证项**：见第 8 节 NOT_RUN 三条。

**违背信号**：
1. bench 显示全体余量都 >1 dB ⇒ 分配没生效，退回全局缩放行为；
2. 逐路优势掉到 +1 dB 以下而 plant 没换 ⇒ 先查 IRLS 是否提前收敛（bench 的「分配轮/分配收敛」列）；
3. 为让数字好看而改默认 budget，或给 band_caps 加魔法默认 ⇒ 违背第 5 节预算语义。

## 12. 2026-12-14 真机复测（实测 / 预测 / NOT_RUN）

### 实测（有效）
| 轮次 | 条件 | 实测 | 判据 |
|---|---|---|---|
| 12-14 15:43（本次） | gain −40，约 67 dB SPL，五路同播一次录音 | baseline **−12.31 dB / 59 ms**；joint-global-100 **−17.84 / 8 ms（+5.53）**；joint-pl-100 **−16.97 / 8 ms（+4.66）** | `chain_gain_observed` 18.2/18.3 vs 校准 19.71、`mic_minus_pred` −1.4/−1.5、**baseline 与预测差 0.59 dB** |
| 12-12（80 dB 档） | 五路同播一次录音 | baseline −13.84 → pl-100 **−20.30（+6.46）**，EDT 43→14 ms | 相对比较，动态范围足够 |

**稳固结论**：joint 支援相对不支援 **EDC50 +4.7…+6.5 dB、EDT 43–59 → 8–14 ms**。

### 实测（不建议引用）
- 本次 `joint-pl-100` 绝对值 −16.97：麦克风峰值 −51.4 dBFS ≈ 60.8 dB SPL，房间底噪 40.9–44.8 dB SPL ⇒ **SNR ≈ 16 dB**；EDC50 需 50 dB 动态范围，衰减尾被噪声抬高，绝对值偏悲观。故「pl 比 global 差 0.87 dB」不成立。

### 实测（作废）
- 12-14 15:05/15:10 两轮 7 方案：`--gain-db -66` 使 −24.5 dBFS 播成 **−90.5 dBFS**（预测 41.4 dB SPL 低于底噪），只录到底噪；`bench-compare` 把噪声当冲激响应，EDC50 ≈ −1.8 dB 且**全程无报错**。已加闸门：T381 信噪比（`stimulus_snr_db ≥ 12`）、T379 声压上限 80 dB SPL（退出码 6）。

### 预测（本次 plant 集）
joint-pl-200 EDC50 **−27.68 dB** / EDT 4 ms / 起伏 0.09 dB；逐路比全局 **+2.89 dB**；lane4 顶满 38 dB、余量 0.00。

### NOT_RUN
1. plant 复现性（同 lane 隔 10 分钟重测）；
2. Global vs PerLane 交替 3 次（足够 SNR 下）——PerLane 的 +2.9 dB 是否真实；
3. **多路独立内容**（真实环绕）：现有渲染的多列喂同一路内容，`M>1` 未验证；
4. δ 格延迟线（吃 62.7% 块预算）与延迟口径统一（admission 2040 / impulse 4080 / graph 12527）。

### 上链建议（草案，待用户拍板）
joint + **64 ms** 前视（与 100 ms 实测差 0.08 dB）+ **Global 缩放为默认**（PerLane 走开关）+ 38 dB 预算；回退开关 `KHAEN_MIMO=off`；先决条件见 `HANDOFF/20261214-ship-plan/REPORT.md`。

## 13. 方案表补齐与「需求」量化（2026-12-14 21:05，fd821d7）

### 方案表新增两个（现共 8 方案 + 基线）
| id | 语义 |
|---|---|
| joint-pl-38db | 命名契约：PerLane / 100 ms / support 1.0 / budget 38 dB，**与 joint-pl-100 逐位相同**（有单测钉住）；objective 原文的 6 个方案之一 |
| joint-pl-unlimited | **诊断用，不是可用配置**：budget 120 dB（不构成约束），用于测「不设预算时每路需要多少峰值增益」 |

### 需求量化结果（口径：预算无关需求 = 峰值增益 − 可达电平）
| 设计方式 | lane0 | lane1 | lane2 | lane3 | lane4 | 最坏 | 均值 |
|---|---|---|---|---|---|---|---|
| joint（PerLane/100 ms） | +36.59 | +37.84 | +38.63 | +40.66 | **+42.94** | **+42.94 dB** | **+39.33 dB** |
| 逐列独立（lab design --algo linear） | — | — | — | — | — | +41.37 dB | +38.78 dB |

**与既有口径对照**：五路均值 **+39.33 dB** 与 project 里引用的 +39.3 dB **差 0.03 dB**（基本复现）；最坏一只 +42.94 dB ⇒ **38 dB 预算下不可实现**，与「逐列独立设计不可实现」的结论一致且更硬。

**限制（NOT_RUN）**：12-11 那套 design plant 的定标不在本地（现存 p_sv1/p_sv2 定标差约 19 dB），无法逐位复现原数据集，只能同量级复现。

### 用它的正确方式
- 不要把 joint-pl-unlimited 的「峰值增益」列当需求读——求解器会把电平顶到预算，所以那一列读的是预算；**需求看「预算无关需求 = 峰值增益 − 可达电平」**；
- 报告可达电平/EDC50 时仍用受限方案（38 dB），unlimited 只用于回答「不设限需要多少」。
## 14. 2026-12-15 15:00 窗口：plant 位置口径（实测 / 预测 / NOT_RUN）

> 设备 N150 / khaen 0.2.46 / MA1（MOTU mic in 1，`--mic khaen_mic --device khaen_dup`）/ 采集经 ALSA dsnoop。
> 配额 602/600 s（用尽）；已静音、无残留。所有 SPL = 录音峰值 dBFS + 112.189。

### 14.1 实测（可直接引用）

| 项 | 结果 | 证据 |
|---|---|---|
| 链路自检（pilot，NBD 5 路，低电平 58 dB 目标） | 实测 **57.5 dB SPL**，反算链路 **131.4 dB**（标定 131.9，Δ −0.5） | `rec/pilot1.out` |
| lane4 plant 可重复性（hi1 vs hi2，目标 70 dB） | **stable**，ΔRMS 0.00 dB，corr **0.9994** | `rec-linearity/hi1,hi2`；`lab plant-diff` |
| lane4 线性度（70 vs 64 dB 目标，6 dB） | **stable**，ΔRMS 0.00 dB，corr **0.9987** | 同上 `hi1 vs lo` |
| 今日 lane4 sweep 有效链路 | **125.3 dB**（数字 −61.9 dBFS → 实测 63.4–64.4 dB SPL） | `rec/repro_a,b`、`rec-linearity/hi1` |

### 14.2 预测 vs 实测（**不作结论**）

| 方案 | N | 预测 EDC50 | 实测 EDC50（mean±sd） | 差 | 预测 EDT / 实测 EDT |
|---|---|---|---|---|---|
| joint-global-100 | 3 | −24.79 | −8.90 ± 0.05 | +15.89 | 5 / 65 ms |
| joint-pl-100 | 3 | −27.41 | −8.95 ± 0.14 | +18.46 | 4 / 67 ms |
| baseline-nosupport | 1 | −11.72 | −9.53 | +2.18 | 46 / 53 ms |

NBD：实测 EDC20/50 ≈ −0.2/−0.4 dB、EDT 7.5–8.9 s（不物理），同样作废。

### 14.3 NOT_RUN / 作废的原因（D-58）

12-14 的 plant 是 **UMIK-1 位置**测的；12-15 起改用 MA1（用户裁定：MA1 不在 UMIK-1 位置）。低频模态对位置极敏感，plant 与预测随位置失效：

| 频带 Hz | 12-14（UMIK 位置） | 12-15（MA1 位置） | 差 |
|---|---|---|---|
| 40–60 | −48.3 | −57.8 | **−9.5 dB** |
| 60–80 | −52.3 | −55.7 | −3.4 dB |
| 80–100 | −61.9 | −57.9 | **+4.0 dB** |
| 100–150 | −75.4 | −74.5 | +0.9 dB |
| 150–230 | −79.8 | −79.2 | +0.6 dB |

差异随频带变号（低端降、80–100 Hz 升）⇒ 位置/模态差异，不是放大器整体变弱，也不是麦灵敏度（K_MA1 与 K_UMIK 同位置对拍差 0.03 dB）。**注意「链路常数」不是声压**：SPL = 数字电平 + 常数；今天数字电平 −61.9 dBFS，故 125.3 对应 63.4 dB SPL，全部实测声压 57–65 dB SPL，未触 80 dB 上限。

### 14.4 下一轮（2026-12-16 09:00 窗口，约 205 s 配额）

1. `pilot-1215.sh`：链路自检（wake 目标改 61 dB；今天 57.5 dB 低于 AGENTS §8.2 的 60 dB）；
2. `run-1216-plant.sh`：**MA1 当前位置重采 5 路 plant**（36 s）；
3. `regen-1216.sh`（离线）：新 plant → `bench-ma1` 预测 + 9 个渲染、`nbd-ma1`；
4. `run-1216-bench.sh`：A/B 交替×3 + baseline + NBD 2 步（约 158 s），记录命名直接合规；
5. `post-1216.sh`：bench-compare / nbd-compare（独立脚本，不重跑测量）。

判据不变：方案间 Δ 只在 `plant-diff`（同位置两次采集）stable 后才解读；单次测量不判显著（D-56）。
