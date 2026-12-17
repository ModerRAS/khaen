//! khaen-cal-metrics —— 从一次 UMIK raw 录音反解系统 IR 并算指标。
//!
//! 用法：
//!
//!   khaen-cal-metrics --raw d12_flat_r5_umik.raw --sweep sweep_hi.npy --out metrics.json
//!       [--channels 2] [--channel mean|0|1] [--sens-factor -0.011]
//!       [--keep-s 4.0] [--deconv-nfft 2097152] [--spec-nfft 524288] [--taps 8193]
//!
//! 输出（JSON，键序固定）：
//!
//! - `metrics`：flatness_b_db / late50_pct / tail_200_300_db / edt_ms / t20_ms / t30_ms；
//! - `band_levels_db`：B 用的 7 个 1/3 oct 带电平（dB，未归一）；
//! - `spl`：峰值/全段 RMS/有声部分 RMS，dBFS 与 dB SPL 两种（SPL = dBFS + 112.2 + SensFactor）；
//! - `--ir-out`：把反解出的系统 IR 以 float64 raw 落盘（逐级对拍 / 留证用）；
//! - `--band-spl`：额外给一份录制本身的**分带 dB SPL 表**（电平校准的测量原语）；
//!   默认取录音中段 200 ms，`--band-window` 可以指定窗口起点（扫频录音必须指定，
//!   否则量到的是某一瞬间而不是该频段的激励电平）；
//! - `system_ir`：反卷积后的峰值位置（核对 lead 是否合理）；
//! - `non_finite`：哪些指标算不出来（NaN）——**如实列出，不填空值**。
//!
//! 退出码：0 = 成功（个别指标 NaN 也算成功，但会在 non_finite 里列名）、
//! 2 = 输入/用法错误、1 = 写输出失败。

use crate::measure_cli::{write_json, Args, CliError, EXIT_OK};
use khaen_calibration::measure::{
    analyze_ir_metrics, read_npy, read_s24_3le_file, system_ir, ChannelSelection, IrMetricsConfig,
    SystemIrConfig, UMIK_SENS_FACTOR_DB,
};

pub fn run(args: &[String]) -> u8 {
    crate::cli::set_args(args);
    run_cli()
}

fn run_cli() -> u8 {
    match run_tool() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("khaen-cal-metrics: {}: {}", error.code(), error.message());
            error.exit_code()
        }
    }
}

