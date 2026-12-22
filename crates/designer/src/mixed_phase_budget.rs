//! 延迟预算驱动的混合相位 FIR 通道级设计核（首版，功能命名）。
//!
//! 给定单通道实测 IR、目标曲线、整链路总延迟预算（ms）、其他已知数字阶段占用（ms）与通道角色，
//! 在可用预算内搜索混合相位 FIR 参数，输出预算内最优点与全部候选。
//!
//! 边界（首版，勿夸大）：
//! - 只处理纯数字延迟：总预算 = 其他阶段延迟 + 本 FIR 主峰位置；不含空气传播/声学距离。
//! - other_stages_delay_ms 由整链路分配器传入；首版不做跨阶段联合优化。
//! - 混合相位策略复用现有 design_mixed_phase 的 Budget 相位限幅；通过枚举 D/taps/相位预算比例找折中，
//!   不是闭式全局最优。质量门、预测残差、前振铃如实报告；不可行时返回最低分候选并标 feasible=false。
//! - Dirac 前振铃时间窗暂作约束：主箱约 2 ms、支援约 5 ms、超低约 15 ms；峰前窗口之外最大旁瓣
//!   相对主峰必须不超过 threshold_db（默认 -40 dB）。这是本项目首版量化，后续可替换为更精确口径。

use std::fmt;

use crate::mixed_phase::{
    design_mixed_phase, MixedPhaseDesign, MixedPhaseError, MixedPhaseSpec, TargetPoint,
};

/// 通道角色，决定暂用的 Dirac 前振铃时间窗。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelRole {
    /// 主箱/卫星。
    Main,
    /// 支援箱（低频衰减/抵消支援）。
    Support,
    /// 低音炮/超低。
    Sub,
}

impl ChannelRole {
    /// 暂用的 Dirac 前振铃时间窗（ms）。
    pub fn dirac_pre_ringing_window_ms(self) -> f64 {
        match self {
            Self::Main => 2.0,
            Self::Support => 5.0,
            Self::Sub => 15.0,
        }
    }
}

/// 峰前时间窗的前振铃测量结果。
#[derive(Clone, Debug, PartialEq)]
pub struct PreRingingReport {
    pub window_ms: f64,
    pub threshold_db: f64,
    pub peak_index: usize,
    pub outside_window_peak_db: Option<f64>,
    pub outside_window_energy_db: Option<f64>,
    pub earliest_significant_ms: Option<f64>,
    pub passed: bool,
}

/// 实测因果 FIR 系数的峰前时间窗统计。
pub fn measure_pre_ringing(
    coeffs: &[f64],
    fs: f64,
    window_ms: f64,
    threshold_db: f64,
) -> PreRingingReport {
    assert!(fs > 0.0 && window_ms > 0.0);
    let peak_index = coeffs
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.abs().partial_cmp(&b.1.abs()).unwrap())
        .map(|(i, _)| i)
        .unwrap_or(0);
    let peak_abs = coeffs.get(peak_index).map(|v| v.abs()).unwrap_or(0.0);
    let window_samples = ((window_ms / 1000.0) * fs).round() as usize;
    let cutoff = peak_index.saturating_sub(window_samples);
    let total_energy: f64 = coeffs.iter().map(|v| v * v).sum();
    let outside = &coeffs[..cutoff];
    let outside_max = outside.iter().fold(0.0f64, |m, v| m.max(v.abs()));
    let outside_energy: f64 = outside.iter().map(|v| v * v).sum();
    let to_db = |v: f64| 20.0 * (v.max(1e-300)).log10();
    let outside_window_peak_db = if cutoff == 0 || peak_abs <= 0.0 {
        None
    } else {
        Some(to_db(outside_max / peak_abs))
    };
    let outside_window_energy_db = if cutoff == 0 || total_energy <= 0.0 {
        None
    } else {
        Some(10.0 * (outside_energy.max(1e-300) / total_energy).log10())
    };
    let passed = outside_window_peak_db.map_or(true, |db| db <= threshold_db);
    let threshold_linear = peak_abs * 10.0f64.powf(threshold_db / 20.0);
    let earliest = coeffs[..peak_index]
        .iter()
        .position(|v| v.abs() >= threshold_linear);
    let earliest_significant_ms = earliest.map(|i| (peak_index - i) as f64 / fs * 1000.0);
    PreRingingReport {
        window_ms,
        threshold_db,
        peak_index,
        outside_window_peak_db,
        outside_window_energy_db,
        earliest_significant_ms,
        passed,
    }
}

/// 预算驱动优化请求。
#[derive(Clone, Debug)]
pub struct BudgetMixedPhaseRequest {
    /// 整条链路可由用户配置的总数字延迟预算（ms）。
    pub total_delay_budget_ms: f64,
    /// 本 FIR 以外其他数字阶段的延迟合计（ms）；首版由调用方传入。
    pub other_stages_delay_ms: f64,
    pub fs: f64,
    pub taps_candidates: Vec<usize>,
    /// 把可用预算分配给声明 D 的比例候选（0,1]；默认 [1.0,0.75,0.5,0.25]。
    pub delay_fractions: Vec<f64>,
    /// 与总预算无关的绝对系统目标延迟候选（samples）。与 delay_fractions 的并集参与搜索；
    /// 上层可用它建立随预算单调扩张的固定搜索网格，避免各预算各自取比例导致候选错位。
    pub system_delay_candidates_samples: Vec<usize>,
    /// 相位修正群延迟预算比例候选（0,1]；默认 [1.0,0.75,0.5,0.25]。
    pub phase_budget_fractions: Vec<f64>,
    pub band_hz: [f64; 2],
    /// 幅度提升上限（dB）；默认 6.0（HF 生产分支会传入 18.0）。
    pub boost_db: f64,
    /// 幅度衰减上限（dB）；默认 12.0（HF 生产分支会传入 18.0）。
    pub cut_db: f64,
    pub smooth_oct: f64,
    pub eval_smooth_oct: f64,
    pub channel_role: ChannelRole,
    /// 峰前窗口外允许的最大旁瓣（dB，相对主峰）；默认 -40 dB。
    pub pre_ringing_threshold_db: f64,
}

