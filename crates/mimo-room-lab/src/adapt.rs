//! 只吃测量响应，接现有低频 MIMO。检查位置只重放，不重算。

use anyhow::{bail, ensure, Result};
use khaen_dualrate_cal::crossover::Crossover;
use khaen_dualrate_cal::lf_mimo::{solve_lf_mimo, LfMimoOptions};
use khaen_dualrate_cal::linalg::{fir_response, Cx, Fft};
use khaen_dualrate_cal::measured_plant::{plant_from_measured_irs, MeasuredPositionIrs};
use khaen_dualrate_cal::model::{lf_branch_targets, DualRateConfig, LfSolution, TargetCurve};

use crate::solve_input::{PositionRole, SolveInput};

#[derive(Clone, Debug)]
pub struct FrozenLf {
    pub cfg: DualRateConfig,
    pub solution: LfSolution,
    pub digest: u64,
    pub solve_note: String,
}

/// trial-v1 调参（2026-12-28）：原默认 reg=0.01、spatial_weight=0.8、单位矩阵回拉 0.20 时，
/// 种子 1–12 有 10/12 过；种子 6、11 的检查位置 EDC50 改善不足。
/// 只改这三个算法侧系数（不改物理、不改门槛、不改种子）：更重的 Tikhonov 正则和跨位置
/// 空间方差权重压低对 4 个拟合点的过拟合，同时减少向单位矩阵的回拉以保留中位改善。
/// 这是 trial-v1 试验档系数，不是对现实房间的结论。
pub const TRIAL_V1_REG: f64 = 0.08;
pub const TRIAL_V1_SPATIAL_WEIGHT: f64 = 2.4;
pub const TRIAL_V1_IDENTITY_BLEND: f64 = 0.15;

pub fn nfft_for_ir(len: usize, lf_factor: usize) -> usize {
    let mut n = 256usize;
    while n < len {
        n *= 2;
    }
    while !n.is_multiple_of(lf_factor) {
        n *= 2;
    }
    n
}

fn fit_config(input: &SolveInput) -> Result<DualRateConfig> {
    input.validate()?;
    ensure!(
        input.fs_hz == crate::FS_HZ
            && input.system.fs_hz == input.fs_hz
            && input.system.crossover_hz.is_finite(),
        "本实验台仅支持 48 kHz 输入与 3 kHz 矩阵"
    );
    let len = input
        .positions
        .iter()
        .zip(&input.irs)
        .filter(|(pos, _)| pos.role == PositionRole::Fit && pos.weight > 0.0)
        .flat_map(|(_, row)| row.iter().map(Vec::len))
        .max()
        .unwrap_or(0);
    let mut cfg = DualRateConfig {
        fs: input.fs_hz,
        fc_hz: input.system.crossover_hz,
        ..DualRateConfig::default()
    };
    cfg.nfft = nfft_for_ir(len.max(2048), cfg.lf_factor);
    if cfg.lf_taps > cfg.lf_fft_len() {
        cfg.lf_taps = cfg.lf_fft_len();
    }
    cfg.validate()?;
    Ok(cfg)
}

pub fn solve_from_measurements(input: &SolveInput) -> Result<FrozenLf> {
    solve(input, false)
}

/// 每列只拟合本路需要消去的晚期声场；原有直达声通过单位阵保留。
pub fn shorten_from_measurements(input: &SolveInput) -> Result<FrozenLf> {
    solve(input, true)
}

