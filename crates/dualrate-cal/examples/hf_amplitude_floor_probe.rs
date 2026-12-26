#![allow(clippy::needless_range_loop, clippy::manual_range_contains)]

use anyhow::Result;
use khaen_dualrate_cal::metrics::reference_position;
use khaen_dualrate_cal::model::{DualRateConfig, PlantSet, TargetCurve};
use khaen_dualrate_cal::sim::{synthetic_plants, synthetic_target, SimSpec};
fn weighted_median(v: &mut [(f64, f64)]) -> f64 {
    v.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
    let total: f64 = v.iter().map(|x| x.1).sum();
    let mut acc = 0.0;
    for (x, w) in v.iter() {
        acc += *w;
        if acc >= total * 0.5 {
            return *x;
        }
    }
    v.last().unwrap().0
}
fn floor_for(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    target: &TargetCurve,
    lo: f64,
    hi: f64,
) -> (f64, f64, Vec<f64>) {
    let pweights = plants.position_weights();
    let t = target.complex(cfg);
    let n_hf = plants.n_hf_speakers;
    let n_p = plants.n_positions();
    let mut sum_w: f64 = 0.0;
    let mut sum_dev: f64 = 0.0;
    let mut per_bin: Vec<f64> = Vec::new();
    for k in 0..cfg.bins() {
        let f = plants.freqs[k];
        if f < lo || f > hi {
            continue;
        }
        let mut bin_dev = 0.0;
        for i in 0..n_hf {
            let mut vals: Vec<(f64, f64)> = (0..n_p)
                .map(|p| {
                    let h = plants.positions[p].h[i][k].norm().max(1e-12);
                    let tm = t[k].norm().max(1e-12);
                    (-20.0 * (h / tm).log10(), pweights[p])
                })
                .collect();
            let med = weighted_median(&mut vals);
            let bin = vals.iter().map(|(x, w)| w * (x - med).abs()).sum::<f64>();
            bin_dev += bin;
            sum_dev += bin;
            sum_w += 1.0;
        }
        per_bin.push(bin_dev / n_hf as f64);
    }
    (sum_dev / sum_w.max(1.0), sum_w, per_bin)
}
fn main() -> Result<()> {
    let cfg = DualRateConfig::default();
    let (plants, _) = synthetic_plants(&cfg, &SimSpec::default())?;
    let target = synthetic_target(&cfg);
    let pweights = plants.position_weights();
    println!(
        "refp={} weights={:?} freqs_bins={}",
        reference_position(&plants),
        pweights,
        cfg.bins()
    );
    for (lo, hi) in [
        (250.0, 16000.0),
        (250.0, 500.0),
        (500.0, 1000.0),
        (1000.0, 2000.0),
        (2000.0, 4000.0),
        (4000.0, 8000.0),
        (8000.0, 16000.0),
    ] {
        let (m, n, _) = floor_for(&plants, &cfg, &target, lo, hi);
        println!(
            "band {:6}-{:<6} floor_mean_abs_db={:.4} bins={}",
            lo, hi, m, n
        );
    }
    let (m1, _, pb1) = floor_for(&plants, &cfg, &target, 250.0, 16000.0);
    let (m2, _, _) = floor_for(&plants, &cfg, &target, 500.0, 16000.0);
    println!(
        "floor_HF={:.4} floor_500plus={:.4} max_bin_floor={:.4}",
        m1,
        m2,
        pb1.iter().cloned().fold(0.0, f64::max)
    );
    for (s, pl) in plants.positions.iter().enumerate() {
        let mut ratios = Vec::new();
        for k in 0..cfg.bins() {
            let f = plants.freqs[k];
            if f >= 250.0 && f <= 16000.0 {
                ratios
                    .push(20.0 * (plants.positions[0].h[0][k].norm() / pl.h[0][k].norm()).log10());
            }
        }
        println!(
            "pos{} {} w={:.2} h0_vs_ref0_db mean={:.3}",
            s,
            pl.name,
            pl.weight,
            ratios.iter().sum::<f64>() / ratios.len() as f64
        );
    }
    Ok(())
}
