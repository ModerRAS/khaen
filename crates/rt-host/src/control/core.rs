//! 控制协议核心（平台无关）：契约 B 的 op 状态机，不碰 socket、不碰 Runtime。
//!
//! 线程位置：控制服务端的每连接线程持锁调用 [ControlCore::handle_line]（多连接串行化）。
//! 重活（读方案文件、解码、准入、图编译、surface 补丁、回滚重编译）都在控制线程做；
//! 只有"块边界动作"（静音、换图）通过命令通道交给块线程，并等一次性 ack。
//!
//! # 与 host::control::ControlState 的关系
//!
//! 契约 B 的响应形状与错误码以 host 的 ControlState 为权威参考；本核心复用它公开的
//! helper（engine_token/budget_json/format_json/apply_surface_patch/compile_error_to_control），
//! 所以 daemon 下一任务的代理可以把这里的响应原样转发（同一份字段形状）。
//!
//! 差异（如实）：
//! - 这里没有自己的执行器：真正生效要经块线程，所以 commit 的 applied_block 来自块线程回执；
//! - format 两阶段只改控制面编译格式（commit 如实报 device_restart_required=true /
//!   pcm_reconfigured=false）；真正换数据面格式/通道/AES67 输入的是 M3b 热重配
//!   （channels_* op，见 [`super::reconfigure`]）：块线程在块边界换设备/收包/引擎，失败回滚，
//!   进程/PID 不变、实测 gap_ms 如实上报；数据面格式已被热重配改掉后，旧格式的方案草稿
//!   会被块线程如实拒绝（not_applied），旧图基线/回滚历史同时失效（fail-closed 清理）。
//! - status 带快照年龄（age_ms/stale），图信息来自块线程发布的快照（不阻塞块线程）。

use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use khaen_core::plan::PLAN_ABI_MAX;
use khaen_core::rt::{BLOCK_SIZES, SAMPLE_RATES_HZ};
use khaen_core::sha256::sha256;
use khaen_host::admission::{admit, AdmissionLimits};
use khaen_host::control::{
    apply_surface_patch, budget_json, compile_error_to_control, engine_token, error, format_json,
    string_field, ControlError, ControlState, RuntimeMode, MAX_REQUEST_BYTES, NOT_WIRED_OPS,
    NOT_WIRED_SURFACES, PROTOCOL_VERSION, WIRED_OPS, WIRED_SURFACES,
};
use khaen_host::engine::EngineConfig;
use khaen_host::output_stage::{MASTER_VOLUME_MAX_DB, MASTER_VOLUME_MIN_DB};
use khaen_host::plan::Plan;
use khaen_host::runtime::{compile_plan_draft_with_workers, PlanDraft, RuntimeError};
use serde_json::{json, Map, Value};

use crate::app::{DeviceRateReading, RateAssertion, RateProvenance, RateSource};

use super::cal::{CalMode, CalibrationCore, CalibrationSetup, CAL_OPS};
use super::command::{CommandReply, ControlCommand, MASTER_VOLUME_OPS};
use super::reconfigure::{
    shared_tracker, ChannelsCommitEffect, ChannelsConfig, ChannelsState, ReconfigGate,
    SharedReconfigure, CHANNELS_OPS,
};
use super::rt_purity::{RtPurityState, RT_PURITY_OPS};
use super::snapshot::{fault_json, SharedSnapshot};
use super::test_tone::{self, TestToneRequest, TestToneSlot};

/// commit/mute 等块边界动作等一次 ack 的上限。
///
/// 正常块周期是毫秒级；设备缺失期间块循环以 50 ms 小片轮询命令，5 s 足够宽裕。
/// 超时如实回 not_applied（不得假报成功）。
pub const COMMAND_ACK_TIMEOUT: Duration = Duration::from_secs(5);

/// 已生效方案历史上限（与 host ControlState 一致：最近 16 个版本）。
const HISTORY_LIMIT: usize = 16;

// ===========================================================================
// 设备速率只读探测（T392）：控制线程在 status 里限频读 /proc/asound
// ===========================================================================

/// 缓存的有效期：控制线程两次 `/proc` 读之间的最小间隔。
pub const DEVICE_RATE_REFRESH: Duration = Duration::from_secs(1);

/// 设备速率只读探测的共享槽（控制线程读；块线程不碰）。
///
/// 为什么不每次 status 都读 `/proc`：daemon 每秒轮询几次 status，每次读 `/proc/asound` 都是
/// syscall；这里按 [`DEVICE_RATE_REFRESH`] 限频缓存一次结果，**读失败同样缓存**（如实保留
/// “读不到”的结论，不把上一次的成功值当成现在）。结论变化时打**一行**非 RT 日志（不刷屏）。
pub struct DeviceRateProbe {
    /// `KHAEN_ALSA_DEVICE`（只有 `hw:` 写法才能映射到 `/proc/asound` 的 PCM 节点）。
    device: String,
    /// `/proc/asound` 根（非 Linux 为 `None`：没有数据来源，不编）。
    proc_asound: Option<PathBuf>,
    /// 缓存有效期（测试可用 `Duration::ZERO` 强制每次重读）。
    refresh: Duration,
    state: Mutex<RateProbeState>,
}

/// 探测槽的内部状态（只被 [`DeviceRateProbe`] 的短临界区持有）。
#[derive(Debug, Default)]
struct RateProbeState {
    /// 上次真正读 `/proc` 的时刻（`None` = 还没读过）。
    checked_at: Option<Instant>,
    /// 上次探测的事实（与 `checked_at` 同进同出）。
    reading: Option<DeviceRateReading>,
    /// 最近一次“速率结论”的去重键：只有结论变化才再打一行日志。
    logged: Option<RateLogKey>,
    /// 已经打过的结论行数（测试断言“只打一行”；生产不读）。
    log_lines: u64,
    /// 最近一行日志原文（测试断言点名了两个数值/原因）。
    last_log: Option<String>,
}

/// 速率结论（日志去重键）：一致 / 不一致 / 读不到。
#[derive(Debug, Clone, PartialEq, Eq)]
enum RateLogKey {
    /// 设备速率 == 方案速率。
    Asserted(u32),
    /// 不一致（两个数值都在）。
    Mismatch { device: u32, plan: u32 },
    /// 读不到（带原因）。
    Unread(Option<String>),
}

impl DeviceRateProbe {
    /// 新建探测：`proc_asound = None` = 本平台没有 `/proc/asound`（Windows/macOS）。
    pub fn new(device: impl Into<String>, proc_asound: Option<PathBuf>) -> Self {
        Self {
            device: device.into(),
            proc_asound,
            refresh: DEVICE_RATE_REFRESH,
            state: Mutex::new(RateProbeState::default()),
        }
    }

    /// 指定缓存有效期（测试用 `Duration::ZERO` 让每次调用都重读）。
    ///
    /// 只在测试里用：生产路径固定用 [`DEVICE_RATE_REFRESH`]（1 s 限频），所以标 `cfg(test)`——
    /// 否则 Linux 上 `-D warnings` 会把「bin 里从未被调用」判成 dead_code（CI 2026-12-15 红）。
    #[cfg(test)]
    pub fn with_refresh(mut self, refresh: Duration) -> Self {
        self.refresh = refresh;
        self
    }

    /// 探测目标设备名（诊断/日志用）。
    pub fn device(&self) -> &str {
        &self.device
    }

    /// 当前读回（限频；读失败也算一次探测，如实缓存结论）。
    pub fn reading(&self) -> DeviceRateReading {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let fresh = state
            .checked_at
            .is_some_and(|checked_at| checked_at.elapsed() < self.refresh);
        if !fresh {
            state.reading = Some(self.probe_device());
            state.checked_at = Some(Instant::now());
        }
        state.reading.clone().unwrap_or_default()
    }

    /// 当前断言（限频读 `/proc` + 结论变化时打一行非 RT 日志）。
    pub fn assertion(&self, plan_rate: Option<u32>) -> RateAssertion {
        let reading = self.reading();
        // 有读数才谈得上来源；读不到就是“没有来源”，不编。
        let provenance = reading.rate.map(|_| RateProvenance::ProcAsound);
        let assertion = RateAssertion::new(plan_rate, reading.rate, provenance, Some(reading));
        self.log_transition(&assertion);
        assertion
    }

    /// 已经打过的结论行数（测试断言“只打一行”）。
    #[cfg(test)]
    pub fn log_lines(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .log_lines
    }

    /// 最近一行日志原文（测试断言点名了两个数值/原因）。
    #[cfg(test)]
    pub fn last_log(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .last_log
            .clone()
    }

    /// 真的读一次 `/proc`（控制线程；设备名 -> 卡序号 -> 卡的 hw_params/stream0）。
    fn probe_device(&self) -> DeviceRateReading {
        let pcm = crate::app::device_pcm_index(self.device());
        let Some(root) = self.proc_asound.as_deref() else {
            return DeviceRateReading {
                rate: None,
                source: None,
                reason: Some(crate::app::NO_PROC_ASOUND.to_string()),
                card: None,
                pcm,
            };
        };
        if crate::app::parse_alsa_device(self.device()).is_none() {
            return DeviceRateReading {
                rate: None,
                source: None,
                reason: Some(format!(
                    "ALSA device {:?} is not a hw: device name, so it cannot be mapped to one /proc/asound PCM node (read-only probe; no value is invented)",
                    self.device()
                )),
                card: None,
                pcm,
            };
        }
        let cards = crate::app::read_cards_text(root);
        let Some(card) = crate::app::resolve_card_index(self.device(), &cards) else {
            return DeviceRateReading {
                rate: None,
                source: None,
                reason: Some(format!(
                    "ALSA device {:?} is not present in {}/cards (read-only probe; the device is absent or was re-enumerated)",
                    self.device(),
                    root.display()
                )),
                card: None,
                pcm,
            };
        };
        crate::app::read_device_rate(Some(root), card, pcm)
    }

    /// 结论变化时打一行（非 RT：控制线程）。相同结论不重复打，避免 daemon 轮询刷屏。
    fn log_transition(&self, assertion: &RateAssertion) {
        let key = match (assertion.plan_rate, assertion.device_rate) {
            (Some(plan), Some(device)) if plan == device => RateLogKey::Asserted(device),
            (Some(plan), Some(device)) => RateLogKey::Mismatch { device, plan },
            _ => RateLogKey::Unread(assertion.reason().map(str::to_string)),
        };
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.logged.as_ref() == Some(&key) {
            return;
        }
        let source = assertion
            .reading
            .as_ref()
            .and_then(|reading| reading.source)
            .map_or("unknown", RateSource::as_str);
        let node = assertion.reading.as_ref().map_or_else(
            || "unknown PCM".to_string(),
            |reading| match reading.card {
                Some(card) => format!("card{card}/pcm{}p", reading.pcm),
                None => format!("pcm{}p", reading.pcm),
            },
        );
        let line = match &key {
            RateLogKey::Asserted(rate) => format!(
                "khaen-rt-host: device rate readback: {rate} Hz == plan rate (source {source}, {node}, device {}) — the device runs at the plan rate",
                self.device()
            ),
            RateLogKey::Mismatch { device, plan } => format!(
                "khaen-rt-host: device rate readback: {device} Hz != plan {plan} Hz (source {source}, {node}, device {}) — the device is NOT running at the plan rate",
                self.device()
            ),
            RateLogKey::Unread(reason) => format!(
                "khaen-rt-host: device rate readback unavailable (device {}): {}",
                self.device(),
                reason.as_deref().unwrap_or("no reason reported")
            ),
        };
        state.logged = Some(key);
        state.log_lines = state.log_lines.saturating_add(1);
        state.last_log = Some(line.clone());
        drop(state);
        println!("{line}");
    }
}

/// ControlCore 的构造参数。
pub struct ControlCoreConfig {
    /// 数据面执行器格式（进程内固定；初始也是控制面编译格式）。
    pub data_plane_format: EngineConfig,
    /// 准入预算。
    pub limits: AdmissionLimits,
    /// 块边界命令的发送端（块线程持有接收端）。
    pub commands: Sender<ControlCommand>,
    /// 块线程发布快照的共享槽。
    pub snapshot: SharedSnapshot,
    /// 初始运行模式（rt-host 默认 aes67：输出使能，输入源固定 aes67）。
    pub mode: RuntimeMode,
    /// 启动时已 apply 的方案（作为语义界面补丁基线与回滚历史的第一项）。
    pub initial_plan: Option<Plan>,
    /// 启动方案对应的版本号（没有方案时为 0）。
    pub initial_version: u64,
    /// ack 等待上限。
    pub command_timeout: Duration,
    /// 进程内校准装配（T70f-c）：None = 本进程不支持校准（cal_* 全部 unsupported + not_wired）。
    pub calibration: Option<CalibrationSetup>,
    /// 热重配协议上下文（M3b）：None = channels_* 全部 unsupported + not_wired。
    pub channels: Option<ChannelsConfig>,
    /// 热重配追踪器（与块线程桥、状态文件共享同一份；None 时新建一份私有追踪器）。
    pub reconfigure: Option<SharedReconfigure>,
    /// RT 纯度自检槽（与块线程桥共享同一份；None = rt_purity 报 unsupported + 原因）。
    pub rt_purity: Option<Arc<RtPurityState>>,
}

