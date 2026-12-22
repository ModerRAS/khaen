//! 四阶段联合优化：LF MIMO 初始 → HF 常规校准 → 全系统评估 → 联合调整（优先交越区）。
//!
//! 统一目标函数（与 `Weights` 一致）：
//!
//! `J = J_target + μ·J_spatial + λ·J_regularization`
//!
//! - `J_target = Σ_{p,i,k} wp·wj[k]·|H_total[p][i][k] − T[k]|² / Σ wp·wj[k]·|T[k]|²`
//! - `J_spatial = Σ_{p,i,k} wp·ws[k]·|H_total[p][i][k] − ȳ_i[k]|² / Σ wp·wj[k]·|T[k]|²`
//! - 正则化在各分支求解器内部（Tikhonov，`reg`）生效。
//!
//! 阶段 4 采用块坐标下降（交替优化 LF / HF 分支）：每次把“另一分支的当前贡献”从目标中扣除，
//! 用联合权重（150–250 Hz 权重 ×2，空间项保护 LF 空间结果）重解该分支；新解与旧解在
//! `α∈{0,0.25,0.5,0.75,1}` 上对统一目标做线搜索混合，限制对 LF 空间/目标的破坏。

use std::time::Instant;

use anyhow::{bail, Result};
use serde::Serialize;

use crate::crossover::Crossover;
use crate::hf_cal::{solve_hf_cal, HfCalOptions};
use crate::lf_mimo::{solve_lf_mimo, LfMimoOptions};
use crate::linalg::Cx;
use crate::metrics::{evaluate_system, reference_position, BandMetrics};
use crate::model::{
    input_targets, lf_branch_targets, smoothstep, total_response, DualRateConfig, HfMode,
    HfSolution, LfSolution, PhaseMode, PlantSet, TargetCurve, TotalResponse, Weights,
};

/// 统一目标函数分量（归一化：目标功率为分母）。
///
/// 物理约定（重要）：在 HF 频段，同一扬声器到不同座位的传播延迟差可达 1–4 ms，逐扬声器 HF 滤波器
/// 无法同时对齐所有座位的 HF 相位；把“逐位置复误差”直接计入 J_target 会让 J 被不可控量主导。
/// 因此：
/// - `j_mag`：全位置加权**幅度**目标误差（功率平均 |y_p| 与 |T| 的平方差）——目标曲线拟合；
/// - `j_phase`：**参考位（主听位）**复数误差——相位/延迟/交越在听音位上的协调；
/// - `j_target = j_mag + j_phase`；
/// - `j_spatial`：跨位置**复数**方差（仅 LF/交越，ν 权重 0 以上 300 Hz）——LF MIMO 空间控制；
/// - `j_total = j_target + μ·j_spatial`。
#[derive(Clone, Debug, Serialize, Default)]
pub struct Objective {
    pub j_target: f64,
    pub j_mag: f64,
    pub j_phase: f64,
    pub j_spatial: f64,
    pub mu: f64,
    pub j_total: f64,
}

/// 联合优化配置。
#[derive(Clone, Debug)]
pub struct JointOptions {
    pub lf_taps: usize,
    pub hf_taps: usize,
    pub hf_mode: HfMode,
    pub hf_phase: PhaseMode,
    pub hf_peq_bands: usize,
    pub lf_max_iterations: usize,
    pub lf_tolerance: f64,
    pub lf_gain_rounds: usize,
    pub hf_max_iterations: usize,
    pub hf_tolerance: f64,
    pub hf_gain_rounds: usize,
    /// 阶段 4 的交替轮数（每轮先更新 LF 再更新 HF）。
    pub joint_rounds: usize,
}

impl JointOptions {
    pub fn from_config(cfg: &DualRateConfig) -> Self {
        Self {
            lf_taps: cfg.lf_taps,
            hf_taps: cfg.hf_taps,
            hf_mode: HfMode::Fir,
            hf_phase: PhaseMode::Mixed,
            hf_peq_bands: 10,
            lf_max_iterations: 120,
            lf_tolerance: 1e-4,
            lf_gain_rounds: 4,
            hf_max_iterations: 100,
            hf_tolerance: 1e-4,
            hf_gain_rounds: 4,
            joint_rounds: 2,
        }
    }
}

impl Default for JointOptions {
    fn default() -> Self {
        Self::from_config(&DualRateConfig::default())
    }
}

/// 单阶段报告（基线 / 阶段 1 / 阶段 2 / 阶段 3 评估 / 阶段 4 各轮）。
#[derive(Clone, Debug, Serialize)]
pub struct StageReport {
    pub name: String,
    /// 标准四频带指标（LF / Xover / HF / Full）。
    pub metrics: Vec<BandMetrics>,
    /// 统一目标函数（联合权重；μ = joint_spatial_weight）。
    pub objective: Objective,
    pub lf_max_gain_db: f64,
    pub hf_max_gain_db: f64,
    pub elapsed_ms: f64,
    pub notes: String,
}

/// 联合优化结果。
#[derive(Clone, Debug)]
pub struct JointResult {
    /// 最终 LF MIMO 滤波器。
    pub lf: LfSolution,
    /// 最终 HF 校准滤波器。
    pub hf: HfSolution,
    /// 最终总响应。
    pub total: TotalResponse,
    pub target: TargetCurve,
    pub weights: Weights,
    /// 阶段 1 的 LF 解（用于对比）。
    pub stage1_lf: LfSolution,
    /// 阶段 2 的 HF 解（用于对比）。
    pub stage2_hf: HfSolution,
    /// 阶段报告：0 基线、1 LF MIMO、2 HF 校准、3 全系统评估、4 联合优化各轮。
    pub stages: Vec<StageReport>,
}

