//! plan-levels：从方案 ABI v3 推预测带域电平，并喂闭环对账。

use khaen_calibration::closed_loop::{
    compare, levels_bytes, levels_sha256, BandLevel, ClosedLoopConfig, LevelSet, PointLevels,
    Verdict,
};
use khaen_calibration::plan_levels::{
    predict_levels, predict_levels_with, predicted_levels, ExcitationAssumption, FoldSumming,
    NotPredictableReason, PredictedLevels, PredictionNote, BAD_INPUT, CONFIG, DEFAULT_CENTERS_HZ,
    PLAN,
};
use khaen_core::plan::{
    ContentSection, CrossoverFilter, CrossoverSection, Fold, MatrixSection, PeqSection, Plan,
    ProtectionEntry, ProtectionSection, RoutingSection,
};
use khaen_designer::modal_peq::{BandType, Biquad};
use khaen_plan_builder::{PlanBuilder, PlanConfig};

const RATE: u32 = 48_000;
const FS: f64 = 48_000.0;

fn identity_peq() -> PeqSection {
    PeqSection {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    }
}

fn peq_from(biquad: Biquad) -> PeqSection {
    assert!((biquad.a[0] - 1.0).abs() <= 1e-15);
    PeqSection {
        b0: biquad.b[0] as f32,
        b1: biquad.b[1] as f32,
        b2: biquad.b[2] as f32,
        a1: biquad.a[1] as f32,
        a2: biquad.a[2] as f32,
    }
}

fn constant_gain_peq(gain_db: f64) -> PeqSection {
    PeqSection {
        b0: 10.0f64.powf(gain_db / 20.0) as f32,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    }
}

fn entry(lane: u16, gain_db: f32, peq: Vec<PeqSection>) -> ProtectionEntry {
    ProtectionEntry {
        lane,
        delay: 0,
        polarity: 1,
        gain_db,
        peq,
    }
}

fn fixture_plan(lanes: u16, entries: Vec<ProtectionEntry>) -> Plan {
    fixture_plan_at(RATE, lanes, entries)
}

fn fixture_plan_at(sample_rate: u32, lanes: u16, entries: Vec<ProtectionEntry>) -> Plan {
    PlanBuilder::new(PlanConfig::new(128, sample_rate, lanes))
        .set_content_identity(lanes)
        .set_crossover_identity(lanes)
        .set_matrix_identity(lanes)
        .set_protection(ProtectionSection { lanes, entries })
        .set_routing_identity(lanes)
        .build()
        .expect("fixture plan")
}

#[test]
fn identity_peq_predicts_zero_db_for_every_lane() {
    let plan = fixture_plan(
        2,
        vec![entry(0, 0.0, vec![]), entry(1, 0.0, vec![identity_peq()])],
    );
    let levels = predicted_levels(&plan, &[40.0, 1_000.0, 10_000.0]).expect("levels");
    assert_eq!(levels.sample_rate_hz, FS);
    assert_eq!(levels.points.len(), 2);
    assert_eq!(levels.points[0].name, "L00");
    assert_eq!(levels.points[1].name, "L01");
    for point in &levels.points {
        assert_eq!(point.bands.len(), 3);
        for band in &point.bands {
            assert!(band.level_db.expect("level").abs() <= 1e-9, "{band:?}");
        }
    }
}

#[test]
fn constant_gain_biquad_predicts_its_gain() {
    let plan = fixture_plan(1, vec![entry(0, 0.0, vec![constant_gain_peq(6.0)])]);
    let levels = predicted_levels(&plan, &[40.0, 1_000.0, 10_000.0]).expect("levels");
    for band in &levels.points[0].bands {
        assert!((band.level_db.unwrap() - 6.0).abs() <= 1e-5, "{band:?}");
    }
}

