//! 可配置系统延迟预算下的候选搜索：共同 D_sys / HF 抽头候选 → 标准联合基线 →
//! 系统级多位置复数 HF/LF 交替块 → 保守系统质量门与统一 J 双验收。
//!
//! 每个候选先检查 `D_sys` 不超过调用方给出的剩余数字延迟预算，再运行同候选的
//! 标准联合基线与系统级 HF/LF 交替块。若交替块严格降低统一 J **且**通过四频带
//! 内部保守质量门，选交替块；若交替块未改善或未过门，但**标准联合基线自身**已
//! 通过同一质量门，则保留标准联合基线为可用候选（`choice=StandardJointBaseline`），
//! 不把“无需再改”误判为无候选。两者都不满足的候选被拒绝，全部被拒绝时
//! `selected_index=None`，不写方案。
//!
//! 边界：内部质量门不是 Dirac 合格；`other_stages_delay_ms` 仍是调用方给出的其他
//! 数字阶段延迟，不是自动整链核算。输出仅在内存中，不写设备/ABI v3。

use anyhow::{bail, Result};

use crate::crossover::Crossover;
use crate::joint::{
    objective_from_total, run_joint_calibration, JointOptions, JointResult, Objective,
};
use crate::metrics::{evaluate_system, BandMetrics};
use crate::model::{DualRateConfig, HfMode, PlantSet, TargetCurve, Weights};
use crate::system_budget::{
    optimize_system_hf_lf_alternating, SystemHfOptions, SystemJointOptimization,
};

/// 内部保守系统质量门阈值（与导出闸门同口径，绝不是 Dirac 合格线）。
pub const SYSTEM_GATE_MAX_RMS_COMPLEX_DB: f64 = -6.0;
/// 平均幅度偏差/平均绝对幅度偏差的保守上限（dB）。
pub const SYSTEM_GATE_MAX_MEAN_MAG_DB: f64 = 1.0;

/// 候选搜索输入。总预算和抽头/延迟候选均由调用方按当前生效配置给出。
#[derive(Clone, Debug)]
pub struct SystemBudgetSearchOptions {
    /// 整条数字链路总延迟预算上限（ms）。
    pub total_delay_ms: f64,
    /// 调用方给定的其他数字阶段延迟（ms）；未知时不应调用本入口。
    pub other_stages_delay_ms: f64,
    /// 候选共同系统目标延迟 D_sys（48 kHz samples）；必须 >=1 且不超过剩余预算。
    pub candidate_system_delays_samples: Vec<usize>,
    /// 候选 HF FIR 抽头数；必须 > D_sys 且 <= nfft。
    pub candidate_hf_taps: Vec<usize>,
    /// HF 峰前保护时间窗（48 kHz samples），默认 96 = 2 ms 主扬声器 Dirac 口径。
    pub pre_window_samples: usize,
    /// 系统级 HF/LF 交替最大轮数。
    pub max_outer_rounds: usize,
}

impl SystemBudgetSearchOptions {
    /// 以总预算和其他阶段延迟初始化；候选列表必须由调用方填写。
    pub fn new(total_delay_ms: f64, other_stages_delay_ms: f64) -> Self {
        Self {
            total_delay_ms,
            other_stages_delay_ms,
            candidate_system_delays_samples: Vec::new(),
            candidate_hf_taps: Vec::new(),
            pre_window_samples: 96,
            max_outer_rounds: 3,
        }
    }
}

