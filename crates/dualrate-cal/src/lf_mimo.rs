//! LF MIMO 求解器：3 kHz 域多位置 MIMO FIR 设计。
//!
//! 对每个输入列 i 独立求解 W_LF[s][i][t]（s = 0..S-1, t = 0..T-1，3 kHz 采样），
//! 使 LF 支路声学响应 y_p[k] = C_LP[k] * Σ_s H[p][s][k] * W_s[k] 逼近给定目标
//! targets[i][p][k]（已含 LR4 补偿），同时可选地抑制跨位置空间方差并限制滤波器最大增益。
//!
//! 目标函数（与 Weights 的 J 定义一致）：
//!
//! J(x) = Σ_{p,k} wp·wf[k]·|target[i][p][k] − y_p[k]|²
//!      + μ·Σ_{p,k} wp·wsp[k]·|y_p[k] − ȳ[k]|²
//!      + λ·Σ_{s,t} x_{s,t}²,    ȳ[k] = Σ_p wp·y_p[k],
//!
//! 其中 wp 为归一化位置权重（Σwp = 1；全 0 时等权），wf = freq_weights，
//! wsp = spatial_freq_weights，λ = reg · scale（见 build_plan 中公式），
//! x 为实数抽头向量 [W_0[0..T], ..., W_{S-1}[0..T]]。
//!
//! 实现为实数 CGLS 最小二乘 min ||A x − b||² + λ||x||²：
//! - 目标块：sqrt(wp·wf[k])·(target − y)；
//! - 空间块：sqrt(μ·wp·wsp[k])·(y_p − ȳ)；
//! - 增益惩罚块（IRLS）：sqrt(λg[k,s])·W_s[k] ≈ 0（仅在超限的 (k,s) 上加入）。
//!
//! 频率映射：W_s[k] = rfft(x_s)[k]（长度 M = cfg.lf_fft_len() 的 FFT 半谱，k <= M/2）；
//! k > M/2 的 48 kHz 网格 bin 上 LF 响应为 0（3 kHz 域不可表示），但这些 bin 上 wf > 0 的
//! 目标残差仍以常数行计入 b（对解无影响，只影响 J 与 rel_residual 的分母）。
//!
//! 伴随算子（实数内积）：对 y_p[k] = a_p[k]·W[k]（a_p[k] = C_LP[k]·H[p][s][k]）与实内积
//! Re(Σ conj(r)·y)，W 的伴随源 G[k] = Σ_p conj(a_p[k])·r_p[k]（含权重与块系数）。
//! 由 W[k] = rfft(x)[k] 得抽头伴随：把 G[0..=M/2] 补零（不取共轭镜像）到长度 M，做含 1/M
//! 的逆 FFT 后取实部乘 M：adj_x[t] = M·Re(IFFT_M(G_pad)[t])。单元测试 1 用点积校验之。
//!
//! 正则尺度：λ = reg·scale，
//! scale = mean_{k <= M/2, wf[k]>0}( wf[k]·|C_LP[k]|²·mean_p Σ_s |H[p][s][k]|² ) · M，
//! 其中 ·M 补偿 rfft 未归一化（Parseval：Σ_k |W_k|² ≈ (M/2)·Σ_t x_t²，故 scale 约为
//! 目标块正规算子 AᵀA 在带内量级的两倍）。平均只在 3 kHz 域可表示的 k <= M/2 上取：
//! 联合阶段权重扩展到 17 kHz，若把 k > M/2 的不可控 bin（C_LP 衰减到 ~0）也计入均值，
//! 会把 scale 稀释几个数量级，导致正则失效、增益上限 IRLS 惩罚尺度 gain_scale 过小。
//! 默认 LF 权重在 260 Hz 以上为 0，故标准 LF 阶段与按全部 wf>0 bin 求平均完全一致。
//! 实测 reg=0.01 时：
//! - 平坦 plant / 可逆 MIMO 场景目标误差影响 < 1 dB（仍远优于 −15 dB 门限）；
//! - 深陷波处增益被抑制（reg=0.01 相对 reg=1e-6 可把陷波增益压低 ~5 dB），避免正则失效。
//!
//! 增益上限（硬约束）：cap = 10^(max_gain_db/20)，在 cap_band 内的 3 kHz 网格 bin 上检查
//! |W_s[k]|（对所有 s、输入列 i）。IRLS 外层：首轮无惩罚；若某 (s,k) 超限，则按
//! λg = gain_scale·max((|W|/cap)², 0.5)（gain_scale = 正则尺度 scale）加入惩罚行，
//! 后续轮对仍超限者乘 max((|W|/cap)², 6)，重解 CGLS（每轮从 x=0 重新迭代），
//! 直到满足或达到 gain_rounds。
//! 完成后若仍超出 max_gain_db + 0.2 dB 则返回 Err（不静默违反）。
//!
//! 诊断字段约定（ColumnSolve）：
//! - iterations：各 IRLS 轮 CGLS 迭代次数之和；
//! - rel_residual：最后一轮 CGLS 的相对残差；
//! - converged：最后一轮 CGLS 的收敛标志；
//! - gain_rounds：实际执行的 IRLS 轮数（含验证上限的最后一轮，>= 1）；
//! - max_gain_db：该输入列 cap_band 内所有扬声器的实际最大 |W|（dB，下限截断到 1e-12 ≈ −240 dB）。
//!
//! LfMimoResult.max_gain_db 为所有输入列的最大值；两者都是“实际达到值”，不是设定上限。
//!
//! 位置权重取 opts.position_weights（归一化后），不读取 plants.positions[p].weight
//! （joint 阶段把后者填入 opts.position_weights）。

use std::collections::BTreeMap;

use anyhow::{bail, Result};

use crate::crossover::Crossover;
use crate::linalg::{cgls, CglsOptions, Cx, Fft};
use crate::model::{DualRateConfig, LfSolution, PlantSet, Weights};

/// LF MIMO 求解选项。字段与 joint 阶段的构造逐项对应。
#[derive(Clone, Debug)]
pub struct LfMimoOptions {
    /// 3 kHz 域抽头数（1..=cfg.lf_fft_len()）。
    pub taps: usize,
    /// 每轮 CGLS 最大迭代次数（默认 120）。
    pub max_iterations: usize,
    /// CGLS 收敛容差（按正规方程梯度相对初值判定，默认 1e-4）。
    pub tolerance: f64,
    /// 相对 Tikhonov 正则系数（λ = reg·scale，默认 0.01）。
    pub reg: f64,
    /// [bins] 目标误差权重（非负有限）。
    pub freq_weights: Vec<f64>,
    /// [P] 位置权重（内部归一化；全 0 则等权）。
    pub position_weights: Vec<f64>,
    /// μ：空间方差项权重（0 = 关闭）。
    pub spatial_weight: f64,
    /// [bins] 空间项权重（μ > 0 时长度必须为 bins；μ = 0 时可空）。
    pub spatial_freq_weights: Vec<f64>,
    /// |W_LF| 上限（cap_band 内，dB）。
    pub max_gain_db: f64,
    /// 增益上限检查频带（Hz），要求 0 <= lo < hi。
    pub cap_band: (f64, f64),
    /// 增益上限 IRLS 外层次数（>= 1）。
    pub gain_rounds: usize,
}

impl LfMimoOptions {
    /// 用 cfg 的默认 LF 权重构造选项：taps = cfg.lf_taps、reg = 0.01、μ = 0.8、
    /// 增益上限 24 dB、cap_band = (20, 1400) Hz、gain_rounds = 8、max_iterations = 120、
    /// tolerance = 1e-4。位置权重给单位置默认 [1.0]；多位置时请覆盖 position_weights。
    pub fn from_config(cfg: &DualRateConfig) -> Self {
        let w = Weights::default_for(cfg);
        Self {
            taps: cfg.lf_taps.min(cfg.lf_fft_len()),
            max_iterations: 120,
            tolerance: 1e-4,
            reg: w.lf_reg,
            freq_weights: w.lf_freq,
            position_weights: vec![1.0],
            spatial_weight: w.lf_spatial_weight,
            spatial_freq_weights: w.lf_spatial_freq,
            max_gain_db: w.lf_max_gain_db,
            cap_band: w.lf_cap_band,
            gain_rounds: 8,
        }
    }
}

impl Default for LfMimoOptions {
    fn default() -> Self {
        Self::from_config(&DualRateConfig::default())
    }
}

/// 单输入列的求解诊断。
#[derive(Clone, Debug, Default)]
pub struct ColumnSolve {
    pub input: usize,
    /// 各 IRLS 轮 CGLS 迭代次数之和。
    pub iterations: usize,
    /// 最后一轮 CGLS 的相对残差 ||r||/||b||。
    pub rel_residual: f64,
    /// 最后一轮 CGLS 是否收敛。
    pub converged: bool,
    /// 实际执行的 IRLS 轮数（含最后验证轮，>= 1）。
    pub gain_rounds: usize,
    /// 该列在 cap_band 内所有扬声器上的实际最大 |W|（dB）。
    pub max_gain_db: f64,
}

