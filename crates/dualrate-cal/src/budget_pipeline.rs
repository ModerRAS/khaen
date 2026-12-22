//! 可复用的总数字延迟预算混合相位校准管线。
//!
//! 本模块把已通过验证的组件串成一次库调用：先由 HF 混合相位设计核按总预算选出共同系统目标
//! 延迟 D_sys，再把联合标定的 target_delay 对齐到同一个 D_sys；完成 LF MIMO/HF/联合轮次后，
//! 用预算设计的各 HF 支路 FIR 替换 HF 解并重算全系统响应与标准频带指标。
//!
//! 边界：这里的联合阶段仍使用既有四阶段联合优化器，其他数字阶段延迟由调用方显式给出；本函数
//! 不把它宣称为跨阶段全局最优，也不做 Dirac 合格判定。预算不满足内部预响应门或必需 lane
//! 不可行时直接失败，不返回半成品。支援退出候选虽在低层可搜索，本管线在压力重新分配和真实
//! 过载约束实现前拒绝已退出的结果，避免把缺 lane 的响应当成完整系统。

use anyhow::{bail, Context, Result};

use crate::budget_report::hf_budget_report;
use crate::crossover::Crossover;
use crate::hf_mixed_phase::{design_hf_mixed_phase, HfMixedPhaseOptions, HfMixedPhaseResult};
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

    let designed = design_hf_mixed_phase(plants, cfg, xover, hf_options)
        .context("预算 HF 混合相位设计失败；不会绕过内部预响应或相位质量门")?;
    let solution = designed
        .budget
        .as_ref()
        .context("HF 预算设计返回成功但缺少预算明细")?;
    if !solution.feasible {
        bail!(
            "预算下没有完整可行解：D_sys={} samples，worst lane score {:.6}，候选 {} 个",
            solution.selected.system_target_delay_samples,
            solution.selected.worst_lane_score,
            solution.candidates.len()
        );
    }
    let d_sys = solution.selected.system_target_delay_samples as usize;
    if d_sys == 0 || d_sys >= cfg.nfft {
        bail!(
            "所选共同系统目标延迟 D_sys={d_sys} samples 必须在 1..nfft({}) 内",
            cfg.nfft
        );
    }
    let mut adjusted = cfg.clone();
    adjusted.target_delay = d_sys;
    plants
        .validate(&adjusted)
        .context("校验对齐 D_sys 后的配置")?;

    let mut joint = run_joint_calibration(plants, &adjusted, xover, target, weights, joint_options)
        .context("四阶段联合校准失败")?;
    joint.hf = designed.solution.clone();
    joint.total = total_response(plants, &joint.lf, &joint.hf, xover, &adjusted)
        .context("用预算 HF FIR 重算全系统响应失败")?;
    let system_metrics = evaluate_system(&adjusted, plants, &joint.total, target);
    // 联合阶段的最后一条记录属于替换前的普通 HF 解，不能把它当成预算 FIR 的最终指标。
    // 追加一条明确的“替换后重评估”阶段，保证 joint.final_metrics() 与 outcome.system_metrics 一致；
    // 历史阶段仍原样保留，且此阶段不会伪装成已针对新 HF 重新优化过 LF。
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
        notes: "把联合阶段最终 HF 替换为预算共同 D 的混合相位支路 FIR 后重算总响应与四频带指标。LF/前级沿用阶段4结果，未针对替换后的 HF 再次联合优化；本阶段是预算结果的系统重评估，不是跨阶段全局最优或 Dirac 合格结论。".to_string(),
    });
    let report = hf_budget_report(&designed)
        .context("生成 HF 预算结构化诊断失败")?
        .context("预算模式缺少结构化诊断")?;

    Ok(BudgetCalibrationOutcome {
        config: adjusted,
        joint,
        hf: designed,
        budget_report: report,
        system_metrics,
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
