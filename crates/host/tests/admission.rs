//! 准入测试：预算估算、超限 fail-closed、内部不自洽拒绝。

use khaen_core::plan::{
    ContentSection, CrossoverFilter, CrossoverSection, Fold, MatrixSection, PeqSection, Plan,
    ProtectionEntry, ProtectionSection, RoutingSection,
};
use khaen_host::admission::{admit, AdmissionLimits};

fn base_plan() -> Plan {
    Plan {
        post_fir: None,
        block_size: 128,
        sample_rate: 96_000,
        content: Some(ContentSection {
            in_channels: 2,
            out_lanes: 2,
            folds: vec![
                Fold {
                    src: 0,
                    dst: 0,
                    gain: 1.0,
                    filter: None,
                },
                Fold {
                    src: 1,
                    dst: 1,
                    gain: 1.0,
                    filter: None,
                },
            ],
        }),
        crossover: Some(CrossoverSection {
            lanes: 2,
            filters: vec![
                CrossoverFilter::fir(0, vec![0.5, 0.5]),
                CrossoverFilter::fir(1, vec![0.5, 0.5]),
            ],
        }),
        // 低速率矩阵必须是 lane 对角的：F>1 时跨 lane 耦合会被新的 admission 拒绝
        // （见 matrix_low_rate_coupling：低速率域带限 ~0.45×输入速率，混进来的高频会被静默删除）。
        matrix: Some(MatrixSection {
            bands: Vec::new(),
            rows: 2,
            cols: 2,
            decimation: 8,
            interpolation: 8,
            taps: 4,
            coeffs: {
                let mut coeffs = vec![0.0f32; 16];
                // 对角格：单位冲激；非对角格：全零。
                // 格子起始下标 = (row * cols + col) * taps。
                coeffs[0] = 1.0;
                coeffs[12] = 1.0;
                coeffs
            },
        }),
        protection: Some(ProtectionSection {
            lanes: 2,
            entries: vec![ProtectionEntry {
                lane: 0,
                delay: 12,
                polarity: 1,
                gain_db: 0.0,
                peq: vec![PeqSection {
                    b0: 1.0,
                    b1: 0.0,
                    b2: 0.0,
                    a1: 0.0,
                    a2: 0.0,
                }],
            }],
        }),
        routing: Some(RoutingSection {
            dac_channels: 2,
            routes: vec![(0, 0), (1, 1)],
        }),
    }
}

fn codes(rejections: &[khaen_host::admission::Rejection]) -> Vec<&'static str> {
    rejections.iter().map(|rejection| rejection.code).collect()
}

#[test]
fn reasonable_plan_is_admitted_with_budget() {
    let admission = admit(&base_plan(), &AdmissionLimits::default());
    assert!(admission.accepted, "{}", admission.summary());
    assert!(admission.rejections.is_empty());

    let budget = &admission.budget;
    assert_eq!(budget.matrix_cells, 4);
    assert_eq!(budget.matrix_taps_per_cell, 4);
    // 分频 4 + 矩阵 16 + PEQ 5 = 25
    assert_eq!(budget.coefficients, 25);
    assert_eq!(budget.lanes, 2);
    assert_eq!(budget.dac_channels, 2);
    // 分频 GD 0 + 矩阵 127 + 保护延迟 12 = 139
    //
    // 矩阵 127 = 抽取器群延迟 63.5（长度 16×8=128）
    //          + 主抽头位置 × F = 0×8（对角 δ 落在 tap 0：是直通，不是延迟）
    //          + 插值器群延迟 63.5。
    //
    // 旧公式用 `(taps−1)/2 × F = 1.5×8 = 12` 的"系数居中"假设，给这条 tap 0 的 δ 凭空加了
    // 12 样本延迟（报 151）。延迟口径统一到 `graph::matrix::latency_samples`（主抽头位置）后
    // 与冲激实测一致：127。
    assert_eq!(budget.latency_samples, 139);
    assert!(budget.state_samples > 0);
    assert!(budget.memory_bytes > budget.plan_bytes);
}

