//! 单点可控延迟混合相位 FIR 预算设计接线。
//!
//! 把 daemon 的单测点逐声道 f32 冲激响应整理为 `khaen-dualrate-cal` 的预算设计输入，
//! 调用 `design_single_point_budget` 产出 ABI v3 方案字节与结构化诊断。
//! 延迟账本只包含：用户总延迟预算、调用方给出（当前为 0）的其他阶段延迟、
//! 以及库内已计入的 LR4 分频 / 矩阵 / 重采样阶段；**不是设备实测**。
//! 内部质量门未过时返回 best-effort 方案并透传 `met_gate=false`（D-62）。

use std::collections::BTreeMap;

use serde_json::{json, Value};

use khaen_calibration::job::sha256_hex;
use khaen_calibration::plan_compile::CompiledPlan;
use khaen_core::plan::Plan;
use khaen_designer::mixed_phase_budget::ChannelRole;
use khaen_dualrate_cal::crossover::Crossover;
use khaen_dualrate_cal::export::PlanExportOptions;
use khaen_dualrate_cal::measured_plant::{plant_from_measured_irs, MeasuredPositionIrs};
use khaen_dualrate_cal::model::{DualRateConfig, TargetCurve, Weights};
use khaen_dualrate_cal::single_point_budget::design_single_point_budget;
use khaen_dualrate_cal::single_point_budget::{
    default_candidates, SinglePointBudgetRequest, SinglePointCandidate, SinglePointStatus,
};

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

