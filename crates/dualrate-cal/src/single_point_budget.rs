//! 单参考听位预算驱动的可控延迟混合相位 FIR 设计入口（库级一次调用）。
//!
//! 目标：调用方给出 1 个或多个测量位置的 PlantSet（参考听位由 `reference_position` 选出，
//! 通常为权重最大且并列取下标最小者）、目标/权重、**用户可配置的总数字延迟预算**以及其他数字阶段
//! 延迟（显式预算账本，不是设备实测），返回一份可用的 ABI v3 分叉支路 FIR 方案 + 滤波包 +
//! 结构化诊断。
//!
//! 用户硬要求（2026-12-31）：给定合法输入与总延迟预算，**至少要算出一个可用结果**；
//! 内部质量门（如 -40 dB/2 ms 预响应门）只用于排序与如实披露，不能当硬拒绝。
//! 因此本模块直接调用设计器预算搜索拿到全部候选（含不可行候选），优先选预算内且过内部门的
//! 候选；若都在内部门外，仍选预算内得分最优者导出方案并标注 `met_gate=false` 与未达标指标。
//! 只有非法输入（非有限/负预算、无位置、维度错等）才返回 `Err`；预算小到放不下
//! 任何候选时返回 `SinglePointStatus::BudgetInsufficient` 与所需最小延迟，不产出假方案。
//!
//! 复用现有组件：`khaen_designer::mixed_phase_budget::design_with_common_delay_budget`（预算
//! D_sys/taps/相位比例搜索）、`joint::run_joint_calibration`（LF MIMO + HF 联合校准；单点时
//! 空间方差退化为 0，但多低音在该测点的匹配/消驻波仍由 LF MIMO 完成）、
//! `export::build_plan` / `export::build_filter_package`（ABI v3 分叉支路 FIR 导出）。
//! 多点 PlantSet 时：LF MIMO 与 `system_metrics` 按 `PlantSet::position_weights()` 跨位置加权；
//! HF 支路原始 IR 只取参考听位（`build_branches` 用 `reference_position`），HF 残差幅度目标
//! 由 `robust_hf_target_points` 按跨位置功率平均后以参考听位归零。
//! 多设计位置时候选排序以“种子 LF + 候选实际 HF FIR”的模型预测逐座位混合相位折中总分
//! `weighted_cost_db + weighted_phase_cost_deg / 5` 为主分值（与最终 `multipoint_compromise`
//! 同一 20 Hz–20 kHz 频带与 reference=2.0/avg=0.5/worst=0.25 权重，相位项与设计器单点 lane
//! 得分同口径；内部质量门仍优先；单设计位置或评分失败回退旧的最差 HF lane 得分）；最终导出后
//! 用最终 LF/HF 重算报告，两者都只是模型预测，不是实测或 Dirac 合格结论。
//! 提供逐 HF lane 目标曲线（`request.hf_lane_targets`）时，HF 残差目标、lane_scales、
//! `system_metrics`/内部质量门/候选排序，以及 LF MIMO 联合校准种子/重解与固定预算 HF 下的
//! LF 重优化均按各 lane 分组目标评估（卫星输入逐 lane）；提供逐 sub lane 目标曲线
//! （`request.sub_lane_targets`）时，sub 输入的系统/LF 分支目标为 `S_j.complex·C_LP`（逐 sub
//! 分组），并贯通同一套联合校准种子/重解、system_metrics/内部质量门/候选排序；未提供时
//! 卫星/sub 全部沿用单一系统目标旧行为。
//! 这是固定架构与离散候选上的预测性设计，不是 Dirac 合格结论，也不做设备写入。

use anyhow::{anyhow, bail, Context, Result};

use khaen_designer::mixed_phase::{find_peak, TargetPoint};
use khaen_designer::mixed_phase_budget::{
    design_with_common_delay_budget, BudgetMixedPhaseRequest, BudgetOptimizerError, ChannelRole,
    CommonDelayCandidate, CommonDelayLaneInput, CommonDelaySolution,
};

use crate::crossover::Crossover;
use crate::export::{build_filter_package, build_plan, FilterPackage, PlanExportOptions};
use crate::hf_mixed_phase::{
    robust_hf_target_points_with_lane_targets, HfMixedPhaseLane, HfMixedPhaseOptions,
    HfMixedPhaseResult,
};
use crate::joint::{
    optimize_lf_with_fixed_hf_with_lane_and_sub_targets,
    run_joint_calibration_with_lane_and_sub_targets, JointOptions,
};
use crate::linalg::Fft;
use crate::metrics::{evaluate_system_with_lane_and_sub_targets, reference_position, BandMetrics};
use crate::model::{
    input_targets_with_lane_and_sub_targets, total_response, DualRateConfig, HfMode, HfSolution,
    LfSolution, PhaseMode, PlantSet, TargetCurve, Weights,
};
use crate::multipoint_compromise::{
    evaluate_multipoint_compromise_with_input_targets, CompromiseEmphasis,
    MultipointCompromiseReport, COMPROMISE_FULL_BAND_HZ,
};
use crate::selected_plan_time_domain::{
    acoustic_risk_excess_db, acoustic_risk_within_internal_line, prepare_plan_acoustic_risk_base,
    resampler_side_delay_samples, verify_prepared_plan_acoustic_risk_positions,
    verify_selected_plan_acoustic_positions_for_risk, worst_acoustic_risk,
    AcousticReferenceCheckOptions, AcousticReferenceReport, AcousticRiskPreparedBase,
    AcousticRiskWorst,
};

/// 默认候选 taps（HF 支路 FIR 抽头数），已验证策略 2048。
pub const DEFAULT_HF_TAPS: usize = 2048;
/// 默认系统目标延迟占可用预算比例（已验证策略 0.0625）。
pub const DEFAULT_DELAY_FRACTION: f64 = 0.0625;
/// 默认相位预算比例（已验证策略 0.75）。
pub const DEFAULT_PHASE_BUDGET_FRACTION: f64 = 0.75;
/// 多点折中的固定显式权重：用于最终报告/审计，也用于多设计位置下的候选排序
/// （以“种子 LF + 候选实际 HF FIR”的模型预测折中代价替代单点 HF 设计得分；
/// 参考位/皇帝位主锚优先，其他测点以加权平均与最差非参考位约束单座过拟合）。
/// 内部质量门仍是排序首要条件；不改门限，也不构成声学/Dirac 合格结论。
pub const MULTIPOINT_COMPROMISE_REPORT_EMPHASIS: CompromiseEmphasis = CompromiseEmphasis {
    reference: 2.0,
    other_weighted_average: 0.5,
    worst_other: 0.25,
};

/// 单个 HF 支路候选策略。
#[derive(Clone, Debug)]
pub struct SinglePointCandidate {
    /// 报告标签。
    pub label: String,
    /// HF 支路 FIR 抽头数（须 > 0 且 <= cfg.nfft）。
    pub taps: usize,
    /// 声明系统目标延迟 D_sys = floor(可用 FIR 预算 samples * delay_fraction)。
    pub delay_fraction: f64,
    /// 相位预算比例。
    pub phase_budget_fraction: f64,
    /// 前振铃门使用的 Dirac 角色时间窗（Main 2 ms / Support 5 ms / Sub 15 ms）。
    pub role: ChannelRole,
    /// 可选 LF 抽头覆盖（None = cfg.lf_taps）。
    pub lf_taps: Option<usize>,
}

impl SinglePointCandidate {
    /// 已验证的低延迟策略：taps 2048、延迟 fraction 0.0625、相位预算 0.75、Main。
    pub fn verified_default() -> Self {
        Self {
            label: "taps2048-d0.0625-p0.75".to_string(),
            taps: DEFAULT_HF_TAPS,
            delay_fraction: DEFAULT_DELAY_FRACTION,
            phase_budget_fraction: DEFAULT_PHASE_BUDGET_FRACTION,
            role: ChannelRole::Main,
            lf_taps: None,
        }
    }

    /// 较大延迟比例的回退策略：预算足够时给预算搜索更多 D_sys 空间。
    pub fn relaxed_delay() -> Self {
        Self {
            label: "taps2048-d0.5-p0.75".to_string(),
            taps: DEFAULT_HF_TAPS,
            delay_fraction: 0.5,
            phase_budget_fraction: DEFAULT_PHASE_BUDGET_FRACTION,
            role: ChannelRole::Main,
            lf_taps: None,
        }
    }
}

/// 单参考听位预算设计请求（支持 1 个或多个测量位置）。
#[derive(Clone, Debug)]
pub struct SinglePointBudgetRequest {
    /// 用户可配置的总数字延迟预算（ms，含 HF FIR、分频器/LF 重采样/保护/缓冲等其他阶段）。
    pub total_latency_budget_ms: f64,
    /// 调用方给出的其他数字阶段延迟合计（ms）。**这是预算账本，不是设备实测**；
    /// 重采样侧延迟由 `DualRateConfig` 自动计入，不要在此重复包含。
    pub other_stages_delay_ms: f64,
    /// 候选策略列表；空 = 默认少量网格（见 `default_candidates`）。
    pub candidates: Vec<SinglePointCandidate>,
    /// 内部预响应门限（负 dB，相对主峰）。仅用于排序/披露，不阻止返回 best-effort 方案。
    pub pre_ringing_threshold_db: f64,
    /// 可选联合校准轮数覆盖（None = JointOptions::from_config 默认值）。
    pub joint_rounds: Option<usize>,
    /// ABI v3 方案导出选项（DAC 路由/输入槽位/主带抽头等）。
    pub plan_options: PlanExportOptions,
    /// 可选逐 HF lane 目标曲线（长度必须等于 `n_hf_speakers`）。空 = 所有卫星 lane 共用
    /// `target`（旧行为）；非空时第 s 条 lane 的 HF 残差目标 `T_full − C_LP·H·W_LF` 用
    /// `hf_lane_targets[s]` 推导，且 `system_metrics`/内部质量门/候选排序、LF MIMO 种子/重解
    /// 与固定预算 HF 下的 LF 重优化按逐 lane 目标评估（卫星输入逐 lane；sub 输入按
    /// `sub_lane_targets`，未提供时为单一 `target`·C_LP）。
    pub hf_lane_targets: Vec<TargetCurve>,
    /// 可选逐 sub lane 目标曲线（长度必须等于 `n_inputs - n_hf_speakers`，按 sub 输入顺序）。
    /// 空 = sub 输入仍用单一系统目标 `target.complex·C_LP`（旧行为）；非空时第 j 个 sub 输入
    /// 的系统目标与 LF 分支目标均为 `sub_lane_targets[j].complex(cfg)·C_LP`（逐 sub 分组目标），
    /// 并贯通 LF MIMO 种子/重解、system_metrics/内部质量门/候选排序与 position_reports。
    pub sub_lane_targets: Vec<TargetCurve>,
    /// 可选逐 HF lane 角色（长度必须等于 HF 卫星 lane 数 `n_hf_speakers`）。空 = 所有 lane
    /// 沿用 `SinglePointCandidate.role`（旧行为）；非空时第 s 条 lane 的预响应时间窗取
    /// `hf_lane_roles[s].dirac_pre_ringing_window_ms()`（Main 2 ms / Support 5 ms / Sub 15 ms），
    /// 仅影响 HF lane 预响应门窗口；不改变优化目标、候选评分、噪声权重或内部阈值。
    pub hf_lane_roles: Vec<ChannelRole>,
}

impl Default for SinglePointBudgetRequest {
    fn default() -> Self {
        Self {
            total_latency_budget_ms: 200.0,
            other_stages_delay_ms: 20.0,
            candidates: Vec::new(),
            pre_ringing_threshold_db: -40.0,
            joint_rounds: None,
            plan_options: PlanExportOptions::default(),
            hf_lane_targets: Vec::new(),
            sub_lane_targets: Vec::new(),
            hf_lane_roles: Vec::new(),
        }
    }
}

/// 默认候选网格（少量、避免默认搜索无限慢）：已验证低延迟策略 + 大延迟回退。
///
/// 这是与预算无关的旧基线（低预算/显式兼容用）；空 `request.candidates` 时入口改用
/// `default_candidates_for_budget`，在大预算时追加更大 taps 的预算利用候选。
pub fn default_candidates() -> Vec<SinglePointCandidate> {
    vec![
        SinglePointCandidate::verified_default(),
        SinglePointCandidate::relaxed_delay(),
    ]
}

/// 预算感知默认候选网格里按预算放大 taps 的上限（性能约束）。
/// 默认 nfft=16384；taps=16384 的单次设计 FFT 为 32768 点明显更慢，
/// 因此默认网格最多用到 8192；更大的 taps 仍可由调用方显式 `candidates` 传入。
pub const BUDGET_AWARE_DEFAULT_MAX_TAPS: usize = 8192;
/// 默认候选网格最多追加的预算利用候选个数（性能约束：每个候选都跑完整预算搜索）。
pub const BUDGET_AWARE_DEFAULT_MAX_EXTRA_CANDIDATES: usize = 2;

/// 预算感知默认候选：旧两项基线（taps=2048）保持不变 + 按本次可用 FIR 预算追加较大 taps 候选。
///
/// 旧基线的 relaxed_delay（taps=2048, delay_fraction=0.5）在 `available_for_fir_samples * 0.5`
/// 超过 taps 时会被设计器跳过并逐半回退到更小 D_sys，大预算因此无法利用更多允许延迟。
/// 这里按比例 `[0.5, 0.25, 0.125]`（按顺序，最多追加
/// `BUDGET_AWARE_DEFAULT_MAX_EXTRA_CANDIDATES` 个）计算 `target = floor(available * fraction)`
/// （即该候选声明的 D_sys），取大于 target 的最小 2 的幂作为 taps，仅当：
/// `taps > DEFAULT_HF_TAPS`、`taps <= nfft`、`taps <= BUDGET_AWARE_DEFAULT_MAX_TAPS` 且
/// `target < nfft`（保证导出配置 target_delay < nfft 合法）时追加；
/// 这样设计器在该候选上不需要因 taps 上限回退，D_sys 随预算真实增长。
/// `available_for_fir_samples == 0` 或 `nfft == 0` 时仅返回旧基线（保持低预算/错误行为）。
pub fn default_candidates_for_budget(
    available_for_fir_samples: usize,
    nfft: usize,
) -> Vec<SinglePointCandidate> {
    let mut out = default_candidates();
    if available_for_fir_samples == 0 || nfft == 0 {
        return out;
    }
    let mut extra = 0usize;
    for fraction in [0.5_f64, 0.25_f64, 0.125_f64] {
        if extra >= BUDGET_AWARE_DEFAULT_MAX_EXTRA_CANDIDATES {
            break;
        }
        let target = ((available_for_fir_samples as f64) * fraction).floor() as usize;
        if target == 0 || target >= nfft {
            continue;
        }
        let Some(taps) = target
            .checked_add(1)
            .and_then(usize::checked_next_power_of_two)
        else {
            continue;
        };
        if taps <= DEFAULT_HF_TAPS
            || taps > nfft
            || taps > BUDGET_AWARE_DEFAULT_MAX_TAPS
            || out
                .iter()
                .any(|c| c.taps == taps && (c.delay_fraction - fraction).abs() <= f64::EPSILON)
        {
            continue;
        }
        out.push(SinglePointCandidate {
            label: format!("taps{taps}-d{fraction}-p{DEFAULT_PHASE_BUDGET_FRACTION}"),
            taps,
            delay_fraction: fraction,
            phase_budget_fraction: DEFAULT_PHASE_BUDGET_FRACTION,
            role: ChannelRole::Main,
            lf_taps: None,
        });
        extra += 1;
    }
    out
}

/// 结果状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SinglePointStatus {
    /// 预算内且内部质量门全部通过。
    MetGate,
    /// 预算内已产出可用方案，但内部质量门未全部通过（best-effort，如实披露）。
    BestEffortGateFailed,
    /// 预算放不下任何候选 FIR（不产出方案，给出所需最小延迟）。
    BudgetInsufficient,
}

/// 预算账本（samples 均为 48 kHz 域，除非注明）。
#[derive(Clone, Debug, serde::Serialize)]
pub struct SinglePointBudgetLedger {
    pub total_latency_budget_ms: f64,
    pub total_budget_samples_floor: usize,
    /// 调用方给出的其他阶段延迟（预算账本，非设备实测）。
    pub other_stages_delay_ms: f64,
    /// 重采样器固定侧延迟（48 kHz samples，由 DualRateConfig 的 taps_per_phase × lf_factor − 1 决定）。
    /// 本字段仅披露；`actual_total_delay_samples` 为名义 D_sys 口径，不含本延迟；导出 Plan 的
    /// host admission 会把本延迟计入整链延迟，daemon 路径据此复核并在超预算时重试。
    pub resampler_side_delay_samples: usize,
    pub other_stages_samples_ceil: usize,
    pub available_for_fir_samples: usize,
    pub system_target_delay_samples: Option<u32>,
    pub system_target_delay_ms: Option<f64>,
    /// 实际总延迟 = other_stages_samples + max_lane(IR 峰 + FIR 实际峰)。
    pub actual_total_delay_samples: Option<usize>,
    pub actual_total_delay_ms: Option<f64>,
    pub remaining_budget_samples: Option<usize>,
    /// 预算不足时给出的所需最小总延迟（samples/ms）；预算足够时为 None。
    pub minimum_required_total_delay_samples: Option<usize>,
    pub minimum_required_total_delay_ms: Option<f64>,
    pub note: String,
}

/// 单条 lane 内部质量门明细。
#[derive(Clone, Debug, serde::Serialize)]
pub struct SinglePointLaneGate {
    pub lane: usize,
    /// 该 lane 使用的角色窗口标签（main/support/sub；按 `request.hf_lane_roles` 或候选名义角色）。
    pub role: String,
    /// 该 lane 实际预响应时间窗（ms，取设计器 `pre_ringing.window_ms` 真值）。
    pub window_ms: f64,
    pub taps: usize,
    pub fir_delay_samples: u32,
    pub score: f64,
    pub feasible: bool,
    pub accepted: bool,
    pub passed: bool,
    pub pre_ringing_passed: bool,
    pub pre_peak_db: Option<f64>,
    pub pre_energy_db: Option<f64>,
    pub failures: Vec<String>,
}

/// 内部质量门披露。
#[derive(Clone, Debug, serde::Serialize)]
pub struct SinglePointGateReport {
    pub pre_ringing_threshold_db: f64,
    /// 所选候选名义角色（`SinglePointCandidate.role`）的窗口；逐 lane 实际窗口见
    /// `lane_gates[].window_ms` / `lane_gates[].role`，不要用本字段代替逐 lane 口径。
    pub window_ms: f64,
    pub worst_pre_peak_db: Option<f64>,
    pub worst_pre_energy_db: Option<f64>,
    /// 最差余量 = worst_pre_peak_db - threshold_db（<= 0 表示未超门限）。
    pub worst_pre_margin_db: Option<f64>,
    pub lane_gates: Vec<SinglePointLaneGate>,
    pub failed_lanes: Vec<usize>,
    pub failed_reasons: Vec<String>,
    pub met_gate: bool,
    /// 门未通过时必须如实披露的条项。
    pub disclosed: Vec<String>,
}

/// 单个候选（策略 × 声明 D_sys）的评估报告，含不可行/超预算候选，供排序核对。
#[derive(Clone, Debug, serde::Serialize)]
pub struct SinglePointCandidateReport {
    pub index: usize,
    pub strategy_index: usize,
    pub label: String,
    pub taps: usize,
    pub delay_fraction: f64,
    pub phase_budget_fraction: f64,
    /// 角色标签：请求未提供 `hf_lane_roles` 时为候选名义角色（main/support/sub）；
    /// 提供逐 lane 角色时为 `per_lane`（逐 lane 实际角色见 gate.lane_gates[].role）。
    pub role: String,
    pub feasible: bool,
    pub met_gate: bool,
    pub within_budget: bool,
    /// 原设计器最差 HF lane 得分（保持既有字段语义，用于追溯）。
    pub score: f64,
    /// 候选排序使用的主分值：单设计位置或未启用多点折中排序时等于 `score`；
    /// 多设计位置折中排序成功时为其模型预测混合相位折中总分
    /// `weighted_cost_db + weighted_phase_cost_deg / 5`（越低越好）；排序在 met_gate 后
    /// 还会先比较 acoustic_risk_worst 是否在内部 -40 dB 评价线内，再比较本分值。
    pub objective_score: f64,
    /// 多设计位置候选评价得到的幅度折中代价（dB，仅由 magnitude_mean_abs_dev_db 合成；
    /// 越低越好；仅在评分成功的候选上出现，保持原统计口径）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multipoint_compromise_cost_db: Option<f64>,
    /// 多设计位置候选评价得到的相位加权代价（度，越低越好；仅在评分成功的候选上出现）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multipoint_compromise_phase_cost_deg: Option<f64>,
    /// 多设计位置候选排序实际使用的混合相位总分（幅度代价 + 相位代价 / 5，越低越好）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multipoint_ranking_score: Option<f64>,
    /// 多设计位置候选评价用的种子 LF + 候选 HF 声学时域风险最差摘要（内部 -40 dB 仅候选评价/披露；不改 met_gate，不是 Dirac 合格结论）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acoustic_risk_worst: Option<AcousticRiskWorst>,
    /// 候选排序实际使用的内部声学风险线判定：有最差摘要且峰/能量均不超过内部 -40 dB 线时为
    /// Some(true)，超线为 Some(false)；未参与候选评价/无摘要为 None（不参与排序）。仅内部候选
    /// 评价披露，不是 Dirac 认证，不改 met_gate/资格。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multipoint_acoustic_risk_within_internal_line: Option<bool>,
    /// 候选声学风险相对内部峰/能量线的最大超出量（dB；线内为 0，线外 >0）。多点候选在均未
    /// 过内部线时先按本值升序再比较折中总分；无摘要为 None 不序列化，不是 Dirac 认证。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multipoint_acoustic_risk_excess_db: Option<f64>,
    pub system_target_delay_samples: Option<u32>,
    pub actual_total_delay_samples: Option<usize>,
    pub actual_total_delay_ms: Option<f64>,
    pub worst_pre_peak_db: Option<f64>,
    pub worst_pre_energy_db: Option<f64>,
    pub selected: bool,
    pub reason: String,
}

/// 单参考听位预算设计结果（Clone/Debug，含 plan 字节与摘要所需字段）。
#[derive(Clone, Debug)]
pub struct SinglePointBudgetOutcome {
    pub status: SinglePointStatus,
    /// 内部质量门（-40 dB/2 ms 等）全部通过；best-effort 时必为 false。
    pub met_gate: bool,
    /// 已产出方案但内部质量门未过。
    pub best_effort: bool,
    /// 预算账本与真实占用。
    pub budget: SinglePointBudgetLedger,
    /// 对齐后的配置（target_delay = 所选 D_sys，hf_taps = 候选 taps）；导出方案用的就是这份。
    pub config: DualRateConfig,
    /// 选中的 HF 预算结果（含逐 lane 设计、预算候选、内部质量门）。
    pub hf: Option<HfMixedPhaseResult>,
    /// 联合校准的 LF MIMO 解（LF MIMO 始终开启）。
    pub lf: Option<LfSolution>,
    /// ABI v3 方案字节（仅预算足够时 Some）。
    pub plan_bytes: Option<Vec<u8>>,
    /// 滤波包（JSON 导出用，可不落盘直接序列化）。
    pub filter_package: Option<FilterPackage>,
    /// 替换 HF 后重算的四频带指标（模型预测，非实测）。
    pub system_metrics: Vec<BandMetrics>,
    /// 内部质量门逐 lane 明细与披露。
    pub gate: SinglePointGateReport,
    /// 全部候选评估（含不可行/超预算/未选），供调用方核对排序。
    pub candidates: Vec<SinglePointCandidateReport>,
    /// 选中候选在 `candidates` 中的下标（若产出方案）。
    pub selected_candidate: Option<usize>,
    /// 逐 lane HF 绝对增益（robust_hf_target_points 返回的 1 kHz |W_t|）。
    /// 已乘到导出 HF FIR 系数与 lane 元数据；空表示未产出方案。
    pub hf_lane_scales: Vec<f64>,
    /// 最终 LF MIMO 解的求解器最大 |W| 增益（dB，口径同 `FixedHfLfOptimization::max_gain_db`，
    /// 在 LF MIMO cap_band 内对所有扬声器/输入列取最大）。无 LF 解（BudgetInsufficient）时为 None。
    pub lf_max_gain_db: Option<f64>,
    /// 最终 LF 解确定后，是否用最终残差目标重跑 1 次 HF 候选设计（0/1）。
    pub hf_refine_iterations: usize,
    /// `khaen-hf-budget-report/v1` 结构化诊断。
    pub hf_budget_report: Option<serde_json::Value>,
    /// 本次设计始终使用联合校准 + LF MIMO。
    pub lf_mimo_enabled: bool,
    /// 多点（>=2 位置）时按最终导出 LF/HF 的模型预测 TotalResponse 计算的逐座位折中报告，
    /// 含逐座位幅度/相位/复误差、参考位、其他加权平均、最差非参考位与显式权重代价。
    /// 权重见 `MULTIPOINT_COMPROMISE_REPORT_EMPHASIS`；多设计位置时候选排序也使用同一权重
    /// 公式的种子 LF + 候选 HF 预测代价；不改变内部质量门/资格判断；
    /// 仅覆盖参与优化的 design 位置（validate/holdout 见 position_reports）。
    /// 单点（1 位置）或评估失败时为 None（失败原因追加到 `notes`，不使合法预算设计失败）。
    pub multipoint_compromise: Option<MultipointCompromiseReport>,
    /// 多设计位置（>=2）时按最终导出 LF/HF + plant IR 的模型预测时域响应，逐座位计算声学时域风险；
    /// 各 HF 输入 lane 使用其角色峰前窗（main 2 ms / support 5 ms / 任一 Sub 15 ms）；
    /// sub 输入使用 15 ms 窗；每输入声道为总输出响应（HF 输入=LF 汇总+对应 HF；sub 输入=LF 支路汇总）。
    /// channels[].role 标注 HF lane 的 main/support 角色或 sub 输入。
    /// 含 plant 传播/房间到达，不是数字延迟预算、不是实测、不是 Dirac 合格结论；
    /// 未按单只扬声器隔离输出（sub 输入为 LF 汇总响应，不单独隔离某只超低音输出）。
    /// 单设计位置或计算失败时为 None（失败原因写 notes，不使合法设计失败）。
    pub multipoint_acoustic_risk: Option<Vec<AcousticReferenceReport>>,
    /// `multipoint_acoustic_risk` 的最差峰前幅度/能量摘要（索引为报告内位置顺序）；
    /// 只披露，不参与候选排序/预算/内部质量门/资格判断；风险报告未生成时为 None。
    pub multipoint_acoustic_risk_worst: Option<AcousticRiskWorst>,
    pub notes: Vec<String>,
}

