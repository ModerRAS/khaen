//! 解析信号包络 |hilbert(x)|。
//!
//! # 为什么必须用包络而不是 |x|
//!
//! 带限信号（20–200 Hz 的 IR）的瞬时值会以载频周期穿过零点；直接读 |x| 得到的是
//! 「带内拍频的快变包络」，峰值位置与电平都被严重低估。解析信号包络
//! `sqrt(x^2 + H(x)^2)` 才是「这只喇叭此刻有多响」。
//!
//! # 为什么不能「半谱乘 2 再 irfft」
//!
//! 半谱乘 2 之后交给 `irfft` 会先做 Hermitian 补全，结果是 `2 * Re(z)`，
//! 不是解析信号本身（实测把包络抬到 2 倍，前振铃读数整体偏移 6 dB —— 踩过）。
//!
//! 正确做法：解析信号 `z = x + i*H(x)`，其中 Hilbert 变换 `H(x)` 的频谱是
//! 正频率乘 `-i`、负频率乘 `+i`、DC 与 Nyquist 归零。这两边都是**实**信号，
//! 所以各跑一次 `rfft` / `irfft` 就够了：
//!
//! `H(x) = irfft( Q ), Q[0] = 0, Q[k] = -i*X[k] (0<k<bins-1), Q[bins-1] = 0`
//!
//! （推导见 `scipy.signal.hilbert` 的定义；`envelope_of_constant_is_constant` 与
//! `envelope_matches_scipy_golden` 两条测试锁住这个口径。）

use crate::fft::{irfft, rfft_into};
use realfft::num_complex::Complex;

/// 解析信号包络（与输入等长）。
///
/// 与 `scipy.signal.hilbert(x)` 的 `np.abs(...)` 同口径。
/// 短序列（< 2 点）直接返回 |x|（解析信号在 0/1 点上没有意义）。
pub fn envelope(x: &[f64]) -> Vec<f64> {
    let n = x.len();
    if n < 2 {
        return x.iter().map(|v| v.abs()).collect();
    }
    let bins = n / 2 + 1;
    let mut spec = vec![Complex::new(0.0, 0.0); bins];
    rfft_into(x, n, &mut spec);

    // Q = -i * X，DC 与最高 bin 归零（对应 H_k = 0）。
    let mut shifted = vec![Complex::new(0.0, 0.0); bins];
    for k in 1..bins - 1 {
        let value = spec[k];
        // -i*(a+bi) = b - ai
        shifted[k] = Complex::new(value.im, -value.re);
    }
    let hilbert = irfft(&shifted, n);
    (0..n)
        .map(|i| (x[i] * x[i] + hilbert[i] * hilbert[i]).sqrt())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_of_constant_is_constant() {
        // 直流没有解析式振荡，|hilbert(1)| == 1。
        let x = vec![1.0f64; 64];
        let env = envelope(&x);
        for value in &env {
            assert!((value - 1.0).abs() < 1e-9, "envelope {value}");
        }
    }

    #[test]
    fn envelope_matches_scipy_golden() {
        // 金标：scipy.signal.hilbert 在 fs=48k、h(t)=exp(-sigma t)sin(2 pi f0 t) 上的读数
        // （sigma = 6.9078/0.6，f0 = 60 Hz，n = 4096）。
        let n = 4096usize;
        let fs = 48_000.0f64;
        let sigma = 6.9078 / 0.6;
        let f0 = 60.0f64;
        let x: Vec<f64> = (0..n)
            .map(|i| {
                let t = i as f64 / fs;
                (-sigma * t).exp() * (2.0 * std::f64::consts::PI * f0 * t).sin()
            })
            .collect();
        let env = envelope(&x);
        let golden = [
            (100usize, 0.846_031_090_369_f64),
            (500, 0.927_114_009_505),
            (1000, 0.787_113_520_516),
            (2000, 0.620_665_481_748),
            (3000, 0.487_292_950_729),
        ];
        for (index, want) in golden {
            let got = env[index];
            assert!((got - want).abs() < 1e-9, "i={index} got {got} want {want}");
        }
    }

    #[test]
    fn short_input_falls_back_to_abs() {
        assert_eq!(envelope(&[]).len(), 0);
        assert_eq!(envelope(&[-3.0]), vec![3.0]);
    }
}
