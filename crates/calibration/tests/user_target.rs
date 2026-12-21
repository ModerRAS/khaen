//! T99 用户目标曲线（D-034 对用户裁决 F-15 的收窄）集成测试。
//!
//! 冻结口径：
//! - 内置目标仍只认 flat/tilt10（sha256 反查），未知来源曲线**不**静默降级成 custom，
//!   仍返回 E_FIT_TARGET（语义与数值不变，T64 用例保持原样）；
//! - 用户手画、daemon 校验并落盘的曲线走 `TargetSource::UserCurve`，内容非法返回
//!   E_TARGET_CURVE_INVALID（点数/覆盖范围/有限性/单调频率网格/相对 1 kHz 的 boost 上限）。
//!
//! 全部离线、平台无关（Windows 本机可跑）；不碰设备、不出声。

use khaen_calibration::peq_fit::{
    fit_peq, prepare_target, prepare_target_for_source, validate_user_target_curve_points,
    PeqFitError, PeqFitOptions, PeqFitOutput, PeqFitRequest, PositionCurve, TargetFirOptions,
    TargetShape, TargetSource, D7_SINGLE_BOOST_CAP_DB, E_FIT_TARGET, E_TARGET_CURVE_INVALID,
    MAX_BOOST_CAP_DB, REFERENCE_FREQ_HZ, TARGET_FIR_MAX_POSITIVE_DB, USER_CURVE_COVER_HI_HZ,
    USER_CURVE_COVER_LO_HZ, USER_CURVE_MAX_BOOST_DB, USER_CURVE_MIN_POINTS, USER_CURVE_TARGET_ID,
};
use khaen_calibration::positions::{MultipointPlan, MultipointPosition};
use khaen_designer::modal_peq::{log_frequency_grid, CurvePoint};
use khaen_designer::targets::{
    builtin_target, import_json_bytes, BuiltinOptions, BuiltinTarget, ImportOptions, TargetCurve,
};
use khaen_modal_design::timebase::CommonD0;

const FS: u32 = 48_000;

// ---------------------------------------------------------------------------
// 夹具
// ---------------------------------------------------------------------------

/// 单通道 FL、1 个设计测点 + 1 个 holdout 的最小合法 plan（与 l2 求解入口同形）。
fn plan() -> MultipointPlan {
    let positions = vec![
        MultipointPosition::design("D1", 1.0)
            .expect("design")
            .with_mic_orientation("90deg"),
        MultipointPosition::validation("H1", 1.0)
            .expect("holdout")
            .with_mic_orientation("90deg"),
    ];
    MultipointPlan::new(
        "t99-session",
        "4.1.2",
        FS,
        vec!["FL".to_string()],
        CommonD0::zero(),
        "aligned_segment",
        positions,
    )
    .expect("plan")
}

/// 与 plan 一一对应的实测曲线（1/48 oct，1.5 kHz 有 2 dB 宽带隆起）。
fn measured_curves(plan: &MultipointPlan) -> Vec<PositionCurve> {
    let grid = log_frequency_grid(20.0, 20_000.0, 1.0 / 48.0);
    plan.positions
        .iter()
        .map(|position| {
            let points: Vec<CurvePoint> = grid
                .iter()
                .map(|freq| {
                    let db = 2.0 * (-((freq / 1_500.0).log2() / 0.8).powi(2)).exp();
                    CurvePoint::new(*freq, db)
                })
                .collect();
            PositionCurve::new(position.label.clone(), "FL", points)
        })
        .collect()
}

/// 20 Hz–20 kHz 的 log 网格（20 * 1000^ratio，端点严格落在 20/20000）。
fn decade_grid(count: usize, lo_hz: f64, hi_hz: f64) -> Vec<f64> {
    (0..count)
        .map(|index| {
            let ratio = index as f64 / (count as f64 - 1.0);
            lo_hz * (hi_hz / lo_hz).powf(ratio)
        })
        .collect()
}

