//! 处理链自身失真 · 第 1 项：48 kHz → 3 kHz → 48 kHz 抽取/插值往返。
//!
//! 用**已知信号**（单频正弦）走真实生产路径（`MatrixStage` 的 `matris low-rate` 分支），
//! 给出数字：通带增益、最大绝对误差、残差（THD+N 口径）。
//!
//! 运行：`cargo test -p khaen-host --offline --test resampler_roundtrip -- --nocapture`。

use std::f64::consts::PI;

use khaen_core::plan::{MatrixSection, Plan, RoutingSection};
use khaen_host::{AdmissionLimits, EngineConfig, PlanGraph, Processor};

const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: usize = 2;
const BLOCK_FRAMES: usize = 64;
const FACTOR: u8 = 16;

fn plan() -> Plan {
    let mut coeffs = vec![0.0f32; CHANNELS * CHANNELS];
    for lane in 0..CHANNELS {
        coeffs[lane * CHANNELS + lane] = 1.0;
    }
    Plan {
        block_size: BLOCK_FRAMES as u32,
        sample_rate: SAMPLE_RATE,
        content: None,
        crossover: None,
        matrix: Some(MatrixSection::single_band(
            CHANNELS as u16,
            CHANNELS as u16,
            FACTOR,
            FACTOR,
            1,
            coeffs,
        )),
        protection: None,
        routing: Some(RoutingSection {
            dac_channels: CHANNELS as u16,
            routes: (0..CHANNELS)
                .map(|lane| (lane as u16, lane as u16))
                .collect(),
        }),
    }
}

fn config() -> EngineConfig {
    EngineConfig {
        block_frames: BLOCK_FRAMES,
        sample_rate: SAMPLE_RATE,
        input_channels: CHANNELS,
        output_channels: CHANNELS,
    }
}

fn tone(frequency: f64, frames: usize, amplitude: f32) -> Vec<f32> {
    let mut out = vec![0.0f32; frames * CHANNELS];
    for frame in 0..frames {
        let value =
            (2.0 * PI * frequency * frame as f64 / SAMPLE_RATE as f64).sin() as f32 * amplitude;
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

/// 最小二乘拟合单频（a·cos + b·sin），返回 (幅度, 相位, 残差 RMS)。
fn fit_sine(block: &[f32], frequency: f64, rate: f64) -> (f64, f64, f64) {
    let mut scc = 0.0;
    let mut sss = 0.0;
    let mut scs = 0.0;
    let mut syc = 0.0;
    let mut sys = 0.0;
    for (index, value) in block.iter().enumerate() {
        let phase = 2.0 * PI * frequency * index as f64 / rate;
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
    let phase = b.atan2(a);
    let mut residual = 0.0;
    for (index, value) in block.iter().enumerate() {
        let p = 2.0 * PI * frequency * index as f64 / rate;
        let model = a * p.cos() + b * p.sin();
        let diff = *value as f64 - model;
        residual += diff * diff;
    }
    (amplitude, phase, (residual / block.len() as f64).sqrt())
}

#[test]
fn resample_roundtrip_numbers() {
    let frames = 16384;
    let mut graph =
        PlanGraph::compile(&plan(), &config(), &AdmissionLimits::default()).expect("compile");
    let latency = graph.estimated_latency_samples() as usize;
    println!(
        "matrix 低速率段估算延迟 = {latency} 样本 ({:.3} ms)",
        latency as f64 / 48.0
    );
    println!();
    println!(
        "{:>9} | {:>9} | {:>10} | {:>10} | {:>10}",
        "频率Hz", "增益dB", "相位偏差°", "THD+N %", "最大误差"
    );
    for frequency in [
        50.0, 100.0, 300.0, 1000.0, 1300.0, 2000.0, 5000.0, 10000.0, 20000.0,
    ] {
        let input = tone(frequency, frames, 0.5);
        let mut g =
            PlanGraph::compile(&plan(), &config(), &AdmissionLimits::default()).expect("compile");
        let output = run(&mut g, &input);
        // 取稳态段（跳过启动 + 延迟）。
        let start = latency + 2048;
        let end = frames - 2048;
        let mut out_block = Vec::new();
        let mut in_block = Vec::new();
        for frame in start..end {
            out_block.push(output[frame * CHANNELS]);
            in_block.push(input[(frame - latency) * CHANNELS]);
        }
        let (out_amp, out_phase, residual) = fit_sine(&out_block, frequency, SAMPLE_RATE as f64);
        let (in_amp, in_phase, _) = fit_sine(&in_block, frequency, SAMPLE_RATE as f64);
        let gain_db = 20.0 * (out_amp / in_amp).log10();
        let mut phase_deg = (out_phase - in_phase).to_degrees();
        while phase_deg > 180.0 {
            phase_deg -= 360.0;
        }
        while phase_deg < -180.0 {
            phase_deg += 360.0;
        }
        let thdn = 100.0 * residual / out_amp;
        let mut worst = 0.0f64;
        for index in 0..out_block.len() {
            worst = worst.max((out_block[index] - in_block[index]).abs() as f64);
        }
        // 回归锁：通带（≤300 Hz）必须保持 ±0.05 dB / 0.02° 内，阻带（≥2 kHz）必须被压到 −60 dB 以下。
        if frequency <= 300.0 {
            assert!(gain_db.abs() < 0.05, "{frequency} Hz 增益偏差 {gain_db} dB");
            assert!(
                phase_deg.abs() < 0.02,
                "{frequency} Hz 相位偏差 {phase_deg} deg"
            );
            assert!(thdn < 0.05, "{frequency} Hz THD+N {thdn} %");
        } else if frequency >= 2000.0 {
            assert!(
                gain_db < -60.0,
                "{frequency} Hz 应被带限压下去，实际 {gain_db} dB"
            );
        }
        println!(
            "{:>9.0} | {:>+9.3} | {:>+10.2} | {:>10.3} | {:>10.5}",
            frequency, gain_db, phase_deg, thdn, worst
        );
    }
    let _ = &mut graph;
}
