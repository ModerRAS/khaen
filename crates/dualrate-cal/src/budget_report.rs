//! 预算模式结果的可序列化诊断视图（不改变求解结果，也不把内部阈值宣称为 Dirac 合格）。
//!
//! 预算求解既含被淘汰候选，也含选中 lane 的预测幅度/相位残差和前振铃。这里把这些已算出的
//! 字段整理成稳定的 JSON 值，供 demo/API 作为结果证据输出；不会重做测量、推断真实房间效果
//! 或伪造未计算的声压/群延迟统计。群延迟估计明确来自预测相位残差的解卷绕差分。

use anyhow::{bail, Result};
use serde_json::{json, Value};

use khaen_designer::mixed_phase::{MixedPhaseDesign, PredictedPoint};
use khaen_designer::mixed_phase_budget::{
    CommonDelayCandidate, CommonDelayLaneCandidate, SupportFallbackCandidate,
};

use crate::hf_mixed_phase::HfMixedPhaseResult;

/// 报告 schema；变更字段含义时升版本。
pub const HF_BUDGET_REPORT_SCHEMA: &str = "khaen-hf-budget-report/v1";
/// 支援退出报告的固定限制说明：只退出不可行支援并重选共同 D，不做压力重分配/过载核查。
pub const SUPPORT_FALLBACK_LIMITATIONS: &str = "support_fallback 只做“退出不可行支援 lane 并重选共同 D_sys”：保留的 Required(Main/Sub) 与支援 lane 都须通过各自设计可行性与内部前振铃门；退出支援 lane 的 HF FIR 由上层写成全零安全占位（不是静音策略/声压重分配方案）。当前模型未做支援压力向其余音箱的重分配，也未做新增声压/驱动余量/过载核查；feasible=true 仅表示保留 lane 的现有设计可行，不代表满支援容量或声压余量已满足；剩余支援承载不足时返回 feasible=false（不伪造成功）。";

/// 从 HF 混合相位结果整理预算诊断；固定档位/未启用预算时返回 Ok(None)。
pub fn hf_budget_report(result: &HfMixedPhaseResult) -> Result<Option<Value>> {
    match (&result.budget, &result.support_fallback) {
        (Some(_), Some(_)) => bail!("结果不能同时包含共同 D 与支援退出预算解"),
        (None, None) => Ok(None),
        (Some(solution), None) => Ok(Some(json!({
            "schema": HF_BUDGET_REPORT_SCHEMA,
            "mode": "common_delay",
            "budget": {
                "total_delay_ms": solution.total_delay_budget_ms,
                "total_budget_samples": solution.total_budget_samples,
                "other_stages_samples": solution.other_stages_samples,
                "available_for_fir_samples": solution.available_for_fir_samples,
            },
            "feasible": solution.feasible,
            "selected": common_candidate_report(&solution.selected),
            "candidates": solution.candidates.iter().map(common_candidate_summary).collect::<Vec<_>>(),
        }))),
        (None, Some(solution)) => Ok(Some(json!({
            "schema": HF_BUDGET_REPORT_SCHEMA,
            "mode": "support_fallback",
            "budget": {
                "total_delay_ms": solution.total_delay_budget_ms,
                "total_budget_samples": solution.total_budget_samples,
                "other_stages_samples": solution.other_stages_samples,
                "available_for_fir_samples": solution.available_for_fir_samples,
            },
            "feasible": solution.feasible,
            "full_support_capacity_met": solution.selected.retained_support_count
                == solution.selected.total_support_count,
            "residual_support_shortfall": solution
                .selected
                .total_support_count
                .saturating_sub(solution.selected.retained_support_count),
            "pressure_redistribution_modeled": false,
            "headroom_overload_check_modeled": false,
            "support_fallback_limitations": SUPPORT_FALLBACK_LIMITATIONS,
            "selected": fallback_candidate_report(&solution.selected),
            "candidates": solution.candidates.iter().map(fallback_candidate_summary).collect::<Vec<_>>(),
        }))),
    }
}