struct BranchData {
    ir: Vec<f64>,
    peak: usize,
}

/// 构建各 HF 卫星支路的原始 IR（`C_HP · H_ref`）。
///
/// 多点 PlantSet 时这里只取 `reference_position(plants)` 指向的参考听位（权重最大者，
/// 并列取下标最小；全 0 权重取 0），与 `derive_hf_lane_targets` / `robust_hf_target_points`
/// 的 `position` 参数同口径：HF 残差目标的输出幅度按该参考听位 1 kHz 归零，但目标幅度本身
/// 是跨全部位置的加权功率平均。跨位置权重不在这里展开，由 LF MIMO、HF 目标推导与
/// `evaluate_system` 按 `position_weights()` 统一处理。
fn build_branches(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
) -> Result<Vec<BranchData>> {
    let freqs = cfg.freqs();
    let bins = freqs.len();
    let (_c_lp, c_hp) = xover.responses(&freqs);
    let fft = Fft::new(cfg.nfft);
    let n_hf = plants.n_hf_speakers;
    let ref_pos = reference_position(plants);
    let mut out = Vec::with_capacity(n_hf);
    for s in 0..n_hf {
        let branch: Vec<_> = (0..bins)
            .map(|k| c_hp[k] * plants.positions[ref_pos].h[s][k])
            .collect();
        let ir = fft.irfft(&branch);
        let peak = find_peak(&ir);
        out.push(BranchData { ir, peak });
    }
    Ok(out)
}

/// 单个策略的评估结果。
struct StrategyEval {
    strategy_index: usize,
    candidate: SinglePointCandidate,
    solution: Option<CommonDelaySolution>,
}

fn search_strategy(
    cfg: &DualRateConfig,
    branches: &[BranchData],
    lane_targets: &[Vec<TargetPoint>],
    strategy_index: usize,
    candidate: &SinglePointCandidate,
    total_ms: f64,
    other_ms: f64,
    pre_ringing_threshold_db: f64,
    hf_lane_roles: &[ChannelRole],
) -> Result<StrategyEval> {
    let spec = HfMixedPhaseOptions::default().spec;
    // 目标覆盖全可听频段 20 Hz–20 kHz，不预设 500 Hz 起点。
    let band_hz = [20.0, 20_000.0];
    let mut request =
        BudgetMixedPhaseRequest::new(total_ms, vec![candidate.taps], band_hz, candidate.role);
    request.other_stages_delay_ms = other_ms;
    request.fs = cfg.fs;
    request.delay_fractions = vec![candidate.delay_fraction];
    request.phase_budget_fractions = vec![candidate.phase_budget_fraction];
    request.pre_ringing_threshold_db = pre_ringing_threshold_db;
    request.boost_db = spec.boost_db;
    request.cut_db = spec.cut_db;
    request.smooth_oct = spec.smooth_oct;
    request.eval_smooth_oct = spec.eval_smooth_oct;
    if lane_targets.len() != branches.len() {
        bail!(
            "HF 逐 lane 目标数 {} 必须等于 HF lane 数 {}",
            lane_targets.len(),
            branches.len()
        );
    }
    let lane_inputs: Vec<CommonDelayLaneInput<'_>> = branches
        .iter()
        .enumerate()
        .map(|(s, b)| CommonDelayLaneInput {
            ir: &b.ir,
            peak: b.peak,
            target: &lane_targets[s],
            role: hf_lane_roles.get(s).copied().unwrap_or(candidate.role),
        })
        .collect();
    // 预算模式必须保证每条 lane 的 FIR 实际峰严格等于声明的共同系统延迟 D_sys。
    // 全频（20 Hz–20 kHz）目标下，某个 ORIGINAL delay_fraction 可能无法满足峰值约束
    // （设计器会返回 peak_index != fir_delay 的候选）；此时按 1/2、1/4… 回退搜索
    // 更小的 D_sys，并把所有候选保留在同一解里交给上层按“峰值一致”过滤。
    let mut fractions = vec![candidate.delay_fraction];
    for k in 1..=4 {
        let f = candidate.delay_fraction * 0.5f64.powi(k);
        if f >= 0.03 {
            fractions.push(f);
        }
    }
    let mut merged: Option<CommonDelaySolution> = None;
    for frac in fractions {
        request.delay_fractions = vec![frac];
        let sol = match design_with_common_delay_budget(&lane_inputs, &request) {
            Ok(s) => s,
            Err(BudgetOptimizerError::NoDesign(_)) => continue,
            Err(BudgetOptimizerError::InvalidRequest(msg)) => {
                bail!("候选 {} 预算请求非法：{msg}", candidate.label)
            }
        };
        let consistent = sol.candidates.iter().any(|c| {
            !c.lanes.is_empty()
                && c.lanes
                    .iter()
                    .all(|l| l.design.ringing.peak_index == l.fir_delay_samples as usize)
        });
        let consistent_selected = sol
            .candidates
            .iter()
            .find(|c| {
                !c.lanes.is_empty()
                    && c.lanes
                        .iter()
                        .all(|l| l.design.ringing.peak_index == l.fir_delay_samples as usize)
            })
            .cloned();
        match &mut merged {
            None => {
                let mut m = sol;
                if let Some(sel) = consistent_selected {
                    m.selected = sel.clone();
                    m.feasible = sel.feasible;
                }
                merged = Some(m);
            }
            Some(m) => {
                m.candidates.extend(sol.candidates.clone());
                if let Some(sel) = consistent_selected {
                    m.selected = sel.clone();
                    m.feasible = sel.feasible;
                }
            }
        }
        if consistent {
            break;
        }
    }
    let solution = merged;
    Ok(StrategyEval {
        strategy_index,
        candidate: candidate.clone(),
        solution,
    })
}

/// 预算不足时的“最小所需总延迟”选择：有可行且峰值一致的候选时，用这些候选的最小实际
/// 延迟（真正能容纳的方案）；一个可行候选都没有时才退回分支 IR 峰导出的理论相位下界。
fn minimum_feasible_candidate_delay_samples(
    candidates: impl Iterator<Item = (usize, bool)>,
    theoretical_phase_bound: Option<usize>,
) -> Option<usize> {
    let feasible_min = candidates
        .filter_map(|(delay_samples, feasible)| feasible.then_some(delay_samples))
        .min();
    feasible_min.or(theoretical_phase_bound)
}

/// 多点候选排序键：内部质量门优先，其次声学风险是否在内部 -40 dB 评价线内，
/// 均未过线时先比较相对内部线的最大峰/能量超出量（dB，越小越接近线内），再比较折中代价、
/// 实际总延迟、策略顺序；线内候选超出量为 0，排序与既有口径一致。仅候选评价，不改变 met_gate/资格。
fn multipoint_candidate_sort_key(
    met_gate: bool,
    acoustic_within_internal_line: bool,
    acoustic_risk_excess_db: f64,
    objective_score: f64,
    actual_samples: usize,
    strategy_index: usize,
) -> (bool, bool, f64, f64, usize, usize) {
    (
        !met_gate,
        !acoustic_within_internal_line,
        acoustic_risk_excess_db,
        objective_score,
        actual_samples,
        strategy_index,
    )
}

/// 用当前 LF 解推导 HF 支路应补的残差目标（逐 lane）：`T_full − C_LP·H·W_LF`，
/// 以参考听位 1 kHz 归零并限制在 `weights.hf_max_gain_db` 内；目标频段固定 20 Hz–20 kHz。
fn derive_hf_lane_targets(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    lf: &LfSolution,
    target: &TargetCurve,
    hf_lane_targets: &[TargetCurve],
    weights: &Weights,
) -> Result<(Vec<Vec<TargetPoint>>, Vec<f64>)> {
    let position = reference_position(plants);
    let (lane_targets, lane_scales) = robust_hf_target_points_with_lane_targets(
        plants,
        cfg,
        xover,
        lf,
        target,
        hf_lane_targets,
        position,
        weights.hf_max_gain_db,
        [20.0, 20_000.0],
    )
    .context("由 LF 解推导稳健 HF 残差目标失败")?;
    if lane_scales.len() != lane_targets.len() {
        bail!(
            "HF 逐 lane 增益数 {} 必须等于 HF 逐 lane 目标数 {}",
            lane_scales.len(),
            lane_targets.len()
        );
    }
    if lane_scales.iter().any(|s| !s.is_finite() || *s <= 0.0) {
        bail!("HF 逐 lane 增益必须全为有限正数");
    }
    Ok((lane_targets, lane_scales))
}

/// 把逐 lane 绝对增益（线性幅度）乘到混合相位设计上。
/// 只做标量缩放：系数、峰值、绝对幅度残差随幅度变化；相位/相对旁瓣/峰值位置不变。
fn scale_mixed_phase_design(
    scale: f64,
    design: &mut khaen_designer::mixed_phase::MixedPhaseDesign,
) {
    if (scale - 1.0).abs() <= f64::EPSILON {
        return;
    }
    for c in &mut design.coeffs {
        *c *= scale;
    }
    design.peak_abs *= scale;
    design.ringing.peak_abs *= scale;
    design.sum_coeffs *= scale;
    let db = 20.0 * scale.log10();
    design.max_mag_error_db += db;
    design.rms_error_db += db;
    design.predicted.band_mag_rms_db += db;
    design.predicted.band_mag_max_abs_db += db;
    for row in &mut design.predicted.rows {
        row.mag_err_db += db;
    }
}

fn float_slices_close(a: &[f64], b: &[f64], tol: f64) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| (x - y).abs() <= tol)
}

fn lf_solutions_close(a: &LfSolution, b: &LfSolution, tol: f64) -> bool {
    a.taps == b.taps
        && a.filters.len() == b.filters.len()
        && a.filters
            .iter()
            .zip(&b.filters)
            .all(|(left_rows, right_rows)| {
                left_rows.len() == right_rows.len()
                    && left_rows
                        .iter()
                        .zip(right_rows)
                        .all(|(left, right)| float_slices_close(left, right, tol))
            })
}

fn hf_solutions_close(a: &HfSolution, b: &HfSolution, tol: f64) -> bool {
    a.mode == b.mode
        && a.phase == b.phase
        && a.fir.len() == b.fir.len()
        && a.fir
            .iter()
            .zip(&b.fir)
            .all(|(left, right)| float_slices_close(left, right, tol))
        && a.peq.len() == b.peq.len()
        && a.peq.iter().zip(&b.peq).all(|(left, right)| {
            left.len() == right.len()
                && left.iter().zip(right).all(|(x, y)| {
                    (x.fc_hz - y.fc_hz).abs() <= tol
                        && (x.q - y.q).abs() <= tol
                        && (x.gain_db - y.gain_db).abs() <= tol
                })
        })
}

/// 外层迭代是否真正改变了导出 LF 或 HF 解（容差 1e-12）；完全一致时不计为采用。
fn refine_solutions_differ(
    old_lf: &LfSolution,
    old_hf: &HfSolution,
    new_lf: &LfSolution,
    new_hf: &HfSolution,
) -> bool {
    let tol = 1e-12;
    !(lf_solutions_close(old_lf, new_lf, tol) && hf_solutions_close(old_hf, new_hf, tol))
}

fn lane_met_gate(l: &khaen_designer::mixed_phase_budget::CommonDelayLaneCandidate) -> bool {
    l.feasible && l.design.accepted && l.design.passed && l.pre_ringing.passed
}

/// 角色标签（main/support/sub）；设计器 ChannelRole 本身不实现 Serialize。
fn channel_role_label(role: ChannelRole) -> &'static str {
    match role {
        ChannelRole::Main => "main",
        ChannelRole::Support => "support",
        ChannelRole::Sub => "sub",
    }
}

/// 逐 HF lane 有效角色：提供 `hf_lane_roles` 时按 lane 取角色，否则全部回退到候选名义角色。
fn effective_hf_lane_roles(
    hf_lane_roles: &[ChannelRole],
    n_hf: usize,
    fallback: ChannelRole,
) -> Vec<ChannelRole> {
    (0..n_hf)
        .map(|s| hf_lane_roles.get(s).copied().unwrap_or(fallback))
        .collect()
}

/// 多点声学时域风险选项：HF lane 按有效角色窗（main 2 ms/support 5 ms/任一 Sub 15 ms），
/// 其余 sub 输入用 15 ms；并给每个输入声道标 main/support/sub 角色。
fn multipoint_acoustic_risk_options(
    cfg: &DualRateConfig,
    n_inputs: usize,
    lane_roles: &[ChannelRole],
) -> AcousticReferenceCheckOptions {
    let mut options = AcousticReferenceCheckOptions::for_config(cfg);
    let role_window = |role: ChannelRole| -> usize {
        ((role.dirac_pre_ringing_window_ms() / 1000.0 * cfg.fs).round() as usize).max(1)
    };
    let mut windows: Vec<usize> = lane_roles.iter().map(|&role| role_window(role)).collect();
    while windows.len() < n_inputs {
        windows.push(role_window(ChannelRole::Sub));
    }
    options.channel_pre_window_samples = windows;
    let mut labels: Vec<String> = lane_roles
        .iter()
        .map(|&role| channel_role_label(role).to_string())
        .collect();
    while labels.len() < n_inputs {
        labels.push(channel_role_label(ChannelRole::Sub).to_string());
    }
    options.channel_role_labels = labels;
    options
}

/// 多点外层迭代声学风险守卫：原解与新解都在内部 -40 dB 评价线内时，允许最差峰前幅度/能量
/// 在内部线内变化（此时仍由多点折中总分、Full/分带误差与质量门守卫约束是否采用）；
/// 否则要求新解最差峰前幅度与能量均不得劣于原解（容差 1e-9 dB）。非有限一律不可接受；
/// 仅内部采用决策/披露，不是 Dirac 合格判定，也不改变任何对外门控/资格。
fn acoustic_risk_not_worse(old: &AcousticRiskWorst, new: &AcousticRiskWorst) -> bool {
    let both_finite = old.worst_pre_peak_db.is_finite()
        && old.worst_pre_energy_db.is_finite()
        && new.worst_pre_peak_db.is_finite()
        && new.worst_pre_energy_db.is_finite();
    if !both_finite {
        return false;
    }
    let old_within = acoustic_risk_within_internal_line(old);
    let new_within = acoustic_risk_within_internal_line(new);
    if old_within && new_within {
        return true;
    }
    new.worst_pre_peak_db <= old.worst_pre_peak_db + 1e-9
        && new.worst_pre_energy_db <= old.worst_pre_energy_db + 1e-9
}

/// 外层 HF/LF 迭代采用条件（全条件满足才采用）；抽出便于单测风险守卫可独立否决。
fn outer_refine_adoption_acceptable(
    full_ok: bool,
    multipoint_guard_ok: bool,
    risk_guard_ok: bool,
    band_ok: bool,
    gate_guard_ok: bool,
) -> bool {
    full_ok && multipoint_guard_ok && risk_guard_ok && band_ok && gate_guard_ok
}

/// 多点外层迭代折中守卫：混合相位折中总分（幅度加权代价 + 相位加权代价/5）不得劣化
/// （容差 1e-9）；任一字段非有限视为不可接受。仅内部采用决策/披露，不是 Dirac 合格判定。
fn multipoint_mixed_score_not_worse(
    old_magnitude_db: f64,
    old_phase_deg: f64,
    old_total: f64,
    new_magnitude_db: f64,
    new_phase_deg: f64,
    new_total: f64,
) -> bool {
    old_magnitude_db.is_finite()
        && old_phase_deg.is_finite()
        && old_total.is_finite()
        && new_magnitude_db.is_finite()
        && new_phase_deg.is_finite()
        && new_total.is_finite()
        && new_total <= old_total + 1e-9
}

struct AssembledBudgetHf {
    hf_solution: HfSolution,
    hf_result: HfMixedPhaseResult,
    lane_gates: Vec<SinglePointLaneGate>,
    warnings: Vec<String>,
    met_gate: bool,
    actual_samples: usize,
    worst_pre_peak: Option<f64>,
    worst_pre_energy: Option<f64>,
}

/// 候选排序评价用的轻量 HF 组装：只按 lane_scales 缩放选中候选的 FIR 系数，
/// 不克隆整份 `CommonDelaySolution`、不构造逐 lane 门/诊断/预算报告（评价结果变量随后丢弃）。
fn assemble_candidate_hf_solution(
    solution: &CommonDelaySolution,
    selected_candidate_idx: usize,
    lane_scales: &[f64],
) -> Result<HfSolution> {
    let selected = solution
        .candidates
        .get(selected_candidate_idx)
        .context("多点候选排序：候选下标越界")?;
    let n_hf = selected.lanes.len();
    let mut fir: Vec<Vec<f64>> = Vec::with_capacity(n_hf);
    for (s, lane_candidate) in selected.lanes.iter().enumerate() {
        let mut design = lane_candidate.design.clone();
        let scale = *lane_scales.get(s).context("多点候选排序：缺少 lane 增益")?;
        scale_mixed_phase_design(scale, &mut design);
        if design.coeffs.len() != lane_candidate.taps {
            bail!(
                "HF 预算 lane {s} 返回 {} taps，期望 {}",
                design.coeffs.len(),
                lane_candidate.taps
            );
        }
        fir.push(design.coeffs.clone());
    }
    Ok(HfSolution {
        mode: HfMode::Fir,
        phase: PhaseMode::Mixed,
        fir,
        peq: vec![Vec::new(); n_hf],
    })
}

type MultipointCandidateEvaluation = Result<(f64, f64, f64, AcousticRiskWorst)>;

#[allow(clippy::too_many_arguments)]
fn evaluate_multipoint_candidate(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    request: &SinglePointBudgetRequest,
    seed_lf: &LfSolution,
    lane_scales: &[f64],
    risk_base: &AcousticRiskPreparedBase,
    solution: &CommonDelaySolution,
    candidate_index_in_solution: usize,
    candidate_spec: &SinglePointCandidate,
    system_target_delay_samples: u32,
) -> MultipointCandidateEvaluation {
    let selected_d = system_target_delay_samples as usize;
    let mut candidate_cfg = cfg.clone();
    candidate_cfg.target_delay = selected_d;
    candidate_cfg.hf_taps = candidate_spec.taps;
    let roles = effective_hf_lane_roles(
        &request.hf_lane_roles,
        plants.n_hf_speakers,
        candidate_spec.role,
    );
    let assembled =
        assemble_candidate_hf_solution(solution, candidate_index_in_solution, lane_scales)?;
    let total = total_response(plants, seed_lf, &assembled, xover, &candidate_cfg)?;
    let input_targets = input_targets_with_lane_and_sub_targets(
        plants,
        &candidate_cfg,
        xover,
        target,
        &request.hf_lane_targets,
        &request.sub_lane_targets,
    )?;
    let report = evaluate_multipoint_compromise_with_input_targets(
        &candidate_cfg,
        plants,
        &total,
        &input_targets,
        COMPROMISE_FULL_BAND_HZ,
        &MULTIPOINT_COMPROMISE_REPORT_EMPHASIS,
    )?;
    if !report.weighted_cost_db.is_finite() {
        bail!("多点折中代价非有限");
    }
    if !report.weighted_phase_cost_deg.is_finite() || !report.weighted_total_score.is_finite() {
        bail!("多点相位折中代价或混合总分非有限");
    }
    let risk_options = multipoint_acoustic_risk_options(&candidate_cfg, plants.n_inputs, &roles);
    let risk_reports = verify_prepared_plan_acoustic_risk_positions(
        risk_base,
        plants,
        &candidate_cfg,
        xover,
        seed_lf,
        &assembled,
        &risk_options,
    )?;
    let acoustic_worst =
        worst_acoustic_risk(&risk_reports).context("多点候选声学风险最差摘要为空")?;
    Ok((
        report.weighted_cost_db,
        report.weighted_phase_cost_deg,
        report.weighted_total_score,
        acoustic_worst,
    ))
}

/// 组装预算 HF 结果（应用 lane_scales、检查 lane 峰值与声明 D_sys 一致、计算门/警告）。
/// `solution.selected` 必须已指向要导出的 lane 候选；`selected_candidate_idx` 是同一候选在
/// `solution.candidates` 中的下标（保证选中解与候选报告按同一增益缩放）。
#[allow(clippy::too_many_arguments)]
fn assemble_budget_hf(
    mut solution: CommonDelaySolution,
    selected_candidate_idx: usize,
    lane_scales: &[f64],
    branches: &[BranchData],
    selected_d: usize,
    other_stages_samples: usize,
    pre_ringing_threshold_db: f64,
    lane_roles: &[ChannelRole],
    n_hf: usize,
) -> Result<AssembledBudgetHf> {
    let selected = solution.selected.clone();
    let mut fir: Vec<Vec<f64>> = Vec::with_capacity(n_hf);
    let mut lanes_out: Vec<HfMixedPhaseLane> = Vec::with_capacity(n_hf);
    let mut lane_gates: Vec<SinglePointLaneGate> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    for (s, lane_candidate) in selected.lanes.iter().enumerate() {
        let mut design = lane_candidate.design.clone();
        // 混合相位设计器只匹配相对形状（1 kHz 归零）；逐 lane 绝对增益由
        // robust_hf_target_points 的 lane_scales（1 kHz |W_t|）给出，必须乘到 FIR。
        scale_mixed_phase_design(lane_scales[s], &mut design);
        if design.coeffs.len() != lane_candidate.taps {
            bail!(
                "HF 预算 lane {s} 返回 {} taps，期望 {}",
                design.coeffs.len(),
                lane_candidate.taps
            );
        }
        let branch_peak = branches.get(s).map(|b| b.peak).unwrap_or(0);
        if design.ringing.peak_index != lane_candidate.fir_delay_samples as usize {
            warnings.push(format!(
                "lane {s} FIR 实际峰 {} 与声明 D={} 不一致；共同系统延迟可能偏移",
                design.ringing.peak_index, lane_candidate.fir_delay_samples
            ));
        }
        let actual_peak = branch_peak + design.ringing.peak_index;
        if actual_peak > selected_d {
            warnings.push(format!(
                "lane {s} 实际输出位置 {actual_peak} > 声明 D_sys={selected_d}"
            ));
        }
        fir.push(design.coeffs.clone());
        let feasible = lane_candidate.feasible;
        let accepted = design.accepted;
        let passed = design.passed;
        let pre_pass = lane_candidate.pre_ringing.passed;
        let pre_peak = lane_candidate.pre_ringing.outside_window_peak_db;
        let pre_energy = lane_candidate.pre_ringing.outside_window_energy_db;
        if !pre_pass {
            warnings.push(format!(
                "lane {s} 预响应未过内部 {} dB/{} ms 门：outside_window_peak={:?} dB，energy={:?} dB",
                pre_ringing_threshold_db,
                lane_candidate.pre_ringing.window_ms,
                pre_peak,
                pre_energy
            ));
        }
        if !accepted || !passed {
            let failures = if design.failures.is_empty() {
                "accepted=false/passed=false（设计器未给出明细）".to_string()
            } else {
                design.failures.join("; ")
            };
            warnings.push(format!("lane {s} 混合相位质量门未过：{failures}"));
        }
        lane_gates.push(SinglePointLaneGate {
            lane: s,
            role: channel_role_label(lane_roles.get(s).copied().unwrap_or(ChannelRole::Main))
                .to_string(),
            window_ms: lane_candidate.pre_ringing.window_ms,
            taps: lane_candidate.taps,
            fir_delay_samples: lane_candidate.fir_delay_samples,
            score: lane_candidate.score,
            feasible,
            accepted,
            passed,
            pre_ringing_passed: pre_pass,
            pre_peak_db: pre_peak,
            pre_energy_db: pre_energy,
            failures: design.failures.clone(),
        });
        lanes_out.push(HfMixedPhaseLane { speaker: s, design });
    }
    for lane_candidate in &mut solution.selected.lanes {
        if let Some(scale) = lane_scales.get(lane_candidate.lane) {
            scale_mixed_phase_design(*scale, &mut lane_candidate.design);
        }
    }
    if let Some(sel) = solution.candidates.get_mut(selected_candidate_idx) {
        for lane_candidate in &mut sel.lanes {
            if let Some(scale) = lane_scales.get(lane_candidate.lane) {
                scale_mixed_phase_design(*scale, &mut lane_candidate.design);
            }
        }
    }
    let hf_solution = HfSolution {
        mode: HfMode::Fir,
        phase: PhaseMode::Mixed,
        fir,
        peq: vec![Vec::new(); n_hf],
    };
    let hf_result = HfMixedPhaseResult {
        solution: hf_solution.clone(),
        lanes: lanes_out,
        budget: Some(solution.clone()),
        support_fallback: None,
    };
    let worst_pre_peak = selected
        .lanes
        .iter()
        .filter_map(|l| l.pre_ringing.outside_window_peak_db)
        .fold(None::<f64>, |acc, v| Some(acc.map_or(v, |a: f64| a.max(v))));
    let worst_pre_energy = selected
        .lanes
        .iter()
        .filter_map(|l| l.pre_ringing.outside_window_energy_db)
        .fold(None::<f64>, |acc, v| Some(acc.map_or(v, |a: f64| a.max(v))));
    let max_output = selected
        .lanes
        .iter()
        .map(|l| {
            let branch_peak = branches.get(l.lane).map(|b| b.peak).unwrap_or(0);
            branch_peak + l.design.ringing.peak_index
        })
        .max()
        .unwrap_or(0);
    let actual_samples = max_output.saturating_add(other_stages_samples);
    let met_gate = selected.feasible && selected.lanes.iter().all(lane_met_gate);
    Ok(AssembledBudgetHf {
        hf_solution,
        hf_result,
        lane_gates,
        warnings,
        met_gate,
        actual_samples,
        worst_pre_peak,
        worst_pre_energy,
    })
}

