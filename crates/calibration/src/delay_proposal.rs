//! 延迟补偿建议（policy = **to_earliest**）：把实测到达时间换算成每通道的建议 delay_ms。
//!
//! # 这个模块只**建议**，绝不改声音
//!
//! 产物是一份带 schema 的 JSON，**没有任何写 plan/model/设备的动作**。
//! 谁要应用它，谁自己走带闸门的那条路——本模块连去重和限幅都不做，只把数摆出来。
//!
//! # 为什么基准是「归一化到最早到达的那只」
//!
//! 备选有三：对最早、对最晚、对某个指定参考通道。
//!
//! - **对最早**（本模块）：补偿后系统总延迟最小，且**不需要动已经最早的那只**——改动面最小。
//! - 对最晚：每只都要加延迟，总延迟等于最大到达差，白等。
//! - 对指定参考：合理性取决于那个通道是否可信；一旦参考本身偏了，全部通道跟着偏。
//!
//! 所以固定 to_earliest，不做成可选项（可选项在这里只会让人选错）。
//!
//! # 为什么用秒而不是样本
//!
//! `plant_audit::normalize_to_earliest` 在**样本域**做同样的事，但它先把秒量化成整数样本，
//! 48 kHz 下就是 20.8 us 一格。本模块的输入已经是秒、输出是毫秒，中间再量化一次没有收益，
//! 只会让 delta 出现无意义的抖动。**样本域的等价物是那个函数，两者语义一致，只是精度口径不同。**
//!
//! # 判据与边界
//!
//! - `proposed = current_delay_ms + (arrival_i - min_arrival)`——**加**在现有值上，不是覆盖：
//!   实测到达时间反映的是「当前已含延迟」的系统状态。
//! - `proposed > max_delay_ms` **不截断**：截断会伪造出一个能做到的假象。标 `exceeds_limit` 并写 note。
//! - 数据缺失 / 通道重复 -> 进 `excluded`，**不猜**。
//! - `delta_ms == 0` 的通道也要输出——前端要能显示「无需调整」。

use std::fmt;

use khaen_designer::modal_peq::{ChannelPeq, ModalBand};

use crate::crossover::{BandCoverage, ExcludedBands, PairSumLimits, PairSumVerdict};

/// JSON schema 标识（daemon 端点按它对齐）。
pub const SCHEMA: &str = "khaen-delay-proposal/v1";
/// 基准策略。固定值，不是可选项。
pub const POLICY: &str = "to_earliest";
/// 建议延迟的默认上限（毫秒）。
pub const DEFAULT_MAX_DELAY_MS: f64 = 50.0;
/// 输入非法。
pub const INPUT: &str = "E_DELAY_PROPOSAL_INPUT";

/// 一条通道的一次到达时间输入。
///
/// `arrival_seconds = None` 表示**测不到**；`plant_present = false` 表示**压根没有 plant 数据**。
/// 两者要分开：前者可能是这次没测好，后者是数据管线缺了一环，处理方式不同。
#[derive(Clone, Debug, PartialEq)]
pub struct ChannelArrival {
    /// 通道标识（与 `GET /api/channels` 一致，例如 `motu:3`）。
    pub channel: String,
    /// 相对到达时间（秒）。`None` = 测不到。
    pub arrival_seconds: Option<f64>,
    /// 该通道**用户/上次校准设置的**延迟（毫秒），唯一正确来源是 `model.hot.delay_ms`。
    ///
    /// # 不能拿这两个代替（都算错）
    ///
    /// - **`channels[].attr.latency_ms`**：那是**分频延迟**（IIR=0，FIR=群延迟），
    ///   不是用户延迟。拿它当 current 会**重复计算**——FIR 通道的群延迟会被再补一遍。
    /// - **`plan.protection.delay_samples`**：那是「已含对齐补偿后的总数」，
    ///   同样不能当用户延迟用。
    ///
    /// 本模块只负责算「在现有基础上还要加多少」，不负责解释延迟从哪来；
    /// 调用方喂错，结果就是错的，而且不会报错。
    pub current_delay_ms: f64,
    /// 是否有该通道的 plant 数据。
    pub plant_present: bool,
}

impl ChannelArrival {
    /// 有测量数据的通道。
    pub fn new(channel: impl Into<String>, arrival_seconds: f64, current_delay_ms: f64) -> Self {
        Self {
            channel: channel.into(),
            arrival_seconds: Some(arrival_seconds),
            current_delay_ms,
            plant_present: true,
        }
    }

    /// 有 plant 但本次取不到到达时间的通道。
    pub fn missing_arrival(channel: impl Into<String>, current_delay_ms: f64) -> Self {
        Self {
            channel: channel.into(),
            arrival_seconds: None,
            current_delay_ms,
            plant_present: true,
        }
    }

    /// 没有 plant 数据的通道。
    pub fn without_plant(channel: impl Into<String>, current_delay_ms: f64) -> Self {
        Self {
            channel: channel.into(),
            arrival_seconds: None,
            current_delay_ms,
            plant_present: false,
        }
    }
}

/// 通道被排除的原因（**闭集**）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExclusionReason {
    /// 本次得不到到达时间。
    NoArrivalData,
    /// 通道标识重复/对不上。
    ChannelMismatch,
    /// 没有 plant 数据。
    NoPlant,
}

impl ExclusionReason {
    /// 稳定码（写进 JSON）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoArrivalData => "no_arrival_data",
            Self::ChannelMismatch => "channel_mismatch",
            Self::NoPlant => "no_plant",
        }
    }
}

/// 被排除的通道。
#[derive(Clone, Debug, PartialEq)]
pub struct ExcludedChannel {
    /// 通道标识。
    pub channel: String,
    /// 原因（闭集）。
    pub why: ExclusionReason,
}

/// 一条通道的建议。
#[derive(Clone, Debug, PartialEq)]
pub struct DelayProposalChannel {
    /// 通道标识。
    pub channel: String,
    /// 归一化后的到达时间（毫秒；最早的那只为 0）。
    pub arrival_ms: f64,
    /// 当前已生效延迟（毫秒）。
    pub current_delay_ms: f64,
    /// 建议延迟（毫秒）。
    pub proposed_delay_ms: f64,
    /// 需要增加的量（毫秒）＝ proposed - current。
    pub delta_ms: f64,
    /// 建议值超过上限（**未截断**）。
    pub exceeds_limit: bool,
}

/// 一份完整的延迟建议。
#[derive(Clone, Debug, PartialEq)]
pub struct DelayProposal {
    /// 采样率（Hz），原样回显。
    pub sample_rate_hz: f64,
    /// 参考通道（归一化基准；最早到达的那只）。
    pub reference_channel: String,
    /// 上限（毫秒）。
    pub max_delay_ms: f64,
    /// 逐通道建议。
    pub channels: Vec<DelayProposalChannel>,
    /// 被排除的通道。
    pub excluded: Vec<ExcludedChannel>,
    /// 人读的补充说明（超限、量化口径等）。
    pub notes: Vec<String>,
}

/// 建议生成失败（结构性错误，不是「某通道算不出来」）。
#[derive(Clone, Debug, PartialEq)]
pub struct DelayProposalError {
    code: &'static str,
    message: String,
}

impl DelayProposalError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// 稳定码。
    pub fn code(&self) -> &'static str {
        self.code
    }

    /// 人读信息。
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for DelayProposalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for DelayProposalError {}

/// 生成延迟建议。
///
/// 纯函数：不做 IO、不看时钟、不算设备状态。
pub fn propose_delays(
    arrivals: &[ChannelArrival],
    sample_rate_hz: f64,
    max_delay_ms: f64,
) -> Result<DelayProposal, DelayProposalError> {
    if !sample_rate_hz.is_finite() || sample_rate_hz <= 0.0 {
        return Err(DelayProposalError::new(
            INPUT,
            format!("sample_rate {sample_rate_hz} must be finite and > 0"),
        ));
    }
    if !max_delay_ms.is_finite() || max_delay_ms <= 0.0 {
        return Err(DelayProposalError::new(
            INPUT,
            format!("max_delay_ms {max_delay_ms} must be finite and > 0"),
        ));
    }
    if arrivals.is_empty() {
        return Err(DelayProposalError::new(INPUT, "no channels given"));
    }

    let mut excluded: Vec<ExcludedChannel> = Vec::new();
    let mut usable: Vec<(&str, f64, f64)> = Vec::new();
    let mut seen: Vec<&str> = Vec::new();

    for arrival in arrivals {
        let channel = arrival.channel.as_str();
        if channel.trim().is_empty() {
            return Err(DelayProposalError::new(
                INPUT,
                "channel id must not be empty",
            ));
        }
        if !arrival.current_delay_ms.is_finite() || arrival.current_delay_ms < 0.0 {
            return Err(DelayProposalError::new(
                INPUT,
                format!(
                    "channel {channel} current_delay_ms {} must be finite and >= 0",
                    arrival.current_delay_ms
                ),
            ));
        }
        if seen.contains(&channel) {
            excluded.push(ExcludedChannel {
                channel: channel.to_string(),
                why: ExclusionReason::ChannelMismatch,
            });
            continue;
        }
        seen.push(channel);

        if !arrival.plant_present {
            excluded.push(ExcludedChannel {
                channel: channel.to_string(),
                why: ExclusionReason::NoPlant,
            });
            continue;
        }
        match arrival.arrival_seconds {
            None => excluded.push(ExcludedChannel {
                channel: channel.to_string(),
                why: ExclusionReason::NoArrivalData,
            }),
            Some(seconds) => {
                if !seconds.is_finite() {
                    return Err(DelayProposalError::new(
                        INPUT,
                        format!("channel {channel} arrival {seconds} is not finite"),
                    ));
                }
                usable.push((channel, seconds, arrival.current_delay_ms));
            }
        }
    }

    if usable.is_empty() {
        return Err(DelayProposalError::new(
            INPUT,
            format!(
                "no channel has a usable arrival time; {} channel(s) were excluded",
                excluded.len()
            ),
        ));
    }

    let earliest = usable
        .iter()
        .map(|(_, seconds, _)| *seconds)
        .fold(f64::INFINITY, f64::min);
    let reference_channel = usable
        .iter()
        .find(|(_, seconds, _)| *seconds == earliest)
        .map(|(channel, _, _)| (*channel).to_string())
        .unwrap_or_default();

    let mut channels = Vec::with_capacity(usable.len());
    let mut notes = Vec::new();
    let mut capped: Vec<&str> = Vec::new();
    for (channel, seconds, current_delay_ms) in usable {
        let arrival_ms = (seconds - earliest) * 1e3;
        let proposed_delay_ms = current_delay_ms + arrival_ms;
        let exceeds_limit = proposed_delay_ms > max_delay_ms;
        if exceeds_limit {
            capped.push(channel);
        }
        channels.push(DelayProposalChannel {
            channel: channel.to_string(),
            arrival_ms,
            current_delay_ms,
            proposed_delay_ms,
            delta_ms: proposed_delay_ms - current_delay_ms,
            exceeds_limit,
        });
    }

    if !capped.is_empty() {
        notes.push(format!(
            "{} channel(s) exceed max_delay_ms {max_delay_ms:.3} ms: {}; values are NOT clamped, decide explicitly",
            capped.len(),
            capped.join(", ")
        ));
    }
    if !excluded.is_empty() {
        notes.push(format!(
            "{} channel(s) excluded and left out of the proposal; see excluded",
            excluded.len()
        ));
    }

    Ok(DelayProposal {
        sample_rate_hz,
        reference_channel,
        max_delay_ms,
        channels,
        excluded,
        notes,
    })
}

