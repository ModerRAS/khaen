//! 校准产物（`khaen-delay-proposal/v1`）在 daemon 侧的读取、校验与落地。
//!
//! # 为什么需要这一层
//!
//! 算法侧（`crates/calibration`）交付的校准产物有两半载荷：
//!
//! - `delay.channels[].proposed_delay_ms` —— 要写进 `model.hot.delay_ms` 的延迟；
//! - `modal_eq.channels[].bands` —— 每 lane 的模态 EQ 双二阶段（已算好的 b/a 系数）。
//!
//! 两半必须**作为一次动作**落地：只写延迟不落产物，下次编译就不知道这次校准带了哪些段；
//! 只落产物不写延迟，产物里的延迟建议永远不生效。所以本模块既提供“编译时读取产物”的只读
//! 解析，也提供 `model::apply_calibration_artifact` 用的落盘计划（延迟写入 + 产物体）。
//!
//! # 契约（2026-12-10 lead 定稿）
//!
//! - **`modal_eq.channels[].index` 是唯一 join key**：它就是 DAC 序号，与 `motu:<index>`
//!   配对；产物里的 `channel` 字段（如 `SUB1`）**只作人读**，本模块不用它配对。
//! - **采样率必须一致**：band 的 b/a 是按产物 `sample_rate` 算出来的；运行期采样率不同
//!   就**不使用**模态 EQ（套用不同采样率的系数等于给错滤波器），并写明两边数值。
//! - **指纹必须对得上**：产物 `config_fingerprint` 与按当前 model 重算的指纹不符时
//!   **不使用**模态 EQ（不静默用旧 EQ），原因里同时给出两个指纹。
//! - **`index` 必须落在 lane 内**：`index >= lanes` 说明上游传错了 DAC 序号——
//!   产物本身完全合法、JSON 也能解析，只有知道通道拓扑的 daemon 能查出来，所以这里**报错**
//!   （`CalibrationEq::Invalid` -> 编译失败），不跳过、不截断、不猜。
//! - **段数上限**：modal bands + 既有 IIR 分频段 + DC blocker 的总和不得超过引擎每 lane PEQ
//!   上限（`khaen_core::plan::MAX_SECTION_ENTRIES`）；超了由编译报错，**不截断**。
//! - `diagnostics` 不参与数学，但也不丢弃：条数/首条原因/`thresholds.calibrated`
//!   进编译 notes 与 apply 回执，便于事后追溯。
//!
//! # 被否掉的备选
//!
//! - **用 `channel` 字段配对**：designer 名（`SUB1`）与 daemon 的 `motu:N` 不是同一套
//!   id，配对必然要维护一张映射表；而 `index` 本来就在产物里，多一张表就多一处不一致。
//! - **让算法侧直接给 `motu:N` id**：那等于把 daemon 的 id 编码规则复制到算法侧，
//!   id 规则一改两边就漂移；`index` 是纯整数，没有这种耦合。
//! - **读不到产物就回落到“上一次的模态 EQ”**：那正是“静默用旧 EQ”，配置一变就会套错系数，
//!   所以读不到一律视为没有模态 EQ，并把原因写进 notes/reasons。
//! - **超限时截断到上限**：截断后的 EQ 不再是算法侧验证过的那一条，等于静默改数据；所以报错。
//!
//! # 代价与边界
//!
//! - 每次编译都要读一遍 `<state_dir>/calibration/apply-plan.json`（小文件，几 KiB）；
//!   读不到不阻塞编译，只让模态 EQ 关闭并写原因。
//! - 指纹口径是本模块定义的（见 `live_config_fingerprints`）：channel 名 + 分频 + 极性 +
//!   已连接路由格子。算法侧的产出方必须用**同一口径**，否则本层会判定“配置不符”并关闭模态 EQ
//!   ——失败方向是安全的一侧（不套错系数），但功能不生效，需要两边对齐口径。
//! - 产物**存在但自相矛盾**（`index` 越界）时编译直接失败：这是刻意的 fail-closed，
//!   删掉/换掉那个产物文件即可恢复；不会出现“段挂到错误通道却一切正常”的静默错误。
//!
//! # 违背信号（后续出现这些做法说明偏离了原目的）
//!
//! - 为了“让校准生效”而跳过指纹/采样率检查；
//! - 在 `channel` 字段上另做映射；
//! - 超限时截断 bands 或悄悄丢掉部分 lane；
//! - 读产物失败时保留上一份模态 EQ。
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;

use khaen_calibration::{config_fingerprint, ChannelConfigEntry, RoutingCellEntry};
use khaen_core::plan::{LaneFir, PeqSection, PostFirSection, MAX_POST_FIR_TAPS};

use super::{Model, MAX_DELAY_MS};

/// 校准产物的 schema（算法侧定稿的权威 JSON schema）。
pub const SCHEMA: &str = "khaen-delay-proposal/v1";
/// 产物内可选 `fir_lanes` 段的 schema（T403b：每 lane 混合相位 FIR）。
pub const FIR_LANES_SCHEMA: &str = "khaen-fir-lanes/v1";
/// 校准产物在状态目录下的子目录。
pub const DIR_NAME: &str = "calibration";
/// 已应用产物的文件名（`<state_dir>/calibration/apply-plan.json`）。
pub const ARTIFACT_FILE: &str = "apply-plan.json";
/// 指纹前缀（与算法侧同一套 FNV-1a 摘要；换算法必须换前缀）。
pub const FINGERPRINT_PREFIX: &str = "fnv1a64";
/// 产物文件上限（4 MiB：与方案文件同量级，足够 32 段/通道的完整产物）。
pub const MAX_ARTIFACT_BYTES: u64 = 4 * 1024 * 1024;
/// session_id 上限（与算法侧 `CalibrationArtifact::validate` 同口径）。
pub const MAX_SESSION_ID_CHARS: usize = 128;
/// 双二阶段 a0 与 1 的容差（plan ABI v3 的 PEQ 段不带 a0，必须已归一化）。
const A0_TOLERANCE: f64 = 1e-9;

/// 产物解析/校验问题的稳定分类（调用方映射成错误码/原因文案）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactProblem {
    /// 稳定分类（`invalid_json` / `unsupported_schema` / ...）。
    pub kind: &'static str,
    /// 人读说明（含具体字段/数值）。
    pub message: String,
}

impl ArtifactProblem {
    fn new(kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ArtifactProblem {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.kind, self.message)
    }
}

// ---------------------------------------------------------------------------
// 解析后的产物（域类型；与 JSON 结构解耦）
// ---------------------------------------------------------------------------

/// 一条延迟建议（`delay.channels[]`）。
#[derive(Debug, Clone, PartialEq)]
pub struct DelayChannel {
    /// daemon 通道 id（`motu:<index>`；算法侧按 daemon id 填写）。
    pub channel: String,
    /// 到达时刻（ms，相对参考通道；追溯用）。
    pub arrival_ms: f64,
    /// 现状延迟（ms，写之前的 model 值）。
    pub current_delay_ms: f64,
    /// 建议延迟（ms，要写进 `model.hot.delay_ms`）。
    pub proposed_delay_ms: f64,
    /// 建议增量（ms）。
    pub delta_ms: f64,
    /// 建议值是否超过平台延迟上限（超限的条目不写，见 `plan_delay_writes`）。
    pub exceeds_limit: bool,
}

/// 一条被排除的通道（`excluded[]`；只作追溯，不参与数学）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExcludedChannel {
    /// 通道 id。
    pub channel: String,
    /// 排除原因（算法侧稳定字符串，如 `no_arrival_data`）。
    pub why: String,
}

/// 一个模态 EQ 双二阶段（b/a 已由 designer 算好，本模块**不重算**）。
#[derive(Debug, Clone, PartialEq)]
pub struct ModalBand {
    /// 段类型（`peaking` / `lowshelf` / ...；只作追溯，不参与数学）。
    pub band_type: String,
    /// 中心/拐点频率（Hz）。
    pub freq_hz: f64,
    /// Q。
    pub q: f64,
    /// 增益（dB）。
    pub gain_db: f64,
    /// 分子系数 b0/b1/b2。
    pub b: [f64; 3],
    /// 分母系数 a0/a1/a2（a0 必须为 1；plan 的 `PeqSection` 不带 a0）。
    pub a: [f64; 3],
}

impl ModalBand {
    /// 转成方案文件的 PEQ 段（a0 必须已归一化为 1）。
    pub fn peq_section(&self) -> PeqSection {
        PeqSection {
            b0: self.b[0] as f32,
            b1: self.b[1] as f32,
            b2: self.b[2] as f32,
            a1: self.a[1] as f32,
            a2: self.a[2] as f32,
        }
    }
}

/// 一个 lane 的模态 EQ 段（`modal_eq.channels[]`）。
#[derive(Debug, Clone, PartialEq)]
pub struct ModalChannel {
    /// designer 名（如 `SUB1`；**只作人读**，配对一律用 `index`）。
    pub channel: String,
    /// DAC 序号（join key）。
    pub index: u16,
    /// 级联段。
    pub bands: Vec<ModalBand>,
}

/// 模态 EQ 段集合。
#[derive(Debug, Clone, PartialEq)]
pub struct ModalEqSection {
    /// 这次校准带没带模态 EQ（false = 只校延迟）。
    pub include: bool,
    /// 每 lane 的段。
    pub channels: Vec<ModalChannel>,
}

/// band 覆盖统计（`diagnostics.band_coverage`；只作追溯）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BandCoverage {
    /// 单点覆盖的带数。
    pub single: u32,
    /// 成对覆盖的带数。
    pub pair: u32,
    /// 缺口带数。
    pub gap: u32,
    /// 总带数。
    pub total: u32,
}

/// 判定阈值（`diagnostics.thresholds`；`calibrated` 恒 false = 阈值未在本房间标定）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DiagnosticThresholds {
    /// 带宽度（倍频程）。
    pub band_octaves: f64,
    /// 最大平坦度（dB）。
    pub max_flatness_db: f64,
    /// 最大偏差（dB）。
    pub max_deviation_db: f64,
    /// 最大相位误差（度）。
    pub max_phase_error_deg: f64,
    /// 阈值是否已标定。
    pub calibrated: bool,
}

/// 一条缺口带（`diagnostics.excluded_bands[]`；逐条，不只给计数）。
#[derive(Debug, Clone, PartialEq)]
pub struct ExcludedBand {
    /// 通道。
    pub channel: String,
    /// 频带下限（Hz）。
    pub f_lo_hz: f64,
    /// 频带上限（Hz）。
    pub f_hi_hz: f64,
    /// 未参与判定的原因（如 `gap`）。
    pub why: String,
}

/// 诊断块（可选；不参与 compile 数学，但必须能追溯）。
#[derive(Debug, Clone, PartialEq)]
pub struct Diagnostics {
    /// 带数覆盖统计。
    pub band_coverage: BandCoverage,
    /// 判定阈值。
    pub thresholds: DiagnosticThresholds,
    /// 未被判定的频带（逐条）。
    pub excluded_bands: Vec<ExcludedBand>,
}
/// 一次校准的完整产物（`khaen-delay-proposal/v1`）。
#[derive(Debug, Clone, PartialEq)]
pub struct CalibrationArtifact {
    /// schema（解析时已校验 = SCHEMA）。
    pub schema: String,
    /// 这一次校准的会话 id（追溯用；apply 回执里能看到）。
    pub session_id: String,
    /// 系数是按这个采样率算出来的（与运行期不一致就不使用）。
    pub sample_rate: u32,
    /// 配置指纹（`fnv1a64:...`）。
    pub config_fingerprint: String,
    /// 延迟建议。
    pub delay: DelaySection,
    /// 模态 EQ 段。
    pub modal_eq: ModalEqSection,
    /// 被排除的通道。
    pub excluded: Vec<ExcludedChannel>,
    /// 产物自带说明。
    pub notes: Vec<String>,
    /// 可选诊断。
    pub diagnostics: Option<Diagnostics>,
    /// T403b：可选的每 lane FIR（`fir_lanes` 段）。旧产物/无 FIR 为 None，编译仍 ABI v3。
    pub fir_lanes: Option<PostFirSection>,
}

