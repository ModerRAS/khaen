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
//! - 只覆盖保护段（PEQ + 每 lane 增益）与 crossover 的每 lane FIR。
//! - **校准只关心输出通道，不管输入怎么连**：内容布局（folds）非恒等、路由（lane→DAC）
//!   非一一对应，都**不是错误**。folds 由显式的 [`ExcitationAssumption`] 吸收
//!   （声明"假设输入是什么"并随结果返回），路由只产出非致命的 [`PredictionNote`]。
//! - 唯一仍然算不出来的是**矩阵段非恒等**：那是 lane→lane 的混音，单个 lane 的电平
//!   真的由别的 lane 决定，不是换个激励假设就能吸收的。[`predicted_levels`] 是默认
//!   激励假设下的薄包装，既有调用方（闭环 / 离线作业 / CLI）行为不变。
//! - FIR 只按幅度计算：冲激响应的因果群延迟不改变幅度响应，但真机对相/对齐需要另行处理。
//! - 预测是**相对频响**（0 dB = 方案外无滤波），不含房间、单元与麦克风响应；
//!   实测侧必须用同一参考归一化（实测带电平 - 实测参考电平）后再喂闭环对账。
//! - 测点名来自 lane 序号（L00 / L01 / ...），因为方案文件里没有测点名字；
//!   实测文件必须使用同一命名才能对齐。
//! - 保护项的延迟与极性、FIR 的群延迟都不改变幅度响应，因此不参与幅度预测。

use khaen_core::plan::{MatrixSection, PeqSection, Plan, RoutingSection};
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

/// 激励假设：预测电平必须声明"假设输入是什么"，否则那个数字没法解释。
///
/// 校准只关心输出通道，输入到输出怎么连不该让它报错；但"假设了什么激励"必须显式
/// 声明并随结果返回。默认 = 每个 lane 各自被独立激励到 0 dBFS 参考电平。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ExcitationAssumption {
    /// 每个内容声道的参考电平（dBFS）。默认 `0.0` = 满刻度粉噪（频谱平坦）。
    ///
    /// 对**相对**预测它只是一个整体平移，不改变任何跨 lane 的比较；
    /// 保留这个字段是为了让报告能写明"这些 dB 是相对多少 dBFS 的激励"。
    pub channel_dbfs: f64,
    /// 多个内容声道折到同一 lane 时按什么方式叠加。
    pub fold_summing: FoldSumming,
}

impl Default for ExcitationAssumption {
    fn default() -> Self {
        Self {
            channel_dbfs: 0.0,
            fold_summing: FoldSumming::IgnoreFolds,
        }
    }
}

/// 内容声道折到同一 lane 时的叠加口径。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FoldSumming {
    /// 不做 fold 加权：每个 lane 各自被独立激励到参考电平。
    ///
    /// **默认值，也是校准的实际做法**——一次只响一只喇叭（solo 一个内容声道）。
    /// solo 时只有一个 fold 项非零，相干与非相干叠加算出的结果完全相同，
    /// 所以 ±3 dB 那个歧义在校准场景根本不发生；它只在"多内容声道同时播放"的
    /// 预测里才有意义，那时由调用方显式选。内容段没有 folds 时也走这个口径。
    IgnoreFolds,
    /// 相干叠加：多个内容声道承载同一信号，按幅度相加（`|Σg|`）。
    Coherent,
    /// 非相干叠加：多个内容声道承载互不相关的信号（粉噪），按功率相加（`√Σg²`）。
    Incoherent,
}

/// 预测结果里的非致命观察：不影响数字本身，但使用者必须知道。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PredictionNote {
    /// 内容段 folds 为空：**没有任何内容声道能到达任何 lane**，这个方案播放时全是静音，
    /// 实测只会读到本底。预测仍会算（给出滤波链本身的响应），但调用方必须先知道这一点——
    /// 它和「有交叉路由、电平按假设加权」是两件事，不能合并成一个笼统的提示。
    ///
    /// 出厂初始态就是空表，所以这**不是错误**；daemon 会在校准作业启动前拦。
    NoContentRouting,
    /// 路由不是一一对应（有 lane 没落到任何 DAC，或多个 lane 落到同一个 DAC）：
    /// 逐 lane 的电平不受影响，但"预测的 lane"和"实测的输出通道"不再一一对应。
    RoutingNotOneToOne,
}

