//! 主设计接口：逐频点闭式解 + 增益上限 λ 扫描 + 指标 + 留出点协议。
//!
//! # λ 的选择规则（不是超参数搜索）
//!
//! `lam = None` 时在 `LAM_GRID` 上从 1e-6 扫到 1e-1，取**同时满足**
//! `max|g| <= gain_cap_db` 与「复误差最小」的解。默认 `gain_cap_db = 12.0` ⟺ |g| <= 3.98 ≈ 4.0
//! （= 参考实现的 4.0 规则）。这条规则的意义：λ 不是调出来的甜点，
//! 而是「DSP 还剩多少提升余量」的答案。
//!
//! `refine` 用二分把 λ* 精确压到约束边界（λ 是乘性量，用几何中点）。

use crate::band::{
    default_w, make_mask, target_amp, BANDS_HZ, BAND_HI_HZ, BAND_LO_HZ, FS_DEFAULT, LAM_GRID,
    MASK_FLOOR,
};
use crate::fir::{fir_metrics, ir_from_g, pre_ringing, FirMetrics, PreRinging};
use crate::linalg::solve_hermitian;

/// `design()` 的参数。
#[derive(Clone, Debug)]
pub struct DesignOptions {
    /// 建模延迟 `d0` [ms]：决定 FIR 峰值位置。太小装不下 20 Hz 的对称拖尾。
    pub d0_ms: f64,
    /// 正则化强度；`None` = 按 `gain_cap_db` 规则扫描。
    pub lam: Option<f64>,
    /// 控制增益上限 [dB]。
    pub gain_cap_db: f64,
    /// 自定义 penalty filter 的对角值（长度 = nbin）。
    pub w: Option<Vec<f64>>,
    /// 目标幅度 A；`None` = 用 `target_amp(H)`。
    pub target_amp: Option<f64>,
    /// 采样率 [Hz]。
    pub fs: f64,
    /// 自定义 λ 网格。
    pub lam_grid: Option<Vec<f64>>,
    /// 是否二分把 λ* 压到约束边界。
    pub refine: bool,
    /// 折叠区长度 [ms]。
    pub fold_ms: f64,
}

impl Default for DesignOptions {
    fn default() -> Self {
        Self {
            d0_ms: 15.0,
            lam: None,
            gain_cap_db: 12.0,
            w: None,
            target_amp: None,
            fs: FS_DEFAULT,
            lam_grid: None,
            refine: false,
            fold_ms: 100.0,
        }
    }
}

/// 输入 plant：`p × l × nbin` 复数（行优先），频率轴 `f`，各点传播延迟 `delta_s`。
#[derive(Clone, Debug)]
pub struct Plant {
    /// 测量点数 p。
    pub points: usize,
    /// 喇叭数 l。
    pub channels: usize,
    /// 频点数。
    pub bins: usize,
    /// 实部，行优先 `p*l*nbin`。
    pub re: Vec<f64>,
    /// 虚部，行优先 `p*l*nbin`。
    pub im: Vec<f64>,
    /// 频率轴 [Hz]。
    pub f: Vec<f64>,
    /// 每个测量点自己的传播延迟 [s]。
    pub delta_s: Vec<f64>,
}

impl Plant {
    /// 构造并校验形状。
    pub fn new(
        points: usize,
        channels: usize,
        bins: usize,
        re: Vec<f64>,
        im: Vec<f64>,
        f: Vec<f64>,
        delta_s: Vec<f64>,
    ) -> Result<Self, String> {
        let expected = points * channels * bins;
        if re.len() != expected || im.len() != expected {
            return Err(format!(
                "Plant::new: H 长度应为 {expected}，得到 {} / {}",
                re.len(),
                im.len()
            ));
        }
        if f.len() != bins {
            return Err(format!("Plant::new: f 长度 {} != nbin {bins}", f.len()));
        }
        if delta_s.len() != points {
            return Err(format!(
                "Plant::new: delta_s 长度 {} != 点数 {}",
                delta_s.len(),
                points
            ));
        }
        Ok(Self {
            points,
            channels,
            bins,
            re,
            im,
            f,
            delta_s,
        })
    }

    /// 取第 `point` 个测量点、第 `channel` 只喇叭、第 `bin` 个频点的值。
    fn at(&self, point: usize, channel: usize, bin: usize) -> (f64, f64) {
        let index = (point * self.channels + channel) * self.bins + bin;
        (self.re[index], self.im[index])
    }

    /// 主喇叭（第 0 只）的宽带 RMS —— 目标幅度 A 的默认口径。
    pub fn target_amp(&self) -> f64 {
        target_amp(self.points, self.channels, self.bins, &self.re, &self.im)
    }
}

