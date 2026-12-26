use anyhow::Result;
use khaen_dualrate_cal::crossover::Crossover;
use khaen_dualrate_cal::joint::{objective_from_total, run_joint_calibration, JointOptions};
use khaen_dualrate_cal::metrics::evaluate_system;
use khaen_dualrate_cal::model::{DualRateConfig, Weights};
use khaen_dualrate_cal::sim::{synthetic_plants, synthetic_target, SimSpec};
use khaen_dualrate_cal::system_budget::{optimize_system_hf_lf_alternating, SystemHfOptions};

fn main() -> Result<()> {
    let cfg = DualRateConfig::default();
    let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
    let (plants, _) = synthetic_plants(&cfg, &SimSpec::default())?;
    let target = synthetic_target(&cfg);
    let weights = Weights::default_for(&cfg);
    let joint_opts = JointOptions::from_config(&cfg);
    let joint = run_joint_calibration(&plants, &cfg, &xover, &target, &weights, &joint_opts)?;
    let base_metrics = evaluate_system(&cfg, &plants, &joint.total, &target);
    let base_obj = objective_from_total(&plants, &cfg, &target, &weights, &joint.total);
    println!(
        "BASE_J={} HF_RMS={} LF_RMS={} X_RMS={} FULL_RMS={}",
        base_obj.j_total,
        base_metrics[2].rms_complex_err_db,
        base_metrics[0].rms_complex_err_db,
        base_metrics[1].rms_complex_err_db,
        base_metrics[3].rms_complex_err_db
    );
    for (name, x) in [
        ("LF", &base_metrics[0]),
        ("X", &base_metrics[1]),
        ("HF", &base_metrics[2]),
        ("Full", &base_metrics[3]),
    ] {
        println!(
            "BASE {name} rms={:.3} avgmag={:.3} meanabs={:.3} phase={:.2}",
            x.rms_complex_err_db, x.avg_mag_dev_mean_db, x.mag_mean_abs_dev_db, x.phase_rms_err_deg
        );
    }
    let mut hf_opts = SystemHfOptions::default();
    let envu = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<usize>().ok());
    let envf = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<f64>().ok());
    if let Some(v) = envu("ITERS") {
        hf_opts.max_iterations = v;
    }
    if let Some(v) = envu("PRE") {
        hf_opts.pre_window_samples = v;
    }
    if let Some(v) = envf("REG") {
        hf_opts.regularization = v;
    }
    if let Some(v) = envf("GP") {
        hf_opts.gain_penalty = v;
    }
    if let Some(v) = envf("TOL") {
        hf_opts.tolerance = v;
    }
    if let Some(v) = envf("LOG") {
        hf_opts.log_mag_weight = v;
    }
    if let Some(v) = envf("MAGDISP") {
        hf_opts.mag_dispersion_weight = v;
    }
    let rounds = envu("ROUNDS").unwrap_or(3);
    let mut lj = joint_opts.clone();
    if let Some(v) = envu("JROUNDS") {
        lj.joint_rounds = v;
    }
    if let Some(v) = envu("LFITER") {
        lj.lf_max_iterations = v;
    }
    let out = optimize_system_hf_lf_alternating(
        &plants, &cfg, &xover, &target, &weights, &joint.lf, &joint.hf, &hf_opts, &lj, rounds,
    )?;
    let m = evaluate_system(&cfg, &plants, &out.total, &target);
    println!(
        "ALT_J={} imp={} HF_RMS={} LF_RMS={} X_RMS={} FULL_RMS={}",
        out.objective.j_total,
        out.improved(),
        m[2].rms_complex_err_db,
        m[0].rms_complex_err_db,
        m[1].rms_complex_err_db,
        m[3].rms_complex_err_db
    );
    println!(
        "rounds={} hfu={} lfu={} hist={:?}",
        out.rounds, out.hf_updates, out.lf_updates, out.objective_history
    );
    for (name, x) in [("LF", &m[0]), ("X", &m[1]), ("HF", &m[2]), ("Full", &m[3])] {
        println!(
            "{name} rms={:.3} avgmag={:.3} meanabs={:.3} phase={:.2} maxgd={:.2}",
            x.rms_complex_err_db,
            x.avg_mag_dev_mean_db,
            x.mag_mean_abs_dev_db,
            x.phase_rms_err_deg,
            x.max_group_delay_ms
        );
    }
    for p in 0..plants.positions.len() {
        let mut sum = 0.0;
        let mut max = 0.0f64;
        let mut cnt = 0usize;
        let mut bad = 0usize;
        for k in 0..cfg.bins() {
            let f = cfg.freqs()[k];
            if f < 250.0 || f > 16000.0 {
                continue;
            }
            let t = target.complex(&cfg)[k].norm().max(1e-12);
            for i in 0..plants.n_hf_speakers {
                let y = out.total.total[p][i][k].norm().max(1e-12);
                let d = (20.0 * (y / t).log10()).abs();
                sum += d;
                cnt += 1;
                if d > max {
                    max = d;
                }
                if d > 1.0 {
                    bad += 1;
                }
            }
        }
        println!(
            "POS {p} hf_meanabs={:.3} max={:.3} frac_gt1={:.3}",
            sum / cnt as f64,
            max,
            bad as f64 / cnt as f64
        );
    }
    Ok(())
}
