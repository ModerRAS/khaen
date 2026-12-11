//! 全链路 SINAD 对比：**全速率（不降采样）** vs **低频走 3 kHz 低速率域**。
//!
//! 同一条设计链（LR4 分频 → LP 过矩阵 → 与 HP 在段内相加），只改一件事：
//! LP 支路是在 48 kHz 全速率跑，还是抽取到 3 kHz 再插值回来。
//! SINAD = 基波 / rms(除基波以外的一切)，包含镜像、混叠、谐波、数值底噪。

use std::f64::consts::PI;

use khaen_core::plan::{
    CrossoverFilter, CrossoverSection, MatrixBand, MatrixSection, PeqSection, Plan,
    ProtectionEntry, ProtectionSection, RoutingSection,
};
use khaen_host::{AdmissionLimits, EngineConfig, PlanGraph, Processor};

const FS: f64 = 48_000.0;
const FRAMES: usize = 16384;
const BLOCK: usize = 64;
const LANES: usize = 2;
const CROSSOVER_HZ: f64 = 200.0;
const AMPLITUDE: f64 = 0.5;

fn biquad(kind: char, frequency: f64, q: f64) -> PeqSection {
    let w = 2.0 * PI * frequency / FS;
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
    vec![biquad(kind, CROSSOVER_HZ, q), biquad(kind, CROSSOVER_HZ, q)]
}

/// `decimation == 1` 时 LP 支路走主轴（全速率）；`> 1` 时走低频带（抽取→插值）。
fn plan(decimation: u8, hp_delay: u32) -> Plan {
    let mut main = vec![0.0f32; LANES * LANES];
    main[LANES + 1] = 1.0;
    if decimation == 1 {
        main[0] = 1.0;
    }
    let mut matrix = MatrixSection::single_band(LANES as u16, LANES as u16, 1, 1, 1, main);
    if decimation > 1 {
        let taps = 2usize;
        let mut coeffs = vec![0.0f32; LANES * LANES * taps];
        coeffs[0] = 1.0;
        matrix.bands.push(MatrixBand {
            decimation,
            interpolation: decimation,
            taps: taps as u32,
            coeffs,
        });
    }
    Plan {
        block_size: BLOCK as u32,
        sample_rate: FS as u32,
        content: None,
        crossover: Some(CrossoverSection {
            lanes: LANES as u16,
            filters: vec![
                CrossoverFilter::iir(0, lr4('l'), false),
                CrossoverFilter::iir(1, lr4('h'), false),
            ],
        }),
        matrix: Some(matrix),
        protection: if hp_delay == 0 {
            None
        } else {
            Some(ProtectionSection {
                lanes: LANES as u16,
                entries: vec![ProtectionEntry {
                    lane: 1,
                    delay: hp_delay,
                    polarity: 1,
                    gain_db: 0.0,
                    peq: Vec::new(),
                }],
            })
        },
        routing: Some(RoutingSection {
            dac_channels: LANES as u16,
            routes: (0..LANES).map(|lane| (lane as u16, lane as u16)).collect(),
        }),
    }
}

fn config() -> EngineConfig {
    EngineConfig {
        block_frames: BLOCK,
        sample_rate: FS as u32,
        input_channels: LANES,
        output_channels: LANES,
    }
}

/// 返回 (幅度, 相位, 残差 rms)。
fn fit(block: &[f32], frequency: f64, offset: usize) -> (f64, f64, f64) {
    let mut scc = 0.0;
    let mut sss = 0.0;
    let mut scs = 0.0;
    let mut syc = 0.0;
    let mut sys = 0.0;
    for (index, value) in block.iter().enumerate() {
        let phase = 2.0 * PI * frequency * (offset + index) as f64 / FS;
        let (c, s) = (phase.cos(), phase.sin());
        scc += c * c;
        sss += s * s;
        scs += c * s;
        syc += *value as f64 * c;
        sys += *value as f64 * s;
    }
    let det = scc * sss - scs * scs;
    let a = (syc * sss - sys * scs) / det;
    let b = (sys * scc - syc * scs) / det;
    let amp = (a * a + b * b).sqrt();
    let mut residual = 0.0;
    for (index, value) in block.iter().enumerate() {
        let p = 2.0 * PI * frequency * (offset + index) as f64 / FS;
        residual += (*value as f64 - (a * p.cos() + b * p.sin())).powi(2);
    }
    (amp, b.atan2(a), (residual / block.len() as f64).sqrt())
}

