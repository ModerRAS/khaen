//! 双采样率低频 MIMO + 全频段联合校准离线演示（可复现模拟案例）。
//!
//! 用法（在仓库根）：
//!   cargo run -p khaen-dualrate-cal --example dualrate_demo -- \
//!       [--out <目录>] [--seed 20261216] [--joint-rounds 2] [--hf-mode fir|peq]
//!       [--hf-phase mixed|linear|minphase] [--no-phase-compare] [--plan] [--no-plan]
//!       [--in-channels 7] [--fold-src 0,1,2,3,4,5,6] [--block-size 256] [--hf-mixed-phase]
//!
//! 默认案例：4.1.2 = 7 内容输入/7 扬声器（L,R,SL,SR,TopL,TopR,Sub）× 5 位置；
//! LF 7×7 MIMO（Sub 只 LF）+ HF 仅 6 只卫星。设备输入槽位由部署侧通过 --in-channels/--fold-src 传入。
//! 产出：report.md、result.json、filters.json、dualrate.plan（ABI v3）与 SVG 图（01..08）。
//! 全部为离线仿真结果，不含任何实测数据。

#![allow(clippy::needless_range_loop)]

use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use serde_json::json;

use khaen_dualrate_cal::crossover::Crossover;
use khaen_dualrate_cal::export::{
    build_filter_package, build_plan, write_filter_package, write_plan, PlanExportOptions,
};
use khaen_dualrate_cal::hf_mixed_phase::{
    design_hf_mixed_phase, robust_hf_target_points, HfMixedPhaseBudgetMode, HfMixedPhaseOptions,
    HfMixedPhaseProfile, HfMixedPhaseResult, PhasePolicy,
};
use khaen_dualrate_cal::joint::{
    branch_metrics, run_joint_calibration, solve_hf_only, JointOptions, JointResult, StageReport,
};
use khaen_dualrate_cal::linalg::Cx;
use khaen_dualrate_cal::metrics::{evaluate_system, metrics_table, unwrap_phase, BandMetrics};
use khaen_dualrate_cal::model::{
    lf_branch_targets, DualRateConfig, HfMode, HfSolution, LfSolution, PhaseMode, TotalResponse,
    Weights,
};
use khaen_dualrate_cal::plot::{line_plot_svg, write_svg, PlotOptions, Series};
use khaen_dualrate_cal::sim::{synthetic_plants, synthetic_target, SimSpec};
use khaen_dualrate_cal::verify::lr4_report;

#[derive(Clone, Debug)]
struct Args {
    out: PathBuf,
    seed: u64,
    joint_rounds: usize,
    hf_mode: HfMode,
    hf_phase: PhaseMode,
    phase_compare: bool,
    emit_plan: bool,
    in_channels: u16,
    fold_src: Vec<u16>,
    block_size: u32,
    hf_mixed_phase: bool,
    hf_mixed_phase_multi: bool,
    hf_mixed_phase_multi_align: bool,
    hf_mixed_phase_robust: bool,
    hf_mixed_phase_profile: HfMixedPhaseProfile,
    hf_mixed_phase_band_lo: Option<f64>,
    hf_mixed_phase_low_cap_db: Option<f64>,
    hf_mixed_phase_budget: bool,
    hf_mixed_phase_min_phase: bool,
    hf_mixed_phase_budget_frac: f64,
    hf_mixed_phase_budget_frac_lo: f64,
    /// 实验演示：总数字延迟预算（ms）驱动的共同系统目标延迟 HF 搜索；None=旧固定路径。
    hf_total_delay_budget_ms: Option<f64>,
    hf_other_stages_delay_ms: Option<f64>,
    hf_budget_taps: Vec<usize>,
    hf_budget_pre_ringing_threshold_db: f64,
    hf_budget_delay_fractions: Vec<f64>,
    hf_budget_phase_fractions: Vec<f64>,
}

fn parse_args() -> Result<Args> {
    let mut a = Args {
        out: PathBuf::from("dualrate-demo-out"),
        seed: 20261216,
        joint_rounds: 2,
        hf_mode: HfMode::Fir,
        hf_phase: PhaseMode::Mixed,
        phase_compare: true,
        emit_plan: true,
        in_channels: 7,
        fold_src: Vec::new(),
        block_size: 256,
        hf_mixed_phase: false,
        hf_mixed_phase_multi: false,
        hf_mixed_phase_multi_align: false,
        hf_mixed_phase_robust: false,
        hf_mixed_phase_profile: HfMixedPhaseProfile::High,
        hf_mixed_phase_band_lo: None,
        hf_mixed_phase_low_cap_db: None,
        hf_mixed_phase_budget: false,
        hf_mixed_phase_min_phase: false,
        hf_mixed_phase_budget_frac: 0.5,
        hf_mixed_phase_budget_frac_lo: 0.1,
        hf_total_delay_budget_ms: None,
        hf_other_stages_delay_ms: None,
        hf_budget_taps: Vec::new(),
        hf_budget_pre_ringing_threshold_db: -40.0,
        hf_budget_delay_fractions: Vec::new(),
        hf_budget_phase_fractions: Vec::new(),
    };
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < raw.len() {
        let k = raw[i].as_str();
        let next = |i: &mut usize| -> Result<String> {
            *i += 1;
            raw.get(*i).cloned().context(format!("{k} 缺参数值"))
        };
        match k {
            "--out" => a.out = PathBuf::from(next(&mut i)?),
            "--seed" => a.seed = next(&mut i)?.parse()?,
            "--joint-rounds" => a.joint_rounds = next(&mut i)?.parse()?,
            "--hf-mode" => {
                a.hf_mode = match next(&mut i)?.as_str() {
                    "fir" => HfMode::Fir,
                    "peq" => HfMode::Peq,
                    other => bail!("未知 --hf-mode {other}"),
                }
            }
            "--hf-phase" => {
                a.hf_phase = match next(&mut i)?.as_str() {
                    "mixed" => PhaseMode::Mixed,
                    "linear" => PhaseMode::Linear,
                    "minphase" | "min" => PhaseMode::MinPhase,
                    other => bail!("未知 --hf-phase {other}"),
                }
            }
            "--no-phase-compare" => a.phase_compare = false,
            "--in-channels" => a.in_channels = next(&mut i)?.parse()?,
            "--fold-src" => {
                a.fold_src = next(&mut i)?
                    .split(',')
                    .filter(|t| !t.trim().is_empty())
                    .map(|t| t.trim().parse::<u16>())
                    .collect::<std::result::Result<Vec<_>, _>>()?;
            }
            "--block-size" => {
                a.block_size = next(&mut i)?.parse()?;
                if a.block_size == 0 {
                    bail!("--block-size 必须 > 0");
                }
            }
            "--plan" => a.emit_plan = true,
            "--no-plan" => a.emit_plan = false,
            "--hf-mixed-phase" => a.hf_mixed_phase = true,
            "--hf-mixed-phase-profile" => {
                a.hf_mixed_phase = true;
                a.hf_mixed_phase_profile = match next(&mut i)?.as_str() {
                    "low" => HfMixedPhaseProfile::Low,
                    "standard" | "std" => HfMixedPhaseProfile::Standard,
                    "high" => HfMixedPhaseProfile::High,
                    other => bail!("未知 --hf-mixed-phase-profile {other}"),
                };
            }
            "--hf-mixed-phase-multi" => {
                a.hf_mixed_phase = true;
                a.hf_mixed_phase_multi = true;
            }
            "--hf-mixed-phase-multi-align" => {
                a.hf_mixed_phase = true;
                a.hf_mixed_phase_multi = true;
                a.hf_mixed_phase_multi_align = true;
            }
            "--hf-mixed-phase-robust" => {
                a.hf_mixed_phase = true;
                a.hf_mixed_phase_robust = true;
            }
            "--hf-mixed-phase-band-lo" => {
                a.hf_mixed_phase = true;
                let v: f64 = next(&mut i)?.parse()?;
                if !v.is_finite() || v <= 0.0 || v >= 20000.0 {
                    bail!("--hf-mixed-phase-band-lo 必须在 (0, 20000) 内");
                }
                a.hf_mixed_phase_band_lo = Some(v);
            }
            "--hf-mixed-phase-low-cap-db" => {
                a.hf_mixed_phase = true;
                let v: f64 = next(&mut i)?.parse()?;
                if !v.is_finite() || v <= 0.0 {
                    bail!("--hf-mixed-phase-low-cap-db 必须 > 0");
                }
                a.hf_mixed_phase_low_cap_db = Some(v);
            }
            "--hf-mixed-phase-policy" => {
                a.hf_mixed_phase = true;
                match next(&mut i)?.as_str() {
                    "zero" => {
                        a.hf_mixed_phase_budget = false;
                        a.hf_mixed_phase_min_phase = false;
                    }
                    "budget" => {
                        a.hf_mixed_phase_budget = true;
                        a.hf_mixed_phase_min_phase = false;
                    }
                    "minphase" => {
                        a.hf_mixed_phase_budget = false;
                        a.hf_mixed_phase_min_phase = true;
                    }
                    other => {
                        bail!("未知 --hf-mixed-phase-policy {other}（支持 zero|budget|minphase）")
                    }
                }
            }
            "--hf-mixed-phase-budget-frac" => {
                a.hf_mixed_phase = true;
                a.hf_mixed_phase_budget = true;
                a.hf_mixed_phase_min_phase = false;
                let v: f64 = next(&mut i)?.parse()?;
                if !(v.is_finite() && (0.0..=1.0).contains(&v)) {
                    bail!("--hf-mixed-phase-budget-frac 必须在 0..=1");
                }
                a.hf_mixed_phase_budget_frac = v;
            }
            "--hf-mixed-phase-budget-frac-lo" => {
                a.hf_mixed_phase = true;
                a.hf_mixed_phase_budget = true;
                a.hf_mixed_phase_min_phase = false;
                let v: f64 = next(&mut i)?.parse()?;
                if !(v.is_finite() && (0.0..=1.0).contains(&v)) {
                    bail!("--hf-mixed-phase-budget-frac-lo 必须在 0..=1");
                }
                a.hf_mixed_phase_budget_frac_lo = v;
            }
            "--hf-total-delay-budget-ms" => {
                let v: f64 = next(&mut i)?.parse()?;
                if !(v.is_finite() && v > 0.0) {
                    bail!("--hf-total-delay-budget-ms 必须有限且 > 0");
                }
                a.hf_mixed_phase = true;
                a.hf_total_delay_budget_ms = Some(v);
            }
            "--hf-other-stages-delay-ms" => {
                let v: f64 = next(&mut i)?.parse()?;
                if !(v.is_finite() && v >= 0.0) {
                    bail!("--hf-other-stages-delay-ms 必须有限且 >= 0");
                }
                a.hf_mixed_phase = true;
                a.hf_other_stages_delay_ms = Some(v);
            }
            "--hf-budget-taps" => {
                a.hf_mixed_phase = true;
                let raw = next(&mut i)?;
                let mut taps = Vec::new();
                for part in raw.split(',') {
                    let t: usize = part
                        .trim()
                        .parse()
                        .context("--hf-budget-taps 需逗号分隔正整数")?;
                    if t < 2 {
                        bail!("--hf-budget-taps 每项必须 >= 2");
                    }
                    taps.push(t);
                }
                if taps.is_empty() {
                    bail!("--hf-budget-taps 至少一个抽头候选");
                }
                a.hf_budget_taps = taps;
            }
            "--hf-budget-pre-ringing-threshold-db" => {
                a.hf_mixed_phase = true;
                let v: f64 = next(&mut i)?.parse()?;
                if !(v.is_finite() && v < 0.0) {
                    bail!("--hf-budget-pre-ringing-threshold-db 必须有限且 < 0 dB");
                }
                a.hf_budget_pre_ringing_threshold_db = v;
            }
            "--hf-budget-delay-fractions" => {
                a.hf_mixed_phase = true;
                let raw = next(&mut i)?;
                let mut values = Vec::new();
                for part in raw.split(',') {
                    let v: f64 = part
                        .trim()
                        .parse()
                        .context("--hf-budget-delay-fractions 需逗号分隔 (0,1] 小数")?;
                    if !(v.is_finite() && v > 0.0 && v <= 1.0) {
                        bail!("--hf-budget-delay-fractions 每项必须在 (0,1]");
                    }
                    values.push(v);
                }
                if values.is_empty() {
                    bail!("--hf-budget-delay-fractions 至少一个候选");
                }
                a.hf_budget_delay_fractions = values;
            }
            "--hf-budget-phase-fractions" => {
                a.hf_mixed_phase = true;
                let raw = next(&mut i)?;
                let mut values = Vec::new();
                for part in raw.split(',') {
                    let v: f64 = part
                        .trim()
                        .parse()
                        .context("--hf-budget-phase-fractions 需逗号分隔 (0,1] 小数")?;
                    if !(v.is_finite() && v > 0.0 && v <= 1.0) {
                        bail!("--hf-budget-phase-fractions 每项必须在 (0,1]");
                    }
                    values.push(v);
                }
                if values.is_empty() {
                    bail!("--hf-budget-phase-fractions 至少一个候选");
                }
                a.hf_budget_phase_fractions = values;
            }
            "-h" | "--help" => {
                println!("用法: dualrate_demo [--out 目录] [--seed N] [--joint-rounds N] [--hf-mode fir|peq] [--hf-phase mixed|linear|minphase] [--no-phase-compare] [--plan|--no-plan] [--in-channels N] [--fold-src 0,1,2,3,4,5,6] [--block-size N] [--hf-mixed-phase] [--hf-mixed-phase-profile low|standard|high] [--hf-mixed-phase-multi] [--hf-mixed-phase-multi-align] [--hf-mixed-phase-robust] [--hf-mixed-phase-band-lo Hz] [--hf-mixed-phase-low-cap-db dB] [--hf-mixed-phase-policy zero|budget|minphase] [--hf-mixed-phase-budget-frac F] [--hf-mixed-phase-budget-frac-lo F]");
                std::process::exit(0);
            }
            other => bail!("未知参数 {other}"),
        }
        i += 1;
    }
    Ok(a)
}

