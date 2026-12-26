//! 研究探针：在默认合成夹具上求跨扬声器 HF 因果 FIR 原型并打印四频带门。
//! 不是生产 CLI，不导出 ABI v3、不改设备。
use anyhow::Result;
use khaen_dualrate_cal::crossover::Crossover;
use khaen_dualrate_cal::hf_matrix_fir::{design_cross_speaker_hf_fir, HfMatrixFirOptions};
use khaen_dualrate_cal::joint::{objective_from_total, run_joint_calibration, JointOptions};
use khaen_dualrate_cal::metrics::evaluate_system;
use khaen_dualrate_cal::model::PlantSet;
use khaen_dualrate_cal::model::TargetCurve;
use khaen_dualrate_cal::model::TotalResponse;
use khaen_dualrate_cal::model::{DualRateConfig, Weights};
use khaen_dualrate_cal::sim::{synthetic_plants, synthetic_target, SimSpec};

fn env_f64(k: &str, d: f64) -> f64 {
    std::env::var(k)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(d)
}
fn env_usize(k: &str, d: usize) -> usize {
    std::env::var(k)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(d)
}

fn gate(metrics: &[khaen_dualrate_cal::metrics::BandMetrics]) -> Vec<String> {
    let mut f = Vec::new();
    for m in metrics {
        if !m.rms_complex_err_db.is_finite()
            || !m.avg_mag_dev_mean_db.is_finite()
            || !m.mag_mean_abs_dev_db.is_finite()
            || !m.phase_rms_err_deg.is_finite()
        {
            f.push(format!("{} nonfinite", m.name));
            continue;
        }
        if m.rms_complex_err_db > -6.0 {
            f.push(format!("{} rms {:.3} > -6", m.name, m.rms_complex_err_db));
        }
        if m.avg_mag_dev_mean_db > 1.0 {
            f.push(format!(
                "{} avgMag {:.3} > 1",
                m.name, m.avg_mag_dev_mean_db
            ));
        }
        if m.mag_mean_abs_dev_db > 1.0 {
            f.push(format!(
                "{} meanAbs {:.3} > 1",
                m.name, m.mag_mean_abs_dev_db
            ));
        }
    }
    f
}

fn position_hf_meanabs(
    plants: &PlantSet,
    total: &TotalResponse,
    target: &TargetCurve,
    cfg: &DualRateConfig,
) -> Vec<f64> {
    let t = target.complex(cfg);
    let nhf = plants.n_hf_speakers;
    let mut out = Vec::new();
    for p in 0..plants.n_positions() {
        let mut s: f64 = 0.0;
        let mut n: f64 = 0.0;
        for i in 0..nhf {
            for (k, &f) in cfg.freqs().iter().enumerate() {
                if (250.0..=16000.0).contains(&f) {
                    let db = 20.0
                        * (total.total[p][i][k].norm().max(1e-12) / t[k].norm().max(1e-12)).log10();
                    s += db.abs();
                    n += 1.0;
                }
            }
        }
        out.push(s / n.max(1.0));
    }
    out
}

