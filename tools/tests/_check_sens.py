# -*- coding: utf-8 -*-
"""t10 对带限方式的敏感性：两种采集 × 四种带限。"""
import sys, os, numpy as np
from scipy.signal import fftconvolve
sys.path.insert(0, r'C:/WorkSpace/Audio/khaen/tools')
from khaen_lab import io, dsp
DATA=r'C:/WorkSpace/Audio/tmp/_lead'
def t10_from(hb):
    pk=int(np.argmax(np.abs(hb))); e=hb[pk:]**2
    cum=np.cumsum(e[::-1])[::-1]
    if cum[0]<=0: return float('nan')
    idx=np.where(cum<=0.1*cum[0])[0]
    return idx[0]/io.FS*1000 if len(idx) else float('nan')
def bp_fir(h,lo,hi,taps):
    n=np.arange(taps)-(taps-1)/2
    f=lambda fc: 2*fc/io.FS*np.sinc(2*fc/io.FS*n)*np.hamming(taps)
    return fftconvolve(h,f(hi)-f(lo),mode='same')
def bp_hard(h,lo,hi):
    N=len(h); ff=np.fft.rfftfreq(N,1/io.FS)
    return np.fft.irfft(np.fft.rfft(h)*((ff>=lo)&(ff<=hi)),N)
CASES=[('8s短采集','len_out/A0_flat3_r0'),('17s长采集','dec_out/D0_flat_r1')]
print('%-12s %10s %10s %10s %10s %10s'%('','硬切50-200','FIR2049','FIR8193','FIR32769','窄带60-160'))
print('-'*72)
for lab,rel in CASES:
    p=os.path.join(DATA,rel+'_umik.raw')
    y=io.load_mono(p); sw=io.pick_sweep(DATA,len(y)/io.FS); h=dsp.deconvolve(y,sw)
    r=[t10_from(bp_hard(h,50,200)), t10_from(bp_fir(h,50,200,2049)),
       t10_from(bp_fir(h,50,200,8193)), t10_from(bp_fir(h,50,200,32769)),
       t10_from(bp_fir(h,60,160,8193))]
    print('%-12s %10.1f %10.1f %10.1f %10.1f %10.1f'%(lab,*r))
print()
print('看两行是否接近：接近=方法稳健；差得多=方法本身有问题')
