//! 导出 ABI v3 `Plan` 的真实 `PlanGraph` 电信号延迟核对。
//!
//! 这里刻意**不乘 plant/麦克风 IR**：数字预算只能统计 host 处理图的电输出到达，
//! 不能把现实声传播与房间到达混入。报告分别给出图自身估算延迟与逐输入/逐输出
//! 实测电峰；二者不一致时明确标记，供导出/准入审计使用。
//! 边界：有限帧单位脉冲核对（默认可按已知有限支撑自动扩窗，设硬上限），
//! 不是长时间稳态测试，也不判断声学/Dirac 质量。
use std::fmt;

use khaen_core::plan::Plan;
use serde::Serialize;

use crate::admission::{admit, AdmissionLimits};
use crate::engine::{EngineConfig, Processor};
use crate::graph::{KernelChoice, PlanGraph};

/// 电信号延迟核对选项。
#[derive(Clone, Debug)]
pub struct ElectricalLatencyOptions {
    /// 每个输入请求的单位脉冲帧数；须覆盖滤波器尾长。
    /// `auto_expand_impulse_frames=true` 时这是起始下限，会按已知有限支撑按块向上扩窗。
    pub impulse_frames: usize,
    /// 输出峰值/尾部活动阈值（浮点线性幅度）。
    pub magnitude_floor: f32,
    /// 可选总电延迟预算（plan.sample_rate 样本）；超过则记入 violations。
    pub max_delay_samples: Option<u64>,
    /// 本次报告核对所用的 host 准入上限；默认 `AdmissionLimits::default()`（硬上限 16384 样本）。
    /// 更大但经调用方显式批准的总预算须同步放宽这里，不能只改 `max_delay_samples` 绕过编译准入。
    pub admission_limits: AdmissionLimits,
    /// 已知有限响应可能贴到实测窗口未核对区时，自动按 `plan.block_size` 向上扩窗（有界到
    /// [`MAX_ADMISSION_IMPULSE_FRAMES`]）。默认 true；false 时覆盖不足直接报错而不是缩窄实测。
    pub auto_expand_impulse_frames: bool,
}

