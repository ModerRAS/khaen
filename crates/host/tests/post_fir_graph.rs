//! ABI v4 `post_fir` 图执行测试：链序（matrix → post_fir → protection → routing）、
//! 冲激峰/延迟、direct 与 UPOLS 两条卷积路径、内核路径一致性。

use khaen_core::plan::{
    ContentSection, Fold, LaneFir, MatrixSection, Plan, PostFirSection, ProtectionEntry,
    ProtectionSection, RoutingSection,
};
use khaen_host::graph::KernelChoice;
use khaen_host::{AdmissionLimits, EngineConfig, PlanGraph, Processor};

const SAMPLE_RATE: u32 = 48_000;

fn make_plan(
    block_frames: u32,
    post_fir: PostFirSection,
    protection: Option<ProtectionSection>,
) -> Plan {
    Plan {
        post_fir: Some(post_fir),
        block_size: block_frames,
        sample_rate: SAMPLE_RATE,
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
        protection,
        routing: Some(RoutingSection {
            dac_channels: 2,
            routes: vec![(0, 0), (1, 1)],
        }),
    }
}

fn config(block_frames: usize) -> EngineConfig {
    EngineConfig {
        block_frames,
        sample_rate: SAMPLE_RATE,
        input_channels: 2,
        output_channels: 2,
    }
}

/// 长度 `taps`、唯一峰在 `peak` 的 FIR（峰 1.0；相邻 0.25/0.2；其余 0）。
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

fn impulse_block(block_frames: usize, frame: usize, channel: usize, amplitude: f32) -> Vec<f32> {
    let mut input = vec![0.0f32; block_frames * 2];
    input[frame * 2 + channel] = amplitude;
    input
}

fn channel(output: &[f32], channel: usize) -> Vec<f32> {
    output
        .as_chunks::<2>()
        .0
        .iter()
        .map(|frame| frame[channel])
        .collect()
}

fn assert_near(actual: &[f32], expected: &[f32], eps: f32) {
    assert_eq!(actual.len(), expected.len());
    for (index, (a, e)) in actual.iter().zip(expected.iter()).enumerate() {
        assert!(
            (a - e).abs() <= eps,
            "sample {index}: {a} vs {e} (eps {eps})"
        );
    }
}

#[test]
fn post_fir_sits_between_matrix_and_protection() {
    // 链：matrix(identity, 0) -> post_fir(D=8) -> protection(delay=3, gain -6.02 dB) -> routing。
    // 冲激峰应落在 8 + 3 = 11；保护增益在 post_fir 之后作用于整条 lane。
    let protection = ProtectionSection {
        lanes: 2,
        entries: vec![
            ProtectionEntry {
                lane: 0,
                delay: 3,
                polarity: 1,
                gain_db: -6.020_6,
                peq: Vec::new(),
            },
            ProtectionEntry {
                lane: 1,
                delay: 3,
                polarity: 1,
                gain_db: 0.0,
                peq: Vec::new(),
            },
        ],
    };
    let plan = make_plan(
        64,
        section(8, vec![(0, wave(8, 16)), (1, wave(8, 16))]),
        Some(protection),
    );
    let mut graph =
        PlanGraph::compile(&plan, &config(64), &AdmissionLimits::default()).expect("compile");
    assert_eq!(
        graph.estimated_latency_samples(),
        8,
        "graph reports matrix+post_fir"
    );
    let mut output = vec![0.0f32; 64 * 2];
    graph.process(&impulse_block(64, 0, 0, 1.0), &mut output);
    let ch0 = channel(&output, 0);
    let ch1 = channel(&output, 1);
    // post_fir 峰 8 + 保护延迟 3 = 11；幅度 1.0 * 10^(-6.0206/20) ≈ 0.5。
    assert!((ch0[11] - 0.5).abs() < 1e-4, "ch0 peak at 11 = {}", ch0[11]);
    // wave(8,16) 在峰前 index 7 有 0.25 前导 → 保护延迟 3 后在 10。
    assert!(
        ch0[..10].iter().all(|v| *v == 0.0),
        "ch0 must be silent before 10"
    );
    assert!((ch0[12] - 0.1).abs() < 1e-4, "ch0[12] = {}", ch0[12]);
    assert_eq!(ch0[13], 0.0, "ch0[13] must be silent");
    assert!((ch0[10] - 0.125).abs() < 1e-4, "ch0[10] = {}", ch0[10]);
    // lane 1 无输入 → 全零（routing 未串线）。
    assert!(ch1.iter().all(|v| *v == 0.0));

    // 另一 lane 同一冲激：峰同样在 11（不含保护增益 → 1.0）。
    let mut output = vec![0.0f32; 64 * 2];
    graph.process(&impulse_block(64, 0, 1, 1.0), &mut output);
    let ch1 = channel(&output, 1);
    assert!((ch1[11] - 1.0).abs() < 1e-4, "ch1 peak at 11 = {}", ch1[11]);
    assert!(channel(&output, 0).iter().all(|v| *v == 0.0));
}

#[test]
fn budget_latency_uses_worst_lane_peak_and_aligns_earlier_lane() {
    // lane0 峰=D=4；lane1 峰=9（晚于声明 D，模拟 T403 低频/超低 lane 的峰偏移）。
    let plan = make_plan(
        64,
        section(4, vec![(0, wave(4, 12)), (1, wave(9, 16))]),
        None,
    );
    let admission = khaen_host::admit(&plan, &AdmissionLimits::default());
    assert!(admission.accepted, "{}", admission.summary());
    assert_eq!(admission.budget.latency_samples, 9);
    let mut graph =
        PlanGraph::compile(&plan, &config(64), &AdmissionLimits::default()).expect("compile");
    assert_eq!(graph.estimated_latency_samples(), 9);

    let mut output = vec![0.0f32; 64 * 2];
    graph.process(&impulse_block(64, 0, 0, 1.0), &mut output);
    assert!((channel(&output, 0)[4] - 1.0).abs() < 1e-6);
    let mut output = vec![0.0f32; 64 * 2];
    graph.process(&impulse_block(64, 0, 1, 1.0), &mut output);
    assert!((channel(&output, 1)[9] - 1.0).abs() < 1e-6);
}

