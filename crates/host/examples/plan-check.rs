//! 离线 plan 检查器（B0/B 段用）：解码 → canonical 往返 → admission → 延迟分解。
//!
//! 用法：
//!   cargo run -p khaen-host --example plan-check -- <file.plan>
//!   cat x.plan | cargo run -q -p khaen-host --example plan-check        # stdin
//!   ... -- --json                                                       # 机器可读
//!   cargo run -q -p khaen-host --example plan-check -- --selftest identity
//!   cargo run -q -p khaen-host --example plan-check -- --selftest missing-matrix
//!
//! 退出码（CI 分流用）：
//!   0 = 通过
//!   1 = 用法/IO 错误
//!   2 = decode 失败或 canonical 往返不相等
//!   3 = admission 拒绝
//!
//! 为什么需要：设备只回"接受/拒绝"，看不出哪条约束不过；这里在本地把
//! admission 预算与每条 rejection 的 code/detail 全部打出来。

use std::io::Read;

use khaen_core::plan::{ContentSection, MatrixSection, Plan, RoutingSection};
use serde_json::json;

const EXIT_USAGE: i32 = 1;
const EXIT_PARSE: i32 = 2;
const EXIT_ADMISSION: i32 = 3;

fn identity_plan(lanes: u16, with_matrix: bool) -> Plan {
    let n = lanes as usize;
    let mut coeffs = vec![0.0f32; n * n];
    for i in 0..n {
        coeffs[i * n + i] = 1.0;
    }
    Plan {
        post_fir: None,
        block_size: 128,
        sample_rate: 48_000,
        content: Some(ContentSection {
            in_channels: 2,
            out_lanes: lanes,
            folds: Vec::new(),
        }),
        crossover: None,
        matrix: if with_matrix {
            Some(MatrixSection {
                bands: Vec::new(),
                rows: lanes,
                cols: lanes,
                decimation: 1,
                interpolation: 1,
                taps: 1,
                coeffs,
            })
        } else {
            None
        },
        protection: None,
        routing: Some(RoutingSection {
            dac_channels: lanes,
            routes: Vec::new(),
        }),
    }
}

struct Args {
    source: Option<String>,
    json: bool,
    selftest: Option<String>,
}

fn parse_args() -> Args {
    let mut args = Args {
        source: None,
        json: false,
        selftest: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--json" => args.json = true,
            "--selftest" => args.selftest = it.next(),
            "-h" | "--help" => {
                println!("plan-check [--json] [--selftest identity|missing-matrix|corrupt] [<file.plan>|-]");
                std::process::exit(0);
            }
            other => args.source = Some(other.to_string()),
        }
    }
    args
}

fn main() {
    let args = parse_args();

    let (bytes, label) = match (&args.selftest, &args.source) {
        (Some(case), _) => match case.as_str() {
            "identity" => (
                identity_plan(22, true).encode(),
                "<selftest identity>".to_string(),
            ),
            "missing-matrix" => (
                identity_plan(22, false).encode(),
                "<selftest missing-matrix>".to_string(),
            ),
            "corrupt" => {
                let mut bytes = identity_plan(22, true).encode();
                let last = bytes.len() - 1;
                bytes[last] ^= 0xFF;
                (bytes, "<selftest corrupt>".to_string())
            }
            other => {
                eprintln!("unknown selftest case {other}");
                std::process::exit(EXIT_USAGE);
            }
        },
        (None, Some(path)) => {
            let bytes = if path == "-" {
                let mut buf = Vec::new();
                if let Err(err) = std::io::stdin().read_to_end(&mut buf) {
                    eprintln!("FAIL read stdin: {err}");
                    std::process::exit(EXIT_USAGE);
                }
                buf
            } else {
                match std::fs::read(path) {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        eprintln!("FAIL read {path}: {err}");
                        std::process::exit(EXIT_USAGE);
                    }
                }
            };
            (bytes, path.clone())
        }
        (None, None) => {
            let mut buf = Vec::new();
            std::io::stdin().read_to_end(&mut buf).ok();
            if buf.is_empty() {
                (
                    identity_plan(22, true).encode(),
                    "<selftest identity>".to_string(),
                )
            } else {
                (buf, "<stdin>".to_string())
            }
        }
    };

    let plan = match Plan::decode(&bytes) {
        Ok(plan) => plan,
        Err(err) => {
            if args.json {
                println!(
                    "{}",
                    json!({"ok": false, "stage": "decode", "error": err.to_string()})
                );
            } else {
                eprintln!("FAIL decode: {err}");
            }
            std::process::exit(EXIT_PARSE);
        }
    };

    let graph_id = plan.graph_id_hex();
    let canonical_ok = plan.encode() == bytes;
    let admission = khaen_host::admission::admit(&plan, &Default::default());
    let budget = &admission.budget;

    let crossover_lanes: Vec<_> = plan
        .crossover
        .as_ref()
        .map(|section| {
            section
                .filters
                .iter()
                .map(|filter| json!({"lane": filter.lane, "taps": filter.coeffs.len()}))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let protection_delays: Vec<_> = plan
        .protection
        .as_ref()
        .map(|section| {
            section
                .entries
                .iter()
                .map(|entry| json!({"lane": entry.lane, "delay": entry.delay, "polarity": entry.polarity, "peq": entry.peq.len()}))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    if args.json {
        let doc = json!({
            "ok": canonical_ok && admission.accepted,
            "input": label,
            "bytes": bytes.len(),
            "graph_id": graph_id,
            "block_size": plan.block_size,
            "sample_rate": plan.sample_rate,
            "stages": plan.stage_count(),
            "canonical_ok": canonical_ok,
            "crossover_lanes": crossover_lanes,
            "protection_delays": protection_delays,
            "admission": {
                "accepted": admission.accepted,
                "lanes": budget.lanes,
                "dac_channels": budget.dac_channels,
                "coefficients": budget.coefficients,
                "state_samples": budget.state_samples,
                "latency_samples": budget.latency_samples,
                "memory_bytes": budget.memory_bytes,
                "rejections": admission
                    .rejections
                    .iter()
                    .map(|r| json!({"code": r.code, "detail": r.detail}))
                    .collect::<Vec<_>>(),
            }
        });
        println!("{doc}");
    } else {
        println!("input: {label} ({} bytes)", bytes.len());
        println!("graph_id: {graph_id}");
        println!(
            "layout: block_size={} sample_rate={} stages={}",
            plan.block_size,
            plan.sample_rate,
            plan.stage_count()
        );
        println!(
            "canonical: {}",
            if canonical_ok { "ok" } else { "MISMATCH" }
        );
        println!(
            "budget: lanes={} dac={} coeffs={} state={} latency={} mem={}B",
            budget.lanes,
            budget.dac_channels,
            budget.coefficients,
            budget.state_samples,
            budget.latency_samples,
            budget.memory_bytes
        );
        println!(
            "admission: {}",
            if admission.accepted { "ok" } else { "REJECTED" }
        );
    }

    if !canonical_ok {
        std::process::exit(EXIT_PARSE);
    }
    if !admission.accepted {
        if !args.json {
            for rejection in &admission.rejections {
                eprintln!("  - {}: {}", rejection.code, rejection.detail);
            }
        }
        std::process::exit(EXIT_ADMISSION);
    }
}
