//! T94：MIMO 设计的频率网格契约与目标实现（合成数据）。
//!
//! 设计路径（fir::design_fir_by_frequency_sampling）要求每个设计频点都精确落在
//! NFFT=65536 的 FFT bin 上；H(f) 的实测来源（T49 fr.csv）不是这种网格，因此
//! "不在网格上就报错"这条边界必须被钉住（静默吸附会悄悄设计错频带）。
//!
//! 覆盖点：
//! 1. 网格外频点 / DC 一律拒绝，不做最近 bin 吸附；
//! 2. 恒等目标 + 每 bin 都是控制点（连续网格）时必须精确等于 δ_D（含群延迟 D）；
//! 3. 带内 +6.02 dB 目标在控制频点上由真实 FIR 响应实现（不用理想 F 冒充），
//!    且 Σ|h| 有界；
//! 4. 稀疏 log 网格 + D>0 时同一恒等目标必须也是平坦 0 dB（T94-S1 回归；
//!    T95 修正 fir.rs 的 undelay/rot 成对相位后成立，原先因双重延迟而失败）。
//!
//! synthetic only：不碰设备、不读文件；与 SIMULATED 口径一致。

use khaen_mimo_design::fir::{design_fir_by_frequency_sampling, fir_response};
use khaen_mimo_design::solve::Cx;

const FS: f64 = 48_000.0;
const NFFT: usize = 65_536;
const DELAY: usize = 960;
const TAPS: usize = 2_048;

fn bin_hz(bin: usize) -> f64 {
    bin as f64 * FS / NFFT as f64
}

fn mag_db(c: Cx) -> f64 {
    20.0 * c.abs().log10()
}

/// 目标 C(f) = amp·e^{-jωD}（设计函数入参是"含公共延迟"的目标）。
fn target(freqs: &[f64], amplitude: f64, delay: usize) -> Vec<Cx> {
    freqs
        .iter()
        .map(|f| {
            Cx::new(amplitude, 0.0)
                .mul(Cx::exp_neg_j(std::f64::consts::TAU * f * delay as f64 / FS))
        })
        .collect()
}

fn freqs_of(bins: &[usize]) -> Vec<f64> {
    bins.iter().map(|bin| bin_hz(*bin)).collect()
}

fn design(bins: &[usize], amplitude: f64, delay: usize) -> Vec<f64> {
    let freqs = freqs_of(bins);
    let c = target(&freqs, amplitude, delay);
    design_fir_by_frequency_sampling(&freqs, FS, &c, TAPS, delay, NFFT).expect("design")
}

fn assert_flat_at(h: &[f64], freqs: &[f64], expected_db: f64, tolerance_db: f64) {
    for value in fir_response(h, freqs, FS) {
        let db = mag_db(value);
        assert!(
            (db - expected_db).abs() <= tolerance_db,
            "|G| = {db} dB, expected {expected_db} dB"
        );
    }
}

#[test]
fn t94_off_grid_design_frequencies_are_rejected_not_snapped() {
    // T49 式整数 Hz 网格（20/40/80/160 Hz）在 65536 点网格上不是 bin：
    // 20 Hz -> 27.3067 bin，40 Hz -> 54.6133 bin。
    let off_grid = [20.0, 40.0, 80.0, 160.0];
    let c = target(&off_grid, 1.0, DELAY);
    let error = design_fir_by_frequency_sampling(&off_grid, FS, &c, TAPS, DELAY, NFFT)
        .expect_err("off-grid frequencies must be rejected");
    assert!(
        error.contains("网格"),
        "error should name the FFT-grid requirement: {error}"
    );

    // DC bin 也不允许（带内插值从 bin 1 起）。
    let dc = [0.0];
    let c = target(&dc, 1.0, DELAY);
    let error = design_fir_by_frequency_sampling(&dc, FS, &c, TAPS, DELAY, NFFT)
        .expect_err("DC bin must be rejected");
    assert!(error.contains("非法 bin"), "{error}");
}