/// LF MIMO 求解结果。
#[derive(Clone, Debug)]
pub struct LfMimoResult {
    pub solution: LfSolution,
    /// 所有输入列、cap_band 内所有扬声器的实际最大 |W_LF|（dB）。
    pub max_gain_db: f64,
    pub per_input: Vec<ColumnSolve>,
}

/// 求解 LF MIMO FIR：每个输入列独立做加权复数最小二乘（CGLS 实数化）+ 正则 + 增益上限 IRLS。
pub fn solve_lf_mimo(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    targets: &[Vec<Vec<Cx>>],
    opts: &LfMimoOptions,
) -> Result<LfMimoResult> {
    let (wp, cap_bins) = validate_inputs(plants, cfg, xover, targets, opts)?;
    let plan = build_plan(plants, cfg, xover, opts, &wp, cap_bins);
    let n_s = plants.n_speakers;
    let n_i = plants.n_inputs;
    let mut filters: Vec<Vec<Vec<f64>>> = vec![Vec::with_capacity(n_i); n_s];
    let mut per_input = Vec::with_capacity(n_i);
    let mut global_max_db = f64::NEG_INFINITY;
    for i in 0..n_i {
        let (cols, cs) = solve_column(&plan, &targets[i], opts, i)?;
        for (s, col) in cols.into_iter().enumerate() {
            filters[s].push(col);
        }
        global_max_db = global_max_db.max(cs.max_gain_db);
        per_input.push(cs);
    }
    Ok(LfMimoResult {
        solution: LfSolution {
            taps: opts.taps,
            filters,
        },
        max_gain_db: global_max_db,
        per_input,
    })
}

/// 位置权重归一化：和 > 0 则归一化到和为 1；全 0 则等权。
fn normalize_position_weights(weights: &[f64]) -> Vec<f64> {
    let sum: f64 = weights.iter().sum();
    if sum > 0.0 {
        weights.iter().map(|w| w / sum).collect()
    } else {
        vec![1.0 / weights.len().max(1) as f64; weights.len()]
    }
}

/// 3 kHz 网格上落在 cap_band 内的 bin（k <= M/2）。
fn cap_bins_for(cfg: &DualRateConfig, band: (f64, f64)) -> Vec<usize> {
    let m = cfg.lf_fft_len();
    let half = m / 2;
    let fs_lf = cfg.fs_lf();
    let (lo, hi) = band;
    (0..=half)
        .filter(|&k| {
            let f = k as f64 * fs_lf / m as f64;
            f >= lo - 1e-9 && f <= hi + 1e-9
        })
        .collect()
}

/// 输入维度与参数校验；返回归一化位置权重与 cap bin 列表。
fn validate_inputs(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    targets: &[Vec<Vec<Cx>>],
    opts: &LfMimoOptions,
) -> Result<(Vec<f64>, Vec<usize>)> {
    plants.validate(cfg)?;
    if (xover.fs - cfg.fs).abs() > 1e-9 {
        bail!("xover.fs={} 与 cfg.fs={} 不一致", xover.fs, cfg.fs);
    }
    let m = cfg.lf_fft_len();
    if opts.taps == 0 || opts.taps > m {
        bail!(
            "opts.taps={} 必须落在 1..={}（= cfg.lf_fft_len()）",
            opts.taps,
            m
        );
    }
    if opts.max_iterations == 0 {
        bail!("opts.max_iterations 必须 >= 1");
    }
    if !opts.tolerance.is_finite() || opts.tolerance <= 0.0 {
        bail!("opts.tolerance 必须为有限正数（当前 {}）", opts.tolerance);
    }
    if !opts.reg.is_finite() || opts.reg < 0.0 {
        bail!("opts.reg 必须为有限非负数（当前 {}）", opts.reg);
    }
    if !opts.spatial_weight.is_finite() || opts.spatial_weight < 0.0 {
        bail!(
            "opts.spatial_weight 必须为有限非负数（当前 {}）",
            opts.spatial_weight
        );
    }
    if !opts.max_gain_db.is_finite() {
        bail!("opts.max_gain_db 必须为有限数（当前 {}）", opts.max_gain_db);
    }
    if opts.gain_rounds == 0 {
        bail!("opts.gain_rounds 必须 >= 1");
    }
    let (lo, hi) = opts.cap_band;
    if !lo.is_finite() || !hi.is_finite() || lo < 0.0 || hi <= lo {
        bail!(
            "opts.cap_band={:?} 非法：要求 0 <= lo < hi 且有限",
            opts.cap_band
        );
    }
    let bins = cfg.bins();
    let n_p = plants.n_positions();
    let n_i = plants.n_inputs;
    if opts.freq_weights.len() != bins {
        bail!(
            "freq_weights 长度 {} != bins {}",
            opts.freq_weights.len(),
            bins
        );
    }
    if let Some((k, w)) = opts
        .freq_weights
        .iter()
        .enumerate()
        .find(|(_, w)| !w.is_finite() || **w < 0.0)
    {
        bail!("freq_weights[{k}]={w} 非法（须有限非负）");
    }
    if opts.position_weights.len() != n_p {
        bail!(
            "position_weights 长度 {} != P={}",
            opts.position_weights.len(),
            n_p
        );
    }
    if let Some((p, w)) = opts
        .position_weights
        .iter()
        .enumerate()
        .find(|(_, w)| !w.is_finite() || **w < 0.0)
    {
        bail!("position_weights[{p}]={w} 非法（须有限非负）");
    }
    if opts.spatial_weight > 0.0 || !opts.spatial_freq_weights.is_empty() {
        if opts.spatial_freq_weights.len() != bins {
            bail!(
                "spatial_freq_weights 长度 {} != bins {}（μ>0 时必须给出逐 bin 权重）",
                opts.spatial_freq_weights.len(),
                bins
            );
        }
        if let Some((k, w)) = opts
            .spatial_freq_weights
            .iter()
            .enumerate()
            .find(|(_, w)| !w.is_finite() || **w < 0.0)
        {
            bail!("spatial_freq_weights[{k}]={w} 非法（须有限非负）");
        }
    }
    if targets.len() != n_i {
        bail!("targets 输入列数 {} != I={}", targets.len(), n_i);
    }
    for (i, col) in targets.iter().enumerate() {
        if col.len() != n_p {
            bail!("targets[{i}] 位置数 {} != P={}", col.len(), n_p);
        }
        for (p, row) in col.iter().enumerate() {
            if row.len() != bins {
                bail!("targets[{i}][{p}] 长度 {} != bins {}", row.len(), bins);
            }
            if let Some((k, v)) = row
                .iter()
                .enumerate()
                .find(|(_, v)| !v.re.is_finite() || !v.im.is_finite())
            {
                bail!("targets[{i}][{p}][{k}] = {v} 非有限");
            }
        }
    }
    let cap_bins = cap_bins_for(cfg, opts.cap_band);
    if cap_bins.is_empty() {
        bail!(
            "cap_band={:?} 在 3 kHz 网格 [0, {:.1}] Hz 内没有任何 bin",
            opts.cap_band,
            cfg.fs_lf() / 2.0
        );
    }
    let wp = normalize_position_weights(&opts.position_weights);
    Ok((wp, cap_bins))
}

/// 目标残差项：一个活跃 bin 上的 P 个复残差。
struct TgtTerm {
    k: usize,
    /// k <= M/2 时指向 union 系数表；k > M/2 时 y = 0（常数行）。
    u: Option<usize>,
    /// [p] sqrt(wp[p] * wf[k])。
    w: Vec<f64>,
}

/// 空间残差项：一个活跃 bin 上的 P 个复残差。
struct SpTerm {
    k: usize,
    u: usize,
    /// [p] sqrt(μ * wp[p] * wsp[k])。
    w: Vec<f64>,
    /// [p] 归一化位置权重 wp。
    wp: Vec<f64>,
}

/// 增益惩罚行（IRLS）：sqrt_l * W_s[k] ≈ 0。
struct GainRow {
    k: usize,
    s: usize,
    sqrt_l: f64,
}

/// 与输入列无关的算子树：目标/空间块布局、并集 bin 的系数 C_LP·H。
struct BaseOp {
    taps: usize,
    n_s: usize,
    n_p: usize,
    m: usize,
    half: usize,
    tgt: Vec<TgtTerm>,
    sp: Vec<SpTerm>,
    /// 并集 bin（k <= half，按升序）：目标或空间块依赖 W 的 bin。
    union_bins: Vec<usize>,
    /// coeff[u][p][s] = C_LP[k] * H[p][s][k]。
    coeff: Vec<Vec<Vec<Cx>>>,
    sp_off: usize,
    gain_off: usize,
    base_len: usize,
}