/// 目标草稿 JSON（与 T64 的 custom 夹具同 schema/字段）。
fn target_json(points: &[(f64, f64)], edge_policy: &str) -> String {
    let mut points_json = String::from("[");
    for (index, (freq_hz, mag_db)) in points.iter().enumerate() {
        if index > 0 {
            points_json.push(',');
        }
        points_json.push_str(&format!(
            "{{\"freq_hz\":{freq_hz:.6},\"mag_db\":{mag_db:.9}}}"
        ));
    }
    points_json.push(']');
    format!(
        "{{\"schema\":\"khaen-target-draft/v1\",\"frequency_unit\":\"Hz\",\
         \"magnitude_unit\":\"dB\",\"runtime_rate\":{FS},\"normalization\":\"none\",\
         \"interpolation\":\"log_frequency_linear\",\"edge_policy\":\"{edge_policy}\",\
         \"points\":{points_json}}}"
    )
}

fn import(points: &[(f64, f64)], edge_policy: &str) -> TargetCurve {
    let document = target_json(points, edge_policy);
    import_json_bytes(document.as_bytes(), &ImportOptions::new(FS as f64))
        .expect("用户目标曲线导入应成功")
}

fn flat_builtin() -> TargetCurve {
    builtin_target(BuiltinTarget::Flat, &BuiltinOptions::new(FS as f64)).expect("flat")
}

fn tilt10_builtin() -> TargetCurve {
    builtin_target(BuiltinTarget::Tilt10, &BuiltinOptions::new(FS as f64)).expect("tilt10")
}

/// 合法用户曲线：20–20 kHz 61 点，2 kHz 有 +2 dB 宽带鼓包（相对 1 kHz 最大 boost ≈ 1.26 dB）。
fn legal_user_curve() -> TargetCurve {
    let freqs = decade_grid(61, 20.0, 20_000.0);
    let points: Vec<(f64, f64)> = freqs
        .iter()
        .map(|freq| {
            let db = 2.0 * (-((freq / 2_000.0).log2() / 1.0).powi(2)).exp();
            (*freq, db)
        })
        .collect();
    import(&points, "hold")
}

fn run_fit(
    plan: &MultipointPlan,
    target: &TargetCurve,
    source: TargetSource,
) -> Result<PeqFitOutput, PeqFitError> {
    // 逐段关掉质量门/T6 最小值（与 cal-tools l2 求解入口同形），只留 255 taps 目标 FIR。
    let mut options = PeqFitOptions {
        require_design_quality: false,
        require_t6_minimums: false,
        ..PeqFitOptions::default()
    };
    options.target_fir.taps = 255;
    run_fit_with_options(plan, target, source, options)
}

fn run_fit_with_options(
    plan: &MultipointPlan,
    target: &TargetCurve,
    source: TargetSource,
    options: PeqFitOptions,
) -> Result<PeqFitOutput, PeqFitError> {
    let curves = measured_curves(plan);
    let request = PeqFitRequest::new(plan, target, &curves)
        .with_options(options)
        .with_target_source(source)
        .with_created_unix(1_700_000_000);
    fit_peq(&request)
}

/// TargetShape 不带 Debug，故不用 expect_err。
fn expect_shape_error(result: Result<TargetShape, PeqFitError>, what: &str) -> PeqFitError {
    match result {
        Ok(_) => panic!("{what}：应被拒收"),
        Err(error) => error,
    }
}

fn expect_invalid(error: &PeqFitError, needle: &str) {
    assert_eq!(error.code(), E_TARGET_CURVE_INVALID, "错误码：{error}");
    assert!(
        error.message.contains(needle),
        "错误消息应包含 {needle:?}：{}",
        error.message
    );
}

// ---------------------------------------------------------------------------
// 1) 合法用户曲线：prepare 级 + fit_peq 端到端都通过
// ---------------------------------------------------------------------------

