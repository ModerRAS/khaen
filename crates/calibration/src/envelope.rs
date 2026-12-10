//! 喇叭**安全包络**：频率 → 该喇叭允许的最大输出，两档。
//!
//! `text
//!   线性区（THD <= 3%）  ：给 MIMO 求解当约束   —— 只允许在「还没开始失真」的电平里求解
//!   红线  （THD <= 10%） ：给保护               —— 越线就是必须拦，不是优化目标
//! `
//!
//! # 为什么必须是「每次校准重算」，不能是常量
//!
//! `crates/mimo-design/src/limits.rs` 里的 `MAX_BAND_BOOST_DB` / `MAX_POSITIVE_SUM_DB` /
//! `MAX_PREDICTED_PEAK_DBFS` 是**全局安全网**：它们不知道这只喇叭在 80 Hz 能推多少、
//! 在 40 Hz 又是多少。拿常量当喇叭能力，结果就是「低于真实能力时浪费动态范围，
//! 高于真实能力时把单元推进削波」。所以本模块的每一个数字都来自
//! [`compute_envelope`] 对**这一次**校准的测量结果的重算：换房间、换单元、换电平、
//! 换扫频，都重算；代码里没有任何「默认上限」参与数值。
//!
//! # 类型纪律（不是注释纪律）
//!
//! 「实测 THD 推导」与「用频响滚降当代理」由**类型**分开，而不是靠字段名或注释：
//!
//! - [`MeasuredLimit`]：字段私有，**唯一的构造函数在本模块内**，外部代码无法凭空造一个；
//! - [`BandwidthProxyLimit`]：另一个类型，只能在 [`LimitOrigin::Proxy`] 里出现；
//! - [`LimitOrigin::drive_dbfs`]（给求解器读的那个数）对代理点返回 `None` ——
//!   代理值不会出现在「求解器会当上界用」的字段里；
//! - [`ConstraintSource::is_hard_cap`] 只对 [`ConstraintSource::Measured`] 为真。
//!
//! 换句话说：代理冒充机械限这件事在类型上做不到，不需要有人记得「别写错」。
//!
//! # 时间顺序分离的窗口在产物里的体现
//!
//! `sweep_thd` 的每个频点都带 [`crate::sweep_thd::ThdStatus`]。包络把它翻译成
//! [`LimitOrigin`] 的五种取值，逐频点写清楚**这个数字是怎么来的**：
//!
//! | LimitOrigin | 含义 | 能不能当机械限 |
//! | --- | --- | --- |
//! | `Measured` | 实测 THD 在两档激励之间越过阈值并插值 | 能（硬上界） |
//! | `MeasuredLowerBound` | 实测但最高档还没越线 | 只能当保守上界（真实能力 >= 它） |
//! | `Extrapolated` | 由最近实测点**保持**外推（不做斜率放大） | 不能 |
//! | `Proxy` | 频响滚降代理 | **不能** |
//! | `NotRun` | 没测出来（带原因） | 不能 |
//!
//! # 与 MIMO 求解的边界
//!
//! 本模块**不实现求解**。[`mimo_constraints`] 只把包络翻成求解器的**只读**输入
//! （每频带允许的最大驱动 + 证据强度 + 红线）。求解在 `crates/mimo-design`
//! （`weighted_ridge_ls_capped*` / `clamp_solution`）；两边怎么接见
//! [`MimoEnvelopeConstraints`] 的文档。

use crate::sweep_thd::{SweepThdAnalysis, ThdStatus};

/// 线性区阈值（THD %）：给 MIMO 当约束。
pub const LINEAR_THD_PERCENT: f64 = 3.0;
/// 红线阈值（THD %）：给保护。
pub const REDLINE_THD_PERCENT: f64 = 10.0;
/// 默认外推半径（倍频程）：只到最近实测点 1/3 oct 之内。
pub const DEFAULT_EXTRAPOLATION_OCTAVES: f64 = 1.0 / 3.0;
/// 默认「频响滚降多少 dB 才允许被当成代理边界」。
pub const DEFAULT_PROXY_ROLLOFF_DB: f64 = 6.0;
/// 代理允许的最大提升（dB）：代理只补偿「响应掉了多少」，且封顶。
///
/// 封顶的理由：滚降 20 dB 的低频点按响应补 20 dB 是胡来 —— 那是把「灵敏度低」
/// 当成「能推」，而真正的机械限来自位移，不是灵敏度。
pub const MAX_PROXY_BOOST_DB: f64 = 6.0;

/// 配置非法。
pub const BAD_CONFIG: &str = "E_ENVELOPE_CONFIG";
/// 输入非法（没阶梯、阶梯电平与分析不一致、频点表非法）。
pub const BAD_INPUT: &str = "E_ENVELOPE_INPUT";

/// 包络错误（稳定码 + 人读消息）。
#[derive(Clone, Debug, PartialEq)]
pub struct EnvelopeError {
    code: &'static str,
    message: String,
}

impl EnvelopeError {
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

impl std::fmt::Display for EnvelopeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for EnvelopeError {}

/// 档位。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LimitTier {
    /// 线性区（THD <= 3%）：MIMO 约束。
    Linear,
    /// 红线（THD <= 10%）：保护。
    Redline,
}

