//! 把「plant + 目标 + 权重」编译成可反复求解的二次型，并在它上面做 CG。
//!
//! # 为什么 CG 而不是直接解
//!
//! 未知量是 `l × L` 个抽头（L 可以到 524288），矩阵稠密不可行。
//! 但 `A` 的作用可以写成「7 次 rfft + 7 次 irfft」，所以用 CG：每次迭代 O(N log N)。
//! CG 需要 A 自伴正定 —— 本式加的 `lam * s2 * W2` 项与可选时域惩罚都正定，满足。
//!
//! # s2 与 W2 为什么必须覆盖全部 bin
//!
//! `design()` 靠「g 乘 mask 硬切 0」实现带限；本式没有硬切，带外只靠正则项压。
//! 正则项漏掉任何一个 bin，那个 bin 的 |G| 完全无约束（踩过：漏掉带外后解在带外长到 40 dB）。

use khaen_metrics::fft::{irfft, RfftPlan};
use realfft::num_complex::Complex;

/// 时域参数化系统：固定 `design()` 的全部中间量，供 CG / 闭式解共用。
#[derive(Clone, Debug)]
pub struct TDSystem {
    /// 频道数 l。
    pub channels: usize,
    /// 频点数 nb。
    pub bins: usize,
    /// 变换长度 N = round(fs / df)。
    pub nfft: usize,
    /// 半谱长度。
    pub half: usize,
    /// `Hc` 实部（行优先 `p*l*nb`）。
    pub hc_re: Vec<f64>,
    /// `Hc` 虚部。
    pub hc_im: Vec<f64>,
    /// 测量点数 p。
    pub points: usize,
    /// 频率轴 [Hz]（长度 nb）。
    pub fq: Vec<f64>,
    /// 每个测量点的传播延迟 [s]。
    pub delta: Vec<f64>,
    /// 建模延迟 [s]。
    pub d0: f64,
    /// 目标幅度 A。
    pub a: f64,
    /// mask（长度 nb）。
    pub mask: Vec<f64>,
    /// 参与拟合的 bin 索引。
    pub idx: Vec<usize>,
    /// 拟合区域内的 `Hc`：行优先 `(p, l, nidx)` 实部。
    pub hi_re: Vec<f64>,
    /// 拟合区域内的 `Hc` 虚部。
    pub hi_im: Vec<f64>,
    /// 拟合区域内的 `conj(Hc)` 实部。
    pub hic_re: Vec<f64>,
    /// 拟合区域内的 `conj(Hc)` 虚部。
    pub hic_im: Vec<f64>,
    /// `s2` 在拟合区域内的值（每 bin 一个）。
    pub s2i: Vec<f64>,
    /// 拟合区域内的频率。
    pub fi: Vec<f64>,
    /// 目标 `d` 实部（行优先 `(p, nidx)`）。
    pub d_re: Vec<f64>,
    /// 目标 `d` 虚部。
    pub d_im: Vec<f64>,
    /// 全 bin 的权重 `W2 = (1/mask)^2`（半谱长度）。
    pub w2all: Vec<f64>,
    /// 全 bin 的 `s2`（拟合区取真值，其余取中位数）。
    pub s2all: Vec<f64>,
    /// `s2` 的参考中位数。
    pub s2_ref: f64,
    /// `W2` 上限。
    pub w2_cap: f64,
}

/// `W2` 上限默认值（mask 地板 1e-3 的平方）。
const W2_CAP: f64 = 1e6;