/// T404 content worker 的 opt-in 配置（进程级，只读一次环境变量）。
///
/// 启动 plan 与后续控制面 prepare/commit 必须用同一份配置：启动 plan 走
/// [`crate::control::core::content_worker_config`]，控制核心的新建也读同一份缓存，
/// 避免「启动时单线程、运行期 apply 才起 worker」或反过来的半开状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentWorkerConfig {
    /// 启用的 content helper 数（只允许 0 或 1）。
    pub workers: usize,
    /// helper 绑核目标；workers == 0 时恒为 None。
    pub cpu: Option<u32>,
}

impl ContentWorkerConfig {
    /// 读 `KHAEN_CONTENT_WORKERS` / `KHAEN_CONTENT_WORKER_CPU`（只应在进程启动/测试时调一次）。
    fn from_env() -> Self {
        let env_value = std::env::var("KHAEN_CONTENT_WORKERS").ok();
        let mut workers = ControlCore::content_workers_from_value(env_value.as_deref());
        let cpu_env = std::env::var("KHAEN_CONTENT_WORKER_CPU").ok();
        let cpu = match ControlCore::content_worker_cpu_from_value(cpu_env.as_deref(), workers) {
            Ok(cpu) => cpu,
            Err(message) => {
                eprintln!("khaen-rt-host: {message}; content workers stay disabled");
                workers = 0;
                None
            }
        };
        if workers > 0 {
            eprintln!(
                "khaen-rt-host: content_workers=1 opt-in enabled (experimental; worker pinned to CPU {}; PTP/IRQ impact on that core not yet validated)",
                cpu.unwrap_or(2)
            );
        }
        Self { workers, cpu }
    }
}

/// 进程级 content worker 配置：main 在启动 plan 之前初始化一次，控制核心复用同一份。
pub fn content_worker_config() -> ContentWorkerConfig {
    *CONTENT_WORKER_CONFIG.get_or_init(ContentWorkerConfig::from_env)
}

static CONTENT_WORKER_CONFIG: OnceLock<ContentWorkerConfig> = OnceLock::new();

/// prepare 产出的方案草稿：token、编译好的图、方案对象（生效后成为基线/历史）。
struct DraftPlan {
    /// 确定性 engine_token（版本号 + 文件内容 sha256 前 8 字节）。
    token: String,
    /// 方案版本号；commit 生效后成为 actual_version。
    version: u64,
    /// 方案 graph_id（ABI v3 的 sha256 十六进制串）。
    graph_id: String,
    /// prepare 响应；同 token 重复 prepare 直接返回同一份（幂等）。
    response: Value,
    /// 方案对象：commit 成功后成为 surface 补丁基线与回滚历史条目。
    plan: Plan,
    /// 编译好的图；commit 时移交给块线程的 SlotEngine。
    draft: PlanDraft,
}

/// 格式变更草稿（两阶段；与方案/模式草稿互斥）。
struct FormatDraft {
    token: String,
    version: u64,
    /// 目标控制面编译格式（只允许 sample_rate / block_frames 改变）。
    target: EngineConfig,
    /// prepare 响应；同 token 重复 prepare 返回同一份。
    response: Value,
}

/// 模式变更草稿（两阶段；与方案/格式草稿互斥）。
struct ModeDraft {
    token: String,
    version: u64,
    target: RuntimeMode,
    changed: bool,
    response: Value,
}

/// 一份已生效方案的历史条目（完整方案 + 版本 + graph_id）。
#[derive(Clone)]
struct CommittedPlan {
    version: u64,
    plan: Plan,
}

/// 控制面状态机：唯一执行器在块线程，这里只持有协议状态与"待生效草稿"。
pub struct ControlCore {
    /// 控制面编译格式（format op 可改；初始等于数据面格式）。
    engine_config: EngineConfig,
    /// 数据面执行器格式（进程内固定）。
    data_plane_format: EngineConfig,
    limits: AdmissionLimits,
    /// T404 实验开关（默认 0）：方案编译时启用的 content HF FIR helper 线程数。
    /// 来自进程环境 `KHAEN_CONTENT_WORKERS`（仅 0/1 合法；生产默认单线程）。
    content_workers: usize,
    /// 显式绑核目标（`KHAEN_CONTENT_WORKER_CPU`，默认 2；仅 workers>0 时有效）。
    content_worker_cpu: Option<u32>,
    commands: Sender<ControlCommand>,
    snapshot: SharedSnapshot,
    command_timeout: Duration,
    /// 当前运行模式（off = 输出整链静音；aes67 = 使能，输入源固定 aes67）。
    mode: RuntimeMode,
    /// 已分配/生效的最大方案版本（单调递增；回滚不复用版本号）。
    current_version: u64,
    draft: Option<DraftPlan>,
    pending_format: Option<FormatDraft>,
    pending_mode: Option<ModeDraft>,
    /// 最近一次 commit 生效的方案：语义界面补丁基线。
    base_plan: Option<Plan>,
    /// 已生效方案有限历史（版本升序）。
    history: Vec<CommittedPlan>,
    /// 进程内校准模式（T70f-c）；None = 未接通。
    calibration: Option<CalibrationCore>,
    /// 热重配状态机（M3b）；None = 未接通（channels_* -> unsupported + not_wired）。
    channels: Option<ChannelsState>,
    /// 热重配/校准互斥门（提交在执行时持有；校准 enter 检查）。
    gate: Arc<ReconfigGate>,
    /// cal_enter 之前的 user mute；cal_leave 原样恢复（None = 当前不在校准会话）。
    cal_restore_mute: Option<bool>,
    /// 热重配追踪器（状态/状态文件同一份）。
    reconfigure: SharedReconfigure,
    /// 通道识别测试音会话（SPEAKER-MAPPING P3.5）：块线程只拥有 playback；这里只做会话/状态。
    test_tone: Arc<TestToneSlot>,
    /// RT 纯度自检槽（块线程写、这里读；None = 本进程没接通）。
    rt_purity: Option<Arc<RtPurityState>>,
    /// 设备速率只读探测（T392）：控制线程在 status 里限频读 `/proc/asound`；RT 块路径一行不碰。
    /// None = 本进程没接通（status 如实给 null + 原因）。
    device_rate: Option<Arc<DeviceRateProbe>>,
}

impl std::fmt::Debug for ControlCore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlCore")
            .field("engine_config", &self.engine_config)
            .field("data_plane_format", &self.data_plane_format)
            .field("mode", &self.mode)
            .field("current_version", &self.current_version)
            .field("has_draft", &self.draft.is_some())
            .field("pending_format", &self.pending_format.is_some())
            .field("pending_mode", &self.pending_mode.is_some())
            .field("base_plan", &self.base_plan.is_some())
            .field("history_len", &self.history.len())
            .field(
                "calibration",
                &self.calibration.as_ref().map(|cal| cal.mode().as_str()),
            )
            .field("channels", &self.channels)
            .field("gate_busy", &self.gate.is_busy())
            .field("speaker_test_active", &self.test_tone.active())
            .field("device_rate_probe", &self.device_rate.is_some())
            .field("content_workers", &self.content_workers)
            .finish_non_exhaustive()
    }
}

/// 从请求对象里取字符串字段的同款 helper（复用 host 的实现，错误形状一致）。
fn bad_request(message: impl Into<String>) -> ControlError {
    ControlError::new(error::BAD_REQUEST, message)
}

fn token_invalid(message: impl Into<String>) -> ControlError {
    ControlError::new(error::ENGINE_TOKEN_INVALID, message)
}

fn not_applied(message: impl Into<String>) -> ControlError {
    ControlError::new(error::NOT_APPLIED, message)
}

fn admission_rejected(message: impl Into<String>) -> ControlError {
    ControlError::new(error::ADMISSION_REJECTED, message)
}

/// 测试音忙（稳定码 busy；daemon 映射 HTTP 409）。
fn test_tone_busy(message: impl Into<String>) -> ControlError {
    ControlError::new(test_tone::BUSY, message)
}

/// 草稿编译错误 -> 契约 B 错误码（与 host ControlState 同一映射）。
fn draft_error(err: RuntimeError) -> ControlError {
    match err {
        RuntimeError::Admission(admission) => admission_rejected(format!(
            "plan rejected by admission: {}",
            admission.summary()
        )),
        RuntimeError::Compile(err) => compile_error_to_control(err),
        RuntimeError::Plan(err) => bad_request(format!("cannot decode plan: {err}")),
        other => bad_request(format!("plan cannot be compiled: {other}")),
    }
}

impl ControlCore {
    /// 解析 T404 opt-in 开关值：只有 `1` 启用一个 content helper；`0`/空/缺失/非法均为 0。
    fn content_workers_from_value(raw: Option<&str>) -> usize {
        match raw.map(str::trim) {
            Some("1") => 1,
            Some("0") | Some("") | None => 0,
            Some(other) => {
                eprintln!("khaen-rt-host: KHAEN_CONTENT_WORKERS={other:?} is not 0/1; content workers stay disabled");
                0
            }
        }
    }

    /// 解析 T404 worker 绑核：仅 workers>0 时有效；缺省/空 = CPU2；非法返回错误由调用方关掉 workers。
    fn content_worker_cpu_from_value(
        raw: Option<&str>,
        workers: usize,
    ) -> Result<Option<u32>, String> {
        if workers == 0 {
            return Ok(None);
        }
        match raw.map(str::trim) {
            None | Some("") => Ok(Some(2)),
            Some(value) => value
                .parse::<u32>()
                .map(Some)
                .map_err(|_| format!("KHAEN_CONTENT_WORKER_CPU={value:?} is not a CPU number")),
        }
    }

    /// 新建控制核心。
    pub fn new(config: ControlCoreConfig) -> Self {
        // T404 opt-in：启动 plan 与控制面共用同一份进程级配置（main 已提前初始化）。
        let content = content_worker_config();
        let content_workers = content.workers;
        let content_worker_cpu = content.cpu;
        let initial_plan = config.initial_plan;
        let gate = Arc::new(ReconfigGate::new());
        let reconfigure = config.reconfigure.unwrap_or_else(shared_tracker);
        // 校准核心需要数据面格式与快照槽（与协议核心同一份；工厂里的命令通道在 setup 里）。
        let calibration = config.calibration.map(|setup| {
            CalibrationCore::new(
                setup,
                config.data_plane_format.clone(),
                Arc::clone(&config.snapshot),
                Arc::clone(&gate),
            )
        });
        // 热重配状态机（M3b）：初始配置来自启动时的运行时配置。
        let channels = config.channels.map(|channels| {
            // 每路 mode 的来源跟着启动配置进状态机：channels_status 的 mode_source 要能
            // 说出"adaptive 是缺省给的还是用户配的"（T311e）。
            let mode_sources = channels.input_mode_sources.unwrap_or_default();
            ChannelsState::new(
                channels.config,
                channels.input_source,
                channels.probe,
                Arc::clone(&reconfigure),
                config.limits.clone(),
            )
            .with_input_mode_sources(mode_sources)
        });
        let history = initial_plan
            .as_ref()
            .map(|plan| {
                vec![CommittedPlan {
                    version: config.initial_version,
                    plan: plan.clone(),
                }]
            })
            .unwrap_or_default();
        Self {
            engine_config: config.data_plane_format.clone(),
            data_plane_format: config.data_plane_format,
            limits: config.limits,
            content_workers,
            content_worker_cpu,
            commands: config.commands,
            snapshot: config.snapshot,
            command_timeout: config.command_timeout,
            mode: config.mode,
            current_version: config.initial_version,
            draft: None,
            pending_format: None,
            pending_mode: None,
            base_plan: initial_plan,
            history,
            calibration,
            channels,
            gate,
            cal_restore_mute: None,
            reconfigure,
            test_tone: TestToneSlot::shared(),
            rt_purity: config.rt_purity,
            device_rate: None,
        }
    }

    /// 接上设备速率只读探测（T392）：status 的 `device_rate`/`rate_asserted` 来源之一。
    ///
    /// 只在控制线程里被读（`status` 限频读 `/proc/asound`）；块线程不持有、不调用。
    pub fn with_device_rate(mut self, probe: Arc<DeviceRateProbe>) -> Self {
        self.device_rate = Some(probe);
        self
    }

