//! 处理链自身失真 · 第 4 项（不含混相 FIR）：用户设计的整链离线实测。
//!
//! 链：`LR4 分频 → LP 走低频带矩阵（抽取→FIR→插值）→ 与 HP 直通在段内相加`。
//! 方案构造方式正是用户设计的表达：主轴对 LP 行全零、对 HP 行单位；低频带把 LP 列接到 LP 行。
//!
//! 用合成正弦，给出：幅度误差、THD+N（相对基频）。阈值 −80 dB（0.01%）来自 lead 的验收目标。
//! 当前实现**未必达到**——达不到就报数，不放宽。

use std::f64::consts::PI;

use khaen_core::plan::{
    CrossoverFilter, CrossoverSection, MatrixBand, MatrixSection, PeqSection, Plan, RoutingSection,
};
use khaen_host::{AdmissionLimits, EngineConfig, PlanGraph, Processor};

const SAMPLE_RATE: f64 = 48_000.0;
const FRAMES: usize = 16384;
const BLOCK: usize = 64;
const LANES: usize = 2;
const CROSSOVER_HZ: f64 = 200.0;
const AMPLITUDE: f64 = 0.5;

fn biquad(kind: char, frequency: f64, q: f64) -> PeqSection {
    let w = 2.0 * PI * frequency / SAMPLE_RATE;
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

fn plan(hp_delay: u32) -> Plan {
    // 主轴：LP 行（0）全零——由低频带提供；HP 行（1）单位——直通。
    let mut main = vec![0.0f32; LANES * LANES];
    main[1 * LANES + 1] = 1.0;
    let mut matrix = MatrixSection::single_band(LANES as u16, LANES as u16, 1, 1, 1, main);
    // 低频带：把 LP 列接到 LP 行（这里先用单位系数，MIMO 系数将来由求解器给）。
    let taps = 2;
    let mut band_coeffs = vec![0.0f32; LANES * LANES * taps];
    band_coeffs[(0 * LANES + 0) * taps] = 1.0;
    matrix.bands.push(MatrixBand {
        decimation: 16,
        interpolation: 16,
        taps: taps as u32,
        coeffs: band_coeffs,
    });
    Plan {
        block_size: BLOCK as u32,
        sample_rate: SAMPLE_RATE as u32,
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
            Some(khaen_core::plan::ProtectionSection {
                lanes: LANES as u16,
                entries: vec![khaen_core::plan::ProtectionEntry {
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
        sample_rate: SAMPLE_RATE as u32,
        input_channels: LANES,
        output_channels: LANES,
    }
}

fn fit(block: &[f32], frequency: f64, offset: usize) -> (f64, f64, f64) {
    let mut scc = 0.0;
    let mut sss = 0.0;
    let mut scs = 0.0;
    let mut syc = 0.0;
    let mut sys = 0.0;
    for (index, value) in block.iter().enumerate() {
        let phase = 2.0 * PI * frequency * (offset + index) as f64 / SAMPLE_RATE;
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
    let amplitude = (a * a + b * b).sqrt();
    let mut residual = 0.0;
    for (index, value) in block.iter().enumerate() {
        let p = 2.0 * PI * frequency * (offset + index) as f64 / SAMPLE_RATE;
        let diff = *value as f64 - (a * p.cos() + b * p.sin());
        residual += diff * diff;
    }
    (
        amplitude,
        b.atan2(a),
        (residual / block.len() as f64).sqrt(),
    )
}

fn measure_chain(hp_delay: u32) -> (f64, f64) {
    let mut graph = PlanGraph::compile(&plan(hp_delay), &config(), &AdmissionLimits::default())
        .expect("compile chain plan");
    println!("\nHP 支路延迟 = {hp_delay} 样本");
    println!(
        "{:>7} | {:>11} | {:>11} | {:>9}",
        "频率Hz", "相对输入dB", "THD+N dB", "THD+N %"
    );
    let mut worst_thdn = f64::NEG_INFINITY;
    let mut worst_deviation: f64 = 0.0;
    for frequency in [80.0, 100.0, 150.0, 200.0, 300.0] {
        let mut input = vec![0.0f32; FRAMES * LANES];
        for frame in 0..FRAMES {
            let value =
                (2.0 * PI * frequency * frame as f64 / SAMPLE_RATE).sin() as f32 * AMPLITUDE as f32;
            input[frame * LANES] = value;
            input[frame * LANES + 1] = value;
        }
        let mut output = vec![0.0f32; FRAMES * LANES];
        graph.process(&input, &mut output);
        let start = 4096;
        let end = FRAMES - 4096;
        let mut summed = Vec::with_capacity(end - start);
        for frame in start..end {
            summed.push(output[frame * LANES] + output[frame * LANES + 1]);
        }
        let (amplitude, _, residual) = fit(&summed, frequency, start);
        let relative_db = 20.0 * (amplitude / AMPLITUDE).log10();
        let thdn_db = 20.0 * (residual / amplitude).log10();
        let thdn_percent = 100.0 * residual / amplitude;
        println!(
            "{:>7.0} | {:>+11.3} | {:>11.1} | {:>9.4}",
            frequency, relative_db, thdn_db, thdn_percent
        );
        worst_thdn = worst_thdn.max(thdn_db);
        worst_deviation = worst_deviation.max(relative_db.abs());
    }
    (worst_thdn, worst_deviation)
}

#[test]
fn design_chain_thdn_numbers() {
    println!("\n用户设计整链（LR4 → 低频带矩阵 → 段内相加），不含混相 FIR");
    let (thdn_raw, dev_raw) = measure_chain(0);
    let (thdn_aligned, dev_aligned) = measure_chain(255);
    println!();
    println!("未对齐（HP 不加延迟）：最差 THD+N {thdn_raw:.1} dB，最差幅度偏差 {dev_raw:.3} dB");
    println!("已对齐（HP 补 255 样本）：最差 THD+N {thdn_aligned:.1} dB，最差幅度偏差 {dev_aligned:.3} dB");
    assert!(
        thdn_aligned < -80.0,
        "整链 THD+N 最差实测 {thdn_aligned:.1} dB，目标 -80 dB"
    );
    assert!(
        dev_aligned < 0.5,
        "对齐后最差幅度偏差实测 {dev_aligned:.3} dB，阈值 0.5 dB"
    );
}
