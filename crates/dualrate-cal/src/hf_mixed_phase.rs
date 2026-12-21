//! HF 混合相位设计核 → `dualrate-cal` 的 HF 支路 `W_HF`。
//!
//! 用户 2026-12-16 裁定：不做分频合并后的 per-lane FIR；LR4 分频后 LF/HF 两条支路
//! 各自 FIR 再相加。因此混合相位设计核的输入不是全带测量 IR，而是**分频后的 HF 支路响应**
//! `C_HP(f)·H[p][s](f)`。本模块把该支路频响逆 FFT 回 IR，交给 `khaen_designer::mixed_phase`
//! 设计因果混合相位 FIR，产出可直接放进 `HfSolution.fir`（即 ABI v3 plan 的 HF lane
//! fold FIR）的系数；不产生 `post_fir`，不要求 ABI v4。
//!
//! 边界：默认只用单个参考位置的支路响应（`position`，默认 0）；`average_positions=true`
//! 时用全位置平均幅度 + 参考位置相位（多座位折中，不是逐位置最优）。目标默认
//! 500 Hz–20 kHz 平直，低频交给 LF/BC/PEQ。
//!
//! **档位语义（D-61）**：`HfMixedPhaseProfile` 只表示 HF 支路的抽头数/质量，不是系统延迟档；
//! 分频支路架构没有每 lane 独立 FIR 延迟，系统延迟由 `target_delay_samples` + LF 重采样器/W_LF 决定。

use anyhow::{bail, Context, Result};

use crate::crossover::Crossover;
use crate::linalg::{Cx, Fft};
use crate::model::{
    eval_lf_filters, DualRateConfig, HfMode, HfSolution, LfSolution, PhaseMode, PlantSet,
    TargetCurve,
};
use khaen_designer::mixed_phase::{
    design_mixed_phase, find_peak, MixedPhaseDesign, MixedPhaseSpec, TargetPoint,
};

pub use khaen_designer::mixed_phase::PhasePolicy;

/// HF 混合相位支路质量档（低/标准/高；只改变 500 Hz–20 kHz FIR 抽头数，不是系统延迟）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HfMixedPhaseProfile {
    /// 1024 taps：最低成本，只适合容许多 lane 回退的场景。
    Low,
    /// 2048 taps：中等成本（真实单点 500–20k 约 4/6 过门）。
    Standard,
    /// 4096 taps：追求全通道/单座位高带修正（真实单点 6/6 过门）。
    High,
}

impl HfMixedPhaseProfile {
    /// 档位标签（用于报告/CLI）。
    pub fn label(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Standard => "standard",
            Self::High => "high",
        }
    }

    /// 该档的混合相位设计参数（500 Hz–20 kHz 平直目标、零相位）；
    /// `delay_samples` 只在没有 `target_delay_samples` 的独立支路实验里直接使用。
    pub fn spec(self) -> MixedPhaseSpec {
        let mut spec = match self {
            Self::Low => MixedPhaseSpec::new(1024, [500.0, 20_000.0], 240),
            Self::Standard => MixedPhaseSpec::new(2048, [500.0, 20_000.0], 480),
            Self::High => MixedPhaseSpec::new(4096, [500.0, 20_000.0], 960),
        };
        // HF 支路默认 +18/−18 dB 的幅度上限：与联合 HF 求解器的 18 dB 增益上限对齐。
        // 真实 IR 扫描表明，旧的 +6/−12 dB 会把“校正目标拟合”做得很漂亮，却让最终
        // 预测残差最大到 6.7 dB（例如 ch0 的深谷无法提升）；放到 +18 dB 后高档预测
        // 最大幅度误差降到 0.58 dB 以内。>+12 dB 由混合相位设计核显式 allow_boost 放开。
        spec.boost_db = 18.0;
        spec.cut_db = 18.0;
        spec
    }
}

