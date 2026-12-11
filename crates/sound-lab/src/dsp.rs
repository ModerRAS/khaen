//! dsp.rs —— FFT 与基础信号处理。
//!
//! 数值口径搬自 lowlab/src/dsp.rs（与低实验室的参考实现 lookahead_core 等价）：
//! 同一 DFT 定义、inverse 手动补 1/N 归一。这里只保留设备需要的部分：
//! 单引擎（rustfft，纯 Rust）、实信号正变换、频域相乘卷积、幅度谱、
//! 最小相位重构、1/3 倍频程平滑，以及测量链路（低通核 / 带通 / 扫频反卷积 / 起振点）。
//!
//! 去掉的只有：手写 radix-2 引擎与分区卷积器（那是 bench 用的对照基线，
//! 不进设备二进制）。去掉它们不影响任何数值。

use std::f64::consts::PI;
use std::sync::Arc;

pub use num_complex::Complex;
use rustfft::FftPlanner;

pub type Cx = Complex<f64>;

// ---------------------------------------------------------------- 小工具

pub fn next_pow2(n: usize) -> usize {
    let mut p = 1usize;
    while p < n {
        p <<= 1;
    }
    p
}

pub fn argmax_abs(x: &[f64]) -> usize {
    let mut p = 0usize;
    let mut m = -1.0f64;
    for (i, v) in x.iter().enumerate() {
        let a = v.abs();
        if a > m {
            m = a;
            p = i;
        }
    }
    p
}

/// 频带窗：<= lo 或 >= hi 取 0；lo->lo+ramp_lo 余弦升；平台 1；hi-ramp_hi->hi 余弦降。
pub fn band_window(f: f64, lo: f64, hi: f64, ramp_lo: f64, ramp_hi: f64) -> f64 {
    let rise_end = lo + ramp_lo;
    let fall_start = hi - ramp_hi;
    if f <= lo || f >= hi {
        0.0
    } else if f < rise_end {
        0.5 - 0.5 * (PI * (f - lo) / ramp_lo.max(1e-12)).cos()
    } else if f <= fall_start {
        1.0
    } else {
        0.5 + 0.5 * (PI * (f - fall_start) / ramp_hi.max(1e-12)).cos()
    }
}

// ---------------------------------------------------------------- 引擎

/// rustfft 后端（plan 只建一次；inverse 手动补 1/N）。
pub struct Fft {
    pub n: usize,
    fwd: Arc<dyn rustfft::Fft<f64>>,
    inv: Arc<dyn rustfft::Fft<f64>>,
}

impl Fft {
    pub fn new(n: usize) -> Fft {
        let mut planner = FftPlanner::<f64>::new();
        let fwd = planner.plan_fft_forward(n);
        let inv = planner.plan_fft_inverse(n);
        Fft { n, fwd, inv }
    }
    pub fn forward(&self, a: &mut [Cx]) {
        self.fwd.process(a);
    }
    /// 逆变换，含 1/N 归一。
    pub fn inverse(&self, a: &mut [Cx]) {
        self.inv.process(a);
        let s = 1.0 / (self.n as f64);
        for v in a.iter_mut() {
            v.re *= s;
            v.im *= s;
        }
    }
    /// 实信号补零到 n 后做正变换。
    pub fn forward_real(&self, x: &[f64]) -> Vec<Cx> {
        let mut a = vec![Cx::new(0.0, 0.0); self.n];
        for i in 0..x.len().min(self.n) {
            a[i].re = x[i];
        }
        self.forward(&mut a);
        a
    }
    /// 频域相乘后反变换，只取实部前 out_len 点。
    pub fn convolve(&self, x: &[f64], y: &[f64], out_len: usize) -> Vec<f64> {
        let mut a = self.forward_real(x);
        let b = self.forward_real(y);
        for k in 0..self.n {
            let (ar, ai) = (a[k].re, a[k].im);
            let (br, bi) = (b[k].re, b[k].im);
            a[k] = Cx::new(ar * br - ai * bi, ar * bi + ai * br);
        }
        self.inverse(&mut a);
        a[..out_len.min(self.n)].iter().map(|v| v.re).collect()
    }
    /// |X(f)|，bins 0..=n/2（实信号幅度谱）。
    pub fn magnitude(&self, x: &[f64]) -> Vec<f64> {
        let a = self.forward_real(x);
        (0..=self.n / 2)
            .map(|k| (a[k].re * a[k].re + a[k].im * a[k].im).sqrt())
            .collect()
    }
}

