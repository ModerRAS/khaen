//! 处理链自身失真 · 第 5 项：两支路延迟一致性。
//!
//! 设计里低频支路经过「抽取 → MIMO → 插值」，直通支路是全速率；两者必须按同一样本数对齐。
//! 本测试用**冲激**分别测出两条支路的实际延迟，断言残余延迟差**恰好为 0 样本**（不是“大约”）。
//!
//! 阈值依据：延迟是整数样本量，对齐后必须严格相等；差 1 个样本在 200 Hz 分频点约等于 3.6° 相位差
//! （= 2π·200/48000），足以破坏互补性，所以这里不允许容差。

use khaen_core::plan::{MatrixSection, Plan, ProtectionEntry, ProtectionSection, RoutingSection};
use khaen_host::{AdmissionLimits, EngineConfig, PlanGraph, Processor};

const SAMPLE_RATE: u32 = 48_000;
const BLOCK: usize = 64;
const CHANNELS: usize = 1;
const FACTOR: u8 = 16;
const FRAMES: usize = 4096;

fn base(matrix: MatrixSection, protection: Option<ProtectionSection>) -> Plan {
    Plan {
        post_fir: None,
        block_size: BLOCK as u32,
        sample_rate: SAMPLE_RATE,
        content: None,
        crossover: None,
        matrix: Some(matrix),
        protection,
        routing: Some(RoutingSection {
            dac_channels: 1,
            routes: vec![(0, 0)],
        }),
    }
}

fn identity_matrix(factor: u8) -> MatrixSection {
    MatrixSection::single_band(1, 1, factor, factor, 1, vec![1.0])
}

fn config() -> EngineConfig {
    EngineConfig {
        block_frames: BLOCK,
        sample_rate: SAMPLE_RATE,
        input_channels: CHANNELS,
        output_channels: CHANNELS,
    }
}

/// 冲激响应的峰位置（样本）。
fn impulse_peak(plan: &Plan) -> usize {
    let mut graph =
        PlanGraph::compile(plan, &config(), &AdmissionLimits::default()).expect("compile");
    let mut input = vec![0.0f32; FRAMES];
    input[0] = 1.0;
    let mut output = vec![0.0f32; FRAMES];
    graph.process(&input, &mut output);
    let mut peak = 0usize;
    let mut best = 0.0f32;
    for (index, value) in output.iter().enumerate() {
        if value.abs() > best {
            best = value.abs();
            peak = index;
        }
    }
    peak
}

#[test]
fn low_rate_branch_and_direct_branch_align_to_zero_samples() {
    // 低频支路：抽取→FIR→插值（生产路径）。
    let low_peak = impulse_peak(&base(identity_matrix(FACTOR), None));
    let reported = {
        let graph = PlanGraph::compile(
            &base(identity_matrix(FACTOR), None),
            &config(),
            &AdmissionLimits::default(),
        )
        .expect("compile");
        graph.estimated_latency_samples() as usize
    };
    assert_eq!(
        low_peak, reported,
        "低频支路实测峰位置 {low_peak} 与方案上报延迟 {reported} 不一致"
    );
    // 直通支路：全速率 + 保护段延迟线补同样的样本数。
    let protection = ProtectionSection {
        lanes: 1,
        entries: vec![ProtectionEntry {
            lane: 0,
            delay: reported as u32,
            polarity: 1,
            gain_db: 0.0,
            peq: Vec::new(),
        }],
    };
    let direct_peak = impulse_peak(&base(identity_matrix(1), Some(protection)));
    let residual = direct_peak as i64 - low_peak as i64;
    println!("\n两支路延迟（冲激响应峰位置，单位：全采样率样本）");
    println!("{:>16} | {:>10} | {:>12}", "支路", "峰位置", "对齐要求");
    println!(
        "{:>16} | {:>10} | {:>12}",
        "低频（抽取16）", low_peak, reported
    );
    println!(
        "{:>16} | {:>10} | {:>12}",
        "直通+保护延迟", direct_peak, low_peak
    );
    println!("残余延迟差 = {residual} 样本（要求恰好 0，无容差）");
    assert_eq!(
        residual, 0,
        "两支路残余延迟差实测 {residual} 样本（低频 {low_peak} vs 直通 {direct_peak}），要求恰好 0"
    );
}
