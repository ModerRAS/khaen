//! 一键自动更新（T48）：检查 → 下载 → 校验 → 解包 → 校验 manifest → 交棒安装 → 重启后对账。
//!
//! 用户要求（2026-12-13）："做一个在后台点一下按钮，能够全都自动更新的功能"。
//!
//! 端点（语义见 docs/API.md 第 15 节；全部挂在全局 auth 中间件之下，写接口另需 CSRF）：
//! - GET  /api/update/status   当前版本 / 最近检查 / 最新版本 / job / 可回滚版本
//! - POST /api/update/check    拉取更新源元数据（只读；默认 GitHub Releases，KHAEN_UPDATE_SOURCE 可覆盖）
//! - POST /api/update/apply    202 开始更新 job（同刻只允许一个；拒绝降级；校验 sha256 与 manifest）
//! - POST /api/update/rollback 202 回滚到上一版本（脱离 daemon 生命周期执行 + 重启后对账）
//!
//! 为什么这么切（决策与备选）：
//! - **为什么 202 + job，而不是在请求里同步装完**：下载/校验/装包要几十秒到几分钟，还会重启
//!   daemon；同步请求必然超时，前端也看不到真实步骤。202 后由 job 每步落盘，前端轮询
//!   /api/update/status 拿**后端真实步骤与进度**（不造进度条）。
//! - **为什么安装必须脱离 daemon 生命周期**：deploy/install.sh 最后会 systemctl restart
//!   khaen-daemon；若它是 daemon 的子进程，就和 daemon 在同一个 cgroup 里，restart 时会被
//!   一并 SIGTERM（安装到一半）。所以用 systemd-run 起一个瞬态 unit（--collect），安装脚本
//!   在 daemon 的 unit 之外活到装完并重启服务。备选 setsid/nohup 子进程被否掉：进程组脱离
//!   挡不住 systemd 的 cgroup kill，属于假隔离。
//! - **为什么重启后才能知道成败**：安装成功的唯一真实证据是「新 daemon 起来后 /healthz 的
//!   版本 == 目标版本」。因此 job 在 handoff 前把 step 写成 installing + 目标版本 + 时间戳，
//!   新进程启动时 reconcile_startup 读状态文件收尾：版本一致记 succeeded；不一致记 failed 并
//!   **自动回滚**（调包里 deploy/rollback.sh，同样脱离生命周期执行）。若 daemon 根本没回来，
//!   下一次启动同样走到这条对账路径；若 daemon 还活着但安装脚本早退，则由看门狗按
//!   KHAEN_UPDATE_INSTALL_TIMEOUT_MS（默认 180 s）触发同一套对账（状态文件超时）。
//! - **为什么状态落盘而不是只放内存**：进程会被自己替换掉，内存里的 job 会丢；状态写
//!   <state_dir>/update-state.json（schema khaen-update-state/v1），重启后接着收尾，并让
//!   /api/update/status 在任意时刻都回答上次更新到底怎么了。
//! - **为什么不用新 crate**：本仓库依赖离线（--offline）且不新增外部依赖；sha256 复用
//!   khaen-core 的实现，tar.gz 解包走系统 tar（发布机与 N150 都是 GNU tar），https 下载走
//!   系统 curl/wget（N150 的部署脚本 install-and-verify.sh 已经强制要求 curl），http 用
//!   std 的最小实现（离线/测试用 file: 与 http: 即可）。
//!
//! 平台边界：真正的更新只在 Linux + systemd（systemd-run）上可用；其它平台
//! runner.available() 如实返回原因，apply/rollback 返回 503 E_UPDATE_UNSUPPORTED（不假装）。
//! 测试全部注入假更新源（file: 目录）、假执行器（只记录命令，绝不真装）、假磁盘探针。

pub mod api;
pub mod exec;
mod job;
pub mod source;

pub use api::routes;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::system::BuildInfo;

pub use exec::{DetachedCommand, DetachedRunner, DiskSpace, ExecReceipt, SystemDisk, SystemRunner};
pub use source::{FetchError, SystemTransport, UpdateTransport};

/// /api/update/status（以及 check/apply/rollback 响应）的 schema。
pub const STATUS_SCHEMA: &str = "khaen-update/v1";
/// 状态文件 schema（<state_dir>/update-state.json）。
pub const STATE_SCHEMA: &str = "khaen-update-state/v1";
/// 更新源文档的 schema（file: 离线源用；GitHub Releases 的原生 JSON 也接受）。
pub const SOURCE_SCHEMA: &str = "khaen-update-source/v1";

/// 默认更新源：GitHub Releases API。
pub const DEFAULT_SOURCE: &str = "https://api.github.com/repos/ModerRAS/khaen/releases";
/// 默认部署根（install.sh / rollback.sh 的 /opt/khaen 约定）。
pub const DEFAULT_DEPLOY_ROOT: &str = "/opt/khaen";
/// 交棒后等新 daemon 回来的默认超时（毫秒）：超过即按「安装没换版本」对账并自动回滚。
pub const DEFAULT_INSTALL_TIMEOUT_MS: u64 = 180_000;
/// 看门狗轮询间隔（毫秒）。
pub const DEFAULT_WATCHDOG_MS: u64 = 5_000;
/// 发布件资产名里的架构标记（GitHub 上同时有 x86_64 与 aarch64 两个包）。
pub const DEFAULT_ASSET_MARKER: &str = "linux-x86_64.tar.gz";

/// 环境变量（唯一读环境的地方是 main 里的 UpdateConfig::from_env；handler 不读环境）。
pub const ENV_ENABLE: &str = "KHAEN_UPDATE";
pub const ENV_SOURCE: &str = "KHAEN_UPDATE_SOURCE";
pub const ENV_DIR: &str = "KHAEN_UPDATE_DIR";
pub const ENV_DEPLOY_ROOT: &str = "KHAEN_UPDATE_DEPLOY_ROOT";
pub const ENV_INSTALL_TIMEOUT_MS: &str = "KHAEN_UPDATE_INSTALL_TIMEOUT_MS";
pub const ENV_AUTO_ROLLBACK: &str = "KHAEN_UPDATE_AUTO_ROLLBACK";
pub const ENV_WATCHDOG_MS: &str = "KHAEN_UPDATE_WATCHDOG_MS";

/// job 步骤（稳定机器码；前端按码分支，不随文案变化）。
pub mod step {
    pub const DOWNLOADING: &str = "downloading";
    pub const VERIFYING: &str = "verifying";
    pub const EXTRACTING: &str = "extracting";
    pub const VERIFYING_MANIFEST: &str = "verifying_manifest";
    pub const INSTALLING: &str = "installing";
    pub const ROLLING_BACK: &str = "rolling_back";
    pub const SUCCEEDED: &str = "succeeded";
    pub const FAILED: &str = "failed";
    pub const ROLLED_BACK: &str = "rolled_back";

    /// 终态（不再变化、不占「正在更新」的锁）。
    pub fn is_terminal(step: &str) -> bool {
        matches!(step, SUCCEEDED | FAILED | ROLLED_BACK)
    }

    /// 是否处于「已交棒、等 daemon 重启」的两步（只有这两步要靠启动对账收尾）。
    pub fn is_handoff(step: &str) -> bool {
        matches!(step, INSTALLING | ROLLING_BACK)
    }
}

