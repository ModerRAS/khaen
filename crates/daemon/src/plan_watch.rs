//! 引擎方案看门狗（T318x）：引擎重启后自动把 **daemon 最后一次成功下发的方案** 推回去。
//!
//! # 为什么需要（现场 P1，2026-12-12 实测）
//!
//! 下发只发生在写请求里（PUT /api/routing、通道属性、低音、校准 apply）与 **daemon 自身启动**时
//! （[crate::startup_apply]）。rt-host 重启后按 /etc/khaen/rt-host.env 的 `KHAEN_PLAN`
//! 载入一份静态方案（现场是 2026-11-26 的直通方案），于是 N150 上 systemctl restart khaen-rt-host
//! 之后引擎 graph_id 从 640bfeaf…（含 -6 dB 折叠与 Sub 路由）掉成 a0aaf336…（identity）：
//! 路由/下混/滤波全部静默失效，而 WebUI 仍显示有路由（/api/status.plan.graph_id 是 rt-host
//! 自报的，对得上就没人怀疑）。只有重启 khaen-daemon 才会被启动下发救回来。
//!
//! 本模块补的就是这个洞：daemon 记住“最后一次成功下发的方案 graph_id”，定期问引擎**现在跑的是
//! 哪一份**；不一致且引擎在跑 ⇒ 把同一份方案再 prepare + commit 一次。恢复不依赖人工重启 daemon。
//!
//! # 备选（被否掉的做法）
//!
//! - **rt-host 启动后反向向 daemon 索取当前方案（B）**：要新增一条契约 B 的反向请求 op、给 daemon
//!   加一个服务端入口与鉴权，还要处理启动顺序（daemon 没起来时 rt-host 等多久）；而且 rt-host 的
//!   启动路径会依赖控制面的健康度，比现在更脆。改动面在两个 crate + 契约，收益与方案 A 相同。
//! - **rt-host 把 last-applied plan 持久化到 /var/lib/khaen/ 并在启动时优先加载（C）**：改的是
//!   `KHAEN_PLAN` 的语义（部署契约，见 deploy/），而且它只能“回到自己上一次跑的那份”——
//!   daemon 在 rt-host 停机期间改了 model.json 时，rt-host 一起身就带着旧方案，仍然与 model 分叉，
//!   只是分叉得不明显（这正是本任务要消灭的那类静默状态）。它也不覆盖“daemon 起来了、引擎不在”
//!   这一种。
//! - **每次轮询都重下发（无比较）**：块边界换图会打断实时输出，且每秒一次 commit 会刷爆方案版本
//!   历史。必须只在“引擎跑的 graph ≠ 最后一次成功下发的 graph”时下发。
//! - **看门狗自己再写一套编译链**：编译规则/指纹校验/校准取舍只有一份（crate::model::apply_model），
//!   看门狗只在“没有已知方案可推”的兜底里复用启动下发那条链，不新写。
//!
//! # 选择与理由
//!
//! 方案 A（daemon 侧看门狗）。理由：
//! 1. **不动 rt-host 启动路径**，不动部署契约（`KHAEN_PLAN` 语义保持原样）；
//! 2. 判据是现成的：rt-host 的 `status` op 就报 graph_id，daemon 已经有这条通道（[crate::host_link]）；
//! 3. 重下发用**同一份已编译好的方案字节**（[crate::model::repush_plan]）：不重编译、不写
//!    model.json、不动 config_version —— 引擎重启不是配置变更，配置版本不该因此跳号；
//! 4. 与既有 reconfigure/generation/token 机制**不冲突**：重下发走同一条 prepare/commit 两阶段，
//!    用现成的 engine_token；重配在飞、校准测量中、测试音进行中时一律让位（见下）。
//!
//! # 决策细节
//!
//! - **比较基准是“最后一次成功下发的 graph_id”**（[crate::DaemonState::record_applied_plan]，
//!   由 apply_candidate 与 [crate::model::repush_plan] 在 commit 成功后写入）。方案按内容寻址，
//!   graph_id 相同 = 引擎跑的正是那份方案。
//! - **只在不一致时下发**；一致时这一轮只花一次 `status` 往返（默认 1 s 一次）。
//! - **兜底（不常见）**：本进程还没成功下发过方案（基准为空）而启动下发**失败**过
//!   （`KHAEN_APPLY_ON_START` 开启、尝试过但没成）⇒ 看门狗按启动下发同一条链重新编译一份下发，
//!   把引擎救回“当前 model”。启动下发**主动跳过**（没有 model.json / 用户编辑在途）或开关关闭时
//!   不接管：那是“本来就不该下发”，不是失败。
//! - **不让位是不允许的**：daemon 侧有模型写事务在途 / channels 热重配草稿未提交，或 rt-host 报
//!   重配在飞 / 校准模式 / 测试音进行中 ⇒ 这一轮只推迟，不下发（那几种状态下换图会打断用户操作
//!   或测量）。
//! - **格式守卫**：要推的方案是在旧运行期格式下编译的（采样率/块长与引擎现在报的不同）⇒ 不下发，
//!   如实记 stale_plan。典型场景是 channels 热重配改了格式、rt-host 丢图：这时推旧格式的方案
//!   会被引擎拒，重试只会刷日志；正确的做法是等一次 model 写把方案按新格式重编。
//!
//! # 边界（什么情况下不成立）
//!
//! - 引擎离线时不下发也不编译：只按退避探测（1 s → 2 s → 4 s → … 上限 15 s），恢复后最多 15 s 内
//!   补上；status 里如实报 offline。
//! - 失败按指数退避重试（1 s → 2 s → … 上限 30 s），**每次失败都打一行日志**并写进
//!   /api/status.plan_watch（consecutive_failures / last_error / next_attempt_in_ms）：
//!   不静默重试到死，也不放弃（放弃 = 回到本任务要消灭的状态）。
//! - 成功下发后有 5 s 冷却：rt-host 的 status 快照按块发布，刚 commit 完的下一轮可能还看到旧 graph，
//!   冷却避免“自己跟自己打架”地连推两次。退避/冷却期间的 phase 是 deferred，失败原因在
//!   last_error、下次尝试在 next_attempt_in_ms（页面据此显示“正在重试”而不是“失败到底”）。
//! - 引擎每次都在我们推完之后又退回别的方案（例如 rt-host 自己在崩-起循环里反复加载 KHAEN_PLAN）：
//!   冷却把“推”压到最多每 5 s 一次，每轮都打日志、状态里 pushes 会持续增长——这是**看得见**的
//!   病态，而不是假装恢复。看门狗不追究“为什么退回”，那是 rt-host 自己的日志该回答的事。
//! - 进程内方案库只有**本进程见过的**方案（daemon 重启后清空，见 [crate::plan_store]）：daemon
//!   重启后的第一份方案由启动下发重新编译并记录，看门狗从那一刻起有基准。
//! - 与用户 prepare/commit 的残余竞态：用户在请求里 prepare 之后、commit 之前，看门狗也 prepare 一次
//!   会让用户那笔 commit 拿到 engine_token_invalid（回 409，不静默）。窗口是“两笔相邻 HTTP 请求”，
//!   且只有引擎 graph 与 model 已经不一致时才会发生。daemon 侧能看见的两类编辑（模型写事务、
//!   channels 草稿）已经让位，剩余窗口不为看门狗单独加锁。
//! - `KHAEN_RT_TARGET=process`（进程内引擎）没有“引擎进程重启”这回事，看门狗如实报 unsupported
//!   并且不发任何控制请求。
//!
//! # 引擎重启检测与强制重推（T384，2026-12-14 真机）
//!
//! 只比 graph_id 还有一个洞：**rt-host 重启后按 `KHAEN_PLAN` 载入的方案，graph_id 可能与上一次
//! 完全一样**。2026-12-14 N150 实测：单独 `systemctl restart khaen-rt-host` 之后引擎从同一份
//! `KHAEN_PLAN` 载入（graph_id 17eca95b… 不变），但停在 fail-closed 的 `RuntimeState::Muted`
//! （`state=muted, safe=true`，日志每 5 s 打 "safety requires mute"），要等控制面再
//! prepare+commit 一次才进 running。这时看门狗判 in_sync ⇒ 不下发 ⇒ 引擎一直静音；对用户的表现
//! 是“重启引擎后没声，得再重启一次 daemon”。
//!
//! 所以 in_sync 的判据除了 graph_id，还加一条**引擎身份**判据：每轮记下引擎自报的累计块数
//! `blocks`（rt-host status 顶层字段），做**单调回退检测**：
//!
//! - 本轮 `blocks` < 上轮记录的 `blocks`（进程重启后计数从 0 重新长）⇒ 引擎重启；
//! - 首次观测（本进程还没记过 `blocks`）且 `blocks` 很小（[FRESH_ENGINE_MS] 以内、或严格为 0）
//!   ⇒ 引擎刚起；
//! - 任一成立 ⇒ **即使 graph_id 相同也强制重推一次**（同一份已编译方案，prepare + commit），
//!   日志写 `engine restarted (blocks reset N->M): forcing a re-push of the same graph`。
//!
//! 有界性：重启检测是**边沿触发**（同一个 `blocks` 值不会每轮都算一次重启），检测到的这一代重启
//! 记在 `pending_restart` 里，**只有重推成功才清掉**——所以 1 s 轮询里引擎静音不跑块（`blocks`
//! 一直停在 0）也只会推一次；推失败不清，按既有失败计数/指数退避重试（不放弃、也不每轮都打设备）。
//!
//! 用户静音态下重推是**安全**的（方案照常换、输出仍然静音），所以不因 `mute=true` 跳过：跳过只会
//! 让引擎一直停在 fail-closed 的 muted，正是本任务要消灭的状态。
//!
//! 为什么不用 `age_ms` 当主判据：rt-host 的 `age_ms` 是“最近一份快照的年龄”，随发布周期在
//! 0…周期之间来回跳，**不是单调量**；拿它做回退检测会把每个发布周期都当成一次重启（误推会打断
//! 实时输出）。只有**不报 `blocks` 的旧 rt-host** 才退到兜底证据：控制链路连续断
//! [LINK_GAP_MIN_MISSES] 轮以上又恢复（引擎进程当时确实不在），`age_ms` 只用来描述恢复后的快照
//! 有多新；单轮瞬时超时不算（否则控制通道抖一下就会推一次）。
//!
//! # 违背信号（后续出现这些做法说明偏离原目的）
//!
//! - 引擎 graph 与基准一致时还下发（会打断实时输出）——**例外**只有本文上面那条引擎重启强制重推；
//! - 把失败吞成成功（状态里 in_sync:false 但没人知道），或失败后放弃不再重试；
//! - 看门狗里出现第二套编译/校验/指纹逻辑；
//! - 重下发顺手改 model.json / 推 config_version；
//! - 不看用户编辑/校准测量/重配在飞状态就换图；
//! - **因为 `mute=true`（用户静音）就跳过重启重推**，或每次轮询都强制重推（没有边沿触发/有界）。
//!
//! # 实测 / NOT_RUN
//!
//! 单元测试（假引擎，Windows 可跑）：引擎换了 graph ⇒ 自动重下发一次；graph 一致 ⇒ 一次都不下发；
//! 失败退避；离线退避且不下发；用户编辑在途让位；校准/测试音让位；旧格式方案不推；启动下发失败
//! 后接管；开关解析；**graph 相同但累计块数回退 ⇒ 强制重推一次且只一次**；**块数单调增长 ⇒ 不推**；
//! **引擎刚起（blocks=0）⇒ 推一次**；**强制重推失败 ⇒ 记错、退避后仍重试且不超上限**；
//! **mute=true 时不跳过**；**不报 blocks 的旧 rt-host ⇒ 链路断过又恢复才推**。
//! Linux 真机（N150）“systemctl restart khaen-rt-host 后 3 s 内 graph_id 回到 model 编译值”与
//! “重启引擎后不再需要重启 daemon 就能恢复 running”均为 **NOT_RUN**（设备只读，任务禁止重启服务）。

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};

use crate::host_link::{LinkSnapshot, Target};
use crate::plan_store::PlanRecord;
use crate::startup_apply;
use crate::DaemonState;

