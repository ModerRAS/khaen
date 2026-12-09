# -*- coding: utf-8 -*-
import sys, os, numpy as np
sys.path.insert(0, r'C:/WorkSpace/Audio/khaen/tools')
from khaen_lab import io, dsp, metrics
DATA=r'C:/WorkSpace/Audio/tmp/_lead'
for rel in ('len_out/A0_flat3_r0','len_out/A0_flat3_r1','dec_out/D0_flat_r0',
            'dec_out/D0_flat_r1','dec_out/D0_flat_r2'):
    p=os.path.join(DATA,rel+'_umik.raw')
    if not os.path.exists(p): continue
    y=io.load_mono(p); sec=len(y)/io.FS
    sw=io.pick_sweep(DATA,sec); h=dsp.deconvolve(y,sw)
    print('%-24s 时长%4.1fs B=%6.2f 晚到=%5.1f%% t10=%6.1fms'%(
        rel,sec,metrics.flatness_b(h),metrics.late_energy_fraction(h),metrics.t10_ms(h)))
