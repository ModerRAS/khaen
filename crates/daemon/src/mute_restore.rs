//! 用户静音意图持久化 + rt-host（重新）启动后的恢复（T42）。
//!
//! # 为什么需要（现场痛点，2026-12-13）
//!
//! rt-host 每次启动都是 **fail-closed 静音**（KHAEN_START_MUTED=1，安全设计，本任务不动）。
//! 方案看门狗（crate::plan_watch）已经在 1 s 内把方案重推回去，但**没人恢复静音开关**：
//! 用户装完新版 / systemctl restart khaen-rt-host 之后听到的是静音，得自己去网页点“取消静音”。
//!
//! T47（2026-12-13 现场）按用户原话改成**最简单的一层**：
//!
//! > 「直接把是否静音写到配置里，到下一次启动的时候直接读」
//!
//! 也就是：`model.json` 的 `desired_mute` 就是"静音开关"本身（**只有一个字段**，不再另存一份
//! “上次观测到的状态”）。用户动作（`POST /api/mute`、`PUT /api/volume {muted}`）写它；
//! 引擎（重新）起来后过方案门 + 安全门**按配置值恢复**：配置 `true` 保持静音、零请求；
//! 配置 `false` 发 unmute。**配置缺失**（老版本升级上来从没写过）→ 默认 `false`（有声音），
//! 状态里标 `restore_basis="default"`，不把默认值写回配置（不伪造用户意图）。
//! 保护性静音 / 校准静音 / commit_mode 引起的静音**一律不写**这个字段（那是运行态，不是开关）。
//!
//! # 备选与被否掉的做法
//!
//! - **把 KHAEN_START_MUTED 改成 0 / 让 rt-host 自己记住上次状态**：直接破坏 fail-closed
//!   启动语义（部署/重启后 AES67 热流一到就出声），而且是改 rt-host 的启动契约 → 否。
//! - **每次 /api/status 时顺手恢复**：读路径（永远 200、只读）会被注入控制副作用，页面轮询
//!   变成写操作 → 否。
//! - **独立看门狗线程，但收到请求就立刻 unmute**：比方案重推还早，引擎还跑着 KHAEN_PLAN
//!   的静态方案，解除静音会让用户听到**错的**路由/下混 → 否，必须等方案重推完成。
//! - **新开 mute.json 状态文件**：设置文件已经有一份（model.json），多一份就多一套“哪个是
//!   真的”的解释成本；master_volume_db 的持久化就在 model.json 的加法字段里 → 沿用。
//! - **持久化引擎的静音“结果”而不是用户意图**：引擎因保护/设备缺失自动静音也会写
//!   mute=true，两者语义不同；把保护静音当成用户意图，设备恢复后就会自动解除保护 → 否。
//!
//! # 选择与理由
//!
//! 1. **只持久化用户意图**（model.json 加法字段 desired_mute: bool，缺省 = 没表过态），
//!    只在两个用户入口成功后落盘：POST /api/mute（mute/muted 字段）与
//!    PUT /api/volume {muted}（复用同一 program_mute）。设备保护静音、校准/测试音的
//!    内部静音一律不写这个字段。
//! 2. **回到“最后一次成功下发的方案”之后再恢复**：判据是 plan_watch.in_sync
//!    （引擎自报的 graph 就是 daemon 最后一次成功下发的那份）**加上**本轮刚取的 status 里
//!    graph_id 也等于 plan_watch.desired_graph_id（看门狗的结论最多 1 s 旧，rt-host 刚又重启时
//!    只看它会漏判）；rt-host 重启 -> 看门狗重推（<1 s）-> 下一轮本看门狗两处都对上 ->
//!    才允许解除静音。
//! 3. **按开关幂等下发**：开关是 `false`（要出声）就发 mute=false，并核对回执（mute 字段）
//!    与块边界后的回读；失败有限次重试（默认 3 次），仍失败则记 failed + 退避，不静默放弃。
//!    开关是 `true`（要静音）时**不发任何请求**（fail-closed 启动已经把它压在静音上）；
//!    唯一的例外是引擎报“未静音”（例如 rt-host 用 KHAEN_START_MUTED=0 启动）：这时补一个
//!    mute=true ——安全方向的请求，永远不会制造声音。
//! 4. **安全边界压过用户意图**：设备不存在、引擎锁存安全故障、daemon 设备监督器要求静音、
//!    输入暂停/校准测量中、引擎还没跑起来时，**绝不**解除静音，状态记 blocked + 真实原因
//!    （可查询），下一轮继续观察。
//!
//! # 安全边界怎么判（重点）
//!
//! rt-host status 的 safe_mode **不能单独当判据**：它的定义是
//! runtime_state ∈ {muted, faulted} || device absent，而“重启后按 KHAEN_START_MUTED
//! 压上的用户静音”本身就落在 muted 里（safe_mode=true）。拿它当“有安全故障”就会把
//! 本功能永远挡死。真正的安全判据逐条取：
//!
//! - runtime_state=faulted（安全故障锁存）→ blocked；idle / 没有快照 → pending（还没跑起来）；
//! - **顶层** device_state=absent（运行时设备生命周期说输出后端真的没有设备）→ blocked；
//!   嵌套 device.state 是**可选速率监督器**，不是硬件存在性判据（见下）；
//! - 顶层 device_state=present 但 output_started=false（输出后端还没起、没有块在写）→ pending，
//!   等输出真的跑起来再恢复；
//! - fault 非 null（结构化安全故障）→ blocked；
//! - silent=true 而 mute=false（静音来自保护/设备缺失，而不是用户开关）→ blocked；
//! - daemon 自己的设备监督器 requires_mute()（锁存）→ blocked；
//! - input_paused=true（输入未就绪）/ calibration.mode=calibration（测量中）→ pending（等它结束）；
//! - 方案还没回到 in_sync → pending；看门狗关闭/不支持（无法确认条件）时是 blocked。
//!
//! 以上任一条成立都**不发** mute=false。mute=true 方向不受这些限制（静音永远安全）。
//!
//! ## 为什么嵌套 /device/state 不算"设备不在"（2026-12-13 四步 E2E 实测缺陷修复）
//!
//! rt-host 的控制 status 有两个不同的 device 字段：
//!
//! - 顶层 `device_state`（present/absent）= **运行时设备生命周期**（DeviceLifecycle）：
//!   输出后端真的打不开/掉线时为 absent，块循环 fail-closed 停写 —— 这才是硬件存在性；
//! - 嵌套 `device.state` = **可选速率监督器**（SupervisorStatus）：只有配了
//!   `KHAEN_RATE_READ`/`KHAEN_RATE_ASSERT` 才会推进；没配置时 attempts=0、since_ms=0、
//!   device_rate=null、state **恒为 absent**。
//!
//! 现场（HANDOFF/20261213-khaen-four-step-sim-e2e/evidence/11）：measure job 让 rt-host
//! 重启后，顶层 `device_state=present`、`output_started=true`、块照常出，只有嵌套
//! `device.state="absent"`（`KHAEN_DEVICE_ID` 未配置，journal: device wired=false）。
//! 旧判据把嵌套 absent 当"设备不在"，于是 `restore_state` 长期 blocked、自动解除静音失效 ——
//! 用户听到的就是"重启后没声音"，只能人工发一条 mute op。
//!
//! 现在硬件存在性**只看顶层 `device_state`**。监督器要真的参与阻断，只有 daemon 自己
//! **已接线**的设备监督器锁存（`monitor_requires_mute`；没接线时恒 false）——那是上面
//! 另一条判据，不在这一条里重复。
//!
//! # 状态出口（GET /api/status）
//!
//! 顶层 desired_mute / actual_mute / restore_state / blocked_reason，以及同一份数据的
//! mute_restore 对象（含 attempts / last_attempt_at / restored_at / detail /
//! enabled / interval_ms）。restore_state 取值：
//!
//! - restored：没有待恢复的事（引擎已经等于开关值，或开关缺失且已按默认值处理好）；
//! - pending：等条件（方案重推 / 引擎起来 / 输入恢复 / 校准结束）；
//! - blocked：安全边界（设备缺失 / 安全故障 / 看门狗关闭 / 进程内引擎目标），**不会**解除静音；
//! - failed：这一轮真的发过请求但没被回执/回读确认（已退避，下一轮再试）；
//! - disabled：KHAEN_MUTE_RESTORE=0 关掉了本看门狗。
//!
//! # 违背信号（后续出现这些做法说明偏离原目的）
//!
//! - 把引擎的保护静音 / safe_mode 的结果写进 desired_mute；
//! - 方案还没回到 in_sync 就发 mute=false；
//! - 设备缺失/安全故障时仍然解除静音；
//! - 失败后静默放弃（状态里看不出没恢复）；
//! - 为了“恢复成功”伪造回读（没拿到 mute 字段就当成功）。
//!
//! # 实测 / NOT_RUN
//!
//! 实测（Windows 本机，假 rt-host 传输）：期望未静音 -> 重启后恢复且核对回执；期望静音 ->
//! 不发请求；设备缺失 -> blocked + 原因；失败重试 3 次后 failed 且退避；用户中途改主意以最新
//! 为准；重复恢复幂等；方案未 in_sync 时 pending 不下发；daemon 重启后从 model.json 恢复。
//! **NOT_RUN**：N150 真机 systemctl restart khaen-rt-host 后自动回到未静音且没有声音泄漏，
//! 需要真机验证（本任务不连设备、不出声）。

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};

