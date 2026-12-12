//! 任意录音的「带内余振衰减」分析（`khaen-sound decay`）。
//!
//! 为什么需要（2026-12-12）：扫频只能证明单次衰减，用户要的是音乐这类真实内容下
//! 「五路支援到底有没有把低频按住」。渡频式的 EDC50 对连续节目没有意义，
//! 所以这里用**停止发声之后的余振**：把整段录音带限到 50–200 Hz，
//! 从 `--at` 之后算 Schroeder 反向积分，给出
//!   edc50  —— 停止后 50 ms 的余振电平（dB，相对停止瞬间）
//!   edt    —— 前 10 dB 衰减的时间常数（秒），与扫频表的 EDT 同口径
//!   decay_to_db —— 余振掉到该 dB 所用的时间（秒），看清楚它到底按没按住。

use crate::dsp::{next_pow2, Cx, Fft};

pub struct DecayProfile {
    pub edc50_db: f64,
    pub edt_s: f64,
    pub t_30db_s: f64,
    pub at_s: f64,
    pub band: (f64, f64),
    pub band_spl_db: f64,
}

/// 带限整段信号（零相位：FFT 掩码后逆变换）。
fn band_limit(x: &[f64], fs: f64, band: (f64, f64)) -> Vec<f64> {
    let n = next_pow2(x.len());
    let fft = Fft::new(n);
    let mut buf: Vec<Cx> = x.iter().map(|v| Cx::new(*v, 0.0)).collect();
    buf.resize(n, Cx::new(0.0, 0.0));
    fft.forward(&mut buf);
    let df = fs / n as f64;
    for (k, v) in buf.iter_mut().enumerate() {
        let f = k as f64 * df;
        let keep = f >= band.0 && f <= band.1;
        if !keep {
            *v = Cx::new(0.0, 0.0);
        }
    }
    fft.inverse(&mut buf);
    buf.iter().take(x.len()).map(|v| v.re).collect()
}

/// 给 `--profile` 用的带限信号（与 analyse 同一套掩码）。
pub fn band_limit_pub(x: &[f64], fs: f64, band: (f64, f64)) -> Vec<f64> {
    band_limit(x, fs, band)
}

pub fn analyse(x: &[f64], fs: f64, at_s: f64, band: (f64, f64), target_db: f64) -> DecayProfile {
    let b = band_limit(x, fs, band);
    let at = ((at_s * fs).round() as usize).min(b.len().saturating_sub(1));
    let seg = &b[at..];
    // Schroeder 反向积分
    let mut back = vec![0.0f64; seg.len()];
    let mut acc = 0.0;
    for i in (0..seg.len()).rev() {
        acc += seg[i] * seg[i];
        back[i] = acc;
    }
    let e0 = back[0].max(1e-300);
    let db = |e: f64| 10.0 * (e / e0).max(1e-300).log10();
    let curve: Vec<f64> = back.iter().map(|e| db(*e)).collect();
    let p50 = ((0.05 * fs).round() as usize).min(curve.len().saturating_sub(1));
    let edc50_db = curve[p50];
    // EDT：从 -5 dB 到 -25 dB 的斜率外推到 60 dB
    let find = |thr: f64| -> f64 {
        curve
            .iter()
            .position(|v| *v <= thr)
            .map(|i| i as f64 / fs)
            .unwrap_or(curve.len() as f64 / fs)
    };
    let t5 = find(-5.0);
    let t25 = find(-25.0);
    let edt_s = if t25 > t5 { (t25 - t5) * 3.0 } else { 0.0 };
    let t_30db_s = find(-target_db);
    // 带内 RMS 电平（dBFS）
    let rms = (seg.iter().map(|v| v * v).sum::<f64>() / seg.len().max(1) as f64).sqrt();
    DecayProfile {
        edc50_db,
        edt_s,
        t_30db_s,
        at_s,
        band,
        band_spl_db: 20.0 * rms.max(1e-300).log10() + 112.2 - 0.011,
    }
}
