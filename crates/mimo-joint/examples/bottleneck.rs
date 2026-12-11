#![allow(clippy::needless_range_loop)]

//! 瓶颈归属与降级代价：五只逐只剔除，看「预算占用」与「实际贡献」是否匹配。
//! 用法: cargo run --release -p khaen-mimo-joint --example bottleneck -- <plant_dir> [budget_db]

use khaen_mimo_joint::{
    solve_joint_with, Allocation, Budget, JointConfig, JointSolution, Weighting,
};

const FS: f64 = 48_000.0;

fn read_f64(path: &str) -> Vec<f64> {
    let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("读 {path}: {e}"));
    let n = bytes.len() / 8;
    (0..n)
        .map(|i| {
            let mut w = [0u8; 8];
            w.copy_from_slice(&bytes[i * 8..i * 8 + 8]);
            f64::from_le_bytes(w)
        })
        .collect()
}

/// 直接卷积（out 先清零）。
fn conv(a: &[f64], b: &[f64], out: &mut [f64]) {
    out.iter_mut().for_each(|v| *v = 0.0);
    for (i, ai) in a.iter().enumerate() {
        if *ai == 0.0 {
            continue;
        }
        for (j, bj) in b.iter().enumerate() {
            if i + j < out.len() {
                out[i + j] += ai * bj;
            }
        }
    }
}

/// 五路同播同一内容时的总响应 y = Σ_j conv(plant_j, row_j)。
fn total_response(plants: &[Vec<f64>], sol: &JointSolution) -> Vec<f64> {
    let n = plants[0].len() + sol.filters[0][0].len();
    let mut y = vec![0.0f64; n];
    let mut tmp = vec![0.0f64; n];
    for (j, plant) in plants.iter().enumerate() {
        let flen = sol.filters[j][0].len();
        let mut row = vec![0.0f64; flen];
        for src in &sol.filters[j] {
            for (t, v) in src.iter().enumerate() {
                row[t] += v;
            }
        }
        conv(plant, &row, &mut tmp);
        for (t, v) in tmp.iter().enumerate() {
            y[t] += v;
        }
    }
    y
}

fn peak_idx(y: &[f64]) -> usize {
    let mut bi = 0usize;
    let mut bv = 0.0f64;
    for (i, v) in y.iter().enumerate() {
        if v.abs() > bv {
            bv = v.abs();
            bi = i;
        }
    }
    bi
}

/// EDC（dB re 全段），参考点 = 峰值。
fn edc_at_ms(y: &[f64], idx: usize, ms: f64) -> f64 {
    let lag = (ms * FS / 1000.0) as usize;
    // 口径与 sound-lab metrics::edc_at 一致：分母是段首总能量（含峰前），不是从峰值起算。
    let total: f64 = y.iter().map(|v| v * v).sum();
    if total <= 0.0 {
        return -120.0;
    }
    let from = idx + lag;
    let rest: f64 = if from < y.len() {
        y[from..].iter().map(|v| v * v).sum()
    } else {
        0.0
    };
    10.0 * (rest.max(1e-300) / total).log10()
}

/// EDT = 6 x 到达 -10 dB 的时间（秒）。
fn edt_s(y: &[f64], idx: usize) -> f64 {
    let total: f64 = y[idx..].iter().map(|v| v * v).sum();
    if total <= 0.0 {
        return 0.0;
    }
    let mut acc = 0.0f64;
    for (k, v) in y[idx..].iter().enumerate() {
        acc += v * v;
        if 10.0 * (acc / total).log10() >= -10.0 {
            return 6.0 * k as f64 / FS;
        }
    }
    6.0 * y.len() as f64 / FS
}

/// 单频点 DFT 幅度（直接求和，够用）。
fn bin_mag_at(y: &[f64], f: f64) -> f64 {
    let w = 2.0 * std::f64::consts::PI * f / FS;
    let (mut re, mut im) = (0.0f64, 0.0f64);
    for (i, v) in y.iter().enumerate() {
        let ph = w * i as f64;
        re += v * ph.cos();
        im -= v * ph.sin();
    }
    (re * re + im * im).sqrt()
}

/// 低频延伸：相对 50–200 Hz 中位数下降 drop_db 的转折频率（Hz）。找不到返回 0。
fn extension_hz(y: &[f64], drop_db: f64) -> f64 {
    let mut band: Vec<f64> = Vec::new();
    let mut f = 50.0f64;
    while f <= 200.0 {
        band.push(bin_mag_at(y, f));
        f *= 1.05;
    }
    band.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let med = band[band.len() / 2].max(1e-300);
    let thresh = med * 10f64.powf(-drop_db / 20.0);
    let mut f = 200.0f64;
    while f > 10.0 {
        if bin_mag_at(y, f) < thresh {
            return f;
        }
        f -= 1.0;
    }
    0.0
}

