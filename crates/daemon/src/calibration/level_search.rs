//! 校准驱动电平的闭环搜索（T372a，D-050）：**只做决策，不碰设备**。
//!
//! # 为什么不能"预测"声压（D-050）
//!
//! 2026-12-14 N150 + MOTU UltraLite-mk5 + UMIK-1 真机实测：**同一个 -24 dBFS 扫频**，各声道的
//! 峰值声压分别是前置 93 dB SPL、顶置 98–101 dB SPL、低音炮 107.9 dB SPL——同一个数字驱动
//! 电平在不同声道之间差 13 dB 以上，而这是喇叭灵敏度 + 功放增益 + 房间位置共同决定的，没有
//! 可靠先验。更麻烦的是**大信号压缩**：顶置在 -24 dBFS 时的隐含链路增益是 122.4 / 124.9 dB，
//! 降到 -44.9 dBFS 时变成 130.0 / 131.0 dB——同一条通道，增益本身随电平变了 6–8 dB。
//!
//! 所以"用上一轮测到的增益线性外推下一轮电平"在压缩、换线、改音量之后必然失准；D-050 因此
//! **否掉了预测**，也否掉了在 khaen dev sound gate 里预测声压来拒绝的做法（gate 仍只查文件
//! 峰值 <= -24 dBFS）。用户原话：「你没有办法预测声压，所以才有 pid 从低电平调声压的需求」。
//!
//! # 那就闭环：从下往上逼近
//!
//! 测量前先跑一次**低电平的短探针**，读实测声压、按误差修正驱动电平，误差收敛到目标 ± 容差
//! 内才开始正式测量。本模块只做这一件事的**决策**：
//!
//! ```text
//! 探针实测 spl_peak_db ──> delta = target_spl - spl_peak
//!        |                        |
//!        |  abs(delta) <= tolerance -> 该通道收敛（电平保持不动）
//!        +- 否则 next = level + clamp(delta, ±max_step)，再夹到 [min, max] dBFS
//! ```
//!
//! 每轮把"这一轮实测到的电平/声压 + 下一轮电平 + 逐通道判决"交回给调用方
//! ([`RoundOutcome`] 可 serde 序列化，直接进 job 报告）。
//!
//! # 从下往上逼近的安全边界（为什么不会先放一声大的）
//!
//! 修正量取**实测误差本身**（delta），只在超过 [`LevelSearchConfig::max_step_db`] 时截断：
//!
//! - 链路压缩时 d(spl)/d(level) <= 1 dB/dB（本机实测约 0.38–1.0 dB/dB）：从低于目标的电平
//!   出发，走满 delta 之后实测仍在目标以下或正好命中，**不会越过目标**；
//! - 只有两种情况会先超高：①起始电平本身选得比目标高（真机 -24 dBFS 已经 93–107.9 dB SPL）；
//!   ②链路某段是"扩张"的（d(spl)/d(level) > 1）。两种都不猜、也不含糊：该通道当轮的
//!   [`ChannelDecision::overshoot_db`] 记下超出目标多少 dB，下一轮**立即下调**（D-050 允许
//!   的唯一回调用例），后续轮次不会再上行；
//! - 收敛判定只看本轮实测值，绝不按"第 N 轮应该差不多了"推断。轮次用完仍不收敛 =
//!   [`RoundStatus::Exhausted`]；电平顶到 [`LevelSearchConfig::min_level_dbfs`] /
//!   [`LevelSearchConfig::max_level_dbfs`] 仍差 = [`RoundStatus::Impossible`]。两者都
//!   **不给下一轮电平**，也不产生任何"收敛"信号（[`RoundStatus::Converged`] 只在本轮所有
//!   通道的实测都在容差内时出现）。
//!
//! # 通道集合必须逐轮一致
//!
//! 每轮调用时 current_levels 是上一轮给出的电平（首轮是起始电平），probes 是本轮**所有**通道的
//! 实测。两者通道集合不一致（少测、多测、重复出现）一律判
//! [`RoundStatus::Impossible`]——绝不悄悄丢通道，也绝不拿缺测通道的旧电平冒充本轮结果。
//! 真实链路里"某通道没测到"通常是采集/路由断了，按收敛处理会把错误电平和错误声压写进产物。
//!
//! # 起始电平
//!
//! [`LevelSearchConfig::start_offset_db`] 是**探针的绝对起始驱动电平（dBFS）**：默认
//! -20 dBFS 即"满量程以下 20 dB"，夹到 [min_level_dbfs, max_level_dbfs]（D-050 的"且不低于
//! -60 dBFS"就是 min_level_dbfs 的默认值）。它**不是对声压的预测**：真机上 -24 dBFS 已经
//! 93–107.9 dB SPL。接线（T372b）可以、也应该按现场选一个足够低的起始电平（例如 -50 dBFS），
//! 再交给本模块从实测往上逼近——[`next_round`] 的输入本来就是调用方给的每通道电平，不依赖
//! [`LevelSearchConfig::initial_levels`]。
//!
//! # 稳定错误码（给 job 用）
//!
//! - [`E_LEVEL_SEARCH_INVALID`]：配置非法（非有限 / 越界），[`next_round`] 直接返回
//!   [`LevelSearchError`]；
//! - [`E_LEVEL_SEARCH_NOT_CONVERGED`]：[`RoundStatus::Exhausted`]（轮次用完仍不收敛）；
//! - [`E_LEVEL_SEARCH_IMPOSSIBLE`]：[`RoundStatus::Impossible`]（顶到电平边界 /
//!   通道集合不符 / 实测不可用）。
//!
//! [`RoundOutcome::code`] 恒等于 status.code()：job 侧只读字段即可，不必自己映射。
//!
//! # 范围
//!
//! 本模块**只做决策**：不打开设备、不出声、不采集、不读写文件、不预测声压。实测值由调用方
//! （T372b 的 measure job）填进 [`LevelProbe`]；本模块只回答"下一轮每个通道打多少 dBFS、
//! 这一轮算不算收敛/不可能"。纯 CPU + 少量 Vec 分配，不在 RT 路径上调用。

// T372b 已接线（`measure_job::run_level_search` 用它做每轮决策），所以不再需要 crate 级
// `#![allow(dead_code)]`。

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

// ===========================================================================
// 常量 / 错误码
// ===========================================================================

