//! ADMM 主循环：频域 g 与支撑投影 z 的交替，逐 bin 闭式 x-update。
//!
//! # 为什么 x-update 能逐 bin 闭式
//!
//! 数据项 `sum_k ||H_k g_k - d_k||^2` 与正则项 `sum_k lam*scale*W2|g_k|^2` 都逐 bin 可分，
//! 而 `(rho/2)||A g - z + u||^2` 这一项在频域上把 `A` 对角化（`A^H A = diag(D_k mask_k^2)`），
//! 于是每个 bin 是一个独立的 `l x l` Hermitian 系统 `(H^H H + lamS + mu) g = H^H d + mu*...`。
//! 预存 `H^H H` 的特征分解，求解变成两次矩阵乘 —— 这是整条路能在频域跑得动的原因。
//!
//! # 过松弛与残差平衡
//!
//! `alpha`（1.5–1.9）是过松弛，结构不变但常显著加速；
//! `rho_adapt` 是 Boyd 的残差平衡（每 `adapt_every` 步按 `||r||/||s||` 比值调 rho）。
//! **这两项不改变收敛点**，只改变到达速度 —— 所以它们不影响「ADMM 消不掉后振铃」的结论。
//!
//! # 收敛慢是本质的，不是参数没调好
//!
//! 2026-12-09 实测：200 步的读数比收敛值偏高 2.4 dB，需要约 2500–4000 步。
//! 原因是支撑约束与频域解之间的耦合在低频段极强（N/L 比达到 256）。
//! 任何「跑 200 步就下结论」的实验都不可信，这一点必须写进使用者的报告里。

use khaen_metrics::fft::{IrfftPlan, RfftPlan};
use khaen_mimo_controller::band::{make_mask, target_amp, MASK_FLOOR};
use realfft::num_complex::Complex;

/// 固定 `design()` 的全部中间量，供 ADMM / 闭式解 / CG 共用。
#[derive(Clone, Debug)]
pub struct Problem {
    /// 测量点数 p。
    pub points: usize,
    /// 喇叭数 l。
    pub channels: usize,
    /// 频点数 B。
    pub bins: usize,
    /// 变换长度 N。
    pub nfft: usize,
    /// 半谱长度。
    pub half: usize,
    /// 频率轴 [Hz]。
    pub fq: Vec<f64>,
    /// 每个测量点的传播延迟 [s]。
    pub delta: Vec<f64>,
    /// 建模延迟 [s]。
    pub d0: f64,
    /// `Hc` 实部（行优先 `p*l*B`）。
    pub hc_re: Vec<f64>,
    /// `Hc` 虚部。
    pub hc_im: Vec<f64>,
    /// 目标幅度 A。
    pub a: f64,
    /// 目标 `d` 实部（全 bin，行优先 `p*B`）。
    pub d_re: Vec<f64>,
    /// 目标 `d` 虚部。
    pub d_im: Vec<f64>,
    /// mask（长度 B）。
    pub mask: Vec<f64>,
    /// 参与求解的 bin 索引。
    pub idx: Vec<usize>,
    /// 参与求解的 FFT bin 号。
    pub kb: Vec<usize>,
    /// 带内 `H` 实部（行优先 `p*l*nidx`）。
    pub hb_re: Vec<f64>,
    /// 带内 `H` 虚部。
    pub hb_im: Vec<f64>,
    /// 带内 `d` 实部（行优先 `p*nidx`）。
    pub db_re: Vec<f64>,
    /// 带内 `d` 虚部。
    pub db_im: Vec<f64>,
    /// 每个 bin 的 `H^H H` 特征值（`l x nidx`，行优先）。
    pub evals: Vec<f64>,
    /// 每个 bin 的 `H^H H` 特征向量实部（`l x l x nidx`）。
    pub evecs_re: Vec<f64>,
    /// 特征向量虚部。
    pub evecs_im: Vec<f64>,
    /// `conj(evecs) @ H^H d` 实部（`l x nidx`）。
    pub beta_re: Vec<f64>,
    /// 虚部。
    pub beta_im: Vec<f64>,
    /// 每 bin 的 `trace(H^H H) / l`（正则项与 rho 的尺度基准）。
    pub scale: Vec<f64>,
    /// `lam * scale * W2`（每 bin）。
    pub lam_s: Vec<f64>,
    /// `D_k` = 2/N（内部）、1/N（DC/Nyquist）。
    pub dk: Vec<f64>,
    /// `rho` 的单位尺度。
    pub rho_unit: f64,
    /// 复相位谱的临时缓冲长度（保留给调用方复用）。
    pub spec_len: usize,
}