impl PredictionNote {
    /// 稳定提示码。
    pub fn code(self) -> &'static str {
        match self {
            Self::NoContentRouting => "W_PLAN_LEVELS_NO_CONTENT_ROUTING",
            Self::RoutingNotOneToOne => "W_PLAN_LEVELS_ROUTING_NOT_ONE_TO_ONE",
        }
    }

    /// 人读说明。
    pub fn message(self) -> &'static str {
        match self {
            Self::NoContentRouting => {
                "plan content has no folds: no content channel reaches any lane, so playback would be silent; the levels below describe the filter chain only"
            }
            Self::RoutingNotOneToOne => {
                "plan routing is not one-to-one; per-lane levels are unaffected but lanes and output channels do not correspond"
            }
        }
    }
}

/// 一次预测的完整结果：数字 + 激励假设 + 非致命观察。
#[derive(Clone, Debug, PartialEq)]
pub struct PredictedLevelSet {
    /// 逐 lane 带域电平。
    pub levels: LevelSet,
    /// 这次预测假设的输入激励。
    pub excitation: ExcitationAssumption,
    /// 非致命观察（空 = 没有需要提醒的）。
    pub notes: Vec<PredictionNote>,
}

/// 预测电平的两种结果：能算，或者能明确说出为什么不能算。
#[derive(Clone, Debug, PartialEq)]
pub enum PredictedLevels {
    /// 逐 lane 预测成立。
    Levels(PredictedLevelSet),
    /// 方案结构合法，但逐 lane 预测不成立（当前唯一原因是矩阵非恒等）。
    NotPredictable(NotPredictable),
}

/// 不能预测的稳定原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotPredictableReason {
    /// 矩阵段非恒等：lane 之间发生混音，单个 lane 的电平由别的 lane 决定。
    ///
    /// 内容布局（folds）与路由（lane→DAC 指派）**都不在其列**：
    /// - folds 只决定 lane 拿到什么激励，由 [`ExcitationAssumption`] 显式吸收；
    /// - routing 只决定 lane 落到哪个 DAC，完全不改变任何 lane 的电平。
    MatrixNotIdentity,
}

impl NotPredictableReason {
    /// 稳定原因码（UI / 报告据此区分提示语）。
    pub fn code(self) -> &'static str {
        match self {
            Self::MatrixNotIdentity => "E_PLAN_LEVELS_MATRIX_NOT_IDENTITY",
        }
    }

    /// 命中的方案段。
    pub fn section(self) -> &'static str {
        match self {
            Self::MatrixNotIdentity => "matrix",
        }
    }

    /// 人读说明。
    pub fn message(self) -> &'static str {
        match self {
            Self::MatrixNotIdentity => {
                "plan matrix section is not identity; a lane level is decided by other lanes, so protection PEQ alone cannot predict it"
            }
        }
    }
}

/// “不可预测”的完整说明：原因非空。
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
/// 这是 [`predict_levels`] 的薄包装（默认激励假设），既有调用方（闭环 / 离线作业 / CLI）
/// 行为不变；只有矩阵非恒等时仍按旧口径返回 `E_PLAN_LEVELS_PLAN`。
pub fn predicted_levels(plan: &Plan, centers_hz: &[f64]) -> Result<LevelSet, PlanLevelsError> {
    match predict_levels(plan, centers_hz)? {
        PredictedLevels::Levels(predicted) => Ok(predicted.levels),
        PredictedLevels::NotPredictable(reason) => {
            Err(PlanLevelsError::new(PLAN, reason.message()))
        }
    }
}

/// 用默认激励假设（每 lane 独立激励、0 dBFS 参考）预测电平。
pub fn predict_levels(plan: &Plan, centers_hz: &[f64]) -> Result<PredictedLevels, PlanLevelsError> {
    predict_levels_with(plan, centers_hz, &ExcitationAssumption::default())
}

