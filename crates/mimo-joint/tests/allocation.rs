#![allow(clippy::needless_range_loop)]

//! 预算分配回归：逐路 IRLS 不得比全局缩放差；硬失效/低支援必须真的不承担抵消；
//! 逐路预算必须被真正执行（历史实现只在报告里算余量，缩放根本不看 per_lane_dbfs）。

use khaen_mimo_joint::{solve_joint_with, Allocation, Budget, JointConfig, Weighting};

const FS: f64 = 48_000.0;
const NF: usize = 1 << 13;

/// 5 条合成 plant：模态振铃 + 每只延时不同（让各喇叭的增益需求天然拉开）。
fn plants() -> Vec<Vec<f64>> {
    let mut out = Vec::new();
    for j in 0..5usize {
        let delay = 20 + 7 * j;
        let amp = 0.2 + 0.05 * j as f64;
        let mut h = vec![0.0f64; NF / 4 + 128];
        for i in 0..NF / 4 {
            let t = i as f64 / FS;
            let damp = (-t / 0.20).exp();
            let mut v = 0.0;
            for (k, fq) in [62.0f64, 118.0, 168.0].iter().enumerate() {
                v += (0.5 + 0.25 * k as f64) * (2.0 * std::f64::consts::PI * fq * t).sin();
            }
            h[delay + i] = amp * damp * v;
        }
        out.push(h);
    }
    out
}

fn cfg() -> JointConfig {
    JointConfig {
        fs: FS,
        n_fft: NF,
        filter_len: 1024,
        lookahead: 256,
        iterations: 16,
        budget: Budget {
            max_peak_dbfs: 0.0,
            content_peak_dbfs: -20.0,
            per_lane_dbfs: None,
        },
        level_db: None,
        ..JointConfig::default()
    }
}

/// 某只喇叭**非对角**（i != j）的修正滤波器最大系数；对角是直通，本来就非零。
fn max_abs_offdiag(v: &[Vec<f64>], lane: usize) -> f64 {
    let mut m = 0.0f64;
    for (i, src) in v.iter().enumerate() {
        if i == lane {
            continue;
        }
        for t in src {
            if t.abs() > m {
                m = t.abs();
            }
        }
    }
    m
}

fn max_abs_all_offdiag(v: &[Vec<Vec<f64>>]) -> f64 {
    (0..v.len())
        .map(|j| max_abs_offdiag(&v[j], j))
        .fold(0.0f64, f64::max)
}

/// 判据（目标原文）：逐路分配的电平必须 >= 全局缩放解。
/// 求解器内部会把全局解也算一遍取好的那个，所以这是**构造性保证**，不是碰运气。
#[test]
fn per_lane_never_worse_than_global() {
    let p = plants();
    let c = cfg();
    let g = solve_joint_with(
        &p,
        &c,
        &Allocation {
            weighting: Weighting::Global,
            ..Allocation::default()
        },
    )
    .unwrap();
    let l = solve_joint_with(
        &p,
        &c,
        &Allocation {
            weighting: Weighting::PerLane,
            ..Allocation::default()
        },
    )
    .unwrap();
    assert!(
        l.level_db >= g.level_db,
        "逐路分配不得低于全局缩放：per-lane {:.3} vs global {:.3} dB",
        l.level_db,
        g.level_db
    );
}

#[test]
fn disabled_lane_carries_no_cancellation() {
    let p = plants();
    let c = cfg();
    let s = solve_joint_with(
        &p,
        &c,
        &Allocation {
            disabled: vec![4],
            ..Allocation::default()
        },
    )
    .unwrap();
    let m = max_abs_offdiag(&s.filters[4], 4);
    assert!(
        m < 1e-12,
        "被关掉的喇叭不许有任何抵消滤波器，实测最大系数 {m:e}"
    );
}

#[test]
fn zero_support_is_pure_passthrough() {
    let p = plants();
    let c = cfg();
    let s = solve_joint_with(
        &p,
        &c,
        &Allocation {
            support: 0.0,
            ..Allocation::default()
        },
    )
    .unwrap();
    let m = max_abs_all_offdiag(&s.filters);
    assert!(m < 1e-9, "support=0 时非对角修正应≈0，实测最大 {m:e}");
}

#[test]
fn per_lane_budget_is_actually_enforced() {
    let p = plants();
    let mut c = cfg();
    // 逐路上限故意错开，检查每一路都落在自己的线上
    c.budget.per_lane_dbfs = Some(vec![-2.0, -6.0, 0.0, -11.0, -16.0]);
    let s = solve_joint_with(&p, &c, &Allocation::default()).unwrap();
    for j in 0..5 {
        let lim = c.budget.per_lane_dbfs.as_ref().unwrap()[j];
        let got = s.lane_peak_dbfs[j];
        assert!(
            got <= lim + 1e-6,
            "lane {j} 超预算：需求 {got:.2} dBFS > 上限 {lim:.2} dBFS"
        );
    }
}

/// 配置不许静默失效：support 越界要报错，而不是悄悄钳到 1。
#[test]
fn out_of_range_support_is_an_error() {
    let p = plants();
    let c = cfg();
    let e = solve_joint_with(
        &p,
        &c,
        &Allocation {
            support: 1.5,
            ..Allocation::default()
        },
    );
    assert!(e.is_err(), "support=1.5 必须报错，不许静默钳位");
}

/// 配置不许静默失效：warmup >= iterations 会让逐路分配一声不响地被跳过。
#[test]
fn warmup_at_or_above_iterations_is_an_error() {
    let p = plants();
    let c = cfg();
    let e = solve_joint_with(
        &p,
        &c,
        &Allocation {
            weighting: Weighting::PerLane,
            warmup: c.iterations,
            ..Allocation::default()
        },
    );
    assert!(
        e.is_err(),
        "warmup >= iterations 必须报错，否则分配被静默跳过"
    );
}

/// 逐频段预算必须真的生效：给更紧的频段上限，电平只能降不能升。
#[test]
fn band_cap_lowers_level() {
    let p = plants();
    let c = cfg();
    let open = solve_joint_with(&p, &c, &Allocation::default()).unwrap();
    let capped = solve_joint_with(
        &p,
        &c,
        &Allocation {
            band_caps: vec![(40.0, 120.0, 6.0)],
            ..Allocation::default()
        },
    )
    .unwrap();
    assert!(
        capped.level_db < open.level_db - 1e-6,
        "频段上限 6 dB 应当压低电平：capped {:.3} vs open {:.3}",
        capped.level_db,
        open.level_db
    );
}