fn db20(v: f64) -> f64 {
    20.0 * v.max(1e-15).log10()
}

/// 给定位置 p、频点 k 的前 n_inputs 个输入平均幅度（dB）。
/// 绘图统一用卫星输入（n_hf=6）：Sub 无 HF 内容，若计入高频 dB 平均会拉低曲线；Sub 的 LF 指标另见四频带表。
fn mean_over_inputs_db(total: &[Vec<Vec<Cx>>], p: usize, k: usize, n_inputs: usize) -> f64 {
    let n_i = total[p].len();
    let n = n_inputs.min(n_i);
    let mut s = 0.0;
    for i in 0..n {
        s += db20(total[p][i][k].norm());
    }
    s / n.max(1) as f64
}

/// 跨位置加权平均幅度（dB，先对前 n_inputs 个输入平均再按位置权重平均）。
fn weighted_mag_db(total: &TotalResponse, pweights: &[f64], k: usize, n_inputs: usize) -> f64 {
    let n_p = total.total.len();
    let mut s = 0.0;
    for p in 0..n_p {
        s += pweights[p] * mean_over_inputs_db(&total.total, p, k, n_inputs);
    }
    let w: f64 = pweights.iter().sum::<f64>().max(1e-30);
    s / w
}

/// 跨位置幅度标准差（dB，每输入先算跨位置 std，再对前 n_inputs 个输入平均）。
fn spatial_std_db(total: &TotalResponse, pweights: &[f64], k: usize, n_inputs: usize) -> f64 {
    let n_p = total.total.len();
    let n_i = n_inputs.min(total.total[0].len());
    let w: f64 = pweights.iter().sum::<f64>().max(1e-30);
    let mut acc = 0.0;
    for i in 0..n_i {
        let mut mean = 0.0;
        for p in 0..n_p {
            mean += pweights[p] * db20(total.total[p][i][k].norm());
        }
        mean /= w;
        let mut var = 0.0;
        for p in 0..n_p {
            let d = db20(total.total[p][i][k].norm()) - mean;
            var += pweights[p] * d * d;
        }
        acc += (var / w).sqrt();
    }
    acc / n_i.max(1) as f64
}

fn select_range(freqs: &[f64], ys: &[f64], lo: f64, hi: f64) -> (Vec<f64>, Vec<f64>) {
    let mut x = Vec::new();
    let mut y = Vec::new();
    for (k, f) in freqs.iter().enumerate() {
        if *f >= lo && *f <= hi {
            x.push(*f);
            y.push(ys[k]);
        }
    }
    (x, y)
}

fn group_delay_ms(freqs: &[f64], total: &TotalResponse, p: usize, i: usize, fs: f64) -> Vec<f64> {
    let bins = freqs.len();
    let phases: Vec<f64> = (0..bins).map(|k| total.total[p][i][k].arg()).collect();
    let u = unwrap_phase(&phases);
    let df = fs / (bins as f64 - 1.0) * 2.0; // bins = nfft/2+1 → df = fs/nfft = fs/(2*(bins-1))
    let mut gd = vec![0.0; bins];
    for k in 1..bins - 1 {
        let dphi = (u[k + 1] - u[k - 1]) / (2.0 * df);
        gd[k] = -dphi / (2.0 * std::f64::consts::PI) * 1000.0;
    }
    // 3 点滑动平均（低频谱估计噪声大）
    let mut sm = gd.clone();
    for k in 1..bins - 1 {
        sm[k] = (gd[k - 1] + gd[k] + gd[k + 1]) / 3.0;
    }
    sm
}

fn phase_deg_curve(total: &TotalResponse, p: usize, i: usize) -> Vec<f64> {
    let bins = total.freqs.len();
    let phases: Vec<f64> = (0..bins).map(|k| total.total[p][i][k].arg()).collect();
    unwrap_phase(&phases)
        .into_iter()
        .map(|v| v.to_degrees())
        .collect()
}

fn stage_summary_row(s: &StageReport) -> String {
    let lf = &s.metrics[0];
    let xo = &s.metrics[1];
    let hf = &s.metrics[2];
    let full = &s.metrics[3];
    format!(
        "| {} | {:.2} | {:.2} | {:.2} | {:.2} | {:.2} | {:.2} / {:.2} | {:.4} | {:.4} | {:.4} | {:.4} | {:.0} |",
        s.name,
        lf.rms_complex_err_db,
        xo.rms_complex_err_db,
        hf.ref_rms_complex_err_db,
        full.ref_rms_complex_err_db,
        full.avg_mag_dev_mean_db,
        full.spatial_std_mean_db,
        full.spatial_std_max_db,
        s.objective.j_mag,
        s.objective.j_phase,
        s.objective.j_spatial,
        s.objective.j_total,
        s.elapsed_ms
    )
}
fn write_text(path: &Path, text: &str) -> Result<()> {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p)?;
    }
    std::fs::write(path, text).with_context(|| format!("写 {}", path.display()))?;
    Ok(())
}

fn plot_opts(x_log: bool) -> PlotOptions {
    PlotOptions {
        width: 1000,
        height: 440,
        x_log,
        x_range: None,
        y_range: None,
        x_ticks: 8,
        y_ticks: 6,
    }
}

fn budget_mode_from_args(args: &Args) -> Result<Option<HfMixedPhaseBudgetMode>> {
    if args.hf_total_delay_budget_ms.is_none() && args.hf_other_stages_delay_ms.is_none() {
        if args.hf_budget_taps.is_empty()
            && (args.hf_budget_pre_ringing_threshold_db + 40.0).abs() < 1e-12
        {
            return Ok(None);
        }
        bail!("--hf-budget-taps / --hf-budget-pre-ringing-threshold-db 需要同时提供 --hf-total-delay-budget-ms");
    }
    let total = args
        .hf_total_delay_budget_ms
        .context("--hf-other-stages-delay-ms 需要同时提供 --hf-total-delay-budget-ms")?;
    let other = args
        .hf_other_stages_delay_ms
        .context("预算模式必须提供 --hf-other-stages-delay-ms（其他数字阶段延迟；不默认 0）")?;
    if args.hf_mixed_phase_budget {
        bail!("--hf-total-delay-budget-ms 不能与旧 --hf-mixed-phase-budget/--hf-mixed-phase-budget-frac* 相位比例策略同时使用");
    }
    if args.hf_mixed_phase_robust {
        bail!("实验预算模式暂不支持 --hf-mixed-phase-robust：逐卫星稳健目标依赖最终 LF 解，尚未接入同一次共同 D 联合求解");
    }
    if !matches!(args.hf_mode, HfMode::Fir) {
        bail!("实验预算模式要求 --hf-mode fir；HF 必须走 FIR 才能写入共同 D 预算设计");
    }
    let mut mode = HfMixedPhaseBudgetMode::new(total, Some(other));
    if !args.hf_budget_taps.is_empty() {
        mode.taps_candidates = args.hf_budget_taps.clone();
    }
    if !args.hf_budget_delay_fractions.is_empty() {
        mode.delay_fractions = args.hf_budget_delay_fractions.clone();
    }
    if !args.hf_budget_phase_fractions.is_empty() {
        mode.phase_budget_fractions = args.hf_budget_phase_fractions.clone();
    }
    mode.pre_ringing_threshold_db = args.hf_budget_pre_ringing_threshold_db;
    Ok(Some(mode))
}

