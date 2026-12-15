//! 把一次 bench 的求解结果落成真正的方案文件（ABI v3 `.plan`）。
//!
//! 两种表示：
//! - **全速率**：主矩阵直接放 5×5×25280 的滤波器；
//! - **低频带**：主矩阵只放直通（taps=1），跨 lane 校正放进 16 倍抽取的 band（3 kHz，1580 tap）。
//!
//! 两种都编码 -> 解码回来逐字段比对，并打印文件大小（契约上限 4 MiB）。
//!
//! 用法：
//! `cargo run -p khaen-sound-lab --example plan_from_bench -- <plant目录> <输出目录>`

use std::path::Path;

use anyhow::{Context, Result};

use khaen_core::plan::{ContentSection, Fold, MatrixBand, MatrixSection, Plan, RoutingSection};
use khaen_mimo_joint::{solve_joint_with, Allocation, JointConfig, Weighting};
use khaen_sound_lab::io;

/// 与 bench 同一套参数（5 只 / 38 dB 预算 / 内容 -38 dBFS / 100 ms 前视 / 24 轮）。
fn joint_cfg() -> JointConfig {
    JointConfig {
        fs: 48_000.0,
        filter_len: 24_560,
        lookahead: 4_080,
        band_lo: 45.0,
        band_hi: 230.0,
        ramp_lo: 5.0,
        ramp_hi: 30.0,
        eval_lo: 50.0,
        eval_hi: 200.0,
        budget: khaen_mimo_joint::Budget {
            max_peak_dbfs: 0.0,
            content_peak_dbfs: -38.0,
            per_lane_dbfs: None,
        },
        level_db: None,
        iterations: 24,
        step: 0.7,
        reg: 1e-3,
        ..JointConfig::default()
    }
}

fn main() -> Result<()> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    if a.len() < 2 {
        eprintln!("用法: plan_from_bench <plant目录> <输出目录>");
        std::process::exit(2);
    }
    let plant_dir = Path::new(&a[0]);
    let out_dir = Path::new(&a[1]);
    std::fs::create_dir_all(out_dir)?;

    let mut plants: Vec<Vec<f64>> = Vec::new();
    for i in 0..5 {
        let p = plant_dir.join(format!("plant_{i}.f64"));
        plants.push(io::read_f64(&p).with_context(|| format!("读 {}", p.display()))?);
    }
    let cfg = joint_cfg();
    let alloc = Allocation {
        weighting: Weighting::PerLane,
        support: 1.0,
        ..Allocation::default()
    };
    let sol = solve_joint_with(&plants, &cfg, &alloc).context("求解 joint-pl-100")?;
    let n_out = sol.filters.len();
    let n_in = sol.filters[0].len();
    let flen = sol.filters[0][0].len();
    let dacs: [usize; 5] = [0, 1, 2, 3, 7];

    // ---- 1) 全速率：主矩阵直接放 5x5 滤波器
    let mut full = Vec::with_capacity(n_out * n_in * flen);
    for j in 0..n_out {
        for i in 0..n_in {
            full.extend(sol.filters[j][i].iter().map(|v| *v as f32));
        }
    }
    let plan_full = Plan {
        post_fir: None,
        block_size: 256,
        sample_rate: 48_000,
        content: Some(ContentSection {
            in_channels: n_in as u16,
            out_lanes: n_in as u16,
            folds: (0..n_in)
                .map(|i| Fold::new(i as u16, i as u16, 1.0))
                .collect(),
        }),
        crossover: None,
        matrix: Some(MatrixSection::single_band(
            n_out as u16,
            n_in as u16,
            1,
            1,
            flen as u32,
            full,
        )),
        protection: None,
        routing: Some(RoutingSection {
            dac_channels: 22,
            routes: (0..n_out).map(|j| (j as u16, dacs[j] as u16)).collect(),
        }),
    };

    // ---- 2) 可部署形态：主矩阵延迟直通 + 低频带放抽取后的校正项
    // 依据（REPORT §45）：直通放在 d0 只比放在 0 差 0.14 dB，因为原始房间响应比校正目标低 ~28 dB。
    const DEC: u8 = 16;
    let d0 = cfg.lookahead;
    let n3 = flen.div_ceil(DEC as usize);
    let delta = 10f64.powf(sol.level_db / 20.0);
    // 主矩阵：taps = d0+1，对角线上 δ 放在 d0（延迟直通，taps 必须 ≤ admission 的 4096）
    let main_taps = d0 + 1;
    let mut passthru = vec![0.0f32; n_out * n_in * main_taps];
    for j in 0..n_out {
        let idx = (j * n_in + j) * main_taps + d0;
        passthru[idx] = delta as f32;
    }
    // 低频带：校正项 = 行和 − δ@0，按 16 倍抽取
    let mut band = Vec::with_capacity(n_out * n_in * n3);
    for j in 0..n_out {
        for i in 0..n_in {
            for k in 0..n3 {
                let t = k * DEC as usize;
                let mut v = sol.filters[j][i].get(t).copied().unwrap_or(0.0);
                if i == j && t == 0 {
                    v -= delta;
                }
                band.push(v as f32);
            }
        }
    }
    let plan_band = Plan {
        post_fir: None,
        block_size: 256,
        sample_rate: 48_000,
        content: Some(ContentSection {
            in_channels: n_in as u16,
            out_lanes: n_in as u16,
            folds: (0..n_in)
                .map(|i| Fold::new(i as u16, i as u16, 1.0))
                .collect(),
        }),
        crossover: None,
        matrix: Some(MatrixSection {
            rows: n_out as u16,
            cols: n_in as u16,
            bands: vec![MatrixBand {
                decimation: DEC,
                interpolation: DEC,
                taps: n3 as u32,
                coeffs: band,
            }],
            decimation: 1,
            interpolation: 1,
            taps: main_taps as u32,
            coeffs: passthru,
        }),
        protection: None,
        routing: Some(RoutingSection {
            dac_channels: 22,
            routes: (0..n_out).map(|j| (j as u16, dacs[j] as u16)).collect(),
        }),
    };

    println!();
    for (name, plan) in [("full-rate", plan_full), ("band", plan_band)] {
        let bytes = match plan.encode_checked() {
            Ok(b) => b,
            Err(e) => {
                println!("  {name:<10} 编码失败: {e}");
                continue;
            }
        };
        let back = Plan::decode(&bytes).with_context(|| format!("{name} 解码"))?;
        let same = back == plan;
        let path = out_dir.join(format!("mimo5-{name}.plan"));
        std::fs::write(&path, &bytes)?;
        println!(
            "  {name:<10} {:>9.2} MiB（{} 字节）  解码一致: {}  段数 {}  -> {}",
            bytes.len() as f64 / (1024.0 * 1024.0),
            bytes.len(),
            same,
            plan.stage_count(),
            path.display()
        );
    }
    println!("  契约上限：4.00 MiB / 系数 4194304 个");
    println!();
    Ok(())
}
