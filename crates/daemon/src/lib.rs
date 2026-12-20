//! daemon 骨架（T30/T31）：把主机控制面暴露成 REST。
//!
//! 两个控制后端（`KHAEN_RT_TARGET`，见 `host_link` 模块）：
//! - `rt-host`（默认）：控制 op 经 UNIX socket 转发给真正出声的 rt-host（契约 B 行 JSON），
//!   响应原样返回；socket 不可用时如实回 503 + `host_link_unavailable`，**绝不**偷偷作用于
//!   daemon 进程内引擎冒充成功。
//! - `process`（仅测试/离线演示）：op 作用于进程内 `ControlState`（T30 的旧行为），响应与
//!   `/api/status` 显式标 `target: "daemon-process"`。
//!
//! 没有 MemoryEngine，也没有"假装成功"的接口：还没实现的 op 返回 501 并带原因，`/api/status`
//! 的 wired/not_wired 如实反映当前能力。
//!
//! # 错误码 → HTTP 状态码
//!
//! - `bad_request` → 400：请求字段缺失/类型不对、方案文件读不到、sha256 不符、方案解码失败。
//! - `unknown_op` → 404：REST 上没有这个 op 资源，与未知路径一致（另一种合理选择是 400，
//!   这里固定选 404，并由测试锁住）。
//! - `unsupported` → 501：op 存在但当前未实现。
//! - `admission_rejected` → 409：方案超预算/结构非法，或与当前运行时配置不匹配。
//! - `engine_token_invalid` → 409：没有对应草稿或 token 不符（先 prepare / 用正确 token）。
//! - `no_base_plan` → 409：surface 补丁前还没有已生效方案。
//! - `no_history` → 409：rollback 前还没有任何已生效版本。
//! - `host_link_unavailable` → 503：rt-host 控制 socket 不可用（连接失败/超时；已按语义重试
//!   一次，见 `host_link` 模块的重试策略）。
//! - 其余 → 500。
//!
//! # 路由（M0 静态托管）
//!
//! - `/api/*`：控制面 REST（语义见各 handler）；未知 `/api` 路径返回结构化 JSON 404
//!   （`{ok:false,error:"not_found",message}`），不回退成 SPA 页面。
//! - `/healthz`：无认证探活 `{ok,version,uptime_s}`。
//! - `/api/mute` / `/api/prepare` / `/api/commit` / `/api/abort` / `/api/coeff` /
//!   `/api/plan/inspect` / `/api/surface` / `/api/rollback` / `/api/format`：控制面 op。
//!   rt-host 目标下转成契约 B 请求发给 rt-host 并原样返回响应；process 目标下作用于进程内引擎，
//!   响应带 `target: "daemon-process"`。
//! - `/api/status`：M2 聚合状态（PLAN §4.4 的 `khaen-status/v1`，见 `status` 模块）：
//!   **主路径是 socket status**（rt-host 自己报的 age/state/plan/format/device/counters，
//!   `host_link.mode=socket`）；socket 不可用时退回 rt-host 状态文件
//!   （`KHAEN_RT_STATUS_FILE`，启动时注入；`host_link.mode=file`），文件也没有则
//!   `mode=none`；daemon 自身字段（版本/uptime/bind）照常返回，**绝不 500**。
//! - `/api/meta`：`{api_version,web_version,ops,surfaces,not_wired}`，值与能力来自
//!   `khaen_host::control` 的既有常量（见 `meta` 模块）。
//! - `/api/calibration/*`：T36 校准 REST（uploads/jobs/artifacts/wizard，见 `calibration` 模块）。
//!   T70h-b 起 `main` 注入生产后端 `calibration::backend::JobManagerCalibration`
//!   （khaen-calibration 的 JobManager + 离线 OfflineJobBackend；全程离线、不打开设备、不出声）：
//!   job 状态机 queued/running/succeeded/failed/cancelled + created/updated unix + progress +
//!   白名单 artifacts（manifest sha 下载时重算校验）+ apply/rollback 两阶段（按
//!   `host_link.target` 路由 process/rt-host）。初始化失败时如实降级 not_wired + 真实原因
//!   （`calibration::not_wired`）；上传与向导配置不依赖 job 后端，照常可用。
//! - `/api/system/*`：T46 系统页后端（info/logs/diagnostics/password/restart，见 `system` 模块）。
//!   缺失字段 null + reasons；journalctl 不可用 503 `logs_unavailable`；重启需
//!   `KHAEN_ALLOW_RESTART=1`（否则 403 `restart_disabled`）；daemon 自身重启 501。
//! - `/api/channels` 与 `/api/plan/upload|history`：T55 M4 后端（见 `channels` / `plan_api` /
//!   `plan_store` 模块）。T61 起 rt-host 目标真正接通 M3b 热重配：GET 优先用
//!   `channels_status` 的 current/device/probe/generation（拿不到 null + reasons，方案 routing
//!   作为 mapping 的补充来源）；PUT 两阶段 prepare -> `channels_prepare`、commit ->
//!   `channels_commit`（成功回执原样透传 applied/changed/generation/gap_ms/format/graph_dropped，
//!   失败回执的 rolled_back 等回滚真值原样带出）、abort -> `channels_abort`；
//!   本地镜像记在 `channels_mirror`（最近一次成功 commit + 方案路由失效标记）。
//!   process 目标（`KHAEN_RT_TARGET=process`）没有数据面热重配，PUT 任何阶段都 501
//!   `host_link_unsupported` + reason（不假成功）。
//! - `/api/routing`：T92 只读路由矩阵（见 `routing` 模块）。`rows`=内容声道、
//!   `columns`=DAC 输出，来源是 rt-host channels status（`current.content_channels` /
//!   `current.channels`），整体不可用时回退方案库的解码方案结构（`source="plan-inspect"`）；
//!   `crosspoints` 恒为空数组 + `reasons.crosspoints`（现有来源没有 per-crosspoint 的
//!   gain/polarity/delay，**绝不 0.0 假填**）。认证与其它 /api 端点同一中间件。
//! - `/api/motu`：T57 MOTU 控制面（见 `motu` 模块）。GET 恒 200：检测对象
//!   （detected/model/control_reachable/reason）+ mute/vol 现状，设备读不到就 null + reasons，
//!   Windows/无设备 detected=false 不报错。POST/PUT `/api/motu/volume` 两阶段：prepare 只校验
//!   并签发 token（不写设备），commit 才逐通道单键写 + 回读；批量 400、设备写失败 502 + 设备码。
//!   该模块只服务显式 `/api/motu*` 设备操作；`/api/mute` 是应用输出软件静音，绝不写 CueMix。
//! - `/api/auth/*`：M1 认证（setup/login/session/logout/password），argon2id PHC 存
//!   `${KHAEN_STATE_DIR:-/var/lib/khaen}/auth.json`（见 `auth` 模块）。除 `/healthz` 与
//!   `/api/auth/status|setup|login` 外，全部 `/api` 要求会话；写方法（Cookie 会话）额外要求
//!   `X-KHAEN-CSRF`；`/api` 响应统一带 `X-KHAEN-API-Version: 1` / `X-KHAEN-Web-Version` /
//!   `Cache-Control: no-store`。
//! - 其余 `GET`：内嵌 `webui/dist` 静态资源；未知路径回退 `index.html`（SPA fallback），
//!   路径查找只命中编译期内嵌表、从不读文件系统，目录穿越被显式拒绝（见 `webui` 模块）。

// 大号 status fixture（serde_json::json!）在测试里需要更深的宏递归。
#![recursion_limit = "256"]

pub mod aes67;
/// 新增端点共用的 M1 错误体（docs/API.md §11-A）。
mod api_error;
/// 音频通道 profile 后端（T71，docs/API.md §12）：模型/校验/存储/方案生成/只读能力探测。
pub mod audio_profile;
pub mod auth;
/// GET/PUT /api/bass（新契约）：低音分配关系与按角色的分频，走与路由相同的落地管线。
pub mod bass;
pub mod bind;
/// 校准 REST 层（T36）：jobs / uploads / artifacts / wizard。
pub mod calibration;
/// M4 方案与声道后端（T55）：/api/channels 两阶段改声道映射 + /api/plan/upload|history。
pub mod channels;
/// /api/channels 的 daemon 本地镜像（T61）：草稿路由意图 + 最近一次成功 commit + 方案路由失效标记。
pub mod channels_mirror;
pub mod device;
mod events;
/// daemon → rt-host 控制通道代理（T70f-b）：契约 B 行 JSON 客户端 + 诚实降级。
pub mod host_link;
/// GET /api/limits（新契约 §3.16）：范围与预算的唯一事实源（admission / designer / 运行期格式）。
pub mod limits;
mod meta;
/// 通道模型（model.json）：WebUI 新契约的唯一真相（路由表 / 通道属性 / 低音 / 版本 / 幂等）。
///
/// 纯显式路由：每个 connected cell 编译成一条 `Fold`，不做 audio_profile 的自动推导。
pub mod model;
/// MOTU UltraLite-mk5 控制面（独立可选模块）：/api/motu 检测 + 两阶段音量；**不参与输出/mute/校准**。
pub mod motu;
/// 静音状态审计（T47）：每次**真的**改了静音都留一条带稳定 `source` 的记录
/// （stdout/journal 一行 + `/api/status.mute_audit` 最近事件），用来回答“谁把静音改回去了”。
pub mod mute_audit;
/// 用户静音意图持久化 + rt-host 重启后的恢复（T42）：`model.json` 的 `desired_mute` 加法字段，
/// 看门狗在**方案重推完成**（`plan_watch.in_sync`）且安全门放行之后才解除静音，
/// 设备缺失/安全故障时保持 fail-closed 并如实写 `/api/status.mute_restore`。
pub mod mute_restore;
/// T403b / ABI v4 版本门：prepare 前检查 rt-host 的 `plan_abi_max`（旧 rt-host fail-closed 不接 v4）。
pub mod plan_abi;
/// M4 方案 REST（T55）：POST /api/plan/upload、GET /api/plan/history。
pub mod plan_api;
/// 方案库（T55）：上传内容寻址存储 + 已 prepare/commit 方案元数据与生效历史。
pub mod plan_store;
/// 引擎方案看门狗（T318x）：引擎重启后把 daemon 最后一次成功下发的方案推回去。
///
/// 只在不一致时下发（每秒一次 status 比较）；重下发用同一份已编译方案字节，不重编译、不写
/// model.json；失败/离线按退避重试并如实写 `/api/status.plan_watch`。
pub mod plan_watch;
/// GET /api/routing（T92）：只读路由矩阵（行=内容声道、列=DAC 输出）；数据只取自
/// rt-host channels status 与方案库解码结构，缺什么就给空数组 + reasons，绝不编交点值。
pub mod routing;
/// GET /api/sinks（新契约）：输出端点（DAC 设备）清单，来源是模型通道 + 设备监督器快照。
pub mod sinks;
/// 通道识别测试音代理（T71，docs/API.md §12.2/§12.6）：daemon 侧安全门 + rt-host test_tone 转发。
pub mod speaker_test;
/// 启动下发（T303）：daemon 起来、host link 就绪后把当前 model.json 编译并下发给引擎。
///
/// 复用写路径的编译 -> prepare -> 落盘 -> commit（不新写一套编译逻辑）；失败/超时只记日志与
/// `/api/status.startup_apply`，**绝不阻止 daemon 启动**；有未提交草稿时跳过（不覆盖用户编辑）。
pub mod startup_apply;
pub mod status;
/// 系统信息 / 日志 / 诊断 / 改密 / 重启 API（T46，M6 系统页后端提前）。
pub mod system;
/// 一键自动更新（T48）：检查 / 下载 / 校验 / 交棒安装 / 重启后对账。
pub mod update;
/// D-030 软件总音量：`GET/PUT /api/volume` + model.json 持久化 + 引擎重启后的恢复看门狗。
pub mod volume;
mod webui;
pub mod webui_assets;