impl JointResult {
    pub fn final_stage(&self) -> &StageReport {
        self.stages.last().expect("至少有一个阶段")
    }
    pub fn final_metrics(&self) -> &[BandMetrics] {
        &self.final_stage().metrics
    }
}

/// 统一目标函数（给定总响应）。定义见 [`Objective`]。
pub fn objective_from_total(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    target: &TargetCurve,
    weights: &Weights,
    total: &TotalResponse,
) -> Objective {
    let bins = total.freqs.len();
    let t_all = target.complex(cfg);
    let n_hf = plants.n_hf_speakers;
    let pw = plants.position_weights();
    let n_p = plants.n_positions();
    let n_i = plants.n_inputs;
    let refp = reference_position(plants);
    // 逐输入系统目标：卫星（i < n_hf）为 T；Sub（i >= n_hf，只 LF）为 T_sub = T·C_LP。
    // Sub 不参与 HF 目标/求解；在 J 中其高频目标幅度随 C_LP 衰减，贡献自然趋零。
    let targets: Vec<Vec<Cx>> = (0..n_i)
        .map(|i| {
            if i < n_hf {
                t_all.clone()
            } else {
                (0..bins).map(|k| t_all[k] * total.c_lp[k]).collect()
            }
        })
        .collect();
    let mut norm = 0.0f64;
    for i in 0..n_i {
        for k in 0..bins {
            norm += weights.joint_freq[k] * targets[i][k].norm_sqr();
        }
    }
    let norm = norm.max(1e-30);
    let mut mag_pow = 0.0f64;
    let mut phase_pow = 0.0f64;
    let mut sp_pow = 0.0f64;
    for k in 0..bins {
        let w = weights.joint_freq[k];
        let ws = weights.joint_spatial_freq[k];
        for i in 0..n_i {
            let tk = targets[i][k];
            let tk_mag = tk.norm();
            let mut mean = Cx::new(0.0, 0.0);
            let mut pw_sum = 0.0f64;
            for p in 0..n_p {
                let y = total.total[p][i][k];
                mean += y * pw[p];
                pw_sum += pw[p] * y.norm_sqr();
            }
            // 幅度目标误差（功率平均幅度 vs |T_i|）
            let rms = pw_sum.sqrt();
            let dm = rms - tk_mag;
            mag_pow += w * dm * dm;
            // 参考位复误差
            let e_ref = total.total[refp][i][k] - tk;
            phase_pow += w * e_ref.norm_sqr();
            // 跨位置复方差
            if ws > 0.0 {
                for p in 0..n_p {
                    let d = total.total[p][i][k] - mean;
                    sp_pow += pw[p] * ws * d.norm_sqr();
                }
            }
        }
    }
    let j_mag = mag_pow / norm;
    let j_phase = phase_pow / norm;
    let j_spatial = sp_pow / norm;
    let mu = weights.joint_spatial_weight;
    Objective {
        j_target: j_mag + j_phase,
        j_mag,
        j_phase,
        j_spatial,
        mu,
        j_total: j_mag + j_phase + mu * j_spatial,
    }
}

fn build_stage(
    name: &str,
    plants: &PlantSet,
    cfg: &DualRateConfig,
    target: &TargetCurve,
    weights: &Weights,
    total: &TotalResponse,
    lf_max_gain_db: f64,
    hf_max_gain_db: f64,
    elapsed_ms: f64,
    notes: &str,
) -> StageReport {
    StageReport {
        name: name.to_string(),
        metrics: evaluate_system(cfg, plants, total, target),
        objective: objective_from_total(plants, cfg, target, weights, total),
        lf_max_gain_db,
        hf_max_gain_db,
        elapsed_ms,
        notes: notes.to_string(),
    }
}

fn lf_opts(
    weights: &Weights,
    cfg: &DualRateConfig,
    plants: &PlantSet,
    opts: &JointOptions,
    freq_weights: &[f64],
    spatial_weight: f64,
    spatial_freq_weights: &[f64],
) -> LfMimoOptions {
    LfMimoOptions {
        taps: opts.lf_taps.min(cfg.lf_fft_len()),
        max_iterations: opts.lf_max_iterations,
        tolerance: opts.lf_tolerance,
        reg: weights.lf_reg,
        freq_weights: freq_weights.to_vec(),
        position_weights: plants.positions.iter().map(|p| p.weight).collect(),
        spatial_weight,
        spatial_freq_weights: spatial_freq_weights.to_vec(),
        max_gain_db: weights.lf_max_gain_db,
        cap_band: weights.lf_cap_band,
        gain_rounds: opts.lf_gain_rounds,
    }
}

fn hf_opts(
    weights: &Weights,
    cfg: &DualRateConfig,
    plants: &PlantSet,
    opts: &JointOptions,
    freq_weights: &[f64],
    spatial_weight: f64,
    spatial_freq_weights: &[f64],
) -> HfCalOptions {
    HfCalOptions {
        mode: opts.hf_mode,
        phase: opts.hf_phase,
        taps: opts.hf_taps.min(cfg.nfft),
        peq_bands: opts.hf_peq_bands,
        freq_weights: freq_weights.to_vec(),
        position_weights: plants.positions.iter().map(|p| p.weight).collect(),
        spatial_weight,
        spatial_freq_weights: spatial_freq_weights.to_vec(),
        reg: weights.hf_reg,
        max_gain_db: weights.hf_max_gain_db,
        cap_band: weights.hf_cap_band,
        max_iterations: opts.hf_max_iterations,
        tolerance: opts.hf_tolerance,
        gain_rounds: opts.hf_gain_rounds,
    }
}