#[test]
fn coefficient_budget_is_enforced() {
    let limits = AdmissionLimits {
        max_coefficients: 10,
        ..AdmissionLimits::default()
    };
    let admission = admit(&base_plan(), &limits);
    assert!(!admission.accepted);
    assert!(codes(&admission.rejections).contains(&"coefficients"));
}

#[test]
fn latency_budget_is_enforced() {
    let limits = AdmissionLimits {
        max_latency_samples: 8,
        ..AdmissionLimits::default()
    };
    let admission = admit(&base_plan(), &limits);
    assert!(!admission.accepted);
    let latency = admission
        .rejections
        .iter()
        .find(|rejection| rejection.code == "latency")
        .expect("latency rejection");
    assert!(latency.detail.contains("139"), "{}", latency.detail);
}

#[test]
fn plan_bytes_budget_is_enforced() {
    let limits = AdmissionLimits {
        max_plan_bytes: 16,
        ..AdmissionLimits::default()
    };
    let admission = admit(&base_plan(), &limits);
    assert!(!admission.accepted);
    assert!(codes(&admission.rejections).contains(&"plan_bytes"));
}

#[test]
fn missing_matrix_is_rejected() {
    let mut plan = base_plan();
    plan.matrix = None;
    let admission = admit(&plan, &AdmissionLimits::default());
    assert!(!admission.accepted);
    assert!(codes(&admission.rejections).contains(&"missing_matrix"));
}

#[test]
fn inconsistent_matrix_is_rejected() {
    let mut plan = base_plan();
    if let Some(matrix) = &mut plan.matrix {
        matrix.coeffs.pop();
    }
    let admission = admit(&plan, &AdmissionLimits::default());
    assert!(!admission.accepted);
    let rejection = admission
        .rejections
        .iter()
        .find(|rejection| rejection.code == "matrix_coefficients")
        .expect("matrix coefficient rejection");
    assert!(rejection.detail.contains("15"));
}

#[test]
fn unsupported_sample_rate_is_rejected() {
    let mut plan = base_plan();
    plan.sample_rate = 44_100;
    let admission = admit(&plan, &AdmissionLimits::default());
    assert!(!admission.accepted);
    let rejection = admission
        .rejections
        .iter()
        .find(|rejection| rejection.code == "sample_rate")
        .expect("sample_rate rejection");
    assert!(rejection.detail.contains("48000"), "{}", rejection.detail);
    assert!(rejection.detail.contains("44100"), "{}", rejection.detail);
}

#[test]
fn over_abi_limit_plan_is_rejected_not_panicked() {
    // 手工构造 65536 个 fold（ABI 上限 65535）：准入必须给 plan_encoding rejection，
    // 而不是触发 panic 版 encode（decode/plan-builder 产物不会到这一步）。
    let mut plan = base_plan();
    let folds: Vec<Fold> = (0..65_536u32)
        .map(|index| Fold {
            src: (index % 2) as u16,
            dst: (index % 2) as u16,
            gain: 1.0,
            filter: None,
        })
        .collect();
    if let Some(content) = &mut plan.content {
        content.folds = folds;
    }
    let admission = admit(&plan, &AdmissionLimits::default());
    assert!(!admission.accepted);
    let rejection = admission
        .rejections
        .iter()
        .find(|rejection| rejection.code == "plan_encoding")
        .expect("plan_encoding rejection");
    assert!(rejection.detail.contains("65535"), "{}", rejection.detail);
}

#[test]
fn out_of_range_references_are_rejected() {
    let mut plan = base_plan();
    plan.content = Some(ContentSection {
        in_channels: 2,
        out_lanes: 2,
        folds: vec![Fold {
            src: 5,
            dst: 0,
            gain: 1.0,
            filter: None,
        }],
    });
    if let Some(routing) = &mut plan.routing {
        routing.routes.push((3, 0));
        routing.routes.push((0, 9));
    }
    let admission = admit(&plan, &AdmissionLimits::default());
    let found = codes(&admission.rejections);
    assert!(found.contains(&"content_fold_range"), "{found:?}");
    assert!(found.contains(&"routing_lane_range"), "{found:?}");
    assert!(found.contains(&"routing_dac_range"), "{found:?}");
}

