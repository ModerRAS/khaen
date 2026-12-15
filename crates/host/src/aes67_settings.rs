//! AES67 输入设置文件（控制面写入，rt-host 启动时读取）。
//!
//! 一个 JSON 文件描述完整的多流 AES67 输入：第一路是主流，其余是 additional streams。
//! 这是应用设置（daemon Web UI）与数据面（rt-host 启动配置）之间的唯一持久化格式；
//! 运行期热重配多流尚未实现，改文件后需要重启 rt-host。
//!
//! 文件格式（schema 固定，未知字段 fail-closed）：
//!
//! {
//!   "schema": "khaen-aes67-input/v1",
//!   "streams": [
//!     {"group":"239.69.16.150","port":5004,"payload_type":96,"channels":8,
//!      "map":[0,1,2,3,4,5,6,7]},
//!     {"group":"239.69.16.151","port":5004,"payload_type":96,"channels":8,
//!      "map":[8,9,10,11,12,13,14,15],"jitter_frames":192,"name":"NSP height"}
//!   ]
//! }
//!
//! 设计边界：
//! - 文件只描述输入流；采样率/块长/输入总线宽度来自 rt-host 启动参数，不在文件里重复；
//! - "map" 是 RTP 声道 -> 输入总线槽位（0 起始）；槽位必须 < 输入宽度；
//! - 流可以写到相同槽位（总线按样本相加），但 "group:port" 端点必须唯一；
//! - "name" 只是 UI/诊断标签，不参与音频路径；不会从 SDP 猜值。

use std::fmt;
use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};

use crate::aes67_bus::MAX_BUS_STREAMS;
use crate::aes67_input::Aes67InputConfig;

/// 设置文件的 schema（版本化；不兼容变更必须换字符串）。
pub const SCHEMA: &str = "khaen-aes67-input/v1";
/// rt-host 读取设置文件的路径环境变量。
pub const FILE_ENV: &str = "KHAEN_AES67_INPUT_FILE";
/// 生产默认路径（daemon 的 state dir；systemd StateDirectory=khaen）。
pub const DEFAULT_FILE: &str = "/var/lib/khaen/aes67-input.json";
/// 设置文件上限（防御误指大文件；正常文件 < 4 KiB）。
pub const MAX_FILE_BYTES: u64 = 64 * 1024;
/// 单路 name 的字符上限（UI 标签；非协议字段）。
pub const MAX_NAME_CHARS: usize = 64;
/// 文件里最多几路流（含主流；与输入总线上限一致）。
pub const MAX_STREAMS: usize = MAX_BUS_STREAMS;

/// 设置文件解析/校验错误（稳定文案由调用方原样展示）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsError {
    message: String,
}

impl SettingsError {
    /// 构造失败原因。
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// 人读原因。
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for SettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SettingsError {}

/// 设置文件里的一路流。
///
/// `f64` 的 `latency_ms` 让本类型不能再 `Eq`：只能 `PartialEq`。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamEntry {
    /// 组播组或单播本端地址（IPv4 字符串）。
    pub group: String,
    /// RTP 端口（通常 5004）。
    pub port: u16,
    /// RTP 动态 payload type（96..=127）。
    pub payload_type: u8,
    /// RTP 声道数（AES67 每流 1..=8）。
    pub channels: usize,
    /// RTP 声道 i -> 输入总线槽位（长度必须等于 channels）。
    ///
    /// `None` = **自动**：每条流从全局槽位 0 开始按流顺序拼接（流[0] 2ch → 0,1；
    /// 流[1] 8ch → 2..9）。`Some` = 显式全局槽位（独占校验、冲突报错）。
    /// **要么全部写、要么全部不写**，混用拒绝（详见 `InputSettings::resolve_maps`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub map: Option<Vec<u16>>,
    /// 抖动环预填帧数；缺省 = rt-host 的 KHAEN_JITTER_FRAMES。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jitter_frames: Option<usize>,
    /// 缓冲模式：`fixed`（默认，每路自锚）或 `adaptive`（控制器按漂移调整）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// 手调目标缓冲延迟（毫秒，1.0–50.0）；缺省 = `jitter_frames` 或 KHAEN_JITTER_FRAMES。
    ///
    /// 与 `jitter_frames` 同时给时以本字段为准（毫秒更接近界面语义）；越界**拒绝**，不静默 clamp。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<f64>,
    /// 期望的 RTP SSRC（可选）。
    ///
    /// 只在**同一组播组+端口承载多路流**时才必须给：一个组播组+端口在内核层无法区分两台
    /// 发送端，只能按 RTP SSRC 分流。不填 = 不校验 SSRC（单流/独立组播组的常规情况）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssrc: Option<u32>,
    /// UI/诊断标签（可选；不参与音频路径）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// 完整设置文件。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputSettings {
    /// 固定 schema。
    pub schema: String,
    /// 流列表；第一路是主流，至少 1 路。
    pub streams: Vec<StreamEntry>,
}