fn run_tool() -> Result<u8, CliError> {
    let mut args = Args::from_env();
    let mut raw = None;
    let mut sweep_path = None;
    let mut out = None;
    let mut channels = 2usize;
    let mut selection = ChannelSelection::Mean;
    let mut sens_factor = UMIK_SENS_FACTOR_DB;
    let mut keep_seconds = khaen_calibration::measure::DEFAULT_KEEP_SECONDS;
    let mut deconv_nfft = khaen_calibration::measure::DEFAULT_DECONV_NFFT;
    let mut spec_nfft = khaen_calibration::measure::DEFAULT_SPEC_NFFT;
    let mut taps = khaen_calibration::measure::DEFAULT_BANDPASS_TAPS;
    let mut reg = khaen_calibration::measure::DEFAULT_DECONV_REG;
    let mut bands = khaen_calibration::measure::MEASURE_BANDS_HZ.to_vec();
    let mut band_spl = false;
    let mut ir_out = None;
    let mut band_window: Option<f64> = None;
    while let Some(flag) = args.next_raw() {
        match flag.as_str() {
            "--raw" => raw = Some(args.path("--raw")?),
            "--sweep" => sweep_path = Some(args.path("--sweep")?),
            "--out" => out = Some(args.path("--out")?),
            "--channels" => channels = args.usize("--channels")?,
            "--channel" => {
                let value = args.value("--channel")?;
                selection = match value.as_str() {
                    "mean" => ChannelSelection::Mean,
                    other => {
                        let index = other.parse::<usize>().map_err(|_| {
                            CliError::new(
                                "E_USAGE",
                                format!("--channel needs mean or an index, got {other:?}"),
                            )
                        })?;
                        ChannelSelection::Single(index)
                    }
                };
            }
            "--sens-factor" => sens_factor = args.f64("--sens-factor")?,
            "--keep-s" => keep_seconds = args.f64("--keep-s")?,
            "--deconv-nfft" => deconv_nfft = args.usize("--deconv-nfft")?,
            "--spec-nfft" => spec_nfft = args.usize("--spec-nfft")?,
            "--taps" => taps = args.usize("--taps")?,
            "--reg" => reg = args.f64("--reg")?,
            "--bands" => bands = args.f64_list("--bands")?,
            "--band-spl" => band_spl = true,
            "--ir-out" => ir_out = Some(args.path("--ir-out")?),
            "--band-window" => band_window = Some(args.f64("--band-window")?),
            other => {
                return Err(CliError::new(
                    "E_USAGE",
                    format!("unknown argument {other:?}"),
                ))
            }
        }
    }
    let raw = raw.ok_or_else(|| {
        CliError::new(
            "E_USAGE",
            "khaen-cal-metrics --raw FILE --sweep FILE --out FILE [--channels 2] [--channel mean|0|1]",
        )
    })?;
    let sweep_path = sweep_path.ok_or_else(|| CliError::new("E_USAGE", "--sweep is required"))?;
    let out = out.ok_or_else(|| CliError::new("E_USAGE", "--out is required"))?;

    let recording = read_s24_3le_file(&raw, channels, selection)
        .map_err(|message| CliError::new("E_INPUT", message))?;
    let sweep_array = read_npy(&sweep_path).map_err(|message| CliError::new("E_INPUT", message))?;
    let sweep = sweep_array
        .as_1d()
        .map_err(|message| CliError::new("E_INPUT", message))?
        .to_vec();
    if sweep.is_empty() {
        return Err(CliError::new("E_INPUT", "sweep array is empty"));
    }

    let ir_config = SystemIrConfig {
        sample_rate_hz: recording.sample_rate_hz,
        nfft: deconv_nfft,
        keep_seconds,
        reg,
    };
    let ir = system_ir(&recording.samples, &sweep, &ir_config)
        .map_err(|message| CliError::new("E_INPUT", message))?;
    // 逐级对拍用：把反解出来的系统 IR 原样落盘（float64 小端 raw）。
    // 「指标对不上」时第一步永远是先确认 IR 是否同一份，而不是猜标定。
    if let Some(path) = &ir_out {
        let mut bytes = Vec::with_capacity(ir.samples.len() * 8);
        for value in &ir.samples {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        let mut file = std::fs::File::create(path).map_err(|error| {
            CliError::new("E_WRITE", format!("create {}: {error}", path.display()))
        })?;
        use std::io::Write as _;
        file.write_all(&bytes).map_err(|error| {
            CliError::new("E_WRITE", format!("write {}: {error}", path.display()))
        })?;
    }
    let metrics_config = IrMetricsConfig {
        sample_rate_hz: recording.sample_rate_hz,
        spec_nfft,
        taps,
        bands_hz: bands.clone(),
        noise_floor_db: khaen_calibration::measure::DECAY_NOISE_FLOOR_DB,
    };
    let metrics = analyze_ir_metrics(&ir.samples, &metrics_config)
        .map_err(|message| CliError::new("E_INPUT", message))?;

    // 声压级：整段录音（不是 4 s IR 段），并单独给「有声部分」。
    let spl = khaen_calibration::measure::spl_summary(&recording.samples, sens_factor);
    let capture_band_spl = if band_spl {
        let config = khaen_calibration::measure::BandSplConfig {
            sample_rate_hz: recording.sample_rate_hz,
            centers_hz: bands.clone(),
            taps,
            window_seconds: khaen_calibration::measure::LATE_AFTER_SECONDS * 4.0,
            window_start_seconds: band_window,
            sens_factor_db: sens_factor,
        };
        Some(
            khaen_calibration::measure::band_spl(&recording.samples, &config)
                .map_err(|message| CliError::new("E_INPUT", message))?,
        )
    } else {
        None
    };

    let mut non_finite = Vec::new();
    for (name, value) in [
        ("flatness_b_db", metrics.flatness_b_db),
        ("late50_pct", metrics.late50_pct),
        ("tail_200_300_db", metrics.tail_200_300_db),
        ("edt_ms", metrics.edt_ms),
        ("t20_ms", metrics.t20_ms),
        ("t30_ms", metrics.t30_ms),
    ] {
        if !value.is_finite() {
            non_finite.push(name);
        }
    }

    let mut document = serde_json::Map::new();
    document.insert("schema".into(), "khaen-cal-metrics/v1".into());
    document.insert("tool".into(), "khaen-cal-metrics".into());
    document.insert("ok".into(), true.into());
    document.insert(
        "input".into(),
        serde_json::json!({
            "raw": raw.display().to_string(),
            "frames": recording.frames,
            "channels": recording.channels,
            "trailing_bytes": recording.trailing_bytes,
            "seconds": recording.frames as f64 / recording.sample_rate_hz,
            "selection": match selection {
                ChannelSelection::Mean => "mean".to_string(),
                ChannelSelection::Single(index) => index.to_string(),
            },
        }),
    );
    document.insert(
        "sweep".into(),
        serde_json::json!({
            "path": sweep_path.display().to_string(),
            "frames": sweep.len(),
            "seconds": sweep.len() as f64 / recording.sample_rate_hz,
            "npy_shape": sweep_array.shape,
        }),
    );
    document.insert(
        "config".into(),
        serde_json::json!({
            "sample_rate_hz": recording.sample_rate_hz,
            "deconv_nfft": deconv_nfft,
            "spec_nfft": spec_nfft,
            "keep_seconds": keep_seconds,
            "reg": reg,
            "taps": taps,
            "bands_hz": bands,
        }),
    );
    document.insert(
        "system_ir".into(),
        serde_json::json!({
            "samples": ir.samples.len(),
            "peak_index": ir.peak_index,
            "peak_ms": ir.peak_ms,
            "absolute_peak_index": ir.absolute_peak_index,
        }),
    );
    document.insert(
        "metrics".into(),
        serde_json::json!({
            "flatness_b_db": metrics.flatness_b_db,
            "late50_pct": metrics.late50_pct,
            "tail_200_300_db": metrics.tail_200_300_db,
            "edt_ms": metrics.edt_ms,
            "t20_ms": metrics.t20_ms,
            "t30_ms": metrics.t30_ms,
        }),
    );
    document.insert(
        "band_levels_db".into(),
        serde_json::json!(metrics.band_levels_db),
    );
    document.insert(
        "spl".into(),
        serde_json::json!({
            "peak_dbfs": spl.peak_dbfs,
            "peak_spl_db": spl.peak_spl_db,
            "rms_dbfs": spl.rms_dbfs,
            "rms_spl_db": spl.rms_spl_db,
            "active_rms_dbfs": spl.active_rms_dbfs,
            "active_rms_spl_db": spl.active_rms_spl_db,
            "sens_factor_db": spl.sens_factor_db,
        }),
    );
    if let Some(table) = &capture_band_spl {
        document.insert(
            "capture_band_spl".into(),
            serde_json::json!({
                "bands_hz": table.centers_hz,
                "levels_db_spl": table.levels_db_spl,
                "levels_dbfs": table.levels_dbfs,
                "window_frames": table.window_frames,
                "window_start": table.window_start,
                "window_end": table.window_end,
            }),
        );
    }
    document.insert("non_finite".into(), serde_json::json!(non_finite));
    let text = serde_json::to_string(&serde_json::Value::Object(document))
        .map_err(|error| CliError::new("E_WRITE", format!("serialize: {error}")))?;
    write_json(&out, &format!("{text}\n"))?;

    let summary = serde_json::json!({
        "ok": true,
        "tool": "khaen-cal-metrics",
        "out": out.display().to_string(),
        "flatness_b_db": metrics.flatness_b_db,
        "late50_pct": metrics.late50_pct,
        "non_finite": non_finite,
    });
    println!("{summary}");
    Ok(EXIT_OK)
}
