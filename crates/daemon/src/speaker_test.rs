//! 通道识别测试音代理（docs/API.md §12.2/§12.6；SPEAKER-MAPPING P3.5）。
//!
//! 职责（daemon 只做控制面：校验 + 门禁 + 转发，出声在 rt-host 数据面）：
//! - POST /api/speaker-test -> 转发 rt-host op test_tone；POST /api/speaker-test/stop -> test_tone_stop。
//!   测试音直接写 rt-host 原始 DAC：不经过 plan routing、不写 CueMix、不改图/状态（§12.4）。
//! - 服务端安全门：KHAEN_SPEAKER_TEST=on 才启用（否则 503 not_wired + 原因）；
//!   KHAEN_SOUND_WINDOW（如 "08:30-12:00,14:30-18:00"）配置时窗口外 403 sound_window_closed；
//!   忙（校准 job / rt-host busy）409；rt-host 未接线/not_applied 503；链路不可用 503
//!   host_link_unavailable（绝不假成功）。
//! - audible=true 且 confirm=true 必须同时显式给出；dac 0..=MAX_OUTPUT_CHANNELS-1（协议上限；
//!   实际输出设备更窄时由 rt-host 按 format.channels 拒绝，不假设 MOTU 22 通道）、ms 500..=10000、
//!   db -60..=-12（默认 -30）在 daemon 二次校验（rt-host 自己也校验）。
//!
//! 时间来源可注入（SpeakerTestRuntime::with_clock）；窗口判断是纯函数（SoundWindow），
//! 离线测试不依赖真实时钟。跨午夜窗口（start > end）按"环绕"处理：m >= start 或 m < end。
//!
//! ## 出声门禁为什么走 `khaen dev sound gate`（T387，2026-12-14）
//!
//! D-040 之后发布件只出三个可执行：`khaen` / `khaen-daemon` / `khaen-rt-host`。旧实现把出口写死成
//! `/opt/khaen/current/bin/khaen-sound`，找不到再退回 PATH 的 `khaen-sound`——那是 D-040 之前的形状。
//! 真机证据（2026-12-14，设备 0.2.42）：`/opt/khaen/current/bin/khaen-sound` → `No such file or directory`；
//! `khaen dev sound gate` 正常（DENY + 退出码 3）；那台机器还能出声，只是因为另一条线在
//! `/usr/local/bin` 手工放了个 `khaen-sound` 临时 fallback（不属于发布件）。后果：干净安装的设备上
//! 「测试音」门禁找不到出口、只能 fail-closed，而我们有台机器**静默地依赖了非发布件**。
//!
//! 所以出口按发布件的真实形状解析（`gate_candidates`）：daemon 自己所在目录的 `khaen` →
//! `/opt/khaen/current/bin/khaen` → PATH 里的 `khaen`，三者都配 `dev sound gate`；最后才兼容旧部署的
//! `khaen-sound gate`。退出码语义逐字不变：0 允许 / 3 拒绝并原样带回它的输出 / 其它与起不来一律 fail-closed。
//!
//! 这不是给产品链路开口子：本门禁只在 `KHAEN_SPEAKER_TEST=on`（agent 出声纪律开关）下才被调用，
//! 产品测量走 D-041 的 daemon 编排链路，不经过这里。
//!
//! 违背信号（再出现就该回看这段）：又在 daemon 里写死单个绝对路径；依赖手工装的 `khaen-sound`
//! 才能出声；把 `khaen-sound` 当发布件；给门禁加「找不到就放行」的分支。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::SystemTime;

use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Map, Value};

use crate::api_error::{read_json_body, ApiError};
use crate::host_link::{LinkError, Target, WireReply};
use crate::status;
use crate::DaemonState;

/// KHAEN_SPEAKER_TEST 环境变量名。
pub const ENABLED_ENV: &str = "KHAEN_SPEAKER_TEST";
/// KHAEN_SOUND_WINDOW 环境变量名。
pub const WINDOW_ENV: &str = "KHAEN_SOUND_WINDOW";

/// 协议允许的最大 DAC 数（`khaen_core::rt::MAX_OUTPUT_CHANNELS`）。
///
/// 这不是“设备一定有 22 路”：具体设备可能更窄，rt-host 会按它真实的 `format.channels`
/// 拒绝越界 DAC 并透传；daemon 只做协议上限校验，不把 MOTU 22 通道写死成设备假设。
pub const DAC_CHANNELS: usize = khaen_core::rt::MAX_OUTPUT_CHANNELS;
/// 测试音最短时长（毫秒）。
pub const MIN_MS: u64 = 500;
/// 测试音最长时长（毫秒；硬上限 10 s，与出声纪律一致）。
pub const MAX_MS: u64 = 10_000;
/// 默认电平（dBFS，很轻，有声即可）。
pub const DEFAULT_DB: f32 = -30.0;
/// 最轻电平（dBFS）。
pub const MIN_DB: f32 = -60.0;
/// 最响电平（dBFS；硬上限）。
pub const MAX_DB: f32 = -12.0;
/// 正弦测试音最低频率（Hz；与 rt-host 执行侧契约一致）。
pub const MIN_SINE_HZ: f64 = 100.0;
/// 正弦测试音最高频率（Hz）。
pub const MAX_SINE_HZ: f64 = 10_000.0;

/// 未配置 KHAEN_SPEAKER_TEST 时的稳定原因（503 not_wired）。
pub const NOT_WIRED_REASON: &str = "KHAEN_SPEAKER_TEST is not enabled: the speaker test output is disabled by configuration, so no audible test tone is played (set KHAEN_SPEAKER_TEST=on to enable it; the server-side gate is mandatory)";
/// 窗口外 403 的稳定文案。
pub const WINDOW_CLOSED_REASON: &str = "the speaker test sound window is closed (KHAEN_SOUND_WINDOW is configured and the current local time is outside it): no test tone is played";
/// process 目标（daemon 进程内引擎）没有数据面测试音路径。
pub const PROCESS_TARGET_REASON: &str = "KHAEN_RT_TARGET=process: control ops act on the daemon process-internal engine, which has no data-plane ALSA output; no test tone can be played, so the request is refused instead of pretending success";

/// 测试音种类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TestToneKind {
    /// 带限粉噪（rt-host 用 500 Hz - 4 kHz 带限噪声）。
    Noise,
    /// 单频正弦。
    Sine,
}

impl TestToneKind {
    /// 稳定字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Noise => "noise",
            Self::Sine => "sine",
        }
    }

    /// 解析（未知值 None）。
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "noise" => Some(Self::Noise),
            "sine" => Some(Self::Sine),
            _ => None,
        }
    }
}

/// 已校验的测试音请求（daemon 二次校验后的口径）。
#[derive(Clone, Debug, PartialEq)]
pub struct TestToneRequest {
    /// 目标 DAC（0..=`MAX_OUTPUT_CHANNELS-1`；设备更窄时由 rt-host 拒绝）。
    pub dac: u16,
    /// 时长（毫秒，500..=10000）。
    pub ms: u64,
    /// 种类（默认 noise）。
    pub kind: TestToneKind,
    /// 电平（dBFS，-60..=-12，默认 -30）。
    pub level_db: f32,
    /// 正弦频率（只有 kind=sine；缺省由 rt-host 用 1 kHz）。
    pub freq_hz: Option<f64>,
}

// ---------------------------------------------------------------------------
// 声音窗口（纯函数 + 可注入当前时间）
// ---------------------------------------------------------------------------

/// 声音窗口（分钟数区间；多段 OR；start > end 视为跨午夜环绕）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SoundWindow {
    windows: Vec<(u32, u32)>,
    spec: String,
}

