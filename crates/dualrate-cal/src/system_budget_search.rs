//! 可配置系统延迟预算下的候选搜索：共同 D_sys / HF 抽头候选 → 标准联合基线 →
//! 系统级多位置复数 HF/LF 交替块 → 保守系统质量门与统一 J 双验收。
//!
//! 每个候选先检查 `D_sys` 不超过调用方给出的剩余数字延迟预算，再运行同候选的
//! 标准联合基线与系统级 HF/LF 交替块。若交替块严格降低统一 J **且**通过四频带
//! 内部保守质量门，选交替块；若交替块未改善或未过门，但**标准联合基线自身**已
//! 通过同一质量门，则保留标准联合基线为可用候选（`choice=StandardJointBaseline`），
//! 不把“无需再改”误判为无候选。两者都不满足的候选被拒绝，全部被拒绝时
//! `selected_index=None`，不写方案。
//!
//! 边界：内部质量门不是 Dirac 合格。双速率重采样侧延迟由配置自动计入总预算；
//! `other_stages_delay_ms` 是除该已知侧延迟之外仍由调用方提供的其他数字阶段延迟，
//! 不是自动整链核算。搜索仅在内存中；另提供显式导出入口，只允许把
//! 再验过内部质量门的被选解写成 ABI v3 分频支路 FIR 方案，不写设备。

use std::path::Path;

use anyhow::{bail, Context, Result};

use crate::crossover::Crossover;
use crate::export::{build_plan, write_plan, PlanExportOptions};
use crate::joint::{
    objective_from_total, run_joint_calibration, JointOptions, JointResult, Objective,
};
use crate::metrics::{evaluate_system, BandMetrics};
use crate::model::{
    total_response, DualRateConfig, HfMode, HfSolution, LfSolution, PlantSet, TargetCurve, Weights,
};
use crate::selected_plan_time_domain::resampler_side_delay_samples;
use crate::system_budget::{
    optimize_system_hf_lf_alternating, SystemHfOptions, SystemJointOptimization,
};
use khaen_core::plan::Plan;

/// 内部保守系统质量门阈值（与导出闸门同口径，绝不是 Dirac 合格线）。
pub const SYSTEM_GATE_MAX_RMS_COMPLEX_DB: f64 = -6.0;
/// 平均幅度偏差/平均绝对幅度偏差的保守上限（dB）。
pub const SYSTEM_GATE_MAX_MEAN_MAG_DB: f64 = 1.0;

/// 候选搜索输入。总预算和抽头/延迟候选均由调用方按当前生效配置给出。
#[derive(Clone, Debug)]
pub struct SystemBudgetSearchOptions {
    /// 整条数字链路总延迟预算上限（ms）。
    pub total_delay_ms: f64,
    /// 除双速率重采样侧延迟之外，调用方给定的其他数字阶段延迟（ms）。
    /// 重采样侧延迟由 `DualRateConfig` 自动计入，不要在此重复包含。未知时不应调用本入口。
    pub other_stages_delay_ms: f64,
    /// 候选共同系统目标延迟 D_sys（48 kHz samples）；必须 >=1 且不超过剩余预算。
    pub candidate_system_delays_samples: Vec<usize>,
    /// 候选 HF FIR 抽头数；必须 > D_sys 且 <= nfft。
    pub candidate_hf_taps: Vec<usize>,
    /// HF 峰前保护时间窗（48 kHz samples），默认 96 = 2 ms 主扬声器 Dirac 口径。
    pub pre_window_samples: usize,
    /// 系统级 HF/LF 交替最大轮数。
    pub max_outer_rounds: usize,
}

impl SystemBudgetSearchOptions {
    /// 以总预算和其他阶段延迟初始化；候选列表必须由调用方填写。
    pub fn new(total_delay_ms: f64, other_stages_delay_ms: f64) -> Self {
        Self {
            total_delay_ms,
            other_stages_delay_ms,
            candidate_system_delays_samples: Vec::new(),
            candidate_hf_taps: Vec::new(),
            pre_window_samples: 96,
            max_outer_rounds: 3,
        }
    }
}

/// 总数字延迟预算的可审计换算。已知重采样侧延迟自动计入，剩余样本上限才分配给 `D_sys`。
#[derive(Clone, Debug)]
pub struct SystemBudgetDelayBudget {
    /// 调用方给出的整条数字链路总预算（ms）。
    pub total_delay_ms: f64,
    /// 调用方给出的其他数字阶段延迟（ms），不含本结构自动计入的重采样侧延迟。
    pub other_stages_delay_ms: f64,
    /// 向下取整的总预算样本数（48 kHz）。
    pub total_budget_samples: usize,
    /// 向上取整的其他阶段样本数（保守）。
    pub other_stages_samples: usize,
    /// 由 `cfg` 自动计算的重采样器侧延迟样本数。
    pub resampler_side_delay_samples: usize,
    /// 扣除其他阶段和重采样侧延迟后，还允许分配给 `D_sys` 的时间（ms）。
    pub available_fir_delay_ms: f64,
    /// 候选 `D_sys` 可用的最大样本数（实际输出主峰等于 `D_sys + 重采样侧延迟`）。
    pub max_system_delay_samples: usize,
}