impl LimitTier {
    /// 该档的 THD 阈值（%）。
    pub fn default_thd_percent(self) -> f64 {
        match self {
            Self::Linear => LINEAR_THD_PERCENT,
            Self::Redline => REDLINE_THD_PERCENT,
        }
    }

    /// 机器名。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Linear => "linear",
            Self::Redline => "redline",
        }
    }
}

/// 一档激励的测量结果（电平 + 那一次的失真分析）。
#[derive(Clone, Debug, PartialEq)]
pub struct DriveStep {
    /// 该档的数字域峰值电平（dBFS；= 20·log10(analysis.shape.peak_linear)）。
    pub drive_dbfs: f64,
    /// 该档的失真分析。
    pub analysis: SweepThdAnalysis,
}

impl DriveStep {
    /// 构造并校验「电平与该分析里的激励形状一致」。
    ///
    /// 这条校验防的是单位/口径写错：电平填错 6 dB，整条包络就错 6 dB，
    /// 而错的东西看起来和数字一样正常。
    pub fn new(drive_dbfs: f64, analysis: SweepThdAnalysis) -> Result<Self, EnvelopeError> {
        if !drive_dbfs.is_finite() {
            return Err(EnvelopeError::new(BAD_INPUT, "drive_dbfs must be finite"));
        }
        let implied = 20.0 * analysis.shape.peak_linear.log10();
        if (implied - drive_dbfs).abs() > 0.5 {
            return Err(EnvelopeError::new(
                BAD_INPUT,
                format!(
                    "drive_dbfs {drive_dbfs:.3} dBFS disagrees with the analysis stimulus peak {implied:.3} dBFS (tolerance 0.5 dB)"
                ),
            ));
        }
        Ok(Self {
            drive_dbfs,
            analysis,
        })
    }
}
/// 实测限值：THD 在两档激励之间越过阈值。
///
/// **字段私有 + 无公共构造函数**：代理值无法伪装成它。
#[derive(Clone, Debug, PartialEq)]
pub struct MeasuredLimit {
    drive_dbfs: f64,
    below_drive_dbfs: f64,
    below_thd_percent: f64,
    above_drive_dbfs: f64,
    above_thd_percent: f64,
    tier: LimitTier,
}

impl MeasuredLimit {
    fn from_bracket(
        below_drive_dbfs: f64,
        below_thd_percent: f64,
        above_drive_dbfs: f64,
        above_thd_percent: f64,
        tier: LimitTier,
    ) -> Self {
        // 对数域插值：三次非线性下失真随电平约 2 dB/dB 增长，在 log-THD 与 dB 电平
        // 之间插值比线性插值更接近真实越线点，且结果永远落在括号内。
        let low = below_thd_percent.max(1e-12).log10();
        let high = above_thd_percent.max(1e-12).log10();
        let target = tier.default_thd_percent().log10();
        let span = high - low;
        let fraction = if span.abs() < 1e-12 {
            0.5
        } else {
            ((target - low) / span).clamp(0.0, 1.0)
        };
        Self {
            drive_dbfs: below_drive_dbfs + fraction * (above_drive_dbfs - below_drive_dbfs),
            below_drive_dbfs,
            below_thd_percent,
            above_drive_dbfs,
            above_thd_percent,
            tier,
        }
    }

    /// 该档允许的最大驱动电平（dBFS）。
    pub fn drive_dbfs(&self) -> f64 {
        self.drive_dbfs
    }

    /// 档位。
    pub fn tier(&self) -> LimitTier {
        self.tier
    }

    /// 下侧括号：(激励 dBFS, THD %)。
    pub fn below(&self) -> (f64, f64) {
        (self.below_drive_dbfs, self.below_thd_percent)
    }

    /// 上侧括号：(激励 dBFS, THD %)。
    pub fn above(&self) -> (f64, f64) {
        (self.above_drive_dbfs, self.above_thd_percent)
    }
}

/// 代理原因（写清楚它为什么不是机械限）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ProxyReason {
    /// 该频点频响相对最优点掉了 `rolloff_db`，按灵敏度折算可多推一点。
    ResponseRolloff {
        /// 相对最优点的响应（dB，<= 0）。
        rolloff_db: f64,
    },
    /// 该频点完全没有失真数据（信噪比不足等），只有频响可用。
    NoHarmonicData,
}

impl ProxyReason {
    /// 机器名。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ResponseRolloff { .. } => "response_rolloff",
            Self::NoHarmonicData => "no_harmonic_data",
        }
    }
}

/// 频响滚降代理：**不是机械限**。
///
/// 字段私有 + 无公共构造函数：只能在 [`LimitOrigin::Proxy`] 里出现。
#[derive(Clone, Debug, PartialEq)]
pub struct BandwidthProxyLimit {
    drive_dbfs: f64,
    reason: ProxyReason,
    boost_db: f64,
}

impl BandwidthProxyLimit {
    fn from_rolloff(drive_dbfs: f64, rolloff_db: f64) -> Self {
        let boost_db = (-rolloff_db).clamp(0.0, MAX_PROXY_BOOST_DB);
        Self {
            drive_dbfs: drive_dbfs + boost_db,
            reason: ProxyReason::ResponseRolloff {
                rolloff_db: rolloff_db.min(0.0),
            },
            boost_db,
        }
    }

    fn without_distortion_data(drive_dbfs: f64) -> Self {
        Self {
            drive_dbfs,
            reason: ProxyReason::NoHarmonicData,
            boost_db: 0.0,
        }
    }

