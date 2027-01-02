//! 双采样率校准系统的数据模型：配置、声学测量（plant）、目标曲线、权重、滤波器解与
//! 统一总响应评估。
//!
//! 频率网格：`nfft` 点（48 kHz 网格，默认 16384 → Δf ≈ 2.93 Hz，bins 0..=8192）。
//! LF 滤波器以 3 kHz 采样，固定补零到 `nfft/16` 点做 FFT：3 kHz 网格 Δf = 3000/1024 = 2.93 Hz
//! 与 48 kHz 网格完全对齐，故 LF 响应直接落在 48 kHz bin 0..=512（0–1500 Hz），更高 bin 记 0。

use std::f64::consts::PI;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

use crate::crossover::{biquad_response, peaking_biquad, Biquad, Crossover};
use crate::linalg::{fir_response, Cx, Fft};

/// 双采样率系统配置。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DualRateConfig {
    /// 输入/输出采样率（Hz）。
    pub fs: f64,
    /// 低频支路降采样倍数（48 kHz → fs / lf_factor）。
    pub lf_factor: usize,
    /// LR4 分频点（Hz）。
    pub fc_hz: f64,
    /// 设计频率网格 FFT 长度（48 kHz 网格，2 的幂）。
    pub nfft: usize,
    /// LF MIMO FIR 长度（3 kHz 采样点）。
    pub lf_taps: usize,
    /// HF 校准 FIR 长度（48 kHz 采样点）；PEQ 模式不使用。
    pub hf_taps: usize,
    /// 名义目标延迟（48 kHz 采样点）；同时作为 LF/HF 对准的时间基准。
    pub target_delay: usize,
    /// 重采样器每相抽头数（与引擎 `RationalResampler` 一致，默认 16）。
    pub resampler_taps_per_phase: usize,
    /// 重采样器归一化截止（相对低速率 Nyquist，引擎默认 0.9）。
    pub resampler_cutoff_norm: f64,
}

impl Default for DualRateConfig {
    fn default() -> Self {
        Self {
            fs: 48_000.0,
            lf_factor: 16,
            fc_hz: 200.0,
            nfft: 16_384,
            lf_taps: 512,
            hf_taps: 1536,
            target_delay: 1024,
            resampler_taps_per_phase: 16,
            resampler_cutoff_norm: 0.9,
        }
    }
}

impl DualRateConfig {
    /// 低频支路采样率（Hz）。
    pub fn fs_lf(&self) -> f64 {
        self.fs / self.lf_factor as f64
    }
    /// 设计网格 bin 数（0..=nfft/2）。
    pub fn bins(&self) -> usize {
        self.nfft / 2 + 1
    }
    /// LF 滤波器 FFT 长度（3 kHz 网格，= nfft / lf_factor）。
    pub fn lf_fft_len(&self) -> usize {
        self.nfft / self.lf_factor
    }
    /// LF 滤波器的有效 bin 上界（0..=nfft/(2·lf_factor)），即 3 kHz 域 Nyquist。
    pub fn lf_valid_bins(&self) -> usize {
        self.lf_fft_len() / 2 + 1
    }
    /// 48 kHz 设计网格频率（Hz）。
    pub fn freqs(&self) -> Vec<f64> {
        (0..self.bins())
            .map(|k| k as f64 * self.fs / self.nfft as f64)
            .collect()
    }

    pub fn validate(&self) -> Result<()> {
        if !self.fs.is_finite() || self.fs <= 0.0 || self.lf_factor == 0 {
            bail!("非法 fs/lf_factor（fs 必须有限且 > 0）");
        }
        if !self.nfft.is_power_of_two() || self.nfft < 256 || self.nfft % self.lf_factor != 0 {
            bail!(
                "nfft 必须是 2 的幂、能被 lf_factor 整除且 >= 256（当前 {}）",
                self.nfft
            );
        }
        if self.lf_factor > self.nfft {
            bail!("lf_factor 过大");
        }
        let fs_lf = self.fs_lf();
        if fs_lf <= 0.0 {
            bail!("非法低频采样率");
        }
        if !self.fc_hz.is_finite() || self.fc_hz <= 0.0 || self.fc_hz >= fs_lf / 2.0 {
            bail!(
                "分频点 fc={} Hz 必须为有限值且落在 (0, fs_lf/2={}) 内",
                self.fc_hz,
                fs_lf / 2.0
            );
        }
        if self.resampler_taps_per_phase == 0 {
            bail!("resampler_taps_per_phase 必须 > 0");
        }
        if !self.resampler_cutoff_norm.is_finite()
            || self.resampler_cutoff_norm <= 0.0
            || self.resampler_cutoff_norm > 1.0
        {
            bail!(
                "resampler_cutoff_norm 必须为有限值且落在 (0, 1]，得到 {}",
                self.resampler_cutoff_norm
            );
        }
        if self.lf_taps == 0 || self.lf_taps > self.lf_fft_len() {
            bail!(
                "lf_taps={} 必须落在 1..={}（3 kHz 域 FFT 长度）",
                self.lf_taps,
                self.lf_fft_len()
            );
        }
        if self.hf_taps == 0 || self.hf_taps > self.nfft {
            bail!("hf_taps={} 必须落在 1..={}", self.hf_taps, self.nfft);
        }
        if self.target_delay >= self.nfft {
            bail!("target_delay 必须 < nfft");
        }
        Ok(())
    }
}

/// 单一测量位置（麦克风）的声学 plant：`h[s][k]` = 扬声器 s 到该位置的复频响。
#[derive(Clone, Debug)]
pub struct PositionPlant {
    /// 位置名（如“皇帝位/左/右”）。
    pub name: String,
    /// 位置权重（目标/空间项中的相对权重，内部归一化）。
    pub weight: f64,
    /// `h[s][bin]`，s ∈ 0..S。
    pub h: Vec<Vec<Cx>>,
}

/// 多位置声学测量集合。假定输入通道 i 与扬声器 i 一一对应（I == S）。
#[derive(Clone, Debug)]
pub struct PlantSet {
    pub positions: Vec<PositionPlant>,
    pub n_speakers: usize,
    pub n_inputs: usize,
    /// 带 HF 支路的扬声器数（4.1.2 真实系统：7 扬声器中的前 6 只卫星；
    /// 索引 >= n_hf_speakers 的扬声器（低音炮）只有 LF 支路、没有 HF 校准与 HF 目标）。
    pub n_hf_speakers: usize,
    pub freqs: Vec<f64>,
    pub fs: f64,
}