impl SoundWindow {
    /// 解析 "08:30-12:00,14:30-18:00"（也支持跨午夜 "22:00-06:00"；白空格忽略）。
    pub fn parse(spec: &str) -> Result<Self, String> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return Err("KHAEN_SOUND_WINDOW is empty".to_string());
        }
        let mut windows = Vec::new();
        for raw_segment in trimmed.split(',') {
            let segment = raw_segment.trim();
            if segment.is_empty() {
                return Err(format!(
                    "KHAEN_SOUND_WINDOW has an empty segment: {spec:?} (expected HH:MM-HH:MM[,HH:MM-HH:MM...])"
                ));
            }
            let mut parts = segment.split('-');
            let (Some(start), Some(end), None) = (parts.next(), parts.next(), parts.next()) else {
                return Err(format!(
                    "KHAEN_SOUND_WINDOW segment {segment:?} must be HH:MM-HH:MM"
                ));
            };
            let start = parse_hhmm(start.trim()).ok_or_else(|| {
                format!("KHAEN_SOUND_WINDOW segment {segment:?}: invalid start time (expected HH:MM, 00:00..23:59)")
            })?;
            let end = parse_hhmm(end.trim()).ok_or_else(|| {
                format!("KHAEN_SOUND_WINDOW segment {segment:?}: invalid end time (expected HH:MM, 00:00..23:59)")
            })?;
            if start == end {
                return Err(format!(
                    "KHAEN_SOUND_WINDOW segment {segment:?} is zero-length: the first time is inclusive and the second is exclusive; omit KHAEN_SOUND_WINDOW to allow all day"
                ));
            }
            windows.push((start, end));
        }
        Ok(Self {
            windows,
            spec: trimmed.to_string(),
        })
    }

    /// 当前分钟数（0..1440，本地墙钟）是否在窗口内。
    ///
    /// 区间语义：[start, end)；跨午夜（start > end）表示 m >= start 或 m < end。
    pub fn contains(&self, minute_of_day: u32) -> bool {
        if minute_of_day >= 24 * 60 {
            return false;
        }
        self.windows.iter().any(|(start, end)| {
            if start < end {
                minute_of_day >= *start && minute_of_day < *end
            } else {
                minute_of_day >= *start || minute_of_day < *end
            }
        })
    }

    /// 原始配置（原因文案/响应展示用）。
    pub fn spec(&self) -> &str {
        &self.spec
    }

    /// 区间列表（未排序；测试/诊断用）。
    pub fn windows(&self) -> &[(u32, u32)] {
        &self.windows
    }
}

/// 解析 HH:MM 为当天分钟数（小时 0..=23、分钟 0..=59）。
pub fn parse_hhmm(text: &str) -> Option<u32> {
    let mut parts = text.split(':');
    let (Some(hour), Some(minute), None) = (parts.next(), parts.next(), parts.next()) else {
        return None;
    };
    let hour: u32 = hour.trim().parse().ok()?;
    let minute: u32 = minute.trim().parse().ok()?;
    if hour > 23 || minute > 59 {
        return None;
    }
    Some(hour * 60 + minute)
}

/// 服务端安全门判定结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Gate {
    /// 允许出声。
    Open,
    /// KHAEN_SPEAKER_TEST 未开启。
    Disabled {
        /// 稳定原因。
        reason: String,
    },
    /// 配置了窗口且当前在窗口外。
    WindowClosed {
        /// 原始窗口配置。
        spec: String,
    },
    /// 配置了窗口但本地墙钟时间读不到（fail-closed）。
    ClockUnavailable {
        /// 人读原因。
        reason: String,
    },
}

/// 测试音运行时配置（启动时由 main 从环境变量解析；handler 不读环境）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpeakerTestConfig {
    enabled: bool,
    window: Option<SoundWindow>,
    disabled_reason: String,
}

impl SpeakerTestConfig {
    /// 未配置/显式关闭时的默认配置（DaemonState 默认；测试也用）。
    pub fn disabled_default() -> Self {
        Self {
            enabled: false,
            window: None,
            disabled_reason: NOT_WIRED_REASON.to_string(),
        }
    }

    /// 纯解析（测试不读进程环境）：enabled 原始值 + window 原始值。
    pub fn parse(enabled_raw: Option<&str>, window_raw: Option<&str>) -> Result<Self, ConfigError> {
        let enabled_state = enabled_raw.unwrap_or("unset");
        let enabled = match enabled_raw.map(str::trim) {
            None | Some("") => false,
            Some(value)
                if value.eq_ignore_ascii_case("on")
                    || value == "1"
                    || value.eq_ignore_ascii_case("true") =>
            {
                true
            }
            Some(value)
                if value.eq_ignore_ascii_case("off")
                    || value == "0"
                    || value.eq_ignore_ascii_case("false") =>
            {
                false
            }
            Some(value) => {
                return Err(ConfigError::InvalidEnabled {
                    value: value.to_string(),
                })
            }
        };
        let window = match window_raw.map(str::trim) {
            None | Some("") => None,
            Some(spec) => {
                Some(
                    SoundWindow::parse(spec).map_err(|reason| ConfigError::InvalidWindow {
                        spec: spec.to_string(),
                        reason,
                    })?,
                )
            }
        };
        let disabled_reason = if enabled {
            String::new()
        } else {
            format!(
                "the speaker test output is disabled by configuration ({ENABLED_ENV}={enabled_state}): set {ENABLED_ENV}=on to allow audible speaker test tones (the server-side gate is mandatory, so nothing is played now)"
            )
        };
        Ok(Self {
            enabled,
            window,
            disabled_reason,
        })
    }

    /// 从进程环境解析（唯一读这些变量的地方之一：main；handler 不读环境）。
    pub fn from_env() -> Result<Self, ConfigError> {
        let enabled = std::env::var(ENABLED_ENV).ok();
        let window = std::env::var(WINDOW_ENV).ok();
        Self::parse(enabled.as_deref(), window.as_deref())
    }

    /// 是否启用。
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// 配置的窗口。
    pub fn window(&self) -> Option<&SoundWindow> {
        self.window.as_ref()
    }

    /// 未启用时的稳定原因。
    pub fn disabled_reason(&self) -> &str {
        &self.disabled_reason
    }

    /// 只用配置做门禁判定（时间由调用方给；纯函数，便于离线测试）。
    pub fn gate_at(&self, minute_of_day: Option<u32>) -> Gate {
        if !self.enabled {
            return Gate::Disabled {
                reason: self.disabled_reason.clone(),
            };
        }
        let Some(window) = &self.window else {
            return Gate::Open;
        };
        match minute_of_day {
            Some(minute) if window.contains(minute) => Gate::Open,
            Some(_) => Gate::WindowClosed {
                spec: window.spec().to_string(),
            },
            None => Gate::ClockUnavailable {
                reason: "the local wall-clock time is unavailable".to_string(),
            },
        }
    }
}

/// 配置错误（非法值启动即失败，与 bind/host_link/motu 同样的 fail-closed 策略）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigError {
    /// KHAEN_SPEAKER_TEST 不是 on/off 类取值。
    InvalidEnabled {
        /// 原始值。
        value: String,
    },
    /// KHAEN_SOUND_WINDOW 解析失败。
    InvalidWindow {
        /// 原始值。
        spec: String,
        /// 解析器给的原因。
        reason: String,
    },
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidEnabled { value } => write!(
                formatter,
                "invalid {ENABLED_ENV} value {value:?}: expected on/1/true (enable) or off/0/false/unset (disable)"
            ),
            Self::InvalidWindow { spec, reason } => {
                write!(formatter, "invalid {WINDOW_ENV} value {spec:?}: {reason}")
            }
        }
    }
}

impl std::error::Error for ConfigError {}

/// 可注入的本地墙钟（分钟数 0..1440）。
pub type ClockFn = Arc<dyn Fn() -> Result<u32, String> + Send + Sync>;

/// 测试音运行时（配置 + 可注入墙钟；DaemonState 持有）。
#[derive(Clone)]
pub struct SpeakerTestRuntime {
    config: SpeakerTestConfig,
    clock: ClockFn,
    clock_source: &'static str,
}

impl std::fmt::Debug for SpeakerTestRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SpeakerTestRuntime")
            .field("config", &self.config)
            .field("clock_source", &self.clock_source)
            .finish()
    }
}

impl SpeakerTestRuntime {
    /// 生产构造：墙钟取本地时间（unix 用 date +%H:%M；其它平台如实不可用）。
    pub fn new(config: SpeakerTestConfig) -> Self {
        Self {
            config,
            clock: production_clock(),
            clock_source: if cfg!(unix) {
                "unix-date-local"
            } else {
                "unavailable"
            },
        }
    }

    /// 测试注入墙钟（不读真实时钟/不依赖平台）。
    pub fn with_clock(config: SpeakerTestConfig, clock: ClockFn) -> Self {
        Self {
            config,
            clock,
            clock_source: "injected",
        }
    }

    /// 配置。
    pub fn config(&self) -> &SpeakerTestConfig {
        &self.config
    }

    /// 当前本地分钟数。
    pub fn now_minute(&self) -> Result<u32, String> {
        (self.clock)()
    }

    /// 当前门禁判定（配置 + 实际墙钟）。
    pub fn gate_now(&self) -> Gate {
        if !self.config.enabled {
            return Gate::Disabled {
                reason: self.config.disabled_reason.clone(),
            };
        }
        if self.config.window.is_none() {
            return Gate::Open;
        }
        match self.now_minute() {
            Ok(minute) => self.config.gate_at(Some(minute)),
            Err(reason) => Gate::ClockUnavailable { reason },
        }
    }
}