    /// 代理给出的电平（dBFS）。**不是**机械限。
    pub fn drive_dbfs(&self) -> f64 {
        self.drive_dbfs
    }

    /// 代理原因。
    pub fn reason(&self) -> ProxyReason {
        self.reason
    }

    /// 相对实测档位提升了几 dB。
    pub fn boost_db(&self) -> f64 {
        self.boost_db
    }
}

/// 外推方法。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtrapolationMethod {
    /// 保持最近实测值（不放大、不外插斜率）。
    HoldNearestMeasured,
}

impl ExtrapolationMethod {
    /// 机器名。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HoldNearestMeasured => "hold_nearest_measured",
        }
    }
}

/// 外推点（由最近实测点保持得到）。
#[derive(Clone, Debug, PartialEq)]
pub struct ExtrapolatedLimit {
    drive_dbfs: f64,
    from_hz: f64,
    method: ExtrapolationMethod,
}

impl ExtrapolatedLimit {
    /// 外推得到的电平（dBFS）。
    pub fn drive_dbfs(&self) -> f64 {
        self.drive_dbfs
    }

    /// 参照的实测频点（Hz）。
    pub fn from_hz(&self) -> f64 {
        self.from_hz
    }

    /// 外推方法。
    pub fn method(&self) -> ExtrapolationMethod {
        self.method
    }
}

/// 没算出来的原因（稳定枚举）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NotRunReason {
    /// 全部激励档都测不出 THD（基频信噪比不足）。
    NoMeasurableDistortion,
    /// 频点在本次扫频区间之外：连基频都没有，不能外推。
    OutOfSweepRange,
    /// 最低档就已经越过阈值：这只喇叭在这个频点没有「线性区」。
    DistortsBelowTestedFloor {
        /// 最低测试档（dBFS）。
        lowest_tested_dbfs: f64,
        /// 该档 THD（%）。
        thd_percent: f64,
    },
    /// 只有一档激励：无法判断斜率，给不出越线点。
    SingleLevelOnly {
        /// 唯一一档的电平（dBFS）。
        only_dbfs: f64,
    },
}

impl NotRunReason {
    /// 稳定码。
    pub fn code(&self) -> &'static str {
        match self {
            Self::NoMeasurableDistortion => "no_measurable_distortion",
            Self::OutOfSweepRange => "out_of_sweep_range",
            Self::DistortsBelowTestedFloor { .. } => "distorts_below_tested_floor",
            Self::SingleLevelOnly { .. } => "single_level_only",
        }
    }
}

/// 一个频点的限值**来源**（类型即证据）。
#[derive(Clone, Debug, PartialEq)]
pub enum LimitOrigin {
    /// 实测 THD 越线插值（唯一可当机械限的来源）。
    Measured(MeasuredLimit),
    /// 实测但最高档仍低于阈值：真实能力 >= 该档。
    MeasuredLowerBound {
        /// 至少能达到的电平（dBFS）。
        at_least_dbfs: f64,
        /// 该档实测 THD（%）。
        thd_percent: f64,
    },
    /// 外推（由最近实测点保持）。
    Extrapolated(ExtrapolatedLimit),
    /// 频响滚降代理：**不是机械限**。
    Proxy(BandwidthProxyLimit),
    /// 没算出来。
    NotRun(NotRunReason),
}

impl LimitOrigin {
    /// 稳定码（报告/UI/求解器据此分流）。
    pub fn code(&self) -> &'static str {
        match self {
            Self::Measured(_) => "measured",
            Self::MeasuredLowerBound { .. } => "measured_lower_bound",
            Self::Extrapolated(_) => "extrapolated",
            Self::Proxy(_) => "proxy",
            Self::NotRun(_) => "not_run",
        }
    }

    /// 是否是实测推导（含「实测但只到下限」）。
    pub fn is_measured(&self) -> bool {
        matches!(self, Self::Measured(_) | Self::MeasuredLowerBound { .. })
    }

    /// 是否是代理。
    pub fn is_proxy(&self) -> bool {
        matches!(self, Self::Proxy(_))
    }

    /// **给求解器读的上界**：只有实测越线插值才返回 `Some`。
    ///
    /// 代理点在这里永远是 `None` —— 求解器就算不看来源，也拿不到一个假的上界。
    pub fn drive_dbfs(&self) -> Option<f64> {
        match self {
            Self::Measured(limit) => Some(limit.drive_dbfs()),
            _ => None,
        }
    }

    /// 保守上界：实测越线 + 实测下限（不含外推、代理、NOT_RUN）。
    pub fn conservative_drive_dbfs(&self) -> Option<f64> {
        match self {
            Self::Measured(limit) => Some(limit.drive_dbfs()),
            Self::MeasuredLowerBound { at_least_dbfs, .. } => Some(*at_least_dbfs),
            _ => None,
        }
    }

    /// 实测限值（只有 [`Self::Measured`]）。
    pub fn measured(&self) -> Option<&MeasuredLimit> {
        match self {
            Self::Measured(limit) => Some(limit),
            _ => None,
        }
    }

    /// 代理限值（只有 [`Self::Proxy`]）。
    pub fn proxy(&self) -> Option<&BandwidthProxyLimit> {
        match self {
            Self::Proxy(limit) => Some(limit),
            _ => None,
        }
    }
}

