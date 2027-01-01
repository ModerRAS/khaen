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

use khaen_designer::mixed_phase_budget::{
    design_with_common_delay_and_support_fallback, design_with_common_delay_budget,
    BudgetMixedPhaseRequest, ChannelRole, CommonDelayLaneInput, CommonDelaySolution,
    SupportFallbackSolution,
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
    /// 可选预算模式：Some 时用共同系统目标延迟枚举并改写 HF 支路 FIR；None 保持旧固定路径。
    pub budget: Option<HfMixedPhaseBudgetMode>,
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
/// **已知限制（2026-12-23 实测）**：目标点只有幅度，没有残差的逐频点相位；
/// `design_hf_mixed_phase` 的预算路径会把相位统一拉向线性相位，并不能保证
/// `C_LP·H·W_LF + C_HP·H·W_HF` 的复残差相位。强串扰合成夹具因此可出现
/// 系统级 HF 复误差 RMS +3.29 dB、相位 RMS 103.6°（即使单 lane 内部门通过）。
/// 不要把这些内部通过当成系统级或 Dirac 达标；需要多卫星系统级复目标/相位
/// 联合求解，并继续由 `budget_design` 的系统级质量闸门拒绝不可用产物。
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
    robust_hf_target_points_with_lane_targets(
        plants,
        cfg,
        xover,
        lf,
        target,
        &[],
        position,
        cap_db,
        band_hz,
    )
}

/// 与 `robust_hf_target_points` 相同，但支持逐 HF lane 指定残差目标曲线。
///
/// - `lane_targets` 为空：所有卫星 lane 共用 `target`（与旧行为逐 bin 一致）；
/// - `lane_targets` 非空：长度必须等于 `n_hf_speakers`，第 s 条 lane 的
///   `T_full` 取 `lane_targets[s]`，即该 lane 的残差 `T_full − C_LP·H·W_LF`、
///   1 kHz 归零与 `lane_scales` 都按 lane 自己的目标推导。
/// - 只作用于 HF 幅度残差目标；LF MIMO 解与系统级质量门仍由调用方用单一系统目标评估。
pub fn robust_hf_target_points_with_lane_targets(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    lf: &LfSolution,
    target: &TargetCurve,
    lane_targets: &[TargetCurve],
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
    let shared_t_full = target.complex(cfg);
    if !lane_targets.is_empty() {
        if lane_targets.len() != n_hf {
            bail!(
                "逐 HF lane 目标数 {} 必须等于 n_hf_speakers({n_hf})",
                lane_targets.len()
            );
        }
        for (lane, lt) in lane_targets.iter().enumerate() {
            if lt.gain_db.len() != bins {
                bail!(
                    "逐 lane 目标 {lane} 的增益数 {} 必须等于频点网格数 {bins}",
                    lt.gain_db.len()
                );
            }
            if lt.gain_db.iter().any(|g| !g.is_finite()) {
                bail!("逐 lane 目标 {lane} 的增益必须全为有限值");
            }
        }
    }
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
        let lane_t_full = if lane_targets.is_empty() {
            None
        } else {
            Some(lane_targets[s].complex(cfg))
        };
        let t_full: &[Cx] = lane_t_full.as_deref().unwrap_or(shared_t_full.as_slice());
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
            budget: None,
        }
    }
}

/// HF 支路预算模式参数（opt-in；默认 None 走原有固定档位/固定 target_delay 路径）。
#[derive(Clone, Debug)]
pub struct HfMixedPhaseBudgetMode {
    /// 用户可配置总数字延迟预算（ms，含分频 FIR 与其他数字阶段）。
    pub total_delay_ms: f64,
    /// 调用方给出的其他阶段延迟（ms）；缺值必须 fail-closed，不默认 0。
    pub other_stages_delay_ms: Option<f64>,
    /// 各 lane 的 taps 候选（共同 D 下逐 lane 枚举；实际峰须 >= 声明的 FIR D 且 < taps）。
    pub taps_candidates: Vec<usize>,
    /// 系统目标延迟占可用预算的比例候选。
    pub delay_fractions: Vec<f64>,
    /// 可选的绝对系统目标延迟候选（samples），与相对比例候选取并集；空（默认）= 沿用原比例网格。
    /// 上层若需要跨预算不漂移的搜索锚点，可填入如 340 samples（48 kHz 约 7.083 ms）步进的网格；
    /// 超过当前可用 FIR 预算的锚点被忽略，0 或超过 u32::MAX 的值拒绝。仅约束 FIR/系统目标，
    /// 仍需加上调用方的 `other_stages_delay_ms` 后不超过总预算。
    pub system_delay_candidates_samples: Vec<usize>,
    /// 相位预算比例候选。
    pub phase_budget_fractions: Vec<f64>,
    /// 峰前时间窗之外的最大旁瓣门限（dB，负值）。
    pub pre_ringing_threshold_db: f64,
    /// Dirac 角色时间窗（Main 2ms/Support 5ms/Sub 15ms）。
    pub role: ChannelRole,
    /// 可选覆盖 HF 支路校正频带（Hz）；`None`（默认）沿用 `HfMixedPhaseOptions.spec.band_hz`，
    /// 避免预算模式与固定/CLI 配置各自持有固定起点的第二份真值。
    pub band_hz: Option<[f64; 2]>,
    /// 实验 opt-in：这些 HF lane 作为**可选支援**（角色强制 Support）；若共同 D 下没有
    /// 可行设计则退出支援，其 HF FIR 输出全零，其他必需 lane 继续设计。空（默认）= 不退让。
    /// 注意：本层不做增益/声压压力重分配，也不是生产默认。
    pub withdrawable_support_lanes: Vec<usize>,
}

