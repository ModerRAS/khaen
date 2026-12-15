//! plan_bench —— 用引擎自己的处理链跑一遍方案文件，测每块耗时（离线，不碰设备）。
//!
//! 用法：`cargo run -p khaen-host --offline --example plan_bench -- <a.plan> [--block N] [--blocks N]`
//! 口径：SlotEngine::run_block 一次（含测点/ring 的引擎路径），warmup 10 块后统计 p50/mean/p99/max。

use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

use khaen_core::plan::Plan;
use khaen_host::admission::AdmissionLimits;
use khaen_host::engine::{EngineConfig, Passthrough, SlotEngine};
use khaen_host::graph::PlanGraph;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("用法: plan_bench <a.plan> [--block N] [--blocks N]");
        return ExitCode::from(2);
    }
    let mut block = 256usize;
    let mut total = 1200usize;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--block" => {
                block = args.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or(256);
                i += 2;
            }
            "--blocks" => {
                total = args.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or(1200);
                i += 2;
            }
            other => {
                eprintln!("未知参数: {other}");
                return ExitCode::from(2);
            }
        }
    }
    let path = &args[0];
    let bytes = match std::fs::read(Path::new(path)) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("读不到 {path}: {e}");
            return ExitCode::from(2);
        }
    };
    let plan = match Plan::decode(&bytes) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("解码失败: {e}");
            return ExitCode::from(2);
        }
    };
    let Some(matrix) = plan.matrix.as_ref() else {
        eprintln!("方案里没有 matrix 段");
        return ExitCode::from(2);
    };
    let rows = matrix.rows as usize;
    let cols = matrix.cols as usize;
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
    println!("方案: {path}");
    println!(
        "  {}×{} / 主矩阵 {} tap / band {} 个 / block {} / 目标速率 {} Hz",
        rows,
        cols,
        matrix.taps,
        matrix.bands.len(),
        block,
        plan.sample_rate
    );
    if let Some(content) = plan.content.as_ref() {
        let filtered = content.folds.iter().filter(|f| f.filter.is_some()).count();
        println!(
            "  content: in_channels={} out_lanes={} folds={}（带滤波 {}）",
            content.in_channels,
            content.out_lanes,
            content.folds.len(),
            filtered
        );
    }
    let graph = match PlanGraph::compile(&plan, &cfg, &AdmissionLimits::default()) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("编图失败: {e}");
            return ExitCode::from(1);
        }
    };
    println!(
        "  图延迟 (latency_samples): {} 样本 = {:.1} ms",
        graph.estimated_latency_samples(),
        graph.estimated_latency_samples() as f64 * 1000.0 / plan.sample_rate as f64
    );
    let mut engine = match SlotEngine::new(cfg.clone(), Box::new(Passthrough)) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("引擎建不起来: {e}");
            return ExitCode::from(1);
        }
    };
    engine.stage_processor(Box::new(graph), 1, "bench".to_string());
    let in_per_block = cfg.input_samples_per_block();
    let mut input = vec![0.0f32; in_per_block];
    let mut phase = 0.0f32;
    let mut times = Vec::with_capacity(total);
    for blk in 0..total {
        // 略低于满幅的正弦（避免随机 f32 的尖峰与长时间静音造成非代表性负载；也不是 denormal 场景）。
        for v in input.iter_mut() {
            *v = (phase * 0.03).sin() * 0.1;
            phase += 1.0;
            if phase >= std::f32::consts::TAU / 0.03 {
                phase -= std::f32::consts::TAU / 0.03;
            }
        }
        let _ = match engine.run_block(&input) {
            Ok(o) => o,
            Err(e) => {
                eprintln!("run_block 失败: {e}");
                return ExitCode::from(1);
            }
        };
        if blk < 10 {
            continue;
        }
        let start = Instant::now();
        let out = match engine.run_block(&input) {
            Ok(o) => o,
            Err(e) => {
                eprintln!("run_block 失败: {e}");
                return ExitCode::from(1);
            }
        };
        times.push(start.elapsed().as_secs_f64() * 1000.0);
        std::hint::black_box(out.as_ptr());
    }
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let n = times.len();
    let mean = times.iter().sum::<f64>() / n as f64;
    let p50 = times[n / 2];
    let p99 = times[n.saturating_sub(1).min((n as f64 * 0.99) as usize)];
    let max = times[n - 1];
    let budget_ms = block as f64 * 1000.0 / plan.sample_rate as f64;
    println!("  运行 {} 块（暖机 10 块不计）", n);
    println!(
        "  p50 {:.1} µs / mean {:.1} µs / p99 {:.1} µs / max {:.1} µs（块预算 {:.0} µs）",
        p50 * 1000.0,
        mean * 1000.0,
        p99 * 1000.0,
        max * 1000.0,
        budget_ms * 1000.0
    );
    println!(
        "  预算占用: p50 {:.1}% / mean {:.1}% / max {:.1}%",
        p50 / budget_ms * 100.0,
        mean / budget_ms * 100.0,
        max / budget_ms * 100.0
    );
    ExitCode::SUCCESS
}
