//! 五座合成研究：基线→全局四次峰敏感→仅对实测能量回退座位定向二次，再联合非回归选择（非生产/非实测）。
use anyhow::Result;
use khaen_dualrate_cal::crossover::Crossover;
use khaen_dualrate_cal::joint::JointOptions;
use khaen_dualrate_cal::model::{DualRateConfig, Weights};
use khaen_dualrate_cal::multipoint_compromise::{
    plants_with_position_weights, solve_automatic_pre_response_compromise_hf_fir,
    solve_automatic_pre_response_portfolio_hf_fir, CompromiseEmphasis,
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
    let hf = SystemHfOptions {
        pre_window_samples: 96,
        max_iterations: 160,
        log_abs_weight: match std::env::var("HF_LOG_ABS_WEIGHT") {
            Ok(raw) => raw.trim().parse()?,
            Err(_) => BALANCED_PHASE_LOG_ABS_WEIGHT,
        },
        log_mag_weight: match std::env::var("HF_LOG_MAG_WEIGHT") {
            Ok(raw) => raw.trim().parse()?,
            Err(_) => 0.0,
        },
        mag_dispersion_weight: match std::env::var("HF_MAG_DISPERSION_WEIGHT") {
            Ok(raw) => raw.trim().parse()?,
            Err(_) => 0.0,
        },
        phase_rms_weight: match std::env::var("HF_PHASE_RMS_WEIGHT") {
            Ok(raw) => raw.trim().parse()?,
            Err(_) => 0.0,
        },
        pre_response_quartic_weight: std::env::var("PRE_RESPONSE_QUARTIC_WEIGHT")
            .unwrap_or_else(|_| "500000000".into())
            .parse()?,
        ..SystemHfOptions::default()
    };
    let target_weight: f64 = std::env::var("TARGET_QUADRATIC_WEIGHT")
        .unwrap_or_else(|_| "2000".into())
        .parse()?;
    let target_weights: Vec<f64> = match std::env::var("TARGET_QUADRATIC_WEIGHTS") {
        Ok(raw) => raw
            .split(",")
            .map(|part| part.trim().parse::<f64>())
            .collect::<std::result::Result<Vec<_>, _>>()?,
        Err(_) => vec![target_weight],
    };
    let mut budget = SystemBudgetSearchOptions::new(60.0, 20.0);
    budget.candidate_system_delays_samples = vec![960];
    budget.candidate_hf_taps = vec![1024];
    budget.pre_window_samples = 96;
    budget.max_outer_rounds = 3;
    let emphasis_weight = |name: &str| -> Result<f64> {
        Ok(match std::env::var(name) {
            Ok(raw) => raw.trim().parse()?,
            Err(_) => 1.0,
        })
    };
    let emphasis = CompromiseEmphasis {
        reference: emphasis_weight("COMPROMISE_REFERENCE_WEIGHT")?,
        other_weighted_average: emphasis_weight("COMPROMISE_OTHER_WEIGHT")?,
        worst_other: emphasis_weight("COMPROMISE_WORST_OTHER_WEIGHT")?,
    };
    let acoustic = AcousticReferenceCheckOptions::for_config(&cfg);
    let portfolio_strengths: Option<Vec<f64>> = std::env::var("PRE_RESPONSE_QUARTIC_WEIGHTS")
        .ok()
        .map(|raw| {
            raw.split(",")
                .map(|part| part.trim().parse::<f64>())
                .collect::<std::result::Result<Vec<_>, _>>()
        })
        .transpose()?;
    let started = std::time::Instant::now();
    if let Some(strengths) = portfolio_strengths {
        let result = solve_automatic_pre_response_portfolio_hf_fir(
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
            &strengths,
            &target_weights,
            &acoustic,
        )?;
        let path = std::env::var("OUT_AUTO")
            .unwrap_or_else(|_| "automatic-pre-response-portfolio.json".into());
        let summary = json!({
            "schema": "khaen.automatic-pre-response-portfolio.v2",
            "sim_seed": sim.seed,
            "requested_quartic_weights": strengths,
            "requested_target_quadratic_weights": target_weights,
            "elapsed_seconds": started.elapsed().as_secs_f64(),
            "note": "五座合成研究；非实测、非生产默认、非Dirac/声学合格认证",
            "result": result,
        });
        fs::write(&path, serde_json::to_vec_pretty(&summary)?)?;
        let print_trial =
            |t: &khaen_dualrate_cal::multipoint_compromise::PreResponseTrial| {
                println!(
                "stage={:?} penalty={:?} cost={:.9} worst_peak={:.6}@{:?} worst_energy={:.6}@{:?}",
                t.stage, t.penalty, t.compromise.weighted_cost_db,
                t.acoustic_audit.worst_pre_peak_db,
                t.acoustic_audit.worst_pre_peak_positions,
                t.acoustic_audit.worst_pre_energy_db,
                t.acoustic_audit.worst_pre_energy_positions
            );
            };
        print_trial(&result.baseline);
        for (strength_index, attempt) in result.attempts.iter().enumerate() {
            println!(
                "strength_index={} quartic_weight={} regressed={:?}",
                strength_index, attempt.quartic_weight, attempt.regressed_energy_positions
            );
            print_trial(&attempt.exploration);
            for (target_index, refinement) in attempt.refinements.iter().enumerate() {
                println!(
                    "target_index={} target_weight={}",
                    target_index, refinement.target_quadratic_weight
                );
                print_trial(&refinement.trial);
            }
        }
        println!(
            "selected_strength_index={:?} selected_target_weight_index={:?} selected={:?} baseline_within_internal_acoustic_limits={} selected_within_internal_acoustic_limits={} elapsed_s={:.3} out={}",
            result.selected_strength_index,
            result.selected_target_weight_index,
            result.selected_stage,
            result.baseline_within_internal_acoustic_limits,
            result.selected_within_internal_acoustic_limits,
            started.elapsed().as_secs_f64(),
            path
        );
        return Ok(());
    }
    let result = solve_automatic_pre_response_compromise_hf_fir(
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
        target_weight,
        &acoustic,
    )?;
    let path = std::env::var("OUT_AUTO").unwrap_or_else(|_| "automatic-pre-response.json".into());
    let summary = json!({
        "schema": "khaen.automatic-pre-response.v1",
        "sim_seed": sim.seed,
        "elapsed_seconds": started.elapsed().as_secs_f64(),
        "note": "五座合成研究；非实测、非生产默认、非Dirac/声学合格认证",
        "result": result,
    });
    fs::write(&path, serde_json::to_vec_pretty(&summary)?)?;
    for t in &result.trials {
        println!(
            "stage={:?} penalty={:?} cost={:.9} worst_peak={:.6}@{:?} worst_energy={:.6}@{:?}",
            t.stage,
            t.penalty,
            t.compromise.weighted_cost_db,
            t.acoustic_audit.worst_pre_peak_db,
            t.acoustic_audit.worst_pre_peak_positions,
            t.acoustic_audit.worst_pre_energy_db,
            t.acoustic_audit.worst_pre_energy_positions
        );
    }
    println!(
        "regressed={:?} selected={:?} elapsed_s={:.3} out={}",
        result.regressed_energy_positions,
        result.selected_stage,
        started.elapsed().as_secs_f64(),
        path
    );
    Ok(())
}