/// 单个候选的独立验收结果。
#[derive(Clone, Debug)]
pub struct SystemBudgetCandidate {
    /// 只在内存中的候选配置（D_sys 与 HF taps 已写入）。
    pub config: DualRateConfig,
    /// 候选共同系统目标延迟（48 kHz samples）。
    pub system_delay_samples: usize,
    /// 候选 HF FIR 抽头数。
    pub hf_taps: usize,
    /// 同候选的标准联合校准在交替优化前的统一目标。
    pub candidate_baseline_objective: Objective,
    /// 同候选的标准联合校准解（含 LF/HF FIR、总响应）；交替块未改善或未过门时
    /// 若该基线过门，这是 `chosen_total` 返回的可用解。
    pub baseline_solution: JointResult,
    /// 标准联合初始化后，经系统级复数 HF/LF 交替块得到的结果。
    pub refined: SystemJointOptimization,
    /// 候选标准联合基线的四频带系统指标。
    pub baseline_metrics: Vec<BandMetrics>,
    /// 候选标准联合基线自身的四频带内部保守质量门。
    pub baseline_quality_gate: SystemQualityGate,
    /// 交替块结果的四频带系统指标。
    pub refined_metrics: Vec<BandMetrics>,
    /// 交替块相对候选自身标准联合基线是否严格改善。
    pub strictly_improved_candidate_baseline: bool,
    /// 交替块统一 J 是否严格低于**同一候选配置**的标准联合基线（同 D_sys/同 taps）。
    pub beats_standard_joint_baseline: bool,
    /// 交替块统一 J 是否也严格低于原始配置（预算生效前）的标准联合基线；仅诊断，
    /// 不参与验收，因为原始配置的 D_sys 可能超出本次调用方预算。
    pub beats_original_config_baseline: bool,
    /// 交替块结果自身的四频带内部保守质量门（基线门另见 `baseline_quality_gate`）。
    pub quality_gate: SystemQualityGate,
    /// 被选为可用候选的解类型；两种条件都不满足时为 None。
    pub choice: Option<SystemBudgetCandidateChoice>,
    /// `choice.is_some()`。
    pub eligible: bool,
}

/// 可用候选的解类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SystemBudgetCandidateChoice {
    /// 交替块未改善或未过门，但同候选标准联合基线已通过质量门；直接保留基线解。
    StandardJointBaseline,
    /// 交替块严格低于同候选标准基线且通过质量门。
    RefinedBlocks,
}

impl SystemBudgetCandidate {
    /// 被选候选的统一目标：按实际采用的解（基线或交替块）取值。
    pub fn chosen_objective(&self) -> Option<&Objective> {
        match self.choice? {
            SystemBudgetCandidateChoice::StandardJointBaseline => {
                Some(&self.candidate_baseline_objective)
            }
            SystemBudgetCandidateChoice::RefinedBlocks => Some(&self.refined.objective),
        }
    }

    /// 被选候选实际采用的总响应。
    pub fn chosen_total(&self) -> Option<&crate::model::TotalResponse> {
        match self.choice? {
            SystemBudgetCandidateChoice::StandardJointBaseline => {
                Some(&self.baseline_solution.total)
            }
            SystemBudgetCandidateChoice::RefinedBlocks => Some(&self.refined.total),
        }
    }

    /// 被选候选实际采用的内部质量门结果。
    pub fn chosen_quality_gate(&self) -> Option<&SystemQualityGate> {
        match self.choice? {
            SystemBudgetCandidateChoice::StandardJointBaseline => Some(&self.baseline_quality_gate),
            SystemBudgetCandidateChoice::RefinedBlocks => Some(&self.quality_gate),
        }
    }
}

/// 内部保守系统质量门结果（不是 Dirac 判定）。
#[derive(Clone, Debug)]
pub struct SystemQualityGate {
    /// 四频带全部有限且满足 RMS/幅度偏差阈值。
    pub passed: bool,
    /// 失败原因；空表示内部通过。
    pub failures: Vec<String>,
}

/// 系统预算候选搜索结果；`selected_index` 只在全部验收条件满足时出现。
#[derive(Clone, Debug)]
pub struct SystemBudgetSearchOutcome {
    /// 调用方给出的总数字延迟预算（ms）。
    pub total_delay_ms: f64,
    /// 调用方给出的其他数字阶段延迟（ms）。
    pub other_stages_delay_ms: f64,
    /// 换算后的剩余 HF/系统 FIR 可用延迟（ms）。
    pub available_fir_delay_ms: f64,
    /// 向下取整后的最大 D_sys（samples）。
    pub max_system_delay_samples: usize,
    /// 原始配置（预算生效前）标准联合基线的统一 J；跨 D 比较仅作诊断。
    pub standard_joint_objective_j_total: f64,
    /// 原始配置标准联合基线四频带指标。
    pub standard_joint_metrics: Vec<BandMetrics>,
    /// 按输入顺序评估的全部候选（含拒绝原因字段）。
    pub candidates: Vec<SystemBudgetCandidate>,
    /// 被选候选索引；无候选同时满足双验收时为 None。
    pub selected_index: Option<usize>,
}

