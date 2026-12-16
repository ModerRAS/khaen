//! T403 混合相位设计核 → `dualrate-cal` 的 HF 支路 `W_HF`。
//!
//! 用户 2026-12-16 裁定：不做分频合并后的 per-lane FIR；LR4 分频后 LF/HF 两条支路
//! 各自 FIR 再相加。因此 T403 的输入不是全带测量 IR，而是**分频后的 HF 支路响应**
//! `C_HP(f)·H[p][s](f)`。本模块把该支路频响逆 FFT 回 IR，交给 `khaen_designer::t403`
//! 设计因果混合相位 FIR，产出可直接放进 `HfSolution.fir`（即 ABI v3 plan 的 HF lane
//! fold FIR）的系数；不产生 `post_fir`，不要求 ABI v4。
//!
//! 边界：默认只用单个参考位置的支路响应（`position`，默认 0）；`average_positions=true`
//! 时用全位置平均幅度 + 参考位置相位（多座位折中，不是逐位置最优）。目标默认
//! 500 Hz–20 kHz 平直，低频交给 LF/BC/PEQ。
//!
//! **档位语义（D-61）**：`T403QualityProfile` 只表示 HF 支路的抽头数/质量，不是系统延迟档；
//! 分频支路架构没有每 lane 独立 FIR 延迟，系统延迟由 `target_delay_samples` + LF 重采样器/W_LF 决定。

use anyhow::{bail, Context, Result};

use crate::crossover::Crossover;
use crate::linalg::{Cx, Fft};
use crate::model::{DualRateConfig, HfMode, HfSolution, PhaseMode, PlantSet};
use khaen_designer::t403::{design_t403, find_peak, T403Design, T403Spec, TargetPoint};

/// T403 HF 支路质量档（低/标准/高；只改变 500 Hz–20 kHz FIR 抽头数，不是系统延迟）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum T403QualityProfile {
    /// 1024 taps：最低成本，只适合容许多 lane 回退的场景。
    Low,
    /// 2048 taps：中等成本（真实单点 500–20k 约 4/6 过门）。
    Standard,
    /// 4096 taps：追求全通道/单座位高带修正（真实单点 6/6 过门）。
    High,
}

impl T403QualityProfile {
    /// 档位标签（用于报告/CLI）。
    pub fn label(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Standard => "standard",
            Self::High => "high",
        }
    }

    /// 该档的 T403 设计参数（500 Hz–20 kHz 平直目标、零相位）；
    /// `delay_samples` 只在没有 `target_delay_samples` 的独立支路实验里直接使用。
    pub fn spec(self) -> T403Spec {
        let mut spec = match self {
            Self::Low => T403Spec::new(1024, [500.0, 20_000.0], 240),
            Self::Standard => T403Spec::new(2048, [500.0, 20_000.0], 480),
            Self::High => T403Spec::new(4096, [500.0, 20_000.0], 960),
        };
        // HF 支路默认 +18/−18 dB 的幅度上限：与联合 HF 求解器的 18 dB 增益上限对齐。
        // 真实 IR 扫描表明，旧的 +6/−12 dB 会把“校正目标拟合”做得很漂亮，却让最终
        // 预测残差最大到 6.7 dB（例如 ch0 的深谷无法提升）；放到 +18 dB 后高档预测
        // 最大幅度误差降到 0.58 dB 以内。>+12 dB 由 t403 显式 allow_boost 放开。
        spec.boost_db = 18.0;
        spec.cut_db = 18.0;
        spec
    }
}

/// T403 → HF 支路的设计选项。
#[derive(Clone, Debug)]
pub struct T403HfOptions {
    /// T403 设计参数（taps / 校正带 / 延迟 / 相位策略 / 质量门）。
    pub spec: T403Spec,
    /// 若给出：把 `spec.delay_samples` 解释为**系统目标延迟**，逐卫星按
    /// `目标延迟 − 该卫星 HF 支路 IR 峰` 计算 T403 的 D（设计核会先对齐 IR 峰）。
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
}

impl T403HfOptions {
    /// 按质量档构造选项（保留默认目标/多位置开关）。
    pub fn for_profile(profile: T403QualityProfile) -> Self {
        Self {
            spec: profile.spec(),
            ..Self::default()
        }
    }
}