// ---------------------------------------------------------------------------
// 与分频对判定组合：一次产物里同时给出延迟建议与交接带判定
// ---------------------------------------------------------------------------

/// 延迟建议 + 分频对判定 + 未参与判定的频带。
///
/// 三部分的判定逻辑**全部来自既有实现**（plant_audit / crossover），本类型只负责装订。
#[derive(Clone, Debug, PartialEq)]
pub struct CompensationReport {
    /// 延迟建议。
    pub delay_proposal: DelayProposal,
    /// 各分频对的求和对判定。
    pub crossover_pairs: Vec<PairSumVerdict>,
    /// 未参与判定的频带。
    pub excluded_bands: ExcludedBands,
    /// 带数覆盖统计（single / pair / gap）。
    pub band_coverage: BandCoverage,
    /// 判定阈值（**原样带出，让人看得见这是经验值**）。
    pub thresholds: PairSumLimits,
    /// 随本次校准一起落地的载荷（延迟写入 + 模态 EQ + 配置指纹）。
    pub apply_plan: CalibrationApplyPlan,
}

impl CompensationReport {
    /// 装订产物。`apply_plan` 由 [`CalibrationApplyPlan::from_proposal`] 生成。
    pub fn new(
        delay_proposal: DelayProposal,
        crossover_pairs: Vec<PairSumVerdict>,
        excluded_bands: ExcludedBands,
        band_coverage: BandCoverage,
        thresholds: PairSumLimits,
        apply_plan: CalibrationApplyPlan,
    ) -> Self {
        Self {
            delay_proposal,
            crossover_pairs,
            excluded_bands,
            band_coverage,
            thresholds,
            apply_plan,
        }
    }

    /// 整体是否「全部通过」：所有分频对通过、没有超限延迟、没有缺口带。
    ///
    /// **注意**：这只是一个汇总标量，不代表可以自动应用；应用是人的决定。
    pub fn all_passed(&self) -> bool {
        self.crossover_pairs.iter().all(|verdict| verdict.passed())
            && self
                .delay_proposal
                .channels
                .iter()
                .all(|channel| !channel.exceeds_limit)
            && self.band_coverage.gap == 0
            && self.apply_plan.validate().is_ok()
    }