use crate::host_link::{LinkSnapshot, Target, WireReply};
use crate::mute_audit::MuteAuditEvent;
use crate::DaemonState;

/// 开关环境变量：1/on/true/yes（默认）= 开启；0/off/false/no = 关闭。
pub const ENV_ENABLED: &str = "KHAEN_MUTE_RESTORE";
/// 轮询间隔环境变量（毫秒）。
pub const ENV_INTERVAL_MS: &str = "KHAEN_MUTE_RESTORE_MS";
/// 默认轮询间隔（毫秒）：1 s（与方案看门狗同频，rt-host 重启到恢复为秒级）。
pub const DEFAULT_INTERVAL_MS: u64 = 1_000;
/// 允许的最小间隔（毫秒）：再密只是刷控制通道。
pub const MIN_INTERVAL_MS: u64 = 200;
/// 允许的最大间隔（毫秒）。
pub const MAX_INTERVAL_MS: u64 = 60_000;
/// 一次恢复最多发几次 mute op（op 幂等，重复发安全；每次都要过回执/回读核对）。
pub const MAX_ATTEMPTS: u32 = 3;
/// 失败退避上限（毫秒）：1 s 间隔下 1→2→4… 最多 30 s。
pub const FAILURE_COOLDOWN_MAX_MS: u64 = 30_000;
/// 回执之后等回读跟上的次数/间隔（块边界生效 + 快照按块发布）。
const READBACK_ATTEMPTS: u32 = 4;
const READBACK_SLEEP_MS: u64 = 25;
/// 还没跑过任何一轮时 mute_restore.detail。
pub const NOT_STARTED_DETAIL: &str = "the mute restore watchdog has not run a check yet: it starts with the daemon and its first tick usually lands within one interval";

/// 看门狗配置（启动时解析一次并注入；线程/handler 不读环境变量）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestoreConfig {
    enabled: bool,
    interval: Duration,
}

impl Default for RestoreConfig {
    fn default() -> Self {
        Self::enabled()
    }
}

impl RestoreConfig {
    /// 开启（默认间隔）。
    pub fn enabled() -> Self {
        Self {
            enabled: true,
            interval: Duration::from_millis(DEFAULT_INTERVAL_MS),
        }
    }