/// 解析后的运行时输入流（交给 RuntimeConfig）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeInputs {
    /// 主流（streams[0]）。
    pub primary: Aes67InputConfig,
    /// 额外流（streams[1..]）。
    pub additional: Vec<Aes67InputConfig>,
}

/// 报错时用来点名一条流：有 `name` 用它，否则用 `group:port`（都能让用户对上是谁）。
fn stream_tag(stream: &StreamEntry) -> String {
    match stream.name.as_deref() {
        Some(name) => format!("{name} {}:{}", stream.group, stream.port),
        None => format!("{}:{}", stream.group, stream.port),
    }
}

impl InputSettings {
    /// 解析并做结构校验（schema/字段/数量；不做运行时宽度校验，后者需要启动参数）。
    pub fn from_json(text: &str) -> Result<Self, SettingsError> {
        let settings: Self = serde_json::from_str(text)
            .map_err(|error| SettingsError::new(format!("settings JSON is not valid: {error}")))?;
        settings.validate_structure()?;
        Ok(settings)
    }

    /// 从流列表构造（调用方已解析/校验过每个字段；仍跑结构校验）。
    pub fn new(streams: Vec<StreamEntry>) -> Result<Self, SettingsError> {
        let settings = Self {
            schema: SCHEMA.to_string(),
            streams,
        };
        settings.validate_structure()?;
        Ok(settings)
    }

    /// 结构校验：schema、流数、name/端点唯一性。
    pub fn validate_structure(&self) -> Result<(), SettingsError> {
        if self.schema != SCHEMA {
            return Err(SettingsError::new(format!(
                "settings schema is {:?}, expected {:?}",
                self.schema, SCHEMA
            )));
        }
        if self.streams.is_empty() {
            return Err(SettingsError::new(
                "settings must contain at least one stream",
            ));
        }
        if self.streams.len() > MAX_STREAMS {
            return Err(SettingsError::new(format!(
                "settings has {} streams, limit {MAX_STREAMS}",
                self.streams.len()
            )));
        }
        // 混用自动/显式槽位是歧义配置：显式流排开的槽位可能正好压在自动流要拼的位置上，
        // 谁优先都说不清。fail-closed，不猜。
        self.check_map_assignment_uniform()?;
        let mut endpoints: std::collections::BTreeMap<(Ipv4Addr, u16), usize> =
            std::collections::BTreeMap::new();
        // 同组同端口上「两个流声明了同一个 SSRC」：分流实现按 SSRC 匹配，两条流都会收下
        // 同一台发送端的包（重复一路音频），而另一路永远收不到东西。用户看不出少了哪路，
        // 所以这里和「缺 ssrc」一样 fail-closed。
        let mut ssrc_owners: std::collections::BTreeMap<(Ipv4Addr, u16, u32), usize> =
            std::collections::BTreeMap::new();
        for (index, stream) in self.streams.iter().enumerate() {
            let group: Ipv4Addr = stream.group.parse().map_err(|_| {
                SettingsError::new(format!(
                    "streams[{index}].group must be an IPv4 address string"
                ))
            })?;
            if group.is_unspecified() {
                return Err(SettingsError::new(format!(
                    "streams[{index}].group must be a concrete IPv4 address, not 0.0.0.0"
                )));
            }
            if stream.port == 0 {
                return Err(SettingsError::new(format!(
                    "streams[{index}].port must be 1..=65535"
                )));
            }
            if !(96..=127).contains(&stream.payload_type) {
                return Err(SettingsError::new(format!(
                    "streams[{index}].payload_type must be in 96..=127"
                )));
            }
            if stream.channels == 0 {
                return Err(SettingsError::new(format!(
                    "streams[{index}].channels must be a positive integer"
                )));
            }
            if let Some(map) = &stream.map {
                if map.len() != stream.channels {
                    return Err(SettingsError::new(format!(
                        "streams[{index}].map has {} entries but channels is {}",
                        map.len(),
                        stream.channels
                    )));
                }
            }
            if let Some(name) = &stream.name {
                validate_name(index, name)?;
            }
            // 同一组播组+端口承载多路流：内核无法区分两台发送端，只能按 RTP SSRC 分流。
            // 因此**共享一个 group+port 的每条流都必须显式给 ssrc**，否则拒绝（不猜、不 last-wins）。
            if let Some(first) = endpoints.get(&(group, stream.port)) {
                if stream.ssrc.is_none() || self.streams[*first].ssrc.is_none() {
                    return Err(SettingsError::new(format!(
                        "streams[{first}] and streams[{index}] share {}:{}; sharing one multicast group+port needs an explicit ssrc on every stream that shares it",
                        stream.group, stream.port
                    )));
                }
            } else {
                endpoints.insert((group, stream.port), index);
            }
            // 两条流在同一 group+port 上声明**同一个** SSRC：分流按 SSRC 匹配，两条流都会收下
            // 同一台发送端的包（同一路音频出现两次），而另一台发送端永远进不来。和「缺 ssrc」
            // 一样是数据结构上就分不开的配置，fail-closed。
            if let Some(ssrc) = stream.ssrc {
                if let Some(previous) = ssrc_owners.insert((group, stream.port, ssrc), index) {
                    return Err(SettingsError::new(format!(
                        "streams[{previous}] and streams[{index}] share {}:{} and both declare ssrc {ssrc} (0x{ssrc:08X}); streams that share one multicast group+port need distinct ssrc values",
                        stream.group, stream.port
                    )));
                }
            }
        }
        Ok(())
    }