#[test]
fn t99_user_curve_is_accepted_by_solver() {
    let curve = legal_user_curve();
    let source = TargetSource::UserCurve;

    let shape = prepare_target_for_source(&curve, FS, REFERENCE_FREQ_HZ, source)
        .expect("合法用户曲线应通过 prepare_target_for_source");
    assert_eq!(shape.id, USER_CURVE_TARGET_ID);
    assert_eq!(shape.sha256, curve.target_sha256());
    assert_eq!(shape.point_count, 61);
    assert!(shape.anchor_db.is_finite());
    assert!(shape.grid.len() > 100);
    assert!(shape.values_db.iter().all(|value| value.is_finite()));
    // 采样后的形状 = curve(f) − anchor（1 kHz），与内置目标同口径（逐点核对）。
    assert!((shape.anchor_db - curve.mag_db_at(REFERENCE_FREQ_HZ).expect("anchor")).abs() < 1e-12);
    for (freq, value) in shape.grid.iter().zip(shape.values_db.iter()) {
        let expected = curve.mag_db_at(*freq).expect("sample") - shape.anchor_db;
        assert!(
            (value - expected).abs() < 1e-9,
            "grid {freq} Hz 形状值 {value} != {expected}"
        );
    }

    // 端到端：fit_peq 接受该来源，报告里 id 标记 user_curve、sha256 仍绑曲线自身。
    let plan = plan();
    let output = run_fit(&plan, &curve, source).expect("用户曲线 fit 应成功");
    assert_eq!(output.report.target.id, USER_CURVE_TARGET_ID);
    assert_eq!(output.report.target.sha256, curve.target_sha256());
    assert_eq!(output.report.target.point_count, 61);

    // 同一条曲线若声明成 Builtin，仍按 F-15 老门拒收（来源不静默互换）。
    let error = expect_shape_error(
        prepare_target_for_source(&curve, FS, REFERENCE_FREQ_HZ, TargetSource::Builtin),
        "非内置曲线走 Builtin 必须 E_FIT_TARGET",
    );
    assert_eq!(error.code(), E_FIT_TARGET);
    assert!(error.message.contains("flat/tilt10"), "{}", error.message);
}

// ---------------------------------------------------------------------------
// 2) 非法用户曲线：点数 / 覆盖 / boost 各自 E_TARGET_CURVE_INVALID
// ---------------------------------------------------------------------------

#[test]
fn t99_user_curve_rejects_point_count_coverage_and_boost() {
    // (a) 点数不足：4 点仍覆盖 20 Hz–20 kHz（导入期合法），求解器新门拒收。
    let sparse: Vec<(f64, f64)> = vec![(20.0, 0.0), (200.0, 0.0), (2_000.0, 0.0), (20_000.0, 0.0)];
    let curve = import(&sparse, "hold");
    assert_eq!(curve.report().point_count, 4);
    let error = expect_shape_error(
        prepare_target_for_source(&curve, FS, REFERENCE_FREQ_HZ, TargetSource::UserCurve),
        "点数不足",
    );
    expect_invalid(&error, "点数");

    // (b) 覆盖范围不足：20 Hz–2 kHz（edge_policy=hold 使其可通过导入）。
    let narrow: Vec<(f64, f64)> = decade_grid(31, USER_CURVE_COVER_LO_HZ, 2_000.0)
        .into_iter()
        .map(|freq| (freq, 0.0))
        .collect();
    let curve = import(&narrow, "hold");
    let error = expect_shape_error(
        prepare_target_for_source(&curve, FS, REFERENCE_FREQ_HZ, TargetSource::UserCurve),
        "覆盖不足",
    );
    expect_invalid(&error, "覆盖");

    // (c) 超 boost：500 Hz 处窄鼓包，幅度 = 上限 + 2 dB（不依赖两个常量是否相等，
    //     上限本身变了这条也仍然"超过 cap"）。
    let over_cap = USER_CURVE_MAX_BOOST_DB + 2.0;
    let boosted: Vec<(f64, f64)> = decade_grid(61, 20.0, 20_000.0)
        .into_iter()
        .map(|freq| {
            let db = over_cap * (-((freq / 500.0).log2() / 0.3).powi(2)).exp();
            (freq, db)
        })
        .collect();
    let curve = import(&boosted, "hold");
    let error = expect_shape_error(
        prepare_target_for_source(&curve, FS, REFERENCE_FREQ_HZ, TargetSource::UserCurve),
        "超 boost",
    );
    expect_invalid(&error, "boost");
    // 错误消息带具体数值与上限（用户能据此改曲线，不靠猜；上限就是 producer 硬帽）。
    let sampled_max = curve
        .final_mag_db()
        .iter()
        .copied()
        .fold(f64::NEG_INFINITY, f64::max);
    let sampled_anchor = curve.mag_db_at(REFERENCE_FREQ_HZ).expect("anchor");
    let expected_boost = sampled_max - sampled_anchor;
    assert!(
        error.message.contains(&format!("{expected_boost:.3} dB")),
        "错误消息应带实测最大 boost {expected_boost:.3} dB：{}",
        error.message
    );
    assert!(
        error
            .message
            .contains(&format!("+{USER_CURVE_MAX_BOOST_DB} dB")),
        "错误消息应带上限值 +{USER_CURVE_MAX_BOOST_DB} dB：{}",
        error.message
    );
    assert!(
        error.message.contains("MAX_BOOST_CAP_DB"),
        "错误消息应说明上限 = producer 硬帽：{}",
        error.message
    );

    // 三种非法曲线在 fit_peq 入口同样被拒（prepare_context 第一道门，不写出任何 artifact）。
    let plan = plan();
    let sparse = import(&sparse, "hold");
    let error = run_fit(&plan, &sparse, TargetSource::UserCurve).expect_err("fit 入口拒收点数");
    expect_invalid(&error, "点数");
    let narrow = import(&narrow, "hold");
    let error = run_fit(&plan, &narrow, TargetSource::UserCurve).expect_err("fit 入口拒收覆盖");
    expect_invalid(&error, "覆盖");
    let boosted = import(&boosted, "hold");
    let error = run_fit(&plan, &boosted, TargetSource::UserCurve).expect_err("fit 入口拒收 boost");
    expect_invalid(&error, "boost");
}

