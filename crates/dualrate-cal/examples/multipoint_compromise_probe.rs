//! 五座位合成夹具的均衡折中研究探针（不写/不执行方案，不接生产）。
//! 旧内部硬门结果原样保留作对照；另外逐座位评估并按显式折中权重排序。
use anyhow::{Context, Result};
use khaen_dualrate_cal::crossover::Crossover;
use khaen_dualrate_cal::export::{write_plan, PlanExportOptions};
use khaen_dualrate_cal::joint::JointOptions;
use khaen_dualrate_cal::model::{DualRateConfig, PlantSet, TargetCurve, TotalResponse, Weights};
use khaen_dualrate_cal::multipoint_compromise::{
    evaluate_positions_band, plants_with_position_weights, rank_budget_candidates_by_compromise,
    solve_acoustic_safe_compromise_hf_fir, solve_multipoint_compromise_hf_fir, CompromiseEmphasis,
    CompromiseSolutionSource, BALANCED_PHASE_LOG_ABS_WEIGHT, COMPROMISE_FULL_BAND_HZ,
};
use khaen_dualrate_cal::selected_plan_time_domain::{
    verify_selected_plan_acoustic_positions, verify_selected_plan_acoustic_reference,
    AcousticReferenceCheckOptions,
};
use khaen_dualrate_cal::sim::{synthetic_plants, synthetic_target, SimSpec};
use khaen_dualrate_cal::system_budget::SystemHfOptions;
use khaen_dualrate_cal::system_budget_search::{
    build_compromise_system_budget_plan, candidate_target_with_delay, SystemBudgetSearchOptions,
};
use serde_json::{json, Value};
use std::path::PathBuf;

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
    std::env::var(name)
        .unwrap_or_else(|_| default.to_string())
        .split(',')
        .map(|x| Ok(x.trim().parse::<usize>()?))
        .collect()
}

/// 除用户全频带总评外，再给与服务端旧门相同的分带，便于定位边界频段的贡献。
fn seat_bands(
    cfg: &DualRateConfig,
    plants: &PlantSet,
    total: &TotalResponse,
    target: &TargetCurve,
) -> Result<Value> {
    let bands = [
        ("below_25", (20.0, 25.0)),
        ("LF_25_150", (25.0, 150.0)),
        ("Xover_150_250", (150.0, 250.0)),
        ("HF_250_16k", (250.0, 16_000.0)),
        ("top_16k_20k", (16_000.0, 20_000.0)),
        ("Full_25_16k", (25.0, 16_000.0)),
        ("Full_20_20k", COMPROMISE_FULL_BAND_HZ),
    ];
    let mut out = serde_json::Map::new();
    for (name, band) in bands {
        let rows = evaluate_positions_band(cfg, plants, total, target, band)
            .with_context(|| format!("逐座位分带 {name}"))?;
        out.insert(name.to_string(), serde_json::to_value(rows)?);
    }
    Ok(Value::Object(out))
}

