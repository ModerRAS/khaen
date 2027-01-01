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
use crate::metrics::{
    evaluate_system, evaluate_system_with_lane_and_sub_targets, reference_position, BandMetrics,
};
use crate::model::{
    input_targets, input_targets_with_lane_and_sub_targets, lf_branch_targets,
    lf_branch_targets_with_lane_and_sub_targets, smoothstep, total_response, DualRateConfig,
    HfMode, HfSolution, LfSolution, PhaseMode, PlantSet, TargetCurve, TotalResponse, Weights,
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
    let n_i = plants.n_inputs;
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
    objective_with_resolved_targets(plants, weights, total, &targets)
}

/// 统一目标函数（给定总响应与逐输入目标复响应）。
///
/// `targets[i][k]` 是输入 `i` 在频点 `k` 的系统目标复响应：卫星输入为各自 lane 的目标
/// （逐 HF lane 分组目标或单一系统目标），Sub 输入仍为单一系统目标 `T·C_LP`。
/// 公式与 [`objective_from_total`] 完全相同，只是目标数组由调用方按逐输入目标给定。
/// 维度不合法（`targets.len() != plants.n_inputs` 或某行长度 `!= total.freqs.len()`）
/// 返回 `Err`，不 panic。
pub fn objective_from_total_with_input_targets(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    targets: &[Vec<Cx>],
    weights: &Weights,
    total: &TotalResponse,
) -> Result<Objective> {
    let _ = cfg;
    let bins = total.freqs.len();
    let n_i = plants.n_inputs;
    if targets.len() != n_i {
        bail!(
            "逐输入目标数 {} 必须等于 plants.n_inputs={n_i}",
            targets.len()
        );
    }
    for (i, row) in targets.iter().enumerate() {
        if row.len() != bins {
            bail!(
                "逐输入目标 [{i}] 频点数 {} 必须等于总响应频点数 bins={bins}",
                row.len()
            );
        }
    }
    Ok(objective_with_resolved_targets(
        plants, weights, total, targets,
    ))
}

fn objective_with_resolved_targets(
    plants: &PlantSet,
    weights: &Weights,
    total: &TotalResponse,
    targets: &[Vec<Cx>],
) -> Objective {
    let bins = total.freqs.len();
    let pw = plants.position_weights();
    let n_p = plants.n_positions();
    let n_i = plants.n_inputs;
    let refp = reference_position(plants);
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

/// 目标函数统一入口：`input_targets` 为 `None` 走旧单目标 [`objective_from_total`]（行为逐字段
/// 不变）；为 `Some` 时走逐输入目标 [`objective_from_total_with_input_targets`]。
fn objective_for_targets(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    target: &TargetCurve,
    input_targets: Option<&[Vec<Cx>]>,
    weights: &Weights,
    total: &TotalResponse,
) -> Result<Objective> {
    match input_targets {
        Some(targets) => {
            objective_from_total_with_input_targets(plants, cfg, targets, weights, total)
        }
        None => Ok(objective_from_total(plants, cfg, target, weights, total)),
    }
}

fn build_stage(
    name: &str,
    plants: &PlantSet,
    cfg: &DualRateConfig,
    target: &TargetCurve,
    input_targets: Option<&[Vec<Cx>]>,
    hf_lane_targets: &[TargetCurve],
    sub_lane_targets: &[TargetCurve],
    weights: &Weights,
    total: &TotalResponse,
    lf_max_gain_db: f64,
    hf_max_gain_db: f64,
    elapsed_ms: f64,
    notes: &str,
) -> Result<StageReport> {
    let metrics = match input_targets {
        Some(_) => evaluate_system_with_lane_and_sub_targets(
            cfg,
            plants,
            total,
            target,
            hf_lane_targets,
            sub_lane_targets,
        )?,
        None => evaluate_system(cfg, plants, total, target),
    };
    Ok(StageReport {
        name: name.to_string(),
        metrics,
        objective: objective_for_targets(plants, cfg, target, input_targets, weights, total)?,
        lf_max_gain_db,
        hf_max_gain_db,
        elapsed_ms,
        notes: notes.to_string(),
    })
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
        robust_hf_target_for_lane(
            plants,
            &c_hp,
            t_full,
            lf_branch,
            s,
            cap,
            &wp,
            refp,
            &mut out[s],
        );
    }
    out
}

/// 单条 HF lane `s` 的稳健残差目标：`W_ideal_p = (T_full[k] − LFcontrib[p][s][k]) / a_p[k]`，
/// 幅度取功率平均（上限 `cap`）、相位取参考位，再乘回 `a_p[k]` 得到逐位置参考目标。
#[allow(clippy::too_many_arguments)]
fn robust_hf_target_for_lane(
    plants: &PlantSet,
    c_hp: &[Cx],
    t_full: &[Cx],
    lf_branch: &[Vec<Vec<Cx>>],
    s: usize,
    cap: f64,
    wp: &[f64],
    refp: usize,
    out_lane: &mut [Vec<Cx>],
) {
    let n_p = plants.n_positions();
    let bins = t_full.len();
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
            out_lane[p][k] = a * w_t;
        }
    }
}