fn common_candidate_report(candidate: &CommonDelayCandidate) -> Value {
    json!({
        "system_target_delay_samples": candidate.system_target_delay_samples,
        "actual_total_delay_ms": candidate.actual_total_delay_ms,
        "feasible": candidate.feasible,
        "worst_lane_score": candidate.worst_lane_score,
        "score_sum": candidate.score_sum,
        "lanes": candidate.lanes.iter().map(lane_report).collect::<Vec<_>>(),
    })
}

fn common_candidate_summary(candidate: &CommonDelayCandidate) -> Value {
    json!({
        "system_target_delay_samples": candidate.system_target_delay_samples,
        "actual_total_delay_ms": candidate.actual_total_delay_ms,
        "feasible": candidate.feasible,
        "worst_lane_score": candidate.worst_lane_score,
        "score_sum": candidate.score_sum,
        "lanes": candidate.lanes.iter().map(lane_summary).collect::<Vec<_>>(),
    })
}

fn fallback_candidate_report(candidate: &SupportFallbackCandidate) -> Value {
    json!({
        "system_target_delay_samples": candidate.system_target_delay_samples,
        "actual_total_delay_ms": candidate.actual_total_delay_ms,
        "feasible": candidate.feasible,
        "worst_lane_score": candidate.worst_lane_score,
        "score_sum": candidate.score_sum,
        "required_lane_failures": candidate.required_lane_failures,
        "retained_support_count": candidate.retained_support_count,
        "total_support_count": candidate.total_support_count,
        "residual_support_shortfall": candidate
            .total_support_count
            .saturating_sub(candidate.retained_support_count),
        "full_support_capacity_met": candidate.retained_support_count
            == candidate.total_support_count,
        "pressure_redistribution_modeled": false,
        "headroom_overload_check_modeled": false,
        "support_retention_fraction": candidate.support_retention_fraction,
        "lanes": candidate.lanes.iter().map(lane_report).collect::<Vec<_>>(),
        "withdrawn_supports": candidate.withdrawn_supports.iter().map(|w| json!({
            "lane": w.lane,
            "role": format!("{:?}", w.role),
            "reason": w.reason,
        })).collect::<Vec<_>>(),
    })
}

fn fallback_candidate_summary(candidate: &SupportFallbackCandidate) -> Value {
    json!({
        "system_target_delay_samples": candidate.system_target_delay_samples,
        "actual_total_delay_ms": candidate.actual_total_delay_ms,
        "feasible": candidate.feasible,
        "worst_lane_score": candidate.worst_lane_score,
        "score_sum": candidate.score_sum,
        "required_lane_failures": candidate.required_lane_failures,
        "retained_support_count": candidate.retained_support_count,
        "total_support_count": candidate.total_support_count,
        "residual_support_shortfall": candidate
            .total_support_count
            .saturating_sub(candidate.retained_support_count),
        "full_support_capacity_met": candidate.retained_support_count
            == candidate.total_support_count,
        "pressure_redistribution_modeled": false,
        "headroom_overload_check_modeled": false,
        "support_retention_fraction": candidate.support_retention_fraction,
        "lanes": candidate.lanes.iter().map(lane_summary).collect::<Vec<_>>(),
        "withdrawn_lanes": candidate.withdrawn_supports.iter().map(|w| w.lane).collect::<Vec<_>>(),
    })
}

fn lane_summary(lane: &CommonDelayLaneCandidate) -> Value {
    json!({
        "lane": lane.lane,
        "taps": lane.taps,
        "fir_delay_samples": lane.fir_delay_samples,
        "phase_budget_fraction": lane.phase_budget_fraction,
        "feasible": lane.feasible,
        "score": lane.score,
        "pre_ringing_passed": lane.pre_ringing.passed,
        "outside_window_peak_db": lane.pre_ringing.outside_window_peak_db,
        "earliest_significant_ms": lane.pre_ringing.earliest_significant_ms,
    })
}