    /// 自动/显式槽位**必须整体一致**：混用是歧义配置（显式流排开的槽位可能正好压在
    /// 自动流要拼的位置上，谁优先都说不清）。fail-closed，不猜。
    ///
    /// 文案带数字：写出「几条流写了 map / 一共几条 / 是哪几条」，用户才知道该改哪一条。
    fn check_map_assignment_uniform(&self) -> Result<(), SettingsError> {
        let explicit: Vec<usize> = self
            .streams
            .iter()
            .enumerate()
            .filter(|(_, stream)| stream.map.is_some())
            .map(|(index, _)| index)
            .collect();
        let total = self.streams.len();
        if explicit.is_empty() || explicit.len() == total {
            return Ok(());
        }
        let listed = explicit
            .iter()
            .map(|index| format!("streams[{index}]"))
            .collect::<Vec<_>>()
            .join(", ");
        Err(SettingsError::new(format!(
            "only {} of {total} streams set map ({listed}); either every stream sets map or none does; mixing auto and explicit slot assignment is ambiguous",
            explicit.len()
        )))
    }

    /// 解析每路流的全局槽位表（自动/显式两种语义）。
    ///
    /// - 全部不写 `map` → 自动：从 0 起按流顺序拼接，不可能撞车；
    /// - 全部写 `map` → 显式：原样返回，独占校验由调用方做；
    /// - 混用 → 拒绝（歧义）。
    ///
    /// 自动模式超出输入总线宽度时**拒绝并给出明细**，不静默截断。
    pub fn resolve_maps(&self, input_width: usize) -> Result<Vec<Vec<u16>>, SettingsError> {
        self.check_map_assignment_uniform()?;
        let explicit = self.streams.iter().filter(|s| s.map.is_some()).count();
        if explicit == self.streams.len() {
            return Ok(self
                .streams
                .iter()
                .map(|stream| stream.map.clone().unwrap_or_default())
                .collect());
        }
        let mut next: usize = 0;
        let mut maps = Vec::with_capacity(self.streams.len());
        for stream in &self.streams {
            let start = next;
            next += stream.channels;
            maps.push((start..next).map(|slot| slot as u16).collect::<Vec<u16>>());
        }
        if next > input_width {
            let breakdown = self
                .streams
                .iter()
                .enumerate()
                .map(|(index, stream)| format!("streams[{index}]={}ch", stream.channels))
                .collect::<Vec<_>>()
                .join(" + ");
            return Err(SettingsError::new(format!(
                "auto slot assignment needs {next} input bus slots ({breakdown}) but the input bus is only {input_width} wide; widen KHAEN_INPUT_CHANNELS or set map explicitly"
            )));
        }
        Ok(maps)
    }