/// `_summarise` 的一整套指标（关键：rmsdev **先扣掉整体增益**）。
#[derive(Clone, Debug, PartialEq)]
pub struct Summarise {
    /// 带电平 `p × nb` 行优先 [dB re A]。
    pub lev: Vec<Vec<f64>>,
    /// 每带的点间 std [dB]。
    pub sd: Vec<f64>,
    /// 整体电平偏移（被扣掉的那一项）[dB]。
    pub gain_off_db: f64,
    /// 形状误差 [dB]（去掉整体增益后的 rms）。
    pub rmsdev_db: f64,
    /// 相对目标的总偏差 [dB]（验收表的「|偏差|」）。
    pub level_dev_rms_db: f64,
    /// 空间一致性 [dB]。
    pub sd_mean_db: f64,
    /// 复误差 [dB re A]（同时含幅度与相位）。
    pub err_c_db: f64,
    /// 平铺（不分带）的复误差。
    pub err_c_flat_db: f64,
    /// 每带的复误差。
    pub err_c_per_band_db: Vec<f64>,
}

/// 算一整套指标。
///
/// 为什么 `rmsdev` 要先扣整体增益：不扣的话「整体电平差」会冒充「形状误差」，
/// 一个只是整体轻了 6 dB 的系统会被读成「很不平」，而它其实形状完美。
// 8 个参数看着多，但它们全是**同一份谱的实部/虚部/频率轴/参考幅度**，
// 打包成一个结构体只会把「谁是谁」藏进字段名，调用点反而更啰嗦
// （本函数是 design() 的内部摘要，只有一个调用方）。
#[allow(clippy::too_many_arguments)]
pub fn summarise(
    points: usize,
    bins: usize,
    resp_re: &[f64],
    resp_im: &[f64],
    d_re: &[f64],
    d_im: &[f64],
    f: &[f64],
    a: f64,
) -> Summarise {
    let nbands = BANDS_HZ.len();
    let mut lev = vec![vec![f64::NAN; nbands]; points];
    for (point, row) in lev.iter_mut().enumerate() {
        for (band, slot) in row.iter_mut().enumerate() {
            let (lo, hi) = (BAND_LO_HZ[band], BAND_HI_HZ[band]);
            let mut sum = 0.0f64;
            let mut count = 0usize;
            let base = point * bins;
            for (bin, &freq) in f.iter().enumerate().take(bins) {
                if (lo..hi).contains(&freq) {
                    let offset = base + bin;
                    sum += resp_re[offset] * resp_re[offset] + resp_im[offset] * resp_im[offset];
                    count += 1;
                }
            }
            if count > 0 {
                let p2 = sum / count as f64;
                *slot = 10.0 * (p2.max(1e-300) / (a * a)).log10();
            }
        }
    }

    // 每带的点间 std（nanstd：只统计有限值）。
    let mut sd = vec![f64::NAN; nbands];
    for (band, slot) in sd.iter_mut().enumerate() {
        let values: Vec<f64> = (0..points)
            .map(|p| lev[p][band])
            .filter(|v| v.is_finite())
            .collect();
        if values.is_empty() {
            continue;
        }
        let mean = values.iter().sum::<f64>() / values.len() as f64;
        let var = values.iter().map(|v| (v - mean) * (v - mean)).sum::<f64>() / values.len() as f64;
        *slot = var.sqrt();
    }

    let all_lev: Vec<f64> = lev
        .iter()
        .flat_map(|row| row.iter().copied())
        .filter(|v| v.is_finite())
        .collect();
    let mean_of = |values: &[f64]| -> f64 {
        if values.is_empty() {
            f64::NAN
        } else {
            values.iter().sum::<f64>() / values.len() as f64
        }
    };
    let gain_off_db = mean_of(&all_lev);
    let rmsdev_db = if all_lev.is_empty() {
        f64::NAN
    } else {
        (all_lev
            .iter()
            .map(|v| (v - gain_off_db) * (v - gain_off_db))
            .sum::<f64>()
            / all_lev.len() as f64)
            .sqrt()
    };
    let level_dev_rms_db = if all_lev.is_empty() {
        f64::NAN
    } else {
        (all_lev.iter().map(|v| v * v).sum::<f64>() / all_lev.len() as f64).sqrt()
    };
    let sd_values: Vec<f64> = sd.iter().copied().filter(|v| v.is_finite()).collect();
    let sd_mean_db = if sd_values.is_empty() {
        f64::NAN
    } else {
        (sd_values.iter().map(|v| v * v).sum::<f64>() / sd_values.len() as f64).sqrt()
    };

    // 复误差：逐带能量平均后再对带做能量平均（与参考实现 summarise 同口径）。
    let mut err_c_per_band_db = vec![f64::NAN; nbands];
    for (band, slot) in err_c_per_band_db.iter_mut().enumerate() {
        let (lo, hi) = (BAND_LO_HZ[band], BAND_HI_HZ[band]);
        let mut sum = 0.0f64;
        let mut count = 0usize;
        for point in 0..points {
            let base = point * bins;
            for (bin, &freq) in f.iter().enumerate().take(bins) {
                if (lo..hi).contains(&freq) {
                    let offset = base + bin;
                    let er = resp_re[offset] - d_re[offset];
                    let ei = resp_im[offset] - d_im[offset];
                    sum += er * er + ei * ei;
                    count += 1;
                }
            }
        }
        if count > 0 {
            let e2 = sum / count as f64;
            *slot = 10.0 * e2.max(1e-300).log10() - 20.0 * a.log10();
        }
    }
    let err_c_db = {
        let powers: Vec<f64> = err_c_per_band_db
            .iter()
            .copied()
            .filter(|v| v.is_finite())
            .map(|v| 10.0f64.powf(v / 10.0))
            .collect();
        if powers.is_empty() {
            f64::NAN
        } else {
            10.0 * (powers.iter().sum::<f64>() / powers.len() as f64).log10()
        }
    };
    let err_c_flat_db = {
        let mut sum = 0.0f64;
        for point in 0..points {
            for bin in 0..bins {
                let offset = point * bins + bin;
                let er = resp_re[offset] - d_re[offset];
                let ei = resp_im[offset] - d_im[offset];
                sum += er * er + ei * ei;
            }
        }
        let mean = sum / (points * bins) as f64;
        10.0 * mean.max(1e-300).log10() - 20.0 * a.log10()
    };

    Summarise {
        lev,
        sd,
        gain_off_db,
        rmsdev_db,
        level_dev_rms_db,
        sd_mean_db,
        err_c_db,
        err_c_flat_db,
        err_c_per_band_db,
    }
}