// ---------------------------------------------------------------------------
// 3) 点列级校验：非有限 / 非单调（TargetCurve 导入期已挡，故直接用点列覆盖）
// ---------------------------------------------------------------------------

#[test]
fn t99_user_curve_point_gate_rejects_non_finite_and_unsorted_grid() {
    let grid = log_frequency_grid(USER_CURVE_COVER_LO_HZ, USER_CURVE_COVER_HI_HZ, 1.0 / 12.0);
    let good: Vec<CurvePoint> = grid
        .into_iter()
        .map(|freq| CurvePoint::new(freq, 0.0))
        .collect();
    assert!(good.len() >= USER_CURVE_MIN_POINTS);
    validate_user_target_curve_points(&good).expect("合法点列应通过");

    // 非有限（dB 为 NaN）。
    let mut nan_curve = good.clone();
    nan_curve[3].mag_db = f64::NAN;
    expect_invalid(
        &validate_user_target_curve_points(&nan_curve).expect_err("NaN 必须拒收"),
        "非有限",
    );

    // 非有限（频率为 Inf）。
    let mut inf_curve = good.clone();
    inf_curve[5].freq_hz = f64::INFINITY;
    expect_invalid(
        &validate_user_target_curve_points(&inf_curve).expect_err("Inf 必须拒收"),
        "非有限",
    );

    // 非正频率。
    let mut zero_curve = good.clone();
    zero_curve[2].freq_hz = 0.0;
    expect_invalid(
        &validate_user_target_curve_points(&zero_curve).expect_err("freq=0 必须拒收"),
        "非正",
    );

    // 频率网格非单调（交换两点）。
    let mut unsorted = good.clone();
    unsorted.swap(10, 11);
    expect_invalid(
        &validate_user_target_curve_points(&unsorted).expect_err("乱序必须拒收"),
        "升序",
    );

    // 点数不足在点列级同样拒收（先判点数，再判覆盖）。
    let too_few: Vec<CurvePoint> = good
        .iter()
        .take(USER_CURVE_MIN_POINTS - 1)
        .copied()
        .collect();
    expect_invalid(
        &validate_user_target_curve_points(&too_few).expect_err("点数不足必须拒收"),
        "点数",
    );
}

// ---------------------------------------------------------------------------
// 4) 内置 flat/tilt10 与 sha256 反查不变（F-15 原文口径）
// ---------------------------------------------------------------------------