impl PlantSet {
    pub fn bins(&self) -> usize {
        self.freqs.len()
    }
    pub fn n_positions(&self) -> usize {
        self.positions.len()
    }
    /// 归一化位置权重（和为 1；全 0 时等权）。
    pub fn position_weights(&self) -> Vec<f64> {
        let mut w: Vec<f64> = self.positions.iter().map(|p| p.weight.max(0.0)).collect();
        let s: f64 = w.iter().sum();
        if s <= 0.0 {
            vec![1.0 / w.len().max(1) as f64; w.len()]
        } else {
            w.iter_mut().for_each(|v| *v /= s);
            w
        }
    }
    pub fn validate(&self, cfg: &DualRateConfig) -> Result<()> {
        cfg.validate()?;
        if self.positions.is_empty() {
            bail!("至少需要一个测量位置");
        }
        if self.n_speakers == 0 {
            bail!("扬声器数量必须 > 0");
        }
        if self.n_inputs != self.n_speakers {
            bail!(
                "当前模型要求输入通道数 == 扬声器数（输入 i 与扬声器 i 对应；LF MIMO 为 S×I），得到 I={} S={}",
                self.n_inputs,
                self.n_speakers
            );
        }
        if self.n_hf_speakers > self.n_speakers {
            bail!(
                "n_hf_speakers={} 不能超过扬声器数 S={}",
                self.n_hf_speakers,
                self.n_speakers
            );
        }
        let bins = cfg.bins();
        if self.freqs.len() != bins {
            bail!("freqs 长度 {} != cfg.bins() {}", self.freqs.len(), bins);
        }
        for (k, f) in self.freqs.iter().enumerate() {
            let want = k as f64 * cfg.fs / cfg.nfft as f64;
            if (f - want).abs() > 1e-9 {
                bail!("freqs[{k}]={f} 与配置网格 {want} 不符");
            }
        }
        if (self.fs - cfg.fs).abs() > 1e-9 {
            bail!("plant fs={} != cfg.fs={}", self.fs, cfg.fs);
        }
        for (index, p) in self.positions.iter().enumerate() {
            if !p.weight.is_finite() || p.weight < 0.0 {
                bail!(
                    "位置 {index}（{}）权重必须有限且非负，得到 {}",
                    p.name,
                    p.weight
                );
            }
            if p.h.len() != self.n_speakers {
                bail!(
                    "位置 {} 的 h 行数 {} != S={}",
                    p.name,
                    p.h.len(),
                    self.n_speakers
                );
            }
            for (s, row) in p.h.iter().enumerate() {
                if row.len() != bins {
                    bail!(
                        "位置 {} 扬声器 {} 的 h 长度 {} != bins {}",
                        p.name,
                        s,
                        row.len(),
                        bins
                    );
                }
                if let Some((bin, value)) = row
                    .iter()
                    .enumerate()
                    .find(|(_, value)| !value.re.is_finite() || !value.im.is_finite())
                {
                    bail!(
                        "位置 {index}（{}）扬声器 {s} 频点 {bin} 的 plant 复响应含非有限值（re={}, im={}）",
                        p.name,
                        value.re,
                        value.im
                    );
                }
            }
        }
        Ok(())
    }
}

/// 目标曲线：每 bin 的幅度（dB）与整体延迟（48 kHz 采样点）。
/// 目标复响应 `T(f) = 10^(gain_db/20) · e^{-j2π f·delay/fs}`。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TargetCurve {
    pub gain_db: Vec<f64>,
    pub delay_samples: usize,
}

impl TargetCurve {
    /// 平坦目标（所有 bin 同一 dB）。
    pub fn flat(freqs: &[f64], gain_db: f64, delay_samples: usize) -> Self {
        Self {
            gain_db: vec![gain_db; freqs.len()],
            delay_samples,
        }
    }
    /// 由 (Hz, dB) 控制点在 log-f 上线性插值（端点外平延）。
    pub fn from_points(freqs: &[f64], points: &[(f64, f64)], delay_samples: usize) -> Result<Self> {
        if points.len() < 2 {
            bail!("目标曲线至少需要 2 个控制点");
        }
        if points
            .iter()
            .any(|(freq, gain)| !freq.is_finite() || !gain.is_finite())
        {
            bail!("目标曲线控制点的频率与增益必须全为有限值");
        }
        let mut pts = points.to_vec();
        pts.sort_by(|a, b| a.0.total_cmp(&b.0));
        if pts.iter().any(|p| p.0 <= 0.0) {
            bail!("控制点频率必须 > 0");
        }
        if pts.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            bail!("目标曲线控制点频率不得重复（会令对数插值除零）");
        }
        let mut gain_db = Vec::with_capacity(freqs.len());
        for f in freqs {
            let f = f.max(1e-6);
            let db = if f <= pts[0].0 {
                pts[0].1
            } else if f >= pts[pts.len() - 1].0 {
                pts[pts.len() - 1].1
            } else {
                let mut seg = 0;
                for i in 0..pts.len() - 1 {
                    if f >= pts[i].0 && f <= pts[i + 1].0 {
                        seg = i;
                        break;
                    }
                }
                let (f0, d0) = pts[seg];
                let (f1, d1) = pts[seg + 1];
                let t = (f.ln() - f0.ln()) / (f1.ln() - f0.ln());
                d0 + t * (d1 - d0)
            };
            gain_db.push(db);
        }
        Ok(Self {
            gain_db,
            delay_samples,
        })
    }
    /// 目标复响应（长度 = cfg.bins()）。
    pub fn complex(&self, cfg: &DualRateConfig) -> Vec<Cx> {
        let bins = cfg.bins();
        let delay = self.delay_samples as f64;
        (0..bins)
            .map(|k| {
                let f = k as f64 * cfg.fs / cfg.nfft as f64;
                let mag = 10f64.powf(self.gain_db.get(k).copied().unwrap_or(0.0) / 20.0);
                let phase = -2.0 * PI * f * delay / cfg.fs;
                Cx::from_polar(mag, phase)
            })
            .collect()
    }
}

/// 余弦平滑阶跃：f<=a → 0，f>=b → 1。
pub fn smoothstep(f: f64, a: f64, b: f64) -> f64 {
    if f <= a {
        0.0
    } else if f >= b {
        1.0
    } else {
        let t = (f - a) / (b - a);
        0.5 - 0.5 * (PI * t).cos()
    }
}

/// 统一目标函数 J = J_target + μ·J_spatial + λ·J_regularization 的权重配置。
///
/// 约定：所有频带权重都是“软”的（余弦过渡），交越区 150–250 Hz 在联合目标里被单独加权；
/// 不使用硬切 200 Hz。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Weights {
    /// LF MIMO 阶段目标误差的逐 bin 权重（25–150 为 1，150→260 余弦降为 0，<10 Hz 为 0）。
    pub lf_freq: Vec<f64>,
    /// LF 空间项 J_spatial 的逐 bin 权重。
    pub lf_spatial_freq: Vec<f64>,
    /// HF 校准阶段目标误差的逐 bin 权重（<80 Hz 为 0，80→300 升到 1，18k→20k 降为 0；软过渡，不硬切）。
    pub hf_freq: Vec<f64>,
    /// HF 空间项逐 bin 权重（默认仅作可选；`hf_spatial_weight=0` 时不用）。
    pub hf_spatial_freq: Vec<f64>,
    /// 联合阶段的逐 bin 权重：25–150 为 1，150–250 交越区升到 2.0（单独加权），>250 为 1，>18 kHz 衰减。
    pub joint_freq: Vec<f64>,
    /// 联合阶段空间项逐 bin 权重（主要保护 LF 空间结果）。
    pub joint_spatial_freq: Vec<f64>,
    /// LF 阶段 μ（空间差异项相对目标误差的权重）。
    pub lf_spatial_weight: f64,
    /// HF 阶段 μ（默认为 0：HF 以多位置加权平均为目标）。
    pub hf_spatial_weight: f64,
    /// 联合阶段 μ。
    pub joint_spatial_weight: f64,
    /// LF 正则化系数（相对 Tikhonov，按有效算子增益归一化）。
    pub lf_reg: f64,
    /// HF 正则化系数。
    pub hf_reg: f64,
    /// LF 滤波器最大增益（dB，在 `lf_cap_band` 内检查 |W_LF|）。
    pub lf_max_gain_db: f64,
    /// HF 滤波器最大增益（dB，在 `hf_cap_band` 内检查 |W_HF|）。
    pub hf_max_gain_db: f64,
    /// LF 增益上限检查频带（Hz）。
    pub lf_cap_band: (f64, f64),
    /// HF 增益上限检查频带（Hz）。
    pub hf_cap_band: (f64, f64),
}

