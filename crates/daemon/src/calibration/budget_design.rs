//! 单点/多点可控延迟混合相位 FIR 预算设计接线。
//!
//! 把 daemon 的逐声道 f32 冲激响应整理为 `khaen-dualrate-cal` 的预算设计输入：
//! 旧单测点路径保持原语义（name="single-point"、weight=1.0）；多点路径按测点权重把
//! role="design" 的位置放进优化 PlantSet（加权稳健折中），role="validation" 的位置
//! **不进入优化**，只在 design JSON 中作为 holdout 如实披露。单点结果不会冒充多点。
//! 产出方案后，用同一最终滤波包（FilterPackage 的 config/crossover/lf/hf/target）对每个输入位置
//! （design 与 validation，单点路径 1 条 single-point）逐一构造单位置 PlantSet 做模型预测
//! （`total_response` + `evaluate_system_with_lane_and_sub_targets` 四频带；提供逐 HF lane /
//! 逐 sub lane 分组目标时 HF 卫星输入按各 lane 分组目标、sub 输入按各 sub 分组的 S_j·C_LP
//! 评估；缺失的一侧仍用单一系统目标），写入 `design.position_reports`；
//! 同一套逐 lane 分组目标也传给 LF MIMO 联合校准种子/重解与固定预算 HF 下的 LF 重优化
//! （卫星 LF 分支目标按 T_i 拆分、sub 按 S_j·C_LP（逐 sub 分组）或 T·C_LP（单一目标））；validation
//! 位置仅 post-hoc holdout 评估、不参与优化，逐位置指标不是实测、不是 Dirac 合格结论。
//! 调用 `design_single_point_budget_with_hf_refine` 产出 ABI v3 方案字节与结构化诊断；
//! 外层 HF/LF 迭代由库内复合判据（Full 不劣化 + 多点混合相位折中总分不劣化（仅多设计位置；幅度加权代价 + 相位加权代价/5）+ 单点/多点声学时域风险最差不劣化 + 分带守卫 + 内部质量门不降级）决定是否采用。
//! 延迟账本 = 用户总延迟预算 + 导出方案经 host admission 复核的 plan 图延迟 + 调用方显式
//! 提供的运行时阶段（`solve_inputs.runtime_stage_delays_ms`，配置值非实测；未提供时如实披露
//! NOT_WIRED，不伪造自动采集）+ 库内已计入的 LR4 分频 / 矩阵 / 重采样阶段；**不是设备实测**。
//! 内部质量门未过时返回 best-effort 方案并透传 `met_gate=false`（D-62）。
//! 本模块只是固定架构与离散候选上的预测性设计，不是 Dirac 合格结论，也不写设备。

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use khaen_calibration::job::sha256_hex;
use khaen_calibration::plan_compile::CompiledPlan;
use khaen_core::latency::{DelaySource, LatencyLedger, StageDelay, StageKind};
use khaen_core::plan::Plan;
use khaen_designer::mixed_phase_budget::ChannelRole;
use khaen_dualrate_cal::crossover::Crossover;
use khaen_dualrate_cal::export::{FilterPackage, PlanExportOptions};
use khaen_dualrate_cal::measured_plant::{plant_from_measured_irs, MeasuredPositionIrs};
use khaen_dualrate_cal::metrics::{
    evaluate_system_with_lane_and_sub_targets, reference_position, BandMetrics,
};
use khaen_dualrate_cal::model::{total_response, DualRateConfig, TargetCurve, Weights};
use khaen_dualrate_cal::selected_plan_time_domain::{
    resampler_side_delay_samples, verify_selected_plan_acoustic_positions_for_risk,
    worst_acoustic_risk, AcousticReferenceCheckOptions, AcousticReferenceReport, AcousticRiskWorst,
};
use khaen_dualrate_cal::single_point_budget::design_single_point_budget_with_hf_refine;
use khaen_dualrate_cal::single_point_budget::{
    SinglePointBudgetRequest, SinglePointCandidate, SinglePointStatus,
};

/// design.multipoint_compromise 与多设计位置候选排序的固定说明文本（不改变内部质量门/资格判断）。
const MULTIPOINT_COMPROMISE_DISCLOSURE: &str = "多点折中报告与多点候选排序：最终 design.multipoint_compromise 由最终导出 FIR（与 plan_bytes 同一最终 LF/HF）的模型预测 TotalResponse 计算；仅包含参与优化的 design 位置（validation/holdout 测点不进入该报告，仍在 position_reports 中按四频带逐座位披露；positions[] 逐座位字段含 mean_group_delay_ms / max_group_delay_ms（该座位总响应全部卫星输入的模型预测群延迟，含 plant 传播/房间到达，不是数字延迟预算、不是设备实测，不参与折中代价），顶层另给 reference_mean_group_delay_ms / reference_max_group_delay_ms、other_weighted_average_mean_group_delay_ms / other_weighted_average_max_group_delay_ms、worst_other_mean_group_delay_ms / worst_other_mean_group_delay_position、worst_other_max_group_delay_ms / worst_other_max_group_delay_position 汇总（同口径仅披露）；reference_position 为权重最大的 design 位置（reference_position(design PlantSet)）；emphasis 权重（reference/other_weighted_average/worst_other）同时用于最终报告和多设计位置候选排序：候选排序以“种子 LF + 候选实际 HF FIR”的模型预测逐座位折中代价替代单点 HF 设计得分，内部质量门仍为第一排序条件，随后优先逐座位声学时域风险（种子 LF + 候选 HF + plant，HF 角色窗与 sub 15 ms）未超内部 -40 dB 评价线的候选（仅内部候选评价，不是 Dirac 认证，不改 met_gate）；线内候选比较混合相位折中总分，均超线时先按声学风险相对内部峰/能量线的最大超出量 dB 升序（越小越接近线内）再比较混合相位折中总分（幅度加权折中代价 weighted_cost_db + 相位加权代价 weighted_phase_cost_deg / 5，相位项使用同一组 emphasis 权重且与设计器单点 lane 得分同口径；仅候选比较，不是物理量/门槛/Dirac 认证）；实际总延迟/策略顺序并列规则不变，单设计位置或评分失败时回退旧得分；不改变内部质量门/资格判断，也不是 Dirac 合格结论；该报告是模型预测（可为合成数据），不是实测；单点路径为 null。";
/// design.multipoint_acoustic_risk 的固定披露文本（风险报告，不改优化/门控/资格）。
const MULTIPOINT_ACOUSTIC_RISK_DISCLOSURE: &str = "多点声学时域风险报告：由最终导出 LF/HF + plant IR 的模型预测时域响应（含 plant 传播/房间到达，不是数字延迟预算、不是实测、不是 Dirac 合格结论）逐座位计算；每个 design 座位作为评估参考独立计算，各 HF 输入 lane 的峰前窗按角色使用（main 2 ms / support 5 ms；任一 Sub 15 ms），sub 输入使用 15 ms 窗（48 kHz 四舍五入 samples = 96 / 240 / 720，见 channels[].pre_window_samples 真值），基础 pre_window_samples 字段为 2 ms 默认；每个输入声道为总输出响应（HF 输入=LF 汇总+对应 HF；sub 输入=LF 支路汇总），未按单只扬声器隔离输出（sub 输入为 LF 汇总，不单独隔离某只超低音输出）；max_pre_peak_db/max_pre_energy_db 超出内部 -40 dB 仅作披露，不参与候选排序/预算/内部质量门/资格判断；单点路径为 null；顶层 multipoint_acoustic_risk_worst 是该报告（仅 design 测点）的最差峰前幅度/能量摘要，position 为报告内下标，-40 dB 仅内部披露；validation/holdout 的最差摘要见 position_acoustic_risk；最差摘要新增 worst_excess_db 为最差峰/能量相对内部 -40 dB 线的最大超出量 dB（线内为 0，仅内部披露，不改门控/资格）。";
/// design.position_acoustic_risk（全测点含 validation/holdout）的固定披露文本。
const POSITION_ACOUSTIC_RISK_DISCLOSURE: &str = "全测点声学时域风险报告：由最终导出 LF/HF + plant IR 的模型预测时域响应逐测点核对；单点路径核对单测点（legacy 无 position_id 或仅 1 个 positioned design 测点，报告 position_id 分别为 single-point 或该测点 id），多点路径（位置数 > 1）覆盖全部 design + validation/holdout 测点（validation 仅 post-hoc 风险披露，不参与优化/候选排序/门控/资格）；position_mode 标明 single_point/multipoint；每个测点独立作为评估参考；HF lane 峰前窗按角色 main 2 ms / support 5 ms，sub 输入使用 15 ms（48 kHz 对应 96/240/720 samples，见 channels[].pre_window_samples 真值），channels[].role 标注各 lane 的 main/support/sub 角色；每个输入声道为总输出响应（HF 输入=LF 汇总+对应 HF；sub 输入=LF 支路汇总），未按单只扬声器隔离输出；worst_pre_peak_db / worst_pre_energy_db 为全部测点全部输入声道的最大峰前风险及对应 position_id/input/role 摘要，exceeds_internal_limit 仅按 -40 dB 内部工程线比较、仅披露；design_worst 与 holdout_worst（另附各自 position_count，无该类测点或汇总失败为 null）分别仅汇总 design 与 validation/holdout 测点，内部字段同顶层摘要口径（position 下标为 position_acoustic_risk.positions 的下标）；含 plant 传播/房间到达，不是数字延迟预算、不是实测、不是 Dirac 合格结论；-40 dB 内部阈值不参与候选排序/预算/内部质量门/资格判断；positions[].within_internal_limit 与顶层 positions_within_internal_limit / positions_exceeding_internal_limit 及 design_/holdout_ 对应的 within/exceeding position_count 计数仅按该内部线披露（无该类测点计数为 0），不是 Dirac 合格结论、不参与优化/排序/门控/资格；各最差摘要（顶层摘要、design_worst、holdout_worst）新增 worst_excess_db 为最差峰/能量相对内部 -40 dB 线的最大超出量 dB（线内为 0，仅内部披露，不改门控/资格）。";
/// design.support_fallback 的固定披露文本（能力缺口如实披露，不是优化/门控开关）。
const SUPPORT_FALLBACK_DISCLOSURE: &str = "support_fallback（支援声道退让与压力转移）：NOT_WIRED — 当前 daemon 预算设计路径不启用 withdrawable_support_lanes；dualrate-cal 的支援退出原型仅在低层设计器/hf_mixed_phase 中存在，且只做“退出不可行支援并重选共同 D_sys”。压力重分配与每箱音量/声压/驱动余量过载检查均未建模（pressure_redistribution_modeled=false、headroom_overload_check_modeled=false），因此不宣称满足退让后其他箱不过载且无新相位问题；本字段仅为能力披露，不改变优化/排序/预算/门控。";

/// design.position_spread 的固定披露文本（跨测点模型预测指标聚合，用于看一致性，不是房间实测）。
const POSITION_SPREAD_DISCLOSURE: &str = "position_spread：对 position_reports 中已成功的逐测点模型预测频带指标做跨测点聚合（count/min/max/mean/std，std 为总体标准差），用于观察皇帝位与其它 design / validation 测点的预测一致性（防单座过拟合/房间环境线索）；每个频带指标（复误差 rms_complex_err_db、幅度偏差 avg_mag_dev_mean_db、相位 RMS 误差 phase_rms_err_deg、空间标准差 spatial_std_mean_db、群延迟 mean_group_delay_ms、群延迟 max_group_delay_ms）均分别给出全部/design/holdout 的 count/min/max/mean/std 统计，design 与 validation 分开/合计统计，validation 仅 post-hoc 不参与优化/排序/门控；单点仅 1 个测点时 std=0；全部为合成/模型预测，不是实测房间声学结论、不是测量不确定度、不是 Dirac 合格结论；群延迟统计来自同一模型预测频带响应，不是数字延迟预算或设备测量；不改变优化/候选排序/预算/门控。";

#[derive(Default)]
struct PositionBandSamples {
    rms_all: Vec<f64>,
    rms_design: Vec<f64>,
    rms_holdout: Vec<f64>,
    mag_all: Vec<f64>,
    mag_design: Vec<f64>,
    mag_holdout: Vec<f64>,
    phase_all: Vec<f64>,
    phase_design: Vec<f64>,
    phase_holdout: Vec<f64>,
    spatial_all: Vec<f64>,
    spatial_design: Vec<f64>,
    spatial_holdout: Vec<f64>,
    mean_group_delay_all: Vec<f64>,
    mean_group_delay_design: Vec<f64>,
    mean_group_delay_holdout: Vec<f64>,
    max_group_delay_all: Vec<f64>,
    max_group_delay_design: Vec<f64>,
    max_group_delay_holdout: Vec<f64>,
}

/// 对 reports 的指定下标子集汇总最差峰前幅度/能量；最差位置下标映射回原 reports 下标。
fn subset_worst_acoustic_risk(
    reports: &[AcousticReferenceReport],
    indices: &[usize],
) -> Option<AcousticRiskWorst> {
    let subset: Vec<AcousticReferenceReport> = indices
        .iter()
        .filter_map(|&index| reports.get(index).cloned())
        .collect();
    let mut worst = worst_acoustic_risk(&subset)?;
    worst.worst_pre_peak_position = *indices.get(worst.worst_pre_peak_position)?;
    worst.worst_pre_energy_position = *indices.get(worst.worst_pre_energy_position)?;
    Some(worst)
}

fn finite_values_stats(values: &[f64]) -> Value {
    let finite: Vec<f64> = values.iter().copied().filter(|v| v.is_finite()).collect();
    if finite.is_empty() {
        return Value::Null;
    }
    let count = finite.len();
    let mean = finite.iter().sum::<f64>() / count as f64;
    let variance = finite.iter().map(|v| (v - mean) * (v - mean)).sum::<f64>() / count as f64;
    json!({
        "count": count,
        "min": finite.iter().copied().fold(f64::INFINITY, f64::min),
        "max": finite.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        "mean": mean,
        "std": variance.max(0.0).sqrt(),
    })
}

/// 返回线性增益 scale 非正/非有限或超过求解器 cap（含 +1e-9 数值余量）的 lane 下标。
/// 与 `hf_lanes_within_solver_cap` 使用同一线性 cap 判定，避免 gain 为 null 时漏报。
fn hf_lanes_exceeding_solver_cap(scales: &[f64], cap_db: f64) -> Vec<usize> {
    let cap_linear = 10f64.powf(cap_db / 20.0);
    scales
        .iter()
        .enumerate()
        .filter_map(|(lane, scale)| {
            if !scale.is_finite() || *scale <= 0.0 || *scale > cap_linear + 1e-9 {
                Some(lane)
            } else {
                None
            }
        })
        .collect()
}

/// design 顶层 `reference_position_definition` 的固定说明文本（display-only 标记口径，
/// 不改权重策略、优化目标、候选排序或门控）。与 dualrate-cal `metrics::reference_position`
/// 逐条对应：权重最大的 design 位置；并列取位置顺序最前者；全 0 权重取首个 design 位置；
/// validation/holdout 位置永不获得参考位标记。
const REFERENCE_POSITION_DEFINITION: &str = "highest-weight design position; ties broken by earliest order; zero-weight design positions first; validation/holdout positions never receive reference status";

/// 适配层错误：只有非法输入或预算放不下任何合法 FIR 才失败。
#[derive(Clone, Debug)]
pub(crate) enum BudgetHybridError {
    /// 输入不合法（IR 维度/通道/目标曲线等），不可用预算设计。
    Invalid { field: String, reason: String },
    /// 预算放不下任何候选 FIR（已尝试默认与更小 taps 回退网格）。
    BudgetInsufficient {
        message: String,
        minimum_required_total_delay_ms: Option<f64>,
        minimum_required_total_delay_samples: Option<usize>,
        available_for_fir_samples: usize,
    },
}

/// 多点预算设计中的一个测量位置（原始 f32 IR 已由调用方按 (position_id, channel) 收集）。
pub(crate) struct BudgetPositionInput<'a> {
    /// 分析产物的测点身份，必须非空白且在本批唯一。
    pub position_id: &'a str,
    /// 显示标签；仅用于披露，不参与优化。
    pub label: &'a str,
    /// 测点权重（design 位置进入 PlantSet 加权；validation 仅披露）。
    pub weight: f64,
    /// "design" 参与优化，或 "validation" 仅作 holdout 披露。
    pub role: &'a str,
    /// 该测点逐声道原始 f32 冲激响应（键=实测 DAC 通道号）；所有位置通道集合必须一致。
    pub irs_f32: &'a BTreeMap<u16, Vec<f32>>,
}