/// HF 混合相位设计核 → HF 支路的设计选项。
#[derive(Clone, Debug)]
pub struct HfMixedPhaseOptions {
    /// 混合相位设计参数（taps / 校正带 / 延迟 / 相位策略 / 质量门）。
    pub spec: MixedPhaseSpec,
    /// 若给出：把 `spec.delay_samples` 解释为**系统目标延迟**，逐卫星按
    /// `目标延迟 − 该卫星 HF 支路 IR 峰` 计算混合相位设计核的 D（设计核会先对齐 IR 峰）。
    /// 不给出时按 `spec.delay_samples` 原样（独立 HF 支路实验）。
    pub target_delay_samples: Option<u32>,
    /// 使用哪个测量位置的 HF 支路响应（0..P；默认 0）作为设计输入。
    pub position: usize,
    /// 多位置平均：`true` 时幅度取全位置 RMS 平均、相位仍取 `position` 参考位置。
    /// 默认 `false`（保持单位置实验行为）。
    pub average_positions: bool,
    /// 仅 `average_positions=true` 时有效：先按各位置支路 IR 峰对齐到参考峰，再做复数平均
    /// （而不是 RMS 幅度 + 参考相位）。默认 `false`。
    pub align_positions: bool,
    /// 目标幅度曲线（按 log-f 线性插值；默认 500–20k 平直 0 dB）。
    pub target: Vec<TargetPoint>,
    /// 可选：逐卫星幅度目标（如 `robust_hf_target_points` 的结果）；给定时优先于 `target`，
    /// 长度必须等于 `n_hf_speakers`。空表示所有卫星共用 `target`。
    pub lane_targets: Vec<Vec<TargetPoint>>,
    /// 可选：逐卫星绝对幅度缩放（`robust_hf_target_points` 返回的 |W_t(1 kHz)|）。
    /// 混合相位设计核内部把目标在 1 kHz 归零；给定缩放后，实际 |W_HF| 回到目标绝对值。
    /// 空表示按混合相位设计核原始相对口径（1 kHz 增益 0 dB，即不缩放）。
    pub lane_scales: Vec<f64>,
}

impl HfMixedPhaseOptions {
    /// 按质量档构造选项（保留默认目标/多位置开关）。
    pub fn for_profile(profile: HfMixedPhaseProfile) -> Self {
        Self {
            spec: profile.spec(),
            ..Self::default()
        }
    }
}

