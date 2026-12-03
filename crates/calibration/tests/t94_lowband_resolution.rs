//! T94：低频 1/3 oct 带在**默认窗长**下不可测 —— L4「20–200 Hz 峰谷差」的隐形陷阱。
//!
//! 现象（本文件用合成数据固定成回归）：
//! - band_levels::DEFAULT_WINDOW_LEN = 4096，48 kHz 下 bin 间隔 11.72 Hz；
//! - 20 Hz 的 1/3 oct 带只有 [17.82, 22.45) Hz，**不含任何 FFT bin** -> 带功率恒为 0
//!   -> 该带 level_db = None（"缺数据"）；
//! - 于是 20–200 Hz 的峰谷差在默认窗长下会**少算掉 20 Hz 这个峰**，而闭环对账可以照样
//!   判 PASS（missing 带只计数、不阻断 PASS）。
//!
//! 本文件不改任何算法，只把「默认窗长 <= 4096 时 20 Hz 不可测」和「窗长 32768 时可测」
//! 两个事实用合成信号钉住，并给出同一份数据在两种窗长下的闭环三态差异。
//!
//! synthetic only：不碰设备、不读文件。

use khaen_calibration::band_levels::{band_powers, relative_band_levels, BandLevelsConfig};
use khaen_calibration::closed_loop::{compare, ClosedLoopConfig, LevelSet, PointLevels, Verdict};
use khaen_calibration::plan_levels::predicted_levels;
use khaen_core::plan::{Plan, ProtectionEntry, ProtectionSection};
use khaen_plan_builder::{PlanBuilder, PlanConfig};

const RATE: f64 = 48_000.0;
const FS: u32 = 48_000;
const SECONDS: f64 = 1.0;

/// 20 Hz 峰 + 100/160/200 Hz 平坦底：理论峰谷差 = 20log10(0.1/0.01) = 20 dB。
const PEAK_HZ: f64 = 20.0;
const FLAT_AMPLITUDE: f64 = 0.01;
const PEAK_AMPLITUDE: f64 = 0.1;

fn tone(freq_hz: f64, amplitude: f64, samples: usize) -> Vec<f64> {
    (0..samples)
        .map(|i| amplitude * (2.0 * std::f64::consts::PI * freq_hz * i as f64 / RATE).sin())
        .collect()
}

/// 峰在 20 Hz、底在 100/160/200 Hz 的确定性多音信号。
fn multitone() -> Vec<f64> {
    let samples = (RATE * SECONDS) as usize;
    let mut out = vec![0.0f64; samples];
    for (freq_hz, amplitude) in [
        (PEAK_HZ, PEAK_AMPLITUDE),
        (100.0, FLAT_AMPLITUDE),
        (160.0, FLAT_AMPLITUDE),
        (200.0, FLAT_AMPLITUDE),
    ] {
        for (slot, value) in out.iter_mut().zip(tone(freq_hz, amplitude, samples).iter()) {
            *slot += *value;
        }
    }
    out
}

fn identity_plan() -> Plan {
    PlanBuilder::new(PlanConfig::new(128, FS, 1))
        .set_content_identity(1)
        .set_crossover_identity(1)
        .set_matrix_identity(1)
        .set_protection(ProtectionSection {
            lanes: 1,
            entries: vec![ProtectionEntry {
                lane: 0,
                delay: 0,
                polarity: 1,
                gain_db: 0.0,
                peq: Vec::new(),
            }],
        })
        .set_routing_identity(1)
        .build()
        .expect("identity plan")
}

fn level(levels: &[khaen_calibration::closed_loop::BandLevel], center_hz: f64) -> Option<f64> {
    levels
        .iter()
        .find(|band| (band.center_hz - center_hz).abs() < 1e-9)
        .expect("band center")
        .level_db
}

/// 20–200 Hz 峰谷差（dB）；任一必需带缺数据返回 None（不许当 0 dB 用）。
fn peak_to_valley(levels: &[khaen_calibration::closed_loop::BandLevel]) -> Option<f64> {
    let mut min = f64::INFINITY;
    let mut max = f64::NEG_INFINITY;
    for band in levels {
        let value = band.level_db?;
        min = min.min(value);
        max = max.max(value);
    }
    if min.is_finite() && max.is_finite() {
        Some(max - min)
    } else {
        None
    }
}

#[test]
fn t94_20hz_band_has_no_fft_bin_at_default_window() {
    let signal = multitone();
    let centers = [PEAK_HZ, 100.0, 160.0, 200.0];
    let default = BandLevelsConfig::default();
    assert_eq!(default.window_len, 4096);
    let powers = band_powers(&signal, RATE, &centers, &default).expect("powers");
    // 20 Hz 带 [17.82, 22.45) 内没有任何 bin -> 功率恒为 0.0（不是"很小"）。
    assert_eq!(powers[0], 0.0, "20 Hz band must be bin-free at 4096");
    for power in &powers[1..] {
        assert!(*power > 0.0, "other bands must have energy: {powers:?}");
    }
    let levels = relative_band_levels(&signal, &signal, RATE, &centers, &default).expect("levels");
    assert!(level(&levels, PEAK_HZ).is_none(), "20 Hz must be missing");
    assert!(
        peak_to_valley(&levels).is_none(),
        "peak-to-valley needs all bands"
    );
}