/// λ 扫描的一行。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LamScanRow {
    /// λ。
    pub lam: f64,
    /// `max|g*mask|` [dB]。
    pub gain_max_db: f64,
    /// 形状误差 [dB]。
    pub rmsdev_db: f64,
    /// 复误差 [dB re A]。
    pub err_c_db: f64,
    /// 空间一致性 [dB]。
    pub sd_mean_db: f64,
}

/// `design()` 的结果。
#[derive(Clone, Debug)]
pub struct DesignResult {
    /// 控制器 `l × nbin` 复数（行优先），带外是 0。
    pub g_re: Vec<f64>,
    /// 虚部。
    pub g_im: Vec<f64>,
    /// 实现出来的 FIR（每通道一段）。
    pub ir: Vec<Vec<f64>>,
    /// 选中的 λ。
    pub lam: f64,
    /// `max|g*mask|` [dB]。
    pub gain_max_db: f64,
    /// 目标幅度 A。
    pub a: f64,
    /// mask（长度 nbin）。
    pub mask: Vec<f64>,
    /// 参与求解的 bin 索引。
    pub idx: Vec<usize>,
    /// 目标 d（行优先 `p × nbin` 复数）。
    pub d_re: Vec<f64>,
    /// 目标 d 虚部。
    pub d_im: Vec<f64>,
    /// 设计点响应实部。
    pub resp_re: Vec<f64>,
    /// 设计点响应虚部。
    pub resp_im: Vec<f64>,
    /// 指标汇总。
    pub summary: Summarise,
    /// FIR 指标。
    pub fir: FirMetrics,
    /// 每通道前振铃。
    pub prering: Vec<PreRinging>,
    /// 正规方程残差（应 ≈1e-15）。
    pub normal_eq_residual: f64,
    /// λ 扫描表。
    pub lam_scan: Vec<LamScanRow>,
    /// nfft。
    pub nfft: usize,
}

/// 逐频点求解 `g = (H^H H + lam*scale*W2)^(-1) H^H d`（V = I）。
///
/// `scale = trace(H^H H)/l` —— 用 H 的平均特征值做相对标度，使 λ 无量纲。
#[allow(clippy::too_many_arguments)]
fn solve_bins(
    plant: &Plant,
    idx: &[usize],
    mask_s: &[f64],
    w2: &[f64],
    lam_rel: f64,
    d_re: &[f64],
    d_im: &[f64],
    g_re: &mut [f64],
    g_im: &mut [f64],
) -> Result<(), String> {
    let l = plant.channels;
    let bins = plant.bins;
    let _ = mask_s;
    for (position, &bin) in idx.iter().enumerate() {
        // S = H^H H (l×l)，b = H^H d (l)。
        let mut s_re = vec![0.0f64; l * l];
        let mut s_im = vec![0.0f64; l * l];
        let mut b_re = vec![0.0f64; l];
        let mut b_im = vec![0.0f64; l];
        for row in 0..l {
            for col in 0..l {
                let mut sr = 0.0f64;
                let mut si = 0.0f64;
                for point in 0..plant.points {
                    let (hr, hi) = plant.at(point, row, bin);
                    let (gr, gi) = plant.at(point, col, bin);
                    // conj(H[row]) * H[col] = (hr - i hi)(gr + i gi)
                    sr += hr * gr + hi * gi;
                    si += hr * gi - hi * gr;
                }
                s_re[row * l + col] = sr;
                s_im[row * l + col] = si;
            }
            let mut br = 0.0f64;
            let mut bi = 0.0f64;
            for point in 0..plant.points {
                let (hr, hi) = plant.at(point, row, bin);
                let offset = point * bins + bin;
                // conj(H[row]) * d = (hr - i hi)(dr + i di)
                br += hr * d_re[offset] + hi * d_im[offset];
                bi += hr * d_im[offset] - hi * d_re[offset];
            }
            b_re[row] = br;
            b_im[row] = bi;
        }
        // scale = trace(S).re / l
        let trace_re: f64 = (0..l).map(|i| s_re[i * l + i]).sum();
        let scale = trace_re / l as f64;
        // 加正则项到对角。
        let reg = lam_rel * scale * w2[position];
        for i in 0..l {
            s_re[i * l + i] += reg;
        }
        match solve_hermitian(l, &s_re, &s_im, &b_re, &b_im) {
            Some((x_re, x_im)) => {
                for i in 0..l {
                    let offset = i * bins + bin;
                    g_re[offset] = x_re[i];
                    g_im[offset] = x_im[i];
                }
            }
            None => {
                return Err(format!(
                    "design: bin {bin} 的正规方程奇异（H 在该频点全零？）"
                ))
            }
        }
    }
    Ok(())
}