/// 将总预算/其他阶段时间换算为候选 `D_sys` 上限，自动计入重采样器固定侧延迟。
pub fn system_budget_delay_budget(
    cfg: &DualRateConfig,
    total_delay_ms: f64,
    other_stages_delay_ms: f64,
) -> Result<SystemBudgetDelayBudget> {
    cfg.validate()?;
    if !total_delay_ms.is_finite() || total_delay_ms < 0.0 {
        bail!("total_delay_ms 必须为有限非负数");
    }
    if !other_stages_delay_ms.is_finite() || other_stages_delay_ms < 0.0 {
        bail!("other_stages_delay_ms 必须为有限非负数");
    }
    if other_stages_delay_ms > total_delay_ms {
        bail!("other_stages_delay_ms 超过 total_delay_ms，预算不可行");
    }
    let total_exact = total_delay_ms * cfg.fs / 1000.0;
    let other_exact = other_stages_delay_ms * cfg.fs / 1000.0;
    if !total_exact.is_finite() || total_exact > usize::MAX as f64 {
        bail!("total_delay_ms 换算样本数溢出或非有限");
    }
    if !other_exact.is_finite() || other_exact > usize::MAX as f64 {
        bail!("other_stages_delay_ms 换算样本数溢出或非有限");
    }
    let total_budget_samples = (total_exact + 1e-9).floor().max(0.0) as usize;
    let other_stages_samples = (other_exact - 1e-9).ceil().max(0.0) as usize;
    let side = resampler_side_delay_samples(cfg)?;
    let fixed_overhead = other_stages_samples
        .checked_add(side)
        .context("固定数字阶段延迟样本数溢出")?;
    if fixed_overhead > total_budget_samples {
        bail!(
            "固定数字阶段延迟 other={} + resampler_side={} samples 超过总预算 {} samples（total={} ms）",
            other_stages_samples,
            side,
            total_budget_samples,
            total_delay_ms
        );
    }
    let max_system_delay_samples = total_budget_samples - fixed_overhead;
    Ok(SystemBudgetDelayBudget {
        total_delay_ms,
        other_stages_delay_ms,
        total_budget_samples,
        other_stages_samples,
        resampler_side_delay_samples: side,
        available_fir_delay_ms: max_system_delay_samples as f64 * 1000.0 / cfg.fs,
        max_system_delay_samples,
    })
}

/// 单个候选的独立验收结果。
#[derive(Clone, Debug)]
pub struct SystemBudgetCandidate {
    /// 只在内存中的候选配置（D_sys 与 HF taps 已写入）。
    pub config: DualRateConfig,
    /// 候选共同系统目标延迟（48 kHz samples）。
    pub system_delay_samples: usize,
    /// 候选 HF FIR 抽头数。
    pub hf_taps: usize,
    /// 同候选的标准联合校准在交替优化前的统一目标。
    pub candidate_baseline_objective: Objective,
    /// 同候选的标准联合校准解（含 LF/HF FIR、总响应）；交替块未改善或未过门时
    /// 若该基线过门，这是 `chosen_total` 返回的可用解。
    pub baseline_solution: JointResult,
    /// 标准联合初始化后，经系统级复数 HF/LF 交替块得到的结果。
    pub refined: SystemJointOptimization,
    /// 候选标准联合基线的四频带系统指标。
    pub baseline_metrics: Vec<BandMetrics>,
    /// 候选标准联合基线自身的四频带内部保守质量门。
    pub baseline_quality_gate: SystemQualityGate,
    /// 交替块结果的四频带系统指标。
    pub refined_metrics: Vec<BandMetrics>,
    /// 交替块相对候选自身标准联合基线是否严格改善。
    pub strictly_improved_candidate_baseline: bool,
    /// 交替块统一 J 是否严格低于**同一候选配置**的标准联合基线（同 D_sys/同 taps）。
    pub beats_standard_joint_baseline: bool,
    /// 交替块统一 J 是否也严格低于原始配置（预算生效前）的标准联合基线；仅诊断，
    /// 不参与验收，因为原始配置的 D_sys 可能超出本次调用方预算。
    pub beats_original_config_baseline: bool,
    /// 交替块结果自身的四频带内部保守质量门（基线门另见 `baseline_quality_gate`）。
    pub quality_gate: SystemQualityGate,
    /// 被选为可用候选的解类型；两种条件都不满足时为 None。
    pub choice: Option<SystemBudgetCandidateChoice>,
    /// `choice.is_some()`。
    pub eligible: bool,
}

