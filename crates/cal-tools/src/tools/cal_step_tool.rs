//! khaen-cal-step：明早"一键测量"的离线自检 CLI（L1/L2/L3）。
//!
//! 用法（现场照抄）：
//!
//!   # L1 采集链自检：本底噪声 / 1 kHz 电平 / 多文件重复性
//!   khaen-cal-step l1 --wav quiet1.wav --wav quiet2.wav --wav quiet3.wav --out out/l1
//!
//!   # L2 扫频 -> IR -> PEQ 拟合 -> 残差判定（--ref-wav 给播放用的扫频 WAV）
//!   khaen-cal-step l2 --wav capture.wav --ref-wav sweep.wav --out out/l2
//!
//!   # L3 分频 / FIR 判据（低音支路在前、高音支路在后）
//!   khaen-cal-step l3 --wav low.wav --wav high.wav --crossover-hz 80 --out out/l3
//!
//! 退出码：0 = 判据全过；1 = 判据未过（产物照样写）；2 = 用法/输入错误；3 = 写产物失败。
//!
//! 所有子命令都是纯离线计算：不打开声卡、不发声、不连设备。唯一的"外部动作"是 l1 的
//! --cmd（显式给出才执行，用于现场录音），默认不跑任何命令。

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::cal_step::l1;
use crate::cal_step::l2;
use crate::cal_step::l3::Role;
use crate::cal_step::{
    l3, print_summary, print_verdict, require_out_dir, Args, Artifact, ArtifactSink, StepError,
    StepReport, StepResult, EXIT_FAIL, EXIT_PASS, EXIT_USAGE, EXIT_WRITE,
};

pub fn run(args: &[String]) -> u8 {
    crate::cli::set_args(args);
    run_cli()
}

fn run_cli() -> u8 {
    match run_tool() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("khaen-cal-step: {error}");
            if error.is_write() {
                EXIT_WRITE
            } else {
                EXIT_USAGE
            }
        }
    }
}

fn run_tool() -> StepResult<u8> {
    let mut args = Args::default();
    let Some(command) = args.take() else {
        print_usage();
        return Ok(EXIT_USAGE);
    };
    match command.as_str() {
        "l1" => run_l1(args),
        "l2" => run_l2(args),
        "l3" => run_l3(args),
        "-h" | "--help" | "help" => {
            print_usage();
            Ok(EXIT_PASS)
        }
        other => Err(StepError::usage(format!(
            "unknown subcommand {other:?} (expected l1, l2, l3 or --help)"
        ))),
    }
}

