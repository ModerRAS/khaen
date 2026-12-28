//! 开发用实验探针：缓存 12 个种子的 SolveInput，快速试算法侧选项。
//! 不参与发布件，不接设备。

#![allow(clippy::type_complexity)]

use std::fs::{self, File};
use std::io::BufWriter;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use khaen_dualrate_cal::crossover::Crossover;
use khaen_dualrate_cal::lf_mimo::{solve_lf_mimo, LfMimoOptions};
use khaen_dualrate_cal::linalg::Cx;
use khaen_dualrate_cal::measured_plant::{plant_from_measured_irs, MeasuredPositionIrs};
use khaen_dualrate_cal::model::{lf_branch_targets, DualRateConfig, LfSolution, TargetCurve};
use khaen_mimo_room_lab::adapt::{identity_lf, nfft_for_ir, replay_lf, solution_digest, FrozenLf};
use khaen_mimo_room_lab::scene::{random_scene, render_solve_input};
use khaen_mimo_room_lab::score::{edc50_db, first_arrival_sample, improvement_g};
use khaen_mimo_room_lab::solve_input::{PositionRole, SolveInput};
use khaen_mimo_room_lab::FS_HZ;

const SEEDS: [u64; 12] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
const HOLDOUT: [u64; 12] = [13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24];
const TEST3: [u64; 12] = [25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36];

fn cache_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/mimo-room-lab/cache")
}

fn cache_path(seed: u64) -> PathBuf {
    cache_dir().join(format!("seed{seed}.json"))
}

fn load_input(seed: u64) -> Result<SolveInput> {
    let path = cache_path(seed);
    let f = File::open(&path).with_context(|| format!("缺缓存 {}，先跑 cache", path.display()))?;
    let input: SolveInput = serde_json::from_reader(std::io::BufReader::new(f))?;
    input.validate()?;
    Ok(input)
}

