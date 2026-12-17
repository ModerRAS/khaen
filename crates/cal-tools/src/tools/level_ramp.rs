//! khaen-level-ramp —— 分带电平爬坡闭环（离线驱动）。
//!
//! 用法：
//!
//!   khaen-level-ramp --simulate sim.json --out ramp.json
//!
//! `sim.json` 描述「目标分带 SPL 表 + 一台被建模的喇叭」：
//!
//! ```text
//! {
//!   "sample_rate_hz": 48000,
//!   "plant": {"noise_floor_db_spl": 25.0, "gain_db_per_db": 1.0, "sleeping_windows": 1,
//!             "saturation_db_spl": [80,80,80,80,80,80,80]},
//!   "channels": [
//!     {"channel": 0, "label": "FL", "bands_hz": [50,63,80,100,125,160,200],
//!      "target_db_spl": [75,75,75,75,75,75,75],
//!      "ref_spl_db": [60,63,66,69,72,75,81],
//!      "start_dbfs": -30.0, "ref_drive_dbfs": -30.0, "max_dbfs": -6.0,
//!      "sleeping_windows": 1}
//!   ]
//! }
//! ```
//!
//! 输出 `khaen-level-ramp/v1` JSON（khaen-render 消费）：每声道的目标表、逐步实测表、
//! 最终残差、`final_dbfs`、`boost_db`、`drive_offsets_dbfs`、结局与稳定错误码。
//! `simulated` 恒为 true —— 这条 CLI 不碰设备，真机测量由采集层喂进同一个状态机。
//!
//! 退出码：0 = 全部声道收敛、3 = 有声道未收敛（产物照写，失败是证据）、
//! 2 = 输入/用法错误、1 = 写输出失败。

use crate::measure_cli::{write_json, Args, CliError, EXIT_OK, EXIT_REJECTED};
use khaen_calibration::level_ramp::{
    run_channel_ramp, ChannelRampReport, ChannelTarget, LevelRampReport, SyntheticPlant,
    LEVEL_RAMP_MEASURE_WINDOW_SECONDS,
};

pub fn run(args: &[String]) -> u8 {
    crate::cli::set_args(args);
    run_cli()
}

fn run_cli() -> u8 {
    match run_tool() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("khaen-level-ramp: {}: {}", error.code(), error.message());
            error.exit_code()
        }
    }
}

