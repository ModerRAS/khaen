# khaen-single-point（离线单点校准 CLI）

把合成场景的单点求解跑成一组**可复现、可校验**的文件。全部离线，不碰设备。

    khaen-single-point --scene scene.json --out out/

## 退出码

| 码 | 含义 |
| --- | --- |
| 0 | 跑完；安全钳位启用时 outcome = FULL（或未启用钳位） |
| 3 | 跑完；outcome = PARTIAL（有钳位/残差，见 report.json） |
| 4 | 跑完；outcome = NONE（限值内无可行解） |
| 2 | 输入/用法错误（`E_USAGE` / `E_INPUT`） |
| 1 | 运行错误（`E_RUN` / `E_WRITE`） |

stdout 是一行 JSON（`schema = khaen-single-point-scene-result/v1`）；错误写 stderr，一行 JSON
（`{"ok":false,"error":"E_...","message":"..."}`）。

## 输入 schema（`khaen-single-point-scene-input/v1`）

```json
{
  "schema": "khaen-single-point-scene-input/v1",
  "scene": {
    "scene_id": "demo",
    "fixture_dir": "synthetic",
    "ground_truth_sha256": "000...0",
    "seed": 7,
    "rir_scale": 0.5,
    "sample_rate_hz": 48000.0,
    "freqs_hz": [41.0, 53.0],
    "source_ids": ["SUB1"],
    "mic_ids": ["P01", "P02"],
    "design_mics": [0],
    "holdout_mics": [1],
    "h": [
      [[[1.0, 0.0]], [[0.9, 0.1]]],
      [[[0.8, 0.0]], [[0.7, -0.2]]]
    ],
    "band_centers_hz": [40.0, 50.0],
    "extended_centers_hz": [25.0, 31.5, 40.0, 50.0]
  },
  "run": {
    "taps": 64,
    "delay_samples": 16,
    "nfft": 8192,
    "quality": { "enabled": false },
    "safety": { "enabled": true }
  }
}
```

- `h[mic][bin][source]` 是复数 `[re, im]`；维度必须与 `mic_ids` / `freqs_hz` / `source_ids` 一致。
- `run.quality.enabled = true` 时必须给 `band_snr_db`（31 个 1/3 oct 频带，`null` = 该带无证据 → Unknown）。
- `run.safety.enabled = true` 才会出现 FULL/PARTIAL/NONE（4.4 安全钳位）；限值可在 `run.safety` 里覆盖
  `tolerance_db` / `max_predicted_peak_dbfs`。
- 未给的 `run` 字段取 khaen-mimo-design 的冻结默认值。

## 输出

```
out/
├── manifest.json                      # 逐文件 sha256 + 整包 bundle_sha256（确定性）
├── summary.json                       # 三态/质量门/measured=false 等摘要
└── single-point/
    ├── scene-report.json              # 完整场景报告（含质量门/权威/钳位残差）
    ├── metrics.csv
    └── fir/*.csv
```

整包摘要公式：`sha256(按路径排序的 "path\tsha256\n" 拼接)`；同输入两次运行逐字节相同。

## 与 daemon 联调（可选）

产物里的 `single-point/plan.bin`（来自 `plan_compile` 的确定性字节）可以先交给 daemon 的只读试运行接口验一遍，再决定要不要准备/提交：

    curl -s -X POST http://127.0.0.1:8730/api/plan/inspect \
      -H 'content-type: application/json' \
      -d "{\"plan_path\": \"/var/lib/khaen/out/single-point/plan.bin\", \"plan_sha256\": \"<sha256>\"}"

返回 `admission.accepted`、`admission.rejections`、`compile.compiled` 与 `latency_samples`，且 `staged:false`（不产生草稿、不改变正在跑的图）。本工具本身不联网、不访问 daemon。

## 诚实边界

输入是**合成场景**（SIMULATED / UNPROVEN），产物里 `measured/applied` 恒 false；本工具不把 predicted
写成 measured，也不做真实采集/下发设备/闭环复测（那需要出声窗口，标 NOT_RUN）。

---

# khaen-closed-loop（闭环复测判定，离线）

把「预测电平」与「实测电平」按 1/3 octave 带逐点对账，输出确定性报告与三态退出码。只做对账：
不测量、不碰设备；真实实测电平来自 T42 设备侧流程（NOT_RUN，需要出声窗口）。

    khaen-closed-loop --predicted predicted.json --observed observed.json --out out/ [--tolerance 2.0] [--min-bands 3]

