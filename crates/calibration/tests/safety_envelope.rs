//! 安全包络：两档、类型区分、MIMO 只读接口。
//!
//! 大部分用例用**手工构造的失真分析**（`SweepThdAnalysis` 的字段是公开的），
//! 这样能精确控制「哪一档、哪个频点、什么 THD」，把包络逻辑单独钉住；
//! 最后一条用例才走「模拟喇叭 -> 真分析 -> 包络」的整链。

use khaen_calibration::envelope::{
    compute_envelope, mimo_constraints, ConstraintSource, DriveStep, EnvelopeConfig, EnvelopeInput,
    LimitOrigin, LimitTier, MimoEnvelopeSource, NotRunReason as EnvelopeNotRunReason,
    SafetyEnvelope,
};
use khaen_calibration::sweep_thd::{
    SweepShape, SweepThdAnalysis, ThdNotRunReason, ThdPoint, ThdStatus,
};

const SR: f64 = 48_000.0;
const CENTERS: [f64; 5] = [400.0, 500.0, 630.0, 1000.0, 1250.0];

fn shape_at(peak_linear: f64) -> SweepShape {
    SweepShape {
        start_hz: 20.0,
        end_hz: 20_000.0,
        seconds: 2.0,
        frames: (2.0 * SR) as usize,
        fade_frames: 480,
        peak_linear,
        sample_rate_hz: SR,
    }
}

fn percent_to_point(hz: f64, percent: f64, response_db: f64) -> ThdPoint {
    ThdPoint {
        hz,
        status: ThdStatus::Measured,
        fundamental_dbfs: 0.0,
        fundamental_snr_db: 60.0,
        response_db,
        harmonics: Vec::new(),
        thd_ratio: Some(percent / 100.0),
    }
}

fn no_data_point(hz: f64, status: ThdStatus, response_db: f64) -> ThdPoint {
    ThdPoint {
        hz,
        status,
        fundamental_dbfs: -60.0,
        fundamental_snr_db: 5.0,
        response_db,
        harmonics: Vec::new(),
        thd_ratio: None,
    }
}

fn analysis_with(peak_linear: f64, points: Vec<ThdPoint>) -> SweepThdAnalysis {
    SweepThdAnalysis {
        shape: shape_at(peak_linear),
        harmonic_order: 3,
        nfft: 1 << 18,
        peak_sample: 48,
        windows: Vec::new(),
        points,
        noise_floor_dbfs: -80.0,
        recording_sha256: "0".repeat(64),
    }
}

/// 三次非线性解析 THD（%）：(a3*A^2/4)/(1+0.75*a3*A^2)。
fn cubic_thd_percent(a3: f64, peak: f64) -> f64 {
    let a2 = peak * peak;
    (a3 * a2 / 4.0) / (1.0 + 0.75 * a3 * a2) * 100.0
}

/// 一档「三次非线性模拟喇叭」的分析：所有频点同一个 THD（memoryless）。
fn cubic_step(peak: f64, a3: f64, centers: &[f64]) -> DriveStep {
    let percent = cubic_thd_percent(a3, peak);
    let points = centers
        .iter()
        .map(|hz| percent_to_point(*hz, percent, 0.0))
        .collect();
    DriveStep::new(20.0 * peak.log10(), analysis_with(peak, points)).expect("drive step")
}

fn input(speaker: &str, steps: Vec<DriveStep>) -> EnvelopeInput {
    EnvelopeInput {
        speaker: speaker.to_string(),
        slot: 0,
        playback_channel: 0,
        steps,
    }
}

fn envelope(speaker: &str, steps: Vec<DriveStep>, config: EnvelopeConfig) -> SafetyEnvelope {
    compute_envelope(&input(speaker, steps), &config).expect("envelope")
}