use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::Value;

use khaen_host::control::{error, ControlError};
use khaen_host::{ControlState, EngineConfig};

use crate::host_link::{HostLink, LinkError, Target, WireReply};

pub use device::DeviceMonitor;

/// daemon 的 crate 版本（workspace `version`，即 `CARGO_PKG_VERSION`）。
///
/// 注意：这是编译进二进制的 crate 版本，**不是**部署 release 版本。`/healthz` 与
/// `/api/system/info` 的 `release_version` 来自构建期 `KHAEN_BUILD_VERSION`（T46，
/// 见 `system::build_info`）；两者不一致时系统页会醒目提示。`/api/status` 的
/// `daemon.version` 保持 crate 版本口径不变。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// 控制台版本：构建期从 `webui/package.json` 的 `version` 读取
/// （`build.rs` 生成 `webui_assets::WEBUI_PACKAGE_VERSION`；`webui/package.json` 读不到时
/// 回退 workspace 版本）。`/api/meta` 的 `web_version` 直接用它，不另编一个数字。
pub const WEB_VERSION: &str = webui_assets::WEBUI_PACKAGE_VERSION;

/// REST API 版本：与契约 B 的主机控制协议版本同源（`khaen_host::PROTOCOL_VERSION` 是版本事实源）。
pub const API_VERSION: u32 = khaen_host::PROTOCOL_VERSION as u32;

/// daemon 启动错误：引擎配置错误或认证存储不可用（两者都 fail-closed，不静默降级）。
#[derive(Debug)]
pub enum DaemonError {
    /// 引擎/控制面构造失败。
    Engine(khaen_host::EngineError),
    /// 认证存储（auth.json）不可用或内容损坏。
    Auth(auth::AuthError),
}

impl std::fmt::Display for DaemonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Engine(error) => write!(f, "engine: {error}"),
            Self::Auth(error) => write!(f, "auth: {error}"),
        }
    }
}

impl std::error::Error for DaemonError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Engine(error) => Some(error),
            Self::Auth(error) => Some(error),
        }
    }
}

impl From<khaen_host::EngineError> for DaemonError {
    fn from(error: khaen_host::EngineError) -> Self {
        Self::Engine(error)
    }
}

impl From<auth::AuthError> for DaemonError {
    fn from(error: auth::AuthError) -> Self {
        Self::Auth(error)
    }
}

/// daemon 共享状态。
#[derive(Debug)]
pub struct DaemonState {
    control: Mutex<ControlState>,
    device: Mutex<DeviceMonitor>,
    /// AES67 输入设置与 SAP 发现（控制面；不进入实时音频路径）。
    aes67: aes67::Aes67Hub,
    /// 认证/会话存储（argon2id PHC + 会话 + 登录限速）。
    auth: Mutex<auth::AuthStore>,
    /// 进程启动时刻（`/healthz` 的 `uptime_s`）。
    started: std::time::Instant,
    /// 启动时解析的监听地址（`/api/status` 的 `daemon.bind`；handler 不读环境变量）。
    bind: std::net::SocketAddr,
    /// rt-host 状态文件路径（`/api/status` 退回读取；生产由 `KHAEN_RT_STATUS_FILE` 注入）。
    rt_status_file: std::path::PathBuf,
    /// 控制通道客户端（rt-host UNIX socket 代理，见 [`host_link`]）。
    ///
    /// 构造默认 rt-host 目标 + 默认 socket 路径；生产由 `main` 按 `KHAEN_RT_*` 环境变量注入，
    /// 测试注入假传输或 process 目标。
    host_link: Arc<HostLink>,
    /// 状态目录（auth.json / uploads / wizard.json 同源；测试注入 tempdir）。
    state_dir: std::path::PathBuf,
    /// 校准 REST 层（服务 + 事件缓存 + 上传/向导存储）。
    calibration: calibration::CalibrationHub,
    /// 系统采集实现（T46）：/proc、systemctl、journalctl；生产为 NativeProbe，测试注入假实现。
    system: Arc<dyn system::SystemProbe>,
    /// 构建信息（T46）：crate / release / commit 三口径（默认来自 build.rs 构建期常量）。
    build: system::BuildInfo,
    /// rt-host 重启开关（T46：KHAEN_ALLOW_RESTART，启动时解析；handler 不读环境）。
    restart: system::RestartPolicy,
    engine: system::RestartPolicy,
    /// 最近一次成功重启 rt-host 的时刻（RFC3339；进程内，不持久化）。
    last_restart: Mutex<Option<String>>,
    /// 方案库（T55）：上传内容寻址存储 + 已 prepare/commit 方案元数据 + 生效历史。
    plans: plan_store::PlanStore,
    /// /api/channels 的本地镜像（T61）：prepare 记下的 lane -> DAC 路由意图、
    /// 最近一次成功 channels_commit 的回执快照、方案图被重配丢弃后的 routing 失效标记。
    channels_mirror: channels_mirror::ChannelsMirror,
    /// MOTU 控制面（T57）：检测 + 两阶段音量草稿 + 设备实现（生产 NativeMotu，测试注入假控制面）。
    motu: motu::MotuHub,
    /// 音频通道 profile（T71）：已保存 profile（audio-profile.json）+ prepare 草稿。
    audio_profile: audio_profile::AudioProfileStore,
    /// 通道模型（model.json）：路由表 / 通道属性 / 低音 / config_version / 24h 幂等表。
    model: model::ModelStore,
    /// 启动下发结果（T303）：`None` = 还没有结论（还在等 host link / 还没被触发）。
    startup_apply: Mutex<Option<startup_apply::StartupApplyOutcome>>,
    /// 引擎方案看门狗（T318x）：最后一次成功下发的 graph_id（比较基准）+ 监控状态。
    plan_watch: Mutex<plan_watch::WatchStatus>,
    /// 静音恢复看门狗（T42）：用户期望的静音状态恢复到了哪一步（`/api/status.mute_restore`）。
    mute_restore: Mutex<mute_restore::RestoreStatus>,
    /// 静音状态审计（T47）：每次真的改了静音都留一条带 `source` 的记录。
    mute_audit: mute_audit::MuteAudit,
    /// `poll_device` 上一次强制静音的结论分类（防止每 500 ms 轮询刷同一条审计）。
    poll_mute: Mutex<Option<&'static str>>,
    /// 通道识别测试音（T71）：服务端安全门配置 + 可注入墙钟（生产由 main 从环境变量解析）。
    speaker_test: speaker_test::SpeakerTestRuntime,
    /// 出声门禁（生产 = 调 khaen-sound gate；测试可注入允许版）。
    sound_gate: Arc<dyn speaker_test::SoundGate>,
    /// 一键自动更新（T48）：更新源 + 落盘状态 + 可注入的传输/执行器/磁盘探针。
    update: Arc<update::UpdateHub>,
}

impl DaemonState {
    /// 用主机默认配置新建；设备监督器默认未接线（原因随 status 一起上报）；
    /// 认证状态目录取 `KHAEN_STATE_DIR`（缺省 `/var/lib/khaen`）。
    pub fn new(config: EngineConfig) -> Result<Self, DaemonError> {
        Self::new_with_auth(config, auth::AuthConfig::from_env())
    }

    /// 用显式认证配置新建（测试注入临时目录/低成本 KDF 参数；生产由 `new` 走环境变量）。
    pub fn new_with_auth(
        config: EngineConfig,
        auth_config: auth::AuthConfig,
    ) -> Result<Self, DaemonError> {
        // 状态目录先取出来：auth.json / uploads / wizard.json 都在同一个目录下
        // （auth 的语义不改，只是复用它的目录配置）。
        let state_dir = auth_config.state_dir().to_path_buf();
        Ok(Self {
            control: Mutex::new(ControlState::new(config)?),
            device: Mutex::new(DeviceMonitor::disabled(
                "device supervisor is not wired: no probe/rate-control configured in this process",
            )),
            aes67: aes67::Aes67Hub::new(&state_dir),
            auth: Mutex::new(auth::AuthStore::load(auth_config)?),
            started: std::time::Instant::now(),
            bind: bind::default_addr(),
            rt_status_file: std::path::PathBuf::from(status::DEFAULT_RT_STATUS_FILE),
            host_link: HostLink::new(host_link::HostLinkConfig::default()),
            calibration: calibration::CalibrationHub::new(state_dir.clone()),
            system: Arc::new(system::NativeProbe::default()),
            build: system::BuildInfo::from_build(),
            restart: system::RestartPolicy::from_env(),
            engine: system::engine_policy_from_env(),
            last_restart: Mutex::new(None),
            plans: plan_store::PlanStore::new(&state_dir),
            channels_mirror: channels_mirror::ChannelsMirror::new(),
            // 默认实现：crate 默认的 /proc/asound/cards + 默认控制网地址、无密码；
            // Windows/无设备时检测如实 detected=false，不建立任何连接。
            motu: motu::MotuHub::new(std::sync::Arc::new(motu::NativeMotu::default())),
            audio_profile: audio_profile::AudioProfileStore::new(&state_dir),
            model: model::ModelStore::new(&state_dir),
            startup_apply: Mutex::new(None),
            plan_watch: Mutex::new(plan_watch::WatchStatus::not_started()),
            mute_restore: Mutex::new(mute_restore::RestoreStatus::not_started()),
            mute_audit: mute_audit::MuteAudit::production(),
            poll_mute: Mutex::new(None),
            sound_gate: Arc::new(speaker_test::CliSoundGate),
            // 默认不接线：main 用 KHAEN_UPDATE* 构造 UpdateConfig 注入；测试显式注入假源/假执行器。
            update: Arc::new(update::UpdateHub::new(update::UpdateConfig::disabled(
                "the update subsystem is not wired in this process (no UpdateConfig was injected)",
            ))),
            speaker_test: speaker_test::SpeakerTestRuntime::new(
                speaker_test::SpeakerTestConfig::disabled_default(),
            ),
            state_dir,
        })
    }

    /// 接线设备监督器（由 `main` 按配置构造；测试也用真实监督器 + 假组件）。
    pub fn with_device(mut self, monitor: DeviceMonitor) -> Self {
        self.device = Mutex::new(monitor);
        self
    }

    /// 注入启动时解析的监听地址（由 `main` 从 `KHAEN_BIND`/`KHAEN_PORT` 解析后传入）。
    ///
    /// `/api/status` 的 `daemon.bind` 用它，handler 里不读环境变量（测试可注入任意值）。
    pub fn with_bind(mut self, bind: std::net::SocketAddr) -> Self {
        self.bind = bind;
        self
    }

    /// 注入 rt-host 状态文件路径（`/api/status` 退回读取；测试注入 tempdir）。
    pub fn with_rt_status_file(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.rt_status_file = path.into();
        self
    }

