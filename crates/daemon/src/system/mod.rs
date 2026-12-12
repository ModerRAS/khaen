//! 系统信息 / 日志 / 诊断 / 改密 / 重启 API（T46；M6 系统页后端提前到本轮）。
//!
//! 端点（全部挂到全局 auth 中间件之下；只有 /healthz 匿名）：
//! - GET /api/system/info：版本三口径（crate_version / release_version / commit）、构建信息、
//!   主机信息、服务状态（khaen-daemon / khaen-rt-host 的 active/enabled/pid）、声卡设备、
//!   控制通道实况、重启能力；缺失字段一律 null + reasons（字段路径 -> 原因）。
//! - GET /api/system/logs?unit=daemon|rt-host&lines=N：journalctl -u ... -n N --no-pager 最近 N 行，
//!   N 上限 500；journalctl 不可用返回 503 logs_unavailable + details.reason（不 500、不假成功）。
//! - GET /api/system/diagnostics：合并 status + system info + 设备 + 最近日志摘要的 JSON 下载，
//!   Content-Disposition 带文件名；不包含密码 / 会话 token / CSRF 等敏感字段。
//! - POST /api/system/password：{old,new}，复用 M1 认证语义（必须登录 + CSRF；旧密码错
//!   401 invalid_credentials；新密码短 400 invalid_password；成功作废旧会话并下发新会话）。
//! - POST /api/system/restart：{target:"rt-host"}，只有 KHAEN_ALLOW_RESTART=1 才启用
//!   （systemctl restart khaen-rt-host）；daemon 自身重启不实现（501 + reason）。
//!
//! 数据来源全部真实：build.rs 的构建期常量（release 版本 / commit / rustc / profile / target）、
//! 启动时注入的 DaemonState（bind / state_dir / rt_status_file / uptime）、host_link 的实况
//! 快照，以及 SystemProbe（/proc、systemctl、journalctl）的现场采集。采集失败只降级为
//! null + 原因，绝不编造数值，也绝不因为一条命令失败返回 500。
//!
//! 平台说明：SystemProbe 的默认实现 NativeProbe 在 Linux 上读 /proc、/etc/os-release 并调用
//! systemctl/journalctl；Windows 本机这些路径/命令不存在，因而如实全 null + 原因。测试通过
//! 注入假 SystemProbe（或 fake /proc 目录 + 假命令执行器）覆盖全部逻辑；真机 systemctl /
//! journalctl 语义属 NOT_RUN（由 CI / N150 覆盖）。

pub mod api;
pub mod build_info;
pub mod probe;
pub mod ptp;

use std::sync::Arc;

use axum::routing::{get, post};
use axum::Router;

use crate::DaemonState;

pub use build_info::BuildInfo;
pub use probe::{DeviceInfo, HostPaths, NativeProbe, ServiceSnapshot, SystemProbe};

/// /api/system/info 的 schema（前端 T47 按需校验；存在必须匹配）。
pub const INFO_SCHEMA: &str = "khaen-system-info/v1";
/// /api/system/logs 的 schema。
pub const LOGS_SCHEMA: &str = "khaen-system-logs/v1";
/// /api/system/diagnostics 下载内容的 schema。
pub const DIAGNOSTICS_SCHEMA: &str = "khaen-diagnostics/v1";
/// 日志行数默认值（前端默认请求 200）。
pub const DEFAULT_LOG_LINES: usize = 200;
/// 日志行数上限（超过 400 invalid_request）。
pub const MAX_LOG_LINES: usize = probe::MAX_LOG_LINES;
/// 允许重启的目标（daemon 自身重启不实现）。
pub const RESTART_TARGET: &str = "rt-host";
/// 重启开关的环境变量（启动时解析进 DaemonState，handler 不读环境）。
pub const RESTART_ENV: &str = "KHAEN_ALLOW_RESTART";

/// 引擎启停（start/stop khaen-rt-host）的开关；默认关闭。
pub const ENGINE_ENV: &str = "KHAEN_ALLOW_ENGINE_CONTROL";
/// rt-host 的 systemd unit 名。
pub const RT_HOST_UNIT: &str = probe::RT_HOST_UNIT;
/// daemon 的 systemd unit 名。
pub const DAEMON_UNIT: &str = probe::DAEMON_UNIT;

/// 稳定错误码（客户/前端按码分支，不随文案变化）。
pub mod error_code {
    /// 参数错（unit/lines/target/body 非法）。
    pub const INVALID_REQUEST: &str = "invalid_request";
    /// 新密码不满足最小长度（T47 契约的稳定码，与 /api/auth/password 的 weak_password 区分）。
    pub const INVALID_PASSWORD: &str = "invalid_password";
    /// 旧密码错（复用 M1 语义）。
    pub const INVALID_CREDENTIALS: &str = "invalid_credentials";
    /// journalctl 不可用/超时/退出码非 0。
    pub const LOGS_UNAVAILABLE: &str = "logs_unavailable";
    /// 重启未启用（KHAEN_ALLOW_RESTART 未设置）。
    pub const RESTART_DISABLED: &str = "restart_disabled";
    /// 目标不支持（daemon 自身重启）。
    pub const NOT_IMPLEMENTED: &str = "not_implemented";
    /// 501 的合同码（docs/API.md §1：op 存在但未实现 = unsupported）。
    pub const UNSUPPORTED: &str = "unsupported";
    /// systemctl restart 失败。
    pub const RESTART_FAILED: &str = "restart_failed";
    /// 未预期的内部错误（采集/存储任务 panic 等）。
    pub const INTERNAL_ERROR: &str = "internal_error";
}

