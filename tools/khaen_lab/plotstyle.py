"""中文字体安全的绘图配置。

2026-12-09 用户指出：画的图上中文全是方框。
原因：matplotlib 默认字体不含中文字形，而脚本从没设 font.family。
本机 SimHei / Microsoft YaHei / SimSun 都装了，纯粹是没用上。

用法：
    import plotstyle
    plotstyle.setup(11)          # 必须在 import pyplot 之前调用
    import matplotlib.pyplot as plt

    import warnings
    warnings.simplefilter('error', UserWarning)   # 缺字形直接失败，不许静默出方框
"""
from __future__ import annotations

import matplotlib

matplotlib.use("Agg")

from matplotlib import font_manager as fm
from matplotlib import pyplot as plt

CJK_FONTS = ["Microsoft YaHei", "SimHei", "SimSun", "DengXian",
             "Source Han Sans JP", "Microsoft JhengHei", "KaiTi"]


def available_fonts() -> list:
    installed = {f.name for f in fm.fontManager.ttflist}
    return [f for f in CJK_FONTS if f in installed]


def setup(fontsize: int = 10) -> str:
    """配置中文字体，返回实际选中的字体名。"""
    picked = available_fonts()
    if not picked:
        raise RuntimeError("系统里没有可用的中文字体")
    plt.rcParams["font.family"] = "sans-serif"
    plt.rcParams["font.sans-serif"] = picked + ["DejaVu Sans"]
    # 负号默认用 Unicode 减号，缺字形时会变方框，关掉
    plt.rcParams["axes.unicode_minus"] = False
    plt.rcParams["font.size"] = fontsize
    plt.rcParams["figure.dpi"] = 110
    plt.rcParams["savefig.bbox"] = "tight"
    return picked[0]


def save(fig, path: str) -> str:
    """存图。配合 warnings.simplefilter('error') 可确保缺字形时直接失败。"""
    fig.savefig(path)
    plt.close(fig)
    return path
