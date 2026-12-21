//! T403 离线设计核：实测 IR + 幅度目标 → 因果混合相位校正 FIR。
//!
//! 背景：T403（每输出声道混合相位 FIR 校准）需要把「测量 IR → 复频响 → 与目标配平 → 因果 FIR
//! （含质量门/预测残差）」做成可复用设计核，而不是一次性 CLI。本模块从 `examples/mixed_phase_design.rs`
//! 收敛出的库 API；当前实现复用 `crate::corrected`——corrected 已于 2026-12-16 解除废弃，作为
//! 混合相位 FIR 设计核在用（见 `docs/OBSOLETE.md` §8）；`design_mixed_phase` 是它当前唯一已编译的直接
//! 调用方。T403b 的 plan v4 `post_fir`（matrix 后每 lane FIR）是**实验能力**：2026-12-16 D-60
//! 按用户原话纠正为生产走**分频支路 FIR**（LF `W_LF` 放 `matrix.bands`、HF `W_HF` 放 HF lane，
//! ABI v3、`post_fir=None`）；`post_fir` 不再扩展、不作为默认。dualrate-cal 的 HF 支路混合相位
//! FIR 目前仍由自身 `hf_cal` 承担（T403 设计核尚未接入）；本模块不做任何设备 I/O。
//!
//! 语义（与 `HANDOFF/20261216-khaen-t403a-design-kernel/REPORT.md` 一致）：
//! - `H_m`：测量 IR 去对齐峰延迟 + `smooth_oct`（默认 1/3）oct 复数平滑后的复频响；幅度目标 `T`
//!   按 log-f 线性插值并在 1 kHz 归零。
//! - 校正目标（`phase_ref=delay_removed`）：`C_ex = clip(T/|H_m|, -cut..+boost)·e^{j·phase_ex}`；
//!   FIR 总相位 `phase_ex - ωD`；预测输出 `H_m·H_fir ≈ T·e^{-jωD}`。
//! - `PhasePolicy::Zero`：`phase_ex = -arg H_m`（全带零相位/线性相位输出）。因果要求
//!   `D ≥ 带内最大超额群延迟`；否则 `corrected::design` 返回 `E_FIR_NONCAUSAL`。
//! - `PhasePolicy::Budget { frac, frac_lo }`：把相位修正限制在 D 的因果预算内。逐段取 `-arg H_m`
//!   弦斜率 `g_adj`，带内 `gd_c = min(g_adj, D·frac·0.97)`（`f < 500 Hz` 用 `frac_lo`），`phase_ex`
//!   按 `gd_c` 积分并以 `band_hi` 为锚归零；于是 FIR 分段 GD = `D-gd_c ≥ 0.03D`，构造上因果；
//!   `g_adj > D` 的尖峰不被提前，其未修正群延迟累积为低/中频输出相位残差（高带仍线性相位）。
//! - `PhasePolicy::MinPhase`：只修幅度、不强行拉平相位。对封顶后的目标幅度 `C` 做同态最小相位
//!   FIR 取 `phase_ex=arg C_min`，于是 FIR 总相位 `phase_ex-ωD`，输出 `H·C_min·e^{-jωD}`；
//!   构造上因果，保留自然相位，不承诺相位门通过。
//! - `eval_smooth_oct`：预测残差用另一平滑宽度的实测频响评估（如设计 1/1 oct、评估 1/3 oct），
//!   防止把「只修宽趋势」误读成「房间细节修平」。
//!
//! 质量门的两种口径（不要混）：
//! - `corrected::design` 的 1 dB/5°/0.5 dB 门检验 FIR 对目标 `C` 的拟合（`C` 已按 boost/cut/band_cap 封顶）；
//! - `predicted` 是 `H_m_eval·H_fir` 对原始目标 `T` 的残差（同样对齐 `-ωD`）。
//!   ch7 这类目标错位通道可出现 `accepted=true` 但 `predicted` 幅度残差 20 dB。

use std::f64::consts::PI;
use std::fmt;

use crate::corrected::{design, min_phase_from_magnitude_table, CorrectedSpec};
use crate::report::fft_in_place;
use crate::targets::{import_json_bytes, ImportOptions, BOOST_HARD_LIMIT_DB, REFERENCE_FREQ_HZ};

/// T403 原型固定 48 kHz。
pub const FS_48K: f64 = 48_000.0;
/// 目标/频响 log 网格点数（20 Hz–20 kHz，约 48 点/oct）。
pub const GRID_POINTS: usize = 480;
/// budget 策略给因果 GD 检查留的相对余量（数值差分误差）。
pub const PHASE_BUDGET_SAFETY: f64 = 0.03;
const MIN_SMOOTH_OCT: f64 = 0.05;
const MAX_SMOOTH_OCT: f64 = 2.0;
const LOW_BAND_SPLIT_HZ: f64 = 500.0;
const MIN_TAPS: usize = 8;
const MAX_TAPS: usize = 16_384;
const MAX_DELAY_MS: f64 = 200.0;
const GRID_LO_HZ: f64 = 20.0;
const GRID_HI_HZ: f64 = 20_000.0;

/// 相位目标族（Zero / Budget / MinPhase 三条路线）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PhasePolicy {
    /// 全带零相位（输出线性相位 `T·e^{-jωD}`）；因果要求 D ≥ 带内最大超额群延迟。
    Zero,
    /// 相位修正限制在 D 的因果预算内；`frac` 为高带预算比例，`frac_lo` 为 <500 Hz 的预算比例（None=同 frac）。
    Budget { frac: f64, frac_lo: Option<f64> },
    /// 最小相位（只修幅度，保留自然相位）：因果、无预振铃；不满足相位平直门。
    MinPhase,
}

impl PhasePolicy {
    /// 是否 budget 策略。
    pub fn is_budget(&self) -> bool {
        matches!(self, Self::Budget { .. })
    }
    /// 输出标签：`zero` / `budget` / `minphase`。
    pub fn label(&self) -> &'static str {
        match self {
            PhasePolicy::Zero => "zero",
            PhasePolicy::Budget { .. } => "budget",
            PhasePolicy::MinPhase => "minphase",
        }
    }
}