#[test]
fn linear_limit_matches_analytic_cubic_crossing() {
    // 解析越线点：3% 出现在 A=0.663 -> -3.57 dBFS。
    let a3 = 0.3;
    let steps = [0.25f64, 0.5, 0.9]
        .iter()
        .map(|peak| cubic_step(*peak, a3, &[1000.0]))
        .collect();
    let envelope = envelope(
        "FL",
        steps,
        EnvelopeConfig {
            centers_hz: vec![1000.0],
            ..EnvelopeConfig::default()
        },
    );
    let point = envelope.point(LimitTier::Linear, 1000.0).expect("point");
    let limit = point.origin.measured().expect("measured limit");
    assert!(
        (limit.drive_dbfs() - (-3.57)).abs() < 1.0,
        "linear limit {} dBFS vs analytic -3.57",
        limit.drive_dbfs()
    );
    let (below_drive, below_thd) = limit.below();
    let (above_drive, above_thd) = limit.above();
    assert!(
        below_thd <= 3.0 && above_thd > 3.0,
        "bracket {below_thd} .. {above_thd}"
    );
    assert!(below_drive <= limit.drive_dbfs() && limit.drive_dbfs() <= above_drive);
}

#[test]
fn redline_is_above_linear_and_uses_ten_percent() {
    let a3 = 0.3;
    let steps = [0.25f64, 0.5, 0.9, 1.4]
        .iter()
        .map(|peak| cubic_step(*peak, a3, &[1000.0]))
        .collect();
    let envelope = envelope(
        "FL",
        steps,
        EnvelopeConfig {
            centers_hz: vec![1000.0],
            ..EnvelopeConfig::default()
        },
    );
    let linear = envelope
        .point(LimitTier::Linear, 1000.0)
        .and_then(|p| p.origin.measured().cloned())
        .expect("linear measured");
    let redline = envelope
        .point(LimitTier::Redline, 1000.0)
        .and_then(|p| p.origin.measured().cloned())
        .expect("redline measured");
    assert!(
        redline.drive_dbfs() > linear.drive_dbfs(),
        "redline {} must be above linear {}",
        redline.drive_dbfs(),
        linear.drive_dbfs()
    );
    // 解析 10% 越线点 A=1.38 -> +2.8 dBFS。
    assert!(
        (redline.drive_dbfs() - 2.8).abs() < 1.0,
        "redline limit {} dBFS vs analytic 2.8",
        redline.drive_dbfs()
    );
    assert_eq!(redline.tier(), LimitTier::Redline);
    assert!(redline.above().1 > 10.0 && redline.below().1 <= 10.0);
}

#[test]
fn all_levels_below_threshold_report_a_lower_bound_not_a_limit() {
    let steps = [0.01f64, 0.02]
        .iter()
        .map(|peak| cubic_step(*peak, 0.3, &[1000.0]))
        .collect();
    let envelope = envelope(
        "FL",
        steps,
        EnvelopeConfig {
            centers_hz: vec![1000.0],
            ..EnvelopeConfig::default()
        },
    );
    let point = envelope.point(LimitTier::Linear, 1000.0).expect("point");
    match &point.origin {
        LimitOrigin::MeasuredLowerBound { at_least_dbfs, .. } => {
            assert!((at_least_dbfs - 20.0 * 0.02f64.log10()).abs() < 0.01);
        }
        other => panic!("expected MeasuredLowerBound, got {other:?}"),
    }
    // 「至少」不是上限：给求解器的上界必须是 None。
    assert!(point.drive_dbfs().is_none());
    assert!(point.origin.conservative_drive_dbfs().is_some());
}

#[test]
fn distortion_at_the_lowest_tested_level_is_not_run() {
    let steps = [0.9f64, 1.4]
        .iter()
        .map(|peak| cubic_step(*peak, 0.3, &[1000.0]))
        .collect();
    let envelope = envelope(
        "FL",
        steps,
        EnvelopeConfig {
            centers_hz: vec![1000.0],
            ..EnvelopeConfig::default()
        },
    );
    let point = envelope.point(LimitTier::Linear, 1000.0).expect("point");
    match &point.origin {
        LimitOrigin::NotRun(EnvelopeNotRunReason::DistortsBelowTestedFloor {
            lowest_tested_dbfs,
            thd_percent,
        }) => {
            // 最低档 = 0.9 峰值 -> -0.92 dBFS；该档 THD 已经越过 3%。
            assert!((*lowest_tested_dbfs - 20.0 * 0.9f64.log10()).abs() < 1e-9);
            assert!(*thd_percent > 3.0);
        }
        other => panic!("expected DistortsBelowTestedFloor, got {other:?}"),
    }
    assert!(point.drive_dbfs().is_none());
}