/// 残差目标：`T_sys,i − 分支当前贡献`（[i][p][k]）。
/// `t_sys[i][k]` 是逐输入系统目标：卫星 T，Sub T_sub = T·C_LP（Sub 的 HF 贡献恒为 0）。
fn residual_targets(
    t_sys: &[Vec<Cx>],
    branch: &[Vec<Vec<Cx>>],
    n_i: usize,
    n_p: usize,
    bins: usize,
) -> Vec<Vec<Vec<Cx>>> {
    let mut out = vec![vec![vec![Cx::new(0.0, 0.0); bins]; n_p]; n_i];
    for i in 0..n_i {
        for p in 0..n_p {
            for k in 0..bins {
                out[i][p][k] = t_sys[i][k] - branch[p][i][k];
            }
        }
    }
    out
}

/// 联合阶段 LF 分支的频率权重：LF 频段 1，交越 150–250 Hz 内升到 2，200→360 Hz 余弦降到 0
/// （HF 频段由 HF 分支负责；LF 只负责 LF + 交越补偿）。
fn lf_joint_weights(cfg: &DualRateConfig) -> Vec<f64> {
    cfg.freqs()
        .iter()
        .map(|f| {
            let f = *f;
            let boost = 1.0 + smoothstep(f, 150.0, 170.0) * (1.0 - smoothstep(f, 230.0, 250.0));
            smoothstep(f, 10.0, 25.0) * (1.0 - smoothstep(f, 200.0, 360.0)) * boost
        })
        .collect()
}

/// 稳健的 HF 目标构造（相对“逐位置复残差目标”的改进，关键设计）：
///
/// 对每个扬声器 s、频点 k：
/// - 各位置理想滤波器 `W_ideal_p[k] = (T[k] − LFcontrib[p][s][k]) / a_p[k]`（`a_p = C_HP·H[p][s]`）；
/// - 幅度目标取功率平均 `|W_t[k]| = sqrt(Σ_p wp·|W_ideal_p|²)`（= 多位置平均幅度/功率目标；避免相位相消导致
///   的过度提升，也避免复平均 LS 在跨位置相位随机时产生的逐位置深谷/尖峰）；
/// - 相位取**参考位（主听位）**：`arg W_t = arg(W_ideal_ref)`，使主听位 HF 相位/延迟与目标一致、与 LF 交越同相；
/// - 把目标改写为“逐位置参考目标” `targets'[s][p][k] = a_p[k]·W_t[k]`：它对每个位置恰好可实现，
///   于是 Mixed（直接残差 CGLS）/Linear/MinPhase/PEQ 四种模式都等价于在拟合同一个稳健目标 W_t，
///   差别只在相位族（Mixed=参考位相位；Linear=线性相位；MinPhase/PEQ=最小相位）。
///
/// 幅度上限：`|W_t| ≤ 10^(hf_max_gain_db/20)`（避免低频 C_HP 很小时理想滤波器爆掉；LF 频段 HF 权重为 0，不受影响）。
fn robust_hf_targets(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    t_full: &[Cx],
    lf_branch: &[Vec<Vec<Cx>>],
    hf_max_gain_db: f64,
) -> Vec<Vec<Vec<Cx>>> {
    let (_, c_hp) = xover.responses(&cfg.freqs());
    let wp = plants.position_weights();
    let refp = reference_position(plants);
    let cap = 10f64.powf(hf_max_gain_db / 20.0);
    // HF 只对前 n_hf 只卫星构造目标/求解；Sub（索引 >= n_hf）不参与，也不生成 HF 目标。
    let n_hf = plants.n_hf_speakers;
    let n_p = plants.n_positions();
    let bins = cfg.bins();
    let mut out = vec![vec![vec![Cx::new(0.0, 0.0); bins]; n_p]; n_hf];
    for s in 0..n_hf {
        for k in 0..bins {
            let mut mag2 = 0.0f64;
            let mut msum = 0.0f64;
            let mut w_ref = Cx::new(0.0, 0.0);
            let mut has_ref = false;
            for p in 0..n_p {
                let a = c_hp[k] * plants.positions[p].h[s][k];
                if a.norm() < 1e-9 {
                    continue;
                }
                let r = t_full[k] - lf_branch[p][s][k];
                let w = r / a;
                let m = w.norm();
                if !(m.is_finite() && m > 0.0) {
                    continue;
                }
                mag2 += wp[p] * m * m;
                msum += wp[p];
                if p == refp {
                    w_ref = w;
                    has_ref = true;
                }
            }
            let w_t = if msum > 0.0 {
                let mag = (mag2 / msum).sqrt().min(cap);
                let phase = if has_ref && w_ref.norm() > 1e-12 {
                    w_ref.arg()
                } else {
                    0.0
                };
                Cx::from_polar(mag, phase)
            } else {
                Cx::new(0.0, 0.0)
            };
            for p in 0..n_p {
                let a = c_hp[k] * plants.positions[p].h[s][k];
                out[s][p][k] = a * w_t;
            }
        }
    }
    out
}

fn blend_lf(a: &LfSolution, b: &LfSolution, alpha: f64) -> LfSolution {
    if alpha <= 0.0 {
        return a.clone();
    }
    if alpha >= 1.0 {
        return b.clone();
    }
    let mut filters = a.filters.clone();
    for s in 0..filters.len() {
        for i in 0..filters[s].len() {
            for t in 0..filters[s][i].len() {
                let bv = b
                    .filters
                    .get(s)
                    .and_then(|r| r.get(i))
                    .and_then(|v| v.get(t))
                    .copied()
                    .unwrap_or(0.0);
                filters[s][i][t] = (1.0 - alpha) * filters[s][i][t] + alpha * bv;
            }
        }
    }
    LfSolution {
        taps: a.taps,
        filters,
    }
}