/// `delay` 段。
#[derive(Debug, Clone, PartialEq)]
pub struct DelaySection {
    /// 参考通道（人读）。
    pub reference_channel: String,
    /// 各通道建议。
    pub channels: Vec<DelayChannel>,
}

impl CalibrationArtifact {
    /// 解析 + 校验权威 JSON（算法侧 CalibrationArtifact::to_json 的输出）。
    ///
    /// 任何字段问题都返回 ArtifactProblem：调用方把“文件在但读不懂”当成
    /// **没有模态 EQ**（不报错、不编数据），只有 index 越界这类**拓扑不一致**
    /// 才在 resolve_artifact 里升级成编译错误。
    pub fn parse(bytes: &[u8]) -> Result<Self, ArtifactProblem> {
        if bytes.len() as u64 > MAX_ARTIFACT_BYTES {
            return Err(ArtifactProblem::new(
                "artifact_too_large",
                format!(
                    "the calibration artifact is {} bytes, above the {MAX_ARTIFACT_BYTES}-byte limit",
                    bytes.len()
                ),
            ));
        }
        let raw: ArtifactJson = serde_json::from_slice(bytes).map_err(|error| {
            ArtifactProblem::new(
                "invalid_json",
                format!("the calibration artifact is not valid JSON: {error}"),
            )
        })?;
        Self::from_json(raw)
    }

    fn from_json(raw: ArtifactJson) -> Result<Self, ArtifactProblem> {
        let schema = raw.schema.ok_or_else(|| {
            ArtifactProblem::new("unsupported_schema", "the artifact has no schema field")
        })?;
        if schema != SCHEMA {
            return Err(ArtifactProblem::new(
                "unsupported_schema",
                format!("the artifact schema is {schema:?}, expected {SCHEMA:?}"),
            ));
        }
        let session_id = raw.session_id.unwrap_or_default();
        if session_id.trim().is_empty() {
            return Err(ArtifactProblem::new(
                "bad_session_id",
                "session_id must not be empty: an artifact without a session cannot be traced",
            ));
        }
        if session_id.chars().count() > MAX_SESSION_ID_CHARS {
            return Err(ArtifactProblem::new(
                "bad_session_id",
                format!("session_id is longer than {MAX_SESSION_ID_CHARS} chars"),
            ));
        }
        let sample_rate = raw.sample_rate.ok_or_else(|| {
            ArtifactProblem::new(
                "bad_sample_rate",
                "sample_rate is required: the modal coefficients are only valid at the rate they were computed for",
            )
        })?;
        if sample_rate == 0 {
            return Err(ArtifactProblem::new(
                "bad_sample_rate",
                "sample_rate must be positive",
            ));
        }
        let config_fingerprint = raw.config_fingerprint.unwrap_or_default();
        if !config_fingerprint.starts_with(FINGERPRINT_PREFIX) {
            return Err(ArtifactProblem::new(
                "bad_fingerprint",
                format!(
                    "config_fingerprint {config_fingerprint:?} does not start with {FINGERPRINT_PREFIX:?}; an artifact that cannot be tied to a configuration is not usable"
                ),
            ));
        }
        let delay = raw.delay.ok_or_else(|| {
            ArtifactProblem::new("bad_delay", "the artifact has no delay section")
        })?;
        let mut channels: Vec<DelayChannel> = Vec::with_capacity(delay.channels.len());
        for (position, channel) in delay.channels.into_iter().enumerate() {
            if channel.channel.trim().is_empty() {
                return Err(ArtifactProblem::new(
                    "bad_delay",
                    format!("delay.channels[{position}].channel must not be empty"),
                ));
            }
            if channels
                .iter()
                .any(|existing| existing.channel == channel.channel)
            {
                return Err(ArtifactProblem::new(
                    "duplicate_delay_channel",
                    format!(
                        "delay.channels[{position}] repeats channel {:?}; one channel cannot have two proposed delays",
                        channel.channel
                    ),
                ));
            }
            if !channel.proposed_delay_ms.is_finite() || channel.proposed_delay_ms < 0.0 {
                return Err(ArtifactProblem::new(
                    "bad_delay_value",
                    format!(
                        "channel {} proposed_delay_ms {} must be finite and >= 0",
                        channel.channel, channel.proposed_delay_ms
                    ),
                ));
            }
            channels.push(DelayChannel {
                channel: channel.channel,
                arrival_ms: channel.arrival_ms,
                current_delay_ms: channel.current_delay_ms,
                proposed_delay_ms: channel.proposed_delay_ms,
                delta_ms: channel.delta_ms,
                exceeds_limit: channel.exceeds_limit,
            });
        }
        let modal_eq = raw.modal_eq.ok_or_else(|| {
            ArtifactProblem::new("bad_modal_eq", "the artifact has no modal_eq section")
        })?;
        let mut seen_index: BTreeSet<u16> = BTreeSet::new();
        let mut modal_channels: Vec<ModalChannel> = Vec::with_capacity(modal_eq.channels.len());
        for (position, channel) in modal_eq.channels.into_iter().enumerate() {
            let index = u16::try_from(channel.index).map_err(|_| {
                ArtifactProblem::new(
                    "bad_modal_index",
                    format!(
                        "modal_eq.channels[{position}].index {} does not fit a DAC index (u16)",
                        channel.index
                    ),
                )
            })?;
            if !seen_index.insert(index) {
                return Err(ArtifactProblem::new(
                    "duplicate_modal_index",
                    format!(
                        "modal_eq.channels[{position}] repeats index {index}; index is the daemon join key and must be unique"
                    ),
                ));
            }
            let mut bands: Vec<ModalBand> = Vec::with_capacity(channel.bands.len());
            for (band_position, band) in channel.bands.into_iter().enumerate() {
                validate_band(index, band_position, &band)?;
                bands.push(ModalBand {
                    band_type: band.band_type,
                    freq_hz: band.freq_hz,
                    q: band.q,
                    gain_db: band.gain_db,
                    b: band.b,
                    a: band.a,
                });
            }
            modal_channels.push(ModalChannel {
                channel: channel.channel,
                index,
                bands,
            });
        }
        let diagnostics = raw.diagnostics.map(Diagnostics::from_json);
        let fir_lanes = raw.fir_lanes.map(parse_fir_lanes).transpose()?;
        Ok(Self {
            schema,
            session_id,
            sample_rate,
            config_fingerprint,
            delay: DelaySection {
                reference_channel: delay.reference_channel,
                channels,
            },
            modal_eq: ModalEqSection {
                include: modal_eq.include,
                channels: modal_channels,
            },
            excluded: raw
                .excluded
                .into_iter()
                .map(|entry| ExcludedChannel {
                    channel: entry.channel,
                    why: entry.why,
                })
                .collect(),
            notes: raw.notes,
            diagnostics,
            fir_lanes,
        })
    }

    /// 模态 EQ 总段数。
    pub fn modal_band_count(&self) -> usize {
        self.modal_eq.channels.iter().map(|c| c.bands.len()).sum()
    }
}

fn validate_band(index: u16, position: usize, band: &BandJson) -> Result<(), ArtifactProblem> {
    if !band.freq_hz.is_finite() || band.freq_hz <= 0.0 {
        return Err(ArtifactProblem::new(
            "bad_modal_band",
            format!(
                "modal_eq index {index} band {position}: freq_hz {} must be finite and > 0",
                band.freq_hz
            ),
        ));
    }
    if !band.q.is_finite() || band.q <= 0.0 {
        return Err(ArtifactProblem::new(
            "bad_modal_band",
            format!(
                "modal_eq index {index} band {position}: q {} must be finite and > 0",
                band.q
            ),
        ));
    }
    if !band.gain_db.is_finite() {
        return Err(ArtifactProblem::new(
            "bad_modal_band",
            format!(
                "modal_eq index {index} band {position}: gain_db {} is not finite",
                band.gain_db
            ),
        ));
    }
    for (name, value) in [
        ("b0", band.b[0]),
        ("b1", band.b[1]),
        ("b2", band.b[2]),
        ("a0", band.a[0]),
        ("a1", band.a[1]),
        ("a2", band.a[2]),
    ] {
        if !value.is_finite() {
            return Err(ArtifactProblem::new(
                "bad_modal_band",
                format!("modal_eq index {index} band {position}: {name} is not finite"),
            ));
        }
    }
    if (band.a[0] - 1.0).abs() > A0_TOLERANCE {
        return Err(ArtifactProblem::new(
            "bad_modal_band",
            format!(
                "modal_eq index {index} band {position}: a0 is {} but the plan ABI v3 PEQ section assumes a normalised a0 = 1; the artifact must carry normalised biquads",
                band.a[0]
            ),
        ));
    }
    Ok(())
}
// ---------------------------------------------------------------------------
// T403b：产物可选 `fir_lanes` 段的校验（每 lane 混合相位 FIR -> PostFirSection）
// ---------------------------------------------------------------------------

/// 每条 lane 系数的 SHA-256（hex）：把 f32 系数按 ABI 系数顺序编码为 little-endian 字节。
pub fn fir_coeffs_sha256(coeffs: &[f32]) -> String {
    let mut bytes = Vec::with_capacity(coeffs.len() * 4);
    for coeff in coeffs {
        bytes.extend_from_slice(&coeff.to_le_bytes());
    }
    khaen_core::sha256::sha256_hex(&bytes)
}

