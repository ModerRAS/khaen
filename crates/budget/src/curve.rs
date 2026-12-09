//! 增益曲线设计器：平滑幅度只算一次，之后任意改 cap 都是瞬时的。
//!
//! # 为什么先平滑再设计
//!
//! 直接对实测幅度逐频点做「目标 − 电平」，会把测量噪声也一起反演到 FIR 里，
//! 结果是一条锯齿状的控制曲线 —— 听感上是「发毛」，而且截断后振铃更长。
//! 所以先按 1/frac 倍频程做**功率域**平滑（不是幅度域），得到一条短而光滑的曲线，
//! 再在它上面算增益。
//!
//! # 为什么功率域
//!
//! 与 `khaen_metrics::band` 的带电平同口径：能量平均 = `mean(|H|^2)`。
//! 幅度域平均会让深谷偏轻（−40 与 0 dB 平均成 −20 dB，而不是 −3 dB 量级）。

use crate::{BAND, FS, NFFT_DESIGN};

/// 一条平滑后的功率曲线（dB），在几何频率网格上。
#[derive(Clone, Debug, PartialEq)]
pub struct SmoothCurve {
    /// 几何频率网格 [Hz]（从 `BAND.0` 到 `BAND.1`，`npts` 个点）。
    pub fgrid: Vec<f64>,
    /// 平滑后的电平 [dB]。
    pub sm_db: Vec<f64>,
    /// 平滑倍频程分数（6 = 1/6 oct）。
    pub frac: f64,
}

impl SmoothCurve {
    /// 从一条时域 IR 造平滑曲线。
    ///
    /// `frac` 是「1/frac 倍频程」的 `frac`：6 -> 1/6 oct，12 -> 1/12 oct。
    /// `npts` 是几何网格点数（默认 900，与原型一致）。
    pub fn from_ir(hc: &[f64], frac: f64, npts: usize) -> Self {
        let fgrid = geomspace(BAND.0, BAND.1, npts);
        let sm_db = smooth_pow_db(hc, &fgrid, frac);
        Self { fgrid, sm_db, frac }
    }

    /// 从「平滑幅度 + 目标」造一条增益曲线（dB，>0 = 提升，<0 = 衰减）。
    ///
    /// `target`：
    /// - `Median`：把整条曲线拉到中位数（最常用）；
    /// - `P90` / `P75`：只压最响的那一段，谷完全不填（纯削峰）；
    /// - `Absolute(db)`：拉到指定电平。
    ///
    /// 之后先夹 `floor_db`（不许无限抽，否则动态余量没了），再夹 `cap_db`（预算上限）。
    pub fn gain(&self, cap_db: f64, floor_db: f64, target: Target, offset_db: f64) -> Vec<f64> {
        let sm: Vec<f64> = self.sm_db.iter().map(|v| v + offset_db).collect();
        let t = match target {
            Target::Median => median(&sm),
            Target::P90 => percentile(&sm, 90.0),
            Target::P75 => percentile(&sm, 75.0),
            Target::Absolute(value) => value,
        };
        sm.iter()
            .map(|&value| (t - value).max(floor_db).min(cap_db))
            .collect()
    }

    /// 增益曲线的统计（设计值，不是实现后实测值）。
    pub fn info(&self, gdb: &[f64], cap_db: Option<f64>) -> CurveInfo {
        CurveInfo {
            target_frac: self.frac,
            design_max_db: gdb.iter().copied().fold(f64::NEG_INFINITY, f64::max),
            design_min_db: gdb.iter().copied().fold(f64::INFINITY, f64::min),
            design_mean_db: gdb.iter().sum::<f64>() / gdb.len().max(1) as f64,
            cap_db,
        }
    }
}

/// 增益目标。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Target {
    /// 拉到平滑曲线的中位数。
    Median,
    /// 拉到 90 分位（只压最响的 10%）。
    P90,
    /// 拉到 75 分位。
    P75,
    /// 拉到指定电平 [dB]。
    Absolute(f64),
}

/// 增益曲线的统计。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CurveInfo {
    /// 平滑倍频程分数。
    pub target_frac: f64,
    /// 设计增益最大值 [dB]。
    pub design_max_db: f64,
    /// 设计增益最小值 [dB]。
    pub design_min_db: f64,
    /// 设计增益均值 [dB]。
    pub design_mean_db: f64,
    /// 施加的预算上限 [dB]。
    pub cap_db: Option<f64>,
}

/// 一间房间的设计器入口。
#[derive(Clone, Debug)]
pub struct Designer {
    /// 平滑曲线。
    pub curve: SmoothCurve,
}

impl Designer {
    /// 从时域 IR 建。
    pub fn new(hc: &[f64], frac: f64, npts: usize) -> Self {
        Self {
            curve: SmoothCurve::from_ir(hc, frac, npts),
        }
    }

    /// 造增益曲线。
    pub fn gain(&self, cap_db: f64, floor_db: f64, target: Target, offset_db: f64) -> Vec<f64> {
        self.curve.gain(cap_db, floor_db, target, offset_db)
    }
}

/// `np.geomspace(lo, hi, n)`：几何等距（比值相等）。
pub fn geomspace(lo: f64, hi: f64, n: usize) -> Vec<f64> {
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return vec![lo];
    }
    let ratio = (hi / lo).powf(1.0 / (n - 1) as f64);
    (0..n).map(|i| lo * ratio.powi(i as i32)).collect()
}