    /// 关闭（排障用）。
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            interval: Duration::from_millis(DEFAULT_INTERVAL_MS),
        }
    }

    /// 改探测间隔（测试用）。
    pub fn with_interval(mut self, interval: Duration) -> Self {
        self.interval = interval;
        self
    }

    /// 是否开启。
    pub fn is_enabled(self) -> bool {
        self.enabled
    }

    /// 探测间隔。
    pub fn interval(self) -> Duration {
        self.interval
    }

    /// 探测间隔（毫秒）。
    pub fn interval_ms(self) -> u64 {
        self.interval.as_millis().min(u128::from(u64::MAX)) as u64
    }

    /// 纯解析（缺失/空串 = 默认；非法值返回稳定错误，与其它开关同样的 fail-closed）。
    pub fn parse(enabled: Option<&str>, interval_ms: Option<&str>) -> Result<Self, String> {
        let enabled = match enabled.map(str::trim).filter(|value| !value.is_empty()) {
            None => true,
            Some(value) => match value.to_ascii_lowercase().as_str() {
                "1" | "true" | "on" | "yes" => true,
                "0" | "false" | "off" | "no" => false,
                other => {
                    return Err(format!(
                        "{ENV_ENABLED}={other:?} is not a boolean (use 1/0, true/false, on/off, yes/no)"
                    ))
                }
            },
        };
        let interval_ms = match interval_ms.map(str::trim).filter(|value| !value.is_empty()) {
            None => DEFAULT_INTERVAL_MS,
            Some(value) => {
                let parsed = value.parse::<u64>().map_err(|_| {
                    format!("{ENV_INTERVAL_MS}={value:?} is not a positive integer (milliseconds)")
                })?;
                if !(MIN_INTERVAL_MS..=MAX_INTERVAL_MS).contains(&parsed) {
                    return Err(format!(
                        "{ENV_INTERVAL_MS}={parsed} is outside [{MIN_INTERVAL_MS}, {MAX_INTERVAL_MS}] ms"
                    ));
                }
                parsed
            }
        };
        Ok(Self {
            enabled,
            interval: Duration::from_millis(interval_ms),
        })
    }

    /// 从进程环境解析（只在 main 里调用一次）。
    pub fn from_env() -> Result<Self, String> {
        Self::parse(
            std::env::var(ENV_ENABLED).ok().as_deref(),
            std::env::var(ENV_INTERVAL_MS).ok().as_deref(),
        )
    }

    /// 一行启动日志。
    pub fn line(self) -> String {
        if self.enabled {
            format!(
                "mute restore watchdog enabled interval_ms={} (re-applies the persisted user mute intent to an engine that restarted fail-closed muted, and only after the plan watchdog reports in_sync)",
                self.interval_ms()
            )
        } else {
            format!("mute restore watchdog disabled by {ENV_ENABLED}=0")
        }
    }

    /// 失败退避（按连续失败轮数指数增长，上限 FAILURE_COOLDOWN_MAX_MS）。
    fn failure_cooldown(self, failures: u32) -> Duration {
        let shift = failures.saturating_sub(1).min(16);
        let factor = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
        self.interval
            .saturating_mul(factor)
            .min(Duration::from_millis(FAILURE_COOLDOWN_MAX_MS))
    }
}

/// restore_state 的稳定字符串来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreState {
    /// 没有待恢复的事（已等于用户意图 / 用户从没表过态）。
    Restored,
    /// 等条件（方案重推 / 引擎起来 / 输入恢复 / 校准结束）。
    Pending,
    /// 安全边界挡住了解除静音（设备缺失 / 安全故障 / 看门狗关闭 / 进程内引擎目标）。
    Blocked,
    /// 发过请求但没被回执/回读确认（已退避，下一轮再试）。
    Failed,
    /// 开关关闭。
    Disabled,
}

impl RestoreState {
    /// 稳定字符串（/api/status.mute_restore.restore_state）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Restored => "restored",
            Self::Pending => "pending",
            Self::Blocked => "blocked",
            Self::Failed => "failed",
            Self::Disabled => "disabled",
        }
    }
}

/// 这一轮恢复的**依据**（T47；让用户一眼看出“为什么现在有声音/没声音”）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreBasis {
    /// `model.json` 里真的存着开关值（用户写过）。
    Config,
    /// `model.json` 里没有开关（老版本升级上来从没写过）：按产品默认“有声音”处理，
    /// **不**把默认值写回配置（不伪造用户意图）。
    Default,
}

impl RestoreBasis {
    /// 稳定字符串（`/api/status.restore_basis`）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::Default => "default",
        }
    }
}

/// 对外状态视图（/api/status.mute_restore 的唯一来源，也存 DaemonState）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreStatus {
    desired_mute: Option<bool>,
    actual_mute: Option<bool>,
    /// 这一轮的恢复依据（`config`/`default`；还没跑过为 `None`）。
    basis: Option<RestoreBasis>,
    state: RestoreState,
    blocked_reason: Option<String>,
    attempts: u32,
    last_attempt_at: Option<String>,
    restored_at: Option<String>,
    enabled: Option<bool>,
    interval_ms: Option<u64>,
    detail: Option<String>,
}

impl RestoreStatus {
    /// 还没跑过（线程没起 / 刚起）：不编“已恢复”，如实说还没检查。
    pub fn not_started() -> Self {
        Self {
            desired_mute: None,
            actual_mute: None,
            basis: None,
            state: RestoreState::Pending,
            blocked_reason: None,
            attempts: 0,
            last_attempt_at: None,
            restored_at: None,
            enabled: None,
            interval_ms: None,
            detail: Some(NOT_STARTED_DETAIL.to_string()),
        }
    }

    /// 线程起来了、还没跑第一轮：先把开关与周期报出去。
    pub fn starting(config: &RestoreConfig) -> Self {
        Self {
            enabled: Some(config.is_enabled()),
            interval_ms: Some(config.interval_ms()),
            ..Self::not_started()
        }
    }

