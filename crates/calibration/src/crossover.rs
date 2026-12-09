//! 分频口径：每通道通带 + 分频对关系 + 频段归属判定。
//!
//! # 背景（用户 2026-12-09 口径）
//!
//! - **校准单位 = 输出通道（一只喇叭）**，每只喇叭只校准它自己的**通带**；通带外不评、不补。
//! - **分频交接带由低音炮负责**：主箱 HPF 以下的部分由炮输出；但交接带（fc 附近）
//!   两只喇叭都在工作，必须按「两者求和」来判，而不是各判各的。
//! - **MIMO 要求相位**：每通道要有复数响应（幅度 + 相位），不能只做频带电平预测。
//!
//! # 频段归属（判定分工，不允许同一频带两边同时出结论）
//!
//! | 覆盖该频段的通道数 | 归属 | 谁判 |
//! | --- | --- | --- |
//! | 1 | [`BandOwner::Single`] | 现有 `closed_loop`（设计值 vs 实测） |
//! | 2 且构成已声明的分频对 | [`BandOwner::Pair`] | 新的复数求和判定 |
//! | 0 | [`BandOwner::Gap`] | 没人负责——是配置问题，不是测量问题 |
//! | 2 但不是声明的对 / 3 以上 | 错误 [`PAIR`] | 配置非法，拒绝判定 |
//!
//! [`BandCoverage`] 给出 single / pair / gap 的带数，**交接带被剔除的数量必须显示出来**，
//! 不能悄悄少判。
//!
//! # 输入来源
//!
//! 本模块**不读 daemon 类型**，只定义 calibration 侧的输入形状。daemon 侧对应的是
//! `GET /api/channels` 的每通道 `hpf_hz/hpf_type/lpf_hz/lpf_type/is_subwoofer`。
//! daemon 约定 `hz = 0` 表示该侧滤波器关闭，这里对应 [`FilterSpec::off`]（`fc_hz = None`）。
//!
//! # 与 daemon 写入字段的关系（2026-12-09 核对，勿再按旧名）
//!
//! `PUT /api/bass` 的规范字段是 **`role_crossovers`**（角色级），元素形状
//! `{role, hpf_hz, hpf_type, lpf_hz, lpf_type, taps, mode}`：**同一个 role 同时给出
//! 高音侧的 HPF 与低音侧的 LPF，且允许 `hpf_hz < lpf_hz`（重叠/留缝的重叠带设计）**。
//! `compile.rs` 就是这样分别建 HPF 与 LPF 的。
//!
//! **已知缺口**：本模块的 [`CrossoverPairSpec`] 只有**一个** `fc_hz`，无法表示
//! `hpf_hz != lpf_hz` 的情况；把它当成「daemon 线上字段」是错的，它只是通道对视图。
//! 真正的适配（两个角频率 → 判定带）尚未实现，调用方不得假设两者等价。

use std::fmt;

/// 输入非法（通道 / 分频对结构本身有问题）。
pub const INPUT: &str = "E_XOVR_INPUT";
/// 通道通带非法。
pub const PASSBAND: &str = "E_XOVR_PASSBAND";
/// 分频对非法，或频段归属无法唯一确定。
pub const PAIR: &str = "E_XOVR_PAIR";

/// 分频口径错误（稳定码 + 人读消息）。
#[derive(Clone, Debug, PartialEq)]
pub struct CrossoverError {
    code: &'static str,
    message: String,
}

impl CrossoverError {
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

impl fmt::Display for CrossoverError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for CrossoverError {}

/// 滤波器族。相位约定由族决定，**不让字符串自带语义**。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterFamily {
    /// Linkwitz-Riley：两侧截止频率相同，求和**同相**。
    LinkwitzRiley,
    /// Butterworth：两侧截止频率允许错开，偶数阶求和**反相**、奇数阶同相。
    Butterworth,
}

impl FilterFamily {
    /// 稳定码。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LinkwitzRiley => "LR",
            Self::Butterworth => "BW",
        }
    }

    /// 该族要求的阶数是否合法。LR 只允许偶数阶（2/4/6/8）；BW 允许 1..=8。
    pub fn accepts_order(self, order: u8) -> bool {
        match self {
            Self::LinkwitzRiley => order >= 2 && order % 2 == 0 && order <= 8,
            Self::Butterworth => (1..=8).contains(&order),
        }
    }
}

/// 求和极性。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Polarity {
    /// 同相求和。
    Normal,
    /// 反相求和。
    Inverted,
}

/// 单侧滤波器规格。`fc_hz = None` 表示该侧滤波器**关闭**（不限制）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FilterSpec {
    /// 截止频率（Hz）；`None` = 关闭。
    pub fc_hz: Option<f64>,
    /// 滤波器族。
    pub family: FilterFamily,
    /// 阶数。
    pub order: u8,
}

impl FilterSpec {
    /// 关闭的滤波器（daemon 侧 `fc = 0`）。
    pub fn off() -> Self {
        Self {
            fc_hz: None,
            family: FilterFamily::LinkwitzRiley,
            order: 0,
        }
    }

    /// 是否启用。
    pub fn is_on(&self) -> bool {
        self.fc_hz.is_some()
    }

    /// 求和极性：LR 同相；BW 偶数阶反相、奇数阶同相。
    pub fn summing_polarity(&self) -> Polarity {
        match self.family {
            FilterFamily::LinkwitzRiley => Polarity::Normal,
            FilterFamily::Butterworth => {
                if self.order % 2 == 0 {
                    Polarity::Inverted
                } else {
                    Polarity::Normal
                }
            }
        }
    }
}

/// 每通道通带：这只喇叭自己的 HPF/LPF。
///
/// 来自 daemon `channel.attr`（`hpf_hz/hpf_type/lpf_hz/lpf_type/is_subwoofer`）。
/// **通带是每通道属性，不是分频对属性**——单只全频箱子也有通带（两侧都关）。
#[derive(Clone, Debug, PartialEq)]
pub struct ChannelPassband {
    /// 通道标识（与 daemon 一致）。
    pub channel: String,
    /// 高通侧。
    pub hpf: FilterSpec,
    /// 低通侧。
    pub lpf: FilterSpec,
    /// 是否低音炮（显式布尔，不靠 role 字符串猜）。
    pub is_subwoofer: bool,
}

impl ChannelPassband {
    /// 通带区间 `[lo, hi)`；未限制的一侧取 0 / +∞。
    pub fn band_hz(&self) -> (f64, f64) {
        let lo = self.hpf.fc_hz.unwrap_or(0.0);
        let hi = self.lpf.fc_hz.unwrap_or(f64::INFINITY);
        (lo, hi)
    }

    /// 该频率是否落在本通道通带内。
    pub fn covers(&self, freq_hz: f64) -> bool {
        let (lo, hi) = self.band_hz();
        freq_hz >= lo && freq_hz < hi
    }
}

/// 分频对：低频侧与高频侧通道配对。
///
/// `fc_hz` 只作**校验与展示**用：权威截止频率在两侧通道的 `lpf` / `hpf` 上。
#[derive(Clone, Debug, PartialEq)]
pub struct CrossoverPair {
    /// 低频侧通道（交接带由它负责，通常就是低音炮或中低音）。
    pub low_channel: String,
    /// 高频侧通道。
    pub high_channel: String,
    /// 名义交叉频率（Hz），只用于一致性校验与显示。
    pub fc_hz: f64,
    /// 滤波器族。
    pub family: FilterFamily,
    /// 阶数。
    pub order: u8,
}

/// 非致命提示。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrossoverWarning {
    /// Butterworth 交叉两侧截止频率不等：求和平直通常要求错开，属正常设计，仅提示。
    ButterworthSplitFc,
}

impl CrossoverWarning {
    /// 稳定码。
    pub fn code(self) -> &'static str {
        match self {
            Self::ButterworthSplitFc => "W_XOVR_BW_SPLIT_FC",
        }
    }

    /// 人读说明。
    pub fn message(self) -> &'static str {
        match self {
            Self::ButterworthSplitFc => {
                "butterworth crossover has different fc on each side; flat summation normally requires that offset"
            }
        }
    }
}

/// 频段归属。**同一频带只允许一个判定方**。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BandOwner {
    /// 只被一只喇叭覆盖——由 `closed_loop` 判。
    Single,
    /// 被一对已声明的分频对覆盖——由复数求和判。
    Pair,
    /// 没有任何喇叭覆盖——配置问题，不是测量问题。
    Gap,
}

/// 单个频带的归属结果。
#[derive(Clone, Debug, PartialEq)]
pub struct BandAssignment {
    /// 在输入中心频率数组中的下标。
    pub index: usize,
    /// 中心频率（Hz）。
    pub center_hz: f64,
    /// 归属。
    pub owner: BandOwner,
    /// 覆盖该频段的通道（升序去重）。
    pub channels: Vec<String>,
}

