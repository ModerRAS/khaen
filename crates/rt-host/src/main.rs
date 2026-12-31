#![recursion_limit = "256"]
//! khaen 实时主机进程：AES67 RTP 输入 → 方案图 → ALSA 播放。
//!
//! 这个进程是**验证工具 + 实时数据面**，不是最终形态：
//! - 它独占音频设备（ALSA PCM），**不要**和 MOTU keeper / prod_bridge / aplay 同时跑；
//! - 设备监督器的生产装配留到与 daemon 的联动（后续），本进程默认
//!   `SupervisorOptions::enabled = false`（状态如实为 absent，不假装断言过速率）；
//! - 方案切换：启动时读一次方案文件（`KHAEN_PLAN`）；运行期可经 Unix socket 控制通道
//!   （已实现服务端：status/mute/prepare/commit/abort/coeff/inspect/surface/rollback/format；
//!   校准 cal_*；M3b 热重配 channels_status/prepare/commit/abort）
//!   在块边界换图/静音。daemon 侧的代理客户端（把 REST 转发成本协议）尚未实现；
//!   在它接上之前，daemon 的 `/api/*` 仍只作用于 daemon 自己的控制面副本，不代表已作用于本进程。
//! - 采样率回读：打开 PCM 前后回读 `/proc/asound/.../hw_params` 的 `rate:`；若与方案速率
//!   不一致（例如 MOTU 被外部改到 192 kHz），fail-closed 不播放、关掉设备并按退避重试，
//!   状态文件记录 `last_device_error`（不带着错速播放，也不退出进程）。回读依赖 `hw:`
//!   直连设备名；`default`/`plughw:` 读不到时只打印 unknown，不假装断言成功。
//! - 状态里的速率回读：控制通道 `status` 的 `device_rate`/`rate_asserted` 在没有设备
//!   监督器接线时，由**控制线程**限频（≤1 次/秒）只读 `/proc/asound` 补齐——
//!   `card<N>/pcm<D>p/sub0/hw_params` 的 `rate:` 优先、`card<N>/stream0` 的
//!   `Momentary freq = N Hz` 兜底；读不到就是 `null`/`false` + `reasons.device_rate` 与
//!   `rate_readback`（来源/节点/原因），不编数值。读到但与方案速率不一致时给
//!   `rate_mismatch {device, plan}` 并打一行非 RT 日志。**RT 块路径一行未加**。
//!
//! # 声卡掉线不退出
//!
//! 声卡被拔掉/重新枚举（ALSA 写 `alsa pcm disconnected`）或启动时不在位时，进程**不退出**：
//! 关闭 PCM 句柄、进入 fail-closed 的 `absent` 状态（不输出、状态文件 `safe=true`），按固定
//! 退避（2 s 起、翻倍、封顶 5 s，日志每 10 次尝试限频一条）用 `Runtime::open_device` 重开；
//! 恢复后重建输入抖动缓冲（重新预填）、显式清除设备丢失故障、当前方案 version/graph_id 保持
//! 不变，块计数继续增长回到 running。设备缺失永不导致退出；只有配置/方案准入类错误与无法
//! 恢复的内部错误才退出（稳定退出码）。
//!
//! # 跨进程控制通道
//!
//! 进程内跑契约 B 的行 JSON 服务端（`control` 模块）：Unix domain socket，一行 JSON 请求 /
//! 一行 JSON 响应，每连接一个处理线程；路径取 `KHAEN_CONTROL_SOCKET`（默认
//! `/run/khaen/rt-host.sock`），`KHAEN_CONTROL=off` 关闭。控制线程**不直接碰 Runtime**：
//! 静音/换图通过 mpsc 命令交给块线程、在块边界执行并回一次性 ack；status 读块线程发布的
//! 状态快照（附 `age_ms`/`stale`），不阻塞块线程。`Runtime::run_block` 一行未改。
//!
//! 如实边界：
//! - 控制通道起不来（路径不可写/已被占用等）只打印原因、数据面继续跑，**不退出进程**；
//! - `format` 只改控制面的编译格式（commit 如实报 `device_restart_required=true` /
//!   `pcm_reconfigured=false`）；真正换数据面格式/通道/AES67 映射走 M3b 热重配：
//!   `channels_prepare`（校验 + 只读设备探测 + token/diff）→ `channels_commit`（块边界静音、
//!   关旧 PCM、重开新 hw params、重建收包/输入抖动环/引擎、hw 回读校验、恢复；失败按旧配置
//!   回滚并如实报 `rolled_back`），进程/PID 不变、块计数连续、实测 `gap_ms` 上报；
//!   格式不匹配的方案 commit 仍回 `not_applied`，不会把不匹配的图塞进引擎；
//! - 传输层不做认证（本机可信连接，socket 权限由部署/umask 决定）；跨机/多用户部署需要另外的
//!   鉴权层，不在本任务；
//! - 设备缺失（absent）时控制通道照常响应 status，mute/commit 仍受理，图在恢复出块后的
//!   第一个块边界生效（如实上报 `applied_block`）。
//!
//! # 热重配（M3b，进程/PID 不变）
//!
//! `channels_status/prepare/commit/abort`（同一控制通道）把"换通道数/采样率/AES67 组播-端口-PT-
//! 映射/抖动水位"变成可回滚的两阶段操作：prepare 在控制线程校验（映射长度 = AES67 RTP 通道数、
//! 槽位 < 输出通道且单射、PT 96..=127、速率属支持集合、准入、只读读 `/proc/asound` 探测）并返回
//! token + planned generation + diff；commit 经命令通道交给块线程，在块边界执行：安全静音 → 关旧
//! PCM → 按新配置重开设备、重建 AES67 收包线程（端口/组播变化时）与输入抖动环、引擎格式变化时
//! 重建 SlotEngine（旧图丢弃，如实报 `graph_dropped`）→ 回读 hw rate/channels 校验 → 恢复用户静音。
//! 任何一步失败都按旧配置回滚（`rolled_back` 如实说明、`generation` 不前进、设备恢复不了就保持
//! fail-closed absent 并继续退避重开）；与进程内校准模式互斥（校准中 commit -> `cal_busy`，
//! 重配中 cal_enter -> `reconfiguring`）。实测 `gap_ms` 是"静音到恢复"的控制窗口，**不是声学空档**；
//! 目标参考 ≤2 s，不设硬上限（真机数值 NOT_RUN，见交接）。
//!
//! # 环境变量
//!
//! | 变量 | 默认 | 含义 |
//! | --- | --- | --- |
//! | `KHAEN_ALSA_DEVICE` | `default` | ALSA PCM 设备名（例如 `hw:MOTU,0`） |
//! | `KHAEN_SAMPLE_RATE` | `48000` | 方案/媒体采样率（唯一事实来源） |
//! | `KHAEN_BLOCK_FRAMES` | `128` | 块长（帧） |
//! | `KHAEN_BUFFER_PERIODS` | `4` | ALSA 缓冲 period 数（2..=8；`buffer_frames = periods × block_frames`；2 = 低延迟双缓冲，设备接受度需实测） |
//! | `KHAEN_CHANNELS` | `2` | 输出通道数 |
//! | `KHAEN_AES67_GROUP` | `239.69.0.1` | AES67 组播地址 |
//! | `KHAEN_AES67_PORT` | `5004` | RTP 目的端口 |
//! | `KHAEN_AES67_PAYLOAD_TYPE` | `96` | 期望的 RTP 动态 payload type（96..=127） |
//! | `KHAEN_AES67_CHANNELS` | `2` | RTP 流声道数 |
//! | `KHAEN_AES67_MAP` | `0,1` | RTP 声道 → 输出声道位置（逗号分隔，长度必须等于 RTP 声道数） |
//! | `KHAEN_AES67_SDP` | 未设置 | 单流参数改从 SDP 文件读取（与标量 AES67 env 冲突 fail-closed） |
//! | `KHAEN_AES67_ADDITIONAL_STREAMS` | 未设置 | 额外 AES67 流的 JSON 数组（旧多流配置；与 `KHAEN_AES67_INPUT_FILE` 互斥） |
//! | `KHAEN_AES67_INPUT_FILE` | 未设置 | 完整多流设置文件（`khaen-aes67-input/v1`；daemon 的「AES67 输入」页写入，优先级最高） |
//! | `KHAEN_JITTER_FRAMES` | `192` | 首块预填抖动水位（媒体帧；192 = 4 ms @48k，只是自适应起点；0 = 不预填） |
//! | `KHAEN_JITTER_MIN_FRAMES` | `0`（= 一块） | 自适应输入缓冲**目标下限**（媒体帧）：目标不会被下调到它以下，初始目标低于它会被夹到它；0 = 不设（按一块）；须为 0 或 `block_frames..=1536`，实际还会被该流环上限夹取（有效值见状态 `input_buffers`） |
//! | `KHAEN_PLAN` | 未设置 | 方案文件路径（ABI v3）；未设置时按 `KHAEN_UNLOADED` 策略运行 |
//! | `KHAEN_UNLOADED` | `silence` | 未加载方案时的策略：`silence`（fail-closed）或 `passthrough` |
//! | `KHAEN_START_MUTED` | `1` | 启动后立即请求用户软件静音（1/true/on）；`0` 才允许启动即输出 |
//! | `KHAEN_RUN_SECONDS` | `0` | 按块数换算的运行秒数；0 = 一直跑（Ctrl-C 结束）。设备缺失期间块不增长，进程保持运行 |
//! | `KHAEN_STATS_EVERY_BLOCKS` | `4000` | 每 N 块打印一次统计并轮询设备监督器（0 = 不打印） |
//! | `KHAEN_STATUS_FILE` | 未设置 | 状态 JSON 落盘路径（每统计周期与设备状态变化时原子替换；soak 无人值守时用来取证） |
//! | `KHAEN_CONTROL` | `on` | 控制通道开关：`off`/`0`/`false` 关闭；其它非法值按配置错误退出 2 |
//! | `KHAEN_CONTROL_SOCKET` | `/run/khaen/rt-host.sock` | 控制通道 Unix socket 路径 |
//!
//! # 状态文件字段（schema 仍是 `khaen-rt-status/v1`，均为向后兼容的纯增量）
//!
//! 原有字段不变；新增：`device_state`（`present`/`absent`）、`absent_since`（本次缺失起点，
//! 进程内单调毫秒，present 为 `null`）、`reopen_attempts`（本次缺失期间的重开次数）、
//! `last_device_error`（最近一次设备错误文本或 `null`）。设备缺失期间 `safe` 恒为 `true`。
//! M3b 新增：`format`（数据面块长/速率/通道）与 `reconfigure`（`generation`、`last_gap_ms`、
//! `last_result`、`in_flight`）。
//! 延迟组成新增：顶层可选 `latency` 对象（`source` / `sample_rate_hz` /
//! `input_streams_considered` / `input_jitter_target_frames` / `asrc_target_fill_frames` /
//! `asrc_output_delay_frames` / `block_frames` / `device_buffer_frames` / `reasons`）。
//! 数值全部来自 rt-host **实际构造的运行时配置**（抖动环目标、ASRC 目标水位与重采样器群延迟、
//! 块长、输出设备请求的缓冲 period 数），是配置值而非实测延迟；`device_buffer_frames` 是
//! `requested_buffer_periods() * device.block_frames` 的请求值（ALSA 实际缓冲 `>=` 它，当前
//! 后端接口不暴露回读值），取不到时给 `null` 并在 `reasons` 说明原因。
//!
//! # 退出码
//!
//! 0 = 正常跑完（`KHAEN_RUN_SECONDS` 到点）；1 = 运行期不可恢复错误（带稳定错误码）；
//! 2 = 配置/环境错误（含方案文件读取/ABI 错误）。**设备缺失/掉线永不退出**。
//!
//! `--version` / `-V` 与 `--help` / `-h`：打印后退出 **0**，不启动数据面（不打开 ALSA、不起线程）；
//! 不认识的参数退出 **2**（二进制必须能"问一句就走"，绝不能一边挂着启动一边当版本探测）。
//!
//! # 实时约束说明（重要）
//!
//! `Runtime::run_block` 本身是零分配/无锁/无 IO 的；但本验证工具的**主循环**等于块线程：
//! 每 `KHAEN_STATS_EVERY_BLOCKS` 块会打印统计并轮询设备监督器（sysfs/命令 = IO），每个块前方
//! 用 try_recv 处理控制命令（无锁等待）、按统计周期克隆状态快照发布。
//! 控制通道把"重活"（读方案、解码、准入、图编译、surface 补丁）放在控制线程，但**命令执行与
//! 状态采集仍在块线程**上（这是验证工具的让步）；**生产形态必须把监控移到独立线程/进程**，
//! 这一点在 `docs/DESIGN.md` 的线程模型里明确写着，不在这里假装满足 RT 认证。
//!
//! # 平台说明
//!
//! 除 `AlsaPcm` 外，本文件的配置解析/状态文件/设备监督循环/控制协议核心都在 `app` /
//! `recovery` / `control` 模块里、与平台无关地编译，这样 Windows 上 `cargo clippy`/测试期
//! 就能检查这些逻辑的**类型正确性**；Unix socket 传输是 `cfg(unix)` 的（Windows 无传输实现，
//! 控制核心与内存双工/回环夹具仍参与测试）。运行期仍需要 Linux + ALSA 才能出声；
//! Windows 只打一条说明并退出 2。
/// 进程入口：**先看参数**，再决定是否真的启动数据面。
///
/// 为什么参数必须排在最前面（2026-12-13 实测）：`khaen-daemon --version` 曾经不被识别，
/// 于是继续走启动流程、挂在监听端口上永不退出；设备上留下一个残留进程，部署门禁扫进程时把它
/// 当成"正在提供服务的进程"而假红。本进程同样处理：`--version` / `--help` 打印后 **exit 0**，
/// 不打开 ALSA、不起收包线程、不建控制 socket；不认识的参数 exit 2（宁可不启动）。
fn main() -> std::process::ExitCode {
    let argv: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    if let Some(code) = cli::early_exit(&argv) {
        return std::process::ExitCode::from(u8::try_from(code).unwrap_or(2));
    }
    platform_main()
}

#[cfg(target_os = "linux")]
fn platform_main() -> std::process::ExitCode {
    app::run::<khaen_host::alsa_backend::AlsaPcm>()
}

#[cfg(not(target_os = "linux"))]
fn platform_main() -> std::process::ExitCode {
    eprintln!(
        "khaen-rt-host requires Linux ALSA; this build is a compile-only stub. \
         Use the Linux release artifact on the target machine."
    );
    std::process::ExitCode::from(2)
}

// ---------------------------------------------------------------------------
// 静音/运行态审计
// ---------------------------------------------------------------------------

/// 审计出口类型：生产恒为 `None`（只打 stdout，systemd 收进 journal）；测试注入 sink。
pub(crate) type MuteAuditSink = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

/// 测试注入审计出口（`--self-test` 之外不真打 stdout 断言）。
#[cfg(test)]
pub(crate) fn set_mute_audit_sink(sink: Option<MuteAuditSink>) {
    *AUDIT_SINK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = sink;
}

#[cfg(test)]
static AUDIT_SINK: std::sync::Mutex<Option<MuteAuditSink>> = std::sync::Mutex::new(None);

#[cfg(test)]
fn audit_sink() -> Option<MuteAuditSink> {
    AUDIT_SINK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

#[cfg(not(test))]
fn audit_sink() -> Option<MuteAuditSink> {
    None
}

/// 打一条静音/安全状态审计行：**只在状态真的变化时**调用，避免每次轮询刷屏。
///
/// 为什么需要（2026-12-13 用户实测）：点网页「保存并重启」后没声音、之后解除静音也像没反应；
/// 带外只能看到 status 里的值又变回 true，翻 journal 无法确定是谁改的（候选：启动 fail-closed
/// 静音、daemon 轮询强制静音、某次 commit、校准）。这里给每个真实调用点一个稳定 `source`：
/// `startup` / `control:mute` / `commit_mode` / `calibration` / `channels_commit` /
/// `safety:fault` / `safety:recover`。查法：`journalctl -u khaen-rt-host | grep mute-audit`。
///
/// 格式固定（机器可判）：`mute-audit source=<s> from=<true|false|unknown> to=<...> reason=<...>`。
/// `from=unknown` 表示"改之前的值拿不到" —— 不许编。
pub(crate) fn mute_audit(
    source: &str,
    from: Option<bool>,
    to: Option<bool>,
    reason: &str,
    extra: &[(&str, String)],
) {
    // 只记真的变化：调用方通常已用回执的 idempotent 判过，这里再兜一道（幂等不记）。
    if from.is_some() && from == to {
        return;
    }
    fn value(input: Option<bool>) -> &'static str {
        match input {
            Some(true) => "true",
            Some(false) => "false",
            None => "unknown",
        }
    }
    let mut line = format!(
        "mute-audit source={source} from={} to={} reason={reason}",
        value(from),
        value(to)
    );
    for (key, value) in extra {
        line.push(' ');
        line.push_str(key);
        line.push('=');
        line.push_str(value);
    }
    if let Some(sink) = audit_sink() {
        sink(&line);
    }
    println!("{line}");
}

/// 启动静音的审计：**只在真的变化时**记一条 `source=startup`。
///
/// 抽成纯函数是为了可测：测试直接构造一份 `MuteReceipt` 调它（不需要真的打开设备），
/// 与 `app::apply_startup_mute` 调用的是同一个函数，不会出现"测的和跑的不是一份"。
pub(crate) fn audit_startup_mute(receipt: &khaen_host::engine::MuteReceipt) {
    if receipt.idempotent {
        return;
    }
    mute_audit(
        "startup",
        Some(false),
        Some(true),
        "KHAEN_START_MUTED is on (fail-closed startup mute): muted registered before the block loop opens the device",
        &[
            ("applied_block", receipt.applied_block.to_string()),
            ("switch", "KHAEN_START_MUTED".to_string()),
        ],
    );
}

/// 命令行参数：只认 `--version` / `-V` / `--help` / `-h`。
///
/// 与 `khaen-daemon` 同一套语义（两个二进制都得能"问一句就走"）：打印后 exit 0、不启动服务；
/// 不认识的参数 exit 2。版本来源是 `KHAEN_BUILD_VERSION`（build-release.sh 注入，与 daemon 的
/// `/healthz` 同一事实源）；本机开发构建没有它，就如实说明"未注入"，不冒充发布版本。
mod cli {
    /// `--help` 的输出。systemd 用无参数方式启动（deploy/khaen-rt-host.service）。
    pub const USAGE: &str = "\
khaen-rt-host —— khaen 实时主机进程（AES67 RTP 输入 → 方案图 → ALSA 播放）

用法：
  khaen-rt-host                 启动数据面（systemd 就这样拉起；配置全走环境变量 KHAEN_*）
  khaen-rt-host --version, -V   打印版本后退出 0（不启动数据面）
  khaen-rt-host --help, -h      打印本说明后退出 0（不启动数据面）

需要 Linux + ALSA；配置示例见 deploy/rt-host.env.example（设备上 /etc/khaen/rt-host.env）。
";

    /// 参数分类（纯函数：给定 argv，分类结果唯一，便于单测）。
    #[derive(Debug, PartialEq, Eq)]
    pub enum Action {
        /// 无参数：正常启动数据面。
        Serve,
        /// 打印版本后退出 0。
        Version,
        /// 打印用法后退出 0。
        Help,
        /// 不认识的参数：打印错误后退出 2（不启动数据面）。
        Unknown(String),
    }

    pub fn classify(args: &[String]) -> Action {
        match args.first().map(String::as_str) {
            None => Action::Serve,
            Some("--version") | Some("-V") => Action::Version,
            Some("--help") | Some("-h") => Action::Help,
            Some(other) => Action::Unknown(other.to_string()),
        }
    }

    /// 版本行：发布版本（构建期注入）优先，缺失时如实回退 crate 版本并说明未注入。
    pub fn version_line() -> String {
        let crate_version = env!("CARGO_PKG_VERSION");
        match option_env!("KHAEN_BUILD_VERSION") {
            Some(release) => format!("khaen-rt-host {release}（crate {crate_version}）"),
            None => {
                format!("khaen-rt-host {crate_version}（本机构建：未注入 KHAEN_BUILD_VERSION）")
            }
        }
    }