#[test]
fn t99_builtin_flat_tilt10_sha256_lookup_unchanged() {
    let flat = flat_builtin();
    let tilt10 = tilt10_builtin();

    // sha256 冻结：内置目标的 canonical points 哈希不得漂移（反查表就是它）。
    // 2026-12-13 重新冻结一次：builtin_grid/tilt10 的 powf/log10 在 MSVC 与 glibc 上末位差 1 ulp，
    // 导致同一内置目标在 Windows 与 Linux 上哈希不同（CI check 红）。修法是把生成值量化
    // （频率 1e-6 Hz、幅度 1e-9 dB），哈希因此改变一次，但从此跨平台一致。
    assert_eq!(
        flat.target_sha256(),
        "4fc4e47fdf5fa8bf12ff158c5f46dcb81cd4c1af12daaafbc89beb6092ed5637"
    );
    assert_eq!(
        tilt10.target_sha256(),
        "5a3f94b9af1159ac8b31b82409877f7f7c54744baf621664048731005485c0ac"
    );

    let shape = prepare_target(&flat, FS, REFERENCE_FREQ_HZ).expect("flat target");
    assert_eq!(shape.id, "flat");
    assert_eq!(shape.sha256, flat.target_sha256());
    assert!((shape.anchor_db - 0.0).abs() < 1e-9);
    assert!(shape.values_db.iter().all(|value| value.abs() < 1e-6));

    let shape = prepare_target_for_source(&tilt10, FS, REFERENCE_FREQ_HZ, TargetSource::Builtin)
        .expect("tilt10 target");
    assert_eq!(shape.id, "tilt10");
    assert_eq!(shape.sha256, tilt10.target_sha256());
    assert!((shape.anchor_db - -5.663233).abs() < 1e-3);
    // tilt10 形状：20 Hz 0 dB → 20 kHz −10 dB，报告里是减 anchor 后的相对值。
    let first = shape.values_db[0];
    let last = *shape.values_db.last().expect("values");
    assert!(first > last, "tilt10 应下降：{first} > {last}");
    assert!(
        (first - -shape.anchor_db).abs() < 1e-6,
        "20 Hz 相对值应为 −anchor，实际 {first}"
    );
    assert!(
        (last - (-10.0 - shape.anchor_db)).abs() < 1e-3,
        "20 kHz 相对值应 ≈ −10 − anchor，实际 {last}"
    );

    // 未知来源（自定义 sha256）仍走老门：E_FIT_TARGET，不是新码、也不降级。
    let custom = legal_user_curve();
    assert_ne!(custom.target_sha256(), flat.target_sha256());
    assert_ne!(custom.target_sha256(), tilt10.target_sha256());
    let error = expect_shape_error(
        prepare_target(&custom, FS, REFERENCE_FREQ_HZ),
        "F-15 老门仍拒收",
    );
    assert_eq!(error.code(), E_FIT_TARGET);
    assert!(error.message.contains("flat/tilt10"), "{}", error.message);

    // 新码与老码互不混用。
    assert_eq!(E_FIT_TARGET, "E_FIT_TARGET");
    assert_eq!(E_TARGET_CURVE_INVALID, "E_TARGET_CURVE_INVALID");
}

// ---------------------------------------------------------------------------
// 5) 防漂移：用户曲线 boost 上限 == producer 硬帽（单一真源）
// ---------------------------------------------------------------------------

#[test]
fn t99_user_curve_boost_cap_is_single_source_of_truth() {
    // 校验门放行的最大 boost 必须正好等于 producer 的 D7 硬帽：否则"校验通过 → 进 producer
    // 被 clamp 到 +3 dB 执行"就是静默修正用户曲线。将来改硬帽而忘改门，这条立刻红。
    //
    // 全是不变式比较（两侧都是 const），用 const 块让它在**编译期**就红，
    // 也让 clippy::assertions_on_constants 满意。
    const {
        assert!(USER_CURVE_MAX_BOOST_DB == MAX_BOOST_CAP_DB);
        // 目标 FIR 正增益硬上限不得比 PEQ 帽更小，否则同一曲线在 FIR 段又被悄悄降一次。
        assert!(TARGET_FIR_MAX_POSITIVE_DB >= USER_CURVE_MAX_BOOST_DB);
        // 单段 producer 帽同样不得更小。
        assert!(D7_SINGLE_BOOST_CAP_DB >= USER_CURVE_MAX_BOOST_DB);
    }
}

