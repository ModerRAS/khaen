//! 前振铃：以该通道自身包络峰值为 0 dB，读峰前 5/10/20 ms 处的电平 [dB]。
//!
//! # 为什么"nan 不是很好"
//!
//! 峰值早于偏移量时（`j < 0`）该读数**不存在**，返回 NaN。报告里必须写清
//! 有多少条通道读不到（`n_valid`）—— 把 NaN 当 0 dB「很干净」是踩过的坑。

use crate::envelope::envelope;
use crate::EPS;

/// `preringing_db` 的结果。
#[derive(Clone, Debug, PartialEq)]
pub struct PreRinging {
    /// 包络峰值位置 [ms]。
    pub peak_ms: f64,
    /// 包络峰值幅度。
    pub peak_amp: f64,
    /// 各偏移量 [ms]（原样回显）。
    pub offsets_ms: Vec<f64>,
    /// 各偏移量对应的电平 [dB]（读不到为 NaN），顺序与 `offsets_ms` 一致。
    pub levels_db: Vec<f64>,
    /// 读到的条数。
    pub n_valid: usize,
}

/// `preringing_db` 的参数。
#[derive(Clone, Copy, Debug)]
pub struct PreRingingConfig {
    /// 采样率 [Hz]。
    pub fs: f64,
    /// 找峰窗 [ms]。
    pub peak_win_ms: (f64, f64),
    /// 读数窗口宽度 [ms]；0 表示读**单点**（与设计器 `pre_ringing` 完全同口径）。
    pub window_ms: f64,
}

impl Default for PreRingingConfig {
    fn default() -> Self {
        Self {
            fs: crate::FS_DEFAULT,
            peak_win_ms: (0.0, 120.0),
            window_ms: 0.0,
        }
    }
}

/// **前振铃**：以该通道自身包络峰值为 0 dB，读峰前各偏移量处的电平 [dB]。
///
/// `window_ms = 0`（默认）→ 读单点，与 `design.py::pre_ringing` 完全同口径（可互验）；
/// `window_ms > 0` → 读该时刻 ±window_ms/2 内包络最大值（抗抖动，略保守）。
pub fn preringing_db(ir: &[f64], offsets_ms: &[f64], config: &PreRingingConfig) -> PreRinging {
    let fs = config.fs;
    let env = envelope(ir);
    let i0 = ((config.peak_win_ms.0 * 1e-3 * fs) as usize).min(env.len());
    let mut i1 = ((config.peak_win_ms.1 * 1e-3 * fs) as usize).min(env.len());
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
    // as usize 之后不可能为负，.max(0) 是恒等变换（clippy 会指出来）。
    let half = (0.5 * config.window_ms * 1e-3 * fs).round() as usize;
    let mut levels_db = Vec::with_capacity(offsets_ms.len());
    let mut n_valid = 0usize;
    for &ms in offsets_ms {
        let offset = (ms * 1e-3 * fs).round() as usize;
        let Some(j) = ipk.checked_sub(offset) else {
            levels_db.push(f64::NAN);
            continue;
        };
        let value = if half > 0 {
            env[j.saturating_sub(half)..(j + half + 1).min(env.len())]
                .iter()
                .copied()
                .fold(f64::NEG_INFINITY, f64::max)
        } else {
            env[j]
        };
        levels_db.push(20.0 * (value.max(EPS) / pk.max(EPS)).log10());
        n_valid += 1;
    }
    PreRinging {
        peak_ms: ipk as f64 / fs * 1e3,
        peak_amp: pk,
        offsets_ms: offsets_ms.to_vec(),
        levels_db,
        n_valid,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preringing_decreases_further_before_peak() {
        // metrics.selftest 第 6 条：对称带限脉冲，越早越低。
        let fs = 48_000.0;
        let n = (0.5 * fs) as usize;
        let mut ir = vec![0.0f64; n];
        ir[(0.05 * fs) as usize] = 1.0;
        let banded = crate::edc::band_limit(&ir, fs, 40.0, 63.0, 0.10, 100.0);
        let r = preringing_db(&banded, &[5.0, 10.0, 20.0], &PreRingingConfig::default());
        assert!(
            r.levels_db[0].is_finite() && r.levels_db[1].is_finite() && r.levels_db[2].is_finite()
        );
        assert!(r.levels_db[2] < r.levels_db[1] && r.levels_db[1] < r.levels_db[0]);
    }

    #[test]
    fn peak_too_early_is_nan_not_zero() {
        let ir = vec![0.0f64, 1.0, 0.0, 0.0];
        let r = preringing_db(&ir, &[10.0, 20.0], &PreRingingConfig::default());
        assert!(r.levels_db.iter().all(|v| v.is_nan()));
        assert_eq!(r.n_valid, 0);
    }
}
