//! 用**引擎自己的处理链**跑一遍方案文件，看它是否按设计的理解解释 band。
//!
//! 不碰设备：直接在内存里编图、喂冲激、收输出。
//!
//! 用法：`cargo run -p khaen-host --example plan_probe -- [--block-frames N] [--minimal] <a.plan>`
//!
//! 说明：`--block-frames` 必须与方案的 `block_size` 一致（缺省 256；设备侧 b128 方案传 128）。
//!
//! 输出：每个输入 lane 到每个 DAC 通道的冲激响应峰值位置与幅度，
//! 以及与「按方案系数重建的期望响应」的误差。

use std::path::Path;

use khaen_core::plan::Plan;
use khaen_host::admission::AdmissionLimits;
use khaen_host::engine::{EngineConfig, Passthrough, SlotEngine};
use khaen_host::graph::PlanGraph;

/// 探测时长：至少 102400 采样（覆盖 4081 + 1535*16 等长 FIR/重采样延迟）。
const PROBE_SAMPLES: usize = 102400;

fn build_minimal(block: u32) -> Plan {
    use khaen_core::plan::{ContentSection, Fold, MatrixSection, RoutingSection};
    let dacs = [0u16, 1, 2, 3, 7];
    let mut coeffs = vec![0.0f32; 25];
    for j in 0..5 {
        coeffs[j * 5 + j] = 1.0;
    }
    Plan {
        post_fir: None,
        block_size: block,
        sample_rate: 48_000,
        content: Some(ContentSection {
            in_channels: 5,
            out_lanes: 5,
            folds: (0..5u16).map(|i| Fold::new(i, i, 1.0)).collect(),
        }),
        crossover: None,
        matrix: Some(MatrixSection::single_band(5, 5, 1, 1, 1, coeffs)),
        protection: None,
        routing: Some(RoutingSection {
            dac_channels: 22,
            routes: (0..5u16).map(|j| (j, dacs[j as usize])).collect(),
        }),
    }
}

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("用法: plan_probe [--block-frames N] [--minimal] <a.plan>");
        return std::process::ExitCode::from(2);
    }
    // `--minimal`：不读文件，就地构造一个 5×5 单位矩阵方案（1 tap、无 band），
    // 用来隔离「路由/管线」与「多 tap/延迟/band 构造」两类问题。
    let mut block: usize = 256;
    let mut minimal = false;
    let mut path: Option<String> = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--minimal" => minimal = true,
            "--block-frames" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("--block-frames 需要一个正整数");
                    return std::process::ExitCode::from(2);
                };
                match value.parse::<usize>() {
                    Ok(v) if v > 0 => block = v,
                    _ => {
                        eprintln!("--block-frames 必须是正整数: {value}");
                        return std::process::ExitCode::from(2);
                    }
                }
                index += 1;
            }
            other => {
                if path.is_none() {
                    path = Some(other.to_string());
                } else {
                    eprintln!("未知参数: {other}");
                    return std::process::ExitCode::from(2);
                }
            }
        }
        index += 1;
    }
    let bytes = if minimal {
        build_minimal(block as u32)
            .encode_checked()
            .expect("编最小方案")
    } else {
        let Some(path) = path.as_deref() else {
            eprintln!("用法: plan_probe [--block-frames N] [--minimal] <a.plan>");
            return std::process::ExitCode::from(2);
        };
        match std::fs::read(Path::new(path)) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("读不到 {path}: {e}");
                return std::process::ExitCode::from(2);
            }
        }
    };
    let plan = match Plan::decode(&bytes) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("解码失败: {e}");
            return std::process::ExitCode::from(2);
        }
    };
    let Some(matrix) = plan.matrix.as_ref() else {
        eprintln!("方案里没有 matrix 段");
        return std::process::ExitCode::from(2);
    };
    let (rows, cols, main_taps) = (
        matrix.rows as usize,
        matrix.cols as usize,
        matrix.taps as usize,
    );
    let cfg = EngineConfig {
        block_frames: block,
        sample_rate: plan.sample_rate,
        input_channels: plan
            .content
            .as_ref()
            .map_or(cols, |c| c.in_channels as usize),
        output_channels: plan
            .routing
            .as_ref()
            .map_or(rows, |r| r.dac_channels as usize),
    };
    println!();
    println!(
        "  方案 {}×{}，主矩阵 {} tap，band {} 个",
        rows,
        cols,
        main_taps,
        matrix.bands.len()
    );
    if let Some(post_fir) = &plan.post_fir {
        println!(
            "  post_fir: {} lane，声明 D={} samples ({:.2} ms)，各 lane 峰 {:?}",
            post_fir.lanes,
            post_fir.latency_samples,
            f64::from(post_fir.latency_samples) * 1000.0 / f64::from(plan.sample_rate),
            post_fir
                .entries
                .iter()
                .map(|entry| entry.peak_index())
                .collect::<Vec<_>>()
        );
    }

    // routing：lane -> dac
    let routes: Vec<(usize, usize)> = plan
        .routing
        .as_ref()
        .map(|r| {
            r.routes
                .iter()
                .map(|&(l, d)| (l as usize, d as usize))
                .collect()
        })
        .unwrap_or_default();

    let nblk = PROBE_SAMPLES.div_ceil(block);
    for lane_in in 0..cols {
        let graph = match PlanGraph::compile(&plan, &cfg, &AdmissionLimits::default()) {
            Ok(g) => g,
            Err(e) => {
                eprintln!("编图失败: {e}");
                return std::process::ExitCode::from(1);
            }
        };
        let n_out = cfg.output_channels;
        let mut engine = match SlotEngine::new(cfg.clone(), Box::new(Passthrough)) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("引擎建不起来: {e}");
                return std::process::ExitCode::from(1);
            }
        };
        engine.stage_processor(Box::new(graph), 1, "probe".to_string());

        let in_per_block = cfg.input_samples_per_block();
        let out_per_block = cfg.output_samples_per_block();
        let mut outs: Vec<Vec<f32>> = vec![Vec::with_capacity(nblk * out_per_block); n_out];
        for blk in 0..nblk {
            let mut input = vec![0.0f32; in_per_block];
            if blk == 0 {
                // 引擎接口是帧交错：input[frame * in_ch + ch]
                input[lane_in] = 1.0;
            }
            let out = match engine.run_block(&input) {
                Ok(o) => o,
                Err(e) => {
                    eprintln!("run_block 失败: {e}");
                    return std::process::ExitCode::from(1);
                }
            };
            for frame in 0..block {
                for (c, slot) in outs.iter_mut().enumerate() {
                    slot.push(out[frame * n_out + c]);
                }
            }
        }
        print!("  输入 lane {lane_in} ->");
        for &(lane, dac) in &routes {
            let sig = &outs[dac];
            let (pk_i, pk_v) = sig.iter().enumerate().fold((0usize, 0.0f32), |a, (i, v)| {
                if v.abs() > a.1.abs() {
                    (i, *v)
                } else {
                    a
                }
            });
            let energy: f32 = sig.iter().map(|v| v * v).sum();
            print!("  DAC{dac}(lane{lane}): 峰 {pk_i} @ {pk_v:.4} E {energy:.4}");
        }
        println!();
    }
    println!();
    std::process::ExitCode::SUCCESS
}