#[test]
fn zero_latency_identity_post_fir_is_bit_exact_passthrough() {
    let plan = make_plan(64, section(0, vec![(0, vec![1.0]), (1, vec![1.0])]), None);
    let mut graph =
        PlanGraph::compile(&plan, &config(64), &AdmissionLimits::default()).expect("compile");
    let mut state = 7u32;
    let mut input = vec![0.0f32; 64 * 2];
    for sample in &mut input {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *sample = ((state >> 8) as f32 / (1u32 << 24) as f32) * 2.0 - 1.0;
    }
    let mut output = vec![0.0f32; 64 * 2];
    graph.process(&input, &mut output);
    assert_eq!(
        output, input,
        "D=0 taps=[1.0] lanes must be bit-exact passthrough"
    );
}

#[test]
fn upols_post_fir_lane_matches_expected_impulse() {
    // 200 taps > PARTITIONED_MIN_TAPS(96) → 走 UPOLS 分区卷积（块长 B=128）。
    // 峰在 100：c[100]=1.0, c[102]=-0.5。冲激输出应在 100 / 102。
    let mut coeffs = vec![0.0f32; 200];
    coeffs[100] = 1.0;
    coeffs[102] = -0.5;
    let plan = make_plan(
        128,
        section(100, vec![(0, coeffs.clone()), (1, wave(100, 200))]),
        None,
    );
    for choice in [KernelChoice::Scalar, KernelChoice::Auto] {
        let mut graph = PlanGraph::compile_with_kernel(
            &plan,
            &config(128),
            &AdmissionLimits::default(),
            choice,
        )
        .expect("compile");
        assert_eq!(graph.estimated_latency_samples(), 100);
        // 两个整块，验证分区 lane 的跨块状态延续（峰在首块内，但尾块仍须正确）。
        let mut input = vec![0.0f32; 128 * 2 * 2];
        input[0] = 1.0; // ch0, frame 0
        let mut output = vec![0.0f32; input.len()];
        graph.process(&input, &mut output);
        let ch0 = channel(&output, 0);
        assert!(
            (ch0[100] - 1.0).abs() < 1e-4,
            "{choice:?}: ch0[100] = {}",
            ch0[100]
        );
        assert!(
            (ch0[102] + 0.5).abs() < 1e-4,
            "{choice:?}: ch0[102] = {}",
            ch0[102]
        );
        let mut expected = vec![0.0f32; 256];
        expected[100] = 1.0;
        expected[102] = -0.5;
        assert_near(&ch0, &expected, 1e-4);
        assert!(channel(&output, 1).iter().all(|v| *v == 0.0));
    }
}

#[test]
fn direct_and_upols_post_fir_lanes_can_mix_in_one_section() {
    // lane0: 8 taps direct；lane1: 128 taps UPOLS；共同 D=8（lane0 峰 8，lane1 峰 8）。
    let mut long = vec![0.0f32; 128];
    long[8] = 1.0;
    long[10] = 0.25;
    let plan = make_plan(128, section(8, vec![(0, wave(8, 16)), (1, long)]), None);
    let mut graph =
        PlanGraph::compile(&plan, &config(128), &AdmissionLimits::default()).expect("compile");
    let mut input = vec![0.0f32; 128 * 2];
    input[0] = 1.0;
    input[1] = 1.0;
    let mut output = vec![0.0f32; 128 * 2];
    graph.process(&input, &mut output);
    let ch0 = channel(&output, 0);
    let ch1 = channel(&output, 1);
    assert!((ch0[8] - 1.0).abs() < 1e-5);
    assert!((ch1[8] - 1.0).abs() < 1e-4);
    assert!((ch1[10] - 0.25).abs() < 1e-4);
    // lane0 的 16 taps 在 9/10 有 0.2/0.0? wave(8,16) → [7]=0.25,[8]=1,[9]=0.2；10=0。
    assert!((ch0[9] - 0.2).abs() < 1e-5);
    assert_eq!(ch0[10], 0.0);
}

#[test]
fn post_fir_after_matrix_combines_matrix_and_fir_delays() {
    // matrix 满速率 3 taps，首行 δ 在 tap 2 → matrix 延迟 2；post_fir D=5 → 输出峰 7。
    let mut plan = make_plan(
        64,
        section(5, vec![(0, wave(5, 12)), (1, wave(5, 12))]),
        None,
    );
    plan.matrix = Some(MatrixSection {
        bands: Vec::new(),
        rows: 2,
        cols: 2,
        decimation: 1,
        interpolation: 1,
        taps: 3,
        // 行 0: δ 在 tap2；行 1: δ 在 tap0；非对角 0。
        coeffs: vec![0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0],
    });
    let admission = khaen_host::admit(&plan, &AdmissionLimits::default());
    assert!(admission.accepted, "{}", admission.summary());
    assert_eq!(admission.budget.latency_samples, 7);
    let mut graph =
        PlanGraph::compile(&plan, &config(64), &AdmissionLimits::default()).expect("compile");
    assert_eq!(
        graph.estimated_latency_samples(),
        7,
        "matrix 2 + post_fir 5"
    );
    let mut output = vec![0.0f32; 64 * 2];
    graph.process(&impulse_block(64, 0, 0, 1.0), &mut output);
    assert!((channel(&output, 0)[7] - 1.0).abs() < 1e-5);
}
