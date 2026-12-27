//! 实现感知重拟合：实现感知 FIR 设计（默认关闭）。
//!
//! 背景（早期实现层延迟实验 → HANDOFF/20261203-khaen-cal-mimo-validation/ART-DELAY.md §4.5）：
//! 理想频域解（逐 bin 岭 LS，压力精确命中目标）在 evaluated 1/3 oct 带上的目标达成度
//! TA ≈ 0.0 dB，但经 2048-tap 频域采样 FIR 实现后 TA 变成 2.66 dB（N=8）/ 2.58 dB（N=22），
//! 比恒等基线 B0（0.17–0.29 dB）还差 2.4–2.7 dB。该实现损失不是 λ、不是延迟自由度
//! （早期延迟归因已证伪），而是 log-f 线性插值 + 时域硬截断这套 FIR 构造方式对「稀疏控制点上任意
//! 复响应」的表示损失。
//!
//! 本模块提供两条实现感知路径（都由 `impl_aware` 配置打开，默认关闭）：
//!
//! - 方案 A（`ImplAwareMode::WeightedLs`）：先照旧解出逐 bin 理想复权重 F(f_k)，再用
//!   **加权最小二乘**直接把含公共延迟的目标 C(f)=F·e^{-jωD} 拟合成实 FIR：
//!   `min_h Σ_k w_k |Σ_t h_t e^{-jωt} − C(f_k)|²`。不再插值、不再截断。
//! - 方案 B（`ImplAwareMode::Alternating`）：在 A 的基础上做 2–3 轮交替优化：用**实际 FIR
//!   响应**回代压力目标，求压力残差的最小范数复权重修正 δG（`min ‖δG‖ s.t. H·δG = A − H·G`），
//!   把 δG 加回拟合目标再拟合。理想解可精确实现时 δG→0（不动点即 A 的解）；实现有残差时
//!   才起作用，且它修的是「压力」而不是「逐源响应」。
//!
//! ## 数学：dual 形式 + Dirichlet 闭式 Gram
//!
//! 实 FIR 在 K 个频点上的响应对 h 是线性的：`Ĝ_k = Σ_t h_t e^{-jω_k t}`。把复数约束拆成
//! 2K 个实行（行 2k = cos(ω_k t)，行 2k+1 = −sin(ω_k t)），记 A∈R^{2K×L}、B = W^{1/2}A：
//!
//! `text
//! min_h ‖ B h − W^{1/2} c ‖²,   c = [Re C_k, Im C_k]_k
//! ⇒ h = Bᵀ (B Bᵀ + μI)^{-1} W^{1/2} c      （最小范数解）
//! `
//!
//! L ≥ 2K 时该式在精确算术下精确插值（残差 0）；L < 2K 时给出最小二乘最优。BBᵀ 的每个元素
//! 都是 Dirichlet 核的和，**有闭式**，所以 Gram 构造是 O(K²) 而不是 O(K²·L)：
//!
//! `text
//! D(Δ)  = Σ_{t<L} cos(Δ t) = cos((L−1)Δ/2)·sin(LΔ/2)/sin(Δ/2)
//! SK(Δ) = Σ_{t<L} sin(Δ t) = sin((L−1)Δ/2)·sin(LΔ/2)/sin(Δ/2)
//! `
//!
//! 关键数值事实：20–200 Hz 的 K 个频点在 L=2048/48 kHz 下的「时间-带宽积」
//! 2·B·T = 2·180·(L/fs) ≈ 15，Gram 的有效秩远小于 2K；μ 就是有效自由度旋钮（Tikhonov =
//! 只保留相对精度高于 μ/λ_max 的方向）。这也是实现损失可计算下界的来源。
//!
//! ## 边界
//!
//! - 纯离线设计层：不进 RT 路径、RT 期零分配；产物形制不变（每源一条 taps 长、公共设计
//!   延迟 delay_samples 的实因果 FIR），因此块边界生效语义与旧路径完全相同（方案在块边界
//!   整体切换系数）。
//! - 默认关闭：`ImplAwareConfig::default().enabled == false` 时代码路径与旧实现逐位一致
//!   （run_scene 不进入本模块、报告不新增字段）。
//!
//! 所有结论必须标注 SIMULATED / UNPROVEN（本 crate 只吃合成 H）。

use crate::evaluate::BandPlan;
use crate::fir;
use crate::report::Json;
use crate::solve::{self, Cx};

/// 拟合权重模式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FitWeighting {
    /// 只按「目标重要度」加权：每 1/3 oct evaluated 带等权（带内每 bin 权重 = 1/带内 bin 数），
    /// 与 TA 的带权口径一致。Gram 与源无关 → 一次分解、全部源复用。
    Importance,
    /// 相对误差加权：`w_k = importance_k / max(|C_k|², floor·max|C|²)`。
    /// 任务书写的「1/|H|」按**目标响应模**实现（`|C| = |F|`，公共延迟不改模）：幅度小的
    /// 频点要求相对精度，避免小响应被绝对误差淹没。Gram 逐源不同（较慢）。
    RelativeError,
}

/// 实现感知设计方法。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImplAwareMode {
    /// 方案 A：理想解 → 加权最小二乘拟合 FIR（一次）。
    WeightedLs,
    /// 方案 B：交替优化（拟合 ↔ 用实际响应回代压力目标求 δG ↔ 再拟合），alt_rounds 轮。
    Alternating,
}

impl ImplAwareMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ImplAwareMode::WeightedLs => "weighted_ls",
            ImplAwareMode::Alternating => "alternating",
        }
    }
}

impl FitWeighting {
    pub fn as_str(self) -> &'static str {
        match self {
            FitWeighting::Importance => "importance",
            FitWeighting::RelativeError => "relative_error",
        }
    }
}

/// 实现感知设计配置（默认关闭 → 旧行为逐位一致）。
#[derive(Clone, Debug)]
pub struct ImplAwareConfig {
    /// 总开关。
    pub enabled: bool,
    /// 设计方法（默认方案 A）。
    pub mode: ImplAwareMode,
    /// FIR 拟合权重（默认按目标重要度；相对误差权重逐源重建 Gram，较慢）。
    pub weighting: FitWeighting,
    /// 方案 B 的交替轮数（默认 2）。
    pub alt_rounds: usize,
    /// 方案 B 的步长松弛（1.0 = 全量；<1 更稳）。
    pub alt_relaxation: f64,
    /// dual Gram 的相对对角加载（相对 Gram 平均对角元），即有效自由度旋钮。
    ///
    /// 默认 **1e-4**：实现感知重拟合 §4.6 的扫描显示 2048 taps 下 1e-3…1e-5 都优于 1e-6（TA 2.12 vs 2.32，
    /// 因为更小的 μ 会去拟合条件数极差的近零方向、把解推向大系数振荡）；8192 taps 以上对 μ 不敏感
    /// （0.538…0.550）。μ 太小 = 拟合不可实现的细节，μ 太大 = 拟合不足。
    pub gram_load_rel: f64,
    /// 相对误差权重的模下限（相对该源 |C| 峰值），避免深零点把权重推到无穷。
    pub relative_floor: f64,
    /// 是否对 CV 折内设计也做实现感知重拟合（默认否：CV 选 λ 仍用旧快速实现，只有最终
    /// B2/B3 用实现感知重拟合；差别写进报告，避免 CV 变慢数十倍）。
    pub refine_in_cv: bool,
    /// 目标可实现在性门限（dB）：实现后压力相对目标偏差超过它就输出降级建议。
    pub realizability_threshold_db: f64,
    /// 带外 passthrough 锚点密度（每 octave 点数；0 = 不加锚点）。
    ///
    /// 物理要求：这条 FIR 是**全带**修正滤波器，带外必须是公共延迟的直通（δ_D），
    /// 否则会把 200 Hz 以上的声音整段抹掉。最小范数解只约束带内控制点、带外可以
    /// 任意，因此必须显式锚定；锚点同时把解拉回「直通 + 带内修正」的结构，
    /// 在小抽头（有效自由度 2·B·T ≪ 1）时也更稳。
    pub anchor_points_per_octave: f64,
    /// 锚点权重（相对控制点平均重要度；1.0 = 与带内同权）。
    pub anchor_weight: f64,
    /// 拟合用的控制点上限（0 = 用全部控制点）。
    ///
    /// 一条 L-tap FIR 在带宽 B 内的**名义分辨率**只有 @@2·B·T = 2·B·L/fs@@ 个独立复值
    /// （2048 taps、20–200 Hz → ≈15）。用 247 个控制点去插值是病态的（需要巨大系数、
    /// 残差反而更大）；抽稀到与分辨率相当的 log 等间隔网格才是「可实现的」设计网格。
    /// 这也是「目标不可实现时给降级建议」的执行面：不是硬截断，而是换设计网格。
    pub max_fit_points: usize,
}

