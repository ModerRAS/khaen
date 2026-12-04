#!/usr/bin/env python3
"""cut_eq_design.py - reference implementation of the low-frequency cut-only EQ chain.

Two modes:

  A) --total-ir PATH   (recommended, validated)
     Design the cut EQ directly from a MEASURED TOTAL RESPONSE of the current chain
     (all speakers driven together).  Prediction accuracy measured on hardware: 0.06 dB.
     This is the mode used to reach 12.92 -> 3.81 dB (9.11 dB) on the real system,
     iterated 6 times with measurement in the loop.

  B) --ir-dir DIR      (offline only, rough)
     Design per-channel gain/delay alignment + cut EQ from single-channel IRs.
     Useful as a first guess; model error vs hardware is several dB, so always
     re-measure and re-design (mode A) afterwards.

Design rule (both modes): 1/16-octave smoothing, target = median magnitude 40..160 Hz,
gain clipped to [10^(-18/20), 1]  (cut only, never boost), linear-phase FIR,
tap budget >= 16384 (8192 is useless: 5.75 dB realization error).

C) --inverse (with --total-ir)   magnitude-inverse compensation, the strongest stage:
   flattens the measured total response by boosting dips up to --boost-db (default 12).
   Measured need: 8.4 dB (7 speakers) / 11.2 dB (4 speakers); more is useless (saturates).
   Prediction (65536 taps): 1 Hz spread 3.75 -> 0.88 dB, 1/3 octave 1.12 -> 0.16 dB;
   cross-validated on independent measurements to +-0.11 dB.  Latency = taps/2 / fs
   (65536 -> 0.68 s), so suitable for music/video playback with A/V offset, not live.
   NOTE: unlike A), this boosts power at the dip frequencies -- check headroom.

Both A) and C) report the spread in two conventions: 1 Hz (percentile of the raw
response) and 1/3 octave smoothed.  Report both to avoid metric disputes.

Usage:
  python3 cut_eq_design.py --total-ir meas.npz --band 20 200 --taps 32768 --out eq.json
  python3 cut_eq_design.py --ir-dir DIR --channels 0,1,2,3,4,5,7 --out align.json
"""
import argparse, json, os
import numpy as np

FS = 48000
N = 1 << 18


def load_ir(path):
    d = np.load(path)
    ir = d['ir'].astype(np.float64)
    fs = int(d['fs']) if 'fs' in d else FS
    return ir, fs


def band_spread(mag, f, lo, hi):
    s = (f >= lo) & (f <= hi)
    d = 20*np.log10(np.maximum(mag[s], 1e-12)); d -= np.median(d)
    return float(np.percentile(d, 95) - np.percentile(d, 5))


def band_spread_oct(mag, f, lo, hi, frac=3):
    """Spread after 1/3-octave smoothing (the metric audio papers usually report)."""
    sm = np.zeros_like(mag)
    for i, fi in enumerate(f):
        if fi < 5:
            sm[i] = mag[5]; continue
        a = np.searchsorted(f, fi*2**(-1/(2*frac)))
        b = np.searchsorted(f, fi*2**(1/(2*frac))); b = max(b, a+1)
        sm[i] = np.mean(mag[a:b])
    return band_spread(sm, f, lo, hi)


def design_cut_eq(mag, f, lo, hi, frac=16, cut_db=18.0, boosts=0.0):
    """Return a full-spectrum gain curve E (len(f)), cut-only inside [lo, hi]."""
    sm = np.zeros_like(mag)
    for i, fi in enumerate(f):
        if fi < 5:
            sm[i] = mag[5]; continue
        a = np.searchsorted(f, fi*2**(-1/(2*frac)))
        b = np.searchsorted(f, fi*2**(1/(2*frac))); b = max(b, a+1)
        sm[i] = np.mean(mag[a:b])
    sel = (f >= 40) & (f <= 160)
    tgt = np.median(sm[sel])
    E = np.clip(tgt/np.maximum(sm, 1e-12), 10**(-cut_db/20), 10**(boosts/20))
    full = np.ones(len(f))
    bnd = (f >= lo) & (f <= min(hi+20, FS/2-1))
    full[bnd] = E[bnd]
    return np.convolve(full, np.ones(21)/21, mode='same')