    /// 输出 JSON（schema 见模块文档；本 crate 不引入 serde，故手写）。
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        out.push_str("{\n");
        out.push_str(&format!("  \"schema\": \"{SCHEMA}\",\n"));
        out.push_str(&format!("  \"policy\": \"{POLICY}\",\n"));
        out.push_str(&format!(
            "  \"sample_rate\": {},\n",
            num(self.delay_proposal.sample_rate_hz)
        ));
        out.push_str(&format!(
            "  \"reference_channel\": \"{}\",\n",
            escape(&self.delay_proposal.reference_channel)
        ));
        out.push_str("  \"delay_proposal\": ");
        out.push_str(&self.delay_proposal.to_json_value());
        out.push_str(",\n");
        out.push_str("  \"crossover_pairs\": [");
        if !self.crossover_pairs.is_empty() {
            out.push('\n');
            for (index, verdict) in self.crossover_pairs.iter().enumerate() {
                out.push_str("    ");
                out.push_str(&verdict_json(verdict));
                if index + 1 < self.crossover_pairs.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str("  ");
        }
        out.push_str("],\n");
        out.push_str(&format!(
            "  \"excluded_bands\": {{\"count\": {}, \"reasons\": [{}]}},\n",
            self.excluded_bands.count(),
            self.excluded_bands
                .bands()
                .iter()
                .map(|band| format!(
                    "{{\"channel\":\"{}\",\"f_lo_hz\":{},\"f_hi_hz\":{},\"why\":\"{}\"}}",
                    escape(&band.channel),
                    num(band.f_lo_hz),
                    num(band.f_hi_hz),
                    band.why.as_str()
                ))
                .collect::<Vec<_>>()
                .join(",")
        ));
        out.push_str(&format!(
            "  \"band_coverage\": {{\"single\": {}, \"pair\": {}, \"gap\": {}, \"total\": {}}},\n",
            self.band_coverage.single,
            self.band_coverage.pair,
            self.band_coverage.gap,
            self.band_coverage.total()
        ));
        out.push_str(&format!(
            "  \"thresholds\": {{\"band_octaves\": {}, \"max_flatness_db\": {}, \"max_deviation_db\": {}, \"max_phase_error_deg\": {}, \"calibrated\": false}},\n",
            num(self.thresholds.band_octaves),
            num(self.thresholds.max_flatness_db),
            num(self.thresholds.max_deviation_db),
            num(self.thresholds.max_phase_error_deg)
        ));
        // 随本次校准一起落地的载荷：配置指纹 / 延迟写入 / 模态 EQ
        out.push_str(&format!(
            "  \"config_fingerprint\": \"{}\",\n",
            escape(&self.apply_plan.config_fingerprint)
        ));
        out.push_str("  \"delay_writes\": [");
        if !self.apply_plan.delay_writes.is_empty() {
            out.push('\n');
            for (index, write) in self.apply_plan.delay_writes.iter().enumerate() {
                out.push_str(&format!(
                    "    {{\"channel\": \"{}\", \"delay_ms\": {}}}",
                    escape(&write.channel),
                    num(write.delay_ms)
                ));
                if index + 1 < self.apply_plan.delay_writes.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str("  ");
        }
        out.push_str("],\n");
        out.push_str(&format!(
            "  \"modal_eq\": {{\"include\": {}, \"bands_per_channel\": [",
            self.apply_plan.modal_eq.include
        ));
        if !self.apply_plan.modal_eq.bands_per_channel.is_empty() {
            out.push('\n');
            for (index, channel) in self
                .apply_plan
                .modal_eq
                .bands_per_channel
                .iter()
                .enumerate()
            {
                out.push_str("    ");
                out.push_str(&format!(
                    "{{\"channel\": \"{}\", \"index\": {}, \"bands\": {}}}",
                    escape(&channel.channel),
                    channel.index,
                    channel.to_json_bands()
                ));
                if index + 1 < self.apply_plan.modal_eq.bands_per_channel.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str("  ");
        }
        out.push_str("]},\n");
        out.push_str(&format!("  \"all_passed\": {}\n", self.all_passed()));
        out.push('}');
        out
    }
}

impl DelayProposal {
    /// 输出单份建议的 JSON（完整文档，schema 同本模块的 SCHEMA）。
    pub fn to_json(&self) -> String {
        format!(
            "{{\n  \"schema\": \"{SCHEMA}\",\n  \"policy\": \"{POLICY}\",\n  \"sample_rate\": {},\n  \"reference_channel\": \"{}\",\n  \"delay_proposal\": {}\n}}",
            num(self.sample_rate_hz),
            escape(&self.reference_channel),
            self.to_json_value()
        )
    }

    fn to_json_value(&self) -> String {
        let mut out = String::new();
        out.push_str("{\n");
        out.push_str(&format!(
            "    \"max_delay_ms\": {},\n",
            num(self.max_delay_ms)
        ));
        out.push_str("    \"channels\": [");
        if !self.channels.is_empty() {
            out.push('\n');
            for (index, channel) in self.channels.iter().enumerate() {
                out.push_str("      ");
                out.push_str(&format!(
                    "{{\"channel\": \"{}\", \"arrival_ms\": {}, \"current_delay_ms\": {}, \"proposed_delay_ms\": {}, \"delta_ms\": {}, \"exceeds_limit\": {}}}",
                    escape(&channel.channel),
                    num(channel.arrival_ms),
                    num(channel.current_delay_ms),
                    num(channel.proposed_delay_ms),
                    num(channel.delta_ms),
                    channel.exceeds_limit
                ));
                if index + 1 < self.channels.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str("    ");
        }
        out.push_str("],\n");
        out.push_str("    \"excluded\": [");
        if !self.excluded.is_empty() {
            out.push('\n');
            for (index, channel) in self.excluded.iter().enumerate() {
                out.push_str(&format!(
                    "      {{\"channel\": \"{}\", \"why\": \"{}\"}}",
                    escape(&channel.channel),
                    channel.why.as_str()
                ));
                if index + 1 < self.excluded.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str("    ");
        }
        out.push_str("],\n");
        out.push_str(&format!(
            "    \"notes\": [{}]\n",
            self.notes
                .iter()
                .map(|note| format!("\"{}\"", escape(note)))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        out.push_str("  }");
        out
    }
}

fn verdict_json(verdict: &PairSumVerdict) -> String {
    format!(
        "{{\"fc_hz\": {}, \"family\": \"{}\", \"order\": {}, \"flatness_db\": {}, \"max_deviation_db\": {}, \"phase_at_fc_deg\": {}, \"passed\": {}, \"failures\": [{}], \"pair_mismatch\": {}}}",
        num(verdict.fc_hz),
        verdict.family.as_str(),
        verdict.order,
        num(verdict.flatness_db),
        num(verdict.max_deviation_db),
        num(verdict.phase_at_fc_deg),
        verdict.passed(),
        verdict
            .failures()
            .iter()
            .map(|code| format!("\"{code}\""))
            .collect::<Vec<_>>()
            .join(", "),
        verdict.pair_mismatch
    )
}

/// 检查一个模态段的双二阶段系数：6 个都得有限，且 `a0` 必须是 1。
///
/// # 为什么必须查这两条
///
/// 1. **非有限系数会写出非法 JSON**（见 [`num`]）；更要紧的是它说明数据已经坏了，
///    只是坏得还没来得及被发现。
/// 2. **`a0` 必须等于 1。** designer 的 `ModalBand::from_params` 已按 a0 归一化
///    （`a: [1.0, raw_a[1] / a0, raw_a[2] / a0]`），daemon 侧是**直接套用**、不再归一化。
///    所以 `a0 != 1` 只可能来自手搓或坏数据；放过去等于让 daemon 静默算错增益。
///
/// 注意：`ModalBand` 的字段是 `pub`，调用方拿到之后可以改；所以这两条
/// 不能只在 `from_params` 里保证，必须在产物出门前再查一遍。
fn check_band_coefficients(channel: &str, band: &ModalBand) -> Result<(), DelayProposalError> {
    for (index, value) in band.b.iter().enumerate() {
        if !value.is_finite() {
            return Err(DelayProposalError::new(
                INPUT,
                format!("channel {channel} band b[{index}] = {value} is not finite"),
            ));
        }
    }
    for (index, value) in band.a.iter().enumerate() {
        if !value.is_finite() {
            return Err(DelayProposalError::new(
                INPUT,
                format!("channel {channel} band a[{index}] = {value} is not finite"),
            ));
        }
    }
    if (band.a[0] - 1.0).abs() > 1e-9 {
        return Err(DelayProposalError::new(
            INPUT,
            format!(
                "channel {channel} band a0 = {} but every band must be normalized to a0 = 1: \
                 the daemon applies the coefficients as-is",
                band.a[0]
            ),
        ));
    }
    Ok(())
}

/// JSON 数字：有限值用最短表示，避免 4.33 变成 4.330000000000001。
///
/// **非有限值输出 `null`，绝不输出 `NaN` / `inf`。** 原因：`NaN` 不是 JSON 数字，
/// 会让整份产物解析失败，而报错位置看起来只是「JSON 语法错」，完全看不出是哪个字段
/// 坏了——正是「错的数据看起来正常」的反面：坏得太晚，也坏得太模糊。
///
/// [`CalibrationApplyPlan::validate`] 与 [`CalibrationArtifact::validate`] 会先拦掉
/// 非有限系数；这里只是兜底，保证 `to_json` 在任何输入下都吐出**可解析**的 JSON。
fn num(value: f64) -> String {
    if !value.is_finite() {
        return "null".to_string();
    }
    if value == 0.0 {
        return "0".to_string();
    }
    let text = format!("{value:.6}");
    let trimmed = text.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "-" {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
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

// ---------------------------------------------------------------------------
// 随校准一起落地的载荷：延迟写入 + 模态 EQ + 配置指纹
// ---------------------------------------------------------------------------

/// 一条要写进 model 的延迟（对应 `channel.hot.delay_ms`）。
#[derive(Clone, Debug, PartialEq)]
pub struct ChannelDelayWrite {
    /// 通道标识。
    pub channel: String,
    /// 目标延迟（毫秒）。
    pub delay_ms: f64,
}

impl DelayProposal {
    /// 转成「可 apply 的形式」：只含**有测量数据且未超上限**的通道。
    ///
    /// 超限通道**不写进去**——它的建议值不可信（要么测量坏了，要么上限该改），
    /// 悄悄写一个超限值会让 model 的 0..=MAX 校验在更晚的时候炸掉。
    /// 被排除的通道同理不在其中。
    pub fn apply_delays(&self) -> Vec<ChannelDelayWrite> {
        self.channels
            .iter()
            .filter(|channel| !channel.exceeds_limit)
            .map(|channel| ChannelDelayWrite {
                channel: channel.channel.clone(),
                delay_ms: channel.proposed_delay_ms,
            })
            .collect()
    }
}

/// 参与配置指纹的一条通道配置。
#[derive(Clone, Debug, PartialEq)]
pub struct ChannelConfigEntry {
    /// 通道标识。
    pub channel: String,
    /// 高通截止频率（Hz；0 = 关闭）。
    pub hpf_hz: f64,
    /// 高通类型字符串（如 LR4 / BW3；空 = 关闭）。
    pub hpf_type: String,
    /// 低通截止频率（Hz；0 = 关闭）。
    pub lpf_hz: f64,
    /// 低通类型字符串。
    pub lpf_type: String,
    /// 极性（+1 / -1）。
    pub polarity: i32,
}

/// 路由矩阵的一格。
#[derive(Clone, Debug, PartialEq)]
pub struct RoutingCellEntry {
    /// 源通道。
    pub from: String,
    /// 目的通道。
    pub to: String,
    /// 增益（dB）。
    pub gain_db: f64,
}

const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
/// 指纹前缀（便于识别算法；换算法必须换前缀，否则新旧指纹不可比）。
pub const FINGERPRINT_PREFIX: &str = "fnv1a64";

fn fnv1a64(seed: u64, text: &str) -> u64 {
    let mut hash = seed;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

fn canonical_f64(value: f64) -> String {
    if !value.is_finite() {
        return "nan".to_string();
    }
    if value == 0.0 {
        return "0".to_string();
    }
    let text = format!("{value:.6}");
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// 配置指纹：分频 / 极性 / 路由的摘要。
///
/// **为什么需要它**：校准产物里的模态 EQ 与延迟是**针对某一套配置**算出来的。
/// 配置一变（改分频、翻极性、动路由），旧产物就不再对应新系统——
/// 指纹让「这份产物属于哪套配置」变成可判定的，而不是靠人回想。
///
/// 口径：
/// - **与顺序无关**：通道按名字排序、路由格按 (from, to) 排序后再喂哈希，
///   否则同一套配置换个填写顺序就会得出不同指纹，等于没有。
/// - 前缀是 `fnv1a64:`，换算法必须换前缀。
/// - 仅覆盖**配置**，不含测量数据本身；测量变了但配置没变时指纹相同（这是刻意的）。
pub fn config_fingerprint(channels: &[ChannelConfigEntry], routing: &[RoutingCellEntry]) -> String {
    let mut lines: Vec<String> = channels
        .iter()
        .map(|entry| {
            format!(
                "ch|{}|{}|{}|{}|{}|{}",
                entry.channel,
                canonical_f64(entry.hpf_hz),
                entry.hpf_type,
                canonical_f64(entry.lpf_hz),
                entry.lpf_type,
                entry.polarity
            )
        })
        .collect();
    lines.sort();

    let mut routes: Vec<String> = routing
        .iter()
        .map(|cell| {
            format!(
                "rt|{}|{}|{}",
                cell.from,
                cell.to,
                canonical_f64(cell.gain_db)
            )
        })
        .collect();
    routes.sort();

    let mut hash = FNV_OFFSET_BASIS;
    for line in lines.iter().chain(routes.iter()) {
        hash = fnv1a64(hash, line);
        hash = fnv1a64(hash, "\n");
    }
    format!("{FINGERPRINT_PREFIX}:{hash:016x}")
}

/// 一个通道的模态 EQ 段。
///
/// # 与 daemon 通道的配对方式（lead 2026-12-10 定稿，写死）
///
/// **`index` 是主键**：它就是 DAC 序号，daemon 用它和 `motu:<index>` 配对（`index: 0` -> `motu:0`）。
///
/// `channel`（`CH<index>`）与产物里的 `channel_map` 一起作**交叉校验**：三者对不上就报错，不猜。
/// 两道保护的分工：
///
/// - `index` 主键决定「挂给谁」；
/// - `channel == CH<index>` 抓「手改了名字」；
/// - `channel_map` 抓「`index` 不是真的 DAC 序号」（比如有人传了别的编号）——
///   此时映射里的 daemon id 与 index 对不上，`validate()` 直接拒。
#[derive(Clone, Debug, PartialEq)]
pub struct ChannelModalBands {
    /// designer 侧通道名，**固定为 `CH<index>`**（[`designer_channel_name`]），与 `index` 互为交叉校验。
    ///
    /// 由 [`index`](Self::index) 唯一决定，不接受别的写法（`SUB1` 之类会被 `validate()` 拒）。
    pub channel: String,
    /// **DAC 序号 = 主键**：`index: 0` 对应 `motu:0`。
    ///
    /// 同一份产物里 `index` **必须唯一**（重复即歧义），且必须在 `channel_map` 里有对应条目；
    /// 两条都由 [`CalibrationArtifact::validate`] 强制。
    pub index: u32,
    /// 级联的双二阶段（**直接来自 khaen_designer::modal_peq，本模块不重算系数**）。
    pub bands: Vec<ModalBand>,
}

impl ChannelModalBands {
    /// 只输出 bands 数组（供 [`CalibrationArtifact::to_json`] 使用）。
    ///
    /// 字段照 @@designer::modal_peq::ModalBand@@ 的实际定义：
    /// type / freq_hz / q / gain_db，外加已算好的 b[3] 与 a[3]。
    /// 带上 b/a 是因为 daemon 要把它拼进 @@core::plan::PeqSection@@，
    /// 而那里要的就是 (b0,b1,b2,a1,a2)——不带就得在 daemon 侧重算一遍系数，
    /// 那等于把 designer 的契约复制一份到另一个 crate。
    pub fn to_json_bands(&self) -> String {
        let bands = self
            .bands
            .iter()
            .map(|band| {
                format!(
                    "{{\"type\": \"{}\", \"freq_hz\": {}, \"q\": {}, \"gain_db\": {}, \"b\": [{}, {}, {}], \"a\": [{}, {}, {}]}}",
                    band.band_type.as_str(),
                    num(band.freq_hz),
                    num(band.q),
                    num(band.gain_db),
                    num(band.b[0]),
                    num(band.b[1]),
                    num(band.b[2]),
                    num(band.a[0]),
                    num(band.a[1]),
                    num(band.a[2])
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!("[{bands}]")
    }
}

/// 模态 EQ 段（随校准产物一起落地）。
#[derive(Clone, Debug, PartialEq)]
pub struct ModalEqSection {
    /// 每通道的段。
    pub bands_per_channel: Vec<ChannelModalBands>,
    /// 本次校准是否包含模态 EQ。
    pub include: bool,
}

impl Default for ModalEqSection {
    fn default() -> Self {
        Self {
            bands_per_channel: Vec::new(),
            include: true,
        }
    }
}

impl ModalEqSection {
    /// 由 designer 算好的 ChannelPeq 直接装进来——**不重算、不改系数**。
    ///
    /// 通道名统一改写为 `CH<index>`（[`designer_channel_name`]）：绑定按 index，不按 designer 起的名。
    pub fn from_channel_peq(channels: &[ChannelPeq]) -> Self {
        Self {
            bands_per_channel: channels
                .iter()
                .map(|channel| ChannelModalBands {
                    channel: designer_channel_name(channel.index),
                    index: channel.index,
                    bands: channel.bands.clone(),
                })
                .collect(),
            include: true,
        }
    }

    /// 总段数。
    pub fn total_bands(&self) -> usize {
        self.bands_per_channel
            .iter()
            .map(|channel| channel.bands.len())
            .sum()
    }
}

/// 一次校准落地时**必须同时完成**的两件事的载荷。
///
/// # 原子性
///
/// 写 model（延迟）与写产物（模态 EQ 段）**必须作为一次动作完成**：
/// 任一步失败则整体不落地，不留半截。
///
/// 本类型只负责把两半打包并做**前置自洽校验**；真正的原子提交由调用方保证——
/// 它应当先在内存里同时准备好两份写入，再一起提交（或先写临时文件、最后一次性 rename）。
/// **不要**先写 model 再算产物，那正是会产生半截状态的做法。
#[derive(Clone, Debug, PartialEq)]
pub struct CalibrationApplyPlan {
    /// 要写进 model 的延迟（channel.hot.delay_ms）。
    pub delay_writes: Vec<ChannelDelayWrite>,
    /// 要写进产物的模态 EQ 段。
    pub modal_eq: ModalEqSection,
    /// 配置指纹（这份产物属于哪套配置）。
    pub config_fingerprint: String,
}

impl CalibrationApplyPlan {
    /// 从建议 + 模态 EQ + 指纹装订。
    pub fn from_proposal(
        proposal: &DelayProposal,
        modal_eq: ModalEqSection,
        config_fingerprint: impl Into<String>,
    ) -> Self {
        Self {
            delay_writes: proposal.apply_delays(),
            modal_eq,
            config_fingerprint: config_fingerprint.into(),
        }
    }

    /// 前置自洽校验：不通过就**不该开始落地**（避免写到一半才发现）。
    pub fn validate(&self) -> Result<(), DelayProposalError> {
        if self.config_fingerprint.trim().is_empty() {
            return Err(DelayProposalError::new(
                INPUT,
                "config_fingerprint must not be empty: an artifact without it cannot be tied to a configuration",
            ));
        }
        if !self.config_fingerprint.starts_with(FINGERPRINT_PREFIX) {
            return Err(DelayProposalError::new(
                INPUT,
                format!(
                    "config_fingerprint {:?} does not start with {:?}; a different algorithm must use a different prefix",
                    self.config_fingerprint, FINGERPRINT_PREFIX
                ),
            ));
        }
        let mut seen: Vec<&str> = Vec::new();
        for write in &self.delay_writes {
            if seen.contains(&write.channel.as_str()) {
                return Err(DelayProposalError::new(
                    INPUT,
                    format!("duplicate delay write for channel {}", write.channel),
                ));
            }
            seen.push(write.channel.as_str());
            if !write.delay_ms.is_finite() || write.delay_ms < 0.0 {
                return Err(DelayProposalError::new(
                    INPUT,
                    format!(
                        "channel {} delay_ms {} must be finite and >= 0",
                        write.channel, write.delay_ms
                    ),
                ));
            }
        }
        if self.modal_eq.include {
            for channel in &self.modal_eq.bands_per_channel {
                for band in &channel.bands {
                    if !band.freq_hz.is_finite() || band.freq_hz <= 0.0 {
                        return Err(DelayProposalError::new(
                            INPUT,
                            format!(
                                "channel {} band freq {} Hz must be finite and > 0",
                                channel.channel, band.freq_hz
                            ),
                        ));
                    }
                    if !band.q.is_finite() || band.q <= 0.0 {
                        return Err(DelayProposalError::new(
                            INPUT,
                            format!(
                                "channel {} band Q {} must be finite and > 0",
                                channel.channel, band.q
                            ),
                        ));
                    }
                    if !band.gain_db.is_finite() {
                        return Err(DelayProposalError::new(
                            INPUT,
                            format!(
                                "channel {} band gain {} dB is not finite",
                                channel.channel, band.gain_db
                            ),
                        ));
                    }
                    check_band_coefficients(&channel.channel, band)?;
                }
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// 校准产物（**权威 JSON schema**，daemon 的 model::compile 按它拼 per_lane peq）
// ---------------------------------------------------------------------------

/// 单通道模态 EQ 段数上限。
///
/// 两个约束取小：designer 的 `MAX_BIQUADS_PER_CHANNEL`（32），
/// 与 plan ABI v3 的 u16 计数域（65535）。**限制来自 designer 那边**，
/// 所以这里直接钉 32——超了 admission 会拒，不如在这里先说清楚。
pub const MAX_MODAL_BANDS_PER_CHANNEL: usize = 32;

/// designer 侧通道名 = `CH<index>`，index 就是 DAC 序号。
///
/// **这是约定，不是转换**：`motu:0` 对应 `CH0`、`motu:3` 对应 `CH3`，1:1 按下标。
/// 产物里同时带 `index`（主键）与 `channel_map`（交叉校验），两者不一致时 `validate()` 拒。
pub fn designer_channel_name(index: u32) -> String {
    format!("CH{index}")
}

/// 一条通道映射：designer 通道名 -> daemon 通道 id。
///
/// lead 2026-12-10 定：daemon **以 `index` 为主键**配对，`channel_map` 只作**交叉校验**；
/// 两者不一致 → 报错，不猜。所以本表必须与 `index` 一致（[`CalibrationArtifact::validate`] 保证）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelMapEntry {
    /// designer 侧的通道名（必须是 `CH<index>`）。
    pub designer: String,
    /// daemon 侧的通道 id（如 `motu:0`）。
    pub daemon: String,
}

impl ChannelMapEntry {
    /// 按 `CH<index>` 约定造一条。
    pub fn new(index: u32, daemon: impl Into<String>) -> Self {
        Self {
            designer: designer_channel_name(index),
            daemon: daemon.into(),
        }
    }
}
/// 校准产物的**诊断**块（可选，compile 侧可忽略）。
///
/// 存在的理由：`all_passed` 里有一条是「没有缺口带」，但只给一个计数的话，
/// 判定结论追不到「具体是哪个频段没人管」。所以缺口必须**逐条**带出：
/// channel / f_lo_hz / f_hi_hz / why。
#[derive(Clone, Debug, PartialEq)]
pub struct CalibrationDiagnostics {
    /// 带数覆盖统计。
    pub band_coverage: BandCoverage,
    /// 未参与判定的频带（**逐条**，不是计数）。
    pub excluded_bands: ExcludedBands,
    /// 判定阈值（经验值，未在本房间标定）。
    pub thresholds: PairSumLimits,
}

impl CalibrationDiagnostics {
    /// 缺口带（逐条）。
    pub fn gap_bands(&self) -> Vec<&crate::crossover::ExcludedBand> {
        self.excluded_bands
            .bands()
            .iter()
            .filter(|band| band.why == crate::crossover::ExcludedReason::Gap)
            .collect()
    }
}

/// 一次校准的完整产物。
///
/// # schema 是约定，不是建议
///
/// 字段名已与 daemon 定死（见 `to_json`）。**改字段名等于改契约**：
/// 真要改，先改这份文档与 `to_json`，再改 daemon，顺序不能反。
///
/// # 为什么 `modal_eq.include` 保留
///
/// 当前恒为 `true`。它存在的意义是「这次校准到底带没带模态 EQ」这件事
/// 在产物里可判定——将来「只校延迟、不校 EQ」时不用靠外部约定猜。
#[derive(Clone, Debug, PartialEq)]
pub struct CalibrationArtifact {
    /// 会话标识（哪一次校准）。
    pub session_id: String,
    /// 延迟补偿建议。
    pub delay: DelayProposal,
    /// 模态 EQ 段。
    pub modal_eq: ModalEqSection,
    /// 配置指纹（分频 / 极性 / 路由的摘要）。
    pub config_fingerprint: String,
    /// 额外说明（延迟建议里的 notes 之外再补充的）。
    pub notes: Vec<String>,
    /// 可选诊断（分频对判定与缺口带逐条；compile 侧可忽略）。
    pub diagnostics: Option<CalibrationDiagnostics>,
    /// 显式通道映射（designer `CH<index>` -> daemon `motu:N`）。
    ///
    /// daemon 以 `index` 为主键配对，本表用于**交叉校验**；两者不一致必须报错、不猜。
    /// 有模态 EQ 段却没有对应条目时 `validate()` 会拒。
    pub channel_map: Vec<ChannelMapEntry>,
}

impl CalibrationArtifact {
    /// 装订并做前置校验。
    pub fn new(
        session_id: impl Into<String>,
        delay: DelayProposal,
        modal_eq: ModalEqSection,
        config_fingerprint: impl Into<String>,
        channel_map: Vec<ChannelMapEntry>,
    ) -> Result<Self, DelayProposalError> {
        let artifact = Self {
            session_id: session_id.into(),
            delay,
            modal_eq,
            config_fingerprint: config_fingerprint.into(),
            notes: Vec::new(),
            diagnostics: None,
            channel_map,
        };
        artifact.validate()?;
        Ok(artifact)
    }

    /// 附上通道映射（designer `CH<index>` -> daemon `motu:N`，作交叉校验）。
    pub fn with_channel_map(mut self, channel_map: Vec<ChannelMapEntry>) -> Self {
        self.channel_map = channel_map;
        self
    }

    /// 附上诊断块（分频对判定与缺口带逐条）。
    pub fn with_diagnostics(mut self, diagnostics: CalibrationDiagnostics) -> Self {
        self.diagnostics = Some(diagnostics);
        self
    }

    /// 前置校验：schema 里每个"必须可信"的字段都要过。
    pub fn validate(&self) -> Result<(), DelayProposalError> {
        if self.session_id.trim().is_empty() || self.session_id.chars().count() > 128 {
            return Err(DelayProposalError::new(
                INPUT,
                "session_id must be non-empty and <= 128 chars",
            ));
        }
        if self.config_fingerprint.trim().is_empty() {
            return Err(DelayProposalError::new(
                INPUT,
                "config_fingerprint must not be empty: an artifact without it cannot be tied to a configuration",
            ));
        }
        if !self.config_fingerprint.starts_with(FINGERPRINT_PREFIX) {
            return Err(DelayProposalError::new(
                INPUT,
                format!(
                    "config_fingerprint {:?} does not start with {:?}",
                    self.config_fingerprint, FINGERPRINT_PREFIX
                ),
            ));
        }
        // 配对靠 index（DAC 序号），所以它必须唯一：重复 = daemon 不知道把段挂给谁。
        let mut seen_index: Vec<u32> = Vec::new();
        for channel in &self.modal_eq.bands_per_channel {
            if seen_index.contains(&channel.index) {
                return Err(DelayProposalError::new(
                    INPUT,
                    format!(
                        "modal EQ index {} appears more than once; it is the daemon join key",
                        channel.index
                    ),
                ));
            }
            seen_index.push(channel.index);
        }

        // channel_map 是交叉校验：条目必须规整、不许歧义，且每个 band 都要有对应条目。
        // 没有它，`index` 传错的产物依然合法（段挂到错误通道而无人察觉）。
        let mut seen_designer: Vec<&str> = Vec::new();
        let mut seen_daemon: Vec<&str> = Vec::new();
        for entry in &self.channel_map {
            if entry.designer.trim().is_empty() || entry.daemon.trim().is_empty() {
                return Err(DelayProposalError::new(
                    INPUT,
                    "channel_map entries must have non-empty designer and daemon names",
                ));
            }
            if seen_designer.contains(&entry.designer.as_str()) {
                return Err(DelayProposalError::new(
                    INPUT,
                    format!("channel_map maps {:?} more than once", entry.designer),
                ));
            }
            if seen_daemon.contains(&entry.daemon.as_str()) {
                return Err(DelayProposalError::new(
                    INPUT,
                    format!(
                        "channel_map maps more than one designer channel to {:?}",
                        entry.daemon
                    ),
                ));
            }
            seen_designer.push(&entry.designer);
            seen_daemon.push(&entry.daemon);
        }
        for channel in &self.modal_eq.bands_per_channel {
            let expected = designer_channel_name(channel.index);
            if channel.channel != expected {
                return Err(DelayProposalError::new(
                    INPUT,
                    format!(
                        "modal EQ channel {:?} (index {}) must be named {:?}: the name is derived from the index and cross-checked",
                        channel.channel, channel.index, expected
                    ),
                ));
            }
            if !seen_designer.contains(&channel.channel.as_str()) {
                return Err(DelayProposalError::new(
                    INPUT,
                    format!(
                        "modal EQ channel {} has no channel_map entry; index alone is not enough to cross-check",
                        channel.channel
                    ),
                ));
            }
        }
        if self.modal_eq.include {
            for channel in &self.modal_eq.bands_per_channel {
                if channel.bands.len() > MAX_MODAL_BANDS_PER_CHANNEL {
                    return Err(DelayProposalError::new(
                        INPUT,
                        format!(
                            "channel {} has {} modal bands, above the designer limit {}; admission would reject it",
                            channel.channel,
                            channel.bands.len(),
                            MAX_MODAL_BANDS_PER_CHANNEL
                        ),
                    ));
                }
                for band in &channel.bands {
                    if !band.freq_hz.is_finite() || band.freq_hz <= 0.0 {
                        return Err(DelayProposalError::new(
                            INPUT,
                            format!(
                                "channel {} band freq {} Hz must be finite and > 0",
                                channel.channel, band.freq_hz
                            ),
                        ));
                    }
                    if !band.q.is_finite() || band.q <= 0.0 {
                        return Err(DelayProposalError::new(
                            INPUT,
                            format!(
                                "channel {} band Q {} must be finite and > 0",
                                channel.channel, band.q
                            ),
                        ));
                    }
                    if !band.gain_db.is_finite() {
                        return Err(DelayProposalError::new(
                            INPUT,
                            format!(
                                "channel {} band gain {} dB is not finite",
                                channel.channel, band.gain_db
                            ),
                        ));
                    }
                    check_band_coefficients(&channel.channel, band)?;
                }
            }
        }
        Ok(())
    }

    /// 要写进 model 的延迟（供调用方与产物一起原子提交）。
    pub fn delay_writes(&self) -> Vec<ChannelDelayWrite> {
        self.delay.apply_delays()
    }

    /// 输出**权威 JSON**（daemon 按此解析）。
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        out.push_str("{\n");
        out.push_str(&format!("  \"schema\": \"{SCHEMA}\",\n"));
        out.push_str(&format!(
            "  \"session_id\": \"{}\",\n",
            escape(&self.session_id)
        ));
        out.push_str(&format!(
            "  \"sample_rate\": {},\n",
            num(self.delay.sample_rate_hz)
        ));
        out.push_str(&format!(
            "  \"config_fingerprint\": \"{}\",\n",
            escape(&self.config_fingerprint)
        ));

        // delay
        out.push_str("  \"delay\": {\n");
        out.push_str(&format!(
            "    \"reference_channel\": \"{}\",\n",
            escape(&self.delay.reference_channel)
        ));
        out.push_str("    \"channels\": [");
        if !self.delay.channels.is_empty() {
            out.push('\n');
            for (index, channel) in self.delay.channels.iter().enumerate() {
                out.push_str(&format!(
                    "      {{\"channel\": \"{}\", \"arrival_ms\": {}, \"current_delay_ms\": {}, \"proposed_delay_ms\": {}, \"delta_ms\": {}, \"exceeds_limit\": {}}}",
                    escape(&channel.channel),
                    num(channel.arrival_ms),
                    num(channel.current_delay_ms),
                    num(channel.proposed_delay_ms),
                    num(channel.delta_ms),
                    channel.exceeds_limit
                ));
                if index + 1 < self.delay.channels.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str("    ");
        }
        out.push_str("]\n  },\n");

        // modal_eq
        out.push_str("  \"modal_eq\": {\n");
        out.push_str(&format!("    \"include\": {},\n", self.modal_eq.include));
        out.push_str("    \"channels\": [");
        if !self.modal_eq.bands_per_channel.is_empty() {
            out.push('\n');
            for (index, channel) in self.modal_eq.bands_per_channel.iter().enumerate() {
                // to_json_bands() 自带方括号，这里不能再包一层
                out.push_str(&format!(
                    "      {{\"channel\": \"{}\", \"index\": {}, \"bands\": {}}}",
                    escape(&channel.channel),
                    channel.index,
                    channel.to_json_bands()
                ));
                if index + 1 < self.modal_eq.bands_per_channel.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str("    ");
        }
        out.push_str("]\n  },\n");

        // excluded
        out.push_str("  \"excluded\": [");
        if !self.delay.excluded.is_empty() {
            out.push('\n');
            for (index, channel) in self.delay.excluded.iter().enumerate() {
                out.push_str(&format!(
                    "    {{\"channel\": \"{}\", \"why\": \"{}\"}}",
                    escape(&channel.channel),
                    channel.why.as_str()
                ));
                if index + 1 < self.delay.excluded.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str("  ");
        }
        out.push_str("],\n");

        // notes
        let mut notes: Vec<String> = self.delay.notes.clone();
        notes.extend(self.notes.iter().cloned());
        out.push_str(&format!(
            "  \"notes\": [{}],\n",
            notes
                .iter()
                .map(|note| format!("\"{}\"", escape(note)))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        // 显式通道映射：daemon 以 index 为主键，本表作交叉校验
        out.push_str("  \"channel_map\": {");
        if !self.channel_map.is_empty() {
            out.push('\n');
            for (index, entry) in self.channel_map.iter().enumerate() {
                out.push_str(&format!(
                    "    \"{}\": \"{}\"",
                    escape(&entry.designer),
                    escape(&entry.daemon)
                ));
                if index + 1 < self.channel_map.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str("  ");
        }
        out.push_str("},\n");
        // 可选诊断：缺口带**逐条**列出，不只给计数
        match &self.diagnostics {
            None => out.push_str("  \"diagnostics\": null\n"),
            Some(diagnostics) => {
                out.push_str("  \"diagnostics\": {\n");
                out.push_str(&format!(
                    "    \"band_coverage\": {{\"single\": {}, \"pair\": {}, \"gap\": {}, \"total\": {}}},\n",
                    diagnostics.band_coverage.single,
                    diagnostics.band_coverage.pair,
                    diagnostics.band_coverage.gap,
                    diagnostics.band_coverage.total()
                ));
                out.push_str(&format!(
                    "    \"thresholds\": {{\"band_octaves\": {}, \"max_flatness_db\": {}, \"max_deviation_db\": {}, \"max_phase_error_deg\": {}, \"calibrated\": false}},\n",
                    num(diagnostics.thresholds.band_octaves),
                    num(diagnostics.thresholds.max_flatness_db),
                    num(diagnostics.thresholds.max_deviation_db),
                    num(diagnostics.thresholds.max_phase_error_deg)
                ));
                out.push_str("    \"excluded_bands\": [");
                let bands = diagnostics.excluded_bands.bands();
                if !bands.is_empty() {
                    out.push('\n');
                    for (index, band) in bands.iter().enumerate() {
                        out.push_str(&format!(
                            "      {{\"channel\": \"{}\", \"f_lo_hz\": {}, \"f_hi_hz\": {}, \"why\": \"{}\"}}",
                            escape(&band.channel),
                            num(band.f_lo_hz),
                            num(band.f_hi_hz),
                            band.why.as_str()
                        ));
                        if index + 1 < bands.len() {
                            out.push(',');
                        }
                        out.push('\n');
                    }
                    out.push_str("    ");
                }
                out.push_str("]\n");
                out.push_str("  }\n");
            }
        }
        out.push('}');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crossover::{FilterFamily, Polarity};

    fn one_channel<'a>(proposal: &'a DelayProposal, name: &str) -> &'a DelayProposalChannel {
        proposal
            .channels
            .iter()
            .find(|channel| channel.channel == name)
            .unwrap_or_else(|| panic!("缺通道 {name}"))
    }

    // ① 单通道晚 4.33 ms -> 建议 4.33 ms
    #[test]
    fn a_channel_that_arrives_4_33_ms_late_is_proposed_4_33_ms() {
        let arrivals = vec![
            ChannelArrival::new("motu:3", 0.010_000, 0.0),
            ChannelArrival::new("motu:0", 0.010_000 + 0.004_33, 0.0),
        ];
        let proposal = propose_delays(&arrivals, 48_000.0, DEFAULT_MAX_DELAY_MS).expect("proposal");
        assert_eq!(proposal.reference_channel, "motu:3");
        let early = one_channel(&proposal, "motu:3");
        assert!((early.arrival_ms - 0.0).abs() < 1e-9, "{early:?}");
        assert!((early.delta_ms - 0.0).abs() < 1e-9, "{early:?}");
        let late = one_channel(&proposal, "motu:0");
        assert!((late.arrival_ms - 4.33).abs() < 1e-6, "{late:?}");
        assert!((late.proposed_delay_ms - 4.33).abs() < 1e-6, "{late:?}");
        assert!((late.delta_ms - 4.33).abs() < 1e-6, "{late:?}");
        assert!(!late.exceeds_limit);
    }

    // ② 已有 2.5 ms 当前延迟、且它是最早的那只 -> 不重复补偿
    #[test]
    fn an_existing_delay_is_not_double_counted() {
        let arrivals = vec![
            // 已经加了 2.5 ms，且它仍是最早到达的：不该再加
            ChannelArrival::new("motu:3", 0.010_000, 2.5),
            ChannelArrival::new("motu:0", 0.010_000, 2.5),
        ];
        let proposal = propose_delays(&arrivals, 48_000.0, DEFAULT_MAX_DELAY_MS).expect("proposal");
        for name in ["motu:3", "motu:0"] {
            let channel = one_channel(&proposal, name);
            assert!((channel.arrival_ms).abs() < 1e-9, "{channel:?}");
            assert!(
                (channel.proposed_delay_ms - 2.5).abs() < 1e-9,
                "{channel:?}"
            );
            assert!((channel.delta_ms).abs() < 1e-9, "{channel:?}");
        }
    }

    // ② 加强：当前延迟是加在现有值上，不是覆盖
    #[test]
    fn proposal_adds_to_the_current_delay_instead_of_replacing_it() {
        let arrivals = vec![
            ChannelArrival::new("a", 0.000, 0.0),
            ChannelArrival::new("b", 0.002, 7.0),
        ];
        let proposal = propose_delays(&arrivals, 48_000.0, DEFAULT_MAX_DELAY_MS).expect("proposal");
        let b = one_channel(&proposal, "b");
        // 晚到 2 ms，当前 7 ms -> 9 ms（不是 2 ms）
        assert!((b.proposed_delay_ms - 9.0).abs() < 1e-9, "{b:?}");
        assert!((b.delta_ms - 2.0).abs() < 1e-9, "{b:?}");
    }

    // ③ 超上限只标记、不截断
    #[test]
    fn exceeding_the_limit_is_flagged_not_clamped() {
        let arrivals = vec![
            ChannelArrival::new("a", 0.000, 0.0),
            ChannelArrival::new("b", 0.080, 0.0), // 晚 80 ms
        ];
        let proposal = propose_delays(&arrivals, 48_000.0, DEFAULT_MAX_DELAY_MS).expect("proposal");
        let b = one_channel(&proposal, "b");
        assert!(b.exceeds_limit, "{b:?}");
        // 值保持 80，不被夹到 50
        assert!((b.proposed_delay_ms - 80.0).abs() < 1e-9, "{b:?}");
        assert!(
            proposal
                .notes
                .iter()
                .any(|note| note.contains("NOT clamped")),
            "{:?}",
            proposal.notes
        );
    }

    // ④ 缺数据进 excluded，不猜
    #[test]
    fn missing_arrival_and_missing_plant_are_excluded_with_distinct_reasons() {
        let arrivals = vec![
            ChannelArrival::new("a", 0.000, 0.0),
            ChannelArrival::missing_arrival("b", 0.0),
            ChannelArrival::without_plant("c", 0.0),
        ];
        let proposal = propose_delays(&arrivals, 48_000.0, DEFAULT_MAX_DELAY_MS).expect("proposal");
        assert_eq!(proposal.channels.len(), 1);
        assert_eq!(proposal.excluded.len(), 2);
        let b = proposal
            .excluded
            .iter()
            .find(|entry| entry.channel == "b")
            .expect("b excluded");
        assert_eq!(b.why, ExclusionReason::NoArrivalData);
        let c = proposal
            .excluded
            .iter()
            .find(|entry| entry.channel == "c")
            .expect("c excluded");
        assert_eq!(c.why, ExclusionReason::NoPlant);
    }

    #[test]
    fn duplicate_channel_ids_are_excluded_as_mismatch() {
        let arrivals = vec![
            ChannelArrival::new("a", 0.000, 0.0),
            ChannelArrival::new("a", 0.010, 0.0),
        ];
        let proposal = propose_delays(&arrivals, 48_000.0, DEFAULT_MAX_DELAY_MS).expect("proposal");
        assert_eq!(proposal.channels.len(), 1);
        assert_eq!(proposal.excluded.len(), 1);
        assert_eq!(proposal.excluded[0].why, ExclusionReason::ChannelMismatch);
    }

    // ⑤ 全零 -> delta 全 0，reference 是第一个
    #[test]
    fn all_equal_arrivals_produce_zero_deltas() {
        let arrivals = vec![
            ChannelArrival::new("a", 0.005, 0.0),
            ChannelArrival::new("b", 0.005, 0.0),
            ChannelArrival::new("c", 0.005, 1.0),
        ];
        let proposal = propose_delays(&arrivals, 48_000.0, DEFAULT_MAX_DELAY_MS).expect("proposal");
        assert_eq!(proposal.reference_channel, "a");
        for channel in &proposal.channels {
            assert!((channel.arrival_ms).abs() < 1e-9, "{channel:?}");
            assert!((channel.delta_ms).abs() < 1e-9, "{channel:?}");
            assert!(!channel.exceeds_limit, "{channel:?}");
        }
        // 当前延迟不同的通道，建议值就停在当前值上
        assert!((one_channel(&proposal, "c").proposed_delay_ms - 1.0).abs() < 1e-9);
    }

    #[test]
    fn structural_errors_are_rejected() {
        let ok = vec![ChannelArrival::new("a", 0.0, 0.0)];
        assert_eq!(
            propose_delays(&[], 48_000.0, 50.0)
                .expect_err("empty")
                .code(),
            INPUT
        );
        assert_eq!(
            propose_delays(&ok, 0.0, 50.0).expect_err("bad rate").code(),
            INPUT
        );
        assert_eq!(
            propose_delays(&ok, 48_000.0, 0.0)
                .expect_err("bad limit")
                .code(),
            INPUT
        );
        assert_eq!(
            propose_delays(&ok, 48_000.0, f64::NAN)
                .expect_err("nan limit")
                .code(),
            INPUT
        );
        let nan_arrival = vec![ChannelArrival::new("a", f64::NAN, 0.0)];
        assert_eq!(
            propose_delays(&nan_arrival, 48_000.0, 50.0)
                .expect_err("nan arrival")
                .code(),
            INPUT
        );
        let negative_delay = vec![ChannelArrival::new("a", 0.0, -1.0)];
        assert_eq!(
            propose_delays(&negative_delay, 48_000.0, 50.0)
                .expect_err("negative delay")
                .code(),
            INPUT
        );
        let no_usable = vec![ChannelArrival::missing_arrival("a", 0.0)];
        assert_eq!(
            propose_delays(&no_usable, 48_000.0, 50.0)
                .expect_err("no usable")
                .code(),
            INPUT
        );
    }

    #[test]
    fn exclusion_reason_strings_are_a_stable_closed_set() {
        assert_eq!(ExclusionReason::NoArrivalData.as_str(), "no_arrival_data");
        assert_eq!(
            ExclusionReason::ChannelMismatch.as_str(),
            "channel_mismatch"
        );
        assert_eq!(ExclusionReason::NoPlant.as_str(), "no_plant");
    }

    #[test]
    fn json_uses_the_agreed_schema() {
        let arrivals = vec![
            ChannelArrival::new("motu:3", 0.000, 0.0),
            ChannelArrival::new("motu:0", 0.004_33, 2.5),
            ChannelArrival::missing_arrival("motu:5", 0.0),
        ];
        let proposal = propose_delays(&arrivals, 48_000.0, DEFAULT_MAX_DELAY_MS).expect("proposal");
        let json = proposal.to_json();
        for needle in [
            "\"schema\": \"khaen-delay-proposal/v1\"",
            "\"policy\": \"to_earliest\"",
            "\"sample_rate\": 48000",
            "\"reference_channel\": \"motu:3\"",
            "\"channel\": \"motu:0\"",
            "\"exceeds_limit\": false",
            "\"why\": \"no_arrival_data\"",
        ] {
            assert!(json.contains(needle), "缺 {needle} 于\n{json}");
        }
        // 数字不该出现浮点尾巴
        assert!(!json.contains("4.330000"), "{json}");
    }

    fn sample_plan(proposal: &DelayProposal) -> CalibrationApplyPlan {
        CalibrationApplyPlan::from_proposal(
            proposal,
            ModalEqSection::default(),
            "fnv1a64:0000000000000000",
        )
    }

    fn sample_verdict() -> PairSumVerdict {
        PairSumVerdict {
            fc_hz: 80.0,
            family: FilterFamily::LinkwitzRiley,
            order: 4,
            designed_polarity: Polarity::Normal,
            band_hz: (71.2, 89.8),
            points_in_band: 40,
            flatness_db: 0.8,
            max_deviation_db: 1.1,
            phase_at_fc_deg: 3.0,
            flatness_ok: true,
            deviation_ok: true,
            phase_ok: true,
            pair_mismatch: false,
        }
    }

    #[test]
    fn compensation_report_keeps_thresholds_visible_and_uncalibrated() {
        let arrivals = vec![
            ChannelArrival::new("motu:3", 0.000, 0.0),
            ChannelArrival::new("motu:0", 0.004_33, 0.0),
        ];
        let proposal = propose_delays(&arrivals, 48_000.0, DEFAULT_MAX_DELAY_MS).expect("proposal");
        let plan = sample_plan(&proposal);
        let report = CompensationReport::new(
            proposal,
            vec![sample_verdict()],
            ExcludedBands::new(Vec::new()),
            BandCoverage {
                single: 10,
                pair: 2,
                gap: 0,
            },
            PairSumLimits::default(),
            plan,
        );
        assert!(report.all_passed());
        let json = report.to_json();
        assert!(json.contains("\"crossover_pairs\""), "{json}");
        assert!(json.contains("\"max_flatness_db\": 1.5"), "{json}");
        assert!(json.contains("\"max_phase_error_deg\": 45"), "{json}");
        // 阈值是经验值这件事必须写在产物里
        assert!(json.contains("\"calibrated\": false"), "{json}");
        assert!(json.contains("\"band_coverage\""), "{json}");
        assert!(json.contains("\"all_passed\": true"), "{json}");
    }

    #[test]
    fn compensation_report_is_not_passing_when_a_gap_band_exists() {
        let arrivals = vec![ChannelArrival::new("a", 0.0, 0.0)];
        let proposal = propose_delays(&arrivals, 48_000.0, DEFAULT_MAX_DELAY_MS).expect("proposal");
        let plan = sample_plan(&proposal);
        let report = CompensationReport::new(
            proposal,
            vec![sample_verdict()],
            ExcludedBands::new(Vec::new()),
            BandCoverage {
                single: 10,
                pair: 2,
                gap: 1,
            },
            PairSumLimits::default(),
            plan,
        );
        assert!(!report.all_passed(), "有缺口带就不能算全通过");
    }

    // --- 新增：可 apply 形式 / 指纹 / 模态 EQ / 原子载荷 ---

    #[test]
    fn apply_delays_skips_excluded_and_over_limit_channels() {
        let arrivals = vec![
            ChannelArrival::new("a", 0.000, 0.0),
            ChannelArrival::new("b", 0.004, 0.0),
            ChannelArrival::new("c", 0.080, 0.0), // 超 50 ms 上限
            ChannelArrival::missing_arrival("d", 0.0),
        ];
        let proposal = propose_delays(&arrivals, 48_000.0, DEFAULT_MAX_DELAY_MS).expect("proposal");
        let writes = proposal.apply_delays();
        // c 超限、d 被排除 -> 只剩 a、b
        assert_eq!(writes.len(), 2, "{writes:?}");
        assert_eq!(writes[0].channel, "a");
        assert!((writes[0].delay_ms).abs() < 1e-9);
        assert_eq!(writes[1].channel, "b");
        assert!((writes[1].delay_ms - 4.0).abs() < 1e-9);
        assert!(
            !writes.iter().any(|write| write.channel == "c"),
            "{writes:?}"
        );
        assert!(
            !writes.iter().any(|write| write.channel == "d"),
            "{writes:?}"
        );
    }

    fn cfg(channel: &str, hpf: f64, polarity: i32) -> ChannelConfigEntry {
        ChannelConfigEntry {
            channel: channel.to_string(),
            hpf_hz: hpf,
            hpf_type: "LR4".to_string(),
            lpf_hz: 0.0,
            lpf_type: String::new(),
            polarity,
        }
    }

    fn route(from: &str, to: &str, gain_db: f64) -> RoutingCellEntry {
        RoutingCellEntry {
            from: from.to_string(),
            to: to.to_string(),
            gain_db,
        }
    }

    #[test]
    fn fingerprint_ignores_input_order() {
        let channels = vec![cfg("b", 80.0, 1), cfg("a", 60.0, -1)];
        let routing = vec![route("a", "x", 0.0), route("b", "y", -3.0)];
        let forward = config_fingerprint(&channels, &routing);

        let channels_rev = vec![cfg("a", 60.0, -1), cfg("b", 80.0, 1)];
        let routing_rev = vec![route("b", "y", -3.0), route("a", "x", 0.0)];
        let backward = config_fingerprint(&channels_rev, &routing_rev);

        assert_eq!(forward, backward, "同一套配置换顺序必须得到同一指纹");
        assert!(forward.starts_with("fnv1a64:"), "{forward}");
    }

    #[test]
    fn fingerprint_changes_when_the_configuration_changes() {
        let channels = vec![cfg("a", 60.0, 1), cfg("b", 80.0, 1)];
        let routing = vec![route("a", "x", 0.0)];
        let base = config_fingerprint(&channels, &routing);

        // 改分频
        let mut changed = channels.clone();
        changed[0].hpf_hz = 70.0;
        assert_ne!(base, config_fingerprint(&changed, &routing), "改分频必须变");

        // 翻极性
        let mut flipped = channels.clone();
        flipped[1].polarity = -1;
        assert_ne!(base, config_fingerprint(&flipped, &routing), "翻极性必须变");

        // 动路由
        let routing_changed = vec![route("a", "x", -3.0)];
        assert_ne!(
            base,
            config_fingerprint(&channels, &routing_changed),
            "改路由必须变"
        );
    }

    #[test]
    fn modal_eq_section_takes_designer_bands_verbatim() {
        use khaen_designer::modal_peq::{BandType, ChannelPeq};

        let mut channel = ChannelPeq::new("SUB1", 3).expect("channel");
        let band =
            ModalBand::from_params(BandType::Peaking, 63.0, 8.0, -4.5, 48_000.0).expect("band");
        channel.push_band(band.clone());

        let section = ModalEqSection::from_channel_peq(&[channel]);
        assert!(section.include);
        assert_eq!(section.total_bands(), 1);
        let kept = &section.bands_per_channel[0];
        assert_eq!(kept.channel, "CH3");
        assert_eq!(kept.index, 3);
        // 系数必须原样保留，不重算
        assert_eq!(kept.bands[0].b, band.b);
        assert_eq!(kept.bands[0].a, band.a);
    }

    #[test]
    fn apply_plan_validation_rejects_a_missing_or_foreign_fingerprint() {
        let arrivals = vec![ChannelArrival::new("a", 0.0, 0.0)];
        let proposal = propose_delays(&arrivals, 48_000.0, DEFAULT_MAX_DELAY_MS).expect("proposal");

        let empty = CalibrationApplyPlan::from_proposal(&proposal, ModalEqSection::default(), "");
        assert_eq!(empty.validate().expect_err("empty").code(), INPUT);

        let foreign = CalibrationApplyPlan::from_proposal(
            &proposal,
            ModalEqSection::default(),
            "sha256:deadbeef",
        );
        assert_eq!(foreign.validate().expect_err("prefix").code(), INPUT);

        let good = sample_plan(&proposal);
        assert!(good.validate().is_ok());
    }

    #[test]
    fn apply_plan_validation_rejects_duplicate_writes_and_bad_bands() {
        let arrivals = vec![ChannelArrival::new("a", 0.0, 0.0)];
        let proposal = propose_delays(&arrivals, 48_000.0, DEFAULT_MAX_DELAY_MS).expect("proposal");

        let mut duplicated = sample_plan(&proposal);
        duplicated.delay_writes = vec![
            ChannelDelayWrite {
                channel: "a".to_string(),
                delay_ms: 1.0,
            },
            ChannelDelayWrite {
                channel: "a".to_string(),
                delay_ms: 2.0,
            },
        ];
        assert_eq!(duplicated.validate().expect_err("dup").code(), INPUT);

        // 非有限的段频点必须被拒（否则会写进产物里变成 NaN）
        use khaen_designer::modal_peq::BandType;
        let bad_band =
            ModalBand::from_params(BandType::Peaking, 63.0, 8.0, -4.5, 48_000.0).expect("band");
        let mut section = ModalEqSection::default();
        let mut bad = bad_band;
        bad.freq_hz = f64::NAN;
        section.bands_per_channel.push(ChannelModalBands {
            channel: "a".to_string(),
            index: 0,
            bands: vec![bad],
        });
        let mut plan = sample_plan(&proposal);
        plan.modal_eq = section;
        assert_eq!(plan.validate().expect_err("bad band").code(), INPUT);
    }

    #[test]
    fn report_json_carries_fingerprint_and_modal_eq() {
        use khaen_designer::modal_peq::{BandType, ChannelPeq};

        let arrivals = vec![
            ChannelArrival::new("motu:3", 0.000, 0.0),
            ChannelArrival::new("motu:0", 0.004, 0.0),
        ];
        let proposal = propose_delays(&arrivals, 48_000.0, DEFAULT_MAX_DELAY_MS).expect("proposal");

        let mut channel = ChannelPeq::new("SUB1", 0).expect("channel");
        channel.push_band(
            ModalBand::from_params(BandType::Peaking, 63.0, 8.0, -4.5, 48_000.0).expect("band"),
        );
        let section = ModalEqSection::from_channel_peq(&[channel]);
        let fingerprint = config_fingerprint(&[cfg("motu:0", 60.0, 1)], &[]);
        let plan = CalibrationApplyPlan::from_proposal(&proposal, section, fingerprint);

        let report = CompensationReport::new(
            proposal,
            vec![sample_verdict()],
            ExcludedBands::new(Vec::new()),
            BandCoverage {
                single: 10,
                pair: 2,
                gap: 0,
            },
            PairSumLimits::default(),
            plan,
        );
        let json = report.to_json();
        assert!(
            json.contains("\"config_fingerprint\": \"fnv1a64:"),
            "{json}"
        );
        assert!(json.contains("\"delay_writes\""), "{json}");
        assert!(json.contains("\"modal_eq\": {\"include\": true"), "{json}");
        assert!(json.contains("\"bands_per_channel\""), "{json}");
        assert!(json.contains("\"type\": \"peaking\""), "{json}");
        assert!(json.contains("63"), "{json}");
        assert!(json.contains("\"all_passed\": true"), "{json}");
    }

    // --- 新增：权威产物 JSON schema ---

    fn sample_artifact() -> CalibrationArtifact {
        use khaen_designer::modal_peq::{BandType, ChannelPeq};

        let arrivals = vec![
            ChannelArrival::new("motu:3", 0.010_000, 0.0),
            ChannelArrival::new("motu:0", 0.014_330, 0.0),
            ChannelArrival::missing_arrival("motu:5", 0.0),
        ];
        let delay = propose_delays(&arrivals, 48_000.0, DEFAULT_MAX_DELAY_MS).expect("proposal");

        let mut channel = ChannelPeq::new("SUB1", 0).expect("channel");
        channel.push_band(
            ModalBand::from_params(BandType::Peaking, 63.0, 8.0, -4.5, 48_000.0).expect("band"),
        );
        let modal_eq = ModalEqSection::from_channel_peq(&[channel]);

        CalibrationArtifact::new(
            "cal-2026-12-10-a",
            delay,
            modal_eq,
            config_fingerprint(&[cfg("CH0", 60.0, 1)], &[]),
            vec![ChannelMapEntry::new(0, "motu:0")],
        )
        .expect("artifact")
    }

    #[test]
    fn artifact_json_matches_the_agreed_top_level_schema() {
        let json = sample_artifact().to_json();
        for needle in [
            "\"schema\": \"khaen-delay-proposal/v1\"",
            "\"session_id\": \"cal-2026-12-10-a\"",
            "\"sample_rate\": 48000",
            "\"config_fingerprint\": \"fnv1a64:",
            "\"delay\": {",
            "\"reference_channel\": \"motu:3\"",
            "\"modal_eq\": {",
            "\"index\": 0",
            "\"channel_map\": {",
            "\"include\": true",
            "\"excluded\": [",
            "\"notes\": [",
        ] {
            assert!(json.contains(needle), "缺 {needle} 于\n{json}");
        }
        // delay.channels 的字段一个都不能少
        for needle in [
            "\"arrival_ms\"",
            "\"current_delay_ms\"",
            "\"proposed_delay_ms\"",
            "\"delta_ms\"",
            "\"exceeds_limit\"",
        ] {
            assert!(json.contains(needle), "缺 {needle} 于\n{json}");
        }
        // band 字段照 designer 的定义
        for needle in [
            "\"type\": \"peaking\"",
            "\"freq_hz\"",
            "\"q\"",
            "\"gain_db\"",
            "\"b\": [",
            "\"a\": [",
        ] {
            assert!(json.contains(needle), "缺 {needle} 于\n{json}");
        }
        // 缺数据的通道必须出现在 excluded
        assert!(json.contains("\"why\": \"no_arrival_data\""), "{json}");
    }

    #[test]
    fn artifact_requires_a_session_id() {
        let base = sample_artifact();
        let mut artifact = base.clone();
        artifact.session_id = String::new();
        assert_eq!(
            artifact.validate().expect_err("empty session").code(),
            INPUT
        );

        let mut too_long = base;
        too_long.session_id = "x".repeat(129);
        assert_eq!(too_long.validate().expect_err("long session").code(), INPUT);
    }

    #[test]
    fn modal_bands_index_is_primary_key_and_channel_cross_checks_it() {
        // lead 2026-12-10 定稿：index 是主键（DAC 序号）；channel == CH<index> 与 channel_map
        // 一起作交叉校验，三者对不上就报错，不猜。
        let artifact = sample_artifact();
        let bands = &artifact.modal_eq.bands_per_channel[0];
        assert_eq!(bands.index, 0, "index 必须是 DAC 序号");
        assert_eq!(bands.channel, "CH0", "channel 由 index 派生");

        let json = artifact.to_json();
        assert!(
            json.contains("\"channel\": \"CH0\", \"index\": 0"),
            "{json}"
        );
        assert!(json.contains("\"channel_map\": {"), "{json}");
        assert!(json.contains("\"CH0\": \"motu:0\""), "{json}");

        // 手改名字必须被拒：名字与 index 不一致就是交叉校验失败
        let mut renamed = artifact;
        renamed.modal_eq.bands_per_channel[0].channel = "SUB1".to_string();
        let error = renamed.validate().expect_err("channel must follow index");
        assert_eq!(error.code(), INPUT);
        assert!(error.message().contains("CH0"), "{error}");
    }

    #[test]
    fn artifact_rejects_bands_without_a_channel_map_entry() {
        let mut artifact = sample_artifact();
        artifact.channel_map.clear();
        let error = artifact.validate().expect_err("no map");
        assert_eq!(error.code(), INPUT);
        assert!(error.message().contains("channel_map entry"), "{error}");
    }

    #[test]
    fn artifact_rejects_an_ambiguous_channel_map() {
        let mut duplicated = sample_artifact();
        duplicated
            .channel_map
            .push(ChannelMapEntry::new(1, "motu:0"));
        assert_eq!(duplicated.validate().expect_err("dup daemon").code(), INPUT);

        let mut twice = sample_artifact();
        twice.channel_map = vec![
            ChannelMapEntry::new(0, "motu:0"),
            ChannelMapEntry::new(0, "motu:1"),
        ];
        assert_eq!(twice.validate().expect_err("dup designer").code(), INPUT);
    }

    #[test]
    fn artifact_rejects_duplicate_modal_indexes() {
        use khaen_designer::modal_peq::{BandType, ChannelPeq};

        let mut artifact = sample_artifact();
        let mut other = ChannelPeq::new("SUB2", 0).expect("channel");
        other.push_band(
            ModalBand::from_params(BandType::Peaking, 125.0, 6.0, -3.0, 48_000.0).expect("band"),
        );
        artifact.modal_eq.bands_per_channel.push(ChannelModalBands {
            channel: other.name.clone(),
            index: other.index,
            bands: other.bands.clone(),
        });
        let error = artifact.validate().expect_err("duplicate index");
        assert_eq!(error.code(), INPUT);
        assert!(error.message().contains("join key"), "{error}");
    }
    #[test]
    fn artifact_rejects_non_finite_band_coefficients() {
        // ModalBand 的字段是 pub，from_params 之后仍可被改坏；
        // 坏系数必须在这里被拦下，而不是拼成 "NaN" 让 daemon 解析失败。
        let mut artifact = sample_artifact();
        artifact.modal_eq.bands_per_channel[0].bands[0].b[0] = f64::NAN;
        let error = artifact.validate().expect_err("NaN coefficient");
        assert_eq!(error.code(), INPUT);
        assert!(error.message().contains("b[0]"), "{error}");
    }

    #[test]
    fn artifact_rejects_a_band_that_is_not_normalized_to_a0_one() {
        // designer 归一化到 a0 = 1，daemon 直接套用；a0 != 1 等于静默算错增益。
        let mut artifact = sample_artifact();
        artifact.modal_eq.bands_per_channel[0].bands[0].a[0] = 2.0;
        let error = artifact.validate().expect_err("a0");
        assert_eq!(error.code(), INPUT);
        assert!(error.message().contains("a0 = 1"), "{error}");
    }

    #[test]
    fn a_corrupt_band_never_produces_invalid_json() {
        // 兜底：即使校验被绕过，to_json 也只能吐可解析的 JSON。
        let mut artifact = sample_artifact();
        artifact.modal_eq.bands_per_channel[0].bands[0].a[1] = f64::INFINITY;
        let json = artifact.to_json();
        assert!(!json.contains("NaN"), "{json}");
        assert!(!json.contains("inf"), "{json}");
        assert!(json.contains("\"a\": [1, null"), "{json}");

        // 真正的判据：用真实解析器过一遍，而不是靠字符串里没出现 NaN
        let parsed: serde_json::Value =
            serde_json::from_str(&json).expect("artifact JSON must always parse");
        let a = &parsed["modal_eq"]["channels"][0]["bands"][0]["a"];
        assert!(a[0].is_number(), "{json}");
        assert!(a[1].is_null(), "{json}");
    }
    #[test]
    fn artifact_rejects_more_bands_than_the_designer_allows() {
        use khaen_designer::modal_peq::BandType;

        let mut artifact = sample_artifact();
        let band =
            ModalBand::from_params(BandType::Peaking, 63.0, 8.0, -4.5, 48_000.0).expect("band");
        artifact.modal_eq.bands_per_channel[0].bands = vec![band; MAX_MODAL_BANDS_PER_CHANNEL + 1];
        let error = artifact.validate().expect_err("over the limit");
        assert_eq!(error.code(), INPUT);
        assert!(error.message().contains("designer limit"), "{error}");
    }

    #[test]
    fn artifact_delay_writes_exclude_over_limit_channels() {
        let artifact = sample_artifact();
        let writes = artifact.delay_writes();
        assert_eq!(writes.len(), 2, "{writes:?}");
        assert!(writes
            .iter()
            .all(|write| write.channel.starts_with("motu:")));
    }

    #[test]
    fn artifact_band_array_is_not_double_nested() {
        // 2026-12-10 打印真实样例才发现：曾输出 "bands": [[{...}]] 多套了一层方括号。
        // 这种错不会被解析器报错（合法 JSON），只会让 daemon 拿到嵌套数组。
        let json = sample_artifact().to_json();
        assert!(
            json.contains("\"bands\": [{\"type\""),
            "bands 必须是对象数组，不能是数组的数组\n{json}"
        );
        assert!(
            !json.contains("\"bands\": [["),
            "bands 被多套了一层\n{json}"
        );
    }

    #[test]
    fn diagnostics_list_gap_bands_individually_not_as_a_count() {
        use crate::crossover::{ExcludedBand, ExcludedBands, ExcludedReason};

        let mut artifact = sample_artifact();
        let diagnostics = CalibrationDiagnostics {
            band_coverage: BandCoverage {
                single: 8,
                pair: 2,
                gap: 2,
            },
            excluded_bands: ExcludedBands::new(vec![
                ExcludedBand {
                    channel: "motu:0".to_string(),
                    f_lo_hz: 40.0,
                    f_hi_hz: 50.0,
                    why: ExcludedReason::Gap,
                },
                ExcludedBand {
                    channel: "motu:7".to_string(),
                    f_lo_hz: 50.0,
                    f_hi_hz: 63.0,
                    why: ExcludedReason::Gap,
                },
            ]),
            thresholds: PairSumLimits::default(),
        };
        assert_eq!(diagnostics.gap_bands().len(), 2);
        artifact = artifact.with_diagnostics(diagnostics);

        let json = artifact.to_json();
        // 逐条：channel / f_lo_hz / f_hi_hz / why 四项都要在
        for needle in [
            "\"channel\": \"motu:0\"",
            "\"f_lo_hz\": 40",
            "\"f_hi_hz\": 50",
            "\"why\": \"gap\"",
            "\"channel\": \"motu:7\"",
            "\"f_lo_hz\": 50",
            "\"f_hi_hz\": 63",
        ] {
            assert!(json.contains(needle), "缺 {needle} 于\n{json}");
        }
        // 阈值必须带「未标定」
        assert!(json.contains("\"calibrated\": false"), "{json}");
        assert!(json.contains("\"gap\": 2"), "{json}");
    }

    #[test]
    fn artifact_without_diagnostics_emits_null() {
        let json = sample_artifact().to_json();
        assert!(json.contains("\"diagnostics\": null"), "{json}");
    }
}