impl Default for ImplAwareConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: ImplAwareMode::WeightedLs,
            weighting: FitWeighting::Importance,
            alt_rounds: 2,
            alt_relaxation: 0.5,
            gram_load_rel: 1e-4,
            relative_floor: 1e-2,
            refine_in_cv: false,
            realizability_threshold_db: 0.5,
            anchor_points_per_octave: 12.0,
            anchor_weight: 1.0,
            max_fit_points: 0,
        }
    }
}

impl ImplAwareConfig {
    pub fn json(&self) -> Json {
        Json::obj(vec![
            ("enabled", Json::Bool(self.enabled)),
            ("mode", Json::str(self.mode.as_str())),
            ("weighting", Json::str(self.weighting.as_str())),
            ("alt_rounds", Json::Num(self.alt_rounds as f64)),
            ("alt_relaxation", Json::num(self.alt_relaxation)),
            ("gram_load_rel", Json::num(self.gram_load_rel)),
            ("relative_floor", Json::num(self.relative_floor)),
            ("refine_in_cv", Json::Bool(self.refine_in_cv)),
            (
                "realizability_threshold_db",
                Json::num(self.realizability_threshold_db),
            ),
            (
                "anchor_points_per_octave",
                Json::num(self.anchor_points_per_octave),
            ),
            ("anchor_weight", Json::num(self.anchor_weight)),
            ("max_fit_points", Json::Num(self.max_fit_points as f64)),
            (
                "note",
                Json::str(
                    "Implementation-aware FIR design: after the per-bin ideal weights F(f_k) are solved, the FIR is fitted by weighted least squares (dual normal form with a Dirichlet closed-form Gram) instead of log-f interpolation + time-domain truncation. Product form unchanged (same taps, same common design delay, real causal FIR), so block-boundary semantics are identical to the legacy path.",
                ),
            ),
        ])
    }
}
/// Σ_{t=0}^{n-1} cos(Δ t) 与 Σ sin(Δ t) 的闭式（Dirichlet 核）。
///
/// 单频点对自身、相邻频点（Δ 很小）都必须稳定：|sin(Δ/2)| 极小时退化为 (n, 0)。
#[inline]
fn dirichlet_kernels(delta: f64, n: usize) -> (f64, f64) {
    let half = 0.5 * delta;
    let s = half.sin();
    if s.abs() <= 1e-12 {
        return (n as f64, 0.0);
    }
    let nn = n as f64;
    let amp = (nn * half).sin() / s;
    (
        ((nn - 1.0) * half).cos() * amp,
        ((nn - 1.0) * half).sin() * amp,
    )
}

/// 实 FIR 频域基的 dual 形式拟合器：`h = Bᵀ (B Bᵀ + μI)^{-1} W^{1/2} c`，B = W^{1/2}A。
///
/// 构造一次（O(K² + (2K)³/6)），之后对任意复目标做 O((2K)² + 2K·L) 的求解，因此同一
/// (频点, taps, 权重) 下可以为所有源、所有 λ 复用。
#[derive(Clone, Debug)]
pub struct FirFit {
    freqs_hz: Vec<f64>,
    fs: f64,
    taps: usize,
    rows: usize,
    /// 每行 sqrt(w)，长度 rows（行 2k / 2k+1 共享同一个 w_k）。
    sqrt_w: Vec<f64>,
    /// Cholesky 下三角（rows×rows，行主序）。
    chol: Vec<f64>,
}

impl FirFit {
    /// 构造拟合器：weights 为每个频点的权重（同一频点的实/虚行共享）。
    pub fn build(
        freqs_hz: &[f64],
        fs: f64,
        taps: usize,
        weights: &[f64],
        load_rel: f64,
    ) -> Result<FirFit, String> {
        let k = freqs_hz.len();
        if k == 0 {
            return Err("FirFit::build: 空频点".to_string());
        }
        if taps == 0 || taps > fir::MAX_TAPS {
            return Err(format!(
                "FirFit::build: taps={} 超出 (0,{}]",
                taps,
                fir::MAX_TAPS
            ));
        }
        if weights.len() != k {
            return Err(format!(
                "FirFit::build: weights.len()={} != K={}",
                weights.len(),
                k
            ));
        }
        if let Some(bad) = weights.iter().position(|w| !(w.is_finite() && *w > 0.0)) {
            return Err(format!("FirFit::build: weights[{}] 非正/非有限", bad));
        }
        if !(fs.is_finite() && fs > 0.0) {
            return Err(format!("FirFit::build: fs={} 非法", fs));
        }
        let rows = 2 * k;
        let omega: Vec<f64> = freqs_hz
            .iter()
            .map(|f| std::f64::consts::TAU * f / fs)
            .collect();
        let sqrt_w: Vec<f64> = weights.iter().map(|x| x.sqrt()).collect();
        let mut m = vec![0.0f64; rows * rows];
        for a in 0..k {
            for b in a..k {
                let (d_ab, s_ab) = dirichlet_kernels(omega[a] - omega[b], taps);
                let (d_sum, s_sum) = dirichlet_kernels(omega[a] + omega[b], taps);
                // A 的第 2a 行 = cos(ω_a t)，第 2a+1 行 = −sin(ω_a t)。
                let cc = 0.5 * (d_ab + d_sum);
                let ss = 0.5 * (d_ab - d_sum);
                let cs = -0.5 * (s_sum - s_ab);
                let sc = -0.5 * (s_sum + s_ab);
                let scale = sqrt_w[a] * sqrt_w[b];
                let (i0, j0) = (2 * a, 2 * b);
                m[i0 * rows + j0] = cc * scale;
                m[j0 * rows + i0] = cc * scale;
                m[(i0 + 1) * rows + (j0 + 1)] = ss * scale;
                m[(j0 + 1) * rows + (i0 + 1)] = ss * scale;
                m[i0 * rows + (j0 + 1)] = cs * scale;
                m[(j0 + 1) * rows + i0] = cs * scale;
                m[(i0 + 1) * rows + j0] = sc * scale;
                m[j0 * rows + (i0 + 1)] = sc * scale;
            }
        }
        let mean_diag = (0..rows).map(|r| m[r * rows + r]).sum::<f64>() / rows as f64;
        if !(mean_diag.is_finite() && mean_diag > 0.0) {
            return Err(format!(
                "FirFit::build: Gram 平均对角元 {} 非正/非有限",
                mean_diag
            ));
        }
        let mu = load_rel.max(0.0) * mean_diag;
        for r in 0..rows {
            m[r * rows + r] += mu;
        }
        let chol = cholesky_lower(&m, rows)?;
        Ok(FirFit {
            freqs_hz: freqs_hz.to_vec(),
            fs,
            taps,
            rows,
            sqrt_w,
            chol,
        })
    }

    pub fn taps(&self) -> usize {
        self.taps
    }

    pub fn control_points(&self) -> usize {
        self.rows / 2
    }

