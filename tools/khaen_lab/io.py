"""读写：UMIK 原始录音、扫频序列、22 通道播放 WAV。"""
from __future__ import annotations

import os
import wave

import numpy as np

FS = 48000.0
"""采样率。MOTU 与 UMIK-1 全链路固定 48 kHz。"""

N_SPEAKERS = 7
"""播放通道数：5.1.2 的 6 只卫星箱 + 1 只低音炮，共 7。不是 7 只低音炮。"""

SPEAKER_CHANNELS = (0, 1, 2, 3, 4, 5, 7)
"""7 个播放通道在 MOTU 上的物理位置（ch6 空着）。只有 ch7 是低音炮。"""

N_PLAY_CHANNELS = 22
"""MOTU 播放侧的通道数，WAV 必须写满 22 通道。"""


def load_umik_raw(path: str) -> np.ndarray:
    """读 UMIK-1 的原始录音（S24_3LE、2 通道、48 kHz），返回 (采样数, 2) 浮点。

    UMIK-1 只支持 S24_3LE + 2 通道 + 48 kHz，换别的格式 arecord 直接报错。
    """
    raw = np.fromfile(path, dtype=np.uint8)
    n = len(raw) // 6
    if n == 0:
        raise ValueError("%s 是空文件" % path)
    raw = raw[: n * 6].reshape(n, 2, 3).astype(np.int32)
    v = (raw[:, :, 0] | (raw[:, :, 1] << 8) | (raw[:, :, 2] << 16)).astype(np.int64)
    return np.where(v >= 8388608, v - 16777216, v) / 8388608.0


def load_mono(path: str) -> np.ndarray:
    """只要左声道（两路本来就一样，实测相关系数 1.0000）。"""
    return load_umik_raw(path)[:, 0]


def load_sweep(path: str) -> np.ndarray:
    """读扫频序列（.npy）。

    采集时用哪个扫频，分析时必须用同一个，否则反卷积结果全是错的。
    这正是「根据录音时长自动挑扫频」这个函数存在的理由。
    """
    return np.load(path)


def pick_sweep(sweep_dir: str, record_seconds: float) -> np.ndarray:
    """按录音时长挑对应的扫频文件。

    短采集（约 8-9 秒）配 3 秒扫频，长尾采集（约 17 秒）配 5 秒扫频。
    混用会让结果彻底错掉，而且错得「看起来很正常」。
    """
    if record_seconds > 12:
        return load_sweep(os.path.join(sweep_dir, "sweep_dec2.npy"))
    return load_sweep(os.path.join(sweep_dir, "sweep_hi.npy"))


def write_play_wav(path: str, signal_22ch: np.ndarray) -> None:
    """把 (采样数, 22) 的浮点信号写成 MOTU 能播的 24 位 WAV。"""
    if signal_22ch.shape[1] != N_PLAY_CHANNELS:
        raise ValueError("需要 %d 通道，拿到 %d" % (N_PLAY_CHANNELS, signal_22ch.shape[1]))
    d24 = (np.clip(signal_22ch, -1.0, 1.0) * 8388607).astype(np.int32)
    vv = d24 & 0xFFFFFF
    bb = np.stack([(vv & 0xFF), (vv >> 8) & 0xFF, (vv >> 16) & 0xFF], axis=2).astype(np.uint8)
    with wave.open(path, "wb") as w:
        w.setnchannels(N_PLAY_CHANNELS)
        w.setsampwidth(3)
        w.setframerate(int(FS))
        w.writeframes(bb.tobytes())
