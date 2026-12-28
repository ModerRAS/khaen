//! 有物品的低频试验。预测为理想频响，重放另走 LR4 时域和内核重采样器。
use std::{fs, path::Path};

use anyhow::{ensure, Result};
use khaen_dualrate_cal::{crossover::Crossover, linalg::Fft, verify::decimate_interpolate};
use serde::Serialize;

use crate::adapt::{
    blend_with_identity, guard_fit, identity_lf, shorten_from_measurements, solution_digest,
    TRIAL_V1_IDENTITY_BLEND,
};
use crate::report::{run_self_check, CheckItem};
use crate::scene::{furnished_scene, render_solve_input};
use crate::{
    edc50_db, first_arrival_sample, replay_lf, solve_from_measurements, FrozenLf, PositionRole,
    SolveInput, FS_HZ,
};

#[derive(Serialize)]
pub struct Score {
    position: String,
    role: PositionRole,
    input: usize,
    t0: usize,
    baseline_edc50_db: f64,
    candidate_edc50_db: f64,
    predicted_g_db: f64,
    replay_g_db: f64,
    replay_minus_prediction_db: f64,
}

#[derive(Serialize)]
pub struct Evidence {
    frozen_digest: String,
    solve_note: String,
    common_gain: f64,
    pub median_g_db: f64,
    pub worst_g_db: f64,
    pub max_prediction_error_db: f64,
    scores: Vec<Score>,
}