fn blend_hf(a: &HfSolution, b: &HfSolution, alpha: f64) -> HfSolution {
    if alpha <= 0.0 {
        return a.clone();
    }
    if alpha >= 1.0 {
        return b.clone();
    }
    match (&a.mode, &b.mode) {
        (HfMode::Fir, HfMode::Fir) => {
            let mut fir = a.fir.clone();
            for s in 0..fir.len() {
                for t in 0..fir[s].len() {
                    let bv = b.fir.get(s).and_then(|v| v.get(t)).copied().unwrap_or(0.0);
                    fir[s][t] = (1.0 - alpha) * fir[s][t] + alpha * bv;
                }
            }
            HfSolution {
                mode: a.mode,
                phase: a.phase,
                fir,
                peq: a.peq.clone(),
            }
        }
        // PEQ：biquad 级联不能线性混合；线搜索只在 α∈{0,1} 上取（见 line_search_hf）。
        _ => a.clone(),
    }
}

fn line_search_lf(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    weights: &Weights,
    lf_cur: &LfSolution,
    lf_solved: &LfSolution,
    hf: &HfSolution,
) -> Result<(LfSolution, f64, Objective)> {
    let alphas = [1.0f64, 0.75, 0.5, 0.25, 0.0];
    let mut best: Option<(LfSolution, f64, Objective)> = None;
    for &a in &alphas {
        let cand = blend_lf(lf_cur, lf_solved, a);
        let tr = total_response(plants, &cand, hf, xover, cfg)?;
        let obj = objective_from_total(plants, cfg, target, weights, &tr);
        let better = match &best {
            None => true,
            Some((_, _, o)) => obj.j_total < o.j_total - 1e-12,
        };
        if better {
            best = Some((cand, a, obj));
        }
    }
    Ok(best.expect("至少有一个候选"))
}

fn line_search_hf(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    weights: &Weights,
    hf_cur: &HfSolution,
    hf_solved: &HfSolution,
    lf: &LfSolution,
) -> Result<(HfSolution, f64, Objective)> {
    // FIR 可混合；PEQ 只在 {0,1} 上选。
    let alphas: &[f64] = if hf_solved.mode == HfMode::Fir {
        &[1.0, 0.75, 0.5, 0.25, 0.0]
    } else {
        &[1.0, 0.0]
    };
    let mut best: Option<(HfSolution, f64, Objective)> = None;
    for &a in alphas {
        let cand = blend_hf(hf_cur, hf_solved, a);
        let tr = total_response(plants, lf, &cand, xover, cfg)?;
        let obj = objective_from_total(plants, cfg, target, weights, &tr);
        let better = match &best {
            None => true,
            Some((_, _, o)) => obj.j_total < o.j_total - 1e-12,
        };
        if better {
            best = Some((cand, a, obj));
        }
    }
    Ok(best.expect("至少有一个候选"))
}

/// 仅做 HF 常规校准（LF 保持 identity 直通）——用于 Test 3 的“高频校准单独效果”对照。
/// 返回 `(hf_solution, hf_max_gain_db, total_response)`。
pub fn solve_hf_only(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    weights: &Weights,
    opts: &JointOptions,
) -> Result<(HfSolution, f64, TotalResponse)> {
    cfg.validate()?;
    plants.validate(cfg)?;
    weights.validate(cfg)?;
    let n_s = plants.n_speakers;
    let n_i = plants.n_inputs;
    let n_hf = plants.n_hf_speakers;
    let t_full = target.complex(cfg);
    let lf_id = LfSolution::identity(cfg, n_s, n_i);
    let hf_id = HfSolution::identity(cfg, n_hf);
    let tr0 = total_response(plants, &lf_id, &hf_id, xover, cfg)?;
    let targets_hf =
        robust_hf_targets(plants, cfg, xover, &t_full, &tr0.lf, weights.hf_max_gain_db);
    let opts_hf = hf_opts(
        weights,
        cfg,
        plants,
        opts,
        &weights.hf_freq,
        weights.hf_spatial_weight,
        &weights.hf_spatial_freq,
    );
    let res = solve_hf_cal(plants, cfg, xover, &targets_hf, &opts_hf)?;
    let tr = total_response(plants, &lf_id, &res.solution, xover, cfg)?;
    Ok((res.solution, res.max_gain_db, tr))
}