/// 可用候选的解类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SystemBudgetCandidateChoice {
    /// 交替块未改善或未过门，但同候选标准联合基线已通过质量门；直接保留基线解。
    StandardJointBaseline,
    /// 交替块严格低于同候选标准基线且通过质量门。
    RefinedBlocks,
}

impl SystemBudgetCandidate {
    /// 被选候选的统一目标：按实际采用的解（基线或交替块）取值。
    pub fn chosen_objective(&self) -> Option<&Objective> {
        match self.choice? {
            SystemBudgetCandidateChoice::StandardJointBaseline => {
                Some(&self.candidate_baseline_objective)
            }
            SystemBudgetCandidateChoice::RefinedBlocks => Some(&self.refined.objective),
        }
    }

    /// 被选候选实际采用的总响应。
    pub fn chosen_total(&self) -> Option<&crate::model::TotalResponse> {
        match self.choice? {
            SystemBudgetCandidateChoice::StandardJointBaseline => {
                Some(&self.baseline_solution.total)
            }
            SystemBudgetCandidateChoice::RefinedBlocks => Some(&self.refined.total),
        }
    }

    /// 被选候选实际采用的内部质量门结果。
    pub fn chosen_quality_gate(&self) -> Option<&SystemQualityGate> {
        match self.choice? {
            SystemBudgetCandidateChoice::StandardJointBaseline => Some(&self.baseline_quality_gate),
            SystemBudgetCandidateChoice::RefinedBlocks => Some(&self.quality_gate),
        }
    }

    /// 被选候选实际采用的 LF 滤波器。
    pub fn chosen_lf(&self) -> Option<&LfSolution> {
        match self.choice? {
            SystemBudgetCandidateChoice::StandardJointBaseline => Some(&self.baseline_solution.lf),
            SystemBudgetCandidateChoice::RefinedBlocks => Some(&self.refined.lf),
        }
    }

    /// 被选候选实际采用的 HF 滤波器。
    pub fn chosen_hf(&self) -> Option<&HfSolution> {
        match self.choice? {
            SystemBudgetCandidateChoice::StandardJointBaseline => Some(&self.baseline_solution.hf),
            SystemBudgetCandidateChoice::RefinedBlocks => Some(&self.refined.hf),
        }
    }
}

/// 内部保守系统质量门结果（不是 Dirac 判定）。
#[derive(Clone, Debug)]
pub struct SystemQualityGate {
    /// 四频带全部有限且满足 RMS/幅度偏差阈值。
    pub passed: bool,
    /// 失败原因；空表示内部通过。
    pub failures: Vec<String>,
}

/// 系统预算候选搜索结果；`selected_index` 只在全部验收条件满足时出现。
#[derive(Clone, Debug)]
pub struct SystemBudgetSearchOutcome {
    /// 调用方给出的总数字延迟预算（ms）。
    pub total_delay_ms: f64,
    /// 调用方给出的其他数字阶段延迟（ms）。
    pub other_stages_delay_ms: f64,
    /// 换算后的剩余 HF/系统 FIR 可用延迟（ms）。
    pub available_fir_delay_ms: f64,
    /// 向下取整后的最大 D_sys（samples）。
    pub max_system_delay_samples: usize,
    /// 含自动重采样侧延迟的总预算换算明细。
    pub delay_budget: SystemBudgetDelayBudget,
    /// 原始配置（预算生效前）标准联合基线的统一 J；跨 D 比较仅作诊断。
    pub standard_joint_objective_j_total: f64,
    /// 原始配置标准联合基线四频带指标。
    pub standard_joint_metrics: Vec<BandMetrics>,
    /// 按输入顺序评估的全部候选（含拒绝原因字段）。
    pub candidates: Vec<SystemBudgetCandidate>,
    /// 被选候选索引；无候选同时满足双验收时为 None。
    pub selected_index: Option<usize>,
}

impl SystemBudgetSearchOutcome {
    /// 仅返回已通过全部验收的被选候选。
    pub fn selected(&self) -> Option<&SystemBudgetCandidate> {
        self.selected_index.and_then(|i| self.candidates.get(i))
    }
}

/// 已通过复核的被选候选 ABI v3 方案。
#[derive(Clone, Debug)]
pub struct SystemBudgetSelectedPlan {
    /// 被选候选在 `SystemBudgetSearchOutcome::candidates` 中的索引。
    pub candidate_index: usize,
    /// 候选标量解类型（标准联合基线 / 系统级复数交替块）。
    pub choice: SystemBudgetCandidateChoice,
    /// 与候选共同 D_sys 及 HF 抽头数一致的导出配置。
    pub config: DualRateConfig,
    /// 用被选 LF/HF 重新回代、再验得到的四频带内部保守质量门指标。
    pub metrics: Vec<BandMetrics>,
    /// ABI v3 分频支路 FIR 方案（含矩阵段对齐）；仅标量 HF 解，不支持跨扬声器矩阵。
    pub plan: Plan,
}

