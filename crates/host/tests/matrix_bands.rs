//! 低频带矩阵（`MatrixSection.bands`）的主机验收测试。
//!
//! 覆盖：
//! 1. `bands` 为空时与今天逐位一致（回归）；
//! 2. 系数全 0 的低频带对输出**没有任何影响**（逐位相等，证明是累加而不是覆盖）；
//! 3. 单位对角的低频带把低频内容**叠加上去**（100 Hz 幅度由 A 变为约 2A）；
//! 4. 系数个数不符 / 速率不整除块长在编译期被拒绝。

use std::f64::consts::PI;

use khaen_core::plan::{MatrixBand, MatrixSection, Plan, RoutingSection};
use khaen_host::{AdmissionLimits, EngineConfig, PlanGraph, Processor};

const SAMPLE_RATE: u32 = 48_000;
const BLOCK_FRAMES: u32 = 64;
const CHANNELS: usize = 2;

fn engine_config() -> EngineConfig {
    EngineConfig {
        block_frames: BLOCK_FRAMES as usize,
        sample_rate: SAMPLE_RATE,
        input_channels: CHANNELS,
        output_channels: CHANNELS,
    }
}

/// 单位对角的 `CHANNELS x CHANNELS` 满速率矩阵。
fn identity_matrix() -> MatrixSection {
    let mut coeffs = vec![0.0f32; CHANNELS * CHANNELS];
    for lane in 0..CHANNELS {
        coeffs[lane * CHANNELS + lane] = 1.0;
    }
    MatrixSection::single_band(CHANNELS as u16, CHANNELS as u16, 1, 1, 1, coeffs)
}

fn plan_with(matrix: MatrixSection) -> Plan {
    Plan {
        post_fir: None,
        block_size: BLOCK_FRAMES,
        sample_rate: SAMPLE_RATE,
        content: None,
        crossover: None,
        matrix: Some(matrix),
        protection: None,
        routing: Some(RoutingSection {
            dac_channels: CHANNELS as u16,
            routes: (0..CHANNELS)
                .map(|lane| (lane as u16, lane as u16))
                .collect(),
        }),
    }
}

fn compile(plan: &Plan) -> PlanGraph {
    PlanGraph::compile(plan, &engine_config(), &AdmissionLimits::default()).expect("compile plan")
}

fn sine(frames: usize, amplitude: f32) -> Vec<f32> {
    let mut out = vec![0.0f32; frames * CHANNELS];
    for frame in 0..frames {
        let value = (2.0 * PI * 100.0 * frame as f64 / SAMPLE_RATE as f64).sin() as f32 * amplitude;
        for channel in 0..CHANNELS {
            out[frame * CHANNELS + channel] = value;
        }
    }
    out
}

fn run(graph: &mut PlanGraph, input: &[f32]) -> Vec<f32> {
    let mut output = vec![0.0f32; input.len()];
    graph.process(input, &mut output);
    output
}

/// 取后半段的峰值幅度（避开启动暂态）。
fn steady_amplitude(samples: &[f32]) -> f32 {
    samples[samples.len() / 2..]
        .iter()
        .fold(0.0f32, |acc, value| acc.max(value.abs()))
}

fn band(decimation: u8, taps: u32, gain: f32) -> MatrixBand {
    let mut coeffs = vec![0.0f32; CHANNELS * CHANNELS * taps as usize];
    for lane in 0..CHANNELS {
        coeffs[(lane * CHANNELS + lane) * taps as usize] = gain;
    }
    MatrixBand {
        decimation,
        interpolation: decimation,
        taps,
        coeffs,
    }
}

#[test]
fn empty_bands_match_current_behaviour_bit_for_bit() {
    let mut plain = compile(&plan_with(identity_matrix()));
    let mut with_empty_list = {
        let mut matrix = identity_matrix();
        matrix.bands = Vec::new();
        compile(&plan_with(matrix))
    };
    let input = sine(1024, 0.5);
    assert_eq!(run(&mut plain, &input), run(&mut with_empty_list, &input));
}