/// 逻辑日志单元 -> systemd unit 名。
pub fn log_unit_name(logical: &str) -> Option<&'static str> {
    match logical {
        "daemon" => Some(DAEMON_UNIT),
        "rt-host" | "rt_host" => Some(RT_HOST_UNIT),
        _ => None,
    }
}

/// 重启能力（启动时由 KHAEN_ALLOW_RESTART 解析；fail-closed：只有明确开启才允许）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestartPolicy {
    allowed: bool,
    reason: Option<String>,
}

impl RestartPolicy {
    /// 允许 rt-host 重启（测试/显式配置用）。
    pub fn enabled() -> Self {
        Self {
            allowed: true,
            reason: None,
        }
    }

    /// 不允许重启，并携带原因。
    pub fn disabled(reason: impl Into<String>) -> Self {
        Self {
            allowed: false,
            reason: Some(reason.into()),
        }
    }

    /// 从进程环境解析（daemon 入口唯一读 KHAEN_ALLOW_RESTART 的地方）。
    pub fn from_env() -> Self {
        Self::from_value(std::env::var(RESTART_ENV).ok().as_deref())
    }

    /// 纯解析（测试不读进程环境）：只有 "1" 启用；未设置/空/其它值一律不启用并带原因。
    pub fn from_value(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            None | Some("") => Self::disabled(format!(
                "{RESTART_ENV} is not set: restarting rt-host is disabled (set {RESTART_ENV}=1 to enable)"
            )),
            Some("1") => Self::enabled(),
            Some("0") => Self::disabled(format!(
                "{RESTART_ENV}=0: restarting rt-host is explicitly disabled"
            )),
            Some(other) => Self::disabled(format!(
                "{RESTART_ENV}={other:?} is not recognized: only \"1\" enables restart"
            )),
        }
    }

    /// 是否允许重启。
    pub fn allowed(&self) -> bool {
        self.allowed
    }

    /// 不允许时的原因（允许时为 None）。
    pub fn reason(&self) -> Option<&str> {
        self.reason.as_deref()
    }
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self::from_value(None)
    }
}

/// 引擎启停能力（KHAEN_ALLOW_ENGINE_CONTROL；fail-closed，只有明确开启才允许）。
///
/// 复用 RestartPolicy 的形状（allowed + reason），只是文案与开关不同：
/// 默认允许 daemon 随意起停声卡是危险的，必须显式打开。
pub fn engine_policy_from_env() -> RestartPolicy {
    engine_policy_from_value(std::env::var(ENGINE_ENV).ok().as_deref())
}

/// 纯解析引擎启停开关（测试不读进程环境）：只有 "1" 启用，其余值一律不启用并带原因。
///
/// **单一真源**：daemon 启动时用它得到 `DaemonState::engine_policy`；`POST /api/system/engine`
/// 的守卫与 `GET /api/system/info` 的 `engine` 能力块读的是同一份策略，不各抄一份判断，
/// 所以 info 说"不能点"时端点必然 403，反之亦然。
pub fn engine_policy_from_value(raw: Option<&str>) -> RestartPolicy {
    match raw.map(str::trim) {
        Some("1") => RestartPolicy::enabled(),
        Some("0") => RestartPolicy::disabled(format!(
            "{ENGINE_ENV}=0: starting/stopping the engine is explicitly disabled"
        )),
        None | Some("") => RestartPolicy::disabled(format!(
            "{ENGINE_ENV} is not set: starting/stopping the engine is disabled (set {ENGINE_ENV}=1 to enable)"
        )),
        Some(other) => RestartPolicy::disabled(format!(
            "{ENGINE_ENV}={other:?} is not recognized: only \"1\" enables engine control"
        )),
    }
}

/// `/api/system/info` 的 `engine.source`：门禁值只来自 `ENGINE_ENV`（加法字段的来源标签）。
///
/// 与环境变量名同一处定义，避免 info 里另写一份 `"env:KHAEN_ALLOW_ENGINE_CONTROL"` 字面量。
pub fn engine_policy_source() -> String {
    format!("env:{ENGINE_ENV}")
}

/// 组装 /api/system/* 路由（挂到全局 auth 中间件之下；/healthz 由 lib::router 直接注册）。
pub fn routes() -> Router<Arc<DaemonState>> {
    Router::new()
        .route("/api/system/info", get(api::info))
        .route("/api/system/logs", get(api::logs))
        .route("/api/system/diagnostics", get(api::diagnostics))
        .route("/api/system/password", post(api::password))
        .route("/api/system/restart", post(api::restart))
        .route("/api/system/engine", post(api::engine))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_policy_from_value_is_fail_closed() {
        // 只有明确 "1"（允许两侧空白）才开启；其余一律关，并给能照着改的原因。
        assert!(engine_policy_from_value(Some("1")).allowed());
        assert!(engine_policy_from_value(Some(" 1 ")).allowed());
        for raw in [None, Some(""), Some("0"), Some("yes"), Some("true")] {
            let policy = engine_policy_from_value(raw);
            assert!(!policy.allowed(), "{raw:?} 不能启用引擎控制");
            let reason = policy.reason().expect("关闭时必须带原因");
            assert!(reason.contains(ENGINE_ENV), "{raw:?}: {reason}");
        }
    }

    #[test]
    fn engine_policy_source_names_the_env_switch() {
        // info.engine.source 的唯一来源：与 ENGINE_ENV 常量同处定义。
        assert_eq!(engine_policy_source(), format!("env:{ENGINE_ENV}"));
        assert_eq!(engine_policy_source(), "env:KHAEN_ALLOW_ENGINE_CONTROL");
    }
}