    /// 看门狗关闭（KHAEN_MUTE_RESTORE=0）：如实说不会恢复，不编 pending/restored。
    pub fn disabled(config: &RestoreConfig) -> Self {
        Self {
            enabled: Some(false),
            interval_ms: Some(config.interval_ms()),
            state: RestoreState::Disabled,
            detail: Some(format!(
                "the mute restore watchdog is disabled by {ENV_ENABLED}=0 (debug switch): nothing restores the user mute intent"
            )),
            ..Self::not_started()
        }
    }

    /// restore_state 字符串（测试/状态聚合用）。
    pub fn state_str(&self) -> &'static str {
        self.state.as_str()
    }

    /// 用户期望值（测试断言用）。
    pub fn desired_mute(&self) -> Option<bool> {
        self.desired_mute
    }

    /// 引擎回读值（测试断言用）。
    pub fn actual_mute(&self) -> Option<bool> {
        self.actual_mute
    }

    /// 这一轮的恢复依据（`config` = 配置里真的存着开关；`default` = 配置缺失按默认有声音）。
    pub fn basis(&self) -> Option<RestoreBasis> {
        self.basis
    }

    /// 阻挡/失败原因（测试断言用；blocked/failed 时必须非空）。
    pub fn blocked_reason(&self) -> Option<&str> {
        self.blocked_reason.as_deref()
    }

    /// /api/status 的 mute_restore 对象。
    pub fn to_json(&self) -> Value {
        json!({
            "desired_mute": self.desired_mute,
            "actual_mute": self.actual_mute,
            "restore_basis": self.basis.map(RestoreBasis::as_str),
            "restore_state": self.state.as_str(),
            "blocked_reason": self.blocked_reason,
            "attempts": self.attempts,
            "last_attempt_at": self.last_attempt_at,
            "restored_at": self.restored_at,
            "enabled": self.enabled,
            "interval_ms": self.interval_ms,
            "detail": self.detail,
        })
    }
}

/// 一轮恢复的结论：成功 / 用户中途改主意 / 失败（三种都要如实记状态）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum ApplyOutcome {
    /// 回执与回读都确认了目标值。
    Restored { line: String },
    /// 用户在本轮中途改了期望值：按新的来，不发旧目标。
    IntentChanged,
    /// 有限次重试后仍未确认。
    Failed { reason: String },
}

/// 恢复看门狗运行期（线程私有；退避计数在这里）。
#[derive(Debug)]
pub struct RestoreLoop {
    config: RestoreConfig,
    consecutive_failures: u32,
    cooldown_until: Option<Instant>,
    last_error: Option<String>,
    /// 最近一次成功恢复的时刻（`restored_at` 的跨轮记忆：恢复后每轮都报同一个时刻，
    /// 不因为下一轮“已一致、无事可做”就变回 null）。
    restored_at: Option<String>,
    /// 本轮恢复依据（`record` 读它写进 `RestoreStatus`；每轮开头重算）。
    basis: Option<RestoreBasis>,
}

impl RestoreLoop {
    /// 用配置新建。
    pub fn new(config: RestoreConfig) -> Self {
        Self {
            config,
            consecutive_failures: 0,
            cooldown_until: None,
            last_error: None,
            restored_at: None,
            basis: None,
        }
    }

    /// 配置（测试断言默认值用）。
    pub fn config(&self) -> &RestoreConfig {
        &self.config
    }

    /// 这一轮之后应该等多久（正常间隔 / 失败退避）。
    pub fn wait(&self, now: Instant) -> Duration {
        match self.cooldown_until {
            Some(until) if until > now => until.saturating_duration_since(now),
            _ => self.config.interval(),
        }
    }