fn print_usage() {
    println!(
        "\
khaen-cal-step —— 明早一键测量自检（离线，不碰设备）

  khaen-cal-step l1 --out DIR [--wav FILE ...] [--ref-wav FILE]
      [--noise-max-dbfs -70] [--drift-max-samples 1] [--level-tolerance-db 0.2]
      [--analyze-seconds 30] [--block 8192] [--max-lag-ms 20]
      [--record-seconds N --cmd \"arecord ...\"]

  khaen-cal-step l2 --wav FILE --out DIR [--ref-wav FILE]
      [--sweep-seconds 5] [--sweep-start-hz 20] [--sweep-end-hz 20000]
      [--tail-s 0.9] [--reg 0.00001] [--target flat|tilt10]
      [--residual-max-db 1.5] [--ir-seconds 1.0] [--offset-s S]

  khaen-cal-step l3 --out DIR [--wav low.wav --wav high.wav | --wav full.wav]
      [--crossover-hz 80] [--ref-wav FILE]
      [--low-slope-db-oct -24] [--high-slope-db-oct 24]
      [--slope-tolerance-db-oct 2] [--level-tolerance-db 1] [--gd-tolerance-ms 0.2]
      [--ir-seconds 0.5]

产物（每个 --out 目录）：l1.json/l1.md、l2.json/l2.md、l3.json/l3.md 及证据 CSV/JSON；
落盘 JSON 统一 schema khaen-cal-step/v1；每个产物写盘前打印路径，报告里带 sha256。
退出码：0 通过 / 1 判据未过 / 2 用法或输入错误 / 3 写产物失败。"
    );
}

// ---------------------------------------------------------------------------
// 通用收尾：md -> json -> stdout
// ---------------------------------------------------------------------------

/// 报告输入（收拢参数，避免超长参数表）。
struct ReportInput {
    step: &'static str,
    pass: bool,
    criteria: Value,
    measurements: Value,
    warnings: Vec<String>,
    md_name: &'static str,
    json_name: &'static str,
}

/// 写 markdown + JSON 报告并打印判决；返回退出码。
fn finish_report(
    sink: &mut ArtifactSink,
    input: ReportInput,
    md_body: impl Fn(&[Artifact]) -> String,
) -> StepResult<u8> {
    let md_text = md_body(sink.artifacts());
    sink.write_text(input.md_name, &md_text)?;
    let artifacts = sink.snapshot();
    let report = StepReport {
        step: input.step,
        pass: input.pass,
        criteria: input.criteria.clone(),
        measurements: input.measurements.clone(),
        artifacts: artifacts.clone(),
        warnings: input.warnings,
    };
    let json_value = report.to_json();
    let json_artifact = sink.write_json(input.json_name, &json_value)?;
    let json_path = PathBuf::from(&json_artifact.path);
    print_verdict(input.step, input.pass, &input.criteria, &input.measurements);
    println!("[{}] json sha256: {}", input.step, json_artifact.sha256);
    print_summary(input.step, input.pass, &json_path, &artifacts);
    Ok(if input.pass { EXIT_PASS } else { EXIT_FAIL })
}

// ---------------------------------------------------------------------------
// l1
// ---------------------------------------------------------------------------

fn run_l1(mut args: Args) -> StepResult<u8> {
    let mut config = l1::L1Config::default();
    let mut out: Option<PathBuf> = None;
    let mut wavs: Vec<PathBuf> = Vec::new();
    let mut record_seconds: Option<f64> = None;
    let mut record_command: Option<String> = None;
    while let Some(arg) = args.take() {
        match arg.as_str() {
            "--out" => out = Some(args.path("--out")?),
            "--wav" => wavs.push(args.path("--wav")?),
            "--ref-wav" => config.ref_wav = Some(args.path("--ref-wav")?),
            "--noise-max-dbfs" => config.noise_max_dbfs = args.number("--noise-max-dbfs")?,
            "--drift-max-samples" => {
                config.drift_max_samples = args.number("--drift-max-samples")?
            }
            "--level-tolerance-db" => {
                config.level_tolerance_db = args.number("--level-tolerance-db")?
            }
            "--analyze-seconds" => config.analyze_seconds = args.number("--analyze-seconds")?,
            "--block" => config.block_frames = args.count("--block")?.max(256),
            "--max-lag-ms" => config.max_lag_ms = args.number("--max-lag-ms")?,
            "--record-seconds" => record_seconds = Some(args.number("--record-seconds")?),
            "--cmd" => record_command = Some(args.value("--cmd")?),
            other => return Err(StepError::usage(format!("l1: unknown argument {other:?}"))),
        }
    }
    let out = out.ok_or_else(|| StepError::usage("l1: --out DIR is required"))?;
    require_out_dir(&out)?;
    if let Some(command) = &record_command {
        let timeout = record_seconds.map(|seconds| seconds.max(0.0) + 20.0);
        run_record_command(command, timeout)?;
    }
    if record_seconds.is_some() && record_command.is_none() {
        return Err(StepError::usage(
            "l1: --record-seconds needs --cmd \"arecord ...\" (and --wav pointing at its output)",
        ));
    }
    if wavs.is_empty() {
        return Err(StepError::usage(
            "l1: at least one --wav is required (default: analyze existing files, no recording)",
        ));
    }
    let outcome = l1::analyze(&wavs, &config)?;
    let pass = outcome.pass();
    let mut sink = ArtifactSink::new(&out);
    sink.write_text("l1_bands.csv", &outcome.bands_csv())?;
    let criteria = outcome.criteria_json(&config);
    let measurements = outcome.measurements_json();
    finish_report(
        &mut sink,
        ReportInput {
            step: l1::STEP,
            pass,
            criteria,
            measurements,
            warnings: outcome.warnings.clone(),
            md_name: "l1.md",
            json_name: "l1.json",
        },
        |artifacts| l1::report_markdown(&outcome, &config, artifacts),
    )
}

/// 跑外部录音命令（只在显式给 --cmd 时调用；工具本身不猜设备）。
fn run_record_command(command: &str, timeout_seconds: Option<f64>) -> StepResult<()> {
    println!("[record] {command}");
    let mut child = if cfg!(windows) {
        Command::new("cmd").arg("/C").arg(command).spawn()
    } else {
        Command::new("sh").arg("-c").arg(command).spawn()
    }
    .map_err(|error| StepError::new("E_RECORD", format!("spawn failed: {error}")))?;
    let deadline = timeout_seconds
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .map(|seconds| Instant::now() + Duration::from_secs_f64(seconds));
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                println!("[record] exit: {status}");
                if !status.success() {
                    return Err(StepError::new(
                        "E_RECORD",
                        format!("recording command failed: {status}"),
                    ));
                }
                return Ok(());
            }
            Ok(None) => {
                if let Some(deadline) = deadline {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(StepError::new("E_RECORD", "recording command timed out"));
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => return Err(StepError::new("E_RECORD", format!("wait failed: {error}"))),
        }
    }
}