/// 开关环境变量：1/on/true/yes（默认）= 开启；0/off/false/no = 关闭。
pub const ENV_ENABLED: &str = "KHAEN_PLAN_WATCH";
/// 轮询间隔环境变量（毫秒）。
pub const ENV_INTERVAL_MS: &str = "KHAEN_PLAN_WATCH_MS";
/// 默认轮询间隔（毫秒）：1 s。
///
/// 验收要求“重启 rt-host 后 3 s 内 graph_id 回到 model 编译值”，1 s 的探测周期 + 一次
/// prepare/commit 的往返留足了余量；一轮探测只是一次 status 控制往返（毫秒级）。
pub const DEFAULT_INTERVAL_MS: u64 = 1_000;
/// 允许的最小间隔（毫秒）：再密就只是刷控制通道，没有收益。
pub const MIN_INTERVAL_MS: u64 = 200;
/// 允许的最大间隔（毫秒）。
pub const MAX_INTERVAL_MS: u64 = 60_000;
/// 失败退避上限 = 间隔 × 这个系数（默认 1 s × 30 = 30 s）。
pub const BACKOFF_CAP_FACTOR: u32 = 30;
/// 成功下发后的冷却 = 间隔 × 这个系数（默认 1 s × 5 = 5 s）。
pub const COOLDOWN_FACTOR: u32 = 5;
/// 离线探测退避上限 = 间隔 × 这个系数（默认 1 s × 15 = 15 s）。
pub const OFFLINE_CAP_FACTOR: u32 = 15;
/// 引擎“看起来刚起”的累计运行时长上限（毫秒）：首次观测到 `blocks` 时按它判“新进程”。
///
/// 取 3 s：默认 1 s 轮询 + 一次 prepare/commit 往返都在这以内，而“引擎已经跑了一阵子”的现场
/// （daemon 比引擎晚起几十秒）远超它。折算需要 status 里的运行期格式；格式缺失时只认 `blocks==0`。
pub const FRESH_ENGINE_MS: u64 = 3_000;
/// 没有 `blocks` 的旧 rt-host 的兜底判据：控制链路**连续**断这么多轮以上才算“引擎进程不在过”。
///
/// 取 2（默认 2 s）：单轮超时是控制通道的正常抖动，不算重启；真 rt-host 重启（systemd 停 + 设备
/// 重开）通常 ≥ 2 s。只影响不报 `blocks` 的旧版本，新版本一律走累计块数。
pub const LINK_GAP_MIN_MISSES: u32 = 2;
/// 还没跑过任何一轮时 /api/status.plan_watch 的 detail。
pub const NOT_STARTED_DETAIL: &str = "the plan watchdog has not run a check yet: it starts with the daemon and its first tick usually lands within one interval";
/// 开关关闭时 /api/status.plan_watch 的 detail。
pub const DISABLED_DETAIL: &str =
    "the plan watchdog is disabled by KHAEN_PLAN_WATCH=0 (debug switch): nothing polls the engine";
/// 进程目标（KHAEN_RT_TARGET=process）下的 detail：进程内引擎没有“引擎进程重启”。
pub const PROCESS_TARGET_DETAIL: &str = "the control target is the daemon's in-process engine (KHAEN_RT_TARGET=process): there is no separate engine process to restart, so the watchdog never pushes";

/// 看门狗配置（启动时解析一次，注入运行期；线程/handler 不读环境变量）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanWatchConfig {
    enabled: bool,
    interval: Duration,
}

impl Default for PlanWatchConfig {
    fn default() -> Self {
        Self::enabled()
    }
}

impl PlanWatchConfig {
    /// 开启，默认间隔。
    pub fn enabled() -> Self {
        Self {
            enabled: true,
            interval: Duration::from_millis(DEFAULT_INTERVAL_MS),
        }
    }

    /// 关闭（排障用：KHAEN_PLAN_WATCH=0）。
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            interval: Duration::from_millis(DEFAULT_INTERVAL_MS),
        }
    }

    /// 换一个轮询间隔（测试注入毫秒级间隔，不真的等 1 s）。
    pub fn with_interval(mut self, interval: Duration) -> Self {
        self.interval = interval;
        self
    }

    /// 是否开启。
    pub fn is_enabled(self) -> bool {
        self.enabled
    }

    /// 轮询间隔。
    pub fn interval(self) -> Duration {
        self.interval
    }

    /// 轮询间隔（毫秒，/api/status 用）。
    pub fn interval_ms(self) -> u64 {
        self.interval.as_millis().min(u128::from(u64::MAX)) as u64
    }

    /// 失败退避上限。
    pub fn max_backoff(self) -> Duration {
        scaled(self.interval, BACKOFF_CAP_FACTOR)
    }

    /// 成功下发后的冷却。
    pub fn cooldown(self) -> Duration {
        scaled(self.interval, COOLDOWN_FACTOR)
    }

    /// 离线探测退避上限。
    pub fn offline_cap(self) -> Duration {
        scaled(self.interval, OFFLINE_CAP_FACTOR)
    }

    /// 纯解析（测试不读进程环境）：缺失/空串 = 默认；拼错的值返回稳定错误。
    ///
    /// 与 KHAEN_APPLY_ON_START / KHAEN_RT_* 同样的 fail-closed 策略：排障开关拼错时
    /// 静默按“开启”跑，会让人以为开关没生效。
    pub fn parse(enabled: Option<&str>, interval_ms: Option<&str>) -> Result<Self, String> {
        let enabled = match enabled {
            None => true,
            Some(raw) => match raw.trim() {
                "" => true,
                value => match value.to_ascii_lowercase().as_str() {
                    "1" | "true" | "on" | "yes" => true,
                    "0" | "false" | "off" | "no" => false,
                    _ => {
                        return Err(format!(
                            "invalid {ENV_ENABLED} value {raw:?}: expected 1/on/true/yes (default) or 0/off/false/no"
                        ))
                    }
                },
            },
        };
        let interval_ms = match interval_ms {
            None => DEFAULT_INTERVAL_MS,
            Some(raw) => match raw.trim() {
                "" => DEFAULT_INTERVAL_MS,
                value => match value.parse::<u64>() {
                    Ok(ms) if (MIN_INTERVAL_MS..=MAX_INTERVAL_MS).contains(&ms) => ms,
                    Ok(ms) => {
                        return Err(format!(
                            "invalid {ENV_INTERVAL_MS} value {raw:?}: {ms} ms is outside {MIN_INTERVAL_MS}..={MAX_INTERVAL_MS} ms"
                        ))
                    }
                    Err(_) => {
                        return Err(format!(
                            "invalid {ENV_INTERVAL_MS} value {raw:?}: expected an integer number of milliseconds in {MIN_INTERVAL_MS}..={MAX_INTERVAL_MS}"
                        ))
                    }
                },
            },
        };
        Ok(Self {
            enabled,
            interval: Duration::from_millis(interval_ms),
        })
    }

    /// 从进程环境解析（daemon 入口；唯一读这两个变量的地方）。
    pub fn from_env() -> Result<Self, String> {
        Self::parse(
            std::env::var(ENV_ENABLED).ok().as_deref(),
            std::env::var(ENV_INTERVAL_MS).ok().as_deref(),
        )
    }

    /// 启动日志的一行（与 main 其它 khaen-daemon ... 行同风格）。
    pub fn line(self) -> String {
        if self.enabled {
            format!(
                "plan watchdog enabled: polls the engine status every {} ms and re-pushes the last applied plan when the engine reports a different graph",
                self.interval_ms()
            )
        } else {
            format!(
                "plan watchdog disabled by {ENV_ENABLED}=0: a restarted engine keeps whatever plan it loaded itself until a model write"
            )
        }
    }
}

/// 间隔 × 系数（饱和乘法，避免毫秒数溢出）。
fn scaled(interval: Duration, factor: u32) -> Duration {
    interval.saturating_mul(factor.max(1))
}

/// 一轮检查的阶段（/api/status.plan_watch.phase 的稳定字符串来源）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// 还没跑过（线程没起 / 还没到第一轮）。
    NotStarted,
    /// 开关关闭。
    Disabled,
    /// 控制目标是进程内引擎：没有“引擎进程重启”这回事。
    Unsupported,
    /// 本进程还没成功下发过方案，且启动下发没有失败（还没结论/主动跳过）：不归看门狗管。
    Waiting,
    /// 引擎控制通道不可达：按退避探测，不下发。
    Offline,
    /// 引擎控制通道在应答，但块线程还没发布第一份快照（runtime_state=starting）：等它起来。
    NotReady,
    /// 引擎跑的 graph 就是最后一次成功下发的那份：什么都不做。
    InSync,
    /// 检测到不一致，但这一轮让位（用户编辑在途 / 重配在飞 / 校准测量 / 测试音）。
    Deferred,
    /// 这一轮刚把方案重新下发成功。
    Pushed,
    /// 这一轮试图下发但失败了（已进入退避）。
    Failed,
    /// 要推的方案是旧运行期格式下编译的（格式变过）：不下发，等一次 model 写重编。
    StalePlan,
}

impl Phase {
    /// 稳定字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotStarted => "not_started",
            Self::Disabled => "disabled",
            Self::Unsupported => "unsupported",
            Self::Waiting => "waiting",
            Self::Offline => "offline",
            Self::NotReady => "not_ready",
            Self::InSync => "in_sync",
            Self::Deferred => "deferred",
            Self::Pushed => "pushed",
            Self::Failed => "failed",
            Self::StalePlan => "stale_plan",
        }
    }
}

/// 看门狗对外的状态视图（/api/status.plan_watch 的唯一来源；也存 [DaemonState] 里）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchStatus {
    enabled: Option<bool>,
    interval_ms: Option<u64>,
    phase: Phase,
    engine_online: Option<bool>,
    /// 最后一次成功下发的方案 graph_id（比较基准）。
    desired_graph_id: Option<String>,
    /// 引擎当前自报的 graph_id。
    engine_graph_id: Option<String>,
    pushes: u64,
    /// 本进程检测到的引擎重启次数（累计块数回退/刚起；T384）。
    engine_restarts: u64,
    /// 其中“graph 相同、为引擎重启强制重推同一份方案”的次数（T384）。
    restart_pushes: u64,
    consecutive_failures: u32,
    total_failures: u64,
    last_check_at: Option<String>,
    last_push_at: Option<String>,
    last_push_graph_id: Option<String>,
    next_attempt_in_ms: Option<u64>,
    last_error: Option<String>,
    detail: Option<String>,
}

impl Default for WatchStatus {
    fn default() -> Self {
        Self {
            enabled: None,
            interval_ms: None,
            phase: Phase::NotStarted,
            engine_online: None,
            desired_graph_id: None,
            engine_graph_id: None,
            pushes: 0,
            engine_restarts: 0,
            restart_pushes: 0,
            consecutive_failures: 0,
            total_failures: 0,
            last_check_at: None,
            last_push_at: None,
            last_push_graph_id: None,
            next_attempt_in_ms: None,
            last_error: None,
            detail: Some(NOT_STARTED_DETAIL.to_string()),
        }
    }
}

impl WatchStatus {
    /// 还没跑过（thread 没起 / 刚起）。
    pub fn not_started() -> Self {
        Self::default()
    }

    /// 线程起来了、还没跑第一轮：先把配置报出去。
    pub fn starting(config: &PlanWatchConfig) -> Self {
        Self {
            enabled: Some(config.is_enabled()),
            interval_ms: Some(config.interval_ms()),
            ..Self::default()
        }
    }

    /// 记一次成功下发（apply_candidate / [crate::model::repush_plan] 成功后调用）。
    pub fn note_applied(&mut self, graph_id: &str) {
        self.desired_graph_id = Some(graph_id.to_string());
    }

    /// 最后一次成功下发的 graph_id（本进程还没成功下发过时为空）。
    pub fn desired(&self) -> Option<&str> {
        self.desired_graph_id.as_deref()
    }

    /// 引擎此刻跑的 graph 是否就是最后一次成功下发的那份。
    ///
    /// 与 phase 无关地算：刚推成功的那一轮 phase 是 pushed，但引擎与 model 已经一致了，
    /// /api/status 的 in_sync 必须当场为 true（不然页面会显示“还没恢复”，实际已经恢复）。
    pub fn in_sync(&self) -> bool {
        match (&self.desired_graph_id, &self.engine_graph_id) {
            (Some(desired), Some(engine)) => desired == engine,
            _ => false,
        }
    }

