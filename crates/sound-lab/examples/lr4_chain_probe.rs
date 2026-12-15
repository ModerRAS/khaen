// 探测/发射函数参数多，与 crate 内的 allow 一致；示例不承担库接口稳定性。
#![allow(clippy::too_many_arguments)]

//! lr4_chain_probe.rs —— 离线探测「LR4@200 分频 + 3 kHz 低频矩阵」部署链路的预测（不出声）。
//!
//! 12-14 的 bench 预测/实测口径是「五路同播同一内容，每路播行和滤波器」，链路里没有
//! 200 Hz 分频。DSP 侧的目标链路是：
//!
//!   content → LR4@200 分频 ── 低通 → 3 kHz 矩阵（MIMO F）→ 插值 ─┐
//!                          └─ 高通 → 延迟直通（全速率） ──────────┴→ 求和 → 输出
//!
//! 本工具在**同一套 plant / 求解器 / 指标**下比较五种响应（全部离线预测）：
//!
//!   bench        现行预测：Σ_j H_j · row_j（无 LR4；row_j = Σ_i F[j][i]）
//!   lr4_raw      部署链路：F 用 raw plant 设计（LF 支路再乘一次 LR4 低通）
//!   lr4_comp     部署链路：F 用 H_j·LP@fc 设计（把 LR4 低通算进 plant）
//!   baseline     不支援：Σ_j H_j
//!   baseline_lr4 不支援 + LR4 分频（LP+HP 互补相加 = 全通）
//!
//! 对齐（延迟）口径与计划一致：
//! * 低频带支路总延迟 = 重采样器两侧 255 + 主抽头位置×16（graph::matrix::latency_samples）；
//! * 高频直通的 δ 放在 L_hf = d0 + 255 − t_plant，使 HF 支路与 LF 支路的声学到达都在
//!   d0 + 255（t_plant = plant 共同前置延迟；实测 20 ms = 960 样本）；
//! * LR4 LP/HP 用模拟原型在频域相乘（fc/fs = 0.004，双线性差异可忽略）。
//!
//! 用法：
//!   cargo run -p khaen-sound-lab --example lr4_chain_probe -- <plant目录> \
//!     [--lookahead-ms 85] [--fc 200] [--weighting per_lane|global]

use std::path::PathBuf;

use anyhow::{bail, Context, Result};

use khaen_core::plan::{
    ContentSection, Fold, FoldFilter, FoldFilterKind, FoldFilterMode, MatrixBand, MatrixSection,
    PeqSection, Plan, RoutingSection,
};
use khaen_mimo_joint::{solve_joint_with, Allocation, Budget, JointConfig, Weighting};
use khaen_sound_lab::cfg::LabParams;
use khaen_sound_lab::dsp::{argmax_abs, Cx, Fft};
use khaen_sound_lab::io::read_f64;
use khaen_sound_lab::metrics;

