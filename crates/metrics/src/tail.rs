//! 峰-尾能量比：峰窗能量 / 主峰后 1–20 ms 各 1 ms 窗能量的均值。
//!
//! # 这个指标回答什么
//!
//! 「主峰之后的能量掉得多快」。读数越大 = 尾巴越干净。
//! 带限 IR 天生带 ~1/BW 的拖尾（20–200 Hz 的倒数带通不可能瞬时收尾），
//! 所以绝对值不能跨带宽比较，见 REPORT.md 的口径说明。
//!
//! # 为什么从峰起算而不是从头起算
//!
//! 峰窗与尾窗必须**同长度、同起点规则**，否则分母混进了「峰前的前振铃」，
//! 前振铃越多的系统反而读数越好看。

use crate::envelope::envelope;
use crate::EPS;

/// `tail_ratio` 的参数。
#[derive(Clone, Copy, Debug)]
pub struct TailRatioConfig {
    /// 采样率 [Hz]。
    pub fs: f64,
    /// 找峰窗 [ms]。
    pub peak_win_ms: (f64, f64),
    /// 尾窗宽度 [ms]。
    pub win_ms: f64,
    /// 第一个尾窗的起点（相对峰）[ms]。
    pub start_ms: f64,
    /// 尾窗个数。
    pub n_win: usize,
}

impl Default for TailRatioConfig {
    fn default() -> Self {
        Self {
            fs: crate::FS_DEFAULT,
            peak_win_ms: (0.0, 120.0),
            win_ms: 1.0,
            start_ms: 1.0,
            n_win: 20,
        }
    }
}

/// `tail_ratio` 的结果。
#[derive(Clone, Debug, PartialEq)]
pub struct TailRatio {
    /// 峰-尾能量比 [dB]。
    pub tail_db: f64,
    /// 峰位置 [ms]。
    pub peak_ms: f64,
    /// 峰窗能量。
    pub e_peak: f64,
    /// 尾窗能量均值。
    pub e_tail_mean: f64,
    /// 每个尾窗相对峰窗的 dB。
    pub tail_windows_db: Vec<f64>,
    /// 实际用到的尾窗个数（窗口越过信号末尾就停）。
    pub n_windows: usize,
}

/// **峰-尾能量比** [dB]。
///
/// 1. 峰位置 `ipk` = 包络 |hilbert| 在 `peak_win_ms` 内的最大值点；
/// 2. `E_peak = [ipk, ipk+win_ms)` 的能量（**从峰起算**，与尾窗同长度、同起点规则）；
/// 3. 尾窗 k=1..n_win：`[ipk + start_ms + (k-1)*win_ms, + win_ms)`；
/// 4. `10*log10(E_peak / mean_k(E_tail_k))`。
pub fn tail_ratio(ir: &[f64], config: &TailRatioConfig) -> TailRatio {
    let fs = config.fs;
    let env = envelope(ir);
    let i0 = ((config.peak_win_ms.0 * 1e-3 * fs) as usize).min(ir.len());
    let mut i1 = ((config.peak_win_ms.1 * 1e-3 * fs) as usize).min(ir.len());
    if i1 <= i0 {
        i1 = ir.len();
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
    let nw = ((config.win_ms * 1e-3 * fs).round() as usize).max(1);
    let e_peak: f64 = ir[ipk..(ipk + nw).min(ir.len())]
        .iter()
        .map(|v| v * v)
        .sum();

    let mut e_tail = Vec::with_capacity(config.n_win);
    for k in 1..=config.n_win {
        let offset =
            ((config.start_ms + (k - 1) as f64 * config.win_ms) * 1e-3 * fs).round() as usize;
        let a = ipk + offset;
        let b = a + nw;
        if b > ir.len() {
            break;
        }
        e_tail.push(ir[a..b].iter().map(|v| v * v).sum::<f64>());
    }
    let e_tail_mean = if e_tail.is_empty() {
        0.0
    } else {
        e_tail.iter().sum::<f64>() / e_tail.len() as f64
    };
    let peak_floor = e_peak.max(EPS);
    TailRatio {
        tail_db: 10.0 * (peak_floor / e_tail_mean.max(EPS)).log10(),
        peak_ms: ipk as f64 / fs * 1e3,
        e_peak,
        e_tail_mean,
        tail_windows_db: e_tail
            .iter()
            .map(|&e| 10.0 * (e / peak_floor).max(EPS).log10())
            .collect(),
        n_windows: e_tail.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_tail_matches_analytic_value() {
        // metrics.selftest 第 5a 条：已知冲激 + 常值尾巴，解析值精确可算。
        let fs: f64 = 48_000.0;
        let n = (0.2 * fs) as usize;
        let mut ir = vec![0.0f64; n];
        let i_pk = (0.05 * fs) as usize;
        let nw = (1e-3 * fs).round() as usize;
        let a_tail = 1e-3;
        ir[i_pk] = 1.0;
        for slot in ir.iter_mut().take(i_pk + 21 * nw).skip(i_pk + nw) {
            *slot = a_tail;
        }
        let want = 10.0 * (1.0f64 / (a_tail * a_tail * nw as f64)).log10();
        let got = tail_ratio(&ir, &TailRatioConfig::default()).tail_db;
        assert!((got - want).abs() <= 0.01, "got {got} want {want}");
    }

    #[test]
    fn longer_tail_reads_smaller() {
        let fs = 48_000.0;
        let make = |t60: f64, dur: f64| -> Vec<f64> {
            let n = (dur * fs) as usize;
            let sigma = 6.9078 / t60;
            (0..n)
                .map(|i| {
                    let t = i as f64 / fs;
                    (-sigma * t).exp() * (2.0 * std::f64::consts::PI * 60.0 * t).sin()
                })
                .collect()
        };
        let short = tail_ratio(&make(0.60, 4.0), &TailRatioConfig::default()).tail_db;
        let long = tail_ratio(&make(1.20, 6.0), &TailRatioConfig::default()).tail_db;
        assert!(long < short, "long tail {long} should be < short {short}");
    }
}