    /// 把一轮检查的结果合进来（保留 desired_graph_id：它只由下发路径写）。
    pub fn absorb(&mut self, fresh: &Self) {
        let desired = self.desired_graph_id.clone();
        *self = fresh.clone();
        self.desired_graph_id = desired;
    }

    /// /api/status.plan_watch。
    pub fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "interval_ms": self.interval_ms,
            "phase": self.phase.as_str(),
            "in_sync": self.in_sync(),
            "engine_online": self.engine_online,
            "desired_graph_id": self.desired_graph_id,
            "engine_graph_id": self.engine_graph_id,
            "pushes": self.pushes,
            "engine_restarts": self.engine_restarts,
            "restart_pushes": self.restart_pushes,
            "consecutive_failures": self.consecutive_failures,
            "total_failures": self.total_failures,
            "last_check_at": self.last_check_at,
            "last_push_at": self.last_push_at,
            "last_push_graph_id": self.last_push_graph_id,
            "next_attempt_in_ms": self.next_attempt_in_ms,
            "last_error": self.last_error,
            "detail": self.detail,
        })
    }
}

/// 一轮检查的结论（[run] 只按它 sleep / 打日志；测试直接断言它）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tick {
    /// 这一轮的阶段。
    pub phase: Phase,
    /// 人读说明（写进 /api/status.plan_watch.detail；失败时同时是 last_error）。
    pub detail: Option<String>,
    /// 下一轮之前的等待时长（正常间隔 / 失败退避 / 离线退避 / 成功冷却都在这里算好）。
    pub wait: Duration,
    /// 要打一行日志（None = 阶段没变、这一轮不值得打）。
    pub line: Option<String>,
}

/// “引擎看起来是新起的进程”的证据（T384；判据见模块文档）。
///
/// 与 graph_id 无关：rt-host 重启后按 `KHAEN_PLAN` 载入的方案 graph_id 可能一模一样，
/// 累计块数却是从 0 重新长的。
#[derive(Debug, Clone, PartialEq, Eq)]
struct EngineRestart {
    /// 人读证据（进日志与 /api/status.plan_watch.detail）。
    evidence: String,
}

/// 看门狗运行期（线程私有；跨轮的计数与退避状态在这里）。
#[derive(Debug)]
pub struct WatchLoop {
    config: PlanWatchConfig,
    pushes: u64,
    consecutive_failures: u32,
    total_failures: u64,
    /// 连续离线轮数（探测退避用；一恢复就清零）。
    offline_misses: u32,
    /// 早于这个时刻不下发（失败退避 / 成功冷却都用它）。
    cooldown_until: Option<Instant>,
    last_push_at: Option<String>,
    last_push_graph: Option<String>,
    last_error: Option<String>,
    last_phase: Option<Phase>,
    /// 上一次看到的引擎累计块数（引擎重启检测；None = 还没看到 / 引擎不报）。
    last_blocks: Option<u64>,
    /// 上一段离线持续了几轮（控制链路断过的峰值；不报 blocks 的旧 rt-host 用它做兜底证据）。
    link_gap_misses: u32,
    /// 引擎重启代数：每检测到一次**新的**重启 +1；同一代只强制重推一次（T384 的有界性）。
    restart_generation: u64,
    /// 检测到、但还没被一次成功下发“服务”掉的引擎重启：成功即清，失败留着按退避重试。
    pending_restart: Option<EngineRestart>,
    /// 为引擎重启强制重推且成功的次数（/api/status.plan_watch.restart_pushes）。
    restart_pushes: u64,
}

impl WatchLoop {
    /// 用配置新建。
    pub fn new(config: PlanWatchConfig) -> Self {
        Self {
            config,
            pushes: 0,
            consecutive_failures: 0,
            total_failures: 0,
            offline_misses: 0,
            cooldown_until: None,
            last_push_at: None,
            last_push_graph: None,
            last_error: None,
            last_phase: None,
            last_blocks: None,
            link_gap_misses: 0,
            restart_generation: 0,
            pending_restart: None,
            restart_pushes: 0,
        }
    }

    /// 配置（测试断言默认值用）。
    pub fn config(&self) -> &PlanWatchConfig {
        &self.config
    }

