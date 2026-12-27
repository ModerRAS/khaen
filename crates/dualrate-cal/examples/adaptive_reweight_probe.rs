//! 五座位合成研究：把逐座位频率偏差或实测声学前响应风险反馈到下一轮训练权重并实际重算 FIR（非生产/非实测）。
use anyhow::Result;
use khaen_dualrate_cal::crossover::Crossover;
use khaen_dualrate_cal::joint::JointOptions;
use khaen_dualrate_cal::model::{DualRateConfig, Weights};
use khaen_dualrate_cal::multipoint_compromise::{
    audit_compromise_hf_fir_acoustically, plants_with_position_weights,
    solve_acoustically_guided_reweighted_compromise_hf_fir,
    solve_adaptively_reweighted_compromise_hf_fir, CompromiseEmphasis, RobustSeatReweightOptions,
    BALANCED_PHASE_LOG_ABS_WEIGHT, COMPROMISE_FULL_BAND_HZ,
};
use khaen_dualrate_cal::selected_plan_time_domain::AcousticReferenceCheckOptions;
use khaen_dualrate_cal::sim::{synthetic_plants, synthetic_target, SimSpec};
use khaen_dualrate_cal::system_budget::SystemHfOptions;
use khaen_dualrate_cal::system_budget_search::SystemBudgetSearchOptions;
use serde_json::json;
use std::fs;

