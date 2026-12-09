//! FIR 实现层：`g -> FIR`、循环折叠能量、99.9% 能量抽头数、前振铃读数。
//!
//! # 循环 irfft 的 t<0 部分去哪了
//!
//! `g` 只在正频率上定义；把 `g*mask` 放上半谱再做长度 N 的 `irfft`，
//! 得到的是一条**循环**序列：t<0 的那一半能量折到了缓冲末尾。
//! 因果 FIR 里根本不存在这段能量 —— 它同时是前振铃也是实现损失，
//! 所以 [`fir_metrics`] 把「折叠能量 / 总能量」当作规范定义报出来。
//!
//! # d0 是建模延迟，不是装饰
//!
//! `d0` 决定 FIR 峰值放在哪里。`d0` 太小，20 Hz 下限要求的
//! ≈1/20 s = 50 ms 对称拖尾就装不进去，t<0 的能量被迫折到缓冲末尾（不可因果）。

use realfft::num_complex::Complex;

use khaen_metrics::envelope::envelope;
use khaen_metrics::fft::irfft;

/// `ir_from_g` 的返回值：`(ir_full (l × nfft), nfft, bin 索引)`。
///
/// 用具名别名而不是裸三元组：三个字段（IR / 变换长度 / bin 号）在调用点靠位置
/// 记忆容易错位，clippy 也会把裸元素组判成「类型过于复杂」。
pub type FirIr = (Vec<Vec<f64>>, usize, Vec<usize>);

/// `g (l × nbin)` 与频率轴 → @BT(ir_full (l × nfft), nfft, bin 索引)`。
///
/// `g` 是行优先的 `l × nbin` 复数；`mask` 已经乘进 `g`（调用方负责）。
/// 频率必须是 `df = f[1] - f[0]` 的整数倍，否则 FIR 与 g 对不上 —— 直接报错，不猜。
pub fn ir_from_g(
    channels: usize,
    g_re: &[f64],
    g_im: &[f64],
    f: &[f64],
    mask_on: &[f64],
    fs: f64,
) -> Result<FirIr, String> {
    let nbin = f.len();
    if g_re.len() != channels * nbin || g_im.len() != channels * nbin {
        return Err(format!(
            "ir_from_g: g 长度 {}x{} 与缓冲区 {} / {} 不符",
            channels,
            nbin,
            g_re.len(),
            g_im.len()
        ));
    }
    if nbin < 2 {
        return Err("ir_from_g: 至少需要 2 个频点".to_string());
    }
    let mut diffs: Vec<f64> = f.windows(2).map(|w| w[1] - w[0]).collect();
    diffs.sort_by(|a, b| a.total_cmp(b));
    let df = if diffs.len() % 2 == 1 {
        diffs[diffs.len() / 2]
    } else {
        0.5 * (diffs[diffs.len() / 2 - 1] + diffs[diffs.len() / 2])
    };
    let nfft = (fs / df).round() as usize;
    let mut bins = Vec::with_capacity(nbin);
    for &freq in f {
        let k = (freq / df).round();
        if (freq / df - k).abs() > 1e-3 {
            return Err(format!(
                "ir_from_g: f 不在 df={df:.6} Hz 的 FFT bin 网格上（最大偏离 {:.4} bin）",
                (freq / df - k).abs()
            ));
        }
        let k = k as usize;
        if k > nfft / 2 {
            return Err(format!(
                "ir_from_g: f 超出 (0, fs/2]：nfft={nfft}，最大 bin={k}"
            ));
        }
        bins.push(k);
    }
    let half = nfft / 2 + 1;
    let mut out = Vec::with_capacity(channels);
    for channel in 0..channels {
        let mut spec = vec![Complex::new(0.0, 0.0); half];
        for (index, &bin) in bins.iter().enumerate() {
            let offset = channel * nbin + index;
            spec[bin] = Complex::new(g_re[offset] * mask_on[index], g_im[offset] * mask_on[index]);
        }
        out.push(irfft(&spec, nfft));
    }
    Ok((out, nfft, bins))
}

