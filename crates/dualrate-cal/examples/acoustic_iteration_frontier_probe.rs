//! 五座位合成夹具：实际重算多个 HF 迭代上限并逐座声学筛选（研究探针，非生产）。
use anyhow::Result;
use khaen_dualrate_cal::crossover::Crossover;
use khaen_dualrate_cal::joint::JointOptions;
use khaen_dualrate_cal::model::{DualRateConfig, Weights};
use khaen_dualrate_cal::multipoint_compromise::{
    plants_with_position_weights, solve_acoustic_safe_iteration_frontier, CompromiseEmphasis,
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
    let (plants, _) = synthetic_plants(
        &cfg,
        &SimSpec {
            n_positions: 5,
            ..SimSpec::default()
        },
    )?;
    let plants = plants_with_position_weights(&plants, None)?;
    let target = synthetic_target(&cfg);
    let weights = Weights::default_for(&cfg);
    let mut joint = JointOptions::from_config(&cfg);
    joint.joint_rounds = 2;
    let hf = SystemHfOptions {
        pre_window_samples: 96,
        log_abs_weight: BALANCED_PHASE_LOG_ABS_WEIGHT,
        log_mag_weight: 0.0,
        mag_dispersion_weight: 0.0,
        ..SystemHfOptions::default()
    };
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
    let acoustic = AcousticReferenceCheckOptions::for_config(&cfg);
    let limits: Vec<usize> = std::env::var("ITERATION_LIMITS")
        .unwrap_or_else(|_| "40,80,160".into())
        .split(',')
        .map(|x| x.trim().parse::<usize>())
        .collect::<std::result::Result<_, _>>()?;
    let minimum_margin: Option<f64> = std::env::var("MIN_MARGIN_DB")
        .ok()
        .map(|x| x.parse())
        .transpose()?;
    let started = std::time::Instant::now();
    let sweep = solve_acoustic_safe_iteration_frontier(
        &cfg,
        &xover,
        &target,
        &plants,
        &weights,
        &joint,
        &hf,
        &budget,
        None,
        None,
        COMPROMISE_FULL_BAND_HZ,
        &emphasis,
        &acoustic,
        &limits,
        minimum_margin,
    )?;
    let pareto_iterations = sweep.pareto_efficient_iterations();
    let path = std::env::var("OUT_SWEEP").unwrap_or_else(|_| "iteration-frontier.json".into());
    let summary = json!({
        "schema": "khaen.acoustic-iteration-frontier.v1",
        "limits": limits, "elapsed_seconds": started.elapsed().as_secs_f64(),
        "safe_trials": sweep.safe_trials, "best_iterations": sweep.best_iterations, "minimum_energy_margin_db": minimum_margin, "pareto_iterations": pareto_iterations,
        "trials": sweep.trials, "sweep": sweep,
    });
    fs::write(&path, serde_json::to_vec_pretty(&summary)?)?;
    println!("{}", serde_json::to_string(&summary["trials"])?);
    println!(
        "best_iterations={:?} safe_trials={} output={}",
        summary["best_iterations"], summary["safe_trials"], path
    );
    Ok(())
}
