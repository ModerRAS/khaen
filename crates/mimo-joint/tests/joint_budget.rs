// 测试里的 FFT/矩阵核对同样用下标循环（与 crate 主体的口径一致）。
#![allow(clippy::needless_range_loop)]

//! 数值回归：联合求解在「逐列独立会炸 +40 dB」的工况下必须给出可行解。
//!
//! 这些测试不碰文件、不碰设备：全部用合成 plant（延迟不同的模态振铃 +
//! 一个所有喇叭共有的深陷波——正是真机上「四路抵消滤波器叠加」的原因）。

use khaen_mimo_joint::{solve_joint, Budget, JointConfig, JointError};
use realfft::num_complex::Complex;
use realfft::RealFftPlanner;

const FS: f64 = 48_000.0;
const NF: usize = 1 << 15;

fn rfft(x: &[f64]) -> Vec<Complex<f64>> {
    let mut planner = RealFftPlanner::<f64>::new();
    let plan = planner.plan_fft_forward(NF);
    let mut buf = vec![0.0f64; NF];
    let take = x.len().min(NF);
    buf[..take].copy_from_slice(&x[..take]);
    let mut out = vec![Complex::new(0.0, 0.0); NF / 2 + 1];
    let mut scratch = vec![Complex::new(0.0, 0.0); plan.get_scratch_len()];
    plan.process_with_scratch(&mut buf, &mut out, &mut scratch)
        .unwrap();
    out
}

fn irfft(spec: &[Complex<f64>]) -> Vec<f64> {
    let mut planner = RealFftPlanner::<f64>::new();
    let plan = planner.plan_fft_inverse(NF);
    let mut s = spec.to_vec();
    let mut out = vec![0.0f64; NF];
    let mut scratch = vec![Complex::new(0.0, 0.0); plan.get_scratch_len()];
    plan.process_with_scratch(&mut s, &mut out, &mut scratch)
        .unwrap();
    let k = 1.0 / NF as f64;
    out.iter_mut().for_each(|v| *v *= k);
    out
}

/// 5 条合成 plant：不同延迟 + 三个模态 + 一个**所有喇叭共有**的深陷波（118 Hz）。
///
/// 共有的陷波是「逐列设计爆炸」的根：R(f)=Σ|H_j|² 在该频点趋近 0，
/// 抵消滤波器的分母随之趋近 0，逐列解的行和增益就会冲到 +40 dB 量级。
fn synthetic_plants() -> Vec<Vec<f64>> {
    // Δ=256 采样 → 梳状滤波在 93.75 Hz（= 64 * df，正好落在 bin 上）严格为 0。
    let delta = 256usize;
    let mut out = Vec::new();
    for j in 0..5usize {
        let delay = 30 + 9 * j; // 采样：每只到达时间不同
        let amp = 0.20 + 0.03 * j as f64;
        let mut base = vec![0.0f64; NF / 4 + 128];
        for i in 0..NF / 4 {
            let t = i as f64 / FS;
            let damp = (-t / 0.25).exp();
            let mut v = 0.0;
            for (k, fq) in [62.0f64, 93.75, 168.0].iter().enumerate() {
                v += (0.5 + 0.25 * k as f64) * (2.0 * std::f64::consts::PI * fq * t).sin();
            }
            base[delay + i] = amp * damp * v;
        }
        if j == 0 {
            // 第 0 只：在 f0 处最强（不留陷波）
            out.push(base);
        } else {
            // 其余四只：延迟复制相加 = 梳状滤波，在 f0（93.75 Hz）处严格为 0。
            // 于是「第 0 只发声、其余四只抵消」那一列的 R(f0)=Σ_{j≠0}|H_j|² → 0，
            // 抵消滤波器在 f0 处爆掉——这就是真机 +40 dB 的机制。
            let mut h = vec![0.0f64; NF / 2];
            for i in 0..base.len() {
                h[i] += base[i];
                if i + delta < h.len() {
                    // 0.995 而不是 1.0：陷波不是严格 0 而是 -46 dB。
                    // 真机上 R(f) 也是「很小但不为 0」，逐列解在这里被 1/R 放大。
                    h[i + delta] += 0.995 * base[i];
                }
            }
            out.push(h);
        }
    }
    out
}

