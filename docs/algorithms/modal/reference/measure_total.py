#!/usr/bin/env python3
"""measure_total.py -- measure the TOTAL response of whatever is currently playing
on the given ALSA devices, by playing an exponential sweep through the given MOTU
channels (all at once, or one by one) and deconvolving the UMIK recording.

Part of the closed loop: measure_total.py -> cut_eq_design.py --total-ir -> apply_fir.py -> measure_total.py

Example (all 7 channels at once, -24 dBFS each):
  python3 measure_total.py --play hw:CARD=UltraLitemk5 --rec hw:CARD=U18dB \
      --channels 0,1,2,3,4,5,7 --level-db -24 --out total.npz
"""
import argparse, subprocess, time, wave, numpy as np

FS = 48000

def sweep(T=5.0, f1=20.0, f2=20000.0, level_db=-24.0):
    n = int(T*FS); t = np.arange(n)/FS; k = np.log(f2/f1)
    x = np.sin(2*np.pi*f1*T/k*(np.exp(t/T*k)-1.0))
    f = int(0.01*FS); x[:f] *= np.linspace(0,1,f); x[-f:] *= np.linspace(1,0,f)
    return (10**(level_db/20.0))*x

def int24(a):
    v = np.rint(np.clip(a,-1,1)*8388607.0).astype(np.int32)
    hb = np.ascontiguousarray((v & 0xFFFFFF).astype('<u4'))
    return hb.view(np.uint8).reshape(-1,4)[:,:3].tobytes()

def write_wav(path, sig, channels, nch=22):
    arr = np.zeros((len(sig), nch)); 
    for c in channels: arr[:, c] = sig
    with wave.open(path,'wb') as w:
        w.setnchannels(nch); w.setsampwidth(3); w.setframerate(FS); w.writeframes(int24(arr.ravel()))

def read_capture(path, ncap=2):
    d = open(path,'rb').read(); m = (len(d)//(3*ncap))*(3*ncap)
    a = np.frombuffer(d[:m], dtype=np.uint8).reshape(-1,3).astype(np.int32)
    v = a[:,0] | (a[:,1]<<8) | (a[:,2]<<16)
    v = np.where(v >= (1<<23), v-(1<<24), v).astype(np.float64)/8388608.0
    return v.reshape(-1, ncap)

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--play', default='hw:CARD=UltraLitemk5')
    ap.add_argument('--rec', default='hw:CARD=U18dB')
    ap.add_argument('--channels', default='0,1,2,3,4,5,7')
    ap.add_argument('--level-db', type=float, default=-24.0)
    ap.add_argument('--seconds', type=float, default=5.0)
    ap.add_argument('--out', required=True)
    a = ap.parse_args()
    chs = [int(c) for c in a.channels.split(',') if c.strip()]
    sw = sweep(T=a.seconds, level_db=a.level_db)
    wav, raw = '/var/tmp/_sweep.wav', '/var/tmp/_cap.raw'
    write_wav(wav, sw, chs)
    lead, tail = 1.5, 4.0
    dur = int(lead + len(sw)/FS + tail) + 1
    rec = subprocess.Popen(['arecord','-D',a.rec,'-f','S24_3LE','-r',str(FS),'-c','2',
                            '-t','raw','-d',str(dur),raw],
                           stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    time.sleep(lead)
    subprocess.run(['aplay','-D',a.play,'-f','S24_3LE','-c','22','-r',str(FS),wav],
                   capture_output=True, text=True)
    rec.communicate()
    cap = read_capture(raw)
    N = 1<<19
    seg = np.zeros(N); L = min(len(cap), N); seg[:L] = cap[:L,0]
    S = np.fft.rfft(np.pad(sw,(0,N-len(sw))), N)
    reg = 1e-3*np.max(np.abs(S)**2)
    ir = np.fft.irfft(np.fft.rfft(seg,N)*np.conj(S)/(np.abs(S)**2+reg), N)
    np.savez(a.out, ir=ir.astype(np.float32), fs=FS, channels=np.array(chs),
             level_db=a.level_db, mic_peak=float(np.abs(cap).max()))
    f = np.fft.rfftfreq(N,1/FS); A = np.abs(np.fft.rfft(ir)); s = (f>=20)&(f<=200)
    d = 20*np.log10(np.maximum(A[s],1e-12)); d -= np.median(d)
    print('saved %s  mic_peak %.4f  spread(1Hz) %.2f dB' % (a.out, np.abs(cap).max(),
          np.percentile(d,95)-np.percentile(d,5)))

if __name__ == '__main__':
    main()
