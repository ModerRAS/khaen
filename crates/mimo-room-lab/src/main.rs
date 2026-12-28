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
        "self-check" => {
            let checks = run_self_check()?;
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
        "run" => {
            let mut seed = 1u64;
            let mut out = PathBuf::from("target/mimo-room-lab/round1");
            while let Some(a) = args.next() {
                match a.as_str() {
                    "--seed" => {
                        seed = args
                            .next()
                            .ok_or_else(|| anyhow::anyhow!("--seed 需要值"))?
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
            let report = run_round1(seed, Some(&out))?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            if report.simulator_self_check != "pass" {
                Ok(ExitCode::from(2))
            } else {
                Ok(ExitCode::SUCCESS)
            }
        }
        _ => {
            eprintln!("用法: khaen-mimo-room-lab self-check | run [--seed N] [--out DIR]");
            Ok(ExitCode::from(1))
        }
    }
}