    /// 解出实 FIR：`h = Bᵀ (BBᵀ+μI)^{-1} W^{1/2} c`。
    pub fn design(&self, c: &[Cx]) -> Result<Vec<f64>, String> {
        let k = self.rows / 2;
        if c.len() != k {
            return Err(format!("FirFit::design: 目标长度 {} != K={}", c.len(), k));
        }
        let mut rhs = vec![0.0f64; self.rows];
        for (i, v) in c.iter().enumerate() {
            rhs[2 * i] = self.sqrt_w[i] * v.re;
            rhs[2 * i + 1] = self.sqrt_w[i] * v.im;
        }
        let y = cholesky_solve(&self.chol, self.rows, &rhs)?;
        let mut h = vec![0.0f64; self.taps];
        for (i, f) in self.freqs_hz.iter().enumerate() {
            let w = std::f64::consts::TAU * f / self.fs;
            let sw = self.sqrt_w[i];
            let (yr, yi) = (sw * y[2 * i], sw * y[2 * i + 1]);
            for (t, value) in h.iter_mut().enumerate() {
                let ph = w * t as f64;
                *value += yr * ph.cos() - yi * ph.sin();
            }
        }
        if h.iter().any(|v| !v.is_finite()) {
            return Err("FirFit::design: 解含非有限值".to_string());
        }
        Ok(h)
    }

    /// 加权相对残差（dB）：`10·log10(Σ w|Ĝ−C|² / Σ w|C|²)`。
    pub fn residual_db(&self, h: &[f64], c: &[Cx]) -> f64 {
        let g = fir::fir_response(h, &self.freqs_hz, self.fs);
        fit_residual_db(&g, c, &self.sqrt_w)
    }
}

/// 加权相对残差（dB），sqrt_w 为每频点 sqrt(w)。
pub fn fit_residual_db(g: &[Cx], c: &[Cx], sqrt_w: &[f64]) -> f64 {
    let mut num = 0.0f64;
    let mut den = 0.0f64;
    for i in 0..c.len().min(g.len()).min(sqrt_w.len()) {
        let w = sqrt_w[i] * sqrt_w[i];
        let d = g[i].sub(c[i]);
        num += w * d.norm_sqr();
        den += w * c[i].norm_sqr();
    }
    if !(den.is_finite() && den > 0.0) {
        return f64::NAN;
    }
    let ratio = (num / den).max(1e-300);
    10.0 * ratio.log10()
}

fn cholesky_lower(m: &[f64], n: usize) -> Result<Vec<f64>, String> {
    let mut l = vec![0.0f64; n * n];
    for i in 0..n {
        for j in 0..=i {
            let mut s = m[i * n + j];
            for p in 0..j {
                s -= l[i * n + p] * l[j * n + p];
            }
            if i == j {
                if !(s.is_finite() && s > 0.0) {
                    return Err(format!(
                        "cholesky: 第 {} 个主元 {} 非正（Gram 非正定；提高 gram_load_rel）",
                        i, s
                    ));
                }
                l[i * n + j] = s.sqrt();
            } else {
                l[i * n + j] = s / l[j * n + j];
            }
        }
    }
    Ok(l)
}

fn cholesky_solve(l: &[f64], n: usize, b: &[f64]) -> Result<Vec<f64>, String> {
    let mut y = vec![0.0f64; n];
    for i in 0..n {
        let mut s = b[i];
        for p in 0..i {
            s -= l[i * n + p] * y[p];
        }
        y[i] = s / l[i * n + i];
    }
    let mut x = vec![0.0f64; n];
    for i in (0..n).rev() {
        let mut s = y[i];
        for p in (i + 1)..n {
            s -= l[p * n + i] * x[p];
        }
        x[i] = s / l[i * n + i];
    }
    if x.iter().any(|v| !v.is_finite()) {
        return Err("cholesky_solve: 解含非有限值".to_string());
    }
    Ok(x)
}
/// 目标重要度权重：每 evaluated 1/3 oct 带等权（带内每 bin 权重 = 1/带内 bin 数），归一化到均值 1。
///
/// 与 TA 口径一致（TA 是「每带等权、每点等权」的 RMS 偏差），所以拟合误差的分布与验收
/// 指标同构；没有被任何 evaluated 带覆盖的频点取最小权重（不主导拟合）。
pub fn importance_weights(freqs_hz: &[f64], plan: &BandPlan) -> Vec<f64> {
    let k = freqs_hz.len();
    let mut w = vec![0.0f64; k];
    for bins in &plan.bins {
        if bins.is_empty() {
            continue;
        }
        let per = 1.0 / bins.len() as f64;
        for &b in bins {
            if b < k {
                w[b] += per;
            }
        }
    }
    let covered: f64 = w.iter().sum();
    if covered <= 0.0 {
        return vec![1.0; k];
    }
    let mean_covered = covered / k as f64;
    for v in w.iter_mut() {
        if *v <= 0.0 {
            *v = 0.01 * mean_covered;
        }
    }
    let mean = w.iter().sum::<f64>() / k as f64;
    if mean > 0.0 {
        for v in w.iter_mut() {
            *v /= mean;
        }
    }
    w
}

/// 相对误差权重：`w_k = importance_k / max(|c_k|², floor·max|c|²)`。
pub fn relative_weights(c: &[Cx], importance: &[f64], floor: f64) -> Vec<f64> {
    let max_pow = c
        .iter()
        .map(|v| v.norm_sqr())
        .fold(0.0f64, f64::max)
        .max(1e-300);
    let fl = floor.max(0.0) * max_pow;
    c.iter()
        .zip(importance.iter())
        .map(|(v, imp)| imp / v.norm_sqr().max(fl).max(1e-300))
        .collect()
}

/// 逐 bin 最小范数修正：`min ‖δG‖ s.t. H δG = r` ⇒ `δG = Hᴴ (H Hᴴ + εI)^{-1} r`。
///
/// hk: [mic][source]（单频点植物），r: [mic] 残差复数向量；返回 z（长度 mic 数）。
fn min_norm_solve(hk: &[Vec<Cx>], r: &[Cx]) -> Result<Vec<Cx>, String> {
    let m = hk.len();
    if m == 0 || r.len() != m {
        return Err(format!(
            "min_norm_solve: 维度不匹配 m={} r.len()={}",
            m,
            r.len()
        ));
    }
    let n = hk[0].len();
    let mut a: Vec<Vec<Cx>> = vec![vec![Cx::zero(); m]; m];
    let mut diag_mean = 0.0f64;
    for i in 0..m {
        for j in 0..m {
            let mut acc = Cx::zero();
            for ni in 0..n {
                acc = acc.add(hk[i][ni].mul(hk[j][ni].conj()));
            }
            a[i][j] = acc;
        }
        diag_mean += a[i][i].re.abs();
    }
    let eps = 1e-10 * (diag_mean / m as f64).max(1e-300) + 1e-300;
    for i in 0..m {
        a[i][i] = a[i][i].add(Cx::new(eps, 0.0));
    }
    solve::solve_linear(a, r.to_vec())
}

/// 重拟合输入的统计（进报告）。
#[derive(Clone, Debug, Default)]
pub struct RefitStats {
    /// 实际执行的交替轮数（方案 A 为 0）。
    pub rounds: usize,
    /// 逐源拟合残差（dB）：控制点上 `10·log10(Σ|G−C|²/Σ|C|²)`（未加权，与早期实验口径一致）。
    pub fit_residual_db: Vec<f64>,
    /// 实现后压力相对目标的相对误差（dB），design 点 × 全部控制频点 RMS。
    pub pressure_error_db: f64,
    /// 同上，只算 evaluated 带覆盖的频点（与 TA 频点集一致）。
    pub pressure_error_band_db: f64,
    /// 带外锚点上的最大幅度偏差（dB，相对 passthrough 的 1.0）；无锚点时 NaN。
    pub oob_dev_max_db: f64,
    /// 实现后的目标达成度代理（dB，见 band_power_dev_proxy）；无 plan 时 NaN。
    pub ta_proxy_db: f64,
    /// 逐源 Σ|h|（信息量，不作为缩放依据）。
    pub peak_bound: Vec<f64>,
    /// 逐源 Σh²（effort）。
    pub effort: Vec<f64>,
}

