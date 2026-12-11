use std::f64::consts::PI;

use crate::fft::Fft;

pub fn next_pow2(mut n: usize) -> usize {
    let mut p = 1usize;
    while p < n {
        p <<= 1;
    }
    p
}

pub fn argmax_abs(x: &[f64]) -> usize {
    let mut p = 0usize;
    let mut m = -1.0f64;
    for i in 0..x.len() {
        let a = x[i].abs();
        if a > m {
            m = a;
            p = i;
        }
    }
    p
}

/// 窗函数 sinc 低通（Hamming 窗），线性相位。
pub fn lowpass_kernel(fc: f64, taps: usize, fs: f64) -> Vec<f64> {
    let mid = (taps as f64 - 1.0) / 2.0;
    (0..taps)
        .map(|i| {
            let x = 2.0 * fc / fs * (i as f64 - mid);
            let sinc = if x.abs() < 1e-12 { 1.0 } else { (PI * x).sin() / (PI * x) };
            let ham = 0.54 - 0.46 * (2.0 * PI * (i as f64) / ((taps - 1) as f64)).cos();
            2.0 * fc / fs * sinc * ham
        })
        .collect()
}

/// 线性卷积，返回与输入等长（居中切）。
pub fn fft_conv_same(sig: &[f64], ker: &[f64]) -> Vec<f64> {
    let n = next_pow2(sig.len() + ker.len() - 1);
    let fft = Fft::new(n);
    let mut a = fft.forward_real(sig);
    let b = fft.forward_real(ker);
    for k in 0..n {
        a[k] = (
            a[k].0 * b[k].0 - a[k].1 * b[k].1,
            a[k].0 * b[k].1 + a[k].1 * b[k].0,
        );
    }
    fft.inverse(&mut a);
    let st = (ker.len() - 1) / 2;
    (0..sig.len()).map(|i| a[st + i].0).collect()
}

/// 线性相位带通（时域 FIR，不用频域硬切，避免循环绕回）。
pub fn bandpass(sig: &[f64], lo: f64, hi: f64, taps: usize, fs: f64) -> Vec<f64> {
    let kl = lowpass_kernel(lo, taps, fs);
    let kh = lowpass_kernel(hi, taps, fs);
    let ker: Vec<f64> = (0..taps).map(|i| kh[i] - kl[i]).collect();
    fft_conv_same(sig, &ker)
}

/// 以峰值前 pre 个采样为起点，截一段长度 n 的窗（尾部补零）。
pub fn segment_around_peak(hb: &[f64], n: usize, pre: usize) -> (Vec<f64>, usize) {
    let pk = argmax_abs(hb);
    let mut seg = vec![0.0f64; n];
    let start = pk.saturating_sub(pre);
    let take = n.min(hb.len() - start);
    seg[..take].copy_from_slice(&hb[start..start + take]);
    (seg, pk)
}

/// 扫频反卷积，返回冲激响应（长度 nfft）。
pub fn deconvolve(rec: &[f64], sweep: &[f64], fs: f64, band: (f64, f64)) -> Vec<f64> {
    let nfft = next_pow2(rec.len().max(2)).max(1 << 19);
    let fft = Fft::new(nfft);
    let mut s = fft.forward_real(sweep);
    let mut maxp = 0.0f64;
    for k in 0..nfft / 2 + 1 {
        let f = k as f64 * fs / nfft as f64;
        if f < band.0 || f > band.1 {
            s[k] = (0.0, 0.0);
        }
        let p = s[k].0 * s[k].0 + s[k].1 * s[k].1;
        if p > maxp {
            maxp = p;
        }
    }
    let reg = 1e-3 * maxp;
    let mut c = fft.forward_real(rec);
    for k in 0..nfft {
        let (sr, si) = s[k];
        let d = sr * sr + si * si + reg;
        let (cr, ci) = c[k];
        c[k] = ((cr * sr + ci * si) / d, (ci * sr - cr * si) / d);
    }
    fft.inverse(&mut c);
    c.iter().map(|v| v.0).collect()
}


/// 互相关求延迟：lag > 0 表示 a 比 b 晚 lag 个采样。
pub fn xcorr_lag(a: &[f64], b: &[f64]) -> (isize, f64) {
    use crate::fft::Fft;
    let n = next_pow2(a.len() + b.len() + 16);
    let f = Fft::new(n);
    let mut br: Vec<f64> = b.to_vec();
    br.reverse();
    let c = f.convolve(a, &br, a.len() + b.len() - 1);
    let mut best = 0usize;
    let mut bestv = 0.0f64;
    for (i, v) in c.iter().enumerate() {
        if v.abs() > bestv {
            bestv = v.abs();
            best = i;
        }
    }
    (best as isize - (b.len() as isize - 1), bestv)
}

/// 抽取到 fs/d，返回 (抽取后的信号, 新采样率)
pub fn decimate(x: &[f64], d: usize, fs: f64) -> (Vec<f64>, f64) {
    if d <= 1 {
        return (x.to_vec(), fs);
    }
    let fs2 = fs / d as f64;
    let taps = 32 * d + 1;
    let fc = 0.45 * fs2;
    let ker = lowpass_kernel(fc, taps, fs);
    let y = fft_conv_same(x, &ker);
    let half = (taps - 1) / 2;
    let n = (y.len() - half) / d;
    ((0..n).map(|i| y[half + i * d]).collect(), fs2)
}

/// 二阶巴特沃斯（双线性变换）
pub fn biquad_butter(fc: f64, fs: f64, high: bool) -> ([f64; 3], [f64; 3]) {
    let k = (PI * fc / fs).tan();
    let sq = 2.0f64.sqrt();
    let norm = 1.0 / (1.0 + sq * k + k * k);
    if high {
        let b = [norm, -2.0 * norm, norm];
        let a = [1.0, 2.0 * (k * k - 1.0) * norm, (1.0 - sq * k + k * k) * norm];
        (b, a)
    } else {
        let kk = k * k;
        let b = [kk * norm, 2.0 * kk * norm, kk * norm];
        let a = [1.0, 2.0 * (kk - 1.0) * norm, (1.0 - sq * k + kk) * norm];
        (b, a)
    }
}

/// 单个双二阶级联（直接 II 型）
pub fn biquad_apply(x: &[f64], b: &[f64; 3], a: &[f64; 3]) -> Vec<f64> {
    let mut y = vec![0.0f64; x.len()];
    let (mut z1, mut z2) = (0.0f64, 0.0f64);
    for i in 0..x.len() {
        let v = x[i] - a[1] * z1 - a[2] * z2;
        y[i] = b[0] * v + b[1] * z1 + b[2] * z2;
        z2 = z1;
        z1 = v;
    }
    y
}

/// Linkwitz-Riley 4 阶（两个相同巴特沃斯级联）
pub fn lr4(x: &[f64], fc: f64, fs: f64, high: bool) -> Vec<f64> {
    let (b, a) = biquad_butter(fc, fs, high);
    let y = biquad_apply(x, &b, &a);
    biquad_apply(&y, &b, &a)
}