    /// 注入控制通道客户端（生产由 `main` 按 `KHAEN_RT_SOCKET/KHAEN_RT_TARGET` 构造；
    /// 测试注入假传输或 `HostLink::process()`）。
    pub fn with_host_link(mut self, link: Arc<HostLink>) -> Self {
        self.host_link = link;
        self
    }

    /// 控制通道客户端（handler 用；`Arc` 便于把阻塞的 socket 往返丢给 blocking 线程池）。
    pub fn host_link(&self) -> &Arc<HostLink> {
        &self.host_link
    }

    /// 注入 MOTU 控制面实现（生产由 `main` 按环境变量构造 [motu::NativeMotu]；
    /// 测试注入 FakeCueMix，禁真实网络/设备）。
    pub fn with_motu(mut self, control: Arc<dyn motu::MotuControl>) -> Self {
        self.motu = motu::MotuHub::new(control);
        self
    }

    /// MOTU 控制面（只服务 /api/motu* 的显式设备操作；输出/mute/校准不依赖它）。
    pub fn motu(&self) -> &motu::MotuHub {
        &self.motu
    }

    /// 音频通道 profile 存储（/api/audio-profile 与 /api/channels 的角色加法字段使用）。
    pub fn audio_profile(&self) -> &audio_profile::AudioProfileStore {
        &self.audio_profile
    }

    /// 通道模型存储（/api/routing、/api/channels、/api/limits、/api/bass 的真相来源）。
    pub fn model(&self) -> &model::ModelStore {
        &self.model
    }

    /// 记一次启动下发的结果（`/api/status.startup_apply` 的来源；见 [`startup_apply`]）。
    pub fn record_startup_apply(&self, outcome: &startup_apply::StartupApplyOutcome) {
        *self
            .startup_apply
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(outcome.clone());
    }

