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
    /// 该通道当前已生效的延迟（毫秒）。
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
}

impl CompensationReport {
    /// 装订三部分产物。
    pub fn new(
        delay_proposal: DelayProposal,
        crossover_pairs: Vec<PairSumVerdict>,
        excluded_bands: ExcludedBands,
        band_coverage: BandCoverage,
        thresholds: PairSumLimits,
    ) -> Self {
        Self {
            delay_proposal,
            crossover_pairs,
            excluded_bands,
            band_coverage,
            thresholds,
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

/// JSON 数字：有限值用最短表示，避免 4.33 变成 4.330000000000001。
fn num(value: f64) -> String {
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
        );
        assert!(!report.all_passed(), "有缺口带就不能算全通过");
    }
}