#[test]
fn silent_band_leaves_output_untouched() {
    let mut plain = compile(&plan_with(identity_matrix()));
    let mut matrix = identity_matrix();
    matrix.bands.push(band(16, 2, 0.0));
    let mut with_band = compile(&plan_with(matrix));
    let input = sine(4096, 0.5);
    let baseline = run(&mut plain, &input);
    let with = run(&mut with_band, &input);
    assert_eq!(baseline, with, "系数全 0 的低频带必须逐位无影响");
}

/// 线性性：`主轴(单位) + 低频带(单位)` 的输出必须等于 `主轴单独` 与 `低频带单独` 的**逐样本相加**。
///
/// 低频带自带重采样群延迟，和直通支路相加在 100 Hz 上会发生相位干涉（可接近抵消），
/// 所以不能用“幅度翻倍”来验证累加；用线性叠加才是与相位无关的判据。
#[test]
fn unity_band_accumulates_by_linearity() {
    let input = sine(4096, 0.5);
    // 主轴单独（无带）。
    let mut main_only = compile(&plan_with(identity_matrix()));
    let main_out = run(&mut main_only, &input);
    // 低频带单独：主轴系数全 0，只剩带的贡献。
    let mut band_only_matrix = MatrixSection::single_band(
        CHANNELS as u16,
        CHANNELS as u16,
        1,
        1,
        1,
        vec![0.0f32; CHANNELS * CHANNELS],
    );
    band_only_matrix.bands.push(band(16, 2, 1.0));
    let mut band_only = compile(&plan_with(band_only_matrix));
    let band_out = run(&mut band_only, &input);
    assert!(
        steady_amplitude(&band_out) > 0.1,
        "低频带单独应有明显输出，实际 {}",
        steady_amplitude(&band_out)
    );
    // 两者都在：必须等于各自单独结果的线性相加。
    let mut matrix = identity_matrix();
    matrix.bands.push(band(16, 2, 1.0));
    let mut both = compile(&plan_with(matrix));
    let both_out = run(&mut both, &input);
    let mut worst = 0.0f32;
    for index in 0..both_out.len() {
        let expected = main_out[index] + band_out[index];
        worst = worst.max((both_out[index] - expected).abs());
    }
    assert!(worst < 1e-6, "累加误差过大: {worst}");
}

#[test]
fn band_with_wrong_coefficient_count_is_rejected() {
    let mut matrix = identity_matrix();
    let mut bad = band(16, 2, 1.0);
    bad.coeffs.pop();
    matrix.bands.push(bad);
    let plan = plan_with(matrix);
    assert!(
        PlanGraph::compile(&plan, &engine_config(), &AdmissionLimits::default()).is_err(),
        "系数个数不符必须在编译期拒绝"
    );
}