    /// 跑一轮：读配置里的开关（缺失 -> 默认 `false` = 有声音）-> 过方案/安全门 -> 必要时下发 ->
    /// 把结论（含 `restore_basis`）写进 state。
    ///
    /// 返回要打的一行日志（没做事 / 状态没变化时 None）。
    pub fn tick(&mut self, state: &DaemonState, now: Instant) -> Option<String> {
        if !self.config.is_enabled() {
            self.record(
                state,
                state.model().desired_mute(),
                None,
                RestoreState::Disabled,
                None,
                Some(format!(
                    "the mute restore watchdog is disabled by {ENV_ENABLED}=0 (debug switch): nothing restores the user mute intent"
                )),
                None,
            );
            return None;
        }
        // T47：配置里就一个开关（`desired_mute`，只由用户入口写）。缺失 = 老版本升级上来从没写过
        // → 产品默认“有声音”（basis=default），并且**不**把默认值写回配置（不伪造用户意图）。
        let config_switch = state.model().desired_mute();
        let basis = match config_switch {
            Some(_) => RestoreBasis::Config,
            None => RestoreBasis::Default,
        };
        let desired = config_switch.unwrap_or(false);
        self.basis = Some(basis);

        // 进程内引擎目标：没有独立的 rt-host 重启，也没有可核对的数据面；不碰它（fail-closed）。
        if state.host_link().target() != Target::RtHost {
            let (restore_state, reason, detail) = match config_switch {
                None => (
                    RestoreState::Restored,
                    None,
                    Some("no persisted user mute switch (model.json has no desired_mute) and the control target is the daemon in-process engine (KHAEN_RT_TARGET=process): there is no separate process to restart, so nothing is restored and the in-process engine keeps its current mute state".to_string()),
                ),
                Some(_) => (
                    RestoreState::Blocked,
                    Some(
                        "the control target is the daemon in-process engine (KHAEN_RT_TARGET=process): there is no separate rt-host process to restart and no rt-host status to verify against, so the persisted mute switch is NOT applied automatically (an explicit /api/mute still acts on the in-process engine)".to_string(),
                    ),
                    None,
                ),
            };
            self.record(
                state,
                config_switch,
                None,
                restore_state,
                reason,
                detail,
                None,
            );
            return None;
        }

        let snapshot = state.host_link().status_snapshot();
        let status = match &snapshot {
            LinkSnapshot::Socket { status, .. } => Some(status.clone()),
            LinkSnapshot::Unavailable { .. } | LinkSnapshot::Process => None,
        };
        let offline_reason = match &snapshot {
            LinkSnapshot::Unavailable { reason, .. } => Some(format!(
                "the rt-host control socket is unavailable: {reason}"
            )),
            _ => None,
        };
        let actual = status
            .as_ref()
            .and_then(|status| status.get("mute"))
            .and_then(Value::as_bool);

        // 引擎不在线 / 不报 mute：等，不发请求。
        let Some(status) = status else {
            let reason = offline_reason.unwrap_or_else(|| {
                "the rt-host control status is unavailable: the mute state cannot be read, so nothing is sent".to_string()
            });
            self.record(
                state,
                config_switch,
                None,
                RestoreState::Pending,
                Some(reason.clone()),
                Some(reason),
                None,
            );
            return None;
        };
        let Some(actual) = actual else {
            let reason = "the running rt-host does not report the mute field (older build): without a real readback there is nothing to compare against".to_string();
            self.record(
                state,
                config_switch,
                None,
                RestoreState::Pending,
                Some(reason.clone()),
                Some(reason),
                None,
            );
            return None;
        };

        // 已经等于开关值：无事可做（这条也是“重复恢复幂等”的保证）。
        if actual == desired {
            self.consecutive_failures = 0;
            self.cooldown_until = None;
            self.last_error = None;
            let basis_note = match basis {
                RestoreBasis::Config => {
                    "restore_basis=config (the switch is persisted in model.json)"
                }
                RestoreBasis::Default => {
                    "restore_basis=default (no persisted switch: the product default is unmuted)"
                }
            };
            let detail = if desired {
                format!(
                    "the engine already reports the persisted mute switch (mute=true): kept muted and no request is sent; {basis_note}"
                )
            } else {
                format!(
                    "the engine already reports the persisted mute switch (mute=false): nothing to restore; {basis_note}"
                )
            };
            let restored_at = self.restored_at.clone();
            self.record(
                state,
                config_switch,
                Some(actual),
                RestoreState::Restored,
                None,
                Some(detail),
                restored_at,
            );
            return None;
        }

        // 上一轮失败的退避窗口内：只观察，不重复打。
        if let Some(until) = self.cooldown_until {
            if now < until {
                let reason = self
                    .last_error
                    .clone()
                    .unwrap_or_else(|| "the previous restore attempt failed".to_string());
                let detail = format!(
                    "waiting {} ms before the next restore attempt: {reason}",
                    until.saturating_duration_since(now).as_millis()
                );
                self.record(
                    state,
                    config_switch,
                    Some(actual),
                    RestoreState::Failed,
                    Some(reason),
                    Some(detail),
                    None,
                );
                return None;
            }
        }
        self.cooldown_until = None;

        // 解除静音（fail-closed -> 用户意图）必须排在“方案重推完成”之后，并过安全门；
        // 反向（期望静音、引擎却未静音）只是安全方向补一刀，不受这两道门限制。
        if !desired {
            match plan_gate(&state.plan_watch_status(), &status) {
                Gate::Clear => {}
                Gate::Pending(reason) => {
                    self.record(
                        state,
                        config_switch,
                        Some(actual),
                        RestoreState::Pending,
                        None,
                        Some(reason),
                        None,
                    );
                    return None;
                }
                Gate::Blocked(reason) => {
                    self.record(
                        state,
                        config_switch,
                        Some(actual),
                        RestoreState::Blocked,
                        Some(reason.clone()),
                        Some(reason),
                        None,
                    );
                    return None;
                }
            }
            let monitor_requires_mute = state.device().requires_mute();
            match safety_gate(&status, monitor_requires_mute) {
                Gate::Clear => {}
                Gate::Pending(reason) => {
                    self.record(
                        state,
                        config_switch,
                        Some(actual),
                        RestoreState::Pending,
                        None,
                        Some(reason),
                        None,
                    );
                    return None;
                }
                Gate::Blocked(reason) => {
                    self.record(
                        state,
                        config_switch,
                        Some(actual),
                        RestoreState::Blocked,
                        Some(reason.clone()),
                        Some(reason),
                        None,
                    );
                    return None;
                }
            }
        }

        match self.apply(state, desired) {
            ApplyOutcome::Restored { line } => {
                self.consecutive_failures = 0;
                self.cooldown_until = None;
                self.last_error = None;
                let at = Some(rfc3339_now());
                self.restored_at = at.clone();
                self.record(
                    state,
                    // 状态里的 desired_mute 是**配置里的开关**（缺失就是 null），不是这次的目标值。
                    config_switch,
                    // 回执 + 回读都确认了目标值：恢复后的实际值就是目标值。
                    Some(desired),
                    RestoreState::Restored,
                    None,
                    Some(line.clone()),
                    at,
                );
                Some(line)
            }
            ApplyOutcome::IntentChanged => {
                self.consecutive_failures = 0;
                self.cooldown_until = None;
                self.last_error = None;
                let reason = "the persisted user mute intent changed while restoring: the old target is not sent, the next round follows the latest value".to_string();
                self.record(
                    state,
                    config_switch,
                    Some(actual),
                    RestoreState::Pending,
                    None,
                    Some(reason),
                    None,
                );
                None
            }
            ApplyOutcome::Failed { reason } => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                let wait = self.config.failure_cooldown(self.consecutive_failures);
                self.cooldown_until = Some(now + wait);
                self.last_error = Some(reason.clone());
                let line = format!(
                    "could not restore the user mute intent (mute={desired}) after {MAX_ATTEMPTS} attempts: {reason} (retrying in {} ms)",
                    wait.as_millis()
                );
                self.record(
                    state,
                    config_switch,
                    Some(actual),
                    RestoreState::Failed,
                    Some(reason),
                    Some(line.clone()),
                    None,
                );
                Some(line)
            }
        }
    }

    /// 下发目标静音值并核对回执 + 回读（最多 MAX_ATTEMPTS 次）。
    ///
    /// 每一次真实下发都记一条审计（`source=mute_restore`，含目标值/回读/结论），
    /// 这样"是看门狗把它改回去的"在 journal 里能直接看到，不用猜。
    fn apply(&mut self, state: &DaemonState, target: bool) -> ApplyOutcome {
        let link = state.host_link();
        let mut last_error = String::from("no attempt was made");
        let basis = self.basis.unwrap_or(RestoreBasis::Default);
        for attempt in 0..MAX_ATTEMPTS {
            // 用户在恢复中途改了开关：绝不用旧目标覆盖新值。配置缺失（default 依据）时没有
            // 可比的用户值，只有用户这次真的写了（Some）才谈得上"变了"。
            if state
                .model()
                .desired_mute()
                .is_some_and(|configured| configured != target)
            {
                return ApplyOutcome::IntentChanged;
            }
            match link.call(json!({ "op": "mute", "mute": target })) {
                Ok(WireReply::Success(receipt)) => {
                    let echoed = receipt.get("mute").and_then(Value::as_bool);
                    let idempotent = receipt
                        .get("idempotent")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    state.mute_audit().record(MuteAuditEvent::new(
                        "mute_restore",
                        Some(target),
                        echoed,
                        if idempotent { "idempotent" } else { "applied" },
                        Some(format!(
                            "restore attempt {} (restore_basis={}, idempotent={idempotent})",
                            attempt + 1,
                            basis.as_str()
                        )),
                    ));
                    if echoed != Some(target) {
                        last_error = format!(
                            "the mute receipt does not confirm mute={target} (receipt.mute={})",
                            echoed
                                .map(|value| value.to_string())
                                .unwrap_or_else(|| "missing".to_string())
                        );
                        continue;
                    }
                    if readback_confirms(state, target) {
                        let line = match (target, basis) {
                            (false, RestoreBasis::Default) => String::from(
                                "defaulted the engine to unmuted (mute=false) because no user mute switch is persisted in model.json (restore_basis=default; the device is healthy and the plan is in sync, the receipt and the readback both confirmed it)",
                            ),
                            (_, basis) => format!(
                                "restored the persisted mute switch (mute={target}) on an engine that restarted fail-closed muted (restore_basis={}, receipt confirmed, idempotent={idempotent}, readback confirmed)",
                                basis.as_str()
                            ),
                        };
                        return ApplyOutcome::Restored { line };
                    }
                    last_error = format!(
                        "the mute receipt confirms mute={target} but the engine still reports the opposite after a bounded readback"
                    );
                }
                Ok(WireReply::Failure { code, message, .. }) => {
                    state.mute_audit().record(MuteAuditEvent::new(
                        "mute_restore",
                        Some(target),
                        None,
                        "failed",
                        Some(format!("attempt {}: {code}: {message}", attempt + 1)),
                    ));
                    last_error = format!("{code}: {message}");
                }
                Err(error) => {
                    state.mute_audit().record(MuteAuditEvent::new(
                        "mute_restore",
                        Some(target),
                        None,
                        "failed",
                        Some(format!(
                            "attempt {}: {} ({})",
                            attempt + 1,
                            error.message,
                            error.code
                        )),
                    ));
                    last_error = format!("{} ({})", error.message, error.code);
                }
            }
        }
        ApplyOutcome::Failed { reason: last_error }
    }

    /// 记一轮结论（/api/status.mute_restore 的来源）。
    #[allow(clippy::too_many_arguments)]
    fn record(
        &self,
        state: &DaemonState,
        desired: Option<bool>,
        actual: Option<bool>,
        restore_state: RestoreState,
        blocked_reason: Option<String>,
        detail: Option<String>,
        restored_at: Option<String>,
    ) {
        let status = RestoreStatus {
            desired_mute: desired,
            actual_mute: actual,
            basis: self.basis,
            state: restore_state,
            blocked_reason,
            attempts: if restore_state == RestoreState::Failed {
                MAX_ATTEMPTS
            } else {
                0
            },
            last_attempt_at: if restore_state == RestoreState::Failed {
                Some(rfc3339_now())
            } else {
                None
            },
            restored_at,
            enabled: Some(self.config.is_enabled()),
            interval_ms: Some(self.config.interval_ms()),
            detail,
        };
        state.record_mute_restore(&status);
    }
}