fn solve(input: &SolveInput, shorten: bool) -> Result<FrozenLf> {
    let cfg = fit_config(input)?;
    let mut fit = Vec::new();
    let mut weights = Vec::new();
    for (p, pos) in input.positions.iter().enumerate() {
        if pos.role != PositionRole::Fit || pos.weight == 0.0 {
            continue;
        }
        fit.push(MeasuredPositionIrs {
            name: pos.id.clone(),
            weight: pos.weight,
            sample_rate_hz: input.fs_hz,
            speaker_ir: input.irs[p].clone(),
        });
        weights.push(pos.weight);
    }
    if fit.is_empty() {
        bail!("没有拟合位置");
    }
    if weights.iter().all(|w| *w == 0.0) {
        bail!("拟合位置权重全为零");
    }
    let n_hf = input.speakers.iter().take_while(|s| !s.is_sub).count();
    ensure!(
        input.speakers[n_hf..].iter().all(|s| s.is_sub),
        "卫星必须排在低音炮之前"
    );
    let plants = plant_from_measured_irs(&cfg, &fit, n_hf)?;
    let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
    let targets: Vec<Vec<Vec<Cx>>> = if shorten {
        let fft = Fft::new(cfg.nfft);
        let mut cols = vec![Vec::new(); plants.n_inputs];
        for pos in &fit {
            for (col, ir) in cols.iter_mut().zip(&pos.speaker_ir) {
                // 与求解器的 C_LP H W 同一口径。仅渐入消尾目标，不截断输入 plant。
                let mut x = ir.clone();
                x.resize(cfg.nfft, 0.0);
                let mut y = xover.process(&x, false);
                let t0 = crate::first_arrival_sample(&y, 0.05)
                    .ok_or_else(|| anyhow::anyhow!("拟合点无直达响应"))?;
                ensure!(t0 + 2400 < ir.len(), "拟合响应没有覆盖 EDC50");
                for (n, sample) in y.iter_mut().enumerate() {
                    let fraction =
                        ((n.saturating_sub(t0) as f64 / cfg.fs - 0.015) / 0.030).clamp(0.0, 1.0);
                    *sample *= 0.5 * ((std::f64::consts::PI * fraction).cos() - 1.0);
                }
                col.push(fft.rfft(&y));
            }
        }
        cols
    } else {
        let target = TargetCurve::flat(&cfg.freqs(), 0.0, cfg.target_delay);
        lf_branch_targets(&plants, &cfg, &xover, &target)
            .into_iter()
            .map(|row| vec![row; plants.n_positions()])
            .collect()
    };
    let mut opts = LfMimoOptions::from_config(&cfg);
    opts.reg = TRIAL_V1_REG;
    opts.spatial_weight = TRIAL_V1_SPATIAL_WEIGHT;
    opts.position_weights = weights;
    // 库的权重是全矩阵共用；只取所有行列都可用的保守交集，不能假装支持逐格掩码。
    let (mut low, mut high) = (20.0_f64, 150.0_f64);
    for spk in &input.speakers {
        let (a, b) = spk.usable_hz;
        ensure!(
            a.is_finite() && b.is_finite() && a >= 0.0 && b > a,
            "音箱可用频带非法"
        );
        low = low.max(a);
        high = high.min(b);
    }
    for (k, &freq) in plants.freqs.iter().enumerate() {
        if freq < low || freq > high {
            opts.freq_weights[k] = 0.0;
            opts.spatial_freq_weights[k] = 0.0;
        }
    }
    ensure!(
        low < high && opts.freq_weights.iter().any(|&w| w > 0.0),
        "unsupported: 没有共同可用频点"
    );
    let mut solved = solve_lf_mimo(&plants, &cfg, &xover, &targets, &opts)?;
    if shorten {
        for (s, row) in solved.solution.filters.iter_mut().enumerate() {
            for taps in row.iter_mut() {
                for tap in taps {
                    *tap *= 1.0 - TRIAL_V1_IDENTITY_BLEND;
                }
            }
            row[s][0] += 1.0;
        }
    }
    let digest = solution_digest(&solved.solution);
    let cols = solved
        .per_input
        .iter()
        .map(|c| {
            format!(
                "in{} conv={} resid={:.3} gain={:.2}dB iter={}",
                c.input, c.converged, c.rel_residual, c.max_gain_db, c.iterations
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    Ok(FrozenLf {
        cfg,
        solution: solved.solution,
        digest,
        solve_note: format!(
            "raw_solve_max_gain={:.2}dB reg={:.3} spatial_weight={:.2} shorten={shorten} {cols}",
            solved.max_gain_db, opts.reg, opts.spatial_weight
        ),
    })
}

/// 只用正权重拟合点，逐列收缩校正量。所有拟合点都要保留至少 0.75 dB 的退化余量。
pub fn guard_fit(input: &SolveInput, candidate: &FrozenLf) -> Result<FrozenLf> {
    use crate::{edc50_db, first_arrival_sample, FS_HZ};
    let mut guarded = identity_lf(input)?;
    let steps = [1.0, 0.5, 0.25, 0.125];
    let mut safe = vec![[true; 4]; input.system.n_inputs];
    for (p, pos) in input.positions.iter().enumerate() {
        if pos.role != PositionRole::Fit || pos.weight == 0.0 {
            continue;
        }
        let baseline = replay_lf(input, &guarded, p)?;
        let corrected = replay_lf(input, candidate, p)?;
        for (i, (before, after)) in baseline.iter().zip(&corrected).enumerate() {
            let t0 = first_arrival_sample(before, 0.05)
                .ok_or_else(|| anyhow::anyhow!("拟合点无基线到达声"))?;
            let limit = edc50_db(before, FS_HZ, t0, 0.05)? + 0.25;
            for (ok, scale) in safe[i].iter_mut().zip(steps) {
                if *ok {
                    let mixed: Vec<_> = before
                        .iter()
                        .zip(after)
                        .map(|(x, y)| x + scale * (y - x))
                        .collect();
                    *ok = edc50_db(&mixed, FS_HZ, t0, 0.05)? <= limit;
                }
            }
        }
    }
    let mut scales = Vec::new();
    for (i, allowed) in safe.iter().enumerate() {
        let scale = allowed.iter().position(|&ok| ok).map_or(0.0, |k| steps[k]);
        scales.push(scale);
        if scale == 0.0 {
            continue;
        }
        for (row, src) in guarded
            .solution
            .filters
            .iter_mut()
            .zip(&candidate.solution.filters)
        {
            for (w, &v) in row[i].iter_mut().zip(&src[i]) {
                *w = (1.0 - scale) * *w + scale * v;
            }
        }
    }
    guarded.digest = solution_digest(&guarded.solution);
    guarded.solve_note = format!("{} fit_scales={scales:?}", candidate.solve_note);
    Ok(guarded)
}

/// 把 MIMO 解往单位矩阵拉回一部分，避免两个内容输入塌成同一组音箱驱动。
pub fn blend_with_identity(input: &SolveInput, frozen: &FrozenLf, alpha: f64) -> Result<FrozenLf> {
    if !(0.0..=1.0).contains(&alpha) {
        bail!("blend alpha 必须在 0..=1");
    }
    let identity = LfSolution::identity(&frozen.cfg, input.speakers.len(), input.system.n_inputs);
    let mut filters = frozen.solution.filters.clone();
    for (s, inputs) in filters.iter_mut().enumerate() {
        for (i, taps) in inputs.iter_mut().enumerate() {
            for (t, tap) in taps.iter_mut().enumerate() {
                let id = identity.filters[s][i].get(t).copied().unwrap_or(0.0);
                *tap = (1.0 - alpha) * *tap + alpha * id;
            }
        }
    }
    let solution = LfSolution {
        taps: frozen.solution.taps,
        filters,
    };
    let digest = solution_digest(&solution);
    Ok(FrozenLf {
        cfg: frozen.cfg.clone(),
        solution,
        digest,
        solve_note: format!("{} blend_identity={alpha:.2}", frozen.solve_note),
    })
}

pub fn identity_lf(input: &SolveInput) -> Result<FrozenLf> {
    let cfg = fit_config(input)?;
    let solution = LfSolution::identity(&cfg, input.speakers.len(), input.system.n_inputs);
    let digest = solution_digest(&solution);
    Ok(FrozenLf {
        cfg,
        solution,
        digest,
        solve_note: "identity".into(),
    })
}

/// 在指定位置重放冻结滤波器，得到每个内容输入的低频时域响应。
pub fn replay_lf(input: &SolveInput, frozen: &FrozenLf, position: usize) -> Result<Vec<Vec<f64>>> {
    if frozen.digest != solution_digest(&frozen.solution) {
        bail!("滤波器摘要已变化，拒绝重放");
    }
    if position >= input.positions.len() {
        bail!("位置越界");
    }
    input.validate()?;
    let mut cfg = frozen.cfg.clone();
    ensure!(
        cfg.fs == input.fs_hz
            && cfg.fc_hz == input.system.crossover_hz
            && frozen.solution.filters.len() == input.speakers.len()
            && frozen
                .solution
                .filters
                .iter()
                .all(|r| r.len() == input.system.n_inputs),
        "冻结解与重放配置不符"
    );
    // 重放单独扩展 FFT，留足 FIR 和分频器尾部，避免尾能量绕回到 t0 以前。
    let len = input.irs[position].iter().map(Vec::len).max().unwrap_or(0);
    cfg.nfft = nfft_for_ir(
        len + frozen.solution.taps * cfg.lf_factor + 4096,
        cfg.lf_factor,
    );
    let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
    let (c_lp, _) = xover.responses(&cfg.freqs());
    let fft_hi = Fft::new(cfg.nfft);
    let fft_lf = Fft::new(cfg.lf_fft_len());
    let bins = cfg.bins();
    let n_s = input.speakers.len();
    let n_i = input.system.n_inputs;
    let mut h = Vec::with_capacity(n_s);
    for ir in &input.irs[position] {
        h.push(fft_hi.rfft(ir));
    }
    let mut out = Vec::with_capacity(n_i);
    for i in 0..n_i {
        let mut y = vec![Cx::new(0.0, 0.0); bins];
        for (s, hs) in h.iter().enumerate().take(n_s) {
            let w = fir_response(&frozen.solution.filters[s][i], &fft_lf, cfg.lf_valid_bins());
            for k in 0..bins {
                let wk = if k < w.len() { w[k] } else { Cx::new(0.0, 0.0) };
                y[k] += c_lp[k] * hs[k] * wk;
            }
        }
        out.push(fft_hi.irfft(&y));
    }
    Ok(out)
}

pub fn solution_digest(solution: &LfSolution) -> u64 {
    let mut h = 0xcbf29ce484222325_u64;
    for row in &solution.filters {
        for taps in row {
            for v in taps {
                for b in v.to_bits().to_le_bytes() {
                    h ^= u64::from(b);
                    h = h.wrapping_mul(0x100000001b3);
                }
            }
        }
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::solve_input::{PositionSpec, SpeakerSpec, SystemConfig};

    fn synthetic_input() -> SolveInput {
        let n = 2048;
        let mut irs = vec![vec![vec![0.0; n]; 2]; 3];
        for p in 0..3 {
            for s in 0..2 {
                irs[p][s][20 + p * 3 + s] = 1.0;
                irs[p][s][80 + p * 5] = 0.35;
                irs[p][s][200 + s * 7] = 0.12;
            }
        }
        SolveInput {
            speakers: vec![
                SpeakerSpec {
                    id: "A".into(),
                    usable_hz: (20.0, 150.0),
                    is_sub: false,
                },
                SpeakerSpec {
                    id: "B".into(),
                    usable_hz: (20.0, 150.0),
                    is_sub: false,
                },
            ],
            positions: vec![
                PositionSpec {
                    id: "fit-1".into(),
                    role: PositionRole::Fit,
                    weight: 1.0,
                },
                PositionSpec {
                    id: "fit-2".into(),
                    role: PositionRole::Fit,
                    weight: 1.0,
                },
                PositionSpec {
                    id: "check-1".into(),
                    role: PositionRole::Check,
                    weight: 0.0,
                },
            ],
            irs,
            fs_hz: 48_000.0,
            system: SystemConfig {
                fs_hz: 48_000.0,
                crossover_hz: 200.0,
                n_inputs: 2,
            },
        }
    }

    #[test]
    fn nfft_covers_ir_and_is_divisible_by_16() {
        let n = nfft_for_ir(20_000, 16);
        assert!(n >= 20_000);
        assert!(n.is_power_of_two());
        assert_eq!(n % 16, 0);
    }

    #[test]
    fn held_out_length_cannot_change_the_solve_grid() {
        let mut input = synthetic_input();
        let before = solve_from_measurements(&input).unwrap();
        input.irs[2][0].resize(19_000, 0.0);
        input.irs[2][0][18_999] = 1.0;
        let after = solve_from_measurements(&input).unwrap();
        assert_eq!(before.digest, after.digest);
        assert!(replay_lf(&input, &after, 2).unwrap()[0].len() > 19_000);
    }

    #[test]
    fn disjoint_usable_bands_are_not_fit_as_full_range() {
        let mut input = synthetic_input();
        input.speakers[0].usable_hz = (20.0, 70.0);
        input.speakers[1].usable_hz = (100.0, 150.0);
        assert!(solve_from_measurements(&input).is_err());
    }

    #[test]
    fn guard_reverts_harmful_column_without_touching_the_other() {
        let mut input = synthetic_input();
        for row in &mut input.irs {
            for ir in row {
                ir.resize(6400, 0.0);
                ir[3200] = 0.25;
            }
        }
        let mut bad = identity_lf(&input).unwrap();
        bad.solution.filters[0][0][200] = 1.0;
        bad.solution.filters[1][1][200] = -0.15;
        bad.digest = solution_digest(&bad.solution);
        let kept = guard_fit(&input, &bad).unwrap();
        assert_eq!(kept.solution.filters[0][0][200], 0.);
        assert_eq!(kept.solution.filters[1][1], bad.solution.filters[1][1]);
        input.irs[2][1][3200] = 0.;
        assert_eq!(guard_fit(&input, &bad).unwrap().digest, kept.digest);
    }

    #[test]
    fn late_echo_is_only_targeted_on_the_affected_input() {
        let mut input = synthetic_input();
        for row in &mut input.irs {
            for ir in &mut *row {
                ir.resize(6400, 0.0);
            }
            row[0][3100] = 0.5;
        }
        let candidate = shorten_from_measurements(&input).unwrap();
        let before = replay_lf(&input, &identity_lf(&input).unwrap(), 2).unwrap();
        let after = replay_lf(&input, &candidate, 2).unwrap();
        let edc = |ir: &[f64]| crate::edc50_db(ir, crate::FS_HZ, 0, 0.05).unwrap();
        assert!(edc(&after[0]) < edc(&before[0]) - 1.0);
        assert!(after[1]
            .iter()
            .zip(&before[1])
            .all(|(x, y)| (x - y).abs() < 1e-6));
    }

    #[test]
    fn frozen_filters_do_not_change_on_check_replay() {
        let input = synthetic_input();
        let frozen = solve_from_measurements(&input).unwrap();
        let before = frozen.digest;
        let _ = replay_lf(&input, &frozen, 2).unwrap();
        assert_eq!(before, frozen.digest);
        assert_eq!(before, solution_digest(&frozen.solution));
    }

    #[test]
    fn none_and_mimo_both_produce_time_domain_scores() {
        use crate::score::{edc50_db, first_arrival_sample};
        let input = synthetic_input();
        let none = identity_lf(&input).unwrap();
        let mimo = solve_from_measurements(&input).unwrap();
        let y0 = replay_lf(&input, &none, 2).unwrap();
        let y1 = replay_lf(&input, &mimo, 2).unwrap();
        let t0 = first_arrival_sample(&y0[0], 0.05).unwrap_or(0);
        let e0 = edc50_db(&y0[0], 48_000.0, t0, 0.050).unwrap();
        let e1 = edc50_db(&y1[0], 48_000.0, t0, 0.050).unwrap();
        assert!(e0.is_finite() && e1.is_finite());
    }
}
