//! 导出 ABI v3 `Plan` 的真实 `PlanGraph` 电信号延迟核对。
//!
//! 这里刻意**不乘 plant/麦克风 IR**：数字预算只能统计 host 处理图的电输出到达，
//! 不能把现实声传播与房间到达混入。报告分别给出图自身估算延迟与逐输入/逐输出
//! 实测电峰；二者不一致时明确标记，供导出/准入审计使用。
//! 边界：固定有限帧单位脉冲核对，不是长时间稳态测试，也不判断声学/Dirac 质量。
use std::fmt;

use khaen_core::plan::Plan;
use serde::Serialize;

use crate::admission::{admit, AdmissionLimits};
use crate::engine::{EngineConfig, Processor};
use crate::graph::{KernelChoice, PlanGraph};

/// 电信号延迟核对选项。
#[derive(Clone, Debug)]
pub struct ElectricalLatencyOptions {
    /// 每个输入测试的单位脉冲帧数；必须覆盖滤波器尾长。
    pub impulse_frames: usize,
    /// 输出峰值/尾部活动阈值（浮点线性幅度）。
    pub magnitude_floor: f32,
    /// 可选总电延迟预算（plan.sample_rate 样本）；超过则记入 violations。
    pub max_delay_samples: Option<u64>,
}

impl Default for ElectricalLatencyOptions {
    fn default() -> Self {
        Self {
            impulse_frames: 32_768,
            magnitude_floor: 1e-7,
            max_delay_samples: None,
        }
    }
}

/// 单个输入在某 DAC 输出上的最大电峰。
#[derive(Clone, Debug, Serialize)]
pub struct OutputElectricalPeak {
    pub output_channel: usize,
    pub peak_index: usize,
    pub peak_abs: f32,
}

/// 单个输入扫过所有输出后的电峰；`dominant` 是单位样本脉冲下幅度最大的输出。
///
/// LF-only 输入（例如 Sub）没有近单位的 HF 直通；低速率路径经过归一化插值后，单位样本的
/// 原始电峰本来就可能只有约 1e-3 量级。不能把“没有近单位峰”单独当作丢输入异常。
#[derive(Clone, Debug, Serialize)]
pub struct InputElectricalPeaks {
    pub input_channel: usize,
    pub dominant: Option<OutputElectricalPeak>,
    pub active_outputs: Vec<OutputElectricalPeak>,
    /// 末尾保护区仍有活动能量：说明核对帧数可能不足，不得当完整响应结论。
    pub tail_active_at_end: bool,
}

/// host 图电信号延迟报告。
#[derive(Clone, Debug, Serialize)]
pub struct ElectricalLatencyReport {
    pub sample_rate: u32,
    pub input_channels: usize,
    pub output_channels: usize,
    pub impulse_frames: usize,
    pub magnitude_floor: f32,
    /// `PlanGraph::estimated_latency_samples()` 仅 matrix + post_fir 段的估算；**不是整图/全链总延迟**，
    /// 不含 content fold FIR、crossover/protection 等其它数字阶段。
    pub graph_estimated_latency_samples: u64,
    /// 准入报告的总延迟估算 `Budget.latency_samples`（crossover + matrix + post_fir + protection）。
    pub admission_latency_samples: u64,
    /// 实测所有输入/活动输出的最大峰值位置（不含 plant）。
    pub observed_max_peak_index: Option<usize>,
    /// matrix + post_fir 段估算是否覆盖实测最大电峰（仅诊断；该段不含其它阶段，通常不应拿来判整图）。
    pub matrix_post_segment_covers_observed_peaks: bool,
    /// 准入总延迟估算是否覆盖实测最大电峰；false 表示准入估算低估整图输出。
    pub admission_latency_covers_observed_peaks: bool,
    pub any_tail_active_at_end: bool,
    pub max_delay_samples: Option<u64>,
    pub passed_budget: bool,
    pub violations: Vec<String>,
    pub per_input: Vec<InputElectricalPeaks>,
}

/// 电信号延迟核对的结构/参数错误；预算/估算失败在报告 `violations` 中。
#[derive(Clone, Debug)]
pub struct ElectricalLatencyError(String);

impl ElectricalLatencyError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for ElectricalLatencyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ElectricalLatencyError {}

fn validate_options(options: &ElectricalLatencyOptions) -> Result<(), ElectricalLatencyError> {
    if options.impulse_frames == 0 {
        return Err(ElectricalLatencyError::new("impulse_frames 必须 > 0"));
    }
    if !options.magnitude_floor.is_finite() || options.magnitude_floor <= 0.0 {
        return Err(ElectricalLatencyError::new(
            "magnitude_floor 必须为有限正数",
        ));
    }
    Ok(())
}