/// 分支级指标：某分支贡献（`[p][i][k]`）相对**逐输入**分支目标（`[i][p][k]`）的带内复数误差与空间标准差。
/// 返回 `(rms_complex_err_db, mag_mean_abs_dev_db, spatial_std_mean_db)`。
/// - LF 分支：传入全部 n_i 个输入（卫星 T_LF，Sub T_sub=T·C_LP）；
/// - HF 分支：只传入前 n_hf 只卫星的目标（Sub 不进入 HF 分支指标/目标）。
pub fn branch_metrics(
    cfg: &DualRateConfig,
    plants: &PlantSet,
    branch: &[Vec<Vec<Cx>>],
    target_branch: &[Vec<Vec<Cx>>],
    band: (f64, f64),
) -> (f64, f64, f64) {
    let freqs = cfg.freqs();
    let idx: Vec<usize> = freqs
        .iter()
        .enumerate()
        .filter(|(_, f)| **f >= band.0 && **f <= band.1)
        .map(|(k, _)| k)
        .collect();
    let pw = plants.position_weights();
    let n_p = plants.n_positions();
    let n_i = plants.n_inputs.min(target_branch.len());
    let mut err_pow = 0.0f64;
    let mut tgt_pow = 0.0f64;
    let mut mag_sum = 0.0f64;
    let mut mag_w = 0.0f64;
    let mut std_sum = 0.0f64;
    let mut std_cnt = 0.0f64;
    for i in 0..n_i {
        for &k in &idx {
            let mut mean = 0.0f64;
            for p in 0..n_p {
                mean += pw[p] * 20.0 * branch[p][i][k].norm().max(1e-12).log10();
            }
            for p in 0..n_p {
                let tpk = target_branch[i][p][k];
                let e = branch[p][i][k] - tpk;
                err_pow += pw[p] * e.norm_sqr();
                tgt_pow += pw[p] * tpk.norm_sqr();
                let d = 20.0 * (branch[p][i][k].norm().max(1e-12) / tpk.norm().max(1e-12)).log10();
                mag_sum += pw[p] * d.abs();
                mag_w += pw[p];
                let dm = 20.0 * branch[p][i][k].norm().max(1e-12).log10() - mean;
                std_sum += pw[p] * dm * dm;
                std_cnt += pw[p];
            }
        }
    }
    let rms = if tgt_pow > 1e-30 {
        10.0 * (err_pow / tgt_pow).log10()
    } else {
        f64::NAN
    };
    let spatial = (std_sum / std_cnt.max(1e-30)).sqrt();
    (rms, mag_sum / mag_w.max(1e-30), spatial)
}

/// 固定 HF 解，重新优化 LF MIMO 分支（用于让 LF 适配预算约束的混合相位 HF FIR）。
///
/// 与大联合的阶段 4 使用同一套联合目标与权重：当前固定 HF 的总响应先从逐输入系统目标中
/// 扣除，再以联合权重解 LF；新解与原 LF 在当前固定 HF 下做线搜索，不保证单步使 J 严格下降。
/// 返回的 total/objective 对应线搜索后的 LF 与传入的固定 HF，可直接与该组合的 J 比较。
pub fn optimize_lf_with_fixed_hf(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    weights: &Weights,
    opts: &JointOptions,
    lf_current: &LfSolution,
    fixed_hf: &HfSolution,
) -> Result<FixedHfLfOptimization> {
    cfg.validate()?;
    plants.validate(cfg)?;
    weights.validate(cfg)?;
    if target.gain_db.len() != cfg.bins() {
        bail!(
            "目标曲线长度 {} != bins {}",
            target.gain_db.len(),
            cfg.bins()
        );
    }
    let bins = cfg.bins();
    let n_p = plants.n_positions();
    let n_i = plants.n_inputs;
    let t_sys = input_targets(plants, cfg, xover, target);
    let current_total = total_response(plants, lf_current, fixed_hf, xover, cfg)?;
    let targets_lf = residual_targets(&t_sys, &current_total.hf, n_i, n_p, bins);
    let joint_weights = lf_joint_weights(cfg);
    let solve_opts = lf_opts(
        weights,
        cfg,
        plants,
        opts,
        &joint_weights,
        weights.lf_spatial_weight,
        &weights.lf_spatial_freq,
    );
    let solved = solve_lf_mimo(plants, cfg, xover, &targets_lf, &solve_opts)?;
    let (lf, alpha, objective) = line_search_lf(
        plants,
        cfg,
        xover,
        target,
        weights,
        lf_current,
        &solved.solution,
        fixed_hf,
    )?;
    let total = total_response(plants, &lf, fixed_hf, xover, cfg)?;
    Ok(FixedHfLfOptimization {
        lf,
        total,
        objective,
        alpha,
        max_gain_db: solved.max_gain_db,
        iterations: solved.per_input.iter().map(|c| c.iterations).sum(),
    })
}

/// 固定 HF 解下的 LF 重优化结果。
#[derive(Clone, Debug)]
pub struct FixedHfLfOptimization {
    pub lf: LfSolution,
    pub total: TotalResponse,
    pub objective: Objective,
    pub alpha: f64,
    pub max_gain_db: f64,
    pub iterations: usize,
}