/// 一个频点的包络条目。
#[derive(Clone, Debug, PartialEq)]
pub struct EnvelopePoint {
    /// 频点（Hz）。
    pub hz: f64,
    /// 来源。
    pub origin: LimitOrigin,
}

impl EnvelopePoint {
    /// 给求解器读的上界（代理/外推/NOT_RUN 为 `None`）。
    pub fn drive_dbfs(&self) -> Option<f64> {
        self.origin.drive_dbfs()
    }
}
/// 包络配置。
#[derive(Clone, Debug, PartialEq)]
pub struct EnvelopeConfig {
    /// 分析频点（Hz，严格升序）。
    pub centers_hz: Vec<f64>,
    /// 线性区阈值（%，默认 3）。
    pub linear_thd_percent: f64,
    /// 红线阈值（%，默认 10）。
    pub redline_thd_percent: f64,
    /// 外推半径（倍频程；0 = 不外推）。
    pub extrapolation_octaves: f64,
    /// 允许用频响滚降当代理。
    pub allow_bandwidth_proxy: bool,
    /// 代理判据：响应低于最优点多少 dB 才算「掉了」。
    pub proxy_rolloff_db: f64,
}

impl Default for EnvelopeConfig {
    fn default() -> Self {
        Self {
            centers_hz: crate::sweep_thd::DEFAULT_CENTERS_HZ.to_vec(),
            linear_thd_percent: LINEAR_THD_PERCENT,
            redline_thd_percent: REDLINE_THD_PERCENT,
            extrapolation_octaves: DEFAULT_EXTRAPOLATION_OCTAVES,
            allow_bandwidth_proxy: true,
            proxy_rolloff_db: DEFAULT_PROXY_ROLLOFF_DB,
        }
    }
}

impl EnvelopeConfig {
    /// 校验。
    pub fn validate(&self) -> Result<(), EnvelopeError> {
        if self.centers_hz.is_empty() {
            return Err(EnvelopeError::new(BAD_CONFIG, "centers_hz is empty"));
        }
        let mut previous = 0.0f64;
        for (index, center) in self.centers_hz.iter().enumerate() {
            if !center.is_finite() || *center <= 0.0 {
                return Err(EnvelopeError::new(
                    BAD_CONFIG,
                    format!("centers_hz[{index}] = {center} must be finite and > 0"),
                ));
            }
            if index > 0 && *center <= previous {
                return Err(EnvelopeError::new(
                    BAD_CONFIG,
                    format!("centers_hz must be strictly ascending ({previous} then {center})"),
                ));
            }
            previous = *center;
        }
        for (name, value) in [
            ("linear_thd_percent", self.linear_thd_percent),
            ("redline_thd_percent", self.redline_thd_percent),
        ] {
            if !value.is_finite() || !(0.0..=100.0).contains(&value) || value <= 0.0 {
                return Err(EnvelopeError::new(
                    BAD_CONFIG,
                    format!("{name} {value} must be in (0, 100]"),
                ));
            }
        }
        if self.linear_thd_percent >= self.redline_thd_percent {
            return Err(EnvelopeError::new(
                BAD_CONFIG,
                format!(
                    "linear threshold {} % must be below redline {} %",
                    self.linear_thd_percent, self.redline_thd_percent
                ),
            ));
        }
        if !self.extrapolation_octaves.is_finite() || self.extrapolation_octaves < 0.0 {
            return Err(EnvelopeError::new(
                BAD_CONFIG,
                "extrapolation_octaves must be finite and >= 0",
            ));
        }
        if !self.proxy_rolloff_db.is_finite() || self.proxy_rolloff_db < 0.0 {
            return Err(EnvelopeError::new(
                BAD_CONFIG,
                "proxy_rolloff_db must be finite and >= 0",
            ));
        }
        Ok(())
    }
}

/// 包络输入：一次校准里同一只喇叭的若干档扫频。
#[derive(Clone, Debug, PartialEq)]
pub struct EnvelopeInput {
    /// 喇叭标签。
    pub speaker: String,
    /// layout 容器槽位。
    pub slot: u32,
    /// 播放设备通道号。
    pub playback_channel: u32,
    /// 各档激励（任意顺序；内部按电平升序）。
    pub steps: Vec<DriveStep>,
}

/// 覆盖统计（逐类计数，报告直接引用）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EnvelopeCoverage {
    /// 实测越线插值。
    pub measured: usize,
    /// 实测但只到下限。
    pub measured_lower_bound: usize,
    /// 外推。
    pub extrapolated: usize,
    /// 频响代理。
    pub proxy: usize,
    /// NOT_RUN。
    pub not_run: usize,
    /// 总点数。
    pub total: usize,
}

impl EnvelopeCoverage {
    /// 硬证据（实测类）点数。
    pub fn measured_total(&self) -> usize {
        self.measured + self.measured_lower_bound
    }
}

/// 一次计算的观察（不影响数字，但使用者必须知道）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvelopeNote {
    /// 只有一档激励：只能给下限，给不出越线点。
    SingleDriveStep,
    /// 有频点用了频响代理（不是机械限）。
    ProxyUsed(usize),
    /// 有频点用了外推。
    Extrapolated(usize),
    /// 有频点 NOT_RUN。
    NotRun(usize),
}