#[test]
fn band_rate_must_divide_the_block_size() {
    let mut matrix = identity_matrix();
    matrix.bands.push(band(48, 1, 1.0));
    let plan = plan_with(matrix);
    assert!(
        PlanGraph::compile(&plan, &engine_config(), &AdmissionLimits::default()).is_err(),
        "块长不能被速率整除必须在编译期拒绝"
    );
}
/// 高频内容**不受**低频带影响：10 kHz 正弦上，单位低频带（F=16，通带约 1.35 kHz）的贡献应可忽略。
#[test]
fn high_frequency_content_is_unaffected_by_low_band() {
    let frames = 4096;
    let mut input = vec![0.0f32; frames * CHANNELS];
    for frame in 0..frames {
        let value = (2.0 * std::f64::consts::PI * 10_000.0 * frame as f64 / SAMPLE_RATE as f64)
            .sin() as f32
            * 0.5;
        for channel in 0..CHANNELS {
            input[frame * CHANNELS + channel] = value;
        }
    }
    let mut plain = compile(&plan_with(identity_matrix()));
    let mut matrix = identity_matrix();
    matrix.bands.push(band(16, 2, 1.0));
    let mut with_band = compile(&plan_with(matrix));
    let baseline = run(&mut plain, &input);
    let with = run(&mut with_band, &input);
    let mut worst = 0.0f32;
    for index in baseline.len() / 2..baseline.len() {
        worst = worst.max((with[index] - baseline[index]).abs());
    }
    assert!(worst < 0.02, "低频带不应改动 10 kHz 内容，最大偏差 {worst}");
}
/// 端到端：带段经过 `Plan::encode` / `Plan::decode` 往返后，执行结果逐样本不变。
#[test]
fn bands_survive_a_plan_roundtrip() {
    let mut matrix = identity_matrix();
    matrix.bands.push(band(16, 2, 1.0));
    let plan = plan_with(matrix);
    let bytes = plan.encode();
    let decoded = Plan::decode(&bytes).expect("decode");
    let input = sine(2048, 0.5);
    let mut direct = compile(&plan);
    let mut roundtrip = compile(&decoded);
    assert_eq!(run(&mut direct, &input), run(&mut roundtrip, &input));
}
/// 低频带的延迟必须体现在方案自报延迟里。
///
/// 修前：`estimated_latency_samples()` 只看主轴，主轴是 identity 时报 0，
/// 而低频带实际有「抽取 + FIR + 插值」的延迟——调用方据此对齐别的支路就会错位。
#[test]
fn band_delay_is_reported_by_the_plan() {
    let plain = {
        let graph = compile(&plan_with(identity_matrix()));
        graph.estimated_latency_samples()
    };
    // 用对称 FIR（taps=3、中点=1）测延迟：线性相位假设下群延迟 = (taps-1)/2 × F = 16，
    // 非对称系数（如 [1,0]）的真实延迟是 0，与线性相位估算对不上，不适合做这条断言。
    let symmetric = || {
        let taps = 3usize;
        let mut coeffs = vec![0.0f32; CHANNELS * CHANNELS * taps];
        for lane in 0..CHANNELS {
            coeffs[(lane * CHANNELS + lane) * taps + 1] = 1.0;
        }
        MatrixBand {
            decimation: 16,
            interpolation: 16,
            taps: taps as u32,
            coeffs,
        }
    };
    let mut matrix = identity_matrix();
    matrix.bands.push(symmetric());
    let with_band = {
        let graph = compile(&plan_with(matrix));
        graph.estimated_latency_samples()
    };
    assert!(
        with_band > plain,
        "带延迟未计入：无带 {plain}，有带 {with_band}"
    );
    // 冲激峰位置必须等于自报延迟（整数样本，允许 ±1 的取整差）。
    // 主轴必须静音，否则它在 0 帧就有输出，峰会被主轴挡住。
    let mut silent = vec![0.0f32; CHANNELS * CHANNELS];
    let mut band_only =
        MatrixSection::single_band(CHANNELS as u16, CHANNELS as u16, 1, 1, 1, silent.clone());
    band_only.bands.push(symmetric());
    let mut graph = compile(&plan_with(band_only));
    let _ = &mut silent;
    let mut input = vec![0.0f32; 8192 * CHANNELS];
    input[0] = 1.0;
    input[1] = 1.0;
    let mut output = vec![0.0f32; input.len()];
    graph.process(&input, &mut output);
    let mut peak = 0usize;
    let mut best = 0.0f32;
    for frame in 0..8192 {
        let value = output[frame * CHANNELS].abs();
        if value > best {
            best = value;
            peak = frame;
        }
    }
    let reported = with_band as i64;
    let measured = peak as i64;
    assert!(
        (reported - measured).abs() <= 1,
        "自报延迟 {reported} 与冲激峰 {measured} 不一致"
    );
}
