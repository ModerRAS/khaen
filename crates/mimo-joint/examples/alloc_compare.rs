//! 对比「全局缩放」与「逐路 IRLS 分配」在实测 plant 上的可达电平与各喇叭余量。
//! 用法: cargo run --release -p khaen-mimo-joint --example alloc_compare -- <plant_dir> [budget_db] [support]

use khaen_mimo_joint::{solve_joint_with, Allocation, Budget, JointConfig, Weighting};

fn read_f64(path: &str) -> Vec<f64> {
    let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("读 {path}: {e}"));
    let n = bytes.len() / 8;
    (0..n)
        .map(|i| {
            let mut w = [0u8; 8];
            w.copy_from_slice(&bytes[i * 8..i * 8 + 8]);
            f64::from_le_bytes(w)
        })
        .collect()
}

fn main() {
    let mut args = std::env::args().skip(1);
    let dir = args
        .next()
        .unwrap_or_else(|| "C:/WorkSpace/Audio/tmp/_lead/out".to_string());
    let budget_db: f64 = args.next().and_then(|v| v.parse().ok()).unwrap_or(38.0);
    let support: f64 = args.next().and_then(|v| v.parse().ok()).unwrap_or(1.0);
    let gain: f64 = args.next().and_then(|v| v.parse().ok()).unwrap_or(0.5);
    let iters: usize = args.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let revert: bool = args.next().map(|v| v != "0").unwrap_or(true);

    let plants: Vec<Vec<f64>> = (0..5)
        .map(|i| read_f64(&format!("{dir}/plant_{i}.f64")))
        .collect();
    println!("plants: {} 条, 每条 {} tap", plants.len(), plants[0].len());

    let def_iters = JointConfig::default().iterations;
    let mk_cfg = || JointConfig {
        budget: Budget {
            max_peak_dbfs: 0.0,
            content_peak_dbfs: -budget_db,
            per_lane_dbfs: None,
        },
        level_db: None,
        iterations: if iters > 0 { iters } else { def_iters },
        ..JointConfig::default()
    };

    let cases: [(&str, Weighting, f64, Vec<usize>); 5] = [
        ("global", Weighting::Global, 1.0, vec![]),
        ("per-lane", Weighting::PerLane, 1.0, vec![]),
        ("per-lane-partial", Weighting::PerLane, 0.6, vec![]),
        ("per-lane-4lane", Weighting::PerLane, 1.0, vec![4]),
        ("global-4lane", Weighting::Global, 1.0, vec![4]),
    ];

    println!("\n预算 {budget_db:.1} dB, 外部 support={support}");
    println!(
        "{:<18} {:>9} {:>9} {:>9}  每路余量 dB（正=还富余）",
        "策略", "可行电平", "最大电平", "vs全局"
    );
    let mut base = f64::NAN;
    for (name, w, sup, dis) in cases {
        let cfg = mk_cfg();
        let alloc = Allocation {
            weighting: w,
            support: sup,
            disabled: dis.clone(),
            weight_gain: gain,
            revert_if_worse: revert,
            ..Allocation::default()
        };
        match solve_joint_with(&plants, &cfg, &alloc) {
            Ok(sol) => {
                if name == "global" {
                    base = sol.level_db;
                }
                let tail = if base.is_nan() {
                    "—".to_string()
                } else {
                    format!("{:+.2}", sol.level_db - base)
                };
                let margins: Vec<String> = sol
                    .lane_margin_db
                    .iter()
                    .enumerate()
                    .map(|(j, m)| {
                        if dis.contains(&j) {
                            "   关".to_string()
                        } else {
                            format!("{m:+6.1}")
                        }
                    })
                    .collect();
                println!(
                    "{:<18} {:>9.2} {:>9.2} {:>9}  [{}]  轮{:>2} 收敛{}",
                    name,
                    sol.level_db,
                    sol.max_level_db,
                    tail,
                    margins.join(" "),
                    sol.weight_iterations,
                    if sol.weight_converged { "是" } else { "否" }
                );
            }
            Err(e) => println!("{:<18} 失败: {e:?}", name),
        }
    }
}