/// 把 `g*mask` 送到各测量点上：`resp = H (g . mask)`。
///
/// 为什么乘 mask：解出来的 g 只在分析带内有定义，做成 FIR 之后带外是 0，
/// 所以「实际送出去」的响应必须用 g*mask，而不是 g —— 否则指标比真机乐观。
fn delivered(
    plant: &Plant,
    idx: &[usize],
    mask: &[f64],
    g_re: &[f64],
    g_im: &[f64],
    resp_re: &mut [f64],
    resp_im: &mut [f64],
) {
    let bins = plant.bins;
    resp_re.fill(0.0);
    resp_im.fill(0.0);
    for point in 0..plant.points {
        for (position, &bin) in idx.iter().enumerate() {
            let mut sr = 0.0f64;
            let mut si = 0.0f64;
            for channel in 0..plant.channels {
                let (hr, hi) = plant.at(point, channel, bin);
                let offset = channel * bins + bin;
                let gr = g_re[offset] * mask[position];
                let gi = g_im[offset] * mask[position];
                sr += hr * gr - hi * gi;
                si += hr * gi + hi * gr;
            }
            resp_re[point * bins + bin] = sr;
            resp_im[point * bins + bin] = si;
        }
    }
}

/// `max|g*mask|` [dB]：控制增益统计的峰值（0 dB = g 直接通过）。
fn gain_max_db(plant: &Plant, idx: &[usize], mask: &[f64], g_re: &[f64], g_im: &[f64]) -> f64 {
    let mut peak = 0.0f64;
    for channel in 0..plant.channels {
        for (position, &bin) in idx.iter().enumerate() {
            let offset = channel * plant.bins + bin;
            let magnitude =
                (g_re[offset] * g_re[offset] + g_im[offset] * g_im[offset]).sqrt() * mask[position];
            peak = peak.max(magnitude);
        }
    }
    20.0 * peak.max(1e-30).log10()
}

/// 正规方程残差 `||A g - b|| / ||b||`（自检 / 门禁用，不参与设计）。
#[allow(clippy::too_many_arguments)]
fn normal_residual(
    plant: &Plant,
    idx: &[usize],
    w2: &[f64],
    lam_rel: f64,
    d_re: &[f64],
    d_im: &[f64],
    g_re: &[f64],
    g_im: &[f64],
) -> f64 {
    let l = plant.channels;
    let bins = plant.bins;
    let mut residual = 0.0f64;
    let mut bnorm = 0.0f64;
    for (position, &bin) in idx.iter().enumerate() {
        let mut s_re = vec![0.0f64; l * l];
        let mut s_im = vec![0.0f64; l * l];
        let mut b_re = vec![0.0f64; l];
        let mut b_im = vec![0.0f64; l];
        for row in 0..l {
            for col in 0..l {
                let mut sr = 0.0f64;
                let mut si = 0.0f64;
                for point in 0..plant.points {
                    let (hr, hi) = plant.at(point, row, bin);
                    let (gr, gi) = plant.at(point, col, bin);
                    sr += hr * gr + hi * gi;
                    si += hr * gi - hi * gr;
                }
                s_re[row * l + col] = sr;
                s_im[row * l + col] = si;
            }
            let mut br = 0.0f64;
            let mut bi = 0.0f64;
            for point in 0..plant.points {
                let (hr, hi) = plant.at(point, row, bin);
                let offset = point * bins + bin;
                br += hr * d_re[offset] + hi * d_im[offset];
                bi += hr * d_im[offset] - hi * d_re[offset];
            }
            b_re[row] = br;
            b_im[row] = bi;
            bnorm += br * br + bi * bi;
        }
        let trace_re: f64 = (0..l).map(|i| s_re[i * l + i]).sum();
        let scale = trace_re / l as f64;
        let reg = lam_rel * scale * w2[position];
        for i in 0..l {
            s_re[i * l + i] += reg;
        }
        for row in 0..l {
            let mut ar = 0.0f64;
            let mut ai = 0.0f64;
            for col in 0..l {
                let offset = col * bins + bin;
                ar += s_re[row * l + col] * g_re[offset] - s_im[row * l + col] * g_im[offset];
                ai += s_re[row * l + col] * g_im[offset] + s_im[row * l + col] * g_re[offset];
            }
            let dr = ar - b_re[row];
            let di = ai - b_im[row];
            residual += dr * dr + di * di;
        }
    }
    residual.sqrt() / bnorm.max(1e-30).sqrt()
}

