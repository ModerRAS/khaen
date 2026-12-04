//! T96：声源数量 N 扫描 —— 离线仿真（SIMULATED ONLY；不碰设备、不出声、不改算法数值路径）。
//!
//! ## 问题
//! 审计（HANDOFF/20261203-khaen-cal-mimo-validation/AUDIT.md）与 T95 之后，B2/B3 的
//! design e_modal 改善是 −3.40 / −3.50 dB，但那只用了 2 个声源的合成场景；实际设备是
//! MOTU UltraLite-mk5 的 22 路输出。本文件把"声源数 N → 改善上限"做成可重复运行的扫描：
//! 房间 / 座位 / 目标曲线（target_beta=0.70）/ 求解流程（RunConfig::default()）全部固定，
//! 只改声源数与声源位置。
//!
//! 运行（慢，默认 #[ignore]，不进 CI）：
//!
//!     cargo test -p khaen-mimo-design --release --offline --test t96_source_scaling \
//!         -- --ignored --nocapture
//!
//! 产出手工抄进 HANDOFF/20261203-khaen-cal-mimo-validation/SCALING.md。
//!
//! ## 为什么不能直接复用 tests/objectives_v2.rs 的合成夹具
//! 那个夹具的 H 在座位之间是秩 1 的（证明见
//! t96_objectives_v2_fixture_is_spatially_rank_one）：所有座位看到的空间图样完全相同，
//! 任何 MIMO 滤波都退化成全局标量，声源数在物理上没有自由度可言。因此本扫描另建
//! 模态房间模型（刚性壁矩形房间的模态求和 Green 函数），使 H 在座位之间有真实的
//! 干涉/秩结构。
//!
//! ## 固定假设（与 SCALING.md 一致）
//! - 房间 6.4 × 4.8 × 2.6 m，c=343 m/s，T60=0.5 s（ζ_n = ln1000/(ω_n·T60)），
//!   模态截断 260 Hz，含 (0,0,0) 压缩项；
//! - 座位 x=0.66·Lx、z=1.2 m，沿 y 排开：design 座等距（间距 4/(n_design+1) m），
//!   holdout 座固定在 y=0.4 / 4.4 m（不参与设计选择，与 N 无关）；
//! - 声源 N 个等距排在前墙（x=0.3 m, z=0.35 m）：y_n=(n+0.5)·Ly/N；
//! - 频点必须落在 NFFT=65536 的 FFT bin 上（契约要求，见 fir.rs 的网格检查）。主口径用
//!   连续 bin（bin 27..=273 = 19.8–200 Hz，无插值）；另给 1/12 oct 稀疏网做敏感性对照；
//! - H 的绝对标定：用 N=2 场景的逐项 RMS=1 定一个与 N 无关的常数（见 h_unit_scale）。
//!
//! synthetic only：不读文件、不碰设备。

#![allow(clippy::type_complexity)]

use khaen_mimo_design::report::Json;
use khaen_mimo_design::{run_scene, Cx, RunConfig, SceneInput};

const FS: f64 = 48_000.0;
const NFFT: usize = 65_536;
const TAU: f64 = std::f64::consts::TAU;

// ---------------------------------------------------------------- 房间模型

const ROOM_LX: f64 = 6.4;
const ROOM_LY: f64 = 4.8;
const ROOM_LZ: f64 = 2.6;
const SPEED_OF_SOUND: f64 = 343.0;
/// 全频带统一 RT60（模态阻尼 ζ_n = ln1000/(ω_n·T60)）。
const ROOM_T60_S: f64 = 0.5;
const MODE_F_MAX_HZ: f64 = 260.0;
/// 座位距前墙比例 / 耳高。
const SEAT_X_FRACTION: f64 = 0.66;
const SEAT_Z: f64 = 1.2;

struct Mode {
    nx: u32,
    ny: u32,
    nz: u32,
    /// 无阻尼角频率（rad/s）；(0,0,0) 压缩项为 0。
    wn: f64,
    zeta: f64,
}