/// 用指定的激励假设预测电平。
///
/// **口径**：`预测 = 激励权重 + 保护增益 + PEQ 级联 + crossover FIR`。
///
/// 真错误（采样率不支持、频带非法、protection 缺失 / 不完整、系数非有限）仍是 `Err`；
/// 内容布局非恒等、路由非一一对应都**不再报错**——前者由激励假设吸收，后者只产出
/// [`PredictionNote`]。唯一仍然算不出来的是矩阵非恒等，见
/// [`NotPredictableReason::MatrixNotIdentity`]。
pub fn predict_levels_with(
    plan: &Plan,
    centers_hz: &[f64],
    excitation: &ExcitationAssumption,
) -> Result<PredictedLevels, PlanLevelsError> {
    if !excitation.channel_dbfs.is_finite() {
        return Err(PlanLevelsError::new(
            CONFIG,
            "excitation channel_dbfs must be finite",
        ));
    }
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
    // 矩阵是 lane→lane 的混音，单个 lane 的电平真的由别的 lane 决定，
    // 这不是换个激励假设就能吸收的，因此仍然算不出来。
    if let Some(matrix) = plan.matrix.as_ref() {
        if !matrix_is_identity(matrix) {
            return Ok(PredictedLevels::NotPredictable(NotPredictable {
                reasons: vec![NotPredictableReason::MatrixNotIdentity],
            }));
        }
    }
    // 内容布局与路由都**不是错误**：folds 由激励假设吸收，路由只产出非致命 note。
    let (excitation_db, notes) = lane_excitation(plan, lanes, excitation);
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
        let offset_db = excitation_db[lane].unwrap_or(0.0);
        let mut values = Vec::with_capacity(centers_hz.len());
        for &center_hz in centers_hz {
            let peq_db = cascade_magnitude_db(&entry.peq, center_hz, sample_rate_hz);
            let fir_db = match fir_by_lane[lane].as_deref() {
                Some(coeffs) => fir_magnitude_db(coeffs, center_hz, sample_rate_hz)?,
                None => 0.0,
            };
            let value = offset_db + f64::from(entry.gain_db) + peq_db + fir_db;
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
        // None = 该 lane 没有任何内容声道驱动（无激励）；闭环对账把它计为 missing
        // 而不是违规，所以"没接线的喇叭"不会污染判定。
        let excited = excitation_db[lane].is_some();
        points.push(PointLevels {
            name: lane_name(lane),
            bands: values
                .iter()
                .zip(centers_hz.iter())
                .map(|(&level_db, &center_hz)| BandLevel {
                    center_hz,
                    level_db: excited.then_some(level_db),
                })
                .collect(),
        });
    }
    Ok(PredictedLevels::Levels(PredictedLevelSet {
        levels: LevelSet {
            sample_rate_hz,
            points,
        },
        excitation: *excitation,
        notes,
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

/// 每 lane 的激励权重（dB）；None = 该 lane 没有被任何内容声道驱动。
///
/// 校准只关心输出通道：默认口径下每个 lane 都按独立激励处理，folds 完全不参与；
/// 只有在显式选了相干 / 非相干叠加时才按 folds 加权。
fn lane_excitation(
    plan: &Plan,
    lanes: usize,
    excitation: &ExcitationAssumption,
) -> (Vec<Option<f64>>, Vec<PredictionNote>) {
    let mut notes = Vec::new();
    let folds = plan
        .content
        .as_ref()
        .map(|content| content.folds.as_slice())
        .unwrap_or(&[]);
    if folds.is_empty() {
        notes.push(PredictionNote::NoContentRouting);
    }
    if let Some(routing) = plan.routing.as_ref() {
        if !routing_is_one_to_one(routing, lanes) {
            notes.push(PredictionNote::RoutingNotOneToOne);
        }
    }
    let base_db = excitation.channel_dbfs;
    // 没有 folds，或选择忽略 folds：每个 lane 独立激励到参考电平。
    if folds.is_empty() || excitation.fold_summing == FoldSumming::IgnoreFolds {
        return (vec![Some(base_db); lanes], notes);
    }
    let mut per_lane: Vec<Option<f64>> = vec![None; lanes];
    for (lane, slot) in per_lane.iter_mut().enumerate() {
        let mut coherent = 0.0_f64;
        let mut power = 0.0_f64;
        let mut driven = false;
        for fold in folds {
            if usize::from(fold.dst) != lane || !fold.gain.is_finite() {
                continue;
            }
            driven = true;
            let gain = f64::from(fold.gain);
            coherent += gain;
            power += gain * gain;
        }
        if !driven {
            continue;
        }
        let magnitude = match excitation.fold_summing {
            FoldSumming::IgnoreFolds => 1.0,
            FoldSumming::Coherent => coherent.abs(),
            FoldSumming::Incoherent => power.sqrt(),
        };
        if magnitude > 0.0 {
            *slot = Some(base_db + 20.0 * magnitude.log10());
        }
    }
    (per_lane, notes)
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

/// 路由是否「每条 lane 恰落到一个不同的有效 DAC」。
///
/// 这不是正确性判据——路由怎么连都不影响逐 lane 电平——只是决定要不要提醒
/// 「预测的 lane 和实测的输出通道不再一一对应」。
fn routing_is_one_to_one(routing: &RoutingSection, lanes: usize) -> bool {
    if routing.routes.len() != lanes {
        return false;
    }
    let mut dacs: std::collections::BTreeSet<u16> = std::collections::BTreeSet::new();
    routing.routes.iter().all(|&(lane, dac)| {
        usize::from(lane) < lanes
            && usize::from(dac) < usize::from(routing.dac_channels)
            && dacs.insert(dac)
    })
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