impl BaseOp {
    /// A x：把实数抽头 x 映到实数残差向量（目标块、空间块、增益块）。
    fn apply_a(&self, gain: &[GainRow], fft: &Fft, x: &[f64], out: &mut [f64]) {
        let n_s = self.n_s;
        let n_p = self.n_p;
        let taps = self.taps;
        out.fill(0.0);
        let mut wspec: Vec<Vec<Cx>> = Vec::with_capacity(n_s);
        for s in 0..n_s {
            wspec.push(fft.rfft(&x[s * taps..(s + 1) * taps]));
        }
        // 目标块
        for (ti, term) in self.tgt.iter().enumerate() {
            let u = match term.u {
                Some(u) => u,
                None => continue, // k > M/2：y = 0，A 输出 0（b 中保留常数目标）
            };
            let k = term.k;
            for p in 0..n_p {
                let mut y = Cx::new(0.0, 0.0);
                for s in 0..n_s {
                    y += self.coeff[u][p][s] * wspec[s][k];
                }
                let v = y * term.w[p];
                let idx = (ti * n_p + p) * 2;
                out[idx] = v.re;
                out[idx + 1] = v.im;
            }
        }
        // 空间块
        let mut ys = vec![Cx::new(0.0, 0.0); n_p];
        for (ti, term) in self.sp.iter().enumerate() {
            let u = term.u;
            let k = term.k;
            for p in 0..n_p {
                let mut y = Cx::new(0.0, 0.0);
                for s in 0..n_s {
                    y += self.coeff[u][p][s] * wspec[s][k];
                }
                ys[p] = y;
            }
            let mut ybar = Cx::new(0.0, 0.0);
            for p in 0..n_p {
                ybar += ys[p] * term.wp[p];
            }
            for p in 0..n_p {
                let v = (ys[p] - ybar) * term.w[p];
                let idx = self.sp_off + (ti * n_p + p) * 2;
                out[idx] = v.re;
                out[idx + 1] = v.im;
            }
        }
        // 增益惩罚块：sqrt_l * W_s[k]
        for (gi, row) in gain.iter().enumerate() {
            let v = wspec[row.s][row.k] * row.sqrt_l;
            let idx = self.gain_off + gi * 2;
            out[idx] = v.re;
            out[idx + 1] = v.im;
        }
    }

    /// Aᵀ r：伴随算子。必须与 apply_a 精确互伴（测试 1 点积校验）。
    fn apply_adj(&self, gain: &[GainRow], fft: &Fft, r: &[f64], out: &mut [f64]) {
        let n_s = self.n_s;
        let n_p = self.n_p;
        let taps = self.taps;
        let m = self.m;
        let half = self.half;
        out.fill(0.0);
        let n_u = self.union_bins.len();
        // 每个并集 bin 上、对 y_p 的伴随源
        let mut src = vec![vec![Cx::new(0.0, 0.0); n_p]; n_u];
        // 目标块：源 = w_p * r_p
        for (ti, term) in self.tgt.iter().enumerate() {
            let u = match term.u {
                Some(u) => u,
                None => continue,
            };
            for p in 0..n_p {
                let idx = (ti * n_p + p) * 2;
                src[u][p] += Cx::new(r[idx], r[idx + 1]) * term.w[p];
            }
        }
        // 空间块：a_p = w_p * r_p；源 = a_p − wp_p * Σ_q a_q
        let mut a = vec![Cx::new(0.0, 0.0); n_p];
        for (ti, term) in self.sp.iter().enumerate() {
            let u = term.u;
            let mut sum_a = Cx::new(0.0, 0.0);
            for p in 0..n_p {
                let idx = self.sp_off + (ti * n_p + p) * 2;
                a[p] = Cx::new(r[idx], r[idx + 1]) * term.w[p];
                sum_a += a[p];
            }
            for p in 0..n_p {
                src[u][p] += a[p] - sum_a * term.wp[p];
            }
        }
        // 增益块 → G_s[k]
        let mut g = vec![vec![Cx::new(0.0, 0.0); half + 1]; n_s];
        for (gi, row) in gain.iter().enumerate() {
            let idx = self.gain_off + gi * 2;
            g[row.s][row.k] += Cx::new(r[idx], r[idx + 1]) * row.sqrt_l;
        }
        // 系数伴随：G_s[k] += conj(C_LP·H[p][s][k]) · src
        for (u, &k) in self.union_bins.iter().enumerate() {
            for p in 0..n_p {
                let s_val = src[u][p];
                if s_val.re == 0.0 && s_val.im == 0.0 {
                    continue;
                }
                for s in 0..n_s {
                    g[s][k] += self.coeff[u][p][s].conj() * s_val;
                }
            }
        }
        // 抽头伴随：adj_x[t] = M * Re(IFFT_M(G_pad)[t])，G_pad 仅 0..=half 非零
        let mut buf = vec![Cx::new(0.0, 0.0); m];
        for s in 0..n_s {
            buf.fill(Cx::new(0.0, 0.0));
            buf[..=half].copy_from_slice(&g[s][..=half]);
            fft.inverse(&mut buf);
            let base = s * taps;
            for t in 0..taps {
                out[base + t] = m as f64 * buf[t].re;
            }
        }
    }
}

/// 一次 solve 的预计算方案（与输入列无关）。
struct Plan {
    lambda: f64,
    gain_scale: f64,
    op: BaseOp,
    cap_bins: Vec<usize>,
    cap_lin: f64,
    fft: Fft,
}

/// 预计算：活跃 bin 集合、系数表、正则尺度 λ、cap 上限与 FFT。
fn build_plan(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    opts: &LfMimoOptions,
    wp: &[f64],
    cap_bins: Vec<usize>,
) -> Plan {
    let freqs = cfg.freqs();
    let bins = cfg.bins();
    let m = cfg.lf_fft_len();
    let half = m / 2;
    let n_p = plants.n_positions();
    let n_s = plants.n_speakers;
    let (c_lp, _c_hp) = xover.responses(&freqs);

    // 依赖 W 的并集 bin（k <= half）
    let mut used = vec![false; half + 1];
    for k in 0..=half {
        if opts.freq_weights[k] > 0.0 {
            used[k] = true;
        }
        if opts.spatial_weight > 0.0 && opts.spatial_freq_weights[k] > 0.0 {
            used[k] = true;
        }
    }
    let union_bins: Vec<usize> = (0..=half).filter(|&k| used[k]).collect();
    let mut bin_to_u = vec![usize::MAX; half + 1];
    for (u, &k) in union_bins.iter().enumerate() {
        bin_to_u[k] = u;
    }

    // 目标块（所有 wf > 0 的 bin；k > half 的项 u = None，y 恒为 0）
    let mut tgt = Vec::new();
    for k in 0..bins {
        let wf = opts.freq_weights[k];
        if wf <= 0.0 {
            continue;
        }
        let u = if k <= half { Some(bin_to_u[k]) } else { None };
        let w: Vec<f64> = wp.iter().map(|&wpp| (wpp * wf).sqrt()).collect();
        tgt.push(TgtTerm { k, u, w });
    }
    // 空间块（k <= half 且 muji > 0 的 bin）
    let mut sp = Vec::new();
    if opts.spatial_weight > 0.0 {
        for k in 0..=half {
            let ws = opts.spatial_freq_weights[k];
            if ws <= 0.0 {
                continue;
            }
            let w: Vec<f64> = wp
                .iter()
                .map(|&wpp| (opts.spatial_weight * wpp * ws).sqrt())
                .collect();
            sp.push(SpTerm {
                k,
                u: bin_to_u[k],
                w,
                wp: wp.to_vec(),
            });
        }
    }

    // 并集 bin 的系数 a_p,s = C_LP·H
    let mut coeff: Vec<Vec<Vec<Cx>>> = Vec::with_capacity(union_bins.len());
    for &k in &union_bins {
        let mut per_p = Vec::with_capacity(n_p);
        for p in 0..n_p {
            let row: Vec<Cx> = (0..n_s)
                .map(|s| c_lp[k] * plants.positions[p].h[s][k])
                .collect();
            per_p.push(row);
        }
        coeff.push(per_p);
    }

    // 正则尺度：λ = reg · scale，
    // scale = mean_{k <= M/2, wf[k]>0}( wf[k]·|C_LP[k]|²·mean_p Σ_s |H[p][s][k]|² ) · M
    // k > M/2 的 bin 上 LF 无自由度（W 记 0），不参与均值（否则联合阶段 17 kHz 权重会严重稀释 scale）。
    let mut acc = 0.0;
    let mut cnt = 0usize;
    for k in 0..=half {
        let wf = opts.freq_weights[k];
        if wf <= 0.0 {
            continue;
        }
        let mut hs = 0.0;
        for p in 0..n_p {
            for s in 0..n_s {
                hs += plants.positions[p].h[s][k].norm_sqr();
            }
        }
        let hbar = hs / n_p as f64;
        acc += wf * c_lp[k].norm_sqr() * hbar;
        cnt += 1;
    }
    let scale = if cnt > 0 {
        acc / cnt as f64 * m as f64
    } else {
        0.0
    };
    let lambda = opts.reg * scale;
    // 增益惩罚的绝对尺度参照：优先用目标块算子尺度；无目标权重时无超限可能（x=0），给 1 兜底
    let gain_scale = if scale > 1e-30 { scale } else { 1.0 };
    let cap_lin = 10f64.powf(opts.max_gain_db / 20.0);

    let tgt_len = tgt.len() * n_p * 2;
    let sp_len = sp.len() * n_p * 2;
    let op = BaseOp {
        taps: opts.taps,
        n_s,
        n_p,
        m,
        half,
        tgt,
        sp,
        union_bins,
        coeff,
        sp_off: tgt_len,
        gain_off: tgt_len + sp_len,
        base_len: tgt_len + sp_len,
    };
    Plan {
        lambda,
        gain_scale,
        op,
        cap_bins,
        cap_lin,
        fft: Fft::new(m),
    }
}

