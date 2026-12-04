//! T97：MIMO 低频控制的「延迟自由度」对比实验（SIMULATED ONLY；不碰设备、不出声）。
//!
//! ## 问题
//! crates/mimo-design 的求解在频域逐点做复最小二乘，没有显式的声源相对时延自由度。
//! 本实验在 T96 的模态房间扫描设施上，固定 N=8 / N=22（5 个 design 座 + 2 个 holdout 座、
//! dense 频点、RunConfig 默认值），比较
//!
//!   A. 无延迟自由度（RunConfig::default()，delay.enabled = false）
//!   B. 有延迟自由度（delay.enabled = true：先在设计点上搜每源整数延迟 0..20 ms，
//!      最大化设计点 × 频点的相干增益；再在 H' = H·e^{-jωd_i} 上照旧解频域权重）
//!
//! 的 seat_std 与「目标达成度」（T97 新增指标，见 evaluate::TargetAttainment）。
//!
//! ## 必须先读的诚实边界
//! 逐频点复最小二乘对每源整体相位旋转是**规范不变**的（delay.rs 的
//! weighted_ridge_ls_is_gauge_invariant_under_source_phase_rotation 有机器证明）：
//! 把 H 的第 i 列乘 e^{-jωd_i}，解出的 F 乘 e^{+jωd_i}，压力 ΣH·F 逐位不变。因此
//! 延迟自由度**不可能**改善理想频域解；它只可能通过频域采样 FIR 的时域实现误差
//! 改变最终结果。本实验量的就是这部分「实现层」还剩多少，以及搜索本身是否稳定。
//!
//! 运行（慢，默认 #[ignore]，不进 CI）：
//!
//!     cargo test -p khaen-mimo-design --release --offline --test t97_art_delay \
//!         -- --ignored --nocapture
//!
//! 产出手工抄进 HANDOFF/20261203-khaen-cal-mimo-validation/ART-DELAY.md。

#![allow(clippy::type_complexity, clippy::needless_range_loop)]

use khaen_mimo_design::baseline;
use khaen_mimo_design::delay::{h_with_delays, DelayConfig};
use khaen_mimo_design::evaluate::{self, BandPlan};
use khaen_mimo_design::fir;
use khaen_mimo_design::report::Json;
use khaen_mimo_design::{run_scene, solve, target, Cx, RunConfig, SceneInput};

const FS: f64 = 48_000.0;
const NFFT: usize = 65_536;
const TAU: f64 = std::f64::consts::TAU;

// ---------------------------------------------------------------- 房间模型（与 T96 逐字一致）

const ROOM_LX: f64 = 6.4;
const ROOM_LY: f64 = 4.8;
const ROOM_LZ: f64 = 2.6;
const SPEED_OF_SOUND: f64 = 343.0;
const ROOM_T60_S: f64 = 0.5;
const MODE_F_MAX_HZ: f64 = 260.0;
const SEAT_X_FRACTION: f64 = 0.66;
const SEAT_Z: f64 = 1.2;

struct Mode {
    nx: u32,
    ny: u32,
    nz: u32,
    wn: f64,
    zeta: f64,
}

impl Mode {
    fn psi(&self, p: [f64; 3]) -> f64 {
        (self.nx as f64 * std::f64::consts::PI * p[0] / ROOM_LX).cos()
            * (self.ny as f64 * std::f64::consts::PI * p[1] / ROOM_LY).cos()
            * (self.nz as f64 * std::f64::consts::PI * p[2] / ROOM_LZ).cos()
    }
}

fn room_modes() -> Vec<Mode> {
    let max_index = |len: f64| (2.0 * MODE_F_MAX_HZ * len / SPEED_OF_SOUND).ceil() as u32;
    let mut modes = Vec::new();
    for nx in 0..=max_index(ROOM_LX) {
        for ny in 0..=max_index(ROOM_LY) {
            for nz in 0..=max_index(ROOM_LZ) {
                let kx = nx as f64 / ROOM_LX;
                let ky = ny as f64 / ROOM_LY;
                let kz = nz as f64 / ROOM_LZ;
                let wn =
                    std::f64::consts::PI * SPEED_OF_SOUND * (kx * kx + ky * ky + kz * kz).sqrt();
                if wn == 0.0 {
                    modes.push(Mode {
                        nx,
                        ny,
                        nz,
                        wn: 0.0,
                        zeta: 0.0,
                    });
                    continue;
                }
                if wn / TAU > MODE_F_MAX_HZ {
                    continue;
                }
                modes.push(Mode {
                    nx,
                    ny,
                    nz,
                    wn,
                    zeta: (1000.0f64).ln() / (wn * ROOM_T60_S),
                });
            }
        }
    }
    modes
}

fn modal_transfer(modes: &[Mode], rcv: [f64; 3], src: [f64; 3], freqs: &[f64]) -> Vec<Cx> {
    let psi_rcv: Vec<f64> = modes.iter().map(|m| m.psi(rcv)).collect();
    let psi_src: Vec<f64> = modes.iter().map(|m| m.psi(src)).collect();
    freqs
        .iter()
        .map(|f| {
            let w = TAU * f;
            let w2 = w * w;
            let mut re = 0.0f64;
            let mut im = 0.0f64;
            for (i, mode) in modes.iter().enumerate() {
                let num = psi_rcv[i] * psi_src[i];
                let dr = mode.wn * mode.wn - w2;
                let di = 2.0 * mode.zeta * mode.wn * w;
                let d2 = dr * dr + di * di;
                re += num * dr / d2;
                im -= num * di / d2;
            }
            Cx::new(re, im)
        })
        .collect()
}