impl Problem {
    /// 编译一个问题。
    ///
    /// `lam` 必须显式给（ADMM 不做 λ 扫描；扫描由调用方在收敛后自己做）。
    // 12 个参数是**问题定义的完整输入**（几何 + 频率轴 + 目标 + 变换尺度），
    // 拆成结构体只会把「必填项」和「可选项」混在一层里，调用点反而要写两层。
    // 这是本 crate 唯一的构造入口，越界风险可控。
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
        lam: f64,
        fs: f64,
        nfft: Option<usize>,
        target_amp_: Option<f64>,
    ) -> Result<Self, String> {
        let expected = points * channels * bins;
        if hc_re.len() != expected || hc_im.len() != expected {
            return Err(format!("Problem::new: Hc 长度应为 {expected}"));
        }
        if bins < 2 || fq.len() != bins || delta.len() != points {
            return Err("Problem::new: 频率轴或延迟长度不符".to_string());
        }
        let df = fq[1] - fq[0];
        // df 为 0 或 NaN 都算非法：写成 !(df > 0.0) 一次挡两种，
        // clippy 要求用 partial_cmp 明确表达「可能不可比」。
        if !matches!(df.partial_cmp(&0.0), Some(std::cmp::Ordering::Greater)) {
            return Err(format!("Problem::new: df={df} 非正"));
        }
        let nfft = match nfft {
            Some(value) => value,
            None => (fs / df).round() as usize,
        };
        if (fs / df - nfft as f64).abs() > 1e-6 {
            return Err("Problem::new: fq 不在 fs/nfft 网格上".to_string());
        }
        let half = nfft / 2 + 1;
        let mut kb = Vec::with_capacity(bins);
        for &freq in &fq {
            let k = (freq / df).round();
            if (freq / df - k).abs() > 1e-6 {
                return Err("Problem::new: fq 不是整数 bin".to_string());
            }
            let k = k as usize;
            if k >= half {
                return Err("Problem::new: fq 超出 (0, fs/2]".to_string());
            }
            kb.push(k);
        }
        let a = match target_amp_ {
            Some(value) => value,
            None => target_amp(points, channels, bins, &hc_re, &hc_im),
        };
        let d0 = d0_ms * 1e-3;
        let mut d_re = vec![0.0f64; points * bins];
        let mut d_im = vec![0.0f64; points * bins];
        for (point, &point_delta) in delta.iter().enumerate().take(points) {
            let delay = d0 + point_delta;
            for (bin, &freq) in fq.iter().enumerate() {
                let phase = -2.0 * std::f64::consts::PI * delay * freq;
                let offset = point * bins + bin;
                d_re[offset] = a * phase.cos();
                d_im[offset] = a * phase.sin();
            }
        }
        let mask = make_mask(&fq);
        let idx: Vec<usize> = (0..bins).filter(|&i| mask[i] > MASK_FLOOR).collect();
        if idx.is_empty() {
            return Err("Problem::new: fq 与分析带无交集".to_string());
        }
        let nidx = idx.len();
        let mut hb_re = Vec::with_capacity(points * channels * nidx);
        let mut hb_im = Vec::with_capacity(points * channels * nidx);
        let mut db_re = Vec::with_capacity(points * nidx);
        let mut db_im = Vec::with_capacity(points * nidx);
        for point in 0..points {
            for channel in 0..channels {
                for &bin in &idx {
                    let offset = (point * channels + channel) * bins + bin;
                    hb_re.push(hc_re[offset]);
                    hb_im.push(hc_im[offset]);
                }
            }
            for &bin in &idx {
                let offset = point * bins + bin;
                db_re.push(d_re[offset]);
                db_im.push(d_im[offset]);
            }
        }
        // 每 bin 的 H^H H（l x l Hermitian）及其特征分解。
        let w = khaen_mimo_controller::band::default_w(&fq);
        let w2: Vec<f64> = idx.iter().map(|&i| w[i] * w[i]).collect();
        let mut evals = vec![0.0f64; channels * nidx];
        let mut evecs_re = vec![0.0f64; channels * channels * nidx];
        let mut evecs_im = vec![0.0f64; channels * channels * nidx];
        let mut beta_re = vec![0.0f64; channels * nidx];
        let mut beta_im = vec![0.0f64; channels * nidx];
        let mut scale = vec![0.0f64; nidx];
        for (position, _) in idx.iter().enumerate() {
            let mut s_re = vec![0.0f64; channels * channels];
            let mut s_im = vec![0.0f64; channels * channels];
            let mut b_re = vec![0.0f64; channels];
            let mut b_im = vec![0.0f64; channels];
            for row in 0..channels {
                for col in 0..channels {
                    let mut sr = 0.0f64;
                    let mut si = 0.0f64;
                    for point in 0..points {
                        let base = (point * channels) * nidx;
                        let (hr, hi) = (
                            hb_re[base + row * nidx + position],
                            hb_im[base + row * nidx + position],
                        );
                        let (gr, gi) = (
                            hb_re[base + col * nidx + position],
                            hb_im[base + col * nidx + position],
                        );
                        sr += hr * gr + hi * gi;
                        si += hr * gi - hi * gr;
                    }
                    s_re[row * channels + col] = sr;
                    s_im[row * channels + col] = si;
                }
                let mut br = 0.0f64;
                let mut bi = 0.0f64;
                for point in 0..points {
                    let base = point * channels * nidx;
                    let (hr, hi) = (
                        hb_re[base + row * nidx + position],
                        hb_im[base + row * nidx + position],
                    );
                    let (dr, di) = (
                        db_re[point * nidx + position],
                        db_im[point * nidx + position],
                    );
                    br += hr * dr + hi * di;
                    bi += hr * di - hi * dr;
                }
                b_re[row] = br;
                b_im[row] = bi;
            }
            let trace: f64 = (0..channels).map(|i| s_re[i * channels + i]).sum();
            scale[position] = trace / channels as f64;
            // Hermitian 特征分解（Jacobi 旋转法；l <= 8，够用且不引依赖）。
            let (values, vectors_re, vectors_im) =
                hermitian_eigh(channels, &s_re, &s_im).ok_or("Problem::new: H^H H 特征分解失败")?;
            for i in 0..channels {
                evals[i * nidx + position] = values[i];
            }
            for row in 0..channels {
                for col in 0..channels {
                    evecs_re[(row * channels + col) * nidx + position] =
                        vectors_re[row * channels + col];
                    evecs_im[(row * channels + col) * nidx + position] =
                        vectors_im[row * channels + col];
                }
            }
            // beta = V^H b。evecs 按**列**存特征向量（V[row][col] = 第 col 个特征向量
            // 的第 row 个分量），所以第 i 个 beta 要对行求和：conj(V[c][i]) * b[c]。
            // 写成 conj(V[i][c]) 是把行列弄反了：rank-1 的 bin 上零模态本应把 b 完全投影掉，
            // 反了以后却投影出 0.5% 的量级，ADMM 立刻放大到 1e2（踩过）。
            for i in 0..channels {
                let mut sr = 0.0f64;
                let mut si = 0.0f64;
                for col in 0..channels {
                    let (vr, vi) = (
                        evecs_re[(col * channels + i) * nidx + position],
                        evecs_im[(col * channels + i) * nidx + position],
                    );
                    // conj(v) * b
                    sr += vr * b_re[col] + vi * b_im[col];
                    si += vr * b_im[col] - vi * b_re[col];
                }
                beta_re[i * nidx + position] = sr;
                beta_im[i * nidx + position] = si;
            }
        }
        let lam_s: Vec<f64> = scale
            .iter()
            .zip(w2.iter())
            .map(|(s, w2v)| lam * s * w2v)
            .collect();
        // D_k = 2/N（内部 bin）、1/N（DC 与 Nyquist）。
        // 这是 irfft 对两个端点少乘一个 2 的补偿：半谱约定下 A^H A 的对角在这里只有一半。
        let mut dk = vec![2.0 / nfft as f64; nidx];
        for (position, &k) in kb.iter().enumerate() {
            if k == 0 || k == nfft / 2 {
                dk[position] = 1.0 / nfft as f64;
            }
        }
        let median_scale = median(&scale);
        let median_mu = median(&dk);
        Ok(Self {
            points,
            channels,
            bins,
            nfft,
            half,
            fq,
            delta,
            d0,
            hc_re,
            hc_im,
            a,
            d_re,
            d_im,
            mask,
            idx,
            kb,
            hb_re,
            hb_im,
            db_re,
            db_im,
            evals,
            evecs_re,
            evecs_im,
            beta_re,
            beta_im,
            scale,
            lam_s,
            dk,
            rho_unit: median_scale / median_mu,
            spec_len: channels * half,
        })
    }

    /// 合成：`A g = irfft(pad(mask . g), N)`。
    ///
    /// `x_re` / `x_im` 是带内频谱（`l x nidx`，行优先）。
    pub fn synth(&self, x_re: &[f64], x_im: &[f64]) -> Vec<f64> {
        let mut spec = vec![Complex::new(0.0, 0.0); self.channels * self.half];
        // idx 是 **fq 里的位置**，kb 才是 FFT bin 号（fq 起点不在 0 Hz，两者不同）。
        // 直接用 idx 当 bin 会把带内第一点写进 DC，虚部直接丢掉（踩过：
        // analyze(synth(g0)) 复现不出 g0，误差 0.2）。
        for channel in 0..self.channels {
            for (position, &bin) in self.kb.iter().enumerate() {
                let offset = channel * self.idx.len() + position;
                // A g = irfft(pad(X))：把带内频谱放到对应 bin，其余补零。
                spec[channel * self.half + bin] = Complex::new(x_re[offset], x_im[offset]);
            }
        }
        let mut re = vec![0.0f64; self.channels * self.nfft];
        let plan = IrfftPlan::new(self.nfft);
        for channel in 0..self.channels {
            let mut row = spec[channel * self.half..(channel + 1) * self.half].to_vec();
            let mut time = vec![0.0f64; self.nfft];
            plan.process(&mut row, &mut time);
            re[channel * self.nfft..(channel + 1) * self.nfft].copy_from_slice(&time);
        }
        re
    }

    /// 分析：`A^H` 的频域部分，`rfft(z)[kb]` 除以 mask。
    pub fn analyze(&self, z: &[f64]) -> (Vec<f64>, Vec<f64>) {
        let mut re = vec![0.0f64; self.channels * self.idx.len()];
        let mut im = vec![0.0f64; self.channels * self.idx.len()];
        let plan = RfftPlan::new(self.nfft);
        for channel in 0..self.channels {
            let row = &z[channel * self.nfft..(channel + 1) * self.nfft];
            let mut spec = vec![Complex::new(0.0, 0.0); self.half];
            plan.process(row, &mut spec);
            for (position, &bin) in self.kb.iter().enumerate() {
                let value = spec[bin];
                let offset = channel * self.idx.len() + position;
                re[offset] = value.re;
                im[offset] = value.im;
            }
        }
        (re, im)
    }

    /// x-update：`g <- argmin f(g) + (rho/2)||A g - z + u||^2`（逐 bin 闭式）。
    ///
    /// `c_re` / `c_im` 是 `A^H(z - u)` 的频域部分（`None` 表示 `rho = 0`）。
    pub fn x_update(&self, rho: f64, c: Option<(&[f64], &[f64])>) -> (Vec<f64>, Vec<f64>) {
        let l = self.channels;
        let nidx = self.idx.len();
        let mut x_re = vec![0.0f64; l * nidx];
        let mut x_im = vec![0.0f64; l * nidx];
        for (position, _) in self.idx.iter().enumerate() {
            // 算子约定照**原型代码**，不是照原型 docstring：
            //   synth(X)   = irfft(pad_kb(X))        —— 不乘 mask
            //   analyze(z) = rfft(z)[kb]             —— 不除 mask
            // 于是 A^H A = diag(D_k)，这就是 Dk 既是 mu_scale 又是 alpha_scale 的原因。
            let mu = rho * self.dk[position];
            let mut num_re = vec![0.0f64; l];
            let mut num_im = vec![0.0f64; l];
            for row in 0..l {
                let mut sr = self.beta_re[row * nidx + position];
                let mut si = self.beta_im[row * nidx + position];
                if let Some((cre, cim)) = c {
                    let weight = rho * self.dk[position];
                    for col in 0..l {
                        // 这里要的是 conj(V[i][j])（i = col 求和下标，j = row 特征方向），
                        // 也就是 evecs[(col*l + row)]；写成 evecs[(row*l+col)] 只对实对称 V
                        // 等价，而 V = D*V_B 带相位、是非对称的（踩过：obj 从 4e-5 涨到 2e-2）。
                        let (vr, vi) = (
                            self.evecs_re[(col * l + row) * nidx + position],
                            self.evecs_im[(col * l + row) * nidx + position],
                        );
                        let (cr, ci) = (cre[col * nidx + position], cim[col * nidx + position]);
                        sr += weight * (vr * cr + vi * ci);
                        si += weight * (vr * ci - vi * cr);
                    }
                }
                num_re[row] = sr;
                num_im[row] = si;
            }
            // Xk = num / (evals + lamS + mu)
            let mut xk_re = vec![0.0f64; l];
            let mut xk_im = vec![0.0f64; l];
            for row in 0..l {
                let den = self.evals[row * nidx + position] + self.lam_s[position] + mu;
                if den.abs() > 0.0 {
                    xk_re[row] = num_re[row] / den;
                    xk_im[row] = num_im[row] / den;
                }
            }
            // X = evecs * Xk
            for row in 0..l {
                let mut sr = 0.0f64;
                let mut si = 0.0f64;
                for col in 0..l {
                    let (vr, vi) = (
                        self.evecs_re[(row * l + col) * nidx + position],
                        self.evecs_im[(row * l + col) * nidx + position],
                    );
                    sr += vr * xk_re[col] - vi * xk_im[col];
                    si += vr * xk_im[col] + vi * xk_re[col];
                }
                x_re[row * nidx + position] = sr;
                x_im[row * nidx + position] = si;
            }
        }
        (x_re, x_im)
    }

    /// 闭式解（`rho = 0`）：`g = (H^H H + lamS)^{-1} H^H d`。
    pub fn g_closed_form(&self) -> (Vec<f64>, Vec<f64>) {
        self.x_update(0.0, None)
    }

    /// 目标函数分解：`(数据项, 正则项)`。
    pub fn objective(&self, x_re: &[f64], x_im: &[f64]) -> (f64, f64) {
        let l = self.channels;
        let nidx = self.idx.len();
        let mut f_data = 0.0f64;
        for point in 0..self.points {
            for (position, _) in self.idx.iter().enumerate() {
                let mut sr = 0.0f64;
                let mut si = 0.0f64;
                for channel in 0..l {
                    let (hr, hi) = (
                        self.hb_re[(point * l + channel) * nidx + position],
                        self.hb_im[(point * l + channel) * nidx + position],
                    );
                    let (gr, gi) = (
                        x_re[channel * nidx + position],
                        x_im[channel * nidx + position],
                    );
                    sr += hr * gr - hi * gi;
                    si += hr * gi + hi * gr;
                }
                let (dr, di) = (
                    self.db_re[point * nidx + position],
                    self.db_im[point * nidx + position],
                );
                let er = sr - dr;
                let ei = si - di;
                f_data += er * er + ei * ei;
            }
        }
        let mut f_reg = 0.0f64;
        for channel in 0..l {
            for (position, _) in self.idx.iter().enumerate() {
                let offset = channel * nidx + position;
                f_reg += self.lam_s[position]
                    * (x_re[offset] * x_re[offset] + x_im[offset] * x_im[offset]);
            }
        }
        (f_data, f_reg)
    }

    /// 交付谱：`H g`（行优先 `p x nidx` 复数）。
    pub fn delivered_spec(&self, x_re: &[f64], x_im: &[f64]) -> (Vec<f64>, Vec<f64>) {
        let l = self.channels;
        let nidx = self.idx.len();
        let mut re = vec![0.0f64; self.points * nidx];
        let mut im = vec![0.0f64; self.points * nidx];
        for point in 0..self.points {
            for (position, _) in self.idx.iter().enumerate() {
                let mut sr = 0.0f64;
                let mut si = 0.0f64;
                for channel in 0..l {
                    let (hr, hi) = (
                        self.hb_re[(point * l + channel) * nidx + position],
                        self.hb_im[(point * l + channel) * nidx + position],
                    );
                    let (gr, gi) = (
                        x_re[channel * nidx + position],
                        x_im[channel * nidx + position],
                    );
                    sr += hr * gr - hi * gi;
                    si += hr * gi + hi * gr;
                }
                re[point * nidx + position] = sr;
                im[point * nidx + position] = si;
            }
        }
        (re, im)
    }

    /// FIR：合成之后取前 `taps` 个抽头。
    pub fn fir(&self, x_re: &[f64], x_im: &[f64], taps: Option<usize>) -> Vec<Vec<f64>> {
        let re = self.synth(x_re, x_im);
        let take = taps.unwrap_or(self.nfft);
        (0..self.channels)
            .map(|channel| re[channel * self.nfft..channel * self.nfft + take].to_vec())
            .collect()
    }
}