#[test]
fn t94_identity_target_on_contiguous_grid_is_exact_delay() {
    // 每 bin 都是控制点 -> 无需插值；整条链必须精确是 δ_D。
    let bins: Vec<usize> = (30..=341).collect();
    let freqs = freqs_of(&bins);
    let h = design(&bins, 1.0, DELAY);
    assert_eq!(h.len(), TAPS);
    assert!(
        h.iter().all(|v| v.is_finite()),
        "coefficients must be finite"
    );
    let integer_sum: f64 = h.iter().map(|v| v.abs()).sum();
    assert!(
        (integer_sum - 1.0).abs() <= 1e-6,
        "sum |h| = {integer_sum} (identity must be a single unit tap)"
    );
    assert!((h[DELAY] - 1.0).abs() <= 1e-6, "h[D] = {}", h[DELAY]);
    for (index, value) in h.iter().enumerate() {
        if index != DELAY {
            assert!(value.abs() <= 1e-6, "h[{index}] = {value}");
        }
    }
    assert_flat_at(&h, &freqs, 0.0, 1e-6);
    // 分频 FIR 漏到高频会烧高音单元：带外必须是直通。
    assert_flat_at(&h, &[1_000.0, 5_000.0, 20_000.0], 0.0, 1e-6);
}

#[test]
fn t94_band_boost_on_contiguous_grid_is_realized_with_bounded_taps() {
    let bins: Vec<usize> = (30..=341).collect();
    let freqs = freqs_of(&bins);
    let h = design(&bins, 2.0, DELAY);
    assert!(h.iter().all(|v| v.is_finite()));
    let integer_sum: f64 = h.iter().map(|v| v.abs()).sum();
    assert!(
        integer_sum < 4.0,
        "sum |h| = {integer_sum}; huge taps would fake the response"
    );

    let response = fir_response(&h, &freqs, FS);
    let levels: Vec<f64> = response.iter().map(|value| mag_db(*value)).collect();
    // 中段（远离带边）应精确到 +6.0206 dB。
    let mid = levels.len() / 2;
    assert!(
        (levels[mid] - 6.0206).abs() <= 0.2,
        "mid-band level = {} dB",
        levels[mid]
    );
    // 带边受 2048 tap 截断影响，放宽到 3 dB，但每个控制点都必须在带内（不许变成衰减）。
    for (freq, db) in freqs.iter().zip(levels.iter()) {
        assert!(
            (3.0..=9.0).contains(db),
            "control point {freq} Hz realized at {db} dB"
        );
    }
    // 带外仍是直通。
    assert_flat_at(&h, &[1_000.0, 5_000.0], 0.0, 0.1);
}

/// T94-S1 回归：稀疏 log 网格 + D>0 时恒等目标必须平坦 0 dB。
///
/// 此前 design_fir_by_frequency_sampling 在带内把目标乘了两次 e^{-j2πfD/fs} 再插值
/// （undelay/rot 两处符号与注释相反），控制点之间残留多余相位，于是"恒等目标"
/// 被实现成控制点 -1.16…-2.77 dB、Σ|h|=1.58。T95 成对修正后恒等目标精确为 δ_D。
#[test]
fn t94_identity_target_on_sparse_log_grid_must_be_flat() {
    let bins: Vec<usize> = (30..=341).step_by(10).collect();
    let freqs = freqs_of(&bins);
    let h = design(&bins, 1.0, DELAY);
    assert_flat_at(&h, &freqs, 0.0, 0.1);
    // 频带外（不插值）也必须是同一延迟的直通。
    assert_flat_at(&h, &[1_000.0, 5_000.0], 0.0, 1e-6);
    // "恒等目标 = 精确 δ_D"：时域只有一个单位 tap，其余为 0。
    let sum_abs: f64 = h.iter().map(|v| v.abs()).sum();
    assert!(
        (sum_abs - 1.0).abs() <= 1e-6,
        "sum |h| = {sum_abs} (identity must be a single unit tap)"
    );
    assert!((h[DELAY] - 1.0).abs() <= 1e-6, "h[D] = {}", h[DELAY]);
    for (index, value) in h.iter().enumerate() {
        if index != DELAY {
            assert!(value.abs() <= 1e-6, "h[{index}] = {value}");
        }
    }
}