/// 生产墙钟：unix 用 date +%H:%M 取本地时间（std 没有本地时区 API）；其它平台如实不可用。
fn production_clock() -> ClockFn {
    if cfg!(unix) {
        Arc::new(|| {
            let output = std::process::Command::new("date")
                .arg("+%H:%M")
                .output()
                .map_err(|error| {
                    format!("cannot read the local wall-clock time (date +%H:%M failed): {error}")
                })?;
            if !output.status.success() {
                return Err(format!(
                    "cannot read the local wall-clock time (date +%H:%M exited with {})",
                    output.status
                ));
            }
            let text = String::from_utf8_lossy(&output.stdout);
            parse_hhmm(text.trim()).ok_or_else(|| {
                format!(
                    "unexpected local time output from date +%H:%M: {:?}",
                    text.trim()
                )
            })
        })
    } else {
        Arc::new(|| {
            Err("the local wall-clock time is not available on this platform (only unix date +%H:%M is wired): the KHAEN_SOUND_WINDOW gate cannot be evaluated".to_string())
        })
    }
}

// ---------------------------------------------------------------------------
// 请求校验（纯函数）
// ---------------------------------------------------------------------------

/// 解析并二次校验 POST /api/speaker-test 请求（400 bad_request）。
pub fn parse_request(object: &Map<String, Value>) -> Result<TestToneRequest, ApiError> {
    // audible=true 且 confirm=true 必须同时显式给出（不默认同意出声）。
    let mut missing = Vec::new();
    for name in ["audible", "confirm"] {
        match object.get(name) {
            Some(Value::Bool(true)) => {}
            Some(Value::Bool(false)) => {
                return Err(ApiError::bad_request(format!(
                    "field {name} must be true: a speaker test tone is audible, so the request must acknowledge it explicitly"
                ))
                .with_detail("field", json!(name)))
            }
            Some(_) => {
                return Err(ApiError::invalid_field(
                    name,
                    format!("field {name} must be a boolean"),
                ))
            }
            None => missing.push(name),
        }
    }
    if !missing.is_empty() {
        return Err(ApiError::bad_request(
            "explicit confirmation is required to play a test tone: send audible=true and confirm=true",
        )
        .with_detail("fields", json!(missing)));
    }

    let dac = integer_field(object, "dac")?;
    if dac >= DAC_CHANNELS as u64 {
        return Err(ApiError::invalid_field(
            "dac",
            format!(
                "field dac must be in 0..={} (the protocol maximum; the actual output device may report fewer channels, and rt-host rejects DACs beyond format.channels)",
                DAC_CHANNELS - 1
            ),
        ));
    }
    let dac = u16::try_from(dac).expect("dac range checked");
    let ms = integer_field(object, "ms")?;
    if !(MIN_MS..=MAX_MS).contains(&ms) {
        return Err(ApiError::invalid_field(
            "ms",
            format!(
                "field ms must be in {MIN_MS}..={MAX_MS} milliseconds (at most 10 s of continuous sound)"
            ),
        ));
    }
    let kind = match object.get("kind") {
        None | Some(Value::Null) => TestToneKind::Noise,
        Some(Value::String(text)) => TestToneKind::parse(text).ok_or_else(|| {
            ApiError::invalid_field(
                "kind",
                format!("field kind must be noise or sine (got {text:?})"),
            )
        })?,
        Some(_) => {
            return Err(ApiError::invalid_field(
                "kind",
                "field kind must be a string",
            ))
        }
    };
    let level_db = match object.get("db") {
        None | Some(Value::Null) => DEFAULT_DB,
        Some(Value::Number(number)) => number
            .as_f64()
            .filter(|value| value.is_finite())
            .map(|value| value as f32)
            .filter(|value| value.is_finite())
            .ok_or_else(|| ApiError::invalid_field("db", "field db must be a finite number"))?,
        Some(_) => return Err(ApiError::invalid_field("db", "field db must be a number")),
    };
    if !(MIN_DB..=MAX_DB).contains(&level_db) {
        return Err(ApiError::invalid_field(
            "db",
            format!("field db must be in {MIN_DB}..={MAX_DB} dBFS (default {DEFAULT_DB})"),
        ));
    }
    let freq_hz = match object.get("freq_hz") {
        None | Some(Value::Null) => None,
        Some(Value::Number(number)) => Some(
            number
                .as_f64()
                .filter(|value| value.is_finite())
                .ok_or_else(|| {
                    ApiError::invalid_field("freq_hz", "field freq_hz must be a finite number")
                })?,
        ),
        Some(_) => {
            return Err(ApiError::invalid_field(
                "freq_hz",
                "field freq_hz must be a number",
            ))
        }
    };
    let freq_hz = match kind {
        // 噪声是固定的 500 Hz - 4 kHz 带限噪声：freq_hz 对它无意义，忽略（宽容）。
        TestToneKind::Noise => None,
        TestToneKind::Sine => match freq_hz {
            Some(value) if !(MIN_SINE_HZ..=MAX_SINE_HZ).contains(&value) => {
                return Err(ApiError::invalid_field(
                    "freq_hz",
                    format!("field freq_hz must be in {MIN_SINE_HZ}..={MAX_SINE_HZ} Hz"),
                ))
            }
            other => other,
        },
    };
    Ok(TestToneRequest {
        dac,
        ms,
        kind,
        level_db,
        freq_hz,
    })
}

fn integer_field(object: &Map<String, Value>, name: &str) -> Result<u64, ApiError> {
    match object.get(name) {
        Some(Value::Number(number)) => number.as_u64().ok_or_else(|| {
            ApiError::invalid_field(name, format!("field {name} must be a non-negative integer"))
        }),
        Some(_) => Err(ApiError::invalid_field(
            name,
            format!("field {name} must be a non-negative integer"),
        )),
        None => Err(ApiError::invalid_field(
            name,
            format!("missing field: {name}"),
        )),
    }
}

// ---------------------------------------------------------------------------
// /api/status 的 speaker_test 投影
// ---------------------------------------------------------------------------

/// speaker_test 全 null 形状（不可读时使用，不编 false）。
pub fn unavailable_status() -> Value {
    json!({
        "active": Value::Null,
        "dac": Value::Null,
        "remaining_ms": Value::Null,
        "kind": Value::Null,
    })
}

/// 把 rt-host 的 speaker_test 对象规范化成 §12.2 的加法字段（缺字段填 null）。
pub fn normalize_status(value: &Value) -> Option<Value> {
    let object = value.as_object()?;
    let active = object.get("active")?.as_bool()?;
    Some(json!({
        "active": active,
        "dac": object.get("dac").cloned().unwrap_or(Value::Null),
        "remaining_ms": object.get("remaining_ms").cloned().unwrap_or(Value::Null),
        "kind": object.get("kind").cloned().unwrap_or(Value::Null),
    }))
}

/// 从 rt-host 来源投影 speaker_test（socket 优先，其次状态文件）。
///
/// 返回 (字段, 不可读原因)。文件里 speaker_test=null/缺失（控制通道未启用的文件回退）
/// 给全 null + 原因，绝不编 active:false。
pub fn project_status(
    socket_document: Option<&Value>,
    file_document: Option<&Value>,
    unavailable_reason: &str,
) -> (Value, Option<String>) {
    if let Some(document) = socket_document {
        return match document.get("speaker_test") {
            Some(value) => match normalize_status(value) {
                Some(status) => (status, None),
                None => (
                    unavailable_status(),
                    Some(
                        "the rt-host control status reports a malformed speaker_test field (active must be a boolean); the daemon does not fabricate the test-tone state"
                            .to_string(),
                    ),
                ),
            },
            None => (
                unavailable_status(),
                Some(
                    "the rt-host control status does not report speaker_test (rt-host build without the speaker-test extension): the daemon cannot know whether a test tone is playing"
                        .to_string(),
                ),
            ),
        };
    }
    if let Some(document) = file_document {
        return match document.get("speaker_test") {
            Some(Value::Null) | None => (
                unavailable_status(),
                Some(
                    "the rt-host status file reports speaker_test=null (the rt-host control channel / test-tone path is not enabled in that process, so the status file cannot carry the state): the daemon does not fabricate active:false"
                        .to_string(),
                ),
            ),
            Some(value) => match normalize_status(value) {
                Some(status) => (status, None),
                None => (
                    unavailable_status(),
                    Some(
                        "the rt-host status file has a malformed speaker_test field; the daemon does not fabricate the test-tone state"
                            .to_string(),
                    ),
                ),
            },
        };
    }
    (
        unavailable_status(),
        Some(format!(
            "the speaker test state is unavailable: {unavailable_reason}"
        )),
    )
}

// ---------------------------------------------------------------------------
// /api/meta 能力条目
// ---------------------------------------------------------------------------