// ---------------------------------------------------------------------------
// 6) 允许的最大 boost 曲线：拟合后不会触到 producer clamp（无静默修正）
// ---------------------------------------------------------------------------

#[test]
fn t99_user_curve_at_max_boost_never_hits_producer_clamp() {
    let cap = USER_CURVE_MAX_BOOST_DB;
    // 一条"用满上限"的用户曲线：20–300 Hz 抬到 cap，1 kHz 起归零（log-f 过渡）。
    let points: Vec<(f64, f64)> = decade_grid(61, 20.0, 20_000.0)
        .into_iter()
        .map(|freq| {
            let db = if freq <= 300.0 {
                cap
            } else if freq >= 1_000.0 {
                0.0
            } else {
                cap * (1_000.0f64 / freq).ln() / (1_000.0f64 / 300.0).ln()
            };
            (freq, db)
        })
        .collect();
    let curve = import(&points, "hold");

    // 边界通过：最大 boost 就是 cap（只有 > cap + 1e-9 才拒）。
    let shape = prepare_target_for_source(&curve, FS, REFERENCE_FREQ_HZ, TargetSource::UserCurve)
        .expect("上限曲线应通过校验");
    assert_eq!(shape.id, USER_CURVE_TARGET_ID);
    let shape_max = shape
        .values_db
        .iter()
        .copied()
        .fold(f64::NEG_INFINITY, f64::max);
    assert!(
        (cap - shape_max).abs() < 0.01,
        "形状最大 boost {shape_max} 应等于上限 {cap}"
    );

    // producer 侧：cap 全量传递，validate 不产生"按 +3 dB 执行"的 clamp 警告。
    let options = PeqFitOptions {
        boost_cap_db: cap,
        target_fir: TargetFirOptions {
            allow_positive_db: cap,
            taps: 255,
            ..TargetFirOptions::default()
        },
        require_design_quality: false,
        require_t6_minimums: false,
        ..PeqFitOptions::default()
    };
    let warnings = options.validate(FS).expect("options");
    assert!(
        !warnings.iter().any(|line| line.contains("超过 D7")),
        "cap 正好等于硬帽时不得触发 clamp 警告：{warnings:?}"
    );
    assert_eq!(options.effective_boost_cap_db(), cap);
    assert_eq!(options.effective_fir_positive_cap_db(), cap);

    let plan = plan();
    let output = run_fit_with_options(&plan, &curve, TargetSource::UserCurve, options)
        .expect("上限曲线 fit 应成功");
    // 报告原样回写 cap（没有降到更小值），也没有"按 +3 dB 执行"字符串。
    assert_eq!(output.report.options.boost_cap_db, cap);
    assert_eq!(output.report.options.target_fir_allow_positive_db, cap);
    assert!(
        !output
            .report
            .warnings
            .iter()
            .any(|line| line.contains("超过 D7")),
        "拟合报告不应出现 clamp 警告：{:?}",
        output.report.warnings
    );
    assert!(output.report.checks.all_boost_limits_pass);
    for channel in &output.report.channels {
        assert_eq!(channel.boost_cap_db, cap, "通道 {}", channel.name);
        assert!(
            channel.single_filter_max_boost_db <= D7_SINGLE_BOOST_CAP_DB + 1e-9,
            "通道 {} 单段 boost {} 越界",
            channel.name,
            channel.single_filter_max_boost_db
        );
        assert!(
            channel.filter_positive_sum_db <= cap + 1e-9,
            "通道 {} 正向总和 {} > cap",
            channel.name,
            channel.filter_positive_sum_db
        );
        assert!(
            channel.target_fir_positive_max_db <= TARGET_FIR_MAX_POSITIVE_DB + 1e-9,
            "通道 {} 目标 FIR 正增益 {} 越界",
            channel.name,
            channel.target_fir_positive_max_db
        );
    }
}