/// 三类频带的计数。**交接带被剔除的数量必须显示出来**，不能悄悄少判。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BandCoverage {
    /// 单喇叭覆盖的带数。
    pub single: usize,
    /// 交接带（成对覆盖）的带数——从 `closed_loop` 统计里剔除。
    pub pair: usize,
    /// 无喇叭覆盖的带数。
    pub gap: usize,
}

impl BandCoverage {
    /// 总带数。
    pub fn total(&self) -> usize {
        self.single + self.pair + self.gap
    }
}

/// 校验单通道通带。
pub fn validate_passbands(channels: &[ChannelPassband]) -> Result<(), CrossoverError> {
    let mut seen: Vec<&str> = Vec::new();
    for passband in channels {
        if passband.channel.trim().is_empty() {
            return Err(CrossoverError::new(INPUT, "channel name must not be empty"));
        }
        if seen.contains(&passband.channel.as_str()) {
            return Err(CrossoverError::new(
                INPUT,
                format!("duplicate channel {}", passband.channel),
            ));
        }
        seen.push(passband.channel.as_str());
        validate_side(&passband.channel, "hpf", &passband.hpf)?;
        validate_side(&passband.channel, "lpf", &passband.lpf)?;
        if let (Some(hpf), Some(lpf)) = (passband.hpf.fc_hz, passband.lpf.fc_hz) {
            if hpf >= lpf {
                return Err(CrossoverError::new(
                    PASSBAND,
                    format!(
                        "channel {} passband is empty: hpf {hpf} Hz must be below lpf {lpf} Hz",
                        passband.channel
                    ),
                ));
            }
        }
    }
    Ok(())
}

fn validate_side(channel: &str, side: &str, spec: &FilterSpec) -> Result<(), CrossoverError> {
    let Some(fc) = spec.fc_hz else {
        return Ok(());
    };
    if !fc.is_finite() || fc <= 0.0 {
        return Err(CrossoverError::new(
            PASSBAND,
            format!("channel {channel} {side} fc {fc} Hz must be finite and > 0"),
        ));
    }
    if !spec.family.accepts_order(spec.order) {
        return Err(CrossoverError::new(
            PASSBAND,
            format!(
                "channel {channel} {side} {} order {} is not supported",
                spec.family.as_str(),
                spec.order
            ),
        ));
    }
    Ok(())
}

fn fc_tolerance(fc_hz: f64) -> f64 {
    1e-6 * fc_hz.abs().max(1.0)
}

/// 校验分频对，并返回非致命提示。
pub fn validate_pairs(
    channels: &[ChannelPassband],
    pairs: &[CrossoverPair],
) -> Result<Vec<CrossoverWarning>, CrossoverError> {
    let mut warnings = Vec::new();
    for pair in pairs {
        let low = channels
            .iter()
            .find(|channel| channel.channel == pair.low_channel)
            .ok_or_else(|| {
                CrossoverError::new(
                    PAIR,
                    format!(
                        "crossover pair references unknown low channel {}",
                        pair.low_channel
                    ),
                )
            })?;
        let high = channels
            .iter()
            .find(|channel| channel.channel == pair.high_channel)
            .ok_or_else(|| {
                CrossoverError::new(
                    PAIR,
                    format!(
                        "crossover pair references unknown high channel {}",
                        pair.high_channel
                    ),
                )
            })?;
        if pair.low_channel == pair.high_channel {
            return Err(CrossoverError::new(
                PAIR,
                format!("crossover pair pairs {} with itself", pair.low_channel),
            ));
        }
        if !pair.fc_hz.is_finite() || pair.fc_hz <= 0.0 {
            return Err(CrossoverError::new(
                PAIR,
                format!("crossover pair fc {} Hz must be finite and > 0", pair.fc_hz),
            ));
        }
        if !pair.family.accepts_order(pair.order) {
            return Err(CrossoverError::new(
                PAIR,
                format!(
                    "crossover pair {} -> {}: {} order {} is not supported",
                    pair.low_channel,
                    pair.high_channel,
                    pair.family.as_str(),
                    pair.order
                ),
            ));
        }
        // 低频侧的 LPF 与高频侧的 HPF 必须启用并同族同阶。
        let low_lpf = require_on(&pair.low_channel, "lpf", &low.lpf)?;
        let high_hpf = require_on(&pair.high_channel, "hpf", &high.hpf)?;
        for (name, spec) in [
            (&pair.low_channel, &low.lpf),
            (&pair.high_channel, &high.hpf),
        ] {
            if spec.family != pair.family || spec.order != pair.order {
                return Err(CrossoverError::new(
                    PAIR,
                    format!(
                        "channel {name} filter is {} order {} but the pair declares {} order {}",
                        spec.family.as_str(),
                        spec.order,
                        pair.family.as_str(),
                        pair.order
                    ),
                ));
            }
        }
        if high.is_subwoofer {
            return Err(CrossoverError::new(
                PAIR,
                format!(
                    "crossover pair {} -> {}: the subwoofer must sit on the low side",
                    pair.low_channel, pair.high_channel
                ),
            ));
        }
        match pair.family {
            FilterFamily::LinkwitzRiley => {
                let tolerance = fc_tolerance(pair.fc_hz);
                if (low_lpf - pair.fc_hz).abs() > tolerance {
                    return Err(CrossoverError::new(
                        PAIR,
                        format!(
                            "channel {} lpf {} Hz must equal the LR pair fc {} Hz",
                            pair.low_channel, low_lpf, pair.fc_hz
                        ),
                    ));
                }
                if (high_hpf - pair.fc_hz).abs() > tolerance {
                    return Err(CrossoverError::new(
                        PAIR,
                        format!(
                            "channel {} hpf {} Hz must equal the LR pair fc {} Hz",
                            pair.high_channel, high_hpf, pair.fc_hz
                        ),
                    ));
                }
            }
            FilterFamily::Butterworth => {
                let lo = low_lpf.min(high_hpf);
                let hi = low_lpf.max(high_hpf);
                let tolerance = fc_tolerance(pair.fc_hz);
                if pair.fc_hz < lo - tolerance || pair.fc_hz > hi + tolerance {
                    return Err(CrossoverError::new(
                        PAIR,
                        format!(
                            "pair fc {} Hz must lie between the two sides ({} Hz and {} Hz)",
                            pair.fc_hz, lo, hi
                        ),
                    ));
                }
                if (low_lpf - high_hpf).abs() > tolerance {
                    warnings.push(CrossoverWarning::ButterworthSplitFc);
                }
            }
        }
    }
    Ok(warnings)
}

fn require_on(channel: &str, side: &str, spec: &FilterSpec) -> Result<f64, CrossoverError> {
    spec.fc_hz.ok_or_else(|| {
        CrossoverError::new(
            PAIR,
            format!("channel {channel} {side} is off but a crossover pair needs it"),
        )
    })
}

/// 一次校验通带与分频对。
pub fn validate(
    channels: &[ChannelPassband],
    pairs: &[CrossoverPair],
) -> Result<Vec<CrossoverWarning>, CrossoverError> {
    validate_passbands(channels)?;
    validate_pairs(channels, pairs)
}

/// 判定每个中心频率归谁管。
///
/// 覆盖数为 2 但两侧不构成已声明的分频对、或覆盖数 ≥3 时返回 [`PAIR`] 错误——
/// 这类配置下「谁来判这个频带」没有唯一答案，必须拒绝而不是猜。
pub fn assign_bands(
    channels: &[ChannelPassband],
    pairs: &[CrossoverPair],
    centers_hz: &[f64],
) -> Result<Vec<BandAssignment>, CrossoverError> {
    let mut assignments = Vec::with_capacity(centers_hz.len());
    for (index, &center_hz) in centers_hz.iter().enumerate() {
        let mut covering: Vec<&str> = channels
            .iter()
            .filter(|channel| channel.covers(center_hz))
            .map(|channel| channel.channel.as_str())
            .collect();
        covering.sort_unstable();
        let owner = match covering.len() {
            0 => BandOwner::Gap,
            1 => BandOwner::Single,
            2 => {
                let declared = pairs.iter().any(|pair| {
                    let names = [pair.low_channel.as_str(), pair.high_channel.as_str()];
                    let mut sorted = names;
                    sorted.sort_unstable();
                    covering == sorted.as_slice()
                });
                if !declared {
                    return Err(CrossoverError::new(
                        PAIR,
                        format!(
                            "band {center_hz} Hz is covered by {} and {} but they are not a declared crossover pair",
                            covering[0], covering[1]
                        ),
                    ));
                }
                BandOwner::Pair
            }
            count => {
                return Err(CrossoverError::new(
                    PAIR,
                    format!(
                        "band {center_hz} Hz is covered by {count} channels ({}); at most two are allowed",
                        covering.join(", ")
                    ),
                ));
            }
        };
        assignments.push(BandAssignment {
            index,
            center_hz,
            owner,
            channels: covering.into_iter().map(str::to_string).collect(),
        });
    }
    Ok(assignments)
}

