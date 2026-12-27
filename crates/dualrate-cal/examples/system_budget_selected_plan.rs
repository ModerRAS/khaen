//! 单点合成夹具上的预算搜索 → 复核 → ABI v3 方案导出探针（非真机/非 Dirac 认证）。
use anyhow::{bail, Context, Result};
use khaen_core::plan::Plan;
use khaen_dualrate_cal::crossover::Crossover;
use khaen_dualrate_cal::export::{write_plan, PlanExportOptions};
use khaen_dualrate_cal::joint::JointOptions;
use khaen_dualrate_cal::model::{DualRateConfig, Weights};
use khaen_dualrate_cal::sim::{synthetic_plants, synthetic_target, SimSpec};
use khaen_dualrate_cal::system_budget::SystemHfOptions;
use khaen_dualrate_cal::system_budget_search::{
    build_selected_system_budget_plan, search_system_budget, SystemBudgetCandidateChoice,
    SystemBudgetSearchOptions,
};
use serde_json::json;
use std::path::PathBuf;

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}
fn env_usizes(name: &str, default: &str) -> Result<Vec<usize>> {
    std::env::var(name)
        .unwrap_or_else(|_| default.to_string())
        .split(',')
        .map(|x| Ok(x.trim().parse::<usize>()?))
        .collect()
}
fn env_f64(name: &str, default: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn main() -> Result<()> {
    let out_plan = PathBuf::from(std::env::var("OUT_PLAN").context("必须设置 OUT_PLAN")?);
    let out_report = std::env::var("OUT_REPORT").ok().map(PathBuf::from);
    let npos = env_usize("NPOS", 1);
    let cfg = DualRateConfig::default();
    let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
    let (plants, _) = synthetic_plants(
        &cfg,
        &SimSpec {
            n_positions: npos,
            ..SimSpec::default()
        },
    )?;
    let target = synthetic_target(&cfg);
    let weights = Weights::default_for(&cfg);
    let mut joint = JointOptions::from_config(&cfg);
    joint.joint_rounds = env_usize("JOINT_ROUNDS", 2);
    let hf = SystemHfOptions {
        max_iterations: env_usize("HF_ITERS", 300),
        pre_window_samples: env_usize("PRE", 96),
        log_abs_weight: 0.2,
        ..SystemHfOptions::default()
    };
    // 研究探针：预算与其他阶段延迟（仍是调用方输入）可配置，便于逐预算重跑并保留原报告字段。
    let mut opts =
        SystemBudgetSearchOptions::new(env_f64("TOTAL_MS", 60.0), env_f64("OTHER_MS", 20.0));
    opts.candidate_system_delays_samples = env_usizes("CAND_D", "960")?;
    opts.candidate_hf_taps = env_usizes("CAND_TAPS", "1024")?;
    opts.pre_window_samples = hf.pre_window_samples;
    opts.max_outer_rounds = env_usize("OUTER", 4);
    let search =
        search_system_budget(&plants, &cfg, &xover, &target, &weights, &joint, &hf, &opts)?;
    let Some(idx) = search.selected_index else {
        bail!("搜索无候选通过内部保守质量门，未写方案；selected_index=None");
    };
    let export = PlanExportOptions::default();
    let selected = build_selected_system_budget_plan(&search, &plants, &xover, &target, &export)?;
    let plan_bytes = write_plan(&out_plan, &selected.plan)?;
    let written =
        std::fs::read(&out_plan).with_context(|| format!("读回 {}", out_plan.display()))?;
    let decoded =
        Plan::decode(&written).map_err(|e| anyhow::anyhow!("解码写出的 ABI v3 方案失败：{e}"))?;
    let reencoded = decoded
        .encode_checked()
        .map_err(|e| anyhow::anyhow!("重新编码 ABI v3 方案失败：{e}"))?;
    if reencoded != written {
        bail!("ABI v3 方案写回/解码/重编码不是逐字节一致");
    }
    let choice = match selected.choice {
        SystemBudgetCandidateChoice::StandardJointBaseline => "standard_joint_baseline",
        SystemBudgetCandidateChoice::RefinedBlocks => "refined_blocks",
    };
    let report = json!({
        "schema": "khaen-system-budget-selected-plan/v1",
        "n_positions": npos,
        "selected_index": idx,
        "choice": choice,
        "target_delay_samples": selected.config.target_delay,
        "hf_taps": selected.config.hf_taps,
        "delay_budget": {
            "total_ms": search.delay_budget.total_delay_ms,
            "other_stages_ms_excluding_resampler_side": search.delay_budget.other_stages_delay_ms,
            "total_budget_samples": search.delay_budget.total_budget_samples,
            "other_stages_samples": search.delay_budget.other_stages_samples,
            "resampler_side_delay_samples": search.delay_budget.resampler_side_delay_samples,
            "available_fir_delay_ms": search.delay_budget.available_fir_delay_ms,
            "max_system_delay_samples": search.delay_budget.max_system_delay_samples,
        },
        "plan_path": out_plan,
        "plan_bytes": plan_bytes,
        "plan_stage_count": selected.plan.stage_count(),
        "decoded_stage_count": decoded.stage_count(),
        "decoded_roundtrip_bytes_equal": true,
        "post_fir_absent": selected.plan.post_fir.is_none(),
        "metrics": selected.metrics,
        "quality_gate": "passed_and_recomputed_from_chosen_filters_frequency_domain_only",
        "quality_gate_is_internal_not_dirac": true,
        "electrical_digital_latency_gate": "NOT_RUN_IN_DUALRATE_EXPORT; verify exported plan with khaen_host PlanGraph",
        "acoustic_reference_time_domain_gate": "NOT_RUN; plant convolution includes real propagation and is not digital latency evidence",
        "limitations": [
            "single-position synthetic fixture only; not real-room/multipoint validation",
            "internal conservative frequency-domain gate is not Dirac qualification or digital latency proof",
            "electrical latency and acoustic pre-response are separate checks; dualrate export does not certify either",
            "resampler side delay is counted automatically from config; other-stage delays remain caller input, so full-chain accounting is not automatic",
            "scalar diagonal HF only; research matrix/oracle modules are not exported here",
            "not wired to daemon/device deployment and not played"
        ]
    });
    let pretty = serde_json::to_string_pretty(&report)?;
    if let Some(path) = out_report {
        std::fs::write(&path, &pretty).with_context(|| format!("写 {}", path.display()))?;
    }
    println!("{pretty}");
    Ok(())
}