fn main() {
    let mut args = std::env::args().skip(1);
    let dir = args
        .next()
        .unwrap_or_else(|| "C:/WorkSpace/Audio/tmp/_lead/out".to_string());
    let budget_db: f64 = args.next().and_then(|v| v.parse().ok()).unwrap_or(38.0);
    let plants: Vec<Vec<f64>> = (0..5)
        .map(|i| read_f64(&format!("{dir}/plant_{i}.f64")))
        .collect();
    let n_spk = plants.len();

    let mk = |disabled: Vec<usize>| {
        let cfg = JointConfig {
            budget: Budget {
                max_peak_dbfs: 0.0,
                content_peak_dbfs: -budget_db,
                per_lane_dbfs: None,
            },
            level_db: None,
            ..JointConfig::default()
        };
        let alloc = Allocation {
            weighting: Weighting::PerLane,
            disabled,
            ..Allocation::default()
        };
        solve_joint_with(&plants, &cfg, &alloc).expect("求解失败")
    };

    let base = mk((0..n_spk).collect());
    let full = mk(vec![]);

    let metrics = |s: &JointSolution| {
        let y = total_response(&plants, s);
        let idx = peak_idx(&y);
        (
            edc_at_ms(&y, idx, 50.0),
            edc_at_ms(&y, idx, 100.0),
            edt_s(&y, idx),
        )
    };
    let (b50, b100, bedt) = metrics(&base);
    let (f50, f100, fedt) = metrics(&full);

    println!("=== 瓶颈归属与降级代价（预测）===");
    println!("预算 {budget_db:.0} dB / 内容 -38 dBFS / 五路同播同一内容");
    println!("基线（不支援）: EDC50 {b50:.2} dB, EDC100 {b100:.2} dB, EDT {bedt:.3} s");
    println!("全开（5 只）  : EDC50 {f50:.2} dB, EDC100 {f100:.2} dB, EDT {fedt:.3} s");
    println!();
    println!(
        "{:<7} {:>6} {:>11} {:>9} {:>9} {:>10} {:>9} {:>10}",
        "剔除", "ch", "预算占用dB", "余量dB", "EDC50", "ΔEDC50", "EDC100", "ΔEDT秒"
    );
    let chs = [0usize, 1, 2, 3, 7];
    for j in 0..n_spk {
        let s = mk(vec![j]);
        let (e50, e100, edt) = metrics(&s);
        println!(
            "{:<7} {:>6} {:>11.2} {:>9.2} {:>9.2} {:>10.2} {:>9.2} {:>10.3}",
            format!("去掉{j}"),
            format!("ch{}", chs[j]),
            full.lane_gain_db[j],
            full.lane_margin_db[j],
            e50,
            e50 - f50,
            e100,
            edt - fedt
        );
    }

    // ---- 三配置对比：值不值得养第五只 ----
    // 口径核对：bench 用 seg=32768（0.683 s）截断，本脚本用全长。看差距是不是截断造成的。
    {
        let y = total_response(&plants, &full);
        let idx = peak_idx(&y);
        let seg = 32768usize.min(y.len());
        let full50 = edc_at_ms(&y, idx, 50.0);
        let cut50 = if idx < seg {
            edc_at_ms(&y[..seg], idx, 50.0)
        } else {
            f64::NAN
        };
        println!();
        println!("=== 口径核对（joint-pl-100 全支援）===");
        println!("  全长 {} 采样: EDC50 = {:.2} dB", y.len(), full50);
        println!("  截断到 bench 的 seg=32768: EDC50 = {:.2} dB", cut50);
        println!(
            "  差 = {:.2} dB  <= 若≈3 dB，则此前的口径分歧就是**评价窗长度**造成的",
            cut50 - full50
        );
    }
    println!();
    println!("=== 三配置对比（预测）===");
    // A: 五只全支援（full）；B: 五只在场但 ch7 只直通；C: 只养 4 只（ch0-3）
    let (a50, a100, _) = metrics(&full);
    let b_sol = mk(vec![4]);
    let (b50m, b100m, _) = metrics(&b_sol);
    let plants4: Vec<Vec<f64>> = plants[..4].to_vec();
    let cfg4 = JointConfig {
        budget: Budget {
            max_peak_dbfs: 0.0,
            content_peak_dbfs: -budget_db,
            per_lane_dbfs: None,
        },
        level_db: None,
        ..JointConfig::default()
    };
    let c_sol = solve_joint_with(
        &plants4,
        &cfg4,
        &Allocation {
            weighting: Weighting::PerLane,
            ..Allocation::default()
        },
    )
    .expect("4 只求解失败");
    let y_a = total_response(&plants, &full);
    let y_b = total_response(&plants, &b_sol);
    let y_c = total_response(&plants4, &c_sol);
    let (ia, ib, ic) = (peak_idx(&y_a), peak_idx(&y_b), peak_idx(&y_c));
    let (c50, c100, _) = (
        edc_at_ms(&y_c, ic, 50.0),
        edc_at_ms(&y_c, ic, 100.0),
        edt_s(&y_c, ic),
    );
    println!(
        "{:<26} {:>9} {:>9} {:>12} {:>12} {:>12}",
        "配置", "EDC50", "EDC100", "延伸(-6dB)Hz", "30Hz电平dB", "40Hz电平dB"
    );
    let rel = |y: &[f64], idx: usize, f: f64| {
        let med = {
            let mut v: Vec<f64> = Vec::new();
            let mut ff = 50.0f64;
            while ff <= 200.0 {
                v.push(bin_mag_at(y, ff));
                ff *= 1.05;
            }
            v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            v[v.len() / 2].max(1e-300)
        };
        let _ = idx;
        20.0 * (bin_mag_at(y, f) / med).log10()
    };
    for (name, y, idx, e50, e100) in [
        ("A 五只全支援", &y_a, ia, a50, a100),
        ("B 五只在场/ch7不支援", &y_b, ib, b50m, b100m),
        ("C 只养 4 只(无低音炮)", &y_c, ic, c50, c100),
    ] {
        println!(
            "{:<26} {:>9.2} {:>9.2} {:>12.1} {:>12.2} {:>12.2}",
            name,
            e50,
            e100,
            extension_hz(y, 6.0),
            rel(y, idx, 30.0),
            rel(y, idx, 40.0)
        );
    }
}