fn lane_report(lane: &CommonDelayLaneCandidate) -> Value {
    let d = &lane.design;
    let ringing = &lane.pre_ringing;
    json!({
        "lane": lane.lane,
        "taps": lane.taps,
        "fir_delay_samples": lane.fir_delay_samples,
        "phase_budget_fraction": lane.phase_budget_fraction,
        "feasible": lane.feasible,
        "score": lane.score,
        "quality_gates": {
            "accepted": d.accepted,
            "passed": d.passed,
            "failures": d.failures,
            "max_mag_error_db": d.max_mag_error_db,
            "max_phase_error_deg": d.max_phase_error_deg,
            "rms_error_db": d.rms_error_db,
        },
        "pre_ringing": {
            "window_ms": ringing.window_ms,
            "threshold_db": ringing.threshold_db,
            "peak_index": ringing.peak_index,
            "outside_window_peak_db": ringing.outside_window_peak_db,
            "outside_window_energy_db": ringing.outside_window_energy_db,
            "earliest_significant_ms": ringing.earliest_significant_ms,
            "passed": ringing.passed,
        },
        "predicted": {
            "band_mag_rms_db": d.predicted.band_mag_rms_db,
            "band_mag_max_abs_db": d.predicted.band_mag_max_abs_db,
            "band_phase_rms_deg": d.predicted.band_phase_rms_deg,
            "band_phase_max_abs_deg": d.predicted.band_phase_max_abs_deg,
            "points": d.predicted.points,
            "estimated_group_delay": predicted_group_delay(d),
        },
        "phase_policy": d.budget.as_ref().map(|b| json!({
            "frac_hi": b.frac_hi,
            "frac_lo": b.frac_lo,
            "budget_hi_samples": b.budget_hi_samples,
            "budget_lo_samples": b.budget_lo_samples,
            "clamped_points": b.clamped_points,
            "max_uncorrected_gd_samples": b.max_uncorrected_gd_samples,
            "min_fir_gd_samples": b.min_fir_gd_samples,
        })),
    })
}

/// 由“输出相对目标 -ωD 的预测相位残差”估计校正后带内群延迟。
/// 这是预测模型量，不是实测；使用解卷绕相位的一阶差分，仅供诊断，不进入可行性决策。
fn predicted_group_delay(design: &MixedPhaseDesign) -> Option<Value> {
    estimated_group_delay_from_rows(
        &design.predicted.rows,
        design.spec.delay_samples,
        design.spec.fs,
    )
}

