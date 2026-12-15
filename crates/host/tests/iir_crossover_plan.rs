//! 验证 daemon 侧"IIR 分频 + 热/结构分离"目标形态的 plan 能过 admission 并往返一致。
//!
//! 目的（对应 HANDOFF/20261209-khaen-engine-plan-and-params §13 A 段）：
//! 1. lanes = DAC 数、folds 承载全部路由增益、routing 用 identity —— 能否被接收；
//! 2. LR4 用 2 段 biquad 放在 protection.peq —— 能否被接收且延迟不增加；
//! 3. 延迟公式：IIR 时 crossover=0；FIR 1024 taps 时 crossover=(1024-1)/2=511。

use khaen_core::plan::{
    ContentSection, CrossoverFilter, CrossoverSection, Fold, MatrixSection, PeqSection, Plan,
    ProtectionEntry, ProtectionSection, RoutingSection,
};

const FS: u32 = 48_000;
const BLOCK: u32 = 128;
const LANES: u16 = 22;
const IN_CH: u16 = 2;

/// RBJ 二阶低通 / 高通（a0 归一化）。
fn rbj(kind: char, fc: f64, q: f64) -> PeqSection {
    let w0 = 2.0 * std::f64::consts::PI * fc / FS as f64;
    let (sin, cos) = (w0.sin(), w0.cos());
    let alpha = sin / (2.0 * q);
    let (b0, b1, b2, a0, a1, a2) = if kind == 'l' {
        let c = 1.0 - cos;
        ((c) / 2.0, c, c / 2.0, 1.0 + alpha, -2.0 * cos, 1.0 - alpha)
    } else {
        let c = 1.0 + cos;
        ((c) / 2.0, -c, c / 2.0, 1.0 + alpha, -2.0 * cos, 1.0 - alpha)
    };
    PeqSection {
        b0: (b0 / a0) as f32,
        b1: (b1 / a0) as f32,
        b2: (b2 / a0) as f32,
        a1: (a1 / a0) as f32,
        a2: (a2 / a0) as f32,
    }
}

/// Linkwitz-Riley 4 阶 = 两级 Butterworth² 级联（Q=0.7071、0.5）。
fn lr4(kind: char, fc: f64) -> Vec<PeqSection> {
    vec![
        rbj(kind, fc, std::f64::consts::FRAC_1_SQRT_2),
        rbj(kind, fc, 0.5),
    ]
}

fn content() -> ContentSection {
    // 22 个 lane，每个 lane 只从 1~2 个输入通道取信号（示例：L/R 直连 + 低音炮求和）。
    let mut folds = Vec::new();
    for lane in 0..LANES {
        let src = lane % IN_CH; // 0 或 1
        folds.push(Fold {
            src,
            dst: lane,
            gain: 1.0,
            filter: None,
        });
    }
    folds.push(Fold {
        src: 0,
        dst: 3,
        gain: 0.501_187_2,
        filter: None,
    }); // L → 炮：-6 dB
    folds.push(Fold {
        src: 1,
        dst: 3,
        gain: 0.501_187_2,
        filter: None,
    }); // R → 炮：-6 dB
    ContentSection {
        in_channels: IN_CH,
        out_lanes: LANES,
        folds,
    }
}

fn matrix_identity() -> MatrixSection {
    let n = LANES as usize;
    let mut coeffs = vec![0.0f32; n * n];
    for i in 0..n {
        coeffs[i * n + i] = 1.0;
    }
    MatrixSection {
        bands: Vec::new(),
        rows: LANES,
        cols: LANES,
        decimation: 1,
        interpolation: 1,
        taps: 1,
        coeffs,
    }
}

fn routing_identity() -> RoutingSection {
    RoutingSection {
        dac_channels: LANES,
        routes: (0..LANES).map(|lane| (lane, lane)).collect(),
    }
}

fn base_plan() -> Plan {
    Plan {
        post_fir: None,
        block_size: BLOCK,
        sample_rate: FS,
        content: Some(content()),
        crossover: None,
        matrix: Some(matrix_identity()),
        protection: None,
        routing: Some(routing_identity()),
    }
}

/// IIR 形态：LR4 高通挂主箱 lane(0..2)、LR4 低通挂炮 lane(3)，用户延迟 40 ms 给 lane 5。
fn iir_plan() -> Plan {
    let mut entries = Vec::new();
    for lane in 0..LANES {
        let peq = match lane {
            0..=2 => lr4('h', 80.0),
            3 => lr4('l', 80.0),
            _ => Vec::new(),
        };
        // LR2 示例：lane 4 只有一段（Q=0.7071），并演示自动反相后的最终极性
        let (peq, polarity) = if lane == 4 {
            (vec![rbj('h', 80.0, std::f64::consts::FRAC_1_SQRT_2)], -1i8)
        } else {
            (peq, 1i8)
        };
        entries.push(ProtectionEntry {
            lane,
            delay: if lane == 5 { 1_920 } else { 0 }, // 40 ms @48k
            polarity,
            gain_db: 0.0,
            peq,
        });
    }
    let mut plan = base_plan();
    plan.protection = Some(ProtectionSection {
        lanes: LANES,
        entries,
    });
    plan
}

/// FIR 形态：炮 lane 用 1024 taps 线性相位 FIR。
fn fir_plan() -> Plan {
    let mut plan = base_plan();
    plan.crossover = Some(CrossoverSection {
        lanes: LANES,
        filters: vec![CrossoverFilter::fir(3, vec![1.0e-4f32; 1024])],
    });
    plan
}

fn assert_roundtrip(plan: &Plan) -> Vec<u8> {
    let bytes = plan.encode_checked().expect("canonical encode");
    let decoded = Plan::decode(&bytes).expect("decode");
    let again = decoded.encode_checked().expect("re-encode");
    assert_eq!(bytes, again, "canonical round-trip must be byte-identical");
    bytes
}

#[test]
fn iir_crossover_plan_is_admitted_without_extra_latency() {
    let plan = iir_plan();
    let bytes = assert_roundtrip(&plan);
    let admission = khaen_host::admission::admit(&plan, &Default::default());
    assert!(admission.accepted, "{}", admission.summary());
    // IIR 分频不引入 crossover 延迟；只剩矩阵(1 tap→0) + 用户 40 ms
    assert_eq!(admission.budget.latency_samples, 1_920);
    assert_eq!(admission.budget.lanes, LANES);
    println!(
        "iir ok: bytes={} budget={:?}",
        bytes.len(),
        admission.budget
    );
}

#[test]
fn fir_crossover_plan_costs_half_a_tap_of_latency() {
    let plan = fir_plan();
    let bytes = assert_roundtrip(&plan);
    let admission = khaen_host::admission::admit(&plan, &Default::default());
    assert!(admission.accepted, "{}", admission.summary());
    // (1024-1)/2 = 511，矩阵 1 tap → 0，用户延迟未设 → 0
    assert_eq!(admission.budget.latency_samples, 511);
    println!(
        "fir ok: bytes={} budget={:?}",
        bytes.len(),
        admission.budget
    );
}

#[test]
fn peq_sections_are_counted_toward_coefficients() {
    let plan = iir_plan();
    let admission = khaen_host::admission::admit(&plan, &Default::default());
    let peq_sections: u64 = plan
        .protection
        .as_ref()
        .unwrap()
        .entries
        .iter()
        .map(|e| e.peq.len() as u64)
        .sum();
    assert!(peq_sections > 0);
    assert!(admission.budget.coefficients >= peq_sections * 5);
}