    /// 跑一轮：探引擎 -> 比较 -> 必要时重下发，并把结果写进 state（/api/status.plan_watch）。
    pub fn tick(&mut self, state: &DaemonState, now: Instant) -> Tick {
        if !self.config.is_enabled() {
            return self.finish(
                state,
                now,
                Phase::Disabled,
                Some(false),
                None,
                Some(DISABLED_DETAIL.to_string()),
                None,
            );
        }
        if state.host_link().target() == Target::Process {
            return self.finish(
                state,
                now,
                Phase::Unsupported,
                None,
                None,
                Some(PROCESS_TARGET_DETAIL.to_string()),
                None,
            );
        }
        let status = match state.host_link().status_snapshot() {
            LinkSnapshot::Socket { status, .. } => status,
            LinkSnapshot::Unavailable { reason, .. } => {
                // 引擎离线：不下发、不编译；探测本身按退避减速（恢复后一轮就能发现）。
                self.offline_misses = self.offline_misses.saturating_add(1);
                // 断过几轮要留到最后一次观测：不报 blocks 的旧 rt-host 只有这条兜底证据。
                self.link_gap_misses = self.offline_misses;
                let wait = offline_wait(&self.config, self.offline_misses);
                return self.finish(
                    state,
                    now,
                    Phase::Offline,
                    Some(false),
                    None,
                    Some(format!(
                        "the rt-host control socket is unavailable: {reason}"
                    )),
                    Some(wait),
                );
            }
            LinkSnapshot::Process => {
                // 上面已经按 target 挡掉了；防御性分支，不编状态。
                return self.finish(
                    state,
                    now,
                    Phase::Unsupported,
                    None,
                    None,
                    Some(PROCESS_TARGET_DETAIL.to_string()),
                    None,
                );
            }
        };
        self.offline_misses = 0;

        let engine_graph = status
            .get("graph_id")
            .and_then(Value::as_str)
            .map(str::to_string);
        let runtime_state = status
            .get("runtime_state")
            .and_then(Value::as_str)
            .unwrap_or("");

        // 引擎控制通道已应答、但块线程还没发布第一份快照：它还在起，先等（这时 commit 也没人接）。
        if engine_graph.is_none() && runtime_state == "starting" {
            return self.finish(
                state,
                now,
                Phase::NotReady,
                Some(true),
                None,
                Some(
                    "the rt-host control channel answers but the block loop has not published its first snapshot yet (runtime_state=starting): the engine is still coming up"
                        .to_string(),
                ),
                None,
            );
        }

        // 引擎身份观测（T384）：累计块数单调回退/刚起 = 引擎进程重启过——graph_id 可能一模一样。
        self.observe_engine(&status);

        let desired = state.applied_plan_graph_id();
        // 这一轮要不要“graph 相同也强制重推”：只有检测到一次还没被服务掉的引擎重启才为 Some。
        let mut forced: Option<EngineRestart> = None;
        if let Some(desired) = &desired {
            if engine_graph.as_deref() == Some(desired.as_str()) {
                match self.pending_restart.clone() {
                    Some(restart) => {
                        // 不判 in_sync：落到下面的下发路径，把同一份方案再 prepare + commit 一次。
                        forced = Some(restart);
                    }
                    None => {
                        self.consecutive_failures = 0;
                        self.cooldown_until = None;
                        self.last_error = None;
                        return self.finish(
                            state,
                            now,
                            Phase::InSync,
                            Some(true),
                            engine_graph,
                            Some(
                                "the engine reports the graph the daemon last pushed successfully; nothing to do"
                                    .to_string(),
                            ),
                            None,
                        );
                    }
                }
            }
        }

        // 退避 / 冷却窗口内：这一轮只观测，不下发。
        if let Some(until) = self.cooldown_until {
            if now < until {
                let wait = until.saturating_duration_since(now);
                let detail = match &self.last_error {
                    Some(error) => format!(
                        "waiting {} ms before the next attempt after a failed push: {error}",
                        wait.as_millis()
                    ),
                    None => format!(
                        "waiting {} ms after the last successful push (rt-host publishes its status snapshot per block, so a fresh push can still look stale for a moment)",
                        wait.as_millis()
                    ),
                };
                let mut tick = self.finish(
                    state,
                    now,
                    Phase::Deferred,
                    Some(true),
                    engine_graph,
                    Some(detail),
                    Some(wait.max(Duration::from_millis(1))),
                );
                tick.wait = wait.max(Duration::from_millis(1));
                return tick;
            }
        }
        self.cooldown_until = None;

        // 用户编辑/草稿在途：让位（不覆盖用户正在进行的编辑）。
        if let Some(pending) = startup_apply::pending_edit(state) {
            return self.finish(
                state,
                now,
                Phase::Deferred,
                Some(true),
                engine_graph,
                Some(pending.watch_reason()),
                None,
            );
        }
        // 引擎侧正忙（热重配在飞 / 校准测量中 / 测试音进行中）：换图会打断它们，让位。
        if let Some(reason) = engine_busy(&status) {
            return self.finish(
                state,
                now,
                Phase::Deferred,
                Some(true),
                engine_graph,
                Some(reason),
                None,
            );
        }

        let attempt = self.consecutive_failures.saturating_add(1);
        let pushed = match &desired {
            Some(graph_id) => self.push_plan(state, graph_id, &status),
            None => self.push_current_model(state),
        };
        match pushed {
            PushOutcome::Pushed { graph_id, detail } => {
                self.pushes = self.pushes.saturating_add(1);
                self.consecutive_failures = 0;
                self.cooldown_until = Some(now + self.config.cooldown());
                self.last_push_at = Some(rfc3339_now());
                self.last_push_graph = Some(graph_id.clone());
                self.last_error = None;
                // 这一代引擎重启算“服务过了”：不管这次推是因为 graph 不一致还是重启强制重推，
                // 同一个引擎重启都不会再触发第二次推（1 s 轮询里 blocks 停在 0 也只推一次）。
                self.pending_restart = None;
                let mut detail = detail;
                let line = match &forced {
                    Some(restart) => {
                        self.restart_pushes = self.restart_pushes.saturating_add(1);
                        detail = format!(
                            "the engine looks like a freshly started process ({}), so the watchdog re-sent the same plan even though the engine already reported the expected graph: {detail}",
                            restart.evidence
                        );
                        format!(
                            "engine restarted ({}): forcing a re-push of the same graph (graph_id {graph_id})",
                            restart.evidence
                        )
                    }
                    None => format!(
                        "re-pushed the plan the engine should run (graph_id {graph_id}): {detail}"
                    ),
                };
                self.finish_with_line(
                    state,
                    now,
                    Phase::Pushed,
                    Some(true),
                    Some(graph_id),
                    Some(detail),
                    None,
                    Some(line),
                )
            }
            PushOutcome::Deferred { phase, detail } => self.finish(
                state,
                now,
                phase,
                Some(true),
                engine_graph,
                Some(detail),
                None,
            ),
            PushOutcome::Failed { detail } => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                self.total_failures = self.total_failures.saturating_add(1);
                let wait = backoff_wait(&self.config, self.consecutive_failures);
                self.cooldown_until = Some(now + wait);
                self.last_error = Some(detail.clone());
                // 失败不清 pending_restart：这一代重启还没被服务，退避后继续重试（不放弃）。
                let line = match &forced {
                    Some(restart) => format!(
                        "push attempt {} failed (consecutive failures {}, forced by an engine restart: {}): {detail}",
                        attempt, self.consecutive_failures, restart.evidence
                    ),
                    None => format!(
                        "push attempt {} failed (consecutive failures {}): {detail}",
                        attempt, self.consecutive_failures
                    ),
                };
                self.finish_with_line(
                    state,
                    now,
                    Phase::Failed,
                    Some(true),
                    engine_graph,
                    Some(detail),
                    Some(wait),
                    Some(line),
                )
            }
        }
    }

    /// 观测一轮引擎身份（T384），发现新的引擎重启就记进 `pending_restart`。
    ///
    /// 判据只看**单调回退**，与 `graph_id` 无关：rt-host 重启后从 `KHAEN_PLAN` 载入的方案
    /// graph_id 可能与上一次完全一样，而累计块数是从 0 重新长的。
    ///
    /// - 引擎报 `blocks`：本轮 < 上轮 ⇒ 重启；首次观测就很小（[FRESH_ENGINE_MS] 以内/为 0）⇒ 刚起；
    /// - 引擎不报 `blocks`（旧 rt-host）：退到“控制链路连续断过 [LINK_GAP_MIN_MISSES] 轮以上又
    ///   恢复”这条兜底证据，`age_ms` 只用来描述恢复后的快照有多新。
    ///
    /// 边沿触发：同一个 `blocks` 值不会每轮都算一次重启（否则 1 s 轮询会反复推）。
    fn observe_engine(&mut self, status: &Value) {
        let gap = std::mem::take(&mut self.link_gap_misses);
        let blocks = status.get("blocks").and_then(Value::as_u64);
        let restart = match blocks {
            Some(now) => {
                let restart = match self.last_blocks {
                    Some(previous) if now < previous => Some(EngineRestart {
                        evidence: format!("blocks reset {previous}->{now}"),
                    }),
                    None if is_fresh_engine(now, status) => Some(EngineRestart {
                        evidence: format!("a freshly started engine reported blocks={now}"),
                    }),
                    _ => None,
                };
                self.last_blocks = Some(now);
                restart
            }
            None => (gap >= LINK_GAP_MIN_MISSES).then(|| EngineRestart {
                evidence: match status.get("age_ms").and_then(Value::as_u64) {
                    Some(age) => format!(
                        "the control link was down for {gap} polls and answers again with a {age} ms old snapshot; this engine reports no block counter"
                    ),
                    None => format!(
                        "the control link was down for {gap} polls and answers again; this engine reports no block counter"
                    ),
                },
            }),
        };
        if let Some(restart) = restart {
            self.restart_generation = self.restart_generation.saturating_add(1);
            self.pending_restart = Some(restart);
        }
    }

    /// 重下发“已编译好的那份方案”（字节级原样，不重编译、不写 model.json）。
    fn push_plan(&mut self, state: &DaemonState, graph_id: &str, status: &Value) -> PushOutcome {
        let Some(record) = state.plans().plan_by_graph_id(graph_id) else {
            // 方案库没有这份记录（进程内内存：极端情况下被换过/清过）：退回“编译当前 model 下发”。
            // 这里**不再问启动下发是否失败**：我们确知自己推过一份方案，只是字节不在了，
            // 让引擎继续跑别的方案比多写一次 model.json 糟得多。
            return self.recompile_and_push(state);
        };
        if let Some(reason) = plan_format_mismatch(&record, status) {
            return PushOutcome::Deferred {
                phase: Phase::StalePlan,
                detail: reason,
            };
        }
        match crate::model::repush_plan(state, &record) {
            Ok(repushed) => {
                // 方案历史 + channels 镜像失效标记：与 /api/commit 成功时同一份记账。
                crate::record_commit(state, &repushed.receipt);
                PushOutcome::Pushed {
                    graph_id: repushed.graph_id,
                    detail: format!(
                        "re-sent the already compiled plan for graph_id {graph_id} (prepare + commit at a block boundary; model.json and config_version untouched)"
                    ),
                }
            }
            Err(error) => PushOutcome::Failed {
                detail: format!("repush rejected ({}): {}", error.code(), error.message()),
            },
        }
    }

    /// 兜底：本进程还没成功下发过方案、而启动下发**失败**过 ⇒ 按启动下发同一条链重新编译下发。
    ///
    /// 只有“启动下发真的失败过”才接管：主动跳过（没有 model.json / 用户编辑在途）与开关关闭
    /// 都是“本来就不该下发”，看门狗不替它们做决定。
    fn push_current_model(&mut self, state: &DaemonState) -> PushOutcome {
        match state.startup_apply_outcome() {
            Some(startup_apply::StartupApplyOutcome::Failed { .. }) => {
                // 允许接管：启动下发尝试过但没成（例如 daemon 起来时 rt-host 还没起）。
            }
            Some(other) => {
                return PushOutcome::Deferred {
                    phase: Phase::Waiting,
                    detail: format!(
                        "this daemon has not pushed a plan successfully yet and the startup apply did not fail ({}): the startup path owns the first push, the watchdog only repairs a diverged engine",
                        describe_outcome(&other)
                    ),
                };
            }
            None => {
                return PushOutcome::Deferred {
                    phase: Phase::Waiting,
                    detail: "this daemon has not pushed a plan successfully yet and the startup apply has not produced an outcome yet: waiting for it before the watchdog takes over"
                        .to_string(),
                };
            }
        }
        self.recompile_and_push(state)
    }

    /// 编译当前 model.json 并下发（与启动下发同一条链：编译 -> prepare -> 落盘 -> commit）。
    ///
    /// 与“重下发已编译方案”相比会写 model.json 并让 config_version +1——这是**一次真实的下发**，
    /// 只在“没有已知方案字节可推”时才走（启动下发失败过 / 方案库记录丢失）。
    fn recompile_and_push(&mut self, state: &DaemonState) -> PushOutcome {
        // 单次探测：看门狗在 tick 里不该阻塞 5 s 等运行期格式；拿不到就按失败退避重试。
        let options = startup_apply::StartupApplyOptions {
            ready_timeout: Duration::ZERO,
            poll_interval: Duration::from_millis(1),
        };
        match startup_apply::apply_current_model(state, options) {
            Ok(applied) => PushOutcome::Pushed {
                graph_id: applied.graph_id,
                detail: "the startup apply had failed earlier, so the watchdog compiled the current model.json and pushed it (same chain as the startup apply)".to_string(),
            },
            Err(failure) if failure.skipped => PushOutcome::Deferred {
                phase: Phase::Waiting,
                detail: failure.reason,
            },
            Err(failure) => PushOutcome::Failed {
                detail: failure.reason,
            },
        }
    }

    /// 记一轮（不额外打日志）。
    #[allow(clippy::too_many_arguments)]
    fn finish(
        &mut self,
        state: &DaemonState,
        now: Instant,
        phase: Phase,
        online: Option<bool>,
        engine_graph: Option<String>,
        detail: Option<String>,
        wait: Option<Duration>,
    ) -> Tick {
        self.finish_with_line(state, now, phase, online, engine_graph, detail, wait, None)
    }

    /// 记一轮（可以带一行日志）。
    #[allow(clippy::too_many_arguments)]
    fn finish_with_line(
        &mut self,
        state: &DaemonState,
        now: Instant,
        phase: Phase,
        online: Option<bool>,
        engine_graph: Option<String>,
        detail: Option<String>,
        wait: Option<Duration>,
        line: Option<String>,
    ) -> Tick {
        let mut status = WatchStatus::starting(&self.config);
        status.phase = phase;
        status.engine_online = online;
        status.engine_graph_id = engine_graph;
        status.pushes = self.pushes;
        status.engine_restarts = self.restart_generation;
        status.restart_pushes = self.restart_pushes;
        status.consecutive_failures = self.consecutive_failures;
        status.total_failures = self.total_failures;
        status.last_check_at = Some(rfc3339_now());
        status.last_push_at = self.last_push_at.clone();
        status.last_push_graph_id = self.last_push_graph.clone();
        status.last_error = self.last_error.clone();
        status.next_attempt_in_ms = self
            .cooldown_until
            .map(|until| until.saturating_duration_since(now))
            .map(|left| left.as_millis().min(u128::from(u64::MAX)) as u64)
            .filter(|ms| *ms > 0);
        status.detail = detail.clone();
        state.record_plan_watch(&status);

        // 日志只在“值得看”的时候打：下发成功/失败每次都打，其余只在阶段变化时打（不刷屏）。
        let changed = self.last_phase != Some(phase);
        self.last_phase = Some(phase);
        let notable = matches!(
            phase,
            Phase::Pushed | Phase::Failed | Phase::Disabled | Phase::Unsupported
        );
        let line = match line {
            Some(line) => Some(line),
            None if changed || notable => Some(match &detail {
                Some(detail) => format!("{}: {}", phase.as_str(), detail),
                None => phase.as_str().to_string(),
            }),
            None => None,
        };
        let wait = wait.unwrap_or_else(|| self.wait_for(phase));
        Tick {
            phase,
            detail,
            wait: wait.max(Duration::from_millis(1)),
            line,
        }
    }

    /// 这一轮之后该等多久（正常间隔 / 退避 / 冷却）。
    fn wait_for(&self, phase: Phase) -> Duration {
        match phase {
            Phase::Disabled | Phase::Unsupported => {
                self.config.interval().max(Duration::from_secs(30))
            }
            Phase::Offline => offline_wait(&self.config, self.offline_misses.max(1)),
            Phase::Failed => backoff_wait(&self.config, self.consecutive_failures.max(1)),
            _ => self.config.interval(),
        }
    }
}

/// 一次下发的结论（[WatchLoop::push_plan] / [WatchLoop::push_current_model] 的返回）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum PushOutcome {
    /// 下发成功：引擎已经（或下一块就是）这份方案。
    Pushed {
        /// 引擎回执确认的 graph_id。
        graph_id: String,
        /// 人读说明。
        detail: String,
    },
    /// 这一轮主动不下发（让位 / 旧格式 / 启动下发管着）：不算失败，也不退避。
    Deferred {
        /// 阶段。
        phase: Phase,
        /// 人读原因。
        detail: String,
    },
    /// 下发失败（进退避）。
    Failed {
        /// 人读原因（含稳定错误码）。
        detail: String,
    },
}

/// 失败退避：间隔 × 2^(失败次数-1)，上限 [BACKOFF_CAP_FACTOR] × 间隔。
fn backoff_wait(config: &PlanWatchConfig, failures: u32) -> Duration {
    let shift = failures.saturating_sub(1).min(16);
    let factor = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
    scaled(config.interval(), factor).min(config.max_backoff())
}

/// 离线探测退避：间隔 × 2^(离线轮数-1)，上限 [OFFLINE_CAP_FACTOR] × 间隔。
fn offline_wait(config: &PlanWatchConfig, misses: u32) -> Duration {
    let shift = misses.saturating_sub(1).min(16);
    let factor = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
    scaled(config.interval(), factor).min(config.offline_cap())
}

/// 引擎是不是“刚起”：`blocks == 0` 恒真；有运行期格式时按块数折算运行时长 ≤ [FRESH_ENGINE_MS]。
///
/// 折算需要 status 里的 `format.block_size`/`format.sample_rate`；拿不到格式时只认 `blocks == 0`
/// （宁可不判“刚起”，也不拿一个猜出来的块长去误推）。
fn is_fresh_engine(blocks: u64, status: &Value) -> bool {
    if blocks == 0 {
        return true;
    }
    let block = status.pointer("/format/block_size").and_then(Value::as_u64);
    let rate = status
        .pointer("/format/sample_rate")
        .and_then(Value::as_u64);
    match (block, rate) {
        (Some(block), Some(rate)) if block > 0 && rate > 0 => {
            blocks.saturating_mul(block).saturating_mul(1_000) / rate <= FRESH_ENGINE_MS
        }
        _ => false,
    }
}

/// 引擎侧是否正忙（换图会打断它）：重配在飞 / 校准测量中 / 测试音进行中。
///
/// 数据只来自这一轮已经取到的 status（不再多打一次控制通道）。
fn engine_busy(status: &Value) -> Option<String> {
    if status
        .pointer("/reconfigure/in_flight")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return Some(
            "a channels hot-reconfiguration commit is in flight in rt-host (reconfigure.in_flight=true): not switching graphs under it"
                .to_string(),
        );
    }
    if status.pointer("/calibration/mode").and_then(Value::as_str) == Some("calibration") {
        return Some(
            "rt-host is in calibration mode (calibration.mode=calibration): a graph switch at the block boundary would disturb the measurement, so the push waits"
                .to_string(),
        );
    }
    if status
        .pointer("/speaker_test/active")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return Some(
            "a channel-identification test tone is running (speaker_test.active=true): not switching graphs while it plays"
                .to_string(),
        );
    }
    None
}