/// 统计三类频带的带数。
pub fn summarize(assignments: &[BandAssignment]) -> BandCoverage {
    let mut coverage = BandCoverage::default();
    for assignment in assignments {
        match assignment.owner {
            BandOwner::Single => coverage.single += 1,
            BandOwner::Pair => coverage.pair += 1,
            BandOwner::Gap => coverage.gap += 1,
        }
    }
    coverage
}

/// 交给 `closed_loop` 的频带掩码：只有单喇叭覆盖的带才参与它的判定。
pub fn single_channel_mask(assignments: &[BandAssignment]) -> Vec<bool> {
    assignments
        .iter()
        .map(|assignment| assignment.owner == BandOwner::Single)
        .collect()
}

// ---------------------------------------------------------------------------
// 交接带求和对判定（分步计划第 3 步）
// ---------------------------------------------------------------------------

/// 一条复频响（同一频率栅格上的 re/im）。
#[derive(Clone, Debug, PartialEq)]
pub struct ComplexResponse {
    /// 频率（Hz，严格升序）。
    pub freq_hz: Vec<f64>,
    /// 实部。
    pub re: Vec<f64>,
    /// 虚部。
    pub im: Vec<f64>,
}

impl ComplexResponse {
    /// 在 `freq_hz` 处线性插值出 (re, im)。超出范围返回 None。
    fn interpolate(&self, freq_hz: f64) -> Option<(f64, f64)> {
        let first = *self.freq_hz.first()?;
        let last = *self.freq_hz.last()?;
        if freq_hz < first || freq_hz > last || self.freq_hz.len() < 2 {
            return None;
        }
        let upper = self.freq_hz.partition_point(|&grid| grid < freq_hz);
        let upper = upper.min(self.freq_hz.len() - 1);
        let lower = upper.saturating_sub(1);
        let span = self.freq_hz[upper] - self.freq_hz[lower];
        let t = if span.abs() <= f64::EPSILON {
            0.0
        } else {
            (freq_hz - self.freq_hz[lower]) / span
        };
        Some((
            self.re[lower] + (self.re[upper] - self.re[lower]) * t,
            self.im[lower] + (self.im[upper] - self.im[lower]) * t,
        ))
    }
}

/// 交接带判据阈值。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PairSumLimits {
    /// 参与判定的交接带总宽度（octave）。默认 1/3，即 fc 两侧各 1/6 oct。
    pub band_octaves: f64,
    /// 带内求和幅度 p95−p5 的上限（dB）。
    pub max_flatness_db: f64,
    /// 带内求和幅度相对中位数的最大偏差上限（dB）。
    pub max_deviation_db: f64,
    /// fc 处两通道相对相位的容差（度）。
    pub max_phase_error_deg: f64,
}

impl Default for PairSumLimits {
    fn default() -> Self {
        Self {
            band_octaves: 1.0 / 3.0,
            max_flatness_db: 1.5,
            max_deviation_db: 3.0,
            max_phase_error_deg: 45.0,
        }
    }
}

/// 一对喇叭交接带的求和对判定结果。
#[derive(Clone, Debug, PartialEq)]
pub struct PairSumVerdict {
    /// 交叉频率（Hz）。
    pub fc_hz: f64,
    /// 滤波器族（用于诊断）。
    pub family: FilterFamily,
    /// 阶数。
    pub order: u8,
    /// 设计施加的求和极性（诊断用，不参与判定）。
    pub designed_polarity: Polarity,
    /// 实际参与判定的交接带（Hz）。
    pub band_hz: (f64, f64),
    /// 落在交接带内的采样点数。
    pub points_in_band: usize,
    /// 带内求和幅度平坦度（p95−p5，dB）。
    pub flatness_db: f64,
    /// 带内求和幅度相对中位数的最大偏差（dB）。
    pub max_deviation_db: f64,
    /// fc 处两通道的相对相位（度，归一到 (-180, 180]）。
    pub phase_at_fc_deg: f64,
    /// 平坦度是否合格。
    pub flatness_ok: bool,
    /// 最大偏差是否合格。
    pub deviation_ok: bool,
    /// fc 处相对相位是否合格（设计目标是**同相求和**，期望 0°）。
    pub phase_ok: bool,
    /// 两侧不是对称分频（family/order 不一致）。
    ///
    /// **这不是失败**：不对称分频是合法配置（例如低音 LR4、主箱 LR2）。
    /// 它只是提示——平坦度判据对不对称分频可能不适用，由 UI 决定要不要弱化提示。
    pub pair_mismatch: bool,
}

impl PairSumVerdict {
    /// 三条判据是否全部通过。
    pub fn passed(&self) -> bool {
        self.flatness_ok && self.deviation_ok && self.phase_ok
    }

    /// 未通过的判据（稳定码），全部通过时为空。
    pub fn failures(&self) -> Vec<&'static str> {
        let mut failures = Vec::new();
        if !self.flatness_ok {
            failures.push("E_XOVR_PAIR_FLATNESS");
        }
        if !self.deviation_ok {
            failures.push("E_XOVR_PAIR_DEVIATION");
        }
        if !self.phase_ok {
            failures.push("E_XOVR_PAIR_PHASE");
        }
        failures
    }
}

fn angular_distance_deg(a: f64, b: f64) -> f64 {
    let mut delta = (a - b) % 360.0;
    if delta > 180.0 {
        delta -= 360.0;
    }
    if delta < -180.0 {
        delta += 360.0;
    }
    delta.abs()
}

/// 线性插值分位数（`p` 取 0..=1）。
fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let position = p.clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
    let lower = position.floor() as usize;
    let upper = (lower + 1).min(sorted.len() - 1);
    let frac = position - lower as f64;
    sorted[lower] + (sorted[upper] - sorted[lower]) * frac
}