fn seat_positions(n_design: usize) -> (Vec<[f64; 3]>, Vec<[f64; 3]>) {
    let x = SEAT_X_FRACTION * ROOM_LX;
    let spacing = 4.0 / (n_design as f64 + 1.0);
    let design: Vec<[f64; 3]> = (0..n_design)
        .map(|i| {
            let dy = (i as f64 - (n_design as f64 - 1.0) / 2.0) * spacing;
            [x, 2.4 + dy, SEAT_Z]
        })
        .collect();
    let holdout: Vec<[f64; 3]> = [0.4f64, 4.4].iter().map(|y| [x, *y, SEAT_Z]).collect();
    (design, holdout)
}

fn golden_jitter(n: usize) -> f64 {
    ((n as f64 + 1.0) * 0.618_033_988_749_894_9).fract() - 0.5
}

fn source_positions(n_src: usize) -> Vec<[f64; 3]> {
    (0..n_src)
        .map(|n| {
            let y = (n as f64 + 0.5 + 0.9 * golden_jitter(n)) * ROOM_LY / n_src as f64;
            [0.3, y, 0.35]
        })
        .collect()
}

const BAND_CENTERS_HZ: &[f64] = &[
    25.0, 31.5, 40.0, 50.0, 63.0, 80.0, 100.0, 125.0, 160.0, 200.0,
];
const EXTENDED_CENTERS_HZ: &[f64] = &[
    20.0, 25.0, 31.5, 40.0, 50.0, 63.0, 80.0, 100.0, 125.0, 160.0, 200.0, 250.0,
];

fn bin_hz(bin: usize) -> f64 {
    bin as f64 * FS / NFFT as f64
}

/// 连续 bin 口径（与 T96 主口径一致）：bin 27..=273（19.8–200 Hz），每个 bin 都是控制点。
fn dense_bins() -> Vec<usize> {
    (27..=273).collect()
}

fn h_rms(h: &[Vec<Vec<Cx>>]) -> f64 {
    let mut sum = 0.0f64;
    let mut count = 0usize;
    for mic in h {
        for bin in mic {
            for v in bin {
                sum += v.norm_sqr();
                count += 1;
            }
        }
    }
    (sum / count as f64).sqrt()
}

fn raw_h(n_src: usize, n_design: usize, freqs: &[f64]) -> Vec<Vec<Vec<Cx>>> {
    let modes = room_modes();
    let (design_pos, holdout_pos) = seat_positions(n_design);
    let sources = source_positions(n_src);
    let mut all_mics: Vec<[f64; 3]> = design_pos;
    all_mics.extend(holdout_pos.iter().copied());
    let mut h: Vec<Vec<Vec<Cx>>> = Vec::with_capacity(all_mics.len());
    for mic in &all_mics {
        let mut per_bin: Vec<Vec<Cx>> = vec![Vec::with_capacity(n_src); freqs.len()];
        for src in &sources {
            for (k, value) in modal_transfer(&modes, *mic, *src, freqs)
                .into_iter()
                .enumerate()
            {
                per_bin[k].push(value);
            }
        }
        h.push(per_bin);
    }
    h
}

fn h_unit_scale(n_design: usize, freqs: &[f64]) -> f64 {
    1.0 / h_rms(&raw_h(2, n_design, freqs))
}

fn scene(n_src: usize, n_design: usize, bins: &[usize]) -> SceneInput {
    let freqs: Vec<f64> = bins.iter().map(|b| bin_hz(*b)).collect();
    let (design_pos, holdout_pos) = seat_positions(n_design);
    let mut h = raw_h(n_src, n_design, &freqs);
    let scale = h_unit_scale(n_design, &freqs);
    for mic in h.iter_mut() {
        for bin in mic.iter_mut() {
            for v in bin.iter_mut() {
                *v = v.scale(scale);
            }
        }
    }
    let n_mics = design_pos.len() + holdout_pos.len();
    let design_mics: Vec<usize> = (0..design_pos.len()).collect();
    let holdout_mics: Vec<usize> = (design_pos.len()..n_mics).collect();
    SceneInput {
        scene_id: format!("t97-art-{n_src}src-{n_design}pt"),
        fixture_dir: "synthetic/t97-art".to_string(),
        ground_truth_sha256: "0".repeat(64),
        seed: 11,
        rir_scale: 0.5,
        sample_rate_hz: FS,
        freqs_hz: freqs,
        source_ids: (1..=n_src).map(|n| format!("SUB{n}")).collect(),
        mic_ids: (1..=n_mics).map(|n| format!("P{n:02}")).collect(),
        design_mics,
        holdout_mics,
        h,
        band_centers_hz: BAND_CENTERS_HZ.to_vec(),
        extended_centers_hz: EXTENDED_CENTERS_HZ.to_vec(),
    }
}

// ---------------------------------------------------------------- 报告读取

fn jget<'a>(root: &'a Json, keys: &[&str]) -> Option<&'a Json> {
    let mut cur = root;
    for key in keys {
        match cur {
            Json::Obj(items) => cur = &items.iter().find(|(k, _)| k == key)?.1,
            _ => return None,
        }
    }
    Some(cur)
}

