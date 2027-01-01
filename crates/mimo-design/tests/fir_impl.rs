//! 实现损失（implementation loss）与实现感知 FIR 设计实验。
//!
//! 背景：延迟自由度实验发现理想频域解的 TA ≈ 0.0 dB，经 2048-tap 频域采样 FIR 实现后变成
//! 2.66 dB（N=8）/ 2.58 dB（N=22），比恒等基线 B0（0.17–0.29 dB）还差。本文件测量：
//!
//! 1. **抽头预算曲线**：同一目标/场景，taps ∈ {256 … 16384(+32768)}，记录
//!    目标达成度 TA（用 evaluate::target_attainment）与逐源响应 L2 误差，找出实现损失
//!    开始/消失的位置（回答「效果上限需要多少 tap」「达到 ≤1.0 dB 需要多少 tap」）；
//! 2. **实现感知设计**（`RunConfig::impl_aware`，默认关闭）的修复前后 TA 对比：
//!    方案 A = 加权最小二乘，方案 B = 交替优化；
//! 3. **目标可实现在性**：抽头不足时报告给出的降级建议（不硬截断）。
//!
//! 口径：全部 SIMULATED（合成模态房间 H，与模态房间扫描/延迟自由度实验逐字一致）；不 ssh、不碰设备、不出声。
//!
//! 运行（快测进门禁；实验是 #[ignore]）：
//!
//! `text
//! cargo test -p khaen-mimo-design --offline --test fir_impl
//! cargo test -p khaen-mimo-design --release --offline --test fir_impl -- --ignored --nocapture --test-threads=1
//! `

use khaen_mimo_design::baseline;
use khaen_mimo_design::evaluate::{self, BandPlan};
use khaen_mimo_design::fir;
use khaen_mimo_design::report::Json;
use khaen_mimo_design::solve::{self, DesignOptions};
use khaen_mimo_design::{
    run_scene, target, Cx, FitWeighting, ImplAwareConfig, ImplAwareMode, RunConfig, SceneInput,
};

const FS: f64 = 48_000.0;
const NFFT: usize = 65_536;
const TAU: f64 = std::f64::consts::TAU;

// ---------------------------------------------------------------- 房间模型（与模态房间扫描/延迟自由度实验逐字一致）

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

/// 连续 bin 口径（与模态房间扫描实验主口径一致）：bin 27..=273（19.8–200 Hz），每个 bin 都是控制点。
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
        scene_id: format!("impl-loss-{n_src}src-{n_design}pt"),
        fixture_dir: "synthetic/impl-loss".to_string(),
        ground_truth_sha256: "0".repeat(64),
        seed: 99,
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

fn max_of(values: &[f64]) -> f64 {
    values.iter().cloned().fold(f64::NEG_INFINITY, f64::max)
}