impl SystemBudgetSearchOutcome {
    /// 仅返回已通过全部验收的被选候选。
    pub fn selected(&self) -> Option<&SystemBudgetCandidate> {
        self.selected_index.and_then(|i| self.candidates.get(i))
    }
}

/// 对四频带系统指标做内部保守质量门检查（不是 Dirac 合格判定）。
pub fn check_system_quality_gate(metrics: &[BandMetrics]) -> SystemQualityGate {
    let mut failures = Vec::new();
    if metrics.is_empty() {
        failures.push("系统级指标为空".to_string());
        return SystemQualityGate {
            passed: false,
            failures,
        };
    }
    for m in metrics {
        let finite = m.rms_complex_err_db.is_finite()
            && m.avg_mag_dev_mean_db.is_finite()
            && m.mag_mean_abs_dev_db.is_finite()
            && m.phase_rms_err_deg.is_finite();
        if !finite {
            failures.push(format!("{} 指标非有限", m.name));
            continue;
        }
        if m.rms_complex_err_db > SYSTEM_GATE_MAX_RMS_COMPLEX_DB {
            failures.push(format!(
                "{} 复误差RMS {:.2} dB > {:.1} dB",
                m.name, m.rms_complex_err_db, SYSTEM_GATE_MAX_RMS_COMPLEX_DB
            ));
        }
        if m.avg_mag_dev_mean_db > SYSTEM_GATE_MAX_MEAN_MAG_DB
            || m.mag_mean_abs_dev_db > SYSTEM_GATE_MAX_MEAN_MAG_DB
        {
            failures.push(format!(
                "{} 幅度偏差均值 {:.2}/平均绝对 {:.2} dB > {:.1} dB",
                m.name, m.avg_mag_dev_mean_db, m.mag_mean_abs_dev_db, SYSTEM_GATE_MAX_MEAN_MAG_DB
            ));
        }
    }
    SystemQualityGate {
        passed: failures.is_empty(),
        failures,
    }
}

/// 可配置预算下搜索并双验收共同 D_sys / HF 抽头候选。确定性遍历输入顺序；
/// 同 J 时保留先出现者。任何预算/候选非法值直接报错；无可行候选不报错，
/// 返回 `selected_index=None` 和逐候选诊断。
/// 总延迟 D_sys 是优化变量：保持目标幅度形状，只把目标时延对齐到该候选 D_sys。
fn candidate_target_with_delay(target: &TargetCurve, d: usize) -> TargetCurve {
    TargetCurve {
        gain_db: target.gain_db.clone(),
        delay_samples: d,
    }
}

/// 候选标准联合基线必须使用该候选 cfg 的 LF/HF 抽头数，而不是沿用原始配置或调用方默认值。
fn candidate_joint_options(base: &JointOptions, cfg: &DualRateConfig) -> JointOptions {
    let mut out = base.clone();
    out.lf_taps = cfg.lf_taps;
    out.hf_taps = cfg.hf_taps;
    out
}