#[test]
fn single_drive_step_only_yields_single_level_reason() {
    let steps = vec![cubic_step(0.5, 0.3, &[1000.0])];
    let envelope = envelope(
        "FL",
        steps,
        EnvelopeConfig {
            centers_hz: vec![1000.0],
            extrapolation_octaves: 0.0,
            allow_bandwidth_proxy: false,
            ..EnvelopeConfig::default()
        },
    );
    let point = envelope.point(LimitTier::Linear, 1000.0).expect("point");
    assert!(matches!(
        point.origin,
        LimitOrigin::NotRun(EnvelopeNotRunReason::SingleLevelOnly { .. })
    ));
    assert!(envelope
        .notes
        .contains(&khaen_calibration::envelope::EnvelopeNote::SingleDriveStep));
}

#[test]
fn proxy_never_becomes_a_hard_cap() {
    // 一个测不出失真、但频响滚降 12 dB 的频点。
    let mut points = vec![percent_to_point(1000.0, 2.0, 0.0)];
    points.push(no_data_point(500.0, ThdStatus::BelowNoiseFloor, -12.0));
    points.push(percent_to_point(400.0, 1.9, 0.0));
    let step = DriveStep::new(-6.0, analysis_with(0.5, points)).expect("step");
    let envelope = envelope(
        "FL",
        vec![step],
        EnvelopeConfig {
            centers_hz: vec![400.0, 500.0, 1000.0],
            extrapolation_octaves: 0.0,
            allow_bandwidth_proxy: true,
            ..EnvelopeConfig::default()
        },
    );
    let point = envelope.point(LimitTier::Linear, 500.0).expect("point");
    let proxy = point.origin.proxy().expect("proxy");
    assert_eq!(point.origin.code(), "proxy");
    // 代理值存在，但**不在**给求解器的上界字段里。
    assert!((proxy.drive_dbfs() - 0.0).abs() < 1e-9);
    assert_eq!(
        proxy.boost_db(),
        6.0,
        "boost is capped at MAX_PROXY_BOOST_DB"
    );
    assert!(point.drive_dbfs().is_none());

    let constraints = mimo_constraints(&envelope);
    let band = constraints.band(500.0).expect("band");
    assert!(band.max_drive_dbfs.is_none(), "proxy must not become a cap");
    assert!(matches!(band.source, ConstraintSource::Proxy(_)));
    assert!(!band.source.is_hard_cap());
}

#[test]
fn measured_points_become_hard_caps_in_the_mimo_view() {
    let steps = [0.25f64, 0.5, 0.9]
        .iter()
        .map(|peak| cubic_step(*peak, 0.3, &[1000.0]))
        .collect();
    let envelope = envelope(
        "FL",
        steps,
        EnvelopeConfig {
            centers_hz: vec![1000.0],
            ..EnvelopeConfig::default()
        },
    );
    let constraints = mimo_constraints(&envelope);
    let band = constraints.band(1000.0).expect("band");
    let cap = band.max_drive_dbfs.expect("measured cap");
    assert!(matches!(band.source, ConstraintSource::Measured));
    assert!(band.source.is_hard_cap());
    // 红线同样有值，而且比线性区高。
    let redline = band.redline_dbfs.expect("redline cap");
    assert!(redline >= cap);
    assert_eq!(constraints.hard_cap_count(), 1);
    assert_eq!(constraints.envelope_constraints().speaker, "FL");
}

#[test]
fn out_of_range_points_are_neither_extrapolated_nor_proxied() {
    let memoryless = |hz: f64, percent: f64| percent_to_point(hz, percent, 0.0);
    let points = vec![
        memoryless(400.0, 2.0),
        no_data_point(
            500.0,
            ThdStatus::NotRun(ThdNotRunReason::OutOfSweepRange),
            -20.0,
        ),
        memoryless(630.0, 2.0),
    ];
    let step = DriveStep::new(-6.0, analysis_with(0.5, points)).expect("step");
    let envelope = envelope(
        "FL",
        vec![step],
        EnvelopeConfig {
            centers_hz: vec![400.0, 500.0, 630.0],
            extrapolation_octaves: 1.0 / 3.0,
            allow_bandwidth_proxy: true,
            ..EnvelopeConfig::default()
        },
    );
    let point = envelope.point(LimitTier::Linear, 500.0).expect("point");
    assert!(matches!(
        point.origin,
        LimitOrigin::NotRun(EnvelopeNotRunReason::OutOfSweepRange)
    ));
    let constraints = mimo_constraints(&envelope);
    let band = constraints.band(500.0).expect("band");
    assert!(band.max_drive_dbfs.is_none());
    assert!(matches!(band.source, ConstraintSource::Unmeasured(_)));
}