/// 一个 HF 卫星 lane 的项目分组目标输入（按实测 DAC 关联）。
///
/// 由调用方从项目的 group_curves 解析结果给出；budget_design 按其扬声器顺序
/// （非低音炮通道升序 + 低音炮通道升序）取前 `n_hf_speakers` 条卫星 lane，
/// 用对应 DAC 的曲线作为该 lane 的 HF 残差目标 `T_full`。
///
/// 同一条目也用于逐 sub lane 目标输入（`BudgetHybridRequest::sub_lane_targets`）：
/// 按低音炮 DAC 关联（sub 输入顺序 = 低音炮通道升序），作为该 sub 输入的系统目标
/// `S_j·C_LP` 与 LF 分支目标。
pub(crate) struct BudgetLaneTarget<'a> {
    /// 实测 DAC 通道号。
    pub dac: u16,
    /// 该通道分配到的组 id（当前布局里真实存在的组）。
    pub group: &'a str,
    /// 该组声明的目标曲线 id。
    pub curve: &'a str,
    /// 曲线控制点 (Hz, dB)。
    pub points: &'a [(f64, f64)],
}

/// 一次预算混合相位设计请求（daemon 侧整理后的输入）。
pub(crate) struct BudgetHybridRequest<'a> {
    pub sample_rate_hz: u32,
    pub block_size: u32,
    pub plan_channels: u16,
    pub total_latency_budget_ms: f64,
    /// 其他数字阶段延迟账本（当前固定 0.0，来源在 design 诊断里披露）。
    pub other_stages_delay_ms: f64,
    /// 调用方显式提供的运行时数字阶段延迟（ms；配置值，非实测）。None = 未提供（NOT_WIRED）。
    pub runtime_stage_delays: Option<&'a RuntimeStageDelaysInput>,
    /// 运行时阶段延迟的来源（显式 solve_inputs / rt-host status 文件自动填充）；None = 旧快照/未提供。
    pub runtime_stage_delays_origin: Option<RuntimeStageDelaysOrigin>,
    /// 旧单测点每声道原始 f32 冲激响应（键=实测 DAC 通道号）；`positions` 非空时忽略。
    pub irs_f32: &'a BTreeMap<u16, Vec<f32>>,
    /// 多点位置列表；为空表示旧单测点路径，非空时按 role/weight 构造优化 PlantSet。
    pub positions: &'a [BudgetPositionInput<'a>],
    /// 项目目标曲线控制点 (Hz, dB)；None/不足 2 点时退回显式平坦默认。
    pub target_points: Option<&'a [(f64, f64)]>,
    /// 目标控制点来源标签（写进诊断）。
    pub target_source_label: &'a str,
    /// 可选逐 HF lane 分组目标（按实测 DAC 给出；budget_design 按扬声器顺序映射到 HF lane）。
    /// 空 = 所有 HF lane 共用 `target_points` 的单一系统目标（旧行为）；
    /// 非空时必须恰好覆盖扬声器顺序中的全部 HF 卫星 lane（每个卫星 DAC 一条），否则 Invalid。
    /// 非空时逐 lane 目标贯通 HF 残差目标、system_metrics/内部质量门/position_reports，
    /// 以及 LF MIMO 联合校准种子/重解与固定预算 HF 下的 LF 重优化（卫星 LF 分支目标按 T_i 拆分；
    /// sub 输入按 `sub_lane_targets`，未提供时为单一系统目标 T·C_LP）。
    pub hf_lane_targets: &'a [BudgetLaneTarget<'a>],
    /// 可选逐 HF lane 角色（按扬声器顺序中的 HF 卫星 lane，即非低音炮 DAC 升序；
    /// 长度必须等于 `n_hf_speakers`）。空 = 全部 Main 2 ms（旧行为）；非空时第 s 条
    /// lane 的预响应时间窗取对应 `ChannelRole` 真值（Main 2 ms / Support 5 ms）；
    /// 只影响 HF 预响应门窗口，不改变优化目标/候选评分/噪声权重/内部阈值。
    pub hf_lane_roles: Vec<ChannelRole>,
    /// 可选逐 sub lane 分组目标（按低音炮 DAC 给出；budget_design 按低音炮通道升序映射到 sub lane）。
    /// 空 = 所有 sub 输入共用 `target_points` 的单一系统目标 `T·C_LP`（旧行为）；
    /// 非空时必须恰好覆盖全部低音炮 DAC（每个低音炮一条、无重复/缺失/多余/非法 DAC），否则 Invalid。
    /// 非空时 sub 输入的系统/LF 分支目标为各 sub 分组的 `S_j·C_LP`，并贯通 LF MIMO 联合校准
    /// 种子/重解、固定预算 HF 下的 LF 重优化、system_metrics/内部质量门/position_reports。
    pub sub_lane_targets: &'a [BudgetLaneTarget<'a>],
    /// 布局 sub 组测得的全部低音炮 DAC 通道（升序、无重复）；非空时优先于 `subwoofer_dac`，
    /// 所有低音炮排在扬声器顺序最后并各自 LF-only；空时回退旧单值/默认最后一只。
    pub subwoofer_dacs: Vec<u16>,
    /// 旧单低音炮 DAC 兼容字段；`subwoofer_dacs` 非空时忽略。
    pub subwoofer_dac: Option<u16>,
    /// 低音炮来源/回退标签（写进诊断）。
    pub subwoofer_source: &'a str,
}

/// 调用方显式提供的运行时数字阶段延迟输入（solve inputs 的 `runtime_stage_delays_ms`；毫秒）。
///
/// 四个键均可选（`input_jitter_buffer` / `asrc` / `block_scheduling` / `device_buffer`）；
/// 至少给出一个键才算「已提供」，全部缺省（或空对象）= 未提供（NOT_WIRED）。未知键由
/// `deny_unknown_fields` 拒绝；负值 / 非有限值由 `validate` 拒绝；null 不接受。
/// 这些是调用方配置值，不是设备实测，也不是自动采集。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeStageDelaysInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_jitter_buffer: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asrc: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_scheduling: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_buffer: Option<f64>,
}

/// `runtime_stage_delays_ms` 的来源（内部溯源字段，随求解快照冻结；旧快照缺省按 solve_inputs 语义）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeStageDelaysOrigin {
    /// 调用方在 solve inputs 里显式给出。
    SolveInputs,
    /// 用户未提供，由 daemon 从 rt-host status 文件顶层 latency 对象自动转换填充。
    RtHostStatusFile,
}

impl RuntimeStageDelaysOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SolveInputs => "solve_inputs",
            Self::RtHostStatusFile => "rt_host_status_file",
        }
    }
}

/// 运行时阶段固定顺序（输入键），不按字典序重排。
pub(crate) const RUNTIME_STAGE_KEYS: [&str; 4] = [
    "input_jitter_buffer",
    "asrc",
    "block_scheduling",
    "device_buffer",
];
/// 与 `RUNTIME_STAGE_KEYS` 一一对应的账本阶段类别。
pub(crate) const RUNTIME_STAGE_KINDS: [StageKind; 4] = [
    StageKind::JitterBuffer,
    StageKind::Asrc,
    StageKind::BlockSchedule,
    StageKind::DeviceBuffer,
];

impl RuntimeStageDelaysInput {
    fn values(&self) -> [Option<f64>; 4] {
        [
            self.input_jitter_buffer,
            self.asrc,
            self.block_scheduling,
            self.device_buffer,
        ]
    }

    /// 至少一个阶段键被显式给出才算已提供（空对象 = 未提供）。
    pub fn is_provided(&self) -> bool {
        self.values().iter().any(Option::is_some)
    }

    /// 强类型校验：每个给出的值必须是有限非负数，且四个值之和有限。
    pub fn validate(&self, prefix: &str) -> Result<(), (String, String)> {
        let values = self.values();
        let mut sum = 0.0f64;
        for (key, value) in RUNTIME_STAGE_KEYS.iter().zip(values) {
            if let Some(ms) = value {
                if !ms.is_finite() || ms < 0.0 {
                    return Err((
                        format!("{prefix}.{key}"),
                        format!(
                            "{prefix}.{key} must be a finite non-negative number of milliseconds, got {ms}"
                        ),
                    ));
                }
                sum += ms;
            }
        }
        if !sum.is_finite() {
            return Err((
                prefix.to_string(),
                format!("{prefix}: the sum of the runtime stage delays must stay finite"),
            ));
        }
        Ok(())
    }
}

