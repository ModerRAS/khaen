//! 跨扬声器 HF 矩阵的频域可达性探针（不是可执行 FIR 方案）。
use anyhow::Result;
use khaen_dualrate_cal::crossover::Crossover;
use khaen_dualrate_cal::hf_matrix_oracle::cross_speaker_hf_frequency_oracle;
use khaen_dualrate_cal::joint::{objective_from_total, run_joint_calibration, JointOptions};
use khaen_dualrate_cal::metrics::evaluate_system;
use khaen_dualrate_cal::model::{DualRateConfig, Weights};
use khaen_dualrate_cal::sim::{synthetic_plants, synthetic_target, SimSpec};
use khaen_dualrate_cal::system_budget_search::check_system_quality_gate;

fn main() -> Result<()> {
    let cfg = DualRateConfig::default();
    let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
    let spec = SimSpec::default();
    let (plants, _) = synthetic_plants(&cfg, &spec)?;
    let target = synthetic_target(&cfg);
    let weights = Weights::default_for(&cfg);
    let joint_opts = JointOptions::from_config(&cfg);
    let base = run_joint_calibration(&plants, &cfg, &xover, &target, &weights, &joint_opts)?;
    let base_metrics = evaluate_system(&cfg, &plants, &base.total, &target);
    let base_obj = objective_from_total(&plants, &cfg, &target, &weights, &base.total);
    let oracle = cross_speaker_hf_frequency_oracle(
        &plants, &cfg, &xover, &target, &weights, &base.lf, 1e-9,
    )?;
    let metrics = evaluate_system(&cfg, &plants, &oracle.total, &target);
    let obj = objective_from_total(&plants, &cfg, &target, &weights, &oracle.total);
    let band = |m: &khaen_dualrate_cal::metrics::BandMetrics| {
        serde_json::json!({
            "name": m.name,
            "rms_complex_err_db": m.rms_complex_err_db,
            "avg_mag_dev_mean_db": m.avg_mag_dev_mean_db,
            "mag_mean_abs_dev_db": m.mag_mean_abs_dev_db,
            "mag_max_abs_dev_db": m.mag_max_abs_dev_db,
            "avg_mag_dev_max_db": m.avg_mag_dev_max_db,
            "phase_rms_err_deg": m.phase_rms_err_deg,
            "max_group_delay_ms": m.max_group_delay_ms
        })
    };
    let gate_json = |g: &khaen_dualrate_cal::system_budget_search::SystemQualityGate| serde_json::json!({"passed": g.passed, "failures": g.failures});
    let report = serde_json::json!({
        "schema": "khaen-hf-matrix-oracle-probe/v1",
        "scope": "per-bin cross-speaker HF complex least-squares weights over fixed LF solution, radially clamped per weight to hf_max_gain_db; ignores FIR taps, latency, causality and pre-ringing; clamped point is feasible but not LS-optimal; decision-support upper feasibility, not executable filter or Dirac proof",
        "sim": {"n_speakers": spec.n_speakers, "n_hf_speakers": spec.n_hf_speakers, "n_positions": spec.n_positions, "seed": spec.seed},
        "regularization": 1e-9,
        "baseline": {"objective_j_total": base_obj.j_total, "gate": gate_json(&check_system_quality_gate(&base_metrics)), "metrics": base_metrics.iter().map(band).collect::<Vec<_>>()},
        "oracle": {"objective_j_total": obj.j_total, "gate": gate_json(&check_system_quality_gate(&metrics)), "metrics": metrics.iter().map(band).collect::<Vec<_>>(), "max_gain_db_all": oracle.max_gain_db_all, "max_gain_db_cap_band": oracle.max_gain_db_cap_band},
        "production_ready": false
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}
