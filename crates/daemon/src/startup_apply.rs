//! 启动下发（T303）：daemon 起来、host link 就绪后，把**当前** model.json 编译并下发给引擎。
//!
//! # 为什么需要
//!
//! 下发只发生在写请求里（PUT /api/routing、通道属性、低音、校准 apply）：`model::apply_model`
//! 只在写路径被调用，**启动路径不调用**。于是设备重启后引擎跑的是“上一次推送的方案”：
//! 用户改了 model.json 却没重新推（或写请求失败过、或换了引擎进程），引擎与 model.json 已经
//! 分叉，而且**看不出来**——`/api/status` 的 `plan.graph_id/version` 是 rt-host 自报的，
//! 对得上就没人会怀疑它跑的是旧方案。
//!
//! 选择：启动时**复用现有写路径的整条链**（编译 -> prepare -> 落盘 -> commit，见
//! `crate::model::apply_model`），本模块只负责“什么时候触发、跳过还是失败、怎么如实上报”。
//! 不新写一套编译逻辑：编译规则、指纹校验、校准产物取舍、块边界换图都只有一份实现，
//! 否则启动下发与写路径迟早分叉成两种口径。
//!
//! # 备选（被否掉的做法）
//!
//! - **在 main 里同步 apply、失败就退出**：违反“下发失败不能阻止 daemon 启动”。rt-host 可能
//!   还没起、设备可能还没就绪；daemon 起不来会让 WebUI 完全不可用，连排障都得 SSH。
//! - **只在 model.json 的 mtime 变化时下发**：mtime 不是真相（拷贝文件、容器挂载、时钟回拨
//!   都会骗人）；而“每次启动都下发一次”是幂等的——方案按内容寻址，rt-host 换图是块边界
//!   动作，代价只是启动时一次 prepare + commit。
//! - **启动时先读 rt-host 的 actual_version 再决定要不要下发**：daemon 不知道 rt-host 上次
//!   生效的是哪一版 model.json（方案文件里没有 config_version），判断依据不存在，不编。
//! - **不等 host link、直接失败**：设备上 daemon 与 rt-host 的启动顺序不保证，
//!   “先失败再让人手点一下”正是本任务要消灭的静默分叉；所以有界等待（默认 5 s）后才失败。
//! - **下发失败时把 daemon 标成不可用/返回 503**：失败只影响“引擎此刻跑的是不是最新方案”，
//!   其余控制面（读配置、改配置、排障）必须照常可用；如实写进 `/api/status` 的
//!   `startup_apply.reason` 即可。
//!
//! # 边界（什么情况下不成立）
//!
//! - 等待是**有界**的：超时就 Failed 并继续服务，不无限重试、也不在后台偷偷补做
//!   （那会变成第二个状态机）。用户下一次写请求仍会正常下发。
//! - 每次启动下发成功都会让 `config_version` +1（commit 成功的既有语义：一次生效 = 一个版本）。
//! - “用户正在编辑”的判断只看 daemon **能看见**的两件事：模型写事务在途
//!   （`crate::model::ModelStore::writes_in_flight`）、channels 热重配草稿未提交
//!   （`crate::channels_mirror::ChannelsMirror::has_pending`）。rt-host 侧的 prepare 草稿
//!   daemon 看不见（契约 B 没有查询草稿的 op）：启动下发会 prepare 新方案，使 daemon 重启
//!   之前留下的旧 token 失效——如实写在这里，不假装能检测到。
//! - 编译期（毫秒级）与用户写请求的极端交错：`apply_model_if_version` 在编译前比对
//!   `config_version`，不一致就放弃；但检查与落盘之间仍有窗口（写路径本身也是
//!   “读快照 -> 编译 -> 落盘”，没有全局事务）。这个窗口不为启动下发单独加锁。
//!
//! # 违背信号（后续出现这些做法说明偏离原目的）
//!
//! - 启动下发里出现第二套编译/校验/指纹逻辑；
//! - 失败被吞成成功（`ok:true` 但引擎没换图），或失败时退出进程/让控制面不可用；
//! - 明明有未提交草稿还照常下发（覆盖用户正在进行的编辑）；
//! - 为了“启动快”把等待改成无限重试或后台轮询补做。
//!
//! # 实测 / NOT_RUN
//!
//! 单元测试（假 host link，Windows 可跑）：调用并收到 plan、失败仍可用且状态带原因、
//! 开关关闭不调用、草稿在途跳过、host link 就绪超时、开关解析。
//! Linux 真机（N150）“重启后引擎真的跑新方案”为 **NOT_RUN**：设备正在放音，任务禁止碰设备。

use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::model::{self, Runtime};
use crate::DaemonState;

/// 开关环境变量：`1`/`on`/`true`/`yes`（默认）= 启动时下发；`0`/`off`/`false`/`no` = 关闭。
pub const ENV_APPLY_ON_START: &str = "KHAEN_APPLY_ON_START";
/// 等 host link 就绪的默认上限（毫秒）：设备上 rt-host 与 daemon 的启动顺序不保证。
pub const DEFAULT_READY_TIMEOUT_MS: u64 = 5_000;
/// 就绪轮询间隔（毫秒）。
pub const DEFAULT_POLL_MS: u64 = 250;
/// 启动下发还没跑完（或没被触发）时 `/api/status` 的 reason：不是失败，是“还没有结论”。
pub const NOT_RUN_REASON: &str = "the startup model apply has not produced an outcome yet: it runs right after the daemon starts and first waits (bounded) for the rt-host control link; no plan was pushed by it so far";