/// 重拟合结果。
#[derive(Clone, Debug)]
pub struct RefitOutput {
    pub h: Vec<Vec<f64>>,
    pub g_actual: Vec<Vec<Cx>>,
    pub stats: RefitStats,
}

/// 重拟合输入（避免过长参数表）。
pub struct RefitInput<'a> {
    pub freqs_hz: &'a [f64],
    pub fs: f64,
    pub taps: usize,
    pub delay_samples: usize,
    /// 每源每频点幅度帽（与 solve::F_MAG_CAP_DB 一致）。
    pub cap: f64,
    /// [bin][source] 理想逐 bin 复权重（未含公共延迟）。
    pub f_resp: &'a [Vec<Cx>],
    /// 带外 passthrough 锚点（Hz）；目标 = e^{-jωD}。空 = 不约束带外（仅诊断用）。
    pub anchor_hz: &'a [f64],
    /// [mic][bin][source] design 点植物（交替模式用）。
    pub h_design: Option<&'a [Vec<Vec<Cx>>]>,
    /// [mic][bin] 压力目标（交替模式用）。
    pub pressure_target: Option<&'a [Vec<Cx>]>,
    /// 带计划（压力误差的带内口径；None 时只报全控制点口径）。
    pub plan: Option<&'a BandPlan>,
}

/// 带外 passthrough 锚点网格：从 lo_hz 到 hi_hz 按 1/points_per_octave 步进（log 等间隔）。
///
/// points_per_octave ≤ 0 或区间非法时返回空。锚点密度决定「带外必须多直通」：
/// 1/T 是一条 FIR 的频率分辨率（2048 taps @48k = 23.4 Hz），锚点间距应不大于它，
/// 12 点/oct 在 300 Hz 以上约等于 1/12 oct，天然满足。
pub fn anchor_grid(lo_hz: f64, hi_hz: f64, points_per_octave: f64) -> Vec<f64> {
    if !(lo_hz.is_finite() && hi_hz.is_finite() && lo_hz > 0.0 && hi_hz > lo_hz)
        || !(points_per_octave > 0.0)
    {
        return Vec::new();
    }
    let step = 1.0 / points_per_octave;
    let n = ((hi_hz / lo_hz).log2() / step).floor() as usize + 1;
    (0..n)
        .map(|i| lo_hz * 2f64.powf(i as f64 * step))
        .filter(|f| *f <= hi_hz)
        .collect()
}