    /// 测试音会话槽句柄（main 装配状态文件用；与 status.speaker_test 同一份）。
    pub fn test_tone_shared(&self) -> Arc<TestToneSlot> {
        Arc::clone(&self.test_tone)
    }

    /// 重配/校准互斥门句柄（测试/诊断用；提交执行期间被占用）。
    #[cfg(test)]
    pub(crate) fn reconfigure_gate(&self) -> Arc<ReconfigGate> {
        Arc::clone(&self.gate)
    }

    /// 进程退出前收尾：取消并等待进程内校准的测量线程（块线程已停时调用）。
    pub fn shutdown(&mut self) {
        if let Some(calibration) = self.calibration.as_mut() {
            calibration.shutdown();
        }
    }

    /// 处理一行请求，返回一行响应（不含换行）。所有错误都映射成稳定错误对象。
    pub fn handle_line(&mut self, line: &str) -> String {
        match self.dispatch(line) {
            Ok(value) => value.to_string(),
            Err(err) => err.to_json().to_string(),
        }
    }

    /// 下一个方案版本号（准备阶段分配；commit 生效前不消耗）。
    fn next_version(&self) -> u64 {
        self.current_version.saturating_add(1)
    }

    /// 读共享快照（克隆；控制线程允许分配，不阻塞块线程）。
    fn snapshot(&self) -> Option<super::snapshot::RuntimeSnapshot> {
        self.snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 发送一条块边界命令并等一次性 ack（超时/通道关闭如实回 not_applied）。
    fn send(
        &self,
        build: impl FnOnce(Sender<CommandReply>) -> ControlCommand,
    ) -> Result<CommandReply, ControlError> {
        self.send_inner(build).map_err(|(error, _)| error)
    }

    /// [`ControlCore::send`] + "命令是否可能仍会被执行"：
    ///
    /// 只有 ack 超时才可能仍会执行（命令已入队，块线程可能稍后处理）；通道关闭时命令没有
    /// 进入块线程，不会执行。热重配用它决定是否保留"在飞"标记（结果未知要如实 busy）。
    fn send_inner(
        &self,
        build: impl FnOnce(Sender<CommandReply>) -> ControlCommand,
    ) -> Result<CommandReply, (ControlError, bool)> {
        let (ack, replies) = mpsc::channel();
        self.commands.send(build(ack)).map_err(|_| {
            (
                not_applied(
                    "rt-host block loop is not running: control command channel is closed; nothing was applied",
                ),
                false,
            )
        })?;
        match replies.recv_timeout(self.command_timeout) {
            Ok(reply) => Ok(reply),
            Err(RecvTimeoutError::Timeout) => Err((
                not_applied(format!(
                    "rt-host block loop did not acknowledge the block-boundary action within {:?}; nothing is reported as applied",
                    self.command_timeout
                )),
                true,
            )),
            Err(RecvTimeoutError::Disconnected) => Err((
                not_applied(
                    "rt-host block loop stopped before acknowledging the block-boundary action; nothing is reported as applied",
                ),
                false,
            )),
        }
    }

    fn dispatch(&mut self, line: &str) -> Result<Value, ControlError> {
        if line.len() > MAX_REQUEST_BYTES {
            return Err(bad_request(format!(
                "request exceeds {MAX_REQUEST_BYTES} bytes"
            )));
        }
        if line.trim().is_empty() {
            return Err(bad_request("empty request"));
        }
        let value: Value = serde_json::from_str(line)
            .map_err(|err| bad_request(format!("invalid json: {err}")))?;
        let object = value
            .as_object()
            .ok_or_else(|| bad_request("request must be a json object"))?;
        let op = match object.get("op") {
            Some(Value::String(op)) => op.clone(),
            Some(_) => return Err(bad_request("field op must be a string")),
            None => return Err(bad_request("missing field: op")),
        };
        match op.as_str() {
            "status" => Ok(self.status()),
            "mute" => self.mute(object),
            // D-030 软件总音量：块边界生效、范围 −60…0 dB（上限恒为 0）。
            "master_volume" => self.master_volume(object),
            "prepare" => {
                let plan_path = string_field(object, "plan_path")?;
                let plan_sha256 = string_field(object, "plan_sha256")?;
                self.prepare_json(plan_path, plan_sha256)
            }
            "commit" => {
                let engine_token = string_field(object, "engine_token")?;
                self.commit_json(engine_token)
            }
            "abort" => {
                let engine_token = string_field(object, "engine_token")?;
                self.abort_json(engine_token)
            }
            "coeff" => Ok(self.coeff_json()),
            "format" => self.prepare_format_json(object),
            "rollback" => {
                let target = match object.get("target") {
                    Some(Value::Number(number)) => Some(number.as_u64().ok_or_else(|| {
                        bad_request("field target must be a non-negative integer version")
                    })?),
                    Some(Value::Null) | None => None,
                    Some(_) => {
                        return Err(bad_request(
                            "field target must be a non-negative integer version",
                        ))
                    }
                };
                self.rollback_json(target)
            }
            "inspect" => {
                let plan_path = string_field(object, "plan_path")?;
                let plan_sha256 = match object.get("plan_sha256") {
                    Some(Value::String(sha)) => Some(sha.as_str()),
                    Some(_) => return Err(bad_request("field plan_sha256 must be a string")),
                    None => None,
                };
                self.inspect_json(plan_path, plan_sha256)
            }
            "surface" => {
                let surface = string_field(object, "surface")?;
                let data = object.get("data").cloned().unwrap_or_else(|| json!({}));
                self.prepare_surface_json(surface, &data)
            }
            // 进程内校准（T70f-c）：全部经同一控制通道，不新开 socket。
            "cal_status" => self.cal_status(),
            "cal_enter" => self.cal_enter(object),
            "cal_leave" => self.cal_leave(),
            "cal_measure" => self.cal_measure(object, false),
            "cal_remeasure" => self.cal_measure(object, true),
            "cal_solve" => self.cal_solve(object),
            // 热重配（M3b）：同一控制通道，块边界生效（提交走命令通道 + 一次性 ack）。
            "channels_status" => self.channels_status(),
            "channels_prepare" => self.channels_prepare(object),
            "channels_commit" => self.channels_commit_json(object),
            "channels_abort" => self.channels_abort_json(object),
            // RT 纯度自检（T21 / D-037）：调度策略/优先级、mlockall、线程栈、最近一分钟最长阻塞、xrun。
            "rt_purity" => self.rt_purity_json().ok_or_else(Self::rt_purity_not_wired),
            // 通道识别测试音（SPEAKER-MAPPING P3.5 / API v1.2 §12.2）：复用校准播放 seam。
            "test_tone" => self.test_tone_start(object),
            "test_tone_stop" => self.test_tone_stop(),
            other => {
                if let Some((_, reason)) = NOT_WIRED_OPS.iter().find(|(name, _)| *name == other) {
                    Err(ControlError::new(
                        error::UNSUPPORTED,
                        format!("op {other} not wired: {reason}"),
                    ))
                } else {
                    Err(ControlError::new(
                        error::UNKNOWN_OP,
                        format!("unknown op: {other}"),
                    ))
                }
            }
        }
    }

    // ---------------------------------------------------------------
    // 进程内校准（T70f-c）
    // ---------------------------------------------------------------

    /// 校准核心是否接通（None = 本进程不支持，如实报 unsupported）。
    fn calibration_not_wired() -> ControlError {
        ControlError::new(
            error::UNSUPPORTED,
            "calibration ops are not wired in this process: KHAEN_CAL is off (or the calibration setup failed); the calibration channel is not available and no measurement is fabricated",
        )
    }

    fn calibration_mut(&mut self) -> Result<&mut CalibrationCore, ControlError> {
        self.calibration
            .as_mut()
            .ok_or_else(Self::calibration_not_wired)
    }

    fn cal_status(&self) -> Result<Value, ControlError> {
        let cal = self
            .calibration
            .as_ref()
            .ok_or_else(Self::calibration_not_wired)?;
        Ok(cal.status_json())
    }

    fn cal_enter(&mut self, object: &Map<String, Value>) -> Result<Value, ControlError> {
        if self.test_tone.active() {
            return Err(test_tone_busy(
                "a speaker test tone is playing (busy): cal_enter would start a measurement while the output is playing a test tone; call test_tone_stop first",
            ));
        }
        if self.calibration.is_none() {
            return Err(Self::calibration_not_wired());
        }
        // 已经在校准模式：只更新 mic/校验，不重复做块边界过渡（否则会把“进入前静音”
        // 覆盖成当前静音，cal_leave 无法恢复原状态）。
        if self
            .calibration
            .as_ref()
            .is_some_and(|cal| cal.mode() == CalMode::Calibration)
        {
            return self.calibration_mut()?.enter(object);
        }
        // 先在块线程做过渡：记录原 user mute → 暂停 AES67 输入 → 开校准旁路 → 软件静音。
        // 这样 UMIK probe 失败时可以用回执里的 prior_mute 原样回滚。
        let prior_mute = match self.send(|ack| ControlCommand::CalEnter { ack })? {
            CommandReply::CalEntered { prior_mute } => prior_mute,
            CommandReply::Rejected { code, message } => {
                return Err(ControlError::new(code, message));
            }
            other => {
                return Err(not_applied(format!(
                    "cal_enter transition was not applied: the block loop replied with an unexpected receipt: {other:?}"
                )));
            }
        };
        match self.calibration_mut()?.enter(object) {
            Ok(value) => {
                self.cal_restore_mute = Some(prior_mute);
                Ok(value)
            }
            Err(error) => {
                // probe/校验失败：回滚块线程的输入暂停、旁路与静音，保持播放模式。
                let rollback = self.send(|ack| ControlCommand::CalLeave {
                    restore_mute: prior_mute,
                    ack,
                });
                match rollback {
                    Ok(CommandReply::CalLeft { .. }) => Err(error),
                    Ok(CommandReply::Rejected { message, .. }) => Err(ControlError::new(
                        error.code,
                        format!(
                            "{}; additionally the calibration-enter rollback failed: {message}",
                            error.message
                        ),
                    )),
                    Ok(other) => Err(ControlError::new(
                        error.code,
                        format!(
                            "{}; additionally the calibration-enter rollback returned an unexpected receipt: {other:?}",
                            error.message
                        ),
                    )),
                    Err(rollback_error) => Err(ControlError::new(
                        error.code,
                        format!(
                            "{}; additionally the calibration-enter rollback was not acknowledged: {}",
                            error.message, rollback_error.message
                        ),
                    )),
                }
            }
        }
    }

    fn cal_leave(&mut self) -> Result<Value, ControlError> {
        let was_calibration = self
            .calibration
            .as_ref()
            .is_some_and(|cal| cal.mode() == CalMode::Calibration);
        let prior_mute = self.cal_restore_mute.take();
        let mut value = self.calibration_mut()?.leave()?;
        if !was_calibration {
            // 不在校准模式：leave 幂等返回，无需碰块线程输出/输入状态。
            return Ok(value);
        }
        // 原状态缺失是内部状态异常：按 fail-closed 恢复为静音，不擅自解除静音。
        let restore_mute = prior_mute.unwrap_or(true);
        match self.send(|ack| ControlCommand::CalLeave {
            restore_mute,
            ack,
        }) {
            Ok(CommandReply::CalLeft { input_resumed }) => {
                if let Some(object) = value.as_object_mut() {
                    object.insert("prior_mute_restored".to_string(), json!(restore_mute));
                    object.insert("input_resumed".to_string(), json!(input_resumed));
                }
                Ok(value)
            }
            Ok(CommandReply::Rejected { code, message }) => Err(ControlError::new(
                code,
                format!(
                    "calibration mode was left, but restoring the output/input state failed: {message}"
                ),
            )),
            Ok(other) => Err(not_applied(format!(
                "calibration mode was left, but the block loop replied with an unexpected receipt: {other:?}"
            ))),
            Err(error) => Err(ControlError::new(
                error.code,
                format!(
                    "calibration mode was left, but the output/input restore was not acknowledged: {}",
                    error.message
                ),
            )),
        }
    }

    fn cal_measure(
        &mut self,
        object: &Map<String, Value>,
        remeasure: bool,
    ) -> Result<Value, ControlError> {
        self.calibration_mut()?.measure(object, remeasure)
    }

    fn cal_solve(&mut self, object: &Map<String, Value>) -> Result<Value, ControlError> {
        // 求解需要"当前方案"作为映射说明；clone 一小份（方案可 Clone）。
        let plan = self.base_plan.clone();
        self.calibration_mut()?.solve(object, plan.as_ref())
    }
    // ---------------------------------------------------------------
    // 通道识别测试音（SPEAKER-MAPPING P3.5 / API v1.2 §12.2）
    // ---------------------------------------------------------------

    /// 忙检查（已有测试音/校准模式/热重配在飞都拒绝；不排队、不叠加）。
    fn test_tone_busy_now(&self) -> Option<ControlError> {
        if self.test_tone.active() {
            return Some(test_tone_busy(
                "a speaker test tone is already playing (busy): wait for it to finish or call test_tone_stop first",
            ));
        }
        if self.calibration.as_ref().map(CalibrationCore::mode) == Some(CalMode::Calibration) {
            return Some(test_tone_busy(
                "in-process calibration mode is active (cal_busy): a speaker test tone would play into a running measurement; call cal_leave first",
            ));
        }
        if self.gate.is_busy() {
            return Some(test_tone_busy(
                "a reconfiguration/calibration transition is already in progress (busy): retry after it finishes",
            ));
        }
        let tracker = super::reconfigure::lock_tracker(&self.reconfigure);
        if tracker.in_flight_token.is_some() {
            return Some(test_tone_busy(
                "a hot reconfiguration is in flight (busy): the output device may be reconfigured under the test tone; retry after channels_status shows the result",
            ));
        }
        None
    }

    /// test_tone：预渲染整段测试音（只有目标 DAC 非零）经块边界交给块线程，登记成功即返回；
    /// 看门狗在播完后自动 CalPlaybackEnd 恢复节目输出（契约：不得留在播放路径）。
    fn test_tone_start(&mut self, object: &Map<String, Value>) -> Result<Value, ControlError> {
        let request = TestToneRequest::parse(object, &self.data_plane_format)?;
        if let Some(error) = self.test_tone_busy_now() {
            return Err(error);
        }
        let rendered = test_tone::render(&self.data_plane_format, &request)?;
        let total_blocks = match self.send(|ack| ControlCommand::CalPlaybackBegin {
            playback: rendered.playback,
            ack,
        })? {
            CommandReply::CalPlaybackStarted { total_blocks } => total_blocks,
            CommandReply::Rejected { code, message } => {
                return Err(ControlError::new(code, message))
            }
            other => {
                return Err(not_applied(format!(
                    "the speaker test tone was not started: the block loop replied with an unexpected receipt: {other:?}"
                )))
            }
        };
        let (id, progress, cancelled) = self.test_tone.install(
            &request,
            rendered.progress,
            total_blocks,
            self.data_plane_format.block_frames as u64,
            self.data_plane_format.sample_rate,
        );
        test_tone::spawn_auto_stop(
            Arc::clone(&self.test_tone),
            id,
            progress,
            cancelled,
            self.commands.clone(),
            test_tone::auto_stop_timeout(request.ms),
        );
        Ok(json!({
            "ok": true,
            "dac": request.dac,
            "ms": request.ms,
            "kind": request.kind.as_str(),
            "freq_hz": request.freq_hz,
            "level_db": request.level_db,
            "total_blocks": total_blocks,
            "remaining_ms": request.ms,
        }))
    }

    /// test_tone_stop：幂等；有测试音才发块边界 end，没有就如实回 stopped=false。
    fn test_tone_stop(&mut self) -> Result<Value, ControlError> {
        if !self.test_tone.active() {
            return Ok(json!({
                "ok": true,
                "stopped": false,
                "reason": "no speaker test tone is playing (stop is idempotent)",
            }));
        }
        let reply = self.send(|ack| ControlCommand::CalPlaybackEnd { ack });
        self.test_tone.cancel_active();
        match reply {
            Ok(CommandReply::CalPlaybackEnded { was_active }) => Ok(json!({
                "ok": true,
                "stopped": true,
                "was_active": was_active,
            })),
            Ok(CommandReply::Rejected { code, message }) => Err(ControlError::new(code, message)),
            Ok(other) => Err(not_applied(format!(
                "the speaker test tone state was cleared, but the block loop replied with an unexpected receipt: {other:?}"
            ))),
            Err(error) => Err(ControlError::new(
                error::NOT_APPLIED,
                format!(
                    "the speaker test tone state was cleared, but the block loop did not acknowledge the stop ({}); the block loop may keep writing the tail-silence path until the next accepted block-boundary command",
                    error.message
                ),
            )),
        }
    }

    // ---------------------------------------------------------------
    // 热重配（M3b）
    // ---------------------------------------------------------------

    /// channels_* 未接线（测试默认/没有数据面通道上下文）。
    fn channels_not_wired() -> ControlError {
        ControlError::new(
            error::UNSUPPORTED,
            "hot reconfiguration (channels_*) is not wired in this process: there is no data-plane channel context (runtime configuration / device probe); no reconfiguration is fabricated",
        )
    }

    /// 对账 ack 丢失的提交：块线程追踪器里出现结果时采用（成功会同步控制面镜像）。
    fn recover_channels(&mut self) -> Option<super::reconfigure::ReconcileOutcome> {
        let outcome = {
            let channels = self.channels.as_mut()?;
            channels.recover_in_flight()?
        };
        if let Some(effect) = outcome.effect.clone() {
            self.apply_channels_effect(effect);
        }
        Some(outcome)
    }

    /// 把热重配成功后的副作用同步到控制面：数据面格式镜像 + （格式变化时）清旧图基线。
    fn apply_channels_effect(&mut self, effect: ChannelsCommitEffect) {
        let ChannelsCommitEffect {
            format,
            engine_changed,
            ..
        } = effect;
        // 控制面编译格式原先与数据面一致时，跟随数据面新格式；若控制面早已被 format op
        // 改成别的格式（format_mismatch），保持如实的不一致，不偷偷覆盖。
        let was_aligned = self.engine_config == self.data_plane_format;
        self.data_plane_format = format.clone();
        if was_aligned {
            self.engine_config = format;
        }
        if engine_changed {
            // 引擎格式变了：旧格式下编译的方案草稿/图基线/回滚历史全部失效（fail-closed 清理，
            // 不把旧格式的图当成还能用）。
            self.draft = None;
            self.pending_format = None;
            self.pending_mode = None;
            self.base_plan = None;
            self.history.clear();
        }
    }

    fn channels_status(&mut self) -> Result<Value, ControlError> {
        self.recover_channels();
        let snapshot = self.snapshot();
        let channels = self
            .channels
            .as_ref()
            .ok_or_else(Self::channels_not_wired)?;
        Ok(channels.status_json(snapshot.as_ref()))
    }

    fn channels_prepare(&mut self, object: &Map<String, Value>) -> Result<Value, ControlError> {
        self.recover_channels();
        // `op` 是协议信封字段，不是 channels 配置字段（其余未知字段仍按拼错拒绝）。
        let mut fields = object.clone();
        fields.remove("op");
        let channels = self
            .channels
            .as_mut()
            .ok_or_else(Self::channels_not_wired)?;
        channels.prepare(&fields)
    }

    /// channels_commit 的 token 字段（契约写 `token`；兼容 `engine_token` 别名）。
    fn channels_request_token(object: &Map<String, Value>) -> Result<String, ControlError> {
        match object.get("token").or_else(|| object.get("engine_token")) {
            Some(Value::String(token)) => Ok(token.clone()),
            Some(_) => Err(bad_request("field token must be a string")),
            None => Err(bad_request("missing field: token")),
        }
    }

    /// channels_commit：块边界执行热重配（单活动；幂等 token；失败如实回滚）。
    fn channels_commit_json(&mut self, object: &Map<String, Value>) -> Result<Value, ControlError> {
        let token = Self::channels_request_token(object)?;
        // 先对账可能丢失的 ack（同一 token 的结果可直接原样重放）。
        if let Some(outcome) = self.recover_channels() {
            if outcome.token == token {
                return Ok(outcome.response);
            }
        }
        if self.channels.is_none() {
            return Err(Self::channels_not_wired());
        }
        // 与 T70f-c 互斥：校准模式中提交会换设备/格式，直接拒绝。
        if self.calibration.as_ref().map(CalibrationCore::mode) == Some(CalMode::Calibration) {
            return Err(ControlError::new(
                super::cal::error::BUSY,
                "in-process calibration mode is active (cal_busy): channels_commit would reconfigure the output device under a calibration session; call cal_leave first",
            ));
        }
        // 与测试音互斥（SPEAKER-MAPPING P3.5）：测试音在播时换设备会打断/爆音。
        if self.test_tone.active() {
            return Err(test_tone_busy(
                "a speaker test tone is playing (busy): channels_commit would reconfigure the output device under it; call test_tone_stop first",
            ));
        }
        // 幂等重放 / 单活动。
        {
            let channels = self.channels.as_ref().expect("checked above");
            if let Some(response) = channels.last_committed_replay(&token) {
                return Ok(response);
            }
            if channels.in_flight().is_some() {
                return Err(ControlError::new(
                    super::reconfigure::error::CHANNELS_BUSY,
                    "another channels commit is in flight (or its acknowledgement was lost): wait for channels_status to show the result before committing again",
                ));
            }
        }
        let (draft, probe) = {
            let channels = self.channels.as_mut().expect("checked above");
            let draft = channels.take_draft(&token)?;
            let probe = channels.probe();
            (draft, probe)
        };
        if !draft.changed {
            let response = self
                .channels
                .as_mut()
                .expect("checked above")
                .finish_noop(draft);
            return Ok(response);
        }
        if !self.gate.enter() {
            return Err(ControlError::new(
                super::reconfigure::error::CHANNELS_BUSY,
                "a reconfiguration/calibration transition is already in progress",
            ));
        }
        if let Err(error) = self
            .channels
            .as_mut()
            .expect("checked above")
            .begin_commit(&draft.token)
        {
            self.gate.leave();
            return Err(error);
        }
        let command_token = draft.token.clone();
        let command_config = draft.config.clone();
        let reply = self.send_inner(move |ack| ControlCommand::Reconfigure {
            token: command_token,
            config: Box::new(command_config),
            plan: None,
            probe,
            ack,
        });
        self.gate.leave();
        match reply {
            Ok(CommandReply::Reconfigured { done, gap_ms }) => {
                let (response, effect) = self
                    .channels
                    .as_mut()
                    .expect("checked above")
                    .finish_success(&draft, &done, gap_ms);
                self.apply_channels_effect(effect);
                Ok(response)
            }
            Ok(CommandReply::ReconfigureFailed { failure, gap_ms }) => {
                let response = self
                    .channels
                    .as_mut()
                    .expect("checked above")
                    .finish_failure(&failure, Some(gap_ms));
                Ok(response)
            }
            Ok(other) => {
                self.channels
                    .as_mut()
                    .expect("checked above")
                    .abandon_in_flight();
                Err(unexpected_reply(other))
            }
            Err((error, may_still_execute)) => {
                // ack 超时：命令可能仍会被块线程执行，保留在飞标记（结果未知 -> busy，
                // 后续请求会先用追踪器对账）；通道关闭：命令没送出去，直接释放。
                if !may_still_execute {
                    if let Some(channels) = self.channels.as_mut() {
                        channels.abandon_in_flight();
                    }
                }
                Err(error)
            }
        }
    }

    fn channels_abort_json(&mut self, object: &Map<String, Value>) -> Result<Value, ControlError> {
        let token = Self::channels_request_token(object)?;
        self.recover_channels();
        let channels = self
            .channels
            .as_mut()
            .ok_or_else(Self::channels_not_wired)?;
        channels.abort(&token)
    }

    /// status.wired：本进程实际接通的 op（校准接通时才列 cal_*）。
    fn wired_ops(&self) -> Vec<&'static str> {
        let mut wired: Vec<&'static str> = WIRED_OPS.to_vec();
        // master_volume 是 rt-host 控制协议的加法 op（host 的进程内 ControlState 没有输出级，
        // 所以它不放进 khaen_host::control::WIRED_OPS，避免在 process 目标下假报能力）。
        wired.extend_from_slice(MASTER_VOLUME_OPS);
        if self.calibration.is_some() {
            wired.extend_from_slice(&CAL_OPS);
        }
        if self.channels.is_some() {
            wired.extend_from_slice(CHANNELS_OPS);
        }
        wired.extend_from_slice(test_tone::TEST_TONE_OPS);
        if self.rt_purity.is_some() {
            wired.extend_from_slice(RT_PURITY_OPS);
        }
        wired
    }