/// 进度刻度（**真实事件驱动**，不是计时器）：
/// - 只有「某一步真的做完了」才推进到该步的上界；
/// - 下载中的百分比来自 transport 实测字节数（对端不给长度/走 curl 时停在 DOWNLOAD_START，
///   不按时间瞎涨）；
/// - 失败时停在失败那一刻的进度，不补到 100%。
pub mod progress {
    pub const DOWNLOAD_START: f64 = 0.05;
    pub const DOWNLOAD_END: f64 = 0.40;
    pub const VERIFIED: f64 = 0.50;
    pub const EXTRACTED: f64 = 0.60;
    pub const MANIFEST_START: f64 = 0.65;
    pub const MANIFEST_END: f64 = 0.80;
    pub const INSTALLING: f64 = 0.90;
    pub const DONE: f64 = 1.0;
}

/// 稳定错误码（客户/前端按码分支）。
pub mod error_code {
    pub const DISABLED: &str = "E_UPDATE_DISABLED";
    pub const BUSY: &str = "E_UPDATE_BUSY";
    pub const SOURCE: &str = "E_UPDATE_SOURCE";
    pub const NETWORK: &str = "E_UPDATE_NETWORK";
    pub const PARSE: &str = "E_UPDATE_PARSE";
    pub const DOWNGRADE: &str = "E_UPDATE_DOWNGRADE";
    pub const SAME_VERSION: &str = "E_UPDATE_SAME_VERSION";
    pub const NO_TARGET: &str = "E_UPDATE_NO_TARGET";
    pub const DISK: &str = "E_UPDATE_DISK";
    pub const SHA_MISMATCH: &str = "E_UPDATE_SHA_MISMATCH";
    pub const MANIFEST_MISMATCH: &str = "E_UPDATE_MANIFEST_MISMATCH";
    pub const EXTRACT: &str = "E_UPDATE_EXTRACT";
    pub const INSTALL: &str = "E_UPDATE_INSTALL";
    pub const INSTALL_FAILED: &str = "E_UPDATE_INSTALL_FAILED";
    pub const INTERRUPTED: &str = "E_UPDATE_INTERRUPTED";
    pub const NO_ROLLBACK: &str = "E_UPDATE_NO_ROLLBACK";
    pub const ROLLBACK_FAILED: &str = "E_UPDATE_ROLLBACK_FAILED";
    pub const UNSUPPORTED: &str = "E_UPDATE_UNSUPPORTED";
    pub const INTERNAL: &str = "E_UPDATE_INTERNAL";
}

/// 更新模块的错误：HTTP 状态 + 稳定码 + 人读说明 + 结构化 details。
///
/// 单独一个类型（而不是复用 crate 私有的 api_error::ApiError），因为 update 是 pub mod，
/// 公开方法签名里不能出现私有类型；错误体仍沿用 M1 的 {error:{code,message,details}} 形状。
#[derive(Debug, Clone)]
pub struct UpdateError {
    status: axum::http::StatusCode,
    code: &'static str,
    message: String,
    details: Value,
}

impl UpdateError {
    pub fn new(
        status: axum::http::StatusCode,
        code: &'static str,
        message: impl Into<String>,
    ) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            details: Value::Null,
        }
    }

    pub fn with_detail(mut self, key: &str, value: Value) -> Self {
        if !self.details.is_object() {
            self.details = json!({});
        }
        if let Some(object) = self.details.as_object_mut() {
            object.insert(key.to_string(), value);
        }
        self
    }

    pub fn conflict(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(axum::http::StatusCode::CONFLICT, code, message)
    }

    pub fn bad_gateway(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(axum::http::StatusCode::BAD_GATEWAY, code, message)
    }

    pub fn service_unavailable(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(axum::http::StatusCode::SERVICE_UNAVAILABLE, code, message)
    }

    pub fn forbidden(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(axum::http::StatusCode::FORBIDDEN, code, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            error_code::INTERNAL,
            message,
        )
    }

    /// HTTP 状态（测试断言用）。
    pub fn status(&self) -> axum::http::StatusCode {
        self.status
    }

    /// 稳定错误码（测试断言用）。
    pub fn code(&self) -> &'static str {
        self.code
    }

    /// 人读说明（测试断言用）。
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl axum::response::IntoResponse for UpdateError {
    fn into_response(self) -> axum::response::Response {
        let body = json!({
            "error": {
                "code": self.code,
                "message": self.message,
                "details": self.details,
            }
        });
        (self.status, axum::Json(body)).into_response()
    }
}

/// 更新源里的一个发布（已归一化：版本去掉前导 v，资产 URL 已解析成可直接 fetch 的地址）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LatestRelease {
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_name: Option<String>,
    pub asset_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256_url: Option<String>,
    pub source: String,
    pub fetched_at: String,
}

impl LatestRelease {
    fn to_json(&self) -> Value {
        json!({
            "version": self.version,
            "notes": self.notes,
            "published_at": self.published_at,
            "size": self.size,
            "sha256": self.sha256,
            "asset_name": self.asset_name,
            "asset_url": self.asset_url,
            "sha256_url": self.sha256_url,
            "source": self.source,
            "fetched_at": self.fetched_at,
        })
    }
}

/// job 的错误（code + message；原样给前端展示）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobError {
    pub code: String,
    pub message: String,
}

impl JobError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
        }
    }

    fn to_json(&self) -> Value {
        json!({ "code": self.code, "message": self.message })
    }
}

/// 自动/手动回滚的执行记录（回滚结果也落盘，重启后仍可查）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RollbackAttempt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<JobError>,
}

impl RollbackAttempt {
    fn to_json(&self) -> Value {
        json!({
            "target_version": self.target_version,
            "script": self.script,
            "started_at": self.started_at,
            "ended_at": self.ended_at,
            "ok": self.ok,
            "error": self.error.as_ref().map(JobError::to_json),
        })
    }
}

/// 一个更新/回滚 job（状态文件与 /api/update/status 共用同一形状）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    /// update | rollback
    pub kind: String,
    pub step: String,
    /// 后端给的人读步骤文字（前端原样显示；不编）。
    pub step_label: String,
    pub progress: f64,
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<JobError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback: Option<RollbackAttempt>,
    /// 交棒时刻（安装/回滚脚本被拉起的时间；人类可读）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_at: Option<String>,
    /// 交棒时刻的 unix 毫秒（超时对账算年龄用；与 handoff_at 同一时刻）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_path: Option<String>,
}

impl Job {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "kind": self.kind,
            "step": self.step,
            "step_label": self.step_label,
            "progress": self.progress,
            "started_at": self.started_at,
            "ended_at": self.ended_at,
            "from_version": self.from_version,
            "target_version": self.target_version,
            "error": self.error.as_ref().map(JobError::to_json),
            "rollback": self.rollback.as_ref().map(RollbackAttempt::to_json),
            "handoff_at": self.handoff_at,
            "log_path": self.log_path,
            "archive_path": self.archive_path,
        })
    }
}

/// 状态文件内容（<state_dir>/update-state.json，schema khaen-update-state/v1）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersistedState {
    #[serde(default = "default_state_schema")]
    pub schema: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest: Option<LatestRelease>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<Job>,
}

fn default_state_schema() -> String {
    STATE_SCHEMA.to_string()
}

impl Default for PersistedState {
    fn default() -> Self {
        Self {
            schema: default_state_schema(),
            checked_at: None,
            latest: None,
            job: None,
        }
    }
}

impl PersistedState {
    /// 读状态文件：不存在 → Ok(None)；内容坏 → Err（调用方如实记 load_error，不猜）。
    fn load(path: &Path) -> Result<Option<Self>, String> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
        };
        let state: Self = serde_json::from_str(&text)
            .map_err(|error| format!("cannot parse {} as JSON: {error}", path.display()))?;
        if !state.schema.starts_with("khaen-update-state/") {
            return Err(format!(
                "{} has unsupported schema {:?} (expected {STATE_SCHEMA})",
                path.display(),
                state.schema
            ));
        }
        Ok(Some(state))
    }
}