/// 目标峰值声压默认值（dB SPL）：四步校准的驱动电平目标。
pub const DEFAULT_TARGET_SPL_DB: f64 = 80.0;
/// 目标峰值声压下限（dB SPL）。
pub const MIN_TARGET_SPL_DB: f64 = 60.0;
/// 目标峰值声压上限（dB SPL）。
pub const MAX_TARGET_SPL_DB: f64 = 95.0;
/// 收敛容差默认值（dB）：|目标 - 实测| <= 容差即该通道收敛。
pub const DEFAULT_TOLERANCE_DB: f64 = 1.0;
/// 收敛容差下限（dB）。
pub const MIN_TOLERANCE_DB: f64 = 0.1;
/// 收敛容差上限（dB）。
pub const MAX_TOLERANCE_DB: f64 = 6.0;
/// 最多探针轮数默认值。
pub const DEFAULT_MAX_ROUNDS: u32 = 4;
/// 最多探针轮数下限。
pub const MIN_MAX_ROUNDS: u32 = 1;
/// 最多探针轮数上限。
pub const MAX_MAX_ROUNDS: u32 = 8;
/// 探针起始驱动电平默认值（dBFS）：满量程以下 20 dB。
pub const DEFAULT_START_OFFSET_DB: f64 = -20.0;
/// 探针起始驱动电平下限（dBFS）。
pub const MIN_START_OFFSET_DB: f64 = -60.0;
/// 探针起始驱动电平上限（dBFS）：起始电平绝不高于 -6 dBFS。
pub const MAX_START_OFFSET_DB: f64 = -6.0;
/// 单轮最大修正步长默认值（dB）。
pub const DEFAULT_MAX_STEP_DB: f64 = 6.0;
/// 单轮最大修正步长下限（dB）。
pub const MIN_MAX_STEP_DB: f64 = 1.0;
/// 单轮最大修正步长上限（dB）。
pub const MAX_MAX_STEP_DB: f64 = 20.0;
/// 允许的最低驱动电平默认值（dBFS）。
pub const DEFAULT_MIN_LEVEL_DBFS: f64 = -60.0;
/// 允许的最高驱动电平默认值（dBFS）：0 dBFS 是数字满量程，默认留 1 dB 余量。
pub const DEFAULT_MAX_LEVEL_DBFS: f64 = -1.0;
/// 驱动电平的数值比较容差（dB）：只用于判"已经顶到边界"。
pub const LEVEL_EPSILON_DB: f64 = 1e-9;

/// 稳定错误码：配置/入参非法（非有限值或越界）——调用方给错，不是测量数据坏。
pub const E_LEVEL_SEARCH_INVALID: &str = "E_LEVEL_SEARCH_INVALID";
/// 稳定错误码：轮次用完仍不收敛（[`RoundStatus::Exhausted`]）。
pub const E_LEVEL_SEARCH_NOT_CONVERGED: &str = "E_LEVEL_SEARCH_NOT_CONVERGED";
/// 稳定错误码：目标不可达（[`RoundStatus::Impossible`]：顶到电平边界 / 通道集合不符 /
/// 实测不可用）。绝不继续猜，也绝不假装收敛。
pub const E_LEVEL_SEARCH_IMPOSSIBLE: &str = "E_LEVEL_SEARCH_IMPOSSIBLE";

/// 稳定错误码全集（job 报告里可用来断言"只出现这三个"）。
pub const LEVEL_SEARCH_ERROR_CODES: [&str; 3] = [
    E_LEVEL_SEARCH_INVALID,
    E_LEVEL_SEARCH_NOT_CONVERGED,
    E_LEVEL_SEARCH_IMPOSSIBLE,
];

// ===========================================================================
// 错误
// ===========================================================================

/// 电平搜索的**调用方错误**：只用于配置/入参非法（[`E_LEVEL_SEARCH_INVALID`]）。
///
/// "这轮不收敛 / 目标不可达"**不是**这个错误，而是 [`RoundOutcome`] 的决策结果（带同样的
/// 稳定码）——那样才能把每轮的实测值和下一轮电平一起带出来。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LevelSearchError {
    code: String,
    field: Option<String>,
    message: String,
}

impl LevelSearchError {
    /// 构造（field 是出错字段名；没有具体字段时给 None）。
    pub fn new(code: &str, field: Option<&str>, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            field: field.map(str::to_string),
            message: message.into(),
        }
    }

    /// 配置/入参非法（稳定码 [`E_LEVEL_SEARCH_INVALID`]）。
    fn invalid(field: &str, message: impl Into<String>) -> Self {
        Self::new(E_LEVEL_SEARCH_INVALID, Some(field), message)
    }

    /// 稳定错误码。
    pub fn code(&self) -> &str {
        &self.code
    }

    /// 出错字段（如 target_spl_db / max_rounds / channels / round）。
    pub fn field(&self) -> Option<&str> {
        self.field.as_deref()
    }

    /// 人读消息（必带具体数值）。
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for LevelSearchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for LevelSearchError {}

/// 校验一个 f64 字段：必须有限且在 [min, max] 内。
fn validate_finite_in_range(
    value: f64,
    field: &'static str,
    min: f64,
    max: f64,
) -> Result<(), LevelSearchError> {
    if !value.is_finite() {
        return Err(LevelSearchError::invalid(
            field,
            format!("{field} 必须是有限数，收到 {value}"),
        ));
    }
    if !(min..=max).contains(&value) {
        return Err(LevelSearchError::invalid(
            field,
            format!("{field} 必须在 [{min}, {max}] 内，收到 {value}"),
        ));
    }
    Ok(())
}

// ===========================================================================
// 配置
// ===========================================================================

/// 闭环电平搜索的配置（serde 可序列化，job 报告里原样记录）。
///
/// 全部字段都有默认值（LevelSearchConfig::default）；#[serde(default)] 让 job 报告里只写
/// 改动过的字段也能反序列化。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LevelSearchConfig {
    /// 目标峰值声压（dB SPL；默认 80.0，允许 60.0..=95.0）。
    pub target_spl_db: f64,
    /// 收敛容差（dB；默认 1.0，允许 0.1..=6.0）。
    pub tolerance_db: f64,
    /// 最多探针轮数（默认 4，允许 1..=8；用满仍不收敛 = RoundStatus::Exhausted）。
    pub max_rounds: u32,
    /// 探针起始驱动电平（dBFS；默认 -20.0 = 满量程以下 20 dB，允许 -60.0..=-6.0），
    /// 使用前夹到 [min_level_dbfs, max_level_dbfs]。**不是声压预测**，见模块文档。
    pub start_offset_db: f64,
    /// 单轮最大修正步长（dB；默认 6.0，允许 1.0..=20.0）。
    pub max_step_db: f64,
    /// 允许的最低驱动电平（dBFS；默认 -60.0）。
    pub min_level_dbfs: f64,
    /// 允许的最高驱动电平（dBFS；默认 -1.0，不得高于 0 dBFS 满量程）。
    pub max_level_dbfs: f64,
}

impl Default for LevelSearchConfig {
    fn default() -> Self {
        Self {
            target_spl_db: DEFAULT_TARGET_SPL_DB,
            tolerance_db: DEFAULT_TOLERANCE_DB,
            max_rounds: DEFAULT_MAX_ROUNDS,
            start_offset_db: DEFAULT_START_OFFSET_DB,
            max_step_db: DEFAULT_MAX_STEP_DB,
            min_level_dbfs: DEFAULT_MIN_LEVEL_DBFS,
            max_level_dbfs: DEFAULT_MAX_LEVEL_DBFS,
        }
    }
}

