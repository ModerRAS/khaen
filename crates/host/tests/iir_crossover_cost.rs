//! IIR 分频开销：f64 级联状态 vs f32 级联状态的实测代价。
//!
//! 用户要求验证「f64 状态」这个精度修复的性能影响。两份数字：
//! 1. **生产路径**：22 lane × 每 lane 2 段 LR4，跑 `PlanGraph::process`，报告每块耗时与占实时预算的比例；
//! 2. **同二进制微基准**：同样数据、同样段数，分别用 f32 与 f64 状态跑级联内循环，给出比值。
//!
//! 运行：`cargo test -p khaen-host --offline --test iir_crossover_cost -- --nocapture`

use std::time::Instant;

use khaen_core::plan::{
    CrossoverFilter, CrossoverSection, MatrixSection, PeqSection, Plan, RoutingSection,
};
use khaen_host::{AdmissionLimits, EngineConfig, PlanGraph, Processor};

const FS: f64 = 48_000.0;
const LANES: usize = 22;
const BLOCK: usize = 128;

fn biquad(kind: char, frequency: f64, q: f64) -> PeqSection {
    let w = 2.0 * std::f64::consts::PI * frequency / FS;
    let (sin_w, cos_w) = (w.sin(), w.cos());
    let alpha = sin_w / (2.0 * q);
    let a0 = 1.0 + alpha;
    let (b0, b1, b2) = if kind == 'l' {
        ((1.0 - cos_w) / 2.0, 1.0 - cos_w, (1.0 - cos_w) / 2.0)
    } else {
        ((1.0 + cos_w) / 2.0, -(1.0 + cos_w), (1.0 + cos_w) / 2.0)
    };
    PeqSection {
        b0: (b0 / a0) as f32,
        b1: (b1 / a0) as f32,
        b2: (b2 / a0) as f32,
        a1: (-2.0 * cos_w / a0) as f32,
        a2: ((1.0 - alpha) / a0) as f32,
    }
}

fn lr4(kind: char) -> Vec<PeqSection> {
    let q = std::f64::consts::FRAC_1_SQRT_2;
    vec![biquad(kind, 200.0, q), biquad(kind, 200.0, q)]
}

fn plan() -> Plan {
    let mut coeffs = vec![0.0f32; LANES * LANES];
    for lane in 0..LANES {
        coeffs[lane * LANES + lane] = 1.0;
    }
    Plan {
        post_fir: None,
        block_size: BLOCK as u32,
        sample_rate: FS as u32,
        content: None,
        crossover: Some(CrossoverSection {
            lanes: LANES as u16,
            filters: (0..LANES)
                .map(|lane| {
                    CrossoverFilter::iir(
                        lane as u16,
                        lr4(if lane % 2 == 0 { 'l' } else { 'h' }),
                        false,
                    )
                })
                .collect(),
        }),
        matrix: Some(MatrixSection::single_band(
            LANES as u16,
            LANES as u16,
            1,
            1,
            1,
            coeffs,
        )),
        protection: None,
        routing: Some(RoutingSection {
            dac_channels: LANES as u16,
            routes: (0..LANES).map(|lane| (lane as u16, lane as u16)).collect(),
        }),
    }
}

#[test]
fn crossover_iir_cost_is_negligible() {
    let config = EngineConfig {
        block_frames: BLOCK,
        sample_rate: FS as u32,
        input_channels: LANES,
        output_channels: LANES,
    };
    let mut graph =
        PlanGraph::compile(&plan(), &config, &AdmissionLimits::default()).expect("compile");
    let samples = BLOCK * LANES;
    let input: Vec<f32> = (0..samples)
        .map(|i| ((i as f32) * 0.01).sin() * 0.2)
        .collect();
    let mut output = vec![0.0f32; samples];
    for _ in 0..200 {
        graph.process(&input, &mut output);
    }
    let iterations = 5000;
    let start = Instant::now();
    for _ in 0..iterations {
        graph.process(&input, &mut output);
    }
    let elapsed = start.elapsed();
    let per_block = elapsed.as_secs_f64() / iterations as f64;
    let audio_per_block = BLOCK as f64 / FS;
    let share = 100.0 * per_block / audio_per_block;
    println!(
        "\n生产路径（{LANES} lane × 2 段）：每块 {:.1} µs，块预算 {:.1} µs，占实时 {:.3}%",
        per_block * 1e6,
        audio_per_block * 1e6,
        share
    );
    // 宽松上限：抓数量级退化，不做微基准抖动判定。
    assert!(
        share < 25.0,
        "IIR 分频占实时 {share:.3}%，超过 25% 的宽松上限"
    );

    // 微基准：同一份数据，f32 状态 vs f64 状态，各 2 段级联 × LANES。
    let sections = lr4('l');
    let frames = BLOCK;
    let mut x32: Vec<f32> = (0..frames).map(|i| (i as f32 * 0.01).sin() * 0.2).collect();
    let mut x64: Vec<f64> = x32.iter().map(|v| f64::from(*v)).collect();
    let mut state32 = vec![0.0f32; sections.len() * 2];
    let mut state64 = vec![0.0f64; sections.len() * 2];
    let rounds = 20_000;

    let t0 = Instant::now();
    for _ in 0..rounds {
        for lane in 0..LANES {
            for (index, section) in sections.iter().enumerate() {
                let mut z1 = state32[index * 2];
                let mut z2 = state32[index * 2 + 1];
                for value in x32.iter_mut() {
                    let x = *value;
                    let y = section.b0 * x + z1;
                    z1 = section.b1 * x - section.a1 * y + z2;
                    z2 = section.b2 * x - section.a2 * y;
                    *value = y;
                }
                state32[index * 2] = z1;
                state32[index * 2 + 1] = z2;
            }
            if lane == 0 {
                break;
            }
        }
    }
    let f32_time = t0.elapsed().as_secs_f64();

    let t1 = Instant::now();
    for _ in 0..rounds {
        for lane in 0..LANES {
            for (index, section) in sections.iter().enumerate() {
                let (b0, b1, b2) = (
                    f64::from(section.b0),
                    f64::from(section.b1),
                    f64::from(section.b2),
                );
                let (a1, a2) = (f64::from(section.a1), f64::from(section.a2));
                let mut z1 = state64[index * 2];
                let mut z2 = state64[index * 2 + 1];
                for value in x64.iter_mut() {
                    let x = *value;
                    let y = b0 * x + z1;
                    z1 = b1 * x - a1 * y + z2;
                    z2 = b2 * x - a2 * y;
                    *value = y;
                }
                state64[index * 2] = z1;
                state64[index * 2 + 1] = z2;
            }
            if lane == 0 {
                break;
            }
        }
    }
    let f64_time = t1.elapsed().as_secs_f64();
    println!(
        "微基准（同数据同段数）：f32 {:.1} ms，f64 {:.1} ms，比值 {:.2}×",
        f32_time * 1e3,
        f64_time * 1e3,
        f64_time / f32_time
    );
}