fn cmd_cache_for(seeds: &[u64]) -> Result<()> {
    fs::create_dir_all(cache_dir())?;
    let t0 = Instant::now();
    let results = std::thread::scope(|s| {
        let handles: Vec<_> = seeds
            .iter()
            .map(|&seed| {
                s.spawn(move || -> Result<(u64, f64)> {
                    let path = cache_path(seed);
                    if path.exists() {
                        return Ok((seed, 0.0));
                    }
                    let start = Instant::now();
                    let scene = random_scene(seed);
                    let input = render_solve_input(&scene, 0.18)?;
                    input.validate()?;
                    let tmp = path.with_extension("json.tmp");
                    let w = BufWriter::new(File::create(&tmp)?);
                    serde_json::to_writer(w, &input)?;
                    fs::rename(&tmp, &path)?;
                    Ok((seed, start.elapsed().as_secs_f64()))
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect::<Vec<_>>()
    });
    for r in results {
        let (seed, secs) = r?;
        println!("seed {seed}: {secs:.1}s");
    }
    println!("cache total {:.1}s", t0.elapsed().as_secs_f64());
    Ok(())
}

#[derive(Clone, Debug)]
struct Variant {
    alpha: f64,
    reg: Option<f64>,
    spatial_weight: Option<f64>,
    target_delay: Option<usize>,
    max_gain_db: Option<f64>,
}

impl Default for Variant {
    fn default() -> Self {
        Self {
            alpha: 0.20,
            reg: None,
            spatial_weight: None,
            target_delay: None,
            max_gain_db: None,
        }
    }
}

fn solve_variant(input: &SolveInput, v: &Variant) -> Result<FrozenLf> {
    input.validate()?;
    if input.system.n_inputs != input.speakers.len() {
        bail!("非方阵对照标为 unsupported");
    }
    let mut cfg = DualRateConfig {
        fs: input.fs_hz,
        fc_hz: input.system.crossover_hz,
        ..DualRateConfig::default()
    };
    cfg.nfft = nfft_for_ir(input.max_ir_len(), cfg.lf_factor);
    if cfg.lf_taps > cfg.lf_fft_len() {
        cfg.lf_taps = cfg.lf_fft_len();
    }
    if let Some(d) = v.target_delay {
        cfg.target_delay = d;
    }
    cfg.validate()?;
    let mut fit = Vec::new();
    let mut weights = Vec::new();
    for (p, pos) in input.positions.iter().enumerate() {
        if pos.role != PositionRole::Fit {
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
    let n_hf = input.speakers.iter().filter(|s| !s.is_sub).count().max(1);
    let plants = plant_from_measured_irs(&cfg, &fit, n_hf.min(input.speakers.len()))?;
    let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
    let target = TargetCurve::flat(&cfg.freqs(), 0.0, cfg.target_delay);
    let branch = lf_branch_targets(&plants, &cfg, &xover, &target);
    let n_p = plants.n_positions();
    let targets: Vec<Vec<Vec<Cx>>> = branch.iter().map(|row| vec![row.clone(); n_p]).collect();
    let mut opts = LfMimoOptions::from_config(&cfg);
    opts.position_weights = weights;
    if let Some(r) = v.reg {
        opts.reg = r;
    }
    if let Some(s) = v.spatial_weight {
        opts.spatial_weight = s;
    }
    if let Some(g) = v.max_gain_db {
        opts.max_gain_db = g;
    }
    let solved = solve_lf_mimo(&plants, &cfg, &xover, &targets, &opts)?;
    let mut filters = solved.solution.filters.clone();
    if v.alpha > 0.0 {
        let identity = LfSolution::identity(&cfg, input.speakers.len(), input.system.n_inputs);
        for (s, inputs) in filters.iter_mut().enumerate() {
            for (i, taps) in inputs.iter_mut().enumerate() {
                for (t, tap) in taps.iter_mut().enumerate() {
                    let id = identity.filters[s][i].get(t).copied().unwrap_or(0.0);
                    *tap = (1.0 - v.alpha) * *tap + v.alpha * id;
                }
            }
        }
    }
    let solution = LfSolution {
        taps: solved.solution.taps,
        filters,
    };
    let digest = solution_digest(&solution);
    Ok(FrozenLf {
        cfg,
        solution,
        digest,
        solve_note: String::new(),
    })
}

struct SeedScore {
    seed: u64,
    median: f64,
    worst: f64,
    pass: bool,
    per: Vec<f64>,
}

fn score_seed(seed: u64, input: &SolveInput, v: &Variant) -> Result<SeedScore> {
    let none = identity_lf(input)?;
    let cand = solve_variant(input, v)?;
    let mut gs = Vec::new();
    for (p, pos) in input.positions.iter().enumerate() {
        if pos.role != PositionRole::Check {
            continue;
        }
        let y0 = replay_lf(input, &none, p)?;
        let y1 = replay_lf(input, &cand, p)?;
        for i in 0..y0.len() {
            let t0 = first_arrival_sample(&y0[i], 0.05)
                .unwrap_or(0)
                .min(y0[i].len().saturating_sub(1));
            let e0 = edc50_db(&y0[i], FS_HZ, t0, 0.050)?;
            let e1 = edc50_db(&y1[i], FS_HZ, t0, 0.050)?;
            gs.push(improvement_g(e0, e1));
        }
    }
    if gs.is_empty() {
        bail!("seed {seed} 没有检查位置");
    }
    let mut sorted = gs.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let median = if sorted.len() % 2 == 1 {
        sorted[sorted.len() / 2]
    } else {
        0.5 * (sorted[sorted.len() / 2 - 1] + sorted[sorted.len() / 2])
    };
    let worst = sorted[0];
    Ok(SeedScore {
        seed,
        median,
        worst,
        pass: median >= 1.0 && worst >= -1.0,
        per: gs,
    })
}

fn eval_loaded(inputs: &[(u64, SolveInput)], v: &Variant) -> Result<Vec<SeedScore>> {
    let results = std::thread::scope(|scope| {
        let handles: Vec<_> = inputs
            .iter()
            .map(|(seed, input)| scope.spawn(move || score_seed(*seed, input, v)))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect::<Vec<Result<SeedScore>>>()
    });
    results.into_iter().collect()
}

fn load_set(seeds: &[u64]) -> Result<Vec<(u64, SolveInput)>> {
    seeds.iter().map(|&s| Ok((s, load_input(s)?))).collect()
}

fn eval_all_for(seeds: &[u64], v: &Variant) -> Result<Vec<SeedScore>> {
    let inputs = load_set(seeds)?;
    eval_loaded(&inputs, v)
}

fn eval_all(v: &Variant) -> Result<Vec<SeedScore>> {
    eval_all_for(&SEEDS, v)
}

fn print_scores(v: &Variant, scores: &[SeedScore], per: bool) {
    let pass = scores.iter().filter(|s| s.pass).count();
    let fails: Vec<String> = scores
        .iter()
        .filter(|s| !s.pass)
        .map(|s| format!("{}:{:.2}/{:.2}", s.seed, s.median, s.worst))
        .collect();
    println!(
        "alpha={:.3} reg={:?} spatial={:?} delay={:?} gain={:?} => pass {}/{}",
        v.alpha,
        v.reg,
        v.spatial_weight,
        v.target_delay,
        v.max_gain_db,
        pass,
        scores.len()
    );
    println!("fails: {}", fails.join(" "));
    if per {
        for s in scores {
            println!(
                "  seed {:2} {} median={:6.2} worst={:6.2} [{}]",
                s.seed,
                if s.pass { "PASS" } else { "FAIL" },
                s.median,
                s.worst,
                s.per
                    .iter()
                    .map(|g| format!("{g:.2}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }
}

fn subset_fit_holdout(input: &SolveInput, held: usize) -> SolveInput {
    let mut positions = Vec::new();
    let mut irs = Vec::new();
    for (p, pos) in input.positions.iter().enumerate() {
        if pos.role == PositionRole::Fit && p != held {
            positions.push(pos.clone());
            irs.push(input.irs[p].clone());
        }
    }
    positions.push(khaen_mimo_room_lab::solve_input::PositionSpec {
        id: format!("{}-heldout", input.positions[held].id),
        role: PositionRole::Check,
        weight: 0.0,
    });
    irs.push(input.irs[held].clone());
    SolveInput {
        speakers: input.speakers.clone(),
        positions,
        irs,
        fs_hz: input.fs_hz,
        system: input.system.clone(),
    }
}

fn gains_at(
    input: &SolveInput,
    none: &FrozenLf,
    cand: &FrozenLf,
    indices: &[usize],
) -> Result<Vec<f64>> {
    let mut gs = Vec::new();
    for &p in indices {
        let y0 = replay_lf(input, none, p)?;
        let y1 = replay_lf(input, cand, p)?;
        for i in 0..y0.len() {
            let t0 = first_arrival_sample(&y0[i], 0.05)
                .unwrap_or(0)
                .min(y0[i].len().saturating_sub(1));
            let e0 = edc50_db(&y0[i], FS_HZ, t0, 0.050)?;
            let e1 = edc50_db(&y1[i], FS_HZ, t0, 0.050)?;
            gs.push(improvement_g(e0, e1));
        }
    }
    Ok(gs)
}

fn median_worst(gs: &[f64]) -> (f64, f64) {
    let mut s = gs.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let median = if s.len() % 2 == 1 {
        s[s.len() / 2]
    } else {
        0.5 * (s[s.len() / 2 - 1] + s[s.len() / 2])
    };
    (median, s[0])
}

/// LOO: 在 4 个 fit 位置里留一，只用剩下三个求解；用留出的位置评价候选 alpha。
fn loo_choose_alpha(
    input: &SolveInput,
    alphas: &[f64],
    pick: &str,
) -> Result<(f64, Vec<(f64, f64, f64)>)> {
    let fit_idx: Vec<usize> = input
        .positions
        .iter()
        .enumerate()
        .filter(|(_, p)| p.role == PositionRole::Fit)
        .map(|(i, _)| i)
        .collect();
    let mut stats = Vec::new();
    for &a in alphas {
        let mut gs_loo = Vec::new();
        for &held in &fit_idx {
            let sub = subset_fit_holdout(input, held);
            let none = identity_lf(&sub)?;
            let cand = solve_variant(
                &sub,
                &Variant {
                    alpha: a,
                    ..Variant::default()
                },
            )?;
            let last = sub.positions.len() - 1;
            gs_loo.extend(gains_at(&sub, &none, &cand, &[last])?);
        }
        let (m, w) = median_worst(&gs_loo);
        stats.push((a, m, w));
    }
    let chosen = stats
        .iter()
        .max_by(|x, y| {
            let sx = match pick {
                "worst" => x.2,
                "mean" => 0.5 * (x.1 + x.2),
                _ => x.1,
            };
            let sy = match pick {
                "worst" => y.2,
                "mean" => 0.5 * (y.1 + y.2),
                _ => y.1,
            };
            sx.partial_cmp(&sy).unwrap()
        })
        .unwrap()
        .0;
    Ok((chosen, stats))
}

fn loo_eval(holdout: bool, pick: &str) -> Result<()> {
    let seeds: &[u64] = if holdout { &HOLDOUT } else { &SEEDS };
    let alphas = [0.05, 0.1, 0.15, 0.2, 0.25, 0.3, 0.35, 0.5, 0.7, 1.0];
    let inputs: Vec<(u64, SolveInput)> = seeds
        .iter()
        .map(|&s| Ok((s, load_input(s)?)))
        .collect::<Result<_>>()?;
    let results = std::thread::scope(|scope| {
        let handles: Vec<_> = inputs
            .iter()
            .map(|(seed, input)| {
                scope.spawn(
                    move || -> Result<(u64, f64, f64, f64, Vec<(f64, f64, f64)>)> {
                        let (chosen, stats) = loo_choose_alpha(input, &alphas, pick)?;
                        let none = identity_lf(input)?;
                        let cand = solve_variant(
                            input,
                            &Variant {
                                alpha: chosen,
                                ..Variant::default()
                            },
                        )?;
                        let idx: Vec<usize> = input
                            .positions
                            .iter()
                            .enumerate()
                            .filter(|(_, p)| p.role == PositionRole::Check)
                            .map(|(i, _)| i)
                            .collect();
                        let gs = gains_at(input, &none, &cand, &idx)?;
                        let (m, w) = median_worst(&gs);
                        Ok((*seed, chosen, m, w, stats))
                    },
                )
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect::<Vec<_>>()
    });
    let mut pass = 0;
    for r in results {
        let (seed, chosen, m, w, stats) = r?;
        let ok = m >= 1.0 && w >= -1.0;
        if ok {
            pass += 1;
        }
        let loo = stats
            .iter()
            .find(|s| s.0 == chosen)
            .map(|s| (s.1, s.2))
            .unwrap_or((0.0, 0.0));
        println!("  seed {seed:2} {} alpha={chosen:.2} med={m:6.2} worst={w:6.2} loo_med={:.2} loo_worst={:.2}", if ok { "PASS" } else { "FAIL" }, loo.0, loo.1);
    }
    println!("loo pick={pick} holdout={holdout} pass={pass}/12");
    Ok(())
}

fn parse_f(args: &[String], name: &str, default: f64) -> Result<f64> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == name {
            let v = it.next().context("缺参数值")?;
            return Ok(v.parse()?);
        }
    }
    Ok(default)
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(|s| s.as_str()).unwrap_or("help");
    match cmd {
        "cache" => cmd_cache_for(&SEEDS),
        "cache-holdout" => cmd_cache_for(&HOLDOUT),
        "cache-test3" => cmd_cache_for(&TEST3),
        "eval" => {
            let mut v = Variant::default();
            if args.iter().any(|a| a == "--alpha") {
                v.alpha = parse_f(&args, "--alpha", v.alpha)?;
            }
            if args.iter().any(|a| a == "--reg") {
                v.reg = Some(parse_f(&args, "--reg", 0.01)?);
            }
            if args.iter().any(|a| a == "--spatial") {
                v.spatial_weight = Some(parse_f(&args, "--spatial", 0.8)?);
            }
            if let Ok(d) = parse_f(&args, "--delay", f64::NAN) {
                if d.is_finite() {
                    v.target_delay = Some(d as usize);
                }
            }
            let scores = if args.iter().any(|a| a == "--holdout") {
                eval_all_for(&HOLDOUT, &v)?
            } else if args.iter().any(|a| a == "--test3") {
                eval_all_for(&TEST3, &v)?
            } else {
                eval_all(&v)?
            };
            print_scores(&v, &scores, args.iter().any(|a| a == "--per"));
            Ok(())
        }
        "scene" => {
            let seed: u64 = args.get(1).map(|s| s.parse()).transpose()?.unwrap_or(1);
            println!("{:#?}", random_scene(seed));
            Ok(())
        }
        "scan-alpha" => {
            for a in [0.0, 0.1, 0.15, 0.2, 0.25, 0.3, 0.35, 0.4, 0.45, 0.5] {
                let v = Variant {
                    alpha: a,
                    ..Variant::default()
                };
                let scores = eval_all(&v)?;
                print_scores(&v, &scores, false);
            }
            Ok(())
        }
        "grid" => {
            let alphas = [0.0, 0.05, 0.1, 0.15, 0.2, 0.25, 0.3];
            let regs = [
                0.003, 0.005, 0.008, 0.01, 0.012, 0.015, 0.02, 0.025, 0.03, 0.04, 0.06, 0.08, 0.1,
                0.15,
            ];
            let spatials = [0.8, 1.2, 1.6, 2.0, 2.4, 3.2, 4.8];
            let mut rows: Vec<(f64, usize, f64, f64, f64, u64)> = Vec::new();
            let mut total = 0usize;
            for &a in &alphas {
                for &r in &regs {
                    for &s in &spatials {
                        let v = Variant {
                            alpha: a,
                            reg: Some(r),
                            spatial_weight: Some(s),
                            ..Variant::default()
                        };
                        let scores = eval_all(&v)?;
                        total += 1;
                        let pass = scores.iter().filter(|x| x.pass).count();
                        let margin = scores
                            .iter()
                            .map(|x| (x.median - 1.0).min(x.worst + 1.0))
                            .fold(f64::INFINITY, f64::min);
                        let worst_seed = scores
                            .iter()
                            .min_by(|x, y| {
                                (x.median - 1.0)
                                    .min(x.worst + 1.0)
                                    .partial_cmp(&(y.median - 1.0).min(y.worst + 1.0))
                                    .unwrap()
                            })
                            .map(|x| x.seed)
                            .unwrap_or(0);
                        rows.push((margin, pass, a, r, s, worst_seed));
                    }
                }
            }
            rows.sort_by(|x, y| y.partial_cmp(x).unwrap());
            println!("grid total={total}");
            for (m, p, a, r, s, ws) in rows.iter().take(25) {
                println!("  margin={m:.3} pass={p} alpha={a:.2} reg={r:.3} spatial={s:.2} binding_seed={ws}");
            }
            Ok(())
        }
        "loo" => {
            let holdout = args.iter().any(|a| a == "--holdout");
            let pick = args
                .iter()
                .position(|a| a == "--pick")
                .and_then(|i| args.get(i + 1))
                .map(|s| s.as_str())
                .unwrap_or("median");
            loo_eval(holdout, pick)
        }
        "grid-both" => {
            let a_list = [0.02, 0.04, 0.06, 0.08, 0.10, 0.12, 0.15, 0.18, 0.20];
            let r_list = [
                0.003, 0.005, 0.008, 0.01, 0.012, 0.015, 0.02, 0.03, 0.05, 0.08,
            ];
            let s_list = [2.0, 2.4, 2.8, 3.2, 3.6, 4.0, 4.8, 6.4, 8.0];
            let train = load_set(&SEEDS)?;
            let test = load_set(&HOLDOUT)?;
            let mut rows: Vec<(usize, usize, f64, usize, f64, f64, f64, Vec<u64>)> = Vec::new();
            for &a in &a_list {
                for &r in &r_list {
                    for &s in &s_list {
                        let v = Variant {
                            alpha: a,
                            reg: Some(r),
                            spatial_weight: Some(s),
                            ..Variant::default()
                        };
                        let s1 = eval_loaded(&train, &v)?;
                        let s2 = eval_loaded(&test, &v)?;
                        let p1 = s1.iter().filter(|x| x.pass).count();
                        let p2 = s2.iter().filter(|x| x.pass).count();
                        let margin = |scores: &[SeedScore]| {
                            scores
                                .iter()
                                .map(|x| (x.median - 1.0).min(x.worst + 1.0))
                                .fold(f64::INFINITY, f64::min)
                        };
                        let fails: Vec<u64> =
                            s2.iter().filter(|x| !x.pass).map(|x| x.seed).collect();
                        rows.push((
                            p1 + p2,
                            p1,
                            margin(&s1),
                            p2,
                            margin(&s2),
                            a,
                            s * 1000.0 + r,
                            fails,
                        ));
                    }
                }
            }
            rows.sort_by(|x, y| {
                (y.0, y.1)
                    .cmp(&(x.0, x.1))
                    .then(y.2.partial_cmp(&x.2).unwrap())
            });
            for (tot, p1, m1, p2, m2, a, sr, fails) in rows.iter().take(30) {
                println!("  total={tot}/24 train={p1}/12 (margin {m1:.2}) holdout={p2}/12 (margin {m2:.2}) alpha={a:.2} s*r={sr:.2} holdoutFails={fails:?}");
            }
            Ok(())
        }
        other => {
            eprintln!("lab_probe <cache|cache-holdout|eval|scene|scan-alpha|grid|grid-both|loo> [--alpha X --reg X --spatial X --delay X --per|--holdout|--pick median|worst|mean] (got {other})");
            Ok(())
        }
    }
}