// ---------------------------------------------------------------------------
// l2
// ---------------------------------------------------------------------------

fn run_l2(mut args: Args) -> StepResult<u8> {
    let mut config = l2::L2Config::default();
    let mut out: Option<PathBuf> = None;
    let mut wav: Option<PathBuf> = None;
    while let Some(arg) = args.take() {
        match arg.as_str() {
            "--out" => out = Some(args.path("--out")?),
            "--wav" => {
                if wav.is_some() {
                    return Err(StepError::usage("l2: exactly one --wav is supported"));
                }
                wav = Some(args.path("--wav")?);
            }
            "--ref-wav" => config.ref_wav = Some(args.path("--ref-wav")?),
            "--sweep-seconds" => config.sweep_seconds = args.number("--sweep-seconds")?,
            "--sweep-start-hz" => config.sweep_start_hz = args.number("--sweep-start-hz")?,
            "--sweep-end-hz" => config.sweep_end_hz = args.number("--sweep-end-hz")?,
            "--tail-s" => config.tail_s = args.number("--tail-s")?,
            "--reg" => config.reg = args.number("--reg")?,
            "--target" => config.target = args.value("--target")?,
            "--residual-max-db" => config.residual_max_db = args.number("--residual-max-db")?,
            "--ir-seconds" => config.ir_seconds = args.number("--ir-seconds")?,
            "--offset-s" => config.offset_seconds = Some(args.number("--offset-s")?),
            other => return Err(StepError::usage(format!("l2: unknown argument {other:?}"))),
        }
    }
    let out = out.ok_or_else(|| StepError::usage("l2: --out DIR is required"))?;
    require_out_dir(&out)?;
    let wav = wav.ok_or_else(|| StepError::usage("l2: --wav FILE is required"))?;
    let outcome = l2::run(&wav, &config)?;
    let pass = outcome.pass();
    let mut sink = ArtifactSink::new(&out);
    sink.write_text("l2_ir.csv", &outcome.ir_csv())?;
    sink.write_text("l2_residual.csv", &outcome.residual_csv())?;
    sink.write_text("l2_peq.json", &format!("{}\n", outcome.peq_json))?;
    sink.write_text(
        "l2_fit_report.json",
        &format!("{}\n", outcome.fit_report_json),
    )?;
    let criteria = outcome.criteria_json(&config);
    let measurements = outcome.measurements_json();
    finish_report(
        &mut sink,
        ReportInput {
            step: l2::STEP,
            pass,
            criteria,
            measurements,
            warnings: outcome.warnings.clone(),
            md_name: "l2.md",
            json_name: "l2.json",
        },
        |artifacts| l2::report_markdown(&outcome, &config, artifacts),
    )
}