const N_LANES: usize = 5;
const JOINT_ITERATIONS: usize = 24;
const JOINT_STEP: f64 = 0.7;
const JOINT_REG: f64 = 1e-3;
const BUDGET_DB: f64 = 38.0;
/// 低速率带（F=16）重采样器两侧群延迟：2 × (16×16 − 1)/2 = 255 样本。
const SIDE_DELAY: usize = 255;

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        bail!("用法: lr4_chain_probe <plant目录> [--lookahead-ms 85] [--fc 200] [--weighting per_lane|global]");
    }
    let dir = PathBuf::from(&args[0]);
    let mut lookahead_ms = 85.0f64;
    let mut fc = 200.0f64;
    let mut band_hi = 230.0f64;
    let mut ramp_hi = 30.0f64;
    let mut eval_hi = 200.0f64;
    let mut emit_plan: Option<PathBuf> = None;
    let mut block_size = 256usize;
    let mut weighting = Weighting::PerLane;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--lookahead-ms" => {
                lookahead_ms = args.get(i + 1).context("--lookahead-ms 缺值")?.parse()?;
                i += 2;
            }
            "--fc" => {
                fc = args.get(i + 1).context("--fc 缺值")?.parse()?;
                i += 2;
            }
            "--band-hi" => {
                band_hi = args.get(i + 1).context("--band-hi 缺值")?.parse()?;
                i += 2;
            }
            "--ramp-hi" => {
                ramp_hi = args.get(i + 1).context("--ramp-hi 缺值")?.parse()?;
                i += 2;
            }
            "--eval-hi" => {
                eval_hi = args.get(i + 1).context("--eval-hi 缺值")?.parse()?;
                i += 2;
            }
            "--emit-plan" => {
                emit_plan = Some(PathBuf::from(args.get(i + 1).context("--emit-plan 缺值")?));
                i += 2;
            }
            "--block-size" => {
                block_size = args.get(i + 1).context("--block-size 缺值")?.parse()?;
                i += 2;
            }
            "--weighting" => {
                weighting = match args.get(i + 1).map(String::as_str) {
                    Some("global") => Weighting::Global,
                    Some("per_lane") => Weighting::PerLane,
                    other => bail!("未知 weighting {other:?}（per_lane|global）"),
                };
                i += 2;
            }
            other => bail!("未知参数 {other}"),
        }
    }

    let p = LabParams::default();
    let fs = p.fs;
    let nf = p.nf;
    let seg = p.seg;
    let fft = Fft::new(nf);
    let d0 = (lookahead_ms * 1e-3 * fs).round() as usize;
    let filter_len = d0 + p.tail;
    let n_taps_low = filter_len.div_ceil(16);

    let plants: Vec<Vec<f64>> = (0..N_LANES)
        .map(|j| read_f64(dir.join(format!("plant_{j}.f64"))))
        .collect::<Result<Vec<_>>>()
        .with_context(|| format!("读 {} 下的 plant_0..4", dir.display()))?;
    if plants.iter().any(|h| h.len() > seg) {
        bail!("plant 长度超过 seg={seg}，本工具不支持");
    }

    let cfg = JointConfig {
        fs,
        n_fft: nf,
        filter_len,
        lookahead: d0,
        band_lo: p.band_lo,
        band_hi,
        ramp_lo: p.ramp_lo,
        ramp_hi,
        eval_lo: p.eval_lo,
        eval_hi,
        budget: Budget {
            max_peak_dbfs: 0.0,
            content_peak_dbfs: -BUDGET_DB,
            per_lane_dbfs: None,
        },
        level_db: None,
        iterations: JOINT_ITERATIONS,
        step: JOINT_STEP,
        reg: JOINT_REG,
    };
    let alloc = Allocation {
        weighting,
        support: 1.0,
        ..Allocation::default()
    };

    let (lp, hp) = lr4_responses(&fft, fs, fc);

    // 1) raw 设计：plant 原样
    let sol_raw = solve_joint_with(&plants, &cfg, &alloc).context("求解 raw 方案失败")?;
    let rows_raw = row_sums(&sol_raw.filters, filter_len);
    // 2) comp 设计：plant 先乘 LR4 低通（LF 支路的真实声学路径），目标仍是单位延迟 T
    let plants_lp: Vec<Vec<f64>> = plants
        .iter()
        .map(|h| {
            let mut a = fft.forward_real(h);
            for k in 0..nf {
                a[k] *= lp[k];
            }
            fft.inverse(&mut a);
            a[..h.len()].iter().map(|v| v.re).collect()
        })
        .collect();
    let sol_comp = solve_joint_with(&plants_lp, &cfg, &alloc).context("求解 comp 方案失败")?;
    let rows_comp = row_sums(&sol_comp.filters, filter_len);

    let hs: Vec<Vec<Cx>> = plants.iter().map(|h| fft.forward_real(h)).collect();
    let rs_raw: Vec<Vec<Cx>> = rows_raw.iter().map(|r| fft.forward_real(r)).collect();
    let rs_comp: Vec<Vec<Cx>> = rows_comp.iter().map(|r| fft.forward_real(r)).collect();
    let s0 = sum_spec(&hs);
    let s1_raw = weighted_sum(&hs, &rs_raw);
    let s1_comp = weighted_sum(&hs, &rs_comp);

    let s0_time = to_time(&fft, &s0);
    let t_plant = argmax_abs(&s0_time);
    let l_hf_i = d0 as i64 + SIDE_DELAY as i64 - t_plant as i64;
    if l_hf_i < 0 {
        bail!("L_hf={l_hf_i} < 0（前视 {d0} 不够覆盖 plant 前置延迟 {t_plant}）");
    }
    let l_hf = l_hf_i as usize;
    let lf_latency = SIDE_DELAY + (d0 / 16) * 16;
    let plan_latency = lf_latency.max(l_hf);

    let lf_raw = to_time(&fft, &mul_spec(&lp, &s1_raw));
    let lf_comp = to_time(&fft, &mul_spec(&lp, &s1_comp));
    let hf = to_time(&fft, &mul_spec(&hp, &s0));
    let lr4_raw = add_slices(&delay(&lf_raw, SIDE_DELAY), &delay(&hf, l_hf));
    let lr4_comp = add_slices(&delay(&lf_comp, SIDE_DELAY), &delay(&hf, l_hf));
    let allpass = add_spec(&lp, &hp);
    let lr4_base = delay(&to_time(&fft, &mul_spec(&allpass, &s0)), SIDE_DELAY);

    let variants: Vec<(&str, Vec<f64>)> = vec![
        ("bench(noLR4)", to_time(&fft, &s1_raw)),
        ("lr4_raw", lr4_raw),
        ("lr4_comp", lr4_comp),
        ("baseline", to_time(&fft, &s0)),
        ("baseline_lr4", lr4_base),
    ];

    println!("== LR4 链路探测（离线预测，不出声） ==");
    println!("plant 目录     : {}", dir.display());
    println!(
        "fc / lookahead : {:.1} Hz / {:.1} ms（d0={}，filter_len={}，3 kHz taps={}）",
        fc, lookahead_ms, d0, filter_len, n_taps_low
    );
    println!(
        "weighting      : {}，预算 {} dB，band {:.0}-{:.0} Hz（ramp_hi={:.0}），eval {:.0}-{:.0} Hz",
        if weighting == Weighting::PerLane { "per_lane" } else { "global" },
        BUDGET_DB, p.band_lo, band_hi, ramp_hi, p.eval_lo, eval_hi
    );
    let mut p_eval = p.clone();
    p_eval.eval_hi = eval_hi;
    println!(
        "plant 前置延迟 : t_plant={} 样本（{:.1} ms）",
        t_plant,
        t_plant as f64 * 1e3 / fs
    );
    println!(
        "对齐           : LF 支路延迟 = {}+{}×16 = {}；HF δ 放在 L_hf={}（t_plant+L_hf={}）；计划 latency={}（{:.1} ms）",
        SIDE_DELAY, d0 / 16, lf_latency, l_hf, t_plant + l_hf, plan_latency,
        plan_latency as f64 * 1e3 / fs
    );
    print_design("raw 设计", &sol_raw);
    print_design("comp 设计", &sol_comp);
    println!();
    println!("variant          EDC20     EDC50    EDC100    EDC200    EDC400   EDT(ms)  spread  peak_idx  ΔEDC50");
    let bench_e50 = {
        let (r, _) = measure(&variants[0].1, &p_eval);
        r.edc[1]
    };
    for (name, y) in &variants {
        let (r, edt) = measure(y, &p_eval);
        let d50 = r.edc[1] - bench_e50;
        println!(
            "{:<14} {:8.2} {:9.2} {:9.2} {:9.2} {:9.2} {:8.1} {:7.2} {:8} {:8.2}",
            name,
            r.edc[0],
            r.edc[1],
            r.edc[2],
            r.edc[3],
            r.edc[4],
            edt * 1e3,
            r.spread,
            argmax_abs(y),
            d50
        );
    }
    println!();
    println!(
        "注：全部为离线预测；comp 设计把 LR4 低通（{:.0} Hz）算进 plant，目标仍是单位延迟 T。",
        fc
    );

    if let Some(dir) = emit_plan {
        emit(&dir, &p, &cfg, &sol_comp, fc, l_hf, n_taps_low, block_size)?;
    }
    Ok(())
}