/// 更新配置（启动时由 main 从环境变量解析一次；handler 不读环境）。
#[derive(Debug, Clone)]
pub struct UpdateConfig {
    enabled: bool,
    disabled_reason: Option<String>,
    source: String,
    state_file: PathBuf,
    updates_dir: PathBuf,
    deploy_root: PathBuf,
    rollback_script: PathBuf,
    auto_rollback: bool,
    install_timeout_ms: u64,
    watchdog_ms: u64,
    asset_marker: String,
    /// 期望的发布目标三元组（main 从 BuildInfo.target 注入；None = 不校验 manifest.target）。
    expected_target: Option<String>,
    /// 测试/离线用的强制磁盘下限（None = 包大小 x 2）。
    disk_floor_bytes: Option<u64>,
    /// 环境变量解析里的降级说明（进 status.reasons）。
    reasons: BTreeMap<String, String>,
}

fn default_state_file(state_dir: &Path) -> PathBuf {
    state_dir.join("update-state.json")
}

fn default_updates_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("updates")
}

impl UpdateConfig {
    /// 关掉更新（本进程不接线 / 用户显式关闭），并给原因。
    pub fn disabled(reason: impl Into<String>) -> Self {
        let mut config = Self::for_state_dir(Path::new("/var/lib/khaen"));
        config.enabled = false;
        config.disabled_reason = Some(reason.into());
        config
    }

    /// 未接线时的默认值（测试/嵌入式用；生产由 main 调 [Self::from_env]）。
    pub fn for_state_dir(state_dir: &Path) -> Self {
        let deploy_root = PathBuf::from(DEFAULT_DEPLOY_ROOT);
        Self {
            enabled: true,
            disabled_reason: None,
            source: DEFAULT_SOURCE.to_string(),
            state_file: default_state_file(state_dir),
            updates_dir: default_updates_dir(state_dir),
            rollback_script: deploy_root
                .join("current")
                .join("deploy")
                .join("rollback.sh"),
            deploy_root,
            auto_rollback: true,
            install_timeout_ms: DEFAULT_INSTALL_TIMEOUT_MS,
            watchdog_ms: DEFAULT_WATCHDOG_MS,
            asset_marker: DEFAULT_ASSET_MARKER.to_string(),
            expected_target: None,
            disk_floor_bytes: None,
            reasons: BTreeMap::new(),
        }
    }

    /// 从环境变量解析（daemon 入口唯一读 KHAEN_UPDATE* 的地方）。
    pub fn from_env(state_dir: &Path) -> Self {
        let mut config = Self::for_state_dir(state_dir);
        match env_trimmed(ENV_ENABLE) {
            None => {}
            Some(value) => match value.as_str() {
                "1" | "true" | "on" => {}
                "0" | "false" | "off" => {
                    config.enabled = false;
                    config.disabled_reason = Some(format!(
                        "{ENV_ENABLE}=0: one-click update is explicitly disabled by configuration"
                    ));
                }
                other => {
                    config.enabled = false;
                    config.disabled_reason = Some(format!(
                        "{ENV_ENABLE}={other:?} is not recognized (only 0/false/off disable it): the switch is treated as OFF (fail-closed)"
                    ));
                }
            },
        }
        if let Some(value) = env_trimmed(ENV_SOURCE) {
            config.source = value;
        }
        if let Some(value) = env_trimmed(ENV_DIR) {
            config.updates_dir = PathBuf::from(value);
        }
        if let Some(value) = env_trimmed(ENV_DEPLOY_ROOT) {
            let root = PathBuf::from(value);
            config.rollback_script = root.join("current").join("deploy").join("rollback.sh");
            config.deploy_root = root;
        }
        if let Some(value) = env_trimmed(ENV_INSTALL_TIMEOUT_MS) {
            match value.parse::<u64>() {
                Ok(ms) if ms > 0 => config.install_timeout_ms = ms,
                _ => {
                    config.reasons.insert(
                        ENV_INSTALL_TIMEOUT_MS.to_string(),
                        format!(
                            "{ENV_INSTALL_TIMEOUT_MS}={value:?} is not a positive integer; using the default {DEFAULT_INSTALL_TIMEOUT_MS} ms"
                        ),
                    );
                }
            }
        }
        if let Some(value) = env_trimmed(ENV_WATCHDOG_MS) {
            match value.parse::<u64>() {
                Ok(ms) if ms > 0 => config.watchdog_ms = ms,
                _ => {
                    config.reasons.insert(
                        ENV_WATCHDOG_MS.to_string(),
                        format!(
                            "{ENV_WATCHDOG_MS}={value:?} is not a positive integer; using the default {DEFAULT_WATCHDOG_MS} ms"
                        ),
                    );
                }
            }
        }
        if let Some(value) = env_trimmed(ENV_AUTO_ROLLBACK) {
            match value.as_str() {
                "1" | "true" | "on" => config.auto_rollback = true,
                "0" | "false" | "off" => config.auto_rollback = false,
                other => {
                    config.reasons.insert(
                        ENV_AUTO_ROLLBACK.to_string(),
                        format!(
                            "{ENV_AUTO_ROLLBACK}={other:?} is not recognized; auto rollback stays enabled (fail-safe)"
                        ),
                    );
                }
            }
        }
        config
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn disabled_reason(&self) -> Option<&str> {
        self.disabled_reason.as_deref()
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn state_file(&self) -> &Path {
        &self.state_file
    }

    pub fn updates_dir(&self) -> &Path {
        &self.updates_dir
    }

    pub fn deploy_root(&self) -> &Path {
        &self.deploy_root
    }

    pub fn rollback_script(&self) -> &Path {
        &self.rollback_script
    }

    pub fn auto_rollback(&self) -> bool {
        self.auto_rollback
    }

    pub fn install_timeout_ms(&self) -> u64 {
        self.install_timeout_ms
    }

    pub fn watchdog_ms(&self) -> u64 {
        self.watchdog_ms
    }

    pub fn asset_marker(&self) -> &str {
        &self.asset_marker
    }

    pub fn expected_target(&self) -> Option<&str> {
        self.expected_target.as_deref()
    }

    pub fn reasons(&self) -> &BTreeMap<String, String> {
        &self.reasons
    }

    /* ------------------------------- 测试构造器（生产由 from_env 一次定好） */

    pub fn with_source(mut self, source: impl Into<String>) -> Self {
        self.source = source.into();
        self
    }

    pub fn with_state_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.state_file = path.into();
        self
    }

    pub fn with_updates_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.updates_dir = path.into();
        self
    }

    pub fn with_deploy_root(mut self, path: impl Into<PathBuf>) -> Self {
        let root = path.into();
        self.rollback_script = root.join("current").join("deploy").join("rollback.sh");
        self.deploy_root = root;
        self
    }

    pub fn with_rollback_script(mut self, path: impl Into<PathBuf>) -> Self {
        self.rollback_script = path.into();
        self
    }

    pub fn with_auto_rollback(mut self, enabled: bool) -> Self {
        self.auto_rollback = enabled;
        self
    }

    pub fn with_install_timeout_ms(mut self, ms: u64) -> Self {
        self.install_timeout_ms = ms;
        self
    }

    pub fn with_asset_marker(mut self, marker: impl Into<String>) -> Self {
        self.asset_marker = marker.into();
        self
    }

    pub fn with_disk_floor_bytes(mut self, bytes: Option<u64>) -> Self {
        self.disk_floor_bytes = bytes;
        self
    }

    pub fn with_expected_target(mut self, target: Option<String>) -> Self {
        self.expected_target = target;
        self
    }
}

