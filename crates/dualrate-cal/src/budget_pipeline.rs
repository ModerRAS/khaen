//! 可复用的总数字延迟预算混合相位校准管线。
//!
//! 本模块把已通过验证的组件串成一次库调用，并在 LF 与预算 HF 之间做外层交替：初始预算 HF
//! 给出共同 D_sys 种子；每一轮在相同 target_delay 上运行 LF/联合校准，用该轮 LF 解推导 HF
//! 稳健残差目标 `T_full − C_LP·H·W_LF`，再按总预算重设计 HF FR/选 D_sys。只有重选出的 D_sys
//! 与当前 LF 使用的 D_sys 一致才返回；否则在新 D 上重跑，发生振荡或超过轮数上限 fail-closed。
//! 成功后用最终预算 HF FIR 替换并重算全系统指标。
//!
//! 边界：这是固定架构与候选集上的坐标式交替求解，不是跨阶段全局最优证明；其他数字阶段延迟
//! 由调用方显式给出，本管线不做 Dirac 合格判定。预算不满足内部预响应门或必需 lane 不可行时
//! 直接失败，不返回半成品。支援退出候选虽在低层可搜索，本管线在压力重新分配和真实过载约束
//! 实现前拒绝已退出的结果，避免把缺 lane 的响应当成完整系统。

use anyhow::{bail, Context, Result};

use crate::budget_report::hf_budget_report;
use crate::crossover::Crossover;
use crate::hf_mixed_phase::{
    design_hf_mixed_phase, robust_hf_target_points, HfMixedPhaseOptions, HfMixedPhaseResult,
};
use crate::joint::{
    objective_from_total, run_joint_calibration, JointOptions, JointResult, StageReport,
};
use crate::metrics::{evaluate_system, BandMetrics};
use crate::model::{
    eval_hf_filters, total_response, DualRateConfig, HfMode, PlantSet, TargetCurve, Weights,
};

/// 一次预算驱动校准的结果。
#[derive(Clone, Debug)]
pub struct BudgetCalibrationOutcome {
    /// 已把 target_delay 对齐到 HF 预算所选 D_sys 的配置；导出 ABI v3 方案时必须使用这份配置。
    pub config: DualRateConfig,
    /// 联合结果；其中 hf 与 total 已被预算混合相位设计结果替换并重算。
    pub joint: JointResult,
    /// 包含逐 lane 预算设计与复核数据的完整 HF 结果。
    pub hf: HfMixedPhaseResult,
    /// `khaen-hf-budget-report/v1` 结构化诊断（含预算、候选、内部质量门、群延迟等）。
    pub budget_report: serde_json::Value,
    /// 替换 HF 后重新评估的 LF/Xover/HF/Full 四频带指标（模型预测）。
    pub system_metrics: Vec<BandMetrics>,
    /// HF 目标与 LF 解的交替明细；用于区分“联合耦合已收敛”与“仅替换后重评估”。
    pub coupling: BudgetCouplingSummary,
}

/// LF/HF 交替预算校准的收敛记录。
#[derive(Clone, Debug)]
pub struct BudgetCouplingSummary {
    /// 最多允许的 LF 联合 + 预算 HF 重设计轮次。
    pub max_outer_rounds: usize,
    /// 实际执行的联合轮次。
    pub outer_rounds: usize,
    /// 预算 HF 重设计选出的 D_sys 是否与当前 LF 联合使用的 D_sys 一致。
    pub converged: bool,
    /// 初始 D（仅按调用方给定目标设计）及每一轮由 LF 耦合目标重选出的 D_sys。
    pub delay_history_samples: Vec<usize>,
    /// true=HF 幅度目标由最终 LF 解逐轮重推；false=调用方显式给出 lane_targets，保持原目标。
    pub hf_targets_from_lf: bool,
    /// 收敛定义的边界说明（非全局最优证明）。
    pub note: String,
}

/// 交替预算校准的最大外层次数；达到仍不收敛即失败，不返回未对齐的 LF/HF。
pub const MAX_BUDGET_COUPLING_ROUNDS: usize = 3;