/// Full 25–16 kHz 标准频带的加权 RMS 复误差（`evaluate_system` 的最后一档）。
/// 仅比较同一输入下的原解/新解，不用于对外宣称达标。
fn full_band_rms_complex_err_db(metrics: &[BandMetrics]) -> f64 {
    let Some(full) = metrics.last() else {
        return f64::NAN;
    };
    full.rms_complex_err_db
}

/// 分带误差底限（dB）：误差已低于此值的频带视为相对全带不显著，允许在 Full 不劣化时小幅交换。
const BAND_SIGNIFICANT_ERR_FLOOR_DB: f64 = -20.0;
/// 仍高于底限的频带允许的最大劣化（dB）；超过即拒绝采用新解。
const BAND_SIGNIFICANT_WORSEN_DB: f64 = 0.25;

/// 外层迭代的复合分带守卫：LF / Xover / HF 三带中，
/// - 任何频带不得从底限内（<= -20 dB）劣化越过底限；
/// - 原本已高于底限的频带不得劣化超过 0.25 dB；
/// - 指标非有限时拒绝。
///
/// 仅用于同一输入下原解/新解的比较与披露，不是 Dirac 合格标准。
fn band_tradeoff_acceptable(
    old_metrics: &[BandMetrics],
    new_metrics: &[BandMetrics],
) -> std::result::Result<(), String> {
    for (name, idx) in [("LF", 0usize), ("Xover", 1), ("HF", 2)] {
        let (Some(old), Some(new)) = (old_metrics.get(idx), new_metrics.get(idx)) else {
            continue;
        };
        band_pair_acceptable(name, old.rms_complex_err_db, new.rms_complex_err_db)?;
    }
    Ok(())
}

/// 单个频带的复合守卫判断（抽出来便于直接单测）：底限内的频带不得越限，
/// 高于底限的频带不得劣化超过 0.25 dB，非有限值一律拒绝。
fn band_pair_acceptable(name: &str, old_db: f64, new_db: f64) -> std::result::Result<(), String> {
    if !old_db.is_finite() || !new_db.is_finite() {
        return Err(format!(
            "{name} 频带 rms_complex_err_db 非有限：原 {old_db} → 新 {new_db}"
        ));
    }
    if old_db <= BAND_SIGNIFICANT_ERR_FLOOR_DB && new_db > BAND_SIGNIFICANT_ERR_FLOOR_DB {
        return Err(format!(
            "{name} 频带从 {old_db:.4} dB 越过 {BAND_SIGNIFICANT_ERR_FLOOR_DB:.1} dB 底限到 {new_db:.4} dB"
        ));
    }
    if old_db > BAND_SIGNIFICANT_ERR_FLOOR_DB && new_db - old_db > BAND_SIGNIFICANT_WORSEN_DB {
        return Err(format!(
            "{name} 频带劣化 {:.4} dB（{old_db:.4} → {new_db:.4} dB）超过 {BAND_SIGNIFICANT_WORSEN_DB:.2} dB",
            new_db - old_db
        ));
    }
    Ok(())
}

/// 主入口（默认不启用外层迭代）：1 个或多个测量位置 + 总数字延迟预算 → 可用 ABI v3 分叉支路 FIR 方案 + 诊断。
///
/// 只对非法输入返回 `Err`；预算不足/内部质量门未过都以结构化结果返回（见
/// `SinglePointStatus`）。`met_gate=true` 也只表示内部指标通过，不是 Dirac 合格结论。
pub fn design_single_point_budget(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    weights: &Weights,
    request: &SinglePointBudgetRequest,
) -> Result<SinglePointBudgetOutcome> {
    design_single_point_budget_impl(plants, cfg, xover, target, weights, request, false)
}

/// 显式启用外层 HF/LF 迭代的入口（须用户/调用方明确授权，不得默认启用）。
///
/// 仅在选中候选、以最终 D_sys 第一次重解 LF 之后，用当前 LF 重推 HF 残差目标与 lane_scales，
/// 在相同 D_sys/taps/相位比例下只重设计选中候选；仅当 Full 25–16 kHz 加权 RMS 复误差、多点折中、
/// 声学风险、分带守卫与内部质量门全部通过时采用新 HF 并再解一次 LF，否则保留原解。
/// 多点最多 2 次受控尝试（单点 1 次）；每次采用后再次尝试，拒绝即停。耗时每次约增加 1 次
/// HF 单候选重设计 + 1 次 LF 重优化。
pub fn design_single_point_budget_with_hf_refine(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    weights: &Weights,
    request: &SinglePointBudgetRequest,
) -> Result<SinglePointBudgetOutcome> {
    design_single_point_budget_impl(plants, cfg, xover, target, weights, request, true)
}

