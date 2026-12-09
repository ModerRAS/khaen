//! Farina 式反卷积（原 `khaen-cal-dsp/src/deconvolve.rs`，迁入本 crate）。
//!
//! `ir_extract::deconvolve` 转调这里；与 v1 analyze_sweep.py 的 deconvolve 同口径。
//!
//! 2026-12-09 拆分：把「频谱除法」与「截断」分开暴露。
//! 为什么需要：离线回放已有录音（plant 构建 / 指标反解）时，变换长度必须由调用方指定
//! （Python 侧固定 2^21，而录音 9-10 s 会让 next_pow2(录音+扫频) 只到 2^20，
//! 结果相差一个循环绕回窗口），而且需要拿**整段** IR（argmax 定位直达声）与**复数谱**
//! （直接插值到粗频点）两种产物。分成两个函数后，算术路径仍然只有一份。

use crate::microfft::{irfft, next_pow2_at_least, rfft, C64};

/// 频谱除法：返回 Y*conj(X) / (|X|^2 + reg*max|X|^2) 的全部正频率点。
///
/// - `nfft` 由调用方给（必须是 2 的幂且不小于两段长度），因为「余量多大」是口径的一部分；
/// - `reg` 是相对 max|X|^2 的正则化（analyze_sweep.py 1e-5；离线分析脚本 1e-6、1e-3）。
pub fn deconvolve_spectrum(recording: &[f64], sweep: &[f64], nfft: usize, reg: f64) -> Vec<C64> {
    debug_assert!(nfft.is_power_of_two());
    debug_assert!(recording.len() <= nfft && sweep.len() <= nfft);
    let y = rfft(recording, nfft);
    let x = rfft(sweep, nfft);
    let power: Vec<f64> = x.iter().map(|c| c.norm_sqr()).collect();
    let max_power = power.iter().cloned().fold(0.0f64, f64::max);
    let denom_add = reg.max(0.0) * max_power;
    y.iter()
        .zip(x.iter())
        .zip(power.iter())
        .map(|((y_k, x_k), p)| {
            let denom = *p + denom_add;
            if denom <= 0.0 {
                return C64::new(0.0, 0.0);
            }
            let numerator = C64::new(
                y_k.re * x_k.re + y_k.im * x_k.im,
                y_k.im * x_k.re - y_k.re * x_k.im,
            );
            C64::new(numerator.re / denom, numerator.im / denom)
        })
        .collect()
}

/// 指定变换长度的反卷积，返回前 `sweep.len() + tail_frames` 个 IR 样本。
///
/// `tail_frames` 取 `nfft - sweep.len()` 即返回整段 IR（离线回放要用它找直达声峰，
/// 峰可能落在 2-3 s 的 lead 之后）。
pub fn deconvolve_with_nfft(
    recording: &[f64],
    sweep: &[f64],
    nfft: usize,
    tail_frames: usize,
    reg: f64,
) -> Vec<f64> {
    let spec = deconvolve_spectrum(recording, sweep, nfft, reg);
    let ir = irfft(&spec, nfft);
    let keep = (sweep.len() + tail_frames).min(ir.len());
    ir[..keep].to_vec()
}

/// Farina 式反卷积（与 analyze_sweep.py deconvolve 同口径）。
///
/// 变换长度取「两段之和的下一个 2 的幂」，返回 sweep + tail 长度的 IR。
pub fn deconvolve(seg: &[f64], sweep: &[f64], tail_frames: usize, reg: f64) -> Vec<f64> {
    let nfft = next_pow2_at_least(seg.len() + sweep.len());
    deconvolve_with_nfft(seg, sweep, nfft, tail_frames, reg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn impulse_response(n: usize, delay: usize, gain: f64) -> Vec<f64> {
        let mut ir = vec![0.0f64; n];
        if delay < n {
            ir[delay] = gain;
        }
        ir
    }

    fn convolve(a: &[f64], b: &[f64]) -> Vec<f64> {
        let nfft = next_pow2_at_least(a.len() + b.len());
        let fa = rfft(a, nfft);
        let fb = rfft(b, nfft);
        let product: Vec<C64> = fa
            .iter()
            .zip(fb.iter())
            .map(|(x, y)| C64::new(x.re * y.re - x.im * y.im, x.re * y.im + x.im * y.re))
            .collect();
        irfft(&product, nfft)
    }

    /// 周期性 chirp（0.01→0.2 cycles/sample）：谱足够平，才测得出「单位增益」。
    ///
    /// 用单频正弦当激励是不行的：它的谱尾会掉到 max|X|^2 的 -60 dB 以下，
    /// 被 reg=1e-6 的正则化按比例压掉，逆变换出来的脉冲峰值会矮一半以上
    /// （第一版测试就是这么写错的：0.5 只还原出 0.116）。
    fn chirp(frames: usize) -> Vec<f64> {
        let mut out = Vec::with_capacity(frames);
        let mut phase = 0.0f64;
        for index in 0..frames {
            let u = index as f64 / frames as f64;
            let cycles = 0.01 + 0.19 * u;
            phase += 2.0 * std::f64::consts::PI * cycles;
            out.push(phase.sin());
        }
        out
    }

    #[test]
    fn explicit_nfft_path_recovers_the_same_impulse() {
        // 一条已知延迟的 IR 卷积一个宽带激励：反卷积应还原出同一个延迟与增益。
        let sweep = chirp(512);
        let room = impulse_response(256, 37, 0.5);
        let full = convolve(&sweep, &room);
        let tail = 512 - sweep.len().min(512) + 256;
        let ir = deconvolve_with_nfft(&full, &sweep, 1024, tail, 1e-6);
        let peak = ir
            .iter()
            .enumerate()
            .fold((0usize, 0.0f64), |best, (index, value)| {
                if value.abs() > best.1 {
                    (index, value.abs())
                } else {
                    best
                }
            });
        assert_eq!(peak.0, 37, "peak at {} instead of 37", peak.0);
        assert!((peak.1 - 0.5).abs() < 0.02, "peak amplitude {}", peak.1);
    }

    #[test]
    fn spectrum_path_matches_time_domain_path() {
        let sweep: Vec<f64> = (0..256).map(|i| (0.11 * i as f64).sin()).collect();
        let recording: Vec<f64> = (0..384).map(|i| (0.07 * i as f64).cos()).collect();
        let nfft = 1024usize;
        let spec = deconvolve_spectrum(&recording, &sweep, nfft, 1e-3);
        let via_spectrum = irfft(&spec, nfft);
        let via_time = deconvolve_with_nfft(&recording, &sweep, nfft, nfft - sweep.len(), 1e-3);
        assert_eq!(via_time.len(), nfft);
        for (index, (left, right)) in via_time.iter().zip(via_spectrum.iter()).enumerate() {
            assert!(
                (left - right).abs() < 1e-12,
                "sample {index}: {left} vs {right}"
            );
        }
    }

    #[test]
    fn default_entry_point_is_unchanged() {
        // 默认入口（next_pow2 自选长度）仍按 sweep+tail 截断，长度契约不变。
        let sweep: Vec<f64> = (0..100).map(|i| (0.2 * i as f64).sin()).collect();
        let seg = vec![0.0f64; 200];
        let ir = deconvolve(&seg, &sweep, 40, 1e-5);
        assert_eq!(ir.len(), 140);
    }
}
