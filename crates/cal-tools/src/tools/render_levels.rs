//! khaen-render-levels —— 把校准产物 + 校准播放文件变成 khaen-render 的 spec 校准段。
//!
//! 用法：
//!
//!   khaen-render-levels --ramp ramp.json --playback play.f64 --sweep sweep_hi.npy
//!       --out spec.json [--playback-format f64le|wav|f32le] [--playback-channels 22]
//!       [--target-spl 80] [--target-band 50,200] [--tolerance 0.5]
//!       [--peak-ceiling -24] [--max-gain 30] [--output-channels 22]
//!       [--sub-channel 7] [--speaker-map 0:0,1:1,...,6:7]
//!
//! 输入：
//!
//! - `--ramp`：爬坡闭环 / 实测产出的 JSON，读其中的
//!   `channels[].{channel, bands_hz, measured_db_spl}`（null 视为缺测，直接报错）；
//! - `--playback`：校准那次真正播放的**多声道**文件（WAV 或 f64le/f32le 交错裸格式）；
//!   逐声道逐频段的 dBFS 就是 render 要的 `reference_dbfs`；
//! - `--sweep`：本次要播放的扫频（.npy 或 f64le），会转存成 f64le 并在 spec 里引用。
//!
//! 输出：一份可直接交给 `khaen-render` 的 JSON（字段名与 crates/render/src/plan.rs 对齐），
//! 外加 `<out 文件名>.sweep.f64`。
//!
//! 退出码：0 = 写好且校准达标、3 = 写好但校准未达标（`usable_for_measurement=false`）、
//! 2 = 输入/用法错误、1 = 写输出失败。

use std::path::{Path, PathBuf};

use crate::measure_cli::{write_json, Args, CliError, EXIT_OK, EXIT_REJECTED};
use khaen_calibration::measure::read_npy;
use khaen_calibration::render_spec::{
    build_render_level_spec, read_playback, ChannelMeasurement, PlaybackFormat,
    RenderLevelSpecConfig,
};

pub fn run(args: &[String]) -> u8 {
    crate::cli::set_args(args);
    run_cli()
}

fn run_cli() -> u8 {
    match run_tool() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("khaen-render-levels: {}: {}", error.code(), error.message());
            error.exit_code()
        }
    }
}