/// /api/meta 的 speaker_test 能力对象（如实：configured / wired / code / window / reason）。
///
/// 调用方在 blocking 线程池里调用（会做一次 rt-host status 探测）。
pub fn meta_capability(state: &DaemonState) -> Value {
    let config = state.speaker_test().config();
    let window_configured = config.window().is_some();
    let window_spec = config
        .window()
        .map(|window| Value::String(window.spec().to_string()))
        .unwrap_or(Value::Null);
    let mut wired = false;
    let mut code: Option<&str> = None;
    let mut reason: Option<String> = None;
    if !config.enabled() {
        code = Some("not_wired");
        reason = Some(config.disabled_reason().to_string());
    } else if state.host_link().target() == Target::Process {
        code = Some("not_wired");
        reason = Some(PROCESS_TARGET_REASON.to_string());
    } else {
        match state.host_link().status_snapshot() {
            crate::host_link::LinkSnapshot::Socket { status, .. } => {
                let advertises = status
                    .get("wired")
                    .and_then(Value::as_array)
                    .is_some_and(|ops| ops.iter().any(|op| op.as_str() == Some("test_tone")));
                if advertises {
                    wired = true;
                } else {
                    code = Some("not_wired");
                    reason = Some(
                        "the connected rt-host does not advertise the test_tone op in status.wired (rt-host build without the speaker-test extension): no test tone can be played"
                            .to_string(),
                    );
                }
            }
            crate::host_link::LinkSnapshot::Unavailable {
                reason: link_reason,
                ..
            } => {
                code = Some("host_link_unavailable");
                reason = Some(format!(
                    "the rt-host control socket is unavailable ({link_reason}); the speaker test output cannot be verified or commanded"
                ));
            }
            crate::host_link::LinkSnapshot::Process => {
                code = Some("not_wired");
                reason = Some(PROCESS_TARGET_REASON.to_string());
            }
        }
    }
    json!({
        "configured": config.enabled(),
        "wired": wired,
        "code": code,
        "window": {
            "configured": window_configured,
            "spec": window_spec,
        },
        "reason": reason,
    })
}

// ---------------------------------------------------------------------------
// REST 路由
// ---------------------------------------------------------------------------

/// 组装 speaker-test 路由（挂到全局 auth 中间件之下）。
pub fn routes() -> Router<Arc<DaemonState>> {
    Router::new()
        .route("/api/speaker-test", post(speaker_test))
        .route("/api/speaker-test/stop", post(speaker_test_stop))
}

// ---------------------------------------------------------------------------
// 出声门禁：出口按发布件真实形状解析（T387；D-040）
// ---------------------------------------------------------------------------

/// 发布件里唯一的客户端入口名（D-040：发布件只出 khaen / khaen-daemon / khaen-rt-host）。
const KHAEN_BINARY: &str = "khaen";
/// 发布件里 `khaen` 的固定安装路径（deploy 布局；systemd 不读 `/etc/profile.d`，PATH 里不一定有它）。
const KHAEN_RELEASE_BIN: &str = "/opt/khaen/current/bin/khaen";
/// 旧部署的出声工具名（D-040 之前分发；2026-12-14 之后只剩手工装过的机器上还有）。
const LEGACY_SOUND_BINARY: &str = "khaen-sound";
/// 发布件的门禁参数：`khaen dev sound gate`（与旧 `khaen-sound gate` 逐字等价：0=允许 / 3=拒绝）。
const KHAEN_GATE_ARGS: &[&str] = &["dev", "sound", "gate"];
/// 旧部署的门禁参数。
const LEGACY_GATE_ARGS: &[&str] = &["gate"];

/// 一个门禁候选出口：可执行文件 + 传给它的参数。
type GateCandidate = (PathBuf, &'static [&'static str]);

/// 跑一次门禁的出口：生产 = 真的 spawn；测试 = 假返回值（绝不 spawn 真二进制）。
type GateRunner<'a> = dyn Fn(&Path, &[&str]) -> Result<GateRun, String> + 'a;

/// 一次门禁子进程的结果。
///
/// 为什么不用 `std::process::Output`：`ExitStatus` 没有跨平台构造器（Unix 是 `from_raw`，
/// Windows 是另一个），拿它写「退出码 0/3/其它」的离线测试会把测试变成平台相关。这里只留
/// 判定要用的三样东西，生产侧从 `Output` 转一次。
#[derive(Debug, Clone, PartialEq, Eq)]
struct GateRun {
    /// 退出码；被信号杀掉 / 没有退出码时是 `None`（按 fail-closed 处理）。
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// 出声门禁（工作区 AGENTS.md §5.1 的 agent 出声纪律）。
///
/// daemon 在真正下发 `test_tone` 之前必须过它一次：
/// - 退出码 0 → 允许；
/// - 退出码 3 → 策略拒绝（时间窗外/日配额用完），把它的原因原样带回去；
/// - 其它（含命令不存在、崩溃）→ **fail-closed 拒绝**：查不到就不许出声。
///
/// 生产实现是 [`CliSoundGate`]：出口按**发布件真实形状**解析（`khaen dev sound gate`，
/// 最后才兼容旧部署的 `khaen-sound gate`）；为什么这么改见模块文档。
pub trait SoundGate: Send + Sync + std::fmt::Debug {
    /// 允许返回 `Ok(())`；拒绝返回原因。**任何不确定都必须返回 Err**（fail-closed）。
    fn check_blocking(&self) -> Result<(), String>;
}

/// 门禁候选列表（**按优先级**排好；纯函数、无 IO，任何平台都能断言）。
///
/// 顺序的理由（2026-12-14 真机 0.2.42 实测，见模块文档）：
/// 1. **daemon 自己所在目录的 `khaen`**：发布件把 `khaen` 与 `khaen-daemon` 装在同一个 `bin/`，
///    `current_exe()` 的父目录是最可靠的线索；systemd 的 PATH 只有 `/usr/bin:/bin`，
///    且不读 `/etc/profile.d`；
/// 2. `/opt/khaen/current/bin/khaen`：部署约定的固定路径（exe 目录被搬走时仍能找到）；
/// 3. PATH 里的 `khaen`：开发机 / 手工运行；
/// 4. **旧部署兼容**：同目录或 PATH 的 `khaen-sound`，参数是旧形状 `gate`。
///
/// 为什么不沿用「先写死绝对路径、找不到退回 PATH」的老写法：那条路把发布件的形状写死成
/// `khaen-sound`，而 D-040 之后它已经不在发布件里（这台设备上只剩一条手工 fallback）。
///
/// 最后一项（PATH 的 `khaen-sound`）永远**排在所有 `khaen` 候选之后**：旧部署只有在真的
/// 没有任何 `khaen` 时才轮到它，干净安装的设备不会静默依赖手工 fallback。
fn gate_candidates(exe_dir: Option<&Path>) -> Vec<GateCandidate> {
    let mut candidates = Vec::with_capacity(5);
    if let Some(dir) = exe_dir {
        candidates.push((dir.join(KHAEN_BINARY), KHAEN_GATE_ARGS));
    }
    candidates.push((PathBuf::from(KHAEN_RELEASE_BIN), KHAEN_GATE_ARGS));
    candidates.push((PathBuf::from(KHAEN_BINARY), KHAEN_GATE_ARGS));
    if let Some(dir) = exe_dir {
        candidates.push((dir.join(LEGACY_SOUND_BINARY), LEGACY_GATE_ARGS));
    }
    candidates.push((PathBuf::from(LEGACY_SOUND_BINARY), LEGACY_GATE_ARGS));
    candidates
}

/// 选第一个「存在」的候选；「存在」由 `resolve` 判定（生产 = [`resolve_gate_binary`]，
/// 测试 = 假实现 —— 这样候选顺序与参数可以离线断言，不需要真的装 khaen）。
fn select_gate_candidate(
    candidates: &[GateCandidate],
    resolve: &dyn Fn(&Path) -> Option<PathBuf>,
) -> Option<GateCandidate> {
    candidates
        .iter()
        .find_map(|(path, args)| resolve(path).map(|resolved| (resolved, *args)))
}

/// 「这个候选存在吗」的生产实现。
///
/// 带路径分隔符的候选（`<exe dir>/khaen`、`/opt/...`）按字面找；**裸名字**（`khaen` /
/// `khaen-sound`）按 PATH 找——语义与 `Command::new("khaen")` 的查找一致，但这里显式返回
/// 解析后的绝对路径，拒绝/失败时能指名道姓（事后不必猜 PATH 里到底命中哪一个）。
fn resolve_gate_binary(candidate: &Path) -> Option<PathBuf> {
    if candidate.is_absolute() || candidate.components().count() > 1 {
        if is_executable_file(candidate) {
            return Some(candidate.to_path_buf());
        }
        return None;
    }
    let name = candidate.file_name()?.to_str()?;
    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var).find_map(|dir| find_executable_in(&dir, name))
}