/// `l × 1` MIMO 低频控制器设计（主接口）。
///
/// 返回设计结果；输入非法（形状不符、分析带无交集、正规方程奇异）时返回 `Err`。
pub fn design(plant: &Plant, taps: usize, options: &DesignOptions) -> Result<DesignResult, String> {
    let (p, l, bins) = (plant.points, plant.channels, plant.bins);
    if p == 0 || l == 0 || bins == 0 {
        return Err("design: 空的 plant".to_string());
    }

    let a = options.target_amp.unwrap_or_else(|| plant.target_amp());
    let d0 = options.d0_ms * 1e-3;

    // 目标：每点带自己的传播延迟的脉冲。d_i(f) = A exp(-j2pi f (d0 + Delta_i))。
    let mut d_re = vec![0.0f64; p * bins];
    let mut d_im = vec![0.0f64; p * bins];
    for point in 0..p {
        let delay = d0 + plant.delta_s[point];
        for (bin, &freq) in plant.f.iter().enumerate().take(bins) {
            let phase = -2.0 * std::f64::consts::PI * delay * freq;
            let offset = point * bins + bin;
            d_re[offset] = a * phase.cos();
            d_im[offset] = a * phase.sin();
        }
    }

    // W / 求解域。
    let mask = make_mask(&plant.f);
    let idx: Vec<usize> = (0..bins).filter(|&i| mask[i] > MASK_FLOOR).collect();
    if idx.is_empty() {
        return Err("design: f 与 20-200 Hz 分析带没有交集".to_string());
    }
    let w = match &options.w {
        Some(values) => {
            if values.len() != bins {
                return Err(format!("design: W 长度 {} != nbin {}", values.len(), bins));
            }
            values.clone()
        }
        None => default_w(&plant.f),
    };
    let w2: Vec<f64> = idx.iter().map(|&i| w[i] * w[i]).collect();
    let mask_s: Vec<f64> = idx.iter().map(|&i| mask[i]).collect();

    // λ 扫描 / 单点求解。
    let grid: Vec<f64> = match &options.lam_grid {
        Some(values) => values.clone(),
        None => LAM_GRID.to_vec(),
    };
    let candidates: Vec<f64> = match options.lam {
        Some(value) => vec![value],
        None => grid.clone(),
    };
    let do_scan = options.lam.is_none();

    let mut scan: Vec<LamScanRow> = Vec::new();
    let mut best_g_re = vec![0.0f64; l * bins];
    let mut best_g_im = vec![0.0f64; l * bins];
    let mut best_summary: Option<Summarise> = None;
    let mut best_lam = f64::NAN;
    let mut best_gain = f64::NAN;

    let mut resp_re = vec![0.0f64; p * bins];
    let mut resp_im = vec![0.0f64; p * bins];

    for (index, &lam) in candidates.iter().enumerate() {
        let mut g_re = vec![0.0f64; l * bins];
        let mut g_im = vec![0.0f64; l * bins];
        solve_bins(
            plant, &idx, &mask_s, &w2, lam, &d_re, &d_im, &mut g_re, &mut g_im,
        )?;
        delivered(
            plant,
            &idx,
            &mask_s,
            &g_re,
            &g_im,
            &mut resp_re,
            &mut resp_im,
        );
        let summary = summarise(p, bins, &resp_re, &resp_im, &d_re, &d_im, &plant.f, a);
        let gmax = gain_max_db(plant, &idx, &mask_s, &g_re, &g_im);
        scan.push(LamScanRow {
            lam,
            gain_max_db: gmax,
            rmsdev_db: summary.rmsdev_db,
            err_c_db: summary.err_c_db,
            sd_mean_db: summary.sd_mean_db,
        });
        // 单点求解（lam 给定）时直接采用；扫描时先记下来，最后统一选。
        if !do_scan || index == 0 {
            best_lam = lam;
            best_gain = gmax;
            best_g_re.copy_from_slice(&g_re);
            best_g_im.copy_from_slice(&g_im);
            best_summary = Some(summary);
        }
    }

    if do_scan {
        // 规则：满足增益上限的解里取 err_c 最小；都不满足时取 max|g| 最接近上限的。
        let ok: Vec<&LamScanRow> = scan
            .iter()
            .filter(|row| row.gain_max_db <= options.gain_cap_db)
            .collect();
        let chosen = if let Some(first) = ok.first() {
            ok.iter()
                .copied()
                .fold(*first, |best, row| {
                    if row.err_c_db < best.err_c_db {
                        row
                    } else {
                        best
                    }
                })
                .lam
        } else {
            let first = scan[0];
            scan.iter()
                .copied()
                .fold(first, |best, row| {
                    if (row.gain_max_db - options.gain_cap_db).abs()
                        < (best.gain_max_db - options.gain_cap_db).abs()
                    {
                        row
                    } else {
                        best
                    }
                })
                .lam
        };
        let position = scan
            .iter()
            .position(|row| row.lam == chosen)
            .ok_or_else(|| "design: λ 选择失败".to_string())?;
        // 重新求解选中的 λ（前面扫的时候没留下来）。
        let mut g_re = vec![0.0f64; l * bins];
        let mut g_im = vec![0.0f64; l * bins];
        solve_bins(
            plant, &idx, &mask_s, &w2, chosen, &d_re, &d_im, &mut g_re, &mut g_im,
        )?;
        delivered(
            plant,
            &idx,
            &mask_s,
            &g_re,
            &g_im,
            &mut resp_re,
            &mut resp_im,
        );
        best_lam = chosen;
        best_gain = scan[position].gain_max_db;
        best_g_re.copy_from_slice(&g_re);
        best_g_im.copy_from_slice(&g_im);
        best_summary = Some(summarise(
            p, bins, &resp_re, &resp_im, &d_re, &d_im, &plant.f, a,
        ));

        if options.refine {
            // 在 (选中 λ, 上一个不满足的 λ) 之间二分，把 λ* 精确压到约束边界。
            let previous = scan
                .iter()
                .filter(|row| row.gain_max_db > options.gain_cap_db && row.lam < chosen)
                .map(|row| row.lam)
                .fold(f64::NEG_INFINITY, f64::max);
            if previous.is_finite() {
                let mut lo = chosen;
                let mut hi = previous;
                for _ in 0..25 {
                    let mid = (lo * hi).sqrt(); // λ 是乘性量，用几何中点
                    let mut g_re = vec![0.0f64; l * bins];
                    let mut g_im = vec![0.0f64; l * bins];
                    solve_bins(
                        plant, &idx, &mask_s, &w2, mid, &d_re, &d_im, &mut g_re, &mut g_im,
                    )?;
                    let gmax = gain_max_db(plant, &idx, &mask_s, &g_re, &g_im);
                    if gmax <= options.gain_cap_db {
                        lo = mid;
                    } else {
                        hi = mid;
                    }
                }
                let mut g_re = vec![0.0f64; l * bins];
                let mut g_im = vec![0.0f64; l * bins];
                solve_bins(
                    plant, &idx, &mask_s, &w2, lo, &d_re, &d_im, &mut g_re, &mut g_im,
                )?;
                delivered(
                    plant,
                    &idx,
                    &mask_s,
                    &g_re,
                    &g_im,
                    &mut resp_re,
                    &mut resp_im,
                );
                best_lam = lo;
                best_gain = gain_max_db(plant, &idx, &mask_s, &g_re, &g_im);
                best_g_re.copy_from_slice(&g_re);
                best_g_im.copy_from_slice(&g_im);
                best_summary = Some(summarise(
                    p, bins, &resp_re, &resp_im, &d_re, &d_im, &plant.f, a,
                ));
            }
        }
    }

    let summary = best_summary.ok_or_else(|| "design: 没有解出任何 λ".to_string())?;

    // FIR。
    let (ir, nfft, _bins_used) =
        ir_from_g(l, &best_g_re, &best_g_im, &plant.f, &mask_s, options.fs)?;
    let ir: Vec<Vec<f64>> = ir
        .into_iter()
        .map(|row| row.into_iter().take(taps).collect())
        .collect();
    // 折叠 / 抽头统计要用完整的循环 IR，不是截断后的。
    let full = ir_from_g(l, &best_g_re, &best_g_im, &plant.f, &mask_s, options.fs)?.0;
    let fm = fir_metrics(&full, options.fs, taps, options.fold_ms, 400.0);
    let pr: Vec<PreRinging> = ir
        .iter()
        .map(|row| pre_ringing(row, options.fs, (0.0, 0.120)))
        .collect();
    let residual = normal_residual(
        plant, &idx, &w2, best_lam, &d_re, &d_im, &best_g_re, &best_g_im,
    );

    Ok(DesignResult {
        g_re: best_g_re,
        g_im: best_g_im,
        ir,
        lam: best_lam,
        gain_max_db: best_gain,
        a,
        mask,
        idx,
        d_re,
        d_im,
        resp_re,
        resp_im,
        summary,
        fir: fm,
        prering: pr,
        normal_eq_residual: residual,
        lam_scan: scan,
        nfft,
    })
}