/// 方案门：引擎此刻跑的必须就是 daemon 最后一次成功下发的方案（= 方案重推完成）。
///
/// 两道判据都要过：
/// 1. `plan_watch.in_sync`（看门狗最近一轮的结论）；
/// 2. **本轮刚取到的** status 里 `graph_id` 也等于 `plan_watch.desired_graph_id`。
///
/// 只看第一道有一个真实的竞态：rt-host 刚又重启（回到 `KHAEN_PLAN` 的静态方案）时，
/// 看门狗的上一轮结论可能还是 in_sync（最多 1 s 旧），此时解除静音会让**旧方案**出声。
/// 第二道用同一份快照当场对账，把窗口压到“快照之后”，方向只会是多等一轮（安全方向）。
fn plan_gate(plan: &Value, status: &Value) -> Gate {
    let phase = plan
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("not_started");
    match phase {
        "disabled" | "unsupported" => {
            return Gate::Blocked(format!(
                "the plan watchdog reports phase={phase}, so it cannot confirm that the engine runs the plan the daemon last pushed: unmuting would let an unknown plan become audible, so it stays blocked (KHAEN_PLAN_WATCH)"
            ))
        }
        _ => {}
    }
    if plan.get("in_sync").and_then(Value::as_bool) != Some(true) {
        return Gate::Pending(format!(
            "waiting for the daemon plan to land on the engine before unmuting (plan_watch.phase={phase}, in_sync=false): the engine still runs a different graph"
        ));
    }
    let desired = plan.get("desired_graph_id").and_then(Value::as_str);
    let engine = status.get("graph_id").and_then(Value::as_str);
    match (desired, engine) {
        (Some(desired), Some(engine)) if desired == engine => Gate::Clear,
        (Some(desired), engine) => Gate::Pending(format!(
            "the engine reports graph {engine:?} but the daemon last pushed {desired}: waiting for the plan watchdog to push it back before unmuting"
        )),
        (None, _) => Gate::Pending(
            "this daemon has not pushed a plan successfully yet (plan_watch.desired_graph_id is null): unmuting would be on top of an unverified plan".to_string(),
        ),
    }
}