    /// status.not_wired：未接通的 op + 原因（校准关闭时 cal_* 全部列进去）。
    fn not_wired_json(&self) -> Value {
        let mut entries: Vec<Value> = NOT_WIRED_OPS
            .iter()
            .map(|(op, reason)| json!({ "op": op, "reason": reason }))
            .collect();
        if self.calibration.is_none() {
            for op in CAL_OPS {
                entries.push(json!({
                    "op": op,
                    "reason": "calibration is not wired in this process: KHAEN_CAL is off (or the calibration setup failed); the op is unavailable and no measurement is fabricated",
                }));
            }
        }
        if self.channels.is_none() {
            for op in CHANNELS_OPS {
                entries.push(json!({
                    "op": op,
                    "reason": "hot reconfiguration is not wired in this process: there is no data-plane channel context (no runtime configuration/device probe); the op is unavailable and no reconfiguration is fabricated",
                }));
            }
        }
        if self.rt_purity.is_none() {
            for op in RT_PURITY_OPS {
                entries.push(json!({
                    "op": op,
                    "reason": "the RT purity self-check is not wired in this process: the control channel does not own the block-loop probe (rt_purity stays unavailable and no timing numbers are fabricated)",
                }));
            }
        }
        Value::Array(entries)
    }

    /// status.calibration 摘要（关闭时给出原因，不假装 enabled）。
    fn calibration_json(&self) -> Value {
        match &self.calibration {
            Some(cal) => cal.status_json(),
            None => json!({
                "ok": true,
                "enabled": false,
                "mode": "playback",
                "simulated": false,
                "engine": Value::Null,
                "real_capture": false,
                "reasons": {
                    "enabled": "calibration is not wired in this process (KHAEN_CAL is off or the calibration setup failed)",
                },
            }),
        }
    }

