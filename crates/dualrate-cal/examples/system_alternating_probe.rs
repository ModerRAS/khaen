//! 合成多位置系统上的 LF/HF 系统块交替探针：与同 D 标准联合校准比较统一 J。
//!
//! 仅为离线合成数值证据；不是 Dirac 合格、全链路预算或真机结论。

use anyhow::Result;
use khaen_dualrate_cal::crossover::Crossover;
use khaen_dualrate_cal::joint::{run_joint_calibration, JointOptions};
use khaen_dualrate_cal::metrics::{evaluate_system, BandMetrics};
use khaen_dualrate_cal::model::{DualRateConfig, Weights};
use khaen_dualrate_cal::sim::{synthetic_plants, synthetic_target, SimSpec};
use khaen_dualrate_cal::system_budget::{optimize_system_hf_lf_alternating, SystemHfOptions};
use serde_json::{json, Value};

fn hf_metrics(metrics: &[BandMetrics]) -> Option<Value> {
    metrics
        .iter()
        .find(|m| m.name == "HF 250-16k")
        .map(|m| serde_json::to_value(m).unwrap_or(Value::Null))
}

fn main() -> Result<()> {
    let cfg = DualRateConfig {
        nfft: 2048,
        lf_taps: 96,
        hf_taps: 640,
        target_delay: 384,
        ..DualRateConfig::default()
    };
    cfg.validate()?;
    let spec = SimSpec {
        n_speakers: 2,
        n_hf_speakers: 2,
        n_positions: 3,
        seed: 20261226,
    };
    let (plants, _truth) = synthetic_plants(&cfg, &spec)?;
    let target = synthetic_target(&cfg);
    let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
    let weights = Weights::default_for(&cfg);
    let joint_opts = JointOptions::from_config(&cfg);
    let joint = run_joint_calibration(&plants, &cfg, &xover, &target, &weights, &joint_opts)?;
    let baseline = joint.final_stage().objective.clone();
    let baseline_metrics = evaluate_system(&cfg, &plants, &joint.total, &target);
    let hf_opts = SystemHfOptions {
        max_iterations: 800,
        tolerance: 1e-10,
        regularization: 1e-10,
        gain_penalty: 20.0,
        pre_window_samples: 96,
    };
    let out = optimize_system_hf_lf_alternating(
        &plants,
        &cfg,
        &xover,
        &target,
        &weights,
        &joint.lf,
        &joint.hf,
        &hf_opts,
        &joint_opts,
        3,
    )?;
    let after_metrics = evaluate_system(&cfg, &plants, &out.total, &target);
    let report = json!({
        "schema": "khaen-system-alternating-probe/v1",
        "synthetic": {"nfft": cfg.nfft, "lf_taps": cfg.lf_taps, "hf_taps": cfg.hf_taps, "target_delay": cfg.target_delay, "positions": spec.n_positions, "seed": spec.seed},
        "standard_joint_j_total": baseline.j_total,
        "alternating_j_total": out.objective.j_total,
        "improved_vs_standard_joint": out.improved(),
        "rounds": out.rounds,
        "hf_updates": out.hf_updates,
        "lf_updates": out.lf_updates,
        "objective_history": out.objective_history,
        "baseline_hf_metrics": hf_metrics(&baseline_metrics),
        "alternating_hf_metrics": hf_metrics(&after_metrics),
        "note": "合成模型内部指标；未过系统质量门/非Dirac合格/未接生产"
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}
