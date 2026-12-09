# -*- coding: utf-8 -*-
"""两个扫频序列本身差在哪？"""
import sys, os, numpy as np
sys.path.insert(0, r'C:/WorkSpace/Audio/khaen/tools')
from khaen_lab import io, dsp
DATA=r'C:/WorkSpace/Audio/tmp/_lead'
for tag in ('sweep_hi','sweep_dec2'):
    x=np.load(os.path.join(DATA,tag+'.npy'))
    N=1<<20; ff=np.fft.rfftfreq(N,1/io.FS)
    S=np.abs(np.fft.rfft(x,N))
    print('%s: 时长 %.2f s  采样 %d'%(tag,len(x)/io.FS,len(x)))
    for lo,hi in ((40,50),(50,60),(60,100),(100,200),(200,500),(500,1000)):
        m=(ff>=lo)&(ff<hi)
        print('   %5d-%5d Hz: %6.1f dB'%(lo,hi,20*np.log10(S[m].mean()+1e-30)))
    # 瞬时频率范围
    print()