    /// 早退判定：`Some(退出码)` 表示**不要启动数据面**；`None` 表示按无参数正常启动。
    pub fn early_exit(args: &[String]) -> Option<i32> {
        match classify(args) {
            Action::Serve => None,
            Action::Version => {
                println!("{}", version_line());
                Some(0)
            }
            Action::Help => {
                print!("{USAGE}");
                Some(0)
            }
            Action::Unknown(arg) => {
                eprintln!("khaen-rt-host: 不认识的参数：{arg}");
                eprintln!(
                    "（--help 看用法；不认识的参数不会被忽略，避免静默启动一个打错字的数据面）"
                );
                Some(2)
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::{classify, version_line, Action};

        fn args(items: &[&str]) -> Vec<String> {
            items.iter().map(|item| (*item).to_string()).collect()
        }

        #[test]
        fn no_arguments_means_start_the_data_plane() {
            assert_eq!(classify(&args(&[])), Action::Serve);
        }

        #[test]
        fn version_flags_are_recognised() {
            assert_eq!(classify(&args(&["--version"])), Action::Version);
            assert_eq!(classify(&args(&["-V"])), Action::Version);
        }

        #[test]
        fn help_flags_are_recognised() {
            assert_eq!(classify(&args(&["--help"])), Action::Help);
            assert_eq!(classify(&args(&["-h"])), Action::Help);
        }

        #[test]
        fn unknown_argument_is_rejected_instead_of_ignored() {
            assert_eq!(
                classify(&args(&["--plan", "/tmp/x.plan"])),
                Action::Unknown("--plan".to_string())
            );
        }

        #[test]
        fn version_line_names_the_binary_and_the_crate_version() {
            let line = version_line();
            assert!(
                line.starts_with("khaen-rt-host "),
                "unexpected line: {line}"
            );
            assert!(
                line.contains(env!("CARGO_PKG_VERSION")),
                "version line must carry the crate version: {line}"
            );
        }
    }
}

// 设备缺失/重开监督循环：平台无关（时钟/设备都可注入），Windows 上同样参与
// 编译与单元测试；只有 Linux 的 main 会真正跑它。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod recovery;

// 跨进程控制通道：契约 B 的行 JSON 服务端。协议核心/命令/快照平台无关
// （Windows 上同样参与编译与单元测试）；Unix socket 传输只在 cfg(unix) 下编译。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod control;

// IO I2a：从 SDP 解析 AES67 单流参数（纯解析，无设备/网络；Windows 也参与单测）。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod sdp_config;

// Windows 上 main 不实例化 app（没有 ALSA），但模块仍参与编译以检查逻辑类型；
// 因此非 Linux 目标允许这些“只被 Linux 调用者使用”的项为 dead_code。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod app {
    use std::net::Ipv4Addr;
    use std::path::{Path, PathBuf};
    use std::process::ExitCode;

    use std::sync::{mpsc, Arc, Mutex};

    use crate::control::snapshot::SharedSnapshot;
    use crate::control::{
        Aes67InputSource, ControlBridge, ControlConfig, ControlCore, ControlCoreConfig,
    };
    use crate::recovery::DeviceLifecycle;
    use khaen_core::plan::Plan;
    use khaen_host::admission::admit;
    use khaen_host::aes67_input::Aes67InputConfig;
    use khaen_host::alsa_backend::PcmOutput;
    use khaen_host::runtime::{
        ReceiverConfig, Runtime, RuntimeConfig, RuntimeStatus, SupervisorOptions, UnloadedPolicy,
    };
    use khaen_host::{AdmissionLimits, DeviceConfig, DeviceId, EngineConfig, SafetyPolicy};

    /// 环境变量读取失败：退出码 2，信息点名变量。
    #[derive(Debug)]
    pub struct ConfigError(String);

    impl ConfigError {
        fn new(message: impl Into<String>) -> Self {
            Self(message.into())
        }
        pub fn message(&self) -> &str {
            &self.0
        }
    }

    fn env_string(key: &str, default: &str) -> Result<String, ConfigError> {
        match std::env::var(key) {
            Ok(value) if !value.is_empty() => Ok(value),
            Ok(_) => Err(ConfigError::new(format!("{key} must not be empty"))),
            Err(_) => Ok(default.to_string()),
        }
    }

    fn env_parse<T>(key: &str, default: T) -> Result<T, ConfigError>
    where
        T: std::str::FromStr,
    {
        match std::env::var(key) {
            Ok(value) if !value.is_empty() => value.parse().map_err(|_| {
                ConfigError::new(format!("{key} must be a valid value, got {value:?}"))
            }),
            Ok(_) => Err(ConfigError::new(format!("{key} must not be empty"))),
            Err(_) => Ok(default),
        }
    }

    fn env_optional(key: &str) -> Option<String> {
        std::env::var(key).ok().filter(|value| !value.is_empty())
    }

    /// 读取布尔环境变量（1/true/on，0/false/off）；未设置用 default，非法值 fail-closed。
    fn env_bool(key: &str, default: bool) -> Result<bool, ConfigError> {
        match env_optional(key).as_deref() {
            None => Ok(default),
            Some("1" | "true" | "on") => Ok(true),
            Some("0" | "false" | "off") => Ok(false),
            Some(other) => Err(ConfigError::new(format!(
                "{key} must be 1/true/on or 0/false/off, got {other:?}"
            ))),
        }
    }

    /// 校验 `KHAEN_JITTER_MIN_FRAMES`：`0` = 未设置（按一块）；否则必须落在 `block_frames..=1536`。
    ///
    /// 越界 fail-closed（不静默夹取）：下限比一块还小没有意义；比 32 ms（1536 帧 @48k）还大等于把延迟顶死。
    /// 通过校验后，host 侧还会把它夹到该流自适应上限 `max_frames`（由环容量推导；见 `input_buffers` 状态）。
    pub(crate) fn validate_jitter_min_frames(
        value: u64,
        block_frames: usize,
    ) -> Result<u64, ConfigError> {
        if value == 0 {
            return Ok(0);
        }
        let block = block_frames as u64;
        if value < block || value > 1536 {
            return Err(ConfigError::new(format!(
                "KHAEN_JITTER_MIN_FRAMES must be 0 (unset) or in {block}..=1536 (block_frames={block_frames}), got {value}"
            )));
        }
        Ok(value)
    }

    /// 读 SDP 文件（启动期一次；限制 64 KiB，避免误指大文件）。
    fn read_sdp_file(path: &str) -> Result<String, ConfigError> {
        const MAX_SDP_BYTES: u64 = 64 * 1024;
        let metadata = std::fs::metadata(path).map_err(|error| {
            ConfigError::new(format!("KHAEN_AES67_SDP cannot stat {path}: {error}"))
        })?;
        if !metadata.is_file() {
            return Err(ConfigError::new(format!(
                "KHAEN_AES67_SDP {path} is not a regular file"
            )));
        }
        if metadata.len() > MAX_SDP_BYTES {
            return Err(ConfigError::new(format!(
                "KHAEN_AES67_SDP {path} is {} bytes, limit {MAX_SDP_BYTES}",
                metadata.len()
            )));
        }
        let bytes = std::fs::read(path).map_err(|error| {
            ConfigError::new(format!("KHAEN_AES67_SDP cannot read {path}: {error}"))
        })?;
        String::from_utf8(bytes)
            .map_err(|_| ConfigError::new(format!("KHAEN_AES67_SDP {path} is not valid UTF-8")))
    }

    /// 读取多流配置文件（启动期一次；限制 64 KiB）。
    fn read_streams_file(path: &str) -> Result<String, ConfigError> {
        const MAX_BYTES: u64 = 64 * 1024;
        let metadata = std::fs::metadata(path).map_err(|error| {
            ConfigError::new(format!(
                "KHAEN_AES67_ADDITIONAL_STREAMS cannot stat {path}: {error}"
            ))
        })?;
        if !metadata.is_file() {
            return Err(ConfigError::new(format!(
                "KHAEN_AES67_ADDITIONAL_STREAMS {path} is not a regular file"
            )));
        }
        if metadata.len() > MAX_BYTES {
            return Err(ConfigError::new(format!(
                "KHAEN_AES67_ADDITIONAL_STREAMS {path} is {} bytes, limit {MAX_BYTES}",
                metadata.len()
            )));
        }
        let bytes = std::fs::read(path).map_err(|error| {
            ConfigError::new(format!(
                "KHAEN_AES67_ADDITIONAL_STREAMS cannot read {path}: {error}"
            ))
        })?;
        String::from_utf8(bytes).map_err(|_| {
            ConfigError::new(format!(
                "KHAEN_AES67_ADDITIONAL_STREAMS {path} is not valid UTF-8"
            ))
        })
    }

    /// 解析多流 JSON（数组；每项 group/port/payload_type/channels/map，可选 jitter_frames）。
    ///
    /// 输出宽度/块长/采样率继承主流（RuntimeConfig 要求所有流一致）；槽位必须 < 输入宽度。
    pub fn parse_additional_streams(
        text: &str,
        sample_rate: u32,
        block_frames: usize,
        output_channels: usize,
        default_jitter_frames: usize,
    ) -> Result<Vec<Aes67InputConfig>, ConfigError> {
        let value: serde_json::Value = serde_json::from_str(text).map_err(|error| {
            ConfigError::new(format!(
                "KHAEN_AES67_ADDITIONAL_STREAMS is not valid JSON: {error}"
            ))
        })?;
        let Some(entries) = value.as_array() else {
            return Err(ConfigError::new(
                "KHAEN_AES67_ADDITIONAL_STREAMS must be a JSON array",
            ));
        };
        const MAX_ADDITIONAL: usize = khaen_host::aes67_bus::MAX_BUS_STREAMS - 1;
        if entries.len() > MAX_ADDITIONAL {
            return Err(ConfigError::new(format!(
                "KHAEN_AES67_ADDITIONAL_STREAMS has {} entries, limit {MAX_ADDITIONAL}",
                entries.len()
            )));
        }
        let mut streams: Vec<Aes67InputConfig> = Vec::with_capacity(entries.len());
        let mut endpoints: Vec<(std::net::Ipv4Addr, u16)> = Vec::new();
        for (index, entry) in entries.iter().enumerate() {
            let object = entry.as_object().ok_or_else(|| {
                ConfigError::new(format!(
                    "KHAEN_AES67_ADDITIONAL_STREAMS[{index}] must be a JSON object"
                ))
            })?;
            for key in object.keys() {
                if !matches!(
                    key.as_str(),
                    "group" | "port" | "payload_type" | "channels" | "map" | "jitter_frames"
                ) {
                    return Err(ConfigError::new(format!(
                        "KHAEN_AES67_ADDITIONAL_STREAMS[{index}] has unknown field {key:?}; supported: group/port/payload_type/channels/map/jitter_frames"
                    )));
                }
            }
            let group_text = object
                .get("group")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    ConfigError::new(format!(
                        "KHAEN_AES67_ADDITIONAL_STREAMS[{index}].group must be an IPv4 address string"
                    ))
                })?;
            let group: std::net::Ipv4Addr = group_text.parse().map_err(|_| {
                ConfigError::new(format!(
                    "KHAEN_AES67_ADDITIONAL_STREAMS[{index}].group is not an IPv4 address"
                ))
            })?;
            let port = object
                .get("port")
                .and_then(serde_json::Value::as_u64)
                .and_then(|value| u16::try_from(value).ok())
                .ok_or_else(|| {
                    ConfigError::new(format!(
                        "KHAEN_AES67_ADDITIONAL_STREAMS[{index}].port must be 1..=65535"
                    ))
                })?;
            let payload_type = object
                .get("payload_type")
                .and_then(serde_json::Value::as_u64)
                .and_then(|value| u8::try_from(value).ok())
                .ok_or_else(|| {
                    ConfigError::new(format!(
                        "KHAEN_AES67_ADDITIONAL_STREAMS[{index}].payload_type must be 96..=127"
                    ))
                })?;
            let channels = object
                .get("channels")
                .and_then(serde_json::Value::as_u64)
                .and_then(|value| usize::try_from(value).ok())
                .ok_or_else(|| {
                    ConfigError::new(format!(
                        "KHAEN_AES67_ADDITIONAL_STREAMS[{index}].channels must be a positive integer"
                    ))
                })?;
            let map_entries = object
                .get("map")
                .and_then(serde_json::Value::as_array)
                .ok_or_else(|| {
                    ConfigError::new(format!(
                        "KHAEN_AES67_ADDITIONAL_STREAMS[{index}].map must be an array of input slots"
                    ))
                })?;
            let mut channels_map = Vec::with_capacity(map_entries.len());
            for slot in map_entries {
                let slot = slot.as_u64().and_then(|value| u16::try_from(value).ok()).ok_or_else(
                    || {
                        ConfigError::new(format!(
                            "KHAEN_AES67_ADDITIONAL_STREAMS[{index}].map entries must be u16 channel slots"
                        ))
                    },
                )?;
                channels_map.push(slot);
            }
            let jitter_frames = match object.get("jitter_frames") {
                Some(value) => value
                    .as_u64()
                    .and_then(|value| usize::try_from(value).ok())
                    .ok_or_else(|| {
                        ConfigError::new(format!(
                            "KHAEN_AES67_ADDITIONAL_STREAMS[{index}].jitter_frames must be a non-negative integer"
                        ))
                    })?,
                None => default_jitter_frames,
            };
            let config = Aes67InputConfig {
                multicast_addr: group,
                port,
                payload_type,
                sample_rate,
                channels,
                channels_map,
                output_channels,
                block_frames,
                jitter_target_frames: jitter_frames,
                expected_ssrc: None,
                // 与其余路径同一条缺省——额外流也默认开自适应；这个文件格式没有
                // "每流 mode"字段（加字段属于契约变更），所以来源恒为 default。
                adaptive: true,
                adaptive_min_frames: 0,
            };
            config.validate().map_err(|error| {
                ConfigError::new(format!(
                    "KHAEN_AES67_ADDITIONAL_STREAMS[{index}] is invalid: {}",
                    error.name()
                ))
            })?;
            if endpoints.contains(&(group, port)) {
                return Err(ConfigError::new(format!(
                    "KHAEN_AES67_ADDITIONAL_STREAMS[{index}] duplicates another stream's group/port ({group}:{port})"
                )));
            }
            endpoints.push((group, port));
            streams.push(config);
        }
        Ok(streams)
    }

    fn parse_channels_map(text: &str) -> Result<Vec<u16>, ConfigError> {
        let mut map = Vec::new();
        for part in text.split(',') {
            let part = part.trim();
            if part.is_empty() {
                return Err(ConfigError::new("KHAEN_AES67_MAP has an empty entry"));
            }
            let position: u16 = part.parse().map_err(|_| {
                ConfigError::new(format!(
                    "KHAEN_AES67_MAP entry {part:?} is not a channel index"
                ))
            })?;
            map.push(position);
        }
        if map.is_empty() {
            return Err(ConfigError::new("KHAEN_AES67_MAP must not be empty"));
        }
        Ok(map)
    }

    fn split_argv(command: String) -> Vec<String> {
        command
            .split_whitespace()
            .map(ToString::to_string)
            .collect()
    }

    #[derive(Debug)]
    pub struct Settings {
        pub config: RuntimeConfig,
        pub alsa_device: String,
        pub plan_path: Option<PathBuf>,
        pub status_file: Option<PathBuf>,
        pub run_seconds: u64,
        pub stats_every: u64,
        /// 控制通道配置（KHAEN_CONTROL / KHAEN_CONTROL_SOCKET）。
        pub control: ControlConfig,
        /// AES67 输入配置来源（SDP 文件或手工 env；channels_status 如实上报）。
        pub input_source: Aes67InputSource,
        /// 每路 mode 的来源（`default` = 没写 mode，按缺省 adaptive 跑；`config` = 显式写了）。
        ///
        /// 与输入表同序（主流在前，其余按设置文件顺序）。状态文件的
        /// `input_buffers[].mode_source` 与控制通道的 `channels_status.input_streams[].mode_source`
        /// 都从这里来——引擎快照只知道"开没开"，不知道"是不是缺省给的"。
        pub input_mode_sources: Vec<&'static str>,
        /// 启动后是否立即请求应用软件静音（KHAEN_START_MUTED，默认 true）。
        pub start_muted: bool,
    }

    /// 设备实际速率与方案速率不一致（退出码 1：运行期拒绝，不带着错速播放）。
    pub const DEVICE_RATE_MISMATCH: &str = "device_rate_mismatch";

    /// ALSA 设备名解析结果：卡序号或卡 id。
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum AlsaCard {
        /// `hw:0` / `hw:0,1` 里的卡序号。
        Index(u32),
        /// `hw:CARD=UltraLitemk5,...` 里的卡 id。
        Id(String),
    }

    /// 解析 `KHAEN_ALSA_DEVICE`：只认 `hw:` 直连写法；`default`/`plughw:` 等不做速率回读。
    pub fn parse_alsa_device(device: &str) -> Option<AlsaCard> {
        let rest = device.strip_prefix("hw:")?;
        let first = rest.split(',').next()?.trim();
        if let Some(id) = first.strip_prefix("CARD=") {
            if id.is_empty() {
                return None;
            }
            return Some(AlsaCard::Id(id.to_string()));
        }
        first.parse::<u32>().ok().map(AlsaCard::Index)
    }

    /// 从 `/proc/asound/cards` 文本里按卡 id 找卡序号（行格式：` 0 [UltraLitemk5 ]: ...`）。
    pub fn card_index_for_id(cards_text: &str, card_id: &str) -> Option<u32> {
        for line in cards_text.lines() {
            let line = line.trim_start();
            let Some(open) = line.find('[') else {
                continue;
            };
            let Some(close) = line[open..].find(']') else {
                continue;
            };
            let id = line[open + 1..open + close].trim();
            if id == card_id {
                let index_text = line[..open].trim();
                return index_text.parse::<u32>().ok();
            }
        }
        None
    }

    /// 解析 hw_params 文本里的 `rate:` 行（`closed` 或没有该行返回 None）。
    pub fn parse_hw_params_rate(text: &str) -> Option<u32> {
        for line in text.lines() {
            let Some(rest) = line.trim().strip_prefix("rate:") else {
                continue;
            };
            return rest.split_whitespace().next()?.parse::<u32>().ok();
        }
        None
    }

    /// 解析 hw_params 文本里的 `channels:` 行（`closed` 或没有该行返回 None）。
    pub fn parse_hw_params_channels(text: &str) -> Option<u32> {
        for line in text.lines() {
            let Some(rest) = line.trim().strip_prefix("channels:") else {
                continue;
            };
            return rest.split_whitespace().next()?.parse::<u32>().ok();
        }
        None
    }

    /// 读 `/proc/asound/card<N>/pcm<D>p/sub0/hw_params` 里的实际速率。
    pub fn read_hw_rate(proc_asound: &Path, card: u32, pcm_index: u32) -> Option<u32> {
        let path = proc_asound
            .join(format!("card{card}"))
            .join(format!("pcm{pcm_index}p"))
            .join("sub0")
            .join("hw_params");
        let text = std::fs::read_to_string(path).ok()?;
        parse_hw_params_rate(&text)
    }

    // =======================================================================
    // 设备实际播放速率回读（控制/监督路径只读探测，不碰 RT 块路径）
    // =======================================================================

    /// 本平台没有 ALSA `/proc/asound` 树（Windows/macOS）时的人读原因。
    pub const NO_PROC_ASOUND: &str = "this platform has no ALSA /proc/asound tree, so the device playback rate cannot be read back (no value is invented)";

    /// 默认 `/proc/asound` 根：只有 Linux 有；其它平台 `None`（**没有数据来源就明说**，不编）。
    pub fn default_proc_asound_root() -> Option<&'static Path> {
        #[cfg(target_os = "linux")]
        {
            Some(Path::new("/proc/asound"))
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    /// 设备速率读回的数据来源（控制 status 的 `rate_readback.source`；读不到为 `None`）。
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum RateSource {
        /// `<root>/card<N>/pcm<D>p/sub0/hw_params` 的 `rate:` 行（首选：流已经协商好的 hw 参数）。
        HwParams,
        /// `<root>/card<N>/stream0` 的 `Momentary freq = N Hz`（兜底：hw_params 报 `closed` 或
        /// 读不到时，仍能看出设备此刻正在跑的速率）。
        Stream0,
    }

    impl RateSource {
        /// 稳定文本（诊断字段用，不改 `/api/status` 的既有形状）。
        pub fn as_str(self) -> &'static str {
            match self {
                Self::HwParams => "hw_params",
                Self::Stream0 => "stream0",
            }
        }
    }

    /// 一次只读探测的事实：**读不到就是 `None` + 原因，绝不编数值**。
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct DeviceRateReading {
        /// 读到的设备速率（Hz）；读不到为 `None`。
        pub rate: Option<u32>,
        /// 速率取自哪个文件（读不到为 `None`）。
        pub source: Option<RateSource>,
        /// 读不到/格式异常的人读原因（读到时为 `None`）。
        pub reason: Option<String>,
        /// 解析到的 `/proc/asound/card<N>` 序号（设备名解析不出来为 `None`）。
        pub card: Option<u32>,
        /// 设备名里声明的 PCM 号（`hw:0,1` 的 1；缺省 0）。
        pub pcm: u32,
    }

    /// 解析 `stream0` 里的 `Momentary freq = N Hz`（兜底来源）。
    ///
    /// 只认 `Playback:` 段：`Capture:` 段是另一条流的频点（USB 采集侧通常不报 freq，但真报了
    /// 也不该拿来说“播放速率”）。没有分段标记的文本（老内核/简化 fixture）全文可读。
    pub fn parse_stream0_rate(text: &str) -> Option<u32> {
        let sectioned = text
            .lines()
            .any(|line| is_stream_section(line, "Playback:"));
        let mut in_playback = !sectioned;
        for line in text.lines() {
            let trimmed = line.trim();
            if is_stream_section(trimmed, "Playback:") {
                in_playback = true;
                continue;
            }
            if is_stream_section(trimmed, "Capture:") {
                in_playback = false;
                continue;
            }
            if !in_playback {
                continue;
            }
            if let Some(rate) = momentary_freq_hz(trimmed) {
                return Some(rate);
            }
        }
        None
    }

    /// `stream0` 的分段标题（`Playback:` / `Capture:`，行首空白已 trim）。
    fn is_stream_section(line: &str, name: &str) -> bool {
        line == name
    }

    /// 解析一行 `Momentary freq = 48000 Hz (0x6.0000)` 的频率部分。
    fn momentary_freq_hz(line: &str) -> Option<u32> {
        let (_, rest) = line.split_once("Momentary freq")?;
        let rest = rest.trim_start().strip_prefix('=')?.trim_start();
        let mut tokens = rest.split_whitespace();
        let value = tokens.next()?;
        if !tokens.next()?.eq_ignore_ascii_case("Hz") {
            return None;
        }
        parse_rate_hz(value)
    }

    /// `48000` / `48000.0` -> Hz。ALSA 打印整数 Hz；非整数速率四舍五入到整数 Hz（仍是读到的值）。
    fn parse_rate_hz(token: &str) -> Option<u32> {
        let value: f64 = token.parse().ok()?;
        // 设备速率的合理区间：小于 1 Hz 或大于 768 kHz 一律判格式异常（不猜）。
        if !value.is_finite() || !(1.0..=768_000.0).contains(&value) {
            return None;
        }
        Some(value.round() as u32)
    }

    /// 读一张卡一个 PCM 的**实际播放速率**（只读）：
    /// `<root>/card<N>/pcm<D>p/sub0/hw_params` 优先（`rate: N (...)`），
    /// `<root>/card<N>/stream0` 兜底（`Momentary freq = N Hz`）；都没有就 `None` + 原因。
    ///
    /// `root = None` = 本平台没有 `/proc/asound`（Windows/macOS）：如实返回“没有数据来源”。
    pub fn read_device_rate(root: Option<&Path>, card: u32, pcm: u32) -> DeviceRateReading {
        let Some(root) = root else {
            return DeviceRateReading {
                rate: None,
                source: None,
                reason: Some(NO_PROC_ASOUND.to_string()),
                card: Some(card),
                pcm,
            };
        };
        let mut missed: Vec<String> = Vec::new();
        let hw_params = root
            .join(format!("card{card}"))
            .join(format!("pcm{pcm}p"))
            .join("sub0")
            .join("hw_params");
        match std::fs::read_to_string(&hw_params) {
            Ok(text) => match parse_hw_params_rate(&text) {
                Some(rate) => {
                    return DeviceRateReading {
                        rate: Some(rate),
                        source: Some(RateSource::HwParams),
                        reason: None,
                        card: Some(card),
                        pcm,
                    }
                }
                None => missed.push(format!(
                    "{} reports no rate: line (it is {:?})",
                    hw_params.display(),
                    text.trim()
                )),
            },
            Err(error) => missed.push(format!("cannot read {}: {error}", hw_params.display())),
        }
        let stream0 = root.join(format!("card{card}")).join("stream0");
        match std::fs::read_to_string(&stream0) {
            Ok(text) => match parse_stream0_rate(&text) {
                Some(rate) => DeviceRateReading {
                    rate: Some(rate),
                    source: Some(RateSource::Stream0),
                    reason: None,
                    card: Some(card),
                    pcm,
                },
                None => {
                    missed.push(format!(
                        "{} reports no Momentary freq (it is {:?})",
                        stream0.display(),
                        text.trim()
                    ));
                    unread_rate(card, pcm, missed)
                }
            },
            Err(error) => {
                missed.push(format!("cannot read {}: {error}", stream0.display()));
                unread_rate(card, pcm, missed)
            }
        }
    }

    /// 两个来源都没给出速率：把两边的失败原因拼成一句（真实原因，不编数值）。
    fn unread_rate(card: u32, pcm: u32, missed: Vec<String>) -> DeviceRateReading {
        DeviceRateReading {
            rate: None,
            source: None,
            reason: Some(missed.join("; ")),
            card: Some(card),
            pcm,
        }
    }

    /// 这个 `device_rate` 是谁给的（控制 status 的 `rate_readback.provenance`）。
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum RateProvenance {
        /// 设备监督器回读（`KHAEN_RATE_READ`/`KHAEN_RATE_ASSERT` 接线时；口径以它为准）。
        DeviceSupervisor,
        /// rt-host 只读 `/proc/asound` 探测（监督器未接线时的兜底）。
        ProcAsound,
    }

    impl RateProvenance {
        /// 稳定文本（诊断字段用）。
        pub fn as_str(self) -> &'static str {
            match self {
                Self::DeviceSupervisor => "device_supervisor",
                Self::ProcAsound => "proc_asound",
            }
        }
    }

    /// 速率不一致的可诊断字段：**两个数值都点名**，不写“不一致”三个字了事。
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct RateMismatch {
        /// 读到的设备速率（Hz）。
        pub device: u32,
        /// 方案速率（Hz）。
        pub plan: u32,
    }

    impl RateMismatch {
        /// 控制 status 的 `rate_mismatch` 对象。
        pub fn to_json(self) -> serde_json::Value {
            serde_json::json!({ "device": self.device, "plan": self.plan })
        }
    }

    /// “设备速率 vs 方案速率”的断言结果（**两边都已知才下结论**）。
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct RateAssertion {
        /// 方案速率（Hz；未知/0 为 `None`）。
        pub plan_rate: Option<u32>,
        /// 读到的设备速率（Hz；读不到为 `None`）。
        pub device_rate: Option<u32>,
        /// 是否断言成功：仅当两边都已知且相等。
        pub asserted: bool,
        /// 不一致时的两个数值；一致/未知为 `None`。
        pub mismatch: Option<RateMismatch>,
        /// 这个 `device_rate` 的来源；没有读数时为 `None`。
        pub provenance: Option<RateProvenance>,
        /// 只读探测的原始事实（来源是监督器时为空；诊断用）。
        pub reading: Option<DeviceRateReading>,
    }

    impl RateAssertion {
        /// 由（方案速率, 设备速率, 来源, 探测事实）构造；断言口径见 [`assert_rate`]。
        pub fn new(
            plan_rate: Option<u32>,
            device_rate: Option<u32>,
            provenance: Option<RateProvenance>,
            reading: Option<DeviceRateReading>,
        ) -> Self {
            let plan_rate = plan_rate.filter(|rate| *rate > 0);
            let device_rate = device_rate.filter(|rate| *rate > 0);
            let (asserted, mismatch) = assert_rate(plan_rate, device_rate);
            Self {
                plan_rate,
                device_rate,
                asserted,
                mismatch,
                provenance,
                reading,
            }
        }

        /// 控制 status 的 `rate_mismatch`（一致/未知为 `null`）。
        pub fn mismatch_json(&self) -> serde_json::Value {
            self.mismatch
                .map_or(serde_json::Value::Null, RateMismatch::to_json)
        }

        /// 控制 status 的 `rate_readback`：**诊断**（来源/节点/原因），不是数值来源本身。
        pub fn readback_json(&self) -> serde_json::Value {
            let reading = self.reading.as_ref();
            serde_json::json!({
                "provenance": self.provenance.map(RateProvenance::as_str),
                "source": reading
                    .and_then(|reading| reading.source)
                    .map(RateSource::as_str),
                "card": reading.and_then(|reading| reading.card),
                "pcm": reading.map(|reading| reading.pcm),
                "reason": reading.and_then(|reading| reading.reason.as_deref()),
            })
        }

        /// 读不到时的人读原因（读到时为 `None`；控制 status 的 `reasons.device_rate` 用它）。
        pub fn reason(&self) -> Option<&str> {
            self.reading
                .as_ref()
                .and_then(|reading| reading.reason.as_deref())
        }
    }

    /// 断言口径：**读到设备速率、方案速率已知、两者相等** 才是 `true`；
    /// 读不到不是“一致”也不是“不一致”（`asserted=false`、`mismatch=None`）。
    pub fn assert_rate(
        plan_rate: Option<u32>,
        device_rate: Option<u32>,
    ) -> (bool, Option<RateMismatch>) {
        match (
            plan_rate.filter(|rate| *rate > 0),
            device_rate.filter(|rate| *rate > 0),
        ) {
            (Some(plan), Some(device)) if plan == device => (true, None),
            (Some(plan), Some(device)) => (false, Some(RateMismatch { device, plan })),
            _ => (false, None),
        }
    }

    /// 打开设备时按方案速率协商，打开后做一次回读校验；不一致就 fail-closed。
    pub fn check_device_rate(plan_rate: u32, rate_after: Option<u32>) -> Result<(), &'static str> {
        match rate_after {
            Some(rate) if rate != plan_rate => Err(DEVICE_RATE_MISMATCH),
            _ => Ok(()),
        }
    }

    /// 解析设备名到卡序号（id 写法需要 `/proc/asound/cards` 文本）。
    pub fn resolve_card_index(device: &str, cards_text: &str) -> Option<u32> {
        match parse_alsa_device(device)? {
            AlsaCard::Index(index) => Some(index),
            AlsaCard::Id(id) => card_index_for_id(cards_text, &id),
        }
    }

    /// 设备名里的 PCM 序号（`hw:0,1` 的 1；缺省 0）。
    pub fn device_pcm_index(device: &str) -> u32 {
        let Some(raw) = device
            .strip_prefix("hw:")
            .and_then(|rest| rest.split(',').nth(1))
        else {
            return 0;
        };
        let raw = raw.trim();
        raw.strip_prefix("DEV=")
            .unwrap_or(raw)
            .parse::<u32>()
            .unwrap_or(0)
    }

    /// 读当前卡在 `/proc/asound/cards` 的文本（没有该文件返回空串）。
    pub fn read_cards_text(proc_asound: &Path) -> String {
        std::fs::read_to_string(proc_asound.join("cards")).unwrap_or_default()
    }

    /// 启动方案读取/解码失败（退出码 2：输入或配置问题）。
    pub const STARTUP_PLAN_READ: &str = "startup_plan_read";
    /// 启动方案不是合法的 ABI v3 文件（退出码 2）。
    pub const STARTUP_PLAN_DECODE: &str = "startup_plan_decode";
    /// 启动方案没通过准入预算（退出码 1：与运行时拒绝同一类）。
    pub const STARTUP_PLAN_REJECTED: &str = "startup_plan_admission_rejected";

    /// 启动方案错误：稳定码 + 退出码 + 人读消息。
    #[derive(Debug)]
    pub struct StartupPlanError {
        code: &'static str,
        exit_code: u8,
        message: String,
    }

    impl StartupPlanError {
        fn new(code: &'static str, exit_code: u8, message: impl Into<String>) -> Self {
            Self {
                code,
                exit_code,
                message: message.into(),
            }
        }

        /// 稳定错误码。
        pub fn code(&self) -> &'static str {
            self.code
        }

        /// 进程退出码（2 = 输入/配置，1 = 运行时拒绝）。
        pub fn exit_code(&self) -> u8 {
            self.exit_code
        }

        /// 人读消息。
        pub fn message(&self) -> &str {
            &self.message
        }
    }

    /// 通过预检的启动方案。
    #[derive(Debug)]
    pub struct StartupPlan {
        /// 方案文件字节（交给 Runtime::apply_plan）。
        pub bytes: Vec<u8>,
        /// graph_id（十六进制）。
        pub graph_id: String,
        /// 准入估算延迟（样本）。
        pub latency_samples: u64,
    }

    /// 读方案文件并做启动预检：ABI v3 解码 + 准入预算。
    ///
    /// 预检不碰实时线程（在 Runtime::apply_plan 之前），失败时用稳定码与退出码报告；
    /// 这样设备窗口里第一眼就能区分「文件不对」和「预算不够」。
    pub fn load_startup_plan(path: &Path) -> Result<StartupPlan, StartupPlanError> {
        let bytes = std::fs::read(path).map_err(|err| {
            StartupPlanError::new(
                STARTUP_PLAN_READ,
                2,
                format!("cannot read plan {}: {err}", path.display()),
            )
        })?;
        let plan = Plan::decode(&bytes).map_err(|err| {
            StartupPlanError::new(
                STARTUP_PLAN_DECODE,
                2,
                format!("plan {} is not a valid ABI v3 file: {err}", path.display()),
            )
        })?;
        let admission = admit(&plan, &AdmissionLimits::default());
        if !admission.accepted {
            let reasons: Vec<String> = admission
                .rejections
                .iter()
                .map(|rejection| format!("{} ({})", rejection.code, rejection.detail))
                .collect();
            return Err(StartupPlanError::new(
                STARTUP_PLAN_REJECTED,
                1,
                format!(
                    "plan {} rejected by admission: {}",
                    path.display(),
                    reasons.join("; ")
                ),
            ));
        }
        Ok(StartupPlan {
            graph_id: plan.graph_id_hex(),
            latency_samples: admission.budget.latency_samples,
            bytes,
        })
    }

    /// 读取 KHAEN_AES67_INPUT_FILE（大小/UTF-8/JSON 校验），返回解析结果、原文与 sha256。
    pub(crate) fn read_input_settings_file(
        path: &str,
    ) -> Result<(khaen_host::InputSettings, String, String), ConfigError> {
        const MAX_BYTES: u64 = khaen_host::MAX_AES67_INPUT_FILE_BYTES;
        let metadata = std::fs::metadata(path).map_err(|error| {
            ConfigError::new(format!(
                "KHAEN_AES67_INPUT_FILE {path} cannot stat: {error}"
            ))
        })?;
        if !metadata.is_file() {
            return Err(ConfigError::new(format!(
                "KHAEN_AES67_INPUT_FILE {path} is not a regular file"
            )));
        }
        if metadata.len() > MAX_BYTES {
            return Err(ConfigError::new(format!(
                "KHAEN_AES67_INPUT_FILE {path} is {} bytes, limit {MAX_BYTES}",
                metadata.len()
            )));
        }
        let bytes = std::fs::read(path).map_err(|error| {
            ConfigError::new(format!(
                "KHAEN_AES67_INPUT_FILE {path} cannot read: {error}"
            ))
        })?;
        let text = String::from_utf8(bytes.clone()).map_err(|_| {
            ConfigError::new(format!("KHAEN_AES67_INPUT_FILE {path} is not valid UTF-8"))
        })?;
        let settings = khaen_host::InputSettings::from_json(&text).map_err(|error| {
            ConfigError::new(format!(
                "KHAEN_AES67_INPUT_FILE {path} is invalid: {}",
                error.message()
            ))
        })?;
        let sha256 = khaen_core::sha256::sha256_hex(&bytes);
        Ok((settings, text, sha256))
    }

    /// 设置文件里没写 `mode` 时的缺省缓冲模式（用户要求默认开自适应）。
    ///
    /// 这是**部署策略**而不是引擎开关：host 的 `build_runtime` 保持"没写 mode 就 fixed"的
    /// 引擎语义不变（引擎侧 adaptive 上下界/开关一律不动），由 rt-host 在设置映射这一层把缺省
    /// 补成显式值再交给引擎。代价：任何别处直接读设置文件的工具看到的仍是 host 的缺省；
    /// 本仓库里设置文件只有 rt-host 一个消费方（daemon 只做校验），所以这条边界是可控的。
    pub(crate) const DEFAULT_BUFFER_MODE: &str = "adaptive";

    /// 设置文件 → 运行时输入表的结果（含每路 mode 的来源）。
    ///
    /// `mode_sources` 与 `primary` + `additional` 同序（主流在前，其余按设置文件顺序），
    /// 逐项是 `default`（设置文件没写 mode，按 [DEFAULT_BUFFER_MODE] 跑）或 `config`
    /// （设置文件显式写了 fixed/adaptive）。状态文件与控制通道的 `mode_source` 都读它，
    /// 这样界面上的"模式来源"不会把默认值说成用户配置。
    #[derive(Debug)]
    pub(crate) struct SettingsInputs {
        pub primary: Aes67InputConfig,
        pub additional: Vec<Aes67InputConfig>,
        pub mode_sources: Vec<&'static str>,
    }

    /// 设置文件（已解析）→ 运行时输入表（主流 + 额外流 + 每路 mode 来源）。
    ///
    /// 这是 rt-host settings 路径的**唯一实现**；抽成纯函数是为了能在测试里锁住
    /// `latency_ms`/`mode` 在 rt-host 侧的落点（验收：毫秒/模式真的进 config；
    /// 缺省 mode = adaptive 且来源如实标 default）。
    /// 逐流校验（1–50 ms、未知 mode 拒绝、map 长度等）全部由 host 的 build_runtime 做，
    /// 这里不重复、也不 clamp（界面上写的数字必须和实际一致）。
    ///
    /// 为什么把缺省补成**显式** mode 再交给 build_runtime：`mode_source` 必须如实回答
    /// "这个 adaptive 是你配的还是缺省给的"。补之前先记来源，补之后引擎只看到合法枚举值。
    pub(crate) fn runtime_inputs_from_settings(
        settings: &khaen_host::InputSettings,
        sample_rate: u32,
        block_frames: usize,
        input_channels: usize,
        default_jitter_frames: usize,
    ) -> Result<SettingsInputs, khaen_host::SettingsError> {
        let mut resolved = settings.clone();
        let mut mode_sources = Vec::with_capacity(resolved.streams.len());
        for stream in &mut resolved.streams {
            match stream.mode.as_deref() {
                None => {
                    stream.mode = Some(DEFAULT_BUFFER_MODE.to_string());
                    mode_sources.push("default");
                }
                Some(_) => mode_sources.push("config"),
            }
        }
        let runtime = resolved.build_runtime(
            sample_rate,
            block_frames,
            input_channels,
            default_jitter_frames,
        )?;
        Ok(SettingsInputs {
            primary: runtime.primary,
            additional: runtime.additional,
            mode_sources,
        })
    }

    /// 启动期解析出来的输入表（连每路 mode 的来源）。
    ///
    /// `mode_sources` 与输入表同序（主流在前，其余按配置顺序）；没有设置文件的路径
    /// （手工 env / SDP / KHAEN_AES67_ADDITIONAL_STREAMS）没有任何"每流 mode"旋钮，
    /// 所以那里恒为 `default`（跑的是缺省模式 adaptive）。
    pub(crate) struct ResolvedInputs {
        pub primary: Aes67InputConfig,
        pub additional: Vec<Aes67InputConfig>,
        pub source: Aes67InputSource,
        pub mode_sources: Vec<&'static str>,
    }

    /// 解析 AES67 输入：优先设置文件（KHAEN_AES67_INPUT_FILE），否则 SDP/env。
    fn build_aes67_inputs(
        sample_rate: u32,
        block_frames: usize,
        input_channels: usize,
    ) -> Result<ResolvedInputs, ConfigError> {
        // 只是**起点**，不是最终水位：自适应控制器会自己探测并收敛到「峰峰值 + 1 块」。
        // 用户否决了拍一个更大的魔法默认值（要 BBR 式自动探测），所以这里保持 192（4 ms）；
        // 用户仍可经 KHAEN_JITTER_FRAMES 或每流 latency_ms/jitter_frames 覆盖（1–50 ms）。
        // 缺省也从这里起步——没写 mode 的流跑 adaptive，初始目标就是这 192 帧
        // （48 kHz 下 4 ms，正好一块 128 帧 + 半块余量），控制器再按实测到达偏差收敛。
        let jitter_frames: usize = env_parse("KHAEN_JITTER_FRAMES", 192)?;
        // 自适应目标下限（KHAEN_JITTER_MIN_FRAMES，缺省 0 = 一块）：对全部输入流生效（主流+额外流+设置文件）。
        let jitter_min_raw: u64 = env_parse("KHAEN_JITTER_MIN_FRAMES", 0)?;
        let jitter_min_frames = validate_jitter_min_frames(jitter_min_raw, block_frames)?;
        if let Some(path) = env_optional(khaen_host::AES67_INPUT_FILE_ENV) {
            if env_optional("KHAEN_AES67_SDP").is_some() {
                return Err(ConfigError::new(
                    "KHAEN_AES67_INPUT_FILE cannot be combined with KHAEN_AES67_SDP; choose one input source",
                ));
            }
            if env_optional("KHAEN_AES67_ADDITIONAL_STREAMS").is_some() {
                return Err(ConfigError::new(
                    "KHAEN_AES67_INPUT_FILE cannot be combined with KHAEN_AES67_ADDITIONAL_STREAMS; the settings file already lists every stream",
                ));
            }
            for legacy in [
                "KHAEN_AES67_GROUP",
                "KHAEN_AES67_PORT",
                "KHAEN_AES67_PAYLOAD_TYPE",
                "KHAEN_AES67_CHANNELS",
                "KHAEN_AES67_MAP",
            ] {
                if env_optional(legacy).is_some() {
                    eprintln!(
                        "khaen-rt-host: {legacy} is ignored because KHAEN_AES67_INPUT_FILE is set"
                    );
                }
            }
            let (settings, _text, sha256) = read_input_settings_file(&path)?;
            let mut resolved = runtime_inputs_from_settings(
                &settings,
                sample_rate,
                block_frames,
                input_channels,
                jitter_frames,
            )
            .map_err(|error| {
                ConfigError::new(format!(
                    "KHAEN_AES67_INPUT_FILE {path} is invalid: {}",
                    error.message()
                ))
            })?;
            resolved.primary.adaptive_min_frames = jitter_min_frames;
            for stream in &mut resolved.additional {
                stream.adaptive_min_frames = jitter_min_frames;
            }
            return Ok(ResolvedInputs {
                primary: resolved.primary,
                additional: resolved.additional,
                source: Aes67InputSource::Settings { path, sha256 },
                mode_sources: resolved.mode_sources,
            });
        }

        // IO I2a：可选 SDP 文件作为 AES67 单流参数来源。显式 env 与 SDP 冲突时
        // fail-closed，不静默让其中一边获胜。SDP 只解析；设备/网络动作仍由 host 接收器做。
        let (group, port, payload_type, rtp_channels, channels_map, input_source) =
            match env_optional("KHAEN_AES67_SDP") {
                Some(path) => {
                    let text = read_sdp_file(&path)?;
                    let sdp =
                        crate::sdp_config::parse_sdp_input(&text, sample_rate, input_channels)
                            .map_err(|message| {
                                ConfigError::new(format!("KHAEN_AES67_SDP {path}: {message}"))
                            })?;
                    for warning in &sdp.warnings {
                        eprintln!("khaen-rt-host: SDP warning: {warning}");
                    }
                    if let Some(raw) = env_optional("KHAEN_AES67_GROUP") {
                        let value: Ipv4Addr = raw.parse().map_err(|_| {
                            ConfigError::new("KHAEN_AES67_GROUP must be an IPv4 address")
                        })?;
                        if value != sdp.multicast_addr {
                            return Err(ConfigError::new(format!(
                                "KHAEN_AES67_GROUP={value} conflicts with SDP group {}; remove the env override or use a matching SDP",
                                sdp.multicast_addr
                            )));
                        }
                    }
                    if let Some(raw) = env_optional("KHAEN_AES67_PORT") {
                        let value: u16 = raw.parse().map_err(|_| {
                            ConfigError::new("KHAEN_AES67_PORT must be a port number")
                        })?;
                        if value != sdp.port {
                            return Err(ConfigError::new(format!(
                                "KHAEN_AES67_PORT={value} conflicts with SDP port {}",
                                sdp.port
                            )));
                        }
                    }
                    if let Some(raw) = env_optional("KHAEN_AES67_PAYLOAD_TYPE") {
                        let value: u8 = raw.parse().map_err(|_| {
                            ConfigError::new("KHAEN_AES67_PAYLOAD_TYPE must be a number")
                        })?;
                        if value != sdp.payload_type {
                            return Err(ConfigError::new(format!(
                            "KHAEN_AES67_PAYLOAD_TYPE={value} conflicts with SDP payload type {}",
                            sdp.payload_type
                        )));
                        }
                    }
                    if let Some(raw) = env_optional("KHAEN_AES67_CHANNELS") {
                        let value: usize = raw.parse().map_err(|_| {
                            ConfigError::new("KHAEN_AES67_CHANNELS must be a positive integer")
                        })?;
                        if value != sdp.channels {
                            return Err(ConfigError::new(format!(
                                "KHAEN_AES67_CHANNELS={value} conflicts with SDP {} channel(s)",
                                sdp.channels
                            )));
                        }
                    }
                    if let Some(raw) = env_optional("KHAEN_AES67_MAP") {
                        let value = parse_channels_map(&raw)?;
                        if value != sdp.channels_map {
                            return Err(ConfigError::new(format!(
                            "KHAEN_AES67_MAP={raw} conflicts with the SDP implied channel map {:?}",
                            sdp.channels_map
                        )));
                        }
                    }
                    let input_source = Aes67InputSource::Sdp {
                        sha256: khaen_core::sha256::sha256_hex(text.as_bytes()),
                    };
                    (
                        sdp.multicast_addr,
                        sdp.port,
                        sdp.payload_type,
                        sdp.channels,
                        sdp.channels_map,
                        input_source,
                    )
                }
                None => {
                    let group: Ipv4Addr = env_string("KHAEN_AES67_GROUP", "239.69.0.1")?
                        .parse()
                        .map_err(|_| {
                            ConfigError::new("KHAEN_AES67_GROUP must be an IPv4 address")
                        })?;
                    let port: u16 = env_parse("KHAEN_AES67_PORT", 5004)?;
                    let payload_type: u8 = env_parse("KHAEN_AES67_PAYLOAD_TYPE", 96)?;
                    let rtp_channels: usize = env_parse("KHAEN_AES67_CHANNELS", 2)?;
                    let channels_map = parse_channels_map(&env_string("KHAEN_AES67_MAP", "0,1")?)?;
                    if channels_map.len() != rtp_channels {
                        return Err(ConfigError::new(format!(
                        "KHAEN_AES67_MAP has {} entries but KHAEN_AES67_CHANNELS is {rtp_channels}",
                        channels_map.len()
                    )));
                    }
                    (
                        group,
                        port,
                        payload_type,
                        rtp_channels,
                        channels_map,
                        Aes67InputSource::Manual,
                    )
                }
            };

        let input = Aes67InputConfig {
            multicast_addr: group,
            port,
            payload_type,
            sample_rate,
            channels: rtp_channels,
            channels_map,
            output_channels: input_channels,
            block_frames,
            jitter_target_frames: jitter_frames,
            expected_ssrc: None,
            // 缺省开自适应（与设置文件路径的缺省一致）。这条链上没有"每流 mode"旋钮，
            // 所以来源如实标 default（见 ResolvedInputs::mode_sources）。
            adaptive: true,
            adaptive_min_frames: jitter_min_frames,
        };
        // 多路 AES67（IO I3c）：额外的流从 JSON 文件读入；宽度/块长/速率继承主流。
        let mut additional_inputs = match env_optional("KHAEN_AES67_ADDITIONAL_STREAMS") {
            Some(path) => {
                let text = read_streams_file(&path)?;
                let streams = parse_additional_streams(
                    &text,
                    sample_rate,
                    block_frames,
                    input_channels,
                    jitter_frames,
                )?;
                if streams.iter().any(|stream| {
                    stream.multicast_addr == input.multicast_addr && stream.port == input.port
                }) {
                    return Err(ConfigError::new(format!(
                        "KHAEN_AES67_ADDITIONAL_STREAMS duplicates the primary AES67 endpoint {}:{}",
                        input.multicast_addr, input.port
                    )));
                }
                streams
            }
            None => Vec::new(),
        };
        for stream in &mut additional_inputs {
            stream.adaptive_min_frames = jitter_min_frames;
        }
        // 没有设置文件：这条链上没有任何"每流 mode"旋钮，每一路跑的都是缺省模式
        // （[DEFAULT_BUFFER_MODE] = adaptive），来源如实标 default。
        let mode_sources: Vec<&'static str> = vec!["default"; 1 + additional_inputs.len()];
        Ok(ResolvedInputs {
            primary: input,
            additional: additional_inputs,
            source: input_source,
            mode_sources,
        })
    }

    pub fn build_settings() -> Result<Settings, ConfigError> {
        let alsa_device = env_string("KHAEN_ALSA_DEVICE", "default")?;
        let sample_rate: u32 = env_parse("KHAEN_SAMPLE_RATE", 48_000)?;
        let block_frames: usize = env_parse("KHAEN_BLOCK_FRAMES", 128)?;
        let channels: usize = env_parse("KHAEN_CHANNELS", 2)?;
        // IO I1：输入/输出宽度可分开启动；KHAEN_CHANNELS 仍同时设置两者（向后兼容）。
        let input_channels: usize = env_parse("KHAEN_INPUT_CHANNELS", channels)?;
        let output_channels: usize = env_parse("KHAEN_OUTPUT_CHANNELS", channels)?;
        let inputs = build_aes67_inputs(sample_rate, block_frames, input_channels)?;
        let (input, additional_inputs, input_source) =
            (inputs.primary, inputs.additional, inputs.source);
        let run_seconds: u64 = env_parse("KHAEN_RUN_SECONDS", 0)?;
        let stats_every: u64 = env_parse("KHAEN_STATS_EVERY_BLOCKS", 4000)?;
        let status_file = env_optional("KHAEN_STATUS_FILE").map(PathBuf::from);
        let plan_path = env_optional("KHAEN_PLAN").map(PathBuf::from);
        // 控制通道：非法值按配置错误处理（不静默回退，避免"以为开了其实没开"）。
        let control = ControlConfig::from_env().map_err(|err| ConfigError::new(err.message()))?;
        let start_muted = env_bool("KHAEN_START_MUTED", true)?;
        let unloaded = match env_string("KHAEN_UNLOADED", "silence")?.as_str() {
            "silence" => UnloadedPolicy::Silence,
            "passthrough" => UnloadedPolicy::Passthrough,
            other => {
                return Err(ConfigError::new(format!(
                    "KHAEN_UNLOADED must be silence or passthrough, got {other:?}"
                )))
            }
        };

        // IO I4b：可选 ALSA 采集输入（Some = 用本机 capture 替代 AES67 收包）。
        // 与 SDP/多流互斥：两套输入来源同时配置会含糊，按配置错误拒绝而不是静默忽略。
        let capture = match env_optional("KHAEN_ALSA_CAPTURE") {
            Some(device) => {
                if env_optional("KHAEN_AES67_SDP").is_some() {
                    return Err(ConfigError::new(
                        "KHAEN_ALSA_CAPTURE cannot be combined with KHAEN_AES67_SDP; choose one input source",
                    ));
                }
                if env_optional("KHAEN_AES67_ADDITIONAL_STREAMS").is_some() {
                    return Err(ConfigError::new(
                        "KHAEN_ALSA_CAPTURE cannot be combined with KHAEN_AES67_ADDITIONAL_STREAMS; choose one input source",
                    ));
                }
                if env_optional(khaen_host::AES67_INPUT_FILE_ENV).is_some() {
                    return Err(ConfigError::new(
                        "KHAEN_ALSA_CAPTURE cannot be combined with KHAEN_AES67_INPUT_FILE; choose one input source",
                    ));
                }
                let capture_channels: usize =
                    env_parse("KHAEN_ALSA_CAPTURE_CHANNELS", input_channels)?;
                let channels_map = match env_optional("KHAEN_ALSA_CAPTURE_MAP") {
                    Some(raw) => parse_channels_map(&raw)?,
                    None => (0..capture_channels as u16).collect(),
                };
                if channels_map.len() != capture_channels {
                    return Err(ConfigError::new(format!(
                        "KHAEN_ALSA_CAPTURE_MAP has {} entries but KHAEN_ALSA_CAPTURE_CHANNELS is {capture_channels}",
                        channels_map.len()
                    )));
                }
                let pending_blocks: usize = env_parse("KHAEN_ALSA_CAPTURE_PENDING_BLOCKS", 4)?;
                Some(khaen_host::capture::CaptureConfig {
                    device,
                    channels: capture_channels,
                    channels_map,
                    input_channels,
                    sample_rate,
                    block_frames,
                    pending_blocks,
                })
            }
            None => None,
        };
        let config = RuntimeConfig {
            additional_inputs,
            capture,
            input,
            engine: EngineConfig {
                block_frames,
                sample_rate,
                input_channels,
                output_channels,
            },
            device: DeviceConfig {
                device: DeviceId::new(alsa_device.clone()),
                sample_rate,
                block_frames,
                input_channels,
                output_channels,
            },
            safety: SafetyPolicy::default(),
            receiver: ReceiverConfig::default(),
            // 生产装配（真实速率读写命令）属于与 daemon 的联动，本工具不猜：
            // 环境里给齐 KHAEN_RATE_READ/KHAEN_RATE_ASSERT 才启用监督器。
            supervisor: match (
                env_optional("KHAEN_RATE_READ"),
                env_optional("KHAEN_RATE_ASSERT"),
            ) {
                (Some(read), Some(assert)) => SupervisorOptions {
                    enabled: true,
                    plan_rate: sample_rate,
                    card_match: env_optional("KHAEN_DEVICE_ID"),
                    control_argv: env_optional("KHAEN_CONTROL_COMMAND").map(split_argv),
                    rate_read_argv: split_argv(read),
                    rate_assert_argv: split_argv(assert),
                    ..SupervisorOptions::default()
                },
                _ => SupervisorOptions::default(),
            },
            unloaded_policy: unloaded,
        };
        Ok(Settings {
            config,
            alsa_device,
            plan_path,
            status_file,
            run_seconds,
            stats_every,
            control,
            input_source,
            input_mode_sources: inputs.mode_sources,
            start_muted,
        })
    }

    /// 把运行状态写成单行 JSON 文件（先写 .tmp 再 rename，读方不会看到半截）。
    ///
    /// 字段级契约见 docs/DEPLOY.md 4.3；只在控制/统计周期调用，不在 run_block 路径上。
    ///
    /// 新增设备缺失字段（schema 仍是 khaen-rt-status/v1，向后兼容的纯增量）：
    /// `device_state`=present|absent、`absent_since`（进程内单调毫秒或 null）、
    /// `reopen_attempts`（本次缺失期间的重开次数）、`last_device_error`（null 或转义后的错误文本）。
    /// 设备缺失期间 `safe` 恒为 true（fail-closed：没有输出）。
    /// 旧入口（保持向后兼容）：不含 format/reconfigure 增量字段；仅测试使用。
    #[cfg(test)]
    pub fn write_status_file(
        path: &Path,
        status: &RuntimeStatus,
        lifecycle: &DeviceLifecycle,
    ) -> std::io::Result<()> {
        write_status_file_ext(path, status, lifecycle, None, None, None, None)
    }

    /// 一路输入的稳定标识（来自启动配置，**不是**运行期猜的）。
    ///
    /// `stream_id` 用配置里真实存在的端点 `group:port`：稳定、可对应界面/日志、与
    /// `input_streams` 的顺序一一对应（主流在前，additional 按配置顺序）。
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct InputStreamId {
        /// 端点文本（`group:port`）。
        pub stream_id: String,
    }

    /// 从运行时配置逐流展开标识（顺序与 `RuntimeStatus.input_streams` 一致）。
    ///
    /// 运行时配置在热重配后会被更新（`Runtime::config()` 读的是当前值），所以这里
    /// 跟随的是**当前生效**的端点，而不是启动时的快照。
    pub(crate) fn input_stream_ids(config: &RuntimeConfig) -> Vec<InputStreamId> {
        let mut ids = Vec::with_capacity(1 + config.additional_inputs.len());
        ids.push(InputStreamId {
            stream_id: format!("{}:{}", config.input.multicast_addr, config.input.port),
        });
        for input in &config.additional_inputs {
            ids.push(InputStreamId {
                stream_id: format!("{}:{}", input.multicast_addr, input.port),
            });
        }
        ids
    }

    // ==== input_buffers：能拿到的一律给真值；拿不到的 null + 具体原因（不编数值）====
    //
    // 纪律：有数据来源的字段一律给真值；没有数据来源的一律 null，并写明为什么。
    // host 交出了到达时刻与无锁快照（`AdaptiveSnapshot`），于是 probe / 最近调整 /
    // underruns_after_decrease 都变成真值；仍然 null 的只剩「这条链上根本不存在的数据」
    // （alignment / not_due / skips），它们的 reason 常量就是答案的一部分。
    // 调整记录补上 host `AdjustmentRecord` 本来就有的 cause / deficit_frames /
    // floor_frames（三列「为什么调」）；快照在的时候它们恒有真值，所以这里不需要原因字段。

    /// `probe` 为 null 的原因（快照在，但还没有任何到达样本）。
    pub(crate) const INPUT_PROBE_ABSENT_REASON: &str =
        "no probe window yet: the arrival-deviation probe has no samples since the last timeline rebuild (no packets arrived yet on this stream), so min/max/samples are unknown, not zero";
    /// `alignment` 为 null 的原因。
    pub(crate) const INPUT_ALIGNMENT_REASON: &str =
        "cross-stream alignment needs per-stream SDP ts-refclk/mediaclk plus a locked PTP clock; the runtime input table carries neither (PTP is NOT_WIRED in this build), so no group is invented";
    /// `adjustments` 为 null（计数 > 0，但快照里没有逐条记录）的原因。
    pub(crate) const INPUT_ADJUSTMENTS_REASON: &str =
        "the snapshot keeps the most recent <=16 adjustment records and can drop one while it is being overwritten; with adjustments_count > 0 and no records in this snapshot the list cannot be reconstructed, so it is null instead of being synthesized";
    /// 整个自适应快照缺失（只有测试/旧入口不传快照）时逐字段的原因。
    pub(crate) const INPUT_SNAPSHOT_ABSENT_REASON: &str =
        "the status file was written without the runtime's adaptive snapshot (test/legacy entry), so this value is unknown rather than zero";
    /// `stream_id` 为 null 的原因（只有测试入口会缺启动输入表）。
    pub(crate) const INPUT_STREAM_ID_REASON: &str =
        "the status file was written without the startup input table, so this stream cannot be identified";
    /// `input_streams[].probe.enabled` 为 null 的原因（只有测试/旧入口不带输入快照）。
    pub(crate) const INPUT_EVENT_PROBE_ABSENT_REASON: &str =
        "the status file was written without the runtime's input snapshot (test/legacy entry), so the input event probe state is unknown rather than off";
    /// `input_streams[].gap` 无法取到的原因（只有测试/旧入口不带到达形态快照）。
    ///
    /// 为什么不填 0：这几个字段的 0 有语义（`ring_low_water_frames == 0` = 环真的被读空过、
    /// `starvation_windows == 0` = 从未饿死），填 0 会被读成"健康"。
    pub(crate) const RX_GAP_SNAPSHOT_ABSENT_REASON: &str =
        "the status file was written without the runtime's receive-gap snapshot (test/legacy entry), so the arrival shape is unknown rather than zero";

    /// `input_streams[].source_absent` / `absent_ms` / `reason` 为 null 的原因
    /// （采集模式没有 UDP 收包线程可看，或测试/旧入口不带运行时源状态）。
    ///
    /// 为什么不填 false：false 的含义是「最近有包到达」，采集模式/旧入口并没有这个事实，
    /// 填 false 会被读成「源健康」。
    pub(crate) const SOURCE_STATUS_UNAVAILABLE: &str =
        "no receive-side source watch for this stream: capture input has no UDP receiver, and test/legacy entries write the status without the runtime source state, so the source presence is unknown rather than healthy";

    /// 到达偏差探针的只读视图（毫秒；负 = 早到）。
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub(crate) struct ProbePeekView {
        /// 自上次时间线重建以来的最小偏差（ms）。
        pub min_ms: f64,
        /// 自上次时间线重建以来的最大偏差（ms）。
        pub max_ms: f64,
        /// 样本数（包数）。
        pub samples: u64,
    }

    /// 一次自适应调整的只读视图（host `AdjustmentRecord` 在状态侧的投影）。
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct AdjustmentView {
        /// 调整前目标（帧）。
        pub before_frames: u64,
        /// 调整后目标（帧）。
        pub after_frames: u64,
        /// 原因（`startup` | `raise` | `lower`）。
        pub reason: &'static str,
        /// 控制器原因（`underrun_raise` | `deficit_raise` | `drain_after_stable` |
        /// `floor_guard`）：回答「为什么是这个目标值」，与 `reason`（方向）语义不同。
        pub cause: &'static str,
        /// 本次决策依据的缺口估计（帧；抬升 = 迟到峰值推出的 needed，下调 = 最近窗口的 needed）。
        pub deficit_frames: u64,
        /// 本次决策时的失败记忆下限（帧；0 = 还没有欠载证据）。
        pub floor_frames: u64,
        /// 决策时刻（ns；与收包到达时刻同一个单调钟）。
        pub at_ns: u64,
    }

    /// 一路输入的缓冲快照视图（host `AdaptiveSnapshot` 在渲染侧的所有权副本）。
    ///
    /// 为什么转成 rt-host 自己的类型：状态线程要能按值持有（host 的
    /// `AdjustmentLogSnapshot` 只能由 host 构造），测试也要能**不碰 RT 路径**构造一份，
    /// 用真实形状断言 JSON。
    #[derive(Clone, Debug, Default, PartialEq)]
    pub(crate) struct InputBufferView {
        /// `fixed` | `adaptive`。
        pub mode: &'static str,
        /// `default` | `config`。
        pub mode_source: &'static str,
        /// 当前目标延迟（帧）。
        pub target_frames: u64,
        /// 是否仍在启动预热（adaptive 开但还没开始动）。
        pub starting: bool,
        /// 已经生效的调整次数。
        pub adjustments_count: u64,
        /// 到达偏差探针快照（None = 还没有样本）。
        pub probe: Option<ProbePeekView>,
        /// 最近 ≤16 次调整（旧 → 新）。
        pub recent_adjustments: Vec<AdjustmentView>,
        /// "最近一次下调"期间发生的欠载块数（fixed 恒 0）。
        pub underruns_after_decrease: u64,
        /// 输入事件探针快照：关闭时 enabled == false、events 为空。
        pub input_probe: khaen_host::input_probe::InputProbeSnapshot,
    }

    /// 调整原因 → 稳定字符串（与 `input_buffers[].adjustments[].reason` 契约一致）。
    pub(crate) fn adjustment_reason_name(
        reason: khaen_aoip_aes67::latency::Reason,
    ) -> &'static str {
        use khaen_aoip_aes67::latency::Reason;
        match reason {
            Reason::Startup => "startup",
            Reason::Raise => "raise",
            Reason::Lower => "lower",
        }
    }

    /// 控制器原因 → 稳定字符串（与 `input_buffers[].adjustments[].cause` 契约一致）。
    ///
    /// 直接转发 host 的 [khaen_host::input_latency::AdaptiveCause::as_str]：状态文件里的
    /// `cause` 与 `AdaptiveSnapshot::last_decision` 必须是同一套稳定名字，否则同一件事
    /// 在两处会各说一套；这里不再手写一份映射表（那正是会漂的地方）。
    pub(crate) fn adaptive_cause_name(
        cause: khaen_host::input_latency::AdaptiveCause,
    ) -> &'static str {
        cause.as_str()
    }

    /// host 自适应快照 → 渲染视图（纯读；除 ≤16 条记录的小 Vec 外不分配）。
    pub(crate) fn input_buffer_view(
        snapshot: &khaen_host::aes67_input::AdaptiveSnapshot,
    ) -> InputBufferView {
        InputBufferView {
            mode: snapshot.mode,
            mode_source: snapshot.mode_source,
            target_frames: snapshot.target_frames,
            starting: snapshot.starting,
            adjustments_count: snapshot.adjustments,
            probe: snapshot.probe.map(|peek| ProbePeekView {
                min_ms: peek.min_ms,
                max_ms: peek.max_ms,
                samples: peek.samples,
            }),
            recent_adjustments: snapshot
                .recent_adjustments
                .iter()
                .map(|record| AdjustmentView {
                    before_frames: record.before_frames,
                    after_frames: record.after_frames,
                    reason: adjustment_reason_name(record.reason),
                    cause: adaptive_cause_name(record.cause),
                    deficit_frames: record.deficit_frames,
                    floor_frames: record.floor_frames,
                    at_ns: record.at_ns,
                })
                .collect(),
            underruns_after_decrease: snapshot.underruns_after_decrease,
            input_probe: snapshot.input_probe,
        }
    }

    /// 逐路输入缓冲的渲染输入（ids 与 views 同序；`None` = 测试/旧入口没给快照）。
    #[derive(Clone, Copy, Debug)]
    pub(crate) struct InputBuffersStatus<'a> {
        /// 每路输入的稳定标识（与 `status.input_streams` 同序）。
        pub ids: &'a [InputStreamId],
        /// 每路输入的自适应快照视图（与 `status.input_streams` 同序）。
        pub views: &'a [InputBufferView],
        /// 每路输入的到达形态 / 环低水位 / 星期快照（与 `status.input_streams` 同序）。
        pub gaps: &'a [khaen_host::aes67_input::RxGapStats],
    }

    /// 构建 `input_buffers`（每路一项；字段名/类型是契约，只换值不改形状）。
    ///
    /// 真实值来源：host 的 `AdaptiveSnapshot`（`InputBufferView`：mode/mode_source/target/
    /// starting/调整次数/探针/最近调整/下调后欠载）与 `Aes67InputStats`（underruns）。
    /// 没有快照（测试/旧入口）时退回 host 的 `AdaptiveInputStats`，其余字段 null + 原因。
    pub(crate) fn render_input_buffers(
        streams: &[khaen_host::aes67_input::Aes67InputStats],
        input_buffers: Option<&InputBuffersStatus<'_>>,
        plan_rate: u32,
    ) -> serde_json::Value {
        // 速率未知（方案未加载）时按 1 处理只为避免除零；此时 target_ms 由调用方
        // 的 plan_rate 语义决定，不作为延迟结论使用。
        let rate = f64::from(plan_rate.max(1));
        serde_json::Value::Array(
            streams
                .iter()
                .enumerate()
                .map(|(index, stream)| {
                    let stats = stream.adaptive;
                    let view = input_buffers.and_then(|buffers| buffers.views.get(index));
                    let id = input_buffers.and_then(|buffers| buffers.ids.get(index));
                    // 有快照以快照为准（比 stats 多探测与逐次调整）；没有则退回 stats。
                    let (mode, mode_source, target_frames, starting, adjustments_count) = match view
                    {
                        Some(view) => (
                            view.mode,
                            view.mode_source,
                            view.target_frames,
                            view.starting,
                            view.adjustments_count,
                        ),
                        None => (
                            stats.mode,
                            stats.mode_source,
                            stats.target_frames,
                            stats.starting,
                            stats.adjustments,
                        ),
                    };
                    let target_ms = target_frames as f64 * 1000.0 / rate;
                    let (probe, probe_reason) = match (view, view.and_then(|view| view.probe)) {
                        (Some(_), Some(peek)) => (
                            serde_json::json!({
                                "min_ms": peek.min_ms,
                                "max_ms": peek.max_ms,
                                "samples": peek.samples,
                            }),
                            serde_json::Value::Null,
                        ),
                        (Some(_), None) => (
                            serde_json::Value::Null,
                            serde_json::json!(INPUT_PROBE_ABSENT_REASON),
                        ),
                        (None, _) => (
                            serde_json::Value::Null,
                            serde_json::json!(INPUT_SNAPSHOT_ABSENT_REASON),
                        ),
                    };
                    let (adjustments, adjustments_reason) = if adjustments_count == 0 {
                        // 事实：一次调整都没有 ⇒ 空列表（可与「未知」区分）。
                        (serde_json::json!([]), serde_json::Value::Null)
                    } else if let Some(view) =
                        view.filter(|view| !view.recent_adjustments.is_empty())
                    {
                        let entries: Vec<serde_json::Value> = view
                            .recent_adjustments
                            .iter()
                            .map(|record| {
                                serde_json::json!({
                                    "before_frames": record.before_frames,
                                    "after_frames": record.after_frames,
                                    "reason": record.reason,
                                    // 控制器原因 + 决策依据：逐条真值，不让读方从
                                    // reason 反推（reason 是方向，cause 是证据）。
                                    "cause": record.cause,
                                    "deficit_frames": record.deficit_frames,
                                    "floor_frames": record.floor_frames,
                                    "at_ns": record.at_ns,
                                })
                            })
                            .collect();
                        (serde_json::Value::Array(entries), serde_json::Value::Null)
                    } else {
                        (
                            serde_json::Value::Null,
                            match view {
                                Some(_) => serde_json::json!(INPUT_ADJUSTMENTS_REASON),
                                None => serde_json::json!(INPUT_SNAPSHOT_ABSENT_REASON),
                            },
                        )
                    };
                    let (underruns_after_decrease, underruns_after_decrease_reason) = match view {
                        Some(view) => (
                            serde_json::json!(view.underruns_after_decrease),
                            serde_json::Value::Null,
                        ),
                        None => (
                            serde_json::Value::Null,
                            serde_json::json!(INPUT_SNAPSHOT_ABSENT_REASON),
                        ),
                    };
                    serde_json::json!({
                        "stream_id": match id {
                            Some(id) => serde_json::json!(id.stream_id),
                            None => serde_json::Value::Null,
                        },
                        "stream_id_reason": match id {
                            Some(_) => serde_json::Value::Null,
                            None => serde_json::json!(INPUT_STREAM_ID_REASON),
                        },
                        "mode": mode,
                        "mode_source": mode_source,
                        "target_ms": target_ms,
                        "latency_frames": target_frames,
                        "starting": starting,
                        "probe": probe,
                        "probe_reason": probe_reason,
                        "alignment": serde_json::Value::Null,
                        "alignment_reason": INPUT_ALIGNMENT_REASON,
                        "adjustments": adjustments,
                        "adjustments_count": adjustments_count,
                        "adjustments_reason": adjustments_reason,
                        "counters": {
                            "not_due": serde_json::Value::Null,
                            "not_due_reason": khaen_host::aes67_input::NOT_DUE_ABSENT_REASON,
                            "skips": serde_json::Value::Null,
                            "skips_reason": khaen_host::aes67_input::SKIPS_ABSENT_REASON,
                            "underruns": stream.underruns,
                            "underruns_after_decrease": underruns_after_decrease,
                            "underruns_after_decrease_reason": underruns_after_decrease_reason,
                        },
                    })
                })
                .collect(),
        )
    }

    /// 取当前生效的逐路自适应快照单元（可 clone 给状态线程）。
    ///
    /// 为什么每次落盘都从 runtime 取、而不是启动时缓存一份：**热重配会重建输入总线**
    /// （`Runtime::reconfigure` → `Aes67InputBus::new`），缓存的 `Arc` 会一直指着旧环，
    /// 状态就冻结在重配前。这里只是 `&Runtime` 只读 + `Arc::clone`，无锁、不阻塞块线程。
    pub(crate) fn adaptive_snapshot_cells<P: PcmOutput>(
        runtime: &Runtime<P>,
    ) -> Vec<Arc<khaen_host::aes67_input::AdaptiveSnapshotCell>> {
        let streams = runtime.input_bus().stream_count();
        (0..streams)
            .filter_map(|index| runtime.input_adaptive_snapshot_cell(index))
            .collect()
    }

    /// 快照单元 → 渲染视图（在状态写盘线程里做：只读原子量，不与块线程争锁）。
    ///
    /// `mode_sources` 与 cells 同序（来自启动配置的 [Settings::input_mode_sources]）：
    /// 引擎快照只知道"adaptive 开没开"，回答不了"这是缺省还是用户配的"，所以 `mode_source`
    /// 在这里按启动配置覆盖。越界（理论上不会：热重配不改变流表）时保留快照原值，不猜。
    pub(crate) fn input_buffer_views(
        cells: &[Arc<khaen_host::aes67_input::AdaptiveSnapshotCell>],
        mode_sources: &[&'static str],
    ) -> Vec<InputBufferView> {
        cells
            .iter()
            .enumerate()
            .map(|(index, cell)| {
                let mut view = input_buffer_view(&cell.snapshot());
                if let Some(source) = mode_sources.get(index) {
                    view.mode_source = source;
                }
                view
            })
            .collect()
    }

    /// 增量版状态文件写入：`format`（数据面块长/速率/通道）与 `reconfigure`（M3b 热重配
    /// generation/last_gap_ms/last_result/在飞）是向后兼容的纯增量字段。
    ///
    /// `input_buffers` 是逐流输入缓冲的标识 + 自适应快照视图：与
    /// `status.input_streams` 同序；只有测试入口会传 None（此时相关字段为 null + 原因）。
    #[allow(clippy::too_many_arguments)]
    pub fn write_status_file_ext(
        path: &Path,
        status: &RuntimeStatus,
        lifecycle: &DeviceLifecycle,
        format: Option<&EngineConfig>,
        reconfigure: Option<&crate::control::ReconfigureTracker>,
        test_tone: Option<&crate::control::test_tone::TestToneSlot>,
        input_buffers: Option<&InputBuffersStatus<'_>>,
    ) -> std::io::Result<()> {
        let graph_id = match status.graph.graph_id.as_deref() {
            Some(id) => json_string(id),
            None => "null".to_string(),
        };
        let device_rate = match status.device_rate {
            Some(rate) => rate.to_string(),
            None => "null".to_string(),
        };
        let last_error = match status.last_error {
            Some(code) => json_string(code),
            None => "null".to_string(),
        };
        let ssrc = match status.input.ssrc {
            Some(ssrc) => ssrc.to_string(),
            None => "null".to_string(),
        };
        let absent_since = match lifecycle.absent_since_ms() {
            Some(ms) => ms.to_string(),
            None => "null".to_string(),
        };
        let last_device_error = match lifecycle.last_device_error() {
            Some(text) => json_string(text),
            None => "null".to_string(),
        };
        let device_state = if lifecycle.is_absent() {
            "absent"
        } else {
            "present"
        };
        let safe = status.state.requires_mute() || lifecycle.is_absent();
        // 输入域故障自愈倒计时（块数）：界面据此显示"正在恢复，约 N 秒后自动解除"。
        let auto_clear_in = status.fault_auto_clear_blocks_left;
        let format_json = match format {
            Some(format) => serde_json::json!({
                "block_frames": format.block_frames,
                "sample_rate": format.sample_rate,
                // 向后兼容：channels 仍表示输出宽度；新增 input/output 明确拆分。
                "channels": format.output_channels,
                "input_channels": format.input_channels,
                "output_channels": format.output_channels,
            })
            .to_string(),
            None => "null".to_string(),
        };
        // 运行期链路配置型延迟组成（非实测；JSON 顶层新增可选对象，旧字段不变）。
        let latency_json = {
            let latency = &status.latency;
            let mut reasons = serde_json::Map::new();
            for (field, reason) in &latency.reasons {
                reasons.insert(
                    (*field).to_string(),
                    serde_json::Value::String(reason.clone()),
                );
            }
            serde_json::json!({
                "source": "rt_host_runtime_config (configured, not measured)",
                "sample_rate_hz": latency.sample_rate_hz,
                "input_streams_considered": latency.input_streams_considered,
                "input_jitter_target_frames": latency.input_jitter_target_frames,
                "asrc_target_fill_frames": latency.asrc_target_fill_frames,
                "asrc_output_delay_frames": latency.asrc_output_delay_frames,
                "block_frames": latency.block_frames,
                "device_buffer_frames": latency.device_buffer_frames,
                "reasons": reasons,
            })
            .to_string()
        };
        let reconfigure_json = match reconfigure {
            Some(tracker) => tracker.status_json().to_string(),
            None => "null".to_string(),
        };
        // IO I3d：每路 AES67 输入统计（加法字段；顺序与 channels_status.input_streams 一致）。
        // 每项再加 `probe`（输入事件探针）；关闭时只有一个键，不占体积。
        let input_streams_json: serde_json::Value = serde_json::Value::Array(
            status
                .input_streams
                .iter()
                .enumerate()
                .map(|(index, stream)| {
                    let source = status.input_sources.get(index).copied();
                    let mut entry = serde_json::json!({
                        "packets": stream.packets,
                        "frames_received": stream.frames_received,
                        "frames_filled": stream.frames_filled,
                        "underruns": stream.underruns,
                        "overruns": stream.overruns,
                        "lost": stream.lost,
                        "late": stream.late,
                        "reanchors": stream.reanchors,
                        "future_reanchors": stream.future_reanchors,
                        // 欠载不再偷媒体后的可观测口径。
                        // - silence_inserted_frames：所有静音补位（含丢包等长补位）；
                        // - hole_concealed_frames：其中「丢包空洞等长补位」的部分；
                        // - hole_skipped_frames：预填期跨洞（正常应 ≈0）；
                        // - media_credit_frames：输出时间轴 − 媒体时间轴 的净欠账（>0 欠媒体，<0 丢媒体）。
                        "silence_inserted_frames": stream.silence_inserted_frames,
                        "hole_concealed_frames": stream.hole_concealed_frames,
                        "hole_skipped_frames": stream.hole_skipped_frames,
                        "media_credit_frames": stream.media_credit_frames,
                        // 丢包补位 PLC：改前这两个字段恒 0 = 补位在硬切。
                        "plc_concealed_frames": stream.plc_concealed_frames,
                        "plc_crossfades": stream.plc_crossfades,
                        // 接收侧重排的可观测面（口径与发送端对齐）。
                        // - write_behind_accepted / reorder_absorbed_ms：实际吸收了多少（帧→ms）；
                        // - reorder_depth_max_pkts / _ms：观测到的最深重排（包数 + 媒体时间，跨 ptime 可比）；
                        // - write_behind_window_ms / read_cursor_lag_ms：上限与已付成本；
                        // - ring_mode / ring_capacity_factor_percent：环有没有被放大（本版本恒 normal/100）；
                        // - lost_sequence：序号层丢弃（socket 层在 receiver.lost_socket）。
                        "write_behind_accepted": stream.write_behind_accepted,
                        "reorder_absorbed_ms": stream.reorder_absorbed_ms,
                        "reorder_depth_max_pkts": stream.reorder_depth_max_pkts,
                        "reorder_depth_max_ms": stream.reorder_depth_max_ms,
                        "write_behind_window_ms": stream.write_behind_window_ms,
                        "read_cursor_lag_ms": stream.read_cursor_lag_ms,
                        "ring_mode": stream.ring_mode.name(),
                        // 会话边界：累计计数跨会话不可当连续值读（上游计数器也按会话归零）。
                        "session_index": stream.session_index,
                        "session_started_unix_ms": stream.session_started_unix_ms,
                        "ring_capacity_factor_percent": stream.ring_capacity_factor_percent,
                        "lost_sequence": stream.lost_sequence,
                        "malformed": stream.malformed,
                        "foreign_payloads": stream.foreign_payloads,
                        "foreign_ssrc": stream.foreign_ssrc,
                        "ssrc": stream.ssrc,
                        // 同组同端口多流：ssrc 是配置钉住的（config）还是首包学来的（learned）。
                        "ssrc_source": stream.ssrc_source(),
                        "expected_ssrc": stream.expected_ssrc,
                        "jitter_fill": stream.jitter_fill,
                        "asrc_bypasses": stream.asrc_bypasses,
                        // 关闭时：{"enabled": false}（只有这一个键）；开启时带 dropped 与最近事件。
                        "probe": render_input_probe(
                            input_buffers
                                .and_then(|buffers| buffers.views.get(index))
                                .map(|view| &view.input_probe),
                        ),
                        // 到达形态 / 环低水位 / 星期（加法字段；取不到给 reason，不填 0）。
                        "gap": render_rx_gap(
                            input_buffers.and_then(|buffers| buffers.gaps.get(index)),
                        ),
                    });
                    // D-048/D-049：收包侧输入源状态（加法字段；**不是故障**，不影响
                    // state/fault_latched，输出照常补零）。取不到快照时给 null + 原因。
                    if let Some(object) = entry.as_object_mut() {
                        match source {
                            Some(source) => {
                                object.insert(
                                    String::from("source_absent"),
                                    serde_json::json!(source.source_absent),
                                );
                                object.insert(
                                    String::from("absent_ms"),
                                    serde_json::json!(source.absent_ms),
                                );
                                object.insert(
                                    String::from("reason"),
                                    serde_json::json!(source.reason),
                                );
                            }
                            None => {
                                object
                                    .insert(String::from("source_absent"), serde_json::Value::Null);
                                object.insert(String::from("absent_ms"), serde_json::Value::Null);
                                object.insert(
                                    String::from("reason"),
                                    serde_json::json!(SOURCE_STATUS_UNAVAILABLE),
                                );
                            }
                        }
                    }
                    entry
                })
                .collect(),
        );
        let input_streams_json = input_streams_json.to_string();
        // 每路接收缓冲的可观测视图（形状一次定死；没有数据来源的字段
        // 一律 null + 具体原因，不填 0、不造假样本——见 render_input_buffers 的常量）。
        let input_buffers_doc =
            render_input_buffers(&status.input_streams, input_buffers, status.plan_rate);
        let input_buffers_json = input_buffers_doc.to_string();
        // 收包 socket 的缓冲与内核丢弃——**读不到就给 null + 原因码**，不填 0：
        // - rcvbuf_requested_bytes：我们请求的 SO_RCVBUF（配置/环境变量解析结果）；
        // - socket_rcvbuf_bytes：getsockopt 回读的**实际**值（内核会翻倍并按 rmem_max 截断）；
        // - socket_drops：/proc/net/snmp 的 Udp RcvbufErrors（命名空间级累计值）；
        // - socket_drops_reason：null 时的稳定原因码（非 Linux / /proc 读不到 / 缺列）；
        // - lost_socket / socket_rxq_ovfl：SO_RXQ_OVFL 的两份口径（本地累加 vs 内核累计，
        //   未回绕时必须相等；不等说明本地算错一层）；
        // - lost_socket_reason：两者为 null 时的原因码。
        let receiver_json = {
            let stats = &status.receiver;
            let reason = match stats.socket_drops_reason {
                Some(code) => json_string(code),
                None => "null".to_string(),
            };
            let requested = match stats.rcvbuf_requested_bytes {
                Some(bytes) => bytes.to_string(),
                None => "null".to_string(),
            };
            let actual = match stats.socket_rcvbuf_bytes {
                Some(bytes) => bytes.to_string(),
                None => "null".to_string(),
            };
            let drops = match stats.socket_drops {
                Some(count) => count.to_string(),
                None => "null".to_string(),
            };
            let lost_socket = match stats.lost_socket {
                Some(count) => count.to_string(),
                None => "null".to_string(),
            };
            let socket_rxq_ovfl = match stats.socket_rxq_ovfl {
                Some(count) => count.to_string(),
                None => "null".to_string(),
            };
            let lost_socket_reason = match stats.lost_socket_reason {
                Some(code) => json_string(code),
                None => "null".to_string(),
            };
            format!(
                "{{\"packets_received\":{},\"queue_full_drops\":{},\"recv_errors\":{},\"rcvbuf_applied\":{},\"rcvbuf_requested_bytes\":{},\"socket_rcvbuf_bytes\":{},\"socket_drops\":{},\"socket_drops_reason\":{},\"lost_socket\":{},\"socket_rxq_ovfl\":{},\"lost_socket_reason\":{}}}",
                stats.packets_received,
                stats.queue_full_drops,
                stats.recv_errors,
                stats.rcvbuf_applied,
                requested,
                actual,
                drops,
                reason,
                lost_socket,
                socket_rxq_ovfl,
                lost_socket_reason
            )
        };
        // 通道识别测试音（加法字段；没有控制通道时为 null，读方按不可用处理）。
        let test_tone_json = match test_tone {
            Some(slot) => slot.status_json().to_string(),
            None => "null".to_string(),
        };
        // ASRC 状态（未启用为 null；纯增量字段，旧读方忽略即可）。
        let asrc_json = match status.input.asrc {
            Some(asrc) => {
                let last_error = match asrc.last_error {
                    Some(code) => json_string(code),
                    None => "null".to_string(),
                };
                format!(
                    "{{\"enabled\":{},\"ratio_ppm\":{},\"ppm_estimate\":{},\"fill_frames\":{},\"last_error\":{}}}",
                    asrc.enabled, asrc.ratio_ppm, asrc.ppm_estimate, asrc.fill_frames, last_error
                )
            }
            None => "null".to_string(),
        };
        // IO I4b：采集统计（AES67 模式为 null；纯增量字段）。
        let capture_json = match &status.capture {
            Some(capture) => format!(
                "{{\"blocks_captured\":{},\"frames_captured\":{},\"frames_delivered\":{},\"blocks_skipped\":{},\"frames_dropped\":{},\"partial_blocks\":{},\"queue_full\":{},\"underruns\":{},\"xruns\":{},\"read_errors\":{},\"running\":{},\"last_error\":{}}}",
                capture.blocks_captured,
                capture.frames_captured,
                capture.frames_delivered,
                capture.blocks_skipped,
                capture.frames_dropped,
                capture.partial_blocks,
                capture.queue_full,
                capture.underruns,
                capture.xruns,
                capture.read_errors,
                capture.running,
                match capture.last_error {
                    Some(code) => json_string(code),
                    None => "null".to_string(),
                }
            ),
            None => "null".to_string(),
        };
        let json = format!(
            concat!(
                "{{\"schema\":\"khaen-rt-status/v1\",\"blocks\":{},",
                "\"state\":\"{}\",\"muted\":{},\"safe\":{},\"program_mute\":{},\"calibration_bypass\":{},\"input_paused\":{},",
                "\"fault_latched\":{},\"fault_auto_clear_in\":{},",
                "\"plan_rate\":{},\"device_rate\":{},\"rate_asserted\":{},",
                "\"input\":{{\"packets\":{},\"underruns\":{},\"jitter_fill\":{},\"reanchors\":{},\"ssrc\":{},\"asrc\":{}}},",
                "\"output\":{{\"xruns\":{},\"blocks_written\":{},\"bytes_written\":{}}},",
                "\"receiver\":{},",
                "\"graph_id\":{},\"last_error\":{},",
                "\"device_state\":\"{}\",\"absent_since\":{},\"reopen_attempts\":{},\"last_device_error\":{},",
                "\"format\":{},\"reconfigure\":{},\"input_streams\":{},\"input_buffers\":{},\"input_mode\":\"{}\",\"capture\":{},\"speaker_test\":{},\"latency\":{}}}\n"
            ),
            status.blocks,
            status.state.as_str(),
            status.muted,
            safe,
            status.output_stage.program_mute_applied,
            status.output_stage.calibration_bypass,
            status.input_paused,
            status.fault_latched,
            auto_clear_in,
            status.plan_rate,
            device_rate,
            status.rate_asserted,
            status.input.packets,
            status.input.underruns,
            status.input.jitter_fill,
            status.input.reanchors,
            ssrc,
            asrc_json,
            status.output.xruns,
            status.output.blocks_written,
            status.output.bytes_written,
            receiver_json,
            graph_id,
            last_error,
            device_state,
            absent_since,
            lifecycle.reopen_attempts(),
            last_device_error,
            format_json,
            reconfigure_json,
            input_streams_json,
            input_buffers_json,
            status.input_mode,
            capture_json,
            test_tone_json,
            latency_json
        );
        let temporary = path.with_extension("tmp");
        std::fs::write(&temporary, json.as_bytes())?;
        std::fs::rename(&temporary, path)
    }

    /// 每路输入的到达形态快照 → JSON。
    ///
    /// 字段全部是 host `RxGapStats` 的累计事实，与 `input_streams` 同序逐路给；
    /// 取不到快照时给 `{"reason": ...}`（不填 0：0 在这些字段上是"健康"的含义）。
    pub(crate) fn render_rx_gap(
        gap: Option<&khaen_host::aes67_input::RxGapStats>,
    ) -> serde_json::Value {
        match gap {
            Some(gap) => serde_json::json!({
                // 到达间隔：p50/p95/p99 是保守上界（>=p% 的间隔不超过它），max 是精确值。
                "arrival_gap_p50_ms": gap.arrival_gap_p50_ms,
                "arrival_gap_p95_ms": gap.arrival_gap_p95_ms,
                "arrival_gap_p99_ms": gap.arrival_gap_p99_ms,
                "arrival_gap_max_ms": gap.arrival_gap_max_ms,
                "arrival_gap_samples": gap.arrival_gap_samples,
                // 环占用低水位（帧）：0 = 某次取块时环是空的。
                "ring_low_water_frames": gap.ring_low_water_frames,
                // 星期（环空 -> 下一个包到达）：次数 / 最长 / 累计 / 最近一次。
                "starvation_windows": gap.starvation_windows,
                "starvation_max_ms": gap.starvation_max_ms,
                "starvation_total_ms": gap.starvation_total_ms,
                "starvation_last_ms": gap.starvation_last_ms,
                "gap_last_started_unix_ms": gap.gap_last_started_unix_ms,
                // 空洞收尾突发：>1 说明补齐是成批到的（"空洞结束后一次性涌入"的直接证据）。
                "packets_after_gap": gap.packets_after_gap,
                "packets_after_gap_max": gap.packets_after_gap_max,
                "late_drops_in_gap": gap.late_drops_in_gap,
                // 读游标一次前进多少帧（ASRC 的 need 尖峰 = 一次把环抽干）。
                "read_advance_max_frames": gap.read_advance_max_frames,
                "read_advance_last_frames": gap.read_advance_last_frames,
                // 重锚位移 vs 真实链路后退（分开计，不混）。
                "reorder_depth_max_steady_pkts": gap.reorder_depth_max_steady_pkts,
                "reorder_depth_max_after_reanchor_pkts": gap.reorder_depth_max_after_reanchor_pkts,
                "reanchor_shift_last_frames": gap.reanchor_shift_last_frames,
                "reanchor_shift_max_frames": gap.reanchor_shift_max_frames,
            }),
            None => serde_json::json!({
                "reason": RX_GAP_SNAPSHOT_ABSENT_REASON,
            }),
        }
    }

    /// 输入事件探针 → JSON：**关闭时只有一个键** `{"enabled": false}`，不占体积。
    ///
    /// 开启时给 `dropped`（环形缓冲被覆盖的旧记录数，不是音频丢帧）与最近 ≤32 条事件，
    /// 顺序是旧 → 新（最新在后），每条字段与 host 的 `ProbeEvent` 一一对应。
    /// 没有输入快照（只有测试/旧入口）时 `enabled` 为 null + 原因，不编成 off。
    pub(crate) fn render_input_probe(
        probe: Option<&khaen_host::input_probe::InputProbeSnapshot>,
    ) -> serde_json::Value {
        match probe {
            Some(snapshot) if snapshot.enabled => {
                // 事件与墙钟同序（wall_ms 与 events 一一对应）：外部用 at_unix_ms 把
                // reanchor 对到发送端 pacer 的秒级时间轴（例如 pace 的 wake_late_max_us 突发）。
                let wall = snapshot.events.wall_ms();
                let events: Vec<serde_json::Value> = snapshot
                    .events
                    .iter()
                    .enumerate()
                    .map(|(index, event)| {
                        probe_event_json(event, wall.get(index).copied().unwrap_or(0))
                    })
                    .collect();
                serde_json::json!({
                    "enabled": true,
                    "dropped": snapshot.dropped,
                    "events": events,
                })
            }
            Some(_) => serde_json::json!({ "enabled": false }),
            None => serde_json::json!({
                "enabled": serde_json::Value::Null,
                "reason": INPUT_EVENT_PROBE_ABSENT_REASON,
            }),
        }
    }

    /// 一条探针记录 → JSON（字段名与 host 的 `ProbeEvent` 变体一一对应；`at_ns == 0` = 无时钟）。
    pub(crate) fn probe_event_json(
        event: &khaen_host::input_probe::ProbeEvent,
        at_unix_ms: u64,
    ) -> serde_json::Value {
        use khaen_host::input_probe::ProbeEvent;
        let mut value = match *event {
            ProbeEvent::Reanchor {
                at_ns,
                trigger,
                seq,
                frame_start,
                read,
                written,
                distance_to_write_cursor,
                capacity,
                prev_seq,
            } => serde_json::json!({
                "kind": "reanchor",
                "trigger": trigger.name(),
                "at_ns": at_ns,
                "seq": seq,
                "frame_start": frame_start,
                "read": read,
                "written": written,
                // 帧，带符号：本包起点 − 写入水位（负 = 包在写游标之前）。
                "distance_to_write_cursor": distance_to_write_cursor,
                "capacity": capacity,
                // 上一包序号（null = 之前没有包）：与 seq 一起把重锚三分
                //（跟随突发 / 换流时间轴 / 网络与 socket 问题）。
                "prev_seq": prev_seq,
            }),
            ProbeEvent::Overrun {
                at_ns,
                seq,
                frame_start,
                read,
                written,
                distance_to_write_cursor,
                capacity,
            } => serde_json::json!({
                "kind": "overrun",
                "at_ns": at_ns,
                "seq": seq,
                "frame_start": frame_start,
                "read": read,
                "written": written,
                "distance_to_write_cursor": distance_to_write_cursor,
                "capacity": capacity,
            }),
            ProbeEvent::LateDrop { at_ns, seq, frames } => serde_json::json!({
                "kind": "late_drop",
                "at_ns": at_ns,
                "seq": seq,
                "frames": frames,
            }),
            ProbeEvent::PrefillDone { at_ns, fill_frames } => serde_json::json!({
                "kind": "prefill_done",
                "at_ns": at_ns,
                "fill_frames": fill_frames,
            }),
            ProbeEvent::AsrcState {
                at_ns,
                ratio_ppm,
                ppm_estimate,
                fill_frames,
            } => serde_json::json!({
                "kind": "asrc_state",
                "at_ns": at_ns,
                "ratio_ppm": ratio_ppm,
                "ppm_estimate": ppm_estimate,
                "fill_frames": fill_frames,
            }),
            ProbeEvent::Underrun {
                at_ns,
                stream,
                read,
                written,
            } => serde_json::json!({
                "kind": "underrun",
                "at_ns": at_ns,
                "stream": stream,
                "read": read,
                "written": written,
            }),
            ProbeEvent::BlockStall {
                at_ns,
                stream,
                blocks,
            } => serde_json::json!({
                "kind": "block_stall",
                "at_ns": at_ns,
                "stream": stream,
                "blocks": blocks,
            }),
        };
        // 墙钟毫秒：把事件对到发送端/其它主机的秒级时间轴（`at_ns` 只有进程内单调基准，
        // 跨主机不可比）。0 = 未知（手工构造的日志/系统时间早于 epoch）。
        if let Some(object) = value.as_object_mut() {
            object.insert(String::from("at_unix_ms"), serde_json::json!(at_unix_ms));
        }
        value
    }

    /// 把文本编码成 JSON 字符串字面量（含两侧引号）；引号/反斜杠/控制字符都转义。
    fn json_string(text: &str) -> String {
        let mut out = String::with_capacity(text.len() + 2);
        out.push('"');
        for character in text.chars() {
            match character {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                control if control < ' ' => {
                    out.push_str(&format!("\\u{:04x}", u32::from(control)));
                }
                other => out.push(other),
            }
        }
        out.push('"');
        out
    }

    pub fn print_status(status: &RuntimeStatus, lifecycle: &DeviceLifecycle) {
        let device = &status.device;
        println!(
            "blocks={} recv_pkts={} fill={} underruns={} xruns={} out_errors={} \
             state={} device_state={} supervisor_state={} absent_since={:?} reopen_attempts={} \
             plan_rate={} device_rate={:?} rate_asserted={} graph={:?} last_error={:?}",
            status.blocks,
            status.receiver.packets_received,
            status.input.jitter_fill,
            status.input.underruns,
            status.output.xruns,
            status.output_errors,
            status.state.as_str(),
            if lifecycle.is_absent() {
                "absent"
            } else {
                "present"
            },
            device.state.as_str(),
            lifecycle.absent_since_ms(),
            lifecycle.reopen_attempts(),
            status.plan_rate,
            status.device_rate,
            status.rate_asserted,
            status.graph.graph_id,
            status.last_error
        );
        if let Some(error) = lifecycle.last_device_error() {
            println!("last_device_error={error:?}");
        }
    }

    /// 启动静音策略：`start_muted` 为真时在设备/块循环开始前登记用户软件静音。
    ///
    /// 返回回执供 main 打印；`false` 不触碰静音状态。抽成函数便于测试，不改变 RT 路径。
    pub(crate) fn apply_startup_mute<P: PcmOutput>(
        runtime: &mut Runtime<P>,
        start_muted: bool,
    ) -> Option<khaen_host::engine::MuteReceipt> {
        if !start_muted {
            return None;
        }
        let receipt = runtime.request_mute(true);
        // 启动的 fail-closed 静音**必须留痕**（source=startup）——否则"重启后为什么是静音"
        // 只能靠猜。静音语义一个字没改：仍然只在 KHAEN_START_MUTED 为真时登记。
        crate::audit_startup_mute(&receipt);
        Some(receipt)
    }

    /// 数据面主循环（平台无关；`P` 为 PCM 设备类型，真机是 AlsaPcm，Windows 不实例化）。
    ///
    /// 设备生命周期交给 [`crate::recovery::drive_loop`]：声卡不在位/掉线都**不退出**，
    /// 而是 fail-closed + 按退避重开。这里只负责配置解析、运行时构造、方案预检/加载，
    /// 以及把不可恢复的配置/方案错误映射成稳定退出码。
    pub fn run<P: PcmOutput + 'static>() -> ExitCode {
        let settings = match build_settings() {
            Ok(value) => value,
            Err(err) => {
                eprintln!("khaen-rt-host config error: {}", err.message());
                return ExitCode::from(2);
            }
        };
        // 低延迟档（TA）：ALSA 缓冲 period 数（2..=8；默认 4 = 旧行为）。打开设备前设定一次；
        // 非法值 fail-closed 退出 2，不静默回退。真实生效的 period/buffer 以设备 hw_params 回读为准。
        let buffer_periods = match env_parse(
            "KHAEN_BUFFER_PERIODS",
            khaen_host::alsa_backend::BUFFER_PERIODS,
        ) {
            Ok(value) => value,
            Err(err) => {
                eprintln!("khaen-rt-host config error: {}", err.message());
                return ExitCode::from(2);
            }
        };
        if let Err(message) = khaen_host::alsa_backend::set_buffer_periods(buffer_periods) {
            eprintln!("khaen-rt-host config error: {message}");
            return ExitCode::from(2);
        }
        println!(
            "khaen-rt-host: device={} rate={} block={} buffer_periods={} in_channels={} out_channels={} aes67={}:{} plan={:?}",
            settings.alsa_device,
            settings.config.engine.sample_rate,
            settings.config.engine.block_frames,
            buffer_periods,
            settings.config.engine.input_channels,
            settings.config.engine.output_channels,
            settings.config.input.multicast_addr,
            settings.config.input.port,
            settings.plan_path
        );

        // 设备延迟打开：声卡不在位时构造不失败（旧实现会直接退出）；后续由监督循环重开。
        let mut runtime: Runtime<P> = match Runtime::new_deferred(settings.config.clone()) {
            Ok(runtime) => runtime,
            Err(err) => {
                eprintln!(
                    "khaen-rt-host: cannot open runtime: [{:?}] {err}",
                    err.code()
                );
                return ExitCode::from(1);
            }
        };

        // 启动静音（KHAEN_START_MUTED，默认 1）：在块循环/设备打开之前登记用户静音，
        // 避免部署/重启后 AES67 热流一到就直接出声。显式 KHAEN_START_MUTED=0 才跳过。
        if let Some(receipt) = apply_startup_mute(&mut runtime, settings.start_muted) {
            println!(
                "khaen-rt-host: startup mute requested (applied_block={}, idempotent={})",
                receipt.applied_block, receipt.idempotent
            );
        }

        // 方案先于设备校验/加载：文件/ABI/准入错误属于不可恢复的配置类错误，必须退出
        // （即使声卡此刻不在位）；设备缺失不影响方案加载与 version/graph_id 语义。
        // 启动 plan 与控制面共用同一份 content worker 配置（默认 0 = 单线程）。
        let content_workers = crate::control::core::content_worker_config();
        let mut initial_plan: Option<(Plan, u64)> = None;
        if let Some(path) = settings.plan_path.as_deref() {
            let startup = match load_startup_plan(path) {
                Ok(startup) => startup,
                Err(err) => {
                    eprintln!(
                        "khaen-rt-host: startup plan failed: [{}] {}",
                        err.code(),
                        err.message()
                    );
                    return ExitCode::from(err.exit_code());
                }
            };
            println!(
                "khaen-rt-host: plan preflight ok (graph_id {}, est. latency {} samples)",
                startup.graph_id, startup.latency_samples
            );
            if content_workers.workers > 0 {
                println!(
                    "khaen-rt-host: startup plan content_workers={} worker_cpu={:?}",
                    content_workers.workers, content_workers.cpu
                );
            }
            match runtime.apply_plan_with_workers(
                &startup.bytes,
                &AdmissionLimits::default(),
                content_workers.workers,
                content_workers.cpu,
            ) {
                Ok(version) => {
                    // 控制通道的 surface 补丁需要"最近一次已生效方案"作基线：这里按预检结果
                    // 再解码一次（启动期一次性开销；预检已证明能解码）。
                    match Plan::decode(&startup.bytes) {
                        Ok(plan) => initial_plan = Some((plan, version)),
                        Err(err) => {
                            eprintln!(
                                "khaen-rt-host: startup plan cannot be decoded for the control channel: {err}"
                            );
                            return ExitCode::from(2);
                        }
                    }
                    println!(
                        "khaen-rt-host: plan applied at version {version} (graph_id {})",
                        startup.graph_id
                    );
                }
                Err(err) => {
                    eprintln!("khaen-rt-host: plan rejected: [{:?}] {err}", err.code());
                    return ExitCode::from(1);
                }
            }
        }

        // 热重配追踪器（M3b）：块线程在块边界执行 channels_commit 时写，控制核心与状态文件读。
        // 没有控制通道时也创建（状态文件要如实报 generation/last_gap/last_result）。
        let reconfigure = crate::control::shared_tracker();
        // 设备实际播放速率的只读探测（控制线程在 status 里限频读 /proc/asound；RT 块路径
        // 一行不碰）。非 Linux 没有 /proc/asound -> None，status 如实报 null + 原因，不编数值。
        let device_rate_probe = std::sync::Arc::new(crate::control::core::DeviceRateProbe::new(
            settings.alsa_device.clone(),
            crate::app::default_proc_asound_root().map(Path::to_path_buf),
        ));
        // 跨进程控制通道：数据面优先——控制通道起不来只打印原因并继续，不退出进程。
        // 块线程是 Runtime 的唯一 owner；控制线程只发块边界命令并读状态快照。
        let mut bridge =
            ControlBridge::disabled().with_reconfigure(std::sync::Arc::clone(&reconfigure));
        let mut control_server: Option<crate::control::ControlServer> = None;
        // 控制核心句柄（校准测量线程在进程退出前要取消/join；只有控制通道起来才存在）。
        let mut shutdown_handle: Option<Arc<Mutex<crate::control::ControlCore>>> = None;
        if settings.control.enabled {
            let (command_tx, command_rx) = mpsc::channel();
            let snapshot: SharedSnapshot = Arc::new(Mutex::new(None));
            // RT 纯度自检槽：块线程写（调度/mlockall/栈/块时长），控制线程读（rt_purity op）。
            let rt_purity = Arc::new(crate::control::rt_purity::RtPurityState::new());
            // 进程内校准：配置非法只让 cal_* 保持 not_wired，数据面照常跑。
            // 命令通道是块线程的唯一入口：真机校准播放也要经它（不新开 socket/不换设备 owner）。
            let calibration = match crate::control::CalibrationConfig::from_env() {
                Ok(None) => None,
                Ok(Some(config)) => {
                    let factory =
                        crate::control::cal::engine::build_factory(&config, command_tx.clone());
                    println!(
                        "khaen-rt-host: in-process calibration enabled (engine {}, kind {}, simulated={}, artifact dir {})",
                        factory.engine_name(),
                        factory.kind().as_str(),
                        factory.simulated(),
                        config.artifact_dir.display()
                    );
                    Some(crate::control::CalibrationSetup { config, factory })
                }
                Err(err) => {
                    eprintln!(
                        "khaen-rt-host: calibration configuration rejected ({}); calibration ops stay not_wired",
                        err.message()
                    );
                    None
                }
            };
            let (initial_plan_value, initial_version) = match initial_plan {
                Some((plan, version)) => (Some(plan), version),
                None => (None, 0),
            };
            // 热重配协议上下文（M3b）：启动时的完整运行时配置 + 只读 /proc/asound 探测。
            let channels = crate::control::ChannelsConfig {
                config: settings.config.clone(),
                probe: Arc::new(crate::control::AlsaDeviceProbe::new(
                    settings.alsa_device.clone(),
                    Path::new("/proc/asound").to_path_buf(),
                )),
                input_source: Some(settings.input_source.clone()),
                input_mode_sources: Some(settings.input_mode_sources.clone()),
            };
            let core = ControlCore::new(ControlCoreConfig {
                data_plane_format: runtime.config().engine.clone(),
                limits: AdmissionLimits::default(),
                commands: command_tx,
                snapshot: Arc::clone(&snapshot),
                mode: khaen_host::control::RuntimeMode::Aes67,
                initial_plan: initial_plan_value,
                initial_version,
                command_timeout: crate::control::core::COMMAND_ACK_TIMEOUT,
                calibration,
                channels: Some(channels),
                reconfigure: Some(std::sync::Arc::clone(&reconfigure)),
                rt_purity: Some(std::sync::Arc::clone(&rt_purity)),
            })
            // status 的 device_rate/rate_asserted 由控制线程只读探测补齐（监督器未接线时）。
            .with_device_rate(std::sync::Arc::clone(&device_rate_probe));
            // 测试音会话槽：状态文件/桥读同一份（只有控制通道起来后才有）。
            let test_tone_shared: std::sync::Arc<crate::control::test_tone::TestToneSlot> =
                core.test_tone_shared();
            let core = Arc::new(Mutex::new(core));
            let core_handle = Arc::clone(&core);
            match crate::control::start(&settings.control, core) {
                Ok(server) => {
                    shutdown_handle = Some(core_handle);
                    if let Some(path) = server.socket_path() {
                        println!(
                            "khaen-rt-host: control channel listening on {} (KHAEN_CONTROL=off disables it)",
                            path.display()
                        );
                    }
                    control_server = Some(server);
                    bridge = ControlBridge::new(command_rx, snapshot, settings.stats_every)
                        .with_reconfigure(std::sync::Arc::clone(&reconfigure))
                        .with_test_tone(std::sync::Arc::clone(&test_tone_shared))
                        .with_rt_purity(rt_purity);
                }
                Err(err) => {
                    eprintln!(
                        "khaen-rt-host: control channel unavailable ({err}); data plane continues without runtime control"
                    );
                }
            }
        } else {
            println!("khaen-rt-host: control channel disabled by KHAEN_CONTROL=off");
        }

        let options = crate::recovery::LoopOptions {
            alsa_device: settings.alsa_device,
            proc_asound: Path::new("/proc/asound").to_path_buf(),
            status_file: settings.status_file,
            run_seconds: settings.run_seconds,
            stats_every: settings.stats_every,
            // 每路 mode 来源跟着启动配置走：状态文件的 input_buffers[].mode_source 要如实
            // 回答"adaptive 是缺省还是用户配的"。
            input_mode_sources: settings.input_mode_sources.clone(),
        };
        let mut pacer = crate::recovery::RealPacer::new();
        // control_server 必须活到块循环结束（Drop 时停止 accept 并移除 socket）。
        // 无论控制通道是否起来都走带桥的主循环：桥 disabled 时所有命令/快照操作是空操作
        // （与既有行为一致），但热重配追踪器始终是 app 的这一份（状态文件如实读它）。
        let exit = crate::recovery::drive_loop_with_control(
            &mut runtime,
            &options,
            &mut pacer,
            &mut bridge,
        )
        .0;
        // 数据面已停：先让进程内校准取消并等测量线程收尾（不把半截测量线程留到进程退出），
        // 再 Drop 控制通道句柄（停止 accept 并移除 socket 文件）。
        if let Some(handle) = shutdown_handle {
            match handle.lock() {
                Ok(mut core) => core.shutdown(),
                Err(poisoned) => poisoned.into_inner().shutdown(),
            }
        }
        #[cfg(unix)]
        drop(control_server);
        #[cfg(not(unix))]
        let _ = control_server;
        exit
    }
}

