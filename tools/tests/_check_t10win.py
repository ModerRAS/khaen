# -*- coding: utf-8 -*-
"""查：t10 受不受「积分到缓冲区末尾」的噪声尾巴影响？
做法：限制积分窗口，看 t10 是否稳定。"""
import sys, os, numpy as np
sys.path.insert(0, r'C:/WorkSpace/Audio/khaen/tools')
from khaen_lab import io, dsp
DATA=r'C:/WorkSpace/Audio/tmp/_lead'
def t10_window(impulse, win_ms=None, lo=50., hi=200.):
    hb=dsp.bandpass_linear(impulse,lo,hi)
    pk=int(np.argmax(np.abs(hb)))
    e=hb[pk:]**2
    if win_ms is not None:
        n=int(win_ms*1e-3*io.FS)
        if n<len(e): e=e[:n]
    cum=np.cumsum(e[::-1])[::-1]
    if cum[0]<=0: return float('nan')
    idx=np.where(cum<=0.1*cum[0])[0]
    return idx[0]/io.FS*1000 if len(idx) else float('nan')
CASES=[('8s 短采集  A0_flat3_r0','len_out/A0_flat3_r0'),
       ('17s 长采集 D0_flat_r1','dec_out/D0_flat_r1')]
print('%-24s %10s %10s %10s %10s'%('采集','不设限','500ms','1000ms','2000ms'))
print('-'*70)
for lab,rel in CASES:
    p=os.path.join(DATA,rel+'_umik.raw')
    y=io.load_mono(p); sw=io.pick_sweep(DATA,len(y)/io.FS); h=dsp.deconvolve(y,sw)
    vals=[t10_window(h,None),t10_window(h,500),t10_window(h,1000),t10_window(h,2000)]
    print('%-24s %10.1f %10.1f %10.1f %10.1f'%(lab,*vals))
print()
print('若「不设限」两列差得多、而有限窗口一致 -> 说明 t10 被噪声尾巴污染')
