#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""play_rec_qc.py -- 扫频测量的一次「播放+采集」，带时长自适应与电平 QC。

为什么需要它（2026-12-05 真机事故）：
  旧脚本用固定 DUR=5.0 s 采集：
    * 任何长于 5 s 的播放文件都会被截尾（m16c1 是 5.34 s，一直被截掉 0.34 s）；
    * 更糟的是 aplay 偶尔启动延迟 1 s 以上，采集只覆盖到扫频尾部，
      反卷积仍会返回一个「看起来正常」的 IR —— 当天 flat 一度读出 31.97 dB
      （正确值 12.09 dB），如果不是同一配置连测两次根本发现不了。

做法：
  1. 采集时长按文件实际长度算：LEAD + dur + TAIL（不是常数）；
  2. 采完立刻算 UMIK 的 rms；与参考电平差 >3 dB 自动重录一次；
     两次都不过就退出码 2，**明确标记这条数据不可用**，不要让坏数据流进分析。

用法：
  python3 play_rec_qc.py <play.wav> <outdir> <tag> [参考 rms dBFS]

设备：UMIK-1 = hw:CARD=U18dB（只能 S24_3LE/2ch/48k）；
      MOTU    = hw:CARD=UltraLitemk5（22ch 播放；采集须 -c 10..20）。
"""
import subprocess, time, sys, os, wave
import numpy as np

wav, outdir, tag = sys.argv[1], sys.argv[2], sys.argv[3]
ref_level = float(sys.argv[4]) if len(sys.argv) > 4 else None
LEAD, TAIL = 2.0, 3.0
with wave.open(wav) as w:
    dur = w.getnframes() / float(w.getframerate())
total = LEAD + dur + TAIL
os.makedirs(outdir, exist_ok=True)


def record(suffix=''):
    procs = []
    for name, dev, nch, extra in (('umik', 'hw:CARD=U18dB', 2, []),
                                  ('motu', 'hw:CARD=UltraLitemk5', 20,
                                   ['--period-size=1024', '--buffer-size=16384'])):
        path = os.path.join(outdir, '%s%s_%s.raw' % (tag, suffix, name))
        cmd = (['arecord', '-D', dev, '-f', 'S24_3LE', '-c', str(nch),
                '-r', '48000', '-t', 'raw'] + extra + ['-d', str(int(np.ceil(total))), path])
        procs.append((name, subprocess.Popen(cmd), path))
    time.sleep(LEAD)
    subprocess.run(['aplay', '-D', 'hw:CARD=UltraLitemk5', '-f', 'S24_3LE',
                    '-c', '22', '-r', '48000', wav], check=True)
    out = {}
    for name, p, path in procs:
        p.wait()
        out[name] = path
    return out


def rms_dbfs(path, nch=2):
    raw = np.fromfile(path, dtype=np.uint8)
    n = len(raw) // (3 * nch)
    raw = raw[:n * 3 * nch].reshape(n, nch, 3).astype(np.int32)
    v = (raw[:, :, 0] | (raw[:, :, 1] << 8) | (raw[:, :, 2] << 16)).astype(np.int64)
    v = np.where(v >= 8388608, v - 16777216, v) / 8388608.0
    return 20 * np.log10(np.sqrt((v[:, 0] ** 2).mean()) + 1e-30)


def main():
    made = record()
    lvl = rms_dbfs(made['umik'])
    print('capture rms %.1f dBFS (dur %.2fs, record %.2fs)' % (lvl, dur, total))
    if ref_level is None or abs(lvl - ref_level) <= 3.0:
        print('QC PASS')
        return 0
    print('QC FAIL: level off by %.1f dB vs reference %.1f -- retrying once'
          % (lvl - ref_level, ref_level))
    made = record('_r2')
    lvl2 = rms_dbfs(made['umik'])
    print('retry capture rms %.1f dBFS' % lvl2)
    if abs(lvl2 - ref_level) <= 3.0:
        for name in ('umik', 'motu'):
            os.replace(os.path.join(outdir, '%s_r2_%s.raw' % (tag, name)),
                       os.path.join(outdir, '%s_%s.raw' % (tag, name)))
        print('QC PASS after retry')
        return 0
    print('QC FAIL twice -- data recorded, DO NOT USE')
    return 2


if __name__ == '__main__':
    sys.exit(main())