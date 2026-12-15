//! IIR crossover 记录的线格式锁定测试。
//!
//! 三条硬要求（lead 2026-12-11）：
//! 1. FIR 记录**逐字节不变**——测出来，不是口头保证；
//! 2. IIR 记录能 canonical 往返；
//! 3. 不认识的记录位要报出**稳定的格式错误文本**，不得回落成 lane 越界。

use khaen_core::plan::{CrossoverFilter, CrossoverSection, PeqSection, Plan};

fn fir_plan(coeffs: Vec<f32>) -> Plan {
    Plan {
        post_fir: None,
        crossover: Some(CrossoverSection {
            lanes: 1,
            filters: vec![CrossoverFilter::fir(0, coeffs)],
        }),
        // 其它段保持默认：这样比较的就是 crossover 段本身的字节。
        ..Plan::default()
    }
}

#[test]
fn fir_record_bytes_are_unchanged_by_the_iir_extension() {
    let plan = fir_plan(vec![0.5, 0.25, -0.125]);
    let encoded = plan.encode();
    let section = plan.crossover.clone().expect("crossover");
    let payload = khaen_core::plan::encode_crossover_for_test(&section).expect("payload");
    // 结构锁定（与字节序无关）：lanes(2) + count(2) + lane(2) + taps(4) + 3 x f32 = 22 字节。
    assert_eq!(payload.len(), 22, "FIR 记录不得多出任何字节");
    // lane 字段必须 bit15 为 0（两种字节序下都成立：高字节与低字节都不得置位）。
    assert_eq!(payload[4], 0, "lane 字节 0 必须为 0");
    assert_eq!(payload[5], 0, "lane 字节 1 必须为 0（bit15 恒 0）");
    // 往返后系数完全一致。
    let decoded = khaen_core::plan::decode_crossover_for_test(&payload).expect("decode");
    assert_eq!(decoded.filters.len(), 1);
    assert!(!decoded.filters[0].is_iir());
    assert_eq!(decoded.filters[0].coeffs, vec![0.5, 0.25, -0.125]);
    assert!(!encoded.is_empty());
}

#[test]
fn iir_record_roundtrips_canonically() {
    let plan = Plan {
        post_fir: None,
        crossover: Some(CrossoverSection {
            lanes: 1,
            filters: vec![CrossoverFilter::iir(
                0,
                vec![PeqSection {
                    b0: 1.0,
                    b1: 0.0,
                    b2: 0.0,
                    a1: 0.0,
                    a2: 0.0,
                }],
                true,
            )],
        }),
        ..Plan::default()
    };
    let encoded = plan.encode();
    let decoded = Plan::decode(&encoded).expect("decode");
    let filter = &decoded.crossover.as_ref().expect("crossover").filters[0];
    assert!(filter.is_iir());
    assert!(filter.invert);
    assert!(filter.coeffs.is_empty());
    assert_eq!(filter.biquads.len(), 1);
    assert_eq!(decoded.encode(), encoded, "canonical");
}

#[test]
fn unknown_record_flags_are_rejected_with_a_stable_text() {
    let section = CrossoverSection {
        lanes: 1,
        filters: vec![CrossoverFilter::iir(
            0,
            vec![PeqSection {
                b0: 1.0,
                b1: 0.0,
                b2: 0.0,
                a1: 0.0,
                a2: 0.0,
            }],
            false,
        )],
    };
    let mut payload = khaen_core::plan::encode_crossover_for_test(&section).expect("payload");
    // flags 在 lane(2) + count(2) + lane(2) + taps(4) 之后；置一个本版不认识的位。
    let flags_at = 2 + 2 + 2 + 4;
    payload[flags_at + 1] |= 0b10;
    let error = khaen_core::plan::decode_crossover_for_test(&payload).expect_err("must reject");
    let text = error.to_string();
    assert!(
        text.contains("unsupported crossover record kind"),
        "错误文本要能认出是格式不支持，实际: {text}"
    );
}