/// 多位置稳健目标（与 `joint::robust_hf_targets` 同口径，但只输出幅度控制点）：
///
/// 对每个卫星 s、频点 k：
/// - 各位置理想 HF 滤波器 `W_ideal_p = (T_full − LF_contrib_p,s) / (C_HP·H_p,s)`；
/// - 幅度目标 `|W_t| = sqrt(Σ wp·|W_ideal_p|² / Σ wp)`，上限 `cap_db`；
/// - 参考位输出目标 `|a_ref·W_t|`，按 1 kHz 归零并夹到 ±`cap_db`；
/// - 返回 `band_hz` 内的 `TargetPoint`（升序）。相位由混合相位设计核的 Zero 策略统一为线性相位，
///   这里只提供幅度目标，因此它和联合 HF 的“参考位相位 + 功率平均幅度”目标同向。
///
/// 必须传入最终 LF 解 `lf`：HF 分支要补的是 `T_full − C_LP·H·W_LF`，不是裸目标 `T_full`。
pub fn robust_hf_target_points(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    lf: &LfSolution,
    target: &TargetCurve,
    position: usize,
    cap_db: f64,
    band_hz: [f64; 2],
) -> Result<(Vec<Vec<TargetPoint>>, Vec<f64>)> {
    plants.validate(cfg)?;
    let n_p = plants.n_positions();
    if position >= n_p {
        bail!("position={position} 越界（P={n_p}）");
    }
    if !(cap_db.is_finite() && cap_db > 0.0) {
        bail!("cap_db 必须有限且 >0，实际 {cap_db}");
    }
    if !(band_hz[0].is_finite()
        && band_hz[1].is_finite()
        && band_hz[0] > 0.0
        && band_hz[0] < band_hz[1])
    {
        bail!("band_hz={band_hz:?} 非法");
    }
    let n_hf = plants.n_hf_speakers;
    let n_s = plants.n_speakers;
    if n_hf == 0 || n_hf > n_s {
        bail!("n_hf_speakers={n_hf} 必须落在 1..=n_speakers({n_s})");
    }
    let freqs = cfg.freqs();
    let bins = freqs.len();
    let t_full = target.complex(cfg);
    let (c_lp, c_hp) = xover.responses(&freqs);
    let w_lf = eval_lf_filters(lf, cfg)?;
    if w_lf.len() != n_s || w_lf.iter().any(|r| r.len() < n_hf) {
        bail!(
            "LF 解维度 {}×{} 与扬声器/输入数 {n_s}×{n_hf} 不一致",
            w_lf.len(),
            w_lf.first().map_or(0, |r| r.len())
        );
    }
    let wp = plants.position_weights();
    let cap = 10f64.powf(cap_db / 20.0);
    let band: Vec<usize> = (0..bins)
        .filter(|&k| freqs[k] >= band_hz[0] && freqs[k] <= band_hz[1])
        .collect();
    if band.len() < 2 {
        bail!("band_hz={band_hz:?} 内网格点不足 2 个");
    }
    let k1k = (0..bins)
        .min_by(|&a, &b| {
            (freqs[a] - 1000.0)
                .abs()
                .partial_cmp(&(freqs[b] - 1000.0).abs())
                .unwrap()
        })
        .unwrap();
    let mut all_points = Vec::with_capacity(n_hf);
    let mut all_scales = Vec::with_capacity(n_hf);
    for s in 0..n_hf {
        let mut raw_db = vec![f64::NAN; bins];
        let mut wt_1k = f64::NAN;
        for k in 0..bins {
            let mut mag2 = 0.0f64;
            let mut msum = 0.0f64;
            let mut ref_a = Cx::new(0.0, 0.0);
            let mut has_ref = false;
            for p in 0..n_p {
                let a = c_hp[k] * plants.positions[p].h[s][k];
                if a.norm() < 1e-9 {
                    continue;
                }
                let mut lf_contrib = Cx::new(0.0, 0.0);
                for j in 0..n_s {
                    lf_contrib += plants.positions[p].h[j][k] * w_lf[j][s][k];
                }
                lf_contrib *= c_lp[k];
                let w = (t_full[k] - lf_contrib) / a;
                let m = w.norm();
                if !(m.is_finite() && m > 0.0) {
                    continue;
                }
                mag2 += wp[p] * m * m;
                msum += wp[p];
                if p == position {
                    ref_a = a;
                    has_ref = true;
                }
            }
            if msum > 0.0 && has_ref && ref_a.norm() > 1e-12 {
                let wt = (mag2 / msum).sqrt().min(cap);
                let out_mag = ref_a.norm() * wt;
                raw_db[k] = 20.0 * out_mag.max(1e-30).log10();
                if k == k1k {
                    wt_1k = wt;
                }
            }
        }
        let ref_db = raw_db[k1k];
        if !(ref_db.is_finite() && wt_1k.is_finite() && wt_1k > 0.0) {
            bail!("HF 混合相位 robust target lane {s}: 1 kHz 参考目标无效");
        }
        all_scales.push(wt_1k);
        let mut lane_points = Vec::with_capacity(band.len());
        for &k in &band {
            if !raw_db[k].is_finite() {
                continue;
            }
            lane_points.push(TargetPoint::new(
                freqs[k],
                (raw_db[k] - ref_db).clamp(-cap_db, cap_db),
            ));
        }
        if lane_points.len() < 2 {
            bail!("HF 混合相位 robust target lane {s}: 带内有效点不足 2 个");
        }
        all_points.push(lane_points);
    }
    Ok((all_points, all_scales))
}

impl Default for HfMixedPhaseOptions {
    fn default() -> Self {
        Self {
            spec: HfMixedPhaseProfile::High.spec(),
            target_delay_samples: None,
            position: 0,
            average_positions: false,
            align_positions: false,
            target: vec![
                TargetPoint::new(500.0, 0.0),
                TargetPoint::new(20_000.0, 0.0),
            ],
            lane_targets: Vec::new(),
            lane_scales: Vec::new(),
        }
    }
}

