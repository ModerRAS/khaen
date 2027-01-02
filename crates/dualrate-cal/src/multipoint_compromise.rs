//! 多座位均衡折中的可审计评价与候选排序。
//!
//! 生产多点路径（`single_point_budget`）的候选排序与最终报告使用本模块：
//! `weighted_cost_db` 仅由幅度偏差合成（保持既有口径）、`weighted_phase_cost_deg` 用同一组
//! emphasis 权重合成相位误差、`weighted_total_score = weighted_cost_db + weighted_phase_cost_deg / 5`
//! 与设计器单点 lane 得分的幅度+相位/5 口径一致，供多点候选排序与折中守卫使用；
//! 这些分值只用于内部模型预测比较，不是物理量、不是门槛、不是 Dirac 合格认证。
//!
//! 口径来自用户 2026-12-27 的澄清：多点要的是相对均衡的妥协值；皇帝位是主锚，
//! 其他测点用于约束、防止把只在参考位出现的局部问题过度拟合。这里不设“每个座位
//! 必须低于某个内部 dB 线”的新硬门槛：先逐座位算同一套幅度/相位/复误差，再用显式
//! 权重把参考位、非参考位平均、最差非参考位合成一个越低越好的折中代价供比较。
//! 旧 `SystemQualityGate` 仍保持原样，本模块不修改其含义，也不认证 ABI 可导出或
//! 声学/Dirac 合格。

use anyhow::{bail, ensure, Result};
use serde::Serialize;

use crate::crossover::Crossover;
use crate::joint::JointOptions;
use crate::linalg::Cx;
use crate::metrics::{band_indices, reference_position, unwrap_phase};
use crate::model::{
    input_targets_with_lp, DualRateConfig, PlantSet, TargetCurve, TotalResponse, Weights,
};
use crate::selected_plan_time_domain::AcousticReferenceCheckOptions;
use crate::system_budget::SystemHfOptions;
use crate::system_budget_search::{
    candidate_target_with_delay, search_system_budget, SystemBudgetCandidate,
    SystemBudgetSearchOptions, SystemBudgetSearchOutcome,
};

/// 评价全频段：与用户 20 Hz–20 kHz 目标对齐，不沿用内部只统计到 16 kHz 的旧频带。
pub const COMPROMISE_FULL_BAND_HZ: (f64, f64) = (20.0, 20_000.0);

/// 研究实验得到的等权五点起步的幅度/相位折中保护权重（非普适最优/非生产默认）。
/// 相比1.0只小幅牺牲平均幅度，显著降低参考位与核心高频相位误差；滤波器仍须按实际测量重算。
/// 合成五座全座位声学时域对照中，1.0在左移位的2ms窗外能量约−38.20dB，反而超过内部−40dB参考线；
/// 0.25五座均过线但左移余量仅约0.42dB；0.20余量更薄约0.095dB，0.30则左移能量超过−40dB参考线。
/// 因此不能只追频率域平均误差，仍须逐座位核验真实时域风险；0.25只是当前合成例的折中起步，非普适最优。
/// 仅加深迭代(HF_ITERS300/OUTER4)或稍偏置座位权重也未把左移声学余量做宽，
/// 加长到2048/4096抽头也仅换来很小频率变化，未拓宽最差声学能量余量(~.42dB)，
/// 下一阶段应把非参考座位峰前时域风险直接放入训练/新约束，而不是继续磨这些参数。
pub const BALANCED_PHASE_LOG_ABS_WEIGHT: f64 = 0.25;

/// 多点混合相位候选排序分值中的相位项换算：与设计器单点 lane 得分同口径
/// `score = band_mag_rms_db + band_phase_rms_deg / 5.0`。相位 RMS（度）除以 5 后与
/// 幅度偏差项相加得到无量纲近似 dB 的排序分值，只用于候选比较，不是物理量、不是门槛。
pub const PHASE_SCORE_DEG_PER_DB: f64 = 5.0;

/// 单个座位在给定频带内的幅度/相位表现。
#[derive(Clone, Debug, Serialize)]
pub struct PositionBandEvaluation {
    pub position_index: usize,
    pub name: String,
    /// 原始座位权重（未归一化）。
    pub raw_weight: f64,
    /// `PlantSet::position_weights()` 归一化后的用于场内平均的权重；参考位权重仅作报告，评分用下方显式策略。
    pub normalized_weight: f64,
    pub is_reference: bool,
    /// 逐频率/逐输入 |20log10(|实测|/|目标|)| 的带内均值。
    pub magnitude_mean_abs_dev_db: f64,
    /// 同上，带内最大绝对值。
    pub magnitude_max_abs_dev_db: f64,
    /// 有符号幅度偏差带内均值（正=偏响，负=偏轻）；不参与绝对值代价，帮助识别方向。
    pub magnitude_mean_signed_dev_db: f64,
    /// 卫星相位误差 RMS（度）；仅对目标幅度非零的频点/卫星输入统计，和既有指标同口径。
    pub phase_rms_err_deg: f64,
    /// 该座位自身的复误差 RMS（dB）；含座位传播相位差，非参考位不用于折中代价。
    pub complex_rms_err_db: f64,
    /// 该座位总响应全部卫星输入（HF lanes）的群延迟均值（ms）；与单点逐测点报告
    /// `mean_group_delay_ms` 同口径（含 plant 传播/房间到达，不是数字延迟预算，不参与折中代价）。
    pub mean_group_delay_ms: f64,
    /// 同上群延迟最大值（ms）。
    pub max_group_delay_ms: f64,
    /// 实际进入统计的（输入,频点）样本数。
    pub magnitude_samples: usize,
}

/// 校验评价频带与 `TotalResponse` 维度/频率网格，返回带内频点下标。
fn validate_positions_band_inputs(
    cfg: &DualRateConfig,
    plants: &PlantSet,
    total: &TotalResponse,
    band_hz: (f64, f64),
) -> Result<Vec<usize>> {
    ensure!(
        band_hz.0.is_finite() && band_hz.1.is_finite() && band_hz.0 >= 0.0 && band_hz.0 < band_hz.1,
        "评价频带必须为有限且 0 <= lo < hi，得到 {band_hz:?}"
    );
    ensure!(
        band_hz.1 <= cfg.fs / 2.0,
        "评价频带上界 {} Hz 超过 Nyquist {} Hz",
        band_hz.1,
        cfg.fs / 2.0
    );
    let n_p = plants.n_positions();
    let n_i = plants.n_inputs;
    let bins = cfg.bins();
    ensure!(
        total.total.len() == n_p
            && total
                .total
                .iter()
                .all(|row| row.len() == n_i && row.iter().all(|v| v.len() == bins)),
        "TotalResponse 维度必须为 [n_positions={n_p}][n_inputs={n_i}][bins={bins}]"
    );
    ensure!(
        total.freqs == plants.freqs && total.c_lp.len() == bins,
        "TotalResponse 频率网格/分频响应与当前 cfg 不一致"
    );
    let idx = band_indices(cfg, band_hz);
    ensure!(!idx.is_empty(), "评价频带 {band_hz:?} 在网格内没有频点");
    Ok(idx)
}

/// 校验显式逐输入目标的维度 `[n_inputs][cfg.bins()]` 与逐值有限性。
fn validate_input_targets_for_positions(
    cfg: &DualRateConfig,
    plants: &PlantSet,
    input_targets: &[Vec<Cx>],
) -> Result<()> {
    let n_i = plants.n_inputs;
    let bins = cfg.bins();
    ensure!(
        input_targets.len() == n_i,
        "input_targets 数量 {} 必须等于 n_inputs={n_i}",
        input_targets.len()
    );
    for (i, row) in input_targets.iter().enumerate() {
        ensure!(
            row.len() == bins,
            "input_targets[{i}] 长度 {} 必须等于 cfg.bins()={bins}",
            row.len()
        );
        ensure!(
            row.iter().all(|t| t.re.is_finite() && t.im.is_finite()),
            "input_targets[{i}] 必须全为有限值"
        );
    }
    Ok(())
}

/// 逐座位评估核心（频点/目标已校验）：每个位置都按同一目标、同一频带和同一子通道范围计算。
fn evaluate_positions_band_inner(
    cfg: &DualRateConfig,
    plants: &PlantSet,
    total: &TotalResponse,
    idx: &[usize],
    input_targets: &[Vec<Cx>],
) -> Result<Vec<PositionBandEvaluation>> {
    let n_p = plants.n_positions();
    let n_i = plants.n_inputs;
    let n_hf = plants.n_hf_speakers;
    let pweights = plants.position_weights();
    let refp = reference_position(plants);
    // 与现有评价一致：Sub 仅在其交越上限内纳入，卫星全频带纳入。
    let in_scope = |i: usize, k: usize| -> bool { i < n_hf || total.freqs[k] <= 250.0 + 1e-9 };
    let mut out = Vec::with_capacity(n_p);
    for p in 0..n_p {
        let mut mag_sum = 0.0f64;
        let mut mag_signed = 0.0f64;
        let mut mag_max = 0.0f64;
        let mut mag_cnt = 0usize;
        let mut phase_num = 0.0f64;
        let mut phase_den = 0.0f64;
        let mut err_pow = 0.0f64;
        let mut tgt_pow = 0.0f64;
        for i in 0..n_i {
            for &k in idx {
                if !in_scope(i, k) {
                    continue;
                }
                let m = total.total[p][i][k];
                let tk = input_targets[i][k];
                let target_mag = tk.norm();
                let d = 20.0 * (m.norm().max(1e-12) / target_mag.max(1e-12)).log10();
                mag_sum += d.abs();
                mag_signed += d;
                mag_max = mag_max.max(d.abs());
                mag_cnt += 1;
                err_pow += (m - tk).norm_sqr();
                tgt_pow += tk.norm_sqr();
                if i < n_hf && target_mag > 1e-6 {
                    let dphi = (m * tk.conj()).arg();
                    phase_num += dphi * dphi;
                    phase_den += 1.0;
                }
            }
        }
        ensure!(mag_cnt > 0, "位置 {p} 在评价频带内没有可统计样本");
        let complex_rms_err_db = if tgt_pow > 1e-30 {
            10.0 * (err_pow / tgt_pow).log10()
        } else {
            f64::NAN
        };
        // 群延迟：该座位总响应、全部卫星输入（HF lanes）；与 metrics::BandMetrics 同口径
        // （相位解缠后中心差分，Sub 输入不计入）。
        let df = cfg.fs / cfg.nfft as f64;
        let mut gd_sum = 0.0f64;
        let mut gd_max = 0.0f64;
        let mut gd_cnt = 0.0f64;
        for i in 0..n_hf {
            let phases: Vec<f64> = (0..total.freqs.len())
                .map(|k| total.total[p][i][k].arg())
                .collect();
            let u = unwrap_phase(&phases);
            for &k in idx {
                if k == 0 || k + 1 >= total.freqs.len() {
                    continue;
                }
                let dphi = (u[k + 1] - u[k - 1]) / (2.0 * df);
                let gd_ms = -dphi / (2.0 * std::f64::consts::PI) * 1000.0;
                gd_sum += gd_ms;
                gd_cnt += 1.0;
                if gd_ms > gd_max {
                    gd_max = gd_ms;
                }
            }
        }
        let mean_group_delay_ms = if gd_cnt > 0.0 {
            gd_sum / gd_cnt
        } else {
            f64::NAN
        };
        let max_group_delay_ms = if gd_cnt > 0.0 { gd_max } else { f64::NAN };
        out.push(PositionBandEvaluation {
            position_index: p,
            name: plants.positions[p].name.clone(),
            raw_weight: plants.positions[p].weight,
            normalized_weight: pweights[p],
            is_reference: p == refp,
            magnitude_mean_abs_dev_db: mag_sum / mag_cnt as f64,
            magnitude_max_abs_dev_db: mag_max,
            magnitude_mean_signed_dev_db: mag_signed / mag_cnt as f64,
            phase_rms_err_deg: if phase_den > 0.0 {
                (phase_num / phase_den).sqrt().to_degrees()
            } else {
                f64::NAN
            },
            complex_rms_err_db,
            mean_group_delay_ms,
            max_group_delay_ms,
            magnitude_samples: mag_cnt,
        });
    }
    Ok(out)
}

/// 逐座位评估；每个位置都按同一参考目标、同一频带和同一子通道范围计算。
pub fn evaluate_positions_band(
    cfg: &DualRateConfig,
    plants: &PlantSet,
    total: &TotalResponse,
    target: &TargetCurve,
    band_hz: (f64, f64),
) -> Result<Vec<PositionBandEvaluation>> {
    let idx = validate_positions_band_inputs(cfg, plants, total, band_hz)?;
    let targets = input_targets_with_lp(plants, cfg, target, &total.c_lp);
    evaluate_positions_band_inner(cfg, plants, total, &idx, &targets)
}

/// 逐座位评估（显式逐输入目标）：`input_targets[i][k]` 为内容输入 `i` 在频点 `k` 的复目标。
/// 与 [`evaluate_positions_band`] 同一套幅度/相位/复误差口径，只是目标来源由调用方给出
/// （例如逐 HF lane / 逐 sub lane 分组目标）。`input_targets` 必须为 `[n_inputs][cfg.bins()]`
/// 且全为有限复数值，否则 `Err`。
pub fn evaluate_positions_band_with_input_targets(
    cfg: &DualRateConfig,
    plants: &PlantSet,
    total: &TotalResponse,
    input_targets: &[Vec<Cx>],
    band_hz: (f64, f64),
) -> Result<Vec<PositionBandEvaluation>> {
    let idx = validate_positions_band_inputs(cfg, plants, total, band_hz)?;
    validate_input_targets_for_positions(cfg, plants, input_targets)?;
    evaluate_positions_band_inner(cfg, plants, total, &idx, input_targets)
}

/// 折中代价的显式权重；不是通过/失败门槛，全部输出分量便于人工审阅。
#[derive(Clone, Debug, Serialize)]
pub struct CompromiseEmphasis {
    /// 参考位（皇帝位）的平均绝对幅度偏差权重。
    pub reference: f64,
    /// 其他座位按自身归一化权重汇总后的平均绝对幅度偏差权重。
    pub other_weighted_average: f64,
    /// 最差非参考位的平均绝对幅度偏差权重；用于避免只平均但放任某座位严重失衡。
    pub worst_other: f64,
}

impl CompromiseEmphasis {
    pub fn validate(&self) -> Result<()> {
        let ws = [
            self.reference,
            self.other_weighted_average,
            self.worst_other,
        ];
        if ws.iter().any(|w| !w.is_finite() || *w < 0.0) || ws.iter().sum::<f64>() <= 0.0 {
            bail!("折中权重必须有限非负且至少一项 > 0，得到 {ws:?}");
        }
        Ok(())
    }
}

/// 逐座位重加权训练的显式控制；只用于研究 API，不是生产默认或 Dirac 认证。
#[derive(Clone, Debug, Serialize)]
pub struct RobustSeatReweightOptions {
    /// 包含基线候选在内的总训练轮数；每轮都用当轮有效权重实际重新求解。
    pub max_rounds: usize,
    /// 反馈信号相对其他非参考位加权平均值的增权斜率（每 dB；0=不重加权）。
    /// 频率误差接口以幅度偏差 dB 为信号；声学引导接口以相对内部参考线的风险 dB 为信号。
    pub focus_per_db: f64,
}

impl RobustSeatReweightOptions {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.max_rounds >= 1, "稳健重加权至少需要 1 轮（含基线）");
        ensure!(
            self.focus_per_db.is_finite() && self.focus_per_db >= 0.0,
            "稳健重加权 focus_per_db 必须有限且非负"
        );
        Ok(())
    }
}

/// 真正按稳健权重重算的一轮；指标始终用固定基线权重/原测量评价，便于跨轮比较。
#[derive(Clone, Debug, Serialize)]
pub struct RobustCompromiseRound {
    pub round: usize,
    pub training_position_weights: Vec<f64>,
    pub candidate_index: usize,
    pub system_delay_samples: usize,
    pub hf_taps: usize,
    pub source: CompromiseSolutionSource,
    pub compromise: MultipointCompromiseReport,
    /// 仅声学风险引导接口填写；频率误差接口为 None。
    pub acoustic_audit: Option<AcousticCompromiseAudit>,
}

/// 多轮实际重求解的选轮规则；仅在返回的研究产物内生效，不是声学或 Dirac 合格门。
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
pub enum RobustRoundSelection {
    /// 所有轮里选固定基线评估的频率折中代价最低者；只看该指标可能选中声学更差轮。
    LowestFixedBaselineWeightedCost,
    /// 只允许相对基线在固定基线频率代价、全局最差峰前瞬时、全局最差峰前能量三项均不回归的轮；
    /// 在合格轮中取频率代价最低（并列取早轮）。这是相对非回归守卫，不是绝对声学阈值。
    AcousticNonRegressionThenLowestCost,
}

/// 逐轮实际重求解后的完整审计结果；最优轮按显式选轮规则选择，不把训练权重偷换成评价权重。
#[derive(Clone, Debug, Serialize)]
pub struct RobustSeatCompromise {
    pub options: RobustSeatReweightOptions,
    pub selection_policy: RobustRoundSelection,
    pub rounds: Vec<RobustCompromiseRound>,
    pub selected_round: usize,
    pub artifact: CompromiseHfFirArtifact,
}

/// 在不改变参考位权重和非参考位总权重的条件下，把训练注意力从信号较小的非参考位
/// 重分配给信号较大的非参考位（围绕非参考位加权平均作线性倾斜并归一化）。
/// 这样皇帝位主锚的场内占比不被整体推高或降低，所有非参考位仍保留正权重且不超过锚权重。
fn redistribute_other_weights_from_signal(
    base_weights: &[f64],
    reference_position: usize,
    signals: &[f64],
    focus_per_db: f64,
) -> Result<(Vec<f64>, bool)> {
    ensure!(
        base_weights.len() >= 2 && base_weights.len() == signals.len(),
        "稳健重加权需要至少两个座位且权重/反馈信号数量一致"
    );
    ensure!(reference_position < base_weights.len(), "参考位索引越界");
    ensure!(
        base_weights.iter().all(|w| w.is_finite() && *w >= 0.0),
        "基础座位权重必须有限非负"
    );
    let reference_weight = base_weights[reference_position];
    ensure!(reference_weight > 0.0, "参考位基础权重必须 > 0");
    ensure!(
        base_weights.iter().all(|w| *w <= reference_weight),
        "基础非参考位权重不得高于参考位"
    );
    ensure!(
        signals.iter().all(|e| e.is_finite()),
        "逐座位反馈信号必须有限"
    );
    ensure!(
        focus_per_db.is_finite() && focus_per_db >= 0.0,
        "稳健重加权 focus_per_db 必须有限且非负"
    );
    if focus_per_db == 0.0 {
        return Ok((base_weights.to_vec(), false));
    }
    let total_other_weight: f64 = base_weights
        .iter()
        .enumerate()
        .filter(|(p, _)| *p != reference_position)
        .map(|(_, w)| *w)
        .sum();
    ensure!(total_other_weight > 0.0, "至少一个非参考位权重需要 > 0");
    let mean_other_signal = base_weights
        .iter()
        .zip(signals)
        .enumerate()
        .filter(|(p, _)| *p != reference_position)
        .map(|(_, (w, e))| w * e)
        .sum::<f64>()
        / total_other_weight;
    ensure!(mean_other_signal.is_finite(), "稳健重加权平均信号非有限");
    let mut next = base_weights.to_vec();
    let mut changed = false;
    let mut raw = vec![0.0f64; base_weights.len()];
    let mut raw_sum = 0.0f64;
    for p in 0..base_weights.len() {
        if p == reference_position || base_weights[p] == 0.0 {
            continue;
        }
        let delta = signals[p] - mean_other_signal;
        let gain = 1.0 + focus_per_db * delta;
        ensure!(
            gain.is_finite() && gain > 0.0,
            "稳健重加权斜率过大使非参考位 {p} 的倾斜因子非正/非有限；请减小 focus_per_db"
        );
        raw[p] = base_weights[p] * gain;
        ensure!(raw[p].is_finite(), "稳健重加权权重溢出");
        raw_sum += raw[p];
    }
    ensure!(raw_sum > 0.0 && raw_sum.is_finite(), "稳健重加权归一化失败");
    for p in 0..base_weights.len() {
        if p == reference_position || base_weights[p] == 0.0 {
            continue;
        }
        next[p] = raw[p] * total_other_weight / raw_sum;
        ensure!(
            next[p] <= reference_weight + 1e-12,
            "稳健重加权结果越过参考位权重上限"
        );
        changed |= (next[p] - base_weights[p]).abs() > 1e-12;
    }
    Ok((next, changed))
}

/// 频率幅度误差接口：只允许有限非负逐座平均偏差，再交给有界重分配。
fn reweight_from_position_errors(
    base_weights: &[f64],
    reference_position: usize,
    errors_db: &[f64],
    focus_per_db: f64,
) -> Result<(Vec<f64>, bool)> {
    ensure!(
        errors_db.len() == base_weights.len(),
        "稳健重加权需要至少两个座位且权重/误差数量一致"
    );
    ensure!(
        errors_db.iter().all(|e| e.is_finite() && *e >= 0.0),
        "逐座位幅度误差必须有限且非负"
    );
    redistribute_other_weights_from_signal(
        base_weights,
        reference_position,
        errors_db,
        focus_per_db,
    )
}

/// 一整套折中评价：逐座位事实 + 汇总 + 越低越好的代价。
#[derive(Clone, Debug, Serialize)]
pub struct MultipointCompromiseReport {
    pub band_hz: (f64, f64),
    pub reference_position: usize,
    pub emphasis: CompromiseEmphasis,
    pub positions: Vec<PositionBandEvaluation>,
    /// 参考位平均绝对幅度偏差（dB）。
    pub reference_error_db: f64,
    /// 非参考位按其对内归一化权重得到的平均绝对幅度偏差（dB）。
    pub other_weighted_average_error_db: f64,
    /// 最差非参考位的平均绝对幅度偏差及其位置。
    pub worst_other_error_db: f64,
    pub worst_other_position: usize,
    /// 最差非参考位相对参考位多出来的偏差（dB，正=其他位更差）；仅诊断。
    pub worst_other_excess_over_reference_db: f64,
    /// 显式加权幅度折中代价（dB，仅由 magnitude_mean_abs_dev_db 合成，保持既有口径；越低越好；不是硬门槛）。
    pub weighted_cost_db: f64,
    /// 参考位卫星相位误差 RMS（度，与逐座位报告同口径）。
    pub reference_phase_error_deg: f64,
    /// 非参考位按其对内归一化权重得到的卫星相位误差 RMS 加权平均（度）。
    pub other_weighted_average_phase_error_deg: f64,
    /// 最差非参考位的卫星相位误差 RMS（度）及其位置。
    pub worst_other_phase_error_deg: f64,
    pub worst_other_phase_position: usize,
    /// 与幅度折中代价同一组 emphasis 权重合成的相位加权代价（度，越低越好）。
    pub weighted_phase_cost_deg: f64,
    /// 混合相位候选排序分值：`weighted_cost_db + weighted_phase_cost_deg / PHASE_SCORE_DEG_PER_DB`
    /// （越低越好；与设计器单点 lane 得分的幅度+相位/5 口径一致，仅候选比较，不是门槛/Dirac 认证）。
    pub weighted_total_score: f64,
    /// 参考位群延迟均值（ms，逐座位 total response 全部卫星输入，含 plant 传播；仅披露）。
    pub reference_mean_group_delay_ms: f64,
    /// 参考位群延迟最大值（ms）。
    pub reference_max_group_delay_ms: f64,
    /// 非参考位按内部归一化权重加权平均的群延迟均值（ms）。
    pub other_weighted_average_mean_group_delay_ms: f64,
    /// 非参考位按内部归一化权重加权平均的群延迟最大值（ms）。
    pub other_weighted_average_max_group_delay_ms: f64,
    /// 最差非参考位群延迟均值（ms）及其位置下标。
    pub worst_other_mean_group_delay_ms: f64,
    pub worst_other_mean_group_delay_position: usize,
    /// 最差非参考位群延迟最大值（ms）及其位置下标。
    pub worst_other_max_group_delay_ms: f64,
    pub worst_other_max_group_delay_position: usize,
}

/// 评估一份总响应的多座位折中（显式逐输入目标）；要求至少两个座位，单座位请走单点指标。
/// 折中代价公式、权重含义与逐座位指标口径与 [`evaluate_multipoint_compromise`] 完全一致，
/// 仅目标由调用方逐输入给出（例如按 HF lane / sub lane 分组目标）。`input_targets` 必须为
/// `[n_inputs][cfg.bins()]` 且全为有限复数值，否则 `Err`。
pub fn evaluate_multipoint_compromise_with_input_targets(
    cfg: &DualRateConfig,
    plants: &PlantSet,
    total: &TotalResponse,
    input_targets: &[Vec<Cx>],
    band_hz: (f64, f64),
    emphasis: &CompromiseEmphasis,
) -> Result<MultipointCompromiseReport> {
    emphasis.validate()?;
    ensure!(plants.n_positions() >= 2, "多点折中至少需要两个座位");
    let positions =
        evaluate_positions_band_with_input_targets(cfg, plants, total, input_targets, band_hz)?;
    ensure!(
        positions.iter().all(|p| {
            p.magnitude_mean_abs_dev_db.is_finite()
                && p.magnitude_max_abs_dev_db.is_finite()
                && p.magnitude_mean_signed_dev_db.is_finite()
                && p.phase_rms_err_deg.is_finite()
        }),
        "逐座位幅度/相位评价出现非有限值，不能用于折中排序"
    );
    let refp = reference_position(plants);
    let reference_error_db = positions[refp].magnitude_mean_abs_dev_db;
    let (mut other_weighted_sum, mut other_weight_sum) = (0.0f64, 0.0f64);
    let mut worst_other_error_db = f64::NEG_INFINITY;
    let mut worst_other_position = refp;
    let reference_phase_error_deg = positions[refp].phase_rms_err_deg;
    let mut other_phase_weighted_sum = 0.0f64;
    let mut worst_other_phase_error_deg = f64::NEG_INFINITY;
    let mut worst_other_phase_position = refp;
    let reference_mean_group_delay_ms = positions[refp].mean_group_delay_ms;
    let reference_max_group_delay_ms = positions[refp].max_group_delay_ms;
    let mut other_mean_group_delay_weighted_sum = 0.0f64;
    let mut other_max_group_delay_weighted_sum = 0.0f64;
    let mut worst_other_mean_group_delay_ms = f64::NEG_INFINITY;
    let mut worst_other_mean_group_delay_position = refp;
    let mut worst_other_max_group_delay_ms = f64::NEG_INFINITY;
    let mut worst_other_max_group_delay_position = refp;
    for p in &positions {
        if p.position_index == refp {
            continue;
        }
        // 非参考位内部重新归一化，避免其他位原始权重都很小或全0时改变显式策略的含义。
        other_weighted_sum += p.normalized_weight * p.magnitude_mean_abs_dev_db;
        other_weight_sum += p.normalized_weight;
        other_phase_weighted_sum += p.normalized_weight * p.phase_rms_err_deg;
        if p.magnitude_mean_abs_dev_db > worst_other_error_db {
            worst_other_error_db = p.magnitude_mean_abs_dev_db;
            worst_other_position = p.position_index;
        }
        if p.phase_rms_err_deg > worst_other_phase_error_deg {
            worst_other_phase_error_deg = p.phase_rms_err_deg;
            worst_other_phase_position = p.position_index;
        }
        other_mean_group_delay_weighted_sum += p.normalized_weight * p.mean_group_delay_ms;
        other_max_group_delay_weighted_sum += p.normalized_weight * p.max_group_delay_ms;
        if p.mean_group_delay_ms > worst_other_mean_group_delay_ms {
            worst_other_mean_group_delay_ms = p.mean_group_delay_ms;
            worst_other_mean_group_delay_position = p.position_index;
        }
        if p.max_group_delay_ms > worst_other_max_group_delay_ms {
            worst_other_max_group_delay_ms = p.max_group_delay_ms;
            worst_other_max_group_delay_position = p.position_index;
        }
    }
    ensure!(
        other_weight_sum > 0.0,
        "非参考座位权重归一化后为 0，无法汇总多点折中"
    );
    let other_weighted_average_error_db = other_weighted_sum / other_weight_sum;
    let weighted_cost_db = emphasis.reference * reference_error_db
        + emphasis.other_weighted_average * other_weighted_average_error_db
        + emphasis.worst_other * worst_other_error_db;
    ensure!(weighted_cost_db.is_finite(), "折中代价非有限");
    let other_weighted_average_phase_error_deg = other_phase_weighted_sum / other_weight_sum;
    let weighted_phase_cost_deg = emphasis.reference * reference_phase_error_deg
        + emphasis.other_weighted_average * other_weighted_average_phase_error_deg
        + emphasis.worst_other * worst_other_phase_error_deg;
    ensure!(weighted_phase_cost_deg.is_finite(), "相位折中代价非有限");
    let weighted_total_score = weighted_cost_db + weighted_phase_cost_deg / PHASE_SCORE_DEG_PER_DB;
    ensure!(weighted_total_score.is_finite(), "幅度+相位折中总分非有限");
    ensure!(
        reference_mean_group_delay_ms.is_finite()
            && reference_max_group_delay_ms.is_finite()
            && other_mean_group_delay_weighted_sum.is_finite()
            && other_max_group_delay_weighted_sum.is_finite()
            && worst_other_mean_group_delay_ms.is_finite()
            && worst_other_max_group_delay_ms.is_finite(),
        "逐座位群延迟汇总出现非有限值"
    );
    Ok(MultipointCompromiseReport {
        band_hz,
        reference_position: refp,
        emphasis: emphasis.clone(),
        positions,
        reference_error_db,
        other_weighted_average_error_db,
        worst_other_error_db,
        worst_other_position,
        worst_other_excess_over_reference_db: worst_other_error_db - reference_error_db,
        weighted_cost_db,
        reference_phase_error_deg,
        other_weighted_average_phase_error_deg,
        worst_other_phase_error_deg,
        worst_other_phase_position,
        weighted_phase_cost_deg,
        weighted_total_score,
        reference_mean_group_delay_ms,
        reference_max_group_delay_ms,
        other_weighted_average_mean_group_delay_ms: other_mean_group_delay_weighted_sum
            / other_weight_sum,
        other_weighted_average_max_group_delay_ms: other_max_group_delay_weighted_sum
            / other_weight_sum,
        worst_other_mean_group_delay_ms,
        worst_other_mean_group_delay_position,
        worst_other_max_group_delay_ms,
        worst_other_max_group_delay_position,
    })
}

/// 评估一份总响应的多座位折中；要求至少两个座位，单座位请走单点指标。
/// 目标为单一系统 `target`（经 `input_targets_with_lp` 推导逐输入目标），结果与
/// [`evaluate_multipoint_compromise_with_input_targets`] 在相同目标下逐字段一致。
pub fn evaluate_multipoint_compromise(
    cfg: &DualRateConfig,
    plants: &PlantSet,
    total: &TotalResponse,
    target: &TargetCurve,
    band_hz: (f64, f64),
    emphasis: &CompromiseEmphasis,
) -> Result<MultipointCompromiseReport> {
    emphasis.validate()?;
    ensure!(plants.n_positions() >= 2, "多点折中至少需要两个座位");
    let input_targets = input_targets_with_lp(plants, cfg, target, &total.c_lp);
    evaluate_multipoint_compromise_with_input_targets(
        cfg,
        plants,
        total,
        &input_targets,
        band_hz,
        emphasis,
    )
}

/// 被排序的解来自同候选标准联合基线还是后续交替块。
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CompromiseSolutionSource {
    StandardJointBaseline,
    RefinedBlocks,
}

impl CompromiseSolutionSource {
    fn order(self) -> u8 {
        match self {
            Self::StandardJointBaseline => 0,
            Self::RefinedBlocks => 1,
        }
    }
}

/// 一个候选解（每候选两解）的多点折中评价。
#[derive(Clone, Debug, Serialize)]
pub struct ScoredCompromiseSolution {
    pub candidate_index: usize,
    pub system_delay_samples: usize,
    pub hf_taps: usize,
    pub source: CompromiseSolutionSource,
    /// 原求解器统一目标值，仅作同候选追溯；不参与本模块的折中排序。
    pub solver_j_total: f64,
    pub compromise: MultipointCompromiseReport,
}

/// 所有有限候选解的折中排序；`best_index` 仅指向研究候选，不是 legacy 可用或可导出认证。
#[derive(Clone, Debug, Serialize)]
pub struct MultipointCompromiseRanking {
    pub band_hz: (f64, f64),
    pub emphasis: CompromiseEmphasis,
    pub solutions: Vec<ScoredCompromiseSolution>,
    pub best_index: Option<usize>,
}

impl MultipointCompromiseRanking {
    pub fn best(&self) -> Option<&ScoredCompromiseSolution> {
        self.best_index.and_then(|i| self.solutions.get(i))
    }
}

#[allow(clippy::too_many_arguments)]
fn score_solution(
    candidate_index: usize,
    candidate: &SystemBudgetCandidate,
    source: CompromiseSolutionSource,
    total: &TotalResponse,
    solver_j_total: f64,
    plants: &PlantSet,
    target: &TargetCurve,
    band_hz: (f64, f64),
    emphasis: &CompromiseEmphasis,
) -> Result<Option<ScoredCompromiseSolution>> {
    let compromise = evaluate_multipoint_compromise(
        &candidate.config,
        plants,
        total,
        target,
        band_hz,
        emphasis,
    )?;
    if !compromise.weighted_cost_db.is_finite() {
        return Ok(None);
    }
    Ok(Some(ScoredCompromiseSolution {
        candidate_index,
        system_delay_samples: candidate.system_delay_samples,
        hf_taps: candidate.hf_taps,
        source,
        solver_j_total,
        compromise,
    }))
}

/// 不改写原搜索结果，按显式折中权重对每个候选的基线与交替解排序。
///
/// 旧的 `eligible/choice` 是另一套保守硬门，本函数不读取也不伪造它们；结果只用于
/// 研究比较与向用户报告改善/代价，不能被当作已获生产导出、电预算或声学前振铃认证。
#[allow(clippy::too_many_arguments)]
pub fn rank_budget_candidates_by_compromise(
    plants: &PlantSet,
    outcome: &SystemBudgetSearchOutcome,
    target: &TargetCurve,
    band_hz: (f64, f64),
    emphasis: &CompromiseEmphasis,
) -> Result<MultipointCompromiseRanking> {
    emphasis.validate()?;
    ensure!(plants.n_positions() >= 2, "多点折中排序至少需要两个座位");
    let mut solutions = Vec::new();
    for (candidate_index, candidate) in outcome.candidates.iter().enumerate() {
        // 各候选的总响应是用对齐到自身共同目标延迟的目标曲线设计的；比较相位/复误差时
        // 必须使用同一对齐目标，不能拿调用方原始目标（可能已被改写为别的 D）硬套。
        let candidate_target = candidate_target_with_delay(target, candidate.config.target_delay);
        if let Some(sol) = score_solution(
            candidate_index,
            candidate,
            CompromiseSolutionSource::StandardJointBaseline,
            &candidate.baseline_solution.total,
            candidate.candidate_baseline_objective.j_total,
            plants,
            &candidate_target,
            band_hz,
            emphasis,
        )? {
            solutions.push(sol);
        }
        if let Some(sol) = score_solution(
            candidate_index,
            candidate,
            CompromiseSolutionSource::RefinedBlocks,
            &candidate.refined.total,
            candidate.refined.objective.j_total,
            plants,
            &candidate_target,
            band_hz,
            emphasis,
        )? {
            solutions.push(sol);
        }
    }
    let mut best_index: Option<usize> = None;
    for (i, sol) in solutions.iter().enumerate() {
        let replace = match best_index {
            None => true,
            Some(best) => {
                let b = &solutions[best];
                match sol
                    .compromise
                    .weighted_cost_db
                    .total_cmp(&b.compromise.weighted_cost_db)
                {
                    std::cmp::Ordering::Less => true,
                    std::cmp::Ordering::Greater => false,
                    std::cmp::Ordering::Equal => {
                        (sol.candidate_index, sol.source.order())
                            < (b.candidate_index, b.source.order())
                    }
                }
            }
        };
        if replace {
            best_index = Some(i);
        }
    }
    Ok(MultipointCompromiseRanking {
        band_hz,
        emphasis: emphasis.clone(),
        solutions,
        best_index,
    })
}

/// 由折中排序选出的同一候选真实 LF MIMO + HF FIR 滤波器组；不是 ABI 可导出或声学合格认证。
#[derive(Clone, Debug, Serialize)]
pub struct CompromiseHfFirArtifact {
    pub candidate_index: usize,
    pub system_delay_samples: usize,
    pub hf_taps: usize,
    pub source: CompromiseSolutionSource,
    /// LF MIMO FIR：\`lf_filters[输出扬声器][输入][tap]\`，来自同一个被选解。
    pub lf_taps: usize,
    pub lf_filters: Vec<Vec<Vec<f64>>>,
    /// 来自实际求解器解的 HF FIR 系数，不在评价器内重新拟合或合成。
    pub hf_fir: Vec<Vec<f64>>,
    pub compromise: MultipointCompromiseReport,
}

/// 将若干训练扰动 PlantSet 的全部座位追加到名义 PlantSet 后，返回同时覆盖名义座位与训练扰动
/// 座位的联合 PlantSet，用于让同一优化/守卫直接面对训练扰动而不是只优化名义座位。要求声学维度
/// （扬声器/输入/HF 扬声器/频点数/采样率）一致、频率网格逐点匹配、座位名非空、权重有限非负；
/// 追加座位权重限制为首位名义参考权重以内，确保原参考座位（索引0且权重最大）不被替换。该函数
/// 只构造训练集合；守卫、阈值、参考解析与最终稳健评估仍由调用方原有逻辑决定，非实测/通用保证。
pub fn augment_plants_with_training_perturbations(
    nominal: &PlantSet,
    training_perturbations: &[PlantSet],
) -> Result<PlantSet> {
    augment_plants_with_training_perturbations_and_weight_scale(
        nominal,
        training_perturbations,
        1.0,
    )
}

/// 与 `augment_plants_with_training_perturbations` 相同，但把每个追加训练扰动座位的权重乘以
/// `perturbation_weight_scale`（有限非负；1.0 与旧接口逐值一致，0 保留座位但权重为 0）再限制在
/// 名义参考权重以内。用于在加入多组训练扰动时保持名义座位的权重主导、避免扰动副本凭数量压过名义
/// 座位；仍只构造训练集合，不改守卫、阈值或最终稳健评估，非实测/通用保证。
pub fn augment_plants_with_training_perturbations_and_weight_scale(
    nominal: &PlantSet,
    training_perturbations: &[PlantSet],
    perturbation_weight_scale: f64,
) -> Result<PlantSet> {
    ensure!(
        perturbation_weight_scale.is_finite() && perturbation_weight_scale >= 0.0,
        "训练扰动座位权重缩放必须为有限非负数"
    );
    ensure!(
        !nominal.positions.is_empty(),
        "名义 PlantSet 至少需要一个座位"
    );
    ensure!(
        !training_perturbations.is_empty(),
        "训练扰动 PlantSet 至少需要一个"
    );
    let reference_weight = nominal.positions[0].weight;
    ensure!(
        reference_weight.is_finite()
            && reference_weight >= 0.0
            && nominal.positions.iter().all(|position| {
                position.weight.is_finite()
                    && position.weight >= 0.0
                    && position.weight <= reference_weight
            }),
        "名义参考座位(索引0)权重必须有限非负且不小于其他名义座位"
    );
    let mut augmented = nominal.clone();
    for (set_index, perturbed) in training_perturbations.iter().enumerate() {
        ensure!(
            perturbed.n_speakers == nominal.n_speakers
                && perturbed.n_inputs == nominal.n_inputs
                && perturbed.n_hf_speakers == nominal.n_hf_speakers,
            "训练扰动 PlantSet 扬声器/输入/HF 数量必须与名义一致"
        );
        ensure!(
            perturbed.fs.is_finite() && (perturbed.fs - nominal.fs).abs() <= 1e-9,
            "训练扰动采样率必须与名义一致"
        );
        ensure!(
            perturbed.freqs.len() == nominal.freqs.len()
                && perturbed
                    .freqs
                    .iter()
                    .zip(&nominal.freqs)
                    .all(|(left, right)| {
                        left.is_finite()
                            && right.is_finite()
                            && (left - right).abs() <= 1e-9 * (1.0 + left.abs().max(right.abs()))
                    }),
            "训练扰动频率网格必须与名义一致"
        );
        ensure!(
            perturbed.n_positions() == nominal.n_positions(),
            "训练扰动座位数必须与名义一致"
        );
        for (position_index, position) in perturbed.positions.iter().enumerate() {
            ensure!(!position.name.trim().is_empty(), "训练扰动座位名不能为空");
            ensure!(
                position.weight.is_finite() && position.weight >= 0.0,
                "训练扰动座位权重必须有限非负"
            );
            ensure!(
                position.h.len() == nominal.n_speakers
                    && position
                        .h
                        .iter()
                        .all(|response| response.len() == nominal.freqs.len()),
                "训练扰动座位响应维度与名义不一致"
            );
            let mut appended = position.clone();
            appended.name = format!(
                "{}__training_perturbation_{}_{}",
                position.name,
                set_index + 1,
                position_index + 1
            );
            appended.weight = (position.weight * perturbation_weight_scale).min(reference_weight);
            augmented.positions.push(appended);
        }
    }
    Ok(augmented)
}

/// 返回应用了显式座位权重的测量集合副本；校验规则与求解入口一致（参考位索引0不能被悄悄替换）。
/// 默认 `None` 返回原集合副本。报告、搜索和折中排序应共用这一份有效权重，避免各算各的。
pub fn plants_with_position_weights(
    plants: &PlantSet,
    position_weights: Option<&[f64]>,
) -> Result<PlantSet> {
    let mut effective = plants.clone();
    if let Some(ws) = position_weights {
        ensure!(
            ws.len() == effective.positions.len(),
            "座位权重数量 {} 与测量位置数 {} 不一致",
            ws.len(),
            effective.positions.len()
        );
        ensure!(
            ws.iter().all(|w| w.is_finite() && *w >= 0.0) && ws.iter().any(|w| *w > 0.0),
            "座位权重必须有限非负且至少一项 > 0"
        );
        ensure!(
            ws.first()
                .is_some_and(|w| ws.iter().all(|other| w >= other)),
            "参考位(索引0)权重必须不小于其他座位；不能借改权重悄悄更换参考位"
        );
        for (position, weight) in effective.positions.iter_mut().zip(ws) {
            position.weight = *weight;
        }
    }
    Ok(effective)
}

/// 稳定的一次调用入口：可选覆盖座位权重与逐位置幅度保护权重，实际运行现有预算搜索，
/// 再按显式折中代价返回被选真实 HF FIR 及完整搜索记录。旧门资格不改写、不等于可导出。
///
/// 提供 `position_weights` 时必须有限非负、总和>0，且参考位(索引0)权重要不小于其他座位，
/// 防止无意把参考位换成别的座位；要改变参考位应先重建测量集合。返回搜索记录供审计。
#[allow(clippy::too_many_arguments)]
pub fn solve_multipoint_compromise_hf_fir(
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    plants: &PlantSet,
    weights: &Weights,
    joint: &JointOptions,
    hf: &SystemHfOptions,
    budget: &SystemBudgetSearchOptions,
    position_weights: Option<&[f64]>,
    log_abs_weight: Option<f64>,
    band_hz: (f64, f64),
    emphasis: &CompromiseEmphasis,
) -> Result<(SystemBudgetSearchOutcome, Option<CompromiseHfFirArtifact>)> {
    let effective_plants = plants_with_position_weights(plants, position_weights)?;
    let mut effective_hf = hf.clone();
    if let Some(weight) = log_abs_weight {
        ensure!(
            weight.is_finite() && weight >= 0.0,
            "逐位置幅度保护权重必须有限非负"
        );
        effective_hf.log_abs_weight = weight;
    }
    let search = search_system_budget(
        &effective_plants,
        cfg,
        xover,
        target,
        weights,
        joint,
        &effective_hf,
        budget,
    )?;
    let artifact = select_compromise_hf_fir(&effective_plants, &search, target, band_hz, emphasis)?;
    Ok((search, artifact))
}

/// 从真实重算轮中选最终产物。声学守卫只在相对基线的三项不回归时允许换轮，且从不把
/// 缺失/非有限的声学审计当成通过；基线自身总是候选但必须具有有限指标。
fn select_robust_round(
    policy: RobustRoundSelection,
    costs: &[f64],
    audits: &[Option<&AcousticCompromiseAudit>],
) -> Result<usize> {
    ensure!(
        !costs.is_empty() && costs.len() == audits.len(),
        "稳健选轮需要至少一轮且代价/审计数量一致"
    );
    ensure!(costs[0].is_finite(), "稳健基线折中代价非有限");
    match policy {
        RobustRoundSelection::LowestFixedBaselineWeightedCost => costs
            .iter()
            .enumerate()
            .filter(|(_, cost)| cost.is_finite())
            .min_by(|(ia, a), (ib, b)| a.total_cmp(b).then_with(|| ia.cmp(ib)))
            .map(|(i, _)| i)
            .ok_or_else(|| anyhow::anyhow!("稳健多点没有有限折中代价的可选轮")),
        RobustRoundSelection::AcousticNonRegressionThenLowestCost => {
            let baseline = audits[0]
                .ok_or_else(|| anyhow::anyhow!("声学非回归守卫要求基线轮具有实际审计报告"))?;
            ensure!(
                baseline.worst_pre_peak_db.is_finite() && baseline.worst_pre_energy_db.is_finite(),
                "声学守卫的基线最差峰前指标非有限"
            );
            let mut best: Option<(usize, f64)> = Some((0, costs[0]));
            for (index, (&cost, audit)) in costs.iter().zip(audits).enumerate().skip(1) {
                let Some(audit) = audit else {
                    continue;
                };
                if !cost.is_finite()
                    || !audit.worst_pre_peak_db.is_finite()
                    || !audit.worst_pre_energy_db.is_finite()
                {
                    continue;
                }
                let cost_ok = cost <= costs[0] + 1e-12;
                let peak_ok = audit.worst_pre_peak_db <= baseline.worst_pre_peak_db + 1e-12;
                let energy_ok = audit.worst_pre_energy_db <= baseline.worst_pre_energy_db + 1e-12;
                if cost_ok && peak_ok && energy_ok {
                    let replace = match best {
                        None => true,
                        Some((_, best_cost)) => cost < best_cost - 1e-12,
                    };
                    if replace {
                        best = Some((index, cost));
                    }
                }
            }
            best.map(|(i, _)| i)
                .ok_or_else(|| anyhow::anyhow!("声学非回归守卫没有可选轮"))
        }
    }
}

type SeatFeedback<'a> = dyn FnMut(
        &[f64],
        usize,
        &CompromiseHfFirArtifact,
        f64,
    ) -> Result<(Vec<f64>, bool, Option<AcousticCompromiseAudit>)>
    + 'a;

/// 重加权公共驱动：每轮真实重求解、固定基线评价，反馈闭包只决定下一轮权重和可选审计。
#[allow(clippy::too_many_arguments)]
fn solve_reweighted_with_feedback(
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    plants: &PlantSet,
    weights: &Weights,
    joint: &JointOptions,
    hf: &SystemHfOptions,
    budget: &SystemBudgetSearchOptions,
    position_weights: Option<&[f64]>,
    band_hz: (f64, f64),
    emphasis: &CompromiseEmphasis,
    robust: &RobustSeatReweightOptions,
    selection_policy: RobustRoundSelection,
    feedback: &mut SeatFeedback<'_>,
) -> Result<RobustSeatCompromise> {
    robust.validate()?;
    emphasis.validate()?;
    let evaluation_plants = plants_with_position_weights(plants, position_weights)?;
    ensure!(
        evaluation_plants.n_positions() >= 2,
        "稳健多点重加权至少需要两个座位"
    );
    let base_weights: Vec<f64> = evaluation_plants
        .positions
        .iter()
        .map(|p| p.weight)
        .collect();
    ensure!(
        base_weights.first().is_some_and(|r| *r > 0.0),
        "稳健多点重加权的参考位权重要求 > 0"
    );
    let mut training_weights = base_weights.clone();
    let mut artifacts: Vec<CompromiseHfFirArtifact> = Vec::new();
    let mut rounds: Vec<RobustCompromiseRound> = Vec::new();
    for round in 0..robust.max_rounds {
        let training_plants = plants_with_position_weights(plants, Some(&training_weights))?;
        let search = search_system_budget(
            &training_plants,
            cfg,
            xover,
            target,
            weights,
            joint,
            hf,
            budget,
        )?;
        let Some(artifact) =
            select_compromise_hf_fir(&evaluation_plants, &search, target, band_hz, emphasis)?
        else {
            bail!("稳健多点第 {round} 轮没有任何具有限折中代价的真实候选，拒绝返回半成品");
        };
        let reference_position = artifact.compromise.reference_position;
        let (next_weights, changed_from_base, acoustic_audit) = feedback(
            &base_weights,
            reference_position,
            &artifact,
            robust.focus_per_db,
        )?;
        ensure!(
            next_weights.len() == base_weights.len()
                && next_weights.iter().all(|w| w.is_finite() && *w >= 0.0),
            "重加权反馈必须返回与原座位数相同的有限非负权重"
        );
        let training_changed = next_weights
            .iter()
            .zip(&training_weights)
            .any(|(a, b)| (a - b).abs() > 1e-12);
        rounds.push(RobustCompromiseRound {
            round,
            training_position_weights: training_weights.clone(),
            candidate_index: artifact.candidate_index,
            system_delay_samples: artifact.system_delay_samples,
            hf_taps: artifact.hf_taps,
            source: artifact.source,
            compromise: artifact.compromise.clone(),
            acoustic_audit,
        });
        artifacts.push(artifact);
        if !changed_from_base || !training_changed {
            break;
        }
        training_weights = next_weights;
    }
    let costs: Vec<f64> = artifacts
        .iter()
        .map(|a| a.compromise.weighted_cost_db)
        .collect();
    let audits: Vec<Option<&AcousticCompromiseAudit>> =
        rounds.iter().map(|r| r.acoustic_audit.as_ref()).collect();
    let selected_round = select_robust_round(selection_policy, &costs, &audits)?;
    let artifact = artifacts[selected_round].clone();
    Ok(RobustSeatCompromise {
        options: robust.clone(),
        selection_policy,
        rounds,
        selected_round,
        artifact,
    })
}

/// 由每座真实声学时域审计构造风险信号，再严格在非参考位间重分配权重。
/// 每座风险取“峰前瞬时超出其内部参考线的 dB 余量”与“峰前能量超出其参考线的余量”
/// 两者较大值（越接近 0/越正越危险）；两种量都相对各自内部线归一成裕度，避免数值较小的
/// 瞬时 dB 永远被能量 dB 掩盖。该风险只决定下一轮训练权重，不改变固定基线选择指标。
fn reweight_from_acoustic_audit(
    base_weights: &[f64],
    reference_position: usize,
    audit: &AcousticCompromiseAudit,
    focus_per_db: f64,
) -> Result<(Vec<f64>, bool)> {
    ensure!(
        audit.limit_pre_peak_db.is_finite() && audit.limit_pre_energy_db.is_finite(),
        "声学反馈参考线必须有限"
    );
    let mut risks_db = vec![f64::NAN; base_weights.len()];
    for report in &audit.positions {
        ensure!(
            report.reference_position < base_weights.len(),
            "声学审计座位索引越界"
        );
        ensure!(
            risks_db[report.reference_position].is_nan(),
            "声学审计存在重复座位索引"
        );
        let peak_excess = report.max_pre_peak_db - audit.limit_pre_peak_db;
        let energy_excess = report.max_pre_energy_db - audit.limit_pre_energy_db;
        ensure!(
            peak_excess.is_finite() && energy_excess.is_finite(),
            "声学审计逐座风险非有限"
        );
        risks_db[report.reference_position] = peak_excess.max(energy_excess);
    }
    ensure!(
        risks_db.iter().all(|r| r.is_finite()),
        "声学审计未覆盖全部座位"
    );
    redistribute_other_weights_from_signal(
        base_weights,
        reference_position,
        &risks_db,
        focus_per_db,
    )
}

/// 频率幅度偏差驱动的自适应重加权；每轮实际重算 LF/HF，风险指标为固定基线折中代价。
///
/// 与只在已有候选上重排不同：每轮的有效 PlantSet 权重改变，求解器实际重算；
/// 非参考位训练权重最多增到参考位权重，参考位不降权，原本为 0 的排除项不重新启用。
/// 每轮产物统一在调用方原始有效权重下评估并按显式折中代价选最佳。仍是合成/研究 API，
/// 不修改生产默认、旧质量门或宣称 Dirac/实测合格。
#[allow(clippy::too_many_arguments)]
pub fn solve_adaptively_reweighted_compromise_hf_fir(
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    plants: &PlantSet,
    weights: &Weights,
    joint: &JointOptions,
    hf: &SystemHfOptions,
    budget: &SystemBudgetSearchOptions,
    position_weights: Option<&[f64]>,
    band_hz: (f64, f64),
    emphasis: &CompromiseEmphasis,
    robust: &RobustSeatReweightOptions,
) -> Result<RobustSeatCompromise> {
    let mut feedback = |base_weights: &[f64],
                        reference_position: usize,
                        artifact: &CompromiseHfFirArtifact,
                        focus_per_db: f64| {
        let mut errors_db = vec![f64::NAN; base_weights.len()];
        for position in &artifact.compromise.positions {
            if let Some(slot) = errors_db.get_mut(position.position_index) {
                *slot = position.magnitude_mean_abs_dev_db;
            }
        }
        let (next, changed) = reweight_from_position_errors(
            base_weights,
            reference_position,
            &errors_db,
            focus_per_db,
        )?;
        Ok((next, changed, None))
    };
    solve_reweighted_with_feedback(
        cfg,
        xover,
        target,
        plants,
        weights,
        joint,
        hf,
        budget,
        position_weights,
        band_hz,
        emphasis,
        robust,
        RobustRoundSelection::LowestFixedBaselineWeightedCost,
        &mut feedback,
    )
}

/// 声学风险驱动的自适应重加权研究入口：每轮重算 FIR 后实际合成时域链，逐座核对
/// 峰前瞬时/能量并保存完整审计，再把两种指标相对各自内部参考线的较差裕度作为风险信号，
/// 在不改变参考位原始权重及非参考位总权重的前提下，把下一轮训练注意力倾斜到风险更大的次座。
///
/// 这是实际“决策变量重算→声学测量→反馈训练”的闭环，不是只给频率结果贴风险标签，
/// 也不是对时域波形直接求导的连续惩罚。选轮采用相对非回归守卫：相对基线，固定基线
/// 频率折中代价、全局最差峰前瞬时和全局最差峰前能量三项都不得变差，再在其中取代价最低。
/// 这是内部相对守卫，不是用户声学门槛或绝对合格证；即使全不回归仍不代表 Dirac/真实多点合格。
#[allow(clippy::too_many_arguments)]
pub fn solve_acoustically_guided_reweighted_compromise_hf_fir(
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    plants: &PlantSet,
    weights: &Weights,
    joint: &JointOptions,
    hf: &SystemHfOptions,
    budget: &SystemBudgetSearchOptions,
    position_weights: Option<&[f64]>,
    band_hz: (f64, f64),
    emphasis: &CompromiseEmphasis,
    robust: &RobustSeatReweightOptions,
    acoustic_options: &crate::selected_plan_time_domain::AcousticReferenceCheckOptions,
) -> Result<RobustSeatCompromise> {
    let mut feedback = |base_weights: &[f64],
                        reference_position: usize,
                        artifact: &CompromiseHfFirArtifact,
                        focus_per_db: f64| {
        let audit =
            audit_compromise_hf_fir_acoustically(cfg, xover, plants, artifact, acoustic_options)?;
        let (next, changed) =
            reweight_from_acoustic_audit(base_weights, reference_position, &audit, focus_per_db)?;
        Ok((next, changed, Some(audit)))
    };
    solve_reweighted_with_feedback(
        cfg,
        xover,
        target,
        plants,
        weights,
        joint,
        hf,
        budget,
        position_weights,
        band_hz,
        emphasis,
        robust,
        RobustRoundSelection::AcousticNonRegressionThenLowestCost,
        &mut feedback,
    )
}

/// 一次调用完成真实加权折中搜索并只返回经**全部座位**合成声学预响应安全筛选的产物。
///
/// 与先搜索再手工筛选等价，但调用者无法忘记安全检查；使用同一有效座位权重、搜索记录和
/// 合成plant。内部参考线来自 `acoustic_options`，仅合成研究约束，不是真实房间/Dirac/生产认证。
/// 若所有真实候选都未通过声学参考线返回 `Ok((search, None))`，不返回危险半成品。
#[allow(clippy::too_many_arguments)]
pub fn solve_acoustic_safe_compromise_hf_fir(
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    plants: &PlantSet,
    weights: &Weights,
    joint: &JointOptions,
    hf: &SystemHfOptions,
    budget: &SystemBudgetSearchOptions,
    position_weights: Option<&[f64]>,
    log_abs_weight: Option<f64>,
    band_hz: (f64, f64),
    emphasis: &CompromiseEmphasis,
    acoustic_options: &crate::selected_plan_time_domain::AcousticReferenceCheckOptions,
) -> Result<(SystemBudgetSearchOutcome, Option<AcousticSafeCompromise>)> {
    let effective_plants = plants_with_position_weights(plants, position_weights)?;
    let (search, _) = solve_multipoint_compromise_hf_fir(
        cfg,
        xover,
        target,
        &effective_plants,
        weights,
        joint,
        hf,
        budget,
        None,
        log_abs_weight,
        band_hz,
        emphasis,
    )?;
    let safe = select_acoustic_safe_compromise_hf_fir(
        &effective_plants,
        xover,
        &search,
        target,
        acoustic_options,
        band_hz,
        emphasis,
    )?;
    Ok((search, safe))
}

/// 带合成声学逐座预响应安全筛选的折中产物。
#[derive(Clone, Debug, Serialize)]
pub struct AcousticSafeCompromise {
    pub artifact: CompromiseHfFirArtifact,
    pub acoustic_by_position: Vec<crate::selected_plan_time_domain::AcousticReferenceReport>,
}

/// 按显式折中代价从低到高检查真实候选，返回首个在**每个座位**都满足调用方内部峰前幅度/能量参考线的解。
/// 用既有合成声学时域模型作为候选约束，不修改训练或旧生产门；全不过返回None（绝不把失败声学当安全）。
#[allow(clippy::too_many_arguments)]
pub fn select_acoustic_safe_compromise_hf_fir(
    plants: &PlantSet,
    xover: &Crossover,
    search: &SystemBudgetSearchOutcome,
    target: &TargetCurve,
    options: &crate::selected_plan_time_domain::AcousticReferenceCheckOptions,
    band_hz: (f64, f64),
    emphasis: &CompromiseEmphasis,
) -> Result<Option<AcousticSafeCompromise>> {
    let ranking = rank_budget_candidates_by_compromise(plants, search, target, band_hz, emphasis)?;
    let mut ordered: Vec<&ScoredCompromiseSolution> = ranking.solutions.iter().collect();
    ordered.sort_by(|a, b| {
        a.compromise
            .weighted_cost_db
            .total_cmp(&b.compromise.weighted_cost_db)
            .then_with(|| {
                (a.candidate_index, a.source.order()).cmp(&(b.candidate_index, b.source.order()))
            })
    });
    for scored in ordered {
        let Some(candidate) = search.candidates.get(scored.candidate_index) else {
            continue;
        };
        let (lf, hf) = match scored.source {
            CompromiseSolutionSource::StandardJointBaseline => (
                &candidate.baseline_solution.lf,
                &candidate.baseline_solution.hf,
            ),
            CompromiseSolutionSource::RefinedBlocks => {
                (&candidate.refined.lf, &candidate.refined.hf)
            }
        };
        // 该验证对超线/仿真错误返回 Err；筛选语义是“未证明安全就跳过”，
        // 不让不合格候选阻断后续更安全的真实候选，全部失败则返回 Ok(None)。
        let Ok(acoustic) =
            crate::selected_plan_time_domain::verify_selected_plan_acoustic_positions(
                plants,
                &candidate.config,
                xover,
                lf,
                hf,
                options,
            )
        else {
            continue;
        };
        let safe = acoustic.iter().all(|r| {
            r.max_pre_peak_db <= r.limit_pre_peak_db && r.max_pre_energy_db <= r.limit_pre_energy_db
        });
        if safe {
            return Ok(Some(AcousticSafeCompromise {
                artifact: CompromiseHfFirArtifact {
                    candidate_index: scored.candidate_index,
                    system_delay_samples: scored.system_delay_samples,
                    hf_taps: scored.hf_taps,
                    source: scored.source,
                    lf_taps: lf.taps,
                    lf_filters: lf.filters.clone(),
                    hf_fir: hf.fir.clone(),
                    compromise: scored.compromise.clone(),
                },
                acoustic_by_position: acoustic,
            }));
        }
    }
    Ok(None)
}

/// 某一精化迭代上限下真实求解并通过逐座声学筛选的结果摘要。
#[derive(Clone, Debug, Serialize)]
pub struct AcousticIterationTrial {
    pub max_iterations: usize,
    pub passed_all_positions: bool,
    pub selected_iterations: Option<usize>,
    pub selected_candidate: Option<usize>,
    pub selected_source: Option<CompromiseSolutionSource>,
    pub weighted_cost_db: Option<f64>,
    /// 五个参考座各自最差输入中的全局最差峰前能量/瞬时幅度，单位 dB；仅合成验证。
    pub worst_pre_energy_db: Option<f64>,
    pub worst_pre_peak_db: Option<f64>,
}

/// 显式迭代上限候选组的真实筛选结果；只保留通过全座声学核验者中折中代价最低的完整产物。
#[derive(Clone, Debug, Serialize)]
pub struct AcousticIterationSweep {
    pub trials: Vec<AcousticIterationTrial>,
    pub safe_trials: usize,
    pub best_iterations: Option<usize>,
    pub best: Option<AcousticSafeCompromise>,
}

impl AcousticIterationSweep {
    /// 返回同时未被其它通过组在折中代价与最差声学余量上双双支配的迭代上限。
    /// 代价越低、最差峰前能量越低（越负，峰前能量余量越大）越好；不引入新阈值或加权，仅暴露真实多目标取舍。
    pub fn pareto_efficient_iterations(&self) -> Vec<usize> {
        let feasible: Vec<_> = self
            .trials
            .iter()
            .filter_map(|t| match (t.weighted_cost_db, t.worst_pre_energy_db) {
                (Some(cost), Some(energy)) if cost.is_finite() && energy.is_finite() => {
                    Some((t.max_iterations, cost, energy))
                }
                _ => None,
            })
            .collect();
        feasible
            .iter()
            .filter(|(iter, cost, energy)| {
                !feasible
                    .iter()
                    .any(|(other_iter, other_cost, other_energy)| {
                        other_iter != iter
                            && *other_cost <= *cost
                            && *other_energy <= *energy
                            && (*other_cost < *cost || *other_energy < *energy)
                    })
            })
            .map(|(iter, _, _)| *iter)
            .collect()
    }
}

/// 在多个**求解器迭代上限**上实际重算滤波组，逐组做逐座合成声学时域核验，再按同一显式折中代价选最优。
///
/// 迭代上限不是延迟档，也不保证越少越安全；调用方必须给出至少一个正整数且不能重复。
/// 每组的求解错误正常返回；被声学参考线拒绝的组如实记录为未通过。调用方可另给 `minimum_energy_margin_db`
/// 要求距内部参考线的额外余量（非负显式策略，不写死）；达标者中仍按折中代价最低选，未达标安全组仍列入trial。所有组不达标best为None。
/// 仅研究/后续约束探索，不修改生产默认，也不认证真实房间或Dirac。
#[allow(clippy::too_many_arguments)]
pub fn solve_acoustic_safe_iteration_frontier(
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    plants: &PlantSet,
    weights: &Weights,
    joint: &JointOptions,
    hf: &SystemHfOptions,
    budget: &SystemBudgetSearchOptions,
    position_weights: Option<&[f64]>,
    log_abs_weight: Option<f64>,
    band_hz: (f64, f64),
    emphasis: &CompromiseEmphasis,
    acoustic_options: &crate::selected_plan_time_domain::AcousticReferenceCheckOptions,
    iteration_limits: &[usize],
    minimum_energy_margin_db: Option<f64>,
) -> Result<AcousticIterationSweep> {
    ensure!(!iteration_limits.is_empty(), "迭代上限列表不能为空");
    if let Some(margin) = minimum_energy_margin_db {
        ensure!(
            margin.is_finite() && margin >= 0.0,
            "额外声学能量余量必须有限且非负"
        );
    }
    let mut seen = std::collections::BTreeSet::new();
    for &limit in iteration_limits {
        ensure!(limit > 0, "迭代上限必须 > 0");
        ensure!(seen.insert(limit), "迭代上限不能重复: {limit}");
    }
    let mut trials = Vec::with_capacity(iteration_limits.len());
    let mut best: Option<(f64, usize, AcousticSafeCompromise)> = None;
    for &limit in iteration_limits {
        let mut trial_hf = hf.clone();
        trial_hf.max_iterations = limit;
        let (_search, safe) = solve_acoustic_safe_compromise_hf_fir(
            cfg,
            xover,
            target,
            plants,
            weights,
            joint,
            &trial_hf,
            budget,
            position_weights,
            log_abs_weight,
            band_hz,
            emphasis,
            acoustic_options,
        )?;
        match safe {
            Some(safe) => {
                let cost = safe.artifact.compromise.weighted_cost_db;
                let worst_energy = safe
                    .acoustic_by_position
                    .iter()
                    .map(|x| x.max_pre_energy_db)
                    .fold(f64::NEG_INFINITY, f64::max);
                let worst_peak = safe
                    .acoustic_by_position
                    .iter()
                    .map(|x| x.max_pre_peak_db)
                    .fold(f64::NEG_INFINITY, f64::max);
                let actual_margin = safe
                    .acoustic_by_position
                    .iter()
                    .map(|x| x.limit_pre_energy_db - x.max_pre_energy_db)
                    .fold(f64::INFINITY, f64::min);
                let eligible =
                    minimum_energy_margin_db.is_none_or(|wanted| actual_margin >= wanted);
                trials.push(AcousticIterationTrial {
                    max_iterations: limit,
                    passed_all_positions: true,
                    selected_iterations: Some(limit),
                    selected_candidate: Some(safe.artifact.candidate_index),
                    selected_source: Some(safe.artifact.source),
                    weighted_cost_db: Some(cost),
                    worst_pre_energy_db: Some(worst_energy),
                    worst_pre_peak_db: Some(worst_peak),
                });
                if eligible
                    && best
                        .as_ref()
                        .is_none_or(|(best_cost, _, _)| cost < *best_cost)
                {
                    best = Some((cost, limit, safe));
                }
            }
            None => trials.push(AcousticIterationTrial {
                max_iterations: limit,
                passed_all_positions: false,
                selected_iterations: None,
                selected_candidate: None,
                selected_source: None,
                weighted_cost_db: None,
                worst_pre_energy_db: None,
                worst_pre_peak_db: None,
            }),
        }
    }
    let safe_trials = trials
        .iter()
        .filter(|trial| trial.passed_all_positions)
        .count();
    let (best_iterations, best) = match best {
        Some((_, limit, safe)) => (Some(limit), Some(safe)),
        None => (None, None),
    };
    Ok(AcousticIterationSweep {
        trials,
        safe_trials,
        best_iterations,
        best,
    })
}

/// 在同一预算搜索的所有真实基线/精化 HF FIR 中，按显式多点折中代价选出并返回系数。
///
/// 与旧内部硬门资格无关：即使旧门拒绝，也能为离线研究/后续验证带回实际滤波器。
/// 不修改搜索、不提升为可导出/生产；全部方案无有限评价时返回 `None`。
pub fn select_compromise_hf_fir(
    plants: &PlantSet,
    search: &SystemBudgetSearchOutcome,
    target: &TargetCurve,
    band_hz: (f64, f64),
    emphasis: &CompromiseEmphasis,
) -> Result<Option<CompromiseHfFirArtifact>> {
    let ranking = rank_budget_candidates_by_compromise(plants, search, target, band_hz, emphasis)?;
    let Some(best) = ranking.best() else {
        return Ok(None);
    };
    let candidate = search
        .candidates
        .get(best.candidate_index)
        .ok_or_else(|| anyhow::anyhow!("折中最佳解引用越界候选 {}", best.candidate_index))?;
    let (lf, hf) = match best.source {
        CompromiseSolutionSource::StandardJointBaseline => (
            &candidate.baseline_solution.lf,
            &candidate.baseline_solution.hf,
        ),
        CompromiseSolutionSource::RefinedBlocks => (&candidate.refined.lf, &candidate.refined.hf),
    };
    Ok(Some(CompromiseHfFirArtifact {
        candidate_index: best.candidate_index,
        system_delay_samples: best.system_delay_samples,
        hf_taps: best.hf_taps,
        source: best.source,
        lf_taps: lf.taps,
        lf_filters: lf.filters.clone(),
        hf_fir: hf.fir.clone(),
        compromise: best.compromise.clone(),
    }))
}

/// 完整折中产物的逐座位声学时域审计；供展示真实风险，不是合格证或实测结论。
#[derive(Clone, Debug, Serialize)]
pub struct AcousticCompromiseAudit {
    pub pre_window_samples: usize,
    pub limit_pre_peak_db: f64,
    pub limit_pre_energy_db: f64,
    pub worst_pre_peak_db: f64,
    pub worst_pre_peak_positions: Vec<usize>,
    pub worst_pre_energy_db: f64,
    pub worst_pre_energy_positions: Vec<usize>,
    /// 内部参考上限减去全局最差峰前能量；负值表示至少一座超内部线。
    pub energy_margin_db: f64,
    /// 内部参考上限减去全局最差峰前峰值；负值表示至少一座超内部线。
    pub peak_margin_db: f64,
    pub all_positions_within_internal_limits: bool,
    pub positions: Vec<crate::selected_plan_time_domain::AcousticReferenceReport>,
}

/// 对一份完整折中 FIR 产物逐座位实跑合成时域链，返回真实峰前幅度/能量而不是只检查是否过线。
///
/// 与早停式资格核对不同，本函数保留每个座位的实际指标，超内部参考线也返回完整报告，
/// 供显式报告风险与后续训练反馈；只有结构/对齐/仿真失败才报错。阈值仍仅项目内部参考，
/// 不是 Dirac 标准、真实多点或生产认证。
pub fn audit_compromise_hf_fir_acoustically(
    cfg: &DualRateConfig,
    xover: &Crossover,
    plants: &PlantSet,
    artifact: &CompromiseHfFirArtifact,
    options: &crate::selected_plan_time_domain::AcousticReferenceCheckOptions,
) -> Result<AcousticCompromiseAudit> {
    ensure!(
        options.max_pre_peak_db.is_finite() && options.max_pre_energy_db.is_finite(),
        "声学审计内部参考阈值必须有限"
    );
    let mut candidate_cfg = cfg.clone();
    candidate_cfg.target_delay = artifact.system_delay_samples;
    candidate_cfg.hf_taps = artifact.hf_taps;
    candidate_cfg.validate()?;
    ensure!(
        artifact.lf_taps > 0 && artifact.lf_filters.len() == plants.n_speakers,
        "折中产物 LF taps/输出路数与测量集合不一致"
    );
    ensure!(
        artifact.hf_fir.len() == plants.n_hf_speakers && artifact.hf_taps > 0,
        "折中产物 HF FIR 路数/抽头数与测量集合不一致"
    );
    let lf = crate::model::LfSolution {
        taps: artifact.lf_taps,
        filters: artifact.lf_filters.clone(),
    };
    let hf = crate::model::HfSolution {
        mode: crate::model::HfMode::Fir,
        phase: crate::model::PhaseMode::Mixed,
        fir: artifact.hf_fir.clone(),
        peq: Vec::new(),
    };
    // 仅求仿真事实时用有限最大值关闭早停，不会因内部 −40 dB 参考线提前 Err
    // 而丢失其它座位；报告最后恢复调用方阈值并按真实指标判定是否越线。
    let mut measurement_options = options.clone();
    measurement_options.max_pre_peak_db = f64::MAX;
    measurement_options.max_pre_energy_db = f64::MAX;
    let mut reports = crate::selected_plan_time_domain::verify_selected_plan_acoustic_positions(
        plants,
        &candidate_cfg,
        xover,
        &lf,
        &hf,
        &measurement_options,
    )?;
    let mut worst_pre_peak_db = f64::NEG_INFINITY;
    let mut worst_pre_energy_db = f64::NEG_INFINITY;
    let mut worst_pre_peak_positions = Vec::new();
    let mut worst_pre_energy_positions = Vec::new();
    for report in &mut reports {
        report.limit_pre_peak_db = options.max_pre_peak_db;
        report.limit_pre_energy_db = options.max_pre_energy_db;
    }
    for report in &reports {
        let peak = report.max_pre_peak_db;
        let energy = report.max_pre_energy_db;
        ensure!(
            peak.is_finite() && energy.is_finite(),
            "声学时域核对返回非有限指标"
        );
        if peak > worst_pre_peak_db + 1e-12 {
            worst_pre_peak_db = peak;
            worst_pre_peak_positions.clear();
            worst_pre_peak_positions.push(report.reference_position);
        } else if (peak - worst_pre_peak_db).abs() <= 1e-12 {
            worst_pre_peak_positions.push(report.reference_position);
        }
        if energy > worst_pre_energy_db + 1e-12 {
            worst_pre_energy_db = energy;
            worst_pre_energy_positions.clear();
            worst_pre_energy_positions.push(report.reference_position);
        } else if (energy - worst_pre_energy_db).abs() <= 1e-12 {
            worst_pre_energy_positions.push(report.reference_position);
        }
    }
    let all_positions_within_internal_limits = !reports.is_empty()
        && reports.iter().all(|report| {
            report.max_pre_peak_db <= options.max_pre_peak_db
                && report.max_pre_energy_db <= options.max_pre_energy_db
        });
    Ok(AcousticCompromiseAudit {
        pre_window_samples: options.pre_window_samples,
        limit_pre_peak_db: options.max_pre_peak_db,
        limit_pre_energy_db: options.max_pre_energy_db,
        worst_pre_peak_db,
        worst_pre_peak_positions,
        worst_pre_energy_db,
        worst_pre_energy_positions,
        energy_margin_db: options.max_pre_energy_db - worst_pre_energy_db,
        peak_margin_db: options.max_pre_peak_db - worst_pre_peak_db,
        all_positions_within_internal_limits,
        positions: reports,
    })
}

/// 分离训练/审计模式：把审计座位索引映射到训练 PlantSet 的索引，并把同名训练扰动副本一起纳入。
/// 审计座位名在训练集合中必须唯一出现；训练扰动副本按 `__training_perturbation_` 后缀归属其名义座位。
/// 仅用于把相对审计公共参考回退座位的峰前二次罚项掩码正确施加到训练集合，不改守卫或门槛。
fn training_mask_positions_for_audit_positions(
    training: &PlantSet,
    audit: &PlantSet,
    audit_positions: &[usize],
) -> Result<Vec<usize>> {
    let mut mapped = Vec::new();
    for &audit_position in audit_positions {
        let name = audit
            .positions
            .get(audit_position)
            .ok_or_else(|| anyhow::anyhow!("审计回退座位索引 {audit_position} 越界"))?
            .name
            .as_str();
        ensure!(!name.trim().is_empty(), "审计座位名不能为空");
        let replica_prefix = format!("{name}__training_perturbation_");
        let mut nominal_index = None;
        for (training_index, position) in training.positions.iter().enumerate() {
            if position.name == name {
                ensure!(
                    nominal_index.is_none(),
                    "训练 PlantSet 中审计座位名 {name} 重复"
                );
                nominal_index = Some(training_index);
            } else if position.name.starts_with(&replica_prefix) {
                mapped.push(training_index);
            }
        }
        let nominal_index =
            nominal_index.ok_or_else(|| anyhow::anyhow!("分离训练/审计模式缺少审计座位 {name}"))?;
        mapped.push(nominal_index);
    }
    mapped.sort_unstable();
    mapped.dedup();
    Ok(mapped)
}

/// 用给定 plants 对已有折中产物重新计算折中报告（不改 FIR/目标）；用于训练 plant 与审计/守卫
/// plant 分离时，把 trial 的频率/相位/加权代价与声学审计统一到同一名义审计座位集合。
#[allow(clippy::too_many_arguments)]
fn compromise_report_for_artifact_on_plants(
    cfg: &DualRateConfig,
    xover: &Crossover,
    plants: &PlantSet,
    artifact: &CompromiseHfFirArtifact,
    target: &TargetCurve,
    band_hz: (f64, f64),
    emphasis: &CompromiseEmphasis,
) -> Result<MultipointCompromiseReport> {
    let mut candidate_cfg = cfg.clone();
    candidate_cfg.target_delay = artifact.system_delay_samples;
    candidate_cfg.hf_taps = artifact.hf_taps;
    candidate_cfg.validate()?;
    ensure!(
        artifact.lf_taps > 0 && artifact.lf_filters.len() == plants.n_speakers,
        "折中产物 LF taps/输出路数与审计测量集合不一致"
    );
    ensure!(
        artifact.hf_fir.len() == plants.n_hf_speakers && artifact.hf_taps > 0,
        "折中产物 HF FIR 路数/抽头数与审计测量集合不一致"
    );
    let lf = crate::model::LfSolution {
        taps: artifact.lf_taps,
        filters: artifact.lf_filters.clone(),
    };
    let hf = crate::model::HfSolution {
        mode: crate::model::HfMode::Fir,
        phase: crate::model::PhaseMode::Mixed,
        fir: artifact.hf_fir.clone(),
        peq: Vec::new(),
    };
    let total = crate::model::total_response(plants, &lf, &hf, xover, &candidate_cfg)?;
    let aligned_target = candidate_target_with_delay(target, candidate_cfg.target_delay);
    evaluate_multipoint_compromise(
        &candidate_cfg,
        plants,
        &total,
        &aligned_target,
        band_hz,
        emphasis,
    )
}

/// 自动直接时域整定的阶段：先无罚项基线、再全局峰敏感探索、最后仅对真实回退座定向补二次能量项。
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
pub enum PreResponseTrialStage {
    Baseline,
    Exploration,
    TargetedRefinement,
}

/// 每轮实际使用的时域罚项设置快照（频率/声学原权重不改）。
#[derive(Clone, Debug, Serialize)]
pub struct PreResponsePenaltySetting {
    pub pre_response_weight: f64,
    pub pre_response_quartic_weight: f64,
    pub pre_response_quadratic_seat_weights: Vec<f64>,
    pub pre_response_ratio_weight: f64,
    pub pre_response_ratio_target_db: Vec<f64>,
}

impl PreResponsePenaltySetting {
    fn from_hf(hf: &SystemHfOptions) -> Self {
        Self {
            pre_response_weight: hf.pre_response_weight,
            pre_response_quartic_weight: hf.pre_response_quartic_weight,
            pre_response_quadratic_seat_weights: hf.pre_response_quadratic_seat_weights.clone(),
            pre_response_ratio_weight: hf.pre_response_ratio_weight,
            pre_response_ratio_target_db: hf.pre_response_ratio_target_db.clone(),
        }
    }
}

/// 一次真实重算的完整频率与逐座时域审计。
#[derive(Clone, Debug, Serialize)]
pub struct PreResponseTrial {
    pub stage: PreResponseTrialStage,
    pub penalty: PreResponsePenaltySetting,
    pub candidate_index: usize,
    pub system_delay_samples: usize,
    pub hf_taps: usize,
    pub compromise: MultipointCompromiseReport,
    pub acoustic_audit: AcousticCompromiseAudit,
}

/// 按当前 PlantSet 的真实回退座位自动定向的结果；未通过联合非回归的任何探索轮都不会被选中。
#[derive(Clone, Debug, Serialize)]
pub struct AutomaticPreResponseResult {
    pub regressed_energy_positions: Vec<usize>,
    pub regressed_peak_positions: Vec<usize>,
    pub trials: Vec<PreResponseTrial>,
    pub selected_stage: PreResponseTrialStage,
    /// 基线是否满足本调用传入的内部声学数值线；false 时回退的基线不是合格验收解。
    pub baseline_within_internal_acoustic_limits: bool,
    /// 最终选中阶段是否满足上述内部声学数值线；与是否相对基线不退化是两个不同事实。
    pub selected_within_internal_acoustic_limits: bool,
    pub artifact: CompromiseHfFirArtifact,
}
/// 同一回退座位掩码下的一次定向二次权重真实重算。
#[derive(Clone, Debug, Serialize)]
pub struct AutomaticPreResponseRefinement {
    pub target_quadratic_weight: f64,
    pub trial: PreResponseTrial,
    /// 非 None 表示这是公共参考残余定向细化的第几轮（1 起）；None 为常规按 profile 回退/引导 mask 的定向细化。
    pub reference_residual_round: Option<usize>,
}

/// 一组全局四次探索强度中的一次真实试验；仅当本强度探索出现能量回退时，才对调用方给定的
/// 各个定向二次权重分别真实重算。不同二次权重可能以不同幅度牺牲参考位均值换取其他指标，故都保留。
#[derive(Clone, Debug, Serialize)]
pub struct AutomaticPreResponseSearchAttempt {
    pub quartic_weight: f64,
    pub regressed_energy_positions: Vec<usize>,
    pub regressed_peak_positions: Vec<usize>,
    pub exploration: PreResponseTrial,
    pub refinements: Vec<AutomaticPreResponseRefinement>,
}

/// 在调用方显式给定的若干探索强度及若干定向二次权重上分别实算、反馈、守卫选择的结果。
/// `selected_strength_index=None` 或 `selected_target_weight_index=None` 分别表示选中基线或探索轮。
/// 一次已实算试验的完整 FIR 产物及 portfolio 坐标；仅保留型调用填充，
/// 让公共参考策略无需重算即可复核全部候选（含被拒的中间试验）。
/// 坐标约定：`Baseline` 必须 `strength_index=None, target_index=None`；`Exploration` 必须
/// `strength_index=Some(i), target_index=None`，指向 `attempts[i].exploration`；
/// `TargetedRefinement` 必须 `strength_index=Some(i), target_index=Some(j)`，指向
/// `attempts[i].refinements[j].trial`。阶段或坐标与解析结果不符的候选不可解析并被拒绝。
#[derive(Clone, Debug, Serialize)]
pub struct PreResponseTrialArtifact {
    pub stage: PreResponseTrialStage,
    pub strength_index: Option<usize>,
    pub target_index: Option<usize>,
    pub artifact: CompromiseHfFirArtifact,
}

#[derive(Clone, Debug, Serialize)]
pub struct AutomaticPreResponseSearchResult {
    pub baseline: PreResponseTrial,
    pub attempts: Vec<AutomaticPreResponseSearchAttempt>,
    pub selected_strength_index: Option<usize>,
    pub selected_target_weight_index: Option<usize>,
    pub selected_stage: PreResponseTrialStage,
    /// 基线是否满足本调用传入的内部声学数值线；false 时自动回退的基线不能声称为合格解。
    pub baseline_within_internal_acoustic_limits: bool,
    /// 最终选中阶段是否满足内部声学数值线；相对基线非回归不等于满足绝对内部线。
    pub selected_within_internal_acoustic_limits: bool,
    pub artifact: CompromiseHfFirArtifact,
    /// 仅保留型调用填充：基线、每次探索与每次定向的全部真实产物（含被拒候选）。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub trial_artifacts: Vec<PreResponseTrialArtifact>,
}

fn guard_compliant_improvement_fields(
    stage: PreResponseTrialStage,
    baseline_within: bool,
    selected_within: bool,
) -> bool {
    stage != PreResponseTrialStage::Baseline && baseline_within && selected_within
}

impl AutomaticPreResponseSearchResult {
    /// 同时满足：不是回退基线（真实选中了相对严格守卫合格的改善候选）、基线本身过内部线、
    /// 选中候选也过内部线。仅是内部研究分类，不是通用最优、真实多点或 Dirac 认证。
    pub fn is_guard_compliant_improvement(&self) -> bool {
        guard_compliant_improvement_fields(
            self.selected_stage,
            self.baseline_within_internal_acoustic_limits,
            self.selected_within_internal_acoustic_limits,
        )
    }

    pub fn selected_weighted_cost_db(&self) -> f64 {
        self.artifact.compromise.weighted_cost_db
    }
}

/// 从多个已实际算完的训练 profile 结果中选择一个可证明改善：只允许守卫合规改善，
/// 按同一固定强调的加权频率代价最低（并列保留较早 profile）；没有任何合规改善则 None，
/// 调用方必须保留自己的合格基线或报告无可用改善，不能把回退基线当成功。
/// 重训练/多profile运行由调用方负责；本函数不重新打分或修改任何滤波器。
pub fn best_guard_compliant_profile_index(
    results: &[AutomaticPreResponseSearchResult],
) -> Option<usize> {
    let borrowed: Vec<&AutomaticPreResponseSearchResult> = results.iter().collect();
    best_guard_compliant_profile_index_borrowed(&borrowed)
}

fn best_guard_compliant_profile_index_borrowed(
    results: &[&AutomaticPreResponseSearchResult],
) -> Option<usize> {
    results
        .iter()
        .enumerate()
        .filter(|(_, result)| {
            result.is_guard_compliant_improvement()
                && result.selected_weighted_cost_db().is_finite()
        })
        .min_by(|(left_index, left), (right_index, right)| {
            left.selected_weighted_cost_db()
                .total_cmp(&right.selected_weighted_cost_db())
                .then_with(|| left_index.cmp(right_index))
        })
        .map(|(index, _)| index)
}

/// 候选相对一条参考基线通过哪些联合守卫的分解结果；供单 profile 选轮和跨 profile 公共参考
/// 评估复用，不改变各守卫本身。`passes` 仅表示相对不退，不代表绝对内部声学线合格。
#[derive(Clone, Copy, Debug)]
struct PreResponseGuardChecks {
    finite: bool,
    cost_nonregression: bool,
    global_pre_response_nonregression: bool,
    per_position_pre_response_nonregression: bool,
    reference_frequency_nonregression: bool,
    per_position_phase_nonregression: bool,
}

impl PreResponseGuardChecks {
    fn against(base: &PreResponseTrial, candidate: &PreResponseTrial) -> Self {
        Self::against_with_tolerance(base, candidate, CommonReferenceGuardTolerance::default())
    }

    fn against_with_tolerance(
        base: &PreResponseTrial,
        candidate: &PreResponseTrial,
        tolerance: CommonReferenceGuardTolerance,
    ) -> Self {
        let finite = base.compromise.weighted_cost_db.is_finite()
            && base.acoustic_audit.worst_pre_peak_db.is_finite()
            && base.acoustic_audit.worst_pre_energy_db.is_finite()
            && candidate.compromise.weighted_cost_db.is_finite()
            && candidate.acoustic_audit.worst_pre_peak_db.is_finite()
            && candidate.acoustic_audit.worst_pre_energy_db.is_finite();
        let cost_nonregression = finite
            && candidate.compromise.weighted_cost_db
                <= base.compromise.weighted_cost_db + tolerance.weighted_cost_db + 1e-12;
        let global_pre_response_nonregression = finite
            && candidate.acoustic_audit.worst_pre_peak_db
                <= base.acoustic_audit.worst_pre_peak_db + tolerance.pre_response_db + 1e-12
            && candidate.acoustic_audit.worst_pre_energy_db
                <= base.acoustic_audit.worst_pre_energy_db + tolerance.pre_response_db + 1e-12;
        Self {
            finite,
            cost_nonregression,
            global_pre_response_nonregression,
            per_position_pre_response_nonregression: finite
                && acoustic_audit_per_position_nonregression_with_tolerance(
                    &base.acoustic_audit,
                    &candidate.acoustic_audit,
                    tolerance.pre_response_db,
                ),
            reference_frequency_nonregression: finite
                && reference_frequency_nonregression(
                    base,
                    candidate,
                    tolerance.reference_frequency_db,
                ),
            per_position_phase_nonregression: finite
                && phase_rms_per_position_nonregression(
                    &base.compromise,
                    &candidate.compromise,
                    tolerance.phase_rms_deg,
                ),
        }
    }

    fn passes(self) -> bool {
        self.finite
            && self.cost_nonregression
            && self.global_pre_response_nonregression
            && self.per_position_pre_response_nonregression
            && self.reference_frequency_nonregression
            && self.per_position_phase_nonregression
    }
}

/// 一次自适应多训练配置搜索中的一个 profile：独立 HF 训练权重与自己的探索强度/定向权重列表。
/// 所有 profile 共用同一 PlantSet、目标、权重与折中强调；这只是有限配置集的显式比较。
#[derive(Clone, Debug, Serialize)]
pub struct AdaptivePreResponseProfile {
    pub label: String,
    pub hf: SystemHfOptions,
    pub exploration_quartic_weights: Vec<f64>,
    pub targeted_quadratic_weights: Vec<f64>,
}

/// 三套显式研究配置（original / balanced / phase-light）的库级默认构造，供自适应求解入口与
/// 探针/后续调用方共用同一份已验证权重，避免生产调用方复制探针里的字面量。`base_hf` 的其它
/// 字段原样保留，仅覆盖每个 profile 的 log-mag / 磁色散 / 相位残差训练权重。它是有限合成研究
/// 候选集（五座合成、内部阈值），不是真实房间通用最优、生产默认或 Dirac 认证。
pub fn research_adaptive_pre_response_profiles(
    base_hf: &SystemHfOptions,
) -> Vec<AdaptivePreResponseProfile> {
    vec![
        AdaptivePreResponseProfile {
            label: "original_no_phase_mag_training_quartic5e8_targets2000".into(),
            hf: SystemHfOptions {
                log_mag_weight: 0.0,
                mag_dispersion_weight: 0.0,
                phase_rms_weight: 0.0,
                ..base_hf.clone()
            },
            exploration_quartic_weights: vec![500_000_000.0],
            targeted_quadratic_weights: vec![2000.0],
        },
        AdaptivePreResponseProfile {
            label: "balanced_phase005_logmag01_quartic2p5e8_targets4000_3000".into(),
            hf: SystemHfOptions {
                log_mag_weight: 0.1,
                mag_dispersion_weight: 0.0,
                phase_rms_weight: 0.05,
                ..base_hf.clone()
            },
            exploration_quartic_weights: vec![250_000_000.0],
            targeted_quadratic_weights: vec![4000.0, 3000.0],
        },
        AdaptivePreResponseProfile {
            // 末尾三个更强的定向二次权重来自真实扰动压力扫描（同一有限候选集内只追加，不改旧权重/守卫）。
            label: "phase0.005_logmag0_quartic2e8_5e8_1e8_3e8_targets2000_3000_10000_20000_40000"
                .into(),
            hf: SystemHfOptions {
                log_mag_weight: 0.0,
                mag_dispersion_weight: 0.0,
                phase_rms_weight: 0.005,
                ..base_hf.clone()
            },
            exploration_quartic_weights: vec![
                200_000_000.0,
                500_000_000.0,
                100_000_000.0,
                300_000_000.0,
            ],
            targeted_quadratic_weights: vec![2000.0, 3000.0, 10000.0, 20000.0, 40000.0],
        },
    ]
}

/// 显式 opt-in 研究：一个仅比值目标座位掩码与逐座比值目标偏移不同的 profile 变体规格。
#[derive(Clone, Debug, PartialEq)]
pub struct AdaptiveRatioMaskShiftVariant {
    /// true：比值罚项使用全审计座位独立掩码；false：沿用定向二次回退掩码（空比值座位掩码）。
    pub ratio_penalty_all_audit_positions: bool,
    /// 逐座比值目标偏移 dB；空/单元素广播/长度等于审计座位数，全部须有限。
    pub ratio_target_shift_db: Vec<f64>,
}

/// 从基准 profile 复制出若干仅比值座位掩码/比值目标偏移不同的变体 profile，供同一轮自适应
/// 求解、守卫与稳健选择比较。审计座位数 `audit_positions` 必须 >0；最多 8 个变体。all 掩码
/// 使用长度等于审计座位数的全 1 掩码（求解器在分离训练/审计时扩展到训练座位），shared 掩码
/// 为空并沿用各阶段定向二次回退掩码。仅研究性多起点构造，不改默认求解/守卫或阈值。
pub fn adaptive_ratio_mask_shift_variant_profiles(
    base: &AdaptivePreResponseProfile,
    audit_positions: usize,
    variants: &[AdaptiveRatioMaskShiftVariant],
) -> Result<Vec<AdaptivePreResponseProfile>> {
    ensure!(audit_positions > 0, "比值掩码/偏移变体需要正的审计座位数");
    ensure!(variants.len() <= 8, "比值掩码/偏移变体最多 8 个");
    let mut out = Vec::with_capacity(variants.len());
    for (index, variant) in variants.iter().enumerate() {
        ensure!(
            variant.ratio_target_shift_db.len() <= 1
                || variant.ratio_target_shift_db.len() == audit_positions,
            "比值目标偏移长度须为空/单元素或等于审计座位数"
        );
        ensure!(
            variant
                .ratio_target_shift_db
                .iter()
                .all(|value| value.is_finite()),
            "比值目标偏移必须全部有限"
        );
        let mut profile = base.clone();
        profile.hf.pre_response_ratio_target_shift_db = variant.ratio_target_shift_db.clone();
        profile.hf.pre_response_ratio_seat_weights = if variant.ratio_penalty_all_audit_positions {
            vec![1.0; audit_positions]
        } else {
            Vec::new()
        };
        profile.label.push_str(&format!(
            "_ratio_variant{index}_{}_{:?}",
            if variant.ratio_penalty_all_audit_positions {
                "all"
            } else {
                "shared"
            },
            variant.ratio_target_shift_db
        ));
        out.push(profile);
    }
    Ok(out)
}

/// 一个训练配置真实实算后的完整搜索证据（含该配置自己的基线/候选/回退或选中 FIR/资格标志）。
#[derive(Clone, Debug, Serialize)]
pub struct AdaptivePreResponseProfileResult {
    pub label: String,
    pub hf: SystemHfOptions,
    pub exploration_quartic_weights: Vec<f64>,
    pub targeted_quadratic_weights: Vec<f64>,
    pub search: AutomaticPreResponseSearchResult,
}

/// 多训练配置自适应选择结果：只有调用方给定 profile 中真实存在守卫合规改善时
/// `selected_profile_index` 才为 Some，并给出该配置选中的完整 artifact；否则 None，
/// 调用方必须保留自己已有的基线 FIR/报告无改善，不能把某个 profile 的回退基线当成功。
#[derive(Clone, Debug, Serialize)]
pub struct AdaptivePreResponseResult {
    pub profiles: Vec<AdaptivePreResponseProfileResult>,
    pub selected_profile_index: Option<usize>,
    pub selected_label: Option<String>,
    pub artifact: Option<CompromiseHfFirArtifact>,
}

impl AdaptivePreResponseResult {
    /// 仅从已实际算完的 profile 结果归类/选择；不重新优化或修改任何滤波器。
    pub fn from_profile_results(profiles: Vec<AdaptivePreResponseProfileResult>) -> Result<Self> {
        ensure!(!profiles.is_empty(), "至少需要一个已实算的训练配置结果");
        let searches: Vec<&AutomaticPreResponseSearchResult> =
            profiles.iter().map(|profile| &profile.search).collect();
        let selected_profile_index = best_guard_compliant_profile_index_borrowed(&searches);
        let selected_label = selected_profile_index.map(|index| profiles[index].label.clone());
        let artifact = selected_profile_index.map(|index| profiles[index].search.artifact.clone());
        Ok(Self {
            profiles,
            selected_profile_index,
            selected_label,
            artifact,
        })
    }

    /// 合并多个训练候选池各自的独立求解结果：按池顺序为每个 profile 标签加
    /// `pool{i}_train{seed}_` 前缀并保留全部实算试验，再由 `from_profile_results` 重建，
    /// 之后沿用调用方既有的公共参考守卫/稳健选择；不改写任何滤波器或审计数值。
    /// 池列表为空、或池数量与训练种子数量不一致时拒绝。
    pub fn merge_training_pools(pools: Vec<Self>, training_seeds: &[u64]) -> Result<Self> {
        ensure!(!pools.is_empty(), "训练候选池结果不能为空");
        ensure!(
            pools.len() == training_seeds.len(),
            "训练候选池数量 {} 必须等于训练种子数量 {}",
            pools.len(),
            training_seeds.len()
        );
        let mut profiles = Vec::new();
        for (pool_index, (pool, &training_seed)) in
            pools.into_iter().zip(training_seeds.iter()).enumerate()
        {
            for mut profile in pool.profiles {
                profile.label = format!("pool{pool_index}_train{training_seed}_{}", profile.label);
                profiles.push(profile);
            }
        }
        Self::from_profile_results(profiles)
    }

    /// 是否真实选中了某个 profile 的守卫合规改善；false 时 artifact 必为 None，
    /// 调用方不得用任何 profile 的基线或回退结果替换自己的基线。
    pub fn has_guard_compliant_improvement(&self) -> bool {
        self.selected_profile_index.is_some() && self.artifact.is_some()
    }
}

/// 由结果中真实选中的阶段/索引解析出完整试验与该阶段对应的内部声学线标志；无法唯一对应时
/// 返回 None，调用方不得据此声称任何指标。
fn selected_trial_of(
    search: &AutomaticPreResponseSearchResult,
) -> Option<(&PreResponseTrial, bool)> {
    match search.selected_stage {
        PreResponseTrialStage::Baseline => Some((
            &search.baseline,
            search.baseline_within_internal_acoustic_limits,
        )),
        PreResponseTrialStage::Exploration => {
            let strength_index = search.selected_strength_index?;
            let attempt = search.attempts.get(strength_index)?;
            Some((
                &attempt.exploration,
                search.selected_within_internal_acoustic_limits,
            ))
        }
        PreResponseTrialStage::TargetedRefinement => {
            let strength_index = search.selected_strength_index?;
            let target_index = search.selected_target_weight_index?;
            let attempt = search.attempts.get(strength_index)?;
            let refinement = attempt.refinements.get(target_index)?;
            Some((
                &refinement.trial,
                search.selected_within_internal_acoustic_limits,
            ))
        }
    }
}

/// 跨训练 profile 的公共参考选择中，对某个 profile 最终已实算产物的逐项判定。
#[derive(Clone, Debug, Serialize)]
pub struct AdaptiveCommonReferenceEvaluation {
    pub profile_index: usize,
    pub label: String,
    pub selected_stage: PreResponseTrialStage,
    pub selected_trial_resolved: bool,
    pub weighted_cost_db: Option<f64>,
    pub within_internal_acoustic_limits: bool,
    pub cost_nonregression: bool,
    pub global_pre_response_nonregression: bool,
    pub per_position_pre_response_nonregression: bool,
    pub reference_frequency_nonregression: bool,
    pub per_position_phase_nonregression: bool,
    pub eligible: bool,
}

/// 以某个 profile 的真实基线作为唯一公共参考的跨 profile 选择结果：只有参考基线本身过内部
/// 声学线、候选绝对过内部线且相对该公共参考通过全部联合非回归守卫才 eligible；在 eligible
/// 产物中取真实加权 cost 最低（并列保留较早 profile）。无 eligible 时 selected_profile_index
/// 与 artifact 为 None，调用方必须保留自己的合格基线 FIR。返回的是相对公共参考不退化的
/// 合格产物，不把相对退化或不合格候选包装成成功，也不是实测/Dirac 认证。
#[derive(Clone, Debug, Serialize)]
pub struct AdaptiveCommonReferenceSelection {
    pub reference_profile_index: usize,
    pub reference_within_internal_acoustic_limits: bool,
    pub evaluations: Vec<AdaptiveCommonReferenceEvaluation>,
    pub selected_profile_index: Option<usize>,
    pub selected_label: Option<String>,
    pub artifact: Option<CompromiseHfFirArtifact>,
}

/// 全部已实算试验（含被拒的探索/定向候选）中一个候选相对公共参考的逐项守卫评估。
#[derive(Clone, Debug, Serialize)]
pub struct AdaptiveCommonReferenceCandidateEvaluation {
    pub profile_index: usize,
    pub label: String,
    pub stage: PreResponseTrialStage,
    pub strength_index: Option<usize>,
    pub target_index: Option<usize>,
    pub weighted_cost_db: Option<f64>,
    pub within_internal_acoustic_limits: bool,
    pub cost_nonregression: bool,
    pub global_pre_response_nonregression: bool,
    pub per_position_pre_response_nonregression: bool,
    pub reference_frequency_nonregression: bool,
    pub per_position_phase_nonregression: bool,
    pub eligible: bool,
}

/// 以指定 profile 的真实基线为唯一公共参考，对每个 profile 保留的全部已实算试验逐一复核的
/// 选择结果：基线、探索与被拒定向候选都可参与；合格者中取真实加权 cost 最低（并列保留较早
/// 出现的候选，按 profile 顺序及基线/探索/定向顺序）。只读已算产物，不重算、不重打分、不改
/// FIR；无合格者时选中字段与 artifact 为 None，调用方必须保留自己的合格基线。仍是相对公共
/// 参考不退化的合格候选，不是实测、生产默认、通用最优或 Dirac 认证。
#[derive(Clone, Debug, Serialize)]
pub struct AdaptiveAllTrialsCommonReferenceSelection {
    pub reference_profile_index: usize,
    pub reference_within_internal_acoustic_limits: bool,
    pub evaluated_candidates: usize,
    pub evaluations: Vec<AdaptiveCommonReferenceCandidateEvaluation>,
    pub selected_profile_index: Option<usize>,
    pub selected_label: Option<String>,
    pub selected_stage: Option<PreResponseTrialStage>,
    pub selected_strength_index: Option<usize>,
    pub selected_target_weight_index: Option<usize>,
    pub selected_weighted_cost_db: Option<f64>,
    pub artifact: Option<CompromiseHfFirArtifact>,
}

/// 公共参考准入策略：两种策略都要求候选自身过内部线与全部联合非回归守卫；区别仅在参考基线
/// 自身未过内部线时，是否仍允许绝对合格的候选入选。`RequireQualifiedReference` 保持严格旧
/// 契约；`RequireQualifiedCandidate` 是显式恢复策略，仍如实报告 reference_within=false。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum CommonReferenceAdmissionPolicy {
    RequireQualifiedReference,
    RequireQualifiedCandidate,
}

/// 显式名义守卫容差（dB）：默认全 0 保持旧严格非回归契约；显式正值时只放宽候选相对公共参考
/// 的加权 cost、峰前峰值/能量（全局及逐座）、参考位频域误差与逐座相位守卫的指定容差，
/// 候选自身绝对内部声学线（within_internal_acoustic_limits）也仍必须满足。用于研究“小幅
/// 名义退让换取扰动稳健性”的显式权衡；调用方必须如实报告所用容差，不能把带容差入选称为
/// 严格合格。
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct CommonReferenceGuardTolerance {
    pub weighted_cost_db: f64,
    pub pre_response_db: f64,
    /// 逐座相位 RMS 非回归容差（度）；0 保持严格逐座相位非回归。
    pub phase_rms_deg: f64,
    /// 参考位频域误差容差（dB）：同时放宽参考位带内均值幅度绝对偏差与复误差 RMS（dB）
    /// 相对基线的正向容许量；0 保持严格参考位频域非回归（固定 1e-12 数值容差）。
    pub reference_frequency_db: f64,
}

impl CommonReferenceGuardTolerance {
    /// 校验容差为有限非负数；零值是默认严格口径。
    pub fn validate(self) -> Result<Self> {
        ensure!(
            self.weighted_cost_db.is_finite()
                && self.weighted_cost_db >= 0.0
                && self.pre_response_db.is_finite()
                && self.pre_response_db >= 0.0
                && self.phase_rms_deg.is_finite()
                && self.phase_rms_deg >= 0.0
                && self.reference_frequency_db.is_finite()
                && self.reference_frequency_db >= 0.0,
            "名义守卫容差必须为有限非负数"
        );
        Ok(self)
    }

    /// 是否全部容差项均为 0（默认严格口径）。调用方报告结果时应同时披露本标志与
    /// [`Self::relaxed_field_names`]，避免把带容差入选误称为严格合格。
    pub fn is_strict(self) -> bool {
        self.weighted_cost_db == 0.0
            && self.pre_response_db == 0.0
            && self.phase_rms_deg == 0.0
            && self.reference_frequency_db == 0.0
    }

    /// 非严格口径下被显式放宽的容差字段名（固定顺序：加权 cost、预响应、逐座相位、
    /// 参考位频域）；严格口径返回空列表。仅报告非零字段，不重新解释或修改任何容差。
    pub fn relaxed_field_names(self) -> Vec<&'static str> {
        let mut names = Vec::new();
        if self.weighted_cost_db != 0.0 {
            names.push("weighted_cost_db");
        }
        if self.pre_response_db != 0.0 {
            names.push("pre_response_db");
        }
        if self.phase_rms_deg != 0.0 {
            names.push("phase_rms_deg");
        }
        if self.reference_frequency_db != 0.0 {
            names.push("reference_frequency_db");
        }
        names
    }
}

impl AdaptivePreResponseResult {
    /// 以 `reference_profile_index` 对应 profile 的真实基线为唯一公共参考，对所有 profile 的
    /// 最终已实算产物（可能是选中候选，也可能是其合格回退基线）统一做逐项守卫评估和选择。
    /// 只读取已算结果，不重新优化、不重打分、不修改任何滤波器。调用方应保留自己原有的合格
    /// 基线，以便本函数返回 None 时回退。
    pub fn select_against_common_reference(
        &self,
        reference_profile_index: usize,
    ) -> Result<AdaptiveCommonReferenceSelection> {
        let reference = self
            .profiles
            .get(reference_profile_index)
            .ok_or_else(|| anyhow::anyhow!("公共参考 profile 索引越界"))?;
        let reference_search = &reference.search;
        let reference_baseline = &reference_search.baseline;
        let reference_within_internal_acoustic_limits = reference_search
            .baseline_within_internal_acoustic_limits
            && reference_baseline
                .acoustic_audit
                .all_positions_within_internal_limits;
        let mut evaluations = Vec::with_capacity(self.profiles.len());
        let mut eligible: Vec<(usize, f64, &CompromiseHfFirArtifact)> = Vec::new();
        for (profile_index, profile) in self.profiles.iter().enumerate() {
            let search = &profile.search;
            let mut evaluation = AdaptiveCommonReferenceEvaluation {
                profile_index,
                label: profile.label.clone(),
                selected_stage: search.selected_stage,
                selected_trial_resolved: false,
                weighted_cost_db: None,
                within_internal_acoustic_limits: false,
                cost_nonregression: false,
                global_pre_response_nonregression: false,
                per_position_pre_response_nonregression: false,
                reference_frequency_nonregression: false,
                per_position_phase_nonregression: false,
                eligible: false,
            };
            if let Some((candidate, selected_within_flag)) = selected_trial_of(search) {
                let trial_cost = candidate.compromise.weighted_cost_db;
                let artifact_cost = search.artifact.compromise.weighted_cost_db;
                let artifact_matches_trial = trial_cost.is_finite() && trial_cost == artifact_cost;
                let checks = PreResponseGuardChecks::against(reference_baseline, candidate);
                let candidate_within = selected_within_flag
                    && candidate
                        .acoustic_audit
                        .all_positions_within_internal_limits;
                evaluation.selected_trial_resolved = artifact_matches_trial;
                evaluation.weighted_cost_db = artifact_matches_trial.then_some(artifact_cost);
                evaluation.within_internal_acoustic_limits = candidate_within;
                evaluation.cost_nonregression = checks.cost_nonregression;
                evaluation.global_pre_response_nonregression =
                    checks.global_pre_response_nonregression;
                evaluation.per_position_pre_response_nonregression =
                    checks.per_position_pre_response_nonregression;
                evaluation.reference_frequency_nonregression =
                    checks.reference_frequency_nonregression;
                evaluation.per_position_phase_nonregression =
                    checks.per_position_phase_nonregression;
                evaluation.eligible = artifact_matches_trial
                    && reference_within_internal_acoustic_limits
                    && candidate_within
                    && checks.passes();
                if evaluation.eligible {
                    eligible.push((profile_index, artifact_cost, &search.artifact));
                }
            }
            evaluations.push(evaluation);
        }
        let selected = eligible.into_iter().min_by(|left, right| {
            left.1
                .total_cmp(&right.1)
                .then_with(|| left.0.cmp(&right.0))
        });
        let selected_profile_index = selected.as_ref().map(|(index, _, _)| *index);
        let selected_label = selected_profile_index.map(|index| self.profiles[index].label.clone());
        let artifact = selected.map(|(_, _, artifact)| artifact.clone());
        Ok(AdaptiveCommonReferenceSelection {
            reference_profile_index,
            reference_within_internal_acoustic_limits,
            evaluations,
            selected_profile_index,
            selected_label,
            artifact,
        })
    }

    /// 以 `reference_profile_index` 对应 profile 的真实基线作为唯一公共参考，逐一复核每个
    /// profile 保留的全部试验产物（基线/探索/定向，含被拒中间候选）并取合格者中真实加权
    /// cost 最低。要求每个 profile 都带全量试验产物，否则报错而不悄悄退化成只看最终产物。
    /// 只读取已算结果，不重新优化、不重打分、不修改任何滤波器。
    pub fn select_all_trials_against_common_reference(
        &self,
        reference_profile_index: usize,
    ) -> Result<AdaptiveAllTrialsCommonReferenceSelection> {
        self.select_all_trials_against_common_reference_inner(
            reference_profile_index,
            true,
            CommonReferenceGuardTolerance::default(),
        )
    }

    /// 显式恢复准入：允许参考 profile 的真实基线自身未过内部线，但仍要求候选自身过内部线、
    /// artifact 与 trial cost 一致且相对参考通过全部联合非回归守卫（cost/全局逐座时域/参考位
    /// 幅度与复数/逐座相位）。用于参考基线不合格而存在合格非退化解时的恢复；
    /// `reference_within_internal_acoustic_limits` 仍如实返回 false，调用方必须区分“候选合格”
    /// 与“参考合格”。旧 `select_all_trials_against_common_reference` 的默认契约不变（要求参考
    /// 自身也过内部线）。只读已算产物，不重算/不重打分/不改 FIR。
    pub fn select_all_trials_against_common_reference_requiring_qualified_candidate(
        &self,
        reference_profile_index: usize,
    ) -> Result<AdaptiveAllTrialsCommonReferenceSelection> {
        self.select_all_trials_against_common_reference_inner(
            reference_profile_index,
            false,
            CommonReferenceGuardTolerance::default(),
        )
    }

    fn select_all_trials_against_common_reference_inner(
        &self,
        reference_profile_index: usize,
        require_reference_within_internal_limits: bool,
        guard_tolerance: CommonReferenceGuardTolerance,
    ) -> Result<AdaptiveAllTrialsCommonReferenceSelection> {
        let reference = self
            .profiles
            .get(reference_profile_index)
            .ok_or_else(|| anyhow::anyhow!("公共参考 profile 索引越界"))?;
        let reference_search = &reference.search;
        let reference_baseline = &reference_search.baseline;
        let reference_within_internal_acoustic_limits = reference_search
            .baseline_within_internal_acoustic_limits
            && reference_baseline
                .acoustic_audit
                .all_positions_within_internal_limits;
        let mut evaluations = Vec::new();
        let mut selected: Option<(usize, usize, f64, &PreResponseTrialArtifact)> = None;
        for (profile_index, profile) in self.profiles.iter().enumerate() {
            let search = &profile.search;
            ensure!(
                !search.trial_artifacts.is_empty(),
                "profile {} 未保留全部试验产物，无法按公共参考复核全部候选",
                profile.label
            );
            for (candidate_ordinal, candidate) in search.trial_artifacts.iter().enumerate() {
                let mut evaluation = AdaptiveCommonReferenceCandidateEvaluation {
                    profile_index,
                    label: profile.label.clone(),
                    stage: candidate.stage,
                    strength_index: candidate.strength_index,
                    target_index: candidate.target_index,
                    weighted_cost_db: None,
                    within_internal_acoustic_limits: false,
                    cost_nonregression: false,
                    global_pre_response_nonregression: false,
                    per_position_pre_response_nonregression: false,
                    reference_frequency_nonregression: false,
                    per_position_phase_nonregression: false,
                    eligible: false,
                };
                if let Some(trial) = trial_by_candidate_coordinates(search, candidate) {
                    let trial_cost = trial.compromise.weighted_cost_db;
                    let artifact_cost = candidate.artifact.compromise.weighted_cost_db;
                    let artifact_matches_trial = trial.stage == candidate.stage
                        && trial_cost.is_finite()
                        && trial_cost == artifact_cost;
                    let checks = PreResponseGuardChecks::against_with_tolerance(
                        reference_baseline,
                        trial,
                        guard_tolerance,
                    );
                    let candidate_within =
                        trial.acoustic_audit.all_positions_within_internal_limits;
                    evaluation.weighted_cost_db = artifact_matches_trial.then_some(artifact_cost);
                    evaluation.within_internal_acoustic_limits = candidate_within;
                    evaluation.cost_nonregression = checks.cost_nonregression;
                    evaluation.global_pre_response_nonregression =
                        checks.global_pre_response_nonregression;
                    evaluation.per_position_pre_response_nonregression =
                        checks.per_position_pre_response_nonregression;
                    evaluation.reference_frequency_nonregression =
                        checks.reference_frequency_nonregression;
                    evaluation.per_position_phase_nonregression =
                        checks.per_position_phase_nonregression;
                    evaluation.eligible = artifact_matches_trial
                        && (!require_reference_within_internal_limits
                            || reference_within_internal_acoustic_limits)
                        && candidate_within
                        && checks.passes();
                    if evaluation.eligible
                        && selected
                            .as_ref()
                            .map(|(_, _, best_cost, _)| artifact_cost < *best_cost - 1e-12)
                            .unwrap_or(true)
                    {
                        selected =
                            Some((profile_index, candidate_ordinal, artifact_cost, candidate));
                    }
                }
                evaluations.push(evaluation);
            }
        }
        let selected_profile_index = selected.map(|(index, _, _, _)| index);
        let selected_label = selected_profile_index.map(|index| self.profiles[index].label.clone());
        let selected_stage = selected.map(|(_, _, _, candidate)| candidate.stage);
        let selected_strength_index =
            selected.and_then(|(_, _, _, candidate)| candidate.strength_index);
        let selected_target_weight_index =
            selected.and_then(|(_, _, _, candidate)| candidate.target_index);
        let selected_weighted_cost_db = selected.map(|(_, _, cost, _)| cost);
        let artifact = selected.map(|(_, _, _, candidate)| candidate.artifact.clone());
        Ok(AdaptiveAllTrialsCommonReferenceSelection {
            reference_profile_index,
            reference_within_internal_acoustic_limits,
            evaluated_candidates: evaluations.len(),
            evaluations,
            selected_profile_index,
            selected_label,
            selected_stage,
            selected_strength_index,
            selected_target_weight_index,
            selected_weighted_cost_db,
            artifact,
        })
    }

    /// 对每个 profile 的真实基线分别作为公共参考运行同一只读全试验选择，返回按 profile 索引
    /// 排列的结果列表，用于检查“参考基线选择”对合格集/最终候选的影响。默认推荐入口固定用
    /// profile 0（原始基线），此方法不改变默认选择，也不重算、不重打分、不修改任何 FIR。
    pub fn select_all_trials_against_all_reference_baselines(
        &self,
    ) -> Result<Vec<AdaptiveAllTrialsCommonReferenceSelection>> {
        (0..self.profiles.len())
            .map(|reference_profile_index| {
                self.select_all_trials_against_common_reference(reference_profile_index)
            })
            .collect()
    }

    /// 公共参考策略的最终 FIR 解析：有 eligible 候选时返回其真实 artifact；没有任何 eligible
    /// 候选时回退到参考 profile 自己保留的基线 artifact，并显式标记 `fallback_to_reference_baseline`。
    /// 回退是安全保留原基线，不是新收益；参考基线不合格时 `within_internal_acoustic_limits=false`。
    /// 偏好 `select_all_trials_against_common_reference` 的只读结果可直接使用而不回退；需要一份
    /// 总有真实 FIR、且明确区分“选中候选”与“回退基线”的调用方使用本方法。
    pub fn resolve_all_trials_against_common_reference(
        &self,
        reference_profile_index: usize,
    ) -> Result<AdaptiveCommonReferenceResolution> {
        let selection = self.select_all_trials_against_common_reference(reference_profile_index)?;
        self.resolve_from_common_reference_selection(selection, reference_profile_index)
    }

    /// 与 `resolve_all_trials_against_common_reference` 相同的最终 FIR 解析，但候选准入使用
    /// `select_all_trials_against_common_reference_requiring_qualified_candidate`：参考基线自身
    /// 未过内部线时，只要有候选自身过内部线且相对参考全部守卫不退化，就返回该真实候选 artifact
    /// （fallback=false、within=true；selection.reference_within_internal_acoustic_limits 仍为
    /// false）。没有合格候选时按同样规则显式回退参考基线 artifact（fallback=true，within 取参考
    /// 基线内部线标记）。调用方必须同时读取参考是否合格与选中候选是否合格，不能把参考不合格隐藏。
    pub fn resolve_all_trials_against_common_reference_requiring_qualified_candidate(
        &self,
        reference_profile_index: usize,
    ) -> Result<AdaptiveCommonReferenceResolution> {
        let selection = self
            .select_all_trials_against_common_reference_requiring_qualified_candidate(
                reference_profile_index,
            )?;
        self.resolve_from_common_reference_selection(selection, reference_profile_index)
    }

    /// 按显式准入策略评估全部已实算试验产物：仅分派到对应策略，不重算、不重打分、不改 FIR。
    pub fn select_all_trials_against_common_reference_with_policy(
        &self,
        reference_profile_index: usize,
        policy: CommonReferenceAdmissionPolicy,
    ) -> Result<AdaptiveAllTrialsCommonReferenceSelection> {
        self.select_all_trials_against_common_reference_with_policy_and_guard_tolerance(
            reference_profile_index,
            policy,
            CommonReferenceGuardTolerance::default(),
        )
    }

    /// 与 `select_all_trials_against_common_reference_with_policy` 相同，但使用显式名义守卫容差；
    /// 容差只放宽候选相对公共参考的加权 cost 与峰前非回归比较，不放宽候选自身绝对内部声学线
    /// （仍要求 within_internal_acoustic_limits），参考位频域与逐座相位守卫仍严格。零容差与旧
    /// 严格策略逐值一致；非零时报告必须注明所用容差。
    pub fn select_all_trials_against_common_reference_with_policy_and_guard_tolerance(
        &self,
        reference_profile_index: usize,
        policy: CommonReferenceAdmissionPolicy,
        guard_tolerance: CommonReferenceGuardTolerance,
    ) -> Result<AdaptiveAllTrialsCommonReferenceSelection> {
        let guard_tolerance = guard_tolerance.validate()?;
        let require_reference_within_internal_limits = matches!(
            policy,
            CommonReferenceAdmissionPolicy::RequireQualifiedReference
        );
        self.select_all_trials_against_common_reference_inner(
            reference_profile_index,
            require_reference_within_internal_limits,
            guard_tolerance,
        )
    }

    /// 按显式准入策略解析最终 FIR：语义见 `resolve_all_trials_against_common_reference` 与
    /// `resolve_all_trials_against_common_reference_requiring_qualified_candidate`；策略改变时
    /// 淘汰/选中候选随之变化，但都不会把未合格基线说成合格。
    pub fn resolve_all_trials_against_common_reference_with_policy(
        &self,
        reference_profile_index: usize,
        policy: CommonReferenceAdmissionPolicy,
    ) -> Result<AdaptiveCommonReferenceResolution> {
        let selection = self.select_all_trials_against_common_reference_with_policy(
            reference_profile_index,
            policy,
        )?;
        self.resolve_from_common_reference_selection(selection, reference_profile_index)
    }

    fn resolve_from_common_reference_selection(
        &self,
        selection: AdaptiveAllTrialsCommonReferenceSelection,
        reference_profile_index: usize,
    ) -> Result<AdaptiveCommonReferenceResolution> {
        if let Some(artifact) = selection.artifact.clone() {
            return Ok(AdaptiveCommonReferenceResolution {
                selection,
                resolved_artifact: artifact,
                fallback_to_reference_baseline: false,
                within_internal_acoustic_limits: true,
            });
        }
        let baseline_artifact = self
            .artifact_at_trial_coordinates(
                reference_profile_index,
                PreResponseTrialStage::Baseline,
                None,
                None,
            )
            .cloned()?;
        let within_internal_acoustic_limits = selection.reference_within_internal_acoustic_limits;
        Ok(AdaptiveCommonReferenceResolution {
            selection,
            resolved_artifact: baseline_artifact,
            fallback_to_reference_baseline: true,
            within_internal_acoustic_limits,
        })
    }

    /// 按已保留试验坐标取回真实 FIR artifact：仅当 profile 存在、保留型结果非空、坐标恰好匹配
    /// 一条保留产物（重复坐标拒绝）、坐标可解析到阶段一致的 trial、且 artifact 与 trial 的
    /// 加权 cost 精确一致时才返回；否则报错。不重新求解、不借用其他候选、不编造 FIR。
    pub fn artifact_at_trial_coordinates(
        &self,
        profile_index: usize,
        stage: PreResponseTrialStage,
        strength_index: Option<usize>,
        target_index: Option<usize>,
    ) -> Result<&CompromiseHfFirArtifact> {
        let profile = self
            .profiles
            .get(profile_index)
            .ok_or_else(|| anyhow::anyhow!("profile 索引越界: {profile_index}"))?;
        let search = &profile.search;
        ensure!(
            !search.trial_artifacts.is_empty(),
            "profile {} 未保留全部试验产物",
            profile.label
        );
        let mut found: Option<&PreResponseTrialArtifact> = None;
        for candidate in &search.trial_artifacts {
            if candidate.stage == stage
                && candidate.strength_index == strength_index
                && candidate.target_index == target_index
            {
                ensure!(
                    found.is_none(),
                    "已保留试验产物存在重复坐标，不能唯一解析真实 FIR"
                );
                found = Some(candidate);
            }
        }
        let candidate = found.ok_or_else(|| anyhow::anyhow!("未找到指定坐标的已保留试验产物"))?;
        let trial = trial_by_candidate_coordinates(search, candidate)
            .ok_or_else(|| anyhow::anyhow!("坐标无法解析到阶段一致的已实算试验"))?;
        let trial_cost = trial.compromise.weighted_cost_db;
        let artifact_cost = candidate.artifact.compromise.weighted_cost_db;
        ensure!(
            trial_cost.is_finite() && trial_cost == artifact_cost,
            "产物的加权 cost 与解析试验不一致"
        );
        Ok(&candidate.artifact)
    }

    /// 显式可选的研究性稳健解析：先用 `policy` 得到公共参考下 eligible 候选，再在调用方给出的
    /// 一组扰动 plant 上逐一实算每个 eligible 候选的声学时域审计，按“跨全部扰动最差内部线余量”
    /// 降序（并列取较低 nominal 加权 cost）排序。只有当最差余量最大的候选跨全部扰动 within 时
    /// 才选为稳健候选并返回其真实保留 FIR artifact；否则不伪造稳健升级，保留 `policy` 的 nominal
    /// 选中候选（`NominalCandidate`）或回退参考基线（`ReferenceBaselineFallback`），并如实置
    /// `all_perturbed_trials_within_internal_acoustic_limits=false`。本方法不重新求解/不改 FIR/
    /// 不放宽 nominal eligible 守卫；扰动只是合成压力测试，非实测/生产默认/通用鲁棒或 Dirac
    /// 认证。`perturbed_plants` 作为实际生效测量集合原样审计，为空或审计失败返回 Err。
    #[allow(clippy::too_many_arguments)]
    pub fn resolve_robust_candidate_against_common_reference_with_policy(
        &self,
        cfg: &DualRateConfig,
        xover: &Crossover,
        reference_profile_index: usize,
        policy: CommonReferenceAdmissionPolicy,
        perturbed_plants: &[PlantSet],
        acoustic: &AcousticReferenceCheckOptions,
    ) -> Result<AdaptiveRobustCommonReferenceResolution> {
        self.resolve_robust_candidate_against_common_reference_with_fallback_policy(
            cfg,
            xover,
            reference_profile_index,
            policy,
            RobustFallbackPolicy::NominalSelection,
            perturbed_plants,
            acoustic,
        )
    }

    /// 与 `resolve_robust_candidate_against_common_reference_with_policy` 相同，但显式选择“无候选
    /// 跨全部扰动 within”时的回退策略：默认 `NominalSelection` 保持旧行为；`BestEffortMargin` 在
    /// nominal 有选中候选时返回跨全部扰动最差余量最大的真实 eligible 候选，并置
    /// `outcome=BestEffortMargin`、`all_perturbed_trials_within_internal_acoustic_limits=false`，
    /// 仍不冒充 `RobustCandidate`、不改 FIR/守卫/选择；nominal 本身无选中时两者都回退参考基线。
    #[allow(clippy::too_many_arguments)]
    pub fn resolve_robust_candidate_against_common_reference_with_fallback_policy(
        &self,
        cfg: &DualRateConfig,
        xover: &Crossover,
        reference_profile_index: usize,
        policy: CommonReferenceAdmissionPolicy,
        fallback_policy: RobustFallbackPolicy,
        perturbed_plants: &[PlantSet],
        acoustic: &AcousticReferenceCheckOptions,
    ) -> Result<AdaptiveRobustCommonReferenceResolution> {
        self.resolve_robust_candidate_against_common_reference_with_fallback_policy_and_guard_tolerance(
            cfg,
            xover,
            reference_profile_index,
            policy,
            fallback_policy,
            CommonReferenceGuardTolerance::default(),
            perturbed_plants,
            acoustic,
        )
    }

    /// 与 `resolve_robust_candidate_against_common_reference_with_fallback_policy` 相同，但在
    /// nominal 公共参考准入（及随后稳健候选资格）上使用显式名义守卫容差；零容差逐值等价旧
    /// 严格路径。扰动测试后的 within/余量仍按绝对内部声学线判定，不会把带容差 nominal 入选
    /// 声称为 RobustCandidate（仍需跨全部扰动 within）。
    #[allow(clippy::too_many_arguments)]
    pub fn resolve_robust_candidate_against_common_reference_with_fallback_policy_and_guard_tolerance(
        &self,
        cfg: &DualRateConfig,
        xover: &Crossover,
        reference_profile_index: usize,
        policy: CommonReferenceAdmissionPolicy,
        fallback_policy: RobustFallbackPolicy,
        guard_tolerance: CommonReferenceGuardTolerance,
        perturbed_plants: &[PlantSet],
        acoustic: &AcousticReferenceCheckOptions,
    ) -> Result<AdaptiveRobustCommonReferenceResolution> {
        let guard_tolerance = guard_tolerance.validate()?;
        ensure!(
            !perturbed_plants.is_empty(),
            "稳健解析至少需要一个扰动 plant"
        );
        let nominal_selection = self
            .select_all_trials_against_common_reference_with_policy_and_guard_tolerance(
                reference_profile_index,
                policy,
                guard_tolerance,
            )?;
        let baseline_artifact = self
            .artifact_at_trial_coordinates(
                reference_profile_index,
                PreResponseTrialStage::Baseline,
                None,
                None,
            )?
            .clone();
        let mut baseline_audits = Vec::with_capacity(perturbed_plants.len());
        for perturbed in perturbed_plants {
            baseline_audits.push(audit_compromise_hf_fir_acoustically(
                cfg,
                xover,
                perturbed,
                &baseline_artifact,
                acoustic,
            )?);
        }
        let reference_baseline_robustness =
            PerturbedPlantAcousticSummary::from_audits(&baseline_audits)?;
        let mut robust_candidates = Vec::new();
        for evaluation in &nominal_selection.evaluations {
            if !evaluation.eligible {
                continue;
            }
            let artifact = self.artifact_at_trial_coordinates(
                evaluation.profile_index,
                evaluation.stage,
                evaluation.strength_index,
                evaluation.target_index,
            )?;
            let nominal_cost = evaluation
                .weighted_cost_db
                .ok_or_else(|| anyhow::anyhow!("eligible 公共参考候选缺少已实算加权 cost"))?;
            ensure!(
                nominal_cost.is_finite() && nominal_cost == artifact.compromise.weighted_cost_db,
                "eligible 候选的加权 cost 与真实产物不一致"
            );
            let mut audits = Vec::with_capacity(perturbed_plants.len());
            for perturbed in perturbed_plants {
                audits.push(audit_compromise_hf_fir_acoustically(
                    cfg, xover, perturbed, artifact, acoustic,
                )?);
            }
            robust_candidates.push(AdaptiveRobustCandidateEvaluation {
                profile_index: evaluation.profile_index,
                label: evaluation.label.clone(),
                stage: evaluation.stage,
                strength_index: evaluation.strength_index,
                target_index: evaluation.target_index,
                weighted_cost_db: nominal_cost,
                robustness: PerturbedPlantAcousticSummary::from_audits(&audits)?,
            });
        }
        robust_candidates.sort_by(|left, right| {
            right
                .robustness
                .worst_internal_acoustic_margin_db
                .total_cmp(&left.robustness.worst_internal_acoustic_margin_db)
                .then_with(|| left.weighted_cost_db.total_cmp(&right.weighted_cost_db))
        });
        let robust_choice =
            decide_robust_selection(&nominal_selection, &robust_candidates, fallback_policy);
        let nominal_within = nominal_selection.selected_profile_index.is_some()
            || nominal_selection.reference_within_internal_acoustic_limits;
        if let Some(best) = robust_choice.robust_candidate_index {
            let best = &robust_candidates[best];
            let artifact = self
                .artifact_at_trial_coordinates(
                    best.profile_index,
                    best.stage,
                    best.strength_index,
                    best.target_index,
                )?
                .clone();
            return Ok(AdaptiveRobustCommonReferenceResolution {
                nominal_selection,
                reference_baseline_robustness,
                outcome: robust_choice.outcome,
                selected_profile_index: Some(best.profile_index),
                selected_label: Some(best.label.clone()),
                selected_stage: Some(best.stage),
                selected_strength_index: best.strength_index,
                selected_target_index: best.target_index,
                selected_nominal_weighted_cost_db: Some(best.weighted_cost_db),
                fallback_to_reference_baseline: false,
                nominal_within_internal_acoustic_limits: nominal_within,
                all_perturbed_trials_within_internal_acoustic_limits: best
                    .robustness
                    .all_within_internal_acoustic_limits,
                resolved_robustness: best.robustness.clone(),
                robust_candidates: robust_candidates.clone(),
                resolved_artifact: artifact,
            });
        }
        if let Some(nominal_index) = robust_choice.nominal_candidate_index {
            let chosen = &robust_candidates[nominal_index];
            let profile_index = chosen.profile_index;
            let stage = chosen.stage;
            let label = chosen.label.clone();
            let cost = chosen.weighted_cost_db;
            // 没有任何 eligible 候选跨全部扰动 within：不伪造稳健升级，也不把已合格的
            // nominal 选中候选替换为更差的参考基线；保留按扰动余量排序的全部审计供调用方判断。
            let artifact = self
                .artifact_at_trial_coordinates(
                    profile_index,
                    stage,
                    chosen.strength_index,
                    chosen.target_index,
                )?
                .clone();
            return Ok(AdaptiveRobustCommonReferenceResolution {
                nominal_selection,
                reference_baseline_robustness,
                outcome: robust_choice.outcome,
                selected_profile_index: Some(profile_index),
                selected_label: Some(label),
                selected_stage: Some(stage),
                selected_strength_index: chosen.strength_index,
                selected_target_index: chosen.target_index,
                selected_nominal_weighted_cost_db: Some(cost),
                fallback_to_reference_baseline: false,
                nominal_within_internal_acoustic_limits: nominal_within,
                all_perturbed_trials_within_internal_acoustic_limits: chosen
                    .robustness
                    .all_within_internal_acoustic_limits,
                resolved_robustness: chosen.robustness.clone(),
                robust_candidates: robust_candidates.clone(),
                resolved_artifact: artifact,
            });
        }
        let baseline_all_within = reference_baseline_robustness.all_within_internal_acoustic_limits;
        Ok(AdaptiveRobustCommonReferenceResolution {
            nominal_selection,
            reference_baseline_robustness: reference_baseline_robustness.clone(),
            outcome: robust_choice.outcome,
            selected_profile_index: None,
            selected_label: None,
            selected_stage: None,
            selected_strength_index: None,
            selected_target_index: None,
            selected_nominal_weighted_cost_db: None,
            fallback_to_reference_baseline: true,
            nominal_within_internal_acoustic_limits: nominal_within,
            all_perturbed_trials_within_internal_acoustic_limits: baseline_all_within,
            resolved_robustness: reference_baseline_robustness,
            robust_candidates,
            resolved_artifact: baseline_artifact,
        })
    }

    /// 显式扫描把每个 profile 的保留基线轮流作为公共参考时的稳健解析结果（按参考 profile 索引升序）。
    /// 复用同一已算 result 与扰动 plant 集合，不重新求解/不改 FIR；每个参考独立按同一 `policy`/
    /// `fallback_policy` 判定是否升级 RobustCandidate、保留 nominal 或回退参考基线，绝不跨参考混选
    /// 候选或伪造全过。仅研究接口；扰动仍是合成压力测试，非实测/生产默认/Dirac。
    #[allow(clippy::too_many_arguments)]
    pub fn resolve_robust_candidate_scanning_reference_profiles_with_policy(
        &self,
        cfg: &DualRateConfig,
        xover: &Crossover,
        policy: CommonReferenceAdmissionPolicy,
        fallback_policy: RobustFallbackPolicy,
        perturbed_plants: &[PlantSet],
        acoustic: &AcousticReferenceCheckOptions,
    ) -> Result<Vec<AdaptiveRobustCommonReferenceResolution>> {
        self.resolve_robust_candidate_scanning_reference_profiles_with_policy_and_guard_tolerance(
            cfg,
            xover,
            policy,
            fallback_policy,
            CommonReferenceGuardTolerance::default(),
            perturbed_plants,
            acoustic,
        )
    }

    /// 与 `resolve_robust_candidate_scanning_reference_profiles_with_policy` 相同，但每个参考
    /// 都使用同一显式名义守卫容差；零容差逐值等价旧严格路径。
    #[allow(clippy::too_many_arguments)]
    pub fn resolve_robust_candidate_scanning_reference_profiles_with_policy_and_guard_tolerance(
        &self,
        cfg: &DualRateConfig,
        xover: &Crossover,
        policy: CommonReferenceAdmissionPolicy,
        fallback_policy: RobustFallbackPolicy,
        guard_tolerance: CommonReferenceGuardTolerance,
        perturbed_plants: &[PlantSet],
        acoustic: &AcousticReferenceCheckOptions,
    ) -> Result<Vec<AdaptiveRobustCommonReferenceResolution>> {
        ensure!(
            !self.profiles.is_empty(),
            "稳健参考扫描至少需要一个 profile"
        );
        ensure!(
            !perturbed_plants.is_empty(),
            "稳健参考扫描至少需要一个扰动 plant"
        );
        guard_tolerance.validate()?;
        let mut resolutions = Vec::with_capacity(self.profiles.len());
        for reference_profile_index in 0..self.profiles.len() {
            resolutions.push(
                self.resolve_robust_candidate_against_common_reference_with_fallback_policy_and_guard_tolerance(
                    cfg,
                    xover,
                    reference_profile_index,
                    policy,
                    fallback_policy,
                    guard_tolerance,
                    perturbed_plants,
                    acoustic,
                )?,
            );
        }
        Ok(resolutions)
    }
}

/// 显式参考选择策略：只使用调用方给定参考（不扫描），或扫描全部参考后按
/// `select_best_robust_resolution_index` 的规则择优。它只决定选哪一项参考解析，不改变解析结果/FIR。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum RobustReferenceChoice {
    SelectedReference,
    BestInScan,
}

/// 从扫描得到的多参考稳健解析结果中按显式“最优最差余量”准则选出使用哪一项（只返回索引，
/// 不修改任何结果/FIR）：优先 `outcome=RobustCandidate`（跨全部扰动 within）；否则取
/// `resolved_robustness.worst_internal_acoustic_margin_db` 最大者；余量相等取
/// `selected_nominal_weighted_cost_db` 较小者（None 视为无穷大不优先）；仍相等保留较小参考索引。
/// 空切片返回 None。它只是合成压力研究的选择辅助，不代表实测/生产默认/Dirac 认证。
pub fn select_best_robust_resolution_index(
    resolutions: &[AdaptiveRobustCommonReferenceResolution],
) -> Option<usize> {
    let mut best: Option<usize> = None;
    for (index, resolution) in resolutions.iter().enumerate() {
        let Some(best_index) = best else {
            best = Some(index);
            continue;
        };
        let current = &resolutions[best_index];
        let candidate_is_robust = resolution.outcome == RobustSelectionOutcome::RobustCandidate;
        let current_is_robust = current.outcome == RobustSelectionOutcome::RobustCandidate;
        let better = if candidate_is_robust != current_is_robust {
            candidate_is_robust
        } else {
            let margin = resolution
                .resolved_robustness
                .worst_internal_acoustic_margin_db;
            let current_margin = current
                .resolved_robustness
                .worst_internal_acoustic_margin_db;
            match margin.total_cmp(&current_margin) {
                std::cmp::Ordering::Greater => true,
                std::cmp::Ordering::Less => false,
                std::cmp::Ordering::Equal => {
                    let cost = resolution
                        .selected_nominal_weighted_cost_db
                        .unwrap_or(f64::INFINITY);
                    let current_cost = current
                        .selected_nominal_weighted_cost_db
                        .unwrap_or(f64::INFINITY);
                    cost.total_cmp(&current_cost) == std::cmp::Ordering::Less
                }
            }
        };
        if better {
            best = Some(index);
        }
    }
    best
}

/// 按显式参考选择策略返回 `resolutions` 中的索引：`SelectedReference` 原样返回合法给定索引
/// （不因其他参考更优而改变）；`BestInScan` 委托 `select_best_robust_resolution_index`。
/// 空切片或索引越界返回 None。只做索引选择，不改解析结果/FIR，非生产默认。
pub fn select_robust_resolution_index(
    resolutions: &[AdaptiveRobustCommonReferenceResolution],
    reference_choice: RobustReferenceChoice,
    selected_reference_index: usize,
) -> Option<usize> {
    match reference_choice {
        RobustReferenceChoice::SelectedReference => resolutions
            .get(selected_reference_index)
            .map(|_| selected_reference_index),
        RobustReferenceChoice::BestInScan => select_best_robust_resolution_index(resolutions),
    }
}

/// 稳健解析的显式策略配置：把公共参考准入、无全过时的回退、参考选择（给定参考或扫描择优）
/// 与名义守卫容差集中为一个显式值，供探针/后续产品接入复用。默认值保持历史严格口径：
/// RequireQualifiedReference + NominalSelection + SelectedReference + 零容差；只读取已算结果，
/// 不重新优化、不改 FIR，也不把未全过候选称为 RobustCandidate。
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RobustResolutionPolicy {
    pub admission_policy: CommonReferenceAdmissionPolicy,
    pub fallback_policy: RobustFallbackPolicy,
    pub reference_choice: RobustReferenceChoice,
    pub guard_tolerance: CommonReferenceGuardTolerance,
}

impl Default for RobustResolutionPolicy {
    fn default() -> Self {
        Self {
            admission_policy: CommonReferenceAdmissionPolicy::RequireQualifiedReference,
            fallback_policy: RobustFallbackPolicy::NominalSelection,
            reference_choice: RobustReferenceChoice::SelectedReference,
            guard_tolerance: CommonReferenceGuardTolerance::default(),
        }
    }
}

impl RobustResolutionPolicy {
    /// 显式“参考恢复 + 扫描择优 + 余量回退”预设：当调用方指定的公共参考基线自身未过内部线时，
    /// 仍接纳自身合格且相对参考通过全部非回归守卫的候选（RequireQualifiedCandidate），扫描全部
    /// 参考并按最差余量规则选参考，无全过候选时返回 nominal eligible 中余量最佳者
    /// （BestEffortMargin，仍标 all_perturbed=false、非 RobustCandidate）。零名义容差；仅为显式
    /// opt-in 恢复预设，不改变默认严格策略，也不代表实测/生产/Dirac 认证。
    pub fn reference_recovery_best_effort() -> Self {
        Self {
            admission_policy: CommonReferenceAdmissionPolicy::RequireQualifiedCandidate,
            fallback_policy: RobustFallbackPolicy::BestEffortMargin,
            reference_choice: RobustReferenceChoice::BestInScan,
            guard_tolerance: CommonReferenceGuardTolerance::default(),
        }
    }
}

impl AdaptivePreResponseResult {
    /// 用一个显式策略配置解析稳健候选，返回 (实际采用的参考 profile 索引, 该参考的稳健解析)。
    /// SelectedReference 只解析给定参考、不扫描；BestInScan 扫描全部参考后按
    /// select_best_robust_resolution_index 规则选择（先 RobustCandidate、再最差余量、
    /// selected nominal cost、较早参考）。默认策略与旧严格入口逐值等价；容差先经统一校验。
    #[allow(clippy::too_many_arguments)]
    pub fn resolve_robust_candidate_with_policy_config(
        &self,
        cfg: &DualRateConfig,
        xover: &Crossover,
        reference_profile_index: usize,
        policy: RobustResolutionPolicy,
        perturbed_plants: &[PlantSet],
        acoustic: &AcousticReferenceCheckOptions,
    ) -> Result<(usize, AdaptiveRobustCommonReferenceResolution)> {
        policy.guard_tolerance.validate()?;
        match policy.reference_choice {
            RobustReferenceChoice::SelectedReference => {
                let resolution = self
                    .resolve_robust_candidate_against_common_reference_with_fallback_policy_and_guard_tolerance(
                        cfg,
                        xover,
                        reference_profile_index,
                        policy.admission_policy,
                        policy.fallback_policy,
                        policy.guard_tolerance,
                        perturbed_plants,
                        acoustic,
                    )?;
                Ok((reference_profile_index, resolution))
            }
            RobustReferenceChoice::BestInScan => {
                let mut resolutions = self
                    .resolve_robust_candidate_scanning_reference_profiles_with_policy_and_guard_tolerance(
                        cfg,
                        xover,
                        policy.admission_policy,
                        policy.fallback_policy,
                        policy.guard_tolerance,
                        perturbed_plants,
                        acoustic,
                    )?;
                let chosen = select_robust_resolution_index(
                    &resolutions,
                    RobustReferenceChoice::BestInScan,
                    reference_profile_index,
                )
                .ok_or_else(|| anyhow::anyhow!("参考扫描没有可用的稳健解析结果"))?;
                Ok((chosen, resolutions.swap_remove(chosen)))
            }
        }
    }
}

/// 稳健选择的纯决策结果：决定选中扰动最优候选、保留 nominal 选中候选，还是回退参考基线。
struct RobustSelectionDecision {
    outcome: RobustSelectionOutcome,
    robust_candidate_index: Option<usize>,
    nominal_candidate_index: Option<usize>,
}

/// 只依赖已排序的扰动审计结果与 nominal 选择判定的决策逻辑（不重新审计/不取 FIR），
/// 便于单元测试验证三种结局及“不伪造稳健升级”的边界。
fn decide_robust_selection(
    nominal_selection: &AdaptiveAllTrialsCommonReferenceSelection,
    robust_candidates: &[AdaptiveRobustCandidateEvaluation],
    fallback_policy: RobustFallbackPolicy,
) -> RobustSelectionDecision {
    let robust_candidate_index = robust_candidates
        .iter()
        .position(|candidate| candidate.robustness.all_within_internal_acoustic_limits);
    if let Some(index) = robust_candidate_index {
        return RobustSelectionDecision {
            outcome: RobustSelectionOutcome::RobustCandidate,
            robust_candidate_index: Some(index),
            nominal_candidate_index: None,
        };
    }
    if fallback_policy == RobustFallbackPolicy::BestEffortMargin
        && nominal_selection.selected_profile_index.is_some()
        && !robust_candidates.is_empty()
    {
        return RobustSelectionDecision {
            outcome: RobustSelectionOutcome::BestEffortMargin,
            robust_candidate_index: Some(0),
            nominal_candidate_index: None,
        };
    }
    let nominal_candidate_index = if let (Some(profile_index), Some(stage)) = (
        nominal_selection.selected_profile_index,
        nominal_selection.selected_stage,
    ) {
        robust_candidates.iter().position(|candidate| {
            candidate.profile_index == profile_index
                && candidate.stage == stage
                && candidate.strength_index == nominal_selection.selected_strength_index
                && candidate.target_index == nominal_selection.selected_target_weight_index
        })
    } else {
        None
    };
    let outcome = if nominal_candidate_index.is_some() {
        RobustSelectionOutcome::NominalCandidate
    } else {
        RobustSelectionOutcome::ReferenceBaselineFallback
    };
    RobustSelectionDecision {
        outcome,
        robust_candidate_index: None,
        nominal_candidate_index,
    }
}

/// 公共参考策略解析后的最终 FIR：`selection.artifact` 为 Some 时 `resolved_artifact` 是同一
/// eligible 候选；为 None 时保留参考 profile 的基线 artifact 并标记回退。
#[derive(Clone, Debug, Serialize)]
pub struct AdaptiveCommonReferenceResolution {
    pub selection: AdaptiveAllTrialsCommonReferenceSelection,
    pub resolved_artifact: CompromiseHfFirArtifact,
    pub fallback_to_reference_baseline: bool,
    pub within_internal_acoustic_limits: bool,
}

/// 某个 eligible 公共参考候选在一组扰动 plant 上的真实声学时域审计与 nominal 加权 cost。
#[derive(Clone, Debug, Serialize)]
pub struct AdaptiveRobustCandidateEvaluation {
    pub profile_index: usize,
    pub label: String,
    pub stage: PreResponseTrialStage,
    pub strength_index: Option<usize>,
    pub target_index: Option<usize>,
    pub weighted_cost_db: f64,
    pub robustness: PerturbedPlantAcousticSummary,
}

/// 显式稳健解析在没有任何候选跨全部扰动 within 时的回退策略（只影响 opt-in 解析）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RobustFallbackPolicy {
    /// 默认：保留名义公共参考策略选中的候选（`NominalCandidate`）；名义无选中则回退参考基线。
    NominalSelection,
    /// 若名义策略有选中候选但无跨全部扰动 within 候选，显式返回按扰动最差余量排序的第一名
    /// （`BestEffortMargin`），仍如实标记 `all_perturbed_trials_within_internal_acoustic_limits=false`，
    /// 不冒充 `RobustCandidate`；名义无选中时仍回退参考基线。
    BestEffortMargin,
}

/// 显式稳健解析最终选中的是哪一类真实产物。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum RobustSelectionOutcome {
    /// 存在跨全部扰动的 within 候选，选中了扰动最差余量最大者。
    RobustCandidate,
    /// 没有任何 eligible 候选跨全部扰动 within：不伪造稳健升级，保留 nominal 选中候选的真实 FIR。
    NominalCandidate,
    /// 显式 `BestEffortMargin` 回退：没有全过候选，但返回 nominal eligible 中扰动最差余量最大的
    /// 真实 FIR；`all_perturbed_trials_within_internal_acoustic_limits` 必为 false。
    BestEffortMargin,
    /// nominal 策略本身没有选中候选（例如严格参考不合格且无合格候选），回退参考基线真实 FIR。
    ReferenceBaselineFallback,
}

/// 显式稳健解析结果：按扰动最差内部线余量对 eligible 候选排序，只有扰动余量全部 > 0
/// （全部 trial within）的最佳候选才入选（`outcome=RobustCandidate`）；否则保留 nominal 策略的
/// 选中候选（`NominalCandidate`），nominal 本身无选中则回退参考基线（`ReferenceBaselineFallback`）。
/// `resolved_robustness`、`all_perturbed_trials_within_internal_acoustic_limits` 与 `resolved_artifact`
/// 始终对应实际解析出的真实产物；`nominal_within_internal_acoustic_limits` 仅表示 nominal 内部线。
/// 仍只是合成压力研究接口，不是实测/生产/Dirac 认证。
#[derive(Clone, Debug, Serialize)]
pub struct AdaptiveRobustCommonReferenceResolution {
    pub nominal_selection: AdaptiveAllTrialsCommonReferenceSelection,
    pub reference_baseline_robustness: PerturbedPlantAcousticSummary,
    pub outcome: RobustSelectionOutcome,
    pub selected_profile_index: Option<usize>,
    pub selected_label: Option<String>,
    pub selected_stage: Option<PreResponseTrialStage>,
    pub selected_strength_index: Option<usize>,
    pub selected_target_index: Option<usize>,
    pub selected_nominal_weighted_cost_db: Option<f64>,
    pub fallback_to_reference_baseline: bool,
    pub nominal_within_internal_acoustic_limits: bool,
    pub all_perturbed_trials_within_internal_acoustic_limits: bool,
    pub resolved_robustness: PerturbedPlantAcousticSummary,
    pub robust_candidates: Vec<AdaptiveRobustCandidateEvaluation>,
    pub resolved_artifact: CompromiseHfFirArtifact,
}

/// 按 portfolio 坐标解析保留型试验对应的真实指标记录；坐标形状、阶段不匹配或越界返回 None。
fn trial_by_candidate_coordinates<'a>(
    search: &'a AutomaticPreResponseSearchResult,
    candidate: &PreResponseTrialArtifact,
) -> Option<&'a PreResponseTrial> {
    match candidate.stage {
        PreResponseTrialStage::Baseline => {
            if candidate.strength_index.is_some() || candidate.target_index.is_some() {
                return None;
            }
            (search.baseline.stage == PreResponseTrialStage::Baseline).then_some(&search.baseline)
        }
        PreResponseTrialStage::Exploration => {
            let strength_index = candidate.strength_index?;
            if candidate.target_index.is_some() {
                return None;
            }
            let attempt = search.attempts.get(strength_index)?;
            (attempt.exploration.stage == PreResponseTrialStage::Exploration)
                .then_some(&attempt.exploration)
        }
        PreResponseTrialStage::TargetedRefinement => {
            let strength_index = candidate.strength_index?;
            let target_index = candidate.target_index?;
            let attempt = search.attempts.get(strength_index)?;
            let refinement = attempt.refinements.get(target_index)?;
            (refinement.trial.stage == PreResponseTrialStage::TargetedRefinement)
                .then_some(&refinement.trial)
        }
    }
}

/// 按选定逐座指标比较探索轮与真实基线，返回任何可辨退化的座位（固定数值容差，不是用户门槛）。
fn pre_response_metric_regressed_positions(
    baseline: &AcousticCompromiseAudit,
    exploration: &AcousticCompromiseAudit,
    metric: impl Fn(&crate::selected_plan_time_domain::AcousticReferenceReport) -> f64,
    metric_name: &str,
) -> Result<Vec<usize>> {
    ensure!(
        baseline.positions.len() >= 2 && baseline.positions.len() == exploration.positions.len(),
        "逐座回退检测要求两轮完整同座位数审计"
    );
    let count = baseline.positions.len();
    let mut baseline_by_pos = vec![f64::NAN; count];
    let mut exploration_by_pos = vec![f64::NAN; count];
    for report in &baseline.positions {
        ensure!(
            report.reference_position < count
                && baseline_by_pos[report.reference_position].is_nan(),
            "基线审计座位索引越界或重复"
        );
        baseline_by_pos[report.reference_position] = metric(report);
    }
    for report in &exploration.positions {
        ensure!(
            report.reference_position < count
                && exploration_by_pos[report.reference_position].is_nan(),
            "探索审计座位索引越界或重复"
        );
        exploration_by_pos[report.reference_position] = metric(report);
    }
    ensure!(
        baseline_by_pos.iter().all(|v| v.is_finite())
            && exploration_by_pos.iter().all(|v| v.is_finite()),
        "逐座回退检测的{}指标非有限或未覆盖全部座位",
        metric_name
    );
    Ok((0..count)
        .filter(|&p| exploration_by_pos[p] > baseline_by_pos[p] + 1e-9)
        .collect())
}

/// 相对真实基线的逐座峰前能量回退（升序）。
fn pre_response_energy_regressed_positions(
    baseline: &AcousticCompromiseAudit,
    exploration: &AcousticCompromiseAudit,
) -> Result<Vec<usize>> {
    pre_response_metric_regressed_positions(
        baseline,
        exploration,
        |report| report.max_pre_energy_db,
        "能量",
    )
}

/// 相对真实基线的逐座峰前瞬时峰值回退（升序）；守卫同时检查峰值与能量，
/// 只按能量触发细化会漏掉仅峰值退化的座位。
fn pre_response_peak_regressed_positions(
    baseline: &AcousticCompromiseAudit,
    exploration: &AcousticCompromiseAudit,
) -> Result<Vec<usize>> {
    pre_response_metric_regressed_positions(
        baseline,
        exploration,
        |report| report.max_pre_peak_db,
        "峰值",
    )
}

/// 候选相对给定公共参考基线的逐座峰前能量/峰值回退并集（升序）；用于显式 opt-in 的公共
/// 参考细化，把“相对自身 profile 基线无回退、相对公共参考基线有回退”的座位也纳入定向 mask。
fn reference_regressed_positions(
    reference_baseline: &AcousticCompromiseAudit,
    candidate: &AcousticCompromiseAudit,
) -> Result<Vec<usize>> {
    let energy = pre_response_energy_regressed_positions(reference_baseline, candidate)?;
    let peak = pre_response_peak_regressed_positions(reference_baseline, candidate)?;
    Ok(union_regressed_positions(&energy, &peak))
}

/// 候选相对公共参考基线在给定回退座位上的最大峰前能量/峰值回退幅度（dB，正数或 0）。
/// 仅用于残余参考细化挑选初始候选与记录，不改变守卫、容差或门槛。
/// 从参考基线审计提取逐座峰前能量比目标（`max_pre_energy_db`，升序座位）；供归一化比值罚项
/// 仅对高于参考的座位施加 hinge。要求完整覆盖且全部有限，不引入用户门槛。
fn pre_response_energy_ratio_targets_db(
    reference_baseline: &AcousticCompromiseAudit,
    n_positions: usize,
) -> Result<Vec<f64>> {
    ensure!(
        n_positions > 0 && reference_baseline.positions.len() == n_positions,
        "峰前能量比参考目标要求完整同座位数审计"
    );
    let mut targets = vec![f64::NAN; n_positions];
    for report in &reference_baseline.positions {
        ensure!(
            report.reference_position < n_positions && targets[report.reference_position].is_nan(),
            "峰前能量比参考目标座位索引越界或重复"
        );
        ensure!(
            report.max_pre_energy_db.is_finite(),
            "峰前能量比参考目标非有限"
        );
        targets[report.reference_position] = report.max_pre_energy_db;
    }
    ensure!(
        targets.iter().all(|value| value.is_finite()),
        "峰前能量比参考目标未覆盖全部座位"
    );
    Ok(targets)
}

fn reference_regression_max_excess_db(
    reference_baseline: &AcousticCompromiseAudit,
    candidate: &AcousticCompromiseAudit,
    positions: &[usize],
) -> Result<f64> {
    if positions.is_empty() {
        return Ok(0.0);
    }
    ensure!(
        reference_baseline.positions.len() >= 2
            && reference_baseline.positions.len() == candidate.positions.len(),
        "逐座回退幅度检测要求两轮完整同座位数审计"
    );
    let count = reference_baseline.positions.len();
    let mut reference_energy = vec![f64::NAN; count];
    let mut reference_peak = vec![f64::NAN; count];
    let mut candidate_energy = vec![f64::NAN; count];
    let mut candidate_peak = vec![f64::NAN; count];
    for report in &reference_baseline.positions {
        ensure!(
            report.reference_position < count
                && reference_energy[report.reference_position].is_nan(),
            "参考基线审计座位索引越界或重复"
        );
        reference_energy[report.reference_position] = report.max_pre_energy_db;
        reference_peak[report.reference_position] = report.max_pre_peak_db;
    }
    for report in &candidate.positions {
        ensure!(
            report.reference_position < count
                && candidate_energy[report.reference_position].is_nan(),
            "候选审计座位索引越界或重复"
        );
        candidate_energy[report.reference_position] = report.max_pre_energy_db;
        candidate_peak[report.reference_position] = report.max_pre_peak_db;
    }
    ensure!(
        reference_energy.iter().all(|value| value.is_finite())
            && reference_peak.iter().all(|value| value.is_finite())
            && candidate_energy.iter().all(|value| value.is_finite())
            && candidate_peak.iter().all(|value| value.is_finite()),
        "逐座回退幅度检测的峰前指标非有限或未覆盖全部座位"
    );
    let mut max_excess = 0.0f64;
    for &position in positions {
        ensure!(position < count, "逐座回退幅度检测座位索引越界");
        max_excess = max_excess
            .max(candidate_energy[position] - reference_energy[position])
            .max(candidate_peak[position] - reference_peak[position]);
    }
    ensure!(max_excess.is_finite(), "逐座回退幅度非有限");
    Ok(max_excess)
}

/// 合并能量与峰值回退座位并去重升序，用作同一次定向二次重算的掩码。
fn union_regressed_positions(energy: &[usize], peak: &[usize]) -> Vec<usize> {
    let mut positions = energy.to_vec();
    positions.extend_from_slice(peak);
    positions.sort_unstable();
    positions.dedup();
    positions
}

/// 跨一组扰动 plant 的审计，返回至少越过一次显式内部线的座位索引（按升序）。峰前瞬时或
/// 峰前能量任一严格大于对应内部线即纳入（等于线内）；要求审计非空、座位数一致、逐审计座位
/// 索引不越界/不重复/全覆盖且指标有限。仅作扰动引导候选生成的风险座位选择，不改变审计/名义
/// 守卫，也不代表实测或 Dirac 认证。
/// 跨一组扰动 plant 的审计，逐座位返回“峰前瞬时/能量越过对应内部线的最大超出量(dB)”，
/// 未越线时为负；要求审计非空、座位数一致、逐审计座位不越界/不重复/全覆盖且指标有限。
/// 仅作扰动引导候选生成的风险/严重度选择，不改变审计/名义守卫或实测/Dirac 结论。
fn perturbation_risk_excess_by_position(
    audits: &[AcousticCompromiseAudit],
    limit_peak_db: f64,
    limit_energy_db: f64,
) -> Result<Vec<f64>> {
    ensure!(!audits.is_empty(), "扰动引导细化至少需要一个扰动审计");
    ensure!(
        limit_peak_db.is_finite() && limit_energy_db.is_finite(),
        "扰动引导细化内部线必须有限"
    );
    let count = audits[0].positions.len();
    ensure!(
        count > 0 && audits.iter().all(|audit| audit.positions.len() == count),
        "扰动引导细化审计座位数不一致"
    );
    let mut excess = vec![f64::NEG_INFINITY; count];
    for audit in audits {
        let mut seen = vec![false; count];
        for report in &audit.positions {
            let position = report.reference_position;
            ensure!(
                position < count && !seen[position],
                "扰动引导细化审计座位索引越界或重复"
            );
            seen[position] = true;
            ensure!(
                report.max_pre_peak_db.is_finite() && report.max_pre_energy_db.is_finite(),
                "扰动引导细化审计指标非有限"
            );
            let over = (report.max_pre_peak_db - limit_peak_db)
                .max(report.max_pre_energy_db - limit_energy_db);
            if over > excess[position] {
                excess[position] = over;
            }
        }
        ensure!(
            seen.iter().all(|seen| *seen),
            "扰动引导细化审计未覆盖全部座位"
        );
    }
    ensure!(
        excess.iter().all(|value| value.is_finite()),
        "扰动引导细化座位超出量非有限"
    );
    Ok(excess)
}

/// 至少越过一次显式内部线的座位索引（按升序）。仅作扰动引导候选生成的风险座位选择，
/// 不改变审计/名义守卫，也不代表实测或 Dirac 认证。
fn perturbation_risk_energy_positions(
    audits: &[AcousticCompromiseAudit],
    limit_peak_db: f64,
    limit_energy_db: f64,
) -> Result<Vec<usize>> {
    let excess = perturbation_risk_excess_by_position(audits, limit_peak_db, limit_energy_db)?;
    Ok(excess
        .iter()
        .enumerate()
        .filter(|(_, value)| **value > 0.0)
        .map(|(position, _)| position)
        .collect())
}

/// 越线最严重的风险座位（最大超出量；并列取较小座位索引）；无越线座位返回 None。
fn perturbation_worst_risk_position(
    audits: &[AcousticCompromiseAudit],
    limit_peak_db: f64,
    limit_energy_db: f64,
) -> Result<Option<usize>> {
    let excess = perturbation_risk_excess_by_position(audits, limit_peak_db, limit_energy_db)?;
    let mut worst = None;
    for (position, value) in excess.iter().enumerate() {
        if *value > 0.0 && worst.is_none_or(|index: usize| *value > excess[index]) {
            worst = Some(position);
        }
    }
    Ok(worst)
}

/// 逐参考位核对两轮审计；任一座位缺失、重复、非有限，或任一座位的峰前瞬时/能量比真实基线
/// 可辨退化（超过固定1e-12数值容差加显式容差）即不合格。不能用其他座位的改善掩盖某一座位的退化。
fn acoustic_audit_per_position_nonregression_with_tolerance(
    base: &AcousticCompromiseAudit,
    candidate: &AcousticCompromiseAudit,
    pre_response_tolerance_db: f64,
) -> bool {
    if base.positions.is_empty() || base.positions.len() != candidate.positions.len() {
        return false;
    }
    for (index, base_pos) in base.positions.iter().enumerate() {
        if !base_pos.max_pre_peak_db.is_finite() || !base_pos.max_pre_energy_db.is_finite() {
            return false;
        }
        if base.positions[..index]
            .iter()
            .any(|earlier| earlier.reference_position == base_pos.reference_position)
        {
            return false;
        }
        let mut matched = None;
        for candidate_pos in &candidate.positions {
            if candidate_pos.reference_position == base_pos.reference_position {
                if matched.is_some() {
                    return false;
                }
                matched = Some(candidate_pos);
            }
        }
        let Some(candidate_pos) = matched else {
            return false;
        };
        if !candidate_pos.max_pre_peak_db.is_finite()
            || !candidate_pos.max_pre_energy_db.is_finite()
            || candidate_pos.max_pre_peak_db
                > base_pos.max_pre_peak_db + pre_response_tolerance_db + 1e-12
            || candidate_pos.max_pre_energy_db
                > base_pos.max_pre_energy_db + pre_response_tolerance_db + 1e-12
        {
            return false;
        }
    }
    true
}

/// 皇帝位为频率折中的主锚：候选参考位必须恰好有一个且带有可辨的带内均值幅度误差与
/// 复数RMS误差，两项均不得高于真实基线（固定1e-12数值容差）。其他座位的加权改善不能
/// 抵消主锚自身的可辨退化；缺少/重复参考位或非有限值一律不合格。
fn reference_frequency_nonregression(
    base: &PreResponseTrial,
    candidate: &PreResponseTrial,
    tolerance_db: f64,
) -> bool {
    fn reference_metrics(trial: &PreResponseTrial) -> Option<(f64, f64)> {
        let mut references = trial
            .compromise
            .positions
            .iter()
            .filter(|position| position.is_reference);
        let reference = references.next()?;
        if references.next().is_some()
            || reference.position_index != trial.compromise.reference_position
            || !reference.magnitude_mean_abs_dev_db.is_finite()
            || !reference.complex_rms_err_db.is_finite()
        {
            return None;
        }
        Some((
            reference.magnitude_mean_abs_dev_db,
            reference.complex_rms_err_db,
        ))
    }
    let (Some((base_magnitude, base_complex)), Some((candidate_magnitude, candidate_complex))) =
        (reference_metrics(base), reference_metrics(candidate))
    else {
        return false;
    };
    candidate_magnitude <= base_magnitude + tolerance_db + 1e-12
        && candidate_complex <= base_complex + tolerance_db + 1e-12
}

/// 相位不是幅度罚项的副产品：候选每个已测座位的带内相位RMS都必须有限且不高于真实基线
/// （固定1e-12数值容差）。不能用幅度/时域/其他座位的改善换取任一已测座位相位RMS上升；
/// 缺失、重复、额外无对应基线的座位或非有限值一律拒绝。
fn phase_rms_per_position_nonregression(
    base: &MultipointCompromiseReport,
    candidate: &MultipointCompromiseReport,
    tolerance_deg: f64,
) -> bool {
    if base.positions.is_empty() || base.positions.len() != candidate.positions.len() {
        return false;
    }
    for (index, base_pos) in base.positions.iter().enumerate() {
        if !base_pos.phase_rms_err_deg.is_finite()
            || base.positions[..index]
                .iter()
                .any(|earlier| earlier.position_index == base_pos.position_index)
        {
            return false;
        }
        let mut matched = None;
        for candidate_pos in &candidate.positions {
            if candidate_pos.position_index == base_pos.position_index {
                if matched.is_some() {
                    return false;
                }
                matched = Some(candidate_pos);
            }
        }
        let Some(candidate_pos) = matched else {
            return false;
        };
        if !candidate_pos.phase_rms_err_deg.is_finite()
            || candidate_pos.phase_rms_err_deg > base_pos.phase_rms_err_deg + tolerance_deg + 1e-12
        {
            return false;
        }
    }
    true
}

/// 只在固定基线加权频率代价、全局最差峰前瞬时/能量、**每个座位的**峰前瞬时时域指标，以及
/// **皇帝位的**均值幅度/复数RMS频率误差以及**每个已测座位的相位RMS**相对真实基线均不回归
/// 的已实算阶段里，选频率代价最低
/// （并列保留较早阶段）。基线始终是安全回退，不硬编码座位号/夹具。
fn select_pre_response_trial_index(trials: &[PreResponseTrial]) -> Result<usize> {
    ensure!(
        !trials.is_empty() && trials[0].stage == PreResponseTrialStage::Baseline,
        "自动时域整定必须以基线为首阶段"
    );
    let base = &trials[0];
    let base_cost = base.compromise.weighted_cost_db;
    ensure!(
        base_cost.is_finite()
            && base.acoustic_audit.worst_pre_peak_db.is_finite()
            && base.acoustic_audit.worst_pre_energy_db.is_finite(),
        "自动时域整定基线指标非有限"
    );
    let mut best_index = 0usize;
    let mut best_cost = base_cost;
    for (index, trial) in trials.iter().enumerate().skip(1) {
        let cost = trial.compromise.weighted_cost_db;
        let eligible = PreResponseGuardChecks::against(base, trial).passes();
        if eligible && cost < best_cost - 1e-12 {
            best_index = index;
            best_cost = cost;
        }
    }
    Ok(best_index)
}

fn select_pre_response_trial(trials: &[PreResponseTrial]) -> Result<PreResponseTrialStage> {
    let index = select_pre_response_trial_index(trials)?;
    Ok(trials[index].stage)
}

/// 自动研究闭环：①无时域罚项基线；②按调用方全局四次峰敏感配置真实重算并逐座审计；
/// ③只把实际峰前能量回退的座位反馈为二次能量定向乘数1，其余0，再实际重算；
/// ④仅接受相对基线联合不回归且频率折中代价更低的阶段，否则返回基线，不静默接受调参失败。
///
/// 每个阶段都真实重算 FIR 与完整时域。最终产物仍是合成/研究输出，不改生产默认，也不代表
/// Dirac、真实房间或多随机种子稳健性。目标二次权重须有限正数；探索HF不得预置定向二次乘数。
#[allow(clippy::too_many_arguments)]
pub fn solve_automatic_pre_response_compromise_hf_fir(
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    plants: &PlantSet,
    weights: &Weights,
    joint: &JointOptions,
    hf: &SystemHfOptions,
    budget: &SystemBudgetSearchOptions,
    position_weights: Option<&[f64]>,
    band_hz: (f64, f64),
    emphasis: &CompromiseEmphasis,
    targeted_quadratic_weight: f64,
    acoustic_options: &crate::selected_plan_time_domain::AcousticReferenceCheckOptions,
) -> Result<AutomaticPreResponseResult> {
    ensure!(
        targeted_quadratic_weight.is_finite() && targeted_quadratic_weight > 0.0,
        "定向二次时域权重必须有限且 > 0"
    );
    ensure!(
        hf.pre_response_weight.is_finite()
            && hf.pre_response_weight >= 0.0
            && hf.pre_response_quartic_weight.is_finite()
            && hf.pre_response_quartic_weight >= 0.0,
        "探索时域罚项权重非法"
    );
    ensure!(
        hf.pre_response_weight > 0.0 || hf.pre_response_quartic_weight > 0.0,
        "自动整定需要探索配置启用至少一个全局时域罚项"
    );
    ensure!(
        hf.pre_response_quadratic_seat_weights.is_empty(),
        "探索配置不得预置定向二次座位乘数"
    );
    emphasis.validate()?;
    let effective_plants = plants_with_position_weights(plants, position_weights)?;
    let mut baseline_hf = hf.clone();
    baseline_hf.pre_response_weight = 0.0;
    baseline_hf.pre_response_quartic_weight = 0.0;
    baseline_hf.pre_response_quadratic_seat_weights.clear();
    baseline_hf.pre_response_ratio_seat_weights.clear();
    baseline_hf.pre_response_ratio_weight = 0.0;
    baseline_hf.pre_response_ratio_target_db.clear();

    let mut artifacts = Vec::new();
    let mut trials = Vec::new();
    let run = |stage: PreResponseTrialStage,
               run_hf: &SystemHfOptions|
     -> Result<(CompromiseHfFirArtifact, PreResponseTrial)> {
        let search = search_system_budget(
            &effective_plants,
            cfg,
            xover,
            target,
            weights,
            joint,
            run_hf,
            budget,
        )?;
        let Some(artifact) =
            select_compromise_hf_fir(&effective_plants, &search, target, band_hz, emphasis)?
        else {
            bail!("自动时域整定阶段 {stage:?} 没有有限折中代价候选");
        };
        let acoustic_audit =
            audit_compromise_hf_fir_acoustically(cfg, xover, plants, &artifact, acoustic_options)?;
        let trial = PreResponseTrial {
            stage,
            penalty: PreResponsePenaltySetting::from_hf(run_hf),
            candidate_index: artifact.candidate_index,
            system_delay_samples: artifact.system_delay_samples,
            hf_taps: artifact.hf_taps,
            compromise: artifact.compromise.clone(),
            acoustic_audit,
        };
        Ok((artifact, trial))
    };
    let (artifact, trial) = run(PreResponseTrialStage::Baseline, &baseline_hf)?;
    artifacts.push(artifact);
    trials.push(trial);
    let (artifact, trial) = run(PreResponseTrialStage::Exploration, hf)?;
    artifacts.push(artifact);
    trials.push(trial);
    let regressed_energy = pre_response_energy_regressed_positions(
        &trials[0].acoustic_audit,
        &trials[1].acoustic_audit,
    )?;
    let regressed_peak = pre_response_peak_regressed_positions(
        &trials[0].acoustic_audit,
        &trials[1].acoustic_audit,
    )?;
    let regressed = union_regressed_positions(&regressed_energy, &regressed_peak);
    if !regressed.is_empty() {
        let mut mask = vec![0.0; effective_plants.n_positions()];
        for &p in &regressed {
            mask[p] = 1.0;
        }
        let mut refined_hf = hf.clone();
        refined_hf.pre_response_weight = targeted_quadratic_weight;
        refined_hf.pre_response_quadratic_seat_weights = mask;
        let (artifact, trial) = run(PreResponseTrialStage::TargetedRefinement, &refined_hf)?;
        artifacts.push(artifact);
        trials.push(trial);
    }
    let selected_stage = select_pre_response_trial(&trials)?;
    let selected_index = trials
        .iter()
        .position(|t| t.stage == selected_stage)
        .ok_or_else(|| anyhow::anyhow!("选中的自动整定阶段缺失"))?;
    Ok(AutomaticPreResponseResult {
        regressed_energy_positions: regressed_energy,
        regressed_peak_positions: regressed_peak,
        baseline_within_internal_acoustic_limits: trials[0]
            .acoustic_audit
            .all_positions_within_internal_limits,
        selected_within_internal_acoustic_limits: trials[selected_index]
            .acoustic_audit
            .all_positions_within_internal_limits,
        trials,
        selected_stage,
        artifact: artifacts[selected_index].clone(),
    })
}
/// 自动多强度/多定向权重研究：一次无罚项基线，随后对调用方给定的每个四次权重分别真实探索并逐座审计；
/// 每个强度对其实际出现峰前能量或瞬时峰值回退的座位填定向二次 mask；若有回退，再对该固定 mask 的每个给定
/// 二次权重分别真实重算（无回退不追加）。最后把基线与全部探索/定向候选按同一联合非回归守卫选固定
/// 加权频率代价最低者；都未改善则返回完整基线产物。基线与探索均复用一次，不硬编码座位或预判权重优劣；
/// 强度/定向权重列表由调用方提供：这是有限候选集的显式搜索，不宣称连续最优、通用稳健或实测合格。
#[allow(clippy::too_many_arguments)]
pub fn solve_automatic_pre_response_portfolio_hf_fir(
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    plants: &PlantSet,
    weights: &Weights,
    joint: &JointOptions,
    hf: &SystemHfOptions,
    budget: &SystemBudgetSearchOptions,
    position_weights: Option<&[f64]>,
    band_hz: (f64, f64),
    emphasis: &CompromiseEmphasis,
    exploration_quartic_weights: &[f64],
    targeted_quadratic_weights: &[f64],
    acoustic_options: &crate::selected_plan_time_domain::AcousticReferenceCheckOptions,
) -> Result<AutomaticPreResponseSearchResult> {
    solve_automatic_pre_response_portfolio_hf_fir_impl(
        cfg,
        xover,
        target,
        plants,
        weights,
        joint,
        hf,
        budget,
        position_weights,
        band_hz,
        emphasis,
        exploration_quartic_weights,
        targeted_quadratic_weights,
        acoustic_options,
        false,
        &[],
        PerturbationGuidedMaskMode::UnionWithRegressed,
        None,
        &[],
        None,
    )
}

/// 与公开入口同一 solver；`retain_trial_artifacts=true` 时额外保留基线/探索/定向全部真实产物，
/// 供自适应多 profile 公共参考在不重算的情况下复核被拒中间候选。
#[allow(clippy::too_many_arguments)]
fn solve_automatic_pre_response_portfolio_hf_fir_impl(
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    plants: &PlantSet,
    weights: &Weights,
    joint: &JointOptions,
    hf: &SystemHfOptions,
    budget: &SystemBudgetSearchOptions,
    position_weights: Option<&[f64]>,
    band_hz: (f64, f64),
    emphasis: &CompromiseEmphasis,
    exploration_quartic_weights: &[f64],
    targeted_quadratic_weights: &[f64],
    acoustic_options: &crate::selected_plan_time_domain::AcousticReferenceCheckOptions,
    retain_trial_artifacts: bool,
    perturbation_guided_plants: &[PlantSet],
    guided_mask_mode: PerturbationGuidedMaskMode,
    reference_baseline_audit: Option<&AcousticCompromiseAudit>,
    reference_residual_weights: &[f64],
    audit_plants: Option<&PlantSet>,
) -> Result<AutomaticPreResponseSearchResult> {
    ensure!(
        !exploration_quartic_weights.is_empty()
            && exploration_quartic_weights
                .iter()
                .all(|weight| weight.is_finite() && *weight >= 0.0),
        "探索强度列表必须非空且全部为有限非负四次权重"
    );
    ensure!(
        !targeted_quadratic_weights.is_empty()
            && targeted_quadratic_weights
                .iter()
                .all(|weight| weight.is_finite() && *weight > 0.0),
        "定向二次时域权重列表必须非空且全部为有限正数"
    );
    ensure!(
        reference_residual_weights
            .iter()
            .all(|weight| weight.is_finite() && *weight > 0.0),
        "参考残余定向二次权重必须全部为有限正数"
    );
    ensure!(
        hf.pre_response_weight.is_finite()
            && hf.pre_response_weight >= 0.0
            && hf.pre_response_quartic_weight.is_finite()
            && hf.pre_response_quartic_weight >= 0.0,
        "探索时域罚项权重非法"
    );
    ensure!(
        hf.pre_response_weight > 0.0
            || exploration_quartic_weights
                .iter()
                .any(|weight| *weight > 0.0),
        "每个自动探索强度都须启用至少一个全局时域罚项"
    );
    ensure!(
        hf.pre_response_quadratic_seat_weights.is_empty(),
        "探索配置不得预置定向二次座位乘数"
    );
    emphasis.validate()?;
    let effective_plants = plants_with_position_weights(plants, position_weights)?;
    let audit_effective_plants = match audit_plants {
        Some(audit) => {
            ensure!(
                audit.n_speakers == plants.n_speakers
                    && audit.n_inputs == plants.n_inputs
                    && audit.n_hf_speakers == plants.n_hf_speakers,
                "分离审计 PlantSet 的扬声器/输入/HF 路数与训练 PlantSet 不一致"
            );
            ensure!(
                audit.fs == plants.fs
                    && audit.freqs.len() == plants.freqs.len()
                    && audit
                        .freqs
                        .iter()
                        .zip(&plants.freqs)
                        .all(|(left, right)| left == right),
                "分离审计 PlantSet 的频率网格/采样率与训练 PlantSet 不一致"
            );
            audit.validate(cfg)?;
            Some(match position_weights {
                Some(ws) if ws.len() == audit.n_positions() => {
                    plants_with_position_weights(audit, Some(ws))?
                }
                _ => audit.clone(),
            })
        }
        None => None,
    };
    let mut baseline_hf = hf.clone();
    baseline_hf.pre_response_weight = 0.0;
    baseline_hf.pre_response_quartic_weight = 0.0;
    baseline_hf.pre_response_quadratic_seat_weights.clear();
    baseline_hf.pre_response_ratio_weight = 0.0;
    baseline_hf.pre_response_ratio_target_db.clear();

    let run = |stage: PreResponseTrialStage,
               run_hf: &SystemHfOptions|
     -> Result<(CompromiseHfFirArtifact, PreResponseTrial)> {
        // 分离训练/审计时，无罚项基线与公共参考固定在纯名义审计 PlantSet 上求解，
        // 训练 PlantSet（可含追加扰动座位）只驱动探索/定向细化候选生成；否则训练扰动会
        // 改写参考基线本身，使偏离名义参考的候选无法按名义口径比较。
        let search_plants = match (stage, audit_effective_plants.as_ref()) {
            (PreResponseTrialStage::Baseline, Some(audit)) => audit,
            _ => &effective_plants,
        };
        let search = search_system_budget(
            search_plants,
            cfg,
            xover,
            target,
            weights,
            joint,
            run_hf,
            budget,
        )?;
        let Some(mut artifact) =
            select_compromise_hf_fir(search_plants, &search, target, band_hz, emphasis)?
        else {
            bail!("自动时域整定阶段 {stage:?} 没有有限折中代价候选");
        };
        let (acoustic_audit, compromise) = if let Some(audit) = audit_effective_plants.as_ref() {
            let acoustic_audit = audit_compromise_hf_fir_acoustically(
                cfg,
                xover,
                audit,
                &artifact,
                acoustic_options,
            )?;
            let compromise = compromise_report_for_artifact_on_plants(
                cfg, xover, audit, &artifact, target, band_hz, emphasis,
            )?;
            artifact.compromise = compromise.clone();
            (acoustic_audit, compromise)
        } else {
            let acoustic_audit = audit_compromise_hf_fir_acoustically(
                cfg,
                xover,
                plants,
                &artifact,
                acoustic_options,
            )?;
            (acoustic_audit, artifact.compromise.clone())
        };
        let trial = PreResponseTrial {
            stage,
            penalty: PreResponsePenaltySetting::from_hf(run_hf),
            candidate_index: artifact.candidate_index,
            system_delay_samples: artifact.system_delay_samples,
            hf_taps: artifact.hf_taps,
            compromise,
            acoustic_audit,
        };
        Ok((artifact, trial))
    };

    let (baseline_artifact, baseline_trial) = run(PreResponseTrialStage::Baseline, &baseline_hf)?;
    let ratio_targets_db = if hf.pre_response_ratio_weight > 0.0 {
        let reference = reference_baseline_audit.unwrap_or(&baseline_trial.acoustic_audit);
        let audit_positions = reference.positions.len();
        let shifts = &hf.pre_response_ratio_target_shift_db;
        ensure!(
            shifts.len() <= 1 || shifts.len() == audit_positions,
            "峰前能量比目标逐座偏移长度须为空/单元素或等于审计座位数"
        );
        ensure!(
            shifts.iter().all(|value| value.is_finite()),
            "峰前能量比目标偏移必须有限"
        );
        let base_targets: Vec<f64> =
            pre_response_energy_ratio_targets_db(reference, audit_positions)?
                .into_iter()
                .enumerate()
                .map(|(position, target)| {
                    let shift = match shifts.len() {
                        0 => 0.0,
                        1 => shifts[0],
                        _ => shifts[position],
                    };
                    target + shift
                })
                .collect();
        let training_positions = effective_plants.n_positions();
        Some(if training_positions == audit_positions {
            base_targets
        } else {
            ensure!(
                audit_positions > 0 && training_positions % audit_positions == 0,
                "训练座位数须为审计座位数整数倍以便扩展峰前能量比目标"
            );
            (0..training_positions)
                .map(|position| base_targets[position % audit_positions])
                .collect()
        })
    } else {
        None
    };
    // 可选独立比值座位掩码：空时沿用定向二次掩码（旧行为）；非空时允许把逐座比值目标独立施加到
    // 二次掩码之外的座位，支持审计座位数到训练座位数的整数倍扩展。
    let ratio_seat_weights_for_training =
        if hf.pre_response_ratio_weight > 0.0 && !hf.pre_response_ratio_seat_weights.is_empty() {
            let training_positions = effective_plants.n_positions();
            let audit_positions = reference_baseline_audit
                .map(|reference| reference.positions.len())
                .unwrap_or_else(|| baseline_trial.acoustic_audit.positions.len());
            let weights = &hf.pre_response_ratio_seat_weights;
            ensure!(
                weights
                    .iter()
                    .all(|weight| weight.is_finite() && *weight >= 0.0)
                    && weights.iter().any(|weight| *weight > 0.0),
                "pre_response_ratio_seat_weights 必须有限非负且至少一项>0"
            );
            if weights.len() == training_positions {
                Some(weights.clone())
            } else {
                ensure!(
                    audit_positions > 0
                        && training_positions % audit_positions == 0
                        && weights.len() == audit_positions,
                    "pre_response_ratio_seat_weights 长度须等于训练座位数或可整除扩展的审计座位数"
                );
                Some(
                    (0..training_positions)
                        .map(|position| weights[position % audit_positions])
                        .collect(),
                )
            }
        } else {
            None
        };
    let mut artifacts = vec![baseline_artifact];
    let mut trials = vec![baseline_trial.clone()];
    let mut trial_strengths: Vec<Option<usize>> = vec![None];
    let mut trial_targets: Vec<Option<usize>> = vec![None];
    let mut attempts = Vec::new();
    for (strength_index, &quartic_weight) in exploration_quartic_weights.iter().enumerate() {
        let mut exploration_hf = hf.clone();
        exploration_hf.pre_response_quartic_weight = quartic_weight;
        // 归一化比值罚项只用于定向细化（相对参考基线回退时），不改变无罚项基线/全局探索行为。
        exploration_hf.pre_response_ratio_weight = 0.0;
        exploration_hf.pre_response_ratio_target_db.clear();
        exploration_hf.pre_response_ratio_seat_weights.clear();
        let (artifact, exploration_trial) =
            run(PreResponseTrialStage::Exploration, &exploration_hf)?;
        let regressed_energy = pre_response_energy_regressed_positions(
            &baseline_trial.acoustic_audit,
            &exploration_trial.acoustic_audit,
        )?;
        let regressed_peak = pre_response_peak_regressed_positions(
            &baseline_trial.acoustic_audit,
            &exploration_trial.acoustic_audit,
        )?;
        let own_regressed = union_regressed_positions(&regressed_energy, &regressed_peak);
        // 可选公共参考细化：候选相对自身 profile 基线可能无回退，但相对公共参考基线（首个 profile
        // 的真实基线）在个别座位峰值/能量回退而在公共参考守卫被拒；这类座位并入 UnionWithRegressed
        // 的定向 mask 后再真实重算。RiskOnly/WorstRiskSeatOnly 的既有语义保持不变（仍只取风险座位）。
        let reference_regressed = match reference_baseline_audit {
            Some(reference) => {
                reference_regressed_positions(reference, &exploration_trial.acoustic_audit)?
            }
            None => Vec::new(),
        };
        let regressed = union_regressed_positions(&own_regressed, &reference_regressed);
        // 可选扰动引导：在训练扰动 plant 上实算该探索候选的峰前审计，得到越过内部线的风险座位；
        // 按显式 mask 模式并入或替换名义回退座位，驱动真实重算（不改守卫/名义选择/参考基线）。
        let (risk, worst_risk) = if perturbation_guided_plants.is_empty() {
            (Vec::new(), None)
        } else {
            let mut risk_audits = Vec::with_capacity(perturbation_guided_plants.len());
            for perturbed in perturbation_guided_plants {
                risk_audits.push(audit_compromise_hf_fir_acoustically(
                    cfg,
                    xover,
                    perturbed,
                    &artifact,
                    acoustic_options,
                )?);
            }
            let risk = perturbation_risk_energy_positions(
                &risk_audits,
                acoustic_options.max_pre_peak_db,
                acoustic_options.max_pre_energy_db,
            )?;
            let worst = perturbation_worst_risk_position(
                &risk_audits,
                acoustic_options.max_pre_peak_db,
                acoustic_options.max_pre_energy_db,
            )?;
            (risk, worst)
        };
        let effective_mask_mode = if perturbation_guided_plants.is_empty() {
            PerturbationGuidedMaskMode::UnionWithRegressed
        } else {
            guided_mask_mode
        };
        let targeted_positions =
            merge_guided_target_positions(&regressed, &risk, worst_risk, effective_mask_mode);
        artifacts.push(artifact);
        trials.push(exploration_trial.clone());
        trial_strengths.push(Some(strength_index));
        trial_targets.push(None);
        let mut refinements = Vec::new();
        if !targeted_positions.is_empty() {
            // 分离训练/审计模式：相对公共参考的回退座位索引属于审计 PlantSet，须映射回训练
            // PlantSet（含同座训练扰动副本）才把定向二次罚项施加到对应候选，而不是误罚别的座位。
            let mask_positions = match audit_effective_plants.as_ref() {
                Some(audit) => training_mask_positions_for_audit_positions(
                    &effective_plants,
                    audit,
                    &targeted_positions,
                )?,
                None => targeted_positions.clone(),
            };
            let mut mask = vec![0.0; effective_plants.n_positions()];
            for &p in &mask_positions {
                mask[p] = 1.0;
            }
            for (target_index, &target_weight) in targeted_quadratic_weights.iter().enumerate() {
                let mut refined_hf = exploration_hf.clone();
                refined_hf.pre_response_weight = target_weight;
                refined_hf.pre_response_quadratic_seat_weights = mask.clone();
                if let Some(weights) = &ratio_seat_weights_for_training {
                    refined_hf.pre_response_ratio_seat_weights = weights.clone();
                }
                refined_hf.pre_response_ratio_weight = hf.pre_response_ratio_weight;
                if let Some(targets) = &ratio_targets_db {
                    refined_hf.pre_response_ratio_target_db = targets.clone();
                }
                let (artifact, trial) =
                    run(PreResponseTrialStage::TargetedRefinement, &refined_hf)?;
                artifacts.push(artifact);
                trials.push(trial.clone());
                trial_strengths.push(Some(strength_index));
                trial_targets.push(Some(target_index));
                refinements.push(AutomaticPreResponseRefinement {
                    target_quadratic_weight: target_weight,
                    trial,
                    reference_residual_round: None,
                });
            }
        }
        // 可选公共参考残余迭代细化：初始定向细化后仍相对公共参考基线逐座回退时，挑出当前自身已过
        // 内部线且残余回退最少/幅度最小/加权代价最低的一个已实算细化，按残余回退座位重新定向二次
        // 重算；若仍回退则用下一权重继续，最多使用 reference_residual_weights 个数轮。只为显式
        // opt-in，全部仍真实求 FIR 并进入公共参考守卫/稳健解析，不修改任何守卫或基线。
        if !reference_residual_weights.is_empty() {
            if let Some(reference) = reference_baseline_audit {
                let mut best_seed: Option<(usize, f64, f64, Vec<usize>)> = None;
                for refinement in &refinements {
                    if refinement.reference_residual_round.is_some()
                        || !refinement
                            .trial
                            .acoustic_audit
                            .all_positions_within_internal_limits
                    {
                        continue;
                    }
                    let residual =
                        reference_regressed_positions(reference, &refinement.trial.acoustic_audit)?;
                    if residual.is_empty() {
                        continue;
                    }
                    let excess = reference_regression_max_excess_db(
                        reference,
                        &refinement.trial.acoustic_audit,
                        &residual,
                    )?;
                    let cost = refinement.trial.compromise.weighted_cost_db;
                    let is_better = match &best_seed {
                        None => true,
                        Some((best_count, best_excess, best_cost, _)) => {
                            residual.len() < *best_count
                                || (residual.len() == *best_count
                                    && (excess < *best_excess - 1e-12
                                        || ((excess - *best_excess).abs() <= 1e-12
                                            && cost < *best_cost)))
                        }
                    };
                    if is_better {
                        best_seed = Some((residual.len(), excess, cost, residual));
                    }
                }
                if let Some((_, _, _, mut residual_positions)) = best_seed {
                    for (round, &residual_weight) in reference_residual_weights.iter().enumerate() {
                        if residual_positions.is_empty() {
                            break;
                        }
                        let mask_positions = match audit_effective_plants.as_ref() {
                            Some(audit) => training_mask_positions_for_audit_positions(
                                &effective_plants,
                                audit,
                                &residual_positions,
                            )?,
                            None => residual_positions.clone(),
                        };
                        let mut mask = vec![0.0; effective_plants.n_positions()];
                        for &position in &mask_positions {
                            mask[position] = 1.0;
                        }
                        let mut residual_hf = exploration_hf.clone();
                        residual_hf.pre_response_weight = residual_weight;
                        residual_hf.pre_response_quadratic_seat_weights = mask;
                        if let Some(weights) = &ratio_seat_weights_for_training {
                            residual_hf.pre_response_ratio_seat_weights = weights.clone();
                        }
                        residual_hf.pre_response_ratio_weight = hf.pre_response_ratio_weight;
                        if let Some(targets) = &ratio_targets_db {
                            residual_hf.pre_response_ratio_target_db = targets.clone();
                        }
                        let (artifact, trial) =
                            run(PreResponseTrialStage::TargetedRefinement, &residual_hf)?;
                        let target_index = refinements.len();
                        artifacts.push(artifact);
                        trials.push(trial.clone());
                        trial_strengths.push(Some(strength_index));
                        trial_targets.push(Some(target_index));
                        residual_positions =
                            reference_regressed_positions(reference, &trial.acoustic_audit)?;
                        refinements.push(AutomaticPreResponseRefinement {
                            target_quadratic_weight: residual_weight,
                            trial,
                            reference_residual_round: Some(round + 1),
                        });
                    }
                }
            }
        }
        attempts.push(AutomaticPreResponseSearchAttempt {
            quartic_weight,
            regressed_energy_positions: regressed_energy,
            regressed_peak_positions: regressed_peak,
            exploration: exploration_trial,
            refinements,
        });
    }
    let selected_index = select_pre_response_trial_index(&trials)?;
    let trial_artifacts = if retain_trial_artifacts {
        trials
            .iter()
            .zip(&artifacts)
            .zip(&trial_strengths)
            .zip(&trial_targets)
            .map(
                |(((trial, artifact), strength_index), target_index)| PreResponseTrialArtifact {
                    stage: trial.stage,
                    strength_index: *strength_index,
                    target_index: *target_index,
                    artifact: artifact.clone(),
                },
            )
            .collect()
    } else {
        Vec::new()
    };
    Ok(AutomaticPreResponseSearchResult {
        baseline_within_internal_acoustic_limits: baseline_trial
            .acoustic_audit
            .all_positions_within_internal_limits,
        selected_within_internal_acoustic_limits: trials[selected_index]
            .acoustic_audit
            .all_positions_within_internal_limits,
        baseline: baseline_trial,
        attempts,
        selected_strength_index: trial_strengths[selected_index],
        selected_target_weight_index: trial_targets[selected_index],
        selected_stage: trials[selected_index].stage,
        artifact: artifacts[selected_index].clone(),
        trial_artifacts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linalg::Cx;
    use crate::model::{input_targets_with_lane_and_sub_targets, PositionPlant, TargetCurve};

    /// 三个座位：参考位目标准确，另两位分别恒定偏响 1 dB / 3 dB。
    fn three_seat_fixture() -> (DualRateConfig, PlantSet, TotalResponse, TargetCurve) {
        let cfg = DualRateConfig::default();
        let freqs = cfg.freqs();
        let bins = freqs.len();
        let positions = vec![
            PositionPlant {
                name: "皇帝位".into(),
                weight: 1.0,
                h: vec![vec![Cx::new(0.0, 0.0); bins]],
            },
            PositionPlant {
                name: "左后".into(),
                weight: 0.5,
                h: vec![vec![Cx::new(0.0, 0.0); bins]],
            },
            PositionPlant {
                name: "右后".into(),
                weight: 0.25,
                h: vec![vec![Cx::new(0.0, 0.0); bins]],
            },
        ];
        let plants = PlantSet {
            positions,
            n_speakers: 1,
            n_inputs: 1,
            n_hf_speakers: 1,
            freqs: freqs.clone(),
            fs: cfg.fs,
        };
        let gains = [
            1.0_f64,
            10.0_f64.powf(1.0 / 20.0),
            10.0_f64.powf(3.0 / 20.0),
        ];
        let total = gains
            .iter()
            .map(|g| vec![vec![Cx::new(*g, 0.0); bins]])
            .collect();
        let total = TotalResponse {
            freqs: freqs.clone(),
            c_lp: vec![Cx::new(0.0, 0.0); bins],
            c_hp: vec![],
            lf: vec![],
            hf: vec![],
            total,
        };
        let target = TargetCurve::flat(&freqs, 0.0, 0);
        (cfg, plants, total, target)
    }

    #[test]
    fn per_seat_error_is_kept_separate_and_compromise_terms_are_explicit() {
        let (cfg, plants, total, target) = three_seat_fixture();
        let emphasis = CompromiseEmphasis {
            reference: 2.0,
            other_weighted_average: 0.5,
            worst_other: 0.25,
        };
        let report = evaluate_multipoint_compromise(
            &cfg,
            &plants,
            &total,
            &target,
            COMPROMISE_FULL_BAND_HZ,
            &emphasis,
        )
        .expect("report");
        assert_eq!(report.reference_position, 0);
        assert_eq!(report.positions.len(), 3);
        assert!(report.positions[0].is_reference);
        for p in &report.positions {
            assert!(
                p.mean_group_delay_ms.is_finite() && p.max_group_delay_ms.is_finite(),
                "逐座位群延迟必须为有限值：{:?}",
                p
            );
            assert!(
                p.max_group_delay_ms >= p.mean_group_delay_ms - 1e-12,
                "逐座位 max_group_delay_ms 必须不小于 mean_group_delay_ms：{:?}",
                p
            );
        }
        let ref_pos = &report.positions[report.reference_position];
        assert_eq!(
            report.reference_mean_group_delay_ms,
            ref_pos.mean_group_delay_ms
        );
        assert_eq!(
            report.reference_max_group_delay_ms,
            ref_pos.max_group_delay_ms
        );
        for value in [
            report.other_weighted_average_mean_group_delay_ms,
            report.other_weighted_average_max_group_delay_ms,
            report.worst_other_mean_group_delay_ms,
            report.worst_other_max_group_delay_ms,
        ] {
            assert!(value.is_finite(), "顶层群延迟汇总必须有限：{report:?}");
        }
        let worst_mean_pos = &report.positions[report.worst_other_mean_group_delay_position];
        assert_eq!(
            report.worst_other_mean_group_delay_ms,
            worst_mean_pos.mean_group_delay_ms
        );
        let worst_max_pos = &report.positions[report.worst_other_max_group_delay_position];
        assert_eq!(
            report.worst_other_max_group_delay_ms,
            worst_max_pos.max_group_delay_ms
        );
        assert_ne!(
            report.worst_other_mean_group_delay_position,
            report.reference_position
        );
        assert_ne!(
            report.worst_other_max_group_delay_position,
            report.reference_position
        );
        assert!((report.positions[0].magnitude_mean_abs_dev_db).abs() < 1e-10);
        assert!((report.positions[1].magnitude_mean_abs_dev_db - 1.0).abs() < 1e-10);
        assert!((report.positions[2].magnitude_mean_abs_dev_db - 3.0).abs() < 1e-10);
        for p in &report.positions {
            assert!((p.magnitude_max_abs_dev_db - p.magnitude_mean_abs_dev_db).abs() < 1e-10);
            assert!((p.magnitude_mean_signed_dev_db - p.magnitude_mean_abs_dev_db).abs() < 1e-10);
            assert!(p.phase_rms_err_deg.abs() < 1e-9);
            assert!(p.magnitude_samples > 0);
        }
        assert!((report.reference_error_db).abs() < 1e-10);
        assert!((report.other_weighted_average_error_db - 5.0 / 3.0).abs() < 1e-10);
        assert!((report.worst_other_error_db - 3.0).abs() < 1e-10);
        assert_eq!(report.worst_other_position, 2);
        assert!((report.worst_other_excess_over_reference_db - 3.0).abs() < 1e-10);
        assert!((report.weighted_cost_db - (0.5 * 5.0 / 3.0 + 0.25 * 3.0)).abs() < 1e-10);
        assert!(report.weighted_phase_cost_deg.abs() < 1e-10);
        assert!((report.weighted_total_score - report.weighted_cost_db).abs() < 1e-10);
    }

    #[test]
    fn phase_error_enters_weighted_total_score_without_changing_magnitude_cost() {
        let (cfg, plants, total, target) = three_seat_fixture();
        let emphasis = CompromiseEmphasis {
            reference: 2.0,
            other_weighted_average: 0.5,
            worst_other: 0.25,
        };
        let base = evaluate_multipoint_compromise(
            &cfg,
            &plants,
            &total,
            &target,
            COMPROMISE_FULL_BAND_HZ,
            &emphasis,
        )
        .expect("base compromise");
        let mut rotated = total.clone();
        let phase_rad = 30.0_f64.to_radians();
        for k in 0..rotated.total[1][0].len() {
            rotated.total[1][0][k] = Cx::from_polar(rotated.total[1][0][k].norm(), phase_rad);
        }
        let phased = evaluate_multipoint_compromise(
            &cfg,
            &plants,
            &rotated,
            &target,
            COMPROMISE_FULL_BAND_HZ,
            &emphasis,
        )
        .expect("phase-rotated compromise");
        assert!(
            (phased.positions[1].magnitude_mean_abs_dev_db
                - base.positions[1].magnitude_mean_abs_dev_db)
                .abs()
                < 1e-9,
            "旋转相位不应改变幅度偏差"
        );
        assert!((phased.positions[1].phase_rms_err_deg - 30.0).abs() < 1e-6);
        assert!((phased.weighted_cost_db - base.weighted_cost_db).abs() < 1e-9);
        assert!((phased.weighted_phase_cost_deg - 17.5).abs() < 1e-6);
        assert_eq!(phased.worst_other_phase_position, 1);
        assert!(
            (phased.weighted_total_score
                - (phased.weighted_cost_db + 17.5 / PHASE_SCORE_DEG_PER_DB))
                .abs()
                < 1e-9
        );
        assert!((phased.weighted_total_score - base.weighted_total_score).abs() > 1.0);
    }

    #[test]
    fn compromise_requires_explicit_weights_and_at_least_two_positions() {
        let (cfg, plants, total, target) = three_seat_fixture();
        for emphasis in [
            CompromiseEmphasis {
                reference: 0.0,
                other_weighted_average: 0.0,
                worst_other: 0.0,
            },
            CompromiseEmphasis {
                reference: -1.0,
                other_weighted_average: 1.0,
                worst_other: 0.0,
            },
            CompromiseEmphasis {
                reference: f64::NAN,
                other_weighted_average: 1.0,
                worst_other: 0.0,
            },
        ] {
            assert!(evaluate_multipoint_compromise(
                &cfg,
                &plants,
                &total,
                &target,
                COMPROMISE_FULL_BAND_HZ,
                &emphasis
            )
            .is_err());
        }
        let mut single = plants.clone();
        single.positions.truncate(1);
        let emphasis = CompromiseEmphasis {
            reference: 1.0,
            other_weighted_average: 0.0,
            worst_other: 0.0,
        };
        assert!(evaluate_multipoint_compromise(
            &cfg,
            &single,
            &total,
            &target,
            COMPROMISE_FULL_BAND_HZ,
            &emphasis
        )
        .is_err());
    }

    #[test]
    fn full_band_evaluation_rejects_invalid_band_or_response_shape() {
        let (cfg, plants, total, target) = three_seat_fixture();
        let emphasis = CompromiseEmphasis {
            reference: 1.0,
            other_weighted_average: 1.0,
            worst_other: 1.0,
        };
        assert!(evaluate_multipoint_compromise(
            &cfg,
            &plants,
            &total,
            &target,
            (1000.0, 100.0),
            &emphasis
        )
        .is_err());
        assert!(evaluate_multipoint_compromise(
            &cfg,
            &plants,
            &total,
            &target,
            (20.0, 30_000.0),
            &emphasis
        )
        .is_err());
        let mut broken = total.clone();
        broken.total.pop();
        assert!(evaluate_multipoint_compromise(
            &cfg,
            &plants,
            &broken,
            &target,
            COMPROMISE_FULL_BAND_HZ,
            &emphasis
        )
        .is_err());
    }

    #[test]
    fn with_input_targets_matches_legacy_single_target_report_field_by_field() {
        let (cfg, plants, total, target) = three_seat_fixture();
        let emphasis = CompromiseEmphasis {
            reference: 2.0,
            other_weighted_average: 0.5,
            worst_other: 0.25,
        };
        let input_targets = input_targets_with_lp(&plants, &cfg, &target, &total.c_lp);
        let legacy_positions =
            evaluate_positions_band(&cfg, &plants, &total, &target, COMPROMISE_FULL_BAND_HZ)
                .expect("legacy positions");
        let explicit_positions = evaluate_positions_band_with_input_targets(
            &cfg,
            &plants,
            &total,
            &input_targets,
            COMPROMISE_FULL_BAND_HZ,
        )
        .expect("explicit positions");
        assert_eq!(
            serde_json::to_value(&legacy_positions).unwrap(),
            serde_json::to_value(&explicit_positions).unwrap(),
            "逐座位字段必须与旧单目标路径完全一致"
        );
        let legacy = evaluate_multipoint_compromise(
            &cfg,
            &plants,
            &total,
            &target,
            COMPROMISE_FULL_BAND_HZ,
            &emphasis,
        )
        .expect("legacy report");
        let explicit = evaluate_multipoint_compromise_with_input_targets(
            &cfg,
            &plants,
            &total,
            &input_targets,
            COMPROMISE_FULL_BAND_HZ,
            &emphasis,
        )
        .expect("explicit report");
        assert_eq!(
            serde_json::to_value(&legacy).unwrap(),
            serde_json::to_value(&explicit).unwrap(),
            "整份折中报告（逐座位事实+汇总+代价）必须逐字段一致"
        );
        println!(
            "legacy==with_input_targets: reference_position={} reference_error_db={:.6} other_weighted_average_error_db={:.6} worst_other_error_db={:.6} worst_other_position={} weighted_cost_db={:.6}",
            legacy.reference_position,
            legacy.reference_error_db,
            legacy.other_weighted_average_error_db,
            legacy.worst_other_error_db,
            legacy.worst_other_position,
            legacy.weighted_cost_db
        );
    }

    #[test]
    fn per_lane_hf_targets_change_per_seat_errors_and_compromise_cost() {
        let cfg = DualRateConfig::default();
        let freqs = cfg.freqs();
        let bins = cfg.bins();
        let zero = vec![Cx::new(0.0, 0.0); bins];
        let plants = PlantSet {
            positions: vec![
                PositionPlant {
                    name: "reference".to_string(),
                    weight: 1.0,
                    h: vec![zero.clone(), zero.clone()],
                },
                PositionPlant {
                    name: "other".to_string(),
                    weight: 0.5,
                    h: vec![zero.clone(), zero.clone()],
                },
            ],
            n_speakers: 2,
            n_inputs: 2,
            n_hf_speakers: 2,
            freqs: freqs.clone(),
            fs: cfg.fs,
        };
        // 2 HF lane 的合成复响应：位置0 输入0=0dB、输入1=+3dB；位置1 输入0=+1dB、输入1=+1dB。
        let mag_db = [[0.0f64, 3.0], [1.0, 1.0]];
        let total = TotalResponse {
            freqs: freqs.clone(),
            c_lp: vec![Cx::new(1.0, 0.0); bins],
            c_hp: vec![],
            lf: vec![],
            hf: vec![],
            total: mag_db
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|db| vec![Cx::new(10.0f64.powf(db / 20.0), 0.0); bins])
                        .collect()
                })
                .collect(),
        };
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let target_all = TargetCurve::flat(&freqs, 0.0, 0);
        let lane0 = TargetCurve::flat(&freqs, 0.0, 0);
        let lane1 = TargetCurve::flat(&freqs, 3.0, 0);
        let single_targets =
            input_targets_with_lane_and_sub_targets(&plants, &cfg, &xover, &target_all, &[], &[])
                .expect("single target inputs");
        let lane_targets = input_targets_with_lane_and_sub_targets(
            &plants,
            &cfg,
            &xover,
            &target_all,
            &[lane0, lane1],
            &[],
        )
        .expect("per-lane target inputs");
        let emphasis = CompromiseEmphasis {
            reference: 2.0,
            other_weighted_average: 0.5,
            worst_other: 0.25,
        };
        let single = evaluate_multipoint_compromise_with_input_targets(
            &cfg,
            &plants,
            &total,
            &single_targets,
            COMPROMISE_FULL_BAND_HZ,
            &emphasis,
        )
        .expect("single target report");
        let per_lane = evaluate_multipoint_compromise_with_input_targets(
            &cfg,
            &plants,
            &total,
            &lane_targets,
            COMPROMISE_FULL_BAND_HZ,
            &emphasis,
        )
        .expect("per-lane report");
        let r0_single = single.positions[0].magnitude_mean_abs_dev_db;
        let r0_lane = per_lane.positions[0].magnitude_mean_abs_dev_db;
        let r1_single = single.positions[1].magnitude_mean_abs_dev_db;
        let r1_lane = per_lane.positions[1].magnitude_mean_abs_dev_db;
        println!(
            "2 HF lane targets: single[ref={r0_single:.6} dB, other={r1_single:.6} dB, cost={:.6} dB] vs per-lane[ref={r0_lane:.6} dB, other={r1_lane:.6} dB, cost={:.6} dB]",
            single.weighted_cost_db, per_lane.weighted_cost_db
        );
        assert!((r0_single - 1.5).abs() < 1e-9, "单目标参考位误差");
        assert!(r0_lane.abs() < 1e-9, "逐 lane 目标下参考位应贴合两 lane");
        assert!((r1_single - 1.0).abs() < 1e-9, "单目标非参考位误差");
        assert!((r1_lane - 1.5).abs() < 1e-9, "逐 lane 目标下非参考位误差");
        assert!((single.weighted_cost_db - 3.75).abs() < 1e-9);
        assert!((per_lane.weighted_cost_db - 1.125).abs() < 1e-9);
        assert!(
            (single.weighted_cost_db - per_lane.weighted_cost_db).abs() > 1.0,
            "分组目标必须显著改变折中代价"
        );
        assert!(
            (r0_single - r0_lane).abs() > 1.0,
            "分组目标必须显著改变参考位逐座位误差"
        );
        assert!(
            (r1_lane - r1_single).abs() > 0.4,
            "分组目标必须改变非参考位逐座位误差"
        );
        // 只改目标来源，座位权重/参考位/最差非参考位口径不变。
        assert_eq!(single.reference_position, per_lane.reference_position);
        assert_eq!(single.positions.len(), per_lane.positions.len());
        assert_eq!(single.worst_other_position, per_lane.worst_other_position);
    }

    #[test]
    fn input_targets_dimension_length_and_non_finite_are_rejected() {
        let (cfg, plants, total, target) = three_seat_fixture();
        let emphasis = CompromiseEmphasis {
            reference: 1.0,
            other_weighted_average: 1.0,
            worst_other: 1.0,
        };
        let valid = input_targets_with_lp(&plants, &cfg, &target, &total.c_lp);
        let bins = cfg.bins();
        let mid = bins / 2;
        let call = |targets: &[Vec<Cx>]| {
            evaluate_multipoint_compromise_with_input_targets(
                &cfg,
                &plants,
                &total,
                targets,
                COMPROMISE_FULL_BAND_HZ,
                &emphasis,
            )
        };
        // 输入数 != n_inputs
        assert!(call(&[]).is_err(), "缺少输入目标必须 Err");
        let mut too_many = valid.clone();
        too_many.push(valid[0].clone());
        assert!(call(&too_many).is_err(), "输入目标数量过多必须 Err");
        // 行长度 != cfg.bins()
        let mut wrong_bins = valid.clone();
        wrong_bins[0].pop();
        assert!(call(&wrong_bins).is_err(), "目标频点数不匹配必须 Err");
        // 非有限（NaN / Inf，实部或虚部）
        let mut nan = valid.clone();
        nan[0][mid] = Cx::new(f64::NAN, 0.0);
        assert!(call(&nan).is_err(), "NaN 目标必须 Err");
        let mut inf = valid.clone();
        inf[0][mid] = Cx::new(0.0, f64::INFINITY);
        assert!(call(&inf).is_err(), "Inf 目标必须 Err");
        // 公共逐座位版本同样校验
        assert!(evaluate_positions_band_with_input_targets(
            &cfg,
            &plants,
            &total,
            &nan,
            COMPROMISE_FULL_BAND_HZ
        )
        .is_err());
        assert!(evaluate_positions_band_with_input_targets(
            &cfg,
            &plants,
            &total,
            &wrong_bins,
            COMPROMISE_FULL_BAND_HZ
        )
        .is_err());
        // 单座位仍 Err（即使输入目标合法）
        let mut single = plants.clone();
        single.positions.truncate(1);
        assert!(evaluate_multipoint_compromise_with_input_targets(
            &cfg,
            &single,
            &total,
            &valid,
            COMPROMISE_FULL_BAND_HZ,
            &emphasis
        )
        .is_err());
        println!(
            "input_targets validation rejected: empty / too_many / wrong_bins / nan / inf; valid n_inputs={} bins={bins}",
            plants.n_inputs
        );
    }
}

#[cfg(test)]
mod pareto_acoustic_regression_tests {
    use super::*;

    fn trial(iter: usize, cost: Option<f64>, energy: Option<f64>) -> AcousticIterationTrial {
        AcousticIterationTrial {
            max_iterations: iter,
            passed_all_positions: cost.is_some(),
            selected_iterations: cost.map(|_| iter),
            selected_candidate: cost.map(|_| 0),
            selected_source: cost.map(|_| CompromiseSolutionSource::RefinedBlocks),
            weighted_cost_db: cost,
            worst_pre_energy_db: energy,
            worst_pre_peak_db: energy.map(|x| x - 10.0),
        }
    }

    #[test]
    fn negative_pre_energy_lower_is_better_and_matches_measured_frontier() {
        // 实测于2026-12-27：数值越负代表峰前能量越低、余量越大。40/120/160互不支配；80被120双优支配。
        let sweep = AcousticIterationSweep {
            trials: vec![
                trial(40, Some(4.295634583619251), Some(-41.06638002802416)),
                trial(80, Some(4.232910126285884), Some(-40.414565790811906)),
                trial(120, Some(4.204504651443812), Some(-40.685123047204364)),
                trial(160, Some(4.19239219318297), Some(-40.5459658494477)),
                trial(20, None, None),
                trial(30, Some(4.0), None),
            ],
            safe_trials: 4,
            best_iterations: Some(160),
            best: None,
        };
        assert_eq!(sweep.pareto_efficient_iterations(), vec![40, 120, 160]);
    }
}

#[cfg(test)]
mod robust_reweight_tests {
    use super::*;

    #[test]
    fn reweight_redistributes_other_weight_toward_worst_seat_without_moving_anchor() {
        let base = [1.0, 0.7, 0.6, 0.5, 0.0];
        let errors = [0.1, 1.1, 0.05, 2.1, 5.0];
        let (next, changed) = reweight_from_position_errors(&base, 0, &errors, 0.5).unwrap();
        assert!(changed);
        assert_eq!(next[0], 1.0);
        let other_sum: f64 = next[1..4].iter().sum();
        assert!((other_sum - 1.8).abs() < 1e-12, "非参考位总权重保持不变");
        assert!(next[1] > base[1], "略差座位增权");
        assert!(next[2] < base[2], "最好座位让出权重");
        assert!(next[3] > base[3], "最差座位增权最多");
        assert!((next[3] - 0.768056).abs() < 1e-4, "线性倾斜后归一化结果");
        assert_eq!(next[4], 0.0, "原本排除的座位不得因误差被重新纳入");
        assert!(next.iter().all(|w| *w <= next[0]));
    }

    #[test]
    fn reweight_zero_focus_or_equal_error_is_exact_noop() {
        let base = [1.0, 0.7, 0.6];
        let (a, changed_a) =
            reweight_from_position_errors(&base, 0, &[0.2, 1.0, 4.0], 0.0).unwrap();
        assert_eq!(a, base);
        assert!(!changed_a);
        let (b, changed_b) =
            reweight_from_position_errors(&base, 0, &[0.2, 0.2, 0.2], 2.0).unwrap();
        for (got, want) in b.iter().zip(base) {
            assert!((got - want).abs() < 1e-12);
        }
        assert!(!changed_b);
    }

    #[test]
    fn reweight_rejects_nonfinite_errors_and_invalid_options() {
        let base = [1.0, 0.7];
        assert!(reweight_from_position_errors(&base, 0, &[0.2, f64::NAN], 1.0).is_err());
        assert!(reweight_from_position_errors(&base, 0, &[0.2, -1.0], 1.0).is_err());
        assert!(reweight_from_position_errors(&base, 0, &[0.2, 1.0], f64::INFINITY).is_err());
        assert!(
            reweight_from_position_errors(&[1.0, 0.7, 0.6], 0, &[0.2, 5.0, 0.1], 5.0).is_err(),
            "倾斜使较好非参考位因子非正应 fail-closed"
        );
        assert!(reweight_from_position_errors(&[0.0, 0.0], 0, &[0.1, 0.2], 1.0).is_err());
        assert!(reweight_from_position_errors(&[1.0, 0.7], 2, &[0.1, 0.2], 1.0).is_err());
        for bad in [
            RobustSeatReweightOptions {
                max_rounds: 0,
                focus_per_db: 1.0,
            },
            RobustSeatReweightOptions {
                max_rounds: 2,
                focus_per_db: -0.1,
            },
            RobustSeatReweightOptions {
                max_rounds: 2,
                focus_per_db: f64::NAN,
            },
        ] {
            assert!(bad.validate().is_err());
        }
        assert!(RobustSeatReweightOptions {
            max_rounds: 1,
            focus_per_db: 0.0
        }
        .validate()
        .is_ok());
    }

    #[test]
    fn acoustic_headroom_signal_is_signed_and_redistributes_only_within_nonreference_seats() {
        let base = [1.0, 0.7, 0.7, 0.6, 0.6];
        let risks_db = [-4.666, -0.546, -2.416, -1.330, -2.200];
        let (next, changed) =
            redistribute_other_weights_from_signal(&base, 0, &risks_db, 0.25).unwrap();
        assert!(changed);
        assert_eq!(next[0], base[0]);
        let other_sum: f64 = next[1..].iter().sum();
        assert!((other_sum - 2.6).abs() < 1e-12);
        assert!(next[1] > base[1], "最接近内部参考线的次座应增权");
        assert!(next[2] < base[2] && next[4] < base[4]);
        assert!(next[3] > base[3], "不仅最差，次差座也按风险倾斜");
        assert!(next.iter().all(|w| *w <= next[0]));
        assert!(redistribute_other_weights_from_signal(
            &base,
            0,
            &[0.0, f64::NAN, 0.0, 0.0, 0.0],
            0.25
        )
        .is_err());
    }

    fn acoustic_report(
        index: usize,
        peak_db: f64,
        energy_db: f64,
    ) -> crate::selected_plan_time_domain::AcousticReferenceReport {
        crate::selected_plan_time_domain::AcousticReferenceReport {
            reference_position: index,
            expected_peak_sample: 0,
            resampler_side_delay_samples: 0,
            pre_window_samples: 96,
            max_pre_peak_db: peak_db,
            max_pre_energy_db: energy_db,
            limit_pre_peak_db: -40.0,
            limit_pre_energy_db: -40.0,
            channels: Vec::new(),
        }
    }

    #[test]
    fn acoustic_feedback_uses_worst_normalized_headroom_of_peak_and_energy() {
        let base = [1.0, 0.7, 0.7, 0.6, 0.6];
        // 座位2峰前瞬时已越内部-40线；其风险+1dB应高于座位1的能量紧邻-.546dB。
        let reports = vec![
            acoustic_report(0, -53.0, -44.6),
            acoustic_report(1, -52.0, -40.55),
            acoustic_report(2, -39.0, -42.6),
            acoustic_report(3, -51.0, -41.3),
            acoustic_report(4, -51.1, -42.2),
        ];
        let audit = AcousticCompromiseAudit {
            pre_window_samples: 96,
            limit_pre_peak_db: -40.0,
            limit_pre_energy_db: -40.0,
            worst_pre_peak_db: -39.0,
            worst_pre_peak_positions: vec![2],
            worst_pre_energy_db: -40.55,
            worst_pre_energy_positions: vec![1],
            energy_margin_db: 0.55,
            peak_margin_db: -1.0,
            all_positions_within_internal_limits: false,
            positions: reports,
        };
        let (next, changed) = reweight_from_acoustic_audit(&base, 0, &audit, 0.25).unwrap();
        let direct =
            redistribute_other_weights_from_signal(&base, 0, &[-4.6, -0.55, 1.0, -1.3, -2.2], 0.25)
                .unwrap()
                .0;
        assert!(changed);
        for (got, want) in next.iter().zip(&direct) {
            assert!((got - want).abs() < 1e-12);
        }
        assert!(next[2] > base[2], "越线的峰前瞬时座应被优先增权");
        assert!(next[1] > base[1], "能量紧邻参考线的座也增权");
        assert!(next[3] < base[3] && next[4] < base[4]);
        assert_eq!(next[0], base[0]);
        assert!((next[1..].iter().sum::<f64>() - 2.6).abs() < 1e-12);
    }

    fn audit_with_worst(peak_db: f64, energy_db: f64) -> AcousticCompromiseAudit {
        AcousticCompromiseAudit {
            pre_window_samples: 96,
            limit_pre_peak_db: -40.0,
            limit_pre_energy_db: -40.0,
            worst_pre_peak_db: peak_db,
            worst_pre_peak_positions: vec![1],
            worst_pre_energy_db: energy_db,
            worst_pre_energy_positions: vec![1],
            energy_margin_db: -40.0 - energy_db,
            peak_margin_db: -40.0 - peak_db,
            all_positions_within_internal_limits: peak_db <= -40.0 && energy_db <= -40.0,
            positions: Vec::new(),
        }
    }

    #[test]
    fn acoustic_guard_rejects_lower_frequency_cost_trials_that_regress_either_worst_metric() {
        let baseline = audit_with_worst(-52.156739, -40.545966);
        let lower_cost_both_worse = audit_with_worst(-50.762258, -40.415649);
        let costs = [4.192392193, 4.187049707];
        let audits = [Some(&baseline), Some(&lower_cost_both_worse)];
        assert_eq!(
            select_robust_round(
                RobustRoundSelection::LowestFixedBaselineWeightedCost,
                &costs,
                &audits
            )
            .unwrap(),
            1,
            "旧规则确实会选频域更低但两项声学都回退的轮"
        );
        assert_eq!(
            select_robust_round(
                RobustRoundSelection::AcousticNonRegressionThenLowestCost,
                &costs,
                &audits
            )
            .unwrap(),
            0
        );
        // 能量变好但峰前瞬态恶化、且频域代价更高：仍不得被选。
        let higher_cost_peak_worse = audit_with_worst(-48.449643, -40.955743);
        let audits2 = [Some(&baseline), Some(&higher_cost_peak_worse)];
        assert_eq!(
            select_robust_round(
                RobustRoundSelection::AcousticNonRegressionThenLowestCost,
                &[4.192392193, 4.209596926],
                &audits2
            )
            .unwrap(),
            0
        );
    }

    #[test]
    fn acoustic_guard_accepts_only_joint_nonregression_and_keeps_earliest_tie() {
        let baseline = audit_with_worst(-52.156739, -40.545966);
        let jointly_better = audit_with_worst(-52.200000, -40.900000);
        let equal_frequency_better_acoustic = audit_with_worst(-53.000000, -41.000000);
        let costs = [4.192392193, 4.180000000, 4.180000000];
        let audits = [
            Some(&baseline),
            Some(&jointly_better),
            Some(&equal_frequency_better_acoustic),
        ];
        assert_eq!(
            select_robust_round(
                RobustRoundSelection::AcousticNonRegressionThenLowestCost,
                &costs,
                &audits
            )
            .unwrap(),
            1,
            "三项均不回归且频域代价最低的最早轮"
        );
        // 缺失审计/非有限指标不能当合格轮。
        let missing = select_robust_round(
            RobustRoundSelection::AcousticNonRegressionThenLowestCost,
            &[4.192392193, 1.0],
            &[Some(&baseline), None],
        );
        assert_eq!(missing.unwrap(), 0);
        assert!(select_robust_round(
            RobustRoundSelection::AcousticNonRegressionThenLowestCost,
            &[4.192392193],
            &[None],
        )
        .is_err());
    }
}

/// 自适应多训练配置搜索：调用方给出若干显式的 HF 训练配置（可含不同的 logmag/phase/log_abs
/// 权重与各自探索/定向权重列表），每个配置都完整实算一次 portfolio（各自基线→探索→自动
/// 实测回退座位定向），然后只从 `is_guard_compliant_improvement()` 为真且真实加权 cost
/// 最低者中选一个 profile；无合规改善时 `selected_profile_index=None`、`artifact=None`，
/// 调用方必须保留自己的基线 FIR，不能把任何 profile 的回退基线当成功。
/// 所有 profile 共用同一 PlantSet/目标/折中强调，成本在同一折中加权口径下可比；不同
/// profile 的结果会分别保留用于逐座风险报告。默认调用方配置与优化目标不改。
#[allow(clippy::too_many_arguments)]
pub fn solve_adaptive_pre_response_compromise_hf_fir(
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    plants: &PlantSet,
    weights: &Weights,
    joint: &JointOptions,
    profiles: &[AdaptivePreResponseProfile],
    budget: &SystemBudgetSearchOptions,
    position_weights: Option<&[f64]>,
    band_hz: (f64, f64),
    emphasis: &CompromiseEmphasis,
    acoustic: &AcousticReferenceCheckOptions,
) -> Result<AdaptivePreResponseResult> {
    solve_adaptive_pre_response_compromise_with_perturbation_guided_refinement_hf_fir(
        cfg,
        xover,
        target,
        plants,
        weights,
        joint,
        profiles,
        budget,
        position_weights,
        band_hz,
        emphasis,
        acoustic,
        &[],
        PerturbationGuidedMaskMode::UnionWithRegressed,
    )
}

/// 扰动引导定向二次掩码的座位选择方式（只影响候选生成，不影响名义守卫/选择/基线）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PerturbationGuidedMaskMode {
    /// 名义回退座位与训练扰动越线风险座位的并集（旧行为）。
    UnionWithRegressed,
    /// 只对训练扰动实际越内部线的座位定向二次；名义回退座位不自动纳入。
    RiskOnly,
    /// 只对训练扰动中越线最严重（最大超出量，并列取小索引）的单个风险座位定向二次。
    WorstRiskSeatOnly,
}

/// 合并名义回退座位、训练扰动风险座位与最严重风险座位（由调用方按模式取用），去重升序。
fn merge_guided_target_positions(
    regressed: &[usize],
    risk: &[usize],
    worst_risk: Option<usize>,
    mask_mode: PerturbationGuidedMaskMode,
) -> Vec<usize> {
    let mut positions = match mask_mode {
        PerturbationGuidedMaskMode::UnionWithRegressed => {
            let mut positions = regressed.to_vec();
            positions.extend_from_slice(risk);
            positions
        }
        PerturbationGuidedMaskMode::RiskOnly => risk.to_vec(),
        PerturbationGuidedMaskMode::WorstRiskSeatOnly => worst_risk.into_iter().collect(),
    };
    positions.sort_unstable();
    positions.dedup();
    positions
}

/// 与 `solve_adaptive_pre_response_compromise_hf_fir` 相同的自适应训练，但可选传入一组训练扰动
/// plant（`perturbation_guided_plants`）：每个探索候选在这些扰动 plant 上实算峰前审计，按
/// `guided_mask_mode` 把越过显式内部线的风险座位并入名义回退 mask、单独作为 mask 或只取最严重风险座位，再真实重算
/// 定向细化候选。它只扩展候选生成，不改变名义守卫、加权代价、参考基线/选择或最终稳健判定；
/// 空切片时忽略 mask 模式并与旧入口逐值一致。训练扰动应区别于后续评估扰动，仍是研究接口，
/// 不是实测/生产默认/Dirac。
#[allow(clippy::too_many_arguments)]
pub fn solve_adaptive_pre_response_compromise_with_perturbation_guided_refinement_hf_fir(
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    plants: &PlantSet,
    weights: &Weights,
    joint: &JointOptions,
    profiles: &[AdaptivePreResponseProfile],
    budget: &SystemBudgetSearchOptions,
    position_weights: Option<&[f64]>,
    band_hz: (f64, f64),
    emphasis: &CompromiseEmphasis,
    acoustic: &AcousticReferenceCheckOptions,
    perturbation_guided_plants: &[PlantSet],
    guided_mask_mode: PerturbationGuidedMaskMode,
) -> Result<AdaptivePreResponseResult> {
    solve_adaptive_pre_response_compromise_guided_impl(
        cfg,
        xover,
        target,
        plants,
        weights,
        joint,
        profiles,
        budget,
        position_weights,
        band_hz,
        emphasis,
        acoustic,
        perturbation_guided_plants,
        guided_mask_mode,
        false,
        &[],
        None,
    )
}

/// 与 `solve_adaptive_pre_response_compromise_hf_fir` 相同的自适应多 profile 搜索，但显式启用
/// 公共参考细化：profile 0 的真实基线作为公共参考，之后每个 profile 的探索候选除相对自身
/// 基线的回退座位外，还计算相对该公共参考基线的逐座峰前能量/峰值回退座位并并入
/// UnionWithRegressed 定向二次 mask，再按各 profile 给定权重真实重算。仅扩展候选生成，不改变
/// 名义守卫、加权代价、公共参考基线/解析或最终稳健判定；profile 0 自身与旧入口逐值一致。
/// 该入口不传训练扰动 plant，仍是研究接口，不是实测/生产默认/Dirac。
#[allow(clippy::too_many_arguments)]
pub fn solve_adaptive_pre_response_compromise_with_common_reference_refinement_hf_fir(
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    plants: &PlantSet,
    weights: &Weights,
    joint: &JointOptions,
    profiles: &[AdaptivePreResponseProfile],
    budget: &SystemBudgetSearchOptions,
    position_weights: Option<&[f64]>,
    band_hz: (f64, f64),
    emphasis: &CompromiseEmphasis,
    acoustic: &AcousticReferenceCheckOptions,
) -> Result<AdaptivePreResponseResult> {
    solve_adaptive_pre_response_compromise_guided_impl(
        cfg,
        xover,
        target,
        plants,
        weights,
        joint,
        profiles,
        budget,
        position_weights,
        band_hz,
        emphasis,
        acoustic,
        &[],
        PerturbationGuidedMaskMode::UnionWithRegressed,
        true,
        &[],
        None,
    )
}

/// 在 `solve_adaptive_pre_response_compromise_with_common_reference_refinement_hf_fir` 基础上
/// 增加公共参考残余迭代细化：每个探索强度先按现有 union/公共参考 mask 对给定定向权重全部真实
/// 重算；若某个自身已过内部线的定向候选仍相对公共参考基线逐座回退，挑选残余回退座位最少、最大
/// 回退幅度最小、加权代价最低者，按当前残余回退座位重新定向二次，并依 `reference_residual_weights`
/// 逐轮用更强权重继续，直到无残余回退或权重用完。仅扩展候选生成；所有候选仍进入同一名义守卫/
/// 公共参考解析/稳健判定，不改变默认策略、参考基线或守卫容差，也不是实测/生产默认/Dirac。
#[allow(clippy::too_many_arguments)]
pub fn solve_adaptive_pre_response_compromise_with_common_reference_residual_refinement_hf_fir(
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    plants: &PlantSet,
    weights: &Weights,
    joint: &JointOptions,
    profiles: &[AdaptivePreResponseProfile],
    budget: &SystemBudgetSearchOptions,
    position_weights: Option<&[f64]>,
    band_hz: (f64, f64),
    emphasis: &CompromiseEmphasis,
    acoustic: &AcousticReferenceCheckOptions,
    reference_residual_weights: &[f64],
) -> Result<AdaptivePreResponseResult> {
    ensure!(
        !reference_residual_weights.is_empty(),
        "公共参考残余细化至少需要一个定向二次权重"
    );
    ensure!(
        reference_residual_weights
            .iter()
            .all(|weight| weight.is_finite() && *weight > 0.0),
        "参考残余定向二次权重必须全部为有限正数"
    );
    solve_adaptive_pre_response_compromise_guided_impl(
        cfg,
        xover,
        target,
        plants,
        weights,
        joint,
        profiles,
        budget,
        position_weights,
        band_hz,
        emphasis,
        acoustic,
        &[],
        PerturbationGuidedMaskMode::UnionWithRegressed,
        true,
        reference_residual_weights,
        None,
    )
}

/// 与公共参考细化入口相同的自适应多 profile 搜索与公共参考/稳健解析流程，但显式分离
/// “训练/候选搜索 PlantSet”（`training_plants`，可含追加训练扰动座位）与“守卫/声学审计/
/// 折中报告 PlantSet”（`audit_plants`，通常为原始名义座位）：无罚项基线阶段与公共参考在
/// 审计集合上实算，探索/定向细化的候选搜索与折中排序在训练集合上实算，每个已实算 trial 的
/// acoustic_audit 与 compromise 报告在审计集合上重新计算，随后进入原有非回归守卫/公共参考解析/
/// 稳健判定。相对公共参考回退座位的定向二次掩码会按座位名映射到训练集合的同名座与其训练扰动
/// 副本（不再把审计索引原样套到训练座位顺序），可配合公共参考残余迭代细化使用。
/// 仅 opt-in 研究入口，默认入口不受影响；不声称实测/生产/Dirac。
/// 两组 PlantSet 的扬声器/输入/HF 路数、频率网格、采样率须一致。
#[allow(clippy::too_many_arguments)]
pub fn solve_adaptive_pre_response_compromise_with_training_and_audit_plants_hf_fir(
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    training_plants: &PlantSet,
    audit_plants: &PlantSet,
    weights: &Weights,
    joint: &JointOptions,
    profiles: &[AdaptivePreResponseProfile],
    budget: &SystemBudgetSearchOptions,
    position_weights: Option<&[f64]>,
    band_hz: (f64, f64),
    emphasis: &CompromiseEmphasis,
    acoustic: &AcousticReferenceCheckOptions,
    reference_residual_weights: &[f64],
) -> Result<AdaptivePreResponseResult> {
    solve_adaptive_pre_response_compromise_guided_impl(
        cfg,
        xover,
        target,
        training_plants,
        weights,
        joint,
        profiles,
        budget,
        position_weights,
        band_hz,
        emphasis,
        acoustic,
        &[],
        PerturbationGuidedMaskMode::UnionWithRegressed,
        true,
        reference_residual_weights,
        Some(audit_plants),
    )
}

/// 按训练种子逐个构造训练候选池：每个种子生成独立的 `research_perturbed_plant_sets` 扰动集，
/// 再以 `augment_plants_with_training_perturbations_and_weight_scale` 追加到训练基准座位后得到一池
/// （名义座位 + 该种子扰动座位）。供 `solve_adaptive_pre_response_compromise_training_pools_hf_fir` 与
/// 探针共用，避免各自复制构造逻辑；最多 8 个种子，仅驱动候选生成，不改审计/守卫/默认入口。
pub fn build_training_perturbation_pools(
    training_base: &PlantSet,
    training_seeds: &[u64],
    amplitude_db: f64,
    phase_deg: f64,
    trials_per_seed: usize,
    perturbation_weight_scale: f64,
) -> Result<Vec<PlantSet>> {
    ensure!(!training_seeds.is_empty(), "训练候选池至少需要一个训练种子");
    ensure!(training_seeds.len() <= 8, "训练候选池最多 8 个训练种子");
    ensure!(
        amplitude_db.is_finite() && amplitude_db >= 0.0,
        "训练候选池幅度扰动必须为有限非负数"
    );
    ensure!(
        phase_deg.is_finite() && phase_deg >= 0.0,
        "训练候选池相位扰动必须为有限非负数"
    );
    ensure!(trials_per_seed > 0, "训练候选池每种子试验数必须 > 0");
    ensure!(
        perturbation_weight_scale.is_finite() && perturbation_weight_scale >= 0.0,
        "训练候选池扰动座位权重缩放必须为有限非负数"
    );
    let mut pools = Vec::with_capacity(training_seeds.len());
    for &seed in training_seeds {
        let sets = research_perturbed_plant_sets(
            training_base,
            amplitude_db,
            phase_deg,
            &[seed],
            trials_per_seed,
        )?;
        pools.push(augment_plants_with_training_perturbations_and_weight_scale(
            training_base,
            &sets,
            perturbation_weight_scale,
        )?);
    }
    Ok(pools)
}

/// 多训练集合候选池融合的 opt-in 研究入口：对每个训练池分别调用单池求解（每池带各自的扰动训练集与
/// 共同的名义审计集），再用 `merge_training_pools` 按训练种子加前缀合并为同一结果，供后续公共参考
/// 守卫/稳健选择比较。仅驱动候选生成方式，不改审计/守卫/默认入口；不声称实测/生产/Dirac。
/// `training_pools` 必须非空且与 `training_seeds` 等长，每个池的几何/频率网格须与审计集一致。
#[allow(clippy::too_many_arguments)]
pub fn solve_adaptive_pre_response_compromise_training_pools_hf_fir(
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    training_pools: &[PlantSet],
    training_seeds: &[u64],
    audit_plants: &PlantSet,
    weights: &Weights,
    joint: &JointOptions,
    profiles: &[AdaptivePreResponseProfile],
    budget: &SystemBudgetSearchOptions,
    position_weights: Option<&[f64]>,
    band_hz: (f64, f64),
    emphasis: &CompromiseEmphasis,
    acoustic: &AcousticReferenceCheckOptions,
    reference_residual_weights: &[f64],
) -> Result<AdaptivePreResponseResult> {
    ensure!(
        !training_pools.is_empty(),
        "多训练集合候选池融合至少需要一个训练池"
    );
    ensure!(
        training_pools.len() == training_seeds.len(),
        "训练池数量须等于训练种子数量"
    );
    let mut pool_results = Vec::with_capacity(training_pools.len());
    for pool in training_pools {
        pool_results.push(
            solve_adaptive_pre_response_compromise_with_training_and_audit_plants_hf_fir(
                cfg,
                xover,
                target,
                pool,
                audit_plants,
                weights,
                joint,
                profiles,
                budget,
                position_weights,
                band_hz,
                emphasis,
                acoustic,
                reference_residual_weights,
            )?,
        );
    }
    AdaptivePreResponseResult::merge_training_pools(pool_results, training_seeds)
}

#[allow(clippy::too_many_arguments)]
fn solve_adaptive_pre_response_compromise_guided_impl(
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    plants: &PlantSet,
    weights: &Weights,
    joint: &JointOptions,
    profiles: &[AdaptivePreResponseProfile],
    budget: &SystemBudgetSearchOptions,
    position_weights: Option<&[f64]>,
    band_hz: (f64, f64),
    emphasis: &CompromiseEmphasis,
    acoustic: &AcousticReferenceCheckOptions,
    perturbation_guided_plants: &[PlantSet],
    guided_mask_mode: PerturbationGuidedMaskMode,
    reference_refinement: bool,
    reference_residual_weights: &[f64],
    audit_plants: Option<&PlantSet>,
) -> Result<AdaptivePreResponseResult> {
    ensure!(!profiles.is_empty(), "自适应搜索至少需要一个训练配置");
    ensure!(
        perturbation_guided_plants
            .iter()
            .all(|plant| plant.n_positions() == plants.n_positions()),
        "扰动引导 plant 与名义 plant 的座位数必须一致"
    );
    let mut results = Vec::with_capacity(profiles.len());
    let mut reference_baseline_audit: Option<AcousticCompromiseAudit> = None;
    for profile in profiles {
        ensure!(!profile.label.trim().is_empty(), "训练配置标签不能为空");
        let reference_audit = if reference_refinement {
            reference_baseline_audit.as_ref()
        } else {
            None
        };
        let search = solve_automatic_pre_response_portfolio_hf_fir_impl(
            cfg,
            xover,
            target,
            plants,
            weights,
            joint,
            &profile.hf,
            budget,
            position_weights,
            band_hz,
            emphasis,
            &profile.exploration_quartic_weights,
            &profile.targeted_quadratic_weights,
            acoustic,
            true,
            perturbation_guided_plants,
            guided_mask_mode,
            reference_audit,
            if reference_refinement {
                reference_residual_weights
            } else {
                &[]
            },
            audit_plants,
        )?;
        if reference_refinement && reference_baseline_audit.is_none() {
            reference_baseline_audit = Some(search.baseline.acoustic_audit.clone());
        }
        results.push(AdaptivePreResponseProfileResult {
            label: profile.label.clone(),
            hf: profile.hf.clone(),
            exploration_quartic_weights: profile.exploration_quartic_weights.clone(),
            targeted_quadratic_weights: profile.targeted_quadratic_weights.clone(),
            search,
        });
    }
    AdaptivePreResponseResult::from_profile_results(results)
}

/// 自适应多训练配置的推荐最终结果：`result` 保留完整搜索结果与旧严格合规改善分类（只作对照），
/// `resolution` 是以指定参考 profile 的真实基线为公共参考、按全部已实算试验产物解析出的最终 FIR
/// （默认入口固定 profile 0；显式参考入口见 `solve_adaptive_pre_response_common_reference_for_profile_hf_fir`）。
/// 调用方应以 `resolution.resolved_artifact` 为最终候选 FIR，并读取 `fallback_to_reference_baseline`
/// 与 `within_internal_acoustic_limits`；本类型仍是研究接口，不是实测、生产默认或 Dirac 认证。
#[derive(Clone, Debug, Serialize)]
pub struct AdaptiveCommonReferenceSolved {
    pub result: AdaptivePreResponseResult,
    pub resolution: AdaptiveCommonReferenceResolution,
}

/// 运行自适应多配置搜索并立即以 profile 0 真实基线为唯一公共参考解析最终 FIR。
/// 解析语义见 `AdaptivePreResponseResult::resolve_all_trials_against_common_reference`：
/// 有 eligible 候选时返回其真实 artifact；无 eligible 时显式回退到参考 profile 保留的基线
/// artifact 并标记 fallback。旧严格字段仍保留在 `result` 中用于对照，不应替代本函数的
/// `resolution.resolved_artifact` 作为最终候选。
#[allow(clippy::too_many_arguments)]
pub fn solve_adaptive_pre_response_common_reference_hf_fir(
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    plants: &PlantSet,
    weights: &Weights,
    joint: &JointOptions,
    profiles: &[AdaptivePreResponseProfile],
    budget: &SystemBudgetSearchOptions,
    position_weights: Option<&[f64]>,
    band_hz: (f64, f64),
    emphasis: &CompromiseEmphasis,
    acoustic: &AcousticReferenceCheckOptions,
) -> Result<AdaptiveCommonReferenceSolved> {
    solve_adaptive_pre_response_common_reference_for_profile_hf_fir(
        cfg,
        xover,
        target,
        plants,
        weights,
        joint,
        profiles,
        budget,
        position_weights,
        band_hz,
        emphasis,
        acoustic,
        0,
    )
}

/// 与 `solve_adaptive_pre_response_common_reference_hf_fir` 相同运行自适应搜索，但显式指定哪个
/// profile 的真实基线作为唯一公共参考（`reference_profile_index`），并把解析结果返回给调用方。
/// 默认推荐仍为 profile 0（original 无相位/幅度训练罚项基线）；本函数让调用方在明确语义的前提下
/// 选择其他参考（例如接入时以当前系统实际基线对应的 profile 为参考），不做自动挑选。越界索引
/// 在解析阶段返回 Err，不重算、不改 FIR，仍是研究接口而非生产/Dirac 认证。
#[allow(clippy::too_many_arguments)]
pub fn solve_adaptive_pre_response_common_reference_for_profile_hf_fir(
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    plants: &PlantSet,
    weights: &Weights,
    joint: &JointOptions,
    profiles: &[AdaptivePreResponseProfile],
    budget: &SystemBudgetSearchOptions,
    position_weights: Option<&[f64]>,
    band_hz: (f64, f64),
    emphasis: &CompromiseEmphasis,
    acoustic: &AcousticReferenceCheckOptions,
    reference_profile_index: usize,
) -> Result<AdaptiveCommonReferenceSolved> {
    solve_adaptive_pre_response_common_reference_with_policy_hf_fir(
        cfg,
        xover,
        target,
        plants,
        weights,
        joint,
        profiles,
        budget,
        position_weights,
        band_hz,
        emphasis,
        acoustic,
        reference_profile_index,
        CommonReferenceAdmissionPolicy::RequireQualifiedReference,
    )
}

/// 自适应搜索 + 公共参考解析的统一策略入口：`reference_profile_index` 指定唯一参考 profile；
/// `policy` 决定参考基线自身未过内部线时采用严格旧契约（该情况无 eligible 候选、回退参考）
/// 还是显式恢复策略（允许候选自身过内部线且相对参考全部守卫不退化时入选）。两种策略都不
/// 放宽候选自身内部线与逐座/参考位/相位/cost 非回归守卫，也不把未合格参考说成合格；只读
/// 已算结果，不重算、不改 FIR。截断/越界参考索引与缺失产物按既有规则 Err。
#[allow(clippy::too_many_arguments)]
pub fn solve_adaptive_pre_response_common_reference_with_policy_hf_fir(
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    plants: &PlantSet,
    weights: &Weights,
    joint: &JointOptions,
    profiles: &[AdaptivePreResponseProfile],
    budget: &SystemBudgetSearchOptions,
    position_weights: Option<&[f64]>,
    band_hz: (f64, f64),
    emphasis: &CompromiseEmphasis,
    acoustic: &AcousticReferenceCheckOptions,
    reference_profile_index: usize,
    policy: CommonReferenceAdmissionPolicy,
) -> Result<AdaptiveCommonReferenceSolved> {
    let result = solve_adaptive_pre_response_compromise_hf_fir(
        cfg,
        xover,
        target,
        plants,
        weights,
        joint,
        profiles,
        budget,
        position_weights,
        band_hz,
        emphasis,
        acoustic,
    )?;
    let resolution = result
        .resolve_all_trials_against_common_reference_with_policy(reference_profile_index, policy)?;
    Ok(AdaptiveCommonReferenceSolved { result, resolution })
}

/// 与 `solve_adaptive_pre_response_common_reference_for_profile_hf_fir` 相同运行自适应搜索并指定
/// 参考 profile，但使用显式恢复准入：允许参考基线自身未过内部线，只要候选自身过内部线且相对
/// 参考全部联合非回归守卫合格即可被选中（例如当前原始基线略高于内部线但存在合格改善候选时）。
/// 这是 opt-in 恢复策略，不改变默认/推荐 wrapper 的“参考也须过内部线”契约；没有合格候选时
/// 仍显式回退参考基线 artifact（fallback=true、within=参考是否合格），不把未合格回退包装成成功。
#[allow(clippy::too_many_arguments)]
pub fn solve_adaptive_pre_response_common_reference_requiring_qualified_candidate_hf_fir(
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    plants: &PlantSet,
    weights: &Weights,
    joint: &JointOptions,
    profiles: &[AdaptivePreResponseProfile],
    budget: &SystemBudgetSearchOptions,
    position_weights: Option<&[f64]>,
    band_hz: (f64, f64),
    emphasis: &CompromiseEmphasis,
    acoustic: &AcousticReferenceCheckOptions,
    reference_profile_index: usize,
) -> Result<AdaptiveCommonReferenceSolved> {
    solve_adaptive_pre_response_common_reference_with_policy_hf_fir(
        cfg,
        xover,
        target,
        plants,
        weights,
        joint,
        profiles,
        budget,
        position_weights,
        band_hz,
        emphasis,
        acoustic,
        reference_profile_index,
        CommonReferenceAdmissionPolicy::RequireQualifiedCandidate,
    )
}

/// 一个 FIR 候选在一组扰动 plant 上真实声学时域审计的跨 trial 摘要。全部按显式内部参考线
/// 计算；不是 Dirac 标准、真实多点或房间级结论。
#[derive(Clone, Debug, Serialize)]
pub struct PerturbedPlantAcousticSummary {
    pub trials: usize,
    pub within_trial_count: usize,
    pub all_within_internal_acoustic_limits: bool,
    pub overall_worst_pre_peak_db: f64,
    pub overall_worst_pre_energy_db: f64,
    pub worst_internal_acoustic_margin_db: f64,
    pub per_trial_within_internal_acoustic_limits: Vec<bool>,
    pub per_trial_worst_pre_peak_db: Vec<f64>,
    pub per_trial_worst_pre_energy_db: Vec<f64>,
    pub worst_pre_peak_db_by_position: Vec<f64>,
    pub worst_pre_energy_db_by_position: Vec<f64>,
}

impl PerturbedPlantAcousticSummary {
    /// 从一组同一 FIR 在不同 plant 上的真实声学审计构造跨 trial 摘要：拒绝空集合、座位数不一致、
    /// 内部参考线不一致/非有限、最差值/逐座最差值非有限。`within` 全按每条审计自带的显式内部线判定，
    /// 摘要本身不改变任何审计结果，也不代表实测或 Dirac 认证。
    pub fn from_audits(audits: &[AcousticCompromiseAudit]) -> Result<Self> {
        ensure!(!audits.is_empty(), "扰动声学审计集合不能为空");
        let position_count = audits[0].positions.len();
        ensure!(
            audits
                .iter()
                .all(|audit| audit.positions.len() == position_count),
            "扰动声学审计各 trial 的座位数不一致"
        );
        let limit_peak = audits[0].limit_pre_peak_db;
        let limit_energy = audits[0].limit_pre_energy_db;
        ensure!(
            limit_peak.is_finite()
                && limit_energy.is_finite()
                && audits.iter().all(|audit| {
                    audit.limit_pre_peak_db == limit_peak
                        && audit.limit_pre_energy_db == limit_energy
                }),
            "扰动声学审计的内部参考线不一致或非有限"
        );
        let mut per_trial_within = Vec::with_capacity(audits.len());
        let mut per_trial_worst_peak = Vec::with_capacity(audits.len());
        let mut per_trial_worst_energy = Vec::with_capacity(audits.len());
        let mut worst_peak_by_position = vec![f64::NEG_INFINITY; position_count];
        let mut worst_energy_by_position = vec![f64::NEG_INFINITY; position_count];
        for audit in audits {
            ensure!(
                audit.worst_pre_peak_db.is_finite() && audit.worst_pre_energy_db.is_finite(),
                "扰动声学审计最差峰前瞬时/能量非有限"
            );
            per_trial_within.push(audit.all_positions_within_internal_limits);
            per_trial_worst_peak.push(audit.worst_pre_peak_db);
            per_trial_worst_energy.push(audit.worst_pre_energy_db);
            for (position_index, position) in audit.positions.iter().enumerate() {
                ensure!(
                    position.max_pre_peak_db.is_finite() && position.max_pre_energy_db.is_finite(),
                    "扰动声学审计逐座位最差峰前瞬时/能量非有限"
                );
                worst_peak_by_position[position_index] =
                    worst_peak_by_position[position_index].max(position.max_pre_peak_db);
                worst_energy_by_position[position_index] =
                    worst_energy_by_position[position_index].max(position.max_pre_energy_db);
            }
        }
        let overall_worst_pre_peak_db = per_trial_worst_peak
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        let overall_worst_pre_energy_db = per_trial_worst_energy
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        let worst_internal_acoustic_margin_db = (limit_peak - overall_worst_pre_peak_db)
            .min(limit_energy - overall_worst_pre_energy_db);
        ensure!(
            worst_internal_acoustic_margin_db.is_finite(),
            "扰动审计最差内部线余量非有限"
        );
        Ok(Self {
            trials: audits.len(),
            within_trial_count: per_trial_within.iter().filter(|within| **within).count(),
            all_within_internal_acoustic_limits: per_trial_within.iter().all(|within| *within),
            overall_worst_pre_peak_db,
            overall_worst_pre_energy_db,
            worst_internal_acoustic_margin_db,
            per_trial_within_internal_acoustic_limits: per_trial_within,
            per_trial_worst_pre_peak_db: per_trial_worst_peak,
            per_trial_worst_pre_energy_db: per_trial_worst_energy,
            worst_pre_peak_db_by_position: worst_peak_by_position,
            worst_pre_energy_db_by_position: worst_energy_by_position,
        })
    }
}

/// 对同一折中 FIR 产物在一组扰动 trial PlantSet 上逐个执行声学审计并聚合为跨 trial 最差摘要
/// （直接复用 \`audit_compromise_hf_fir_acoustically\` 与 \`PerturbedPlantAcousticSummary::from_audits\`）。
/// 空 trial 集合拒绝；不改变审计内部阈值/产物/守卫/选择，仅汇总供留出稳健报告与产品接入复用。
/// 合成扰动稳健性不是实测、真实房间或 Dirac 认证。
pub fn summarize_compromise_artifact_perturbation_robustness(
    cfg: &DualRateConfig,
    xover: &Crossover,
    plant_sets: &[PlantSet],
    artifact: &CompromiseHfFirArtifact,
    acoustic: &AcousticReferenceCheckOptions,
) -> Result<PerturbedPlantAcousticSummary> {
    ensure!(
        !plant_sets.is_empty(),
        "扰动稳健审计至少需要一个 trial plant"
    );
    let mut audits = Vec::with_capacity(plant_sets.len());
    for perturbed in plant_sets {
        audits.push(audit_compromise_hf_fir_acoustically(
            cfg, xover, perturbed, artifact, acoustic,
        )?);
    }
    PerturbedPlantAcousticSummary::from_audits(&audits)
}

/// 逐座合并名义审计与跨扰动最差摘要的一行风险；只读汇总，不改变 FIR/判定，内部上限不是 Dirac 认证。
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SeatPreResponseRiskRow {
    /// 座位索引；与名义审计数组顺序一致（函数要求 reference_position == 数组下标）。
    pub reference_position: usize,
    pub nominal_pre_peak_db: f64,
    pub nominal_pre_energy_db: f64,
    pub perturbed_worst_pre_peak_db: f64,
    pub perturbed_worst_pre_energy_db: f64,
    pub peak_limit_db: f64,
    pub energy_limit_db: f64,
    pub nominal_within_internal_limits: bool,
    pub perturbed_within_internal_limits: bool,
    /// 超过内部限量的 dB 数；未超为 0。
    pub perturbed_peak_excess_db: f64,
    pub perturbed_energy_excess_db: f64,
}

/// 按座位合并名义声学审计与跨扰动最差摘要，返回逐座风险行（含名义/扰动 within 与扰动越线量）。
/// 只汇总已有实算结果，不重算、不改 FIR/守卫；要求名义 positions 按座位索引 0..n 排列、两摘要
/// 座位数一致且数值有限，否则报错而不是猜测对齐。阈值仍只是项目内部参考，不是 Dirac 认证。
pub fn seat_pre_response_risk_rows(
    nominal: &AcousticCompromiseAudit,
    perturbed: &PerturbedPlantAcousticSummary,
) -> Result<Vec<SeatPreResponseRiskRow>> {
    ensure!(!nominal.positions.is_empty(), "逐座风险表至少需要一个座位");
    ensure!(
        nominal.positions.len() == perturbed.worst_pre_peak_db_by_position.len()
            && nominal.positions.len() == perturbed.worst_pre_energy_db_by_position.len(),
        "名义审计与扰动摘要的座位数不一致"
    );
    ensure!(
        nominal.limit_pre_peak_db.is_finite() && nominal.limit_pre_energy_db.is_finite(),
        "逐座风险表的内部参考线必须有限"
    );
    let mut rows = Vec::with_capacity(nominal.positions.len());
    for (index, position) in nominal.positions.iter().enumerate() {
        ensure!(
            position.reference_position == index,
            "名义审计座位必须按座位索引升序排列"
        );
        ensure!(
            position.max_pre_peak_db.is_finite() && position.max_pre_energy_db.is_finite(),
            "名义审计逐座峰前数值必须有限"
        );
        let perturbed_peak = perturbed.worst_pre_peak_db_by_position[index];
        let perturbed_energy = perturbed.worst_pre_energy_db_by_position[index];
        ensure!(
            perturbed_peak.is_finite() && perturbed_energy.is_finite(),
            "扰动摘要逐座峰前数值必须有限"
        );
        let nominal_within = position.max_pre_peak_db <= nominal.limit_pre_peak_db
            && position.max_pre_energy_db <= nominal.limit_pre_energy_db;
        let perturbed_within = perturbed_peak <= nominal.limit_pre_peak_db
            && perturbed_energy <= nominal.limit_pre_energy_db;
        rows.push(SeatPreResponseRiskRow {
            reference_position: index,
            nominal_pre_peak_db: position.max_pre_peak_db,
            nominal_pre_energy_db: position.max_pre_energy_db,
            perturbed_worst_pre_peak_db: perturbed_peak,
            perturbed_worst_pre_energy_db: perturbed_energy,
            peak_limit_db: nominal.limit_pre_peak_db,
            energy_limit_db: nominal.limit_pre_energy_db,
            nominal_within_internal_limits: nominal_within,
            perturbed_within_internal_limits: perturbed_within,
            perturbed_peak_excess_db: (perturbed_peak - nominal.limit_pre_peak_db).max(0.0),
            perturbed_energy_excess_db: (perturbed_energy - nominal.limit_pre_energy_db).max(0.0),
        });
    }
    Ok(rows)
}

/// 返回越线最严重的座位风险行：按该座位峰前能量/峰值越线量中的较大者降序，完全相等保留
/// 较小座位索引；没有任何越线时返回 None。只读选择已有风险行，不改变 FIR、守卫或判定。
pub fn worst_seat_pre_response_risk_row(
    rows: &[SeatPreResponseRiskRow],
) -> Option<&SeatPreResponseRiskRow> {
    let mut worst: Option<&SeatPreResponseRiskRow> = None;
    for row in rows {
        if !row.perturbed_peak_excess_db.is_finite() || !row.perturbed_energy_excess_db.is_finite()
        {
            continue;
        }
        let excess = row
            .perturbed_peak_excess_db
            .max(row.perturbed_energy_excess_db);
        if excess <= 0.0 {
            continue;
        }
        let replace = match worst {
            None => true,
            Some(current) => {
                let current_excess = current
                    .perturbed_peak_excess_db
                    .max(current.perturbed_energy_excess_db);
                excess > current_excess
                    || (excess == current_excess
                        && row.reference_position < current.reference_position)
            }
        };
        if replace {
            worst = Some(row);
        }
    }
    worst
}

/// 确定性 splitmix64 映射到 [0,1)，用于可复现研究扰动；不使用系统随机数。
fn research_perturbation_uniform(mut value: u64) -> f64 {
    value = value.wrapping_add(0x9E37_79B9_7F4A_7C15);
    value = (value ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    value ^= value >> 31;
    (value >> 11) as f64 / ((1u64 << 53) as f64)
}

/// 生成确定性合成的 plant 扰动集合：每个位置/扬声器/频点对复响应乘性加入独立均匀
/// `±amplitude_db` 幅度误差和 `±phase_deg` 相位误差，按 `seeds × trials_per_seed` 顺序展开。
/// 仅用于研究性压力测试，不是实测房间/麦克风重复性模型，也不是生产默认。`amplitude_db` 与
/// `phase_deg` 必须有限非负；`seeds` 非空且至多 32 个；`trials_per_seed` 须在 `1..=32`。
pub fn research_perturbed_plant_sets(
    base: &PlantSet,
    amplitude_db: f64,
    phase_deg: f64,
    seeds: &[u64],
    trials_per_seed: usize,
) -> Result<Vec<PlantSet>> {
    ensure!(
        amplitude_db.is_finite() && amplitude_db >= 0.0,
        "扰动幅度必须为有限非负数"
    );
    ensure!(
        phase_deg.is_finite() && phase_deg >= 0.0,
        "扰动相位必须为有限非负数"
    );
    ensure!(!seeds.is_empty(), "扰动种子列表不能为空");
    ensure!(seeds.len() <= 32, "扰动种子最多 32 个");
    ensure!(
        (1..=32).contains(&trials_per_seed),
        "每种子扰动试验数须在 1..=32"
    );
    let phase_rad = phase_deg.to_radians();
    let mut sets = Vec::with_capacity(seeds.len() * trials_per_seed);
    for &seed in seeds {
        for trial_index in 0..trials_per_seed {
            let mut perturbed = base.clone();
            for (position_index, position) in perturbed.positions.iter_mut().enumerate() {
                for (speaker_index, speaker) in position.h.iter_mut().enumerate() {
                    for (bin_index, response) in speaker.iter_mut().enumerate() {
                        let key = seed
                            ^ ((trial_index as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15))
                            ^ ((position_index as u64 + 1).wrapping_mul(0xD1B5_4A32_D192_ED03))
                            ^ ((speaker_index as u64 + 1).wrapping_mul(0x94D0_49BB_1331_11EB))
                            ^ ((bin_index as u64 + 1).wrapping_mul(0xBF58_476D_1CE4_E5B9));
                        let gain_db =
                            amplitude_db * (2.0 * research_perturbation_uniform(key) - 1.0);
                        let angle = phase_rad
                            * (2.0 * research_perturbation_uniform(key ^ 0xA5A5_A5A5_A5A5_A5A5)
                                - 1.0);
                        *response *=
                            crate::linalg::Cx::from_polar(10f64.powf(gain_db / 20.0), angle);
                    }
                }
            }
            sets.push(perturbed);
        }
    }
    Ok(sets)
}

#[cfg(test)]
mod automatic_pre_response_tests {
    use super::*;

    fn report(
        index: usize,
        peak_db: f64,
        energy_db: f64,
    ) -> crate::selected_plan_time_domain::AcousticReferenceReport {
        crate::selected_plan_time_domain::AcousticReferenceReport {
            reference_position: index,
            expected_peak_sample: 0,
            resampler_side_delay_samples: 0,
            pre_window_samples: 96,
            max_pre_peak_db: peak_db,
            max_pre_energy_db: energy_db,
            limit_pre_peak_db: -40.0,
            limit_pre_energy_db: -40.0,
            channels: Vec::new(),
        }
    }

    fn audit(peaks: &[f64], energies: &[f64]) -> AcousticCompromiseAudit {
        let positions: Vec<_> = (0..peaks.len())
            .map(|i| report(i, peaks[i], energies[i]))
            .collect();
        let worst_peak = positions
            .iter()
            .map(|p| p.max_pre_peak_db)
            .fold(f64::NEG_INFINITY, f64::max);
        let worst_energy = positions
            .iter()
            .map(|p| p.max_pre_energy_db)
            .fold(f64::NEG_INFINITY, f64::max);
        AcousticCompromiseAudit {
            pre_window_samples: 96,
            limit_pre_peak_db: -40.0,
            limit_pre_energy_db: -40.0,
            worst_pre_peak_db: worst_peak,
            worst_pre_peak_positions: vec![0],
            worst_pre_energy_db: worst_energy,
            worst_pre_energy_positions: vec![0],
            energy_margin_db: -40.0 - worst_energy,
            peak_margin_db: -40.0 - worst_peak,
            all_positions_within_internal_limits: peaks.iter().all(|p| *p <= -40.0)
                && energies.iter().all(|e| *e <= -40.0),
            positions,
        }
    }

    fn trial(
        stage: PreResponseTrialStage,
        cost: f64,
        audit: AcousticCompromiseAudit,
    ) -> PreResponseTrial {
        PreResponseTrial {
            stage,
            penalty: PreResponsePenaltySetting {
                pre_response_weight: 0.0,
                pre_response_quartic_weight: 0.0,
                pre_response_quadratic_seat_weights: Vec::new(),
                pre_response_ratio_weight: 0.0,
                pre_response_ratio_target_db: Vec::new(),
            },
            candidate_index: 0,
            system_delay_samples: 960,
            hf_taps: 1024,
            compromise: MultipointCompromiseReport {
                band_hz: COMPROMISE_FULL_BAND_HZ,
                reference_position: 0,
                emphasis: CompromiseEmphasis {
                    reference: 1.0,
                    other_weighted_average: 1.0,
                    worst_other: 1.0,
                },
                positions: vec![PositionBandEvaluation {
                    position_index: 0,
                    name: "皇帝位".into(),
                    raw_weight: 1.0,
                    normalized_weight: 1.0,
                    is_reference: true,
                    magnitude_mean_abs_dev_db: 0.05,
                    magnitude_max_abs_dev_db: 10.0,
                    magnitude_mean_signed_dev_db: 0.0,
                    phase_rms_err_deg: 1.0,
                    complex_rms_err_db: -20.0,
                    mean_group_delay_ms: 2.0,
                    max_group_delay_ms: 2.5,
                    magnitude_samples: 10,
                }],
                reference_error_db: 0.0,
                other_weighted_average_error_db: 0.0,
                worst_other_error_db: 0.0,
                worst_other_position: 0,
                worst_other_excess_over_reference_db: 0.0,
                weighted_cost_db: cost,
                reference_phase_error_deg: 0.0,
                other_weighted_average_phase_error_deg: 0.0,
                worst_other_phase_error_deg: 0.0,
                worst_other_phase_position: 0,
                weighted_phase_cost_deg: 0.0,
                weighted_total_score: cost,
                reference_mean_group_delay_ms: 2.0,
                reference_max_group_delay_ms: 2.5,
                other_weighted_average_mean_group_delay_ms: 2.0,
                other_weighted_average_max_group_delay_ms: 2.5,
                worst_other_mean_group_delay_ms: 2.0,
                worst_other_mean_group_delay_position: 0,
                worst_other_max_group_delay_ms: 2.5,
                worst_other_max_group_delay_position: 0,
            },
            acoustic_audit: audit,
        }
    }

    #[test]
    fn detects_each_actually_regressing_energy_position_and_ignores_improving_peers() {
        let baseline = audit(
            &[-53.0, -52.0, -52.0, -52.0, -52.0],
            &[-44.665, -40.545, -42.416, -41.332, -42.204],
        );
        let exploration = audit(
            &[-57.0, -56.0, -56.0, -56.0, -56.0],
            &[-45.2, -40.9, -42.44, -41.68, -41.95],
        );
        assert_eq!(
            pre_response_energy_regressed_positions(&baseline, &exploration).unwrap(),
            vec![4]
        );
        let mut missing = exploration.clone();
        missing.positions.pop();
        assert!(pre_response_energy_regressed_positions(&baseline, &missing).is_err());
    }

    #[test]
    fn detects_peak_only_regression_positions_and_unions_them_with_energy() {
        let baseline = audit(
            &[-53.0, -52.0, -52.0, -52.0, -52.0],
            &[-44.665, -40.545, -42.416, -41.332, -42.204],
        );
        let mut exploration = audit(
            &[-57.0, -51.8, -56.0, -56.0, -56.0],
            &[-45.2, -40.9, -42.44, -41.68, -41.95],
        );
        let energy = pre_response_energy_regressed_positions(&baseline, &exploration).unwrap();
        let peak = pre_response_peak_regressed_positions(&baseline, &exploration).unwrap();
        assert_eq!(energy, vec![4]);
        assert_eq!(peak, vec![1]);
        assert_eq!(union_regressed_positions(&energy, &peak), vec![1, 4]);
        assert_eq!(union_regressed_positions(&[], &[]), Vec::<usize>::new());
        exploration.positions.pop();
        assert!(pre_response_peak_regressed_positions(&baseline, &exploration).is_err());
    }

    #[test]
    fn selects_only_stage_with_no_frequency_or_worst_acoustic_regression() {
        let base_audit = audit(
            &[-53.418, -52.156, -52.545, -52.426, -52.95],
            &[-44.665, -40.545, -42.416, -41.332, -42.204],
        );
        // 默认夹具类型：探索轮能量座位4退/频率总代价升而不及格；定向轮全部核心门槛不回归且频率更低。
        let exploration = trial(
            PreResponseTrialStage::Exploration,
            4.2056,
            audit(
                &[-57.6, -56.1, -55.5, -56.5, -57.1],
                &[-45.24, -40.91, -42.44, -41.68, -41.94],
            ),
        );
        let refined = trial(
            PreResponseTrialStage::TargetedRefinement,
            4.1919,
            audit(
                &[-57.54, -55.56, -56.37, -55.99, -56.76],
                &[-45.25, -40.88, -42.78, -41.68, -42.36],
            ),
        );
        let mut trials = vec![
            trial(
                PreResponseTrialStage::Baseline,
                4.192392,
                base_audit.clone(),
            ),
            exploration,
        ];
        trials.push(refined);
        assert_eq!(
            select_pre_response_trial(&trials).unwrap(),
            PreResponseTrialStage::TargetedRefinement
        );
        // 其它种子类型：即使某个峰瞬时变好，最差能量和频率总代价都退时不得选探索/定向轮。
        let mut regressed = trials;
        regressed[2].compromise.weighted_cost_db = 4.05883;
        regressed[2].acoustic_audit = audit(
            &[-57.4, -55.86, -57.1, -55.91, -56.73],
            &[-44.74, -40.599, -42.69, -41.389, -42.35],
        );
        regressed[0].compromise.weighted_cost_db = 4.050091;
        regressed[0].acoustic_audit = audit(
            &[-51.47, -52.24, -50.93, -51.72, -51.81],
            &[-44.803, -40.852, -42.711, -41.550, -42.123],
        );
        assert_eq!(
            select_pre_response_trial(&regressed).unwrap(),
            PreResponseTrialStage::Baseline
        );
    }

    #[test]
    fn portfolio_selection_returns_exact_index_among_multiple_strengths_and_keeps_baseline_on_ties()
    {
        let base = trial(
            PreResponseTrialStage::Baseline,
            4.050091,
            audit(
                &[-51.47, -52.24, -50.93, -51.72, -51.81],
                &[-44.803, -40.852, -42.711, -41.550, -42.123],
            ),
        );
        // 较强探索：时域很稳但固定加权频率总代价回退，应淘汰。
        let hard_explore = trial(
            PreResponseTrialStage::Exploration,
            4.052358,
            audit(
                &[-58.0, -56.3, -57.0, -56.4, -57.2],
                &[-45.5, -41.2, -42.8, -41.9, -42.5],
            ),
        );
        // 较软探索：座位2实际能量回退且频率也回退，应淘汰。
        let soft_explore = trial(
            PreResponseTrialStage::Exploration,
            4.057553,
            audit(
                &[-57.9, -56.3, -57.0, -56.4, -57.2],
                &[-45.2, -40.999, -42.156, -41.756, -42.37],
            ),
        );
        // 软探索反馈后的定向轮：同名的探索候选有多个，必须返回轮次索引而非只返回阶段标签。
        let soft_refinement = trial(
            PreResponseTrialStage::TargetedRefinement,
            4.049910,
            audit(
                &[-56.54, -55.07, -56.31, -55.16, -55.95],
                &[-45.06, -40.884, -42.778, -41.622, -42.608],
            ),
        );
        let trials = vec![base, hard_explore, soft_explore, soft_refinement];
        assert_eq!(select_pre_response_trial_index(&trials).unwrap(), 3);
        // 数值容差内并列不算改善，保持较早的真实基线。
        let mut tied = trials;
        tied[3].compromise.weighted_cost_db = tied[0].compromise.weighted_cost_db - 5e-13;
        assert_eq!(select_pre_response_trial_index(&tied).unwrap(), 0);
        // 全局最差能量即使优于基线，只差一个硬条件也不能入选。
        let mut bad_energy = tied;
        bad_energy[3].compromise.weighted_cost_db = 4.049910;
        bad_energy[3].acoustic_audit = audit(
            &[-56.54, -55.07, -56.31, -55.16, -55.95],
            &[-45.06, -40.80, -42.778, -41.622, -42.608],
        );
        assert_eq!(select_pre_response_trial_index(&bad_energy).unwrap(), 0);
    }

    #[test]
    fn per_position_guard_rejects_camouflaged_acoustic_regression_and_accepts_collective_improvement(
    ) {
        let base = trial(
            PreResponseTrialStage::Baseline,
            4.050091,
            audit(&[-52.0, -51.0, -53.0], &[-44.0, -40.8, -42.0]),
        );
        // 总cost更低、最差能量从-40.8改善到-41.0，但座位0能量从-44.0退化到-43.9：不能拿其他座位掩盖。
        let hidden_energy = trial(
            PreResponseTrialStage::TargetedRefinement,
            4.045,
            audit(&[-52.0, -52.0, -53.0], &[-43.9, -41.0, -42.0]),
        );
        assert_eq!(
            select_pre_response_trial_index(&[base.clone(), hidden_energy]).unwrap(),
            0
        );
        // 各座能量均不退化，但座位0峰值从-52.0退化到-51.9，即使全局最差由-51.0改善到-51.9也拒绝。
        let hidden_peak = trial(
            PreResponseTrialStage::TargetedRefinement,
            4.045,
            audit(&[-51.9, -54.0, -53.0], &[-44.1, -41.0, -42.0]),
        );
        assert_eq!(
            select_pre_response_trial_index(&[base.clone(), hidden_peak]).unwrap(),
            0
        );
        // 每个座位的瞬时与能量、全局最差和总cost均不退化且cost严格更低：才可替代基线。
        let genuinely_better = trial(
            PreResponseTrialStage::TargetedRefinement,
            4.049,
            audit(&[-52.1, -51.1, -53.1], &[-44.1, -40.9, -42.1]),
        );
        assert_eq!(
            select_pre_response_trial_index(&[base, genuinely_better]).unwrap(),
            1
        );
    }

    #[test]
    fn reference_anchor_rejects_either_reference_frequency_regression_even_if_total_cost_is_lower()
    {
        let base = trial(
            PreResponseTrialStage::Baseline,
            4.050091,
            audit(&[-52.0, -52.0, -52.0], &[-44.0, -41.0, -42.0]),
        );
        let passing = || {
            trial(
                PreResponseTrialStage::TargetedRefinement,
                4.040,
                audit(&[-53.0, -53.0, -53.0], &[-44.1, -41.1, -42.1]),
            )
        };
        // 皇帝位均值幅度误差从.05退到.0501：其他座/总cost/逐座时域再好也不选。
        let mut magnitude_regressed = passing();
        magnitude_regressed.compromise.positions[0].magnitude_mean_abs_dev_db = 0.0501;
        assert_eq!(
            select_pre_response_trial_index(&[base.clone(), magnitude_regressed]).unwrap(),
            0
        );
        // 皇帝位复数RMS从-20退化到-19.99，同样拒绝。
        let mut complex_regressed = passing();
        complex_regressed.compromise.positions[0].complex_rms_err_db = -19.99;
        assert_eq!(
            select_pre_response_trial_index(&[base.clone(), complex_regressed]).unwrap(),
            0
        );
        // 缺少主锚指标不能默认放行。
        let mut missing_reference = passing();
        missing_reference.compromise.positions.clear();
        assert_eq!(
            select_pre_response_trial_index(&[base.clone(), missing_reference]).unwrap(),
            0
        );
        // 两项均改善且其余联合条件满足才可选。
        let mut both_improved = passing();
        both_improved.compromise.positions[0].magnitude_mean_abs_dev_db = 0.049;
        both_improved.compromise.positions[0].complex_rms_err_db = -20.1;
        assert_eq!(
            select_pre_response_trial_index(&[base, both_improved]).unwrap(),
            1
        );
    }

    #[test]
    fn phase_guard_rejects_any_measured_position_phase_regression_even_with_lower_cost_and_time() {
        let mut base = trial(
            PreResponseTrialStage::Baseline,
            4.050091,
            audit(&[-52.0, -52.0], &[-44.0, -41.0]),
        );
        let mut other_on_base = base.compromise.positions[0].clone();
        other_on_base.position_index = 1;
        other_on_base.name = "其他座位".into();
        other_on_base.is_reference = false;
        other_on_base.phase_rms_err_deg = 1.2;
        base.compromise.positions.push(other_on_base.clone());
        let mut candidate = trial(
            PreResponseTrialStage::TargetedRefinement,
            4.040,
            audit(&[-53.0, -53.0], &[-44.1, -41.1]),
        );
        candidate.compromise.positions[0].phase_rms_err_deg = 0.9;
        let mut other_on_candidate = other_on_base;
        other_on_candidate.phase_rms_err_deg = 1.21;
        candidate.compromise.positions.push(other_on_candidate);
        // 皇帝位和其他非相位指标都改善/更低cost，但非参考座位1相位RMS +0.01度退化→拒绝。
        assert_eq!(
            select_pre_response_trial_index(&[base.clone(), candidate.clone()]).unwrap(),
            0
        );
        // 非参考座位相位不退化，但皇帝位相位从1.0上升到1.01度→仍拒绝。
        candidate.compromise.positions[1].phase_rms_err_deg = 1.19;
        candidate.compromise.positions[0].phase_rms_err_deg = 1.01;
        assert_eq!(
            select_pre_response_trial_index(&[base.clone(), candidate.clone()]).unwrap(),
            0
        );
        // 两个已测座位相位都不退化且其余联合条件满足才可选。
        candidate.compromise.positions[0].phase_rms_err_deg = 0.99;
        assert_eq!(
            select_pre_response_trial_index(&[base, candidate]).unwrap(),
            1
        );
    }

    #[test]
    fn guard_compliant_improvement_requires_selected_candidate_and_both_eligibility_flags() {
        // 只有非基线选中且基线与选中都过内部线才可称改善；任一 false 都不能入选多profile赢家。
        for stage in [
            PreResponseTrialStage::Baseline,
            PreResponseTrialStage::Exploration,
            PreResponseTrialStage::TargetedRefinement,
        ] {
            for baseline_within in [false, true] {
                for selected_within in [false, true] {
                    let expected = stage != PreResponseTrialStage::Baseline
                        && baseline_within
                        && selected_within;
                    assert_eq!(
                        guard_compliant_improvement_fields(stage, baseline_within, selected_within),
                        expected
                    );
                }
            }
        }
    }

    #[test]
    fn merge_training_pools_prefixes_profiles_and_validates_seed_count() {
        let reference = trial(
            PreResponseTrialStage::Baseline,
            4.0,
            audit(&[-50.0, -50.0], &[-45.0, -45.0]),
        );
        let other = trial(
            PreResponseTrialStage::Baseline,
            3.0,
            audit(&[-50.0, -50.0], &[-45.0, -45.0]),
        );
        let pool_a =
            AdaptivePreResponseResult::from_profile_results(vec![retained_baseline_profile(
                "参考",
                reference.clone(),
                true,
            )])
            .unwrap();
        let pool_b =
            AdaptivePreResponseResult::from_profile_results(vec![retained_baseline_profile(
                "第二池",
                other,
                true,
            )])
            .unwrap();
        let merged = AdaptivePreResponseResult::merge_training_pools(
            vec![pool_a, pool_b],
            &[20261227, 20261228],
        )
        .unwrap();
        assert_eq!(merged.profiles.len(), 2);
        assert_eq!(merged.profiles[0].label, "pool0_train20261227_参考");
        assert_eq!(merged.profiles[1].label, "pool1_train20261228_第二池");
        assert_eq!(
            merged.profiles[0].search.selected_stage,
            PreResponseTrialStage::Baseline
        );
        assert!(AdaptivePreResponseResult::merge_training_pools(Vec::new(), &[]).is_err());
        let single =
            AdaptivePreResponseResult::from_profile_results(vec![retained_baseline_profile(
                "参考", reference, true,
            )])
            .unwrap();
        assert!(AdaptivePreResponseResult::merge_training_pools(vec![single], &[1, 2]).is_err());
    }

    fn search_result(
        cost: f64,
        stage: PreResponseTrialStage,
        baseline_within: bool,
        selected_within: bool,
    ) -> AutomaticPreResponseSearchResult {
        let fixture = trial(
            stage,
            cost,
            audit(&[-50.0, -50.0, -50.0], &[-45.0, -45.0, -45.0]),
        );
        let artifact = CompromiseHfFirArtifact {
            candidate_index: fixture.candidate_index,
            system_delay_samples: fixture.system_delay_samples,
            hf_taps: fixture.hf_taps,
            source: CompromiseSolutionSource::StandardJointBaseline,
            lf_taps: 0,
            lf_filters: Vec::new(),
            hf_fir: Vec::new(),
            compromise: fixture.compromise.clone(),
        };
        AutomaticPreResponseSearchResult {
            baseline: fixture,
            attempts: Vec::new(),
            selected_strength_index: None,
            selected_target_weight_index: None,
            selected_stage: stage,
            baseline_within_internal_acoustic_limits: baseline_within,
            selected_within_internal_acoustic_limits: selected_within,
            artifact,
            trial_artifacts: Vec::new(),
        }
    }

    fn profile_result(
        label: &str,
        search: AutomaticPreResponseSearchResult,
    ) -> AdaptivePreResponseProfileResult {
        AdaptivePreResponseProfileResult {
            label: label.to_string(),
            hf: SystemHfOptions::default(),
            exploration_quartic_weights: vec![250_000_000.0],
            targeted_quadratic_weights: vec![2000.0],
            search,
        }
    }

    #[test]
    fn adaptive_selection_ignores_baseline_fallback_and_ineligible_profiles() {
        // 无论回退到“合格基线”还是某个低 cost 但没通过资格标志的候选，都不能作为自适应赢家。
        let fallback_only = AdaptivePreResponseResult::from_profile_results(vec![
            profile_result(
                "原始配置",
                search_result(3.5, PreResponseTrialStage::Baseline, true, true),
            ),
            profile_result(
                "平衡配置",
                search_result(3.2, PreResponseTrialStage::TargetedRefinement, true, false),
            ),
            profile_result(
                "不合格基线",
                search_result(3.1, PreResponseTrialStage::Exploration, false, true),
            ),
        ])
        .unwrap();
        assert_eq!(fallback_only.selected_profile_index, None);
        assert_eq!(fallback_only.selected_label, None);
        assert!(fallback_only.artifact.is_none());
        assert!(!fallback_only.has_guard_compliant_improvement());
        assert_eq!(fallback_only.profiles.len(), 3);
    }

    #[test]
    fn adaptive_selection_takes_lowest_cost_compliant_improvement_and_its_real_artifact() {
        let chosen = AdaptivePreResponseResult::from_profile_results(vec![
            profile_result(
                "较贵改善",
                search_result(4.0, PreResponseTrialStage::TargetedRefinement, true, true),
            ),
            profile_result(
                "较便宜探索改善",
                search_result(3.9, PreResponseTrialStage::Exploration, true, true),
            ),
            profile_result(
                "较低价但基线不合格",
                search_result(3.7, PreResponseTrialStage::TargetedRefinement, false, true),
            ),
        ])
        .unwrap();
        assert_eq!(chosen.selected_profile_index, Some(1));
        assert_eq!(chosen.selected_label.as_deref(), Some("较便宜探索改善"));
        assert!(chosen.has_guard_compliant_improvement());
        let artifact = chosen.artifact.as_ref().unwrap();
        assert_eq!(artifact.compromise.weighted_cost_db, 3.9);
        assert_eq!(artifact.candidate_index, 0);
    }

    #[test]
    fn adaptive_selection_keeps_earlier_profile_on_equal_cost_and_rejects_empty_profiles() {
        let chosen = AdaptivePreResponseResult::from_profile_results(vec![
            profile_result(
                "先列同等成本",
                search_result(3.8, PreResponseTrialStage::Exploration, true, true),
            ),
            profile_result(
                "后列同等成本",
                search_result(3.8, PreResponseTrialStage::TargetedRefinement, true, true),
            ),
        ])
        .unwrap();
        assert_eq!(chosen.selected_profile_index, Some(0));
        assert_eq!(chosen.selected_label.as_deref(), Some("先列同等成本"));
        assert!(AdaptivePreResponseResult::from_profile_results(Vec::new()).is_err());
    }

    #[test]
    fn adaptive_profile_validation_rejects_blank_labels_and_empty_profiles_without_solving(
    ) -> Result<()> {
        let cfg = DualRateConfig::default();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let sim = crate::sim::SimSpec {
            n_positions: 3,
            ..crate::sim::SimSpec::default()
        };
        let (plants, _) = crate::sim::synthetic_plants(&cfg, &sim)?;
        let target = crate::sim::synthetic_target(&cfg);
        let weights = Weights::default_for(&cfg);
        let joint = JointOptions::from_config(&cfg);
        let budget = SystemBudgetSearchOptions::new(60.0, 20.0);
        let emphasis = CompromiseEmphasis {
            reference: 1.0,
            other_weighted_average: 1.0,
            worst_other: 1.0,
        };
        let acoustic = AcousticReferenceCheckOptions::for_config(&cfg);
        let blank = AdaptivePreResponseProfile {
            label: "  ".into(),
            hf: SystemHfOptions::default(),
            exploration_quartic_weights: vec![250_000_000.0],
            targeted_quadratic_weights: vec![2000.0],
        };
        assert!(solve_adaptive_pre_response_compromise_hf_fir(
            &cfg,
            &xover,
            &target,
            &plants,
            &weights,
            &joint,
            &[blank],
            &budget,
            None,
            COMPROMISE_FULL_BAND_HZ,
            &emphasis,
            &acoustic,
        )
        .is_err());
        assert!(solve_adaptive_pre_response_compromise_hf_fir(
            &cfg,
            &xover,
            &target,
            &plants,
            &weights,
            &joint,
            &[],
            &budget,
            None,
            COMPROMISE_FULL_BAND_HZ,
            &emphasis,
            &acoustic,
        )
        .is_err());
        Ok(())
    }

    fn artifact_from_trial(trial: &PreResponseTrial) -> CompromiseHfFirArtifact {
        CompromiseHfFirArtifact {
            candidate_index: trial.candidate_index,
            system_delay_samples: trial.system_delay_samples,
            hf_taps: trial.hf_taps,
            source: CompromiseSolutionSource::StandardJointBaseline,
            lf_taps: 0,
            lf_filters: Vec::new(),
            hf_fir: Vec::new(),
            compromise: trial.compromise.clone(),
        }
    }

    fn baseline_profile_result(
        label: &str,
        baseline: PreResponseTrial,
        within_flag: bool,
    ) -> AdaptivePreResponseProfileResult {
        let artifact = artifact_from_trial(&baseline);
        profile_result(
            label,
            AutomaticPreResponseSearchResult {
                baseline,
                attempts: Vec::new(),
                selected_strength_index: None,
                selected_target_weight_index: None,
                selected_stage: PreResponseTrialStage::Baseline,
                baseline_within_internal_acoustic_limits: within_flag,
                selected_within_internal_acoustic_limits: within_flag,
                artifact,
                trial_artifacts: Vec::new(),
            },
        )
    }

    fn targeted_profile_result(
        label: &str,
        baseline: PreResponseTrial,
        refined: PreResponseTrial,
    ) -> AdaptivePreResponseProfileResult {
        let mut exploration = refined.clone();
        exploration.stage = PreResponseTrialStage::Exploration;
        let artifact = artifact_from_trial(&refined);
        let baseline_within = baseline.acoustic_audit.all_positions_within_internal_limits;
        let selected_within = refined.acoustic_audit.all_positions_within_internal_limits;
        profile_result(
            label,
            AutomaticPreResponseSearchResult {
                baseline,
                attempts: vec![AutomaticPreResponseSearchAttempt {
                    quartic_weight: 500_000_000.0,
                    regressed_energy_positions: Vec::new(),
                    regressed_peak_positions: Vec::new(),
                    exploration,
                    refinements: vec![AutomaticPreResponseRefinement {
                        target_quadratic_weight: 2000.0,
                        trial: refined,
                        reference_residual_round: None,
                    }],
                }],
                selected_strength_index: Some(0),
                selected_target_weight_index: Some(0),
                selected_stage: PreResponseTrialStage::TargetedRefinement,
                baseline_within_internal_acoustic_limits: baseline_within,
                selected_within_internal_acoustic_limits: selected_within,
                artifact,
                trial_artifacts: Vec::new(),
            },
        )
    }

    #[test]
    fn common_reference_selects_other_profiles_qualified_fallback_baseline_when_better_and_nonregressing(
    ) {
        let reference_baseline = trial(
            PreResponseTrialStage::Baseline,
            4.1924,
            audit(&[-53.4, -52.2], &[-44.7, -40.60]),
        );
        let reference_improved = trial(
            PreResponseTrialStage::TargetedRefinement,
            4.1919,
            audit(&[-55.5, -55.6], &[-44.8, -40.9]),
        );
        let other_baseline = trial(
            PreResponseTrialStage::Baseline,
            4.1626,
            audit(&[-55.0, -55.1], &[-44.9, -40.7]),
        );
        let adaptive = AdaptivePreResponseResult::from_profile_results(vec![
            targeted_profile_result("原始配置改善", reference_baseline, reference_improved),
            baseline_profile_result("平衡配置合格回退", other_baseline, true),
        ])
        .unwrap();
        // 原严格改善策略仍选自身有合规改善的 profile 0。
        assert_eq!(adaptive.selected_profile_index, Some(0));
        let selection = adaptive.select_against_common_reference(0).unwrap();
        assert!(selection.reference_within_internal_acoustic_limits);
        assert_eq!(selection.selected_profile_index, Some(1));
        assert_eq!(
            selection.selected_label.as_deref(),
            Some("平衡配置合格回退")
        );
        assert_eq!(
            selection
                .artifact
                .as_ref()
                .unwrap()
                .compromise
                .weighted_cost_db,
            4.1626
        );
        assert!(selection
            .evaluations
            .iter()
            .all(|evaluation| evaluation.eligible));
    }

    #[test]
    fn common_reference_rejects_lower_cost_baseline_with_hidden_seat_regression_under_better_global_metrics(
    ) {
        let reference_baseline = trial(
            PreResponseTrialStage::Baseline,
            4.1924,
            audit(&[-50.0, -50.0], &[-40.50, -45.0]),
        );
        let reference_improved = trial(
            PreResponseTrialStage::TargetedRefinement,
            4.1919,
            audit(&[-52.0, -52.0], &[-41.0, -45.5]),
        );
        let hidden_regression_baseline = trial(
            PreResponseTrialStage::Baseline,
            3.5,
            audit(&[-52.0, -52.0], &[-40.80, -44.9]),
        );
        let adaptive = AdaptivePreResponseResult::from_profile_results(vec![
            targeted_profile_result("原始配置改善", reference_baseline, reference_improved),
            baseline_profile_result("较低费用但隐藏逐座回退", hidden_regression_baseline, true),
        ])
        .unwrap();
        let selection = adaptive.select_against_common_reference(0).unwrap();
        let other = &selection.evaluations[1];
        assert!(other.selected_trial_resolved);
        assert!(other.within_internal_acoustic_limits);
        assert!(other.cost_nonregression);
        assert!(other.global_pre_response_nonregression);
        assert!(!other.per_position_pre_response_nonregression);
        assert!(other.reference_frequency_nonregression);
        assert!(other.per_position_phase_nonregression);
        assert!(!other.eligible);
        assert_eq!(selection.selected_profile_index, Some(0));
        assert_eq!(
            selection
                .artifact
                .as_ref()
                .unwrap()
                .compromise
                .weighted_cost_db,
            4.1919
        );
    }

    #[test]
    fn common_reference_requires_qualified_reference_or_returns_none() {
        let unqualified_reference_baseline = trial(
            PreResponseTrialStage::Baseline,
            4.1924,
            audit(&[-51.0, -51.0], &[-39.2, -44.0]),
        );
        let qualified_other = trial(
            PreResponseTrialStage::Baseline,
            4.0,
            audit(&[-55.0, -55.0], &[-45.0, -45.0]),
        );
        let adaptive = AdaptivePreResponseResult::from_profile_results(vec![
            baseline_profile_result("不合格参考", unqualified_reference_baseline, false),
            baseline_profile_result("字面合格其他配置", qualified_other, true),
        ])
        .unwrap();
        let selection = adaptive.select_against_common_reference(0).unwrap();
        assert!(!selection.reference_within_internal_acoustic_limits);
        assert_eq!(selection.selected_profile_index, None);
        assert!(selection.artifact.is_none());
        assert!(selection.evaluations[1].within_internal_acoustic_limits);
        assert!(!selection.evaluations[1].eligible);
        assert!(adaptive.select_against_common_reference(2).is_err());
    }

    #[test]
    fn common_reference_marks_unresolved_or_cost_mismatched_selected_trial_ineligible() {
        let reference_baseline = trial(
            PreResponseTrialStage::Baseline,
            4.1924,
            audit(&[-53.4, -52.2], &[-44.7, -40.60]),
        );
        let reference_improved = trial(
            PreResponseTrialStage::TargetedRefinement,
            4.1919,
            audit(&[-55.5, -55.6], &[-44.8, -40.9]),
        );
        let other_baseline = trial(
            PreResponseTrialStage::Baseline,
            4.1626,
            audit(&[-55.0, -55.1], &[-44.9, -40.7]),
        );
        let mut mismatched = targeted_profile_result(
            "产物代价不一致",
            other_baseline.clone(),
            reference_improved.clone(),
        );
        mismatched.search.artifact.compromise.weighted_cost_db = 3.0;
        let mut unresolved = baseline_profile_result("指向缺失候选", other_baseline, true);
        unresolved.search.selected_stage = PreResponseTrialStage::TargetedRefinement;
        let adaptive = AdaptivePreResponseResult::from_profile_results(vec![
            targeted_profile_result("参考改善", reference_baseline, reference_improved),
            mismatched,
            unresolved,
        ])
        .unwrap();
        let selection = adaptive.select_against_common_reference(0).unwrap();
        assert!(selection.evaluations[0].eligible);
        assert!(!selection.evaluations[1].selected_trial_resolved);
        assert!(!selection.evaluations[1].eligible);
        assert!(!selection.evaluations[2].selected_trial_resolved);
        assert!(!selection.evaluations[2].eligible);
        assert_eq!(selection.selected_profile_index, Some(0));
    }

    fn retained_baseline_profile(
        label: &str,
        baseline: PreResponseTrial,
        within: bool,
    ) -> AdaptivePreResponseProfileResult {
        let artifact = artifact_from_trial(&baseline);
        let candidate = PreResponseTrialArtifact {
            stage: PreResponseTrialStage::Baseline,
            strength_index: None,
            target_index: None,
            artifact: artifact.clone(),
        };
        profile_result(
            label,
            AutomaticPreResponseSearchResult {
                baseline,
                attempts: Vec::new(),
                selected_strength_index: None,
                selected_target_weight_index: None,
                selected_stage: PreResponseTrialStage::Baseline,
                baseline_within_internal_acoustic_limits: within,
                selected_within_internal_acoustic_limits: within,
                artifact,
                trial_artifacts: vec![candidate],
            },
        )
    }

    #[test]
    fn all_trials_common_reference_selects_rejected_intermediate_candidate_and_real_artifact() {
        let reference = trial(
            PreResponseTrialStage::Baseline,
            4.0,
            audit(&[-50.0, -50.0], &[-45.0, -45.0]),
        );
        let other_baseline = trial(
            PreResponseTrialStage::Baseline,
            4.2,
            audit(&[-55.0, -55.0], &[-46.0, -46.0]),
        );
        // 相对该 profile 自身基线峰值 -55→-52 是退化，故其内部选择只能回退基线；
        // 但相对公共参考基线峰值 -50 并不退化，能量和 cost 也合格，应进入公共参考候选。
        let other_exploration = trial(
            PreResponseTrialStage::Exploration,
            3.0,
            audit(&[-52.0, -52.0], &[-45.5, -45.5]),
        );
        let other_baseline_artifact = artifact_from_trial(&other_baseline);
        let other_exploration_artifact = artifact_from_trial(&other_exploration);
        let other = profile_result(
            "探索相对自身基线因峰值回退被拒",
            AutomaticPreResponseSearchResult {
                baseline: other_baseline.clone(),
                attempts: vec![AutomaticPreResponseSearchAttempt {
                    quartic_weight: 500_000_000.0,
                    regressed_energy_positions: Vec::new(),
                    regressed_peak_positions: Vec::new(),
                    exploration: other_exploration.clone(),
                    refinements: Vec::new(),
                }],
                selected_strength_index: None,
                selected_target_weight_index: None,
                selected_stage: PreResponseTrialStage::Baseline,
                baseline_within_internal_acoustic_limits: true,
                selected_within_internal_acoustic_limits: true,
                artifact: other_baseline_artifact.clone(),
                trial_artifacts: vec![
                    PreResponseTrialArtifact {
                        stage: PreResponseTrialStage::Baseline,
                        strength_index: None,
                        target_index: None,
                        artifact: other_baseline_artifact,
                    },
                    PreResponseTrialArtifact {
                        stage: PreResponseTrialStage::Exploration,
                        strength_index: Some(0),
                        target_index: None,
                        artifact: other_exploration_artifact.clone(),
                    },
                ],
            },
        );
        let adaptive = AdaptivePreResponseResult::from_profile_results(vec![
            retained_baseline_profile("公共参考", reference, true),
            other,
        ])
        .unwrap();
        let final_only = adaptive.select_against_common_reference(0).unwrap();
        assert_eq!(final_only.selected_profile_index, Some(0));

        let all = adaptive
            .select_all_trials_against_common_reference(0)
            .unwrap();
        assert_eq!(all.evaluated_candidates, 3);
        // 候选自身基线 cost 4.2 高于公共参考 4.0，成本非回归先失败；探索 cost 3.0 才全项合格。
        assert!(!all.evaluations[1].cost_nonregression);
        assert!(!all.evaluations[1].eligible);
        assert!(all.evaluations[2].eligible);
        assert_eq!(all.selected_profile_index, Some(1));
        assert_eq!(
            all.selected_label.as_deref(),
            Some("探索相对自身基线因峰值回退被拒")
        );
        assert_eq!(all.selected_stage, Some(PreResponseTrialStage::Exploration));
        assert_eq!(all.selected_strength_index, Some(0));
        assert_eq!(all.selected_target_weight_index, None);
        assert_eq!(all.selected_weighted_cost_db, Some(3.0));
        assert_eq!(
            serde_json::to_value(all.artifact.as_ref().unwrap()).unwrap(),
            serde_json::to_value(&other_exploration_artifact).unwrap()
        );
        let resolved = adaptive
            .resolve_all_trials_against_common_reference(0)
            .unwrap();
        assert!(!resolved.fallback_to_reference_baseline);
        assert!(resolved.within_internal_acoustic_limits);
        assert_eq!(resolved.selection.selected_profile_index, Some(1));
        assert_eq!(
            serde_json::to_value(&resolved.resolved_artifact).unwrap(),
            serde_json::to_value(&other_exploration_artifact).unwrap()
        );
        // 换公共参考会改变合格集：以 profile1 自己的基线为参考时，profile0 基线与
        // 探索候选的峰值相对该参考都退化，只剩 profile1 基线自己 eligible。
        let references = adaptive
            .select_all_trials_against_all_reference_baselines()
            .unwrap();
        assert_eq!(references.len(), 2);
        assert_eq!(references[0].selected_profile_index, Some(1));
        assert_eq!(
            references[0].selected_stage,
            Some(PreResponseTrialStage::Exploration)
        );
        assert_eq!(references[0].selected_weighted_cost_db, Some(3.0));
        assert_eq!(references[1].reference_profile_index, 1);
        assert_eq!(
            references[1]
                .evaluations
                .iter()
                .filter(|e| e.eligible)
                .count(),
            1
        );
        assert_eq!(references[1].selected_profile_index, Some(1));
        assert_eq!(
            references[1].selected_stage,
            Some(PreResponseTrialStage::Baseline)
        );
        assert_eq!(references[1].selected_weighted_cost_db, Some(4.2));
    }

    #[test]
    fn all_trials_common_reference_rejects_unresolved_cost_mismatch_and_seat_regression() {
        let reference = trial(
            PreResponseTrialStage::Baseline,
            4.0,
            audit(&[-50.0, -50.0], &[-45.0, -45.0]),
        );
        let baseline = trial(
            PreResponseTrialStage::Baseline,
            4.2,
            audit(&[-55.0, -55.0], &[-46.0, -46.0]),
        );
        let mismatched_trial = trial(
            PreResponseTrialStage::Exploration,
            3.0,
            audit(&[-51.0, -51.0], &[-45.5, -45.5]),
        );
        let mut mismatched_artifact = artifact_from_trial(&mismatched_trial);
        mismatched_artifact.compromise.weighted_cost_db = 2.5;
        let refinement = trial(
            PreResponseTrialStage::TargetedRefinement,
            3.2,
            audit(&[-52.0, -52.0], &[-45.2, -45.2]),
        );
        let regression = trial(
            PreResponseTrialStage::Exploration,
            2.0,
            audit(&[-51.0, -51.0], &[-44.0, -44.0]),
        );
        let unresolved = trial(
            PreResponseTrialStage::Exploration,
            1.0,
            audit(&[-60.0, -60.0], &[-50.0, -50.0]),
        );
        let baseline_artifact = artifact_from_trial(&baseline);
        let refinement_artifact = artifact_from_trial(&refinement);
        let other = profile_result(
            "中间候选守卫",
            AutomaticPreResponseSearchResult {
                baseline,
                attempts: vec![
                    AutomaticPreResponseSearchAttempt {
                        quartic_weight: 250_000_000.0,
                        regressed_energy_positions: vec![0],
                        regressed_peak_positions: Vec::new(),
                        exploration: mismatched_trial,
                        refinements: vec![AutomaticPreResponseRefinement {
                            target_quadratic_weight: 2000.0,
                            trial: refinement,
                            reference_residual_round: None,
                        }],
                    },
                    AutomaticPreResponseSearchAttempt {
                        quartic_weight: 50_000_000.0,
                        regressed_energy_positions: Vec::new(),
                        regressed_peak_positions: Vec::new(),
                        exploration: regression.clone(),
                        refinements: Vec::new(),
                    },
                ],
                selected_strength_index: Some(0),
                selected_target_weight_index: Some(0),
                selected_stage: PreResponseTrialStage::TargetedRefinement,
                baseline_within_internal_acoustic_limits: true,
                selected_within_internal_acoustic_limits: true,
                artifact: refinement_artifact.clone(),
                trial_artifacts: vec![
                    PreResponseTrialArtifact {
                        stage: PreResponseTrialStage::Baseline,
                        strength_index: None,
                        target_index: None,
                        artifact: baseline_artifact,
                    },
                    PreResponseTrialArtifact {
                        stage: PreResponseTrialStage::Exploration,
                        strength_index: Some(0),
                        target_index: None,
                        artifact: mismatched_artifact,
                    },
                    PreResponseTrialArtifact {
                        stage: PreResponseTrialStage::TargetedRefinement,
                        strength_index: Some(0),
                        target_index: Some(0),
                        artifact: refinement_artifact.clone(),
                    },
                    PreResponseTrialArtifact {
                        stage: PreResponseTrialStage::Exploration,
                        strength_index: Some(1),
                        target_index: None,
                        artifact: artifact_from_trial(&regression),
                    },
                    PreResponseTrialArtifact {
                        stage: PreResponseTrialStage::Exploration,
                        strength_index: Some(7),
                        target_index: None,
                        artifact: artifact_from_trial(&unresolved),
                    },
                ],
            },
        );
        let adaptive = AdaptivePreResponseResult::from_profile_results(vec![
            retained_baseline_profile("参考", reference, true),
            other,
        ])
        .unwrap();
        let all = adaptive
            .select_all_trials_against_common_reference(0)
            .unwrap();
        assert_eq!(all.evaluated_candidates, 6);
        assert!(all.evaluations[0].eligible);
        assert!(!all.evaluations[1].cost_nonregression);
        assert!(!all.evaluations[1].eligible);
        assert!(!all.evaluations[2].eligible);
        assert_eq!(all.evaluations[2].weighted_cost_db, None);
        assert!(all.evaluations[3].eligible);
        assert!(all.evaluations[4].cost_nonregression);
        assert!(!all.evaluations[4].per_position_pre_response_nonregression);
        assert!(!all.evaluations[4].eligible);
        assert_eq!(all.evaluations[5].weighted_cost_db, None);
        assert!(!all.evaluations[5].eligible);
        assert_eq!(all.selected_profile_index, Some(1));
        assert_eq!(
            all.selected_stage,
            Some(PreResponseTrialStage::TargetedRefinement)
        );
        assert_eq!(all.selected_strength_index, Some(0));
        assert_eq!(all.selected_target_weight_index, Some(0));
        assert_eq!(all.selected_weighted_cost_db, Some(3.2));
        assert_eq!(
            serde_json::to_value(all.artifact.as_ref().unwrap()).unwrap(),
            serde_json::to_value(&refinement_artifact).unwrap()
        );
    }

    #[test]
    fn all_trials_common_reference_tie_keeps_earlier_and_unqualified_or_missing_fails_safely() {
        let reference_baseline = trial(
            PreResponseTrialStage::Baseline,
            4.0,
            audit(&[-50.0, -50.0], &[-45.0, -45.0]),
        );
        let tied = trial(
            PreResponseTrialStage::Baseline,
            4.0,
            audit(&[-55.0, -55.0], &[-46.0, -46.0]),
        );
        let adaptive = AdaptivePreResponseResult::from_profile_results(vec![
            retained_baseline_profile("先", reference_baseline, true),
            retained_baseline_profile("后", tied, true),
        ])
        .unwrap();
        let tie = adaptive
            .select_all_trials_against_common_reference(0)
            .unwrap();
        assert_eq!(tie.evaluated_candidates, 2);
        assert!(tie.evaluations[1].eligible);
        assert_eq!(tie.selected_profile_index, Some(0));
        assert_eq!(tie.selected_stage, Some(PreResponseTrialStage::Baseline));
        assert_eq!(tie.selected_weighted_cost_db, Some(4.0));

        let unqualified = trial(
            PreResponseTrialStage::Baseline,
            4.0,
            audit(&[-50.0, -50.0], &[-39.0, -45.0]),
        );
        let unqualified_baseline_artifact = artifact_from_trial(&unqualified);
        let good = trial(
            PreResponseTrialStage::Baseline,
            3.0,
            audit(&[-55.0, -55.0], &[-46.0, -46.0]),
        );
        let unqualified_adaptive = AdaptivePreResponseResult::from_profile_results(vec![
            retained_baseline_profile("参考不合格", unqualified, false),
            retained_baseline_profile("更便宜的其他基线", good.clone(), true),
        ])
        .unwrap();
        let none = unqualified_adaptive
            .select_all_trials_against_common_reference(0)
            .unwrap();
        assert!(!none.reference_within_internal_acoustic_limits);
        assert!(none
            .evaluations
            .iter()
            .all(|evaluation| !evaluation.eligible));
        assert_eq!(none.selected_profile_index, None);
        assert_eq!(none.selected_stage, None);
        assert_eq!(none.selected_weighted_cost_db, None);
        assert!(none.artifact.is_none());
        let fallback = unqualified_adaptive
            .resolve_all_trials_against_common_reference(0)
            .unwrap();
        assert!(fallback.fallback_to_reference_baseline);
        assert!(!fallback.within_internal_acoustic_limits);
        assert_eq!(
            serde_json::to_value(&fallback.resolved_artifact).unwrap(),
            serde_json::to_value(&unqualified_baseline_artifact).unwrap()
        );
        assert!(unqualified_adaptive
            .select_all_trials_against_common_reference(2)
            .is_err());
        assert!(unqualified_adaptive
            .resolve_all_trials_against_common_reference(2)
            .is_err());

        // 非空保留集但缺少参考基线坐标：选择可返回无候选，最终 FIR 解析必须报错而不是编造。
        let mut missing_reference_baseline =
            retained_baseline_profile("参考缺基线产物", good.clone(), true);
        missing_reference_baseline.search.trial_artifacts = vec![PreResponseTrialArtifact {
            stage: PreResponseTrialStage::Exploration,
            strength_index: Some(0),
            target_index: None,
            artifact: artifact_from_trial(&good),
        }];
        let missing_reference_adaptive =
            AdaptivePreResponseResult::from_profile_results(vec![missing_reference_baseline])
                .unwrap();
        assert_eq!(
            missing_reference_adaptive
                .select_all_trials_against_common_reference(0)
                .unwrap()
                .selected_profile_index,
            None
        );
        assert!(missing_reference_adaptive
            .resolve_all_trials_against_common_reference(0)
            .is_err());

        let no_retained = baseline_profile_result("未保留全部产物", good, true);
        let missing = AdaptivePreResponseResult::from_profile_results(vec![no_retained]).unwrap();
        assert!(missing
            .select_all_trials_against_common_reference(0)
            .is_err());
    }

    fn retained_exploration_profile(
        label: &str,
        baseline: &PreResponseTrial,
        exploration: &PreResponseTrial,
    ) -> AdaptivePreResponseProfileResult {
        let baseline_artifact = artifact_from_trial(baseline);
        let exploration_artifact = artifact_from_trial(exploration);
        profile_result(
            label,
            AutomaticPreResponseSearchResult {
                baseline: baseline.clone(),
                attempts: vec![AutomaticPreResponseSearchAttempt {
                    quartic_weight: 1.0,
                    regressed_energy_positions: Vec::new(),
                    regressed_peak_positions: Vec::new(),
                    exploration: exploration.clone(),
                    refinements: Vec::new(),
                }],
                selected_strength_index: Some(0),
                selected_target_weight_index: None,
                selected_stage: PreResponseTrialStage::Exploration,
                baseline_within_internal_acoustic_limits: baseline
                    .acoustic_audit
                    .all_positions_within_internal_limits,
                selected_within_internal_acoustic_limits: exploration
                    .acoustic_audit
                    .all_positions_within_internal_limits,
                artifact: exploration_artifact.clone(),
                trial_artifacts: vec![
                    PreResponseTrialArtifact {
                        stage: PreResponseTrialStage::Baseline,
                        strength_index: None,
                        target_index: None,
                        artifact: baseline_artifact,
                    },
                    PreResponseTrialArtifact {
                        stage: PreResponseTrialStage::Exploration,
                        strength_index: Some(0),
                        target_index: None,
                        artifact: exploration_artifact,
                    },
                ],
            },
        )
    }

    fn two_position_trial(
        stage: PreResponseTrialStage,
        cost: f64,
        peaks: &[f64],
        energies: &[f64],
        phases: &[f64],
    ) -> PreResponseTrial {
        let mut value = trial(stage, cost, audit(peaks, energies));
        let template = value.compromise.positions[0].clone();
        value.compromise.positions = phases
            .iter()
            .enumerate()
            .map(|(index, phase)| {
                let mut position = template.clone();
                position.position_index = index;
                position.name = if index == 0 {
                    "皇帝位".into()
                } else {
                    format!("座位{index}")
                };
                position.is_reference = index == 0;
                position.phase_rms_err_deg = *phase;
                position
            })
            .collect();
        value
    }

    #[test]
    fn all_trials_common_reference_rejects_peak_reference_frequency_and_phase_regressions() {
        let reference = two_position_trial(
            PreResponseTrialStage::Baseline,
            4.0,
            &[-45.0, -52.0],
            &[-45.0, -45.0],
            &[1.0, 1.2],
        );
        let other_baseline = two_position_trial(
            PreResponseTrialStage::Baseline,
            4.5,
            &[-45.0, -52.0],
            &[-45.0, -45.0],
            &[1.0, 1.2],
        );
        let evaluate = |candidate: &PreResponseTrial| {
            let adaptive = AdaptivePreResponseResult::from_profile_results(vec![
                retained_baseline_profile("公共参考", reference.clone(), true),
                retained_exploration_profile("候选", &other_baseline, candidate),
            ])
            .unwrap();
            let all = adaptive
                .select_all_trials_against_common_reference(0)
                .unwrap();
            assert_eq!(all.evaluated_candidates, 3);
            assert!(all.evaluations[0].eligible);
            assert!(!all.evaluations[1].cost_nonregression);
            assert_eq!(all.selected_profile_index, Some(0));
            assert_eq!(all.selected_stage, Some(PreResponseTrialStage::Baseline));
            all.evaluations[2].clone()
        };

        // 全局最差峰前瞬时（参考 -45，候选 -46）改善、逐座其它指标合格，但 seat1 从 -52 退到 -51。
        let peak_regressed = two_position_trial(
            PreResponseTrialStage::Exploration,
            3.0,
            &[-46.0, -51.0],
            &[-45.5, -45.5],
            &[0.99, 1.19],
        );
        let evaluation = evaluate(&peak_regressed);
        assert!(evaluation.cost_nonregression);
        assert!(evaluation.global_pre_response_nonregression);
        assert!(!evaluation.per_position_pre_response_nonregression);
        assert!(evaluation.reference_frequency_nonregression);
        assert!(evaluation.per_position_phase_nonregression);
        assert!(!evaluation.eligible);

        // 峰前时域/相位/cost 全合格，只退化参考位均值幅度 0.05→0.0501。
        let mut magnitude_regressed = two_position_trial(
            PreResponseTrialStage::Exploration,
            3.0,
            &[-46.0, -53.0],
            &[-45.5, -45.5],
            &[0.99, 1.19],
        );
        magnitude_regressed.compromise.positions[0].magnitude_mean_abs_dev_db = 0.0501;
        let evaluation = evaluate(&magnitude_regressed);
        assert!(evaluation.cost_nonregression);
        assert!(evaluation.global_pre_response_nonregression);
        assert!(evaluation.per_position_pre_response_nonregression);
        assert!(!evaluation.reference_frequency_nonregression);
        assert!(evaluation.per_position_phase_nonregression);
        assert!(!evaluation.eligible);

        // 参考位复数 RMS 从 -20 退到 -19.99，同样拒绝。
        let mut complex_regressed = two_position_trial(
            PreResponseTrialStage::Exploration,
            3.0,
            &[-46.0, -53.0],
            &[-45.5, -45.5],
            &[0.99, 1.19],
        );
        complex_regressed.compromise.positions[0].complex_rms_err_db = -19.99;
        let evaluation = evaluate(&complex_regressed);
        assert!(evaluation.per_position_pre_response_nonregression);
        assert!(!evaluation.reference_frequency_nonregression);
        assert!(!evaluation.eligible);

        // seat1 相位 1.2°→1.21°，其余全部合格也拒绝。
        let phase_regressed = two_position_trial(
            PreResponseTrialStage::Exploration,
            3.0,
            &[-46.0, -53.0],
            &[-45.5, -45.5],
            &[0.99, 1.21],
        );
        let evaluation = evaluate(&phase_regressed);
        assert!(evaluation.cost_nonregression);
        assert!(evaluation.global_pre_response_nonregression);
        assert!(evaluation.per_position_pre_response_nonregression);
        assert!(evaluation.reference_frequency_nonregression);
        assert!(!evaluation.per_position_phase_nonregression);
        assert!(!evaluation.eligible);
    }

    #[test]
    fn guard_tolerance_reference_frequency_slack_allows_explicit_reference_concession() {
        let reference = two_position_trial(
            PreResponseTrialStage::Baseline,
            4.0,
            &[-45.0, -52.0],
            &[-45.0, -45.0],
            &[1.0, 1.2],
        );
        let other_baseline = two_position_trial(
            PreResponseTrialStage::Baseline,
            4.5,
            &[-45.0, -52.0],
            &[-45.0, -45.0],
            &[1.0, 1.2],
        );
        let mut candidate = two_position_trial(
            PreResponseTrialStage::Exploration,
            3.0,
            &[-46.0, -53.0],
            &[-45.5, -45.5],
            &[0.99, 1.19],
        );
        candidate.compromise.positions[0].magnitude_mean_abs_dev_db = 0.06;
        candidate.compromise.positions[0].complex_rms_err_db = -19.96;
        let adaptive = AdaptivePreResponseResult::from_profile_results(vec![
            retained_baseline_profile("公共参考", reference, true),
            retained_exploration_profile("候选", &other_baseline, &candidate),
        ])
        .unwrap();
        let strict = adaptive
            .select_all_trials_against_common_reference_with_policy_and_guard_tolerance(
                0,
                CommonReferenceAdmissionPolicy::RequireQualifiedReference,
                CommonReferenceGuardTolerance::default(),
            )
            .unwrap();
        assert!(!strict.evaluations[2].reference_frequency_nonregression);
        assert!(!strict.evaluations[2].eligible);
        let too_small = adaptive
            .select_all_trials_against_common_reference_with_policy_and_guard_tolerance(
                0,
                CommonReferenceAdmissionPolicy::RequireQualifiedReference,
                CommonReferenceGuardTolerance {
                    weighted_cost_db: 0.0,
                    pre_response_db: 0.0,
                    phase_rms_deg: 0.0,
                    reference_frequency_db: 0.02,
                },
            )
            .unwrap();
        assert!(!too_small.evaluations[2].reference_frequency_nonregression);
        let slack = adaptive
            .select_all_trials_against_common_reference_with_policy_and_guard_tolerance(
                0,
                CommonReferenceAdmissionPolicy::RequireQualifiedReference,
                CommonReferenceGuardTolerance {
                    weighted_cost_db: 0.0,
                    pre_response_db: 0.0,
                    phase_rms_deg: 0.0,
                    reference_frequency_db: 0.05,
                },
            )
            .unwrap();
        assert!(slack.evaluations[2].reference_frequency_nonregression);
        assert!(slack.evaluations[2].eligible);
        assert_eq!(slack.selected_profile_index, Some(1));
        assert_eq!(slack.selected_weighted_cost_db, Some(3.0));
        assert!(adaptive
            .select_all_trials_against_common_reference_with_policy_and_guard_tolerance(
                0,
                CommonReferenceAdmissionPolicy::RequireQualifiedReference,
                CommonReferenceGuardTolerance {
                    weighted_cost_db: 0.0,
                    pre_response_db: 0.0,
                    phase_rms_deg: 0.0,
                    reference_frequency_db: f64::NAN,
                },
            )
            .is_err());
    }

    #[test]
    fn guard_tolerance_phase_slack_allows_explicit_small_phase_concession() {
        let reference = two_position_trial(
            PreResponseTrialStage::Baseline,
            4.0,
            &[-45.0, -52.0],
            &[-45.0, -45.0],
            &[1.0, 1.2],
        );
        let other_baseline = two_position_trial(
            PreResponseTrialStage::Baseline,
            4.5,
            &[-45.0, -52.0],
            &[-45.0, -45.0],
            &[1.0, 1.2],
        );
        let candidate = two_position_trial(
            PreResponseTrialStage::Exploration,
            3.0,
            &[-46.0, -53.0],
            &[-45.5, -45.5],
            &[1.0, 1.21],
        );
        let adaptive = AdaptivePreResponseResult::from_profile_results(vec![
            retained_baseline_profile("公共参考", reference, true),
            retained_exploration_profile("候选", &other_baseline, &candidate),
        ])
        .unwrap();
        let strict = adaptive
            .select_all_trials_against_common_reference_with_policy_and_guard_tolerance(
                0,
                CommonReferenceAdmissionPolicy::RequireQualifiedReference,
                CommonReferenceGuardTolerance::default(),
            )
            .unwrap();
        assert!(!strict.evaluations[2].per_position_phase_nonregression);
        assert!(!strict.evaluations[2].eligible);
        let slack = adaptive
            .select_all_trials_against_common_reference_with_policy_and_guard_tolerance(
                0,
                CommonReferenceAdmissionPolicy::RequireQualifiedReference,
                CommonReferenceGuardTolerance {
                    weighted_cost_db: 0.0,
                    pre_response_db: 0.0,
                    phase_rms_deg: 0.02,
                    reference_frequency_db: 0.0,
                },
            )
            .unwrap();
        assert!(slack.evaluations[2].per_position_phase_nonregression);
        assert!(slack.evaluations[2].eligible);
        assert_eq!(slack.selected_profile_index, Some(1));
        assert_eq!(slack.selected_weighted_cost_db, Some(3.0));
    }

    #[test]
    fn guard_tolerance_reports_strictness_and_relaxed_fields_for_disclosure() {
        let strict = CommonReferenceGuardTolerance::default();
        assert!(strict.is_strict());
        assert!(strict.relaxed_field_names().is_empty());
        let phase_only = CommonReferenceGuardTolerance {
            weighted_cost_db: 0.0,
            pre_response_db: 0.0,
            phase_rms_deg: 0.5,
            reference_frequency_db: 0.0,
        };
        assert!(!phase_only.is_strict());
        assert_eq!(phase_only.relaxed_field_names(), vec!["phase_rms_deg"]);
        let research = CommonReferenceGuardTolerance {
            weighted_cost_db: 0.01,
            pre_response_db: 0.3,
            phase_rms_deg: 0.75,
            reference_frequency_db: 0.05,
        };
        assert!(!research.is_strict());
        assert_eq!(
            research.relaxed_field_names(),
            vec![
                "weighted_cost_db",
                "pre_response_db",
                "phase_rms_deg",
                "reference_frequency_db"
            ]
        );
        let reference_only = CommonReferenceGuardTolerance {
            weighted_cost_db: 0.0,
            pre_response_db: 0.0,
            phase_rms_deg: 0.0,
            reference_frequency_db: 0.05,
        };
        assert_eq!(
            reference_only.relaxed_field_names(),
            vec!["reference_frequency_db"]
        );
    }

    #[test]
    fn guard_tolerance_allows_explicit_small_nominal_concession_only_within_slack() {
        let reference = two_position_trial(
            PreResponseTrialStage::Baseline,
            4.0,
            &[-45.0, -52.0],
            &[-45.0, -45.0],
            &[1.0, 1.2],
        );
        let other_baseline = two_position_trial(
            PreResponseTrialStage::Baseline,
            4.5,
            &[-45.0, -52.0],
            &[-45.0, -45.0],
            &[1.0, 1.2],
        );
        let candidate = two_position_trial(
            PreResponseTrialStage::Exploration,
            3.0,
            &[-46.0, -51.4],
            &[-45.5, -45.5],
            &[1.0, 1.2],
        );
        let adaptive = AdaptivePreResponseResult::from_profile_results(vec![
            retained_baseline_profile("公共参考", reference, true),
            retained_exploration_profile("候选", &other_baseline, &candidate),
        ])
        .unwrap();
        let strict = adaptive
            .select_all_trials_against_common_reference_with_policy(
                0,
                CommonReferenceAdmissionPolicy::RequireQualifiedReference,
            )
            .unwrap();
        assert_eq!(strict.evaluated_candidates, 3);
        assert!(!strict.evaluations[1].cost_nonregression);
        let strict_candidate = &strict.evaluations[2];
        assert!(strict_candidate.cost_nonregression);
        assert!(strict_candidate.global_pre_response_nonregression);
        assert!(!strict_candidate.per_position_pre_response_nonregression);
        assert!(!strict_candidate.eligible);
        let half_slack = adaptive
            .select_all_trials_against_common_reference_with_policy_and_guard_tolerance(
                0,
                CommonReferenceAdmissionPolicy::RequireQualifiedReference,
                CommonReferenceGuardTolerance {
                    weighted_cost_db: 0.0,
                    pre_response_db: 0.5,
                    phase_rms_deg: 0.0,
                    reference_frequency_db: 0.0,
                },
            )
            .unwrap();
        assert!(!half_slack.evaluations[2].per_position_pre_response_nonregression);
        assert!(!half_slack.evaluations[2].eligible);
        let enough_slack = adaptive
            .select_all_trials_against_common_reference_with_policy_and_guard_tolerance(
                0,
                CommonReferenceAdmissionPolicy::RequireQualifiedReference,
                CommonReferenceGuardTolerance {
                    weighted_cost_db: 0.0,
                    pre_response_db: 0.7,
                    phase_rms_deg: 0.0,
                    reference_frequency_db: 0.0,
                },
            )
            .unwrap();
        assert!(enough_slack.evaluations[2].per_position_pre_response_nonregression);
        assert!(enough_slack.evaluations[2].eligible);
        assert_eq!(enough_slack.selected_profile_index, Some(1));
        assert_eq!(
            enough_slack.selected_stage,
            Some(PreResponseTrialStage::Exploration)
        );
        assert_eq!(enough_slack.selected_weighted_cost_db, Some(3.0));
        let cost_slack = adaptive
            .select_all_trials_against_common_reference_with_policy_and_guard_tolerance(
                0,
                CommonReferenceAdmissionPolicy::RequireQualifiedReference,
                CommonReferenceGuardTolerance {
                    weighted_cost_db: 0.5,
                    pre_response_db: 0.0,
                    phase_rms_deg: 0.0,
                    reference_frequency_db: 0.0,
                },
            )
            .unwrap();
        assert!(cost_slack.evaluations[1].cost_nonregression);
        assert!(cost_slack.evaluations[1].eligible);
        assert!(adaptive
            .select_all_trials_against_common_reference_with_policy_and_guard_tolerance(
                0,
                CommonReferenceAdmissionPolicy::RequireQualifiedReference,
                CommonReferenceGuardTolerance {
                    weighted_cost_db: f64::NAN,
                    pre_response_db: 0.0,
                    phase_rms_deg: 0.0,
                    reference_frequency_db: 0.0,
                },
            )
            .is_err());
        assert!(adaptive
            .select_all_trials_against_common_reference_with_policy_and_guard_tolerance(
                0,
                CommonReferenceAdmissionPolicy::RequireQualifiedReference,
                CommonReferenceGuardTolerance {
                    weighted_cost_db: 0.0,
                    pre_response_db: -0.1,
                    phase_rms_deg: 0.0,
                    reference_frequency_db: 0.0,
                },
            )
            .is_err());
        assert!(CommonReferenceGuardTolerance::default().validate().is_ok());
    }

    #[test]
    fn all_trials_common_reference_rejects_malformed_stage_and_coordinate_pairs() {
        let reference = trial(
            PreResponseTrialStage::Baseline,
            4.0,
            audit(&[-50.0, -50.0], &[-45.0, -45.0]),
        );
        let other_baseline = trial(
            PreResponseTrialStage::Baseline,
            4.5,
            audit(&[-55.0, -55.0], &[-46.0, -46.0]),
        );
        let good_trial = trial(
            PreResponseTrialStage::Exploration,
            3.0,
            audit(&[-52.0, -52.0], &[-45.5, -45.5]),
        );
        let good_artifact = artifact_from_trial(&good_trial);
        let other_baseline_artifact = artifact_from_trial(&other_baseline);
        let mut wrong_stage = good_trial.clone();
        wrong_stage.stage = PreResponseTrialStage::Baseline;
        let candidate = |stage, strength_index, target_index, artifact| PreResponseTrialArtifact {
            stage,
            strength_index,
            target_index,
            artifact,
        };
        let other = profile_result(
            "坐标错位",
            AutomaticPreResponseSearchResult {
                baseline: other_baseline,
                attempts: vec![
                    AutomaticPreResponseSearchAttempt {
                        quartic_weight: 1.0,
                        regressed_energy_positions: Vec::new(),
                        regressed_peak_positions: Vec::new(),
                        exploration: wrong_stage,
                        refinements: Vec::new(),
                    },
                    AutomaticPreResponseSearchAttempt {
                        quartic_weight: 2.0,
                        regressed_energy_positions: Vec::new(),
                        regressed_peak_positions: Vec::new(),
                        exploration: good_trial,
                        refinements: Vec::new(),
                    },
                ],
                selected_strength_index: Some(1),
                selected_target_weight_index: None,
                selected_stage: PreResponseTrialStage::Exploration,
                baseline_within_internal_acoustic_limits: true,
                selected_within_internal_acoustic_limits: true,
                artifact: good_artifact.clone(),
                trial_artifacts: vec![
                    candidate(
                        PreResponseTrialStage::Baseline,
                        None,
                        None,
                        other_baseline_artifact,
                    ),
                    candidate(
                        PreResponseTrialStage::Exploration,
                        Some(0),
                        None,
                        good_artifact.clone(),
                    ),
                    candidate(
                        PreResponseTrialStage::Exploration,
                        Some(1),
                        Some(0),
                        good_artifact.clone(),
                    ),
                    candidate(
                        PreResponseTrialStage::TargetedRefinement,
                        Some(1),
                        Some(0),
                        good_artifact.clone(),
                    ),
                    candidate(
                        PreResponseTrialStage::Baseline,
                        Some(0),
                        None,
                        good_artifact.clone(),
                    ),
                    candidate(
                        PreResponseTrialStage::Exploration,
                        Some(1),
                        None,
                        good_artifact.clone(),
                    ),
                ],
            },
        );
        let adaptive = AdaptivePreResponseResult::from_profile_results(vec![
            retained_baseline_profile("公共参考", reference, true),
            other,
        ])
        .unwrap();
        let all = adaptive
            .select_all_trials_against_common_reference(0)
            .unwrap();
        assert_eq!(all.evaluated_candidates, 7);
        for index in [2, 3, 4, 5] {
            assert_eq!(all.evaluations[index].weighted_cost_db, None);
            assert!(!all.evaluations[index].eligible);
        }
        assert!(all.evaluations[6].eligible);
        assert_eq!(all.selected_profile_index, Some(1));
        assert_eq!(all.selected_stage, Some(PreResponseTrialStage::Exploration));
        assert_eq!(all.selected_strength_index, Some(1));
        assert_eq!(all.selected_weighted_cost_db, Some(3.0));
        assert_eq!(
            serde_json::to_value(all.artifact.as_ref().unwrap()).unwrap(),
            serde_json::to_value(&good_artifact).unwrap()
        );
    }

    #[test]
    fn research_adaptive_profiles_expose_validated_defaults_and_preserve_base_hf() {
        let mut base = SystemHfOptions::default();
        base.pre_response_weight = 0.375;
        let profiles = research_adaptive_pre_response_profiles(&base);
        assert_eq!(profiles.len(), 3);
        assert!(profiles
            .iter()
            .all(|profile| profile.hf.pre_response_weight == 0.375));
        assert_eq!(
            profiles[0].label,
            "original_no_phase_mag_training_quartic5e8_targets2000"
        );
        assert_eq!(profiles[0].hf.log_mag_weight, 0.0);
        assert_eq!(profiles[0].hf.mag_dispersion_weight, 0.0);
        assert_eq!(profiles[0].hf.phase_rms_weight, 0.0);
        assert_eq!(profiles[0].exploration_quartic_weights, vec![500_000_000.0]);
        assert_eq!(profiles[0].targeted_quadratic_weights, vec![2000.0]);
        assert_eq!(
            profiles[1].label,
            "balanced_phase005_logmag01_quartic2p5e8_targets4000_3000"
        );
        assert_eq!(profiles[1].hf.log_mag_weight, 0.1);
        assert_eq!(profiles[1].hf.mag_dispersion_weight, 0.0);
        assert_eq!(profiles[1].hf.phase_rms_weight, 0.05);
        assert_eq!(profiles[1].exploration_quartic_weights, vec![250_000_000.0]);
        assert_eq!(profiles[1].targeted_quadratic_weights, vec![4000.0, 3000.0]);
        assert_eq!(
            profiles[2].label,
            "phase0.005_logmag0_quartic2e8_5e8_1e8_3e8_targets2000_3000_10000_20000_40000"
        );
        assert_eq!(profiles[2].hf.log_mag_weight, 0.0);
        assert_eq!(profiles[2].hf.mag_dispersion_weight, 0.0);
        assert_eq!(profiles[2].hf.phase_rms_weight, 0.005);
        assert_eq!(
            profiles[2].exploration_quartic_weights,
            vec![200_000_000.0, 500_000_000.0, 100_000_000.0, 300_000_000.0]
        );
        assert_eq!(
            profiles[2].targeted_quadratic_weights,
            vec![2000.0, 3000.0, 10000.0, 20000.0, 40000.0]
        );
    }

    #[test]
    fn ratio_mask_shift_variant_profiles_are_validated_and_preserve_base() {
        let base_hf = SystemHfOptions::default();
        let base = research_adaptive_pre_response_profiles(&base_hf)[2].clone();
        let variants = adaptive_ratio_mask_shift_variant_profiles(
            &base,
            5,
            &[
                AdaptiveRatioMaskShiftVariant {
                    ratio_penalty_all_audit_positions: true,
                    ratio_target_shift_db: vec![-1.0, -2.4, -1.0, -1.0, -1.0],
                },
                AdaptiveRatioMaskShiftVariant {
                    ratio_penalty_all_audit_positions: false,
                    ratio_target_shift_db: vec![-1.0, -3.5, -1.0, -1.0, -1.0],
                },
                AdaptiveRatioMaskShiftVariant {
                    ratio_penalty_all_audit_positions: true,
                    ratio_target_shift_db: vec![-2.0],
                },
            ],
        )
        .unwrap();
        assert_eq!(variants.len(), 3);
        assert_eq!(variants[0].hf.pre_response_ratio_seat_weights, vec![1.0; 5]);
        assert_eq!(
            variants[0].hf.pre_response_ratio_target_shift_db,
            vec![-1.0, -2.4, -1.0, -1.0, -1.0]
        );
        assert!(variants[0].label.starts_with(&base.label));
        assert!(variants[0].label.contains("_ratio_variant0_all"));
        assert!(variants[1].hf.pre_response_ratio_seat_weights.is_empty());
        assert!(variants[1].label.contains("_ratio_variant1_shared"));
        assert_eq!(variants[2].hf.pre_response_ratio_seat_weights, vec![1.0; 5]);
        assert_eq!(
            variants[2].hf.pre_response_ratio_target_shift_db,
            vec![-2.0]
        );
        // 基准 profile 不被修改；旧字段/列表保留。
        assert!(base.hf.pre_response_ratio_seat_weights.is_empty());
        assert!(base.hf.pre_response_ratio_target_shift_db.is_empty());
        assert_eq!(
            variants[0].exploration_quartic_weights,
            base.exploration_quartic_weights
        );
        assert_eq!(
            variants[0].targeted_quadratic_weights,
            base.targeted_quadratic_weights
        );
        // 非法输入。
        assert!(adaptive_ratio_mask_shift_variant_profiles(&base, 0, &[]).is_err());
        for variants in [
            vec![AdaptiveRatioMaskShiftVariant {
                ratio_penalty_all_audit_positions: true,
                ratio_target_shift_db: vec![f64::NAN],
            }],
            vec![AdaptiveRatioMaskShiftVariant {
                ratio_penalty_all_audit_positions: true,
                ratio_target_shift_db: vec![-1.0, -2.0],
            }],
            vec![
                AdaptiveRatioMaskShiftVariant {
                    ratio_penalty_all_audit_positions: true,
                    ratio_target_shift_db: vec![],
                };
                9
            ],
        ] {
            assert!(adaptive_ratio_mask_shift_variant_profiles(&base, 5, &variants).is_err());
        }
    }

    #[test]
    fn recovery_admission_accepts_qualified_nonregressing_candidate_against_unqualified_reference()
    {
        let unqualified_reference = trial(
            PreResponseTrialStage::Baseline,
            4.0,
            audit(&[-50.0, -50.0], &[-39.0, -45.0]),
        );
        let qualified_candidate = trial(
            PreResponseTrialStage::Baseline,
            3.0,
            audit(&[-55.0, -55.0], &[-46.0, -46.0]),
        );
        let unqualified_candidate = trial(
            PreResponseTrialStage::Baseline,
            2.5,
            audit(&[-56.0, -56.0], &[-47.0, -39.5]),
        );
        let adaptive = AdaptivePreResponseResult::from_profile_results(vec![
            retained_baseline_profile("参考基线未过内部线", unqualified_reference.clone(), false),
            retained_baseline_profile("合格其他基线", qualified_candidate.clone(), true),
            retained_baseline_profile("候选自身未过内部线", unqualified_candidate, false),
        ])
        .unwrap();

        // 旧默认契约不变：参考自身不合格时一律无 eligible，解析回退参考基线且 within=false。
        let strict = adaptive
            .select_all_trials_against_common_reference(0)
            .unwrap();
        assert!(!strict.reference_within_internal_acoustic_limits);
        assert!(strict
            .evaluations
            .iter()
            .all(|evaluation| !evaluation.eligible));
        let strict_resolved = adaptive
            .resolve_all_trials_against_common_reference(0)
            .unwrap();
        assert!(strict_resolved.fallback_to_reference_baseline);
        assert!(!strict_resolved.within_internal_acoustic_limits);

        // 显式恢复准入：候选必须自身过内部线；参考基线自身不合格仍如实记录 false。
        let recovery = adaptive
            .select_all_trials_against_common_reference_requiring_qualified_candidate(0)
            .unwrap();
        assert!(!recovery.reference_within_internal_acoustic_limits);
        assert_eq!(recovery.evaluated_candidates, 3);
        assert!(!recovery.evaluations[0].eligible);
        assert!(recovery.evaluations[1].eligible);
        assert!(!recovery.evaluations[2].eligible);
        assert_eq!(recovery.selected_profile_index, Some(1));
        assert_eq!(
            recovery.selected_stage,
            Some(PreResponseTrialStage::Baseline)
        );
        assert_eq!(recovery.selected_weighted_cost_db, Some(3.0));
        assert_eq!(
            serde_json::to_value(recovery.artifact.as_ref().unwrap()).unwrap(),
            serde_json::to_value(artifact_from_trial(&qualified_candidate)).unwrap()
        );
        let resolved = adaptive
            .resolve_all_trials_against_common_reference_requiring_qualified_candidate(0)
            .unwrap();
        assert!(!resolved.fallback_to_reference_baseline);
        assert!(resolved.within_internal_acoustic_limits);
        assert!(!resolved.selection.reference_within_internal_acoustic_limits);
        assert_eq!(resolved.selection.selected_profile_index, Some(1));
        assert_eq!(
            serde_json::to_value(&resolved.resolved_artifact).unwrap(),
            serde_json::to_value(artifact_from_trial(&qualified_candidate)).unwrap()
        );

        // 所有候选都未过内部线时恢复准入也不能给出候选；回退参考基线并保持 within=false。
        let only_unqualified = AdaptivePreResponseResult::from_profile_results(vec![
            retained_baseline_profile("参考基线未过内部线", unqualified_reference, false),
            retained_baseline_profile(
                "候选也只会未过线",
                trial(
                    PreResponseTrialStage::Baseline,
                    2.0,
                    audit(&[-60.0, -60.0], &[-48.0, -39.2]),
                ),
                false,
            ),
        ])
        .unwrap();
        let none = only_unqualified
            .resolve_all_trials_against_common_reference_requiring_qualified_candidate(0)
            .unwrap();
        assert!(none.fallback_to_reference_baseline);
        assert!(!none.within_internal_acoustic_limits);
        assert!(none.selection.selected_profile_index.is_none());
        assert_eq!(
            serde_json::to_value(&none.resolved_artifact).unwrap(),
            serde_json::to_value(artifact_from_trial(
                &only_unqualified.profiles[0].search.baseline
            ))
            .unwrap()
        );
    }

    #[test]
    fn recovery_admission_equals_strict_with_qualified_reference_and_still_rejects_guard_regressions(
    ) {
        // 参考基线合格时，恢复准入不放宽任何门槛：必须与严格入口选择完全一致。
        let reference = trial(
            PreResponseTrialStage::Baseline,
            4.0,
            audit(&[-50.0, -50.0], &[-45.0, -45.0]),
        );
        let other_baseline = trial(
            PreResponseTrialStage::Baseline,
            4.5,
            audit(&[-55.0, -55.0], &[-46.0, -46.0]),
        );
        let candidate = trial(
            PreResponseTrialStage::Exploration,
            3.0,
            audit(&[-52.0, -52.0], &[-45.5, -45.5]),
        );
        let adaptive = AdaptivePreResponseResult::from_profile_results(vec![
            retained_baseline_profile("参考合格", reference, true),
            retained_exploration_profile("合格候选", &other_baseline, &candidate),
        ])
        .unwrap();
        let strict = adaptive
            .select_all_trials_against_common_reference(0)
            .unwrap();
        let recovery = adaptive
            .select_all_trials_against_common_reference_requiring_qualified_candidate(0)
            .unwrap();
        assert_eq!(
            strict.reference_within_internal_acoustic_limits,
            recovery.reference_within_internal_acoustic_limits
        );
        assert_eq!(strict.evaluated_candidates, recovery.evaluated_candidates);
        assert_eq!(
            strict.selected_profile_index,
            recovery.selected_profile_index
        );
        assert_eq!(strict.selected_stage, recovery.selected_stage);
        assert_eq!(
            strict.selected_weighted_cost_db,
            recovery.selected_weighted_cost_db
        );
        assert_eq!(
            serde_json::to_value(&strict.artifact).unwrap(),
            serde_json::to_value(&recovery.artifact).unwrap()
        );
        assert_eq!(recovery.selected_profile_index, Some(1));
        assert_eq!(
            recovery.selected_stage,
            Some(PreResponseTrialStage::Exploration)
        );
        let strict_policy = adaptive
            .select_all_trials_against_common_reference_with_policy(
                0,
                CommonReferenceAdmissionPolicy::RequireQualifiedReference,
            )
            .unwrap();
        let recovery_policy = adaptive
            .select_all_trials_against_common_reference_with_policy(
                0,
                CommonReferenceAdmissionPolicy::RequireQualifiedCandidate,
            )
            .unwrap();
        assert_eq!(
            serde_json::to_value(&strict_policy).unwrap(),
            serde_json::to_value(&strict).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&recovery_policy).unwrap(),
            serde_json::to_value(&recovery).unwrap()
        );
        let strict_resolution = adaptive
            .resolve_all_trials_against_common_reference_with_policy(
                0,
                CommonReferenceAdmissionPolicy::RequireQualifiedReference,
            )
            .unwrap();
        let recovery_resolution = adaptive
            .resolve_all_trials_against_common_reference_with_policy(
                0,
                CommonReferenceAdmissionPolicy::RequireQualifiedCandidate,
            )
            .unwrap();
        assert_eq!(
            serde_json::to_value(&strict_resolution).unwrap(),
            serde_json::to_value(&recovery_resolution).unwrap()
        );

        // 参考基线自身未过内部线时，恢复准入仍要求候选自身合格且相对参考全部守卫合格。
        // 这里候选自身 within=true、成本更低，但峰前瞬时从 -50 退到 -48（仍未超内部线），必须拒绝并回退。
        let unqualified_reference = trial(
            PreResponseTrialStage::Baseline,
            4.0,
            audit(&[-50.0, -50.0], &[-39.0, -45.0]),
        );
        let bad_baseline = trial(
            PreResponseTrialStage::Baseline,
            4.5,
            audit(&[-45.0, -45.0], &[-45.0, -45.0]),
        );
        let peak_regressed = trial(
            PreResponseTrialStage::Exploration,
            3.0,
            audit(&[-48.0, -48.0], &[-45.0, -45.0]),
        );
        let adaptive = AdaptivePreResponseResult::from_profile_results(vec![
            retained_baseline_profile("参考不合格", unqualified_reference, false),
            retained_exploration_profile("候选峰前退化", &bad_baseline, &peak_regressed),
        ])
        .unwrap();
        let rejected = adaptive
            .select_all_trials_against_common_reference_requiring_qualified_candidate(0)
            .unwrap();
        let rejected_policy = adaptive
            .select_all_trials_against_common_reference_with_policy(
                0,
                CommonReferenceAdmissionPolicy::RequireQualifiedCandidate,
            )
            .unwrap();
        assert_eq!(
            serde_json::to_value(&rejected_policy).unwrap(),
            serde_json::to_value(&rejected).unwrap()
        );
        assert!(!rejected.reference_within_internal_acoustic_limits);
        assert!(rejected
            .evaluations
            .iter()
            .all(|evaluation| !evaluation.eligible));
        let peak_regressed_evaluation = rejected.evaluations.last().unwrap();
        assert!(peak_regressed_evaluation.within_internal_acoustic_limits);
        assert!(!peak_regressed_evaluation.per_position_pre_response_nonregression);
        assert!(!peak_regressed_evaluation.eligible);
        assert_eq!(rejected.selected_profile_index, None);
        assert!(rejected.artifact.is_none());
        let fallback = adaptive
            .resolve_all_trials_against_common_reference_requiring_qualified_candidate(0)
            .unwrap();
        assert!(fallback.fallback_to_reference_baseline);
        assert!(!fallback.within_internal_acoustic_limits);
        assert_eq!(
            serde_json::to_value(&fallback.resolved_artifact).unwrap(),
            serde_json::to_value(artifact_from_trial(&adaptive.profiles[0].search.baseline))
                .unwrap()
        );
    }

    #[test]
    fn artifact_at_trial_coordinates_requires_unique_resolvable_matching_artifact() {
        let reference = trial(
            PreResponseTrialStage::Baseline,
            4.0,
            audit(&[-50.0, -50.0], &[-45.0, -45.0]),
        );
        let other_baseline = trial(
            PreResponseTrialStage::Baseline,
            4.2,
            audit(&[-55.0, -55.0], &[-46.0, -46.0]),
        );
        let exploration = trial(
            PreResponseTrialStage::Exploration,
            3.0,
            audit(&[-52.0, -52.0], &[-45.5, -45.5]),
        );
        let adaptive = AdaptivePreResponseResult::from_profile_results(vec![
            retained_baseline_profile("参考", reference.clone(), true),
            retained_exploration_profile("候选", &other_baseline, &exploration),
        ])
        .unwrap();
        assert_eq!(
            serde_json::to_value(
                adaptive
                    .artifact_at_trial_coordinates(0, PreResponseTrialStage::Baseline, None, None)
                    .unwrap()
            )
            .unwrap(),
            serde_json::to_value(artifact_from_trial(&reference)).unwrap()
        );
        assert_eq!(
            serde_json::to_value(
                adaptive
                    .artifact_at_trial_coordinates(
                        1,
                        PreResponseTrialStage::Exploration,
                        Some(0),
                        None
                    )
                    .unwrap()
            )
            .unwrap(),
            serde_json::to_value(artifact_from_trial(&exploration)).unwrap()
        );
        assert!(adaptive
            .artifact_at_trial_coordinates(1, PreResponseTrialStage::Exploration, Some(1), None)
            .is_err());
        assert!(adaptive
            .artifact_at_trial_coordinates(1, PreResponseTrialStage::Exploration, Some(0), Some(0))
            .is_err());
        assert!(adaptive
            .artifact_at_trial_coordinates(
                1,
                PreResponseTrialStage::TargetedRefinement,
                Some(0),
                Some(0)
            )
            .is_err());
        assert!(adaptive
            .artifact_at_trial_coordinates(2, PreResponseTrialStage::Baseline, None, None)
            .is_err());

        let mut mismatched = adaptive.clone();
        mismatched.profiles[1].search.attempts[0].exploration.stage =
            PreResponseTrialStage::Baseline;
        assert!(mismatched
            .artifact_at_trial_coordinates(1, PreResponseTrialStage::Exploration, Some(0), None)
            .is_err());

        let mut duplicate = adaptive.clone();
        let duplicated = duplicate.profiles[1].search.trial_artifacts[1].clone();
        duplicate.profiles[1]
            .search
            .trial_artifacts
            .push(duplicated);
        assert!(duplicate
            .artifact_at_trial_coordinates(1, PreResponseTrialStage::Exploration, Some(0), None)
            .is_err());

        let mut mismatch = adaptive.clone();
        mismatch.profiles[1].search.trial_artifacts[1]
            .artifact
            .compromise
            .weighted_cost_db = 2.0;
        assert!(mismatch
            .artifact_at_trial_coordinates(1, PreResponseTrialStage::Exploration, Some(0), None)
            .is_err());

        let unretained =
            AdaptivePreResponseResult::from_profile_results(vec![baseline_profile_result(
                "未保留产物",
                other_baseline,
                true,
            )])
            .unwrap();
        assert!(unretained
            .artifact_at_trial_coordinates(0, PreResponseTrialStage::Baseline, None, None)
            .is_err());
    }

    #[test]
    fn worst_seat_risk_row_requires_excess_and_breaks_ties_by_lower_position() {
        let make = |position: usize, peak_excess: f64, energy_excess: f64| SeatPreResponseRiskRow {
            reference_position: position,
            nominal_pre_peak_db: -50.0,
            nominal_pre_energy_db: -42.0,
            perturbed_worst_pre_peak_db: -50.0 - peak_excess,
            perturbed_worst_pre_energy_db: -42.0 - energy_excess,
            peak_limit_db: -40.0,
            energy_limit_db: -40.0,
            nominal_within_internal_limits: true,
            perturbed_within_internal_limits: peak_excess == 0.0 && energy_excess == 0.0,
            perturbed_peak_excess_db: peak_excess,
            perturbed_energy_excess_db: energy_excess,
        };
        let clean = vec![make(0, 0.0, 0.0), make(1, 0.0, 0.0)];
        assert!(worst_seat_pre_response_risk_row(&[]).is_none());
        assert!(worst_seat_pre_response_risk_row(&clean).is_none());
        let rows = vec![
            make(0, 0.0, 0.0),
            make(1, 0.5, 0.0),
            make(2, 0.0, 0.5),
            make(3, 0.0, 0.8),
        ];
        let worst = worst_seat_pre_response_risk_row(&rows).unwrap();
        assert_eq!(worst.reference_position, 3);
        let tied = vec![make(2, 0.0, 0.7), make(1, 0.7, 0.0), make(0, 0.0, 0.1)];
        let worst = worst_seat_pre_response_risk_row(&tied).unwrap();
        assert_eq!(worst.reference_position, 1);
        let row_with_nan = vec![make(0, f64::NAN, 0.2), make(1, 0.0, 0.1)];
        assert_eq!(
            worst_seat_pre_response_risk_row(&row_with_nan)
                .unwrap()
                .reference_position,
            1
        );
    }

    #[test]
    fn seat_pre_response_risk_rows_align_nominal_and_perturbed_and_report_excess() {
        let nominal = audit(&[-45.0, -41.0], &[-44.0, -39.5]);
        let mut perturbed = robust_summary(false, -39.2);
        perturbed.worst_pre_peak_db_by_position = vec![-44.5, -39.8];
        perturbed.worst_pre_energy_db_by_position = vec![-43.0, -39.2];
        let rows = seat_pre_response_risk_rows(&nominal, &perturbed).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].reference_position, 0);
        assert_eq!(rows[1].reference_position, 1);
        assert!(rows[0].nominal_within_internal_limits);
        assert!(rows[0].perturbed_within_internal_limits);
        assert_eq!(rows[0].perturbed_peak_excess_db, 0.0);
        assert_eq!(rows[0].perturbed_energy_excess_db, 0.0);
        assert_eq!(rows[0].peak_limit_db, -40.0);
        assert_eq!(rows[0].energy_limit_db, -40.0);
        assert!(!rows[1].nominal_within_internal_limits);
        assert_eq!(rows[1].nominal_pre_peak_db, -41.0);
        assert_eq!(rows[1].nominal_pre_energy_db, -39.5);
        assert_eq!(rows[1].perturbed_worst_pre_peak_db, -39.8);
        assert_eq!(rows[1].perturbed_worst_pre_energy_db, -39.2);
        assert!(!rows[1].perturbed_within_internal_limits);
        assert!((rows[1].perturbed_peak_excess_db - 0.2).abs() < 1e-12);
        assert!((rows[1].perturbed_energy_excess_db - 0.8).abs() < 1e-12);
        assert!(!rows[1].nominal_within_internal_limits);
        let mut bad = perturbed.clone();
        bad.worst_pre_peak_db_by_position.pop();
        assert!(seat_pre_response_risk_rows(&nominal, &bad).is_err());
        assert!(seat_pre_response_risk_rows(&audit(&[], &[]), &perturbed).is_err());
        let mut reordered = nominal.clone();
        reordered.positions.swap(0, 1);
        assert!(seat_pre_response_risk_rows(&reordered, &perturbed).is_err());
        let mut non_finite = perturbed.clone();
        non_finite.worst_pre_energy_db_by_position[1] = f64::NAN;
        assert!(seat_pre_response_risk_rows(&nominal, &non_finite).is_err());
    }

    fn robust_summary(all_within: bool, worst_energy_db: f64) -> PerturbedPlantAcousticSummary {
        let worst_peak_db = worst_energy_db - 5.0;
        PerturbedPlantAcousticSummary {
            trials: 2,
            within_trial_count: if all_within { 2 } else { 1 },
            all_within_internal_acoustic_limits: all_within,
            overall_worst_pre_peak_db: worst_peak_db,
            overall_worst_pre_energy_db: worst_energy_db,
            worst_internal_acoustic_margin_db: -40.0 - worst_energy_db,
            per_trial_within_internal_acoustic_limits: if all_within {
                vec![true, true]
            } else {
                vec![true, false]
            },
            per_trial_worst_pre_peak_db: vec![worst_peak_db, worst_peak_db],
            per_trial_worst_pre_energy_db: vec![worst_energy_db, worst_energy_db],
            worst_pre_peak_db_by_position: vec![worst_peak_db, worst_peak_db],
            worst_pre_energy_db_by_position: vec![worst_energy_db, worst_energy_db],
        }
    }

    fn robust_candidate(
        profile_index: usize,
        stage: PreResponseTrialStage,
        strength_index: Option<usize>,
        target_index: Option<usize>,
        cost: f64,
        all_within: bool,
    ) -> AdaptiveRobustCandidateEvaluation {
        AdaptiveRobustCandidateEvaluation {
            profile_index,
            label: format!("候选-{profile_index}"),
            stage,
            strength_index,
            target_index,
            weighted_cost_db: cost,
            robustness: robust_summary(all_within, if all_within { -40.5 } else { -39.6 }),
        }
    }

    fn nominal_robust_selection(
        selected: Option<(usize, PreResponseTrialStage, Option<usize>, Option<usize>)>,
        reference_within: bool,
    ) -> AdaptiveAllTrialsCommonReferenceSelection {
        let (selected_profile_index, selected_stage, selected_strength_index, selected_target) =
            match selected {
                Some((profile, stage, strength, target)) => {
                    (Some(profile), Some(stage), strength, target)
                }
                None => (None, None, None, None),
            };
        AdaptiveAllTrialsCommonReferenceSelection {
            reference_profile_index: 0,
            reference_within_internal_acoustic_limits: reference_within,
            evaluated_candidates: 0,
            evaluations: Vec::new(),
            selected_profile_index,
            selected_label: selected_profile_index.map(|_| "nominal".to_string()),
            selected_stage,
            selected_strength_index,
            selected_target_weight_index: selected_target,
            selected_weighted_cost_db: selected_profile_index.map(|_| 4.0),
            artifact: None,
        }
    }

    #[test]
    fn robust_selection_prefers_all_within_perturbed_candidate_over_cheaper_nominal() {
        let selection = nominal_robust_selection(
            Some((
                2,
                PreResponseTrialStage::TargetedRefinement,
                Some(2),
                Some(0),
            )),
            true,
        );
        // 候选已按扰动最差余量降序：首位跨全部扰动 within，nominal 选中候选更便宜但并非全部 within。
        let candidates = vec![
            robust_candidate(
                2,
                PreResponseTrialStage::TargetedRefinement,
                Some(2),
                Some(1),
                4.10,
                true,
            ),
            robust_candidate(
                2,
                PreResponseTrialStage::TargetedRefinement,
                Some(2),
                Some(0),
                4.0,
                false,
            ),
        ];
        let decision = decide_robust_selection(
            &selection,
            &candidates,
            RobustFallbackPolicy::NominalSelection,
        );
        assert_eq!(decision.outcome, RobustSelectionOutcome::RobustCandidate);
        assert_eq!(decision.robust_candidate_index, Some(0));
        assert_eq!(decision.nominal_candidate_index, None);
    }

    #[test]
    fn robust_selection_keeps_nominal_candidate_when_no_candidate_survives_all_perturbations() {
        let selection = nominal_robust_selection(
            Some((
                2,
                PreResponseTrialStage::TargetedRefinement,
                Some(2),
                Some(0),
            )),
            true,
        );
        let candidates = vec![
            robust_candidate(
                2,
                PreResponseTrialStage::TargetedRefinement,
                Some(2),
                Some(1),
                4.08,
                false,
            ),
            robust_candidate(
                2,
                PreResponseTrialStage::TargetedRefinement,
                Some(2),
                Some(0),
                4.0,
                false,
            ),
        ];
        let decision = decide_robust_selection(
            &selection,
            &candidates,
            RobustFallbackPolicy::NominalSelection,
        );
        assert_eq!(decision.outcome, RobustSelectionOutcome::NominalCandidate);
        assert_eq!(decision.robust_candidate_index, None);
        assert_eq!(decision.nominal_candidate_index, Some(1));
    }

    #[test]
    fn best_effort_margin_selects_sorted_first_candidate_without_claiming_all_within() {
        let selection = nominal_robust_selection(
            Some((
                2,
                PreResponseTrialStage::TargetedRefinement,
                Some(2),
                Some(0),
            )),
            true,
        );
        // 已按扰动最差余量降序：两者均非全过，首位最差余量更大。
        let candidates = vec![
            robust_candidate(
                2,
                PreResponseTrialStage::TargetedRefinement,
                Some(2),
                Some(1),
                4.08,
                false,
            ),
            robust_candidate(
                2,
                PreResponseTrialStage::TargetedRefinement,
                Some(2),
                Some(0),
                4.0,
                false,
            ),
        ];
        let decision = decide_robust_selection(
            &selection,
            &candidates,
            RobustFallbackPolicy::BestEffortMargin,
        );
        assert_eq!(decision.outcome, RobustSelectionOutcome::BestEffortMargin);
        assert_eq!(decision.robust_candidate_index, Some(0));
        assert_eq!(decision.nominal_candidate_index, None);
        // nominal 本身无选中时不得用 best-effort 绕过，仍回退参考基线。
        let no_nominal = nominal_robust_selection(None, false);
        let decision = decide_robust_selection(
            &no_nominal,
            &candidates,
            RobustFallbackPolicy::BestEffortMargin,
        );
        assert_eq!(
            decision.outcome,
            RobustSelectionOutcome::ReferenceBaselineFallback
        );
        assert_eq!(decision.robust_candidate_index, None);
        assert_eq!(decision.nominal_candidate_index, None);
        // 存在跨全部扰动 within 候选时仍优先 RobustCandidate，不受 best-effort 策略影响。
        let within = vec![
            robust_candidate(
                2,
                PreResponseTrialStage::TargetedRefinement,
                Some(2),
                Some(1),
                4.10,
                true,
            ),
            robust_candidate(
                2,
                PreResponseTrialStage::TargetedRefinement,
                Some(2),
                Some(0),
                4.0,
                false,
            ),
        ];
        let decision =
            decide_robust_selection(&selection, &within, RobustFallbackPolicy::BestEffortMargin);
        assert_eq!(decision.outcome, RobustSelectionOutcome::RobustCandidate);
        assert_eq!(decision.robust_candidate_index, Some(0));
        assert_eq!(decision.nominal_candidate_index, None);
    }

    #[test]
    fn best_robust_resolution_prefers_all_within_then_margin_then_lower_cost_and_index() {
        let make = |outcome: RobustSelectionOutcome,
                    all_within: bool,
                    margin_db: f64,
                    cost: Option<f64>| {
            let mut robustness = robust_summary(all_within, -40.0 - margin_db);
            robustness.worst_internal_acoustic_margin_db = margin_db;
            AdaptiveRobustCommonReferenceResolution {
                nominal_selection: nominal_robust_selection(None, false),
                reference_baseline_robustness: robust_summary(false, -39.0),
                outcome,
                selected_profile_index: None,
                selected_label: None,
                selected_stage: None,
                selected_strength_index: None,
                selected_target_index: None,
                selected_nominal_weighted_cost_db: cost,
                fallback_to_reference_baseline: false,
                nominal_within_internal_acoustic_limits: true,
                all_perturbed_trials_within_internal_acoustic_limits: all_within,
                resolved_robustness: robustness,
                robust_candidates: Vec::new(),
                resolved_artifact: artifact_from_trial(&trial(
                    PreResponseTrialStage::Baseline,
                    4.0,
                    audit(&[-50.0, -50.0], &[-42.0, -42.0]),
                )),
            }
        };
        assert_eq!(select_best_robust_resolution_index(&[]), None);
        // 无全过候选：margin 最大者胜；早先参考的 fallback 不被误选。
        let nominal = vec![
            make(
                RobustSelectionOutcome::NominalCandidate,
                false,
                -0.4429,
                Some(4.05),
            ),
            make(
                RobustSelectionOutcome::NominalCandidate,
                false,
                -0.0309,
                Some(5.06),
            ),
            make(
                RobustSelectionOutcome::ReferenceBaselineFallback,
                false,
                -1.6340,
                Some(4.08),
            ),
        ];
        assert_eq!(select_best_robust_resolution_index(&nominal), Some(1));
        // RobustCandidate 优先于 margin 更大的非全过结果（正常不可能更大，此处验证显式优先）。
        let robust = vec![
            make(
                RobustSelectionOutcome::NominalCandidate,
                false,
                0.5,
                Some(4.0),
            ),
            make(
                RobustSelectionOutcome::RobustCandidate,
                true,
                0.01,
                Some(4.1),
            ),
        ];
        assert_eq!(select_best_robust_resolution_index(&robust), Some(1));
        // margin 相等：selected nominal cost 较小者优先；None 视为无穷大；全部相等保留较早索引。
        let tied = vec![
            make(RobustSelectionOutcome::NominalCandidate, false, -0.1, None),
            make(
                RobustSelectionOutcome::NominalCandidate,
                false,
                -0.1,
                Some(4.2),
            ),
            make(
                RobustSelectionOutcome::NominalCandidate,
                false,
                -0.1,
                Some(4.1),
            ),
            make(
                RobustSelectionOutcome::NominalCandidate,
                false,
                -0.1,
                Some(4.1),
            ),
        ];
        assert_eq!(select_best_robust_resolution_index(&tied), Some(2));
    }

    #[test]
    fn robust_reference_choice_respects_selected_reference_or_best_scan() {
        let make =
            |outcome: RobustSelectionOutcome, all_within: bool, margin_db: f64, cost: f64| {
                let mut robustness = robust_summary(all_within, -40.0 - margin_db);
                robustness.worst_internal_acoustic_margin_db = margin_db;
                AdaptiveRobustCommonReferenceResolution {
                    nominal_selection: nominal_robust_selection(None, false),
                    reference_baseline_robustness: robust_summary(false, -39.0),
                    outcome,
                    selected_profile_index: None,
                    selected_label: None,
                    selected_stage: None,
                    selected_strength_index: None,
                    selected_target_index: None,
                    selected_nominal_weighted_cost_db: Some(cost),
                    fallback_to_reference_baseline: false,
                    nominal_within_internal_acoustic_limits: true,
                    all_perturbed_trials_within_internal_acoustic_limits: all_within,
                    resolved_robustness: robustness,
                    robust_candidates: Vec::new(),
                    resolved_artifact: artifact_from_trial(&trial(
                        PreResponseTrialStage::Baseline,
                        4.0,
                        audit(&[-50.0, -50.0], &[-42.0, -42.0]),
                    )),
                }
            };
        let resolutions = vec![
            make(
                RobustSelectionOutcome::NominalCandidate,
                false,
                -0.4429,
                4.05,
            ),
            make(
                RobustSelectionOutcome::NominalCandidate,
                true,
                -0.0309,
                5.07,
            ),
        ];
        assert_eq!(
            select_robust_resolution_index(
                &resolutions,
                RobustReferenceChoice::SelectedReference,
                0
            ),
            Some(0)
        );
        assert_eq!(
            select_robust_resolution_index(&resolutions, RobustReferenceChoice::BestInScan, 0),
            Some(1)
        );
        assert_eq!(
            select_robust_resolution_index(
                &resolutions,
                RobustReferenceChoice::SelectedReference,
                2
            ),
            None
        );
        assert_eq!(
            select_robust_resolution_index(&[], RobustReferenceChoice::BestInScan, 0),
            None
        );
    }

    #[test]
    fn robust_resolution_policy_default_is_strict_selected_nominal_zero_tolerance() {
        let policy = RobustResolutionPolicy::default();
        assert_eq!(
            policy.admission_policy,
            CommonReferenceAdmissionPolicy::RequireQualifiedReference
        );
        assert_eq!(
            policy.fallback_policy,
            RobustFallbackPolicy::NominalSelection
        );
        assert_eq!(
            policy.reference_choice,
            RobustReferenceChoice::SelectedReference
        );
        assert_eq!(
            policy.guard_tolerance,
            CommonReferenceGuardTolerance::default()
        );
        assert!(policy.guard_tolerance.validate().is_ok());
        let value = serde_json::to_value(&policy).unwrap();
        assert_eq!(value["admission_policy"], "RequireQualifiedReference");
        assert_eq!(value["fallback_policy"], "nominal_selection");
        assert_eq!(value["reference_choice"], "SelectedReference");
        assert_eq!(value["guard_tolerance"]["weighted_cost_db"], 0.0);
        assert_eq!(value["guard_tolerance"]["pre_response_db"], 0.0);
    }

    #[test]
    fn robust_resolution_policy_recovery_preset_is_explicit_and_zero_tolerance() {
        let policy = RobustResolutionPolicy::reference_recovery_best_effort();
        assert_eq!(
            policy.admission_policy,
            CommonReferenceAdmissionPolicy::RequireQualifiedCandidate
        );
        assert_eq!(
            policy.fallback_policy,
            RobustFallbackPolicy::BestEffortMargin
        );
        assert_eq!(policy.reference_choice, RobustReferenceChoice::BestInScan);
        assert_eq!(
            policy.guard_tolerance,
            CommonReferenceGuardTolerance::default()
        );
        assert_ne!(policy, RobustResolutionPolicy::default());
        let value = serde_json::to_value(&policy).unwrap();
        assert_eq!(value["admission_policy"], "RequireQualifiedCandidate");
        assert_eq!(value["fallback_policy"], "best_effort_margin");
        assert_eq!(value["reference_choice"], "BestInScan");
        assert_eq!(value["guard_tolerance"]["pre_response_db"], 0.0);
    }

    #[test]
    fn robust_selection_falls_back_to_reference_when_nominal_has_no_selected_candidate() {
        let selection = nominal_robust_selection(None, false);
        let candidates = vec![robust_candidate(
            2,
            PreResponseTrialStage::Exploration,
            Some(1),
            None,
            4.05,
            false,
        )];
        let decision = decide_robust_selection(
            &selection,
            &candidates,
            RobustFallbackPolicy::NominalSelection,
        );
        assert_eq!(
            decision.outcome,
            RobustSelectionOutcome::ReferenceBaselineFallback
        );
        assert_eq!(decision.robust_candidate_index, None);
        assert_eq!(decision.nominal_candidate_index, None);
    }

    #[test]
    fn robust_selection_requires_exact_nominal_coordinates_when_no_robust_candidate() {
        let selection = nominal_robust_selection(
            Some((
                2,
                PreResponseTrialStage::TargetedRefinement,
                Some(2),
                Some(0),
            )),
            true,
        );
        // profile/stage/strength 相同但目标权重索引不同，不能把其他坐标当成 nominal 选中候选。
        let candidates = vec![robust_candidate(
            2,
            PreResponseTrialStage::TargetedRefinement,
            Some(2),
            Some(1),
            4.0,
            false,
        )];
        let decision = decide_robust_selection(
            &selection,
            &candidates,
            RobustFallbackPolicy::NominalSelection,
        );
        assert_eq!(
            decision.outcome,
            RobustSelectionOutcome::ReferenceBaselineFallback
        );
        assert_eq!(decision.nominal_candidate_index, None);
    }

    fn tiny_perturbation_plant() -> PlantSet {
        use crate::linalg::Cx;
        use crate::model::PositionPlant;
        PlantSet {
            positions: vec![PositionPlant {
                name: "参考".into(),
                weight: 1.0,
                h: vec![vec![
                    Cx::from_polar(1.0, 0.0),
                    Cx::from_polar(0.5, 0.2),
                    Cx::from_polar(0.25, -0.4),
                ]],
            }],
            n_speakers: 1,
            n_inputs: 1,
            n_hf_speakers: 1,
            freqs: vec![100.0, 1000.0, 10000.0],
            fs: 48_000.0,
        }
    }

    #[test]
    fn research_perturbed_plant_sets_is_deterministic_bounded_and_validated() {
        let base = tiny_perturbation_plant();
        let zero = research_perturbed_plant_sets(&base, 0.0, 0.0, &[7], 1).unwrap();
        assert_eq!(zero.len(), 1);
        assert_eq!(zero[0].positions[0].h, base.positions[0].h);
        let first = research_perturbed_plant_sets(&base, 0.5, 3.0, &[11, 12], 3).unwrap();
        let second = research_perturbed_plant_sets(&base, 0.5, 3.0, &[11, 12], 3).unwrap();
        assert_eq!(first.len(), 6);
        for (left, right) in first.iter().zip(&second) {
            assert_eq!(left.positions[0].h, right.positions[0].h);
        }
        let different_seed = research_perturbed_plant_sets(&base, 0.5, 3.0, &[13], 1).unwrap();
        assert_ne!(first[0].positions[0].h, different_seed[0].positions[0].h);
        assert!(first[0]
            .positions
            .iter()
            .flat_map(|position| position.h.iter().flatten())
            .all(|response| response.re.is_finite()
                && response.im.is_finite()
                && response.norm() > 0.0));
        assert!(research_perturbed_plant_sets(&base, -0.1, 0.0, &[1], 1).is_err());
        assert!(research_perturbed_plant_sets(&base, 0.0, f64::NAN, &[1], 1).is_err());
        assert!(research_perturbed_plant_sets(&base, 0.0, 0.0, &[], 1).is_err());
        assert!(research_perturbed_plant_sets(&base, 0.0, 0.0, &[1], 0).is_err());
    }

    #[test]
    fn training_perturbation_pools_build_per_seed_and_validate() {
        let base = tiny_perturbation_plant();
        let pools = build_training_perturbation_pools(&base, &[11, 12], 0.5, 3.0, 1, 0.5).unwrap();
        assert_eq!(pools.len(), 2);
        assert_eq!(pools[0].n_positions(), base.n_positions() * 2);
        assert_eq!(pools[1].n_positions(), base.n_positions() * 2);
        assert_eq!(pools[0].positions[0].h, base.positions[0].h);
        assert_eq!(pools[1].positions[0].h, base.positions[0].h);
        assert_eq!(pools[0].positions[0].weight, base.positions[0].weight);
        assert!(pools[0].positions[1].weight <= base.positions[0].weight);
        assert_ne!(pools[0].positions[1].h, pools[1].positions[1].h);
        let again = build_training_perturbation_pools(&base, &[11, 12], 0.5, 3.0, 1, 0.5).unwrap();
        assert_eq!(pools[0].positions[1].h, again[0].positions[1].h);
        assert_eq!(pools[1].positions[1].h, again[1].positions[1].h);
        assert!(build_training_perturbation_pools(&base, &[], 0.5, 3.0, 1, 0.5).is_err());
        assert!(build_training_perturbation_pools(&base, &[1; 9], 0.5, 3.0, 1, 0.5).is_err());
        assert!(build_training_perturbation_pools(&base, &[1], -0.1, 3.0, 1, 0.5).is_err());
        assert!(build_training_perturbation_pools(&base, &[1], 0.5, f64::NAN, 1, 0.5).is_err());
        assert!(build_training_perturbation_pools(&base, &[1], 0.5, 3.0, 0, 0.5).is_err());
        assert!(build_training_perturbation_pools(&base, &[1], 0.5, 3.0, 1, -0.1).is_err());
    }

    #[test]
    fn augment_plants_appends_perturbed_positions_and_keeps_nominal_reference() {
        use crate::model::PositionPlant;
        let mut base = tiny_perturbation_plant();
        base.positions.push(PositionPlant {
            name: "辅助".into(),
            weight: 0.8,
            h: base.positions[0].h.clone(),
        });
        let perturbed = research_perturbed_plant_sets(&base, 0.5, 3.0, &[11], 1).unwrap();
        let augmented = augment_plants_with_training_perturbations(&base, &perturbed).unwrap();
        assert_eq!(augmented.n_positions(), 4);
        assert_eq!(augmented.positions[0].h, base.positions[0].h);
        assert_eq!(augmented.positions[1].h, base.positions[1].h);
        assert!(augmented.positions[2]
            .name
            .contains("training_perturbation_1_1"));
        assert!(augmented.positions[3]
            .name
            .contains("training_perturbation_1_2"));
        assert!(augmented.positions[2].weight <= base.positions[0].weight);
        assert_eq!(crate::metrics::reference_position(&augmented), 0);
        assert_eq!(augmented.n_speakers, base.n_speakers);
        assert_eq!(augmented.n_inputs, base.n_inputs);
        assert_eq!(augmented.n_hf_speakers, base.n_hf_speakers);
        assert_eq!(augmented.freqs, base.freqs);
        assert!(augment_plants_with_training_perturbations(&base, &[]).is_err());
        let mut wrong_freqs = perturbed[0].clone();
        wrong_freqs.freqs[0] += 1.0;
        assert!(augment_plants_with_training_perturbations(&base, &[wrong_freqs]).is_err());
        let mut nonfinite_weight = perturbed[0].clone();
        nonfinite_weight.positions[0].weight = f64::NAN;
        assert!(augment_plants_with_training_perturbations(&base, &[nonfinite_weight]).is_err());
        let mut invalid_reference = base.clone();
        invalid_reference.positions[0].weight = 0.5;
        assert!(
            augment_plants_with_training_perturbations(&invalid_reference, &perturbed).is_err()
        );
        let scaled =
            augment_plants_with_training_perturbations_and_weight_scale(&base, &perturbed, 0.25)
                .unwrap();
        for appended in &scaled.positions[base.n_positions()..] {
            assert!(appended.weight <= 0.25 + 1e-12);
        }
        let zero_weight =
            augment_plants_with_training_perturbations_and_weight_scale(&base, &perturbed, 0.0)
                .unwrap();
        assert!(zero_weight.positions[base.n_positions()..]
            .iter()
            .all(|position| position.weight == 0.0));
        let legacy = augment_plants_with_training_perturbations(&base, &perturbed).unwrap();
        let unit_scale =
            augment_plants_with_training_perturbations_and_weight_scale(&base, &perturbed, 1.0)
                .unwrap();
        assert_eq!(legacy.n_positions(), unit_scale.n_positions());
        for (left, right) in legacy.positions.iter().zip(&unit_scale.positions) {
            assert_eq!(left.name, right.name);
            assert_eq!(left.weight, right.weight);
            assert_eq!(left.h, right.h);
        }
        for bad_scale in [-0.1, f64::NAN, f64::INFINITY] {
            assert!(augment_plants_with_training_perturbations_and_weight_scale(
                &base, &perturbed, bad_scale
            )
            .is_err());
        }
    }

    #[test]
    fn training_mask_positions_maps_audit_seats_to_nominal_and_perturbed_replicas() {
        use crate::model::PositionPlant;
        let mut base = tiny_perturbation_plant();
        base.positions.push(PositionPlant {
            name: "辅助".into(),
            weight: 0.8,
            h: base.positions[0].h.clone(),
        });
        let perturbed = research_perturbed_plant_sets(&base, 0.5, 3.0, &[11, 12], 1).unwrap();
        let augmented = augment_plants_with_training_perturbations(&base, &perturbed).unwrap();
        assert_eq!(augmented.n_positions(), 6);
        assert_eq!(
            training_mask_positions_for_audit_positions(&augmented, &base, &[1, 0]).unwrap(),
            vec![0, 1, 2, 3, 4, 5]
        );
        assert_eq!(
            training_mask_positions_for_audit_positions(&augmented, &base, &[1]).unwrap(),
            vec![1, 3, 5]
        );
        assert_eq!(
            training_mask_positions_for_audit_positions(&augmented, &base, &[0]).unwrap(),
            vec![0, 2, 4]
        );
        let mut out_of_range = base.clone();
        out_of_range.positions.pop();
        assert!(
            training_mask_positions_for_audit_positions(&augmented, &out_of_range, &[2]).is_err()
        );
        let mut unknown_name = base.clone();
        unknown_name.positions[1].name = "缺少".into();
        assert!(
            training_mask_positions_for_audit_positions(&augmented, &unknown_name, &[1]).is_err()
        );
        let mut duplicate_name = augmented.clone();
        duplicate_name.positions[4].name = "辅助".into();
        assert!(training_mask_positions_for_audit_positions(&duplicate_name, &base, &[1]).is_err());
    }

    #[test]
    fn perturbed_plant_acoustic_summary_validates_and_aggregates_audits() {
        let within = audit(&[-50.0, -48.0], &[-44.0, -42.0]);
        let peak_over = audit(&[-39.0, -47.0], &[-41.0, -42.0]);
        let summary =
            PerturbedPlantAcousticSummary::from_audits(&[within.clone(), peak_over.clone()])
                .unwrap();
        assert_eq!(summary.trials, 2);
        assert_eq!(summary.within_trial_count, 1);
        assert!(!summary.all_within_internal_acoustic_limits);
        assert_eq!(summary.overall_worst_pre_peak_db, -39.0);
        assert_eq!(summary.overall_worst_pre_energy_db, -41.0);
        assert_eq!(summary.worst_internal_acoustic_margin_db, -1.0);
        assert_eq!(
            summary.per_trial_within_internal_acoustic_limits,
            vec![true, false]
        );
        assert_eq!(summary.per_trial_worst_pre_peak_db, vec![-48.0, -39.0]);
        assert_eq!(summary.per_trial_worst_pre_energy_db, vec![-42.0, -41.0]);
        assert_eq!(summary.worst_pre_peak_db_by_position, vec![-39.0, -47.0]);
        assert_eq!(summary.worst_pre_energy_db_by_position, vec![-41.0, -42.0]);

        assert!(PerturbedPlantAcousticSummary::from_audits(&[]).is_err());
        let mut mismatched_positions = peak_over.clone();
        mismatched_positions.positions.pop();
        assert!(PerturbedPlantAcousticSummary::from_audits(&[
            within.clone(),
            mismatched_positions
        ])
        .is_err());
        let mut mismatched_limit = peak_over.clone();
        mismatched_limit.limit_pre_energy_db = -39.0;
        assert!(
            PerturbedPlantAcousticSummary::from_audits(&[within.clone(), mismatched_limit])
                .is_err()
        );
        let mut non_finite_position = within.clone();
        non_finite_position.positions[0].max_pre_energy_db = f64::NAN;
        assert!(PerturbedPlantAcousticSummary::from_audits(&[non_finite_position]).is_err());
    }

    #[test]
    fn summarize_artifact_perturbation_robustness_rejects_empty_trial_sets() {
        let cfg = DualRateConfig::default();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let acoustic = AcousticReferenceCheckOptions::for_config(&cfg);
        let fixture = trial(
            PreResponseTrialStage::Baseline,
            4.0,
            audit(&[-50.0, -48.0], &[-44.0, -42.0]),
        );
        let artifact = artifact_from_trial(&fixture);
        let error = summarize_compromise_artifact_perturbation_robustness(
            &cfg,
            &xover,
            &[],
            &artifact,
            &acoustic,
        )
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("扰动稳健审计至少需要一个 trial plant"));
    }

    #[test]
    fn reference_regressed_positions_are_relative_to_public_reference_not_own_baseline() {
        let own_baseline = audit(&[-48.0, -46.0, -44.0], &[-42.0, -40.0, -38.0]);
        let public_reference = audit(&[-52.0, -50.0, -48.0], &[-46.0, -44.0, -42.0]);
        let candidate = audit(&[-50.0, -48.0, -46.0], &[-44.0, -42.0, -40.0]);
        assert!(
            pre_response_energy_regressed_positions(&own_baseline, &candidate)
                .unwrap()
                .is_empty()
        );
        assert!(
            pre_response_peak_regressed_positions(&own_baseline, &candidate)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            reference_regressed_positions(&public_reference, &candidate).unwrap(),
            vec![0, 1, 2]
        );
        let mixed = audit(&[-53.0, -51.0, -47.0], &[-47.0, -43.5, -42.5]);
        assert_eq!(
            reference_regressed_positions(&public_reference, &mixed).unwrap(),
            vec![1, 2]
        );
        let own_regressed = vec![1];
        let union = union_regressed_positions(
            &own_regressed,
            &reference_regressed_positions(&public_reference, &candidate).unwrap(),
        );
        assert_eq!(union, vec![0, 1, 2]);
        assert_eq!(
            merge_guided_target_positions(
                &union,
                &[3],
                Some(3),
                PerturbationGuidedMaskMode::UnionWithRegressed
            ),
            vec![0, 1, 2, 3]
        );
        assert_eq!(
            merge_guided_target_positions(
                &union,
                &[3],
                Some(3),
                PerturbationGuidedMaskMode::RiskOnly
            ),
            vec![3]
        );
        assert_eq!(
            merge_guided_target_positions(
                &union,
                &[3],
                Some(3),
                PerturbationGuidedMaskMode::WorstRiskSeatOnly
            ),
            vec![3]
        );
    }

    #[test]
    fn reference_regression_max_excess_reports_largest_positive_regression() {
        let public_reference = audit(&[-52.0, -50.0, -48.0], &[-46.0, -44.0, -42.0]);
        let candidate = audit(&[-50.0, -48.0, -46.0], &[-44.0, -42.0, -40.0]);
        assert_eq!(
            reference_regressed_positions(&public_reference, &candidate).unwrap(),
            vec![0, 1, 2]
        );
        let excess =
            reference_regression_max_excess_db(&public_reference, &candidate, &[0, 1, 2]).unwrap();
        assert!((excess - 2.0).abs() < 1e-12, "excess={excess}");
        let mixed = audit(&[-53.0, -51.0, -47.0], &[-47.0, -43.5, -42.5]);
        let residual = reference_regressed_positions(&public_reference, &mixed).unwrap();
        assert_eq!(residual, vec![1, 2]);
        let mixed_excess =
            reference_regression_max_excess_db(&public_reference, &mixed, &residual).unwrap();
        assert!((mixed_excess - 1.0).abs() < 1e-12, "excess={mixed_excess}");
        assert_eq!(
            reference_regression_max_excess_db(&public_reference, &mixed, &[]).unwrap(),
            0.0
        );
        assert!(reference_regression_max_excess_db(&public_reference, &mixed, &[3]).is_err());
    }

    #[test]
    fn perturbation_risk_positions_marks_peak_or_energy_violations_and_validates() {
        let within = audit(&[-50.0, -48.0, -46.0], &[-44.0, -42.0, -43.0]);
        let at_limit = audit(&[-50.0, -40.0, -46.0], &[-44.0, -40.0, -43.0]);
        let energy_fail = audit(&[-55.0, -48.0, -47.0], &[-44.0, -39.5, -43.0]);
        let peak_fail = audit(&[-54.0, -49.0, -39.0], &[-44.0, -42.0, -43.0]);
        assert!(
            perturbation_risk_energy_positions(&[within.clone(), at_limit], -40.0, -40.0)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            perturbation_risk_energy_positions(
                &[within.clone(), energy_fail.clone()],
                -40.0,
                -40.0
            )
            .unwrap(),
            vec![1]
        );
        assert_eq!(
            perturbation_risk_energy_positions(
                &[within.clone(), energy_fail, peak_fail.clone()],
                -40.0,
                -40.0
            )
            .unwrap(),
            vec![1, 2]
        );
        assert!(perturbation_risk_energy_positions(&[], -40.0, -40.0).is_err());
        assert!(
            perturbation_risk_energy_positions(std::slice::from_ref(&within), f64::NAN, -40.0)
                .is_err()
        );
        let mut missing = peak_fail.clone();
        missing.positions.pop();
        assert!(
            perturbation_risk_energy_positions(&[within.clone(), missing], -40.0, -40.0).is_err()
        );
        let mut duplicate = peak_fail.clone();
        duplicate.positions[0].reference_position = 1;
        assert!(perturbation_risk_energy_positions(&[duplicate], -40.0, -40.0).is_err());
        let mut non_finite = within.clone();
        non_finite.positions[0].max_pre_peak_db = f64::NAN;
        assert!(perturbation_risk_energy_positions(&[non_finite], -40.0, -40.0).is_err());
    }

    #[test]
    fn plants_with_position_weights_validates_and_sets_explicit_weights() {
        let mut plants = tiny_perturbation_plant();
        let second = plants.positions[0].clone();
        plants.positions.push(second);
        plants.positions[0].weight = 1.0;
        plants.positions[1].weight = 0.6;
        // None 保持已有权重（默认合成 [1,.7,.7,.6,.6] 的机理）；显式全 1 合法（参考位不低）。
        let unchanged = plants_with_position_weights(&plants, None).unwrap();
        assert_eq!(unchanged.positions[0].weight, 1.0);
        assert_eq!(unchanged.positions[1].weight, 0.6);
        let equal = plants_with_position_weights(&plants, Some(&[1.0, 1.0])).unwrap();
        assert_eq!(equal.positions[0].weight, 1.0);
        assert_eq!(equal.positions[1].weight, 1.0);
        let partial = plants_with_position_weights(&plants, Some(&[1.0, 0.5])).unwrap();
        assert_eq!(partial.positions[1].weight, 0.5);
        // 长度不符、负数、NaN、全零、参考位权重小于其他座位均拒绝。
        assert!(plants_with_position_weights(&plants, Some(&[1.0])).is_err());
        assert!(plants_with_position_weights(&plants, Some(&[1.0, -0.1])).is_err());
        assert!(plants_with_position_weights(&plants, Some(&[1.0, f64::NAN])).is_err());
        assert!(plants_with_position_weights(&plants, Some(&[0.0, 0.0])).is_err());
        assert!(plants_with_position_weights(&plants, Some(&[0.5, 1.0])).is_err());
    }

    #[test]
    fn guided_target_positions_merge_by_mode_and_deduplicate() {
        assert_eq!(
            merge_guided_target_positions(
                &[2, 4],
                &[4, 1],
                Some(1),
                PerturbationGuidedMaskMode::UnionWithRegressed
            ),
            vec![1, 2, 4]
        );
        assert_eq!(
            merge_guided_target_positions(
                &[2, 4],
                &[4, 1],
                Some(1),
                PerturbationGuidedMaskMode::RiskOnly
            ),
            vec![1, 4]
        );
        assert!(merge_guided_target_positions(
            &[2, 4],
            &[],
            None,
            PerturbationGuidedMaskMode::RiskOnly
        )
        .is_empty());
        assert_eq!(
            merge_guided_target_positions(
                &[2, 4],
                &[4, 1],
                Some(4),
                PerturbationGuidedMaskMode::WorstRiskSeatOnly
            ),
            vec![4]
        );
        assert!(merge_guided_target_positions(
            &[3, 2],
            &[],
            None,
            PerturbationGuidedMaskMode::WorstRiskSeatOnly
        )
        .is_empty());
        assert_eq!(
            merge_guided_target_positions(
                &[3, 2],
                &[],
                None,
                PerturbationGuidedMaskMode::UnionWithRegressed
            ),
            vec![2, 3]
        );
    }

    #[test]
    fn worst_risk_position_uses_excess_severity_and_lower_index_on_ties() {
        let within = audit(&[-50.0, -48.0, -46.0], &[-44.0, -42.0, -43.0]);
        let energy_fail = audit(&[-55.0, -48.0, -47.0], &[-44.0, -39.5, -43.0]);
        let peak_fail = audit(&[-54.0, -49.0, -39.0], &[-44.0, -42.0, -43.0]);
        assert_eq!(
            perturbation_worst_risk_position(&[within.clone(), energy_fail.clone()], -40.0, -40.0)
                .unwrap(),
            Some(1)
        );
        // 座位1能量越线0.5dB，座位2峰前瞬时越线1.0dB：取更严重的座位2。
        assert_eq!(
            perturbation_worst_risk_position(
                &[within.clone(), energy_fail.clone(), peak_fail.clone()],
                -40.0,
                -40.0
            )
            .unwrap(),
            Some(2)
        );
        // 并列越线量取较小座位索引；等于/低于线内不产生风险。
        let equal_energy_fail = audit(&[-55.0, -48.0, -40.0], &[-44.0, -39.5, -39.5]);
        assert_eq!(
            perturbation_worst_risk_position(
                &[within.clone(), energy_fail.clone(), equal_energy_fail],
                -40.0,
                -40.0
            )
            .unwrap(),
            Some(1)
        );
        assert_eq!(
            perturbation_worst_risk_position(std::slice::from_ref(&within), -40.0, -40.0).unwrap(),
            None
        );
        assert!(perturbation_worst_risk_position(&[], -40.0, -40.0).is_err());
        assert!(perturbation_worst_risk_position(&[within], f64::NAN, -40.0).is_err());
    }
}