/// 启动下发开关（启动时解析一次，注入运行期；handler/状态不读环境变量）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApplyOnStartConfig {
    enabled: bool,
}

impl Default for ApplyOnStartConfig {
    fn default() -> Self {
        Self::enabled()
    }
}

impl ApplyOnStartConfig {
    /// 开启（默认）。
    pub fn enabled() -> Self {
        Self { enabled: true }
    }

    /// 关闭（排障用：`KHAEN_APPLY_ON_START=0`）。
    pub fn disabled() -> Self {
        Self { enabled: false }
    }

    /// 是否开启。
    pub fn is_enabled(self) -> bool {
        self.enabled
    }

    /// 纯解析（测试不读进程环境）：缺失/空串 = 默认开启；拼错的值返回稳定错误。
    ///
    /// 未知值**启动即失败**（与 bind/`KHAEN_RT_*`/`KHAEN_SPEAKER_TEST` 同样的 fail-closed
    /// 策略）：排障开关拼错时静默按“开启”跑，会让人以为开关没生效。
    pub fn parse(value: Option<&str>) -> Result<Self, String> {
        let Some(raw) = value else {
            return Ok(Self::enabled());
        };
        let value = raw.trim();
        if value.is_empty() {
            return Ok(Self::enabled());
        }
        match value.to_ascii_lowercase().as_str() {
            "1" | "true" | "on" | "yes" => Ok(Self::enabled()),
            "0" | "false" | "off" | "no" => Ok(Self::disabled()),
            _ => Err(format!(
                "invalid {ENV_APPLY_ON_START} value {raw:?}: expected 1/on/true/yes (default) or 0/off/false/no"
            )),
        }
    }

    /// 从进程环境解析（daemon 入口；唯一读这个变量的地方）。
    pub fn from_env() -> Result<Self, String> {
        Self::parse(std::env::var(ENV_APPLY_ON_START).ok().as_deref())
    }
}

/// 启动下发的运行参数（生产用默认值；测试注入极短超时，不阻塞用例）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartupApplyOptions {
    /// 等 host link 就绪的上限（0 = 只探一次，不等）。
    pub ready_timeout: Duration,
    /// 就绪轮询间隔。
    pub poll_interval: Duration,
}

impl Default for StartupApplyOptions {
    fn default() -> Self {
        Self {
            ready_timeout: Duration::from_millis(DEFAULT_READY_TIMEOUT_MS),
            poll_interval: Duration::from_millis(DEFAULT_POLL_MS),
        }
    }
}

/// 一次启动下发的结果（main 打一行日志，`/api/status.startup_apply` 用它上报）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupApplyOutcome {
    /// 已下发：引擎现在跑的是 model.json 编译出的方案。
    Applied {
        /// 下发后的配置版本（commit 成功的既有语义：+1）。
        version: u64,
        /// 方案 graph_id（内容寻址）。
        graph_id: String,
    },
    /// 主动跳过（没有 model.json / 用户编辑在途）；**不是失败**，引擎保持原样。
    Skipped {
        /// 人读原因（`/api/status.startup_apply.reason` 原样用它）。
        reason: String,
    },
    /// 下发失败（daemon 继续服务；原因如实上报）。
    Failed {
        /// 人读原因（含稳定错误码）。
        reason: String,
    },
    /// 开关关闭（`KHAEN_APPLY_ON_START=0`）：什么都没做。
    Disabled,
}

impl StartupApplyOutcome {
    /// 是否真的下发了（`/api/status.startup_apply.ok`）。
    pub fn ok(&self) -> bool {
        matches!(self, Self::Applied { .. })
    }

    /// 是否“主动跳过”（开关关闭也算跳过：没有失败，只是没做）。
    pub fn skipped(&self) -> bool {
        matches!(self, Self::Skipped { .. } | Self::Disabled)
    }

    /// 人读原因（成功时为 None）。
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Skipped { reason } | Self::Failed { reason } => Some(reason),
            Self::Applied { .. } => None,
            Self::Disabled => Some(DISABLED_REASON),
        }
    }

    /// `/api/status.startup_apply`（加法字段：`{ok, applied, skipped, reason, config_version, graph_id}`）。
    pub fn to_json(&self) -> Value {
        match self {
            Self::Applied { version, graph_id } => json!({
                "ok": true,
                "applied": true,
                "skipped": false,
                "reason": Value::Null,
                "config_version": version,
                "graph_id": graph_id,
                "detail": "the engine now runs the plan compiled from the current model.json at startup",
            }),
            Self::Skipped { reason } => json!({
                "ok": false,
                "applied": false,
                "skipped": true,
                "reason": reason,
                "config_version": Value::Null,
                "graph_id": Value::Null,
                "detail": "the startup apply deliberately did nothing; the engine keeps the previously pushed plan",
            }),
            Self::Failed { reason } => json!({
                "ok": false,
                "applied": false,
                "skipped": false,
                "reason": reason,
                "config_version": Value::Null,
                "graph_id": Value::Null,
                "detail": "the startup apply failed; the daemon keeps serving and the engine may still run the previously pushed plan until the next successful write",
            }),
            Self::Disabled => json!({
                "ok": false,
                "applied": false,
                "skipped": true,
                "reason": DISABLED_REASON,
                "config_version": Value::Null,
                "graph_id": Value::Null,
                "detail": "the startup apply is switched off by configuration",
            }),
        }
    }

    /// 启动日志的一行（与 main 其它 `khaen-daemon ...` 行同风格）。
    pub fn line(&self) -> String {
        match self {
            Self::Applied { version, graph_id } => format!(
                "startup apply: the engine now runs the plan compiled from model.json (config_version={version} graph_id={graph_id})"
            ),
            Self::Skipped { reason } => format!("startup apply skipped: {reason}"),
            Self::Failed { reason } => format!(
                "startup apply FAILED (the daemon keeps running; the engine may still run the previously pushed plan): {reason}"
            ),
            Self::Disabled => format!("startup apply disabled: {DISABLED_REASON}"),
        }
    }
}