#[cfg(test)]
mod tests {
    use super::app;
    use crate::recovery::DeviceLifecycle;
    use khaen_host::aes67_input::{
        AdaptiveInputStats, Aes67InputConfig, Aes67InputStats, AsrcInputStats,
    };
    use khaen_host::alsa_backend::AlsaStats;
    use khaen_host::runtime::{ReceiverStats, RuntimeStatus};
    use khaen_host::safety::RuntimeState;
    use khaen_host::supervisor::{LifecycleState, SupervisorStatus};

    /// 每次**真的**改了静音都要留一条带稳定 source 的审计行（不真打 stdout 断言：
    /// 用可注入 sink 收行）。锁定两个要求：① 每个真实调用点都有专属 source；
    /// ② 幂等/没变化**不记**（否则 journal 刷屏，等于没有审计）。
    ///
    /// 所有断言都靠唯一的 applied_block 标记过滤，避免与并行测试的审计行互相干扰。
    #[test]
    fn every_real_mute_change_logs_one_sourced_audit_line() {
        let lines: std::sync::Arc<std::sync::Mutex<Vec<String>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = std::sync::Arc::clone(&lines);
        crate::set_mute_audit_sink(Some(std::sync::Arc::new(move |line: &str| {
            captured
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(line.to_string());
        })));
        let matching = |marker: &str| -> Vec<String> {
            lines
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter()
                .filter(|line| line.contains(marker))
                .cloned()
                .collect()
        };

        // 1) 启动 fail-closed 静音（source=startup）：真的变化记一条；幂等不记。
        crate::audit_startup_mute(&khaen_host::engine::MuteReceipt {
            mute: true,
            applied_block: 4_241,
            idempotent: false,
        });
        crate::audit_startup_mute(&khaen_host::engine::MuteReceipt {
            mute: true,
            applied_block: 4_241,
            idempotent: true,
        });
        let startup = matching("applied_block=4241");
        assert_eq!(startup.len(), 1, "{startup:?}");
        assert!(startup[0].contains("source=startup"), "{startup:?}");
        assert!(
            startup[0].contains("from=false") && startup[0].contains("to=true"),
            "the line must carry both values: {startup:?}"
        );

        // 2) 校准进入/离开（source=calibration）与热重配的临时静音/恢复（source=channels_commit：
        //    这两处语义不变，但同样只有在真的改静音时才留痕）。
        crate::control::command::audit_calibration_mute(
            &khaen_host::engine::MuteReceipt {
                mute: true,
                applied_block: 4_243,
                idempotent: false,
            },
            true,
        );
        crate::control::command::audit_calibration_mute(
            &khaen_host::engine::MuteReceipt {
                mute: false,
                applied_block: 4_244,
                idempotent: false,
            },
            false,
        );
        crate::control::command::audit_channels_commit_mute(
            &khaen_host::engine::MuteReceipt {
                mute: true,
                applied_block: 4_245,
                idempotent: false,
            },
            "temp",
            None,
        );
        crate::control::command::audit_channels_commit_mute(
            &khaen_host::engine::MuteReceipt {
                mute: false,
                applied_block: 4_246,
                idempotent: false,
            },
            "restore",
            Some(12),
        );
        assert_eq!(matching("source=calibration").len(), 2);
        let staging = matching("applied_block=4246");
        assert_eq!(staging.len(), 1, "{staging:?}");
        assert!(
            staging[0].contains("source=channels_commit") && staging[0].contains("gap_ms=12"),
            "{staging:?}"
        );
        assert_eq!(matching("applied_block=4245").len(), 1);

        // 3) 控制面真实调用点（core.rs）：ControlCore + 只回 Mute 回执的块线程替身。
        let (mut core, _engine_muted) = core_with_fake_data_plane();
        let muted: serde_json::Value =
            serde_json::from_str(&core.handle_line(r#"{"op":"mute","mute":true}"#)).expect("json");
        assert_eq!(muted["mute"], serde_json::json!(true), "{muted}");
        assert_eq!(muted["idempotent"], serde_json::json!(false), "{muted}");
        let first = matching("applied_block=4242");
        assert_eq!(first.len(), 1, "{first:?}");
        assert!(first[0].contains("source=control:mute"), "{first:?}");
        assert!(
            first[0].contains("from=false") && first[0].contains("to=true"),
            "{first:?}"
        );

        // 幂等重压：引擎没变 -> 不许再记一条（否则 daemon 每秒强制静音会把 journal 刷满）。
        let repeat: serde_json::Value =
            serde_json::from_str(&core.handle_line(r#"{"op":"mute","mute":true}"#)).expect("json");
        assert_eq!(repeat["idempotent"], serde_json::json!(true), "{repeat}");
        assert_eq!(
            matching("applied_block=4242").len(),
            1,
            "an idempotent mute must not be logged"
        );

        // 4) 用户解除静音（control:mute，真的变化 -> 一条），随后 surface=mode 的 commit 又把静音
        //    改回 true：这条既有语义必须留痕（source=commit_mode）——否则"谁把用户刚解除的静音
        //    改回去了"在 journal 里查不出来（2026-12-13 现场就是查不出来）。
        let unmuted: serde_json::Value =
            serde_json::from_str(&core.handle_line(r#"{"op":"mute","mute":false}"#)).expect("json");
        assert_eq!(unmuted["idempotent"], serde_json::json!(false), "{unmuted}");
        assert_eq!(matching("applied_block=4242").len(), 2);
        let prepared: serde_json::Value = serde_json::from_str(
            &core.handle_line(r#"{"op":"surface","surface":"mode","data":{"mode":"off"}}"#),
        )
        .expect("json");
        let token = prepared["engine_token"]
            .as_str()
            .expect("mode prepare token")
            .to_string();
        let committed: serde_json::Value = serde_json::from_str(
            &core.handle_line(&format!(r#"{{"op":"commit","engine_token":"{token}"}}"#)),
        )
        .expect("json");
        assert_eq!(committed["ok"], serde_json::json!(true), "{committed}");
        let all = matching("applied_block=4242");
        assert_eq!(all.len(), 3, "{all:?}");
        assert!(
            all[2].contains("source=commit_mode"),
            "a mode commit that changes the mute switch must be audited: {all:?}"
        );
        assert!(
            all.iter().all(|line| line.contains("source=")
                && line.contains("from=")
                && line.contains("to=")),
            "every audit line must carry source/from/to: {all:?}"
        );

        crate::set_mute_audit_sink(None);
    }

    /// 一个最小的“块线程替身”：只回 Mute 命令的回执（`idempotent` 由共享标志算出，与真实引擎
    /// “已相同就不排队”的语义一致）。applied_block 取一个**唯一值**，审计断言用它过滤并行噪声。
    fn core_with_fake_data_plane() -> (
        crate::control::ControlCore,
        std::sync::Arc<std::sync::Mutex<bool>>,
    ) {
        use crate::control::command::{CommandReply, ControlCommand};
        let (commands, command_rx) = std::sync::mpsc::channel();
        let snapshot = std::sync::Arc::new(std::sync::Mutex::new(None));
        let muted = std::sync::Arc::new(std::sync::Mutex::new(false));
        let engine_muted = std::sync::Arc::clone(&muted);
        std::thread::spawn(move || {
            while let Ok(command) = command_rx.recv() {
                if let ControlCommand::Mute { mute, ack } = command {
                    let mut engine = engine_muted
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let idempotent = *engine == mute;
                    *engine = mute;
                    let _ = ack.send(CommandReply::Mute {
                        mute,
                        applied_block: 4_242,
                        idempotent,
                    });
                }
            }
        });
        let core = crate::control::ControlCore::new(crate::control::ControlCoreConfig {
            data_plane_format: khaen_host::EngineConfig {
                block_frames: 128,
                sample_rate: 48_000,
                input_channels: 2,
                output_channels: 2,
            },
            limits: khaen_host::AdmissionLimits::default(),
            commands,
            snapshot,
            mode: khaen_host::control::RuntimeMode::Aes67,
            initial_plan: None,
            initial_version: 0,
            command_timeout: std::time::Duration::from_secs(2),
            calibration: None,
            channels: None,
            reconfigure: None,
            rt_purity: None,
        });
        (core, muted)
    }

    #[test]
    fn additional_streams_json_is_strict_and_validated() {
        let text = r#"[
            {"group":"239.69.1.2","port":5006,"payload_type":97,"channels":2,"map":[2,3],"jitter_frames":64},
            {"group":"239.69.1.3","port":5008,"payload_type":98,"channels":1,"map":[1]}
        ]"#;
        let streams = app::parse_additional_streams(text, 48_000, 128, 4, 192)
            .unwrap_or_else(|error| panic!("parse streams: {}", error.message()));
        assert_eq!(streams.len(), 2);
        assert_eq!(streams[0].multicast_addr.to_string(), "239.69.1.2");
        assert_eq!(streams[0].port, 5006);
        assert_eq!(streams[0].channels_map, vec![2, 3]);
        assert_eq!(streams[0].jitter_target_frames, 64);
        assert_eq!(
            streams[1].jitter_target_frames, 192,
            "default jitter inherited"
        );
        assert_eq!(streams[1].output_channels, 4);
        // 额外流也默认开自适应（这个文件格式没有每流 mode 字段）。
        assert!(
            streams.iter().all(|stream| stream.adaptive),
            "KHAEN_AES67_ADDITIONAL_STREAMS 的每一路都跑缺省 adaptive"
        );

        for bad in [
            r#"[{"group":"239.69.1.2","port":5006,"payload_type":97,"channels":2,"map":[2,3],"extra":1}]"#,
            r#"[{"group":"239.69.1.2","port":5006,"payload_type":97,"channels":2,"map":[4,3]}]"#,
            r#"[{"group":"239.69.1.2","port":5006,"payload_type":97,"channels":2,"map":[1]}]"#,
            r#"{"group":"239.69.1.2"}"#,
            r#"[{"group":"239.69.1.2","port":5006,"payload_type":97,"channels":2,"map":[2,3]},{"group":"239.69.1.2","port":5006,"payload_type":97,"channels":2,"map":[0,1]}]"#,
        ] {
            assert!(
                app::parse_additional_streams(bad, 48_000, 128, 4, 192).is_err(),
                "must reject {bad}"
            );
        }
    }

    fn status() -> RuntimeStatus {
        RuntimeStatus {
            state: RuntimeState::Running,
            fault: None,
            blocks: 12,
            latency: khaen_host::runtime::LatencyComposition {
                sample_rate_hz: 48_000,
                input_streams_considered: 1,
                input_jitter_target_frames: Some(192),
                asrc_target_fill_frames: Some(256),
                asrc_output_delay_frames: Some(37),
                block_frames: Some(128),
                device_buffer_frames: Some(512),
                reasons: Vec::new(),
            },
            input: khaen_host::aes67_input::Aes67InputStats {
                packets: 34,
                underruns: 2,
                jitter_fill: 192,
                ..Default::default()
            },
            input_streams: vec![khaen_host::aes67_input::Aes67InputStats {
                packets: 34,
                underruns: 2,
                jitter_fill: 192,
                ..Default::default()
            }],
            input_sources: Vec::new(),
            input_mode: "aes67",
            capture: None,
            output: AlsaStats::default(),
            receiver: ReceiverStats::default(),
            device: SupervisorStatus {
                state: LifecycleState::Absent,
                plan_rate: 48_000,
                device_rate: None,
                rate_asserted: false,
                last_error: None,
                attempts: 0,
                since_ms: 0,
            },
            device_rate: None,
            plan_rate: 48_000,
            rate_asserted: false,
            output_errors: 0,
            output_started: true,
            graph: Default::default(),
            switch_pending: false,
            muted: false,
            output_stage: Default::default(),
            input_paused: false,
            last_error: None,
            fault_latched: false,
            fault_auto_clear_blocks_left: 0,
        }
    }

    // ==== 设置文件 → 运行时输入表（latency_ms / mode 的 rt-host 侧落点）====

    /// 环境变量是**进程级全局状态**：几条测试靠 set_var/remove_var 构造输入，并行跑会互相踩。
    /// 用一把锁把它们串行（中毒不影响：里面只有临时 env 状态）。
    static ENV_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn lock_env() -> std::sync::MutexGuard<'static, ()> {
        ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 设置文件文本 → 运行时输入表（与 `build_aes67_inputs` 的 settings 分支同一实现）。
    fn runtime_inputs(text: &str) -> Result<app::SettingsInputs, String> {
        let settings =
            khaen_host::InputSettings::from_json(text).map_err(|error| error.to_string())?;
        app::runtime_inputs_from_settings(&settings, 48_000, 128, 16, 192)
            .map_err(|error| error.to_string())
    }

    fn two_streams(primary_extra: &str, second_extra: &str) -> String {
        format!(
            r#"{{"schema":"khaen-aes67-input/v1","streams":[{{"group":"239.69.16.150","port":5004,"payload_type":96,"channels":2,"map":[0,1]{primary_extra}}},{{"group":"239.69.16.151","port":5004,"payload_type":96,"channels":2,"map":[2,3]{second_extra}}}]}}"#
        )
    }

    /// KHAEN_JITTER_MIN_FRAMES：0 = 不设（旧行为）；否则必须落在 block_frames..=1536，
    /// 非法值 fail-closed（不静默夹取——静默夹取会让运维误以为设置已生效）。
    #[test]
    fn jitter_min_frames_validation_is_fail_closed() {
        assert_eq!(app::validate_jitter_min_frames(0, 128).expect("0 合法"), 0);
        assert_eq!(
            app::validate_jitter_min_frames(128, 128).expect("一块"),
            128
        );
        assert_eq!(app::validate_jitter_min_frames(384, 128).expect("384"), 384);
        assert_eq!(
            app::validate_jitter_min_frames(1536, 128).expect("上限"),
            1536
        );
        for bad in [1u64, 127, 1537, 4096] {
            let error = app::validate_jitter_min_frames(bad, 128).expect_err("越界必须拒绝");
            let message = error.message();
            assert!(message.contains("KHAEN_JITTER_MIN_FRAMES"), "{message}");
            assert!(message.contains(&bad.to_string()), "{message}");
            assert!(message.contains("128..=1536"), "{message}");
        }
    }

    /// 新契约：不配 latency_ms/mode ⇒ **缺省开自适应**，初始目标仍是 192 帧
    /// （48 kHz 下 4 ms，与 host 既有默认同值），来源如实标 `default`。
    ///
    /// 旧的 "缺省等价于 fixed" 断言按用户要求作废（默认就开自适应），
    /// 不是为了过测试保留旧默认——显式 fixed 的回退另有一条测试。
    #[test]
    fn settings_default_is_adaptive_at_four_ms_with_default_source() {
        let inputs = runtime_inputs(&two_streams("", "")).expect("default settings");
        let expected = Aes67InputConfig {
            multicast_addr: std::net::Ipv4Addr::new(239, 69, 16, 150),
            port: 5004,
            payload_type: 96,
            sample_rate: 48_000,
            channels: 2,
            channels_map: vec![0, 1],
            output_channels: 16,
            block_frames: 128,
            jitter_target_frames: 192,
            expected_ssrc: None,
            adaptive: true,
            adaptive_min_frames: 0,
        };
        assert_eq!(inputs.primary, expected, "缺省 = adaptive + 192 帧（4 ms）");
        assert_eq!(inputs.additional.len(), 1);
        assert!(inputs.additional[0].adaptive, "缺省每路都开自适应");
        assert_eq!(
            inputs.additional[0].jitter_target_frames, 192,
            "缺省仍是 4 ms = 192 帧"
        );
        assert_eq!(
            inputs.mode_sources,
            vec!["default", "default"],
            "没写 mode ⇒ 来源必须如实标 default（不是 config）"
        );
    }

    /// latency_ms 按毫秒换算成帧（不 clamp、不取整成错值）；显式 mode 才算 config，
    /// 显式 `mode:"fixed"` 必须能回退（用户设置优先于缺省）。
    #[test]
    fn settings_latency_and_explicit_mode_reach_the_runtime_config() {
        let inputs = runtime_inputs(&two_streams(
            r#","latency_ms":8.0,"mode":"adaptive""#,
            r#","latency_ms":2.5,"mode":"fixed""#,
        ))
        .expect("explicit settings");
        assert!(inputs.primary.adaptive, "mode=adaptive 必须进 config");
        assert_eq!(
            inputs.primary.jitter_target_frames, 384,
            "8 ms @48k = 384 帧"
        );
        assert!(
            !inputs.additional[0].adaptive,
            "显式 mode=fixed 必须回退到每路自锚"
        );
        assert_eq!(
            inputs.additional[0].jitter_target_frames, 120,
            "2.5 ms @48k = 120 帧"
        );
        assert_eq!(
            inputs.mode_sources,
            vec!["config", "config"],
            "显式写了 mode ⇒ 来源是 config"
        );
    }

    /// 只写 latency_ms、不写 mode：模式仍走缺省 adaptive（来源 default），毫秒照样进 config。
    #[test]
    fn settings_latency_without_mode_keeps_the_default_mode() {
        let inputs =
            runtime_inputs(&two_streams(r#","latency_ms":6.0"#, "")).expect("latency only");
        assert!(inputs.primary.adaptive, "没写 mode ⇒ 缺省 adaptive");
        assert_eq!(
            inputs.primary.jitter_target_frames, 288,
            "6 ms @48k = 288 帧"
        );
        assert_eq!(inputs.mode_sources, vec!["default", "default"]);
    }

    /// 验收证据：**没有任何配置文件**时，一条流最终是什么。
    ///
    /// 这不是拼出来的期望值：走真实启动路径（`app::build_settings` 就是 `run()` 用的那一份），
    /// 清掉设置文件相关环境变量让它落到手工 env 分支；再把这份 config 交给**真实的 host 输入
    /// 对象**（`Aes67Input::new` 构造期建控制器并发布快照，只分配抖动环、不碰 socket/ALSA），
    /// 最后经过状态文件同一套渲染（`input_buffer_views` + `render_input_buffers`）。
    ///
    /// 期望：`mode=adaptive`、`latency_frames=192`（48 kHz 下 4 ms）、`mode_source=default`。
    /// 实测依据就是这个断言本身（cargo test 会打印下面的真实取值顺序）。
    #[test]
    fn no_config_file_stream_ends_up_adaptive_at_192_frames_from_default() {
        let _guard = lock_env();
        for name in [
            khaen_host::AES67_INPUT_FILE_ENV,
            "KHAEN_AES67_SDP",
            "KHAEN_AES67_ADDITIONAL_STREAMS",
            "KHAEN_JITTER_FRAMES",
            "KHAEN_JITTER_MIN_FRAMES",
        ] {
            std::env::remove_var(name);
        }
        let settings = app::build_settings().unwrap_or_else(|error| panic!("{}", error.message()));

        // ① 启动配置本身：缺省 adaptive + 192 帧（4 ms @48k）+ 来源 default。
        assert!(
            settings.config.input.adaptive,
            "没有配置文件 ⇒ 缺省开自适应"
        );
        assert_eq!(
            settings.config.input.jitter_target_frames, 192,
            "48 kHz 下 192 帧 = 4 ms"
        );
        assert_eq!(settings.input_mode_sources, vec!["default"]);

        // ② 真实 host 输入对象：控制器在构造期建好并发布快照（不跑块循环）。
        let input = khaen_host::aes67_input::Aes67Input::new(settings.config.input.clone())
            .unwrap_or_else(|error| panic!("Aes67Input::new: {}", error.name()));
        // 引擎侧边界确认（host AdaptiveConfig::for_ring，本次不改）：下限 = 一块，
        // 上限由抖动环余量给出；初始 192 帧必须落在界内，且下限不低于一块。
        let snapshot = input.adaptive_snapshot_cell().snapshot();
        assert_eq!(snapshot.mode, "adaptive");
        assert_eq!(snapshot.target_frames, 192, "引擎收到的初始目标就是 4 ms");
        let block = settings.config.engine.block_frames as u64;
        let bounds = khaen_host::input_latency::AdaptiveConfig::for_ring(
            block,
            input.capacity_frames() as u64,
        )
        .bounds();
        assert_eq!(bounds.0, block, "下限就是一块（不低于一块）");
        assert_eq!(
            bounds.1, snapshot.max_frames,
            "引擎快照里的上限与 for_ring 同源（128 帧块 + 1024 帧环 ⇒ 512 帧 = 10.67 ms）"
        );
        assert!(
            (bounds.0..=bounds.1).contains(&snapshot.target_frames),
            "初始目标 {target} 必须在 [{low}, {high}] 内",
            target = snapshot.target_frames,
            low = bounds.0,
            high = bounds.1
        );
        let cell = input.adaptive_snapshot_cell().clone();
        let views = app::input_buffer_views(&[cell], &settings.input_mode_sources);

        // ③ 状态文件同一条渲染路径：input_buffers[] 的最终取值。
        let ids = app::input_stream_ids(&settings.config);
        let buffers = app::InputBuffersStatus {
            ids: &ids,
            views: &views,
            gaps: &[],
        };
        let stats = [input.stats()];
        let doc =
            app::render_input_buffers(&stats, Some(&buffers), settings.config.engine.sample_rate);
        let entry = &doc[0];
        assert_eq!(
            entry["stream_id"],
            serde_json::json!("239.69.0.1:5004"),
            "手工 env 的缺省端点"
        );
        assert_eq!(entry["mode"], serde_json::json!("adaptive"), "最终 mode");
        assert_eq!(
            entry["mode_source"],
            serde_json::json!("default"),
            "最终 mode_source：缺省给的，不是用户配的"
        );
        assert_eq!(
            entry["latency_frames"],
            serde_json::json!(192),
            "最终目标帧数（= 4 ms @ 48 kHz）"
        );
        assert_eq!(entry["target_ms"], serde_json::json!(4.0));
        assert_eq!(
            entry["starting"],
            serde_json::json!(true),
            "自适应刚构造：仍在启动预热"
        );
        // 交接用样例：真实渲染结果逐字段打印（cargo test -- --nocapture 可见）。
        println!("no-config-file input_buffers[0] = {entry}");
    }

    /// KHAEN_JITTER_MIN_FRAMES 的完整落点：env → build_settings → RuntimeConfig（主流 + 额外流）
    /// → 真实 host 输入对象的初始目标。手工 env（含 ADDITIONAL_STREAMS）与设置文件两条路径都要生效；
    /// 越界必须 fail-closed 并点名变量与范围。
    #[test]
    fn jitter_min_frames_env_reaches_primary_and_additional_streams() {
        let _guard = lock_env();
        struct EnvCleanup(&'static [&'static str]);
        impl Drop for EnvCleanup {
            fn drop(&mut self) {
                for name in self.0 {
                    std::env::remove_var(name);
                }
            }
        }
        const TOUCHED: &[&str] = &[
            khaen_host::AES67_INPUT_FILE_ENV,
            "KHAEN_AES67_ADDITIONAL_STREAMS",
            "KHAEN_AES67_SDP",
            "KHAEN_AES67_GROUP",
            "KHAEN_AES67_PORT",
            "KHAEN_AES67_PAYLOAD_TYPE",
            "KHAEN_AES67_CHANNELS",
            "KHAEN_AES67_MAP",
            "KHAEN_CHANNELS",
            "KHAEN_INPUT_CHANNELS",
            "KHAEN_JITTER_FRAMES",
            "KHAEN_JITTER_MIN_FRAMES",
        ];
        for name in TOUCHED {
            std::env::remove_var(name);
        }
        let _cleanup = EnvCleanup(TOUCHED);

        // ① 手工 env + ADDITIONAL_STREAMS：主流与额外流都带上下限；初始 192 被夹到 384。
        let streams_path = std::env::temp_dir().join(format!(
            "khaen-jitter-min-streams-{}.json",
            std::process::id()
        ));
        std::fs::write(
            &streams_path,
            r#"[{"group":"239.69.16.151","port":5004,"payload_type":96,"channels":2,"map":[2,3]}]"#,
        )
        .expect("write streams");
        std::env::set_var("KHAEN_AES67_ADDITIONAL_STREAMS", &streams_path);
        std::env::set_var("KHAEN_CHANNELS", "4");
        std::env::set_var("KHAEN_INPUT_CHANNELS", "4");
        std::env::set_var("KHAEN_AES67_CHANNELS", "2");
        std::env::set_var("KHAEN_AES67_MAP", "0,1");
        std::env::set_var("KHAEN_JITTER_FRAMES", "192");
        std::env::set_var("KHAEN_JITTER_MIN_FRAMES", "384");
        let manual = app::build_settings().unwrap_or_else(|error| panic!("{}", error.message()));
        assert_eq!(manual.config.input.adaptive_min_frames, 384, "主流下限");
        assert_eq!(manual.config.additional_inputs.len(), 1);
        assert_eq!(
            manual.config.additional_inputs[0].adaptive_min_frames, 384,
            "额外流下限"
        );
        let input = khaen_host::aes67_input::Aes67Input::new(manual.config.input.clone())
            .unwrap_or_else(|error| panic!("Aes67Input::new: {}", error.name()));
        let snapshot = input.adaptive_snapshot();
        assert_eq!(snapshot.target_frames, 384, "初始 192 被夹到下限 384");
        assert_eq!(snapshot.max_frames, 512, "128 块 + 1024 环 ⇒ 上限 512");
        let _ = std::fs::remove_file(&streams_path);
        std::env::remove_var("KHAEN_AES67_ADDITIONAL_STREAMS");

        // ② 设置文件路径（KHAEN_AES67_INPUT_FILE）：两路都带上下限。
        let input_path = std::env::temp_dir().join(format!(
            "khaen-jitter-min-input-{}.json",
            std::process::id()
        ));
        std::fs::write(
            &input_path,
            r#"{"schema":"khaen-aes67-input/v1","streams":[{"group":"239.69.16.150","port":5004,"payload_type":96,"channels":2,"map":[0,1]},{"group":"239.69.16.151","port":5004,"payload_type":96,"channels":2,"map":[2,3]}]}"#,
        )
        .expect("write settings");
        std::env::remove_var("KHAEN_AES67_GROUP");
        std::env::remove_var("KHAEN_AES67_CHANNELS");
        std::env::remove_var("KHAEN_AES67_MAP");
        std::env::set_var(khaen_host::AES67_INPUT_FILE_ENV, &input_path);
        let from_file = app::build_settings().unwrap_or_else(|error| panic!("{}", error.message()));
        assert_eq!(
            from_file.config.input.adaptive_min_frames, 384,
            "设置文件主流下限"
        );
        assert_eq!(from_file.config.additional_inputs.len(), 1);
        assert_eq!(
            from_file.config.additional_inputs[0].adaptive_min_frames, 384,
            "设置文件额外流下限"
        );
        let _ = std::fs::remove_file(&input_path);

        // ③ 越界：build_settings 必须 fail-closed，点名变量与范围。
        std::env::remove_var(khaen_host::AES67_INPUT_FILE_ENV);
        std::env::set_var("KHAEN_JITTER_MIN_FRAMES", "127");
        let error = match app::build_settings() {
            Ok(_) => panic!("低于一块必须拒绝"),
            Err(error) => error,
        };
        let message = error.message();
        assert!(message.contains("KHAEN_JITTER_MIN_FRAMES"), "{message}");
        assert!(message.contains("128..=1536"), "{message}");
    }

    /// 越界/未知 mode 必须报错（点名字段与范围），不静默 clamp、不静默 fixed。
    #[test]
    fn settings_reject_out_of_range_latency_and_unknown_mode() {
        for (extra, needle) in [
            (r#","latency_ms":0.5"#, "latency_ms"),
            (r#","latency_ms":60.0"#, "latency_ms"),
            (r#","mode":"bogus""#, "mode"),
        ] {
            let error = runtime_inputs(&two_streams(extra, "")).expect_err("must reject");
            assert!(
                error.contains(needle),
                "错误必须点名 {needle}，实际: {error}"
            );
        }
    }

    // ==== input_buffers（形状一次定死；有快照给真值，没有则 null + 具体原因）====

    fn fixed_stats(underruns: u64, target_frames: u64) -> Aes67InputStats {
        Aes67InputStats {
            underruns,
            adaptive: AdaptiveInputStats {
                mode: "fixed",
                mode_source: "default",
                target_frames,
                starting: false,
                adjustments: 0,
            },
            ..Aes67InputStats::default()
        }
    }

    fn adaptive_stats(target_frames: u64, starting: bool, adjustments: u64) -> Aes67InputStats {
        Aes67InputStats {
            adaptive: AdaptiveInputStats {
                mode: "adaptive",
                mode_source: "config",
                target_frames,
                starting,
                adjustments,
            },
            ..Aes67InputStats::default()
        }
    }

    /// 固定模式的输入缓冲视图（生产由 [app::input_buffer_view] 从 host 快照转出来；
    /// 测试直接构造同一类型，用真实形状断言 JSON，不依赖 RT 路径）。
    fn fixed_view(target_frames: u64) -> app::InputBufferView {
        app::InputBufferView {
            mode: "fixed",
            mode_source: "default",
            target_frames,
            starting: false,
            adjustments_count: 0,
            probe: None,
            recent_adjustments: Vec::new(),
            underruns_after_decrease: 0,
            // 探针默认关闭（生产默认）；需要时用 probed_view 打开。
            input_probe: khaen_host::input_probe::InputProbeSnapshot::default(),
        }
    }

    /// 自适应模式的输入缓冲视图（adjustments_count 由记录条数给出）。
    fn adaptive_view(
        target_frames: u64,
        starting: bool,
        probe: Option<app::ProbePeekView>,
        recent: Vec<app::AdjustmentView>,
    ) -> app::InputBufferView {
        app::InputBufferView {
            mode: "adaptive",
            mode_source: "config",
            target_frames,
            starting,
            adjustments_count: recent.len() as u64,
            probe,
            recent_adjustments: recent,
            underruns_after_decrease: 0,
            input_probe: khaen_host::input_probe::InputProbeSnapshot::default(),
        }
    }

    /// 打开了输入事件探针的视图（生产由 [app::input_buffer_view] 从 host 快照转出）。
    fn probed_view(
        events: &[khaen_host::input_probe::ProbeEvent],
        dropped: u64,
    ) -> app::InputBufferView {
        let mut view = fixed_view(192);
        view.input_probe = khaen_host::input_probe::InputProbeSnapshot {
            enabled: true,
            dropped,
            events: khaen_host::input_probe::ProbeLog::from_events(events),
        };
        view
    }

    /// 用真实渲染路径写一份状态文件再读回 JSON（probe 的输入只有视图这一条来源）。
    fn write_status_with_views(views: &[app::InputBufferView]) -> serde_json::Value {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "khaen-rt-host-status-probe-{}-{}.json",
            std::process::id(),
            views.len()
        ));
        let mut runtime = status();
        runtime.input_streams = vec![fixed_stats(0, 192); views.len()];
        let ids: Vec<app::InputStreamId> = (0..views.len())
            .map(|index| app::InputStreamId {
                stream_id: format!("239.69.16.{}:5004", 150 + index),
            })
            .collect();
        let buffers = buffers(&ids, views);
        app::write_status_file_ext(
            &path,
            &runtime,
            &DeviceLifecycle::new(),
            None,
            None,
            None,
            Some(&buffers),
        )
        .expect("write status file");
        let text = std::fs::read_to_string(&path).expect("read status file");
        let _ = std::fs::remove_file(&path);
        serde_json::from_str(&text).expect("status file must be valid JSON")
    }

    fn buffers<'a>(
        ids: &'a [app::InputStreamId],
        views: &'a [app::InputBufferView],
    ) -> app::InputBuffersStatus<'a> {
        app::InputBuffersStatus {
            ids,
            views,
            // 这个 helper 不造到达形态快照（另一条测试专门覆盖 gap）。
            gaps: &[],
        }
    }

    /// 每路 `gap` 是**加法字段** —— 有快照给真值（数值），没有给 reason（不填 0）。
    #[test]
    fn status_file_reports_rx_gap_per_stream() {
        let gap = khaen_host::aes67_input::RxGapStats {
            arrival_gap_p50_ms: 2,
            arrival_gap_p95_ms: 7,
            arrival_gap_p99_ms: 7,
            arrival_gap_max_ms: 7,
            arrival_gap_samples: 5,
            ring_low_water_frames: 0,
            starvation_windows: 2,
            starvation_last_ms: 48,
            gap_last_started_unix_ms: 1_797_021_936_015,
            packets_after_gap: 3,
            packets_after_gap_max: 3,
            late_drops_in_gap: 1,
            read_advance_max_frames: 128,
            reorder_depth_max_steady_pkts: 2,
            reorder_depth_max_after_reanchor_pkts: 3,
            reanchor_shift_max_frames: 1_128,
            ..Default::default()
        };
        let gaps = [gap];
        let mut path = std::env::temp_dir();
        path.push(format!(
            "khaen-rt-host-status-gap-{}.json",
            std::process::id()
        ));
        let mut runtime = status();
        runtime.input_streams = vec![fixed_stats(0, 192)];
        let ids = [app::InputStreamId {
            stream_id: String::from("239.69.67.1:5004"),
        }];
        let views = [fixed_view(192)];
        let buffers = app::InputBuffersStatus {
            ids: &ids,
            views: &views,
            gaps: &gaps,
        };
        app::write_status_file_ext(
            &path,
            &runtime,
            &DeviceLifecycle::new(),
            None,
            None,
            None,
            Some(&buffers),
        )
        .expect("write status file");
        let text = std::fs::read_to_string(&path).expect("read status file");
        let _ = std::fs::remove_file(&path);
        let doc: serde_json::Value = serde_json::from_str(&text).expect("json");
        let stream = &doc["input_streams"][0];
        // 形状是契约：字段名与分析脚本一一对应。
        for key in [
            "arrival_gap_p50_ms",
            "arrival_gap_p95_ms",
            "arrival_gap_p99_ms",
            "arrival_gap_max_ms",
            "arrival_gap_samples",
            "ring_low_water_frames",
            "starvation_windows",
            "starvation_max_ms",
            "starvation_total_ms",
            "starvation_last_ms",
            "gap_last_started_unix_ms",
            "packets_after_gap",
            "packets_after_gap_max",
            "late_drops_in_gap",
            "read_advance_max_frames",
            "read_advance_last_frames",
            "reorder_depth_max_steady_pkts",
            "reorder_depth_max_after_reanchor_pkts",
            "reanchor_shift_last_frames",
            "reanchor_shift_max_frames",
        ] {
            assert!(
                stream["gap"]
                    .get(key)
                    .is_some_and(serde_json::Value::is_number),
                "input_streams[0].gap 缺少数值字段 {key}: {}",
                stream["gap"]
            );
        }
        assert_eq!(stream["gap"]["arrival_gap_p99_ms"], serde_json::json!(7));
        assert_eq!(stream["gap"]["starvation_windows"], serde_json::json!(2));
        assert_eq!(
            stream["gap"]["reanchor_shift_max_frames"],
            serde_json::json!(1_128)
        );
        assert_eq!(stream["gap"]["ring_low_water_frames"], serde_json::json!(0));
        // 取不到快照：reason 说明为什么未知，而不是给一串 0。
        let absent = app::render_rx_gap(None);
        assert_eq!(
            absent["reason"],
            serde_json::json!(app::RX_GAP_SNAPSHOT_ABSENT_REASON)
        );
        assert!(absent.get("starvation_windows").is_none());
    }

    /// 没有快照（测试/旧入口）：能拿到的照给，拿不到的 null + 原因，绝不许填 0。
    #[test]
    fn input_buffers_without_snapshot_stays_null_with_reasons() {
        let doc = app::render_input_buffers(&[adaptive_stats(384, true, 3)], None, 48_000);
        let entry = &doc[0];
        assert!(entry["stream_id"].is_null());
        assert!(entry["stream_id_reason"]
            .as_str()
            .is_some_and(|text| !text.is_empty()));
        assert_eq!(entry["mode"], serde_json::json!("adaptive"));
        assert_eq!(entry["target_ms"], serde_json::json!(8.0));
        assert_eq!(entry["starting"], serde_json::json!(true));
        // 没有快照：probe / 调整记录 / 下调后欠载都只能是 null + 原因。
        assert!(entry["probe"].is_null());
        assert!(entry["probe_reason"]
            .as_str()
            .is_some_and(|text| !text.is_empty()));
        assert!(entry["adjustments"].is_null());
        assert_eq!(entry["adjustments_count"], serde_json::json!(3));
        assert!(entry["adjustments_reason"]
            .as_str()
            .is_some_and(|text| !text.is_empty()));
        assert!(entry["counters"]["underruns_after_decrease"].is_null());
        assert!(entry["counters"]["underruns_after_decrease_reason"]
            .as_str()
            .is_some_and(|text| !text.is_empty()));
        // not_due / skips 这条链上根本不存在：null + host 的稳定原因。
        for (counter, reason) in [
            ("not_due", khaen_host::aes67_input::NOT_DUE_ABSENT_REASON),
            ("skips", khaen_host::aes67_input::SKIPS_ABSENT_REASON),
        ] {
            assert!(entry["counters"][counter].is_null(), "{counter}");
            assert_eq!(
                entry["counters"][format!("{counter}_reason")],
                serde_json::json!(reason),
                "{counter} 的 null 必须带 host 的稳定原因"
            );
        }
    }

    /// fixed 模式（有快照）：真实值照给——probe 没样本时 null + 原因，
    /// underruns_after_decrease 是真实的 0，调整列表为空。
    #[test]
    fn input_buffers_fixed_stream_from_snapshot_fills_real_values() {
        let ids = vec![app::InputStreamId {
            stream_id: "239.69.16.150:5004".to_string(),
        }];
        let views = vec![fixed_view(192)];
        let doc =
            app::render_input_buffers(&[fixed_stats(5, 192)], Some(&buffers(&ids, &views)), 48_000);
        let entry = &doc[0];
        assert_eq!(entry["stream_id"], serde_json::json!("239.69.16.150:5004"));
        assert!(entry["stream_id_reason"].is_null());
        assert_eq!(entry["mode"], serde_json::json!("fixed"));
        assert_eq!(entry["mode_source"], serde_json::json!("default"));
        assert_eq!(entry["latency_frames"], serde_json::json!(192), "默认 4 ms");
        assert_eq!(entry["target_ms"], serde_json::json!(4.0));
        assert_eq!(entry["starting"], serde_json::json!(false));
        // 快照在、但还没有到达样本：null + 原因（不是 0）。
        assert!(entry["probe"].is_null());
        assert_eq!(
            entry["probe_reason"],
            serde_json::json!(app::INPUT_PROBE_ABSENT_REASON)
        );
        // fixed 恒 0 是真值，不是未知。
        assert_eq!(
            entry["counters"]["underruns_after_decrease"],
            serde_json::json!(0)
        );
        assert!(entry["counters"]["underruns_after_decrease_reason"].is_null());
        assert_eq!(
            entry["counters"]["underruns"],
            serde_json::json!(5),
            "underruns 是真实值"
        );
        // 0 次调整 = 事实上的空列表（可与「未知」区分）。
        assert_eq!(entry["adjustments"], serde_json::json!([]));
        assert_eq!(entry["adjustments_count"], serde_json::json!(0));
        assert!(entry["adjustments_reason"].is_null());
        assert!(entry["alignment"].is_null());
        assert_eq!(
            entry["alignment_reason"],
            serde_json::json!(app::INPUT_ALIGNMENT_REASON)
        );
    }

    /// adaptive 开、有 2 次调整（欠载抬升 + 迟到缺口抬升）、probe 有样本：
    /// "以前拿不到"的六个字段全变真值。
    ///
    /// 这段 JSON 就是给前端看的样例（真实字段名/类型；数值取自 128 帧块、margin 2 块的
    /// 控制器实际路径：欠载证据把 floor 抬到 448，随后迟到峰值把目标抬到缺口 512）。
    #[test]
    fn input_buffers_adaptive_stream_reports_probe_and_adjustments() {
        let ids = vec![app::InputStreamId {
            stream_id: "239.69.16.151:5004".to_string(),
        }];
        let views = vec![{
            let mut view = adaptive_view(
                512,
                false,
                Some(app::ProbePeekView {
                    min_ms: -0.5,
                    max_ms: 1.25,
                    samples: 42,
                }),
                vec![
                    app::AdjustmentView {
                        before_frames: 192,
                        after_frames: 448,
                        reason: "raise",
                        cause: "underrun_raise",
                        deficit_frames: 384,
                        floor_frames: 448,
                        at_ns: 3_000_000_000,
                    },
                    app::AdjustmentView {
                        before_frames: 448,
                        after_frames: 512,
                        reason: "raise",
                        cause: "deficit_raise",
                        deficit_frames: 512,
                        floor_frames: 448,
                        at_ns: 9_000_000_000,
                    },
                ],
            );
            view.underruns_after_decrease = 2;
            view
        }];
        let doc = app::render_input_buffers(
            &[adaptive_stats(512, false, 2)],
            Some(&buffers(&ids, &views)),
            48_000,
        );
        let entry = &doc[0];
        assert_eq!(entry["stream_id"], serde_json::json!("239.69.16.151:5004"));
        assert_eq!(entry["mode"], serde_json::json!("adaptive"));
        assert_eq!(entry["mode_source"], serde_json::json!("config"));
        assert_eq!(entry["starting"], serde_json::json!(false));
        assert_eq!(entry["latency_frames"], serde_json::json!(512));
        // 512 帧 @48k = 10.666… ms：与 rt-host 自己算的公式对得上，不硬编码小数位。
        let expected_ms = 512.0_f64 * 1000.0 / 48_000.0;
        assert!(
            (entry["target_ms"].as_f64().expect("number") - expected_ms).abs() < 1e-9,
            "target_ms 必须是 latency_frames * 1000 / plan_rate"
        );
        // probe：真值 + 原因为 null。
        assert_eq!(entry["probe"]["min_ms"], serde_json::json!(-0.5));
        assert_eq!(entry["probe"]["max_ms"], serde_json::json!(1.25));
        assert_eq!(entry["probe"]["samples"], serde_json::json!(42));
        assert!(entry["probe_reason"].is_null());
        // 最近调整：逐条真值（before/after/reason/cause/deficit/floor/at_ns），不是计数。
        assert_eq!(entry["adjustments_count"], serde_json::json!(2));
        assert!(entry["adjustments_reason"].is_null());
        let first = &entry["adjustments"][0];
        assert_eq!(first["before_frames"], serde_json::json!(192));
        assert_eq!(first["after_frames"], serde_json::json!(448));
        assert_eq!(first["reason"], serde_json::json!("raise"));
        // 控制器原因 + 决策依据（host AdjustmentRecord 的真值，不靠 reason 反推）。
        assert_eq!(first["cause"], serde_json::json!("underrun_raise"));
        assert_eq!(first["deficit_frames"], serde_json::json!(384));
        assert_eq!(first["floor_frames"], serde_json::json!(448));
        assert_eq!(first["at_ns"], serde_json::json!(3_000_000_000u64));
        let second = &entry["adjustments"][1];
        assert_eq!(second["before_frames"], serde_json::json!(448));
        assert_eq!(second["after_frames"], serde_json::json!(512));
        assert_eq!(second["reason"], serde_json::json!("raise"));
        assert_eq!(second["cause"], serde_json::json!("deficit_raise"));
        assert_eq!(second["deficit_frames"], serde_json::json!(512));
        assert_eq!(second["floor_frames"], serde_json::json!(448));
        assert_eq!(second["at_ns"], serde_json::json!(9_000_000_000u64));
        // 下调后欠载：真值。
        assert_eq!(
            entry["counters"]["underruns_after_decrease"],
            serde_json::json!(2)
        );
        assert!(entry["counters"]["underruns_after_decrease_reason"].is_null());
        // 给前端的样例（--nocapture 可见；字段名/类型即契约）。
        println!(
            "input_buffers sample: {}",
            serde_json::to_string_pretty(entry).expect("json")
        );
    }

    // ==== 输入事件探针（input_streams[].probe）====

    /// 关闭时只有一个键（不占体积；读方按 enabled 分流）。
    #[test]
    fn probe_disabled_renders_only_the_enabled_key() {
        let doc = write_status_with_views(&[fixed_view(192)]);
        let probe = &doc["input_streams"][0]["probe"];
        assert_eq!(probe, &serde_json::json!({ "enabled": false }));
        assert_eq!(
            probe.as_object().map(serde_json::Map::len),
            Some(1),
            "关闭时 probe 只允许 enabled 一个键"
        );
        assert!(
            doc["input_streams"][0]["packets"].is_number(),
            "其它字段保持原样（纯增量字段）"
        );
    }

    /// 开启时：dropped + 事件数组，顺序旧 → 新，字段名与 host 结构一一对应。
    #[test]
    fn probe_enabled_renders_structured_events_in_time_order() {
        use khaen_host::input_probe::{ProbeEvent, ReanchorTrigger};
        let events = [
            ProbeEvent::PrefillDone {
                at_ns: 1_000,
                fill_frames: 192,
            },
            ProbeEvent::Reanchor {
                at_ns: 2_000,
                trigger: ReanchorTrigger::Future,
                seq: 16_419,
                frame_start: 1_200,
                read: 0,
                written: 48,
                distance_to_write_cursor: 1_152,
                capacity: 1_152,
                prev_seq: Some(16_418),
            },
            ProbeEvent::Reanchor {
                at_ns: 3_000,
                trigger: ReanchorTrigger::Late,
                seq: 16_420,
                frame_start: -256,
                read: 4_096,
                written: 4_200,
                distance_to_write_cursor: 4_352,
                capacity: 1_152,
                prev_seq: None,
            },
            ProbeEvent::Overrun {
                at_ns: 4_000,
                seq: 16_421,
                frame_start: 5_200,
                read: 4_096,
                written: 5_100,
                distance_to_write_cursor: 64,
                capacity: 1_152,
            },
            ProbeEvent::LateDrop {
                at_ns: 5_000,
                seq: 16_422,
                frames: 128,
            },
            ProbeEvent::AsrcState {
                at_ns: 6_000,
                ratio_ppm: -120,
                ppm_estimate: -35,
                fill_frames: 384,
            },
            ProbeEvent::Underrun {
                at_ns: 7_000,
                stream: 1,
                read: 8_192,
                written: 8_192,
            },
            ProbeEvent::BlockStall {
                at_ns: 8_000,
                stream: 1,
                blocks: 8,
            },
        ];
        let doc = write_status_with_views(&[fixed_view(192), probed_view(&events, 5)]);
        let probe = &doc["input_streams"][1]["probe"];
        assert_eq!(probe["enabled"], serde_json::json!(true));
        assert_eq!(probe["dropped"], serde_json::json!(5));
        let list = probe["events"].as_array().expect("events array");
        assert_eq!(list.len(), events.len());
        // 顺序按时间：最新在后。
        let times: Vec<u64> = list
            .iter()
            .map(|event| event["at_ns"].as_u64().expect("at_ns"))
            .collect();
        assert_eq!(
            times,
            (1u64..=8).map(|index| index * 1_000).collect::<Vec<_>>()
        );
        let kinds: Vec<&str> = list
            .iter()
            .map(|event| event["kind"].as_str().expect("kind"))
            .collect();
        assert_eq!(
            kinds,
            vec![
                "prefill_done",
                "reanchor",
                "reanchor",
                "overrun",
                "late_drop",
                "asrc_state",
                "underrun",
                "block_stall",
            ]
        );
        // 每条事件都必须带墙钟毫秒（外部用它把 reanchor 对到发送端时间轴）；
        // 手工构造的快照没有墙钟 → 0（未知），绝不编造。
        for event in list {
            assert_eq!(event["at_unix_ms"], serde_json::json!(0));
        }
        // reanchor：两个方向各一份，字段与 host 结构一一对应。
        assert_eq!(list[1]["trigger"], serde_json::json!("future"));
        assert_eq!(list[1]["seq"], serde_json::json!(16_419));
        assert_eq!(list[1]["frame_start"], serde_json::json!(1_200));
        assert_eq!(list[1]["read"], serde_json::json!(0));
        assert_eq!(list[1]["prev_seq"], serde_json::json!(16_418));
        assert_eq!(list[2]["prev_seq"], serde_json::Value::Null);
        assert_eq!(list[1]["written"], serde_json::json!(48));
        assert_eq!(
            list[1]["distance_to_write_cursor"],
            serde_json::json!(1_152)
        );
        assert_eq!(list[1]["capacity"], serde_json::json!(1_152));
        assert_eq!(list[2]["trigger"], serde_json::json!("late"));
        assert!(
            list[2]["frame_start"].as_i64().expect("frame_start") < 0,
            "早于锚点的包必须如实给负数帧号"
        );
        // 其它事件的载荷字段。
        assert_eq!(list[0]["fill_frames"], serde_json::json!(192));
        assert_eq!(list[3]["distance_to_write_cursor"], serde_json::json!(64));
        assert_eq!(list[4]["frames"], serde_json::json!(128));
        // 重排/写回/丢弃的可观测面必须出现在流级状态里（字段名固定，口径与发送端对齐）。
        let mut streams = doc["input_streams"].as_array().expect("streams").iter();
        let stream = streams.next().expect("stream 0");
        for key in [
            "write_behind_accepted",
            "reorder_absorbed_ms",
            "reorder_depth_max_pkts",
            "reorder_depth_max_ms",
            "write_behind_window_ms",
            "read_cursor_lag_ms",
            "ring_capacity_factor_percent",
            "lost_sequence",
        ] {
            assert!(
                stream.get(key).is_some_and(serde_json::Value::is_number),
                "流级状态缺少数值字段 {key}: {stream}"
            );
        }
        assert_eq!(stream["ring_mode"], serde_json::json!("normal"));
        assert_eq!(list[5]["ratio_ppm"], serde_json::json!(-120));
        assert_eq!(list[5]["ppm_estimate"], serde_json::json!(-35));
        assert_eq!(list[5]["fill_frames"], serde_json::json!(384));
        assert_eq!(list[6]["stream"], serde_json::json!(1));
        assert_eq!(list[6]["read"], serde_json::json!(8_192));
        assert_eq!(list[7]["blocks"], serde_json::json!(8));
        for event in list {
            assert!(
                event["at_ns"].is_u64(),
                "每条事件都必须带单调时刻 ns: {event}"
            );
        }
        // 现场取数用的样例（--nocapture 可见；字段名/类型即契约）。
        println!(
            "input_streams sample: {}",
            serde_json::to_string(probe).expect("json")
        );
    }

    /// 只有测试/旧入口不带输入快照：probe 如实给 null + 原因（不编成 off）。
    #[test]
    fn probe_without_input_snapshot_is_null_with_reason() {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "khaen-rt-host-status-probe-none-{}.json",
            std::process::id()
        ));
        let runtime = status();
        app::write_status_file(&path, &runtime, &DeviceLifecycle::new()).expect("write");
        let text = std::fs::read_to_string(&path).expect("read");
        let _ = std::fs::remove_file(&path);
        let doc: serde_json::Value = serde_json::from_str(&text).expect("json");
        let probe = &doc["input_streams"][0]["probe"];
        assert!(probe["enabled"].is_null());
        assert_eq!(
            probe["reason"],
            serde_json::json!(app::INPUT_EVENT_PROBE_ABSENT_REASON)
        );
    }

    /// 调整原因的稳定字符串（与 aoip 控制器枚举一一对应）。
    #[test]
    fn adjustment_reason_names_are_stable() {
        use khaen_aoip_aes67::latency::Reason;
        assert_eq!(app::adjustment_reason_name(Reason::Startup), "startup");
        assert_eq!(app::adjustment_reason_name(Reason::Raise), "raise");
        assert_eq!(app::adjustment_reason_name(Reason::Lower), "lower");
    }

    /// 控制器原因的稳定字符串（与 host `AdaptiveCause::as_str` 一一对应）。
    ///
    /// 这四句就是前端 "控制器原因" 那列的机读契约：改名字等于改接口，必须同时改 host
    /// 的 `AdaptiveCause::as_str`（本函数只转发，不维护第二份映射表）。
    #[test]
    fn adaptive_cause_names_are_stable() {
        use khaen_host::input_latency::AdaptiveCause;
        assert_eq!(
            app::adaptive_cause_name(AdaptiveCause::UnderrunRaise),
            "underrun_raise"
        );
        assert_eq!(
            app::adaptive_cause_name(AdaptiveCause::DeficitRaise),
            "deficit_raise"
        );
        assert_eq!(
            app::adaptive_cause_name(AdaptiveCause::DrainAfterStable),
            "drain_after_stable"
        );
        assert_eq!(
            app::adaptive_cause_name(AdaptiveCause::FloorGuard),
            "floor_guard"
        );
    }

    /// host 快照 → 视图的映射（用真实的 `AdaptiveSnapshotCell` 快照，不手搓数据）。
    #[test]
    fn input_buffer_view_maps_a_real_host_snapshot() {
        let cell =
            khaen_host::aes67_input::AdaptiveSnapshotCell::new("adaptive", "config", 384, true);
        let view = app::input_buffer_view(&cell.snapshot());
        assert_eq!(view.mode, "adaptive");
        assert_eq!(view.mode_source, "config");
        assert_eq!(view.target_frames, 384);
        assert!(view.starting, "预热中必须如实映射");
        assert_eq!(view.adjustments_count, 0);
        assert!(view.probe.is_none(), "没有样本时是 None，不是 0 样本");
        assert!(view.recent_adjustments.is_empty());
        assert_eq!(view.underruns_after_decrease, 0);
    }

    /// 状态文件：每流一项、与 input_streams 同序、单行 JSON。
    #[test]
    fn status_file_reports_input_buffers_per_stream() {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "khaen-rt-host-status-buffers-{}.json",
            std::process::id()
        ));
        let mut runtime = status();
        runtime.plan_rate = 48_000;
        runtime.input_streams = vec![fixed_stats(2, 192), adaptive_stats(288, false, 1)];
        let ids = vec![
            app::InputStreamId {
                stream_id: "239.69.16.150:5004".to_string(),
            },
            app::InputStreamId {
                stream_id: "239.69.16.151:5004".to_string(),
            },
        ];
        let views = vec![
            fixed_view(192),
            adaptive_view(
                288,
                true,
                Some(app::ProbePeekView {
                    min_ms: -0.25,
                    max_ms: 0.75,
                    samples: 7,
                }),
                Vec::new(),
            ),
        ];
        app::write_status_file_ext(
            &path,
            &runtime,
            &DeviceLifecycle::new(),
            None,
            None,
            None,
            Some(&buffers(&ids, &views)),
        )
        .expect("write status file");
        let text = std::fs::read_to_string(&path).expect("read status file");
        let _ = std::fs::remove_file(&path);
        assert_eq!(text.matches('\n').count(), 1, "must be a single line");
        let doc: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
        let buffers = doc["input_buffers"]
            .as_array()
            .expect("input_buffers array");
        assert_eq!(buffers.len(), 2, "每流一项");
        assert_eq!(
            buffers[0]["stream_id"],
            serde_json::json!("239.69.16.150:5004")
        );
        assert_eq!(buffers[0]["latency_frames"], serde_json::json!(192));
        assert_eq!(buffers[0]["target_ms"], serde_json::json!(4.0));
        assert_eq!(
            buffers[1]["stream_id"],
            serde_json::json!("239.69.16.151:5004")
        );
        assert_eq!(buffers[1]["mode"], serde_json::json!("adaptive"));
        assert_eq!(buffers[1]["target_ms"], serde_json::json!(6.0));
        // probe / starting / 下调后欠载都是快照真值。
        assert_eq!(
            buffers[1]["starting"],
            serde_json::json!(true),
            "预热如实上报"
        );
        assert_eq!(buffers[1]["probe"]["samples"], serde_json::json!(7));
        assert_eq!(buffers[1]["probe"]["min_ms"], serde_json::json!(-0.25));
        assert_eq!(buffers[1]["probe"]["max_ms"], serde_json::json!(0.75));
        assert!(buffers[1]["probe_reason"].is_null());
        assert_eq!(
            buffers[1]["counters"]["underruns_after_decrease"],
            serde_json::json!(0)
        );
        // fixed 流还没有到达样本：null + 原因（不填 0），下调后欠载是真 0。
        assert!(buffers[0]["probe"].is_null());
        assert_eq!(
            buffers[0]["probe_reason"],
            serde_json::json!(app::INPUT_PROBE_ABSENT_REASON)
        );
        assert_eq!(
            buffers[0]["counters"]["underruns_after_decrease"],
            serde_json::json!(0)
        );
    }

    #[test]
    fn status_file_is_valid_single_line_json() {
        let mut path = std::env::temp_dir();
        path.push(format!("khaen-rt-host-status-{}.json", std::process::id()));
        app::write_status_file(&path, &status(), &DeviceLifecycle::new())
            .expect("write status file");
        let text = std::fs::read_to_string(&path).expect("read status file");
        let _ = std::fs::remove_file(&path);
        assert_eq!(text.matches('\n').count(), 1, "must be a single line");
        assert!(text.ends_with('\n'));
        let doc: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
        assert_eq!(doc["schema"], serde_json::json!("khaen-rt-status/v1"));
        assert_eq!(doc["blocks"], serde_json::json!(12));
        assert_eq!(doc["state"], serde_json::json!("running"));
        assert_eq!(doc["muted"], serde_json::json!(false));
        assert_eq!(doc["safe"], serde_json::json!(false));
        assert_eq!(doc["plan_rate"], serde_json::json!(48_000));
        assert_eq!(doc["device_rate"], serde_json::Value::Null);
        assert_eq!(doc["input"]["packets"], serde_json::json!(34));
        assert_eq!(doc["input"]["ssrc"], serde_json::Value::Null);
        assert_eq!(
            doc["input_streams"].as_array().map(Vec::len),
            Some(1),
            "per-stream stats must be an array (primary stream only in this fixture)"
        );
        assert_eq!(doc["input_streams"][0]["packets"], serde_json::json!(34));
        assert_eq!(doc["input_mode"], serde_json::json!("aes67"));
        assert_eq!(doc["capture"], serde_json::Value::Null);
        // latency：rt-host 实际构造的配置型延迟组成（非实测），与合成夹具一致。
        assert_eq!(
            doc["latency"]["source"],
            serde_json::json!("rt_host_runtime_config (configured, not measured)")
        );
        assert_eq!(doc["latency"]["sample_rate_hz"], serde_json::json!(48_000));
        assert_eq!(
            doc["latency"]["input_streams_considered"],
            serde_json::json!(1)
        );
        assert_eq!(
            doc["latency"]["input_jitter_target_frames"],
            serde_json::json!(192)
        );
        assert_eq!(
            doc["latency"]["asrc_target_fill_frames"],
            serde_json::json!(256)
        );
        assert_eq!(
            doc["latency"]["asrc_output_delay_frames"],
            serde_json::json!(37)
        );
        assert_eq!(doc["latency"]["block_frames"], serde_json::json!(128));
        assert_eq!(
            doc["latency"]["device_buffer_frames"],
            serde_json::json!(512)
        );
        assert_eq!(doc["latency"]["reasons"], serde_json::json!({}));
        // 未启用 ASRC 时 input.asrc 为 null（纯增量字段）。
        assert_eq!(doc["input"]["asrc"], serde_json::Value::Null);
        assert_eq!(doc["graph_id"], serde_json::Value::Null);
        assert_eq!(doc["last_error"], serde_json::Value::Null);
        // 设备缺失字段：present 时 absent_since/last_device_error 为 null、attempts=0。
        assert_eq!(doc["device_state"], serde_json::json!("present"));
        assert_eq!(doc["absent_since"], serde_json::Value::Null);
        assert_eq!(doc["reopen_attempts"], serde_json::json!(0));
        assert_eq!(doc["last_device_error"], serde_json::Value::Null);
        // 原子替换：临时文件不残留。
        assert!(!path.with_extension("tmp").exists());
    }

    /// latency 对象：取不到/不适用的字段给 null 并在 reasons 写原因，不编数值。
    #[test]
    fn status_file_reports_latency_nulls_with_reasons() {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "khaen-rt-host-status-latency-{}.json",
            std::process::id()
        ));
        let mut fixture = status();
        fixture.latency = khaen_host::runtime::LatencyComposition {
            sample_rate_hz: 48_000,
            block_frames: Some(128),
            reasons: vec![
                (
                    "input_jitter_target_frames",
                    "input_mode is alsa_capture: no AES67 input stream".to_string(),
                ),
                (
                    "device_buffer_frames",
                    "output backend not started".to_string(),
                ),
            ],
            ..Default::default()
        };
        app::write_status_file(&path, &fixture, &DeviceLifecycle::new())
            .expect("write status file");
        let text = std::fs::read_to_string(&path).expect("read status file");
        let _ = std::fs::remove_file(&path);
        let doc: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
        let latency = &doc["latency"];
        assert_eq!(
            latency["source"],
            serde_json::json!("rt_host_runtime_config (configured, not measured)")
        );
        assert_eq!(latency["sample_rate_hz"], serde_json::json!(48_000));
        assert_eq!(latency["input_streams_considered"], serde_json::json!(0));
        assert_eq!(
            latency["input_jitter_target_frames"],
            serde_json::Value::Null
        );
        assert_eq!(latency["asrc_target_fill_frames"], serde_json::Value::Null);
        assert_eq!(latency["asrc_output_delay_frames"], serde_json::Value::Null);
        assert_eq!(latency["block_frames"], serde_json::json!(128));
        assert_eq!(latency["device_buffer_frames"], serde_json::Value::Null);
        assert_eq!(
            latency["reasons"]["input_jitter_target_frames"],
            serde_json::json!("input_mode is alsa_capture: no AES67 input stream")
        );
        assert_eq!(
            latency["reasons"]["device_buffer_frames"],
            serde_json::json!("output backend not started")
        );
    }

    /// D-049：`input_streams[]` 每路带收包侧源状态（加法字段）。
    ///
    /// `source_absent` 是**状态不是故障**：顶层 `state`/`fault_latched` 不受影响；
    /// 取不到快照（采集模式/旧入口）时给 null + 原因，不填 false。
    #[test]
    fn status_file_reports_receive_side_source_state() {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "khaen-rt-host-status-source-{}.json",
            std::process::id()
        ));
        let mut runtime_status = status();
        runtime_status.input_sources = vec![khaen_host::runtime::InputSourceStatus {
            stream: 0,
            source_absent: true,
            absent_ms: Some(321),
            reason: Some(khaen_host::runtime::source_absence::SOURCE_SILENT),
        }];
        app::write_status_file(&path, &runtime_status, &DeviceLifecycle::new())
            .expect("write status file");
        let text = std::fs::read_to_string(&path).expect("read status file");
        let _ = std::fs::remove_file(&path);
        let doc: serde_json::Value = serde_json::from_str(&text).expect("json");
        let stream = &doc["input_streams"][0];
        assert_eq!(stream["source_absent"], serde_json::json!(true));
        assert_eq!(stream["absent_ms"], serde_json::json!(321));
        assert_eq!(stream["reason"], serde_json::json!("source_silent"));
        // 源缺席只是状态：顶层故障/锁存标志必须不动。
        assert_eq!(doc["state"], serde_json::json!("running"));
        assert_eq!(doc["fault_latched"], serde_json::json!(false));

        // 取不到快照（采集模式/旧入口）：null + 原因，不填 false。
        let mut absent = status();
        absent.input_mode = "alsa_capture";
        app::write_status_file(&path, &absent, &DeviceLifecycle::new()).expect("write status file");
        let text = std::fs::read_to_string(&path).expect("read status file");
        let _ = std::fs::remove_file(&path);
        let doc: serde_json::Value = serde_json::from_str(&text).expect("json");
        let stream = &doc["input_streams"][0];
        assert!(stream["source_absent"].is_null());
        assert!(stream["absent_ms"].is_null());
        assert_eq!(
            stream["reason"],
            serde_json::json!(app::SOURCE_STATUS_UNAVAILABLE)
        );
    }