/// 跑一条链，返回各频点的 SINAD（dB，相对基波 rms）。
fn sinad_curve(decimation: u8) -> Vec<(f64, f64, f64)> {
    let probe = plan(decimation, 0);
    let latency = {
        let graph =
            PlanGraph::compile(&probe, &config(), &AdmissionLimits::default()).expect("compile");
        graph.estimated_latency_samples() as u32
    };
    let mut out = Vec::new();
    for frequency in [80.0, 100.0, 150.0, 200.0, 300.0] {
        let mut graph = PlanGraph::compile(
            &plan(decimation, latency),
            &config(),
            &AdmissionLimits::default(),
        )
        .expect("compile");
        let mut input = vec![0.0f32; FRAMES * LANES];
        for frame in 0..FRAMES {
            let value = (2.0 * PI * frequency * frame as f64 / FS).sin() as f32 * AMPLITUDE as f32;
            input[frame * LANES] = value;
            input[frame * LANES + 1] = value;
        }
        let mut output = vec![0.0f32; FRAMES * LANES];
        graph.process(&input, &mut output);
        let start = latency as usize + 4096;
        let end = FRAMES - 4096;
        let mut summed = Vec::with_capacity(end - start);
        for frame in start..end {
            summed.push(output[frame * LANES] + output[frame * LANES + 1]);
        }
        let (amp, _, residual) = fit(&summed, frequency, start);
        // SINAD = 基波 rms / 残差 rms（负数越大越好）。
        let sinad = 20.0 * (residual / (amp / 2.0f64.sqrt())).log10();
        out.push((frequency, sinad, 20.0 * (amp / AMPLITUDE).log10()));
    }
    out
}

#[test]
fn full_rate_vs_decimated_sinad() {
    let full = sinad_curve(1);
    let decimated = sinad_curve(16);
    println!("\n全链路 SINAD（正弦，A=0.5）");
    println!(
        "{:>7} | {:>13} | {:>13} | {:>10}",
        "频率Hz", "全速率dB", "3kHz域dB", "代价dB"
    );
    for index in 0..full.len() {
        let (frequency, full_sinad, full_gain) = full[index];
        let (_, decimated_sinad, decimated_gain) = decimated[index];
        println!(
            "{:>7.0} | {:>+13.2} | {:>+13.2} | {:>10.2}  (增益 {:+0.3} / {:+0.3} dB)",
            frequency,
            full_sinad,
            decimated_sinad,
            full_sinad - decimated_sinad,
            full_gain,
            decimated_gain
        );
    }
    // 「最差」= 最接近 0 dB（负值里的最大值）。
    let worst_full = full
        .iter()
        .map(|(_, s, _)| *s)
        .fold(f64::NEG_INFINITY, f64::max);
    let worst_decimated = decimated
        .iter()
        .map(|(_, s, _)| *s)
        .fold(f64::NEG_INFINITY, f64::max);
    println!("最差：全速率 {worst_full:.1} dB，3 kHz 域 {worst_decimated:.1} dB");
    // 回归线：全速率支路（不含抽取/插值）必须稳定在 -90 dB 以下。
    assert!(
        worst_full < -90.0,
        "全速率支路 SINAD 最差实测 {worst_full:.1} dB，回归阈值 -90 dB"
    );
}

/// 目标线（用户要求 −100 dB）：全速率支路必须优于 −100 dB。
///
/// 2026-12-11 达成：IIR 分频级联从 f32 状态改为 f64 状态后，实测 **−148.3 dB**
///（修前 −99.0 dB @150 Hz——整整 49 dB 全是 f32 状态舍入，不是设计问题）。
/// 从 `#[ignore]` 转为常规测试：再掉回 −100 dB 以下就直接红。
#[test]
fn full_rate_reaches_minus_100_db() {
    let full = sinad_curve(1);
    let worst = full
        .iter()
        .map(|(_, s, _)| *s)
        .fold(f64::NEG_INFINITY, f64::max);
    assert!(
        worst < -100.0,
        "全速率支路 SINAD 最差实测 {worst:.1} dB，目标 -100 dB"
    );
}