fn design_single_point_budget_impl(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    weights: &Weights,
    request: &SinglePointBudgetRequest,
    allow_hf_refine: bool,
) -> Result<SinglePointBudgetOutcome> {
    // ---- 输入合法性（只有非法输入才 Err） ----
    cfg.validate().context("校验双采样率配置")?;
    plants.validate(cfg).context("校验测量 plant 与配置")?;
    weights.validate(cfg).context("校验位置权重")?;
    if target.gain_db.len() != cfg.bins() {
        bail!(
            "目标曲线长度 {} != bins {}",
            target.gain_db.len(),
            cfg.bins()
        );
    }
    if target.gain_db.iter().any(|gain| !gain.is_finite()) {
        bail!("目标曲线 target.gain_db 必须全为有限值");
    }
    xover.validate(cfg.fs).context("校验分频器")?;
    if plants.positions.is_empty() {
        bail!("至少需要一个测量位置（PlantSet 为空）");
    }
    if plants.n_hf_speakers == 0 || plants.n_hf_speakers > plants.n_speakers {
        bail!(
            "n_hf_speakers={} 必须落在 1..=n_speakers({})",
            plants.n_hf_speakers,
            plants.n_speakers
        );
    }
    if !request.hf_lane_roles.is_empty() && request.hf_lane_roles.len() != plants.n_hf_speakers {
        bail!(
            "逐 HF lane 角色数量 {} 必须等于 HF 卫星 lane 数 n_hf_speakers={}",
            request.hf_lane_roles.len(),
            plants.n_hf_speakers
        );
    }
    if !request.hf_lane_targets.is_empty() {
        if request.hf_lane_targets.len() != plants.n_hf_speakers {
            bail!(
                "逐 HF lane 目标曲线数量 {} 必须等于 HF 卫星 lane 数 n_hf_speakers={}",
                request.hf_lane_targets.len(),
                plants.n_hf_speakers
            );
        }
        for (lane, curve) in request.hf_lane_targets.iter().enumerate() {
            if curve.gain_db.len() != cfg.bins() {
                bail!(
                    "HF lane {lane} 目标曲线 gain_db 长度 {} 必须等于频点数 cfg.bins()={}",
                    curve.gain_db.len(),
                    cfg.bins()
                );
            }
            if !curve.gain_db.iter().all(|gain| gain.is_finite()) {
                bail!("HF lane {lane} 目标曲线 gain_db 必须全为有限值");
            }
        }
    }
    if !request.sub_lane_targets.is_empty() {
        let n_sub = plants.n_inputs.saturating_sub(plants.n_hf_speakers);
        if request.sub_lane_targets.len() != n_sub {
            bail!(
                "逐 sub lane 目标曲线数量 {} 必须等于低音炮输入数 n_inputs - n_hf_speakers={n_sub}",
                request.sub_lane_targets.len()
            );
        }
        for (lane, curve) in request.sub_lane_targets.iter().enumerate() {
            if curve.gain_db.len() != cfg.bins() {
                bail!(
                    "sub lane {lane} 目标曲线 gain_db 长度 {} 必须等于频点数 cfg.bins()={}",
                    curve.gain_db.len(),
                    cfg.bins()
                );
            }
            if !curve.gain_db.iter().all(|g| g.is_finite()) {
                bail!("sub lane {lane} 目标曲线 gain_db 必须全为有限值");
            }
        }
    }
    if !request.total_latency_budget_ms.is_finite() || request.total_latency_budget_ms <= 0.0 {
        bail!(
            "total_latency_budget_ms 必须为有限正数，实际 {}",
            request.total_latency_budget_ms
        );
    }
    if !request.other_stages_delay_ms.is_finite() || request.other_stages_delay_ms < 0.0 {
        bail!(
            "other_stages_delay_ms 必须为有限非负数，实际 {}",
            request.other_stages_delay_ms
        );
    }
    if !request.pre_ringing_threshold_db.is_finite() || request.pre_ringing_threshold_db >= 0.0 {
        bail!(
            "pre_ringing_threshold_db 必须为负 dB，实际 {}",
            request.pre_ringing_threshold_db
        );
    }
    if let Some(rounds) = request.joint_rounds {
        if rounds == 0 {
            bail!("joint_rounds 必须 >= 1");
        }
    }
    let total_budget_samples = (request.total_latency_budget_ms / 1000.0 * cfg.fs).floor() as usize;
    let other_stages_samples = (request.other_stages_delay_ms / 1000.0 * cfg.fs).ceil() as usize;
    let available_for_fir_samples = total_budget_samples.saturating_sub(other_stages_samples);
    let using_default_candidates = request.candidates.is_empty();
    let candidates: Vec<SinglePointCandidate> = if using_default_candidates {
        if available_for_fir_samples == 0 {
            // 预算连其他阶段都覆盖不了：保持旧默认候选，走既有校验/预算不足行为。
            default_candidates()
        } else {
            default_candidates_for_budget(available_for_fir_samples, cfg.nfft)
        }
    } else {
        request.candidates.clone()
    };
    for c in &candidates {
        if c.taps == 0 || c.taps > cfg.nfft {
            bail!("候选 {} taps={} 必须在 1..={}", c.label, c.taps, cfg.nfft);
        }
        if !c.delay_fraction.is_finite() || c.delay_fraction <= 0.0 || c.delay_fraction > 1.0 {
            bail!("候选 {} delay_fraction 必须在 (0,1]", c.label);
        }
        if !c.phase_budget_fraction.is_finite()
            || c.phase_budget_fraction <= 0.0
            || c.phase_budget_fraction > 1.0
        {
            bail!("候选 {} phase_budget_fraction 必须在 (0,1]", c.label);
        }
        if let Some(lf_taps) = c.lf_taps {
            if lf_taps == 0 || lf_taps > cfg.nfft / cfg.lf_factor {
                bail!("候选 {} lf_taps={lf_taps} 越界", c.label);
            }
        }
    }

    let resampler_side_delay_samples =
        resampler_side_delay_samples(cfg).context("计算重采样器侧延迟失败")?;
    let mut ledger = SinglePointBudgetLedger {
        total_latency_budget_ms: request.total_latency_budget_ms,
        total_budget_samples_floor: total_budget_samples,
        other_stages_delay_ms: request.other_stages_delay_ms,
        resampler_side_delay_samples,
        other_stages_samples_ceil: other_stages_samples,
        available_for_fir_samples,
        system_target_delay_samples: None,
        system_target_delay_ms: None,
        actual_total_delay_samples: None,
        actual_total_delay_ms: None,
        remaining_budget_samples: None,
        minimum_required_total_delay_samples: None,
        minimum_required_total_delay_ms: None,
        note: "other_stages_delay_ms 是调用方给出的预算账本（非设备实测）；本库预算搜索与 actual_total_delay_samples 为名义 D_sys 口径，不含重采样器侧延迟（resampler_side_delay_samples = taps_per_phase × lf_factor − 1 samples）；导出 Plan 的 host admission 会把该侧延迟计入整链，daemon 路径据此复核并在超预算时重试/改写账本，直接调用本库或需自行把该侧延迟计入总延迟。".to_string(),
    };

    let insufficient_early =
        |ledger: SinglePointBudgetLedger, reason: String, notes: Vec<String>| {
            SinglePointBudgetOutcome {
                status: SinglePointStatus::BudgetInsufficient,
                met_gate: false,
                best_effort: false,
                budget: ledger,
                config: cfg.clone(),
                hf: None,
                lf: None,
                plan_bytes: None,
                filter_package: None,
                system_metrics: Vec::new(),
                gate: SinglePointGateReport {
                    pre_ringing_threshold_db: request.pre_ringing_threshold_db,
                    window_ms: 0.0,
                    worst_pre_peak_db: None,
                    worst_pre_energy_db: None,
                    worst_pre_margin_db: None,
                    lane_gates: Vec::new(),
                    failed_lanes: Vec::new(),
                    failed_reasons: vec![reason],
                    met_gate: false,
                    disclosed: vec!["未产出方案：预算内没有可容纳的 FIR 候选".to_string()],
                },
                candidates: Vec::new(),
                selected_candidate: None,
                hf_lane_scales: Vec::new(),
                lf_max_gain_db: None,
                hf_refine_iterations: 0,
                hf_budget_report: None,
                lf_mimo_enabled: true,
                multipoint_compromise: None,
                multipoint_acoustic_risk: None,
                multipoint_acoustic_risk_worst: None,
                notes,
            }
        };

    // 预算连 other_stages 都覆盖不了：结构化 BudgetInsufficient，不是 Err。
    if available_for_fir_samples == 0 {
        ledger.minimum_required_total_delay_samples = Some(other_stages_samples + 1);
        ledger.minimum_required_total_delay_ms =
            Some((other_stages_samples + 1) as f64 / cfg.fs * 1000.0);
        return Ok(insufficient_early(
            ledger,
            format!(
                "预算 {} samples（{:.3} ms）不足以容纳任何 FIR：other_stages 已占 {} samples",
                total_budget_samples, request.total_latency_budget_ms, other_stages_samples
            ),
            vec!["预算不足，未产出方案".to_string()],
        ));
    }

    // ---- 逐候选策略预算搜索（直接调设计器，保留全部候选含不可行） ----
    let branches = build_branches(plants, cfg, xover).context("构建 HF 支路 IR 失败")?;
    // 先取得 LF MIMO 种子解，再用 `T_full − C_LP·H·W_LF` 残差推导逐 lane HF 目标。
    // 参考位与上限口径与 budget_pipeline / 联合阶段一致；种子 D 用 cfg.target_delay，
    // 候选搜索只瞄目标幅度残差，最终 LF 在选中 D_sys 下重解并再与固定预算 HF 联合优化。
    let mut seed_opts = JointOptions::from_config(cfg);
    seed_opts.hf_mode = HfMode::Fir;
    if let Some(rounds) = request.joint_rounds {
        seed_opts.joint_rounds = rounds;
    }
    let seed_joint = run_joint_calibration_with_lane_and_sub_targets(
        plants,
        cfg,
        xover,
        target,
        &request.hf_lane_targets,
        &request.sub_lane_targets,
        weights,
        &seed_opts,
    )
    .context("HF 目标推导前的 LF MIMO 种子校准失败")?;
    let (lane_targets, lane_scales) = derive_hf_lane_targets(
        plants,
        cfg,
        xover,
        &seed_joint.lf,
        target,
        &request.hf_lane_targets,
        weights,
    )?;
    // 各候选策略互相独立（只读共享 cfg/branches/lane_targets/roles），可并行搜索；
    // 结果与错误仍按候选声明顺序收集/返回，与串行逐一 `?` 的语义一致。
    let mut evals: Vec<StrategyEval> = Vec::with_capacity(candidates.len());
    if candidates.len() <= 1 {
        if let Some((idx, c)) = candidates.iter().enumerate().next() {
            evals.push(search_strategy(
                cfg,
                &branches,
                &lane_targets,
                idx,
                c,
                request.total_latency_budget_ms,
                request.other_stages_delay_ms,
                request.pre_ringing_threshold_db,
                &request.hf_lane_roles,
            )?);
        }
    } else {
        let outcomes: Vec<Result<StrategyEval>> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(candidates.len());
            for (idx, c) in candidates.iter().enumerate() {
                let total_ms = request.total_latency_budget_ms;
                let other_ms = request.other_stages_delay_ms;
                let threshold_db = request.pre_ringing_threshold_db;
                let roles = &request.hf_lane_roles;
                let branches_ref = &branches;
                let lane_targets_ref = &lane_targets;
                handles.push((
                    idx,
                    scope.spawn(move || {
                        search_strategy(
                            cfg,
                            branches_ref,
                            lane_targets_ref,
                            idx,
                            c,
                            total_ms,
                            other_ms,
                            threshold_db,
                            roles,
                        )
                    }),
                ));
            }
            handles
                .into_iter()
                .map(|(idx, handle)| match handle.join() {
                    Ok(result) => result,
                    Err(_) => Err(anyhow!("候选策略 {idx} 搜索线程 panic")),
                })
                .collect()
        });
        for outcome in outcomes {
            evals.push(outcome?);
        }
    }

    // 扁平化所有 (策略 × 声明 D_sys) 候选，并计算真实占用与内部门状态。
    struct FlatCandidate {
        strategy_index: usize,
        candidate_index_in_solution: usize,
        candidate: CommonDelayCandidate,
        actual_samples: usize,
        within_budget: bool,
        met_gate: bool,
        peak_consistent: bool,
        worst_pre_peak: Option<f64>,
        worst_pre_energy: Option<f64>,
        score: f64,
    }
    let mut flat: Vec<FlatCandidate> = Vec::new();
    for ev in &evals {
        let Some(sol) = &ev.solution else { continue };
        for (ci, cand) in sol.candidates.iter().enumerate() {
            if cand.lanes.is_empty() {
                continue;
            }
            let max_output = cand
                .lanes
                .iter()
                .map(|l| {
                    let branch_peak = branches.get(l.lane).map(|b| b.peak).unwrap_or(0);
                    branch_peak + l.design.ringing.peak_index
                })
                .max()
                .unwrap_or(0);
            let actual_samples = max_output.saturating_add(other_stages_samples);
            let within_budget = actual_samples <= total_budget_samples;
            let met_gate = cand.feasible && cand.lanes.iter().all(lane_met_gate);
            let peak_consistent = !cand.lanes.is_empty()
                && cand
                    .lanes
                    .iter()
                    .all(|l| l.design.ringing.peak_index == l.fir_delay_samples as usize);
            let worst_pre_peak = cand
                .lanes
                .iter()
                .filter_map(|l| l.pre_ringing.outside_window_peak_db)
                .fold(None::<f64>, |acc, v| Some(acc.map_or(v, |a: f64| a.max(v))));
            let worst_pre_energy = cand
                .lanes
                .iter()
                .filter_map(|l| l.pre_ringing.outside_window_energy_db)
                .fold(None::<f64>, |acc, v| Some(acc.map_or(v, |a: f64| a.max(v))));
            let score = if cand.worst_lane_score.is_finite() {
                cand.worst_lane_score
            } else {
                f64::INFINITY
            };
            flat.push(FlatCandidate {
                strategy_index: ev.strategy_index,
                candidate_index_in_solution: ci,
                candidate: cand.clone(),
                actual_samples,
                within_budget,
                met_gate,
                peak_consistent,
                worst_pre_peak,
                worst_pre_energy,
                score,
            });
        }
    }

    // 多设计位置时：用种子 LF + 候选实际 HF FIR 计算逐座位折中代价（与最终导出后
    // multipoint_compromise 同一公式/权重/20 Hz–20 kHz 频带），并把相位加权代价除以 5
    // 与幅度代价相加（与设计器单点 lane 得分同口径）作为候选排序主分值；
    // 单设计位置或任一候选评分失败时回退旧的最差 HF lane 得分，并如实披露。
    let mut multipoint_scores: Vec<Option<f64>> = vec![None; flat.len()];
    let mut multipoint_phase_scores: Vec<Option<f64>> = vec![None; flat.len()];
    let mut multipoint_total_scores: Vec<Option<f64>> = vec![None; flat.len()];
    let mut candidate_acoustic_worst: Vec<Option<AcousticRiskWorst>> = vec![None; flat.len()];
    let mut multipoint_ranking_enabled = plants.n_positions() >= 2;
    let mut multipoint_ranking_note: Option<String> = None;
    let mut risk_base: Option<crate::selected_plan_time_domain::AcousticRiskPreparedBase> = None;
    if multipoint_ranking_enabled {
        // 种子 LF 与 plant 固定、候选只改 HF FIR：LF/plant 时域预计算跨候选复用一次，
        // 每候选仅重建 HF 支路，结果与逐候选重新预计算同口径（fail-closed：基线失败则整组回退旧得分）。
        match prepare_plan_acoustic_risk_base(
            plants,
            cfg,
            xover,
            &seed_joint.lf,
            true,
            AcousticReferenceCheckOptions::for_config(cfg).impulse_samples,
        ) {
            Ok(base) => risk_base = Some(base),
            Err(error) => {
                multipoint_ranking_enabled = false;
                multipoint_ranking_note = Some(format!(
                    "多点候选排序未启用：种子 LF/plant 声学时域预计算失败（{error}），全部候选回退旧的最差 HF lane 得分排序"
                ));
            }
        }
    }
    if multipoint_ranking_enabled {
        let mut eligible: Vec<usize> = Vec::new();
        for (i, f) in flat.iter().enumerate() {
            if !(f.within_budget && f.peak_consistent) {
                continue;
            }
            if evals[f.strategy_index].solution.is_none() {
                multipoint_ranking_enabled = false;
                multipoint_ranking_note = Some(
                    "多点候选排序未启用：候选策略缺少预算解，回退旧的最差 HF lane 得分排序"
                        .to_string(),
                );
                break;
            }
            eligible.push(i);
        }
        if multipoint_ranking_enabled {
            match risk_base.as_ref() {
                Some(base) => {
                    // 每个合格候选的折中/声学风险评价可并行执行；共享只读基线/plant/seed LF，
                    // 候选结果按原 flat 下标顺序回填；任一失败仍按最小下标报错并整组回退旧得分。
                    let seed_lf = &seed_joint.lf;
                    let lane_scales_slice: &[f64] = &lane_scales;
                    let mut outcomes: Vec<(usize, MultipointCandidateEvaluation)> =
                        std::thread::scope(|scope| {
                            let handles: Vec<_> = eligible
                                .iter()
                                .map(|&i| {
                                    let f = &flat[i];
                                    let sol = evals[f.strategy_index]
                                        .solution
                                        .as_ref()
                                        .expect("eligible candidate checked to have solution");
                                    let candidate_spec = &evals[f.strategy_index].candidate;
                                    scope.spawn(move || {
                                        let result = evaluate_multipoint_candidate(
                                            plants,
                                            cfg,
                                            xover,
                                            target,
                                            request,
                                            seed_lf,
                                            lane_scales_slice,
                                            base,
                                            sol,
                                            f.candidate_index_in_solution,
                                            candidate_spec,
                                            f.candidate.system_target_delay_samples,
                                        );
                                        (i, result)
                                    })
                                })
                                .collect();
                            handles
                                .into_iter()
                                .map(|handle| {
                                    handle.join().unwrap_or_else(|_| {
                                        (usize::MAX, Err(anyhow!("多点候选评价线程异常终止")))
                                    })
                                })
                                .collect()
                        });
                    outcomes.sort_by_key(|(i, _)| *i);
                    for (i, result) in outcomes {
                        match result {
                            Ok((cost, phase_cost, total_score, acoustic_worst))
                                if i < flat.len() =>
                            {
                                multipoint_scores[i] = Some(cost);
                                multipoint_phase_scores[i] = Some(phase_cost);
                                multipoint_total_scores[i] = Some(total_score);
                                candidate_acoustic_worst[i] = Some(acoustic_worst);
                            }
                            Ok(_) => {
                                multipoint_ranking_enabled = false;
                                multipoint_ranking_note = Some(
                                    "多点候选排序未启用：候选结果下标越界，全部候选回退旧的最差 HF lane 得分排序"
                                        .to_string(),
                                );
                                break;
                            }
                            Err(error) => {
                                multipoint_ranking_enabled = false;
                                let label = if i == usize::MAX {
                                    "线程异常".to_string()
                                } else {
                                    i.to_string()
                                };
                                multipoint_ranking_note = Some(format!(
                                    "多点候选排序未启用：候选 {label} 折中代价/声学风险核对失败（{error}），全部候选回退旧的最差 HF lane 得分排序"
                                ));
                                break;
                            }
                        }
                    }
                }
                None => {
                    multipoint_ranking_enabled = false;
                    multipoint_ranking_note = Some(
                        "多点候选排序未启用：缺少种子 LF/plant 声学时域预计算基线，全部候选回退旧的最差 HF lane 得分排序"
                            .to_string(),
                    );
                }
            }
        }
    }
    if multipoint_ranking_enabled && multipoint_ranking_note.is_none() {
        multipoint_ranking_note = Some(
            "多点候选排序：按种子 LF + 候选实际 HF FIR 的模型预测 TotalResponse 计算逐座位折中代价（20 Hz–20 kHz，权重 reference=2.0 / other_weighted_average=0.5 / worst_other=0.25 同时用于幅度项与相位项）；候选排序主分值 = 幅度加权折中代价 + 相位加权代价/5（与设计器单点 lane 得分同口径，把混合相位目标纳入多点候选比较；不是物理量/门槛/Dirac 认证）替代单点 HF 设计得分；并对每个参与排序的候选同时按种子 LF + 候选 HF + plant IR 核对逐座位声学时域风险（HF 角色窗 main 2 ms/support 5 ms/sub 15 ms + sub 输入 15 ms，channels 总输出未按单只扬声器隔离）；内部质量门仍为第一排序条件，随后优先声学风险未超内部 -40 dB 线（仅内部候选评价，不是 Dirac 认证，也不改 met_gate）的候选；线内候选再按混合相位折中总分、实际总延迟、策略顺序，均超线时先按声学风险相对内部峰/能量线的最大超出量 dB 升序（越小越接近线内），再按折中总分、实际总延迟、策略顺序；最终导出后仍用最终 LF/HF 重算 multipoint_compromise 与 multipoint_acoustic_risk；均为合成/模型预测，不是实测、不是 Dirac 合格结论。"
                .to_string(),
        );
    }

    // 预算内排序：过门优先，其次候选排序分值低（多点时用混合相位折中总分，回退时为旧最差 lane 得分），
    // 再其次实际延迟低，最后策略靠前。
    let mut order: Vec<usize> = (0..flat.len())
        .filter(|&i| flat[i].within_budget && flat[i].peak_consistent)
        .collect();
    let objective_score = |i: usize| -> f64 {
        if multipoint_ranking_enabled {
            multipoint_total_scores[i].unwrap_or(flat[i].score)
        } else {
            flat[i].score
        }
    };
    order.sort_by(|&a, &b| {
        let acoustic_within_line = |i: usize| -> bool {
            if !multipoint_ranking_enabled {
                return true;
            }
            candidate_acoustic_worst[i]
                .as_ref()
                .is_none_or(acoustic_risk_within_internal_line)
        };
        let acoustic_excess = |i: usize| -> f64 {
            if !multipoint_ranking_enabled {
                return 0.0;
            }
            candidate_acoustic_worst[i]
                .as_ref()
                .map(acoustic_risk_excess_db)
                .unwrap_or(0.0)
        };
        let ka = multipoint_candidate_sort_key(
            flat[a].met_gate,
            acoustic_within_line(a),
            acoustic_excess(a),
            objective_score(a),
            flat[a].actual_samples,
            flat[a].strategy_index,
        );
        let kb = multipoint_candidate_sort_key(
            flat[b].met_gate,
            acoustic_within_line(b),
            acoustic_excess(b),
            objective_score(b),
            flat[b].actual_samples,
            flat[b].strategy_index,
        );
        ka.partial_cmp(&kb).unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut reports: Vec<SinglePointCandidateReport> = Vec::with_capacity(flat.len());
    for (i, f) in flat.iter().enumerate() {
        let ev = &evals[f.strategy_index];
        let reason = if !f.candidate.lanes.is_empty() && f.within_budget && f.met_gate {
            "预算内且内部质量门通过".to_string()
        } else if !f.peak_consistent {
            "FIR 实际峰与声明共同 D_sys 不一致（lane 峰不等于 fir_delay），不可用于共同延迟对齐"
                .to_string()
        } else if f.within_budget {
            format!(
                "预算内但内部质量门未过（feasible={}，最差预响应峰 {:?} dB，能量 {:?} dB）",
                f.candidate.feasible, f.worst_pre_peak, f.worst_pre_energy
            )
        } else {
            format!(
                "超出预算：实际 {} samples > 总预算 {} samples",
                f.actual_samples, total_budget_samples
            )
        };
        reports.push(SinglePointCandidateReport {
            index: i,
            strategy_index: f.strategy_index,
            label: ev.candidate.label.clone(),
            taps: ev.candidate.taps,
            delay_fraction: ev.candidate.delay_fraction,
            phase_budget_fraction: ev.candidate.phase_budget_fraction,
            role: if request.hf_lane_roles.is_empty() {
                channel_role_label(ev.candidate.role).to_string()
            } else {
                "per_lane".to_string()
            },
            feasible: f.candidate.feasible,
            met_gate: f.met_gate,
            within_budget: f.within_budget,
            score: f.score,
            objective_score: objective_score(i),
            multipoint_compromise_cost_db: multipoint_scores[i],
            multipoint_compromise_phase_cost_deg: multipoint_phase_scores[i],
            multipoint_ranking_score: multipoint_total_scores[i],
            acoustic_risk_worst: candidate_acoustic_worst[i].clone(),
            multipoint_acoustic_risk_within_internal_line: candidate_acoustic_worst[i]
                .as_ref()
                .map(acoustic_risk_within_internal_line),
            multipoint_acoustic_risk_excess_db: candidate_acoustic_worst[i]
                .as_ref()
                .map(acoustic_risk_excess_db),
            system_target_delay_samples: Some(f.candidate.system_target_delay_samples),
            actual_total_delay_samples: Some(f.actual_samples),
            actual_total_delay_ms: Some(f.actual_samples as f64 / cfg.fs * 1000.0),
            worst_pre_peak_db: f.worst_pre_peak,
            worst_pre_energy_db: f.worst_pre_energy,
            selected: false,
            reason,
        });
    }

    let Some(&chosen_flat) = order.first() else {
        // 预算放不下任何候选：返回结构化结果 + 所需最小延迟。可行候选的最小实际延迟才是
        // 提高预算后真正可能容纳 FIR 的最小值；理论相位下界仅在没有可行候选时作下界提示，
        // 不能与可行候选最小值取 min 而低报所需预算。
        let min_phase_samples = branches
            .iter()
            .map(|b| {
                b.peak
                    .saturating_add(1)
                    .saturating_add(other_stages_samples)
            })
            .max();
        let min_required = minimum_feasible_candidate_delay_samples(
            flat.iter()
                .map(|f| (f.actual_samples, f.candidate.feasible && f.peak_consistent)),
            min_phase_samples,
        );
        ledger.minimum_required_total_delay_samples = min_required;
        ledger.minimum_required_total_delay_ms = min_required.map(|s| s as f64 / cfg.fs * 1000.0);
        let reason = match min_required {
            Some(m) => format!(
                "预算 {} samples（{:.3} ms）不足：至少需要 {} samples（{:.3} ms）才能容纳 FIR",
                total_budget_samples,
                request.total_latency_budget_ms,
                m,
                m as f64 / cfg.fs * 1000.0
            ),
            None => "预算内没有可容纳的 FIR 候选".to_string(),
        };
        let mut out = insufficient_early(
            ledger,
            reason,
            vec![
                "预算不足，未产出方案；请增大 total_latency_budget_ms 或减小 other_stages_delay_ms"
                    .to_string(),
            ],
        );
        out.candidates = reports;
        return Ok(out);
    };

    for (rank, &i) in order.iter().enumerate() {
        reports[i].selected = rank == 0;
        if rank == 0 {
            reports[i].reason = format!("选中（排序第 1）：{}", reports[i].reason);
        } else {
            reports[i].reason = format!("未选中（排序第 {}）：{}", rank + 1, reports[i].reason);
        }
    }

    let chosen_candidate_idx = flat[chosen_flat].candidate_index_in_solution;
    let chosen = &flat[chosen_flat];
    let chosen_spec = evals[chosen.strategy_index].candidate.clone();
    let mut solution = evals[chosen.strategy_index]
        .solution
        .clone()
        .context("内部错误：选中策略缺少预算解")?;
    solution.selected = solution
        .candidates
        .get(chosen_candidate_idx)
        .cloned()
        .context("内部错误：选中候选下标越界")?;
    let selected = solution.selected.clone();
    let selected_d = selected.system_target_delay_samples as usize;

    // 对齐配置：target_delay = D_sys，hf_taps = 候选 taps。
    let mut adjusted = cfg.clone();
    adjusted.target_delay = selected_d;
    adjusted.hf_taps = chosen_spec.taps;

    // 组装预算 HF 结果（lane 峰值必须等于声明延迟，否则如实标记，不静默）。
    let n_hf = plants.n_hf_speakers;
    let chosen_lane_roles = effective_hf_lane_roles(&request.hf_lane_roles, n_hf, chosen_spec.role);
    let assembled = assemble_budget_hf(
        solution,
        chosen_candidate_idx,
        &lane_scales,
        &branches,
        selected_d,
        other_stages_samples,
        request.pre_ringing_threshold_db,
        &chosen_lane_roles,
        n_hf,
    )?;
    let mut hf_solution = assembled.hf_solution;
    let mut hf_result = assembled.hf_result;
    let mut lane_gates = assembled.lane_gates;
    let mut warnings = assembled.warnings;
    let mut met_gate = assembled.met_gate;
    let mut actual_samples = assembled.actual_samples;
    let mut worst_pre_peak = assembled.worst_pre_peak;
    let mut worst_pre_energy = assembled.worst_pre_energy;
    let mut hf_lane_scales = lane_scales;

    // ---- LF MIMO 联合校准（保持开启），随后替换为预算 HF FIR 并重算 ----
    let mut joint_opts = JointOptions::from_config(cfg);
    joint_opts.hf_mode = HfMode::Fir;
    joint_opts.hf_taps = chosen_spec.taps;
    if let Some(lf_taps) = chosen_spec.lf_taps {
        joint_opts.lf_taps = lf_taps;
    }
    if let Some(rounds) = request.joint_rounds {
        joint_opts.joint_rounds = rounds;
    }
    let joint = run_joint_calibration_with_lane_and_sub_targets(
        plants,
        &adjusted,
        xover,
        target,
        &request.hf_lane_targets,
        &request.sub_lane_targets,
        weights,
        &joint_opts,
    )
    .context("LF MIMO 联合校准失败")?;
    // 固定预算 HF FIR，重新优化 LF MIMO，使最终 LF 与导出的 HF 支路同一联合目标。
    let refined = optimize_lf_with_fixed_hf_with_lane_and_sub_targets(
        plants,
        &adjusted,
        xover,
        target,
        &request.hf_lane_targets,
        &request.sub_lane_targets,
        weights,
        &joint_opts,
        &joint.lf,
        &hf_solution,
    )
    .context("固定预算 HF 下重优化 LF MIMO 失败")?;
    let mut lf = refined.lf;
    let mut lf_max_gain_db = Some(refined.max_gain_db);
    let mut system_metrics = evaluate_system_with_lane_and_sub_targets(
        &adjusted,
        plants,
        &refined.total,
        target,
        &request.hf_lane_targets,
        &request.sub_lane_targets,
    )
    .context("按逐 HF lane 目标评估最终系统指标失败")?;

    // ---- 可选外层 HF/LF 迭代（多点最多 2 次受控尝试、单点 1 次；每次均受完整复合守卫约束） ----
    // 第一次 optimize_lf_with_fixed_hf 已用最终 D_sys 重解 LF；若启用，则用这份最终 LF 重推
    // HF 残差目标/绝对增益，在相同 D_sys、taps、相位预算比例下只重设计选中候选，不重跑整轮
    // 网格搜索；若系统级 Full 频带加权 RMS 复误差不劣化则采用新 HF 并再解一次 LF。
    let mut hf_refine_iterations = 0usize;
    let mut hf_refine_note =
        "未启用外层 HF/LF 迭代（hf_refine_requested=0）：HF 残差目标按种子 LF 推导，hf_refine_iterations=0。"
            .to_string();
    let hf_refine_limit = if allow_hf_refine {
        if plants.n_positions() >= 2 {
            2
        } else {
            1
        }
    } else {
        0
    };
    for _refine_attempt in 0..hf_refine_limit {
        let iterations_before_attempt = hf_refine_iterations;
        let note_before_attempt = hf_refine_note.clone();
        match derive_hf_lane_targets(
            plants,
            &adjusted,
            xover,
            &lf,
            target,
            &request.hf_lane_targets,
            weights,
        ) {
            Err(e) => {
                hf_refine_note = format!(
                    "已尝试 1 次外层 HF/LF 迭代：按最终 LF 重推 HF 残差目标失败，保留原解（hf_refine_iterations=0）：{e:#}"
                );
            }
            Ok((new_targets, new_lane_scales)) => {
                match search_strategy(
                    &adjusted,
                    &branches,
                    &new_targets,
                    chosen.strategy_index,
                    &chosen_spec,
                    request.total_latency_budget_ms,
                    request.other_stages_delay_ms,
                    request.pre_ringing_threshold_db,
                    &request.hf_lane_roles,
                ) {
                    Err(e) => {
                        hf_refine_note = format!(
                            "已尝试 1 次外层 HF/LF 迭代：按最终 LF 重新设计预算 HF 失败，保留原解（hf_refine_iterations=0）：{e:#}"
                        );
                    }
                    Ok(ev) => match ev.solution {
                        None => {
                            hf_refine_note = "已尝试 1 次外层 HF/LF 迭代：重设计策略没有预算解，保留原解（hf_refine_iterations=0）。"
                                .to_string();
                        }
                        Some(mut new_solution) => {
                            // 同一 D_sys、已声明 taps/相位比例且 lane 峰值一致的候选中，取分数最接近原选中者。
                            let matched = new_solution
                                .candidates
                                .iter()
                                .enumerate()
                                .filter(|(_, c)| {
                                    c.system_target_delay_samples as usize == selected_d
                                        && c.lanes.iter().all(|l| {
                                            l.design.ringing.peak_index
                                                == l.fir_delay_samples as usize
                                        })
                                })
                                .min_by(|(_, a), (_, b)| {
                                    let da = (a.worst_lane_score - chosen.score).abs();
                                    let db = (b.worst_lane_score - chosen.score).abs();
                                    da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
                                })
                                .map(|(i, _)| i);
                            match matched {
                                None => {
                                    hf_refine_note = format!(
                                        "已尝试 1 次外层 HF/LF 迭代：未找到同 D_sys={selected_d}、同 taps 且 lane 峰值一致的重设计候选，保留原解（hf_refine_iterations=0）。"
                                    );
                                }
                                Some(new_idx) => {
                                    new_solution.selected =
                                        new_solution.candidates[new_idx].clone();
                                    match assemble_budget_hf(
                                        new_solution,
                                        new_idx,
                                        &new_lane_scales,
                                        &branches,
                                        selected_d,
                                        other_stages_samples,
                                        request.pre_ringing_threshold_db,
                                        &chosen_lane_roles,
                                        n_hf,
                                    ) {
                                        Err(e) => {
                                            hf_refine_note = format!(
                                                "已尝试 1 次外层 HF/LF 迭代：重设计结果组装失败，保留原解（hf_refine_iterations=0）：{e:#}"
                                            );
                                        }
                                        Ok(new_assembled) => {
                                            if new_assembled.actual_samples > total_budget_samples {
                                                hf_refine_note = format!(
                                                    "已尝试 1 次外层 HF/LF 迭代：新 HF 实际延迟 {} samples 超出总预算 {} samples，保留原解（hf_refine_iterations=0）。"
                                                    , new_assembled.actual_samples, total_budget_samples
                                                );
                                            } else {
                                                match optimize_lf_with_fixed_hf_with_lane_and_sub_targets(
                                                    plants,
                                                    &adjusted,
                                                    xover,
                                                    target,
                                                    &request.hf_lane_targets,
                                                    &request.sub_lane_targets,
                                                    weights,
                                                    &joint_opts,
                                                    &lf,
                                                    &new_assembled.hf_solution,
                                                ) {
                                                    Err(e) => {
                                                        hf_refine_note = format!(
                                                            "已尝试 1 次外层 HF/LF 迭代：新 HF 下重优化 LF 失败，保留原解（hf_refine_iterations=0）：{e:#}"
                                                        );
                                                    }
                                                    Ok(refined2) => {
                                                        let new_metrics =
                                                             evaluate_system_with_lane_and_sub_targets(
                                                                 &adjusted,
                                                                 plants,
                                                                 &refined2.total,
                                                                 target,
                                                                 &request.hf_lane_targets,
                                                                 &request.sub_lane_targets,
                                                             )
                                                            .context(
                                                                "按逐 HF lane 目标评估重设计后的系统指标失败",
                                                            )?;
                                                        let old_err = full_band_rms_complex_err_db(
                                                            &system_metrics,
                                                        );
                                                        let new_err = full_band_rms_complex_err_db(
                                                            &new_metrics,
                                                        );
                                                        // 多设计位置时，外层迭代也须保证最终 LF/HF 的逐座位混合相位折中总分不劣化，
                                                        // 防止平均 Full 误差改善但某座位（尤其非参考位）时域/幅度风险变差。
                                                        let (multipoint_guard_ok, multipoint_guard_note) =
                                                            if plants.n_positions() >= 2 {
                                                                let old_total = total_response(
                                                                    plants,
                                                                    &lf,
                                                                    &hf_solution,
                                                                    xover,
                                                                    &adjusted,
                                                                )?;
                                                                let old_inputs =
                                                                    input_targets_with_lane_and_sub_targets(
                                                                        plants,
                                                                        &adjusted,
                                                                        xover,
                                                                        target,
                                                                        &request.hf_lane_targets,
                                                                        &request.sub_lane_targets,
                                                                    )?;
                                                                let old_report =
                                                                    evaluate_multipoint_compromise_with_input_targets(
                                                                        &adjusted,
                                                                        plants,
                                                                        &old_total,
                                                                        &old_inputs,
                                                                        COMPROMISE_FULL_BAND_HZ,
                                                                        &MULTIPOINT_COMPROMISE_REPORT_EMPHASIS,
                                                                    )?;
                                                                let old_cost =
                                                                    old_report.weighted_cost_db;
                                                                let old_phase =
                                                                    old_report.weighted_phase_cost_deg;
                                                                let old_score =
                                                                    old_report.weighted_total_score;
                                                                let new_inputs =
                                                                    input_targets_with_lane_and_sub_targets(
                                                                        plants,
                                                                        &adjusted,
                                                                        xover,
                                                                        target,
                                                                        &request.hf_lane_targets,
                                                                        &request.sub_lane_targets,
                                                                    )?;
                                                                let new_report =
                                                                    evaluate_multipoint_compromise_with_input_targets(
                                                                        &adjusted,
                                                                        plants,
                                                                        &refined2.total,
                                                                        &new_inputs,
                                                                        COMPROMISE_FULL_BAND_HZ,
                                                                        &MULTIPOINT_COMPROMISE_REPORT_EMPHASIS,
                                                                    )?;
                                                                let new_cost =
                                                                    new_report.weighted_cost_db;
                                                                let new_phase =
                                                                    new_report.weighted_phase_cost_deg;
                                                                let new_score =
                                                                    new_report.weighted_total_score;
                                                                let ok = multipoint_mixed_score_not_worse(
                                                                    old_cost,
                                                                    old_phase,
                                                                    old_score,
                                                                    new_cost,
                                                                    new_phase,
                                                                    new_score,
                                                                );
                                                                (
                                                                    ok,
                                                                    format!(
                                                                        "多点混合相位折中总分（最终 LF/HF 模型预测，reference=2.0/avg=0.5/worst=0.25，20 Hz–20 kHz；幅度加权代价 + 相位加权代价/5）：原解 total {old_score:.6}（幅度 {old_cost:.6} dB + 相位 {old_phase:.6}° / 5） -> 新解 total {new_score:.6}（幅度 {new_cost:.6} dB + 相位 {new_phase:.6}° / 5）"
                                                                    ),
                                                                )
                                                            } else {
                                                                (true, String::new())
                                                            };
                                                        let (risk_guard_ok, risk_guard_note) =
                                                            if !plants.positions.is_empty() {
                                                                let risk_options =
                                                                    multipoint_acoustic_risk_options(
                                                                        &adjusted,
                                                                        plants.n_inputs,
                                                                        &chosen_lane_roles,
                                                                    );
                                                                let checked: Result<(bool, String)> = (|| {
                                                                    let old_reports =
                                                                        verify_selected_plan_acoustic_positions_for_risk(
                                                                            plants,
                                                                            &adjusted,
                                                                            xover,
                                                                            &lf,
                                                                            &hf_solution,
                                                                            &risk_options,
                                                                        )?;
                                                                    let new_reports =
                                                                        verify_selected_plan_acoustic_positions_for_risk(
                                                                            plants,
                                                                            &adjusted,
                                                                            xover,
                                                                            &refined2.lf,
                                                                            &new_assembled.hf_solution,
                                                                            &risk_options,
                                                                        )?;
                                                                    let old_worst = worst_acoustic_risk(
                                                                        &old_reports,
                                                                    )
                                                                    .context("原解最差声学时域风险摘要为空")?;
                                                                    let new_worst = worst_acoustic_risk(
                                                                        &new_reports,
                                                                    )
                                                                    .context("新解最差声学时域风险摘要为空")?;
                                                                    Ok((
                                                                        acoustic_risk_not_worse(
                                                                            &old_worst,
                                                                            &new_worst,
                                                                        ),
                                                                        format!(
                                                                            "声学时域风险最差（最终 LF/HF + plant 模型预测，HF 角色窗 + sub 15 ms，仅内部候选评价，不是 Dirac 合格结论）：原解 peak {:.3} dB / energy {:.3} dB -> 新解 peak {:.3} dB / energy {:.3} dB",
                                                                            old_worst.worst_pre_peak_db,
                                                                            old_worst.worst_pre_energy_db,
                                                                            new_worst.worst_pre_peak_db,
                                                                            new_worst.worst_pre_energy_db,
                                                                        ),
                                                                    ))
                                                                })();
                                                                match checked {
                                                                    Ok(v) => v,
                                                                    Err(e) => (
                                                                        false,
                                                                        format!(
                                                                            "多点声学时域风险核对失败：{e:#}"
                                                                        ),
                                                                    ),
                                                                }
                                                            } else {
                                                                (true, String::new())
                                                            };
                                                        let full_ok = new_err.is_finite()
                                                            && old_err.is_finite()
                                                            && new_err <= old_err + 1e-9;
                                                        let band_guard = band_tradeoff_acceptable(
                                                            &system_metrics,
                                                            &new_metrics,
                                                        );
                                                        let gate_guard_ok =
                                                            !met_gate || new_assembled.met_gate;
                                                        let solution_changed = refine_solutions_differ(
                                                            &lf,
                                                            &hf_solution,
                                                            &refined2.lf,
                                                            &new_assembled.hf_solution,
                                                        );
                                                        if outer_refine_adoption_acceptable(
                                                            full_ok,
                                                            multipoint_guard_ok,
                                                            risk_guard_ok,
                                                            band_guard.is_ok(),
                                                            gate_guard_ok,
                                                        ) && solution_changed
                                                        {
                                                            hf_refine_iterations += 1;
                                                            hf_refine_note = format!(
                                                                "外层 HF/LF 迭代第 {} 次并采用（累计 {} 次）：按当前最终 LF 重推逐 lane HF 残差目标与 lane_scales，保持 D_sys={selected_d} samples、taps={}、phase_budget_fraction={} 不变，仅重设计选中候选；采用条件：Full 25-16 kHz 加权 RMS 复误差不劣化 + 多点混合相位折中总分不劣化（仅多设计位置；单一位置跳过；幅度加权代价 + 相位加权代价/5）+ 声学时域风险最差不劣化（单点/多点；模型预测、内部候选评价，不是 Dirac 认证，不改 met_gate）+ 分带守卫（LF/Xover/HF 不得越过 {BAND_SIGNIFICANT_ERR_FLOOR_DB:.1} dB 底限，高于底限的频带劣化不超过 {BAND_SIGNIFICANT_WORSEN_DB:.2} dB）+ 内部质量门不降级（仅内部指标）。Full {old_err:.6} -> {new_err:.6} dB；分带 rms_complex_err_db：LF {old_lf:.4}->{new_lf:.4}、Xover {old_xo:.4}->{new_xo:.4}、HF {old_hf:.4}->{new_hf:.4} dB。{multipoint_guard_note}；{risk_guard_note}",
                                                                hf_refine_iterations,
                                                                hf_refine_iterations,
                                                                chosen_spec.taps,
                                                                chosen_spec.phase_budget_fraction,
                                                                old_lf = system_metrics.first().map_or(f64::NAN, |m| m.rms_complex_err_db),
                                                                new_lf = new_metrics.first().map_or(f64::NAN, |m| m.rms_complex_err_db),
                                                                old_xo = system_metrics.get(1).map_or(f64::NAN, |m| m.rms_complex_err_db),
                                                                new_xo = new_metrics.get(1).map_or(f64::NAN, |m| m.rms_complex_err_db),
                                                                old_hf = system_metrics.get(2).map_or(f64::NAN, |m| m.rms_complex_err_db),
                                                                new_hf = new_metrics.get(2).map_or(f64::NAN, |m| m.rms_complex_err_db),
                                                            );
                                                            hf_solution = new_assembled.hf_solution;
                                                            hf_result = new_assembled.hf_result;
                                                            lane_gates = new_assembled.lane_gates;
                                                            warnings = new_assembled.warnings;
                                                            met_gate = new_assembled.met_gate;
                                                            actual_samples =
                                                                new_assembled.actual_samples;
                                                            worst_pre_peak =
                                                                new_assembled.worst_pre_peak;
                                                            worst_pre_energy =
                                                                new_assembled.worst_pre_energy;
                                                            hf_lane_scales = new_lane_scales;
                                                            lf = refined2.lf;
                                                            lf_max_gain_db = Some(refined2.max_gain_db);
                                                            system_metrics = new_metrics;
                                                        } else {
                                                            let reason = if !solution_changed {
                                                                "重设计解与原解一致（no-op，无 FIR/LF 变化），不计为采用并停止"
                                                                    .to_string()
                                                            } else if !full_ok {
                                                                format!(
                                                                    "Full 25-16 kHz 加权 RMS 复误差原解 {old_err:.6} dB -> 新解 {new_err:.6} dB（劣化或非有限）"
                                                                )
                                                            } else if !multipoint_guard_ok {
                                                                format!(
                                                                    "多点混合相位折中总分劣化：{multipoint_guard_note}"
                                                                )
                                                            } else if !risk_guard_ok {
                                                                format!(
                                                                    "声学时域风险劣化：{risk_guard_note}"
                                                                )
                                                            } else if let Err(guard_err) =
                                                                &band_guard
                                                            {
                                                                format!("分带守卫拒绝：{guard_err}")
                                                            } else {
                                                                "内部质量门由通过降为未通过（met_gate=true -> false）"
                                                                    .to_string()
                                                            };
                                                            hf_refine_note = format!(
                                                                "已尝试 1 次外层 HF/LF 迭代但未采用：{reason}；分带 rms_complex_err_db：LF {old_lf:.4}->{new_lf:.4}、Xover {old_xo:.4}->{new_xo:.4}、HF {old_hf:.4}->{new_hf:.4} dB；保留原解（hf_refine_iterations=0）。{multipoint_guard_note}；{risk_guard_note}",
                                                                old_lf = system_metrics.first().map_or(f64::NAN, |m| m.rms_complex_err_db),
                                                                new_lf = new_metrics.first().map_or(f64::NAN, |m| m.rms_complex_err_db),
                                                                old_xo = system_metrics.get(1).map_or(f64::NAN, |m| m.rms_complex_err_db),
                                                                new_xo = new_metrics.get(1).map_or(f64::NAN, |m| m.rms_complex_err_db),
                                                                old_hf = system_metrics.get(2).map_or(f64::NAN, |m| m.rms_complex_err_db),
                                                                new_hf = new_metrics.get(2).map_or(f64::NAN, |m| m.rms_complex_err_db),
                                                            );
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    },
                }
            }
        }
        if hf_refine_iterations == iterations_before_attempt {
            if iterations_before_attempt > 0 {
                hf_refine_note = note_before_attempt;
            }
            break;
        }
    }
    // ---- 多点折中只读报告：必须用最终导出 LF/HF 的同一模型预测重算 TotalResponse，
    // 不能用外层迭代前的旧 total；多设计位置的候选排序已用同一权重公式（种子 LF + 候选 HF 代理），
    // 这里最终报告以最终导出 LF/HF 重算；不改变内部质量门/资格判断。 ----
    let mut multipoint_compromise: Option<MultipointCompromiseReport> = None;
    let mut multipoint_compromise_note: Option<String> = None;
    if plants.n_positions() >= 2 {
        let evaluated =
            total_response(plants, &lf, &hf_solution, xover, &adjusted).and_then(|final_total| {
                let input_targets = input_targets_with_lane_and_sub_targets(
                    plants,
                    &adjusted,
                    xover,
                    target,
                    &request.hf_lane_targets,
                    &request.sub_lane_targets,
                )?;
                evaluate_multipoint_compromise_with_input_targets(
                    &adjusted,
                    plants,
                    &final_total,
                    &input_targets,
                    COMPROMISE_FULL_BAND_HZ,
                    &MULTIPOINT_COMPROMISE_REPORT_EMPHASIS,
                )
            });
        match evaluated {
            Ok(report) => multipoint_compromise = Some(report),
            Err(error) => {
                multipoint_compromise_note = Some(format!(
                    "multipoint_compromise 未生成：按最终导出 LF/HF 重算 TotalResponse/折中评价失败（{error}）；该失败不改变预算设计结果/门控，字段保持 null"
                ));
            }
        }
    }
    // ---- 多座位声学时域风险报告（仅披露，不参与门控/预算/资格）：最终导出 LF/HF + plant IR。
    let mut multipoint_acoustic_risk: Option<Vec<AcousticReferenceReport>> = None;
    let mut multipoint_acoustic_risk_worst: Option<AcousticRiskWorst> = None;
    let mut multipoint_acoustic_risk_note: Option<String> = None;
    if plants.n_positions() >= 2 {
        let risk_options =
            multipoint_acoustic_risk_options(&adjusted, plants.n_inputs, &chosen_lane_roles);
        match verify_selected_plan_acoustic_positions_for_risk(
            plants,
            &adjusted,
            xover,
            &lf,
            &hf_solution,
            &risk_options,
        ) {
            Ok(reports) => {
                multipoint_acoustic_risk_worst = worst_acoustic_risk(&reports);
                multipoint_acoustic_risk = Some(reports);
            }
            Err(error) => {
                multipoint_acoustic_risk_note = Some(format!(
                    "multipoint_acoustic_risk 未生成：按最终导出 LF/HF + plant 的模型预测时域风险核对失败（{error:#}）；该失败不改变预算设计结果/门控，字段保持 null"
                ));
            }
        }
    }
    // ---- ABI v3 方案与滤波包导出 ----
    let plan = build_plan(&adjusted, xover, &lf, &hf_solution, &request.plan_options)
        .context("构建 ABI v3 方案失败")?;
    let plan_bytes = plan
        .encode_checked()
        .map_err(|e| anyhow::anyhow!("编码 ABI v3 方案失败：{e}"))?;
    let notes = vec![
        "单参考听位预算驱动设计：HF 预算搜索 + LF MIMO 联合校准 + ABI v3 分叉支路 FIR".to_string(),
        format!(
            "预算账本：总 {:.3} ms（{} samples），其他阶段 {:.3} ms（{} samples），可用 {} samples；所选 D_sys={} samples，实际总延迟 {} samples（{:.3} ms）",
            request.total_latency_budget_ms,
            total_budget_samples,
            request.other_stages_delay_ms,
            other_stages_samples,
            available_for_fir_samples,
            selected_d,
            actual_samples,
            actual_samples as f64 / cfg.fs * 1000.0
        ),
        format!(
            "候选网格：{}（共 {} 个：{}）；选中候选 {}（taps={}，delay_fraction={}，phase_budget_fraction={}，D_sys={} samples）",
            if using_default_candidates {
                "预算感知默认（空 request.candidates）"
            } else {
                "调用方显式 request.candidates"
            },
            candidates.len(),
            candidates
                .iter()
                .map(|c| format!("{}[taps={},d={},p={}]", c.label, c.taps, c.delay_fraction, c.phase_budget_fraction))
                .collect::<Vec<_>>()
                .join(", "),
            chosen_spec.label,
            chosen_spec.taps,
            chosen_spec.delay_fraction,
            chosen_spec.phase_budget_fraction,
            selected_d
        ),
        format!(
            "内部质量门：{}（仅用于排序与披露，不是 Dirac 合格结论）",
            if met_gate { "通过" } else { "未通过（best-effort 方案）" }
        ),
    ];
    let filter_package = build_filter_package(
        &adjusted,
        xover,
        &lf,
        &hf_solution,
        target,
        weights,
        notes.clone(),
    )
    .context("构建滤波包失败")?;
    let hf_budget_report =
        crate::budget_report::hf_budget_report(&hf_result).context("生成 HF 预算结构化诊断失败")?;

    let worst_pre_margin = worst_pre_peak.map(|v| v - request.pre_ringing_threshold_db);
    let failed_lanes: Vec<usize> = lane_gates
        .iter()
        .filter(|l| !l.feasible || !l.accepted || !l.passed || !l.pre_ringing_passed)
        .map(|l| l.lane)
        .collect();
    let mut disclosed: Vec<String> = Vec::new();
    if !met_gate {
        disclosed.push(format!(
            "内部质量门未全部通过：预算内最佳候选 index={chosen_flat}（{}），worst_pre_peak_db={:?}，worst_pre_energy_db={:?}，worst_pre_margin_db={:?}",
            chosen_spec.label, worst_pre_peak, worst_pre_energy, worst_pre_margin
        ));
        disclosed.extend(warnings.clone());
    }
    let lane_role_windows = lane_gates
        .iter()
        .map(|g| format!("lane {}: {} {} ms", g.lane, g.role, g.window_ms))
        .collect::<Vec<_>>()
        .join("; ");
    let role_window_note = format!(
        "gate.window_ms={:.1} ms 是所选候选名义角色 {} 的名义窗口；逐 lane 实际预响应时间窗见 gate.lane_gates[].role/window_ms（{lane_role_windows}）。逐 lane 角色窗口只改变各 lane 预响应门的窗口，不改变优化目标、候选评分、噪声权重或内部阈值 -40 dB；仍不认证 Dirac。",
        chosen_spec.role.dirac_pre_ringing_window_ms(),
        channel_role_label(chosen_spec.role),
    );
    disclosed.push(role_window_note.clone());
    let gate = SinglePointGateReport {
        pre_ringing_threshold_db: request.pre_ringing_threshold_db,
        window_ms: chosen_spec.role.dirac_pre_ringing_window_ms(),
        worst_pre_peak_db: worst_pre_peak,
        worst_pre_energy_db: worst_pre_energy,
        worst_pre_margin_db: worst_pre_margin,
        lane_gates,
        failed_lanes,
        failed_reasons: warnings.clone(),
        met_gate,
        disclosed,
    };

    ledger.system_target_delay_samples = Some(selected_d as u32);
    ledger.system_target_delay_ms = Some(selected_d as f64 / cfg.fs * 1000.0);
    ledger.actual_total_delay_samples = Some(actual_samples);
    ledger.actual_total_delay_ms = Some(actual_samples as f64 / cfg.fs * 1000.0);
    ledger.remaining_budget_samples = Some(total_budget_samples.saturating_sub(actual_samples));

    let mut all_notes = notes;
    all_notes.push(format!(
        "已应用逐 lane HF 绝对增益 lane_scales（1 kHz |W_t|，线性幅度）：{:?}；HF FIR 系数与 lane 元数据已按此乘算，system_metrics 已按最终 HF FIR 重算（提供逐 lane 目标时 HF 卫星输入按各自 lane 目标、sub 输入按单一系统目标；未提供时沿用单一系统目标）。",
        hf_lane_scales
    ));
    all_notes.push(hf_refine_note);
    all_notes.push(role_window_note);
    if let Some(note) = multipoint_ranking_note {
        all_notes.push(note);
    }
    all_notes.push(
        "best-effort 时内部质量门未过仍返回方案：调用方必须向用户如实披露 met_gate=false 与未达标指标。"
            .to_string(),
    );
    if !warnings.is_empty() {
        all_notes.extend(warnings);
    }
    if let Some(reason) = multipoint_compromise_note {
        all_notes.push(reason);
    }
    if let Some(reason) = multipoint_acoustic_risk_note {
        all_notes.push(reason);
    }
    if multipoint_acoustic_risk.is_some() {
        all_notes.push(
            "multipoint_acoustic_risk：按最终导出 LF/HF + plant IR 的模型预测时域响应（含 plant 传播/房间到达，不是数字延迟预算、不是实测、不是 Dirac 合格结论）逐座位核对；每个座位作为评估参考独立计算，各 HF 输入 lane 的峰前窗使用其角色窗口（main 2 ms / support 5 ms；任一 Sub 15 ms），sub 输入使用 15 ms 窗（48 kHz 对应 96/240/720 samples），并记录 channels[].pre_window_samples 真值与 channels[].role（HF lane 为 main/support，sub 输入为 sub）；最差峰前幅度/能量摘要见 multipoint_acoustic_risk_worst（索引为报告内位置顺序，仅披露）；每个输入声道为总输出响应（HF 输入=LF 汇总+对应 HF；sub 输入=LF 支路汇总），未按单只扬声器隔离输出（sub 输入为 LF 汇总，不单独隔离某只超低音输出）；max_pre_peak_db/max_pre_energy_db 超出内部 -40 dB 仅作披露，不参与候选排序/预算/内部质量门/资格判断。"
                .to_string(),
        );
    }
    if multipoint_compromise.is_some() {
        all_notes.push(
            "multipoint_compromise：由最终导出 LF/HF 的模型预测 TotalResponse 计算，仅含参与优化的 design 位置（validation/holdout 仍在 position_reports）；reference 为权重最大的 design 位置；报告权重 reference=2.0 / other_weighted_average=0.5 / worst_other=0.25；多设计位置时候选排序使用同一权重公式的种子 LF/候选 HF 预测混合相位折中总分（幅度加权代价 + 相位加权代价/5，与设计器单点 lane 得分同口径；最终报告仍以最终导出 LF/HF 重算，并分别给出 weighted_cost_db / weighted_phase_cost_deg / weighted_total_score），不改变内部质量门/资格判断；模型预测且可为合成数据，不是实测、不是 Dirac 合格结论。"
                .to_string(),
        );
    }

    Ok(SinglePointBudgetOutcome {
        status: if met_gate {
            SinglePointStatus::MetGate
        } else {
            SinglePointStatus::BestEffortGateFailed
        },
        met_gate,
        best_effort: !met_gate,
        budget: ledger,
        config: adjusted,
        hf: Some(hf_result),
        lf: Some(lf),
        plan_bytes: Some(plan_bytes),
        filter_package: Some(filter_package),
        system_metrics,
        gate,
        candidates: reports,
        selected_candidate: Some(chosen_flat),
        hf_lane_scales,
        lf_max_gain_db,
        hf_refine_iterations,
        hf_budget_report,
        lf_mimo_enabled: true,
        multipoint_compromise,
        multipoint_acoustic_risk,
        multipoint_acoustic_risk_worst,
        notes: all_notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::joint::run_joint_calibration;
    use crate::linalg::Cx;
    use crate::metrics::{evaluate_system, evaluate_system_with_lane_targets};
    use crate::sim::{synthetic_plants, synthetic_target, SimSpec};
    use khaen_core::plan::Plan;

    fn fixture() -> (DualRateConfig, Crossover, PlantSet, TargetCurve, Weights) {
        let cfg = DualRateConfig::default();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let (mut plants, _) = synthetic_plants(&cfg, &SimSpec::default()).expect("synthetic plant");
        // 单测点（皇帝位）入口：只保留参考位置，验证确为单点退化而非多点折中。
        plants.positions.truncate(1);
        let target = synthetic_target(&cfg);
        let weights = Weights::default_for(&cfg);
        (cfg, xover, plants, target, weights)
    }

    /// 合成 2 测量位置 PlantSet（默认布局下权重 1.0 / 0.7，两位置 IR 不同）。
    /// 非实测、非 Dirac：仅用于验证库级多点路径与跨位置加权是否真实生效。
    fn multi_fixture() -> (DualRateConfig, Crossover, PlantSet, TargetCurve, Weights) {
        let cfg = DualRateConfig::default();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let (plants, _) = synthetic_plants(
            &cfg,
            &SimSpec {
                n_positions: 2,
                ..SimSpec::default()
            },
        )
        .expect("synthetic 2-position plant");
        let target = synthetic_target(&cfg);
        let weights = Weights::default_for(&cfg);
        (cfg, xover, plants, target, weights)
    }

    fn candidate() -> SinglePointCandidate {
        SinglePointCandidate {
            label: "test-taps1024-d0.5-p0.75".to_string(),
            taps: 1024,
            delay_fraction: 0.5,
            phase_budget_fraction: 0.75,
            role: ChannelRole::Main,
            lf_taps: None,
        }
    }

    fn request_with(total_ms: f64, threshold_db: f64) -> SinglePointBudgetRequest {
        SinglePointBudgetRequest {
            total_latency_budget_ms: total_ms,
            other_stages_delay_ms: 20.0,
            candidates: vec![candidate()],
            pre_ringing_threshold_db: threshold_db,
            joint_rounds: Some(1),
            plan_options: PlanExportOptions::default(),
            hf_lane_targets: Vec::new(),
            sub_lane_targets: Vec::new(),
            hf_lane_roles: Vec::new(),
        }
    }

    #[test]
    fn lane_scales_are_recorded_and_applied_to_hf_fir() {
        let (cfg, xover, plants, target, weights) = fixture();
        let req = request_with(120.0, -40.0);
        let out = design_single_point_budget(&plants, &cfg, &xover, &target, &weights, &req)
            .expect("合法单测点预算设计必须有结果");
        let hf = out.hf.as_ref().expect("HF 结果");
        let n_hf = plants.n_hf_speakers;
        assert_eq!(out.hf_lane_scales.len(), n_hf, "逐 lane 增益必须完整记录");
        assert_eq!(hf.lanes.len(), n_hf);
        assert!(
            out.hf_lane_scales.iter().all(|s| s.is_finite() && *s > 0.0),
            "lane_scales 必须全为有限正数：{:?}",
            out.hf_lane_scales
        );
        assert!(
            out.hf_lane_scales.iter().any(|s| (*s - 1.0).abs() > 1e-6),
            "夹具下 lane_scales 不应全为 1：{:?}",
            out.hf_lane_scales
        );
        assert!(
            out.notes.iter().any(|n| n.contains("lane_scales")),
            "notes 必须注明已应用 lane_scales"
        );
        assert_eq!(out.hf_refine_iterations, 0);
        let lf_gain = out
            .lf_max_gain_db
            .expect("有效单点设计必须记录最终 LF MIMO 求解器最大增益");
        assert!(lf_gain.is_finite(), "lf_max_gain_db 必须有限：{lf_gain}");
        assert!(
            lf_gain <= weights.lf_max_gain_db + 0.2 + 1e-6,
            "LF MIMO 求解器最大增益 {lf_gain} dB 不得超过上限 {} + 0.2 dB 容差",
            weights.lf_max_gain_db
        );
        for (s, (lane, &scale)) in hf.lanes.iter().zip(&out.hf_lane_scales).enumerate() {
            let design = &lane.design;
            let coeffs = &design.coeffs;
            let peak = coeffs.iter().fold(0.0_f64, |a, c| a.max(c.abs()));
            assert!(
                (peak - design.peak_abs).abs() <= 1e-9 * peak.max(1.0),
                "lane {s} peak_abs 未与缩放后的系数同步：{} vs {peak}",
                design.peak_abs
            );
            assert!(
                (peak - design.ringing.peak_abs).abs() <= 1e-9 * peak.max(1.0),
                "lane {s} ringing.peak_abs 未同步"
            );
            // 缩放等价于把未缩放设计的所有系数乘同一标量：除以 scale 得到未缩放基线。
            let w = 2.0 * std::f64::consts::PI * 1_000.0 / out.config.fs;
            let (mut re, mut im) = (0.0_f64, 0.0_f64);
            for (n, c) in coeffs.iter().enumerate() {
                let phase = w * n as f64;
                re += c * phase.cos();
                im -= c * phase.sin();
            }
            let mag_scaled = (re * re + im * im).sqrt();
            let db_scaled = 20.0 * mag_scaled.max(1e-30).log10();
            let db_expected = 20.0 * scale.log10();
            let db_unscaled = db_scaled - db_expected;
            println!(
                "lane {s}: scale={scale:.6} ({db_expected:.3} dB) FIR@1k={db_scaled:.3} dB unscaled_baseline={db_unscaled:.3} dB"
            );
            assert!(
                (db_unscaled).abs() < 6.0,
                "未缩放基线应在 1 kHz 附近 0 dB（lane {s}: {db_unscaled:.3} dB）"
            );
            assert!(
                (db_scaled - (db_unscaled + db_expected)).abs() < 1e-9,
                "缩放后 1 kHz 绝对幅度必须正好变化 scale"
            );
        }
        // 同夹具对比：把已缩放 FIR 逐 lane 除以 scale 得到未缩放基线，用同一最终 LF 评估。
        let mut unscaled_hf = hf.solution.clone();
        for (s, coeffs) in unscaled_hf.fir.iter_mut().enumerate() {
            for c in coeffs.iter_mut() {
                *c /= out.hf_lane_scales[s];
            }
        }
        let lf = out.lf.as_ref().expect("最终 LF 解");
        let unscaled_total =
            crate::model::total_response(&plants, lf, &unscaled_hf, &xover, &out.config).unwrap();
        let unscaled_metrics = evaluate_system(&out.config, &plants, &unscaled_total, &target);
        for (label, idx) in [("HF 250-16k", 2usize), ("Full 25-16k", 3usize)] {
            println!(
                "{label}: unscaled rms_complex={:.4} dB -> scaled={:.4} dB (delta {:+.4} dB)",
                unscaled_metrics[idx].rms_complex_err_db,
                out.system_metrics[idx].rms_complex_err_db,
                out.system_metrics[idx].rms_complex_err_db
                    - unscaled_metrics[idx].rms_complex_err_db
            );
            assert!(
                (out.system_metrics[idx].rms_complex_err_db
                    - unscaled_metrics[idx].rms_complex_err_db)
                    .abs()
                    > 1e-4,
                "应用 lane_scales 必须改变 {label} 系统误差"
            );
        }
    }

    #[test]
    fn user_target_drives_hf_residual_targets_and_design() {
        let (cfg, xover, plants, target, weights) = fixture();
        let mut tilted = target.clone();
        let freqs = cfg.freqs();
        for (k, f) in freqs.iter().enumerate() {
            if *f < 2_000.0 {
                tilted.gain_db[k] -= 3.0;
            } else if *f > 4_000.0 {
                tilted.gain_db[k] += 6.0;
            }
        }
        let branches = build_branches(&plants, &cfg, &xover).unwrap();
        let seed_opts = JointOptions::from_config(&cfg);
        let seed = run_joint_calibration(&plants, &cfg, &xover, &target, &weights, &seed_opts)
            .expect("seed joint");
        let (flat_targets, flat_scales) =
            derive_hf_lane_targets(&plants, &cfg, &xover, &seed.lf, &target, &[], &weights)
                .unwrap();
        let (tilted_targets, _tilted_scales) =
            derive_hf_lane_targets(&plants, &cfg, &xover, &seed.lf, &tilted, &[], &weights)
                .unwrap();
        assert_eq!(flat_scales.len(), plants.n_hf_speakers);
        assert!(
            flat_scales.iter().all(|s| s.is_finite() && *s > 0.0),
            "lane_scales 必须全为有限正数：{flat_scales:?}"
        );
        // 覆盖全可听频段 20 Hz–20 kHz，而不是旧的 500 Hz–20 kHz。
        let pts = &flat_targets[0];
        assert!(pts.first().unwrap().freq_hz <= 25.0, "目标应从 ~20 Hz 起");
        assert!(
            pts.last().unwrap().freq_hz >= 19_000.0,
            "目标应覆盖到 ~20 kHz"
        );
        let max_diff = flat_targets[0]
            .iter()
            .zip(tilted_targets[0].iter())
            .map(|(a, b)| (a.mag_db - b.mag_db).abs())
            .fold(0.0_f64, f64::max);
        assert!(
            max_diff > 1.0,
            "非平坦用户目标必须改变逐 lane HF 残差目标：{max_diff}"
        );
        let cand = candidate();
        let ev_flat = search_strategy(
            &cfg,
            &branches,
            &flat_targets,
            0,
            &cand,
            60.0,
            20.0,
            -40.0,
            &[],
        )
        .unwrap()
        .solution
        .expect("flat target solution");
        let ev_tilt = search_strategy(
            &cfg,
            &branches,
            &tilted_targets,
            0,
            &cand,
            60.0,
            20.0,
            -40.0,
            &[],
        )
        .unwrap()
        .solution
        .expect("tilted target solution");
        let coeff_diff = ev_flat
            .selected
            .lanes
            .iter()
            .zip(ev_tilt.selected.lanes.iter())
            .map(|(a, b)| {
                a.design
                    .coeffs
                    .iter()
                    .zip(b.design.coeffs.iter())
                    .map(|(x, y)| (x - y).abs())
                    .fold(0.0_f64, f64::max)
            })
            .fold(0.0_f64, f64::max);
        assert!(
            coeff_diff > 1e-9,
            "不同用户目标应导出不同 HF FIR 系数：max_diff={coeff_diff}"
        );
    }

    /// 2 卫星合成夹具：lane0 用平直目标、lane1 用倾斜目标，验证 HF 逐 lane 残差目标
    /// 与 lane_scales 真正按 lane 所属目标推导；LF 种子与系统评估仍用单一系统 target。
    /// 合成数据，非实测、非 Dirac。
    #[test]
    fn per_lane_hf_targets_drive_lane_residuals_and_design() {
        let cfg = DualRateConfig::default();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let (plants, _) = synthetic_plants(
            &cfg,
            &SimSpec {
                n_speakers: 2,
                n_hf_speakers: 2,
                n_positions: 1,
                ..SimSpec::default()
            },
        )
        .expect("synthetic 2-lane plant");
        assert_eq!(plants.n_hf_speakers, 2);
        let target = synthetic_target(&cfg);
        let weights = Weights::default_for(&cfg);
        let mut tilted = target.clone();
        for (k, f) in cfg.freqs().iter().enumerate() {
            if *f < 2_000.0 {
                tilted.gain_db[k] -= 3.0;
            } else if *f > 4_000.0 {
                tilted.gain_db[k] += 6.0;
            }
        }
        let seed = run_joint_calibration(
            &plants,
            &cfg,
            &xover,
            &target,
            &weights,
            &JointOptions::from_config(&cfg),
        )
        .expect("seed joint");
        let max_diff = |a: &[Vec<TargetPoint>], b: &[Vec<TargetPoint>]| {
            a.iter()
                .zip(b.iter())
                .map(|(la, lb)| {
                    la.iter()
                        .zip(lb.iter())
                        .map(|(x, y)| (x.mag_db - y.mag_db).abs())
                        .fold(0.0_f64, f64::max)
                })
                .fold(0.0_f64, f64::max)
        };
        let (shared_targets, shared_scales) =
            derive_hf_lane_targets(&plants, &cfg, &xover, &seed.lf, &target, &[], &weights)
                .unwrap();
        let lane_targets_in = vec![target.clone(), tilted.clone()];
        let (mapped_targets, mapped_scales) = derive_hf_lane_targets(
            &plants,
            &cfg,
            &xover,
            &seed.lf,
            &target,
            &lane_targets_in,
            &weights,
        )
        .unwrap();
        assert_eq!(mapped_targets.len(), 2);
        assert_eq!(mapped_scales.len(), 2);
        let lane0_vs_lane1 = max_diff(&mapped_targets[0..1], &mapped_targets[1..2]);
        assert!(
            lane0_vs_lane1 > 1.0,
            "两条 lane 使用不同目标时 HF 残差目标必须不同：max_diff={lane0_vs_lane1}"
        );
        let lane0_vs_shared = max_diff(&mapped_targets[0..1], &shared_targets[0..1]);
        assert!(
            lane0_vs_shared < 1e-9,
            "lane0 与共用目标一致时应与旧行为逐点相同：max_diff={lane0_vs_shared}"
        );
        let lane1_vs_shared = max_diff(&mapped_targets[1..2], &shared_targets[1..2]);
        assert!(
            lane1_vs_shared > 1.0,
            "lane1 的倾斜目标必须改变该 lane 的 HF 残差目标：max_diff={lane1_vs_shared}"
        );
        assert!(
            mapped_scales.iter().all(|s| s.is_finite() && *s > 0.0),
            "lane_scales 必须全为有限正数：{mapped_scales:?}"
        );
        assert!(
            (mapped_scales[1] - shared_scales[1]).abs() > 1e-4,
            "lane1 的倾斜目标必须改变该 lane 的绝对值缩放：{:?} vs {:?}",
            mapped_scales,
            shared_scales
        );
        // 预算设计入口：逐 lane 目标生效并给出一致结果。
        let mut req = request_with(60.0, -40.0);
        req.hf_lane_targets = lane_targets_in.clone();
        let out = design_single_point_budget(&plants, &cfg, &xover, &target, &weights, &req)
            .expect("逐 lane 目标预算设计必须有结果");
        assert_eq!(out.hf_lane_scales.len(), 2);
        assert!(
            out.hf_lane_scales.iter().all(|s| s.is_finite() && *s > 0.0),
            "逐 lane 目标下 lane_scales 必须全为有限正数：{:?}",
            out.hf_lane_scales
        );
        let base = design_single_point_budget(
            &plants,
            &cfg,
            &xover,
            &target,
            &weights,
            &request_with(60.0, -40.0),
        )
        .expect("单一目标预算设计必须有结果");
        // system_metrics 必须按逐 lane HF 目标评估：与同一最终滤波包 + 逐 lane 目标重算一致，
        // 且不同于旧单一目标评估；未提供逐 lane 目标（base）仍与旧 evaluate_system 一致。
        let pkg = out
            .filter_package
            .as_ref()
            .expect("逐 lane 目标结果必须含滤波包");
        let total =
            crate::model::total_response(&plants, &pkg.lf, &pkg.hf, &pkg.crossover, &pkg.config)
                .expect("逐 lane 结果滤波包总响应");
        let expected = evaluate_system_with_lane_targets(
            &pkg.config,
            &plants,
            &total,
            &pkg.target,
            &lane_targets_in,
        )
        .expect("逐 lane 目标系统指标必须可评估");
        assert_eq!(out.system_metrics.len(), expected.len());
        for (a, b) in out.system_metrics.iter().zip(expected.iter()) {
            assert_eq!(a.name, b.name);
            for (label, x, y) in [
                (
                    "rms_complex_err_db",
                    a.rms_complex_err_db,
                    b.rms_complex_err_db,
                ),
                (
                    "avg_mag_dev_mean_db",
                    a.avg_mag_dev_mean_db,
                    b.avg_mag_dev_mean_db,
                ),
                (
                    "phase_rms_err_deg",
                    a.phase_rms_err_deg,
                    b.phase_rms_err_deg,
                ),
                (
                    "mag_mean_abs_dev_db",
                    a.mag_mean_abs_dev_db,
                    b.mag_mean_abs_dev_db,
                ),
                (
                    "mean_group_delay_ms",
                    a.mean_group_delay_ms,
                    b.mean_group_delay_ms,
                ),
            ] {
                assert!(
                    (x - y).abs() < 1e-9,
                    "system_metrics[{}].{label} 必须等于逐 lane 目标重算：{x} vs {y}",
                    a.name
                );
            }
        }
        let single_on_out = evaluate_system(&pkg.config, &plants, &total, &pkg.target);
        println!(
            "per-lane design system_metrics vs single-target on same final filters: HF rms {:.6} vs {:.6} dB; HF avg_mag {:.6} vs {:.6} dB; Full rms {:.6} vs {:.6} dB; Full avg_mag {:.6} vs {:.6} dB; lane_scales={:?}",
            out.system_metrics[2].rms_complex_err_db,
            single_on_out[2].rms_complex_err_db,
            out.system_metrics[2].avg_mag_dev_mean_db,
            single_on_out[2].avg_mag_dev_mean_db,
            out.system_metrics[3].rms_complex_err_db,
            single_on_out[3].rms_complex_err_db,
            out.system_metrics[3].avg_mag_dev_mean_db,
            single_on_out[3].avg_mag_dev_mean_db,
            out.hf_lane_scales
        );
        let hf_metric_delta = (out.system_metrics[2].avg_mag_dev_mean_db
            - single_on_out[2].avg_mag_dev_mean_db)
            .abs()
            .max(
                (out.system_metrics[2].rms_complex_err_db - single_on_out[2].rms_complex_err_db)
                    .abs(),
            );
        assert!(
            hf_metric_delta > 1e-3,
            "逐 lane 目标下 system_metrics 必须不同于单一目标评估：delta={hf_metric_delta}"
        );
        let base_pkg = base
            .filter_package
            .as_ref()
            .expect("单一目标结果必须含滤波包");
        let base_total = crate::model::total_response(
            &plants,
            &base_pkg.lf,
            &base_pkg.hf,
            &base_pkg.crossover,
            &base_pkg.config,
        )
        .expect("单一目标结果滤波包总响应");
        let base_single = evaluate_system(&base_pkg.config, &plants, &base_total, &base_pkg.target);
        for (a, b) in base.system_metrics.iter().zip(base_single.iter()) {
            assert_eq!(a.name, b.name);
            assert!(
                (a.rms_complex_err_db - b.rms_complex_err_db).abs() < 1e-9
                    && (a.avg_mag_dev_mean_db - b.avg_mag_dev_mean_db).abs() < 1e-9,
                "空 hf_lane_targets 必须保持旧 evaluate_system 数值：{:?} vs {:?}",
                a,
                b
            );
        }
        let scale_diff = out
            .hf_lane_scales
            .iter()
            .zip(base.hf_lane_scales.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f64, f64::max);
        assert!(
            scale_diff > 1e-4,
            "逐 lane 目标预算设计必须改变至少一条 lane 的 lane_scales：max_diff={scale_diff}"
        );
        // 长度不等于 n_hf_speakers 必须拒绝。
        let mut bad = request_with(60.0, -40.0);
        bad.hf_lane_targets = vec![target.clone()];
        assert!(
            design_single_point_budget(&plants, &cfg, &xover, &target, &weights, &bad).is_err(),
            "逐 lane 目标数量与 n_hf_speakers 不符必须报错"
        );
    }
    #[test]
    fn valid_single_point_budget_returns_decodable_plan_within_budget() {
        let (cfg, xover, plants, target, weights) = fixture();
        let req = request_with(60.0, -40.0);
        let out = design_single_point_budget(&plants, &cfg, &xover, &target, &weights, &req)
            .expect("合法单测点预算设计必须有结果");
        assert!(out.lf_mimo_enabled, "LF MIMO 必须保持开启");
        assert!(out.lf.is_some());
        assert!(
            out.multipoint_compromise.is_none(),
            "单点（1 位置）设计不应产出多点折中报告：{:?}",
            out.multipoint_compromise
        );
        assert!(
            !out.notes
                .iter()
                .any(|n| n.contains("multipoint_compromise 未生成")),
            "单点路径不应出现多点报告评估失败说明"
        );
        let bytes = out.plan_bytes.as_ref().expect("应产出 ABI v3 方案字节");
        assert!(!bytes.is_empty());
        let decoded = Plan::decode(bytes).expect("方案字节必须可解码");
        assert!(decoded.crossover.is_some(), "方案应含分频段");
        let matrix = decoded.matrix.as_ref().expect("方案应含矩阵段");
        assert!(matrix.rows > 0 && matrix.cols > 0, "方案应含非空 lane 矩阵");
        assert!(
            decoded.post_fir.is_none(),
            "生产导出应是 ABI v3 分叉支路 FIR，而非 post_fir"
        );
        assert!(out.selected_candidate.is_some());
        let actual = out.budget.actual_total_delay_samples.expect("实际延迟");
        let total = out.budget.total_budget_samples_floor;
        assert!(actual <= total, "实际总延迟 {actual} 应 <= 预算 {total}");
        assert_eq!(
            out.budget.resampler_side_delay_samples, 255,
            "夹具默认 taps_per_phase=16、lf_factor=16 → 重采样侧延迟 255 samples 必须显式披露"
        );
        assert!(
            out.budget.note.contains("名义 D_sys") && out.budget.note.contains("host admission"),
            "预算账本说明必须如实标明名义 D_sys 口径与 host admission 计入重采样侧延迟：{}",
            out.budget.note
        );
        assert_eq!(
            actual,
            out.budget.other_stages_samples_ceil + out.config.target_delay
        );
        assert_eq!(out.config.hf_taps, 1024);
        assert_eq!(
            out.config.target_delay,
            out.budget.system_target_delay_samples.unwrap() as usize
        );
        let hf = out.hf.as_ref().expect("HF 结果");
        assert_eq!(hf.lanes.len(), plants.n_hf_speakers);
        for l in &hf.lanes {
            assert_eq!(l.design.coeffs.len(), 1024);
        }
        assert!(out.filter_package.is_some());
        let pkg = out.filter_package.as_ref().unwrap();
        assert_eq!(pkg.hf.fir.len(), plants.n_hf_speakers);
        assert!(!out.gate.lane_gates.is_empty());
    }

    #[test]
    fn budget_change_redesigns_delay_and_plan() {
        let (cfg, xover, plants, target, weights) = fixture();
        // taps=2048 让 60 ms 与 90 ms 两种预算算出的 D_sys（960/1680 samples）都 < taps。
        let mut req_a = request_with(60.0, -40.0);
        req_a.candidates[0].taps = 2048;
        let mut req_b = request_with(90.0, -40.0);
        req_b.candidates[0].taps = 2048;
        let out_a = design_single_point_budget(&plants, &cfg, &xover, &target, &weights, &req_a)
            .expect("预算 A");
        let out_b = design_single_point_budget(&plants, &cfg, &xover, &target, &weights, &req_b)
            .expect("预算 B");
        let da = out_a.budget.system_target_delay_samples.expect("A D_sys");
        let db = out_b.budget.system_target_delay_samples.expect("B D_sys");
        assert_ne!(da, db, "不同预算应重选系统目标延迟 D_sys");
        assert!(db > da, "更大预算应允许更大 D_sys：{da} vs {db}");
        assert_ne!(
            out_a.budget.actual_total_delay_samples,
            out_b.budget.actual_total_delay_samples
        );
        assert_ne!(out_a.plan_bytes, out_b.plan_bytes, "方案应随预算重设计");
        assert!(
            out_a.budget.actual_total_delay_samples.unwrap()
                <= out_a.budget.total_budget_samples_floor
        );
        assert!(
            out_b.budget.actual_total_delay_samples.unwrap()
                <= out_b.budget.total_budget_samples_floor
        );
    }

    #[test]
    fn default_candidates_for_budget_grows_with_available_fir_budget() {
        let legacy = default_candidates();
        assert_eq!(legacy.len(), 2);
        let legacy_specs: Vec<(usize, f64)> =
            legacy.iter().map(|c| (c.taps, c.delay_fraction)).collect();
        assert_eq!(legacy_specs, vec![(2048, 0.0625), (2048, 0.5)]);

        // 60 ms - 20 ms = 1920 samples：加不出比 taps=2048 更大的候选，保持旧两项基线。
        let low = default_candidates_for_budget(1_920, 16_384);
        assert_eq!(
            low.iter()
                .map(|c| (c.taps, c.delay_fraction))
                .collect::<Vec<_>>(),
            legacy_specs,
            "低预算默认候选必须与旧网格完全一致"
        );

        // 120 ms - 20 ms = 4800 samples：追加 taps=4096@d0.5（D_sys=2400）。
        let mid = default_candidates_for_budget(4_800, 16_384);
        assert_eq!(mid.len(), 3);
        assert_eq!((mid[2].taps, mid[2].delay_fraction), (4096, 0.5));
        assert_eq!(mid[2].label, "taps4096-d0.5-p0.75");
        assert_eq!(mid[2].phase_budget_fraction, DEFAULT_PHASE_BUDGET_FRACTION);
        assert_eq!(mid[2].role, ChannelRole::Main);
        assert_eq!(mid[2].lf_taps, None);
        assert_eq!(
            mid[..2]
                .iter()
                .map(|c| (c.taps, c.delay_fraction))
                .collect::<Vec<_>>(),
            legacy_specs,
            "预算利用候选只能追加，旧基线保持在前"
        );

        // 240 ms - 20 ms = 10560 samples：追加 taps=8192@d0.5（D_sys=5280）与 taps=4096@d0.25（D_sys=2640）。
        let high = default_candidates_for_budget(10_560, 16_384);
        assert_eq!(high.len(), 4);
        assert_eq!(
            high[2..]
                .iter()
                .map(|c| (c.taps, c.delay_fraction, c.label.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (8192, 0.5, "taps8192-d0.5-p0.75"),
                (4096, 0.25, "taps4096-d0.25-p0.75"),
            ]
        );
        for (available, grid) in [(4_800, &mid), (10_560, &high)] {
            for c in grid.iter().skip(2) {
                let target = ((available as f64) * c.delay_fraction).floor() as usize;
                assert!(
                    c.taps > target,
                    "预算利用候选必须保证 D_sys={target} < taps={} 以免被回退",
                    c.taps
                );
                assert!(target < 16_384, "target_delay 必须 < nfft");
                assert!(c.taps <= 16_384);
            }
        }

        // 更大预算：0.5 需要 16384 超过上限 8192 → 跳过；改由 0.25→8192、0.125→4096 补齐，
        // 仍最多只追加 BUDGET_AWARE_DEFAULT_MAX_EXTRA_CANDIDATES 个候选。
        let huge = default_candidates_for_budget(20_000, 16_384);
        assert_eq!(huge.len(), 4);
        assert_eq!(
            huge[2..]
                .iter()
                .map(|c| (c.taps, c.delay_fraction))
                .collect::<Vec<_>>(),
            vec![(8192, 0.25), (4096, 0.125)]
        );
        assert!(huge.iter().all(|c| c.taps <= BUDGET_AWARE_DEFAULT_MAX_TAPS));

        // nfft 上限：taps 不得超过 nfft；nfft=2048 时没有可追加的更大 taps 候选。
        let capped = default_candidates_for_budget(4_800, 4_096);
        assert!(capped.iter().all(|c| c.taps <= 4_096));
        assert!(capped.iter().any(|c| c.taps == 4_096));
        let small_nfft = default_candidates_for_budget(4_800, 2_048);
        assert_eq!(
            small_nfft
                .iter()
                .map(|c| (c.taps, c.delay_fraction))
                .collect::<Vec<_>>(),
            legacy_specs
        );

        // 可用预算为 0：旧基线（走既有校验/预算不足行为）。
        let zero = default_candidates_for_budget(0, 16_384);
        assert_eq!(
            zero.iter()
                .map(|c| (c.taps, c.delay_fraction))
                .collect::<Vec<_>>(),
            legacy_specs
        );
    }

    #[test]
    fn default_grid_uses_budget_for_larger_taps_and_delay() {
        let (cfg, xover, plants, target, weights) = fixture();
        let design_at = |total_ms: f64| {
            let mut req = request_with(total_ms, -40.0);
            req.candidates.clear();
            design_single_point_budget(&plants, &cfg, &xover, &target, &weights, &req)
                .unwrap_or_else(|e| panic!("合法预算 {total_ms} ms 必须成功：{e:#}"))
        };
        let low = design_at(60.0);
        let mid = design_at(120.0);
        let high = design_at(240.0);

        let mut summaries = Vec::new();
        for (name, out, total_ms, expected_max_taps) in [
            ("60ms", &low, 60.0, 2048usize),
            ("120ms", &mid, 120.0, 4096),
            ("240ms", &high, 240.0, 8192),
        ] {
            let total_budget = (total_ms / 1000.0 * cfg.fs).floor() as usize;
            let actual = out
                .budget
                .actual_total_delay_samples
                .unwrap_or_else(|| panic!("{name}: 必须有实际延迟"));
            assert!(
                actual <= total_budget,
                "{name}: 实际延迟 {actual} 必须 <= 总预算 {total_budget}"
            );
            let bytes = out
                .plan_bytes
                .as_ref()
                .unwrap_or_else(|| panic!("{name}: 必须产出 ABI v3 方案字节"));
            let decoded = Plan::decode(bytes).expect("方案字节必须可按 ABI v3 解码");
            assert!(decoded.crossover.is_some(), "{name}: 应含分频段");
            assert!(decoded.post_fir.is_none(), "{name}: 应是 ABI v3 分叉支路");
            let max_taps = out
                .candidates
                .iter()
                .map(|c| c.taps)
                .max()
                .unwrap_or_default();
            assert_eq!(
                max_taps, expected_max_taps,
                "{name}: 候选评估应覆盖预算感知网格的最大 taps"
            );
            let chosen_idx = out.selected_candidate.expect("必须有选中候选");
            let report = &out.candidates[chosen_idx];
            assert!(report.selected);
            assert_eq!(out.config.hf_taps, report.taps);
            let d_sys = report
                .system_target_delay_samples
                .expect("选中候选必须带 D_sys");
            assert_eq!(out.config.target_delay as u32, d_sys);
            assert_eq!(out.budget.system_target_delay_samples, Some(d_sys));
            assert!(
                out.notes.iter().any(|n| n.contains("候选网格：")),
                "{name}: notes 必须披露候选网格"
            );
            println!(
                "{name}: selected={} taps={} D_sys={} actual={} met_gate={} score={:.6} graph_id={} plan_bytes={}",
                report.label,
                report.taps,
                d_sys,
                actual,
                report.met_gate,
                report.score,
                decoded.graph_id_hex(),
                bytes.len()
            );
            summaries.push((
                out.budget.system_target_delay_samples,
                out.config.hf_taps,
                decoded.graph_id_hex(),
                bytes.clone(),
            ));
        }
        let (low_s, mid_s, high_s) = (&summaries[0], &summaries[1], &summaries[2]);
        assert_ne!(
            low_s, mid_s,
            "60ms 与 120ms 必须在 D_sys/taps/方案上真正重新设计"
        );
        assert_ne!(
            mid_s, high_s,
            "120ms 与 240ms 必须在 D_sys/taps/方案上真正重新设计"
        );
        assert_ne!(
            low_s, high_s,
            "60ms 与 240ms 必须在 D_sys/taps/方案上真正重新设计"
        );
        // 240ms 的可用预算更大，其默认网格必须提供比 120ms 更大的 D_sys 目标候选（taps=8192@d0.5）。
        assert!(
            high.candidates
                .iter()
                .any(|c| c.taps == 8192 && c.delay_fraction == 0.5 && c.within_budget),
            "240ms 应评估 taps8192@d0.5 预算利用候选"
        );
        assert!(
            mid.candidates
                .iter()
                .any(|c| c.taps == 4096 && c.delay_fraction == 0.5 && c.within_budget),
            "120ms 应评估 taps4096@d0.5 预算利用候选"
        );
    }

    #[test]
    fn quality_gate_failure_returns_best_effort_plan_not_err() {
        let (cfg, xover, plants, target, weights) = fixture();
        // -120 dB 预响应门远严于默认 -40 dB：内部质量门必然拒绝。
        let req = request_with(60.0, -120.0);
        let out = design_single_point_budget(&plants, &cfg, &xover, &target, &weights, &req)
            .expect("内部质量门失败不得 Err，必须返回 best-effort 结果");
        assert_eq!(out.status, SinglePointStatus::BestEffortGateFailed);
        assert!(!out.met_gate);
        assert!(out.best_effort);
        assert!(out.plan_bytes.is_some(), "best-effort 仍须产出可用方案");
        assert!(!out.gate.disclosed.is_empty(), "必须如实披露未达标项");
        assert!(
            !out.gate.failed_lanes.is_empty() || !out.candidates[0].feasible,
            "严格预响应门应记录失败 lane 或不可行候选"
        );
        assert!(Plan::decode(out.plan_bytes.as_ref().unwrap()).is_ok());
        if let Some(peak) = out.gate.worst_pre_peak_db {
            assert!(
                peak > req.pre_ringing_threshold_db,
                "应记录未达标的预响应峰 {peak}"
            );
        }
    }

    #[test]
    fn minimum_required_prefers_feasible_candidates_over_theoretical_phase_bound() {
        let feasible_and_infeasible = [(1000usize, false), (900, true), (800, true)];
        assert_eq!(
            minimum_feasible_candidate_delay_samples(
                feasible_and_infeasible.into_iter(),
                Some(700)
            ),
            Some(800),
            "有可行候选时不得选用更小的不可行候选或理论相位下界"
        );
        let all_infeasible = [(600usize, false), (500, false)];
        assert_eq!(
            minimum_feasible_candidate_delay_samples(all_infeasible.into_iter(), Some(450)),
            Some(450),
            "没有可行候选时才回退理论相位下界"
        );
        assert_eq!(
            minimum_feasible_candidate_delay_samples(std::iter::empty(), None),
            None
        );
    }

    #[test]
    fn insufficient_budget_returns_structured_budget_insufficient() {
        let (cfg, xover, plants, target, weights) = fixture();
        let req = request_with(10.0, -40.0);
        let out = design_single_point_budget(&plants, &cfg, &xover, &target, &weights, &req)
            .expect("预算不足不是 Err，应结构化返回");
        assert_eq!(out.status, SinglePointStatus::BudgetInsufficient);
        assert!(out.plan_bytes.is_none());
        assert!(
            out.lf_max_gain_db.is_none(),
            "BudgetInsufficient 没有最终 LF 解，lf_max_gain_db 必须为 None"
        );
        assert!(
            out.budget.minimum_required_total_delay_samples.unwrap_or(0)
                > out.budget.total_budget_samples_floor,
            "应给出超过当前预算的最小所需延迟"
        );
    }

    #[test]
    fn invalid_inputs_return_err() {
        let (cfg, xover, plants, target, weights) = fixture();
        let mut bad_target = target.clone();
        bad_target.gain_db[0] = f64::NAN;
        let error = design_single_point_budget(
            &plants,
            &cfg,
            &xover,
            &bad_target,
            &weights,
            &request_with(60.0, -40.0),
        )
        .expect_err("非有限顶层目标必须 fail-closed");
        assert!(
            error.to_string().contains("target.gain_db"),
            "顶层目标非有限错误信息必须指出字段：{error}"
        );
        let mut bad_hf_targets = request_with(60.0, -40.0);
        bad_hf_targets.hf_lane_targets = vec![target.clone(); plants.n_hf_speakers];
        bad_hf_targets.hf_lane_targets[0].gain_db[0] = f64::INFINITY;
        let error =
            design_single_point_budget(&plants, &cfg, &xover, &target, &weights, &bad_hf_targets)
                .expect_err("非有限逐 HF lane 目标必须 fail-closed");
        assert!(
            error.to_string().contains("HF lane 0 目标曲线"),
            "逐 HF lane 非有限错误信息必须指出 lane：{error}"
        );
        let mut bad = request_with(60.0, -40.0);
        bad.total_latency_budget_ms = -1.0;
        assert!(
            design_single_point_budget(&plants, &cfg, &xover, &target, &weights, &bad).is_err()
        );
        bad.total_latency_budget_ms = f64::NAN;
        assert!(
            design_single_point_budget(&plants, &cfg, &xover, &target, &weights, &bad).is_err()
        );
        bad.total_latency_budget_ms = 60.0;
        bad.other_stages_delay_ms = f64::INFINITY;
        assert!(
            design_single_point_budget(&plants, &cfg, &xover, &target, &weights, &bad).is_err()
        );
        let mut bad_taps = request_with(60.0, -40.0);
        bad_taps.candidates[0].taps = 0;
        assert!(
            design_single_point_budget(&plants, &cfg, &xover, &target, &weights, &bad_taps)
                .is_err()
        );
        let mut bad_target = target.clone();
        bad_target.gain_db.pop();
        assert!(design_single_point_budget(
            &plants,
            &cfg,
            &xover,
            &bad_target,
            &weights,
            &request_with(60.0, -40.0)
        )
        .is_err());
        let mut empty = plants.clone();
        empty.positions.clear();
        assert!(design_single_point_budget(
            &empty,
            &cfg,
            &xover,
            &target,
            &weights,
            &request_with(60.0, -40.0)
        )
        .is_err());
    }

    #[test]
    fn sub_lane_targets_length_dimension_and_finiteness_are_checked() {
        let (cfg, xover, plants, target, weights) = fixture();
        let n_sub = plants.n_inputs - plants.n_hf_speakers;
        assert!(n_sub >= 1, "fixture 必须至少含一只 sub 输入");
        let mut req = request_with(60.0, -40.0);
        req.sub_lane_targets = vec![target.clone(); n_sub + 1];
        let err = design_single_point_budget(&plants, &cfg, &xover, &target, &weights, &req)
            .expect_err("sub 目标数量不符必须 Err");
        assert!(
            err.to_string().contains("逐 sub lane 目标曲线数量"),
            "{err:#}"
        );
        let mut short = target.clone();
        short.gain_db.pop();
        req.sub_lane_targets = vec![short; n_sub];
        let err = design_single_point_budget(&plants, &cfg, &xover, &target, &weights, &req)
            .expect_err("sub 目标 gain_db 长度不符必须 Err");
        assert!(
            err.to_string().contains("sub lane 0 目标曲线 gain_db 长度"),
            "{err:#}"
        );
        let mut nan = target.clone();
        nan.gain_db[0] = f64::NAN;
        req.sub_lane_targets = vec![nan; n_sub];
        let err = design_single_point_budget(&plants, &cfg, &xover, &target, &weights, &req)
            .expect_err("sub 目标 gain_db 非有限必须 Err");
        assert!(
            err.to_string()
                .contains("sub lane 0 目标曲线 gain_db 必须全为有限值"),
            "{err:#}"
        );
        // 合法 sub 目标（全等于 target）进入设计路径，不因 sub 校验被拒
        req.sub_lane_targets = vec![target.clone(); n_sub];
        let out = design_single_point_budget(&plants, &cfg, &xover, &target, &weights, &req)
            .expect("合法 sub 目标设计不应输入错误");
        assert!(matches!(
            out.status,
            SinglePointStatus::MetGate
                | SinglePointStatus::BestEffortGateFailed
                | SinglePointStatus::BudgetInsufficient
        ));
    }

    #[test]
    fn multiple_positions_are_supported_and_weighted() {
        let (cfg, xover, plants, target, weights) = multi_fixture();
        assert_eq!(plants.n_positions(), 2, "夹具必须含 2 个测量位置");
        // position_weights() 归一化为和为 1：原始权重 1.0 / 0.7 → 1/1.7、0.7/1.7。
        // 第二位置权重非零，确保它有效参与加权目标与指标（不是仅保留参考位）。
        let pos_weights = plants.position_weights();
        assert_eq!(pos_weights.len(), 2, "两个测量位置都必须有权重");
        assert!(
            (pos_weights[0] - 1.0 / 1.7).abs() < 1e-12
                && (pos_weights[1] - 0.7 / 1.7).abs() < 1e-12,
            "跨位置权重必须来自 PlantSet 并归一化，实际 {pos_weights:?}"
        );
        assert_eq!(
            reference_position(&plants),
            0,
            "参考听位应为权重最大的第 0 位置"
        );
        let out = design_single_point_budget(
            &plants,
            &cfg,
            &xover,
            &target,
            &weights,
            &request_with(120.0, -40.0),
        )
        .expect("合法多点预算设计必须有结果");

        let bytes = out
            .plan_bytes
            .as_ref()
            .expect("多点设计必须产出 ABI v3 方案字节");
        let decoded = Plan::decode(bytes).expect("多点方案字节必须可解码");
        assert!(decoded.crossover.is_some(), "方案应含分频段");
        assert!(decoded.matrix.is_some(), "方案应含矩阵段");
        assert!(decoded.post_fir.is_none(), "ABI v3 无 post_fir 段");

        // met_gate 必须是真实布尔结果：状态、outcome 与 gate 报告三者一致，
        // 且 best-effort 时如实披露未达标项（D-62）。
        assert_eq!(out.best_effort, !out.met_gate);
        assert_eq!(out.met_gate, out.gate.met_gate);
        match out.status {
            SinglePointStatus::MetGate => {
                assert!(out.met_gate, "MetGate 必须对应 met_gate=true");
                assert!(out.gate.disclosed.is_empty(), "达标时不应有未达标披露");
            }
            SinglePointStatus::BestEffortGateFailed => {
                assert!(
                    !out.met_gate,
                    "BestEffortGateFailed 必须对应 met_gate=false"
                );
                assert!(
                    !out.gate.disclosed.is_empty(),
                    "best-effort 方案必须如实披露未达标项"
                );
            }
            SinglePointStatus::BudgetInsufficient => {
                panic!("120 ms 预算下不应返回 BudgetInsufficient：{out:?}");
            }
        }

        let names: Vec<&str> = out.system_metrics.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["LF 25-150", "Xover 150-250", "HF 250-16k", "Full 25-16k"],
            "system_metrics 必须覆盖现有标准四频带"
        );
        for m in &out.system_metrics {
            assert!(
                m.rms_complex_err_db.is_finite(),
                "{} 的加权 RMS 复误差必须为有限值，实际 {}",
                m.name,
                m.rms_complex_err_db
            );
        }
        assert!(out.selected_candidate.is_some(), "必须记录选中候选");
        assert_eq!(out.hf_lane_scales.len(), plants.n_hf_speakers);
        eprintln!(
            "[multi-point] 2 positions weights={:?} status={:?} met_gate={} selected={:?}",
            plants.position_weights(),
            out.status,
            out.met_gate,
            out.selected_candidate
        );
        for m in &out.system_metrics {
            eprintln!(
                "[multi-point] {} rms_complex_err_db={:.6} ref={:.6} avg_mag_dev_mean_db={:.6} spatial_std_mean_db={:.6}",
                m.name,
                m.rms_complex_err_db,
                m.ref_rms_complex_err_db,
                m.avg_mag_dev_mean_db,
                m.spatial_std_mean_db
            );
        }

        // 多点折中只读报告：必须挂在 outcome 上、覆盖全部 design 位置、逐座位指标有限，
        // 并与最终导出 LF/HF 的模型预测 TotalResponse 重算结果逐字段一致。
        let report = out
            .multipoint_compromise
            .as_ref()
            .expect("多点（2 位置）设计必须产出 multipoint_compromise 只读报告");
        assert_eq!(
            report.positions.len(),
            plants.n_positions(),
            "报告必须覆盖全部参与优化的 design 位置"
        );
        assert_eq!(
            report.reference_position,
            reference_position(&plants),
            "reference_position 必须是权重最大的 design 位置"
        );
        assert_eq!(report.reference_position, 0);
        assert_eq!(report.band_hz, COMPROMISE_FULL_BAND_HZ);
        assert_eq!(report.band_hz, (20.0, 20_000.0));
        assert!((report.emphasis.reference - 2.0).abs() < 1e-12);
        assert!((report.emphasis.other_weighted_average - 0.5).abs() < 1e-12);
        assert!((report.emphasis.worst_other - 0.25).abs() < 1e-12);
        assert_eq!(
            report.positions.iter().filter(|p| p.is_reference).count(),
            1,
            "必须恰好一个参考位"
        );
        for (idx, pos) in report.positions.iter().enumerate() {
            assert_eq!(pos.position_index, idx);
            assert_eq!(pos.is_reference, idx == report.reference_position);
            assert!(pos.magnitude_mean_abs_dev_db.is_finite());
            assert!(pos.magnitude_max_abs_dev_db.is_finite());
            assert!(pos.magnitude_mean_signed_dev_db.is_finite());
            assert!(pos.complex_rms_err_db.is_finite());
            assert!(pos.phase_rms_err_deg.is_finite());
            assert!(pos.magnitude_samples > 0);
        }
        assert!(report.reference_error_db.is_finite());
        assert!(report.other_weighted_average_error_db.is_finite());
        assert!(report.worst_other_error_db.is_finite());
        assert!(report.worst_other_excess_over_reference_db.is_finite());
        assert!(report.weighted_cost_db.is_finite());
        assert_ne!(report.worst_other_position, report.reference_position);
        // 用最终导出滤波包重算 TotalResponse + 目标，逐字段核对报告来源（不是外层迭代前旧 total）。
        let pkg = out
            .filter_package
            .as_ref()
            .expect("多点设计必须产出 FilterPackage");
        let final_total = total_response(&plants, &pkg.lf, &pkg.hf, &pkg.crossover, &pkg.config)
            .expect("最终导出 LF/HF 的 TotalResponse");
        let final_targets = input_targets_with_lane_and_sub_targets(
            &plants,
            &pkg.config,
            &pkg.crossover,
            &pkg.target,
            &[],
            &[],
        )
        .expect("最终导出目标");
        let recomputed = evaluate_multipoint_compromise_with_input_targets(
            &pkg.config,
            &plants,
            &final_total,
            &final_targets,
            COMPROMISE_FULL_BAND_HZ,
            &MULTIPOINT_COMPROMISE_REPORT_EMPHASIS,
        )
        .expect("最终导出重算折中报告");
        assert_eq!(
            serde_json::to_value(report).unwrap(),
            serde_json::to_value(&recomputed).unwrap(),
            "outcome.multipoint_compromise 必须与最终导出 LF/HF 重算逐字段一致"
        );
        let selected = out
            .candidates
            .iter()
            .find(|c| c.selected)
            .expect("必须有一个 selected 候选");
        let cost = selected
            .multipoint_compromise_cost_db
            .expect("多设计位置候选必须记录折中代价");
        assert!(cost.is_finite());
        let phase_cost = selected
            .multipoint_compromise_phase_cost_deg
            .expect("多设计位置候选必须记录相位加权代价");
        assert!(phase_cost.is_finite() && phase_cost >= 0.0);
        let ranking_score = selected
            .multipoint_ranking_score
            .expect("多设计位置候选必须记录混合相位排序总分");
        assert!((ranking_score - (cost + phase_cost / 5.0)).abs() <= 1e-12);
        assert!((selected.objective_score - ranking_score).abs() <= 1e-12);
        assert!(
            out.notes.iter().any(|n| {
                n.contains("多点候选排序")
                    && n.contains("reference=2.0 / other_weighted_average=0.5 / worst_other=0.25")
                    && n.contains("不是实测、不是 Dirac 合格结论")
            }),
            "notes 必须说明多点候选排序口径与模型预测边界：{:?}",
            out.notes
        );
        assert!(
            out.notes.iter().any(|n| {
                n.contains("multipoint_compromise") && n.contains("不改变内部质量门/资格判断")
            }),
            "notes 必须说明最终折中报告不改变质量门/资格：{:?}",
            out.notes
        );
        let risks = out.multipoint_acoustic_risk.as_ref().unwrap_or_else(|| {
            panic!(
                "多设计位置必须产出逐座位声学时域风险报告；notes={:?}",
                out.notes
            )
        });
        assert_eq!(risks.len(), 2, "2 个设计位置各一份时域风险报告");
        for (index, risk) in risks.iter().enumerate() {
            assert_eq!(risk.reference_position, index);
            assert_eq!(risk.channels.len(), plants.n_inputs);
            assert!(risk.max_pre_peak_db.is_finite());
            assert!(risk.max_pre_energy_db.is_finite());
            assert_eq!(risk.limit_pre_peak_db, -40.0);
            for channel in &risk.channels {
                assert!(matches!(channel.pre_window_samples, 96 | 240 | 720));
                assert!(matches!(channel.role.as_str(), "main" | "support" | "sub"));
                assert!(channel.pre_peak_db.is_finite());
                assert!(channel.pre_energy_db.is_finite());
            }
            for (lane, gate) in out.gate.lane_gates.iter().enumerate() {
                assert_eq!(
                    risk.channels[lane].role, gate.role,
                    "HF lane {lane} 的 channels[].role 必须与门控角色一致"
                );
            }
            if plants.n_inputs > plants.n_hf_speakers {
                assert_eq!(
                    risk.channels[plants.n_hf_speakers].pre_window_samples, 720,
                    "sub 输入必须使用 15 ms = 720 samples 窗"
                );
                for channel in &risk.channels[plants.n_hf_speakers..] {
                    assert_eq!(channel.role, "sub", "sub 输入角色必须标 sub");
                }
            }
        }
        let worst = out
            .multipoint_acoustic_risk_worst
            .as_ref()
            .expect("多设计位置风险报告必须带最差摘要");
        let mut max_peak = (f64::NEG_INFINITY, 0usize, 0usize, String::new());
        let mut max_energy = (f64::NEG_INFINITY, 0usize, 0usize, String::new());
        for (position, risk) in risks.iter().enumerate() {
            for channel in &risk.channels {
                if channel.pre_peak_db > max_peak.0 {
                    max_peak = (
                        channel.pre_peak_db,
                        position,
                        channel.input,
                        channel.role.clone(),
                    );
                }
                if channel.pre_energy_db > max_energy.0 {
                    max_energy = (
                        channel.pre_energy_db,
                        position,
                        channel.input,
                        channel.role.clone(),
                    );
                }
            }
        }
        assert_eq!(worst.worst_pre_peak_db, max_peak.0);
        assert_eq!(worst.worst_pre_peak_position, max_peak.1);
        assert_eq!(worst.worst_pre_peak_input, max_peak.2);
        assert_eq!(worst.worst_pre_peak_role, max_peak.3);
        assert_eq!(worst.worst_pre_energy_db, max_energy.0);
        assert_eq!(worst.worst_pre_energy_position, max_energy.1);
        assert_eq!(worst.worst_pre_energy_input, max_energy.2);
        assert_eq!(worst.worst_pre_energy_role, max_energy.3);
        assert_eq!(worst.limit_pre_peak_db, -40.0);
        assert_eq!(worst.limit_pre_energy_db, -40.0);
        assert_eq!(
            worst.worst_pre_peak_exceeds_internal_limit,
            max_peak.0 > -40.0
        );
        assert_eq!(
            worst.worst_pre_energy_exceeds_internal_limit,
            max_energy.0 > -40.0
        );
        assert!(
            out.notes.iter().any(|n| {
                n.contains("multipoint_acoustic_risk")
                    && n.contains("sub 输入使用 15 ms 窗")
                    && n.contains("未按单只扬声器隔离输出")
                    && n.contains("multipoint_acoustic_risk_worst")
            }),
            "notes 必须披露声学时域风险口径与 sub 15 ms 汇总响应：{:?}",
            out.notes
        );
        println!(
            "multipoint_compromise: positions={} reference_position={} ref_err_db={:.6} other_avg_db={:.6} worst_other_db={:.6} worst_pos={} excess_db={:.6} cost_db={:.6} emphasis=({},{},{})",
            report.positions.len(),
            report.reference_position,
            report.reference_error_db,
            report.other_weighted_average_error_db,
            report.worst_other_error_db,
            report.worst_other_position,
            report.worst_other_excess_over_reference_db,
            report.weighted_cost_db,
            report.emphasis.reference,
            report.emphasis.other_weighted_average,
            report.emphasis.worst_other
        );
        for pos in &report.positions {
            println!(
                " [seat {}] {} ref={} raw_weight={:.6} norm_weight={:.6} mag_mean_abs={:.6} dB mag_max={:.6} dB mag_signed={:.6} dB phase_rms={:.6} deg complex_rms={:.6} dB samples={}",
                pos.position_index,
                pos.name,
                pos.is_reference,
                pos.raw_weight,
                pos.normalized_weight,
                pos.magnitude_mean_abs_dev_db,
                pos.magnitude_max_abs_dev_db,
                pos.magnitude_mean_signed_dev_db,
                pos.phase_rms_err_deg,
                pos.complex_rms_err_db,
                pos.magnitude_samples
            );
        }
    }

    #[test]
    fn multipoint_candidate_ranking_uses_compromise_cost() {
        let compliant_with_worse_cost = multipoint_candidate_sort_key(true, true, 0.0, 5.0, 100, 2);
        let noncompliant_with_better_cost =
            multipoint_candidate_sort_key(true, false, 0.5, 1.0, 100, 0);
        assert!(
            compliant_with_worse_cost < noncompliant_with_better_cost,
            "同门状态时声学内部线达标候选必须优先于未达标候选（即使折中代价更高）"
        );
        let gate_failed = multipoint_candidate_sort_key(false, true, 0.0, 0.0, 50, 0);
        assert!(
            compliant_with_worse_cost < gate_failed,
            "met_gate 仍必须是第一排序条件"
        );
        let near_line_worse_cost = multipoint_candidate_sort_key(true, false, 0.2, 8.0, 100, 1);
        let far_over_line_better_cost =
            multipoint_candidate_sort_key(true, false, 3.0, 1.0, 100, 0);
        assert!(
            near_line_worse_cost < far_over_line_better_cost,
            "均超内部线时必须先按超出量升序，不直接比较折中总分"
        );
        let same_excess_better_cost = multipoint_candidate_sort_key(true, false, 0.2, 2.0, 100, 0);
        assert!(
            same_excess_better_cost < near_line_worse_cost,
            "超出量相同时再按折中总分排序"
        );
        let (cfg, xover, plants, target, weights) = multi_fixture();
        let mut req = request_with(120.0, -40.0);
        req.candidates = vec![
            SinglePointCandidate::relaxed_delay(),
            SinglePointCandidate {
                label: "taps4096-d0.25-p0.75".to_string(),
                taps: 4096,
                delay_fraction: 0.25,
                phase_budget_fraction: DEFAULT_PHASE_BUDGET_FRACTION,
                role: ChannelRole::Main,
                lf_taps: None,
            },
        ];
        let out = design_single_point_budget(&plants, &cfg, &xover, &target, &weights, &req)
            .expect("多点双候选预算设计必须有结果");
        let eligible: Vec<_> = out
            .candidates
            .iter()
            .filter(|c| c.within_budget && !c.reason.contains("FIR 实际峰"))
            .collect();
        assert!(
            eligible.len() >= 2,
            "夹具必须产生至少两个预算内且峰一致的候选：{:?}",
            out.candidates
        );
        for c in &eligible {
            let cost = c
                .multipoint_compromise_cost_db
                .unwrap_or_else(|| panic!("候选 {} 缺少折中代价", c.label));
            assert!(cost.is_finite());
            let phase_cost = c
                .multipoint_compromise_phase_cost_deg
                .unwrap_or_else(|| panic!("候选 {} 缺少相位加权代价", c.label));
            assert!(phase_cost.is_finite() && phase_cost >= 0.0);
            let ranking_score = c
                .multipoint_ranking_score
                .unwrap_or_else(|| panic!("候选 {} 缺少混合相位排序总分", c.label));
            assert!((ranking_score - (cost + phase_cost / 5.0)).abs() <= 1e-12);
            assert!((c.objective_score - ranking_score).abs() <= 1e-12);
            let acoustic = c
                .acoustic_risk_worst
                .as_ref()
                .unwrap_or_else(|| panic!("候选 {} 缺少声学时域风险候选评价摘要", c.label));
            assert!(acoustic.worst_pre_peak_db.is_finite());
            assert!(acoustic.worst_pre_energy_db.is_finite());
            assert_eq!(acoustic.limit_pre_peak_db, -40.0);
            assert_eq!(
                c.multipoint_acoustic_risk_within_internal_line,
                Some(acoustic_risk_within_internal_line(acoustic)),
                "候选 {} 的内部声学线判定必须与最差摘要一致",
                c.label
            );
            let excess = c
                .multipoint_acoustic_risk_excess_db
                .unwrap_or_else(|| panic!("候选 {} 缺少声学风险超出量", c.label));
            let expected_excess = acoustic_risk_excess_db(acoustic);
            assert!(
                (excess - expected_excess).abs() <= 1e-12,
                "候选 {} 的声学风险超出量必须与最差摘要一致",
                c.label
            );
            assert_eq!(
                c.multipoint_acoustic_risk_within_internal_line,
                Some(expected_excess <= 0.0),
                "候选 {} 超出量为 0 当且仅当在内部线内",
                c.label
            );
        }
        let selected = out
            .candidates
            .iter()
            .find(|c| c.selected)
            .expect("必须选出候选");
        assert!(selected.within_budget);
        let selected_within_line = selected
            .acoustic_risk_worst
            .as_ref()
            .is_none_or(acoustic_risk_within_internal_line);
        for c in &eligible {
            if !selected.met_gate && c.met_gate {
                panic!("内部质量门优先于折中代价：未过门候选不应压过过门候选");
            }
            if c.met_gate == selected.met_gate {
                let c_within_line = c
                    .acoustic_risk_worst
                    .as_ref()
                    .is_none_or(acoustic_risk_within_internal_line);
                if c_within_line && !selected_within_line {
                    panic!(
                        "内部声学风险线候选评价优先于折中代价：未超线候选 {} 不应压过超线候选 {}",
                        c.label, selected.label
                    );
                }
                if c_within_line == selected_within_line {
                    let c_excess = c
                        .acoustic_risk_worst
                        .as_ref()
                        .map(acoustic_risk_excess_db)
                        .unwrap_or(0.0);
                    let selected_excess = selected
                        .acoustic_risk_worst
                        .as_ref()
                        .map(acoustic_risk_excess_db)
                        .unwrap_or(0.0);
                    assert!(
                        selected_excess <= c_excess + 1e-12,
                        "选中候选 {} acoustic_excess={} 不应大于同门/同声学线状态的 {} acoustic_excess={}",
                        selected.label,
                        selected_excess,
                        c.label,
                        c_excess
                    );
                    if (selected_excess - c_excess).abs() <= 1e-12 {
                        assert!(
                            selected.objective_score <= c.objective_score + 1e-12,
                            "选中候选 {} objective_score={} 不应大于同门/同线状态且同超出量的 {} objective_score={}",
                            selected.label,
                            selected.objective_score,
                            c.label,
                            c.objective_score
                        );
                    }
                }
            }
        }
        println!(
            "multipoint_candidate_ranking: selected={} met_gate={} acoustic_within_line={} objective={:.6} designer_score={:.6} candidates={:?}",
            selected.label,
            selected.met_gate,
            selected_within_line,
            selected.objective_score,
            selected.score,
            out.candidates
                .iter()
                .map(|c| (
                    c.label.clone(),
                    c.met_gate,
                    c.within_budget,
                    c.score,
                    c.objective_score,
                    c.acoustic_risk_worst.as_ref().map(|w| (
                        w.worst_pre_peak_db,
                        w.worst_pre_energy_db,
                        acoustic_risk_within_internal_line(w),
                    )),
                    c.selected
                ))
                .collect::<Vec<_>>()
        );
        // 跨候选择 LF/plant 预计算基线复用必须与逐候选重新预计算的声学时域风险逐字段一致。
        let lf = out.lf.as_ref().expect("多点设计必须产出 LF 解");
        let hf = &out.hf.as_ref().expect("多点设计必须产出 HF 结果").solution;
        let risk_options = AcousticReferenceCheckOptions::for_config(&out.config);
        let base = prepare_plan_acoustic_risk_base(
            &plants,
            &out.config,
            &xover,
            lf,
            true,
            risk_options.impulse_samples,
        )
        .expect("准备 LF/plant 风险预计算基线");
        let direct = verify_selected_plan_acoustic_positions_for_risk(
            &plants,
            &out.config,
            &xover,
            lf,
            hf,
            &risk_options,
        )
        .expect("逐候选重新预计算的声学风险");
        let reused = verify_prepared_plan_acoustic_risk_positions(
            &base,
            &plants,
            &out.config,
            &xover,
            lf,
            hf,
            &risk_options,
        )
        .expect("复用 LF/plant 基线的声学风险");
        assert_eq!(
            format!("{direct:?}"),
            format!("{reused:?}"),
            "复用 LF/plant 基线必须与逐候选重新预计算得到相同的声学时域风险报告"
        );
        let mut mismatch = risk_options.clone();
        mismatch.impulse_samples += 1;
        assert!(
            verify_prepared_plan_acoustic_risk_positions(
                &base,
                &plants,
                &out.config,
                &xover,
                lf,
                hf,
                &mismatch,
            )
            .is_err(),
            "预计算基线 impulse_samples 不匹配必须 fail-closed 返回 Err"
        );
    }

    #[test]
    fn second_position_ir_changes_multipoint_design_and_metrics() {
        let (cfg, xover, plants_a, target, weights) = multi_fixture();
        let req = request_with(120.0, -40.0);
        let out_a = design_single_point_budget(&plants_a, &cfg, &xover, &target, &weights, &req)
            .expect("基准多点设计必须有结果");

        // 只改第二测量位置的 IR（幅度 ×0.5、相位 +0.25 rad 的统一复数因子），
        // 参考听位（位置 0）与全部权重保持不变；若实现仍硬取 positions[0] 或忽略
        // 其余位置权重，设计结果/指标将完全相同。
        let mut plants_b = plants_a.clone();
        let factor = Cx::new(0.5, 0.25);
        for s in 0..plants_b.n_hf_speakers {
            for k in 0..plants_b.positions[1].h[s].len() {
                plants_b.positions[1].h[s][k] *= factor;
            }
        }
        assert_ne!(
            plants_a.positions[1].h[0][0], plants_b.positions[1].h[0][0],
            "夹具必须实际改变第二位置 IR"
        );
        assert_eq!(
            plants_a.positions[0].h, plants_b.positions[0].h,
            "参考听位 IR 必须保持不变"
        );
        assert_eq!(plants_a.position_weights(), plants_b.position_weights());

        let out_b = design_single_point_budget(&plants_b, &cfg, &xover, &target, &weights, &req)
            .expect("扰动第二位置后的多点设计必须有结果");

        let mut changed_metrics = Vec::new();
        for (ma, mb) in out_a.system_metrics.iter().zip(&out_b.system_metrics) {
            let diffs = [
                (
                    "rms_complex_err_db",
                    ma.rms_complex_err_db,
                    mb.rms_complex_err_db,
                ),
                (
                    "ref_rms_complex_err_db",
                    ma.ref_rms_complex_err_db,
                    mb.ref_rms_complex_err_db,
                ),
                (
                    "avg_mag_dev_mean_db",
                    ma.avg_mag_dev_mean_db,
                    mb.avg_mag_dev_mean_db,
                ),
                (
                    "avg_mag_dev_max_db",
                    ma.avg_mag_dev_max_db,
                    mb.avg_mag_dev_max_db,
                ),
                (
                    "mag_mean_abs_dev_db",
                    ma.mag_mean_abs_dev_db,
                    mb.mag_mean_abs_dev_db,
                ),
                (
                    "mag_max_abs_dev_db",
                    ma.mag_max_abs_dev_db,
                    mb.mag_max_abs_dev_db,
                ),
                (
                    "phase_rms_err_deg",
                    ma.phase_rms_err_deg,
                    mb.phase_rms_err_deg,
                ),
                (
                    "spatial_std_mean_db",
                    ma.spatial_std_mean_db,
                    mb.spatial_std_mean_db,
                ),
                (
                    "spatial_std_max_db",
                    ma.spatial_std_max_db,
                    mb.spatial_std_max_db,
                ),
            ];
            for (field, a, b) in diffs {
                if (a - b).abs() > 1e-6 {
                    changed_metrics.push(format!("{} {field}: {a:.6} → {b:.6}", ma.name));
                }
            }
        }
        assert!(
            !changed_metrics.is_empty(),
            "改变第二位置 IR 必须改变至少一项 system_metrics；若全部相同说明第二位置被静默忽略"
        );
        eprintln!(
            "[multi-point] 第二位置 IR 扰动后变化的指标（{} 项）：{}",
            changed_metrics.len(),
            changed_metrics.join("; ")
        );
        eprintln!(
            "[multi-point] plan_bytes 是否变化={}；hf_lane_scales A={:?} B={:?}",
            out_a.plan_bytes != out_b.plan_bytes,
            out_a.hf_lane_scales,
            out_b.hf_lane_scales
        );
        assert!(
            out_a.plan_bytes != out_b.plan_bytes || out_a.hf_lane_scales != out_b.hf_lane_scales,
            "第二位置 IR 变化必须影响设计本身（方案字节或 HF 逐 lane 增益/目标）"
        );
    }

    #[test]
    fn optional_outer_hf_lf_iteration_is_disclosed_and_consistent_with_exports() {
        let (cfg, xover, plants, target, weights) = fixture();
        let req = request_with(120.0, -40.0);
        let out = design_single_point_budget_with_hf_refine(
            &plants, &cfg, &xover, &target, &weights, &req,
        )
        .expect("启用外层迭代的合法设计必须有结果");
        assert_eq!(
            out.hf_refine_iterations, 0,
            "该单点夹具的新解折中/全带可能改善但逐座位声学风险劣化，必须被风险守卫拒绝（实际 {}）；notes={:?}",
            out.hf_refine_iterations, out.notes
        );
        assert!(
            out.notes.iter().any(|n| {
                n.contains("声学时域风险劣化")
                    && n.contains("原解 peak")
                    && n.contains("新解 peak")
                    && n.contains("energy")
            }),
            "单点外层迭代必须披露声学风险守卫的拒绝原因与原/新 peak/energy：{:?}",
            out.notes
        );
        assert!(
            out.notes.iter().any(|n| n.contains("外层 HF/LF 迭代")),
            "notes 必须说明是否执行/采用外层迭代及原因：{:?}",
            out.notes
        );
        assert!(
            out.notes
                .iter()
                .any(|n| n.contains("采用条件") || n.contains("未采用")),
            "notes 必须披露复合采纳判据（采用条件/未采用原因）：{:?}",
            out.notes
        );
        let hf = out.hf.as_ref().expect("HF 结果");
        let n_hf = plants.n_hf_speakers;
        assert_eq!(out.hf_lane_scales.len(), n_hf);
        assert!(out.hf_lane_scales.iter().all(|s| s.is_finite() && *s > 0.0));
        assert_eq!(hf.lanes.len(), n_hf);
        let budget_sel = hf.budget.as_ref().expect("预算信息").selected.clone();
        for (s, lane) in hf.lanes.iter().enumerate() {
            let coeffs = &lane.design.coeffs;
            let peak = coeffs.iter().fold(0.0_f64, |a, c| a.max(c.abs()));
            assert!(
                (peak - lane.design.peak_abs).abs() <= 1e-9 * peak.max(1.0),
                "lane {s} 峰值与缩放后系数不一致"
            );
            assert_eq!(
                lane.design.ringing.peak_index as u32, budget_sel.lanes[s].fir_delay_samples,
                "lane {s} 峰值必须等于声明延迟"
            );
            assert_eq!(
                budget_sel.lanes[s].design.coeffs, *coeffs,
                "选中预算 lane 的系数必须与导出的 HF FIR 一致（已应用 lane_scales）"
            );
        }
        // 导出滤波包与最终 HF 系数完全一致（导出的就是采用的解）。
        let package = out.filter_package.as_ref().expect("滤波包");
        assert_eq!(package.hf.fir, hf.solution.fir);
        // 预算/延迟约束不变。
        let total_budget_samples = (req.total_latency_budget_ms / 1000.0 * cfg.fs).floor() as usize;
        let actual = out
            .budget
            .actual_total_delay_samples
            .expect("实际延迟必须记录");
        assert!(
            actual <= total_budget_samples,
            "实际总延迟 {actual} 超出预算 {total_budget_samples}"
        );
        assert_eq!(
            out.budget.remaining_budget_samples,
            Some(total_budget_samples - actual)
        );
        // 候选报告与选中一致。
        let selected = out.selected_candidate.expect("选中下标");
        assert!(out.candidates[selected].selected);
        assert_eq!(
            out.candidates.iter().filter(|c| c.selected).count(),
            1,
            "只能有一个选中候选"
        );
        assert_eq!(out.gate.lane_gates.len(), n_hf);
        // 导出方案仍可解码且为 ABI v3 分叉支路 FIR。
        let decoded = Plan::decode(out.plan_bytes.as_ref().expect("方案字节")).expect("方案可解码");
        assert!(decoded.crossover.is_some());
        assert!(decoded.matrix.is_some());
        assert!(decoded.post_fir.is_none());
    }

    #[test]
    fn multipoint_outer_refine_rejected_by_acoustic_risk_when_other_guards_pass() {
        let (cfg, xover, mut plants, target, weights) = fixture();
        let mut second = plants.positions[0].clone();
        second.name = "第二位置（同响应复制）".to_string();
        second.weight = 0.7;
        plants.positions.push(second);
        assert_eq!(plants.n_positions(), 2);
        let req = request_with(120.0, -40.0);
        let out = design_single_point_budget_with_hf_refine(
            &plants, &cfg, &xover, &target, &weights, &req,
        )
        .expect("多设计位置启用外层迭代的合法设计必须有结果");
        assert_eq!(
            out.hf_refine_iterations, 0,
            "该夹具重设计应仅被声学时域风险守卫拒绝；notes={:?}",
            out.notes
        );
        let refine_note = out
            .notes
            .iter()
            .find(|n| n.contains("已尝试 1 次外层 HF/LF 迭代但未采用"))
            .unwrap_or_else(|| panic!("必须披露外层迭代未采用及原因：{:?}", out.notes));
        assert!(
            refine_note.contains("声学时域风险劣化"),
            "拒绝原因必须是声学时域风险守卫：{refine_note}"
        );
        assert!(
            refine_note.contains("多点混合相位折中总分（最终 LF/HF 模型预测"),
            "notes 必须披露多点混合相位折中总分守卫结果：{refine_note}"
        );
        assert!(
            refine_note.contains("原解 peak") && refine_note.contains("新解 peak"),
            "notes 必须披露原/新解答的最差峰前幅度与能量：{refine_note}"
        );
        // 拒绝原因落在风险守卫说明 full/multipoint 守卫已通过；再核对分带守卫与门禁条件也通过，
        // 以证明该夹具是端到端“仅声学时域风险守卫否决”（不是只靠较早的失败原因）。
        assert!(
            !out.met_gate,
            "该夹具原解内部质量门未过（best-effort），门禁不降级条件自动成立"
        );
        let band_part = refine_note
            .split("分带 rms_complex_err_db：")
            .nth(1)
            .and_then(|rest| rest.split("；保留原解").next())
            .unwrap_or_else(|| panic!("notes 缺少分带指标：{refine_note}"));
        for (name, marker) in [("LF", "LF "), ("Xover", "Xover "), ("HF", "HF ")] {
            let segment = band_part
                .split('、')
                .map(|s| s.trim())
                .find(|s| s.starts_with(marker))
                .unwrap_or_else(|| panic!("分带指标缺少 {name}：{band_part}"));
            let numbers = segment
                .trim_end_matches(" dB")
                .trim_start_matches(marker)
                .trim();
            let mut values = numbers.split("->");
            let old_db: f64 = values
                .next()
                .unwrap_or_else(|| panic!("分带 {name} 缺少原值：{band_part}"))
                .trim()
                .parse()
                .unwrap_or_else(|_| panic!("分带 {name} 原值不可解析：{band_part}"));
            let new_db: f64 = values
                .next()
                .unwrap_or_else(|| panic!("分带 {name} 缺少新值：{band_part}"))
                .trim()
                .parse()
                .unwrap_or_else(|_| panic!("分带 {name} 新值不可解析：{band_part}"));
            assert!(
                band_pair_acceptable(name, old_db, new_db).is_ok(),
                "该夹具分带守卫也必须通过（{name}: {old_db} -> {new_db}）：{refine_note}"
            );
        }
    }

    #[test]
    fn multipoint_outer_hf_refine_reports_compromise_guard() {
        let (cfg, xover, plants, target, weights) = multi_fixture();
        let req = request_with(120.0, -40.0);
        let out = design_single_point_budget_with_hf_refine(
            &plants, &cfg, &xover, &target, &weights, &req,
        )
        .expect("多设计位置启用外层迭代的合法设计必须有结果");
        assert!(out.hf_refine_iterations <= 2);
        assert!(
            out.notes.iter().any(|n| {
                n.contains("多点混合相位折中总分（最终 LF/HF 模型预测")
                    || n.contains("多点混合相位折中总分劣化")
            }),
            "多设计位置外层迭代必须披露逐座位折中代价守卫结果：{:?}",
            out.notes
        );
        assert!(
            out.notes.iter().any(|n| {
                n.contains("声学时域风险最差（最终 LF/HF + plant 模型预测")
                    || n.contains("声学时域风险劣化")
            }),
            "多设计位置外层迭代必须披露逐座位声学时域风险守卫结果：{:?}",
            out.notes
        );
        println!(
            "outer_refine_notes: {:?}",
            out.notes
                .iter()
                .filter(|n| n.contains("外层 HF/LF"))
                .collect::<Vec<_>>()
        );
    }

    fn risk_worst_for_guard(peak: f64, energy: f64) -> AcousticRiskWorst {
        AcousticRiskWorst {
            worst_pre_peak_db: peak,
            worst_pre_peak_position: 0,
            worst_pre_peak_input: 0,
            worst_pre_peak_role: "main".to_string(),
            worst_pre_energy_db: energy,
            worst_pre_energy_position: 0,
            worst_pre_energy_input: 0,
            worst_pre_energy_role: "main".to_string(),
            limit_pre_peak_db: -40.0,
            limit_pre_energy_db: -40.0,
            worst_pre_peak_exceeds_internal_limit: peak > -40.0,
            worst_pre_energy_exceeds_internal_limit: energy > -40.0,
            worst_excess_db: (peak + 40.0).max(energy + 40.0).max(0.0),
        }
    }

    #[test]
    fn acoustic_risk_guard_and_option_helper_are_isolated_and_correct() {
        let cfg = DualRateConfig::default();
        let options =
            multipoint_acoustic_risk_options(&cfg, 4, &[ChannelRole::Main, ChannelRole::Support]);
        assert_eq!(options.channel_pre_window_samples, vec![96, 240, 720, 720]);
        assert_eq!(
            options.channel_role_labels,
            vec!["main", "support", "sub", "sub"]
        );
        let old = risk_worst_for_guard(-20.0, -30.0);
        assert!(acoustic_risk_not_worse(
            &old,
            &risk_worst_for_guard(-20.0, -30.0)
        ));
        assert!(acoustic_risk_not_worse(
            &old,
            &risk_worst_for_guard(-21.0, -31.0)
        ));
        assert!(!acoustic_risk_not_worse(
            &old,
            &risk_worst_for_guard(-19.999, -30.0)
        ));
        assert!(!acoustic_risk_not_worse(
            &old,
            &risk_worst_for_guard(-20.0, -29.999)
        ));
        assert!(!acoustic_risk_not_worse(
            &old,
            &risk_worst_for_guard(f64::NAN, -30.0)
        ));
        // 双方都在内部 -40 dB 线内：允许线内变化，由其它守卫继续约束采用。
        let old_in_line = risk_worst_for_guard(-50.0, -60.0);
        let new_in_line_worse = risk_worst_for_guard(-45.0, -55.0);
        assert!(acoustic_risk_within_internal_line(&old_in_line));
        assert!(acoustic_risk_within_internal_line(&new_in_line_worse));
        assert!(acoustic_risk_not_worse(&old_in_line, &new_in_line_worse));
        // 原解线内但新解超线：仍必须拒绝。
        assert!(!acoustic_risk_not_worse(
            &old_in_line,
            &risk_worst_for_guard(-39.0, -60.0)
        ));
        // 原解超线：即使新解仍不劣于原解但更差也拒绝；变得更优则接受。
        assert!(!acoustic_risk_not_worse(
            &old,
            &risk_worst_for_guard(-19.0, -30.0)
        ));
        assert!(acoustic_risk_not_worse(
            &old,
            &risk_worst_for_guard(-21.0, -30.0)
        ));
        // 其它条件全满足时，仅声学风险守卫失败也必须拒绝外层迭代采用。
        assert!(!outer_refine_adoption_acceptable(
            true, true, false, true, true
        ));
        assert!(!outer_refine_adoption_acceptable(
            true, false, true, true, true
        ));
        assert!(outer_refine_adoption_acceptable(
            true, true, true, true, true
        ));
        // 混合相位折中总分守卫：幅度改善但相位恶化导致总分变差时拒绝；容差 1e-9；非有限拒绝。
        assert!(multipoint_mixed_score_not_worse(
            2.8, 280.0, 58.8, 2.7, 280.0, 58.7
        ));
        assert!(!multipoint_mixed_score_not_worse(
            2.8, 280.0, 58.8, 2.7, 290.0, 60.7
        ));
        assert!(!multipoint_mixed_score_not_worse(
            2.8,
            280.0,
            58.8,
            2.8,
            280.0,
            f64::NAN
        ));
        assert!(multipoint_mixed_score_not_worse(
            2.8,
            280.0,
            58.8,
            2.8,
            280.0,
            58.8 + 5e-10
        ));
    }

    #[test]
    fn composite_band_guard_rejects_floor_crossing_and_significant_worsening() {
        // 底限内的频带允许小幅劣化（绝对误差仍远低于全带）。
        assert!(band_pair_acceptable("LF", -31.5937, -29.3482).is_ok());
        // 从底限内越到底限外必须拒绝。
        let crossing = band_pair_acceptable("LF", -20.1, -19.9).expect_err("越过底限应拒绝");
        assert!(crossing.contains("越过"), "{crossing}");
        // 高于底限的频带劣化超过 0.25 dB 必须拒绝。
        let worsen = band_pair_acceptable("HF", 2.9205, 3.1706).expect_err("显著劣化应拒绝");
        assert!(worsen.contains("超过 0.25 dB"), "{worsen}");
        // 小幅劣化（<= 0.25 dB）与非有限值边界。
        assert!(band_pair_acceptable("HF", 2.9205, 3.1705).is_ok());
        assert!(band_pair_acceptable("HF", 3.0, f64::NAN)
            .expect_err("NaN 应拒绝")
            .contains("非有限"));
    }

    fn small_role_fixture() -> (DualRateConfig, Crossover, PlantSet, TargetCurve, Weights) {
        let cfg = DualRateConfig::default();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let (mut plants, _) = synthetic_plants(
            &cfg,
            &SimSpec {
                n_speakers: 3,
                n_hf_speakers: 2,
                n_positions: 1,
                ..SimSpec::default()
            },
        )
        .expect("synthetic 2-HF-lane plant");
        plants.positions.truncate(1);
        let target = synthetic_target(&cfg);
        let weights = Weights::default_for(&cfg);
        (cfg, xover, plants, target, weights)
    }

    #[test]
    fn hf_lane_roles_default_empty_preserves_nominal_role_behavior() {
        let (cfg, xover, plants, target, weights) = small_role_fixture();
        assert_eq!(plants.n_hf_speakers, 2);
        let mut cand = candidate();
        cand.role = ChannelRole::Support;
        let mut req = request_with(120.0, -40.0);
        req.candidates = vec![cand];
        assert!(req.hf_lane_roles.is_empty());
        let out = design_single_point_budget(&plants, &cfg, &xover, &target, &weights, &req)
            .expect("合法单测点预算设计必须有结果");
        // 空 hf_lane_roles = 旧行为：所有 lane 使用 candidate.role（此处 Support 5 ms）。
        assert_eq!(
            out.gate.window_ms,
            ChannelRole::Support.dirac_pre_ringing_window_ms()
        );
        assert_eq!(out.gate.lane_gates.len(), 2);
        for (lane, gate) in out.gate.lane_gates.iter().enumerate() {
            assert_eq!(gate.lane, lane);
            assert_eq!(gate.role, "support", "lane {lane}");
            assert_eq!(
                gate.window_ms,
                ChannelRole::Support.dirac_pre_ringing_window_ms(),
                "lane {lane}"
            );
        }
        let selected = out.selected_candidate.expect("选中候选");
        assert_eq!(
            out.candidates[selected].role, "support",
            "空 roles 时候选报告保留旧的名义角色标签"
        );
        let budget = out
            .hf
            .as_ref()
            .and_then(|hf| hf.budget.as_ref())
            .expect("预算 HF 结果");
        assert_eq!(budget.selected.lanes.len(), 2);
        for lane in &budget.selected.lanes {
            assert_eq!(
                lane.pre_ringing.window_ms,
                ChannelRole::Support.dirac_pre_ringing_window_ms()
            );
        }
    }

    #[test]
    fn hf_lane_roles_apply_per_lane_pre_ringing_windows() {
        let (cfg, xover, plants, target, weights) = small_role_fixture();
        let mut req = request_with(120.0, -40.0);
        req.hf_lane_roles = vec![ChannelRole::Main, ChannelRole::Support];
        let out = design_single_point_budget(&plants, &cfg, &xover, &target, &weights, &req)
            .expect("合法逐 lane 角色预算设计必须有结果");
        assert_eq!(out.gate.lane_gates.len(), 2);
        assert_eq!(out.gate.lane_gates[0].role, "main");
        assert_eq!(
            out.gate.lane_gates[0].window_ms,
            ChannelRole::Main.dirac_pre_ringing_window_ms()
        );
        assert_eq!(out.gate.lane_gates[1].role, "support");
        assert_eq!(
            out.gate.lane_gates[1].window_ms,
            ChannelRole::Support.dirac_pre_ringing_window_ms()
        );
        // gate 顶层 window_ms 仍是所选候选的名义角色（Main）窗口，不是混合值。
        assert_eq!(
            out.gate.window_ms,
            ChannelRole::Main.dirac_pre_ringing_window_ms()
        );
        // 设计器返回的 lane 预响应窗口真值必须分别为 2 ms / 5 ms（证明角色进入共同延迟预算门）。
        let budget = out
            .hf
            .as_ref()
            .and_then(|hf| hf.budget.as_ref())
            .expect("预算 HF 结果");
        assert_eq!(budget.selected.lanes.len(), 2);
        assert_eq!(budget.selected.lanes[0].pre_ringing.window_ms, 2.0);
        assert_eq!(budget.selected.lanes[1].pre_ringing.window_ms, 5.0);
        assert_eq!(budget.selected.lanes[0].pre_ringing.threshold_db, -40.0);
        assert_eq!(budget.selected.lanes[1].pre_ringing.threshold_db, -40.0);
        let selected = out.selected_candidate.expect("选中候选");
        assert_eq!(out.candidates[selected].role, "per_lane");
        assert!(
            out.gate
                .disclosed
                .iter()
                .any(|d| d.contains("lane_gates") && d.contains("5 ms")),
            "gate.disclosed 必须说明逐 lane 窗口：{:?}",
            out.gate.disclosed
        );
        assert!(
            out.notes
                .iter()
                .any(|n| n.contains("逐 lane 实际预响应时间窗")),
            "notes 必须披露逐 lane 真实窗口：{:?}",
            out.notes
        );
    }

    #[test]
    fn refine_solutions_differ_detects_identical_and_changed_filters() {
        let lf = LfSolution {
            taps: 4,
            filters: vec![vec![vec![0.0, 1.0, 0.0, 0.0]]],
        };
        let hf = HfSolution {
            mode: HfMode::Fir,
            phase: PhaseMode::Mixed,
            fir: vec![vec![1.0, 0.0, 0.0, 0.0]],
            peq: vec![Vec::new()],
        };
        assert!(
            !refine_solutions_differ(&lf, &hf, &lf.clone(), &hf.clone()),
            "完全一致的 LF/HF 解必须判为 no-op"
        );
        let mut lf_changed = lf.clone();
        lf_changed.filters[0][0][1] += 1e-6;
        assert!(refine_solutions_differ(&lf, &hf, &lf_changed, &hf));
        let mut hf_changed = hf.clone();
        hf_changed.fir[0][0] += 1e-6;
        assert!(refine_solutions_differ(&lf, &hf, &lf, &hf_changed));
        let mut tiny = hf.clone();
        tiny.fir[0][0] += 1e-13;
        assert!(
            !refine_solutions_differ(&lf, &hf, &lf, &tiny),
            "1e-12 容差内视为相同"
        );
    }

    #[test]
    fn hf_lane_roles_length_mismatch_is_invalid_input_error() {
        let (cfg, xover, plants, target, weights) = small_role_fixture();
        let mut req = request_with(120.0, -40.0);
        req.hf_lane_roles = vec![ChannelRole::Main];
        let err = design_single_point_budget(&plants, &cfg, &xover, &target, &weights, &req)
            .expect_err("hf_lane_roles 长度不等于 HF 卫星 lane 数必须 Err");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("逐 HF lane 角色数量 1") && msg.contains("n_hf_speakers=2"),
            "错误信息必须说明长度不匹配：{msg}"
        );
    }

    #[test]
    fn multipoint_outer_refine_stops_after_meaningful_pass_on_80ms_fixture() {
        let (cfg, xover, plants, target, weights) = multi_fixture();
        let req = request_with(80.0, -40.0);
        let baseline = design_single_point_budget(&plants, &cfg, &xover, &target, &weights, &req)
            .expect("不启用外层迭代的基线设计必须有结果");
        let refined = design_single_point_budget_with_hf_refine(
            &plants, &cfg, &xover, &target, &weights, &req,
        )
        .expect("启用外层迭代的多点设计必须有结果");
        assert_eq!(
            refined.hf_refine_iterations, 1,
            "80 ms 多点夹具只有第 1 次外层迭代产生实际 LF/HF 变化；第 2 次为 no-op 不得计数；notes={:?}",
            refined.notes
        );
        assert!(
            refined
                .notes
                .iter()
                .any(|n| n.contains("第 1 次并采用（累计 1 次）")),
            "notes 必须披露第 1 次采用及累计次数：{:?}",
            refined.notes
        );
        assert!(
            !refined.notes.iter().any(|n| n.contains("第 2 次并采用")),
            "no-op 的第 2 次尝试不得被披露为采用：{:?}",
            refined.notes
        );
        let baseline_full = full_band_rms_complex_err_db(&baseline.system_metrics);
        let refined_full = full_band_rms_complex_err_db(&refined.system_metrics);
        assert!(
            baseline_full.is_finite()
                && refined_full.is_finite()
                && refined_full <= baseline_full + 1e-9,
            "两层守卫下 Full 25-16 kHz 加权 RMS 复误差不得劣化：{baseline_full} -> {refined_full}"
        );
        assert_ne!(
            baseline.plan_bytes, refined.plan_bytes,
            "采用两次外层迭代后导出的 plan_bytes 必须实际改变（真实 FIR/LF 产物变化）"
        );
    }
}