/// 1/`frac` 倍频程功率平滑后的幅度（dB），在 `fgrid` 上取值。
///
/// 每一点的窗口是 `[fc / 2^(1/(2*frac)), fc * 2^(1/(2*frac))]`（**两端都取**）。
/// 窗口比一个频点还窄（`frac` 很大 = 几乎不平滑）时取最近频点 —— 这条分支存在，
/// 因为几何网格在低频端比 FFT bin 还稀。
pub fn smooth_pow_db(hc: &[f64], fgrid: &[f64], frac: f64) -> Vec<f64> {
    let nfft = NFFT_DESIGN;
    let mut plan = realfft::RealFftPlanner::<f64>::new();
    let fft = plan.plan_fft_forward(nfft);
    let mut buffer = fft.make_input_vec();
    for (index, slot) in buffer.iter_mut().enumerate() {
        *slot = hc.get(index).copied().unwrap_or(0.0);
    }
    let mut spec = fft.make_output_vec();
    // INVARIANT: nfft 是 2 的幂，process 不会失败。
    let _ = fft.process(&mut buffer, &mut spec);
    let power: Vec<f64> = spec.iter().map(|v| v.norm_sqr()).collect();
    let f = realfft_freqs(nfft, FS);

    let half = 2.0f64.powf(1.0 / (2.0 * frac));
    let mut out = Vec::with_capacity(fgrid.len());
    for &fc in fgrid {
        let (lo, hi) = (fc / half, fc * half);
        let mut sum = 0.0f64;
        let mut count = 0usize;
        for (index, &freq) in f.iter().enumerate() {
            if freq >= lo && freq <= hi {
                sum += power[index];
                count += 1;
            }
        }
        if count > 0 {
            out.push(10.0 * (sum / count as f64 + 1e-30).log10());
        } else {
            // 窗口太窄：取最近频点。
            let mut best = 0usize;
            let mut best_distance = f64::INFINITY;
            for (index, &freq) in f.iter().enumerate() {
                let distance = (freq - fc).abs();
                if distance < best_distance {
                    best_distance = distance;
                    best = index;
                }
            }
            out.push(10.0 * (power[best] + 1e-30).log10());
        }
    }
    out
}

/// `np.fft.rfftfreq(n, 1/fs)` 的本地实现（避免为一个工具函数引入泛型）。
pub fn realfft_freqs(n: usize, fs: f64) -> Vec<f64> {
    (0..=n / 2).map(|k| k as f64 * fs / n as f64).collect()
}

/// 中位数（偶数个取平均）。
pub fn median(values: &[f64]) -> f64 {
    percentile(values, 50.0)
}

/// 线性插值百分位（numpy 默认）。空集给 NaN，不编 0。
pub fn percentile(values: &[f64], q: f64) -> f64 {
    let mut sorted: Vec<f64> = values.iter().copied().filter(|v| v.is_finite()).collect();
    if sorted.is_empty() {
        return f64::NAN;
    }
    sorted.sort_by(|a, b| a.total_cmp(b));
    if sorted.len() == 1 {
        return sorted[0];
    }
    let position = (q / 100.0).clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
    let lower = position.floor() as usize;
    let upper = position.ceil() as usize;
    if lower == upper {
        return sorted[lower];
    }
    let weight = position - lower as f64;
    sorted[lower] * (1.0 - weight) + sorted[upper] * weight
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geomspace_is_geometric() {
        let values = geomspace(50.0, 200.0, 4);
        assert_eq!(values.len(), 4);
        let ratio = values[1] / values[0];
        for pair in values.windows(2) {
            assert!((pair[1] / pair[0] - ratio).abs() < 1e-12);
        }
        assert!((values[0] - 50.0).abs() < 1e-12);
        assert!((values[3] - 200.0).abs() < 1e-9);
    }

    #[test]
    fn percentile_matches_numpy_linear() {
        let values = [0.0, 1.0, 2.0, 3.0, 4.0];
        assert!((percentile(&values, 50.0) - 2.0).abs() < 1e-12);
        assert!((percentile(&values, 90.0) - 3.6).abs() < 1e-12);
    }

    #[test]
    fn median_target_flattens_a_tilted_curve() {
        // 一条从 −6 到 +6 dB 的倾斜曲线，median 目标后增益应当互相抵消倾斜。
        let curve = SmoothCurve {
            fgrid: geomspace(50.0, 200.0, 9),
            sm_db: (0..9).map(|i| -6.0 + 1.5 * i as f64).collect(),
            frac: 6.0,
        };
        let g = curve.gain(24.0, -24.0, Target::Median, 0.0);
        // 目标 = 中位数 = 0 dB -> g = -sm
        for (index, value) in g.iter().enumerate() {
            assert!((value + curve.sm_db[index]).abs() < 1e-12);
        }
    }

    #[test]
    fn gain_respects_cap_and_floor() {
        let curve = SmoothCurve {
            fgrid: geomspace(50.0, 200.0, 5),
            sm_db: vec![-40.0, -20.0, 0.0, 20.0, 40.0],
            frac: 6.0,
        };
        let g = curve.gain(3.0, -5.0, Target::Median, 0.0);
        for value in &g {
            assert!(*value <= 3.0 + 1e-12, "cap violated: {value}");
            assert!(*value >= -5.0 - 1e-12, "floor violated: {value}");
        }
    }
}