/// 从预算搜索结果中取出被选解，**重新回代**并复核内部质量门后构建 ABI v3 方案。
///
/// 不信任 outcome 中的缓存标签：必须有 `selected_index`、候选标记可用、且候选 `config`
/// 的 `target_delay`/`hf_taps` 与候选字段一致；由 `chosen_lf`/`chosen_hf` 重新计算完整总响应
/// 并跑 `evaluate_system` 内部频域质量门；目标幅度形状来自调用方，目标时延按候选配置
/// `target_delay` 对齐（与搜索验收口径一致）。任一环节不满足都拒绝导出，不产生部分 Plan。
/// 本函数**不做电数字延迟或含 plant 的声学预响应认证**：电数字延迟必须由 host `PlanGraph`
/// 对导出字节核对（见 `khaen_host::measure_exported_plan_electrical_latency`）；旧
/// `verify_selected_plan_acoustic_reference` 乘了 plant IR，含现实传播，不是数字预算依据。
/// 边界：这是内部频率域质量门，不是 Dirac 合格，也不是数字延迟预算通过证明；只导出对角
/// 标量 HF 方案，不把矩阵研究原型或频域预言机伪装为可执行 ABI v3。
pub fn build_selected_system_budget_plan(
    outcome: &SystemBudgetSearchOutcome,
    plants: &PlantSet,
    xover: &Crossover,
    target: &TargetCurve,
    export_options: &PlanExportOptions,
) -> Result<SystemBudgetSelectedPlan> {
    let idx = outcome
        .selected_index
        .ok_or_else(|| anyhow::anyhow!("没有通过双验收的被选预算候选，拒绝导出方案"))?;
    let cand = outcome
        .candidates
        .get(idx)
        .ok_or_else(|| anyhow::anyhow!("selected_index={idx} 越界，拒绝导出方案"))?;
    if !cand.eligible {
        bail!("候选 {idx} 标记为不可用，拒绝导出方案");
    }
    let choice = cand
        .choice
        .ok_or_else(|| anyhow::anyhow!("候选 {idx} 缺少标量解选择，拒绝导出方案"))?;
    let lf = cand
        .chosen_lf()
        .ok_or_else(|| anyhow::anyhow!("候选 {idx} 缺少可选 LF 解，拒绝导出方案"))?;
    let hf = cand
        .chosen_hf()
        .ok_or_else(|| anyhow::anyhow!("候选 {idx} 缺少可选 HF 解，拒绝导出方案"))?;
    if cand.config.target_delay != cand.system_delay_samples {
        bail!("候选 {idx} 配置 target_delay 与候选 D_sys 不一致，拒绝导出方案");
    }
    if cand.config.hf_taps != cand.hf_taps {
        bail!("候选 {idx} 配置 hf_taps 与候选抽头数不一致，拒绝导出方案");
    }
    if hf.fir.len() != plants.n_hf_speakers {
        bail!("候选 {idx} HF FIR 路数不等于 plant 卫星数，拒绝导出方案");
    }
    let total = total_response(plants, lf, hf, xover, &cand.config)?;
    let verification_target = candidate_target_with_delay(target, cand.config.target_delay);
    let metrics = evaluate_system(&cand.config, plants, &total, &verification_target);
    let gate = check_system_quality_gate(&metrics);
    if !gate.passed {
        bail!(
            "候选 {idx} 复核质量门未通过，拒绝导出：{}",
            gate.failures.join(" | ")
        );
    }
    let plan = build_plan(&cand.config, xover, lf, hf, export_options)?;
    Ok(SystemBudgetSelectedPlan {
        candidate_index: idx,
        choice,
        config: cand.config.clone(),
        metrics,
        plan,
    })
}