impl HfMixedPhaseBudgetMode {
    pub fn new(total_delay_ms: f64, other_stages_delay_ms: Option<f64>) -> Self {
        Self {
            total_delay_ms,
            other_stages_delay_ms,
            taps_candidates: vec![1024, 2048, 4096],
            delay_fractions: vec![1.0, 0.75, 0.5, 0.25, 0.125, 0.0625, 0.03125],
            system_delay_candidates_samples: Vec::new(),
            phase_budget_fractions: vec![1.0, 0.75, 0.5, 0.25],
            pre_ringing_threshold_db: -40.0,
            role: ChannelRole::Main,
            band_hz: None,
            withdrawable_support_lanes: Vec::new(),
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
    /// 预算模式下的共同 D 候选/所选/可行性明细；固定模式或启用支援退出模式为 None。
    pub budget: Option<CommonDelaySolution>,
    /// opt-in 支援退出模式下的逐候选/退出原因/保留支援统计；未启用为 None。
    pub support_fallback: Option<SupportFallbackSolution>,
}

/// 预算模式必须保证实际 FIR 主峰精确等于声明 FIR 延迟，否则系统峰与共同 D_sys 脱节。
fn ensure_budget_lane_peak_matches_declared(
    mode_label: &str,
    lane: usize,
    actual_peak: usize,
    declared_delay: u32,
) -> Result<()> {
    let declared = declared_delay as usize;
    if actual_peak != declared {
        bail!(
            "HF 预算{mode_label} lane {lane} FIR 实际峰 {actual_peak} 与声明 D={declared_delay} 不一致（晚 {} / 早 {} samples）；会破坏共同系统延迟对齐，拒绝产出 FIR",
            actual_peak.saturating_sub(declared),
            declared.saturating_sub(actual_peak)
        );
    }
    Ok(())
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
    let mut branch_irs: Vec<(Vec<f64>, usize)> = Vec::with_capacity(n_hf);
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
        branch_irs.push((ir, peak));
    }

    let make_solution =
        |phase: PhaseMode, fir: Vec<Vec<f64>>, peq: Vec<Vec<crate::model::PeqBand>>| HfSolution {
            mode: HfMode::Fir,
            phase,
            fir,
            peq,
        };

    if let Some(budget) = &opts.budget {
        if opts.target_delay_samples.is_some() {
            bail!("HF 预算模式不能同时指定 target_delay_samples（共同系统目标延迟由预算搜索决定，避免两个延迟口径）");
        }
        let other = budget.other_stages_delay_ms.ok_or_else(|| {
            anyhow::anyhow!(
                "HF 预算模式必须由调用方给出 other_stages_delay_ms（分频器/LF 重采样/缓冲保护等其他数字阶段延迟）；缺值 fail-closed，不默认 0"
            )
        })?;
        let mut request = BudgetMixedPhaseRequest::new(
            budget.total_delay_ms,
            budget.taps_candidates.clone(),
            budget.band_hz.unwrap_or(opts.spec.band_hz),
            budget.role,
        );
        request.other_stages_delay_ms = other;
        request.fs = cfg.fs;
        request.delay_fractions = budget.delay_fractions.clone();
        request.system_delay_candidates_samples = budget.system_delay_candidates_samples.clone();
        request.phase_budget_fractions = budget.phase_budget_fractions.clone();
        request.pre_ringing_threshold_db = budget.pre_ringing_threshold_db;
        request.boost_db = opts.spec.boost_db;
        request.cut_db = opts.spec.cut_db;
        request.smooth_oct = opts.spec.smooth_oct;
        request.eval_smooth_oct = opts.spec.eval_smooth_oct;
        let withdrawable = &budget.withdrawable_support_lanes;
        if !withdrawable.is_empty() {
            if budget.role == ChannelRole::Support {
                bail!("HF 预算支援退出模式：必需 lane 的 role 不能是 Support（须为 Main/Sub），可选 Support 请列在 withdrawable_support_lanes");
            }
            let mut seen = vec![false; n_hf];
            for &s in withdrawable {
                if s >= n_hf {
                    bail!("HF 预算支援退出模式：withdrawable_support_lanes 含越界 lane {s}（n_hf={n_hf}）");
                }
                if seen[s] {
                    bail!("HF 预算支援退出模式：withdrawable_support_lanes 重复 lane {s}");
                }
                seen[s] = true;
            }
        }
        let lane_inputs: Vec<CommonDelayLaneInput<'_>> = branch_irs
            .iter()
            .enumerate()
            .map(|(s, (ir, peak))| CommonDelayLaneInput {
                ir,
                peak: *peak,
                target: opts.lane_targets.get(s).unwrap_or(&opts.target),
                role: if withdrawable.contains(&s) {
                    ChannelRole::Support
                } else {
                    budget.role
                },
            })
            .collect();
        if !withdrawable.is_empty() {
            let fallback = design_with_common_delay_and_support_fallback(&lane_inputs, &request)
                .with_context(|| {
                    format!(
                        "HF 预算支援退出模式 lane 数 {}，总预算 {:.3} ms，其他阶段 {:.3} ms",
                        n_hf, budget.total_delay_ms, other
                    )
                })?;
            if !fallback.feasible {
                let reasons: Vec<String> = fallback
                    .selected
                    .lanes
                    .iter()
                    .map(|l| {
                        format!(
                            "lane{} role={:?} taps={} D_fir={} accepted={} passed={} pre_pass={} feasible={} score={:.4}",
                            l.lane,
                            lane_inputs[l.lane].role,
                            l.taps,
                            l.fir_delay_samples,
                            l.design.accepted,
                            l.design.passed,
                            l.pre_ringing.passed,
                            l.feasible,
                            l.score
                        )
                    })
                    .collect();
                let withdrawn: Vec<String> = fallback
                    .selected
                    .withdrawn_supports
                    .iter()
                    .map(|w| format!("lane{} role={:?}: {}", w.lane, w.role, w.reason))
                    .collect();
                bail!(
                    "HF 预算支援退出模式仍不可行：总预算 {:.3} ms，其他阶段 {:.3} ms，所选 D_sys={} samples，必需失败 {:?}，保留支援 {}/{}，最差分数 {:.3}；保留 lane [{}]；退出支援 [{}]；未产出 FIR（不做伪成功）",
                    budget.total_delay_ms,
                    other,
                    fallback.selected.system_target_delay_samples,
                    fallback.selected.required_lane_failures,
                    fallback.selected.retained_support_count,
                    fallback.selected.total_support_count,
                    fallback.selected.worst_lane_score,
                    reasons.join(" | "),
                    withdrawn.join(" | ")
                );
            }
            // 上层安全降级：退出支援的 HF lane 输出全零（从 HF 支路退出），不代表已做声压压力重分配。
            let zero_taps = budget.taps_candidates.iter().copied().min().unwrap_or(2);
            let mut fir = vec![vec![0.0; zero_taps]; n_hf];
            let mut lanes = Vec::with_capacity(fallback.selected.lanes.len());
            for lane_candidate in &fallback.selected.lanes {
                let s = lane_candidate.lane;
                let mut design = lane_candidate.design.clone();
                if design.coeffs.len() != lane_candidate.taps {
                    bail!(
                        "HF 预算支援退出模式 lane {s} 返回 {} taps，期望 {}",
                        design.coeffs.len(),
                        lane_candidate.taps
                    );
                }
                ensure_budget_lane_peak_matches_declared(
                    "支援退出模式",
                    s,
                    design.ringing.peak_index,
                    lane_candidate.fir_delay_samples,
                )?;
                if let Some(&scale) = opts.lane_scales.get(s) {
                    for c in design.coeffs.iter_mut() {
                        *c *= scale;
                    }
                    design.peak_abs *= scale;
                    design.sum_coeffs *= scale;
                    design.ringing.peak_abs *= scale;
                }
                fir[s] = design.coeffs.clone();
                lanes.push(HfMixedPhaseLane { speaker: s, design });
            }
            let phase = match opts.spec.phase_policy {
                PhasePolicy::MinPhase => PhaseMode::MinPhase,
                PhasePolicy::Zero | PhasePolicy::Budget { .. } => PhaseMode::Mixed,
            };
            return Ok(HfMixedPhaseResult {
                solution: make_solution(phase, fir, vec![Vec::new(); n_hf]),
                lanes,
                budget: None,
                support_fallback: Some(fallback),
            });
        }
        let solution =
            design_with_common_delay_budget(&lane_inputs, &request).with_context(|| {
                format!(
                    "HF 预算模式 lane 数 {}，总预算 {:.3} ms，其他阶段 {:.3} ms",
                    n_hf, budget.total_delay_ms, other
                )
            })?;
        if !solution.feasible {
            let reasons: Vec<String> = solution
                .selected
                .lanes
                .iter()
                .map(|l| {
                    format!(
                        "lane{} taps={} D_fir={} accepted={} passed={} pre_pass={} pre_db={:?} earliest={:?}ms feasible={} score={:.4}",
                        l.lane, l.taps, l.fir_delay_samples, l.design.accepted, l.design.passed,
                        l.pre_ringing.passed, l.pre_ringing.outside_window_peak_db,
                        l.pre_ringing.earliest_significant_ms, l.feasible, l.score
                    )
                })
                .collect();
            bail!(
                "HF 预算模式没有可行的共同系统目标延迟：总预算 {:.3} ms，其他阶段 {:.3} ms，所选 D_sys={} samples worst_lane_score={:.3}；{}；未产出 FIR（不做伪成功）",
                budget.total_delay_ms,
                other,
                solution.selected.system_target_delay_samples,
                solution.selected.worst_lane_score,
                reasons.join(" | ")
            );
        }
        let mut fir = Vec::with_capacity(n_hf);
        let mut lanes = Vec::with_capacity(n_hf);
        for (s, lane_candidate) in solution.selected.lanes.iter().enumerate() {
            let mut design = lane_candidate.design.clone();
            if design.coeffs.len() != lane_candidate.taps {
                bail!(
                    "HF 预算模式 lane {s} 返回 {} taps，期望 {}",
                    design.coeffs.len(),
                    lane_candidate.taps
                );
            }
            ensure_budget_lane_peak_matches_declared(
                "模式",
                s,
                design.ringing.peak_index,
                lane_candidate.fir_delay_samples,
            )?;
            if let Some(&scale) = opts.lane_scales.get(s) {
                for c in design.coeffs.iter_mut() {
                    *c *= scale;
                }
                design.peak_abs *= scale;
                design.sum_coeffs *= scale;
                design.ringing.peak_abs *= scale;
            }
            fir.push(design.coeffs.clone());
            lanes.push(HfMixedPhaseLane { speaker: s, design });
        }
        let phase = match opts.spec.phase_policy {
            PhasePolicy::MinPhase => PhaseMode::MinPhase,
            PhasePolicy::Zero | PhasePolicy::Budget { .. } => PhaseMode::Mixed,
        };
        return Ok(HfMixedPhaseResult {
            solution: make_solution(phase, fir, vec![Vec::new(); n_hf]),
            lanes,
            budget: Some(solution),
            support_fallback: None,
        });
    }

    let mut fir = Vec::with_capacity(n_hf);
    let mut lanes = Vec::with_capacity(n_hf);
    for (s, (ir, peak)) in branch_irs.into_iter().enumerate() {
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
    let phase = match opts.spec.phase_policy {
        PhasePolicy::MinPhase => PhaseMode::MinPhase,
        PhasePolicy::Zero | PhasePolicy::Budget { .. } => PhaseMode::Mixed,
    };
    Ok(HfMixedPhaseResult {
        solution: make_solution(phase, fir, vec![Vec::new(); n_hf]),
        lanes,
        budget: None,
        support_fallback: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linalg::{Cx, Fft};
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
    #[test]
    fn budget_mode_fail_closed_without_other_stages_or_with_fixed_target_delay() {
        let cfg = DualRateConfig::default();
        let spec = SimSpec {
            n_speakers: 2,
            n_hf_speakers: 2,
            n_positions: 1,
            ..SimSpec::default()
        };
        let (plants, _) = synthetic_plants(&cfg, &spec).unwrap();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let mut o = HfMixedPhaseOptions::default();
        let mut b = HfMixedPhaseBudgetMode::new(60.0, None);
        b.taps_candidates = vec![1024];
        o.budget = Some(b.clone());
        let err = design_hf_mixed_phase(&plants, &cfg, &xover, &o)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("other_stages_delay_ms"),
            "缺少其他阶段延迟必须报错: {err}"
        );
        b.other_stages_delay_ms = Some(10.0);
        o.budget = Some(b);
        o.target_delay_samples = Some(1024);
        let err = design_hf_mixed_phase(&plants, &cfg, &xover, &o)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("target_delay_samples"),
            "共同 D 与固定 target_delay 不得同时给: {err}"
        );
    }

    fn budget_test_fixture() -> (DualRateConfig, PlantSet, Crossover) {
        let cfg = DualRateConfig::default();
        let spec = SimSpec {
            n_speakers: 2,
            n_hf_speakers: 2,
            n_positions: 1,
            ..SimSpec::default()
        };
        let (plants, _) = synthetic_plants(&cfg, &spec).unwrap();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        (cfg, plants, xover)
    }

    #[test]
    fn budget_mode_selects_one_shared_system_target_delay_and_rewrites_hf_fir() {
        let (cfg, plants, xover) = budget_test_fixture();
        let mut fixed = HfMixedPhaseOptions::default();
        fixed.spec = HfMixedPhaseProfile::High.spec();
        let mut o = fixed.clone();
        let mut b = HfMixedPhaseBudgetMode::new(60.0, Some(10.0));
        b.taps_candidates = vec![2048];
        b.delay_fractions = vec![0.5];
        b.system_delay_candidates_samples.clear();
        b.phase_budget_fractions = vec![0.5, 0.25];
        // 该合成夹具在默认 −40 dB/2ms 下两 lane 实测约 −38.7/−37.3 dB，会且应被默认门拒绝；
        // 本用例只验证共同 D 接线与真实系数改写，显式放宽到 −35 dB（不放宽任何生产默认）。
        b.pre_ringing_threshold_db = -35.0;
        b.role = ChannelRole::Main;
        assert_eq!(
            b.band_hz, None,
            "预算模式默认沿用 opts.spec 的可配置 HF 支路频带"
        );
        o.budget = Some(b);
        let result = match design_hf_mixed_phase(&plants, &cfg, &xover, &o) {
            Ok(r) => r,
            Err(e) => panic!("budget design failed: {e:#}"),
        };
        let sol = result.budget.as_ref().expect("budget solution report");
        assert!(sol.feasible, "selected {:?}", sol.selected);
        assert_eq!(sol.total_budget_samples, 2880);
        assert_eq!(sol.other_stages_samples, 480);
        assert_eq!(sol.available_for_fir_samples, 2400);
        assert_eq!(result.lanes.len(), 2);
        assert_eq!(result.solution.fir.len(), 2);
        let freqs = cfg.freqs();
        let (_c_lp, c_hp) = xover.responses(&freqs);
        let fft = Fft::new(cfg.nfft);
        let mut worst_actual = 0usize;
        for (s, lane) in sol.selected.lanes.iter().enumerate() {
            let branch: Vec<Cx> = (0..freqs.len())
                .map(|k| c_hp[k] * plants.positions[0].h[s][k])
                .collect();
            let ir = fft.irfft(&branch);
            let branch_peak = find_peak(&ir);
            assert_eq!(
                lane.fir_delay_samples as usize + branch_peak,
                sol.selected.system_target_delay_samples as usize,
                "每 lane FIR D 必须 = 同一 D_sys − 实测支路 IR 峰"
            );
            assert_eq!(lane.lane, s);
            assert!(lane.feasible);
            assert!(lane.design.ringing.peak_index >= lane.fir_delay_samples as usize);
            assert_eq!(lane.taps, 2048);
            assert_eq!(result.lanes[s].design.coeffs.len(), 2048);
            assert_eq!(result.solution.fir[s], result.lanes[s].design.coeffs);
            assert_eq!(
                result.lanes[s].design.ringing.peak_index,
                lane.design.ringing.peak_index
            );
            let actual_system_output = branch_peak + lane.design.ringing.peak_index;
            assert_eq!(
                actual_system_output, sol.selected.system_target_delay_samples as usize,
                "预算共同 D 成功路径的实际系统输出峰必须落在声明的 D_sys 上，不能仅不超过可用预算"
            );
            worst_actual = worst_actual.max(actual_system_output);
        }
        assert_eq!(sol.selected.system_target_delay_samples, 1200);
        assert!(worst_actual + sol.other_stages_samples <= sol.total_budget_samples);
        let fixed_res = design_hf_mixed_phase(&plants, &cfg, &xover, &fixed).unwrap();
        assert_ne!(
            result.solution.fir, fixed_res.solution.fir,
            "预算模式应实际改变 HF 支路 FIR 系数"
        );
    }

    #[test]
    fn budget_mode_default_pre_ringing_gate_rejects_instead_of_faking_success() {
        let (cfg, plants, xover) = budget_test_fixture();
        let mut o = HfMixedPhaseOptions::default();
        o.spec = HfMixedPhaseProfile::High.spec();
        let mut b = HfMixedPhaseBudgetMode::new(60.0, Some(10.0));
        b.taps_candidates = vec![2048];
        b.delay_fractions = vec![0.5];
        b.phase_budget_fractions = vec![0.5];
        b.role = ChannelRole::Main;
        assert_eq!(b.pre_ringing_threshold_db, -40.0);
        o.budget = Some(b);
        let err = format!(
            "{:#}",
            design_hf_mixed_phase(&plants, &cfg, &xover, &o).unwrap_err()
        );
        assert!(err.contains("没有可行的共同系统目标延迟"), "{err}");
        assert!(
            err.contains("pre_pass=false"),
            "必须是默认前振铃门导致不可行: {err}"
        );
        assert!(err.contains("未产出 FIR"), "失败不得返回伪成功 FIR: {err}");
    }
    #[test]
    fn budget_support_withdrawal_is_opt_in_and_zeroes_only_withdrawn_lane_fir() {
        let cfg = DualRateConfig::default();
        let spec = SimSpec {
            n_speakers: 3,
            n_hf_speakers: 3,
            n_positions: 1,
            ..SimSpec::default()
        };
        let (plants, _) = synthetic_plants(&cfg, &spec).unwrap();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let mut o = HfMixedPhaseOptions::default();
        o.spec = HfMixedPhaseProfile::High.spec();
        // lane0 是必需主箱；lane1 是正常支援；lane2 给非法目标（重复频点）模拟需退出的支援。
        o.lane_targets = vec![
            o.target.clone(),
            o.target.clone(),
            vec![TargetPoint::new(1000.0, 0.0), TargetPoint::new(1000.0, 0.0)],
        ];
        let mut b = HfMixedPhaseBudgetMode::new(60.0, Some(10.0));
        b.taps_candidates = vec![2048];
        b.delay_fractions = vec![0.5];
        b.phase_budget_fractions = vec![0.5, 0.25];
        b.pre_ringing_threshold_db = -35.0;
        b.role = ChannelRole::Main;
        b.withdrawable_support_lanes = vec![1, 2];
        let mut disabled = o.clone();
        disabled.budget = Some({
            let mut d = b.clone();
            d.withdrawable_support_lanes.clear();
            d
        });
        let err = format!(
            "{:#}",
            design_hf_mixed_phase(&plants, &cfg, &xover, &disabled).unwrap_err()
        );
        assert!(
            err.contains("lane2") && err.contains("目标频率重复"),
            "默认不允许退出时 lane2 无法设计必须整体失败: {err}"
        );

        o.budget = Some(b);
        let result = match design_hf_mixed_phase(&plants, &cfg, &xover, &o) {
            Ok(r) => r,
            Err(e) => panic!("support withdrawal design failed: {e:#}"),
        };
        assert!(result.budget.is_none());
        let fallback = result
            .support_fallback
            .as_ref()
            .expect("support fallback report");
        assert!(fallback.feasible, "selected {:?}", fallback.selected);
        assert_eq!(fallback.selected.lanes.len(), 2);
        assert_eq!(fallback.selected.lanes[0].lane, 0);
        assert_eq!(fallback.selected.lanes[1].lane, 1);
        assert_eq!(fallback.selected.withdrawn_supports.len(), 1);
        assert_eq!(fallback.selected.withdrawn_supports[0].lane, 2);
        assert_eq!(
            fallback.selected.withdrawn_supports[0].role,
            ChannelRole::Support
        );
        assert!(!fallback.selected.withdrawn_supports[0].reason.is_empty());
        assert_eq!(fallback.selected.retained_support_count, 1);
        assert_eq!(fallback.selected.total_support_count, 2);
        assert_eq!(result.lanes.len(), 2);
        assert_eq!(result.lanes[0].speaker, 0);
        assert_eq!(result.lanes[1].speaker, 1);
        let report = crate::budget_report::hf_budget_report(&result)
            .unwrap()
            .expect("fallback result must yield a diagnostic report");
        assert_eq!(report["mode"], "support_fallback");
        assert_eq!(report["feasible"], true);
        assert_eq!(report["full_support_capacity_met"], false);
        assert_eq!(report["residual_support_shortfall"], 1);
        assert_eq!(report["pressure_redistribution_modeled"], false);
        assert_eq!(report["headroom_overload_check_modeled"], false);
        let limitations = report["support_fallback_limitations"]
            .as_str()
            .expect("support_fallback_limitations 必须是字符串");
        assert!(
            limitations.contains("未做支援压力")
                && limitations.contains("过载核查")
                && limitations.contains("全零安全占位")
                && limitations.contains("不代表满支援容量"),
            "support_fallback_limitations 必须披露未做压力重分配/过载核查: {limitations}"
        );
        assert_eq!(report["selected"]["lanes"].as_array().unwrap().len(), 2);
        assert_eq!(report["selected"]["retained_support_count"], 1);
        assert_eq!(report["selected"]["total_support_count"], 2);
        assert_eq!(report["selected"]["full_support_capacity_met"], false);
        assert_eq!(report["selected"]["residual_support_shortfall"], 1);
        assert_eq!(report["selected"]["pressure_redistribution_modeled"], false);
        assert_eq!(report["selected"]["headroom_overload_check_modeled"], false);
        assert_eq!(report["selected"]["withdrawn_supports"][0]["lane"], 2);
        assert_eq!(
            report["selected"]["withdrawn_supports"][0]["role"],
            "Support"
        );
        assert!(!report["selected"]["withdrawn_supports"][0]["reason"]
            .as_str()
            .unwrap()
            .is_empty());
        assert!(!report["candidates"][0]["withdrawn_lanes"]
            .as_array()
            .unwrap()
            .is_empty());
        assert_eq!(report["candidates"][0]["full_support_capacity_met"], false);
        assert_eq!(report["candidates"][0]["residual_support_shortfall"], 1);
        assert_eq!(result.solution.fir.len(), 3);
        assert_eq!(result.solution.fir[0], result.lanes[0].design.coeffs);
        assert_eq!(result.solution.fir[1], result.lanes[1].design.coeffs);
        assert!(result.solution.fir[0].iter().any(|c| *c != 0.0));
        assert!(result.solution.fir[1].iter().any(|c| *c != 0.0));
        assert_eq!(result.solution.fir[2].len(), 2048);
        assert!(
            result.solution.fir[2].iter().all(|c| *c == 0.0),
            "退出的 HF lane 只能输出全零安全占位"
        );
    }

    #[test]
    fn budget_support_withdrawal_validates_indices_uniqueness_and_required_role() {
        let (cfg, plants, xover) = budget_test_fixture();
        let mut o = HfMixedPhaseOptions::default();
        let mut base = HfMixedPhaseBudgetMode::new(60.0, Some(10.0));
        base.taps_candidates = vec![2048];
        base.delay_fractions = vec![0.5];
        base.phase_budget_fractions = vec![0.5];

        let mut out_of_range = base.clone();
        out_of_range.withdrawable_support_lanes = vec![2];
        o.budget = Some(out_of_range);
        let err = format!(
            "{:#}",
            design_hf_mixed_phase(&plants, &cfg, &xover, &o).unwrap_err()
        );
        assert!(err.contains("越界 lane 2"), "{err}");

        let mut duplicate = base.clone();
        duplicate.withdrawable_support_lanes = vec![1, 1];
        o.budget = Some(duplicate);
        let err = format!(
            "{:#}",
            design_hf_mixed_phase(&plants, &cfg, &xover, &o).unwrap_err()
        );
        assert!(err.contains("重复 lane 1"), "{err}");

        let mut wrong_role = base;
        wrong_role.role = ChannelRole::Support;
        wrong_role.withdrawable_support_lanes = vec![1];
        o.budget = Some(wrong_role);
        let err = format!(
            "{:#}",
            design_hf_mixed_phase(&plants, &cfg, &xover, &o).unwrap_err()
        );
        assert!(err.contains("role 不能是 Support"), "{err}");
    }
    #[test]
    fn budget_lane_peak_mismatch_is_rejected_in_both_directions() {
        assert!(ensure_budget_lane_peak_matches_declared("模式", 2, 510, 510).is_ok());
        let late = ensure_budget_lane_peak_matches_declared("模式", 2, 511, 510)
            .unwrap_err()
            .to_string();
        assert!(
            late.contains("晚 1") && late.contains("声明 D=510") && late.contains("拒绝产出 FIR"),
            "{late}"
        );
        let early = ensure_budget_lane_peak_matches_declared("支援退出模式", 1, 509, 510)
            .unwrap_err()
            .to_string();
        assert!(
            early.contains("早 1") && early.contains("lane 1") && early.contains("拒绝产出 FIR"),
            "{early}"
        );
    }

    #[test]
    fn budget_mode_absolute_delay_candidates_survive_wrapper_and_override_ratio_grid() {
        let (cfg, plants, xover) = budget_test_fixture();
        let mut o = HfMixedPhaseOptions::default();
        o.spec = HfMixedPhaseProfile::High.spec();
        let defaults = HfMixedPhaseBudgetMode::new(60.0, Some(10.0));
        assert!(defaults.system_delay_candidates_samples.is_empty());
        assert_eq!(
            defaults.delay_fractions,
            vec![1.0, 0.75, 0.5, 0.25, 0.125, 0.0625, 0.03125]
        );
        let mut b = HfMixedPhaseBudgetMode::new(60.0, Some(10.0));
        b.taps_candidates = vec![2048];
        b.delay_fractions.clear();
        b.system_delay_candidates_samples = vec![1200];
        b.phase_budget_fractions = vec![0.5, 0.25];
        b.pre_ringing_threshold_db = -35.0;
        b.role = ChannelRole::Main;
        o.budget = Some(b.clone());
        let result = match design_hf_mixed_phase(&plants, &cfg, &xover, &o) {
            Ok(r) => r,
            Err(e) => panic!("absolute candidate budget design failed: {e:#}"),
        };
        let sol = result.budget.as_ref().expect("budget solution report");
        assert!(sol.feasible);
        assert_eq!(sol.selected.system_target_delay_samples, 1200);
        assert_eq!(sol.selected.lanes.len(), 2);
        let report = crate::budget_report::hf_budget_report(&result)
            .unwrap()
            .expect("budget result must yield a diagnostic report");
        assert_eq!(
            report["schema"],
            crate::budget_report::HF_BUDGET_REPORT_SCHEMA
        );
        assert_eq!(report["mode"], "common_delay");
        assert_eq!(report["feasible"], true);
        assert_eq!(report["budget"]["total_delay_ms"], 60.0);
        assert_eq!(report["budget"]["total_budget_samples"], 2880);
        assert_eq!(report["budget"]["other_stages_samples"], 480);
        assert_eq!(report["budget"]["available_for_fir_samples"], 2400);
        assert_eq!(report["selected"]["system_target_delay_samples"], 1200);
        let lanes = report["selected"]["lanes"].as_array().unwrap();
        assert_eq!(lanes.len(), 2);
        for lane in lanes {
            assert_eq!(lane["feasible"], true);
            assert_eq!(lane["quality_gates"]["accepted"], true);
            assert_eq!(lane["quality_gates"]["passed"], true);
            assert_eq!(
                lane["quality_gates"]["failures"].as_array().unwrap().len(),
                0
            );
            assert_eq!(lane["pre_ringing"]["window_ms"], 2.0);
            assert_eq!(lane["pre_ringing"]["passed"], true);
            let gd = &lane["predicted"]["estimated_group_delay"];
            assert_eq!(gd["model_only"], true);
            let min = gd["min_samples"].as_f64().unwrap();
            let max = gd["max_samples"].as_f64().unwrap();
            let mean = gd["mean_samples"].as_f64().unwrap();
            assert!(min.is_finite() && mean.is_finite() && max.is_finite());
            assert!(min <= mean + 1e-12 && mean <= max + 1e-12);
            assert!(lane["phase_policy"].is_object());
        }
        assert!(!report["candidates"].as_array().unwrap().is_empty());
        assert!(report["candidates"][0]["lanes"][0]
            .get("predicted")
            .is_none());
        let mut without_budget = result.clone();
        without_budget.budget = None;
        without_budget.support_fallback = None;
        assert!(crate::budget_report::hf_budget_report(&without_budget)
            .unwrap()
            .is_none());
        b.system_delay_candidates_samples = vec![0];
        o.budget = Some(b);
        let err = format!(
            "{:#}",
            design_hf_mixed_phase(&plants, &cfg, &xover, &o).unwrap_err()
        );
        assert!(err.contains("1..=u32::MAX"), "{err}");
    }
}