fn parse_fir_lanes(raw: FirLanesJson) -> Result<PostFirSection, ArtifactProblem> {
    let schema = raw
        .schema
        .ok_or_else(|| ArtifactProblem::new("bad_fir_lanes", "fir_lanes.schema is missing"))?;
    if schema != FIR_LANES_SCHEMA {
        return Err(ArtifactProblem::new(
            "bad_fir_lanes",
            format!("fir_lanes.schema is {schema:?}, expected {FIR_LANES_SCHEMA:?}"),
        ));
    }
    let latency_samples = raw.latency_samples.ok_or_else(|| {
        ArtifactProblem::new(
            "bad_fir_lanes",
            "fir_lanes.latency_samples is required: post_fir needs a declared alignment latency",
        )
    })?;
    let lane_count = raw.entries.len();
    if lane_count == 0 {
        return Err(ArtifactProblem::new(
            "bad_fir_lanes",
            "fir_lanes.entries is empty: a post_fir section needs one entry per matrix lane",
        ));
    }
    let lanes = u16::try_from(lane_count).map_err(|_| {
        ArtifactProblem::new(
            "bad_fir_lanes",
            format!("fir_lanes has {lane_count} entries, above the u16 lane limit"),
        )
    })?;
    let mut seen = vec![false; lane_count];
    let mut entries = Vec::with_capacity(lane_count);
    for (position, entry) in raw.entries.into_iter().enumerate() {
        let lane = u16::try_from(entry.lane).map_err(|_| {
            ArtifactProblem::new(
                "bad_fir_lanes",
                format!(
                    "fir_lanes.entries[{position}].lane {} is not a u16",
                    entry.lane
                ),
            )
        })?;
        if usize::from(lane) >= lane_count {
            return Err(ArtifactProblem::new(
                "bad_fir_lanes",
                format!(
                    "fir_lanes.entries[{position}].lane {lane} is out of range for {lane_count} lane(s)"
                ),
            ));
        }
        if seen[usize::from(lane)] {
            return Err(ArtifactProblem::new(
                "bad_fir_lanes",
                format!("fir_lanes has more than one entry for lane {lane}"),
            ));
        }
        seen[usize::from(lane)] = true;
        let phase_family = u8::try_from(entry.phase_family).map_err(|_| {
            ArtifactProblem::new(
                "bad_fir_lanes",
                format!(
                    "fir_lanes.entries[{position}].phase_family {} is out of range",
                    entry.phase_family,
                ),
            )
        })?;
        if phase_family > 3 {
            return Err(ArtifactProblem::new(
                "bad_fir_lanes",
                format!(
                    "fir_lanes.entries[{position}].phase_family {phase_family} is not in 0..=3"
                ),
            ));
        }
        if entry.coeffs.is_empty() || entry.coeffs.len() > MAX_POST_FIR_TAPS as usize {
            return Err(ArtifactProblem::new(
                "bad_fir_lanes",
                format!(
                    "fir_lanes.entries[{position}].coeffs has {} taps, allowed 1..={MAX_POST_FIR_TAPS}",
                    entry.coeffs.len()
                ),
            ));
        }
        let mut coeffs = Vec::with_capacity(entry.coeffs.len());
        for (tap, value) in entry.coeffs.iter().enumerate() {
            let value = *value as f32;
            if !value.is_finite() {
                return Err(ArtifactProblem::new(
                    "bad_fir_lanes",
                    format!("fir_lanes.entries[{position}].coeffs[{tap}] is not a finite f32"),
                ));
            }
            coeffs.push(value);
        }
        let filter = LaneFir {
            lane,
            phase_family,
            coeffs,
        };
        if let Some(expected) = entry.coeff_sha256.as_deref() {
            let actual = fir_coeffs_sha256(&filter.coeffs);
            if !actual.eq_ignore_ascii_case(expected) {
                return Err(ArtifactProblem::new(
                    "bad_fir_lanes",
                    format!(
                        "fir_lanes.entries[{position}].coeff_sha256 {expected:?} does not match the f32 coefficients ({actual})"
                    ),
                ));
            }
        }
        if filter.peak_index() < latency_samples as usize {
            return Err(ArtifactProblem::new(
                "bad_fir_lanes",
                format!(
                    "fir_lanes.entries[{position}] (lane {lane}) peaks at {} but latency_samples is {latency_samples}: the filter would be early",
                    filter.peak_index()
                ),
            ));
        }
        entries.push(filter);
    }
    entries.sort_by_key(|entry| entry.lane);
    Ok(PostFirSection {
        lanes,
        latency_samples,
        entries,
    })
}

// ---------------------------------------------------------------------------
// JSON（serde）形态：只用于解析，不当公共类型
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct ArtifactJson {
    schema: Option<String>,
    session_id: Option<String>,
    sample_rate: Option<u32>,
    config_fingerprint: Option<String>,
    delay: Option<DelayJson>,
    modal_eq: Option<ModalEqJson>,
    #[serde(default)]
    excluded: Vec<ExcludedJson>,
    #[serde(default)]
    notes: Vec<String>,
    #[serde(default)]
    diagnostics: Option<DiagnosticsJson>,
    #[serde(default)]
    fir_lanes: Option<FirLanesJson>,
}

#[derive(Debug, Deserialize)]
struct FirLanesJson {
    schema: Option<String>,
    latency_samples: Option<u32>,
    #[serde(default)]
    entries: Vec<FirLaneJson>,
}

#[derive(Debug, Deserialize)]
struct FirLaneJson {
    lane: u32,
    #[serde(default)]
    phase_family: u32,
    #[serde(default)]
    coeffs: Vec<f64>,
    #[serde(default)]
    coeff_sha256: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DelayJson {
    #[serde(default)]
    reference_channel: String,
    #[serde(default)]
    channels: Vec<DelayChannelJson>,
}

#[derive(Debug, Deserialize)]
struct DelayChannelJson {
    channel: String,
    #[serde(default)]
    arrival_ms: f64,
    #[serde(default)]
    current_delay_ms: f64,
    proposed_delay_ms: f64,
    #[serde(default)]
    delta_ms: f64,
    #[serde(default)]
    exceeds_limit: bool,
}

#[derive(Debug, Deserialize)]
struct ModalEqJson {
    #[serde(default)]
    include: bool,
    #[serde(default)]
    channels: Vec<ModalChannelJson>,
}

#[derive(Debug, Deserialize)]
struct ModalChannelJson {
    #[serde(default)]
    channel: String,
    index: u32,
    #[serde(default)]
    bands: Vec<BandJson>,
}

#[derive(Debug, Deserialize)]
struct BandJson {
    #[serde(rename = "type", default)]
    band_type: String,
    freq_hz: f64,
    q: f64,
    gain_db: f64,
    b: [f64; 3],
    a: [f64; 3],
}

#[derive(Debug, Deserialize)]
struct ExcludedJson {
    #[serde(default)]
    channel: String,
    #[serde(default)]
    why: String,
}

#[derive(Debug, Deserialize)]
struct DiagnosticsJson {
    #[serde(default)]
    band_coverage: BandCoverageJson,
    thresholds: Option<ThresholdsJson>,
    #[serde(default)]
    excluded_bands: Vec<ExcludedBandJson>,
}

#[derive(Debug, Default, Deserialize)]
struct BandCoverageJson {
    #[serde(default)]
    single: u32,
    #[serde(default)]
    pair: u32,
    #[serde(default)]
    gap: u32,
    #[serde(default)]
    total: u32,
}

#[derive(Debug, Deserialize)]
struct ThresholdsJson {
    #[serde(default)]
    band_octaves: f64,
    #[serde(default)]
    max_flatness_db: f64,
    #[serde(default)]
    max_deviation_db: f64,
    #[serde(default)]
    max_phase_error_deg: f64,
    #[serde(default)]
    calibrated: bool,
}

#[derive(Debug, Deserialize)]
struct ExcludedBandJson {
    #[serde(default)]
    channel: String,
    #[serde(default)]
    f_lo_hz: f64,
    #[serde(default)]
    f_hi_hz: f64,
    #[serde(default)]
    why: String,
}

impl Diagnostics {
    fn from_json(raw: DiagnosticsJson) -> Self {
        let thresholds = raw.thresholds.unwrap_or(ThresholdsJson {
            band_octaves: 0.0,
            max_flatness_db: 0.0,
            max_deviation_db: 0.0,
            max_phase_error_deg: 0.0,
            calibrated: false,
        });
        Self {
            band_coverage: BandCoverage {
                single: raw.band_coverage.single,
                pair: raw.band_coverage.pair,
                gap: raw.band_coverage.gap,
                total: raw.band_coverage.total,
            },
            thresholds: DiagnosticThresholds {
                band_octaves: thresholds.band_octaves,
                max_flatness_db: thresholds.max_flatness_db,
                max_deviation_db: thresholds.max_deviation_db,
                max_phase_error_deg: thresholds.max_phase_error_deg,
                calibrated: thresholds.calibrated,
            },
            excluded_bands: raw
                .excluded_bands
                .into_iter()
                .map(|band| ExcludedBand {
                    channel: band.channel,
                    f_lo_hz: band.f_lo_hz,
                    f_hi_hz: band.f_hi_hz,
                    why: band.why,
                })
                .collect(),
        }
    }
}
// ---------------------------------------------------------------------------
// 状态目录里的产物文件
// ---------------------------------------------------------------------------

/// 从状态目录读到的东西（Missing / Broken 都不算错误：模态 EQ 关闭即可）。
#[derive(Debug, Clone)]
pub enum ArtifactLoad {
    /// 没有产物文件。
    Missing {
        /// 期望路径（写进原因）。
        path: PathBuf,
    },
    /// 文件在，但读不出来 / 读不懂 / schema 不符（视为“没有模态 EQ”，报原因不报错）。
    Broken {
        /// 产物路径。
        path: PathBuf,
        /// 解析/校验问题。
        problem: ArtifactProblem,
    },
    /// 读到了且通过校验（Box 让枚举不被“带字节的已加载产物”撑大）。
    Loaded(Box<LoadedArtifact>),
}

impl ArtifactLoad {
    /// 已加载产物的路径（没有则 None）。
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::Missing { .. } => None,
            Self::Broken { path, .. } => Some(path.as_path()),
            Self::Loaded(loaded) => Some(loaded.path.as_path()),
        }
    }
}

/// 已加载的产物（含文件字节与 sha256，便于 apply 回执追溯）。
#[derive(Debug, Clone)]
pub struct LoadedArtifact {
    /// 文件路径。
    pub path: PathBuf,
    /// 文件字节 sha256（十六进制）。
    pub sha256: String,
    /// 原始字节（apply 原样落盘/回执用）。
    pub bytes: Vec<u8>,
    /// 解析后的产物。
    pub artifact: CalibrationArtifact,
}

/// 产物存储：`<state_dir>/calibration/apply-plan.json`。
#[derive(Debug, Clone)]
pub struct CalibrationStore {
    state_dir: PathBuf,
}

impl CalibrationStore {
    /// 用 daemon 状态目录构造。
    pub fn new(state_dir: impl AsRef<Path>) -> Self {
        Self {
            state_dir: state_dir.as_ref().to_path_buf(),
        }
    }

    /// 产物目录（`<state_dir>/calibration`）。
    pub fn dir(&self) -> PathBuf {
        self.state_dir.join(DIR_NAME)
    }

    /// 产物路径（`<state_dir>/calibration/apply-plan.json`）。
    pub fn path(&self) -> PathBuf {
        self.dir().join(ARTIFACT_FILE)
    }

    /// 读产物（缺失/损坏都返回结构化结果，不 panic、不返回 Err）。
    pub fn load(&self) -> ArtifactLoad {
        let path = self.path();
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return ArtifactLoad::Missing { path };
            }
            Err(error) => {
                return ArtifactLoad::Broken {
                    path,
                    problem: ArtifactProblem::new(
                        "unreadable",
                        format!("cannot stat the calibration artifact: {error}"),
                    ),
                };
            }
        };
        if metadata.len() > MAX_ARTIFACT_BYTES {
            return ArtifactLoad::Broken {
                path,
                problem: ArtifactProblem::new(
                    "artifact_too_large",
                    format!(
                        "the calibration artifact is {} bytes, above the {MAX_ARTIFACT_BYTES}-byte limit",
                        metadata.len()
                    ),
                ),
            };
        }
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                return ArtifactLoad::Broken {
                    path,
                    problem: ArtifactProblem::new(
                        "unreadable",
                        format!("cannot read the calibration artifact: {error}"),
                    ),
                };
            }
        };
        match CalibrationArtifact::parse(&bytes) {
            Ok(artifact) => ArtifactLoad::Loaded(Box::new(LoadedArtifact {
                path,
                sha256: khaen_host::sha256_hex(&bytes),
                bytes,
                artifact,
            })),
            Err(problem) => ArtifactLoad::Broken { path, problem },
        }
    }

    /// 把产物字节暂存成同目录唯一临时文件（commit 成功后才 rename 到正式路径）。
    ///
    /// “先暂存、后安装”是原子 apply 的关键：编译/prepare/commit 任一失败时临时文件随
    /// PendingArtifact 的 Drop 删除，正式路径上要么是旧产物、要么什么都没有——不存在半截。
    pub fn stage(&self, bytes: &[u8]) -> Result<PendingArtifact, String> {
        let dir = self.dir();
        std::fs::create_dir_all(&dir)
            .map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let temporary = dir.join(format!(
            ".{ARTIFACT_FILE}.{}.{unique}.tmp",
            std::process::id()
        ));
        std::fs::write(&temporary, bytes)
            .map_err(|error| format!("cannot write {}: {error}", temporary.display()))?;
        Ok(PendingArtifact {
            path: self.path(),
            temporary,
            installed: false,
        })
    }
}