/// 在**任意**评估点上算指标（评估点不必参与过设计）。
///
/// `target_amp` 必须是**设计时**的 A（必须传同一个，否则「电平偏差」里会混进
/// 目标口径的差异，不是控制的好坏）。
pub fn evaluate(
    plant: &Plant,
    g_re: &[f64],
    g_im: &[f64],
    d0_ms: f64,
    target_amp: f64,
) -> Result<Summarise, String> {
    let (p, l, bins) = (plant.points, plant.channels, plant.bins);
    if g_re.len() != l * bins || g_im.len() != l * bins {
        return Err(format!(
            "evaluate: g 长度 {}x{} 与缓冲区 {} / {} 不符",
            l,
            bins,
            g_re.len(),
            g_im.len()
        ));
    }
    let mask = make_mask(&plant.f);
    let idx: Vec<usize> = (0..bins).filter(|&i| mask[i] > MASK_FLOOR).collect();
    let mask_s: Vec<f64> = idx.iter().map(|&i| mask[i]).collect();
    let d0 = d0_ms * 1e-3;
    let mut d_re = vec![0.0f64; p * bins];
    let mut d_im = vec![0.0f64; p * bins];
    for point in 0..p {
        let delay = d0 + plant.delta_s[point];
        for (bin, &freq) in plant.f.iter().enumerate().take(bins) {
            let phase = -2.0 * std::f64::consts::PI * delay * freq;
            let offset = point * bins + bin;
            d_re[offset] = target_amp * phase.cos();
            d_im[offset] = target_amp * phase.sin();
        }
    }
    let mut resp_re = vec![0.0f64; p * bins];
    let mut resp_im = vec![0.0f64; p * bins];
    delivered(plant, &idx, &mask_s, g_re, g_im, &mut resp_re, &mut resp_im);
    Ok(summarise(
        p, bins, &resp_re, &resp_im, &d_re, &d_im, &plant.f, target_amp,
    ))
}