    /// rt_purity 是否接通（None = 本进程没有块线程探针槽，如实 unsupported 而不是编数）。
    fn rt_purity_not_wired() -> ControlError {
        ControlError::new(
            error::UNSUPPORTED,
            "rt_purity is not wired in this process: the control channel has no block-loop probe slot; the op is unavailable and no timing numbers are fabricated",
        )
    }

    /// rt_purity：音频线程自检（调度策略/优先级、mlockall、线程栈、最近一分钟最长阻塞、xrun）。
    ///
    /// 数值来源全部是实测：调度/内存锁在 Linux 读 /proc（其它平台返回 supported=false + 原因），
    /// 块时长由块线程每块写原子量，xrun 来自块线程发布的运行时快照；没有数据就是 null + reasons。
    fn rt_purity_json(&self) -> Option<Value> {
        let purity = self.rt_purity.as_ref()?;
        let xruns = match self.snapshot() {
            Some(snapshot) => super::rt_purity::XrunCounts {
                output: Some(snapshot.status.output.xruns),
                input_underruns: Some(snapshot.status.input.underruns),
                output_errors: Some(snapshot.status.output_errors),
            },
            None => super::rt_purity::XrunCounts::default(),
        };
        Some(purity.report(xruns))
    }

    /// status.reconfigure：热重配追踪器（generation/last_gap_ms/last_result/在飞）。
    fn reconfigure_json(&self) -> Value {
        let tracker = super::reconfigure::lock_tracker(&self.reconfigure);
        tracker.status_json()
    }

    // ---------------------------------------------------------------
    // status / coeff
    // ---------------------------------------------------------------

    /// status.format 的输出编码。
    ///
    /// rt-host 的 ALSA 输出后端固定把内部 f32 帧编码成 S24_3LE（见 host::alsa_backend）；
    /// 这是数据面真实的线格式，不是从设备回读的“协商结果”。设备缺失时仍描述运行时会用的编码，
    /// 但设备是否真的以该格式打开由 device/rate 字段另行如实上报。
    fn status_format_json(config: &EngineConfig) -> Value {
        let mut format = format_json(config);
        if let Some(object) = format.as_object_mut() {
            object.insert("encoding".to_string(), json!("S24_3LE"));
        }
        format
    }

    /// 运行态/安全状态的审计（T47）：在自报 status 时按**变化**留痕。
    ///
    /// 为什么在这里：`runtime_state` 的迁移发生在 khaen-host 的运行时（不在本次授权改动的文件里），
    /// rt-host 只能在自报状态时看到它；daemon 每秒轮询几次 status，所以迁移后 1 s 内就会留下一条
    /// `source=safety:fault` / `source=safety:recover` 的记录。只记**故障类**迁移：用户静音/
    /// 保护静音的“谁改的”已经在请求点（control:mute / startup / calibration / commit_mode /
    /// channels_commit）各记了一条，这里重复记只会刷屏。
    fn audit_runtime_state(runtime_state: &str) {
        static LAST: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
        let mut last = LAST.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if last.as_deref() == Some(runtime_state) {
            return;
        }
        let previous = last.clone();
        *last = Some(runtime_state.to_string());
        drop(last);
        match (previous.as_deref(), runtime_state) {
            (Some("faulted"), recovered) if recovered != "faulted" => crate::mute_audit(
                "safety:recover",
                None,
                Some(false),
                "the latched safety fault was cleared; output audibility now follows the user mute switch again",
                &[("runtime_state", recovered.to_string())],
            ),
            (_, "faulted") => crate::mute_audit(
                "safety:fault",
                None,
                Some(true),
                "the engine entered fail-closed safe mode (output muted, last-good graph kept) after a fault",
                &[("runtime_state", "faulted".to_string())],
            ),
            _ => {}
        }
    }

    /// 设备速率断言（T392）：**设备监督器接线时保持它的口径**（`device_rate` 有值即接线），
    /// 未接线时走控制线程的只读 `/proc/asound` 探测；两边都读不到就是 `None` + 原因，不编。
    fn rate_assertion(
        &self,
        plan_rate: Option<u32>,
        supervisor: Option<(u32, bool)>,
    ) -> RateAssertion {
        if let Some((device_rate, asserted)) = supervisor {
            let mut assertion = RateAssertion::new(
                plan_rate,
                Some(device_rate),
                Some(RateProvenance::DeviceSupervisor),
                None,
            );
            // 监督器的 asserted 更严（要连续稳定回读才断言）：接线时以它为准。
            assertion.asserted = asserted;
            return assertion;
        }
        match self.device_rate.as_ref() {
            Some(probe) => probe.assertion(plan_rate),
            None => RateAssertion::new(plan_rate, None, None, None),
        }
    }

    fn status(&self) -> Value {
        let Some(snapshot) = self.snapshot() else {
            let mut reasons = Map::new();
            reasons.insert(
                "snapshot".to_string(),
                json!("the control channel is up before the block loop published its first runtime snapshot; retry status"),
            );
            // T392：还没快照 = 方案速率未知；设备速率仍可如实回读（读到就给读数，读不到给原因）。
            let rate = self.rate_assertion(None, None);
            if rate.device_rate.is_none() {
                reasons.insert("device_rate".to_string(), json!(device_rate_reason(&rate)));
            }
            return json!({
                "ok": true,
                "protocol_version": PROTOCOL_VERSION,
                "plan_abi_max": PLAN_ABI_MAX,
                "runtime_state": "starting",
                "graph_id": Value::Null,
                "epoch": Value::Null,
                "blocks": Value::Null,
                "xruns": Value::Null,
                "underruns": Value::Null,
                "faults": Value::Null,
                "silent": Value::Null,
                "mute": Value::Null,
                "master_volume_db": Value::Null,
                "master_volume_applied_block": Value::Null,
                "safe_mode": Value::Null,
                "actual_version": Value::Null,
                "mode": self.mode.as_str(),
                "readback": ControlState::plan_readback_json(self.base_plan.as_ref()),
                "format": Self::status_format_json(&self.engine_config),
                "control_format": Self::status_format_json(&self.engine_config),
                "format_mismatch": false,
                "device_restart_required": false,
                "switch_pending": Value::Null,
                "plan_rate": Value::Null,
                "device_rate": rate.device_rate,
                "rate_asserted": rate.asserted,
                "rate_mismatch": rate.mismatch_json(),
                "rate_readback": rate.readback_json(),
                "last_error": Value::Null,
                "fault": Value::Null,
                "output_errors": Value::Null,
                "output_started": Value::Null,
                "device": Value::Null,
                "device_state": Value::Null,
                "absent_since": Value::Null,
                "reopen_attempts": Value::Null,
                "last_device_error": Value::Null,
                "wired": self.wired_ops(),
                "not_wired": self.not_wired_json(),
                "calibration": self.calibration_json(),
                "reconfigure": self.reconfigure_json(),
                "speaker_test": self.test_tone.status_json(),
                "surfaces": surfaces_json(),
                "surface_reasons": surface_reasons_json(),
                "age_ms": Value::Null,
                "stale": Value::Null,
                "snapshot_interval_ms": Value::Null,
                "reasons": reasons,
                "notes": notes_json(),
            });
        };
        let status = &snapshot.status;
        Self::audit_runtime_state(status.state.as_str());
        let graph = &status.graph;
        let lifecycle = &snapshot.lifecycle;
        let format_mismatch = self.engine_config != self.data_plane_format;
        let silent = status.muted || status.state.requires_mute() || lifecycle.is_absent();
        let safe_mode = status.state.requires_mute() || lifecycle.is_absent();
        let mut reasons = Map::new();
        if graph.graph_id.is_none() {
            reasons.insert(
                "graph_id".to_string(),
                json!("no plan applied to the running engine yet: prepare + commit a plan; the graph switches at the next block boundary"),
            );
        }
        if graph.epoch.is_none() {
            reasons.insert(
                "epoch".to_string(),
                json!("no graph switch has taken effect yet; epoch counts applied plan switches"),
            );
        }
        if graph.version.is_none() {
            reasons.insert(
                "actual_version".to_string(),
                json!("no plan applied to the running engine yet; actual_version is the version of the running graph"),
            );
        }
        if silent && !status.muted {
            reasons.insert(
                "silent".to_string(),
                json!("output is silent because the safety/device state requires mute; the user mute flag is separate"),
            );
        }
        if format_mismatch {
            reasons.insert(
                "device_restart_required".to_string(),
                json!("the control-plane compile format was changed via the format op and differs from the running data-plane format; use channels_prepare/channels_commit to hot-reconfigure the data plane (the process/PID stays up), then the control-plane compile format follows it, or commit a format matching the running data plane"),
            );
        }
        if lifecycle.is_absent() {
            reasons.insert(
                "safe_mode".to_string(),
                json!("output device is absent: the block loop is fail-closed (no blocks run, nothing is written to the device) and retries the device with backoff; the process stays up"),
            );
        }
        let device = &status.device;
        // T392：设备实际播放速率回读。设备监督器接线时以它的口径为准；未接线时控制线程限频读
        // `/proc/asound`（hw_params 优先、stream0 兜底）。读不到 = null/false + 原因，不编。
        let rate = self.rate_assertion(
            Some(status.plan_rate),
            status.device_rate.map(|rate| (rate, status.rate_asserted)),
        );
        if rate.device_rate.is_none() {
            reasons.insert("device_rate".to_string(), json!(device_rate_reason(&rate)));
        }
        if let Some(mismatch) = rate.mismatch {
            reasons.insert(
                "rate_asserted".to_string(),
                json!(format!(
                    "rt-host read the device rate as {} Hz while the plan requires {} Hz: the device really runs at a different rate (device_rate={} differs from plan_rate={})",
                    mismatch.device, mismatch.plan, mismatch.device, mismatch.plan
                )),
            );
        }
        json!({
            "ok": true,
            "protocol_version": PROTOCOL_VERSION,
                "plan_abi_max": PLAN_ABI_MAX,
            "runtime_state": status.state.as_str(),
            "graph_id": graph.graph_id,
            "epoch": graph.epoch,
            "blocks": status.blocks,
            "xruns": status.output.xruns,
            "underruns": status.input.underruns,
            "faults": snapshot.faults,
            "silent": silent,
            "mute": status.muted,
            // D-030 软件总音量：当前生效值（dB，恒在 [−60, 0]）与生效块号。
            "master_volume_db": status.output_stage.master_volume_db,
            "master_volume_requested_db": status.output_stage.master_volume_requested_db,
            "master_volume_gain": status.output_stage.master_volume_gain,
            "master_volume_applied_block": status.output_stage.master_volume_applied_block,
            "master_volume_silent": status.output_stage.master_volume_gain == 0.0,
            "master_volume_mute_floor_db": MASTER_VOLUME_MIN_DB,
            "master_volume_limit_db": MASTER_VOLUME_MAX_DB,
            "program_mute": status.output_stage.program_mute_applied,
            "calibration_bypass": status.output_stage.calibration_bypass,
            "input_paused": status.input_paused,
            "safe_mode": safe_mode,
            "actual_version": graph.version,
            "mode": self.mode.as_str(),
            "readback": ControlState::plan_readback_json(self.base_plan.as_ref()),
            "format": Self::status_format_json(&snapshot.format),
            "control_format": Self::status_format_json(&self.engine_config),
            "format_mismatch": format_mismatch,
            "device_restart_required": format_mismatch,
            "switch_pending": status.switch_pending,
            "plan_rate": status.plan_rate,
            "device_rate": rate.device_rate,
            "rate_asserted": rate.asserted,
            "rate_mismatch": rate.mismatch_json(),
            "rate_readback": rate.readback_json(),
            "last_error": status.last_error,
            "fault": status.fault.as_ref().map(fault_json),
            "output_errors": status.output_errors,
            "output_started": status.output_started,
            "input": {
                "packets": status.input.packets,
                "frames_filled": status.input.frames_filled,
                "lost": status.input.lost,
                "lost_sequence": status.input.lost_sequence,
                "late": status.input.late,
                "reanchors": status.input.reanchors,
                "underruns": status.input.underruns,
                "overruns": status.input.overruns,
                "malformed": status.input.malformed,
                "jitter_fill": status.input.jitter_fill,
                "ssrc": status.input.ssrc,
                // T322：单流聚合视图也给重排/写回口径，和 input_streams[].stats 一致。
                "write_behind_accepted": status.input.write_behind_accepted,
                "reorder_depth_max_pkts": status.input.reorder_depth_max_pkts,
                "reorder_depth_max_ms": status.input.reorder_depth_max_ms,
                "write_behind_window_ms": status.input.write_behind_window_ms,
                "read_cursor_lag_ms": status.input.read_cursor_lag_ms,
                "reorder_absorbed_ms": status.input.reorder_absorbed_ms,
                "ring_mode": status.input.ring_mode.name(),
                "session_index": status.input.session_index,
            },
            "output": {
                "xruns": status.output.xruns,
                "blocks_written": status.output.blocks_written,
                "bytes_written": status.output.bytes_written,
            },
            "receiver": {
                "packets_received": status.receiver.packets_received,
                "bytes_received": status.receiver.bytes_received,
                "queue_full_drops": status.receiver.queue_full_drops,
                "recv_errors": status.receiver.recv_errors,
                "running": status.receiver.running,
            },
            "device": {
                "state": device.state.as_str(),
                "plan_rate": device.plan_rate,
                "device_rate": device.device_rate,
                "rate_asserted": device.rate_asserted,
                "last_error": device.last_error.as_ref().map(|err| err.code.as_str()),
                "attempts": device.attempts,
                "since_ms": device.since_ms,
            },
            "device_state": if lifecycle.is_absent() { "absent" } else { "present" },
            "absent_since": lifecycle.absent_since_ms(),
            "reopen_attempts": lifecycle.reopen_attempts(),
            "last_device_error": lifecycle.last_device_error(),
            "wired": self.wired_ops(),
            "not_wired": self.not_wired_json(),
            "calibration": self.calibration_json(),
            "reconfigure": self.reconfigure_json(),
            "speaker_test": self.test_tone.status_json(),
            "surfaces": surfaces_json(),
            "surface_reasons": surface_reasons_json(),
            "age_ms": snapshot.age_ms(),
            "stale": snapshot.stale(),
            "snapshot_interval_ms": snapshot.publish_period_ms,
            "reasons": reasons,
            "notes": notes_json(),
        })
    }