impl BudgetMixedPhaseRequest {
    pub fn new(
        total_delay_budget_ms: f64,
        taps_candidates: Vec<usize>,
        band_hz: [f64; 2],
        channel_role: ChannelRole,
    ) -> Self {
        Self {
            total_delay_budget_ms,
            other_stages_delay_ms: 0.0,
            fs: 48_000.0,
            taps_candidates,
            delay_fractions: vec![1.0, 0.75, 0.5, 0.25],
            system_delay_candidates_samples: Vec::new(),
            phase_budget_fractions: vec![1.0, 0.75, 0.5, 0.25],
            band_hz,
            boost_db: 6.0,
            cut_db: 12.0,
            smooth_oct: 1.0 / 3.0,
            eval_smooth_oct: 1.0 / 3.0,
            channel_role,
            pre_ringing_threshold_db: -40.0,
        }
    }
}

/// 候选设计的摘要（含完整设计用于回读/应用）。
#[derive(Clone, Debug, PartialEq)]
pub struct BudgetCandidate {
    pub taps: usize,
    pub applied_delay_ms: f64,
    pub total_delay_ms: f64,
    pub phase_budget_fraction: f64,
    pub pre_ringing: PreRingingReport,
    pub feasible: bool,
    /// 仅用于候选排序的标量分数（越小越好）：幅度 RMS(dB) + 相位 RMS(deg)/5。
    pub score: f64,
    pub design: MixedPhaseDesign,
}

/// 预算优化的结果。
#[derive(Clone, Debug, PartialEq)]
pub struct BudgetMixedPhaseSolution {
    pub total_delay_budget_ms: f64,
    pub total_budget_samples: usize,
    pub other_stages_samples: usize,
    pub available_for_fir_samples: usize,
    pub feasible: bool,
    pub selected: BudgetCandidate,
    pub candidates: Vec<BudgetCandidate>,
}

/// 预算优化错误。
#[derive(Clone, Debug, PartialEq)]
pub enum BudgetOptimizerError {
    InvalidRequest(String),
    NoDesign(String),
}

impl fmt::Display for BudgetOptimizerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRequest(m) | Self::NoDesign(m) => f.write_str(m),
        }
    }
}
impl std::error::Error for BudgetOptimizerError {}

fn validate(request: &BudgetMixedPhaseRequest) -> Result<(), BudgetOptimizerError> {
    let bad = |m: &str| Err(BudgetOptimizerError::InvalidRequest(m.to_string()));
    if !(request.fs > 0.0) {
        return bad("fs 必须 > 0");
    }
    if !(request.total_delay_budget_ms > 0.0) {
        return bad("total_delay_budget_ms 必须 > 0");
    }
    if !(request.other_stages_delay_ms >= 0.0) {
        return bad("other_stages_delay_ms 必须 >= 0");
    }
    if request.other_stages_delay_ms >= request.total_delay_budget_ms {
        return bad("其他阶段已占用全部总预算");
    }
    if request.taps_candidates.is_empty() {
        return bad("taps_candidates 不能为空");
    }
    if request.delay_fractions.is_empty() && request.system_delay_candidates_samples.is_empty() {
        return bad("延迟候选不能为空（delay_fractions 或 system_delay_candidates_samples）");
    }
    if request.phase_budget_fractions.is_empty() {
        return bad("候选比例不能为空");
    }
    if request
        .delay_fractions
        .iter()
        .any(|v| !(*v > 0.0 && *v <= 1.0))
    {
        return bad("delay_fractions 必须在 (0,1]");
    }
    if request
        .system_delay_candidates_samples
        .iter()
        .any(|d| *d == 0 || *d > u32::MAX as usize)
    {
        return bad("system_delay_candidates_samples 必须在 1..=u32::MAX");
    }
    if request
        .phase_budget_fractions
        .iter()
        .any(|v| !(*v > 0.0 && *v <= 1.0))
    {
        return bad("phase_budget_fractions 必须在 (0,1]");
    }
    if request.band_hz[0] < 20.0
        || request.band_hz[1] > 20_000.0
        || request.band_hz[0] >= request.band_hz[1]
    {
        return bad("band_hz 非法");
    }
    if !(request.smooth_oct > 0.0 && request.eval_smooth_oct > 0.0) {
        return bad("smooth_oct 必须 > 0");
    }
    if !(request.pre_ringing_threshold_db < 0.0) {
        return bad("pre_ringing_threshold_db 必须为负 dB");
    }
    Ok(())
}

/// 解析相对比例与绝对样本候选，按首次出现顺序去重；不把用户候选静默截断。
fn system_delay_candidates(
    request: &BudgetMixedPhaseRequest,
    available_for_fir_samples: usize,
) -> Result<Vec<usize>, BudgetOptimizerError> {
    let mut delays = Vec::new();
    for &delay_fraction in &request.delay_fractions {
        let delay = ((available_for_fir_samples as f64) * delay_fraction).floor() as usize;
        if delay != 0 && delay <= u32::MAX as usize && !delays.contains(&delay) {
            delays.push(delay);
        }
    }
    for &delay in &request.system_delay_candidates_samples {
        if delay == 0 || delay > u32::MAX as usize {
            return Err(BudgetOptimizerError::InvalidRequest(
                "system_delay_candidates_samples 必须在 1..=u32::MAX".to_string(),
            ));
        }
        if delay > available_for_fir_samples {
            // 固定绝对候选网格在预算较小时可能超出可用 FIR 预算；与相对比例向下取整后为 0 一样，
            // 这些锚点不参与当前预算，而不是让自动搜索整体 InvalidRequest。
            continue;
        }
        if !delays.contains(&delay) {
            delays.push(delay);
        }
    }
    Ok(delays)
}