impl Evidence {
    pub fn passes(&self) -> bool {
        self.median_g_db >= 1.0 && self.worst_g_db >= -1.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Experiment {
    Guarded,
    CrossValidation,
    Composite,
    Relative,
}

#[derive(Serialize)]
pub struct Trial {
    pub seed: u64,
    experiment: Experiment,
    protocol: &'static str,
    duration_s: f64,
    failure_class: Option<&'static str>,
    simulator_self_check: &'static str,
    checks: Vec<CheckItem>,
    pub algorithm: &'static str,
    full_band: &'static str,
    real_room_effect: &'static str,
    unmeasured_positions: &'static str,
    irregular_room_cross_solver: &'static str,
    pub error: Option<String>,
    pub flat_reference: Option<Evidence>,
    pub unguarded: Option<Evidence>,
    pub selection: Option<crate::selection::Selection>,
    pub guarded_reference: Option<Evidence>,
    pub composite_reference: Option<Evidence>,
    pub evidence: Option<Evidence>,
}

/// 单位脉冲过分频和抽插。3 kHz 抽头延迟 t 等价于把这条响应平移 16t，
/// 所以无需用设计 FFT 近似抽插滤波器，也不会把房间 IR 放到抽取器之前。
fn branch_kernel(frozen: &FrozenLf) -> Result<Vec<f64>> {
    let cfg = &frozen.cfg;
    let mut delta = vec![0.0; 4096];
    delta[0] = 1.0;
    let lp = Crossover::lr4(cfg.fc_hz, cfg.fs).process(&delta, false);
    ensure!(
        lp[3584..].iter().all(|x| x.abs() < 1e-10),
        "分频器尾部超出重放窗口"
    );
    decimate_interpolate(
        &lp,
        cfg.lf_factor,
        cfg.resampler_taps_per_phase,
        cfg.resampler_cutoff_norm,
    )
}

fn replay_kernel(irs: &[Vec<f64>], kernel: &[f64], frozen: &FrozenLf) -> Result<Vec<Vec<f64>>> {
    ensure!(
        solution_digest(&frozen.solution) == frozen.digest,
        "冻结 FIR 已变化"
    );
    let stride = frozen.cfg.lf_factor;
    let len = irs.iter().map(Vec::len).max().unwrap_or(0) + kernel.len() - 1;
    let fft = Fft::new(len.next_power_of_two());
    let spectrum = fft.rfft(kernel);
    let mut outputs = vec![vec![0.0; len + (frozen.solution.taps - 1) * stride]; irs.len()];
    for (ir, row) in irs.iter().zip(&frozen.solution.filters) {
        let mut h = fft.rfft(ir);
        for (bin, k) in h.iter_mut().zip(&spectrum) {
            *bin *= k;
        }
        let filtered = fft.irfft(&h);
        for (out, filter) in outputs.iter_mut().zip(row) {
            for (t, &w) in filter.iter().enumerate().filter(|(_, w)| **w != 0.0) {
                for (y, &x) in out[t * stride..][..len].iter_mut().zip(&filtered) {
                    *y += w * x;
                }
            }
        }
    }
    Ok(outputs)
}

pub fn evaluate(input: &SolveInput) -> Result<Evidence> {
    evaluate_frozen(input, guard_fit(input, &shorten_from_measurements(input)?)?)
}

pub(crate) fn evaluate_frozen(input: &SolveInput, candidate: FrozenLf) -> Result<Evidence> {
    input.validate()?;
    ensure!(
        input.irs.iter().flatten().all(|ir| ir.len() > 2400),
        "原始测量未覆盖 50 ms，不能依靠补零评分"
    );
    let baseline = identity_lf(input)?;
    let kernel = branch_kernel(&candidate)?;
    let cfg = &candidate.cfg;
    let delay = cfg.lf_factor * cfg.resampler_taps_per_phase - 1;
    let mut scores = Vec::new();
    let mut gains = Vec::new();
    let mut fit_energy = [0.0; 2];
    let mut max_error = 0.0_f64;
    for (p, pos) in input.positions.iter().enumerate() {
        let pred0 = replay_lf(input, &baseline, p)?;
        let pred1 = replay_lf(input, &candidate, p)?;
        let y0 = replay_kernel(&input.irs[p], &kernel, &baseline)?;
        let y1 = replay_kernel(&input.irs[p], &kernel, &candidate)?;
        for i in 0..y0.len() {
            let t0 = first_arrival_sample(&pred0[i], 0.05)
                .ok_or_else(|| anyhow::anyhow!("基线没有到达声"))?;
            ensure!(input.irs[p][i].len() > t0 + 2400, "到达后录回不足 50 ms");
            let predicted =
                edc50_db(&pred0[i], FS_HZ, t0, 0.05)? - edc50_db(&pred1[i], FS_HZ, t0, 0.05)?;
            let start = t0 + delay;
            let before = edc50_db(&y0[i], FS_HZ, start, 0.05)?;
            let after = edc50_db(&y1[i], FS_HZ, start, 0.05)?;
            let g = before - after;
            ensure!(predicted.is_finite() && g.is_finite(), "低频拖尾得分非法");
            if pos.role == PositionRole::Fit {
                for (total, trace) in fit_energy.iter_mut().zip([&y0[i], &y1[i]]) {
                    *total += pos.weight * trace[start..].iter().map(|x| x * x).sum::<f64>();
                }
            } else {
                gains.push(g);
                max_error = max_error.max((g - predicted).abs());
            }
            scores.push(Score {
                position: pos.id.clone(),
                role: pos.role,
                input: i,
                t0: start,
                baseline_edc50_db: before,
                candidate_edc50_db: after,
                predicted_g_db: predicted,
                replay_g_db: g,
                replay_minus_prediction_db: g - predicted,
            });
        }
    }
    ensure!(!gains.is_empty(), "没有独立检查点");
    gains.sort_by(f64::total_cmp);
    let mid = gains.len() / 2;
    // EDC 是同一信号的能量比，公共增益在分子分母抵消；只报告一次拟合点总能量配平量。
    let common_gain = (fit_energy[0] / fit_energy[1]).sqrt();
    ensure!(common_gain.is_finite() && common_gain > 0.0, "拟合能量无效");
    Ok(Evidence {
        frozen_digest: format!("{:016x}", candidate.digest),
        solve_note: candidate.solve_note,
        common_gain,
        median_g_db: (gains[mid] + gains[(gains.len() - 1) / 2]) * 0.5,
        worst_g_db: gains[0],
        max_prediction_error_db: max_error,
        scores,
    })
}

/// 同一批自检一次。单个失败仍落报告，不能从分母中消失。
pub fn run_batch(first: u64, count: u64, root: &Path) -> Result<Vec<Trial>> {
    run_experiment(first, count, root, Experiment::Guarded)
}

pub fn run_experiment(
    first: u64,
    count: u64,
    root: &Path,
    experiment: Experiment,
) -> Result<Vec<Trial>> {
    ensure!(
        count > 0 && count <= 256 && first.checked_add(count - 1).is_some(),
        "种子范围非法，批量上限 256"
    );
    let checks = run_self_check()?;
    let passed = checks.iter().all(|c| c.status == "pass");
    let mut results = Vec::new();
    for offset in 0..count {
        let seed = first + offset;
        let dir = root.join(format!("seed-{seed}"));
        fs::create_dir_all(&dir)?;
        let mut trial = Trial {
            seed,
            experiment,
            protocol: "trial-v1 / synthetic LF Ricker 70 Hz / flat vs residual 15–45 ms / identity blend 0.15 / fit guard 0.25 dB",
            duration_s: 0.18,
            failure_class: checks.iter().find(|c| c.status != "pass").map(|c| {
                if c.name.starts_with("tube_") { "boundary" } else { "grid" }
            }),
            simulator_self_check: if passed { "pass" } else { "fail" },
            checks: checks.clone(),
            algorithm: "NOT_RUN",
            full_band: "NOT_RUN",
            real_room_effect: "NOT_RUN",
            unmeasured_positions: "NOT_RUN",
            irregular_room_cross_solver: "NOT_RUN",
            error: None,
            flat_reference: None,
            unguarded: None,
            selection: None,
            guarded_reference: None,
            composite_reference: None,
            evidence: None,
        };
        if passed {
            let scene = furnished_scene(seed);
            fs::write(dir.join("scene.json"), serde_json::to_vec_pretty(&scene)?)?;
            trial.failure_class = Some("source");
            match render_solve_input(&scene, trial.duration_s).and_then(|input| {
                trial.failure_class = Some("interface");
                input.validate()?;
                trial.failure_class = Some("solve");
                let raw = solve_from_measurements(&input)?;
                let flat = blend_with_identity(&input, &raw, TRIAL_V1_IDENTITY_BLEND)?;
                let candidate = shorten_from_measurements(&input)?;
                let guarded = guard_fit(&input, &candidate)?;
                let chosen = match experiment {
                    Experiment::Guarded => None,
                    Experiment::CrossValidation => {
                        let (choice, fir) = crate::selection::choose(&input)?;
                        trial.selection = Some(choice);
                        Some(fir)
                    }
                    Experiment::Composite => Some(crate::selection::compose(&raw, &guarded)?),
                    Experiment::Relative => {
                        Some(crate::selection::relative(&input, &raw, &guarded)?)
                    }
                };
                let reference = (experiment == Experiment::Relative)
                    .then(|| crate::selection::compose(&raw, &guarded))
                    .transpose()?;
                trial.failure_class = Some("score");
                if let Some(fir) = reference {
                    trial.composite_reference = Some(evaluate_frozen(&input, fir)?);
                }
                trial.flat_reference = Some(evaluate_frozen(&input, flat)?);
                trial.unguarded = Some(evaluate_frozen(&input, candidate)?);
                if let Some(fir) = chosen {
                    trial.guarded_reference = Some(evaluate_frozen(&input, guarded)?);
                    return evaluate_frozen(&input, fir);
                }
                evaluate_frozen(&input, guarded)
            }) {
                Ok(e) => {
                    trial.algorithm = if e.passes() { "pass" } else { "fail" };
                    trial.failure_class = (!e.passes()).then_some("solve");
                    trial.evidence = Some(e);
                }
                Err(e) => trial.error = Some(format!("{e:#}")),
            }
        }
        fs::write(dir.join("report.json"), serde_json::to_vec_pretty(&trial)?)?;
        results.push(trial);
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use khaen_dualrate_cal::{DualRateConfig, LfSolution};

    #[test]
    fn causal_replay_preserves_crossfeed_timing_and_last_sample() {
        let cfg = DualRateConfig::default();
        let mut solution = LfSolution::identity(&cfg, 2, 2);
        solution.filters[1][0][511] = -0.25;
        let frozen = FrozenLf {
            cfg,
            digest: solution_digest(&solution),
            solution,
            solve_note: String::new(),
        };
        let output = replay_kernel(&[vec![1.0], vec![0., 0., 2.]], &[1.0, 0.5], &frozen).unwrap();
        assert!((output[0][0] - 1.0).abs() < 1e-12);
        assert!(output[0][2..511 * 16 + 2].iter().all(|s| s.abs() < 1e-12));
        assert!((output[0][511 * 16 + 2] + 0.5).abs() < 1e-12);
        assert!((output[0].last().unwrap() + 0.25).abs() < 1e-12);
        assert!((output[1][2] - 2.).abs() < 1e-12);
    }

    #[test]
    fn outer_data_cannot_change_cross_validation_or_calibration() {
        use crate::selection::choose;
        let mut input =
            crate::scene::render_solve_input(&crate::scene::furnished_scene(6), 0.001).unwrap();
        for (p, row) in input.irs.iter_mut().enumerate() {
            for (s, ir) in row.iter_mut().enumerate() {
                *ir = vec![0.0; 4800];
                ir[30 + p * 3 + s * 8] = 1.0;
                ir[3000 + p * 7 + s * 13] = 0.3;
            }
        }
        let (first, fir) = choose(&input).unwrap();
        assert_eq!(first.folds.len(), 4);
        let original = evaluate_frozen(&input, fir.clone()).unwrap();
        input.irs[4][0].resize(20000, 0.0);
        input.irs[4][0][18000] = 1.5;
        let (second, changed) = choose(&input).unwrap();
        assert_eq!(first, second);
        assert_eq!(fir.digest, changed.digest);
        let replay = evaluate_frozen(&input, changed).unwrap();
        assert_eq!(original.common_gain, replay.common_gain);
        assert_ne!(
            original.scores[8].baseline_edc50_db,
            replay.scores[8].baseline_edc50_db
        );
        input.positions[0].weight = 0.;
        assert!(choose(&input).is_err());
    }

    #[test]
    fn changing_only_holdout_cannot_change_gain_or_filters() {
        use crate::{PositionSpec, SpeakerSpec, SystemConfig};
        let mut ir = vec![0.; 5000];
        ir[210] = 1.;
        ir[3600] = 0.3;
        let mut input = SolveInput {
            fs_hz: FS_HZ,
            system: SystemConfig {
                fs_hz: FS_HZ,
                crossover_hz: 200.,
                n_inputs: 1,
            },
            speakers: vec![SpeakerSpec {
                id: "A".into(),
                usable_hz: (20., 150.),
                is_sub: false,
            }],
            positions: vec![
                PositionSpec {
                    id: "fit".into(),
                    role: PositionRole::Fit,
                    weight: 1.,
                },
                PositionSpec {
                    id: "check".into(),
                    role: PositionRole::Check,
                    weight: 0.,
                },
            ],
            irs: vec![vec![ir.clone()], vec![ir]],
        };
        let first = evaluate(&input).unwrap();
        input.irs[1][0][3600] = 1.5;
        let second = evaluate(&input).unwrap();
        assert_eq!(first.frozen_digest, second.frozen_digest);
        assert_eq!(first.common_gain, second.common_gain);
        assert_ne!(first.median_g_db, second.median_g_db);
        assert!(first.max_prediction_error_db < 0.1);
        input.irs[1][0].truncate(2000);
        assert!(evaluate(&input).is_err());
    }
}