fn env_trimmed(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// 归一化版本号：去空白、去前导 v/V（发布 tag 是 v0.3.0，二进制/目录是 0.3.0）。
pub fn normalize_version(raw: &str) -> String {
    raw.trim().trim_start_matches(['v', 'V']).trim().to_string()
}

fn version_core_and_pre(raw: &str) -> (Vec<u64>, Option<String>) {
    let normalized = normalize_version(raw);
    let (core, pre) = match normalized.split_once('-') {
        Some((core, pre)) => (core.to_string(), Some(pre.to_string())),
        None => (normalized.clone(), None),
    };
    let parts = core
        .split('.')
        .map(|part| {
            part.chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
                .parse::<u64>()
                .unwrap_or(0)
        })
        .collect();
    (parts, pre)
}

/// 语义化版本比较（只认数字段 + 预发布后缀；够用且可解释）。
///
/// 规则：逐段比数字（缺段按 0）；数字全等时，有预发布后缀的更旧（1.0.0-rc1 < 1.0.0）。
pub fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering as CmpOrdering;
    let (left, left_pre) = version_core_and_pre(a);
    let (right, right_pre) = version_core_and_pre(b);
    let length = left.len().max(right.len());
    for index in 0..length {
        let left_part = left.get(index).copied().unwrap_or(0);
        let right_part = right.get(index).copied().unwrap_or(0);
        match left_part.cmp(&right_part) {
            CmpOrdering::Equal => {}
            other => return other,
        }
    }
    match (left_pre, right_pre) {
        (None, None) => CmpOrdering::Equal,
        (None, Some(_)) => CmpOrdering::Greater,
        (Some(_), None) => CmpOrdering::Less,
        (Some(left), Some(right)) => left.cmp(&right),
    }
}

/// 版本是否相同（归一化后比较）。
pub fn versions_equal(a: &str, b: &str) -> bool {
    compare_versions(a, b) == std::cmp::Ordering::Equal
}

/// 回滚信息（从 deploy_root 的真实文件系统读，不编造）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackInfo {
    pub available: bool,
    pub version: Option<String>,
    pub path: Option<String>,
    pub script: Option<String>,
    pub reason: Option<String>,
}

impl RollbackInfo {
    fn to_json(&self) -> Value {
        json!({
            "available": self.available,
            "version": self.version,
            "path": self.path,
            "script": self.script,
            "reason": self.reason,
        })
    }
}

/// 从 <release>/manifest.json 读版本号（符号链接不可用时的兼容路径；读不到返回 None）。
fn release_dir_version(directory: &Path) -> Option<String> {
    let manifest = directory.join("manifest.json");
    let text = std::fs::read_to_string(manifest).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value
        .get("version")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|version| !version.is_empty())
        .map(str::to_string)
}

/// job 线程内部失败（稳定码 + 人读消息）：由 job.rs 生产、由 fail_job 写进状态。
#[derive(Debug, Clone)]
pub(crate) struct JobFailure {
    code: &'static str,
    message: String,
}

impl JobFailure {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// apply 的请求选项。
#[derive(Debug, Clone, Default)]
pub struct ApplyRequest {
    pub version: Option<String>,
    pub allow_downgrade: bool,
}

/// 更新中心：配置 + 落盘状态 + 可注入的传输/执行器/磁盘探针。
pub struct UpdateHub {
    config: UpdateConfig,
    state: Mutex<PersistedState>,
    transport: Arc<dyn UpdateTransport>,
    runner: Arc<dyn DetachedRunner>,
    disk: Arc<dyn DiskSpace>,
    /// 状态文件读取失败原因（如实进 status.reasons，不吞）。
    load_error: Option<String>,
    /// 执行器可用性缓存（systemd-run 探测会 spawn 进程，不每轮询一次）。
    capability: Mutex<Option<Result<(), String>>>,
    job_counter: AtomicU64,
}

impl std::fmt::Debug for UpdateHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdateHub")
            .field("enabled", &self.config.enabled)
            .field("source", &self.config.source)
            .field("state_file", &self.config.state_file)
            .finish_non_exhaustive()
    }
}

impl UpdateHub {
    /// 用配置构造；状态文件存在就加载（坏文件只记 load_error，不 panic、不猜）。
    pub fn new(config: UpdateConfig) -> Self {
        let (state, load_error) = match PersistedState::load(&config.state_file) {
            Ok(Some(state)) => (state, None),
            Ok(None) => (PersistedState::default(), None),
            Err(reason) => (PersistedState::default(), Some(reason)),
        };
        Self {
            config,
            state: Mutex::new(state),
            transport: Arc::new(SystemTransport),
            runner: Arc::new(SystemRunner::default()),
            disk: Arc::new(SystemDisk),
            load_error,
            capability: Mutex::new(None),
            job_counter: AtomicU64::new(0),
        }
    }

    /// 注入传输（测试用假更新源；生产 SystemTransport）。
    pub fn with_transport(mut self, transport: Arc<dyn UpdateTransport>) -> Self {
        self.transport = transport;
        self
    }

    /// 注入执行器（测试用只记录命令的假执行器；生产 SystemRunner）。
    pub fn with_runner(mut self, runner: Arc<dyn DetachedRunner>) -> Self {
        self.runner = runner;
        self
    }

    /// 注入磁盘探针（测试用假可用空间；生产 SystemDisk）。
    pub fn with_disk(mut self, disk: Arc<dyn DiskSpace>) -> Self {
        self.disk = disk;
        self
    }

    pub fn config(&self) -> &UpdateConfig {
        &self.config
    }

