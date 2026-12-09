"""khaen_lab —— 低频校准实验的常用工具。

为什么有这个包（2026-12-09）：
    之前的分析脚本全写在 tmp/_lead/bench/ 下，命名是 mk_xxx.py / an_xxx.py 这种，
    147 个文件里同一个「反卷积」写了十几遍、同一个「平坦度」写了七八遍，
    而且 tmp 是临时区、任务结束要删。这套东西是长期要用的，因此收进仓库。

模块划分：
    io        —— 读 UMIK 原始录音、扫频文件、写 22 通道播放 WAV
    dsp       —— 反卷积、线性带限、包络
    metrics   —— 平坦度 B、收尾时间 t(-10)、晚到能量、二次隆起检测
    qc        —— 采集质量检查（起振位置 / 完整性 / 峰值一致性）
    plotstyle —— 中文字体安全的绘图配置

重要：本包里的带限一律用「时域 FIR 线性卷积」，
不要用频域乘矩形窗——后者在循环缓冲区上会把带外能量绕到窗口另一端，
制造出假的「迟到能量」（2026-12-08 踩过，见 docs/algorithms/modal/METRICS.md §9）。
"""

__version__ = "0.1.0"

from . import io, dsp, metrics, qc, plotstyle  # noqa: F401

__all__ = ["io", "dsp", "metrics", "qc", "plotstyle"]