fn main() -> Result<()> {
    let cfg = DualRateConfig::default();
    let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
    let (plants, _) = synthetic_plants(&cfg, &SimSpec::default())?;
    let target = synthetic_target(&cfg);
    let weights = Weights::default_for(&cfg);
    let baseline = run_joint_calibration(
        &plants,
        &cfg,
        &xover,
        &target,
        &weights,
        &JointOptions::from_config(&cfg),
    )?;
    let bm = evaluate_system(&cfg, &plants, &baseline.total, &target);
    let bo = objective_from_total(&plants, &cfg, &target, &weights, &baseline.total);
    let opts = HfMatrixFirOptions {
        max_iterations: env_usize("MAXIT", 120),
        tolerance: env_f64("TOL", 1e-4),
        regularization: env_f64("REG", 1e-9),
        gain_penalty: env_f64("GAINP", 8.0),
        log_abs_weight: env_f64("LOG_ABS", 0.2),
    };
    let out = design_cross_speaker_hf_fir(
        &plants,
        &cfg,
        &xover,
        &target,
        &weights,
        &baseline.lf,
        &baseline.hf,
        &opts,
    )?;
    let fails = gate(&out.metrics);
    let bfails = gate(&bm);
    println!("matrix_fir schema=khaen-hf-matrix-fir-probe/v1 maxit={} tol={} reg={} gain_penalty={} log_abs={}", opts.max_iterations, opts.tolerance, opts.regularization, opts.gain_penalty, opts.log_abs_weight);
    println!(
        "baseline J={:.12} gate_pass={} failures={:?}",
        bo.j_total,
        bfails.is_empty(),
        bfails
    );
    println!(
        "candidate J={:.12} gate_pass={} failures={:?} iters={:?} conv={:?}",
        out.objective.j_total,
        fails.is_empty(),
        fails,
        out.iterations,
        out.converged
    );
    println!(
        "candidate gains max_all={:.4}dB cap_band={:.4}dB",
        out.max_gain_db_all, out.max_gain_db_cap_band
    );
    println!(
        "pos_hf_meanAbs base={:?}",
        position_hf_meanabs(&plants, &baseline.total, &target, &cfg)
            .iter()
            .map(|v| (v * 1000.0).round() / 1000.0)
            .collect::<Vec<_>>()
    );
    println!(
        "pos_hf_meanAbs cand={:?}",
        position_hf_meanabs(&plants, &out.total, &target, &cfg)
            .iter()
            .map(|v| (v * 1000.0).round() / 1000.0)
            .collect::<Vec<_>>()
    );
    let peaks: Vec<Vec<usize>> = out
        .filters
        .iter()
        .map(|by_in| {
            by_in
                .iter()
                .map(|f| {
                    f.iter()
                        .enumerate()
                        .fold((0usize, -1.0f64), |(bi, bv), (t, v)| {
                            if v.abs() > bv {
                                (t, v.abs())
                            } else {
                                (bi, bv)
                            }
                        })
                        .0
                })
                .collect()
        })
        .collect();
    let max_coeff: Vec<Vec<f64>> = out
        .filters
        .iter()
        .map(|by_in| {
            by_in
                .iter()
                .map(|f| f.iter().fold(0.0f64, |m, v| m.max(v.abs())))
                .collect()
        })
        .collect();
    println!("filter_peaks_by_input_speaker={:?}", peaks);
    let mut worst_pre96_db = f64::NEG_INFINITY;
    for (by_in, peaks_in) in out.filters.iter().zip(peaks.iter()) {
        for (f, p) in by_in.iter().zip(peaks_in.iter()) {
            let e_all: f64 = f.iter().map(|v| v * v).sum();
            let cut = p.saturating_sub(96);
            let e_pre: f64 = f[..cut].iter().map(|v| v * v).sum();
            let db = 10.0 * (e_pre / e_all.max(1e-30) + 1e-30).log10();
            worst_pre96_db = worst_pre96_db.max(db);
        }
    }
    println!(
        "worst_filter_coefficient_energy_before_peak_minus_96_samples_db={:.3}",
        worst_pre96_db
    );
    let val = serde_json::json!({
        "worst_filter_coefficient_energy_before_peak_minus_96_samples_db":worst_pre96_db,
        "schema":"khaen-hf-matrix-fir-probe/v1",
        "note":"合成研究原型；因果有限抽头但未约束共同主峰/2ms前振铃，不是ABI v3生产方案或Dirac合格",
        "config":{"nfft":cfg.nfft,"lf_taps":cfg.lf_taps,"hf_taps":cfg.hf_taps,"target_delay":cfg.target_delay},
        "options":{"max_iterations":opts.max_iterations,"tolerance":opts.tolerance,"regularization":opts.regularization,"gain_penalty":opts.gain_penalty,"log_abs_weight":opts.log_abs_weight},
        "baseline":{"objective":bo,"metrics":bm,"gate_failures":bfails},
        "candidate":{"objective":out.objective,"metrics":out.metrics,"gate_failures":fails,"max_gain_db_all":out.max_gain_db_all,"max_gain_db_cap_band":out.max_gain_db_cap_band,"iterations":out.iterations,"converged":out.converged,"filter_peaks_by_input_speaker":peaks,"max_abs_coefficient":max_coeff},
    });
    let path = std::env::var("OUT").unwrap_or_else(|_| "matrix-fir-probe.json".into());
    std::fs::write(&path, serde_json::to_string_pretty(&val)?)?;
    println!("wrote {path}");
    Ok(())
}
