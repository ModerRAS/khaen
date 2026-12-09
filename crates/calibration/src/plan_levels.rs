//! 从已编译方案（plan ABI v3）推出预测带域电平 —— 闭环复测的 predicted 侧。
//!
//! # 口径
//!
//! 预测值 = 每个保护项（lane）的 `gain_db` + 该 lane 全部 PEQ biquad 的级联幅度（dB）
//! + 该 lane 的 crossover FIR 幅度（dB，|Σ h[n] e^{-jωn}|；未给 FIR 的 lane 记 0 dB），
//! 在给定 1/3 oct 中心频率处取值。biquad 差分方程：
//! `y[n] = b0*x[n] + b1*x[n-1] + b2*x[n-2] - a1*y[n-1] - a2*y[n-2]`，
//! 因此稳态频响为 `(b0 + b1*z^-1 + b2*z^-2) / (1 + a1*z^-1 + a2*z^-2)`。
//!
//! # 诚实边界
//!
//! - 只覆盖保护段（PEQ + 每 lane 增益）与 crossover 的每 lane FIR；内容布局 / 矩阵 /
//!   路由必须是恒等段。非恒等时**不再是"算不出来"的硬错误**：[`predict_levels`]
//!   返回 [`PredictedLevels::NotPredictable`] 并给出分原因码，调用方据此显示
//!   "暂不支持交叉路由 / 未路由"，而不是悄悄少算。[`predicted_levels`] 是它的
//!   薄包装：非恒等时仍返回 E_PLAN_LEVELS_PLAN，既有调用方行为不变。
//! - FIR 只按幅度计算：冲激响应的因果群延迟不改变幅度响应，但真机对相/对齐需要另行处理。
//! - 预测是**相对频响**（0 dB = 方案外无滤波），不含房间、单元与麦克风响应；
//!   实测侧必须用同一参考归一化（实测带电平 - 实测参考电平）后再喂闭环对账。
//! - 测点名来自 lane 序号（L00 / L01 / ...），因为方案文件里没有测点名字；
//!   实测文件必须使用同一命名才能对齐。
//! - 保护项的延迟与极性、FIR 的群延迟都不改变幅度响应，因此不参与幅度预测。

use khaen_core::plan::{ContentSection, MatrixSection, PeqSection, Plan, RoutingSection};
use khaen_core::rt::SAMPLE_RATES_HZ;

use crate::closed_loop::{BandLevel, LevelSet, PointLevels};

/// 工具名（诊断/交接用）。
pub const TOOL_NAME: &str = "khaen-plan-levels";

/// 输入错误：频带中心列表非法。
pub const BAD_INPUT: &str = "E_PLAN_LEVELS_INPUT";
/// 配置错误：频带中心列表为空。
pub const CONFIG: &str = "E_PLAN_LEVELS_CONFIG";
/// 方案错误：采样率不支持、保护段缺失/不完整、非恒等段、非有限系数。
pub const PLAN: &str = "E_PLAN_LEVELS_PLAN";

/// 默认 1/3 oct 中心频率（25 Hz - 20 kHz，30 带）。
pub const DEFAULT_CENTERS_HZ: [f64; 30] = [
    25.0, 31.5, 40.0, 50.0, 63.0, 80.0, 100.0, 125.0, 160.0, 200.0, 250.0, 315.0, 400.0, 500.0,
    630.0, 800.0, 1000.0, 1250.0, 1600.0, 2000.0, 2500.0, 3150.0, 4000.0, 5000.0, 6300.0, 8000.0,
    10000.0, 12500.0, 16000.0, 20000.0,
];

/// 预测电平错误（稳定码 + 人读消息）。
#[derive(Clone, Debug, PartialEq)]
pub struct PlanLevelsError {
    code: &'static str,
    message: String,
}

impl PlanLevelsError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// 稳定错误码。
    pub fn code(&self) -> &'static str {
        self.code
    }

    /// 人读消息。
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for PlanLevelsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for PlanLevelsError {}

/// 预测电平的两种结果：能算，或者能明确说出为什么不能算。
#[derive(Clone, Debug, PartialEq)]
pub enum PredictedLevels {
    /// 内容布局 / 矩阵 / 路由都是恒等段，逐 lane 预测成立。
    Levels(LevelSet),
    /// 方案结构合法，但上述某段不是恒等段，逐 lane 预测不成立。
    NotPredictable(NotPredictable),
}

