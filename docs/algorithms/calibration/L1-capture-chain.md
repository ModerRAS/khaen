# L1 采集链可信度（真机，2026-12-04）

## 判据
- 本底噪声 ≤ −70 dBFS(A)
- 同位置重复 3 次：IR 直达峰位置漂移 ≤ 1 样本；1 kHz 电平重复性 ±0.2 dB

## 实测（N150 + MOTU UltraLite-mk5 + UMIK-1 皇帝位）

| 会话 | signal_rms_dbfs | pre_onset_max_dbfs | IR 峰位置 |
|---|---|---|---|
| cal-000002-pass01-ch0 | −36.650 | −67.16 | 96 |
| cal-000009-pass01-ch0 | −36.630 | −56.35 | 96 |
| cal-000011-pass01-ch0 | −36.632 | −62.49 | 96 |

- **电平重复性：0.020 dB**（判据 ±0.2 dB）→ 通过
- **IR 峰漂移：0 样本**（判据 ≤1）→ 通过
- 本底噪声：−84.1 dBFS(A) ≈ 28.1 dB SPL(A)（UMIK 校准文件 718-7696，Sens Factor −0.011）→ 通过

**结论：L1 通过。** 采集链与播放链可重复，可作为后续 L2–L5 的地基。

## 关键操作事实（踩坑记录）
1. 校准测量**只能走** `cal_measure`（`test_tone` 在校准模式下被 `cal_busy` 拒绝）；
2. 必须声明 UMIK 五件套：`KHAEN_UMIK_SERIAL / DEVICE / CAL_FILE / CAL_OFFSET_DB / CAL_SHA`（缺一个就 `mic_declaration_missing`）；
3. `cal_measure` **异步**：返回 `state: measuring`；产物落在 `<artifacts_dir>-ch0/`（不是 `artifacts_dir`）；
4. **测量未完成前调用 `cal_leave` 会取消作业**（`CANCELLED`）；
5. 预热阶段若播放未到输出会报 `E_STAGE_WARMUP_NO_SIGNAL`（本次 3 次成功 / 1 次失败）；
6. 成功时的状态快照：`bypass=true, program_mute=true, muted=false, input_paused=true` —— **旁路绕过 program_mute 是设计行为**。

## 未验证
- 长时间（>1 h）连续测量的稳定性；
- 环境噪声对 pre_onset 的影响（本次 −56…−67 dBFS 波动较大，但信号不受影响）。
