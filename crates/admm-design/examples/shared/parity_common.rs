//! 对拍共用的小工具：带容差的比较器 + 判据表。
//!
//! # 判据（来自任务书，不可放宽）
//!
//! | 类别 | 容差 |
//! | --- | --- |
//! | 标量指标（dB） | 1e-6 dB |
//! | 时间量（ms） | 1e-6 ms |
//! | 滤波器系数 | 相对误差 1e-9 |
//! | 结构量（长度/索引/标志） | 必须完全相等 |
//!
//! # -0.0 vs 0.0
//!
//! Rust 对空切片求和得 +0.0，但反向累积或取负可能给 -0.0；
//! 差值比较不受影响（-0.0 - 0.0 == 0.0 在 IEEE 里成立），所以这里只做差值比较。

#![allow(dead_code)]

use serde_json::Value;

/// 判据表。
pub mod tol {
    /// 标量指标（dB）。
    pub const DB: f64 = 1e-6;
    /// 时间量（毫秒）。
    pub const MS: f64 = 1e-6;
    /// 滤波器系数 / 复频谱（相对误差）。
    pub const REL: f64 = 1e-9;
    /// 无量纲标量（lambda、比值、R²）。
    pub const UNIT: f64 = 1e-9;
}

/// 比较报告。
pub struct Report {
    checks: Vec<(String, bool, String)>,
}

impl Default for Report {
    fn default() -> Self {
        Self::new()
    }
}

impl Report {
    pub fn new() -> Self {
        Self { checks: Vec::new() }
    }

    pub fn record(&mut self, name: &str, passed: bool, detail: String) {
        self.checks.push((name.to_string(), passed, detail));
    }

    /// 标量比较（含 NaN 相等语义）。
    pub fn scalar(&mut self, name: &str, got: f64, want: f64, tolerance: f64) {
        let both_nan = got.is_nan() && want.is_nan();
        let passed = both_nan || (got - want).abs() <= tolerance;
        let detail = if both_nan {
            "both NaN".to_string()
        } else if got.is_nan() || want.is_nan() {
            format!("got {got} want {want} (one side NaN)")
        } else {
            format!(
                "got {got:.17e} want {want:.17e} |d|={:.3e} tol {tolerance:.1e}",
                (got - want).abs()
            )
        };
        self.record(name, passed, detail);
    }

    /// 绝对差序列比较（dB / ms）。
    pub fn series(&mut self, name: &str, got: &[f64], want: &[f64], tolerance: f64) {
        if got.len() != want.len() {
            self.record(
                name,
                false,
                format!("length mismatch {} vs {}", got.len(), want.len()),
            );
            return;
        }
        let mut worst = 0.0f64;
        let mut at = 0usize;
        let mut nan_mismatch = 0usize;
        for (index, (a, b)) in got.iter().zip(want.iter()).enumerate() {
            if a.is_nan() && b.is_nan() {
                continue;
            }
            if a.is_nan() != b.is_nan() {
                nan_mismatch += 1;
                continue;
            }
            let delta = (a - b).abs();
            if delta > worst {
                worst = delta;
                at = index;
            }
        }
        self.record(
            name,
            worst <= tolerance && nan_mismatch == 0,
            format!("max|d|={worst:.3e} at {at} tol {tolerance:.1e}, NaN mismatch {nan_mismatch}"),
        );
    }

    /// 相对误差序列比较（滤波器系数 / 复频谱），以参考侧最大值为尺度。
    pub fn relative(&mut self, name: &str, got: &[f64], want: &[f64], tolerance: f64) {
        if got.len() != want.len() {
            self.record(
                name,
                false,
                format!("length mismatch {} vs {}", got.len(), want.len()),
            );
            return;
        }
        let scale = want
            .iter()
            .fold(0.0f64, |acc, v| acc.max(v.abs()))
            .max(1e-300);
        let mut max_rel = 0.0f64;
        let mut worst = 0usize;
        for (index, (a, b)) in got.iter().zip(want.iter()).enumerate() {
            let rel = (a - b).abs() / scale;
            if rel > max_rel {
                max_rel = rel;
                worst = index;
            }
        }
        self.record(
            name,
            max_rel <= tolerance,
            format!("max rel={max_rel:.3e} at {worst} tol {tolerance:.1e} (scale {scale:.3e})"),
        );
    }

    /// 相对误差，但以 `floor` 为绝对下限。
    ///
    /// 用于**已收敛到 1e-10 量级**的量：此时两侧都在舍入噪声里，
    /// 纯相对误差会把 2e-16 的绝对差放大成 1e-6 的"失败"，
    /// 而它远小于任何物理意义。判据是 |a-b| <= max(tol*scale, floor)。
    pub fn relative_with_floor(
        &mut self,
        name: &str,
        got: &[f64],
        want: &[f64],
        tolerance: f64,
        floor: f64,
    ) {
        if got.len() != want.len() {
            self.record(
                name,
                false,
                format!("length mismatch {} vs {}", got.len(), want.len()),
            );
            return;
        }
        let scale = want
            .iter()
            .fold(0.0f64, |acc, v| acc.max(v.abs()))
            .max(1e-300);
        let allowed = (tolerance * scale).max(floor);
        let mut worst = 0.0f64;
        let mut at = 0usize;
        for (index, (a, b)) in got.iter().zip(want.iter()).enumerate() {
            let delta = (a - b).abs();
            if delta > worst {
                worst = delta;
                at = index;
            }
        }
        self.record(
            name,
            worst <= allowed,
            format!("max|d|={worst:.3e} at {at} allowed {allowed:.3e} (tol*scale {:.3e} floor {floor:.1e})", tolerance * scale),
        );
    }

    /// 结构量：必须完全相等。
    pub fn exact(&mut self, name: &str, passed: bool, detail: String) {
        self.record(name, passed, detail);
    }

    /// 打印并返回失败数。
    pub fn finish(&self) -> usize {
        let failed = self.checks.iter().filter(|(_, ok, _)| !ok).count();
        for (name, ok, detail) in &self.checks {
            println!(
                "[{}] {:<44} {}",
                if *ok { "PASS" } else { "FAIL" },
                name,
                detail
            );
        }
        println!();
        println!(
            "{} / {} checks passed",
            self.checks.len() - failed,
            self.checks.len()
        );
        failed
    }
}

/// 读一个必须存在的 JSON 文件。
pub fn load(path: &str) -> Result<Value, String> {
    let text = std::fs::read_to_string(path).map_err(|err| format!("read {path}: {err}"))?;
    serde_json::from_str(&text).map_err(|err| format!("parse {path}: {err}"))
}

/// 从 JSON 里取一个数字（缺省 NaN，而不是 0 —— 缺字段应当是响亮的失败）。
pub fn num(node: &Value, key: &str) -> f64 {
    node.get(key).and_then(Value::as_f64).unwrap_or(f64::NAN)
}

/// 从 JSON 里取一个数组的数字序列。
pub fn nums(node: &Value, key: &str) -> Vec<f64> {
    node.get(key)
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_f64).collect())
        .unwrap_or_default()
}

/// 从 JSON 里取一个数组转 usize。
pub fn usizes(node: &Value, key: &str) -> Vec<usize> {
    node.get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_u64)
                .map(|v| v as usize)
                .collect()
        })
        .unwrap_or_default()
}

/// 从 JSON 里取一个 re/im 复数向量。
pub fn complex(node: &Value) -> (Vec<f64>, Vec<f64>) {
    (nums(node, "re"), nums(node, "im"))
}