fn estimated_group_delay_from_rows(
    rows: &[PredictedPoint],
    target_delay_samples: u32,
    fs: f64,
) -> Option<Value> {
    if rows.len() < 2 || !fs.is_finite() || fs <= 0.0 {
        return None;
    }
    if rows.iter().any(|r| {
        !r.freq_hz.is_finite() || !r.phase_err_deg.is_finite() || !r.mag_err_db.is_finite()
    }) {
        return None;
    }
    let tau = std::f64::consts::TAU;
    let mut unwrapped = Vec::with_capacity(rows.len());
    let mut previous_raw = 0.0f64;
    let mut previous_unwrapped = 0.0f64;
    for (i, row) in rows.iter().enumerate() {
        let raw = row.phase_err_deg.to_radians();
        if i == 0 {
            // 第一点可能已有非零相位残差：解卷绕从它的原始相位起算，不能从 0 起算。
            previous_unwrapped = raw;
            unwrapped.push(raw);
        } else {
            let delta =
                (raw - previous_raw + std::f64::consts::PI).rem_euclid(tau) - std::f64::consts::PI;
            previous_unwrapped += delta;
            unwrapped.push(previous_unwrapped);
        }
        previous_raw = raw;
    }
    let mut delays = Vec::with_capacity(rows.len());
    for i in 0..rows.len() {
        let slope = if i == 0 {
            let df = rows[1].freq_hz - rows[0].freq_hz;
            if df <= 0.0 {
                return None;
            }
            (unwrapped[1] - unwrapped[0]) / df
        } else if i + 1 == rows.len() {
            let df = rows[i].freq_hz - rows[i - 1].freq_hz;
            if df <= 0.0 {
                return None;
            }
            (unwrapped[i] - unwrapped[i - 1]) / df
        } else {
            let df = rows[i + 1].freq_hz - rows[i - 1].freq_hz;
            if df <= 0.0 {
                return None;
            }
            (unwrapped[i + 1] - unwrapped[i - 1]) / df
        };
        let gd = target_delay_samples as f64 - slope * fs / tau;
        if !gd.is_finite() {
            return None;
        }
        delays.push(gd);
    }
    let min = delays.iter().copied().fold(f64::INFINITY, f64::min);
    let max = delays.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let mean = delays.iter().sum::<f64>() / delays.len() as f64;
    let to_ms = |samples: f64| samples / fs * 1000.0;
    Some(json!({
        "estimate_kind": "unwrapped_predicted_phase_finite_difference",
        "model_only": true,
        "min_samples": min,
        "max_samples": max,
        "mean_samples": mean,
        "min_ms": to_ms(min),
        "max_ms": to_ms(max),
        "mean_ms": to_ms(mean),
        "band_first_hz": rows[0].freq_hz,
        "band_last_hz": rows[rows.len() - 1].freq_hz,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimated_group_delay_recovers_positive_delay_from_phase_residual() {
        let fs = 48_000.0;
        let target = 960u32;
        let extra = 5.0f64;
        let rows: Vec<PredictedPoint> = [300.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0]
            .into_iter()
            .map(|freq_hz| PredictedPoint {
                freq_hz,
                mag_err_db: 0.0,
                // 输出比目标再晚 extra samples：相对 -ωD 的残差为 -ω·extra，按 ±180° 归一。
                phase_err_deg: {
                    let raw = -360.0 * freq_hz / fs * extra;
                    (raw + 180.0).rem_euclid(360.0) - 180.0
                },
            })
            .collect();
        let report = estimated_group_delay_from_rows(&rows, target, fs)
            .expect("linear phase residual must yield a group-delay estimate");
        assert_eq!(report["model_only"], true);
        assert_eq!(
            report["estimate_kind"],
            "unwrapped_predicted_phase_finite_difference"
        );
        for key in ["min_samples", "max_samples", "mean_samples"] {
            let got = report[key].as_f64().unwrap();
            assert!(
                (got - (target as f64 + extra)).abs() < 1e-8,
                "{key}={got} must recover {target}+{extra} samples"
            );
        }
        assert!((report["max_ms"].as_f64().unwrap() - 965.0 / 48.0).abs() < 1e-12);
        assert_eq!(report["band_first_hz"], 300.0);
        assert_eq!(report["band_last_hz"], 8000.0);
    }

    #[test]
    fn estimated_group_delay_is_absent_for_degenerate_rows() {
        let fs = 48_000.0;
        assert!(estimated_group_delay_from_rows(&[], 960, fs).is_none());
        let one = [PredictedPoint {
            freq_hz: 500.0,
            mag_err_db: 0.0,
            phase_err_deg: 0.0,
        }];
        assert!(estimated_group_delay_from_rows(&one, 960, fs).is_none());
        let duplicate = [
            PredictedPoint {
                freq_hz: 500.0,
                mag_err_db: 0.0,
                phase_err_deg: 0.0,
            },
            PredictedPoint {
                freq_hz: 500.0,
                mag_err_db: 0.0,
                phase_err_deg: 0.0,
            },
        ];
        assert!(estimated_group_delay_from_rows(&duplicate, 960, fs).is_none());
        let nonfinite = [
            PredictedPoint {
                freq_hz: 500.0,
                mag_err_db: 0.0,
                phase_err_deg: f64::NAN,
            },
            PredictedPoint {
                freq_hz: 1000.0,
                mag_err_db: 0.0,
                phase_err_deg: 0.0,
            },
        ];
        assert!(estimated_group_delay_from_rows(&nonfinite, 960, fs).is_none());
    }
}