/// 折叠能量 / 抽头数 / 截断损失。
#[derive(Clone, Debug, PartialEq)]
pub struct FirMetrics {
    /// 每通道 t<0 能量 / 总能量（规范定义）。
    pub fold_frac: Vec<f64>,
    /// 每通道 t<0 能量 / 主窗能量（参考实现写法，>1 表示不可因果）。
    pub fold_over_main: Vec<f64>,
    /// 每通道 99.9% 能量抽头数。
    pub taps_99_9: Vec<usize>,
    /// 每通道 99.9% 能量抽头数换算成毫秒。
    pub taps_99_9_ms: Vec<f64>,
    /// 请求的抽头数。
    pub taps_requested: usize,
    /// 每通道截断损失（1 − 保留能量/主窗能量）。
    pub trunc_energy_lost_frac: Vec<f64>,
    /// 每个抽头多少微秒。
    pub usec_per_tap: f64,
}

/// 折叠能量比 / 99.9% 能量抽头数 / 截断损失。
///
/// `ir_full` 是长度 nfft 的**循环** irfft 结果。`fold_ms` 指定「t<0 折叠区」取末尾多少 ms，
/// `main_ms` 指定「因果主窗」取开头多少 ms。
pub fn fir_metrics(
    ir_full: &[Vec<f64>],
    fs: f64,
    taps: usize,
    fold_ms: f64,
    main_ms: f64,
) -> FirMetrics {
    let n_fold = ((fold_ms * 1e-3 * fs).round() as usize).max(1);
    let mut n_main = ((main_ms * 1e-3 * fs).round() as usize).max(1);
    let fold_frac;
    let fold_over_main;
    let taps_99_9;
    let taps_99_9_ms;
    let trunc_energy_lost_frac;
    {
        let mut fold_frac_v = Vec::with_capacity(ir_full.len());
        let mut fold_over_main_v = Vec::with_capacity(ir_full.len());
        let mut taps_v = Vec::with_capacity(ir_full.len());
        let mut trunc_v = Vec::with_capacity(ir_full.len());
        for row in ir_full {
            n_main = n_main.min(row.len());
            let e_main: f64 = row[..n_main].iter().map(|v| v * v).sum();
            let e_fold: f64 = row[row.len().saturating_sub(n_fold)..]
                .iter()
                .map(|v| v * v)
                .sum();
            let total = e_main + e_fold;
            fold_frac_v.push(e_fold / total.max(1e-30));
            fold_over_main_v.push(e_fold / e_main.max(1e-30));
            // 99.9% 能量抽头数：累积能量 / 总能量首次 >= 0.999 的位置 + 1。
            let mut cumulative = 0.0f64;
            let mut found = 0usize;
            let row_total: f64 = row[..n_main].iter().map(|v| v * v).sum();
            if row_total > 0.0 {
                for (index, value) in row[..n_main].iter().enumerate() {
                    cumulative += value * value;
                    if cumulative / row_total >= 0.999 {
                        found = index + 1;
                        break;
                    }
                }
                if found == 0 {
                    found = n_main;
                }
            }
            taps_v.push(found);
            let keep = taps.min(row.len());
            let e_keep: f64 = row[..keep].iter().map(|v| v * v).sum();
            trunc_v.push(1.0 - e_keep / e_main.max(1e-30));
        }
        fold_frac = fold_frac_v;
        fold_over_main = fold_over_main_v;
        taps_99_9 = taps_v;
        taps_99_9_ms = taps_99_9.iter().map(|&t| t as f64 / fs * 1e3).collect();
        trunc_energy_lost_frac = trunc_v;
    }
    FirMetrics {
        fold_frac,
        fold_over_main,
        taps_99_9,
        taps_99_9_ms,
        taps_requested: taps,
        trunc_energy_lost_frac,
        usec_per_tap: 1000.0 / fs,
    }
}