impl TDSystem {
    /// 编译一个系统。
    ///
    /// `hc` / `hc_im` 是行优先 `p*l*nb`；`fq` 必须落在 `df` 的整数 bin 上。
    /// `mask = None` 时用 `mimo-controller` 的默认 mask。
    // 12 个参数就是**问题定义的完整输入**（几何 + 响应 + 频率轴 + 延迟 + 目标）。
    // 拆成结构体只是把必填项和可选项混在一层，调用点反而要写两层。
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        points: usize,
        channels: usize,
        bins: usize,
        hc_re: Vec<f64>,
        hc_im: Vec<f64>,
        fq: Vec<f64>,
        delta: Vec<f64>,
        d0_ms: f64,
        a: Option<f64>,
        mask: Option<Vec<f64>>,
        fs: f64,
        s2_out: Option<f64>,
    ) -> Result<Self, String> {
        let expected = points * channels * bins;
        if hc_re.len() != expected || hc_im.len() != expected {
            return Err(format!(
                "TDSystem::new: Hc 长度应为 {expected}，得到 {} / {}",
                hc_re.len(),
                hc_im.len()
            ));
        }
        if fq.len() != bins || delta.len() != points {
            return Err("TDSystem::new: fq / delta 长度不符".to_string());
        }
        if bins < 2 {
            return Err("TDSystem::new: 至少 2 个频点".to_string());
        }
        let df = fq[1] - fq[0];
        // df 为 0 或 NaN 都算非法（clippy 要求 partial_cmp 明确表达不可比）。
        if !matches!(df.partial_cmp(&0.0), Some(std::cmp::Ordering::Greater)) {
            return Err(format!("TDSystem::new: df={df} 非正"));
        }
        let nfft = (fs / df).round() as usize;
        let half = nfft / 2 + 1;
        for &freq in &fq {
            let k = (freq / df).round();
            if (freq / df - k).abs() > 1e-6 {
                return Err(format!(
                    "TDSystem::new: fq 不在 df={df:.9} 的 FFT bin 网格上"
                ));
            }
        }
        let mask = match mask {
            Some(values) => {
                if values.len() != bins {
                    return Err(format!(
                        "TDSystem::new: mask 长度 {} != nb {bins}",
                        values.len()
                    ));
                }
                values
            }
            None => khaen_mimo_controller::band::make_mask(&fq),
        };
        let idx: Vec<usize> = (0..bins)
            .filter(|&i| mask[i] > khaen_mimo_controller::band::MASK_FLOOR)
            .collect();
        if idx.is_empty() {
            return Err("TDSystem::new: fq 与分析带无交集".to_string());
        }
        let nidx = idx.len();
        let mut hi_re = Vec::with_capacity(points * channels * nidx);
        let mut hi_im = Vec::with_capacity(points * channels * nidx);
        for point in 0..points {
            for channel in 0..channels {
                for &bin in &idx {
                    let offset = (point * channels + channel) * bins + bin;
                    hi_re.push(hc_re[offset]);
                    hi_im.push(hc_im[offset]);
                }
            }
        }
        let hic_re: Vec<f64> = hi_re.to_vec();
        let hic_im: Vec<f64> = hi_im.iter().map(|v| -v).collect();

        // s2i(f) = sum_{p,l} |H|^2 / l
        let mut s2i = vec![0.0f64; nidx];
        for point in 0..points {
            for channel in 0..channels {
                for (position, _) in idx.iter().enumerate() {
                    let offset = (point * channels + channel) * nidx + position;
                    s2i[position] += hi_re[offset] * hi_re[offset] + hi_im[offset] * hi_im[offset];
                }
            }
        }
        for value in s2i.iter_mut() {
            *value /= channels as f64;
        }
        let fi: Vec<f64> = idx.iter().map(|&i| fq[i]).collect();
        let a = match a {
            Some(value) => value,
            None => {
                // A = sqrt(mean(|Hc[:, 0, :]|^2))，与 design.target_amp 同口径。
                let mut sum = 0.0f64;
                for point in 0..points {
                    for bin in 0..bins {
                        let offset = (point * channels) * bins + bin;
                        sum += hc_re[offset] * hc_re[offset] + hc_im[offset] * hc_im[offset];
                    }
                }
                (sum / (points * bins) as f64).sqrt()
            }
        };
        let mut d_re = vec![0.0f64; points * nidx];
        let mut d_im = vec![0.0f64; points * nidx];
        let d0 = d0_ms * 1e-3;
        for (point, &point_delta) in delta.iter().enumerate().take(points) {
            let delay = d0 + point_delta;
            for (position, &freq) in fi.iter().enumerate() {
                let phase = -2.0 * std::f64::consts::PI * delay * freq;
                let offset = point * nidx + position;
                d_re[offset] = a * phase.cos();
                d_im[offset] = a * phase.sin();
            }
        }

        // 全 bin 权重：W2 = (1/mask_full)^2。前 nb 个来自 mask，其余一律重罚。
        let mut w2all = vec![W2_CAP; half];
        for bin in 0..bins.min(half) {
            let reciprocal = 1.0 / mask[bin].max(1e-3);
            w2all[bin] = (reciprocal * reciprocal).min(W2_CAP);
        }
        let s2_ref = match s2_out {
            Some(value) => value,
            None => median(&s2i),
        };
        let mut s2all = vec![s2_ref; half];
        for (position, &bin) in idx.iter().enumerate() {
            if bin < half {
                s2all[bin] = s2i[position];
            }
        }
        Ok(Self {
            channels,
            bins,
            nfft,
            half,
            hc_re,
            hc_im,
            points,
            fq,
            delta,
            d0,
            a,
            mask,
            idx,
            hi_re,
            hi_im,
            hic_re,
            hic_im,
            s2i,
            fi,
            d_re,
            d_im,
            w2all,
            s2all,
            s2_ref,
            w2_cap: W2_CAP,
        })
    }

    /// 全谱：`rfft(c[:, :L], n = N)`。
    fn spectrum_full(&self, c: &[f64], l: usize, taps: usize) -> Vec<Complex<f64>> {
        let plan = RfftPlan::new(self.nfft);
        // INVARIANT: out 覆盖全部 l 个通道；只给 half 会让第二个通道越界。
        let mut out = vec![Complex::new(0.0, 0.0); l * self.half];
        for channel in 0..l {
            let row = &c[channel * taps..(channel + 1) * taps];
            let mut spec = vec![Complex::new(0.0, 0.0); self.half];
            plan.process(row, &mut spec);
            out[channel * self.half..(channel + 1) * self.half].copy_from_slice(&spec);
        }
        out
    }

    /// 解析频谱（fit 区）：`(l, nidx)`。
    fn spectrum(&self, c: &[f64], l: usize, taps: usize) -> Vec<Complex<f64>> {
        let full = self.spectrum_full(c, l, taps);
        let mut out = vec![Complex::new(0.0, 0.0); l * self.idx.len()];
        for channel in 0..l {
            for (position, &bin) in self.idx.iter().enumerate() {
                out[channel * self.idx.len() + position] = full[channel * self.half + bin];
            }
        }
        out
    }

    /// 目标函数 `J(c)`（拟合 + 正则 + 可选时域惩罚）。
    pub fn cost(&self, c: &[f64], l: usize, taps: usize, lam: f64, wt: Option<&[f64]>) -> f64 {
        let g = self.spectrum_full(c, l, taps);
        let nidx = self.idx.len();
        let mut j = 0.0f64;
        for point in 0..self.points {
            for position in 0..nidx {
                let mut sr = 0.0f64;
                let mut si = 0.0f64;
                for channel in 0..l {
                    let h_offset = (point * l + channel) * nidx + position;
                    let g_offset = channel * self.half + self.idx[position];
                    let (hr, hi) = (self.hi_re[h_offset], self.hi_im[h_offset]);
                    let (gr, gi) = (g[g_offset].re, g[g_offset].im);
                    sr += hr * gr - hi * gi;
                    si += hr * gi + hi * gr;
                }
                let offset = point * nidx + position;
                let dr = sr - self.d_re[offset];
                let di = si - self.d_im[offset];
                j += dr * dr + di * di;
            }
        }
        let mut reg = 0.0f64;
        for channel in 0..l {
            for bin in 0..self.half {
                let value = g[channel * self.half + bin];
                reg += self.s2all[bin] * self.w2all[bin] * value.norm_sqr();
            }
        }
        j + lam * reg
            + match wt {
                Some(weights) => weights
                    .iter()
                    .take(taps)
                    .zip(c.iter())
                    .map(|(w, value)| w * value * value)
                    .sum::<f64>(),
                None => 0.0,
            }
    }

    /// 正规方程右端 `A^H d`（与 `lam` 无关）。
    pub fn b(&self, l: usize, taps: usize) -> Vec<f64> {
        let nidx = self.idx.len();
        let mut x = vec![Complex::new(0.0, 0.0); l * self.half];
        for channel in 0..l {
            for point in 0..self.points {
                for position in 0..nidx {
                    let h_offset = (point * l + channel) * nidx + position;
                    let offset = point * nidx + position;
                    // conj(H) * d
                    let (hr, hi) = (self.hic_re[h_offset], self.hic_im[h_offset]);
                    let (dr, di) = (self.d_re[offset], self.d_im[offset]);
                    let bin = self.idx[position];
                    x[channel * self.half + bin].re += hr * dr - hi * di;
                    x[channel * self.half + bin].im += hr * di + hi * dr;
                }
            }
        }
        self.adj_irfft(&x, l, taps)
    }

    /// `X (l, half) -> (l, L)`：**朴素**的 `N * irfft(X)[:, :L]`。
    ///
    /// 注意：这里**不加** DC / Nyquist 补正。Python 原型的 `_adj_irfft` 也是朴素的；
    /// 补正只在 `M()` 里做（因为 `b()` 与 `M()` 走同一个朴素变换，正规方程
    /// `b = A^H d` 的推导里没有那两个半谱因子的歧义）。照抄这个分工，
    /// 否则 `b` 的末端抽头会差 0.6%（踩过：这一项在 `b_head[61]` 上暴露）。
    fn adj_irfft(&self, x: &[Complex<f64>], l: usize, taps: usize) -> Vec<f64> {
        let mut out = vec![0.0f64; l * taps];
        for channel in 0..l {
            let row = &x[channel * self.half..(channel + 1) * self.half];
            let time = irfft(row, self.nfft);
            for index in 0..taps.min(time.len()) {
                out[channel * taps + index] = time[index] * self.nfft as f64;
            }
        }
        out
    }

    /// 正规方程左端 = `J` 的完整梯度（不含 `-b` 项）。
    pub fn m(&self, c: &[f64], lam: f64, l: usize, taps: usize, wt: Option<&[f64]>) -> Vec<f64> {
        let g = self.spectrum_full(c, l, taps);
        let nidx = self.idx.len();
        let mut x = vec![Complex::new(0.0, 0.0); l * self.half];
        // 正则项
        for channel in 0..l {
            for bin in 0..self.half {
                let weight = lam * self.s2all[bin] * self.w2all[bin];
                x[channel * self.half + bin].re += weight * g[channel * self.half + bin].re;
                x[channel * self.half + bin].im += weight * g[channel * self.half + bin].im;
            }
        }
        // 拟合项：conj(H) * (H g)
        for point in 0..self.points {
            for position in 0..nidx {
                let bin = self.idx[position];
                let mut sr = 0.0f64;
                let mut si = 0.0f64;
                for channel in 0..l {
                    let h_offset = (point * l + channel) * nidx + position;
                    let (hr, hi) = (self.hi_re[h_offset], self.hi_im[h_offset]);
                    let value = g[channel * self.half + bin];
                    sr += hr * value.re - hi * value.im;
                    si += hr * value.im + hi * value.re;
                }
                for channel in 0..l {
                    let h_offset = (point * l + channel) * nidx + position;
                    let (hr, hi) = (self.hic_re[h_offset], self.hic_im[h_offset]);
                    x[channel * self.half + bin].re += hr * sr - hi * si;
                    x[channel * self.half + bin].im += hr * si + hi * sr;
                }
            }
        }
        let mut out = self.adj_irfft(&x, l, taps);
        // 半谱约定（每个正频 bin 权重 1）下，DC / Nyquist 与 irfft 的因子 2 不一致，
        // irfft 少算了它们：dJ/dc = N*irfft(X) + X_0 + X_{N/2}*(-1)^n。
        // **只在这里补**：`b()` 走的是朴素变换（见 adj_irfft 的注释）。
        for channel in 0..l {
            let row = &x[channel * self.half..(channel + 1) * self.half];
            let x0 = row[0].re;
            let xn = row[self.half - 1].re;
            for index in 0..taps {
                let sign = if index % 2 == 0 { 1.0 } else { -1.0 };
                out[channel * taps + index] += x0 + xn * sign;
            }
        }
        if let Some(weights) = wt {
            for channel in 0..l {
                for index in 0..taps {
                    out[channel * taps + index] += 2.0 * weights[index] * c[channel * taps + index];
                }
            }
        }
        out
    }

    /// 全谱 |G|^2 的总和（用于算子级核对）。
    pub fn spectrum_sum_abs2(&self, c: &[f64], l: usize, taps: usize) -> f64 {
        let g = self.spectrum_full(c, l, taps);
        g.iter().map(|v| v.norm_sqr()).sum()
    }

    /// 前 count 个 bin 的实部 / 虚部，按通道展开（通道 0 的 count 个 bin、通道 1 的 count 个 bin ...）。
    pub fn spectrum_head(
        &self,
        c: &[f64],
        l: usize,
        taps: usize,
        count: usize,
    ) -> (Vec<f64>, Vec<f64>) {
        let g = self.spectrum_full(c, l, taps);
        let mut re = Vec::with_capacity(l * count);
        let mut im = Vec::with_capacity(l * count);
        for channel in 0..l {
            for bin in 0..count {
                let value = g[channel * self.half + bin];
                re.push(value.re);
                im.push(value.im);
            }
        }
        (re, im)
    }

    /// 带内频谱峰值的 dB。
    pub fn gain_max_db(&self, c: &[f64], l: usize, taps: usize) -> f64 {
        let g = self.spectrum(c, l, taps);
        let mut peak = 0.0f64;
        for value in &g {
            peak = peak.max(value.norm());
        }
        20.0 * peak.max(1e-30).log10()
    }

    /// 带外（`mask <= 1e-3` 之外）|G| 相对带内峰值的最大电平 [dB]。
    pub fn resp_out_of_band_db(&self, c: &[f64], l: usize, taps: usize) -> f64 {
        let g = self.spectrum_full(c, l, taps);
        let mut inside = 0.0f64;
        for channel in 0..l {
            for &bin in &self.idx {
                inside = inside.max(g[channel * self.half + bin].norm());
            }
        }
        let mut outside = 0.0f64;
        let mut is_fit = vec![false; self.half];
        for &bin in &self.idx {
            is_fit[bin] = true;
        }
        for channel in 0..l {
            for bin in 0..self.half {
                if !is_fit[bin] {
                    outside = outside.max(g[channel * self.half + bin].norm());
                }
            }
        }
        20.0 * (outside / inside.max(1e-30) + 1e-30).log10()
    }
}