impl LevelSearchConfig {
    /// 校验配置：非有限 / 越界一律 E_LEVEL_SEARCH_INVALID，消息带具体数值与字段名。
    pub fn validate(&self) -> Result<(), LevelSearchError> {
        validate_finite_in_range(
            self.target_spl_db,
            "target_spl_db",
            MIN_TARGET_SPL_DB,
            MAX_TARGET_SPL_DB,
        )?;
        validate_finite_in_range(
            self.tolerance_db,
            "tolerance_db",
            MIN_TOLERANCE_DB,
            MAX_TOLERANCE_DB,
        )?;
        validate_finite_in_range(
            self.max_step_db,
            "max_step_db",
            MIN_MAX_STEP_DB,
            MAX_MAX_STEP_DB,
        )?;
        validate_finite_in_range(
            self.start_offset_db,
            "start_offset_db",
            MIN_START_OFFSET_DB,
            MAX_START_OFFSET_DB,
        )?;
        if !(MIN_MAX_ROUNDS..=MAX_MAX_ROUNDS).contains(&self.max_rounds) {
            let received = self.max_rounds;
            return Err(LevelSearchError::invalid(
                "max_rounds",
                format!(
                    "max_rounds 必须在 [{MIN_MAX_ROUNDS}, {MAX_MAX_ROUNDS}] 内，收到 {received}"
                ),
            ));
        }
        if !self.min_level_dbfs.is_finite() {
            let received = self.min_level_dbfs;
            return Err(LevelSearchError::invalid(
                "min_level_dbfs",
                format!("min_level_dbfs 必须是有限数，收到 {received}"),
            ));
        }
        if !self.max_level_dbfs.is_finite() {
            let received = self.max_level_dbfs;
            return Err(LevelSearchError::invalid(
                "max_level_dbfs",
                format!("max_level_dbfs 必须是有限数，收到 {received}"),
            ));
        }
        if self.max_level_dbfs > 0.0 {
            let received = self.max_level_dbfs;
            return Err(LevelSearchError::invalid(
                "max_level_dbfs",
                format!(
                    "max_level_dbfs 是数字驱动电平上限，不能高于 0 dBFS（满量程），收到 {received}"
                ),
            ));
        }
        if self.min_level_dbfs >= self.max_level_dbfs {
            let min = self.min_level_dbfs;
            let max = self.max_level_dbfs;
            return Err(LevelSearchError::invalid(
                "min_level_dbfs",
                format!("min_level_dbfs 必须严格小于 max_level_dbfs（收到 {min} vs {max}）"),
            ));
        }
        Ok(())
    }

    /// 起始驱动电平（dBFS）：start_offset_db 夹进 [min_level_dbfs, max_level_dbfs]。
    ///
    /// 未经 validate 的配置不替调用方猜：窗口非法时原样返回起始值（由 validate 负责报错）。
    pub fn start_level_dbfs(&self) -> f64 {
        let low = self.min_level_dbfs;
        let high = self.max_level_dbfs;
        if low.is_finite() && high.is_finite() && low < high {
            self.start_offset_db.clamp(low, high)
        } else {
            self.start_offset_db
        }
    }

    /// 首轮探针电平：每通道一个，取 start_level_dbfs。
    ///
    /// 只做起始电平的便利函数；next_round 不依赖它（调用方可以按现场直接给更低的起始电平）。
    /// channels 应唯一——重复由 next_round 判成 RoundStatus::Impossible，这里不静默去重。
    pub fn initial_levels(&self, channels: &[u32]) -> Vec<(u32, f64)> {
        let level_dbfs = self.start_level_dbfs();
        channels
            .iter()
            .map(|&channel| (channel, level_dbfs))
            .collect()
    }
}

// ===========================================================================
// 一轮实测 / 一轮判决
// ===========================================================================

/// 一条通道一轮探针的实测结果（调用方测量后填）。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct LevelProbe {
    /// 输出通道号（与工程里的 DAC 通道一致）。
    pub channel: u32,
    /// 这一轮**实际使用**的数字驱动电平（dBFS；只用于报告，决策以调用方给的当前电平为准）。
    pub level_dbfs: f64,
    /// 这一轮实测的峰值声压（dB SPL；口径 = khaen-calibration::measure::spl_from_dbfs，
    /// 即 dBFS + SPL_OFFSET_DB 112.2 dB）。
    pub spl_peak_db: f64,
}

/// 一轮的判决状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoundStatus {
    /// 还没收敛，但还有轮次：用 next_levels 再打一轮探针。
    Continue,
    /// 所有通道本轮实测都在目标 ± 容差内（**唯一**的"收敛"信号）。
    Converged,
    /// 轮次用完（LevelSearchConfig::max_rounds）仍有通道不在容差内；不给下一轮电平。
    Exhausted,
    /// 不可能：电平顶到上下限仍差、通道集合不符、或实测值不可用；绝不继续猜。
    Impossible,
}

impl RoundStatus {
    /// 稳定的机器名（`snake_case`，与 serde 的 `rename_all` 输出一致）：给人读的逐轮摘要
    /// （job 失败消息）用它，避免在 daemon 侧再抄一份状态名。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Continue => "continue",
            Self::Converged => "converged",
            Self::Exhausted => "exhausted",
            Self::Impossible => "impossible",
        }
    }

    /// 是否终态（终态轮不带下一轮电平）。
    pub const fn is_terminal(self) -> bool {
        !matches!(self, Self::Continue)
    }

    /// 是否本轮全部通道收敛。
    pub const fn is_converged(self) -> bool {
        matches!(self, Self::Converged)
    }

    /// 稳定错误码：Exhausted / Impossible 各一个，其余无。
    pub const fn code(self) -> Option<&'static str> {
        match self {
            Self::Exhausted => Some(E_LEVEL_SEARCH_NOT_CONVERGED),
            Self::Impossible => Some(E_LEVEL_SEARCH_IMPOSSIBLE),
            Self::Continue | Self::Converged => None,
        }
    }
}

/// 驱动电平顶到了哪一端（ChannelDecision::limit 取值）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LevelLimit {
    /// 顶到 LevelSearchConfig::min_level_dbfs（已经最轻，还是太响）。
    Min,
    /// 顶到 LevelSearchConfig::max_level_dbfs（已经最响，还是不够）。
    Max,
}

/// 一条通道的逐轮判决（误差、是否收敛、是否超高、是否顶到边界）。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChannelDecision {
    /// 输出通道号。
    pub channel: u32,
    /// 本轮使用的驱动电平（dBFS）。
    pub level_dbfs: f64,
    /// 本轮实测峰值声压（dB SPL）。
    pub spl_peak_db: f64,
    /// 误差 target - spl_peak（dB；正 = 还差多少才够响，负 = 已经太响）。
    pub delta_db: f64,
    /// 本轮是否已收敛（|误差| <= 容差，电平保持不动）。
    pub converged: bool,
    /// 下一轮该通道的电平；终态轮（收敛/轮次用完/不可能）一律 None。
    pub next_level_dbfs: Option<f64>,
    /// 实测超过 target + tolerance 时记录超出目标多少 dB（**不静默**的超高证据）；没超高为 None。
    pub overshoot_db: Option<f64>,
    /// 顶到边界时给出哪一端（这一端仍差才判 RoundStatus::Impossible）。
    pub limit: Option<LevelLimit>,
}

/// 一轮的完整判决结果（serde 可序列化，直接进 job 报告）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RoundOutcome {
    /// 本轮编号（从 1 开始）。
    pub round: u32,
    /// 本轮各通道的实测（原样带回，便于报告逐轮记录）。
    pub probes: Vec<LevelProbe>,
    /// 下一轮每通道电平；**只有** RoundStatus::Continue 时是 Some。
    pub next_levels: Option<Vec<(u32, f64)>>,
    /// 本轮收敛的通道（升序）。
    pub converged_channels: Vec<u32>,
    /// 本轮状态。
    pub status: RoundStatus,
    /// 稳定错误码，恒等于 status.code()（Continue/Converged 为 None）。
    pub code: Option<String>,
    /// 逐通道判决（按通道号升序）。
    pub channels: Vec<ChannelDecision>,
    /// 非收敛终态的人读原因（带具体实测值与差多少 dB）；Continue/Converged 为 None。
    pub reason: Option<String>,
}