/// 幅度目标点：`freq_hz`（Hz，正、递增）与 `mag_db`（dB，相对 1 kHz 的归零由本模块完成）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TargetPoint {
    /// 频率（Hz）。
    pub freq_hz: f64,
    /// 目标幅度（dB）。
    pub mag_db: f64,
}

impl TargetPoint {
    /// 构造目标点。
    pub fn new(freq_hz: f64, mag_db: f64) -> Self {
        Self { freq_hz, mag_db }
    }
}

/// T403 设计参数。
#[derive(Clone, Debug, PartialEq)]
pub struct MixedPhaseSpec {
    /// 采样率（目前只支持 48000）。
    pub fs: f64,
    /// FIR taps（8..=16384；corrected 上限）。
    pub taps: usize,
    /// 校正带 `[lo, hi]`（Hz；20..=20000 且 lo<hi）。
    pub band_hz: [f64; 2],
    /// 声明延迟 D（samples；0..=200 ms）。
    pub delay_samples: u32,
    /// 设计平滑宽度（oct；默认 1/3；0.05..=2）。
    pub smooth_oct: f64,
    /// 预测评估平滑宽度（oct；默认同 `smooth_oct`）。
    pub eval_smooth_oct: f64,
    /// 幅度提升上限（dB）。超过 12 dB 时视为显式放开 `allow_boost`（硬上限 18 dB）。
    pub boost_db: f64,
    /// 幅度衰减上限（dB）。
    pub cut_db: f64,
    /// 额外带限幅 `(lo_hz, hi_hz, cap_db)`（例如 45–180 Hz ±3 dB）。
    pub band_cap: Option<(f64, f64, f64)>,
    /// 相位策略。
    pub phase_policy: PhasePolicy,
    /// corrected 质量门 `(max_mag_db, max_phase_deg, rms_db)`；None 用默认 1/5/0.5。
    pub limits: Option<(f64, f64, f64)>,
}

impl Default for MixedPhaseSpec {
    fn default() -> Self {
        Self {
            fs: FS_48K,
            taps: 4096,
            band_hz: [200.0, 16_000.0],
            delay_samples: 576,
            smooth_oct: 1.0 / 3.0,
            eval_smooth_oct: 1.0 / 3.0,
            boost_db: 6.0,
            cut_db: 12.0,
            band_cap: None,
            phase_policy: PhasePolicy::Zero,
            limits: None,
        }
    }
}

impl MixedPhaseSpec {
    /// 最小构造：taps、校正带、延迟；其余用默认值（1/3 oct 平滑、+6/−12 dB、Zero）。
    pub fn new(taps: usize, band_hz: [f64; 2], delay_samples: u32) -> Self {
        Self {
            taps,
            band_hz,
            delay_samples,
            ..Self::default()
        }
    }

    /// 设置设计/评估平滑宽度。
    pub fn with_smoothing(mut self, design_oct: f64, eval_oct: f64) -> Self {
        self.smooth_oct = design_oct;
        self.eval_smooth_oct = eval_oct;
        self
    }

    /// 设置 budget 相位策略（`frac_lo=None` 表示 <500 Hz 与高带同比例）。
    pub fn with_budget(mut self, frac: f64, frac_lo: Option<f64>) -> Self {
        self.phase_policy = PhasePolicy::Budget { frac, frac_lo };
        self
    }

    /// 设置最小相位策略（只修幅度、保留自然相位；不承诺相位平直门）。
    pub fn with_min_phase(mut self) -> Self {
        self.phase_policy = PhasePolicy::MinPhase;
        self
    }

    /// 校验参数（`design_mixed_phase` 入口会再次调用）。
    pub fn validate(&self) -> Result<(), MixedPhaseError> {
        let bad = |m: &str| Err(MixedPhaseError::InvalidSpec(m.to_string()));
        if (self.fs - FS_48K).abs() > 1e-9 {
            return bad("fs 目前只支持 48000 Hz");
        }
        if self.taps < MIN_TAPS || self.taps > MAX_TAPS {
            return bad("taps 超出 8..=16384");
        }
        let [lo, hi] = self.band_hz;
        if !(GRID_LO_HZ..=GRID_HI_HZ).contains(&lo)
            || !(GRID_LO_HZ..=GRID_HI_HZ).contains(&hi)
            || lo >= hi
        {
            return bad("band 必须在 20..=20000 且 lo < hi");
        }
        let delay_ms = self.delay_samples as f64 / self.fs * 1000.0;
        if delay_ms > MAX_DELAY_MS {
            return bad("delay 超过 200 ms 上限");
        }
        for (name, v) in [
            ("smooth_oct", self.smooth_oct),
            ("eval_smooth_oct", self.eval_smooth_oct),
        ] {
            if !v.is_finite() || !(MIN_SMOOTH_OCT..=MAX_SMOOTH_OCT).contains(&v) {
                return Err(MixedPhaseError::InvalidSpec(format!(
                    "{name} 必须在 0.05..=2"
                )));
            }
        }
        if !self.boost_db.is_finite() || self.boost_db <= 0.0 || self.boost_db > 60.0 {
            return bad("boost_db 必须在 (0, 60]");
        }
        if !self.cut_db.is_finite() || self.cut_db <= 0.0 || self.cut_db > 60.0 {
            return bad("cut_db 必须在 (0, 60]");
        }
        if let Some((a, b, c)) = self.band_cap {
            if !a.is_finite() || !b.is_finite() || !c.is_finite() || a >= b || c < 0.0 {
                return bad("band_cap 需要有限 lo<hi 且 cap_db>=0");
            }
        }
        if let Some((m, p, r)) = self.limits {
            if !m.is_finite()
                || !p.is_finite()
                || !r.is_finite()
                || m <= 0.0
                || p <= 0.0
                || r <= 0.0
            {
                return bad("limits 需要有限正数");
            }
        }
        match self.phase_policy {
            PhasePolicy::Zero | PhasePolicy::MinPhase => {}
            PhasePolicy::Budget { frac, frac_lo } => {
                if !frac.is_finite() || !(0.0..=1.0).contains(&frac) {
                    return bad("budget frac 必须在 0..=1");
                }
                if let Some(f) = frac_lo {
                    if !f.is_finite() || !(0.0..=1.0).contains(&f) {
                        return bad("budget frac_lo 必须在 0..=1");
                    }
                }
            }
        }
        Ok(())
    }
}

