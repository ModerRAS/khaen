//! 低频 MIMO 评估指标的统一口径（离线；纯函数，不打印、不读文件）。
//!
//! # 为什么有这个 crate
//!
//! Python 侧 `tmp/_lead/analysis/metrics.py` 是 dryrun（仿真 H）与真机测量**共用的一套口径**；
//! 原先的口径散在 bench/ 的十几个一次性脚本里，同一个指标写了十几遍，数值不可比。
//! 这里把它固化成唯一的 Rust 实现，判据与 Python 逐项对齐（见各自的函数注释）。
//!
//! # 单位约定
//!
//! - `level_db` 一律是 **dB re 目标幅度 A**（= 设计器的 `band_levels` 输出）：
//!   0 dB = 目标电平，>0 = 峰（高于目标），<0 = 谷（低于目标）。
//! - 频率 [Hz]，时间 [s]（名字带 `_ms` 的是毫秒），采样率 `fs` [Hz]，T20/T30/Ttail [s]。
//!
//! # 改口径 = 改这里 + 改文档
//!
//! 函数 docstring 就是口径定义。改任何一个数值路径都必须同步说明，否则历史数字不可比。
//!
//! # 数值实现为什么允许末位差
//!
//! `realfft` / `rustfft` 与 numpy 的 pocketfft 在浮点**末位**必然不同
//! （蝶形顺序与 FMA 取舍不同）。判据是标量 dB ≤ 1e-6 dB、时间 ≤ 1e-6 ms、
//! 滤波器系数相对误差 ≤ 1e-9 —— 都在末位差的放大范围内，所以对拍用容差比较，不要求逐位相等。

pub mod band;
pub mod edc;
pub mod envelope;
pub mod fft;
pub mod peakdip;
pub mod preringing;
pub mod spread;
pub mod tail;

pub use band::{
    band_levels_at, third_oct_levels, BANDS_HZ, BAND_HI_HZ, BAND_LO_HZ, F_HI_HZ, F_LO_HZ,
};
pub use edc::{
    edc, fit_decay_time, schroeder_edc, t20_floor, t20_mode, DecayFit, SchroederEdc, T20Mode,
};
pub use envelope::envelope;
pub use fft::{irfft, next_pow2, rfft_into, rfftfreq, IrfftPlan, RfftPlan};
pub use peakdip::{peak_dip, PeakDip};
pub use preringing::preringing_db;
pub use spread::{spread_db, SmoothMode};
pub use tail::tail_ratio;

/// 默认采样率：MOTU 与 UMIK-1 全链路固定 48 kHz。
pub const FS_DEFAULT: f64 = 48_000.0;

/// 对数下限：与 Python 侧 `+ 1e-300` 同口径，避免 log10(0)。
pub const EPS: f64 = 1e-300;

/// 功率 → dB（<=0 给 EPS 地板）。
///
/// 为什么用 1e-300 而不是 1e-30：Python 侧 `db10` 用的就是 1e-300，且若干指标
/// （如 `loss_db`）会把比值压到 −90 dB 量级；换地板会改变这些读数。
pub fn db10(power: f64) -> f64 {
    10.0 * power.max(EPS).log10()
}

/// dB → 功率。
pub fn pow10(level_db: f64) -> f64 {
    10.0f64.powf(level_db / 10.0)
}
