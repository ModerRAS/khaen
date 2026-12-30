//! 小型合成多位置系统上比较“标准联合校准”与系统级 HF 复数块优化的负/正探针。
//!
//! 只用于离线算法证据：内部统一 J 和模型指标改善不等于 Dirac 合格或产品可用。

use anyhow::Result;
use khaen_dualrate_cal::crossover::Crossover;
use khaen_dualrate_cal::joint::{run_joint_calibration, JointOptions};
use khaen_dualrate_cal::metrics::evaluate_system;
use khaen_dualrate_cal::model::{DualRateConfig, Weights};
use khaen_dualrate_cal::sim::{synthetic_plants, synthetic_target, SimSpec};
use khaen_dualrate_cal::system_budget::{optimize_hf_system_response, SystemHfOptions};
use serde_json::json;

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
    let joint = run_joint_calibration(
        &plants,
        &cfg,
        &xover,
        &target,
        &weights,
        &JointOptions::from_config(&cfg),
    )?;
    let base = joint.final_stage().objective.clone();
    let base_peaks: Vec<usize> = joint
        .hf
        .fir
        .iter()
        .map(|f| {
            f.iter()
                .enumerate()
                .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
                .unwrap()
                .0
        })
        .collect();
    let base_metrics = evaluate_system(&cfg, &plants, &joint.total, &target);
    let opts = SystemHfOptions {
        max_iterations: 400,
        tolerance: 1e-10,
        regularization: 1e-10,
        gain_penalty: 20.0,
        pre_window_samples: 96,
        log_mag_weight: 0.0,
        mag_dispersion_weight: 0.0,
        log_abs_weight: 0.0,
        phase_rms_weight: 0.0,
        pre_response_weight: 0.0,
        pre_response_quartic_weight: 0.0,
        pre_response_quadratic_seat_weights: Vec::new(),
        pre_response_ratio_weight: 0.0,
        pre_response_ratio_target_db: Vec::new(),
        pre_response_ratio_seat_weights: Vec::new(),
        pre_response_ratio_target_shift_db: Vec::new(),
    };
    let out = optimize_hf_system_response(
        &plants, &cfg, &xover, &target, &weights, &joint.lf, &joint.hf, &opts,
    )?;
    let metrics = evaluate_system(&cfg, &plants, &out.total, &target);
    let hf = |m: &[khaen_dualrate_cal::metrics::BandMetrics]| {
        m.iter().find(|x| x.name.starts_with("HF")).cloned()
    };
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "schema": "khaen-system-hf-budget-probe/v1",
            "config": {"nfft": cfg.nfft, "hf_taps": cfg.hf_taps, "target_delay": cfg.target_delay},
            "baseline_j_total": base.j_total,
            "feasible_baseline_j_total": out.feasible_before.j_total,
            "baseline_peak_indices": base_peaks,
            "after_j_total": out.objective.j_total,
            "improved": out.improved,
            "candidate_anchored": out.candidate_anchored,
        "candidate_j_total": out.candidate_objective.as_ref().map(|o| o.j_total),
        "lane_converged": out.lane_converged,
            "candidate_peak_indices": out.candidate_peak_indices,
        "lane_anchors": out.lane_anchors,
            "lane_iterations": out.lane_iterations,
            "baseline_hf": hf(&base_metrics),
            "after_hf": hf(&metrics),
            "after_metrics": metrics,
            "note": "合成模型内部结果；不是 Dirac 认证或真机实测"
        }))?
    );
    Ok(())
}