/// T403 设计错误（带阶段与错误码，可直接映射到离线工具 JSON）。
#[derive(Clone, Debug, PartialEq)]
pub enum MixedPhaseError {
    /// 参数非法。
    InvalidSpec(String),
    /// 目标点非法（过少/非递增/非有限）。
    InvalidTarget(String),
    /// 目标 JSON 导入失败（T11 错误码）。
    TargetImport { code: String, message: String },
    /// 设计失败（corrected 错误码，如 `E_FIR_NONCAUSAL`）。
    Design { code: String, message: String },
}

impl MixedPhaseError {
    /// 阶段标签：`spec` / `target` / `target_import` / `design`。
    pub fn stage(&self) -> &'static str {
        match self {
            Self::InvalidSpec(_) => "spec",
            Self::InvalidTarget(_) => "target",
            Self::TargetImport { .. } => "target_import",
            Self::Design { .. } => "design",
        }
    }
    /// 错误码。
    pub fn code(&self) -> &str {
        match self {
            Self::InvalidSpec(_) => "E_T403_SPEC",
            Self::InvalidTarget(_) => "E_T403_TARGET",
            Self::TargetImport { code, .. } | Self::Design { code, .. } => code,
        }
    }
    /// 人类可读说明。
    pub fn message(&self) -> &str {
        match self {
            Self::InvalidSpec(m) | Self::InvalidTarget(m) => m,
            Self::TargetImport { message, .. } | Self::Design { message, .. } => message,
        }
    }
}

impl fmt::Display for MixedPhaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code(), self.message())
    }
}

impl std::error::Error for MixedPhaseError {}

/// budget 策略统计（仅 `PhasePolicy::Budget` 时存在）。
#[derive(Clone, Debug, PartialEq)]
pub struct BudgetStats {
    /// 高带（≥500 Hz）D 预算（samples）。
    pub budget_hi_samples: f64,
    /// 低带（<500 Hz）D 预算（samples）。
    pub budget_lo_samples: f64,
    /// 高带预算比例。
    pub frac_hi: f64,
    /// 低带预算比例。
    pub frac_lo: f64,
    /// 被限幅的带内段数。
    pub clamped_points: usize,
    /// 最大未修正群延迟（samples）。
    pub max_uncorrected_gd_samples: f64,
    /// FIR 目标的最小分段 GD（samples；构造上 ≥ 0.03·D）。
    pub min_fir_gd_samples: f64,
}

/// 逐频点预测残差（`H_m_eval·H_fir` vs `T·e^{-jωD}`）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PredictedPoint {
    /// 频率（Hz）。
    pub freq_hz: f64,
    /// 幅度误差（dB，输出/目标）。
    pub mag_err_db: f64,
    /// 相位误差（deg，相对 `-ωD`；wrap 到 ±180）。
    pub phase_err_deg: f64,
}

/// 带内预测残差汇总。
#[derive(Clone, Debug, PartialEq)]
pub struct Predicted {
    /// 幅度 RMS（dB）。
    pub band_mag_rms_db: f64,
    /// 幅度最大绝对误差（dB）。
    pub band_mag_max_abs_db: f64,
    /// 相位 RMS（deg）。
    pub band_phase_rms_deg: f64,
    /// 相位最大绝对误差（deg）。
    pub band_phase_max_abs_deg: f64,
    /// 带内点数。
    pub points: usize,
    /// 逐频点残差。
    pub rows: Vec<PredictedPoint>,
}

/// 预振铃/能量统计（来自 corrected §1.4）。
#[derive(Clone, Debug, PartialEq)]
pub struct Ringing {
    /// 系数峰值位置（sample）。
    pub peak_index: usize,
    /// 系数峰值绝对值。
    pub peak_abs: f64,
    /// 峰前最大旁瓣相对峰值（dB）。
    pub pre_db: Option<f64>,
    /// 峰后最大旁瓣相对峰值（dB）。
    pub post_db: Option<f64>,
    /// 峰前能量占总能量（dB）。
    pub pre_energy_db: Option<f64>,
    /// 峰后能量占总能量（dB）。
    pub post_energy_db: Option<f64>,
}

/// T403 设计结果（含 FIR 系数、质量门、预测残差与 budget 统计）。
#[derive(Clone, Debug, PartialEq)]
pub struct MixedPhaseDesign {
    /// 实际使用的参数。
    pub spec: MixedPhaseSpec,
    /// 实际应用延迟（samples）。
    pub applied_delay_samples: u32,
    /// 实际应用延迟（ms）。
    pub delay_ms: f64,
    /// 输入 IR 的对齐峰索引。
    pub ir_peak_index: usize,
    /// `corrected` 生成的校正目标 JSON（`phase_ref=delay_removed`）。
    pub target_json: String,
    /// FIR 系数（长度 = taps）。
    pub coeffs: Vec<f64>,
    /// 设计器是否通过全部质量门。
    pub accepted: bool,
    /// 验证是否通过。
    pub passed: bool,
    /// 带内最大幅度误差（dB；对目标 C）。
    pub max_mag_error_db: f64,
    /// 带内最大相位误差（deg；对目标 C）。
    pub max_phase_error_deg: Option<f64>,
    /// 归一化 RMS 复误差（dB）。
    pub rms_error_db: f64,
    /// 质量门失败项。
    pub failures: Vec<String>,
    /// 预振铃/能量统计。
    pub ringing: Ringing,
    /// 有效支撑 (first, last, length)。
    pub effective_support: (usize, usize, usize),
    /// 有效支撑起点（ms）。
    pub onset_ms: f64,
    /// 系数峰值绝对值。
    pub peak_abs: f64,
    /// 系数和。
    pub sum_coeffs: f64,
    /// 预测残差（对 `H_m_eval·H_fir`）。
    pub predicted: Predicted,
    /// budget 统计；`PhasePolicy::Zero` 时为 None。
    pub budget: Option<BudgetStats>,
}