    /// 按 rt-host 启动参数展开成运行时配置；每个流跑 Aes67InputConfig::validate。
    pub fn build_runtime(
        &self,
        sample_rate: u32,
        block_frames: usize,
        output_channels: usize,
        default_jitter_frames: usize,
    ) -> Result<RuntimeInputs, SettingsError> {
        self.validate_structure()?;
        let resolved = self.resolve_maps(output_channels)?;
        // 槽位**独占**：两条流写同一个输入总线槽位等于互相覆盖（last-wins），
        // 而用户看不出少了一路。这里 fail-closed，不静默。
        let mut slot_owner: std::collections::BTreeMap<u16, (usize, u16)> =
            std::collections::BTreeMap::new();
        let mut configs = Vec::with_capacity(self.streams.len());
        for (index, stream) in self.streams.iter().enumerate() {
            let group: Ipv4Addr = stream.group.parse().map_err(|_| {
                SettingsError::new(format!(
                    "streams[{index}].group must be an IPv4 address string"
                ))
            })?;
            let mode = stream.mode.as_deref().unwrap_or("fixed");
            let adaptive = match mode {
                "fixed" => false,
                "adaptive" => true,
                other => {
                    return Err(SettingsError::new(format!(
                        "streams[{index}].mode must be \"fixed\" or \"adaptive\", got {other}"
                    )))
                }
            };
            // 越界必须拒绝，不静默 clamp：界面上的数字必须和实际一致。
            if let Some(ms) = stream.latency_ms {
                if !(1.0..=50.0).contains(&ms) {
                    return Err(SettingsError::new(format!(
                        "streams[{index}].latency_ms must be within 1..=50 ms, got {ms}"
                    )));
                }
            }
            // 毫秒优先（界面语义），否则退回既有帧数配置。
            let target_frames = match stream.latency_ms {
                Some(ms) => (ms * f64::from(sample_rate) / 1000.0).round() as usize,
                None => stream.jitter_frames.unwrap_or(default_jitter_frames),
            };
            let config = Aes67InputConfig {
                multicast_addr: group,
                port: stream.port,
                payload_type: stream.payload_type,
                sample_rate,
                channels: stream.channels,
                channels_map: resolved[index].clone(),
                output_channels,
                block_frames,
                expected_ssrc: stream.ssrc,
                adaptive,
                jitter_target_frames: target_frames,
                adaptive_min_frames: 0,
            };
            config.validate().map_err(|error| {
                SettingsError::new(format!("streams[{index}] is invalid: {error}"))
            })?;
            for (channel, &slot) in config.channels_map.iter().enumerate() {
                if let Some(&(owner_index, owner_channel)) = slot_owner.get(&slot) {
                    let owner = &self.streams[owner_index];
                    return Err(SettingsError::new(format!(
                        "streams[{index}] ({}) channel {channel} maps to input slot {slot}, which streams[{owner_index}] ({}) channel {owner_channel} already uses; slots must not be shared between streams",
                        stream_tag(stream),
                        stream_tag(owner),
                    )));
                }
            }
            for (channel, &slot) in config.channels_map.iter().enumerate() {
                slot_owner.insert(slot, (index, channel as u16));
            }
            configs.push(config);
        }
        let primary = configs.remove(0);
        Ok(RuntimeInputs {
            primary,
            additional: configs,
        })
    }

    /// 稳定 JSON（pretty；控制面写入文件/API 返回共用）。
    pub fn to_json_pretty(&self) -> Result<String, SettingsError> {
        serde_json::to_string_pretty(self)
            .map(|text| text + "\n")
            .map_err(|error| SettingsError::new(format!("settings serialization failed: {error}")))
    }