/// 实现感知重拟合：把理想逐 bin 复权重 f_resp 变成实 FIR。
///
/// 拟合网格 = 控制频点（目标 F·e^{-jωD}）+ 带外锚点（目标 e^{-jωD}）。带外锚点是
/// **物理必需**的：这条 FIR 是全带修正滤波器，带外必须是公共延迟直通；纯最小范数解
/// 只约束带内，带外会掉到 0 dB 以下把高频整段抹掉。
pub fn refit(
    input: &RefitInput<'_>,
    cfg: &ImplAwareConfig,
    importance: &[f64],
) -> Result<RefitOutput, String> {
    let freqs_hz = input.freqs_hz;
    let fs = input.fs;
    let k_ctrl = freqs_hz.len();
    if input.f_resp.len() != k_ctrl {
        return Err(format!(
            "impl_aware::refit: f_resp.len()={} != K={}",
            input.f_resp.len(),
            k_ctrl
        ));
    }
    if importance.len() != k_ctrl {
        return Err(format!(
            "impl_aware::refit: importance.len()={} != K={}",
            importance.len(),
            k_ctrl
        ));
    }
    let n_src = input.f_resp.first().map(|r| r.len()).unwrap_or(0);
    if n_src == 0 {
        return Err("impl_aware::refit: 无源".to_string());
    }
    let anchors: &[f64] = if cfg.anchor_weight > 0.0 {
        input.anchor_hz
    } else {
        &[]
    };
    // 拟合控制点：默认用全部；max_fit_points>0 时按 log 等间隔抽稀（可实现的解析度网格）。
    let fit_idx: Vec<usize> = if cfg.max_fit_points > 0 && cfg.max_fit_points < k_ctrl {
        let m = cfg.max_fit_points;
        let lo = freqs_hz[0].max(1e-9);
        let hi = freqs_hz[k_ctrl - 1].max(lo * 1.000001);
        (0..m)
            .map(|i| {
                let f = lo * (hi / lo).powf(i as f64 / (m as f64 - 1.0));
                let mut best = 0usize;
                let mut best_d = f64::INFINITY;
                for (ki, fk) in freqs_hz.iter().enumerate() {
                    let d = (fk.ln() - f.ln()).abs();
                    if d < best_d {
                        best_d = d;
                        best = ki;
                    }
                }
                best
            })
            .collect::<std::collections::BTreeSet<usize>>()
            .into_iter()
            .collect()
    } else {
        (0..k_ctrl).collect()
    };
    let k_fit = fit_idx.len();
    let n_anchor = anchors.len();
    let k_tot = k_fit + n_anchor;
    let mut grid: Vec<f64> = Vec::with_capacity(k_tot);
    for &ki in &fit_idx {
        grid.push(freqs_hz[ki]);
    }
    grid.extend_from_slice(anchors);
    // 目标：控制点 = 理想权重 × 公共延迟；锚点 = 纯公共延迟（直通）。
    let mut target: Vec<Vec<Cx>> = vec![vec![Cx::zero(); n_src]; k_tot];
    for (fi, &ki) in fit_idx.iter().enumerate() {
        let f = freqs_hz[ki];
        let w = std::f64::consts::TAU * f / fs;
        let rot = Cx::exp_neg_j(w * input.delay_samples as f64);
        for ni in 0..n_src {
            target[fi][ni] = input.f_resp[ki][ni].mul(rot);
        }
    }
    for (ai, f) in anchors.iter().enumerate() {
        let w = std::f64::consts::TAU * f / fs;
        let rot = Cx::exp_neg_j(w * input.delay_samples as f64);
        for ni in 0..n_src {
            target[k_fit + ai][ni] = rot;
        }
    }
    let imp_mean = importance.iter().sum::<f64>() / k_ctrl as f64;
    let anchor_w = cfg.anchor_weight.max(1e-9) * imp_mean;
    let mut base_w: Vec<f64> = Vec::with_capacity(k_tot);
    for &ki in &fit_idx {
        base_w.push(importance[ki]);
    }
    for _ in 0..n_anchor {
        base_w.push(anchor_w);
    }
    let cap = input.cap;
    let apply_cap = |target: &mut [Vec<Cx>]| {
        if cap.is_finite() && cap > 0.0 {
            for row in target.iter_mut() {
                for v in row.iter_mut() {
                    let a = v.abs();
                    if a > cap {
                        *v = v.scale(cap / a);
                    }
                }
            }
        }
    };
    let mut importance_fit: Option<FirFit> = None;
    let mut design_all = |target: &mut [Vec<Cx>]| -> Result<(Vec<Vec<f64>>, Vec<f64>), String> {
        apply_cap(target);
        if cfg.weighting == FitWeighting::Importance && importance_fit.is_none() {
            importance_fit = Some(FirFit::build(
                &grid,
                fs,
                input.taps,
                &base_w,
                cfg.gram_load_rel,
            )?);
        }
        let mut hs = Vec::with_capacity(n_src);
        let mut res = Vec::with_capacity(n_src);
        for ni in 0..n_src {
            let c: Vec<Cx> = target.iter().map(|row| row[ni]).collect();
            let h = match cfg.weighting {
                FitWeighting::Importance => {
                    let fit = importance_fit.as_ref().expect("重要性拟合器已构建");
                    fit.design(&c)?
                }
                FitWeighting::RelativeError => {
                    let w = relative_weights(&c, &base_w, cfg.relative_floor);
                    let fit = FirFit::build(&grid, fs, input.taps, &w, cfg.gram_load_rel)?;
                    fit.design(&c)?
                }
            };
            // 残差按**全部控制点**算（拟合网格可能只是抽稀后的子集）
            let g_full = fir::fir_response(&h, freqs_hz, fs);
            let mut num = 0.0f64;
            let mut den = 0.0f64;
            for ki in 0..k_ctrl {
                let w = std::f64::consts::TAU * freqs_hz[ki] / fs;
                let rot = Cx::exp_neg_j(w * input.delay_samples as f64);
                let c_ctrl = input.f_resp[ki][ni].mul(rot);
                num += g_full[ki].sub(c_ctrl).norm_sqr();
                den += c_ctrl.norm_sqr();
            }
            res.push(if den > 0.0 {
                10.0 * (num / den).max(1e-300).log10()
            } else {
                f64::NAN
            });
            hs.push(h);
        }
        Ok((hs, res))
    };
    let (mut hs, mut residuals) = design_all(&mut target)?;
    let mut rounds = 0usize;
    // 交替优化（方案 B）：每次用**实际 FIR 响应**回代压力目标，求最小范数修正 δG，
    // 加进拟合目标后再拟合一轮。保底策略：跟踪压力误差最小的那一轮，保证方案 B
    // **永不劣于**方案 A（POCS 在近共线集合上可能振荡）。
    let mut best: Option<(Vec<Vec<f64>>, Vec<f64>, f64)> = None;
    if cfg.mode == ImplAwareMode::Alternating && cfg.alt_rounds > 0 {
        if let (Some(h_lant), Some(p_target)) = (input.h_design, input.pressure_target) {
            if !h_lant.is_empty() && !p_target.is_empty() {
                let err_of = |hs: &[Vec<f64>]| -> f64 {
                    let g: Vec<Vec<Cx>> = hs
                        .iter()
                        .map(|h| fir::fir_response(h, freqs_hz, fs))
                        .collect();
                    let p = solve::pressure(h_lant, &g);
                    // 用「带功率偏差」挑最优轮（不是逐 bin 复误差）：否则会挑到
                    // 相位对齐但带电平跑偏的解（实测 TA 反而从 2.3 变成 5.5 dB）。
                    match input.plan {
                        Some(plan) => band_power_dev_proxy(&p, p_target, plan),
                        None => pressure_error_db_of(&p, p_target, None),
                    }
                };
                let mut best_err = err_of(&hs);
                best = Some((hs.clone(), residuals.clone(), best_err));
                for _ in 0..cfg.alt_rounds {
                    let g_actual: Vec<Vec<Cx>> = hs
                        .iter()
                        .map(|h| fir::fir_response(h, freqs_hz, fs))
                        .collect();
                    let p = solve::pressure(h_lant, &g_actual);
                    let mut delta: Vec<Vec<Cx>> = vec![vec![Cx::zero(); n_src]; k_ctrl];
                    let mut moved = false;
                    for ki in 0..k_ctrl {
                        let m = h_lant.len();
                        let mut residual: Vec<Cx> = Vec::with_capacity(m);
                        for mi in 0..m {
                            let t = p_target.get(mi).and_then(|row| row.get(ki)).copied();
                            let cur = p.get(mi).and_then(|row| row.get(ki)).copied();
                            residual.push(match (t, cur) {
                                (Some(t), Some(cur)) => t.sub(cur),
                                _ => Cx::zero(),
                            });
                        }
                        if residual.iter().all(|v| v.norm_sqr() == 0.0) {
                            continue;
                        }
                        let hk: Vec<Vec<Cx>> = (0..m).map(|mi| h_lant[mi][ki].clone()).collect();
                        let z = min_norm_solve(&hk, &residual)?;
                        for ni in 0..n_src {
                            let mut acc = Cx::zero();
                            for (mi, hrow) in hk.iter().enumerate() {
                                acc = acc.add(hrow[ni].conj().mul(z[mi]));
                            }
                            delta[ki][ni] = acc.scale(cfg.alt_relaxation);
                            if delta[ki][ni].abs() > 1e-12 {
                                moved = true;
                            }
                        }
                    }
                    if !moved {
                        break;
                    }
                    // 修正只落在拟合网格上（抽稀时 fit_idx 是子集）
                    for fi in 0..k_fit {
                        let ki = fit_idx[fi];
                        for ni in 0..n_src {
                            target[fi][ni] = target[fi][ni].add(delta[ki][ni]);
                        }
                    }
                    let (hs_new, res_new) = design_all(&mut target)?;
                    hs = hs_new;
                    residuals = res_new;
                    rounds += 1;
                    let err = err_of(&hs);
                    if err.is_finite() && (!best_err.is_finite() || err < best_err) {
                        best_err = err;
                        best = Some((hs.clone(), residuals.clone(), best_err));
                    }
                }
            }
        }
    }
    if let Some((best_hs, best_res, best_err)) = best {
        // 只在当前迭代比最优迭代更差时回滚（保持「永不劣于方案 A」）。
        if !best_err.is_nan() {
            let cur_err = {
                let g: Vec<Vec<Cx>> = hs
                    .iter()
                    .map(|h| fir::fir_response(h, freqs_hz, fs))
                    .collect();
                match (input.h_design, input.pressure_target) {
                    (Some(h_lant), Some(p_target))
                        if !h_lant.is_empty() && !p_target.is_empty() =>
                    {
                        let p = solve::pressure(h_lant, &g);
                        match input.plan {
                            Some(plan) => band_power_dev_proxy(&p, p_target, plan),
                            None => pressure_error_db_of(&p, p_target, None),
                        }
                    }
                    _ => f64::NAN,
                }
            };
            if !cur_err.is_finite() || cur_err > best_err + 1e-9 {
                hs = best_hs;
                residuals = best_res;
            }
        }
    }
    let g_actual: Vec<Vec<Cx>> = hs
        .iter()
        .map(|h| fir::fir_response(h, freqs_hz, fs))
        .collect();
    let mut oob_dev_max_db = f64::NAN;
    if n_anchor > 0 {
        let mut worst = 0.0f64;
        for h in &hs {
            let g = fir::fir_response(h, anchors, fs);
            for v in g {
                let dev = 20.0 * v.abs().max(1e-30).log10();
                if dev.abs() > worst {
                    worst = dev.abs();
                }
            }
        }
        oob_dev_max_db = worst;
    }
    let mut pressure_error_db = f64::NAN;
    let mut pressure_error_band_db = f64::NAN;
    let mut ta_proxy_db = f64::NAN;
    if let (Some(hd), Some(pt)) = (input.h_design, input.pressure_target) {
        if !hd.is_empty() && !pt.is_empty() {
            let p = solve::pressure(hd, &g_actual);
            pressure_error_db = pressure_error_db_of(&p, pt, None);
            pressure_error_band_db = pressure_error_db_of(&p, pt, input.plan);
            if let Some(plan) = input.plan {
                ta_proxy_db = band_power_dev_proxy(&p, pt, plan);
            }
        }
    }
    let peak_bound: Vec<f64> = hs
        .iter()
        .map(|h| h.iter().map(|v| v.abs()).sum::<f64>())
        .collect();
    let effort: Vec<f64> = hs.iter().map(|h| h.iter().map(|v| v * v).sum()).collect();
    Ok(RefitOutput {
        h: hs,
        g_actual,
        stats: RefitStats {
            rounds,
            fit_residual_db: residuals,
            pressure_error_db,
            pressure_error_band_db,
            oob_dev_max_db,
            ta_proxy_db,
            peak_bound,
            effort,
        },
    })
}

