//! 处理链自身失真 · 第 1 项：48 kHz → 3 kHz → 48 kHz 抽取/插值往返。
//!
//! 用合成信号（单频正弦）走**真实生产路径**（`MatrixStage` 低速率分支），给出数字并用阈值锁住：
//! 通带幅度/相位偏差、最大绝对样本误差、残差（THD+N 口径，含镜像与量化）。
//!
//! 阈值的两层结构：
//! - **回归线**（默认跑）：锁住当前能力，任何一次“优化抽取滤波器”把它变坏都会红；
//! - **目标线**（`#[ignore]`）：lead 给的验收目标，当前实现达不到，**不许偷偷放宽**，
//!   数字见 `HANDOFF/20261211-khaen-chain-distortion/REPORT.md`。
//!
//! 运行：`cargo test -p khaen-host --offline --test resampler_roundtrip -- --nocapture`
//! 目标线：`cargo test -p khaen-host --offline --test resampler_roundtrip -- --ignored --nocapture`

use std::f64::consts::PI;

use khaen_core::plan::{MatrixSection, Plan, RoutingSection};
use khaen_host::{AdmissionLimits, EngineConfig, PlanGraph, Processor};

const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: usize = 2;
const BLOCK_FRAMES: usize = 64;
const FACTOR: u8 = 16;
const AMPLITUDE: f32 = 0.5;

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

fn tone(frequency: f64, frames: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; frames * CHANNELS];
    for frame in 0..frames {
        let value =
            (2.0 * PI * frequency * frame as f64 / SAMPLE_RATE as f64).sin() as f32 * AMPLITUDE;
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

fn fit_sine(block: &[f32], frequency: f64) -> (f64, f64, f64) {
    let mut scc = 0.0;
    let mut sss = 0.0;
    let mut scs = 0.0;
    let mut syc = 0.0;
    let mut sys = 0.0;
    for (index, value) in block.iter().enumerate() {
        let phase = 2.0 * PI * frequency * index as f64 / SAMPLE_RATE as f64;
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
        let p = 2.0 * PI * frequency * index as f64 / SAMPLE_RATE as f64;
        let model = a * p.cos() + b * p.sin();
        let diff = *value as f64 - model;
        residual += diff * diff;
    }
    (amplitude, phase, (residual / block.len() as f64).sqrt())
}

/// 一次往返测量的全部数字。
struct Roundtrip {
    gain_db: f64,
    phase_deg: f64,
    residual_db: f64,
    max_error: f64,
}

fn measure(frequency: f64) -> Roundtrip {
    let frames = 16384;
    let input = tone(frequency, frames);
    let mut graph =
        PlanGraph::compile(&plan(), &config(), &AdmissionLimits::default()).expect("compile");
    let latency = graph.estimated_latency_samples() as usize;
    let output = run(&mut graph, &input);
    let start = latency + 4096;
    let end = frames - 4096;
    let mut out_block = Vec::new();
    let mut in_block = Vec::new();
    for frame in start..end {
        out_block.push(output[frame * CHANNELS]);
        in_block.push(input[(frame - latency) * CHANNELS]);
    }
    let (out_amp, out_phase, residual) = fit_sine(&out_block, frequency);
    let (in_amp, in_phase, _) = fit_sine(&in_block, frequency);
    let mut phase_deg = (out_phase - in_phase).to_degrees();
    while phase_deg > 180.0 {
        phase_deg -= 360.0;
    }
    while phase_deg < -180.0 {
        phase_deg += 360.0;
    }
    let mut max_error = 0.0f64;
    for index in 0..out_block.len() {
        max_error = max_error.max((out_block[index] - in_block[index]).abs() as f64);
    }
    Roundtrip {
        gain_db: 20.0 * (out_amp / in_amp).log10(),
        phase_deg,
        // 残差相对基频的 dB（THD+N 口径：含谐波、镜像、量化）。
        residual_db: 20.0 * (residual / out_amp).log10(),
        max_error,
    }
}

#[test]
fn resample_roundtrip_meets_regression_line() {
    println!("\n48k->3k->48k 往返（输入幅度 {AMPLITUDE}，F={FACTOR}）");
    println!(
        "{:>7} | {:>9} | {:>9} | {:>10} | {:>10}",
        "频率Hz", "增益dB", "相位°", "残差dB", "最大误差"
    );
    for frequency in [50.0, 100.0, 200.0] {
        let r = measure(frequency);
        println!(
            "{:>7.0} | {:>+9.4} | {:>+9.4} | {:>10.1} | {:>10.6}",
            frequency, r.gain_db, r.phase_deg, r.residual_db, r.max_error
        );
        // 回归线 = 当前实测能力的上界，留 2 倍余量（不是验收目标）。
        assert!(
            r.gain_db.abs() < 0.05,
            "{} Hz 幅度偏差实测 {:.4} dB，回归阈值 0.05 dB",
            frequency,
            r.gain_db
        );
        assert!(
            r.phase_deg.abs() < 0.05,
            "{} Hz 相位偏差实测 {:.4}°，回归阈值 0.05°",
            frequency,
            r.phase_deg
        );
        assert!(
            r.residual_db < -70.0,
            "{} Hz 残差实测 {:.1} dB，回归阈值 -70 dB",
            frequency,
            r.residual_db
        );
        assert!(
            r.max_error < 1e-3,
            "{} Hz 最大绝对误差实测 {:.2e}，回归阈值 1e-3",
            frequency,
            r.max_error
        );
    }
}

/// 目标线（lead 2026-12-11 给的验收目标）。
///
/// 当前实现**达不到**，数字见报告；保留为 `#[ignore]` 是为了让差距可执行、可追踪，
/// 而不是把阈值放宽到“刚好过”。
#[test]
#[ignore = "目标线：当前实现未达到（通带误差 3.2e-4 > 1e-4，残差约 -81 dB > -90 dB），见 HANDOFF 报告"]
fn resample_roundtrip_meets_target_line() {
    for frequency in [50.0, 100.0, 200.0] {
        let r = measure(frequency);
        assert!(
            r.gain_db.abs() < 0.1,
            "{} Hz 幅度偏差实测 {:.4} dB，目标 0.1 dB",
            frequency,
            r.gain_db
        );
        assert!(
            r.residual_db < -90.0,
            "{} Hz 镜像/失真残留实测 {:.1} dB，目标 -90 dB",
            frequency,
            r.residual_db
        );
        assert!(
            r.max_error < 1e-4,
            "{} Hz 最大绝对样本误差实测 {:.2e}，目标 1e-4",
            frequency,
            r.max_error
        );
    }
}
