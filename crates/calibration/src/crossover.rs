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
//! 本模块**不读 daemon 类型**，只定义 calibration 侧的输入形状；daemon 侧的
//! `GET /api/channels`（每通道 `hpf_hz/hpf_type/lpf_hz/lpf_type/is_subwoofer`）与
//! `crossover_pairs` 映射到这里即可。daemon 约定 `fc = 0` 表示该侧滤波器关闭，
//! 这里对应 [`FilterSpec::off`]（`fc_hz = None`）。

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
