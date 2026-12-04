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
