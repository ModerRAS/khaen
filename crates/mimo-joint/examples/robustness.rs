#![allow(clippy::needless_range_loop)]
//! 稳健性：给实测 plant 加扰动，看「逐路分配相对全局缩放」的优势有多稳。
//! 用法: cargo run --release -p khaen-mimo-joint --example robustness -- <plant_dir> [trials] [budget_db]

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

struct Rng(u64);
impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0
    }
    fn sym(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let dir = args
        .next()
        .unwrap_or_else(|| "C:/WorkSpace/Audio/tmp/_lead/out".to_string());
    let trials: usize = args.next().and_then(|v| v.parse().ok()).unwrap_or(12);
    let budget_db: f64 = args.next().and_then(|v| v.parse().ok()).unwrap_or(38.0);

    let base: Vec<Vec<f64>> = (0..5)
        .map(|i| read_f64(&format!("{dir}/plant_{i}.f64")))
        .collect();
    let cfg = || JointConfig {
        budget: Budget {
            max_peak_dbfs: 0.0,
            content_peak_dbfs: -budget_db,
            per_lane_dbfs: None,
        },
        level_db: None,
        ..JointConfig::default()
    };

    println!("=== 稳健性：逐路分配 vs 全局缩放（预算 {budget_db:.0} dB，{trials} 次扰动）===");
    println!("扰动：每路增益 +-3 dB、时移 +-2 采样（模拟 plant 测量不确定度）");
    println!();
    println!(
        "{:>5} {:>10} {:>10} {:>9}",
        "trial", "全局", "逐路", "优势dB"
    );
    let mut diffs: Vec<f64> = Vec::new();
    for t in 0..trials {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15u64 ^ (t as u64).wrapping_mul(0x0100_0000_01B3));
        let mut plants: Vec<Vec<f64>> = Vec::with_capacity(base.len());
        for h in &base {
            let g = 10f64.powf(rng.sym() * 3.0 / 20.0);
            let sh = (rng.sym() * 2.0).round() as i64;
            let mut v = vec![0.0f64; h.len()];
            for (i, x) in h.iter().enumerate() {
                let j = i as i64 + sh;
                if j >= 0 && (j as usize) < v.len() {
                    v[j as usize] = x * g;
                }
            }
            plants.push(v);
        }
        let g = solve_joint_with(
            &plants,
            &cfg(),
            &Allocation {
                weighting: Weighting::Global,
                ..Allocation::default()
            },
        );
        let l = solve_joint_with(
            &plants,
            &cfg(),
            &Allocation {
                weighting: Weighting::PerLane,
                ..Allocation::default()
            },
        );
        match (g, l) {
            (Ok(g), Ok(l)) => {
                let d = l.level_db - g.level_db;
                diffs.push(d);
                println!(
                    "{:>5} {:>10.2} {:>10.2} {:>+9.2}",
                    t, g.level_db, l.level_db, d
                );
            }
            _ => println!("{:>5} 求解失败", t),
        }
    }
    if !diffs.is_empty() {
        let mut s = diffs.clone();
        s.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let n = s.len();
        println!();
        println!(
            "优势分布：min {:+.2} / p25 {:+.2} / 中位 {:+.2} / p75 {:+.2} / max {:+.2} dB",
            s[0],
            s[n / 4],
            s[n / 2],
            s[n * 3 / 4],
            s[n - 1]
        );
        println!(
            "逐路 >= 全局 的次数：{}/{}",
            diffs.iter().filter(|d| **d >= -1e-9).count(),
            n
        );
    }
}