#[test]
fn peq_cascade_matches_designer_magnitude() {
    let first = Biquad::from_params(BandType::Peaking, 63.0, 4.0, 6.0, FS).expect("band 1");
    let second = Biquad::from_params(BandType::Peaking, 2_500.0, 2.0, -4.5, FS).expect("band 2");
    let plan = fixture_plan(
        1,
        vec![entry(0, 1.5, vec![peq_from(first), peq_from(second)])],
    );
    let centers = [40.0, 63.0, 100.0, 1_000.0, 2_500.0, 16_000.0];
    let levels = predicted_levels(&plan, &centers).expect("levels");
    // 方案里的系数是 f32；先按量化后的系数（转回 f64）用 designer 的公式算期望，
    // 这是对"我们的频响公式"本身的逐带精确对账。
    let quantized_first = Biquad {
        b: [first.b[0], first.b[1], first.b[2]].map(|value| f64::from(value as f32)),
        a: [first.a[0], first.a[1], first.a[2]].map(|value| f64::from(value as f32)),
    };
    let quantized_second = Biquad {
        b: [second.b[0], second.b[1], second.b[2]].map(|value| f64::from(value as f32)),
        a: [second.a[0], second.a[1], second.a[2]].map(|value| f64::from(value as f32)),
    };
    for band in &levels.points[0].bands {
        let expected = 1.5
            + quantized_first.magnitude_db(band.center_hz, FS)
            + quantized_second.magnitude_db(band.center_hz, FS);
        assert!(
            (band.level_db.unwrap() - expected).abs() <= 1e-9,
            "center {} Hz: predicted {:?}, quantized designer {expected}",
            band.center_hz,
            band.level_db
        );
    }
    // f32 量化在低频（分子接近抵消）会带来约 1e-2 dB 的预测误差，远小于 2 dB 判定容差；
    // 这里用 0.05 dB 锁住这个量级，避免将来悄悄换成 f64 而失去这个已知边界。
    for band in &levels.points[0].bands {
        let exact =
            1.5 + first.magnitude_db(band.center_hz, FS) + second.magnitude_db(band.center_hz, FS);
        assert!(
            (band.level_db.unwrap() - exact).abs() <= 0.05,
            "center {} Hz: predicted {:?}, f64 designer {exact}",
            band.center_hz,
            band.level_db
        );
    }
}

#[test]
fn lane_gain_adds_to_peq_gain() {
    let plan = fixture_plan(1, vec![entry(0, -3.0, vec![constant_gain_peq(2.0)])]);
    let levels = predicted_levels(&plan, &[1_000.0]).expect("levels");
    assert!((levels.points[0].bands[0].level_db.unwrap() + 1.0).abs() <= 1e-5);
}

#[test]
fn default_centers_are_one_third_octave_and_json_is_deterministic() {
    assert_eq!(DEFAULT_CENTERS_HZ.len(), 30);
    assert_eq!(DEFAULT_CENTERS_HZ[0], 25.0);
    assert_eq!(DEFAULT_CENTERS_HZ[29], 20_000.0);
    let plan = fixture_plan(1, vec![entry(0, 0.0, vec![constant_gain_peq(3.0)])]);
    let levels = predicted_levels(&plan, &DEFAULT_CENTERS_HZ).expect("levels");
    assert_eq!(levels.points[0].bands.len(), 30);
    let bytes = levels_bytes(&levels);
    assert_eq!(bytes, levels_bytes(&levels.clone()));
    assert!(bytes.ends_with(b"\n"));
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.starts_with("{\"schema\":\"khaen-closed-loop-levels/v1\""));
    assert!(text.contains("\"name\":\"L00\""));
    let sha = levels_sha256(&levels);
    assert_eq!(sha.len(), 64);
    assert!(sha.chars().all(|character| character.is_ascii_hexdigit()));
}

#[test]
fn closed_loop_verdict_consumes_predicted_levels() {
    let plan = fixture_plan(1, vec![entry(0, 0.0, vec![constant_gain_peq(4.0)])]);
    let centers = [40.0, 63.0, 100.0, 160.0, 250.0];
    let predicted = predicted_levels(&plan, &centers).expect("levels");

    let mut within = predicted.clone();
    for band in &mut within.points[0].bands {
        band.level_db = band.level_db.map(|value| value + 1.5);
    }
    let report = compare(&predicted, &within, &ClosedLoopConfig::default()).expect("compare");
    assert_eq!(report.verdict, Verdict::Pass);
    assert_eq!(report.compared_bands, 5);

    let mut violated = predicted.clone();
    for band in &mut violated.points[0].bands {
        band.level_db = band.level_db.map(|value| value + 2.5);
    }
    let report = compare(&predicted, &violated, &ClosedLoopConfig::default()).expect("compare");
    assert_eq!(report.verdict, Verdict::Fail);
    assert_eq!(report.violations, 5);

    let mut sparse = predicted.clone();
    for (index, band) in sparse.points[0].bands.iter_mut().enumerate() {
        if index > 0 {
            band.level_db = None;
        }
    }
    let report = compare(&predicted, &sparse, &ClosedLoopConfig::default()).expect("compare");
    assert_eq!(report.verdict, Verdict::Incomplete);
    assert_eq!(report.compared_bands, 1);
}

