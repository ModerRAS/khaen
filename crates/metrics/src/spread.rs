//! 1 Hz 能量窗平滑：频率轴上的矩形能量平均（零相位）。
//!
//! # 为什么在功率域平均而不是 dB 域
//!
//! 电平是能量量，带内能量平均 = `mean(10^(L/10))`，与设计器 `band_levels` 的
//! `mean(|resp|^2)` 同口径；dB 域算术平均会让深谷偏轻（例如 −40 与 0 dB 平均成 −20 dB，
//! 能量平均才是 −3 dB 量级），把「填不动谷」的系统读得比实际好听。
//!
//! # 边界
//!
//! 窗口在频率轴两端**被截断**（不 padding、不外推），端点值仍可复算。
//! Python 侧用 `np.clip(n - half, 0, size)` 实现同一件事，这里照抄。

use crate::band::BANDS_HZ;
use crate::db10;

/// 平滑模式（对应 Python `spread_db(smooth=...)`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmoothMode {
    /// 先 1 Hz 能量窗平滑，再在 [20,200] 细频点上取百分位（≈1 Hz 分辨率）。
    OneHz,
    /// 先压成 11 个 1/3-oct 带电平，再在带中心上取百分位（11 点，鲁棒但粗）。
    ThirdOct,
    /// 不平滑（只诊断用，别进正式表）。
    None,
}

/// 单条曲线的 1 Hz 能量窗平滑（`width_hz` 可调）。
///
/// 返回与输入等长的曲线。`f.size() < 3` 时原样返回（Python 侧同样直接 copy）。
///
/// # Panics
///
/// `level_db.len() != f.len()` 时 panic。
pub fn smooth_hz(level_db: &[f64], f: &[f64], width_hz: f64) -> Vec<f64> {
    assert_eq!(
        level_db.len(),
        f.len(),
        "smooth_hz: f 长度 {} != 电平长度 {}",
        f.len(),
        level_db.len()
    );
    let n = f.len();
    if n < 3 {
        return level_db.to_vec();
    }
    // df = median(diff(f))。数据网格是均匀的，但实测网格可能带一点点抖动，所以照抄 median。
    let mut diffs: Vec<f64> = f.windows(2).map(|w| w[1] - w[0]).collect();
    diffs.sort_by(|a, b| a.total_cmp(b));
    let df = if diffs.len() % 2 == 1 {
        diffs[diffs.len() / 2]
    } else {
        0.5 * (diffs[diffs.len() / 2 - 1] + diffs[diffs.len() / 2])
    };
    let half = ((0.5 * width_hz / df).round() as i64).max(1) as usize;

    // 累积和：cs[i] = sum_{j<i} 10^(L[j]/10)
    let mut cs = vec![0.0f64; n + 1];
    for i in 0..n {
        cs[i + 1] = cs[i] + 10.0f64.powf(level_db[i] / 10.0);
    }
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let lo = i.saturating_sub(half).min(n);
        let hi = (i + half + 1).min(n);
        let count = (hi - lo) as f64;
        out.push(db10((cs[hi] - cs[lo]) / count));
    }
    out
}

/// **带内电平散布** = 20–200 Hz 的 p95 − p5 [dB]：「这个配置把房间压平了吗」。
///
/// `f = None` 时按调用者给的 `level_db` 直接取百分位（仅 `ThirdOct` / `None` 有意义；
/// `OneHz` 必须有频率轴）。
///
/// 返回 `NaN` 表示带内点数 < 3（Python 侧同样返回 nan）。
pub fn spread_db(
    level_db: &[f64],
    f: Option<&[f64]>,
    smooth: SmoothMode,
    band: (f64, f64),
    pct: (f64, f64),
) -> f64 {
    let values: Vec<f64> = match smooth {
        SmoothMode::ThirdOct => {
            let levels = if let Some(freq) = f {
                third_oct_flat(level_db, freq)
            } else {
                level_db.to_vec()
            };
            let centers: Vec<f64> = BANDS_HZ.to_vec();
            levels
                .iter()
                .zip(centers.iter())
                .filter(|(_, &c)| c >= band.0 && c <= band.1)
                .map(|(&v, _)| v)
                .collect()
        }
        SmoothMode::OneHz => {
            // INVARIANT: OneHz 必须有频率轴；没有就是用错了模式。
            let Some(freq) = f else {
                panic!("spread_db: smooth=OneHz 需要 f");
            };
            let smoothed = smooth_hz(level_db, freq, 1.0);
            smoothed
                .iter()
                .zip(freq.iter())
                .filter(|(_, &freq)| freq >= band.0 && freq <= band.1)
                .map(|(&v, _)| v)
                .collect()
        }
        SmoothMode::None => match f {
            None => level_db.to_vec(),
            Some(freq) => level_db
                .iter()
                .zip(freq.iter())
                .filter(|(_, &freq)| freq >= band.0 && freq <= band.1)
                .map(|(&v, _)| v)
                .collect(),
        },
    };
    if values.len() < 3 {
        return f64::NAN;
    }
    percentile(&values, pct.1) - percentile(&values, pct.0)
}

/// 把 11 个带电平拍平成 `Vec`（供 spread 的 ThirdOct 分支用）。
fn third_oct_flat(level_db: &[f64], f: &[f64]) -> Vec<f64> {
    crate::band::third_oct_levels(level_db, f).to_vec()
}

/// 线性插值百分位（等价于 `np.nanpercentile` 的默认 linear 方法）。
///
/// 为什么不用最近秩：Python 侧用的是 numpy 默认的 linear 插值，
/// 11 个点的 5/95 分位在这种插值下与最近秩差到 0.1 dB 量级，会直接打穿 1e-6 dB 判据。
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
    fn flat_curve_spreads_to_zero() {
        let f: Vec<f64> = (0..=1800).map(|i| 20.0 + 0.1 * i as f64).collect();
        let flat = vec![0.0f64; f.len()];
        assert!(
            spread_db(
                &flat,
                Some(&f),
                SmoothMode::OneHz,
                (20.0, 200.0),
                (5.0, 95.0)
            )
            .abs()
                < 1e-9
        );
        assert!(
            spread_db(
                &flat,
                Some(&f),
                SmoothMode::ThirdOct,
                (20.0, 200.0),
                (5.0, 95.0)
            )
            .abs()
                < 1e-9
        );
    }

    #[test]
    fn ramp_spread_matches_python_selftest() {
        // metrics.selftest 第 1 条：ramp −3..+3 dB 的 1 Hz spread ≈ 5.4 dB（4.6 < s < 6.0）。
        let f: Vec<f64> = (0..=1800).map(|i| 20.0 + 0.1 * i as f64).collect();
        let ramp: Vec<f64> = f
            .iter()
            .map(|&x| 6.0 * (x - 20.0) / (200.0 - 20.0) - 3.0)
            .collect();
        let s = spread_db(
            &ramp,
            Some(&f),
            SmoothMode::OneHz,
            (20.0, 200.0),
            (5.0, 95.0),
        );
        assert!(
            s > 4.6 && s < 6.0,
            "spread {s} dB outside the expected band"
        );
    }

    #[test]
    fn percentile_linear_interpolation() {
        let values = [0.0, 1.0, 2.0, 3.0, 4.0];
        // numpy.percentile(range(5), 5) = 0.2；95 = 3.8
        assert!((percentile(&values, 5.0) - 0.2).abs() < 1e-12);
        assert!((percentile(&values, 95.0) - 3.8).abs() < 1e-12);
    }
}