/// 目标达成度的**代理**（dB）：每 (mic, 1/3 oct 带) 的带内平均功率偏差，先扣整体电平偏移
/// 再取 RMS——与 evaluate::target_attainment 同口径，只是目标用复数压力的模。
///
/// 用途：交替优化里挑「最好的一轮」。用逐 bin 复误差挑会挑到「相位对齐但带电平跑偏」的解；
/// 带功率偏差才是 TA 真正度量的东西（见 FIR-IMPL.md §方案 B）。
pub fn band_power_dev_proxy(p: &[Vec<Cx>], target: &[Vec<Cx>], plan: &BandPlan) -> f64 {
    let mut devs: Vec<f64> = Vec::new();
    for (mi, row) in target.iter().enumerate() {
        let prow = match p.get(mi) {
            Some(v) => v,
            None => continue,
        };
        for bins in &plan.bins {
            if bins.is_empty() {
                continue;
            }
            let mut e_after = 0.0f64;
            let mut e_tgt = 0.0f64;
            let mut n = 0.0f64;
            for &k in bins {
                if k >= row.len() || k >= prow.len() {
                    continue;
                }
                e_after += prow[k].norm_sqr();
                e_tgt += row[k].norm_sqr();
                n += 1.0;
            }
            if n > 0.0 && e_after > 0.0 && e_tgt > 0.0 {
                devs.push(10.0 * ((e_after / n) / (e_tgt / n)).log10());
            }
        }
    }
    if devs.is_empty() {
        return f64::NAN;
    }
    let mean = devs.iter().sum::<f64>() / devs.len() as f64;
    let var = devs.iter().map(|d| (d - mean) * (d - mean)).sum::<f64>() / devs.len() as f64;
    var.sqrt()
}

/// 压力相对目标的相对误差（dB）：`10·log10(Σ|P−T|² / Σ|T|²)`；plan 给出时只算带内频点。
fn pressure_error_db_of(p: &[Vec<Cx>], target: &[Vec<Cx>], plan: Option<&BandPlan>) -> f64 {
    let k = target.first().map(|r| r.len()).unwrap_or(0);
    let mut mask = vec![true; k];
    if let Some(plan) = plan {
        for v in mask.iter_mut() {
            *v = false;
        }
        for bins in &plan.bins {
            for &b in bins {
                if b < k {
                    mask[b] = true;
                }
            }
        }
    }
    let mut num = 0.0f64;
    let mut den = 0.0f64;
    for (mi, row) in target.iter().enumerate() {
        for (ki, t) in row.iter().enumerate() {
            if !mask[ki] {
                continue;
            }
            let cur = match p.get(mi).and_then(|r| r.get(ki)) {
                Some(v) => *v,
                None => continue,
            };
            num += cur.sub(*t).norm_sqr();
            den += t.norm_sqr();
        }
    }
    if !(den.is_finite() && den > 0.0) {
        return f64::NAN;
    }
    10.0 * (num / den).max(1e-300).log10()
}
/// 目标可实现在性评估（给定 taps 能不能实现目标，不能就出降级建议）。
///
/// 两条判据：
/// - **计数判据**：每个控制点给出 2 个实约束（实/虚各一），L 个实 tap 提供 L 个自由度，
///   因此 L ≥ 2K 时精确插值在精确算术下可行（残差 0），L < 2K 时必然留残差；
/// - **数值判据**：带内「时间-带宽积」`2·B·T = 2·(f_hi−f_lo)·(taps/fs)` 才是 Gram 的有效
///   秩；远小于 2K 时，有效自由度由 gram_load_rel（Tikhonov 相对精度）决定，残差下界就在
///   那里。报告同时给出两个数，避免把「计数上可行」误读成「数值上可精确实现」。
#[derive(Clone, Debug, Default)]
pub struct Realizability {
    pub taps: usize,
    pub control_points: usize,
    pub real_constraints: usize,
    /// taps >= 2K（计数判据）。
    pub exact_by_count: bool,
    /// 2·B·T（带内时间-带宽积，数值有效自由度上界）。
    pub effective_dof: f64,
    pub band_low_hz: f64,
    pub band_high_hz: f64,
    pub fit_residual_max_db: f64,
    pub pressure_error_band_db: f64,
    pub threshold_db: f64,
    /// 降级建议（中文，按严重程度排序；空 = 目标可实现）。
    pub advice: Vec<String>,
}

impl Realizability {
    pub fn json(&self) -> Json {
        Json::obj(vec![
            ("taps", Json::Num(self.taps as f64)),
            ("control_points", Json::Num(self.control_points as f64)),
            ("real_constraints", Json::Num(self.real_constraints as f64)),
            ("exact_by_count", Json::Bool(self.exact_by_count)),
            ("effective_dof", Json::num(self.effective_dof)),
            ("band_low_hz", Json::num(self.band_low_hz)),
            ("band_high_hz", Json::num(self.band_high_hz)),
            ("fit_residual_max_db", Json::num(self.fit_residual_max_db)),
            (
                "pressure_error_band_db",
                Json::num(self.pressure_error_band_db),
            ),
            ("threshold_db", Json::num(self.threshold_db)),
            (
                "advice",
                Json::Arr(self.advice.iter().map(|s| Json::str(s.clone())).collect()),
            ),
        ])
    }
}

/// 评估给定 taps 下的可实现在性并生成降级建议。
///
/// - fit_residual_db：逐源拟合残差（dB；空 = 未知）；
/// - pressure_error_band_db：实现后带内压力相对误差（dB；NaN = 未知）。
#[allow(clippy::too_many_arguments)]
pub fn assess(
    taps: usize,
    freqs_hz: &[f64],
    fs: f64,
    fit_residual_db: &[f64],
    pressure_error_band_db: f64,
    // 目标达成度代理（带功率偏差 RMS）。逐 bin 复压力误差**不能**当判据：16384 taps 时实现已到
    // 地板，复误差仍有 2.9 dB（相位对不齐），但 TA 只剩 0.509 dB。
    ta_proxy_db: f64,
    threshold_db: f64,
) -> Realizability {
    let k = freqs_hz.len();
    let (lo, hi) = match (
        freqs_hz.iter().cloned().fold(f64::INFINITY, f64::min),
        freqs_hz.iter().cloned().fold(f64::NEG_INFINITY, f64::max),
    ) {
        (a, b) if a.is_finite() && b.is_finite() => (a, b),
        _ => (0.0, 0.0),
    };
    let bw = (hi - lo).max(0.0);
    let t_span = if fs > 0.0 { taps as f64 / fs } else { 0.0 };
    let effective_dof = 2.0 * bw * t_span;
    let real_constraints = 2 * k;
    let exact_by_count = taps >= real_constraints;
    let fit_residual_max_db = fit_residual_db
        .iter()
        .cloned()
        .filter(|v| v.is_finite())
        .fold(f64::NEG_INFINITY, f64::max);
    let mut advice: Vec<String> = Vec::new();
    if !exact_by_count {
        let need = real_constraints;
        let coarsen_third_oct = 10usize;
        advice.push(format!(
            "抽头不足（计数判据）：K={} 个控制点需要 2K={} 个实约束，当前 taps={} < {}。可选：① 把 taps 提到 >= {}；② 把控制点降到 <= {}（例如只保留 evaluated 1/3 oct 带中心的 {} 个点）；③ 接受更高拟合残差并在报告里标注为 PARTIAL。",
            k, need, taps, need, need, taps / 2, coarsen_third_oct
        ));
    }
    // 拟合残差已经很小时，数值自由度不再是个问题（16384 taps 时残差 −25 dB，已到地板）
    let fit_ok = fit_residual_max_db.is_finite() && fit_residual_max_db < -20.0;
    if effective_dof < real_constraints as f64 && !fit_ok {
        advice.push(format!(
            "数值自由度不足（时间-带宽积）：带内 2·B·T = {:.1} 远小于 2K={}，因此即使 taps>=2K 也不能逐点精确插值；实际可实现的频响细节由 gram_load_rel（Tikhonov 相对精度）决定。抽头翻倍到 {} 可把有效自由度提到 {:.1}。",
            effective_dof,
            real_constraints,
            taps * 2,
            2.0 * bw * (taps * 2) as f64 / fs
        ));
    }
    let over = if ta_proxy_db.is_finite() {
        ta_proxy_db > threshold_db
    } else {
        pressure_error_band_db.is_finite() && pressure_error_band_db > threshold_db
    };
    if over {
        let shown = if ta_proxy_db.is_finite() {
            ta_proxy_db
        } else {
            pressure_error_band_db
        };
        advice.push(format!(
            "实现残差超门限：目标达成度（代理，带功率偏差 RMS）{:.3} dB > 门限 {:.2} dB。若这是抽头预算的硬上限，可选：① 把拟合控制点抽稀到约 taps/16 … taps/32（实测：2048 taps 下 63–127 点略优于全 247 点，但抽到 8–15 点会因带间响应失控反而更差，见 FIR-IMPL.md 抽稀表）；② 把 taps 提到上一档（§4.1 曲线：4096 → 1.24 dB，8192 → 0.54 dB）；③ 放宽该频段的幅度目标并如实标注 PARTIAL。不要用直接截断/加窗降级——截断把误差摊到全带且不可控。",
            shown, threshold_db
        ));
    }
    if advice.is_empty() {
        advice.push("目标在给定抽头预算下可实现（计数与数值判据均通过）。".to_string());
    }
    Realizability {
        taps,
        control_points: k,
        real_constraints,
        exact_by_count,
        effective_dof,
        band_low_hz: lo,
        band_high_hz: hi,
        fit_residual_max_db,
        pressure_error_band_db,
        threshold_db,
        advice,
    }
}