/// 落一份 10 lane / 5×10 的 LR4 部署 plan（主带全速率 δ@L_hf + 低频带 16× 的完整 F）。
///
/// 结构（ABI v3，不改契约）：
///   content: 5 输入 → 10 lane（前 5 = LF，后 5 = HF；同一内容各一条），LR4@fc 用 fold 的 IIR 滤波器
///   matrix: rows=5, cols=10；主带全速率 δ@L_hf 只放在 (j, 5+j)；
///           低频带 decimation=interpolation=16，列 0..4 放完整 F（comp 设计），列 5..9 为 0
///   routing: lane j → DAC [0,1,2,3,7]
fn emit(
    dir: &std::path::Path,
    p: &LabParams,
    cfg: &JointConfig,
    sol: &khaen_mimo_joint::JointSolution,
    fc: f64,
    l_hf: usize,
    n_taps_low: usize,
    block_size: usize,
) -> Result<()> {
    let biquads = |highpass: bool| {
        let q = std::f64::consts::FRAC_1_SQRT_2;
        let w0 = 2.0 * std::f64::consts::PI * fc / p.fs;
        let (cs, sn) = (w0.cos(), w0.sin());
        let alpha = sn / (2.0 * q);
        let a0 = 1.0 + alpha;
        let (b0, b1, b2) = if highpass {
            ((1.0 + cs) / 2.0, -(1.0 + cs), (1.0 + cs) / 2.0)
        } else {
            ((1.0 - cs) / 2.0, 1.0 - cs, (1.0 - cs) / 2.0)
        };
        let stage = PeqSection {
            b0: (b0 / a0) as f32,
            b1: (b1 / a0) as f32,
            b2: (b2 / a0) as f32,
            a1: (-2.0 * cs / a0) as f32,
            a2: ((1.0 - alpha) / a0) as f32,
        };
        vec![stage; 2]
    };
    let lp = biquads(false);
    let hp = biquads(true);
    // 200 Hz LR4 用 content fold 的 IIR 滤波器表达（DSP 侧选择；A.2.3）：
    // 前 5 lane = 高切（保留低频，LP）；后 5 lane = 低切（保留高频，HP）。
    let mut folds = Vec::with_capacity(10);
    for i in 0..5u16 {
        folds.push(Fold {
            src: i,
            dst: i,
            gain: 1.0,
            filter: Some(FoldFilter {
                kind: FoldFilterKind::HighCut,
                mode: FoldFilterMode::Iir,
                label: 1, // FilterType::Lr4 的数值，仅用于显示/审计
                hz: fc as f32,
                sections: lp.clone(),
                taps: Vec::new(),
            }),
        });
        folds.push(Fold {
            src: i,
            dst: 5 + i,
            gain: 1.0,
            filter: Some(FoldFilter {
                kind: FoldFilterKind::LowCut,
                mode: FoldFilterMode::Iir,
                label: 1,
                hz: fc as f32,
                sections: hp.clone(),
                taps: Vec::new(),
            }),
        });
    }

    let delta = 10f64.powf(sol.level_db / 20.0);
    let main_taps = l_hf + 1;
    let mut main = vec![0.0f32; 5 * 10 * main_taps];
    for j in 0..5usize {
        let idx = (j * 10 + (5 + j)) * main_taps + l_hf;
        main[idx] = delta as f32;
    }

    let mut band = vec![0.0f32; 5 * 10 * n_taps_low];
    for j in 0..5usize {
        for i in 0..5usize {
            let f = &sol.filters[j][i];
            for k in 0..n_taps_low {
                let v = f.get(k * 16).copied().unwrap_or(0.0);
                band[(j * 10 + i) * n_taps_low + k] = v as f32;
            }
        }
    }

    let plan = Plan {
        post_fir: None,
        block_size: block_size as u32,
        sample_rate: p.fs as u32,
        content: Some(ContentSection {
            in_channels: 5,
            out_lanes: 10,
            folds,
        }),
        crossover: None,
        matrix: Some(MatrixSection {
            rows: 5,
            cols: 10,
            bands: vec![MatrixBand {
                decimation: 16,
                interpolation: 16,
                taps: n_taps_low as u32,
                coeffs: band,
            }],
            decimation: 1,
            interpolation: 1,
            taps: main_taps as u32,
            coeffs: main,
        }),
        protection: None,
        routing: Some(RoutingSection {
            dac_channels: 22,
            routes: (0..5u16)
                .map(|j| (j, [0u16, 1, 2, 3, 7][j as usize]))
                .collect(),
        }),
    };
    let _ = cfg;
    let bytes = plan
        .encode_checked()
        .map_err(|e| anyhow::anyhow!("编码 plan 失败: {e}"))?;
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!("mimo5-lr4-b{block_size}.plan"));
    std::fs::write(&path, &bytes)?;
    println!(
        "已写 {}（{} 字节 = {:.2} MiB；主带 {} tap ×5×10 + 低频带 {} tap ×5×10）",
        path.display(),
        bytes.len(),
        bytes.len() as f64 / (1024.0 * 1024.0),
        main_taps,
        n_taps_low
    );
    Ok(())
}

