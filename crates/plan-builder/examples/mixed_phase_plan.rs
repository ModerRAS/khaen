//! 把混合相位设计核 `mixed_phase_design --coeffs` 的每 lane 系数 CSV 组装成 ABI v4 `.plan` 文件。
//!
//! 用法：
//!   cargo run -p khaen-plan-builder --example mixed_phase_plan -- \
//!     --lanes 2 --latency 480 --out /tmp/mixed_phase.plan \
//!     --lane 0:lane0.csv --lane 1:lane1.csv
//!
//! 旧 7-lane 夹具的显式拓扑示例（22 输入 / 22 DAC / 7 输出 lane，lane6 -> DAC7）：
//! 注意：真实混合相位设计项目基线是 **22 lanes / 22 DAC**（CH0–CH5→lane0–5，CH7 sub→lane7）；
//! 设备形状见下方 `--base` 示例。
//!   mixed_phase_plan --lanes 7 --latency 480 --out /tmp/dev.plan \
//!     --input-channels 22 --dac-channels 22 --dac-map 0,1,2,3,4,5,7 \
//!     --delta-lanes 1,3,4,6 --lane 0:ch0.csv --lane 2:ch2.csv --lane 5:ch5.csv
//!
//! 同拓扑 v3 基线（无 post_fir）：加 `--no-post-fir`（此时不需要 `--lane`；`--latency` 可给 0）。
//!
//! 在**已有 v3 方案**上追加 post_fir（保留 content/crossover/matrix/protection/routing，
//! 例如设备真实 22-lane 基线 / 混合相位设计合并 apply 的离线验证）：
//!   mixed_phase_plan --base base.plan --lanes 22 --latency 480 --out out.plan \
//!     --delta-lanes 1,3,4,6,7,8,... --lane 0:ch0.csv --lane 2:ch2.csv --lane 5:ch5.csv
//!
//! 只用于离线装配/验证（不碰设备）：生成的 `.plan` 可直接交给 `khaen-host` 的
//! `plan_admit` / `plan_probe` 做准入与过引擎冲激检查。
//! 每份 CSV 用 `mixed_phase_design --coeffs` 的输出格式（`n,coeff`，跳过表头）；
//! 可选 `--phase-family N` 写入每个 lane（默认 0）。

use std::path::Path;

use khaen_core::plan::{ContentSection, Fold, LaneFir, Plan, PostFirSection};
use khaen_plan_builder::{PlanBuilder, PlanConfig};