/// 480 点 log 网格（20 Hz–20 kHz）。
pub fn log_grid() -> Vec<f64> {
    (0..GRID_POINTS)
        .map(|i| GRID_LO_HZ * (GRID_HI_HZ / GRID_LO_HZ).powf(i as f64 / (GRID_POINTS - 1) as f64))
        .collect()
}

/// 找 IR 绝对峰值位置（空 IR 返回 0）。
pub fn find_peak(ir: &[f64]) -> usize {
    let (mut pk, mut best) = (0usize, 0.0f64);
    for (i, &v) in ir.iter().enumerate() {
        if v.abs() > best {
            best = v.abs();
            pk = i;
        }
    }
    pk
}

/// 幅度目标 log-f 线性插值（边界 hold）。`points` 需按频率递增且 ≥2 点。
pub fn interpolate_target(points: &[TargetPoint], f_hz: f64) -> f64 {
    if points.is_empty() {
        return 0.0;
    }
    let lf = f_hz.log10();
    let first = points[0];
    let first_l = first.freq_hz.log10();
    if lf <= first_l {
        return first.mag_db;
    }
    for w in points.windows(2) {
        let (x0, y0) = (w[0].freq_hz, w[0].mag_db);
        let (x1, y1) = (w[1].freq_hz, w[1].mag_db);
        let l0 = x0.log10();
        let l1 = x1.log10();
        if lf <= l1 {
            let t = if l1 > l0 { (lf - l0) / (l1 - l0) } else { 0.0 };
            return y0 + (y1 - y0) * t;
        }
    }
    points[points.len() - 1].mag_db
}

/// 测量 IR → 复频响 `H_m`（480 点 log 网格；`smooth_oct` 宽复数平滑；去峰值延迟；按 1 kHz 幅度归一）。
pub fn measured_response(ir: &[f64], peak: usize, fs: f64, smooth_oct: f64) -> Vec<(f64, f64)> {
    if ir.is_empty() {
        return Vec::new();
    }
    let nfft = ir.len().next_power_of_two().max(8192);
    let mut re = vec![0.0f64; nfft];
    let mut im = vec![0.0f64; nfft];
    re[..ir.len()].copy_from_slice(ir);
    fft_in_place(&mut re, &mut im);
    let df = fs / nfft as f64;
    let grid = log_grid();
    let half = 0.5 * smooth_oct;
    let peak = peak.min(ir.len() - 1);
    let mut out = Vec::with_capacity(grid.len());
    for &fc in &grid {
        let lo = fc / 2.0f64.powf(half);
        let hi = fc * 2.0f64.powf(half);
        let klo = ((lo / df).floor() as usize).min(nfft / 2);
        let khi = ((hi / df).ceil() as usize).min(nfft / 2);
        let mut sr = 0.0f64;
        let mut si = 0.0f64;
        let mut sw = 0.0f64;
        for k in klo..=khi.max(klo) {
            let ang = 2.0 * PI * (k as f64 * df) * (peak as f64) / fs;
            let (sa, ca) = ang.sin_cos();
            let xr = re[k];
            let xi = im[k];
            let rr = xr * ca - xi * sa;
            let ri = xr * sa + xi * ca;
            let w = xr * xr + xi * xi + 1e-30;
            sr += rr * w;
            si += ri * w;
            sw += w;
        }
        out.push((sr / sw, si / sw));
    }
    let mut best = 0usize;
    let mut bestd = f64::INFINITY;
    for (i, &fc) in grid.iter().enumerate() {
        let d = (fc - 1000.0).abs();
        if d < bestd {
            bestd = d;
            best = i;
        }
    }
    let mag1k = (out[best].0 * out[best].0 + out[best].1 * out[best].1)
        .sqrt()
        .max(1e-30);
    for v in out.iter_mut() {
        v.0 /= mag1k;
        v.1 /= mag1k;
    }
    out
}

fn measured_unwrapped_phase(hm: &[(f64, f64)]) -> Vec<f64> {
    let n = hm.len();
    let mut arg = vec![0.0f64; n];
    if n == 0 {
        return arg;
    }
    let mut prev_raw = hm[0].1.atan2(hm[0].0);
    arg[0] = prev_raw;
    for i in 1..n {
        let raw = hm[i].1.atan2(hm[i].0);
        let mut d = raw - prev_raw;
        while d > PI {
            d -= 2.0 * PI;
        }
        while d <= -PI {
            d += 2.0 * PI;
        }
        arg[i] = arg[i - 1] + d;
        prev_raw = raw;
    }
    arg
}

fn band_weight(f: f64, lo: f64, hi: f64, oct_taper: f64) -> f64 {
    if f >= lo && f <= hi {
        return 1.0;
    }
    let lo_s = lo / 2.0f64.powf(oct_taper);
    let hi_e = hi * 2.0f64.powf(oct_taper);
    if f >= lo_s && f < lo {
        return 0.5 * (1.0 - (PI * (f / lo_s).log2() / oct_taper).cos());
    }
    if f > hi && f <= hi_e {
        return 0.5 * (1.0 + (PI * (f / hi).log2() / oct_taper).cos());
    }
    0.0
}

fn wrap180(mut deg: f64) -> f64 {
    while deg > 180.0 {
        deg -= 360.0;
    }
    while deg <= -180.0 {
        deg += 360.0;
    }
    deg
}

fn rms(v: &[f64]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    (v.iter().map(|x| x * x).sum::<f64>() / v.len() as f64).sqrt()
}