#[test]
fn unsupported_sample_rate_and_missing_protection_are_plan_errors() {
    let plan = fixture_plan_at(96_000, 1, vec![entry(0, 0.0, vec![])]);
    let levels = predicted_levels(&plan, &[1_000.0]).expect("96k plan is supported");
    assert_eq!(levels.sample_rate_hz, 96_000.0);

    let mut bad_rate = fixture_plan(1, vec![entry(0, 0.0, vec![])]);
    bad_rate.sample_rate = 44_100;
    let error = predicted_levels(&bad_rate, &[1_000.0]).expect_err("44.1k must fail");
    assert_eq!(error.code(), PLAN);

    let mut no_protection = fixture_plan(1, vec![entry(0, 0.0, vec![])]);
    no_protection.protection = None;
    let error = predicted_levels(&no_protection, &[1_000.0]).expect_err("missing protection");
    assert_eq!(error.code(), PLAN);
}

#[test]
fn incomplete_or_invalid_protection_is_plan_error() {
    // lane 越界
    let mut plan = fixture_plan(1, vec![entry(0, 0.0, vec![])]);
    plan.protection = Some(ProtectionSection {
        lanes: 1,
        entries: vec![entry(3, 0.0, vec![])],
    });
    assert_eq!(
        predicted_levels(&plan, &[1_000.0])
            .expect_err("lane out of range")
            .code(),
        PLAN
    );

    // 重复 lane
    let mut plan = fixture_plan(2, vec![entry(0, 0.0, vec![]), entry(1, 0.0, vec![])]);
    plan.protection = Some(ProtectionSection {
        lanes: 2,
        entries: vec![entry(0, 0.0, vec![]), entry(0, 0.0, vec![])],
    });
    assert_eq!(
        predicted_levels(&plan, &[1_000.0])
            .expect_err("duplicate lane")
            .code(),
        PLAN
    );

    // 缺 lane
    let mut plan = fixture_plan(2, vec![entry(0, 0.0, vec![]), entry(1, 0.0, vec![])]);
    plan.protection = Some(ProtectionSection {
        lanes: 2,
        entries: vec![entry(0, 0.0, vec![])],
    });
    assert_eq!(
        predicted_levels(&plan, &[1_000.0])
            .expect_err("missing lane")
            .code(),
        PLAN
    );

    // 非有限增益
    let mut plan = fixture_plan(1, vec![entry(0, 0.0, vec![])]);
    plan.protection = Some(ProtectionSection {
        lanes: 1,
        entries: vec![entry(0, f32::NAN, vec![])],
    });
    assert_eq!(
        predicted_levels(&plan, &[1_000.0])
            .expect_err("nan gain")
            .code(),
        PLAN
    );
}