impl Default for T403HfOptions {
    fn default() -> Self {
        Self {
            spec: T403QualityProfile::High.spec(),
            target_delay_samples: None,
            position: 0,
            average_positions: false,
            align_positions: false,
            target: vec![
                TargetPoint::new(500.0, 0.0),
                TargetPoint::new(20_000.0, 0.0),
            ],
        }
    }
}

/// 单只卫星的 HF 支路 T403 设计结果。
#[derive(Clone, Debug)]
pub struct T403HfLane {
    /// 卫星/内容输入下标（0..n_hf_speakers）。
    pub speaker: usize,
    /// T403 完整设计结果（系数、质量门、预测、前振铃统计）。
    pub design: T403Design,
}

/// 整条 HF 支路的 T403 设计结果。
#[derive(Clone, Debug)]
pub struct T403HfResult {
    /// 可直接交给 `build_plan` / `build_filter_package` 的 HF 解（Fir/Mixed）。
    pub solution: HfSolution,
    /// 逐卫星设计明细（顺序 = speaker 0..n_hf）。
    pub lanes: Vec<T403HfLane>,
}

/// 按 4.1.2 HF 支路设计 `W_HF[0..n_hf]`。不读取/修改任何设备状态。
pub fn design_t403_hf(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    opts: &T403HfOptions,
) -> Result<T403HfResult> {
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
                anyhow::anyhow!("T403 HF lane {s}: 目标延迟 {total} < 支路峰 {peak}，无法用 D 对齐")
            })?;
        }
        let design = design_t403(&ir, peak, &opts.target, &lane_spec).with_context(|| {
            format!(
                "T403 HF lane {s} (position {}) design failed",
                opts.position
            )
        })?;
        if design.coeffs.len() != lane_spec.taps {
            bail!(
                "T403 HF lane {s} returned {} taps, expected {}",
                design.coeffs.len(),
                lane_spec.taps
            );
        }
        if design.ringing.peak_index < lane_spec.delay_samples as usize {
            bail!(
                "T403 HF lane {s} peak {} is earlier than declared D={}",
                design.ringing.peak_index,
                lane_spec.delay_samples
            );
        }
        fir.push(design.coeffs.clone());
        lanes.push(T403HfLane { speaker: s, design });
    }
    Ok(T403HfResult {
        solution: HfSolution {
            mode: HfMode::Fir,
            phase: PhaseMode::Mixed,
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
    fn t403_hf_options_default_is_500_to_20k_20ms_4096() {
        let o = T403HfOptions::default();
        assert_eq!(o.spec.taps, 4096);
        assert_eq!(o.spec.band_hz, [500.0, 20_000.0]);
        assert_eq!(o.spec.delay_samples, 960);
    }

    #[test]
    fn latency_profiles_are_5_10_20_ms_and_500_to_20k() {
        for (profile, taps, delay) in [
            (T403QualityProfile::Low, 1024, 240),
            (T403QualityProfile::Standard, 2048, 480),
            (T403QualityProfile::High, 4096, 960),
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
        let mut o = T403HfOptions::default();
        o.position = plants.n_positions();
        assert!(design_t403_hf(&plants, &cfg, &xover, &o).is_err());
        plants.n_hf_speakers = 0;
        o.position = 0;
        assert!(design_t403_hf(&plants, &cfg, &xover, &o).is_err());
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
        let single = T403HfOptions {
            spec: T403Spec::new(512, [500.0, 8_000.0], 120),
            ..T403HfOptions::default()
        };
        let multi = T403HfOptions {
            average_positions: true,
            ..single.clone()
        };
        let aligned = T403HfOptions {
            average_positions: true,
            align_positions: true,
            ..single.clone()
        };
        let a = design_t403_hf(&plants, &cfg, &xover, &single).unwrap();
        let b = design_t403_hf(&plants, &cfg, &xover, &multi).unwrap();
        let c = design_t403_hf(&plants, &cfg, &xover, &aligned).unwrap();
        assert_eq!(a.solution.fir.len(), 1);
        assert_eq!(b.solution.fir.len(), 1);
        assert_eq!(c.solution.fir.len(), 1);
        assert_eq!(a.solution.fir[0], b.solution.fir[0]);
        assert_eq!(a.solution.fir[0], c.solution.fir[0]);
    }
}