    #[test]
    fn status_file_reports_capture_stats_in_capture_mode() {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "khaen-rt-host-status-capture-{}.json",
            std::process::id()
        ));
        let mut runtime_status = status();
        runtime_status.input_mode = "alsa_capture";
        runtime_status.capture = Some(khaen_host::capture::CaptureStats {
            blocks_captured: 7,
            frames_captured: 896,
            frames_delivered: 768,
            blocks_skipped: 1,
            frames_dropped: 128,
            partial_blocks: 0,
            queue_full: 0,
            underruns: 2,
            xruns: 1,
            read_errors: 0,
            recycle_full: 0,
            running: true,
            last_error: Some("xrun: underrun"),
        });
        app::write_status_file(&path, &runtime_status, &DeviceLifecycle::new())
            .expect("write status file");
        let text = std::fs::read_to_string(&path).expect("read status file");
        let _ = std::fs::remove_file(&path);
        let doc: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
        assert_eq!(doc["input_mode"], serde_json::json!("alsa_capture"));
        assert_eq!(doc["capture"]["blocks_captured"], serde_json::json!(7));
        assert_eq!(doc["capture"]["underruns"], serde_json::json!(2));
        assert_eq!(doc["capture"]["xruns"], serde_json::json!(1));
        assert_eq!(doc["capture"]["running"], serde_json::json!(true));
        assert_eq!(
            doc["capture"]["last_error"],
            serde_json::json!("xrun: underrun")
        );
    }

    #[test]
    fn status_file_reports_asrc_snapshot() {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "khaen-rt-host-status-asrc-{}.json",
            std::process::id()
        ));
        let mut runtime = status();
        runtime.input.asrc = Some(AsrcInputStats {
            enabled: true,
            ratio_ppm: -200,
            ppm_estimate: -199,
            fill_frames: 256,
            last_error: Some("ERR_ASRC_PROCESS"),
        });
        runtime.input.asrc_bypasses = 3;
        app::write_status_file(&path, &runtime, &DeviceLifecycle::new())
            .expect("write status file");
        let text = std::fs::read_to_string(&path).expect("read status file");
        let _ = std::fs::remove_file(&path);
        let doc: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
        assert_eq!(doc["input"]["asrc"]["enabled"], serde_json::json!(true));
        assert_eq!(doc["input"]["asrc"]["ratio_ppm"], serde_json::json!(-200));
        assert_eq!(
            doc["input"]["asrc"]["ppm_estimate"],
            serde_json::json!(-199)
        );
        assert_eq!(doc["input"]["asrc"]["fill_frames"], serde_json::json!(256));
        assert_eq!(
            doc["input"]["asrc"]["last_error"],
            serde_json::json!("ERR_ASRC_PROCESS")
        );
    }

    #[test]
    fn status_file_includes_format_and_reconfigure_delta() {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "khaen-rt-host-status-hot-{}.json",
            std::process::id()
        ));
        let tracker = crate::control::ReconfigureTracker {
            generation: 3,
            last_gap_ms: Some(37),
            last_result: Some(serde_json::json!({
                "ok": true,
                "applied": true,
                "gap_ms": 37,
                "note": "\"quoted\" 文本要正确转义",
            })),
            ..crate::control::ReconfigureTracker::default()
        };
        let format = khaen_host::engine::EngineConfig {
            block_frames: 128,
            sample_rate: 48_000,
            input_channels: 4,
            output_channels: 4,
        };
        // 测试音会话槽（active 状态）：状态文件同样要上报 speaker_test 增量字段。
        let test_tone = crate::control::test_tone::TestToneSlot::shared();
        let progress = std::sync::Arc::new(khaen_host::runtime::CalibrationProgress::new(10));
        let request = crate::control::test_tone::TestToneRequest {
            dac: 3,
            ms: 1_000,
            kind: crate::control::test_tone::TestToneKind::Sine,
            freq_hz: Some(1_000.0),
            level_db: -30.0,
        };
        test_tone.install(&request, progress, 10, 128, 48_000);
        app::write_status_file_ext(
            &path,
            &status(),
            &DeviceLifecycle::new(),
            Some(&format),
            Some(&tracker),
            Some(&test_tone),
            None,
        )
        .expect("write status file with deltas");
        let text = std::fs::read_to_string(&path).expect("read status file");
        let _ = std::fs::remove_file(&path);
        assert_eq!(text.matches('\n').count(), 1, "must be a single line");
        let doc: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
        // schema 不变：只加向后兼容的增量字段。
        assert_eq!(doc["schema"], serde_json::json!("khaen-rt-status/v1"));
        assert_eq!(doc["blocks"], serde_json::json!(12));
        assert_eq!(doc["format"]["block_frames"], serde_json::json!(128));
        assert_eq!(doc["format"]["sample_rate"], serde_json::json!(48_000));
        assert_eq!(doc["format"]["channels"], serde_json::json!(4));
        assert_eq!(doc["reconfigure"]["generation"], serde_json::json!(3));
        assert_eq!(doc["reconfigure"]["last_gap_ms"], serde_json::json!(37));
        assert_eq!(
            doc["reconfigure"]["last_result"]["applied"],
            serde_json::json!(true)
        );
        assert_eq!(
            doc["reconfigure"]["last_result"]["note"],
            serde_json::json!("\"quoted\" 文本要正确转义")
        );
        // 测试音增量字段：只有目标 DAC + 种类 + 剩余时间。
        assert_eq!(doc["speaker_test"]["active"], serde_json::json!(true));
        assert_eq!(doc["speaker_test"]["dac"], serde_json::json!(3));
        assert_eq!(doc["speaker_test"]["kind"], serde_json::json!("sine"));
        assert_eq!(doc["speaker_test"]["remaining_ms"], serde_json::json!(26));

        // 旧入口（不带增量参数）仍写 `null`，老调用方/测试行为不变。
        app::write_status_file(&path, &status(), &DeviceLifecycle::new())
            .expect("write legacy status file");
        let text = std::fs::read_to_string(&path).expect("read legacy status file");
        let _ = std::fs::remove_file(&path);
        let doc: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
        assert!(doc["format"].is_null());
        assert!(doc["reconfigure"].is_null());
        assert!(doc["speaker_test"].is_null());
    }

    #[test]
    fn status_file_marks_absent_device_safe_and_escapes_error() {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "khaen-rt-host-status-absent-{}.json",
            std::process::id()
        ));
        let mut lifecycle = DeviceLifecycle::new();
        // 设备缺失：safe 必须为 true（fail-closed），并带上缺失起点/重开次数/错误文本。
        lifecycle.note_absent(1_234, "alsa pcm disconnected: \"hot\" \\ path");
        let _ = lifecycle.note_attempt(1_234);
        let _ = lifecycle.note_attempt(3_234);
        app::write_status_file(&path, &status(), &lifecycle).expect("write status file");
        let text = std::fs::read_to_string(&path).expect("read status file");
        let _ = std::fs::remove_file(&path);
        let doc: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
        assert_eq!(doc["schema"], serde_json::json!("khaen-rt-status/v1"));
        assert_eq!(doc["device_state"], serde_json::json!("absent"));
        assert_eq!(doc["safe"], serde_json::json!(true));
        assert_eq!(doc["absent_since"], serde_json::json!(1_234));
        assert_eq!(doc["reopen_attempts"], serde_json::json!(2));
        // 错误文本里的引号/反斜杠必须被 JSON 正确转义（否则状态文件不是合法 JSON）。
        assert_eq!(
            doc["last_device_error"],
            serde_json::json!("alsa pcm disconnected: \"hot\" \\ path")
        );

        // 恢复后：present，absent_since 回到 null、attempts 清零；last_device_error 保留"最近一次"语义。
        lifecycle.note_recovered(9_000);
        app::write_status_file(&path, &status(), &lifecycle).expect("write recovered status file");
        let text = std::fs::read_to_string(&path).expect("read status file");
        let _ = std::fs::remove_file(&path);
        let doc: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
        assert_eq!(doc["device_state"], serde_json::json!("present"));
        assert_eq!(doc["safe"], serde_json::json!(false));
        assert_eq!(doc["absent_since"], serde_json::Value::Null);
        assert_eq!(doc["reopen_attempts"], serde_json::json!(0));
        assert_eq!(
            doc["last_device_error"],
            serde_json::json!("alsa pcm disconnected: \"hot\" \\ path")
        );
    }

    use std::sync::atomic::{AtomicU32, Ordering};

    use khaen_core::plan::{
        ContentSection, CrossoverFilter, CrossoverSection, Fold, MatrixSection, Plan,
        ProtectionEntry, ProtectionSection, RoutingSection,
    };

    static TEMP_COUNTER: AtomicU32 = AtomicU32::new(0);

    fn temp_plan_path(tag: &str) -> std::path::PathBuf {
        let unique = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        std::env::temp_dir().join(format!(
            "khaen-rt-host-plan-{}-{}-{}.bin",
            std::process::id(),
            tag,
            unique
        ))
    }

    /// 全恒等方案 + crossover 每 lane 一条 `taps` 抽头 FIR（lane 0 冲激，其余静音）。
    fn fir_plan(lanes: u16, taps: usize) -> Vec<u8> {
        let folds: Vec<Fold> = (0..lanes)
            .map(|lane| Fold {
                src: lane,
                dst: lane,
                gain: 1.0,
                filter: None,
            })
            .collect();
        let filters: Vec<CrossoverFilter> = (0..lanes)
            .map(|lane| {
                let mut coeffs = vec![0.0f32; taps];
                if lane == 0 {
                    coeffs[0] = 1.0;
                }
                CrossoverFilter::fir(lane, coeffs)
            })
            .collect();
        let mut matrix_coeffs = vec![0.0f32; usize::from(lanes) * usize::from(lanes)];
        for lane in 0..usize::from(lanes) {
            matrix_coeffs[lane * usize::from(lanes) + lane] = 1.0;
        }
        let entries: Vec<ProtectionEntry> = (0..lanes)
            .map(|lane| ProtectionEntry {
                lane,
                delay: 0,
                polarity: 1,
                gain_db: 0.0,
                peq: Vec::new(),
            })
            .collect();
        let plan = Plan {
            post_fir: None,
            block_size: 128,
            sample_rate: 48_000,
            content: Some(ContentSection {
                in_channels: lanes,
                out_lanes: lanes,
                folds,
            }),
            crossover: Some(CrossoverSection { lanes, filters }),
            matrix: Some(MatrixSection {
                bands: Vec::new(),
                rows: lanes,
                cols: lanes,
                decimation: 1,
                interpolation: 1,
                taps: 1,
                coeffs: matrix_coeffs,
            }),
            protection: Some(ProtectionSection { lanes, entries }),
            routing: Some(RoutingSection {
                dac_channels: lanes,
                routes: (0..lanes).map(|lane| (lane, lane)).collect(),
            }),
        };
        plan.encode_checked().expect("encode fir plan")
    }

    #[test]
    fn parses_alsa_device_names() {
        assert_eq!(
            app::parse_alsa_device("hw:0"),
            Some(app::AlsaCard::Index(0))
        );
        assert_eq!(
            app::parse_alsa_device("hw:2,1"),
            Some(app::AlsaCard::Index(2))
        );
        assert_eq!(
            app::parse_alsa_device("hw:CARD=UltraLitemk5,DEV=0"),
            Some(app::AlsaCard::Id("UltraLitemk5".to_string()))
        );
        assert_eq!(app::parse_alsa_device("default"), None);
        assert_eq!(app::parse_alsa_device("plughw:CARD=MOTU"), None);
        assert_eq!(app::device_pcm_index("hw:0"), 0);
        assert_eq!(app::device_pcm_index("hw:2,1"), 1);
        assert_eq!(app::device_pcm_index("hw:CARD=UltraLitemk5,DEV=0"), 0);
        assert_eq!(app::device_pcm_index("hw:CARD=UltraLitemk5,DEV=3"), 3);
    }

    #[test]
    fn resolves_card_index_from_cards_text() {
        let cards = " 0 [UltraLitemk5   ]: USB-Audio - UltraLite-mk5\n                      MOTU UltraLite-mk5 at usb-0000:00:14.0-2.1, high speed\n 1 [U18dB          ]: USB-Audio - Umik-1  Gain: 18dB\n";
        assert_eq!(app::card_index_for_id(cards, "UltraLitemk5"), Some(0));
        assert_eq!(app::card_index_for_id(cards, "U18dB"), Some(1));
        assert_eq!(app::card_index_for_id(cards, "MOTU"), None);
        assert_eq!(
            app::resolve_card_index("hw:CARD=UltraLitemk5,DEV=0", cards),
            Some(0)
        );
        assert_eq!(app::resolve_card_index("hw:4,0", cards), Some(4));
        assert_eq!(app::resolve_card_index("default", cards), None);
    }

    #[test]
    fn parses_hw_params_rate_and_reads_proc_tree() {
        assert_eq!(app::parse_hw_params_rate("closed\n"), None);
        assert_eq!(
            app::parse_hw_params_rate(
                "access: RW_INTERLEAVED\nformat: S24_3LE\nrate: 192000 (192000/1)\nchannels: 22\n"
            ),
            Some(192_000)
        );
        assert_eq!(
            app::parse_hw_params_rate("rate: 48000 (48000/1)\n"),
            Some(48_000)
        );

        let root = std::env::temp_dir().join(format!(
            "khaen-rt-host-proc-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let sub = root.join("card0").join("pcm0p").join("sub0");
        std::fs::create_dir_all(&sub).expect("proc tree");
        std::fs::write(sub.join("hw_params"), "rate: 192000 (192000/1)\n").expect("hw_params");
        assert_eq!(app::read_hw_rate(&root, 0, 0), Some(192_000));
        assert_eq!(app::read_hw_rate(&root, 1, 0), None);
        std::fs::remove_dir_all(&root).expect("cleanup");
    }

    #[test]
    fn device_rate_mismatch_fails_closed() {
        assert_eq!(app::check_device_rate(48_000, Some(48_000)), Ok(()));
        assert_eq!(app::check_device_rate(48_000, None), Ok(()));
        assert_eq!(
            app::check_device_rate(48_000, Some(192_000)),
            Err(app::DEVICE_RATE_MISMATCH)
        );
    }

    /// `stream0` 的 `Momentary freq = N Hz` 是兜底速率来源；只认 `Playback:` 段。
    #[test]
    fn stream0_momentary_freq_is_the_fallback_rate_source() {
        // 真机形态（2026-12-14 N150 MOTU UltraLite-mk5 的 /proc/asound/card2/stream0 摘录）。
        let motu = "MOTU UltraLite mk5 at usb-0000:00:14.0-1, high speed : USB Audio\n\nPlayback:\n  Status: Running\n    Interface = 1\n    Altset = 1\n    Packet Size = 192\n    Momentary freq = 48000 Hz (0x6.0000)\n\nCapture:\n  Status: Stop\n";
        assert_eq!(app::parse_stream0_rate(motu), Some(48_000));
        // 只有 Capture 段的频点是另一条流：不拿来当播放速率。
        let capture_only =
            "Playback:\n  Status: Stop\n\nCapture:\n    Momentary freq = 96000 Hz (0xc.0000)\n";
        assert_eq!(app::parse_stream0_rate(capture_only), None);
        // 没有分段标题（简化 fixture/老内核）：全文可读。
        assert_eq!(
            app::parse_stream0_rate("Momentary freq = 44100 Hz (0x5.8300)\n"),
            Some(44_100)
        );
        // 格式异常：不编（缺单位/非数字/0 Hz/空文件）。
        assert_eq!(app::parse_stream0_rate("Momentary freq = 48000\n"), None);
        assert_eq!(app::parse_stream0_rate("Momentary freq = fast Hz\n"), None);
        assert_eq!(app::parse_stream0_rate("Momentary freq = 0 Hz\n"), None);
        assert_eq!(app::parse_stream0_rate(""), None);
    }

    /// `hw_params` 优先、`stream0` 兜底；两者都没有 = `None` + 原因（**不编**）。
    #[test]
    fn read_device_rate_prefers_hw_params_and_falls_back_to_stream0() {
        let root = std::env::temp_dir().join(format!(
            "khaen-rt-host-device-rate-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        for (path, text) in [
            // card0：两个来源都有 -> 取 hw_params。
            (
                "card0/pcm0p/sub0/hw_params",
                "access: MMAP_INTERLEAVED\nchannels: 22\nrate: 48000 (48000/1)\n",
            ),
            (
                "card0/stream0",
                "Playback:\n  Status: Running\n    Momentary freq = 44100 Hz (0x5.8300)\n",
            ),
            // card1：hw_params 报 closed、只有 stream0 -> 兜底 stream0。
            ("card1/pcm0p/sub0/hw_params", "closed\n"),
            (
                "card1/stream0",
                "Playback:\n  Status: Running\n    Momentary freq = 96000 Hz (0xc.0000)\n",
            ),
            // card2：hw_params 格式异常 + stream0 正常 -> 仍是 stream0。
            ("card2/pcm0p/sub0/hw_params", "rate: fast (fast/1)\n"),
            (
                "card2/stream0",
                "Playback:\n    Momentary freq = 192000 Hz (0x18.0000)\n",
            ),
            // card3：两个来源都没有速率行。
            ("card3/pcm0p/sub0/hw_params", "closed\n"),
            // card4：rate 行格式异常且没有 stream0。
            ("card4/pcm0p/sub0/hw_params", "rate: fast (fast/1)\n"),
        ] {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("proc dir");
            std::fs::write(&path, text).expect("proc file");
        }

        let reading = app::read_device_rate(Some(&root), 0, 0);
        assert_eq!(reading.rate, Some(48_000));
        assert_eq!(reading.source, Some(app::RateSource::HwParams));
        assert_eq!(reading.reason, None);
        assert_eq!(reading.card, Some(0));
        assert_eq!(reading.pcm, 0);

        let fallback = app::read_device_rate(Some(&root), 1, 0);
        assert_eq!(fallback.rate, Some(96_000));
        assert_eq!(fallback.source, Some(app::RateSource::Stream0));

        let malformed = app::read_device_rate(Some(&root), 2, 0);
        assert_eq!(malformed.rate, Some(192_000));
        assert_eq!(malformed.source, Some(app::RateSource::Stream0));

        // 两者都没有：null + 两个来源的真实原因（点名文件），不编数值。
        let unread = app::read_device_rate(Some(&root), 3, 0);
        assert_eq!(unread.rate, None);
        assert_eq!(unread.source, None);
        let reason = unread.reason.clone().expect("reason");
        assert!(reason.contains("hw_params"), "{reason}");
        assert!(reason.contains("stream0"), "{reason}");

        let unread_one = app::read_device_rate(Some(&root), 4, 0);
        assert_eq!(unread_one.rate, None);

        // 本平台没有 /proc/asound（Windows/macOS）：null + 明确原因。
        let platform = app::read_device_rate(None, 0, 0);
        assert_eq!(platform.rate, None);
        assert!(platform
            .reason
            .clone()
            .expect("reason")
            .contains("/proc/asound"));

        std::fs::remove_dir_all(&root).expect("cleanup");
    }

    /// 断言口径 —— 两边都已知且相等才是 true；读不到既不是“一致”也不是“不一致”。
    #[test]
    fn rate_assertion_requires_both_sides_known() {
        assert_eq!(app::assert_rate(Some(48_000), Some(48_000)), (true, None));
        assert_eq!(
            app::assert_rate(Some(48_000), Some(192_000)),
            (
                false,
                Some(app::RateMismatch {
                    device: 192_000,
                    plan: 48_000,
                })
            )
        );
        // 读不到：不是“一致”，也不许编成“不一致”。
        assert_eq!(app::assert_rate(Some(48_000), None), (false, None));
        assert_eq!(app::assert_rate(None, Some(48_000)), (false, None));
        // 0 不是真实速率：按未知处理，不当成“一致”。
        assert_eq!(app::assert_rate(Some(0), Some(0)), (false, None));

        // 控制 status 的字段来源：mismatch 点名两个数值；readback 说清来源/节点/原因。
        let mismatch = app::RateAssertion::new(
            Some(48_000),
            Some(192_000),
            Some(app::RateProvenance::ProcAsound),
            Some(app::read_device_rate(None, 2, 0)),
        );
        assert!(!mismatch.asserted);
        assert_eq!(
            mismatch.mismatch_json(),
            serde_json::json!({ "device": 192_000, "plan": 48_000 })
        );
        let readback = mismatch.readback_json();
        assert_eq!(readback["provenance"], serde_json::json!("proc_asound"));
        assert_eq!(readback["card"], serde_json::json!(2));
        assert_eq!(readback["pcm"], serde_json::json!(0));

        // 读不到时 mismatch 必须是 null（未知 != 不匹配）。
        let unread = app::RateAssertion::new(
            Some(48_000),
            None,
            None,
            Some(app::read_device_rate(None, 2, 0)),
        );
        assert_eq!(unread.mismatch_json(), serde_json::Value::Null);
        assert!(unread.reason().is_some());
    }

    #[test]
    fn startup_plan_preflights_2048_tap_fir() {
        let bytes = fir_plan(2, 2048);
        let path = temp_plan_path("fir");
        std::fs::write(&path, &bytes).expect("write plan");
        let startup = app::load_startup_plan(&path).expect("preflight");
        let _ = std::fs::remove_file(&path);
        assert_eq!(startup.bytes, bytes);
        assert_eq!(startup.graph_id.len(), 64);
        assert!(startup
            .graph_id
            .chars()
            .all(|character| character.is_ascii_hexdigit()));
        // 2048 抽头 => 估算延迟 (2048-1)/2 = 1023 样本（48 kHz）。
        assert_eq!(startup.latency_samples, 1023);
    }

    #[test]
    fn startup_plan_reports_read_decode_and_admission_failures() {
        let missing = temp_plan_path("missing");
        let error = app::load_startup_plan(&missing).expect_err("missing plan");
        assert_eq!(error.code(), app::STARTUP_PLAN_READ);
        assert_eq!(error.exit_code(), 2);

        let garbage = temp_plan_path("garbage");
        std::fs::write(&garbage, b"not a plan").expect("write garbage");
        let error = app::load_startup_plan(&garbage).expect_err("garbage plan");
        let _ = std::fs::remove_file(&garbage);
        assert_eq!(error.code(), app::STARTUP_PLAN_DECODE);
        assert_eq!(error.exit_code(), 2);

        // 33 lane 超过准入默认上限 32 => 准入拒绝（退出码 1）。
        let over_budget = temp_plan_path("lanes");
        std::fs::write(&over_budget, fir_plan(33, 1)).expect("write plan");
        let error = app::load_startup_plan(&over_budget).expect_err("over budget");
        let _ = std::fs::remove_file(&over_budget);
        assert_eq!(error.code(), app::STARTUP_PLAN_REJECTED);
        assert_eq!(error.exit_code(), 1);
        assert!(error.message().contains("lanes"), "{}", error.message());
    }

    #[test]
    fn input_settings_file_builds_two_same_port_streams() {
        let path = std::env::temp_dir().join(format!(
            "khaen-aes67-input-{}-{}.json",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let text = r#"{
  "schema": "khaen-aes67-input/v1",
  "streams": [
    {"group":"239.69.16.150","port":5004,"payload_type":96,"channels":8,"map":[0,1,2,3,4,5,6,7]},
    {"group":"239.69.16.151","port":5004,"payload_type":96,"channels":8,"map":[8,9,10,11,12,13,14,15],"name":"NSP height"}
  ]
}"#;
        std::fs::write(&path, text).expect("write settings");
        let (settings, raw, sha256) =
            app::read_input_settings_file(path.to_str().expect("utf8 path"))
                .unwrap_or_else(|error| panic!("{}", error.message()));
        assert_eq!(raw, text);
        assert_eq!(sha256.len(), 64);
        let runtime = settings
            .build_runtime(48_000, 128, 22, 192)
            .expect("runtime inputs");
        assert_eq!(
            runtime.primary.multicast_addr,
            std::net::Ipv4Addr::new(239, 69, 16, 150)
        );
        assert_eq!(runtime.additional.len(), 1);
        assert_eq!(
            runtime.additional[0].multicast_addr,
            std::net::Ipv4Addr::new(239, 69, 16, 151)
        );
        assert_eq!(
            runtime.additional[0].channels_map,
            (8..16).collect::<Vec<_>>()
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn capture_env_builds_capture_config() {
        let _guard = lock_env();
        std::env::set_var("KHAEN_ALSA_CAPTURE", "hw:CARD=FAKE,DEV=0");
        std::env::set_var("KHAEN_ALSA_CAPTURE_CHANNELS", "2");
        std::env::set_var("KHAEN_ALSA_CAPTURE_MAP", "0,1");
        let settings = app::build_settings().unwrap_or_else(|err| panic!("{}", err.message()));
        let capture = settings.config.capture.expect("capture config");
        assert_eq!(capture.device, "hw:CARD=FAKE,DEV=0");
        assert_eq!(capture.channels, 2);
        assert_eq!(capture.channels_map, vec![0, 1]);
        assert_eq!(
            capture.input_channels,
            settings.config.engine.input_channels
        );
        assert_eq!(capture.sample_rate, settings.config.engine.sample_rate);
        assert_eq!(capture.block_frames, settings.config.engine.block_frames);
        assert!(settings.config.additional_inputs.is_empty());
        std::env::remove_var("KHAEN_ALSA_CAPTURE");
        std::env::remove_var("KHAEN_ALSA_CAPTURE_CHANNELS");
        std::env::remove_var("KHAEN_ALSA_CAPTURE_MAP");
    }

    #[test]
    fn start_muted_defaults_true_and_parses_explicit_values() {
        let _guard = lock_env();
        std::env::remove_var("KHAEN_START_MUTED");
        let settings = app::build_settings().unwrap_or_else(|err| panic!("{}", err.message()));
        assert!(settings.start_muted, "safe default must be muted");

        std::env::set_var("KHAEN_START_MUTED", "0");
        let settings = app::build_settings().unwrap_or_else(|err| panic!("{}", err.message()));
        assert!(!settings.start_muted);

        std::env::set_var("KHAEN_START_MUTED", "nope");
        let err = app::build_settings().expect_err("invalid start mute must be rejected");
        assert!(
            err.message().contains("KHAEN_START_MUTED"),
            "{}",
            err.message()
        );
        std::env::remove_var("KHAEN_START_MUTED");
    }

    #[test]
    fn invalid_unloaded_value_is_rejected() {
        let _guard = lock_env();
        std::env::set_var("KHAEN_UNLOADED", "loud");
        let err = app::build_settings().expect_err("loud must be rejected");
        assert!(
            err.message().contains("KHAEN_UNLOADED"),
            "{}",
            err.message()
        );
        std::env::remove_var("KHAEN_UNLOADED");
    }
}