/// 不能预测的稳定原因；同一个方案可能同时命中多条。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotPredictableReason {
    /// 内容段 folds 为空：没有任何内容声道路由到任何 lane，全部 lane 会静音。
    NoContentRouting,
    /// 内容段 folds 非恒等：存在交叉路由，单个 lane 的电平不再由单路决定。
    CrossRouting,
    /// 矩阵段非恒等。
    MatrixNotIdentity,
    /// 路由段非恒等。
    RoutingNotIdentity,
}

impl NotPredictableReason {
    /// 稳定原因码（UI / 报告据此区分提示语）。
    pub fn code(self) -> &'static str {
        match self {
            Self::NoContentRouting => "E_PLAN_LEVELS_NO_CONTENT_ROUTING",
            Self::CrossRouting => "E_PLAN_LEVELS_CROSS_ROUTING",
            Self::MatrixNotIdentity => "E_PLAN_LEVELS_MATRIX_NOT_IDENTITY",
            Self::RoutingNotIdentity => "E_PLAN_LEVELS_ROUTING_NOT_IDENTITY",
        }
    }

    /// 命中的方案段：content / matrix / routing。
    pub fn section(self) -> &'static str {
        match self {
            Self::NoContentRouting | Self::CrossRouting => "content",
            Self::MatrixNotIdentity => "matrix",
            Self::RoutingNotIdentity => "routing",
        }
    }

    /// 人读说明。
    pub fn message(self) -> &'static str {
        match self {
            Self::NoContentRouting => {
                "no content channel is routed to any lane (empty folds): every lane would be silent"
            }
            Self::CrossRouting => {
                "content folds are not identity (cross routing): a lane level is no longer decided by one content channel"
            }
            Self::MatrixNotIdentity => {
                "plan matrix section is not identity; predicted levels only cover protection PEQ"
            }
            Self::RoutingNotIdentity => {
                "plan routing section is not identity; predicted levels only cover protection PEQ"
            }
        }
    }
}

/// “不可预测”的完整说明：原因非空，按 content → matrix → routing 顺序。
#[derive(Clone, Debug, PartialEq)]
pub struct NotPredictable {
    reasons: Vec<NotPredictableReason>,
}

impl NotPredictable {
    /// 命中的原因（非空）。
    pub fn reasons(&self) -> &[NotPredictableReason] {
        &self.reasons
    }

    /// 稳定原因码列表。
    pub fn codes(&self) -> Vec<&'static str> {
        self.reasons.iter().map(|reason| reason.code()).collect()
    }

    /// 命中的方案段（去重，保持 content → matrix → routing 顺序）。
    pub fn sections(&self) -> Vec<&'static str> {
        let mut sections: Vec<&'static str> = Vec::new();
        for reason in &self.reasons {
            let section = reason.section();
            if !sections.contains(&section) {
                sections.push(section);
            }
        }
        sections
    }

    /// 人读说明；多条原因以 "; " 连接。
    pub fn message(&self) -> String {
        self.reasons
            .iter()
            .map(|reason| reason.message())
            .collect::<Vec<_>>()
            .join("; ")
    }
}

impl std::fmt::Display for NotPredictable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.message())
    }
}

/// 从方案推出每个 lane 的预测带域电平（中心频率升序）。
///
/// `centers_hz` 必须非空、有限、严格升序、两两不同，且全部低于 Nyquist 频率；
/// 返回的 LevelSet 采样率取自方案，测点按 lane 升序，名字为 L00 / L01 / ...
///
/// 这是 [`predict_levels`] 的薄包装：内容布局 / 矩阵 / 路由不是恒等段时，仍按旧口径
/// 返回 `E_PLAN_LEVELS_PLAN`，既有调用方（闭环 / 离线作业 / CLI）行为不变。
pub fn predicted_levels(plan: &Plan, centers_hz: &[f64]) -> Result<LevelSet, PlanLevelsError> {
    match predict_levels(plan, centers_hz)? {
        PredictedLevels::Levels(levels) => Ok(levels),
        PredictedLevels::NotPredictable(reason) => {
            Err(PlanLevelsError::new(PLAN, reason.message()))
        }
    }
}