| 退出码 | 含义 |
| --- | --- |
| 0 | PASS：所有可比较带 `|实测-预测|` <= 容差，且可比较带数 >= min-bands |
| 3 | FAIL：至少一个可比较带超容差 |
| 4 | INCOMPLETE：可比较带不足（数据不够；缺数据永远不算通过） |
| 2 | 输入/用法错误（E_USAGE / E_INPUT / E_ALIGNMENT / E_CONFIG） |
| 1 | 写报告失败（E_WRITE） |

输入 schema `khaen-closed-loop-levels/v1`（示例，缩进为代码）：

    {
      "schema": "khaen-closed-loop-levels/v1",
      "sample_rate_hz": 48000.0,
      "points": [
        {"name": "P01", "bands": [
          {"center_hz": 40.0, "level_db": 60.0},
          {"center_hz": 50.0, "level_db": null}
        ]}
      ]
    }

- 两份输入必须采样率一致、测点集合与频带中心完全一致；任一侧 `level_db` 为 null 记 missing。
- 输出目录必须为空或不存在，防止把旧报告混进来。
- `out/report.json` 键序固定、浮点 10 位有效数字、末尾换行；同输入两次逐字节相同（sha256 可复现）。
- 判定容差默认 2.0 dB（与目标 ④ 一致），`--min-bands` 默认 3（不足判 INCOMPLETE，不硬判 PASS）。

---

# khaen-plan-levels（从方案推预测电平，离线）

把已编译的方案（plan ABI v3）变成闭环复测的 **predicted 侧**：读方案文件，算每个保护项
（lane）在该 lane 的 PEQ + 增益下的预测带域电平，写出 `khaen-closed-loop-levels/v1`
JSON，可直接喂给 `khaen-closed-loop --predicted`。

    khaen-plan-levels --plan plan.bin --out levels.json [--centers 25,31.5,40,...]

| 退出码 | 含义 |
| --- | --- |
| 0 | 成功 |
| 2 | 输入/用法/方案错误（E_USAGE / E_IO / E_PLAN / E_PLAN_LEVELS_INPUT / E_PLAN_LEVELS_CONFIG / E_PLAN_LEVELS_PLAN） |
| 1 | 写输出失败（E_WRITE） |

- 预测口径：`gain_db` + 该 lane 全部 PEQ biquad 在中心频率处的级联幅度（dB）；biquad 稳态
  频响为 `(b0 + b1*z^-1 + b2*z^-2) / (1 + a1*z^-1 + a2*z^-2)`。
- 测点名来自 lane 序号（`L00` / `L01` / ...），因为方案里没有测点名字；实测文件必须用同一命名。
- 只接受恒等的内容布局 / 分频 / 矩阵 / 路由段；否则报 E_PLAN_LEVELS_PLAN 而不是悄悄少算。
- ⚠ 诚实边界：这是**相对频响**（0 dB = 方案外无滤波），不含房间、单元与麦克风响应；
  实测侧必须用同一参考归一化后再对账。方案系数是 f32 量化的，低频远带预测误差量级约
  1e-2 dB（远小于 2 dB 判定容差，测试里用 0.05 dB 锁住该边界）。
- 输出 JSON 与 `khaen-closed-loop` 的输入同一规范：固定键序、10 位有效数字、末尾换行，
  同输入两次逐字节相同。

---

# khaen-band-levels（实测相对电平，离线）

把两段 WAV（**施加方案后的录音** 与 **无方案基线录音**）按 1/3 oct 带逐带相除，
产出闭环复测的 **observed 侧**（`khaen-closed-loop-levels/v1`，一个测点），可直接喂给
`khaen-closed-loop --observed`。

    khaen-band-levels --measured applied.wav --reference baseline.wav --out levels.json \
        [--point P01] [--centers 25,31.5,40,...] [--window 4096]

| 退出码 | 含义 |
| --- | --- |
| 0 | 成功 |
| 2 | 输入/用法错误（E_USAGE / E_IO / E_INPUT / E_BAND_LEVELS_INPUT / E_BAND_LEVELS_CONFIG / E_BAND_LEVELS_ALIGNMENT） |
| 1 | 写输出失败（E_WRITE） |