// ---------------------------------------------------------------- 最小相位

/// 实倒谱法：|H| -> 最小相位冲激响应（长度 n）。与参考实现 minphase_from_mag 逐行等价。
pub fn minphase_from_mag(fft: &Fft, mag: &[f64]) -> Vec<f64> {
    let n = fft.n;
    let mut sp = vec![Cx::new(0.0, 0.0); n];
    for b in 0..=n / 2 {
        let m = mag[b.min(mag.len().saturating_sub(1))].max(1e-6);
        let l = m.ln();
        sp[b] = Cx::new(l, 0.0);
        if b > 0 && b < n / 2 {
            sp[n - b] = Cx::new(l, 0.0);
        }
    }
    fft.inverse(&mut sp);
    let mut c: Vec<f64> = sp.iter().map(|v| v.re).collect();
    for v in c.iter_mut().take(n / 2).skip(1) {
        *v *= 2.0;
    }
    for v in c.iter_mut().take(n).skip(n / 2 + 1) {
        *v = 0.0;
    }
    let mut z = vec![Cx::new(0.0, 0.0); n];
    for k in 0..n {
        z[k] = Cx::new(c[k], 0.0);
    }
    fft.forward(&mut z);
    for v in z.iter_mut() {
        let r = v.re.exp();
        let (s, co) = v.im.sin_cos();
        *v = Cx::new(r * co, r * s);
    }
    fft.inverse(&mut z);
    z.iter().map(|v| v.re).collect()
}

/// 1/3 倍频程平滑幅度（口径：fq*0.891 .. fq*1.122，能量平均后开方）。
pub fn smooth_mag_third_octave(mag: &[f64], df: f64) -> Vec<f64> {
    let nbin = mag.len();
    let pmax = mag.iter().cloned().fold(0.0f64, f64::max).max(1e-30);
    let mut out = vec![0.0f64; nbin];
    for (b, o) in out.iter_mut().enumerate() {
        let fq = b as f64 * df;
        if fq < 30.0 {
            *o = mag[b].max(1e-3 * pmax);
            continue;
        }
        let lo = ((fq * 0.891) / df) as usize;
        let hi = (((fq * 1.122) / df) as usize).min(nbin - 1);
        let mut s = 0.0;
        let mut c = 0usize;
        for i in lo..=hi {
            s += mag[i] * mag[i];
            c += 1;
        }
        *o = if c > 0 { (s / c as f64).sqrt() } else { mag[b] }.max(1e-3 * pmax);
    }
    out
}

// ---------------------------------------------------------------- 测量链路

/// 窗函数 sinc 低通（Hamming 窗），线性相位。
pub fn lowpass_kernel(fc: f64, taps: usize, fs: f64) -> Vec<f64> {
    let mid = (taps as f64 - 1.0) / 2.0;
    (0..taps)
        .map(|i| {
            let x = 2.0 * fc / fs * (i as f64 - mid);
            let sinc = if x.abs() < 1e-12 {
                1.0
            } else {
                (PI * x).sin() / (PI * x)
            };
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
        let (ar, ai) = (a[k].re, a[k].im);
        let (br, bi) = (b[k].re, b[k].im);
        a[k] = Cx::new(ar * br - ai * bi, ar * bi + ai * br);
    }
    fft.inverse(&mut a);
    let st = (ker.len() - 1) / 2;
    (0..sig.len()).map(|i| a[st + i].re).collect()
}

/// 线性相位带通（时域 FIR，避免频域硬切的循环绕回）。
pub fn bandpass(sig: &[f64], lo: f64, hi: f64, taps: usize, fs: f64) -> Vec<f64> {
    let kl = lowpass_kernel(lo, taps, fs);
    let kh = lowpass_kernel(hi, taps, fs);
    let ker: Vec<f64> = (0..taps).map(|i| kh[i] - kl[i]).collect();
    fft_conv_same(sig, &ker)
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
            s[k] = Cx::new(0.0, 0.0);
        }
        let p = s[k].re * s[k].re + s[k].im * s[k].im;
        if p > maxp {
            maxp = p;
        }
    }
    let reg = 1e-3 * maxp;
    let mut c = fft.forward_real(rec);
    for k in 0..nfft {
        let (sr, si) = (s[k].re, s[k].im);
        let d = sr * sr + si * si + reg;
        let (cr, ci) = (c[k].re, c[k].im);
        c[k] = Cx::new((cr * sr + ci * si) / d, (ci * sr - cr * si) / d);
    }
    fft.inverse(&mut c);
    c.iter().map(|v| v.re).collect()
}