/// `d0` 扫描的一行：给定 d0 与 FIR 长度后的折叠能量比、抽头数、前振铃。
#[derive(Clone, Debug, PartialEq)]
pub struct DelayBudgetRow {
    /// 建模延迟 [ms]。
    pub d0_ms: f64,
    /// 使用的 λ。
    pub lam: f64,
    /// `max|g|` [dB]。
    pub gain_max_db: f64,
    /// 折叠能量比的最小值。
    pub fold_frac_min: f64,
    /// 折叠能量比的最大值。
    pub fold_frac_max: f64,
    /// 99.9% 能量抽头数的最小值。
    pub taps_99_9_min: usize,
    /// 99.9% 能量抽头数的最大值。
    pub taps_99_9_max: usize,
    /// 截断损失的最大值。
    pub trunc_energy_lost_max: f64,
    /// 峰前 10 ms 电平的最小值（没有有效读数时为 None）。
    pub pre10_min_db: Option<f64>,
    /// 峰前 10 ms 电平的最大值。
    pub pre10_max_db: Option<f64>,
    /// 峰前 20 ms 电平的最小值。
    pub pre20_min_db: Option<f64>,
    /// 峰前 20 ms 电平的最大值。
    pub pre20_max_db: Option<f64>,
    /// 峰前 10 ms 读到的通道数。
    pub n_pre10_valid: usize,
    /// 峰前 20 ms 读到的通道数。
    pub n_pre20_valid: usize,
    /// 通道数。
    pub n_channels: usize,
    /// 峰值位置最小值 [ms]。
    pub peak_ms_min: f64,
    /// 峰值位置最大值 [ms]。
    pub peak_ms_max: f64,
    /// 形状误差 [dB]。
    pub rmsdev_db: f64,
    /// 复误差 [dB re A]。
    pub err_c_db: f64,
}

/// `d0` 扫描：给定 d0 与 FIR 长度，报折叠能量比、99.9% 能量抽头数、预振铃读数。
///
/// `d0` 太小，20 Hz 下限要求的 ≈50 ms 对称拖尾就装不进去，
/// t<0 的能量被迫折到缓冲末尾（不可因果）—— 这张表就是回答「要多长才够」。
pub fn delay_budget(
    plant: &Plant,
    d0_list_ms: &[f64],
    taps: usize,
    options: &DesignOptions,
) -> Result<Vec<DelayBudgetRow>, String> {
    let mut rows = Vec::with_capacity(d0_list_ms.len());
    for &d0 in d0_list_ms {
        let mut units = options.clone();
        units.d0_ms = d0;
        let r = design(plant, taps, &units)?;
        let fold_min = r
            .fir
            .fold_frac
            .iter()
            .copied()
            .fold(f64::INFINITY, f64::min);
        let fold_max = r
            .fir
            .fold_frac
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        let taps_min = *r.fir.taps_99_9.iter().min().unwrap_or(&0);
        let taps_max = *r.fir.taps_99_9.iter().max().unwrap_or(&0);
        let trunc_max = r
            .fir
            .trunc_energy_lost_frac
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        let pre10: Vec<f64> = r
            .prering
            .iter()
            .map(|v| v.pre10_db)
            .filter(|v| v.is_finite())
            .collect();
        let pre20: Vec<f64> = r
            .prering
            .iter()
            .map(|v| v.pre20_db)
            .filter(|v| v.is_finite())
            .collect();
        let peak_min = r
            .prering
            .iter()
            .map(|v| v.peak_ms)
            .fold(f64::INFINITY, f64::min);
        let peak_max = r
            .prering
            .iter()
            .map(|v| v.peak_ms)
            .fold(f64::NEG_INFINITY, f64::max);
        rows.push(DelayBudgetRow {
            d0_ms: d0,
            lam: r.lam,
            gain_max_db: r.gain_max_db,
            fold_frac_min: fold_min,
            fold_frac_max: fold_max,
            taps_99_9_min: taps_min,
            taps_99_9_max: taps_max,
            trunc_energy_lost_max: trunc_max,
            pre10_min_db: pre10.iter().copied().reduce(f64::min),
            pre10_max_db: pre10.iter().copied().reduce(f64::max),
            pre20_min_db: pre20.iter().copied().reduce(f64::min),
            pre20_max_db: pre20.iter().copied().reduce(f64::max),
            n_pre10_valid: pre10.len(),
            n_pre20_valid: pre20.len(),
            n_channels: r.prering.len(),
            peak_ms_min: peak_min,
            peak_ms_max: peak_max,
            rmsdev_db: r.summary.rmsdev_db,
            err_c_db: r.summary.err_c_db,
        });
    }
    Ok(rows)
}