/// 前振铃读数：以该通道自身包络峰值为 0 dB，读峰前 10 ms / 20 ms 处。
#[derive(Clone, Debug, PartialEq)]
pub struct PreRinging {
    /// 包络峰值位置 [ms]。
    pub peak_ms: f64,
    /// 包络峰值幅度。
    pub peak_amp: f64,
    /// 峰前 10 ms 处电平 [dB]（峰值早于该时刻时为 NaN）。
    pub pre10_db: f64,
    /// 峰前 20 ms 处电平 [dB]。
    pub pre20_db: f64,
}

/// 预振铃读数（与 `khaen_metrics::preringing` 同口径，这里只取 10/20 ms 两档）。
///
/// **峰值早于 X ms 时该读数不存在**（返回 NaN）—— 这是这个指标本身的局限，
/// 报告里必须写清有多少条通道读不到，不能拿 NaN 当「很好」。
pub fn pre_ringing(h: &[f64], fs: f64, peak_win: (f64, f64)) -> PreRinging {
    let env = envelope(h);
    let i0 = ((peak_win.0 * fs) as usize).min(env.len());
    let mut i1 = ((peak_win.1 * fs) as usize).min(env.len());
    if i1 <= i0 {
        i1 = env.len();
    }
    let ipk = if i1 > i0 {
        i0 + env[i0..i1]
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(i, _)| i)
            .unwrap_or(0)
    } else {
        0
    };
    let pk = env.get(ipk).copied().unwrap_or(0.0);
    let read = |ms: f64| -> f64 {
        let offset = (ms * 1e-3 * fs).round() as usize;
        match ipk.checked_sub(offset) {
            None => f64::NAN,
            Some(j) => 20.0 * (env[j].max(1e-300) / pk.max(1e-300)).log10(),
        }
    };
    PreRinging {
        peak_ms: ipk as f64 / fs * 1e3,
        peak_amp: pk,
        pre10_db: read(10.0),
        pre20_db: read(20.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use khaen_metrics::fft::rfft_into;

    #[test]
    fn impulse_round_trips_through_ir_and_fft() {
        // 冲激的频谱全 1；取一段平坦 g*mask = 1，irfft 应当得到 [1, 0, 0, ...]。
        let nbin = 16usize;
        let f: Vec<f64> = (0..nbin).map(|i| (i + 1) as f64 * 100.0).collect();
        // 需要 df = fs/nfft：取 fs=48000, df=100 -> nfft=480。不是 2 的幂也没关系（realfft 支持）。
        let g_re = vec![1.0f64; nbin];
        let g_im = vec![0.0f64; nbin];
        let mask = vec![1.0f64; nbin];
        let (ir, nfft, bins) = ir_from_g(1, &g_re, &g_im, &f, &mask, 48_000.0).unwrap();
        assert_eq!(nfft, 480);
        assert_eq!(bins[0], 1);
        // 反变换回频谱应当等于 g*mask。
        let mut back = vec![Complex::new(0.0, 0.0); nfft / 2 + 1];
        rfft_into(&ir[0], nfft, &mut back);
        for &bin in bins.iter() {
            assert!((back[bin].re - 1.0).abs() < 1e-12, "bin {bin}");
            assert!(back[bin].im.abs() < 1e-12);
        }
    }

    #[test]
    fn off_grid_frequency_is_rejected() {
        // df = 0.3 Hz -> fs/df = 160000；20.3/0.3 = 67.667 不是整数 bin。
        let f = vec![20.0, 20.3];
        let g_re = vec![1.0f64; 2];
        let g_im = vec![0.0f64; 2];
        let mask = vec![1.0f64; 2];
        assert!(ir_from_g(1, &g_re, &g_im, &f, &mask, 48_000.0).is_err());
    }

    #[test]
    fn fir_metrics_are_normalised() {
        let mut row = vec![0.0f64; 48_000];
        row[0] = 1.0;
        row[47_999] = 0.5; // 折叠区
        let m = fir_metrics(&[row], 48_000.0, 512, 100.0, 400.0);
        assert!(m.fold_frac[0] > 0.0 && m.fold_frac[0] < 1.0);
        assert_eq!(m.taps_99_9[0], 1);
        assert!(m.trunc_energy_lost_frac[0].abs() < 1e-12);
    }
}