impl Weights {
    /// 默认权重：LF 目标 25–150 Hz，交越 150–250，HF 300 Hz 起软过渡；联合阶段交越 ×2。
    pub fn default_for(cfg: &DualRateConfig) -> Self {
        let freqs = cfg.freqs();
        let bins = freqs.len();
        let mut w = Weights {
            lf_freq: vec![0.0; bins],
            lf_spatial_freq: vec![0.0; bins],
            hf_freq: vec![0.0; bins],
            hf_spatial_freq: vec![0.0; bins],
            joint_freq: vec![0.0; bins],
            joint_spatial_freq: vec![0.0; bins],
            lf_spatial_weight: 0.8,
            hf_spatial_weight: 0.0,
            joint_spatial_weight: 0.6,
            lf_reg: 0.01,
            hf_reg: 0.01,
            lf_max_gain_db: 24.0,
            hf_max_gain_db: 18.0,
            lf_cap_band: (20.0, 1400.0),
            hf_cap_band: (100.0, 20_000.0),
        };
        for (k, f) in freqs.iter().enumerate() {
            let f = *f;
            w.lf_freq[k] = smoothstep(f, 10.0, 25.0) * (1.0 - smoothstep(f, 150.0, 260.0));
            w.lf_spatial_freq[k] = smoothstep(f, 10.0, 25.0) * (1.0 - smoothstep(f, 150.0, 280.0));
            w.hf_freq[k] = smoothstep(f, 80.0, 300.0) * (1.0 - smoothstep(f, 18_000.0, 20_000.0));
            w.hf_spatial_freq[k] =
                smoothstep(f, 200.0, 400.0) * (1.0 - smoothstep(f, 12_000.0, 16_000.0));
            let xover_boost =
                1.0 + smoothstep(f, 150.0, 170.0) * (1.0 - smoothstep(f, 230.0, 250.0));
            w.joint_freq[k] =
                smoothstep(f, 10.0, 25.0) * (1.0 - smoothstep(f, 17_000.0, 20_000.0)) * xover_boost;
            w.joint_spatial_freq[k] =
                smoothstep(f, 10.0, 25.0) * (1.0 - smoothstep(f, 150.0, 300.0));
            // joint_freq 在 170–230 区间应为 2.0，边界余弦过渡
            if f >= 170.0 && f <= 230.0 {
                w.joint_freq[k] = 2.0 * smoothstep(f, 10.0, 25.0);
            }
        }
        w
    }

    pub fn validate(&self, cfg: &DualRateConfig) -> Result<()> {
        let bins = cfg.bins();
        for (name, v) in [
            ("lf_freq", &self.lf_freq),
            ("lf_spatial_freq", &self.lf_spatial_freq),
            ("hf_freq", &self.hf_freq),
            ("hf_spatial_freq", &self.hf_spatial_freq),
            ("joint_freq", &self.joint_freq),
            ("joint_spatial_freq", &self.joint_spatial_freq),
        ] {
            if v.len() != bins {
                bail!("权重组 {name} 长度 {} != bins {}", v.len(), bins);
            }
            if v.iter().any(|x| !x.is_finite() || *x < 0.0) {
                bail!("权重组 {name} 含非有限值或负值");
            }
        }
        for (name, value) in [
            ("lf_spatial_weight", self.lf_spatial_weight),
            ("hf_spatial_weight", self.hf_spatial_weight),
            ("joint_spatial_weight", self.joint_spatial_weight),
        ] {
            if !value.is_finite() || value < 0.0 {
                bail!("空间权重 {name} 必须为有限且 >= 0 的数，实际 {value}");
            }
        }
        for (name, value) in [("lf_reg", self.lf_reg), ("hf_reg", self.hf_reg)] {
            if !value.is_finite() || value < 0.0 {
                bail!("正则化系数 {name} 必须为有限且 >= 0 的数，实际 {value}");
            }
        }
        for (name, value) in [
            ("lf_max_gain_db", self.lf_max_gain_db),
            ("hf_max_gain_db", self.hf_max_gain_db),
        ] {
            if !value.is_finite() || value <= 0.0 {
                bail!("增益上限 {name} 必须为有限正数，实际 {value}");
            }
        }
        for (name, band) in [
            ("lf_cap_band", self.lf_cap_band),
            ("hf_cap_band", self.hf_cap_band),
        ] {
            if !(band.0.is_finite() && band.1.is_finite() && band.0 > 0.0 && band.1 > band.0) {
                bail!("频带 {name} 必须为有限值且 0 < lo < hi，得到 {:?}", band);
            }
        }
        Ok(())
    }
}

/// LF MIMO 滤波器解：`filters[s][i][t]`，3 kHz 采样，S 扬声器 × I 输入。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LfSolution {
    pub taps: usize,
    pub filters: Vec<Vec<Vec<f64>>>,
}