/// 运行四阶段联合校准。
pub fn run_joint_calibration(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    weights: &Weights,
    opts: &JointOptions,
) -> Result<JointResult> {
    cfg.validate()?;
    plants.validate(cfg)?;
    weights.validate(cfg)?;
    if target.gain_db.len() != cfg.bins() {
        bail!(
            "目标曲线长度 {} != bins {}",
            target.gain_db.len(),
            cfg.bins()
        );
    }
    let bins = cfg.bins();
    let n_p = plants.n_positions();
    let n_s = plants.n_speakers;
    let n_i = plants.n_inputs;
    let n_hf = plants.n_hf_speakers;
    let t_full = target.complex(cfg);
    // 逐输入系统目标（卫星 T；Sub T_sub=T·C_LP）与逐输入 LF 分支目标（卫星 T_LF；Sub T_sub）。
    let t_sys = input_targets(plants, cfg, xover, target);
    let t_lf_sys = lf_branch_targets(plants, cfg, xover, target);

    // ---------- 阶段 0：基线（未校准） ----------
    let lf_id = LfSolution::identity(cfg, n_s, n_i);
    let hf_id = HfSolution::identity(cfg, n_hf);
    let t_begin = Instant::now();
    let tr0 = total_response(plants, &lf_id, &hf_id, xover, cfg)?;
    let baseline = build_stage(
        "0 基线（未校准）",
        plants,
        cfg,
        target,
        weights,
        &tr0,
        0.0,
        0.0,
        t_begin.elapsed().as_secs_f64() * 1000.0,
        "W_LF=I, W_HF=I；卫星总响应 = H·(C_LP+C_HP)（LR4 全通），Sub 总响应 = C_LP·H（仅 LF，无 HF 贡献）。",
    );

    // ---------- 阶段 1：LF MIMO 初始解（7×7 全 MIMO，含 Sub 与交叉项） ----------
    // 卫星输入：T_LF = T·C_LP/(C_LP+C_HP)；Sub 输入：T_sub = T·C_LP（HF 目标 0）；HF 保持 identity。
    let targets_lf: Vec<Vec<Vec<Cx>>> = t_lf_sys
        .iter()
        .map(|col| (0..n_p).map(|_| col.clone()).collect())
        .collect();
    let lf_stage1_opts = lf_opts(
        weights,
        cfg,
        plants,
        opts,
        &weights.lf_freq,
        weights.lf_spatial_weight,
        &weights.lf_spatial_freq,
    );
    let t1 = Instant::now();
    let lf1_res = solve_lf_mimo(plants, cfg, xover, &targets_lf, &lf_stage1_opts)?;
    let lf1 = lf1_res.solution.clone();
    let tr1 = total_response(plants, &lf1, &hf_id, xover, cfg)?;
    let stage1 = build_stage(
        "1 LF MIMO 初始解（HF 未校准）",
        plants,
        cfg,
        target,
        weights,
        &tr1,
        lf1_res.max_gain_db,
        0.0,
        t1.elapsed().as_secs_f64() * 1000.0,
        &format!(
            "7×7 LF MIMO：卫星目标 T_LF=T·C_LP/(C_LP+C_HP)，Sub 目标 T_sub=T·C_LP（仅 LF，无 HF 目标）；LF 权重 25–150 Hz、150→260 余弦降 0；μ={:.2}；{} 列 CGLS 迭代合计 {}。",
            weights.lf_spatial_weight,
            lf1_res.per_input.len(),
            lf1_res.per_input.iter().map(|c| c.iterations).sum::<usize>()
        ),
    );

    // ---------- 阶段 2：在 LF MIMO 结果上求解 HF 常规校准 ----------
    // HF 目标 = 总目标 − LF 支路当前贡献（残差目标；LF 在交越区的残余由 HF 补足）。
    // 稳健 HF 目标（功率平均幅度 + 参考位相位）：由 LF 支路贡献从总目标扣除后构造
    let targets_hf =
        robust_hf_targets(plants, cfg, xover, &t_full, &tr1.lf, weights.hf_max_gain_db);
    let hf_stage2_opts = hf_opts(
        weights,
        cfg,
        plants,
        opts,
        &weights.hf_freq,
        weights.hf_spatial_weight,
        &weights.hf_spatial_freq,
    );
    let t2 = Instant::now();
    let hf2_res = solve_hf_cal(plants, cfg, xover, &targets_hf, &hf_stage2_opts)?;
    let hf2 = hf2_res.solution.clone();
    let tr2 = total_response(plants, &lf1, &hf2, xover, cfg)?;
    let stage2 = build_stage(
        "2 HF 常规校准（基于 LF MIMO 结果）",
        plants,
        cfg,
        target,
        weights,
        &tr2,
        lf1_res.max_gain_db,
        hf2_res.max_gain_db,
        t2.elapsed().as_secs_f64() * 1000.0,
        &format!(
            "HF 仅校准前 {} 只卫星（Sub 不参与 HF 求解/目标）；HF 目标 = T − LF 支路贡献（残差目标）；模式 {:?}/{:?}；权重 <80 Hz 为 0、80→300 升到 1（软过渡，不硬切 200 Hz）；{} 路求解。",
            n_hf,
            opts.hf_mode,
            opts.hf_phase,
            hf2_res.per_lane.len()
        ),
    );

    // ---------- 阶段 3：全系统评估（统一目标 J 与分频带指标） ----------
    let stage3 = build_stage(
        "3 全系统评估（阶段 2 解）",
        plants,
        cfg,
        target,
        weights,
        &tr2,
        lf1_res.max_gain_db,
        hf2_res.max_gain_db,
        0.0,
        "与阶段 2 同解；按统一目标 J = J_target + μ·J_spatial 与四频带指标评估完整系统（卫星 T，Sub T_sub=T·C_LP；Sub 不进 HF 目标/求解；含交越区 150–250 Hz）。",
    );

    // ---------- 阶段 4：联合调整（块坐标下降 + 线搜索混合） ----------
    let mut lf = lf1.clone();
    let mut hf = hf2.clone();
    let mut tr = tr2.clone();
    let mut lf_gain_max = lf1_res.max_gain_db;
    let mut hf_gain_max = hf2_res.max_gain_db;
    let mut stages = vec![baseline, stage1, stage2, stage3];

    for round in 1..=opts.joint_rounds {
        let ts = Instant::now();
        // (a) LF 更新：目标 = 逐输入系统目标 − 当前 HF 支路贡献；权重 = 联合权重（交越区 ×2）。
        // 卫星：T − HF 贡献；Sub：T_sub − 0 = T·C_LP（Sub 无 HF 支路）。
        let targets_lf_j = residual_targets(&t_sys, &tr.hf, n_i, n_p, bins);
        let lf_joint_freq = lf_joint_weights(cfg);
        let lf_j_opts = lf_opts(
            weights,
            cfg,
            plants,
            opts,
            &lf_joint_freq,
            weights.joint_spatial_weight,
            &weights.joint_spatial_freq,
        );
        let lf_j_res = solve_lf_mimo(plants, cfg, xover, &targets_lf_j, &lf_j_opts)?;
        lf_gain_max = lf_gain_max.max(lf_j_res.max_gain_db);
        let (lf_new, alpha_lf, obj_lf) = line_search_lf(
            plants,
            cfg,
            xover,
            target,
            weights,
            &lf,
            &lf_j_res.solution,
            &hf,
        )?;
        lf = lf_new;
        tr = total_response(plants, &lf, &hf, xover, cfg)?;

        // (b) HF 更新：目标 = T_total − 当前 LF 支路贡献；权重 = 联合权重。
        let targets_hf_j =
            robust_hf_targets(plants, cfg, xover, &t_full, &tr.lf, weights.hf_max_gain_db);
        let hf_j_opts = hf_opts(
            weights,
            cfg,
            plants,
            opts,
            &weights.joint_freq,
            weights.hf_spatial_weight,
            &weights.hf_spatial_freq,
        );
        let hf_j_res = solve_hf_cal(plants, cfg, xover, &targets_hf_j, &hf_j_opts)?;
        hf_gain_max = hf_gain_max.max(hf_j_res.max_gain_db);
        let (hf_new, alpha_hf, obj_hf) = line_search_hf(
            plants,
            cfg,
            xover,
            target,
            weights,
            &hf,
            &hf_j_res.solution,
            &lf,
        )?;
        hf = hf_new;
        tr = total_response(plants, &lf, &hf, xover, cfg)?;

        stages.push(build_stage(
            &format!("4 联合优化 第 {round} 轮"),
            plants,
            cfg,
            target,
            weights,
            &tr,
            lf_gain_max,
            hf_gain_max,
            ts.elapsed().as_secs_f64() * 1000.0,
            &format!(
                "LF 更新：目标=逐输入系统目标−HF 贡献（卫星 T−HF；Sub T_sub）；联合权重（交越 150–250 Hz ×2，空间项 μ={:.2}）；线搜索 α_LF={alpha_lf:.2}（J_LF={:.5}）。HF 更新（仅 {} 只卫星）：目标=T−LF 贡献；线搜索 α_HF={alpha_hf:.2}（J_HF={:.5}）。",
                weights.joint_spatial_weight,
                obj_lf.j_total,
                n_hf,
                obj_hf.j_total
            ),
        ));
    }

    Ok(JointResult {
        lf,
        hf,
        total: tr,
        target: target.clone(),
        weights: weights.clone(),
        stage1_lf: lf1,
        stage2_hf: hf2,
        stages,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{split_targets, PositionPlant, TargetCurve};

    fn tiny(plants: &PlantSet, cfg: &DualRateConfig) -> (Crossover, TargetCurve, Weights) {
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let target = TargetCurve::flat(&cfg.freqs(), 0.0, cfg.target_delay);
        let weights = Weights::default_for(cfg);
        let _ = plants;
        (xover, target, weights)
    }

    fn flat_plants(cfg: &DualRateConfig, n: usize) -> PlantSet {
        let freqs = cfg.freqs();
        let bins = freqs.len();
        let mut positions = Vec::new();
        for p in 0..n {
            let mut h = vec![vec![Cx::new(0.0, 0.0); bins]; n];
            for s in 0..n {
                let delay = 100.0 + 30.0 * s as f64 + 15.0 * p as f64;
                for k in 0..bins {
                    h[s][k] = Cx::from_polar(
                        0.5,
                        -2.0 * std::f64::consts::PI * freqs[k] * delay / cfg.fs,
                    );
                }
            }
            positions.push(PositionPlant {
                name: format!("P{p}"),
                weight: 1.0,
                h,
            });
        }
        PlantSet {
            positions,
            n_speakers: n,
            n_inputs: n,
            n_hf_speakers: n,
            freqs,
            fs: cfg.fs,
        }
    }

    #[test]
    fn objective_components_are_nonnegative_and_zero_at_target() {
        let cfg = DualRateConfig::default();
        let plants = flat_plants(&cfg, 2);
        let (xover, target, weights) = tiny(&plants, &cfg);
        let lf = LfSolution::identity(&cfg, 2, 2);
        let hf = HfSolution::identity(&cfg, 2);
        let tr = total_response(&plants, &lf, &hf, &xover, &cfg).unwrap();
        let obj = objective_from_total(&plants, &cfg, &target, &weights, &tr);
        assert!(obj.j_target > 0.0 && obj.j_target.is_finite());
        assert!(obj.j_spatial.is_finite());
        assert!((obj.j_total - (obj.j_target + obj.mu * obj.j_spatial)).abs() < 1e-12);
        // 手工构造总响应 = 目标时，J_target = 0
        let t = target.complex(&cfg);
        let mut total = tr.clone();
        for p in 0..2 {
            for i in 0..2 {
                total.total[p][i] = t.clone();
            }
        }
        let obj2 = objective_from_total(&plants, &cfg, &target, &weights, &total);
        assert!(obj2.j_target < 1e-20, "j_target={}", obj2.j_target);
    }

    #[test]
    fn end_to_end_tiny_case_improves_and_respects_caps() {
        let mut cfg = DualRateConfig::default();
        cfg.nfft = 4096;
        cfg.lf_taps = 128;
        cfg.hf_taps = 512;
        cfg.target_delay = 512;
        let plants = flat_plants(&cfg, 2);
        let (xover, target, mut weights) = tiny(&plants, &cfg);
        weights.lf_max_gain_db = 20.0;
        weights.hf_max_gain_db = 18.0;
        let mut opts = JointOptions::from_config(&cfg);
        opts.joint_rounds = 1;
        opts.hf_max_iterations = 40;
        opts.lf_max_iterations = 60;
        let res = run_joint_calibration(&plants, &cfg, &xover, &target, &weights, &opts).unwrap();
        assert!(res.stages.len() >= 5);
        let base = &res.stages[0].metrics;
        let fin = res.final_metrics();
        // LF 逐位置复误差、交越逐位置复误差显著下降
        assert!(
            fin[0].rms_complex_err_db < base[0].rms_complex_err_db - 3.0,
            "LF: base {:.2} → final {:.2}",
            base[0].rms_complex_err_db,
            fin[0].rms_complex_err_db
        );
        assert!(
            fin[1].rms_complex_err_db < base[1].rms_complex_err_db - 3.0,
            "Xover: base {:.2} → final {:.2}",
            base[1].rms_complex_err_db,
            fin[1].rms_complex_err_db
        );
        // HF 目标曲线（平均幅度偏差）与参考位复误差显著改善
        assert!(
            fin[2].avg_mag_dev_mean_db < base[2].avg_mag_dev_mean_db - 2.0,
            "HF avg mag dev: base {:.2} → final {:.2}",
            base[2].avg_mag_dev_mean_db,
            fin[2].avg_mag_dev_mean_db
        );
        assert!(
            fin[2].ref_rms_complex_err_db < base[2].ref_rms_complex_err_db - 3.0,
            "HF ref complex: base {:.2} → final {:.2}",
            base[2].ref_rms_complex_err_db,
            fin[2].ref_rms_complex_err_db
        );
        // 统一目标 J 显著下降
        assert!(
            res.final_stage().objective.j_total < res.stages[0].objective.j_total * 0.25,
            "J: base {:.4} → final {:.4}",
            res.stages[0].objective.j_total,
            res.final_stage().objective.j_total
        );
        assert!(res.stage1_lf.filters.len() == 2);
        // 增益上限
        for st in &res.stages {
            assert!(
                st.lf_max_gain_db <= weights.lf_max_gain_db + 0.25,
                "LF cap {}",
                st.lf_max_gain_db
            );
            assert!(
                st.hf_max_gain_db <= weights.hf_max_gain_db + 0.25,
                "HF cap {}",
                st.hf_max_gain_db
            );
        }
    }

    #[test]
    fn objective_treats_uncontrollable_hf_inter_position_phase_as_zero_j() {
        // 物理约定：仅非参考位置存在 HF 相位差（幅度不变）时，j_mag=0、j_phase=0、j_spatial=0（HF 空间权重为 0）。
        let cfg = DualRateConfig::default();
        let mut plants = flat_plants(&cfg, 2);
        // 让位置 0 权重更高（参考位）
        plants.positions[0].weight = 1.0;
        plants.positions[1].weight = 0.5;
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let target = TargetCurve::flat(&cfg.freqs(), 0.0, cfg.target_delay);
        let weights = Weights::default_for(&cfg);
        let lf = LfSolution::identity(&cfg, 2, 2);
        let hf = HfSolution::identity(&cfg, 2);
        let tr = total_response(&plants, &lf, &hf, &xover, &cfg).unwrap();
        let t = target.complex(&cfg);
        let mut total = tr.clone();
        for i in 0..2 {
            for k in 0..cfg.bins() {
                total.total[0][i][k] = t[k];
                // 非参考位：HF 段旋转相位（LF/交越段保持同相）
                let phase = if cfg.freqs()[k] > 300.0 { 1.0 } else { 0.0 };
                total.total[1][i][k] = t[k] * Cx::from_polar(1.0, phase);
            }
        }
        let obj = objective_from_total(&plants, &cfg, &target, &weights, &total);
        assert!(obj.j_mag < 1e-20, "j_mag={}", obj.j_mag);
        assert!(obj.j_phase < 1e-20, "j_phase={}", obj.j_phase);
        assert!(obj.j_spatial < 1e-20, "j_spatial={}", obj.j_spatial);
        assert!(obj.j_total < 1e-20);
        // 对照：参考位相位错误 → j_phase 显著 > 0
        let mut total2 = total.clone();
        for i in 0..2 {
            for k in 0..cfg.bins() {
                total2.total[0][i][k] = t[k] * Cx::from_polar(1.0, 1.0);
            }
        }
        let obj2 = objective_from_total(&plants, &cfg, &target, &weights, &total2);
        assert!(obj2.j_phase > 0.1, "j_phase={}", obj2.j_phase);
        assert!(obj2.j_mag < 1e-20);
    }
    #[test]
    fn branch_metrics_reports_errors() {
        let cfg = DualRateConfig::default();
        let plants = flat_plants(&cfg, 1);
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let target = TargetCurve::flat(&cfg.freqs(), 0.0, cfg.target_delay);
        let (t_lf, _) = split_targets(&target, &cfg, &xover);
        let lf = LfSolution::identity(&cfg, 1, 1);
        let hf = HfSolution::identity(&cfg, 1);
        let tr = total_response(&plants, &lf, &hf, &xover, &cfg).unwrap();
        let targets_lf: Vec<Vec<Vec<Cx>>> = (0..plants.n_inputs)
            .map(|_| vec![t_lf.clone(); plants.n_positions()])
            .collect();
        let (rms, mag, sp) = branch_metrics(&cfg, &plants, &tr.lf, &targets_lf, (25.0, 150.0));
        assert!(rms.is_finite() && mag.is_finite() && sp.is_finite());
        assert!(rms > -20.0);
    }
}