/// 门闸结论。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Gate {
    /// 放行。
    Clear,
    /// 现在不行、条件会变（方案重推中 / 引擎还没起来 / 输入暂停 / 校准中）。
    Pending(String),
    /// 安全边界：条件不变就不能解除静音。
    Blocked(String),
}

/// 安全门：设备是否存在、输出是否在跑、是否安全故障、引擎是不是被保护静音、输入/校准是否在途。
///
/// 只看**保护/设备**引起的静音；用户自己的 program_mute（mute=true, runtime_state=muted）
/// 正是本模块要恢复的那一个，所以不拿 safe_mode 单独当判据（它包含 muted，见模块文档）。
fn safety_gate(status: &Value, monitor_requires_mute: bool) -> Gate {
    if monitor_requires_mute {
        return Gate::Blocked(
            "the daemon device supervisor has latched a safety fault (requires_mute=true): the engine stays muted until that clears (fail-closed)".to_string(),
        );
    }
    let runtime_state = status
        .get("runtime_state")
        .and_then(Value::as_str)
        .unwrap_or("");
    match runtime_state {
        "faulted" => {
            return Gate::Blocked(
                "the engine is in fail-closed safe mode after a fault (runtime_state=faulted, safe_mode=true): unmuting is refused until the fault is cleared".to_string(),
            )
        }
        "idle" | "starting" | "" => {
            return Gate::Pending(format!(
                "the engine has not started running yet (runtime_state={runtime_state:?}): waiting for its block loop"
            ));
        }
        _ => {}
    }
    // 硬件是否存在：**只认顶层 device_state**（rt-host 的设备生命周期：输出后端真的打不开/掉了）。
    //
    // 不能拿嵌套 /device/state 当判据（2026-12-13 四步 E2E 实测缺陷）：那是**可选的速率监督器**，
    // 没配 KHAEN_RATE_READ/KHAEN_RATE_ASSERT 时恒报 absent（attempts=0/since_ms=0/device_rate=null），
    // 而顶层 present + output_started=true + 块照常出。拿它当"设备不在"会让每次 rt-host 重启后的
    // 自动恢复永久 blocked（用户听到"重启后没声音"，只能人工发 mute op）。详见模块文档。
    let device_state = status.get("device_state").and_then(Value::as_str);
    if device_state == Some("absent") {
        return Gate::Blocked(device_absent_reason(status));
    }
    // 设备在，但输出后端还没起（output_started=false）：此刻没有块被写出去，mute=false 无法被
    // "出声"验证，也不该把数据面还没确认的恢复记成成功 -> 等它起来（pending）。
    let output_started = status.get("output_started").and_then(Value::as_bool);
    if device_state == Some("present") && output_started == Some(false) {
        return Gate::Pending(
            "rt-host reports the output device present (device_state=present) but its output backend has not started (output_started=false): no block is being written yet, so unmuting could not be verified; waiting for the output to start"
                .to_string(),
        );
    }
    if !status.get("fault").unwrap_or(&Value::Null).is_null() {
        return Gate::Blocked(
            "a safety fault is latched (status.fault is not null): unmuting is refused until the fault is cleared".to_string(),
        );
    }
    let mute = status.get("mute").and_then(Value::as_bool);
    let silent = status.get("silent").and_then(Value::as_bool);
    if silent == Some(true) && mute != Some(true) {
        return Gate::Blocked(
            "the output is silent for a safety/device reason while the user mute flag is off (silent=true, mute=false): unmuting is refused (fail-closed)".to_string(),
        );
    }
    if status.get("input_paused").and_then(Value::as_bool) == Some(true) {
        return Gate::Pending(
            "rt-host reports the input is paused (input_paused=true): unmuting waits until the input is running again".to_string(),
        );
    }
    if status.pointer("/calibration/mode").and_then(Value::as_str) == Some("calibration") {
        return Gate::Pending(
            "rt-host is in calibration mode (calibration.mode=calibration): unmuting waits until the measurement ends".to_string(),
        );
    }
    Gate::Clear
}

/// 设备真的不在的 blocked 原因（**区分"硬件不在"与"监督器未配置"**）。
///
/// 结论来自顶层 `device_state`（运行时设备生命周期）；嵌套 `device.state` 只作为现场线索
/// 原样带出，并明说它不是判据 —— 这样同一条 blocked 在本模块的文档里能直接对上：
/// 走到这里的都是"输出后端真的没有设备"，而 supervisor 未配置（嵌套 absent、顶层 present）
/// 根本不会走到这里，也不会挡恢复。
fn device_absent_reason(status: &Value) -> String {
    let supervisor = status
        .pointer("/device/state")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    format!(
        "the output device is absent (top-level device_state=absent from rt-host's device lifecycle, safe_mode=true):          the engine is fail-closed and an unmute would only be a lie.          This is the real hardware-presence signal of the output backend; the nested device.state={supervisor:?}          is the optional rate supervisor and is NOT used as the presence criterion (an unconfigured supervisor          reports absent while the output runs fine)"
    )
}