/// 从方案推出每个 lane 的预测带域电平，并把“段非恒等”作为正常返回值而不是错误。
///
/// 真错误（采样率不支持、频带非法、protection 缺失 / 不完整、系数非有限）仍是 `Err`；
/// 只有内容布局 / 矩阵 / 路由不是恒等段这一种情况返回
/// [`PredictedLevels::NotPredictable`]，让调用方显示“暂不支持交叉路由 / 未路由”。
pub fn predict_levels(plan: &Plan, centers_hz: &[f64]) -> Result<PredictedLevels, PlanLevelsError> {
    if !SAMPLE_RATES_HZ.contains(&plan.sample_rate) {
        return Err(PlanLevelsError::new(
            PLAN,
            format!(
                "unsupported plan sample rate {} Hz (supported: 48000 / 96000)",
                plan.sample_rate
            ),
        ));
    }
    let sample_rate_hz = f64::from(plan.sample_rate);
    validate_centers(centers_hz, sample_rate_hz)?;

    let protection = plan.protection.as_ref().ok_or_else(|| {
        PlanLevelsError::new(PLAN, "plan has no protection section (nothing to predict)")
    })?;
    let lanes = usize::from(protection.lanes);
    if lanes == 0 {
        return Err(PlanLevelsError::new(PLAN, "plan protection has zero lanes"));
    }
    let fir_by_lane = crossover_filters_by_lane(plan, lanes)?;
    // 走到这里方案结构已经合法；剩下的只是"段是否恒等"这一语义边界。
    // 它不是错误，而是"逐 lane 预测这个前提不成立"，因此走正常返回值。
    let reasons = non_identity_reasons(plan);
    if !reasons.is_empty() {
        return Ok(PredictedLevels::NotPredictable(NotPredictable { reasons }));
    }
    let mut per_lane: Vec<Option<Vec<f64>>> = vec![None; lanes];
    for entry in &protection.entries {
        let lane = usize::from(entry.lane);
        if lane >= lanes {
            return Err(PlanLevelsError::new(
                PLAN,
                format!(
                    "protection entry references lane {} but plan declares {} lanes",
                    entry.lane, lanes
                ),
            ));
        }
        if per_lane[lane].is_some() {
            return Err(PlanLevelsError::new(
                PLAN,
                format!("duplicate protection entry for lane {}", entry.lane),
            ));
        }
        if !entry.gain_db.is_finite() {
            return Err(PlanLevelsError::new(
                PLAN,
                format!("lane {} gain_db is not finite", entry.lane),
            ));
        }
        let mut values = Vec::with_capacity(centers_hz.len());
        for &center_hz in centers_hz {
            let peq_db = cascade_magnitude_db(&entry.peq, center_hz, sample_rate_hz);
            let fir_db = match fir_by_lane[lane].as_deref() {
                Some(coeffs) => fir_magnitude_db(coeffs, center_hz, sample_rate_hz)?,
                None => 0.0,
            };
            let value = f64::from(entry.gain_db) + peq_db + fir_db;
            if !value.is_finite() {
                return Err(PlanLevelsError::new(
                    PLAN,
                    format!(
                        "lane {} predicted level at {center_hz} Hz is not finite",
                        entry.lane
                    ),
                ));
            }
            values.push(value);
        }
        per_lane[lane] = Some(values);
    }
    let mut points = Vec::with_capacity(lanes);
    for (lane, values) in per_lane.iter().enumerate() {
        let values = values.as_ref().ok_or_else(|| {
            PlanLevelsError::new(
                PLAN,
                format!(
                    "plan protection is missing lane {} (predicted levels need every lane covered)",
                    lane
                ),
            )
        })?;
        points.push(PointLevels {
            name: lane_name(lane),
            bands: values
                .iter()
                .zip(centers_hz.iter())
                .map(|(&level_db, &center_hz)| BandLevel {
                    center_hz,
                    level_db: Some(level_db),
                })
                .collect(),
        });
    }
    Ok(PredictedLevels::Levels(LevelSet {
        sample_rate_hz,
        points,
    }))
}