/// 准入阶段用默认单位脉冲口径测整图的实际电峰；只构造原始图，不再调用准入。
///
/// 方案不自洽、输出非有限或构造失败时返回 `None`，由后续正式编译返回具体错误；
/// `admit` 此时保留建模值，不把“量不出来”解释为延迟为零。
pub(crate) fn observed_electrical_peak_without_admission(plan: &Plan) -> Option<u64> {
    let options = ElectricalLatencyOptions::default();
    let in_ch = plan
        .content
        .as_ref()
        .map(|c| c.in_channels as usize)
        .unwrap_or(1);
    let out_ch = plan
        .routing
        .as_ref()
        .map(|r| r.dac_channels as usize)
        .unwrap_or_else(|| plan.matrix.as_ref().map(|m| m.rows as usize).unwrap_or(1));
    if in_ch == 0 || out_ch == 0 {
        return None;
    }
    let cfg = EngineConfig {
        block_frames: plan.block_size as usize,
        sample_rate: plan.sample_rate,
        input_channels: in_ch,
        output_channels: out_ch,
    };
    let frames = options.impulse_frames;
    let mut worst = 0u64;
    for input_channel in 0..in_ch {
        let mut graph =
            PlanGraph::build_without_admission(plan, &cfg, KernelChoice::Auto, 0, None).ok()?;
        let mut x = vec![0.0f32; frames * in_ch];
        x[input_channel] = 1.0;
        let mut y = vec![0.0f32; frames * out_ch];
        graph.process(&x, &mut y);
        if y.iter().any(|v| !v.is_finite()) {
            return None;
        }
        for out in 0..out_ch {
            let mut peak_index = 0usize;
            let mut peak_abs = 0.0f32;
            for frame in 0..frames {
                let v = y[frame * out_ch + out].abs();
                if v > peak_abs {
                    peak_abs = v;
                    peak_index = frame;
                }
            }
            if peak_abs > options.magnitude_floor {
                worst = worst.max(peak_index as u64);
            }
        }
    }
    Some(worst)
}

/// 用 host `PlanGraph` 的真实电输出（不乘 plant IR）核对实际电峰、准入估算与可选预算上限。
///
/// 每个输入使用全新图与单位脉冲，逐 DAC 输出记录最大峰值位置。构建/处理失败返回 `Err`；
/// 准入总延迟估算低于实测峰、尾部截断或超出 `max_delay_samples` 进入 `violations`，调用方必须
/// 检查 `passed_budget`。`PlanGraph::estimated_latency_samples()` 只是 matrix + post_fir 段，
/// 低于总输出峰本身不构成违约；违约判定只针对准入的总延迟估算与实测峰。
pub fn measure_exported_plan_electrical_latency(
    plan: &Plan,
    options: &ElectricalLatencyOptions,
) -> Result<ElectricalLatencyReport, ElectricalLatencyError> {
    validate_options(options)?;
    let in_ch = plan
        .content
        .as_ref()
        .map(|c| c.in_channels as usize)
        .unwrap_or(1);
    let out_ch = plan
        .routing
        .as_ref()
        .map(|r| r.dac_channels as usize)
        .unwrap_or_else(|| plan.matrix.as_ref().map(|m| m.rows as usize).unwrap_or(1));
    if in_ch == 0 || out_ch == 0 {
        return Err(ElectricalLatencyError::new("输入/输出通道数必须 > 0"));
    }
    let cfg = EngineConfig {
        block_frames: plan.block_size as usize,
        sample_rate: plan.sample_rate,
        input_channels: in_ch,
        output_channels: out_ch,
    };
    let limits = AdmissionLimits::default();
    let matrix_post_estimated = {
        let graph = PlanGraph::compile(plan, &cfg, &limits)
            .map_err(|e| ElectricalLatencyError::new(format!("方案图编译/准入失败: {e}")))?;
        graph.estimated_latency_samples()
    };
    let admission_latency = admit(plan, &limits).budget.latency_samples;
    let frames = options.impulse_frames;
    let guard = (plan.block_size as usize).max(64).min(frames);
    let mut per_input = Vec::with_capacity(in_ch);
    let mut any_tail = false;
    for input_channel in 0..in_ch {
        let mut graph = PlanGraph::compile(plan, &cfg, &limits)
            .map_err(|e| ElectricalLatencyError::new(format!("方案图编译失败: {e}")))?;
        let mut x = vec![0.0f32; frames * in_ch];
        x[input_channel] = 1.0;
        let mut y = vec![0.0f32; frames * out_ch];
        graph.process(&x, &mut y);
        if y.iter().any(|v| !v.is_finite()) {
            return Err(ElectricalLatencyError::new(format!(
                "输入 {input_channel} 电输出含非有限值"
            )));
        }
        let mut active_outputs = Vec::new();
        let mut tail_active = false;
        for out in 0..out_ch {
            let mut peak_index = 0usize;
            let mut peak_abs = 0.0f32;
            let mut tail_abs = 0.0f32;
            for frame in 0..frames {
                let v = y[frame * out_ch + out].abs();
                if v > peak_abs {
                    peak_abs = v;
                    peak_index = frame;
                }
                if frame + guard >= frames && v > tail_abs {
                    tail_abs = v;
                }
            }
            if tail_abs > options.magnitude_floor {
                tail_active = true;
            }
            if peak_abs > options.magnitude_floor {
                active_outputs.push(OutputElectricalPeak {
                    output_channel: out,
                    peak_index,
                    peak_abs,
                });
            }
        }
        let dominant = active_outputs
            .iter()
            .max_by(|a, b| a.peak_abs.total_cmp(&b.peak_abs))
            .cloned();
        any_tail |= tail_active;
        per_input.push(InputElectricalPeaks {
            input_channel,
            dominant,
            active_outputs,
            tail_active_at_end: tail_active,
        });
    }
    let observed_peak_index = per_input
        .iter()
        .flat_map(|p| p.active_outputs.iter())
        .map(|p| p.peak_index)
        .max();
    let segment_covers = observed_peak_index
        .map(|i| matrix_post_estimated >= i as u64)
        .unwrap_or(true);
    let (admission_covers, violations) = audit_latency_estimates(
        observed_peak_index,
        admission_latency,
        options.max_delay_samples,
        any_tail,
        guard,
    );
    Ok(ElectricalLatencyReport {
        sample_rate: plan.sample_rate,
        input_channels: in_ch,
        output_channels: out_ch,
        impulse_frames: frames,
        magnitude_floor: options.magnitude_floor,
        graph_estimated_latency_samples: matrix_post_estimated,
        admission_latency_samples: admission_latency,
        observed_max_peak_index: observed_peak_index,
        matrix_post_segment_covers_observed_peaks: segment_covers,
        admission_latency_covers_observed_peaks: admission_covers,
        any_tail_active_at_end: any_tail,
        max_delay_samples: options.max_delay_samples,
        passed_budget: violations.is_empty(),
        violations,
        per_input,
    })
}