#[test]
fn extrapolation_holds_the_nearest_measured_point_and_is_marked() {
    let mut points = vec![
        percent_to_point(400.0, 2.0, 0.0),
        no_data_point(500.0, ThdStatus::BelowNoiseFloor, 0.0),
        percent_to_point(630.0, 2.0, 0.0),
    ];
    // 让 400 Hz 有确定的实测上限，便于断言「保持」而不是「编一个斜率」。
    let steps = vec![
        DriveStep::new(-12.0, analysis_with(0.25, points.clone())).expect("step low"),
        {
            points[0] = percent_to_point(400.0, 6.0, 0.0);
            DriveStep::new(-6.0, analysis_with(0.5, points)).expect("step high")
        },
    ];
    let envelope = envelope(
        "FL",
        steps,
        EnvelopeConfig {
            centers_hz: vec![400.0, 500.0, 630.0],
            extrapolation_octaves: 1.0 / 3.0,
            allow_bandwidth_proxy: false,
            ..EnvelopeConfig::default()
        },
    );
    let measured = envelope
        .point(LimitTier::Linear, 400.0)
        .and_then(|p| p.origin.measured().cloned())
        .expect("400 Hz measured");
    let point = envelope.point(LimitTier::Linear, 500.0).expect("point");
    match &point.origin {
        LimitOrigin::Extrapolated(extrapolated) => {
            assert_eq!(extrapolated.from_hz(), 400.0);
            assert!((extrapolated.drive_dbfs() - measured.drive_dbfs()).abs() < 1e-9);
        }
        other => panic!("expected Extrapolated, got {other:?}"),
    }
    assert_eq!(point.origin.code(), "extrapolated");
    assert!(
        point.drive_dbfs().is_none(),
        "extrapolation is not a hard cap"
    );
}

#[test]
fn mimo_view_lists_every_band_without_a_measured_cap() {
    let points = vec![
        percent_to_point(400.0, 2.0, 0.0),
        no_data_point(500.0, ThdStatus::BelowNoiseFloor, -12.0),
    ];
    let steps = vec![
        DriveStep::new(-12.0, analysis_with(0.25, points.clone())).expect("low"),
        {
            let mut copy = points.clone();
            copy[0] = percent_to_point(400.0, 6.0, 0.0);
            DriveStep::new(-6.0, analysis_with(0.5, copy)).expect("high")
        },
    ];
    let envelope = envelope(
        "FL",
        steps,
        EnvelopeConfig {
            centers_hz: vec![400.0, 500.0],
            extrapolation_octaves: 0.0,
            allow_bandwidth_proxy: true,
            ..EnvelopeConfig::default()
        },
    );
    let constraints = mimo_constraints(&envelope);
    assert_eq!(constraints.bands.len(), 2);
    assert_eq!(constraints.hard_cap_count(), 1);
    assert!(
        constraints.notes.iter().any(|note| note.contains("500")),
        "notes must name the unmeasured band: {:?}",
        constraints.notes
    );
}

#[test]
fn coverage_counts_every_origin() {
    let points = vec![
        percent_to_point(400.0, 2.0, 0.0),
        no_data_point(500.0, ThdStatus::BelowNoiseFloor, -12.0),
        no_data_point(
            630.0,
            ThdStatus::NotRun(ThdNotRunReason::OutOfSweepRange),
            -20.0,
        ),
    ];
    let steps = vec![
        DriveStep::new(-12.0, analysis_with(0.25, points.clone())).expect("low"),
        {
            let mut copy = points;
            copy[0] = percent_to_point(400.0, 6.0, 0.0);
            DriveStep::new(-6.0, analysis_with(0.5, copy)).expect("high")
        },
    ];
    let envelope = envelope(
        "FL",
        steps,
        EnvelopeConfig {
            centers_hz: vec![400.0, 500.0, 630.0],
            extrapolation_octaves: 0.0,
            allow_bandwidth_proxy: true,
            ..EnvelopeConfig::default()
        },
    );
    let coverage = envelope.coverage(LimitTier::Linear);
    assert_eq!(coverage.total, 3);
    assert_eq!(coverage.measured, 1);
    assert_eq!(coverage.proxy, 1);
    assert_eq!(coverage.not_run, 1);
    assert_eq!(coverage.measured_total(), 1);
}