    /// 启动下发的结论（`None` = 还没跑出结论）；看门狗据此判断“启动下发失败过、可以接管重试”。
    pub fn startup_apply_outcome(&self) -> Option<startup_apply::StartupApplyOutcome> {
        self.startup_apply
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// `/api/status.startup_apply`：没跑出结论时 `ok:null` + 原因（不编成 false）。
    pub fn startup_apply_status(&self) -> Value {
        match self.startup_apply_outcome() {
            Some(outcome) => outcome.to_json(),
            None => startup_apply::not_run_json(),
        }
    }

    /// 记一次**成功下发**的方案 graph_id（看门狗的期望值；只在 commit 成功之后调用）。
    ///
    /// 调用方是两条下发路径：写路径/校准 apply（`model::apply_candidate`）与看门狗自己的重下发
    /// （`model::repush_plan`）。没有成功下发过时为 `None`（看门狗不猜、不推）。
    pub fn record_applied_plan(&self, graph_id: &str) {
        self.plan_watch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .note_applied(graph_id);
    }

    /// 引擎应该跑的那份方案 graph_id（最后一次成功下发的；`None` = 本进程还没成功下发过）。
    pub fn applied_plan_graph_id(&self) -> Option<String> {
        self.plan_watch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .desired()
            .map(str::to_string)
    }

    /// 记一轮看门狗状态（`/api/status.plan_watch` 的来源；见 `crate::plan_watch`）。
    ///
    /// 保留已记下的 graph_id 基准：那个字段只由 [Self::record_applied_plan] 写。
    pub fn record_plan_watch(&self, status: &plan_watch::WatchStatus) {
        self.plan_watch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .absorb(status);
    }

    /// `/api/status.plan_watch`：引擎此刻跑的是不是 daemon 最后下发的那份方案。
    pub fn plan_watch_status(&self) -> Value {
        self.plan_watch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .to_json()
    }

    /// 记一轮静音恢复状态（`/api/status.mute_restore` 的来源；见 `crate::mute_restore`）。
    pub fn record_mute_restore(&self, status: &mute_restore::RestoreStatus) {
        *self
            .mute_restore
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = status.clone();
    }

    /// `/api/status.mute_restore`：用户静音意图恢复到了哪一步（最近一轮的结论）。
    pub fn mute_restore_status(&self) -> Value {
        self.mute_restore
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .to_json()
    }

    /// 静音状态审计（T47；handler/看门狗写，`/api/status.mute_audit` 读）。
    pub fn mute_audit(&self) -> &mute_audit::MuteAudit {
        &self.mute_audit
    }

    /// 注入审计实现（测试注入 sink 收事件，不去断言 stdout）。
    pub fn with_mute_audit(mut self, audit: mute_audit::MuteAudit) -> Self {
        self.mute_audit = audit;
        self
    }

    /// `poll_device` 的审计去重：只有**真的变化**（`applied`）或结论分类变化才记一条。
    ///
    /// 为什么要去重：`poll_device` 每 500 ms 都会重新下发静音（幂等），逐条记会把 journal 刷满，
    /// 等于没有审计。返回 `true` 表示这一次值得记。
    fn note_poll_mute(&self, category: Option<&'static str>) -> bool {
        let mut slot = self
            .poll_mute
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = *slot;
        *slot = category;
        // 只在结论**分类变化**时记一条：
        // - 一次真实的静音变化必然伴随分类变化（之前是 idempotent/None），所以不会漏；
        // - 连续同样分类（锁存期间每 500 ms 的幂等重压、持续失败）不刷屏；
        // - 从失败恢复（failed -> idempotent）也算变化，值得留一条。
        match category {
            None => false,
            Some(category) => previous != Some(category),
        }
    }

    /// 测试音运行时配置（/api/speaker-test 安全门与 /api/meta 能力条目使用）。
    /// 出声门禁（/api/speaker-test 在下发 test_tone 前必须过它）。
    pub fn sound_gate(&self) -> &Arc<dyn speaker_test::SoundGate> {
        &self.sound_gate
    }

    /// 注入更新配置（main 从 KHAEN_UPDATE* 解析后注入；测试用 with_update_hub 注入假组件）。
    pub fn with_update(mut self, config: update::UpdateConfig) -> Self {
        self.update = Arc::new(update::UpdateHub::new(config));
        self
    }

    /// 注入已装配好的更新中心（测试注入假更新源/假执行器/假磁盘；生产用 with_update）。
    pub fn with_update_hub(mut self, hub: Arc<update::UpdateHub>) -> Self {
        self.update = hub;
        self
    }

    /// 一键自动更新中心（handler 用；Arc 便于把阻塞的下载/校验丢给线程池与 job 线程）。
    pub fn update(&self) -> &Arc<update::UpdateHub> {
        &self.update
    }

    /// 注入出声门禁（测试用；生产不要改）。
    pub fn with_sound_gate(mut self, gate: Arc<dyn speaker_test::SoundGate>) -> Self {
        self.sound_gate = gate;
        self
    }

    pub fn speaker_test(&self) -> &speaker_test::SpeakerTestRuntime {
        &self.speaker_test
    }

    /// 注入测试音配置（main 从 KHAEN_SPEAKER_TEST/KHAEN_SOUND_WINDOW 解析后注入）。
    pub fn with_speaker_test(mut self, config: speaker_test::SpeakerTestConfig) -> Self {
        self.speaker_test = speaker_test::SpeakerTestRuntime::new(config);
        self
    }

    /// 注入完整测试音运行时（测试注入假墙钟；生产用 with_speaker_test）。
    pub fn with_speaker_test_runtime(mut self, runtime: speaker_test::SpeakerTestRuntime) -> Self {
        self.speaker_test = runtime;
        self
    }

    /// 注入校准 job 服务（替换默认未接线实现；daemon 会把事件汇注入给它）。
    ///
    /// 生产由 lead 在 backend 落地后接线；测试注入 fake，REST 层用真实 TCP 端到端验证。
    pub fn with_calibration(
        mut self,
        service: std::sync::Arc<dyn calibration::service::CalibrationService>,
    ) -> Self {
        self.calibration = self.calibration.with_service(service);
        self
    }

    /// 校准 REST 共享状态（handler / status 聚合使用）。
    pub fn calibration(&self) -> &calibration::CalibrationHub {
        &self.calibration
    }

    /// 注入系统采集实现（T46；生产默认 NativeProbe，测试注入假实现）。
    pub fn with_system_probe(mut self, probe: Arc<dyn system::SystemProbe>) -> Self {
        self.system = probe;
        self
    }

    /// 注入构建信息（T46；测试注入 release 版本，验证 crate / release / commit 三口径）。
    pub fn with_build_info(mut self, build: system::BuildInfo) -> Self {
        self.build = build;
        self
    }

    /// 注入重启能力（T46；生产由 main 从 KHAEN_ALLOW_RESTART 解析，fail-closed）。
    pub fn with_restart_policy(mut self, policy: system::RestartPolicy) -> Self {
        self.restart = policy;
        self
    }

    /// 系统采集实现（/api/system/* handler 使用）。
    pub fn system_probe(&self) -> &Arc<dyn system::SystemProbe> {
        &self.system
    }

    /// 构建信息（/api/system/info 与 /healthz 的版本来源）。
    pub fn build_info(&self) -> &system::BuildInfo {
        &self.build
    }

    /// 重启能力（/api/system/info 的 restart，/api/system/restart 的守卫）。
    pub fn restart_policy(&self) -> &system::RestartPolicy {
        &self.restart
    }

    /// 引擎启停能力（/api/system/engine 的守卫；KHAEN_ALLOW_ENGINE_CONTROL，默认关闭）。
    pub fn engine_policy(&self) -> &system::RestartPolicy {
        &self.engine
    }

    /// 注入引擎启停能力（测试用）。
    pub fn with_engine_policy(mut self, policy: system::RestartPolicy) -> Self {
        self.engine = policy;
        self
    }

    /// 最近一次成功重启 rt-host 的时刻（RFC3339；从未重启为 None）。
    pub fn last_restarted_at(&self) -> Option<String> {
        self.last_restart
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 记录一次成功的 rt-host 重启（进程内状态；不持久化）。
    pub(crate) fn record_restart(&self, at: String) {
        *self
            .last_restart
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(at);
    }

    /// 方案库（T55：/api/channels 的 routing 段与 /api/plan/history 的来源）。
    pub fn plans(&self) -> &plan_store::PlanStore {
        &self.plans
    }

    /// /api/channels 的本地镜像（T61；见 `channels_mirror` 模块）。
    pub fn channels_mirror(&self) -> &channels_mirror::ChannelsMirror {
        &self.channels_mirror
    }

    /// `/api/status` 的 calibration 三字段来源（服务状态 + 进程内事件缓存合并）。
    pub fn calibration_status(&self) -> calibration::service::CalibrationStatus {
        self.calibration.status()
    }

    /// AES67 输入设置 / SAP 发现共享状态。
    pub fn aes67(&self) -> &aes67::Aes67Hub {
        &self.aes67
    }

    /// 状态目录（auth.json / uploads / wizard.json 同源）。
    pub fn state_dir(&self) -> &std::path::Path {
        &self.state_dir
    }

    /// 控制面（测试与内部使用）。
    pub fn control(&self) -> std::sync::MutexGuard<'_, ControlState> {
        self.control
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 设备监督器（测试与内部使用）。
    pub fn device(&self) -> std::sync::MutexGuard<'_, DeviceMonitor> {
        self.device
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 认证/会话存储（中间件与 auth handler 使用）。
    pub(crate) fn auth(&self) -> std::sync::MutexGuard<'_, auth::AuthStore> {
        self.auth
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 轮询设备监督器，并在锁存时把引擎静音（fail-closed）。返回最新设备快照。
    ///
    /// 恢复只能是用户显式 `/api/mute false` / `PUT /api/volume {muted:false}`（这里**从不**
    /// 主动解除静音）。但“用户已经明确要出声、设备此刻健康”时，这里也不许把那次解除压回去
    /// ——见下面的“用户意图优先”判据（T47，2026-12-13 现场根因）。
    pub fn poll_device(&self) -> Value {
        let mut snapshot = self.device().poll();
        if !self.device().requires_mute() {
            self.note_poll_mute(None);
            return snapshot;
        }
        // “用户意图优先”判据（T47）：`requires_mute()` 是**锁存**语义——
        // `SafetySupervisor::clear_fault()` 只从 `Faulted` 成功，而监督器一旦 `latched`
        // 就停止推进（`DeviceSupervisor::poll` 提前返回），设备早就恢复了锁存也不会自己清。
        // 这条件锁存若无限期盖住用户明确持久化的 `desired_mute=false`，就会出现实测故障：
        // 用户在网页解除静音后 1 s 又被压回静音、且再也解除不掉（只能重启 daemon）。
        //
        // 判据：设备**此刻**健康（`device_health()` 当场从监督器状态 + rt-host 自报的可自清
        // 字段判定，不看锁存本身）**且**用户已表达要出声 → 先清锁存，本轮不再强制静音。
        //
        // 为什么安全：① 真故障时健康判据不成立，静音照旧压住（fail-closed 不变）；
        // ② 清完之后下一轮仍从 `requires_mute()` 重新判断，监督器若再次发现故障会立刻
        // 重新锁存（500 ms 内），不是“放行一次就永久放行”；③ 这里只**不压**静音，
        // 从不主动发 unmute（解除仍来自用户那一次显式请求）。
        if self.model().desired_mute() == Some(false) {
            let health = device_health(self);
            if health.verdict() == Some(true) {
                let cleared = self.device().clear_fault();
                let still = self.device().requires_mute();
                if cleared && !still {
                    snapshot = self.device().status();
                    if self.note_poll_mute(Some("intent_priority")) {
                        self.mute_audit().record(mute_audit::MuteAuditEvent::new(
                            "poll_device:intent_priority",
                            Some(false),
                            None,
                            "latch_cleared",
                            Some(format!(
                                "the device is healthy ({}) and the user persisted desired_mute=false: the stale safety latch was cleared and is no longer forced back to muted",
                                health.summary()
                            )),
                        ));
                    }
                    return snapshot;
                }
            }
        }
        // 锁存期间每次轮询都重新下发静音：请求是块边界幂等的，代价只是一次控制面往返；
        // 用户若在真故障期间显式解除静音，下一次轮询必须把它重新压回去（fail-closed）。
        //
        // 目标为 rt-host 时静音必须发给真正出声的数据面（daemon 进程内引擎不发声）；
        // 链路不可用时只能如实放弃（rt-host 自己的设备监督器在设备缺失时也是 fail-closed），
        // 这里不因为发不出去就假装成功。
        let (category, observed, failure) = match self.host_link().target() {
            Target::Process => {
                let body = self.control().mute_json(true);
                (
                    mute_outcome_category(&body),
                    body.get("mute").and_then(Value::as_bool),
                    None,
                )
            }
            Target::RtHost => match self.host_link().call(serde_json::json!({
                "op": "mute",
                "mute": true,
            })) {
                Ok(WireReply::Success(body)) => (
                    mute_outcome_category(&body),
                    body.get("mute").and_then(Value::as_bool),
                    None,
                ),
                Ok(WireReply::Failure { code, message, .. }) => {
                    ("failed", None, Some(format!("{code}: {message}")))
                }
                Err(error) => (
                    "failed",
                    None,
                    Some(format!("{} ({})", error.message, error.code)),
                ),
            },
        };
        if self.note_poll_mute(Some(category)) {
            self.mute_audit().record(mute_audit::MuteAuditEvent::new(
                "poll_device:requires_mute",
                Some(true),
                observed,
                category,
                failure.or_else(|| {
                    Some(
                        "the device supervisor latched a safety fault (requires_mute=true): the fail-closed mute is re-asserted on every poll"
                            .to_string(),
                    )
                }),
            ));
        }
        snapshot
    }

    /// 最近一次设备快照（不轮询）。
    pub fn device_json(&self) -> Value {
        self.device().status()
    }

    /// 进程启动以来的整秒数（`/healthz` 用；测试里通常为 0）。
    pub fn uptime_s(&self) -> u64 {
        self.started.elapsed().as_secs()
    }

    /// 启动时解析的监听地址（`/api/status` 的 `daemon.bind`）。
    pub fn bind(&self) -> std::net::SocketAddr {
        self.bind
    }

    /// rt-host 状态文件路径（`/api/status` 聚合读取）。
    pub fn rt_status_file(&self) -> &std::path::Path {
        &self.rt_status_file
    }

    /// 控制面当前的引擎配置（`/api/status` 的 `format.block_frames`/`channels` 来源）。
    pub fn engine_config(&self) -> EngineConfig {
        self.control().engine().config().clone()
    }
}

/// 组装路由。
pub fn router(state: Arc<DaemonState>) -> Router {
    Router::new()
        .route("/healthz", get(meta::healthz))
        // M1 认证（PLAN §4.2）：status/setup/login 匿名可访问，其余要求会话。
        .route("/api/auth/status", get(auth::status))
        .route("/api/auth/setup", post(auth::setup))
        .route("/api/auth/login", post(auth::login))
        .route("/api/auth/session", get(auth::session))
        .route("/api/auth/logout", post(auth::logout))
        .route("/api/auth/password", post(auth::password))
        .route("/api/meta", get(meta::api_meta))
        .route("/api/status", get(status))
        .route("/api/events", get(events::events))
        .route("/api/mute", post(mute))
        .route("/api/prepare", post(prepare))
        .route("/api/commit", post(commit))
        .route("/api/abort", post(abort))
        .route("/api/coeff", get(coeff))
        .route("/api/plan/inspect", post(inspect))
        .route("/api/surface", post(surface))
        .route("/api/rollback", post(rollback))
        .route("/api/format", post(format_prepare))
        .route("/api/device", get(device_status))
        .route("/api/device/retry", post(device_retry))
        // T36 校准 REST（uploads/jobs/artifacts/wizard）：登录会话与写操作 CSRF 由下面的
        // 全局 auth 中间件统一守，这里只注册路由。
        .merge(calibration::api::routes())
        // T46 系统页后端（info/logs/diagnostics/password/restart）。
        .merge(system::routes())
        // T55 M4 后端（channels 两阶段、plan upload/history）。
        .merge(channels::routes())
        // 新契约 §3.16：取值范围与预算（只读）。
        .merge(limits::routes())
        // 新契约：输出端点清单与低音分配。
        .merge(sinks::routes())
        .merge(bass::routes())
        .merge(plan_api::routes())
        // T92 只读路由矩阵（GET /api/routing）。
        .merge(routing::routes())
        // T57 MOTU 控制面（/api/motu 检测 + /api/motu/volume 两阶段）。
        .merge(motu::routes())
        // T71 音频通道 profile（§12：profile 两阶段 + 方案生成 + 声卡输入能力只读探测）。
        .merge(audio_profile::routes())
        // AES67 输入设置（持久化 + 重启应用）与 SAP 发现。
        .merge(aes67::routes())
        // T71 通道识别测试音代理（§12.2/§12.6：daemon 安全门 + rt-host test_tone 转发）。
        .merge(speaker_test::routes())
        // D-030 软件总音量（一个滑块 + 静音开关）：GET/PUT /api/volume。
        .merge(volume::routes())
        // T48 一键自动更新：status / check / apply / rollback。
        .merge(update::routes())
        // 非 /api 的 GET/HEAD 走内嵌静态资源 + SPA 回退；未知 /api/* 返回结构化 JSON 404。
        .fallback(webui::fallback)
        // 认证守卫包住全部路由（含 fallback）：只对 /api 生效，并给 /api 响应补版本/缓存头。
        .layer(axum::middleware::from_fn_with_state(
            Arc::clone(&state),
            auth::guard,
        ))
        .with_state(state)
}

/// 启动 HTTP 服务（阻塞直到 listener 关闭）。
///
/// 用 `into_make_service_with_connect_info` 让中间件拿到对端 IP：登录限速按来源（IP）隔离。
pub async fn serve(
    listener: tokio::net::TcpListener,
    state: Arc<DaemonState>,
) -> std::io::Result<()> {
    let app = router(state).into_make_service_with_connect_info::<std::net::SocketAddr>();
    axum::serve(listener, app).await
}

/// 把用户静音意图写进 `model.json`（T42）：**只**在用户入口（`/api/mute`、
/// `PUT /api/volume {muted}`）成功后调用。
///
/// 设备/保护引起的自动静音（`poll_device`）**不**走这里：那是引擎的“结果”，不是“用户意图”，
/// 混在一起会让设备恢复后自动解除保护。返回 `(persisted, persist_reason)`，不谎报已保存。
pub(crate) fn persist_desired_mute(state: &DaemonState, mute: bool) -> (bool, Value) {
    match state.model().set_desired_mute(mute) {
        Ok(Some(_)) => (true, Value::Null),
        Ok(None) => (
            false,
            serde_json::json!("model.json does not exist yet (a fresh install: the seed/write path owns it), so the mute intent was applied but not persisted"),
        ),
        Err(error) => (
            false,
            serde_json::json!(format!(
                "cannot write the mute intent to model.json: {error}"
            )),
        ),
    }
}

/// 设备健康结论（T47）：`/api/mute`、`PUT /api/volume {muted:false}`、`poll_device` 共用一份判据。
///
/// 两个来源都要看，缺一个就把“健康”说大了：
/// - **daemon 设备监督器**：只取它此刻的生命周期状态（`absent` = 设备不在总线上）。
///   刻意**不**把 `requires_mute`/`last_error` 当“此刻坏着”——它们是锁存语义，设备恢复后
///   不会自己清（见 `crate::device` 模块文档），拿锁存当判据会变成死结（T47 现场根因）。
/// - **rt-host 自报的 status**（真正打开设备的数据面）：只取**可自清**的字段
///   （`device_state`/`absent_since`/`fault`/`runtime_state`/`silent`，以及**真的读到**的
///   `device_rate` 与 `plan_rate`；见 [`rate_fault`] —— 速率未知/未配置不是硬件判据）。
///
/// `verdict() == None` 表示“没有任何来源可核对”，调用方不许当成健康。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeviceHealth {
    healthy: Option<bool>,
    faults: Vec<String>,
    monitor: device::MonitorHealth,
    rt_host: Value,
}

impl DeviceHealth {
    /// `Some(true)` = 有来源证明设备此刻在位且无故障；`Some(false)` = 明确不健康；
    /// `None` = 没有来源可核对（例如 process 目标且没接设备监督器）。
    pub fn verdict(&self) -> Option<bool> {
        self.healthy
    }

    /// 逐条不健康原因（为空 = 没有发现问题）。
    pub fn faults(&self) -> &[String] {
        &self.faults
    }