fn parse_u16_list(flag: &str, text: &str) -> Result<Vec<u16>, String> {
    let mut values = Vec::new();
    for item in text.split(',') {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        values.push(
            item.parse::<u16>()
                .map_err(|e| format!("{flag}: {item:?} 解析失败: {e}"))?,
        );
    }
    if values.is_empty() {
        return Err(format!("{flag} 至少需要一个值"));
    }
    Ok(values)
}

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
    let mut input_channels: Option<u16> = None;
    let mut dac_channels: Option<u16> = None;
    let mut dac_map: Option<Vec<u16>> = None;
    let mut delta_lanes: Vec<u16> = Vec::new();
    let mut no_post_fir = false;
    let mut base_plan: Option<String> = None;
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
            "--input-channels" => take(&args, &mut index, "--input-channels").and_then(|v| {
                input_channels = Some(v.parse().map_err(|e| format!("--input-channels: {e}"))?);
                Ok(())
            }),
            "--dac-channels" => take(&args, &mut index, "--dac-channels").and_then(|v| {
                dac_channels = Some(v.parse().map_err(|e| format!("--dac-channels: {e}"))?);
                Ok(())
            }),
            "--dac-map" => take(&args, &mut index, "--dac-map").and_then(|v| {
                dac_map = Some(parse_u16_list("--dac-map", &v)?);
                Ok(())
            }),
            "--delta-lanes" => take(&args, &mut index, "--delta-lanes").and_then(|v| {
                delta_lanes = parse_u16_list("--delta-lanes", &v)?;
                Ok(())
            }),
            "--no-post-fir" => {
                no_post_fir = true;
                Ok(())
            }
            "--base" => take(&args, &mut index, "--base").map(|v| base_plan = Some(v)),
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
            eprintln!("用法: mixed_phase_plan --lanes N --latency SAMPLES --out out.plan --lane INDEX:CSV [--lane ...]");
            return std::process::ExitCode::from(2);
        }
        index += 1;
    }
    let (Some(lanes), Some(latency), Some(out)) = (lanes, latency, out) else {
        eprintln!("用法: mixed_phase_plan --lanes N --latency SAMPLES --out out.plan --lane INDEX:CSV [--lane ...]");
        return std::process::ExitCode::from(2);
    };
    if lanes == 0 {
        eprintln!("--lanes 必须 > 0");
        return std::process::ExitCode::from(2);
    }
    let input_channels = input_channels.unwrap_or(lanes);
    if input_channels == 0 {
        eprintln!("--input-channels 必须 > 0");
        return std::process::ExitCode::from(2);
    }
    let dac_channel_count = match (dac_channels, &dac_map) {
        (Some(value), _) => value,
        (None, Some(map)) => map.iter().copied().max().unwrap_or(0) + 1,
        (None, None) => lanes,
    };
    let route_map: Vec<u16> = match &dac_map {
        Some(map) => {
            if map.len() != usize::from(lanes) {
                eprintln!("--dac-map 长度 {} 必须等于 --lanes {lanes}", map.len());
                return std::process::ExitCode::from(2);
            }
            map.clone()
        }
        None => (0..lanes).collect(),
    };
    for lane in &delta_lanes {
        if *lane >= lanes {
            eprintln!("--delta-lanes 中的 lane {lane} >= --lanes {lanes}");
            return std::process::ExitCode::from(2);
        }
        if lane_paths.iter().any(|(index, _)| index == lane) {
            eprintln!("lane {lane} 同时给了系数 CSV 和 --delta-lanes");
            return std::process::ExitCode::from(2);
        }
    }
    let mut entries = Vec::with_capacity(if no_post_fir { 0 } else { usize::from(lanes) });
    if !no_post_fir {
        for lane in 0..lanes {
            let coeffs = if delta_lanes.contains(&lane) {
                // 纯延迟占位：恒等 [1.0] 只在 D=0 合法；D>0 用 taps=D+1、coeff[D]=1.0。
                let mut coeffs = vec![0.0f32; latency as usize + 1];
                coeffs[latency as usize] = 1.0;
                coeffs
            } else {
                let Some((_, path)) = lane_paths.iter().find(|(index, _)| *index == lane).cloned()
                else {
                    eprintln!("缺少 lane {lane} 的 --lane 系数（或 --delta-lanes {lane}）");
                    return std::process::ExitCode::from(2);
                };
                match parse_csv(&path) {
                    Ok(coeffs) => coeffs,
                    Err(message) => {
                        eprintln!("{message}");
                        return std::process::ExitCode::from(2);
                    }
                }
            };
            entries.push(LaneFir {
                lane,
                phase_family,
                coeffs,
            });
        }
    }
    for (lane, _) in &lane_paths {
        if *lane >= lanes {
            eprintln!("--lane {lane} >= --lanes {lanes}");
            return std::process::ExitCode::from(2);
        }
    }
    let plan = if let Some(base_path) = base_plan.as_deref() {
        if no_post_fir {
            eprintln!("--base 与 --no-post-fir 不能同时使用");
            return std::process::ExitCode::from(2);
        }
        if dac_map.is_some() || input_channels != lanes || dac_channel_count != lanes {
            eprintln!(
                "--base 时拓扑由基线方案决定，不要再给 --input-channels/--dac-channels/--dac-map"
            );
            return std::process::ExitCode::from(2);
        }
        let bytes = match std::fs::read(Path::new(base_path)) {
            Ok(bytes) => bytes,
            Err(error) => {
                eprintln!("读不到基线方案 {base_path}: {error}");
                return std::process::ExitCode::from(2);
            }
        };
        let mut base = match Plan::decode(&bytes) {
            Ok(plan) => plan,
            Err(error) => {
                eprintln!("基线方案解码失败: {error}");
                return std::process::ExitCode::from(2);
            }
        };
        if base.post_fir.is_some() {
            eprintln!("基线方案已有 post_fir（不做二次追加）");
            return std::process::ExitCode::from(2);
        }
        let base_lanes = base.matrix.as_ref().map_or(0, |matrix| matrix.rows);
        if base_lanes != lanes {
            eprintln!("--lanes {lanes} 与基线方案矩阵行数 {base_lanes} 不一致");
            return std::process::ExitCode::from(2);
        }
        // 保留基线的 content/crossover/matrix/protection/routing，只追加 post_fir。
        base.post_fir = Some(PostFirSection {
            lanes,
            latency_samples: latency,
            entries,
        });
        base
    } else {
        let config =
            PlanConfig::new_split(block_frames, sample_rate, input_channels, dac_channel_count);
        let builder = if dac_map.is_none() && input_channels == lanes && dac_channel_count == lanes
        {
            PlanBuilder::identity(config)
        } else {
            // 显式拓扑：content 前 min(输入, lane) 路直通；matrix/crossover/protection 为 lane 恒等；
            // routing 把 lane 映射到设备 DAC（例如 [0,1,2,3,4,5,7]），未用 DAC 输出静音。
            let folds: Vec<Fold> = (0..lanes.min(input_channels))
                .map(|channel| Fold {
                    src: channel,
                    dst: channel,
                    gain: 1.0,
                    filter: None,
                })
                .collect();
            PlanBuilder::new(config)
                .set_content(ContentSection {
                    in_channels: input_channels,
                    out_lanes: lanes,
                    folds,
                })
                .set_crossover_identity(lanes)
                .set_matrix_identity(lanes)
                .set_protection_identity(lanes)
                .set_routing_map(
                    dac_channel_count,
                    route_map
                        .iter()
                        .copied()
                        .enumerate()
                        .map(|(lane, dac)| (lane as u16, dac)),
                )
        };
        let built = if no_post_fir {
            builder.build()
        } else {
            builder
                .set_post_fir(PostFirSection {
                    lanes,
                    latency_samples: latency,
                    entries,
                })
                .build()
        };
        match built {
            Ok(plan) => plan,
            Err(error) => {
                eprintln!("组装失败: {error}");
                return std::process::ExitCode::from(1);
            }
        }
    };
    let bytes = plan.encode_checked().expect("validated plan encodes");
    if let Err(error) = std::fs::write(Path::new(&out), &bytes) {
        eprintln!("写 {out} 失败: {error}");
        return std::process::ExitCode::from(1);
    }
    let out_lanes = plan
        .post_fir
        .as_ref()
        .map_or(lanes, |section| section.lanes);
    let out_input = plan
        .content
        .as_ref()
        .map_or(out_lanes, |content| content.in_channels);
    let out_dacs = plan.routing.as_ref().map_or(
        plan.matrix.as_ref().map_or(0, |matrix| matrix.rows),
        |routing| routing.dac_channels,
    );
    let out_routes: Vec<(u16, u16)> = plan
        .routing
        .as_ref()
        .map_or_else(Vec::new, |routing| routing.routes.clone());
    if let Some(section) = plan.post_fir.as_ref() {
        println!(
            "写好 {out}: {} 字节, abi v4, lanes {}, 输入 {} ch / DAC {} ch, routes {:?}, 声明 D={} samples ({:.2} ms), graph_id {}",
            bytes.len(),
            section.lanes,
            out_input,
            out_dacs,
            out_routes,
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
    } else {
        println!(
            "写好 {out}: {} 字节, abi v3（无 post_fir）, lanes {}, 输入 {} ch / DAC {} ch, routes {:?}, graph_id {}",
            bytes.len(),
            out_lanes,
            out_input,
            out_dacs,
            out_routes,
            plan.graph_id_hex()
        );
    }
    std::process::ExitCode::SUCCESS
}