/// 在一个目录里找 `name`：先试字面名，再试平台后缀（Windows 的 `.exe`；Linux 的
/// `EXE_SUFFIX` 是空串，等于只试字面名）。
fn find_executable_in(dir: &Path, name: &str) -> Option<PathBuf> {
    let literal = dir.join(name);
    if is_executable_file(&literal) {
        return Some(literal);
    }
    let suffix = std::env::consts::EXE_SUFFIX;
    if !suffix.is_empty() {
        let with_suffix = dir.join(format!("{name}{suffix}"));
        if is_executable_file(&with_suffix) {
            return Some(with_suffix);
        }
    }
    None
}

/// 可执行文件判定（与 `crates/cli/src/dev.rs` 同一口径：普通文件 + Unix 执行位）。
fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        // Windows 上没有执行位，扩展名（`EXE_SUFFIX`）已经在候选名里表达了可执行形态。
        true
    }
}

/// 门禁主流程（可注入）：解析候选 → 选第一个存在的 → 跑它 → 按退出码判定。
///
/// 抽成参数化的函数是为了让「选了哪个出口、带了什么参数、退出码怎么映射」全部可离线测，
/// 测试里绝不 spawn 真二进制（见 `mod tests` 的 fake runner）。
fn run_gate(
    exe_dir: Option<&Path>,
    resolve: &dyn Fn(&Path) -> Option<PathBuf>,
    run: &GateRunner<'_>,
) -> Result<(), String> {
    let candidates = gate_candidates(exe_dir);
    let (tool, args) =
        select_gate_candidate(&candidates, resolve).ok_or_else(|| missing_gate_binary(exe_dir))?;
    let outcome = run(&tool, args)?;
    finish_gate(outcome, &describe_gate_command(&tool, args))
}

/// 日志/错误文案里点名到底跑了哪条命令（例如 `/opt/khaen/current/bin/khaen dev sound gate`）。
fn describe_gate_command(tool: &Path, args: &[&str]) -> String {
    if args.is_empty() {
        tool.display().to_string()
    } else {
        format!("{} {}", tool.display(), args.join(" "))
    }
}

/// 一个候选都不存在：fail-closed，并把「发布件里应该是什么」说清楚（绝不退化成放行）。
fn missing_gate_binary(exe_dir: Option<&Path>) -> String {
    let expected = match exe_dir {
        Some(dir) => format!("{} dev sound gate", dir.join(KHAEN_BINARY).display()),
        None => format!(
            "<khaen-bin-dir>{}{KHAEN_BINARY} dev sound gate",
            std::path::MAIN_SEPARATOR
        ),
    };
    format!(
        "出声门禁不可用（找不到 {KHAEN_BINARY}，也找不到旧部署的 {LEGACY_SOUND_BINARY}）：发布件里应该是 {expected}（D-040 之后发布件只出 khaen / khaen-daemon / khaen-rt-host，{LEGACY_SOUND_BINARY} 不再分发，不要依赖手工 fallback）；出于安全默认拒绝出声"
    )
}