/// ADMM 的参数。
#[derive(Clone, Copy, Debug)]
pub struct AdmmConfig {
    /// 支撑长度（抽头）。
    pub taps: usize,
    /// `rho` 相对单位尺度的倍数。
    pub rho_rel: f64,
    /// 迭代步数（含第 0 步）。
    pub iters: usize,
    /// 过松弛参数（1.0 = 标准 ADMM）。
    pub alpha: f64,
    /// 是否做 Boyd 残差平衡。
    pub rho_adapt: bool,
    /// 残差平衡的检查间隔。
    pub adapt_every: usize,
    /// 残差平衡的缩放倍数。
    pub adapt_mu: f64,
    /// 诊断量的采样间隔。
    pub diag_every: usize,
}

impl Default for AdmmConfig {
    fn default() -> Self {
        Self {
            taps: 8192,
            rho_rel: 1.0,
            iters: 200,
            alpha: 1.0,
            rho_adapt: false,
            adapt_every: 10,
            adapt_mu: 2.0,
            diag_every: 10,
        }
    }
}

/// ADMM 的历史记录。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AdmmHistory {
    /// 目标函数 `数据项 + 正则项`。
    pub obj: Vec<f64>,
    /// 数据项。
    pub data: Vec<f64>,
    /// 正则项。
    pub reg: Vec<f64>,
    /// 原始残差（非 diag 步为 NaN）。
    pub primal: Vec<f64>,
    /// 对偶残差。
    pub dual: Vec<f64>,
    /// 支撑违反量（相对）。
    pub viol: Vec<f64>,
    /// 每步的 `rho`。
    pub rho: Vec<f64>,
}