- 算法：Hann 窗 Welch 平均频谱（默认窗长 4096、步长一半），1/3 oct 带内功率求和，
  相对电平 = `10*log10(实测带功率 / 参考带功率)`；任一侧该带无能量记 `null`（缺数据，
  闭环判定算 missing，绝不算通过）。
- WAV 支持：RIFF/WAVE，PCM 16/24/32 bit 或 IEEE float 32 bit；1..=8 声道按算术平均
  混成单声道；两段录音采样率必须一致。
- ⚠ 诚实边界：只做**相对**电平（消除麦克风灵敏度/声压级校准问题），不做绝对声压级；
  录音质量（信噪比、削波、时长）由采集环节保证，本工具只如实报缺数据。
- 输出 JSON 与闭环工具同一规范：固定键序、10 位有效数字、末尾换行，同输入两次逐字节相同。

---

# khaen-closed-loop-run（闭环复测运行包，离线）

一条命令把「方案 + 基线录音 + 施加方案后的录音」做成可审计的证据目录，供真机复测与交接：

    khaen-closed-loop-run --plan plan.bin --baseline baseline.wav --applied applied.wav \
        --out dir/ [--point P01] [--lane 0] [--centers 25,31.5,40,...] \
        [--window 4096] [--tolerance 2.0] [--min-bands 3]

产物（`out/` 内，全部确定性、键序固定、末尾换行）：

| 文件 | 内容 |
| --- | --- |
| `predicted.json` | 方案推出的预测带域电平（该 lane 的相对频响） |
| `observed.json` | 两段录音相除得到的实测相对电平 |
| `report.json` | 三态判定报告（PASS / FAIL / INCOMPLETE） |
| `manifest.json` | 方案与两段录音的 sha256、三份输出的 sha256、判定与配置 |

- `--lane` 指定这次测量对应方案里的哪条 lane（默认 0）；预测侧取该 lane，与录音按点对账。
- 退出码与 `khaen-closed-loop` 一致：0 PASS / 3 FAIL / 4 INCOMPLETE / 2 输入错误 / 1 写失败；
  输出目录必须为空或不存在。
- 清单与三份文件的 sha256 让真机结果可复现、可回滚核对：同输入两次运行四份文件逐字节相同。
- ⚠ 诚实边界：本工具只做离线判定与证据打包；真机采集、方案下发、回滚执行仍是 T42 设备侧
  流程（NOT_RUN，需要出声窗口与设备许可）。

---

# khaen-fir-plan（mimo FIR → 方案文件，离线）

把 mimo 单点求解产出的时域冲激响应（`fir/*.csv`，每行一个抽头）编译成 plan ABI v3
方案文件：crossover 段承载每 lane 的 FIR，内容/矩阵/保护/路由保持恒等。这样 mimo 的质量门、
权威加权、安全钳位结果第一次成为**可下发、可预测、可回滚**的方案，而不是只活在报告里。

    khaen-fir-plan --fir lane0.csv [--fir lane1.csv ...] --out plan.bin \
        --sample-rate 48000 [--block-size 128] [--channels N]

- 第 i 个 `--fir` 对应 lane i（从 0 开始）；未给出的 lane 保持恒等直通，`--channels` 默认等于
  `--fir` 个数（可显式调大以保留恒等 lane）。
- CSV：空行与 `#` 开头的注释行跳过，其余每行一个抽头（兼容 mimo `fir_csv` 格式）。
- 输出确定性：同输入逐字节相同的方案文件、sha256 与 graph_id；方案可被 host 准入与图编译接受。
- 预测侧联动：`khaen-plan-levels` 现在会把 crossover FIR 的幅度计入预测电平（未给 FIR 的
  lane 记 0 dB），所以 `mimo FIR → plan → predicted` 是一条可闭环的链。
- 退出码：0 成功 / 2 输入或配置错误（E_USAGE / E_IO / E_INPUT / E_FIR_PLAN_*） / 1 写失败。
- ⚠ 诚实边界：FIR 只按**幅度**参与预测；因果 FIR 的群延迟不改变幅度，但真机对齐/相时需要
  另行处理。FIR 的来源（合成场景或真机测量）与真机下发仍是 T42 设备侧流程（NOT_RUN）。

---

# khaen-scene-plan（mimo 报告 → 方案文件，离线；推荐路径）