fn print_design(tag: &str, sol: &khaen_mimo_joint::JointSolution) {
    let margins: Vec<String> = sol
        .lane_margin_db
        .iter()
        .map(|v| format!("{v:+.2}"))
        .collect();
    let peaks: Vec<String> = sol
        .lane_peak_dbfs
        .iter()
        .map(|v| format!("{v:+.2}"))
        .collect();
    println!(
        "{tag}: level_db={:+.2}  每路峰值 dBFS [{}]  余量 [{}]",
        sol.level_db,
        peaks.join("/"),
        margins.join("/")
    );
}

/// LR4（4 阶 Linkwitz-Riley）= 两级 2 阶 Butterworth（LP / HP），模拟原型在频域求值。
fn lr4_responses(fft: &Fft, fs: f64, fc: f64) -> (Vec<Cx>, Vec<Cx>) {
    let n = fft.n;
    let df = fs / n as f64;
    let sqrt2 = 2f64.sqrt();
    let one = Cx::new(1.0, 0.0);
    let mut lp = vec![Cx::new(0.0, 0.0); n];
    let mut hp = vec![Cx::new(0.0, 0.0); n];
    for k in 0..n {
        let f = if k <= n / 2 {
            k as f64 * df
        } else {
            (k as f64 - n as f64) * df
        };
        let u = f / fc;
        let den = Cx::new(1.0 - u * u, sqrt2 * u);
        let den2 = den * den;
        lp[k] = one / den2;
        hp[k] = Cx::new(u * u * u * u, 0.0) / den2;
    }
    (lp, hp)
}