#[test]
fn content_and_routing_do_not_block_but_matrix_does() {
    // 用户 2026-12-09：校准只关心输出通道，输入到输出怎么连不该让它报错。
    let base = fixture_plan(1, vec![entry(0, 0.0, vec![constant_gain_peq(3.0)])]);

    // 1) folds 增益 0.5（非恒等）：不报错；默认 IgnoreFolds 下结果与恒等完全相同。
    let mut content = base.clone();
    content.content = Some(ContentSection {
        in_channels: 1,
        out_lanes: 1,
        folds: vec![Fold {
            src: 0,
            dst: 0,
            gain: 0.5,
        }],
    });
    let outcome = predict_levels(&content, &[1_000.0]).expect("content must not block");
    let PredictedLevels::Levels(predicted) = outcome else {
        panic!("non-identity content must still predict");
    };
    assert!((predicted.levels.points[0].bands[0].level_db.unwrap() - 3.0).abs() <= 1e-5);

    // 2) 路由指向不存在的 DAC：也不报错，只提醒不是一一对应；电平不受影响。
    let mut routing = base.clone();
    routing.routing = Some(RoutingSection {
        dac_channels: 1,
        routes: vec![(0, 1)],
    });
    let outcome = predict_levels(&routing, &[1_000.0]).expect("routing must not block");
    let PredictedLevels::Levels(predicted) = outcome else {
        panic!("non-identity routing must still predict");
    };
    assert!(predicted
        .notes
        .contains(&PredictionNote::RoutingNotOneToOne));
    assert!((predicted.levels.points[0].bands[0].level_db.unwrap() - 3.0).abs() <= 1e-5);

    // 3) 矩阵非恒等仍然算不出来：那是 lane 之间的混音，激励假设吸收不了。
    let mut matrix = base;
    matrix.matrix = Some(MatrixSection {
        rows: 1,
        cols: 1,
        decimation: 1,
        interpolation: 1,
        taps: 1,
        coeffs: vec![0.5],
    });
    assert_eq!(
        predicted_levels(&matrix, &[1_000.0])
            .expect_err("non-identity matrix")
            .code(),
        PLAN
    );
}

#[test]
fn crossover_fir_contributes_to_predicted_levels() {
    // 单 tap 2.0 = 恒定 +6.0206 dB；忽略保护段的 0 dB。
    let mut plan = fixture_plan(1, vec![entry(0, 0.0, vec![])]);
    plan.crossover = Some(CrossoverSection {
        lanes: 1,
        filters: vec![CrossoverFilter {
            lane: 0,
            coeffs: vec![2.0],
        }],
    });
    let levels = predicted_levels(&plan, &[100.0, 1_000.0, 10_000.0]).expect("levels");
    for band in &levels.points[0].bands {
        assert!((band.level_db.unwrap() - 6.0206).abs() <= 1e-4, "{band:?}");
    }

    // 两点低通 [0.5, 0.5]：|H(f)| = cos(pi f / fs)，与手算逐带对账。
    let mut lowpass = fixture_plan(1, vec![entry(0, 0.0, vec![])]);
    lowpass.crossover = Some(CrossoverSection {
        lanes: 1,
        filters: vec![CrossoverFilter {
            lane: 0,
            coeffs: vec![0.5, 0.5],
        }],
    });
    let centers = [100.0, 1_000.0, 10_000.0, 20_000.0];
    let levels = predicted_levels(&lowpass, &centers).expect("levels");
    for band in &levels.points[0].bands {
        let expected = 20.0
            * (std::f64::consts::PI * band.center_hz / FS)
                .cos()
                .abs()
                .log10();
        assert!(
            (band.level_db.unwrap() - expected).abs() <= 1e-4,
            "center {} Hz: predicted {:?}, expected {expected}",
            band.center_hz,
            band.level_db
        );
    }

    // 未给 FIR 的 lane 记 0 dB（恒等）；给两个 lane 时各算各的。
    let mut two_lanes = fixture_plan(2, vec![entry(0, 0.0, vec![]), entry(1, 0.0, vec![])]);
    two_lanes.crossover = Some(CrossoverSection {
        lanes: 2,
        filters: vec![CrossoverFilter {
            lane: 1,
            coeffs: vec![2.0],
        }],
    });
    let levels = predicted_levels(&two_lanes, &[1_000.0]).expect("levels");
    assert!((levels.points[0].bands[0].level_db.unwrap()).abs() <= 1e-12);
    assert!((levels.points[1].bands[0].level_db.unwrap() - 6.0206).abs() <= 1e-4);

    // lane 越界与重复 FIR 都是方案错误。
    let mut out_of_range = fixture_plan(1, vec![entry(0, 0.0, vec![])]);
    out_of_range.crossover = Some(CrossoverSection {
        lanes: 1,
        filters: vec![CrossoverFilter {
            lane: 3,
            coeffs: vec![1.0],
        }],
    });
    assert_eq!(
        predicted_levels(&out_of_range, &[1_000.0])
            .expect_err("lane out of range")
            .code(),
        PLAN
    );
    let mut duplicate = fixture_plan(1, vec![entry(0, 0.0, vec![])]);
    duplicate.crossover = Some(CrossoverSection {
        lanes: 1,
        filters: vec![
            CrossoverFilter {
                lane: 0,
                coeffs: vec![1.0],
            },
            CrossoverFilter {
                lane: 0,
                coeffs: vec![1.0],
            },
        ],
    });
    assert_eq!(
        predicted_levels(&duplicate, &[1_000.0])
            .expect_err("duplicate FIR")
            .code(),
        PLAN
    );
}
#[test]
fn invalid_band_centers_are_input_or_config_errors() {
    let plan = fixture_plan(1, vec![entry(0, 0.0, vec![])]);
    assert_eq!(
        predicted_levels(&plan, &[])
            .expect_err("empty centers")
            .code(),
        CONFIG
    );
    for centers in [
        vec![0.0],
        vec![-10.0],
        vec![f64::NAN],
        vec![f64::INFINITY],
        vec![24_000.0],
        vec![100.0, 100.0],
        vec![100.0, 63.0],
    ] {
        let error = predicted_levels(&plan, &centers).expect_err("bad centers");
        assert_eq!(error.code(), BAD_INPUT, "centers {centers:?}");
    }
}