mimo 一次运行会同时写出 B2/B3 两套 FIR；手动把全部 `fir/*.csv` 按文件名排序塞给
`khaen-fir-plan`，会把同一源的变体当成两条 lane。本工具按**报告里选定的变体**取 FIR：

    khaen-scene-plan --report out/single-point/scene-report.json \
        --fir-dir out/single-point/fir --out plan.bin --sample-rate 48000 \
        [--variant B3] [--block-size 128] [--channels N]

- 读 report.json（schema `khaen-mimo-sim-report/v1`），取 `outcome_variant`（`--variant` 可覆盖），
  只编译该变体 `fir_files` 列出的文件；文件按报告的 source 顺序映射成 lane 0..N-1，
  stdout 会打印 `variant` / `lanes` / `sources` / `sha256` / `graph_id`。
- `--fir-dir` 指向 `out/single-point/fir`；报告里 `path` 取文件名后在 `--fir-dir` 下查找。
- `--channels` 默认等于 lane 数；调大可在尾部保留恒等 lane。
- 退出码：0 成功 / 2 输入或配置错误（E_USAGE / E_IO / E_INPUT / E_FIR_PLAN_*） / 1 写失败。
- 与 `khaen-fir-plan` 的关系：本工具是推荐路径（变体与 lane 语义正确）；`khaen-fir-plan`
  是逐文件手动指定 lane 的兜底。
- ⚠ 诚实边界同 `khaen-fir-plan`：只按幅度参与预测，不含群延迟；真机测量/下发仍 NOT_RUN。

---

# khaen-cal-step（一键测量自检：L1 / L2 / L3，离线）

"明早 08:30 只跑命令、不改代码"用的自检 CLI：把采集链、扫频测量链、分频/FIR 三条判据
压成三个子命令。全部离线：只读 WAV、只写产物，不打开声卡、不发声、不连设备。

## L1 采集链自检

    khaen-cal-step l1 --wav quiet1.wav --wav quiet2.wav --wav quiet3.wav --out out/l1
    # 现场要现录时（显式给 --cmd，工具只接线、不猜设备）：
    khaen-cal-step l1 --wav rec.wav --out out/l1 --record-seconds 10 \
        --cmd "arecord -D hw:1,0 -f S32_LE -r 48000 -c 1 -d 10 rec.wav"

判据（CLI 可覆盖）：本底噪声 `<= --noise-max-dbfs`（默认 -70 dBFS A）、多文件 IR 峰位置漂移
`<= --drift-max-samples`（默认 1 样本）、多文件 1 kHz 电平极差 `<= --level-tolerance-db`（默认 0.2 dB）。

- 本底噪声 = 逐 8192 帧块（Hann、50% overlap）A 计权均方里**最安静的 5% 块**的平均；
  A 计权用 IEC 61672 解析式（1 kHz 归一 0 dB）。先录静音再放激励的文件也能正确取到安静段。
- 0 dBFS = 满幅正弦 RMS（-20 dBFS 振幅正弦读 -20.000 dBFS）；报告同时给 Z 计权与块中位数。
- 1 kHz 电平 = 1/3 oct 带（中心 1000 Hz，891..1122 Hz）的块中位数均方。
- 漂移：给 `--ref-wav`（播放用的扫频 WAV）时用参考激励反卷积 IR 的直达声峰位置差；
  不给时用两段采集的归一化互相关峰位差（method 写进报告）。
- `--record-seconds` 只是录音命令的超时预算（+20 s），工具本身不验证设备。

## L2 扫频 -> IR -> PEQ 拟合 -> 残差

    khaen-cal-step l2 --wav capture.wav --ref-wav sweep.wav --out out/l2
    # 没有 sweep WAV 时按参数合成同一条扫频当参考（与 khaen-sweep 同公式）：
    khaen-cal-step l2 --wav capture.wav --out out/l2 --sweep-seconds 5 --sweep-start-hz 20 --sweep-end-hz 20000

判据：拟合后残差 RMS `<= --residual-max-db`（默认 1.5 dB）。

- 复用 `khaen-calibration`：Farina 反卷积（deconvolve）、前 100 ms 直达声取 IR、
  `fit_peq`（模态段 + 宽带段 + 目标 FIR + trim/headroom）。
