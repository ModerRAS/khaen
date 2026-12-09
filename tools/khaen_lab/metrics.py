"""指标：平坦度 B、收尾时间 t(-10)、晚到能量、二次隆起。

这些是本项目反复用到的判据，定义见 docs/algorithms/modal/METRICS.md。
每个函数都写清楚「这个指标看不见什么」，避免再用错。
"""
from __future__ import annotations

import numpy as np

from .dsp import bandpass_linear, envelope, third_octave_levels
from .io import FS

FLATNESS_BANDS = (50, 63, 80, 100, 125, 160, 200)
"""平坦度用的 7 个 1/3 倍频程中心频率。"""


def flatness_b(impulse: np.ndarray, nfft: int = 1 << 19) -> float:
    """平坦度 B：50-200 Hz 内 7 个 1/3 倍频程电平的 (95 分位 - 5 分位)。

    越小越好。数值小 = 各频段音量接近 = 不轰不薄。

    看不见什么：完全看不见时间行为。一个又平又拖的系统 B 也可以很小。
    """
    spec = np.abs(np.fft.rfft(impulse, nfft)) ** 2
    freqs = np.fft.rfftfreq(nfft, 1 / FS)
    levels = third_octave_levels(spec, freqs, FLATNESS_BANDS)
    return float(np.percentile(levels, 95) - np.percentile(levels, 5))


def late_energy_fraction(impulse: np.ndarray, after_ms: float = 100.0) -> float:
    """峰值之后 after_ms 毫秒，还剩多少比例的能量（%）。

    这是「听起来像有回音」的量化，越小越好。

    看不见什么：看不见「先降后升」——它是累积量，只要总能量对，
    中间怎么起伏它都无感。要查形状必须用 decay_shape()。
    """
    peak = int(np.argmax(np.abs(impulse)))
    energy = impulse ** 2
    total = energy.sum()
    if total <= 0:
        return float("nan")
    start = peak + int(after_ms * 1e-3 * FS)
    return float(100 * energy[start:].sum() / total)


def t10_ms(impulse: np.ndarray, band=(50.0, 200.0)) -> float:
    """收尾时间 t(-10)：50-200 Hz 带限能量衰减到峰值 1/10 所需毫秒数。

    越小越好。房间自身约 48-49 ms。

    看不见什么：同样是累积量，看不见二次隆起。
    """
    hb = bandpass_linear(impulse, band[0], band[1])
    n = len(hb)
    energy = (hb ** 2)[::-1]
    cumulative = np.cumsum(energy)[::-1]
    peak = int(np.argmax(np.abs(hb)))
    if peak >= len(cumulative) or cumulative[peak] <= 0:
        return float("nan")
    below = np.where(cumulative[peak:] <= 0.1 * cumulative[peak])[0]
    return float(below[0] / FS * 1000) if len(below) else float("nan")


def find_second_bump(impulse: np.ndarray, band=(50.0, 200.0),
                     within_ms: float = 600.0, min_prominence_db: float = 3.0,
                     smooth_ms: float = 8.0):
    """检测衰减包络里的「先降后升」，返回**最显著**的那次抬升。

    返回 (谷位置ms, 二次峰ms, 抬升dB)；找不到返回 None。

    为什么需要它：用户 2026-12-09 报告「音量降一块又抬起来」，
    而 late_energy_fraction() 是累积量，完全看不出来。

    三个坑（都踩过）：
    1. 比较必须在 **dB 域**。早先拿阈值在线性幅度上比，1 dB 被当成 6 dB。
    2. 必须取**最显著**的抬升，不能取第一个：早期版本遇到最早的小起伏就 return，
       把 341 ms 档那个 20 dB 的大鼓包（300 ms 处）整个漏掉。
    3. 必须避开信号两端：滑动平均在边界会被压低，制造出假谷假峰。
       这里裁掉两端各 60 ms 再找。
    """
    from scipy.signal import find_peaks

    hb = bandpass_linear(impulse, band[0], band[1])
    env = envelope(hb, smooth_ms)
    peak = int(np.argmax(env))
    if env[peak] <= 0:
        return None

    seg = env[peak: peak + int(within_ms * 1e-3 * FS)]
    level_db = 20 * np.log10(seg / seg[0] + 1e-30)

    # 裁掉两端：滑动平均在边界不可靠
    margin = int(60e-3 * FS)
    if len(level_db) < 2 * margin + 100:
        return None
    smooth = np.convolve(level_db, np.ones(25) / 25, mode="same")
    core = smooth[margin:-margin]
    offset = margin

    crests, props = find_peaks(core, prominence=min_prominence_db)
    best = None
    for k, c in enumerate(crests):
        left = int(props["left_bases"][k])
        rise = core[c] - core[left]
        if best is None or rise > best[2]:
            best = ((left + offset) / FS * 1000, (c + offset) / FS * 1000, float(rise))
    return best


def summary(impulse: np.ndarray) -> dict:
    """一次算齐三个常用指标。"""
    bump = find_second_bump(impulse)
    return {
        "flatness_b_db": flatness_b(impulse),
        "t10_ms": t10_ms(impulse),
        "late_energy_pct": late_energy_fraction(impulse),
        "second_bump": bump,
    }