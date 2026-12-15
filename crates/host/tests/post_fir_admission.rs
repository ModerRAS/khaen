//! ABI v4 `post_fir` 的准入测试：结构校验、延迟预算与拒绝路径。

use khaen_core::plan::{
    ContentSection, Fold, LaneFir, MatrixSection, Plan, PostFirSection, RoutingSection,
};
use khaen_host::admission::{admit, AdmissionLimits, Rejection};

fn base_plan() -> Plan {
    Plan {
        post_fir: None,
        block_size: 128,
        sample_rate: 48_000,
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
        crossover: None,
        matrix: Some(MatrixSection {
            bands: Vec::new(),
            rows: 2,
            cols: 2,
            decimation: 1,
            interpolation: 1,
            taps: 1,
            coeffs: vec![1.0, 0.0, 0.0, 1.0],
        }),
        protection: None,
        routing: Some(RoutingSection {
            dac_channels: 2,
            routes: vec![(0, 0), (1, 1)],
        }),
    }
}

/// 冲激峰在 `peak` 的测试 FIR（长度 `taps`，峰唯一最大）。
fn wave(peak: usize, taps: usize) -> Vec<f32> {
    let mut coeffs = vec![0.0f32; taps];
    if peak > 0 {
        coeffs[peak - 1] = 0.25;
    }
    if peak < taps {
        coeffs[peak] = 1.0;
    }
    if peak + 1 < taps {
        coeffs[peak + 1] = 0.2;
    }
    coeffs
}

fn post_fir(latency_samples: u32, entries: Vec<(u16, Vec<f32>)>) -> PostFirSection {
    PostFirSection {
        lanes: 2,
        latency_samples,
        entries: entries
            .into_iter()
            .map(|(lane, coeffs)| LaneFir {
                lane,
                phase_family: 0,
                coeffs,
            })
            .collect(),
    }
}

fn v4_plan(section: PostFirSection) -> Plan {
    Plan {
        post_fir: Some(section),
        ..base_plan()
    }
}

fn rejection_codes(rejections: &[Rejection]) -> Vec<&'static str> {
    rejections.iter().map(|rejection| rejection.code).collect()
}

#[test]
fn valid_post_fir_is_admitted_and_counted_in_budget() {
    let plan = v4_plan(post_fir(4, vec![(0, wave(4, 9)), (1, wave(4, 8))]));
    let admission = admit(&plan, &AdmissionLimits::default());
    assert!(admission.accepted, "{}", admission.summary());
    let budget = &admission.budget;
    // 矩阵 2x2x1 = 4；post_fir 9 + 8 = 17；合计 21。
    assert_eq!(budget.coefficients, 21);
    assert_eq!(budget.convolution_taps, 21);
    // post_fir 状态：每 lane taps-1 = 8 + 7 = 15（matrix 全速率 identity 状态为 0）。
    assert_eq!(budget.state_samples, 15);
    // 矩阵全速率 identity 延迟 0；post_fir 峰 = 声明 D = 4。
    assert_eq!(budget.latency_samples, 4);
}

#[test]
fn declared_latency_is_a_lower_bound_and_budget_uses_worst_peak() {
    // lane 1 的峰晚于声明 D（T403 实测 budget +1..2、低频/超低 +68..123 同型）：接受，
    // 延迟预算按最晚峰 8 计；声明 D 只是对齐目标。
    let plan = v4_plan(post_fir(4, vec![(0, wave(4, 9)), (1, wave(8, 12))]));
    let admission = admit(&plan, &AdmissionLimits::default());
    assert!(admission.accepted, "{}", admission.summary());
    assert_eq!(admission.budget.latency_samples, 8);

    // 声明 D=0（仅要求不早于 0）：峰 4 / 8 都合法，预算按最晚峰 8 计。
    let plan = v4_plan(post_fir(0, vec![(0, wave(4, 9)), (1, wave(8, 12))]));
    let admission = admit(&plan, &AdmissionLimits::default());
    assert!(admission.accepted, "{}", admission.summary());
    assert_eq!(admission.budget.latency_samples, 8);
}

#[test]
fn lane_peaking_earlier_than_declared_latency_is_rejected() {
    // 典型误用：D=4 却给 lane1 taps=[1.0]（峰在 0）；该 lane 会比声明早到，造成错位。
    let plan = v4_plan(post_fir(4, vec![(0, wave(4, 9)), (1, vec![1.0])]));
    let admission = admit(&plan, &AdmissionLimits::default());
    assert!(!admission.accepted);
    let codes = rejection_codes(&admission.rejections);
    assert!(codes.contains(&"post_fir_latency"), "{codes:?}");
    // D=0 时 taps=[1.0] 恒等 lane 合法。
    let plan = v4_plan(post_fir(0, vec![(0, vec![1.0]), (1, wave(0, 3))]));
    let admission = admit(&plan, &AdmissionLimits::default());
    assert!(admission.accepted, "{}", admission.summary());
    assert_eq!(admission.budget.latency_samples, 0);
}