fn run_tool() -> Result<u8, CliError> {
    let mut args = Args::from_env();
    let mut simulate = None;
    let mut out = None;
    while let Some(flag) = args.next_raw() {
        match flag.as_str() {
            "--simulate" => simulate = Some(args.path("--simulate")?),
            "--out" => out = Some(args.path("--out")?),
            other => {
                return Err(CliError::new(
                    "E_USAGE",
                    format!("unknown argument {other:?}"),
                ))
            }
        }
    }
    let simulate = simulate.ok_or_else(|| {
        CliError::new(
            "E_USAGE",
            "khaen-level-ramp --simulate sim.json --out ramp.json",
        )
    })?;
    let out = out.ok_or_else(|| CliError::new("E_USAGE", "--out is required"))?;

    let text = std::fs::read_to_string(&simulate).map_err(|error| {
        CliError::new("E_INPUT", format!("read {}: {error}", simulate.display()))
    })?;
    let document: serde_json::Value = serde_json::from_str(&text).map_err(|error| {
        CliError::new("E_INPUT", format!("parse {}: {error}", simulate.display()))
    })?;
    let sample_rate_hz = document["sample_rate_hz"]
        .as_f64()
        .ok_or_else(|| CliError::new("E_INPUT", "simulate: sample_rate_hz is required"))?;
    let plant = &document["plant"];
    let gain = plant["gain_db_per_db"].as_f64().unwrap_or(1.0);
    let sleeping_default = plant["sleeping_windows"].as_u64().unwrap_or(0) as u32;
    let noise_default = plant["noise_floor_db_spl"].as_f64().ok_or_else(|| {
        CliError::new("E_INPUT", "simulate: plant.noise_floor_db_spl is required")
    })?;
    let saturation_default: Vec<f64> = match plant["saturation_db_spl"].as_array() {
        Some(values) => values
            .iter()
            .map(|value| value.as_f64().unwrap_or(f64::INFINITY))
            .collect(),
        None => Vec::new(),
    };
    let channels = document["channels"]
        .as_array()
        .ok_or_else(|| CliError::new("E_INPUT", "simulate: channels must be an array"))?;
    if channels.is_empty() {
        return Err(CliError::new("E_INPUT", "simulate: channels is empty"));
    }

    let mut reports: Vec<ChannelRampReport> = Vec::with_capacity(channels.len());
    for channel in channels {
        let label = channel["label"].as_str().unwrap_or("?").to_string();
        let channel_id = channel["channel"].as_u64().ok_or_else(|| {
            CliError::new("E_INPUT", format!("simulate: {label}: channel is required"))
        })? as u32;
        let bands_hz: Vec<f64> = channel["bands_hz"]
            .as_array()
            .ok_or_else(|| {
                CliError::new(
                    "E_INPUT",
                    format!("simulate: {label}: bands_hz is required"),
                )
            })?
            .iter()
            .map(|value| value.as_f64().unwrap_or(f64::NAN))
            .collect();
        let target_db_spl: Vec<f64> = channel["target_db_spl"]
            .as_array()
            .ok_or_else(|| {
                CliError::new(
                    "E_INPUT",
                    format!("simulate: {label}: target_db_spl is required"),
                )
            })?
            .iter()
            .map(|value| value.as_f64().unwrap_or(f64::NAN))
            .collect();
        let ref_spl_db: Vec<f64> = channel["ref_spl_db"]
            .as_array()
            .ok_or_else(|| {
                CliError::new(
                    "E_INPUT",
                    format!("simulate: {label}: ref_spl_db is required"),
                )
            })?
            .iter()
            .map(|value| value.as_f64().unwrap_or(f64::NAN))
            .collect();
        let start_dbfs = channel["start_dbfs"].as_f64().ok_or_else(|| {
            CliError::new(
                "E_INPUT",
                format!("simulate: {label}: start_dbfs is required"),
            )
        })?;
        let ref_drive_dbfs = channel["ref_drive_dbfs"].as_f64().unwrap_or(start_dbfs);
        let max_dbfs = channel["max_dbfs"]
            .as_f64()
            .unwrap_or(khaen_calibration::warmup::WARMUP_MAX_LEVEL_DBFS);
        let sleeping_windows = channel["sleeping_windows"]
            .as_u64()
            .map(|value| value as u32)
            .unwrap_or(sleeping_default);
        let noise_floor = channel["noise_floor_db_spl"]
            .as_f64()
            .unwrap_or(noise_default);
        let saturation = match channel["saturation_db_spl"].as_array() {
            Some(values) => values
                .iter()
                .map(|value| value.as_f64().unwrap_or(f64::INFINITY))
                .collect(),
            None => saturation_default.clone(),
        };
        let target = ChannelTarget {
            channel: channel_id,
            label: label.clone(),
            bands_hz,
            target_db_spl,
            start_dbfs,
            max_dbfs,
        };
        target
            .validate()
            .map_err(|message| CliError::new("E_INPUT", message))?;
        let mut simulated_plant = SyntheticPlant::new(
            noise_floor,
            ref_drive_dbfs,
            ref_spl_db,
            gain,
            saturation,
            sleeping_windows,
        );
        reports.push(run_channel_ramp(&target, &mut simulated_plant));
    }

    let report = LevelRampReport {
        sample_rate_hz,
        window_seconds: LEVEL_RAMP_MEASURE_WINDOW_SECONDS,
        simulated: true,
        channels: reports,
    };
    let json = report.to_json();
    write_json(&out, &format!("{json}\n"))?;
    let failed: Vec<&str> = report
        .channels
        .iter()
        .filter(|channel| !channel.ok())
        .map(|channel| channel.label.as_str())
        .collect();
    let summary = serde_json::json!({
        "ok": report.ok(),
        "tool": "khaen-level-ramp",
        "out": out.display().to_string(),
        "simulated": true,
        "channels": report.channels.len(),
        "failed": failed,
        "drive_offsets_dbfs": report.drive_offsets_dbfs(),
    });
    println!("{summary}");
    Ok(if report.ok() { EXIT_OK } else { EXIT_REJECTED })
}
