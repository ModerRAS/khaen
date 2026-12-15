//! 处理链自身失真 · 第 3 项：混合相位 FIR 实现误差（实测频响 vs 设计目标 < 0.01 dB）。
//!
//! # 状态：**BLOCKED（缺设计接口）**
//!
//! 要测「实测频响 vs 设计目标」，必须先有一个**设计目标 → 抽头**的设计接口。本仓库里：
//!
//! - crates/calibration/src/fir_plan.rs 只有 compile_fir_plan（taps -> 方案文件），**不做设计**；
//!   它拿到的 taps 来自 mimo 单点求解，不是本项要测的混合相位设计；
//! - 真正的设计器在 crates/designer（corrected::design / linear::design / min_fast::design ...），
//!   但 khaen-designer **不在 crates/host 的依赖图里**；
//! - 本任务的写范围只有 crates/host/tests/**，不能给 crates/host/Cargo.toml 加
//!   [dev-dependencies] khaen-designer，因此测试无法链接设计器。
//!
//! 按任务要求「没有可用设计接口就写成 #[ignore] + BLOCKED 占位，不要伪造」：
//! 下面 mixed_phase_fir_design_error_target_line 是占位，运行时直接 panic 并列出缺什么；
//! 用测试里自造的目标曲线冒充“设计目标”属于伪造，不做。
//!
//! 解除 BLOCKED 需要（由 lead 决定，属于 crates/host/Cargo.toml 的改动）：
//! 1. crates/host/Cargo.toml 的 [dev-dependencies] 加 khaen-designer = { path = "../designer" }；
//! 2. 用 corrected::design 以「幅度 + 显式相位」的复数目标造一条混合相位 FIR；
//! 3. 用下面的 run_fir 把 taps 送进 CrossoverFilter::fir，量实测复频响 vs 目标曲线；
//! 4. 把阈值换成 0.01 dB 并去掉 #[ignore]。
//!
//! # 现在能测的部分（回归线，不是设计验收）
//!
//! mixed_phase_fir_convolution_matches_its_coefficients：把一条**确凿的混合相位** FIR
//! （两个不同中心的加窗 sinc 叠加，非对称）直接当系数喂进 host 的 crossover FIR 路径，
//! 用正弦测出复频响，与**同一组 f32 系数的解析 DFT** 比。它测的是卷积实现（内核 + 分块 +
//! f32 舍入），不是设计算法；数字用来回答「设计接口一旦接上，实现本身够不够 0.01 dB」。
//!
//! 运行：cargo test -p khaen-host --offline --test mixed_phase_fir -- --nocapture

use std::f64::consts::PI;

use khaen_core::plan::{
    ContentSection, CrossoverFilter, CrossoverSection, Fold, MatrixSection, Plan, RoutingSection,
};
use khaen_host::{AdmissionLimits, EngineConfig, PlanGraph, Processor};

const SAMPLE_RATE: f64 = 48_000.0;
const BLOCK: usize = 64;
const FRAMES: usize = 16384;
const SETTLE: usize = 2048;
const AMPLITUDE: f64 = 0.5;
const TAPS: usize = 33;

fn sinc(x: f64) -> f64 {
    if x == 0.0 {
        1.0
    } else {
        (PI * x).sin() / (PI * x)
    }
}

/// 混合相位 FIR：两个不同中心（12 / 17）的加窗 sinc 叠加 -> 非对称、非最小相位、
/// 也非线性相位；通带约 0 - 2 kHz，直流增益归一化到 1。
fn mixed_phase_taps() -> Vec<f32> {
    let cutoff = 2_000.0 / SAMPLE_RATE;
    let mut taps = vec![0.0f64; TAPS];
    for (index, slot) in taps.iter_mut().enumerate() {
        let window = 0.5 - 0.5 * (2.0 * PI * index as f64 / (TAPS - 1) as f64).cos();
        let first = sinc(cutoff * (index as f64 - 12.0));
        let second = 0.4 * sinc(cutoff * (index as f64 - 17.0));
        *slot = window * (first + second);
    }
    let sum: f64 = taps.iter().sum();
    taps.iter().map(|value| (value / sum) as f32).collect()
}

fn plan(taps: &[f32]) -> Plan {
    Plan {
        post_fir: None,
        block_size: BLOCK as u32,
        sample_rate: SAMPLE_RATE as u32,
        content: Some(ContentSection {
            in_channels: 1,
            out_lanes: 1,
            folds: vec![Fold {
                src: 0,
                dst: 0,
                gain: 1.0,
                filter: None,
            }],
        }),
        crossover: Some(CrossoverSection {
            lanes: 1,
            filters: vec![CrossoverFilter::fir(0, taps.to_vec())],
        }),
        matrix: Some(MatrixSection::single_band(1, 1, 1, 1, 1, vec![1.0])),
        protection: None,
        routing: Some(RoutingSection {
            dac_channels: 1,
            routes: vec![(0, 0)],
        }),
    }
}

fn config() -> EngineConfig {
    EngineConfig {
        block_frames: BLOCK,
        sample_rate: SAMPLE_RATE as u32,
        input_channels: 1,
        output_channels: 1,
    }
}