impl EnvelopeNote {
    /// 稳定码。
    pub fn code(&self) -> &'static str {
        match self {
            Self::SingleDriveStep => "single_drive_step",
            Self::ProxyUsed(_) => "proxy_used",
            Self::Extrapolated(_) => "extrapolated",
            Self::NotRun(_) => "not_run",
        }
    }
}

/// 一只喇叭的安全包络（两档）。
#[derive(Clone, Debug, PartialEq)]
pub struct SafetyEnvelope {
    /// 喇叭标签。
    pub speaker: String,
    /// layout 容器槽位。
    pub slot: u32,
    /// 播放设备通道号。
    pub playback_channel: u32,
    /// 采样率（Hz）。
    pub sample_rate_hz: f64,
    /// 本次用到的激励档电平（dBFS，升序）。
    pub drive_steps_dbfs: Vec<f64>,
    /// 线性区（THD <= 3%）。
    pub linear: Vec<EnvelopePoint>,
    /// 红线（THD <= 10%）。
    pub redline: Vec<EnvelopePoint>,
    /// 计算口径。
    pub config: EnvelopeConfig,
    /// 观察。
    pub notes: Vec<EnvelopeNote>,
}

impl SafetyEnvelope {
    /// 某档某频点的条目。
    pub fn point(&self, tier: LimitTier, hz: f64) -> Option<&EnvelopePoint> {
        let points = match tier {
            LimitTier::Linear => &self.linear,
            LimitTier::Redline => &self.redline,
        };
        points
            .iter()
            .find(|point| (point.hz - hz).abs() <= f64::EPSILON.max(hz * 1e-9))
    }

    /// 某档的覆盖统计。
    pub fn coverage(&self, tier: LimitTier) -> EnvelopeCoverage {
        let points = match tier {
            LimitTier::Linear => &self.linear,
            LimitTier::Redline => &self.redline,
        };
        let mut coverage = EnvelopeCoverage {
            total: points.len(),
            ..EnvelopeCoverage::default()
        };
        for point in points {
            match &point.origin {
                LimitOrigin::Measured(_) => coverage.measured += 1,
                LimitOrigin::MeasuredLowerBound { .. } => coverage.measured_lower_bound += 1,
                LimitOrigin::Extrapolated(_) => coverage.extrapolated += 1,
                LimitOrigin::Proxy(_) => coverage.proxy += 1,
                LimitOrigin::NotRun(_) => coverage.not_run += 1,
            }
        }
        coverage
    }

    /// 该档最低的保守上界（dBFS）；没有任何实测点时为 `None`。
    pub fn tightest_conservative_dbfs(&self, tier: LimitTier) -> Option<f64> {
        let points = match tier {
            LimitTier::Linear => &self.linear,
            LimitTier::Redline => &self.redline,
        };
        points
            .iter()
            .filter_map(|point| point.origin.conservative_drive_dbfs())
            .fold(None, |acc: Option<f64>, value| {
                Some(match acc {
                    Some(current) => current.min(value),
                    None => value,
                })
            })
    }
}
/// 一个频带的内部判定结果（先算「越线在哪」，再拼两档）。
#[derive(Clone, Copy, Debug)]
enum BandOutcome {
    Measured {
        below_drive: f64,
        below_thd: f64,
        above_drive: f64,
        above_thd: f64,
    },
    LowerBound {
        at_least: f64,
        thd_percent: f64,
    },
    DistortsAtFloor {
        lowest_drive: f64,
        thd_percent: f64,
    },
    SingleLevel {
        only_drive: f64,
    },
    NoData(NotRunReason),
}

fn band_measurements(steps: &[DriveStep], hz: f64) -> Vec<(f64, f64)> {
    let mut out = Vec::new();
    for step in steps {
        if let Some(point) = step.analysis.point(hz) {
            if point.has_thd() {
                if let Some(percent) = point.thd_percent() {
                    out.push((step.drive_dbfs, percent));
                }
            }
        }
    }
    out
}

/// 没有可用 THD 时，按扫描状态给出**具体**原因（不要把「超出扫频范围」说成「测不出」）。
fn no_data_reason(steps: &[DriveStep], hz: f64) -> NotRunReason {
    let out_of_range = steps.iter().any(|step| {
        step.analysis.point(hz).is_some_and(|point| {
            matches!(
                point.status,
                ThdStatus::NotRun(crate::sweep_thd::ThdNotRunReason::OutOfSweepRange)
            )
        })
    });
    if out_of_range {
        NotRunReason::OutOfSweepRange
    } else {
        NotRunReason::NoMeasurableDistortion
    }
}

fn classify(
    measurements: &[(f64, f64)],
    threshold_percent: f64,
    empty_reason: NotRunReason,
) -> BandOutcome {
    if measurements.is_empty() {
        return BandOutcome::NoData(empty_reason);
    }
    if measurements.len() == 1 {
        return BandOutcome::SingleLevel {
            only_drive: measurements[0].0,
        };
    }
    let (lowest_drive, lowest_thd) = measurements[0];
    if lowest_thd > threshold_percent {
        return BandOutcome::DistortsAtFloor {
            lowest_drive,
            thd_percent: lowest_thd,
        };
    }
    let (mut previous_drive, mut previous_thd) = measurements[0];
    for (drive, thd) in measurements.iter().skip(1) {
        if *thd > threshold_percent {
            return BandOutcome::Measured {
                below_drive: previous_drive,
                below_thd: previous_thd,
                above_drive: *drive,
                above_thd: *thd,
            };
        }
        previous_drive = *drive;
        previous_thd = *thd;
    }
    BandOutcome::LowerBound {
        at_least: measurements[measurements.len() - 1].0,
        thd_percent: measurements[measurements.len() - 1].1,
    }
}