/// 开关关闭时 `/api/status` 里那条 reason（唯一的文案来源，测试钉住它提到环境变量）。
const DISABLED_REASON: &str = "the startup model apply is disabled by KHAEN_APPLY_ON_START=0 (debug switch): the daemon does not push model.json at startup";

/// 还没跑出结论时 `/api/status.startup_apply` 的值（`ok: null` + 原因，不编成 false）。
pub fn not_run_json() -> Value {
    json!({
        "ok": Value::Null,
        "applied": false,
        "skipped": false,
        "reason": NOT_RUN_REASON,
        "config_version": Value::Null,
        "graph_id": Value::Null,
        "detail": "no startup apply outcome has been recorded in this process yet",
    })
}

/// 生产入口：按默认参数跑一次启动下发，并把结果记到 [`DaemonState`]（`/api/status` 的来源）。
///
/// 调用方（`main`）把它放在**后台线程**里：失败/等待都不能阻止 daemon 启动与服务。
pub fn run(state: &DaemonState, config: ApplyOnStartConfig) -> StartupApplyOutcome {
    run_with(state, config, StartupApplyOptions::default())
}

/// 同 [`run`]，参数可注入（测试用极短的就绪超时）。
pub fn run_with(
    state: &DaemonState,
    config: ApplyOnStartConfig,
    options: StartupApplyOptions,
) -> StartupApplyOutcome {
    let outcome = decide_and_apply(state, config, options);
    state.record_startup_apply(&outcome);
    outcome
}

/// 一次“把当前 model.json 编译并下发”的失败分类（启动下发与看门狗共同使用）。
///
/// `skipped` 与 `Failed`/`Skipped` 两个结局一一对应：主动跳过 = 本来就不该下发（没有 model.json /
/// 用户编辑在途），不是失败；看门狗也不会因为“跳过”去接管。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApplyFailure {
    /// true = 主动跳过；false = 真的失败（原因会进 `/api/status.startup_apply.reason`）。
    pub skipped: bool,
    /// 人读原因（含稳定错误码或真实原因）。
    pub reason: String,
}

impl ApplyFailure {
    /// 主动跳过（不是失败）。
    fn skipped(reason: impl Into<String>) -> Self {
        Self {
            skipped: true,
            reason: reason.into(),
        }
    }

    /// 真的失败。
    fn failed(reason: impl Into<String>) -> Self {
        Self {
            skipped: false,
            reason: reason.into(),
        }
    }
}

/// 把**当前** model.json 编译并下发（启动下发与看门狗的唯一一条编译下发链）。
///
/// 顺序与语义见模块文档：任意一步失败都不留半截状态，原因原样带回给调用方。
/// 失败不写任何状态（调用方决定怎么上报）。
pub(crate) fn apply_current_model(
    state: &DaemonState,
    options: StartupApplyOptions,
) -> Result<model::Applied, ApplyFailure> {
    // T474：与 HTTP apply/rollback 及 HTTP model 写入共用 FLOW_LOCK。启动下发与看门狗重编译都在
    // std::thread 里运行，用 blocking_lock 等 handler 的 async guard 释放后再读快照/编译/CAS；
    // 否则可能在 merged apply 持锁期间读到旧快照并在其落盘后覆盖它。
    let _flow = crate::calibration::merged_rollback::lock_flow_blocking();
    let snapshot = state.model().snapshot();
    if let Some(error) = &snapshot.error {
        // fail-closed：读不懂的 model.json 绝不覆盖，也不拿它编方案（与写路径同一条防线）。
        return Err(ApplyFailure::failed(format!(
            "model.json cannot be used ({}); nothing was pushed and the file was left untouched",
            error.message()
        )));
    }
    if !snapshot.exists {
        return Err(ApplyFailure::skipped(
            "there is no model.json yet: a fresh install has no configured plan to compile (the startup seed creates the structure first); the engine keeps whatever plan it already runs",
        ));
    }
    if let Some(pending) = pending_edit(state) {
        return Err(ApplyFailure::skipped(pending.startup_reason()));
    }
    let runtime = wait_for_runtime(state, options).map_err(ApplyFailure::failed)?;
    let expected_version = snapshot.model.version;
    let mut candidate = snapshot.model.clone();
    // 与写路径同一套结构补齐（只补“有哪些输入/输出”，不补任何连接）：新装现场 content 可能还空着；
    // 空 cells 仍然是静音，绝不临时造一条连接。
    model::ensure_structure_with(&mut candidate, runtime.dac_channels);
    // 内容声道**每次都与当前 AES67 配置合并**（不是只补空表）：模型里已有旧声道时，新加的流
    // 必须补进来，否则启动下发把同一份 2 条声道的模型编译下发，矩阵里永远看不到新通道
    // （0.2.4 现场 2026-12-12）。合并结果随本次 apply 落盘。
    model::merge_content_from_runtime(&mut candidate, &runtime);
    candidate.normalize();
    model::apply_model_if_version(state, candidate, expected_version)
        .map_err(|error| ApplyFailure::failed(format!("{}: {}", error.code(), error.message())))
}