/// 已暂存、等待 commit 后安装的产物（Drop 时清理未安装的临时文件）。
#[derive(Debug)]
pub struct PendingArtifact {
    path: PathBuf,
    temporary: PathBuf,
    installed: bool,
}

impl PendingArtifact {
    /// 正式安装路径。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// commit 成功后把临时文件 rename 到正式路径（同目录 rename 是原子的）。
    pub fn install(&mut self) -> Result<(), String> {
        std::fs::rename(&self.temporary, &self.path).map_err(|error| {
            format!(
                "cannot install {} from {}: {error}",
                self.path.display(),
                self.temporary.display()
            )
        })?;
        self.installed = true;
        Ok(())
    }
}

impl Drop for PendingArtifact {
    fn drop(&mut self) {
        if !self.installed {
            let _ = std::fs::remove_file(&self.temporary);
        }
    }
}
// ---------------------------------------------------------------------------
// 配置指纹（与算法侧同一套 FNV-1a 口径）
// ---------------------------------------------------------------------------

/// 指纹里的 channel 名口径（算法侧产出方可能用人读名或 daemon id）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FingerprintNaming {
    /// daemon 通道 id（`motu:N`；从 /api/channels 的 id 读）。
    DaemonId,
    /// 通道角色名（`role`，如 `SUB1`；没有角色时回落到 daemon id）。
    RoleName,
}

impl FingerprintNaming {
    /// 稳定字符串（回执/notes 用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DaemonId => "daemon-id",
            Self::RoleName => "role-name",
        }
    }
}

/// 极性口径（算法侧可能读“用户极性”或“有效极性”）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FingerprintPolarity {
    /// 用户设定极性（hot.polarity_user()）。
    User,
    /// 实际生效极性（hot.polarity_effective()，含分频自动反相）。
    Effective,
}

impl FingerprintPolarity {
    /// 稳定字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user-polarity",
            Self::Effective => "effective-polarity",
        }
    }
}

/// 一条候选指纹（口径 + 值）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FingerprintCandidate {
    /// channel 名口径。
    pub naming: FingerprintNaming,
    /// 极性口径。
    pub polarity: FingerprintPolarity,
    /// 指纹值（`fnv1a64:...`）。
    pub value: String,
}

/// 主口径（daemon id + 有效极性）的指纹：回执与测试的稳定值。
pub fn live_config_fingerprint(model: &Model) -> String {
    live_config_fingerprints(model)
        .into_iter()
        .find(|candidate| {
            candidate.naming == FingerprintNaming::DaemonId
                && candidate.polarity == FingerprintPolarity::Effective
        })
        .map(|candidate| candidate.value)
        .unwrap_or_default()
}

/// 当前 model 的候选配置指纹（channel 名 × 极性各两种口径）。
///
/// 为什么给多个候选：算法侧的产出方是从 daemon 的读接口拿配置的，channel 可能用人读名
/// （role）也可能用 id，极性可能取用户值也可能取有效值。这些口径都是**同一份 live 配置**
/// 的函数：分频/极性/路由一变，四个候选一起变，所以“指纹不符”这条判据不会被削弱；
/// 而产出方用哪一种写法都能对上，不用把两边的命名约定绑死。
///
/// 口径本身：每通道 hpf_hz|hpf_type|lpf_hz|lpf_type|polarity（无设计 = 0/空串/0/空串），
/// 加每条**已连接**路由格子 in_channel|out_channel|gain_db；两部分排序后喂同一份
/// khaen_calibration::config_fingerprint（与算法侧同一套 FNV-1a 实现，不另抄一份）。
pub fn live_config_fingerprints(model: &Model) -> Vec<FingerprintCandidate> {
    let routing: Vec<RoutingCellEntry> = model
        .cells
        .iter()
        .filter(|cell| cell.connected)
        .map(|cell| RoutingCellEntry {
            from: cell.in_channel.clone(),
            to: cell.out_channel.clone(),
            gain_db: cell.gain_db,
        })
        .collect();
    let mut candidates = Vec::with_capacity(4);
    for naming in [FingerprintNaming::DaemonId, FingerprintNaming::RoleName] {
        for polarity in [FingerprintPolarity::User, FingerprintPolarity::Effective] {
            let channels: Vec<ChannelConfigEntry> = model
                .channels
                .iter()
                .map(|channel| ChannelConfigEntry {
                    channel: match naming {
                        FingerprintNaming::DaemonId => channel.id.clone(),
                        FingerprintNaming::RoleName => match &channel.role {
                            Some(role) if !role.trim().is_empty() => role.clone(),
                            _ => channel.id.clone(),
                        },
                    },
                    hpf_hz: channel.design.as_ref().map(|d| d.hpf_hz).unwrap_or(0.0),
                    hpf_type: channel
                        .design
                        .as_ref()
                        .map(|d| d.hpf_type.as_str().to_string())
                        .unwrap_or_default(),
                    lpf_hz: channel.design.as_ref().map(|d| d.lpf_hz).unwrap_or(0.0),
                    lpf_type: channel
                        .design
                        .as_ref()
                        .map(|d| d.lpf_type.as_str().to_string())
                        .unwrap_or_default(),
                    polarity: match polarity {
                        FingerprintPolarity::User => i32::from(channel.hot.polarity_user()),
                        FingerprintPolarity::Effective => {
                            i32::from(channel.hot.polarity_effective())
                        }
                    },
                })
                .collect();
            candidates.push(FingerprintCandidate {
                naming,
                polarity,
                value: config_fingerprint(&channels, &routing),
            });
        }
    }
    candidates
}
// ---------------------------------------------------------------------------
// 编译期取舍结果（编译与 apply 共用）
// ---------------------------------------------------------------------------

/// 追溯信息（apply 回执与编译 notes 共用）。
#[derive(Debug, Clone, PartialEq)]
pub struct CalibrationTrace {
    /// 校准会话 id。
    pub session_id: String,
    /// 产物里记录的配置指纹。
    pub config_fingerprint: String,
    /// 按当前 model 重算的主口径指纹。
    pub live_config_fingerprint: String,
    /// 命中的指纹口径（命不中 = None）。
    pub matched: Option<(FingerprintNaming, FingerprintPolarity)>,
    /// 产物里的采样率。
    pub artifact_sample_rate: u32,
    /// 产物路径（内存里的 apply 用目标路径）。
    pub artifact_path: Option<String>,
    /// 产物字节 sha256。
    pub artifact_sha256: Option<String>,
}

impl CalibrationTrace {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "session_id": self.session_id,
            "config_fingerprint": self.config_fingerprint,
            "live_config_fingerprint": self.live_config_fingerprint,
            "fingerprint_convention": self.matched.map(|(naming, polarity)| {
                serde_json::json!({
                    "channel_names": naming.as_str(),
                    "polarity": polarity.as_str(),
                })
            }),
            "artifact_sample_rate": self.artifact_sample_rate,
            "artifact": {
                "path": self.artifact_path,
                "sha256": self.artifact_sha256,
            },
        })
    }
}

/// 诊断摘要（回执用；条数与首条原因，不复制每一条）。
#[derive(Debug, Clone, PartialEq)]
pub struct DiagnosticsSummary {
    /// 带覆盖统计。
    pub band_coverage: BandCoverage,
    /// 缺口带条数。
    pub excluded_bands_count: usize,
    /// 第一条缺口带（人读原因）。
    pub first_excluded_band: Option<ExcludedBand>,
    /// 阈值是否已标定。
    pub thresholds_calibrated: bool,
}

impl DiagnosticsSummary {
    fn of(diagnostics: &Diagnostics) -> Self {
        Self {
            band_coverage: diagnostics.band_coverage,
            excluded_bands_count: diagnostics.excluded_bands.len(),
            first_excluded_band: diagnostics.excluded_bands.first().cloned(),
            thresholds_calibrated: diagnostics.thresholds.calibrated,
        }
    }

    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "band_coverage": {
                "single": self.band_coverage.single,
                "pair": self.band_coverage.pair,
                "gap": self.band_coverage.gap,
                "total": self.band_coverage.total,
            },
            "excluded_bands": {
                "count": self.excluded_bands_count,
                "first": self.first_excluded_band.as_ref().map(|band| serde_json::json!({
                    "channel": band.channel,
                    "f_lo_hz": band.f_lo_hz,
                    "f_hi_hz": band.f_hi_hz,
                    "why": band.why,
                })),
            },
            "thresholds_calibrated": self.thresholds_calibrated,
        })
    }
}

/// 生效的模态 EQ（每 lane 已转成方案段）。
#[derive(Debug, Clone, PartialEq)]
pub struct AppliedModalEq {
    /// 追溯信息。
    pub trace: CalibrationTrace,
    /// lane -> 段（按 DAC 序号）。
    pub lanes: BTreeMap<u16, Vec<PeqSection>>,
    /// 段总数。
    pub bands: usize,
    /// 被排除的延迟通道数（excluded[]，只作追溯）。
    pub excluded_delay_channels: usize,
    /// 诊断摘要（产物没带诊断时为 None）。
    pub diagnostics: Option<DiagnosticsSummary>,
}

impl AppliedModalEq {
    /// 一条 lane 的段。
    pub fn lanes_of(&self, lane: u16) -> &[PeqSection] {
        self.lanes.get(&lane).map(Vec::as_slice).unwrap_or(&[])
    }
}

/// 编译期对校准产物的取舍：用（Applied）/ 不用（Off，带原因）/
/// 产物自相矛盾（Invalid，编译必须失败）。
#[derive(Debug, Clone, PartialEq)]
pub enum CalibrationEq {
    /// 不使用模态 EQ（没有产物 / 读不懂 / include=false / 指纹或采样率不符），附原因。
    Off {
        /// 人读原因（进 notes / reasons / 回执）。
        reason: String,
        /// 产物可读时的追溯信息（没有产物时为 None）。
        trace: Option<CalibrationTrace>,
    },
    /// 使用模态 EQ。
    Applied(Box<AppliedModalEq>),
    /// 产物存在但自相矛盾（如 index 越界）：编译必须失败，不许挑一半用。
    Invalid {
        /// 人读原因。
        reason: String,
        /// 追溯信息。
        trace: Option<CalibrationTrace>,
    },
}

impl CalibrationEq {
    /// 生效的每 lane 段（不使用时为 None）。
    pub fn lanes(&self) -> Option<&BTreeMap<u16, Vec<PeqSection>>> {
        match self {
            Self::Applied(applied) => Some(&applied.lanes),
            _ => None,
        }
    }

    /// 是否使用了模态 EQ。
    pub fn used(&self) -> bool {
        matches!(self, Self::Applied(_))
    }

