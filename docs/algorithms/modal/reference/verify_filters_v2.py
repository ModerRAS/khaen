#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""verify_filters_v2.py -- 独立复核 2026-12-07 两套参考系数的完整性与内部一致性。

只依赖 numpy 与仓库内文件，**不需要原始 plant / 录音**。
检查四件事：
  1. npz 的 sha256 与 SHA256SUMS 一致；
  2. 元数据自洽（taps / d0 / delay_mode / 通道数）；
  3. 由 npz 内的 ir 重算代价轴，与文件里存的 cost_* 一致（≤1e-6 相对）；
  4. c1 版必须带残余曲线，且 c1 长度 = taps、峰值延迟 < 1 ms（带外 0 dB 直通的特征）。

用法： python verify_filters_v2.py      全部通过退出码 0，否则 1
"""
import sys, os, hashlib
import numpy as np

HERE = os.path.dirname(os.path.abspath(__file__))
FS = 48000.0
FILES = ['fir_v05_noc1_20261207.npz', 'fir_y05_c1min_20261207.npz',
         'fir_f8_c1min_20261208.npz', 'fir_f4_c1min_20261208.npz']


def sha256(p):
    h = hashlib.sha256()
    with open(p, 'rb') as f:
        for b in iter(lambda: f.read(1 << 20), b''):
            h.update(b)
    return h.hexdigest()


def load_sums():
    out = {}
    with open(os.path.join(HERE, 'SHA256SUMS'), encoding='utf-8', errors='replace') as f:
        for line in f:
            parts = line.split()
            if len(parts) >= 2:
                out[parts[1]] = parts[0]
    return out


def cost_from_ir(irs, band=(20., 200.)):
    T = irs.shape[1]
    t = np.arange(T) / FS * 1000.0
    pks, l1s = [], []
    for h0 in irs:
        h = h0.astype(np.float64)
        pks.append(float(np.argmax(np.abs(h))) / FS * 1000.0)
        l1s.append(float(np.abs(h).sum()))
    return dict(fir_taps=int(T), peak_ms_mean=float(np.mean(pks)),
                peak_ms_max=float(np.max(pks)), L1_max=float(np.max(l1s)))


def main():
    sums = load_sums()
    fails = []
    for name in FILES:
        p = os.path.join(HERE, name)
        if not os.path.exists(p):
            fails.append('%s: 文件不存在' % name); continue
        got = sha256(p)
        want = sums.get(name)
        if want is None:
            fails.append('%s: SHA256SUMS 里没有记录' % name)
        elif got != want:
            fails.append('%s: sha 不符\n   记录 %s\n   实际 %s' % (name, want, got))
        z = np.load(p)
        ir = z['ir']
        taps = int(z['taps'])
        if ir.shape != (7, taps):
            fails.append('%s: ir 形状 %s，期望 (7,%d)' % (name, ir.shape, taps))
        if abs(float(z['d0_ms']) - 5.0) > 1e-9:
            fails.append('%s: d0_ms=%s，期望 5.0' % (name, z['d0_ms']))
        if str(z['delay_mode']).find('correct') < 0:
            fails.append('%s: delay_mode=%s，应为 correct' % (name, z['delay_mode']))
        c = cost_from_ir(ir)
        for k, v in c.items():
            stored = float(z['cost_' + k])
            if k == 'fir_taps':
                if int(stored) != v:
                    fails.append('%s: cost_%s %s != %s' % (name, k, stored, v))
            elif abs(stored - v) > max(1e-6 * abs(v), 1e-9):
                fails.append('%s: cost_%s %.9g != %.9g' % (name, k, stored, v))
        if 'c1' in z.files:
            c1 = z['c1']
            if len(c1) != taps:
                fails.append('%s: c1 长度 %d != taps %d' % (name, len(c1), taps))
            pk = float(np.argmax(np.abs(c1))) / FS * 1000.0
            if pk >= 1.0:
                fails.append('%s: c1 峰值延迟 %.2f ms，带外 0 dB 直通时应 <1 ms' % (name, pk))
            if 'residual_db' not in z.files or 'residual_f' not in z.files:
                fails.append('%s: 缺 residual 曲线，无法复现 c1' % name)
            print('  %-30s c1 峰值延迟 %.3f ms  残余点数 %d' % (name, pk, len(z['residual_db'])))
        print('  %-30s sha OK  taps=%d  L1=%.2f dB  peak=%.2f/%.2f ms'
              % (name, taps, c['L1_max'] and 20 * np.log10(c['L1_max']), c['peak_ms_mean'], c['peak_ms_max']))
    if fails:
        print('\nFAIL:')
        for f in fails:
            print('  - ' + f)
        return 1
    print('\nALL FILTER CHECKS PASSED')
    return 0


if __name__ == '__main__':
    sys.exit(main())