    /// 当前系数/图版本（coeff）：只报快照里真实存在的值，没有就 null + reasons，不编数。
    pub fn coeff_json(&self) -> Value {
        let snapshot = self.snapshot();
        let mut reasons = Map::new();
        let (version, graph_id, applied_block, age_ms) = match &snapshot {
            Some(snapshot) => {
                let graph = &snapshot.status.graph;
                (
                    graph.version,
                    graph.graph_id.clone(),
                    graph.applied_block,
                    json!(snapshot.age_ms()),
                )
            }
            None => (None, None, None, Value::Null),
        };
        if version.is_some() {
            reasons.insert(
                "last_good_version".to_string(),
                json!("whole-plan switching only: the running graph is the last good version; coefficient-level revisions land with T22"),
            );
        } else {
            reasons.insert(
                "version".to_string(),
                json!("no plan applied to the running engine yet: prepare + commit, then run one block; the graph switches at the next block boundary"),
            );
            reasons.insert(
                "last_good_version".to_string(),
                json!("no graph has been applied yet, so there is no last-good version"),
            );
            reasons.insert("graph_id".to_string(), json!("no plan applied yet"));
            reasons.insert(
                "applied_block".to_string(),
                json!("no plan applied yet; applied_block is the block where the running graph took over"),
            );
        }
        if snapshot.is_none() {
            reasons.insert(
                "snapshot".to_string(),
                json!("the block loop has not published a runtime snapshot yet"),
            );
        }
        let available_versions: Vec<u64> = self.history.iter().map(|entry| entry.version).collect();
        json!({
            "ok": true,
            "version": version,
            "last_good_version": version,
            "graph_id": graph_id,
            "applied_block": applied_block,
            "available_versions": available_versions,
            "age_ms": age_ms,
            "reasons": reasons,
        })
    }

    // ---------------------------------------------------------------
    // mute / mode
    // ---------------------------------------------------------------

    fn mute(&mut self, object: &Map<String, Value>) -> Result<Value, ControlError> {
        let mute = match object.get("mute") {
            Some(Value::Bool(mute)) => *mute,
            Some(_) => return Err(bad_request("field mute must be a boolean")),
            None => return Err(bad_request("missing field: mute")),
        };
        let reply = self.send(|ack| ControlCommand::Mute { mute, ack })?;
        let mut response = match reply {
            CommandReply::Mute {
                mute,
                applied_block,
                idempotent,
            } => {
                // T47：静音**真的变化**才留痕（source=control:mute）；幂等重压不记。
                // 这样"谁把静音改回去了"在 journal 里能直接 grep 到调用点。
                if !idempotent {
                    crate::mute_audit(
                        "control:mute",
                        Some(!mute),
                        Some(mute),
                        "control-plane mute op (POST /api/mute -> daemon -> rt-host); takes effect at the next block boundary",
                        &[("applied_block", applied_block.to_string())],
                    );
                }
                json!({
                    "ok": true,
                    "mute": mute,
                    "applied_block": applied_block,
                    "idempotent": idempotent,
                })
            }
            other => return Err(unexpected_reply(other)),
        };
        // 安全约束（SPEAKER-MAPPING P3.5）：/api/mute 必须能立即打断测试音。测试音走校准
        // 播放路径（用户静音标志不影响它），所以静音生效后在这里显式结束播放。
        if mute && self.test_tone.active() {
            match self.send(|ack| ControlCommand::CalPlaybackEnd { ack }) {
                Ok(CommandReply::CalPlaybackEnded { .. }) => {
                    self.test_tone.cancel_active();
                    response["speaker_test_stopped"] = json!(true);
                }
                Ok(other) => return Err(unexpected_reply(other)),
                Err(error) => {
                    return Err(ControlError::new(
                        error::NOT_APPLIED,
                        format!(
                            "mute is applied, but the speaker test tone could not be ended ({}); status still reports the tone so a stop can be retried",
                            error.message
                        ),
                    ))
                }
            }
        }
        Ok(response)
    }

    // ---------------------------------------------------------------
    // master_volume（D-030 软件总音量）
    // ---------------------------------------------------------------

    /// 软件总音量（D-030）：控制线程只做范围校验，生效在块线程的输出级（保护之后、静音之前）。
    ///
    /// 硬约束：范围 −60…0 dB，**上限恒为 0**（软件内只减不增，任何路径不得产生 >0 dB 总增益）；
    /// −60 dB 及以下视作静音。越界请求显式拒绝（bad_request，点名 `db` 与范围），不静默钳制——
    /// 钳制只是输出级里的最后防线。
    fn master_volume(&mut self, object: &Map<String, Value>) -> Result<Value, ControlError> {
        let range = "field db must be a number within [-60, 0] dB";
        let db = match object.get("db") {
            Some(Value::Number(number)) => number.as_f64().ok_or_else(|| bad_request(range))?,
            Some(_) => return Err(bad_request(range)),
            None => return Err(bad_request("missing field: db")),
        };
        if !db.is_finite() {
            return Err(bad_request(
                "field db must be a finite number within [-60, 0] dB",
            ));
        }
        if db > f64::from(MASTER_VOLUME_MAX_DB) || db < f64::from(MASTER_VOLUME_MIN_DB) {
            return Err(bad_request(format!(
                "field db is {db} dB, outside the allowed range [-60, 0] dB: the software master volume never boosts above 0 dB (D-030), and -60 dB is the mute floor"
            )));
        }
        let reply = self.send(|ack| ControlCommand::MasterVolume { db: db as f32, ack })?;
        match reply {
            CommandReply::MasterVolume {
                previous_db,
                db,
                applied_block,
                idempotent,
            } => Ok(json!({
                "ok": true,
                "op": "master_volume",
                "previous_db": previous_db,
                "db": db,
                "applied_block": applied_block,
                "idempotent": idempotent,
                "limit_db": MASTER_VOLUME_MAX_DB,
                "mute_floor_db": MASTER_VOLUME_MIN_DB,
                "applies_to": "software master volume (output stage: after protection/DSP, before mute); independent of any sound-card/amplifier hardware volume",
            })),
            other => Err(unexpected_reply(other)),
        }
    }

    /// 模式界面第一阶段（surface=mode）：校验目标模式 -> 存草稿；commit 才在块边界生效。
    pub fn prepare_mode_json(&mut self, data: &Value) -> Result<Value, ControlError> {
        let object = data
            .as_object()
            .ok_or_else(|| bad_request("field data must be a json object"))?;
        let field = object
            .get("mode")
            .and_then(Value::as_str)
            .ok_or_else(|| bad_request("field data.mode must be a string"))?;
        let target = match field {
            "off" => RuntimeMode::Off,
            "on" | "aes67" => RuntimeMode::Aes67,
            other => {
                return Err(bad_request(format!(
                    "mode {other:?} is not wired: supported are off/on/aes67 (toslink/dante input sources are not implemented)"
                )))
            }
        };
        // 与方案/格式草稿互斥：模式提交不依赖方案，但混用会让 commit 出歧义。
        self.draft = None;
        self.pending_format = None;
        let version = self.next_version();
        let canonical = format!("mode:{}", target.as_str());
        let token = engine_token(version, &sha256(canonical.as_bytes()));
        let changed = target != self.mode;
        if let Some(draft) = &self.pending_mode {
            if draft.token == token {
                return Ok(draft.response.clone());
            }
        }
        let response = json!({
            "ok": true,
            "surface": "mode",
            "engine_token": token,
            "planned_version": version,
            "mode": target.as_str(),
            "changed": changed,
            "applies_to": "control-plane engine (output enable)",
            "note": "real capture-source switching belongs to the data plane/device supervisor (T70g); toslink/dante are not implemented",
        });
        self.pending_mode = Some(ModeDraft {
            token,
            version,
            target,
            changed,
            response: response.clone(),
        });
        Ok(response)
    }

    /// 模式界面第二阶段：off = 块边界静音整链；aes67/on = 解除静音（真机经块线程生效）。
    fn commit_mode(&mut self, engine_token: &str) -> Result<Value, ControlError> {
        let draft = self.pending_mode.take().ok_or_else(|| {
            token_invalid("no prepared mode draft: call surface mode before commit")
        })?;
        if draft.token != engine_token {
            let message = format!(
                "engine_token mismatch: prepared token {}, request {engine_token}",
                draft.token
            );
            self.pending_mode = Some(draft);
            return Err(token_invalid(message));
        }
        if !draft.changed {
            return Ok(json!({
                "ok": true,
                "changed": false,
                "applied_block": Value::Null,
                "version": draft.version,
                "mode": draft.target.as_str(),
                "note": "mode already matches; nothing applied",
            }));
        }
        let mute = draft.target == RuntimeMode::Off;
        let reply = self.send(|ack| ControlCommand::Mute { mute, ack })?;
        let (applied_block, idempotent) = match reply {
            CommandReply::Mute {
                applied_block,
                idempotent,
                ..
            } => (applied_block, idempotent),
            other => return Err(unexpected_reply(other)),
        };
        // T47：surface=mode 的 commit **会**改写输出静音开关（target==Off 静音、aes67/on 解除）。
        // 这是既有语义（本次不改），但必须留痕：source=commit_mode。也就是说，只要有人在
        // 改模式界面后 commit，刚解除的静音可能被"off -> 静音"这一条改回去——现在查得出来。
        if !idempotent {
            crate::mute_audit(
                "commit_mode",
                Some(!mute),
                Some(mute),
                "surface=mode commit maps the output mute switch onto the target mode (off = muted, aes67/on = unmuted): a mode commit can therefore override the user mute switch",
                &[
                    ("applied_block", applied_block.to_string()),
                    ("mode", draft.target.as_str().to_string()),
                ],
            );
        }
        self.mode = draft.target;
        Ok(json!({
            "ok": true,
            "changed": true,
            "applied_block": applied_block,
            "version": draft.version,
            "mode": self.mode.as_str(),
        }))
    }