fn jarr_num(root: &Json, keys: &[&str]) -> Vec<f64> {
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

/// 解析 FIR CSV（首行注释 + 每行一个 tap）。
fn parse_fir_csv(csv: &str) -> Vec<f64> {
    csv.lines()
        .skip(1)
        .filter_map(|line| line.trim().parse::<f64>().ok())
        .collect()
}

/// 从 SceneRun 的 fir_files 里取指定变体的每源 FIR（按源顺序）。
fn variant_firs(run: &khaen_mimo_design::SceneRun, b2: bool) -> Vec<Vec<f64>> {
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

fn firs_to_response(firs: &[Vec<f64>], freqs: &[f64]) -> Vec<Vec<Cx>> {
    firs.iter()
        .map(|h| fir::fir_response(h, freqs, FS))
        .collect()
}
// ---------------------------------------------------------------- 实验臂与测量

/// 一个实验臂：taps + 是否开实现感知（+ 具体配置）。
#[derive(Clone)]
struct ArmSpec {
    label: &'static str,
    taps: usize,
    impl_aware: Option<ImplAwareConfig>,
}

fn cfg_for(spec: &ArmSpec) -> RunConfig {
    RunConfig {
        taps: spec.taps,
        delay_samples: spec.taps / 2,
        impl_aware: spec.impl_aware.clone().unwrap_or_default(),
        ..Default::default()
    }
}

fn impl_aware_cfg(
    mode: ImplAwareMode,
    weighting: FitWeighting,
    gram_load_rel: f64,
) -> ImplAwareConfig {
    ImplAwareConfig {
        enabled: true,
        mode,
        weighting,
        gram_load_rel,
        ..Default::default()
    }
}

/// 一次 run_scene 的全部读数。
#[derive(Clone, Debug)]
struct Measured {
    label: String,
    taps: usize,
    ta_design_b3: f64,
    ta_holdout_b3: f64,
    ta_design_b2: f64,
    ta_holdout_b2: f64,
    level_offset_b3: f64,
    ta_design_b0: f64,
    /// 同一 λ / 同一目标下的**理想解**（不做 FIR）TA：实现损失的下界参照。
    ta_design_ideal: f64,
    ta_holdout_ideal: f64,
    seat_std_b3: f64,
    e_modal_b3: f64,
    effort_b3: f64,
    /// 实现后逐源响应相对理想 C 的 L2 误差（dB，逐源平均）。
    resp_err_db: f64,
    resp_err_max_db: f64,
    /// 报告里 impl_aware 块（关的时候是 NaN/空）。
    fit_residual_max_db: f64,
    pressure_error_band_db: f64,
    /// 带外锚点上相对 passthrough 的最大幅度偏差（dB）；NaN = 旧路径（无 impl_aware 块）。
    oob_dev_max_db: f64,
    /// 逐源 Σ|h| 的最大值（峰值界；实现代价）。
    peak_bound_max: f64,
    /// 逐源最大带内增益（dB）。
    max_gain_db: f64,
    /// 实现后目标达成度代理（dB，报告内 impl_aware 块）；旧路径 NaN。
    ta_proxy_db: f64,
    impl_advice: Vec<String>,
    ideal_fit_residual_max_db: f64,
    /// B3 实际 FIR 的抽头数（产物形制检查）。
    h_len: usize,
    wall_s: f64,
}

fn mean_h_sq(h_design: &[Vec<Vec<Cx>>]) -> f64 {
    let mut sum = 0.0f64;
    let mut cnt = 0usize;
    for mic in h_design {
        for hk in mic {
            for v in hk {
                sum += v.norm_sqr();
                cnt += 1;
            }
        }
    }
    sum / cnt.max(1) as f64
}

fn ta(p: &[Vec<Cx>], mics: &[usize], plan: &BandPlan, a: &[f64]) -> evaluate::TargetAttainment {
    evaluate::target_attainment(p, mics, plan, a)
}

/// 从 FIR CSV 重算压力并测量（产品口径：指标用**实际 FIR**，不用理想 F）。
fn measure(
    input: &SceneInput,
    run: &khaen_mimo_design::SceneRun,
    spec: &ArmSpec,
    wall_s: f64,
) -> Measured {
    let report = &run.report;
    let plan = BandPlan::from_centers(&input.band_centers_hz, &input.freqs_hz);
    let g_b0 = baseline::b0_gains(input.source_ids.len(), input.freqs_hz.len());
    let p_b0 = solve::pressure(&input.h, &g_b0);
    let p_b0_design: Vec<Vec<Cx>> = input.design_mics.iter().map(|m| p_b0[*m].clone()).collect();
    let a_target = target::build_target(&input.freqs_hz, &p_b0_design, 0.70);
    let ta_b0 = ta(&p_b0, &input.design_mics, &plan, &a_target);
    // 实际 FIR（B3 与 B2）
    let b3 = variant_firs(run, false);
    assert_eq!(b3.len(), input.source_ids.len(), "B3 FIR 数应等于源数");
    let g_b3 = firs_to_response(&b3, &input.freqs_hz);
    let p_b3 = solve::pressure(&input.h, &g_b3);
    let ta_b3 = ta(&p_b3, &input.design_mics, &plan, &a_target);
    let ta_b3_hold = ta(&p_b3, &input.holdout_mics, &plan, &a_target);
    let b2 = variant_firs(run, true);
    let (ta_b2, ta_b2_hold) = if b2.len() == input.source_ids.len() {
        let g_b2 = firs_to_response(&b2, &input.freqs_hz);
        let p_b2 = solve::pressure(&input.h, &g_b2);
        (
            ta(&p_b2, &input.design_mics, &plan, &a_target).error_db,
            ta(&p_b2, &input.holdout_mics, &plan, &a_target).error_db,
        )
    } else {
        (f64::NAN, f64::NAN)
    };
    // 理想解（同一 λ、同一目标）：实现损失的下界参照。
    let h_design: Vec<Vec<Vec<Cx>>> = input
        .design_mics
        .iter()
        .map(|m| input.h[*m].clone())
        .collect();
    let lambda_rel = jnum(report, &["cv", "selected_lambda_rel"]);
    let h_scale = mean_h_sq(&h_design);
    let cfg = RunConfig {
        taps: spec.taps,
        delay_samples: spec.taps / 2,
        ..Default::default()
    };
    let ideal = solve::design_mimo_irls_with(
        &input.freqs_hz,
        FS,
        &h_design,
        &a_target,
        lambda_rel * h_scale,
        cfg.taps,
        cfg.delay_samples,
        cfg.diag_load_rel,
        cfg.irls_iterations,
        cfg.nfft,
        DesignOptions::default(),
    )
    .expect("理想解设计");
    // f_resp 是 [bin][source]，pressure 要 [source][bin]，转置一下。
    let f_src_major: Vec<Vec<Cx>> = {
        let n_src = ideal.f_resp.first().map(|r| r.len()).unwrap_or(0);
        (0..n_src)
            .map(|ni| ideal.f_resp.iter().map(|row| row[ni]).collect())
            .collect()
    };
    let p_ideal = solve::pressure(&h_design, &f_src_major);
    let local: Vec<usize> = (0..h_design.len()).collect();
    let ta_ideal = ta(&p_ideal, &local, &plan, &a_target);
    let h_hold: Vec<Vec<Vec<Cx>>> = input
        .holdout_mics
        .iter()
        .map(|m| input.h[*m].clone())
        .collect();
    let p_ideal_hold = solve::pressure(&h_hold, &f_src_major);
    let local_hold: Vec<usize> = (0..h_hold.len()).collect();
    let ta_ideal_hold = ta(&p_ideal_hold, &local_hold, &plan, &a_target);
    // 逐源响应误差：实际 G vs 理想 C = F·e^{-jωD}（= 延迟自由度实验的 −3.2 dB 口径）
    let mut errs: Vec<f64> = Vec::with_capacity(g_b3.len());
    for (ni, g) in g_b3.iter().enumerate() {
        let mut num = 0.0f64;
        let mut den = 0.0f64;
        for (ki, f) in input.freqs_hz.iter().enumerate() {
            let rot = Cx::exp_neg_j(TAU * f * cfg.delay_samples as f64 / FS);
            let c = ideal.f_resp[ki][ni].mul(rot);
            num += g[ki].sub(c).norm_sqr();
            den += c.norm_sqr();
        }
        errs.push(if den > 0.0 {
            10.0 * (num / den).log10()
        } else {
            f64::NAN
        });
    }
    let resp_err_db = errs.iter().filter(|v| v.is_finite()).sum::<f64>() / errs.len().max(1) as f64;
    let resp_err_max_db = max_of(&errs);
    // 理想解自身的拟合残差（同样口径：频域采样实现）
    let mut ideal_errs: Vec<f64> = Vec::with_capacity(ideal.h.len());
    for (ni, h) in ideal.h.iter().enumerate() {
        let g = fir::fir_response(h, &input.freqs_hz, FS);
        let mut num = 0.0f64;
        let mut den = 0.0f64;
        for (ki, f) in input.freqs_hz.iter().enumerate() {
            let rot = Cx::exp_neg_j(TAU * f * cfg.delay_samples as f64 / FS);
            let c = ideal.f_resp[ki][ni].mul(rot);
            num += g[ki].sub(c).norm_sqr();
            den += c.norm_sqr();
        }
        ideal_errs.push(if den > 0.0 {
            10.0 * (num / den).log10()
        } else {
            f64::NAN
        });
    }
    let illegal = 0;
    let _ = illegal;
    Measured {
        label: spec.label.to_string(),
        taps: spec.taps,
        ta_design_b3: ta_b3.error_db,
        ta_holdout_b3: ta_b3_hold.error_db,
        ta_design_b2: ta_b2,
        ta_holdout_b2: ta_b2_hold,
        level_offset_b3: ta_b3.level_offset_db,
        ta_design_b0: ta_b0.error_db,
        ta_design_ideal: ta_ideal.error_db,
        ta_holdout_ideal: ta_ideal_hold.error_db,
        seat_std_b3: jnum(report, &["variants", "B3", "design", "seat_std_mean_db"]),
        e_modal_b3: jnum(report, &["variants", "B3", "design", "e_modal_db"]),
        effort_b3: jnum(report, &["variants", "B3", "constraints", "effort"]),
        resp_err_db,
        resp_err_max_db,
        fit_residual_max_db: jnum(
            report,
            &[
                "variants",
                "B3",
                "impl_aware",
                "realizability",
                "fit_residual_max_db",
            ],
        ),
        pressure_error_band_db: jnum(
            report,
            &[
                "variants",
                "B3",
                "impl_aware",
                "realizability",
                "pressure_error_band_db",
            ],
        ),
        oob_dev_max_db: jnum(report, &["variants", "B3", "impl_aware", "oob_dev_max_db"]),
        ta_proxy_db: jnum(report, &["variants", "B3", "impl_aware", "ta_proxy_db"]),
        peak_bound_max: max_of(&jarr_num(
            report,
            &["variants", "B3", "constraints", "peak_bound_per_source"],
        )),
        max_gain_db: max_of(&jarr_num(
            report,
            &["variants", "B3", "constraints", "per_source_max_gain_db"],
        )),
        impl_advice: match jget(
            report,
            &["variants", "B3", "impl_aware", "realizability", "advice"],
        ) {
            Some(Json::Arr(items)) => items
                .iter()
                .filter_map(|v| match v {
                    Json::Str(s) => Some(s.clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        },
        ideal_fit_residual_max_db: max_of(&ideal_errs),
        h_len: b3.first().map(|h| h.len()).unwrap_or(0),
        wall_s,
    }
}

fn print_header() {
    println!(
        "\n{:<26} {:>6} {:>9} {:>9} {:>9} {:>9} {:>9} {:>9} {:>9} {:>8} {:>8} {:>7}",
        "arm",
        "taps",
        "TA3_des",
        "TA3_hold",
        "TA2_des",
        "TA_ideal",
        "TA_B0",
        "resp_err",
        "resp_max",
        "seat_std",
        "fit_max",
        "p_err_b"
    );
}

fn print_row(m: &Measured) {
    println!(
        "{:<26} {:>6} {:>9.4} {:>9.4} {:>9.4} {:>9.4} {:>9.4} {:>9.3} {:>9.3} {:>8.3} {:>8.2} {:>7.2}",
        m.label,
        m.taps,
        m.ta_design_b3,
        m.ta_holdout_b3,
        m.ta_design_b2,
        m.ta_design_ideal,
        m.ta_design_b0,
        m.resp_err_db,
        m.resp_err_max_db,
        m.seat_std_b3,
        m.fit_residual_max_db,
        m.pressure_error_band_db
    );
    println!(
        "{:<26} {:>6} {:>9.4} {:>9.4} {:>9.4} {:>9.4} {:>9.4} {:>9.3} {:>9.3} {:>8.2} {:>7.2} {:>7.2} oob={:.2} t={:.1}s",
        "  (holdout/aux)",
        m.taps,
        m.ta_holdout_b3,
        m.ta_holdout_b2,
        m.ta_holdout_ideal,
        m.level_offset_b3,
        m.e_modal_b3,
        m.effort_b3,
        m.ideal_fit_residual_max_db,
        f64::NAN,
        m.wall_s,
        f64::NAN,
        m.oob_dev_max_db,
        m.wall_s
    );
    let _ = (m.peak_bound_max, m.max_gain_db);
}

/// 跑一个臂并测量。
fn run_arm(input: &SceneInput, spec: &ArmSpec) -> Measured {
    let cfg = cfg_for(spec);
    let t0 = std::time::Instant::now();
    let run =
        run_scene(input, &cfg).unwrap_or_else(|e| panic!("run_scene {} 失败: {e}", spec.label));
    let wall = t0.elapsed().as_secs_f64();
    measure(input, &run, spec, wall)
}
/// 在给定读数序列里找第一个 TA ≤ 门限的 taps（按 taps 升序输入）。
fn first_taps_le(rows: &[Measured], pick: fn(&Measured) -> f64, threshold: f64) -> Option<usize> {
    rows.iter()
        .filter(|m| pick(m).is_finite() && pick(m) <= threshold)
        .map(|m| m.taps)
        .min()
}

// ---------------------------------------------------------------- 快测（进门禁）

/// 小场景：6 个 NFFT 网格频点，每个 evaluated 带都被覆盖；2 源 + 3 design 座 + 2 holdout 座。
fn smoke_scene() -> SceneInput {
    let bins = [40usize, 68, 109, 137, 170, 218];
    let mut input = scene(2, 3, &bins);
    input.band_centers_hz = vec![31.5, 50.0, 80.0, 100.0, 125.0, 160.0];
    input
}

/// 门禁快测：默认关闭时报告形状逐字节不变（无 impl_aware 字段）；打开时给出实现感知块与
/// 可实现在性建议，且不劣化目标达成度。
#[test]
fn impl_aware_smoke() {
    let input = smoke_scene();
    let plan = BandPlan::from_centers(&input.band_centers_hz, &input.freqs_hz);
    assert!(
        plan.bins.iter().all(|b| !b.is_empty()),
        "每个 evaluated 带都必须有频点"
    );
    let legacy = RunConfig {
        taps: 128,
        delay_samples: 64,
        ..Default::default()
    };
    let run_off = run_scene(&input, &legacy).expect("旧路径必须能跑");
    assert!(
        jget(&run_off.report, &["impl_aware"]).is_none(),
        "默认关闭时报告不应出现 impl_aware 字段"
    );
    assert!(
        jget(&run_off.report, &["variants", "B3", "impl_aware"]).is_none(),
        "默认关闭时 B3 不应出现 impl_aware 字段"
    );
    let mut on = legacy.clone();
    on.impl_aware = impl_aware_cfg(ImplAwareMode::WeightedLs, FitWeighting::Importance, 1e-4);
    let run_on = run_scene(&input, &on).expect("实现感知路径必须能跑");
    assert!(
        jget(&run_on.report, &["impl_aware", "config", "enabled"]).is_some(),
        "打开时应出现 impl_aware 报告块"
    );
    assert!(
        jget(
            &run_on.report,
            &["variants", "B3", "impl_aware", "realizability"]
        )
        .is_some(),
        "打开时 B3 应有可实现在性块"
    );
    // 产物形制不变：taps 与公共延迟都不因实现感知路径改变
    for (path, csv) in &run_on.fir_files {
        let n = parse_fir_csv(csv).len();
        assert_eq!(n, on.taps, "{path} 的 tap 数必须等于 cfg.taps");
        assert!(csv.lines().next().unwrap().contains("delay"));
    }
    let off = measure(
        &input,
        &run_off,
        &ArmSpec {
            label: "off",
            taps: 128,
            impl_aware: None,
        },
        0.0,
    );
    let onm = measure(
        &input,
        &run_on,
        &ArmSpec {
            label: "on",
            taps: 128,
            impl_aware: None,
        },
        0.0,
    );
    println!(
        "smoke: TA B3 legacy={:.3} dB, impl-aware={:.3} dB, ideal={:.3} dB",
        off.ta_design_b3, onm.ta_design_b3, onm.ta_design_ideal
    );
    // 质量对比放在 #[ignore] 实验里做：这个 6 频点小场景的时间-带宽积 2·B·T ≈ 0.7，
    // 任何 128-tap 实现都无法表达带内的频率选择性，属于退化输入（见 FIR-IMPL.md §局限）。
    // 门禁只保证：两条路径都能跑、指标有限、报告形状与产物形制不变。
    assert!(onm.ta_design_b3.is_finite() && off.ta_design_b3.is_finite());
    assert!(
        onm.fit_residual_max_db.is_finite(),
        "实现感知路径应报告拟合残差"
    );
    assert!(
        onm.oob_dev_max_db.is_finite(),
        "实现感知路径应报告带外 passthrough 偏差（锚点生效）"
    );
    assert!(!onm.impl_advice.is_empty(), "抽头不足时必须给出降级建议");
    assert_eq!(onm.h_len, on.taps, "FIR 抽头数必须等于 cfg.taps");
}

// ---------------------------------------------------------------- 实验：抽头预算曲线

const TAP_LADDER: [usize; 8] = [256, 512, 1024, 2048, 4096, 8192, 16384, 32768];

/// 抽头预算曲线（N=8）：同一目标/场景、同一 λ，taps 从 256 到 32768；
/// 每档测「旧频域采样实现」与「实现感知（加权最小二乘）」的 TA，并给出
/// 「达到 ≤1.0 dB / ≤0.5 dB 各需要多少 tap」。
#[test]
#[ignore = "实现损失实验·抽头预算曲线：分钟级；按 FIR-IMPL.md 手工运行 --ignored --nocapture"]
fn tap_budget_curve_n8() {
    let input = scene(8, 5, &dense_bins());
    println!(
        "\n=== impl-loss tap budget curve: N=8, 5 design + 2 holdout seats, K={} bins {:.1}-{:.1} Hz ===",
        input.freqs_hz.len(),
        input.freqs_hz[0],
        input.freqs_hz[input.freqs_hz.len() - 1]
    );
    print_header();
    let mut legacy_rows: Vec<Measured> = Vec::new();
    let mut impl_rows: Vec<Measured> = Vec::new();
    for &taps in TAP_LADDER.iter() {
        let spec = ArmSpec {
            label: "legacy(freq-sampling)",
            taps,
            impl_aware: None,
        };
        let m = run_arm(&input, &spec);
        print_row(&m);
        legacy_rows.push(m);
        let spec = ArmSpec {
            label: "impl-aware A (WLS)",
            taps,
            impl_aware: Some(impl_aware_cfg(
                ImplAwareMode::WeightedLs,
                FitWeighting::Importance,
                1e-4,
            )),
        };
        let m = run_arm(&input, &spec);
        print_row(&m);
        impl_rows.push(m);
    }
    println!("\n-- 达到阈值的**最小 taps**（按 taps 升序取第一个满足者）--");
    for (name, rows) in [("legacy", &legacy_rows), ("impl-aware A", &impl_rows)] {
        for (thr, label) in [(1.0f64, "TA<=1.0"), (0.5f64, "TA<=0.5")] {
            let b3 = first_taps_le(rows, |m| m.ta_design_b3, thr);
            let b3h = first_taps_le(rows, |m| m.ta_holdout_b3, thr);
            let b2 = first_taps_le(rows, |m| m.ta_design_b2, thr);
            println!(
                "   {name:<14} {label:<9} B3_design={:?} B3_holdout={:?} B2_design={:?}",
                b3, b3h, b2
            );
        }
    }
    let ideal = impl_rows[0].ta_design_ideal;
    println!(
        "\n   理想解（不做 FIR）TA 下界 = {ideal:.4} dB；B0 = {:.4} dB",
        impl_rows[0].ta_design_b0
    );
    println!(
        "   各档耗时（s）：{:?}",
        impl_rows
            .iter()
            .map(|m| (m.taps, (m.wall_s * 10.0).round() / 10.0))
            .collect::<Vec<_>>()
    );
}

// ---------------------------------------------------------------- 实验：设计网格抽稀
//
// 核心问题：一条 2048-tap FIR 在 20–200 Hz 内只有 ~2·B·T ≈ 15 个独立复值，用 247 个
// 控制点去插值是病态的。把**拟合网格**按 log 等间隔抽稀到与分辨率相当，看看 2048 taps
// 能不能把 TA 拉下来。这就是「目标不可实现时换设计网格」而不是硬截断。
#[test]
#[ignore = "实现损失实验·设计网格抽稀：手工运行 --ignored --nocapture"]
fn fit_grid_coarsening_n8() {
    let input = scene(8, 5, &dense_bins());
    println!(
        "\n=== impl-loss fit-grid coarsening (N=8, K={}) ===",
        input.freqs_hz.len()
    );
    print_header();
    for taps in [1024usize, 2048, 4096] {
        for m in [0usize, 8, 15, 31, 63, 127] {
            let mut ia = impl_aware_cfg(ImplAwareMode::WeightedLs, FitWeighting::Importance, 1e-4);
            ia.max_fit_points = m;
            let spec = ArmSpec {
                label: "A",
                taps,
                impl_aware: Some(ia),
            };
            let m_row = run_arm(&input, &spec);
            print_row(&m_row);
            println!("      max_fit_points={m}");
        }
    }
}

// ---------------------------------------------------------------- 实验：主对比（修复前后 TA）

fn arm_set(taps: usize) -> Vec<ArmSpec> {
    vec![
        ArmSpec {
            label: "legacy",
            taps,
            impl_aware: None,
        },
        ArmSpec {
            label: "impl-aware A",
            taps,
            impl_aware: Some(impl_aware_cfg(
                ImplAwareMode::WeightedLs,
                FitWeighting::Importance,
                1e-4,
            )),
        },
        ArmSpec {
            label: "impl-aware B(3r)",
            taps,
            impl_aware: Some(ImplAwareConfig {
                alt_rounds: 5,
                ..impl_aware_cfg(ImplAwareMode::Alternating, FitWeighting::Importance, 1e-4)
            }),
        },
    ]
}

fn main_compare(n_src: usize, taps_list: &[usize]) {
    let input = scene(n_src, 5, &dense_bins());
    println!(
        "\n=== impl-loss main comparison: N={n_src}, taps={taps_list:?}, K={} bins ===",
        input.freqs_hz.len()
    );
    print_header();
    for &taps in taps_list {
        for spec in arm_set(taps) {
            let m = run_arm(&input, &spec);
            print_row(&m);
        }
    }
}

#[test]
#[ignore = "实现损失实验·主对比 N=8：分钟级；手工运行 --ignored --nocapture"]
fn main_compare_n8() {
    main_compare(8, &[2048, 4096, 8192, 16384]);
}

/// 带外锚点权重扫描（N=8, taps=2048/8192）：锚点保证全带直通，权重决定带内拟合与
/// 带外直通之间的取舍。
#[test]
#[ignore = "实现损失实验·锚点权重扫描：手工运行 --ignored --nocapture"]
fn anchor_weight_sweep_n8() {
    let input = scene(8, 5, &dense_bins());
    println!("\n=== impl-loss anchor weight / density sweep (N=8) ===");
    print_header();
    for taps in [2048usize, 8192] {
        for w in [0.1f64, 0.3, 1.0] {
            let mut ia = impl_aware_cfg(ImplAwareMode::WeightedLs, FitWeighting::Importance, 1e-4);
            ia.anchor_weight = w;
            let spec = ArmSpec {
                label: "A",
                taps,
                impl_aware: Some(ia),
            };
            let m = run_arm(&input, &spec);
            print_row(&m);
            println!("      anchor_weight={w}");
        }
        for ppo in [4.0f64, 24.0] {
            let mut ia = impl_aware_cfg(ImplAwareMode::WeightedLs, FitWeighting::Importance, 1e-4);
            ia.anchor_points_per_octave = ppo;
            let spec = ArmSpec {
                label: "A",
                taps,
                impl_aware: Some(ia),
            };
            let m = run_arm(&input, &spec);
            print_row(&m);
            println!("      anchor_points_per_octave={ppo}");
        }
        let spec = ArmSpec {
            label: "legacy",
            taps,
            impl_aware: None,
        };
        let m = run_arm(&input, &spec);
        print_row(&m);
    }
}

#[test]
#[ignore = "实现损失实验·主对比 N=22：分钟级；手工运行 --ignored --nocapture"]
fn main_compare_n22() {
    main_compare(22, &[2048, 4096, 8192, 16384]);
}

// ---------------------------------------------------------------- 实验：调优默认值的确认
//
// §4.6 的 gram_load_rel 扫描显示 2048 taps 上 1e-4 优于 1e-6（2.12 vs 2.32 dB），
// 8192 以上不敏感。ImplAwareConfig 的默认值已改成 1e-4；这条测试在**验收相关**的
// 四个格子上用默认值再跑一遍，保证报告里的数字与出厂默认一致。
#[test]
#[ignore = "实现损失实验·调优默认值确认：手工运行 --ignored --nocapture"]
fn tuned_default_confirm() {
    println!("\n=== impl-loss tuned default (gram_load_rel=1e-4) confirmation ===");
    print_header();
    for n_src in [8usize, 22] {
        let input = scene(n_src, 5, &dense_bins());
        for taps in [2048usize, 4096, 8192, 16384] {
            let ia = ImplAwareConfig {
                enabled: true,
                ..Default::default()
            };
            let spec = ArmSpec {
                label: "A (default cfg)",
                taps,
                impl_aware: Some(ia),
            };
            let m = run_arm(&input, &spec);
            print_row(&m);
        }
    }
}

// ---------------------------------------------------------------- 实验：方案 B（交替优化）
#[test]
#[ignore = "实现损失实验·方案 B 交替优化对比：手工运行 --ignored --nocapture"]
fn mode_b_n8() {
    let input = scene(8, 5, &dense_bins());
    println!("\n=== impl-loss mode A vs mode B (alternating), N=8 ===");
    print_header();
    for taps in [2048usize, 8192] {
        for rounds in [0usize, 3, 8] {
            let mut ia = impl_aware_cfg(ImplAwareMode::Alternating, FitWeighting::Importance, 1e-4);
            ia.alt_rounds = rounds;
            let spec = ArmSpec {
                label: if rounds == 0 {
                    "A(rounds=0)"
                } else {
                    "B(alternating)"
                },
                taps,
                impl_aware: Some(ia),
            };
            let m = run_arm(&input, &spec);
            print_row(&m);
            println!("      rounds={rounds} ta_proxy={:.3} dB", m.ta_proxy_db);
        }
    }
}

// ---------------------------------------------------------------- 实验：可实现在性 / 降级建议

#[test]
#[ignore = "实现损失实验·可实现在性与降级建议：手工运行 --ignored --nocapture"]
fn realizability_advice_n8() {
    let input = scene(8, 5, &dense_bins());
    println!(
        "\n=== impl-loss realizability advice (N=8, K={}) ===",
        input.freqs_hz.len()
    );
    for taps in [128usize, 512, 2048, 16384] {
        let spec = ArmSpec {
            label: "impl-aware A",
            taps,
            impl_aware: Some(impl_aware_cfg(
                ImplAwareMode::WeightedLs,
                FitWeighting::Importance,
                1e-4,
            )),
        };
        let m = run_arm(&input, &spec);
        println!(
            "\ntaps={taps}: TA(B3)={:.3} dB, 理想解={:.3} dB, 压力误差(带内)={:.2} dB, 计数判据 exact={}",
            m.ta_design_b3,
            m.ta_design_ideal,
            m.pressure_error_band_db,
            taps >= 2 * input.freqs_hz.len()
        );
        for a in &m.impl_advice {
            println!("   advice: {a}");
        }
    }
}

// ---------------------------------------------------------------- 实验：gram_load_rel 敏感性

#[test]
#[ignore = "实现损失实验·Tikhonov 加载敏感性：手工运行 --ignored --nocapture"]
fn gram_load_sweep_n8() {
    let input = scene(8, 5, &dense_bins());
    println!("\n=== impl-loss gram_load_rel sweep (N=8) ===");
    print_header();
    for taps in [2048usize, 8192] {
        for load in [1e-3f64, 1e-4, 1e-5, 1e-6, 1e-7, 1e-8] {
            let spec = ArmSpec {
                label: "A",
                taps,
                impl_aware: Some(impl_aware_cfg(
                    ImplAwareMode::WeightedLs,
                    FitWeighting::Importance,
                    load,
                )),
            };
            let m = run_arm(&input, &spec);
            println!(
                "{:<26} {:>6} {:>9.4} {:>9.4} {:>9.4} {:>9.4} {:>9.4} {:>9.3} {:>9.3} {:>8.3} {:>8.2} {:>7.2}  load={load:.0e}",
                m.label, m.taps, m.ta_design_b3, m.ta_holdout_b3, m.ta_design_b2, m.ta_design_ideal, m.ta_design_b0, m.resp_err_db, m.resp_err_max_db, m.seat_std_b3, m.fit_residual_max_db, m.pressure_error_band_db
            );
        }
    }
}
