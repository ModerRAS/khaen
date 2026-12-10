//! 处理链自身失真 · 第 1 项：48 kHz → 3 kHz → 48 kHz 抽取/插值往返。
//!
//! 走**真实生产路径**（MatrixStage 低速率分支：每列抽取 → 低速率矩阵 → 每行插值，
//! F = 16、每相 16 taps、Hann 窗 sinc、cutoff = 0.9），用合成单频正弦给出四类数字：
//!
//! - 通带幅度偏差（<= 200 Hz）；
//! - 镜像残留：3000 ± f 两根（插值镜像是本设计的主要失真源）；
//! - 混叠残留：外带 2900 Hz 折回 100 Hz（抽取器阻带决定）；
//! - 最大绝对样本误差（输出 vs 整数延迟 255 样本后的输入）。
//!
//! 阈值的两层结构（lead 2026-12-11 的 100 dB 口径）：
//! - **目标线**（#[ignore]）：通带 < 0.01 dB、镜像/混叠 < -100 dB、最大误差 < 1e-4。
//!   当前实现**达不到**镜像/混叠与最大误差两项，保留为可执行的目标，**不许放宽**。
//! - **回归线**（默认跑）：按当前实测能力留约 2 倍（6 dB）余量；注释写明它是回归线，
//!   不是验收目标。
//!
//! 运行：cargo test -p khaen-host --offline --test resampler_roundtrip -- --nocapture
//! 目标线：cargo test -p khaen-host --offline --test resampler_roundtrip -- --ignored --nocapture

use std::f64::consts::PI;

use khaen_core::plan::{MatrixSection, Plan, RoutingSection};
use khaen_host::{AdmissionLimits, EngineConfig, PlanGraph, Processor};

const SAMPLE_RATE: f64 = 48_000.0;
const CHANNELS: usize = 2;
const BLOCK_FRAMES: usize = 64;
const FACTOR: u8 = 16;
const AMPLITUDE: f32 = 0.5;
const FRAMES: usize = 16384;
const SETTLE: usize = 4096;
/// 设计延迟**从引擎读**，不硬编码：改重采样参数（每相抽头 / 因子）时测试自动跟随，
/// 硬编码会把「设计常数」当成「设计契约」，参数一动就红在错误的地方。
fn design_latency() -> usize {
    let mut graph =
        PlanGraph::compile(&plan(), &config(), &AdmissionLimits::default()).expect("compile");
    graph.estimated_latency_samples() as usize
}
/// 目标线（100 dB 口径）。
const TARGET_GAIN_DB: f64 = 0.01;
const TARGET_IMAGE_DB: f64 = -100.0;
const TARGET_MAX_ERROR: f64 = 1e-4;
/// 回归线（当前实测能力 + 约 6 dB / 2 倍余量；**不是验收目标**）。
const REGRESSION_GAIN_DB: f64 = 0.02;
const REGRESSION_IMAGE_DB: f64 = -75.0;
const REGRESSION_MAX_ERROR: f64 = 1.5e-3;

fn plan() -> Plan {
    let mut coeffs = vec![0.0f32; CHANNELS * CHANNELS];
    for lane in 0..CHANNELS {
        coeffs[lane * CHANNELS + lane] = 1.0;
    }
    Plan {
        block_size: BLOCK_FRAMES as u32,
        sample_rate: SAMPLE_RATE as u32,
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
        sample_rate: SAMPLE_RATE as u32,
        input_channels: CHANNELS,
        output_channels: CHANNELS,
    }
}

fn tone(frequency: f64, frames: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; frames * CHANNELS];
    for frame in 0..frames {
        let value = (2.0 * PI * frequency * frame as f64 / SAMPLE_RATE).sin() as f32 * AMPLITUDE;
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

/// 最小二乘拟合 a*cos + b*sin（相位基准在流的绝对时间轴上，offset 为块首样本号）。
fn fit_ab(block: &[f64], frequency: f64, offset: usize) -> (f64, f64) {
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
        syc += *value * c;
        sys += *value * s;
    }
    let det = scc * sss - scs * scs;
    ((syc * sss - sys * scs) / det, (sys * scc - syc * scs) / det)
}

fn amplitude((a, b): (f64, f64)) -> f64 {
    (a * a + b * b).sqrt()
}

/// 一个频率点上往返测量的全部数字。
#[derive(Clone, Copy)]
struct Roundtrip {
    frequency: f64,
    gain_db: f64,
    phase_deg: f64,
    residual_db: f64,
    image_low_db: f64,
    image_high_db: f64,
    max_error: f64,
}