#[test]
fn envelope_is_recomputed_from_measurements_not_constants() {
    // 同一组频点、两组不同失真：上限必须跟着测量走。
    let mild = [0.25f64, 0.5, 0.9]
        .iter()
        .map(|peak| cubic_step(*peak, 0.3, &[1000.0]))
        .collect();
    let harsh = [0.25f64, 0.5, 0.9]
        .iter()
        .map(|peak| cubic_step(*peak, 0.6, &[1000.0]))
        .collect();
    let config = || EnvelopeConfig {
        centers_hz: vec![1000.0],
        ..EnvelopeConfig::default()
    };
    let mild_limit = envelope("FL", mild, config())
        .point(LimitTier::Linear, 1000.0)
        .and_then(|p| p.origin.conservative_drive_dbfs())
        .expect("mild");
    let harsh_limit = envelope("FL", harsh, config())
        .point(LimitTier::Linear, 1000.0)
        .and_then(|p| p.origin.conservative_drive_dbfs())
        .expect("harsh");
    assert!(
        harsh_limit < mild_limit - 3.0,
        "harsher speaker must get a lower cap ({harsh_limit} vs {mild_limit})"
    );
}

#[test]
fn drive_step_rejects_level_that_disagrees_with_the_stimulus() {
    let analysis = analysis_with(0.5, vec![percent_to_point(1000.0, 2.0, 0.0)]);
    let err = DriveStep::new(-3.0, analysis).unwrap_err();
    assert_eq!(err.code(), khaen_calibration::envelope::BAD_INPUT);
}

#[test]
fn end_to_end_soft_clip_speaker_yields_both_tiers() {
    // 真实管线：扫频 -> tanh 软削波 -> 反卷积失真分析 -> 包络。
    use khaen_calibration::sweep_thd::{analyze, SweepThdConfig};
    let config = SweepThdConfig {
        harmonic_order: 3,
        window_fraction: 0.5,
        centers_hz: CENTERS.to_vec(),
        min_fundamental_snr_db: 20.0,
        deconv_reg: 1e-5,
        tail_s: 0.3,
    };
    let mut steps = Vec::new();
    for peak in [0.2f64, 0.4, 0.7] {
        let shape = SweepShape {
            start_hz: 20.0,
            end_hz: 20_000.0,
            seconds: 1.0,
            frames: (1.0 * SR) as usize,
            fade_frames: 480,
            peak_linear: peak,
            sample_rate_hz: SR,
        };
        let stimulus = shape.render().expect("stimulus");
        let mut recording = vec![0.0f64; 48];
        // 固定拐点的软削波：电平越高削得越狠（§tanh(x/knee)§ 只跟 x/knee 有关，
        // 所以拐点必须固定，否则三档的相对失真完全一样、包络就给不出斜率）。
        recording.extend(stimulus.iter().map(|value| 0.6 * (value / 0.6).tanh()));
        recording.extend(vec![0.0f64; (0.3 * SR) as usize]);
        let analysis = analyze(&recording, &shape, &config).expect("analysis");
        steps.push(DriveStep::new(20.0 * peak.log10(), analysis).expect("step"));
    }
    let envelope = envelope(
        "FL",
        steps,
        EnvelopeConfig {
            centers_hz: CENTERS.to_vec(),
            ..EnvelopeConfig::default()
        },
    );
    let coverage = envelope.coverage(LimitTier::Linear);
    assert!(
        coverage.measured_total() > 0,
        "soft clip must produce at least one bracketed cap"
    );
    let constraints = mimo_constraints(&envelope);
    assert!(constraints.hard_cap_count() > 0);
    // 红线不得低于线性区（同一个频点、同一组测量）。
    for band in &constraints.bands {
        if let (Some(linear), Some(redline)) = (band.max_drive_dbfs, band.redline_dbfs) {
            assert!(redline >= linear, "{} Hz: redline below linear", band.hz);
        }
    }
    // 三档都测得出、都被插值到：这一例不该出现代理或 NOT_RUN（出现了就说明
    // 判定规则把实测点降级了）。
    assert_eq!(coverage.proxy, 0);
    assert_eq!(coverage.not_run, 0);
    assert_eq!(coverage.extrapolated, 0);
}