fn require_feasible_selected_d(
    designed: &HfMixedPhaseResult,
    cfg: &DualRateConfig,
    context: &str,
) -> Result<usize> {
    let solution = designed
        .budget
        .as_ref()
        .with_context(|| format!("{context}：返回成功但缺少预算明细"))?;
    if !solution.feasible {
        bail!(
            "{context}：预算下没有完整可行解，D_sys={} samples，worst lane score {:.6}，候选 {} 个",
            solution.selected.system_target_delay_samples,
            solution.selected.worst_lane_score,
            solution.candidates.len()
        );
    }
    let d_sys = solution.selected.system_target_delay_samples as usize;
    if d_sys == 0 || d_sys >= cfg.nfft {
        bail!(
            "{context}：所选共同系统目标延迟 D_sys={d_sys} samples 必须在 1..nfft({}) 内",
            cfg.nfft
        );
    }
    Ok(d_sys)
}

/// 在给定总数字延迟预算下校准整套分频支路 FIR 系统。
///
/// * `hf.budget` 必须为 `Some`，且 `hf.target_delay_samples` 必须为 `None`（共同 D 由预算搜索决定）。
/// * `joint.hf_mode` 必须为 `HfMode::Fir`，因为最终 HF 解会被预算 FIR 替换。
/// * `budget.other_stages_delay_ms` 仍为调用方给出的实际数字阶段延迟（重采样/保护/缓冲等），不默认 0。
/// * 预算搜索无可行解或产生支援退出时 fail-closed；成功返回的指标是预测，不是实测 Dirac 结论。
pub fn calibrate_with_hf_delay_budget(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    weights: &Weights,
    joint_options: &JointOptions,
    hf_options: &HfMixedPhaseOptions,
) -> Result<BudgetCalibrationOutcome> {
    cfg.validate().context("校验双采样率配置")?;
    plants.validate(cfg).context("校验测量 plant 与配置")?;
    weights.validate(cfg).context("校验位置权重")?;
    let budget = hf_options
        .budget
        .as_ref()
        .context("预算校准管线要求 hf.budget=Some；固定档 HF 不是本管线入口")?;
    if hf_options.target_delay_samples.is_some() {
        bail!("预算校准管线不能同时指定 hf.target_delay_samples，共同 D_sys 必须由预算搜索决定");
    }
    if joint_options.hf_mode != HfMode::Fir {
        bail!(
            "预算校准管线要求 joint.hf_mode=Fir；否则替换为 HF 支路 FIR 后会与联合阶段口径不一致"
        );
    }
    if !budget.withdrawable_support_lanes.is_empty() {
        bail!("预算管线暂不接受 withdrawable_support_lanes：支援退出后的压力分配与过载约束尚未接线，拒绝把缺 lane 的结果当成完整系统");
    }
    if target.gain_db.len() != cfg.bins() {
        bail!(
            "目标曲线长度 {} != bins {}",
            target.gain_db.len(),
            cfg.bins()
        );
    }

    // 初始 D 只用于确定第一轮 LF 联合的目标延迟。默认由调用方的目标搜索给出；
    // 随后每一轮都用当前联合 LF 解重推 HF 稳健目标，再按预算重新选 D。只有重选出的 D
    // 与当前 LF 实际使用的 D 一致才返回，否则继续外层迭代；周期振荡/超轮数 fail-closed。
    let targets_from_lf = hf_options.lane_targets.is_empty();
    let initial = design_hf_mixed_phase(plants, cfg, xover, hf_options)
        .context("预算 HF 初始目标设计失败；不会绕过内部预响应或相位质量门")?;
    let mut requested_d = require_feasible_selected_d(&initial, cfg, "预算 HF 初始目标设计")?;
    let mut history = vec![requested_d];
    let mut seen = vec![requested_d];
    let mut outer_rounds = 0usize;
    let mut converged = false;
    let mut final_joint: Option<JointResult> = None;
    let mut final_hf: Option<HfMixedPhaseResult> = None;
    let mut final_adjusted: Option<DualRateConfig> = None;

    for round in 1..=MAX_BUDGET_COUPLING_ROUNDS {
        outer_rounds = round;
        let mut adjusted = cfg.clone();
        adjusted.target_delay = requested_d;
        plants
            .validate(&adjusted)
            .with_context(|| format!("校验第 {round} 轮对齐 D_sys={requested_d} 后的配置"))?;
        let joint = run_joint_calibration(plants, &adjusted, xover, target, weights, joint_options)
            .with_context(|| format!("第 {round} 轮四阶段联合校准失败（D_sys={requested_d}）"))?;
        let mut stage_opts = hf_options.clone();
        if targets_from_lf {
            // 目标必须补 T_full − C_LP·H·W_LF 的残差，而不是裸 T_full。参考位/上限与联合
            // HF 同口径；因此这一阶段确实消费当前 LF 解，而不是独立支路目标。
            let band = stage_opts
                .budget
                .as_ref()
                .and_then(|b| b.band_hz)
                .unwrap_or(stage_opts.spec.band_hz);
            let position = crate::metrics::reference_position(plants);
            let (lane_targets, lane_scales) = robust_hf_target_points(
                plants,
                &adjusted,
                xover,
                &joint.lf,
                target,
                position,
                weights.hf_max_gain_db,
                band,
            )
            .with_context(|| format!("第 {round} 轮由 LF 解推导稳健 HF 目标失败"))?;
            stage_opts.position = position;
            stage_opts.lane_targets = lane_targets;
            stage_opts.lane_scales = lane_scales;
        }
        let designed = design_hf_mixed_phase(plants, &adjusted, xover, &stage_opts)
            .with_context(|| {
                format!(
                    "第 {round} 轮预算 HF 混合相位设计失败（当前 LF D_sys={requested_d}）；不会绕过内部预响应或相位质量门"
                )
            })?;
        let chosen_d = require_feasible_selected_d(
            &designed,
            &adjusted,
            &format!("第 {round} 轮预算 HF 设计"),
        )?;
        history.push(chosen_d);
        if chosen_d == requested_d {
            converged = true;
            final_joint = Some(joint);
            final_hf = Some(designed);
            final_adjusted = Some(adjusted);
            break;
        }
        if seen.contains(&chosen_d) {
            bail!(
                "预算 HF 与 LF 残差目标交替出现延迟振荡：历史 {:?}；拒绝返回 LF 与 HF 使用不同 D_sys 的结果",
                history
            );
        }
        seen.push(chosen_d);
        requested_d = chosen_d;
    }
    if !converged {
        bail!(
            "预算 HF/LF 交替在 {MAX_BUDGET_COUPLING_ROUNDS} 轮内未收敛，D 历史 {:?}；拒绝返回半成品或把最后一次替换称为联合最优",
            history
        );
    }
    let mut adjusted = final_adjusted.context("内部错误：收敛后缺少对齐配置")?;
    let designed = final_hf.context("内部错误：收敛后缺少预算 HF 结果")?;
    let mut joint = final_joint.context("内部错误：收敛后缺少联合结果")?;
    // budget_report 是最终 HF 的纯投影；重新绑定 D 字段由设计结果本身携带。
    adjusted.target_delay = designed
        .budget
        .as_ref()
        .context("HF 预算设计返回成功但缺少预算明细")?
        .selected
        .system_target_delay_samples as usize;
    joint.hf = designed.solution.clone();
    joint.total = total_response(plants, &joint.lf, &joint.hf, xover, &adjusted)
        .context("用预算 HF FIR 重算全系统响应失败")?;
    let system_metrics = evaluate_system(&adjusted, plants, &joint.total, target);
    // 联合阶段最后一条记录仍是该轮替换前普通 HF 解的指标；替换后追加明确阶段，
    // 保证 joint.final_metrics() 与 outcome.system_metrics 一致，同时不伪装成全局最优。
    let hf_eval = eval_hf_filters(&joint.hf, &adjusted).context("评估预算 HF 支路增益")?;
    let hf_max_gain_db = hf_eval
        .iter()
        .flat_map(|lane| lane.iter())
        .map(|h| 20.0 * h.norm_sqr().sqrt().max(f64::MIN_POSITIVE).log10())
        .fold(f64::NEG_INFINITY, f64::max);
    if !hf_max_gain_db.is_finite() {
        bail!("预算 HF 支路最大增益不是有限值，拒绝生成不完整的结果阶段");
    }
    let objective = objective_from_total(plants, &adjusted, target, weights, &joint.total);
    let lf_max_gain_db = joint.final_stage().lf_max_gain_db;
    joint.stages.push(StageReport {
        name: "5 预算 HF 支路 FIR 替换后系统重评估".to_string(),
        metrics: system_metrics.clone(),
        objective,
        lf_max_gain_db,
        hf_max_gain_db,
        elapsed_ms: 0.0,
        notes: format!(
            "预算混合相位 HF 与 LF 交替 {} 轮后共同 D_sys={} 对齐；上游轮次的 HF 目标由对应 LF 解重推。最终一轮 LF 使用对齐配置重新求解后替换为预算 HF FIR并重算四频带指标。这是固定架构/候选集上的坐标式交替结果，不是跨阶段全局最优证明，也不是 Dirac 合格结论。",
            outer_rounds, adjusted.target_delay
        ),
    });
    let report = hf_budget_report(&designed)
        .context("生成 HF 预算结构化诊断失败")?
        .context("预算模式缺少结构化诊断")?;
    let coupling = BudgetCouplingSummary {
        max_outer_rounds: MAX_BUDGET_COUPLING_ROUNDS,
        outer_rounds,
        converged,
        delay_history_samples: history,
        hf_targets_from_lf: targets_from_lf,
        note: "D 收敛指预算 HF 重选出的共同目标延迟与当前 LF 联合采用的 target_delay 一致；每轮 HF 幅度目标由当前联合 LF 解计算。未证明全局最优，未覆盖 MIMO/重采样/保护等跨阶段延迟分配，也不是 Dirac 验收。".to_string(),
    };

    Ok(BudgetCalibrationOutcome {
        config: adjusted,
        joint,
        hf: designed,
        budget_report: report,
        system_metrics,
        coupling,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budget_report::HF_BUDGET_REPORT_SCHEMA;
    use crate::export::{build_plan, PlanExportOptions};
    use crate::hf_mixed_phase::{HfMixedPhaseBudgetMode, HfMixedPhaseProfile};
    use crate::sim::{synthetic_plants, synthetic_target, SimSpec};

    fn budget_fixture() -> (DualRateConfig, Crossover, PlantSet, TargetCurve, Weights) {
        let cfg = DualRateConfig::default();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let (plants, _) = synthetic_plants(&cfg, &SimSpec::default()).expect("synthetic plant");
        let target = synthetic_target(&cfg);
        let weights = Weights::default_for(&cfg);
        (cfg, xover, plants, target, weights)
    }

    fn budget_options() -> HfMixedPhaseOptions {
        let mut mode = HfMixedPhaseBudgetMode::new(60.0, Some(20.0));
        mode.delay_fractions = vec![0.5];
        mode.taps_candidates = vec![1024, 4096];
        let mut hf = HfMixedPhaseOptions {
            spec: HfMixedPhaseProfile::High.spec(),
            target_delay_samples: None,
            budget: Some(mode),
            ..HfMixedPhaseOptions::default()
        };
        // 保留默认目标/相位预算候选，只缩小 D 与 taps 搜索以便单元测试可重复。
        hf.spec.band_hz = [500.0, 20_000.0];
        hf
    }

    #[test]
    fn budget_pipeline_aligns_joint_and_replaces_hf_with_exportable_branch_firs() {
        let (cfg, xover, plants, target, weights) = budget_fixture();
        let mut joint = JointOptions::from_config(&cfg);
        joint.joint_rounds = 1;
        let hf = budget_options();
        let out =
            calibrate_with_hf_delay_budget(&plants, &cfg, &xover, &target, &weights, &joint, &hf)
                .expect("budget pipeline");
        let selected = out.hf.budget.as_ref().expect("budget").selected.clone();
        assert!(selected.feasible);
        assert_eq!(
            out.config.target_delay,
            selected.system_target_delay_samples as usize
        );
        assert_ne!(out.config.target_delay, cfg.target_delay);
        assert_eq!(selected.system_target_delay_samples, 960);
        // 本次默认入口没有显式 lane_targets：必须实际走 LF 残差目标路径并锁定同一 D。
        assert!(out.coupling.hf_targets_from_lf);
        assert!(out.coupling.converged);
        assert_eq!(out.coupling.outer_rounds, 1);
        assert_eq!(out.coupling.delay_history_samples, vec![960, 960]);
        assert_eq!(out.coupling.max_outer_rounds, MAX_BUDGET_COUPLING_ROUNDS);
        assert_eq!(
            out.budget_report["schema"],
            serde_json::json!(HF_BUDGET_REPORT_SCHEMA)
        );
        assert_eq!(out.budget_report["feasible"], serde_json::json!(true));
        assert_eq!(out.system_metrics.len(), 4);
        assert_eq!(out.joint.final_metrics().len(), out.system_metrics.len());
        for (final_band, reported_band) in out
            .joint
            .final_metrics()
            .iter()
            .zip(out.system_metrics.iter())
        {
            assert_eq!(final_band.name, reported_band.name);
            assert_eq!(
                final_band.rms_complex_err_db,
                reported_band.rms_complex_err_db
            );
        }
        assert!(out
            .joint
            .final_stage()
            .name
            .contains("预算 HF 支路 FIR 替换后"));
        assert!(out.joint.final_stage().hf_max_gain_db.is_finite());
        assert!(out
            .joint
            .stages
            .iter()
            .any(|s| s.name.starts_with("4 联合优化")));
        assert!(out
            .system_metrics
            .iter()
            .all(|m| m.rms_complex_err_db.is_finite()));
        // 最终 HF 已替换成预算 FIR，且总响应随之重算（不是联合阶段旧 HF 的缓存）。
        assert_eq!(out.joint.hf.fir.len(), plants.n_hf_speakers);
        for (lane, fir) in out.joint.hf.fir.iter().enumerate() {
            let budget_lane = out
                .hf
                .lanes
                .iter()
                .find(|l| l.speaker == lane)
                .expect("budget lane");
            assert!(selected.lanes[lane].feasible);
            assert!(budget_lane.design.accepted);
            assert!(budget_lane.design.passed);
            assert_eq!(fir.len(), budget_lane.design.coeffs.len());
        }
        // 使用对齐后的配置可导出生产分频支路 FIR 的 ABI v3 方案（不是 post_fir）。
        let plan_opts = PlanExportOptions::default();
        let plan = build_plan(
            &out.config,
            &xover,
            &out.joint.lf,
            &out.joint.hf,
            &plan_opts,
        )
        .expect("export ABI v3 branch FIR plan");
        assert!(
            plan.post_fir.is_none(),
            "生产导出必须是 ABI v3 分频支路 FIR，而非 post_fir"
        );
        assert!(plan.crossover.is_some());
        assert!(plan.matrix.is_some());
    }

    #[test]
    fn budget_pipeline_rejects_missing_budget_fixed_target_and_non_fir_joint() {
        let (cfg, xover, plants, target, weights) = budget_fixture();
        let joint = JointOptions::from_config(&cfg);
        let mut hf = budget_options();
        hf.budget = None;
        let err =
            calibrate_with_hf_delay_budget(&plants, &cfg, &xover, &target, &weights, &joint, &hf)
                .unwrap_err();
        assert!(format!("{err:#}").contains("hf.budget=Some"), "{err:#}");

        let mut hf = budget_options();
        hf.target_delay_samples = Some(1024);
        let err =
            calibrate_with_hf_delay_budget(&plants, &cfg, &xover, &target, &weights, &joint, &hf)
                .unwrap_err();
        assert!(
            format!("{err:#}").contains("target_delay_samples"),
            "{err:#}"
        );

        let mut peq = joint.clone();
        peq.hf_mode = HfMode::Peq;
        let hf = budget_options();
        let err =
            calibrate_with_hf_delay_budget(&plants, &cfg, &xover, &target, &weights, &peq, &hf)
                .unwrap_err();
        assert!(format!("{err:#}").contains("joint.hf_mode=Fir"), "{err:#}");

        let mut withdrawal = budget_options();
        withdrawal
            .budget
            .as_mut()
            .expect("budget mode")
            .withdrawable_support_lanes = vec![0];
        let err = calibrate_with_hf_delay_budget(
            &plants,
            &cfg,
            &xover,
            &target,
            &weights,
            &joint,
            &withdrawal,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("withdrawable_support_lanes"),
            "{err:#}"
        );
    }
}