fn max_abs(v: &[f64]) -> f64 {
    v.iter().fold(0.0f64, |a, &b| a.max(b.abs()))
}

struct TargetBuild {
    target_json: String,
    target_points: Vec<TargetPoint>,
    t1k: f64,
    eval_hm: Vec<(f64, f64)>,
    budget: Option<BudgetStats>,
}

fn sort_and_validate_target(target: &[TargetPoint]) -> Result<Vec<TargetPoint>, MixedPhaseError> {
    if target.len() < 2 || target.len() > 20_000 {
        return Err(MixedPhaseError::InvalidTarget(
            "目标至少 2 点、至多 20000 点".to_string(),
        ));
    }
    for p in target {
        if !p.freq_hz.is_finite() || p.freq_hz <= 0.0 || !p.mag_db.is_finite() {
            return Err(MixedPhaseError::InvalidTarget(format!(
                "目标点非法（freq={}, mag={}）",
                p.freq_hz, p.mag_db
            )));
        }
    }
    let mut pts: Vec<TargetPoint> = target.to_vec();
    pts.sort_by(|a, b| {
        a.freq_hz
            .partial_cmp(&b.freq_hz)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    // 重复频率按 T11 的 drop_duplicates? 这里直接拒绝，避免静默改变语义。
    for w in pts.windows(2) {
        if (w[1].freq_hz - w[0].freq_hz).abs() <= f64::EPSILON * w[0].freq_hz.max(1.0) {
            return Err(MixedPhaseError::InvalidTarget(format!(
                "目标频率重复：{} Hz",
                w[0].freq_hz
            )));
        }
    }
    Ok(pts)
}

fn build_internal(
    ir: &[f64],
    peak: usize,
    target: &[TargetPoint],
    spec: &MixedPhaseSpec,
) -> Result<TargetBuild, MixedPhaseError> {
    spec.validate()?;
    if ir.is_empty() {
        return Err(MixedPhaseError::InvalidSpec("IR 为空".to_string()));
    }
    if peak >= ir.len() {
        return Err(MixedPhaseError::InvalidSpec(format!(
            "peak_index {} 超出 IR 长度 {}",
            peak,
            ir.len()
        )));
    }
    let target_points = sort_and_validate_target(target)?;
    let grid = log_grid();
    let hm = measured_response(ir, peak, spec.fs, spec.smooth_oct);
    let eval_hm = measured_response(ir, peak, spec.fs, spec.eval_smooth_oct);
    let [band_lo, band_hi] = spec.band_hz;
    let delay = spec.delay_samples as f64;
    let arg_u = measured_unwrapped_phase(&hm);
    let mut phase_ex_budget = vec![0.0f64; grid.len()];
    let mut budget = None;
    if let PhasePolicy::Budget { frac, frac_lo } = spec.phase_policy {
        phase_ex_budget[0] = -arg_u[0];
        let budget_hi = delay * frac * (1.0 - PHASE_BUDGET_SAFETY);
        let budget_lo = delay * frac_lo.unwrap_or(frac) * (1.0 - PHASE_BUDGET_SAFETY);
        let mut clamped_points = 0usize;
        let mut min_fir_gd = f64::INFINITY;
        let mut max_clip = 0.0f64;
        for i in 1..grid.len() {
            let fmid = 0.5 * (grid[i - 1] + grid[i]);
            let df = grid[i] - grid[i - 1];
            let g_adj = (arg_u[i - 1] - arg_u[i]) / (2.0 * PI / spec.fs * df);
            let in_band = fmid >= band_lo && fmid <= band_hi;
            let budget_samples = if fmid < LOW_BAND_SPLIT_HZ {
                budget_lo
            } else {
                budget_hi
            };
            let mut gd_c = g_adj;
            if in_band {
                if g_adj > budget_samples {
                    gd_c = budget_samples;
                    clamped_points += 1;
                    max_clip = max_clip.max(g_adj - budget_samples);
                }
                min_fir_gd = min_fir_gd.min(delay - gd_c);
            }
            phase_ex_budget[i] = phase_ex_budget[i - 1] + 2.0 * PI / spec.fs * gd_c * df;
        }
        let ref_idx = grid
            .iter()
            .position(|&f| f >= band_hi)
            .unwrap_or(grid.len() - 1);
        let corr = phase_ex_budget[ref_idx] + arg_u[ref_idx];
        for v in phase_ex_budget.iter_mut() {
            *v -= corr;
        }
        budget = Some(BudgetStats {
            budget_hi_samples: budget_hi,
            budget_lo_samples: budget_lo,
            frac_hi: frac,
            frac_lo: frac_lo.unwrap_or(frac),
            clamped_points,
            max_uncorrected_gd_samples: max_clip,
            min_fir_gd_samples: if min_fir_gd.is_finite() {
                min_fir_gd
            } else {
                0.0
            },
        });
    }
    let t1k = interpolate_target(&target_points, 1000.0);
    let budget_mode = spec.phase_policy.is_budget();
    // 先把封顶/带边混合后的目标幅度算出来：MinPhase 需要它做同态最小相位。
    let mut m_blend_grid = vec![1.0f64; grid.len()];
    for (i, &f) in grid.iter().enumerate() {
        let (hr, hi) = hm[i];
        let mag_h = (hr * hr + hi * hi).sqrt().max(1e-12);
        let wb = band_weight(f, band_lo, band_hi, 0.5);
        let t_lin = 10.0f64.powf((interpolate_target(&target_points, f) - t1k) / 20.0);
        let mut mag_c = (t_lin / mag_h).clamp(
            10.0f64.powf(-spec.cut_db / 20.0),
            10.0f64.powf(spec.boost_db / 20.0),
        );
        if let Some((cap_lo, cap_hi, cap_db)) = spec.band_cap {
            if f >= cap_lo && f <= cap_hi {
                let g = (20.0 * mag_c.log10()).clamp(-cap_db, cap_db);
                mag_c = 10.0f64.powf(g / 20.0);
            }
        }
        m_blend_grid[i] = 1.0 + wb * (mag_c - 1.0);
    }
    let minphase_ex: Option<Vec<f64>> = if matches!(spec.phase_policy, PhasePolicy::MinPhase) {
        let n_fft = (2 * spec.taps.next_power_of_two()).max(4096);
        let mag_db: Vec<f64> = m_blend_grid
            .iter()
            .map(|m| 20.0 * m.max(1e-12).log10())
            .collect();
        let coeffs = min_phase_from_magnitude_table(&grid, &mag_db, spec.fs, spec.taps, n_fft)
            .map_err(|e| MixedPhaseError::Design {
                code: e.code.to_string(),
                message: e.message,
            })?;
        let mut ph = vec![0.0f64; grid.len()];
        for (i, &f) in grid.iter().enumerate() {
            let w = 2.0 * PI * f / spec.fs;
            let mut re = 0.0f64;
            let mut im = 0.0f64;
            for (n, c) in coeffs.iter().enumerate() {
                let a = w * n as f64;
                re += c * a.cos();
                im -= c * a.sin();
            }
            ph[i] = im.atan2(re);
        }
        Some(ph)
    } else {
        None
    };
    // 带边处理：相位在带外保持为带边的值（不向 1 混成 0），避免带边 0.5 oct taper 在极小 Δf 下
    // 产生负 GD（合成 IR/D=24/band=100 的边界用例；见 REPORT §9.3）。幅度仍用 wb 在带边 taper 到 1；
    // LS 权重在带外为 0，故带外目标相位只影响带边插值的连续性，不改变带内拟合。
    let edge_lo = grid
        .iter()
        .position(|&f| f >= band_lo)
        .unwrap_or(grid.len() - 1);
    let edge_hi = grid.iter().rposition(|&f| f <= band_hi).unwrap_or(0);
    let mut base_phase = vec![0.0f64; grid.len()];
    for (i, v) in base_phase.iter_mut().enumerate() {
        *v = if budget_mode {
            phase_ex_budget[i]
        } else if let Some(mp) = minphase_ex.as_ref() {
            mp[i]
        } else {
            -arg_u[i]
        };
    }
    let mut phase_ex_grid = vec![0.0f64; grid.len()];
    for (i, v) in phase_ex_grid.iter_mut().enumerate() {
        *v = if i < edge_lo {
            base_phase[edge_lo]
        } else if i > edge_hi {
            base_phase[edge_hi]
        } else {
            base_phase[i]
        };
    }
    // 目标导入按相对 1 kHz 的幅度定义 boost 硬上限（§6.5），而上面的 m_blend 是绝对钳位。
    // 当平滑后的 |H(1k)| 略小于 1 时，绝对钳位会产生极小的相对越界（如 18.00984 dB），
    // 被自身的导入硬上限拒绝。这里以网格在 1 kHz 的线性插值与绝对目标一致地再钳位一次，
    // 只影响本会越界的最高峰（不改变 spec.boost_db 上限，也不放宽导入校验）。
    let raw_mag_db: Vec<f64> = m_blend_grid
        .iter()
        .map(|&m| 20.0 * m.max(1e-30).log10())
        .collect();
    let ref_l = REFERENCE_FREQ_HZ.log10();
    let mut ref_db = *raw_mag_db.last().unwrap_or(&0.0);
    for w in 0..grid.len().saturating_sub(1) {
        let l0 = grid[w].log10();
        let l1 = grid[w + 1].log10();
        if ref_l <= l1 {
            let t = if l1 > l0 {
                (ref_l - l0) / (l1 - l0)
            } else {
                0.0
            };
            ref_db = raw_mag_db[w] + (raw_mag_db[w + 1] - raw_mag_db[w]) * t;
            break;
        }
    }
    let relative_ceiling_db = ref_db + BOOST_HARD_LIMIT_DB - 1e-6;
    let mut points = String::from("[");
    for (i, &f) in grid.iter().enumerate() {
        // delay_removed 目标：phase_ex 是 FIR 扣掉线性延迟 ωD 后的剩余相位；带外相位为带边常值。
        let phase_ex = phase_ex_grid[i];
        let m_blend = m_blend_grid[i];
        let (sr, cr) = phase_ex.sin_cos();
        let (er, ei) = (m_blend * cr, m_blend * sr);
        let mag_db = raw_mag_db[i].min(relative_ceiling_db);
        let phase_deg = wrap180(ei.atan2(er).to_degrees());
        if i > 0 {
            points.push(',');
        }
        points.push_str(&format!(
            "{{\"freq_hz\":{f:.6},\"mag_db\":{mag_db:.9},\"phase_deg\":{phase_deg:.9}}}"
        ));
    }
    points.push(']');
    let target_json = format!(
        "{{\"schema\":\"khaen-target-draft/v1\",\"frequency_unit\":\"Hz\",\"magnitude_unit\":\"dB\",\"phase_unit\":\"deg\",\"phase_ref\":\"delay_removed\",\"target_delay_samples\":{delay_samples},\"unwrap_policy\":\"auto\",\"runtime_rate\":{rate},\"normalization\":\"none\",\"reference_gain_db\":0,\"interpolation\":\"log_frequency_linear\",\"edge_policy\":\"hold\",\"note\":\"mixed_phase_design measured-derived correction target\",\"points\":{points}}}",
        delay_samples = spec.delay_samples,
        rate = spec.fs as u32,
    );
    Ok(TargetBuild {
        target_json,
        target_points,
        t1k,
        eval_hm,
        budget,
    })
}

/// 只构造校正目标 JSON（等价于 `design_mixed_phase` 的中间产物；`--dump-target` 等调试用）。
pub fn build_target_json(
    ir: &[f64],
    peak: usize,
    target: &[TargetPoint],
    spec: &MixedPhaseSpec,
) -> Result<String, MixedPhaseError> {
    Ok(build_internal(ir, peak, target, spec)?.target_json)
}

/// T403 设计入口：测量 IR + 幅度目标 → 因果混合相位 FIR + 质量门 + 预测残差。
///
/// `peak` 是对齐峰样本位置（`find_peak` 可给）；目标点可未排序（内部按频率排序）。
pub fn design_mixed_phase(
    ir: &[f64],
    peak: usize,
    target: &[TargetPoint],
    spec: &MixedPhaseSpec,
) -> Result<MixedPhaseDesign, MixedPhaseError> {
    let build = build_internal(ir, peak, target, spec)?;
    let target_curve = import_json_bytes(
        build.target_json.as_bytes(),
        &ImportOptions::new(spec.fs).with_allow_boost(spec.boost_db > 12.0),
    )
    .map_err(|e| MixedPhaseError::TargetImport {
        code: e.code_str().to_string(),
        message: e.detail.clone(),
    })?;
    let mut cspec = CorrectedSpec::corrected(
        spec.fs,
        spec.taps,
        spec.delay_samples,
        [spec.band_hz[0], spec.band_hz[1]],
    );
    if let Some((m, p, r)) = spec.limits {
        cspec = cspec.with_limits(m, p, r);
    }
    let d = design(&cspec, &target_curve).map_err(|e| MixedPhaseError::Design {
        code: e.code().to_string(),
        message: e.message().to_string(),
    })?;
    let [band_lo, band_hi] = spec.band_hz;
    let delay_sec = spec.delay_samples as f64 / spec.fs;
    let grid = log_grid();
    let mut mag_err = Vec::new();
    let mut ph_err = Vec::new();
    let mut rows = Vec::new();
    for (i, &f) in grid.iter().enumerate() {
        if f < band_lo || f > band_hi {
            continue;
        }
        let w = 2.0 * PI * f / spec.fs;
        let mut fr = 0.0f64;
        let mut fi = 0.0f64;
        for (n, &h) in d.coeffs.iter().enumerate() {
            let (s, c) = (w * n as f64).sin_cos();
            fr += h * c;
            fi -= h * s;
        }
        let (hr, hi) = build.eval_hm[i];
        let out_r = hr * fr - hi * fi;
        let out_i = hr * fi + hi * fr;
        let t_lin = 10.0f64.powf((interpolate_target(&build.target_points, f) - build.t1k) / 20.0);
        let mag = (out_r * out_r + out_i * out_i).sqrt().max(1e-30);
        let me = 20.0 * (mag / t_lin.max(1e-30)).log10();
        mag_err.push(me);
        let target_phase = -2.0 * PI * f * delay_sec;
        let (sp, cp) = target_phase.sin_cos();
        let diff_r = out_r * cp + out_i * sp;
        let diff_i = out_i * cp - out_r * sp;
        let pe = diff_i.atan2(diff_r).to_degrees();
        ph_err.push(pe);
        rows.push(PredictedPoint {
            freq_hz: f,
            mag_err_db: me,
            phase_err_deg: pe,
        });
    }
    let ver = &d.verification;
    let ring = &ver.ringing;
    let predicted = Predicted {
        band_mag_rms_db: rms(&mag_err),
        band_mag_max_abs_db: max_abs(&mag_err),
        band_phase_rms_deg: rms(&ph_err),
        band_phase_max_abs_deg: max_abs(&ph_err),
        points: mag_err.len(),
        rows,
    };
    Ok(MixedPhaseDesign {
        spec: spec.clone(),
        applied_delay_samples: d.applied_delay_samples,
        delay_ms: d.delay_ms(),
        ir_peak_index: peak,
        target_json: build.target_json,
        coeffs: d.coeffs.clone(),
        accepted: d.accepted(),
        passed: ver.passed(),
        max_mag_error_db: ver.max_mag_error_db,
        max_phase_error_deg: ver.max_phase_error_deg,
        rms_error_db: ver.rms_error_db,
        failures: ver.failures.clone(),
        ringing: Ringing {
            peak_index: ring.peak_index,
            peak_abs: ring.peak_abs,
            pre_db: ring.pre_db,
            post_db: ring.post_db,
            pre_energy_db: ring.pre_energy_db,
            post_energy_db: ring.post_energy_db,
        },
        effective_support: d.effective_support,
        onset_ms: d.onset_ms,
        peak_abs: d.peak_abs,
        sum_coeffs: d.sum_coeffs,
        predicted,
        budget: build.budget,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat_target() -> Vec<TargetPoint> {
        vec![TargetPoint::new(20.0, 0.0), TargetPoint::new(20_000.0, 0.0)]
    }

    #[test]
    fn target_interpolation_is_log_frequency_linear_with_edge_hold() {
        let pts = vec![
            TargetPoint::new(100.0, -6.0),
            TargetPoint::new(1000.0, 0.0),
            TargetPoint::new(10_000.0, 6.0),
        ];
        assert!((interpolate_target(&pts, 50.0) + 6.0).abs() < 1e-12);
        assert!((interpolate_target(&pts, 100.0) + 6.0).abs() < 1e-12);
        assert!(interpolate_target(&pts, 1000.0).abs() < 1e-12);
        assert!((interpolate_target(&pts, 10_000.0) - 6.0).abs() < 1e-12);
        assert!((interpolate_target(&pts, 50_000.0) - 6.0).abs() < 1e-12);
        // 316.2 Hz 是 100–1000 Hz 的 log 中点 → −3 dB。
        assert!((interpolate_target(&pts, 316.227766) + 3.0).abs() < 1e-4);
    }

    #[test]
    fn spec_validation_rejects_bad_parameters() {
        let mut s = MixedPhaseSpec::default();
        assert!(s.validate().is_ok());
        s.band_hz = [500.0, 300.0];
        assert!(matches!(s.validate(), Err(MixedPhaseError::InvalidSpec(_))));
        let mut s = MixedPhaseSpec::default();
        s.smooth_oct = 0.0;
        assert!(matches!(s.validate(), Err(MixedPhaseError::InvalidSpec(_))));
        let mut s = MixedPhaseSpec::default();
        s.phase_policy = PhasePolicy::Budget {
            frac: 1.5,
            frac_lo: None,
        };
        assert!(matches!(s.validate(), Err(MixedPhaseError::InvalidSpec(_))));
    }

    #[test]
    fn min_phase_policy_builds_and_labels_minphase() {
        let spec = MixedPhaseSpec::new(1024, [200.0, 16_000.0], 240).with_min_phase();
        assert_eq!(spec.phase_policy.label(), "minphase");
        assert!(spec.validate().is_ok());
        let mut ir = vec![0.0f64; 4096];
        ir[512] = 1.0;
        let d = design_mixed_phase(&ir, 512, &flat_target(), &spec).expect("min-phase design");
        assert_eq!(d.spec.phase_policy, PhasePolicy::MinPhase);
        assert_eq!(d.coeffs.len(), 1024);
    }

    #[test]
    fn unit_ir_zero_phase_design_is_causal_and_flattens() {
        let mut ir = vec![0.0f64; 64];
        ir[32] = 1.0;
        let peak = find_peak(&ir);
        assert_eq!(peak, 32);
        let spec = MixedPhaseSpec::new(256, [500.0, 8000.0], 64);
        let d = design_mixed_phase(&ir, peak, &flat_target(), &spec).expect("design must succeed");
        assert_eq!(d.coeffs.len(), 256);
        assert!(d.predicted.points > 0);
        assert!(d.budget.is_none());
        assert!(d.ringing.peak_index == 64 || d.ringing.peak_index + 2 >= 64);
        assert!(
            d.accepted,
            "pure impulse zero-phase target should pass: {:?}",
            d.failures
        );
        assert!(
            d.predicted.band_mag_rms_db < 0.05,
            "mag rms={}",
            d.predicted.band_mag_rms_db
        );
        assert!(
            d.predicted.band_phase_rms_deg < 1.0,
            "phase rms={}",
            d.predicted.band_phase_rms_deg
        );
    }

    #[test]
    fn zero_phase_target_rejects_echo_that_needs_more_delay() {
        // 直达 + 2 ms(96 samples) 回声：在 500 Hz 附近超额群延迟约 45 samples。
        let mut ir = vec![0.0f64; 256];
        ir[0] = 1.0;
        ir[96] = 0.9;
        let peak = find_peak(&ir);
        let spec = MixedPhaseSpec::new(256, [500.0, 16_000.0], 24);
        let err = design_mixed_phase(&ir, peak, &flat_target(), &spec).expect_err("D=24 应非因果");
        assert_eq!(err.code(), "E_FIR_NONCAUSAL", "got {err}");
        assert_eq!(err.stage(), "design");
    }

    #[test]
    fn budget_band_edge_taper_stays_causal_at_low_band() {
        // band_lo=100 落在回声相位剧变区、D=24：旧版把带外相位向 1 混合（taper-to-1），
        // 在 100.124 Hz 产生 −58 samples 的瞬时负 GD；现在带外相位保持带边值，应通过因果。
        let mut ir = vec![0.0f64; 256];
        ir[0] = 1.0;
        ir[96] = 0.9;
        let peak = find_peak(&ir);
        let spec = MixedPhaseSpec::new(256, [100.0, 16_000.0], 24).with_budget(1.0, None);
        let d = design_mixed_phase(&ir, peak, &flat_target(), &spec).expect("budget 带边必须因果");
        let b = d.budget.as_ref().expect("budget stats");
        assert!(b.clamped_points > 0, "应有限幅段: {b:?}");
        assert!(b.min_fir_gd_samples > 0.0, "FIR 最小 GD 应 >0: {b:?}");
    }

    #[test]
    fn budget_policy_is_causal_when_zero_phase_is_not() {
        let mut ir = vec![0.0f64; 256];
        ir[0] = 1.0;
        ir[96] = 0.9;
        let peak = find_peak(&ir);
        let spec = MixedPhaseSpec::new(256, [500.0, 16_000.0], 24).with_budget(1.0, None);
        let d = design_mixed_phase(&ir, peak, &flat_target(), &spec).expect("budget 必须因果");
        let b = d.budget.as_ref().expect("budget stats");
        assert!(b.clamped_points > 0, "应有限幅段: {b:?}");
        assert!(b.min_fir_gd_samples > 0.0, "FIR 最小 GD 应 >0: {b:?}");
        assert!(d.predicted.points > 0);
    }
    #[test]
    fn budget_target_boost_ceiling_is_clamped_relative_to_interpolated_1khz_reference() {
        // 8 样本移动平均 IR 在高频远端形成超过 +18 dB 的深谷，混合目标会触及硬上限。
        // 绝对钳位后按 1 kHz 插值参考再限一次，避免旧缺陷约 18.01 dB 被导入器以 E_TGT_BOOST 拒绝。
        let mut ir = vec![0.0f64; 2048];
        for tap in &mut ir[300..308] {
            *tap = 1.0 / 8.0;
        }
        let mut spec =
            MixedPhaseSpec::new(2048, [20.0, 20_000.0], 480).with_budget(0.75, Some(0.75));
        spec.boost_db = 18.0;
        spec.cut_db = 18.0;
        let json = build_target_json(&ir, 300, &flat_target(), &spec).expect("budget target build");
        let mut max_mag = f64::NEG_INFINITY;
        for seg in json.split("\"mag_db\":").skip(1) {
            let num = seg
                .split([',', '}'])
                .next()
                .unwrap()
                .parse::<f64>()
                .unwrap();
            max_mag = max_mag.max(num);
        }
        assert!(
            max_mag >= 17.99,
            "夹具应触及 boost 上限，实际 max_mag_db={max_mag}"
        );
        assert!(
            max_mag <= 18.0 + 2e-6,
            "相对 1 kHz 参考的 boost 不得超过 18 dB，实际 {max_mag}"
        );
        let built =
            build_internal(&ir, 300, &flat_target(), &spec).expect("clamped target must build");
        assert!(built.target_json.contains("\"target_delay_samples\":480"));
    }
}