    // ---------------------------------------------------------------
    // prepare / commit / abort / surface / rollback
    // ---------------------------------------------------------------

    /// 方案加载（prepare）：读文件 -> 校验 sha256 -> 解码 -> 准入 -> 图编译 -> 存草稿并生成 token。
    ///
    /// 非实时路径（控制线程）：允许文件 IO 与堆分配；不改变正在跑的音频（commit 才生效）。
    /// 幂等/替换语义与 host ControlState 一致：同 token 重复 prepare 返回同一份响应；
    /// 不同 token 的 prepare 覆盖旧草稿。
    pub fn prepare_json(
        &mut self,
        plan_path: &str,
        plan_sha256: &str,
    ) -> Result<Value, ControlError> {
        let bytes = std::fs::read(plan_path)
            .map_err(|err| bad_request(format!("cannot read plan file {plan_path}: {err}")))?;
        let actual_sha = khaen_host::sha256_hex(&bytes);
        if !actual_sha.eq_ignore_ascii_case(plan_sha256.trim()) {
            return Err(bad_request(format!(
                "plan sha256 mismatch: request {plan_sha256}, file {plan_path} is {actual_sha}"
            )));
        }
        let version = self.next_version();
        let token = engine_token(version, &sha256(&bytes));
        if let Some(draft) = &self.draft {
            if draft.token == token {
                return Ok(draft.response.clone());
            }
        }
        let plan = Plan::decode(&bytes)
            .map_err(|err| bad_request(format!("cannot decode plan {plan_path}: {err}")))?;
        self.store_plan_draft(plan, version, token, None)
    }

    /// 语义界面（surface）第一阶段：以最近一次生效的方案为基线打补丁 -> 准入/编译 -> 存草稿。
    ///
    /// 支持的界面见 WIRED_SURFACES；format/mode 委托给各自的两阶段入口（同一个 commit/abort）。
    /// 未接通的界面返回 unsupported 并带原因，不返回假成功。
    pub fn prepare_surface_json(
        &mut self,
        surface: &str,
        data: &Value,
    ) -> Result<Value, ControlError> {
        if let Some((_, reason)) = NOT_WIRED_SURFACES.iter().find(|(name, _)| *name == surface) {
            return Err(ControlError::new(
                error::UNSUPPORTED,
                format!("surface {surface} not wired: {reason}"),
            ));
        }
        if surface == "format" {
            let object = data
                .as_object()
                .ok_or_else(|| bad_request("field data must be a json object"))?;
            return self.prepare_format_json(object);
        }
        if surface == "mode" {
            return self.prepare_mode_json(data);
        }
        if !WIRED_SURFACES.contains(&surface) {
            return Err(bad_request(format!("unknown surface: {surface}")));
        }
        let base = self.base_plan.clone().ok_or_else(|| {
            ControlError::new(
                error::NO_BASE_PLAN,
                "no committed plan to patch: prepare + commit a plan first",
            )
        })?;
        let patched = apply_surface_patch(&base, surface, data)?;
        let bytes = patched
            .encode_checked()
            .map_err(|err| bad_request(format!("patched plan cannot be encoded: {err}")))?;
        let version = self.next_version();
        let token = engine_token(version, &sha256(&bytes));
        if let Some(draft) = &self.draft {
            if draft.token == token {
                return Ok(draft.response.clone());
            }
        }
        self.store_plan_draft(patched, version, token, Some(surface))
    }

    /// 把方案对象编译成草稿并保存（prepare / surface / rollback 共用）。
    fn store_plan_draft(
        &mut self,
        plan: Plan,
        version: u64,
        token: String,
        surface: Option<&str>,
    ) -> Result<Value, ControlError> {
        let admission = admit(&plan, &self.limits);
        if !admission.accepted {
            let mut message = format!("plan rejected by admission: {}", admission.summary());
            if let Some(surface) = surface {
                message = format!(
                    "surface {surface} patch rejected by admission: {}",
                    admission.summary()
                );
            }
            return Err(admission_rejected(message));
        }
        let draft = compile_plan_draft_with_workers(
            &plan,
            &self.engine_config,
            &self.limits,
            version,
            self.content_workers,
            self.content_worker_cpu,
        )
        .map_err(draft_error)?;
        let graph_id = plan.graph_id_hex();
        let mut response = json!({
            "ok": true,
            "engine_token": token,
            "planned_version": version,
            "graph_id": graph_id,
            "admission": {
                "accepted": true,
                "budget": budget_json(&admission.budget),
            },
        });
        if let Some(surface) = surface {
            if let Some(object) = response.as_object_mut() {
                object.insert("surface".to_string(), json!(surface));
            }
        }
        self.pending_format = None;
        self.pending_mode = None;
        self.draft = Some(DraftPlan {
            token,
            version,
            graph_id,
            response: response.clone(),
            plan,
            draft,
        });
        Ok(response)
    }

    /// 提交草稿：方案草稿 -> 块线程换图；模式草稿 -> 块边界静音；格式草稿 -> 控制面编译格式。
    pub fn commit_json(&mut self, engine_token: &str) -> Result<Value, ControlError> {
        if self.pending_mode.is_some() {
            return self.commit_mode(engine_token);
        }
        if self.pending_format.is_some() {
            return self.commit_format(engine_token);
        }
        let draft = self
            .draft
            .take()
            .ok_or_else(|| token_invalid("no prepared plan draft: call prepare before commit"))?;
        if draft.token != engine_token {
            let message = format!(
                "engine_token mismatch: prepared token {}, request {engine_token}",
                draft.token
            );
            // 错 token 不销毁草稿：放回去，调用方可以用正确 token 重试。
            self.draft = Some(draft);
            return Err(token_invalid(message));
        }
        // 数据面格式与控制面编译格式不一致时（format 已改控制面），任何草稿都无法在本进程生效：
        // 如实回 not_applied，不把格式不匹配的图塞进引擎。
        if self.engine_config != self.data_plane_format {
            let message = format!(
                "control-plane format {} Hz / {} frames / {} ch differs from the running data plane {} Hz / {} frames / {} ch; draft not applied (rt-host restart required, device_restart_required=true)",
                self.engine_config.sample_rate,
                self.engine_config.block_frames,
                self.engine_config.output_channels,
                self.data_plane_format.sample_rate,
                self.data_plane_format.block_frames,
                self.data_plane_format.output_channels
            );
            self.draft = Some(draft);
            return Err(not_applied(message));
        }
        let DraftPlan {
            version,
            graph_id,
            plan,
            draft: prepared,
            ..
        } = draft;
        let format = self.engine_config.clone();
        let reply = self.send(move |ack| ControlCommand::CommitPlan {
            draft: prepared,
            format,
            ack,
        })?;
        let applied_block = match reply {
            CommandReply::PlanApplied { applied_block } => applied_block,
            other => return Err(unexpected_reply(other)),
        };
        // 生效后：成为语义界面（volume/routing/layout）的补丁基线，并进入可回滚历史。
        self.base_plan = Some(plan.clone());
        self.push_history(CommittedPlan { version, plan });
        self.current_version = self.current_version.max(version);
        Ok(json!({
            "ok": true,
            "applied_block": applied_block,
            "version": version,
            "all_ack": true,
            "graph_id": graph_id,
        }))
    }

    /// 丢弃草稿（abort）：无副作用，正在跑的图不受影响；错 token 不销毁草稿。
    pub fn abort_json(&mut self, engine_token: &str) -> Result<Value, ControlError> {
        if let Some(draft) = self.pending_mode.as_ref() {
            if draft.token != engine_token {
                let message = format!(
                    "engine_token mismatch: prepared token {}, request {engine_token}",
                    draft.token
                );
                return Err(token_invalid(message));
            }
            self.pending_mode = None;
            return Ok(json!({ "ok": true, "aborted": true, "aborted_surface": "mode" }));
        }
        if let Some(draft) = self.pending_format.as_ref() {
            if draft.token != engine_token {
                let message = format!(
                    "engine_token mismatch: prepared token {}, request {engine_token}",
                    draft.token
                );
                return Err(token_invalid(message));
            }
            self.pending_format = None;
            return Ok(json!({ "ok": true, "aborted": true, "aborted_surface": "format" }));
        }
        let draft = self
            .draft
            .take()
            .ok_or_else(|| token_invalid("no prepared plan draft: call prepare before abort"))?;
        if draft.token != engine_token {
            let message = format!(
                "engine_token mismatch: prepared token {}, request {engine_token}",
                draft.token
            );
            self.draft = Some(draft);
            return Err(token_invalid(message));
        }
        Ok(json!({ "ok": true, "aborted": true }))
    }

    /// 回滚第一阶段（两阶段）：把有限历史里的旧版本重新准备成草稿，版本号递增、历史不改写。
    pub fn rollback_json(&mut self, target: Option<u64>) -> Result<Value, ControlError> {
        let Some(current) = self.history.last() else {
            return Err(ControlError::new(
                error::NO_HISTORY,
                "no committed plan history to roll back to: prepare + commit at least one plan first",
            ));
        };
        let target_version = match target {
            Some(version) => version,
            None => {
                if self.history.len() < 2 {
                    return Err(bad_request(
                        "nothing to roll back: only one committed plan version exists",
                    ));
                }
                self.history[self.history.len() - 2].version
            }
        };
        if target_version == current.version {
            return Err(bad_request(format!(
                "version {target_version} is already the running graph; rollback target must be an older version"
            )));
        }
        let available: Vec<u64> = self.history.iter().map(|entry| entry.version).collect();
        let entry = self
            .history
            .iter()
            .find(|entry| entry.version == target_version)
            .cloned()
            .ok_or_else(|| {
                bad_request(format!(
                    "version {target_version} is not in rollback history (available: {available:?})"
                ))
            })?;
        let plan = entry.plan;
        let bytes = plan
            .encode_checked()
            .map_err(|err| bad_request(format!("rollback plan cannot be encoded: {err}")))?;
        let version = self.next_version();
        let token = engine_token(version, &sha256(&bytes));
        if let Some(draft) = &self.draft {
            if draft.token == token {
                return Ok(draft.response.clone());
            }
        }
        let admission = admit(&plan, &self.limits);
        if !admission.accepted {
            return Err(admission_rejected(format!(
                "rollback plan rejected by admission: {}",
                admission.summary()
            )));
        }
        let draft = compile_plan_draft_with_workers(
            &plan,
            &self.engine_config,
            &self.limits,
            version,
            self.content_workers,
            self.content_worker_cpu,
        )
        .map_err(draft_error)?;
        let graph_id = plan.graph_id_hex();
        let response = json!({
            "ok": true,
            "rolled_back_to": target_version,
            "engine_token": token,
            "planned_version": version,
            "graph_id": graph_id,
            "admission": {
                "accepted": true,
                "budget": budget_json(&admission.budget),
            },
        });
        self.pending_format = None;
        self.pending_mode = None;
        self.draft = Some(DraftPlan {
            token,
            version,
            graph_id,
            response: response.clone(),
            plan,
            draft,
        });
        Ok(response)
    }

    // ---------------------------------------------------------------
    // format
    // ---------------------------------------------------------------