/// 将显式多点折中选出的真实研究解构造成 ABI v3 分频支路 FIR 方案（不要求旧内部硬门通过）。
///
/// 仅接受由同一 `outcome` 的 `select_compromise_hf_fir` 返回的产物；核对候选索引、来源、
/// HF 抽头/系数与候选配置同源，然后用该解的 LF/HF 重新回代并返回频率域诊断指标。
/// 因多点折中口径与旧门不同，旧门失败不阻止导出，必须由调用方保留逐座折中报告并继续
/// host 纯电预算/声学时间窗验证；这不是生产准入或 Dirac 认证，不自动写文件或设备。
pub fn build_compromise_system_budget_plan(
    outcome: &SystemBudgetSearchOutcome,
    chosen: &crate::multipoint_compromise::CompromiseHfFirArtifact,
    plants: &PlantSet,
    xover: &Crossover,
    target: &TargetCurve,
    export_options: &PlanExportOptions,
) -> Result<SystemBudgetSelectedPlan> {
    let idx = chosen.candidate_index;
    let cand = outcome
        .candidates
        .get(idx)
        .ok_or_else(|| anyhow::anyhow!("折中选解索引 {idx} 越界，拒绝导出"))?;
    let (choice, lf, hf) = match chosen.source {
        crate::multipoint_compromise::CompromiseSolutionSource::StandardJointBaseline => (
            SystemBudgetCandidateChoice::StandardJointBaseline,
            &cand.baseline_solution.lf,
            &cand.baseline_solution.hf,
        ),
        crate::multipoint_compromise::CompromiseSolutionSource::RefinedBlocks => (
            SystemBudgetCandidateChoice::RefinedBlocks,
            &cand.refined.lf,
            &cand.refined.hf,
        ),
    };
    if cand.config.target_delay != cand.system_delay_samples
        || chosen.system_delay_samples != cand.system_delay_samples
        || cand.config.hf_taps != cand.hf_taps
        || chosen.hf_taps != cand.hf_taps
        || hf.fir != chosen.hf_fir
        || lf.filters != chosen.lf_filters
    {
        bail!("折中选解产物与候选 {idx} 的真实滤波器组不同源，拒绝导出");
    }
    if hf.fir.len() != plants.n_hf_speakers {
        bail!("折中候选 {idx} HF FIR 路数不等于 plant 卫星数，拒绝导出");
    }
    let total = total_response(plants, lf, hf, xover, &cand.config)?;
    let verification_target = candidate_target_with_delay(target, cand.config.target_delay);
    let metrics = evaluate_system(&cand.config, plants, &total, &verification_target);
    let plan = build_plan(&cand.config, xover, lf, hf, export_options)?;
    Ok(SystemBudgetSelectedPlan {
        candidate_index: idx,
        choice,
        config: cand.config.clone(),
        metrics,
        plan,
    })
}

/// 原子写出已复核的被选 ABI v3 `.plan`，返回写入字节数；质量门/构建失败时不创建文件。
pub fn write_selected_system_budget_plan(
    path: &Path,
    outcome: &SystemBudgetSearchOutcome,
    plants: &PlantSet,
    xover: &Crossover,
    target: &TargetCurve,
    export_options: &PlanExportOptions,
) -> Result<usize> {
    let selected =
        build_selected_system_budget_plan(outcome, plants, xover, target, export_options)?;
    write_plan(path, &selected.plan)
}

/// 对四频带系统指标做内部保守质量门检查（不是 Dirac 合格判定）。
pub fn check_system_quality_gate(metrics: &[BandMetrics]) -> SystemQualityGate {
    let mut failures = Vec::new();
    if metrics.is_empty() {
        failures.push("系统级指标为空".to_string());
        return SystemQualityGate {
            passed: false,
            failures,
        };
    }
    for m in metrics {
        let finite = m.rms_complex_err_db.is_finite()
            && m.avg_mag_dev_mean_db.is_finite()
            && m.mag_mean_abs_dev_db.is_finite()
            && m.phase_rms_err_deg.is_finite();
        if !finite {
            failures.push(format!("{} 指标非有限", m.name));
            continue;
        }
        if m.rms_complex_err_db > SYSTEM_GATE_MAX_RMS_COMPLEX_DB {
            failures.push(format!(
                "{} 复误差RMS {:.2} dB > {:.1} dB",
                m.name, m.rms_complex_err_db, SYSTEM_GATE_MAX_RMS_COMPLEX_DB
            ));
        }
        if m.avg_mag_dev_mean_db > SYSTEM_GATE_MAX_MEAN_MAG_DB
            || m.mag_mean_abs_dev_db > SYSTEM_GATE_MAX_MEAN_MAG_DB
        {
            failures.push(format!(
                "{} 幅度偏差均值 {:.2}/平均绝对 {:.2} dB > {:.1} dB",
                m.name, m.avg_mag_dev_mean_db, m.mag_mean_abs_dev_db, SYSTEM_GATE_MAX_MEAN_MAG_DB
            ));
        }
    }
    SystemQualityGate {
        passed: failures.is_empty(),
        failures,
    }
}

/// 可配置预算下搜索并双验收共同 D_sys / HF 抽头候选。确定性遍历输入顺序；
/// 同 J 时保留先出现者。任何预算/候选非法值直接报错；无可行候选不报错，
/// 返回 `selected_index=None` 和逐候选诊断。
/// 总延迟 D_sys 是优化变量：保持目标幅度形状，只把目标时延对齐到该候选 D_sys。
pub fn candidate_target_with_delay(target: &TargetCurve, d: usize) -> TargetCurve {
    TargetCurve {
        gain_db: target.gain_db.clone(),
        delay_samples: d,
    }
}

/// 候选标准联合基线必须使用该候选 cfg 的 LF/HF 抽头数，而不是沿用原始配置或调用方默认值。
fn candidate_joint_options(base: &JointOptions, cfg: &DualRateConfig) -> JointOptions {
    let mut out = base.clone();
    out.lf_taps = cfg.lf_taps;
    out.hf_taps = cfg.hf_taps;
    out
}