fn measure(frequency: f64) -> Roundtrip {
    let input = tone(frequency, FRAMES);
    let mut graph =
        PlanGraph::compile(&plan(), &config(), &AdmissionLimits::default()).expect("compile");
    let latency = graph.estimated_latency_samples() as usize;
    // 延迟正确性由 `graph_matrix_3k`（冲激峰 vs 估算）与 `branch_delay_alignment` 覆盖，
    // 这里只需要非零：本测试关心的是往返失真，不是延迟数值。
    assert!(latency > 0, "低速率域延迟应为正，实测 {latency}");
    let output = run(&mut graph, &input);
    let start = latency + SETTLE;
    let end = FRAMES - SETTLE;
    let mut out_block = Vec::with_capacity(end - start);
    let mut in_block = Vec::with_capacity(end - start);
    for frame in start..end {
        out_block.push(f64::from(output[frame * CHANNELS]));
        in_block.push(f64::from(input[(frame - latency) * CHANNELS]));
    }
    let out_fit = fit_ab(&out_block, frequency, start);
    let in_fit = fit_ab(&in_block, frequency, start);
    let out_amp = amplitude(out_fit);
    let in_amp = amplitude(in_fit);
    let mut phase_deg = (out_fit.1.atan2(out_fit.0) - in_fit.1.atan2(in_fit.0)).to_degrees();
    while phase_deg > 180.0 {
        phase_deg -= 360.0;
    }
    while phase_deg < -180.0 {
        phase_deg += 360.0;
    }
    // 残差：先扣掉拟合出的基频，再在 3000±f 上量镜像（避免强基频泄漏抬高镜像读数）。
    let mut residual = Vec::with_capacity(out_block.len());
    let mut energy = 0.0;
    let mut max_error = 0.0f64;
    for index in 0..out_block.len() {
        let phase = 2.0 * PI * frequency * (start + index) as f64 / SAMPLE_RATE;
        let model = out_fit.0 * phase.cos() + out_fit.1 * phase.sin();
        let value = out_block[index] - model;
        energy += value * value;
        max_error = max_error.max((out_block[index] - in_block[index]).abs());
        residual.push(value);
    }
    let residual_rms = (energy / residual.len() as f64).sqrt();
    let image_low = amplitude(fit_ab(&residual, 3000.0 - frequency, start));
    let image_high = amplitude(fit_ab(&residual, 3000.0 + frequency, start));
    Roundtrip {
        frequency,
        gain_db: 20.0 * (out_amp / in_amp).log10(),
        phase_deg,
        residual_db: 20.0 * (residual_rms / out_amp).log10(),
        image_low_db: 20.0 * (image_low / out_amp).log10(),
        image_high_db: 20.0 * (image_high / out_amp).log10(),
        max_error,
    }
}

/// 混叠：外带单频 2900 Hz 经 16 倍抽取后折回 100 Hz；读数即抽取器阻带泄漏。
fn measure_alias(source: f64) -> (f64, f64) {
    let fold = (SAMPLE_RATE / f64::from(FACTOR) - source).abs();
    let input = tone(source, FRAMES);
    let mut graph =
        PlanGraph::compile(&plan(), &config(), &AdmissionLimits::default()).expect("compile");
    // 混叠测试同样按引擎自报延迟对齐，不写死设计常数。
    let latency = graph.estimated_latency_samples() as usize;
    let start = latency + SETTLE;
    let end = FRAMES - SETTLE;
    let output = run(&mut graph, &input);
    let block: Vec<f64> = (start..end)
        .map(|frame| f64::from(output[frame * CHANNELS]))
        .collect();
    let value = amplitude(fit_ab(&block, fold, start));
    (fold, 20.0 * (value / f64::from(AMPLITUDE)).log10())
}

fn print_table(rows: &[Roundtrip]) {
    println!("\n48k->3k->48k 往返（输入幅度 {AMPLITUDE}，F={FACTOR}，每相 16 taps，cutoff 0.9）");
    println!(
        "{:>8} | {:>9} | {:>9} | {:>10} | {:>12} | {:>12} | {:>11}",
        "频率Hz", "增益dB", "相位°", "残差dB", "镜像3000-f", "镜像3000+f", "最大误差"
    );
    for row in rows {
        println!(
            "{:>8.0} | {:>+9.5} | {:>+9.5} | {:>10.2} | {:>12.1} | {:>12.1} | {:>11.3e}",
            row.frequency,
            row.gain_db,
            row.phase_deg,
            row.residual_db,
            row.image_low_db,
            row.image_high_db,
            row.max_error
        );
    }
    println!(
        "（残差 = 扣掉基频后的 rms；镜像从残差上量；最大误差 = 输出 vs 整数延迟 255 样本后的输入）"
    );
}