fn jnum(root: &Json, keys: &[&str]) -> f64 {
    match jget(root, keys) {
        Some(Json::Num(v)) => *v,
        _ => f64::NAN,
    }
}

fn jarr(root: &Json, keys: &[&str]) -> Vec<f64> {
    match jget(root, keys) {
        Some(Json::Arr(items)) => items
            .iter()
            .filter_map(|v| match v {
                Json::Num(x) => Some(*x),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn max_of(values: &[f64]) -> f64 {
    values.iter().cloned().fold(f64::NEG_INFINITY, f64::max)
}

fn delays_from_report(root: &Json) -> Vec<usize> {
    match jget(root, &["delay", "search", "sources"]) {
        Some(Json::Arr(items)) => items
            .iter()
            .map(|v| jnum(v, &["delay_samples"]).round().max(0.0) as usize)
            .collect(),
        _ => Vec::new(),
    }
}

/// 解析 FIR CSV（首行注释 + 每行一个 tap）。
fn parse_fir_csv(csv: &str) -> Vec<f64> {
    csv.lines()
        .skip(1)
        .filter_map(|line| line.trim().parse::<f64>().ok())
        .collect()
}

/// 从 SceneRun 的 fir_files 里取指定变体的每源 FIR（按源顺序）。
fn variant_firs(run: &khaen_mimo_design::SceneRun, b2: bool) -> Vec<Vec<f64>> {
    // SceneRun::fir_files 的顺序 = B2 的源顺序 + B3 的源顺序（make_fir_files 按 source_ids
    // 生成），因此按插入顺序过滤即可；不能按文件名字典序排（SUB10 会排到 SUB2 前）。
    let mut picked: Vec<Vec<f64>> = Vec::new();
    for (path, csv) in &run.fir_files {
        let is_b2 = path.contains("B2_");
        if is_b2 != b2 {
            continue;
        }
        picked.push(parse_fir_csv(csv));
    }
    picked
}

// ---------------------------------------------------------------- 指标

struct Row {
    n_src: usize,
    with_delay: bool,
    seat_std_b3: f64,
    ta_design_b3: f64,
    ta_holdout_b3: f64,
    level_offset_b3: f64,
    ta_design_b0: f64,
    ta_design_b2: f64,
    ta_holdout_b2: f64,
    e_b3: f64,
    effort_b3: f64,
    effort_vs_base_b3: f64,
    peak_pred_b3: f64,
    max_gain_db_b3: f64,
    headroom_ok: bool,
    lambda_b3: f64,
    max_delay_ms: f64,
    mean_delay_ms: f64,
    coherence_before: f64,
    coherence_after: f64,
    coherence_gain_db: f64,
}

fn metrics_for(input: &SceneInput, run: &khaen_mimo_design::SceneRun, with_delay: bool) -> Row {
    let report = &run.report;
    let plan = BandPlan::from_centers(&input.band_centers_hz, &input.freqs_hz);
    let g_b0 = baseline::b0_gains(input.source_ids.len(), input.freqs_hz.len());
    let p_b0 = solve::pressure(&input.h, &g_b0);
    let p_b0_design = input
        .design_mics
        .iter()
        .map(|m| p_b0[*m].clone())
        .collect::<Vec<_>>();
    let a_target = target::build_target(&input.freqs_hz, &p_b0_design, 0.70);
    let delays = delays_from_report(report);
    let h_scene = if with_delay {
        assert_eq!(
            delays.len(),
            input.source_ids.len(),
            "delay 报告应给出每源延迟"
        );
        h_with_delays(&input.h, &input.freqs_hz, input.sample_rate_hz, &delays)
            .unwrap_or_else(|e| panic!("h_with_delays: {e}"))
    } else {
        input.h.clone()
    };
    let b3_taps = variant_firs(run, false);
    assert_eq!(b3_taps.len(), input.source_ids.len(), "B3 FIR 数应等于源数");
    let g_b3: Vec<Vec<Cx>> = b3_taps
        .iter()
        .map(|taps| fir::fir_response(taps, &input.freqs_hz, input.sample_rate_hz))
        .collect();
    let p_b3 = solve::pressure(&h_scene, &g_b3);
    let ta_b3 = evaluate::target_attainment(&p_b3, &input.design_mics, &plan, &a_target);
    let ta_b3_hold = evaluate::target_attainment(&p_b3, &input.holdout_mics, &plan, &a_target);
    let ta_b0 = evaluate::target_attainment(&p_b0, &input.design_mics, &plan, &a_target);
    // B2 对照（同一套指标）
    let b2_taps = variant_firs(run, true);
    let (ta_b2, ta_b2_hold) = if b2_taps.len() == input.source_ids.len() {
        let g_b2: Vec<Vec<Cx>> = b2_taps
            .iter()
            .map(|taps| fir::fir_response(taps, &input.freqs_hz, input.sample_rate_hz))
            .collect();
        let p_b2 = solve::pressure(&h_scene, &g_b2);
        (
            evaluate::target_attainment(&p_b2, &input.design_mics, &plan, &a_target).error_db,
            evaluate::target_attainment(&p_b2, &input.holdout_mics, &plan, &a_target).error_db,
        )
    } else {
        (f64::NAN, f64::NAN)
    };
    let delays_ms: Vec<f64> = delays
        .iter()
        .map(|d| 1000.0 * *d as f64 / input.sample_rate_hz)
        .collect();
    Row {
        n_src: input.source_ids.len(),
        with_delay,
        seat_std_b3: jnum(report, &["variants", "B3", "design", "seat_std_mean_db"]),
        ta_design_b3: ta_b3.error_db,
        ta_holdout_b3: ta_b3_hold.error_db,
        level_offset_b3: ta_b3.level_offset_db,
        ta_design_b0: ta_b0.error_db,
        ta_design_b2: ta_b2,
        ta_holdout_b2: ta_b2_hold,
        e_b3: jnum(report, &["variants", "B3", "design", "e_modal_db"]),
        effort_b3: jnum(report, &["variants", "B3", "constraints", "effort"]),
        effort_vs_base_b3: jnum(
            report,
            &["variants", "B3", "constraints", "effort_vs_baseline"],
        ),
        peak_pred_b3: max_of(&jarr(
            report,
            &["variants", "B3", "constraints", "predicted_peak_per_source"],
        )),
        max_gain_db_b3: max_of(&jarr(
            report,
            &["variants", "B3", "constraints", "per_source_max_gain_db"],
        )),
        headroom_ok: matches!(
            jget(report, &["variants", "B3", "constraints", "headroom_ok"]),
            Some(Json::Bool(true))
        ),
        lambda_b3: jnum(report, &["cv", "selected_lambda_rel"]),
        max_delay_ms: delays_ms.iter().cloned().fold(0.0f64, f64::max),
        mean_delay_ms: if delays_ms.is_empty() {
            0.0
        } else {
            delays_ms.iter().sum::<f64>() / delays_ms.len() as f64
        },
        coherence_before: jnum(report, &["delay", "search", "coherence_before"]),
        coherence_after: jnum(report, &["delay", "search", "coherence_after"]),
        coherence_gain_db: jnum(report, &["delay", "search", "coherence_gain_db"]),
    }
}

fn print_table(rows: &[Row]) {
    println!(
        "\n{:<3} {:<7} {:>9} {:>9} {:>9} {:>9} {:>9} {:>8} {:>9} {:>9} {:>8} {:>7}",
        "N",
        "delay",
        "seat_std",
        "TA_des",
        "TA_hold",
        "TA_des_B0",
        "TA_des_B2",
        "effort",
        "peak_pred",
        "maxgain",
        "gamma_ms",
        "hr_ok"
    );
    for r in rows {
        println!(
            "{:<3} {:<7} {:>9.4} {:>9.4} {:>9.4} {:>9.4} {:>9.4} {:>8.3} {:>9.4} {:>9.4} {:>8.2} {:>7}",
            r.n_src,
            if r.with_delay { "on" } else { "off" },
            r.seat_std_b3,
            r.ta_design_b3,
            r.ta_holdout_b3,
            r.ta_design_b0,
            r.ta_design_b2,
            r.effort_b3,
            r.peak_pred_b3,
            r.max_gain_db_b3,
            r.mean_delay_ms,
            r.headroom_ok
        );
    }
    println!(
        "\n{:<3} {:<7} {:>10} {:>10} {:>10} {:>10} {:>9} {:>9}",
        "N", "delay", "coherence", "coh_after", "coh_gain", "level_off", "max_delay", "lambda"
    );
    for r in rows {
        println!(
            "{:<3} {:<7} {:>10.5} {:>10.5} {:>9.4} {:>10.4} {:>9.3} {:>9.2e}",
            r.n_src,
            if r.with_delay { "on" } else { "off" },
            r.coherence_before,
            r.coherence_after,
            r.coherence_gain_db,
            r.level_offset_b3,
            r.max_delay_ms,
            r.lambda_b3
        );
    }
}

fn print_delta_rows(rows: &[Row]) {
    println!(
        "\n{:<3} {:>10} {:>10} {:>10} {:>10} {:>11} {:>9} {:>10}",
        "N", "d_seat_std", "d_TA_des", "d_TA_hold", "d_TA_B2", "d_effort", "d_peak", "d_maxgain"
    );
    let mut i = 0usize;
    while i + 1 < rows.len() {
        let off = &rows[i];
        let on = &rows[i + 1];
        if off.n_src == on.n_src && !off.with_delay && on.with_delay {
            println!(
                "{:<3} {:>10.4} {:>10.4} {:>10.4} {:>10.4} {:>11.3} {:>9.4} {:>10.4}",
                off.n_src,
                on.seat_std_b3 - off.seat_std_b3,
                on.ta_design_b3 - off.ta_design_b3,
                on.ta_holdout_b3 - off.ta_holdout_b3,
                on.ta_design_b2 - off.ta_design_b2,
                on.effort_b3 - off.effort_b3,
                on.peak_pred_b3 - off.peak_pred_b3,
                on.max_gain_db_b3 - off.max_gain_db_b3
            );
        }
        i += 1;
    }
}

fn run_pair(n_src: usize) -> (Row, Row) {
    let input = scene(n_src, 5, &dense_bins());
    let run_off = run_scene(&input, &RunConfig::default())
        .unwrap_or_else(|e| panic!("N={n_src} 无延迟 run_scene 失败: {e}"));
    let cfg_on = RunConfig {
        delay: DelayConfig::enabled(20.0),
        ..RunConfig::default()
    };
    let run_on = run_scene(&input, &cfg_on)
        .unwrap_or_else(|e| panic!("N={n_src} 有延迟 run_scene 失败: {e}"));
    // 默认关闭的确定性/逐字节回归：同一场景连跑两次，报告文本必须一致
    let repeat = run_scene(&input, &RunConfig::default())
        .unwrap_or_else(|e| panic!("N={n_src} 复跑失败: {e}"));
    assert_eq!(
        repeat.report.to_pretty(),
        run_off.report.to_pretty(),
        "N={n_src} 默认关闭路径必须确定性"
    );
    // 关闭时绝不能出现 delay 块；开启时必须出现
    assert!(
        jget(&run_off.report, &["delay"]).is_none(),
        "N={n_src} 默认关闭时报告不应有 delay 块"
    );
    assert!(
        jget(&run_on.report, &["delay"]).is_some(),
        "N={n_src} 开启时报告必须有 delay 块"
    );
    let off = metrics_for(&input, &run_off, false);
    let on = metrics_for(&input, &run_on, true);
    // 搜索不变量：延迟在范围内、相干增益非负
    let n_max = cfg_on.delay.max_delay_samples(input.sample_rate_hz);
    for d in delays_from_report(&run_on.report) {
        assert!(d <= n_max, "N={n_src} 延迟 {d} 超过上限 {n_max}");
    }
    assert!(
        on.coherence_gain_db >= -1e-9,
        "N={n_src} 搜索不应降低相干增益（{:+.6} dB）",
        on.coherence_gain_db
    );
    // 交叉校验：实验从 FIR CSV 重算的 TA 必须与报告 delay 块里的 TA 一致
    let ta_report = jnum(
        &run_on.report,
        &["delay", "target_attainment", "design", "B3", "error_db"],
    );
    assert!(
        (ta_report - on.ta_design_b3).abs() < 1e-6,
        "N={n_src} TA 交叉校验失败：报告 {ta_report} vs 重算 {}",
        on.ta_design_b3
    );
    // 基本健全性
    assert!(off.e_b3 < 0.0 && on.e_b3 < 0.0);
    assert!(off.headroom_ok && on.headroom_ok);
    (off, on)
}

/// 完整对比：N=8 与 N=22，无延迟 vs 有延迟。
///
/// 运行：cargo test -p khaen-mimo-design --release --offline --test t97_art_delay \
///       -- --ignored --nocapture
#[test]
#[ignore = "T97 延迟自由度对比：分钟级；按 ART-DELAY.md 手工运行 --ignored --nocapture"]
fn t97_art_delay_off_vs_on_n8_n22() {
    let mut rows = Vec::new();
    for n_src in [8usize, 22] {
        println!("\n### N={n_src}（5 design 座 + 2 holdout 座，dense 247 bin，RunConfig 默认）");
        let (off, on) = run_pair(n_src);
        println!(
            "  无延迟: B3 e_modal={:+.3} dB, seat_std={:.4} dB, TA_des={:.4} dB, TA_hold={:.4} dB, TA_B2_hold={:.4} dB, effort/base={:.5}",
            off.e_b3,
            off.seat_std_b3,
            off.ta_design_b3,
            off.ta_holdout_b3,
            off.ta_holdout_b2,
            off.effort_vs_base_b3
        );
        println!(
            "  有延迟: B3 e_modal={:+.3} dB, seat_std={:.4} dB, TA_des={:.4} dB, TA_hold={:.4} dB, TA_B2_hold={:.4} dB, effort/base={:.5}, 相干增益={:+.3} dB, 平均延迟={:.2} ms",
            on.e_b3,
            on.seat_std_b3,
            on.ta_design_b3,
            on.ta_holdout_b3,
            on.ta_holdout_b2,
            on.effort_vs_base_b3,
            on.coherence_gain_db,
            on.mean_delay_ms
        );
        rows.push(off);
        rows.push(on);
    }
    print_table(&rows);
    print_delta_rows(&rows);
    println!("\n结论口径：TA（目标达成度）= 电平归一化后、逐 1/3 oct 带 × 设计点的加权 RMS 偏差；");
    println!("  level_offset 单独报告（负 = 整体欠压）。TA 越小越好；d_* = 有延迟 − 无延迟。");
}
// ---------------------------------------------------------------- 快测（门禁用）

/// 小合成场景端到端：验证延迟层默认关闭不改报告形状、开启时报告块完整、
/// 搜索不变量成立（不追求数值结论——数值结论在 #[ignore] 的 T97 实验里）。
#[test]
fn t97_delay_layer_end_to_end_smoke() {
    let n_bins = 6usize;
    let freqs: Vec<f64> = (0..n_bins)
        .map(|i| (7 + 2 * i) as f64 * FS / 8192.0)
        .collect();
    let n_mics = 3usize; // 2 design + 1 holdout
    let n_src = 2usize;
    let mut h: Vec<Vec<Vec<Cx>>> = Vec::with_capacity(n_mics);
    for m in 0..n_mics {
        let mut mic = Vec::with_capacity(n_bins);
        for k in 0..n_bins {
            let mut bin = Vec::with_capacity(n_src);
            for n in 0..n_src {
                let re = 0.8 + 0.1 * m as f64 + 0.05 * n as f64 + 0.02 * k as f64;
                let im = 0.2 * ((k + n) % 3) as f64 - 0.1 * m as f64;
                bin.push(Cx::new(re, im));
            }
            mic.push(bin);
        }
        h.push(mic);
    }
    let input = SceneInput {
        scene_id: "t97-smoke".to_string(),
        fixture_dir: "synthetic/t97-smoke".to_string(),
        ground_truth_sha256: "0".repeat(64),
        seed: 3,
        rir_scale: 0.5,
        sample_rate_hz: FS,
        freqs_hz: freqs.clone(),
        source_ids: vec!["S1".to_string(), "S2".to_string()],
        mic_ids: vec!["P1".to_string(), "P2".to_string(), "P3".to_string()],
        design_mics: vec![0, 1],
        holdout_mics: vec![2],
        h,
        band_centers_hz: freqs.clone(),
        extended_centers_hz: freqs,
    };
    let cfg = RunConfig {
        taps: 64,
        delay_samples: 32,
        nfft: 8192,
        lambda_grid_rel: vec![1e-3, 1e-2],
        irls_iterations: 1,
        cv_folds: 2,
        ..RunConfig::default()
    };
    let off = run_scene(&input, &cfg).expect("off");
    assert!(
        jget(&off.report, &["delay"]).is_none(),
        "默认关闭不应有 delay 块"
    );
    let mut cfg_on = cfg.clone();
    cfg_on.delay = DelayConfig {
        enabled: true,
        max_delay_ms: 4.0,
        coarse_step_ms: 1.0,
        fine_step_ms: 0.25,
        micro_radius_samples: 4,
        rounds: 1,
    };
    let on = run_scene(&input, &cfg_on).expect("on");
    assert!(
        jget(&on.report, &["delay"]).is_some(),
        "开启时应有 delay 块"
    );
    let delays = delays_from_report(&on.report);
    assert_eq!(delays.len(), n_src);
    let n_max = cfg_on.delay.max_delay_samples(FS);
    assert!(delays.iter().all(|d| *d <= n_max), "延迟越界: {delays:?}");
    assert!(delays.contains(&0), "参考源延迟应为 0: {delays:?}");
    let gain = jnum(&on.report, &["delay", "search", "coherence_gain_db"]);
    assert!(gain.is_finite() && gain >= -1e-9, "相干增益 {gain}");
    let cand = jnum(&on.report, &["delay", "search", "candidates_evaluated"]);
    assert!(cand > 0.0);
    for v in ["B0", "B1", "B2", "B3"] {
        let err = jnum(
            &on.report,
            &["delay", "target_attainment", "design", v, "error_db"],
        );
        assert!(err.is_finite(), "{v} 的 TA 非有限: {err}");
    }
    let eb3 = jnum(&on.report, &["variants", "B3", "design", "e_modal_db"]);
    assert!(eb3.is_finite() && eb3 < 0.0, "B3 e_modal={eb3}");
    // FIR 仍是每源一条、taps 不变（延迟不改变产物形制）
    let b3 = variant_firs(&on, false);
    assert_eq!(b3.len(), n_src);
    assert!(b3.iter().all(|t| t.len() == 64));
}
/// 抽头预算敏感性：延迟自由度只可能通过 FIR 时域实现误差起作用，所以把 taps 收紧
/// （2048 → 512 → 128）时它才可能有可测空间。N=8 单场景，单跑对照。
#[test]
#[ignore = "T97 抽头敏感性：分钟级；手工运行 --ignored --nocapture"]
fn t97_delay_effect_vs_tap_budget_n8() {
    let input = scene(8, 5, &dense_bins());
    println!("\n### 抽头预算敏感性（N=8，dense 247 bin；延迟上限随 taps 收紧）");
    for (taps, delay_samples, max_delay_ms) in [
        (2048usize, 1024usize, 20.0f64),
        (512, 256, 4.0),
        (128, 64, 1.0),
    ] {
        let cfg_off = RunConfig {
            taps,
            delay_samples,
            ..RunConfig::default()
        };
        let run_off =
            run_scene(&input, &cfg_off).unwrap_or_else(|e| panic!("taps={taps} off: {e}"));
        let mut cfg_on = cfg_off.clone();
        cfg_on.delay = DelayConfig {
            enabled: true,
            max_delay_ms,
            ..DelayConfig::default()
        };
        let run_on = run_scene(&input, &cfg_on).unwrap_or_else(|e| panic!("taps={taps} on: {e}"));
        let off = metrics_for(&input, &run_off, false);
        let on = metrics_for(&input, &run_on, true);
        println!(
            "taps={:<5} dp={:<5} maxd={:.1}ms | seat_std off/on = {:.4}/{:.4} dB | TA_des off/on = {:.4}/{:.4} dB | TA_hold off/on = {:.4}/{:.4} dB | 相干增益 {:+.3} dB | 平均延迟 {:.2} ms",
            taps,
            delay_samples,
            max_delay_ms,
            off.seat_std_b3,
            on.seat_std_b3,
            off.ta_design_b3,
            on.ta_design_b3,
            off.ta_holdout_b3,
            on.ta_holdout_b3,
            on.coherence_gain_db,
            on.mean_delay_ms
        );
    }
}
/// 诊断：核对目标曲线 A(f) 与 B0/B3 的逐带能量口径，并分离
/// 「λ/帽造成的欠压」与「2048-tap FIR 实现误差」——T97 报告 §5 的关键证据。
/// 输出：逐带 B0/A/B3 平均功率与偏差；理想频域解（不做 FIR）的 TA；同一理想解
/// 经 2048-tap 频域采样 FIR 实现后的逐源响应误差。
#[test]
#[ignore = "T97 目标的实现误差诊断：手工运行 --ignored --nocapture"]
fn t97_target_attainment_diagnostic_n8() {
    let input = scene(8, 5, &dense_bins());
    let run_off = run_scene(&input, &RunConfig::default()).expect("off");
    let plan = BandPlan::from_centers(&input.band_centers_hz, &input.freqs_hz);
    let g_b0 = baseline::b0_gains(input.source_ids.len(), input.freqs_hz.len());
    let p_b0 = solve::pressure(&input.h, &g_b0);
    let p_b0_design: Vec<Vec<Cx>> = input.design_mics.iter().map(|m| p_b0[*m].clone()).collect();
    let a = target::build_target(&input.freqs_hz, &p_b0_design, 0.70);
    let b3 = variant_firs(&run_off, false);
    let g_b3: Vec<Vec<Cx>> = b3
        .iter()
        .map(|t| fir::fir_response(t, &input.freqs_hz, FS))
        .collect();
    let p_b3 = solve::pressure(&input.h, &g_b3);
    println!("\nband  B0_bandmean A_bandmean B3_bandmean  dev_B0  dev_B3  reported_delta_B3");
    for (b, bins) in plan.bins.iter().enumerate() {
        let mean_power = |p: &[Vec<Cx>], mics: &[usize]| -> f64 {
            let mut acc = 0.0;
            let mut n = 0;
            for &m in mics {
                for &k in bins {
                    acc += p[m][k].norm_sqr();
                    n += 1;
                }
            }
            acc / n as f64
        };
        let e0 = mean_power(&p_b0, &input.design_mics);
        let ea: f64 = bins.iter().map(|k| a[*k] * a[*k]).sum::<f64>() / bins.len() as f64;
        let e3 = mean_power(&p_b3, &input.design_mics);
        println!(
            "{:>5.1} {:>10.6} {:>10.6} {:>11.6} {:>7.3} {:>7.3}",
            plan.centers_hz[b],
            e0,
            ea,
            e3,
            10.0 * (e0 / ea).log10(),
            10.0 * (e3 / ea).log10()
        );
    }
    let ta0 = evaluate::target_attainment(&p_b0, &input.design_mics, &plan, &a);
    let ta3 = evaluate::target_attainment(&p_b3, &input.design_mics, &plan, &a);
    println!(
        "TA B0: err={:.4} offset={:.4}",
        ta0.error_db, ta0.level_offset_db
    );
    println!(
        "TA B3: err={:.4} offset={:.4}",
        ta3.error_db, ta3.level_offset_db
    );
    println!(
        "B3 per-band dev: {:?}",
        ta3.per_band_dev_db
            .iter()
            .map(|v| (v * 100.0).round() / 100.0)
            .collect::<Vec<_>>()
    );

    // 理想频域解（不做 FIR）：区分 lambda/帽 与 2048-tap 实现误差
    let mut mean_h_sq = 0.0f64;
    let mut cnt = 0usize;
    for m in &input.design_mics {
        for k in 0..input.freqs_hz.len() {
            for v in &input.h[*m][k] {
                mean_h_sq += v.norm_sqr();
                cnt += 1;
            }
        }
    }
    mean_h_sq /= cnt as f64;
    for lambda_rel in [1e-6f64, 1.0e-2, 1.0e-1] {
        let lambda_abs = lambda_rel * mean_h_sq;
        let mut p_ideal: Vec<Vec<Cx>> = vec![vec![Cx::zero(); input.freqs_hz.len()]; input.h.len()];
        for ki in 0..input.freqs_hz.len() {
            let hk: Vec<Vec<Cx>> = input
                .design_mics
                .iter()
                .map(|m| input.h[*m][ki].clone())
                .collect();
            let w = vec![1.0f64; hk.len()];
            let f =
                solve::weighted_ridge_ls_capped_with_ridge(&hk, a[ki], &w, lambda_abs, 2.0, None)
                    .expect("ideal ls");
            for &m in input.design_mics.iter() {
                let mut acc = Cx::zero();
                for (n, v) in input.h[m][ki].iter().enumerate() {
                    acc = acc.add(v.mul(f[n]));
                }
                p_ideal[m][ki] = acc;
            }
        }
        let ta_ideal = evaluate::target_attainment(&p_ideal, &input.design_mics, &plan, &a);
        println!(
            "理想 LS（无 FIR）lambda_rel={:.0e}: TA err={:.4} dB, offset={:.4} dB",
            lambda_rel, ta_ideal.error_db, ta_ideal.level_offset_db
        );
        // 该理想解经频域采样 FIR 实现后的误差（逐源，dB）
        let mut err_sum = 0.0f64;
        let mut err_max = 0.0f64;
        let mut n_src = 0usize;
        for ni in 0..input.source_ids.len() {
            let mut c = Vec::with_capacity(input.freqs_hz.len());
            for ki in 0..input.freqs_hz.len() {
                let hk: Vec<Vec<Cx>> = input
                    .design_mics
                    .iter()
                    .map(|m| input.h[*m][ki].clone())
                    .collect();
                let w = vec![1.0f64; hk.len()];
                let f = solve::weighted_ridge_ls_capped_with_ridge(
                    &hk, a[ki], &w, lambda_abs, 2.0, None,
                )
                .expect("ideal ls");
                let w0 = TAU * input.freqs_hz[ki] / FS;
                c.push(f[ni].mul(Cx::exp_neg_j(w0 * 1024.0)));
            }
            let h =
                fir::design_fir_by_frequency_sampling(&input.freqs_hz, FS, &c, 2048, 1024, 65536)
                    .expect("fir");
            let g = fir::fir_response(&h, &input.freqs_hz, FS);
            let mut num = 0.0f64;
            let mut den = 0.0f64;
            for (gk, ck) in g.iter().zip(c.iter()) {
                num += (gk.sub(*ck)).norm_sqr();
                den += ck.norm_sqr();
            }
            let e = 10.0 * (num / den).log10();
            err_sum += e;
            err_max = err_max.max(e);
            n_src += 1;
        }
        println!(
            "  → 同一 F 经 2048-tap 频域采样 FIR 实现：响应相对误差 mean={:.3} dB, max={:.3} dB（每源对目标 C 的 L2 比）",
            err_sum / n_src as f64,
            err_max
        );
    }
}
/// 实现层延迟探针：固定 lambda 的逐点理想解 F，用不同延迟向量实现成 2048-tap FIR，
/// 量「实现层」目标达成度能改善多少（延迟是频域 LS 的规范自由度，只有实现层可能有差别）。
/// 用坐标下降在 delta ∈ {0,120,240,480,720,960} 上最小化 TA（含 FIR 响应 + 物理压力）。
#[test]
#[ignore = "T97 实现层延迟探针：手工运行 --ignored --nocapture"]
fn t97_realization_aware_delay_probe_n8() {
    let input = scene(8, 5, &dense_bins());
    let plan = BandPlan::from_centers(&input.band_centers_hz, &input.freqs_hz);
    let g_b0 = baseline::b0_gains(input.source_ids.len(), input.freqs_hz.len());
    let p_b0 = solve::pressure(&input.h, &g_b0);
    let p_b0_design: Vec<Vec<Cx>> = input.design_mics.iter().map(|m| p_b0[*m].clone()).collect();
    let a = target::build_target(&input.freqs_hz, &p_b0_design, 0.70);
    let n_src = input.source_ids.len();
    let d_common = 1024usize;
    // 固定 λ=0.1（B3 的 CV 选中值）的逐点理想解 F[bin][src]
    let mut mean_h_sq = 0.0f64;
    let mut cnt = 0usize;
    for m in &input.design_mics {
        for k in 0..input.freqs_hz.len() {
            for v in &input.h[*m][k] {
                mean_h_sq += v.norm_sqr();
                cnt += 1;
            }
        }
    }
    mean_h_sq /= cnt as f64;
    let lambda_abs = 0.1 * mean_h_sq;
    let mut f_ideal: Vec<Vec<Cx>> = vec![vec![Cx::zero(); n_src]; input.freqs_hz.len()];
    for ki in 0..input.freqs_hz.len() {
        let hk: Vec<Vec<Cx>> = input
            .design_mics
            .iter()
            .map(|m| input.h[*m][ki].clone())
            .collect();
        let w = vec![1.0f64; hk.len()];
        let f = solve::weighted_ridge_ls_capped_with_ridge(&hk, a[ki], &w, lambda_abs, 2.0, None)
            .expect("ideal ls");
        f_ideal[ki] = f;
    }
    let eval = |delays: &[usize]| -> f64 {
        let h_scene = h_with_delays(&input.h, &input.freqs_hz, FS, delays).expect("h_with_delays");
        let mut g: Vec<Vec<Cx>> = Vec::with_capacity(n_src);
        for (ni, &d) in delays.iter().enumerate() {
            let mut c = Vec::with_capacity(input.freqs_hz.len());
            for ki in 0..input.freqs_hz.len() {
                let w0 = TAU * input.freqs_hz[ki] / FS;
                let ph = Cx::exp_neg_j(w0 * (d_common as f64) - w0 * d as f64);
                c.push(f_ideal[ki][ni].mul(ph));
            }
            let h = fir::design_fir_by_frequency_sampling(
                &input.freqs_hz,
                FS,
                &c,
                2048,
                d_common,
                65536,
            )
            .expect("fir");
            g.push(fir::fir_response(&h, &input.freqs_hz, FS));
        }
        let p = solve::pressure(&h_scene, &g);
        evaluate::target_attainment(&p, &input.design_mics, &plan, &a).error_db
    };
    let base = eval(&vec![0usize; n_src]);
    println!("\n实现层延迟探针（N=8，λ=0.1 固定 F，2048 taps）：");
    println!("  d=0（基准）: TA={base:.4} dB");
    for d in [120usize, 240, 480, 720, 960] {
        let ta = eval(&vec![d; n_src]);
        println!(
            "  全源 d={d:>3} ({:>5.1} ms): TA={ta:.4} dB (delta {:+.4})",
            1000.0 * d as f64 / FS,
            ta - base
        );
    }
    let mut delays = vec![0usize; n_src];
    let grid = [0usize, 120, 240, 480, 720, 960];
    for _round in 0..2 {
        for n in 0..n_src {
            let mut best_d = delays[n];
            let mut best = eval(&delays);
            for &d in &grid {
                delays[n] = d;
                let ta = eval(&delays);
                if ta < best - 1e-12 {
                    best = ta;
                    best_d = d;
                }
            }
            delays[n] = best_d;
        }
    }
    let searched = eval(&delays);
    println!("  坐标下降后 delays={:?}", delays);
    println!("  TA={:.4} dB (delta {:+.4})", searched, searched - base);
}