/// 段内起振点：首个超过峰值 10% 的采样。
pub fn onset(hb: &[f64]) -> usize {
    let pk = argmax_abs(hb);
    let pv = hb.get(pk).map(|v| v.abs()).unwrap_or(0.0);
    let th = 0.1 * pv;
    for (i, v) in hb.iter().enumerate().take(pk + 1) {
        if v.abs() >= th {
            return i;
        }
    }
    pk
}

// ---------------------------------------------------------------- 测试

#[cfg(test)]
mod tests {
    use super::*;

    fn naive_conv(x: &[f64], y: &[f64]) -> Vec<f64> {
        let mut o = vec![0.0f64; x.len() + y.len() - 1];
        for (i, a) in x.iter().enumerate() {
            for (j, b) in y.iter().enumerate() {
                o[i + j] += a * b;
            }
        }
        o
    }

    fn seq(n: usize, s: u64) -> Vec<f64> {
        let mut st = s | 1;
        (0..n)
            .map(|_| {
                st = st
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                ((st >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0
            })
            .collect()
    }

    #[test]
    fn fft_roundtrip() {
        let fft = Fft::new(256);
        let x = seq(256, 7);
        let mut a = vec![Cx::new(0.0, 0.0); 256];
        for (i, v) in x.iter().enumerate() {
            a[i] = Cx::new(*v, 0.0);
        }
        fft.forward(&mut a);
        fft.inverse(&mut a);
        for i in 0..256 {
            assert!((a[i].re - x[i]).abs() < 1e-10);
            assert!(a[i].im.abs() < 1e-10);
        }
    }

    #[test]
    fn convolve_matches_naive() {
        let x = seq(300, 11);
        let y = seq(200, 13);
        let want = naive_conv(&x, &y);
        let fft = Fft::new(1024);
        let got = fft.convolve(&x, &y, want.len());
        for i in 0..want.len() {
            assert!((got[i] - want[i]).abs() < 1e-9);
        }
    }

    #[test]
    fn band_window_shape() {
        assert_eq!(band_window(45.0, 45.0, 230.0, 5.0, 30.0), 0.0);
        assert_eq!(band_window(230.0, 45.0, 230.0, 5.0, 30.0), 0.0);
        assert!((band_window(100.0, 45.0, 230.0, 5.0, 30.0) - 1.0).abs() < 1e-12);
        let a = band_window(46.0, 45.0, 230.0, 5.0, 30.0);
        let b = band_window(49.0, 45.0, 230.0, 5.0, 30.0);
        assert!(a > 0.0 && b > a && b < 1.0);
    }

    #[test]
    fn minphase_energy_is_front_loaded() {
        let n = 4096usize;
        let mag: Vec<f64> = (0..=n / 2)
            .map(|b| {
                let f = b as f64 * 48000.0 / n as f64;
                1.0 / (1.0 + (f / 100.0).powi(2)).sqrt() + 0.01
            })
            .collect();
        let fft = Fft::new(n);
        let h = minphase_from_mag(&fft, &mag);
        let front: f64 = h[..n / 8].iter().map(|v| v * v).sum();
        let total: f64 = h.iter().map(|v| v * v).sum();
        assert!(front / total > 0.9);
    }

    #[test]
    fn bandpass_keeps_inband_gain() {
        let fs = 48000.0;
        let n = 48000usize;
        let x: Vec<f64> = (0..n)
            .map(|i| (2.0 * PI * 100.0 * i as f64 / fs).sin())
            .collect();
        let y = bandpass(&x, 45.0, 230.0, 2049, fs);
        let mid = n / 2;
        let rms = (y[mid..mid + 4800].iter().map(|v| v * v).sum::<f64>() / 4800.0).sqrt();
        // 100 Hz 在通带内，幅度应接近 0.707（正弦 RMS）
        assert!((rms - 0.707).abs() < 0.1, "rms {}", rms);
    }
}