/// 判定一对喇叭在交接带上的求和是否合格。
///
/// # 口径
///
/// - 输入是**两通道将要被求和的那份复响应**，也就是**已经施加过设计极性**的响应。
///   因此 fc 处的期望相对相位恒为 **0°**——分频的设计目标就是同相求和。
///   `designed_polarity` 只作诊断记录（LR 同相；偶数阶 BW 反相），不参与判定。
/// - 判定只覆盖 `[fc·2^(-w/2), fc·2^(+w/2)]` 这一段（`w = band_octaves`），
///   通带内的单喇叭判定归 `closed_loop`——**同一频带不允许两边同时出结论**。
/// - 两条响应必须同栅格；栅格不一致直接报错，不做插值对齐（静默重采样会伪造结论）。
pub fn judge_pair_sum(
    low: &ComplexResponse,
    high: &ComplexResponse,
    pair: &CrossoverPair,
    limits: &PairSumLimits,
) -> Result<PairSumVerdict, CrossoverError> {
    if low.freq_hz.len() != low.re.len() || low.freq_hz.len() != low.im.len() {
        return Err(CrossoverError::new(
            INPUT,
            "low response arrays differ in length",
        ));
    }
    if high.freq_hz.len() != high.re.len() || high.freq_hz.len() != high.im.len() {
        return Err(CrossoverError::new(
            INPUT,
            "high response arrays differ in length",
        ));
    }
    if low.freq_hz.len() != high.freq_hz.len() || low.freq_hz != high.freq_hz {
        return Err(CrossoverError::new(
            INPUT,
            "responses are not on the same frequency grid; resampling here would fabricate a verdict",
        ));
    }
    if low.freq_hz.len() < 3 {
        return Err(CrossoverError::new(
            INPUT,
            "need at least 3 frequency points to judge a crossover band",
        ));
    }
    if !pair.fc_hz.is_finite() || pair.fc_hz <= 0.0 {
        return Err(CrossoverError::new(
            INPUT,
            format!("crossover fc {} Hz must be finite and > 0", pair.fc_hz),
        ));
    }
    if !limits.band_octaves.is_finite() || limits.band_octaves <= 0.0 {
        return Err(CrossoverError::new(
            INPUT,
            format!(
                "band_octaves {} must be finite and > 0",
                limits.band_octaves
            ),
        ));
    }

    // fc 必须在栅格范围内——先判这个，别让它被"带内点数不足"掩盖成另一个错误。
    let first_hz = low.freq_hz[0];
    let last_hz = low.freq_hz[low.freq_hz.len() - 1];
    if pair.fc_hz < first_hz || pair.fc_hz > last_hz {
        return Err(CrossoverError::new(
            INPUT,
            format!(
                "fc {} Hz is outside the response range {first_hz}..{last_hz} Hz",
                pair.fc_hz
            ),
        ));
    }

    let half = limits.band_octaves / 2.0;
    let lo_hz = pair.fc_hz * 2.0_f64.powf(-half);
    let hi_hz = pair.fc_hz * 2.0_f64.powf(half);

    let mut magnitudes_db: Vec<f64> = Vec::new();
    for (index, &freq_hz) in low.freq_hz.iter().enumerate() {
        if freq_hz < lo_hz || freq_hz > hi_hz {
            continue;
        }
        let re = low.re[index] + high.re[index];
        let im = low.im[index] + high.im[index];
        let magnitude = re.hypot(im);
        if magnitude <= 0.0 || !magnitude.is_finite() {
            return Err(CrossoverError::new(
                PAIR,
                format!("summed magnitude at {freq_hz} Hz is zero or not finite"),
            ));
        }
        magnitudes_db.push(20.0 * magnitude.log10());
    }
    if magnitudes_db.len() < 3 {
        return Err(CrossoverError::new(
            PAIR,
            format!(
                "only {} points fall inside the crossover band {lo_hz}..{hi_hz} Hz; need at least 3",
                magnitudes_db.len()
            ),
        ));
    }
    let points_in_band = magnitudes_db.len();
    magnitudes_db.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let flatness_db = percentile(&magnitudes_db, 0.95) - percentile(&magnitudes_db, 0.05);
    let median = percentile(&magnitudes_db, 0.5);
    let max_deviation_db = magnitudes_db
        .iter()
        .map(|value| (value - median).abs())
        .fold(0.0_f64, f64::max);

    let low_at_fc = low.interpolate(pair.fc_hz).ok_or_else(|| {
        CrossoverError::new(
            INPUT,
            format!("fc {} Hz is outside the low response range", pair.fc_hz),
        )
    })?;
    let high_at_fc = high.interpolate(pair.fc_hz).ok_or_else(|| {
        CrossoverError::new(
            INPUT,
            format!("fc {} Hz is outside the high response range", pair.fc_hz),
        )
    })?;
    let phase_at_fc_deg =
        (low_at_fc.1.atan2(low_at_fc.0) - high_at_fc.1.atan2(high_at_fc.0)).to_degrees();
    let mut phase_at_fc_deg = phase_at_fc_deg % 360.0;
    if phase_at_fc_deg > 180.0 {
        phase_at_fc_deg -= 360.0;
    }
    if phase_at_fc_deg <= -180.0 {
        phase_at_fc_deg += 360.0;
    }

    let designed_polarity = FilterSpec {
        fc_hz: Some(pair.fc_hz),
        family: pair.family,
        order: pair.order,
    }
    .summing_polarity();

    Ok(PairSumVerdict {
        fc_hz: pair.fc_hz,
        family: pair.family,
        order: pair.order,
        designed_polarity,
        band_hz: (lo_hz, hi_hz),
        points_in_band,
        flatness_db,
        max_deviation_db,
        phase_at_fc_deg,
        flatness_ok: flatness_db <= limits.max_flatness_db,
        deviation_ok: max_deviation_db <= limits.max_deviation_db,
        phase_ok: angular_distance_deg(phase_at_fc_deg, 0.0) <= limits.max_phase_error_deg,
        pair_mismatch: false,
    })
}

/// 用 daemon 契约项判定交接带，并标注两侧是否对称。
///
/// 与 [`judge_pair_sum`] 的唯一区别：多算一个 `pair_mismatch` 标记。
/// **不对称不参与 pass/fail**——它是提示，不是失败。
pub fn judge_pair_sum_spec(
    low: &ComplexResponse,
    high: &ComplexResponse,
    spec: &CrossoverPairSpec,
    limits: &PairSumLimits,
) -> Result<PairSumVerdict, CrossoverError> {
    let pair = pair_from_spec(spec);
    let mut verdict = judge_pair_sum(low, high, &pair, limits)?;
    verdict.pair_mismatch =
        spec.low.family != spec.high.family || spec.low.order != spec.high.order;
    Ok(verdict)
}

// ---------------------------------------------------------------------------
// 本模块的**内部**输入形状（不是 daemon 线上字段）。
// 2026-12-09 核对：daemon `PUT /api/bass` 的字段是 `role_crossovers`（角色级、带
// hpf_hz/lpf_hz 两个角频率），与本模块的单 `fc_hz` 通道对视图**不同层、不同形状**，
// 旧注释里的 `crossover_pairs` 在 daemon 里从未存在过。输出侧 `excluded_bands` 另行对接。
// ---------------------------------------------------------------------------

/// 分频实现方式（daemon `mode` 字段）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrossoverMode {
    /// `mode = "iir"`：`taps` 必须为 null。
    Iir,
    /// `mode = "fir"`：`taps` 必须是正整数。
    Fir {
        /// 抽头数。
        taps: usize,
    },
}

impl CrossoverMode {
    /// 契约里的字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Iir => "iir",
            Self::Fir { .. } => "fir",
        }
    }
}

/// 分频对的一侧（daemon `low` / `high` 对象）。
#[derive(Clone, Debug, PartialEq)]
pub struct CrossoverSide {
    /// 通道标识（与 `GET /api/channels` 一致，例如 `motu:3`）。
    pub channel: String,
    /// 滤波器族。
    pub family: FilterFamily,
    /// 阶数。
    pub order: u8,
    /// 实现方式。
    pub mode: CrossoverMode,
}

/// 一个分频对（calibration 侧的通道对视图，**不是** daemon 的 `role_crossovers` 元素）。
#[derive(Clone, Debug, PartialEq)]
pub struct CrossoverPairSpec {
    /// 稳定 key（前端当 key 用）。本模块只要求非空且唯一，不校验拼法。
    pub id: String,
    /// 交叉频率（Hz）。
    ///
    /// **只支持两侧共用同一个角频率**。daemon 的 `role_crossovers` 允许高音侧
    /// `hpf_hz` 与低音侧 `lpf_hz` 不相等（`hpf_hz < lpf_hz`），此字段无法表达，
    /// 是已知缺口（见模块文档）。
    pub fc_hz: f64,
    /// 低频侧。
    pub low: CrossoverSide,
    /// 高频侧。
    pub high: CrossoverSide,
}

/// 从 daemon 的 `hpf_type` / `lpf_type` 字符串构造分频对的一侧。
///
/// daemon 的取值是 `LR2`/`LR4`/`LR6`/`LR8`/`BW1`..`BW8`（大小写不敏感）。这里**直接复用**
/// `khaen_designer::crossover::CrossoverType` 的解析，不另写一份：两处各自解释
/// 「BW3 是什么」迟早会分叉。
pub fn side_from_daemon_type(
    channel: impl Into<String>,
    type_text: &str,
    mode: CrossoverMode,
) -> Result<CrossoverSide, CrossoverError> {
    let kind = khaen_designer::crossover::CrossoverType::parse(type_text).map_err(|_| {
        CrossoverError::new(
            INPUT,
            format!("unknown crossover type {type_text:?}; allowed: LR2/LR4/LR6/LR8 and BW1..BW8"),
        )
    })?;
    let family = if kind.is_linkwitz_riley() {
        FilterFamily::LinkwitzRiley
    } else {
        FilterFamily::Butterworth
    };
    let order = u8::try_from(kind.order()).map_err(|_| {
        CrossoverError::new(
            INPUT,
            format!("crossover type {type_text:?} has an order above 255"),
        )
    })?;
    Ok(CrossoverSide {
        channel: channel.into(),
        family,
        order,
        mode,
    })
}

/// daemon `role_crossovers[i]` 的一对角落频率 → 本模块要求的单角频率。
///
/// daemon 允许高音侧 `hpf_hz` 小于低音侧 `lpf_hz`（重叠带设计）。本模块的
/// [`CrossoverPairSpec`] 只有一个 `fc_hz`，**表达不了两侧不同的角频率**，所以：
///
/// - 两侧相等（相对误差 1e-9 内）→ 返回该角频率；
/// - 两侧不等 → **明确报错**，不拿其中一个凑数。判据不适用必须说出来，
///   不能算出一个看起来正常的错结论。
/// - 一侧为 0（只有一半滤波器）或两侧都为 0 → 报错：这不是一个分频对。
pub fn shared_corner_hz(hpf_hz: f64, lpf_hz: f64) -> Result<f64, CrossoverError> {
    for (name, value) in [("hpf_hz", hpf_hz), ("lpf_hz", lpf_hz)] {
        if !value.is_finite() || value < 0.0 {
            return Err(CrossoverError::new(
                INPUT,
                format!("{name} {value} is not a finite non-negative corner frequency"),
            ));
        }
    }
    if hpf_hz == 0.0 && lpf_hz == 0.0 {
        return Err(CrossoverError::new(
            INPUT,
            "hpf_hz and lpf_hz are both 0: no crossover is configured for this role",
        ));
    }
    if hpf_hz == 0.0 || lpf_hz == 0.0 {
        let (zero, other) = if hpf_hz == 0.0 {
            ("hpf_hz", lpf_hz)
        } else {
            ("lpf_hz", hpf_hz)
        };
        return Err(CrossoverError::new(
            INPUT,
            format!("{zero} is 0 while the other side is {other} Hz: a half-open crossover is not a pair"),
        ));
    }
    let scale = hpf_hz.max(lpf_hz);
    if (hpf_hz - lpf_hz).abs() <= 1e-9 * scale {
        return Ok(0.5 * (hpf_hz + lpf_hz));
    }
    Err(CrossoverError::new(
        INPUT,
        format!(
            "hpf_hz {hpf_hz} and lpf_hz {lpf_hz} differ: CrossoverPairSpec has a single fc_hz and \
             cannot represent a pair with two corner frequencies (known gap, see module docs)"
        ),
    ))
}

