//! 锁定"哪些 plan 段必须显式、哪些可省"这条引擎契约。
//!
//! 背景（2026-12-09 三方对齐）：daemon 决策"cells 是唯一真相、无 cell = 无路由"时，
//! 若把 content/routing 省掉，引擎会回落 identity（隐式路由/隐式出声）；
//! 而 matrix 更严格——admission 直接拒绝缺省。本文件把三条事实钉成测试：
//! 1. 缺 matrix → admission 以 `missing_matrix` 拒绝；
//! 2. content.folds / routing.routes 显式给空 → 允许（表达"无路由"的正确写法）；
//! 3. crossover 的 taps==1 && coeffs[0]==1.0 折叠为直通，不产生延迟。

use khaen_core::plan::{
    ContentSection, CrossoverFilter, CrossoverSection, MatrixSection, Plan, ProtectionEntry,
    ProtectionSection, RoutingSection,
};

const FS: u32 = 48_000;
const BLOCK: u32 = 128;
const LANES: u16 = 22;
const IN_CH: u16 = 2;

fn identity_matrix() -> MatrixSection {
    let lanes = LANES as usize;
    let mut coeffs = vec![0.0f32; lanes * lanes];
    for i in 0..lanes {
        coeffs[i * lanes + i] = 1.0;
    }
    MatrixSection {
        bands: Vec::new(),
        rows: LANES,
        cols: LANES,
        decimation: 1,
        interpolation: 1,
        taps: 1,
        coeffs,
    }
}

fn base_plan() -> Plan {
    Plan {
        post_fir: None,
        block_size: BLOCK,
        sample_rate: FS,
        content: Some(ContentSection {
            in_channels: IN_CH,
            out_lanes: LANES,
            folds: Vec::new(),
        }),
        crossover: None,
        matrix: Some(identity_matrix()),
        protection: None,
        routing: Some(RoutingSection {
            dac_channels: LANES,
            routes: Vec::new(),
        }),
    }
}

fn rejection_codes(plan: &Plan) -> Vec<String> {
    let admission = khaen_host::admission::admit(plan, &Default::default());
    admission
        .rejections
        .iter()
        .map(|r| r.code.to_string())
        .collect()
}

#[test]
fn missing_matrix_is_rejected() {
    let mut plan = base_plan();
    plan.matrix = None;
    let codes = rejection_codes(&plan);
    assert!(
        codes.iter().any(|c| c == "missing_matrix"),
        "缺 matrix 必须被拒；实际 rejections = {codes:?}"
    );
}

#[test]
fn explicit_empty_content_and_routing_are_accepted() {
    let plan = base_plan();
    let admission = khaen_host::admission::admit(&plan, &Default::default());
    assert!(
        admission.accepted,
        "显式空 folds/routes 应当被接受：{}",
        admission.summary()
    );
    // 空 folds 表示"每个 lane 都没有来源"，即无路由、输出静音。
    assert_eq!(admission.budget.lanes, LANES);
}

#[test]
fn identity_crossover_filter_costs_no_latency() {
    let mut plan = base_plan();
    plan.crossover = Some(CrossoverSection {
        lanes: LANES,
        filters: vec![CrossoverFilter::fir(3, vec![1.0])],
    });
    let admission = khaen_host::admission::admit(&plan, &Default::default());
    assert!(admission.accepted, "{}", admission.summary());
    // taps==1 且 coeffs[0]==1.0 → (1-1)/2 = 0，无延迟。
    assert_eq!(admission.budget.latency_samples, 0);
}

#[test]
fn polarity_zero_is_rejected_not_normalized() {
    // 极性只允许 +1/-1；0 必须被拒，不允许"静默纠正成 +1"。
    let mut plan = base_plan();
    plan.protection = Some(ProtectionSection {
        lanes: LANES,
        entries: vec![ProtectionEntry {
            lane: 0,
            delay: 0,
            polarity: 0,
            gain_db: 0.0,
            peq: Vec::new(),
        }],
    });
    let codes = rejection_codes(&plan);
    assert!(
        codes.iter().any(|c| c == "protection_polarity"),
        "polarity=0 必须被 protection_polarity 拒绝；实际 rejections = {codes:?}"
    );
}
