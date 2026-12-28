//! 离线实验台命令。不访问音频设备。

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use khaen_mimo_room_lab::report::{run_round1, run_self_check};

fn main() -> ExitCode {
    match real_main() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("{err:#}");
            ExitCode::from(1)
        }
    }
}

fn real_main() -> anyhow::Result<ExitCode> {
    let mut args = env::args().skip(1);
    let cmd = args.next().unwrap_or_else(|| "help".into());
    match cmd.as_str() {
        "self-check" | "self-check-hybrid" => {
            let checks = if cmd == "self-check-hybrid" {
                khaen_mimo_room_lab::round3::run_declared_checks()?
            } else {
                run_self_check()?
            };
            let mut failed = false;
            for c in &checks {
                println!("{} {} {}", c.name, c.status, c.detail);
                if c.status != "pass" {
                    failed = true;
                }
            }
            Ok(if failed {
                ExitCode::from(2)
            } else {
                ExitCode::SUCCESS
            })
        }
        "run" | "round2" | "round2-cv" | "round2-composite" | "round2-relative" | "round3" => {
            let mut seed = 1u64;
            let mut count = 1u64;
            let mut out = PathBuf::from("target/mimo-room-lab").join(if cmd != "run" {
                cmd.as_str()
            } else {
                "round1"
            });
            while let Some(a) = args.next() {
                match a.as_str() {
                    "--seed" => {
                        seed = args
                            .next()
                            .ok_or_else(|| anyhow::anyhow!("--seed 需要值"))?
                            .parse()?;
                    }
                    "--count" if cmd != "run" => {
                        count = args
                            .next()
                            .ok_or_else(|| anyhow::anyhow!("--count 需要值"))?
                            .parse()?;
                    }
                    "--out" => {
                        out = PathBuf::from(
                            args.next().ok_or_else(|| anyhow::anyhow!("--out 需要值"))?,
                        );
                    }
                    other => anyhow::bail!("未知参数 {other}"),
                }
            }
            if cmd == "round3" {
                let trials = khaen_mimo_room_lab::round3::run_experiment(seed, count, &out)?;
                for trial in &trials {
                    if let Some(e) = &trial.evidence {
                        println!(
                            "seed={} hybrid={} algorithm={} full_band={} median={:.3} worst={:.3} max_prediction_error={:.5} dB",
                            trial.seed,
                            trial.hybrid_self_check,
                            trial.algorithm,
                            trial.full_band,
                            e.median_g_db,
                            e.worst_g_db,
                            e.max_prediction_error_db
                        );
                    } else {
                        eprintln!(
                            "seed={} {}",
                            trial.seed,
                            trial.error.as_deref().unwrap_or("模拟器自检失败")
                        );
                    }
                }
                return Ok(if trials.iter().any(|t| t.evidence.is_none()) {
                    ExitCode::from(2)
                } else if trials.iter().any(|t| t.algorithm != "pass") {
                    ExitCode::from(3)
                } else {
                    ExitCode::SUCCESS
                });
            }
            if cmd != "run" {
                use khaen_mimo_room_lab::round2::{run_experiment, Experiment};
                let experiment = match cmd.as_str() {
                    "round2-cv" => Experiment::CrossValidation,
                    "round2-composite" => Experiment::Composite,
                    "round2-relative" => Experiment::Relative,
                    _ => Experiment::Guarded,
                };
                let trials = run_experiment(seed, count, &out, experiment)?;
                for trial in &trials {
                    if let (Some(flat), Some(guard), Some(e)) = (
                        &trial.flat_reference,
                        &trial.guarded_reference,
                        &trial.evidence,
                    ) {
                        let label = if let Some(r) = &trial.composite_reference {
                            format!(
                                "composite={:.3}/{:.3} relative",
                                r.median_g_db, r.worst_g_db
                            )
                        } else if let Some(s) = &trial.selection {
                            format!("cv={:?}", s.selected)
                        } else {
                            format!("{experiment:?}")
                        };
                        println!(
                            "seed={} flat={:.3}/{:.3} guarded={:.3}/{:.3} {label} {} median={:.3} worst={:.3} max_prediction_error={:.5} dB",
                            trial.seed, flat.median_g_db, flat.worst_g_db, guard.median_g_db,
                            guard.worst_g_db, trial.algorithm, e.median_g_db, e.worst_g_db,
                            e.max_prediction_error_db
                        );
                        continue;
                    }
                    if let (Some(flat), Some(raw), Some(e)) =
                        (&trial.flat_reference, &trial.unguarded, &trial.evidence)
                    {
                        println!(
                            "seed={} flat={:.3}/{:.3} shorten={:.3}/{:.3} guarded={} median={:.3} worst={:.3} max_prediction_error={:.5} dB",
                            trial.seed,
                            flat.median_g_db,
                            flat.worst_g_db,
                            raw.median_g_db,
                            raw.worst_g_db,
                            trial.algorithm,
                            e.median_g_db,
                            e.worst_g_db,
                            e.max_prediction_error_db
                        );
                    } else {
                        eprintln!(
                            "seed={} {}",
                            trial.seed,
                            trial.error.as_deref().unwrap_or("模拟器自检失败")
                        );
                    }
                }
                return Ok(if trials.iter().any(|t| t.evidence.is_none()) {
                    ExitCode::from(2)
                } else if trials.iter().any(|t| t.algorithm != "pass") {
                    ExitCode::from(3)
                } else {
                    ExitCode::SUCCESS
                });
            }
            let report = run_round1(seed, Some(&out))?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            if report.simulator_self_check != "pass" {
                Ok(ExitCode::from(2))
            } else {
                Ok(ExitCode::SUCCESS)
            }
        }
        "offline-review" => {
            let mut root = PathBuf::from("target/mimo-room-lab/existing-irs");
            let mut out = PathBuf::from("target/mimo-room-lab/offline-review");
            while let Some(a) = args.next() {
                match a.as_str() {
                    "--root" => {
                        root = PathBuf::from(
                            args.next()
                                .ok_or_else(|| anyhow::anyhow!("--root 需要值"))?,
                        );
                    }
                    "--out" => {
                        out = PathBuf::from(
                            args.next().ok_or_else(|| anyhow::anyhow!("--out 需要值"))?,
                        );
                    }
                    other => anyhow::bail!("未知参数 {other}"),
                }
            }
            let review = khaen_mimo_room_lab::round3::review_existing_measurements(&root)?;
            std::fs::create_dir_all(&out)?;
            std::fs::write(out.join("report.json"), serde_json::to_vec_pretty(&review)?)?;
            println!("{}", serde_json::to_string_pretty(&review)?);
            Ok(ExitCode::SUCCESS)
        }
        _ => {
            eprintln!("用法: khaen-mimo-room-lab self-check|self-check-hybrid | run [--seed N] [--out DIR] | round2|round2-cv|round2-composite|round2-relative|round3 [--seed N] [--count N] [--out DIR] | offline-review [--root DIR] [--out DIR]");
            Ok(ExitCode::from(1))
        }
    }
}