pub fn search_system_budget(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    weights: &Weights,
    standard_joint_options: &JointOptions,
    hf_options: &SystemHfOptions,
    options: &SystemBudgetSearchOptions,
) -> Result<SystemBudgetSearchOutcome> {
    cfg.validate()?;
    plants.validate(cfg)?;
    weights.validate(cfg)?;
    if !options.total_delay_ms.is_finite() || options.total_delay_ms < 0.0 {
        bail!("total_delay_ms 必须为有限非负数");
    }
    if !options.other_stages_delay_ms.is_finite() || options.other_stages_delay_ms < 0.0 {
        bail!("other_stages_delay_ms 必须为有限非负数");
    }
    if options.max_outer_rounds == 0 {
        bail!("max_outer_rounds 必须 > 0");
    }
    if options.candidate_system_delays_samples.is_empty() {
        bail!("至少需要一个候选共同系统延迟 D_sys");
    }
    if options.candidate_hf_taps.is_empty() {
        bail!("至少需要一个候选 HF FIR 抽头数");
    }
    if hf_options.pre_window_samples != options.pre_window_samples {
        bail!("hf_options 与 options 的 pre_window_samples 必须一致");
    }
    if standard_joint_options.hf_mode != HfMode::Fir {
        bail!("系统预算搜索需要标准联合基线使用 FIR 模式以比较同架构候选");
    }
    let delay_budget =
        system_budget_delay_budget(cfg, options.total_delay_ms, options.other_stages_delay_ms)?;
    let available_fir_delay_ms = delay_budget.available_fir_delay_ms;
    let max_system_delay_samples = delay_budget.max_system_delay_samples;
    let mut pairs = Vec::new();
    for &d in &options.candidate_system_delays_samples {
        if d == 0 {
            bail!("候选 system_delay_samples 必须 >= 1");
        }
        if d > max_system_delay_samples {
            bail!(
                "候选 D_sys={} samples 超过剩余数字预算 {} samples",
                d,
                max_system_delay_samples
            );
        }
        if d >= cfg.nfft {
            bail!("候选 D_sys={} 必须 < nfft={}", d, cfg.nfft);
        }
        for &taps in &options.candidate_hf_taps {
            if taps == 0 || taps > cfg.nfft {
                bail!("候选 HF taps={} 必须落在 1..={}", taps, cfg.nfft);
            }
            if d >= taps {
                bail!("候选 D_sys={} 必须 < HF taps={}", d, taps);
            }
            if !pairs.contains(&(d, taps)) {
                pairs.push((d, taps));
            }
        }
    }
    // 原始配置的标准联合基线：用于跨候选统一比较，不得把它替换为候选自身。
    let baseline_joint_options = candidate_joint_options(standard_joint_options, cfg);
    let standard_joint =
        run_joint_calibration(plants, cfg, xover, target, weights, &baseline_joint_options)?;
    let standard_obj = objective_from_total(plants, cfg, target, weights, &standard_joint.total);
    if !standard_obj.j_total.is_finite() {
        bail!("标准联合基线统一 J 非有限");
    }
    let standard_joint_metrics = evaluate_system(cfg, plants, &standard_joint.total, target);
    let mut candidates = Vec::with_capacity(pairs.len());
    for (d, taps) in pairs {
        let mut ccfg = cfg.clone();
        ccfg.target_delay = d;
        ccfg.hf_taps = taps;
        let candidate_joint_options = candidate_joint_options(standard_joint_options, &ccfg);
        let candidate_target = candidate_target_with_delay(target, d);
        let candidate_joint = run_joint_calibration(
            plants,
            &ccfg,
            xover,
            &candidate_target,
            weights,
            &candidate_joint_options,
        )?;
        let baseline_obj = objective_from_total(
            plants,
            &ccfg,
            &candidate_target,
            weights,
            &candidate_joint.total,
        );
        let baseline_metrics =
            evaluate_system(&ccfg, plants, &candidate_joint.total, &candidate_target);
        let baseline_quality_gate = check_system_quality_gate(&baseline_metrics);
        let refined = optimize_system_hf_lf_alternating(
            plants,
            &ccfg,
            xover,
            &candidate_target,
            weights,
            &candidate_joint.lf,
            &candidate_joint.hf,
            hf_options,
            &candidate_joint_options,
            options.max_outer_rounds,
        )?;
        let refined_metrics = evaluate_system(&ccfg, plants, &refined.total, &candidate_target);
        let quality_gate = check_system_quality_gate(&refined_metrics);
        let strictly_improved_candidate_baseline = refined.objective.j_total.is_finite()
            && baseline_obj.j_total.is_finite()
            && refined.objective.j_total < baseline_obj.j_total - 1e-12
            && refined.improved();
        let beats_standard_joint_baseline = refined.objective.j_total.is_finite()
            && baseline_obj.j_total.is_finite()
            && refined.objective.j_total < baseline_obj.j_total - 1e-12;
        let beats_original_config_baseline = refined.objective.j_total.is_finite()
            && refined.objective.j_total < standard_obj.j_total - 1e-12;
        let refined_accepted = strict_finite(&refined.objective)
            && strictly_improved_candidate_baseline
            && beats_standard_joint_baseline
            && quality_gate.passed;
        let baseline_accepted = strict_finite(&baseline_obj) && baseline_quality_gate.passed;
        let choice = select_candidate_choice(refined_accepted, baseline_accepted);
        let eligible = choice.is_some();
        candidates.push(SystemBudgetCandidate {
            config: ccfg,
            system_delay_samples: d,
            hf_taps: taps,
            candidate_baseline_objective: baseline_obj,
            baseline_solution: candidate_joint,
            refined,
            baseline_metrics,
            baseline_quality_gate,
            refined_metrics,
            strictly_improved_candidate_baseline,
            beats_standard_joint_baseline,
            beats_original_config_baseline,
            quality_gate,
            choice,
            eligible,
        });
    }
    let selected_index = candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| c.eligible)
        .fold(None::<(usize, f64)>, |best, (i, c)| {
            let Some(j) = c.chosen_objective().map(|o| o.j_total) else {
                return best;
            };
            match best {
                Some((_, bj)) if j >= bj => best,
                _ => Some((i, j)),
            }
        })
        .map(|(i, _)| i);
    Ok(SystemBudgetSearchOutcome {
        total_delay_ms: options.total_delay_ms,
        other_stages_delay_ms: options.other_stages_delay_ms,
        available_fir_delay_ms,
        max_system_delay_samples,
        delay_budget,
        standard_joint_objective_j_total: standard_obj.j_total,
        standard_joint_metrics,
        candidates,
        selected_index,
    })
}