#[test]
fn lane_and_dac_limits_are_enforced() {
    let limits = AdmissionLimits {
        max_lanes: 1,
        max_dac_channels: 1,
        ..AdmissionLimits::default()
    };
    let admission = admit(&base_plan(), &limits);
    let found = codes(&admission.rejections);
    assert!(found.contains(&"lanes"), "{found:?}");
    assert!(found.contains(&"dac_channels"), "{found:?}");
}

#[test]
fn zero_block_size_and_bad_polarity_are_rejected() {
    let mut plan = base_plan();
    plan.block_size = 0;
    if let Some(protection) = &mut plan.protection {
        protection.entries[0].polarity = 0;
    }
    let admission = admit(&plan, &AdmissionLimits::default());
    let found = codes(&admission.rejections);
    assert!(found.contains(&"block_size"), "{found:?}");
    assert!(found.contains(&"protection_polarity"), "{found:?}");
}
// ===========================================================================
// 低频带（MatrixSection.bands）准入
// ===========================================================================

fn plan_with_bands(bands: Vec<khaen_core::plan::MatrixBand>) -> Plan {
    let mut plan = base_plan();
    if let Some(matrix) = plan.matrix.as_mut() {
        matrix.bands = bands;
    }
    plan
}

fn valid_band(taps: u32, decimation: u8) -> khaen_core::plan::MatrixBand {
    khaen_core::plan::MatrixBand {
        decimation,
        interpolation: decimation,
        taps,
        coeffs: vec![0.0f32; 4 * taps as usize],
    }
}

#[test]
fn valid_band_is_admitted_and_does_not_trip_the_main_axis_coupling_rule() {
    // 主轴是 lane 对角的低速率矩阵；带里的跨 lane 系数**不应该**触发
    // matrix_low_rate_coupling —— 带本身就是「只承载低频」的显式声明。
    let mut band = valid_band(4, 8);
    band.coeffs[1] = 0.25; // 非对角格非零：主轴会因此被拒，带不会。
    let admission = admit(&plan_with_bands(vec![band]), &AdmissionLimits::default());
    assert!(
        !codes(&admission.rejections).contains(&"matrix_low_rate_coupling"),
        "低频带不应受主轴的低速率耦合限制: {:?}",
        codes(&admission.rejections)
    );
    assert!(
        admission.rejections.is_empty(),
        "合法低频带不应被拒: {:?}",
        codes(&admission.rejections)
    );
}

#[test]
fn band_coefficient_count_mismatch_is_rejected() {
    let mut band = valid_band(4, 8);
    band.coeffs.pop();
    let admission = admit(&plan_with_bands(vec![band]), &AdmissionLimits::default());
    assert!(codes(&admission.rejections).contains(&"matrix_band_coefficients"));
}

#[test]
fn band_taps_over_limit_are_rejected() {
    // 主轴 4 taps 放行；带 5 taps 越限（上限压到 4）。
    let mut band = valid_band(4, 8);
    band.taps = 5;
    band.coeffs = vec![0.0f32; 4 * 5];
    let limits = AdmissionLimits {
        max_matrix_taps_per_cell: 4,
        ..AdmissionLimits::default()
    };
    let admission = admit(&plan_with_bands(vec![band]), &limits);
    assert!(codes(&admission.rejections).contains(&"matrix_band_taps"));
}

#[test]
fn band_variable_ratio_is_rejected() {
    let mut band = valid_band(4, 8);
    band.interpolation = 16;
    let admission = admit(&plan_with_bands(vec![band]), &AdmissionLimits::default());
    assert!(codes(&admission.rejections).contains(&"matrix_band_rates"));
}

#[test]
fn too_many_bands_are_rejected() {
    let bands = (0..=khaen_host::admission::MAX_MATRIX_BANDS)
        .map(|_| valid_band(1, 1))
        .collect();
    let admission = admit(&plan_with_bands(bands), &AdmissionLimits::default());
    assert!(codes(&admission.rejections).contains(&"matrix_bands"));
}

