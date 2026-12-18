# L/R 听音位 ~96 dB 扫频：SPL 与失真基线（2026-12-18）

> 状态：**真机实测**（MA1 单点，N150 / MOTU UltraLite-mk5，09:00–11:00 窗口内；L-only 与 R-only 分别测）。
> 数据来源：`HANDOFF/20261218-khaen-lr-96db-sweep/`（REPORT、evidence 23 文件 + SHA256SUMS、raw、CSV/JSON）；本文只沉淀结论与口径，原始 raw 不 入 库。

## 1. 背景与目标

校准 / MIMO 线的实测判据长期只用相对频响与衰减（EDC/EDT/展宽），**缺少听音位在目标响度下的绝对 SPL 与扬声器失真基线**：不知道 LR 主箱在 96 dB SPL（峰值）时 2–9 次谐波、THD 和底噪是什么量级，就无法判断 MIMO/PEQ 提高驱动量时是否进入非线性区，也无法判断「低频 ED 改善」是否以失真为代价。

2026-12-18 用户直接要求：「拉满电平给我扫一个听音位96dB的LR音箱的扫频，然后算出来频响和失真，做一张图」→ 明确为「就扫俩音箱」「一个 L 声道的声压失真图，一个 R 声道的」。

**本次判据**：① MA1 固定听音位实测峰值 95–96 dB SPL（目标 96，±0.5 dB 接受）；② 无削顶；③ 图的图型与 REW `SPL & Distortion`（log sweep）一致：基波 SPL、H2–H9、THD、底噪；绝对 dB SPL，1/24 oct；④ 只报实测，THD+N/N 与 stepped-sine 明确 NOT_RUN。

## 2. 方法与公式

### 2.1 链路与刺激

- N150 `khaen 0.2.61`；MOTU UltraLite-mk5 22ch 24-bit 48 kHz；MA1 固定于听音位（MOTU input 1 → `--mic khaen_mic` ch0；ch1 仅噪声）。
- 停 `khaen-daemon` / `khaen-rt-host` 让出 MOTU 后，用 `khaen dev sound measure` 直放；测完 `systemctl start khaen-rt-host` + `khaen-daemon`，显式 `mute:true`；不动生产 plan。
- 刺激：22ch/24bit/48k WAV，**只点亮 DAC0（L）或 DAC1（R）其中一路**，其余 20 通道写 0；20 Hz→20 kHz 对数扫频、9.000 s、−12.00 dBFS/通道、10 ms 余弦 fade、1.5 s lead + 2.0 s tail（总 12.5 s）。波形与 `khaen_calibration::sweep_thd::SweepShape::render` 同式。
- 电平口径：`SPL(dB) = 录音 ch0 峰值 dBFS + 112.2 − 0.011`（MA1 与 UMIK 同标定 K≈112.19 dB；±5 dB 标定不确定度，未用声级计独立裁决）。
- **两级定增益**：先 3 s pilot（−49.90 dB）实测 MA1 峰值 → `gain_final = gain_pilot + (96.0 − SPL_pilot)`；再 9 s final。L：pilot 56.22 → gain **−7.42 dB** → 实测 **95.87 dB SPL**；R：pilot 57.32 → gain **−8.92 dB** → 实测 **95.91 dB SPL**。此前按线性外推的第一次 final（−10.12 / −11.22 dB）实测只有约 93.3 / 93.7 dB SPL（tool 报告值；已保留日志），说明高电平端有约 2.3–2.7 dB 压缩/峰值统计差，已由第二次 corrected-gain 补到目标。
- 声音总时长：pilot 3+3 s、final 9+9 s（首次+修正共 4 次 final，合计 36 s；quota 81 s），最后一次发声 10:40:58，10:44:49 恢复 `state=muted, muted=true, safe=true, xruns=0`，无残留进程/无锁。

### 2.2 频响/谐波/THD/底噪（Rust `khaen_calibration::sweep_thd`）

