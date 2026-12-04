# 低频均衡的集成规格（给引擎/UI 线）

> 本文只描述**要实现的处理**与**验收方法**；算法推导与证据见 `CUT-EQ-2026-12-04.md`、`SUMMARY-2026-12-04.md`。
> 状态：削峰 EQ 已真机验证（改善 9.1 dB）；幅度逆待真机确认（预测 12.3 dB）。

## 1. 处理图（每通道）

```
输入 x_c[n]
  → 通道增益 g_c（dB，标量）                    ← 逐通道
  → 整数延时 d_c（采样，0…695 @48k）             ← 逐通道
  → 公共 FIR h[n]（32768 或 65536 taps，线性相位）← 全通道共用一份
  → 输出
```

- `g_c`、`d_c` 见 `reference/presets.json`（`fr_priority_7ch` / `balanced_4ch`）；
- `h[n]` 由 `reference/cut_eq_design.py` 从**该房间实测总响应**生成，不可跨房间复用。
- 测量/验证脚本在 `reference/measure_total.py`、`reference/apply_fir.py`；设备上临时用的 `/var/tmp/measure_3way.py`、`/var/tmp/measure_4way.py` 属一次性跑数脚本，不入库。

## 2. 参数文件格式（建议）

```json
{
  "version": 1,
  "sample_rate": 48000,
  "preset": "fr_priority_7ch",
  "channels": [
    {"index": 0, "gain_db": 7.0,  "delay_samples": 486},
    {"index": 1, "gain_db": 8.5,  "delay_samples": 136},
    {"index": 2, "gain_db": 1.2,  "delay_samples": 642},
    {"index": 3, "gain_db": -22.3, "delay_samples": 413},
    {"index": 4, "gain_db": -23.0, "delay_samples": 582},
    {"index": 5, "gain_db": -13.0, "delay_samples": 482},
    {"index": 7, "gain_db": 2.1,  "delay_samples": 695}
  ],
  "common_fir_taps": 32768,
  "common_fir_file": "eq_fir.npy"
}
```

## 3. 延迟与算力预算

| 项 | 数值 | 处理 |
|---|---|---|
| 逐通道延时 | 0–695 采样（≤14.5 ms） | 与视频对齐时并入总延迟 |
| 公共 FIR 群延迟 | 32768 taps → **341 ms**；65536 → **683 ms** | 视频端需**等量延迟补偿**（A/V 偏移） |
| 算力（FFT 卷积，6 通道输出） | 32768 taps @48k ≈ 6×2×(32768/2)×log2 ≈ 1.6 MFLOPS 级 | 实时无压力 |
| 直卷积（128 帧块） | 6 通道 × 32768 乘加/采样 ≈ **9.4 GMAC/s** | 不建议直卷积，用分区 FFT |

**结论**：引擎侧建议用**分区重叠相加（uniform partitioned convolution）**，块大小 128–512 帧。

## 4. 状态机要求

- 切换预设必须**交叉淡化**（≥20 ms），否则低频相位跳变会产生咔哒声；
- 校准期间（测量）应绕过该处理，测量后重新应用；
- 任何 `common_fir` 缺失 → fail-closed 到"仅增益+延时"（仍有 5.1 dB 改善），不许静默输出未校准的满幅信号。

## 5. 验收方法（4 条命令，真机）

```
① python3 reference/measure_total.py --channels 0,1,2,3,4,5,7 --level-db -24 --out t0.npz
② python3 reference/cut_eq_design.py --total-ir t0.npz --out eq.json        # 得到 predicted
③ （引擎侧应用 eq_fir.npy 后）重复 ①，得 t1.npz
④ 对比 t1 实测展宽与 eq.json 的 spread_after_pred，允许偏差 ≤0.3 dB
```

判据：
- **通过**：实测 20–200 Hz 展宽 ≤ 4.5 dB（1 Hz 口径）/ ≤ 1.5 dB（1/3 倍频程），且与预测差 ≤0.3 dB；
- **失败**：差 >0.3 dB → 先查实现（FIR 是否线性相位、延时是否为整数、增益是否按 dB 正确换算）。

## 6. 不要做的事

1. **不要**把参数写死成"4.1.2 无中置"——通道映射必须来自配置；
2. **不要**为了更平而加 boost（会恶化 RT60 与功率余量）；
3. **不要**声称"缩短了 RT60"——九条证据表明不可行，如实标注；
4. **不要**在未实测的房间/摆位上直接复用 `eq_fir.npy`。