/// lane 序号到测点名：L00 / L01 / ...
pub fn lane_name(lane: usize) -> String {
    format!("L{lane:02}")
}

fn validate_centers(centers_hz: &[f64], sample_rate_hz: f64) -> Result<(), PlanLevelsError> {
    if centers_hz.is_empty() {
        return Err(PlanLevelsError::new(
            CONFIG,
            "band centers must not be empty",
        ));
    }
    let nyquist = sample_rate_hz / 2.0;
    let mut previous: Option<f64> = None;
    for &center_hz in centers_hz {
        if !center_hz.is_finite() || center_hz <= 0.0 {
            return Err(PlanLevelsError::new(
                BAD_INPUT,
                format!("band center {center_hz} Hz must be a finite value > 0"),
            ));
        }
        if center_hz >= nyquist {
            return Err(PlanLevelsError::new(
                BAD_INPUT,
                format!("band center {center_hz} Hz must be below Nyquist {nyquist} Hz"),
            ));
        }
        if let Some(previous) = previous {
            if center_hz <= previous {
                return Err(PlanLevelsError::new(
                    BAD_INPUT,
                    format!(
                        "band centers must be strictly ascending and unique: {} after {previous}",
                        center_hz
                    ),
                ));
            }
        }
        previous = Some(center_hz);
    }
    Ok(())
}

/// 逐段判定内容布局 / 矩阵 / 路由是否恒等；返回命中的原因（空 = 全部恒等）。
/// crossover 的每 lane FIR 不参与这个判定，它计入预测本身（见 crossover_filters_by_lane）。
fn non_identity_reasons(plan: &Plan) -> Vec<NotPredictableReason> {
    let mut reasons = Vec::new();
    if let Some(content) = plan.content.as_ref() {
        match content_routing(content) {
            ContentRouting::Identity => {}
            ContentRouting::EmptyFolds => reasons.push(NotPredictableReason::NoContentRouting),
            ContentRouting::Crossed => reasons.push(NotPredictableReason::CrossRouting),
        }
    }
    if let Some(matrix) = plan.matrix.as_ref() {
        if !matrix_is_identity(matrix) {
            reasons.push(NotPredictableReason::MatrixNotIdentity);
        }
    }
    if let Some(routing) = plan.routing.as_ref() {
        if !routing_is_identity(routing) {
            reasons.push(NotPredictableReason::RoutingNotIdentity);
        }
    }
    reasons
}

/// 内容段的三种形态；空 folds 与交叉路由要分开报，因为它们对"静音"与"算不准"
/// 是两种完全不同的后果，UI 提示也不一样。
enum ContentRouting {
    /// folds 为空：没有任何内容声道路由到任何 lane。
    EmptyFolds,
    /// 严格恒等：第 i 条 fold 恰是 {i, i, 1.0}，且条数等于输入声道数。
    Identity,
    /// 其余（交叉路由、增益非 1、声道数对不上）。
    Crossed,
}

fn content_routing(content: &ContentSection) -> ContentRouting {
    if content.folds.is_empty() {
        return ContentRouting::EmptyFolds;
    }
    let is_identity = content.in_channels == content.out_lanes
        && usize::from(content.in_channels) == content.folds.len()
        && content.folds.iter().enumerate().all(|(index, fold)| {
            usize::from(fold.src) == index
                && usize::from(fold.dst) == index
                && (fold.gain - 1.0).abs() <= 1e-12
        });
    if is_identity {
        ContentRouting::Identity
    } else {
        ContentRouting::Crossed
    }
}