fn audit_latency_estimates(
    observed_peak_index: Option<usize>,
    admission_latency: u64,
    max_delay_samples: Option<u64>,
    any_tail: bool,
    guard: usize,
) -> (bool, Vec<String>) {
    let covers = observed_peak_index
        .map(|i| admission_latency >= i as u64)
        .unwrap_or(true);
    let mut violations = Vec::new();
    if !covers {
        violations.push(format!(
            "准入总延迟估算 {admission_latency} 小于实测最大电峰 {:?}",
            observed_peak_index
        ));
    }
    if any_tail {
        violations.push(format!("末尾 {guard} 帧仍有超过阈值的输出；核对帧数不足"));
    }
    if let Some(max) = max_delay_samples {
        if admission_latency > max {
            violations.push(format!(
                "准入总延迟估算 {admission_latency} 超过预算 {max} samples"
            ));
        }
        if let Some(peak) = observed_peak_index.filter(|&i| i as u64 > max) {
            violations.push(format!("实测最大电峰 {peak} 超过预算 {max} samples"));
        }
    }
    (covers, violations)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn electrical_latency_rejects_bad_options_before_touching_plan() {
        let bytes = [0u8; 4];
        assert!(Plan::decode(&bytes).is_err());
        // 选项检查在构建任何图之前；通过独立小助手避免构造巨大合法方案。
        assert!(validate_options(&ElectricalLatencyOptions {
            impulse_frames: 0,
            ..Default::default()
        })
        .is_err());
        assert!(validate_options(&ElectricalLatencyOptions {
            magnitude_floor: 0.0,
            ..Default::default()
        })
        .is_err());
    }

    #[test]
    fn audit_uses_admission_total_and_separates_budget_from_peak_estimate() {
        let (covers, violations) =
            audit_latency_estimates(Some(1127), 1007, Some(1665), false, 256);
        assert!(!covers);
        assert_eq!(violations.len(), 1);
        assert!(violations[0].contains("准入总延迟估算 1007"));

        let (covers, violations) =
            audit_latency_estimates(Some(1127), 1127, Some(1665), false, 256);
        assert!(covers);
        assert!(violations.is_empty());

        let (_, violations) = audit_latency_estimates(Some(1127), 1127, Some(1100), false, 256);
        assert_eq!(violations.len(), 2);
        assert!(violations.iter().any(|v| v.contains("超过预算")));

        let (_, violations) = audit_latency_estimates(Some(1127), 1127, None, true, 256);
        assert_eq!(violations.len(), 1);
        assert!(violations[0].contains("尾部") || violations[0].contains("末尾"));
    }
}