    /// 读文件（大小/UTF-8/JSON 校验；错误信息带路径）。
    pub fn from_file(path: &std::path::Path) -> Result<Self, SettingsError> {
        let metadata = std::fs::metadata(path).map_err(|error| {
            SettingsError::new(format!(
                "settings file {} cannot stat: {error}",
                path.display()
            ))
        })?;
        if !metadata.is_file() {
            return Err(SettingsError::new(format!(
                "settings file {} is not a regular file",
                path.display()
            )));
        }
        if metadata.len() > MAX_FILE_BYTES {
            return Err(SettingsError::new(format!(
                "settings file {} is {} bytes, limit {MAX_FILE_BYTES}",
                path.display(),
                metadata.len()
            )));
        }
        let bytes = std::fs::read(path).map_err(|error| {
            SettingsError::new(format!(
                "settings file {} cannot read: {error}",
                path.display()
            ))
        })?;
        let text = String::from_utf8(bytes).map_err(|_| {
            SettingsError::new(format!(
                "settings file {} is not valid UTF-8",
                path.display()
            ))
        })?;
        Self::from_json(&text).map_err(|error| {
            SettingsError::new(format!(
                "settings file {} is invalid: {}",
                path.display(),
                error.message()
            ))
        })
    }
}

fn validate_name(index: usize, name: &str) -> Result<(), SettingsError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(SettingsError::new(format!(
            "streams[{index}].name must not be empty"
        )));
    }
    if trimmed.chars().count() > MAX_NAME_CHARS {
        return Err(SettingsError::new(format!(
            "streams[{index}].name exceeds {MAX_NAME_CHARS} characters"
        )));
    }
    if name.chars().any(|ch| ch.is_control()) {
        return Err(SettingsError::new(format!(
            "streams[{index}].name must not contain control characters"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn two_streams() -> InputSettings {
        InputSettings {
            schema: SCHEMA.to_string(),
            streams: vec![
                StreamEntry {
                    group: "239.69.16.150".into(),
                    port: 5004,
                    payload_type: 96,
                    channels: 8,
                    map: Some((0..8).collect()),
                    jitter_frames: None,
                    latency_ms: None,
                    mode: None,
                    ssrc: None,
                    name: Some("NSP main".into()),
                },
                StreamEntry {
                    group: "239.69.16.151".into(),
                    port: 5004,
                    payload_type: 96,
                    channels: 8,
                    map: Some((8..16).collect()),
                    jitter_frames: Some(192),
                    latency_ms: None,
                    mode: None,
                    ssrc: None,
                    name: Some("NSP height".into()),
                },
            ],
        }
    }

    #[test]
    fn two_nsp_streams_build_primary_and_additional() {
        let settings = two_streams();
        let runtime = settings.build_runtime(48_000, 128, 22, 192).expect("valid");
        assert_eq!(
            runtime.primary.multicast_addr,
            Ipv4Addr::new(239, 69, 16, 150)
        );
        assert_eq!(runtime.primary.channels_map, (0..8).collect::<Vec<_>>());
        assert_eq!(runtime.additional.len(), 1);
        assert_eq!(
            runtime.additional[0].multicast_addr,
            Ipv4Addr::new(239, 69, 16, 151)
        );
        assert_eq!(
            runtime.additional[0].channels_map,
            (8..16).collect::<Vec<_>>()
        );
        assert_eq!(runtime.additional[0].jitter_target_frames, 192);
    }

    #[test]
    fn json_round_trip_is_strict_and_keeps_names() {
        let text = two_streams().to_json_pretty().expect("json");
        let parsed = InputSettings::from_json(&text).expect("parse");
        assert_eq!(parsed, two_streams());
    }

    #[test]
    fn unknown_schema_and_fields_are_rejected() {
        let mut wrong = two_streams();
        wrong.schema = "khaen-aes67-input/v2".into();
        assert!(wrong.validate_structure().is_err());
        let bad_json = r#"{"schema":"khaen-aes67-input/v1","streams":[],"extra":1}"#;
        assert!(InputSettings::from_json(bad_json).is_err());
        let bad_stream = r#"{"schema":"khaen-aes67-input/v1","streams":[{"group":"239.69.16.150","port":5004,"payload_type":96,"channels":1,"map":[0],"typo":1}]}"#;
        assert!(InputSettings::from_json(bad_stream).is_err());
    }

    #[test]
    fn duplicate_endpoint_map_length_and_slot_range_fail() {
        let mut duplicate = two_streams();
        duplicate.streams[1].group = "239.69.16.150".into();
        let error = duplicate.validate_structure().expect_err("shared endpoint");
        assert!(
            error
                .message()
                .contains("sharing one multicast group+port needs an explicit ssrc"),
            "{error}"
        );

        let mut bad_map = two_streams();
        bad_map.streams[0].map.as_mut().expect("explicit map").pop();
        assert!(bad_map.validate_structure().is_err());

        let mut bad_slot = two_streams();
        bad_slot.streams[0].map.as_mut().expect("explicit map")[0] = 64;
        let error = bad_slot
            .build_runtime(48_000, 128, 22, 192)
            .expect_err("slot out of range");
        assert!(error.message().contains("channels_map"), "{error}");
    }

    /// 同一组播组+端口承载多路流：只有**每条流都给了 ssrc** 才允许（内核无法按组区分发送端）。
    #[test]
    fn shared_group_port_requires_ssrc_on_every_stream() {
        let mut shared = two_streams();
        shared.streams[1].group = "239.69.16.150".into();

        // 一条缺 ssrc → 拒绝。
        shared.streams[0].ssrc = Some(0x0BAD_F00D);
        let error = shared
            .validate_structure()
            .expect_err("one stream without ssrc");
        assert!(
            error.message().contains("streams[0] and streams[1] share"),
            "{error}"
        );
        assert!(error.message().contains("explicit ssrc"), "{error}");

        // 两条都给 ssrc → 允许，且两路各自可构建。
        shared.streams[1].ssrc = Some(0x0BAD_BEEF);
        shared.validate_structure().expect("both ssrc present");
        let runtime = shared.build_runtime(48_000, 128, 22, 192).expect("valid");
        assert_eq!(runtime.additional.len(), 1);
        assert_eq!(runtime.primary.expected_ssrc, Some(0x0BAD_F00D));
        assert_eq!(runtime.additional[0].expected_ssrc, Some(0x0BAD_BEEF));
    }

    /// 自动模式：每条流按流内编号从 0 开始，总线按流顺序拼接（用户不用管槽位号）。
    #[test]
    fn auto_slots_concatenate_streams_in_order() {
        let mut settings = two_streams();
        settings.streams[0].map = None;
        settings.streams[1].map = None;
        let maps = settings.resolve_maps(22).expect("auto");
        assert_eq!(maps[0], (0..8).collect::<Vec<u16>>());
        assert_eq!(maps[1], (8..16).collect::<Vec<u16>>());
        let runtime = settings.build_runtime(48_000, 128, 22, 192).expect("valid");
        assert_eq!(runtime.primary.channels_map, (0..8).collect::<Vec<u16>>());
        assert_eq!(
            runtime.additional[0].channels_map,
            (8..16).collect::<Vec<u16>>()
        );
    }

    /// 单流自动模式等价于显式 [0..n-1]。
    #[test]
    fn single_stream_auto_equals_explicit_prefix() {
        let mut settings = two_streams();
        settings.streams.truncate(1);
        settings.streams[0].map = None;
        assert_eq!(
            settings.resolve_maps(22).expect("auto")[0],
            (0..8).collect::<Vec<u16>>()
        );
    }

    /// 混用自动/显式 → 拒绝（歧义），错误文案固定。
    #[test]
    fn mixing_auto_and_explicit_slots_is_rejected() {
        let mut settings = two_streams();
        settings.streams[1].map = None;
        let error = settings
            .build_runtime(48_000, 128, 22, 192)
            .expect_err("mixed");
        assert!(
            error
                .message()
                .contains("either every stream sets map or none does"),
            "{error}"
        );
    }

    /// 自动模式总宽超上限 → 拒绝，且给出已用/上限明细（不静默截断）。
    #[test]
    fn auto_slots_over_width_is_rejected_with_breakdown() {
        let mut settings = two_streams();
        settings.streams[0].map = None;
        settings.streams[1].map = None;
        let error = settings
            .build_runtime(48_000, 128, 10, 192)
            .expect_err("too wide");
        let text = error.message();
        assert!(text.contains("needs 16 input bus slots"), "{text}");
        assert!(text.contains("only 10 wide"), "{text}");
    }

    #[test]
    fn name_is_ui_label_only_and_bounded() {
        let mut settings = two_streams();
        settings.streams[0].name = Some("x".repeat(MAX_NAME_CHARS + 1));
        assert!(settings.validate_structure().is_err());
        settings.streams[0].name = Some("ok".into());
        assert!(settings.validate_structure().is_ok());
    }
}