/// 校验一组分频对。
///
/// 规则（daemon lead 2026-12-09 固定）：
/// - `family` 只能是 `LR` / `BW`；
/// - `mode` 只能是 `iir` / `fir`；**fir 时 taps 是正整数，iir 时 taps 必须是 null**（不能填 0）；
/// - `id` 非空且唯一；
/// - 两侧通道不能相同；低音炮规则由 [`validate_pairs`] 另行判定（此处不重复）。
pub fn validate_pair_specs(specs: &[CrossoverPairSpec]) -> Result<(), CrossoverError> {
    let mut seen_ids: Vec<&str> = Vec::new();
    for spec in specs {
        if spec.id.trim().is_empty() {
            return Err(CrossoverError::new(
                INPUT,
                "crossover pair id must not be empty",
            ));
        }
        if seen_ids.contains(&spec.id.as_str()) {
            return Err(CrossoverError::new(
                INPUT,
                format!("duplicate crossover pair id {}", spec.id),
            ));
        }
        seen_ids.push(spec.id.as_str());
        if !spec.fc_hz.is_finite() || spec.fc_hz <= 0.0 {
            return Err(CrossoverError::new(
                INPUT,
                format!(
                    "pair {}: fc {} Hz must be finite and > 0",
                    spec.id, spec.fc_hz
                ),
            ));
        }
        if spec.low.channel == spec.high.channel {
            return Err(CrossoverError::new(
                INPUT,
                format!("pair {}: low and high are the same channel", spec.id),
            ));
        }
        for side in [&spec.low, &spec.high] {
            if !side.family.accepts_order(side.order) {
                return Err(CrossoverError::new(
                    INPUT,
                    format!(
                        "pair {}: {} order {} is not supported by family {}",
                        spec.id,
                        side.channel,
                        side.order,
                        side.family.as_str()
                    ),
                ));
            }
            if let CrossoverMode::Fir { taps } = side.mode {
                if taps == 0 {
                    return Err(CrossoverError::new(
                        INPUT,
                        format!(
                            "pair {}: {} is fir but taps is 0 (use mode=iir with taps=null for IIR)",
                            spec.id, side.channel
                        ),
                    ));
                }
            }
        }
        // 注意：**不校验两侧 family/order 一致**。低音用 LR4、主箱用 LR2 是合法配置
        // （保护下限不同）。判据该由求和结果说话，不由前置校验替它下结论——
        // 不一致时在 judge_pair_sum_spec() 的结果里给 pair_mismatch 标记。
    }
    Ok(())
}

/// 把 daemon 的一项转成本模块的 [`CrossoverPair`]。
pub fn pair_from_spec(spec: &CrossoverPairSpec) -> CrossoverPair {
    CrossoverPair {
        low_channel: spec.low.channel.clone(),
        high_channel: spec.high.channel.clone(),
        fc_hz: spec.fc_hz,
        family: spec.low.family,
        order: spec.low.order,
    }
}

/// 一个未参与判定的频带的`原因`（闭集）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExcludedReason {
    /// 只有单侧响应。
    SingleBand,
    /// 无喇叭覆盖。
    Gap,
    /// 无激励（例如空 folds 下该 lane 没有驱动）。
    NoExcitation,
    /// 超出该通道通带／响应范围。
    OutOfRange,
    /// 该频带落在分频对上但两侧不构成已声明的一对。
    PairMismatch,
}

impl ExcludedReason {
    /// 契约字符串（闭集）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SingleBand => "single_band",
            Self::Gap => "gap",
            Self::NoExcitation => "no_excitation",
            Self::OutOfRange => "out_of_range",
            Self::PairMismatch => "pair_mismatch",
        }
    }

    /// 人读短语（用于拼接 reason）。
    fn phrase(self) -> &'static str {
        match self {
            Self::SingleBand => "只有单侧响应",
            Self::Gap => "无喇叭覆盖",
            Self::NoExcitation => "无激励",
            Self::OutOfRange => "超出范围",
            Self::PairMismatch => "分频对不匹配",
        }
    }

    /// 固定顺序（保证 reason 与 JSON 输出确定）。
    fn order(self) -> u8 {
        match self {
            Self::SingleBand => 0,
            Self::Gap => 1,
            Self::NoExcitation => 2,
            Self::OutOfRange => 3,
            Self::PairMismatch => 4,
        }
    }
}

/// 一个未参与判定的频带。
#[derive(Clone, Debug, PartialEq)]
pub struct ExcludedBand {
    /// 相关通道。
    pub channel: String,
    /// 频带下界（Hz）。
    pub f_lo_hz: f64,
    /// 频带上界（Hz）。
    pub f_hi_hz: f64,
    /// 原因（闭集）。
    pub why: ExcludedReason,
}

/// 未参与判定的频带集合。
///
/// **`count` 由 `bands` 长度直接得出，结构上不可能不一致**——不需要靠注释提醒。
/// 「不允许静默丢掉某段却不报」：构造后任何被排除的频带都在 `bands` 里。
#[derive(Clone, Debug, PartialEq, Default)]
pub struct ExcludedBands {
    bands: Vec<ExcludedBand>,
}

impl ExcludedBands {
    /// 由频带列表构造。
    pub fn new(bands: Vec<ExcludedBand>) -> Self {
        Self { bands }
    }

    /// 未参与判定的频带数。
    pub fn count(&self) -> usize {
        self.bands.len()
    }

    /// 频带列表。
    pub fn bands(&self) -> &[ExcludedBand] {
        &self.bands
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.bands.is_empty()
    }

    /// 人读的一句话；空集合时 `None`。
    pub fn reason(&self) -> Option<String> {
        if self.bands.is_empty() {
            return None;
        }
        let mut counts: Vec<(u8, ExcludedReason, usize)> = Vec::new();
        for band in &self.bands {
            match counts.iter_mut().find(|(_, reason, _)| *reason == band.why) {
                Some((_, _, count)) => *count += 1,
                None => counts.push((band.why.order(), band.why, 1)),
            }
        }
        counts.sort_by_key(|(order, _, _)| *order);
        let parts: Vec<String> = counts
            .iter()
            .map(|(_, reason, count)| format!("{count} 个{}", reason.phrase()))
            .collect();
        Some(format!(
            "有 {} 个频带未参与判定：{}",
            self.bands.len(),
            parts.join("，")
        ))
    }

    /// 契约 JSON（`{"count","reason","bands":[...]}`）。
    pub fn to_json(&self) -> String {
        let mut text = String::new();
        text.push_str(&format!("{{\"count\":{}", self.count()));
        text.push_str(",\"reason\":");
        match self.reason() {
            Some(reason) => {
                text.push('"');
                text.push_str(&json_escape(&reason));
                text.push('"');
            }
            None => text.push_str("null"),
        }
        text.push_str(",\"bands\":[");
        for (index, band) in self.bands.iter().enumerate() {
            if index > 0 {
                text.push(',');
            }
            text.push_str(&format!(
                "{{\"channel\":\"{}\",\"f_lo_hz\":{},\"f_hi_hz\":{},\"why\":\"{}\"}}",
                json_escape(&band.channel),
                band.f_lo_hz,
                band.f_hi_hz,
                band.why.as_str()
            ));
        }
        text.push_str("]}");
        text
    }
}

fn json_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out
}
#[cfg(test)]
mod tests {
    use super::*;

    fn spec(fc_hz: f64, family: FilterFamily, order: u8) -> FilterSpec {
        FilterSpec {
            fc_hz: Some(fc_hz),
            family,
            order,
        }
    }

    fn channel(name: &str, hpf: FilterSpec, lpf: FilterSpec, sub: bool) -> ChannelPassband {
        ChannelPassband {
            channel: name.to_string(),
            hpf,
            lpf,
            is_subwoofer: sub,
        }
    }