/// 生产出口：真的 spawn 门禁，stdout/stderr 全收（拒绝时原样带回）。
///
/// 找不到候选时根本不会走到这里（[`run_gate`] 先 fail-closed）；spawn 失败同样 fail-closed。
fn spawn_gate(tool: &Path, args: &[&str]) -> Result<GateRun, String> {
    let output = Command::new(tool).args(args).output().map_err(|error| {
        format!(
            "出声门禁不可用（{} 无法执行：{error}）；出于安全默认拒绝出声",
            describe_gate_command(tool, args)
        )
    })?;
    Ok(GateRun {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// 生产实现：按发布件的真实形状找出口（`khaen dev sound gate`），旧部署才退回 `khaen-sound gate`。
#[derive(Debug)]
pub struct CliSoundGate;

impl SoundGate for CliSoundGate {
    fn check_blocking(&self) -> Result<(), String> {
        run_gate(
            current_exe_dir().as_deref(),
            &resolve_gate_binary,
            &spawn_gate,
        )
    }
}

/// daemon 自己所在目录（发布件里就是 `bin/`，与 `khaen` 同一目录）；拿不到就是 `None`。
fn current_exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
}

/// 测试实现：永远允许（**只给测试用**；生产路径必须走 [`CliSoundGate`]）。
#[derive(Debug)]
pub struct AlwaysAllowGate;

impl SoundGate for AlwaysAllowGate {
    fn check_blocking(&self) -> Result<(), String> {
        Ok(())
    }
}

/// 退出码判定（T387 前后**语义逐字不变**）：
/// - 0 → 允许；
/// - 非 0（3 = 策略拒绝）→ fail-closed，把它 stdout/stderr 原样带回，不改写、不复述；
/// - 没有输出 → 用带退出码的兜底文案（**不编造**理由）。
fn finish_gate(run: GateRun, command: &str) -> Result<(), String> {
    if run.code == Some(0) {
        return Ok(());
    }
    let mut text = run.stdout.trim().to_string();
    let stderr = run.stderr.trim();
    if !stderr.is_empty() {
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(stderr);
    }
    if text.is_empty() {
        text = format!("{command} 拒绝出声（退出码 {:?}）", run.code);
    }
    Err(text)
}

/// POST /api/speaker-test：校验 + 门禁 + 转发 rt-host test_tone。
pub(crate) async fn speaker_test(State(state): State<Arc<DaemonState>>, body: Body) -> Response {
    let object = match read_json_body(body).await {
        Ok(object) => object,
        Err(error) => return error.into_response(),
    };
    let request = match parse_request(&object) {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    if let Some(error) = gate_error(state.speaker_test().gate_now()) {
        return error.into_response();
    }
    // 出声门禁（工作区规则；T387）：出口按发布件形状解析（khaen dev sound gate，旧部署才退回
    // khaen-sound gate）。fail-closed：查不到就拒绝，不许"因为查不到所以放行"。
    let gate = Arc::clone(state.sound_gate());
    let verdict = tokio::task::spawn_blocking(move || gate.check_blocking()).await;
    let denial = match verdict {
        Ok(Ok(())) => None,
        Ok(Err(reason)) => Some(reason),
        Err(join_error) => Some(format!(
            "出声门禁执行失败（{join_error}）；出于安全默认拒绝出声"
        )),
    };
    if let Some(reason) = denial {
        return ApiError::forbidden("sound_window_closed", reason.clone())
            .with_detail("reason", json!(reason))
            .into_response();
    }
    // daemon 侧忙：校准 job 在跑时不出声（rt-host 自己也会拒绝 busy/cal_busy）。
    let calibration = state.calibration_status();
    if let Some(active_job_id) = calibration.active_job {
        return ApiError::conflict(
            "busy",
            format!(
                "a calibration job is active ({active_job_id}): a speaker test tone would play into a running measurement; wait for it to finish or cancel it"
            ),
        )
        .with_detail("active_job_id", json!(active_job_id))
        .into_response();
    }
    if state.host_link().target() == Target::Process {
        return ApiError::not_wired("not_wired", PROCESS_TARGET_REASON).into_response();
    }
    // T478：实际起测试音前取 FLOW_LOCK，并持有到转发回执返回——合并校准 apply/rollback 与
    // 其他 model 写入口不能在测试音求证/播放窗口内改走流程。门禁/忙/Process 校验都在取锁前，
    // 被拒绝的请求不排队；`/api/speaker-test/stop` 不取锁，任何时刻都能即时停。
    let _flow = crate::calibration::merged_rollback::lock_flow().await;
    let mut payload = json!({
        "op": "test_tone",
        "dac": request.dac,
        "ms": request.ms,
        "kind": request.kind.as_str(),
        "db": f64::from(request.level_db),
        "audible": true,
        "confirm": true,
    });
    if let Some(freq_hz) = request.freq_hz {
        payload["freq_hz"] = json!(freq_hz);
    }
    let link = Arc::clone(state.host_link());
    let reply = tokio::task::spawn_blocking(move || link.call(payload)).await;
    match reply {
        Ok(Ok(WireReply::Success(body))) => (StatusCode::OK, Json(body)).into_response(),
        Ok(Ok(WireReply::Failure {
            code,
            message,
            body,
            ..
        })) => rt_host_error(&code, &message, body, "test_tone").into_response(),
        Ok(Err(error)) => link_error(error).into_response(),
        Err(join_error) => {
            ApiError::internal(format!("speaker test forwarding task failed: {join_error}"))
                .into_response()
        }
    }
}

/// POST /api/speaker-test/stop：幂等转发 rt-host test_tone_stop（停止不受窗口/开关限制）。
pub(crate) async fn speaker_test_stop(State(state): State<Arc<DaemonState>>) -> Response {
    if state.host_link().target() == Target::Process {
        return ApiError::not_wired("not_wired", PROCESS_TARGET_REASON).into_response();
    }
    let link = Arc::clone(state.host_link());
    let reply =
        tokio::task::spawn_blocking(move || link.call(json!({ "op": "test_tone_stop" }))).await;
    match reply {
        Ok(Ok(WireReply::Success(body))) => (StatusCode::OK, Json(body)).into_response(),
        Ok(Ok(WireReply::Failure {
            code,
            message,
            body,
            ..
        })) => rt_host_error(&code, &message, body, "test_tone_stop").into_response(),
        Ok(Err(error)) => link_error(error).into_response(),
        Err(join_error) => ApiError::internal(format!(
            "speaker test stop forwarding task failed: {join_error}"
        ))
        .into_response(),
    }
}

fn gate_error(gate: Gate) -> Option<ApiError> {
    match gate {
        Gate::Open => None,
        Gate::Disabled { reason } => Some(ApiError::not_wired("not_wired", reason)),
        Gate::WindowClosed { spec } => Some(ApiError::new(
            StatusCode::FORBIDDEN,
            "sound_window_closed",
            format!("{WINDOW_CLOSED_REASON} ({WINDOW_ENV}={spec})"),
        )),
        Gate::ClockUnavailable { reason } => Some(ApiError::not_wired(
            "not_wired",
            format!(
                "the sound window is configured but the local wall-clock time is unavailable, so the gate cannot be evaluated: refusing to play (fail-closed): {reason}"
            ),
        )),
    }
}

fn link_error(error: LinkError) -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        crate::host_link::HOST_LINK_UNAVAILABLE,
        error.message,
    )
}

/// rt-host 业务错误 -> M1 错误（§12.2/§12.4：bad_request 400、busy 409、not_applied 503、
/// 未实现 503 not_wired；其余上游错误 502，不伪装成成功）。
fn rt_host_error(code: &str, message: &str, body: Value, op: &str) -> ApiError {
    let error = match code {
        "bad_request" => ApiError::new(StatusCode::BAD_REQUEST, "bad_request", message),
        "busy" | "cal_busy" | "reconfiguring" | "channels_busy" => {
            ApiError::conflict("busy", message)
        }
        "not_applied" => ApiError::not_wired(
            "not_wired",
            format!("the rt-host did not apply the speaker test change ({op}): {message}"),
        ),
        "unsupported" | "unknown_op" | "not_wired" | "not_implemented" => ApiError::not_wired(
            "not_wired",
            format!("the connected rt-host does not support the {op} op ({code}: {message})"),
        ),
        _ => ApiError::new(
            StatusCode::BAD_GATEWAY,
            "upstream_error",
            format!("rt-host rejected {op} with {code}: {message}"),
        ),
    };
    error
        .with_detail("rt_host_code", json!(code))
        .with_detail("rt_host", body)
}

/// 由 main 打印的启动摘要（enabled/window；不打印敏感信息）。
pub fn startup_line(runtime: &SpeakerTestRuntime) -> String {
    format!(
        "khaen-daemon speaker-test enabled={} window={} clock={}",
        runtime.config.enabled(),
        runtime
            .config
            .window()
            .map(|window| window.spec().to_string())
            .unwrap_or_else(|| "-".to_string()),
        runtime.clock_source
    )
}

/// 当前时刻的 RFC3339（服务端来源一致：status 模块的 UTC 口径；仅测试/诊断用）。
pub fn now_rfc3339() -> String {
    status::rfc3339_utc(SystemTime::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    // -----------------------------------------------------------------------
    // 出声门禁出口解析（T387）：候选顺序 / 选中谁 / 退出码映射。
    // 全部离线：resolve 与 runner 都可注入，测试里绝不 spawn 真二进制。
    // -----------------------------------------------------------------------

    /// 临时目录守卫（结束即删；不引任何外部 crate）。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "khaen-daemon-speaker-gate-{tag}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 在临时目录里放一个「可执行」的假二进制：测试只断言「选中了它」，不真的跑它。
    fn fake_binary(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh").expect("write fake binary");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&path).expect("metadata").permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&path, permissions).expect("chmod +x");
        }
        path
    }

    /// 候选顺序：daemon 同目录的 khaen 第一、/opt 固定路径第二、PATH khaen 第三，
    /// 旧 khaen-sound（同目录 → PATH）垫底，参数分别是 dev sound gate / gate。
    #[test]
    fn gate_candidates_put_the_release_shape_first() {
        let exe_dir = Path::new("/opt/khaen/current/bin");
        let candidates = gate_candidates(Some(exe_dir));
        assert_eq!(candidates.len(), 5);
        // 1. daemon 自己所在目录的 khaen（发布件里 khaen 与 khaen-daemon 同 bin/）。
        assert_eq!(candidates[0].0, exe_dir.join("khaen"));
        assert_eq!(candidates[0].1, &["dev", "sound", "gate"][..]);
        // 2. 部署约定的固定安装路径。
        assert_eq!(
            candidates[1].0,
            PathBuf::from("/opt/khaen/current/bin/khaen")
        );
        assert_eq!(candidates[1].1, &["dev", "sound", "gate"][..]);
        // 3. PATH 里的 khaen（裸名字 = 交给 PATH 解析）。
        assert_eq!(candidates[2].0, PathBuf::from("khaen"));
        assert_eq!(candidates[2].1, &["dev", "sound", "gate"][..]);
        // 4. 旧部署：khaen-sound 垫底，参数是旧形状 gate。
        assert_eq!(candidates[3].0, exe_dir.join("khaen-sound"));
        assert_eq!(candidates[3].1, &["gate"][..]);
        assert_eq!(candidates[4].0, PathBuf::from("khaen-sound"));
        assert_eq!(candidates[4].1, &["gate"][..]);
        // 拿不到 exe 目录时少掉同目录的两项，其余顺序不变（仍然 khaen 在 khaen-sound 之前）。
        let without = gate_candidates(None);
        assert_eq!(without.len(), 3);
        assert_eq!(without[0].0, PathBuf::from("/opt/khaen/current/bin/khaen"));
        assert_eq!(without[1].0, PathBuf::from("khaen"));
        assert_eq!(without[2].0, PathBuf::from("khaen-sound"));
    }

    /// 临时目录里的假 khaen：选中的是它，且参数是 `dev sound gate`（不 spawn 它）。
    #[test]
    fn gate_picks_the_fake_khaen_from_the_daemon_directory() {
        let dir = TempDir::new("release-shape");
        let khaen = fake_binary(dir.path(), "khaen");
        let calls = std::cell::RefCell::new(Vec::<(PathBuf, Vec<String>)>::new());
        let runner = |tool: &Path, args: &[&str]| -> Result<GateRun, String> {
            calls.borrow_mut().push((
                tool.to_path_buf(),
                args.iter().map(|arg| (*arg).to_string()).collect(),
            ));
            Ok(GateRun {
                code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        };
        run_gate(Some(dir.path()), &resolve_gate_binary, &runner).expect("退出码 0 = 允许");
        let calls = calls.borrow();
        assert_eq!(calls.len(), 1, "只该跑一次");
        assert_eq!(calls[0].0, khaen, "必须选 daemon 同目录的 khaen");
        assert_eq!(
            calls[0].1,
            ["dev", "sound", "gate"],
            "发布件的参数是 dev sound gate"
        );
    }

    /// 设备 0.2.42 现场（2026-12-14 真机）：`<exe dir>/khaen-sound` 不存在、只有 khaen；
    /// 另有一条手工装在 PATH 里的 khaen-sound（**不属于发布件**）。
    /// 门禁必须走 `khaen dev sound gate`，不许落到那条手工 fallback 上。
    #[test]
    fn gate_does_not_fall_back_to_a_hand_installed_khaen_sound() {
        let dir = TempDir::new("device-0-2-42");
        let exe_dir = dir.path();
        let khaen = fake_binary(exe_dir, "khaen");
        // 模拟设备上的现状：只有 <exe dir>/khaen 与 PATH 的 khaen-sound 存在；
        // /opt 的 khaen、PATH 的 khaen、<exe dir>/khaen-sound 都不存在。
        let resolve = |candidate: &Path| -> Option<PathBuf> {
            let name = candidate.file_name()?.to_str()?;
            let present = match name {
                "khaen" => candidate.parent() == Some(exe_dir),
                "khaen-sound" => candidate.components().count() == 1,
                _ => false,
            };
            if present {
                Some(candidate.to_path_buf())
            } else {
                None
            }
        };
        let calls = std::cell::RefCell::new(Vec::<(PathBuf, Vec<String>)>::new());
        let runner = |tool: &Path, args: &[&str]| -> Result<GateRun, String> {
            calls.borrow_mut().push((
                tool.to_path_buf(),
                args.iter().map(|arg| (*arg).to_string()).collect(),
            ));
            Ok(GateRun {
                code: Some(3),
                stdout: "出声窗口已关闭".to_string(),
                stderr: String::new(),
            })
        };
        let denial = run_gate(Some(exe_dir), &resolve, &runner).expect_err("退出码 3 = 拒绝");
        assert_eq!(denial, "出声窗口已关闭", "3 的输出必须原样带回");
        let calls = calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, khaen, "必须选发布件里的 khaen");
        assert_eq!(calls[0].1, ["dev", "sound", "gate"]);
        assert!(
            !calls[0].0.to_string_lossy().ends_with("khaen-sound"),
            "不许落到手工装的 khaen-sound 上"
        );
    }

    /// 退出码语义逐字不变：0 允许 / 3 拒绝并原样带回输出 / 其它与无退出码一律 fail-closed /
    /// 起不来（spawn 失败）fail-closed。
    #[test]
    fn gate_exit_code_mapping_is_unchanged() {
        let dir = TempDir::new("exit-codes");
        let _khaen = fake_binary(dir.path(), "khaen");
        let exe_dir = dir.path();
        let run_with = |code: Option<i32>, stdout: &str, stderr: &str| -> Result<(), String> {
            let runner = move |_tool: &Path, _args: &[&str]| -> Result<GateRun, String> {
                Ok(GateRun {
                    code,
                    stdout: stdout.to_string(),
                    stderr: stderr.to_string(),
                })
            };
            run_gate(Some(exe_dir), &resolve_gate_binary, &runner)
        };
        // 0 = 允许。
        assert_eq!(run_with(Some(0), "允许", ""), Ok(()));
        // 3 = 策略拒绝：它的输出原样带回（stdout + stderr 的拼接与旧 finish_gate 一致）。
        assert_eq!(
            run_with(Some(3), "出声窗口已关闭", "今日额度用完"),
            Err("出声窗口已关闭 今日额度用完".to_string())
        );
        // 其它非 0 = fail-closed（没有输出时用带退出码的兜底文案，不编造理由）。
        let message = run_with(Some(1), "", "").expect_err("退出码 1 必须拒绝");
        assert!(message.contains("退出码"), "{message}");
        // 没有退出码（被信号杀掉）= fail-closed。
        let message = run_with(None, "", "").expect_err("无退出码必须拒绝");
        assert!(message.contains("退出码"), "{message}");
        // 起不来（spawn 失败）= fail-closed，且要点名是哪个出口。
        let spawn_error = |_tool: &Path, _args: &[&str]| -> Result<GateRun, String> {
            Err("出声门禁不可用（khaen dev sound gate 无法执行：没有那个文件）；出于安全默认拒绝出声"
                .to_string())
        };
        let message = run_gate(Some(exe_dir), &resolve_gate_binary, &spawn_error)
            .expect_err("起不来必须拒绝");
        assert!(message.contains("拒绝出声"), "{message}");
    }

    /// 一个候选都不存在：Err（fail-closed），文案点名发布件的真实形状 `dev sound gate`。
    #[test]
    fn gate_fails_closed_with_the_release_hint_when_nothing_exists() {
        let dir = TempDir::new("missing");
        let none = |_candidate: &Path| -> Option<PathBuf> { None };
        let runner = |_tool: &Path, _args: &[&str]| -> Result<GateRun, String> {
            panic!("一个候选都不存在时绝不许 spawn");
        };
        let message = run_gate(Some(dir.path()), &none, &runner).expect_err("必须 fail-closed");
        assert!(
            message.contains("dev sound gate"),
            "要点名发布件的形状：{message}"
        );
        assert!(
            message.contains("khaen-sound"),
            "要说清旧出口也不再靠谱：{message}"
        );
        assert!(
            message.contains(&dir.path().join("khaen").display().to_string()),
            "要给出应该在哪：{message}"
        );
        // 连 exe 目录都拿不到时，同样点名 dev sound gate。
        let message = run_gate(None, &none, &runner).expect_err("必须 fail-closed");
        assert!(message.contains("dev sound gate"), "{message}");
    }

    /// 旧部署兜底：同目录只有 khaen-sound 时才轮到它，参数仍是旧的 `gate`。
    #[test]
    fn gate_falls_back_to_the_legacy_khaen_sound_only_when_khaen_is_missing() {
        let dir = TempDir::new("legacy");
        let legacy = fake_binary(dir.path(), "khaen-sound");
        // 只认临时目录里的文件（本机/真机可能装了真 khaen，别让测试依赖环境）。
        let resolve = |candidate: &Path| -> Option<PathBuf> {
            if candidate.parent() == Some(dir.path()) && is_executable_file(candidate) {
                Some(candidate.to_path_buf())
            } else {
                None
            }
        };
        let calls = std::cell::RefCell::new(Vec::<(PathBuf, Vec<String>)>::new());
        let runner = |tool: &Path, args: &[&str]| -> Result<GateRun, String> {
            calls.borrow_mut().push((
                tool.to_path_buf(),
                args.iter().map(|arg| (*arg).to_string()).collect(),
            ));
            Ok(GateRun {
                code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        };
        run_gate(Some(dir.path()), &resolve, &runner).expect("旧部署的 gate 允许");
        let calls = calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, legacy);
        assert_eq!(calls[0].1, ["gate"], "旧部署的参数还是 gate");
    }

    fn window(spec: &str) -> SoundWindow {
        SoundWindow::parse(spec).expect("window")
    }

    #[test]
    fn sound_window_parses_multiple_segments_and_boundaries() {
        let window = window("08:30-12:00, 14:30-18:00");
        assert_eq!(
            window.windows(),
            &[(8 * 60 + 30, 12 * 60), (14 * 60 + 30, 18 * 60)]
        );
        // 开始边界含、结束边界不含。
        assert!(!window.contains(8 * 60 + 29));
        assert!(window.contains(8 * 60 + 30));
        assert!(window.contains(11 * 60 + 59));
        assert!(!window.contains(12 * 60));
        assert!(!window.contains(13 * 60));
        assert!(window.contains(14 * 60 + 30));
        assert!(window.contains(17 * 60 + 59));
        assert!(!window.contains(18 * 60));
        assert!(!window.contains(0));
        assert!(!window.contains(23 * 60 + 59));
    }

    #[test]
    fn sound_window_supports_cross_midnight_ranges() {
        let window = window("22:00-06:00");
        assert!(!window.contains(21 * 60 + 59));
        assert!(window.contains(22 * 60));
        assert!(window.contains(23 * 60 + 59));
        assert!(window.contains(0));
        assert!(window.contains(5 * 60 + 59));
        assert!(!window.contains(6 * 60));
        assert!(!window.contains(12 * 60));
    }

    #[test]
    fn sound_window_rejects_malformed_specs() {
        for spec in [
            "",
            "  ",
            "08:30",
            "08:30-",
            "-12:00",
            "24:00-25:00",
            "08:60-09:00",
            "08:30-08:30",
            "08:30-12:00,",
            "08:30-12:00-13:00",
            "aa:bb-12:00",
        ] {
            assert!(
                SoundWindow::parse(spec).is_err(),
                "{spec:?} must be rejected"
            );
        }
        // 宽松：单位数小时 + 异常格式里 '-' 拆出三段会拒绝；'8:30-12:0' 接受（分钟补零不强制）。
        assert!(SoundWindow::parse("8:30-12:00").is_ok());
    }

    #[test]
    fn gate_is_a_pure_function_of_config_and_injected_time() {
        let config = SpeakerTestConfig::parse(Some("on"), Some("08:30-12:00")).expect("config");
        assert_eq!(config.gate_at(Some(8 * 60 + 30)), Gate::Open);
        assert_eq!(
            config.gate_at(Some(12 * 60)),
            Gate::WindowClosed {
                spec: "08:30-12:00".to_string()
            }
        );
        assert_eq!(
            config.gate_at(None),
            Gate::ClockUnavailable {
                reason: "the local wall-clock time is unavailable".to_string()
            }
        );
        // 未启用 -> Disabled（不看窗口/时间）。
        let disabled = SpeakerTestConfig::parse(None, None).expect("config");
        assert!(matches!(
            disabled.gate_at(Some(10 * 60)),
            Gate::Disabled { .. }
        ));
        // 启用且无窗口 -> 永远 Open。
        let open = SpeakerTestConfig::parse(Some("on"), None).expect("config");
        assert_eq!(open.gate_at(None), Gate::Open);
    }

    #[test]
    fn config_parse_is_fail_closed_on_invalid_values() {
        let error = SpeakerTestConfig::parse(Some("nope"), None).expect_err("enabled");
        assert!(matches!(error, ConfigError::InvalidEnabled { .. }));
        let error = SpeakerTestConfig::parse(Some("on"), Some("08:30")).expect_err("window");
        assert!(matches!(error, ConfigError::InvalidWindow { .. }));
        for (raw, expected) in [
            (Some("on"), true),
            (Some("ON"), true),
            (Some("1"), true),
            (Some("true"), true),
            (Some("off"), false),
            (Some("0"), false),
            (Some(""), false),
            (None, false),
        ] {
            let config = SpeakerTestConfig::parse(raw, None).expect("config");
            assert_eq!(config.enabled(), expected, "{raw:?}");
        }
        let disabled = SpeakerTestConfig::parse(Some("off"), None).expect("config");
        assert!(disabled.disabled_reason().contains(ENABLED_ENV));
        assert!(!disabled.disabled_reason().is_empty());
    }

    #[test]
    fn runtime_gate_uses_the_injected_clock() {
        let config = SpeakerTestConfig::parse(Some("on"), Some("08:30-12:00")).expect("config");
        let runtime = SpeakerTestRuntime::with_clock(config.clone(), Arc::new(|| Ok(9 * 60)));
        assert_eq!(runtime.gate_now(), Gate::Open);
        let runtime = SpeakerTestRuntime::with_clock(config.clone(), Arc::new(|| Ok(13 * 60)));
        assert!(matches!(runtime.gate_now(), Gate::WindowClosed { .. }));
        let runtime =
            SpeakerTestRuntime::with_clock(config, Arc::new(|| Err("no clock".to_string())));
        assert!(matches!(runtime.gate_now(), Gate::ClockUnavailable { .. }));
    }

    fn request_object(value: Value) -> Map<String, Value> {
        value.as_object().cloned().expect("object")
    }

    fn valid_request() -> Map<String, Value> {
        request_object(json!({
            "dac": 3,
            "ms": 1000,
            "kind": "sine",
            "freq_hz": 1000,
            "db": -30,
            "audible": true,
            "confirm": true,
        }))
    }

    #[test]
    fn request_parsing_applies_the_documented_defaults_and_ranges() {
        let request = parse_request(&valid_request()).expect("valid");
        assert_eq!(request.dac, 3);
        assert_eq!(request.ms, 1000);
        assert_eq!(request.kind, TestToneKind::Sine);
        assert_eq!(request.level_db, -30.0);
        assert_eq!(request.freq_hz, Some(1000.0));

        // 默认 kind=noise、db=-30；noise 忽略 freq_hz。
        let object = request_object(json!({
            "dac": 0,
            "ms": 500,
            "audible": true,
            "confirm": true,
            "freq_hz": 1000,
        }));
        let request = parse_request(&object).expect("defaults");
        assert_eq!(request.kind, TestToneKind::Noise);
        assert_eq!(request.level_db, DEFAULT_DB);
        assert_eq!(request.freq_hz, None);
        // 边界值合法。
        for (ms, db, dac) in [(500, -60.0, 0), (10_000, -12.0, 21)] {
            let object = request_object(json!({
                "dac": dac,
                "ms": ms,
                "db": db,
                "audible": true,
                "confirm": true,
            }));
            parse_request(&object).expect("boundary");
        }
    }

    #[test]
    fn request_parsing_rejects_missing_confirmation_and_out_of_range_fields() {
        let cases = [
            json!({ "dac": 0, "ms": 1000, "confirm": true }),
            json!({ "dac": 0, "ms": 1000, "audible": true }),
            json!({ "dac": 0, "ms": 1000, "audible": true, "confirm": false }),
            json!({ "dac": 0, "ms": 1000, "audible": true, "confirm": "yes" }),
        ];
        for case in cases {
            let error = parse_request(&request_object(case.clone())).expect_err("confirm");
            assert_eq!(error.status(), StatusCode::BAD_REQUEST, "{case}");
        }
        for case in [
            json!({ "dac": 22, "ms": 1000, "audible": true, "confirm": true }),
            json!({ "dac": -1, "ms": 1000, "audible": true, "confirm": true }),
            json!({ "dac": 1.5, "ms": 1000, "audible": true, "confirm": true }),
            json!({ "dac": 0, "ms": 499, "audible": true, "confirm": true }),
            json!({ "dac": 0, "ms": 10_001, "audible": true, "confirm": true }),
            json!({ "dac": 0, "ms": 1000, "db": -61, "audible": true, "confirm": true }),
            json!({ "dac": 0, "ms": 1000, "db": -11, "audible": true, "confirm": true }),
            json!({ "dac": 0, "ms": 1000, "kind": "square", "audible": true, "confirm": true }),
            json!({ "dac": 0, "ms": 1000, "kind": "sine", "freq_hz": 5, "audible": true, "confirm": true }),
        ] {
            let error = parse_request(&request_object(case.clone())).expect_err("range");
            assert_eq!(error.status(), StatusCode::BAD_REQUEST, "{case}");
        }
        let error = parse_request(&request_object(json!({
            "ms": 1000,
            "audible": true,
            "confirm": true,
        })))
        .expect_err("missing dac");
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn status_projection_reads_socket_status_first() {
        let socket = json!({
            "speaker_test": { "active": true, "dac": 3, "remaining_ms": 420, "kind": "sine" }
        });
        let (status, reason) = project_status(Some(&socket), None, "");
        assert_eq!(reason, None);
        assert_eq!(status["active"], json!(true));
        assert_eq!(status["dac"], json!(3));
        assert_eq!(status["remaining_ms"], json!(420));
        assert_eq!(status["kind"], json!("sine"));
        // 文件来源不参与（socket 优先）。
        let file = json!({ "speaker_test": null });
        let (status, reason) = project_status(Some(&socket), Some(&file), "");
        assert_eq!(reason, None);
        assert_eq!(status["active"], json!(true));
    }

    #[test]
    fn status_projection_keeps_null_when_the_source_cannot_report_it() {
        // socket 模式没有 speaker_test 字段（旧 rt-host）。
        let (status, reason) = project_status(Some(&json!({ "ok": true })), None, "");
        assert_eq!(status["active"], Value::Null);
        assert_eq!(status["dac"], Value::Null);
        assert_eq!(status["remaining_ms"], Value::Null);
        assert_eq!(status["kind"], Value::Null);
        assert!(reason.is_some_and(|reason| reason.contains("does not report")));
        // 文件回退里 speaker_test=null：不编 false。
        let (status, reason) = project_status(None, Some(&json!({ "speaker_test": null })), "");
        assert_eq!(status["active"], Value::Null);
        assert!(reason.is_some_and(|reason| reason.contains("does not fabricate")));
        // 文件里没有字符串；同样 null + 原因。
        let (status, reason) = project_status(None, Some(&json!({ "ok": true })), "");
        assert_eq!(status["active"], Value::Null);
        assert!(reason.is_some_and(|reason| reason.contains("does not fabricate")));
        // 全部不可用（none/process）：null + 传入原因。
        let (status, reason) = project_status(None, None, "no rt-host link");
        assert_eq!(status["active"], Value::Null);
        assert!(reason.is_some_and(|reason| reason.contains("no rt-host link")));
        // 畸形 active 类型：null + 原因（不猜）。
        let (status, reason) = project_status(
            Some(&json!({ "speaker_test": { "active": "yes" } })),
            None,
            "",
        );
        assert_eq!(status["active"], Value::Null);
        assert!(reason.is_some_and(|reason| reason.contains("malformed")));
    }

    #[test]
    fn rt_host_error_mapping_is_stable() {
        let forbidden = |code: &str| rt_host_error(code, "m", json!({}), "test_tone");
        assert_eq!(forbidden("bad_request").status(), StatusCode::BAD_REQUEST);
        assert_eq!(forbidden("bad_request").code(), "bad_request");
        assert_eq!(forbidden("busy").status(), StatusCode::CONFLICT);
        assert_eq!(forbidden("busy").code(), "busy");
        assert_eq!(
            forbidden("not_applied").status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(forbidden("not_applied").code(), "not_wired");
        assert_eq!(
            forbidden("unsupported").status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            forbidden("unknown_op").status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            forbidden("device_unavailable").status(),
            StatusCode::BAD_GATEWAY
        );
        assert_eq!(forbidden("device_unavailable").code(), "upstream_error");
    }
}
