//! ABI v4 `post_fir` 的组装、编码与 fail-closed 错误码测试。

use khaen_core::plan::{LaneFir, Plan, PostFirSection, ABI_VERSION_V4, GRAPH_ID_DOMAIN_V4};
use khaen_core::sha256::sha256_hex;
use khaen_host::admission::{admit, AdmissionLimits};
use khaen_host::graph::PlanGraph;
use khaen_host::{EngineConfig, Processor};
use khaen_plan_builder::{
    BuildStage, PlanBuildErrorCode, PlanBuilder, PlanConfig, MAX_POST_FIR_TAPS,
};

const BLOCK_SIZE: u32 = 128;
const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: u16 = 2;

fn config() -> PlanConfig {
    PlanConfig::new(BLOCK_SIZE, SAMPLE_RATE, CHANNELS)
}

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

fn section(latency_samples: u32, entries: Vec<(u16, Vec<f32>)>) -> PostFirSection {
    PostFirSection {
        lanes: CHANNELS,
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

fn builder_with(section: PostFirSection) -> PlanBuilder {
    PlanBuilder::identity(config()).set_post_fir(section)
}

fn error_code(builder: PlanBuilder) -> (PlanBuildErrorCode, BuildStage) {
    let error = builder.build().expect_err("build must fail");
    (error.code(), error.stage())
}

#[test]
fn built_post_fir_plan_encodes_as_abi_v4_and_roundtrips() {
    let builder = builder_with(section(8, vec![(0, wave(8, 16)), (1, wave(8, 16))]));
    let plan = builder.build().expect("build");
    assert_eq!(plan.post_fir.as_ref().unwrap().latency_samples, 8);
    assert_eq!(plan.post_fir.as_ref().unwrap().entries.len(), 2);
    let bytes = plan.encode();
    assert_eq!(u16::from_le_bytes([bytes[8], bytes[9]]), ABI_VERSION_V4);
    assert_eq!(u16::from_le_bytes([bytes[10], bytes[11]]), 6);
    let end = bytes.len() - 36;
    let mut input = Vec::with_capacity(GRAPH_ID_DOMAIN_V4.len() + end);
    input.extend_from_slice(GRAPH_ID_DOMAIN_V4);
    input.extend_from_slice(&bytes[..end]);
    assert_eq!(plan.graph_id_hex(), sha256_hex(&input));
    let decoded = Plan::decode(&bytes).expect("decode");
    assert_eq!(decoded, plan);
    assert_eq!(decoded.encode(), bytes);

    // 可被 host 准入与图编译；host 收到 v4 后冲激峰在 D=8。
    let admission = admit(&plan, &AdmissionLimits::default());
    assert!(admission.accepted, "{}", admission.summary());
    assert_eq!(admission.budget.latency_samples, 8);
    let engine = EngineConfig {
        block_frames: BLOCK_SIZE as usize,
        sample_rate: SAMPLE_RATE,
        input_channels: CHANNELS as usize,
        output_channels: CHANNELS as usize,
    };
    let mut graph =
        PlanGraph::compile(&plan, &engine, &AdmissionLimits::default()).expect("compile");
    assert_eq!(graph.estimated_latency_samples(), 8);
    let mut input = vec![0.0f32; BLOCK_SIZE as usize * 2];
    input[0] = 1.0;
    let mut output = vec![0.0f32; input.len()];
    graph.process(&input, &mut output);
    assert!(
        (output[8 * 2] - 1.0).abs() < 1e-5,
        "peak at 8: {}",
        output[8 * 2]
    );
}

#[test]
fn builder_without_post_fir_still_encodes_v3() {
    let plan = PlanBuilder::identity(config()).build().expect("build");
    assert!(plan.post_fir.is_none());
    let bytes = plan.encode();
    assert_eq!(u16::from_le_bytes([bytes[8], bytes[9]]), 3);
    assert_eq!(u16::from_le_bytes([bytes[10], bytes[11]]), 5);
}

#[test]
fn identity_post_fir_helper_is_a_zero_latency_v4_passthrough() {
    let plan = PlanBuilder::identity(config())
        .set_post_fir_identity(CHANNELS)
        .build()
        .expect("build");
    let post_fir = plan.post_fir.as_ref().expect("post_fir present");
    assert_eq!(post_fir.latency_samples, 0);
    assert_eq!(post_fir.entries.len(), 2);
    assert_eq!(post_fir.entries[0].coeffs, vec![1.0]);
    let bytes = plan.encode();
    assert_eq!(u16::from_le_bytes([bytes[8], bytes[9]]), ABI_VERSION_V4);
    let engine = EngineConfig {
        block_frames: BLOCK_SIZE as usize,
        sample_rate: SAMPLE_RATE,
        input_channels: CHANNELS as usize,
        output_channels: CHANNELS as usize,
    };
    let mut graph =
        PlanGraph::compile(&plan, &engine, &AdmissionLimits::default()).expect("compile");
    let input: Vec<f32> = (0..BLOCK_SIZE as usize * 2)
        .map(|i| (i as f32) * 0.01 - 0.5)
        .collect();
    let mut output = vec![0.0f32; input.len()];
    graph.process(&input, &mut output);
    assert_eq!(
        output, input,
        "D=0 [1.0] post_fir folds to bit-exact passthrough"
    );
}

#[test]
fn structural_errors_are_reported_with_stable_codes() {
    // lanes 与 matrix.rows 不一致。
    let mut bad = section(8, vec![(0, wave(8, 16)), (1, wave(8, 16))]);
    bad.lanes = 3;
    let (code, stage) = error_code(builder_with(bad));
    assert_eq!(code, PlanBuildErrorCode::LaneCountMismatch);
    assert_eq!(stage, BuildStage::PostFir);

    // 缺 lane。
    let (code, stage) = error_code(builder_with(section(8, vec![(0, wave(8, 16))])));
    assert_eq!(code, PlanBuildErrorCode::MissingPostFirLane);
    assert_eq!(stage, BuildStage::PostFir);

    // 重复 lane。
    let (code, _) = error_code(builder_with(section(
        8,
        vec![(0, wave(8, 16)), (0, wave(8, 16))],
    )));
    assert_eq!(code, PlanBuildErrorCode::DuplicatePostFirLane);

    // lane 越界（并缺 lane 1）。
    let (code, _) = error_code(builder_with(section(
        8,
        vec![(0, wave(8, 16)), (2, wave(8, 16))],
    )));
    assert_eq!(code, PlanBuildErrorCode::PostFirLaneOutOfRange);

    // 空 FIR。
    let (code, _) = error_code(builder_with(section(
        0,
        vec![(0, Vec::new()), (1, vec![1.0])],
    )));
    assert_eq!(code, PlanBuildErrorCode::EmptyPostFirFilter);

    // 超过 4096 taps。
    let long = vec![1.0f32; MAX_POST_FIR_TAPS + 1];
    let (code, _) = error_code(builder_with(section(0, vec![(0, long), (1, vec![1.0])])));
    assert_eq!(code, PlanBuildErrorCode::PostFirTapsTooLong);

    // 非有限系数。
    let mut bad = wave(8, 16);
    bad[3] = f32::INFINITY;
    let (code, _) = error_code(builder_with(section(8, vec![(0, bad), (1, wave(8, 16))])));
    assert_eq!(code, PlanBuildErrorCode::NonFiniteCoefficient);

    // phase_family 非法。
    let mut bad = section(8, vec![(0, wave(8, 16)), (1, wave(8, 16))]);
    bad.entries[0].phase_family = 4;
    let (code, _) = error_code(builder_with(bad));
    assert_eq!(code, PlanBuildErrorCode::InvalidPostFirPhaseFamily);

    // 峰早于声明延迟（D=8 但峰在 4）。
    let (code, _) = error_code(builder_with(section(
        8,
        vec![(0, wave(4, 16)), (1, wave(8, 16))],
    )));
    assert_eq!(code, PlanBuildErrorCode::PostFirLatencyTooEarly);

    // 缺 matrix：post_fir 无法挂载（先报 MissingMatrix）。
    let error = PlanBuilder::new(config())
        .set_post_fir(section(0, vec![(0, vec![1.0]), (1, vec![1.0])]))
        .build()
        .expect_err("missing matrix");
    assert_eq!(error.code(), PlanBuildErrorCode::MissingMatrix);
    assert_eq!(error.stage(), BuildStage::Matrix);
}

#[test]
fn late_peak_is_accepted_and_admission_latency_uses_worst_peak() {
    // 声明 D=8；lane1 峰在 12（混合相位设计低频/超低 lane 峰偏移同型）：builder 接受，
    // 准入/图延迟按最晚峰 12 计。
    let builder = builder_with(section(8, vec![(0, wave(8, 16)), (1, wave(12, 20))]));
    let plan = builder.build().expect("build");
    let admission = admit(&plan, &AdmissionLimits::default());
    assert!(admission.accepted, "{}", admission.summary());
    assert_eq!(admission.budget.latency_samples, 12);
    let engine = EngineConfig {
        block_frames: BLOCK_SIZE as usize,
        sample_rate: SAMPLE_RATE,
        input_channels: CHANNELS as usize,
        output_channels: CHANNELS as usize,
    };
    let graph = PlanGraph::compile(&plan, &engine, &AdmissionLimits::default()).expect("compile");
    assert_eq!(graph.estimated_latency_samples(), 12);
}