    /// 典型 2.1：炮 20-80 Hz，主箱 80-20k Hz，LR4 交叉。
    fn two_way() -> Vec<ChannelPassband> {
        vec![
            channel(
                "SW",
                FilterSpec::off(),
                spec(80.0, FilterFamily::LinkwitzRiley, 4),
                true,
            ),
            channel(
                "MAIN",
                spec(80.0, FilterFamily::LinkwitzRiley, 4),
                FilterSpec::off(),
                false,
            ),
        ]
    }

    fn pair(low: &str, high: &str, fc: f64, family: FilterFamily, order: u8) -> CrossoverPair {
        CrossoverPair {
            low_channel: low.to_string(),
            high_channel: high.to_string(),
            fc_hz: fc,
            family,
            order,
        }
    }

    #[test]
    fn passband_interval_and_coverage() {
        let channels = two_way();
        assert_eq!(channels[0].band_hz(), (0.0, 80.0));
        assert_eq!(channels[1].band_hz(), (80.0, f64::INFINITY));
        // 上界开区间：80 Hz 归高侧。
        assert!(channels[0].covers(79.9));
        assert!(!channels[0].covers(80.0));
        assert!(channels[1].covers(80.0));
    }

    #[test]
    fn valid_two_way_passes() {
        let channels = two_way();
        let warnings = validate(
            &channels,
            &[pair("SW", "MAIN", 80.0, FilterFamily::LinkwitzRiley, 4)],
        )
        .expect("valid 2.1 crossover");
        assert!(warnings.is_empty());
    }

    #[test]
    fn linkwitz_riley_requires_equal_fc() {
        let mut channels = two_way();
        channels[1].hpf = spec(100.0, FilterFamily::LinkwitzRiley, 4);
        let error = validate(
            &channels,
            &[pair("SW", "MAIN", 80.0, FilterFamily::LinkwitzRiley, 4)],
        )
        .expect_err("LR fc mismatch must be rejected");
        assert_eq!(error.code(), PAIR);
    }

    #[test]
    fn butterworth_allows_split_fc_with_warning() {
        let mut channels = two_way();
        channels[0].lpf = spec(70.0, FilterFamily::Butterworth, 4);
        channels[1].hpf = spec(110.0, FilterFamily::Butterworth, 4);
        let warnings = validate(
            &channels,
            &[pair("SW", "MAIN", 90.0, FilterFamily::Butterworth, 4)],
        )
        .expect("BW split fc is legal");
        assert_eq!(warnings, vec![CrossoverWarning::ButterworthSplitFc]);
        assert_eq!(warnings[0].code(), "W_XOVR_BW_SPLIT_FC");
    }

    #[test]
    fn pair_fc_must_lie_between_butterworth_sides() {
        let mut channels = two_way();
        channels[0].lpf = spec(70.0, FilterFamily::Butterworth, 4);
        channels[1].hpf = spec(110.0, FilterFamily::Butterworth, 4);
        let error = validate(
            &channels,
            &[pair("SW", "MAIN", 500.0, FilterFamily::Butterworth, 4)],
        )
        .expect_err("pair fc outside the two sides must be rejected");
        assert_eq!(error.code(), PAIR);
    }

    #[test]
    fn pair_family_and_order_must_match_channels() {
        let channels = two_way();
        let error = validate(
            &channels,
            &[pair("SW", "MAIN", 80.0, FilterFamily::LinkwitzRiley, 8)],
        )
        .expect_err("order mismatch must be rejected");
        assert_eq!(error.code(), PAIR);
    }

    #[test]
    fn unknown_channel_and_self_pair_are_rejected() {
        let channels = two_way();
        let error = validate(
            &channels,
            &[pair("SW", "NOPE", 80.0, FilterFamily::LinkwitzRiley, 4)],
        )
        .expect_err("unknown channel");
        assert_eq!(error.code(), PAIR);

        let error = validate(
            &channels,
            &[pair("SW", "SW", 80.0, FilterFamily::LinkwitzRiley, 4)],
        )
        .expect_err("self pair");
        assert_eq!(error.code(), PAIR);
    }

    #[test]
    fn subwoofer_must_sit_on_the_low_side() {
        let mut channels = two_way();
        channels[0].is_subwoofer = false;
        channels[1].is_subwoofer = true;
        let error = validate(
            &channels,
            &[pair("SW", "MAIN", 80.0, FilterFamily::LinkwitzRiley, 4)],
        )
        .expect_err("subwoofer on the high side must be rejected");
        assert_eq!(error.code(), PAIR);
    }

    #[test]
    fn empty_or_invalid_passband_is_rejected() {
        let channels = vec![channel(
            "BAD",
            spec(200.0, FilterFamily::LinkwitzRiley, 4),
            spec(100.0, FilterFamily::LinkwitzRiley, 4),
            false,
        )];
        assert_eq!(
            validate_passbands(&channels)
                .expect_err("hpf above lpf")
                .code(),
            PASSBAND
        );

        let channels = vec![channel(
            "ODD",
            spec(100.0, FilterFamily::LinkwitzRiley, 3),
            FilterSpec::off(),
            false,
        )];
        assert_eq!(
            validate_passbands(&channels)
                .expect_err("LR only allows even orders")
                .code(),
            PASSBAND
        );
    }

    #[test]
    fn duplicate_channel_names_are_rejected() {
        let channels = vec![
            channel("A", FilterSpec::off(), FilterSpec::off(), false),
            channel("A", FilterSpec::off(), FilterSpec::off(), false),
        ];
        assert_eq!(
            validate_passbands(&channels)
                .expect_err("duplicate channel")
                .code(),
            INPUT
        );
    }

    #[test]
    fn band_ownership_classifies_single_pair_and_gap() {
        let channels = two_way();
        let pairs = vec![pair("SW", "MAIN", 80.0, FilterFamily::LinkwitzRiley, 4)];
        // 两侧 fc 相同，交接带为空；用第三个通道造一个 gap 不现实，这里用频率段验证。
        let centers = [40.0, 79.0, 80.0, 120.0];
        let assignments = assign_bands(&channels, &pairs, &centers).expect("assign");
        assert_eq!(assignments[0].owner, BandOwner::Single);
        assert_eq!(assignments[0].channels, vec!["SW".to_string()]);
        assert_eq!(assignments[3].owner, BandOwner::Single);
        assert_eq!(assignments[3].channels, vec!["MAIN".to_string()]);
        assert_eq!(summary_counts(&assignments), (4, 0, 0));
    }

    #[test]
    fn overlapping_band_is_pair_only_when_declared() {
        // 用 BW 错开 fc 制造一个真实的交接带：70 < f < 110 被两只同时覆盖。
        let mut channels = two_way();
        channels[0].lpf = spec(110.0, FilterFamily::Butterworth, 4);
        channels[1].hpf = spec(70.0, FilterFamily::Butterworth, 4);
        let centers = [90.0];

        let declared = vec![pair("SW", "MAIN", 90.0, FilterFamily::Butterworth, 4)];
        let assignments = assign_bands(&channels, &declared, &centers).expect("declared pair");
        assert_eq!(assignments[0].owner, BandOwner::Pair);
        assert_eq!(summarize(&assignments).pair, 1);
        assert_eq!(single_channel_mask(&assignments), vec![false]);

        let error = assign_bands(&channels, &[], &centers)
            .expect_err("undeclared overlap must be rejected");
        assert_eq!(error.code(), PAIR);
    }

    #[test]
    fn three_way_overlap_is_rejected() {
        let channels = vec![
            channel("A", FilterSpec::off(), FilterSpec::off(), false),
            channel("B", FilterSpec::off(), FilterSpec::off(), false),
            channel("C", FilterSpec::off(), FilterSpec::off(), false),
        ];
        let error = assign_bands(&channels, &[], &[100.0]).expect_err("three channels overlapping");
        assert_eq!(error.code(), PAIR);
    }

    #[test]
    fn band_without_any_channel_is_a_gap() {
        let channels = vec![channel(
            "MAIN",
            spec(200.0, FilterFamily::LinkwitzRiley, 4),
            FilterSpec::off(),
            false,
        )];
        let assignments = assign_bands(&channels, &[], &[50.0, 400.0]).expect("assign");
        assert_eq!(assignments[0].owner, BandOwner::Gap);
        assert_eq!(assignments[1].owner, BandOwner::Single);
        let coverage = summarize(&assignments);
        assert_eq!((coverage.single, coverage.pair, coverage.gap), (1, 0, 1));
        assert_eq!(coverage.total(), 2);
    }