/// 把重拟合统计 + 可实现在性拼成报告块。
pub fn report_json(cfg: &ImplAwareConfig, stats: &RefitStats, realiz: &Realizability) -> Json {
    let mean_fit = if stats.fit_residual_db.is_empty() {
        f64::NAN
    } else {
        stats
            .fit_residual_db
            .iter()
            .filter(|v| v.is_finite())
            .fold(0.0f64, |a, b| a + b)
            / stats.fit_residual_db.len() as f64
    };
    Json::obj(vec![
        ("config", cfg.json()),
        ("rounds", Json::Num(stats.rounds as f64)),
        (
            "per_source_fit_residual_db",
            Json::Arr(
                stats
                    .fit_residual_db
                    .iter()
                    .map(|v| Json::num(*v))
                    .collect(),
            ),
        ),
        ("mean_fit_residual_db", Json::num(mean_fit)),
        ("pressure_error_db", Json::num(stats.pressure_error_db)),
        (
            "pressure_error_band_db",
            Json::num(stats.pressure_error_band_db),
        ),
        ("oob_dev_max_db", Json::num(stats.oob_dev_max_db)),
        ("ta_proxy_db", Json::num(stats.ta_proxy_db)),
        (
            "per_source_peak_bound",
            Json::Arr(stats.peak_bound.iter().map(|v| Json::num(*v)).collect()),
        ),
        (
            "per_source_effort",
            Json::Arr(stats.effort.iter().map(|v| Json::num(*v)).collect()),
        ),
        ("realizability", realiz.json()),
    ])
}
#[cfg(test)]
mod tests {
    use super::*;

    const FS: f64 = 48_000.0;

    fn grid_freqs(n: usize, lo_hz: f64, hi_hz: f64) -> Vec<f64> {
        (0..n)
            .map(|i| lo_hz * (hi_hz / lo_hz).powf(i as f64 / (n as f64 - 1.0)))
            .collect()
    }

    /// Dirichlet 闭式必须与直接求和一致（含 Δ→0 的极限）。
    #[test]
    fn dirichlet_kernels_match_direct_sum() {
        let n = 97usize;
        for &delta in &[0.0, 1e-9, 1e-3, 0.05, 0.7, 2.1] {
            let (d, s) = dirichlet_kernels(delta, n);
            let (mut dr, mut si) = (0.0f64, 0.0f64);
            for t in 0..n {
                dr += (delta * t as f64).cos();
                si += (delta * t as f64).sin();
            }
            assert!(
                (d - dr).abs() < 1e-9 * n as f64 + 1e-9,
                "D({delta}) 闭式 {d} != 直接 {dr}"
            );
            assert!(
                (s - si).abs() < 1e-9 * n as f64 + 1e-9,
                "SK({delta}) 闭式 {s} != 直接 {si}"
            );
        }
    }

    /// 目标本身是某个短 FIR 的响应对 ⇒ 加权最小二乘必须精确重建该响应（残差 ≈ 0）。
    #[test]
    fn weighted_ls_reproduces_representable_target() {
        let freqs = grid_freqs(12, 25.0, 200.0);
        let taps = 256usize;
        let mut h_true = vec![0.0f64; taps];
        for (t, v) in h_true.iter_mut().enumerate().take(40) {
            let x = t as f64;
            *v = 0.5 * (-0.12 * x).exp() * (0.3 * x).cos();
        }
        h_true[80] = -0.25;
        let c = fir::fir_response(&h_true, &freqs, FS);
        let weights = vec![1.0f64; freqs.len()];
        let fit = FirFit::build(&freqs, FS, taps, &weights, 1e-9).expect("firfit");
        let h = fit.design(&c).expect("design");
        let res = fit.residual_db(&h, &c);
        assert!(res < -60.0, "可表示目标的重建残差 {res} dB 过大");
        let g = fir::fir_response(&h, &freqs, FS);
        for (a, b) in g.iter().zip(c.iter()) {
            assert!(
                (a.sub(*b).abs()) < 1e-3,
                "响应偏差 {} 过大",
                a.sub(*b).abs()
            );
        }
    }

    /// 常通带 + 公共延迟的目标 ⇒ 解出的 FIR 频响等于 e^{-jωD}（δ_D 的实现）。
    #[test]
    fn constant_delay_target_is_pure_delay_response() {
        let freqs = grid_freqs(16, 20.0, 200.0);
        let taps = 512usize;
        let delay = 256usize;
        let c: Vec<Cx> = freqs
            .iter()
            .map(|f| Cx::exp_neg_j(std::f64::consts::TAU * f * delay as f64 / FS))
            .collect();
        let weights = vec![1.0f64; freqs.len()];
        let fit = FirFit::build(&freqs, FS, taps, &weights, 1e-9).expect("firfit");
        let h = fit.design(&c).expect("design");
        assert!(fit.residual_db(&h, &c) < -80.0);
        let g = fir::fir_response(&h, &freqs, FS);
        for (a, b) in g.iter().zip(c.iter()) {
            assert!(
                (a.sub(*b).abs()) < 1e-5,
                "|G−e^{{-jωD}}|={}",
                a.sub(*b).abs()
            );
        }
    }

    /// 重要度权重：每个 evaluated 带内的权重和相同（每带等权）。
    #[test]
    fn importance_weights_equalise_bands() {
        let freqs: Vec<f64> = (0..10).map(|i| 20.0 + 5.0 * i as f64).collect();
        let plan = BandPlan::from_centers(&[25.0, 55.0], &freqs);
        let w = importance_weights(&freqs, &plan);
        let s0: f64 = plan.bins[0].iter().map(|b| w[*b]).sum();
        let s1: f64 = plan.bins[1].iter().map(|b| w[*b]).sum();
        assert!(s0 > 0.0 && s1 > 0.0);
        assert!((s0 - s1).abs() < 1e-9, "带权和 {s0} vs {s1}");
    }

    /// 相对误差权重在深零点被 floor 截止（不会趋于无穷）。
    #[test]
    fn relative_weights_floor_deep_nulls() {
        let c = vec![Cx::new(1.0, 0.0), Cx::new(1e-6, 0.0), Cx::new(1.0, 0.0)];
        let imp = vec![1.0, 1.0, 1.0];
        let w = relative_weights(&c, &imp, 1e-2);
        assert!(
            (w[1] / w[0] - 100.0).abs() < 1e-6,
            "w[1]/w[0]={}",
            w[1] / w[0]
        );
        assert!((w[2] / w[0] - 1.0).abs() < 1e-12);
    }