/// 有界回读：块边界生效 + 快照按块发布，回读可能滞后几十毫秒。
fn readback_confirms(state: &DaemonState, target: bool) -> bool {
    for attempt in 0..READBACK_ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(READBACK_SLEEP_MS));
        }
        if let LinkSnapshot::Socket { status, .. } = state.host_link().status_snapshot() {
            if status.get("mute").and_then(Value::as_bool) == Some(target) {
                return true;
            }
        }
    }
    false
}

/// RFC3339（UTC）时刻；状态里只给“什么时候试过/恢复过”。
fn rfc3339_now() -> String {
    crate::status::rfc3339_utc(SystemTime::now())
}

/// 只跑一轮（测试/一次性排障用；生产走 run 的循环）。
pub fn restore_once(state: &DaemonState) -> Option<String> {
    RestoreLoop::new(RestoreConfig::enabled()).tick(state, Instant::now())
}

/// 看门狗线程（main 启动时 spawn；阻塞循环，与 crate::plan_watch 同构）。
pub fn run(state: Arc<DaemonState>, config: RestoreConfig) {
    if !config.is_enabled() {
        state.record_mute_restore(&RestoreStatus::disabled(&config));
        return;
    }
    state.record_mute_restore(&RestoreStatus::starting(&config));
    let mut runtime = RestoreLoop::new(config);
    loop {
        std::thread::sleep(runtime.wait(Instant::now()));
        if let Some(line) = runtime.tick(&state, Instant::now()) {
            println!("khaen-daemon mute restore: {line}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_and_interval_parse_with_fail_closed_typos() {
        let default = RestoreConfig::parse(None, None).expect("default");
        assert!(default.is_enabled());
        assert_eq!(default.interval_ms(), DEFAULT_INTERVAL_MS);

        assert!(!RestoreConfig::parse(Some("0"), None)
            .expect("off")
            .is_enabled());
        assert!(!RestoreConfig::parse(Some("no"), None)
            .expect("off")
            .is_enabled());
        assert!(RestoreConfig::parse(Some("yes"), None)
            .expect("on")
            .is_enabled());

        assert!(RestoreConfig::parse(Some("maybe"), None).is_err());
        assert!(RestoreConfig::parse(None, Some("0")).is_err());
        assert!(RestoreConfig::parse(None, Some("abc")).is_err());
        assert_eq!(
            RestoreConfig::parse(None, Some("2000"))
                .expect("interval")
                .interval_ms(),
            2_000
        );
    }

    #[test]
    fn not_started_reports_pending_without_faking_restored() {
        let status = RestoreStatus::not_started();
        assert_eq!(status.state_str(), "pending");
        assert_eq!(status.desired_mute(), None);
        assert!(status.blocked_reason().is_none());
        assert!(status.to_json()["detail"].as_str().is_some());
    }

    /// 缺陷 2（2026-12-13 四步 E2E 实测）：顶层 present + 嵌套 device.state=absent
    /// （速率监督器未配置；字段形状见 evidence/11）不能被判成"设备不在"。
    #[test]
    fn the_rate_supervisor_is_not_a_device_presence_criterion() {
        let status = json!({
            "runtime_state": "running",
            "device_state": "present",
            "output_started": true,
            "device": {
                "state": "absent",
                "attempts": 0,
                "since_ms": 0,
                "device_rate": null,
                "rate_asserted": false,
            },
            "mute": true,
            "silent": true,
            "fault": null,
        });
        assert_eq!(
            safety_gate(&status, false),
            Gate::Clear,
            "an unconfigured rate supervisor must not block the unmute"
        );
    }

    /// 顶层 absent 才是"设备真的不在"：嵌套 supervisor 报 streaming 也不能放行（fail-closed 不变）。
    #[test]
    fn a_top_level_absent_device_still_blocks_with_a_reason_that_names_the_criterion() {
        let status = json!({
            "runtime_state": "running",
            "device_state": "absent",
            "output_started": false,
            "device": { "state": "streaming" },
            "mute": true,
            "silent": true,
            "fault": null,
        });
        match safety_gate(&status, false) {
            Gate::Blocked(reason) => {
                assert!(reason.contains("top-level device_state=absent"), "{reason}");
                assert!(reason.contains("device.state=\"streaming\""), "{reason}");
                assert!(
                    reason.contains("NOT used as the presence criterion"),
                    "the reason must separate the supervisor field from the criterion: {reason}"
                );
            }
            other => panic!("expected blocked, got {other:?}"),
        }
    }

    /// 顶层 present 但输出后端还没起（output_started=false）：pending（等输出真的跑起来），不发请求。
    #[test]
    fn a_present_device_without_a_started_output_keeps_pending() {
        let status = json!({
            "runtime_state": "running",
            "device_state": "present",
            "output_started": false,
            "device": { "state": "streaming" },
            "mute": true,
            "silent": true,
            "fault": null,
        });
        match safety_gate(&status, false) {
            Gate::Pending(reason) => {
                assert!(reason.contains("output_started=false"), "{reason}");
                assert!(
                    reason.contains("waiting for the output to start"),
                    "{reason}"
                );
            }
            other => panic!("expected pending, got {other:?}"),
        }
        // output_started 缺失（老快照）不新增判据：设备在、输出未知 -> 放行（与改动前一致）。
        let mut without = status.clone();
        without
            .as_object_mut()
            .expect("object")
            .remove("output_started");
        assert_eq!(safety_gate(&without, false), Gate::Clear);
    }

    #[test]
    fn the_failure_cooldown_grows_and_is_capped() {
        let config = RestoreConfig::enabled();
        assert_eq!(config.failure_cooldown(1), Duration::from_millis(1_000));
        assert_eq!(config.failure_cooldown(2), Duration::from_millis(2_000));
        assert_eq!(config.failure_cooldown(4), Duration::from_millis(8_000));
        assert_eq!(
            config.failure_cooldown(10),
            Duration::from_millis(FAILURE_COOLDOWN_MAX_MS)
        );
    }
}