#[test]
fn predicted_levels_round_trip_through_levels_json_shape() {
    let plan = fixture_plan(1, vec![entry(0, 2.5, vec![constant_gain_peq(1.5)])]);
    let levels = predicted_levels(&plan, &[40.0, 1_000.0, 10_000.0]).expect("levels");
    // 手工构造与 levels_bytes 相同语义的 LevelSet，确认结构可以被闭环对账直接使用。
    let rebuilt = LevelSet {
        sample_rate_hz: FS,
        points: vec![PointLevels {
            name: "L00".to_string(),
            bands: levels.points[0]
                .bands
                .iter()
                .map(|band| BandLevel {
                    center_hz: band.center_hz,
                    level_db: band.level_db,
                })
                .collect(),
        }],
    };
    let report = compare(&levels, &rebuilt, &ClosedLoopConfig::default()).expect("compare");
    assert_eq!(report.verdict, Verdict::Pass);
    assert_eq!(report.max_abs_delta_db, Some(0.0));
}
// ---------------------------------------------------------------------------
// 校准只关心输出通道：内容布局 / 路由怎么连都**不报错**，只有矩阵混音算不出来。
// 激励假设必须显式声明并随结果返回，否则报告里的 dB 没法解释。
// ---------------------------------------------------------------------------

fn identity_content(channels: u16) -> ContentSection {
    ContentSection {
        in_channels: channels,
        out_lanes: channels,
        folds: (0..channels)
            .map(|channel| Fold {
                src: channel,
                dst: channel,
                gain: 1.0,
            })
            .collect(),
    }
}

fn identity_routing(channels: u16) -> RoutingSection {
    RoutingSection {
        dac_channels: channels,
        routes: (0..channels).map(|channel| (channel, channel)).collect(),
    }
}

fn fixture_plan_with(
    lanes: u16,
    content: ContentSection,
    routing: RoutingSection,
    entries: Vec<ProtectionEntry>,
) -> Plan {
    PlanBuilder::new(PlanConfig::new(128, RATE, lanes))
        .set_content(content)
        .set_crossover_identity(lanes)
        .set_matrix_identity(lanes)
        .set_protection(ProtectionSection { lanes, entries })
        .set_routing(routing)
        .build()
        .expect("fixture plan")
}

fn two_entries() -> Vec<ProtectionEntry> {
    vec![entry(0, 0.0, vec![]), entry(1, 0.0, vec![])]
}

fn assumption(fold_summing: FoldSumming) -> ExcitationAssumption {
    ExcitationAssumption {
        channel_dbfs: 0.0,
        fold_summing,
    }
}

#[test]
fn empty_folds_still_predicts_and_notes_it() {
    // 默认空路由表：没有 folds 不是错误，按「每 lane 独立激励」算，只留一条提醒。
    let content = ContentSection {
        in_channels: 2,
        out_lanes: 2,
        folds: vec![],
    };
    let plan = fixture_plan_with(2, content, identity_routing(2), two_entries());
    let outcome = predict_levels(&plan, &[1_000.0]).expect("structurally valid plan");
    let PredictedLevels::Levels(predicted) = outcome else {
        panic!("empty folds must still predict");
    };
    assert_eq!(predicted.notes, vec![PredictionNote::NoContentRouting]);
    for point in &predicted.levels.points {
        assert!(point.bands[0].level_db.expect("excited").abs() <= 1e-9);
    }
}

