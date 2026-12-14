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
| 管道截断让 CI 误判 | exit 101 + panic | 全 CLI 输出走 outln!/out!（BrokenPipe -> exit 0） |
