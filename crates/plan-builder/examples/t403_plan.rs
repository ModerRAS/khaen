//! 把 T403 `t403_design --coeffs` 的每 lane 系数 CSV 组装成 ABI v4 `.plan` 文件。
//!
//! 用法：
//!   cargo run -p khaen-plan-builder --example t403_plan -- \
//!     --lanes 2 --latency 480 --out /tmp/t403.plan \
//!     --lane 0:lane0.csv --lane 1:lane1.csv
//!
//! 只用于离线装配/验证（不碰设备）：生成的 `.plan` 可直接交给 `khaen-host` 的
//! `plan_admit` / `plan_probe` 做准入与过引擎冲激检查。
//! 每份 CSV 用 `t403_design --coeffs` 的输出格式（`n,coeff`，跳过表头）；
//! 可选 `--phase-family N` 写入每个 lane（默认 0）。

use std::path::Path;

use khaen_core::plan::{LaneFir, PostFirSection};
use khaen_plan_builder::{PlanBuilder, PlanConfig};

fn parse_csv(path: &str) -> Result<Vec<f32>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("读不到 {path}: {e}"))?;
    let mut coeffs: Vec<f32> = Vec::new();
    for (line_index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split(',');
        let Some(n) = parts.next() else {
            continue;
        };
        let Ok(n) = n.trim().parse::<usize>() else {
            if line_index == 0 {
                continue; // 表头 n,coeff
            }
            return Err(format!("{path}:{}: 非法序号 {line:?}", line_index + 1));
        };
        let Some(value) = parts.next() else {
            return Err(format!("{path}:{}: 缺少系数", line_index + 1));
        };
        let value: f32 = value
            .trim()
            .parse()
            .map_err(|e| format!("{path}:{}: 系数解析失败 {e}", line_index + 1))?;
        if n != coeffs.len() {
            return Err(format!(
                "{path}:{}: 序号 {n} 不连续（期望 {}）",
                line_index + 1,
                coeffs.len()
            ));
        }
        coeffs.push(value);
    }
    if coeffs.is_empty() {
        return Err(format!("{path}: 没有系数"));
    }
    Ok(coeffs)
}

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut lanes: Option<u16> = None;
    let mut latency: Option<u32> = None;
    let mut block_frames: u32 = 128;
    let mut sample_rate: u32 = 48_000;
    let mut phase_family: u8 = 0;
    let mut out: Option<String> = None;
    let mut lane_paths: Vec<(u16, String)> = Vec::new();
    let mut index = 0;
    let take = |args: &[String], index: &mut usize, flag: &str| -> Result<String, String> {
        *index += 1;
        args.get(*index)
            .cloned()
            .ok_or_else(|| format!("{flag} 需要一个参数"))
    };
    while index < args.len() {
        let parsed: Result<(), String> = match args[index].as_str() {
            "--lanes" => take(&args, &mut index, "--lanes").and_then(|v| {
                lanes = Some(v.parse().map_err(|e| format!("--lanes: {e}"))?);
                Ok(())
            }),
            "--latency" => take(&args, &mut index, "--latency").and_then(|v| {
                latency = Some(v.parse().map_err(|e| format!("--latency: {e}"))?);
                Ok(())
            }),
            "--block-frames" => take(&args, &mut index, "--block-frames").and_then(|v| {
                block_frames = v.parse().map_err(|e| format!("--block-frames: {e}"))?;
                Ok(())
            }),
            "--sample-rate" => take(&args, &mut index, "--sample-rate").and_then(|v| {
                sample_rate = v.parse().map_err(|e| format!("--sample-rate: {e}"))?;
                Ok(())
            }),
            "--phase-family" => take(&args, &mut index, "--phase-family").and_then(|v| {
                phase_family = v.parse().map_err(|e| format!("--phase-family: {e}"))?;
                Ok(())
            }),
            "--out" => take(&args, &mut index, "--out").map(|v| out = Some(v)),
            "--lane" => take(&args, &mut index, "--lane").and_then(|v| {
                let Some((lane, path)) = v.split_once(':') else {
                    return Err(format!("--lane 期望 INDEX:CSV，收到 {v:?}"));
                };
                let lane: u16 = lane.parse().map_err(|e| format!("--lane: {e}"))?;
                lane_paths.push((lane, path.to_string()));
                Ok(())
            }),
            other => Err(format!("未知参数: {other}")),
        };
        if let Err(message) = parsed {
            eprintln!("{message}");
            eprintln!("用法: t403_plan --lanes N --latency SAMPLES --out out.plan --lane INDEX:CSV [--lane ...]");
            return std::process::ExitCode::from(2);
        }
        index += 1;
    }
    let (Some(lanes), Some(latency), Some(out)) = (lanes, latency, out) else {
        eprintln!("用法: t403_plan --lanes N --latency SAMPLES --out out.plan --lane INDEX:CSV [--lane ...]");
        return std::process::ExitCode::from(2);
    };
    if lanes == 0 {
        eprintln!("--lanes 必须 > 0");
        return std::process::ExitCode::from(2);
    }
    let mut entries = Vec::with_capacity(usize::from(lanes));
    for lane in 0..lanes {
        let Some((_, path)) = lane_paths.iter().find(|(index, _)| *index == lane).cloned() else {
            eprintln!("缺少 lane {lane} 的 --lane 系数");
            return std::process::ExitCode::from(2);
        };
        match parse_csv(&path) {
            Ok(coeffs) => entries.push(LaneFir {
                lane,
                phase_family,
                coeffs,
            }),
            Err(message) => {
                eprintln!("{message}");
                return std::process::ExitCode::from(2);
            }
        }
    }
    for (lane, _) in &lane_paths {
        if *lane >= lanes {
            eprintln!("--lane {lane} >= --lanes {lanes}");
            return std::process::ExitCode::from(2);
        }
    }
    let config = PlanConfig::new(block_frames, sample_rate, lanes);
    let plan = match PlanBuilder::identity(config)
        .set_post_fir(PostFirSection {
            lanes,
            latency_samples: latency,
            entries,
        })
        .build()
    {
        Ok(plan) => plan,
        Err(error) => {
            eprintln!("组装失败: {error}");
            return std::process::ExitCode::from(1);
        }
    };
    let bytes = plan.encode_checked().expect("validated plan encodes");
    if let Err(error) = std::fs::write(Path::new(&out), &bytes) {
        eprintln!("写 {out} 失败: {error}");
        return std::process::ExitCode::from(1);
    }
    let section = plan.post_fir.as_ref().expect("post_fir present");
    println!(
        "写好 {out}: {} 字节, abi v4, lanes {}, 声明 D={} samples ({:.2} ms), graph_id {}",
        bytes.len(),
        section.lanes,
        section.latency_samples,
        f64::from(section.latency_samples) * 1000.0 / f64::from(sample_rate),
        plan.graph_id_hex()
    );
    println!(
        "  taps {:?}",
        section
            .entries
            .iter()
            .map(|entry| entry.coeffs.len())
            .collect::<Vec<_>>()
    );
    println!(
        "  各 lane 峰 {:?}",
        section
            .entries
            .iter()
            .map(|entry| entry.peak_index())
            .collect::<Vec<_>>()
    );
    std::process::ExitCode::SUCCESS
}