/// 求解单个输入列：IRLS 外层（增益上限）+ 内层 CGLS。
fn solve_column(
    plan: &Plan,
    targets_i: &[Vec<Cx>],
    opts: &LfMimoOptions,
    input: usize,
) -> Result<(Vec<Vec<f64>>, ColumnSolve)> {
    let base = &plan.op;
    let n = base.n_s * base.taps;
    let n_s = base.n_s;
    let n_p = base.n_p;

    // 目标块右端 b（高 bin k>half 的常数目标也计入；空间块与增益块 b = 0）
    let mut b_base = vec![0.0f64; base.base_len];
    for (ti, term) in base.tgt.iter().enumerate() {
        for p in 0..n_p {
            let v = targets_i[p][term.k] * term.w[p];
            let idx = (ti * n_p + p) * 2;
            b_base[idx] = v.re;
            b_base[idx + 1] = v.im;
        }
    }
    let cgls_opts = CglsOptions {
        max_iterations: opts.max_iterations,
        tolerance: opts.tolerance,
        damping: plan.lambda,
    };

    // (bin, speaker) → 增益惩罚系数 λg
    let mut penalties: BTreeMap<(usize, usize), f64> = BTreeMap::new();
    let mut total_iters = 0usize;
    let mut last_rel = 0.0f64;
    let mut last_converged = false;
    let mut rounds_done = 0usize;
    let mut x = vec![0.0f64; n];
    let mut max_lin = 0.0f64;
    let mut cap_ok = false;

    for round in 0..opts.gain_rounds {
        rounds_done = round + 1;
        let gain: Vec<GainRow> = penalties
            .iter()
            .map(|(&(k, s), &l)| GainRow {
                k,
                s,
                sqrt_l: l.sqrt(),
            })
            .collect();
        let mut b = b_base.clone();
        b.resize(base.base_len + 2 * gain.len(), 0.0);
        let res = cgls(
            n,
            |xv, out| base.apply_a(&gain, &plan.fft, xv, out),
            |rv, out| base.apply_adj(&gain, &plan.fft, rv, out),
            &b,
            &cgls_opts,
        );
        total_iters += res.iterations;
        last_rel = res.rel_residual;
        last_converged = res.converged;
        x = res.x;

        // 评估 cap_band 内所有扬声器的 |W_s[k]|
        let mut wspec: Vec<Vec<Cx>> = Vec::with_capacity(n_s);
        for s in 0..n_s {
            wspec.push(plan.fft.rfft(&x[s * base.taps..(s + 1) * base.taps]));
        }
        let mut ml = 0.0f64;
        for s in 0..n_s {
            for &k in &plan.cap_bins {
                let mag = wspec[s][k].norm();
                if mag > ml {
                    ml = mag;
                }
            }
        }
        max_lin = ml;

        // 收集超限项（相对容差 1e-6，约 8.7e-6 dB）
        let mut violated_now = false;
        let mut updates: Vec<((usize, usize), f64)> = Vec::new();
        for s in 0..n_s {
            for &k in &plan.cap_bins {
                let mag = wspec[s][k].norm();
                if mag <= plan.cap_lin * (1.0 + 1e-6) {
                    continue;
                }
                violated_now = true;
                if round + 1 < opts.gain_rounds {
                    let ratio = mag / plan.cap_lin;
                    // 首轮惩罚直接对齐“把 |W| 压回 cap”的量级：AᵀA 在带内约 gain_scale 量级
                    let base_pen = plan.gain_scale * (ratio * ratio).max(0.5);
                    let old = penalties.get(&(k, s)).copied().unwrap_or(0.0);
                    let grown = if old > 0.0 {
                        (old * (ratio * ratio).max(6.0)).max(base_pen)
                    } else {
                        base_pen
                    };
                    let lim = 1e18 * plan.gain_scale.max(1e-30);
                    updates.push(((k, s), grown.min(lim)));
                }
            }
        }
        if !violated_now {
            cap_ok = true;
            break;
        }
        if round + 1 >= opts.gain_rounds {
            break;
        }
        for (key, val) in updates {
            penalties.insert(key, val);
        }
    }

    let max_db = 20.0 * max_lin.max(1e-12).log10();
    if !cap_ok && max_db > opts.max_gain_db + 0.2 + 1e-9 {
        bail!(
            "LF MIMO 列 {input} 增益上限未满足：实际 {max_db:.3} dB > 上限 {:.3} dB + 0.2 dB（gain_rounds={rounds_done}）",
            opts.max_gain_db
        );
    }

    let mut cols = vec![vec![0.0f64; base.taps]; n_s];
    for (s, col) in cols.iter_mut().enumerate() {
        col.copy_from_slice(&x[s * base.taps..(s + 1) * base.taps]);
    }
    let cs = ColumnSolve {
        input,
        iterations: total_iters,
        rel_residual: last_rel,
        converged: last_converged,
        gain_rounds: rounds_done,
        max_gain_db: max_db,
    };
    Ok((cols, cs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    use crate::model::{
        eval_lf_filters, split_targets, total_response, HfSolution, PositionPlant, TargetCurve,
    };

    // ---------- 测试辅助 ----------

    /// 48 kHz 网格上的纯延迟 + 增益响应（delay 以 48 kHz 采样点计）。
    fn resp(gain: f64, delay48: f64, freqs: &[f64], fs: f64) -> Vec<Cx> {
        freqs
            .iter()
            .map(|&f| Cx::from_polar(gain, -2.0 * PI * f * delay48 / fs))
            .collect()
    }

    /// h[p][s][k] 给定为 [P][S][bins]；I == S。
    fn make_plants(cfg: &DualRateConfig, h: Vec<Vec<Vec<Cx>>>) -> PlantSet {
        let n_s = h[0].len();
        let positions = h
            .into_iter()
            .enumerate()
            .map(|(p, hp)| PositionPlant {
                name: format!("P{p}"),
                weight: 1.0,
                h: hp,
            })
            .collect();
        PlantSet {
            positions,
            n_speakers: n_s,
            n_inputs: n_s,
            n_hf_speakers: n_s,
            freqs: cfg.freqs(),
            fs: cfg.fs,
        }
    }

    /// 默认 LF 目标 T_LF = T·C_LP/(C_LP+C_HP)（平坦 0 dB、目标延迟 target_delay）。
    fn flat_lf_target(cfg: &DualRateConfig, xover: &Crossover) -> Vec<Cx> {
        let target = TargetCurve::flat(&cfg.freqs(), 0.0, cfg.target_delay);
        let (t_lf, _) = split_targets(&target, cfg, xover);
        t_lf
    }

    /// 目标误差默认选项（taps 可指定；权重取 Weights::default_for 的 LF 权重）。
    fn base_opts(cfg: &DualRateConfig, taps: usize) -> LfMimoOptions {
        let w = Weights::default_for(cfg);
        LfMimoOptions {
            taps,
            max_iterations: 160,
            tolerance: 1e-5,
            reg: 0.01,
            freq_weights: w.lf_freq,
            position_weights: vec![1.0],
            spatial_weight: 0.0,
            spatial_freq_weights: w.lf_spatial_freq,
            max_gain_db: 24.0,
            cap_band: (20.0, 1400.0),
            gain_rounds: 8,
        }
    }

    /// 以 total_response（LF 解 + identity HF）求 LF 支路贡献 [p][i][k]。
    fn lf_out(
        plants: &PlantSet,
        cfg: &DualRateConfig,
        xover: &Crossover,
        lf: &LfSolution,
    ) -> Vec<Vec<Vec<Cx>>> {
        let hf = HfSolution::identity(cfg, plants.n_hf_speakers);
        let tr = total_response(plants, lf, &hf, xover, cfg).expect("total_response");
        tr.lf
    }

    /// 按 wp·wf 加权的目标相对误差（dB）：10·log10(Σ w|target−y|² / Σ w|target|²)。
    fn weighted_err_db(
        cfg: &DualRateConfig,
        y: &[Vec<Vec<Cx>>],
        targets: &[Vec<Vec<Cx>>],
        wf: &[f64],
        wp: &[f64],
    ) -> f64 {
        let n_p = y.len();
        let n_i = y[0].len();
        let mut err = 0.0;
        let mut tgt = 0.0;
        for k in 0..cfg.bins() {
            if wf[k] <= 0.0 {
                continue;
            }
            for p in 0..n_p {
                for i in 0..n_i {
                    let w = wp[p] * wf[k];
                    let e = targets[i][p][k] - y[p][i][k];
                    err += w * e.norm_sqr();
                    tgt += w * targets[i][p][k].norm_sqr();
                }
            }
        }
        10.0 * (err / tgt.max(1e-30)).log10()
    }

    /// 单位置、频带内（跨输入）的相对目标误差（dB）。
    fn pos_err_db(
        cfg: &DualRateConfig,
        y: &[Vec<Vec<Cx>>],
        targets: &[Vec<Vec<Cx>>],
        band: (f64, f64),
        p: usize,
    ) -> f64 {
        let freqs = cfg.freqs();
        let n_i = y[0].len();
        let mut err = 0.0;
        let mut tgt = 0.0;
        for k in 0..cfg.bins() {
            if freqs[k] < band.0 - 1e-9 || freqs[k] > band.1 + 1e-9 {
                continue;
            }
            for i in 0..n_i {
                let e = targets[i][p][k] - y[p][i][k];
                err += e.norm_sqr();
                tgt += targets[i][p][k].norm_sqr();
            }
        }
        10.0 * (err / tgt.max(1e-30)).log10()
    }

    /// 跨位置幅度 dB 的标准差（按 wp 加权），在频带内对频点与输入取平均。
    fn spatial_std_db(
        cfg: &DualRateConfig,
        y: &[Vec<Vec<Cx>>],
        band: (f64, f64),
        wp: &[f64],
    ) -> f64 {
        let freqs = cfg.freqs();
        let n_p = y.len();
        let n_i = y[0].len();
        let mut sum: f64 = 0.0;
        let mut cnt: f64 = 0.0;
        for k in 0..cfg.bins() {
            if freqs[k] < band.0 - 1e-9 || freqs[k] > band.1 + 1e-9 {
                continue;
            }
            for i in 0..n_i {
                let mut mean = 0.0;
                for p in 0..n_p {
                    mean += wp[p] * 20.0 * y[p][i][k].norm().max(1e-12).log10();
                }
                let mut var = 0.0;
                for p in 0..n_p {
                    let d = 20.0 * y[p][i][k].norm().max(1e-12).log10() - mean;
                    var += wp[p] * d * d;
                }
                sum += var.sqrt();
                cnt += 1.0;
            }
        }
        sum / cnt.max(1.0)
    }

    fn peak_index(v: &[f64]) -> usize {
        let mut best = 0usize;
        for t in 1..v.len() {
            if v[t].abs() > v[best].abs() {
                best = t;
            }
        }
        best
    }

    /// 独立评估 cap_band 内最大 |W|（dB）：直接对 filters 做 FFT，不经过求解器内部状态。
    fn measure_max_gain_db(lf: &LfSolution, cfg: &DualRateConfig, band: (f64, f64)) -> f64 {
        let w = eval_lf_filters(lf, cfg).expect("eval_lf_filters");
        let m = cfg.lf_fft_len();
        let fs_lf = cfg.fs_lf();
        let mut max_db = f64::NEG_INFINITY;
        for s in 0..w.len() {
            for i in 0..w[s].len() {
                for k in 0..=m / 2 {
                    let f = k as f64 * fs_lf / m as f64;
                    if f < band.0 - 1e-9 || f > band.1 + 1e-9 {
                        continue;
                    }
                    let db = 20.0 * w[s][i][k].norm().max(1e-12).log10();
                    if db > max_db {
                        max_db = db;
                    }
                }
            }
        }
        max_db
    }

    // ---------- 测试 1：伴随点积校验 ----------

    #[test]
    fn adjoint_dot_product_matches() {
        let cfg = DualRateConfig::default();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let freqs = cfg.freqs();
        let bins = cfg.bins();
        let plants = make_plants(
            &cfg,
            vec![
                vec![
                    resp(0.7, 80.0, &freqs, cfg.fs),
                    resp(0.35, 140.0, &freqs, cfg.fs),
                ],
                vec![
                    resp(0.5, 110.0, &freqs, cfg.fs),
                    resp(0.8, 60.0, &freqs, cfg.fs),
                ],
            ],
        );
        let m = cfg.lf_fft_len();
        let half = m / 2;
        let mut wf = vec![0.0; bins];
        for k in 0..bins {
            let f = freqs[k];
            if (25.0..=260.0).contains(&f) {
                wf[k] = 0.8 + 0.2 * ((k as f64) * 0.1).sin().abs();
            }
        }
        // 额外给 k > M/2 的高 bin 置权重，验证高 bin 常数目标行不影响伴随恒等式
        for k in (half + 5)..(half + 12) {
            wf[k] = 1.0;
        }
        let mut wsp = vec![0.0; bins];
        for k in 0..=half {
            if (20.0..=300.0).contains(&freqs[k]) {
                wsp[k] = 1.0 + 0.3 * ((k as f64) * 0.2).cos().abs();
            }
        }
        let mut opts = base_opts(&cfg, 64);
        opts.freq_weights = wf;
        opts.position_weights = vec![0.4, 0.6];
        opts.spatial_weight = 0.7;
        opts.spatial_freq_weights = wsp;
        opts.reg = 0.02;
        opts.max_gain_db = 20.0;
        let wp = vec![0.4, 0.6]; // 已归一化
        let cap_bins = cap_bins_for(&cfg, opts.cap_band);
        let plan = build_plan(&plants, &cfg, &xover, &opts, &wp, cap_bins);
        // 增益惩罚行（含不属于目标/空间活跃集的 bin，验证独立通路）
        let gain = vec![
            GainRow {
                k: 10,
                s: 0,
                sqrt_l: 0.8,
            },
            GainRow {
                k: 40,
                s: 1,
                sqrt_l: 2.3,
            },
            GainRow {
                k: 200,
                s: 0,
                sqrt_l: 0.3,
            },
        ];
        let n = 2 * 64;
        let mlen = plan.op.base_len + 2 * gain.len();
        // 确定性伪随机
        let mut seed: u64 = 0x1234_5678_9abc_def0;
        let mut rnd = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((seed >> 33) as f64) / ((1u64 << 31) as f64) - 1.0
        };
        let x: Vec<f64> = (0..n).map(|_| rnd()).collect();
        let r: Vec<f64> = (0..mlen).map(|_| rnd()).collect();
        let mut ax = vec![0.0; mlen];
        plan.op.apply_a(&gain, &plan.fft, &x, &mut ax);
        let mut atr = vec![0.0; n];
        plan.op.apply_adj(&gain, &plan.fft, &r, &mut atr);
        let lhs: f64 = ax.iter().zip(&r).map(|(a, b)| a * b).sum();
        let rhs: f64 = x.iter().zip(&atr).map(|(a, b)| a * b).sum();
        let denom = lhs.abs().max(rhs.abs()).max(1.0);
        assert!(
            (lhs - rhs).abs() / denom < 1e-9,
            "伴随点积不匹配: <Ax,r>={lhs}, <x,A^T r>={rhs}, rel={}",
            (lhs - rhs).abs() / denom
        );
        // 保证测试有区分度（点积不能接近 0）
        assert!(lhs.abs() > 1e-3, "点积过小，缺乏区分度: {lhs}");
    }

    // ---------- 测试 2：单位置 1 扬声器平坦 plant 还原目标 ----------

    #[test]
    fn single_position_flat_plant_restores_target() {
        let cfg = DualRateConfig::default();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let freqs = cfg.freqs();
        let d0 = 64.0; // 48 kHz 采样点（= 4 个 3 kHz 样本）
        let plants = make_plants(&cfg, vec![vec![resp(0.5, d0, &freqs, cfg.fs)]]);
        let t_lf = flat_lf_target(&cfg, &xover);
        let targets = vec![vec![t_lf.clone()]];
        let opts = base_opts(&cfg, 512);
        let res = solve_lf_mimo(&plants, &cfg, &xover, &targets, &opts).expect("solve");
        assert_eq!(res.per_input.len(), 1);
        assert_eq!(res.solution.taps, 512);
        assert_eq!(res.solution.filters.len(), 1);
        assert_eq!(res.solution.filters[0].len(), 1);
        assert_eq!(res.solution.filters[0][0].len(), 512);

        let wp = [1.0];
        let y = lf_out(&plants, &cfg, &xover, &res.solution);
        let e_solved = weighted_err_db(&cfg, &y, &targets, &opts.freq_weights, &wp);
        let y_id = lf_out(&plants, &cfg, &xover, &LfSolution::identity(&cfg, 1, 1));
        let e_id = weighted_err_db(&cfg, &y_id, &targets, &opts.freq_weights, &wp);
        assert!(
            e_id > -6.0,
            "identity 误差应较大（约 0 dB），实际 {e_id:.2} dB"
        );
        assert!(
            e_solved < -15.0,
            "平坦 plant 目标误差应 < -15 dB，实际 {e_solved:.2} dB（identity {e_id:.2} dB）"
        );
        assert!(
            e_solved < e_id - 10.0,
            "相对 identity 应明显改善：solved {e_solved:.2} dB vs identity {e_id:.2} dB"
        );

        // 脉冲峰值：理想 W ≈ 2·e^{-j2πk(t0)/M}/(LR4 全通)，主延迟 ≈ (target_delay − d0)/16 = 60 个 3 kHz 样本
        // （LR4 全通逆引入负群延迟，峰位略小于 60，允许较宽范围）
        let peak = peak_index(&res.solution.filters[0][0]);
        assert!(
            (40..=80).contains(&peak),
            "脉冲峰值应在期望延迟附近（约 60），实际 {peak}"
        );

        // 增益上限：理想增益 ≈ 2（6 dB），远低于 24 dB
        let measured = measure_max_gain_db(&res.solution, &cfg, opts.cap_band);
        assert!(
            (measured - res.max_gain_db).abs() < 1e-6,
            "max_gain_db 报告与实测不一致"
        );
        assert!(
            measured <= opts.max_gain_db + 0.1,
            "增益 {measured:.2} dB 超上限"
        );
        assert!(
            (4.0..=10.0).contains(&measured),
            "平坦 0.5 plant 的增益应约 6 dB，实际 {measured:.2} dB"
        );
        assert_eq!(res.per_input[0].gain_rounds, 1, "无超限时应只跑 1 轮");
        assert!(res.per_input[0].iterations > 0);
    }

    // ---------- 测试 3：2 扬声器 × 2 位置 MIMO 改善目标误差与空间标准差 ----------

    #[test]
    fn mimo_two_speakers_two_positions_improves() {
        let cfg = DualRateConfig::default();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let freqs = cfg.freqs();
        // 位置 0：s0 很强、s1 较弱；位置 1：s0 很弱、s1 很强（跨位置灵敏度差异大）。
        let plants = make_plants(
            &cfg,
            vec![
                vec![
                    resp(1.0, 64.0, &freqs, cfg.fs),
                    resp(0.5, 160.0, &freqs, cfg.fs),
                ],
                vec![
                    resp(0.3, 96.0, &freqs, cfg.fs),
                    resp(0.9, 48.0, &freqs, cfg.fs),
                ],
            ],
        );
        let t_lf = flat_lf_target(&cfg, &xover);
        let targets = vec![
            vec![t_lf.clone(), t_lf.clone()],
            vec![t_lf.clone(), t_lf.clone()],
        ];
        let mut opts = base_opts(&cfg, 512);
        opts.position_weights = vec![1.0, 1.0];
        opts.spatial_weight = 0.5;
        opts.spatial_freq_weights = Weights::default_for(&cfg).lf_spatial_freq;
        let res = solve_lf_mimo(&plants, &cfg, &xover, &targets, &opts).expect("solve");
        let wp = [0.5, 0.5];
        let y = lf_out(&plants, &cfg, &xover, &res.solution);
        let e_solved = weighted_err_db(&cfg, &y, &targets, &opts.freq_weights, &wp);
        let y_id = lf_out(&plants, &cfg, &xover, &LfSolution::identity(&cfg, 2, 2));
        let e_id = weighted_err_db(&cfg, &y_id, &targets, &opts.freq_weights, &wp);
        let band = (25.0, 150.0);
        let std_solved = spatial_std_db(&cfg, &y, band, &wp);
        let std_id = spatial_std_db(&cfg, &y_id, band, &wp);
        assert!(
            e_solved < e_id - 10.0 && e_solved < -10.0,
            "MIMO 目标误差应显著下降：solved {e_solved:.2} dB vs identity {e_id:.2} dB"
        );
        assert!(
            std_solved < 0.5 * std_id && std_solved < 1.0,
            "空间标准差应显著下降：solved {std_solved:.2} dB vs identity {std_id:.2} dB"
        );
        assert!(
            res.max_gain_db <= opts.max_gain_db + 0.1 && res.max_gain_db > 0.0,
            "实际最大增益 {} dB 应在 (0, 24] 内",
            res.max_gain_db
        );
        assert_eq!(res.per_input.len(), 2);
        assert!(res.per_input.iter().all(|c| c.gain_rounds == 1));
        assert!(measure_max_gain_db(&res.solution, &cfg, opts.cap_band) <= opts.max_gain_db + 0.1);
    }

    // ---------- 测试 4a：逐位置权重生效 ----------

    #[test]
    fn position_weights_select_which_position_is_optimized() {
        let cfg = DualRateConfig::default();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let freqs = cfg.freqs();
        // 单位置 1 扬声器：位置 1 增益仅 0.15 且延迟不同（与位置 0 差异大，单一滤波器难以兼顾）。
        let plants = make_plants(
            &cfg,
            vec![
                vec![resp(0.5, 64.0, &freqs, cfg.fs)],
                vec![resp(0.15, 320.0, &freqs, cfg.fs)],
            ],
        );
        let t_lf = flat_lf_target(&cfg, &xover);
        let targets = vec![vec![t_lf.clone(), t_lf.clone()]];
        let band = (25.0, 150.0);

        // 只优化位置 0
        let mut o0 = base_opts(&cfg, 512);
        o0.position_weights = vec![1.0, 0.0];
        let r0 = solve_lf_mimo(&plants, &cfg, &xover, &targets, &o0).expect("solve wp=[1,0]");
        let y0 = lf_out(&plants, &cfg, &xover, &r0.solution);
        let e0_p0 = pos_err_db(&cfg, &y0, &targets, band, 0);
        let e0_p1 = pos_err_db(&cfg, &y0, &targets, band, 1);
        assert!(
            e0_p0 < -15.0,
            "wp=[1,0] 位置 0 应被优化好，实际 {e0_p0:.2} dB"
        );
        assert!(
            e0_p1 > -6.0,
            "wp=[1,0] 位置 1 不应被优化，实际 {e0_p1:.2} dB"
        );
        assert!(
            e0_p1 > e0_p0 + 10.0,
            "wp=[1,0]：位置 0 ({e0_p0:.2} dB) 应远优于位置 1 ({e0_p1:.2} dB)"
        );

        // 只优化位置 1
        let mut o1 = base_opts(&cfg, 512);
        o1.position_weights = vec![0.0, 1.0];
        let r1 = solve_lf_mimo(&plants, &cfg, &xover, &targets, &o1).expect("solve wp=[0,1]");
        let y1 = lf_out(&plants, &cfg, &xover, &r1.solution);
        let e1_p0 = pos_err_db(&cfg, &y1, &targets, band, 0);
        let e1_p1 = pos_err_db(&cfg, &y1, &targets, band, 1);
        assert!(
            e1_p1 < -15.0,
            "wp=[0,1] 位置 1 应被优化好，实际 {e1_p1:.2} dB"
        );
        assert!(
            e1_p0 > -6.0,
            "wp=[0,1] 位置 0 不应被优化，实际 {e1_p0:.2} dB"
        );
        assert!(
            e1_p0 > e1_p1 + 10.0,
            "wp=[0,1]：位置 1 ({e1_p1:.2} dB) 应远优于位置 0 ({e1_p0:.2} dB)"
        );

        // 全 0 位置权重 → 等权（与 [1,1] 等价）：两位置都参与折中，目标误差介于两者之间
        let mut oz = base_opts(&cfg, 512);
        oz.position_weights = vec![0.0, 0.0];
        let rz = solve_lf_mimo(&plants, &cfg, &xover, &targets, &oz).expect("solve wp=[0,0]");
        let yz = lf_out(&plants, &cfg, &xover, &rz.solution);
        let ez = weighted_err_db(&cfg, &yz, &targets, &oz.freq_weights, &[0.5, 0.5]);
        assert!(ez.is_finite(), "全 0 位置权重应退化为等权并正常求解");
    }

    // ---------- 测试 4b：逐频权重生效 ----------

    #[test]
    fn freq_weights_select_which_band_is_optimized() {
        let cfg = DualRateConfig::default();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let freqs = cfg.freqs();
        let bins = cfg.bins();
        // 64–98 Hz 的 plant 灵敏度只有 0.2（其余 0.5）；目标仍为 0 dB 平坦 → 该带理想增益约 5 倍。
        // 带宽约 35 Hz（12 个 bin），使 512 抽头 FIR 能实际建立该增益。
        let mut h = resp(0.5, 64.0, &freqs, cfg.fs);
        for k in 0..bins {
            if (64.0..=98.0).contains(&freqs[k]) {
                h[k] = Cx::from_polar(0.2, -2.0 * PI * freqs[k] * 64.0 / cfg.fs);
            }
        }
        let plants = make_plants(&cfg, vec![vec![h]]);
        let t_lf = flat_lf_target(&cfg, &xover);
        let targets = vec![vec![t_lf.clone()]];
        let mut opts = base_opts(&cfg, 512);
        opts.max_gain_db = 30.0;
        let notch = (62.0, 100.0);
        let low = (30.0, 50.0);

        // A：默认权重（94–106 Hz 也参与优化）
        let ra = solve_lf_mimo(&plants, &cfg, &xover, &targets, &opts).expect("solve A");
        let ya = lf_out(&plants, &cfg, &xover, &ra.solution);
        let ea_notch = pos_err_db(&cfg, &ya, &targets, notch, 0);
        let ea_low = pos_err_db(&cfg, &ya, &targets, low, 0);

        // B：把 56–106 Hz 的目标权重置 0（陷波带及其余量不参与优化）
        let mut opts_b = opts.clone();
        for k in 0..bins {
            if (56.0..=106.0).contains(&freqs[k]) {
                opts_b.freq_weights[k] = 0.0;
            }
        }
        let rb = solve_lf_mimo(&plants, &cfg, &xover, &targets, &opts_b).expect("solve B");
        let yb = lf_out(&plants, &cfg, &xover, &rb.solution);
        let eb_notch = pos_err_db(&cfg, &yb, &targets, notch, 0);
        let eb_low = pos_err_db(&cfg, &yb, &targets, low, 0);

        assert!(
            ea_notch < -12.0,
            "带权重时陷波带应被补偿（< -12 dB），实际 {ea_notch:.2} dB"
        );
        assert!(
            eb_notch > -6.0 && eb_notch > ea_notch + 8.0,
            "权重置 0 后陷波带不应被优化：A {ea_notch:.2} dB vs B {eb_notch:.2} dB"
        );
        assert!(
            ea_low < -15.0 && eb_low < -15.0,
            "低带（30–60 Hz）在两种权重下都应被优化：A {ea_low:.2} dB, B {eb_low:.2} dB"
        );
    }

    // ---------- 测试 5：增益上限（深陷波 plant + 大目标） ----------

    #[test]
    fn gain_cap_is_enforced_and_trades_error() {
        let cfg = DualRateConfig::default();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let freqs = cfg.freqs();
        let bins = cfg.bins();
        // 64–98 Hz 深陷波：H = 0.06（其余 0.5）；目标仍为 0 dB → 该带需要约 25 dB 增益。
        // 带宽取约 35 Hz（12 个 bin），使 512 抽头 FIR 能实际建立该增益（过窄时受时窗平滑限制，
        // 无上限解也只能到 ~12 dB，无法区分“上限起作用”）。reg=0.01 时正则化后无上限增益约 17-18 dB。
        let mut h = resp(0.5, 64.0, &freqs, cfg.fs);
        for k in 0..bins {
            if (64.0..=98.0).contains(&freqs[k]) {
                h[k] = Cx::from_polar(0.06, -2.0 * PI * freqs[k] * 64.0 / cfg.fs);
            }
        }
        let plants = make_plants(&cfg, vec![vec![h]]);
        let t_lf = flat_lf_target(&cfg, &xover);
        let targets = vec![vec![t_lf.clone()]];
        let notch = (62.0, 100.0);
        let wp = [1.0];

        // 有上限：12 dB
        let mut capped = base_opts(&cfg, 512);
        capped.max_gain_db = 12.0;
        capped.gain_rounds = 8;
        let rc = solve_lf_mimo(&plants, &cfg, &xover, &targets, &capped).expect("capped solve");
        // 无上限（60 dB，实际不会达到）：误差更小但增益超限
        let mut open = base_opts(&cfg, 512);
        open.max_gain_db = 60.0;
        open.gain_rounds = 2;
        let ro = solve_lf_mimo(&plants, &cfg, &xover, &targets, &open).expect("open solve");

        let meas_c = measure_max_gain_db(&rc.solution, &cfg, capped.cap_band);
        let meas_o = measure_max_gain_db(&ro.solution, &cfg, open.cap_band);
        assert!((meas_c - rc.max_gain_db).abs() < 1e-6);
        assert!((meas_o - ro.max_gain_db).abs() < 1e-6);
        assert!(
            rc.max_gain_db <= capped.max_gain_db + 0.1,
            "有上限解实际最大增益 {:.3} dB 应 <= 12.1 dB",
            rc.max_gain_db
        );
        assert!(
            meas_c <= capped.max_gain_db + 0.1,
            "独立评估的最大增益 {meas_c:.3} dB 应 <= 12.1 dB"
        );
        assert!(
            ro.max_gain_db > capped.max_gain_db + 3.0,
            "无上限解应明显超限：actual {:.2} dB vs cap 12 dB",
            ro.max_gain_db
        );
        assert!(
            rc.per_input[0].gain_rounds >= 2,
            "有上限解应经历 >= 2 轮 IRLS，实际 {}",
            rc.per_input[0].gain_rounds
        );
        assert!(
            rc.per_input[0].gain_rounds <= capped.gain_rounds,
            "IRLS 轮数不应超过 gain_rounds"
        );

        let yc = lf_out(&plants, &cfg, &xover, &rc.solution);
        let yo = lf_out(&plants, &cfg, &xover, &ro.solution);
        let ec_notch = pos_err_db(&cfg, &yc, &targets, notch, 0);
        let eo_notch = pos_err_db(&cfg, &yo, &targets, notch, 0);
        let ec_all = weighted_err_db(&cfg, &yc, &targets, &capped.freq_weights, &wp);
        let eo_all = weighted_err_db(&cfg, &yo, &targets, &open.freq_weights, &wp);
        assert!(
            eo_notch < ec_notch - 3.0,
            "无上限解在陷波带误差应明显更小：open {eo_notch:.2} dB vs capped {ec_notch:.2} dB"
        );
        assert!(
            eo_all < ec_all,
            "无上限解总加权误差应更小：open {eo_all:.2} dB vs capped {ec_all:.2} dB"
        );
        assert!(
            ec_all < 0.0,
            "有上限解总加权误差仍应优于 identity（实际 {ec_all:.2} dB）"
        );
    }

    // ---------- 测试 6：μ 空间项效果（两位置模态反相） ----------

    #[test]
    fn spatial_term_trades_target_error_for_position_consistency() {
        let cfg = DualRateConfig::default();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let freqs = cfg.freqs();
        // 两位置模态反相：位置 1 的扬声器 1 与位置 0 反号；扬声器 0 同相。
        // 位置 1 的目标为位置 0 的 0.5 倍（−6 dB）：
        //   μ=0 时 2×2 plant 可精确匹配，但两位置幅度不同 → 幅度 std ≈ 3.0 dB；
        //   μ 大时空间项把 y_0、y_1 拉向相同（U1→0），std 下降而目标误差上升（trade-off）。
        let plants = make_plants(
            &cfg,
            vec![
                vec![
                    resp(0.5, 64.0, &freqs, cfg.fs),
                    resp(0.5, 64.0, &freqs, cfg.fs),
                ],
                vec![
                    resp(0.5, 64.0, &freqs, cfg.fs),
                    resp(-0.5, 64.0, &freqs, cfg.fs),
                ],
            ],
        );
        let t_lf = flat_lf_target(&cfg, &xover);
        let t_half: Vec<Cx> = t_lf.iter().map(|v| *v * 0.5).collect();
        let targets = vec![
            vec![t_lf.clone(), t_half.clone()],
            vec![t_lf.clone(), t_half.clone()],
        ];
        let wp = [0.5, 0.5];
        let band = (25.0, 150.0);

        let mut o0 = base_opts(&cfg, 512);
        o0.position_weights = vec![1.0, 1.0];
        o0.spatial_weight = 0.0;
        let r0 = solve_lf_mimo(&plants, &cfg, &xover, &targets, &o0).expect("solve mu=0");
        let y0 = lf_out(&plants, &cfg, &xover, &r0.solution);
        let e0 = weighted_err_db(&cfg, &y0, &targets, &o0.freq_weights, &wp);
        let std0 = spatial_std_db(&cfg, &y0, band, &wp);

        let mut om = base_opts(&cfg, 512);
        om.position_weights = vec![1.0, 1.0];
        om.spatial_weight = 100.0;
        om.spatial_freq_weights = Weights::default_for(&cfg).lf_spatial_freq;
        let rm = solve_lf_mimo(&plants, &cfg, &xover, &targets, &om).expect("solve mu=100");
        let ym = lf_out(&plants, &cfg, &xover, &rm.solution);
        let em = weighted_err_db(&cfg, &ym, &targets, &om.freq_weights, &wp);
        let stdm = spatial_std_db(&cfg, &ym, band, &wp);

        assert!(
            e0 < -20.0,
            "μ=0 时 2×2 可逆 plant 应能精确匹配目标（< -20 dB），实际 {e0:.2} dB"
        );
        assert!(
            (2.0..=4.0).contains(&std0),
            "μ=0 时两位置目标幅度差 6.02 dB → std 应约 3.0 dB，实际 {std0:.2} dB"
        );
        assert!(
            stdm < 0.25 * std0 && stdm < 0.8,
            "μ 大时应显著降低跨位置幅度 std：μ=0 {std0:.2} dB → μ=100 {stdm:.2} dB"
        );
        assert!(
            em > e0 + 5.0,
            "μ 大时目标误差应上升（trade-off）：μ=0 {e0:.2} dB → μ=100 {em:.2} dB"
        );
        assert!(
            em < 0.0,
            "μ=100 的目标误差仍应优于 identity（实际 {em:.2} dB）"
        );
        assert!(rm.max_gain_db <= om.max_gain_db + 0.1);
    }

    // ---------- 测试 7：输入校验错误 ----------

    #[test]
    fn invalid_inputs_return_err() {
        let cfg = DualRateConfig::default();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let freqs = cfg.freqs();
        let bins = cfg.bins();
        let plants = make_plants(&cfg, vec![vec![resp(0.5, 64.0, &freqs, cfg.fs)]]);
        let zero_targets = vec![vec![vec![Cx::new(0.0, 0.0); bins]]];
        let base = base_opts(&cfg, 512);

        // 基准应成功
        assert!(solve_lf_mimo(&plants, &cfg, &xover, &zero_targets, &base).is_ok());

        // taps 越界
        let mut o = base.clone();
        o.taps = 0;
        assert!(
            solve_lf_mimo(&plants, &cfg, &xover, &zero_targets, &o).is_err(),
            "taps=0"
        );
        let mut o = base.clone();
        o.taps = cfg.lf_fft_len() + 1;
        assert!(
            solve_lf_mimo(&plants, &cfg, &xover, &zero_targets, &o).is_err(),
            "taps>M"
        );

        // 权重长度 / 负值
        let mut o = base.clone();
        o.freq_weights.pop();
        assert!(
            solve_lf_mimo(&plants, &cfg, &xover, &zero_targets, &o).is_err(),
            "freq_weights 长度"
        );
        let mut o = base.clone();
        o.freq_weights[10] = -1.0;
        assert!(
            solve_lf_mimo(&plants, &cfg, &xover, &zero_targets, &o).is_err(),
            "freq_weights 负值"
        );
        let mut o = base.clone();
        o.freq_weights[10] = f64::NAN;
        assert!(
            solve_lf_mimo(&plants, &cfg, &xover, &zero_targets, &o).is_err(),
            "freq_weights NaN"
        );
        let mut o = base.clone();
        o.position_weights = vec![1.0, 1.0];
        assert!(
            solve_lf_mimo(&plants, &cfg, &xover, &zero_targets, &o).is_err(),
            "position_weights 长度"
        );
        let mut o = base.clone();
        o.position_weights = vec![-0.5];
        assert!(
            solve_lf_mimo(&plants, &cfg, &xover, &zero_targets, &o).is_err(),
            "position_weights 负值"
        );

        // 空间权重
        let mut o = base.clone();
        o.spatial_weight = 1.0;
        o.spatial_freq_weights = vec![1.0; 3];
        assert!(
            solve_lf_mimo(&plants, &cfg, &xover, &zero_targets, &o).is_err(),
            "μ>0 空间权重长度"
        );
        let mut o = base.clone();
        o.spatial_weight = -0.1;
        assert!(
            solve_lf_mimo(&plants, &cfg, &xover, &zero_targets, &o).is_err(),
            "μ 负值"
        );
        let mut o = base.clone();
        o.spatial_weight = 1.0;
        o.spatial_freq_weights = base.spatial_freq_weights.clone();
        o.spatial_freq_weights[10] = -2.0;
        assert!(
            solve_lf_mimo(&plants, &cfg, &xover, &zero_targets, &o).is_err(),
            "空间权重负值"
        );

        // 其它选项
        let mut o = base.clone();
        o.gain_rounds = 0;
        assert!(
            solve_lf_mimo(&plants, &cfg, &xover, &zero_targets, &o).is_err(),
            "gain_rounds=0"
        );
        let mut o = base.clone();
        o.max_iterations = 0;
        assert!(
            solve_lf_mimo(&plants, &cfg, &xover, &zero_targets, &o).is_err(),
            "max_iterations=0"
        );
        let mut o = base.clone();
        o.tolerance = 0.0;
        assert!(
            solve_lf_mimo(&plants, &cfg, &xover, &zero_targets, &o).is_err(),
            "tolerance=0"
        );
        let mut o = base.clone();
        o.reg = -0.01;
        assert!(
            solve_lf_mimo(&plants, &cfg, &xover, &zero_targets, &o).is_err(),
            "reg 负值"
        );
        let mut o = base.clone();
        o.cap_band = (1400.0, 20.0);
        assert!(
            solve_lf_mimo(&plants, &cfg, &xover, &zero_targets, &o).is_err(),
            "cap_band 反序"
        );
        let mut o = base.clone();
        o.cap_band = (1600.0, 1800.0);
        assert!(
            solve_lf_mimo(&plants, &cfg, &xover, &zero_targets, &o).is_err(),
            "cap_band 无 bin"
        );

        // targets 维度 / 非有限
        let two_cols = vec![zero_targets[0].clone(), zero_targets[0].clone()];
        assert!(
            solve_lf_mimo(&plants, &cfg, &xover, &two_cols, &base).is_err(),
            "targets 列数"
        );
        let two_pos = vec![vec![zero_targets[0][0].clone(), zero_targets[0][0].clone()]];
        assert!(
            solve_lf_mimo(&plants, &cfg, &xover, &two_pos, &base).is_err(),
            "targets 位置数"
        );
        let mut short = zero_targets.clone();
        short[0][0].pop();
        assert!(
            solve_lf_mimo(&plants, &cfg, &xover, &short, &base).is_err(),
            "targets bin 数"
        );
        let mut bad = zero_targets.clone();
        bad[0][0][5] = Cx::new(f64::NAN, 0.0);
        assert!(
            solve_lf_mimo(&plants, &cfg, &xover, &bad, &base).is_err(),
            "targets NaN"
        );

        // xover / plant 与 cfg 不一致
        let bad_xover = Crossover::lr4(200.0, 44_100.0);
        assert!(
            solve_lf_mimo(&plants, &cfg, &bad_xover, &zero_targets, &base).is_err(),
            "xover fs"
        );
        let mut bad_plants = plants.clone();
        bad_plants.freqs[0] = 1.0;
        assert!(
            solve_lf_mimo(&bad_plants, &cfg, &xover, &zero_targets, &base).is_err(),
            "plant freqs"
        );
    }

    // ---------- 测试 8：正则尺度行为（附带验证） ----------

    #[test]
    fn regularization_suppresses_notch_gain_with_small_error_cost() {
        let cfg = DualRateConfig::default();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let freqs = cfg.freqs();
        let bins = cfg.bins();
        // 深陷波 plant：70–92 Hz 处 H = 0.06（约 23 Hz 宽，保证 512 抽头 FIR 能建立陷波增益）
        let mut h = resp(0.5, 64.0, &freqs, cfg.fs);
        for k in 0..bins {
            if (70.0..=92.0).contains(&freqs[k]) {
                h[k] = Cx::from_polar(0.06, -2.0 * PI * freqs[k] * 64.0 / cfg.fs);
            }
        }
        let plants = make_plants(&cfg, vec![vec![h]]);
        let t_lf = flat_lf_target(&cfg, &xover);
        let targets = vec![vec![t_lf.clone()]];
        let wp = [1.0];

        // 高上限（不触发 IRLS），仅比较正则强度：reg=0.01（默认） vs reg=1e-6（几乎无正则）
        let mut tight = base_opts(&cfg, 512);
        tight.max_gain_db = 60.0;
        tight.gain_rounds = 2;
        tight.reg = 0.01;
        let mut loose = tight.clone();
        loose.reg = 1e-6;
        let rt = solve_lf_mimo(&plants, &cfg, &xover, &targets, &tight).expect("tight reg");
        let rl = solve_lf_mimo(&plants, &cfg, &xover, &targets, &loose).expect("loose reg");
        assert_eq!(rt.per_input[0].gain_rounds, 1, "高上限下不应触发 IRLS");
        assert_eq!(rl.per_input[0].gain_rounds, 1, "高上限下不应触发 IRLS");

        let gt = measure_max_gain_db(&rt.solution, &cfg, tight.cap_band);
        let gl = measure_max_gain_db(&rl.solution, &cfg, loose.cap_band);
        assert!(
            gt < gl - 3.0,
            "reg=0.01 应明显抑制深陷波增益：{gt:.2} dB vs reg=1e-6 {gl:.2} dB"
        );
        assert!(
            gl > 22.0,
            "无正则时陷波增益应 > 22 dB（接近 1/(C_LP·H)≈25 dB），实际 {gl:.2} dB"
        );
        assert!(
            gt > 10.0,
            "reg=0.01 陷波增益不应被压到无意义的小值，实际 {gt:.2} dB"
        );

        // 平坦 plant（无陷波）：reg=0.01 对目标误差影响很小（两者都远优于 -15 dB 门限）
        let flat = make_plants(&cfg, vec![vec![resp(0.5, 64.0, &freqs, cfg.fs)]]);
        let rf_t = solve_lf_mimo(&flat, &cfg, &xover, &targets, &tight).expect("flat tight");
        let rf_l = solve_lf_mimo(&flat, &cfg, &xover, &targets, &loose).expect("flat loose");
        let yt = lf_out(&flat, &cfg, &xover, &rf_t.solution);
        let yl = lf_out(&flat, &cfg, &xover, &rf_l.solution);
        let et = weighted_err_db(&cfg, &yt, &targets, &tight.freq_weights, &wp);
        let el = weighted_err_db(&cfg, &yl, &targets, &loose.freq_weights, &wp);
        // 平坦 plant（无陷波）下 reg=0.01 的误差仍在 -25 dB 以下（远优于 -15 dB 门限）；
        // 相比几乎无正则（-60 dB 级）残差绝对值差 ~30 dB，但两者都足够好，代价主要在陷波增益被抑制。
        assert!(
            et < -25.0 && el < -25.0,
            "平坦 plant 两种正则都应远优于 -25 dB：reg=0.01 {et:.2} dB, reg=1e-6 {el:.2} dB"
        );
        assert!(
            el <= et + 1e-9,
            "更强正则不应降低平坦 plant 误差：reg=0.01 {et:.2} dB vs reg=1e-6 {el:.2} dB"
        );
        assert!(
            et - el < 40.0,
            "reg=0.01 的误差代价应有限：reg=0.01 {et:.2} dB vs reg=1e-6 {el:.2} dB"
        );
    }
}