    /// 编译 notes 里的说明（“用了哪次校准”或“为什么没用”）。
    pub fn note_text(&self) -> String {
        match self {
            Self::Off { reason, .. } => format!("modal EQ is NOT applied: {reason}"),
            Self::Applied(applied) => {
                let lanes: Vec<String> = applied
                    .lanes
                    .iter()
                    .map(|(lane, sections)| format!("motu:{lane}={}", sections.len()))
                    .collect();
                let diagnostics = applied
                    .diagnostics
                    .as_ref()
                    .map(|diagnostics| {
                        format!(
                            "diagnostics: {} gap band(s) (first: {}), thresholds calibrated {}",
                            diagnostics.excluded_bands_count,
                            diagnostics
                                .first_excluded_band
                                .as_ref()
                                .map(|band| format!(
                                    "{} {}..{} Hz {}",
                                    band.channel, band.f_lo_hz, band.f_hi_hz, band.why
                                ))
                                .unwrap_or_else(|| "none".to_string()),
                            diagnostics.thresholds_calibrated
                        )
                    })
                    .unwrap_or_else(|| "no diagnostics block in the artifact".to_string());
                format!(
                    "modal EQ applied from calibration session {} (artifact fingerprint {}, live fingerprint {}, matched {}): {} band(s) on lane(s) [{}]; {} excluded channel(s); {}",
                    applied.trace.session_id,
                    applied.trace.config_fingerprint,
                    applied.trace.live_config_fingerprint,
                    applied
                        .trace
                        .matched
                        .map(|(naming, polarity)| {
                            format!("{} / {}", naming.as_str(), polarity.as_str())
                        })
                        .unwrap_or_else(|| "unknown".to_string()),
                    applied.bands,
                    lanes.join(", "),
                    applied.excluded_delay_channels,
                    diagnostics
                )
            }
            Self::Invalid { reason, .. } => {
                format!("the calibration artifact is inconsistent: {reason}")
            }
        }
    }

    /// 回执/追溯 JSON（apply 响应与 GET 回读共用同一形状）。
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Self::Off { reason, trace } => {
                let mut value = serde_json::json!({ "used": false, "reason": reason });
                if let (Some(object), Some(trace)) = (value.as_object_mut(), trace) {
                    object.insert("trace".to_string(), trace.to_json());
                }
                value
            }
            Self::Invalid { reason, trace } => {
                let mut value =
                    serde_json::json!({ "used": false, "invalid": true, "reason": reason });
                if let (Some(object), Some(trace)) = (value.as_object_mut(), trace) {
                    object.insert("trace".to_string(), trace.to_json());
                }
                value
            }
            Self::Applied(applied) => {
                let mut value = applied.trace.to_json();
                if let Some(object) = value.as_object_mut() {
                    object.insert("used".to_string(), serde_json::json!(true));
                    object.insert("reason".to_string(), serde_json::json!(self.note_text()));
                    object.insert("modal_bands".to_string(), serde_json::json!(applied.bands));
                    object.insert(
                        "lanes".to_string(),
                        serde_json::json!(applied
                            .lanes
                            .iter()
                            .map(|(lane, sections)| serde_json::json!({
                                "index": lane,
                                "channel": format!("{}:{}", super::DEFAULT_SINK_ID, lane),
                                "bands": sections.len(),
                            }))
                            .collect::<Vec<_>>()),
                    );
                    object.insert(
                        "excluded_channels".to_string(),
                        serde_json::json!({ "count": applied.excluded_delay_channels }),
                    );
                    object.insert(
                        "diagnostics".to_string(),
                        applied
                            .diagnostics
                            .as_ref()
                            .map(DiagnosticsSummary::to_json)
                            .unwrap_or(serde_json::Value::Null),
                    );
                }
                value
            }
        }
    }
}
// ---------------------------------------------------------------------------
// 解析 -> 取舍（纯函数；编译与 apply 共用同一份判据）
// ---------------------------------------------------------------------------

/// 把“读到/读不到”的产物解析成编译取舍。
///
/// lanes 是本次编译的 lane 数（= 运行期 DAC 数），runtime_sample_rate 是本次编译的
/// 采样率（未知时传 None，视为“无法核对” -> 不使用模态 EQ）。
pub fn resolve(
    load: &ArtifactLoad,
    model: &Model,
    lanes: u16,
    runtime_sample_rate: Option<u32>,
) -> CalibrationEq {
    match load {
        ArtifactLoad::Missing { path } => CalibrationEq::Off {
            reason: format!(
                "no calibration artifact at {} (no calibration has been applied; nothing is invented)",
                path.display()
            ),
            trace: None,
        },
        ArtifactLoad::Broken { path, problem } => CalibrationEq::Off {
            reason: format!(
                "the calibration artifact at {} is unusable ({}: {}); modal EQ is off",
                path.display(),
                problem.kind,
                problem.message
            ),
            trace: None,
        },
        ArtifactLoad::Loaded(loaded) => resolve_artifact(
            &loaded.artifact,
            Some(loaded.path.as_path()),
            Some(loaded.sha256.clone()),
            model,
            lanes,
            runtime_sample_rate,
        ),
    }
}

/// 读状态目录里的产物并做取舍（编译路径一行调用）。
pub fn resolve_for_compile(
    store: &CalibrationStore,
    model: &Model,
    lanes: u16,
    runtime_sample_rate: Option<u32>,
) -> CalibrationEq {
    resolve(&store.load(), model, lanes, runtime_sample_rate)
}

/// T403b：从内存产物取可用的 `post_fir`。指纹/采样率/lane 数不匹配 -> None（不套旧 FIR）。
///
/// 与模态 EQ 的取舍规则同向：读不到/配置变了/采样率不符时**关闭**，不静默套用旧系数；
/// 区别是 FIR 关闭后编译仍产出合法的 ABI v3 方案（不是报错）。
pub fn resolve_post_fir_artifact(
    artifact: &CalibrationArtifact,
    model: &Model,
    lanes: u16,
    runtime_sample_rate: Option<u32>,
) -> Option<PostFirSection> {
    let section = artifact.fir_lanes.as_ref()?;
    let runtime_sample_rate = runtime_sample_rate?;
    if runtime_sample_rate != artifact.sample_rate {
        return None;
    }
    let matched = live_config_fingerprints(model)
        .iter()
        .any(|candidate| candidate.value == artifact.config_fingerprint);
    if !matched {
        return None;
    }
    if section.entries.len() != usize::from(lanes) {
        return None;
    }
    Some(section.clone())
}

/// T403b：读状态目录里的已安装产物并取可用的 `post_fir`（编译/GET 一行调用）。
pub fn resolve_post_fir_for_compile(
    store: &CalibrationStore,
    model: &Model,
    lanes: u16,
    runtime_sample_rate: Option<u32>,
) -> Option<PostFirSection> {
    let ArtifactLoad::Loaded(loaded) = store.load() else {
        return None;
    };
    resolve_post_fir_artifact(&loaded.artifact, model, lanes, runtime_sample_rate)
}

/// 同 resolve，但产物来自内存（apply 时用：还没落盘的那一份）。
pub fn resolve_artifact(
    artifact: &CalibrationArtifact,
    artifact_path: Option<&Path>,
    artifact_sha256: Option<String>,
    model: &Model,
    lanes: u16,
    runtime_sample_rate: Option<u32>,
) -> CalibrationEq {
    let candidates = live_config_fingerprints(model);
    let trace = CalibrationTrace {
        session_id: artifact.session_id.clone(),
        config_fingerprint: artifact.config_fingerprint.clone(),
        live_config_fingerprint: live_config_fingerprint(model),
        matched: candidates
            .iter()
            .find(|candidate| candidate.value == artifact.config_fingerprint)
            .map(|candidate| (candidate.naming, candidate.polarity)),
        artifact_sample_rate: artifact.sample_rate,
        artifact_path: artifact_path.map(|path| path.display().to_string()),
        artifact_sha256,
    };

    if !artifact.modal_eq.include {
        return CalibrationEq::Off {
            reason: format!(
                "calibration session {} says modal_eq.include = false (delay-only calibration)",
                artifact.session_id
            ),
            trace: Some(trace),
        };
    }
    if trace.matched.is_none() {
        return CalibrationEq::Off {
            reason: format!(
                "the calibration artifact was computed for a different configuration: artifact fingerprint {} vs live fingerprints [{}]; modal EQ is off (a stale EQ is never applied silently)",
                artifact.config_fingerprint,
                candidates
                    .iter()
                    .map(|candidate| format!(
                        "{} ({}, {})",
                        candidate.value,
                        candidate.naming.as_str(),
                        candidate.polarity.as_str()
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            trace: Some(trace),
        };
    }
    let Some(runtime_sample_rate) = runtime_sample_rate else {
        return CalibrationEq::Off {
            reason: format!(
                "the runtime sample rate is unknown, so the calibration artifact ({} Hz) cannot be checked for sample-rate compatibility; modal EQ is off instead of guessing",
                artifact.sample_rate
            ),
            trace: Some(trace),
        };
    };
    if runtime_sample_rate != artifact.sample_rate {
        return CalibrationEq::Off {
            reason: format!(
                "calibration bands were computed at {} Hz but the runtime runs at {} Hz; different-rate biquad coefficients are never applied",
                artifact.sample_rate, runtime_sample_rate
            ),
            trace: Some(trace),
        };
    }
    // 拓扑自检：index 是 DAC 序号，产物自己不可能知道运行期有多少 lane。
    for channel in &artifact.modal_eq.channels {
        if channel.index >= lanes {
            return CalibrationEq::Invalid {
                reason: format!(
                    "calibration artifact references DAC index {} but the runtime has {lanes} lanes (session {}, channel {:?}); the bands would be attached to the wrong lane",
                    channel.index, artifact.session_id, channel.channel
                ),
                trace: Some(trace),
            };
        }
    }
    let mut lanes_map: BTreeMap<u16, Vec<PeqSection>> = BTreeMap::new();
    let mut bands = 0usize;
    for channel in &artifact.modal_eq.channels {
        if channel.bands.is_empty() {
            continue;
        }
        let sections: Vec<PeqSection> = channel
            .bands
            .iter()
            .map(|band| band.peq_section())
            .collect();
        bands += sections.len();
        lanes_map.insert(channel.index, sections);
    }
    CalibrationEq::Applied(Box::new(AppliedModalEq {
        trace,
        lanes: lanes_map,
        bands,
        excluded_delay_channels: artifact.excluded.len(),
        diagnostics: artifact.diagnostics.as_ref().map(DiagnosticsSummary::of),
    }))
}

/// GET 只读回读：产物取舍 + 一条给 reasons 的原因（使用时为 None）。
pub fn readout(
    store: &CalibrationStore,
    model: &Model,
    runtime_sample_rate: Option<u32>,
) -> (serde_json::Value, Option<String>) {
    let outcome = resolve_for_compile(store, model, model.dac_channels, runtime_sample_rate);
    let reason = match &outcome {
        CalibrationEq::Applied(_) => None,
        CalibrationEq::Off { reason, .. } | CalibrationEq::Invalid { reason, .. } => {
            Some(reason.clone())
        }
    };
    (outcome.to_json(), reason)
}

// ---------------------------------------------------------------------------
// 延迟落地计划（先在内存算清楚，再由 apply 一起提交）
// ---------------------------------------------------------------------------

/// 一条被跳过的延迟建议（exceeds_limit = true：算法侧已判定超平台上限）。
#[derive(Debug, Clone, PartialEq)]
pub struct SkippedDelay {
    /// 通道。
    pub channel: String,
    /// 跳过原因。
    pub why: String,
}

/// 一条延迟写入。
#[derive(Debug, Clone, PartialEq)]
pub struct DelayChange {
    /// 通道 id（motu:N）。
    pub channel: String,
    /// DAC 序号。
    pub index: u16,
    /// 写之前的值（ms）。
    pub from_ms: f64,
    /// 写之后的值（ms）。
    pub to_ms: f64,
}

/// 延迟落地计划（只算不写；写由 apply_delay_plan 做）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DelayPlan {
    /// 要写入的延迟（按 DAC 序号排序）。
    pub changes: Vec<DelayChange>,
    /// 明确不写的条目（exceeds_limit）。
    pub skipped: Vec<SkippedDelay>,
}

impl DelayPlan {
    /// 回执 JSON。
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "changes": self.changes.iter().map(|change| serde_json::json!({
                "channel": change.channel,
                "index": change.index,
                "from_ms": change.from_ms,
                "to_ms": change.to_ms,
            })).collect::<Vec<_>>(),
            "skipped": self.skipped.iter().map(|skipped| serde_json::json!({
                "channel": skipped.channel,
                "why": skipped.why,
            })).collect::<Vec<_>>(),
        })
    }
}