impl Mode {
    /// 模态形状 Ψ_n(p) = cos(nx π x/Lx)·cos(ny π y/Ly)·cos(nz π z/Lz)。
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

/// 模态求和 Green 函数（常数因子无关：所有指标都是比值）。
///
///     H(f) = Σ_n Ψ_n(r_s)·Ψ_n(r_m) / (ω_n² − ω² + 2j ζ_n ω_n ω)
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

// ---------------------------------------------------------------- 场景几何

/// design 座（参与求解）与 holdout 座（只评估）。
///
/// design 座沿 y 等距，间距 4/(n_design+1) m；holdout 座固定在 y=0.4 / 4.4 m，
/// 与 N、n_design 都无关 —— 保证"房间/座位固定，只改声源数"。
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

/// 确定性低差异序列（golden ratio 小数部分），返回 [-0.5, 0.5)。
///
/// 给等距声源加固定抖动用。原因（本题实测踩到过的对称性伪影）：理想矩形房间里
/// 等距、同相、半整数偏移的声源阵列满足 Σ_s cos(ny π (s+0.5)/N) = 0 (ny ≥ 1, 实部)，
/// 即 B0 的 y 向模态被精确抵消，座位方向的 B0 变成完全均匀的退化场
/// （实测 seat_std = 0.0000 dB），空间指标失去意义。真实房间里声源不可能是理想等距，
/// 因此用固定（可复现）抖动打破这个退化：抖动幅度 ±0.45 个间距。
fn golden_jitter(n: usize) -> f64 {
    ((n as f64 + 1.0) * 0.618_033_988_749_894_9).fract() - 0.5
}

/// N 个声源排在前墙（x=0.3 m, z=0.35 m）：等距 + 固定抖动，
/// y_n = (n + 0.5 + 0.9·jitter_n)·Ly/N（N 变大时同一排变密，且新增点不与旧点重合）。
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

// ---------------------------------------------------------------- 频点网格

fn bin_hz(bin: usize) -> f64 {
    bin as f64 * FS / NFFT as f64
}

/// 连续 bin 口径：bin 27..=273（19.8–200 Hz），每个 bin 都是控制点 → FIR 无需插值。
fn dense_bins() -> Vec<usize> {
    (27..=273).collect()
}

/// 1/12 oct 口径（20 Hz 起），snap 到 FFT bin 后去重 —— 模拟真实测量分辨率。
fn log_bins() -> Vec<usize> {
    let mut bins: Vec<usize> = Vec::new();
    let mut step = 0usize;
    loop {
        let f = 20.0 * (2.0f64).powf(step as f64 / 12.0);
        if f > 200.0 {
            break;
        }
        let bin = (f * NFFT as f64 / FS).round() as usize;
        if bins.last().copied() != Some(bin) {
            bins.push(bin);
        }
        step += 1;
    }
    bins
}

// ---------------------------------------------------------------- 场景构造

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

/// 未标定的 H[mic][bin][src]。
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

/// 单位换算常数：把模态求和的自然量级（~1e-5）标到 |H|~O(1)。
///
/// 用 N=2 场景的逐项 RMS = 1 定标，并对所有 N 使用同一个常数：这是"同一房间、
/// 同一传声器、同一驱动电平下的一伏特→一帕斯卡"换算，与装了几个通道无关。
/// 所有指标都是比值，常数本身不改变 e_modal / effort 的相对结论
/// （λ_abs = λ_rel·mean|H|² 同步缩放、f 反向缩放、P = H·f 不变）；但它决定
/// +6 dB 每源增益帽（solve::F_MAG_CAP_DB）在什么绝对电平上起作用，必须固定，
/// 并对齐 tests/objectives_v2.rs 夹具的 |H|~O(1) 约定。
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
        scene_id: format!("t96-modal-{n_src}src-{n_design}pt"),
        fixture_dir: "synthetic/t96-modal".to_string(),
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

fn jnum(root: &Json, keys: &[&str]) -> Option<f64> {
    match jget(root, keys)? {
        Json::Num(v) => Some(*v),
        _ => None,
    }
}

fn jbool(root: &Json, keys: &[&str]) -> Option<bool> {
    match jget(root, keys)? {
        Json::Bool(v) => Some(*v),
        _ => None,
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

/// 逐带空间统计的带内平均（仅取有限值）；key 例如 "std_db" / "p90_p10_db"。
fn mean_spatial(root: &Json, keys: &[&str], key: &str) -> f64 {
    let Some(Json::Arr(items)) = jget(root, keys) else {
        return f64::NAN;
    };
    let mut sum = 0.0;
    let mut n = 0usize;
    for item in items {
        if let Some(Json::Num(v)) = jget(item, &[key]) {
            if v.is_finite() {
                sum += v;
                n += 1;
            }
        }
    }
    if n > 0 {
        sum / n as f64
    } else {
        f64::NAN
    }
}

/// 一个 N 的扫描结果（全部取自 report.json 的既有字段，不新增口径）。
#[derive(Clone, Copy)]
struct Row {
    n_src: usize,
    e_b0: f64,
    e_b2: f64,
    e_b3: f64,
    hold_b2: f64,
    hold_b3: f64,
    r_max_b3: f64,
    effort_b2: f64,
    effort_b3: f64,
    effort_vs_base_b3: f64,
    peak_pred_b3: f64,
    peak_bound_b3: f64,
    max_gain_db_b3: f64,
    headroom_ok_b3: bool,
    lambda_b3: f64,
    seat_std_b0: f64,
    seat_std_b3: f64,
    spat_std_b3: f64,
    p90p10_b3: f64,
    /// B0 在座位之间的逐 bin 电平 std 中位数（dB）：衡量"未处理时"的空间起伏。
    b0_median_seat_std: f64,
}

fn row_of(n_src: usize, report: &Json) -> Row {
    Row {
        n_src,
        e_b0: jnum(report, &["variants", "B0", "design", "e_modal_db"]).unwrap_or(f64::NAN),
        e_b2: jnum(report, &["variants", "B2", "design", "e_modal_db"]).unwrap_or(f64::NAN),
        e_b3: jnum(report, &["variants", "B3", "design", "e_modal_db"]).unwrap_or(f64::NAN),
        hold_b2: jnum(report, &["variants", "B2", "holdout", "e_modal_db"]).unwrap_or(f64::NAN),
        hold_b3: jnum(report, &["variants", "B3", "holdout", "e_modal_db"]).unwrap_or(f64::NAN),
        r_max_b3: jnum(report, &["variants", "B3", "design", "r_max"]).unwrap_or(f64::NAN),
        effort_b2: jnum(report, &["variants", "B2", "constraints", "effort"]).unwrap_or(f64::NAN),
        effort_b3: jnum(report, &["variants", "B3", "constraints", "effort"]).unwrap_or(f64::NAN),
        effort_vs_base_b3: jnum(
            report,
            &["variants", "B3", "constraints", "effort_vs_baseline"],
        )
        .unwrap_or(f64::NAN),
        peak_pred_b3: max_of(&jarr(
            report,
            &["variants", "B3", "constraints", "predicted_peak_per_source"],
        )),
        peak_bound_b3: max_of(&jarr(
            report,
            &["variants", "B3", "constraints", "peak_bound_per_source"],
        )),
        max_gain_db_b3: max_of(&jarr(
            report,
            &["variants", "B3", "constraints", "per_source_max_gain_db"],
        )),
        headroom_ok_b3: jbool(report, &["variants", "B3", "constraints", "headroom_ok"])
            .unwrap_or(false),
        lambda_b3: jnum(report, &["cv", "selected_lambda_rel"]).unwrap_or(f64::NAN),
        seat_std_b0: jnum(report, &["variants", "B0", "design", "seat_std_mean_db"])
            .unwrap_or(f64::NAN),
        seat_std_b3: jnum(report, &["variants", "B3", "design", "seat_std_mean_db"])
            .unwrap_or(f64::NAN),
        spat_std_b3: mean_spatial(report, &["variants", "B3", "design", "spatial"], "std_db"),
        p90p10_b3: mean_spatial(
            report,
            &["variants", "B3", "design", "spatial"],
            "p90_p10_db",
        ),
        b0_median_seat_std: f64::NAN,
    }
}

// ---------------------------------------------------------------- 诊断：秩

/// 两行（两个座位）在给定频点上的归一化内积模：|⟨u_a,u_b⟩| / (‖u_a‖‖u_b‖)。
/// 秩 1（所有座位同一空间图样）时恒为 1；有空间自由度时明显小于 1。
fn row_cosine(h: &[Vec<Vec<Cx>>], bin: usize, mic_a: usize, mic_b: usize) -> f64 {
    let mut dot_re = 0.0f64;
    let mut dot_im = 0.0f64;
    let mut na = 0.0f64;
    let mut nb = 0.0f64;
    for (a, b) in h[mic_a][bin].iter().zip(h[mic_b][bin].iter()) {
        dot_re += a.re * b.re + a.im * b.im;
        dot_im += a.re * b.im - a.im * b.re;
        na += a.norm_sqr();
        nb += b.norm_sqr();
    }
    let denom = (na * nb).sqrt();
    if denom > 0.0 {
        (dot_re * dot_re + dot_im * dot_im).sqrt() / denom
    } else {
        f64::NAN
    }
}

/// tests/objectives_v2.rs 合成夹具的 H 公式（逐字复刻其 make_input）。
fn fixture_like_objectives_v2_h() -> Vec<Vec<Vec<Cx>>> {
    let n_bins = 6;
    let n_mics = 5;
    let mut h = Vec::with_capacity(n_mics);
    for m in 0..n_mics {
        let g = 0.6 + 0.35 * m as f64;
        let mic: Vec<Vec<Cx>> = (0..n_bins)
            .map(|kk| {
                let a = 0.2 * kk as f64 + 0.15 * m as f64;
                vec![
                    Cx::new(g * a.cos(), g * a.sin()),
                    Cx::new(0.55 * g * (a + 1.1).cos(), 0.55 * g * (a + 1.1).sin()),
                ]
            })
            .collect();
        h.push(mic);
    }
    h
}

#[test]
fn t96_objectives_v2_fixture_is_spatially_rank_one() {
    // 该夹具每频点只有 2 个声源、5 个座位；H 的每行都是同一 2-向量乘一个复数标量，
    // 因此"座位之间的空间关系"与声源配比无关 → MIMO 无空间自由度，声源数无法被扫描。
    // 这正是本扫描必须另建模态房间模型的原因。
    let h = fixture_like_objectives_v2_h();
    for bin in 0..6 {
        for mic in 1..5 {
            let cos = row_cosine(&h, bin, 0, mic);
            assert!(
                (cos - 1.0).abs() < 1e-12,
                "bin {bin} mic 0/{mic} 应秩 1（内积模 = 1），实际 {cos}"
            );
        }
    }
}

fn per_bin_seat_std(input: &SceneInput) -> Vec<f64> {
    let n_design = input.design_mics.len();
    (0..input.freqs_hz.len())
        .map(|bin| {
            let levels: Vec<f64> = (0..n_design)
                .map(|m| {
                    let sum = input.h[m][bin]
                        .iter()
                        .fold(Cx::zero(), |acc, v| acc.add(*v));
                    20.0 * sum.abs().log10()
                })
                .collect();
            let mean = levels.iter().sum::<f64>() / levels.len() as f64;
            (levels.iter().map(|v| (v - mean) * (v - mean)).sum::<f64>() / levels.len() as f64)
                .sqrt()
        })
        .collect()
}

#[test]
fn t96_modal_scene_has_spatial_degrees_of_freedom() {
    // 模态房间模型必须在座位之间有真实的空间差异，否则 N 扫描没有意义。
    let input = scene(8, 5, &dense_bins());
    let n_bins = input.freqs_hz.len();
    let n_design = input.design_mics.len();
    // 用最外侧两个 design 座比较（相隔约 2.7 m）。
    let mut decorrelated = 0usize;
    for bin in 0..n_bins {
        if row_cosine(&input.h, bin, 0, n_design - 1) < 0.99 {
            decorrelated += 1;
        }
    }
    assert!(
        decorrelated * 100 >= n_bins * 90,
        "两侧座位在 {decorrelated}/{n_bins} 个频点上空间相关 < 0.99（要求 >= 90%）"
    );
    // B0 在单个座位上存在真实的模态峰谷（不是常数场）。
    let per_bin_power: Vec<f64> = input.h[0]
        .iter()
        .map(|row| row.iter().map(|v| v.norm_sqr()).sum::<f64>())
        .collect();
    let lo = per_bin_power.iter().cloned().fold(f64::INFINITY, f64::min);
    let hi = per_bin_power.iter().cloned().fold(0.0f64, f64::max);
    let spread_db = 10.0 * (hi / lo).log10();
    assert!(
        spread_db > 20.0,
        "模态场景的 B0 逐 bin 功率动态范围只有 {spread_db} dB（应有明显模态峰谷）"
    );

    // B0 本身在座位之间必须有真实的空间起伏（否则空间指标无意义）。
    // 这正是等距同相阵列会精确抵消 y 向模态的那个退化：实测电子间距阵列
    // seat_std = 0.0000 dB，加固定抖动后才正常。
    let mut per_bin_std: Vec<f64> = Vec::with_capacity(n_bins);
    for bin in 0..n_bins {
        let levels: Vec<f64> = (0..n_design)
            .map(|m| {
                let sum: Cx = input.h[m][bin]
                    .iter()
                    .fold(Cx::zero(), |acc, v| acc.add(*v));
                20.0 * sum.abs().log10()
            })
            .collect();
        let mean = levels.iter().sum::<f64>() / levels.len() as f64;
        let var = levels.iter().map(|v| (v - mean) * (v - mean)).sum::<f64>() / levels.len() as f64;
        per_bin_std.push(var.sqrt());
    }
    per_bin_std.sort_by(|a, b| a.partial_cmp(b).expect("有限值"));
    let median_std = per_bin_std[per_bin_std.len() / 2];
    assert!(
        median_std > 0.05,
        "B0 逐 bin 的座位间电平 std 中位数只有 {median_std} dB（座位方向退化：等距同相阵列的对称性伪影为精确 0）"
    );
}

// ---------------------------------------------------------------- 扫描

const SCAN_N: &[usize] = &[2, 4, 8, 16, 22];
/// 主口径 design 座数（对应 L5 的"多点"要求）。
const SCAN_DESIGN_POINTS: usize = 5;
/// 细扫（定位饱和膝点）。
const KNEE_N: &[usize] = &[3, 5, 6, 7, 10, 12];

fn run_one(n_src: usize, n_design: usize, bins: &[usize]) -> Row {
    let input = scene(n_src, n_design, bins);
    let run = run_scene(&input, &RunConfig::default())
        .unwrap_or_else(|e| panic!("N={n_src} n_design={n_design} run_scene 失败: {e}"));
    let mut row = row_of(n_src, &run.report);
    let mut stds = per_bin_seat_std(&input);
    stds.sort_by(|a, b| a.partial_cmp(b).expect("finite"));
    row.b0_median_seat_std = stds[stds.len() / 2];
    row
}

fn check_rows(rows: &[Row], label: &str) {
    for row in rows {
        // B0 在座位之间必须有真实起伏（回归守卫：等距同相阵列的对称性伪影会让它精确为 0；
        // 注意它随 N 单调变小是有物理含义的——同相分布的阵列会把房间模式激励平均掉）。
        assert!(
            row.b0_median_seat_std > 1e-3,
            "{label} N={} B0 座位间电平 std 中位数 = {} dB，B0 在座位方向退化了",
            row.n_src,
            row.b0_median_seat_std
        );
        assert!(
            row.e_b0.abs() < 1e-9,
            "{label} N={} B0 e_modal_db = {} 应为 0 dB",
            row.n_src,
            row.e_b0
        );
        assert!(
            row.e_b2.is_finite() && row.e_b2 < 0.0,
            "{label} N={} B2 e_modal_db = {} 应为负（有改善）",
            row.n_src,
            row.e_b2
        );
        assert!(
            row.e_b3.is_finite() && row.e_b3 < 0.0,
            "{label} N={} B3 e_modal_db = {} 应为负（有改善）",
            row.n_src,
            row.e_b3
        );
        assert!(
            row.headroom_ok_b3,
            "{label} N={} B3 headroom 越界（predicted_peak {} > 1.0）",
            row.n_src, row.peak_pred_b3
        );
        assert!(
            row.peak_bound_b3.is_finite() && row.peak_bound_b3 > 0.0,
            "{label} N={} B3 peak_bound 非正",
            row.n_src
        );
        assert!(
            (1e-6..=1e-1).contains(&row.lambda_b3),
            "{label} N={} B3 选中 λ={} 不在 CV 网格内",
            row.n_src,
            row.lambda_b3
        );
    }
}

fn print_main_table(rows: &[Row]) {
    println!(
        "\n{:<3} {:>9} {:>9} {:>9} {:>10} {:>10} {:>8} {:>8} {:>9} {:>10} {:>10} {:>6}",
        "N",
        "e_B0",
        "e_B2",
        "e_B3",
        "hold_B2",
        "hold_B3",
        "eff_B2",
        "eff_B3",
        "maxgain",
        "peak_pred",
        "peak_bound",
        "hr_ok"
    );
    for row in rows {
        println!(
            "{:<3} {:>9.4} {:>9.4} {:>9.4} {:>10.4} {:>10.4} {:>8.3} {:>8.3} {:>9.3} {:>10.4} {:>10.4} {:>6}",
            row.n_src,
            row.e_b0,
            row.e_b2,
            row.e_b3,
            row.hold_b2,
            row.hold_b3,
            row.effort_b2,
            row.effort_b3,
            row.max_gain_db_b3,
            row.peak_pred_b3,
            row.peak_bound_b3,
            row.headroom_ok_b3
        );
    }
}

fn print_spatial_table(rows: &[Row]) {
    println!(
        "\n{:<3} {:>10} {:>11} {:>11} {:>11} {:>11} {:>9} {:>9} {:>7}",
        "N",
        "B0seatstd",
        "B0bin_std",
        "seatstd_B3",
        "spatstd_B3",
        "p90p10_B3",
        "r_max_B3",
        "eff/base",
        "lambda"
    );
    for row in rows {
        println!(
            "{:<3} {:>10.5} {:>11.4} {:>11.4} {:>11.4} {:>11.4} {:>9.4} {:>9.4e} {:>7.1e}",
            row.n_src,
            row.seat_std_b0,
            row.b0_median_seat_std,
            row.seat_std_b3,
            row.spat_std_b3,
            row.p90p10_b3,
            row.r_max_b3,
            row.effort_vs_base_b3,
            row.lambda_b3
        );
    }
}

fn print_compact(rows: &[Row]) {
    println!(
        "\n{:<3} {:>9} {:>9} {:>11} {:>11} {:>9}",
        "N", "e_B2", "e_B3", "seatstd_B3", "spatstd_B3", "peak_pred"
    );
    for row in rows {
        println!(
            "{:<3} {:>9.4} {:>9.4} {:>11.4} {:>11.4} {:>9.4}",
            row.n_src, row.e_b2, row.e_b3, row.seat_std_b3, row.spat_std_b3, row.peak_pred_b3
        );
    }
}

/// 声源数扫描（慢：RunConfig::default() 含 3 折 CV；默认 #[ignore]，不进 CI）。
///
/// 输出：主表（B0/B2/B3 × design/holdout 的 e_modal_db、effort、predicted_peak、
/// peak_bound、headroom_ok）、空间表（seat_std / 逐带空间 std / p90-p10 / r_max /
/// 选中 λ）、细扫（定位饱和膝点）、以及 control-point 数敏感性（5 → 9 个 design 座）。
///
/// 运行：cargo test -p khaen-mimo-design --release --offline --test t96_source_scaling
///       -- --ignored --nocapture
#[test]
#[ignore = "T96 声源数扫描：分钟级；按 SCALING.md 手工运行 --ignored --nocapture"]
fn t96_source_count_scaling() {
    let dense = dense_bins();
    let sparse = log_bins();

    println!(
        "\n### 主口径 dense grid: {} bins (19.8-200 Hz, 连续 bin, 无插值)",
        dense.len()
    );
    let main_rows: Vec<Row> = SCAN_N
        .iter()
        .map(|&n| run_one(n, SCAN_DESIGN_POINTS, &dense))
        .collect();
    print_main_table(&main_rows);
    print_spatial_table(&main_rows);
    check_rows(&main_rows, "dense");

    let find = |n: usize| -> Row {
        *main_rows
            .iter()
            .find(|r| r.n_src == n)
            .expect("扫描集合里没有该 N")
    };
    let (r2, r8, r22) = (find(2), find(8), find(22));

    // 饱和判据：N=8 → N=22 的 B3 e_modal 不再显著改善（±0.5 dB 内）。
    assert!(
        (r22.e_b3 - r8.e_b3).abs() <= 0.5,
        "N=8 → 22 的 B3 e_modal_db 应已饱和（|Δ| ≤ 0.5 dB）：{} vs {}",
        r8.e_b3,
        r22.e_b3
    );
    // 声源数增加必须改善空间一致性（这是 MIMO 的真实目标，e_modal 看不见）。
    assert!(
        r22.seat_std_b3 < r2.seat_std_b3,
        "N=22 的 seat_std ({}) 应低于 N=2 ({})",
        r22.seat_std_b3,
        r2.seat_std_b3
    );
    assert!(
        r22.spat_std_b3 < r2.spat_std_b3,
        "N=22 的逐带空间 std ({}) 应低于 N=2 ({})",
        r22.spat_std_b3,
        r2.spat_std_b3
    );

    println!("\n### 敏感性对照 1/12 oct 稀疏网: {} bins", sparse.len());
    let sparse_rows: Vec<Row> = SCAN_N
        .iter()
        .map(|&n| run_one(n, SCAN_DESIGN_POINTS, &sparse))
        .collect();
    print_main_table(&sparse_rows);
    print_spatial_table(&sparse_rows);
    check_rows(&sparse_rows, "log1_12");

    println!("\n### 细扫（dense, 5 design 座，定位膝点）");
    let knee_rows: Vec<Row> = KNEE_N
        .iter()
        .map(|&n| run_one(n, SCAN_DESIGN_POINTS, &dense))
        .collect();
    print_compact(&knee_rows);
    check_rows(&knee_rows, "knee");

    println!("\n### 敏感性对照：design 座 5 -> 9（dense）");
    let pt_rows: Vec<Row> = SCAN_N.iter().map(|&n| run_one(n, 9, &dense)).collect();
    print_compact(&pt_rows);
    check_rows(&pt_rows, "n_design=9");
}
