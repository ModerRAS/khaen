//! 离线 plan 检查器（B0/B 段用）：解码 → canonical 往返 → admission → 延迟分解。
//!
//! 用法：
//!   cargo run -p khaen-host --example plan-check -- <file.plan>
//!   cargo run -p khaen-host --example plan-check            # 无参数 = 自检（内置恒等 plan）
//!
//! 退出码：0 = 通过；1 = 往返不等 / admission 拒绝 / 读文件失败。
//!
//! 为什么要这个：daemon 编出的 plan 到了设备上只回一个"接受/拒绝"，
//! 具体是哪条约束不过（taps/系数/latency/段缺失）看不见。这里先在本地把
//! admission 的预算和拒绝项全部打出来，再上设备。

use khaen_core::plan::{ContentSection, MatrixSection, Plan, RoutingSection};

fn identity_plan(lanes: u16) -> Plan {
    let n = lanes as usize;
    let mut coeffs = vec![0.0f32; n * n];
    for i in 0..n {
        coeffs[i * n + i] = 1.0;
    }
    Plan {
        block_size: 128,
        sample_rate: 48_000,
        content: Some(ContentSection {
            in_channels: 2,
            out_lanes: lanes,
            folds: Vec::new(),
        }),
        crossover: None,
        matrix: Some(MatrixSection {
            rows: lanes,
            cols: lanes,
            decimation: 1,
            interpolation: 1,
            taps: 1,
            coeffs,
        }),
        protection: None,
        routing: Some(RoutingSection {
            dac_channels: lanes,
            routes: Vec::new(),
        }),
    }
}

fn main() {
    let arg = std::env::args().nth(1);
    let (bytes, label) = match arg {
        Some(path) => match std::fs::read(&path) {
            Ok(bytes) => (bytes, path),
            Err(err) => {
                eprintln!("FAIL read {path}: {err}");
                std::process::exit(1);
            }
        },
        None => {
            let plan = identity_plan(22);
            (plan.encode(), "<selftest identity plan>".to_string())
        }
    };

    println!("input: {label} ({} bytes)", bytes.len());
    let plan = match Plan::decode(&bytes) {
        Ok(plan) => plan,
        Err(err) => {
            eprintln!("FAIL decode: {err}");
            std::process::exit(1);
        }
    };
    println!("graph_id: {}", plan.graph_id_hex());
    println!(
        "layout: block_size={} sample_rate={} stages={}",
        plan.block_size,
        plan.sample_rate,
        plan.stage_count()
    );

    let re = plan.encode();
    if re != bytes {
        eprintln!(
            "FAIL canonical roundtrip: re-encoded {} bytes != input {} bytes",
            re.len(),
            bytes.len()
        );
        std::process::exit(1);
    }
    println!("canonical: ok ({} bytes)", re.len());

    let admission = khaen_host::admission::admit(&plan, &Default::default());
    let budget = &admission.budget;
    println!(
        "budget: lanes={} dac={} coeffs={} state={} latency={} mem={}B",
        budget.lanes,
        budget.dac_channels,
        budget.coefficients,
        budget.state_samples,
        budget.latency_samples,
        budget.memory_bytes
    );
    if !admission.accepted {
        eprintln!("FAIL admission: {}", admission.summary());
        for rejection in &admission.rejections {
            eprintln!("  - {}: {}", rejection.code, rejection.detail);
        }
        std::process::exit(1);
    }
    println!("admission: ok");
}