    fn state(&self) -> MutexGuard<'_, PersistedState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 落盘（调用方持有 state 锁）：写临时文件再原子 rename。
    fn persist_locked(&self, state: &PersistedState) -> Result<(), String> {
        let path = &self.config.state_file;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
        }
        let text = serde_json::to_string_pretty(state)
            .map_err(|error| format!("cannot serialize update state: {error}"))?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text.as_bytes())
            .map_err(|error| format!("cannot write {}: {error}", tmp.display()))?;
        std::fs::rename(&tmp, path)
            .map_err(|error| format!("cannot replace {}: {error}", path.display()))?;
        Ok(())
    }

    /// 执行器可用性（缓存；第一次问 runner）。
    pub fn capability(&self) -> Result<(), String> {
        let mut cached = self
            .capability
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(result) = cached.as_ref() {
            return result.clone();
        }
        let result = self.runner.available();
        *cached = Some(result.clone());
        result
    }

    /// 当前运行版本（/healthz 同源：release 版本优先，缺失回退 crate 版本）。
    fn current_version(build: &BuildInfo) -> String {
        normalize_version(build.healthz_version())
    }

    fn ensure_enabled(&self) -> Result<(), UpdateError> {
        if self.config.enabled {
            return Ok(());
        }
        let reason = self
            .config
            .disabled_reason
            .clone()
            .unwrap_or_else(|| format!("{ENV_ENABLE}=0"));
        Err(UpdateError::forbidden(error_code::DISABLED, reason.clone())
            .with_detail("reason", json!(reason)))
    }

    fn ensure_not_busy(&self) -> Result<(), UpdateError> {
        let state = self.state();
        if let Some(job) = state.job.as_ref() {
            if !step::is_terminal(&job.step) {
                return Err(UpdateError::conflict(
                    error_code::BUSY,
                    format!(
                        "another update job is already running: {} ({} step {}, {:.0}%)",
                        job.id,
                        job.kind,
                        job.step,
                        job.progress * 100.0
                    ),
                )
                .with_detail("job_id", json!(job.id))
                .with_detail("step", json!(job.step)));
            }
        }
        Ok(())
    }

    /// 状态 JSON（GET /api/update/status 与 check/apply/rollback 的响应体）。
    pub fn status_json(&self, build: &BuildInfo) -> Value {
        let (capability_ok, capability_reason) = match self.capability() {
            Ok(()) => (true, Value::Null),
            Err(reason) => (false, json!(reason)),
        };
        let mut reasons: BTreeMap<String, String> = self.config.reasons.clone();
        if let Some(reason) = &self.load_error {
            reasons.insert("state_file".to_string(), reason.clone());
        }
        let current = Self::current_version(build);
        let state = self.state();
        let latest = state.latest.as_ref();
        let update_available = latest
            .map(|release| compare_versions(&release.version, &current).is_gt())
            .unwrap_or(false);
        json!({
            "ok": true,
            "schema": STATUS_SCHEMA,
            "enabled": self.config.enabled,
            "disabled_reason": self.config.disabled_reason,
            "current": {
                "version": current,
                "commit": build.commit,
                "crate_version": build.crate_version,
                "release_version": build.release_version,
            },
            "latest": latest.map(LatestRelease::to_json),
            "update_available": update_available,
            "checked_at": state.checked_at,
            "job": state.job.as_ref().map(Job::to_json),
            "rollback": self.rollback_info().to_json(),
            "capability": { "available": capability_ok, "reason": capability_reason },
            "source": self.config.source,
            "deploy_root": self.config.deploy_root.display().to_string(),
            "updates_dir": self.config.updates_dir.display().to_string(),
            "auto_rollback": self.config.auto_rollback,
            "install_timeout_ms": self.config.install_timeout_ms,
            "reasons": reasons,
        })
    }

    /// 检查更新源（只读：只更新最近检查时间与 latest，不动 job）。
    pub fn check(&self, build: &BuildInfo) -> Result<Value, UpdateError> {
        self.ensure_enabled()?;
        let release = self.fetch_latest()?;
        {
            let mut state = self.state();
            state.checked_at = Some(rfc3339_now());
            state.latest = Some(release);
            self.persist_locked(&state).map_err(|reason| {
                UpdateError::internal(format!(
                    "the update source was read but the state file could not be written: {reason}"
                ))
            })?;
        }
        Ok(self.status_json(build))
    }

    fn fetch_latest(&self) -> Result<LatestRelease, UpdateError> {
        let text = self
            .transport
            .fetch_text(&self.config.source)
            .map_err(fetch_error)?;
        let parsed = source::parse_release(&text, &self.config.source, &self.config.asset_marker)
            .map_err(fetch_error)?;
        let sha256 = match (parsed.sha256.as_deref(), parsed.sha256_url.as_deref()) {
            (Some(sha), _) => Some(validate_sha256(sha, "the update source")?),
            (None, Some(url)) => {
                let text = self.transport.fetch_text(url).map_err(fetch_error)?;
                let sha = source::parse_sha256_text(&text).ok_or_else(|| {
                    UpdateError::bad_gateway(
                        error_code::PARSE,
                        format!(
                            "the update source published a .sha256 at {url} but it contains no 64-hex sha256 digest"
                        ),
                    )
                })?;
                Some(validate_sha256(&sha, url)?)
            }
            (None, None) => None,
        };
        let fetched_at = rfc3339_now();
        Ok(LatestRelease {
            version: normalize_version(&parsed.version),
            notes: parsed.notes.map(|notes| truncate(&notes, 2000)),
            published_at: parsed.published_at,
            size: parsed.asset_size,
            sha256,
            asset_name: Some(parsed.asset_name),
            asset_url: parsed.asset_url,
            sha256_url: parsed.sha256_url,
            source: self.config.source.clone(),
            fetched_at,
        })
    }

    /// 开始更新（202）：先做所有**同步**校验（开关/忙碌/目标/降级/磁盘/执行器），再落地 job。
    pub fn apply(
        self: &Arc<Self>,
        build: &BuildInfo,
        request: &ApplyRequest,
    ) -> Result<Value, UpdateError> {
        self.ensure_enabled()?;
        self.ensure_not_busy()?;
        let latest = {
            let state = self.state();
            state.latest.clone().ok_or_else(|| {
                UpdateError::conflict(
                    error_code::NO_TARGET,
                    "no release metadata yet: call POST /api/update/check first",
                )
            })?
        };
        let target = match request.version.as_deref() {
            Some(version) => normalize_version(version),
            None => latest.version.clone(),
        };
        if !versions_equal(&target, &latest.version) {
            return Err(UpdateError::conflict(
                error_code::NO_TARGET,
                format!(
                    "the update source only advertises {}; cannot update to {} (re-run check)",
                    latest.version, target
                ),
            ));
        }
        let current = Self::current_version(build);
        match compare_versions(&target, &current) {
            std::cmp::Ordering::Equal => {
                return Err(UpdateError::conflict(
                    error_code::SAME_VERSION,
                    format!(
                        "the daemon is already running {current}; there is nothing to update to (target {target})"
                    ),
                ));
            }
            std::cmp::Ordering::Less if !request.allow_downgrade => {
                return Err(
                    UpdateError::conflict(
                        error_code::DOWNGRADE,
                        format!(
                            "refusing to downgrade from {current} to {target}; pass allow_downgrade=true to force it"
                        ),
                    )
                    .with_detail("current", json!(current))
                    .with_detail("target", json!(target)),
                );
            }
            std::cmp::Ordering::Less => {}
            std::cmp::Ordering::Greater => {}
        }
        let sha256 = latest.sha256.clone().ok_or_else(|| {
            UpdateError::bad_gateway(
                error_code::PARSE,
                format!(
                    "the update source does not publish a sha256 for {}; refusing to install an unverified archive",
                    latest.asset_name.as_deref().unwrap_or("the release asset")
                ),
            )
        })?;
        let asset_name = latest.asset_name.clone().ok_or_else(|| {
            UpdateError::bad_gateway(
                error_code::PARSE,
                "the update source did not name the release asset",
            )
        })?;
        self.capability().map_err(|reason| {
            UpdateError::service_unavailable(
                error_code::UNSUPPORTED,
                format!("this host cannot apply an update: {reason}"),
            )
            .with_detail("reason", json!(reason))
        })?;
        let size = latest.size.ok_or_else(|| {
            UpdateError::bad_gateway(
                error_code::PARSE,
                format!(
                    "the update source did not publish the byte size of {asset_name}; cannot check free space"
                ),
            )
        })?;
        let required = match self.config.disk_floor_bytes {
            Some(floor) => floor,
            None => size.saturating_mul(2),
        };
        match self.disk.available_bytes(&self.config.updates_dir) {
            Ok(available) if available < required => {
                return Err(UpdateError::new(
                    axum::http::StatusCode::INSUFFICIENT_STORAGE,
                    error_code::DISK,
                    format!(
                        "not enough free space under {}: need {required} bytes ({size} x 2), available {available}",
                        self.config.updates_dir.display()
                    ),
                )
                .with_detail("required_bytes", json!(required))
                .with_detail("available_bytes", json!(available)));
            }
            Ok(_) => {}
            Err(reason) => {
                // 探针不可用（非 Linux/df 缺失）不阻断更新，但要留痕：安装阶段写盘失败会如实报错。
                eprintln!("khaen-daemon update disk probe unavailable: {reason}");
            }
        }
        let job_id = self.next_job_id();
        let archive_path = self.config.updates_dir.join(&asset_name);
        let log_path = self
            .config
            .updates_dir
            .join(format!("{job_id}.install.log"));
        let job = Job {
            id: job_id.clone(),
            kind: "update".to_string(),
            step: step::DOWNLOADING.to_string(),
            step_label: format!("downloading {asset_name}"),
            progress: progress::DOWNLOAD_START,
            started_at: rfc3339_now(),
            ended_at: None,
            from_version: Some(current),
            target_version: Some(target.clone()),
            error: None,
            rollback: None,
            handoff_at: None,
            handoff_unix_ms: None,
            log_path: Some(log_path.display().to_string()),
            archive_path: Some(archive_path.display().to_string()),
        };
        {
            let mut state = self.state();
            if let Some(running) = state.job.as_ref() {
                if !step::is_terminal(&running.step) {
                    return Err(UpdateError::conflict(
                        error_code::BUSY,
                        format!("another update job is already running: {}", running.id),
                    ));
                }
            }
            if let Some(latest) = state.latest.as_mut() {
                latest.sha256 = Some(sha256);
            }
            state.job = Some(job);
            self.persist_locked(&state).map_err(|reason| {
                UpdateError::internal(format!(
                    "the update job could not be recorded in the state file: {reason}"
                ))
            })?;
        }
        let hub = Arc::clone(self);
        std::thread::spawn(move || hub.run_update_job(&job_id));
        Ok(self.status_json(build))
    }

    /// 回滚到上一版本（202）：与更新一样先同步校验，再交棒给脱离生命周期的脚本。
    pub fn rollback(self: &Arc<Self>, build: &BuildInfo) -> Result<Value, UpdateError> {
        self.ensure_enabled()?;
        self.ensure_not_busy()?;
        self.capability().map_err(|reason| {
            UpdateError::service_unavailable(
                error_code::UNSUPPORTED,
                format!("this host cannot roll back an update: {reason}"),
            )
            .with_detail("reason", json!(reason))
        })?;
        let info = self.rollback_info();
        let target = info.version.clone().ok_or_else(|| {
            let reason = info
                .reason
                .clone()
                .unwrap_or_else(|| "no other release is installed".to_string());
            UpdateError::conflict(error_code::NO_ROLLBACK, reason.clone())
                .with_detail("reason", json!(reason))
        })?;
        let script = info.script.clone().ok_or_else(|| {
            UpdateError::conflict(
                error_code::NO_ROLLBACK,
                format!(
                    "the rollback script {} does not exist (the running release was installed without deploy/rollback.sh)",
                    self.config.rollback_script.display()
                ),
            )
        })?;
        let job_id = self.next_job_id();
        let now = rfc3339_now();
        let log_path = self
            .config
            .updates_dir
            .join(format!("{job_id}.rollback.log"));
        let current = Self::current_version(build);
        let job = Job {
            id: job_id.clone(),
            kind: "rollback".to_string(),
            step: step::ROLLING_BACK.to_string(),
            step_label: format!("rolling back from {current} to {target}"),
            progress: progress::INSTALLING,
            started_at: now.clone(),
            ended_at: None,
            from_version: Some(current),
            target_version: Some(target.clone()),
            error: None,
            rollback: Some(RollbackAttempt {
                target_version: Some(target.clone()),
                script: Some(script.clone()),
                started_at: Some(now.clone()),
                ended_at: None,
                ok: None,
                error: None,
            }),
            handoff_at: Some(now.clone()),
            handoff_unix_ms: Some(unix_ms_now()),
            log_path: Some(log_path.display().to_string()),
            archive_path: None,
        };
        {
            let mut state = self.state();
            state.job = Some(job);
            self.persist_locked(&state).map_err(|reason| {
                UpdateError::internal(format!(
                    "the rollback job could not be recorded in the state file: {reason}"
                ))
            })?;
        }
        let command = DetachedCommand {
            program: PathBuf::from(&script),
            args: vec![target.clone()],
            log_path,
            working_dir: None,
            unit: Some(format!("khaen-update-{job_id}")),
        };
        if let Err(reason) = self.runner.run(&command) {
            self.fail_job(
                &job_id,
                error_code::ROLLBACK_FAILED,
                format!("cannot start the rollback script {script}: {reason}"),
            );
            return Err(UpdateError::service_unavailable(
                error_code::ROLLBACK_FAILED,
                format!("cannot start the rollback script {script}: {reason}"),
            ));
        }
        Ok(self.status_json(build))
    }

    fn next_job_id(&self) -> String {
        let sequence = self.job_counter.fetch_add(1, Ordering::Relaxed);
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        format!("upd-{seconds}-{sequence}")
    }

    /// 回滚信息：从 deploy_root/{current,releases} 真实读（current 是符号链接）。
    pub fn rollback_info(&self) -> RollbackInfo {
        let deploy_root = &self.config.deploy_root;
        let current_link = deploy_root.join("current");
        // 真机 layout：current 是指向 releases/<version> 的符号链接。
        // 兼容：也接受直接把发布目录铺在 current 的布局（读 current/manifest.json 的 version），
        // 这样在不能建符号链接的环境（测试/手工 staging）里仍能如实报「当前是哪个版本」。
        let current_version_name = match std::fs::read_link(&current_link) {
            Ok(target) => target
                .file_name()
                .map(|name| name.to_string_lossy().into_owned()),
            Err(error) => {
                if let Some(version) = release_dir_version(&current_link) {
                    Some(version)
                } else {
                    let missing = error.kind() == std::io::ErrorKind::NotFound;
                    return RollbackInfo {
                        available: false,
                        version: None,
                        path: None,
                        script: None,
                        reason: Some(if missing {
                            format!(
                                "{} does not exist: this is not a versioned install",
                                current_link.display()
                            )
                        } else {
                            format!("cannot resolve {}: {error}", current_link.display())
                        }),
                    };
                }
            }
        };
        let releases = deploy_root.join("releases");
        let entries = match std::fs::read_dir(&releases) {
            Ok(entries) => entries,
            Err(error) => {
                return RollbackInfo {
                    available: false,
                    version: None,
                    path: None,
                    script: None,
                    reason: Some(format!("cannot read {}: {error}", releases.display())),
                };
            }
        };
        let mut candidates: Vec<String> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() && !path.is_symlink() {
                continue;
            }
            let Some(name) = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
            else {
                continue;
            };
            if current_version_name.as_deref() == Some(name.as_str()) {
                continue;
            }
            candidates.push(name);
        }
        if candidates.is_empty() {
            return RollbackInfo {
                available: false,
                version: None,
                path: None,
                script: None,
                reason: Some(format!(
                    "no other release is installed under {} (current = {})",
                    releases.display(),
                    current_version_name.as_deref().unwrap_or("<unresolved>")
                )),
            };
        }
        candidates.sort_by(|left, right| compare_versions(left, right));
        let Some(version) = candidates.pop() else {
            return RollbackInfo {
                available: false,
                version: None,
                path: None,
                script: None,
                reason: Some("no other release is installed".to_string()),
            };
        };
        let path = releases.join(&version);
        let script = if self.config.rollback_script.exists() {
            Some(self.config.rollback_script.display().to_string())
        } else {
            let in_release = path.join("deploy").join("rollback.sh");
            if in_release.exists() {
                Some(in_release.display().to_string())
            } else {
                None
            }
        };
        RollbackInfo {
            available: true,
            version: Some(version),
            path: Some(path.display().to_string()),
            script,
            reason: None,
        }
    }

    /* ------------------------------------------------------------- 对账 */

    /// daemon 启动时对账：上一次 job 是否已经由新起的进程给出结论。
    ///
    /// 只在真的需要收尾时改状态；返回一行日志（None = 没有待收尾的 job）。
    pub fn reconcile_startup(&self, build: &BuildInfo) -> Option<String> {
        self.reconcile(build, ReconcileTrigger::Startup)
    }

    /// 看门狗轮询：交棒后超时（安装脚本早退/daemon 没回来）时收尾，规则与启动对账相同。
    pub fn observe(&self, build: &BuildInfo) -> Option<String> {
        self.reconcile(build, ReconcileTrigger::Watchdog)
    }

    fn reconcile(&self, build: &BuildInfo, trigger: ReconcileTrigger) -> Option<String> {
        let current = Self::current_version(build);
        let job = {
            let state = self.state();
            state.job.clone()?
        };
        match job.step.as_str() {
            step::INSTALLING => {
                if trigger == ReconcileTrigger::Startup || self.handoff_expired(&job) {
                    let target = job.target_version.clone().unwrap_or_default();
                    if versions_equal(&current, &target) {
                        self.finish_succeeded(&job, &current);
                        Some(format!(
                            "job {} succeeded: daemon is running {current} (target {target})",
                            job.id
                        ))
                    } else {
                        self.fail_install_and_maybe_roll_back(&job, &current);
                        Some(format!(
                            "job {} failed: daemon is running {current}, target was {target}",
                            job.id
                        ))
                    }
                } else {
                    None
                }
            }
            step::ROLLING_BACK => {
                if trigger == ReconcileTrigger::Startup || self.handoff_expired(&job) {
                    let target = job
                        .rollback
                        .as_ref()
                        .and_then(|attempt| attempt.target_version.clone())
                        .or_else(|| job.target_version.clone())
                        .unwrap_or_default();
                    if versions_equal(&current, &target) {
                        self.finish_rolled_back(&job, &current);
                        Some(format!(
                            "job {} rolled back: daemon is running {current}",
                            job.id
                        ))
                    } else {
                        self.fail_rollback(&job, &current, &target);
                        Some(format!(
                            "job {} rollback failed: daemon is running {current}, expected {target}",
                            job.id
                        ))
                    }
                } else {
                    None
                }
            }
            _ if trigger == ReconcileTrigger::Startup && !step::is_terminal(&job.step) => {
                self.fail_job(
                    &job.id,
                    error_code::INTERRUPTED,
                    format!(
                        "the daemon restarted while the job was in step {} (before handing off to the install script); nothing was installed",
                        job.step
                    ),
                );
                Some(format!(
                    "job {} was interrupted in step {}",
                    job.id, job.step
                ))
            }
            _ => None,
        }
    }

    fn handoff_expired(&self, job: &Job) -> bool {
        let Some(handoff) = job.handoff_unix_ms else {
            return false;
        };
        let now = unix_ms_now();
        now.saturating_sub(handoff) >= self.config.install_timeout_ms
    }

    fn finish_succeeded(&self, job: &Job, current: &str) {
        let mut state = self.state();
        if let Some(target) = state.job.as_mut() {
            if target.id != job.id {
                return;
            }
            target.step = step::SUCCEEDED.to_string();
            target.progress = progress::DONE;
            target.step_label = format!("update succeeded: the daemon is running {current}");
            target.ended_at = Some(rfc3339_now());
            target.error = None;
            if let Some(attempt) = target.rollback.as_mut() {
                attempt.ok = Some(true);
            }
            if let Err(reason) = self.persist_locked(&state) {
                eprintln!("khaen-daemon update cannot persist succeeded state: {reason}");
            }
        }
    }

    fn finish_rolled_back(&self, job: &Job, current: &str) {
        let mut state = self.state();
        if let Some(target) = state.job.as_mut() {
            if target.id != job.id {
                return;
            }
            target.step = step::ROLLED_BACK.to_string();
            target.progress = progress::DONE;
            target.step_label = format!("rolled back: the daemon is running {current}");
            target.ended_at = Some(rfc3339_now());
            if let Some(attempt) = target.rollback.as_mut() {
                attempt.ok = Some(true);
                attempt.ended_at = Some(rfc3339_now());
            }
            if let Err(reason) = self.persist_locked(&state) {
                eprintln!("khaen-daemon update cannot persist rolled-back state: {reason}");
            }
        }
    }

    fn fail_job(&self, job_id: &str, code: &'static str, message: impl Into<String>) {
        let message = message.into();
        let mut state = self.state();
        if let Some(job) = state.job.as_mut() {
            if job.id != job_id {
                return;
            }
            job.step = step::FAILED.to_string();
            job.step_label = format!("failed: {message}");
            job.ended_at = Some(rfc3339_now());
            job.error = Some(JobError::new(code, message));
            if let Err(reason) = self.persist_locked(&state) {
                eprintln!("khaen-daemon update cannot persist failed state: {reason}");
            }
        }
    }

    /// 安装失败：记 failed，然后（配置允许时）自动回滚到 from_version。
    fn fail_install_and_maybe_roll_back(&self, job: &Job, current: &str) {
        let target = job
            .from_version
            .clone()
            .or_else(|| self.rollback_info().version)
            .unwrap_or_default();
        let message = format!(
            "install.sh finished but the daemon came back as {current}; the update target was {} (the install script did not switch the release, or the new daemon failed to start)",
            job.target_version.as_deref().unwrap_or("?")
        );
        let script = self.rollback_script_path();
        let now = rfc3339_now();
        let mut command = None;
        {
            let mut state = self.state();
            if let Some(target_job) = state.job.as_mut() {
                if target_job.id != job.id {
                    return;
                }
                target_job.ended_at = Some(now.clone());
                target_job.error = Some(JobError::new(error_code::INSTALL_FAILED, message.clone()));
                match (self.config.auto_rollback, script) {
                    (true, Some(script)) => {
                        let log_path = self
                            .config
                            .updates_dir
                            .join(format!("{}.rollback.log", job.id));
                        target_job.step = step::ROLLING_BACK.to_string();
                        target_job.step_label = format!(
                            "install failed ({current} is still running); rolling back to {target}"
                        );
                        target_job.handoff_at = Some(now.clone());
                        target_job.handoff_unix_ms = Some(unix_ms_now());
                        target_job.rollback = Some(RollbackAttempt {
                            target_version: Some(target.clone()),
                            script: Some(script.clone()),
                            started_at: Some(now.clone()),
                            ended_at: None,
                            ok: None,
                            error: None,
                        });
                        command = Some(DetachedCommand {
                            program: PathBuf::from(&script),
                            args: vec![target.clone()],
                            log_path,
                            working_dir: None,
                            unit: Some(format!("khaen-update-{}-rollback", job.id)),
                        });
                    }
                    (true, None) => {
                        target_job.step = step::FAILED.to_string();
                        target_job.step_label = format!(
                            "failed: {message}; automatic rollback was requested but no deploy/rollback.sh is available"
                        );
                        target_job.rollback = Some(RollbackAttempt {
                            target_version: Some(target.clone()),
                            script: None,
                            started_at: Some(now.clone()),
                            ended_at: Some(now.clone()),
                            ok: Some(false),
                            error: Some(JobError::new(
                                error_code::NO_ROLLBACK,
                                "no deploy/rollback.sh was found under the deploy root or the installed release",
                            )),
                        });
                    }
                    (false, _) => {
                        target_job.step = step::FAILED.to_string();
                        target_job.step_label = format!(
                            "failed: {message}; automatic rollback is disabled ({ENV_AUTO_ROLLBACK}=0)"
                        );
                    }
                }
                if let Err(reason) = self.persist_locked(&state) {
                    eprintln!("khaen-daemon update cannot persist failed-install state: {reason}");
                }
            }
        }
        if let Some(command) = command {
            if let Err(reason) = self.runner.run(&command) {
                self.fail_job(
                    &job.id,
                    error_code::ROLLBACK_FAILED,
                    format!(
                        "the update failed and the automatic rollback script could not be started: {reason}"
                    ),
                );
            }
        }
    }

    fn fail_rollback(&self, job: &Job, current: &str, target: &str) {
        let mut state = self.state();
        if let Some(target_job) = state.job.as_mut() {
            if target_job.id != job.id {
                return;
            }
            let message = format!(
                "the rollback finished but the daemon is running {current} instead of {target}"
            );
            target_job.step = step::FAILED.to_string();
            target_job.step_label = format!("failed: {message}");
            target_job.ended_at = Some(rfc3339_now());
            target_job.error = Some(JobError::new(error_code::ROLLBACK_FAILED, message));
            if let Some(attempt) = target_job.rollback.as_mut() {
                attempt.ok = Some(false);
                attempt.ended_at = Some(rfc3339_now());
                attempt.error = target_job.error.clone();
            }
            if let Err(reason) = self.persist_locked(&state) {
                eprintln!("khaen-daemon update cannot persist rollback failure: {reason}");
            }
        }
    }

    fn rollback_script_path(&self) -> Option<String> {
        if self.config.rollback_script.exists() {
            return Some(self.config.rollback_script.display().to_string());
        }
        self.rollback_info().script
    }

    /// 更新 job 内部用：把当前 job 推进一步并落盘（只影响同 id 的 job）。
    fn set_step(
        &self,
        job_id: &str,
        step: &'static str,
        progress: f64,
        label: impl Into<String>,
    ) -> Result<(), String> {
        let mut state = self.state();
        let Some(job) = state.job.as_mut() else {
            return Err("the update job disappeared from the state file".to_string());
        };
        if job.id != job_id {
            return Err(format!(
                "the update job was replaced by {} while running",
                job.id
            ));
        }
        job.step = step.to_string();
        job.progress = progress;
        job.step_label = label.into();
        self.persist_locked(&state)
    }

    /// 记下载进度（transport 实测字节；内存即时更新，落盘由 job 线程按 200 ms 节流）。
    fn set_download_progress(&self, job_id: &str, bytes: u64, expected: Option<u64>) {
        let progress = match expected.filter(|size| *size > 0) {
            Some(size) => {
                let fraction = (bytes as f64 / size as f64).clamp(0.0, 1.0);
                progress::DOWNLOAD_START
                    + (progress::DOWNLOAD_END - progress::DOWNLOAD_START) * fraction
            }
            None => progress::DOWNLOAD_START,
        };
        let label = match expected {
            Some(size) => format!("downloading ({bytes} of {size} bytes)"),
            None => format!("downloading ({bytes} bytes)"),
        };
        let mut state = self.state();
        if let Some(job) = state.job.as_mut() {
            if job.id == job_id {
                job.step = step::DOWNLOADING.to_string();
                job.progress = progress.min(progress::DOWNLOAD_END);
                job.step_label = label;
            }
        }
    }

    /// 交棒前把 step 写成 installing 并**先落盘**：install.sh 会重启 daemon，之后再写就来不及。
    fn begin_handoff(
        &self,
        job_id: &str,
        archive: &Path,
        label: impl Into<String>,
    ) -> Result<(), String> {
        let mut state = self.state();
        let Some(job) = state.job.as_mut() else {
            return Err("the update job disappeared from the state file".to_string());
        };
        if job.id != job_id {
            return Err(format!(
                "the update job was replaced by {} while running",
                job.id
            ));
        }
        job.step = step::INSTALLING.to_string();
        job.progress = progress::INSTALLING;
        job.step_label = label.into();
        job.handoff_at = Some(rfc3339_now());
        job.handoff_unix_ms = Some(unix_ms_now());
        job.archive_path = Some(archive.display().to_string());
        self.persist_locked(&state)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReconcileTrigger {
    Startup,
    Watchdog,
}

/// 看门狗线程（main 启动时拉起）：交棒超时后对账 + 自动回滚。
pub fn run_watchdog(state: Arc<crate::DaemonState>) {
    let interval = std::time::Duration::from_millis(state.update().config().watchdog_ms());
    loop {
        std::thread::sleep(interval);
        if let Some(line) = state.update().observe(state.build_info()) {
            println!("khaen-daemon update {line}");
        }
    }
}

/// 更新源错误 → 稳定码 + 真实原因（网络/源不可用/解析分别给不同码）。
pub fn fetch_error(error: FetchError) -> UpdateError {
    match error {
        FetchError::Source(reason) => UpdateError::service_unavailable(
            error_code::SOURCE,
            format!("the update source is not usable: {reason}"),
        ),
        FetchError::Network(reason) => UpdateError::bad_gateway(
            error_code::NETWORK,
            format!("cannot reach the update source: {reason}"),
        ),
        FetchError::Parse(reason) => UpdateError::bad_gateway(
            error_code::PARSE,
            format!(
                "the update source returned something that is not a release document: {reason}"
            ),
        ),
    }
}

fn validate_sha256(raw: &str, where_: &str) -> Result<String, UpdateError> {
    let trimmed = raw.trim().to_ascii_lowercase();
    let digest = match trimmed.strip_prefix("sha256:") {
        Some(stripped) => stripped.trim().to_string(),
        None => trimmed,
    };
    if digest.len() == 64 && digest.chars().all(|ch| ch.is_ascii_hexdigit()) {
        Ok(digest)
    } else {
        Err(UpdateError::bad_gateway(
            error_code::PARSE,
            format!(
                "{where_} published a malformed sha256 digest: {raw:?} (expected 64 hex chars)"
            ),
        ))
    }
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(max).collect();
    truncated.push('…');
    truncated
}

/// RFC3339 UTC 时间（与 /api/status 同一实现）。
fn rfc3339_now() -> String {
    crate::status::rfc3339_utc(SystemTime::now())
}

fn unix_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_comparison_normalizes_the_v_prefix_and_orders_prereleases() {
        assert!(versions_equal("v0.2.19", "0.2.19"));
        assert!(compare_versions("0.2.19", "0.2.9").is_gt());
        assert!(compare_versions("0.3.0", "0.3.0-rc1").is_gt());
        assert!(compare_versions("1", "1.0.0").is_eq());
        assert!(compare_versions("0.10.0", "0.9.9").is_gt());
    }

    #[test]
    fn sha256_validation_rejects_non_hex() {
        let good = "a".repeat(64);
        assert_eq!(validate_sha256(&good, "x").expect("valid"), good);
        assert_eq!(
            validate_sha256(&format!("sha256:{}", "B".repeat(64)), "x").expect("valid"),
            "b".repeat(64)
        );
        assert_eq!(
            validate_sha256("not-a-digest", "x")
                .expect_err("must reject")
                .code(),
            error_code::PARSE
        );
    }

    #[test]
    fn step_terminality_and_handoff_markers() {
        assert!(step::is_terminal(step::SUCCEEDED));
        assert!(step::is_terminal(step::FAILED));
        assert!(step::is_terminal(step::ROLLED_BACK));
        assert!(!step::is_terminal(step::INSTALLING));
        assert!(step::is_handoff(step::INSTALLING));
        assert!(step::is_handoff(step::ROLLING_BACK));
        assert!(!step::is_handoff(step::DOWNLOADING));
    }

    #[test]
    fn config_paths_follow_the_state_dir_contract() {
        let config = UpdateConfig::for_state_dir(Path::new("/var/lib/khaen"));
        assert!(config.enabled());
        assert_eq!(
            config.state_file(),
            Path::new("/var/lib/khaen/update-state.json")
        );
        assert_eq!(config.updates_dir(), Path::new("/var/lib/khaen/updates"));
        assert_eq!(config.deploy_root(), Path::new("/opt/khaen"));
        assert!(config.auto_rollback());
        let disabled = UpdateConfig::disabled("switch off");
        assert!(!disabled.enabled());
        assert_eq!(disabled.disabled_reason(), Some("switch off"));
    }
}