#[test]
fn t94_32768_window_makes_20hz_measurable_and_preserves_peak_to_valley() {
    let signal = multitone();
    let centers = [PEAK_HZ, 100.0, 160.0, 200.0];
    let config = BandLevelsConfig { window_len: 32_768 };
    let powers = band_powers(&signal, RATE, &centers, &config).expect("powers");
    assert!(powers[0] > 0.0, "20 Hz band must be measurable at 32768");
    let levels = relative_band_levels(&signal, &signal, RATE, &centers, &config).expect("levels");
    for center in centers {
        assert!(level(&levels, center).is_some(), "{center} Hz missing");
    }
    // 相对自身所有带都是 0 dB（口径自检），峰谷差要在带功率上做：
    let peak_ratio_db = 10.0 * (powers[0] / powers[1]).log10();
    assert!(
        (peak_ratio_db - 20.0).abs() < 1.0,
        "20 Hz vs 100 Hz power ratio = {peak_ratio_db} dB"
    );
}

#[test]
fn t94_default_window_loses_the_20hz_peak_in_peak_to_valley() {
    // 用"施加方案后 / 基线"的同一口径：基线把 20 Hz 峰削掉 20 dB，于是相对电平
    // 在 20 Hz 应读 -20 dB、其余带 0 dB -> 理论峰谷差 20 dB。
    let samples = (RATE * SECONDS) as usize;
    let with_peak = multitone();
    let mut baseline = vec![0.0f64; samples];
    for (freq_hz, amplitude) in [
        (PEAK_HZ, PEAK_AMPLITUDE * 0.1),
        (100.0, FLAT_AMPLITUDE),
        (160.0, FLAT_AMPLITUDE),
        (200.0, FLAT_AMPLITUDE),
    ] {
        for (slot, value) in baseline
            .iter_mut()
            .zip(tone(freq_hz, amplitude, samples).iter())
        {
            *slot += *value;
        }
    }
    let centers = [PEAK_HZ, 100.0, 160.0, 200.0];

    let default = BandLevelsConfig::default();
    let levels_default =
        relative_band_levels(&with_peak, &baseline, RATE, &centers, &default).expect("levels");
    assert!(level(&levels_default, PEAK_HZ).is_none());
    let ptv_default: Vec<f64> = levels_default
        .iter()
        .filter_map(|band| band.level_db)
        .collect();
    let naive = ptv_default
        .iter()
        .cloned()
        .fold(f64::NEG_INFINITY, f64::max)
        - ptv_default.iter().cloned().fold(f64::INFINITY, f64::min);
    assert!(
        naive.abs() < 1.0,
        "default window silently understates peak-to-valley: {naive} dB"
    );

    let config = BandLevelsConfig { window_len: 32_768 };
    let levels_hi =
        relative_band_levels(&with_peak, &baseline, RATE, &centers, &config).expect("levels");
    let floor_db = level(&levels_hi, 100.0).expect("100 Hz");
    let peak_db = level(&levels_hi, PEAK_HZ).expect("20 Hz");
    // 基线把 20 Hz 峰压到 1/10（-20 dB），所以相对基线该带读 +20 dB。
    assert!(
        ((peak_db - floor_db) - 20.0).abs() < 1.0,
        "20 Hz level = {peak_db} dB, floor = {floor_db} dB"
    );
}

#[test]
fn t94_closed_loop_passes_when_the_20hz_band_is_unmeasurable() {
    // 同一份"20 Hz 被 +6 dB"的差异：默认窗长量不到 20 Hz，闭环仍可能 PASS。
    let samples = (RATE * SECONDS) as usize;
    let reference = multitone();
    let mut applied = reference.clone();
    for (slot, value) in applied
        .iter_mut()
        .zip(tone(PEAK_HZ, PEAK_AMPLITUDE, samples).iter())
    {
        *slot += *value; // 20 Hz 幅度 0.1 -> 0.2（+6.02 dB）
    }
    let centers = [PEAK_HZ, 100.0, 160.0, 200.0];
    let predicted = predicted_levels(&identity_plan(), &centers).expect("predicted");

    let observed_default = LevelSet {
        sample_rate_hz: RATE,
        points: vec![PointLevels {
            name: "L00".to_string(),
            bands: relative_band_levels(
                &applied,
                &reference,
                RATE,
                &centers,
                &BandLevelsConfig::default(),
            )
            .expect("levels"),
        }],
    };
    let report_default =
        compare(&predicted, &observed_default, &ClosedLoopConfig::default()).expect("compare");
    assert_eq!(report_default.missing_bands, 1, "{report_default:?}");
    assert_eq!(
        report_default.verdict,
        Verdict::Pass,
        "unmeasured 20 Hz band must not silently block the verdict either way: {report_default:?}"
    );

    let observed_hi = LevelSet {
        sample_rate_hz: RATE,
        points: vec![PointLevels {
            name: "L00".to_string(),
            bands: relative_band_levels(
                &applied,
                &reference,
                RATE,
                &centers,
                &BandLevelsConfig { window_len: 32_768 },
            )
            .expect("levels"),
        }],
    };
    let report_hi =
        compare(&predicted, &observed_hi, &ClosedLoopConfig::default()).expect("compare");
    assert_eq!(report_hi.missing_bands, 0, "{report_hi:?}");
    assert_eq!(report_hi.verdict, Verdict::Fail, "{report_hi:?}");
    assert_eq!(report_hi.violations, 1);
}