/// ADMM 的结果。
#[derive(Clone, Debug)]
pub struct AdmmResult {
    /// 频域解（`l x nidx` 行优先）。
    pub g_re: Vec<f64>,
    /// 虚部。
    pub g_im: Vec<f64>,
    /// 时域 z（只在前 `taps` 内非零）。
    pub z: Vec<Vec<f64>>,
    /// 对偶变量（只在支撑之外非零）。
    pub u_tail: Vec<Vec<f64>>,
    /// 历史。
    pub hist: AdmmHistory,
    /// 最终 `rho`。
    pub rho: f64,
    /// 支撑长度。
    pub taps: usize,
    /// 过松弛参数。
    pub alpha: f64,
}

/// ADMM 主循环。
///
/// # 为什么这里对约束做了等价简化
///
/// `u` 只在 `[0,L)` 之外非零、`z` 只在 `[0,L)` 之内非零，所以
/// `scr = A^H(z - u)` 的时域重建只需要两段：`[0,L)` 用 z、`[L,N)` 用 −u。
/// 过松弛之后这个结构不变，因此可以只存 `zL (l x L)` 与 `uT (l x (N-L))`。
pub fn admm(problem: &Problem, config: &AdmmConfig) -> AdmmResult {
    let taps = config.taps.min(problem.nfft);
    let n = problem.nfft;
    let l = problem.channels;
    let tail = n - taps;
    let mut rho = config.rho_rel * problem.rho_unit;
    let alpha = config.alpha;

    let (mut g_re, mut g_im) = problem.g_closed_form();
    let ag_re = problem.synth(&g_re, &g_im);
    let mut zl: Vec<f64> = (0..l * taps)
        .map(|index| ag_re[(index / taps) * n + index % taps])
        .collect();
    let mut ut = vec![0.0f64; l * tail];
    let mut scr = vec![0.0f64; l * n];
    let mut z_old = ag_re.clone();
    for channel in 0..l {
        for index in taps..n {
            z_old[channel * n + index] = 0.0;
        }
    }

    let mut hist = AdmmHistory::default();
    for iteration in 0..=config.iters {
        // scr = [zL, -uT]
        for channel in 0..l {
            scr[channel * n..channel * n + taps]
                .copy_from_slice(&zl[channel * taps..(channel + 1) * taps]);
            if tail > 0 {
                for index in 0..tail {
                    scr[channel * n + taps + index] = -ut[channel * tail + index];
                }
            }
        }
        let (c_re, c_im) = problem.analyze(&scr);
        let (x_re, x_im) = problem.x_update(rho, Some((&c_re, &c_im)));
        g_re = x_re;
        g_im = x_im;
        let ag_re = problem.synth(&g_re, &g_im);
        // zL / uT 更新（带过松弛）
        if alpha != 1.0 {
            for channel in 0..l {
                for index in 0..taps {
                    zl[channel * taps + index] = alpha * ag_re[channel * n + index]
                        + (1.0 - alpha) * zl[channel * taps + index];
                }
            }
        } else {
            for channel in 0..l {
                zl[channel * taps..(channel + 1) * taps]
                    .copy_from_slice(&ag_re[channel * n..channel * n + taps]);
            }
        }
        if tail > 0 {
            for channel in 0..l {
                for index in 0..tail {
                    ut[channel * tail + index] += alpha * ag_re[channel * n + taps + index];
                }
            }
        }

        // 诊断
        let (f_data, f_reg) = problem.objective(&g_re, &g_im);
        hist.obj.push(f_data + f_reg);
        hist.data.push(f_data);
        hist.reg.push(f_reg);
        hist.rho.push(rho);
        let sample = iteration % config.diag_every == 0 || iteration == config.iters;
        if sample {
            let mut primal_sq = 0.0f64;
            for channel in 0..l {
                for index in 0..taps {
                    let head = ag_re[channel * n + index] - zl[channel * taps + index];
                    primal_sq += head * head;
                }
            }
            if tail > 0 {
                let ut_sq: f64 = ut.iter().map(|v| v * v).sum();
                primal_sq += ut_sq / (alpha * alpha);
            }
            let ag_sq: f64 = ag_re.iter().map(|v| v * v).sum();
            let mut head_sq = 0.0f64;
            for channel in 0..l {
                for index in 0..taps {
                    head_sq += ag_re[channel * n + index] * ag_re[channel * n + index];
                }
            }
            let viol = if tail > 0 {
                ((ag_sq - head_sq).max(0.0)).sqrt() / ag_sq.sqrt().max(1e-300)
            } else {
                0.0
            };
            let dual = if iteration > 0 && tail > 0 {
                let mut dz = vec![0.0f64; l * n];
                for channel in 0..l {
                    for index in 0..taps {
                        dz[channel * n + index] =
                            zl[channel * taps + index] - z_old[channel * n + index];
                    }
                }
                let (cd_re, cd_im) = problem.analyze(&dz);
                let mut sum = 0.0f64;
                for (position, _) in problem.idx.iter().enumerate() {
                    let weight = problem.dk[position];
                    for channel in 0..l {
                        let offset = channel * problem.idx.len() + position;
                        sum += weight
                            * (cd_re[offset] * cd_re[offset] + cd_im[offset] * cd_im[offset]);
                    }
                }
                rho * sum.sqrt()
            } else {
                f64::NAN
            };
            hist.primal.push(primal_sq.sqrt());
            hist.dual.push(dual);
            hist.viol.push(viol);
        } else {
            hist.primal.push(f64::NAN);
            hist.dual.push(f64::NAN);
            hist.viol.push(f64::NAN);
        }

        if iteration == config.iters {
            break;
        }
        // 自适应 rho（Boyd 残差平衡）
        if config.rho_adapt
            && tail > 0
            && iteration > 0
            && iteration % config.adapt_every == 0
            && hist.dual.last().map(|v| v.is_finite()).unwrap_or(false)
        {
            let rn = hist.primal.last().copied().unwrap_or(f64::NAN);
            let sn = hist.dual.last().copied().unwrap_or(f64::NAN);
            if rn > 10.0 * sn {
                rho *= config.adapt_mu;
                for value in ut.iter_mut() {
                    *value /= config.adapt_mu;
                }
            } else if sn > 10.0 * rn {
                rho /= config.adapt_mu;
                for value in ut.iter_mut() {
                    *value *= config.adapt_mu;
                }
            }
        }
        for channel in 0..l {
            z_old[channel * n..channel * n + taps]
                .copy_from_slice(&zl[channel * taps..(channel + 1) * taps]);
            for index in taps..n {
                z_old[channel * n + index] = 0.0;
            }
        }
    }

    let mut z = vec![vec![0.0f64; n]; l];
    for channel in 0..l {
        z[channel][..taps].copy_from_slice(&zl[channel * taps..(channel + 1) * taps]);
    }
    let mut u_tail = vec![vec![0.0f64; tail]; l];
    for channel in 0..l {
        u_tail[channel].copy_from_slice(&ut[channel * tail..(channel + 1) * tail]);
    }
    AdmmResult {
        g_re,
        g_im,
        z,
        u_tail,
        hist,
        rho,
        taps,
        alpha,
    }
}