fn main() -> Result<()> {
    let cfg = DualRateConfig::default();
    let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
    let mut sim = SimSpec {
        n_positions: 5,
        ..SimSpec::default()
    };
    if let Ok(raw) = std::env::var("SIM_SEED") {
        sim.seed = raw.trim().parse()?;
    }
    let (plants, _) = synthetic_plants(&cfg, &sim)?;
    let plants = plants_with_position_weights(&plants, None)?;
    let target = synthetic_target(&cfg);
    let weights = Weights::default_for(&cfg);
    let mut joint = JointOptions::from_config(&cfg);
    joint.joint_rounds = 2;
    let mut hf = SystemHfOptions {
        pre_window_samples: 96,
        max_iterations: 160,
        log_abs_weight: BALANCED_PHASE_LOG_ABS_WEIGHT,
        log_mag_weight: 0.0,
        mag_dispersion_weight: 0.0,
        ..SystemHfOptions::default()
    };
    hf.pre_response_weight = std::env::var("PRE_RESPONSE_WEIGHT")
        .unwrap_or_else(|_| "0".into())
        .parse()?;
    hf.pre_response_quartic_weight = std::env::var("PRE_RESPONSE_QUARTIC_WEIGHT")
        .unwrap_or_else(|_| "0".into())
        .parse()?;
    if let Ok(raw) = std::env::var("PRE_RESPONSE_QUADRATIC_SEATS") {
        if !raw.trim().is_empty() {
            for part in raw.split(',') {
                hf.pre_response_quadratic_seat_weights
                    .push(part.trim().parse()?);
            }
        }
    }
    let mut budget = SystemBudgetSearchOptions::new(60.0, 20.0);
    budget.candidate_system_delays_samples = vec![960];
    budget.candidate_hf_taps = vec![1024];
    budget.pre_window_samples = 96;
    budget.max_outer_rounds = 3;
    let emphasis = CompromiseEmphasis {
        reference: 1.0,
        other_weighted_average: 1.0,
        worst_other: 1.0,
    };
    let max_rounds: usize = std::env::var("ROBUST_ROUNDS")
        .unwrap_or_else(|_| "3".into())
        .parse()?;
    let focus_per_db: f64 = std::env::var("ROBUST_FOCUS")
        .unwrap_or_else(|_| "0.25".into())
        .parse()?;
    let options = RobustSeatReweightOptions {
        max_rounds,
        focus_per_db,
    };
    let guidance = std::env::var("ROBUST_GUIDANCE").unwrap_or_else(|_| "frequency".into());
    let audit_options = AcousticReferenceCheckOptions::for_config(&cfg);
    let started = std::time::Instant::now();
    let result = match guidance.as_str() {
        "frequency" => solve_adaptively_reweighted_compromise_hf_fir(
            &cfg,
            &xover,
            &target,
            &plants,
            &weights,
            &joint,
            &hf,
            &budget,
            None,
            COMPROMISE_FULL_BAND_HZ,
            &emphasis,
            &options,
        )?,
        "acoustic" => solve_acoustically_guided_reweighted_compromise_hf_fir(
            &cfg,
            &xover,
            &target,
            &plants,
            &weights,
            &joint,
            &hf,
            &budget,
            None,
            COMPROMISE_FULL_BAND_HZ,
            &emphasis,
            &options,
            &audit_options,
        )?,
        other => anyhow::bail!("ROBUST_GUIDANCE={other} 不支持；仅 frequency 或 acoustic"),
    };
    let acoustic_audit = audit_compromise_hf_fir_acoustically(
        &cfg,
        &xover,
        &plants,
        &result.artifact,
        &audit_options,
    )?;
    let path = std::env::var("OUT_ROBUST").unwrap_or_else(|_| "adaptive-reweight.json".into());
    let summary = json!({
        "schema": "khaen.adaptive-seat-reweight.v1",
        "guidance": guidance,
        "sim_seed": sim.seed,
        "pre_response_weight": hf.pre_response_weight,
        "pre_response_quartic_weight": hf.pre_response_quartic_weight,
        "pre_response_quadratic_seat_weights": hf.pre_response_quadratic_seat_weights,
        "hf_max_iterations": hf.max_iterations,
        "elapsed_seconds": started.elapsed().as_secs_f64(),
        "note": "合成五座位研究，非实测、非生产默认、非Dirac或声学合格认证",
        "acoustic_audit": acoustic_audit,
        "result": result,
    });
    fs::write(&path, serde_json::to_vec_pretty(&summary)?)?;
    for round in &result.rounds {
        let c = &round.compromise;
        println!("round={} weights={:?} cost_db={:.9} ref_db={:.9} other_avg_db={:.9} worst_other_db={:.9}@{} candidate={} source={:?}",
            round.round, round.training_position_weights, c.weighted_cost_db, c.reference_error_db,
            c.other_weighted_average_error_db, c.worst_other_error_db, c.worst_other_position,
            round.candidate_index, round.source);
        if let Some(audit) = &round.acoustic_audit {
            println!(
                "round_audit={} worst_pre_peak_db={:.6}@{:?} worst_pre_energy_db={:.6}@{:?} energy_margin_db={:.6} peak_margin_db={:.6} all_within_internal_limits={}",
                round.round,
                audit.worst_pre_peak_db,
                audit.worst_pre_peak_positions,
                audit.worst_pre_energy_db,
                audit.worst_pre_energy_positions,
                audit.energy_margin_db,
                audit.peak_margin_db,
                audit.all_positions_within_internal_limits
            );
        }
    }
    println!(
        "selected_round={} selected_candidate={} elapsed_s={:.3} out={}",
        result.selected_round,
        result.artifact.candidate_index,
        started.elapsed().as_secs_f64(),
        path
    );
    println!(
        "acoustic_audit: worst_pre_peak_db={:.6}@{:?} worst_pre_energy_db={:.6}@{:?} energy_margin_db={:.6} peak_margin_db={:.6} all_within_internal_limits={}",
        acoustic_audit.worst_pre_peak_db,
        acoustic_audit.worst_pre_peak_positions,
        acoustic_audit.worst_pre_energy_db,
        acoustic_audit.worst_pre_energy_positions,
        acoustic_audit.energy_margin_db,
        acoustic_audit.peak_margin_db,
        acoustic_audit.all_positions_within_internal_limits
    );
    for report in &acoustic_audit.positions {
        println!(
            "seat={} pre_peak_db={:.6} pre_energy_db={:.6} within={}",
            report.reference_position,
            report.max_pre_peak_db,
            report.max_pre_energy_db,
            report.max_pre_peak_db <= audit_options.max_pre_peak_db
                && report.max_pre_energy_db <= audit_options.max_pre_energy_db
        );
    }
    Ok(())
}