    /// 一行摘要（审计 `detail` 与错误消息用；不编数值）。
    pub fn summary(&self) -> String {
        match self.verdict() {
            Some(true) => match self.monitor.state() {
                Some(state) => format!("device supervisor state={state}, no device fault"),
                None => "rt-host reports the device present with no fault".to_string(),
            },
            Some(false) => self.faults.join("; "),
            None => "no device supervisor and no rt-host status to verify against".to_string(),
        }
    }

    /// `details.device`：监督器快照 + rt-host 的相关字段（只给真实值，缺的给 null + available=false）。
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "healthy": self.healthy,
            "faults": self.faults,
            "monitor": self.monitor.to_json(),
            "rt_host": self.rt_host,
        })
    }
}

/// 判定设备此刻是否健康（T47；**唯一**判据，三个调用点共用）。
///
/// 阻塞性：rt-host 目标是 socket 往返，调用方必须在 blocking 线程池里调（handler 已如此），
/// `poll_device`/`mute_restore` 本身就在后台线程里。
pub(crate) fn device_health(state: &DaemonState) -> DeviceHealth {
    let monitor = state.device().health();
    let link = state.host_link().status_snapshot();
    let rt_status = match &link {
        host_link::LinkSnapshot::Socket { status, .. } => Some(status.clone()),
        _ => None,
    };
    let mut faults: Vec<String> = Vec::new();
    if monitor.device_present() == Some(false) {
        faults.push(format!(
            "the daemon device supervisor reports the device absent (lifecycle state={:?})",
            monitor.state()
        ));
    }
    let mut rt_host = serde_json::json!({
        "available": rt_status.is_some(),
        "reason": match &link {
            host_link::LinkSnapshot::Unavailable { reason, .. } => Value::String(reason.clone()),
            host_link::LinkSnapshot::Process => Value::String(
                "the control target is the daemon in-process engine (KHAEN_RT_TARGET=process): there is no rt-host status to verify the device against"
                    .to_string(),
            ),
            host_link::LinkSnapshot::Socket { .. } => Value::Null,
        },
    });
    if let Some(status) = &rt_status {
        // 只放真实存在的字段；缺的给 null（不编）。
        rt_host = serde_json::json!({
            "available": true,
            "runtime_state": status.get("runtime_state").cloned().unwrap_or(Value::Null),
            "device_state": status.get("device_state").cloned().unwrap_or(Value::Null),
            "absent_since": status.get("absent_since").cloned().unwrap_or(Value::Null),
            "silent": status.get("silent").cloned().unwrap_or(Value::Null),
            "mute": status.get("mute").cloned().unwrap_or(Value::Null),
            "fault": status.get("fault").cloned().unwrap_or(Value::Null),
            "device": status.get("device").cloned().unwrap_or(Value::Null),
            // T72：速率判据的**输入**（null = 没有数据来源，不编数值）。现场排障时先看这三个
            // 字段就能分清“设备真的跑错速率”和“这台机根本没配速率断言”。
            "plan_rate": rate_hz(status, "plan_rate"),
            "device_rate": rate_hz(status, "device_rate"),
            // 嵌套 /device 是**可选的**速率监督器：只有 daemon 侧也已接线时它的
            // rate_asserted 才算数据来源；未接线给 null（恒 false 不是硬件判据）。
            "rate_asserted": rate_asserted(status, monitor.wired()),
            "rate_supervisor_wired": monitor.wired(),
        });
        if status.get("device_state").and_then(Value::as_str) == Some("absent") {
            faults.push(
                "rt-host reports device_state=absent: the output device is not on the bus"
                    .to_string(),
            );
        } else if !status.get("absent_since").unwrap_or(&Value::Null).is_null() {
            faults.push(format!(
                "rt-host reports absent_since={} (the device disappeared and has not been reopened yet)",
                status
                    .get("absent_since")
                    .cloned()
                    .unwrap_or(Value::Null)
            ));
        }
        if !status.get("fault").unwrap_or(&Value::Null).is_null() {
            faults.push(format!(
                "the engine has a latched safety fault (status.fault={})",
                status.get("fault").cloned().unwrap_or(Value::Null)
            ));
        }
        if status.get("runtime_state").and_then(Value::as_str) == Some("faulted") {
            faults.push(
                "the engine is fail-closed after a fault (runtime_state=faulted)".to_string(),
            );
        }
        if status.get("silent").and_then(Value::as_bool) == Some(true)
            && status.get("mute").and_then(Value::as_bool) != Some(true)
        {
            faults.push(
                "the output is silent for a protection/device reason while the user mute flag is off (silent=true, mute=false)"
                    .to_string(),
            );
        }
        if let Some(fault) = rate_fault(status, monitor.wired()) {
            faults.push(fault);
        }
    }
    let healthy = if !faults.is_empty() {
        Some(false)
    } else if monitor.device_present() == Some(true) || rt_status.is_some() {
        Some(true)
    } else {
        None
    };
    DeviceHealth {
        healthy,
        faults,
        monitor,
        rt_host,
    }
}

// ---------------------------------------------------------------------------
// 速率判据（T72，2026-12-13 现场缺陷）
//
// 现场（N150，0.2.24）：rt-host 控制面报 device_state=present、output_started=true、
// plan_rate=48000、**device_rate=null、rate_asserted=false** —— 这台机器的速率监督器
// 根本没接线（rt-host 只在 KHAEN_RATE_READ/KHAEN_RATE_ASSERT 都配置时才装监督器，
// 否则用 NoDeviceDriver：state 恒 absent、device_rate 恒 null、rate_asserted 恒 false，
// 见 crates/host/src/runtime.rs 与 crates/rt-host/src/main.rs）。旧判据只看
// `rate_asserted == Some(false)` 就 push 一条“the device rate does not match the plan yet”，
// 于是 healthy=false，用户在网页点“解除静音”永远得到 409 E_MUTE_BLOCKED_BY_DEVICE ——
// **一条凭空的假故障**（用户诉求：这台设备没配速率断言，凭什么拦我解除静音）。
//
// 新判据（三条，全部可单测）：
// 1. 只有**真的读到** device_rate 且与 plan_rate 不一致，才叫“速率不匹配”，文案点名两个数值；
// 2. device_rate=null（没配速率断言/老设备/监督器未接线/还没读到）**不是硬件判据**：
//    不产生 fault、不阻塞解除静音 —— 与 mute_restore 的“未配置的 supervisor 不是硬件判据”
//    同一条纪律（见 crates/daemon/src/mute_restore.rs 的 an_unconfigured_rate_supervisor_*）；
// 3. 嵌套 `/device/rate_asserted` 属于**可选的**速率监督器，只有 daemon 侧监督器确实接线
//    （`MonitorHealth::wired`，由同一组 KHAEN_* 配置决定）时才读它；未接线时它恒 false，
//    忽略。即便接线，它也只是“断言进行中/未开始”的描述，**不等于**速率不匹配：能说
//    “不匹配”的只有真实数值比较，所以它只进故障文案的补充说明，从不单独触发 fault。
//
// 为什么安全（fail-closed 没放松）：
// - `device_state=absent`/`absent_since`/`fault`/`runtime_state=faulted`/`silent && !mute`
//   这五条判据一条没动，真故障照旧 409（见 tests/device_health.rs 的回归用例）；
// - 真不匹配（device_rate=44100 vs plan=48000）照样故障并点名数值，用户看得到真实原因。
// ---------------------------------------------------------------------------

/// 从 rt-host status 里取一个速率（Hz）：顶层优先，其次嵌套 `/device/<key>`。
///
/// 只认**正整数**：null/字符串/0 都是“没有数据来源”（不编数值，也不拿 0 当速率）。
fn rate_hz(status: &Value, key: &str) -> Option<u64> {
    let nested = format!("/device/{key}");
    [status.get(key), status.pointer(&nested)]
        .into_iter()
        .flatten()
        .find_map(Value::as_u64)
        .filter(|hz| *hz > 0)
}

/// rt-host 自报的“速率已断言”标志；**只有速率监督器确实接线时才算数据来源**。
///
/// 没接线时返回 `None`（而不是把恒 false 当成结论）；接线时有就取嵌套 `/device/rate_asserted`
/// （监督器本体），否则退回顶层镜像字段。
fn rate_asserted(status: &Value, rate_supervisor_wired: bool) -> Option<bool> {
    if !rate_supervisor_wired {
        return None;
    }
    status
        .pointer("/device/rate_asserted")
        .and_then(Value::as_bool)
        .or_else(|| status.get("rate_asserted").and_then(Value::as_bool))
}

/// 速率故障判据（T72）：`Some(文案)` = **真的**速率不匹配；`None` = 没有可判定的速率故障。
///
/// 三条规则见上面的分隔注释。要点：**未知 ≠ 不匹配** —— 没有 device_rate 时一律 `None`，
/// 不拿 `rate_asserted=false` 顶替“速率不匹配”的结论。
fn rate_fault(status: &Value, rate_supervisor_wired: bool) -> Option<String> {
    let plan_rate = rate_hz(status, "plan_rate");
    let device_rate = rate_hz(status, "device_rate");
    let (Some(plan_rate), Some(device_rate)) = (plan_rate, device_rate) else {
        // 速率未知：没配速率断言/老设备/监督器未接线/rt-host 还没来得及读。
        // 这不是硬件判据，不产生 fault，也不阻塞解除静音。
        return None;
    };
    if device_rate == plan_rate {
        // 读到的速率与方案一致：断言可能还在进行（rate_asserted=false 是“进行中”，
        // 不是“不匹配”）—— 这一点单独由单测锁住。
        return None;
    }
    let asserted = match rate_asserted(status, rate_supervisor_wired) {
        Some(asserted) => format!(" (rate_asserted={asserted})"),
        None => String::new(),
    };
    Some(format!(
        "rt-host read the device rate as {device_rate} Hz but the plan requires {plan_rate} Hz{asserted}: the device really runs at a different rate (device_rate={device_rate} differs from plan_rate={plan_rate})"
    ))
}

/// 回执 → 审计结论码：引擎没变（`idempotent`）与真的变了分开。
fn mute_outcome_category(body: &Value) -> &'static str {
    if body
        .get("idempotent")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        "idempotent"
    } else {
        "applied"
    }
}

/// 一次用户入口的 mute 下发结果（回执 + 落盘 + 解锁说明）。
pub(crate) struct UserMuteOutcome {
    /// rt-host 的真实回执（原样，不重造）。
    pub receipt: Value,
    /// 用户意图是否写进 `model.json`。
    pub persisted: bool,
    /// 没写成时的真实原因（写成时为 null）。
    pub persist_reason: Value,
    /// 解除静音前清掉的陈旧锁存说明（没有就是 `None`）。
    pub latch_note: Option<String>,
}