fn build_tier(
    steps: &[DriveStep],
    centers: &[f64],
    tier: LimitTier,
    threshold_percent: f64,
) -> Vec<EnvelopePoint> {
    centers
        .iter()
        .map(|center| {
            let measurements = band_measurements(steps, *center);
            let outcome = classify(
                &measurements,
                threshold_percent,
                no_data_reason(steps, *center),
            );
            let origin = match outcome {
                BandOutcome::Measured {
                    below_drive,
                    below_thd,
                    above_drive,
                    above_thd,
                } => LimitOrigin::Measured(MeasuredLimit::from_bracket(
                    below_drive,
                    below_thd,
                    above_drive,
                    above_thd,
                    tier,
                )),
                BandOutcome::LowerBound {
                    at_least,
                    thd_percent,
                } => LimitOrigin::MeasuredLowerBound {
                    at_least_dbfs: at_least,
                    thd_percent,
                },
                BandOutcome::DistortsAtFloor {
                    lowest_drive,
                    thd_percent,
                } => LimitOrigin::NotRun(NotRunReason::DistortsBelowTestedFloor {
                    lowest_tested_dbfs: lowest_drive,
                    thd_percent,
                }),
                BandOutcome::SingleLevel { only_drive } => {
                    LimitOrigin::NotRun(NotRunReason::SingleLevelOnly {
                        only_dbfs: only_drive,
                    })
                }
                BandOutcome::NoData(reason) => LimitOrigin::NotRun(reason),
            };
            EnvelopePoint {
                hz: *center,
                origin,
            }
        })
        .collect()
}

/// 频响（dB，相对最优点）—— 从最高档分析的逐点 `response_db` 取。
fn response_at(steps: &[DriveStep], hz: f64) -> Option<f64> {
    steps
        .iter()
        .rev()
        .find_map(|step| step.analysis.point(hz).map(|point| point.response_db))
}

/// 用最近实测点保持外推（只填「测不出失真」的点，绝不覆盖已有结论）。
fn apply_extrapolation(points: &mut [EnvelopePoint], radius_octaves: f64) {
    if radius_octaves <= 0.0 {
        return;
    }
    let measured: Vec<(f64, f64)> = points
        .iter()
        .filter_map(|point| {
            point
                .origin
                .conservative_drive_dbfs()
                .map(|drive| (point.hz, drive))
        })
        .collect();
    if measured.is_empty() {
        return;
    }
    for point in points.iter_mut() {
        if !matches!(
            point.origin,
            LimitOrigin::NotRun(NotRunReason::NoMeasurableDistortion)
        ) {
            continue;
        }
        let mut best: Option<(f64, f64, f64)> = None;
        for (hz, drive) in &measured {
            let octaves = (point.hz / *hz).log2().abs();
            if octaves > radius_octaves {
                continue;
            }
            match best {
                Some(current) if current.0 <= octaves => {}
                _ => best = Some((octaves, *hz, *drive)),
            }
        }
        if let Some((_, from_hz, drive)) = best {
            point.origin = LimitOrigin::Extrapolated(ExtrapolatedLimit {
                drive_dbfs: drive,
                from_hz,
                method: ExtrapolationMethod::HoldNearestMeasured,
            });
        }
    }
}

/// 频响代理（只填仍然是「测不出失真」的点；**永远不覆盖**实测/外推/超范围结论）。
fn apply_proxy(points: &mut [EnvelopePoint], steps: &[DriveStep], config: &EnvelopeConfig) {
    if !config.allow_bandwidth_proxy || steps.is_empty() {
        return;
    }
    let top_drive = steps[steps.len() - 1].drive_dbfs;
    for point in points.iter_mut() {
        if !matches!(
            point.origin,
            LimitOrigin::NotRun(NotRunReason::NoMeasurableDistortion)
        ) {
            continue;
        }
        let Some(response_db) = response_at(steps, point.hz) else {
            continue;
        };
        if !response_db.is_finite() {
            continue;
        }
        point.origin = if response_db <= -config.proxy_rolloff_db {
            LimitOrigin::Proxy(BandwidthProxyLimit::from_rolloff(top_drive, response_db))
        } else {
            LimitOrigin::Proxy(BandwidthProxyLimit::without_distortion_data(top_drive))
        };
    }
}

