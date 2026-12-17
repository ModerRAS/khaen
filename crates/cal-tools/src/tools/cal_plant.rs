//! khaen-cal-plant —— 从一次多通道 raw 录音反解 plant（房间传递函数 H）。
//!
//! 用法：
//!
//!   khaen-cal-plant --dir S1500 --tag PL3 --sweep sweep_hi.npy --out plant_PL3.json
//!       [--fmax 1000] [--tailwin 1.5] [--nfft 524288] [--reg 0.001]
//!       [--onset-nfft 2097152] [--umik-channels 2] [--motu-channels 0,1]
//!       [--play-period 5.0] [--pre-roll 2048]
//!
//! 默认读 `<dir>/<tag>_umik.raw`（2 通道 S24_3LE，取 ch0）与
//! `<dir>/<tag>_motu.raw`（20 通道，取 --motu-channels 指定的两路），
//! 与 tmp/_lead/bench/build_plant3.py 的 recs 表一致：
//! （umik, 2ch, ch0）/（motu, 20ch, ch0）/（motu, 20ch, ch1）。
//!
//! 输出（JSON）：
//!
//! - `f`：频率轴（Hz，默认 10923 点、df = 48000/524288 = 0.091552734375 Hz，
//!   与既有 meas_next/H3.npz 逐点一致）；
//! - `h_re` / `h_im`：H，C 序 [mic][speaker][bin]；
//! - `mics`：每路检测到的扫频起点（样本 + 秒）；
//! - `self_check`：每只喇叭的 IR 峰位与 0–50 / 50–200 Hz 能量占比；
//! - `bad_speakers` / `self_check_ok`：判据结论。
//!
//! 退出码：0 = 自检通过、3 = 自检失败（**不是**用法错误，产物照样写出，因为失败本身是证据）、
//! 2 = 输入/用法错误、1 = 写输出失败。

use crate::measure_cli::{
    json_array, json_array_usize, json_escape, json_number, write_json, Args, CliError, EXIT_OK,
    EXIT_REJECTED,
};
use khaen_calibration::measure::{
    decode_s24_3le, read_npy, ChannelSelection, DEFAULT_BANDPASS_TAPS,
};
use khaen_calibration::plant::{build_plant, frequency_axis, PlantConfig, PlantMicInput};

pub fn run(args: &[String]) -> u8 {
    crate::cli::set_args(args);
    run_cli()
}

fn run_cli() -> u8 {
    match run_tool() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("khaen-cal-plant: {}: {}", error.code(), error.message());
            error.exit_code()
        }
    }
}