/// 决策 + 下发（不写状态；[`run_with`] 负责记录）。
fn decide_and_apply(
    state: &DaemonState,
    config: ApplyOnStartConfig,
    options: StartupApplyOptions,
) -> StartupApplyOutcome {
    if !config.is_enabled() {
        return StartupApplyOutcome::Disabled;
    }
    match apply_current_model(state, options) {
        Ok(applied) => StartupApplyOutcome::Applied {
            version: applied.model.version,
            graph_id: applied.graph_id,
        },
        Err(ApplyFailure {
            skipped: true,
            reason,
        }) => StartupApplyOutcome::Skipped { reason },
        Err(ApplyFailure {
            skipped: false,
            reason,
        }) => StartupApplyOutcome::Failed { reason },
    }
}

/// “用户正在编辑”的两类信号（daemon 能看见的全部来源）。
///
/// 启动下发与看门狗（`crate::plan_watch`）共用这一份判断，只是各自的措辞不同：一条实现，
/// 免得两条路径对“什么算正在编辑”给出不同答案。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingEdit {
    /// 模型写事务在途（数量）。
    ModelWrite {
        /// 在途的 apply 事务数。
        in_flight: usize,
    },
    /// channels 热重配草稿未提交。
    ChannelsDraft,
}

impl PendingEdit {
    /// 启动下发的措辞（原样进 `/api/status.startup_apply.reason`）。
    pub(crate) fn startup_reason(self) -> String {
        match self {
            Self::ModelWrite { in_flight } => format!(
                "a model write is already in flight in this daemon ({in_flight} apply transaction(s) started): the startup apply was skipped so it cannot overwrite the user's edit; that write pushes the whole model on its own"
            ),
            Self::ChannelsDraft => {
                "a channels hot-reconfiguration draft is pending (PUT /api/channels prepare has not been committed or aborted yet): the startup apply was skipped so it cannot race the user's edit; commit or abort that draft, then push the model again"
                    .to_string()
            }
        }
    }

    /// 看门狗的措辞（同一份判断；这一轮只是让位，下一轮再看）。
    pub(crate) fn watch_reason(self) -> String {
        match self {
            Self::ModelWrite { in_flight } => format!(
                "a model write is in flight in this daemon ({in_flight} apply transaction(s) started): the watchdog waits instead of overwriting the user's edit (that write pushes the whole model on its own)"
            ),
            Self::ChannelsDraft => {
                "a channels hot-reconfiguration draft is pending (PUT /api/channels prepare has not been committed or aborted yet): the watchdog waits instead of racing the user's edit"
                    .to_string()
            }
        }
    }
}

/// 看门狗/启动下发共用的“用户正在编辑”判断。
///
/// 只看 daemon 能看见的两个来源；rt-host 侧的 prepare 草稿不在契约 B 的查询范围里，
/// 见模块文档的“边界”。
pub(crate) fn pending_edit(state: &DaemonState) -> Option<PendingEdit> {
    let in_flight = state.model().writes_in_flight();
    if in_flight > 0 {
        return Some(PendingEdit::ModelWrite { in_flight });
    }
    if state.channels_mirror().has_pending() {
        return Some(PendingEdit::ChannelsDraft);
    }
    None
}