fn main() -> Result<()> {
    let npos = env_usize("NPOS", 5);
    let cfg = DualRateConfig::default();
    let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
    let (plants, _) = synthetic_plants(
        &cfg,
        &SimSpec {
            n_positions: npos,
            ..SimSpec::default()
        },
    )?;
    let position_weights: Option<Vec<f64>> = std::env::var("POS_WEIGHTS")
        .ok()
        .map(|raw| {
            raw.split(',')
                .map(|x| x.trim().parse::<f64>().map_err(|e| anyhow::anyhow!(e)))
                .collect::<Result<Vec<_>>>()
        })
        .transpose()?;
    let plants = plants_with_position_weights(&plants, position_weights.as_deref())?;
    let target = synthetic_target(&cfg);
    let weights = Weights::default_for(&cfg);
    let mut joint = JointOptions::from_config(&cfg);
    joint.joint_rounds = env_usize("JOINT_ROUNDS", 2);
    let hf = SystemHfOptions {
        max_iterations: env_usize("HF_ITERS", 160),
        pre_window_samples: env_usize("PRE", 96),
        log_abs_weight: env_f64("LOG_ABS", BALANCED_PHASE_LOG_ABS_WEIGHT),
        log_mag_weight: env_f64("LOG_MAG", 0.0),
        mag_dispersion_weight: env_f64("MAG_DISP", 0.0),
        ..SystemHfOptions::default()
    };
    let mut opts =
        SystemBudgetSearchOptions::new(env_f64("TOTAL_MS", 60.0), env_f64("OTHER_MS", 20.0));
    opts.candidate_system_delays_samples = env_usizes("CAND_D", "960")?;
    opts.candidate_hf_taps = env_usizes("CAND_TAPS", "1024")?;
    opts.pre_window_samples = hf.pre_window_samples;
    opts.max_outer_rounds = env_usize("OUTER", 3);
    let started = std::time::Instant::now();
    let emphasis = CompromiseEmphasis {
        reference: 1.0,
        other_weighted_average: 1.0,
        worst_other: 1.0,
    };
    let screened = std::env::var("ACOUSTIC_SCREENED").ok().as_deref() == Some("1");
    let (search, chosen_artifact) = if screened {
        let acoustic_options = AcousticReferenceCheckOptions::for_config(&cfg);
        let (search, safe) = solve_acoustic_safe_compromise_hf_fir(
            &cfg,
            &xover,
            &target,
            &plants,
            &weights,
            &joint,
            &hf,
            &opts,
            None,
            std::env::var("LOG_ABS")
                .ok()
                .map(|x| x.parse::<f64>())
                .transpose()?,
            COMPROMISE_FULL_BAND_HZ,
            &emphasis,
            &acoustic_options,
        )?;
        (search, safe.map(|s| s.artifact))
    } else {
        solve_multipoint_compromise_hf_fir(
            &cfg,
            &xover,
            &target,
            &plants,
            &weights,
            &joint,
            &hf,
            &opts,
            None,
            std::env::var("LOG_ABS")
                .ok()
                .map(|x| x.parse::<f64>())
                .transpose()?,
            COMPROMISE_FULL_BAND_HZ,
            &emphasis,
        )?
    };
    let search_ms = started.elapsed().as_millis();
    let mut candidates = Vec::new();
    for c in &search.candidates {
        let candidate_target = candidate_target_with_delay(&target, c.config.target_delay);
        candidates.push(json!({
            "D_sys": c.system_delay_samples, "hf_taps": c.hf_taps,
            "legacy_eligible": c.eligible, "legacy_choice": format!("{:?}", c.choice),
            "legacy_baseline_gate_passed": c.baseline_quality_gate.passed, "legacy_baseline_failures": c.baseline_quality_gate.failures,
            "legacy_refined_gate_passed": c.quality_gate.passed, "legacy_refined_failures": c.quality_gate.failures,
            "baseline_J": c.candidate_baseline_objective.j_total, "refined_J": c.refined.objective.j_total,
            "beats_standard_joint_baseline": c.beats_standard_joint_baseline,
            "baseline_metrics": c.baseline_metrics, "refined_metrics": c.refined_metrics,
            "baseline_by_seat_band": seat_bands(&c.config, &plants, &c.baseline_solution.total, &candidate_target)?,
            "refined_by_seat_band": seat_bands(&c.config, &plants, &c.refined.total, &candidate_target)?,
        }));
    }
    let policies = [
        (
            "reference_only",
            CompromiseEmphasis {
                reference: 1.0,
                other_weighted_average: 0.0,
                worst_other: 0.0,
            },
        ),
        (
            "reference_primary",
            CompromiseEmphasis {
                reference: 2.0,
                other_weighted_average: 1.0,
                worst_other: 0.5,
            },
        ),
        (
            "balance_guard",
            CompromiseEmphasis {
                reference: 1.0,
                other_weighted_average: 1.0,
                worst_other: 1.0,
            },
        ),
        // 诊断对照：只盯最差非参考位会怎样选；不是推荐的用户策略。
        (
            "worst_only_diagnostic",
            CompromiseEmphasis {
                reference: 0.0,
                other_weighted_average: 0.0,
                worst_other: 1.0,
            },
        ),
    ];
    let ranking_bands = [
        ("full20_20k", COMPROMISE_FULL_BAND_HZ),
        ("full25_16k", (25.0, 16_000.0)),
        ("hf250_16k", (250.0, 16_000.0)),
    ];
    let mut rankings = serde_json::Map::new();
    for (band_label, band_hz) in ranking_bands {
        for (name, emphasis) in &policies {
            let ranking =
                rank_budget_candidates_by_compromise(&plants, &search, &target, band_hz, emphasis)
                    .with_context(|| format!("折中排序 {band_label}/{name}"))?;
            rankings.insert(
                format!("{band_label}/{name}"),
                serde_json::to_value(&ranking)?,
            );
        }
    }
    if let Ok(path) = std::env::var("OUT_FIR") {
        let chosen = chosen_artifact.clone().context("无候选可输出 FIR")?;
        let fir = json!({
            "schema": "khaen-multipoint-weighted-fir-research/v3",
            "note": "synthetic five-seat research LF+HF filters selected by explicit compromise cost; not exported plan, not acoustic/Dirac/production certification",
            "position_weights": plants.positions.iter().map(|p| p.weight).collect::<Vec<_>>(),
            "log_abs_weight": hf.log_abs_weight,
            "candidate_index": chosen.candidate_index,
            "source": chosen.source,
            "system_delay_samples": chosen.system_delay_samples,
            "hf_taps": chosen.hf_taps,
            "lf_taps": chosen.lf_taps,
            "compromise": chosen.compromise,
            "lf_filters": chosen.lf_filters,
            "hf_fir": chosen.hf_fir,
        });
        std::fs::write(&path, serde_json::to_vec_pretty(&fir)?)
            .with_context(|| format!("写入 FIR 研究产物 {path}"))?;
    }
    if let Ok(path) = std::env::var("OUT_ACOUSTIC_POSITIONS") {
        let chosen = chosen_artifact
            .as_ref()
            .context("无折中候选可做逐座位声学核对")?;
        let candidate = search
            .candidates
            .get(chosen.candidate_index)
            .context("候选索引越界")?;
        let (lf, hf) = match chosen.source {
            CompromiseSolutionSource::StandardJointBaseline => (
                &candidate.baseline_solution.lf,
                &candidate.baseline_solution.hf,
            ),
            CompromiseSolutionSource::RefinedBlocks => {
                (&candidate.refined.lf, &candidate.refined.hf)
            }
        };
        let options = AcousticReferenceCheckOptions::for_config(&candidate.config);
        let all = verify_selected_plan_acoustic_positions(
            &plants,
            &candidate.config,
            &xover,
            lf,
            hf,
            &options,
        )?;
        std::fs::write(&path, serde_json::to_vec_pretty(&all)?)
            .with_context(|| format!("写入逐座位声学参考报告 {path}"))?;
    }
    let mut exported_plan_bytes = None;
    if let Ok(path) = std::env::var("OUT_PLAN") {
        let chosen = chosen_artifact
            .as_ref()
            .context("无折中候选可导出研究方案")?;
        let selected = build_compromise_system_budget_plan(
            &search,
            chosen,
            &plants,
            &xover,
            &target,
            &PlanExportOptions::default(),
        )?;
        exported_plan_bytes = Some(write_plan(std::path::Path::new(&path), &selected.plan)?);
    }
    if let Ok(path) = std::env::var("OUT_ACOUSTIC_REPORT") {
        let chosen = chosen_artifact
            .as_ref()
            .context("无折中候选可做声学参考核对")?;
        let candidate = search
            .candidates
            .get(chosen.candidate_index)
            .context("候选索引越界")?;
        let (lf, hf) = match chosen.source {
            CompromiseSolutionSource::StandardJointBaseline => (
                &candidate.baseline_solution.lf,
                &candidate.baseline_solution.hf,
            ),
            CompromiseSolutionSource::RefinedBlocks => {
                (&candidate.refined.lf, &candidate.refined.hf)
            }
        };
        let options = AcousticReferenceCheckOptions::for_config(&candidate.config);
        let acoustic = verify_selected_plan_acoustic_reference(
            &plants,
            &candidate.config,
            &xover,
            lf,
            hf,
            &options,
        )?;
        std::fs::write(&path, serde_json::to_vec_pretty(&acoustic)?)
            .with_context(|| format!("写入声学参考研究报告 {path}"))?;
    }
    let report = json!({
        "schema": "khaen-multipoint-compromise-research/v1",
        "exported_plan_bytes": exported_plan_bytes,
        "note": "synthetic five-seat research only; compromise ranking is not legacy eligibility, export, production, acoustic or Dirac certification",
        "setup": { "n_positions": npos, "position_names": plants.positions.iter().map(|p| p.name.clone()).collect::<Vec<_>>(),
            "position_weights": plants.positions.iter().map(|p| p.weight).collect::<Vec<_>>(),
            "candidate_D": opts.candidate_system_delays_samples, "candidate_hf_taps": opts.candidate_hf_taps,
            "total_ms": opts.total_delay_ms, "other_stages_ms_caller_input": opts.other_stages_delay_ms,
            "joint_rounds": joint.joint_rounds, "hf_max_iterations": hf.max_iterations, "log_abs_weight": hf.log_abs_weight, "outer_rounds": opts.max_outer_rounds,
            "search_elapsed_ms": search_ms, "compromise_band_hz": COMPROMISE_FULL_BAND_HZ },
        "legacy_selected_index": search.selected_index,
        "legacy_candidates": candidates,
        "ranking_bands_hz": ranking_bands,
        "compromise_rankings": rankings,
    });
    let text = serde_json::to_string_pretty(&report)?;
    if let Ok(path) = std::env::var("OUT_REPORT") {
        std::fs::write(PathBuf::from(path), &text)?;
    }
    println!("{text}");
    Ok(())
}