/// 把 taps 送进 host 的 crossover FIR 路径，用单频正弦测复频响。
/// 返回 (幅度, 相位弧度)，相位按 y = |H| sin(wn + phi) 定义。
fn measure(taps: &[f32], frequency: f64) -> (f64, f64) {
    let mut graph =
        PlanGraph::compile(&plan(taps), &config(), &AdmissionLimits::default()).expect("compile");
    let mut input = vec![0.0f32; FRAMES];
    for (frame, slot) in input.iter_mut().enumerate() {
        *slot = (2.0 * PI * frequency * frame as f64 / SAMPLE_RATE).sin() as f32 * AMPLITUDE as f32;
    }
    let mut output = vec![0.0f32; FRAMES];
    graph.process(&input, &mut output);
    let start = SETTLE;
    let end = FRAMES - SETTLE;
    let mut scc = 0.0;
    let mut sss = 0.0;
    let mut scs = 0.0;
    let mut syc = 0.0;
    let mut sys = 0.0;
    for (frame, sample) in output.iter().enumerate().take(end).skip(start) {
        let phase = 2.0 * PI * frequency * frame as f64 / SAMPLE_RATE;
        let (c, s) = (phase.cos(), phase.sin());
        let value = f64::from(*sample);
        scc += c * c;
        sss += s * s;
        scs += c * s;
        syc += value * c;
        sys += value * s;
    }
    let det = scc * sss - scs * scs;
    let a = (syc * sss - sys * scs) / det;
    let b = (sys * scc - syc * scs) / det;
    // y = a*cos + b*sin = |H| sin(wn + phi)  =>  |H| = hypot(a, b)，phi = atan2(a, b)。
    ((a * a + b * b).sqrt(), a.atan2(b))
}

/// 同一组 f32 系数的解析复响应 H(f) = sum h[k] e^{-j w k}。
fn analytic(taps: &[f32], frequency: f64) -> (f64, f64) {
    let mut re = 0.0;
    let mut im = 0.0;
    for (index, tap) in taps.iter().enumerate() {
        let phase = 2.0 * PI * frequency * index as f64 / SAMPLE_RATE;
        re += f64::from(*tap) * phase.cos();
        im -= f64::from(*tap) * phase.sin();
    }
    (re.hypot(im), im.atan2(re))
}

fn wrap(mut degrees: f64) -> f64 {
    while degrees > 180.0 {
        degrees -= 360.0;
    }
    while degrees < -180.0 {
        degrees += 360.0;
    }
    degrees
}

/// BLOCKED 占位：缺设计接口，见文件头。运行时 panic 并列出缺什么，不伪造目标曲线。
#[test]
#[ignore = "BLOCKED：缺混合相位 FIR 设计接口（khaen-designer 不在 khaen-host 依赖里，见文件头）"]
fn mixed_phase_fir_design_error_target_line() {
    let taps = mixed_phase_taps();
    // 仍然把「实现」这一侧量出来，方便接上设计器后直接对比：
    for &frequency in &[200.0, 1_000.0, 3_000.0] {
        let (measured, measured_phase) = measure(&taps, frequency);
        let (expected, expected_phase) = analytic(&taps, frequency);
        println!(
            "{frequency:>7.0} Hz | 实测 {:+.6} dB / {:+.5}° | 解析 {:+.6} dB / {:+.5}°",
            20.0 * ((measured / AMPLITUDE) / expected).log10(),
            wrap((measured_phase - expected_phase).to_degrees()),
            20.0 * expected.log10(),
            wrap(expected_phase.to_degrees())
        );
    }
    panic!(
        "BLOCKED: 缺「设计目标 -> 混合相位 FIR taps」的设计接口。\n  \
         需要：crates/host/Cargo.toml 的 [dev-dependencies] 加 khaen-designer；\n  \
         然后用 khaen_designer::corrected::design 以显式复数目标造 taps 再跑本测试。\n  \
         khaen-calibration 只有 compile_fir_plan（taps -> 方案），没有设计接口。"
    );
}

/// 回归线（**不是设计验收**）：只测 FIR 卷积路径的实现误差。
#[test]
fn mixed_phase_fir_convolution_matches_its_coefficients() {
    let taps = mixed_phase_taps();
    let asymmetry = (0..TAPS)
        .map(|index| (taps[index] - taps[TAPS - 1 - index]).abs())
        .fold(0.0f32, f32::max);
    println!(
        "\n混合相位 FIR 实现误差（{TAPS} taps，非对称性 max|h[i]-h[n-1-i]| = {asymmetry:.4}）"
    );
    println!(
        "{:>9} | {:>11} | {:>14} | {:>14}",
        "频率Hz", "解析幅度dB", "幅度误差dB", "相位误差°"
    );
    let mut worst_gain = 0.0f64;
    let mut worst_phase = 0.0f64;
    for &frequency in &[50.0, 100.0, 200.0, 500.0, 1_000.0, 2_000.0] {
        let (measured, measured_phase) = measure(&taps, frequency);
        let (expected, expected_phase) = analytic(&taps, frequency);
        let gain_error = 20.0 * ((measured / AMPLITUDE) / expected).log10();
        let phase_error = wrap((measured_phase - expected_phase).to_degrees());
        println!(
            "{frequency:>9.0} | {:>+11.4} | {:>14.3e} | {:>14.3e}",
            20.0 * expected.log10(),
            gain_error,
            phase_error
        );
        worst_gain = worst_gain.max(gain_error.abs());
        worst_phase = worst_phase.max(phase_error.abs());
    }
    println!("（解析 = 同一组 f32 系数的 DFT；本测试只测实现，设计算法验收见 BLOCKED 占位）");
    assert!(
        worst_gain < 0.01,
        "FIR 卷积幅度误差实测 {worst_gain:.6} dB，阈值 0.01 dB（实现路径，不是设计验收）"
    );
    assert!(
        worst_phase < 1.0,
        "FIR 卷积相位误差实测 {worst_phase:.6}°，阈值 1°（实现路径，不是设计验收）"
    );
}
