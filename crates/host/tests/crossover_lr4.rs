//! 处理链自身失真 · 第 2 项：LR4 分频互补对相加。
//!
//! 用合成正弦，走**真实 IIR 运行时**（`CrossoverFilter::iir` → `CrossoverStage`），
//! 在分频点 ±1/3 oct 内比较「实测 LP+HP 复数和」与「系数解析响应的复数和」：
//! 幅度残差与相位残差都必须落在阈值内，失败信息带实测数字。
//!
//! 阈值（100 dB 口径，lead 2026-12-11 收紧）：
//! - 幅度残差 < 0.01 dB、相位残差 < 1°；
//! - 0.01 dB 远低于可闻阈值，同时高于 f32 单精度在 0 dB 附近的数值噪声（约 1e-6 相对量），
//!   因此它测的是实现，不是量化；当前实测余量约 330 倍（3e-5 dB），所以本项**一条测试即达标**，
//!   不需要再拆回归线；
//! - 分频点 ±1/3 oct 是 LR4 相位变化最快、互补性最容易被实现误差破坏的区间。

use std::f64::consts::PI;

use khaen_core::plan::{
    ContentSection, CrossoverFilter, CrossoverSection, Fold, MatrixSection, PeqSection, Plan,
    RoutingSection,
};
use khaen_host::{AdmissionLimits, EngineConfig, PlanGraph, Processor};

const SAMPLE_RATE: f64 = 48_000.0;
const FRAMES: usize = 16384;
const BLOCK: usize = 64;
const LANES: usize = 2;
const CROSSOVER_HZ: f64 = 200.0;
const AMPLITUDE: f64 = 0.5;

/// RBJ 2nd-order 低通/高通（a0 已归一化）。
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

/// LR4 = 两个 Q=0.7071 的二阶 Butterworth 级联。
fn lr4(kind: char) -> Vec<PeqSection> {
    let q = std::f64::consts::FRAC_1_SQRT_2;
    vec![biquad(kind, CROSSOVER_HZ, q), biquad(kind, CROSSOVER_HZ, q)]
}