fn cfg(budget_db: f64) -> JointConfig {
    JointConfig {
        fs: FS,
        n_fft: NF,
        filter_len: 2400 + 8000,
        lookahead: 2400,
        band_lo: 45.0,
        band_hi: 230.0,
        ramp_lo: 5.0,
        ramp_hi: 30.0,
        eval_lo: 50.0,
        eval_hi: 200.0,
        budget: Budget {
            max_peak_dbfs: budget_db,
            content_peak_dbfs: -14.0,
            per_lane_dbfs: None,
        },
        iterations: 24,
        ..JointConfig::default()
    }
}

/// 复现「逐列独立」的行和增益需求：第 k 列让 k 发声、其余四只抵消，
/// 然后把五列的抵消滤波器逐路相加（δ + Σ_{k≠j} c_j^(k)），取最大频响峰值。
fn per_column_row_sum_gain_db(plants: &[Vec<f64>]) -> f64 {
    let n = plants.len();
    let h: Vec<Vec<Complex<f64>>> = plants.iter().map(|p| rfft(p)).collect();
    let bins = NF / 2 + 1;
    let df = FS / NF as f64;
    let band_lo = 45.0;
    let band_hi = 230.0;
    let rise_end = band_lo + 5.0;
    let fall_start = band_hi - 30.0;
    let w = |f: f64| -> f64 {
        if f <= band_lo || f >= band_hi {
            0.0
        } else if f < rise_end {
            0.5 - 0.5 * (std::f64::consts::PI * (f - band_lo) / 5.0).cos()
        } else if f <= fall_start {
            1.0
        } else {
            0.5 + 0.5 * (std::f64::consts::PI * (f - fall_start) / 30.0).cos()
        }
    };
    let lookahead = 2400;
    let mut row_spec = vec![vec![Complex::new(0.0, 0.0); bins]; n];
    for j in 0..n {
        row_spec[j][0] = Complex::new(1.0, 0.0); // 直通
    }
    for k in 0..n {
        let mut r = vec![0.0f64; bins];
        for j in 0..n {
            if j == k {
                continue;
            }
            for b in 0..bins {
                r[b] += h[j][b].norm_sqr();
            }
        }
        let mut rmax: f64 = 0.0;
        for (b, rb) in r.iter().enumerate() {
            let f = b as f64 * df;
            if (50.0..=200.0).contains(&f) && *rb > rmax {
                rmax = *rb;
            }
        }
        let lam2 = 1e-6 * rmax.max(1e-30);
        for j in 0..n {
            if j == k {
                continue;
            }
            let mut t = vec![Complex::new(0.0, 0.0); bins];
            for (b, tb) in t.iter_mut().enumerate() {
                let f = b as f64 * df;
                let ang = -2.0 * std::f64::consts::PI * f * lookahead as f64 / FS;
                *tb = Complex::new(ang.cos(), ang.sin()) * w(f);
            }
            let mut c = vec![Complex::new(0.0, 0.0); bins];
            for b in 0..bins {
                let f = b as f64 * df;
                let e = t[b] - h[k][b];
                let s = h[j][b];
                let d = r[b] + lam2;
                let g = s.conj() * e / d * w(f);
                c[b] = g;
            }
            let ctime = irfft(&c);
            // 行和直接加频域（等价于 δ + Σc 的 FIR 之和）
            let cf = rfft(&ctime[..2400 + 8000]);
            for b in 0..bins {
                row_spec[j][b] += cf[b];
            }
        }
    }
    let mut g: f64 = 0.0;
    for row in &row_spec {
        for v in row {
            g = g.max(v.norm());
        }
    }
    20.0 * g.max(1e-300).log10()
}

/// 联合求解给出的解，其每路复合峰值必须真的不超预算（用独立 FFT 复核，不信自报）。
fn measured_row_sum_gain_db(sol: &khaen_mimo_joint::JointSolution) -> Vec<f64> {
    let n = sol.filters.len();
    let bins = NF / 2 + 1;
    let mut out = vec![0.0f64; n];
    for j in 0..n {
        let mut row = vec![Complex::new(0.0, 0.0); bins];
        for f in &sol.filters[j] {
            let s = rfft(&f[..]);
            for b in 0..bins {
                row[b] += s[b];
            }
        }
        out[j] = 20.0
            * row
                .iter()
                .fold(0.0f64, |m, v| m.max(v.norm()))
                .max(1e-300)
                .log10();
    }
    out
}