#[test]
fn iir_group_delay_peak_is_included_in_admission_budget() {
    // 旧建模把 IIR 分频延迟记 0，只加矩阵主抽头/重采样群延迟与保护延迟。
    // 二阶低通会让电峰明显后移：准入必须采用整图单位脉冲实测峰，并按该峰执行总预算门。
    let mut plan = base_plan();
    plan.crossover.as_mut().unwrap().filters = vec![
        // y[n] = 0.02*x[n] + 0.98*y[n-1] = 0.02*x[n] + 0.98*x[n-1] + ...
        // 一阶低通嵌入二阶 biquad（b2=a2=0），直流增益 1，稳定极点 0.98。
        CrossoverFilter::iir(
            0,
            vec![PeqSection {
                b0: 0.02,
                b1: 0.0,
                b2: 0.0,
                a1: -0.98,
                a2: 0.0,
            }],
            false,
        ),
        CrossoverFilter::fir(1, vec![0.5, 0.5]),
    ];
    let options = khaen_host::ElectricalLatencyOptions::default();
    let report = khaen_host::measure_exported_plan_electrical_latency(&plan, &options)
        .expect("electrical report");
    let observed = report
        .observed_max_peak_index
        .expect("active electrical peak");
    assert!(
        observed as u64 > 139,
        "二阶 IIR 后移应超过旧建模总预算 139，实测 {observed}"
    );
    assert!(report.passed_budget, "{:?}", report.violations);
    assert!(report.admission_latency_covers_observed_peaks);
    assert_eq!(report.admission_latency_samples, observed as u64);

    let admitted = admit(&plan, &AdmissionLimits::default());
    assert!(admitted.accepted, "{}", admitted.summary());
    assert_eq!(admitted.budget.latency_samples, observed as u64);

    let too_tight = AdmissionLimits {
        max_latency_samples: observed as u64 - 1,
        ..AdmissionLimits::default()
    };
    let rejected = admit(&plan, &too_tight);
    assert!(!rejected.accepted);
    assert!(codes(&rejected.rejections).contains(&"latency"));
}

#[test]
fn unverified_finite_horizon_is_rejected_not_assumed_quiet() {
    // 已知较短的有限响应会自适应延长实测窗口；但保护延迟把响应推到硬上限之外时，
    // 不能因为未检查区看起来静音就把旧建模值当作完整上界，也不能无界分配内存。
    let mut plan = base_plan();
    plan.protection.as_mut().unwrap().entries[0].delay = 200_000;
    let limits = AdmissionLimits::default();
    let rejected = admit(&plan, &limits);
    assert!(!rejected.accepted);
    assert!(
        codes(&rejected.rejections).contains(&"latency_horizon_unverified"),
        "{:?}",
        rejected.rejections
    );
    assert!(codes(&rejected.rejections).contains(&"latency"));
}

#[test]
fn active_iir_tail_at_window_end_is_rejected() {
    // 一阶低通 y[n]=0.02*x[n]+0.9999*y[n-1]：单位脉冲峰在首样本，但第32768帧仍有
    // 约 7.5e-4 的尾，远高于测量底 1e-7；尾部没结束就不能报告完整上界。
    let mut plan = base_plan();
    plan.crossover.as_mut().unwrap().filters = vec![
        CrossoverFilter::iir(
            0,
            vec![PeqSection {
                b0: 0.02,
                b1: 0.0,
                b2: 0.0,
                a1: -0.9999,
                a2: 0.0,
            }],
            false,
        ),
        CrossoverFilter::fir(1, vec![0.5, 0.5]),
    ];
    let limits = AdmissionLimits::default();
    let rejected = admit(&plan, &limits);
    assert!(!rejected.accepted);
    assert!(
        codes(&rejected.rejections).contains(&"latency_tail_active"),
        "{:?}",
        rejected.rejections
    );
}

#[test]
fn nonfinite_electrical_output_is_rejected_in_admission() {
    // 各系数/增益单独看都是有限 f32，但单位脉冲乘积极溢出为 inf；不能把该输出当成已测到有限峰。
    let mut plan = base_plan();
    plan.content.as_mut().unwrap().folds[0].gain = f32::MAX;
    plan.crossover.as_mut().unwrap().filters[0] = CrossoverFilter::fir(0, vec![2.0, 2.0]);
    let rejected = admit(&plan, &AdmissionLimits::default());
    assert!(
        codes(&rejected.rejections).contains(&"latency_nonfinite"),
        "{:?}",
        rejected.rejections
    );
}