/// 要推的方案是不是**旧运行期格式**下编译的（采样率/块长变了就别推）。
///
/// 只比这两个字段：它们决定方案字节与运行期是否兼容；通道数不在判据里——模型方案与引擎报的
/// 通道口径可能是 in_channels/out_lanes/dac_channels 三种，拿它判断容易误伤（误伤 = 该恢复时
/// 不恢复，比多推一次更糟）。真推错了引擎自己的准入/格式校验会拒，那时按失败退避并如实上报。
fn plan_format_mismatch(record: &PlanRecord, status: &Value) -> Option<String> {
    let format = status.get("format")?;
    let engine_rate = format.get("sample_rate").and_then(Value::as_u64);
    let engine_block = format.get("block_size").and_then(Value::as_u64);
    let mut diffs: Vec<String> = Vec::new();
    if let Some(rate) = engine_rate {
        if u64::from(record.sample_rate) != rate {
            diffs.push(format!(
                "sample_rate: the plan was compiled for {} Hz, the engine now runs {rate} Hz",
                record.sample_rate
            ));
        }
    }
    if let Some(block) = engine_block {
        if u64::from(record.block_size) != block {
            diffs.push(format!(
                "block_size: the plan was compiled for {} frames, the engine now runs {block}",
                record.block_size
            ));
        }
    }
    if diffs.is_empty() {
        None
    } else {
        Some(format!(
            "the engine runtime format changed since that plan was compiled ({}): re-pushing a plan compiled for a different format would be rejected; a model write has to recompile it for the current format",
            diffs.join("; ")
        ))
    }
}

/// 启动下发结论的人读一句话（看门狗让位时写进 detail）。
fn describe_outcome(outcome: &startup_apply::StartupApplyOutcome) -> String {
    match outcome {
        startup_apply::StartupApplyOutcome::Applied { graph_id, .. } => {
            format!("the startup apply succeeded with graph_id {graph_id}")
        }
        startup_apply::StartupApplyOutcome::Skipped { reason } => {
            format!("the startup apply deliberately skipped: {reason}")
        }
        startup_apply::StartupApplyOutcome::Failed { reason } => {
            format!("the startup apply failed: {reason}")
        }
        startup_apply::StartupApplyOutcome::Disabled => {
            "the startup apply is disabled by configuration".to_string()
        }
    }
}

/// 当前时刻的 RFC3339（秒精度 UTC，与 /api/status 其它时间字段同源）。
fn rfc3339_now() -> String {
    crate::status::rfc3339_utc(SystemTime::now())
}

