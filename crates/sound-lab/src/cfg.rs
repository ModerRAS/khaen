//! cfg.rs —— lab 的参数定义与默认值。
//!
//! 所有默认值都对齐已验证的那套口径（crates/sound-lab 的验收基线）：
//!   linear_target / 前视 4800 采样（100 ms）/ tail 20480 / filter_len 25280
//!   / 设计带 45-230 Hz / 评价带 50-200 Hz / nf 65536 / seg 32768 / PRE 20 ms。

use std::path::PathBuf;

use anyhow::{bail, Result};

/// lane -> 物理通道号（lane 4 = 物理 ch7 低音炮）。
pub const LANE_PHYS: [usize; 5] = [0, 1, 2, 3, 7];

/// lab 产物里的 WAV 声道数（MOTU 22 通道）。
pub const N_CHANNELS: usize = 22;

/// 默认产物根目录。
pub const DEFAULT_DATA_DIR: &str = "/var/lib/khaen-sound/lab";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Algo {
    /// 延迟脉冲目标的全带复逆滤波（逐列独立）
    Linear,
    /// 只修幅度（保留原相位）
    MagOnly,
    /// 只抵消尾巴
    CancelOnly,
    /// 最小相位目标（零前视、保持音色）
    MinPhase,
    /// 联合求解 + 每路峰值预算（5 源 × 5 喇叭矩阵，五路同播不超数字头寸）
    Joint,
}

impl Algo {
    pub fn parse(s: &str) -> Result<Algo> {
        match s.trim().to_ascii_lowercase().as_str() {
            "linear" | "linear_target" => Ok(Algo::Linear),
            "magonly" | "mag_only" => Ok(Algo::MagOnly),
            "cancelonly" | "cancel_only" => Ok(Algo::CancelOnly),
            "minphase" | "min_phase" => Ok(Algo::MinPhase),
            "joint" | "joint_budget" | "jointbudget" => Ok(Algo::Joint),
            other => bail!(
                "未知算法 \"{}\"；可选: linear | magonly | minphase | cancelonly | joint",
                other
            ),
        }
    }
    /// 进 version.json 的规范名（与 lowlab 的 design::Algorithm::as_str 一致）。
    pub fn as_str(&self) -> &'static str {
        match self {
            Algo::Linear => "linear_target",
            Algo::MagOnly => "magonly",
            Algo::CancelOnly => "cancel_only",
            Algo::MinPhase => "minphase",
            Algo::Joint => "joint_budget",
        }
    }
    /// 版本 id 里用的短名。
    pub fn short(&self) -> &'static str {
        match self {
            Algo::Linear => "linear",
            Algo::MagOnly => "mag",
            Algo::CancelOnly => "cancel",
            Algo::MinPhase => "minphase",
            Algo::Joint => "joint",
        }
    }
    pub fn describe(&self) -> &'static str {
        match self {
            Algo::Linear => "延迟脉冲目标的全带复逆滤波（拉平 + 加速衰减）",
            Algo::MagOnly => "只修幅度（保留原相位，只拉平频响）",
            Algo::CancelOnly => "只抵消尾巴（目标=早期窗口内的主响应）",
            Algo::MinPhase => "最小相位目标（零前视、保持音色）",
            Algo::Joint => "联合求解 + 每路峰值预算（5×5 矩阵，五路同播不超数字头寸）",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Impulse,
    MinPhase,
}

impl Target {
    pub fn parse(s: &str) -> Result<Target> {
        match s.trim().to_ascii_lowercase().as_str() {
            "impulse" | "linear" => Ok(Target::Impulse),
            "minphase" | "min_phase" => Ok(Target::MinPhase),
            other => bail!("未知 target \"{}\"；可选: impulse | minphase", other),
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Target::Impulse => "impulse",
            Target::MinPhase => "minphase",
        }
    }
}

#[derive(Clone, Debug)]
pub struct LabParams {
    pub fs: f64,
    pub nf: usize,
    pub seg: usize,
    pub pre_ms: f64,
    pub band_lo: f64,
    pub band_hi: f64,
    pub ramp_lo: f64,
    pub ramp_hi: f64,
    pub eval_lo: f64,
    pub eval_hi: f64,
    pub lambda: f64,
    pub lookahead_ms: f64,
    pub tail: usize,
    pub algo: Algo,
    pub target: Target,
    pub early_ms: f64,
}

impl Default for LabParams {
    fn default() -> Self {
        LabParams {
            fs: 48000.0,
            nf: 1 << 16,
            seg: 1 << 15,
            pre_ms: 20.0,
            band_lo: 45.0,
            band_hi: 230.0,
            ramp_lo: 5.0,
            ramp_hi: 30.0,
            eval_lo: 50.0,
            eval_hi: 200.0,
            lambda: 1e-6,
            lookahead_ms: 100.0,
            tail: 20480,
            algo: Algo::Linear,
            target: Target::Impulse,
            early_ms: 50.0,
        }
    }
}

impl LabParams {
    /// 前视采样数（100 ms @48k = 4800）。
    pub fn lookahead_samples(&self) -> usize {
        (self.lookahead_ms * 1e-3 * self.fs).round() as usize
    }
    /// 实际滤波器长度 = 前视 + 尾巴（参考实现 run_cs2：let len = d0 + tail）。
    pub fn filter_len(&self) -> usize {
        self.lookahead_samples() + self.tail
    }
    pub fn pre(&self) -> usize {
        (self.pre_ms * 1e-3 * self.fs).round() as usize
    }
    pub fn eval_band(&self) -> (f64, f64) {
        (self.eval_lo, self.eval_hi)
    }
    pub fn validate(&self) -> Result<()> {
        if !self.nf.is_power_of_two() {
            bail!("nf={} 必须是 2 的幂", self.nf);
        }
        if !self.seg.is_power_of_two() {
            bail!("seg={} 必须是 2 的幂", self.seg);
        }
        if self.band_hi <= self.band_lo {
            bail!("设计带上限 {} 必须大于下限 {}", self.band_hi, self.band_lo);
        }
        if self.eval_hi <= self.eval_lo {
            bail!("评价带上限 {} 必须大于下限 {}", self.eval_hi, self.eval_lo);
        }
        if self.tail == 0 {
            bail!("tail 必须大于 0");
        }
        Ok(())
    }
    /// 自动版本 id：<n>-<短算法>-look<ms>（被否决的用 x 前缀）。
    pub fn auto_id(&self, seq: u32, status: &str) -> String {
        format!(
            "{}{}-{}-look{:.0}",
            if status == "rejected" { "x" } else { "v" },
            seq,
            self.algo.short(),
            self.lookahead_ms
        )
    }
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "fs": self.fs,
            "nf": self.nf,
            "seg": self.seg,
            "pre_ms": self.pre_ms,
            "lookahead_ms": self.lookahead_ms,
            "lookahead_samples": self.lookahead_samples(),
            "tail": self.tail,
            "filter_len": self.filter_len(),
            "band_lo": self.band_lo,
            "band_hi": self.band_hi,
            "ramp_lo": self.ramp_lo,
            "ramp_hi": self.ramp_hi,
            "eval_lo": self.eval_lo,
            "eval_hi": self.eval_hi,
            "lambda": self.lambda,
            "target": self.target.as_str(),
            "early_ms": self.early_ms,
            "lanes": LANE_PHYS,
        })
    }
}

pub fn default_data_dir() -> PathBuf {
    match std::env::var("KHAEN_SOUND_LAB") {
        Ok(s) if !s.is_empty() => PathBuf::from(s),
        _ => PathBuf::from(DEFAULT_DATA_DIR),
    }
}