/// 交替块严格改善且过门时优先采用它；否则基线自身过门时保留基线；两者都不满足拒绝。
fn select_candidate_choice(
    refined_accepted: bool,
    baseline_accepted: bool,
) -> Option<SystemBudgetCandidateChoice> {
    if refined_accepted {
        Some(SystemBudgetCandidateChoice::RefinedBlocks)
    } else if baseline_accepted {
        Some(SystemBudgetCandidateChoice::StandardJointBaseline)
    } else {
        None
    }
}

fn strict_finite(obj: &Objective) -> bool {
    obj.j_total.is_finite()
        && obj.j_target.is_finite()
        && obj.j_mag.is_finite()
        && obj.j_phase.is_finite()
        && obj.j_spatial.is_finite()
        && obj.mu.is_finite()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delay_budget_automatically_reserves_resampler_side_delay() {
        let cfg = DualRateConfig::default();
        let b = system_budget_delay_budget(&cfg, 60.0, 20.0).expect("budget feasible");
        assert_eq!(b.total_budget_samples, 2_880);
        assert_eq!(b.other_stages_samples, 960);
        assert_eq!(b.resampler_side_delay_samples, 255);
        assert_eq!(b.max_system_delay_samples, 1_665);
        assert!((b.available_fir_delay_ms - 34.6875).abs() < 1e-12);

        // 5 ms=240 samples 小于重采样器固定侧延迟 255 samples：即使 D_sys 很小也不可行。
        let err = system_budget_delay_budget(&cfg, 5.0, 0.0).unwrap_err();
        assert!(err.to_string().contains("resampler_side=255"), "{err}");

        // 参数非法必须拒绝，不能下溢成巨大预算。
        assert!(system_budget_delay_budget(&cfg, 60.0, -1.0).is_err());
        assert!(system_budget_delay_budget(&cfg, 60.0, 61.0).is_err());
        assert!(system_budget_delay_budget(&cfg, f64::NAN, 0.0).is_err());
    }

    #[test]
    fn gate_reports_failures_and_not_dirac() {
        let mut m = BandMetrics::default();
        m.name = "HF".into();
        m.rms_complex_err_db = 3.0;
        m.avg_mag_dev_mean_db = 1.5;
        m.mag_mean_abs_dev_db = 0.2;
        m.phase_rms_err_deg = 10.0;
        let gate = check_system_quality_gate(&[m]);
        assert!(!gate.passed);
        assert_eq!(gate.failures.len(), 2, "{:?}", gate.failures);
        assert!(check_system_quality_gate(&[]).failures[0].contains("空"));
    }

    #[test]
    fn candidate_joint_options_follow_candidate_taps() {
        let cfg = DualRateConfig::default();
        let mut base = JointOptions::from_config(&cfg);
        base.joint_rounds = 7;
        let mut cand = cfg.clone();
        cand.lf_taps = 96;
        cand.hf_taps = 256;
        let got = candidate_joint_options(&base, &cand);
        assert_eq!(got.lf_taps, 96);
        assert_eq!(got.hf_taps, 256);
        assert_eq!(got.joint_rounds, 7);
        assert_eq!(base.hf_taps, cfg.hf_taps);
    }

    #[test]
    fn selection_prefers_accepted_refinement_then_gated_baseline() {
        assert_eq!(
            select_candidate_choice(true, true),
            Some(SystemBudgetCandidateChoice::RefinedBlocks)
        );
        assert_eq!(
            select_candidate_choice(false, true),
            Some(SystemBudgetCandidateChoice::StandardJointBaseline)
        );
        assert_eq!(
            select_candidate_choice(true, false),
            Some(SystemBudgetCandidateChoice::RefinedBlocks)
        );
        assert_eq!(select_candidate_choice(false, false), None);
    }

    #[test]
    fn candidate_target_keeps_shape_and_aligns_delay() {
        let cfg = DualRateConfig::default();
        let target = TargetCurve {
            gain_db: vec![1.25; cfg.bins()],
            delay_samples: 777,
        };
        let got = candidate_target_with_delay(&target, 960);
        assert_eq!(got.delay_samples, 960);
        assert_eq!(got.gain_db, target.gain_db);
    }

    fn tiny_flat_fixture() -> (DualRateConfig, Crossover, PlantSet, TargetCurve, Weights) {
        use crate::linalg::Cx;
        use crate::model::PositionPlant;
        let cfg = DualRateConfig {
            nfft: 2048,
            lf_factor: 16,
            lf_taps: 64,
            hf_taps: 256,
            target_delay: 32,
            fc_hz: 200.0,
            ..DualRateConfig::default()
        };
        let freqs = cfg.freqs();
        let plants = PlantSet {
            positions: vec![PositionPlant {
                name: "single".into(),
                weight: 1.0,
                h: vec![vec![Cx::new(1.0, 0.0); freqs.len()]; 1],
            }],
            n_speakers: 1,
            n_inputs: 1,
            n_hf_speakers: 1,
            freqs: freqs.clone(),
            fs: cfg.fs,
        };
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let target = TargetCurve::flat(&freqs, 0.0, cfg.target_delay);
        let weights = Weights::default_for(&cfg);
        (cfg, xover, plants, target, weights)
    }

    #[test]
    fn selected_plan_export_recomputes_gate_and_refuses_forged_eligibility() {
        use crate::system_budget::SystemHfOptions;
        let (cfg, xover, plants, target, weights) = tiny_flat_fixture();
        let mut joint_opts = JointOptions::from_config(&cfg);
        joint_opts.joint_rounds = 1;
        let mut hf_opts = SystemHfOptions::default();
        hf_opts.max_iterations = 40;
        hf_opts.pre_window_samples = 0;
        hf_opts.log_abs_weight = 0.0;
        let opts = SystemBudgetSearchOptions {
            total_delay_ms: 10.0,
            other_stages_delay_ms: 0.0,
            candidate_system_delays_samples: vec![cfg.target_delay],
            candidate_hf_taps: vec![cfg.hf_taps],
            pre_window_samples: 0,
            max_outer_rounds: 1,
        };
        let outcome = search_system_budget(
            &plants,
            &cfg,
            &xover,
            &target,
            &weights,
            &joint_opts,
            &hf_opts,
            &opts,
        )
        .unwrap();
        assert!(
            outcome.selected_index.is_none(),
            "tiny fixture is intentionally gated out"
        );
        let export = PlanExportOptions {
            dac_routes: vec![0],
            main_taps: Some(32),
            input_channels: 1,
            fold_src: vec![0],
            ..PlanExportOptions::default()
        };
        let missing = std::env::temp_dir().join(format!(
            "khaen-selected-plan-must-not-exist-{}.plan",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&missing);
        assert!(write_selected_system_budget_plan(
            &missing, &outcome, &plants, &xover, &target, &export
        )
        .is_err());
        assert!(
            !missing.exists(),
            "unselected outcome must not create a plan"
        );

        // 伪造缓存标签：把未过门候选硬标 eligible/choice 并指定 selected_index。
        // 导出函数必须重新回代计算并再次质量门拒绝，不能信任这些字段。
        let mut forged = outcome.clone();
        forged.selected_index = Some(0);
        forged.candidates[0].eligible = true;
        forged.candidates[0].choice = Some(SystemBudgetCandidateChoice::StandardJointBaseline);
        let err = build_selected_system_budget_plan(&forged, &plants, &xover, &target, &export)
            .expect_err("forged eligibility must still fail recomputed gate")
            .to_string();
        assert!(err.contains("复核质量门"), "unexpected error: {err}");

        // 配置与候选声明 D_sys 不一致必须在回代/构建前拒绝。
        let mut tampered = forged.clone();
        tampered.candidates[0].config.target_delay += 1;
        let err = build_selected_system_budget_plan(&tampered, &plants, &xover, &target, &export)
            .expect_err("tampered target_delay must fail")
            .to_string();
        assert!(err.contains("target_delay"), "unexpected error: {err}");
        assert!(!missing.exists());
    }
}
