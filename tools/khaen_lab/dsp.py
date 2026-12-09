"""信号处理：反卷积、线性带限、包络。"""
from __future__ import annotations

import numpy as np
from scipy.signal import fftconvolve, hilbert

from .io import FS

NFFT = 1 << 20
"""反卷积用的变换长度。

必须明显大于录音长度，否则会截断录音并引入循环卷绕。
17 秒录音 = 816000 点，2^20 = 1048576 点，够用。
"""

SWEEP_BAND = (38.0, 1100.0)
"""反卷积时保留的扫频频带。低于 38 Hz 没有有效激励。"""


def deconvolve(recording: np.ndarray, sweep: np.ndarray, nfft: int | None = None) -> np.ndarray:
    """扫频反卷积，返回冲激响应（长度 nfft）。

    参数
    ----
    recording : 录音
    sweep : 扫频序列，**必须和采集时用的是同一个**
    nfft : 变换长度。None 表示自动选：取不小于录音长度的 2 的幂。
           2026-12-09 修正：原先固定 2^19（10.9 s），而长尾采集是 17 s，
           np.fft.rfft(recording, nfft) 会把录音截断。虽然实测对平坦度影响不大，
           但截断本身就是错的，不能留。
    """
    if nfft is None:
        nfft = 1 << max(19, int(np.ceil(np.log2(max(len(recording), 2)))))
    ff = np.fft.rfftfreq(nfft, 1 / FS)
    s = np.fft.rfft(sweep, nfft)
    s = s * ((ff >= SWEEP_BAND[0]) & (ff <= SWEEP_BAND[1]))
    reg = 1e-3 * np.max(np.abs(s) ** 2)
    h = np.fft.rfft(recording, nfft) * np.conj(s) / (np.abs(s) ** 2 + reg)
    return np.fft.irfft(h, nfft)


def _lowpass_kernel(fc: float, taps: int) -> np.ndarray:
    n = np.arange(taps) - (taps - 1) / 2
    return 2 * fc / FS * np.sinc(2 * fc / FS * n) * np.hamming(taps)


def bandpass_linear(signal: np.ndarray, lo: float = 50.0, hi: float = 200.0,
                    taps: int = 8193) -> np.ndarray:
    """带限，用**时域 FIR 线性卷积**实现，不会绕回。

    为什么不用频域乘矩形窗：那样等价于对循环缓冲区做硬切，
    带外能量会绕到窗口另一端，凭空造出「窗口末尾的峰」。
    2026-12-08 就是这么误判的（METRICS.md §9）。
    """
    kernel = _lowpass_kernel(hi, taps) - _lowpass_kernel(lo, taps)
    return fftconvolve(signal, kernel, mode="same")


def envelope(signal: np.ndarray, smooth_ms: float = 8.0) -> np.ndarray:
    """Hilbert 解析信号的模，再滑动平均平滑。

    用来看「衰减形状」：是不是单调下降、有没有二次隆起。
    注意别用「累积能量百分比」代替它——累积量天生看不见「先降后升」。
    """
    env = np.abs(hilbert(signal))
    w = max(3, int(smooth_ms * 1e-3 * FS))
    return np.convolve(env, np.ones(w) / w, mode="same")


def db(x: np.ndarray, floor: float = 1e-30) -> np.ndarray:
    """转 dB。"""
    return 20 * np.log10(np.maximum(np.abs(x), floor))


def third_octave_levels(magnitude_sq: np.ndarray, freqs: np.ndarray,
                        centers) -> np.ndarray:
    """把功率谱归到 1/3 倍频程带，返回各带电平（dB）。"""
    out = []
    for fc in centers:
        m = (freqs >= fc / 2 ** (1 / 6)) & (freqs <= fc * 2 ** (1 / 6))
        if not np.any(m):
            out.append(-np.inf)
        else:
            out.append(float(10 * np.log10(np.mean(magnitude_sq[m]) + 1e-30)))
    return np.array(out)