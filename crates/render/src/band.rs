//! 1/3 倍频程频段电平。
//!
//! 这里是"电平从哪来"的关键：**只用校准产物算增益是不够的**——校准产物给的是
//! "每声道每 1/3 倍频程的 dB SPL"，它对应的数字电平是校准那次播放的信号；
//! 这次要放的信号（扫频经过 FIR）在不同频段的数字电平完全不同。
//! 所以增益必须写成
//!
//!   SPL_达成(g) = 10*log10( 2 * Σ_i ms_i * 10^(sens_i/10) ) + g
//!   sens_i      = spl_cal_i - reference_dbfs_i      （该频段的灵敏度，dB SPL / dBFS）
//!   ms_i        = 信号在频段 i 的均方（满幅正弦 = 0.5）
//!
//! 令 SPL_达成(g) = 目标 SPL 解出 g。本模块负责 ms_i（频谱侧），render 模块负责合并。
//!
//! 电平口径（全 crate 统一）：**dBFS = 20*log10(频段内等效满幅正弦的峰值)**，
//! 也就是一个满幅正弦落在该频段时读 0.0 dBFS，半幅读 -6.02 dBFS。
//! 校准产物里的 `reference_dbfs` 必须用同一口径（用 `khaen-render bands --grid` 生成）。

use crate::fft::{next_pow2, Fft};

/// 标准 1/3 倍频程中心频率（25 Hz ~ 1 kHz，覆盖低频 MIMO 工作带）。
pub const THIRD_OCTAVE_CENTERS: [f64; 17] = [
    25.0, 31.5, 40.0, 50.0, 63.0, 80.0, 100.0, 125.0, 160.0, 200.0, 250.0, 315.0, 400.0, 500.0,
    630.0, 800.0, 1000.0,
];

/// 落在 [lo, hi] 内的标准 1/3 倍频程中心频率。
pub fn third_octave_centers(lo: f64, hi: f64) -> Vec<f64> {
    THIRD_OCTAVE_CENTERS
        .iter()
        .copied()
        .filter(|&f| f >= lo && f <= hi)
        .collect()
}

/// 1/3 倍频程的上下边频：中心频率乘/除 2^(1/6)。
pub fn band_edges(center_hz: f64) -> (f64, f64) {
    let k = 2f64.powf(1.0 / 6.0);
    (center_hz / k, center_hz * k)
}

/// dB 值的功率平均（能量相加）：多个频段合成一个带宽时要按功率求和再回 dB。
///
/// 为什么不能算术平均：10 dB 与 20 dB 两个频段各占一半功率，合成是
/// 10*log10((10^1 + 10^2)/2) = 17.1 dB，不是 15 dB。电平差越大错得越多。
pub fn power_mean_db(values: &[f64]) -> f64 {
    if values.is_empty() {
        return f64::NEG_INFINITY;
    }
    let mut acc = 0.0;
    let mut n = 0.0;
    for &v in values {
        if v.is_finite() {
            acc += 10f64.powf(v / 10.0);
            n += 1.0;
        }
    }
    if n == 0.0 || acc <= 0.0 {
        return f64::NEG_INFINITY;
    }
    10.0 * (acc / n).log10()
}

/// 均方 → dBFS（口径见模块文档：满幅正弦 = 0 dBFS，故 ms=0.5 时乘 2 得 0 dB）。
pub fn ms_to_dbfs(ms: f64) -> f64 {
    // 注意别写成 !(ms > 0.0)：clippy 认为对偏序类型的比较取反难以阅读，
    // 而且 NaN 走哪个分支不直观。这里显式先判 NaN 与 ≤ 0。
    if ms.is_nan() || ms <= 0.0 {
        return f64::NEG_INFINITY;
    }
    10.0 * (2.0 * ms).log10()
}

/// dBFS → 均方（`ms_to_dbfs` 的逆）。
pub fn dbfs_to_ms(dbfs: f64) -> f64 {
    if dbfs == f64::NEG_INFINITY {
        return 0.0;
    }
    0.5 * 10f64.powf(dbfs / 10.0)
}