- 录音 raw 2ch S24_3LE 19 s，解码 ch0 → 首个超过峰值 −30 dB 的样本定位扫频起点，预卷 40 ms；`SweepShape{20, 20000, 9.0, 432000, fade 480, peak 10^(−12/20), 48000}`；`SweepThdConfig{harmonic_order=9, window_fraction=0.5, 1/24-oct centers 20–19897 Hz (240), tail_s=0.9, deconv_reg=1e-5}`；`analyze()` 反卷积。nfft=1,048,576；L IR peak sample 1640、R 1629（预卷后；与 P 位置声学延迟一致）。
- 基波 SPL：`SPL_f(f) = SPL_peak(锚 95.87 / 95.91 dB) + response_db(f)`（response_db 归一到本次最强点 0 dB；未套 MA1 cal 文件）。
- H_n 绝对 SPL：`SPL_n(f) = SPL_f(f) + (H_n_dbfs − H_1_dbfs)`（同窗同归一化；等价基波 SPL + 相对基波 dBc）。
- THD：`THD(f) = sqrt(Σ_{n=2..9 可用} |H_n(f)|²) / |H_1(f)|`；`THD_dBSPL = SPL_f + 20·log10(THD)`。`partial_harmonics` 为只含可用阶的下界；`below_noise_floor` 不给数字（图中灰线，不作结论）。
- 底噪：扫频前静音段 0.25–2.75 s（ch0=MA1）Welch（Hann 32768、50% overlap）→ 1/24 oct 带内 RMS + 112.189 dB；整段积分 ≈ 38.9 dB SPL。**这是本图口径的底噪，不是 REW 内部算法的逐位复刻**。
- REW 口径来源：<https://www.roomeqwizard.com/help/help_en-GB/html/graph_distortion.html>：Distortion graph = fundamental + harmonics up to 9th + THD + noise floor captured before measurement；默认绝对电平；sweep 的 fundamental/harmonic 平滑到 1/24 oct；THD+N / N 仅 stepped sine；高频只含可用谐波（H2≤10k、H3≤6.67k…H9≤2.22k）；sweep 起始 ≥20 Hz 可能在低频抬高失真。**本图按此定义自行分析，不是 REW GUI 导出**（本地 REW 开着用户的 `全场所有单元测量.mdat`，未操作）。

## 3. 备选方案与否决理由

- **L+R 同播一次**（第一版）：单只 MA1 录到的是合成声，无法拆出 L/R；用户要两张独立图 → 否决，v1 结果移入 `superseded-lr-pair/`，不作为结论。
- **盲信 `--auto-gain --spl-target 96` nominal 131.9 dB**：本次同一链路 pilot 实测比 nominal 低约 12–14 dB（final 工具 mic_minus_pred 约 −15~−17 dB）；按 nominal 会严重偏离 96 dB → 否决，改用 pilot 实测反解。`--allow-loud` 仍按用户直接要求保留，并在审计写 `overridden`。
- **把工具 `ok=false` 当没测到**：final2 因「实测比 nominal 预测低 >15 dB」触发内置 fail（audit failed），但 `aplay rc=0`、`mic rc=0`、SNR 77.5/76.6 dB、raw 无削顶、MA1 实测 95.87/95.91 dB SPL → 视为 nominal 模型与真实链路的偏差/误报，不是静音；已保留日志与审计。真正可采信的是 raw + MA1 口径。**后续已修判据**（见 §8）；旧 final2 的 audit 仍保留为历史记录。
- **REW GUI 原生导出**：用户工程在 REW 中打开，不扰动；按 REW help 定义自行分析（图标题亦写「REW 风格」）；若要 REW 原生 `.mdat` 可下午/离线导入。
- **stepped sine（THD+N）**：更慢，需逐频点；本窗口用户只要一次扫频图 → 不跑，标 NOT_RUN。

## 4. 实测结果

### 4.1 电平与峰