// ---------------------------------------------------------------------------
// l3
// ---------------------------------------------------------------------------

fn run_l3(mut args: Args) -> StepResult<u8> {
    let mut config = l3::L3Config::default();
    let mut out: Option<PathBuf> = None;
    let mut inputs: Vec<(Option<Role>, PathBuf)> = Vec::new();
    while let Some(arg) = args.take() {
        match arg.as_str() {
            "--out" => out = Some(args.path("--out")?),
            "--wav" => {
                let raw = args.value("--wav")?;
                let (role, path) = match raw.split_once('=') {
                    Some((prefix, rest)) => {
                        let role = Role::parse_prefix(prefix).ok_or_else(|| {
                            StepError::usage(format!(
                                "l3: --wav prefix must be low= / high= / full=, got {prefix:?}"
                            ))
                        })?;
                        (Some(role), PathBuf::from(rest))
                    }
                    None => (None, PathBuf::from(raw)),
                };
                inputs.push((role, path));
            }
            "--ref-wav" => config.ref_wav = Some(args.path("--ref-wav")?),
            "--crossover-hz" => config.crossover_hz = args.number("--crossover-hz")?,
            "--low-slope-db-oct" => config.low_slope_db_oct = args.number("--low-slope-db-oct")?,
            "--high-slope-db-oct" => {
                config.high_slope_db_oct = args.number("--high-slope-db-oct")?
            }
            "--slope-tolerance-db-oct" => {
                config.slope_tolerance_db_oct = args.number("--slope-tolerance-db-oct")?
            }
            "--level-tolerance-db" => {
                config.level_tolerance_db = args.number("--level-tolerance-db")?
            }
            "--gd-tolerance-ms" => config.gd_tolerance_ms = args.number("--gd-tolerance-ms")?,
            "--ir-seconds" => config.ir_seconds = args.number("--ir-seconds")?,
            other => return Err(StepError::usage(format!("l3: unknown argument {other:?}"))),
        }
    }
    let out = out.ok_or_else(|| StepError::usage("l3: --out DIR is required"))?;
    require_out_dir(&out)?;
    if inputs.is_empty() {
        return Err(StepError::usage("l3: at least one --wav is required"));
    }
    if inputs.len() > 2 {
        return Err(StepError::usage(
            "l3: at most two --wav (low then high, or single full-range)",
        ));
    }
    let resolved: Vec<(Role, PathBuf)> = inputs
        .iter()
        .enumerate()
        .map(|(index, (role, path))| {
            let role = match role {
                Some(role) => *role,
                None => match inputs.len() {
                    1 => Role::Full,
                    _ if index == 0 => Role::Low,
                    _ => Role::High,
                },
            };
            (role, path.clone())
        })
        .collect();
    let outcome = l3::run(&resolved, &config)?;
    let pass = outcome.pass();
    let mut sink = ArtifactSink::new(&out);
    sink.write_text("l3_response.csv", &outcome.response_csv())?;
    let criteria = outcome.criteria_json(&config);
    let measurements = outcome.measurements_json();
    finish_report(
        &mut sink,
        ReportInput {
            step: l3::STEP,
            pass,
            criteria,
            measurements,
            warnings: outcome.warnings.clone(),
            md_name: "l3.md",
            json_name: "l3.json",
        },
        |artifacts| l3::report_markdown(&outcome, &config, artifacts),
    )
}