    /// 格式变更第一阶段（format op）：校验目标格式 -> 存草稿；commit 才改控制面编译格式。
    ///
    /// 真实边界：format 只改控制面的编译格式（数据面格式用 M3b 的 channels_prepare/
    /// channels_commit 热重配）。所以响应如实给 device_restart_required（目标 != 数据面格式
    /// 时为 true）与 note；旧格式数据面上该草稿无法生效（commit 会回 not_applied）。
    pub fn prepare_format_json(
        &mut self,
        object: &Map<String, Value>,
    ) -> Result<Value, ControlError> {
        let mut target = self.engine_config.clone();
        let mut requested = false;
        if let Some(value) = object.get("sample_rate") {
            let sample_rate = value
                .as_u64()
                .ok_or_else(|| bad_request("field sample_rate must be a non-negative integer"))?;
            let sample_rate = u32::try_from(sample_rate)
                .map_err(|_| bad_request("sample_rate does not fit in u32"))?;
            if !SAMPLE_RATES_HZ.contains(&sample_rate) {
                return Err(bad_request(format!(
                    "sample_rate must be one of {SAMPLE_RATES_HZ:?}"
                )));
            }
            target.sample_rate = sample_rate;
            requested = true;
        }
        if let Some(value) = object.get("chunksize") {
            let chunksize = value
                .as_u64()
                .ok_or_else(|| bad_request("field chunksize must be a non-negative integer"))?;
            let chunksize = u16::try_from(chunksize)
                .map_err(|_| bad_request("chunksize does not fit in u16"))?;
            if !BLOCK_SIZES.contains(&chunksize) {
                return Err(bad_request(format!(
                    "chunksize must be one of {BLOCK_SIZES:?}"
                )));
            }
            target.block_frames = usize::from(chunksize);
            requested = true;
        }
        if !requested {
            return Err(bad_request(
                "at least one of sample_rate / chunksize is required",
            ));
        }
        // 格式草稿与方案/模式草稿互斥：方案草稿按旧格式编译，混用会让 commit 出歧义。
        self.draft = None;
        self.pending_mode = None;
        let version = self.next_version();
        let canonical = format!(
            "format:{}:{}:{}:{}",
            target.sample_rate, target.block_frames, target.input_channels, target.output_channels
        );
        let token = engine_token(version, &sha256(canonical.as_bytes()));
        if let Some(draft) = &self.pending_format {
            if draft.token == token {
                return Ok(draft.response.clone());
            }
        }
        let changed = target != self.engine_config;
        let device_restart_required = target != self.data_plane_format;
        let response = json!({
            "ok": true,
            "engine_token": token,
            "planned_version": version,
            "format": format_json(&target),
            "changed": changed,
            "applies_to": "control-plane engine",
            "device_restart_required": device_restart_required,
            "data_plane_format": format_json(&self.data_plane_format),
            "note": "format changes only rebuild the control-plane compile format in this process; to change the running data-plane engine/device format without restarting rt-host, use channels_prepare/channels_commit (M3b hot reconfiguration: measured gap_ms, automatic rollback, process/PID unchanged)",
        });
        self.pending_format = Some(FormatDraft {
            token,
            version,
            target,
            response: response.clone(),
        });
        Ok(response)
    }

    /// 格式变更第二阶段：只改控制面编译格式（数据面执行器不动，如实上报 device_restart_required）。
    fn commit_format(&mut self, engine_token: &str) -> Result<Value, ControlError> {
        let draft = self
            .pending_format
            .take()
            .ok_or_else(|| token_invalid("no prepared format draft: call format before commit"))?;
        if draft.token != engine_token {
            let message = format!(
                "engine_token mismatch: prepared token {}, request {engine_token}",
                draft.token
            );
            self.pending_format = Some(draft);
            return Err(token_invalid(message));
        }
        if draft.target == self.engine_config {
            let device_restart_required = self.engine_config != self.data_plane_format;
            return Ok(json!({
                "ok": true,
                "changed": false,
                "applied_block": Value::Null,
                "version": draft.version,
                "format": format_json(&draft.target),
                "data_plane_format": format_json(&self.data_plane_format),
                "device_restart_required": device_restart_required,
                "note": "control-plane format already matches; nothing rebuilt",
            }));
        }
        // 只重建控制面的编译格式：数据面执行器/设备在本进程生命周期内不变。
        self.engine_config = draft.target;
        let cleared_history = !self.history.is_empty();
        self.base_plan = None;
        self.history.clear();
        self.current_version = self.current_version.max(draft.version);
        let device_restart_required = self.engine_config != self.data_plane_format;
        Ok(json!({
            "ok": true,
            "changed": true,
            "applied_block": Value::Null,
            "version": draft.version,
            "format": format_json(&self.engine_config),
            "control_format": format_json(&self.engine_config),
            "data_plane_format": format_json(&self.data_plane_format),
            "applies_to": "control-plane engine",
            "all_ack": true,
            "graph_dropped": false,
            "control_graph_invalidated": true,
            "history_cleared": cleared_history,
            "mute_preserved": true,
            "device_restart_required": device_restart_required,
            "pcm_reconfigured": false,
            "note": "control-plane compile format updated and the running-plan baseline/history invalidated (plans embed the format); the running data-plane engine, its graph and the PCM stream are untouched here — use channels_prepare/channels_commit for a hot data-plane format change (device_restart_required=true until then)",
        }))
    }

    // ---------------------------------------------------------------
    // inspect
    // ---------------------------------------------------------------

    /// 诊断/试运行（inspect）：读文件 -> 校验（可选 sha）-> 解码 -> 准入 -> 图编译，
    /// 返回结果但**不产生草稿、不改变正在跑的图**（staged 恒 false）。
    pub fn inspect_json(
        &self,
        plan_path: &str,
        plan_sha256: Option<&str>,
    ) -> Result<Value, ControlError> {
        let bytes = std::fs::read(plan_path)
            .map_err(|err| bad_request(format!("cannot read plan file {plan_path}: {err}")))?;
        let actual_sha = khaen_host::sha256_hex(&bytes);
        if let Some(expected) = plan_sha256 {
            if !actual_sha.eq_ignore_ascii_case(expected.trim()) {
                return Err(bad_request(format!(
                    "plan sha256 mismatch: request {expected}, file {plan_path} is {actual_sha}"
                )));
            }
        }
        let plan = Plan::decode(&bytes)
            .map_err(|err| bad_request(format!("cannot decode plan {plan_path}: {err}")))?;
        let admission = admit(&plan, &self.limits);
        let rejections: Vec<Value> = admission
            .rejections
            .iter()
            .map(|rejection| json!({ "code": rejection.code, "detail": rejection.detail }))
            .collect();
        let budget = budget_json(&admission.budget);
        let compile = if admission.accepted {
            match compile_plan_draft_with_workers(
                &plan,
                &self.engine_config,
                &self.limits,
                0,
                self.content_workers,
                self.content_worker_cpu,
            ) {
                Ok(draft) => json!({
                    "compiled": true,
                    "latency_samples": draft.latency_samples(),
                }),
                Err(err) => {
                    let mapped = draft_error(err);
                    json!({
                        "compiled": false,
                        "error_code": mapped.code,
                        "message": mapped.message,
                    })
                }
            }
        } else {
            json!({
                "compiled": false,
                "error_code": error::ADMISSION_REJECTED,
                "message": admission.summary(),
            })
        };
        let mut plan_json = json!({
            "block_size": plan.block_size,
            "sample_rate": plan.sample_rate,
            "in_channels": plan.content.as_ref().map(|content| content.in_channels),
            "lanes": plan.content.as_ref().map(|content| content.out_lanes),
            "dac_channels": plan.routing.as_ref().map(|routing| routing.dac_channels),
        });
        if let Some(post_fir) = plan.post_fir.as_ref() {
            plan_json["post_fir"] = khaen_host::control::post_fir_summary_json(post_fir);
        }
        Ok(json!({
            "ok": true,
            "staged": false,
            "sha256": actual_sha,
            "graph_id": plan.graph_id_hex(),
            "plan": plan_json,
            "admission": {
                "accepted": admission.accepted,
                "rejections": rejections,
                "budget": budget,
            },
            "compile": compile,
        }))
    }

    /// 记录一个已生效版本到有限历史；超出上限丢最旧。
    fn push_history(&mut self, entry: CommittedPlan) {
        self.history.push(entry);
        if self.history.len() > HISTORY_LIMIT {
            self.history.remove(0);
        }
    }
}

/// 块线程回执与请求不匹配时的稳定错误。
///
/// 正常路径不会走到这里（命令类型与 ack 一一对应）；Rejected 也优先按块线程给的
/// 稳定错误码与说明返回（不把拒绝吞成泛化错误）。
fn unexpected_reply(reply: CommandReply) -> ControlError {
    match reply {
        CommandReply::Rejected { code, message } => ControlError::new(
            code,
            format!("rt-host block loop rejected the block-boundary action: {message}"),
        ),
        other => ControlError::new(
            error::NOT_APPLIED,
            format!("rt-host block loop returned an unexpected reply: {other:?}"),
        ),
    }
}

/// 读不到设备速率时的可诊断原因（控制 status 的 `reasons.device_rate`）。
///
/// 有探测事实就用它自己的原因（文件名/格式异常都点名）；连探测都没接就明说“没有来源”，
/// **不编数值**。
fn device_rate_reason(rate: &RateAssertion) -> String {
    rate.reason().map_or_else(
        || "no device rate readback source is wired: the device supervisor is not enabled (KHAEN_RATE_READ/KHAEN_RATE_ASSERT) and the control channel has no read-only /proc/asound probe".to_string(),
        str::to_string,
    )
}

/// 已实现的语义界面（全部 true；未接通的在 NOT_WIRED_SURFACES 里）。
fn surfaces_json() -> Value {
    let mut surfaces = Map::new();
    for surface in WIRED_SURFACES {
        surfaces.insert((*surface).to_string(), json!(true));
    }
    for (surface, _reason) in NOT_WIRED_SURFACES {
        surfaces.insert((*surface).to_string(), json!(false));
    }
    Value::Object(surfaces)
}

/// 未接通界面的原因（当前为空对象）。
fn surface_reasons_json() -> Value {
    let mut reasons = Map::new();
    for (surface, reason) in NOT_WIRED_SURFACES {
        reasons.insert((*surface).to_string(), json!(reason));
    }
    Value::Object(reasons)
}

/// 控制面实现边界的固定说明（不随快照变化；status.notes）。
fn notes_json() -> Value {
    let mut notes = Map::new();
    notes.insert(
        "transport".to_string(),
        json!(
            "unix domain socket; one line JSON request -> one line JSON response (UTF-8, no BOM)"
        ),
    );
    notes.insert(
        "block_owner".to_string(),
        json!("the rt-host block loop is the only owner of the runtime engine; mute/commit take effect at block boundaries and applied_block is the block where they take effect"),
    );
    notes.insert(
        "format_live_change".to_string(),
        json!("format commit only updates the control-plane compile format (device_restart_required=true when it differs from the running data plane); to change the running data-plane format/channels/AES67 input without restarting the process, use channels_prepare + channels_commit (M3b hot reconfiguration, reported with a measured gap_ms and automatic rollback on failure)"),
    );
    notes.insert(
        "hot_reconfiguration".to_string(),
        json!("channels_prepare validates (map length = AES67 channel count with slots < output channels, payload type 96..=127, supported sample rate, read-only ALSA probe, admission) and returns a token + planned generation; channels_commit mutes at a block boundary, closes the old PCM, applies the new configuration (new hw params, rebuilt AES67 receiver/jitter ring, new engine format), verifies the hw readback and unmutes; any failure rolls back to the previous configuration and reports rolled_back; the process/PID and the block counter stay up"),
    );
    notes.insert(
        "capture_source".to_string(),
        json!("mode is an output-enable switch over the currently implemented aes67 input; real capture-source switching (toslink/dante) is T70g and not implemented"),
    );
    Value::Object(notes)
}

#[cfg(test)]
mod content_workers_env_tests {
    use super::ControlCore;

    #[test]
    fn content_workers_env_only_accepts_zero_or_one() {
        assert_eq!(ControlCore::content_workers_from_value(None), 0);
        assert_eq!(ControlCore::content_workers_from_value(Some("")), 0);
        assert_eq!(ControlCore::content_workers_from_value(Some("0")), 0);
        assert_eq!(ControlCore::content_workers_from_value(Some(" 1 ")), 1);
        assert_eq!(ControlCore::content_workers_from_value(Some("2")), 0);
        assert_eq!(ControlCore::content_workers_from_value(Some("yes")), 0);
        assert_eq!(ControlCore::content_workers_from_value(Some("-1")), 0);
    }

    #[test]
    fn content_worker_cpu_defaults_to_two_only_when_workers_enabled() {
        assert_eq!(
            ControlCore::content_worker_cpu_from_value(None, 0),
            Ok(None)
        );
        assert_eq!(
            ControlCore::content_worker_cpu_from_value(Some("2"), 0),
            Ok(None)
        );
        assert_eq!(
            ControlCore::content_worker_cpu_from_value(None, 1),
            Ok(Some(2))
        );
        assert_eq!(
            ControlCore::content_worker_cpu_from_value(Some(""), 1),
            Ok(Some(2))
        );
        assert_eq!(
            ControlCore::content_worker_cpu_from_value(Some(" 2 "), 1),
            Ok(Some(2))
        );
        assert_eq!(
            ControlCore::content_worker_cpu_from_value(Some("3"), 1),
            Ok(Some(3))
        );
        assert!(ControlCore::content_worker_cpu_from_value(Some("cpu2"), 1).is_err());
        assert!(ControlCore::content_worker_cpu_from_value(Some("-1"), 1).is_err());
    }
}