impl LfSolution {
    /// 未校准的 LF 支路：单位矩阵（每个输入直通到同序号扬声器，δ[0]）。
    pub fn identity(cfg: &DualRateConfig, n_speakers: usize, n_inputs: usize) -> Self {
        let mut filters = vec![vec![vec![0.0; cfg.lf_taps]; n_inputs]; n_speakers];
        for s in 0..n_speakers.min(n_inputs) {
            filters[s][s][0] = 1.0;
        }
        Self {
            taps: cfg.lf_taps,
            filters,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HfMode {
    /// 48 kHz 因果 FIR 校准（混合/线性/最小相位由 `phase` 决定）。
    Fir,
    /// 参量均衡（peaking biquad 级联，最小相位）。
    Peq,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PhaseMode {
    /// 混合相位：直接对目标复响应做因果 LS（含延迟/target_delay 与分频相位补偿）。
    Mixed,
    /// 线性相位：目标取幅值 × 线性相位 e^{-jω(taps-1)/2}。
    Linear,
    /// 最小相位：由目标幅值经倒谱法得到最小相位响应。
    MinPhase,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PeqBand {
    pub fc_hz: f64,
    pub q: f64,
    pub gain_db: f64,
}

/// HF 校准滤波器解：FIR 模式用 `fir[s][t]`（48 kHz），PEQ 模式用 `peq[s]`。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HfSolution {
    pub mode: HfMode,
    pub phase: PhaseMode,
    pub fir: Vec<Vec<f64>>,
    pub peq: Vec<Vec<PeqBand>>,
}

impl HfSolution {
    /// 未校准的 HF 支路：每个扬声器 δ[0]。
    pub fn identity(cfg: &DualRateConfig, n_speakers: usize) -> Self {
        let mut fir = vec![vec![0.0; cfg.hf_taps]; n_speakers];
        for s in 0..n_speakers {
            fir[s][0] = 1.0;
        }
        Self {
            mode: HfMode::Fir,
            phase: PhaseMode::Mixed,
            fir,
            peq: vec![Vec::new(); n_speakers],
        }
    }
}

/// 频域评估 LF 滤波器：返回 `[S][I][bins]`（0–1500 Hz 有效，更高 bin 为 0）。
pub fn eval_lf_filters(lf: &LfSolution, cfg: &DualRateConfig) -> Result<Vec<Vec<Vec<Cx>>>> {
    cfg.validate()?;
    let bins = cfg.bins();
    let n_s = lf.filters.len();
    let n_i = lf.filters.first().map_or(0, |r| r.len());
    let mut out = vec![vec![vec![Cx::new(0.0, 0.0); bins]; n_i]; n_s];
    let fft = Fft::new(cfg.lf_fft_len());
    for s in 0..n_s {
        for i in 0..n_i {
            let taps = &lf.filters[s][i];
            if taps.len() > cfg.lf_fft_len() {
                bail!(
                    "LF 滤波器 taps 长度 {} > lf_fft_len {}",
                    taps.len(),
                    cfg.lf_fft_len()
                );
            }
            out[s][i] = fir_response(taps, &fft, bins);
        }
    }
    Ok(out)
}

/// 频域评估 HF 滤波器：返回 `[S][bins]`。
pub fn eval_hf_filters(hf: &HfSolution, cfg: &DualRateConfig) -> Result<Vec<Vec<Cx>>> {
    cfg.validate()?;
    let freqs = cfg.freqs();
    let bins = cfg.bins();
    match hf.mode {
        HfMode::Fir => {
            let n_s = hf.fir.len();
            if hf.fir.iter().any(|t| t.len() > cfg.nfft) {
                bail!("HF FIR taps 长度超过 nfft={}", cfg.nfft);
            }
            let fft = Fft::new(cfg.nfft);
            let mut out = Vec::with_capacity(n_s);
            for s in 0..n_s {
                out.push(fir_response(&hf.fir[s], &fft, bins));
            }
            Ok(out)
        }
        HfMode::Peq => {
            let n_s = hf.peq.len();
            let mut out = Vec::with_capacity(n_s);
            for s in 0..n_s {
                out.push(peq_response(&hf.peq[s], &freqs, cfg.fs));
            }
            Ok(out)
        }
    }
}

/// 级联 peaking biquad 的复频响。
pub fn peq_response(bands: &[PeqBand], freqs: &[f64], fs: f64) -> Vec<Cx> {
    let mut resp = vec![Cx::new(1.0, 0.0); freqs.len()];
    for b in bands {
        let bq: Biquad = peaking_biquad(b.fc_hz, b.q, b.gain_db, fs);
        for (k, f) in freqs.iter().enumerate() {
            resp[k] *= biquad_response(&bq, 2.0 * PI * f / fs);
        }
    }
    resp
}

/// 目标按 LR4 分频分摊：`T_LF = T·C_LP/(C_LP+C_HP)`，`T_HF = T·C_HP/(C_LP+C_HP)`；
/// 两者之和恒等于 T（C_LP+C_HP 为全通）。
pub fn split_targets(
    target: &TargetCurve,
    cfg: &DualRateConfig,
    xover: &Crossover,
) -> (Vec<Cx>, Vec<Cx>) {
    let freqs = cfg.freqs();
    let t = target.complex(cfg);
    let (c_lp, c_hp) = xover.responses(&freqs);
    let mut t_lf = vec![Cx::new(0.0, 0.0); freqs.len()];
    let mut t_hf = vec![Cx::new(0.0, 0.0); freqs.len()];
    for k in 0..freqs.len() {
        let ap = c_lp[k] + c_hp[k];
        let inv = Cx::new(1.0, 0.0) / ap;
        t_lf[k] = t[k] * c_lp[k] * inv;
        t_hf[k] = t[k] * c_hp[k] * inv;
    }
    (t_lf, t_hf)
}

/// 逐内容输入的系统目标（[I][bins]）。
///
/// 4.1.2 拓扑：内容输入 i < n_hf_speakers（卫星）的目标为卫星目标 T；
/// i >= n_hf_speakers（低音炮 Sub）无 HF 支路，系统目标为低通带限 T_sub(f) = T(f)·C_LP(f)。
/// 评测、目标函数与 LF 联合残差都使用本函数，而不是把同一个 T 套给所有输入。
pub fn input_targets(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
) -> Vec<Vec<Cx>> {
    let freqs = cfg.freqs();
    let (c_lp, _) = xover.responses(&freqs);
    input_targets_with_lp(plants, cfg, target, &c_lp)
}

/// 与 [`input_targets`] 相同，但直接使用给定的 `C_LP[k]`（例如 `TotalResponse.c_lp`）。
/// 这样指标/目标函数与响应评估共用同一套分频系数。
pub fn input_targets_with_lp(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    target: &TargetCurve,
    c_lp: &[Cx],
) -> Vec<Vec<Cx>> {
    let bins = cfg.bins();
    let t = target.complex(cfg);
    let n_i = plants.n_inputs;
    let n_hf = plants.n_hf_speakers;
    let mut out = Vec::with_capacity(n_i);
    for i in 0..n_i {
        if i < n_hf {
            out.push(t.clone());
        } else {
            out.push((0..bins).map(|k| t[k] * c_lp[k]).collect());
        }
    }
    out
}

/// 校验逐 HF lane 目标曲线。空 slice 合法（代表旧单目标行为）；非空时：
/// - 数量必须等于 `plants.n_hf_speakers`；
/// - 每条 lane 曲线与单一系统 `target` 的 `gain_db` 长度必须等于 `cfg.bins()` 且全为有限值。
///
/// 维度/数值非法返回 `Err`（不 panic）。
fn validate_lane_targets(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    target: &TargetCurve,
    hf_lane_targets: &[TargetCurve],
) -> Result<()> {
    let bins = cfg.bins();
    if target.gain_db.len() != bins {
        bail!(
            "单一系统目标曲线 gain_db 长度 {} 必须等于频点数 cfg.bins()={bins}",
            target.gain_db.len()
        );
    }
    if !target.gain_db.iter().all(|g| g.is_finite()) {
        bail!("单一系统目标曲线 gain_db 必须全为有限值");
    }
    if hf_lane_targets.is_empty() {
        return Ok(());
    }
    if hf_lane_targets.len() != plants.n_hf_speakers {
        bail!(
            "逐 HF lane 目标曲线数量 {} 必须等于 HF 卫星数 n_hf_speakers={}",
            hf_lane_targets.len(),
            plants.n_hf_speakers
        );
    }
    for (lane, curve) in hf_lane_targets.iter().enumerate() {
        if curve.gain_db.len() != bins {
            bail!(
                "HF lane {lane} 目标曲线 gain_db 长度 {} 必须等于频点数 cfg.bins()={bins}",
                curve.gain_db.len()
            );
        }
        if !curve.gain_db.iter().all(|g| g.is_finite()) {
            bail!("HF lane {lane} 目标曲线 gain_db 必须全为有限值");
        }
    }
    Ok(())
}

/// 逐输入系统目标（可选逐 HF lane 目标曲线）。
///
/// - `hf_lane_targets` 为空：与 [`input_targets`] 完全相同（旧单目标行为）；
/// - 非空：长度必须等于 `plants.n_hf_speakers`（否则 `Err`），卫星输入 `i < n_hf` 的目标为
///   `hf_lane_targets[i].complex(cfg)`；低音炮输入 `i >= n_hf`（只 LF 支路）仍使用单一系统
///   目标 `target.complex(cfg)·C_LP`。
pub fn input_targets_with_lane_targets(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    hf_lane_targets: &[TargetCurve],
) -> Result<Vec<Vec<Cx>>> {
    input_targets_with_lane_and_sub_targets(plants, cfg, xover, target, hf_lane_targets, &[])
}

/// 校验逐 sub lane 目标曲线。空 slice 合法（代表旧单目标行为）；非空时：
/// - 数量必须等于 `plants.n_inputs - plants.n_hf_speakers`（低音炮输入数）；
/// - 每条 sub 曲线与单一系统 `target` 的 `gain_db` 长度必须等于 `cfg.bins()` 且全为有限值。
///
/// 维度/数值非法返回 `Err`（不 panic）。
fn validate_sub_targets(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    target: &TargetCurve,
    sub_lane_targets: &[TargetCurve],
) -> Result<()> {
    let bins = cfg.bins();
    if target.gain_db.len() != bins {
        bail!(
            "单一系统目标曲线 gain_db 长度 {} 必须等于频点数 cfg.bins()={bins}",
            target.gain_db.len()
        );
    }
    if !target.gain_db.iter().all(|g| g.is_finite()) {
        bail!("单一系统目标曲线 gain_db 必须全为有限值");
    }
    if sub_lane_targets.is_empty() {
        return Ok(());
    }
    let n_sub = plants.n_inputs.saturating_sub(plants.n_hf_speakers);
    if sub_lane_targets.len() != n_sub {
        bail!(
            "逐 sub lane 目标曲线数量 {} 必须等于低音炮输入数 n_inputs - n_hf_speakers={n_sub}",
            sub_lane_targets.len()
        );
    }
    for (lane, curve) in sub_lane_targets.iter().enumerate() {
        if curve.gain_db.len() != bins {
            bail!(
                "sub lane {lane} 目标曲线 gain_db 长度 {} 必须等于频点数 cfg.bins()={bins}",
                curve.gain_db.len()
            );
        }
        if !curve.gain_db.iter().all(|g| g.is_finite()) {
            bail!("sub lane {lane} 目标曲线 gain_db 必须全为有限值");
        }
    }
    Ok(())
}

/// 逐输入系统目标（可选逐 HF lane 与逐 sub lane 目标曲线）。
///
/// - `hf_lane_targets` 与 `sub_lane_targets` 都为空：与 [`input_targets`] 完全相同（旧单目标行为）；
/// - `hf_lane_targets` 非空：长度必须等于 `plants.n_hf_speakers`（否则 `Err`），卫星输入
///   `i < n_hf` 的目标为 `hf_lane_targets[i].complex(cfg)`；为空时卫星仍用单一 `target`；
/// - `sub_lane_targets` 非空：长度必须等于 `plants.n_inputs - plants.n_hf_speakers`（否则 `Err`），
///   低音炮输入 `i >= n_hf` 的第 `j = i - n_hf` 个 sub 输入目标为
///   `sub_lane_targets[j].complex(cfg)·C_LP`（`S_j·C_LP`，与旧 `T·C_LP` 同口径）；为空时
///   低音炮仍用单一系统目标 `target.complex(cfg)·C_LP`。
pub fn input_targets_with_lane_and_sub_targets(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    hf_lane_targets: &[TargetCurve],
    sub_lane_targets: &[TargetCurve],
) -> Result<Vec<Vec<Cx>>> {
    if hf_lane_targets.is_empty() && sub_lane_targets.is_empty() {
        return Ok(input_targets(plants, cfg, xover, target));
    }
    validate_lane_targets(plants, cfg, target, hf_lane_targets)?;
    validate_sub_targets(plants, cfg, target, sub_lane_targets)?;
    let bins = cfg.bins();
    let (c_lp, _) = xover.responses(&cfg.freqs());
    let base = target.complex(cfg);
    let lane_complex: Vec<Vec<Cx>> = hf_lane_targets
        .iter()
        .map(|curve| curve.complex(cfg))
        .collect();
    let sub_complex: Vec<Vec<Cx>> = sub_lane_targets
        .iter()
        .map(|curve| curve.complex(cfg))
        .collect();
    let n_i = plants.n_inputs;
    let n_hf = plants.n_hf_speakers;
    let mut out = Vec::with_capacity(n_i);
    for i in 0..n_i {
        if i < n_hf {
            let t = if lane_complex.is_empty() {
                &base
            } else {
                &lane_complex[i]
            };
            out.push(t.clone());
        } else {
            let j = i - n_hf;
            let t = if sub_complex.is_empty() {
                &base
            } else {
                &sub_complex[j]
            };
            out.push((0..bins).map(|k| t[k] * c_lp[k]).collect());
        }
    }
    Ok(out)
}

/// 逐内容输入的 LF 分支目标（[I][bins]，是 LF 求解器 y = C_LP·Σ_s H·W_LF 的目标）：
/// - 卫星输入：T_LF = T·C_LP/(C_LP+C_HP)（与 HF 分摊，和为 T）；
/// - 低音炮输入：T_sub = T·C_LP（HF 目标为 0，不参与 HF 校准）。
pub fn lf_branch_targets(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
) -> Vec<Vec<Cx>> {
    let (t_lf, _t_hf) = split_targets(target, cfg, xover);
    let sys = input_targets(plants, cfg, xover, target);
    let n_i = plants.n_inputs;
    let n_hf = plants.n_hf_speakers;
    let mut out = Vec::with_capacity(n_i);
    for i in 0..n_i {
        if i < n_hf {
            out.push(t_lf.clone());
        } else {
            out.push(sys[i].clone());
        }
    }
    out
}

/// 逐输入 LF 分支目标（可选逐 HF lane 目标曲线）。
///
/// - `hf_lane_targets` 为空：与 [`lf_branch_targets`] 完全相同（旧单目标行为）；
/// - 非空：卫星输入 `i < n_hf` 的目标为 `T_i·C_LP/(C_LP+C_HP)`（按 lane 的 `T_i` 逐条
///   [`split_targets`] 拆分，保持旧拆分语义）；低音炮输入 `i >= n_hf` 仍使用单一系统目标
///   `target.complex(cfg)·C_LP`（与 `lf_branch_targets` 的 Sub 口径一致）。
pub fn lf_branch_targets_with_lane_targets(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    hf_lane_targets: &[TargetCurve],
) -> Result<Vec<Vec<Cx>>> {
    lf_branch_targets_with_lane_and_sub_targets(plants, cfg, xover, target, hf_lane_targets, &[])
}

/// 逐输入 LF 分支目标（可选逐 HF lane 与逐 sub lane 目标曲线）。
///
/// - 两套 lane 目标都为空：与 [`lf_branch_targets`] 完全相同（旧单目标行为）；
/// - `hf_lane_targets` 非空：卫星输入 `i < n_hf` 的目标为 `T_i·C_LP/(C_LP+C_HP)`（按 lane 的
///   `T_i` 逐条 [`split_targets`] 拆分）；为空时卫星仍用单一 `T·C_LP/(C_LP+C_HP)`；
/// - `sub_lane_targets` 非空：低音炮输入 `i >= n_hf` 的目标为 `S_j·C_LP`（`j = i - n_hf`，与
///   系统目标里的 sub 目标同一口径 `S_j.complex(cfg)·C_LP`）；为空时低音炮仍用单一
///   `T·C_LP`。
pub fn lf_branch_targets_with_lane_and_sub_targets(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    hf_lane_targets: &[TargetCurve],
    sub_lane_targets: &[TargetCurve],
) -> Result<Vec<Vec<Cx>>> {
    if hf_lane_targets.is_empty() && sub_lane_targets.is_empty() {
        return Ok(lf_branch_targets(plants, cfg, xover, target));
    }
    validate_lane_targets(plants, cfg, target, hf_lane_targets)?;
    validate_sub_targets(plants, cfg, target, sub_lane_targets)?;
    let (t_lf, _t_hf) = split_targets(target, cfg, xover);
    let lane_lf: Vec<Vec<Cx>> = hf_lane_targets
        .iter()
        .map(|curve| split_targets(curve, cfg, xover).0)
        .collect();
    let bins = cfg.bins();
    let (c_lp, _) = xover.responses(&cfg.freqs());
    let base = target.complex(cfg);
    let sub_lf: Vec<Vec<Cx>> = sub_lane_targets
        .iter()
        .map(|curve| {
            let s = curve.complex(cfg);
            (0..bins).map(|k| s[k] * c_lp[k]).collect()
        })
        .collect();
    let n_i = plants.n_inputs;
    let n_hf = plants.n_hf_speakers;
    let mut out = Vec::with_capacity(n_i);
    for i in 0..n_i {
        if i < n_hf {
            if lane_lf.is_empty() {
                out.push(t_lf.clone());
            } else {
                out.push(lane_lf[i].clone());
            }
        } else {
            let j = i - n_hf;
            if sub_lf.is_empty() {
                out.push((0..bins).map(|k| base[k] * c_lp[k]).collect());
            } else {
                out.push(sub_lf[j].clone());
            }
        }
    }
    Ok(out)
}

/// 完整系统总响应（每个位置、每个内容输入）。
#[derive(Clone, Debug)]
pub struct TotalResponse {
    pub freqs: Vec<f64>,
    pub c_lp: Vec<Cx>,
    pub c_hp: Vec<Cx>,
    /// `[p][i][bin]`：LF 支路贡献 `C_LP·Σ_s H[p][s]·W_LF[s][i]`。
    pub lf: Vec<Vec<Vec<Cx>>>,
    /// `[p][i][bin]`：HF 支路贡献 `C_HP·H[p][i]·W_HF[i]`（仅对 i < n_hf_speakers 的卫星；
    /// 低音炮输入 i >= n_hf_speakers 无 HF 支路，此处置 0）。
    pub hf: Vec<Vec<Vec<Cx>>>,
    /// `[p][i][bin]`：`lf + hf`。
    pub total: Vec<Vec<Vec<Cx>>>,
}

/// 统一模型评估：`H_total = H·(C_LP·W_LF + C_HP·W_HF)`（逐位置、逐输入）。
pub fn total_response(
    plants: &PlantSet,
    lf: &LfSolution,
    hf: &HfSolution,
    xover: &Crossover,
    cfg: &DualRateConfig,
) -> Result<TotalResponse> {
    plants.validate(cfg)?;
    let freqs = plants.freqs.clone();
    let bins = freqs.len();
    let (c_lp, c_hp) = xover.responses(&freqs);
    let wlf = eval_lf_filters(lf, cfg)?;
    let whf = eval_hf_filters(hf, cfg)?;
    let n_s = plants.n_speakers;
    let n_i = plants.n_inputs;
    let n_p = plants.n_positions();
    if wlf.len() != n_s || wlf.iter().any(|r| r.len() != n_i) {
        bail!("LF 滤波器维度 [{n_s}?][{n_i}?] 与 plant S={n_s} I={n_i} 不符");
    }
    let n_hf = plants.n_hf_speakers;
    if whf.len() != n_hf {
        bail!(
            "HF 滤波器数量 {} != n_hf_speakers={}（HF 支路仅覆盖前 n_hf 只卫星）",
            whf.len(),
            n_hf
        );
    }
    if n_i > n_s {
        bail!("输入数 I={n_i} 不能超过扬声器数 S={n_s}（输入 i 与扬声器 i 对应）");
    }
    let mut lf_out = vec![vec![vec![Cx::new(0.0, 0.0); bins]; n_i]; n_p];
    let mut hf_out = vec![vec![vec![Cx::new(0.0, 0.0); bins]; n_i]; n_p];
    let mut total = vec![vec![vec![Cx::new(0.0, 0.0); bins]; n_i]; n_p];
    for p in 0..n_p {
        for i in 0..n_i {
            for k in 0..bins {
                let mut sum = Cx::new(0.0, 0.0);
                for s in 0..n_s {
                    sum += plants.positions[p].h[s][k] * wlf[s][i][k];
                }
                let l = c_lp[k] * sum;
                let h = if i < n_hf {
                    c_hp[k] * plants.positions[p].h[i][k] * whf[i][k]
                } else {
                    // 低音炮（以及任何无 HF 支路的输入）没有 HF 贡献。
                    Cx::new(0.0, 0.0)
                };
                lf_out[p][i][k] = l;
                hf_out[p][i][k] = h;
                total[p][i][k] = l + h;
            }
        }
    }
    Ok(TotalResponse {
        freqs,
        c_lp,
        c_hp,
        lf: lf_out,
        hf: hf_out,
        total,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiny_plants(cfg: &DualRateConfig) -> PlantSet {
        let freqs = cfg.freqs();
        let bins = freqs.len();
        let mut h = vec![vec![Cx::new(0.0, 0.0); bins]; 2];
        for k in 0..bins {
            let f = freqs[k];
            let d1 = (-2.0 * PI * f * 100.0 / cfg.fs).exp();
            let d2 = (-2.0 * PI * f * 150.0 / cfg.fs).exp();
            h[0][k] = Cx::from_polar(0.5, 0.0) * Cx::new(d1.cos(), d1.sin());
            h[1][k] = Cx::from_polar(0.4, 0.0) * Cx::new(d2.cos(), d2.sin());
        }
        PlantSet {
            positions: vec![PositionPlant {
                name: "P0".into(),
                weight: 1.0,
                h,
            }],
            n_speakers: 2,
            n_inputs: 2,
            n_hf_speakers: 2,
            freqs,
            fs: cfg.fs,
        }
    }

    #[test]
    fn target_from_points_rejects_non_finite_and_duplicate_control_points() {
        let freqs = [20.0, 100.0, 1_000.0, 20_000.0];
        for (points, expected) in [
            (vec![(100.0, 0.0), (f64::NAN, 0.0)], "有限值"),
            (vec![(100.0, f64::INFINITY), (1_000.0, 0.0)], "有限值"),
            (vec![(100.0, 0.0), (100.0, -3.0)], "不得重复"),
            (vec![(0.0, 0.0), (100.0, 0.0)], "> 0"),
        ] {
            let error = TargetCurve::from_points(&freqs, &points, 0)
                .expect_err("非法控制点必须返回 Err 而不是 panic");
            assert!(
                error.to_string().contains(expected),
                "错误信息应包含 {expected}：{error}"
            );
        }
        let ok = TargetCurve::from_points(&freqs, &[(100.0, -3.0), (1_000.0, 0.0)], 0)
            .expect("合法控制点应可构造目标曲线");
        assert_eq!(ok.gain_db.len(), freqs.len());
        assert!(ok.gain_db.iter().all(|g| g.is_finite()));
    }

    #[test]
    fn config_and_cap_bands_reject_non_finite_values() {
        for (name, mutate) in [
            (
                "fs_nan",
                (|c: &mut DualRateConfig| c.fs = f64::NAN) as fn(&mut DualRateConfig),
            ),
            ("fs_inf", |c| c.fs = f64::INFINITY),
            ("fc_nan", |c| c.fc_hz = f64::NAN),
            ("fc_inf", |c| c.fc_hz = f64::INFINITY),
        ] {
            let mut cfg = DualRateConfig::default();
            mutate(&mut cfg);
            let error = cfg.validate().expect_err("非法配置必须 fail-closed");
            assert!(
                error.to_string().contains("有限"),
                "{name} 错误信息必须指出有限性要求：{error}"
            );
        }
        DualRateConfig::default()
            .validate()
            .expect("默认配置必须合法");
        let mut zero_taps = DualRateConfig::default();
        zero_taps.resampler_taps_per_phase = 0;
        let error = zero_taps
            .validate()
            .expect_err("resampler 抽头数为 0 必须 fail-closed");
        assert!(error.to_string().contains("resampler_taps_per_phase"));
        for cutoff in [f64::NAN, f64::INFINITY, 0.0, -0.1, 1.1] {
            let mut cfg = DualRateConfig::default();
            cfg.resampler_cutoff_norm = cutoff;
            let error = cfg
                .validate()
                .expect_err("非法 resampler cutoff 必须 fail-closed");
            assert!(error.to_string().contains("resampler_cutoff_norm"));
        }
        for band in [(20.0, f64::INFINITY), (f64::NAN, 200.0)] {
            let cfg = DualRateConfig::default();
            let mut weights = Weights::default_for(&cfg);
            weights.lf_cap_band = band;
            let error = weights
                .validate(&cfg)
                .expect_err("非法 cap 频带必须 fail-closed");
            assert!(
                error.to_string().contains("有限值"),
                "cap 频带错误信息必须指出有限值：{error}"
            );
        }
    }

    #[test]
    fn plant_positions_reject_non_finite_responses() {
        let cfg = DualRateConfig::default();
        for (value, label) in [
            (Cx::new(f64::NAN, 0.0), "实部 NaN"),
            (Cx::new(0.0, f64::INFINITY), "虚部 Inf"),
        ] {
            let mut plants = tiny_plants(&cfg);
            plants.positions[0].h[0][0] = value;
            let error = plants
                .validate(&cfg)
                .expect_err("非有限 plant 复响应必须 fail-closed");
            let text = error.to_string();
            assert!(
                text.contains("plant 复响应含非有限值"),
                "{label} 错误信息必须指出非有限值：{text}"
            );
            assert!(
                text.contains("位置 0") && text.contains("扬声器 0") && text.contains("频点 0"),
                "{label} 错误信息必须带位置/扬声器/频点：{text}"
            );
        }
    }

    #[test]
    fn weights_reject_non_finite_or_non_positive_gain_and_regularization() {
        let cfg = DualRateConfig::default();
        for (name, mutate) in [
            (
                "lf_max_gain_db",
                (|w: &mut Weights| w.lf_max_gain_db = f64::NAN) as fn(&mut Weights),
            ),
            ("hf_max_gain_db", |w| w.hf_max_gain_db = f64::INFINITY),
            ("lf_max_gain_db_zero", |w| w.lf_max_gain_db = 0.0),
            ("hf_max_gain_db_negative", |w| w.hf_max_gain_db = -1.0),
            ("lf_spatial_weight", |w| w.lf_spatial_weight = f64::NAN),
            ("hf_spatial_weight", |w| w.hf_spatial_weight = f64::INFINITY),
            ("joint_spatial_weight", |w| w.joint_spatial_weight = -0.1),
            ("lf_reg", |w| w.lf_reg = f64::NAN),
            ("hf_reg", |w| w.hf_reg = -1.0),
        ] {
            let mut weights = Weights::default_for(&cfg);
            mutate(&mut weights);
            let error = weights
                .validate(&cfg)
                .expect_err("非法权重配置必须 fail-closed");
            assert!(
                error.to_string().contains("必须"),
                "{name} 的错误信息必须指出约束：{error}"
            );
        }
        Weights::default_for(&cfg)
            .validate(&cfg)
            .expect("默认权重必须合法");
    }

    #[test]
    fn plant_positions_reject_non_finite_or_negative_weights() {
        let cfg = DualRateConfig::default();
        for (weight, label) in [(f64::NAN, "NaN"), (f64::INFINITY, "Inf"), (-0.1, "负数")] {
            let mut plants = tiny_plants(&cfg);
            plants.positions[0].weight = weight;
            let error = plants
                .validate(&cfg)
                .expect_err("非法位置权重必须 fail-closed");
            let text = error.to_string();
            assert!(
                text.contains("权重必须有限且非负"),
                "{label} 权重错误信息必须指出有限非负要求：{text}"
            );
        }
        let mut zero = tiny_plants(&cfg);
        zero.positions[0].weight = 0.0;
        zero.validate(&cfg)
            .expect("全 0 位置权重按既有口径允许并等权归一化");
    }

    #[test]
    fn split_targets_sum_to_target_and_compensate_crossover() {
        let cfg = DualRateConfig::default();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let target = TargetCurve::flat(&cfg.freqs(), -3.0, cfg.target_delay);
        let t = target.complex(&cfg);
        let (t_lf, t_hf) = split_targets(&target, &cfg, &xover);
        for k in 0..t.len() {
            assert!((t_lf[k] + t_hf[k] - t[k]).norm() < 1e-9);
        }
        // 用分支目标直接合成（W_LF = T_LF/C_LP，W_HF = T_HF/C_HP）应还原 T
        let (c_lp, c_hp) = xover.responses(&cfg.freqs());
        for k in [10, 50, 68, 100, 512, 1000] {
            let recon = c_lp[k] * (t_lf[k] / c_lp[k]) + c_hp[k] * (t_hf[k] / c_hp[k]);
            assert!((recon - t[k]).norm() < 1e-9, "bin {k}");
        }
        // 200 Hz 附近（网格上最近 bin 199.2 Hz）两支路目标近似相等（各 T/2）；
        // 精确的 fc 不在 48 kHz/16384 网格上，故允许 ~2% 偏差。
        let k200 = (200.0 * cfg.nfft as f64 / cfg.fs).round() as usize;
        assert!((t_lf[k200] - t_hf[k200]).norm() < 0.05 * t[k200].norm());
    }

    #[test]
    fn identity_solution_reproduces_plant_times_allpass() {
        let cfg = DualRateConfig::default();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let plants = tiny_plants(&cfg);
        let lf = LfSolution::identity(&cfg, 2, 2);
        let hf = HfSolution::identity(&cfg, 2);
        let tr = total_response(&plants, &lf, &hf, &xover, &cfg).unwrap();
        let k_lf_max = cfg.lf_valid_bins() - 1; // 512 → 1500 Hz
        for i in 0..2 {
            for k in 0..cfg.bins() {
                let h = plants.positions[0].h[i][k];
                if k <= k_lf_max {
                    let ap = tr.c_lp[k] + tr.c_hp[k];
                    let want = h * ap;
                    assert!((tr.total[0][i][k] - want).norm() < 1e-9, "i={i} k={k}");
                    assert!((tr.lf[0][i][k] - tr.c_lp[k] * h).norm() < 1e-9);
                } else {
                    // 3 kHz 域 Nyquist 以上 LF 滤波器不可表示（记 0）；此区 LR4 LP <= -70 dB，
                    // 总响应 = HF 支路。
                    assert!(tr.lf[0][i][k].norm() < 1e-12);
                    assert!(
                        (tr.total[0][i][k] - tr.c_hp[k] * h).norm() < 1e-9,
                        "i={i} k={k}"
                    );
                }
                assert!((tr.hf[0][i][k] - tr.c_hp[k] * h).norm() < 1e-9);
            }
        }
    }

    #[test]
    fn weights_are_soft_and_boost_crossover() {
        let cfg = DualRateConfig::default();
        let w = Weights::default_for(&cfg);
        w.validate(&cfg).unwrap();
        let f = cfg.freqs();
        let at = |v: &[f64], hz: f64| v[(hz * cfg.nfft as f64 / cfg.fs).round() as usize];
        assert!(at(&w.lf_freq, 60.0) > 0.99);
        assert!(at(&w.lf_freq, 100.0) > 0.99);
        assert!(at(&w.lf_freq, 150.0) > 0.99);
        assert!(at(&w.lf_freq, 200.0) < 0.7 && at(&w.lf_freq, 200.0) > 0.0);
        assert!(at(&w.lf_freq, 300.0) < 1e-6);
        assert!(at(&w.hf_freq, 60.0) == 0.0);
        assert!(at(&w.hf_freq, 200.0) > 0.2 && at(&w.hf_freq, 200.0) < 0.9);
        assert!(at(&w.hf_freq, 500.0) > 0.99);
        assert!(at(&w.joint_freq, 100.0) > 0.99);
        assert!((at(&w.joint_freq, 200.0) - 2.0).abs() < 1e-9);
        assert!((at(&w.joint_freq, 400.0) - 1.0).abs() < 1e-9);
        assert!(at(&w.lf_spatial_freq, 200.0) > 0.3);
        let _ = f;
    }

    #[test]
    fn lf_filters_evaluated_on_aligned_grid() {
        let cfg = DualRateConfig::default();
        // 3 kHz 域 δ[n-n0] → 48k 网格上应等于 e^{-j2π f n0/3000}，直到 1500 Hz
        let n0 = 64usize;
        let mut filters = vec![vec![vec![0.0; cfg.lf_taps]; 1]; 1];
        filters[0][0][n0] = 1.0;
        let lf = LfSolution {
            taps: cfg.lf_taps,
            filters,
        };
        let eval = eval_lf_filters(&lf, &cfg).unwrap();
        for k in 0..=512 {
            let f = cfg.freqs()[k];
            let want = Cx::from_polar(1.0, -2.0 * PI * f * n0 as f64 / cfg.fs_lf());
            assert!((eval[0][0][k] - want).norm() < 1e-9, "k={k}");
        }
        assert!(eval[0][0][513].norm() < 1e-12);
    }

    #[test]
    fn sub_input_has_t_sub_target_no_hf_branch() {
        let cfg = DualRateConfig::default();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let target = TargetCurve::flat(&cfg.freqs(), 0.0, cfg.target_delay);
        // 3 扬声器 = 2 卫星 + 1 Sub（n_hf_speakers = 2）
        let mut plants = tiny_plants(&cfg);
        let mut h = vec![vec![Cx::new(0.0, 0.0); cfg.bins()]; 3];
        for k in 0..cfg.bins() {
            h[2][k] = Cx::from_polar(0.6, 0.0);
        }
        let p0 = &plants.positions[0];
        let new_h = vec![p0.h[0].clone(), p0.h[1].clone(), h[2].clone()];
        plants.positions = vec![PositionPlant {
            name: "P0".into(),
            weight: 1.0,
            h: new_h,
        }];
        plants.n_speakers = 3;
        plants.n_inputs = 3;
        plants.n_hf_speakers = 2;
        plants.validate(&cfg).unwrap();

        // 逐输入目标：卫星 = T；Sub = T·C_LP
        let sys = input_targets(&plants, &cfg, &xover, &target);
        let t = target.complex(&cfg);
        let freqs = cfg.freqs();
        let (c_lp, _) = xover.responses(&freqs);
        assert_eq!(sys.len(), 3);
        for k in 0..cfg.bins() {
            assert!((sys[0][k] - t[k]).norm() < 1e-12);
            assert!((sys[1][k] - t[k]).norm() < 1e-12);
            assert!(
                (sys[2][k] - t[k] * c_lp[k]).norm() < 1e-12,
                "Sub target k={k}"
            );
        }
        // LF 分支目标：卫星 T_LF；Sub T_sub = T·C_LP
        let lf_t = lf_branch_targets(&plants, &cfg, &xover, &target);
        let (t_lf, _t_hf) = split_targets(&target, &cfg, &xover);
        for k in 0..cfg.bins() {
            assert!((lf_t[0][k] - t_lf[k]).norm() < 1e-12);
            assert!((lf_t[2][k] - t[k] * c_lp[k]).norm() < 1e-12);
        }
        // HF identity 只有 2 路；Sub 总响应 = C_LP·H_sub（HF 贡献为 0）
        let lf = LfSolution::identity(&cfg, 3, 3);
        let hf = HfSolution::identity(&cfg, 2);
        let tr = total_response(&plants, &lf, &hf, &xover, &cfg).unwrap();
        let lf_valid = cfg.lf_valid_bins(); // 512 → 0..=512 有效；更高 bin LF 滤波器记 0
        for k in 0..cfg.bins() {
            assert!(tr.hf[0][2][k].norm() < 1e-15, "Sub 不得有 HF 贡献 k={k}");
            if k < lf_valid {
                let want = c_lp[k] * plants.positions[0].h[2][k];
                assert!((tr.total[0][2][k] - want).norm() < 1e-9, "Sub total k={k}");
            } else {
                // 3 kHz 域 Nyquist 以上 LF 不可表示；Sub 无 HF 支路 → 总响应为 0。
                assert!(
                    tr.total[0][2][k].norm() < 1e-12,
                    "Sub 高频 total 应为 0 k={k}"
                );
            }
        }
        // vector with 3 HF lanes 被拒（HF 只允许 n_hf 只卫星）
        let hf_bad = HfSolution::identity(&cfg, 3);
        assert!(total_response(&plants, &lf, &hf_bad, &xover, &cfg).is_err());
    }
}
