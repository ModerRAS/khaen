"""采集质量检查。

2026-12-09 的事故：测量脚本里写的是
    if ref_level is None or abs(lvl - ref_level) <= 3.0: print('QC PASS')
调用时从不传参考电平，第一个条件恒真——任何采集都 PASS。
结果一次 aplay 晚启动 264 ms 的采集被当成有效数据，平坦度偏差 9.1 dB。

本模块的原则：**默认 FAIL，必须逐条通过才 PASS。**
"""
from __future__ import annotations

from dataclasses import dataclass

import numpy as np

from .io import FS


@dataclass
class QcResult:
    ok: bool
    reasons: list
    onset_s: float
    peak: float
    duration_s: float

    def __str__(self) -> str:
        state = "PASS" if self.ok else "FAIL: " + "; ".join(self.reasons)
        return "起振 %.2f s 峰值 %.3f 时长 %.1f s -> %s" % (
            self.onset_s, self.peak, self.duration_s, state)


def check_capture(recording: np.ndarray, expected_lead_s: float,
                  expected_total_s: float, ref_peak: float | None = None,
                  onset_tolerance=(-0.35, 0.60), peak_ratio: float = 0.7) -> QcResult:
    """检查一次采集是否可用。

    参数
    ----
    recording : 单声道录音
    expected_lead_s : 脚本设定的「先录多久再播」
    expected_total_s : 期望总时长
    ref_peak : 同批第一枪的峰值，用于比较；None 则跳过这一项
    onset_tolerance : 起振位置允许的偏差（秒，相对 expected_lead_s）
    peak_ratio : 峰值不得低于参考值的这个比例

    判据三条：
        1. 起振位置必须在 [lead+lo, lead+hi]
        2. 信号必须在录音结束前 0.5 s 回落（否则扫频被截断）
        3. 峰值不得低于参考峰值的 peak_ratio 倍
    """
    reasons = []
    w = int(0.05 * FS)
    smoothed = np.convolve(np.abs(recording), np.ones(w) / w, mode="same")
    peak = float(np.abs(recording).max())
    duration = len(recording) / FS

    if smoothed.max() <= 0:
        return QcResult(False, ["完全没有信号"], float("nan"), peak, duration)

    above = np.where(smoothed > smoothed.max() * 0.10)[0]
    onset = above[0] / FS if len(above) else float("nan")
    end = above[-1] / FS if len(above) else float("nan")

    lo = expected_lead_s + onset_tolerance[0]
    hi = expected_lead_s + onset_tolerance[1]
    if not (lo <= onset <= hi):
        reasons.append("起振 %.2f s 不在 [%.2f, %.2f]" % (onset, lo, hi))
    if not end < duration - 0.5:
        reasons.append("信号未在录音结束前回落（扫频可能被截断）")
    if abs(duration - expected_total_s) > 1.0:
        reasons.append("时长 %.1f s 与期望 %.1f s 不符" % (duration, expected_total_s))
    if ref_peak is not None and peak < peak_ratio * ref_peak:
        reasons.append("峰值 %.3f 低于参考 %.3f 的 %.0f%%"
                       % (peak, ref_peak, peak_ratio * 100))

    return QcResult(len(reasons) == 0, reasons, onset, peak, duration)