fn run_tool() -> Result<u8, CliError> {
    let mut args = Args::from_env();
    let mut ramp = None;
    let mut playback = None;
    let mut sweep = None;
    let mut out = None;
    let mut playback_format = None;
    let mut playback_channels = None;
    let mut sub_channels: Vec<usize> = Vec::new();
    let mut speaker_map: Vec<(usize, usize)> = Vec::new();
    let mut config = RenderLevelSpecConfig::default();
    while let Some(flag) = args.next_raw() {
        match flag.as_str() {
            "--ramp" => ramp = Some(args.path("--ramp")?),
            "--playback" => playback = Some(args.path("--playback")?),
            "--sweep" => sweep = Some(args.path("--sweep")?),
            "--out" => out = Some(args.path("--out")?),
            "--playback-format" => {
                let text = args.value("--playback-format")?;
                playback_format = Some(PlaybackFormat::parse(&text).ok_or_else(|| {
                    CliError::new(
                        "E_USAGE",
                        format!("--playback-format must be wav|f64le|f32le, got {text:?}"),
                    )
                })?);
            }
            "--playback-channels" => playback_channels = Some(args.usize("--playback-channels")?),
            "--sample-rate" => config.sample_rate = args.usize("--sample-rate")? as u32,
            "--output-channels" => config.output_channels = args.usize("--output-channels")?,
            "--target-spl" => config.target_spl_db = args.f64("--target-spl")?,
            "--tolerance" => config.spl_tolerance_db = args.f64("--tolerance")?,
            "--peak-ceiling" => config.peak_ceiling_dbfs = args.f64("--peak-ceiling")?,
            "--max-gain" => config.max_gain_db = args.f64("--max-gain")?,
            "--target-band" => {
                let values = args.f64_list("--target-band")?;
                if values.len() != 2 {
                    return Err(CliError::new(
                        "E_USAGE",
                        "--target-band needs two frequencies, e.g. 50,200",
                    ));
                }
                config.target_band_hz = (values[0], values[1]);
            }
            "--sub-channel" => sub_channels.push(args.usize("--sub-channel")?),
            "--speaker-map" => {
                let raw = args.value("--speaker-map")?;
                for item in raw.split(',') {
                    let (speaker, channel) = item.split_once(':').ok_or_else(|| {
                        CliError::new(
                            "E_USAGE",
                            format!("--speaker-map item {item:?} must be <speaker>:<channel>"),
                        )
                    })?;
                    let speaker = speaker.trim().parse::<usize>().map_err(|_| {
                        CliError::new("E_USAGE", format!("--speaker-map speaker {speaker:?}"))
                    })?;
                    let channel = channel.trim().parse::<usize>().map_err(|_| {
                        CliError::new("E_USAGE", format!("--speaker-map channel {channel:?}"))
                    })?;
                    speaker_map.push((speaker, channel));
                }
            }
            other => {
                return Err(CliError::new(
                    "E_USAGE",
                    format!("unknown argument {other:?}"),
                ))
            }
        }
    }
    let ramp = ramp.ok_or_else(|| {
        CliError::new(
            "E_USAGE",
            "khaen-render-levels --ramp ramp.json --playback play.f64 --sweep sweep.npy --out spec.json [--peak-ceiling -24]",
        )
    })?;
    let playback = playback.ok_or_else(|| CliError::new("E_USAGE", "--playback is required"))?;
    let sweep = sweep.ok_or_else(|| CliError::new("E_USAGE", "--sweep is required"))?;
    let out = out.ok_or_else(|| CliError::new("E_USAGE", "--out is required"))?;

    let measurements = read_ramp_measurements(&ramp, &sub_channels, &speaker_map)?;
    let format = playback_format
        .or_else(|| PlaybackFormat::from_extension(&playback))
        .ok_or_else(|| {
            CliError::new(
                "E_USAGE",
                "--playback-format is required for playback files without a .wav/.f64/.f32 suffix",
            )
        })?;
    // WAV 自带声道数；裸格式必须由调用方给。
    let channels = match playback_channels {
        Some(value) => value,
        None if format == PlaybackFormat::Wav => 0,
        None => {
            return Err(CliError::new(
                "E_USAGE",
                "--playback-channels is required for raw playback files",
            ))
        }
    };
    let playback_data = read_playback(&playback, format, channels, f64::from(config.sample_rate))
        .map_err(|message| CliError::new("E_INPUT", message))?;

    // 扫频转存成 f64le，spec 里用相对路径引用（render 按 spec 所在目录解析）。
    let spec_name = out
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "spec.json".to_string());
    let sweep_name = format!("{spec_name}.sweep.f64");
    let sweep_path = out.with_file_name(&sweep_name);
    let sweep_samples = read_sweep(&sweep)?;
    if sweep_path.exists() {
        return Err(CliError::new(
            "E_WRITE",
            format!(
                "{} already exists; refusing to overwrite",
                sweep_path.display()
            ),
        ));
    }
    let mut bytes = Vec::with_capacity(sweep_samples.len() * 8);
    for value in &sweep_samples {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    std::fs::write(&sweep_path, &bytes).map_err(|error| {
        CliError::new(
            "E_WRITE",
            format!("write {}: {error}", sweep_path.display()),
        )
    })?;

    let mut notes = vec![
        format!("measured SPL from ramp artifact {}", ramp.display()),
        format!(
            "reference_dbfs computed from the calibration playback file {} with the khaen-render 1/3-octave rule",
            playback.display()
        ),
        format!("sweep source {}", sweep.display()),
    ];
    if !sub_channels.is_empty() {
        notes.push(format!(
            "channels treated as subwoofers (render wake prelude): {sub_channels:?}"
        ));
    }
    let spec = build_render_level_spec(
        &config,
        &playback_data,
        &measurements,
        &playback.display().to_string(),
        &sweep_name,
        sweep_samples.len(),
        notes,
    )
    .map_err(|message| CliError::new("E_INPUT", message))?;
    if spec.playback_path.is_empty() {
        return Err(CliError::new("E_INPUT", "empty playback path"));
    }
    write_json(&out, &format!("{}\n", spec.to_json()))?;
    let summary = serde_json::json!({
        "ok": spec.usable_for_measurement,
        "tool": "khaen-render-levels",
        "out": out.display().to_string(),
        "sweep": sweep_path.display().to_string(),
        "speakers": spec.speakers.len(),
        "peak_ceiling_dbfs": config.peak_ceiling_dbfs,
        "target_spl_db": config.target_spl_db,
        "usable_for_measurement": spec.usable_for_measurement,
    });
    println!("{summary}");
    Ok(if spec.usable_for_measurement {
        EXIT_OK
    } else {
        EXIT_REJECTED
    })
}

