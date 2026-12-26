//! 被选单点预算解的离线时域核对：真实 `RationalResampler`/LR4/FIR/plant 卷积。
//!
//! 固定单点合成夹具：总预算 60 ms、其他阶段 20 ms、D_sys=960、HF taps=1024、
//! 峰前保护窗 96 samples=2 ms（仅内部门径）。核对实际 48 kHz 时域输出主峰是否等于
//! `D_sys + 重采样侧延迟 255`，并量测主峰前 96 samples 的幅度/能量；不连接真机，
//! 也不是 Dirac 认证。
use anyhow::{ensure, Result};
use khaen_core::kernels::resample::RationalResampler;
use khaen_dualrate_cal::crossover::Crossover;
use khaen_dualrate_cal::joint::JointOptions;
use khaen_dualrate_cal::linalg::{Cx, Fft};
use khaen_dualrate_cal::model::{DualRateConfig, Weights};
use khaen_dualrate_cal::sim::{synthetic_plants, synthetic_target, SimSpec};
use khaen_dualrate_cal::system_budget::SystemHfOptions;
use khaen_dualrate_cal::system_budget_search::{search_system_budget, SystemBudgetSearchOptions};

fn down(x: &[f64], factor: usize, taps: usize, cutoff: f64) -> Vec<f64> {
    let xf: Vec<f32> = x.iter().map(|v| *v as f32).collect();
    let mut r = RationalResampler::new(factor as u32, 1, taps, cutoff).unwrap();
    let n = r.output_len_for(xf.len());
    let mut out = vec![0.0f32; n];
    let got = r.process(&xf, &mut out);
    out.truncate(got);
    out.iter().map(|v| *v as f64).collect()
}
fn up(x: &[f64], factor: usize, taps: usize, cutoff: f64) -> Vec<f64> {
    let xf: Vec<f32> = x.iter().map(|v| *v as f32).collect();
    let mut r = RationalResampler::new(1, factor as u32, taps, cutoff).unwrap();
    let n = r.output_len_for(xf.len());
    let mut out = vec![0.0f32; n];
    let got = r.process(&xf, &mut out);
    out.truncate(got);
    out.iter().map(|v| *v as f64).collect()
}
fn fft_conv(a: &[f64], b: &[f64]) -> Vec<f64> {
    let need = a.len() + b.len().saturating_sub(1);
    let mut n = 1usize;
    while n < need {
        n <<= 1;
    }
    let fft = Fft::new(n);
    let mut ab = vec![Cx::new(0.0, 0.0); n];
    let mut bb = vec![Cx::new(0.0, 0.0); n];
    for (i, v) in a.iter().enumerate() {
        ab[i].re = *v;
    }
    for (i, v) in b.iter().enumerate() {
        bb[i].re = *v;
    }
    fft.forward(&mut ab);
    fft.forward(&mut bb);
    for i in 0..n {
        ab[i] *= bb[i];
    }
    fft.inverse(&mut ab);
    ab.into_iter().map(|v| v.re).collect()
}
fn add_into(dst: &mut Vec<f64>, src: &[f64]) {
    if dst.len() < src.len() {
        dst.resize(src.len(), 0.0);
    }
    for (i, v) in src.iter().enumerate() {
        dst[i] += *v;
    }
}
fn irfft_half(half: &[Cx], n: usize) -> Vec<f64> {
    Fft::new(n).irfft(half)
}
fn simulate(
    cfg: &DualRateConfig,
    xover: &Crossover,
    plants: &khaen_dualrate_cal::model::PlantSet,
    lf: &khaen_dualrate_cal::model::LfSolution,
    hf: &khaen_dualrate_cal::model::HfSolution,
    p: usize,
    i: usize,
) -> (Vec<f64>, Vec<f64>, Vec<f64>) {
    let f = cfg.lf_factor;
    let taps = cfg.resampler_taps_per_phase;
    let cutoff = cfg.resampler_cutoff_norm;
    let mut x = vec![0.0f64; 1usize << 15];
    x[0] = 1.0;
    let n_s = plants.n_speakers;
    let lp = xover.process(&x, false);
    let low = down(&lp, f, taps, cutoff);
    let mut lf_out: Vec<f64> = Vec::new();
    for s in 0..n_s {
        let w_low = fft_conv(&low, &lf.filters[s][i]);
        let u = up(&w_low, f, taps, cutoff);
        let h_ir = irfft_half(&plants.positions[p].h[s], cfg.nfft);
        let y = fft_conv(&u, &h_ir);
        add_into(&mut lf_out, &y);
    }
    let hf_sig = fft_conv(&hf.fir[i], &x);
    let hp = xover.process(&hf_sig, true);
    let side = taps * f - 1;
    let mut delayed = vec![0.0f64; side];
    delayed.extend(hp);
    let h_ir_i = irfft_half(&plants.positions[p].h[i], cfg.nfft);
    let hf_out = fft_conv(&delayed, &h_ir_i);
    let mut total = lf_out.clone();
    add_into(&mut total, &hf_out);
    (total, lf_out, hf_out)
}
fn peak(y: &[f64]) -> usize {
    y.iter()
        .enumerate()
        .max_by(|a, b| a.1.abs().partial_cmp(&b.1.abs()).unwrap())
        .map(|(i, _)| i)
        .unwrap_or(0)
}
fn pre_ratio_db(y: &[f64], peak_i: usize, window: usize) -> f64 {
    let cut = peak_i.saturating_sub(window);
    let pre: f64 = y[..cut].iter().map(|v| v * v).sum();
    let tot: f64 = y.iter().map(|v| v * v).sum();
    10.0 * (pre / tot.max(1e-300)).log10()
}
fn main() -> Result<()> {
    let cfg = DualRateConfig::default();
    let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
    let (plants, _) = synthetic_plants(
        &cfg,
        &SimSpec {
            n_positions: 1,
            ..SimSpec::default()
        },
    )?;
    let target = synthetic_target(&cfg);
    let weights = Weights::default_for(&cfg);
    let mut jo = JointOptions::from_config(&cfg);
    jo.joint_rounds = 2;
    let hfo = SystemHfOptions {
        max_iterations: 300,
        pre_window_samples: 96,
        log_abs_weight: 0.2,
        ..SystemHfOptions::default()
    };
    let opts = SystemBudgetSearchOptions {
        total_delay_ms: 60.0,
        other_stages_delay_ms: 20.0,
        candidate_system_delays_samples: vec![960],
        candidate_hf_taps: vec![1024],
        pre_window_samples: 96,
        max_outer_rounds: 4,
    };
    let out = search_system_budget(&plants, &cfg, &xover, &target, &weights, &jo, &hfo, &opts)?;
    let sel = out.selected().expect("selected");
    let lf = sel.chosen_lf().expect("chosen lf");
    let hf = sel.chosen_hf().expect("chosen hf");
    let cand = &out.candidates[out.selected_index.unwrap()];
    println!(
        "chosen_index={} D={} taps={} chosencfg_target={} hf_len={} lf_len={}",
        out.selected_index.unwrap(),
        cand.system_delay_samples,
        cand.hf_taps,
        cand.config.target_delay,
        hf.fir[0].len(),
        lf.filters[0][0].len()
    );
    let side = cfg.resampler_taps_per_phase * cfg.lf_factor - 1;
    let expected = cand.system_delay_samples + side;
    let mut worst_pre_peak_db = f64::NEG_INFINITY;
    let mut worst_pre_energy_db = f64::NEG_INFINITY;
    for i in 0..plants.n_hf_speakers {
        let (y, ly, hy) = simulate(&cfg, &xover, &plants, lf, hf, 0, i);
        let (py, ply, phy) = (peak(&y), peak(&ly), peak(&hy));
        let pre = pre_ratio_db(&y, py, 96);
        let pre2 = 10.0
            * ((y[..py.saturating_sub(96)]
                .iter()
                .map(|v| v * v)
                .sum::<f64>())
                / y.iter().map(|v| v * v).sum::<f64>().max(1e-300))
            .log10();
        let rms = (y.iter().map(|v| v * v).sum::<f64>() / y.len() as f64).sqrt();
        let (pi, pm) = y[..py.saturating_sub(96)].iter().enumerate().fold(
            (0usize, 0.0f64),
            |(bi, bv), (t, v)| if v.abs() > bv { (t, v.abs()) } else { (bi, bv) },
        );
        let pre_peak_db = 20.0 * (pm / y[py].abs().max(1e-300)).log10();
        ensure!(
            py == expected,
            "声道 {i}: 时域主峰 {py} != 声明总延迟 {expected}"
        );
        ensure!(
            pre_peak_db <= -40.0,
            "声道 {i}: 2ms 峰前最大幅度 {pre_peak_db:.2} dB > -40 dB"
        );
        worst_pre_peak_db = worst_pre_peak_db.max(pre_peak_db);
        worst_pre_energy_db = worst_pre_energy_db.max(pre);
        println!("i={} len={} totalPeak={} expect={} delta={} lfPeak={} lfDelta={} hfPeak={} hfDelta={} pre96_energy_dB={:.2} pre2ms_energy_dB={:.2} pre2ms_max_dB={:.2} at={} peakMag={:.3} totalRms={:.3e}", i, y.len(), py, expected, py as i64 - expected as i64, ply, ply as i64 - expected as i64, phy, phy as i64 - expected as i64, pre, pre2, pre_peak_db, pi, y[py].abs(), rms);
    }
    println!("summary worst_pre2ms_peak_dB={worst_pre_peak_db:.2} worst_pre2ms_energy_dB={worst_pre_energy_db:.2}");
    Ok(())
}
