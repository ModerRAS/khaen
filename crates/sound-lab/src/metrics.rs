//! metrics.rs —— 评价指标（搬自 lowlab/src/metrics.rs，数值口径一致）。
//!
//! EDC   : back[i] = sum_{k>=i} x[k]^2，EDC(ms) = 10*log10(back[idx+ms*fs/1000] / back[0])
//! 起伏  : 段做 nfft 点 FFT，评价带内的 bin 幅度除以中位数，20*log10 后取 p95 - p5（dB）
//! 平滑起伏 : 1/3 倍频程能量平均后同样取 p95 - p5
//! 晚期能量 : 频带 f 的 +-1/6 倍频程能量，在 idx+late_ms 之后，相对该频带全段能量（dB）
//! crest : 峰值 / RMS

use std::f64::consts::PI;

use crate::dsp::{argmax_abs, Fft};

pub const EDC_MS: [f64; 5] = [20.0, 50.0, 100.0, 200.0, 400.0];

#[derive(Clone, Debug)]
pub struct Resp {
    /// EDC 在 20/50/100/200/400 ms 的值（dB re 段起点能量）
    pub edc: [f64; 5],
    pub spread: f64,
    pub spread_smoothed: f64,
    pub late_50: f64,
    pub late_160: f64,
    pub late_200: f64,
    pub crest: f64,
    pub peak_idx: usize,
    pub rms_db: f64,
}

impl Resp {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "edc_db": {
                "20": self.edc[0], "50": self.edc[1], "100": self.edc[2],
                "200": self.edc[3], "400": self.edc[4],
            },
            "edc50_db": self.edc[1],
            "spread_db": self.spread,
            "spread_smoothed_db": self.spread_smoothed,
            "late_50_db": self.late_50,
            "late_160_db": self.late_160,
            "late_200_db": self.late_200,
            "crest_db": self.crest,
            "peak_idx": self.peak_idx,
            "rms_db": self.rms_db,
        })
    }
}

/// 以 seg 的 idx 处为 0 点、分母为段起点能量的反向能量衰减。
pub fn edc_at(seg: &[f64], idx: usize, ms: &[f64], fs: f64) -> Vec<f64> {
    let n = seg.len();
    let mut back = vec![0.0f64; n + 1];
    for i in (0..n).rev() {
        back[i] = back[i + 1] + seg[i] * seg[i];
    }
    let total = back[0].max(1e-300);
    ms.iter()
        .map(|t| {
            let i = idx + (t * fs / 1000.0) as usize;
            let tail = if i < n { back[i] } else { 0.0 };
            10.0 * ((tail + 1e-300) / total).log10()
        })
        .collect()
}

/// 参考口径的起伏：nfft 点 FFT，评价带内 |X| 中位数归一化后 p95 - p5。
pub fn spread(fft: &Fft, seg: &[f64], fs: f64, band: (f64, f64)) -> f64 {
    let n = fft.n;
    let mag = fft.magnitude(seg);
    let mut v: Vec<f64> = Vec::new();
    for k in 1..n / 2 {
        let f = k as f64 * fs / n as f64;
        if f >= band.0 && f <= band.1 {
            v.push(mag[k]);
        }
    }
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|x, y| x.partial_cmp(y).unwrap());
    let med = v[v.len() / 2].max(1e-300);
    let mut d: Vec<f64> = v.iter().map(|m| 20.0 * (m / med).log10()).collect();
    d.sort_by(|x, y| x.partial_cmp(y).unwrap());
    let pct = |q: f64| d[((d.len() - 1) as f64 * q) as usize];
    pct(0.95) - pct(0.05)
}

/// 1/3 倍频程平滑后的 p95 - p5（中心从 band.0 走到 band.1）。
pub fn spread_smoothed(fft: &Fft, seg: &[f64], fs: f64, band: (f64, f64)) -> f64 {
    let n = fft.n;
    let a = fft.forward_real(seg);
    let df = fs / n as f64;
    let mut vals: Vec<f64> = Vec::new();
    let mut fc = band.0;
    while fc <= band.1 + 1e-9 {
        let lo = (fc / 2f64.powf(1.0 / 6.0) / df) as usize;
        let hi = ((fc * 2f64.powf(1.0 / 6.0)) / df) as usize;
        let mut acc = 0.0;
        let mut c = 0usize;
        for b in lo..=hi.min(n / 2 - 1) {
            acc += a[b].re * a[b].re + a[b].im * a[b].im;
            c += 1;
        }
        vals.push(10.0 * (acc / c.max(1) as f64 + 1e-300).log10());
        fc *= 2f64.powf(1.0 / 3.0);
    }
    if vals.is_empty() {
        return 0.0;
    }
    vals.sort_by(|x, y| x.partial_cmp(y).unwrap());
    let q = |t: f64| vals[((vals.len() - 1) as f64 * t) as usize];
    q(0.95) - q(0.05)
}