/// 行和滤波器：row_j[t] = Σ_i filters[j][i][t]。
fn row_sums(filters: &[Vec<Vec<f64>>], len: usize) -> Vec<Vec<f64>> {
    (0..N_LANES)
        .map(|j| {
            let mut row = vec![0.0f64; len];
            for f in &filters[j] {
                for (t, v) in f.iter().enumerate().take(len) {
                    row[t] += *v;
                }
            }
            row
        })
        .collect()
}

fn sum_spec(xs: &[Vec<Cx>]) -> Vec<Cx> {
    let n = xs[0].len();
    let mut out = vec![Cx::new(0.0, 0.0); n];
    for x in xs {
        for (o, v) in out.iter_mut().zip(x.iter()) {
            *o += *v;
        }
    }
    out
}

fn weighted_sum(h: &[Vec<Cx>], r: &[Vec<Cx>]) -> Vec<Cx> {
    let n = h[0].len();
    let mut out = vec![Cx::new(0.0, 0.0); n];
    for (hj, rj) in h.iter().zip(r.iter()) {
        for k in 0..n {
            out[k] += hj[k] * rj[k];
        }
    }
    out
}

fn mul_spec(a: &[Cx], b: &[Cx]) -> Vec<Cx> {
    a.iter().zip(b.iter()).map(|(x, y)| *x * *y).collect()
}

fn add_spec(a: &[Cx], b: &[Cx]) -> Vec<Cx> {
    a.iter().zip(b.iter()).map(|(x, y)| *x + *y).collect()
}

fn to_time(fft: &Fft, spec: &[Cx]) -> Vec<f64> {
    let mut a = spec.to_vec();
    fft.inverse(&mut a);
    a.iter().map(|v| v.re).collect()
}

fn delay(x: &[f64], d: usize) -> Vec<f64> {
    let n = x.len();
    let mut y = vec![0.0f64; n];
    if d < n {
        y[d..].copy_from_slice(&x[..n - d]);
    }
    y
}

fn add_slices(a: &[f64], b: &[f64]) -> Vec<f64> {
    a.iter().zip(b.iter()).map(|(x, y)| x + y).collect()
}

/// 与 bench 同一口径的指标：EDC/起伏（metrics::evaluate）+ EDT。
fn measure(y: &[f64], p: &LabParams) -> (metrics::Resp, f64) {
    let seg_fft = Fft::new(p.seg);
    let ys = &y[..p.seg.min(y.len())];
    let idx = argmax_abs(ys);
    let resp = metrics::evaluate(ys, idx, &seg_fft, p.fs, p.eval_band());
    let edt = edt_ms(ys, idx, p.fs) / 1e3;
    (resp, edt)
}

fn edt_ms(seg: &[f64], idx: usize, fs: f64) -> f64 {
    let n = seg.len();
    let mut back = vec![0.0f64; n + 1];
    for i in (0..n).rev() {
        back[i] = back[i + 1] + seg[i] * seg[i];
    }
    let i0 = idx.min(n);
    let e0 = back[i0].max(1e-300);
    let target = e0 * 0.1;
    for (i, &energy) in back.iter().enumerate().take(n).skip(i0) {
        if energy <= target {
            return (i - i0) as f64 * 1e3 / fs;
        }
    }
    (n - i0) as f64 * 1e3 / fs
}
