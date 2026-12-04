# reference/ —— 低频均衡的闭环工具

四个步骤构成一个**可复现的闭环**（换房间/换摆位后整套重跑）：

```
① 测量当前总响应   measure_total.py --channels 0,1,2,3,4,5,7 --level-db -24 --out total.npz
② 设计均衡         cut_eq_design.py --total-ir total.npz [--inverse] --out eq.json
③ 生成播放文件     apply_fir.py --base play.wav --fir eq_fir.npy --out play_eq.wav
④ 复测验证         重复 ①，对比 predicted（eq.json 的 spread_after_pred）与实测
```

## 文件

| 文件 | 作用 | 依赖 |
|---|---|---|
| `measure_total.py` | 播放 5 s 指数扫频（22 通道 MOTU）+ 采集 UMIK，反卷积得到总响应 IR | ALSA (`aplay`/`arecord`)、numpy |
| `cut_eq_design.py` | 削峰 EQ（默认）/ 幅度逆（`--inverse`）设计 + 双口径预测 | numpy |
| `apply_fir.py` | 把公共 FIR 卷积到 22 通道 WAV 上 | numpy |
| `presets.json` | 两档已验证预设的参数（换房间时作为起点/对照） | — |

## 已验证的精度

| 环节 | 精度 |
|---|---|
| 削峰 EQ 预测 vs 实测 | **0.06 dB** |
| 幅度逆预测（65536 taps） | ±0.11 dB（跨 3 次独立测量交叉验证） |
| 测量重复性 | 0.04–0.06 dB |

## 硬件要求（本房间实测）

- 播放：MOTU UltraLite-mk5，`hw:CARD=UltraLitemk5`，22ch / S24_3LE / 48 kHz；
- 采集：UMIK-1，`hw:CARD=U18dB`，**只支持 2ch / S24_3LE / 48 kHz**（S32_LE 与 1ch 都会失败）。

## 三个必须遵守的纪律

1. **同电平比较**：不同配置要按麦克风峰值对齐后再比较，否则展宽会差 1–2 dB；
2. **抽头足够**：<32768 taps 的削峰实现误差可达 5.75 dB（等于白做）；
3. **不许把预测当实测**：所有结论区分 measure / predict / NOT_RUN。
