//! 可配置总预算/其他阶段延迟/共同 D_sys/抽头候选的离线合成探针（非真机）。
use anyhow::Result;
use khaen_dualrate_cal::crossover::Crossover;
use khaen_dualrate_cal::joint::JointOptions;
use khaen_dualrate_cal::model::{DualRateConfig, Weights};
use khaen_dualrate_cal::sim::{synthetic_plants, synthetic_target, SimSpec};
use khaen_dualrate_cal::system_budget::SystemHfOptions;
use khaen_dualrate_cal::system_budget_search::{search_system_budget, SystemBudgetSearchOptions};
use serde_json::json;

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}
fn env_f64(name: &str, default: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}
fn env_usizes(name: &str, default: &str) -> Result<Vec<usize>> {
    let raw = std::env::var(name).unwrap_or_else(|_| default.to_string());
    raw.split(',')
        .map(|x| Ok(x.trim().parse::<usize>()?))
        .collect()
}

fn main() -> Result<()> {
    let cfg = DualRateConfig::default();
    let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
    let spec = SimSpec {
        n_positions: env_usize("NPOS", 5),
        ..SimSpec::default()
    };
    let (plants, _) = synthetic_plants(&cfg, &spec)?;
    let target = synthetic_target(&cfg);
    let weights = Weights::default_for(&cfg);
    let mut joint = JointOptions::from_config(&cfg);
    joint.joint_rounds = env_usize("JOINT_ROUNDS", 2);
    let hf = SystemHfOptions {
        max_iterations: env_usize("HF_ITERS", 160),
        tolerance: env_f64("HF_TOL", 1e-5),
        regularization: env_f64("HF_REG", 1e-9),
        gain_penalty: env_f64("HF_GAIN", 8.0),
        pre_window_samples: env_usize("PRE", 96),
        log_mag_weight: env_f64("LOG_MAG", 0.0),
        mag_dispersion_weight: env_f64("DISP", 0.0),
        log_abs_weight: env_f64("LOG_ABS", 0.0),
        phase_rms_weight: 0.0,
        pre_response_weight: env_f64("PRE_RESPONSE", 0.0),
        pre_response_quartic_weight: env_f64("PRE_RESPONSE_QUARTIC", 0.0),
        pre_response_quadratic_seat_weights: Vec::new(),
        pre_response_ratio_weight: 0.0,
        pre_response_ratio_target_db: Vec::new(),
        pre_response_ratio_seat_weights: Vec::new(),
        pre_response_ratio_target_shift_db: Vec::new(),
    };
    let mut opts =
        SystemBudgetSearchOptions::new(env_f64("TOTAL_MS", 60.0), env_f64("OTHER_MS", 20.0));
    opts.candidate_system_delays_samples = env_usizes("CAND_D", "960")?;
    opts.candidate_hf_taps = env_usizes("CAND_TAPS", "1024")?;
    opts.pre_window_samples = hf.pre_window_samples;
    opts.max_outer_rounds = env_usize("OUTER", 3);
    let out = search_system_budget(&plants, &cfg, &xover, &target, &weights, &joint, &hf, &opts)?;
    let cands: Vec<_> = out
        .candidates
        .iter()
        .map(|c| {
            json!({
                "D_sys": c.system_delay_samples,
                "hf_taps": c.hf_taps,
                "baseline_J": c.candidate_baseline_objective.j_total,
                "refined_J": c.refined.objective.j_total,
                "refined_baseline_J": c.refined.baseline_objective.j_total,
                "improved_own_baseline": c.strictly_improved_candidate_baseline,
                "beats_standard_joint_baseline": c.beats_standard_joint_baseline,
                "beats_original_config_baseline": c.beats_original_config_baseline,
                "gate_passed": c.quality_gate.passed,
                "baseline_gate_passed": c.baseline_quality_gate.passed,
                "gate_failures": c.quality_gate.failures,
                "eligible": c.eligible,
                "choice": c.choice.map(|x| match x {
                    khaen_dualrate_cal::system_budget_search::SystemBudgetCandidateChoice::StandardJointBaseline => "standard_joint_baseline",
                    khaen_dualrate_cal::system_budget_search::SystemBudgetCandidateChoice::RefinedBlocks => "refined_blocks",
                }),
                "rounds": c.refined.rounds,
                "hf_updates": c.refined.hf_updates,
                "lf_updates": c.refined.lf_updates,
                "history": c.refined.objective_history,
                "baseline_metrics": c.baseline_metrics,
                "refined_metrics": c.refined_metrics,
            })
        })
        .collect();
    let report = json!({
        "schema": "khaen-system-budget-search-probe/v1",
        "budget": {
            "total_ms": out.total_delay_ms,
            "other_ms_excluding_resampler_side": out.other_stages_delay_ms,
            "total_budget_samples": out.delay_budget.total_budget_samples,
            "other_stages_samples": out.delay_budget.other_stages_samples,
            "resampler_side_delay_samples": out.delay_budget.resampler_side_delay_samples,
            "available_fir_ms": out.available_fir_delay_ms,
            "max_system_delay_samples": out.max_system_delay_samples,
        },
        "standard_joint_objective_j_total": out.standard_joint_objective_j_total,
        "standard_joint_metrics": out.standard_joint_metrics,
        "selected_index": out.selected_index,
        "selected_choice": out.selected().and_then(|c| c.choice).map(|x| match x {
            khaen_dualrate_cal::system_budget_search::SystemBudgetCandidateChoice::StandardJointBaseline => "standard_joint_baseline",
            khaen_dualrate_cal::system_budget_search::SystemBudgetCandidateChoice::RefinedBlocks => "refined_blocks",
        }),
        "selected_objective_j_total": out.selected().and_then(|c| c.chosen_objective()).map(|o| o.j_total),
        "candidates": cands,
        "limitations": ["synthetic fixture; internal conservative gate is not Dirac qualification", "resampler side delay is counted automatically; other stage delays remain caller input and full-chain accounting is not automatic", "block-coordinate alternate optimization, not global optimum", "not production/device validated"]
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}