/// 从爬坡产物里取每声道的「频带 + 实测 SPL」。
fn read_ramp_measurements(
    path: &Path,
    sub_channels: &[usize],
    speaker_map: &[(usize, usize)],
) -> Result<Vec<ChannelMeasurement>, CliError> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| CliError::new("E_INPUT", format!("read {}: {error}", path.display())))?;
    let document: serde_json::Value = serde_json::from_str(&text)
        .map_err(|error| CliError::new("E_INPUT", format!("parse {}: {error}", path.display())))?;
    let channels = document["channels"]
        .as_array()
        .ok_or_else(|| CliError::new("E_INPUT", "ramp artifact: channels must be an array"))?;
    if channels.is_empty() {
        return Err(CliError::new("E_INPUT", "ramp artifact: no channels"));
    }
    let mut measurements = Vec::with_capacity(channels.len());
    for (index, channel) in channels.iter().enumerate() {
        let channel_id = channel["channel"]
            .as_u64()
            .ok_or_else(|| CliError::new("E_INPUT", "ramp artifact: channel.channel is required"))?
            as usize;
        let bands_hz: Vec<f64> = channel["bands_hz"]
            .as_array()
            .ok_or_else(|| CliError::new("E_INPUT", "ramp artifact: channel.bands_hz is required"))?
            .iter()
            .map(|value| value.as_f64().unwrap_or(f64::NAN))
            .collect();
        let spl_db: Vec<f64> = channel["measured_db_spl"]
            .as_array()
            .ok_or_else(|| {
                CliError::new(
                    "E_INPUT",
                    "ramp artifact: channel.measured_db_spl is required (run the ramp first)",
                )
            })?
            .iter()
            // null = 那一带没测到；绝不能当 0 dB 用，所以转成 NaN 让下游校验拒掉。
            .map(|value| value.as_f64().unwrap_or(f64::NAN))
            .collect();
        let speaker = speaker_map
            .iter()
            .find(|(_, mapped)| *mapped == channel_id)
            .map(|(speaker, _)| *speaker)
            .unwrap_or(index);
        let role = if sub_channels.contains(&channel_id) {
            "sub".to_string()
        } else {
            "lf".to_string()
        };
        measurements.push(ChannelMeasurement {
            speaker,
            channel: channel_id,
            role,
            bands_hz,
            spl_db,
        });
    }
    Ok(measurements)
}

/// 读扫频：.npy 或 f64le 裸文件。
fn read_sweep(path: &Path) -> Result<Vec<f64>, CliError> {
    match path.extension().and_then(|value| value.to_str()) {
        Some("npy") => {
            let array = read_npy(path).map_err(|message| CliError::new("E_INPUT", message))?;
            let values = array
                .as_1d()
                .map_err(|message| CliError::new("E_INPUT", message))?
                .to_vec();
            Ok(values)
        }
        _ => {
            let bytes = std::fs::read(path).map_err(|error| {
                CliError::new("E_INPUT", format!("read {}: {error}", path.display()))
            })?;
            if bytes.len() % 8 != 0 {
                return Err(CliError::new(
                    "E_INPUT",
                    format!("{} is not a whole number of f64 samples", path.display()),
                ));
            }
            let mut values = Vec::with_capacity(bytes.len() / 8);
            // 不用 chunks_exact：clippy 会要求换成 as_chunks，而那是 1.88 的 API，
            // 本仓 rust-version = 1.87。显式下标照样读得清。
            for index in (0..bytes.len()).step_by(8) {
                let mut raw = [0u8; 8];
                raw.copy_from_slice(&bytes[index..index + 8]);
                values.push(f64::from_le_bytes(raw));
            }
            Ok(values)
        }
    }
}

/// 未使用但在文档里出现的路径类型（避免 import 报警）。
const _: Option<PathBuf> = None;