pub fn search_system_budget(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    weights: &Weights,
    standard_joint_options: &JointOptions,
    hf_options: &SystemHfOptions,
    options: &SystemBudgetSearchOptions,
) -> Result<SystemBudgetSearchOutcome> {
    cfg.validate()?;
    plants.validate(cfg)?;
    weights.validate(cfg)?;
    if !options.total_delay_ms.is_finite() || options.total_delay_ms < 0.0 {
        bail!("total_delay_ms 必须为有限非负数");
    }
    if !options.other_stages_delay_ms.is_finite() || options.other_stages_delay_ms < 0.0 {
        bail!("other_stages_delay_ms 必须为有限非负数");
    }
    if options.other_stages_delay_ms > options.total_delay_ms {
        bail!("other_stages_delay_ms 超过 total_delay_ms，预算不可行");
    }
    if options.max_outer_rounds == 0 {
        bail!("max_outer_rounds 必须 > 0");
    }
    if options.candidate_system_delays_samples.is_empty() {
        bail!("至少需要一个候选共同系统延迟 D_sys");
    }
    if options.candidate_hf_taps.is_empty() {
        bail!("至少需要一个候选 HF FIR 抽头数");
    }
    if hf_options.pre_window_samples != options.pre_window_samples {
        bail!("hf_options 与 options 的 pre_window_samples 必须一致");
    }
    if standard_joint_options.hf_mode != HfMode::Fir {
        bail!("系统预算搜索需要标准联合基线使用 FIR 模式以比较同架构候选");
    }
    let available_fir_delay_ms = options.total_delay_ms - options.other_stages_delay_ms;
    let max_system_delay_samples = (available_fir_delay_ms * cfg.fs / 1000.0 + 1e-9)
        .floor()
        .max(0.0) as usize;
    let mut pairs = Vec::new();
    for &d in &options.candidate_system_delays_samples {
        if d == 0 {
            bail!("候选 system_delay_samples 必须 >= 1");
        }
        if d > max_system_delay_samples {
            bail!(
                "候选 D_sys={} samples 超过剩余数字预算 {} samples",
                d,
                max_system_delay_samples
            );
        }
        if d >= cfg.nfft {
            bail!("候选 D_sys={} 必须 < nfft={}", d, cfg.nfft);
        }
        for &taps in &options.candidate_hf_taps {
            if taps == 0 || taps > cfg.nfft {
                bail!("候选 HF taps={} 必须落在 1..={}", taps, cfg.nfft);
            }
            if d >= taps {
                bail!("候选 D_sys={} 必须 < HF taps={}", d, taps);
            }
            if !pairs.contains(&(d, taps)) {
                pairs.push((d, taps));
            }
        }
    }
    // 原始配置的标准联合基线：用于跨候选统一比较，不得把它替换为候选自身。
    let baseline_joint_options = candidate_joint_options(standard_joint_options, cfg);
    let standard_joint =
        run_joint_calibration(plants, cfg, xover, target, weights, &baseline_joint_options)?;
    let standard_obj = objective_from_total(plants, cfg, target, weights, &standard_joint.total);
    if !standard_obj.j_total.is_finite() {
        bail!("标准联合基线统一 J 非有限");
    }
    let standard_joint_metrics = evaluate_system(cfg, plants, &standard_joint.total, target);
    let mut candidates = Vec::with_capacity(pairs.len());
    for (d, taps) in pairs {
        let mut ccfg = cfg.clone();
        ccfg.target_delay = d;
        ccfg.hf_taps = taps;
        let candidate_joint_options = candidate_joint_options(standard_joint_options, &ccfg);
        let candidate_target = candidate_target_with_delay(target, d);
        let candidate_joint = run_joint_calibration(
            plants,
            &ccfg,
            xover,
            &candidate_target,
            weights,
            &candidate_joint_options,
        )?;
        let baseline_obj = objective_from_total(
            plants,
            &ccfg,
            &candidate_target,
            weights,
            &candidate_joint.total,
        );
        let baseline_metrics =
            evaluate_system(&ccfg, plants, &candidate_joint.total, &candidate_target);
        let baseline_quality_gate = check_system_quality_gate(&baseline_metrics);
        let refined = optimize_system_hf_lf_alternating(
            plants,
            &ccfg,
            xover,
            &candidate_target,
            weights,
            &candidate_joint.lf,
            &candidate_joint.hf,
            hf_options,
            &candidate_joint_options,
            options.max_outer_rounds,
        )?;
        let refined_metrics = evaluate_system(&ccfg, plants, &refined.total, &candidate_target);
        let quality_gate = check_system_quality_gate(&refined_metrics);
        let strictly_improved_candidate_baseline = refined.objective.j_total.is_finite()
            && baseline_obj.j_total.is_finite()
            && refined.objective.j_total < baseline_obj.j_total - 1e-12
            && refined.improved();
        let beats_standard_joint_baseline = refined.objective.j_total.is_finite()
            && baseline_obj.j_total.is_finite()
            && refined.objective.j_total < baseline_obj.j_total - 1e-12;
        let beats_original_config_baseline = refined.objective.j_total.is_finite()
            && refined.objective.j_total < standard_obj.j_total - 1e-12;
        let refined_accepted = strict_finite(&refined.objective)
            && strictly_improved_candidate_baseline
            && beats_standard_joint_baseline
            && quality_gate.passed;
        let baseline_accepted = strict_finite(&baseline_obj) && baseline_quality_gate.passed;
        let choice = select_candidate_choice(refined_accepted, baseline_accepted);
        let eligible = choice.is_some();
        candidates.push(SystemBudgetCandidate {
            config: ccfg,
            system_delay_samples: d,
            hf_taps: taps,
            candidate_baseline_objective: baseline_obj,
            baseline_solution: candidate_joint,
            refined,
            baseline_metrics,
            baseline_quality_gate,
            refined_metrics,
            strictly_improved_candidate_baseline,
            beats_standard_joint_baseline,
            beats_original_config_baseline,
            quality_gate,
            choice,
            eligible,
        });
    }
    let selected_index = candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| c.eligible)
        .fold(None::<(usize, f64)>, |best, (i, c)| {
            let Some(j) = c.chosen_objective().map(|o| o.j_total) else {
                return best;
            };
            match best {
                Some((_, bj)) if j >= bj => best,
                _ => Some((i, j)),
            }
        })
        .map(|(i, _)| i);
    Ok(SystemBudgetSearchOutcome {
        total_delay_ms: options.total_delay_ms,
        other_stages_delay_ms: options.other_stages_delay_ms,
        available_fir_delay_ms,
        max_system_delay_samples,
        standard_joint_objective_j_total: standard_obj.j_total,
        standard_joint_metrics,
        candidates,
        selected_index,
    })
}