- 产物：`l2_ir.csv`（IR 样本）、`l2_peq.json`（`khaen-modal-peq/v1` 参数化 PEQ）、
  `l2_fit_report.json`（`khaen-peq-fit/v1` 完整报告）、`l2_residual.csv`（逐 1/24 oct
  预测-实测偏差 = "预测 vs 实测偏差"证据）。
- 残差口径：fit_peq 报告里 P 后残差 RMS，modal 带 [20,250] Hz 与 wide 带 [250,16000] Hz
  各一个，判定取较大者。

## L3 分频 / FIR 判据

    khaen-cal-step l3 --wav low.wav --wav high.wav --crossover-hz 80 --out out/l3
    # 支路是扫频录音时给参考激励：
    khaen-cal-step l3 --wav low.wav --wav high.wav --ref-wav sweep.wav --crossover-hz 80 --out out/l3
    # 单文件全频模式（只判交叉点连续性与群延迟恒定，不判两侧斜率）：
    khaen-cal-step l3 --wav full.wav --crossover-hz 80 --out out/l3

判据（CLI 可覆盖）：

| 判据 | 默认 | 口径 |
| --- | --- | --- |
| 交叉点两侧差 | <= 1 dB | 两支路在 fc 处的**绝对**电平差（同一采集增益下才有意义） |
| 斜率偏差 | <= 2 dB/oct | 低音 fc*2..fc*4、高音 fc/4..fc/2 的每 octave 幅度差与目标（-24 / +24 dB/oct，LR4）比 |
| 群延迟恒定 | <= 0.2 ms | 各自通带窗内 `-dphi/domega` 的极差 |

- 输入 WAV 是"该支路的冲激响应"时直接 FFT；是扫频录音时加 `--ref-wav` 先反卷积。
- 产物：`l3_response.csv`（逐 1/24 oct 的幅度/群延迟，两条支路并列）。

## 产物与退出码

每个 `--out DIR` 内：`lN.json` / `lN.md` + 证据 CSV/JSON。落盘 JSON 统一 schema：

    {"schema":"khaen-cal-step/v1","tool":"khaen-cal-step","step":"l1|l2|l3",
     "pass":bool,"criteria":{...},"measurements":{...},"warnings":[...],
     "artifacts":[{"path":"...","sha256":"..."}]}

- 每个产物**写盘前**先打印 `[write] <路径>`；报告里给每个产物的 sha256；
  报告 JSON 自身的 sha256 打在 stdout（`[lN] json sha256: ...`），便于人工留证。
- stdout 末尾给 `[lN] verdict: PASS|FAIL`、`criteria`、`measurements` 与一行 `[lN] summary: {json}`。
- 退出码：0 = 判据全过；1 = 判据未过（产物照样写）；2 = 用法/输入错误；3 = 写产物失败。

## 诚实边界

- 本工具只做**离线判定**：不录音（`--cmd` 除外，且由调用方显式给）、不发声、不下发方案、不碰设备。
- 判据是工程自检阈值（dBFS/样本/ms），不是声压级校准；真机测量、下发、复测仍是 T42 设备侧流程（NOT_RUN）。

---

# 相关：khaen-analyze（离线诊断工具链）

本 README 里的工具是**判定/证据路径**；测量前后的诊断（录音是否中途掉音、各带绝对电平、两段
录音的逐带 Δ）用 `crates/analyze` 的 `khaen-analyze`（纯 Rust，无 Python/numpy）：

    khaen-analyze envelope --wav baseline.wav --out envelope.json    # 前置质量门：先确认无掉音
    khaen-analyze spectrum --wav applied.wav  --out spectrum.json    # 各带绝对电平（dBFS）
    khaen-analyze compare --reference baseline.wav --measured applied.wav --out compare.json

- 口径：`compare` 的 `delta_db` 与 `khaen-band-levels` 的 `level_db` 逐位相同（同一份
  `khaen-calibration` 带功率实现）；本 README 的判定工具口径未变。
- ⚠ 顺序：2026-11-26 真机复测的首次基线录音在 4.3–4.9 s 中途掉音，导致全频 FAIL（最大 Δ 30.7 dB）。
  有掉音的录音不应进入 `khaen-band-levels` / `khaen-closed-loop-run` 判定；先跑 `envelope`。
- 用法 / 输出 schema / 限制见 `docs/ANALYSIS.md`。