/// 用户显式解除静音前的设备健康门 + 陈旧锁存清理（T47；`/api/mute` 与 `PUT /api/volume` 共用）。
///
/// - `Ok(Some(line))`：清掉了一个陈旧的安全锁存（设备健康，继续下发 unmute）；
/// - `Ok(None)`：没有锁存要清；
/// - `Err(response)`：设备不健康（或无法核对且确实锁着），**一个 mute 请求都不发**，
///   返回 `409 E_MUTE_BLOCKED_BY_DEVICE` + `details.device`/`details.fault`。
pub(crate) fn unlock_for_unmute(
    state: &DaemonState,
    source: &'static str,
) -> Result<Option<String>, (StatusCode, Json<Value>)> {
    let health = device_health(state);
    let latched = state.device().requires_mute();
    match health.verdict() {
        Some(true) => {
            let cleared = state.device().clear_fault();
            let still = state.device().requires_mute();
            if cleared && !still {
                let line = format!(
                    "cleared the stale device-supervisor safety latch before unmuting (the device is healthy now: {})",
                    health.summary()
                );
                state.mute_audit().record(mute_audit::MuteAuditEvent::new(
                    source,
                    Some(false),
                    None,
                    "latch_cleared",
                    Some(line.clone()),
                ));
                Ok(Some(line))
            } else if still {
                Err(unmute_blocked(
                    state,
                    source,
                    &health,
                    "the device supervisor still requires mute after clearing its fault latch: the safety state is not a stale latch, so the unmute is refused",
                ))
            } else {
                Ok(None)
            }
        }
        Some(false) => Err(unmute_blocked(
            state,
            source,
            &health,
            "the output device is not healthy right now, so unmuting would be a lie (fail-closed)",
        )),
        None => {
            if latched {
                Err(unmute_blocked(
                    state,
                    source,
                    &health,
                    "cannot verify the device health (no device supervisor verdict and no rt-host status) while a safety latch is set: refusing to unmute because that latch could not be cleared",
                ))
            } else {
                Ok(None)
            }
        }
    }
}

/// 解除静音被设备状态拒绝时的结构化响应（`409 E_MUTE_BLOCKED_BY_DEVICE`）。
///
/// 语义：**没有下发任何 mute 请求**，`desired_mute` 也不写（用户意图没有被"记录成已生效"）。
fn unmute_blocked(
    state: &DaemonState,
    source: &'static str,
    health: &DeviceHealth,
    reason: &str,
) -> (StatusCode, Json<Value>) {
    let summary = health.summary();
    let message = format!(
        "{reason}: {summary}. No mute request was sent and the persisted mute intent was not written; retry the unmute after the device recovers"
    );
    state.mute_audit().record(mute_audit::MuteAuditEvent::new(
        source,
        Some(false),
        None,
        "blocked",
        Some(message.clone()),
    ));
    (
        StatusCode::CONFLICT,
        Json(serde_json::json!({
            "ok": false,
            "error": {
                "code": "E_MUTE_BLOCKED_BY_DEVICE",
                "message": message,
                "details": {
                    "device": health.to_json(),
                    "fault": health.faults(),
                    "retry": "retry the unmute after the device recovers (GET /api/device for the live device snapshot)",
                },
            },
        })),
    )
}

/// 用户入口下发一次 `mute` op（`/api/mute`、`PUT /api/volume {muted}` 共用）。
///
/// 顺序固定：解除静音先过设备健康门（T47）→ 下发 → 成功后落盘用户意图 → 记审计（成功/幂等/失败
/// 都要记，source 是真实调用点）。阻塞：控制通道往返，调用方必须在 blocking 线程池里调。
pub(crate) fn send_user_mute(
    state: &DaemonState,
    mute: bool,
    source: &'static str,
) -> Result<UserMuteOutcome, (StatusCode, Json<Value>)> {
    // 加静音永远安全，不需要健康门；解除静音要先能证明设备健康，并在健康时清掉陈旧锁存。
    let latch_note = if mute {
        None
    } else {
        unlock_for_unmute(state, source)?
    };
    match state
        .host_link()
        .call(serde_json::json!({ "op": "mute", "mute": mute }))
    {
        Ok(WireReply::Success(body)) => {
            let observed = body.get("mute").and_then(Value::as_bool);
            let idempotent = body
                .get("idempotent")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            // 用户入口成功（含幂等成功）才落盘用户意图：这是"用户要什么"，不是引擎的"结果"。
            let (persisted, persist_reason) = persist_desired_mute(state, mute);
            let outcome = mute_outcome_category(&body);
            state
                .mute_audit()
                .record(mute_audit::MuteAuditEvent::new(
                    source,
                    Some(mute),
                    observed,
                    outcome,
                    Some(format!(
                        "user mute op accepted (idempotent={idempotent}, persisted={persisted}, latch_cleared={})",
                        latch_note.is_some()
                    )),
                ));
            Ok(UserMuteOutcome {
                receipt: body,
                persisted,
                persist_reason,
                latch_note,
            })
        }
        Ok(WireReply::Failure {
            code,
            message,
            body,
        }) => {
            state.mute_audit().record(mute_audit::MuteAuditEvent::new(
                source,
                Some(mute),
                None,
                "failed",
                Some(format!("{code}: {message}")),
            ));
            Err((http_status(&code), Json(body)))
        }
        Err(error) => {
            state.mute_audit().record(mute_audit::MuteAuditEvent::new(
                source,
                Some(mute),
                None,
                "failed",
                Some(format!("{} ({})", error.message, error.code)),
            ));
            Err(link_error_response(error))
        }
    }
}

/// process 目标响应标记：显式声明"作用于 daemon 进程内引擎"，不冒充 rt-host 数据面。
fn process_marker(mut body: Value) -> Value {
    if let Some(object) = body.as_object_mut() {
        object.insert(
            "target".to_string(),
            Value::String(Target::Process.as_str().to_string()),
        );
    }
    body
}

/// 控制通道链路错误 → 503 + 稳定码（诚实降级：不作用于进程内引擎、不返回假成功）。
fn link_error_response(error: LinkError) -> (StatusCode, Json<Value>) {
    (StatusCode::SERVICE_UNAVAILABLE, Json(error.to_json()))
}

/// 转发一条契约 B 请求给 rt-host：成功/服务端业务错误都原样返回，链路失败回 503。
///
/// socket 往返是阻塞 IO（含至多一次重试），放到 tokio 的 blocking 线程池，不卡 axum reactor。
async fn forward(state: &Arc<DaemonState>, request: Value) -> (StatusCode, Json<Value>) {
    let link = Arc::clone(state.host_link());
    match tokio::task::spawn_blocking(move || link.call(request)).await {
        Ok(Ok(WireReply::Success(body))) => (StatusCode::OK, Json(body)),
        Ok(Ok(WireReply::Failure { code, body, .. })) => (http_status(&code), Json(body)),
        Ok(Err(error)) => link_error_response(error),
        Err(join_error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "ok": false,
                "error": "internal_error",
                "message": format!("control forwarding task failed: {join_error}"),
            })),
        ),
    }
}

/// `/api/device` 快照：rt-host 目标且 socket status 带 `device` 字段时优先用它（数据面权威），
/// 否则退回 daemon 设备监督器并标明来源（不把两种来源混成一个数）。
fn device_snapshot(monitor: Value, link: &host_link::LinkSnapshot) -> Value {
    match link {
        host_link::LinkSnapshot::Socket { status, .. } => {
            if let Some(device) = status.get("device").filter(|value| value.is_object()) {
                return serde_json::json!({
                    "wired": true,
                    "source": "rt-host",
                    "state": device.get("state").cloned().unwrap_or(Value::Null),
                    "plan_rate": device.get("plan_rate").cloned().unwrap_or(Value::Null),
                    "device_rate": device.get("device_rate").cloned().unwrap_or(Value::Null),
                    "rate_asserted": device.get("rate_asserted").cloned().unwrap_or(Value::Null),
                    "attempts": device.get("attempts").cloned().unwrap_or(Value::Null),
                    "since_ms": device.get("since_ms").cloned().unwrap_or(Value::Null),
                    "last_error": device.get("last_error").cloned().unwrap_or(Value::Null),
                    "device_state": status.get("device_state").cloned().unwrap_or(Value::Null),
                    "absent_since": status.get("absent_since").cloned().unwrap_or(Value::Null),
                    "reopen_attempts": status.get("reopen_attempts").cloned().unwrap_or(Value::Null),
                    "last_device_error": status.get("last_device_error").cloned().unwrap_or(Value::Null),
                    "daemon_monitor": monitor,
                });
            }
            monitor_with_source(monitor, "daemon-monitor", None)
        }
        host_link::LinkSnapshot::Unavailable { reason, .. } => {
            monitor_with_source(monitor, "daemon-monitor", Some(reason))
        }
        host_link::LinkSnapshot::Process => monitor_with_source(monitor, "daemon-monitor", None),
    }
}

/// 退回 daemon 监督器时的响应：加来源标记；rt-host 不可用时带上真实原因（不编码成正常）。
fn monitor_with_source(monitor: Value, source: &str, unavailable: Option<&String>) -> Value {
    let mut snapshot = monitor;
    if let Some(object) = snapshot.as_object_mut() {
        object.insert("source".to_string(), Value::String(source.to_string()));
        // 合同 §3：设备状态拿不到时 state 必须是 null（缺失键不算"null"），reason 说明原因。
        if !object.contains_key("state") {
            object.insert("state".to_string(), Value::Null);
        }
        if let Some(reason) = unavailable {
            object.insert(
                "rt_host_unavailable".to_string(),
                Value::String(reason.clone()),
            );
        }
    }
    snapshot
}

async fn format_prepare(
    State(state): State<Arc<DaemonState>>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    let object = match payload.as_object() {
        Some(object) => object,
        None => return bad_request("request body must be a json object"),
    };
    // T476：format 只是控制面执行器格式草稿；与合并 apply/rollback 共用 FLOW_LOCK，
    // 避免在合并 prepare→commit 窗口里被别的草稿覆盖/消费（Process 与 rt-host 分支都一样）。
    let _flow = crate::calibration::merged_rollback::lock_flow().await;
    if state.host_link().target() == Target::Process {
        return match state.control().prepare_format_json(object) {
            Ok(body) => (StatusCode::OK, Json(process_marker(body))),
            Err(err) => error_response(err),
        };
    }
    let mut request = serde_json::json!({ "op": "format" });
    let request_object = request.as_object_mut().expect("json object");
    for (key, value) in object {
        request_object.insert(key.clone(), value.clone());
    }
    forward(&state, request).await
}

/// M2 聚合状态：PLAN §4.4 的 `khaen-status/v1`（页面唯一数据源）。
///
/// 主路径是 socket status（rt-host 自报的 age/state/plan/format/device/counters，见 `host_link`）；
/// socket 不可用时退回状态文件（mode=file），文件也没有则 mode=none；只降级、任何情况下都返回 200
/// + null + reasons（见 `status` 模块，绝不 500、绝不编数值）。
async fn status(State(state): State<Arc<DaemonState>>) -> impl IntoResponse {
    // socket status 往返可能阻塞（一个往返超时），放到 blocking 线程池；聚合本身仍是同步纯函数。
    let worker = Arc::clone(&state);
    let body = match tokio::task::spawn_blocking(move || {
        status::aggregate(&worker, std::time::SystemTime::now())
    })
    .await
    {
        Ok(body) => body,
        // 聚合任务 panic 也不能变成 500：/api/status 的契约是永远 200 + 结构化降级。
        Err(join_error) => status::internal_failure_body(&state, &join_error.to_string()),
    };
    (StatusCode::OK, Json(body))
}