/// 交替块严格改善且过门时优先采用它；否则基线自身过门时保留基线；两者都不满足拒绝。
fn select_candidate_choice(
    refined_accepted: bool,
    baseline_accepted: bool,
) -> Option<SystemBudgetCandidateChoice> {
    if refined_accepted {
        Some(SystemBudgetCandidateChoice::RefinedBlocks)
    } else if baseline_accepted {
        Some(SystemBudgetCandidateChoice::StandardJointBaseline)
    } else {
        None
    }
}

fn strict_finite(obj: &Objective) -> bool {
    obj.j_total.is_finite()
        && obj.j_target.is_finite()
        && obj.j_mag.is_finite()
        && obj.j_phase.is_finite()
        && obj.j_spatial.is_finite()
        && obj.mu.is_finite()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_reports_failures_and_not_dirac() {
        let mut m = BandMetrics::default();
        m.name = "HF".into();
        m.rms_complex_err_db = 3.0;
        m.avg_mag_dev_mean_db = 1.5;
        m.mag_mean_abs_dev_db = 0.2;
        m.phase_rms_err_deg = 10.0;
        let gate = check_system_quality_gate(&[m]);
        assert!(!gate.passed);
        assert_eq!(gate.failures.len(), 2, "{:?}", gate.failures);
        assert!(check_system_quality_gate(&[]).failures[0].contains("空"));
    }

    #[test]
    fn candidate_joint_options_follow_candidate_taps() {
        let cfg = DualRateConfig::default();
        let mut base = JointOptions::from_config(&cfg);
        base.joint_rounds = 7;
        let mut cand = cfg.clone();
        cand.lf_taps = 96;
        cand.hf_taps = 256;
        let got = candidate_joint_options(&base, &cand);
        assert_eq!(got.lf_taps, 96);
        assert_eq!(got.hf_taps, 256);
        assert_eq!(got.joint_rounds, 7);
        assert_eq!(base.hf_taps, cfg.hf_taps);
    }

    #[test]
    fn selection_prefers_accepted_refinement_then_gated_baseline() {
        assert_eq!(
            select_candidate_choice(true, true),
            Some(SystemBudgetCandidateChoice::RefinedBlocks)
        );
        assert_eq!(
            select_candidate_choice(false, true),
            Some(SystemBudgetCandidateChoice::StandardJointBaseline)
        );
        assert_eq!(
            select_candidate_choice(true, false),
            Some(SystemBudgetCandidateChoice::RefinedBlocks)
        );
        assert_eq!(select_candidate_choice(false, false), None);
    }

    #[test]
    fn candidate_target_keeps_shape_and_aligns_delay() {
        let cfg = DualRateConfig::default();
        let target = TargetCurve {
            gain_db: vec![1.25; cfg.bins()],
            delay_samples: 777,
        };
        let got = candidate_target_with_delay(&target, 960);
        assert_eq!(got.delay_samples, 960);
        assert_eq!(got.gain_db, target.gain_db);
    }
}