#[test]
fn missing_and_duplicate_lanes_are_rejected() {
    let plan = v4_plan(post_fir(4, vec![(0, wave(4, 9))]));
    let admission = admit(&plan, &AdmissionLimits::default());
    let codes = rejection_codes(&admission.rejections);
    assert!(codes.contains(&"post_fir_missing_lane"), "{codes:?}");

    let plan = v4_plan(post_fir(4, vec![(0, wave(4, 9)), (0, wave(4, 9))]));
    let admission = admit(&plan, &AdmissionLimits::default());
    let codes = rejection_codes(&admission.rejections);
    assert!(codes.contains(&"post_fir_duplicate_lane"), "{codes:?}");
    assert!(codes.contains(&"post_fir_missing_lane"), "{codes:?}");
}

#[test]
fn lane_range_and_lane_count_must_match_matrix_rows() {
    let mut section = post_fir(4, vec![(0, wave(4, 9)), (1, wave(4, 9))]);
    section.entries.push(LaneFir {
        lane: 2,
        phase_family: 0,
        coeffs: wave(4, 9),
    });
    let admission = admit(&v4_plan(section), &AdmissionLimits::default());
    assert!(rejection_codes(&admission.rejections).contains(&"post_fir_lane_range"));

    let mut section = post_fir(4, vec![(0, wave(4, 9)), (1, wave(4, 9))]);
    section.lanes = 3;
    let admission = admit(&v4_plan(section), &AdmissionLimits::default());
    assert!(rejection_codes(&admission.rejections).contains(&"post_fir_lanes"));
    assert!(rejection_codes(&admission.rejections).contains(&"post_fir_missing_lane"));
}

#[test]
fn taps_coefficients_and_phase_family_are_validated() {
    // 空 FIR。
    let plan = v4_plan(post_fir(0, vec![(0, Vec::new()), (1, vec![1.0])]));
    let admission = admit(&plan, &AdmissionLimits::default());
    assert!(rejection_codes(&admission.rejections).contains(&"post_fir_taps"));

    // 超过 4096 taps：plan_encoding 与 post_fir_taps 都应点名（不 panic）。
    let plan = v4_plan(post_fir(0, vec![(0, vec![1.0; 4097]), (1, vec![1.0])]));
    let admission = admit(&plan, &AdmissionLimits::default());
    let codes = rejection_codes(&admission.rejections);
    assert!(codes.contains(&"post_fir_taps"), "{codes:?}");
    assert!(codes.contains(&"plan_encoding"), "{codes:?}");

    // 非有限系数。
    let mut bad = wave(4, 9);
    bad[2] = f32::NAN;
    let plan = v4_plan(post_fir(4, vec![(0, bad), (1, wave(4, 9))]));
    let admission = admit(&plan, &AdmissionLimits::default());
    assert!(rejection_codes(&admission.rejections).contains(&"post_fir_coeff"));

    // phase_family 只允许 0..=3。
    let mut section = post_fir(4, vec![(0, wave(4, 9)), (1, wave(4, 9))]);
    section.entries[0].phase_family = 4;
    let admission = admit(&v4_plan(section), &AdmissionLimits::default());
    assert!(rejection_codes(&admission.rejections).contains(&"post_fir_phase_family"));
}

#[test]
fn post_fir_requires_matrix_and_respects_latency_budget() {
    let mut plan = v4_plan(post_fir(4, vec![(0, wave(4, 9)), (1, wave(4, 9))]));
    plan.matrix = None;
    let admission = admit(&plan, &AdmissionLimits::default());
    let codes = rejection_codes(&admission.rejections);
    assert!(codes.contains(&"post_fir_requires_matrix"), "{codes:?}");
    assert!(codes.contains(&"missing_matrix"), "{codes:?}");

    // 延迟预算：post_fir 峰 8 超过 max_latency_samples=6 → 拒绝。
    let plan = v4_plan(post_fir(4, vec![(0, wave(4, 9)), (1, wave(8, 12))]));
    let limits = AdmissionLimits {
        max_latency_samples: 6,
        ..AdmissionLimits::default()
    };
    let admission = admit(&plan, &limits);
    let codes = rejection_codes(&admission.rejections);
    assert!(codes.contains(&"latency"), "{codes:?}");
    assert_eq!(admission.budget.latency_samples, 8);
}

#[test]
fn v3_plan_without_post_fir_is_unchanged() {
    let plan = base_plan();
    let bytes = plan.encode();
    assert_eq!(u16::from_le_bytes([bytes[8], bytes[9]]), 3);
    let admission = admit(&plan, &AdmissionLimits::default());
    assert!(admission.accepted, "{}", admission.summary());
    assert_eq!(admission.budget.coefficients, 4);
    assert_eq!(admission.budget.latency_samples, 0);
    assert_eq!(admission.budget.state_samples, 0);
}