async fn device_status(State(state): State<Arc<DaemonState>>) -> impl IntoResponse {
    let monitor = state.device_json();
    if state.host_link().target() == Target::Process {
        // process 目标：设备快照来自 daemon 监督器，同样显式标 target（不冒充 rt-host）。
        let mut snapshot = device_snapshot(monitor, &host_link::LinkSnapshot::Process);
        if let Some(object) = snapshot.as_object_mut() {
            object.insert(
                "target".to_string(),
                Value::String(Target::Process.as_str().to_string()),
            );
        }
        return (StatusCode::OK, Json(snapshot));
    }
    let worker = Arc::clone(&state);
    let snapshot = tokio::task::spawn_blocking(move || worker.host_link().status_snapshot())
        .await
        .unwrap_or_else(|join_error| host_link::LinkSnapshot::Unavailable {
            socket: state.host_link().config().socket.clone(),
            reason: format!("rt-host status task failed: {join_error}"),
        });
    (StatusCode::OK, Json(device_snapshot(monitor, &snapshot)))
}

async fn device_retry(State(state): State<Arc<DaemonState>>) -> impl IntoResponse {
    (StatusCode::OK, Json(state.device().request_retry()))
}

async fn mute(
    State(state): State<Arc<DaemonState>>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    // docs/API.md §4：字段名 mute；旧名 muted 作为别名接受（两者都给且冲突时 400）。
    let mute = match (payload.get("mute"), payload.get("muted")) {
        (Some(Value::Bool(mute)), None) | (None, Some(Value::Bool(mute))) => *mute,
        (Some(Value::Bool(mute)), Some(Value::Bool(muted))) if mute == muted => *mute,
        (Some(_), _) | (_, Some(_)) => {
            return bad_request("fields mute/muted must be booleans and must not disagree")
        }
        (None, None) => return bad_request("missing field: mute"),
    };
    // T473：静音意图写入 model.json（不涨 version）；与校准 apply/rollback 共用流程锁，
    // 避免与合并的 model 读-改-写互相覆盖。加锁在参数校验之后、任何下发/落盘之前。
    let _flow = crate::calibration::merged_rollback::lock_flow().await;
    if state.host_link().target() == Target::Process {
        // T47：解除静音前先过设备健康门（进程内引擎也有设备监督器；不健康就不下发，
        // 也不写用户意图）。加静音永远安全，不需要这道门。
        let mut latch_note = Value::Null;
        if !mute {
            match unlock_for_unmute(&state, "user:/api/mute") {
                Ok(note) => latch_note = note.map(Value::String).unwrap_or(Value::Null),
                Err(response) => return response,
            }
        }
        // 输出 mute 只是应用软件静音：不在这里碰 MOTU/CueMix（那是独立控制模块的事）。
        let mut control_body = process_marker(state.control().mute_json(mute));
        // T42：用户入口的成功下发才记“期望静音状态”（设备保护静音不写这里）。
        let (persisted, persist_reason) = persist_desired_mute(&state, mute);
        // T47：审计（引擎没变也要记：回执里的 idempotent 说明是幂等，不是没执行）。
        let observed = control_body.get("mute").and_then(Value::as_bool);
        let outcome = mute_outcome_category(&control_body);
        state.mute_audit().record(mute_audit::MuteAuditEvent::new(
            "user:/api/mute",
            Some(mute),
            observed,
            outcome,
            Some(format!(
                "in-process engine mute op (persisted={persisted}, latch_cleared={})",
                !latch_note.is_null()
            )),
        ));
        if let Some(object) = control_body.as_object_mut() {
            object.insert("muted".to_string(), Value::Bool(mute));
            object.insert("persisted".to_string(), Value::Bool(persisted));
            object.insert("persist_reason".to_string(), persist_reason);
            object.insert("latch_cleared".to_string(), latch_note);
        }
        return (StatusCode::OK, Json(control_body));
    }
    // rt-host 目标的健康判据要读控制 socket（阻塞）：整个“健康门 + 下发 + 落盘”都丢到 blocking 池。
    let worker = Arc::clone(&state);
    match tokio::task::spawn_blocking(move || rt_host_mute(&worker, mute)).await {
        Ok(response) => response,
        Err(join_error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "ok": false,
                "error": "internal_error",
                "message": format!("mute task failed: {join_error}"),
            })),
        ),
    }
}

/// rt-host 目标的 `POST /api/mute`（阻塞；只在 blocking 线程池里调）。
fn rt_host_mute(state: &DaemonState, mute: bool) -> (StatusCode, Json<Value>) {
    let outcome = match send_user_mute(state, mute, "user:/api/mute") {
        Ok(outcome) => outcome,
        Err(response) => return response,
    };
    let UserMuteOutcome {
        mut receipt,
        persisted,
        persist_reason,
        latch_note,
        ..
    } = outcome;
    // 合同 §4：回执同时回传 mute（真实回读）与 muted 别名。
    let echo = receipt["mute"].clone();
    if let Some(object) = receipt.as_object_mut() {
        object.insert("muted".to_string(), echo);
        object.insert("persisted".to_string(), Value::Bool(persisted));
        object.insert("persist_reason".to_string(), persist_reason);
        // T47（加法字段）：这次解除静音顺带清掉的陈旧安全锁存（null = 没清）。
        object.insert(
            "latch_cleared".to_string(),
            latch_note.map(Value::String).unwrap_or(Value::Null),
        );
    }
    (StatusCode::OK, Json(receipt))
}

async fn prepare(
    State(state): State<Arc<DaemonState>>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    let (plan_path, plan_sha256) = match (payload.get("plan_path"), payload.get("plan_sha256")) {
        (Some(Value::String(path)), Some(Value::String(sha))) => (path.clone(), sha.clone()),
        _ => return bad_request("fields plan_path and plan_sha256 must be strings"),
    };
    // T476：/api/prepare、/api/commit、/api/abort、/api/surface、/api/format、/api/rollback
    // 都是直接读写控制面草稿的两阶段入口；与合并 apply/rollback 共用 FLOW_LOCK，
    // 否则它们能在合并持有草稿的窗口内完成（或消费掉合并的 engine_token）。
    let _flow = crate::calibration::merged_rollback::lock_flow().await;
    if state.host_link().target() == Target::Process {
        // prepare 会读文件、解码、编译图：非实时路径。这里串行化控制面（音频线程不碰这把锁）。
        let result = state.control().prepare_json(&plan_path, &plan_sha256);
        return match result {
            Ok(body) => {
                // T55：旁路记录方案 routing 段（best-effort，失败不影响 prepare 响应）。
                record_prepared_plan(&state, plan_path.clone()).await;
                (StatusCode::OK, Json(process_marker(body)))
            }
            Err(err) => error_response(err),
        };
    }
    if let Err(reason) = crate::plan_abi::ensure_plan_abi_supported(&state, &plan_path) {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "ok": false,
                "error": crate::plan_abi::PLAN_ABI_UNSUPPORTED,
                "message": reason,
            })),
        );
    }
    let reply = forward(
        &state,
        serde_json::json!({
            "op": "prepare",
            "plan_path": plan_path.clone(),
            "plan_sha256": plan_sha256,
        }),
    )
    .await;
    if reply.0.is_success() {
        record_prepared_plan(&state, plan_path).await;
    }
    reply
}

async fn commit(
    State(state): State<Arc<DaemonState>>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    let engine_token = match payload.get("engine_token") {
        Some(Value::String(token)) => token.clone(),
        _ => return bad_request("field engine_token must be a string"),
    };
    // T476：commit 直接提交控制面草稿；等 FLOW_LOCK，不抢合并流程的草稿/token。
    let _flow = crate::calibration::merged_rollback::lock_flow().await;
    if state.host_link().target() == Target::Process {
        let result = state.control().commit_json(&engine_token);
        return match result {
            Ok(body) => {
                record_commit(&state, &body);
                (StatusCode::OK, Json(process_marker(body)))
            }
            Err(err) => error_response(err),
        };
    }
    let reply = forward(
        &state,
        serde_json::json!({ "op": "commit", "engine_token": engine_token }),
    )
    .await;
    if reply.0.is_success() {
        // rt-host 的 commit 响应同样带 version/graph_id/applied_block，按真实回执记录。
        record_commit(&state, &reply.1 .0);
    }
    reply
}

async fn abort(
    State(state): State<Arc<DaemonState>>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    let engine_token = match payload.get("engine_token") {
        Some(Value::String(token)) => token.clone(),
        _ => return bad_request("field engine_token must be a string"),
    };
    // T476：abort 会消费控制面草稿；等 FLOW_LOCK，避免在合并窗口里中止合并的草稿。
    let _flow = crate::calibration::merged_rollback::lock_flow().await;
    if state.host_link().target() == Target::Process {
        return match state.control().abort_json(&engine_token) {
            Ok(body) => (StatusCode::OK, Json(process_marker(body))),
            Err(err) => error_response(err),
        };
    }
    forward(
        &state,
        serde_json::json!({ "op": "abort", "engine_token": engine_token }),
    )
    .await
}

/// 语义界面第一阶段（volume/routing/layout）：只准备补丁草稿，commit 仍走 /api/commit。
async fn surface(
    State(state): State<Arc<DaemonState>>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    let surface = match payload.get("surface") {
        Some(Value::String(surface)) => surface.clone(),
        Some(_) => return bad_request("field surface must be a string"),
        None => return bad_request("missing field: surface"),
    };
    let data = payload
        .get("data")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    // T476：surface 也是控制面草稿（volume/mode/format 等）；等 FLOW_LOCK 再写。
    let _flow = crate::calibration::merged_rollback::lock_flow().await;
    if state.host_link().target() == Target::Process {
        return match state.control().prepare_surface_json(&surface, &data) {
            Ok(body) => (StatusCode::OK, Json(process_marker(body))),
            Err(err) => error_response(err),
        };
    }
    forward(
        &state,
        serde_json::json!({ "op": "surface", "surface": surface, "data": data }),
    )
    .await
}

/// 回滚第一阶段：把历史里的旧版本准备成草稿（版本号递增），commit 仍走 /api/commit。
async fn rollback(
    State(state): State<Arc<DaemonState>>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    let target = match payload.get("target") {
        Some(Value::Number(number)) => match number.as_u64() {
            Some(version) => Some(version),
            None => return bad_request("field target must be a non-negative integer version"),
        },
        Some(Value::Null) | None => None,
        Some(_) => return bad_request("field target must be a non-negative integer version"),
    };
    // T476：旧版回滚只准备草稿（commit 另走 /api/commit）；与合并流程共用 FLOW_LOCK。
    let _flow = crate::calibration::merged_rollback::lock_flow().await;
    if state.host_link().target() == Target::Process {
        return match state.control().rollback_json(target) {
            Ok(body) => (StatusCode::OK, Json(process_marker(body))),
            Err(err) => error_response(err),
        };
    }
    let mut request = serde_json::json!({ "op": "rollback" });
    if let Some(version) = target {
        request["target"] = serde_json::json!(version);
    }
    forward(&state, request).await
}

async fn coeff(State(state): State<Arc<DaemonState>>) -> impl IntoResponse {
    if state.host_link().target() == Target::Process {
        return (
            StatusCode::OK,
            Json(process_marker(state.control().coeff_json())),
        );
    }
    forward(&state, serde_json::json!({ "op": "coeff" })).await
}