/// 把产物里的延迟建议转成对候选 model 的写入计划（**不改 model**）。
///
/// - exceeds_limit = true 的条目**不写**（算法侧已判定超过平台上限），进 skipped 回执；
/// - 通道 id 必须是 motu:<index> 且确实存在于 model：否则报错（不猜、不跳过）；
/// - proposed_delay_ms 超过 daemon 的 MAX_DELAY_MS 时报错（编译会拒，但这里给更清楚的
///   字段路径）。
pub fn plan_delay_writes(
    model: &Model,
    artifact: &CalibrationArtifact,
) -> Result<DelayPlan, ArtifactProblem> {
    let mut plan = DelayPlan::default();
    for (position, channel) in artifact.delay.channels.iter().enumerate() {
        let field = format!("delay.channels[{position}].channel");
        let index = parse_daemon_channel(&channel.channel).ok_or_else(|| {
            ArtifactProblem::new(
                "bad_delay_channel",
                format!(
                    "{field} {:?} is not a {}:<index> daemon channel id; the daemon refuses to guess which lane it means",
                    channel.channel,
                    super::DEFAULT_SINK_ID
                ),
            )
        })?;
        let Some(model_channel) = model
            .channels
            .iter()
            .find(|existing| existing.index == index)
        else {
            return Err(ArtifactProblem::new(
                "unknown_delay_channel",
                format!(
                    "{field} {:?} references DAC index {index}, which is not in the current model ({} lane(s)); nothing was written",
                    channel.channel, model.dac_channels
                ),
            ));
        };
        if channel.exceeds_limit {
            plan.skipped.push(SkippedDelay {
                channel: channel.channel.clone(),
                why: format!(
                    "proposed_delay_ms {} exceeds the platform delay limit; the calibration flagged it as not applicable, so it is not written (nothing is clamped)",
                    channel.proposed_delay_ms
                ),
            });
            continue;
        }
        if !(0.0..=MAX_DELAY_MS).contains(&channel.proposed_delay_ms) {
            return Err(ArtifactProblem::new(
                "bad_delay_value",
                format!(
                    "{field} {:?}: proposed_delay_ms {} is outside 0..={MAX_DELAY_MS} ms",
                    channel.channel, channel.proposed_delay_ms
                ),
            ));
        }
        plan.changes.push(DelayChange {
            channel: model_channel.id.clone(),
            index: model_channel.index,
            from_ms: model_channel.hot.delay_ms,
            to_ms: channel.proposed_delay_ms,
        });
    }
    plan.changes.sort_by_key(|change| change.index);
    plan.skipped
        .sort_by(|left, right| left.channel.cmp(&right.channel));
    Ok(plan)
}

/// 把延迟计划写进候选 model（调用方随后编译/prepare/commit，失败整体回退）。
pub fn apply_delay_plan(model: &mut Model, plan: &DelayPlan) {
    for change in &plan.changes {
        if let Some(channel) = model
            .channels
            .iter_mut()
            .find(|channel| channel.index == change.index)
        {
            channel.hot.delay_ms = change.to_ms;
            channel.hot.source = super::Source::Calibration;
        }
    }
}

/// 解析 motu:<index>（只认 daemon 自己的 sink 前缀；其它写法一律 None）。
fn parse_daemon_channel(id: &str) -> Option<u16> {
    let prefix = format!("{}:", super::DEFAULT_SINK_ID);
    let rest = id.strip_prefix(prefix.as_str())?;
    let index: u16 = rest.parse().ok()?;
    // 只接受规范写法（motu:0，不是 motu:00）。
    if format!("{prefix}{index}") != id {
        return None;
    }
    Some(index)
}

// ---------------------------------------------------------------------------
// 启动日志
// ---------------------------------------------------------------------------

/// 启动时的一行状态（只读；不改任何东西）。
pub fn startup_report(store: &CalibrationStore, model: &Model) -> String {
    match store.load() {
        ArtifactLoad::Missing { path } => format!(
            "calibration modal EQ off: no artifact at {} (an applied calibration will create it)",
            path.display()
        ),
        ArtifactLoad::Broken { path, problem } => format!(
            "calibration modal EQ off: the artifact at {} is unusable ({}: {})",
            path.display(),
            problem.kind,
            problem.message
        ),
        ArtifactLoad::Loaded(loaded) => {
            let candidates = live_config_fingerprints(model);
            let matched = candidates
                .iter()
                .find(|candidate| candidate.value == loaded.artifact.config_fingerprint)
                .map(|candidate| {
                    format!(
                        "{} / {}",
                        candidate.naming.as_str(),
                        candidate.polarity.as_str()
                    )
                });
            format!(
                "calibration artifact loaded: session={} sample_rate={} fingerprint={} ({}), modal bands={}, channels={}",
                loaded.artifact.session_id,
                loaded.artifact.sample_rate,
                loaded.artifact.config_fingerprint,
                match matched {
                    Some(convention) =>
                        format!("matches the current configuration via {convention}"),
                    None => "does NOT match the current configuration; modal EQ will not be used until the configuration or the artifact changes".to_string(),
                },
                loaded.artifact.modal_band_count(),
                loaded.artifact.modal_eq.channels.len()
            )
        }
    }
}