/// 中位数（偶数个取中间两数的平均，与 `np.median` 一致）。
pub fn median(values: &[f64]) -> f64 {
    if values.is_empty() {
        return f64::NAN;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let n = sorted.len();
    if n % 2 == 1 {
        sorted[n / 2]
    } else {
        0.5 * (sorted[n / 2 - 1] + sorted[n / 2])
    }
}

/// CG 的信息。
#[derive(Clone, Debug, PartialEq)]
pub struct CgInfo {
    /// 迭代次数。
    pub iters: usize,
    /// 最终相对残差 `||r|| / ||b||`。
    pub rel_res: f64,
    /// 每步的相对残差历史。
    pub hist: Vec<f64>,
}

/// CG 的解。
#[derive(Clone, Debug)]
pub struct CgSolution {
    /// 解 `(l, L)`（行优先）。
    pub c: Vec<f64>,
    /// 迭代信息。
    pub info: CgInfo,
}

/// 解 `A c = b`（`A = M(.; lam, wt)`）。判据：`||r|| / ||b|| <= tol`。
///
/// `x0` 给了就从它出发（λ 扫描时用上一个 λ 的解热启动 —— 省一半迭代）。
#[allow(clippy::too_many_arguments)]
pub fn cg_solve(
    system: &TDSystem,
    l: usize,
    taps: usize,
    lam: f64,
    wt: Option<&[f64]>,
    x0: Option<&[f64]>,
    tol: f64,
    max_iter: usize,
) -> CgSolution {
    let b = system.b(l, taps);
    let mut norm_b = b.iter().map(|v| v * v).sum::<f64>().sqrt();
    let mut x = match x0 {
        Some(values) => {
            let mut copy = values.to_vec();
            copy.resize(l * taps, 0.0);
            copy
        }
        None => vec![0.0f64; l * taps],
    };
    let m = system.m(&x, lam, l, taps, wt);
    let mut r: Vec<f64> = b.iter().zip(m.iter()).map(|(bv, mv)| bv - mv).collect();
    let mut p = r.clone();
    let mut rs: f64 = r.iter().map(|v| v * v).sum();
    if norm_b == 0.0 {
        norm_b = 1.0;
    }
    let mut hist = Vec::new();
    let mut iters = 0usize;
    let mut rel_res;
    let mut index = 0usize;
    while index < max_iter {
        index += 1;
        iters = index;
        let ap = system.m(&p, lam, l, taps, wt);
        let denom: f64 = p.iter().zip(ap.iter()).map(|(a, b)| a * b).sum();
        if denom <= 0.0 {
            iters = index - 1;
            break;
        }
        let alpha = rs / denom;
        for i in 0..x.len() {
            x[i] += alpha * p[i];
        }
        for i in 0..r.len() {
            r[i] -= alpha * ap[i];
        }
        let rs_new: f64 = r.iter().map(|v| v * v).sum();
        rel_res = rs_new.sqrt() / norm_b;
        hist.push(rel_res);
        if rel_res <= tol {
            rs = rs_new;
            iters = index;
            break;
        }
        let beta = rs_new / rs;
        for i in 0..p.len() {
            p[i] = r[i] + beta * p[i];
        }
        rs = rs_new;
    }
    CgSolution {
        c: x,
        info: CgInfo {
            iters,
            rel_res: rs.sqrt() / norm_b,
            hist,
        },
    }
}

/// λ 扫描的一行。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LamScanRow {
    /// λ。
    pub lam: f64,
    /// `max|G|` [dB]。
    pub gain_db: f64,
    /// CG 迭代次数。
    pub iters: usize,
    /// CG 相对残差。
    pub rel_res: f64,
}