/// 留出点协议的一行。
#[derive(Clone, Debug, PartialEq)]
pub struct ProtocolRow {
    /// 集合名字（"design" 或评估集名）。
    pub name: String,
    /// 点数。
    pub n_points: usize,
    /// 该集合的点索引（若来自同一个 plant）。
    pub indices: Option<Vec<usize>>,
    /// 形状误差 [dB]。
    pub rmsdev_db: f64,
    /// 电平偏差 [dB]。
    pub level_dev_rms_db: f64,
    /// 空间 std 均值 [dB]。
    pub sd_mean_db: f64,
    /// 复误差 [dB re A]。
    pub err_c_db: f64,
}

/// 留出点协议的结果。
#[derive(Clone, Debug)]
pub struct ProtocolResult {
    /// 各行。
    pub rows: Vec<ProtocolRow>,
    /// 选中的 λ。
    pub lam: f64,
    /// `max|g|` [dB]。
    pub gain_max_db: f64,
    /// 目标幅度 A。
    pub a: f64,
}

/// 任意「设计点集合 × 评估点集合」组合。
///
/// `design_set` 是进入求解的点索引；`eval_sets` 是 `(名字, 索引列表)`，
/// 稀疏子集从同一个 plant 里挑行。`target_amp = None` 时用**全部点**算 A
/// （不是只用于设计的子集，否则「电平偏差」会混进目标口径差异）。
pub fn run_protocol(
    plant: &Plant,
    design_set: &[usize],
    eval_sets: &[(String, Vec<usize>)],
    taps: usize,
    options: &DesignOptions,
) -> Result<ProtocolResult, String> {
    let a = options.target_amp.unwrap_or_else(|| plant.target_amp());
    let subset = subset_plant(plant, design_set)?;
    let mut opts = options.clone();
    opts.target_amp = Some(a);
    let r = design(&subset, taps, &opts)?;

    let mut rows = Vec::new();
    let e = evaluate(&subset, &r.g_re, &r.g_im, options.d0_ms, a)?;
    rows.push(ProtocolRow {
        name: "design".to_string(),
        n_points: design_set.len(),
        indices: Some(design_set.to_vec()),
        rmsdev_db: e.rmsdev_db,
        level_dev_rms_db: e.level_dev_rms_db,
        sd_mean_db: e.sd_mean_db,
        err_c_db: e.err_c_db,
    });
    for (name, indices) in eval_sets {
        let one = subset_plant(plant, indices)?;
        let e = evaluate(&one, &r.g_re, &r.g_im, options.d0_ms, a)?;
        rows.push(ProtocolRow {
            name: name.clone(),
            n_points: indices.len(),
            indices: Some(indices.clone()),
            rmsdev_db: e.rmsdev_db,
            level_dev_rms_db: e.level_dev_rms_db,
            sd_mean_db: e.sd_mean_db,
            err_c_db: e.err_c_db,
        });
    }
    Ok(ProtocolResult {
        rows,
        lam: r.lam,
        gain_max_db: r.gain_max_db,
        a,
    })
}

/// 按行索引挑子集，保留通道数与频点数。
fn subset_plant(plant: &Plant, indices: &[usize]) -> Result<Plant, String> {
    let (l, bins) = (plant.channels, plant.bins);
    let mut re = Vec::with_capacity(indices.len() * l * bins);
    let mut im = Vec::with_capacity(indices.len() * l * bins);
    let mut delta = Vec::with_capacity(indices.len());
    for &point in indices {
        if point >= plant.points {
            return Err(format!("subset_plant: 点索引 {point} 越界"));
        }
        let base = point * l * bins;
        re.extend_from_slice(&plant.re[base..base + l * bins]);
        im.extend_from_slice(&plant.im[base..base + l * bins]);
        delta.push(plant.delta_s[point]);
    }
    Plant::new(indices.len(), l, bins, re, im, plant.f.clone(), delta)
}