#[test]
fn crossed_folds_still_predicts_under_ignore_folds() {
    // 交叉路由不再是错误：默认口径下每个 lane 独立激励，folds 完全不参与。
    let mut folds = Vec::new();
    for src in 0..2u16 {
        for dst in 0..2u16 {
            folds.push(Fold {
                src,
                dst,
                gain: std::f32::consts::FRAC_1_SQRT_2,
            });
        }
    }
    let content = ContentSection {
        in_channels: 2,
        out_lanes: 2,
        folds,
    };
    let plan = fixture_plan_with(2, content, identity_routing(2), two_entries());
    let outcome = predict_levels(&plan, &[1_000.0]).expect("structurally valid plan");
    let PredictedLevels::Levels(predicted) = outcome else {
        panic!("crossed folds must still predict");
    };
    assert!(predicted.notes.is_empty(), "{:?}", predicted.notes);
    for point in &predicted.levels.points {
        assert!(point.bands[0].level_db.expect("excited").abs() <= 1e-9);
    }
    // 旧入口也不再报错——这是行为变更，锁住它。
    assert!(predicted_levels(&plan, &[1_000.0]).is_ok());
}

#[test]
fn fold_weighting_is_opt_in_and_changes_levels() {
    // 只有显式选相干 / 非相干时 folds 才作为权重参与。
    let content = ContentSection {
        in_channels: 2,
        out_lanes: 2,
        folds: vec![
            Fold {
                src: 0,
                dst: 0,
                gain: std::f32::consts::FRAC_1_SQRT_2,
            },
            Fold {
                src: 1,
                dst: 0,
                gain: std::f32::consts::FRAC_1_SQRT_2,
            },
            Fold {
                src: 0,
                dst: 1,
                gain: 1.0,
            },
        ],
    };
    let plan = fixture_plan_with(2, content, identity_routing(2), two_entries());

    // 相干：lane0 = |0.7071 + 0.7071| = 1.4142 -> +3.0103 dB；lane1 = 1.0 -> 0 dB。
    let coherent = predict_levels_with(&plan, &[1_000.0], &assumption(FoldSumming::Coherent))
        .expect("coherent");
    let PredictedLevels::Levels(predicted) = coherent else {
        panic!("coherent must predict");
    };
    assert!((predicted.levels.points[0].bands[0].level_db.unwrap() - 3.0103).abs() <= 1e-3);
    assert!(predicted.levels.points[1].bands[0].level_db.unwrap().abs() <= 1e-6);

    // 非相干：lane0 = sqrt(0.5 + 0.5) = 1.0 -> 0 dB。
    let incoherent = predict_levels_with(&plan, &[1_000.0], &assumption(FoldSumming::Incoherent))
        .expect("incoherent");
    let PredictedLevels::Levels(predicted) = incoherent else {
        panic!("incoherent must predict");
    };
    assert!(predicted.levels.points[0].bands[0].level_db.unwrap().abs() <= 1e-6);
}

#[test]
fn lane_without_any_fold_is_reported_as_unexcited() {
    // folds 只驱动 lane 0，lane 1 没有任何来源：记 None（无激励），不是 0 dB 假数据。
    let content = ContentSection {
        in_channels: 2,
        out_lanes: 2,
        folds: vec![Fold {
            src: 0,
            dst: 0,
            gain: 1.0,
        }],
    };
    let plan = fixture_plan_with(2, content, identity_routing(2), two_entries());
    let outcome = predict_levels_with(&plan, &[1_000.0], &assumption(FoldSumming::Incoherent))
        .expect("valid");
    let PredictedLevels::Levels(predicted) = outcome else {
        panic!("must predict");
    };
    assert!(predicted.levels.points[0].bands[0].level_db.is_some());
    assert!(predicted.levels.points[1].bands[0].level_db.is_none());
}