/// 稳健 HF 残差目标（逐 HF lane 目标版本）。
///
/// - `hf_lane_targets` 为空：与 [`robust_hf_targets`]（单一 `target.complex(cfg)`）逐字段一致；
/// - 非空：长度必须等于 `plants.n_hf_speakers`（否则 `Err`），第 `s` 条 lane 的残差目标为
///   `T_s − LFcontrib[p][s]`（`T_s = hf_lane_targets[s].complex(cfg)`），与
///   `hf_mixed_phase::robust_hf_target_points_with_lane_targets` 的逐 lane 残差口径一致。
fn robust_hf_targets_with_lane_targets(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    hf_lane_targets: &[TargetCurve],
    lf_branch: &[Vec<Vec<Cx>>],
    hf_max_gain_db: f64,
) -> Result<Vec<Vec<Vec<Cx>>>> {
    if hf_lane_targets.is_empty() {
        let t_full = target.complex(cfg);
        return Ok(robust_hf_targets(
            plants,
            cfg,
            xover,
            &t_full,
            lf_branch,
            hf_max_gain_db,
        ));
    }
    let n_hf = plants.n_hf_speakers;
    let bins = cfg.bins();
    if hf_lane_targets.len() != n_hf {
        bail!(
            "逐 HF lane 目标曲线数量 {} 必须等于 HF 卫星数 n_hf_speakers={n_hf}",
            hf_lane_targets.len()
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
    let (_, c_hp) = xover.responses(&cfg.freqs());
    let wp = plants.position_weights();
    let refp = reference_position(plants);
    let cap = 10f64.powf(hf_max_gain_db / 20.0);
    let n_p = plants.n_positions();
    let mut out = vec![vec![vec![Cx::new(0.0, 0.0); bins]; n_p]; n_hf];
    for s in 0..n_hf {
        let t_full = hf_lane_targets[s].complex(cfg);
        robust_hf_target_for_lane(
            plants,
            &c_hp,
            &t_full,
            lf_branch,
            s,
            cap,
            &wp,
            refp,
            &mut out[s],
        );
    }
    Ok(out)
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
    input_targets: Option<&[Vec<Cx>]>,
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
        let obj = objective_for_targets(plants, cfg, target, input_targets, weights, &tr)?;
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
    input_targets: Option<&[Vec<Cx>]>,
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
        let obj = objective_for_targets(plants, cfg, target, input_targets, weights, &tr)?;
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
/// 卫星输入使用单一系统目标 `target`；需要逐 HF lane 目标时用
/// [`optimize_lf_with_fixed_hf_with_lane_targets`]。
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
    optimize_lf_with_fixed_hf_impl(
        plants,
        cfg,
        xover,
        target,
        &[],
        &[],
        weights,
        opts,
        lf_current,
        fixed_hf,
    )
}

/// 与 [`optimize_lf_with_fixed_hf`] 相同，但 HF 卫星输入可用逐 HF lane 目标曲线。
///
/// - `hf_lane_targets` 为空：与 [`optimize_lf_with_fixed_hf`] 逐字段一致（委托旧路径）；
/// - 非空：长度必须等于 `plants.n_hf_speakers`（否则 `Err`）。固定 HF 支路贡献先从逐输入
///   系统目标中扣除：卫星输入 `i < n_hf` 的目标为 `hf_lane_targets[i].complex(cfg)`，Sub
///   输入仍为单一系统目标 `target.complex(cfg)·C_LP`。随后以联合权重解 LF MIMO，新解与原 LF
///   在当前固定 HF 下做线搜索；返回的 `objective` 也按同一套逐输入目标评估。
pub fn optimize_lf_with_fixed_hf_with_lane_targets(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    hf_lane_targets: &[TargetCurve],
    weights: &Weights,
    opts: &JointOptions,
    lf_current: &LfSolution,
    fixed_hf: &HfSolution,
) -> Result<FixedHfLfOptimization> {
    optimize_lf_with_fixed_hf_impl(
        plants,
        cfg,
        xover,
        target,
        hf_lane_targets,
        &[],
        weights,
        opts,
        lf_current,
        fixed_hf,
    )
}

/// 与 [`optimize_lf_with_fixed_hf_with_lane_targets`] 相同，但低音炮（sub）输入也可用
/// 逐 sub lane 目标曲线。
///
/// - `sub_lane_targets` 为空：与 [`optimize_lf_with_fixed_hf_with_lane_targets`] 逐字段一致；
/// - 非空：长度必须等于 `plants.n_inputs - plants.n_hf_speakers`（否则 `Err`）。第
///   `j = i - n_hf` 个 sub 输入的系统目标为 `sub_lane_targets[j].complex(cfg)·C_LP`
///   （即 `S_j·C_LP`），HF 卫星仍为 `hf_lane_targets[i]`（或单一 `target`）；固定 HF 支路贡献
///   从逐输入系统目标中扣除后，以联合权重解 LF MIMO，线搜索与返回的 `objective` 也按同一套
///   逐输入目标评估。
pub fn optimize_lf_with_fixed_hf_with_lane_and_sub_targets(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    hf_lane_targets: &[TargetCurve],
    sub_lane_targets: &[TargetCurve],
    weights: &Weights,
    opts: &JointOptions,
    lf_current: &LfSolution,
    fixed_hf: &HfSolution,
) -> Result<FixedHfLfOptimization> {
    optimize_lf_with_fixed_hf_impl(
        plants,
        cfg,
        xover,
        target,
        hf_lane_targets,
        sub_lane_targets,
        weights,
        opts,
        lf_current,
        fixed_hf,
    )
}

#[allow(clippy::too_many_arguments)]
fn optimize_lf_with_fixed_hf_impl(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    hf_lane_targets: &[TargetCurve],
    sub_lane_targets: &[TargetCurve],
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
    let use_per_input_targets = !hf_lane_targets.is_empty() || !sub_lane_targets.is_empty();
    let t_sys = if use_per_input_targets {
        input_targets_with_lane_and_sub_targets(
            plants,
            cfg,
            xover,
            target,
            hf_lane_targets,
            sub_lane_targets,
        )?
    } else {
        input_targets(plants, cfg, xover, target)
    };
    let input_targets_opt: Option<&[Vec<Cx>]> = if use_per_input_targets {
        Some(t_sys.as_slice())
    } else {
        None
    };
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
        input_targets_opt,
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
///
/// 使用单一系统目标 `target`；需要逐 HF lane 分组目标时用
/// [`run_joint_calibration_with_lane_targets`]。
pub fn run_joint_calibration(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    weights: &Weights,
    opts: &JointOptions,
) -> Result<JointResult> {
    run_joint_calibration_impl(plants, cfg, xover, target, &[], &[], weights, opts)
}

/// 与 [`run_joint_calibration`] 相同，但 HF 卫星输入可用逐 HF lane 目标曲线。
///
/// - `hf_lane_targets` 为空：委托旧单目标路径，结果与 [`run_joint_calibration`] 逐字段一致；
/// - 非空：长度必须等于 `plants.n_hf_speakers`（否则 `Err`，不 panic）。逐 HF lane 目标贯通：
///   阶段 1/4 LF MIMO 种子与重解（卫星 `T_LF_i = T_i·C_LP/(C_LP+C_HP)`，Sub 仍为单一系统
///   目标 `T_sub = target.complex·C_LP`）、阶段 2/4 稳健 HF 残差目标（按 lane
///   `T_i − C_LP·H·W_LF`）、统一目标函数 J（卫星逐 lane 目标、Sub 单一系统目标）、四条频带
///   阶段指标/最终指标（`evaluate_system_with_lane_targets`）以及线搜索；
///   `JointResult.target` 仍保留传入的单一系统 `TargetCurve`。
pub fn run_joint_calibration_with_lane_targets(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    hf_lane_targets: &[TargetCurve],
    weights: &Weights,
    opts: &JointOptions,
) -> Result<JointResult> {
    run_joint_calibration_impl(
        plants,
        cfg,
        xover,
        target,
        hf_lane_targets,
        &[],
        weights,
        opts,
    )
}

/// 与 [`run_joint_calibration_with_lane_targets`] 相同，但低音炮（sub）输入也可用逐 sub
/// lane 目标曲线。
///
/// - `sub_lane_targets` 为空：与 [`run_joint_calibration_with_lane_targets`] 逐字段一致；
/// - 非空：长度必须等于 `plants.n_inputs - plants.n_hf_speakers`（否则 `Err`，不 panic）。
///   第 `j = i - n_hf` 个 sub 输入的系统目标与 LF 分支目标均为
///   `sub_lane_targets[j].complex(cfg)·C_LP`（`S_j·C_LP`）；HF 卫星输入仍为逐 HF lane 目标
///   `T_i`（未提供时为单一 `target`）。逐 sub 目标贯通阶段 1/4 LF MIMO 种子与重解、统一目标
///   函数 J、四频带阶段指标/最终指标、线搜索与返回的 `objective`。
pub fn run_joint_calibration_with_lane_and_sub_targets(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    hf_lane_targets: &[TargetCurve],
    sub_lane_targets: &[TargetCurve],
    weights: &Weights,
    opts: &JointOptions,
) -> Result<JointResult> {
    run_joint_calibration_impl(
        plants,
        cfg,
        xover,
        target,
        hf_lane_targets,
        sub_lane_targets,
        weights,
        opts,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_joint_calibration_impl(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    hf_lane_targets: &[TargetCurve],
    sub_lane_targets: &[TargetCurve],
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
    let use_lane_targets = !hf_lane_targets.is_empty();
    let use_sub_lane_targets = !sub_lane_targets.is_empty();
    let use_per_input_targets = use_lane_targets || use_sub_lane_targets;
    let bins = cfg.bins();
    let n_p = plants.n_positions();
    let n_s = plants.n_speakers;
    let n_i = plants.n_inputs;
    let n_hf = plants.n_hf_speakers;
    let t_full = target.complex(cfg);
    // 逐输入系统目标（卫星 T_i（逐 lane 或单一系统目标）；Sub S_j·C_LP（逐 sub 分组目标或
    // 单一系统目标 T·C_LP））与逐输入 LF 分支目标（卫星 T_LF_i；Sub S_j·C_LP / T·C_LP）。
    let t_sys = if use_per_input_targets {
        input_targets_with_lane_and_sub_targets(
            plants,
            cfg,
            xover,
            target,
            hf_lane_targets,
            sub_lane_targets,
        )?
    } else {
        input_targets(plants, cfg, xover, target)
    };
    let t_lf_sys = if use_per_input_targets {
        lf_branch_targets_with_lane_and_sub_targets(
            plants,
            cfg,
            xover,
            target,
            hf_lane_targets,
            sub_lane_targets,
        )?
    } else {
        lf_branch_targets(plants, cfg, xover, target)
    };
    let input_targets_opt: Option<&[Vec<Cx>]> = if use_per_input_targets {
        Some(t_sys.as_slice())
    } else {
        None
    };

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
        input_targets_opt,
        hf_lane_targets,
        sub_lane_targets,
        weights,
        &tr0,
        0.0,
        0.0,
        t_begin.elapsed().as_secs_f64() * 1000.0,
        "W_LF=I, W_HF=I；卫星总响应 = H·(C_LP+C_HP)（LR4 全通），Sub 总响应 = C_LP·H（仅 LF，无 HF 贡献）。",
    )?;

    // ---------- 阶段 1：LF MIMO 初始解（7×7 全 MIMO，含 Sub 与交叉项） ----------
    // 卫星输入：T_LF = T·C_LP/(C_LP+C_HP)（或逐 HF lane T_LF_i）；Sub 输入：
    // T_sub = T·C_LP（或逐 sub 分组目标 S_j·C_LP；HF 目标 0）；HF 保持 identity。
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
    let sat_tgt_desc = if use_lane_targets {
        "卫星目标 T_LF_i=T_i·C_LP/(C_LP+C_HP)（T_i 为逐 HF lane 分组目标）"
    } else {
        "卫星目标 T_LF=T·C_LP/(C_LP+C_HP)"
    };
    let sub_tgt_desc = if use_sub_lane_targets {
        "Sub 目标 T_sub_j=S_j·C_LP（逐 sub 分组目标；仅 LF，无 HF 目标）"
    } else if use_lane_targets {
        "Sub 目标 T_sub=T·C_LP（单一系统目标；仅 LF，无 HF 目标）"
    } else {
        "Sub 目标 T_sub=T·C_LP（仅 LF，无 HF 目标）"
    };
    let stage1_notes = format!(
        "7×7 LF MIMO：{sat_tgt_desc}，{sub_tgt_desc}；LF 权重 25–150 Hz、150→260 余弦降 0；μ={:.2}；{} 列 CGLS 迭代合计 {}。",
        weights.lf_spatial_weight,
        lf1_res.per_input.len(),
        lf1_res.per_input.iter().map(|c| c.iterations).sum::<usize>()
    );
    let stage1 = build_stage(
        "1 LF MIMO 初始解（HF 未校准）",
        plants,
        cfg,
        target,
        input_targets_opt,
        hf_lane_targets,
        sub_lane_targets,
        weights,
        &tr1,
        lf1_res.max_gain_db,
        0.0,
        t1.elapsed().as_secs_f64() * 1000.0,
        &stage1_notes,
    )?;

    // ---------- 阶段 2：在 LF MIMO 结果上求解 HF 常规校准 ----------
    // HF 目标 = 总目标 − LF 支路当前贡献（残差目标；LF 在交越区的残余由 HF 补足）。
    // 稳健 HF 目标（功率平均幅度 + 参考位相位）：由 LF 支路贡献从总目标扣除后构造
    let targets_hf = if use_lane_targets {
        robust_hf_targets_with_lane_targets(
            plants,
            cfg,
            xover,
            target,
            hf_lane_targets,
            &tr1.lf,
            weights.hf_max_gain_db,
        )?
    } else {
        robust_hf_targets(plants, cfg, xover, &t_full, &tr1.lf, weights.hf_max_gain_db)
    };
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
    let stage2_notes = if use_lane_targets {
        format!(
            "HF 仅校准前 {} 只卫星（Sub 不参与 HF 求解/目标）；HF 目标 = T_i − LF 支路贡献（T_i 为逐 HF lane 分组目标，残差目标按 lane 推导）；模式 {:?}/{:?}；权重 <80 Hz 为 0、80→300 升到 1（软过渡，不硬切 200 Hz）；{} 路求解。",
            n_hf,
            opts.hf_mode,
            opts.hf_phase,
            hf2_res.per_lane.len()
        )
    } else {
        format!(
            "HF 仅校准前 {} 只卫星（Sub 不参与 HF 求解/目标）；HF 目标 = T − LF 支路贡献（残差目标）；模式 {:?}/{:?}；权重 <80 Hz 为 0、80→300 升到 1（软过渡，不硬切 200 Hz）；{} 路求解。",
            n_hf,
            opts.hf_mode,
            opts.hf_phase,
            hf2_res.per_lane.len()
        )
    };
    let stage2 = build_stage(
        "2 HF 常规校准（基于 LF MIMO 结果）",
        plants,
        cfg,
        target,
        input_targets_opt,
        hf_lane_targets,
        sub_lane_targets,
        weights,
        &tr2,
        lf1_res.max_gain_db,
        hf2_res.max_gain_db,
        t2.elapsed().as_secs_f64() * 1000.0,
        &stage2_notes,
    )?;

    // ---------- 阶段 3：全系统评估（统一目标 J 与分频带指标） ----------
    let stage3_notes = match (use_lane_targets, use_sub_lane_targets) {
        (true, true) => "与阶段 2 同解；按统一目标 J = J_target + μ·J_spatial 与四频带指标评估完整系统（HF 卫星 T_i 为逐 HF lane 分组目标、LF 分支目标按 T_i 拆分，Sub T_sub_j=S_j·C_LP 逐 sub 分组目标；Sub 不进 HF 目标/求解；含交越区 150–250 Hz）。".to_string(),
        (true, false) => "与阶段 2 同解；按统一目标 J = J_target + μ·J_spatial 与四频带指标评估完整系统（HF 卫星 T_i 为逐 HF lane 分组目标、LF 分支目标按 T_i 拆分，Sub T_sub=T·C_LP 单一系统目标；Sub 不进 HF 目标/求解；含交越区 150–250 Hz）。".to_string(),
        (false, true) => "与阶段 2 同解；按统一目标 J = J_target + μ·J_spatial 与四频带指标评估完整系统（卫星 T，Sub T_sub_j=S_j·C_LP 逐 sub 分组目标；Sub 不进 HF 目标/求解；含交越区 150–250 Hz）。".to_string(),
        (false, false) => "与阶段 2 同解；按统一目标 J = J_target + μ·J_spatial 与四频带指标评估完整系统（卫星 T，Sub T_sub=T·C_LP；Sub 不进 HF 目标/求解；含交越区 150–250 Hz）。".to_string(),
    };
    let stage3 = build_stage(
        "3 全系统评估（阶段 2 解）",
        plants,
        cfg,
        target,
        input_targets_opt,
        hf_lane_targets,
        sub_lane_targets,
        weights,
        &tr2,
        lf1_res.max_gain_db,
        hf2_res.max_gain_db,
        0.0,
        &stage3_notes,
    )?;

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
            input_targets_opt,
            weights,
            &lf,
            &lf_j_res.solution,
            &hf,
        )?;
        lf = lf_new;
        tr = total_response(plants, &lf, &hf, xover, cfg)?;

        // (b) HF 更新：目标 = T_total − 当前 LF 支路贡献；权重 = 联合权重。
        let targets_hf_j = if use_lane_targets {
            robust_hf_targets_with_lane_targets(
                plants,
                cfg,
                xover,
                target,
                hf_lane_targets,
                &tr.lf,
                weights.hf_max_gain_db,
            )?
        } else {
            robust_hf_targets(plants, cfg, xover, &t_full, &tr.lf, weights.hf_max_gain_db)
        };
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
            input_targets_opt,
            weights,
            &hf,
            &hf_j_res.solution,
            &lf,
        )?;
        hf = hf_new;
        tr = total_response(plants, &lf, &hf, xover, cfg)?;

        let sat_update = if use_lane_targets {
            "卫星 T_i−HF（T_i 为逐 HF lane 分组目标）"
        } else {
            "卫星 T−HF"
        };
        let sub_update = if use_sub_lane_targets {
            "Sub T_sub_j=S_j·C_LP 逐 sub 分组目标"
        } else {
            "Sub T_sub"
        };
        let hf_update = if use_lane_targets {
            "T_i−LF 贡献（逐 lane 残差）"
        } else {
            "T−LF 贡献"
        };
        let stage4_notes = format!(
            "LF 更新：目标=逐输入系统目标−HF 贡献（{sat_update}；{sub_update}）；联合权重（交越 150–250 Hz ×2，空间项 μ={:.2}）；线搜索 α_LF={alpha_lf:.2}（J_LF={:.5}）。HF 更新（仅 {} 只卫星）：目标={hf_update}；线搜索 α_HF={alpha_hf:.2}（J_HF={:.5}）。",
            weights.joint_spatial_weight,
            obj_lf.j_total,
            n_hf,
            obj_hf.j_total
        );
        stages.push(build_stage(
            &format!("4 联合优化 第 {round} 轮"),
            plants,
            cfg,
            target,
            input_targets_opt,
            hf_lane_targets,
            sub_lane_targets,
            weights,
            &tr,
            lf_gain_max,
            hf_gain_max,
            ts.elapsed().as_secs_f64() * 1000.0,
            &stage4_notes,
        )?);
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
    use crate::metrics::evaluate_system_with_lane_targets;
    use crate::model::{
        input_targets_with_lane_targets, lf_branch_targets_with_lane_targets, split_targets,
        PositionPlant, TargetCurve,
    };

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

    /// 2 只 HF 卫星 + 1 只 Sub（只 LF）的三输入 plant，用于验证逐 HF lane 目标贯通到
    /// LF MIMO 种子/重解、联合目标/阶段指标与固定预算 HF 下的 LF 重优化。合成夹具，非实测。
    fn two_hf_plus_sub(cfg: &DualRateConfig) -> PlantSet {
        let freqs = cfg.freqs();
        let bins = freqs.len();
        let n_s = 3usize;
        let mut positions = Vec::new();
        for p in 0..2 {
            let mut h = vec![vec![Cx::new(0.0, 0.0); bins]; n_s];
            for k in 0..bins {
                let f = freqs[k];
                for s in 0..n_s {
                    let delay = 100.0 + 30.0 * s as f64 + 15.0 * p as f64;
                    let mag = if s < 2 { 0.5 } else { 0.4 };
                    h[s][k] = Cx::from_polar(mag, -2.0 * std::f64::consts::PI * f * delay / cfg.fs);
                }
            }
            positions.push(PositionPlant {
                name: format!("P{p}"),
                weight: if p == 0 { 1.0 } else { 0.7 },
                h,
            });
        }
        PlantSet {
            positions,
            n_speakers: n_s,
            n_inputs: n_s,
            n_hf_speakers: 2,
            freqs,
            fs: cfg.fs,
        }
    }

    fn small_joint_cfg() -> DualRateConfig {
        let mut cfg = DualRateConfig::default();
        cfg.nfft = 4096;
        cfg.lf_taps = 128;
        cfg.hf_taps = 512;
        cfg.target_delay = 512;
        cfg
    }

    fn small_joint_opts(cfg: &DualRateConfig) -> JointOptions {
        let mut opts = JointOptions::from_config(cfg);
        opts.joint_rounds = 1;
        opts.hf_max_iterations = 40;
        opts.lf_max_iterations = 60;
        opts
    }

    fn assert_close(a: f64, b: f64, ctx: &str) {
        let diff = (a - b).abs();
        let scale = a.abs().max(b.abs()).max(1.0);
        assert!(diff <= 1e-12 * scale, "{ctx}: {a} vs {b} (|Δ|={diff})");
    }

    fn assert_band_metrics_equal(a: &[BandMetrics], b: &[BandMetrics], ctx: &str) {
        assert_eq!(a.len(), b.len(), "{ctx}: 频带数");
        for (x, y) in a.iter().zip(b.iter()) {
            assert_eq!(x.name, y.name, "{ctx}: name");
            let fields = [
                ("f_lo_hz", x.f_lo_hz, y.f_lo_hz),
                ("f_hi_hz", x.f_hi_hz, y.f_hi_hz),
                (
                    "rms_complex_err_db",
                    x.rms_complex_err_db,
                    y.rms_complex_err_db,
                ),
                (
                    "ref_rms_complex_err_db",
                    x.ref_rms_complex_err_db,
                    y.ref_rms_complex_err_db,
                ),
                (
                    "avg_mag_dev_mean_db",
                    x.avg_mag_dev_mean_db,
                    y.avg_mag_dev_mean_db,
                ),
                (
                    "avg_mag_dev_max_db",
                    x.avg_mag_dev_max_db,
                    y.avg_mag_dev_max_db,
                ),
                (
                    "mag_mean_abs_dev_db",
                    x.mag_mean_abs_dev_db,
                    y.mag_mean_abs_dev_db,
                ),
                (
                    "mag_max_abs_dev_db",
                    x.mag_max_abs_dev_db,
                    y.mag_max_abs_dev_db,
                ),
                (
                    "phase_rms_err_deg",
                    x.phase_rms_err_deg,
                    y.phase_rms_err_deg,
                ),
                (
                    "spatial_std_mean_db",
                    x.spatial_std_mean_db,
                    y.spatial_std_mean_db,
                ),
                (
                    "spatial_std_max_db",
                    x.spatial_std_max_db,
                    y.spatial_std_max_db,
                ),
                (
                    "mean_group_delay_ms",
                    x.mean_group_delay_ms,
                    y.mean_group_delay_ms,
                ),
                (
                    "max_group_delay_ms",
                    x.max_group_delay_ms,
                    y.max_group_delay_ms,
                ),
            ];
            for (field, xv, yv) in fields {
                assert_close(xv, yv, &format!("{ctx} {} {field}", x.name));
            }
        }
    }

    fn assert_objective_equal(a: &Objective, b: &Objective, ctx: &str) {
        assert_close(a.j_target, b.j_target, &format!("{ctx} j_target"));
        assert_close(a.j_mag, b.j_mag, &format!("{ctx} j_mag"));
        assert_close(a.j_phase, b.j_phase, &format!("{ctx} j_phase"));
        assert_close(a.j_spatial, b.j_spatial, &format!("{ctx} j_spatial"));
        assert_close(a.mu, b.mu, &format!("{ctx} mu"));
        assert_close(a.j_total, b.j_total, &format!("{ctx} j_total"));
    }

    fn assert_filters_equal(a: &[Vec<Vec<f64>>], b: &[Vec<Vec<f64>>], ctx: &str) {
        assert_eq!(a.len(), b.len(), "{ctx}: S");
        for (s, (ra, rb)) in a.iter().zip(b.iter()).enumerate() {
            assert_eq!(ra.len(), rb.len(), "{ctx}: S={s} I");
            for (i, (ta, tb)) in ra.iter().zip(rb.iter()).enumerate() {
                assert_eq!(ta.len(), tb.len(), "{ctx}: S={s} I={i} taps");
                for (t, (xa, xb)) in ta.iter().zip(tb.iter()).enumerate() {
                    assert_close(*xa, *xb, &format!("{ctx}: filter[{s}][{i}][{t}]"));
                }
            }
        }
    }

    fn assert_cx_equal(a: &Cx, b: &Cx, ctx: &str) {
        assert_close(a.re, b.re, &format!("{ctx} re"));
        assert_close(a.im, b.im, &format!("{ctx} im"));
    }

    fn assert_total_responses_equal(a: &TotalResponse, b: &TotalResponse, ctx: &str) {
        assert_eq!(a.freqs, b.freqs, "{ctx}: freqs");
        assert_eq!(a.total.len(), b.total.len(), "{ctx}: P");
        for p in 0..a.total.len() {
            assert_eq!(a.total[p].len(), b.total[p].len(), "{ctx}: P={p} I");
            for i in 0..a.total[p].len() {
                assert_eq!(a.total[p][i].len(), b.total[p][i].len());
                for k in 0..a.total[p][i].len() {
                    assert_cx_equal(
                        &a.total[p][i][k],
                        &b.total[p][i][k],
                        &format!("{ctx}: total[{p}][{i}][{k}]"),
                    );
                }
            }
        }
        for (lhs, rhs, name) in [(&a.lf, &b.lf, "lf"), (&a.hf, &b.hf, "hf")] {
            assert_eq!(lhs.len(), rhs.len(), "{ctx}: {name} P");
            for p in 0..lhs.len() {
                assert_eq!(lhs[p].len(), rhs[p].len());
                for i in 0..lhs[p].len() {
                    assert_eq!(lhs[p][i].len(), rhs[p][i].len());
                    for k in 0..lhs[p][i].len() {
                        assert_cx_equal(
                            &lhs[p][i][k],
                            &rhs[p][i][k],
                            &format!("{ctx}: {name}[{p}][{i}][{k}]"),
                        );
                    }
                }
            }
        }
        assert_eq!(a.c_lp.len(), b.c_lp.len(), "{ctx}: c_lp len");
        for k in 0..a.c_lp.len() {
            assert_cx_equal(&a.c_lp[k], &b.c_lp[k], &format!("{ctx}: c_lp[{k}]"));
        }
        assert_eq!(a.c_hp.len(), b.c_hp.len(), "{ctx}: c_hp len");
        for k in 0..a.c_hp.len() {
            assert_cx_equal(&a.c_hp[k], &b.c_hp[k], &format!("{ctx}: c_hp[{k}]"));
        }
    }

    fn assert_joint_results_equal(a: &JointResult, b: &JointResult, ctx: &str) {
        assert_eq!(a.lf.taps, b.lf.taps, "{ctx}: lf.taps");
        assert_filters_equal(&a.lf.filters, &b.lf.filters, &format!("{ctx} lf"));
        assert_filters_equal(
            &a.stage1_lf.filters,
            &b.stage1_lf.filters,
            &format!("{ctx} stage1_lf"),
        );
        assert_eq!(a.hf.mode, b.hf.mode, "{ctx}: hf.mode");
        assert_eq!(a.hf.phase, b.hf.phase, "{ctx}: hf.phase");
        assert_eq!(a.hf.fir, b.hf.fir, "{ctx}: hf.fir");
        assert_eq!(a.hf.peq.len(), b.hf.peq.len(), "{ctx}: hf.peq lanes");
        for (s, (pa, pb)) in a.hf.peq.iter().zip(b.hf.peq.iter()).enumerate() {
            assert_eq!(pa.len(), pb.len(), "{ctx}: hf.peq[{s}] bands");
            for (band, (xa, xb)) in pa.iter().zip(pb.iter()).enumerate() {
                assert_close(
                    xa.fc_hz,
                    xb.fc_hz,
                    &format!("{ctx}: hf.peq[{s}][{band}].fc_hz"),
                );
                assert_close(xa.q, xb.q, &format!("{ctx}: hf.peq[{s}][{band}].q"));
                assert_close(
                    xa.gain_db,
                    xb.gain_db,
                    &format!("{ctx}: hf.peq[{s}][{band}].gain_db"),
                );
            }
        }
        assert_eq!(a.stage2_hf.fir, b.stage2_hf.fir, "{ctx}: stage2_hf.fir");
        assert_eq!(a.target.gain_db, b.target.gain_db, "{ctx}: target.gain_db");
        assert_eq!(a.target.delay_samples, b.target.delay_samples);
        assert_eq!(a.stages.len(), b.stages.len(), "{ctx}: stages");
        for (idx, (sa, sb)) in a.stages.iter().zip(b.stages.iter()).enumerate() {
            assert_eq!(sa.name, sb.name, "{ctx}: stage {idx} name");
            assert_eq!(sa.notes, sb.notes, "{ctx}: stage {idx} notes");
            assert_band_metrics_equal(
                &sa.metrics,
                &sb.metrics,
                &format!("{ctx}: stage {idx} metrics"),
            );
            assert_objective_equal(
                &sa.objective,
                &sb.objective,
                &format!("{ctx}: stage {idx} objective"),
            );
            assert_close(
                sa.lf_max_gain_db,
                sb.lf_max_gain_db,
                &format!("{ctx}: stage {idx} lf cap"),
            );
            assert_close(
                sa.hf_max_gain_db,
                sb.hf_max_gain_db,
                &format!("{ctx}: stage {idx} hf cap"),
            );
        }
        assert_total_responses_equal(&a.total, &b.total, &format!("{ctx} total"));
    }

    fn max_filter_diff(a: &[Vec<Vec<f64>>], b: &[Vec<Vec<f64>>]) -> f64 {
        let mut m = 0.0f64;
        for (ra, rb) in a.iter().zip(b.iter()) {
            for (ta, tb) in ra.iter().zip(rb.iter()) {
                for (xa, xb) in ta.iter().zip(tb.iter()) {
                    m = m.max((xa - xb).abs());
                }
            }
        }
        m
    }

    #[test]
    fn lane_targets_empty_entry_points_match_legacy_field_by_field() {
        let cfg = small_joint_cfg();
        let plants = two_hf_plus_sub(&cfg);
        let (xover, target, weights) = tiny(&plants, &cfg);
        let opts = small_joint_opts(&cfg);
        let legacy = run_joint_calibration(&plants, &cfg, &xover, &target, &weights, &opts)
            .expect("旧 run_joint_calibration");
        let empty_lane = run_joint_calibration_with_lane_targets(
            &plants,
            &cfg,
            &xover,
            &target,
            &[],
            &weights,
            &opts,
        )
        .expect("空 hf_lane_targets 的 run_joint_calibration_with_lane_targets");
        assert_joint_results_equal(
            &legacy,
            &empty_lane,
            "run_joint_calibration_with_lane_targets(&[])",
        );

        let refined_legacy = optimize_lf_with_fixed_hf(
            &plants, &cfg, &xover, &target, &weights, &opts, &legacy.lf, &legacy.hf,
        )
        .expect("旧 optimize_lf_with_fixed_hf");
        let refined_empty = optimize_lf_with_fixed_hf_with_lane_targets(
            &plants,
            &cfg,
            &xover,
            &target,
            &[],
            &weights,
            &opts,
            &legacy.lf,
            &legacy.hf,
        )
        .expect("空 hf_lane_targets 的 optimize_lf_with_fixed_hf_with_lane_targets");
        assert_filters_equal(
            &refined_legacy.lf.filters,
            &refined_empty.lf.filters,
            "refined lf",
        );
        assert_close(refined_legacy.alpha, refined_empty.alpha, "refined alpha");
        assert_close(
            refined_legacy.max_gain_db,
            refined_empty.max_gain_db,
            "refined max_gain_db",
        );
        assert_eq!(refined_legacy.iterations, refined_empty.iterations);
        assert_objective_equal(
            &refined_legacy.objective,
            &refined_empty.objective,
            "refined objective",
        );
        assert_total_responses_equal(&refined_legacy.total, &refined_empty.total, "refined total");

        // objective_from_total_with_input_targets 用旧 input_targets 时与 objective_from_total 一致
        let t_sys = input_targets(&plants, &cfg, &xover, &target);
        let tr = total_response(&plants, &legacy.lf, &legacy.hf, &xover, &cfg).unwrap();
        let obj_old = objective_from_total(&plants, &cfg, &target, &weights, &tr);
        let obj_new =
            objective_from_total_with_input_targets(&plants, &cfg, &t_sys, &weights, &tr).unwrap();
        assert_objective_equal(
            &obj_old,
            &obj_new,
            "objective_from_total_with_input_targets",
        );

        // 维度非法 → Err，不 panic
        let bad_count = vec![target.clone()];
        assert!(run_joint_calibration_with_lane_targets(
            &plants, &cfg, &xover, &target, &bad_count, &weights, &opts
        )
        .is_err());
        assert!(optimize_lf_with_fixed_hf_with_lane_targets(
            &plants, &cfg, &xover, &target, &bad_count, &weights, &opts, &legacy.lf, &legacy.hf,
        )
        .is_err());
        let mut bad_bins = target.clone();
        bad_bins.gain_db.pop();
        let bad_two = vec![target.clone(), bad_bins];
        assert!(run_joint_calibration_with_lane_targets(
            &plants, &cfg, &xover, &target, &bad_two, &weights, &opts
        )
        .is_err());
    }

    #[test]
    fn lane_target_helpers_route_satellites_per_lane_and_sub_single_target() {
        let cfg = small_joint_cfg();
        let plants = two_hf_plus_sub(&cfg);
        let (xover, target, _weights) = tiny(&plants, &cfg);
        let bins = cfg.bins();
        let freqs = cfg.freqs();
        let mut lane1 = target.clone();
        for k in 0..bins {
            if freqs[k] >= 120.0 {
                lane1.gain_db[k] = -6.0;
            }
        }
        let lanes = vec![target.clone(), lane1.clone()];
        // 空 slice：与旧口径完全相同
        assert_eq!(
            input_targets_with_lane_targets(&plants, &cfg, &xover, &target, &[]).unwrap(),
            input_targets(&plants, &cfg, &xover, &target)
        );
        assert_eq!(
            lf_branch_targets_with_lane_targets(&plants, &cfg, &xover, &target, &[]).unwrap(),
            lf_branch_targets(&plants, &cfg, &xover, &target)
        );
        // 逐输入系统目标：卫星逐 lane；Sub 仍为单一系统目标 T·C_LP
        let sys = input_targets_with_lane_targets(&plants, &cfg, &xover, &target, &lanes).unwrap();
        assert_eq!(sys.len(), 3, "2 卫星 + 1 Sub");
        let base = target.complex(&cfg);
        let lane1_c = lane1.complex(&cfg);
        let (c_lp, _) = xover.responses(&freqs);
        assert_eq!(sys[0], base, "lane 0 使用 lane0 曲线");
        assert_eq!(sys[1], lane1_c, "lane 1 使用 lane1 曲线");
        for k in 0..bins {
            let want = base[k] * c_lp[k];
            let diff = (sys[2][k] - want).norm();
            assert!(
                diff < 1e-15,
                "Sub 目标 bin {k} 必须为单一系统目标 T·C_LP，diff={diff}"
            );
        }
        // 逐输入 LF 分支目标：卫星按 T_i 拆分；Sub 仍为 T·C_LP
        let lf_sys =
            lf_branch_targets_with_lane_targets(&plants, &cfg, &xover, &target, &lanes).unwrap();
        let (t_lf_0, _) = split_targets(&target, &cfg, &xover);
        let (t_lf_1, _) = split_targets(&lane1, &cfg, &xover);
        assert_eq!(lf_sys[0], t_lf_0, "lane 0 LF 目标按 T_0 拆分");
        assert_eq!(lf_sys[1], t_lf_1, "lane 1 LF 目标按 T_1 拆分");
        assert_eq!(lf_sys[2], sys[2], "Sub LF 目标仍为单一系统目标 T·C_LP");
        assert_ne!(
            lf_sys[0], lf_sys[1],
            "lane 1 与 lane 0 的 LF 分支目标必须不同"
        );
        // 长度/维度非法 → Err，不 panic
        assert!(input_targets_with_lane_targets(
            &plants,
            &cfg,
            &xover,
            &target,
            std::slice::from_ref(&target)
        )
        .is_err());
        let mut bad_bins = target.clone();
        bad_bins.gain_db.pop();
        assert!(input_targets_with_lane_targets(
            &plants,
            &cfg,
            &xover,
            &target,
            &[target.clone(), bad_bins.clone()]
        )
        .is_err());
        assert!(lf_branch_targets_with_lane_targets(
            &plants,
            &cfg,
            &xover,
            &target,
            std::slice::from_ref(&target)
        )
        .is_err());
        assert!(lf_branch_targets_with_lane_targets(
            &plants,
            &cfg,
            &xover,
            &target,
            &[target.clone(), bad_bins]
        )
        .is_err());
    }

    #[test]
    fn lane_targets_change_lf_mimo_joint_objective_and_metrics() {
        let cfg = small_joint_cfg();
        let plants = two_hf_plus_sub(&cfg);
        let (xover, target, weights) = tiny(&plants, &cfg);
        let opts = small_joint_opts(&cfg);
        let freqs = cfg.freqs();
        let bins = cfg.bins();

        let mut lane1 = target.clone();
        let mut lane1_hf_only = target.clone();
        for k in 0..bins {
            if freqs[k] >= 120.0 {
                lane1.gain_db[k] = -6.0;
            }
            if freqs[k] >= 1_000.0 {
                lane1_hf_only.gain_db[k] = -6.0;
            }
        }
        let lanes = vec![target.clone(), lane1.clone()];
        let lanes_hf = vec![target.clone(), lane1_hf_only.clone()];

        let single =
            run_joint_calibration(&plants, &cfg, &xover, &target, &weights, &opts).unwrap();
        let multi = run_joint_calibration_with_lane_targets(
            &plants, &cfg, &xover, &target, &lanes, &weights, &opts,
        )
        .unwrap();
        let hf_only = run_joint_calibration_with_lane_targets(
            &plants, &cfg, &xover, &target, &lanes_hf, &weights, &opts,
        )
        .unwrap();

        let lf_seed_delta = max_filter_diff(&single.stage1_lf.filters, &multi.stage1_lf.filters);
        let lf_final_delta = max_filter_diff(&single.lf.filters, &multi.lf.filters);
        let stage1_obj_delta =
            (single.stages[1].objective.j_total - multi.stages[1].objective.j_total).abs();
        let stage0_hf_delta = (single.stages[0].metrics[2].rms_complex_err_db
            - multi.stages[0].metrics[2].rms_complex_err_db)
            .abs();
        let final_hf_rms_delta = (single.final_stage().metrics[2].rms_complex_err_db
            - multi.final_stage().metrics[2].rms_complex_err_db)
            .abs();
        let final_hf_avg_mag_delta = (single.final_stage().metrics[2].avg_mag_dev_mean_db
            - multi.final_stage().metrics[2].avg_mag_dev_mean_db)
            .abs();
        let final_full_avg_mag_delta = (single.final_stage().metrics[3].avg_mag_dev_mean_db
            - multi.final_stage().metrics[3].avg_mag_dev_mean_db)
            .abs();
        let final_obj_delta =
            (single.final_stage().objective.j_total - multi.final_stage().objective.j_total).abs();
        let hf_only_final_hf_delta = (single.final_stage().metrics[2].rms_complex_err_db
            - hf_only.final_stage().metrics[2].rms_complex_err_db)
            .abs();
        let hf_only_obj_delta = (single.final_stage().objective.j_total
            - hf_only.final_stage().objective.j_total)
            .abs();
        let hf_only_lf_delta = max_filter_diff(&single.lf.filters, &hf_only.lf.filters);
        println!(
            "lane targets (>=120 Hz -6 dB): stage1 LF max|Δ|={lf_seed_delta:.6e}, final LF max|Δ|={lf_final_delta:.6e}, stage1 J {:.6} -> {:.6} (|Δ|={stage1_obj_delta:.6}); baseline HF rms {:.4} -> {:.4} dB; final HF rms {:.4} -> {:.4} dB; final HF avg_mag_dev {:.4} -> {:.4} dB (|Δ|={final_hf_avg_mag_delta:.4}); final Full avg_mag_dev |Δ|={final_full_avg_mag_delta:.4} dB; final J |Δ|={final_obj_delta:.6}",
            single.stages[1].objective.j_total,
            multi.stages[1].objective.j_total,
            single.stages[0].metrics[2].rms_complex_err_db,
            multi.stages[0].metrics[2].rms_complex_err_db,
            single.final_stage().metrics[2].rms_complex_err_db,
            multi.final_stage().metrics[2].rms_complex_err_db,
            single.final_stage().metrics[2].avg_mag_dev_mean_db,
            multi.final_stage().metrics[2].avg_mag_dev_mean_db
        );
        println!(
            "lane targets (>=1 kHz -6 dB): final HF rms |Δ|={hf_only_final_hf_delta:.4} dB, final J |Δ|={hf_only_obj_delta:.6}, final LF max|Δ|={hf_only_lf_delta:.6e}, baseline HF rms {:.4} -> {:.4} dB",
            single.stages[0].metrics[2].rms_complex_err_db,
            hf_only.stages[0].metrics[2].rms_complex_err_db
        );
        assert!(
            lf_seed_delta > 1e-3,
            "LF MIMO 种子解必须随逐 lane 目标变化：max|Δ|={lf_seed_delta}"
        );
        assert!(
            lf_final_delta > 1e-3,
            "联合阶段 4/最终 LF 解必须随逐 lane 目标变化：max|Δ|={lf_final_delta}"
        );
        assert!(
            stage1_obj_delta > 1e-3,
            "阶段 1 目标函数必须随逐 lane 目标变化：|Δ|={stage1_obj_delta}"
        );
        assert!(
            stage0_hf_delta > 0.1,
            "阶段 0 基线 HF 指标必须随逐 lane 目标变化：|Δ|={stage0_hf_delta} dB"
        );
        // 最终系统指标本身对“整条 lane 的 HF 幅度缩放”不敏感（HF FIR 可把该缩放学进去），
        // 因此这里只要求有限（不因逐 lane 目标退化），逐 lane 差异由 LF 解/阶段目标/基线指标与
        // 最终统一目标 J 体现。
        assert!(final_hf_rms_delta.is_finite(), "最终 HF rms 必须有限");
        assert!(
            final_hf_avg_mag_delta.is_finite() && final_full_avg_mag_delta.is_finite(),
            "最终幅度偏差必须有限"
        );
        assert!(
            final_obj_delta > 1e-5,
            "最终统一目标 J 必须随逐 lane 目标变化：|Δ|={final_obj_delta}"
        );
        assert!(
            hf_only_final_hf_delta > 0.01,
            "1 kHz 以上 lane1 −6 dB 必须改变 HF 指标：|Δ|={hf_only_final_hf_delta} dB"
        );
        assert!(
            hf_only_obj_delta > 1e-4,
            "1 kHz 以上 lane1 −6 dB 必须改变统一目标 J：|Δ|={hf_only_obj_delta}"
        );

        // 固定 HF 下的 LF 重优化：逐 lane 目标改变目标函数与 LF 解
        let refined_single = optimize_lf_with_fixed_hf(
            &plants, &cfg, &xover, &target, &weights, &opts, &single.lf, &single.hf,
        )
        .unwrap();
        let refined_lane = optimize_lf_with_fixed_hf_with_lane_targets(
            &plants, &cfg, &xover, &target, &lanes, &weights, &opts, &single.lf, &single.hf,
        )
        .unwrap();
        let refined_obj_delta =
            (refined_single.objective.j_total - refined_lane.objective.j_total).abs();
        let refined_lf_delta =
            max_filter_diff(&refined_single.lf.filters, &refined_lane.lf.filters);
        println!(
            "optimize_lf_with_fixed_hf: J {:.6} -> {:.6} (|Δ|={refined_obj_delta:.6}), LF max|Δ|={refined_lf_delta:.6e}",
            refined_single.objective.j_total, refined_lane.objective.j_total
        );
        assert!(
            refined_obj_delta > 1e-4,
            "固定 HF 下 LF 重优化的目标必须随逐 lane 目标变化：|Δ|={refined_obj_delta}"
        );
        assert!(
            refined_lf_delta > 1e-6,
            "固定 HF 下 LF 重优化的 LF 解必须随逐 lane 目标变化：max|Δ|={refined_lf_delta}"
        );
    }

    #[test]
    fn sub_target_helpers_route_sub_inputs_to_group_targets() {
        let cfg = small_joint_cfg();
        let plants = two_hf_plus_sub(&cfg);
        let (xover, target, _weights) = tiny(&plants, &cfg);
        let freqs = cfg.freqs();
        let bins = cfg.bins();
        let mut lane1 = target.clone();
        for k in 0..bins {
            if freqs[k] >= 1000.0 {
                lane1.gain_db[k] -= 6.0;
            }
        }
        let lanes = vec![target.clone(), lane1.clone()];
        let mut sub_target = target.clone();
        for k in 0..bins {
            if (40.0..=120.0).contains(&freqs[k]) {
                sub_target.gain_db[k] -= 4.0;
            }
        }
        // 空 sub targets 与旧 *_with_lane_targets / 旧单目标逐字段一致
        assert_eq!(
            input_targets_with_lane_and_sub_targets(&plants, &cfg, &xover, &target, &lanes, &[])
                .unwrap(),
            input_targets_with_lane_targets(&plants, &cfg, &xover, &target, &lanes).unwrap()
        );
        assert_eq!(
            input_targets_with_lane_and_sub_targets(&plants, &cfg, &xover, &target, &[], &[])
                .unwrap(),
            input_targets(&plants, &cfg, &xover, &target)
        );
        assert_eq!(
            lf_branch_targets_with_lane_and_sub_targets(
                &plants,
                &cfg,
                &xover,
                &target,
                &lanes,
                &[]
            )
            .unwrap(),
            lf_branch_targets_with_lane_targets(&plants, &cfg, &xover, &target, &lanes).unwrap()
        );
        assert_eq!(
            lf_branch_targets_with_lane_and_sub_targets(&plants, &cfg, &xover, &target, &[], &[])
                .unwrap(),
            lf_branch_targets(&plants, &cfg, &xover, &target)
        );

        let sys = input_targets_with_lane_and_sub_targets(
            &plants,
            &cfg,
            &xover,
            &target,
            &lanes,
            &[sub_target.clone()],
        )
        .unwrap();
        assert_eq!(sys.len(), 3, "2 卫星 + 1 sub");
        let (c_lp, _) = xover.responses(&freqs);
        assert_eq!(sys[0], target.complex(&cfg), "卫星 0 使用 lane0 曲线");
        assert_eq!(sys[1], lane1.complex(&cfg), "卫星 1 使用 lane1 曲线");
        let sub_c = sub_target.complex(&cfg);
        for k in 0..bins {
            let want = sub_c[k] * c_lp[k];
            let diff = (sys[2][k] - want).norm();
            assert!(
                diff < 1e-15,
                "sub 目标 bin {k} 必须精确为 S_j·C_LP，diff={diff}"
            );
        }
        assert_ne!(
            sys[2],
            input_targets(&plants, &cfg, &xover, &target)[2],
            "sub 行必须随 sub 分组目标 S_j 改变"
        );

        // 只给 sub 目标（无 HF lane 目标）：卫星仍为单一 T，sub 为 S_j·C_LP
        let sys_sub_only = input_targets_with_lane_and_sub_targets(
            &plants,
            &cfg,
            &xover,
            &target,
            &[],
            &[sub_target.clone()],
        )
        .unwrap();
        assert_eq!(sys_sub_only[0], target.complex(&cfg));
        assert_eq!(sys_sub_only[1], target.complex(&cfg));
        assert_eq!(sys_sub_only[2], sys[2]);

        // LF 分支目标：卫星按 T_i 拆分；sub 为 S_j·C_LP（不是 S_j 的 LR4 拆分）
        let lf_sys = lf_branch_targets_with_lane_and_sub_targets(
            &plants,
            &cfg,
            &xover,
            &target,
            &lanes,
            &[sub_target.clone()],
        )
        .unwrap();
        let (t_lf_0, _) = split_targets(&target, &cfg, &xover);
        let (t_lf_1, _) = split_targets(&lane1, &cfg, &xover);
        assert_eq!(lf_sys[0], t_lf_0, "卫星 0 LF 目标按 T_0 拆分");
        assert_eq!(lf_sys[1], t_lf_1, "卫星 1 LF 目标按 T_1 拆分");
        assert_eq!(lf_sys[2], sys[2], "sub LF 分支目标必须等于 S_j·C_LP");
        let (t_sub_split, _) = split_targets(&sub_target, &cfg, &xover);
        assert_ne!(
            lf_sys[2], t_sub_split,
            "sub LF 分支目标是 S_j·C_LP，不是 LR4 拆分 S_j·C_LP/(C_LP+C_HP)"
        );
    }

    #[test]
    fn sub_targets_empty_entry_points_match_legacy_field_by_field() {
        let cfg = small_joint_cfg();
        let plants = two_hf_plus_sub(&cfg);
        let (xover, target, weights) = tiny(&plants, &cfg);
        let opts = small_joint_opts(&cfg);
        let legacy = run_joint_calibration(&plants, &cfg, &xover, &target, &weights, &opts)
            .expect("旧 run_joint_calibration");
        let both_empty = run_joint_calibration_with_lane_and_sub_targets(
            &plants,
            &cfg,
            &xover,
            &target,
            &[],
            &[],
            &weights,
            &opts,
        )
        .expect("空 lane + 空 sub targets");
        assert_joint_results_equal(
            &legacy,
            &both_empty,
            "run_joint_calibration_with_lane_and_sub_targets(&[], &[])",
        );

        let mut lane1 = target.clone();
        for k in 0..cfg.bins() {
            if cfg.freqs()[k] >= 1000.0 {
                lane1.gain_db[k] -= 6.0;
            }
        }
        let lanes = vec![target.clone(), lane1];
        let lane_only = run_joint_calibration_with_lane_targets(
            &plants, &cfg, &xover, &target, &lanes, &weights, &opts,
        )
        .expect("仅逐 HF lane 目标");
        let lane_empty_sub = run_joint_calibration_with_lane_and_sub_targets(
            &plants,
            &cfg,
            &xover,
            &target,
            &lanes,
            &[],
            &weights,
            &opts,
        )
        .expect("逐 HF lane 目标 + 空 sub targets");
        assert_joint_results_equal(
            &lane_only,
            &lane_empty_sub,
            "run_joint_calibration_with_lane_and_sub_targets(&lanes, &[])",
        );

        let refined_legacy = optimize_lf_with_fixed_hf(
            &plants, &cfg, &xover, &target, &weights, &opts, &legacy.lf, &legacy.hf,
        )
        .expect("旧 optimize_lf_with_fixed_hf");
        let refined_both_empty = optimize_lf_with_fixed_hf_with_lane_and_sub_targets(
            &plants,
            &cfg,
            &xover,
            &target,
            &[],
            &[],
            &weights,
            &opts,
            &legacy.lf,
            &legacy.hf,
        )
        .expect("空 lane + 空 sub 的 LF 重优化");
        assert_filters_equal(
            &refined_legacy.lf.filters,
            &refined_both_empty.lf.filters,
            "refined both-empty lf",
        );
        assert_close(
            refined_legacy.alpha,
            refined_both_empty.alpha,
            "refined both-empty alpha",
        );
        assert_close(
            refined_legacy.max_gain_db,
            refined_both_empty.max_gain_db,
            "refined both-empty max_gain_db",
        );
        assert_objective_equal(
            &refined_legacy.objective,
            &refined_both_empty.objective,
            "refined both-empty objective",
        );
        let refined_lane_only = optimize_lf_with_fixed_hf_with_lane_targets(
            &plants, &cfg, &xover, &target, &lanes, &weights, &opts, &legacy.lf, &legacy.hf,
        )
        .expect("仅逐 HF lane 目标的 LF 重优化");
        let refined_lane_empty_sub = optimize_lf_with_fixed_hf_with_lane_and_sub_targets(
            &plants,
            &cfg,
            &xover,
            &target,
            &lanes,
            &[],
            &weights,
            &opts,
            &legacy.lf,
            &legacy.hf,
        )
        .expect("逐 HF lane 目标 + 空 sub 的 LF 重优化");
        assert_filters_equal(
            &refined_lane_only.lf.filters,
            &refined_lane_empty_sub.lf.filters,
            "refined lane empty-sub lf",
        );
        assert_objective_equal(
            &refined_lane_only.objective,
            &refined_lane_empty_sub.objective,
            "refined lane empty-sub objective",
        );

        // 空 sub 的四频带指标与旧入口逐字段一致
        let tr = total_response(&plants, &legacy.lf, &legacy.hf, &xover, &cfg).unwrap();
        let base_metrics = evaluate_system(&cfg, &plants, &tr, &target);
        let empty_metrics =
            evaluate_system_with_lane_and_sub_targets(&cfg, &plants, &tr, &target, &[], &[])
                .unwrap();
        assert_band_metrics_equal(
            &base_metrics,
            &empty_metrics,
            "empty lane+sub vs evaluate_system",
        );
        let lane_metrics =
            evaluate_system_with_lane_targets(&cfg, &plants, &tr, &target, &lanes).unwrap();
        let lane_empty_sub_metrics =
            evaluate_system_with_lane_and_sub_targets(&cfg, &plants, &tr, &target, &lanes, &[])
                .unwrap();
        assert_band_metrics_equal(
            &lane_metrics,
            &lane_empty_sub_metrics,
            "lane + empty sub vs evaluate_system_with_lane_targets",
        );
    }

    #[test]
    fn sub_targets_change_objective_metrics_and_joint_results() {
        let cfg = small_joint_cfg();
        let plants = two_hf_plus_sub(&cfg);
        let (xover, target, weights) = tiny(&plants, &cfg);
        let opts = small_joint_opts(&cfg);
        let freqs = cfg.freqs();
        let bins = cfg.bins();
        let mut lane1 = target.clone();
        for k in 0..bins {
            if freqs[k] >= 1000.0 {
                lane1.gain_db[k] -= 6.0;
            }
        }
        let lanes = vec![target.clone(), lane1];
        let mut sub_target = target.clone();
        for k in 0..bins {
            if (40.0..=120.0).contains(&freqs[k]) {
                sub_target.gain_db[k] -= 4.0;
            }
        }
        let sub_lanes = vec![sub_target.clone()];

        let joint_no_sub = run_joint_calibration_with_lane_targets(
            &plants, &cfg, &xover, &target, &lanes, &weights, &opts,
        )
        .unwrap();
        let joint_with_sub = run_joint_calibration_with_lane_and_sub_targets(
            &plants, &cfg, &xover, &target, &lanes, &sub_lanes, &weights, &opts,
        )
        .unwrap();
        let lf_seed_delta = max_filter_diff(&joint_no_sub.lf.filters, &joint_with_sub.lf.filters);
        let fin_no = joint_no_sub.final_metrics();
        let fin_with = joint_with_sub.final_metrics();
        println!(
            "run_joint: LF rms {:.6} -> {:.6} dB, Xover {:.6} -> {:.6} dB, Full {:.6} -> {:.6} dB, LF max|Δ|={lf_seed_delta:.6e}",
            fin_no[0].rms_complex_err_db,
            fin_with[0].rms_complex_err_db,
            fin_no[1].rms_complex_err_db,
            fin_with[1].rms_complex_err_db,
            fin_no[3].rms_complex_err_db,
            fin_with[3].rms_complex_err_db,
        );
        assert!(
            lf_seed_delta > 1e-6,
            "sub 目标必须改变 LF MIMO 种子/重解：max|Δ|={lf_seed_delta}"
        );
        assert!(
            (fin_no[0].rms_complex_err_db - fin_with[0].rms_complex_err_db).abs() > 1e-4
                || (fin_no[3].rms_complex_err_db - fin_with[3].rms_complex_err_db).abs() > 1e-4,
            "sub 目标必须改变阶段/最终四频带指标：LF {:.6} vs {:.6}, Full {:.6} vs {:.6}",
            fin_no[0].rms_complex_err_db,
            fin_with[0].rms_complex_err_db,
            fin_no[3].rms_complex_err_db,
            fin_with[3].rms_complex_err_db,
        );

        // 统一目标 J 随 sub 目标改变（同一总响应、同一权重）
        let tr = total_response(&plants, &joint_no_sub.lf, &joint_no_sub.hf, &xover, &cfg).unwrap();
        let targets_no_sub =
            input_targets_with_lane_targets(&plants, &cfg, &xover, &target, &lanes).unwrap();
        let targets_with_sub = input_targets_with_lane_and_sub_targets(
            &plants, &cfg, &xover, &target, &lanes, &sub_lanes,
        )
        .unwrap();
        let obj_no_sub =
            objective_from_total_with_input_targets(&plants, &cfg, &targets_no_sub, &weights, &tr)
                .unwrap();
        let obj_with_sub = objective_from_total_with_input_targets(
            &plants,
            &cfg,
            &targets_with_sub,
            &weights,
            &tr,
        )
        .unwrap();
        println!(
            "objective_from_total_with_input_targets: J_total {:.6} -> {:.6} (|Δ|={:.6e}), J_mag {:.6} -> {:.6}, J_phase {:.6} -> {:.6}",
            obj_no_sub.j_total,
            obj_with_sub.j_total,
            (obj_no_sub.j_total - obj_with_sub.j_total).abs(),
            obj_no_sub.j_mag,
            obj_with_sub.j_mag,
            obj_no_sub.j_phase,
            obj_with_sub.j_phase,
        );
        assert!(
            (obj_no_sub.j_total - obj_with_sub.j_total).abs() > 1e-4,
            "sub 目标必须改变统一目标 J：{:.6} vs {:.6}",
            obj_no_sub.j_total,
            obj_with_sub.j_total
        );

        // 四频带指标随 sub 目标改变
        let m_no_sub =
            evaluate_system_with_lane_targets(&cfg, &plants, &tr, &target, &lanes).unwrap();
        let m_with_sub = evaluate_system_with_lane_and_sub_targets(
            &cfg, &plants, &tr, &target, &lanes, &sub_lanes,
        )
        .unwrap();
        println!(
            "evaluate_system: LF rms {:.6} -> {:.6} dB, Xover rms {:.6} -> {:.6} dB, Full rms {:.6} -> {:.6} dB",
            m_no_sub[0].rms_complex_err_db,
            m_with_sub[0].rms_complex_err_db,
            m_no_sub[1].rms_complex_err_db,
            m_with_sub[1].rms_complex_err_db,
            m_no_sub[3].rms_complex_err_db,
            m_with_sub[3].rms_complex_err_db,
        );
        assert!(
            (m_no_sub[0].rms_complex_err_db - m_with_sub[0].rms_complex_err_db).abs() > 1e-4,
            "sub 目标必须改变 LF 频带指标：{:.6} vs {:.6}",
            m_no_sub[0].rms_complex_err_db,
            m_with_sub[0].rms_complex_err_db
        );
        assert!(
            (m_no_sub[3].rms_complex_err_db - m_with_sub[3].rms_complex_err_db).abs() > 1e-4,
            "sub 目标必须改变 Full 频带指标：{:.6} vs {:.6}",
            m_no_sub[3].rms_complex_err_db,
            m_with_sub[3].rms_complex_err_db
        );

        // 固定 HF 下的 LF 重优化也随 sub 目标改变
        let refined_no_sub = optimize_lf_with_fixed_hf_with_lane_targets(
            &plants,
            &cfg,
            &xover,
            &target,
            &lanes,
            &weights,
            &opts,
            &joint_no_sub.lf,
            &joint_no_sub.hf,
        )
        .unwrap();
        let refined_with_sub = optimize_lf_with_fixed_hf_with_lane_and_sub_targets(
            &plants,
            &cfg,
            &xover,
            &target,
            &lanes,
            &sub_lanes,
            &weights,
            &opts,
            &joint_no_sub.lf,
            &joint_no_sub.hf,
        )
        .unwrap();
        let refined_obj_delta =
            (refined_no_sub.objective.j_total - refined_with_sub.objective.j_total).abs();
        let refined_lf_delta =
            max_filter_diff(&refined_no_sub.lf.filters, &refined_with_sub.lf.filters);
        println!(
            "optimize_lf_with_fixed_hf: J {:.6} -> {:.6} (|Δ|={refined_obj_delta:.6e}), LF max|Δ|={refined_lf_delta:.6e}",
            refined_no_sub.objective.j_total, refined_with_sub.objective.j_total
        );
        assert!(
            refined_obj_delta > 1e-4,
            "固定 HF 下 LF 重优化的目标必须随 sub 目标变化：|Δ|={refined_obj_delta}"
        );
        assert!(
            refined_lf_delta > 1e-6,
            "固定 HF 下 LF 重优化的 LF 解必须随 sub 目标变化：max|Δ|={refined_lf_delta}"
        );
    }

    #[test]
    fn sub_target_length_and_gain_errors() {
        let cfg = small_joint_cfg();
        let plants = two_hf_plus_sub(&cfg);
        let (xover, target, weights) = tiny(&plants, &cfg);
        let opts = small_joint_opts(&cfg);
        let legacy =
            run_joint_calibration(&plants, &cfg, &xover, &target, &weights, &opts).unwrap();
        let tr = total_response(&plants, &legacy.lf, &legacy.hf, &xover, &cfg).unwrap();
        // 2 条 sub 曲线但只有 1 个 sub 输入 → 全部入口 Err，不 panic
        let too_many = vec![target.clone(), target.clone()];
        assert!(input_targets_with_lane_and_sub_targets(
            &plants,
            &cfg,
            &xover,
            &target,
            &[],
            &too_many
        )
        .is_err());
        assert!(lf_branch_targets_with_lane_and_sub_targets(
            &plants,
            &cfg,
            &xover,
            &target,
            &[],
            &too_many
        )
        .is_err());
        assert!(evaluate_system_with_lane_and_sub_targets(
            &cfg,
            &plants,
            &tr,
            &target,
            &[],
            &too_many
        )
        .is_err());
        assert!(run_joint_calibration_with_lane_and_sub_targets(
            &plants,
            &cfg,
            &xover,
            &target,
            &[],
            &too_many,
            &weights,
            &opts
        )
        .is_err());
        assert!(optimize_lf_with_fixed_hf_with_lane_and_sub_targets(
            &plants,
            &cfg,
            &xover,
            &target,
            &[],
            &too_many,
            &weights,
            &opts,
            &legacy.lf,
            &legacy.hf,
        )
        .is_err());
        // sub 曲线 gain_db 长度不等于 cfg.bins() → Err
        let mut short = target.clone();
        short.gain_db.pop();
        let short_subs = vec![short];
        assert!(input_targets_with_lane_and_sub_targets(
            &plants,
            &cfg,
            &xover,
            &target,
            &[],
            &short_subs
        )
        .is_err());
        assert!(lf_branch_targets_with_lane_and_sub_targets(
            &plants,
            &cfg,
            &xover,
            &target,
            &[],
            &short_subs
        )
        .is_err());
        assert!(evaluate_system_with_lane_and_sub_targets(
            &cfg,
            &plants,
            &tr,
            &target,
            &[],
            &short_subs
        )
        .is_err());
        assert!(run_joint_calibration_with_lane_and_sub_targets(
            &plants,
            &cfg,
            &xover,
            &target,
            &[],
            &short_subs,
            &weights,
            &opts
        )
        .is_err());
        assert!(optimize_lf_with_fixed_hf_with_lane_and_sub_targets(
            &plants,
            &cfg,
            &xover,
            &target,
            &[],
            &short_subs,
            &weights,
            &opts,
            &legacy.lf,
            &legacy.hf,
        )
        .is_err());
        // sub 曲线 gain_db 非有限 → Err
        let mut nan = target.clone();
        nan.gain_db[0] = f64::NAN;
        let nan_subs = vec![nan];
        assert!(input_targets_with_lane_and_sub_targets(
            &plants,
            &cfg,
            &xover,
            &target,
            &[],
            &nan_subs
        )
        .is_err());
        assert!(lf_branch_targets_with_lane_and_sub_targets(
            &plants,
            &cfg,
            &xover,
            &target,
            &[],
            &nan_subs
        )
        .is_err());
        assert!(evaluate_system_with_lane_and_sub_targets(
            &cfg,
            &plants,
            &tr,
            &target,
            &[],
            &nan_subs
        )
        .is_err());
        assert!(run_joint_calibration_with_lane_and_sub_targets(
            &plants,
            &cfg,
            &xover,
            &target,
            &[],
            &nan_subs,
            &weights,
            &opts
        )
        .is_err());
        assert!(optimize_lf_with_fixed_hf_with_lane_and_sub_targets(
            &plants,
            &cfg,
            &xover,
            &target,
            &[],
            &nan_subs,
            &weights,
            &opts,
            &legacy.lf,
            &legacy.hf,
        )
        .is_err());
        // objective_from_total_with_input_targets：维度非法 → Err
        let bad_count = vec![vec![Cx::new(0.0, 0.0); cfg.bins()]; plants.n_inputs - 1];
        assert!(
            objective_from_total_with_input_targets(&plants, &cfg, &bad_count, &weights, &tr)
                .is_err()
        );
        let mut row_short = input_targets(&plants, &cfg, &xover, &target);
        row_short[2].pop();
        assert!(
            objective_from_total_with_input_targets(&plants, &cfg, &row_short, &weights, &tr)
                .is_err()
        );
    }
}