/// 在用户给定总延迟预算内，为单通道搜索混合相位 FIR 候选并选出预算内最优可行点。
pub fn design_with_delay_budget(
    ir: &[f64],
    peak: usize,
    target: &[TargetPoint],
    request: &BudgetMixedPhaseRequest,
) -> Result<BudgetMixedPhaseSolution, BudgetOptimizerError> {
    validate(request)?;
    let total_budget_samples =
        (request.total_delay_budget_ms / 1000.0 * request.fs).floor() as usize;
    let other_stages_samples =
        (request.other_stages_delay_ms / 1000.0 * request.fs).ceil() as usize;
    if total_budget_samples <= other_stages_samples {
        return Err(BudgetOptimizerError::InvalidRequest(
            "总预算不足以覆盖其他阶段".to_string(),
        ));
    }
    let available_for_fir_samples = total_budget_samples - other_stages_samples;
    let window_ms = request.channel_role.dirac_pre_ringing_window_ms();
    let mut candidates: Vec<BudgetCandidate> = Vec::new();
    let mut last_error: Option<MixedPhaseError> = None;
    let system_delays = system_delay_candidates(request, available_for_fir_samples)?;
    for &taps in &request.taps_candidates {
        for &delay in &system_delays {
            if delay == 0 || delay >= taps || delay > u32::MAX as usize {
                continue;
            }
            for &phase_fraction in &request.phase_budget_fractions {
                let mut spec = MixedPhaseSpec::new(taps, request.band_hz, delay as u32)
                    .with_budget(phase_fraction, Some(phase_fraction));
                spec.boost_db = request.boost_db;
                spec.cut_db = request.cut_db;
                spec.fs = request.fs;
                spec.smooth_oct = request.smooth_oct;
                spec.eval_smooth_oct = request.eval_smooth_oct;
                match design_mixed_phase(ir, peak, target, &spec) {
                    Ok(design) => {
                        let pre_ringing = measure_pre_ringing(
                            &design.coeffs,
                            request.fs,
                            window_ms,
                            request.pre_ringing_threshold_db,
                        );
                        let actual_peak = design.ringing.peak_index;
                        let total_used = other_stages_samples + actual_peak;
                        let budget_ok = total_used <= total_budget_samples;
                        let feasible =
                            budget_ok && design.accepted && design.passed && pre_ringing.passed;
                        let score = design.predicted.band_mag_rms_db
                            + design.predicted.band_phase_rms_deg / 5.0;
                        candidates.push(BudgetCandidate {
                            taps,
                            applied_delay_ms: actual_peak as f64 / request.fs * 1000.0,
                            total_delay_ms: total_used as f64 / request.fs * 1000.0,
                            phase_budget_fraction: phase_fraction,
                            pre_ringing,
                            feasible,
                            score,
                            design,
                        });
                    }
                    Err(err) => last_error = Some(err),
                }
            }
        }
    }
    if candidates.is_empty() {
        return Err(BudgetOptimizerError::NoDesign(match last_error {
            Some(e) => format!("没有候选设计成功：{e}"),
            None => "没有合法的 D/taps 候选（预算相对 taps 太小或太大）".to_string(),
        }));
    }
    let mut best_index = 0usize;
    for i in 1..candidates.len() {
        let a = &candidates[i];
        let b = &candidates[best_index];
        let better = if a.feasible != b.feasible {
            a.feasible
        } else if (a.score - b.score).abs() > 1e-12 {
            a.score < b.score
        } else if a.taps != b.taps {
            a.taps < b.taps
        } else {
            a.design.applied_delay_samples < b.design.applied_delay_samples
        };
        if better {
            best_index = i;
        }
    }
    let feasible = candidates[best_index].feasible;
    let selected = candidates[best_index].clone();
    Ok(BudgetMixedPhaseSolution {
        total_delay_budget_ms: request.total_delay_budget_ms,
        total_budget_samples,
        other_stages_samples,
        available_for_fir_samples,
        feasible,
        selected,
        candidates,
    })
}

/// 共同系统目标延迟约束下的一条 lane 输入。
#[derive(Clone, Copy, Debug)]
pub struct CommonDelayLaneInput<'a> {
    pub ir: &'a [f64],
    pub peak: usize,
    pub target: &'a [TargetPoint],
    pub role: ChannelRole,
}

/// 共同系统目标延迟候选下单条 lane 的最优设计。
#[derive(Clone, Debug, PartialEq)]
pub struct CommonDelayLaneCandidate {
    pub lane: usize,
    pub taps: usize,
    /// 该 lane FIR 自身的设计延迟 = 共同系统目标延迟 − 该 lane IR 峰。
    pub fir_delay_samples: u32,
    /// 该 lane 最终选中的相位预算比例（构造时传给 `with_budget(frac, Some(frac))`）。
    pub phase_budget_fraction: f64,
    pub pre_ringing: PreRingingReport,
    pub feasible: bool,
    pub score: f64,
    pub design: MixedPhaseDesign,
}

/// 一个共同系统目标延迟下的所有 lane 结果。
#[derive(Clone, Debug, PartialEq)]
pub struct CommonDelayCandidate {
    /// 所有 lane 共用的系统目标延迟（samples，不含 other_stages）。
    pub system_target_delay_samples: u32,
    /// 最坏 lane 的实际输出位置 + other_stages 换算（ms）。
    pub actual_total_delay_ms: f64,
    pub lanes: Vec<CommonDelayLaneCandidate>,
    pub feasible: bool,
    pub worst_lane_score: f64,
    pub score_sum: f64,
}

/// 共同系统目标延迟搜索结果。
#[derive(Clone, Debug, PartialEq)]
pub struct CommonDelaySolution {
    pub total_delay_budget_ms: f64,
    pub total_budget_samples: usize,
    pub other_stages_samples: usize,
    pub available_for_fir_samples: usize,
    pub feasible: bool,
    pub selected: CommonDelayCandidate,
    pub candidates: Vec<CommonDelayCandidate>,
}