/// 只读试运行：读方案文件 → 解码 → 准入 → 图编译，不产生草稿、不改变正在跑的图。
async fn inspect(
    State(state): State<Arc<DaemonState>>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    let plan_path = match payload.get("plan_path") {
        Some(Value::String(path)) => path.clone(),
        Some(_) => return bad_request("field plan_path must be a string"),
        None => return bad_request("missing field: plan_path"),
    };
    let plan_sha256 = match payload.get("plan_sha256") {
        Some(Value::String(sha)) => Some(sha.clone()),
        Some(_) => return bad_request("field plan_sha256 must be a string"),
        None => None,
    };
    if state.host_link().target() == Target::Process {
        return match state
            .control()
            .inspect_json(&plan_path, plan_sha256.as_deref())
        {
            Ok(body) => (
                StatusCode::OK,
                Json(inspect_contract_aliases(process_marker(body))),
            ),
            Err(err) => error_response(err),
        };
    }
    let mut request = serde_json::json!({ "op": "inspect", "plan_path": plan_path });
    if let Some(sha256) = plan_sha256 {
        request["plan_sha256"] = Value::String(sha256);
    }
    let (status, Json(body)) = forward(&state, request).await;
    if status.is_success() {
        (status, Json(inspect_contract_aliases(body)))
    } else {
        (status, Json(body))
    }
}

/// docs/API.md 第 3 节的 inspect 回执要点（decoded/admission/graph_id/budget）：
/// 控制面原始回执已含 ok/graph_id/admission（budget 在 admission.budget 内）与 plan 摘要。
/// 这里只做加法别名（不改任何原字段）：decoded = {staged,sha256,plan}，budget = admission.budget。
fn inspect_contract_aliases(mut body: Value) -> Value {
    if let Some(object) = body.as_object_mut() {
        if !object.contains_key("decoded") {
            let decoded = serde_json::json!({
                "staged": object.get("staged").cloned().unwrap_or(Value::Bool(false)),
                "sha256": object.get("sha256").cloned().unwrap_or(Value::Null),
                "plan": object.get("plan").cloned().unwrap_or(Value::Null),
            });
            object.insert("decoded".to_string(), decoded);
        }
        if !object.contains_key("budget") {
            let budget = object
                .get("admission")
                .and_then(|admission| admission.get("budget"))
                .cloned()
                .unwrap_or(Value::Null);
            object.insert("budget".to_string(), budget);
        }
    }
    body
}

/// prepare 成功后旁路记录方案元数据（T55：/api/channels 需要当前已生效方案的 routing 段）。
///
/// best-effort：读文件/解码失败不影响 prepare 的响应（prepare 已由控制面完成真实校验）；
/// 记录不到时 /api/channels 如实给 null + 原因。读盘与解码放 blocking 线程池，不堵 reactor。
async fn record_prepared_plan(state: &Arc<DaemonState>, plan_path: String) {
    let plans = state.plans().clone();
    let path = std::path::PathBuf::from(plan_path);
    let now = crate::status::rfc3339_utc(std::time::SystemTime::now());
    let _ = tokio::task::spawn_blocking(move || plans.remember_local_plan(&path, &now)).await;
}

/// commit 成功后记录已生效历史（T55：/api/plan/history 的真实来源）。
///
/// 只记录真正的方案提交（响应带 graph_id）；format / mode 草稿的 commit 不是方案版本，跳过。
/// T61：方案重新生效也意味着运行中的图又有已知 routing —— 清除 channels 镜像里的
/// routing 失效标记（此前 channels_commit 丢图后 /api/channels 如实报 mapping=null）。
fn record_commit(state: &DaemonState, response: &Value) {
    let now = crate::status::rfc3339_utc(std::time::SystemTime::now());
    state.plans().record_commit(response, "commit", &now);
    state.channels_mirror().note_plan_commit(response);
    // T318x：任何一次**成功的方案 commit**都是“最后一次成功下发的方案”，不管它是哪条路径来的
    // （模型写路径走 apply_candidate，原始方案上传走 /api/prepare + /api/commit 这两个转发口）。
    // 看门狗用它当比较基准：引擎重启后推回这份方案，而不是把用户刚上传的方案改回 model 的旧图。
    if let Some(graph_id) = response.get("graph_id").and_then(Value::as_str) {
        state.record_applied_plan(graph_id);
    }
}

/// 控制面错误码 → HTTP 状态码（映射表见模块文档）。
pub(crate) fn http_status(code: &str) -> StatusCode {
    match code {
        error::BAD_REQUEST => StatusCode::BAD_REQUEST,
        error::UNKNOWN_OP => StatusCode::NOT_FOUND,
        error::UNSUPPORTED => StatusCode::NOT_IMPLEMENTED,
        error::ADMISSION_REJECTED
        | error::ENGINE_TOKEN_INVALID
        | error::NO_BASE_PLAN
        | error::NO_HISTORY => StatusCode::CONFLICT,
        host_link::HOST_LINK_UNAVAILABLE => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn error_response(err: ControlError) -> (StatusCode, Json<Value>) {
    (http_status(err.code), Json(err.to_json()))
}

fn bad_request(message: impl Into<String>) -> (StatusCode, Json<Value>) {
    error_response(ControlError::new(error::BAD_REQUEST, message))
}

#[cfg(test)]
mod rate_criteria_tests {
    //! T72 速率判据的纯函数单测：把“**未知/未配置 ≠ 不匹配**”钉死。
    //!
    //! 不碰设备、不碰 socket，也不构造 `DaemonState`：判据本身是 `&Value` 上的纯函数，
    //! 这样现场那条假故障（device_rate=null + rate_asserted=false → 一条“速率不匹配”）在这里
    //! 一眼可复现、可回归。端到端（409/200）的用例在 `tests/device_health.rs`。

    use super::{rate_asserted, rate_fault, rate_hz};
    use serde_json::{json, Value};

    /// 现场那一份 status 的关键子集（N150 实测：设备在、输出已起、速率监督器**未接线**）。
    fn unconfigured_rate_status() -> Value {
        json!({
            "runtime_state": "running",
            "device_state": "present",
            "output_started": true,
            "absent_since": null,
            "silent": false,
            "mute": false,
            "fault": null,
            "plan_rate": 48_000,
            "device_rate": null,
            "rate_asserted": false,
            "device": {
                "state": "absent",
                "plan_rate": 48_000,
                "device_rate": null,
                "rate_asserted": false,
                "last_error": null,
                "attempts": 0,
                "since_ms": 0,
            },
        })
    }

    #[test]
    fn rate_hz_never_invents_a_number() {
        // null = 没有数据来源（不是 0，也不是沿用旧值）。
        assert_eq!(
            rate_hz(&json!({ "device_rate": null }), "device_rate"),
            None
        );
        assert_eq!(rate_hz(&json!({}), "device_rate"), None);
        assert_eq!(
            rate_hz(&json!({ "device_rate": "48000" }), "device_rate"),
            None,
            "a string is not a rate"
        );
        assert_eq!(
            rate_hz(&json!({ "device_rate": 0 }), "device_rate"),
            None,
            "0 Hz is not a device rate"
        );
        assert_eq!(
            rate_hz(&json!({ "device_rate": 44_100 }), "device_rate"),
            Some(44_100)
        );
        // 顶层缺失/null 时退回嵌套 /device（rt-host 控制面同时给两处）。
        assert_eq!(
            rate_hz(
                &json!({ "device_rate": null, "device": { "device_rate": 48_000 } }),
                "device_rate"
            ),
            Some(48_000)
        );
        // 顶层有值优先（嵌套是镜像，避免两份都像权威）。
        assert_eq!(
            rate_hz(
                &json!({ "device_rate": 48_000, "device": { "device_rate": 44_100 } }),
                "device_rate"
            ),
            Some(48_000)
        );
    }

    #[test]
    fn an_unconfigured_rate_supervisor_is_never_a_rate_fault() {
        // 现场那条假故障的复现：device_rate=null、rate_asserted=false（嵌套与顶层都是 false）。
        let status = unconfigured_rate_status();
        assert_eq!(
            rate_fault(&status, false),
            None,
            "an unconfigured rate supervisor must not fabricate a rate fault"
        );
        assert_eq!(
            rate_asserted(&status, false),
            None,
            "without a wired supervisor its constant false is not a data source"
        );
        // 即使 daemon 侧认为监督器已接线，也**不能**把“没读到速率”说成“速率不匹配”。
        assert_eq!(
            rate_fault(&status, true),
            None,
            "unknown is not mismatch, even with a wired supervisor"
        );
    }

    #[test]
    fn a_real_rate_mismatch_names_both_numbers() {
        let status = json!({
            "plan_rate": 48_000,
            "device_rate": 44_100,
            "rate_asserted": false,
            "device": { "rate_asserted": false },
        });
        let fault = rate_fault(&status, true).expect("a real mismatch must be a fault");
        assert!(fault.contains("44100"), "{fault}");
        assert!(fault.contains("48000"), "{fault}");
        assert!(fault.contains("device_rate=44100"), "{fault}");
        assert!(fault.contains("plan_rate=48000"), "{fault}");
        // 接线时把监督器自己的断言结论带出来（排障用）：明确它还没断言成功。
        assert!(fault.contains("rate_asserted=false"), "{fault}");
        // 嵌套只给了一份（顶层缺失）时同样能判出来。
        let nested_only = json!({
            "device": { "plan_rate": 48_000, "device_rate": 44_100 }
        });
        let fault = rate_fault(&nested_only, false).expect("the nested supervisor read counts");
        assert!(
            fault.contains("44100") && fault.contains("48000"),
            "{fault}"
        );
    }

    #[test]
    fn a_matching_rate_is_not_a_fault_while_the_assertion_is_still_pending() {
        // 监督器刚把速率写成功、连续回读还没凑齐（rate_asserted=false）：速率**一致**，
        // 不是“不匹配”。阻塞用户解除静音没有依据。
        let status = json!({
            "plan_rate": 48_000,
            "device_rate": 48_000,
            "rate_asserted": false,
            "device": { "rate_asserted": false },
        });
        assert_eq!(rate_fault(&status, true), None);
        assert_eq!(rate_fault(&status, false), None);
    }

    #[test]
    fn the_nested_rate_assertion_flag_only_participates_when_the_supervisor_is_wired() {
        // 真不匹配时：接线 → 文案带出监督器的断言结论；未接线 → 那个恒 false 被忽略。
        let status = json!({
            "plan_rate": 48_000,
            "device_rate": 44_100,
            "rate_asserted": false,
            "device": { "rate_asserted": false },
        });
        let wired = rate_fault(&status, true).expect("mismatch");
        let unwired = rate_fault(&status, false).expect("mismatch");
        assert!(wired.contains("rate_asserted=false"), "{wired}");
        assert!(
            !unwired.contains("rate_asserted"),
            "an unwired supervisor's rate_asserted must be ignored: {unwired}"
        );
        assert_eq!(rate_asserted(&status, false), None);
        assert_eq!(rate_asserted(&status, true), Some(false));
    }

    #[test]
    fn a_device_rate_without_a_plan_rate_is_not_compared() {
        // 没有 plan_rate 就没法说“不一致”：不做算术、不编数字。
        let status = json!({ "device_rate": 44_100, "plan_rate": null });
        assert_eq!(rate_fault(&status, true), None);
        let missing = json!({ "device_rate": 44_100 });
        assert_eq!(rate_fault(&missing, true), None);
    }
}