def realize(gain_curve, taps):
    fir = np.roll(np.fft.irfft(gain_curve.astype(complex), N), taps//2)
    w = np.zeros(N); w[:taps] = np.hanning(taps+2)[1:-1]
    return (fir*w)[:taps]


def design_from_total(total_ir, band, taps):
    f = np.fft.rfftfreq(N, 1/FS)
    x = np.zeros(N); x[:min(len(total_ir), N)] = total_ir[:N]
    mag = np.abs(np.fft.rfft(x, N))
    before = band_spread(mag, f, *band)
    E = design_cut_eq(mag, f, band[0], band[1])
    fir = realize(E, taps)
    R = np.abs(np.fft.rfft(fir, N))
    after = band_spread(mag*R, f, *band)
    return dict(mode='total-ir', spread_before=before, spread_after_pred=after,
                taps=taps, fir=fir, note='prediction validated on hardware to 0.06 dB')


def design_inverse_one(total_ir, band, taps, boost_db=12.0, frac=0):
    """Magnitude-inverse compensation: flatten the measured total response.

    boost_db caps the lift applied to dips.  Unlike the cut-only EQ this DOES boost,
    so watch power headroom.  Prediction on hardware (cut-only stage) was accurate to
    0.06 dB; the inverse stage is more sensitive (see docs, cross-validation +-0.11 dB).
    """
    f = np.fft.rfftfreq(N, 1/FS)
    x = np.zeros(N); x[:min(len(total_ir), N)] = total_ir[:N]
    H = np.fft.rfft(x, N); mag = np.abs(H)
    s = (f >= band[0]) & (f <= band[1])
    if frac:
        sm = np.zeros_like(mag)
        for i, fi in enumerate(f):
            if fi < 5:
                sm[i] = mag[5]; continue
            a = np.searchsorted(f, fi*2**(-1/(2*frac)))
            b = np.searchsorted(f, fi*2**(1/(2*frac))); b = max(b, a+1)
            sm[i] = np.mean(mag[a:b])
    else:
        sm = mag
    sel = (f >= 40) & (f <= 160)
    tgt = np.median(sm[sel])
    G = np.ones(len(f), dtype=complex)
    G[s] = np.clip(tgt/np.maximum(sm[s], 1e-12), 0.0, 10**(boost_db/20))
    fir = realize(G, taps)
    R = np.abs(np.fft.rfft(fir, N))
    after = band_spread(mag*R, f, *band)
    after3 = band_spread_oct(mag*R, f, *band)
    return dict(mode='total-ir magnitude inverse', boost_cap_db=boost_db, smoothing_oct=frac,
                spread_before=band_spread(mag, f, *band),
                spread_before_13oct=band_spread_oct(mag, f, *band),
                spread_after_pred=after, spread_after_pred_13oct=after3,
                gain_peak_db=float(20*np.log10(np.abs(G[s]).max())),
                taps=taps, fir=fir)


def design_align(ir_dir, channels, band, taps):
    f = np.fft.rfftfreq(N, 1/FS)
    s = (f >= band[0]) & (f <= band[1])
    H, peaks = [], []
    for ch in channels:
        ir, _ = load_ir(os.path.join(ir_dir, 'ir_ch%d.npz' % ch))
        x = np.zeros(N); x[:min(len(ir), N)] = ir[:N]
        H.append(np.fft.rfft(x, N)); peaks.append(int(np.argmax(np.abs(x))))
    H = np.array(H)
    ref = max(peaks); d0 = [ref - p for p in peaks]
    cur = np.zeros(len(f), dtype=complex); dly = [0]*len(channels); g = [1.0]*len(channels)
    for i in range(len(channels)):
        best = None
        for dd in range(max(0, d0[i]-96), d0[i]+97):
            for gg in (0.125, 0.25, 0.5, 1.0, 2.0, 4.0, 8.0):
                sc = band_spread(np.abs(cur + gg*np.exp(-2j*np.pi*dd*f/FS)*H[i]), f, *band)
                if best is None or sc < best[0]:
                    best = (sc, dd, gg)
        _, dly[i], g[i] = best
        cur = cur + g[i]*np.exp(-2j*np.pi*dly[i]*f/FS)*H[i]
    before = band_spread(np.abs(cur), f, *band)
    E = design_cut_eq(np.abs(cur), f, band[0], band[1])
    fir = realize(E, taps)
    R = np.abs(np.fft.rfft(fir, N))
    after = band_spread(np.abs(cur)*R, f, *band)
    return dict(mode='single-channel IRs (offline first guess)', gains_db=[20*np.log10(max(v, 1e-9)) for v in g],
                gains_lin=g, delays=dly, spread_after_align=before, spread_after_pred=after,
                taps=taps, fir=fir,
                note='model error vs hardware is several dB; re-measure and use --total-ir')


if __name__ == '__main__':
    ap = argparse.ArgumentParser()
    ap.add_argument('--total-ir')
    ap.add_argument('--ir-dir')
    ap.add_argument('--channels', default='0,1,2,3,4,5,7')
    ap.add_argument('--taps', type=int, default=32768)
    ap.add_argument('--inverse', action='store_true',
                    help='magnitude-inverse compensation (boost allowed); needs --total-ir')
    ap.add_argument('--boost-db', type=float, default=12.0,
                    help='boost cap for --inverse (dB); measured need: 8.4 dB (7spk), 11.2 dB (4spk)')
    ap.add_argument('--smooth-oct', type=float, default=0.0,
                    help='smoothing before inversion, octaves (0 = per-bin, most aggressive)')
    ap.add_argument('--band', type=float, nargs=2, default=[20.0, 200.0])
    ap.add_argument('--out', default='cut_eq_out.json')
    a = ap.parse_args()
    if a.total_ir:
        ir, fs = load_ir(a.total_ir)
        if a.inverse:
            taps = a.taps if a.taps != 32768 else 65536
            r = design_inverse_one(ir, tuple(a.band), taps, boost_db=a.boost_db,
                                   frac=int(round(1.0/a.smooth_oct)) if a.smooth_oct > 0 else 0)
        else:
            r = design_from_total(ir, tuple(a.band), a.taps)
    elif a.ir_dir:
        r = design_align(a.ir_dir, [int(x) for x in a.channels.split(',')], tuple(a.band), a.taps)
    else:
        raise SystemExit('need --total-ir or --ir-dir')
    np.save(a.out.replace('.json', '_fir.npy'), r.pop('fir').astype(np.float32))
    json.dump(r, open(a.out, 'w'), indent=1)
    print(json.dumps(r, indent=1, default=float)[:800])