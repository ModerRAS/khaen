//! 用仓库自己的准入校验（`khaen_host::admission`）检查一个方案文件。
//!
//! 用途：`.plan` 编出来只是「字节合法」，还要过语义与预算准入才算能加载。
//!
//! 用法：`cargo run -p khaen-host --example plan_admit -- <a.plan> [b.plan ...]`
//! 退出码：0 = 全部通过，1 = 有被拒的，2 = 用法错误。

use std::path::Path;

use khaen_core::plan::Plan;
use khaen_host::admission::{admit, AdmissionLimits};

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("用法: plan_admit <a.plan> [b.plan ...]");
        return std::process::ExitCode::from(2);
    }
    let limits = AdmissionLimits::default();
    let mut any_rejected = false;
    for path in &args {
        let bytes = match std::fs::read(Path::new(path)) {
            Ok(b) => b,
            Err(e) => {
                println!("{path}: 读不到（{e}）");
                any_rejected = true;
                continue;
            }
        };
        let plan = match Plan::decode(&bytes) {
            Ok(p) => p,
            Err(e) => {
                println!("{path}: 解码失败（{e}）");
                any_rejected = true;
                continue;
            }
        };
        let adm = admit(&plan, &limits);
        println!();
        println!("{path}");
        println!(
            "  {} 字节 / 段数 {} / 矩阵 {}×{} / 每格 {} tap",
            bytes.len(),
            plan.stage_count(),
            plan.matrix.as_ref().map_or(0, |m| m.rows),
            plan.matrix.as_ref().map_or(0, |m| m.cols),
            plan.matrix.as_ref().map_or(0, |m| m.taps)
        );
        if let Some(post_fir) = &plan.post_fir {
            println!(
                "  post_fir {} lane / 声明延迟 {} 样本 / taps {:?} / 各 lane 峰 {:?}",
                post_fir.lanes,
                post_fir.latency_samples,
                post_fir
                    .entries
                    .iter()
                    .map(|entry| entry.coeffs.len())
                    .collect::<Vec<_>>(),
                post_fir
                    .entries
                    .iter()
                    .map(|entry| entry.peak_index())
                    .collect::<Vec<_>>()
            );
        }
        {
            let b = &adm.budget;
            println!(
                "  预算：系数 {} / 文件 {} B / 格 {} / 每格 {} tap / 延迟 {} 样本 / 常驻 {:.2} MiB",
                b.coefficients,
                b.plan_bytes,
                b.matrix_cells,
                b.matrix_taps_per_cell,
                b.latency_samples,
                b.memory_bytes as f64 / (1024.0 * 1024.0)
            );
        }
        if adm.accepted {
            println!("  准入：通过");
        } else {
            any_rejected = true;
            println!("  准入：拒绝");
            for r in &adm.rejections {
                println!("    - [{}] {}", r.code, r.detail);
            }
        }
    }
    println!();
    if any_rejected {
        std::process::ExitCode::from(1)
    } else {
        std::process::ExitCode::SUCCESS
    }
}