#[test]
fn routing_not_one_to_one_only_produces_a_note() {
    let one_to_one = fixture_plan_with(2, identity_content(2), identity_routing(2), two_entries());
    let PredictedLevels::Levels(predicted) =
        predict_levels(&one_to_one, &[1_000.0]).expect("valid")
    else {
        panic!("one-to-one routing must predict");
    };
    assert!(predicted.notes.is_empty(), "{:?}", predicted.notes);

    // 两条 lane 落到同一个 DAC：PlanBuilder 自己就拒绝（DuplicateRouteDac），
    // 所以这种方案只能来自外部构造 / 历史文件——note 是给这种情况兜底的。
    let mut plan = fixture_plan_with(2, identity_content(2), identity_routing(2), two_entries());
    plan.routing = Some(RoutingSection {
        dac_channels: 2,
        routes: vec![(0, 0), (1, 0)],
    });
    let PredictedLevels::Levels(predicted) = predict_levels(&plan, &[1_000.0]).expect("valid")
    else {
        panic!("many-to-one routing must still predict");
    };
    assert_eq!(predicted.notes, vec![PredictionNote::RoutingNotOneToOne]);
    for point in &predicted.levels.points {
        assert!(point.bands[0].level_db.expect("excited").abs() <= 1e-9);
    }
}

#[test]
fn plan_builder_itself_rejects_duplicate_route_dac() {
    // 记录一个事实：常规流程下造不出多对一路由，RoutingNotOneToOne 只是兜底。
    let routing = RoutingSection {
        dac_channels: 2,
        routes: vec![(0, 0), (1, 0)],
    };
    let error = PlanBuilder::new(PlanConfig::new(128, RATE, 2))
        .set_content(identity_content(2))
        .set_crossover_identity(2)
        .set_matrix_identity(2)
        .set_protection(ProtectionSection {
            lanes: 2,
            entries: two_entries(),
        })
        .set_routing(routing)
        .build()
        .expect_err("duplicate dac must be rejected by the builder");
    assert_eq!(error.code().as_str(), "duplicate_route_dac");
}

#[test]
fn excitation_assumption_is_returned_for_the_report() {
    let plan = fixture_plan(1, vec![entry(0, 0.0, vec![])]);
    let given = ExcitationAssumption {
        channel_dbfs: -24.0,
        fold_summing: FoldSumming::IgnoreFolds,
    };
    let outcome = predict_levels_with(&plan, &[1_000.0], &given).expect("valid");
    let PredictedLevels::Levels(predicted) = outcome else {
        panic!("must predict");
    };
    assert_eq!(predicted.excitation, given);
    // 参考电平是整体平移：-24 dBFS 下、无滤波，预测电平就是 -24 dB。
    assert!((predicted.levels.points[0].bands[0].level_db.unwrap() + 24.0).abs() <= 1e-9);
}

#[test]
fn matrix_mixing_is_the_only_unpredictable_case() {
    let mut plan = fixture_plan(1, vec![entry(0, 0.0, vec![])]);
    plan.matrix = Some(MatrixSection {
        rows: 1,
        cols: 1,
        decimation: 1,
        interpolation: 1,
        taps: 1,
        coeffs: vec![0.5],
    });
    let outcome = predict_levels(&plan, &[1_000.0]).expect("structurally valid");
    let PredictedLevels::NotPredictable(reason) = outcome else {
        panic!("matrix mixing must stay unpredictable");
    };
    assert_eq!(reason.reasons(), &[NotPredictableReason::MatrixNotIdentity]);
    assert_eq!(reason.codes(), vec!["E_PLAN_LEVELS_MATRIX_NOT_IDENTITY"]);
    assert_eq!(reason.sections(), vec!["matrix"]);
    // 旧入口仍然报错，既有调用方（闭环 / 离线作业 / CLI）行为不变。
    assert_eq!(
        predicted_levels(&plan, &[1_000.0]).unwrap_err().code(),
        PLAN
    );
}

#[test]
fn real_plan_errors_are_still_errors() {
    let mut plan = fixture_plan(2, two_entries());
    plan.sample_rate = 44_100;
    assert_eq!(
        predict_levels(&plan, &[1_000.0])
            .expect_err("bad rate")
            .code(),
        PLAN
    );
}