fn plan() -> Plan {
    let mut coeffs = vec![0.0f32; LANES * LANES];
    for lane in 0..LANES {
        coeffs[lane * LANES + lane] = 1.0;
    }
    Plan {
        post_fir: None,
        block_size: BLOCK as u32,
        sample_rate: SAMPLE_RATE as u32,
        content: Some(ContentSection {
            in_channels: LANES as u16,
            out_lanes: LANES as u16,
            folds: (0..LANES)
                .map(|lane| Fold {
                    src: lane as u16,
                    dst: lane as u16,
                    gain: 1.0,
                    filter: None,
                })
                .collect(),
        }),
        crossover: Some(CrossoverSection {
            lanes: LANES as u16,
            filters: vec![
                CrossoverFilter::iir(0, lr4('l'), false),
                CrossoverFilter::iir(1, lr4('h'), false),
            ],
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

fn config() -> EngineConfig {
    EngineConfig {
        block_frames: BLOCK,
        sample_rate: SAMPLE_RATE as u32,
        input_channels: LANES,
        output_channels: LANES,
    }
}

/// 复数（实部, 虚部）——只用于解析响应。
#[derive(Clone, Copy)]
struct C(f64, f64);

impl C {
    fn mul(self, other: C) -> C {
        C(
            self.0 * other.0 - self.1 * other.1,
            self.0 * other.1 + self.1 * other.0,
        )
    }
    fn add(self, other: C) -> C {
        C(self.0 + other.0, self.1 + other.1)
    }
    fn div(self, other: C) -> C {
        let den = other.0 * other.0 + other.1 * other.1;
        C(
            (self.0 * other.0 + self.1 * other.1) / den,
            (self.1 * other.0 - self.0 * other.1) / den,
        )
    }
    fn magnitude(self) -> f64 {
        (self.0 * self.0 + self.1 * self.1).sqrt()
    }
    fn phase_deg(self) -> f64 {
        self.1.atan2(self.0).to_degrees()
    }
}

/// 单个 biquad 在频率 f 处 H(e^{jw}) = (b0 + b1 z^-1 + b2 z^-2) / (1 + a1 z^-1 + a2 z^-2)。
fn biquad_response(section: &PeqSection, frequency: f64) -> C {
    let w = 2.0 * PI * frequency / SAMPLE_RATE;
    let (cos1, sin1) = (w.cos(), -w.sin());
    let (cos2, sin2) = ((2.0 * w).cos(), -(2.0 * w).sin());
    let num = C(section.b0 as f64, 0.0)
        .add(C(section.b1 as f64, 0.0).mul(C(cos1, sin1)))
        .add(C(section.b2 as f64, 0.0).mul(C(cos2, sin2)));
    let den = C(1.0, 0.0)
        .add(C(section.a1 as f64, 0.0).mul(C(cos1, sin1)))
        .add(C(section.a2 as f64, 0.0).mul(C(cos2, sin2)));
    num.div(den)
}

fn cascade_response(sections: &[PeqSection], frequency: f64) -> C {
    sections
        .iter()
        .fold(C(1.0, 0.0), |acc, s| acc.mul(biquad_response(s, frequency)))
}

/// 最小二乘拟合单频，返回 (幅度, 相位弧度)。
fn fit(block: &[f32], frequency: f64, offset: usize) -> (f64, f64) {
    let mut scc = 0.0;
    let mut sss = 0.0;
    let mut scs = 0.0;
    let mut syc = 0.0;
    let mut sys = 0.0;
    for (index, value) in block.iter().enumerate() {
        // 相位基准必须落在流的绝对时间轴上（offset 是块首样本号），否则每个频率都会带一个
        // ω·offset 的常数偏差，看起来像巨大的相位残差。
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
    ((a * a + b * b).sqrt(), b.atan2(a))
}

fn wrap(degrees: f64) -> f64 {
    let mut value = degrees;
    while value > 180.0 {
        value -= 360.0;
    }
    while value < -180.0 {
        value += 360.0;
    }
    value
}

#[test]
fn lr4_complementary_pair_meets_thresholds() {
    let mut graph = PlanGraph::compile(&plan(), &config(), &AdmissionLimits::default())
        .expect("compile LR4 plan");
    let low = lr4('l');
    let high = lr4('h');
    let third_octave = 2.0f64.powf(1.0 / 3.0);
    let mut worst_gain = 0.0f64;
    let mut worst_phase = 0.0f64;
    println!("\nLR4 @ {CROSSOVER_HZ} Hz 互补对（实测 vs 解析）");
    println!(
        "{:>9} | {:>9} | {:>10} | {:>10} | {:>10}",
        "频率Hz", "理论幅度dB", "幅度残差dB", "相位残差°", ""
    );
    for factor in [-1.0, -0.5, 0.0, 0.5, 1.0] {
        let frequency = CROSSOVER_HZ * third_octave.powf(factor);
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
        let low_block: Vec<f32> = (start..end).map(|f| output[f * LANES]).collect();
        let high_block: Vec<f32> = (start..end).map(|f| output[f * LANES + 1]).collect();
        let (low_amp, low_phase) = fit(&low_block, frequency, start);
        let (high_amp, high_phase) = fit(&high_block, frequency, start);
        // 拟合模型是 `R·cos(ωn − θ)`，而输入是 `sin(ωn) = cos(ωn − 90°)`，
        // 因此 θ 与传函相角的关系是 θ = 90° − ∠H；先换回 ∠H 再做复数和，
        // 否则每个频率都会带 90° 的常数偏差。
        let low_h = (90.0 - low_phase.to_degrees()).to_radians();
        let high_h = (90.0 - high_phase.to_degrees()).to_radians();
        let measured = C(
            low_amp * low_h.cos() + high_amp * high_h.cos(),
            low_amp * low_h.sin() + high_amp * high_h.sin(),
        );
        let theory_low = cascade_response(&low, frequency);
        let theory_high = cascade_response(&high, frequency);
        let theory = theory_low.add(theory_high).mul(C(AMPLITUDE, 0.0));
        let gain_error = 20.0 * (measured.magnitude() / theory.magnitude()).log10();
        let phase_error = wrap(measured.phase_deg() - theory.phase_deg());
        let theory_db = 20.0 * (theory.magnitude() / AMPLITUDE).log10();
        println!(
            "{:>9.2} | {:>+9.4} | {:>+10.5} | {:>+10.5} |",
            frequency, theory_db, gain_error, phase_error
        );
        worst_gain = worst_gain.max(gain_error.abs());
        worst_phase = worst_phase.max(phase_error.abs());
    }
    assert!(
        worst_gain < 0.01,
        "互补对幅度残差实测 {worst_gain:.6} dB，阈值 0.01 dB"
    );
    assert!(
        worst_phase < 1.0,
        "互补对相位残差实测 {worst_phase:.6}°，阈值 1°"
    );
}