/// 单边功率谱：`ms[k]` 是第 k 个频率格子的均方贡献，Σ ms = 信号的均方。
///
/// 归一化推导（写在代码里是为了日后改动不破坏口径）：
///   Y = x*w（Hann），X = DFT(Y)（补零到 nfft），
///   ms_k = 2*|X_k|^2 / (nfft * Σw^2)，单边（k=0 与 Nyquist 不乘 2）。
/// 于是 Σ_k ms_k = Σ x[n]^2*w[n]^2 / Σw^2 ≈ 信号均方。
/// 一个满幅正弦因此满足 Σ ms ≈ 0.5，`ms_to_dbfs` 读出 0 dBFS。
pub struct Spectrum {
    pub sample_rate: f64,
    pub nfft: usize,
    pub bin_hz: f64,
    ms: Vec<f64>,
}

impl Spectrum {
    /// 计算一段信号的功率谱。空信号返回全零谱（电平为 -inf，不 panic）。
    pub fn of(signal: &[f64], sample_rate: f64) -> Spectrum {
        assert!(sample_rate > 0.0, "采样率必须为正");
        let n = signal.len();
        let nfft = next_pow2(2 * n.max(2));
        let half = nfft / 2;
        if n == 0 {
            return Spectrum {
                sample_rate,
                nfft,
                bin_hz: sample_rate / nfft as f64,
                ms: vec![0.0; half + 1],
            };
        }
        // 周期 Hann：不做补零插值时频谱泄漏可控，且频段内求和能把主瓣能量整份收回来。
        let w: Vec<f64> = (0..n)
            .map(|i| {
                if n == 1 {
                    1.0
                } else {
                    0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / n as f64).cos()
                }
            })
            .collect();
        let w2: f64 = w.iter().map(|x| x * x).sum();
        let mut re = vec![0.0; nfft];
        let mut im = vec![0.0; nfft];
        for i in 0..n {
            re[i] = signal[i] * w[i];
        }
        Fft::new(nfft).forward(&mut re, &mut im);
        let scale = 2.0 / (nfft as f64 * w2);
        let mut ms = Vec::with_capacity(half + 1);
        for k in 0..=half {
            let p = re[k] * re[k] + im[k] * im[k];
            // k=0 与 k=Nyquist 在单边谱里没有共轭搭档，不加倍；其余格子加倍。
            let single = k == 0 || k == half;
            ms.push(scale * p * if single { 0.5 } else { 1.0 });
        }
        Spectrum {
            sample_rate,
            nfft,
            bin_hz: sample_rate / nfft as f64,
            ms,
        }
    }

    /// 频段内的均方（Σ ms_k，lo ≤ f < hi）。
    pub fn band_ms(&self, lo: f64, hi: f64) -> f64 {
        if hi.is_nan() || lo.is_nan() || hi <= lo || self.bin_hz <= 0.0 {
            return 0.0;
        }
        let k_lo = ((lo / self.bin_hz).ceil() as isize).max(0) as usize;
        let k_hi = ((hi / self.bin_hz).floor() as isize).max(0) as usize;
        let end = k_hi.min(self.ms.len().saturating_sub(1));
        let mut acc = 0.0;
        if k_lo <= end {
            acc = self.ms[k_lo..=end].iter().sum();
        }
        acc
    }

    /// 频段电平（dBFS，口径见模块文档）。
    pub fn band_dbfs(&self, lo: f64, hi: f64) -> f64 {
        ms_to_dbfs(self.band_ms(lo, hi))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(f: f64, amp: f64, seconds: f64, fs: f64) -> Vec<f64> {
        let n = (seconds * fs).round() as usize;
        (0..n)
            .map(|i| amp * (2.0 * std::f64::consts::PI * f * i as f64 / fs).sin())
            .collect()
    }

    #[test]
    fn full_scale_sine_reads_zero_dbfs() {
        let fs = 48_000.0;
        let x = sine(1000.0, 1.0, 0.5, fs);
        let s = Spectrum::of(&x, fs);
        let (lo, hi) = band_edges(1000.0);
        let db = s.band_dbfs(lo, hi);
        assert!(db.abs() < 0.05, "满幅正弦应为 0 dBFS，实际 {db}");
    }

    #[test]
    fn amplitude_maps_to_dbfs() {
        let fs = 48_000.0;
        let (lo, hi) = band_edges(1000.0);
        for (amp, want) in [(1.0, 0.0), (0.5, -6.0206), (0.1, -20.0)] {
            let s = Spectrum::of(&sine(1000.0, amp, 0.5, fs), fs);
            let db = s.band_dbfs(lo, hi);
            assert!(
                (db - want).abs() < 0.05,
                "amp={amp} 应为 {want} dBFS，实际 {db}"
            );
        }
    }

    #[test]
    fn two_tones_in_one_band_add_by_power() {
        let fs = 48_000.0;
        let mut x = sine(900.0, 0.5, 0.5, fs);
        let y = sine(1100.0, 0.5, 0.5, fs);
        for (a, b) in x.iter_mut().zip(y.iter()) {
            *a += b;
        }
        let s = Spectrum::of(&x, fs);
        let (lo, hi) = band_edges(1000.0);
        // 两个 -6 dB 的正弦同频段，功率相加 = 单音 0.5 幅度的 2 倍 = +3 dB 于 -6.02
        let db = s.band_dbfs(lo, hi);
        assert!((db - -3.0103).abs() < 0.1, "同频段两音应 +3 dB，实际 {db}");
    }

    #[test]
    fn bands_far_outside_the_signal_are_deeply_attenuated() {
        let fs = 48_000.0;
        let s = Spectrum::of(&sine(1000.0, 1.0, 0.2, fs), fs);
        let (lo, hi) = band_edges(50.0);
        let db = s.band_dbfs(lo, hi);
        // 只剩窗函数的旁瓣泄漏（Hann 约 -140 dB 量级），不是数学意义上的 0
        assert!(
            db < -100.0,
            "1 kHz 信号在 50 Hz 频段应低于 -100 dBFS，实际 {db}"
        );
        // 真正的 0 能量才给 -inf
        assert_eq!(ms_to_dbfs(0.0), f64::NEG_INFINITY);
    }

    #[test]
    fn empty_signal_is_silent_not_panic() {
        let s = Spectrum::of(&[], 48_000.0);
        assert_eq!(s.band_dbfs(40.0, 200.0), f64::NEG_INFINITY);
    }

    #[test]
    fn parseval_sum_matches_mean_square() {
        // Σ ms 应等于（加窗加权的）均方：用平稳噪声检验。
        let fs = 48_000.0;
        let mut seed = 9u64;
        let x: Vec<f64> = (0..24_000)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                ((seed >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0
            })
            .collect();
        let ms_time = x.iter().map(|v| v * v).sum::<f64>() / x.len() as f64;
        let s = Spectrum::of(&x, fs);
        let ms_freq: f64 = s.band_ms(1.0, fs / 2.0);
        let ratio = ms_freq / ms_time;
        assert!(
            (ratio - 1.0).abs() < 0.02,
            "Parseval 应成立（比值≈1），实际 {ratio}"
        );
    }

    #[test]
    fn third_octave_grid() {
        let cs = third_octave_centers(50.0, 200.0);
        assert_eq!(cs, vec![50.0, 63.0, 80.0, 100.0, 125.0, 160.0, 200.0]);
        let (lo, hi) = band_edges(100.0);
        assert!((lo - 89.09).abs() < 0.01 && (hi - 112.25).abs() < 0.02);
    }

    #[test]
    fn power_mean_is_energy_average() {
        // 一个 10 dB、一个 20 dB 的等功率频段：10*log10((10+100)/2) = 17.40 dB
        let got = power_mean_db(&[10.0, 20.0]);
        assert!((got - 17.4036).abs() < 0.01, "实际 {got}");
        // 相同值保持原值
        assert!((power_mean_db(&[7.0, 7.0, 7.0]) - 7.0).abs() < 1e-12);
        assert_eq!(power_mean_db(&[]), f64::NEG_INFINITY);
        // 非有限值被跳过，不污染结果
        assert!((power_mean_db(&[7.0, f64::NEG_INFINITY]) - 7.0).abs() < 1e-12);
    }
}