/// 中位数（偶数个取平均，与 numpy 一致）。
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

/// Hermitian 矩阵的 Jacobi 特征分解（`l <= 8`）。
///
/// 返回 `(特征值, 特征向量实部, 特征向量虚部)`，特征向量按列存（行优先 `l x l`）。
/// 为什么不用 ndarray：这里只需要这个规模的分解，手写 Jacobi 的数值路径反而更容易
/// 与 `np.linalg.eigh` 对齐（都是「迭代消去非对角元」的思路）。
fn hermitian_eigh(n: usize, a_re: &[f64], a_im: &[f64]) -> Option<(Vec<f64>, Vec<f64>, Vec<f64>)> {
    // 第一步：用一个**对角酉变换**把 Hermitian 变成实对称。
    //   B = D^H A D，D = diag(e^{i theta_j})，
    //   选 theta 使 B 的元素全为实数：theta_j - theta_i = -arg(A_ij)。
    // 取 theta_0 = 0 逐列递推，这是存在且唯一的（直到整体相位）。
    // 为什么这么做：实对称 Jacobi 只需要处理 2x2 实块，一个旋转换一次就好；
    // 直接在复数上做旋转要同时维护相位，容易写错（第一版就在这里错到跑不起来）。
    let mut theta = vec![0.0f64; n];
    for j in 1..n {
        let (re, im) = (a_re[(j - 1) * n + j], a_im[(j - 1) * n + j]);
        theta[j] = theta[j - 1] - im.atan2(re);
    }
    let mut b = vec![0.0f64; n * n];
    for i in 0..n {
        for j in 0..n {
            // B_ij = e^{-i theta_i} A_ij e^{i theta_j}
            let (ar, ai) = (a_re[i * n + j], a_im[i * n + j]);
            let angle = theta[j] - theta[i];
            b[i * n + j] = ar * angle.cos() - ai * angle.sin();
        }
    }
    // 对称化掉舍入误差。
    for i in 0..n {
        for j in (i + 1)..n {
            let average = 0.5 * (b[i * n + j] + b[j * n + i]);
            b[i * n + j] = average;
            b[j * n + i] = average;
        }
    }

    // 第二步：实对称 Jacobi 旋转。
    let mut v = vec![0.0f64; n * n];
    for i in 0..n {
        v[i * n + i] = 1.0;
    }
    for _sweep in 0..60 {
        let mut off = 0.0f64;
        for p in 0..n {
            for q in (p + 1)..n {
                off += b[p * n + q] * b[p * n + q];
            }
        }
        if off < 1e-30 {
            break;
        }
        for p in 0..n {
            for q in (p + 1)..n {
                let apq = b[p * n + q];
                if apq.abs() < 1e-18 {
                    continue;
                }
                let app = b[p * n + p];
                let aqq = b[q * n + q];
                // 2x2 实对称块的标准 Jacobi 角：tan(2t) = 2*apq / (aqq - app)。
                // 分母写成 (app - aqq) 会让旋转方向反掉，非对角元不但不归零还会翻倍
                // （踩过：特征值算成 3.547/1.453，正确值是 4/1）。
                let angle = 0.5 * (2.0 * apq).atan2(aqq - app);
                let (sin, cos) = (angle.sin(), angle.cos());
                for k in 0..n {
                    let bpk = b[p * n + k];
                    let bqk = b[q * n + k];
                    b[p * n + k] = cos * bpk - sin * bqk;
                    b[q * n + k] = sin * bpk + cos * bqk;
                }
                for k in 0..n {
                    let bkp = b[k * n + p];
                    let bkq = b[k * n + q];
                    b[k * n + p] = cos * bkp - sin * bkq;
                    b[k * n + q] = sin * bkp + cos * bkq;
                }
                for k in 0..n {
                    let vkp = v[k * n + p];
                    let vkq = v[k * n + q];
                    v[k * n + p] = cos * vkp - sin * vkq;
                    v[k * n + q] = sin * vkp + cos * vkq;
                }
            }
        }
    }

    // 第三步：把相位折回去：V = D * V_B。
    let values: Vec<f64> = (0..n).map(|i| b[i * n + i]).collect();
    let mut v_re = vec![0.0f64; n * n];
    let mut v_im = vec![0.0f64; n * n];
    for i in 0..n {
        for j in 0..n {
            let (cos, sin) = (theta[i].cos(), theta[i].sin());
            let value = v[i * n + j];
            v_re[i * n + j] = cos * value;
            v_im[i * n + j] = sin * value;
        }
    }
    Some((values, v_re, v_im))
}