impl RoundOutcome {
    /// 是否终态（终态轮不带下一轮电平）。
    pub fn is_terminal(&self) -> bool {
        self.status.is_terminal()
    }

    /// 是否本轮全部通道收敛。
    pub fn is_converged(&self) -> bool {
        self.status.is_converged()
    }
}

// ===========================================================================
// 主算法
// ===========================================================================

/// 组装一轮判决结果：code 一律由 status 推出，保证两者永不脱节；
/// converged_channels 也恒从逐通道判决里推导。
fn build_outcome(
    round: u32,
    probes: &[LevelProbe],
    channels: Vec<ChannelDecision>,
    status: RoundStatus,
    reason: Option<String>,
    next_levels: Option<Vec<(u32, f64)>>,
) -> RoundOutcome {
    let converged_channels = channels
        .iter()
        .filter(|decision| decision.converged)
        .map(|decision| decision.channel)
        .collect();
    RoundOutcome {
        round,
        probes: probes.to_vec(),
        next_levels,
        converged_channels,
        status,
        code: status.code().map(str::to_string),
        channels,
        reason,
    }
}

/// 通道列表的人读格式（空写"无"）。
fn format_channels(channels: &[u32]) -> String {
    if channels.is_empty() {
        "无".to_string()
    } else {
        channels
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// 轮次用完但仍有通道没收敛的人读原因（带每通道实测值与差多少 dB）。
fn exhausted_reason(
    config: &LevelSearchConfig,
    round: u32,
    decisions: &[ChannelDecision],
) -> String {
    let pending: Vec<String> = decisions
        .iter()
        .filter(|decision| !decision.converged)
        .map(|decision| {
            format!(
                "通道 {} 实测 {:.1} dB SPL、差 {:+.1} dB",
                decision.channel, decision.spl_peak_db, decision.delta_db
            )
        })
        .collect();
    let target = config.target_spl_db;
    let tolerance = config.tolerance_db;
    let max_rounds = config.max_rounds;
    let pending_count = pending.len();
    format!(
        "已用满 {max_rounds} 轮（第 {round} 轮仍不收敛）：{pending_count} 个通道没进到 {target:.1}±{tolerance:.1} dB SPL——{}；不把最后一轮电平当作收敛结果使用（需加大轮次/步长、检查链路压缩或采集）",
        pending.join("；")
    )
}

/// 主算法：读本轮实测，给出下一轮每通道驱动电平与状态（**纯函数**，不改任何外部状态）。
///
/// - round：本轮编号，从 1 开始（第 1 轮 = 用起始电平打的那一轮）；
/// - current_levels：本轮**实际使用**的驱动电平（首轮 = LevelSearchConfig::initial_levels，
///   之后 = 上一轮 RoundOutcome::next_levels）；
/// - probes：本轮每通道的实测峰值声压。
///
/// 返回 Err 只表示**调用方给错**（配置非法 / round = 0 / 空通道集合）；
/// "不收敛 / 目标不可达"是 Ok 里的 RoundOutcome（带稳定码与实测值）。
pub fn next_round(
    config: &LevelSearchConfig,
    round: u32,
    current_levels: &[(u32, f64)],
    probes: &[LevelProbe],
) -> Result<RoundOutcome, LevelSearchError> {
    config.validate()?;
    if round == 0 {
        return Err(LevelSearchError::invalid(
            "round",
            "round 从 1 开始计数（第 0 轮没有实测可推进）",
        ));
    }
    if current_levels.is_empty() {
        return Err(LevelSearchError::invalid(
            "channels",
            "当前电平为空：没有通道可搜索，不给「空集合已收敛」的假信号",
        ));
    }

    let mut levels: BTreeMap<u32, f64> = BTreeMap::new();
    for &(channel, level_dbfs) in current_levels {
        if levels.insert(channel, level_dbfs).is_some() {
            let reason = format!("当前电平里通道 {channel} 重复出现：通道集合不合法，不得静默去重");
            return Ok(build_outcome(
                round,
                probes,
                Vec::new(),
                RoundStatus::Impossible,
                Some(reason),
                None,
            ));
        }
    }

    let mut measured: BTreeMap<u32, LevelProbe> = BTreeMap::new();
    for probe in probes {
        let channel = probe.channel;
        if measured.insert(channel, *probe).is_some() {
            let reason = format!("本轮实测里通道 {channel} 重复出现：通道集合不合法，不得静默去重");
            return Ok(build_outcome(
                round,
                probes,
                Vec::new(),
                RoundStatus::Impossible,
                Some(reason),
                None,
            ));
        }
    }

    let level_channels: BTreeSet<u32> = levels.keys().copied().collect();
    let measured_channels: BTreeSet<u32> = measured.keys().copied().collect();
    if level_channels != measured_channels {
        let missing: Vec<u32> = level_channels
            .difference(&measured_channels)
            .copied()
            .collect();
        let extra: Vec<u32> = measured_channels
            .difference(&level_channels)
            .copied()
            .collect();
        let level_count = level_channels.len();
        let measured_count = measured_channels.len();
        let missing_text = format_channels(&missing);
        let extra_text = format_channels(&extra);
        let reason = format!(
            "通道集合不一致：当前电平有 {level_count} 个通道、本轮实测有 {measured_count} 个通道；缺实测 [{missing_text}]、多出来 [{extra_text}]——通道集合必须逐轮一致，不得静默丢通道，也不得拿缺测通道的旧电平冒充本轮结果"
        );
        return Ok(build_outcome(
            round,
            probes,
            Vec::new(),
            RoundStatus::Impossible,
            Some(reason),
            None,
        ));
    }

    let target = config.target_spl_db;
    let tolerance = config.tolerance_db;
    let mut decisions: Vec<ChannelDecision> = Vec::with_capacity(levels.len());
    let mut next: Vec<(u32, f64)> = Vec::with_capacity(levels.len());
    let mut impossible_notes: Vec<String> = Vec::new();

    for (&channel, &level_dbfs) in &levels {
        if !level_dbfs.is_finite() {
            let reason = format!(
                "通道 {channel} 的当前电平不是有限数（{level_dbfs}）：本轮不可决策，不许猜"
            );
            return Ok(build_outcome(
                round,
                probes,
                Vec::new(),
                RoundStatus::Impossible,
                Some(reason),
                None,
            ));
        }
        let Some(probe) = measured.get(&channel).copied() else {
            let reason = format!(
                "通道 {channel} 本轮没有实测（通道集合已判一致，这是防御性检查）：本轮不可决策"
            );
            return Ok(build_outcome(
                round,
                probes,
                Vec::new(),
                RoundStatus::Impossible,
                Some(reason),
                None,
            ));
        };
        let spl_peak_db = probe.spl_peak_db;
        if !spl_peak_db.is_finite() {
            let reason = format!(
                "通道 {channel} 本轮实测峰值声压不是有限数（{spl_peak_db} dB SPL）：实测不可用，不许猜"
            );
            return Ok(build_outcome(
                round,
                probes,
                Vec::new(),
                RoundStatus::Impossible,
                Some(reason),
                None,
            ));
        }

        let delta_db = target - spl_peak_db;
        let overshoot_db = if spl_peak_db > target + tolerance {
            Some(spl_peak_db - target)
        } else {
            None
        };

        // 收敛：误差在容差内，电平保持不动。
        if delta_db.abs() <= tolerance {
            decisions.push(ChannelDecision {
                channel,
                level_dbfs,
                spl_peak_db,
                delta_db,
                converged: true,
                next_level_dbfs: Some(level_dbfs),
                overshoot_db,
                limit: None,
            });
            next.push((channel, level_dbfs));
            continue;
        }

        // 顶到边界还要往那一端走 = 不可能，绝不继续猜。
        let at_max = level_dbfs >= config.max_level_dbfs - LEVEL_EPSILON_DB;
        let at_min = level_dbfs <= config.min_level_dbfs + LEVEL_EPSILON_DB;
        let limit = if at_max && delta_db > tolerance {
            Some(LevelLimit::Max)
        } else if at_min && delta_db < -tolerance {
            Some(LevelLimit::Min)
        } else {
            None
        };
        if let Some(side) = limit {
            let (end_name, end_value) = match side {
                LevelLimit::Max => ("上限", config.max_level_dbfs),
                LevelLimit::Min => ("下限", config.min_level_dbfs),
            };
            let need = if delta_db > 0.0 { "更响" } else { "更轻" };
            impossible_notes.push(format!(
                "通道 {channel}：驱动电平已顶到{end_name} {end_value:.1} dBFS，实测峰值 {spl_peak_db:.1} dB SPL，目标 {target:.1} dB SPL（容差 ±{tolerance:.1} dB），还差 {delta_db:+.1} dB——需要{need}却已没有余量；不能再猜，需检查链路/换单元/改目标"
            ));
            decisions.push(ChannelDecision {
                channel,
                level_dbfs,
                spl_peak_db,
                delta_db,
                converged: false,
                next_level_dbfs: None,
                overshoot_db,
                limit,
            });
            continue;
        }

        // 正常修正：步长 = 实测误差，截到 ±max_step，再夹进允许窗口。
        let step_db = delta_db.clamp(-config.max_step_db, config.max_step_db);
        let next_level = (level_dbfs + step_db).clamp(config.min_level_dbfs, config.max_level_dbfs);
        decisions.push(ChannelDecision {
            channel,
            level_dbfs,
            spl_peak_db,
            delta_db,
            converged: false,
            next_level_dbfs: Some(next_level),
            overshoot_db,
            limit: None,
        });
        next.push((channel, next_level));
    }

    let all_converged = decisions.iter().all(|decision| decision.converged);
    let status = if all_converged {
        RoundStatus::Converged
    } else if !impossible_notes.is_empty() {
        RoundStatus::Impossible
    } else if round >= config.max_rounds {
        RoundStatus::Exhausted
    } else {
        RoundStatus::Continue
    };
    let reason = match status {
        RoundStatus::Impossible => Some(impossible_notes.join("；")),
        RoundStatus::Exhausted => Some(exhausted_reason(config, round, &decisions)),
        RoundStatus::Converged | RoundStatus::Continue => None,
    };
    // 终态轮不给下一轮电平：避免调用方把"轮次用完 / 不可能"的最后一轮当成可用结果。
    let next_levels = if status == RoundStatus::Continue {
        Some(next)
    } else {
        None
    };
    let channels: Vec<ChannelDecision> = if status.is_terminal() {
        decisions
            .into_iter()
            .map(|decision| ChannelDecision {
                next_level_dbfs: None,
                ..decision
            })
            .collect()
    } else {
        decisions
    };
    Ok(build_outcome(
        round,
        probes,
        channels,
        status,
        reason,
        next_levels,
    ))
}

// ===========================================================================
// 单测（纯逻辑：模拟链路注入，不碰设备）
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// 可注入的模拟链路：电平 dBFS -> 实测峰值声压 dB SPL。
    type Chain<'a> = &'a dyn Fn(u32, f64) -> f64;

    /// 测试侧驱动器：按模块的决策逐轮推进到终态（生产的驱动器由 T372b 接线）。
    fn drive(
        config: &LevelSearchConfig,
        channels: &[u32],
        chain: Chain<'_>,
        max_steps: u32,
    ) -> Vec<RoundOutcome> {
        let mut levels = config.initial_levels(channels);
        let mut outcomes: Vec<RoundOutcome> = Vec::new();
        for round in 1..=max_steps {
            let probes: Vec<LevelProbe> = levels
                .iter()
                .map(|&(channel, level_dbfs)| LevelProbe {
                    channel,
                    level_dbfs,
                    spl_peak_db: chain(channel, level_dbfs),
                })
                .collect();
            let outcome = next_round(config, round, &levels, &probes).expect("测试配置合法");
            let status = outcome.status;
            let next = outcome.next_levels.clone();
            outcomes.push(outcome);
            if status.is_terminal() {
                return outcomes;
            }
            levels = next.expect("非终态轮必须给出下一轮电平");
        }
        outcomes
    }

    /// 某个通道在本轮的实测。
    fn probe_for(outcome: &RoundOutcome, channel: u32) -> LevelProbe {
        *outcome
            .probes
            .iter()
            .find(|probe| probe.channel == channel)
            .expect("通道存在于本轮实测")
    }

    /// 任何一轮的实测声压都不得超过 ceiling_db。
    fn assert_no_measured_above(outcomes: &[RoundOutcome], ceiling_db: f64) {
        for outcome in outcomes {
            for probe in &outcome.probes {
                assert!(
                    probe.spl_peak_db <= ceiling_db + LEVEL_EPSILON_DB,
                    "第 {} 轮通道 {} 实测 {:.2} dB SPL 超过上限 {ceiling_db:.1} dB SPL",
                    outcome.round,
                    probe.channel,
                    probe.spl_peak_db
                );
            }
        }
    }

    /// 终态轮不得给出任何"下一轮电平"。
    fn assert_terminal_has_no_next_levels(outcome: &RoundOutcome) {
        if !outcome.status.is_terminal() {
            return;
        }
        assert!(
            outcome.next_levels.is_none(),
            "终态轮不得给出下一轮电平（避免把最后一轮当结果）"
        );
        assert!(
            outcome
                .channels
                .iter()
                .all(|decision| decision.next_level_dbfs.is_none()),
            "终态轮逐通道也不得给出下一轮电平"
        );
    }

    fn config_for(start_offset_db: f64, max_step_db: f64, max_rounds: u32) -> LevelSearchConfig {
        LevelSearchConfig {
            start_offset_db,
            max_step_db,
            max_rounds,
            ..LevelSearchConfig::default()
        }
    }

    /// 2026-12-14 真机实测的压缩链路（顶置一条通道）：-44.9 dBFS -> 85.1 dB SPL（低电平隐含
    /// 增益 130 dB）、-24 dBFS -> 93.0 dB SPL（压缩后增益 117 dB）；两点之间线性插值，更低
    /// 电平按低电平增益（压缩在低电平消失）。
    fn compressed_ceiling_chain(_channel: u32, level_dbfs: f64) -> f64 {
        const KNEE_LEVEL_DBFS: f64 = -44.9;
        const KNEE_SPL_DB: f64 = 85.1;
        const HIGH_LEVEL_DBFS: f64 = -24.0;
        const HIGH_SPL_DB: f64 = 93.0;
        if level_dbfs <= KNEE_LEVEL_DBFS {
            level_dbfs + 130.0
        } else {
            KNEE_SPL_DB
                + (level_dbfs - KNEE_LEVEL_DBFS) * (HIGH_SPL_DB - KNEE_SPL_DB)
                    / (HIGH_LEVEL_DBFS - KNEE_LEVEL_DBFS)
        }
    }

    /// 1 dB 电平只换来 0.2 dB SPL 的"陡压缩"链路：目标 80 dB 永远追不上。
    fn shallow_chain(_channel: u32, level_dbfs: f64) -> f64 {
        30.0 + 0.2 * (level_dbfs + 60.0)
    }

    // ①
    #[test]
    fn linear_chain_converges_in_two_rounds() {
        // 前置声道：-24 dBFS 时 93 dB SPL => 增益 117 dB，1 dB 电平 = 1 dB SPL。
        let config = config_for(-43.0, 6.0, 4);
        config.validate().expect("配置合法");
        let outcomes = drive(&config, &[0, 1], &|_channel, level| level + 117.0, 6);

        assert_eq!(outcomes.len(), 2, "线性链路应当两轮收敛");
        let first = &outcomes[0];
        assert_eq!(first.status, RoundStatus::Continue);
        assert_eq!(first.code, None);
        assert!(first.reason.is_none());
        assert_eq!(first.next_levels.as_ref().expect("下一轮电平").len(), 2);
        for probe in &first.probes {
            assert!((probe.level_dbfs - (-43.0)).abs() < LEVEL_EPSILON_DB);
            assert!((probe.spl_peak_db - 74.0).abs() < LEVEL_EPSILON_DB);
        }
        assert_eq!(first.channels[0].delta_db, 6.0);

        let last = &outcomes[1];
        assert_eq!(last.status, RoundStatus::Converged);
        assert!(last.is_converged());
        assert_eq!(last.converged_channels, vec![0, 1]);
        assert_eq!(last.code, None);
        for probe in &last.probes {
            assert!((probe.level_dbfs - (-37.0)).abs() < LEVEL_EPSILON_DB);
            assert!((probe.spl_peak_db - DEFAULT_TARGET_SPL_DB).abs() <= DEFAULT_TOLERANCE_DB);
        }
        assert_terminal_has_no_next_levels(last);
    }

    // ②
    #[test]
    fn compressive_chain_converges_without_ever_probing_above_the_target() {
        // 从下往上逼近：起始 -60 dBFS（70 dB SPL）、-54（76）、-50（80）三轮收敛。
        let config = config_for(-60.0, 6.0, 4);
        let outcomes = drive(&config, &[2], &compressed_ceiling_chain, 6);

        assert_eq!(outcomes.len(), 3, "压缩链路应当三轮收敛");
        assert_no_measured_above(&outcomes, DEFAULT_TARGET_SPL_DB + DEFAULT_TOLERANCE_DB);
        assert!(
            outcomes
                .iter()
                .all(|outcome| outcome.channels.iter().all(|d| d.overshoot_db.is_none())),
            "从下往上逼近时不该有任何超高"
        );
        let levels: Vec<f64> = outcomes
            .iter()
            .map(|outcome| probe_for(outcome, 2).level_dbfs)
            .collect();
        for pair in levels.windows(2) {
            assert!(pair[1] > pair[0], "电平必须单调上行：{levels:?}");
        }

        let last = &outcomes[2];
        assert_eq!(last.status, RoundStatus::Converged);
        let probe = probe_for(last, 2);
        assert!((probe.level_dbfs - (-50.0)).abs() < LEVEL_EPSILON_DB);
        assert!((probe.spl_peak_db - DEFAULT_TARGET_SPL_DB).abs() <= DEFAULT_TOLERANCE_DB);
    }

    // ③
    #[test]
    fn channels_with_13_db_gain_difference_converge_independently() {
        // 前置增益 117 dB、顶置 130 dB（真机实测约 13 dB 差）：目标电平分别是 -37 与 -50 dBFS。
        let config = config_for(-60.0, 6.0, 8);
        let outcomes = drive(
            &config,
            &[0, 1],
            &|channel, level| {
                if channel == 0 {
                    level + 117.0
                } else {
                    level + 130.0
                }
            },
            10,
        );

        assert_eq!(outcomes.len(), 5, "增益大的通道先收敛、增益小的后收敛");
        assert_no_measured_above(&outcomes, DEFAULT_TARGET_SPL_DB + DEFAULT_TOLERANCE_DB);
        // 第 3 轮顶置（ch1）先收敛，之后电平保持不动。
        assert_eq!(outcomes[2].converged_channels, vec![1]);
        for outcome in &outcomes[2..] {
            let ceiling = probe_for(outcome, 1);
            assert!(
                (ceiling.level_dbfs - (-50.0)).abs() < LEVEL_EPSILON_DB,
                "已收敛通道的电平必须保持不动，第 {} 轮是 {} dBFS",
                outcome.round,
                ceiling.level_dbfs
            );
            let decision = outcome
                .channels
                .iter()
                .find(|decision| decision.channel == 1)
                .expect("ch1 判决");
            assert!(decision.converged);
        }

        let last = outcomes.last().expect("有结果");
        assert_eq!(last.status, RoundStatus::Converged);
        assert_eq!(last.converged_channels, vec![0, 1]);
        let front = probe_for(last, 0);
        let ceiling = probe_for(last, 1);
        assert!((front.level_dbfs - (-37.0)).abs() < LEVEL_EPSILON_DB);
        assert!((ceiling.level_dbfs - (-50.0)).abs() < LEVEL_EPSILON_DB);
        assert!(((front.level_dbfs - ceiling.level_dbfs) - 13.0).abs() < LEVEL_EPSILON_DB);
        for probe in &last.probes {
            assert!((probe.spl_peak_db - DEFAULT_TARGET_SPL_DB).abs() <= DEFAULT_TOLERANCE_DB);
        }
    }

    // ④
    #[test]
    fn first_round_overshoot_is_recorded_and_corrected_immediately() {
        // 真机低音炮：-24 dBFS 直接 107.9 dB SPL（隐含增益 131.9 dB）。目标电平是 -51.9 dBFS。
        let config = LevelSearchConfig {
            start_offset_db: -24.0,
            max_step_db: 20.0,
            max_rounds: 8,
            ..LevelSearchConfig::default()
        };
        let outcomes = drive(&config, &[3], &|_channel, level| level + 131.9, 8);

        let first = &outcomes[0];
        assert_eq!(first.status, RoundStatus::Continue);
        let decision = &first.channels[0];
        assert!((decision.spl_peak_db - 107.9).abs() < 1e-6);
        let overshoot = decision.overshoot_db.expect("首轮超高必须记录 overshoot");
        assert!((overshoot - 27.9).abs() < 1e-6);
        let next = first.next_levels.as_ref().expect("立即下调").clone();
        assert!(
            next[0].1 < -24.0,
            "超高后必须立刻下调，实际下一轮 {} dBFS",
            next[0].1
        );
        assert!((next[0].1 - (-44.0)).abs() < 1e-9);

        assert_eq!(outcomes.len(), 3);
        let second = &outcomes[1];
        assert_eq!(second.status, RoundStatus::Continue);
        assert!(probe_for(second, 3).level_dbfs < -24.0);
        assert!(second.channels[0].overshoot_db.is_some());
        let last = &outcomes[2];
        assert_eq!(last.status, RoundStatus::Converged);
        let probe = probe_for(last, 3);
        assert!((probe.level_dbfs - (-51.9)).abs() < 1e-6);
        assert!(probe.spl_peak_db <= DEFAULT_TARGET_SPL_DB + DEFAULT_TOLERANCE_DB);
        assert_terminal_has_no_next_levels(last);
    }

    // ⑤
    #[test]
    fn unreachable_target_never_reports_convergence() {
        // A：轮次用完 -> Exhausted（不给"收敛"假信号）。
        let config = config_for(-60.0, 6.0, 4);
        let outcomes = drive(&config, &[0], &shallow_chain, 8);
        assert_eq!(outcomes.len(), 4, "max_rounds = 4");
        let last = outcomes.last().expect("有结果");
        assert_eq!(last.status, RoundStatus::Exhausted);
        assert_eq!(
            last.code.as_deref(),
            Some(E_LEVEL_SEARCH_NOT_CONVERGED),
            "Exhausted 必须带稳定码"
        );
        assert_eq!(last.status.code(), Some(E_LEVEL_SEARCH_NOT_CONVERGED));
        assert!(last.converged_channels.is_empty());
        assert!(last
            .reason
            .as_deref()
            .unwrap_or_default()
            .contains("不收敛"));
        assert_terminal_has_no_next_levels(last);
        assert!(
            outcomes
                .iter()
                .all(|outcome| outcome.status != RoundStatus::Converged),
            "追不上的目标绝不能被报成收敛"
        );

        // B：一直追到电平上限仍差 -> Impossible（步长 20 dB，4 轮就顶到 -1 dBFS）。
        let config = config_for(-60.0, 20.0, 8);
        let outcomes = drive(&config, &[0], &shallow_chain, 12);
        let last = outcomes.last().expect("有结果");
        assert_eq!(last.status, RoundStatus::Impossible);
        assert_eq!(last.code.as_deref(), Some(E_LEVEL_SEARCH_IMPOSSIBLE));
        assert_eq!(last.channels[0].limit, Some(LevelLimit::Max));
        assert!(last.converged_channels.is_empty());
        let reason = last.reason.as_deref().unwrap_or_default();
        assert!(reason.contains("顶到"), "reason: {reason}");
        assert!(
            reason.contains("-1.0"),
            "reason 必须写清顶到哪一端：{reason}"
        );
        assert_terminal_has_no_next_levels(last);
        assert!(
            outcomes
                .iter()
                .all(|outcome| outcome.status != RoundStatus::Converged),
            "不可能达标的目标绝不能被报成收敛"
        );
    }

    // ⑥
    #[test]
    fn level_capped_at_max_is_impossible_not_converged() {
        // 1 dB 电平 = 1 dB SPL，但这条链路的天花板只到 78.5 dB SPL：差 1.5 dB 永远补不上，
        // 电平顶到 -1 dBFS 仍然不够。
        let config = LevelSearchConfig {
            max_rounds: 8,
            start_offset_db: -60.0,
            max_step_db: 20.0,
            ..LevelSearchConfig::default()
        };
        let outcomes = drive(&config, &[0], &|_channel, level| level + 79.5, 12);
        let last = outcomes.last().expect("有结果");

        assert_eq!(last.status, RoundStatus::Impossible);
        assert_eq!(last.code.as_deref(), Some(E_LEVEL_SEARCH_IMPOSSIBLE));
        let decision = &last.channels[0];
        assert_eq!(decision.limit, Some(LevelLimit::Max));
        assert!((decision.level_dbfs - DEFAULT_MAX_LEVEL_DBFS).abs() < LEVEL_EPSILON_DB);
        assert!((decision.spl_peak_db - 78.5).abs() < LEVEL_EPSILON_DB);
        assert!((decision.delta_db - 1.5).abs() < LEVEL_EPSILON_DB);
        assert!(last.converged_channels.is_empty());
        assert_terminal_has_no_next_levels(last);
    }

    // ⑦
    #[test]
    fn invalid_config_is_rejected_with_the_stable_code() {
        LevelSearchConfig::default()
            .validate()
            .expect("默认配置合法");

        let cases: Vec<(&str, LevelSearchConfig)> = vec![
            (
                "target_spl_db",
                LevelSearchConfig {
                    target_spl_db: 100.0,
                    ..LevelSearchConfig::default()
                },
            ),
            (
                "target_spl_db",
                LevelSearchConfig {
                    target_spl_db: 59.0,
                    ..LevelSearchConfig::default()
                },
            ),
            (
                "tolerance_db",
                LevelSearchConfig {
                    tolerance_db: 0.0,
                    ..LevelSearchConfig::default()
                },
            ),
            (
                "tolerance_db",
                LevelSearchConfig {
                    tolerance_db: 6.5,
                    ..LevelSearchConfig::default()
                },
            ),
            (
                "max_rounds",
                LevelSearchConfig {
                    max_rounds: 0,
                    ..LevelSearchConfig::default()
                },
            ),
            (
                "max_rounds",
                LevelSearchConfig {
                    max_rounds: 9,
                    ..LevelSearchConfig::default()
                },
            ),
            (
                "start_offset_db",
                LevelSearchConfig {
                    start_offset_db: 5.0,
                    ..LevelSearchConfig::default()
                },
            ),
            (
                "start_offset_db",
                LevelSearchConfig {
                    start_offset_db: -61.0,
                    ..LevelSearchConfig::default()
                },
            ),
            (
                "max_step_db",
                LevelSearchConfig {
                    max_step_db: 0.5,
                    ..LevelSearchConfig::default()
                },
            ),
            (
                "max_step_db",
                LevelSearchConfig {
                    max_step_db: 20.5,
                    ..LevelSearchConfig::default()
                },
            ),
            (
                "target_spl_db",
                LevelSearchConfig {
                    target_spl_db: f64::NAN,
                    ..LevelSearchConfig::default()
                },
            ),
            (
                "max_level_dbfs",
                LevelSearchConfig {
                    max_level_dbfs: f64::INFINITY,
                    ..LevelSearchConfig::default()
                },
            ),
            (
                "max_level_dbfs",
                LevelSearchConfig {
                    max_level_dbfs: 0.5,
                    ..LevelSearchConfig::default()
                },
            ),
            (
                "min_level_dbfs",
                LevelSearchConfig {
                    min_level_dbfs: -1.0,
                    ..LevelSearchConfig::default()
                },
            ),
            (
                "min_level_dbfs",
                LevelSearchConfig {
                    min_level_dbfs: -0.5,
                    ..LevelSearchConfig::default()
                },
            ),
        ];

        for (field, config) in cases {
            let error = config.validate().expect_err("非法配置必须失败");
            assert_eq!(error.code(), E_LEVEL_SEARCH_INVALID, "字段 {field}");
            assert_eq!(error.field(), Some(field));
            assert!(!error.message().is_empty());
            assert!(LEVEL_SEARCH_ERROR_CODES.contains(&error.code()));
        }

        // 经 next_round 也必须是 Err（不是"假成功"的 RoundOutcome）。
        let bad = LevelSearchConfig {
            target_spl_db: 100.0,
            ..LevelSearchConfig::default()
        };
        let error = next_round(
            &bad,
            1,
            &[(0, -30.0)],
            &[LevelProbe {
                channel: 0,
                level_dbfs: -30.0,
                spl_peak_db: 70.0,
            }],
        )
        .expect_err("非法配置不能返回决策结果");
        assert_eq!(error.code(), E_LEVEL_SEARCH_INVALID);

        // 第 0 轮 / 空通道集合同样是调用方给错。
        let ok = LevelSearchConfig::default();
        let error = next_round(&ok, 0, &[(0, -30.0)], &[]).expect_err("round = 0 非法");
        assert_eq!(error.code(), E_LEVEL_SEARCH_INVALID);
        assert_eq!(error.field(), Some("round"));
        let error = next_round(&ok, 1, &[], &[]).expect_err("空通道集合非法");
        assert_eq!(error.code(), E_LEVEL_SEARCH_INVALID);
        assert_eq!(error.field(), Some("channels"));
    }

    // ⑧
    #[test]
    fn channel_set_changes_are_impossible_not_silent() {
        let config = LevelSearchConfig::default();
        let levels = [(0u32, -30.0), (1u32, -30.0)];
        let probe_0 = LevelProbe {
            channel: 0,
            level_dbfs: -30.0,
            spl_peak_db: 70.0,
        };
        let probe_1 = LevelProbe {
            channel: 1,
            level_dbfs: -30.0,
            spl_peak_db: 70.0,
        };
        let probe_2 = LevelProbe {
            channel: 2,
            level_dbfs: -30.0,
            spl_peak_db: 70.0,
        };
        let cases: Vec<(&str, Vec<LevelProbe>)> = vec![
            ("少一个通道的实测", vec![probe_0]),
            ("多一个没测过的通道", vec![probe_0, probe_1, probe_2]),
            ("同一通道实测重复", vec![probe_0, probe_0, probe_1]),
        ];
        for (label, probes) in cases {
            let outcome = next_round(&config, 1, &levels, &probes)
                .expect("通道集合不一致是决策结果，不是配置错误");
            assert_eq!(outcome.status, RoundStatus::Impossible, "{label}");
            assert_eq!(
                outcome.code.as_deref(),
                Some(E_LEVEL_SEARCH_IMPOSSIBLE),
                "{label}"
            );
            assert!(outcome.converged_channels.is_empty(), "{label}");
            assert!(outcome.next_levels.is_none(), "{label}");
            let reason = outcome.reason.as_deref().unwrap_or_default();
            assert!(reason.contains("通道"), "{label} reason: {reason}");
            assert_terminal_has_no_next_levels(&outcome);
        }

        // 当前电平列表自己重复：不静默去重。
        let outcome = next_round(&config, 1, &[(0, -30.0), (0, -30.0)], &[probe_0, probe_1])
            .expect("重复通道是决策结果");
        assert_eq!(outcome.status, RoundStatus::Impossible);
        assert_eq!(outcome.code.as_deref(), Some(E_LEVEL_SEARCH_IMPOSSIBLE));
        assert!(outcome
            .reason
            .as_deref()
            .unwrap_or_default()
            .contains("重复"));
    }

    // ⑨
    #[test]
    fn config_and_outcome_survive_a_json_round_trip() {
        let config = LevelSearchConfig {
            max_rounds: 6,
            start_offset_db: -50.0,
            ..LevelSearchConfig::default()
        };
        let json = serde_json::to_string(&config).expect("配置可序列化");
        let back: LevelSearchConfig = serde_json::from_str(&json).expect("配置可反序列化");
        assert_eq!(back, config);
        // job 报告里只写改动过的字段也能读回来（serde default）。
        let partial: LevelSearchConfig =
            serde_json::from_str(r#"{"target_spl_db": 75.0}"#).expect("部分 JSON");
        assert_eq!(partial.target_spl_db, 75.0);
        assert_eq!(partial.max_rounds, DEFAULT_MAX_ROUNDS);
        assert_eq!(partial.max_step_db, DEFAULT_MAX_STEP_DB);

        let outcomes = drive(&config, &[0], &|_channel, level| level + 130.0, 4);
        let last = outcomes.last().expect("有结果");
        let json = serde_json::to_string(last).expect("判决结果可序列化");
        assert!(json.contains("\"converged\""), "状态用 snake_case：{json}");
        let back: RoundOutcome = serde_json::from_str(&json).expect("判决结果可反序列化");
        assert_eq!(&back, last);
    }

    // ⑩
    #[test]
    fn initial_levels_clamp_the_start_into_the_allowed_window() {
        let base = LevelSearchConfig::default();
        assert_eq!(base.start_offset_db, DEFAULT_START_OFFSET_DB);
        assert_eq!(base.start_level_dbfs(), DEFAULT_START_OFFSET_DB);
        assert_eq!(
            base.initial_levels(&[0, 1]),
            vec![(0, DEFAULT_START_OFFSET_DB), (1, DEFAULT_START_OFFSET_DB)]
        );

        // 起始电平低于下限 -> 夹到 min。
        let low = LevelSearchConfig {
            start_offset_db: -60.0,
            min_level_dbfs: -40.0,
            ..LevelSearchConfig::default()
        };
        low.validate().expect("配置合法");
        assert_eq!(low.initial_levels(&[0])[0].1, -40.0);

        // 起始电平高于上限 -> 夹到 max。
        let high = LevelSearchConfig {
            start_offset_db: -6.0,
            max_level_dbfs: -12.0,
            ..LevelSearchConfig::default()
        };
        high.validate().expect("配置合法");
        assert_eq!(high.initial_levels(&[5])[0].1, -12.0);

        // 未校验的非法窗口不 panic，也不替调用方猜。
        let broken = LevelSearchConfig {
            min_level_dbfs: 0.0,
            max_level_dbfs: -10.0,
            start_offset_db: -20.0,
            ..LevelSearchConfig::default()
        };
        assert!(broken.validate().is_err());
        assert_eq!(broken.start_level_dbfs(), -20.0);
    }

    // ⑪
    #[test]
    fn step_is_capped_by_max_step_and_never_overshoots_the_target() {
        // 误差 30 dB、步长上限 6 dB：这一轮只走 6 dB。
        let config = config_for(-60.0, 6.0, 4);
        let outcome = next_round(
            &config,
            1,
            &[(0, -60.0)],
            &[LevelProbe {
                channel: 0,
                level_dbfs: -60.0,
                spl_peak_db: 50.0,
            }],
        )
        .expect("合法入参");
        assert_eq!(outcome.status, RoundStatus::Continue);
        assert_eq!(outcome.channels[0].delta_db, 30.0);
        assert_eq!(
            outcome.next_levels.as_ref().expect("下一轮"),
            &vec![(0, -54.0)]
        );
        // 误差在步长以内时走满误差（正好落在目标上，不越过）。
        let outcome = next_round(
            &config,
            2,
            &[(0, -54.0)],
            &[LevelProbe {
                channel: 0,
                level_dbfs: -54.0,
                spl_peak_db: 76.0,
            }],
        )
        .expect("合法入参");
        assert_eq!(outcome.status, RoundStatus::Continue);
        assert_eq!(
            outcome.next_levels.as_ref().expect("下一轮"),
            &vec![(0, -50.0)]
        );
        assert_eq!(outcome.channels[0].delta_db, 4.0);
    }
}
