# khaen-render

把设计产物（FIR）+ 校准产物（每声道每 1/3 倍频程的实测 dB SPL）渲染成 22 声道 /
48 kHz / **S24_3LE** 的测量播放 WAV。

纯 std、零外部依赖；不碰 ALSA、不播放、不访问设备。

## 1. 为什么要有它

2026-12-09 一天里，这件事由一次性 Python 脚本代劳，出了三个问题：

| # | 事故 | 根因 | 本 crate 的对策 |
| --- | --- | --- | --- |
| 1 | 七只喇叭实测声压级从 51.2 到 64.5 dB SPL，天空声道明显偏响 | 按**数字峰值**归一化（全部压到 0.90 = -0.9 dBFS） | 增益只从校准产物的 dB SPL 反算；数字峰值根本不参与电平决策 |
| 2 | 3 秒扫频段里低音炮测到的是本底噪声（比其它低 42 dB） | 低音炮带**自动唤醒**，扫频开始时它还没醒 | 强制前置 N 秒 25–90 Hz 噪声唤醒段，与正式信号之间留静音 |
| 3 | MOTU 输入被打到满量程（137 个样本顶住） | 没有峰值上限 | `peak_ceiling_dbfs` 是**必填项**；触发限幅要报告，欠目标 SPL 时**非零退出** |

一句话：**电平只认校准产物，峰值必须有上限，缺一样就失败，不许假成功。**

## 2. 用法

```text
khaen-render render <spec.json> [-o out.wav] [--dry-run] [--allow-shortfall]
                              [--wake-seconds N] [--wake-channels 7] [--no-wake]
khaen-render inspect <file.wav> [--band 50,200] [--channel 7]...
khaen-render bands   <file.wav> --channel 7 --grid        # 或 --band 50,200
khaen-render help
```

退出码：`0` 全部达标；`2` 用法/输入错误；`3` 渲染完成但**有声道未达目标 SPL**
（文件仍会写出供诊断，但那份文件不可用于测量）。

`inspect` 从写出来的字节回读，报每声道峰值 / 活动起止 / 最长连续发声 / 频段电平；
`bands` 量某个 WAV 某频段的电平 —— **它就是校准产物里 `reference_dbfs` 的来源**。

## 3. 输入：spec.json

```json
{
  "sample_rate": 48000,
  "output_channels": 22,
  "target_spl_db": 80.0,
  "target_band_hz": [50, 200],
  "spl_tolerance_db": 0.5,
  "peak_ceiling_dbfs": -24.0,
  "max_gain_db": 30.0,
  "sweep": {"path": "sweep_3s.f64", "format": "f64le", "sample_rate": 48000},
  "filters": {"mode": "fir",
              "speakers": [{"speaker": 0, "taps": {"path": "fir0.json"}}]},
  "speakers": [
    {"speaker": 0, "channel": 0, "role": "lf",
     "bands": [{"hz": 50, "spl_db": 63.2, "reference_dbfs": -30.0},
               {"hz": 63, "spl_db": 64.0, "reference_dbfs": -30.0}]},
    {"speaker": 6, "channel": 7, "role": "sub",
     "bands": [{"hz": 50, "spl_db": 51.2, "reference_dbfs": -30.0}]}
  ],
  "wake": {"enabled": true, "seconds": 8.0, "band_hz": [25, 90],
           "level_dbfs": -24.0, "gap_seconds": 0.5, "channels": [7]}
}
```