/// 校验 `runtime_stage_delays_ms` 的原始 JSON 形状（对象；只允许四个已知键；值为有限非负数；
/// null / 非对象 / 未知键 / 负值 / 非有限值都拒绝）。REST 与冻结快照恢复共用同一口径。
pub fn validate_runtime_stage_delays_json(
    prefix: &str,
    value: &Value,
) -> Result<(), (String, String)> {
    let Some(object) = value.as_object() else {
        return Err((
            prefix.to_string(),
            format!(
                "{prefix} must be an object with optional keys {RUNTIME_STAGE_KEYS:?} (milliseconds, finite >= 0); null/non-object is not accepted, got {value}"
            ),
        ));
    };
    for (key, raw) in object {
        if !RUNTIME_STAGE_KEYS.contains(&key.as_str()) {
            return Err((
                format!("{prefix}.{key}"),
                format!("unknown key {key:?} in {prefix}; allowed keys are {RUNTIME_STAGE_KEYS:?}"),
            ));
        }
        let milliseconds = if raw.is_number() { raw.as_f64() } else { None };
        match milliseconds {
            Some(ms) if ms.is_finite() && ms >= 0.0 => {}
            _ => {
                return Err((
                    format!("{prefix}.{key}"),
                    format!(
                        "{prefix}.{key} must be a finite non-negative number of milliseconds, got {raw}"
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// 运行时阶段的预算/账本口径（设计期冻结；配置输入，不是实测）。
#[derive(Clone, Debug)]
struct RuntimeStageAccounting {
    provided: bool,
    /// 来源；None = 未提供或旧快照（按 solve_inputs 旧语义披露）。
    origin: Option<RuntimeStageDelaysOrigin>,
    /// 每个阶段是否被调用方显式给出（用于 chain_latency_ledger 只追加已提供的阶段）。
    given: [bool; 4],
    /// 输入毫秒（未提供的键记 0.0）。
    ms: [f64; 4],
    /// 逐阶段 ceil(ms/1000*fs) 的样本数（未提供记 0）。
    samples: [u64; 4],
    total_samples: u64,
    total_ms: f64,
}

/// 样本口径：**逐阶段 ceil(ms / 1000 * sample_rate_hz) 后相加**（保守：每个阶段独立向上取整），
/// total_ms 是输入毫秒的算术和；total_samples 换算回毫秒仅用于披露/预算预留。
fn runtime_stage_accounting(
    input: Option<&RuntimeStageDelaysInput>,
    origin: Option<RuntimeStageDelaysOrigin>,
    sample_rate_hz: u32,
) -> RuntimeStageAccounting {
    let provided = input.is_some_and(RuntimeStageDelaysInput::is_provided);
    let mut given = [false; 4];
    let mut ms = [0.0f64; 4];
    if let Some(input) = input {
        let values = input.values();
        for index in 0..4 {
            if let Some(value) = values[index] {
                given[index] = true;
                ms[index] = value.max(0.0);
            }
        }
    }
    let fs = f64::from(sample_rate_hz);
    let mut samples = [0u64; 4];
    let mut total_samples = 0u64;
    for index in 0..4 {
        samples[index] = (ms[index] / 1000.0 * fs).ceil() as u64;
        total_samples = total_samples.saturating_add(samples[index]);
    }
    let total_ms: f64 = ms.iter().sum();
    RuntimeStageAccounting {
        provided,
        origin: if provided { origin } else { None },
        given,
        ms,
        samples,
        total_samples,
        total_ms,
    }
}

impl RuntimeStageAccounting {
    fn to_json(&self, sample_rate_hz: u32) -> Value {
        let accounting = if self.provided {
            "included_in_budget_and_ledger"
        } else {
            "NOT_WIRED: runtime input jitter buffer / ASRC / block scheduling / device buffer are not collected automatically; they are not included in the budget or ledger (solve_inputs.runtime_stage_delays_ms is absent; configured, not measured values may be supplied explicitly)"
        };
        let origin = if !self.provided {
            None
        } else {
            Some(self.origin.unwrap_or(RuntimeStageDelaysOrigin::SolveInputs))
        };
        let source = match origin {
            None => "not_provided",
            Some(RuntimeStageDelaysOrigin::SolveInputs) => {
                "solve_inputs.runtime_stage_delays_ms (configured, not measured)"
            }
            Some(RuntimeStageDelaysOrigin::RtHostStatusFile) => {
                "rt_host_status_file.latency (rt-host runtime config, configured, not measured)"
            }
        };
        let disclosure = match origin {
            None => "NOT_WIRED: runtime input jitter buffer / ASRC / block scheduling / device buffer were not supplied and no usable rt-host status latency was available; they are NOT included in the budget or the chain latency ledger; no fabricated zeros; still not a Dirac qualification",
            Some(RuntimeStageDelaysOrigin::SolveInputs) => {
                "caller-supplied configured runtime stage delays (milliseconds), NOT device-measured and NOT automatically collected; included in the budget and the chain latency ledger; still not a Dirac qualification"
            }
            Some(RuntimeStageDelaysOrigin::RtHostStatusFile) => {
                "auto-filled from the rt-host status file (khaen-rt-status/v1, fresh) top-level latency object: configured runtime values, NOT device-measured; converted frames/fs*1000 using latency.sample_rate_hz: input_jitter_buffer = max(input_jitter_target_frames, asrc_target_fill_frames) (ASRC target fill is the same-source derived prefill of the jitter target, not added twice), asrc = asrc_output_delay_frames, block_scheduling = block_frames (one block conservative reservation), device_buffer = device_buffer_frames (requested_buffer_periods*block_frames requested configuration value, NOT hw_params measured); included in the budget and the chain latency ledger; still not a Dirac qualification"
            }
        };
        json!({
            "provided": self.provided,
            "origin": origin.map(RuntimeStageDelaysOrigin::as_str),
            "source": source,
            "stages": {
                "input_jitter_buffer_ms": self.ms[0],
                "asrc_ms": self.ms[1],
                "block_scheduling_ms": self.ms[2],
                "device_buffer_ms": self.ms[3],
            },
            "stage_samples": {
                "input_jitter_buffer": self.samples[0],
                "asrc": self.samples[1],
                "block_scheduling": self.samples[2],
                "device_buffer": self.samples[3],
            },
            "total_samples": self.total_samples,
            "total_ms": self.total_ms,
            "sample_rate_hz": sample_rate_hz,
            "sample_conversion": "per-stage ceil(ms / 1000 * sample_rate_hz), then summed (conservative: each stage rounded up independently)",
            "accounting": accounting,
            "disclosure": disclosure,
        })
    }

    /// 追加到整链账本的运行时阶段（仅已显式提供的键；DelaySource::Configured；带 label 与采样率）。
    fn ledger_stages(&self, sample_rate_hz: u32) -> Vec<StageDelay> {
        let labels = [
            "runtime:input_jitter_buffer (configured input, not measured; runtime buffer instance)",
            "runtime:asrc (configured input, not measured; runtime ASRC instance, distinct from plan matrix/resampler_side stages)",
            "runtime:block_scheduling (configured input, not measured)",
            "runtime:device_buffer (configured input, not measured; DAC/AES67/USB device buffer)",
        ];
        let mut stages = Vec::new();
        if !self.provided {
            return stages;
        }
        for index in 0..4 {
            if self.given[index] {
                stages.push(
                    StageDelay::new(
                        RUNTIME_STAGE_KINDS[index],
                        self.samples[index],
                        DelaySource::Configured,
                    )
                    .with_sample_rate(sample_rate_hz)
                    .with_label(labels[index]),
                );
            }
        }
        stages
    }
}

/// 预算混合相位设计结果。
pub(crate) struct BudgetHybridOutcome {
    pub compiled: CompiledPlan,
    /// 写进 solution.json 的 `design` 诊断块（透传到 job report / result_json）。
    pub design: Value,
}

/// 构造小 taps 回退候选网格（预算不足时再试一次）。
fn smaller_tap_candidates() -> Vec<SinglePointCandidate> {
    [1024usize, 512, 256]
        .into_iter()
        .map(|taps| SinglePointCandidate {
            label: format!("taps{taps}-d0.0625-p0.75"),
            taps,
            delay_fraction: 0.0625,
            phase_budget_fraction: 0.75,
            role: ChannelRole::Main,
            lf_taps: None,
        })
        .collect()
}

/// 逐测点响应报告的输入：位置元数据 + 统一扬声器顺序（sub 最后）的 f64 IR。
struct PositionReportInput {
    position_id: String,
    label: String,
    role: String,
    weight: f64,
    optimization_role: &'static str,
    /// design 位置在 `plant_positions`（即优化 PlantSet `plants.positions`）中的 0-based 序号；
    /// validation/holdout 位置为 None（永不获得参考位标记）。
    design_index: Option<usize>,
    speaker_ir: Vec<Vec<f64>>,
}

/// 非有限浮点（NaN/±Inf）序列化为 JSON null，不伪造数值。
fn finite_json(value: f64) -> Value {
    if value.is_finite() {
        json!(value)
    } else {
        Value::Null
    }
}

/// 单频带 `BandMetrics` → JSON（逐字段显式映射，非有限值置 null）。
fn band_metrics_json(band: &BandMetrics) -> Value {
    json!({
        "name": band.name,
        "f_lo_hz": finite_json(band.f_lo_hz),
        "f_hi_hz": finite_json(band.f_hi_hz),
        "rms_complex_err_db": finite_json(band.rms_complex_err_db),
        "ref_rms_complex_err_db": finite_json(band.ref_rms_complex_err_db),
        "avg_mag_dev_mean_db": finite_json(band.avg_mag_dev_mean_db),
        "avg_mag_dev_max_db": finite_json(band.avg_mag_dev_max_db),
        "mag_mean_abs_dev_db": finite_json(band.mag_mean_abs_dev_db),
        "mag_max_abs_dev_db": finite_json(band.mag_max_abs_dev_db),
        "phase_rms_err_deg": finite_json(band.phase_rms_err_deg),
        "spatial_std_mean_db": finite_json(band.spatial_std_mean_db),
        "spatial_std_max_db": finite_json(band.spatial_std_max_db),
        "mean_group_delay_ms": finite_json(band.mean_group_delay_ms),
        "max_group_delay_ms": finite_json(band.max_group_delay_ms),
    })
}

/// 用同一最终滤波包对一个测点做逐座位响应模型预测：
/// 单位置 PlantSet（weight=1.0、同一扬声器顺序与 n_hf_speakers、pkg.config）
/// → `total_response` → `evaluate_system_with_lane_and_sub_targets`（四频带；HF 卫星按逐 lane
/// 分组目标、sub 按逐 sub 分组目标 `S_j·C_LP`；缺失一侧保持单一系统目标；两套 lane 目标都空
/// 走 `evaluate_system` 旧路径）。
/// 不是实测，不是二次优化。
fn evaluate_position_bands(
    pkg: &FilterPackage,
    position_id: &str,
    speaker_ir: &[Vec<f64>],
    n_hf_speakers: usize,
    hf_lane_targets: &[TargetCurve],
    sub_lane_targets: &[TargetCurve],
) -> Result<Vec<BandMetrics>, String> {
    let positions = [MeasuredPositionIrs {
        name: position_id.to_string(),
        weight: 1.0,
        sample_rate_hz: pkg.config.fs,
        speaker_ir: speaker_ir.to_vec(),
    }];
    let plants = plant_from_measured_irs(&pkg.config, &positions, n_hf_speakers)
        .map_err(|e| format!("构造单位置 PlantSet 失败：{e}"))?;
    let total = total_response(&plants, &pkg.lf, &pkg.hf, &pkg.crossover, &pkg.config)
        .map_err(|e| format!("计算总响应失败：{e}"))?;
    evaluate_system_with_lane_and_sub_targets(
        &pkg.config,
        &plants,
        &total,
        &pkg.target,
        hf_lane_targets,
        sub_lane_targets,
    )
    .map_err(|e| format!("评估系统指标失败：{e}"))
}

/// holdout 风险披露阈值（dB，内部工程口径，仅用于风险报告，不改变优化/内部质量门，
/// 也不是 Dirac 合格标准）。`delta = holdout_full_rms - design_full_rms`，正值表示
/// holdout 比参与优化的 design 测点更差。
const HOLDOUT_RISK_LOW_MAX_DB: f64 = 0.5;
const HOLDOUT_RISK_ELEVATED_MAX_DB: f64 = 1.5;

/// 由 design/validation 的 Full 25–16k 最差 rms 复误差（dB）生成 `holdout_risk` 披露对象。
/// 任一值缺失或非有限时不伪造结论：`evaluated=false`、`delta_db=null`、`level=null`。
fn holdout_risk_json(design_worst_db: Option<f64>, holdout_worst_db: Option<f64>) -> Value {
    let thresholds = json!({
        "low_max": HOLDOUT_RISK_LOW_MAX_DB,
        "elevated_max": HOLDOUT_RISK_ELEVATED_MAX_DB,
    });
    let definition = "internal engineering risk-reporting thresholds only; does not change optimization or gate and is not a Dirac qualification";
    let (Some(design_db), Some(holdout_db)) = (design_worst_db, holdout_worst_db) else {
        let reason = if holdout_worst_db.is_none() {
            "no validation holdout position (or holdout Full 25-16k rms unavailable)"
        } else {
            "design Full 25-16k rms unavailable"
        };
        return json!({
            "evaluated": false,
            "reason": reason,
            "delta_db": Value::Null,
            "level": Value::Null,
            "delta_definition": "holdout_full_rms_complex_err_db - design_full_rms_complex_err_db; positive = holdout worse",
            "thresholds_db": thresholds,
            "definition": definition,
        });
    };
    if !design_db.is_finite() || !holdout_db.is_finite() {
        return json!({
            "evaluated": false,
            "reason": "non-finite Full 25-16k rms value; refusing to classify",
            "delta_db": Value::Null,
            "level": Value::Null,
            "delta_definition": "holdout_full_rms_complex_err_db - design_full_rms_complex_err_db; positive = holdout worse",
            "thresholds_db": thresholds,
            "definition": definition,
        });
    }
    let delta = holdout_db - design_db;
    let level = if delta <= HOLDOUT_RISK_LOW_MAX_DB {
        "low"
    } else if delta <= HOLDOUT_RISK_ELEVATED_MAX_DB {
        "elevated"
    } else {
        "high"
    };
    json!({
        "evaluated": true,
        "delta_db": finite_json(delta),
        "level": level,
        "delta_definition": "holdout_full_rms_complex_err_db - design_full_rms_complex_err_db; positive = holdout worse",
        "thresholds_db": thresholds,
        "definition": definition,
    })
}

/// 主入口：单测点 + 总延迟预算 → ABI v3 方案字节 + design 诊断。
pub(crate) fn design_budget_hybrid(
    request: &BudgetHybridRequest<'_>,
) -> Result<BudgetHybridOutcome, BudgetHybridError> {
    let invalid = |field: &str, reason: String| BudgetHybridError::Invalid {
        field: field.to_string(),
        reason,
    };
    if request.sample_rate_hz == 0 {
        return Err(invalid("sample_rate_hz", "采样率必须 > 0".to_string()));
    }
    if request.plan_channels == 0 {
        return Err(invalid(
            "plan_channels",
            "方案 DAC 宽度必须 > 0".to_string(),
        ));
    }
    let multipoint = !request.positions.is_empty();
    // position_mode 按实际测量位置数区分：仅 1 个 positioned design 测点仍属单点，不冒充多点。
    let multi_position = request.positions.len() > 1;
    let mut channels: Vec<u16> = if multipoint {
        request.positions[0].irs_f32.keys().copied().collect()
    } else {
        request.irs_f32.keys().copied().collect()
    };
    channels.sort_unstable();
    if channels.is_empty() {
        return Err(invalid(
            "irs",
            "没有可用于预算设计的逐声道冲激响应".to_string(),
        ));
    }
    for &ch in &channels {
        if ch >= request.plan_channels {
            return Err(invalid(
                "plan_channels",
                format!("实测通道 {ch} 超出方案宽度 {}", request.plan_channels),
            ));
        }
    }
    // 每个位置内的实测通道集合必须一致，且各自的 IR 非空、有限。
    let validate_position_irs = |id: &str,
                                 irs: &BTreeMap<u16, Vec<f32>>|
     -> Result<(), BudgetHybridError> {
        let mut keys: Vec<u16> = irs.keys().copied().collect();
        keys.sort_unstable();
        if keys != channels {
            return Err(invalid(
                    "positions",
                    format!(
                        "测点 {id:?} 的实测通道集合 {keys:?} 与基准位置 {channels:?} 不一致；所有位置必须共享同一通道集合"
                    ),
                ));
        }
        for &ch in &channels {
            let ir = &irs[&ch];
            if ir.is_empty() {
                return Err(invalid(
                    "irs",
                    format!("测点 {id:?} 通道 {ch} 的冲激响应为空"),
                ));
            }
            if ir.iter().any(|v| !v.is_finite()) {
                return Err(invalid(
                    "irs",
                    format!("测点 {id:?} 通道 {ch} 的冲激响应含非有限值"),
                ));
            }
        }
        Ok(())
    };
    if multipoint {
        let mut seen_ids: BTreeSet<&str> = BTreeSet::new();
        let mut design_positions = 0usize;
        let mut design_weight_sum = 0.0_f64;
        for position in request.positions {
            if position.position_id.trim().is_empty() {
                return Err(invalid(
                    "positions",
                    "测点 position_id 不能为空白".to_string(),
                ));
            }
            if !seen_ids.insert(position.position_id) {
                return Err(invalid(
                    "positions",
                    format!("测点 position_id {:?} 重复", position.position_id),
                ));
            }
            if !position.weight.is_finite() || position.weight < 0.0 {
                return Err(invalid(
                    "positions",
                    format!(
                        "测点 {:?} 的权重必须是有限非负数，得到 {}",
                        position.position_id, position.weight
                    ),
                ));
            }
            match position.role {
                "design" => {
                    design_positions += 1;
                    design_weight_sum += position.weight;
                }
                "validation" => {}
                other => {
                    return Err(invalid(
                        "positions",
                        format!(
                            "测点 {:?} 的 role 必须是 \"design\" 或 \"validation\"，得到 {other:?}",
                            position.position_id
                        ),
                    ))
                }
            }
            validate_position_irs(position.position_id, position.irs_f32)?;
        }
        if design_positions == 0 {
            return Err(invalid(
                "positions",
                "多点预算设计至少需要 1 个 role=design 测点参与优化；validation 测点只作 holdout，不会用来优化".to_string(),
            ));
        }
        if design_weight_sum <= 0.0 {
            return Err(invalid(
                "positions",
                format!("参与优化的 design 测点权重之和必须 > 0，实际 {design_weight_sum}"),
            ));
        }
    } else {
        validate_position_irs("single-point", request.irs_f32)?;
    }
    let n_speakers = channels.len();
    // 低音炮集合：优先显式 `subwoofer_dacs`（布局 sub 组全部已实测通道，升序、无重复）；
    // 其次旧单值 `subwoofer_dac`；都缺省（无 sub 组）时回退为“实测通道升序最后一只”，并如实披露来源。
    let subwoofers: Vec<u16> = if !request.subwoofer_dacs.is_empty() {
        let mut subs = request.subwoofer_dacs.clone();
        subs.sort_unstable();
        let before = subs.len();
        subs.dedup();
        if subs.len() != before {
            return Err(invalid(
                "subwoofer_dacs",
                format!("低音炮通道列表包含重复项：{:?}", request.subwoofer_dacs),
            ));
        }
        subs
    } else if let Some(sub) = request.subwoofer_dac {
        vec![sub]
    } else {
        vec![channels[n_speakers - 1]]
    };
    for &sub in &subwoofers {
        if !channels.contains(&sub) {
            return Err(invalid(
                "subwoofer_dacs",
                format!("布局低音炮通道 {sub} 不在实测通道 {channels:?} 中"),
            ));
        }
    }
    let subwoofer_count = subwoofers.len();
    // 没有卫星（n_hf = 0）时设计模型无法定义 HF 支路：返回结构化 Invalid，不 panic。
    if subwoofer_count >= n_speakers {
        return Err(invalid(
            "subwoofer_dacs",
            format!(
                "全部实测通道都是低音炮（subwoofer_dacs={subwoofers:?}），没有卫星通道承载 HF，n_hf_speakers 必须 >= 1"
            ),
        ));
    }
    // 扬声器顺序 = 非低音炮通道升序 + 低音炮通道升序（所有低音炮排最后，各自 LF-only）。
    let mut ordered_channels: Vec<u16> = channels
        .iter()
        .copied()
        .filter(|ch| !subwoofers.contains(ch))
        .collect();
    ordered_channels.extend(subwoofers.iter().copied());
    // 恰有 1 只低音炮时保留旧标量字段 Some(ch)；多只时标量为 None，完整列表看 subwoofer_dacs。
    let subwoofer_dac = if subwoofer_count == 1 {
        Some(subwoofers[0])
    } else {
        None
    };
    let subwoofer_source = request.subwoofer_source;
    let cfg = DualRateConfig {
        fs: f64::from(request.sample_rate_hz),
        ..DualRateConfig::default()
    };
    if !request.total_latency_budget_ms.is_finite() || request.total_latency_budget_ms <= 0.0 {
        return Err(invalid(
            "total_latency_budget_ms",
            format!(
                "总延迟预算必须为有限正数，实际 {}",
                request.total_latency_budget_ms
            ),
        ));
    }
    // 所有位置共享同一扬声器顺序：非低音炮升序 + 低音炮升序；卫星数 n_hf = n - 低音炮数。
    let n_hf_speakers = n_speakers - subwoofer_count;
    let speaker_ir_for = |irs: &BTreeMap<u16, Vec<f32>>| -> Vec<Vec<f64>> {
        ordered_channels
            .iter()
            .map(|ch| irs[ch].iter().map(|&v| f64::from(v)).collect::<Vec<f64>>())
            .collect()
    };
    // 只把 role=design 的位置放进优化 PlantSet；validation 仅披露为 holdout。
    let mut plant_positions: Vec<MeasuredPositionIrs> = Vec::new();
    let mut optimization_positions: Vec<Value> = Vec::new();
    let mut validation_positions: Vec<Value> = Vec::new();
    // 逐座位响应报告输入：每个输入测点（design + validation，单点 1 条）各一份。
    let mut position_report_inputs: Vec<PositionReportInput> = Vec::new();
    let position_mode = if multi_position {
        "multipoint"
    } else {
        "single_point"
    };
    let position_count = if multipoint {
        request.positions.len()
    } else {
        1
    };
    if multipoint {
        for position in request.positions {
            let speaker_ir = speaker_ir_for(position.irs_f32);
            let is_design = position.role == "design";
            let design_index = if is_design {
                // design 位置按 request.positions 顺序进入 PlantSet，序号即当前 plant_positions 长度。
                Some(plant_positions.len())
            } else {
                None
            };
            position_report_inputs.push(PositionReportInput {
                position_id: position.position_id.to_string(),
                label: position.label.to_string(),
                role: position.role.to_string(),
                weight: position.weight,
                optimization_role: if is_design {
                    "design"
                } else {
                    "validation_holdout"
                },
                design_index,
                speaker_ir: speaker_ir.clone(),
            });
            if position.role == "design" {
                plant_positions.push(MeasuredPositionIrs {
                    name: position.position_id.to_string(),
                    weight: position.weight,
                    sample_rate_hz: f64::from(request.sample_rate_hz),
                    speaker_ir,
                });
                optimization_positions.push(json!({
                    "id": position.position_id,
                    "label": position.label,
                    "role": position.role,
                    "weight": position.weight,
                }));
            } else {
                validation_positions.push(json!({
                    "id": position.position_id,
                    "label": position.label,
                    "role": position.role,
                    "weight": position.weight,
                    "excluded": "holdout: role=validation 不参与预算优化 PlantSet",
                }));
            }
        }
    } else {
        let speaker_ir = speaker_ir_for(request.irs_f32);
        position_report_inputs.push(PositionReportInput {
            position_id: "single-point".to_string(),
            label: "single-point".to_string(),
            role: "design".to_string(),
            weight: 1.0,
            optimization_role: "design",
            design_index: Some(0),
            speaker_ir: speaker_ir.clone(),
        });
        plant_positions.push(MeasuredPositionIrs {
            name: "single-point".to_string(),
            weight: 1.0,
            sample_rate_hz: f64::from(request.sample_rate_hz),
            speaker_ir,
        });
        optimization_positions.push(json!({
            "id": null,
            "label": null,
            "role": "design",
            "weight": 1.0,
            "note": "legacy single-point: measured IRs carry no position_id/position_label",
        }));
    }
    let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
    let plants = plant_from_measured_irs(&cfg, &plant_positions, n_hf_speakers)
        .map_err(|e| invalid("irs", format!("整理 plant 失败：{e}")))?;
    // 参考位定义完全沿用 dualrate-cal `reference_position(&plants)`（权重最大的 design 位置；
    // 并列取最前；全 0 权重取首个），这里只做显式标记/披露，不改权重策略、优化目标或门控。
    // `plants.positions` 与 `plant_positions` 一一对应且同序，单点路径为单个 "single-point"。
    let reference_design_index = reference_position(&plants);
    let reference_position_id = plant_positions
        .get(reference_design_index)
        .expect("reference_position 指向 plants 内的 design 位置，plant_positions 与其同序一一对应")
        .name
        .clone();
    let freqs = cfg.freqs();
    let (target, target_source): (TargetCurve, String) = match request.target_points {
        Some(points) if points.len() >= 2 => match TargetCurve::from_points(&freqs, points, 0) {
            Ok(curve) => (curve, request.target_source_label.to_string()),
            Err(e) => (
                TargetCurve::flat(&freqs, 0.0, 0),
                format!("default_flat_0db（目标曲线映射失败，退回显式平坦：{e}）"),
            ),
        },
        _ => (
            TargetCurve::flat(&freqs, 0.0, 0),
            format!(
                "default_flat_0db（{} 未提供 >=2 个有效控制点，退回显式平坦）",
                request.target_source_label
            ),
        ),
    };
    // ---- HF 逐 lane 分组目标映射（局部改进；边界见 design.target_mapping.boundary）----
    // 空输入 = 旧行为：所有 HF lane 共用上面的单一系统目标 target。
    // 非空输入必须按 DAC 恰好覆盖扬声器顺序中的全部 HF 卫星 lane；缺/多/重复都拒绝，
    // 不静默回退（避免把某个组的声明曲线悄悄换成另一条曲线）。
    let mut hf_lane_target_meta: Vec<Value> = Vec::new();
    let hf_lane_targets_curves: Vec<TargetCurve> = if request.hf_lane_targets.is_empty() {
        Vec::new()
    } else {
        let mut by_dac: BTreeMap<u16, &BudgetLaneTarget<'_>> = BTreeMap::new();
        for lane in request.hf_lane_targets {
            if by_dac.insert(lane.dac, lane).is_some() {
                return Err(invalid(
                    "hf_lane_targets",
                    format!("逐 HF lane 分组目标包含重复 DAC {}", lane.dac),
                ));
            }
        }
        let mut curves = Vec::with_capacity(n_hf_speakers);
        for (hf_lane, &dac) in ordered_channels[..n_hf_speakers].iter().enumerate() {
            let Some(lane) = by_dac.remove(&dac) else {
                return Err(invalid(
                    "hf_lane_targets",
                    format!(
                        "HF 卫星 lane {hf_lane}（DAC {dac}）缺少所属分组目标曲线；扬声器顺序 {:?}，已提供 DAC {:?}",
                        ordered_channels,
                        request
                            .hf_lane_targets
                            .iter()
                            .map(|lane| lane.dac)
                            .collect::<Vec<_>>()
                    ),
                ));
            };
            if lane.points.len() < 2 {
                return Err(invalid(
                    "hf_lane_targets",
                    format!(
                        "HF lane {hf_lane}（DAC {dac}）的分组目标（group={}, curve={}）控制点不足 2 个（实际 {}）",
                        lane.group,
                        lane.curve,
                        lane.points.len()
                    ),
                ));
            }
            if lane
                .points
                .iter()
                .any(|(freq, db)| !freq.is_finite() || *freq <= 0.0 || !db.is_finite())
            {
                return Err(invalid(
                    "hf_lane_targets",
                    format!(
                        "HF lane {hf_lane}（DAC {dac}）的分组目标（group={}, curve={}）控制点必须为有限数且频率 > 0",
                        lane.group, lane.curve
                    ),
                ));
            }
            let curve = TargetCurve::from_points(&freqs, lane.points, 0).map_err(|e| {
                invalid(
                    "hf_lane_targets",
                    format!(
                        "HF lane {hf_lane}（DAC {dac}）的分组目标（group={}, curve={}）映射到频点网格失败：{e}",
                        lane.group, lane.curve
                    ),
                )
            })?;
            curves.push(curve);
            hf_lane_target_meta.push(json!({
                "hf_lane": hf_lane,
                "dac": dac,
                "group": lane.group,
                "curve": lane.curve,
                "target_points_count": lane.points.len(),
            }));
        }
        if !by_dac.is_empty() {
            return Err(invalid(
                "hf_lane_targets",
                format!(
                    "逐 HF lane 分组目标包含非 HF 卫星 DAC（低音炮不承载 HF lane）：{:?}",
                    by_dac.keys().copied().collect::<Vec<_>>()
                ),
            ));
        }
        curves
    };
    // ---- 逐 sub lane 分组目标映射（可选；与 HF 逐 lane 映射同规则）----
    // 空输入 = 旧行为：所有 sub 输入共用单一系统目标 T·C_LP。
    // 非空输入必须按 DAC 恰好覆盖扬声器顺序末尾的全部低音炮；缺/多/重复都拒绝，不静默回退。
    let mut sub_lane_target_meta: Vec<Value> = Vec::new();
    let sub_lane_targets_curves: Vec<TargetCurve> = if request.sub_lane_targets.is_empty() {
        Vec::new()
    } else {
        let mut by_dac: BTreeMap<u16, &BudgetLaneTarget<'_>> = BTreeMap::new();
        for lane in request.sub_lane_targets {
            if by_dac.insert(lane.dac, lane).is_some() {
                return Err(invalid(
                    "sub_lane_targets",
                    format!("逐 sub lane 分组目标包含重复 DAC {}", lane.dac),
                ));
            }
        }
        let mut curves = Vec::with_capacity(subwoofer_count);
        for (sub_lane, &dac) in subwoofers.iter().enumerate() {
            let Some(lane) = by_dac.remove(&dac) else {
                return Err(invalid(
                    "sub_lane_targets",
                    format!(
                        "sub lane {sub_lane}（DAC {dac}）缺少所属分组目标曲线；低音炮顺序 {:?}，已提供 DAC {:?}",
                        subwoofers,
                        request
                            .sub_lane_targets
                            .iter()
                            .map(|lane| lane.dac)
                            .collect::<Vec<_>>()
                    ),
                ));
            };
            if lane.points.len() < 2 {
                return Err(invalid(
                    "sub_lane_targets",
                    format!(
                        "sub lane {sub_lane}（DAC {dac}）的分组目标（group={}, curve={}）控制点不足 2 个（实际 {}）",
                        lane.group,
                        lane.curve,
                        lane.points.len()
                    ),
                ));
            }
            if lane
                .points
                .iter()
                .any(|(freq, db)| !freq.is_finite() || *freq <= 0.0 || !db.is_finite())
            {
                return Err(invalid(
                    "sub_lane_targets",
                    format!(
                        "sub lane {sub_lane}（DAC {dac}）的分组目标（group={}, curve={}）控制点必须为有限数且频率 > 0",
                        lane.group, lane.curve
                    ),
                ));
            }
            let curve = TargetCurve::from_points(&freqs, lane.points, 0).map_err(|e| {
                invalid(
                    "sub_lane_targets",
                    format!(
                        "sub lane {sub_lane}（DAC {dac}）的分组目标（group={}, curve={}）映射到频点网格失败：{e}",
                        lane.group, lane.curve
                    ),
                )
            })?;
            curves.push(curve);
            sub_lane_target_meta.push(json!({
                "sub_lane": sub_lane,
                "dac": dac,
                "group": lane.group,
                "curve": lane.curve,
                "target_points_count": lane.points.len(),
            }));
        }
        if !by_dac.is_empty() {
            return Err(invalid(
                "sub_lane_targets",
                format!(
                    "逐 sub lane 分组目标包含非低音炮 DAC（卫星通道不承载 sub lane）：{:?}",
                    by_dac.keys().copied().collect::<Vec<_>>()
                ),
            ));
        }
        curves
    };
    let hf_mapped = !hf_lane_targets_curves.is_empty();
    let sub_mapped = !sub_lane_targets_curves.is_empty();
    let mapping_mode = match (hf_mapped, sub_mapped) {
        (false, false) => "single_system_target",
        (true, _) => "per_lane_hf_group_curves",
        (false, true) => "per_lane_sub_group_curves",
    };
    let lf_target_curve = match (hf_mapped, sub_mapped) {
        (false, false) => json!(target_source),
        (true, false) => {
            json!("per_lane_hf_group_curves_for_satellite_lf_inputs + single_system_target_for_sub")
        }
        (false, true) => {
            json!("single_system_target_for_satellite + per_lane_sub_group_curves_for_sub_inputs")
        }
        (true, true) => {
            json!("per_lane_hf_group_curves_for_satellite_lf_inputs + per_lane_sub_group_curves_for_sub_inputs")
        }
    };
    let lf_mimo_target_mapping = match (hf_mapped, sub_mapped) {
        (false, false) => "single_system_target",
        (true, false) => "per_lane_hf_group_curves_for_satellite_lf_inputs (T_LF_i = T_i*C_LP/(C_LP+C_HP)) + single_system_target_for_sub (T_sub = T*C_LP)",
        (false, true) => "single_system_target_for_satellite_lf_inputs (T_LF = T*C_LP/(C_LP+C_HP)) + per_lane_sub_group_curves_for_sub_inputs (T_sub_j = S_j*C_LP)",
        (true, true) => "per_lane_hf_group_curves_for_satellite_lf_inputs (T_LF_i = T_i*C_LP/(C_LP+C_HP)) + per_lane_sub_group_curves_for_sub_inputs (T_sub_j = S_j*C_LP)",
    };
    let system_metrics_target_mapping = match (hf_mapped, sub_mapped) {
        (false, false) => "single_system_target",
        (true, false) => "per_lane_hf_group_curves + single_target_for_sub",
        (false, true) => "single_target_for_satellite + per_lane_sub_group_curves",
        (true, true) => "per_lane_hf_group_curves + per_lane_sub_group_curves",
    };
    let mapping_boundary = match (hf_mapped, sub_mapped) {
        (false, false) => "all HF lanes, LF MIMO seed/reopt, joint objective/stage metrics and system_metrics/internal gate use the single system target curve; no per-group target mapping",
        (true, false) => "HF satellite lanes use per-lane declared group target curves; robust HF residual targets, LF MIMO seed/reopt (joint run_joint_calibration_with_lane_targets and outer optimize_lf_with_fixed_hf_with_lane_targets), joint objective/stage metrics, system_metrics/evaluate_system_with_lane_targets/internal gate and position_reports evaluate HF satellite inputs per lane against their group target curves and sub inputs against the single system target curve (C_LP); satellite LF branch targets are split per lane (T_LF_i=T_i*C_LP/(C_LP+C_HP)); sub LF input still uses the single system target (T_sub=T*C_LP); not full per-input/per-group joint target mapping",
        (false, true) => "sub lane inputs use per-lane declared sub group target curves (S_j*C_LP); LF MIMO seed/reopt (joint run_joint_calibration_with_lane_targets_and_sub_targets and outer optimize_lf_with_fixed_hf_with_lane_targets_and_sub_targets), joint objective/stage metrics, system_metrics/evaluate_system_with_lane_and_sub_targets/internal gate and position_reports evaluate sub inputs per sub lane against their sub group target curves (S_j*C_LP) while HF satellite inputs still use the single system target curve; sub LF branch targets are S_j*C_LP; base scalar target/TargetCurve still applies where no lane curve is assigned; not full per-input/per-group cross-input joint optimization",
        (true, true) => "HF satellite lanes use per-lane declared group target curves and sub inputs use per-lane declared sub group target curves (S_j*C_LP); robust HF residual targets, LF MIMO seed/reopt (joint run_joint_calibration_with_lane_targets_and_sub_targets and outer optimize_lf_with_fixed_hf_with_lane_targets_and_sub_targets), joint objective/stage metrics, system_metrics/evaluate_system_with_lane_and_sub_targets/internal gate and position_reports evaluate HF satellite inputs per lane against their group target curves and sub inputs per sub lane against their sub group target curves (S_j*C_LP); satellite LF branch targets are split per lane (T_LF_i=T_i*C_LP/(C_LP+C_HP)); sub LF branch targets are S_j*C_LP; base scalar target/TargetCurve still applies where no lane curve is assigned; not full per-input/per-group cross-input joint optimization",
    };
    let system_gate_target_curve = if !hf_mapped && !sub_mapped {
        json!(target_source)
    } else {
        json!(system_metrics_target_mapping)
    };
    let target_mapping = json!({
        "mode": mapping_mode,
        "hf_lanes": hf_lane_target_meta,
        "sub_lanes": sub_lane_target_meta,
        "sub_target_mapping": if sub_mapped { "per_lane_sub_group_curves" } else { "single_system_target_for_sub" },
        "lf_target_curve": lf_target_curve,
        "lf_mimo_target_mapping": lf_mimo_target_mapping,
        "system_metrics_target_mapping": system_metrics_target_mapping,
        "system_gate_target_curve": system_gate_target_curve,
        "boundary": mapping_boundary,
    });
    let weights = Weights::default_for(&cfg);
    let plan_options = PlanExportOptions {
        block_size: request.block_size,
        dac_channels: request.plan_channels,
        dac_routes: ordered_channels.clone(),
        main_taps: None,
        input_channels: u16::try_from(n_speakers)
            .map_err(|_| invalid("irs", format!("扬声器数 {n_speakers} 超出 u16")))?,
        fold_src: (0..u16::try_from(n_speakers).unwrap_or(0)).collect(),
    };
    let subwoofer_order_note = if subwoofer_count == 1 {
        format!("subwoofer_dac={subwoofer_dac:?} last")
    } else {
        format!("subwoofer_dacs={subwoofers:?} last (subwoofer_dac=None)")
    };
    let mapping_assumption = format!(
        "speaker_order={ordered_channels:?} (speaker_order_rule=非低音炮通道升序+低音炮通道升序; {subwoofer_order_note}; subwoofer_dacs={subwoofers:?}; subwoofer_count={subwoofer_count}; subwoofer_source={subwoofer_source}; 低音炮按 Bass Control 独立 LF-only); n_hf_speakers={n_hf_speakers}; dac_routes=speaker_order; input_channels={n_speakers}; fold_src=0..{n_speakers}"
    );
    let base_request =
        |candidates: Vec<SinglePointCandidate>, other_ms: f64| SinglePointBudgetRequest {
            total_latency_budget_ms: request.total_latency_budget_ms,
            other_stages_delay_ms: other_ms,
            candidates,
            pre_ringing_threshold_db: -40.0,
            joint_rounds: None,
            plan_options: plan_options.clone(),
            hf_lane_targets: hf_lane_targets_curves.clone(),
            hf_lane_roles: request.hf_lane_roles.clone(),
            sub_lane_targets: sub_lane_targets_curves.clone(),
        };
    let mut fallback_attempted = false;
    let mut fallback_notes: Vec<String> = Vec::new();
    let fs = f64::from(request.sample_rate_hz);
    let total_budget_samples_floor = (request.total_latency_budget_ms / 1000.0 * fs).floor() as u64;
    // 设计库的 actual_total_delay 是名义 D_sys 口径；导出 Plan 后由 host admission 复核真实
    // 图延迟（crossover + matrix 峰 + protection）。若真实图延迟超过用户预算，把差额作为
    // 额外 other_stages 预留再设计，直到预算内可用或结构化报最小所需总延迟。
    let runtime_stages = runtime_stage_accounting(
        request.runtime_stage_delays,
        request.runtime_stage_delays_origin,
        request.sample_rate_hz,
    );
    let runtime_stage_samples = runtime_stages.total_samples;
    // 预留口径：把运行时阶段按 per-stage ceil 得到的样本数换算回毫秒，初始即并入 other_stages，
    // 使双速率库的 D_sys 为 plan 图内延迟留出足够余量（避免运行时阶段挤占 FIR 预算）。
    let runtime_reserved_ms = runtime_stage_samples as f64 / fs * 1000.0;
    let mut reserved_other_ms = request.other_stages_delay_ms + runtime_reserved_ms;
    let mut accepted_outcome = None;
    let mut accepted_plan = None;
    let mut accepted_bytes = None;
    let mut accepted_breakdown: Option<khaen_host::admission::LatencyBreakdown> = None;
    let mut last_insufficient = None;
    let mut last_host_latency_samples = None;
    for attempt in 0..4 {
        // 默认请求传空 candidates：由 single_point_budget 按本次可用 FIR 预算生成预算感知默认网格
        // （旧 taps=2048 两项基线 + 大预算时的更大 taps/D_sys 利用候选）；避免总预算变化时
        // 一直回退到同一 D_sys/taps。小预算回退路径（attempt>0）仍用显式 smaller_tap_candidates()。
        let mut current = design_single_point_budget_with_hf_refine(
            &plants,
            &cfg,
            &xover,
            &target,
            &weights,
            &base_request(Vec::new(), reserved_other_ms),
        )
        .map_err(|e| invalid("budget_design", format!("默认候选设计失败：{e}")))?;
        if current.status == SinglePointStatus::BudgetInsufficient {
            fallback_attempted = true;
            fallback_notes.push(format!(
                "attempt {attempt}: 默认候选预算不足（other_stages 预留 {reserved_other_ms:.6} ms，最小所需总延迟 {:?} ms / {:?} samples），尝试更小 taps 网格 [1024,512,256]",
                current.budget.minimum_required_total_delay_ms,
                current.budget.minimum_required_total_delay_samples
            ));
            match design_single_point_budget_with_hf_refine(
                &plants,
                &cfg,
                &xover,
                &target,
                &weights,
                &base_request(smaller_tap_candidates(), reserved_other_ms),
            ) {
                Ok(retry) => {
                    if retry.status != SinglePointStatus::BudgetInsufficient {
                        fallback_notes.push("小 taps 回退网格在预算内产出候选".to_string());
                    } else {
                        fallback_notes.push(format!(
                            "小 taps 回退网格仍预算不足（最小所需总延迟 {:?} ms / {:?} samples）",
                            retry.budget.minimum_required_total_delay_ms,
                            retry.budget.minimum_required_total_delay_samples
                        ));
                    }
                    current = retry;
                }
                Err(e) => {
                    fallback_notes.push(format!("小 taps 回退网格设计调用失败：{e}"));
                }
            }
        }
        if current.status == SinglePointStatus::BudgetInsufficient {
            last_insufficient = Some(current);
            break;
        }
        let bytes = current.plan_bytes.clone().ok_or_else(|| {
            invalid(
                "plan_bytes",
                "预算设计返回非 BudgetInsufficient 但没有方案字节".to_string(),
            )
        })?;
        let plan = Plan::decode(&bytes)
            .map_err(|e| invalid("plan_bytes", format!("预算设计产出的方案字节无法解码：{e}")))?;
        let host_admission =
            khaen_host::admission::admit(&plan, &khaen_host::admission::AdmissionLimits::default());
        let host_samples = host_admission.budget.latency_samples;
        last_host_latency_samples = Some(host_samples);
        let chain_samples = host_samples.saturating_add(runtime_stage_samples);
        if chain_samples <= total_budget_samples_floor {
            accepted_breakdown = Some(*host_admission.budget.latency_breakdown);
            accepted_outcome = Some(current);
            accepted_plan = Some(plan);
            accepted_bytes = Some(bytes);
            break;
        }
        let deficit_samples = chain_samples - total_budget_samples_floor;
        let extra_ms = deficit_samples as f64 / fs * 1000.0 + 1e-6;
        fallback_notes.push(format!(
            "attempt {attempt}: host admission plan latency {host_samples} samples + 运行时阶段 {runtime_stage_samples} samples = {chain_samples} samples 超过用户预算 {total_budget_samples_floor} samples；增加 other_stages 预留 +{extra_ms:.6} ms 后重设计"
        ));
        reserved_other_ms += extra_ms;
    }
    let host_plus_runtime =
        last_host_latency_samples.map(|samples| samples.saturating_add(runtime_stage_samples));
    let resampler_side_samples = resampler_side_delay_samples(&cfg).unwrap_or(0) as u64;
    let (Some(mut outcome), Some(plan), Some(bytes), Some(breakdown)) = (
        accepted_outcome,
        accepted_plan,
        accepted_bytes,
        accepted_breakdown,
    ) else {
        // 库级 minimum_required_total_delay 是名义 D_sys + other_stages 口径，不含重采样器
        // 侧延迟；host admission 的 plan 延迟才计入整链。无 host plan 可用时必须把已知的
        // 重采样器侧延迟补进最小所需总延迟，与 available_for_fir 的扣减口径一致。
        let library_minimum_required_samples = last_insufficient
            .as_ref()
            .and_then(|outcome| outcome.budget.minimum_required_total_delay_samples)
            .map(|samples| samples.saturating_add(resampler_side_samples as usize));
        let minimum_required_total_delay_samples = library_minimum_required_samples
            .into_iter()
            .chain(host_plus_runtime.map(|samples| samples as usize))
            .max();
        let minimum_required_total_delay_ms =
            minimum_required_total_delay_samples.map(|samples| samples as f64 / fs * 1000.0);
        let resampler_side_note = format!(
            "（最小所需总延迟按 host admission 整链口径已计入重采样器侧延迟 {} samples；host plan 不可用时以库级最小值为基线加该已知侧延迟，不含未知图峰延迟）",
            resampler_side_samples
        );
        let message = if last_insufficient.is_some() {
            fallback_notes.join("；")
                + &format!(
                    "；最小所需总延迟 {:?} ms / {:?} samples{}，预算 {} ms 无法容纳",
                    minimum_required_total_delay_ms,
                    minimum_required_total_delay_samples,
                    resampler_side_note,
                    request.total_latency_budget_ms
                )
        } else {
            let host_ms = last_host_latency_samples
                .map(|samples| samples.saturating_add(runtime_stage_samples) as f64 / fs * 1000.0)
                .unwrap_or(f64::NAN);
            fallback_notes.join("；")
                + &format!(
                    "；导出方案 host admission 延迟 {host_ms:.6} ms 超过用户预算 {} ms，预留重试后仍无法在预算内产出方案",
                    request.total_latency_budget_ms
                )
        };
        let reserved_other_samples = (reserved_other_ms / 1000.0 * fs).ceil() as u64;
        return Err(BudgetHybridError::BudgetInsufficient {
            message,
            minimum_required_total_delay_ms,
            minimum_required_total_delay_samples,
            available_for_fir_samples: total_budget_samples_floor
                .saturating_sub(reserved_other_samples)
                .saturating_sub(resampler_side_samples)
                as usize,
        });
    };
    let host_latency_samples =
        last_host_latency_samples.expect("accepted plan has host admission latency");
    // 把 design 账本的“实际总延迟”改为**整链** = host admission 复核的 plan 图延迟 + 已提供的
    // 运行时阶段样本；plan-only 的 host 延迟仍单独披露在 plan_host_latency_samples（不混用）。
    let chain_latency_samples = host_latency_samples.saturating_add(runtime_stage_samples);
    outcome.budget.actual_total_delay_samples = Some(chain_latency_samples as usize);
    outcome.budget.actual_total_delay_ms = Some(chain_latency_samples as f64 / fs * 1000.0);
    outcome.budget.remaining_budget_samples =
        Some((total_budget_samples_floor as usize).saturating_sub(chain_latency_samples as usize));
    // 逐座位响应报告：同一最终 FilterPackage 对每个输入测点逐一做模型预测（非实测）。
    let mut position_reports: Vec<Value> = Vec::new();
    let mut position_report_errors: Vec<String> = Vec::new();
    let mut design_worst_full_rms_db: Option<f64> = None;
    let mut holdout_worst_full_rms_db: Option<f64> = None;
    let mut design_positions_reported = 0usize;
    let mut holdout_positions_reported = 0usize;
    let mut band_samples: BTreeMap<String, PositionBandSamples> = BTreeMap::new();
    let mut worst_full_rms_position_id: Option<String> = None;
    let mut worst_full_rms_overall_db: Option<f64> = None;
    match outcome.filter_package.as_ref() {
        Some(pkg) => {
            for input in &position_report_inputs {
                let is_holdout = input.optimization_role == "validation_holdout";
                match evaluate_position_bands(
                    pkg,
                    &input.position_id,
                    &input.speaker_ir,
                    n_hf_speakers,
                    &hf_lane_targets_curves,
                    &sub_lane_targets_curves,
                ) {
                    Ok(bands) => {
                        let full_rms = bands
                            .iter()
                            .find(|band| band.name.starts_with("Full"))
                            .map(|band| band.rms_complex_err_db)
                            .filter(|value| value.is_finite());
                        if let Some(full_rms) = full_rms {
                            if worst_full_rms_overall_db.is_none_or(|current| full_rms > current) {
                                worst_full_rms_overall_db = Some(full_rms);
                                worst_full_rms_position_id = Some(input.position_id.clone());
                            }
                            let slot = if is_holdout {
                                &mut holdout_worst_full_rms_db
                            } else {
                                &mut design_worst_full_rms_db
                            };
                            *slot = Some(slot.map_or(full_rms, |cur| cur.max(full_rms)));
                        }
                        if is_holdout {
                            holdout_positions_reported += 1;
                        } else {
                            design_positions_reported += 1;
                        }
                        for band in &bands {
                            let entry = band_samples.entry(band.name.clone()).or_default();
                            if band.rms_complex_err_db.is_finite() {
                                entry.rms_all.push(band.rms_complex_err_db);
                                if is_holdout {
                                    entry.rms_holdout.push(band.rms_complex_err_db);
                                } else {
                                    entry.rms_design.push(band.rms_complex_err_db);
                                }
                            }
                            if band.avg_mag_dev_mean_db.is_finite() {
                                entry.mag_all.push(band.avg_mag_dev_mean_db);
                                if is_holdout {
                                    entry.mag_holdout.push(band.avg_mag_dev_mean_db);
                                } else {
                                    entry.mag_design.push(band.avg_mag_dev_mean_db);
                                }
                            }
                            if band.phase_rms_err_deg.is_finite() {
                                entry.phase_all.push(band.phase_rms_err_deg);
                                if is_holdout {
                                    entry.phase_holdout.push(band.phase_rms_err_deg);
                                } else {
                                    entry.phase_design.push(band.phase_rms_err_deg);
                                }
                            }
                            if band.spatial_std_mean_db.is_finite() {
                                entry.spatial_all.push(band.spatial_std_mean_db);
                                if is_holdout {
                                    entry.spatial_holdout.push(band.spatial_std_mean_db);
                                } else {
                                    entry.spatial_design.push(band.spatial_std_mean_db);
                                }
                            }
                            if band.mean_group_delay_ms.is_finite() {
                                entry.mean_group_delay_all.push(band.mean_group_delay_ms);
                                if is_holdout {
                                    entry
                                        .mean_group_delay_holdout
                                        .push(band.mean_group_delay_ms);
                                } else {
                                    entry.mean_group_delay_design.push(band.mean_group_delay_ms);
                                }
                            }
                            if band.max_group_delay_ms.is_finite() {
                                entry.max_group_delay_all.push(band.max_group_delay_ms);
                                if is_holdout {
                                    entry.max_group_delay_holdout.push(band.max_group_delay_ms);
                                } else {
                                    entry.max_group_delay_design.push(band.max_group_delay_ms);
                                }
                            }
                        }
                        position_reports.push(json!({
                            "position_id": input.position_id,
                            "label": input.label,
                            "role": input.role,
                            "weight": finite_json(input.weight),
                            "optimization_role": input.optimization_role,
                            "is_reference": input.design_index == Some(reference_design_index),
                            "metrics": bands.iter().map(band_metrics_json).collect::<Vec<Value>>(),
                        }));
                    }
                    Err(error) => {
                        position_report_errors.push(format!("{:?}: {error}", input.position_id));
                        position_reports.push(json!({
                            "position_id": input.position_id,
                            "label": input.label,
                            "role": input.role,
                            "weight": finite_json(input.weight),
                            "optimization_role": input.optimization_role,
                            "is_reference": input.design_index == Some(reference_design_index),
                            "metrics": [],
                            "metrics_error": error,
                        }));
                    }
                }
            }
        }
        None => position_report_errors.push(
            "最终 FilterPackage 缺失（outcome.filter_package=None），无法生成逐座位模型预测"
                .to_string(),
        ),
    }
    let holdout_full_rms_complex_err_db =
        holdout_worst_full_rms_db.map_or(Value::Null, finite_json);
    let design_full_rms_complex_err_db = design_worst_full_rms_db.map_or(Value::Null, finite_json);
    let holdout_risk = holdout_risk_json(design_worst_full_rms_db, holdout_worst_full_rms_db);
    let position_spread = json!({
        "scope": "all_reported_positions",
        "disclosure": POSITION_SPREAD_DISCLOSURE,
        "positions_reported": position_reports.len(),
        "positions_failed": position_report_errors.len(),
        "design_positions_reported": design_positions_reported,
        "holdout_positions_reported": holdout_positions_reported,
        "worst_full_rms_position_id": worst_full_rms_position_id
            .map_or(Value::Null, |id| json!(id)),
        "worst_full_rms_db": worst_full_rms_overall_db.map_or(Value::Null, finite_json),
        "bands": band_samples
            .iter()
            .map(|(name, samples)| {
                json!({
                    "name": name,
                    "count": samples.rms_all.len(),
                    "design_count": samples.rms_design.len(),
                    "holdout_count": samples.rms_holdout.len(),
                    "rms_complex_err_db": finite_values_stats(&samples.rms_all),
                    "design_rms_complex_err_db": finite_values_stats(&samples.rms_design),
                    "holdout_rms_complex_err_db": finite_values_stats(&samples.rms_holdout),
                    "avg_mag_dev_mean_db": finite_values_stats(&samples.mag_all),
                    "design_avg_mag_dev_mean_db": finite_values_stats(&samples.mag_design),
                    "holdout_avg_mag_dev_mean_db": finite_values_stats(&samples.mag_holdout),
                    "phase_rms_err_deg": finite_values_stats(&samples.phase_all),
                    "design_phase_rms_err_deg": finite_values_stats(&samples.phase_design),
                    "holdout_phase_rms_err_deg": finite_values_stats(&samples.phase_holdout),
                    "spatial_std_mean_db": finite_values_stats(&samples.spatial_all),
                    "design_spatial_std_mean_db": finite_values_stats(&samples.spatial_design),
                    "holdout_spatial_std_mean_db": finite_values_stats(&samples.spatial_holdout),
                    "mean_group_delay_ms": finite_values_stats(&samples.mean_group_delay_all),
                    "design_mean_group_delay_ms": finite_values_stats(&samples.mean_group_delay_design),
                    "holdout_mean_group_delay_ms": finite_values_stats(&samples.mean_group_delay_holdout),
                    "max_group_delay_ms": finite_values_stats(&samples.max_group_delay_all),
                    "design_max_group_delay_ms": finite_values_stats(&samples.max_group_delay_design),
                    "holdout_max_group_delay_ms": finite_values_stats(&samples.max_group_delay_holdout),
                })
            })
            .collect::<Vec<Value>>(),
    });
    let sha256 = sha256_hex(&bytes);
    let graph_id = plan.graph_id_hex();
    let plan_ledger = breakdown.to_ledger(request.sample_rate_hz);
    let plan_latency_ledger =
        serde_json::from_str::<Value>(&plan_ledger.to_json()).map_err(|e| {
            invalid(
                "plan_latency_ledger",
                format!("延迟账本 JSON 解析失败：{e}"),
            )
        })?;
    // 整链账本：plan 图内阶段（host admission 复核）+ 已提供的运行时阶段（Configured）。
    // plan 的 matrix/resampler_side 与运行时 ASRC 是不同实例，各自计入、label 区分，不重复扣。
    let mut chain_ledger: LatencyLedger = plan_ledger;
    for stage in runtime_stages.ledger_stages(request.sample_rate_hz) {
        chain_ledger.push_stage_delay(stage);
    }
    if chain_ledger.sample_rate_hz != request.sample_rate_hz {
        return Err(invalid(
            "chain_latency_ledger",
            format!(
                "chain ledger sample rate {} != request sample rate {}",
                chain_ledger.sample_rate_hz, request.sample_rate_hz
            ),
        ));
    }
    let chain_ledger_known_samples = chain_ledger
        .total_known_samples()
        .map_err(|e| invalid("chain_latency_ledger", format!("整链账本结算失败：{e}")))?;
    if chain_ledger_known_samples != chain_latency_samples {
        return Err(invalid(
            "chain_latency_ledger",
            format!(
                "chain ledger stage sum {chain_ledger_known_samples} samples != chain total {chain_latency_samples} samples (plan host {host_latency_samples} + runtime {runtime_stage_samples})"
            ),
        ));
    }
    let chain_latency_ledger =
        serde_json::from_str::<Value>(&chain_ledger.to_json()).map_err(|e| {
            invalid(
                "chain_latency_ledger",
                format!("整链延迟账本 JSON 解析失败：{e}"),
            )
        })?;
    let runtime_stage_delays_json = runtime_stages.to_json(request.sample_rate_hz);
    let auto_filled = runtime_stages.origin == Some(RuntimeStageDelaysOrigin::RtHostStatusFile);
    let runtime_stage_summary = if runtime_stages.provided && auto_filled {
        format!(
            "用户未显式提供 runtime_stage_delays_ms，daemon 从 rt-host status 文件（khaen-rt-status/v1，fresh）顶层 latency 对象自动换算并注入运行时阶段 {} samples = {:.6} ms（rt-host 运行配置值，非设备实测：帧数按 latency.sample_rate_hz 换算 ms；input_jitter_buffer = max(input_jitter_target_frames, asrc_target_fill_frames)，ASRC target fill 是 jitter 目标的同源派生预填、不重复计入；block_scheduling = block_frames 为一块保守预留；device_buffer = device_buffer_frames 是 requested_buffer_periods*block_frames 的配置请求值、不是 hw_params 实测；逐阶段 ceil(ms/1000*fs) 后相加），已计入预算约束与整链账本（chain_latency_ledger 追加 Configured 阶段，带 label 与 sample_rate_hz；运行时 ASRC 与 plan matrix/resampler_side 是不同实例，各自计入不重复扣）；仍不是 Dirac 合格结论",
            runtime_stage_samples,
            runtime_stage_samples as f64 / fs * 1000.0,
        )
    } else if runtime_stages.provided {
        format!(
            "调用方经 solve_inputs.runtime_stage_delays_ms 显式提供的运行时阶段 {} samples = {:.6} ms（配置输入，非设备实测、非自动采集；逐阶段 ceil(ms/1000*fs) 后相加），已计入预算约束与整链账本（chain_latency_ledger 追加 Configured 阶段，带 label 与 sample_rate_hz；运行时 ASRC 与 plan matrix/resampler_side 是不同实例，各自计入不重复扣）；仍不是 Dirac 合格结论",
            runtime_stage_samples,
            runtime_stage_samples as f64 / fs * 1000.0,
        )
    } else {
        "运行时阶段未提供（input_jitter_buffer/asrc/block_scheduling/device_buffer 共 0 samples）：用户未提供 solve_inputs.runtime_stage_delays_ms，且 rt-host status 文件缺失/过期/字段不全/不可转换，故未自动注入；运行时 ASRC/抖动环/设备缓冲仍未入账（NOT_WIRED），本轮不伪造自动采集；plan 图内延迟仍在用户预算内，不是设备实测".to_string()
    };
    let mut budget_ledger_json = json!(outcome.budget);
    if let Some(object) = budget_ledger_json.as_object_mut() {
        object.insert(
            "note".to_string(),
            json!("daemon 预算设计路径已将 actual_total_delay_samples 改写为 host admission plan 图延迟 + 运行时阶段 samples 的整链口径（plan_host_latency_samples 已含重采样器侧延迟；resampler_side_delay_samples 仅披露该侧延迟样本数，不重复相加）；库级名义 D_sys 口径说明已被本字段替换。"),
        );
        object.insert(
            "plan_host_latency_samples".to_string(),
            json!(host_latency_samples),
        );
        object.insert(
            "runtime_stage_samples".to_string(),
            json!(runtime_stage_samples),
        );
        object.insert(
            "total_chain_latency_samples".to_string(),
            json!(chain_latency_samples),
        );
        object.insert(
            "total_chain_latency_ms".to_string(),
            json!(chain_latency_samples as f64 / fs * 1000.0),
        );
        object.insert(
            "actual_total_delay_source".to_string(),
            json!(if auto_filled {
                "host admission plan graph latency + auto-filled rt-host status latency runtime stage delays (rt_host_status_file.latency, configured not measured); plan-only host latency stays in plan_host_latency_samples; not a device measurement"
            } else if runtime_stages.provided {
                "host admission plan graph latency + caller-supplied configured runtime stage delays (solve_inputs.runtime_stage_delays_ms); plan-only host latency stays in plan_host_latency_samples; not a device measurement"
            } else {
                "host admission plan graph latency only; runtime stage delays NOT_WIRED (not provided and no usable rt-host status latency); plan-only host latency stays in plan_host_latency_samples; not a device measurement"
            }),
        );
    }
    let plan_latency_breakdown = json!({
        "crossover_samples": breakdown.crossover_samples,
        "matrix_samples": breakdown.matrix_samples,
        "post_fir_samples": breakdown.post_fir_samples,
        "protection_samples": breakdown.protection_samples,
        "modeled_samples": breakdown.modeled_samples(),
        "total_samples": breakdown.total_samples(),
        "whole_graph_impulse_peak_samples": breakdown.whole_graph_impulse_peak_samples,
        "impulse_excess_samples": breakdown.impulse_excess_samples(),
        "source": "khaen_host::admission::admit on exported ABI v3 plan; total = max(modeled crossover+matrix+post_fir+protection, measured whole-graph impulse peak); impulse_excess = measured peak above modeled sum; not a device measurement",
    });
    let selected_report = outcome
        .selected_candidate
        .and_then(|idx| outcome.candidates.get(idx));
    let status_label = match outcome.status {
        SinglePointStatus::MetGate => "met_gate",
        SinglePointStatus::BestEffortGateFailed => "best_effort_gate_failed",
        SinglePointStatus::BudgetInsufficient => "budget_insufficient",
    };
    let target_mapping_disclosure = match (hf_mapped, sub_mapped) {
        (false, false) => format!(
            "所有 HF 卫星 lane、LF MIMO 种子/重解与系统质量门（system_metrics/evaluate_system/逐座位评估）均使用项目单一全频目标（来源：{target_source}）；未提供逐 lane 分组目标，项目按组目标未逐组映射（见 target_mapping，非完整逐输入联合目标）；HF 预算目标由该单一系统目标与 LF 残差推导覆盖 20–20k；本次外层 HF/LF 迭代 {} 次（由库内 Full 不劣化 + 分带守卫 + 内部质量门不降级复合判据决定是否采用，详见 hf_refine_notes）；该判据仅内部候选比较，不是 Dirac 合格结论",
            outcome.hf_refine_iterations
        ),
        (true, false) => format!(
            "HF 卫星 lane 已按所属项目分组曲线逐 lane 映射（见 target_mapping）；HF 稳健残差目标、LF MIMO 种子/重解（联合校准与固定预算 HF 下的 LF 重优化）、联合目标/阶段指标、system_metrics/evaluate_system_with_lane_targets/内部质量门与逐座位 position_reports 均对 HF 卫星输入按各 lane 分组目标评估；卫星 LF 分支目标按 T_i·C_LP/(C_LP+C_HP) 逐 lane 拆分；sub 输入（只 LF）仍使用项目单一系统目标（来源：{target_source}；T_sub=T·C_LP）；项目按组目标未覆盖 sub 输入（非完整逐输入/逐组联合目标）；HF 预算目标由各 lane 的分组目标与 LF 残差推导覆盖 20–20k；本次外层 HF/LF 迭代 {} 次（由库内 Full 不劣化 + 分带守卫 + 内部质量门不降级复合判据决定是否采用，详见 hf_refine_notes）；该判据仅内部候选比较，不是 Dirac 合格结论",
            outcome.hf_refine_iterations
        ),
        (false, true) => format!(
            "低音炮（sub）输入已按所属项目分组曲线逐 sub 映射（见 target_mapping）；LF MIMO 种子/重解（联合校准与固定预算 HF 下的 LF 重优化）、联合目标/阶段指标、system_metrics/evaluate_system_with_lane_and_sub_targets/内部质量门与逐座位 position_reports 均对 sub 输入按各 sub 分组目标 S_j·C_LP 评估；sub 输入（只 LF）的 LF 分支与系统目标均为 S_j·C_LP（不再使用单一系统目标 T_sub=T·C_LP；基础 target/TargetCurve 字段仍保留，作为未提供/未声明分组曲线通道的回退，来源：{target_source}）；HF 卫星 lane 未提供逐 lane 分组目标，仍使用项目单一系统目标 T；未声明分组曲线的通道如实回退单一系统目标（非完整逐输入/逐组联合目标、非跨输入联合优化）；HF 预算目标由该单一系统目标与 LF 残差推导覆盖 20–20k；本次外层 HF/LF 迭代 {} 次（由库内 Full 不劣化 + 分带守卫 + 内部质量门不降级复合判据决定是否采用，详见 hf_refine_notes）；该判据仅内部候选比较，不是 Dirac 合格结论",
            outcome.hf_refine_iterations
        ),
        (true, true) => format!(
            "HF 卫星 lane 与低音炮（sub）输入均已按所属项目分组曲线逐 lane / 逐 sub 映射（见 target_mapping）；HF 稳健残差目标、LF MIMO 种子/重解（联合校准与固定预算 HF 下的 LF 重优化）、联合目标/阶段指标、system_metrics/evaluate_system_with_lane_and_sub_targets/内部质量门与逐座位 position_reports 均对 HF 卫星输入按各 lane 分组目标 T_i 评估、对 sub 输入按各 sub 分组目标 S_j·C_LP 评估；卫星 LF 分支目标按 T_i·C_LP/(C_LP+C_HP) 逐 lane 拆分；sub 输入（只 LF）的 LF 分支与系统目标均为 S_j·C_LP（逐 sub 分组，不再使用单一系统目标 T_sub=T·C_LP；基础 target/TargetCurve 字段仍保留，作为未提供/未声明分组曲线通道的回退，来源：{target_source}）；未声明分组曲线的通道如实回退单一系统目标（非完整逐输入/逐组联合目标、非跨输入联合优化）；HF 预算目标由各 lane 的分组目标与 LF 残差推导覆盖 20–20k；本次外层 HF/LF 迭代 {} 次（由库内 Full 不劣化 + 分带守卫 + 内部质量门不降级复合判据决定是否采用，详见 hf_refine_notes）；该判据仅内部候选比较，不是 Dirac 合格结论",
            outcome.hf_refine_iterations
        ),
    };
    let disclosure = vec![
        "延迟账本为显式预算预测，不是设备实测".to_string(),
        format!(
            "计划数字延迟由导出方案经 host admission 复核：plan-only total {host_latency_samples} samples = {:.6} ms = max(四项建模和 {modeled} samples [crossover {co} + matrix {ma} + post_fir {pf} + protection {pr}], 整图脉冲峰 {:?})，其中脉冲超额单列 impulse_excess={excess} samples（不摊入任何单项）；整链数字延迟 = plan host {host_latency_samples} + 运行时阶段 {runtime_stage_samples} = {chain_latency_samples} samples = {:.6} ms，在用户预算内。本轮设计传给 dualrate 的 other_stages 预留 {} ms（初始 {} ms + 运行时预留 {:.6} ms + 超预算差额回补）。{runtime_stage_summary}。",
            host_latency_samples as f64 / fs * 1000.0,
            breakdown.whole_graph_impulse_peak_samples,
            chain_latency_samples as f64 / fs * 1000.0,
            reserved_other_ms,
            request.other_stages_delay_ms,
            runtime_reserved_ms,
            modeled = breakdown.modeled_samples(),
            co = breakdown.crossover_samples,
            ma = breakdown.matrix_samples,
            pf = breakdown.post_fir_samples,
            pr = breakdown.protection_samples,
            excess = breakdown.impulse_excess_samples(),
        ),
        format!("通道映射假设：{mapping_assumption}"),
        format!(
            "低音炮按 Bass Control 独立 LF-only：subwoofer_dacs={subwoofers:?}（count={subwoofer_count}，source={subwoofer_source}）；speaker_order=非低音炮通道升序+低音炮通道升序（低音炮全部排最后），n_hf_speakers={n_hf_speakers}={n_speakers}-{subwoofer_count}；多个低音炮是各自独立 DAC lane 的 LF-only 扬声器，不做联合/合并假设"
        ),
        target_mapping_disclosure,
        if outcome.met_gate {
            "内部质量门通过（仅内部指标，不等同 Dirac 合格结论）".to_string()
        } else {
            "内部质量门未过：best-effort 交付，未达标项见 gate.failed_reasons / failed_lanes".to_string()
        },
        if multi_position {
            format!(
                "多点预算设计：position_mode=multipoint，共 {position_count} 个测点；role=design 的 {} 个测点按权重进入优化 PlantSet 做加权稳健折中（权重来自分析 IR 的 position_weight），role=validation 的 {} 个测点只作 holdout、不参与优化也不进入 PlantSet；结论是固定架构与离散候选上的预测性折衷，不是 Dirac 合格结论，不是实测",
                optimization_positions.len(),
                validation_positions.len()
            )
        } else if multipoint {
            format!(
                "单点预算设计：position_mode=single_point，仅由 1 个带 position_id 的 design 测点 IR 优化（position_id={:?}、label={:?}、weight={}），不冒充多点，不包含任何验证测点",
                request.positions[0].position_id,
                request.positions[0].label,
                request.positions[0].weight
            )
        } else {
            "单点预算设计：position_mode=single_point，仅由单测点 IR 优化（name=single-point、weight=1.0），不冒充多点，不包含任何验证测点".to_string()
        },
        "逐座位响应指标（position_reports）是用同一最终滤波包（FilterPackage 的 config/crossover/lf/hf/target）在各测点原始 IR 上做的模型预测：逐测点构造单位置 PlantSet（weight=1.0、同一扬声器顺序与 n_hf_speakers、pkg.config），经 total_response + evaluate_system_with_lane_and_sub_targets（提供逐 HF lane 分组目标时 HF 卫星输入逐 lane；提供逐 sub lane 分组目标时 sub 输入按各 sub 分组 S_j·C_LP；缺失的一侧保持单一系统目标 T / T·C_LP；两套 lane 目标都未提供时走 evaluate_system 旧路径）得到四频带 BandMetrics；不是实测、不是 Dirac 合格结论。非有限值（NaN/Inf）序列化为 null，不伪造数值".to_string(),
        if multi_position {
            "design 位置参与加权优化（权重仅用于 design 优化加权），validation 位置仅作 post-hoc holdout 评估、不参与优化；逐位置报告不做任何二次优化或调权；holdout_full_rms_complex_err_db = validation 位置中 Full 25-16k 频带 rms_complex_err_db 的最大值（按频带名前缀 Full 匹配），design_full_rms_complex_err_db 同理针对 design 位置；无有效有限值时为 null".to_string()
        } else if multipoint {
            format!(
                "单点（positioned）路径仅 1 条 position_report（position_id={:?}、label={:?}、optimization_role=design、weight={}），不存在 holdout 测点，holdout_full_rms_complex_err_db 为 null",
                request.positions[0].position_id,
                request.positions[0].label,
                request.positions[0].weight
            )
        } else {
            "单点路径仅 1 条 position_report（position_id/label=single-point、optimization_role=design、weight=1.0），不存在 holdout 测点，holdout_full_rms_complex_err_db 为 null".to_string()
        },
        if position_report_errors.is_empty() {
            format!("逐座位报告覆盖 {} 个 design 位置与 {} 个 validation(holdout) 位置；全部完成模型预测", design_positions_reported, holdout_positions_reported)
        } else {
            format!("逐座位报告存在 {} 个评估失败：{}", position_report_errors.len(), position_report_errors.join("；"))
        },
        if holdout_risk["evaluated"].as_bool() == Some(true) {
            format!(
                "holdout_risk：delta_db={}（holdout_full_rms_complex_err_db - design_full_rms_complex_err_db；正=holdout 更差），level={}；阈值 low<={} / elevated<={} / high>{} dB 仅为内部风险披露口径，不改变优化/内部质量门，也不是 Dirac 合格标准",
                holdout_risk["delta_db"],
                holdout_risk["level"],
                HOLDOUT_RISK_LOW_MAX_DB,
                HOLDOUT_RISK_ELEVATED_MAX_DB,
                HOLDOUT_RISK_ELEVATED_MAX_DB
            )
        } else {
            format!(
                "holdout_risk 未评估（evaluated=false）：{}；不伪造风险等级",
                holdout_risk["reason"]
            )
        },
    ];
    // 只读增益/求解器余量披露：直接从 single_point_budget outcome 读取，不改变优化目标、
    // 候选排序或门控，也不宣称驱动功率/声压不过载。
    let hf_lane_scales_linear = outcome.hf_lane_scales.clone();
    let hf_lane_gain_db: Vec<Option<f64>> = hf_lane_scales_linear
        .iter()
        .map(|scale| {
            if scale.is_finite() && *scale > 0.0 {
                Some(20.0 * scale.log10())
            } else {
                None
            }
        })
        .collect();
    let hf_cap_linear = 10f64.powf(weights.hf_max_gain_db / 20.0);
    let hf_lanes_within_solver_cap: Option<bool> = if hf_lane_scales_linear.is_empty() {
        None
    } else {
        Some(
            hf_lane_scales_linear
                .iter()
                .all(|scale| scale.is_finite() && *scale > 0.0 && *scale <= hf_cap_linear + 1e-9),
        )
    };
    // lf_mimo 求解器在 max |W| 超出 lf_max_gain_db + 0.2 dB（+1e-9 数值余量）时返回 Err；
    // 能产出最终 LF 解即意味着未越过该硬门，这里仍按求解器报告值如实比较。
    let lf_cap_tolerance_db = 0.2_f64;
    let lf_within_solver_cap: Option<bool> = outcome.lf_max_gain_db.map(|gain| {
        gain.is_finite() && gain <= weights.lf_max_gain_db + lf_cap_tolerance_db + 1e-9
    });
    let hf_lane_gain_margin_db: Vec<Option<f64>> = hf_lane_gain_db
        .iter()
        .map(|gain| gain.map(|gain_db| weights.hf_max_gain_db - gain_db))
        .collect();
    let hf_over_solver_cap_lanes =
        hf_lanes_exceeding_solver_cap(&hf_lane_scales_linear, weights.hf_max_gain_db);
    let lf_mimo_gain_margin_db = outcome
        .lf_max_gain_db
        .map(|gain| weights.lf_max_gain_db + lf_cap_tolerance_db - gain);
    let lf_over_solver_cap = lf_within_solver_cap.map(|within| !within);
    let source_text = "来自 single_point_budget outcome：hf_lane_scales_linear 为 robust HF 目标在 1 kHz 归零的逐 HF 卫星 lane 绝对增益（顺序与 target_mapping.hf_lanes 及导出 ABI 的 HF lane 顺序一致；已乘入导出 HF FIR 系数与 lane 元数据；受 Weights::hf_max_gain_db 约束）；hf_lane_gain_db 为其 20*log10（scale 非正/非有限时为 null，与 lane 对齐）；hf_lane_gain_margin_db = hf_max_gain_db_cap - hf_lane_gain_db（正=余量，负=超出求解器上限，与 lane 对齐；gain 为 null 时 null）；hf_over_solver_cap_lanes 为 scale 非正/非有限或 scale > 10^(hf_max_gain_db_cap/20)+1e-9 的 lane 下标列表（与 hf_lanes_within_solver_cap 同一判定；gain 为 null 的 lane 也会列入）；lf_mimo_max_gain_db 为最终 LF MIMO 解在 cap_band 内对所有扬声器/输入列取最大的求解器 |W| 增益（dB，与 FixedHfLfOptimization::max_gain_db 同口径；受 Weights::lf_max_gain_db 约束）；lf_within_solver_cap 按 <= lf_max_gain_db_cap + 0.2 dB（lf_mimo 硬约束容差，+1e-9 数值余量）比较；lf_mimo_gain_margin_db = lf_max_gain_db_cap + lf_cap_tolerance_db - lf_mimo_max_gain_db（正=余量，负=越界；无值时 null）；lf_over_solver_cap = !lf_within_solver_cap（无值时 null）；hf_lanes_within_solver_cap 在所有 scale 有限、正且 <= 10^(cap/20)+1e-9 时为 true，hf_lane_scales_linear 为空时为 null（无 lane 可检查）";
    let interpretation_text = "仅相对求解器增益上限（hf_max_gain_db / lf_max_gain_db）的滤波增益/余量披露：不是 SPL、驱动余量或声学余量的实测，不能证明扬声器/驱动不过载；不改变优化目标、候选排序或门控；不是 Dirac 合格判定；合成/模型预测（非实测）。";
    let hf_lane_gain_db_top = hf_lane_gain_db.clone();
    let gain_headroom_disclosure = json!({
        "hf_lane_scales_linear": hf_lane_scales_linear,
        "hf_lane_gain_db": hf_lane_gain_db,
        "hf_max_gain_db_cap": weights.hf_max_gain_db,
        "hf_lanes_within_solver_cap": hf_lanes_within_solver_cap,
        "hf_lane_gain_margin_db": hf_lane_gain_margin_db,
        "hf_over_solver_cap_lanes": hf_over_solver_cap_lanes,
        "lf_mimo_max_gain_db": outcome.lf_max_gain_db,
        "lf_max_gain_db_cap": weights.lf_max_gain_db,
        "lf_cap_tolerance_db": lf_cap_tolerance_db,
        "lf_within_solver_cap": lf_within_solver_cap,
        "lf_mimo_gain_margin_db": lf_mimo_gain_margin_db,
        "lf_over_solver_cap": lf_over_solver_cap,
        "source": source_text,
        "interpretation": interpretation_text,
    });
    // ---- 只读口径披露：Dirac 峰前预响应基线（不改变优化/门控/候选排序）----
    // 逐 HF lane 角色窗口已实现：角色由布局分组映射（front -> Main 2 ms，surround/height ->
    // Support 5 ms；sub 只走 LF MIMO/Bass Control，不在 HF 门；custom/all/未知/无 assignment
    // 保守回退 Main 2 ms）。逐 lane 实际角色/窗口直接取 outcome.gate.lane_gates 真值
    // （顺序与 target_mapping.hf_lanes 一致），不在此处复制死数。全部 HF lane 角色/窗口
    // 一致时 applied_design_role 为该标签、窗口为该数值；否则 applied_design_role=per_lane、
    // applied_pre_ringing_window_ms=null（不把候选名义 2 ms 误报为全局实际）。
    let w_main = ChannelRole::Main.dirac_pre_ringing_window_ms();
    let w_support = ChannelRole::Support.dirac_pre_ringing_window_ms();
    let w_sub = ChannelRole::Sub.dirac_pre_ringing_window_ms();
    let applied_design_roles_by_hf_lane: Vec<String> = outcome
        .gate
        .lane_gates
        .iter()
        .map(|g| g.role.clone())
        .collect();
    let applied_pre_ringing_window_ms_by_hf_lane: Vec<f64> = outcome
        .gate
        .lane_gates
        .iter()
        .map(|g| g.window_ms)
        .collect();
    let uniform_role = applied_design_roles_by_hf_lane
        .first()
        .filter(|first| {
            applied_design_roles_by_hf_lane
                .iter()
                .all(|role| role == *first)
        })
        .cloned();
    let uniform_window = applied_pre_ringing_window_ms_by_hf_lane
        .first()
        .copied()
        .filter(|first| {
            applied_pre_ringing_window_ms_by_hf_lane
                .iter()
                .all(|window| (window - first).abs() <= 1e-9)
        });
    let applied_design_role = if applied_design_roles_by_hf_lane.is_empty() {
        selected_report
            .map(|report| report.role.clone())
            .unwrap_or_else(|| "main".to_string())
    } else {
        uniform_role.unwrap_or_else(|| "per_lane".to_string())
    };
    let applied_window_ms: Value = if applied_pre_ringing_window_ms_by_hf_lane.is_empty() {
        json!(outcome.gate.window_ms)
    } else {
        json!(uniform_window)
    };
    let applied_role_display = match applied_design_role.as_str() {
        "main" => "Main",
        "support" => "Support",
        "sub" => "Sub",
        "per_lane" => "per-lane",
        other => other,
    };
    let group_role_mapping = json!({
        "front": format!("main ({w_main} ms)"),
        "surround": format!("support ({w_support} ms)"),
        "height": format!("support ({w_support} ms)"),
        "sub": format!("sub ({w_sub} ms; LF-only Bass Control, not in HF pre-ringing gate)"),
        "custom": format!("main ({w_main} ms; conservative fallback)"),
        "all": format!("main ({w_main} ms; conservative fallback)"),
        "unknown_or_unassigned": format!("main ({w_main} ms; conservative fallback)"),
    });
    let group_role_mapping_note = format!(
        "layout group -> HF lane role window: front -> main {w_main} ms; surround/height -> support {w_support} ms; sub -> sub (LF-only Bass Control, not in HF pre-ringing gate); custom/all/unknown/unassigned -> main {w_main} ms conservative fallback. Role selection changes only each HF lane pre-ringing gate window; optimization objective, candidate scoring, noise weights and internal threshold (-40 dB) are unchanged; not Dirac certification."
    );
    let dirac_applies_to = format!(
        "当前 HF 预算候选已实现逐 lane 角色窗口（per-lane role selection now implemented）：HF 卫星 lane 按所属布局分组使用角色窗口 — front -> Main {w_main} ms、surround/height -> Support {w_support} ms；sub 只走 LF MIMO / Bass Control，不在 HF 预响应门内；custom/all/未知/无 assignment 保守回退 Main {w_main} ms。逐 lane 实际角色/窗口见 applied_design_roles_by_hf_lane / applied_pre_ringing_window_ms_by_hf_lane（顺序与 target_mapping.hf_lanes 一致）；applied_design_role={applied_design_role}（{applied_role_display}），applied_pre_ringing_window_ms={applied_window_ms}（所有 lane 一致时为该值，混合角色时为 null，不把候选名义窗口误报为全局实际）；gate.window_ms 仅为所选候选名义角色的名义窗口。本对象为只读披露，不改变优化/门控/候选排序；不是总延迟档，也不认证 Dirac。 / Applies to every HF satellite lane: per-lane role windows are now implemented — front uses Main {w_main} ms, surround/height use Support {w_support} ms; sub inputs go only through LF MIMO / Bass Control and are not inside the HF pre-ringing gate; custom/all/unknown/unassigned conservatively fall back to Main {w_main} ms. Per-lane actual roles/windows are in applied_design_roles_by_hf_lane / applied_pre_ringing_window_ms_by_hf_lane (same order as target_mapping.hf_lanes); applied_design_role={applied_design_role}, applied_pre_ringing_window_ms={applied_window_ms} (the shared value when all lanes match, null for mixed roles so a single window is never misreported as global); gate.window_ms is only the nominal candidate-role window. Read-only disclosure; does not change optimization, gating, or candidate ranking; not total-latency presets and not Dirac certification."
    );
    let dirac_baseline_interpretation = "用户确认的 Dirac 峰前预响应口径：主/支撑/超低 2 ms / 5 ms / 15 ms 是峰前预响应时间窗约束/评价基线（time-window constraints / evaluation baselines），不是总延迟档（not total-latency presets），也不是用户另给的门槛。solver_pre_ringing_threshold_db（如 -40 dB）仅为内部阈值/内部量化与候选评价/如实披露（internal threshold / disclosure only），不是 Dirac 合格线；不表示整体效果超过 Dirac，不是 Dirac 认证，也不构成 Dirac 合格结论。未做真实 Dirac 对照；全部为模型预测/合成夹具，非实测（model predictions / synthetic fixtures, not measurements）。本对象为只读口径披露，不改变优化、门控或候选排序。";
    let dirac_baseline_reference = json!({
        "role_pre_ringing_windows_ms": {
            "main": ChannelRole::Main.dirac_pre_ringing_window_ms(),
            "support": ChannelRole::Support.dirac_pre_ringing_window_ms(),
            "sub": ChannelRole::Sub.dirac_pre_ringing_window_ms(),
        },
        "applied_design_role": applied_design_role,
        "applied_pre_ringing_window_ms": applied_window_ms,
        "applied_design_roles_by_hf_lane": applied_design_roles_by_hf_lane,
        "applied_pre_ringing_window_ms_by_hf_lane": applied_pre_ringing_window_ms_by_hf_lane,
        "group_role_mapping": group_role_mapping,
        "group_role_mapping_note": group_role_mapping_note,
        "solver_pre_ringing_threshold_db": outcome.gate.pre_ringing_threshold_db,
        "worst_pre_peak_db": outcome.gate.worst_pre_peak_db,
        "worst_pre_energy_db": outcome.gate.worst_pre_energy_db,
        "worst_pre_margin_db": outcome.gate.worst_pre_margin_db,
        "met_gate": outcome.gate.met_gate,
        "gate_is_internal_only": true,
        "dirac_qualified": false,
        "applies_to": dirac_applies_to,
        "windows_are_time_windows_not_latency_presets": true,
        "interpretation": dirac_baseline_interpretation,
    });
    // ---- 全测点声学时域风险（单点=1 测点；多点含 validation/holdout，仅 post-hoc 披露，不参与优化/排序/门控） ----
    let position_acoustic_risk = {
        match outcome.filter_package.as_ref() {
            Some(pkg) => {
                let all_positions: Vec<MeasuredPositionIrs> = position_report_inputs
                    .iter()
                    .map(|input| MeasuredPositionIrs {
                        name: input.position_id.clone(),
                        weight: input.weight,
                        sample_rate_hz: f64::from(request.sample_rate_hz),
                        speaker_ir: input.speaker_ir.clone(),
                    })
                    .collect();
                let computed = plant_from_measured_irs(&pkg.config, &all_positions, n_hf_speakers)
                    .and_then(|all_plants| {
                        let mut options = AcousticReferenceCheckOptions::for_config(&pkg.config);
                        let mut windows: Vec<usize> = outcome
                            .gate
                            .lane_gates
                            .iter()
                            .map(|lane| {
                                let ms = match lane.role.as_str() {
                                    "support" => 5.0,
                                    "sub" => 15.0,
                                    _ => 2.0,
                                };
                                ((ms / 1000.0 * pkg.config.fs).round() as usize).max(1)
                            })
                            .collect();
                        while windows.len() < all_plants.n_inputs {
                            windows
                                .push((((15.0 / 1000.0) * pkg.config.fs).round() as usize).max(1));
                        }
                        options.channel_pre_window_samples = windows;
                        let mut labels: Vec<String> = outcome
                            .gate
                            .lane_gates
                            .iter()
                            .map(|lane| lane.role.clone())
                            .collect();
                        while labels.len() < all_plants.n_inputs {
                            labels.push("sub".to_string());
                        }
                        options.channel_role_labels = labels;
                        verify_selected_plan_acoustic_positions_for_risk(
                            &all_plants,
                            &pkg.config,
                            &pkg.crossover,
                            &pkg.lf,
                            &pkg.hf,
                            &options,
                        )
                    });
                match computed {
                    Ok(reports) => {
                        let worst = worst_acoustic_risk(&reports);
                        let worst_position_id = |position: usize| {
                            position_report_inputs
                                .get(position)
                                .map(|m| json!(m.position_id))
                                .unwrap_or(Value::Null)
                        };
                        let design_indices: Vec<usize> = reports
                            .iter()
                            .enumerate()
                            .filter(|(index, _)| {
                                position_report_inputs.get(*index).is_some_and(|meta| {
                                    meta.optimization_role != "validation_holdout"
                                })
                            })
                            .map(|(index, _)| index)
                            .collect();
                        let holdout_indices: Vec<usize> = reports
                            .iter()
                            .enumerate()
                            .filter(|(index, _)| {
                                position_report_inputs.get(*index).is_some_and(|meta| {
                                    meta.optimization_role == "validation_holdout"
                                })
                            })
                            .map(|(index, _)| index)
                            .collect();
                        let design_worst = subset_worst_acoustic_risk(&reports, &design_indices);
                        let holdout_worst = subset_worst_acoustic_risk(&reports, &holdout_indices);
                        let worst_summary_json = |value: Option<&AcousticRiskWorst>| -> Value {
                            match value {
                                Some(w) => json!({
                                    "worst_pre_peak_db": w.worst_pre_peak_db,
                                    "worst_pre_peak_position": w.worst_pre_peak_position,
                                    "worst_pre_peak_position_id": worst_position_id(w.worst_pre_peak_position),
                                    "worst_pre_peak_input": w.worst_pre_peak_input,
                                    "worst_pre_peak_role": w.worst_pre_peak_role,
                                    "worst_pre_energy_db": w.worst_pre_energy_db,
                                    "worst_pre_energy_position": w.worst_pre_energy_position,
                                    "worst_pre_energy_position_id": worst_position_id(w.worst_pre_energy_position),
                                    "worst_pre_energy_input": w.worst_pre_energy_input,
                                    "worst_pre_energy_role": w.worst_pre_energy_role,
                                    "limit_pre_peak_db": w.limit_pre_peak_db,
                                    "limit_pre_energy_db": w.limit_pre_energy_db,
                                    "worst_pre_peak_exceeds_internal_limit": w.worst_pre_peak_exceeds_internal_limit,
                                    "worst_pre_energy_exceeds_internal_limit": w.worst_pre_energy_exceeds_internal_limit,
                                    "worst_excess_db": w.worst_excess_db,
                                }),
                                None => Value::Null,
                            }
                        };
                        let within_internal_limit = |report: &AcousticReferenceReport| {
                            report.max_pre_peak_db <= report.limit_pre_peak_db
                                && report.max_pre_energy_db <= report.limit_pre_energy_db
                        };
                        let within_count = |indices: &[usize]| {
                            indices
                                .iter()
                                .filter(|&&index| within_internal_limit(&reports[index]))
                                .count()
                        };
                        let design_within = within_count(&design_indices);
                        let holdout_within = within_count(&holdout_indices);
                        let positions_within = design_within + holdout_within;
                        let positions: Vec<Value> = reports
                            .iter()
                            .enumerate()
                            .map(|(index, report)| {
                                let mut value = serde_json::to_value(report)
                                    .expect("serialize position acoustic risk report");
                                if let (Some(meta), Some(object)) =
                                    (position_report_inputs.get(index), value.as_object_mut())
                                {
                                    object
                                        .insert("position_id".to_string(), json!(meta.position_id));
                                    object.insert("label".to_string(), json!(meta.label));
                                    object.insert(
                                        "optimization_role".to_string(),
                                        json!(meta.optimization_role),
                                    );
                                    object.insert("weight".to_string(), json!(meta.weight));
                                    object.insert(
                                        "within_internal_limit".to_string(),
                                        json!(within_internal_limit(report)),
                                    );
                                }
                                value
                            })
                            .collect();
                        json!({
                            "scope": "all_measurement_positions",
                            "position_mode": position_mode,
                            "disclosure": POSITION_ACOUSTIC_RISK_DISCLOSURE,
                            "position_count": reports.len(),
                            "worst_excess_db": worst.as_ref().map(|w| w.worst_excess_db),
                            "positions_within_internal_limit": positions_within,
                            "positions_exceeding_internal_limit": reports.len() - positions_within,
                            "design_within_internal_limit_position_count": design_within,
                            "design_exceeding_internal_limit_position_count": design_indices.len() - design_within,
                            "holdout_within_internal_limit_position_count": holdout_within,
                            "holdout_exceeding_internal_limit_position_count": holdout_indices.len() - holdout_within,
                            "worst_pre_peak_db": worst.as_ref().map(|w| w.worst_pre_peak_db),
                            "worst_pre_peak_position_id": worst.as_ref().map(|w| worst_position_id(w.worst_pre_peak_position)),
                            "worst_pre_peak_input": worst.as_ref().map(|w| w.worst_pre_peak_input),
                            "worst_pre_peak_role": worst.as_ref().map(|w| w.worst_pre_peak_role.clone()),
                            "worst_pre_energy_db": worst.as_ref().map(|w| w.worst_pre_energy_db),
                            "worst_pre_energy_position_id": worst.as_ref().map(|w| worst_position_id(w.worst_pre_energy_position)),
                            "worst_pre_energy_input": worst.as_ref().map(|w| w.worst_pre_energy_input),
                            "worst_pre_energy_role": worst.as_ref().map(|w| w.worst_pre_energy_role.clone()),
                            "limit_pre_peak_db": worst.as_ref().map(|w| w.limit_pre_peak_db),
                            "limit_pre_energy_db": worst.as_ref().map(|w| w.limit_pre_energy_db),
                            "worst_pre_peak_exceeds_internal_limit": worst.as_ref().map(|w| w.worst_pre_peak_exceeds_internal_limit),
                            "worst_pre_energy_exceeds_internal_limit": worst.as_ref().map(|w| w.worst_pre_energy_exceeds_internal_limit),
                            "design_worst_position_count": design_indices.len(),
                            "design_worst": worst_summary_json(design_worst.as_ref()),
                            "holdout_worst_position_count": holdout_indices.len(),
                            "holdout_worst": worst_summary_json(holdout_worst.as_ref()),
                            "limits_are_internal_only": true,
                            "positions": positions,
                        })
                    }
                    Err(error) => json!({
                        "scope": "all_measurement_positions",
                        "position_mode": position_mode,
                        "disclosure": POSITION_ACOUSTIC_RISK_DISCLOSURE,
                        "position_count": 0,
                        "positions": [],
                        "error": format!("{error:#}"),
                    }),
                }
            }
            None => Value::Null,
        }
    };
    let design = json!({
        "mode": "budget_hybrid",
        "status": status_label,
        "met_gate": outcome.met_gate,
        "lf_mimo_enabled": outcome.lf_mimo_enabled,
        "best_effort": outcome.best_effort,
        "hf_refine_iterations": outcome.hf_refine_iterations,
        "hf_refine_notes": outcome
            .notes
            .iter()
            .filter(|note| note.contains("外层 HF/LF 迭代"))
            .cloned()
            .collect::<Vec<String>>(),
        "hf_lane_gain_db": hf_lane_gain_db_top,
        "lf_mimo_max_gain_db": outcome.lf_max_gain_db,
        "gain_headroom_disclosure": gain_headroom_disclosure,
        "selected_candidate": match (&outcome.selected_candidate, selected_report) {
            (Some(idx), Some(report)) => json!({"index": idx, "report": report}),
            _ => Value::Null,
        },
        "candidates": outcome.candidates,
        "budget_ledger": budget_ledger_json,
        "total_chain_latency_samples": chain_latency_samples,
        "total_chain_latency_ms": chain_latency_samples as f64 / fs * 1000.0,
        "chain_latency_source": if auto_filled {
            "host admission plan graph latency + auto-filled rt-host status latency runtime stage delays (rt_host_status_file.latency, configured not measured); not a device measurement"
        } else if runtime_stages.provided {
            "host admission plan graph latency + caller-supplied configured runtime stage delays (solve_inputs.runtime_stage_delays_ms); not a device measurement"
        } else {
            "host admission plan graph latency only; runtime stage delays NOT_WIRED (not provided and no usable rt-host status latency); not a device measurement"
        },
        "runtime_stage_delays": runtime_stage_delays_json,
        "gate": outcome.gate,
        "dirac_baseline_reference": dirac_baseline_reference,
        "target_source": target_source,
        "target_mapping": target_mapping,
        "n_hf_speakers": n_hf_speakers,
        "position_mode": position_mode,
        "position_count": position_count,
        "optimization_positions": optimization_positions,
        "validation_positions": validation_positions,
        "position_reports": position_reports,
        "position_spread": position_spread,
        "position_spread_disclosure": POSITION_SPREAD_DISCLOSURE,
        "support_fallback": {
            "modeled": false,
            "withdrawable_support_lanes_wired": false,
            "pressure_redistribution_modeled": false,
            "headroom_overload_check_modeled": false,
            "disclosure": SUPPORT_FALLBACK_DISCLOSURE,
        },
        "reference_position_id": reference_position_id,
        "reference_position_design_index": reference_design_index,
        "reference_position_definition": REFERENCE_POSITION_DEFINITION,
        "position_report_summary": {
            "source": "final FilterPackage (config/crossover/lf/hf/target) -> per-position single-position PlantSet (weight=1.0, same speaker order & n_hf_speakers) -> total_response + evaluate_system_with_lane_and_sub_targets (4 bands; HF satellite inputs per-lane group targets when provided, sub inputs per-sub-lane group targets S_j*C_LP when provided, LF satellite branch targets split per lane from their group curves, whichever lane set is missing falls back to the single system target, both empty falls back to evaluate_system); model prediction, NOT measured, NOT Dirac qualification",
            "worst_case_band": "Full 25-16k (matched by band name prefix Full)",
            "worst_case_definition": "max over positions of metrics[band=Full 25-16k].rms_complex_err_db; null when no finite value",
            "design_positions_reported": design_positions_reported,
            "holdout_positions_reported": holdout_positions_reported,
            "evaluation_errors": position_report_errors,
        },
        "holdout_full_rms_complex_err_db": holdout_full_rms_complex_err_db,
        "design_full_rms_complex_err_db": design_full_rms_complex_err_db,
        "holdout_risk": holdout_risk,
        "multipoint_compromise": outcome.multipoint_compromise,
        "multipoint_compromise_disclosure": MULTIPOINT_COMPROMISE_DISCLOSURE,
        "multipoint_acoustic_risk": outcome.multipoint_acoustic_risk,
        "multipoint_acoustic_risk_worst": outcome.multipoint_acoustic_risk_worst,
        "multipoint_acoustic_risk_disclosure": MULTIPOINT_ACOUSTIC_RISK_DISCLOSURE,
        "position_acoustic_risk": position_acoustic_risk,
        "channel_mapping_assumption": mapping_assumption,
        "subwoofer_dac": subwoofer_dac,
        "subwoofer_dacs": subwoofers,
        "subwoofer_count": subwoofer_count,
        "subwoofer_source": subwoofer_source,
        "dac_routes": ordered_channels,
        "input_channels": n_speakers,
        "fold_src": (0..n_speakers).collect::<Vec<usize>>(),
        "other_stages_delay_ms": reserved_other_ms,
        "other_stages_delay_ms_requested": request.other_stages_delay_ms,
        "other_stages_source": if runtime_stages.provided {
            "plan host admission latency verified via LatencyBreakdown (modeled four sections + measured whole-graph impulse excess); reserved other_stages = requested + configured runtime stages + deficit feedback; runtime stages included from solve_inputs.runtime_stage_delays_ms (configured, not measured)"
        } else {
            "plan host admission latency verified via LatencyBreakdown (modeled four sections + measured whole-graph impulse excess); reserved other_stages = requested + deficit feedback; runtime ASRC/jitter/device buffers NOT_WIRED"
        },
        "plan_host_latency_samples": host_latency_samples,
        "plan_host_latency_ms": host_latency_samples as f64 / fs * 1000.0,
        "plan_host_latency_source": "khaen_host::admission::admit on exported ABI v3 plan via khaen_core::latency LatencyBreakdown; not a device measurement",
        "plan_latency_breakdown": plan_latency_breakdown,
        "plan_latency_ledger": plan_latency_ledger,
        "chain_latency_ledger": chain_latency_ledger,
        "fallback_attempted": fallback_attempted,
        "fallback_notes": fallback_notes,
        "system_metrics": outcome.system_metrics,
        "plan_sha256": sha256,
        "plan_graph_id": graph_id,
        "disclosure": disclosure,
    });
    Ok(BudgetHybridOutcome {
        compiled: CompiledPlan {
            plan,
            bytes,
            sha256,
            graph_id,
        },
        design,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        hf_lanes_exceeding_solver_cap, holdout_risk_json, HOLDOUT_RISK_ELEVATED_MAX_DB,
        HOLDOUT_RISK_LOW_MAX_DB,
    };

    #[test]
    fn hf_over_cap_lanes_include_invalid_scales_and_cap_boundary() {
        let cap_db = 18.0;
        let cap_linear = 10f64.powf(cap_db / 20.0);
        let scales = [
            1.0,
            cap_linear,
            cap_linear * 1.001,
            0.0,
            -1.0,
            f64::NAN,
            f64::INFINITY,
        ];
        assert_eq!(
            hf_lanes_exceeding_solver_cap(&scales, cap_db),
            vec![2, 3, 4, 5, 6],
            "越界 lane 列表必须包含超 cap、0、负、NaN 与 Inf，cap 边界本身不越界"
        );
        assert_eq!(
            hf_lanes_exceeding_solver_cap(&[0.5, 1.0], cap_db),
            Vec::<usize>::new()
        );
        assert_eq!(
            hf_lanes_exceeding_solver_cap(&[], cap_db),
            Vec::<usize>::new()
        );
    }

    #[test]
    fn holdout_risk_classifies_delta_and_missing_values() {
        let low = holdout_risk_json(Some(2.0), Some(2.2));
        assert_eq!(low["evaluated"], serde_json::json!(true));
        assert!((low["delta_db"].as_f64().expect("delta") - 0.2).abs() < 1e-12);
        assert_eq!(low["level"], serde_json::json!("low"));
        assert_eq!(
            low["thresholds_db"]["low_max"],
            serde_json::json!(HOLDOUT_RISK_LOW_MAX_DB)
        );
        assert_eq!(
            low["thresholds_db"]["elevated_max"],
            serde_json::json!(HOLDOUT_RISK_ELEVATED_MAX_DB)
        );

        let edge_low = holdout_risk_json(Some(2.0), Some(2.5));
        assert_eq!(edge_low["level"], serde_json::json!("low"));
        let elevated = holdout_risk_json(Some(2.0), Some(3.0));
        assert_eq!(elevated["level"], serde_json::json!("elevated"));
        let edge_elevated = holdout_risk_json(Some(2.0), Some(3.5));
        assert_eq!(edge_elevated["level"], serde_json::json!("elevated"));
        let high = holdout_risk_json(Some(2.0), Some(4.0));
        assert_eq!(high["level"], serde_json::json!("high"));
        let improved = holdout_risk_json(Some(2.0), Some(1.0));
        assert_eq!(improved["level"], serde_json::json!("low"));
        assert!((improved["delta_db"].as_f64().expect("delta") + 1.0).abs() < 1e-12);
    }

    #[test]
    fn holdout_risk_does_not_invent_levels_when_missing_or_non_finite() {
        let single_point = holdout_risk_json(Some(2.9), None);
        assert_eq!(single_point["evaluated"], serde_json::json!(false));
        assert!(single_point["delta_db"].is_null());
        assert!(single_point["level"].is_null());
        assert!(single_point["reason"]
            .as_str()
            .expect("reason")
            .contains("no validation holdout"));

        let no_design = holdout_risk_json(None, Some(3.0));
        assert_eq!(no_design["evaluated"], serde_json::json!(false));
        assert!(no_design["level"].is_null());

        let non_finite = holdout_risk_json(Some(2.0), Some(f64::NAN));
        assert_eq!(non_finite["evaluated"], serde_json::json!(false));
        assert!(non_finite["level"].is_null());
        assert!(non_finite["reason"]
            .as_str()
            .expect("reason")
            .contains("non-finite"));
    }
}