    #[test]
    fn summing_polarity_follows_family_and_order() {
        assert_eq!(
            spec(80.0, FilterFamily::LinkwitzRiley, 4).summing_polarity(),
            Polarity::Normal
        );
        assert_eq!(
            spec(80.0, FilterFamily::Butterworth, 4).summing_polarity(),
            Polarity::Inverted
        );
        assert_eq!(
            spec(80.0, FilterFamily::Butterworth, 3).summing_polarity(),
            Polarity::Normal
        );
    }

    fn summary_counts(assignments: &[BandAssignment]) -> (usize, usize, usize) {
        let coverage = summarize(assignments);
        (coverage.single, coverage.pair, coverage.gap)
    }
}

#[cfg(test)]
mod pair_sum_tests {
    use super::*;

    fn grid(from_hz: f64, to_hz: f64, count: usize) -> Vec<f64> {
        (0..count)
            .map(|index| from_hz + (to_hz - from_hz) * index as f64 / (count - 1) as f64)
            .collect()
    }

    fn centred(freqs: &[f64], fc_hz: f64, shape: impl Fn(f64) -> (f64, f64)) -> ComplexResponse {
        let mut response = ComplexResponse {
            freq_hz: freqs.to_vec(),
            re: Vec::with_capacity(freqs.len()),
            im: Vec::with_capacity(freqs.len()),
        };
        for &freq in freqs {
            let (re, im) = shape((freq / fc_hz).log2());
            response.re.push(re);
            response.im.push(im);
        }
        response
    }

    fn lr_pair(fc_hz: f64) -> CrossoverPair {
        CrossoverPair {
            low_channel: "SW".to_string(),
            high_channel: "MAIN".to_string(),
            fc_hz,
            family: FilterFamily::LinkwitzRiley,
            order: 4,
        }
    }

    #[test]
    fn flat_in_phase_sum_passes() {
        let freqs = grid(40.0, 160.0, 49);
        // 两侧各 0.5 同相求和 = 1.0，恒平坦、fc 处相位差 0。
        let low = centred(&freqs, 80.0, |_| (0.5, 0.0));
        let high = centred(&freqs, 80.0, |_| (0.5, 0.0));
        let verdict =
            judge_pair_sum(&low, &high, &lr_pair(80.0), &PairSumLimits::default()).expect("judge");
        assert!(verdict.passed(), "{verdict:?}");
        assert!(verdict.flatness_db.abs() <= 1e-9, "{verdict:?}");
        assert!(verdict.phase_at_fc_deg.abs() <= 1e-9, "{verdict:?}");
        assert_eq!(verdict.designed_polarity, Polarity::Normal);
        assert!(verdict.band_hz.0 < 80.0 && verdict.band_hz.1 > 80.0);
    }

    #[test]
    fn inverted_phase_fails_the_phase_criterion() {
        let freqs = grid(40.0, 160.0, 49);
        let low = centred(&freqs, 80.0, |_| (0.5, 0.0));
        let high = centred(&freqs, 80.0, |_| (-0.45, 0.0));
        let verdict =
            judge_pair_sum(&low, &high, &lr_pair(80.0), &PairSumLimits::default()).expect("judge");
        assert!(verdict.phase_ok == false, "{verdict:?}");
        assert!(
            (verdict.phase_at_fc_deg - 180.0).abs() <= 1e-9,
            "{verdict:?}"
        );
        assert_eq!(verdict.failures(), vec!["E_XOVR_PAIR_PHASE"]);
    }

    #[test]
    fn a_dip_inside_the_band_fails_flatness() {
        let freqs = grid(40.0, 160.0, 49);
        let low = centred(&freqs, 80.0, |_| (0.5, 0.0));
        // 高频侧在 fc 附近塌掉 -> 求和出现 6 dB 凹陷。
        let high = centred(&freqs, 80.0, |octave| {
            let weight = (octave.abs() * 6.0).min(1.0);
            (0.5 * weight, 0.0)
        });
        let verdict =
            judge_pair_sum(&low, &high, &lr_pair(80.0), &PairSumLimits::default()).expect("judge");
        assert!(!verdict.flatness_ok, "{verdict:?}");
        assert!(verdict.failures().contains(&"E_XOVR_PAIR_FLATNESS"));
        assert!(verdict.flatness_db > 3.0, "{verdict:?}");
    }

    #[test]
    fn butterworth_even_order_reports_its_designed_polarity() {
        let freqs = grid(40.0, 160.0, 49);
        let low = centred(&freqs, 80.0, |_| (0.5, 0.0));
        let high = centred(&freqs, 80.0, |_| (0.5, 0.0));
        let pair = CrossoverPair {
            low_channel: "SW".to_string(),
            high_channel: "MAIN".to_string(),
            fc_hz: 80.0,
            family: FilterFamily::Butterworth,
            order: 4,
        };
        let verdict = judge_pair_sum(&low, &high, &pair, &PairSumLimits::default()).expect("judge");
        // 诊断字段：偶数阶 BW 的设计极性是反相；但判定仍要求「实际求和同相」。
        assert_eq!(verdict.designed_polarity, Polarity::Inverted);
        assert!(verdict.phase_ok, "{verdict:?}");
    }

    #[test]
    fn mismatched_grids_are_rejected_instead_of_resampled() {
        let low = centred(&grid(40.0, 160.0, 49), 80.0, |_| (0.5, 0.0));
        let high = centred(&grid(40.0, 160.0, 48), 80.0, |_| (0.5, 0.0));
        let error = judge_pair_sum(&low, &high, &lr_pair(80.0), &PairSumLimits::default())
            .expect_err("different grids must be rejected");
        assert_eq!(error.code(), INPUT);
        assert!(error.message().contains("same frequency grid"), "{error}");
    }

    #[test]
    fn too_few_points_and_out_of_range_fc_are_rejected() {
        let freqs = grid(40.0, 160.0, 49);
        let low = centred(&freqs, 80.0, |_| (0.5, 0.0));
        let high = centred(&freqs, 80.0, |_| (0.5, 0.0));

        // 带宽极窄 -> 带内不足 3 点。
        let narrow = PairSumLimits {
            band_octaves: 0.001,
            ..PairSumLimits::default()
        };
        let error =
            judge_pair_sum(&low, &high, &lr_pair(80.0), &narrow).expect_err("too few points");
        assert_eq!(error.code(), PAIR);

        // fc 在栅格之外。
        let error = judge_pair_sum(&low, &high, &lr_pair(1000.0), &PairSumLimits::default())
            .expect_err("fc outside range");
        assert_eq!(error.code(), INPUT);
    }

    #[test]
    fn phase_wraps_across_the_180_boundary() {
        // 350° 与 0° 的实际距离是 10°，不是 350°。
        assert!((angular_distance_deg(350.0, 0.0) - 10.0).abs() <= 1e-9);
        assert!((angular_distance_deg(-350.0, 0.0) - 10.0).abs() <= 1e-9);
        assert!((angular_distance_deg(180.0, 0.0) - 180.0).abs() <= 1e-9);
    }

    #[test]
    fn percentile_interpolates_between_ranks() {
        let sorted = [0.0, 1.0, 2.0, 3.0, 4.0];
        assert!((percentile(&sorted, 0.5) - 2.0).abs() <= 1e-12);
        assert!((percentile(&sorted, 0.0) - 0.0).abs() <= 1e-12);
        assert!((percentile(&sorted, 1.0) - 4.0).abs() <= 1e-12);
        assert!(percentile(&[], 0.5).is_nan());
    }
}

#[cfg(test)]
mod contract_tests {
    use super::*;

    fn side(channel: &str, family: FilterFamily, order: u8, mode: CrossoverMode) -> CrossoverSide {
        CrossoverSide {
            channel: channel.to_string(),
            family,
            order,
            mode,
        }
    }

    /// daemon lead 2026-12-09 给的样例（id = "motu:2|motu:3"，low=motu:3 / high=motu:2）。
    fn sample_spec() -> CrossoverPairSpec {
        CrossoverPairSpec {
            id: "motu:2|motu:3".to_string(),
            fc_hz: 80.0,
            low: side("motu:3", FilterFamily::LinkwitzRiley, 4, CrossoverMode::Iir),
            high: side("motu:2", FilterFamily::LinkwitzRiley, 4, CrossoverMode::Iir),
        }
    }

    #[test]
    fn documented_sample_pair_passes() {
        assert!(validate_pair_specs(&[sample_spec()]).is_ok());
        let pair = pair_from_spec(&sample_spec());
        assert_eq!(pair.low_channel, "motu:3");
        assert_eq!(pair.high_channel, "motu:2");
        assert_eq!(pair.fc_hz, 80.0);
        assert_eq!(pair.family, FilterFamily::LinkwitzRiley);
        assert_eq!(pair.order, 4);
    }