/// 在给定共同系统目标延迟下为单条 lane 选最优设计；失败时返回含原因的说明。
fn best_lane_for_common_delay(
    lane_index: usize,
    lane: &CommonDelayLaneInput<'_>,
    system_delay: usize,
    request: &BudgetMixedPhaseRequest,
    total_budget_samples: usize,
    other_stages_samples: usize,
) -> std::result::Result<CommonDelayLaneCandidate, String> {
    let Some(fir_delay) = system_delay.checked_sub(lane.peak) else {
        return Err(format!(
            "系统目标延迟 D_sys={system_delay} 不足以覆盖 IR 峰 {}",
            lane.peak
        ));
    };
    if fir_delay == 0 || fir_delay > u32::MAX as usize {
        return Err(format!("FIR D={fir_delay} 非法"));
    }
    let mut tasks: Vec<(usize, f64)> = Vec::new();
    for &taps in &request.taps_candidates {
        if fir_delay >= taps {
            continue;
        }
        for &phase_fraction in &request.phase_budget_fractions {
            tasks.push((taps, phase_fraction));
        }
    }
    if tasks.is_empty() {
        return Err(format!(
            "D_sys={system_delay} FIR D={fir_delay}: FIR D={fir_delay} 没有 taps 候选 > FIR D"
        ));
    }
    let outcomes: Vec<std::result::Result<CommonDelayLaneCandidate, String>> =
        std::thread::scope(|scope| {
            let handles: Vec<_> = tasks
                .iter()
                .map(|&(taps, phase_fraction)| {
                    scope.spawn(move || {
                        let mut spec = MixedPhaseSpec::new(taps, request.band_hz, fir_delay as u32)
                            .with_budget(phase_fraction, Some(phase_fraction));
                        spec.boost_db = request.boost_db;
                        spec.cut_db = request.cut_db;
                        spec.fs = request.fs;
                        spec.smooth_oct = request.smooth_oct;
                        spec.eval_smooth_oct = request.eval_smooth_oct;
                        let design = design_mixed_phase(lane.ir, lane.peak, lane.target, &spec)
                            .map_err(|err| err.to_string())?;
                        let pre_ringing = measure_pre_ringing(
                            &design.coeffs,
                            request.fs,
                            lane.role.dirac_pre_ringing_window_ms(),
                            request.pre_ringing_threshold_db,
                        );
                        let actual_output = lane.peak.saturating_add(design.ringing.peak_index);
                        let budget_ok = other_stages_samples.saturating_add(actual_output)
                            <= total_budget_samples;
                        let peak_ok = design.ringing.peak_index >= fir_delay;
                        let feasible = budget_ok
                            && peak_ok
                            && design.accepted
                            && design.passed
                            && pre_ringing.passed;
                        let score = design.predicted.band_mag_rms_db
                            + design.predicted.band_phase_rms_deg / 5.0;
                        Ok(CommonDelayLaneCandidate {
                            lane: lane_index,
                            taps,
                            fir_delay_samples: fir_delay as u32,
                            phase_budget_fraction: phase_fraction,
                            pre_ringing,
                            feasible,
                            score,
                            design,
                        })
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .unwrap_or_else(|_| Err("候选设计线程异常终止".to_string()))
                })
                .collect()
        });
    let mut best: Option<CommonDelayLaneCandidate> = None;
    let mut last_error: Option<String> = None;
    for outcome in outcomes {
        match outcome {
            Ok(candidate) => {
                let better = match &best {
                    None => true,
                    Some(b) => {
                        if candidate.feasible != b.feasible {
                            candidate.feasible
                        } else if (candidate.score - b.score).abs() > 1e-12 {
                            candidate.score < b.score
                        } else {
                            candidate.taps < b.taps
                        }
                    }
                };
                if better {
                    best = Some(candidate);
                }
            }
            Err(err) => last_error = Some(err),
        }
    }
    match best {
        Some(c) => Ok(c),
        None => {
            let why = match last_error {
                Some(err) => format!("所有 taps/相位候选设计失败，最后错误：{err}"),
                None => "所有 taps/相位候选设计失败但无错误记录".to_string(),
            };
            Err(format!("D_sys={system_delay} FIR D={fir_delay}: {why}"))
        }
    }
}

/// 共同系统目标延迟搜索：所有 lane 必须共享同一个系统目标延迟，不能各 lane 各选最优 D。
///
/// 对每个系统目标延迟候选 D_sys，逐 lane 用 D_lane = D_sys − IR 峰 枚举 taps/相位预算比例；
/// lane 以可行优先、分数次优；一个 D_sys 只有全部 lane 可行且实际输出位置+other_stages ≤ 总预算才可行。
/// 选择可行 D_sys 中 worst_lane_score 最低者；无可行候选时返回最低 worst_lane_score 的候选并 feasible=false。
pub fn design_with_common_delay_budget(
    lanes: &[CommonDelayLaneInput<'_>],
    request: &BudgetMixedPhaseRequest,
) -> Result<CommonDelaySolution, BudgetOptimizerError> {
    validate(request)?;
    if lanes.is_empty() {
        return Err(BudgetOptimizerError::InvalidRequest(
            "lanes 不能为空".to_string(),
        ));
    }
    let total_budget_samples =
        (request.total_delay_budget_ms / 1000.0 * request.fs).floor() as usize;
    let other_stages_samples =
        (request.other_stages_delay_ms / 1000.0 * request.fs).ceil() as usize;
    if total_budget_samples <= other_stages_samples {
        return Err(BudgetOptimizerError::InvalidRequest(
            "总预算不足以覆盖其他阶段".to_string(),
        ));
    }
    let available_for_fir_samples = total_budget_samples - other_stages_samples;
    let mut candidates: Vec<CommonDelayCandidate> = Vec::new();
    let mut attempt_log: Vec<String> = Vec::new();
    let system_delays = system_delay_candidates(request, available_for_fir_samples)?;
    for &system_delay in &system_delays {
        if system_delay == 0 || system_delay > u32::MAX as usize {
            continue;
        }
        let lane_outcomes: Vec<std::result::Result<CommonDelayLaneCandidate, String>> =
            std::thread::scope(|scope| {
                let handles: Vec<_> = lanes
                    .iter()
                    .enumerate()
                    .map(|(lane_index, lane)| {
                        scope.spawn(move || {
                            best_lane_for_common_delay(
                                lane_index,
                                lane,
                                system_delay,
                                request,
                                total_budget_samples,
                                other_stages_samples,
                            )
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|handle| {
                        handle
                            .join()
                            .unwrap_or_else(|_| Err("lane 设计线程异常终止".to_string()))
                    })
                    .collect()
            });
        let mut lane_results: Vec<CommonDelayLaneCandidate> = Vec::with_capacity(lanes.len());
        let mut all_lanes_designed = true;
        for (lane_index, outcome) in lane_outcomes.into_iter().enumerate() {
            match outcome {
                Ok(c) => lane_results.push(c),
                Err(why) => {
                    attempt_log.push(format!("D_sys={system_delay} lane{lane_index}: {why}"));
                    all_lanes_designed = false;
                }
            }
        }
        if !all_lanes_designed || lane_results.is_empty() {
            continue;
        }
        let worst_lane_score = lane_results.iter().map(|c| c.score).fold(0.0f64, f64::max);
        let score_sum: f64 = lane_results.iter().map(|c| c.score).sum();
        let worst_actual = lane_results
            .iter()
            .map(|c| lanes[c.lane].peak + c.design.ringing.peak_index)
            .max()
            .unwrap_or(0);
        let actual_total_delay_ms =
            (other_stages_samples + worst_actual) as f64 / request.fs * 1000.0;
        let feasible = lane_results.iter().all(|c| c.feasible);
        candidates.push(CommonDelayCandidate {
            system_target_delay_samples: system_delay as u32,
            actual_total_delay_ms,
            lanes: lane_results,
            feasible,
            worst_lane_score,
            score_sum,
        });
    }
    if candidates.is_empty() {
        let detail = if attempt_log.is_empty() {
            "所有 D_sys 候选均为 0 或超出 u32".to_string()
        } else {
            attempt_log.join("；")
        };
        return Err(BudgetOptimizerError::NoDesign(format!(
            "没有共同系统延迟候选成功：{detail}"
        )));
    }
    let mut best_index = 0usize;
    for i in 1..candidates.len() {
        let a = &candidates[i];
        let b = &candidates[best_index];
        let better = if a.feasible != b.feasible {
            a.feasible
        } else if (a.worst_lane_score - b.worst_lane_score).abs() > 1e-12 {
            a.worst_lane_score < b.worst_lane_score
        } else if (a.score_sum - b.score_sum).abs() > 1e-12 {
            a.score_sum < b.score_sum
        } else {
            a.system_target_delay_samples < b.system_target_delay_samples
        };
        if better {
            best_index = i;
        }
    }
    let feasible = candidates[best_index].feasible;
    let selected = candidates[best_index].clone();
    Ok(CommonDelaySolution {
        total_delay_budget_ms: request.total_delay_budget_ms,
        total_budget_samples,
        other_stages_samples,
        available_for_fir_samples,
        feasible,
        selected,
        candidates,
    })
}

/// 一条因共同 D 设计不可行而退出支援的声道。
#[derive(Clone, Debug, PartialEq)]
pub struct SupportWithdrawal {
    pub lane: usize,
    pub role: ChannelRole,
    /// 退出原因：设计核错误，或最终候选的可行性/前振铃字段。
    pub reason: String,
}

/// 允许支援声道退让的一个共同系统目标延迟候选。
#[derive(Clone, Debug, PartialEq)]
pub struct SupportFallbackCandidate {
    /// 所有保留 lane 共用的系统目标延迟（samples，不含 other_stages）。
    pub system_target_delay_samples: u32,
    /// 保留参与设计的 lane 的最坏实际输出位置 + other_stages 换算（ms）。
    pub actual_total_delay_ms: f64,
    /// 保留的必需 lane（Main/Sub）与仍可行且参与支援的 lane。
    pub lanes: Vec<CommonDelayLaneCandidate>,
    pub withdrawn_supports: Vec<SupportWithdrawal>,
    pub required_lane_failures: usize,
    pub retained_support_count: usize,
    pub total_support_count: usize,
    pub support_retention_fraction: f64,
    pub feasible: bool,
    pub worst_lane_score: f64,
    pub score_sum: f64,
}

/// 支援声道退让的共同系统目标延迟搜索结果。
#[derive(Clone, Debug, PartialEq)]
pub struct SupportFallbackSolution {
    pub total_delay_budget_ms: f64,
    pub total_budget_samples: usize,
    pub other_stages_samples: usize,
    pub available_for_fir_samples: usize,
    pub feasible: bool,
    pub selected: SupportFallbackCandidate,
    pub candidates: Vec<SupportFallbackCandidate>,
}

/// 共同系统目标延迟下的支援声道退让原型。
///
/// 必需 lane（Main/Sub）必须取得可行设计；Support lane 若在该 D_sys 下没有设计或不可行，
/// 则以结构化原因退出该候选，不阻塞其余 lane。对所有候选重新按“可行优先→必需失败更少→
/// 保留支援更多→最差分数更低→总分更低→共同 D 更小”选择。
///
/// 边界：这里只做“退出参与设计的声道集合后重选共同 D_sys”，**没有**计算增益/声压重分配、
/// 没有改变其他 lane 的目标或幅度上限，也没有为退出支援的声道生成替代 FIR；退出声道在真实
/// 系统中如何静音/衰减必须由上层另行决策并报告。全部支援都不可行时返回 feasible=false
///（容量不足/残余），不会伪称成功。至少需要一条 Main/Sub 必需 lane。
pub fn design_with_common_delay_and_support_fallback(
    lanes: &[CommonDelayLaneInput<'_>],
    request: &BudgetMixedPhaseRequest,
) -> Result<SupportFallbackSolution, BudgetOptimizerError> {
    validate(request)?;
    if lanes.is_empty() {
        return Err(BudgetOptimizerError::InvalidRequest(
            "lanes 不能为空".to_string(),
        ));
    }
    let total_support_count = lanes
        .iter()
        .filter(|lane| lane.role == ChannelRole::Support)
        .count();
    if total_support_count == lanes.len() {
        return Err(BudgetOptimizerError::InvalidRequest(
            "支援退让至少需要一条必需 Main/Sub lane 作为必需覆盖".to_string(),
        ));
    }
    let total_budget_samples =
        (request.total_delay_budget_ms / 1000.0 * request.fs).floor() as usize;
    let other_stages_samples =
        (request.other_stages_delay_ms / 1000.0 * request.fs).ceil() as usize;
    if total_budget_samples <= other_stages_samples {
        return Err(BudgetOptimizerError::InvalidRequest(
            "总预算不足以覆盖其他阶段".to_string(),
        ));
    }
    let available_for_fir_samples = total_budget_samples - other_stages_samples;
    let mut candidates: Vec<SupportFallbackCandidate> = Vec::new();
    let mut attempt_log: Vec<String> = Vec::new();
    let system_delays = system_delay_candidates(request, available_for_fir_samples)?;
    for &system_delay in &system_delays {
        if system_delay == 0 || system_delay > u32::MAX as usize {
            continue;
        }
        let lane_outcomes: Vec<std::result::Result<CommonDelayLaneCandidate, String>> =
            std::thread::scope(|scope| {
                let handles: Vec<_> = lanes
                    .iter()
                    .enumerate()
                    .map(|(lane_index, lane)| {
                        scope.spawn(move || {
                            best_lane_for_common_delay(
                                lane_index,
                                lane,
                                system_delay,
                                request,
                                total_budget_samples,
                                other_stages_samples,
                            )
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|handle| {
                        handle
                            .join()
                            .unwrap_or_else(|_| Err("lane 设计线程异常终止".to_string()))
                    })
                    .collect()
            });
        let mut retained: Vec<CommonDelayLaneCandidate> = Vec::new();
        let mut withdrawn: Vec<SupportWithdrawal> = Vec::new();
        let mut required_failures = 0usize;
        let mut skip_candidate = false;
        for (lane_index, (lane, outcome)) in lanes.iter().zip(lane_outcomes).enumerate() {
            if lane.role == ChannelRole::Support {
                match outcome {
                    Ok(candidate) if candidate.feasible => retained.push(candidate),
                    Ok(candidate) => withdrawn.push(SupportWithdrawal {
                        lane: lane_index,
                        role: lane.role,
                        reason: format!(
                            "taps={} FIR D={} feasible=false: accepted={} passed={} pre_ringing_passed={} outside_window_peak_db={:?} outside_window_energy_db={:?} earliest_significant_ms={:?} score={:.3}",
                            candidate.taps,
                            candidate.fir_delay_samples,
                            candidate.design.accepted,
                            candidate.design.passed,
                            candidate.pre_ringing.passed,
                            candidate.pre_ringing.outside_window_peak_db,
                            candidate.pre_ringing.outside_window_energy_db,
                            candidate.pre_ringing.earliest_significant_ms,
                            candidate.score,
                        ),
                    }),
                    Err(why) => withdrawn.push(SupportWithdrawal {
                        lane: lane_index,
                        role: lane.role,
                        reason: why,
                    }),
                }
            } else {
                match outcome {
                    Ok(candidate) => {
                        if !candidate.feasible {
                            required_failures += 1;
                        }
                        retained.push(candidate);
                    }
                    Err(why) => {
                        attempt_log
                            .push(format!("必需 lane{lane_index} D_sys={system_delay}: {why}"));
                        skip_candidate = true;
                        break;
                    }
                }
            }
        }
        if skip_candidate || retained.is_empty() {
            continue;
        }
        let retained_support_count = retained
            .iter()
            .filter(|candidate| lanes[candidate.lane].role == ChannelRole::Support)
            .count();
        let capacity_ok = total_support_count == 0 || retained_support_count > 0;
        let feasible = required_failures == 0 && capacity_ok;
        let support_retention_fraction = if total_support_count == 0 {
            1.0
        } else {
            retained_support_count as f64 / total_support_count as f64
        };
        let worst_lane_score = retained.iter().map(|c| c.score).fold(0.0f64, f64::max);
        let score_sum: f64 = retained.iter().map(|c| c.score).sum();
        let worst_actual = retained
            .iter()
            .map(|c| lanes[c.lane].peak + c.design.ringing.peak_index)
            .max()
            .unwrap_or(0);
        let actual_total_delay_ms =
            (other_stages_samples + worst_actual) as f64 / request.fs * 1000.0;
        candidates.push(SupportFallbackCandidate {
            system_target_delay_samples: system_delay as u32,
            actual_total_delay_ms,
            lanes: retained,
            withdrawn_supports: withdrawn,
            required_lane_failures: required_failures,
            retained_support_count,
            total_support_count,
            support_retention_fraction,
            feasible,
            worst_lane_score,
            score_sum,
        });
    }
    if candidates.is_empty() {
        let detail = if attempt_log.is_empty() {
            "所有 D_sys 候选均为 0 或超出 u32".to_string()
        } else {
            attempt_log.join("；")
        };
        return Err(BudgetOptimizerError::NoDesign(format!(
            "没有必需的 Main/Sub lane 共同延迟候选成功：{detail}"
        )));
    }
    let mut best_index = 0usize;
    for i in 1..candidates.len() {
        let a = &candidates[i];
        let b = &candidates[best_index];
        let better = if a.feasible != b.feasible {
            a.feasible
        } else if a.required_lane_failures != b.required_lane_failures {
            a.required_lane_failures < b.required_lane_failures
        } else if a.retained_support_count != b.retained_support_count {
            a.retained_support_count > b.retained_support_count
        } else if (a.worst_lane_score - b.worst_lane_score).abs() > 1e-12 {
            a.worst_lane_score < b.worst_lane_score
        } else if (a.score_sum - b.score_sum).abs() > 1e-12 {
            a.score_sum < b.score_sum
        } else {
            a.system_target_delay_samples < b.system_target_delay_samples
        };
        if better {
            best_index = i;
        }
    }
    let feasible = candidates[best_index].feasible;
    let selected = candidates[best_index].clone();
    Ok(SupportFallbackSolution {
        total_delay_budget_ms: request.total_delay_budget_ms,
        total_budget_samples,
        other_stages_samples,
        available_for_fir_samples,
        feasible,
        selected,
        candidates,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mixed_phase::find_peak;

    fn flat_target() -> Vec<TargetPoint> {
        vec![TargetPoint::new(20.0, 0.0), TargetPoint::new(20_000.0, 0.0)]
    }

    fn impulse_response() -> Vec<f64> {
        let mut ir = vec![0.0; 4096];
        ir[512] = 1.0;
        ir
    }

    #[test]
    fn dirac_windows_match_recorded_roles() {
        assert_eq!(ChannelRole::Main.dirac_pre_ringing_window_ms(), 2.0);
        assert_eq!(ChannelRole::Support.dirac_pre_ringing_window_ms(), 5.0);
        assert_eq!(ChannelRole::Sub.dirac_pre_ringing_window_ms(), 15.0);
    }

    #[test]
    fn pre_ringing_measure_detects_energy_before_window() {
        let fs = 48_000.0;
        let mut coeffs = vec![0.0; 480];
        coeffs[400] = 1.0;
        coeffs[100] = 0.1;
        let r = measure_pre_ringing(&coeffs, fs, 2.0, -40.0);
        assert_eq!(r.peak_index, 400);
        assert!(!r.passed);
        let db = r.outside_window_peak_db.unwrap();
        assert!(db > -21.0 && db < -19.0, "db={db}");
        assert!(r.earliest_significant_ms.unwrap() > 6.0);
    }

    #[test]
    fn pre_ringing_measure_passes_when_only_inside_window() {
        let fs = 48_000.0;
        let mut coeffs = vec![0.0; 480];
        coeffs[400] = 1.0;
        coeffs[380] = 0.1;
        let r = measure_pre_ringing(&coeffs, fs, 2.0, -40.0);
        assert_eq!(r.peak_index, 400);
        assert!(r.passed, "window 外无显著旁瓣：{:?}", r);
        assert!(r.earliest_significant_ms.unwrap() < 2.0);
    }

    #[test]
    fn budget_request_rejects_other_stages_exceeding_budget() {
        let ir = impulse_response();
        let mut req = BudgetMixedPhaseRequest::new(
            30.0,
            vec![1024, 2048],
            [200.0, 16_000.0],
            ChannelRole::Main,
        );
        req.other_stages_delay_ms = 30.0;
        assert!(matches!(
            design_with_delay_budget(&ir, find_peak(&ir), &flat_target(), &req),
            Err(BudgetOptimizerError::InvalidRequest(_))
        ));
    }

    #[test]
    fn impulse_design_finds_feasible_candidate_with_explicit_budget() {
        let ir = impulse_response();
        let mut req = BudgetMixedPhaseRequest::new(
            30.0,
            vec![1024, 2048],
            [200.0, 16_000.0],
            ChannelRole::Main,
        );
        req.delay_fractions = vec![1.0, 0.75];
        req.phase_budget_fractions = vec![1.0, 0.75];
        let sol = design_with_delay_budget(&ir, find_peak(&ir), &flat_target(), &req)
            .expect("impulse must design");
        assert!(!sol.candidates.is_empty());
        assert!(
            sol.selected.total_delay_ms <= 30.000_001,
            "total={}",
            sol.selected.total_delay_ms
        );
        assert_eq!(sol.total_budget_samples, 1440);
        assert!(
            sol.feasible,
            "impulse design should satisfy constraints: selected={:?}",
            sol.selected.pre_ringing
        );
        assert!(sol.selected.pre_ringing.passed);
        assert!(sol.selected.design.predicted.band_mag_rms_db < 0.2);
    }

    #[test]
    fn larger_budget_can_be_requested_and_report_uses_actual_peak() {
        let ir = impulse_response();
        let mut req = BudgetMixedPhaseRequest::new(
            200.0,
            vec![4096, 8192],
            [200.0, 16_000.0],
            ChannelRole::Main,
        );
        req.delay_fractions = vec![0.5];
        req.phase_budget_fractions = vec![0.75];
        let sol = design_with_delay_budget(&ir, find_peak(&ir), &flat_target(), &req)
            .expect("200ms impulse must design");
        assert_eq!(sol.total_budget_samples, 9600);
        assert!(sol.selected.total_delay_ms <= 200.0 + 1e-9);
        assert!(sol.selected.design.ringing.peak_index <= sol.total_budget_samples);
    }
    #[test]
    fn common_delay_candidates_share_one_system_target_across_lanes() {
        let mut a = vec![0.0; 4096];
        a[100] = 1.0;
        let mut b = vec![0.0; 4096];
        b[200] = 1.0;
        let target = flat_target();
        let mut req =
            BudgetMixedPhaseRequest::new(60.0, vec![2048], [200.0, 16_000.0], ChannelRole::Main);
        req.delay_fractions = vec![0.75, 0.5];
        req.phase_budget_fractions = vec![0.75];
        let lanes = [
            CommonDelayLaneInput {
                ir: &a,
                peak: 100,
                target: &target,
                role: ChannelRole::Main,
            },
            CommonDelayLaneInput {
                ir: &b,
                peak: 200,
                target: &target,
                role: ChannelRole::Main,
            },
        ];
        let sol = design_with_common_delay_budget(&lanes, &req).expect("common delay design");
        assert!(!sol.candidates.is_empty());
        for candidate in &sol.candidates {
            assert_eq!(candidate.lanes.len(), 2);
            for lane in &candidate.lanes {
                assert_eq!(
                    lane.fir_delay_samples as usize + lanes[lane.lane].peak,
                    candidate.system_target_delay_samples as usize,
                    "每 lane 的 FIR D 必须由同一系统目标延迟减去各自 IR 峰得到"
                );
                assert_eq!(lane.phase_budget_fraction, 0.75);
            }
        }
        assert!(sol.selected.system_target_delay_samples > 0);
        assert!(
            sol.feasible,
            "synthetic impulse common-D should be feasible: {:?}",
            sol.selected
                .lanes
                .iter()
                .map(|l| (&l.pre_ringing, l.design.accepted, l.design.passed, l.score))
                .collect::<Vec<_>>()
        );
        assert!(sol.selected.actual_total_delay_ms <= 60.0 + 1e-6);
    }

    #[test]
    fn common_delay_reports_no_design_when_target_cannot_cover_lane_peaks() {
        let a = impulse_response();
        let b = impulse_response();
        let target = flat_target();
        let mut req =
            BudgetMixedPhaseRequest::new(60.0, vec![2048], [200.0, 16_000.0], ChannelRole::Main);
        req.delay_fractions = vec![0.01];
        let lanes = [
            CommonDelayLaneInput {
                ir: &a,
                peak: 512,
                target: &target,
                role: ChannelRole::Main,
            },
            CommonDelayLaneInput {
                ir: &b,
                peak: 512,
                target: &target,
                role: ChannelRole::Main,
            },
        ];
        let result = design_with_common_delay_budget(&lanes, &req);
        assert!(matches!(result, Err(BudgetOptimizerError::NoDesign(_))));
    }
    #[test]
    fn support_fallback_retains_feasible_supports_and_withdraws_blocked_support() {
        let mut main_ir = vec![0.0; 4096];
        main_ir[100] = 1.0;
        let mut good_support = vec![0.0; 4096];
        good_support[200] = 1.0;
        let mut blocked_support = vec![0.0; 4096];
        blocked_support[1439] = 1.0;
        let target = flat_target();
        let mut req =
            BudgetMixedPhaseRequest::new(60.0, vec![2048], [200.0, 16_000.0], ChannelRole::Main);
        req.delay_fractions = vec![0.5];
        req.phase_budget_fractions = vec![0.75];
        let lanes = [
            CommonDelayLaneInput {
                ir: &main_ir,
                peak: 100,
                target: &target,
                role: ChannelRole::Main,
            },
            CommonDelayLaneInput {
                ir: &good_support,
                peak: 200,
                target: &target,
                role: ChannelRole::Support,
            },
            CommonDelayLaneInput {
                ir: &blocked_support,
                peak: 1000,
                target: &target,
                role: ChannelRole::Support,
            },
        ];
        let sol =
            design_with_common_delay_and_support_fallback(&lanes, &req).expect("fallback solution");
        assert!(
            sol.feasible,
            "main + one feasible support should be feasible"
        );
        assert_eq!(sol.selected.required_lane_failures, 0);
        assert_eq!(sol.selected.total_support_count, 2);
        assert_eq!(sol.selected.retained_support_count, 1);
        assert!((sol.selected.support_retention_fraction - 0.5).abs() < 1e-12);
        let kept: Vec<usize> = sol.selected.lanes.iter().map(|c| c.lane).collect();
        assert_eq!(kept, vec![0, 1]);
        for lane in &sol.selected.lanes {
            assert_eq!(
                lane.fir_delay_samples as usize + lanes[lane.lane].peak,
                sol.selected.system_target_delay_samples as usize
            );
        }
        assert_eq!(sol.selected.withdrawn_supports.len(), 1);
        let withdrawn = &sol.selected.withdrawn_supports[0];
        assert_eq!(withdrawn.lane, 2);
        assert_eq!(withdrawn.role, ChannelRole::Support);
        assert!(!withdrawn.reason.is_empty());
    }

    #[test]
    fn support_fallback_reports_infeasible_when_no_support_can_remain() {
        let mut main_ir = vec![0.0; 4096];
        main_ir[100] = 1.0;
        let mut blocked_support = vec![0.0; 4096];
        blocked_support[1439] = 1.0;
        let target = flat_target();
        let mut req =
            BudgetMixedPhaseRequest::new(60.0, vec![2048], [200.0, 16_000.0], ChannelRole::Main);
        req.delay_fractions = vec![0.5];
        req.phase_budget_fractions = vec![0.75];
        let lanes = [
            CommonDelayLaneInput {
                ir: &main_ir,
                peak: 100,
                target: &target,
                role: ChannelRole::Main,
            },
            CommonDelayLaneInput {
                ir: &blocked_support,
                peak: 1000,
                target: &target,
                role: ChannelRole::Support,
            },
        ];
        let sol =
            design_with_common_delay_and_support_fallback(&lanes, &req).expect("residual solution");
        assert!(
            !sol.feasible,
            "main feasible but no support remains must be infeasible, not success"
        );
        assert_eq!(sol.selected.required_lane_failures, 0);
        assert_eq!(sol.selected.retained_support_count, 0);
        assert_eq!(sol.selected.total_support_count, 1);
        assert_eq!(sol.selected.withdrawn_supports.len(), 1);
        assert_eq!(sol.selected.lanes.len(), 1);
    }

    #[test]
    fn support_fallback_requires_a_required_lane() {
        let ir = impulse_response();
        let target = flat_target();
        let req =
            BudgetMixedPhaseRequest::new(60.0, vec![2048], [200.0, 16_000.0], ChannelRole::Support);
        let lanes = [CommonDelayLaneInput {
            ir: &ir,
            peak: 512,
            target: &target,
            role: ChannelRole::Support,
        }];
        let result = design_with_common_delay_and_support_fallback(&lanes, &req);
        assert!(matches!(
            result,
            Err(BudgetOptimizerError::InvalidRequest(_))
        ));
    }

    #[test]
    fn absolute_system_delay_candidates_can_replace_ratio_grid() {
        let mut a = vec![0.0; 4096];
        a[100] = 1.0;
        let mut b = vec![0.0; 4096];
        b[200] = 1.0;
        let target = flat_target();
        let mut req =
            BudgetMixedPhaseRequest::new(60.0, vec![2048], [200.0, 16_000.0], ChannelRole::Main);
        req.delay_fractions.clear();
        req.system_delay_candidates_samples = vec![700];
        req.phase_budget_fractions = vec![0.75];
        let lanes = vec![
            CommonDelayLaneInput {
                ir: &a,
                peak: 100,
                target: &target,
                role: ChannelRole::Main,
            },
            CommonDelayLaneInput {
                ir: &b,
                peak: 200,
                target: &target,
                role: ChannelRole::Support,
            },
        ];
        let sol =
            design_with_common_delay_budget(&lanes, &req).expect("absolute candidate designs");
        assert_eq!(sol.selected.system_target_delay_samples, 700);
        assert!(sol.feasible);
        assert_eq!(sol.candidates.len(), 1);
        for lane in &sol.selected.lanes {
            let branch_peak = lanes[lane.lane].peak;
            assert_eq!(lane.fir_delay_samples as usize + branch_peak, 700);
            assert_eq!(branch_peak + lane.design.ringing.peak_index, 700);
        }
    }

    #[test]
    fn invalid_absolute_system_delay_candidates_are_rejected() {
        let ir = impulse_response();
        let target = flat_target();
        for invalid in [0usize, (u32::MAX as usize).checked_add(1).unwrap()] {
            let mut req = BudgetMixedPhaseRequest::new(
                60.0,
                vec![2048],
                [200.0, 16_000.0],
                ChannelRole::Main,
            );
            req.delay_fractions.clear();
            req.system_delay_candidates_samples = vec![invalid];
            let err = design_with_delay_budget(&ir, find_peak(&ir), &target, &req)
                .expect_err("invalid absolute candidate must fail closed");
            assert!(
                matches!(err, BudgetOptimizerError::InvalidRequest(_)),
                "invalid candidate {invalid} must be invalid_request, got {err:?}"
            );
        }
        let mut empty =
            BudgetMixedPhaseRequest::new(60.0, vec![2048], [200.0, 16_000.0], ChannelRole::Main);
        empty.delay_fractions.clear();
        let err = design_with_delay_budget(&ir, find_peak(&ir), &target, &empty)
            .expect_err("empty delay candidate set must fail closed");
        assert!(matches!(err, BudgetOptimizerError::InvalidRequest(_)));
    }
}
