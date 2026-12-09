# khaen/tools —— 校准实验常用工具

## 为什么有这个目录

2026-12-09 之前，低频校准的所有分析脚本都写在 `tmp/_lead/bench/` 下，
命名是 `mk_xxx.py` / `an_xxx.py` 这种，一共 **147 个文件**，其中：

- 「反卷积」重复实现了十几遍
- 「平坦度 B」重复实现了七八遍
- 每次画图都单独写一遍字体配置，所以中文全是方框
- `tmp/` 是临时区，按工作区规矩任务结束要删——**这些工具会随之消失**

这套东西是长期要用的，因此收进仓库，统一成一个包。

## 目录结构

```
tools/
├── khaen_lab/
│   ├── io.py         读写：UMIK 原始录音、扫频、22 通道播放 WAV
│   ├── dsp.py        反卷积、线性带限、包络
│   ├── metrics.py    平坦度 B、收尾时间 t(-10)、晚到能量、二次隆起检测
│   ├── qc.py         采集质量检查
│   └── plotstyle.py  中文字体安全的绘图配置
├── analyze.py        命令行：分析一批采集并打印表格
├── tests/
│   └── test_khaen_lab.py   自检（对标已发布数字）
└── README.md
```

## 快速使用

### 分析一批采集

```bash
python tools/analyze.py <采集目录> <扫频目录>
python tools/analyze.py <采集目录> <扫频目录> --pattern A1_ --json
```

输出：

```
采集                        平坦度dB    收尾ms   晚到能量% 二次隆起
A1_noc1d_r0                     4.29       38       2.0 无
```

### 在 Python 里用

```python
from khaen_lab import io, dsp, metrics

recording = io.load_mono("out/A1_noc1_r0_umik.raw")
sweep = io.pick_sweep("sweep_dir", len(recording) / io.FS)   # 自动配扫频
impulse = dsp.deconvolve(recording, sweep)

print(metrics.flatness_b(impulse))          # 平坦度
print(metrics.late_energy_fraction(impulse)) # 晚到能量
print(metrics.find_second_bump(impulse))    # 有没有「降下去又抬起来」
```

### 画图（中文不会变方框）

```python
import plotstyle
plotstyle.setup(11)
import matplotlib.pyplot as plt
import warnings
warnings.simplefilter("error", UserWarning)   # 缺字形直接失败
```

### 自检

```bash
python tools/tests/test_khaen_lab.py
```

会核对已发布的数字（平坦度 10.37 / 4.30 / 4.67 / 7.45 / 4.10，
晚到能量 1.7% / 2.0% / 5.5% / 27.9%）以及 QC 能不能拦住坏采集。
**改了本包的代码后必须跑这个。**

## 三条必须知道的坑

这些不是理论，是实际踩过的，写进代码注释和这里双保险：

### 1. 带限必须用「时域 FIR 线性卷积」，不能用频域乘矩形窗

在循环缓冲区上做硬切带通，会把带外能量**绕到窗口另一端**，
凭空造出「窗口末尾的峰」。2026-12-08 就是这么误判成「时间折叠」，
还写进了文档，第二天才更正。见 `METRICS.md` §9。

### 2. 「累积能量百分比」看不见「先降后升」

`late_energy_fraction()` 是累积量，衰减曲线中间怎么起伏它都无感。
用户 2026-12-09 问「为什么降一块又抬起来」，才发现这个问题拖了很久。
要查形状必须用 `find_second_bump()` 或直接画包络。

### 3. 「收尾时间 t(-10)」对带限方式极度敏感

同一个物理配置（不处理），换不同带限：

| 带限方式 | 结果 |
| --- | --- |
| 硬切 50–200 Hz | 64 ms |
| FIR 2049 点 | 37 ms |
| FIR 8193 点 | 49 ms |
| FIR 32769 点 | 59 ms |
| 窄带 60–160 Hz | 44 ms |

跨度 **25–64 ms**。物理上说得通：带通越窄、滤波器振铃越慢，
而 t10 量到的正是振铃。

**结论：t10 只能在同一方法、同一种采集内横向比较；绝对值不要写进结论；
只有大差异（> 20 ms）才可信。** 平坦度 B 和晚到能量对方法不敏感，可以放心用。

## 数据在哪

原始采集不在仓库里（WAV/RAW 是大文件，`.gitignore` 挡住了）：

- 本地：`C:\WorkSpace\Audio\tmp\_lead\` 下各 `*_out/` 目录
- 设备：N150 `/var/tmp/ver/out/`

分析结论写在 `docs/algorithms/modal/`，交接写在 `HANDOFF/`。