// ---------------------------------------------------------------------------
// 单元测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use serde_json::{json, Value};

    use super::*;
    use crate::model::compile::{compile, CompileConfig};
    use crate::model::{CrossoverMode, Design, FilterType, Model, Source};

    /// 临时目录（Drop 时递归删除）。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "khaen-calibration-{}-{tag}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn store(&self) -> CalibrationStore {
            CalibrationStore::new(self.path())
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 一条模态段（b/a 用精确的二进制小数，f32 转换可逐位比对）。
    const BAND_B: [f64; 3] = [0.5, -0.5, 0.25];
    const BAND_A: [f64; 3] = [1.0, -0.5, 0.25];

    fn modal_entry(channel: &str, index: u16, bands: &[([f64; 3], [f64; 3])]) -> Value {
        json!({
            "channel": channel,
            "index": index,
            "bands": bands.iter().map(|(b, a)| json!({
                "type": "peaking",
                "freq_hz": 63.0,
                "q": 8.0,
                "gain_db": -4.5,
                "b": b,
                "a": a,
            })).collect::<Vec<_>>(),
        })
    }

    fn delay_entry(channel: &str, proposed_ms: f64, exceeds_limit: bool) -> Value {
        json!({
            "channel": channel,
            "arrival_ms": proposed_ms,
            "current_delay_ms": 0.0,
            "proposed_delay_ms": proposed_ms,
            "delta_ms": proposed_ms,
            "exceeds_limit": exceeds_limit,
        })
    }

    /// 权威 schema 的产物 JSON（与算法侧 to_json 同形）。
    fn artifact_json(
        session: &str,
        sample_rate: u32,
        fingerprint: &str,
        delays: Vec<Value>,
        modal: Vec<Value>,
        diagnostics: Value,
    ) -> Vec<u8> {
        json!({
            "schema": SCHEMA,
            "session_id": session,
            "sample_rate": sample_rate,
            "config_fingerprint": fingerprint,
            "delay": { "reference_channel": "motu:0", "channels": delays },
            "modal_eq": { "include": true, "channels": modal },
            "excluded": [{ "channel": "motu:5", "why": "no_arrival_data" }],
            "notes": ["measured with UMIK-1"],
            "diagnostics": diagnostics,
        })
        .to_string()
        .into_bytes()
    }

    fn diagnostic_block() -> Value {
        json!({
            "band_coverage": { "single": 10, "pair": 2, "gap": 2, "total": 14 },
            "thresholds": {
                "band_octaves": 0.5,
                "max_flatness_db": 3.0,
                "max_deviation_db": 1.5,
                "max_phase_error_deg": 20.0,
                "calibrated": false,
            },
            "excluded_bands": [
                { "channel": "motu:0", "f_lo_hz": 20.0, "f_hi_hz": 40.0, "why": "gap" },
                { "channel": "motu:1", "f_lo_hz": 400.0, "f_hi_hz": 500.0, "why": "gap" },
            ],
        })
    }

    fn design_iir_lpf(lpf_hz: f64) -> Design {
        Design {
            hpf_hz: 0.0,
            hpf_type: FilterType::Lr4,
            lpf_hz,
            lpf_type: FilterType::Lr4,
            taps: None,
            mode: CrossoverMode::Iir,
            source: Source::Manual,
            dc_blocker_enabled: false,
            dc_blocker_hz: None,
            auto_invert_disabled: false,
            iir_coeffs_rev: Design::CURRENT_IIR_COEFFS_REV,
        }
    }

    fn model_with_lpf(lanes: u16) -> Model {
        let mut model = Model::empty(lanes);
        model.channels[0].design = Some(design_iir_lpf(80.0));
        model
    }

    fn config(model: &Model, calibration: Option<CalibrationEq>) -> CompileConfig {
        CompileConfig {
            block_frames: 128,
            sample_rate: 48_000,
            input_channels: model.dac_channels.max(1),
            dac_channels: model.dac_channels,
            streams: Vec::new(),
            calibration,
            post_fir: None,
            total_latency_budget_ms: model.total_latency_budget_ms,
        }
    }

    fn write_artifact(store: &CalibrationStore, bytes: &[u8]) -> ArtifactLoad {
        let mut pending = store.stage(bytes).expect("stage");
        pending.install().expect("install");
        store.load()
    }

    /// 从编译结果里取每 lane 的 PEQ 段。
    fn lane_peq(compiled: &crate::model::Compiled) -> Vec<Vec<PeqSection>> {
        let plan = khaen_core::plan::Plan::decode(&compiled.bytes).expect("decode");
        let mut lanes: Vec<Vec<PeqSection>> = Vec::new();
        for entry in &plan.protection.as_ref().expect("protection").entries {
            lanes.resize(usize::from(entry.lane) + 1, Vec::new());
            lanes[usize::from(entry.lane)] = entry.peq.clone();
        }
        lanes
    }

    #[test]
    fn missing_artifact_keeps_the_compiled_plan_byte_identical() {
        let dir = TempDir::new("missing");
        let store = dir.store();
        let model = model_with_lpf(2);
        let load = store.load();
        assert!(matches!(load, ArtifactLoad::Missing { .. }), "{load:?}");
        let outcome = resolve_for_compile(&store, &model, 2, Some(48_000));
        let reason = match &outcome {
            CalibrationEq::Off { reason, .. } => reason.clone(),
            other => panic!("missing artifact must be Off, got {other:?}"),
        };
        assert!(
            reason.contains("no calibration artifact"),
            "reason must explain the missing artifact: {reason}"
        );
        // 没有产物时：段数与字节都必须与“完全没有校准层”的编译一致。
        let baseline = compile(&model, &config(&model, None)).expect("baseline compile");
        let with_off =
            compile(&model, &config(&model, Some(outcome))).expect("compile with Off outcome");
        assert_eq!(
            with_off.peq_sections, baseline.peq_sections,
            "no artifact -> PEQ section count must not change"
        );
        assert_eq!(
            with_off.bytes, baseline.bytes,
            "no artifact -> plan bytes identical"
        );
        assert!(
            with_off
                .notes
                .iter()
                .any(|note| note.field == "calibration.modal_eq"
                    && note.message.contains("NOT applied")),
            "the compile notes must explain why modal EQ was not used: {:?}",
            with_off.notes
        );
    }

    #[test]
    fn one_modal_band_adds_one_section_with_the_artifact_coefficients() {
        let dir = TempDir::new("one-band");
        let store = dir.store();
        let model = model_with_lpf(2);
        let fingerprint = live_config_fingerprint(&model);
        let bytes = artifact_json(
            "cal-session-one-band",
            48_000,
            &fingerprint,
            vec![delay_entry("motu:0", 4.33, false)],
            vec![modal_entry("SUB1", 0, &[(BAND_B, BAND_A)])],
            Value::Null,
        );
        let load = write_artifact(&store, &bytes);
        let outcome = resolve(&load, &model, 2, Some(48_000));
        assert!(
            outcome.used(),
            "expected modal EQ to be applied: {outcome:?}"
        );

        let baseline = compile(&model, &config(&model, None)).expect("baseline");
        let compiled =
            compile(&model, &config(&model, Some(outcome))).expect("compile with modal EQ");
        let baseline_lanes = lane_peq(&baseline);
        let lanes = lane_peq(&compiled);
        assert_eq!(
            lanes[0].len(),
            baseline_lanes[0].len() + 1,
            "one modal band must add exactly one section"
        );
        // 这条 lane 只有 LPF：模态段插在 LPF 之前（文档顺序 HPF -> 校准 PEQ -> LPF）。
        let added = lanes[0][0];
        assert_eq!(added.b0, BAND_B[0] as f32);
        assert_eq!(added.b1, BAND_B[1] as f32);
        assert_eq!(added.b2, BAND_B[2] as f32);
        assert_eq!(added.a1, BAND_A[1] as f32);
        assert_eq!(added.a2, BAND_A[2] as f32);
        // 既有分频段原样保留（模态段只插入，不改前面的系数）。
        for (position, section) in baseline_lanes[0].iter().enumerate() {
            assert_eq!(lanes[0][position + 1], *section);
        }
        // 另一条 lane 没有条目 -> 段数不变。
        assert_eq!(lanes[1].len(), baseline_lanes[1].len());
        // 空 lanes 之外：段总数也 +1。
        assert_eq!(compiled.peq_sections, baseline.peq_sections + 1);
        // 追溯：notes 里能看出用了哪次校准与指纹。
        assert!(
            compiled
                .notes
                .iter()
                .any(|note| note.field == "calibration.modal_eq"
                    && note.message.contains("cal-session-one-band")
                    && note.message.contains(&fingerprint)),
            "compile notes must trace the session and fingerprint: {:?}",
            compiled.notes
        );
    }

    #[test]
    fn modal_bands_join_on_dac_index_and_ignore_the_human_channel_name() {
        let dir = TempDir::new("join-key");
        let store = dir.store();
        let model = model_with_lpf(2);
        let fingerprint = live_config_fingerprint(&model);
        // channel 故意写成 motu:1（人读名/错名字），index 仍是 0：必须挂到 lane 0。
        let bytes = artifact_json(
            "cal-session-join",
            48_000,
            &fingerprint,
            Vec::new(),
            vec![modal_entry("motu:1", 0, &[(BAND_B, BAND_A)])],
            Value::Null,
        );
        let load = write_artifact(&store, &bytes);
        let outcome = resolve(&load, &model, 2, Some(48_000));
        assert!(outcome.used(), "{outcome:?}");
        let compiled = compile(&model, &config(&model, Some(outcome))).expect("compile");
        let baseline = compile(&model, &config(&model, None)).expect("baseline");
        let lanes = lane_peq(&compiled);
        let baseline_lanes = lane_peq(&baseline);
        assert_eq!(lanes[0].len(), baseline_lanes[0].len() + 1);
        assert_eq!(lanes[1].len(), baseline_lanes[1].len());
    }

    #[test]
    fn fingerprint_mismatch_suppresses_modal_eq_and_explains_why() {
        let dir = TempDir::new("fingerprint");
        let store = dir.store();
        let model = model_with_lpf(2);
        let stale = "fnv1a64:0000000000000000";
        let bytes = artifact_json(
            "cal-session-stale",
            48_000,
            stale,
            vec![delay_entry("motu:0", 4.33, false)],
            vec![modal_entry("SUB1", 0, &[(BAND_B, BAND_A)])],
            Value::Null,
        );
        let load = write_artifact(&store, &bytes);
        let outcome = resolve(&load, &model, 2, Some(48_000));
        match &outcome {
            CalibrationEq::Off { reason, trace } => {
                assert!(reason.contains(stale), "{reason}");
                assert!(
                    reason.contains("live fingerprints"),
                    "reason must show the live fingerprint: {reason}"
                );
                let trace = trace.as_ref().expect("trace");
                assert!(trace
                    .live_config_fingerprint
                    .starts_with(FINGERPRINT_PREFIX));
                assert!(trace.matched.is_none());
            }
            other => panic!("stale fingerprint must be Off, got {other:?}"),
        }
        let baseline = compile(&model, &config(&model, None)).expect("baseline");
        let compiled = compile(&model, &config(&model, Some(outcome))).expect("compile");
        assert_eq!(
            compiled.peq_sections, baseline.peq_sections,
            "a stale artifact must not change the plan"
        );
        assert_eq!(compiled.bytes, baseline.bytes);
        // 回执 JSON 也要能看出“没用 + 为什么”。
        let json = compiled
            .notes
            .iter()
            .find(|note| note.field == "calibration.modal_eq")
            .map(|note| note.message.clone())
            .expect("note");
        assert!(json.contains("NOT applied"), "{json}");
    }

    #[test]
    fn sample_rate_mismatch_suppresses_modal_eq_and_names_both_rates() {
        let dir = TempDir::new("sample-rate");
        let store = dir.store();
        let model = model_with_lpf(2);
        let fingerprint = live_config_fingerprint(&model);
        let bytes = artifact_json(
            "cal-session-96k",
            96_000,
            &fingerprint,
            Vec::new(),
            vec![modal_entry("SUB1", 0, &[(BAND_B, BAND_A)])],
            Value::Null,
        );
        let load = write_artifact(&store, &bytes);
        let outcome = resolve(&load, &model, 2, Some(48_000));
        match &outcome {
            CalibrationEq::Off { reason, .. } => {
                assert!(reason.contains("96000"), "{reason}");
                assert!(reason.contains("48000"), "{reason}");
            }
            other => panic!("sample-rate mismatch must be Off, got {other:?}"),
        }
        let baseline = compile(&model, &config(&model, None)).expect("baseline");
        let compiled = compile(&model, &config(&model, Some(outcome))).expect("compile");
        assert_eq!(compiled.bytes, baseline.bytes);
    }

    #[test]
    fn index_outside_the_lane_count_is_a_compile_error() {
        let dir = TempDir::new("index-range");
        let store = dir.store();
        let model = model_with_lpf(2);
        let fingerprint = live_config_fingerprint(&model);
        let bytes = artifact_json(
            "cal-session-bad-index",
            48_000,
            &fingerprint,
            Vec::new(),
            vec![modal_entry("SUB1", 5, &[(BAND_B, BAND_A)])],
            Value::Null,
        );
        let load = write_artifact(&store, &bytes);
        let outcome = resolve(&load, &model, 2, Some(48_000));
        assert!(
            matches!(outcome, CalibrationEq::Invalid { .. }),
            "{outcome:?}"
        );
        let reason = match &outcome {
            CalibrationEq::Invalid { reason, .. } => reason.clone(),
            _ => unreachable!(),
        };
        assert!(reason.contains("DAC index 5"), "{reason}");
        assert!(reason.contains("2 lanes"), "{reason}");
        let error = compile(&model, &config(&model, Some(outcome))).expect_err("must fail");
        assert_eq!(error.code, "invalid_calibration");
        assert!(error.message.contains("DAC index 5"), "{error}");
        assert_eq!(
            error.field.as_deref(),
            Some("calibration.modal_eq"),
            "the error must point at the calibration field"
        );
    }

    #[test]
    fn diagnostics_are_kept_for_traceability() {
        let dir = TempDir::new("diagnostics");
        let store = dir.store();
        let model = model_with_lpf(2);
        let fingerprint = live_config_fingerprint(&model);
        let bytes = artifact_json(
            "cal-session-diag",
            48_000,
            &fingerprint,
            Vec::new(),
            vec![modal_entry("SUB1", 0, &[(BAND_B, BAND_A)])],
            diagnostic_block(),
        );
        let load = write_artifact(&store, &bytes);
        let outcome = resolve(&load, &model, 2, Some(48_000));
        let json = outcome.to_json();
        assert_eq!(json["used"], json!(true), "{json}");
        assert_eq!(
            json["diagnostics"]["excluded_bands"]["count"],
            json!(2),
            "{json}"
        );
        assert_eq!(
            json["diagnostics"]["excluded_bands"]["first"]["why"],
            json!("gap"),
            "{json}"
        );
        assert_eq!(
            json["diagnostics"]["thresholds_calibrated"],
            json!(false),
            "{json}"
        );
        assert_eq!(json["excluded_channels"]["count"], json!(1), "{json}");
        let note = outcome.note_text();
        assert!(note.contains("2 gap band(s)"), "{note}");
        assert!(note.contains("thresholds calibrated false"), "{note}");
    }

    #[test]
    fn delay_plan_writes_only_applicable_entries_and_rejects_unknown_channels() {
        let model = model_with_lpf(2);
        let bytes = artifact_json(
            "cal-session-delay",
            48_000,
            &live_config_fingerprint(&model),
            vec![
                delay_entry("motu:0", 4.33, false),
                delay_entry("motu:1", 60.0, true),
            ],
            Vec::new(),
            Value::Null,
        );
        let artifact = CalibrationArtifact::parse(&bytes).expect("parse");
        let plan = plan_delay_writes(&model, &artifact).expect("plan");
        assert_eq!(plan.changes.len(), 1);
        assert_eq!(plan.changes[0].channel, "motu:0");
        assert!((plan.changes[0].to_ms - 4.33).abs() < 1e-9);
        assert_eq!(plan.skipped.len(), 1);
        assert_eq!(plan.skipped[0].channel, "motu:1");
        // 越界通道：报错，不静默跳过。
        let bad = artifact_json(
            "cal-session-delay",
            48_000,
            "fnv1a64:abc",
            vec![delay_entry("motu:9", 1.0, false)],
            Vec::new(),
            Value::Null,
        );
        let artifact = CalibrationArtifact::parse(&bad).expect("parse");
        let error = plan_delay_writes(&model, &artifact).expect_err("unknown channel");
        assert_eq!(error.kind, "unknown_delay_channel");
        // 非 daemon 写法的通道 id：报错（不猜）。
        let bad = artifact_json(
            "cal-session-delay",
            48_000,
            "fnv1a64:abc",
            vec![delay_entry("SUB1", 1.0, false)],
            Vec::new(),
            Value::Null,
        );
        let artifact = CalibrationArtifact::parse(&bad).expect("parse");
        let error = plan_delay_writes(&model, &artifact).expect_err("bad channel id");
        assert_eq!(error.kind, "bad_delay_channel");
    }

    #[test]
    fn artifact_parse_rejects_inconsistent_bands() {
        let model = model_with_lpf(2);
        let fingerprint = live_config_fingerprint(&model);
        // 重复 index
        let bytes = artifact_json(
            "cal-dup",
            48_000,
            &fingerprint,
            Vec::new(),
            vec![
                modal_entry("SUB1", 0, &[(BAND_B, BAND_A)]),
                modal_entry("SUB2", 0, &[(BAND_B, BAND_A)]),
            ],
            Value::Null,
        );
        let error = CalibrationArtifact::parse(&bytes).expect_err("duplicate index");
        assert_eq!(error.kind, "duplicate_modal_index");
        // a0 未归一化
        let bytes = artifact_json(
            "cal-a0",
            48_000,
            &fingerprint,
            Vec::new(),
            vec![modal_entry(
                "SUB1",
                0,
                &[([0.5, -0.5, 0.25], [1.5, -0.5, 0.25])],
            )],
            Value::Null,
        );
        let error = CalibrationArtifact::parse(&bytes).expect_err("a0");
        assert_eq!(error.kind, "bad_modal_band");
        // 坏 JSON 不返回 Err：读文件层把它当 Broken（= 没有模态 EQ）。
        let dir = TempDir::new("broken");
        let store = dir.store();
        let mut pending = store.stage(b"{not json").expect("stage");
        pending.install().expect("install");
        let outcome = resolve_for_compile(&store, &model, 2, Some(48_000));
        match outcome {
            CalibrationEq::Off { reason, .. } => {
                assert!(reason.contains("unusable"), "{reason}");
                assert!(reason.contains("invalid_json"), "{reason}");
            }
            other => panic!("broken artifact must be Off, got {other:?}"),
        }
    }

    #[test]
    fn pending_artifact_leaves_no_temp_file_behind() {
        let dir = TempDir::new("pending");
        let store = dir.store();
        let path = store.path();
        {
            let _pending = store.stage(b"{}").expect("stage");
            assert!(!path.exists(), "staged artifact must not be visible yet");
        }
        assert!(!path.exists());
        let leftovers: Vec<_> = std::fs::read_dir(store.dir())
            .expect("dir")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            leftovers.iter().all(|name| !name.contains(".tmp")),
            "no temporary file may survive a dropped pending artifact: {leftovers:?}"
        );
        let mut pending = store.stage(b"{}").expect("stage");
        pending.install().expect("install");
        assert!(
            path.exists(),
            "installed artifact must be at the canonical path"
        );
    }

    #[test]
    fn per_lane_peq_limit_is_an_error_and_nothing_is_truncated() {
        let model = model_with_lpf(2);
        let limit = khaen_core::plan::MAX_SECTION_ENTRIES;
        // lane 0 已经有 IIR LPF 段；再塞满 modal 段让总和超上限（= 引擎/ABI 的每 lane 上限）。
        let section = PeqSection {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
        };
        let mut lanes: BTreeMap<u16, Vec<PeqSection>> = BTreeMap::new();
        lanes.insert(0, vec![section; limit]);
        let outcome = CalibrationEq::Applied(Box::new(AppliedModalEq {
            trace: CalibrationTrace {
                session_id: "cal-session-limit".to_string(),
                config_fingerprint: "fnv1a64:0000000000000000".to_string(),
                live_config_fingerprint: "fnv1a64:0000000000000000".to_string(),
                matched: None,
                artifact_sample_rate: 48_000,
                artifact_path: None,
                artifact_sha256: None,
            },
            lanes,
            bands: limit,
            excluded_delay_channels: 0,
            diagnostics: None,
        }));
        let error = compile(&model, &config(&model, Some(outcome))).expect_err("must fail");
        assert_eq!(error.code, "invalid_calibration", "{error}");
        assert!(
            error.message.contains("not truncated"),
            "the error must say nothing was truncated: {error}"
        );
        assert!(
            error.message.contains(&limit.to_string()),
            "the error must name the engine limit {limit}: {error}"
        );
        assert_eq!(error.field.as_deref(), Some("channels[motu:0].peq"));
    }

    #[test]
    fn fingerprint_is_stable_and_reacts_to_config_changes() {
        let model = model_with_lpf(2);
        let first = live_config_fingerprint(&model);
        assert!(first.starts_with("fnv1a64:"), "{first}");
        assert_eq!(first, live_config_fingerprint(&model.clone()));
        let mut changed = model.clone();
        changed.channels[0].design = Some(design_iir_lpf(100.0));
        assert_ne!(
            first,
            live_config_fingerprint(&changed),
            "changing the crossover must change the fingerprint"
        );
    }

    fn fir_artifact_json(model: &Model, latency: u32, coeffs: [Vec<f64>; 2]) -> Vec<u8> {
        let fingerprint = live_config_fingerprint(model);
        let mut value: Value = serde_json::from_slice(&artifact_json(
            "cal-fir",
            48_000,
            &fingerprint,
            vec![],
            vec![],
            Value::Null,
        ))
        .expect("artifact json");
        let entries: Vec<Value> = coeffs
            .iter()
            .enumerate()
            .map(|(lane, taps)| {
                let f32_coeffs: Vec<f32> = taps.iter().map(|value| *value as f32).collect();
                json!({
                    "lane": lane,
                    "phase_family": 0,
                    "coeffs": taps,
                    "coeff_sha256": fir_coeffs_sha256(&f32_coeffs),
                })
            })
            .collect();
        value["fir_lanes"] = json!({
            "schema": FIR_LANES_SCHEMA,
            "latency_samples": latency,
            "entries": entries,
        });
        serde_json::to_vec(&value).expect("encode")
    }

    #[test]
    fn fir_lanes_field_is_optional_and_parses_into_a_verified_post_fir_section() {
        let model = model_with_lpf(2);
        let plain = artifact_json(
            "cal-plain",
            48_000,
            &live_config_fingerprint(&model),
            vec![],
            vec![],
            Value::Null,
        );
        let parsed = CalibrationArtifact::parse(&plain).expect("old artifact parses");
        assert!(
            parsed.fir_lanes.is_none(),
            "old artifacts must not invent FIR lanes"
        );
        let mut lane0 = vec![0.0f64; 9];
        lane0[8] = 1.0;
        let mut lane1 = vec![0.0f64; 10];
        lane1[0] = 0.25;
        lane1[8] = 0.5;
        lane1[9] = 0.125;
        let bytes = fir_artifact_json(&model, 8, [lane0, lane1]);
        let artifact = CalibrationArtifact::parse(&bytes).expect("fir artifact parses");
        let section = artifact.fir_lanes.clone().expect("fir_lanes");
        assert_eq!(section.lanes, 2);
        assert_eq!(section.latency_samples, 8);
        assert_eq!(section.entries.len(), 2);
        assert_eq!(section.entries[0].lane, 0);
        assert_eq!(section.entries[0].coeffs[8], 1.0);
        assert_eq!(section.entries[1].coeffs[8], 0.5);
        assert_eq!(section.entries[1].phase_family, 0);
        let resolved = resolve_post_fir_artifact(&artifact, &model, 2, Some(48_000))
            .expect("matching config resolves the FIR section");
        assert_eq!(resolved, section);
        assert!(
            resolve_post_fir_artifact(&artifact, &model, 2, Some(96_000)).is_none(),
            "sample-rate mismatch must turn FIR off"
        );
        assert!(
            resolve_post_fir_artifact(&artifact, &model, 3, Some(48_000)).is_none(),
            "lane-count mismatch must turn FIR off"
        );
        let mut changed = model.clone();
        changed.channels[0].design = Some(design_iir_lpf(100.0));
        assert!(
            resolve_post_fir_artifact(&artifact, &changed, 2, Some(48_000)).is_none(),
            "a stale fingerprint must turn FIR off"
        );
        let dir = TempDir::new("fir-resolve");
        let store = dir.store();
        let mut pending = store.stage(&bytes).expect("stage");
        pending.install().expect("install");
        assert_eq!(
            resolve_post_fir_for_compile(&store, &model, 2, Some(48_000)),
            Some(section)
        );
    }

    #[test]
    fn fir_lanes_rejects_bad_shape_sha_and_early_peaks() {
        let model = model_with_lpf(2);
        let mut lane0 = vec![0.0f64; 9];
        lane0[8] = 1.0;
        let good = fir_artifact_json(&model, 8, [lane0.clone(), lane0]);
        let base: Value = serde_json::from_slice(&good).expect("good artifact json");

        let mut dup = base.clone();
        dup["fir_lanes"]["entries"][1]["lane"] = json!(0);
        let error = CalibrationArtifact::parse(&serde_json::to_vec(&dup).unwrap())
            .expect_err("duplicate lane must fail");
        assert_eq!(error.kind, "bad_fir_lanes");
        assert!(error.message.contains("more than one"), "{}", error.message);

        let mut bad_sha = base.clone();
        bad_sha["fir_lanes"]["entries"][0]["coeff_sha256"] = json!("00");
        let error = CalibrationArtifact::parse(&serde_json::to_vec(&bad_sha).unwrap())
            .expect_err("wrong coeff sha256 must fail");
        assert_eq!(error.kind, "bad_fir_lanes");
        assert!(error.message.contains("coeff_sha256"), "{}", error.message);

        let mut early = base.clone();
        early["fir_lanes"]["latency_samples"] = json!(9);
        let error = CalibrationArtifact::parse(&serde_json::to_vec(&early).unwrap())
            .expect_err("peak before declared D must fail");
        assert_eq!(error.kind, "bad_fir_lanes");
        assert!(error.message.contains("peaks at 8"), "{}", error.message);

        let mut phase = base.clone();
        phase["fir_lanes"]["entries"][0]["phase_family"] = json!(4);
        assert!(
            CalibrationArtifact::parse(&serde_json::to_vec(&phase).unwrap()).is_err(),
            "phase_family above 3 must fail"
        );

        let mut too_many = base.clone();
        too_many["fir_lanes"]["entries"][0]["coeffs"] = json!(vec![0.0f64; 4097]);
        let error = CalibrationArtifact::parse(&serde_json::to_vec(&too_many).unwrap())
            .expect_err("4097 taps must fail");
        assert_eq!(error.kind, "bad_fir_lanes");
        assert!(error.message.contains("4097"), "{}", error.message);

        let mut wrong_schema = base.clone();
        wrong_schema["fir_lanes"]["schema"] = json!("khaen-fir-lanes/v9");
        assert!(
            CalibrationArtifact::parse(&serde_json::to_vec(&wrong_schema).unwrap()).is_err(),
            "unknown fir_lanes schema must fail"
        );
    }
}