/// 有界等待 host link 就绪：运行期格式（block_frames/sample_rate/channels/流表）拿不到就编不了方案。
///
/// 设备上 daemon 与 rt-host 的启动顺序不保证，所以先等（默认 5 s），而不是立刻失败；
/// 超时如实带上探测到的真实原因。
fn wait_for_runtime(state: &DaemonState, options: StartupApplyOptions) -> Result<Runtime, String> {
    let deadline = Instant::now() + options.ready_timeout;
    loop {
        let (runtime, reasons) = model::probe_runtime(state);
        if let Some(runtime) = runtime {
            return Ok(runtime);
        }
        let reason = reasons.get("runtime").cloned().unwrap_or_else(|| {
            "the runtime format (block_frames/sample_rate/channels) is unknown".to_string()
        });
        if options.ready_timeout.is_zero() {
            return Err(format!("the host link was not ready: {reason}"));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            let timeout_ms = options.ready_timeout.as_millis();
            return Err(format!(
                "the host link did not become ready within {timeout_ms}ms: {reason}"
            ));
        }
        let nap = remaining.min(options.poll_interval);
        std::thread::sleep(if nap.is_zero() {
            Duration::from_millis(1)
        } else {
            nap
        });
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, SystemTime};

    use khaen_host::EngineConfig;
    use serde_json::{json, Value};

    use super::*;
    use crate::host_link::{HostLink, HostLinkConfig, Transport, TransportError, WireReply};
    use crate::model::{Cell, ContentChannel, Model};

    /// 测试用临时目录（Drop 时递归删除）。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "khaen-daemon-startup-apply-{}-{tag}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 假 rt-host：记录收到的每条契约 B 请求，按脚本答 channels_status / status / prepare / commit。
    ///
    /// 不碰 socket、不碰设备；`prepare_ok=false` 时 prepare 回服务端业务失败（验证失败路径）。
    #[derive(Debug)]
    struct FakeRtHost {
        calls: Mutex<Vec<Value>>,
        prepare_ok: AtomicBool,
    }

    impl FakeRtHost {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                prepare_ok: AtomicBool::new(true),
            })
        }

        fn set_prepare_ok(&self, ok: bool) {
            self.prepare_ok.store(ok, Ordering::SeqCst);
        }

        fn calls(&self) -> Vec<Value> {
            self.calls.lock().expect("calls").clone()
        }

        fn call_count(&self) -> usize {
            self.calls().len()
        }

        fn ops(&self) -> Vec<String> {
            self.calls()
                .iter()
                .filter_map(|call| call["op"].as_str().map(str::to_string))
                .collect()
        }
    }

    impl Transport for FakeRtHost {
        fn exchange(
            &self,
            request: &Value,
            _timeout: Duration,
        ) -> Result<WireReply, TransportError> {
            self.calls.lock().expect("calls").push(request.clone());
            match request["op"].as_str() {
                Some("channels_status") => Ok(WireReply::Success(json!({
                    "ok": true,
                    "input_mode": "aes67",
                    "current": {
                        "content_channels": 1,
                        "channels": 2,
                        "sample_rate": 48_000,
                        "block_frames": 128,
                        "plan_rate": 48_000,
                        "aes67_channels": 1,
                    },
                    "format": { "sample_rate": 48_000, "block_frames": 128 },
                }))),
                Some("status") => Ok(WireReply::Success(json!({ "ok": true }))),
                Some("prepare") => {
                    if self.prepare_ok.load(Ordering::SeqCst) {
                        Ok(WireReply::Success(json!({
                            "ok": true,
                            "engine_token": "tok-1",
                            "staged": true,
                        })))
                    } else {
                        Ok(WireReply::Failure {
                            code: "admission_rejected".to_string(),
                            message: "the plan exceeds the latency budget (scripted test failure)"
                                .to_string(),
                            body: json!({ "ok": false, "error": "admission_rejected" }),
                        })
                    }
                }
                Some("commit") => Ok(WireReply::Success(json!({
                    "ok": true,
                    "version": 1,
                    "graph_id": "graph-1",
                    "applied_block": 7,
                }))),
                other => Ok(WireReply::Failure {
                    code: "unsupported".to_string(),
                    message: format!("op {other:?} is not served by this test rt-host"),
                    body: json!({ "ok": false, "error": "unsupported" }),
                }),
            }
        }
    }

    /// 一次保存过模型、并注入假 rt-host 控制通道的 daemon 状态。
    fn state_with_fake(
        tag: &str,
        fake: &Arc<FakeRtHost>,
        save_model: bool,
    ) -> (TempDir, DaemonState) {
        let dir = TempDir::new(tag);
        let build = DaemonState::new_with_auth(
            EngineConfig {
                block_frames: 128,
                sample_rate: 48_000,
                input_channels: 1,
                output_channels: 2,
            },
            crate::auth::AuthConfig::for_tests(&dir.0),
        )
        .expect("daemon state");
        let concrete: Arc<FakeRtHost> = Arc::clone(fake);
        let transport: Arc<dyn Transport> = concrete;
        let link: Arc<HostLink> = HostLink::with_transport(
            HostLinkConfig::rt_host("/nonexistent/khaen-startup-apply-test.sock"),
            transport,
        );
        let state = build.with_host_link(link);
        if save_model {
            state
                .model()
                .save(wired_model())
                .expect("save model.json before the startup apply");
        }
        (dir, state)
    }

    /// 一份“有真实连接”的模型：content c0（运行期合成总线的 0 槽）-> motu:0，增益 -6 dB。
    ///
    /// 流 id 用 `bus`：`streams_for` 在 AES67 settings 文件不可读时退回的合成总线就是这个 id
    /// （测试状态目录里没有 settings 文件），所以折算能对上，方案不是空图。
    fn wired_model() -> Model {
        let mut model = Model::empty(2);
        model.content = vec![ContentChannel {
            id: "c0".to_string(),
            label: "L".to_string(),
            stream_id: "bus".to_string(),
            channel_in_stream: 0,
            orphaned: false,
        }];
        model.cells = vec![Cell {
            in_channel: "c0".to_string(),
            out_channel: "motu:0".to_string(),
            gain_db: -6.0,
            connected: true,
            last_connected_gain_db: Some(-6.0),
            connected_at_version: Some(0),
            filter: None,
        }];
        model
    }

    /// 测试用极短就绪窗口：不阻塞用例，但仍然走“探一次再决定”的真实路径。
    fn quick_options() -> StartupApplyOptions {
        StartupApplyOptions {
            ready_timeout: Duration::from_millis(200),
            poll_interval: Duration::from_millis(5),
        }
    }

    #[test]
    fn apply_on_start_switch_parses_env_values_and_rejects_typos() {
        for value in ["1", "on", "ON", "true", "yes", " true "] {
            assert!(
                ApplyOnStartConfig::parse(Some(value))
                    .expect("valid value")
                    .is_enabled(),
                "{value} must enable the startup apply"
            );
        }
        for value in ["0", "off", "OFF", "false", "no"] {
            assert!(
                !ApplyOnStartConfig::parse(Some(value))
                    .expect("valid value")
                    .is_enabled(),
                "{value} must disable the startup apply"
            );
        }
        // 未设置 / 空串 = 默认开启。
        assert!(ApplyOnStartConfig::parse(None).expect("unset").is_enabled());
        assert!(ApplyOnStartConfig::parse(Some("  "))
            .expect("blank")
            .is_enabled());
        assert!(ApplyOnStartConfig::default().is_enabled());
        // 拼错的值 fail-closed（不静默按开启跑，否则会让人以为开关没生效）。
        let error = ApplyOnStartConfig::parse(Some("maybe")).expect_err("typo");
        assert!(error.contains(ENV_APPLY_ON_START), "{error}");
        assert!(error.contains("maybe"), "{error}");
    }

    /// ① 启动下发被调用：假 host link 真的收到编译好的方案（prepare 的路径存在且 sha256 对得上），
    /// 并在 commit 成功后把 config_version 推到 1、`/api/status` 报 ok:true。
    #[test]
    fn startup_apply_pushes_the_current_model_to_the_host_link() {
        let fake = FakeRtHost::new();
        let (_dir, state) = state_with_fake("pushes", &fake, true);
        assert_eq!(state.model().version(), 0);

        let outcome = run_with(&state, ApplyOnStartConfig::enabled(), quick_options());
        match &outcome {
            StartupApplyOutcome::Applied { version, graph_id } => {
                assert_eq!(*version, 1, "commit 成功后的既有语义：config_version +1");
                assert!(!graph_id.is_empty(), "graph_id 必须来自真实方案内容");
            }
            other => panic!("expected an applied startup push, got {other:?}"),
        }

        // 假 host link 收到的 op 顺序：先探运行期，再 prepare，最后 commit。
        let ops = fake.ops();
        assert!(ops.contains(&"channels_status".to_string()), "{ops:?}");
        let prepare_at = ops
            .iter()
            .position(|op| op == "prepare")
            .unwrap_or_else(|| panic!("prepare was never sent to the host link: {ops:?}"));
        let commit_at = ops
            .iter()
            .position(|op| op == "commit")
            .unwrap_or_else(|| panic!("commit was never sent to the host link: {ops:?}"));
        assert!(prepare_at < commit_at, "prepare 必须先于 commit：{ops:?}");

        // prepare 请求带着真实编译产物：公告的路径存在，且 sha256 与文件内容一致（不是编的）。
        let calls = fake.calls();
        let prepare = &calls[prepare_at];
        let plan_path = prepare["plan_path"]
            .as_str()
            .expect("prepare must announce a plan_path");
        let plan_sha256 = prepare["plan_sha256"]
            .as_str()
            .expect("prepare must announce a plan_sha256");
        let bytes = std::fs::read(plan_path).unwrap_or_else(|error| {
            panic!("the announced plan file {plan_path} must exist: {error}")
        });
        assert_eq!(
            khaen_host::sha256_hex(&bytes),
            plan_sha256,
            "plan_sha256 must match the file the daemon announced"
        );
        // commit 用的是 prepare 发的 token。
        assert_eq!(calls[commit_at]["engine_token"], json!("tok-1"));

        // 落盘：model.json 的版本 +1，内容原样（启动下发不改用户的连接）。
        let raw: Value =
            serde_json::from_slice(&std::fs::read(state.model().path()).expect("model.json"))
                .expect("json");
        assert_eq!(raw["version"], json!(1));
        assert_eq!(raw["cells"].as_array().map(Vec::len), Some(1));
        assert_eq!(raw["cells"][0]["out_channel"], json!("motu:0"));

        // `/api/status`：ok:true + 版本 + graph_id（页面据此判断引擎跑的是不是最新方案）。
        let status = crate::status::aggregate(&state, SystemTime::now());
        assert_eq!(status["ok"], json!(true), "daemon 自身状态不受影响");
        assert_eq!(status["startup_apply"]["ok"], json!(true));
        assert_eq!(status["startup_apply"]["applied"], json!(true));
        assert_eq!(status["startup_apply"]["config_version"], json!(1));
        assert!(
            status["startup_apply"]["reason"].is_null(),
            "成功时没有 reason：{}",
            status["startup_apply"]
        );
    }

    /// ② 下发失败：daemon 仍可用（`/api/status` 照常聚合、写路径照常工作），状态里带真实原因，
    /// model.json 不被半截写入。
    #[test]
    fn a_failed_startup_apply_keeps_the_daemon_usable_and_reports_the_reason() {
        let fake = FakeRtHost::new();
        fake.set_prepare_ok(false);
        let (_dir, state) = state_with_fake("failed", &fake, true);
        let before = std::fs::read(state.model().path()).expect("model.json before");

        let outcome = run_with(&state, ApplyOnStartConfig::enabled(), quick_options());
        match &outcome {
            StartupApplyOutcome::Failed { reason } => {
                assert!(reason.contains("admission_rejected"), "{reason}");
            }
            other => panic!("expected a failed startup apply, got {other:?}"),
        }
        // 失败不落半截：model.json 与版本号都没动。
        assert_eq!(state.model().version(), 0);
        assert_eq!(
            std::fs::read(state.model().path()).expect("model.json after"),
            before,
            "a failed startup apply must not rewrite model.json"
        );

        // daemon 仍可用：状态聚合照常（ok:true），startup_apply 如实带原因。
        let status = crate::status::aggregate(&state, SystemTime::now());
        assert_eq!(status["ok"], json!(true), "daemon must keep serving");
        assert_eq!(status["schema"], json!(crate::status::SCHEMA));
        assert_eq!(status["startup_apply"]["ok"], json!(false));
        assert_eq!(status["startup_apply"]["skipped"], json!(false));
        assert_eq!(status["startup_apply"]["applied"], json!(false));
        let reason = status["startup_apply"]["reason"]
            .as_str()
            .expect("the failure reason must reach /api/status");
        assert!(reason.contains("admission_rejected"), "{reason}");

        // 写路径没被启动下发破坏：rt-host 恢复后，一次普通写（复用同一条编译链）照常生效。
        fake.set_prepare_ok(true);
        let applied = crate::model::apply_model(&state, state.model().model())
            .expect("the normal write path must still work after a failed startup apply");
        assert_eq!(applied.model.version, 1);
    }

    /// ③ 开关为 0：一次控制请求都不发（不探运行期、不 prepare、不 commit），状态里说明原因。
    #[test]
    fn the_disabled_switch_never_touches_the_host_link() {
        let fake = FakeRtHost::new();
        let (_dir, state) = state_with_fake("disabled", &fake, true);

        let outcome = run_with(&state, ApplyOnStartConfig::disabled(), quick_options());
        assert_eq!(outcome, StartupApplyOutcome::Disabled);
        assert_eq!(fake.call_count(), 0, "开关关闭时不许碰 host link");
        assert_eq!(state.model().version(), 0, "开关关闭时不改 model.json");

        let status = crate::status::aggregate(&state, SystemTime::now());
        assert_eq!(status["startup_apply"]["ok"], json!(false));
        assert_eq!(status["startup_apply"]["skipped"], json!(true));
        let reason = status["startup_apply"]["reason"]
            .as_str()
            .expect("the disabled switch must be explained");
        assert!(reason.contains(ENV_APPLY_ON_START), "{reason}");
        assert!(reason.contains("=0"), "{reason}");
    }

    /// 启动瞬间有模型写事务在途（用户编辑中）：跳过并记原因，不碰 host link；写事务结束后可正常下发。
    #[test]
    fn a_model_write_in_flight_makes_the_startup_apply_skip() {
        let fake = FakeRtHost::new();
        let (_dir, state) = state_with_fake("in-flight", &fake, true);

        let guard = state.model().begin_write();
        let outcome = run_with(&state, ApplyOnStartConfig::enabled(), quick_options());
        match &outcome {
            StartupApplyOutcome::Skipped { reason } => {
                assert!(reason.contains("in flight"), "{reason}");
                assert!(reason.contains("overwrite"), "{reason}");
            }
            other => panic!("expected a skipped startup apply, got {other:?}"),
        }
        assert_eq!(fake.call_count(), 0, "有在途编辑时不许下发");
        drop(guard);
        assert_eq!(state.model().writes_in_flight(), 0);

        // 写事务结束后照常下发（在途计数是 Drop 自减，不会永久卡住启动路径）。
        let outcome = run_with(&state, ApplyOnStartConfig::enabled(), quick_options());
        assert!(outcome.ok(), "expected an applied push, got {outcome:?}");
    }

    /// 有未提交的 channels 热重配草稿：同样跳过（那条编辑正在进行中）。
    #[test]
    fn a_pending_channels_draft_makes_the_startup_apply_skip() {
        let fake = FakeRtHost::new();
        let (_dir, state) = state_with_fake("channels-draft", &fake, true);
        state
            .channels_mirror()
            .put_pending(crate::channels_mirror::PendingRouting {
                token: "draft-1".to_string(),
                planned_generation: Some(3),
                base_mapping: None,
                target_mapping: vec![(0, 1)],
                mapping_changed: Some(true),
                recorded_at: "2026-12-11T00:00:00Z".to_string(),
            });

        let outcome = run_with(&state, ApplyOnStartConfig::enabled(), quick_options());
        match &outcome {
            StartupApplyOutcome::Skipped { reason } => {
                assert!(reason.contains("channels"), "{reason}");
                assert!(reason.contains("draft"), "{reason}");
            }
            other => panic!("expected a skipped startup apply, got {other:?}"),
        }
        assert_eq!(fake.call_count(), 0);
        state.channels_mirror().clear_pending();
        assert!(run_with(&state, ApplyOnStartConfig::enabled(), quick_options()).ok());
    }

    /// 没有 model.json（全新状态目录）：跳过并说明，不是失败，也不编任何方案。
    #[test]
    fn a_missing_model_file_is_skipped_not_failed() {
        let fake = FakeRtHost::new();
        let (_dir, state) = state_with_fake("no-model", &fake, false);
        assert!(!state.model().snapshot().exists);

        let outcome = run_with(&state, ApplyOnStartConfig::enabled(), quick_options());
        match &outcome {
            StartupApplyOutcome::Skipped { reason } => {
                assert!(reason.contains("no model.json"), "{reason}");
            }
            other => panic!("expected a skipped startup apply, got {other:?}"),
        }
        assert_eq!(fake.call_count(), 0);
        assert!(!state.model().path().exists(), "跳过时不许写 model.json");
    }

    /// host link 一直不可用：有界等待后失败（带真实原因），daemon 继续可用。
    #[test]
    fn an_unreachable_host_link_fails_after_the_bounded_wait() {
        #[derive(Debug)]
        struct DownRtHost;

        impl Transport for DownRtHost {
            fn exchange(
                &self,
                request: &Value,
                _timeout: Duration,
            ) -> Result<WireReply, TransportError> {
                Err(TransportError::Connect(format!(
                    "no rt-host socket in this test (op {:?})",
                    request["op"]
                )))
            }
        }

        let dir = TempDir::new("host-link-down");
        let state = DaemonState::new_with_auth(
            EngineConfig {
                block_frames: 128,
                sample_rate: 48_000,
                input_channels: 1,
                output_channels: 2,
            },
            crate::auth::AuthConfig::for_tests(&dir.0),
        )
        .expect("daemon state");
        let state = state.with_host_link(HostLink::with_transport(
            HostLinkConfig::rt_host("/nonexistent/khaen-startup-apply-down.sock"),
            Arc::new(DownRtHost),
        ));
        state.model().save(wired_model()).expect("save model");

        let outcome = run_with(
            &state,
            ApplyOnStartConfig::enabled(),
            StartupApplyOptions {
                ready_timeout: Duration::ZERO,
                poll_interval: Duration::from_millis(1),
            },
        );
        match &outcome {
            StartupApplyOutcome::Failed { reason } => {
                assert!(reason.contains("host link"), "{reason}");
                assert!(reason.contains("runtime"), "{reason}");
            }
            other => panic!("expected a failed startup apply, got {other:?}"),
        }
        // 失败之后 model.json 原样、daemon 状态聚合照常可用。
        assert_eq!(state.model().version(), 0);
        let status = crate::status::aggregate(&state, SystemTime::now());
        assert_eq!(status["ok"], json!(true));
        assert_eq!(status["startup_apply"]["ok"], json!(false));
        assert!(!status["startup_apply"]["reason"].is_null());
    }

    /// 状态里的“还没跑完”是 `ok:null` + 原因，不编成 false（没结论 ≠ 失败）。
    #[test]
    fn status_reports_ok_null_until_the_startup_apply_has_an_outcome() {
        let fake = FakeRtHost::new();
        let (_dir, state) = state_with_fake("not-run", &fake, true);
        let status = crate::status::aggregate(&state, SystemTime::now());
        assert!(
            status["startup_apply"]["ok"].is_null(),
            "{}",
            status["startup_apply"]
        );
        assert_eq!(status["startup_apply"]["applied"], json!(false));
        assert_eq!(status["startup_apply"]["skipped"], json!(false));
        let reason = status["startup_apply"]["reason"]
            .as_str()
            .expect("not-run must be explained");
        assert!(reason.contains("not produced an outcome"), "{reason}");
    }

    /// T474：启动下发在 FLOW_LOCK 被（模拟 HTTP 合并/回滚 handler）持有时，必须等锁释放后才读
    /// 快照/编译/发 prepare；否则它会在合并持锁窗口里读到旧 model 并在其后覆盖落盘。
    #[test]
    fn startup_apply_waits_for_the_calibration_flow_lock_before_preparing() {
        let fake = FakeRtHost::new();
        let (_dir, state) = state_with_fake("flow-lock", &fake, true);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let guard = runtime.block_on(crate::calibration::merged_rollback::lock_flow());
        let prepare_before = fake.ops().iter().filter(|op| *op == "prepare").count();
        std::thread::scope(|scope| {
            let handle =
                scope.spawn(|| run_with(&state, ApplyOnStartConfig::enabled(), quick_options()));
            std::thread::sleep(Duration::from_millis(200));
            assert_eq!(
                fake.ops().iter().filter(|op| *op == "prepare").count(),
                prepare_before,
                "T474: startup apply must wait for FLOW_LOCK before compiling/preparing"
            );
            drop(guard);
            let outcome = handle.join().expect("startup apply thread");
            match outcome {
                StartupApplyOutcome::Applied { version, graph_id } => {
                    assert_eq!(version, 1);
                    assert!(!graph_id.is_empty());
                }
                other => panic!("expected an applied startup apply, got {other:?}"),
            }
        });
        assert_eq!(
            fake.ops().iter().filter(|op| *op == "prepare").count(),
            prepare_before + 1
        );
    }
}