| 通道 | final gain | raw 峰值 dBFS | MA1 峰值 dB SPL | 目标 | 削顶 | 工具 SNR | 峰频率 | SPL 范围（1/24 oct） | 有数字点数 |
|---|---:|---:|---:|---:|---:|---:|---:|---|---:|
| L（DAC0） | −7.42 dB | −16.319 | **95.87** | 96.0（−0.13） | 0 | 77.5 dB | 553.9 Hz | 62.75–95.87 | 126/240（measured 118 + partial 8） |
| R（DAC1） | −8.92 dB | −16.284 | **95.91** | 96.0（−0.09） | 0 | 75.7 dB* | 106.8 Hz | 65.74–95.91 | 98/240（measured 96 + partial 2） |

*R 的 SNR 取 10:35 首次 final 日志 73.7 / 10:40 final2 76.6；最终 raw 无削顶、peak 95.91。L final2 工具 SNR 77.5。

### 4.2 @100.8 Hz 光标读数（H2–H9；绝对 dB SPL / 相对基波 %）

| 量 | L | R |
|---|---:|---:|
| 基波 SPL | 91.3 dB | 95.7 dB |
| H2 | 58.8 dB / 2.366% | 51.1 dB / 0.586% |
| H3 | 56.3 dB / 1.784% | 55.2 dB / 0.942% |
| H4 | 49.8 dB / 0.843% | 31.6 dB / 0.062% |
| H5 | 32.7 dB / 0.118% | 28.5 dB / 0.043% |
| H6 | 26.9 dB / 0.060% | 18.9 dB / 0.014% |
| H7 | 14.5 dB / 0.014% | 26.2 dB / 0.033% |
| H8 | 28.0 dB / 0.068% | 12.7 dB / 0.007% |
| H9 | 28.4 dB / 0.071% | 8.7 dB / 0.004% |
| **THD（2–9 可用）** | **61.1 dB / 3.085%**（status measured） | **56.7 dB / 1.113%**（measured） |
| 底噪（前导 1/24 oct 带内 RMS） | 10.4 dB | 9.3 dB |

### 4.3 趋势与发现（实测）

- L/R 在同一听音位、同一 96 dB 目标下明显不对称：L 峰在 ~554 Hz（顶 ~95.9 dB），但 ~196 Hz 有深谷（62.7 dB SPL，约 −33 dB rel L 峰）；R 峰在 ~107 Hz（95.9 dB），100.8 Hz 处 R 比 L 高约 4.4 dB。R 的 100.8 Hz THD（1.11%）约为 L（3.09%）的 1/2.8；L 的 H2/H3 都高（58.8/56.3 dB）。
- **低频 THD 很大**：20 Hz 处 L 132.5% / R 88.5%（绝对约 68.1 / 64.7 dB SPL）；31.7 Hz 等也高。此频段基波很低（L 20 Hz 65.6 dB SPL、R 65.7）且 20 Hz 起扫的带限 IR 振铃会抬高 log-sweep 失真（REW 文档明确警告）；**只能当基线记录，不能当驱动单元本征失真，更不能据此判「喇叭坏了」**；需 stepped-sine 或 <10 Hz 起扫的更长扫频复核。
- 1 kHz 以上谐波多数接近/低于底噪，图里灰段/不绘；H2 仅可到 10 kHz、H3 到 6.67 kHz、H9 到 2.22 kHz，THD 在高频只用可用阶（下界）。
- 注意这些是**声学单点合成**（MA1 在听音位）的响应：含房间模态、地板/边界反射和 L/R 摆位差；不是消声室自由场，也不是单箱轴向曲线；只能用相对趋势和失真量级，不可外推到其它座位/其它电平/其它音箱。

### 4.4 REW 图内容核对

- 每通道一张图：`evidence/lr96-L-rew-style.png`、`lr96-R-rew-style.png`（2200×1320）；共同 Y 轴为绝对 dB SPL；X 对数 20 Hz–20 kHz；1/24 oct；包含：基波 SPL（蓝粗）、H2–H9（红/橙/金/绿/青/蓝紫/紫/棕）、THD（黑；低于噪声判据段灰色）、底噪（灰虚线）；光标 100.8 Hz 读数与右栏图例。
- 低于实测底噪的谐波不绘（REW Mask 精神）；不是 REW 导出；THD+N / N 未绘（log-sweep 无）。