/// 一次预算混合相位设计请求（daemon 侧整理后的输入）。
pub(crate) struct BudgetHybridRequest<'a> {
    pub sample_rate_hz: u32,
    pub block_size: u32,
    pub plan_channels: u16,
    pub total_latency_budget_ms: f64,
    /// 其他数字阶段延迟账本（当前固定 0.0，来源在 design 诊断里披露）。
    pub other_stages_delay_ms: f64,
    /// 每声道原始 f32 冲激响应（键=实测 DAC 通道号）。
    pub irs_f32: &'a BTreeMap<u16, Vec<f32>>,
    /// 项目目标曲线控制点 (Hz, dB)；None/不足 2 点时退回显式平坦默认。
    pub target_points: Option<&'a [(f64, f64)]>,
    /// 目标控制点来源标签（写进诊断）。
    pub target_source_label: &'a str,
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
    let mut channels: Vec<u16> = request.irs_f32.keys().copied().collect();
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
        let ir = &request.irs_f32[&ch];
        if ir.is_empty() {
            return Err(invalid("irs", format!("通道 {ch} 的冲激响应为空")));
        }
        if ir.iter().any(|v| !v.is_finite()) {
            return Err(invalid("irs", format!("通道 {ch} 的冲激响应含非有限值")));
        }
    }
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
    let n_speakers = channels.len();
    // 单测点逐扬声器顺序 = 实测通道升序；低音炮排在最后（n_hf = n - 1）。
    let n_hf_speakers = if n_speakers > 1 { n_speakers - 1 } else { 1 };
    let speaker_ir: Vec<Vec<f64>> = channels
        .iter()
        .map(|ch| {
            request.irs_f32[ch]
                .iter()
                .map(|&v| f64::from(v))
                .collect::<Vec<f64>>()
        })
        .collect();
    let position = MeasuredPositionIrs {
        name: "single-point".to_string(),
        weight: 1.0,
        sample_rate_hz: f64::from(request.sample_rate_hz),
        speaker_ir,
    };
    let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
    let plants = plant_from_measured_irs(&cfg, std::slice::from_ref(&position), n_hf_speakers)
        .map_err(|e| invalid("irs", format!("整理 plant 失败：{e}")))?;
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
    let weights = Weights::default_for(&cfg);
    let plan_options = PlanExportOptions {
        block_size: request.block_size,
        dac_channels: request.plan_channels,
        dac_routes: channels.clone(),
        main_taps: None,
        input_channels: u16::try_from(n_speakers)
            .map_err(|_| invalid("irs", format!("扬声器数 {n_speakers} 超出 u16")))?,
        fold_src: (0..u16::try_from(n_speakers).unwrap_or(0)).collect(),
    };
    let mapping_assumption = format!(
        "speaker_order=sorted(measured dac channels){channels:?}; sub=last; n_hf_speakers={n_hf_speakers}; dac_routes=channels; input_channels={n_speakers}; fold_src=0..{n_speakers}"
    );
    let base_request = |candidates: Vec<SinglePointCandidate>| SinglePointBudgetRequest {
        total_latency_budget_ms: request.total_latency_budget_ms,
        other_stages_delay_ms: request.other_stages_delay_ms,
        candidates,
        pre_ringing_threshold_db: -40.0,
        joint_rounds: None,
        plan_options: plan_options.clone(),
    };
    let mut fallback_attempted = false;
    let mut fallback_notes: Vec<String> = Vec::new();
    let outcome = design_single_point_budget(
        &plants,
        &cfg,
        &xover,
        &target,
        &weights,
        &base_request(default_candidates()),
    )
    .map_err(|e| invalid("budget_design", format!("默认候选设计失败：{e}")))?;
    let mut outcome = outcome;
    if outcome.status == SinglePointStatus::BudgetInsufficient {
        fallback_attempted = true;
        fallback_notes.push(format!(
            "默认候选预算不足（最小所需总延迟 {:?} ms / {:?} samples），尝试更小 taps 网格 [1024,512,256]",
            outcome.budget.minimum_required_total_delay_ms,
            outcome.budget.minimum_required_total_delay_samples
        ));
        match design_single_point_budget(
            &plants,
            &cfg,
            &xover,
            &target,
            &weights,
            &base_request(smaller_tap_candidates()),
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
                outcome = retry;
            }
            Err(e) => {
                fallback_notes.push(format!("小 taps 回退网格设计调用失败：{e}"));
            }
        }
    }
    if outcome.status == SinglePointStatus::BudgetInsufficient {
        return Err(BudgetHybridError::BudgetInsufficient {
            message: fallback_notes.join("；"),
            minimum_required_total_delay_ms: outcome.budget.minimum_required_total_delay_ms,
            minimum_required_total_delay_samples: outcome
                .budget
                .minimum_required_total_delay_samples,
            available_for_fir_samples: outcome.budget.available_for_fir_samples,
        });
    }
    let bytes = outcome.plan_bytes.clone().ok_or_else(|| {
        invalid(
            "plan_bytes",
            "预算设计返回非 BudgetInsufficient 但没有方案字节".to_string(),
        )
    })?;
    let plan = Plan::decode(&bytes)
        .map_err(|e| invalid("plan_bytes", format!("预算设计产出的方案字节无法解码：{e}")))?;
    let sha256 = sha256_hex(&bytes);
    let graph_id = plan.graph_id_hex();
    let selected_report = outcome
        .selected_candidate
        .and_then(|idx| outcome.candidates.get(idx));
    let status_label = match outcome.status {
        SinglePointStatus::MetGate => "met_gate",
        SinglePointStatus::BestEffortGateFailed => "best_effort_gate_failed",
        SinglePointStatus::BudgetInsufficient => "budget_insufficient",
    };
    let disclosure = vec![
        "延迟账本为显式预算预测，不是设备实测".to_string(),
        "other_stages_delay_ms=0：ABI v3 dualrate 导出已含 crossover+matrix(2S)+resampler；外部 host 阶段账本 NOT_WIRED（暂记 0）".to_string(),
        format!("通道映射假设：{mapping_assumption}"),
        format!(
            "目标曲线为全频单一目标（来源：{target_source}）；项目按组目标未逐组映射，属于已知局限"
        ),
        if outcome.met_gate {
            "内部质量门通过（仅内部指标，不等同 Dirac 合格结论）".to_string()
        } else {
            "内部质量门未过：best-effort 交付，未达标项见 gate.failed_reasons / failed_lanes".to_string()
        },
    ];
    let design = json!({
        "mode": "budget_hybrid",
        "status": status_label,
        "met_gate": outcome.met_gate,
        "best_effort": outcome.best_effort,
        "selected_candidate": match (&outcome.selected_candidate, selected_report) {
            (Some(idx), Some(report)) => json!({"index": idx, "report": report}),
            _ => Value::Null,
        },
        "candidates": outcome.candidates,
        "budget_ledger": outcome.budget,
        "gate": outcome.gate,
        "target_source": target_source,
        "n_hf_speakers": n_hf_speakers,
        "channel_mapping_assumption": mapping_assumption,
        "dac_routes": channels,
        "input_channels": n_speakers,
        "fold_src": (0..n_speakers).collect::<Vec<usize>>(),
        "other_stages_delay_ms": request.other_stages_delay_ms,
        "other_stages_source": "external host stages ledger NOT_WIRED; built-in crossover/matrix/resampler included by khaen-dualrate-cal",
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