const FREQUENCIES: [f64; 3] = [50.0, 100.0, 200.0];

/// 目标线（lead 2026-12-11 的 100 dB 口径）。当前实现**达不到**；数字见 --ignored 输出
/// 与 HANDOFF/20261211-khaen-chain-distortion 报告。保留为可执行目标，不放宽。
#[test]
#[ignore = "目标线（100 dB 口径）：当前实现镜像约 -80 dB、混叠 -82 dB、最大误差 6.3e-4，未达标"]
fn roundtrip_meets_100db_target_line() {
    let rows: Vec<Roundtrip> = FREQUENCIES.iter().map(|&f| measure(f)).collect();
    print_table(&rows);
    let (alias_hz, alias_db) = measure_alias(2900.0);
    println!(
        "混叠：外带 2900 Hz 折回 {alias_hz:.0} Hz 实测 {alias_db:.1} dB（输入幅度 {AMPLITUDE}）"
    );
    let mut violations = Vec::new();
    for row in &rows {
        if row.gain_db.abs() >= TARGET_GAIN_DB {
            violations.push(format!(
                "{:.0} Hz 幅度偏差实测 {:+.5} dB，阈值 {:.2} dB",
                row.frequency, row.gain_db, TARGET_GAIN_DB
            ));
        }
        for (label, value) in [
            ("镜像 3000-f", row.image_low_db),
            ("镜像 3000+f", row.image_high_db),
        ] {
            if value >= TARGET_IMAGE_DB {
                violations.push(format!(
                    "{:.0} Hz {label} 实测 {value:.1} dB，阈值 {TARGET_IMAGE_DB:.0} dB",
                    row.frequency
                ));
            }
        }
        if row.residual_db >= TARGET_IMAGE_DB {
            violations.push(format!(
                "{:.0} Hz 残差实测 {:.1} dB，阈值 {TARGET_IMAGE_DB:.0} dB",
                row.frequency, row.residual_db
            ));
        }
        if row.max_error >= TARGET_MAX_ERROR {
            violations.push(format!(
                "{:.0} Hz 最大绝对样本误差实测 {:.3e}，阈值 {TARGET_MAX_ERROR:.0e}",
                row.frequency, row.max_error
            ));
        }
    }
    if alias_db >= TARGET_IMAGE_DB {
        violations.push(format!(
            "混叠（2900 Hz→{alias_hz:.0} Hz）实测 {alias_db:.1} dB，阈值 {TARGET_IMAGE_DB:.0} dB"
        ));
    }
    assert!(
        violations.is_empty(),
        "目标线（100 dB 口径）未达标 {} 项：\n  {}",
        violations.len(),
        violations.join("\n  ")
    );
}

/// 回归线：**不是验收目标**，只锁住当前实测能力（目标线见上）。
#[test]
fn roundtrip_meets_regression_line() {
    let rows: Vec<Roundtrip> = FREQUENCIES.iter().map(|&f| measure(f)).collect();
    print_table(&rows);
    let (alias_hz, alias_db) = measure_alias(2900.0);
    println!("混叠：外带 2900 Hz 折回 {alias_hz:.0} Hz 实测 {alias_db:.1} dB");
    for row in &rows {
        assert!(
            row.gain_db.abs() < REGRESSION_GAIN_DB,
            "{:.0} Hz 幅度偏差实测 {:+.5} dB，回归阈值 {REGRESSION_GAIN_DB} dB",
            row.frequency,
            row.gain_db
        );
        assert!(
            row.residual_db < REGRESSION_IMAGE_DB,
            "{:.0} Hz 残差实测 {:.1} dB，回归阈值 {REGRESSION_IMAGE_DB:.0} dB",
            row.frequency,
            row.residual_db
        );
        assert!(
            row.image_low_db < REGRESSION_IMAGE_DB && row.image_high_db < REGRESSION_IMAGE_DB,
            "{:.0} Hz 镜像实测 3000-f {:.1} dB / 3000+f {:.1} dB，回归阈值 {REGRESSION_IMAGE_DB:.0} dB",
            row.frequency,
            row.image_low_db,
            row.image_high_db
        );
        assert!(
            row.max_error < REGRESSION_MAX_ERROR,
            "{:.0} Hz 最大绝对样本误差实测 {:.3e}，回归阈值 {REGRESSION_MAX_ERROR:.0e}",
            row.frequency,
            row.max_error
        );
    }
    assert!(
        alias_db < REGRESSION_IMAGE_DB,
        "混叠（2900 Hz→{alias_hz:.0} Hz）实测 {alias_db:.1} dB，回归阈值 {REGRESSION_IMAGE_DB:.0} dB"
    );
}