/// 从一次校准的若干档扫频算出两档安全包络。
///
/// **每次校准都要重算**：本函数不读任何常量上限，输入只有这一次的测量。
///
/// 返回的错误只有「配置/输入本身不成立」（频点表乱、电平与激励不一致、
/// 一档都没有）；「测不出失真」不是错误，而是 [`LimitOrigin::NotRun`]。
pub fn compute_envelope(
    input: &EnvelopeInput,
    config: &EnvelopeConfig,
) -> Result<SafetyEnvelope, EnvelopeError> {
    config.validate()?;
    if input.steps.is_empty() {
        return Err(EnvelopeError::new(
            BAD_INPUT,
            "at least one drive step is required",
        ));
    }
    if input.speaker.trim().is_empty() {
        return Err(EnvelopeError::new(BAD_INPUT, "speaker must not be empty"));
    }
    let mut steps = input.steps.clone();
    steps.sort_by(|left, right| {
        left.drive_dbfs
            .partial_cmp(&right.drive_dbfs)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    for pair in steps.windows(2) {
        if !(pair[1].drive_dbfs > pair[0].drive_dbfs) {
            return Err(EnvelopeError::new(
                BAD_INPUT,
                format!(
                    "drive steps must be distinct: {} dBFS appears twice",
                    pair[0].drive_dbfs
                ),
            ));
        }
    }
    for step in &steps {
        for center in &config.centers_hz {
            if step.analysis.point(*center).is_none() {
                return Err(EnvelopeError::new(
                    BAD_INPUT,
                    format!(
                        "step {} dBFS has no analysis point at {center} Hz; envelope centers must come from the same sweep config",
                        step.drive_dbfs
                    ),
                ));
            }
        }
    }

    let mut linear = build_tier(
        &steps,
        &config.centers_hz,
        LimitTier::Linear,
        config.linear_thd_percent,
    );
    let mut redline = build_tier(
        &steps,
        &config.centers_hz,
        LimitTier::Redline,
        config.redline_thd_percent,
    );
    apply_extrapolation(&mut linear, config.extrapolation_octaves);
    apply_extrapolation(&mut redline, config.extrapolation_octaves);
    apply_proxy(&mut linear, &steps, config);
    apply_proxy(&mut redline, &steps, config);

    let mut notes = Vec::new();
    if steps.len() == 1 {
        notes.push(EnvelopeNote::SingleDriveStep);
    }
    let mut coverage = EnvelopeCoverage {
        total: linear.len(),
        ..EnvelopeCoverage::default()
    };
    for point in &linear {
        match &point.origin {
            LimitOrigin::Measured(_) => coverage.measured += 1,
            LimitOrigin::MeasuredLowerBound { .. } => coverage.measured_lower_bound += 1,
            LimitOrigin::Extrapolated(_) => coverage.extrapolated += 1,
            LimitOrigin::Proxy(_) => coverage.proxy += 1,
            LimitOrigin::NotRun(_) => coverage.not_run += 1,
        }
    }
    if coverage.proxy > 0 {
        notes.push(EnvelopeNote::ProxyUsed(coverage.proxy));
    }
    if coverage.extrapolated > 0 {
        notes.push(EnvelopeNote::Extrapolated(coverage.extrapolated));
    }
    if coverage.not_run > 0 {
        notes.push(EnvelopeNote::NotRun(coverage.not_run));
    }

    let sample_rate_hz = steps[0].analysis.shape.sample_rate_hz;
    Ok(SafetyEnvelope {
        speaker: input.speaker.clone(),
        slot: input.slot,
        playback_channel: input.playback_channel,
        sample_rate_hz,
        drive_steps_dbfs: steps.iter().map(|step| step.drive_dbfs).collect(),
        linear,
        redline,
        config: config.clone(),
        notes,
    })
}
// ---------------------------------------------------------------------------
// MIMO 求解侧的只读接口（**不实现求解**）
// ---------------------------------------------------------------------------

/// 约束的证据强度。
#[derive(Clone, Debug, PartialEq)]
pub enum ConstraintSource {
    /// 实测 THD 越线插值：可以当硬上界。
    Measured,
    /// 实测但最高档未越线：只能当保守上界（真实能力更大）。
    MeasuredLowerBound {
        /// 至少能达到的电平（dBFS）。
        at_least_dbfs: f64,
    },
    /// 最近实测点保持外推：不是实测。
    Extrapolated {
        /// 参照频点（Hz）。
        from_hz: f64,
    },
    /// 频响滚降代理：**不是机械限**。
    Proxy(BandwidthProxyLimit),
    /// 没有数据：求解器必须回退到自己的保守默认，并在报告里写明。
    Unmeasured(NotRunReason),
}

impl ConstraintSource {
    /// 稳定码。
    pub fn code(&self) -> &'static str {
        match self {
            Self::Measured => "measured",
            Self::MeasuredLowerBound { .. } => "measured_lower_bound",
            Self::Extrapolated { .. } => "extrapolated",
            Self::Proxy(_) => "proxy",
            Self::Unmeasured(_) => "unmeasured",
        }
    }

    /// 是否可以当**硬**上界（只有实测越线）。
    pub fn is_hard_cap(&self) -> bool {
        matches!(self, Self::Measured)
    }

    /// 是否来自实测（含下限）。
    pub fn is_measured(&self) -> bool {
        matches!(self, Self::Measured | Self::MeasuredLowerBound { .. })
    }
}

/// 一个频带的 MIMO 约束。
#[derive(Clone, Debug, PartialEq)]
pub struct MimoBandConstraint {
    /// 频点（Hz）。
    pub hz: f64,
    /// 线性区允许的最大驱动电平（dBFS）。
    ///
    /// 只有 [`ConstraintSource::Measured`] / [`ConstraintSource::MeasuredLowerBound`]
    /// 才有值；代理、外推、NOT_RUN 都是 `None`。
    pub max_drive_dbfs: Option<f64>,
    /// 上界的证据强度。
    pub source: ConstraintSource,
    /// 红线（保护）上限（dBFS）：越界必须拦，不是求解目标。
    pub redline_dbfs: Option<f64>,
    /// 红线的证据强度。
    pub redline_source: ConstraintSource,
}

/// 一只喇叭的 MIMO 约束视图。
///
/// # 求解器该怎么用它（接口约定；求解不在这里）
///
/// 1. `crates/mimo-design` 的 `weighted_ridge_ls_capped*` 一类入口把
///    [`MimoBandConstraint::max_drive_dbfs`] 当**逐频带上界**：求解结果在该带的
///    驱动不得超过它；
/// 2. `None` 的带**不许**自行编一个上限 —— 回退到调用方给的保守默认
///    （现成的 `MAX_PREDICTED_PEAK_DBFS` 等常量就是这种「安全网」的角色），
///    并在报告里把该带标成「无实测能力数据」；
/// 3. `redline_dbfs` 走保护/限幅，不进最小二乘目标；
/// 4. [`ConstraintSource::Proxy`] 的数字**只能**出现在说明文字里，
///    不得参与硬约束（这正是 `max_drive_dbfs` 对代理点为 `None` 的原因）。
///
/// # 尚未实现（本模块刻意不做）
///
/// - 实际求解：在 `crates/mimo-design`；
/// - lane × 频带的耦合矩阵：本视图是**逐 lane** 的（每只喇叭一条包络），
///   多支路矩阵下的合成上限需要求解侧自己按路由叠加；
/// - 与 `clamp_solution` 的接线：等产物 ABI 批准后做（见 HANDOFF 提案）。
#[derive(Clone, Debug, PartialEq)]
pub struct MimoEnvelopeConstraints {
    /// 喇叭标签。
    pub speaker: String,
    /// layout 容器槽位。
    pub slot: u32,
    /// 采样率（Hz）。
    pub sample_rate_hz: f64,
    /// 逐频带约束（与包络频点同序）。
    pub bands: Vec<MimoBandConstraint>,
    /// 人读说明（哪些带没有实测数据、哪些带只有代理）。
    pub notes: Vec<String>,
}

impl MimoEnvelopeConstraints {
    /// 某个频点的约束。
    pub fn band(&self, hz: f64) -> Option<&MimoBandConstraint> {
        self.bands
            .iter()
            .find(|band| (band.hz - hz).abs() <= f64::EPSILON.max(hz * 1e-9))
    }

    /// 有硬上界的频带数。
    pub fn hard_cap_count(&self) -> usize {
        self.bands
            .iter()
            .filter(|band| band.source.is_hard_cap())
            .count()
    }
}

/// MIMO 求解侧的只读来源（实现方只需给出一份不可变视图）。
pub trait MimoEnvelopeSource {
    /// 逐频带约束。
    fn envelope_constraints(&self) -> &MimoEnvelopeConstraints;
}

impl MimoEnvelopeSource for MimoEnvelopeConstraints {
    fn envelope_constraints(&self) -> &MimoEnvelopeConstraints {
        self
    }
}

fn constraint_for(origin: &LimitOrigin) -> (Option<f64>, ConstraintSource) {
    match origin {
        LimitOrigin::Measured(limit) => (Some(limit.drive_dbfs()), ConstraintSource::Measured),
        LimitOrigin::MeasuredLowerBound { at_least_dbfs, .. } => (
            Some(*at_least_dbfs),
            ConstraintSource::MeasuredLowerBound {
                at_least_dbfs: *at_least_dbfs,
            },
        ),
        LimitOrigin::Extrapolated(extrapolated) => (
            None,
            ConstraintSource::Extrapolated {
                from_hz: extrapolated.from_hz(),
            },
        ),
        LimitOrigin::Proxy(proxy) => (None, ConstraintSource::Proxy(proxy.clone())),
        LimitOrigin::NotRun(reason) => (None, ConstraintSource::Unmeasured(*reason)),
    }
}

/// 把包络翻成求解器的只读输入。
///
/// **这里没有求解**：只是把「哪一带能推多少、凭什么」摊平成一张表。
pub fn mimo_constraints(envelope: &SafetyEnvelope) -> MimoEnvelopeConstraints {
    let mut bands = Vec::with_capacity(envelope.linear.len());
    let mut notes = Vec::new();
    for point in &envelope.linear {
        let (max_drive_dbfs, source) = constraint_for(&point.origin);
        let (redline_dbfs, redline_source) = match envelope.point(LimitTier::Redline, point.hz) {
            Some(entry) => constraint_for(&entry.origin),
            None => (
                None,
                ConstraintSource::Unmeasured(NotRunReason::NoMeasurableDistortion),
            ),
        };
        if max_drive_dbfs.is_none() {
            notes.push(format!(
                "{} Hz: no measured linear-region cap ({}); the solver must fall back to its own conservative default",
                point.hz,
                source.code()
            ));
        }
        bands.push(MimoBandConstraint {
            hz: point.hz,
            max_drive_dbfs,
            source,
            redline_dbfs,
            redline_source,
        });
    }
    MimoEnvelopeConstraints {
        speaker: envelope.speaker.clone(),
        slot: envelope.slot,
        sample_rate_hz: envelope.sample_rate_hz,
        bands,
        notes,
    }
}

/// 某个频点在**某一档**分析里的失真状态（报告用；求解器不需要).
pub fn point_status(analysis: &SweepThdAnalysis, hz: f64) -> Option<&ThdStatus> {
    analysis.point(hz).map(|point| &point.status)
}