#[test]
fn long_finite_response_extends_measurement_window_within_cap() {
    // 保护纯延迟把有限响应推到默认32768帧之外、但仍在硬上限131072内：准入应扩展实测窗口并取得真实峰，
    // 而不是把默认窗口末尾当成响应已结束；再用真实图独立测量确认晚峰与预算一致。
    let mut plan = base_plan();
    plan.protection.as_mut().unwrap().entries[0].delay = 40_000;
    let limits = AdmissionLimits {
        max_latency_samples: 100_000,
        ..AdmissionLimits::default()
    };
    let admitted = admit(&plan, &limits);
    assert!(admitted.accepted, "{}", admitted.summary());
    assert!(
        admitted.budget.latency_samples > 32_768,
        "必须由延长后的实测看到晚于默认窗口的响应，实际预算 {}",
        admitted.budget.latency_samples
    );
    // 报告也必须尊重调用方显式批准的准入上限，并为已知有限晚响应扩窗；再用已准入的真实图在
    // 65536帧上独立测量，确认晚峰确实晚于默认窗口而非仅建模值变大。
    let options = khaen_host::ElectricalLatencyOptions {
        admission_limits: limits.clone(),
        ..Default::default()
    };
    let report = khaen_host::measure_exported_plan_electrical_latency(&plan, &options)
        .expect("report with explicit admission budget");
    assert_eq!(report.requested_impulse_frames, 32_768);
    assert_eq!(report.impulse_frames, 40_448);
    assert!(report.auto_expanded_impulse_frames);
    assert_eq!(report.admission_max_latency_samples, 100_000);
    assert_eq!(
        report.admission_latency_samples,
        admitted.budget.latency_samples
    );
    assert!(report.passed_budget, "{:?}", report.violations);

    let report_only_tighter = khaen_host::measure_exported_plan_electrical_latency(
        &plan,
        &khaen_host::ElectricalLatencyOptions {
            max_delay_samples: Some(admitted.budget.latency_samples - 1),
            ..options.clone()
        },
    )
    .expect("report computes violations instead of refusing compile");
    assert!(!report_only_tighter.passed_budget);
    assert!(report_only_tighter
        .violations
        .iter()
        .any(|v| v.contains("超过预算")));

    let no_expand = khaen_host::measure_exported_plan_electrical_latency(
        &plan,
        &khaen_host::ElectricalLatencyOptions {
            auto_expand_impulse_frames: false,
            ..options
        },
    )
    .expect_err("fixed default window must not silently omit a finite late peak");
    assert!(
        no_expand.to_string().contains("实测窗口不足"),
        "{no_expand}"
    );

    use khaen_host::{EngineConfig, PlanGraph, Processor};
    let cfg = EngineConfig {
        block_frames: plan.block_size as usize,
        sample_rate: plan.sample_rate,
        input_channels: 2,
        output_channels: 2,
    };
    let mut graph = PlanGraph::compile(&plan, &cfg, &limits).expect("compile extended graph");
    let frames = 65_536usize;
    let mut input = vec![0.0f32; frames * 2];
    input[0] = 1.0;
    let mut output = vec![0.0f32; frames * 2];
    graph.process(&input, &mut output);
    // 与报告/准入一致：严格大于才替换，平分峰取最早位置（此例平台峰可能跨相邻样本）。
    let mut observed = 0usize;
    let mut peak_abs = 0.0f32;
    for sample in 0..frames {
        let magnitude = output[sample * 2].abs();
        if magnitude > peak_abs {
            peak_abs = magnitude;
            observed = sample;
        }
    }
    assert!(observed > 32_768, "晚峰应在默认窗口之外，实际 {observed}");
    assert_eq!(
        report.observed_max_peak_index,
        Some(observed),
        "报告必须在扩窗后的真实电输出中看到同一个晚峰"
    );
    assert_eq!(report.admission_latency_samples, observed as u64);
    assert_eq!(admitted.budget.latency_samples, observed as u64);
}