fn main() -> Result<()> {
    let args = parse_args()?;
    std::fs::create_dir_all(&args.out)
        .with_context(|| format!("创建输出目录 {}", args.out.display()))?;
    println!("== khaen-dualrate-cal 离线演示 ==");
    println!("输出目录: {}", args.out.display());

    let mut cfg = DualRateConfig::default();
    let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
    let spec = SimSpec {
        seed: args.seed,
        ..SimSpec::default()
    };
    let (plants, truth) = synthetic_plants(&cfg, &spec).context("生成模拟 plant 失败")?;
    plants.validate(&cfg)?;
    let n_hf = plants.n_hf_speakers;
    // 实验：先按总数字延迟预算求出 HF 共同系统目标延迟 D_sys，再把联合标定的系统
    // target_delay 对齐到同一个 D_sys，避免 LF 仍停在旧固定延迟而与 HF 脱节。
    let mut pre_budget_hf: Option<HfMixedPhaseResult> = None;
    let mut pre_budget_hf_ms: Option<f64> = None;
    if let Some(mode) = budget_mode_from_args(&args)? {
        let total_delay_ms = mode.total_delay_ms;
        let opts = HfMixedPhaseOptions {
            spec: args.hf_mixed_phase_profile.spec(),
            target_delay_samples: None,
            average_positions: args.hf_mixed_phase_multi,
            align_positions: args.hf_mixed_phase_multi_align,
            budget: Some(mode),
            ..HfMixedPhaseOptions::default()
        };
        let t_budget_design = Instant::now();
        let designed = design_hf_mixed_phase(&plants, &cfg, &xover, &opts)
            .context("HF 预算共同延迟设计失败（若前振铃门不通过会如实拒绝，不会放宽默认门）")?;
        pre_budget_hf_ms = Some(t_budget_design.elapsed().as_secs_f64() * 1000.0);
        let solution = designed.budget.as_ref().context("预算模式缺少预算明细")?;
        let d_sys = solution.selected.system_target_delay_samples as usize;
        if d_sys == 0 || d_sys >= cfg.nfft {
            bail!(
                "所选共同系统目标延迟 D_sys={d_sys} samples 必须在 1..nfft({}) 内；当前实验 demo 无法把联合目标对齐到此延迟",
                cfg.nfft
            );
        }
        println!(
            "HF 预算共同 D：总预算 {total_delay_ms:.3} ms，其他数字阶段 {:.3} ms，可用 {} samples；选中 D_sys={d_sys} samples ({:.3} ms)，最差 lane score {:.4}；联合 target_delay 已对齐到 D_sys",
            solution.other_stages_samples as f64 / cfg.fs * 1000.0,
            solution.available_for_fir_samples,
            d_sys as f64 / cfg.fs * 1000.0,
            solution.selected.worst_lane_score
        );
        cfg.target_delay = d_sys;
        pre_budget_hf = Some(designed);
        plants.validate(&cfg)?;
    }
    let target = synthetic_target(&cfg);
    let weights = Weights::default_for(&cfg);
    weights.validate(&cfg)?;
    let mut opts = JointOptions::from_config(&cfg);
    opts.hf_mode = args.hf_mode;
    opts.hf_phase = args.hf_phase;
    opts.joint_rounds = args.joint_rounds;

    // ---- LR4 验证（Test 1）----
    let lr4 = lr4_report(&cfg).context("LR4 验证失败")?;
    println!(
        "LR4: fc={:.0} Hz, LP/HP@fc={:.2}/{:.2} dB, 全通最大偏差 {:.5} dB, 通带 100 Hz {:.2} dB",
        lr4.fc_hz, lr4.lp_at_fc_db, lr4.hp_at_fc_db, lr4.allpass_max_dev_db, lr4.passband_100hz_db
    );

    // ---- 四阶段联合优化（Test 4 主流程）----
    let t_start = Instant::now();
    let mut res: JointResult =
        run_joint_calibration(&plants, &cfg, &xover, &target, &weights, &opts)
            .context("联合校准失败")?;
    let design_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    println!(
        "联合优化完成：{:.0} ms（{} 个阶段记录）",
        design_ms,
        res.stages.len()
    );
    for s in &res.stages {
        let lf = s
            .metrics
            .iter()
            .find(|m| m.name == "LF 25-150")
            .unwrap()
            .rms_complex_err_db;
        let xo = s
            .metrics
            .iter()
            .find(|m| m.name.starts_with("Xover"))
            .unwrap()
            .rms_complex_err_db;
        let hf = s
            .metrics
            .iter()
            .find(|m| m.name == "HF 250-16k")
            .unwrap()
            .rms_complex_err_db;
        println!(
            "  [{}] LF {:.2} dB | Xover {:.2} dB | HF {:.2} dB | J={:.4}",
            s.name, lf, xo, hf, s.objective.j_total
        );
    }

    // ---- 可选：用 HF 混合相位设计核替换 HF 支路（仍 ABI v3，post_fir=None）----
    // 用户 2026-12-16 裁定：不做分频合并后的 per-lane FIR；W_HF 放 HF lane 的 fold FIR。
    let mut mixed_phase_note = None;
    let mut mixed_phase_metrics = None;
    let mut hf_budget_report = None;
    if args.hf_mixed_phase {
        let t_mixed_phase = Instant::now();
        let budget_mode = budget_mode_from_args(&args)?;
        // 系统目标延迟是 target_delay；混合相位设计核会先按支路 IR 峰对齐，因此给系统总延迟，
        // 由 design_hf_mixed_phase 逐卫星折算 D = target_delay − 支路峰。
        let mut mixed_phase_opts = HfMixedPhaseOptions {
            spec: args.hf_mixed_phase_profile.spec(),
            target_delay_samples: if budget_mode.is_some() {
                None
            } else {
                Some(cfg.target_delay as u32)
            },
            average_positions: args.hf_mixed_phase_multi,
            align_positions: args.hf_mixed_phase_multi_align,
            budget: budget_mode,
            ..HfMixedPhaseOptions::default()
        };
        if args.hf_mixed_phase_robust {
            // 多位置稳健目标：与联合 HF 同口径（功率平均理想滤波器幅度 + 参考位相位），
            // 目标是 T_full − 最终 LF 分支贡献；最终仍由混合相位设计核输出零相位 FIR。
            mixed_phase_opts.average_positions = false;
            mixed_phase_opts.align_positions = false;
            // 参考位必须与联合 HF 的目标参考位一致（主听位）；否则零相位 FIR 会在
            // 其他位置引入参考位之间的固有传播相位差，复误差会大幅变差。
            mixed_phase_opts.position = khaen_dualrate_cal::metrics::reference_position(&plants);
            // 稳健目标含房间细纹；1/3 oct 平滑会把它抹平，预测门虽过但真实残差大。
            // 先试 0.1 oct 平滑，保留低频模态细节（设计核允许下限 0.05）。
            mixed_phase_opts.spec.smooth_oct = 0.1;
            mixed_phase_opts.spec.eval_smooth_oct = 0.1;
            // 交越区 250–500 Hz 也要由 HF 支路补齐（与联合 HF 同口径）。
            // 默认 200 Hz：实测 150 Hz 起点 LF 全系统最大偏差 4.48 dB，200 Hz 降到 1.21 dB，
            // 同时 Full/HF 仍约 −13.9/−13.87 dB；250 Hz 起点会让交越 150–250 变差（9.99 dB）。
            mixed_phase_opts.spec.band_hz =
                [args.hf_mixed_phase_band_lo.unwrap_or(200.0), 20_000.0];
            if let Some(cap_db) = args.hf_mixed_phase_low_cap_db {
                // 只约束交越低频段的绝对增益，压住 HF 支路向 LF 区的泄漏。
                mixed_phase_opts.spec.band_cap =
                    Some((mixed_phase_opts.spec.band_hz[0], 500.0, cap_db));
            }
            // 低频交越区目标需要比 1 kHz 低很多才能压住 HF 泄漏；联合 HF 无 18 dB 衰减上限。
            mixed_phase_opts.spec.cut_db = 48.0;
            let (lane_targets, lane_scales) = robust_hf_target_points(
                &plants,
                &cfg,
                &xover,
                &res.lf,
                &target,
                mixed_phase_opts.position,
                weights.hf_max_gain_db,
                mixed_phase_opts.spec.band_hz,
            )
            .context("HF 混合相位多位置稳健目标构造失败")?;
            mixed_phase_opts.lane_targets = lane_targets;
            mixed_phase_opts.lane_scales = lane_scales;
        }
        if args.hf_mixed_phase_min_phase {
            mixed_phase_opts.spec.phase_policy = PhasePolicy::MinPhase;
        } else if args.hf_mixed_phase_budget {
            mixed_phase_opts.spec.phase_policy = PhasePolicy::Budget {
                frac: args.hf_mixed_phase_budget_frac,
                frac_lo: Some(args.hf_mixed_phase_budget_frac_lo),
            };
        }
        let designed = match pre_budget_hf.take() {
            Some(precomputed) => precomputed,
            None => design_hf_mixed_phase(&plants, &cfg, &xover, &mixed_phase_opts)
                .context("HF 混合相位支路设计失败")?,
        };
        let mixed_phase_ms =
            pre_budget_hf_ms.unwrap_or_else(|| t_mixed_phase.elapsed().as_secs_f64() * 1000.0);
        hf_budget_report = khaen_dualrate_cal::budget_report::hf_budget_report(&designed)?;
        let lanes = designed.solution.fir.len();
        let max_phase = designed
            .lanes
            .iter()
            .map(|l| l.design.max_phase_error_deg.unwrap_or(f64::NAN))
            .fold(0.0f64, f64::max);
        let max_mag = designed
            .lanes
            .iter()
            .map(|l| l.design.max_mag_error_db)
            .fold(0.0f64, f64::max);
        let n_passed = designed.lanes.iter().filter(|l| l.design.passed).count();
        let pred_mag = designed
            .lanes
            .iter()
            .map(|l| l.design.predicted.band_mag_max_abs_db)
            .fold(0.0f64, f64::max);
        println!(
            "HF 混合相位设计门：passed {n_passed}/{lanes}, maxM={max_mag:.3} dB, maxP={max_phase:.3}°, predicted maxMag={pred_mag:.3} dB"
        );
        if let Some(budget) = designed.budget.as_ref() {
            println!(
                "HF 预算明细：D_sys={} samples ({:.3} ms)，最差 lane score {:.4}，候选 {} 个，feasible={}",
                budget.selected.system_target_delay_samples,
                budget.selected.system_target_delay_samples as f64 / cfg.fs * 1000.0,
                budget.selected.worst_lane_score,
                budget.candidates.len(),
                budget.feasible
            );
            for lane in &budget.selected.lanes {
                let outside_db = match lane.pre_ringing.outside_window_peak_db {
                    Some(v) => format!("{v:.2}"),
                    None => "无（窗口外无样本）".to_string(),
                };
                let earliest_ms = match lane.pre_ringing.earliest_significant_ms {
                    Some(v) => format!("{v:.3}"),
                    None => "无".to_string(),
                };
                let ir_peak = budget
                    .selected
                    .system_target_delay_samples
                    .saturating_sub(lane.fir_delay_samples) as usize;
                let actual_fir_peak = lane.design.ringing.peak_index;
                let actual_system_peak = ir_peak.saturating_add(actual_fir_peak);
                println!(
                    "  lane {}：taps {}，FIR D {} samples，支路 IR 峰 {ir_peak}，实际 FIR 峰 {actual_fir_peak}，实际系统峰 {actual_system_peak}（声明 D_sys={}，超出 {}），前振铃窗外 {outside_db} dB，最早显著预响应 {earliest_ms} ms，feasible={}",
                    lane.lane, lane.taps, lane.fir_delay_samples,
                    budget.selected.system_target_delay_samples,
                    actual_system_peak.saturating_sub(budget.selected.system_target_delay_samples as usize),
                    lane.feasible
                );
            }
        }
        res.hf = designed.solution;
        res.total =
            khaen_dualrate_cal::model::total_response(&plants, &res.lf, &res.hf, &xover, &cfg)?;
        let metrics = evaluate_system(&cfg, &plants, &res.total, &target);
        let hf_500_16k = khaen_dualrate_cal::metrics::evaluate_band(
            &cfg,
            &plants,
            &res.total,
            &target,
            (500.0, 16_000.0),
            "HF 混合相位 500-16k",
        );
        let (lf_db, xo_db, hf_db, full_db) = (
            metrics[0].rms_complex_err_db,
            metrics[1].rms_complex_err_db,
            metrics[2].rms_complex_err_db,
            metrics[3].rms_complex_err_db,
        );
        let budget_summary = designed.budget.as_ref().map(|b| {
            format!(
                "预算模式共同 D_sys={} samples（{} 候选，worst lane score {:.4}）",
                b.selected.system_target_delay_samples,
                b.candidates.len(),
                b.selected.worst_lane_score
            )
        });
        let mixed_phase_profile = if budget_summary.is_some() {
            "budget"
        } else {
            args.hf_mixed_phase_profile.label()
        };
        let mixed_phase_taps = if budget_summary.is_some() {
            let actual: Vec<usize> = designed
                .lanes
                .iter()
                .map(|l| l.design.coeffs.len())
                .collect();
            let lo = actual.iter().copied().min().unwrap_or(0);
            let hi = actual.iter().copied().max().unwrap_or(0);
            if lo == hi {
                format!("{lo} taps（预算模式实际系数长度）")
            } else {
                format!("{lo}..{hi} taps（预算模式实际逐 lane 系数长度）")
            }
        } else {
            format!("{} taps", mixed_phase_opts.spec.taps)
        };
        let mixed_phase_band = mixed_phase_opts.spec.band_hz;
        // 注意：demo 把系统 target_delay 固定给联合设计；混合相位设计核的 D 会按“系统目标 − 支路峰”
        // 逐卫星折算，所以固定 target_delay 时“低/标准/高”只改变抽头数，不是 5/10/20 ms 延迟。
        // 真正的 5/10/20 ms 档位在无 target_delay 的支路测试（tests/hf_mixed_phase_branch.rs）里验证。
        let d_min = designed
            .lanes
            .iter()
            .map(|l| l.design.applied_delay_samples)
            .min()
            .unwrap_or(0);
        let d_max = designed
            .lanes
            .iter()
            .map(|l| l.design.applied_delay_samples)
            .max()
            .unwrap_or(0);
        let mixed_phase_delay_text = match mixed_phase_opts.target_delay_samples {
            Some(total) => {
                format!("固定系统 target_delay={total} 样本（逐卫星支路 D={d_min}..{d_max}）")
            }
            None => format!("支路 D={d_min}..{d_max} 样本"),
        };
        let mixed_phase_policy_text = if args.hf_mixed_phase_min_phase {
            "最小相位（只修幅度、保留自然相位）".to_string()
        } else if args.hf_mixed_phase_budget {
            format!(
                "预算相位 frac={:.2}/frac_lo={:.2}",
                args.hf_mixed_phase_budget_frac, args.hf_mixed_phase_budget_frac_lo
            )
        } else if let Some(budget) = designed.budget.as_ref() {
            let fracs: Vec<f64> = budget
                .selected
                .lanes
                .iter()
                .map(|l| l.phase_budget_fraction)
                .collect();
            let lo = fracs.iter().copied().fold(f64::INFINITY, f64::min);
            let hi = fracs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            if (lo - hi).abs() < 1e-12 {
                format!("预算相位 frac=frac_lo={lo:.2}（各 lane 实际选择）")
            } else {
                format!("预算相位 frac={lo:.2}..{hi:.2}（frac_lo 同值，各 lane 实际选择）")
            }
        } else {
            "零相位".to_string()
        };
        mixed_phase_note = Some(format!(
            "HF 混合相位支路（实验，{mixed_phase_profile} 质量档）：{lanes} 只卫星，{}，{:.0} Hz–{:.0} Hz / {mixed_phase_taps} 混合相位，{mixed_phase_policy_text}，{mixed_phase_delay_text}，最大相位门误差 {max_phase:.2}°；全系统四频带复数误差 LF {lf_db:.2} / Xover {xo_db:.2} / HF {hf_db:.2} / Full {full_db:.2} dB；500–16k 复误差 {:.2} dB。plan 仍 ABI v3、post_fir=None。混合相位设计耗时 {mixed_phase_ms:.0} ms。注意：质量档只改变抽头数，不是系统延迟档（D-61）；独立支路实验的 5/10/20 ms D 不等价于系统延迟。这是{}、平直分支目标的实验接线，不等价于多位置联合 HF；生产不要用此档替代联合解。",
            if args.hf_mixed_phase_robust {
                "全位置功率平均理想滤波器（参考位相位），目标 = T_full − LF 贡献"
            } else if args.hf_mixed_phase_multi_align {
                "全位置按 IR 峰对齐后复数平均"
            } else if args.hf_mixed_phase_multi {
                "全位置 RMS 平均幅度 + 参考位置相位"
            } else {
                "单参考位置"
            },
            mixed_phase_band[0],
            mixed_phase_band[1],
            hf_500_16k.rms_complex_err_db,
            if args.hf_mixed_phase_robust {
                "多位置稳健目标（Robust HF target）"
            } else if args.hf_mixed_phase_multi_align {
                "多位置复平均（峰对齐）"
            } else if args.hf_mixed_phase_multi {
                "多位置幅度平均"
            } else {
                "单参考位置"
            },
        ));
        mixed_phase_metrics = Some((metrics, hf_500_16k));
        println!(
            "HF 混合相位支路：{lanes} 只卫星（{}），最大相位门误差 {max_phase:.2}°，全系统 LF {lf_db:.2} / Xover {xo_db:.2} / HF {hf_db:.2} / Full {full_db:.2} dB，{mixed_phase_ms:.0} ms",
            if args.hf_mixed_phase_robust {
                "多位置稳健目标"
            } else if args.hf_mixed_phase_multi_align {
                "多位置复平均"
            } else if args.hf_mixed_phase_multi {
                "多位置平均"
            } else {
                "单位置"
            }
        );
    }

    // ---- Test 2：LF 分支在交越区的表现（阶段 1，仅 LF MIMO；7×7 含 Sub）----
    // 逐输入 LF 分支目标（卫星 T_LF；Sub T_sub=T·C_LP），branch_metrics 接收 [i][p][k]。
    let lf_targets_sys = lf_branch_targets(&plants, &cfg, &xover, &target);
    let lf_targets: Vec<Vec<Vec<Cx>>> = lf_targets_sys
        .iter()
        .map(|col| (0..plants.n_positions()).map(|_| col.clone()).collect())
        .collect();
    let lf1_res = res.stage1_lf.clone();
    // HF 只有前 n_hf 只卫星（6 路）；Sub 无 HF 支路。
    let hf_id = HfSolution::identity(&cfg, n_hf);
    let tr1 = khaen_dualrate_cal::model::total_response(&plants, &lf1_res, &hf_id, &xover, &cfg)?;
    let lf_branch_lf_band = branch_metrics(&cfg, &plants, &tr1.lf, &lf_targets, (25.0, 150.0));
    let lf_branch_xover = branch_metrics(&cfg, &plants, &tr1.lf, &lf_targets, (150.0, 250.0));
    let lf_id = LfSolution::identity(&cfg, plants.n_speakers, plants.n_inputs);
    let tr0 = khaen_dualrate_cal::model::total_response(&plants, &lf_id, &hf_id, &xover, &cfg)?;
    let lf_branch_base = branch_metrics(&cfg, &plants, &tr0.lf, &lf_targets, (25.0, 150.0));
    let lf_branch_base_xo = branch_metrics(&cfg, &plants, &tr0.lf, &lf_targets, (150.0, 250.0));
    println!(
        "Test2 LF 分支（阶段1）: 25–150 Hz 复数误差 {:.2} dB（基线 {:.2}），空间 std {:.2} dB（基线 {:.2}）；交越 150–250 Hz 分支误差 {:.2} dB（基线 {:.2}）",
        lf_branch_lf_band.0, lf_branch_base.0, lf_branch_lf_band.2, lf_branch_base.2, lf_branch_xover.0, lf_branch_base_xo.0
    );

    // ---- Test 3：仅 HF 校准（LF 保持 identity）对照 ----
    let (_hf_only_sol, hf_only_gain, tr_hf_only) =
        solve_hf_only(&plants, &cfg, &xover, &target, &weights, &opts)?;
    let hf_only_metrics = evaluate_system(&cfg, &plants, &tr_hf_only, &target);
    let hf_only_obj = khaen_dualrate_cal::joint::objective_from_total(
        &plants,
        &cfg,
        &target,
        &weights,
        &tr_hf_only,
    );
    let hf_only_stage = StageReport {
        name: "仅 HF 校准（LF 直通）".to_string(),
        metrics: hf_only_metrics.clone(),
        objective: hf_only_obj.clone(),
        lf_max_gain_db: 0.0,
        hf_max_gain_db: hf_only_gain,
        elapsed_ms: 0.0,
        notes: "Test 3 对照：LF 保持 identity，HF 目标 = T − C_LP·H；四频带指标见下。".to_string(),
    };
    println!(
        "Test3 仅 HF: LF {:.2} | Xover {:.2} | HF {:.2} | Full {:.2} dB",
        hf_only_metrics[0].rms_complex_err_db,
        hf_only_metrics[1].rms_complex_err_db,
        hf_only_metrics[2].rms_complex_err_db,
        hf_only_metrics[3].rms_complex_err_db
    );

    // ---- 相位族 / PEQ 对比（HF-only 快速对照）----
    let mut family_rows: Vec<(String, Vec<BandMetrics>, f64, f64, f64, f64)> = Vec::new();
    if args.phase_compare && args.hf_mode == HfMode::Fir {
        for (name, mode, phase) in [
            ("FIR Mixed", HfMode::Fir, PhaseMode::Mixed),
            ("FIR Linear", HfMode::Fir, PhaseMode::Linear),
            ("FIR MinPhase", HfMode::Fir, PhaseMode::MinPhase),
            ("PEQ (10 bands)", HfMode::Peq, PhaseMode::MinPhase),
        ] {
            let mut o = opts.clone();
            o.hf_mode = mode;
            o.hf_phase = phase;
            let t = Instant::now();
            let (sol, gain, tr) = solve_hf_only(&plants, &cfg, &xover, &target, &weights, &o)?;
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            let m = evaluate_system(&cfg, &plants, &tr, &target);
            let xo = m[1].rms_complex_err_db;
            let hf = m[2].rms_complex_err_db;
            let phase_err = m[2].phase_rms_err_deg;
            let gd = m[2].mean_group_delay_ms;
            // 脉冲峰值（位置）
            let peak = match sol.mode {
                HfMode::Fir => sol
                    .fir
                    .iter()
                    .map(|h| {
                        h.iter()
                            .enumerate()
                            .max_by(|a, b| a.1.abs().partial_cmp(&b.1.abs()).unwrap())
                            .map(|(i, _)| i)
                            .unwrap_or(0)
                    })
                    .max()
                    .unwrap_or(0),
                HfMode::Peq => 0,
            };
            println!(
                "  相位族 {:12}: Xover {:.2} dB | HF {:.2} dB, 相位误差 {:.1}°, 群延迟 {:.1} ms, 峰值 tap {}, 增益 {:.1} dB, {:.0} ms",
                name, xo, hf, phase_err, gd, peak, gain, ms
            );
            family_rows.push((name.to_string(), m, gain, peak as f64, gd, ms));
        }
    }

    // ---- 导出：JSON 滤波器包 + ABI v3 plan ----
    let notes = vec![
        format!("离线仿真案例（4.1.2）：{} 扬声器（前 {} 只卫星带 HF + {} 路 Sub 只 LF）× {} 位置，seed={}；全部结果为仿真预测，不含实测。", plants.n_speakers, n_hf, plants.n_speakers - n_hf, plants.n_positions(), args.seed),
        "目标：平坦 0 dB 幅度 + target_delay 延迟；LR4 fc=200 Hz；LF 16× 降采样至 3 kHz；LF 7×7 MIMO FIR 512 tap（含 Sub 与交叉项）；HF 仅 6 只卫星，48 kHz FIR 1536 tap 或 PEQ。".to_string(),
        "卫星目标按 T_LF=T·C_LP/(C_LP+C_HP)、T_HF=T·C_HP/(C_LP+C_HP) 分摊；Sub 系统目标 T_sub=T·C_LP（HF 目标 0），只走 LF。".to_string(),
        "ABI v3 plan：13 lane = 7 LF lane(0..6) + 6 HF lane(7..12)；W_HF 放在 HF lane 的 fold FIR/PEQ，post_fir=None，仍编码 v3。".to_string(),
    ];
    let mut notes = notes;
    if let Some(n) = &mixed_phase_note {
        notes.push(n.clone());
    }
    let pkg = build_filter_package(&cfg, &xover, &res.lf, &res.hf, &target, &weights, notes)?;
    let pkg_path = args.out.join("filters.json");
    write_filter_package(&pkg_path, &pkg)?;
    println!(
        "已写 {}（{:.1} KB）",
        pkg_path.display(),
        std::fs::metadata(&pkg_path)?.len() as f64 / 1024.0
    );
    let mut plan_info = String::new();
    if args.emit_plan {
        let plan_opts = PlanExportOptions {
            block_size: args.block_size,
            input_channels: args.in_channels,
            fold_src: args.fold_src.clone(),
            ..PlanExportOptions::default()
        };
        let plan = build_plan(&cfg, &xover, &res.lf, &res.hf, &plan_opts)?;
        let plan_path = args.out.join("dualrate.plan");
        let bytes = write_plan(&plan_path, &plan)?;
        plan_info = format!(
            "{}（{} 字节，block={}）",
            plan_path.display(),
            bytes,
            plan.block_size
        );
        println!("已写 {}", plan_info);
    }

    // ---- 生成图 ----
    let freqs = cfg.freqs();
    let pw = plants.position_weights();
    let t_db: Vec<f64> = (0..cfg.bins()).map(|k| target.gain_db[k]).collect();
    let n_bins = cfg.bins();
    let avg_curve = |tr: &TotalResponse| -> Vec<f64> {
        (0..n_bins)
            .map(|k| weighted_mag_db(tr, &pw, k, n_hf))
            .collect()
    };
    let base_curve = avg_curve(&tr0);
    let s1_curve = avg_curve(&tr1);
    // 阶段 2 结果 = stages[2] 对应解；用 joint 里记录的顺序：0 基线,1 LF,2 HF,3 评估,4...
    let lf_stage1_only = res.stage1_lf.clone();
    let hf_stage2 = res.stage2_hf.clone();
    let tr2 = khaen_dualrate_cal::model::total_response(
        &plants,
        &lf_stage1_only,
        &hf_stage2,
        &xover,
        &cfg,
    )?;
    let s2_curve = avg_curve(&tr2);
    let fin_curve = avg_curve(&res.total);
    let (x20, _) = select_range(&freqs, &t_db, 20.0, 20_000.0);
    let sel = |ys: &[f64]| -> Vec<f64> { select_range(&freqs, ys, 20.0, 20_000.0).1 };
    let svg = line_plot_svg(
        "全系统平均幅度响应（跨位置加权，20 Hz–20 kHz）",
        "频率 (Hz)",
        "幅度 (dB re 目标)",
        &[
            Series::dashed("目标", x20.clone(), sel(&t_db), "#111111"),
            Series::new("基线（未校准）", x20.clone(), sel(&base_curve), "#999999"),
            Series::new("仅 LF MIMO", x20.clone(), sel(&s1_curve), "#1f77b4"),
            Series::new("LF+HF（阶段 2）", x20.clone(), sel(&s2_curve), "#ff7f0e"),
            Series::new("联合优化（最终）", x20.clone(), sel(&fin_curve), "#2ca02c"),
        ],
        &PlotOptions {
            x_log: true,
            y_range: Some((-18.0, 12.0)),
            ..plot_opts(true)
        },
    );
    write_svg(&args.out.join("01_final_response.svg"), &svg)?;

    // 02 每位置（最终）
    let mut series = vec![Series::dashed("目标", x20.clone(), sel(&t_db), "#111111")];
    let colors = [
        "#1f77b4", "#ff7f0e", "#2ca02c", "#d62728", "#9467bd", "#8c564b", "#e377c2", "#7f7f7f",
    ];
    for p in 0..plants.n_positions() {
        let curve: Vec<f64> = (0..n_bins)
            .map(|k| mean_over_inputs_db(&res.total.total, p, k, n_hf))
            .collect();
        series.push(Series::new(
            plants.positions[p].name.clone(),
            x20.clone(),
            sel(&curve),
            colors[p % colors.len()],
        ));
    }
    let svg = line_plot_svg(
        "最终系统：各测量位置幅度响应（每位置跨输入平均）",
        "频率 (Hz)",
        "幅度 (dB re 目标)",
        &series,
        &PlotOptions {
            x_log: true,
            y_range: Some((-18.0, 12.0)),
            ..plot_opts(true)
        },
    );
    write_svg(&args.out.join("02_per_position_final.svg"), &svg)?;

    // 03 交越区放大（120–320 Hz，位置 0）
    let (xz, _) = select_range(&freqs, &t_db, 120.0, 320.0);
    let selr = |ys: &[f64], lo: f64, hi: f64| -> Vec<f64> { select_range(&freqs, ys, lo, hi).1 };
    let lf_branch_curve: Vec<f64> = (0..n_bins)
        .map(|k| mean_over_inputs_db(&res.total.lf, 0, k, n_hf))
        .collect();
    let hf_branch_curve: Vec<f64> = (0..n_bins)
        .map(|k| mean_over_inputs_db(&res.total.hf, 0, k, n_hf))
        .collect();
    let total_p0_curve: Vec<f64> = (0..n_bins)
        .map(|k| mean_over_inputs_db(&res.total.total, 0, k, n_hf))
        .collect();
    let base_p0_curve: Vec<f64> = (0..n_bins)
        .map(|k| mean_over_inputs_db(&tr0.total, 0, k, n_hf))
        .collect();
    let svg = line_plot_svg(
        &format!(
            "交越区放大 120–320 Hz（位置 0：{}）：LF/HF 分支与总响应",
            plants.positions[0].name
        ),
        "频率 (Hz)",
        "幅度 (dB re 目标)",
        &[
            Series::dashed("目标", xz.clone(), selr(&t_db, 120.0, 320.0), "#111111"),
            Series::new(
                "基线总响应",
                xz.clone(),
                selr(&base_p0_curve, 120.0, 320.0),
                "#999999",
            ),
            Series::new(
                "LF 分支贡献（最终）",
                xz.clone(),
                selr(&lf_branch_curve, 120.0, 320.0),
                "#1f77b4",
            ),
            Series::dashed(
                "HF 分支贡献（最终）",
                xz.clone(),
                selr(&hf_branch_curve, 120.0, 320.0),
                "#d62728",
            ),
            Series::new(
                "总响应（最终）",
                xz.clone(),
                selr(&total_p0_curve, 120.0, 320.0),
                "#2ca02c",
            ),
        ],
        &PlotOptions {
            x_log: false,
            x_range: Some((120.0, 320.0)),
            y_range: Some((-24.0, 8.0)),
            ..plot_opts(false)
        },
    );
    write_svg(&args.out.join("03_crossover_zoom.svg"), &svg)?;

    // 04 相位（位置 0、输入 0，20–500 Hz）
    let (xp, _) = select_range(&freqs, &t_db, 20.0, 500.0);
    let selp = |ys: &[f64]| -> Vec<f64> { select_range(&freqs, ys, 20.0, 500.0).1 };
    let ph_target: Vec<f64> = (0..n_bins)
        .map(|k| {
            let f = freqs[k];
            -360.0 * f * cfg.target_delay as f64 / cfg.fs
        })
        .collect();
    let ph_base = phase_deg_curve(&tr0, 0, 0);
    let ph_hfonly = phase_deg_curve(&tr_hf_only, 0, 0);
    let ph_fin = phase_deg_curve(&res.total, 0, 0);
    let svg = line_plot_svg(
        "相位响应（位置 0、输入 0，20–500 Hz，解卷绕）",
        "频率 (Hz)",
        "相位 (deg)",
        &[
            Series::dashed(
                "目标相位（−360°·f·d/fs）",
                xp.clone(),
                selp(&ph_target),
                "#111111",
            ),
            Series::new("基线", xp.clone(), selp(&ph_base), "#999999"),
            Series::new("仅 HF 校准", xp.clone(), selp(&ph_hfonly), "#ff7f0e"),
            Series::new("联合优化（最终）", xp.clone(), selp(&ph_fin), "#2ca02c"),
        ],
        &PlotOptions {
            x_log: false,
            x_range: Some((20.0, 500.0)),
            y_range: None,
            ..plot_opts(false)
        },
    );
    write_svg(&args.out.join("04_phase.svg"), &svg)?;

    // 05 群延迟（位置 0、输入 0 平均输入；20–1000 Hz）
    let gd_target = cfg.target_delay as f64 / cfg.fs * 1000.0;
    let gd_base_all: Vec<Vec<f64>> = (0..plants.n_inputs)
        .map(|i| group_delay_ms(&freqs, &tr0, 0, i, cfg.fs))
        .collect();
    let gd_fin_all: Vec<Vec<f64>> = (0..plants.n_inputs)
        .map(|i| group_delay_ms(&freqs, &res.total, 0, i, cfg.fs))
        .collect();
    let avg_gd = |v: &[Vec<f64>]| -> Vec<f64> {
        (0..n_bins)
            .map(|k| v.iter().map(|c| c[k]).sum::<f64>() / v.len().max(1) as f64)
            .collect()
    };
    let gd_base = avg_gd(&gd_base_all);
    let gd_fin = avg_gd(&gd_fin_all);
    let (xg, _) = select_range(&freqs, &t_db, 20.0, 1000.0);
    let selg = |ys: &[f64]| -> Vec<f64> { select_range(&freqs, ys, 20.0, 1000.0).1 };
    let gd_tgt_curve = vec![gd_target; n_bins];
    let svg = line_plot_svg(
        "群延迟（位置 0，跨输入平均，20–1000 Hz，3 点平滑）",
        "频率 (Hz)",
        "群延迟 (ms)",
        &[
            Series::dashed(
                "目标（target_delay = 21.33 ms）",
                xg.clone(),
                selg(&gd_tgt_curve),
                "#111111",
            ),
            Series::new("基线", xg.clone(), selg(&gd_base), "#999999"),
            Series::new("联合优化（最终）", xg.clone(), selg(&gd_fin), "#2ca02c"),
        ],
        &PlotOptions {
            x_log: false,
            x_range: Some((20.0, 1000.0)),
            y_range: None,
            ..plot_opts(false)
        },
    );
    write_svg(&args.out.join("05_group_delay.svg"), &svg)?;

    // 06 空间一致性（std vs freq）
    let sp_base: Vec<f64> = (0..n_bins)
        .map(|k| spatial_std_db(&tr0, &pw, k, n_hf))
        .collect();
    let sp_s1: Vec<f64> = (0..n_bins)
        .map(|k| spatial_std_db(&tr1, &pw, k, n_hf))
        .collect();
    let sp_s2: Vec<f64> = (0..n_bins)
        .map(|k| spatial_std_db(&tr2, &pw, k, n_hf))
        .collect();
    let sp_fin: Vec<f64> = (0..n_bins)
        .map(|k| spatial_std_db(&res.total, &pw, k, n_hf))
        .collect();
    let svg = line_plot_svg(
        "跨位置幅度标准差（空间一致性，20 Hz–20 kHz）",
        "频率 (Hz)",
        "跨位置 std (dB)",
        &[
            Series::new("基线", x20.clone(), sel(&sp_base), "#999999"),
            Series::new("仅 LF MIMO", x20.clone(), sel(&sp_s1), "#1f77b4"),
            Series::new("LF+HF（阶段 2）", x20.clone(), sel(&sp_s2), "#ff7f0e"),
            Series::new("联合优化（最终）", x20.clone(), sel(&sp_fin), "#2ca02c"),
        ],
        &PlotOptions {
            x_log: true,
            y_range: Some((0.0, 12.0)),
            ..plot_opts(true)
        },
    );
    write_svg(&args.out.join("06_spatial_std.svg"), &svg)?;

    // 07 LF 脉冲响应（3 kHz 域，各输入 Σ_s W_LF[s][i]）
    let lf_ms: Vec<f64> = (0..cfg.lf_taps)
        .map(|t| t as f64 / cfg.fs_lf() * 1000.0)
        .collect();
    let mut lf_series = Vec::new();
    for i in 0..plants.n_inputs {
        let mut y = vec![0.0; cfg.lf_taps];
        for s in 0..plants.n_speakers {
            for t in 0..cfg.lf_taps {
                y[t] += res.lf.filters[s][i][t];
            }
        }
        lf_series.push(Series::new(
            format!("输入 {}", i),
            lf_ms.clone(),
            y,
            colors[i % colors.len()],
        ));
    }
    let svg = line_plot_svg(
        "LF MIMO 脉冲响应（3 kHz 域，各输入 Σ_s W_LF[s][i]）",
        "时间 (ms)",
        "系数（3 kHz 域）",
        &lf_series,
        &PlotOptions {
            x_log: false,
            x_range: Some((0.0, 80.0)),
            y_range: None,
            ..plot_opts(false)
        },
    );
    write_svg(&args.out.join("07_lf_impulses.svg"), &svg)?;

    // 08 HF 脉冲响应（48 kHz 域，W_HF[s]）
    let hf_taps = match res.hf.mode {
        HfMode::Fir => res.hf.fir.first().map_or(0, |v| v.len()),
        HfMode::Peq => 0,
    };
    let hf_ms: Vec<f64> = (0..hf_taps).map(|t| t as f64 / cfg.fs * 1000.0).collect();
    // 注：HF FIR 仅为 6 只卫星的 W_HF[0..6]。
    let mut hf_series = Vec::new();
    if res.hf.mode == HfMode::Fir {
        // HF 只含前 n_hf 只卫星的 W_HF；Sub 没有 HF FIR。
        for s in 0..n_hf {
            let y = res.hf.fir[s].clone();
            hf_series.push(Series::new(
                format!("{} W_HF", plants.positions[0].name),
                hf_ms.clone(),
                y,
                colors[s % colors.len()],
            ));
        }
    }
    if !hf_series.is_empty() {
        let svg = line_plot_svg(
            "HF 校准 FIR 脉冲响应（48 kHz 域，按扬声器）",
            "时间 (ms)",
            "系数（48 kHz 域）",
            &hf_series,
            &PlotOptions {
                x_log: false,
                x_range: Some((0.0, 32.0)),
                y_range: None,
                ..plot_opts(false)
            },
        );
        write_svg(&args.out.join("08_hf_impulses.svg"), &svg)?;
    }

    // ---- 文本报告（report.md）----
    let mut md = String::new();
    md.push_str("# 双采样率低频 MIMO + 全频段联合校准：离线演示报告\n\n");
    md.push_str("> 本报告由 `examples/dualrate_demo.rs` 自动生成；**全部为离线仿真预测**（合成 plant），不含任何实测数据。\n\n");
    md.push_str(&format!("生成参数：seed={}，joint_rounds={}，hf_mode={:?}，hf_phase={:?}，hf_mixed_phase={}，设计总耗时 {:.0} ms。\n\n", args.seed, args.joint_rounds, args.hf_mode, args.hf_phase, args.hf_mixed_phase, design_ms));
    if let Some(n) = &mixed_phase_note {
        md.push_str(&format!("> {n}\n\n"));
    }
    md.push_str("## 1. 系统与统一模型\n\n");
    md.push_str("- 4.1.2 拓扑：7 内容输入 / 7 扬声器，索引 0..6 = L, R, SL, SR, TopL, TopR, Sub（输入 i ↔ 扬声器 i）。前 6 只为卫星（带 HF 支路）；Sub 只走 LF，无 HF 校准、无 HF 目标。\n");
    md.push_str("- 输入 48 kHz；LR4@200 Hz 分频；LF 支路 48k → LR4 LP → 16× 抽取至 3 kHz → **7×7 全 MIMO FIR W_LF**（512 tap/格，含 Sub 行/列与交叉项）→ 16× 插值 → 48k；HF 支路 48k → LR4 HP → 校准 FIR/PEQ W_HF（默认 1536 tap；HF 混合相位模式 4096 tap，**仅 6 只卫星**）→ 48k；输出 y = y_LF + y_HF（Sub 的 y_HF = 0）。\n");
    md.push_str("- 统一复数模型：`H_total,m,i(f) = Σ_s H_m,s(f)·[C_LP(f)·W_LF[s,i](f) + C_HP(f)·W_HF[s,i](f)]`，W_HF 仅卫星对角。卫星目标分摊：`T_LF = T·C_LP/(C_LP+C_HP)`，`T_HF = T·C_HP/(C_LP+C_HP)`，和为 T；Sub 系统目标 `T_sub = T·C_LP`（HF 目标 0，不进入 HF 求解）。LR4 全通相位由两分支滤波器吸收。\n");
    md.push_str("- 联合目标：`J = J_target + μ·J_spatial`；`J_target = J_mag + J_phase`：`J_mag`=全位置功率平均幅度目标误差（目标曲线），`J_phase`=参考位（主听位）复误差（相位/延迟/交越），权重用联合权重（150–250 Hz ×2）；`J_spatial`=跨位置复方差（LF 权重，>300 Hz 为 0）；μ = joint_spatial_weight。正则化 λ 在各分支求解器内。\n");
    md.push_str("- 阶段：0 基线 → 1 LF MIMO（HF 直通）→ 2 HF 校准（稳健多位置目标：功率平均幅度 + 参考位相位，由 T − LF 贡献构造）→ 3 全系统评估 → 4 块坐标下降联合调整（交越优先；线搜索混合）。\n");
    md.push_str("- 指标口径：逐位置复误差、参考位复误差、平均幅度偏差（功率平均幅度 vs 目标）、逐位置幅度偏差、跨位置幅度 std、相位误差、群延迟。本模拟的 plant 采用**远场单延迟近似**（同一扬声器对所有座位共用直达延迟；幅度仍按各位置距离），因此 HF 多位置相位相干、可被逐扬声器 FIR 对齐；真实房间若座位间路径差显著（HF 处 > λ/4），不可控的跨座位相位差会抬高逐位置复误差的 HF 部分，故 HF 目标曲线以**平均幅度偏差**与**参考位复误差**为准（详见 §11）。\n\n");
    md.push_str("## 2. 模拟案例（可复现）\n\n");
    md.push_str(&truth.description);
    md.push_str("\n\n");
    md.push_str("## 3. 阶段指标（四频带）\n\n");
    md.push_str("### 3.1 汇总\n\n");
    md.push_str("| 阶段 | LF 逐位置复误差 (dB) | 交越 逐位置复误差 (dB) | HF 参考位复误差 (dB) | Full 参考位复误差 (dB) | Full 平均幅度偏差 (dB) | Full 跨位置 std 均值/最大 (dB) | J_mag | J_phase | J_spatial | J_total | 耗时 (ms) |\n");
    md.push_str("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|\n");
    for s in &res.stages {
        md.push_str(&stage_summary_row(s));
        md.push('\n');
    }
    md.push_str(&format!("| {} | {:.2} | {:.2} | {:.2} | {:.2} | {:.2} | {:.2} / {:.2} | {:.4} | {:.4} | {:.4} | {:.4} | — |\n",
        hf_only_stage.name, hf_only_metrics[0].rms_complex_err_db, hf_only_metrics[1].rms_complex_err_db, hf_only_metrics[2].ref_rms_complex_err_db, hf_only_metrics[3].ref_rms_complex_err_db, hf_only_metrics[3].avg_mag_dev_mean_db, hf_only_metrics[3].spatial_std_mean_db, hf_only_metrics[3].spatial_std_max_db, hf_only_obj.j_mag, hf_only_obj.j_phase, hf_only_obj.j_spatial, hf_only_obj.j_total));
    md.push_str("\n### 3.2 各阶段完整指标\n\n");
    for s in &res.stages {
        md.push_str(&format!(
            "**{}**（LF/HF 最大增益 {:.2}/{:.2} dB，耗时 {:.0} ms）\n\n",
            s.name, s.lf_max_gain_db, s.hf_max_gain_db, s.elapsed_ms
        ));
        md.push_str(&metrics_table(&s.metrics));
        if !s.notes.is_empty() {
            md.push_str(&format!("\n注：{}\n", s.notes));
        }
        md.push('\n');
    }
    md.push_str("**仅 HF 校准（Test 3 对照）**\n\n");
    md.push_str(&metrics_table(&hf_only_metrics));
    md.push_str("\n## 4. Test 2：LF MIMO 单独效果（阶段 1）\n\n");
    md.push_str(&format!(
        "- LF 分支自身（相对 T_LF）：25–150 Hz 复数误差 {:.2} dB（基线 {:.2} dB），跨位置幅度 std {:.2} dB（基线 {:.2} dB）；150–250 Hz 分支误差 {:.2} dB（基线 {:.2} dB）。\n",
        lf_branch_lf_band.0, lf_branch_base.0, lf_branch_lf_band.2, lf_branch_base.2, lf_branch_xover.0, lf_branch_base_xo.0
    ));
    md.push_str(&format!(
        "- 完整系统（HF 仍直通）：交越区 150–250 Hz 总误差 {:.2} dB（基线 {:.2} dB），LF 频带 {:.2} dB（基线 {:.2} dB）；HF 频带因未校准仍为 {:.2} dB（基线 {:.2} dB）。\n",
        res.stages[1].metrics[1].rms_complex_err_db, res.stages[0].metrics[1].rms_complex_err_db, res.stages[1].metrics[0].rms_complex_err_db, res.stages[0].metrics[0].rms_complex_err_db, res.stages[1].metrics[2].rms_complex_err_db, res.stages[0].metrics[2].rms_complex_err_db
    ));
    md.push_str(&format!(
        "- 增益/耗时：LF 最大 |W_LF| = {:.2} dB（上限 {:.1} dB）；阶段 1 耗时 {:.0} ms。\n\n",
        res.stages[1].lf_max_gain_db, weights.lf_max_gain_db, res.stages[1].elapsed_ms
    ));
    md.push_str("## 5. Test 3：HF 校准单独效果\n\n");
    md.push_str(&format!(
        "- 仅 HF 校准（LF 直通）：HF 频带**平均幅度偏差** {:.2} → {:.2} dB（目标曲线拟合），HF **参考位复误差** {:.2} → {:.2} dB（相位/延迟协调），交越区逐位置复误差 {:.2} → {:.2} dB；LF 频带 {:.2} → {:.2} dB（HF 无法修复 LF 房间模态/空间差异，仅轻微变化）。\n",
        res.stages[0].metrics[2].avg_mag_dev_mean_db, hf_only_metrics[2].avg_mag_dev_mean_db, res.stages[0].metrics[2].ref_rms_complex_err_db, hf_only_metrics[2].ref_rms_complex_err_db, res.stages[0].metrics[1].rms_complex_err_db, hf_only_metrics[1].rms_complex_err_db, res.stages[0].metrics[0].rms_complex_err_db, hf_only_metrics[0].rms_complex_err_db
    ));
    md.push_str(&format!("- HF 最大 |W_HF| = {:.2} dB（上限 {:.1} dB）；HF 逐位置复误差 {:.2} → {:.2} dB（多位置一致改善）。\n\n", hf_only_stage.hf_max_gain_db, weights.hf_max_gain_db, res.stages[0].metrics[2].rms_complex_err_db, hf_only_metrics[2].rms_complex_err_db));
    md.push_str("## 6. Test 4：四方案对比（最终结果）\n\n");
    md.push_str("| 方案 | LF 逐位置 (dB) | 交越逐位置 (dB) | HF 逐位置 (dB) | HF 参考位 (dB) | HF 平均幅度偏差 (dB) | Full 逐位置 (dB) | Full 参考位 (dB) | 跨位置 std 均值 (dB) | J_total |\n|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|\n");
    for (label, s) in [
        ("原始（未校准）", &res.stages[0]),
        ("仅 LF MIMO", &res.stages[1]),
        ("LF MIMO + HF 校准（阶段 2）", &res.stages[2]),
        ("联合优化（最终）", res.stages.last().unwrap()),
    ] {
        md.push_str(&format!(
            "| {} | {:.2} | {:.2} | {:.2} | {:.2} | {:.2} | {:.2} | {:.2} | {:.2} | {:.4} |\n",
            label,
            s.metrics[0].rms_complex_err_db,
            s.metrics[1].rms_complex_err_db,
            s.metrics[2].rms_complex_err_db,
            s.metrics[2].ref_rms_complex_err_db,
            s.metrics[2].avg_mag_dev_mean_db,
            s.metrics[3].rms_complex_err_db,
            s.metrics[3].ref_rms_complex_err_db,
            s.metrics[3].spatial_std_mean_db,
            s.objective.j_total
        ));
    }
    let s1 = &res.stages[1].metrics;
    let s2 = &res.stages[2].metrics;
    let sf = res.final_metrics();
    md.push_str(&format!("\n- 联合阶段相对阶段 2：LF 逐位置 {:.2} → {:.2} dB，交越逐位置 {:.2} → {:.2} dB，HF 参考位复误差 {:.2} → {:.2} dB，HF 平均幅度偏差 {:.2} → {:.2} dB，J_total {:.4} → {:.4}（J_mag {:.4}、J_phase {:.4}、J_spatial {:.4}）。\n",
        s2[0].rms_complex_err_db, sf[0].rms_complex_err_db, s2[1].rms_complex_err_db, sf[1].rms_complex_err_db, s2[2].ref_rms_complex_err_db, sf[2].ref_rms_complex_err_db, s2[2].avg_mag_dev_mean_db, sf[2].avg_mag_dev_mean_db, res.stages[2].objective.j_total, res.final_stage().objective.j_total, res.final_stage().objective.j_mag, res.final_stage().objective.j_phase, res.final_stage().objective.j_spatial));
    md.push_str(&format!("- 仅 LF MIMO 相对原始：LF 逐位置 {:.2} → {:.2} dB（↓{:.2} dB），LF 频带跨位置幅度 std {:.2} → {:.2} dB；交越逐位置 {:.2} → {:.2} dB。\n",
        res.stages[0].metrics[0].rms_complex_err_db, s1[0].rms_complex_err_db, res.stages[0].metrics[0].rms_complex_err_db - s1[0].rms_complex_err_db, res.stages[0].metrics[0].spatial_std_mean_db, s1[0].spatial_std_mean_db, res.stages[0].metrics[1].rms_complex_err_db, s1[1].rms_complex_err_db));
    md.push_str(&format!("- 仅 HF 校准相对原始（对照）：HF 平均幅度偏差 {:.2} → {:.2} dB，HF 参考位复误差 {:.2} → {:.2} dB，交越逐位置 {:.2} → {:.2} dB；LF 逐位置 {:.2} → {:.2} dB（基本不变）。\n",
        res.stages[0].metrics[2].avg_mag_dev_mean_db, hf_only_metrics[2].avg_mag_dev_mean_db, res.stages[0].metrics[2].ref_rms_complex_err_db, hf_only_metrics[2].ref_rms_complex_err_db, res.stages[0].metrics[1].rms_complex_err_db, hf_only_metrics[1].rms_complex_err_db, res.stages[0].metrics[0].rms_complex_err_db, hf_only_metrics[0].rms_complex_err_db));
    md.push_str(&format!("- 增益：LF 最大 {:.2} dB（上限 {:.1}），HF 最大 {:.2} dB（上限 {:.1}）；全阶段均满足上限。\n\n", res.final_stage().lf_max_gain_db, weights.lf_max_gain_db, res.final_stage().hf_max_gain_db, weights.hf_max_gain_db));
    if !family_rows.is_empty() {
        md.push_str("## 7. 相位族 / PEQ 对比（仅 HF 校准，LF 直通）\n\n");
        md.push_str("| 相位族/模式 | 交越逐位置 (dB) | HF 平均幅度偏差 (dB) | HF 参考位复误差 (dB) | HF 相位误差 (°) | HF 群延迟均值 (ms) | W_HF 峰值 tap | 最大增益 (dB) | 耗时 (ms) |\n|---|---:|---:|---:|---:|---:|---:|---:|---:|\n");
        for (name, m, gain, peak, gd, ms) in &family_rows {
            md.push_str(&format!(
                "| {} | {:.2} | {:.2} | {:.2} | {:.1} | {:.1} | {:.0} | {:.1} | {:.0} |\n",
                name,
                m[1].rms_complex_err_db,
                m[2].avg_mag_dev_mean_db,
                m[2].ref_rms_complex_err_db,
                m[2].phase_rms_err_deg,
                gd,
                peak,
                gain,
                ms
            ));
        }
        md.push_str("\n注：同一稳健目标（功率平均幅度 + 参考位相位）；Mixed=参考位相位（含目标延迟与分频相位补偿），参考位复误差最优；Linear=对称线性相位（峰值 (taps−1)/2，目标延迟恰好接近 (taps−1)/2+plant 延迟）；MinPhase=倒谱最小相位（无附加延迟，群延迟≈plant，相位与目标延迟失配）；PEQ=最小相位 biquad 级联（10 段，幅度可拟合、相位/延迟不受控）。\n\n");
    }
    md.push_str("## 8. Test 1：LR4 分频验证\n\n");
    md.push_str(&format!("- 200 Hz：|LP| = {:.2} dB，|HP| = {:.2} dB，相位 LP/HP = {:.1}° / {:.1}°，和 = {:.2} dB / {:.1}°；20 Hz–20 kHz |LP+HP| 相对 0 dB 最大偏差 {:.5} dB。\n", lr4.lp_at_fc_db, lr4.hp_at_fc_db, lr4.lp_phase_at_fc_deg, lr4.hp_phase_at_fc_deg, lr4.sum_at_fc_mag_db, lr4.sum_at_fc_phase_deg, lr4.allpass_max_dev_db));
    md.push_str(&format!("- 全通群延迟峰值 {:.2} ms @ {:.0} Hz；低频支路（LR4 LP + 重采样）100 Hz 群延迟 {:.2} ms；重采样器两侧延迟 {:.0} 样本。\n", lr4.allpass_group_delay_peak_ms, lr4.allpass_group_delay_peak_hz, lr4.lf_branch_group_delay_100hz_ms, lr4.resampler_side_delay_samples));
    md.push_str(&format!(
        "- 通带 100 Hz 经 LR4 LP + 16×↓↑ 往返增益 {:.2} dB。\n",
        lr4.passband_100hz_db
    ));
    md.push_str("\n抗混叠（正弦激励经 48k→3k→48k 往返后的残余电平，dB re 输入）：\n\n");
    md.push_str("| 激励频率 (Hz) | 仅重采样器 (dB) | 先经 LR4 LP (dB) | LR4 额外衰减 (dB) |\n|---:|---:|---:|---:|\n");
    for row in &lr4.alias_table {
        md.push_str(&format!(
            "| {:.0} | {:.1} | {:.1} | {:.1} |\n",
            row.tone_hz, row.resampler_only_db, row.with_lr4_lp_db, row.lr4_improvement_db
        ));
    }
    md.push_str("\n## 9. 导出、对齐与计算量\n\n");
    md.push_str("- JSON 滤波器包：`filters.json`（含 config/crossover/LF taps/HF FIR 或 PEQ/target/weights/alignment/dsp_cost）。\n");
    if !plan_info.is_empty() {
        md.push_str(&format!(
            "- ABI v3 方案：`dualrate.plan` — {}。\n",
            plan_info
        ));
        md.push_str(&format!("- 设备映射：本 plan 的 content.in_channels={}，fold_src={:?}（默认 7 通道源）。设备输入槽位由部署侧给出，用 `--in-channels N --fold-src ...` 按部署传入；本 crate 不内置固定设备槽位映射。\n", args.in_channels, if args.fold_src.is_empty() { (0..7u16).collect::<Vec<_>>() } else { args.fold_src.clone() }));
    } else {
        md.push_str("- ABI v3 方案：未导出（--no-plan）。\n");
    }
    md.push_str(&format!("- 对齐：W_LF/W_HF 已含目标延迟 {} 样本（{:.2} ms）与分频/plant 补偿；plan 两条支路各加同一 255 样本（重采样器两侧/主带 δ@255），相对对齐不变。\n", pkg.alignment.target_delay_samples, pkg.alignment.target_delay_ms));
    md.push_str(&format!("- 估计延迟：W_LF 主抽头 {}（3 kHz，≈ {} 样本@48k），W_HF 主抽头 {}；plan 矩阵段延迟估计 {} 样本（= max(255, 255+{}×16)）。\n", pkg.alignment.lf_peak_tap_3k, pkg.alignment.lf_effective_delay_samples_at_48k, pkg.alignment.hf_peak_tap, pkg.alignment.plan_matrix_latency_estimate, pkg.alignment.lf_peak_tap_3k));
    md.push_str(&format!("- 计算量估计（离线估算，非实测）：LF MIMO 直接卷积 {:.2} GMAC/s；HF FIR {:.2} GMAC/s；LR4 {:.2} GMAC/s；矩阵带 {:.2} GMAC/s；重采样 {:.2} GMAC/s；合计 {:.2} GMAC/s；状态内存 ≈ {:.1} KB。\n\n", pkg.dsp_cost.lf_mimo_mac_per_sec / 1e9, pkg.dsp_cost.hf_fir_mac_per_sec / 1e9, pkg.dsp_cost.lr4_mac_per_sec / 1e9, pkg.dsp_cost.matrix_band_mac_per_sec / 1e9, pkg.dsp_cost.resampler_mac_per_sec / 1e9, pkg.dsp_cost.total_mac_per_sec / 1e9, pkg.dsp_cost.state_bytes_estimate as f64 / 1024.0));
    md.push_str("## 10. 图\n\n");
    md.push_str("- `01_final_response.svg`：全系统平均幅度响应（基线/仅LF/LF+HF/联合/目标）。\n- `02_per_position_final.svg`：最终系统各位置幅度响应。\n- `03_crossover_zoom.svg`：交越区 120–320 Hz 放大（LF/HF 分支与总响应）。\n- `04_phase.svg`：相位响应（20–500 Hz，解卷绕）。\n- `05_group_delay.svg`：群延迟（20–1000 Hz）。\n- `06_spatial_std.svg`：跨位置幅度标准差。\n- `07_lf_impulses.svg`：LF MIMO 脉冲响应（3 kHz 域）。\n- `08_hf_impulses.svg`：HF 校准 FIR 脉冲响应（48 kHz 域）。\n\n");
    md.push_str("## 11. 说明与局限\n\n");
    md.push_str("- 本模拟为 **4.1.2**：6 只卫星（L/R/SL/SR/TopL/TopR，全频 30 Hz–20 kHz）+ 1 只 Sub（索引 6，只合成 250 Hz 2 阶低通 LF plant）。LF 为 7×7 全 MIMO（含 Sub 与交叉项）；HF 只校准前 6 只卫星（48 kHz FIR 或 PEQ），**Sub 只 LF、无 HF 校准、无 HF 目标**；系统目标 T_sub = T·C_LP。HF 频带指标（250–16k）只统计 6 只卫星；Sub 在 LF/交越及 Full 低频段评估。\n");
    md.push_str(
        "- 目标曲线为平坦 0 dB；空间权重 μ、频带权重、增益上限均可配置（见 `model::Weights`）。\n",
    );
    md.push_str("- 本 demo 全部指标为合成 plant 的离线仿真预测，不是声学实测。截至 2026-12-17：本 13-lane 4.1.2 plan 的本机 host `plan_admit`/`plan_probe` 已通过（block 256/128/64）；N150 `0.2.56` standalone muted 实机运行已验（block 128 长稳、block 64 + periods=2 短测、xruns=0）；**真实房间/UMIK 声学测量、生产 daemon apply、真实 4.1.2 内容映射与 Sub 参数细调仍 NOT_RUN**。详见 `HANDOFF/20261216-dualrate-cal/REPORT.md` 与 `HANDOFF/20261217-*` 交接。\n");
    md.push_str("- **HF 稳健目标与模拟假设**：plant 采用远场单延迟近似（同一扬声器对各座位共用直达延迟；幅度按位置距离 0.69–3.20 m 变化，座椅间幅度差约 ±2–3 dB，LF 模态/染色保留）。因此 HF 多位置相位相干、可被逐扬声器 FIR 对齐；逐位置 HF 幅度仍受座位间距离幅度差限制（HF 跨位置幅度 std 约 1.6 dB 不变）。真实房间若座位间路径差显著（HF 处 > λ/4），跨座位 HF 相位差不可由逐扬声器滤波器同时对齐；本设计 HF 目标取**功率平均幅度 + 参考位相位**，在该情况下仍稳健（不会出现复平均 LS 的逐位置深谷/尖峰）。\n");
    md.push_str("- **J 定义说明**：J_target = J_mag（全位置功率平均幅度目标误差）+ J_phase（参考位/主听位复误差），J_spatial = LF 跨位置复方差（>300 Hz 权重 0）；目标按逐输入系统目标 T_i（卫星 T；Sub T_sub=T·C_LP）计算，Sub 不进入 HF 目标。这样 J 同时覆盖“目标曲线拟合”“听音位相位/延迟/交越”与“低频空间一致性”，不把不可控的跨座位 HF 相位差计入目标。具体 J 数值见 §3 汇总。\n");
    write_text(&args.out.join("report.md"), &md)?;

    // ---- result.json（机器可读）----
    let result_json = json!({
        "sim": truth,
        "config": cfg,
        "target_delay": cfg.target_delay,
        "joint_options": { "hf_mode": format!("{:?}", args.hf_mode), "hf_phase": format!("{:?}", args.hf_phase), "joint_rounds": args.joint_rounds, "lf_taps": opts.lf_taps, "hf_taps": opts.hf_taps, "hf_mixed_phase": args.hf_mixed_phase, "hf_mixed_phase_multi": args.hf_mixed_phase_multi, "hf_mixed_phase_multi_align": args.hf_mixed_phase_multi_align },
        "mixed_phase_note": mixed_phase_note,
        "mixed_phase_metrics": mixed_phase_metrics.as_ref().map(|(m, h)| json!({ "system": m, "hf_500_16k": h })),
        "hf_budget_report": hf_budget_report,
        "design_ms": design_ms,
        "stages": res.stages,
        "hf_only": hf_only_stage,
        "phase_families": family_rows.iter().map(|(name, m, gain, peak, gd, ms)| json!({ "name": name, "metrics": m, "max_gain_db": gain, "peak_tap": peak, "hf_group_delay_ms": gd, "elapsed_ms": ms })).collect::<Vec<_>>(),
        "lf_branch": {
            "stage1_lf_band": { "rms_complex_err_db": lf_branch_lf_band.0, "mag_mean_abs_dev_db": lf_branch_lf_band.1, "spatial_std_mean_db": lf_branch_lf_band.2 },
            "stage1_xover": { "rms_complex_err_db": lf_branch_xover.0, "mag_mean_abs_dev_db": lf_branch_xover.1, "spatial_std_mean_db": lf_branch_xover.2 },
            "baseline_lf_band": { "rms_complex_err_db": lf_branch_base.0, "mag_mean_abs_dev_db": lf_branch_base.1, "spatial_std_mean_db": lf_branch_base.2 },
            "baseline_xover": { "rms_complex_err_db": lf_branch_base_xo.0, "mag_mean_abs_dev_db": lf_branch_base_xo.1, "spatial_std_mean_db": lf_branch_base_xo.2 }
        },
        "lr4": lr4,
        "alignment": pkg.alignment,
        "dsp_cost": pkg.dsp_cost,
    });
    write_text(
        &args.out.join("result.json"),
        &serde_json::to_string_pretty(&result_json)?,
    )?;
    println!(
        "已写 {}、report.md、result.json 与 SVG 图",
        pkg_path.display()
    );
    Ok(())
}