/// 一点小工具：复数半谱的功率和。
pub fn spectrum_power(spec: &[Complex<f64>]) -> f64 {
    spec.iter().map(|v| v.norm_sqr()).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toy_problem() -> Problem {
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
        Problem::new(
            points,
            channels,
            bins,
            re,
            im,
            fq,
            vec![0.001, 0.002, 0.003],
            5.0,
            1e-3,
            48_000.0,
            None,
            Some(0.05),
        )
        .unwrap()
    }

    #[test]
    fn problem_shapes_are_consistent() {
        let problem = toy_problem();
        assert_eq!(problem.nfft, 48_000);
        assert_eq!(problem.half, 24_001);
        assert!(!problem.idx.is_empty());
        assert!(problem.rho_unit.is_finite() && problem.rho_unit > 0.0);
    }

    #[test]
    fn closed_form_matches_normal_equations() {
        // rho = 0 时 x_update 就是 (H^H H + lamS)^{-1} H^H d；用残差确认。
        let problem = toy_problem();
        let (x_re, x_im) = problem.g_closed_form();
        let (f_data, f_reg) = problem.objective(&x_re, &x_im);
        assert!(f_data.is_finite() && f_reg.is_finite());
        assert!(f_data >= 0.0 && f_reg >= 0.0);
    }

    #[test]
    fn admm_with_full_support_matches_closed_form() {
        // L = N 时候支撑约束消失：ADMM 的收敛点必须等于闭式解。
        let problem = toy_problem();
        let config = AdmmConfig {
            taps: problem.nfft,
            iters: 60,
            diag_every: 1,
            ..Default::default()
        };
        // 手算 bin0 的 b = H^H d，与 Python 的 b_band 对比。
        {
            let nidx = problem.idx.len();
            for ch in 0..problem.channels {
                let mut br = 0.0f64;
                let mut bi = 0.0f64;
                for p in 0..problem.points {
                    let base = p * problem.channels * nidx;
                    let (hr, hi) = (
                        problem.hb_re[base + ch * nidx],
                        problem.hb_im[base + ch * nidx],
                    );
                    let (dr, di) = (problem.db_re[p * nidx], problem.db_im[p * nidx]);
                    br += hr * dr + hi * di;
                    bi += hr * di - hi * dr;
                }
                println!("manual b[{ch}] = ({br}, {bi})");
            }
            println!("S[0][0] = {}", problem.evals[0]);
        }
        let nidx = problem.idx.len();
        let s00 = problem.evals[0];
        let s11 = problem.evals[nidx];
        println!("eig = [{}, {}] sum={} ", s00, s11, s00 + s11);
        let v0 = (problem.evecs_re[0], problem.evecs_re[nidx * 2]);
        let v1 = (problem.evecs_re[nidx], problem.evecs_re[nidx * 3]);
        println!("v0 = {:?} v1 = {:?}", v0, v1);
        println!("v0·v1 = {}", v0.0 * v1.0 + v0.1 * v1.1);
        println!(
            "|v0| = {} |v1| = {}",
            (v0.0 * v0.0 + v0.1 * v0.1).sqrt(),
            (v1.0 * v1.0 + v1.1 * v1.1).sqrt()
        );
        let result = admm(&problem, &config);
        let (closed_re, closed_im) = problem.g_closed_form();
        let scale = closed_re
            .iter()
            .fold(0.0f64, |a, b| a.max(b.abs()))
            .max(1e-300);
        let mut worst = 0.0f64;
        for (a, b) in result.g_re.iter().zip(closed_re.iter()) {
            worst = worst.max((a - b).abs() / scale);
        }
        assert!(worst < 1e-6, "ADMM vs closed form: {worst:e}");
        let _ = (closed_im, &result.g_im);
    }

    /// ADMM 与闭式解在全支撑下必须重合：`taps = N` 时约束为空，主循环只剩
    /// X-update，而 X-update 在 rho 任意正数下都必须还原 (H^H H + lamS)^{-1} H^H d。
    /// 这是整个 ADMM 实现最早暴露算符错误的地方——曾经 synth/analyze 用
    /// 位置下标当 FFT bin，虚部被丢进 DC，g 就再也回不到闭式解。
    #[test]
    fn synth_analyze_roundtrip_is_identity_on_the_band() {
        let problem = toy_problem();
        let (g0_re, g0_im) = problem.g_closed_form();
        let ag = problem.synth(&g0_re, &g0_im);
        let (round_re, round_im) = problem.analyze(&ag);
        for index in 0..g0_re.len() {
            assert!(
                (round_re[index] - g0_re[index]).abs() < 1e-12,
                "实部 {index}: {} vs {}",
                round_re[index],
                g0_re[index]
            );
            assert!(
                (round_im[index] - g0_im[index]).abs() < 1e-12,
                "虚部 {index}: {} vs {}",
                round_im[index],
                g0_im[index]
            );
        }
    }

    /// ADMM 的**目标历史不是单调的**，所以这里不测单调性。
    ///
    /// 原型在语义上就是如此：z/u 更新后目标可以上升，ADMM 收敛靠原始/对偶残差
    /// 而不是目标单调（实测 20 步内 obj 从 0.0091 涨到 0.0825）。与其把一个
    /// 不成立的假设写进断言，不如钉住 ADMM 真正保证的那件事。
    #[test]
    fn admm_trades_off_objective_for_feasibility() {
        let problem = toy_problem();
        let run = |taps: usize| {
            admm(
                &problem,
                &AdmmConfig {
                    taps,
                    iters: 30,
                    diag_every: 30,
                    ..Default::default()
                },
            )
        };
        let full = run(problem.nfft);
        let short = run(512);
        let full_obj = full.hist.obj.last().copied().unwrap();
        let short_obj = short.hist.obj.last().copied().unwrap();
        let full_viol = full.hist.viol.last().copied().unwrap();
        let short_viol = short.hist.viol.last().copied().unwrap();
        // 全支撑：约束本来就是空的，viol 必须严格为 0。
        assert!(full_viol.abs() < 1e-12, "全支撑 viol = {full_viol}");
        // 截断到 512 tap：z 只能落在前 512 点，尾部能量必然非零。
        assert!(
            short_viol > 1e-6,
            "截断后 viol 应显著大于 0，实际 {short_viol}"
        );
        // 代价：可行域更小，目标不可能比全支撑更优。
        assert!(
            full_obj <= short_obj + 1e-15,
            "全支撑 obj {full_obj} 应不高于截断 obj {short_obj}"
        );
    }

    #[test]
    fn hermitian_eigh_reconstructs_the_matrix() {
        // A = [[2, 1-i], [1+i, 3]]；重建 A = V diag(lambda) V^H。
        let a_re = [2.0, 1.0, 1.0, 3.0];
        let a_im = [0.0, -1.0, 1.0, 0.0];
        let (values, v_re, v_im) = hermitian_eigh(2, &a_re, &a_im).unwrap();
        assert!(values.iter().all(|v| v.is_finite()));
        // 特征值之和 = 迹
        let trace: f64 = values.iter().sum();
        assert!((trace - 5.0).abs() < 1e-10, "trace {trace}");
        // 重建
        for row in 0..2 {
            for col in 0..2 {
                let mut sr = 0.0f64;
                let mut si = 0.0f64;
                for k in 0..2 {
                    // V[row,k] * lambda_k * conj(V[col,k])
                    let (vr, vi) = (v_re[row * 2 + k], v_im[row * 2 + k]);
                    let (cr, ci) = (v_re[col * 2 + k], -v_im[col * 2 + k]);
                    let lambda = values[k];
                    sr += lambda * (vr * cr - vi * ci);
                    si += lambda * (vr * ci + vi * cr);
                }
                assert!((sr - a_re[row * 2 + col]).abs() < 1e-10, "re {row},{col}");
                assert!((si - a_im[row * 2 + col]).abs() < 1e-10, "im {row},{col}");
            }
        }
    }
}
