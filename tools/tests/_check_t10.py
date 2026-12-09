# -*- coding: utf-8 -*-
"""核实：收尾时间换用线性带限后，已发布的结论还成立吗？"""
import sys, os, numpy as np
sys.path.insert(0, r'C:/WorkSpace/Audio/khaen/tools')
from khaen_lab import io, dsp, metrics
DATA=r'C:/WorkSpace/Audio/tmp/_lead'
def t10_hardcut(impulse, lo=50., hi=200.):
    N=len(impulse); ff=np.fft.rfftfreq(N,1/io.FS)
    hb=np.fft.irfft(np.fft.rfft(impulse)*((ff>=lo)&(ff<=hi)),N)
    e=(hb**2)[::-1]; cum=np.cumsum(e)[::-1]
    pk=int(np.argmax(np.abs(hb)))
    idx=np.where(cum[pk:]<=0.1*cum[pk])[0]
    return idx[0]/io.FS*1000 if len(idx) else float('nan')
CFG=[('无处理','dec_out/D0_flat_r1'),('1024 MIMO 21ms','len_out/A1_noc1d_r0'),
     ('2048 MIMO 43ms','len_out/A2_noc1d_r0'),('1024+c1 43ms','len_out/H2_c1mind_r0'),
     ('2048+c1 43ms','len_out/G2_c1mind_r0'),('4096 MIMO 85ms','dec8b_out/E4_noc1_r0'),
     ('4096+c1 85ms','dec8b_out/F4c1_dec_r0'),('16384 MIMO 341ms','dec8b_out/E16_noc1_r0')]
print('%-22s %12s %12s %8s'%('配置','硬切(旧发布)','线性(新)','差异'))
for lab,rel in CFG:
    p=os.path.join(DATA,rel+'_umik.raw')
    if not os.path.exists(p): print('%-22s 缺'%lab); continue
    y=io.load_mono(p); sw=io.pick_sweep(DATA,len(y)/io.FS)
    h=dsp.deconvolve(y,sw)
    a=t10_hardcut(h); b=metrics.t10_ms(h)
    print('%-22s %12.1f %12.1f %8.1f'%(lab,a,b,b-a))