impl Default for ElectricalLatencyOptions {
    fn default() -> Self {
        Self {
            impulse_frames: 32_768,
            magnitude_floor: 1e-7,
            max_delay_samples: None,
            admission_limits: AdmissionLimits::default(),
            auto_expand_impulse_frames: true,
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
    /// 实际送入图处理的帧数（自动扩窗后的有效窗口）。
    pub impulse_frames: usize,
    /// 调用方请求的起始帧数；与 `impulse_frames` 不同表示发生过自动扩窗。
    pub requested_impulse_frames: usize,
    pub auto_expanded_impulse_frames: bool,
    /// 本次核对采用的准入总延迟上限（不是 `max_delay_samples` 的报告判据）。
    pub admission_max_latency_samples: u64,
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

/// 控制路径开环核对的结果；只有 [`Self::Measured`] 证明有限窗口内没有被截断的活动电输出。
pub(crate) enum AdmissionObservation {
    Measured(u64),
    /// 图无法按默认口径构造；正式编译会报告具体错误，不把未测到当作零延迟。
    Unbuildable,
    /// 非有限输出无法给出有限峰；正式编译必须拒绝。
    NonFiniteOutput,
    /// 实测窗口末尾仍有活动；真实峰或 IIR 尾部还没有结束。
    TailActive,
    /// 按各阶段实际抽头数/延迟和重采样两侧有限支撑算出的最晚可能非零点已贴到未检查区。
    HorizonExceeded {
        required: u64,
        available: usize,
    },
}

/// 单位脉冲响应最晚可能非零的样本下标（含）
///
/// 入到出的信号通路是串联的数字阶段：每段取**该段最慢支路**，再相加；并列的 fold、
/// 主矩阵与各低速率带、各 lane 的保护/末级 FIR 不串行累加。每段都用全部有限支撑，
/// 不假定主抽头或居中：
/// - content/crossover/post FIR 每段取最长支路的 `len - 1`；IIR 的无限尾由实测尾闸负责，
/// - 低速率 matrix 带：抽取器有限支撑 `P` 个低速率样本，带内 FIR `taps - 1`，
///   插值器每低速率样本再形成 `P` 个全速率输出；故最晚全速率下标为
///   `(taps + 2*P - 2) * factor - 1`（`P` 是实际重采样每相抽头数）。
///   全速率支路（`decimation == interpolation == 1`）没有重采样，末样本是 `taps - 1`。
///   这是有限支撑上界，不是峰值或群延迟估算，因此不会用主抽头猜晚峰。
/// - protection 是纯延迟；routing 只搬移/归并、不增加时间。
pub(crate) fn finite_response_horizon_samples(plan: &Plan) -> u64 {
    let mut horizon = 0u64;
    if let Some(content) = &plan.content {
        let longest_fold = content
            .folds
            .iter()
            .filter_map(|fold| fold.filter.as_ref())
            .map(|filter| filter.taps.len().saturating_sub(1) as u64)
            .max()
            .unwrap_or(0);
        horizon = horizon.saturating_add(longest_fold);
    }
    if let Some(crossover) = &plan.crossover {
        if let Some(filter) = crossover
            .filters
            .iter()
            .max_by_key(|filter| filter.coeffs.len())
        {
            horizon = horizon.saturating_add(filter.coeffs.len().saturating_sub(1) as u64);
        }
    }
    if let Some(matrix) = &plan.matrix {
        let per_phase = crate::graph::RESAMPLE_TAPS_PER_PHASE as u64;
        let matrix_horizon = |taps: usize, decimation: u8, interpolation: u8| -> u64 {
            let taps = taps as u64;
            if decimation.max(1) == 1 && interpolation.max(1) == 1 {
                return taps.saturating_sub(1);
            }
            let factor = u64::from(decimation.max(interpolation).max(1));
            taps.saturating_add(per_phase.saturating_mul(2).saturating_sub(2))
                .saturating_mul(factor)
                .saturating_sub(1)
        };
        let mut longest = matrix_horizon(
            matrix.taps as usize,
            matrix.decimation,
            matrix.interpolation,
        );
        for band in &matrix.bands {
            longest = longest.max(matrix_horizon(
                band.taps as usize,
                band.decimation,
                band.interpolation,
            ));
        }
        horizon = horizon.saturating_add(longest);
    }
    if let Some(post_fir) = &plan.post_fir {
        if let Some(entry) = post_fir
            .entries
            .iter()
            .max_by_key(|entry| entry.coeffs.len())
        {
            horizon = horizon.saturating_add(entry.coeffs.len().saturating_sub(1) as u64);
        }
    }
    if let Some(protection) = &plan.protection {
        if let Some(delay) = protection
            .entries
            .iter()
            .map(|entry| u64::from(entry.delay))
            .max()
        {
            horizon = horizon.saturating_add(delay);
        }
    }
    horizon
}

/// 准入实测最多扩展到这个帧数（含默认 32768）；超过则拒绝为未核实，不无界分配内存。
/// 131072 帧在 48 kHz 约 2.73 s，足以覆盖默认最高延迟许可下的合法有限支撑，仍是有界工作。
pub const MAX_ADMISSION_IMPULSE_FRAMES: usize = 131_072;

/// 选出能完整核对有限支撑的窗口：先尊重请求帧数；不足且允许扩窗时，为有限响应上界和
/// 尾部 guard 留足余量，再按块对齐上取整。返回实际帧数与所需有限支撑上界；无法在硬上限内
/// 覆盖时返回 `(required, available)`，调用方必须 fail-closed。
fn measurement_window_for(
    plan: &Plan,
    requested_frames: usize,
    allow_expand: bool,
) -> Result<(usize, u64), (u64, usize)> {
    let block_frames = (plan.block_size as usize).max(1);
    let guard_cap = block_frames.max(64);
    let requested_frames = requested_frames.max(1);
    let required = finite_response_horizon_samples(plan);
    let requested_available = requested_frames.saturating_sub(requested_frames.min(guard_cap));
    if required < requested_available as u64 {
        return Ok((requested_frames, required));
    }
    if !allow_expand {
        return Err((required, requested_available));
    }
    let needed = required.saturating_add(guard_cap as u64).saturating_add(1);
    let capacity_guard = guard_cap.clamp(1, MAX_ADMISSION_IMPULSE_FRAMES);
    let capacity = MAX_ADMISSION_IMPULSE_FRAMES.saturating_sub(capacity_guard);
    let Ok(needed) = usize::try_from(needed) else {
        return Err((required, capacity));
    };
    let rounded = needed.div_ceil(block_frames).saturating_mul(block_frames);
    if needed > MAX_ADMISSION_IMPULSE_FRAMES || rounded > MAX_ADMISSION_IMPULSE_FRAMES {
        return Err((required, capacity));
    }
    let frames = rounded;
    let guard = frames.min(guard_cap);
    let available = frames - guard;
    if required >= available as u64 {
        return Err((required, available));
    }
    Ok((frames, required))
}

/// 准入阶段用默认单位脉冲口径测整图的实际电峰；只构造原始图，不再调用准入。
///
/// 有限支撑可能碰到实测窗口末尾，或实测尾部仍有活动/输出非有限时，显式返回非成功结果，
/// 由 `admit` 拒绝；已知较长的有限支撑会自动把实测帧数按块对齐扩展（不改变阈值或峰定义）。
/// 方案不自洽/构造失败返回 `Unbuildable`，由后续正式编译报告具体错误。
pub(crate) fn observe_electrical_peak_without_admission(plan: &Plan) -> AdmissionObservation {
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
        return AdmissionObservation::Unbuildable;
    }
    let cfg = EngineConfig {
        block_frames: plan.block_size as usize,
        sample_rate: plan.sample_rate,
        input_channels: in_ch,
        output_channels: out_ch,
    };
    // 报告尾部闸只排除最后 guard 帧；默认帧数优先；合法但更长的有限 FIR/延迟自动扩窗。
    let (frames, required) = match measurement_window_for(plan, options.impulse_frames, true) {
        Ok(window) => window,
        Err((required, available)) => {
            return AdmissionObservation::HorizonExceeded {
                required,
                available,
            };
        }
    };
    let guard_cap = (plan.block_size as usize).max(64);
    let guard = frames.min(guard_cap);
    let available = frames - guard;
    if required >= available as u64 {
        return AdmissionObservation::HorizonExceeded {
            required,
            available,
        };
    }
    let mut worst = 0u64;
    for input_channel in 0..in_ch {
        let Ok(mut graph) =
            PlanGraph::build_without_admission(plan, &cfg, KernelChoice::Auto, 0, None)
        else {
            return AdmissionObservation::Unbuildable;
        };
        let mut x = vec![0.0f32; frames * in_ch];
        x[input_channel] = 1.0;
        let mut y = vec![0.0f32; frames * out_ch];
        graph.process(&x, &mut y);
        if y.iter().any(|v| !v.is_finite()) {
            return AdmissionObservation::NonFiniteOutput;
        }
        // 与报告同一阈值口径：任一输出在最后 guard 帧超过测量底即判定尾部尚未结束。
        // 底以下的残差按报告同样口径不计为活动；可闻/量化尾不得靠该底隐藏。
        if y.chunks_exact(out_ch)
            .skip(frames - guard)
            .any(|frame| frame.iter().any(|&v| v.abs() > options.magnitude_floor))
        {
            return AdmissionObservation::TailActive;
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
    AdmissionObservation::Measured(worst)
}

/// 用 host `PlanGraph` 的真实电输出（不乘 plant IR）核对实际电峰、准入估算与可选预算上限。
///
/// 每个输入使用全新图与单位脉冲，逐 DAC 输出记录最大峰值位置。构建/处理失败返回 `Err`；
/// 准入总延迟估算低于实测峰、尾部截断或超出 `max_delay_samples` 进入 `violations`，调用方必须
/// 检查 `passed_budget`。编译准入用 `options.admission_limits`（可显式配置的总预算上限），
/// 报告预算判据用 `max_delay_samples`；二者分别记录在报告里。默认可按已知有限支撑自动扩窗，
/// 有效窗口、请求窗口与准入上限均进报告；禁止扩窗而窗口不足时返回 `Err`，不省略有限晚响应。
/// `PlanGraph::estimated_latency_samples()` 只是 matrix + post_fir 段，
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
    let limits = &options.admission_limits;
    let requested_frames = options.impulse_frames;
    let (frames, _required) = measurement_window_for(
        plan,
        requested_frames,
        options.auto_expand_impulse_frames,
    )
    .map_err(|(required, available)| {
        ElectricalLatencyError::new(format!(
            "实测窗口不足：有限响应可能最晚到样本 {required}，请求窗口仅核对前 {available} 样本；允许自动扩窗且不超过硬上限 {MAX_ADMISSION_IMPULSE_FRAMES} 帧才可通过"
        ))
    })?;
    let expanded = frames != requested_frames;
    let matrix_post_estimated = {
        let graph = PlanGraph::compile(plan, &cfg, limits)
            .map_err(|e| ElectricalLatencyError::new(format!("方案图编译/准入失败: {e}")))?;
        graph.estimated_latency_samples()
    };
    let admission_latency = admit(plan, limits).budget.latency_samples;
    let guard = (plan.block_size as usize).max(64).min(frames);
    let mut per_input = Vec::with_capacity(in_ch);
    let mut any_tail = false;
    for input_channel in 0..in_ch {
        let mut graph = PlanGraph::compile(plan, &cfg, limits)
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
        requested_impulse_frames: requested_frames,
        auto_expanded_impulse_frames: expanded,
        admission_max_latency_samples: limits.max_latency_samples,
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

    #[test]
    fn finite_horizon_sums_full_taps_and_resampler_support_not_dominant_tap() {
        use khaen_core::plan::{
            ContentSection, CrossoverFilter, CrossoverSection, Fold, FoldFilter, FoldFilterKind,
            FoldFilterMode, LaneFir, MatrixBand, MatrixSection, Plan, PostFirSection,
            ProtectionEntry, ProtectionSection,
        };
        let mut plan = Plan {
            block_size: 64,
            ..Default::default()
        };
        plan.content = Some(ContentSection {
            in_channels: 1,
            out_lanes: 1,
            folds: vec![Fold {
                src: 0,
                dst: 0,
                gain: 1.0,
                filter: Some(FoldFilter {
                    kind: FoldFilterKind::LowCut,
                    mode: FoldFilterMode::Fir,
                    label: 0,
                    hz: 0.0,
                    sections: Vec::new(),
                    taps: vec![0.0; 101],
                }),
            }],
        });
        plan.crossover = Some(CrossoverSection {
            lanes: 2,
            filters: vec![CrossoverFilter::fir(0, vec![0.0; 5])],
        });
        plan.matrix = Some(MatrixSection {
            rows: 2,
            cols: 2,
            taps: 4,
            decimation: 1,
            interpolation: 1,
            coeffs: vec![0.0; 2 * 2 * 4],
            bands: vec![MatrixBand {
                decimation: 16,
                interpolation: 16,
                taps: 512,
                coeffs: vec![0.0; 2 * 2 * 512],
            }],
        });
        plan.post_fir = Some(PostFirSection {
            lanes: 2,
            latency_samples: 0,
            entries: vec![LaneFir {
                lane: 0,
                phase_family: 0,
                coeffs: vec![0.0; 33],
            }],
        });
        plan.protection = Some(ProtectionSection {
            lanes: 2,
            entries: vec![ProtectionEntry {
                lane: 0,
                delay: 17,
                polarity: 1,
                gain_db: 0.0,
                peq: Vec::new(),
            }],
        });
        // content 100 + crossover 4 + max(全速率main 3, 低速率band (512+30)*16−1=8671) + post 32 + protection 17。
        // 矩阵带的最右可能非零全速率样本由完整 taps 和 2P−2 个重采样跨相样本决定，与最大系数位置无关。
        assert_eq!(finite_response_horizon_samples(&plan), 8_824);
    }

    #[test]
    fn parallel_finite_folds_contribute_longest_path_not_their_sum() {
        use khaen_core::plan::{ContentSection, Fold, FoldFilter, FoldFilterKind, FoldFilterMode};

        let fir_fold = |dst: u16, taps: usize| Fold {
            src: 0,
            dst,
            gain: 1.0,
            filter: Some(FoldFilter {
                kind: FoldFilterKind::LowCut,
                mode: FoldFilterMode::Fir,
                label: 0,
                hz: 1_000.0,
                sections: Vec::new(),
                taps: vec![0.0; taps],
            }),
        };
        let plan = Plan {
            content: Some(ContentSection {
                in_channels: 1,
                out_lanes: 3,
                // 来自同一输入的多条 fold 并列；单位脉冲会各自经过自己的 FIR，但最大路径只取最长支路。
                folds: vec![fir_fold(0, 1024), fir_fold(1, 2048), fir_fold(2, 1024)],
            }),
            ..Default::default()
        };
        assert_eq!(finite_response_horizon_samples(&plan), 2047);
    }
}
