//! T94：预测 vs 实测闭环对账的**端到端**合成测试。
//!
//! 现有测试分别覆盖 band_levels（带域功率）与 closed_loop（LevelSet 对账），但
//! **没有**任何测试把"两段真实录音 -> band_levels -> closed_loop -> 三态判定"串起来；
//! 而这条链正是 L2「预测 vs 实测偏差」的判据实现。本文件用两段确定性的合成录音测：
//! 1. 相同录音（恒等方案）必须 PASS 且逐带 delta = 0；
//! 2. 单带 +6.02 dB（1 kHz 幅度 ×2）必须 FAIL、violations=1、且**只有**该带超容差；
//! 3. 可比较带数 < min_compared_bands 必须 INCOMPLETE（fail-closed），不得 PASS。
//!
//! synthetic only：不碰设备、不读文件。

use khaen_calibration::band_levels::{relative_band_levels, BandLevelsConfig};
use khaen_calibration::closed_loop::{
    compare, BandLevel, ClosedLoopConfig, LevelSet, PointLevels, Verdict,
};
use khaen_calibration::plan_levels::predicted_levels;
use khaen_core::plan::{Plan, ProtectionEntry, ProtectionSection};
use khaen_plan_builder::{PlanBuilder, PlanConfig};

const FS: u32 = 48_000;
const RATE: f64 = 48_000.0;
const CEIL: f64 = 1.5;

/// 与 plan_levels 测试同一套最小方案：保护段恒等（0 dB / 无 PEQ），其余段恒等。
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

fn tone(freq_hz: f64, amplitude: f64) -> Vec<f64> {
    let n = (RATE * CEIL) as usize;
    (0..n)
        .map(|i| amplitude * (2.0 * std::f64::consts::PI * freq_hz * i as f64 / RATE).sin())
        .collect()
}

fn add(a: &[f64], b: &[f64]) -> Vec<f64> {
    a.iter().zip(b.iter()).map(|(x, y)| x + y).collect()
}

/// 三音基线：100 Hz / 1 kHz / 4 kHz，每个音都落在自己的 1/3 oct 带中心。
fn baseline() -> Vec<f64> {
    add(
        &add(&tone(100.0, 0.10), &tone(1_000.0, 0.10)),
        &tone(4_000.0, 0.05),
    )
}

fn config() -> ClosedLoopConfig {
    ClosedLoopConfig::default()
}

fn observed_levels(samples: &[f64], centers: &[f64]) -> LevelSet {
    // 参考 = 基线录音本身：实测相对电平 = 施加方案后 / 基线（与 plan_levels 的 0 dB 口径一致）。
    let bands = relative_band_levels(
        samples,
        &baseline(),
        RATE,
        centers,
        &BandLevelsConfig::default(),
    )
    .expect("band levels");
    LevelSet {
        sample_rate_hz: RATE,
        points: vec![PointLevels {
            name: "L00".to_string(),
            bands,
        }],
    }
}

fn find(levels: &[BandLevel], center_hz: f64) -> &BandLevel {
    levels
        .iter()
        .find(|band| (band.center_hz - center_hz).abs() < 1e-9)
        .expect("band center present")
}

#[test]
fn t94_identity_plan_passes_with_zero_delta() {
    let centers = [100.0, 1_000.0, 4_000.0];
    let predicted = predicted_levels(&identity_plan(), &centers).expect("predicted levels");
    let observed = observed_levels(&baseline(), &centers);
    let report = compare(&predicted, &observed, &config()).expect("compare");

    assert_eq!(report.verdict, Verdict::Pass, "{report:?}");
    assert_eq!(report.compared_bands, 3);
    assert_eq!(report.missing_bands, 0);
    assert_eq!(report.violations, 0);
    let max_delta = report.max_abs_delta_db.expect("max delta");
    // 同一段样本逐点相同 -> 带功率比逐位为 1 -> delta 精确为 0。
    assert!(max_delta <= 1e-9, "max |delta| = {max_delta}");
}

#[test]
fn t94_single_band_boost_fails_and_only_that_band_is_flagged() {
    // 1 kHz 幅度 0.10 -> 0.20（再叠一条 0.10）：该带功率 ×4 = +6.0206 dB，其余带不变。
    let centers = [100.0, 1_000.0, 4_000.0];
    let mut applied = baseline();
    let doubled = tone(1_000.0, 0.10);
    for (slot, extra) in applied.iter_mut().zip(doubled.iter()) {
        *slot += *extra;
    }
    let predicted = predicted_levels(&identity_plan(), &centers).expect("predicted levels");
    let observed = observed_levels(&applied, &centers);
    let report = compare(&predicted, &observed, &config()).expect("compare");

    assert_eq!(report.verdict, Verdict::Fail, "{report:?}");
    assert_eq!(report.compared_bands, 3);
    assert_eq!(report.violations, 1, "{report:?}");

    let point = &report.points[0];
    let boosted = point
        .bands
        .iter()
        .find(|band| (band.center_hz - 1_000.0).abs() < 1e-9)
        .expect("1 kHz band");
    let delta = boosted.delta_db.expect("delta");
    assert!((delta - 6.0206).abs() <= 0.02, "delta = {delta} dB");
    assert_eq!(boosted.within_tolerance, Some(false));

    for center in [100.0, 4_000.0] {
        let band = point
            .bands
            .iter()
            .find(|band| (band.center_hz - center).abs() < 1e-9)
            .expect("band");
        let delta = band.delta_db.expect("delta");
        assert!(delta.abs() <= 0.01, "{center} Hz delta = {delta} dB");
        assert_eq!(band.within_tolerance, Some(true), "{center} Hz");
    }
}

#[test]
fn t94_too_few_comparable_bands_is_incomplete_not_pass() {
    let centers = [1_000.0];
    let predicted = predicted_levels(&identity_plan(), &centers).expect("predicted levels");
    let observed = observed_levels(&baseline(), &centers);
    let report = compare(&predicted, &observed, &config()).expect("compare");
    assert_eq!(report.verdict, Verdict::Incomplete, "{report:?}");
    assert_eq!(report.compared_bands, 1);
}

#[test]
fn t94_missing_band_comparison_is_never_a_pass() {
    // 只有 20 Hz 没有音：两段录音的 20 Hz 带功率都为 0 -> 该带记 None（不是 0 dB）。
    let centers = [20.0, 1_000.0, 4_000.0];
    let predicted = predicted_levels(&identity_plan(), &centers).expect("predicted levels");
    let observed = observed_levels(&baseline(), &centers);
    let band = find(&observed.points[0].bands, 20.0);
    assert!(band.level_db.is_none(), "20 Hz should be unmeasurable");
    let report = compare(&predicted, &observed, &config()).expect("compare");
    let comparison = report.points[0]
        .bands
        .iter()
        .find(|band| (band.center_hz - 20.0).abs() < 1e-9)
        .expect("20 Hz comparison");
    assert_eq!(comparison.within_tolerance, None);
    assert_eq!(comparison.delta_db, None);
    assert_eq!(report.missing_bands, 1);
}