fn run_tool() -> Result<u8, CliError> {
    let mut args = Args::from_env();
    let mut dir = None;
    let mut tag = None;
    let mut sweep_path = None;
    let mut out = None;
    let mut config = PlantConfig::default();
    let mut umik_channels = 2usize;
    let mut motu_channels = 20usize;
    let mut motu_taken = vec![0usize, 1usize];
    while let Some(flag) = args.next_raw() {
        match flag.as_str() {
            "--dir" => dir = Some(args.path("--dir")?),
            "--tag" => tag = Some(args.value("--tag")?),
            "--sweep" => sweep_path = Some(args.path("--sweep")?),
            "--out" => out = Some(args.path("--out")?),
            "--fmax" => config.fmax_hz = args.f64("--fmax")?,
            "--tailwin" => config.tailwin_seconds = args.f64("--tailwin")?,
            "--nfft" => config.nfft = args.usize("--nfft")?,
            "--reg" => config.reg = args.f64("--reg")?,
            "--min-gap" => config.min_gap_seconds = args.f64("--min-gap")?,
            "--onset-nfft" => config.onset_nfft = args.usize("--onset-nfft")?,
            // 播放栅格：给出周期后所有喇叭共用一个时基（见 plant::play_period_seconds 文档）。
            // 不给则退回旧的逐喇叭检测起点行为。
            "--play-period" => config.play_period_seconds = Some(args.f64("--play-period")?),
            "--pre-roll" => config.pre_roll_frames = args.usize("--pre-roll")?,
            "--umik-channels" => umik_channels = args.usize("--umik-channels")?,
            "--motu-channels" => motu_channels = args.usize("--motu-channels")?,
            "--motu-take" => {
                let raw = args.value("--motu-take")?;
                let mut taken = Vec::new();
                for item in raw.split(',') {
                    taken.push(item.trim().parse::<usize>().map_err(|_| {
                        CliError::new(
                            "E_USAGE",
                            format!("--motu-take item {item:?} is not an integer"),
                        )
                    })?);
                }
                motu_taken = taken;
            }
            "--taps" => {
                // 只用于「频率轴上限」之外的说明性参数：plant 不用带限，带此处是为了
                // 早失败——用户误把它当指标工具传进来时立刻报错，而不是静默忽略。
                let _ = args.usize("--taps")?;
                return Err(CliError::new(
                    "E_USAGE",
                    "--taps 不适用于 plant（plant 不做带限）；请用 khaen-cal-metrics",
                ));
            }
            other => {
                return Err(CliError::new(
                    "E_USAGE",
                    format!("unknown argument {other:?}"),
                ))
            }
        }
    }
    let dir = dir.ok_or_else(|| {
        CliError::new(
            "E_USAGE",
            "khaen-cal-plant --dir DIR --tag TAG --sweep FILE --out FILE [--fmax 1000] [--tailwin 1.5]",
        )
    })?;
    let tag = tag.ok_or_else(|| CliError::new("E_USAGE", "--tag is required"))?;
    let sweep_path = sweep_path.ok_or_else(|| CliError::new("E_USAGE", "--sweep is required"))?;
    let out = out.ok_or_else(|| CliError::new("E_USAGE", "--out is required"))?;
    if motu_taken.is_empty() {
        return Err(CliError::new(
            "E_USAGE",
            "--motu-take must name at least one channel",
        ));
    }
    if let Some(period) = config.play_period_seconds {
        if !period.is_finite() || period <= 0.0 {
            return Err(CliError::new(
                "E_USAGE",
                format!("--play-period {period} must be finite and > 0 seconds"),
            ));
        }
    }
    let _ = DEFAULT_BANDPASS_TAPS; // 说明性引用：plant 不使用带限抽头。

    let sweep = read_npy(&sweep_path)
        .map_err(|message| CliError::new("E_INPUT", message))?
        .as_1d()
        .map_err(|message| CliError::new("E_INPUT", message))?
        .to_vec();

    let umik_path = dir.join(format!("{tag}_umik.raw"));
    let motu_path = dir.join(format!("{tag}_motu.raw"));
    let umik_bytes = std::fs::read(&umik_path).map_err(|error| {
        CliError::new("E_INPUT", format!("read {}: {error}", umik_path.display()))
    })?;
    let umik = decode_s24_3le(&umik_bytes, umik_channels, ChannelSelection::Single(0)).map_err(
        |message| CliError::new("E_INPUT", format!("{}: {message}", umik_path.display())),
    )?;
    let motu_bytes = std::fs::read(&motu_path).map_err(|error| {
        CliError::new("E_INPUT", format!("read {}: {error}", motu_path.display()))
    })?;
    // 扫频前的静音段：用来算设计频段信噪比（plant 自检的判据）。
    // 取第 1 段起点前 --quiet-lead 秒；不足则退到「文件开头到第一个起点的一半」。
    let umik_onsets = khaen_calibration::plant::find_onsets(
        &umik.samples,
        &sweep,
        config.speaker_channels.len(),
        (config.min_gap_seconds * config.sample_rate_hz) as usize,
        config.onset_nfft,
    )
    .map(|(onsets, _)| onsets)
    .unwrap_or_default();
    let quiet = umik_onsets.first().and_then(|first| {
        // 取起点之前最多 2 s 作噪声参考；扫频前导一般有 2.5 s 静音。
        let want = (2.0 * config.sample_rate_hz) as usize;
        let usable = (*first).min(want);
        if usable < 64 {
            None
        } else {
            Some(umik.samples[*first - usable..*first].to_vec())
        }
    });
    let mut mics = vec![PlantMicInput {
        label: "umik".to_string(),
        channel: 0,
        samples: umik.samples,
        quiet,
    }];
    for channel in &motu_taken {
        let decoded = decode_s24_3le(
            &motu_bytes,
            motu_channels,
            ChannelSelection::Single(*channel),
        )
        .map_err(|message| {
            CliError::new("E_INPUT", format!("{}: {message}", motu_path.display()))
        })?;
        mics.push(PlantMicInput {
            label: "motu".to_string(),
            channel: *channel,
            samples: decoded.samples,
            quiet: None,
        });
    }
    drop(umik_bytes);
    drop(motu_bytes);

    let plant =
        build_plant(&mics, &sweep, &config).map_err(|message| CliError::new("E_INPUT", message))?;
    let axis = frequency_axis(plant.sample_rate_hz, plant.nfft, config.fmax_hz)
        .map_err(|message| CliError::new("E_INPUT", message))?;

    let mut text = String::with_capacity(plant.h_re.len() * 40);
    text.push('{');
    text.push_str("\"schema\":\"khaen-plant/v1\"");
    text.push_str(",\"tool\":\"khaen-cal-plant\"");
    text.push_str(&format!(",\"tag\":\"{}\"", json_escape(&tag)));
    text.push_str(&format!(",\"ok\":{}", plant.self_check_ok));
    text.push_str(&format!(
        ",\"sample_rate_hz\":{}",
        json_number(plant.sample_rate_hz)
    ));
    text.push_str(&format!(",\"nfft\":{}", plant.nfft));
    text.push_str(&format!(
        ",\"tailwin_seconds\":{}",
        json_number(plant.tailwin_seconds)
    ));
    text.push_str(&format!(",\"fmax_hz\":{}", json_number(config.fmax_hz)));
    text.push_str(&format!(",\"reg\":{}", json_number(config.reg)));
    // 时基 provenance：必须写进产物。否则「逐喇叭重定相位零点」的 H 和「公共栅格」的 H
    // 在文件里长得一模一样——2026-12-09 那次失效正是因为这一点才难查。
    text.push_str(",\"play_period_seconds\":");
    match plant.play_period_seconds {
        Some(period) => text.push_str(&json_number(period)),
        None => text.push_str("null"),
    }
    text.push_str(&format!(",\"pre_roll_frames\":{}", plant.pre_roll_frames));
    text.push_str(&format!(",\"n_mics\":{}", plant.n_mics));
    text.push_str(&format!(",\"n_speakers\":{}", plant.n_speakers));
    text.push_str(",\"speaker_channels\":");
    text.push_str(&json_array_usize(&plant.speaker_channels));
    text.push_str(&format!(",\"n_bins\":{}", axis.len()));
    text.push_str(",\"h_layout\":\"C [mic][speaker][bin]\"");
    text.push_str(",\"sweep\":{");
    text.push_str(&format!(
        "\"path\":\"{}\",\"frames\":{}",
        json_escape(&sweep_path.display().to_string()),
        sweep.len()
    ));
    text.push('}');
    text.push_str(",\"f\":");
    text.push_str(&json_array(&plant.f));
    text.push_str(",\"h_re\":");
    text.push_str(&json_array(&plant.h_re));
    text.push_str(",\"h_im\":");
    text.push_str(&json_array(&plant.h_im));
    text.push_str(",\"mics\":[");
    for (index, mic) in plant.mics.iter().enumerate() {
        if index > 0 {
            text.push(',');
        }
        text.push('{');
        text.push_str(&format!("\"label\":\"{}\"", json_escape(&mic.label)));
        text.push_str(&format!(",\"channel\":{}", mic.channel));
        text.push_str(",\"onsets\":");
        text.push_str(&json_array_usize(&mic.onsets));
        text.push_str(",\"onsets_seconds\":");
        text.push_str(&json_array(&mic.onsets_seconds));
        // onsets = 本次实际使用的时基；detected_onsets = 互相关检测值。
        // 两者之差就是「若按旧路径做，时基误差会有多大」。
        text.push_str(",\"detected_onsets\":");
        text.push_str(&json_array_usize(&mic.detected_onsets));
        text.push_str(",\"detected_onsets_seconds\":");
        text.push_str(&json_array(&mic.detected_onsets_seconds));
        text.push('}');
    }
    text.push(']');
    text.push_str(",\"self_check\":[");
    for (index, check) in plant.checks.iter().enumerate() {
        if index > 0 {
            text.push(',');
        }
        text.push('{');
        text.push_str(&format!("\"speaker\":{}", check.speaker));
        text.push_str(&format!(",\"ir_peak\":{}", check.ir_peak));
        text.push_str(&format!(",\"low_pct\":{}", json_number(check.low_pct)));
        text.push_str(&format!(",\"mid_pct\":{}", json_number(check.mid_pct)));
        match check.design_band_snr_db {
            Some(snr) => text.push_str(&format!(",\"design_band_snr_db\":{}", json_number(snr))),
            None => text.push_str(",\"design_band_snr_db\":null"),
        }
        text.push_str(&format!(",\"bad\":{}", check.bad));
        text.push('}');
    }
    text.push(']');
    let bad: Vec<usize> = plant
        .checks
        .iter()
        .filter(|check| check.bad)
        .map(|check| check.speaker)
        .collect();
    text.push_str(",\"bad_speakers\":");
    text.push_str(&json_array_usize(&bad));
    text.push('}');
    text.push('\n');

    let summary = serde_json::json!({
        "ok": plant.self_check_ok,
        "tool": "khaen-cal-plant",
        "tag": tag,
        "out": out.display().to_string(),
        "n_bins": axis.len(),
        "n_mics": plant.n_mics,
        "n_speakers": plant.n_speakers,
        "bad_speakers": bad,
        "onsets_seconds": plant.mics.iter().map(|mic| &mic.onsets_seconds).collect::<Vec<_>>(),
    });
    write_json(&out, &text)?;
    println!("{summary}");
    Ok(if plant.self_check_ok {
        EXIT_OK
    } else {
        EXIT_REJECTED
    })
}
