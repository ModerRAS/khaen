# reference/ —— 低频均衡的闭环工具

三个工具 + 一条 shell 循环即可完成整套"校准 → 均衡 → 验证"，不需要额外封装脚本。

## 闭环（换房间 / 换摆位后整套重跑）

```bash
# ① 测当前总响应（当前链：无 EQ 或已有 EQ 均可）
python3 measure_total.py --channels 0,1,2,3,4,5,7 --level-db -24 --out t0.npz

# ② 基于实测总响应设计（削峰 EQ；要最强形态加 --inverse）
python3 cut_eq_design.py --total-ir t0.npz --out eq1.json          # 削峰
python3 cut_eq_design.py --total-ir t0.npz --inverse --out eq1i.json  # 幅度逆

# ③ 把得到的 FIR 卷积到播放文件上
python3 apply_fir.py --base play.wav --fir eq1_fir.npy --out play_eq1.wav --peak-db -6

# ④ 复测，重复 ②–③ 直到每轮收益 <0.2 dB
python3 measure_total.py --channels 0,1,2,3,4,5,7 --level-db -24 --out t1.npz
```

## 已验证的迭代轨迹（本房间）

| 轮次 | 实测展宽（1 Hz / 1-3 oct） |
|---|---|
| flat（7 只同信号） | 12.92 / 10.29 dB |
| 对齐 + 两级宽带 EQ | 7.37 / — |
| 削峰 #1…#6 | 4.78 → 4.23 → 4.00 → 3.88 → 3.82 → **3.81 / 1.12** |
| 幅度逆（叠加，预测） | **0.97 / 0.16**（真机待验） |

## 文件

| 文件 | 作用 | 依赖 |
|---|---|---|
| `measure_total.py` | 22 通道扫频播放 + UMIK 采集 + 反卷积得总响应 | ALSA、numpy |
| `cut_eq_design.py` | 削峰 EQ / 幅度逆（`--inverse`）设计 + 双口径预测 | numpy |
| `apply_fir.py` | 把公共 FIR 卷积到 22 通道 WAV | numpy |
| `presets.json` | 两档已验证预设参数 | — |

## 精度与纪律

| 环节 | 精度 |
|---|---|
| 削峰 EQ 预测 vs 实测 | **0.06 dB** |
| 幅度逆预测（65536 taps） | ±0.11 dB（3 次独立测量交叉验证） |
| 测量重复性 | 0.04–0.06 dB |
| 测量分析路径本身 | ≤0.08 dB（合成采集彩排） |

1. **同电平比较**：按麦克风峰值对齐后再比，否则差 1–2 dB；
2. **抽头足够**：<32768 taps 的削峰实现误差 5.75 dB（等于白做）；
3. **预测/实测分开标注**；RT60 不可通过 DSP 缩短（九条证据）。

## 硬件

- 播放：MOTU UltraLite-mk5 `hw:CARD=UltraLitemk5`，22ch / S24_3LE / 48k；
- 采集：UMIK-1 `hw:CARD=U18dB`，**只支持 2ch / S24_3LE / 48k**。

## 系数文件：2026-12-07 修正延迟估计后的两套（新增）

> 与 2026-12-05 的三套并列。**这两套用的是修正后的管线**（`N = fs/df = 524288` 估到达时间），
> 2026-12-05 三套是旧管线（`N = 2*(len(f)-1)`，时间轴压缩约 24 倍）。两者不可混用。

| 文件 | 内容 | 实测（2026-12-07 同会话） |
| --- | --- | --- |
| `fir_v05_noc1_20261207.npz` | d0=5 ms，仅 7 路 MIMO，无 c1 | **B=3.75 dB**，峰延迟 20.3 ms |
| `fir_y05_c1min_20261207.npz` | 同上 + c1（实测残余、最小相位、带外 0 dB） | **B=2.30 dB**，峰延迟 21.6 ms |

口径：B = 1/3-oct 七带（50…200 Hz）p95−p5；无滤波基准同会话 10.19 dB。

npz 内除 `ir` 外还存了完整复现信息：`c1`、`residual_f`/`residual_db`（构造 c1 用的实测残余）、
`d0_ms`、`taps`、`delay_mode`、`plant_sha256`、`sweep_sha256`、`lam`、`gain_max_db`、以及 `cost_*` 代价轴。

### 复核

```bash
python verify_filters_v2.py     # sha + 元数据 + 由 ir 重算代价轴，全部通过退出码 0
```

**已验证的溯源**：用参考 npz 重新卷积生成的播放 WAV，与当天实际播放的 WAV 逐样本最大差 **1 LSB**
（满刻度 1.19e-07），0.114% 的样本差 1 LSB，**没有任何样本差 ≥2 LSB**——即数值上是同一段音频。

**复现完整管线还需要** `H_seq.npz`（plant）与 `sweep_hi.npy`（激励），两者不入库，sha256 见
`../DATA-TAGS.md` 与各 npz 的 `plant_sha256` / `sweep_sha256` 字段。

---

## 系数文件：2026-12-08 缩短滤波器后的两套（**当前推荐**）

> 2026-12-08 上午的实测证明：**每只喇叭 16384 点（341 毫秒）的滤波器是过度参数化**，
> 把长度砍短后低音更平、收尾更快。下面两套是当天胜出的配置。
> **旧的 `fir_v05_noc1_20261207` / `fir_y05_c1min_20261207` 已被全面超越，保留仅供追溯。**

| 文件 | 每只喇叭滤波器 | 实测低音平坦度 | 实测收尾时间 | 适用 |
| --- | --- | --- | --- | --- |
| `fir_f8_c1min_20261208.npz` | **8192 点 = 171 ms** | **2.02 dB** | 173 ms | 低音最平 |
| `fir_f4_c1min_20261208.npz` | **4096 点 = 85 ms** | 3.14 dB | **84 ms** | 低音最紧 |

对照：

| 情形 | 低音平坦度 | 收尾时间 |
| --- | --- | --- |
| 什么都不做 | 10.19 dB | 48.6 ms |
| 旧的 341 ms 配置 | 3.53 dB（仅空间修正）/ 2.30 dB（+公共修正） | **338 ms** |
| 本房间自身（无处理） | — | 48.6 ms |

口径说明见 `../METRICS.md` §7。

### 溯源已验证

用这两个 npz 重新卷积生成的播放 WAV，与当天实际播放的 `play_F8_c1min.wav` / `play_F4_c1min.wav`
**逐样本差 0 LSB（完全相同）**，差 ≥2 LSB 的样本数为 0。比 2026-12-07 那两套更干净。

npz 内容与前一批一致：`ir`、`c1`、构造 c1 用的实测残余（`residual_f`/`residual_db` 及其来源文件 `residual_raw`）、
`taps`、`d0_ms`、`delay_mode`、`plant_sha256`、`sweep_sha256`、以及全部 `cost_*` 代价轴字段。