/// 单只卫星的 HF 混合相位支路设计结果。
#[derive(Clone, Debug)]
pub struct HfMixedPhaseLane {
    /// 卫星/内容输入下标（0..n_hf_speakers）。
    pub speaker: usize,
    /// 混合相位完整设计结果（系数、质量门、预测、前振铃统计）。
    pub design: MixedPhaseDesign,
}

/// 整条 HF 混合相位支路的设计结果。
#[derive(Clone, Debug)]
pub struct HfMixedPhaseResult {
    /// 可直接交给 `build_plan` / `build_filter_package` 的 HF 解（Fir/Mixed）。
    pub solution: HfSolution,
    /// 逐卫星设计明细（顺序 = speaker 0..n_hf）。
    pub lanes: Vec<HfMixedPhaseLane>,
}

/// 按 4.1.2 HF 支路设计 `W_HF[0..n_hf]`。不读取/修改任何设备状态。
pub fn design_hf_mixed_phase(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    opts: &HfMixedPhaseOptions,
) -> Result<HfMixedPhaseResult> {
    plants.validate(cfg)?;
    let n_hf = plants.n_hf_speakers;
    if n_hf == 0 || n_hf > plants.n_speakers {
        bail!(
            "n_hf_speakers={n_hf} 必须落在 1..=n_speakers({})（HF 只覆盖卫星，Sub 只走 LF）",
            plants.n_speakers
        );
    }
    let n_p = plants.n_positions();
    if opts.position >= n_p {
        bail!("position={} 越界（P={n_p}）", opts.position);
    }
    if (xover.fs - cfg.fs).abs() > 1e-9 {
        bail!("xover.fs={} 与 cfg.fs={} 不一致", xover.fs, cfg.fs);
    }
    let freqs = cfg.freqs();
    let bins = freqs.len();
    if plants.positions[opts.position].h[0].len() != bins {
        bail!(
            "plant bins={} 与 cfg.bins()={bins} 不一致",
            plants.positions[opts.position].h[0].len()
        );
    }
    let (_c_lp, c_hp) = xover.responses(&freqs);
    let fft = Fft::new(cfg.nfft);
    if !opts.lane_targets.is_empty() && opts.lane_targets.len() != n_hf {
        bail!(
            "lane_targets 有 {} 路，必须等于 n_hf_speakers({n_hf})",
            opts.lane_targets.len()
        );
    }
    if !opts.lane_scales.is_empty() {
        if opts.lane_scales.len() != n_hf {
            bail!(
                "lane_scales 有 {} 路，必须等于 n_hf_speakers({n_hf})",
                opts.lane_scales.len()
            );
        }
        if opts
            .lane_scales
            .iter()
            .any(|v| !(v.is_finite() && *v > 0.0))
        {
            bail!("lane_scales 必须全为有限正数");
        }
    }
    let mut fir = Vec::with_capacity(n_hf);
    let mut lanes = Vec::with_capacity(n_hf);
    for s in 0..n_hf {
        // HF 支路（identity W_HF）：C_HP·H[p][s]。多位置模式下幅度取全位置 RMS 平均，
        // 相位保持参考位置（一个 FIR 无法同时对齐所有座位的绝对到达时间）。
        let branch: Vec<Cx> = if opts.average_positions && opts.align_positions {
            // 逐位置建支路 IR，找峰，再按峰差做相位旋转后复数平均。
            let mut branches: Vec<Vec<Cx>> = Vec::with_capacity(n_p);
            let mut peaks: Vec<usize> = Vec::with_capacity(n_p);
            for p in 0..n_p {
                let b: Vec<Cx> = (0..bins)
                    .map(|k| c_hp[k] * plants.positions[p].h[s][k])
                    .collect();
                let ir = fft.irfft(&b);
                peaks.push(find_peak(&ir));
                branches.push(b);
            }
            let ref_peak = peaks[opts.position] as f64;
            (0..bins)
                .map(|k| {
                    let mut sum = Cx::new(0.0, 0.0);
                    for p in 0..n_p {
                        let delta = ref_peak - peaks[p] as f64;
                        let rot = Cx::from_polar(
                            1.0,
                            2.0 * std::f64::consts::PI * k as f64 * delta / cfg.nfft as f64,
                        );
                        sum += branches[p][k] * rot;
                    }
                    sum / n_p as f64
                })
                .collect()
        } else {
            (0..bins)
                .map(|k| {
                    let reference = c_hp[k] * plants.positions[opts.position].h[s][k];
                    if !opts.average_positions {
                        return reference;
                    }
                    let mut power = 0.0f64;
                    for p in 0..n_p {
                        power += (c_hp[k] * plants.positions[p].h[s][k]).norm_sqr();
                    }
                    let avg_mag = (power / n_p as f64).sqrt();
                    Cx::from_polar(avg_mag, reference.arg())
                })
                .collect()
        };
        let ir = fft.irfft(&branch);
        let peak = find_peak(&ir);
        let mut lane_spec = opts.spec.clone();
        if let Some(total) = opts.target_delay_samples {
            lane_spec.delay_samples = total.checked_sub(peak as u32).ok_or_else(|| {
                anyhow::anyhow!(
                    "HF 混合相位 lane {s}: 目标延迟 {total} < 支路峰 {peak}，无法用 D 对齐"
                )
            })?;
        }
        let target = opts.lane_targets.get(s).unwrap_or(&opts.target);
        let mut design = design_mixed_phase(&ir, peak, target, &lane_spec).with_context(|| {
            format!(
                "HF 混合相位 lane {s} (position {}) design failed",
                opts.position
            )
        })?;
        if design.coeffs.len() != lane_spec.taps {
            bail!(
                "HF 混合相位 lane {s} returned {} taps, expected {}",
                design.coeffs.len(),
                lane_spec.taps
            );
        }
        if let Some(&scale) = opts.lane_scales.get(s) {
            for c in design.coeffs.iter_mut() {
                *c *= scale;
            }
            design.peak_abs *= scale;
            design.sum_coeffs *= scale;
            design.ringing.peak_abs *= scale;
        }
        if design.ringing.peak_index < lane_spec.delay_samples as usize {
            bail!(
                "HF 混合相位 lane {s} peak {} is earlier than declared D={}",
                design.ringing.peak_index,
                lane_spec.delay_samples
            );
        }
        fir.push(design.coeffs.clone());
        lanes.push(HfMixedPhaseLane { speaker: s, design });
    }
    Ok(HfMixedPhaseResult {
        solution: HfSolution {
            mode: HfMode::Fir,
            phase: match opts.spec.phase_policy {
                PhasePolicy::MinPhase => PhaseMode::MinPhase,
                PhasePolicy::Zero | PhasePolicy::Budget { .. } => PhaseMode::Mixed,
            },
            fir,
            peq: vec![Vec::new(); n_hf],
        },
        lanes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::{synthetic_plants, SimSpec};

    #[test]
    fn hf_mixed_phase_options_default_is_500_to_20k_20ms_4096() {
        let o = HfMixedPhaseOptions::default();
        assert_eq!(o.spec.taps, 4096);
        assert_eq!(o.spec.band_hz, [500.0, 20_000.0]);
        assert_eq!(o.spec.delay_samples, 960);
    }

    #[test]
    fn latency_profiles_are_5_10_20_ms_and_500_to_20k() {
        for (profile, taps, delay) in [
            (HfMixedPhaseProfile::Low, 1024, 240),
            (HfMixedPhaseProfile::Standard, 2048, 480),
            (HfMixedPhaseProfile::High, 4096, 960),
        ] {
            let spec = profile.spec();
            assert_eq!(spec.taps, taps, "{}", profile.label());
            assert_eq!(spec.delay_samples, delay, "{}", profile.label());
            assert_eq!(spec.band_hz, [500.0, 20_000.0]);
            assert_eq!(
                spec.boost_db,
                18.0,
                "{}: HF 支路 boost 上限",
                profile.label()
            );
            assert_eq!(spec.cut_db, 18.0, "{}: HF 支路 cut 上限", profile.label());
            assert!(!profile.label().is_empty());
        }
    }

    #[test]
    fn rejects_bad_position_and_sub_only_plant() {
        let cfg = DualRateConfig::default();
        let (mut plants, _) = synthetic_plants(&cfg, &SimSpec::default()).unwrap();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let mut o = HfMixedPhaseOptions::default();
        o.position = plants.n_positions();
        assert!(design_hf_mixed_phase(&plants, &cfg, &xover, &o).is_err());
        plants.n_hf_speakers = 0;
        o.position = 0;
        assert!(design_hf_mixed_phase(&plants, &cfg, &xover, &o).is_err());
    }

    #[test]
    fn robust_target_zero_lf_single_position_flat_is_zero_db_and_scale_is_inverse_branch() {
        let cfg = DualRateConfig::default();
        let spec = SimSpec {
            n_positions: 1,
            ..SimSpec::default()
        };
        let (plants, _) = synthetic_plants(&cfg, &spec).unwrap();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let lf = LfSolution {
            taps: cfg.lf_taps,
            filters: vec![vec![vec![0.0; cfg.lf_taps]; plants.n_inputs]; plants.n_speakers],
        };
        let target = TargetCurve::flat(&cfg.freqs(), 0.0, cfg.target_delay);
        let (points, scales) = robust_hf_target_points(
            &plants,
            &cfg,
            &xover,
            &lf,
            &target,
            0,
            18.0,
            [500.0, 20_000.0],
        )
        .unwrap();
        assert_eq!(points.len(), plants.n_hf_speakers);
        assert_eq!(scales.len(), plants.n_hf_speakers);
        let freqs = cfg.freqs();
        let k1k = freqs
            .iter()
            .enumerate()
            .min_by(|a, b| {
                (a.1 - 1000.0)
                    .abs()
                    .partial_cmp(&(b.1 - 1000.0).abs())
                    .unwrap()
            })
            .unwrap()
            .0;
        let (_, c_hp) = xover.responses(&freqs);
        for s in 0..plants.n_hf_speakers {
            assert!(points[s].len() >= 2);
            for p in &points[s] {
                assert!(
                    p.mag_db.abs() < 1e-9,
                    "lane {s} @{} Hz: flat target with zero LF should be 0 dB, got {}",
                    p.freq_hz,
                    p.mag_db
                );
            }
            let a = c_hp[k1k] * plants.positions[0].h[s][k1k];
            let want = 1.0 / a.norm();
            assert!(
                (scales[s] - want).abs() / want < 1e-9,
                "lane {s}: scale {} != 1/|a(1k)| {want}",
                scales[s]
            );
        }
    }

    #[test]
    fn multi_position_average_equals_single_when_all_positions_are_identical() {
        let cfg = DualRateConfig::default();
        let (mut plants, _) = synthetic_plants(&cfg, &SimSpec::default()).unwrap();
        // 只设计 1 只卫星，并把所有位置设成同一响应：平均幅度/参考相位应逐 bit 不变。
        plants.n_hf_speakers = 1;
        let first = plants.positions[0].clone();
        for p in 1..plants.positions.len() {
            plants.positions[p] = first.clone();
        }
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let single = HfMixedPhaseOptions {
            spec: MixedPhaseSpec::new(512, [500.0, 8_000.0], 120),
            ..HfMixedPhaseOptions::default()
        };
        let multi = HfMixedPhaseOptions {
            average_positions: true,
            ..single.clone()
        };
        let aligned = HfMixedPhaseOptions {
            average_positions: true,
            align_positions: true,
            ..single.clone()
        };
        let a = design_hf_mixed_phase(&plants, &cfg, &xover, &single).unwrap();
        let b = design_hf_mixed_phase(&plants, &cfg, &xover, &multi).unwrap();
        let c = design_hf_mixed_phase(&plants, &cfg, &xover, &aligned).unwrap();
        assert_eq!(a.solution.fir.len(), 1);
        assert_eq!(b.solution.fir.len(), 1);
        assert_eq!(c.solution.fir.len(), 1);
        assert_eq!(a.solution.fir[0], b.solution.fir[0]);
        assert_eq!(a.solution.fir[0], c.solution.fir[0]);
    }
}