| 字段 | 必填 | 默认 | 说明 |
| --- | --- | --- | --- |
| `sample_rate` | ✓ | — | 48000（设备固定；测试里可用别的值） |
| `output_channels` | ✓ | — | 22 |
| `target_spl_db` | ✓ | — | 目标声压级（dB SPL，@1 m 口径由校准产物决定） |
| `target_band_hz` | ✓ | — | 判定 SPL 的频段；落在其中的校准点参与计算 |
| `peak_ceiling_dbfs` | ✓ | **无默认** | 数字峰值上限，必须 ≤ 0 dBFS |
| `spl_tolerance_db` | | 0.5 | 允许欠额；超过就算"未达标" |
| `max_gain_db` | | 30 | 单声道增益上限；超过直接报错（别靠加增益硬顶） |
| `sweep` | ✓ | — | `path`（`.json` / `.f64` / `.f32`）或 `samples` 内联数组 |
| `filters` | | `{"mode":"none"}` | `fir` 模式要求每个 speaker 都有 taps |
| `speakers[].band` | ✓ | — | `{hz, spl_db, reference_dbfs}`，hz 必须严格递增 |
| `speakers[].role` | | `lf` | `lf` / `sub` / `hf`；`sub` 决定唤醒段默认打给谁 |
| `wake` | | 见下 | 省略 = 开启、8 s、25–90 Hz、0.5 s 间隔、峰值 = 上限 |

相对路径一律相对 **spec 文件所在目录** 解析。

`npz/npy` 不解析（不引额外依赖）。导出成 raw 只要一行：

```bash
python -c "import numpy as np,sys; np.load('sweep_hi.npy').astype('<f8').tofile('sweep_3s.f64')"
```

## 4. 电平口径（务必与校准产物一致）

全 crate 统一：**频段电平 dBFS = 该频段内等效满幅正弦的峰值电平**，即

```text
level_dbfs = 10*log10( 2 * ms_band )        ms_band = 该频段内信号的均方
```

一个满幅正弦落在某频段读 `0.0 dBFS`，半幅读 `-6.02 dBFS`。

校准产物里的 `reference_dbfs` 必须是**同口径**的、校准那次播放信号在该频段的电平，
用本工具的 `bands --grid` 量出来即可。增益由下式解出：

```text
预计 SPL(g) = 10*log10( 2 * Σ_i ms_i * 10^(sens_i/10) ) + g
sens_i      = spl_cal_i - reference_dbfs_i      第 i 个 1/3 倍频程的灵敏度
ms_i        = 本次要放的信号（扫频过 FIR 之后）在第 i 个频段的均方
令 预计 SPL(g) = target_spl_db  →  g
```

所以"扫频文件自己的幅度"不影响正确性（它只影响 g 的大小），更**不允许**拿数字峰值当电平依据。

## 5. 几个刻意的取舍

- **限幅只能全局统一缩放**，不按声道各自限。七只喇叭是一个 MIMO 联合方案，声道间相对
  幅度就是"设计"本身；各自限幅等于偷偷改设计，测量结果不可比对。
- **唤醒段不走设计 FIR**。设计的 FIR 是针对测量频段优化的（常带高通/抵消），唤醒噪声过一遍
  可能被滤掉，正好违背它存在的目的；这里直通、独立控电平、峰值夹在上限之内。
- **唤醒段与正式信号之间留静音**。不留的话"唤醒+扫频"是一段连续发声，khaen-sound 的
  10 秒连续发声闸门会判成一段超长发声；测量端也靠这段静音分离两段。
- **预计 SPL 从最终样点重新量**，不是把目标值抄一遍。增益算错会当场出现在"偏差"列。
- **唤醒段报两个数**：峰值 dBFS（受上限约束的量）和频带实测 dBFS（真正决定能不能唤醒的量）。
  宽带噪声在这两者之间差 15–20 dB，只报峰值会让人以为它跟扫频一样响。

## 6. 边界 / 未做

- 只生成文件，不播放、不碰设备、不排队（出声要走 khaen-sound 的闸门）。
- 只支持整数 PCM WAV 读取（8/16/24/32 bit），不支持浮点 WAV、RF64、>4 GiB。
- 不解析 `.npy/.npz`（见 §3）。
- 唤醒段频带/时长是固定参数，不做"探测低音炮是否已醒"的闭环。