    /// 最小范数修正必须精确满足 H·δG = r。
    #[test]
    fn min_norm_solve_hits_residual() {
        let hk: Vec<Vec<Cx>> = vec![
            vec![Cx::new(1.0, 0.2), Cx::new(0.3, -0.4), Cx::new(0.1, 0.05)],
            vec![Cx::new(-0.5, 0.1), Cx::new(0.9, 0.0), Cx::new(0.2, 0.7)],
            vec![Cx::new(0.0, 0.3), Cx::new(0.4, 0.4), Cx::new(1.1, -0.2)],
        ];
        let r = vec![Cx::new(0.2, -0.1), Cx::new(-0.3, 0.25), Cx::new(0.05, 0.4)];
        let z = min_norm_solve(&hk, &r).expect("solve");
        let n = hk[0].len();
        let delta: Vec<Cx> = (0..n)
            .map(|ni| {
                let mut acc = Cx::zero();
                for (mi, row) in hk.iter().enumerate() {
                    acc = acc.add(row[ni].conj().mul(z[mi]));
                }
                acc
            })
            .collect();
        for (mi, row) in hk.iter().enumerate() {
            let mut acc = Cx::zero();
            for ni in 0..n {
                acc = acc.add(row[ni].mul(delta[ni]));
            }
            assert!(
                acc.sub(r[mi]).abs() < 1e-9,
                "第 {mi} 个 mic 残差 {} 未被满足",
                acc.sub(r[mi]).abs()
            );
        }
    }

    /// refit 端到端：可表示目标 ⇒ 实现响应与目标一致（方案 A）。
    #[test]
    fn refit_weighted_ls_realises_target() {
        let freqs = grid_freqs(10, 25.0, 200.0);
        let taps = 256usize;
        let delay = 128usize;
        let n_src = 2usize;
        // 目标必须**物理可实现**：用两个短 FIR 的真实频响当理想解（再除掉公共延迟），
        // 否则在 20–200 Hz 这种带宽下 256 taps 的有效自由度（2·B·T≈1.9）根本装不下
        // 任意的 10 点复响应——那是本模块要测量/报告的「可实现在性」问题，不是拟合器问题。
        let mut f_resp: Vec<Vec<Cx>> = vec![vec![Cx::zero(); n_src]; freqs.len()];
        for ni in 0..n_src {
            let mut h_true = vec![0.0f64; taps];
            for (t, v) in h_true.iter_mut().enumerate().take(48) {
                let x = t as f64;
                *v = (0.35 + 0.1 * ni as f64) * (-0.09 * x).exp() * (0.21 * x).cos();
            }
            h_true[100 + 17 * ni] = 0.3 - 0.1 * ni as f64;
            let g_true = fir::fir_response(&h_true, &freqs, FS);
            for (ki, f) in freqs.iter().enumerate() {
                let un_delay = Cx::exp_pos_j(std::f64::consts::TAU * f * delay as f64 / FS);
                f_resp[ki][ni] = g_true[ki].mul(un_delay);
            }
        }
        let importance = vec![1.0f64; freqs.len()];
        let cfg = ImplAwareConfig {
            enabled: true,
            // 本测试验「可表示目标能否被精确实现」，用最小正则（默认 1e-4 是有意的欠拟合折中）
            gram_load_rel: 1e-9,
            ..Default::default()
        };
        let input = RefitInput {
            freqs_hz: &freqs,
            fs: FS,
            taps,
            delay_samples: delay,
            cap: 0.0,
            f_resp: &f_resp,
            anchor_hz: &[],
            h_design: None,
            pressure_target: None,
            plan: None,
        };
        let out = refit(&input, &cfg, &importance).expect("refit");
        assert_eq!(out.h.len(), n_src);
        assert_eq!(out.h[0].len(), taps);
        for (ni, g) in out.g_actual.iter().enumerate() {
            for (ki, f) in freqs.iter().enumerate() {
                let target = f_resp[ki][ni]
                    .mul(Cx::exp_neg_j(std::f64::consts::TAU * f * delay as f64 / FS));
                assert!(
                    g[ki].sub(target).abs() < 1e-3,
                    "源 {ni} 频点 {ki} 响应偏差 {}",
                    g[ki].sub(target).abs()
                );
            }
        }
        assert!(out.stats.fit_residual_db.iter().all(|v| *v < -60.0));
    }

    /// 方案 B 必须能跑通并在压力口径上不劣于方案 A（不可实现目标下）。
    #[test]
    fn refit_alternating_runs_and_does_not_worsen_pressure() {
        let freqs = grid_freqs(12, 25.0, 200.0);
        let taps = 24usize; // 2K=24，故意卡在欠定边界
        let delay = 12usize;
        let n_src = 2usize;
        // 单 design mic 的植物：两源同相；压力目标 = 某个 40-tap 滤波器的响应（不可实现）
        let mut h_true = vec![0.0f64; 64];
        for (t, v) in h_true.iter_mut().enumerate() {
            *v = 0.3 * (-0.2 * t as f64).exp() * (0.7 * t as f64).cos();
        }
        let a_taps = fir::fir_response(&h_true, &freqs, FS);
        let mut f_resp: Vec<Vec<Cx>> = vec![vec![Cx::new(0.5, 0.0); n_src]; freqs.len()];
        for ki in 0..freqs.len() {
            f_resp[ki][0] = a_taps[ki].scale(0.5);
            f_resp[ki][1] = a_taps[ki].scale(0.5);
        }
        let h_design: Vec<Vec<Vec<Cx>>> = vec![vec![vec![Cx::new(1.0, 0.0); n_src]; freqs.len()]];
        let pressure_target: Vec<Vec<Cx>> = vec![a_taps.clone()];
        let importance = vec![1.0f64; freqs.len()];
        let cfg_a = ImplAwareConfig {
            enabled: true,
            ..Default::default()
        };
        let cfg_b = ImplAwareConfig {
            enabled: true,
            mode: ImplAwareMode::Alternating,
            alt_rounds: 3,
            ..Default::default()
        };
        let run = |cfg: &ImplAwareConfig| {
            let input = RefitInput {
                freqs_hz: &freqs,
                fs: FS,
                taps,
                delay_samples: delay,
                cap: 0.0,
                f_resp: &f_resp,
                anchor_hz: &[],
                h_design: Some(&h_design),
                pressure_target: Some(&pressure_target),
                plan: None,
            };
            refit(&input, cfg, &importance).expect("refit")
        };
        let a = run(&cfg_a);
        let b = run(&cfg_b);
        assert!(b.stats.rounds >= 1, "方案 B 没有执行交替轮次");
        assert!(a.stats.pressure_error_db.is_finite());
        assert!(b.stats.pressure_error_db.is_finite());
        assert!(
            b.stats.pressure_error_db <= a.stats.pressure_error_db + 1e-6,
            "交替优化把压力误差从 {} dB 变成 {} dB",
            a.stats.pressure_error_db,
            b.stats.pressure_error_db
        );
    }

    /// 可实现在性建议：抽头不足时必须给出降级建议；充足时给出「可实现」。
    #[test]
    fn realizability_advice_rules() {
        let freqs = grid_freqs(20, 20.0, 200.0);
        let bad = assess(8, &freqs, FS, &[-20.0], 1.5, 1.5, 0.5);
        assert!(!bad.exact_by_count);
        assert!(bad.advice.len() >= 2, "抽头不足时应给出多条建议");
        assert!(bad.advice.iter().any(|s| s.contains("抽头不足")));
        let good = assess(2048, &freqs, FS, &[-90.0], 0.01, 0.01, 0.5);
        assert!(good.exact_by_count);
        assert!(good.advice.iter().any(|s| s.contains("可实现")));
        assert!(good.effective_dof > 0.0);
        // 门限检查在压力误差超限时触发
        let over = assess(2048, &freqs, FS, &[-30.0], 9.0, 2.0, 0.5);
        assert!(over.advice.iter().any(|s| s.contains("实现残差超门限")));
    }
}