/// 生产入口：在**独立线程**里跑看门狗（main 调它；任何失败都不影响 daemon 服务）。
pub fn run(state: Arc<DaemonState>, config: PlanWatchConfig) {
    let mut watch = WatchLoop::new(config);
    state.record_plan_watch(&WatchStatus::starting(&config));
    println!("khaen-daemon {}", config.line());
    loop {
        let tick = watch.tick(&state, Instant::now());
        if let Some(line) = &tick.line {
            println!("khaen-daemon plan watch: {line}");
        }
        std::thread::sleep(tick.wait);
    }
}
#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Mutex;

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
                "khaen-daemon-plan-watch-{}-{tag}-{unique}",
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

    /// 一份“有真实连接”的模型：content c0（运行期合成总线 0 槽）-> motu:0，增益 -6 dB。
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

    /// 一次写好 model.json、并把控制通道换成假引擎的 daemon 状态。
    fn state_with_engine(
        tag: &str,
        engine: &Arc<FakeEngine>,
        save_model: bool,
    ) -> (TempDir, DaemonState) {
        let dir = TempDir::new(tag);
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
        let concrete: Arc<FakeEngine> = Arc::clone(engine);
        let transport: Arc<dyn Transport> = concrete;
        let link = HostLink::with_transport(
            HostLinkConfig::rt_host("/nonexistent/khaen-plan-watch-test.sock"),
            transport,
        );
        let state = state.with_host_link(link);
        if save_model {
            state.model().save(wired_model()).expect("save model.json");
        }
        (dir, state)
    }

    /// 极短就绪窗口（启动下发在测试里不阻塞）。
    fn quick_startup_options() -> crate::startup_apply::StartupApplyOptions {
        crate::startup_apply::StartupApplyOptions {
            ready_timeout: Duration::from_millis(200),
            poll_interval: Duration::from_millis(5),
        }
    }

    /// 测试用配置：1 ms 间隔（退避上限 30 ms、冷却 5 ms、离线上限 15 ms），不真的等 1 s。
    fn quick_config() -> PlanWatchConfig {
        PlanWatchConfig::enabled().with_interval(Duration::from_millis(1))
    }

    /// 先走一遍真实的启动下发，让假引擎跑上 model 编译出来的方案（并把基准记进 state）。
    fn apply_model_at_start(state: &DaemonState) -> String {
        let outcome = crate::startup_apply::run_with(
            state,
            crate::startup_apply::ApplyOnStartConfig::enabled(),
            quick_startup_options(),
        );
        assert!(outcome.ok(), "the startup apply must succeed: {outcome:?}");
        state
            .applied_plan_graph_id()
            .expect("the applied graph_id must be recorded")
    }

    /// 假引擎（rt-host 控制通道）：按脚本报“现在跑哪份方案”，prepare/commit 走真实的两阶段形状。
    ///
    /// 关键点：commit 之后引擎自报的 graph_id 是**刚提交那份方案自己的**（从方案文件解出来），
    /// 与真 rt-host 同语义，所以“重下发之后是否收敛”由真实字节决定，不是测试写死的。
    #[derive(Debug)]
    struct FakeEngine {
        inner: Mutex<FakeEngineState>,
    }

    #[derive(Debug)]
    struct FakeEngineState {
        calls: Vec<Value>,
        /// 引擎此刻自报的 graph_id（None = 还没应用任何方案）。
        engine_graph: Option<String>,
        /// prepare 过、还没 commit 的 graph_id（rt-host 的草稿）。
        pending_graph: Option<String>,
        /// 控制通道不可达（引擎进程不在）。
        offline: bool,
        /// prepare 是否被接受（false = 准入拒绝）。
        prepare_ok: bool,
        /// 引擎运行期格式（格式守卫用）。
        sample_rate: u64,
        block_frames: u64,
        /// status 里的让位信号。
        calibration_mode: &'static str,
        test_tone_active: bool,
        reconfigure_in_flight: bool,
        /// 已生效版本（commit 回执里自增）。
        version: u64,
        /// 累计块数（rt-host status 顶层 `blocks`；引擎重启检测 T384 的判据）。
        blocks: u64,
        /// 是否在 status 里报 `blocks`（false = 模拟不报块数的旧 rt-host）。
        report_blocks: bool,
        /// 用户静音（status 的 `mute`/`silent`/`safe_mode`/`runtime_state=muted`）。
        muted: bool,
    }

    impl FakeEngine {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                inner: Mutex::new(FakeEngineState {
                    calls: Vec::new(),
                    engine_graph: None,
                    pending_graph: None,
                    offline: false,
                    prepare_ok: true,
                    sample_rate: 48_000,
                    block_frames: 128,
                    calibration_mode: "playback",
                    test_tone_active: false,
                    reconfigure_in_flight: false,
                    version: 0,
                    // 默认报一个“已经跑了一阵子”的块数：看门狗首轮看到它不会当成刚起的引擎
                    // （重启检测的用例自己 set_blocks 改）。
                    blocks: 10_000,
                    report_blocks: true,
                    muted: false,
                }),
            })
        }

        fn set_engine_graph(&self, graph_id: &str) {
            self.lock().engine_graph = Some(graph_id.to_string());
        }

        fn engine_graph(&self) -> Option<String> {
            self.lock().engine_graph.clone()
        }

        fn set_offline(&self, offline: bool) {
            self.lock().offline = offline;
        }

        fn set_prepare_ok(&self, ok: bool) {
            self.lock().prepare_ok = ok;
        }

        /// 引擎自报的累计块数（重启后从 0 重新长；T384 的单调回退判据）。
        fn set_blocks(&self, blocks: u64) {
            self.lock().blocks = blocks;
        }

        /// 让 status 不报 `blocks`（模拟不报块数的旧 rt-host；兜底判据的用例用）。
        fn set_report_blocks(&self, report: bool) {
            self.lock().report_blocks = report;
        }

        /// 用户静音态（status 里 mute/silent/safe_mode=true、runtime_state=muted）。
        fn set_muted(&self, muted: bool) {
            self.lock().muted = muted;
        }

        fn set_format(&self, sample_rate: u64, block_frames: u64) {
            let mut state = self.lock();
            state.sample_rate = sample_rate;
            state.block_frames = block_frames;
        }

        fn set_calibration_mode(&self, mode: &'static str) {
            self.lock().calibration_mode = mode;
        }

        fn set_test_tone_active(&self, active: bool) {
            self.lock().test_tone_active = active;
        }

        fn set_reconfigure_in_flight(&self, in_flight: bool) {
            self.lock().reconfigure_in_flight = in_flight;
        }

        fn calls(&self) -> Vec<Value> {
            self.lock().calls.clone()
        }

        fn count_op(&self, op: &str) -> usize {
            self.lock()
                .calls
                .iter()
                .filter(|call| call["op"].as_str() == Some(op))
                .count()
        }

        fn call_count(&self) -> usize {
            self.lock().calls.len()
        }

        fn lock(&self) -> std::sync::MutexGuard<'_, FakeEngineState> {
            self.inner.lock().expect("fake engine")
        }
    }

    /// 方案文件里的 graph_id（真 rt-host 的 prepare/commit 也是从同一份字节算出来的）。
    fn plan_graph_at(path: &str) -> String {
        let bytes = std::fs::read(path)
            .unwrap_or_else(|error| panic!("the announced plan file {path} must exist: {error}"));
        khaen_host::plan::Plan::decode(&bytes)
            .expect("the announced plan file must decode as an ABI v3 plan")
            .graph_id_hex()
    }

    impl Transport for FakeEngine {
        fn exchange(
            &self,
            request: &Value,
            _timeout: Duration,
        ) -> Result<WireReply, TransportError> {
            let mut state = self.lock();
            state.calls.push(request.clone());
            if state.offline {
                return Err(TransportError::Connect(
                    "no rt-host control socket in this test (the engine process is down)"
                        .to_string(),
                ));
            }
            match request["op"].as_str() {
                Some("status") => Ok(WireReply::Success(json!({
                    "ok": true,
                    "protocol_version": 1,
                    "runtime_state": if state.muted { "muted" } else { "running" },
                    "graph_id": state.engine_graph,
                    "actual_version": state.version,
                    // T384：累计块数（引擎重启的单调回退判据）；旧 rt-host 不报时是 null。
                    "blocks": if state.report_blocks { json!(state.blocks) } else { Value::Null },
                    "mute": state.muted,
                    "silent": state.muted,
                    "safe_mode": state.muted,
                    "age_ms": 42,
                    "format": {
                        "sample_rate": state.sample_rate,
                        "block_size": state.block_frames,
                        "channels": 2,
                        "output_channels": 2,
                    },
                    "calibration": { "mode": state.calibration_mode },
                    "speaker_test": { "active": state.test_tone_active },
                    "reconfigure": { "in_flight": state.reconfigure_in_flight },
                }))),
                Some("channels_status") => Ok(WireReply::Success(json!({
                    "ok": true,
                    "input_mode": "aes67",
                    "current": {
                        "content_channels": 1,
                        "channels": 2,
                        "sample_rate": state.sample_rate,
                        "block_frames": state.block_frames,
                        "plan_rate": state.sample_rate,
                        "aes67_channels": 1,
                    },
                    "format": {
                        "sample_rate": state.sample_rate,
                        "block_frames": state.block_frames,
                    },
                }))),
                Some("prepare") => {
                    if !state.prepare_ok {
                        return Ok(WireReply::Failure {
                            code: "admission_rejected".to_string(),
                            message: "the plan exceeds the latency budget (scripted test failure)"
                                .to_string(),
                            body: json!({ "ok": false, "error": "admission_rejected" }),
                        });
                    }
                    let path = request["plan_path"]
                        .as_str()
                        .expect("prepare must announce a plan_path");
                    let graph_id = plan_graph_at(path);
                    state.pending_graph = Some(graph_id.clone());
                    Ok(WireReply::Success(json!({
                        "ok": true,
                        "engine_token": "tok-1",
                        "planned_version": state.version + 1,
                        "graph_id": graph_id,
                        "admission": { "accepted": true, "budget": {} },
                    })))
                }
                Some("commit") => {
                    let graph_id = state
                        .pending_graph
                        .take()
                        .expect("commit without a prepared plan draft");
                    state.version = state.version.saturating_add(1);
                    state.engine_graph = Some(graph_id.clone());
                    Ok(WireReply::Success(json!({
                        "ok": true,
                        "applied_block": 7,
                        "version": state.version,
                        "all_ack": true,
                        "graph_id": graph_id,
                    })))
                }
                other => Ok(WireReply::Failure {
                    code: "unsupported".to_string(),
                    message: format!("op {other:?} is not served by this test engine"),
                    body: json!({ "ok": false, "error": "unsupported" }),
                }),
            }
        }
    }

    #[test]
    fn the_switch_and_the_interval_parse_with_fail_closed_typos() {
        for value in ["1", "on", "ON", "true", "yes", " true "] {
            assert!(
                PlanWatchConfig::parse(Some(value), None)
                    .expect("valid value")
                    .is_enabled(),
                "{value} must enable the watchdog"
            );
        }
        for value in ["0", "off", "OFF", "false", "no"] {
            assert!(
                !PlanWatchConfig::parse(Some(value), None)
                    .expect("valid value")
                    .is_enabled(),
                "{value} must disable the watchdog"
            );
        }
        // 未设置 / 空串 = 默认开启 + 默认间隔。
        let default = PlanWatchConfig::parse(None, None).expect("unset");
        assert!(default.is_enabled());
        assert_eq!(default.interval_ms(), DEFAULT_INTERVAL_MS);
        assert_eq!(
            PlanWatchConfig::parse(Some(" "), Some("  "))
                .expect("blank")
                .interval_ms(),
            DEFAULT_INTERVAL_MS
        );
        assert_eq!(
            PlanWatchConfig::parse(Some("on"), Some("250"))
                .expect("explicit interval")
                .interval_ms(),
            250
        );
        // 拼错/越界 fail-closed（不静默按默认跑，否则会让人以为开关/间隔生效了）。
        let error = PlanWatchConfig::parse(Some("maybe"), None).expect_err("typo");
        assert!(error.contains(ENV_ENABLED), "{error}");
        assert!(error.contains("maybe"), "{error}");
        let error = PlanWatchConfig::parse(None, Some("soon")).expect_err("typo");
        assert!(error.contains(ENV_INTERVAL_MS), "{error}");
        let error = PlanWatchConfig::parse(None, Some("10")).expect_err("too fast");
        assert!(error.contains(ENV_INTERVAL_MS), "{error}");
        assert!(error.contains("200"), "{error}");
        // 退避/冷却/离线上限都随间隔缩放：默认 1 s -> 30 s / 5 s / 15 s。
        assert_eq!(
            PlanWatchConfig::enabled().max_backoff(),
            Duration::from_secs(30)
        );
        assert_eq!(
            PlanWatchConfig::enabled().cooldown(),
            Duration::from_secs(5)
        );
        assert_eq!(
            PlanWatchConfig::enabled().offline_cap(),
            Duration::from_secs(15)
        );
    }

    /// 核心用例：引擎重启后 graph 变了 => 自动把最后一次成功下发的方案推回去，且**只推一次**；
    /// 之后的轮次里 graph 一致 => 一次都不再下发（不能打断实时输出）。
    #[test]
    fn an_engine_restart_is_repaired_by_repushing_the_last_plan_once() {
        let engine = FakeEngine::new();
        let (_dir, state) = state_with_engine("restart", &engine, true);
        let desired = apply_model_at_start(&state);
        assert_eq!(
            engine.engine_graph().as_deref(),
            Some(desired.as_str()),
            "the fake engine must run the plan the daemon compiled"
        );
        assert_eq!(
            state.model().version(),
            1,
            "the startup apply bumps the version"
        );
        let prepare_before = engine.count_op("prepare");
        let commit_before = engine.count_op("commit");

        // rt-host 重启：按自己的 KHAEN_PLAN 载入了一份**别的**方案（现场是 identity 直通）。
        engine.set_engine_graph("a0aaf336identityplan");

        let mut watch = WatchLoop::new(quick_config());
        let tick = watch.tick(&state, Instant::now());
        assert_eq!(tick.phase, Phase::Pushed, "{tick:?}");
        let line = tick
            .line
            .as_deref()
            .expect("a successful repush must be logged");
        assert!(line.contains("re-pushed"), "{line}");
        assert_eq!(engine.count_op("prepare"), prepare_before + 1);
        assert_eq!(engine.count_op("commit"), commit_before + 1);
        assert_eq!(
            engine.engine_graph().as_deref(),
            Some(desired.as_str()),
            "the engine must be back on the model plan"
        );
        // 重下发不是配置变更：model.json 与 config_version 都不动。
        assert_eq!(state.model().version(), 1);
        assert_eq!(
            state.applied_plan_graph_id().as_deref(),
            Some(desired.as_str())
        );

        // /api/status 如实报：引擎与 model 同源（in_sync 当场为 true）、推过一次、没有失败。
        let status = crate::status::aggregate(&state, SystemTime::now());
        assert_eq!(status["plan_watch"]["phase"], json!("pushed"));
        assert_eq!(status["plan_watch"]["in_sync"], json!(true));
        assert_eq!(status["plan_watch"]["desired_graph_id"], json!(desired));
        assert_eq!(status["plan_watch"]["pushes"], json!(1));
        assert_eq!(status["plan_watch"]["consecutive_failures"], json!(0));
        assert!(status["plan_watch"]["last_push_at"].is_string());

        // 之后（冷却走完）graph 一致 => 只探状态，绝不下发。
        let mut now = Instant::now() + Duration::from_millis(50);
        for _ in 0..5 {
            let tick = watch.tick(&state, now);
            assert_eq!(tick.phase, Phase::InSync, "{tick:?}");
            now += Duration::from_millis(50);
        }
        assert_eq!(engine.count_op("prepare"), prepare_before + 1);
        assert_eq!(engine.count_op("commit"), commit_before + 1);
    }

    /// graph_id 不变 => 不下发（连 prepare 都不发）。
    #[test]
    fn a_matching_engine_graph_never_triggers_a_push() {
        let engine = FakeEngine::new();
        let (_dir, state) = state_with_engine("in-sync", &engine, true);
        state.record_applied_plan("640bfeafmodelgraph");
        engine.set_engine_graph("640bfeafmodelgraph");

        let mut watch = WatchLoop::new(quick_config());
        let mut now = Instant::now();
        for _ in 0..5 {
            let tick = watch.tick(&state, now);
            assert_eq!(tick.phase, Phase::InSync, "{tick:?}");
            now += Duration::from_millis(50);
        }
        assert_eq!(
            engine.count_op("prepare"),
            0,
            "must never prepare when in sync"
        );
        assert_eq!(
            engine.count_op("commit"),
            0,
            "must never commit when in sync"
        );
        // 一致时唯一花掉的是 status 探测（每轮一次）。
        assert_eq!(engine.count_op("status"), 5);
        let status = crate::status::aggregate(&state, SystemTime::now());
        assert_eq!(status["plan_watch"]["in_sync"], json!(true));
        assert_eq!(status["plan_watch"]["pushes"], json!(0));
    }

    /// 下发失败：如实报错、进退避，退避窗口内不再打设备，窗口过了才重试。
    #[test]
    fn a_rejected_push_backs_off_and_reports_the_reason() {
        let engine = FakeEngine::new();
        let (_dir, state) = state_with_engine("backoff", &engine, true);
        let desired = apply_model_at_start(&state);
        engine.set_prepare_ok(false);
        engine.set_engine_graph("a0aaf336identityplan");
        let prepare_before = engine.count_op("prepare");

        // 退避要看得见：这个用例用 10 ms 间隔（退避 10 ms），1 ms 间隔的退避窗口太短。
        let mut watch =
            WatchLoop::new(PlanWatchConfig::enabled().with_interval(Duration::from_millis(10)));
        let start = Instant::now();
        let first = watch.tick(&state, start);
        assert_eq!(first.phase, Phase::Failed, "{first:?}");
        let line = first.line.as_deref().expect("a failed push must be logged");
        assert!(line.contains("admission_rejected"), "{line}");
        assert_eq!(engine.count_op("prepare"), prepare_before + 1);
        assert!(
            first.wait >= Duration::from_millis(1),
            "a failure must back off"
        );

        // 退避窗口内：只观测，不再打 prepare。
        let second = watch.tick(&state, start + Duration::from_millis(1));
        assert_ne!(second.phase, Phase::Failed, "{second:?}");
        assert_eq!(
            engine.count_op("prepare"),
            prepare_before + 1,
            "no retry inside the backoff window"
        );
        let status = crate::status::aggregate(&state, SystemTime::now());
        assert_eq!(status["plan_watch"]["phase"], json!("deferred"));
        assert_eq!(status["plan_watch"]["consecutive_failures"], json!(1));
        assert!(status["plan_watch"]["last_error"].is_string());
        assert!(status["plan_watch"]["next_attempt_in_ms"].is_number());

        // 窗口过了：重试一次（仍然失败，失败计数继续累加）。
        let third = watch.tick(&state, start + Duration::from_millis(20));
        assert_eq!(third.phase, Phase::Failed, "{third:?}");
        assert_eq!(engine.count_op("prepare"), prepare_before + 2);
        let status = crate::status::aggregate(&state, SystemTime::now());
        assert_eq!(status["plan_watch"]["consecutive_failures"], json!(2));
        assert_eq!(status["plan_watch"]["total_failures"], json!(2));
        // 从来没假装成功过：引擎还在跑别的方案。
        assert_ne!(engine.engine_graph().as_deref(), Some(desired.as_str()));
    }

    /// 引擎离线：不下发、不编译，探测按退避减速；恢复后一轮内补上。
    #[test]
    fn an_offline_engine_is_probed_with_backoff_and_never_pushed() {
        let engine = FakeEngine::new();
        let (_dir, state) = state_with_engine("offline", &engine, true);
        let desired = apply_model_at_start(&state);
        engine.set_offline(true);
        let prepare_before = engine.count_op("prepare");

        let mut watch = WatchLoop::new(quick_config());
        let start = Instant::now();
        let first = watch.tick(&state, start);
        assert_eq!(first.phase, Phase::Offline, "{first:?}");
        assert_eq!(
            first.wait,
            Duration::from_millis(1),
            "the first miss waits one interval"
        );
        let second = watch.tick(&state, start + Duration::from_millis(10));
        assert_eq!(second.phase, Phase::Offline, "{second:?}");
        assert_eq!(
            second.wait,
            Duration::from_millis(2),
            "the second miss backs off"
        );
        assert_eq!(
            engine.count_op("prepare"),
            prepare_before,
            "never push an offline engine"
        );
        let status = crate::status::aggregate(&state, SystemTime::now());
        assert_eq!(status["plan_watch"]["phase"], json!("offline"));
        assert_eq!(status["plan_watch"]["engine_online"], json!(false));

        // 引擎回来、跑的还是旧方案：下一轮立刻重下发。
        engine.set_offline(false);
        engine.set_engine_graph("a0aaf336identityplan");
        let third = watch.tick(&state, start + Duration::from_millis(20));
        assert_eq!(third.phase, Phase::Pushed, "{third:?}");
        assert_eq!(engine.engine_graph().as_deref(), Some(desired.as_str()));
    }

    /// 用户编辑在途（模型写事务）：让位，不换图；编辑结束后照常补上。
    #[test]
    fn a_user_edit_in_flight_defers_the_push() {
        let engine = FakeEngine::new();
        let (_dir, state) = state_with_engine("in-flight", &engine, true);
        apply_model_at_start(&state);
        engine.set_engine_graph("a0aaf336identityplan");
        let prepare_before = engine.count_op("prepare");

        let mut watch = WatchLoop::new(quick_config());
        let guard = state.model().begin_write();
        let tick = watch.tick(&state, Instant::now());
        assert_eq!(tick.phase, Phase::Deferred, "{tick:?}");
        let detail = tick.detail.as_deref().unwrap_or_default();
        assert!(detail.contains("in flight"), "{detail}");
        assert_eq!(engine.count_op("prepare"), prepare_before);
        drop(guard);
        assert_eq!(state.model().writes_in_flight(), 0);

        let tick = watch.tick(&state, Instant::now() + Duration::from_millis(1));
        assert_eq!(tick.phase, Phase::Pushed, "{tick:?}");
        assert_eq!(engine.count_op("prepare"), prepare_before + 1);
    }

    /// 校准测量中 / 测试音进行中 / 热重配在飞：让位（换图会打断它们），结束后照常补上。
    #[test]
    fn a_running_measurement_or_reconfigure_defers_the_push() {
        let engine = FakeEngine::new();
        let (_dir, state) = state_with_engine("busy", &engine, true);
        let desired = apply_model_at_start(&state);
        engine.set_engine_graph("a0aaf336identityplan");
        let prepare_before = engine.count_op("prepare");

        let mut watch = WatchLoop::new(quick_config());
        engine.set_calibration_mode("calibration");
        let tick = watch.tick(&state, Instant::now());
        assert_eq!(tick.phase, Phase::Deferred, "{tick:?}");
        assert!(
            tick.detail.as_deref().unwrap_or("").contains("calibration"),
            "{tick:?}"
        );
        assert_eq!(engine.count_op("prepare"), prepare_before);

        engine.set_calibration_mode("playback");
        engine.set_test_tone_active(true);
        let tick = watch.tick(&state, Instant::now() + Duration::from_millis(2));
        assert_eq!(tick.phase, Phase::Deferred, "{tick:?}");
        assert!(
            tick.detail.as_deref().unwrap_or("").contains("test tone"),
            "{tick:?}"
        );
        assert_eq!(engine.count_op("prepare"), prepare_before);

        engine.set_test_tone_active(false);
        engine.set_reconfigure_in_flight(true);
        let tick = watch.tick(&state, Instant::now() + Duration::from_millis(3));
        assert_eq!(tick.phase, Phase::Deferred, "{tick:?}");
        assert!(
            tick.detail
                .as_deref()
                .unwrap_or("")
                .contains("reconfiguration"),
            "{tick:?}"
        );
        assert_eq!(engine.count_op("prepare"), prepare_before);

        engine.set_reconfigure_in_flight(false);
        let tick = watch.tick(&state, Instant::now() + Duration::from_millis(4));
        assert_eq!(tick.phase, Phase::Pushed, "{tick:?}");
        assert_eq!(engine.engine_graph().as_deref(), Some(desired.as_str()));
    }

    /// 运行期格式变过（channels 热重配改了采样率/块长）：不推旧格式的方案，如实报 stale_plan。
    #[test]
    fn a_plan_compiled_for_another_format_is_not_repushed() {
        let engine = FakeEngine::new();
        let (_dir, state) = state_with_engine("stale", &engine, true);
        apply_model_at_start(&state);
        engine.set_engine_graph("a0aaf336identityplan");
        engine.set_format(96_000, 256);
        let prepare_before = engine.count_op("prepare");

        let mut watch = WatchLoop::new(quick_config());
        let tick = watch.tick(&state, Instant::now());
        assert_eq!(tick.phase, Phase::StalePlan, "{tick:?}");
        let detail = tick.detail.as_deref().unwrap_or_default();
        assert!(detail.contains("sample_rate"), "{detail}");
        assert!(detail.contains("block_size"), "{detail}");
        assert_eq!(
            engine.count_op("prepare"),
            prepare_before,
            "must not push a stale-format plan"
        );
        let status = crate::status::aggregate(&state, SystemTime::now());
        assert_eq!(status["plan_watch"]["phase"], json!("stale_plan"));
        assert_eq!(status["plan_watch"]["in_sync"], json!(false));
    }

    /// 启动下发**失败**过（例如 daemon 起来时 rt-host 还没起）：引擎回来且有方案要跑时，看门狗接管。
    #[test]
    fn a_failed_startup_apply_is_taken_over_by_the_watchdog() {
        let engine = FakeEngine::new();
        let (_dir, state) = state_with_engine("takeover", &engine, true);
        engine.set_prepare_ok(false);
        let outcome = crate::startup_apply::run_with(
            &state,
            crate::startup_apply::ApplyOnStartConfig::enabled(),
            quick_startup_options(),
        );
        assert!(
            matches!(
                outcome,
                crate::startup_apply::StartupApplyOutcome::Failed { .. }
            ),
            "the startup apply must fail in this script: {outcome:?}"
        );
        assert_eq!(state.applied_plan_graph_id(), None);

        // 引擎在跑一份别的方案（现场：identity 直通）。
        engine.set_prepare_ok(true);
        engine.set_engine_graph("a0aaf336identityplan");
        let mut watch = WatchLoop::new(quick_config());
        let tick = watch.tick(&state, Instant::now());
        assert_eq!(tick.phase, Phase::Pushed, "{tick:?}");
        let desired = state
            .applied_plan_graph_id()
            .expect("the takeover apply must record the new baseline");
        assert_eq!(engine.engine_graph().as_deref(), Some(desired.as_str()));
        // 接管走的是启动下发同一条链：会落 model.json 并把版本 +1（一次真实的重新下发）。
        assert_eq!(state.model().version(), 1);
    }

    /// 启动下发**主动跳过**（没有 model.json）：不归看门狗管，一个控制请求都不多发。
    #[test]
    fn a_skipped_startup_apply_is_not_taken_over() {
        let engine = FakeEngine::new();
        let (_dir, state) = state_with_engine("skipped", &engine, false);
        assert!(!state.model().snapshot().exists);
        let outcome = crate::startup_apply::run_with(
            &state,
            crate::startup_apply::ApplyOnStartConfig::enabled(),
            quick_startup_options(),
        );
        assert!(
            matches!(
                outcome,
                crate::startup_apply::StartupApplyOutcome::Skipped { .. }
            ),
            "a missing model.json must be a skip, not a failure: {outcome:?}"
        );
        let calls_before = engine.call_count();

        engine.set_engine_graph("a0aaf336identityplan");
        let mut watch = WatchLoop::new(quick_config());
        let tick = watch.tick(&state, Instant::now());
        assert_eq!(tick.phase, Phase::Waiting, "{tick:?}");
        // 只多了一次 status 探测：没有编译、没有 prepare/commit、也没有写 model.json。
        assert_eq!(engine.count_op("prepare"), 0);
        assert_eq!(engine.count_op("commit"), 0);
        assert!(
            engine.call_count() <= calls_before + 1,
            "{:?}",
            engine.calls()
        );
        assert!(!state.model().path().exists());
    }

    /// 开关关闭：一次控制请求都不发。
    #[test]
    fn the_disabled_switch_never_touches_the_control_channel() {
        let engine = FakeEngine::new();
        let (_dir, state) = state_with_engine("disabled", &engine, true);
        engine.set_engine_graph("a0aaf336identityplan");
        let mut watch =
            WatchLoop::new(PlanWatchConfig::disabled().with_interval(Duration::from_millis(1)));
        let tick = watch.tick(&state, Instant::now());
        assert_eq!(tick.phase, Phase::Disabled, "{tick:?}");
        assert_eq!(
            engine.call_count(),
            0,
            "the disabled switch must not poll the engine"
        );
        let status = crate::status::aggregate(&state, SystemTime::now());
        assert_eq!(status["plan_watch"]["enabled"], json!(false));
        assert_eq!(status["plan_watch"]["phase"], json!("disabled"));
    }

    /// 进程内引擎目标：没有“引擎进程重启”这回事，如实报 unsupported。
    #[test]
    fn the_process_target_reports_unsupported_instead_of_pretending() {
        let engine = FakeEngine::new();
        let (_dir, state) = state_with_engine("process", &engine, true);
        let state = state.with_host_link(HostLink::process());
        let mut watch = WatchLoop::new(quick_config());
        let tick = watch.tick(&state, Instant::now());
        assert_eq!(tick.phase, Phase::Unsupported, "{tick:?}");
        let status = crate::status::aggregate(&state, SystemTime::now());
        assert_eq!(status["plan_watch"]["phase"], json!("unsupported"));
        assert_eq!(status["plan_watch"]["in_sync"], json!(false));
    }

    /// /api/status.plan_watch 在还没跑过时如实说“还没跑”，不编 in_sync。
    #[test]
    fn the_status_says_not_started_until_the_watchdog_runs() {
        let engine = FakeEngine::new();
        let (_dir, state) = state_with_engine("not-started", &engine, true);
        let status = crate::status::aggregate(&state, SystemTime::now());
        assert_eq!(status["plan_watch"]["phase"], json!("not_started"));
        assert_eq!(status["plan_watch"]["in_sync"], json!(false));
        assert!(status["plan_watch"]["enabled"].is_null());
        assert!(status["plan_watch"]["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("has not run a check yet"));
    }

    // -----------------------------------------------------------------------
    // T384：引擎重启检测与强制重推（2026-12-14 N150 真机：restart khaen-rt-host 之后
    // graph_id 不变、引擎停在 fail-closed 的 muted，看门狗判 in_sync 就不再下发）
    // -----------------------------------------------------------------------

    /// T384 ①：graph_id 一模一样、但引擎累计块数回退（rt-host 重启后从同一份 KHAEN_PLAN 载入）
    /// ⇒ 仍强制重推一次；同一代重启**只推一次**，之后的轮次只探测。
    #[test]
    fn a_restarted_engine_on_the_same_graph_is_repushed_exactly_once() {
        let engine = FakeEngine::new();
        let (_dir, state) = state_with_engine("same-graph-restart", &engine, true);
        let desired = apply_model_at_start(&state);
        engine.set_blocks(100_000);
        let prepare_before = engine.count_op("prepare");
        let commit_before = engine.count_op("commit");

        let mut watch = WatchLoop::new(quick_config());
        let start = Instant::now();
        let first = watch.tick(&state, start);
        assert_eq!(first.phase, Phase::InSync, "{first:?}");
        assert_eq!(engine.count_op("prepare"), prepare_before);

        // systemctl restart khaen-rt-host：从同一份 KHAEN_PLAN 载入 ⇒ graph_id 不变、块数归零。
        engine.set_engine_graph(&desired);
        engine.set_blocks(3);
        let tick = watch.tick(&state, start + Duration::from_millis(10));
        assert_eq!(tick.phase, Phase::Pushed, "{tick:?}");
        let line = tick
            .line
            .as_deref()
            .expect("a forced re-push must be logged");
        assert!(
            line.contains("engine restarted (blocks reset 100000->3)"),
            "{line}"
        );
        assert!(
            line.contains("forcing a re-push of the same graph"),
            "{line}"
        );
        assert_eq!(engine.count_op("prepare"), prepare_before + 1);
        assert_eq!(engine.count_op("commit"), commit_before + 1);
        assert_eq!(
            engine.engine_graph().as_deref(),
            Some(desired.as_str()),
            "the engine must still run the same plan"
        );

        // 同一代重启只推一次：块数没再回退 ⇒ 后续轮次只探测、不下发。
        let mut now = start + Duration::from_millis(20);
        for _ in 0..5 {
            let tick = watch.tick(&state, now);
            assert_eq!(tick.phase, Phase::InSync, "{tick:?}");
            now += Duration::from_millis(50);
        }
        assert_eq!(engine.count_op("prepare"), prepare_before + 1);
        assert_eq!(engine.count_op("commit"), commit_before + 1);

        // /api/status 如实报：一致、推过一次、检出一次引擎重启、其中一次是重启强制推。
        let status = crate::status::aggregate(&state, SystemTime::now());
        assert_eq!(status["plan_watch"]["in_sync"], json!(true));
        assert_eq!(status["plan_watch"]["pushes"], json!(1));
        assert_eq!(status["plan_watch"]["engine_restarts"], json!(1));
        assert_eq!(status["plan_watch"]["restart_pushes"], json!(1));
        assert_eq!(status["plan_watch"]["consecutive_failures"], json!(0));
    }

    /// T384 ②（回归）：graph 一致且累计块数**单调增长** ⇒ 一次都不推（不能打断实时输出）。
    #[test]
    fn a_growing_block_counter_on_the_same_graph_is_never_pushed() {
        let engine = FakeEngine::new();
        let (_dir, state) = state_with_engine("growing-blocks", &engine, true);
        let desired = apply_model_at_start(&state);
        engine.set_blocks(10_000);
        let prepare_before = engine.count_op("prepare");

        let mut watch = WatchLoop::new(quick_config());
        let mut now = Instant::now();
        for blocks in [10_000u64, 10_100, 10_250, 10_400, 11_000, 15_000] {
            engine.set_blocks(blocks);
            let tick = watch.tick(&state, now);
            assert_eq!(tick.phase, Phase::InSync, "blocks={blocks}: {tick:?}");
            now += Duration::from_millis(50);
        }
        assert_eq!(
            engine.count_op("prepare"),
            prepare_before,
            "a growing block counter must never trigger a push"
        );
        assert_eq!(engine.engine_graph().as_deref(), Some(desired.as_str()));
        let status = crate::status::aggregate(&state, SystemTime::now());
        assert_eq!(status["plan_watch"]["engine_restarts"], json!(0));
        assert_eq!(status["plan_watch"]["restart_pushes"], json!(0));
        assert_eq!(status["plan_watch"]["pushes"], json!(0));
    }

    /// T384 ③：引擎正常启动（累计块数从 0 开始）⇒ 首次观测就强制重推一次；块数随后增长不再推。
    #[test]
    fn a_freshly_started_engine_is_repushed_on_first_sight() {
        let engine = FakeEngine::new();
        let (_dir, state) = state_with_engine("fresh-engine", &engine, true);
        let desired = apply_model_at_start(&state);
        engine.set_blocks(0);
        let prepare_before = engine.count_op("prepare");

        let mut watch = WatchLoop::new(quick_config());
        let start = Instant::now();
        let tick = watch.tick(&state, start);
        assert_eq!(tick.phase, Phase::Pushed, "{tick:?}");
        let line = tick
            .line
            .as_deref()
            .expect("a forced re-push must be logged");
        assert!(
            line.contains("a freshly started engine reported blocks=0"),
            "{line}"
        );
        assert!(
            line.contains("forcing a re-push of the same graph"),
            "{line}"
        );
        assert_eq!(engine.count_op("prepare"), prepare_before + 1);

        // 引擎开始跑块：块数增长不是重启，不再推（“刚起”只在首次观测成立）。
        let mut now = start + Duration::from_millis(20);
        for blocks in [1u64, 2, 40, 400] {
            engine.set_blocks(blocks);
            let tick = watch.tick(&state, now);
            assert_eq!(tick.phase, Phase::InSync, "blocks={blocks}: {tick:?}");
            now += Duration::from_millis(50);
        }
        assert_eq!(engine.count_op("prepare"), prepare_before + 1);
        assert_eq!(engine.engine_graph().as_deref(), Some(desired.as_str()));
        let status = crate::status::aggregate(&state, SystemTime::now());
        assert_eq!(status["plan_watch"]["engine_restarts"], json!(1));
        assert_eq!(status["plan_watch"]["restart_pushes"], json!(1));
    }

    /// T384 ④：强制重推失败 ⇒ 错误如实记录、退避后仍会重试（不放弃），退避不超过上限；
    /// 引擎恢复接收后推成功，这一代重启才算了结。
    #[test]
    fn a_failed_restart_repush_is_retried_after_the_backoff() {
        let engine = FakeEngine::new();
        let (_dir, state) = state_with_engine("restart-push-fails", &engine, true);
        let desired = apply_model_at_start(&state);
        engine.set_blocks(100_000);
        // 退避要看得见：这个用例用 10 ms 间隔（退避 10/20/40 ms）。
        let mut watch =
            WatchLoop::new(PlanWatchConfig::enabled().with_interval(Duration::from_millis(10)));
        let start = Instant::now();
        let first = watch.tick(&state, start);
        assert_eq!(first.phase, Phase::InSync, "{first:?}");

        // 引擎重启（块数回退）+ 引擎拒收 prepare。
        engine.set_prepare_ok(false);
        engine.set_blocks(4);
        let prepare_before = engine.count_op("prepare");
        let failed = watch.tick(&state, start + Duration::from_millis(10));
        assert_eq!(failed.phase, Phase::Failed, "{failed:?}");
        let line = failed
            .line
            .as_deref()
            .expect("a failed push must be logged");
        assert!(line.contains("blocks reset 100000->4"), "{line}");
        assert!(line.contains("admission_rejected"), "{line}");
        assert!(
            failed.wait <= watch.config().max_backoff(),
            "the backoff must stay within its cap: {failed:?}"
        );
        assert_eq!(engine.count_op("prepare"), prepare_before + 1);
        let status = crate::status::aggregate(&state, SystemTime::now());
        assert_eq!(status["plan_watch"]["consecutive_failures"], json!(1));
        assert_eq!(status["plan_watch"]["engine_restarts"], json!(1));
        assert_eq!(status["plan_watch"]["restart_pushes"], json!(0));
        assert!(status["plan_watch"]["last_error"].is_string());

        // 退避窗口内：只观测，不再打设备。
        let deferred = watch.tick(&state, start + Duration::from_millis(15));
        assert_eq!(deferred.phase, Phase::Deferred, "{deferred:?}");
        assert_eq!(engine.count_op("prepare"), prepare_before + 1);

        // 窗口过了：仍然重试（失败计数继续累加，不放弃）。
        let again = watch.tick(&state, start + Duration::from_millis(40));
        assert_eq!(again.phase, Phase::Failed, "{again:?}");
        assert_eq!(engine.count_op("prepare"), prepare_before + 2);
        let status = crate::status::aggregate(&state, SystemTime::now());
        assert_eq!(status["plan_watch"]["consecutive_failures"], json!(2));

        // 引擎恢复接收：下一次重试成功，之后这一代重启不再推。
        engine.set_prepare_ok(true);
        let pushed = watch.tick(&state, start + Duration::from_millis(200));
        assert_eq!(pushed.phase, Phase::Pushed, "{pushed:?}");
        assert_eq!(engine.engine_graph().as_deref(), Some(desired.as_str()));
        let tick = watch.tick(&state, start + Duration::from_millis(300));
        assert_eq!(tick.phase, Phase::InSync, "{tick:?}");
        let status = crate::status::aggregate(&state, SystemTime::now());
        assert_eq!(status["plan_watch"]["restart_pushes"], json!(1));
        assert_eq!(status["plan_watch"]["consecutive_failures"], json!(0));
    }

    /// T384 ⑤：用户静音态（mute=true / runtime_state=muted）下**不跳过**强制重推——重推是安全的
    /// （输出仍静音），跳过只会让引擎一直停在 fail-closed 的 muted。
    #[test]
    fn a_user_muted_engine_still_gets_the_restart_repush() {
        let engine = FakeEngine::new();
        let (_dir, state) = state_with_engine("muted-restart", &engine, true);
        let desired = apply_model_at_start(&state);
        engine.set_blocks(50_000);
        engine.set_muted(true);
        let prepare_before = engine.count_op("prepare");
        let commit_before = engine.count_op("commit");

        let mut watch = WatchLoop::new(quick_config());
        let start = Instant::now();
        let first = watch.tick(&state, start);
        assert_eq!(
            first.phase,
            Phase::InSync,
            "a muted engine that did not restart stays in sync: {first:?}"
        );
        assert_eq!(engine.count_op("prepare"), prepare_before);

        // rt-host 重启：块数归零、graph 相同、用户静音仍在。
        engine.set_engine_graph(&desired);
        engine.set_blocks(0);
        let tick = watch.tick(&state, start + Duration::from_millis(10));
        assert_eq!(
            tick.phase,
            Phase::Pushed,
            "mute=true must not skip the restart re-push: {tick:?}"
        );
        let line = tick.line.as_deref().unwrap_or_default();
        assert!(
            line.contains("forcing a re-push of the same graph"),
            "{line}"
        );
        assert_eq!(engine.count_op("prepare"), prepare_before + 1);
        assert_eq!(engine.count_op("commit"), commit_before + 1);
        assert_eq!(engine.engine_graph().as_deref(), Some(desired.as_str()));
    }

    /// T384 ⑥（兜底）：引擎不报 `blocks`（旧 rt-host）时，用“控制链路连续断过 2 轮以上又回来”
    /// 判引擎重启，恢复后强制重推一次；单轮瞬时超时不算。
    #[test]
    fn an_engine_without_a_block_counter_is_repushed_after_a_link_gap() {
        let engine = FakeEngine::new();
        let (_dir, state) = state_with_engine("no-blocks", &engine, true);
        let desired = apply_model_at_start(&state);
        engine.set_blocks(50_000);
        engine.set_report_blocks(false);
        let prepare_before = engine.count_op("prepare");

        let mut watch = WatchLoop::new(quick_config());
        let start = Instant::now();
        assert_eq!(watch.tick(&state, start).phase, Phase::InSync);

        // 一次瞬时超时（1 轮离线）：不算“引擎进程不在过”，不推。
        engine.set_offline(true);
        assert_eq!(
            watch.tick(&state, start + Duration::from_millis(10)).phase,
            Phase::Offline
        );
        engine.set_offline(false);
        let tick = watch.tick(&state, start + Duration::from_millis(20));
        assert_eq!(tick.phase, Phase::InSync, "{tick:?}");
        assert_eq!(engine.count_op("prepare"), prepare_before);

        // rt-host 重启：控制链路断了 2 轮以上再回来（graph 相同、不报块数）。
        engine.set_offline(true);
        assert_eq!(
            watch.tick(&state, start + Duration::from_millis(30)).phase,
            Phase::Offline
        );
        assert_eq!(
            watch.tick(&state, start + Duration::from_millis(40)).phase,
            Phase::Offline
        );
        engine.set_offline(false);
        let tick = watch.tick(&state, start + Duration::from_millis(50));
        assert_eq!(tick.phase, Phase::Pushed, "{tick:?}");
        let line = tick.line.as_deref().unwrap_or_default();
        assert!(
            line.contains("the control link was down for 2 polls"),
            "{line}"
        );
        assert!(
            line.contains("forcing a re-push of the same graph"),
            "{line}"
        );
        assert_eq!(engine.count_op("prepare"), prepare_before + 1);

        // 只推一次：链路稳定后回到 in_sync。
        let tick = watch.tick(&state, start + Duration::from_millis(100));
        assert_eq!(tick.phase, Phase::InSync, "{tick:?}");
        assert_eq!(engine.count_op("prepare"), prepare_before + 1);
        assert_eq!(engine.engine_graph().as_deref(), Some(desired.as_str()));
    }

    /// T474：看门狗重推 plan 必须与合并/回滚 FLOW_LOCK 串行，不能在持锁的 HTTP merged apply
    /// prepare 与 commit 之间抢走 engine_token 草稿；被持锁阻塞期间不得发出任何 prepare。
    #[test]
    fn plan_watch_repush_waits_for_the_calibration_flow_lock_before_preparing() {
        let engine = FakeEngine::new();
        let (_dir, state) = state_with_engine("repush-flow-lock", &engine, true);
        let desired = apply_model_at_start(&state);
        let record = state
            .plans()
            .plan_by_graph_id(&desired)
            .expect("the startup plan must be recorded in the plan store");
        let prepare_before = engine.count_op("prepare");
        let commit_before = engine.count_op("commit");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let guard = runtime.block_on(crate::calibration::merged_rollback::lock_flow());
        std::thread::scope(|scope| {
            let handle = scope.spawn(|| crate::model::repush_plan(&state, &record));
            std::thread::sleep(Duration::from_millis(200));
            assert_eq!(
                engine.count_op("prepare"),
                prepare_before,
                "T474: plan_watch repush must wait for FLOW_LOCK before preparing"
            );
            drop(guard);
            let repushed = handle
                .join()
                .expect("repush thread")
                .expect("repush_plan must succeed after FLOW_LOCK is released");
            assert_eq!(repushed.graph_id, desired);
        });
        assert_eq!(engine.count_op("prepare"), prepare_before + 1);
        assert_eq!(engine.count_op("commit"), commit_before + 1);
        assert_eq!(engine.engine_graph().as_deref(), Some(desired.as_str()));
    }
}