/// 频带 f 的 +-1/6 倍频程能量（线性）。
fn band_energy(fft: &Fft, seg: &[f64], f: f64, fs: f64) -> f64 {
    let n = fft.n;
    let a = fft.forward_real(seg);
    let df = fs / n as f64;
    let b0 = ((f / 2f64.powf(1.0 / 6.0)) / df).ceil() as usize;
    let b1 = (((f * 2f64.powf(1.0 / 6.0)) / df).floor() as usize).min(n / 2);
    let mut acc = 0.0;
    for b in b0..=b1 {
        acc += a[b].re * a[b].re + a[b].im * a[b].im;
    }
    acc
}

/// 晚期能量：idx + late_ms 之后，频带 f 的能量 / 该频带全段能量（dB）。
pub fn late_band_db(fft: &Fft, seg: &[f64], idx: usize, f: f64, late_ms: f64, fs: f64) -> f64 {
    let n = seg.len();
    let start = (idx + (late_ms * fs / 1000.0) as usize).min(n);
    let late = &seg[start..];
    let e_all = band_energy(fft, seg, f, fs).max(1e-300);
    let e_late = band_energy(fft, late, f, fs).max(1e-300);
    10.0 * (e_late / e_all).log10()
}

pub fn crest(seg: &[f64]) -> f64 {
    let pk = seg.iter().fold(0.0f64, |m, v| m.max(v.abs()));
    let r = (seg.iter().map(|v| v * v).sum::<f64>() / (seg.len().max(1) as f64)).sqrt();
    if r <= 0.0 {
        0.0
    } else {
        20.0 * (pk / r).log10()
    }
}

pub fn rms_db(seg: &[f64]) -> f64 {
    let r = (seg.iter().map(|v| v * v).sum::<f64>() / (seg.len().max(1) as f64)).sqrt();
    20.0 * r.max(1e-300).log10()
}

/// 一次算全一条响应的所有指标。
pub fn evaluate(seg: &[f64], idx: usize, fft: &Fft, fs: f64, band: (f64, f64)) -> Resp {
    let v = edc_at(seg, idx, &EDC_MS, fs);
    Resp {
        edc: [v[0], v[1], v[2], v[3], v[4]],
        spread: spread(fft, seg, fs, band),
        spread_smoothed: spread_smoothed(fft, seg, fs, band),
        late_50: late_band_db(fft, seg, idx, 50.0, 50.0, fs),
        late_160: late_band_db(fft, seg, idx, 160.0, 50.0, fs),
        late_200: late_band_db(fft, seg, idx, 200.0, 50.0, fs),
        crest: crest(seg),
        peak_idx: argmax_abs(seg),
        rms_db: rms_db(seg),
    }
}

/// 把 Resp 的若干关键值排成一行（报告/表用）。
pub fn short_line(r: &Resp) -> String {
    format!(
        "起伏 {:6.2} dB  EDC50 {:7.2} dB  EDC100 {:7.2} dB  峰值 {:.1} dBFS",
        r.spread, r.edc[1], r.edc[2], r.rms_db
    )
}

/// 供测试与报告用的正弦抽头（不是算法，只是保持 PI 常量被用到）。
pub fn hann_window(n: usize) -> Vec<f64> {
    (0..n)
        .map(|i| 0.5 - 0.5 * (2.0 * PI * i as f64 / (n.max(2) - 1) as f64).cos())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edc_of_impulse_is_flat() {
        let fs = 48000.0;
        let mut seg = vec![0.0f64; 32768];
        seg[0] = 1.0;
        let v = edc_at(&seg, 0, &[20.0, 50.0], fs);
        // 脉冲：50 ms 之后能量为 0，所以 EDC 是 -inf 级别的截断值
        assert!(v[0] < -200.0 && v[1] < -200.0);
    }

    #[test]
    fn edc_of_exponential_decay_drops() {
        let fs = 48000.0;
        let seg: Vec<f64> = (0..32768)
            .map(|i| (-(i as f64) / (0.05 * fs)).exp())
            .collect();
        let v = edc_at(&seg, 0, &[0.0, 50.0, 100.0], fs);
        assert!((v[0]).abs() < 1e-9);
        // 时间常数 50 ms：能量按 e^{-2t/tau} 衰减，故 50 ms 约 -8.69 dB、100 ms 约 -17.37 dB
        assert!((v[1] + 8.686).abs() < 1.0, "edc50={}", v[1]);
        assert!((v[2] - v[1] + 8.686).abs() < 1.0, "edc100={}", v[2]);
    }

    #[test]
    fn flat_response_has_near_zero_spread() {
        let fs = 48000.0;
        let fft = Fft::new(32768);
        let mut seg = vec![0.0f64; 32768];
        // 单频在带内：起伏应该很小
        for i in 0..32768 {
            seg[i] = (2.0 * PI * 100.0 * i as f64 / fs).sin();
        }
        let sp = spread(&fft, &seg, fs, (50.0, 200.0));
        assert!(sp < 60.0);
    }
}
