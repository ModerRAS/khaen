#!/usr/bin/env python3
"""apply_fir.py -- convolve every channel of a 22-channel WAV with one common FIR.

  python3 apply_fir.py --base play.wav --fir eq_fir.npy --out play_eq.wav --peak-db -6
"""
import argparse, wave, numpy as np

FS = 48000

def read_wav(path, nch=22):
    w = wave.open(path,'rb'); nf = w.getnframes(); raw = w.readframes(nf); w.close()
    a = np.frombuffer(raw, dtype=np.uint8).reshape(-1,3).astype(np.int32)
    v = a[:,0] | (a[:,1]<<8) | (a[:,2]<<16)
    v = np.where(v >= (1<<23), v-(1<<24), v).astype(np.float64)/8388608.0
    return v.reshape(-1, nch)

def int24(a):
    v = np.rint(np.clip(a,-1,1)*8388607.0).astype(np.int32)
    hb = np.ascontiguousarray((v & 0xFFFFFF).astype('<u4'))
    return hb.view(np.uint8).reshape(-1,4)[:,:3].tobytes()

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--base', required=True)
    ap.add_argument('--fir', required=True, help='.npy with the common FIR')
    ap.add_argument('--out', required=True)
    ap.add_argument('--peak-db', type=float, default=-6.0)
    a = ap.parse_args()
    sig = read_wav(a.base); fir = np.load(a.fir).astype(np.float64)
    M = 1 << int(np.ceil(np.log2(len(sig)+len(fir)+1)))
    F = np.fft.rfft(fir, M); L = len(sig)+len(fir)
    out = np.zeros((L, sig.shape[1]))
    for ch in range(sig.shape[1]):
        if np.any(sig[:,ch]):
            out[:,ch] = np.fft.irfft(np.fft.rfft(sig[:,ch],M)*F, M)[:L]
    nz = np.where(np.abs(out).max(axis=1) > 1e-5)[0]
    if len(nz): out = out[:nz[-1]+int(0.3*FS)]
    out = out/max(np.abs(out).max(),1e-12)*10**(a.peak_db/20.0)
    with wave.open(a.out,'wb') as w:
        w.setnchannels(sig.shape[1]); w.setsampwidth(3); w.setframerate(FS)
        w.writeframes(int24(out.ravel()))
    print('wrote %s  %.2f s  peak %.1f dBFS' % (a.out, len(out)/FS, a.peak_db))

if __name__ == '__main__':
    main()