/// 取出每 lane 的 crossover FIR（未出现的 lane = 恒等）；校验引用/重复/系数有限。
fn crossover_filters_by_lane(
    plan: &Plan,
    lanes: usize,
) -> Result<Vec<Option<Vec<f32>>>, PlanLevelsError> {
    let mut by_lane: Vec<Option<Vec<f32>>> = vec![None; lanes];
    let Some(crossover) = plan.crossover.as_ref() else {
        return Ok(by_lane);
    };
    for filter in &crossover.filters {
        let lane = usize::from(filter.lane);
        if lane >= lanes {
            return Err(PlanLevelsError::new(
                PLAN,
                format!(
                    "crossover filter references lane {} but plan declares {lanes} lanes",
                    filter.lane
                ),
            ));
        }
        if by_lane[lane].is_some() {
            return Err(PlanLevelsError::new(
                PLAN,
                format!("duplicate crossover filter for lane {}", filter.lane),
            ));
        }
        if filter.coeffs.is_empty() {
            return Err(PlanLevelsError::new(
                PLAN,
                format!("crossover lane {} has no FIR taps", filter.lane),
            ));
        }
        if let Some(index) = filter.coeffs.iter().position(|value| !value.is_finite()) {
            return Err(PlanLevelsError::new(
                PLAN,
                format!("crossover lane {} tap {index} is not finite", filter.lane),
            ));
        }
        by_lane[lane] = Some(filter.coeffs.clone());
    }
    Ok(by_lane)
}

/// 单 lane crossover FIR 在 freq_hz 处的幅度（dB）：|Σ h[n] e^{-jωn}|。
fn fir_magnitude_db(
    coeffs: &[f32],
    freq_hz: f64,
    sample_rate_hz: f64,
) -> Result<f64, PlanLevelsError> {
    let omega = 2.0 * std::f64::consts::PI * freq_hz / sample_rate_hz;
    let mut re = 0.0;
    let mut im = 0.0;
    for (index, &value) in coeffs.iter().enumerate() {
        let phase = omega * index as f64;
        let value = f64::from(value);
        re += value * phase.cos();
        im -= value * phase.sin();
    }
    let magnitude = re.hypot(im);
    if !magnitude.is_finite() || magnitude <= 0.0 {
        return Err(PlanLevelsError::new(
            PLAN,
            format!("crossover FIR has zero or non-finite response at {freq_hz} Hz"),
        ));
    }
    Ok(20.0 * magnitude.log10())
}
fn matrix_is_identity(matrix: &MatrixSection) -> bool {
    let lanes = usize::from(matrix.rows);
    if usize::from(matrix.cols) != lanes
        || matrix.decimation != 1
        || matrix.interpolation != 1
        || matrix.taps != 1
    {
        return false;
    }
    if matrix.coeffs.len() != lanes * lanes {
        return false;
    }
    matrix.coeffs.iter().enumerate().all(|(index, &value)| {
        let row = index / lanes;
        let column = index % lanes;
        let expected = if row == column { 1.0 } else { 0.0 };
        (value - expected).abs() <= 1e-12
    })
}

fn routing_is_identity(routing: &RoutingSection) -> bool {
    let lanes = routing.routes.len();
    usize::from(routing.dac_channels) == lanes
        && routing
            .routes
            .iter()
            .enumerate()
            .all(|(index, &(lane, dac))| usize::from(lane) == index && usize::from(dac) == index)
}

/// biquad 级联在 freq_hz 处的幅度（dB）。
fn cascade_magnitude_db(peq: &[PeqSection], freq_hz: f64, sample_rate_hz: f64) -> f64 {
    let omega = 2.0 * std::f64::consts::PI * freq_hz / sample_rate_hz;
    // z^-1 = e^{-j w}
    let (z1_im, z2_im) = (-omega.sin(), -(2.0 * omega).sin());
    let (z1_re, z2_re) = (omega.cos(), (2.0 * omega).cos());
    let mut total_db = 0.0;
    for section in peq {
        let b0 = f64::from(section.b0);
        let b1 = f64::from(section.b1);
        let b2 = f64::from(section.b2);
        let a1 = f64::from(section.a1);
        let a2 = f64::from(section.a2);
        let num_re = b0 + b1 * z1_re + b2 * z2_re;
        let num_im = b1 * z1_im + b2 * z2_im;
        let den_re = 1.0 + a1 * z1_re + a2 * z2_re;
        let den_im = a1 * z1_im + a2 * z2_im;
        let num_mag = num_re.hypot(num_im);
        let den_mag = den_re.hypot(den_im);
        if !num_mag.is_finite() || !den_mag.is_finite() || den_mag == 0.0 {
            return f64::NAN;
        }
        total_db += 20.0 * (num_mag / den_mag).log10();
    }
    total_db
}