    #[test]
    fn fir_requires_positive_taps_and_iir_is_distinct() {
        let mut spec = sample_spec();
        spec.low = side(
            "motu:3",
            FilterFamily::LinkwitzRiley,
            4,
            CrossoverMode::Fir { taps: 4096 },
        );
        spec.high = spec.low.clone();
        spec.high.channel = "motu:2".to_string();
        assert!(validate_pair_specs(&[spec.clone()]).is_ok());

        // taps = 0 是「该用 iir 却写成 fir」的典型错误，必须拒。
        spec.low = side(
            "motu:3",
            FilterFamily::LinkwitzRiley,
            4,
            CrossoverMode::Fir { taps: 0 },
        );
        let error = validate_pair_specs(&[spec]).expect_err("fir taps 0 must be rejected");
        assert_eq!(error.code(), INPUT);
        assert!(error.message().contains("taps is 0"), "{error}");
        assert_eq!(CrossoverMode::Iir.as_str(), "iir");
    }

    #[test]
    fn duplicate_ids_empty_ids_and_same_channel_are_rejected() {
        let mut duplicate = sample_spec();
        assert_eq!(
            validate_pair_specs(&[sample_spec(), duplicate.clone()])
                .expect_err("duplicate id")
                .code(),
            INPUT
        );
        duplicate.id = "  ".to_string();
        assert_eq!(
            validate_pair_specs(&[duplicate])
                .expect_err("empty id")
                .code(),
            INPUT
        );
        let mut same = sample_spec();
        same.high = same.low.clone();
        assert_eq!(
            validate_pair_specs(&[same])
                .expect_err("same channel")
                .code(),
            INPUT
        );
    }

    #[test]
    fn asymmetric_families_are_allowed_and_only_flagged() {
        // daemon lead 2026-12-09：低音 LR4 + 主箱 LR2 是合法配置（保护下限不同）。
        // 判据该由求和结果说话，前置校验不许替它下结论。
        let mut spec = sample_spec();
        spec.high = side("motu:2", FilterFamily::LinkwitzRiley, 2, CrossoverMode::Iir);
        assert!(
            validate_pair_specs(&[spec.clone()]).is_ok(),
            "asymmetric family/order must not be rejected"
        );

        let freqs: Vec<f64> = (0..49)
            .map(|index| 40.0 + (160.0_f64 - 40.0) * index as f64 / 48.0)
            .collect();
        let flat = |_octave: f64| (0.5_f64, 0.0_f64);
        let mut low = ComplexResponse {
            freq_hz: freqs.clone(),
            re: Vec::new(),
            im: Vec::new(),
        };
        let mut high = low.clone();
        for &freq in &freqs {
            let (re, im) = flat((freq / 80.0).log2());
            low.re.push(re);
            low.im.push(im);
            high.re.push(re);
            high.im.push(im);
        }
        let verdict =
            judge_pair_sum_spec(&low, &high, &spec, &PairSumLimits::default()).expect("judge");
        assert!(verdict.pair_mismatch, "{verdict:?}");
        // 标记不影响 pass/fail：判据只看求和结果。
        assert!(verdict.passed(), "{verdict:?}");
        assert!(verdict.failures().is_empty(), "{verdict:?}");

        // 对称的一对则不带标记。
        let symmetric = judge_pair_sum_spec(&low, &high, &sample_spec(), &PairSumLimits::default())
            .expect("judge");
        assert!(!symmetric.pair_mismatch, "{symmetric:?}");
    }

    #[test]
    fn odd_linkwitz_riley_order_is_rejected() {
        let mut spec = sample_spec();
        spec.low.order = 3;
        spec.high.order = 3;
        assert_eq!(validate_pair_specs(&[spec]).expect_err("LR3").code(), INPUT);
    }

    fn band(channel: &str, lo: f64, hi: f64, why: ExcludedReason) -> ExcludedBand {
        ExcludedBand {
            channel: channel.to_string(),
            f_lo_hz: lo,
            f_hi_hz: hi,
            why,
        }
    }

    #[test]
    fn excluded_bands_count_always_equals_bands_length() {
        // 契约硬约束：count 恒等于 bands.length。这里用代码结构保证，再用测试锁死。
        let excluded = ExcludedBands::new(vec![
            band("motu:5", 35.0, 75.0, ExcludedReason::SingleBand),
            band("motu:1", 18000.0, 20000.0, ExcludedReason::NoExcitation),
        ]);
        assert_eq!(excluded.count(), excluded.bands().len());
        assert_eq!(excluded.count(), 2);
        let json = excluded.to_json();
        assert!(json.starts_with("{\"count\":2"), "{json}");
        assert!(json.contains("\"why\":\"single_band\""), "{json}");
        assert!(json.contains("\"why\":\"no_excitation\""), "{json}");
    }

    #[test]
    fn empty_excluded_bands_serialise_to_zero_null_and_empty_array() {
        let excluded = ExcludedBands::default();
        assert!(excluded.is_empty());
        assert_eq!(excluded.count(), 0);
        assert!(excluded.reason().is_none());
        assert_eq!(
            excluded.to_json(),
            "{\"count\":0,\"reason\":null,\"bands\":[]}"
        );
    }

    #[test]
    fn reason_groups_by_why_in_a_fixed_order() {
        let excluded = ExcludedBands::new(vec![
            band("a", 1.0, 2.0, ExcludedReason::Gap),
            band("b", 3.0, 4.0, ExcludedReason::SingleBand),
            band("c", 5.0, 6.0, ExcludedReason::SingleBand),
        ]);
        let reason = excluded.reason().expect("reason");
        // 固定顺序：single_band 在 gap 之前；同类合并计数。
        assert!(reason.contains("有 3 个频带未参与判定"), "{reason}");
        assert!(reason.contains("2 个只有单侧响应"), "{reason}");
        assert!(reason.contains("1 个无喇叭覆盖"), "{reason}");
        let single = reason.find("只有单侧响应").expect("single");
        let gap = reason.find("无喇叭覆盖").expect("gap");
        assert!(single < gap, "{reason}");
    }

    #[test]
    fn excluded_reason_closed_set_strings_are_stable() {
        assert_eq!(ExcludedReason::SingleBand.as_str(), "single_band");
        assert_eq!(ExcludedReason::Gap.as_str(), "gap");
        assert_eq!(ExcludedReason::NoExcitation.as_str(), "no_excitation");
        assert_eq!(ExcludedReason::OutOfRange.as_str(), "out_of_range");
        assert_eq!(ExcludedReason::PairMismatch.as_str(), "pair_mismatch");
    }
}

#[cfg(test)]
mod daemon_bridge_tests {
    use super::*;
    use khaen_designer::crossover::CrossoverType;

    #[test]
    fn every_daemon_type_maps_to_a_family_and_order_that_accepts_it() {
        for kind in CrossoverType::ALL {
            let text = kind.as_str();
            let side = side_from_daemon_type("motu:1", text, CrossoverMode::Iir).expect(text);
            assert!(side.family.accepts_order(side.order), "{text} -> {side:?}");
            assert_eq!(usize::from(side.order), kind.order(), "{text}");
            let expected = if kind.is_linkwitz_riley() {
                FilterFamily::LinkwitzRiley
            } else {
                FilterFamily::Butterworth
            };
            assert_eq!(side.family, expected, "{text}");
        }
    }

    #[test]
    fn type_text_is_case_insensitive_and_unknown_text_is_rejected() {
        let lower = side_from_daemon_type("motu:1", "bw3", CrossoverMode::Iir).expect("bw3");
        assert_eq!((lower.family, lower.order), (FilterFamily::Butterworth, 3));
        let error = side_from_daemon_type("motu:1", "LR3", CrossoverMode::Iir).expect_err("LR3");
        assert_eq!(error.code(), INPUT);
        assert!(
            error.message().contains("unknown crossover type"),
            "{error}"
        );
    }

    #[test]
    fn equal_corners_collapse_to_one_fc() {
        assert_eq!(shared_corner_hz(80.0, 80.0).expect("equal"), 80.0);
    }

    #[test]
    fn asymmetric_corners_are_refused_with_both_values_named() {
        let error = shared_corner_hz(80.0, 100.0).expect_err("asymmetric");
        assert_eq!(error.code(), INPUT);
        let text = error.message();
        assert!(text.contains("80") && text.contains("100"), "{text}");
        assert!(text.contains("cannot represent"), "{text}");
    }

    #[test]
    fn half_open_and_absent_crossovers_are_refused() {
        assert_eq!(
            shared_corner_hz(0.0, 100.0).expect_err("hpf=0").code(),
            INPUT
        );
        assert_eq!(
            shared_corner_hz(80.0, 0.0).expect_err("lpf=0").code(),
            INPUT
        );
        assert_eq!(shared_corner_hz(0.0, 0.0).expect_err("none").code(), INPUT);
        assert_eq!(
            shared_corner_hz(f64::NAN, 80.0).expect_err("nan").code(),
            INPUT
        );
    }
}