#[test]
fn per_column_blowup_is_infeasible_but_joint_is_feasible() {
    let plants = synthetic_plants();
    // 1) 逐列设计在同播时的行和增益需求（今天的 +40 dB 现象）
    let naive = per_column_row_sum_gain_db(&plants);
    assert!(
        naive > 20.0,
        "合成 plant 没有复现逐列的增益爆炸（{naive:.1} dB），测试前提不成立"
    );
    // 2) 联合求解在 -14 dBFS 预算（允许 0 dB 提升）下必须可行
    let sol = solve_joint(&plants, &cfg(-14.0)).expect("联合求解失败");
    assert!(sol.feasible, "联合求解在 -14 dBFS 预算下不可行");
    let measured = measured_row_sum_gain_db(&sol);
    for (j, g) in measured.iter().enumerate() {
        assert!(
            *g <= 0.2,
            "lane {j} 复合增益 {g:.2} dB 超过 0 dB 预算（自报 {:.2} dB）",
            sol.lane_gain_db[j]
        );
        assert!(
            sol.lane_peak_dbfs[j] <= -14.0 + 0.2,
            "lane {j} 峰值需求 {:.2} dBFS 超预算",
            sol.lane_peak_dbfs[j]
        );
    }
    // 3) 响应偏差必须**如实报出来**（有限、非负）。合成 plant 的 4 只抵消通道在 f0
    //    处是 -46 dB 陷波，那里没有任何喇叭能补上能量（物理上做不到），所以偏差就是
    //    很大；这一项用来暴露边界，不用它当可行性判据（可行性 = 预算 + 电平）。
    for (i, d) in sol.response_dev_db.iter().enumerate() {
        assert!(d.is_finite() && *d >= 0.0, "源 {i} 响应偏差异常 {d}");
    }
    for (i, d) in sol.response_dev_rms_db.iter().enumerate() {
        assert!(d.is_finite() && *d >= 0.0, "源 {i} RMS 偏差异常 {d}");
    }
    // 4) 联合解的增益需求应远低于逐列
    let joint = measured.iter().cloned().fold(f64::MIN, f64::max);
    assert!(
        joint < naive - 15.0,
        "联合解没有把行和增益降下来（逐列 {naive:.1} dB / 联合 {joint:.1} dB）"
    );
}

#[test]
fn relaxing_budget_gains_about_eight_db() {
    let plants = synthetic_plants();
    let tight = solve_joint(&plants, &cfg(-14.0)).unwrap();
    let loose = solve_joint(&plants, &cfg(-6.0)).unwrap();
    let gain = loose.level_db - tight.level_db;
    assert!(
        (gain - 8.0).abs() < 1.0,
        "-14 → -6 dBFS 的电平提升应约 8 dB，实测 {gain:.2} dB"
    );
    assert!(loose.level_db > tight.level_db);
}

#[test]
fn requested_level_above_reachable_is_reported_infeasible() {
    let plants = synthetic_plants();
    let mut c = cfg(-14.0);
    let sol = solve_joint(&plants, &c).unwrap();
    c.level_db = Some(sol.max_level_db + 6.0);
    let req = solve_joint(&plants, &c).unwrap();
    assert!(!req.feasible, "要求超过可达电平却报 feasible");
    assert!((req.level_db - sol.max_level_db).abs() < 1e-9);
}

#[test]
fn solution_scales_linearly_with_level() {
    let plants = synthetic_plants();
    let base = solve_joint(&plants, &cfg(-14.0)).unwrap();
    let mut c = cfg(-14.0);
    c.level_db = Some(base.max_level_db - 6.0);
    let lower = solve_joint(&plants, &c).unwrap();
    let ratio = 10f64.powf(-6.0 / 20.0);
    let a = &base.filters[0][0];
    let b = &lower.filters[0][0];
    for (x, y) in a.iter().zip(b.iter()) {
        if x.abs() > 1e-12 {
            assert!((y / x - ratio).abs() < 1e-3, "缩放不是线性的: {x} -> {y}");
        }
    }
}

#[test]
fn bad_config_and_bad_plants_are_errors() {
    let plants = synthetic_plants();
    let mut c = cfg(-14.0);
    c.n_fft = 1000;
    assert!(matches!(
        solve_joint(&plants, &c),
        Err(JointError::BadConfig(_))
    ));
    let mut c = cfg(-14.0);
    c.filter_len = c.n_fft + 1;
    assert!(matches!(
        solve_joint(&plants, &c),
        Err(JointError::BadConfig(_))
    ));
    assert!(matches!(
        solve_joint(&[], &cfg(-14.0)),
        Err(JointError::BadPlants(_))
    ));
    let mut bad = plants.clone();
    bad[2][5] = f64::NAN;
    assert!(matches!(
        solve_joint(&bad, &cfg(-14.0)),
        Err(JointError::BadPlants(_))
    ));
}