## 5. 证据与 sha256（摘要；全表见 `HANDOFF/20261218-khaen-lr-96db-sweep/SHA256SUMS`，23 文件校验通过）

- REPORT：`HANDOFF/20261218-khaen-lr-96db-sweep/REPORT.md`。
- 最终 raw（ch0=MA1，19 s）：`evidence/lr96-L-final2_umik.raw` sha256 `c68e03999c98248c670d9d3d9916ed673fe96b455022280dfe5e7634353ba804`；R `evidence/lr96-R-final2_umik.raw` sha256 `9a71895ae55aaec0d2307359f57d992c06c7bc8aca41cd6e8d5f36c9ee17edcd`（与 N150 设备 sha 一致；设备 `/var/tmp/lr96b` 已清）。
- 图：L sha256 `64eebca8453df19e170fa8e498a0cce2cc5f3ae228786e459a10121c57ce1fcc`；R sha256 `621abe1ac9e6c694ca3969e6f77e72786dc76064b9300af2303a3a3125628795`。
- 数据：`evidence/lr96-{L,R}-rew-style-data.json`、`evidence/lr96-{L,R}-rew-style-distortion-data.csv`（REW 风格 distortion data：fundamental Hz、dB SPL、dB rel、%、status）；分析原档 `lr96-{L,R}-rewh9.json/.txt`；日志 `final2-{L,R}.log`、`measure-runs.txt`、device 状态/审计 `device-hashes-and-audit.txt`；脚本 `scripts/gen_lr96_solo_wav.mjs`、`scripts/rew_style_plot.py`、`scripts/analyze_main.rs`。
- 刺激：`evidence/lr96-solo-stim-meta.json`；WAV sha：L pilot `343ba10b…9fe13`、L final `6dd9edb9…1818b`、R pilot `b9891eb3…f20c`、R final `bffef947…c02`（大件留在 HANDOFF/设备；本地 tmp 已清）。

## 6. 当前状态、NOT_RUN 与下一轮

**状态：真机实测（单点、单电平、L/R 独立、log-sweep 口径）**；可作为「96 dB 峰值失真/频响基线」。不是校准/MIMO 链下的测量（未走 rt-host/plan），也不是 REW GUI 原生导出。

**NOT_RUN（必须显式保留）**：
- THD+N / N（REW log-sweep 不提供；需 stepped sine）。
- 低频 THD 的 stepped-sine / <10 Hz 起扫、≥21.8 s（1M samples）复核；本次 9 s / 20 Hz 起扫的低频数值不能当本征失真。
- L/R 多电平（如 80/88/96 dB）线性/压缩曲线、重复性、多座位、多次扫频平均；MA1 cal 文件套用；其它箱（环绕/天空/Sub）；L+R 同播（v1 仅留档，不作结论）。
- 生产 rt-host 图/校准/MIMO 开启后的同测；REW GUI 原生 `.mdat`/截图。