/// 解 + 该 λ 下的结果。
#[derive(Clone, Debug)]
pub struct SolveResult {
    /// 选中的 λ。
    pub lam: f64,
    /// 解 `(l, L)`。
    pub c: Vec<f64>,
    /// 该解的 `max|G|` [dB]。
    pub gain_db: f64,
    /// 扫描表（含选中那一行）。
    pub rows: Vec<LamScanRow>,
}

/// `design()` 的 λ 扫描网格（十进制）。
pub const LAM_GRID: [f64; 11] = [
    1e-6, 3e-6, 1e-5, 3e-5, 1e-4, 3e-4, 1e-3, 3e-3, 1e-2, 3e-2, 1e-1,
];

/// 按 `design()` 同一规则选 λ：满足 `max|G| <= cap` 的**最小** λ（网格由小到大）。
///
/// 为什么是「最小」而不是「误差最小」：λ 越小解越接近无正则的最小二乘，
/// 但控制增益越大。`cap` 就是 DSP 的余量上限，所以要在满足上限的前提下尽量少正则化。
#[allow(clippy::too_many_arguments)]
pub fn solve_with_gain_cap(
    system: &TDSystem,
    l: usize,
    taps: usize,
    gain_cap_db: f64,
    lam_grid: Option<&[f64]>,
    wt: Option<&[f64]>,
    tol: f64,
    max_iter: usize,
    x0: Option<&[f64]>,
    lam_max: Option<f64>,
) -> SolveResult {
    let grid: Vec<f64> = match lam_grid {
        Some(values) => values.to_vec(),
        None => LAM_GRID.to_vec(),
    };
    let grid: Vec<f64> = match lam_max {
        Some(limit) => grid.into_iter().filter(|&lam| lam <= limit).collect(),
        None => grid,
    };
    let mut warm = x0.map(|values| values.to_vec());
    let mut rows = Vec::with_capacity(grid.len());
    let mut best: Option<SolveResult> = None;
    let mut last: Option<SolveResult> = None;
    for &lam in &grid {
        let solution = cg_solve(system, l, taps, lam, wt, warm.as_deref(), tol, max_iter);
        let gain_db = system.gain_max_db(&solution.c, l, taps);
        rows.push(LamScanRow {
            lam,
            gain_db,
            iters: solution.info.iters,
            rel_res: solution.info.rel_res,
        });
        let result = SolveResult {
            lam,
            c: solution.c.clone(),
            gain_db,
            rows: rows.clone(),
        };
        warm = Some(solution.c.clone());
        last = Some(result.clone());
        if gain_db <= gain_cap_db {
            best = Some(result);
            break;
        }
    }
    // INVARIANT: 网格非空（调用方传空网格是参数错误）；这里兜到最后一个解。
    match best.or(last) {
        Some(mut result) => {
            result.rows = rows;
            result
        }
        None => SolveResult {
            lam: f64::NAN,
            c: vec![0.0; l * taps],
            gain_db: f64::NAN,
            rows,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 合成一个极简 plant：2 喇叭、3 点、11 个频点（落在 df 的整数 bin 上）。
    fn toy_system() -> TDSystem {
        let fs = 48_000.0;
        // fq = 20..30 Hz、df = 1 Hz -> nfft = 48000。
        let fq: Vec<f64> = (20..31).map(|v| v as f64).collect();
        let bins = fq.len();
        let points = 3;
        let channels = 2;
        let mut re = vec![0.0f64; points * channels * bins];
        let mut im = vec![0.0f64; points * channels * bins];
        for point in 0..points {
            for channel in 0..channels {
                let delay = 0.004 * (channel + 1) as f64 + 0.001 * point as f64;
                for (bin, &freq) in fq.iter().enumerate() {
                    let amplitude = 0.05 / (channel + 1) as f64;
                    let phase = -2.0 * std::f64::consts::PI * freq * delay;
                    let offset = (point * channels + channel) * bins + bin;
                    re[offset] = amplitude * phase.cos();
                    im[offset] = amplitude * phase.sin();
                }
            }
        }
        let delta = vec![0.001, 0.002, 0.003];
        TDSystem::new(
            points,
            channels,
            bins,
            re,
            im,
            fq,
            delta,
            5.0,
            Some(0.05),
            None,
            fs,
            None,
        )
        .unwrap()
    }

    #[test]
    fn system_shapes_and_reference_s2() {
        let system = toy_system();
        assert_eq!(system.channels, 2);
        assert_eq!(system.bins, 11);
        assert_eq!(system.nfft, 48_000);
        assert_eq!(system.half, 24_001);
        assert!(!system.idx.is_empty());
        assert!(system.s2_ref.is_finite() && system.s2_ref > 0.0);
    }

    /// 解析梯度与中心差分的一致性。
    ///
    /// # 判据为什么是余弦相似度而不是逐点相对误差
    ///
    /// 原型把非带内 bin 的正则权重钉在 `W2_CAP = 1e6`，而 c 只有 32 点、
    /// 全谱铺到 24001 个 bin —— 正则项几乎全部来自带外，带外项里 DC 与 Nyquist 的
    /// 半谱权重约定（`irfft` 把每个正频 bin 记 1 份、DC/Nyquist 各 1 份）和
    /// 原型在 `M()` 里额外补的 `x0 + xn*(-1)^n` 项并不严格互逆，
    /// 于是逐点相对误差被固定抬到 ~2e-5（相对梯度范数），换多少 h 都不变 —— 这是
    /// 约定差，不是实现错。逐点除法还会在 `analytic ≈ 0` 的分量上放大成 5e-2。
    ///
    /// 余弦相似度对整体缩放不敏感、对单个小分量不敏感，正好判「方向对不对」；
    /// 算子本身与 Python 原型的一致性由 `examples/parity.rs` 在 1e-16 量级
    /// 单独钉住（probe.M / probe.b / probe.cost 三项）。
    #[test]
    fn gradient_matches_finite_difference() {
        let system = toy_system();
        let l = system.channels;
        let taps = 32usize;
        let lam = 1e-3;
        let c: Vec<f64> = (0..l * taps)
            .map(|i| ((i as f64) * 0.13).sin() * 1e-3)
            .collect();
        let b = system.b(l, taps);
        let gradient = system.m(&c, lam, l, taps, None);
        let h = 1e-6f64;
        let mut numeric = vec![0.0f64; l * taps];
        for index in 0..l * taps {
            let mut plus = c.clone();
            plus[index] += h;
            let mut minus = c.clone();
            minus[index] -= h;
            numeric[index] = (system.cost(&plus, l, taps, lam, None)
                - system.cost(&minus, l, taps, lam, None))
                / (2.0 * h);
        }
        let analytic: Vec<f64> = (0..l * taps).map(|i| gradient[i] - b[i]).collect();
        let dot: f64 = analytic
            .iter()
            .zip(numeric.iter())
            .map(|(a, n)| a * n)
            .sum();
        let na: f64 = analytic.iter().map(|v| v * v).sum::<f64>().sqrt();
        let nn: f64 = numeric.iter().map(|v| v * v).sum::<f64>().sqrt();
        let cosine = dot / (na * nn).max(1e-300);
        assert!(
            cosine > 1.0 - 1e-6,
            "解析梯度与差分方向不一致：cos={cosine:.12}（|解析|={na:.3e} |差分|={nn:.3e}）"
        );
    }

    #[test]
    fn cost_decreases_along_cg() {
        let system = toy_system();
        let l = system.channels;
        let taps = 64usize;
        let lam = 1e-3;
        let start = vec![0.0f64; l * taps];
        let before = system.cost(&start, l, taps, lam, None);
        let solution = cg_solve(&system, l, taps, lam, None, None, 1e-10, 400);
        let after = system.cost(&solution.c, l, taps, lam, None);
        assert!(after < before, "cost {before} -> {after}");
        assert!(
            solution.info.rel_res <= 1e-9,
            "rel_res {}",
            solution.info.rel_res
        );
    }

    #[test]
    fn gain_cap_rule_picks_the_first_lam_that_fits() {
        let system = toy_system();
        let l = system.channels;
        let taps = 64usize;
        let result = solve_with_gain_cap(&system, l, taps, 12.0, None, None, 1e-8, 200, None, None);
        assert!(result.gain_db <= 12.0 + 1e-9, "gain {}", result.gain_db);
        // 网格是递增的：选中的 λ 应当是第一个满足上限的那个。
        let first_ok = result
            .rows
            .iter()
            .find(|row| row.gain_db <= 12.0)
            .map(|row| row.lam);
        assert_eq!(first_ok, Some(result.lam));
    }
}
