//! content 段 fold 滤波器的运行时验收：通带放行、阻带衰减。
use std::f64::consts::PI;

use khaen_core::plan::{
    ContentSection, Fold, FoldFilter, FoldFilterKind, FoldFilterMode, MatrixSection, PeqSection,
    Plan, RoutingSection,
};
use khaen_host::{AdmissionLimits, EngineConfig, PlanGraph, Processor};

const FS: f64 = 48_000.0;
const BLOCK: usize = 128;

/// RBJ 二阶低通（a0 已归一化）。
fn low_pass(frequency: f64, q: f64) -> PeqSection {
    let w = 2.0 * PI * frequency / FS;
    let (sin_w, cos_w) = (w.sin(), w.cos());
    let alpha = sin_w / (2.0 * q);
    let a0 = 1.0 + alpha;
    PeqSection {
        b0: (((1.0 - cos_w) / 2.0) / a0) as f32,
        b1: ((1.0 - cos_w) / a0) as f32,
        b2: (((1.0 - cos_w) / 2.0) / a0) as f32,
        a1: ((-2.0 * cos_w) / a0) as f32,
        a2: ((1.0 - alpha) / a0) as f32,
    }
}

fn plan(cutoff: f64) -> Plan {
    let filter = FoldFilter {
        kind: FoldFilterKind::HighCut,
        mode: FoldFilterMode::Iir,
        label: 0,
        hz: cutoff as f32,
        sections: vec![low_pass(cutoff, std::f64::consts::FRAC_1_SQRT_2)],
        taps: Vec::new(),
    };
    let mut fold = Fold::new(0, 0, 1.0);
    fold.filter = Some(filter);
    Plan {
        post_fir: None,
        block_size: BLOCK as u32,
        sample_rate: FS as u32,
        content: Some(ContentSection {
            in_channels: 1,
            out_lanes: 1,
            folds: vec![fold],
        }),
        crossover: None,
        matrix: Some(MatrixSection::single_band(1, 1, 1, 1, 1, vec![1.0])),
        protection: None,
        routing: Some(RoutingSection {
            dac_channels: 1,
            routes: vec![(0, 0)],
        }),
    }
}

fn gain_at(frequency: f64, cutoff: f64) -> f64 {
    let config = EngineConfig {
        block_frames: BLOCK,
        sample_rate: FS as u32,
        input_channels: 1,
        output_channels: 1,
    };
    let mut graph =
        PlanGraph::compile(&plan(cutoff), &config, &AdmissionLimits::default()).expect("compile");
    let frames = 16_384;
    let mut input = vec![0.0f32; frames];
    for (index, sample) in input.iter_mut().enumerate() {
        *sample = (2.0 * PI * frequency * index as f64 / FS).sin() as f32 * 0.5;
    }
    let mut output = vec![0.0f32; frames];
    graph.process(&input, &mut output);
    // 稳态段（跳过启动），用 RMS 比。
    let start = 4096;
    let mut in_power = 0.0f64;
    let mut out_power = 0.0f64;
    for index in start..frames - 4096 {
        in_power += f64::from(input[index]).powi(2);
        out_power += f64::from(output[index]).powi(2);
    }
    (out_power / in_power).sqrt()
}

#[test]
fn passband_passes_and_stopband_is_attenuated() {
    let cutoff = 200.0;
    let pass = gain_at(50.0, cutoff);
    let stop = gain_at(2_000.0, cutoff);
    println!(
        "fold 低通 {cutoff} Hz：50 Hz 增益 {pass:.4}（{:.1} dB），2 kHz 增益 {stop:.5}（{:.1} dB）",
        20.0 * pass.log10(),
        20.0 * stop.log10()
    );
    assert!(
        (pass - 1.0).abs() < 0.02,
        "通带 50 Hz 增益实测 {pass:.4}，应约等于 1"
    );
    assert!(
        stop < 0.05,
        "阻带 2 kHz 增益实测 {stop:.5}（{:.1} dB），应低于 0.05",
        20.0 * stop.log10()
    );
}

#[test]
fn without_filter_the_fold_is_a_plain_gain() {
    let mut plain = plan(200.0);
    if let Some(content) = plain.content.as_mut() {
        content.folds[0].filter = None;
    }
    let config = EngineConfig {
        block_frames: BLOCK,
        sample_rate: FS as u32,
        input_channels: 1,
        output_channels: 1,
    };
    let mut graph =
        PlanGraph::compile(&plain, &config, &AdmissionLimits::default()).expect("compile");
    let frames = 4096;
    let input: Vec<f32> = (0..frames)
        .map(|i| ((i as f32) * 0.01).sin() * 0.5)
        .collect();
    let mut output = vec![0.0f32; frames];
    graph.process(&input, &mut output);
    assert_eq!(input, output, "无滤波器的 fold 必须逐位直通");
}