**下一轮验证 / 优化项**：
1. **先校准工具 nominal 与实测的偏差**：本次工具 nominal 预测比实测高 15–17 dB，`ok=false` 误报；**判据误报已修**（见 §8：实测明确有激励时只 WARN 链路偏离，不再判没出声）；**nominal 标定本身仍待校准**：把 `CHAIN_GAIN_DB` 按实际 MOTU 主输出/前放档位或 pilot 校准纳入 `measure`，或把「pilot 实测 vs nominal」写进审计；不要直接禁用 SPL 上限。
2. **stepped-sine 复核低频**：重点 20–100 Hz（L 20 Hz 132.5%、R 88.5% 是否真实）；同时用 1M-sample / <10 Hz 起扫长 sweep 对照；把结果并入 `calibration` 的线性/红线包络（3% / 10%）作为 MIMO/PEQ 驱动上限的安全边界。
3. **解释 L/R 不对称**：L ~196 Hz 深谷 vs R ~107 Hz 峰、在 100.8 Hz 的 4.4 dB 差与 H2/H3 差；先做位置/摆位与单箱轴向对照（是否 MA1 听音位偏差/房间模态），再决定校准时是否分别做 L/R 目标或先做音量均衡（E32）。
4. **多电平与重复性**：至少对 L/R 各测 80/88/96 dB 三档 + 同档重复，确认 LR 喇叭在高电平端压缩/失真拐点（本次 pilot→final 已显示 ~2.3–2.7 dB 压缩迹象）；再决定 96 dB 是否适合当 MIMO 高电平基准。
5. **和 MIMO/校准联动**：把 96 dB 的 L/R THD/谐波作为 headroom 约束（当前 MIMO budget-allocation 的 +38 dB 目标只考虑电平预算，没有失真约束）；后续若恢复 L5，需在五路同播与 MIMO 开/关下复测同一图，确认非线性/失真不成为新瓶颈。
6. **REW 原生验证**：若需要与 REW 界面逐图对拍，可在下一窗口把本次 raw/扫频 WAV 导入本地 REW（用户工程之外新建）或直接 stepped-sine；当前交付为按 REW help 定义自行分析，不是 REW 导出。

## 7. 违背信号（出现即说明走偏）

- 把 **L+R 同播** 的录音拆成 L/R 曲线或当单箱结论（本次已纠正并归档 v1）；
- 用固定的 nominal 131.9 dB 预测当实测、或以工具 `ok=false` 判「没测到」而忽略 aplay/mic rc0、SNR>76、无削顶的 raw；
- 用 20 Hz 起扫的 log-sweep 低频 THD 判喇叭本征失真 / 判音箱故障，却无 stepped-sine 复核；
- 比较不同电平/位置/通道的 THD% 而不先对齐峰值 SPL；把百分比在深谷频率处放大当「喇叭在谷点失真大」；
- 把单点房间合成曲线当消声室/自由场，或外推到其它座位、其它通道、MIMO 开启状态；
- 未恢复软件静音/未清 inuse 锁就结束窗口（本次 10:44:49 已恢复并 11:02 复核 `muted=true, safe=true, xruns=0`）。

## 8. 后续修复（2026-12-18 12:xx，离线；T38）

- **问题**：`measure` 录音后只要实测峰值比 nominal 预测低 >15 dB 就判 `没出声`（`ok=false`/审计 `failed`），把「真实链路比固定 131.9 dB 标定低 15–17 dB 但实测 95.9 dB SPL 的有效录音」（本次 L/R final2）误判。
- **修复**（`crates/sound-tool/src/cli.rs`）：`raw_stats` 增返回前导噪声峰值；新增纯函数 `classify_stimulus_presence`：在「实测比 nominal 预测低 >15 dB」时再看整段峰值相对前导噪声峰值 ≥6 dB → 只打 WARN「链路增益偏离标定（不是没出声）」，`ok=true`；<6 dB 才判没出声。SNR 判据（nominal 预测 − 前导 RMS ≥12 dB）与 80 dB 声压上限/`--allow-loud` 均未放宽。JSON 增 `mic_noise_peak_spl`、`signal_over_noise_peak_db`。
- **验证**：`cargo test -p khaen-sound --offline` → 43 lib + 8 cli_entry passed（含新 `chain_below_nominal_with_clear_signal_is_not_no_stimulus`、`raw_stats_separates_full_peak_from_lead_noise_peak`）；`cargo clippy -p khaen-sound --offline --all-targets -- -D warnings` 0、`cargo test -p khaen-cli --offline` 全过（14 lib + dev_* 集成）、`cargo check --workspace --offline --all-targets` 0。
- **边界**：nominal `CHAIN_GAIN_DB` 没改（仍按 131.9 做预测/警告）；本次是**事后判定**修复，不改旧 final2 已落盘的 audit `failed`；真实设备上未再次出声复测（离线时段，按规则不出声）。见 `HANDOFF/20261218-khaen-measure-chain-below/REPORT.md`。
