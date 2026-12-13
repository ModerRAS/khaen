//! daemon 入口：按 `KHAEN_BIND` / `KHAEN_PORT` 绑定监听地址（默认 `127.0.0.1:8730`，只服务本机）。
//!
//! - `KHAEN_BIND`：完整 socket 地址（如生产 `0.0.0.0:80`）；默认 `127.0.0.1:8730`。
//! - `KHAEN_PORT`（兼容旧配置）/ `PORT`：只给端口，绑定 `127.0.0.1`。
//! - 非法值**启动即失败**：stderr 打印稳定错误并以退出码 2 退出，不再静默回退默认值
//!   （解析规则与优先级见 `khaen_daemon::bind`）。
//!
//! 设备监督器（T70c）在这里接线：
//! - `KHAEN_DEVICE_ID`：设备标识（在 `/sys/class/sound/card*/id` 里按子串匹配；MOTU 用 `MOTU`）。
//! - `KHAEN_RATE_READ` / `KHAEN_RATE_ASSERT`：读速率 / 写速率命令（argv 用空格分隔，写命令可用
//!   `{rate}` 占位符）。不配置时不做速率写操作，`/api/device` 的 `device.wired` 如实为 false。
//! - `KHAEN_RT_STATUS_FILE`：rt-host 状态文件路径（`/api/status` 聚合读取它；默认
//!   `/var/lib/khaen/rt-host-status.json`）。这里是唯一读这些环境变量的地方，
//!   解析结果注入 `DaemonState`，handler 不读环境。
//! - `KHAEN_CONTROL_COMMAND`：可选的“拉起控制通道”命令（等价 v1 的 tspi-motu-net-up）。
//! - `KHAEN_DEVICE_POLL_MS`：监督器轮询间隔，默认 500。
//! - `KHAEN_CAL_BACKEND`：校准 job 生产后端开关（缺省在 daemon 状态目录下接线
//!   JobManager + 离线 backend；`off`/`0` 显式关闭）。初始化失败（目录不可写/索引损坏）
//!   如实降级为 not_wired + 真实原因，不静默、不假成功。
//! - `KHAEN_RT_TARGET` / `KHAEN_RT_SOCKET` / `KHAEN_RT_TIMEOUT_MS`：daemon→rt-host 控制通道
//!   （T70f-b，见 `khaen_daemon::host_link`）。目标默认 `rt-host`（`process` 仅测试/离线演示，
//!   响应与状态显式标 `target: daemon-process`）；socket 默认 `/run/khaen/rt-host.sock`；
//!   往返超时默认 10000 ms（必须大于 rt-host 的 5 s 块边界 ack 上限）。非法值启动即失败
//!   （稳定错误 + 退出码 2），不静默回退。
//!
//! 一个进程只能有一个监督器 owner；音频线程用块路径上的安全检查，不另开状态机。

use std::sync::Arc;
use std::time::Duration;

use khaen_daemon::motu::{MotuConfig, MotuControl, NativeMotu};
use khaen_daemon::status::DEFAULT_RT_STATUS_FILE;
use khaen_daemon::{serve, DaemonState, DeviceMonitor};
use khaen_host::supervisor::{
    CommandRateControl, MonotonicClock, NullStream, SupervisorPolicy, SysfsProbe,
};
use khaen_host::EngineConfig;
use tokio::net::TcpListener;

/// 命令行参数（T34）：只认 `--version` / `-V` / `--help` / `-h`。
///
/// 为什么必须有、而且必须在服务初始化之前：2026-12-13 实测——`khaen-daemon --version` 不被识别，
/// 于是继续走完启动流程（tokio 运行时、监听 socket、后台线程），进程**挂在监听端口上不退出**；
/// 设备上因此留下一个 19 小时前的残留探测进程，部署门禁扫进程时把它当成"正在提供服务的 daemon"，
/// 判出「跑的是旧版本」「启动早于安装」两项红（真身 systemd MainPID 其实是健康的）。
///
/// 现在：`--version` / `--help` 打印后 **exit 0**，不绑定端口、不起线程；不认识的参数一律 exit 2
/// （fail-closed：宁可不启动，也不静默启动一个"多打了一个字符"的服务）。
mod cli {
    /// `--help` 的输出。systemd 用无参数方式启动（deploy/khaen-daemon.service）。
    pub const USAGE: &str = "\
khaen-daemon —— khaen 控制面（REST/UI over the host control plane）

用法：
  khaen-daemon                 启动服务（systemd 就是这样拉起；配置全走环境变量 KHAEN_*）
  khaen-daemon --version, -V   打印版本后退出 0（不启动服务）
  khaen-daemon --help, -h      打印本说明后退出 0（不启动服务）

配置示例见 deploy/daemon.env.example（设备上 /etc/khaen/daemon.env）；
默认监听 127.0.0.1:8730，生产用 KHAEN_BIND=0.0.0.0:80。
";

    /// 参数分类（纯函数：给定 argv，分类结果唯一，便于单测）。
    #[derive(Debug, PartialEq, Eq)]
    pub enum Action {
        /// 无参数：正常启动服务。
        Serve,
        /// 打印版本后退出 0。
        Version,
        /// 打印用法后退出 0。
        Help,
        /// 不认识的参数：打印错误后退出 2（不启动服务）。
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

    /// 版本行：与 `/healthz` 的 `version` **同一事实源**（release 版本优先，缺失时如实回退 crate
    /// 版本并说明未注入 —— 不冒充发布版本）。
    pub fn version_line() -> String {
        let info = khaen_daemon::system::BuildInfo::from_build();
        let crate_version = info.crate_version.as_str();
        let commit: Option<String> = info
            .commit
            .as_deref()
            .map(|text| text.chars().take(12).collect());
        match (info.release_version.as_deref(), commit.as_deref()) {
            (Some(release), Some(commit)) => {
                format!("khaen-daemon {release}（crate {crate_version}，commit {commit}）")
            }
            (Some(release), None) => format!("khaen-daemon {release}（crate {crate_version}）"),
            (None, _) => {
                format!("khaen-daemon {crate_version}（本机构建：未注入 KHAEN_BUILD_VERSION）")
            }
        }
    }

    /// 早退判定：`Some(退出码)` 表示**不要启动服务**；`None` 表示按无参数正常启动。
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
                eprintln!("khaen-daemon: 不认识的参数：{arg}");
                eprintln!(
                    "（--help 看用法；不认识的参数不会被忽略，避免静默启动一个打错字的服务）"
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
        fn no_arguments_means_start_the_service() {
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
                classify(&args(&["--config", "/etc/khaen.env"])),
                Action::Unknown("--config".to_string())
            );
        }

        #[test]
        fn version_line_names_the_binary_and_the_crate_version() {
            let line = version_line();
            assert!(line.starts_with("khaen-daemon "), "unexpected line: {line}");
            assert!(
                line.contains(env!("CARGO_PKG_VERSION")),
                "version line must carry the crate version: {line}"
            );
        }
    }
}

const DEFAULT_POLL_MS: u64 = 500;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 参数先于一切服务初始化：--version/--help 打印后 exit 0，**不启动服务**（不 bind、不起线程）。
    let argv: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    if let Some(code) = cli::early_exit(&argv) {
        std::process::exit(code);
    }
    // 先解析监听地址：配置非法时立刻退出（稳定错误 + 退出码 2），不做任何设备/线程初始化。
    let bind = match khaen_daemon::bind::from_env() {
        Ok(bind) => bind,
        Err(error) => {
            eprintln!("khaen-daemon: {error}");
            std::process::exit(2);
        }
    };
    // daemon 的 EngineConfig 只用于控制面格式回退与 audio-profile 方案生成；
    // 输入/输出宽度分开解析（IO I1），KHAEN_CHANNELS 仍同时作为两者缺省值。
    let channels: usize = std::env::var("KHAEN_CHANNELS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(2);
    let config = EngineConfig {
        block_frames: std::env::var("KHAEN_BLOCK_FRAMES")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(128),
        sample_rate: std::env::var("KHAEN_SAMPLE_RATE")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(96_000),
        input_channels: std::env::var("KHAEN_INPUT_CHANNELS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(channels),
        output_channels: std::env::var("KHAEN_OUTPUT_CHANNELS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(channels),
    };
    let plan_rate = config.sample_rate;
    // 控制通道配置：默认 rt-host（真数据面）；非法值启动即失败（与 bind 同样的 fail-closed 策略）。
    let host_link = match khaen_daemon::host_link::HostLinkConfig::from_env() {
        Ok(config) => khaen_daemon::host_link::HostLink::new(config),
        Err(error) => {
            eprintln!("khaen-daemon: {error}");
            std::process::exit(2);
        }
    };
    // rt-host 状态文件路径：启动时解析一次并注入 DaemonState（handler 不读环境）。
    let rt_status_file = std::env::var("KHAEN_RT_STATUS_FILE")
        .ok()
        .filter(|path| !path.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(DEFAULT_RT_STATUS_FILE));
    // 系统页重启能力（T46）：只有 KHAEN_ALLOW_RESTART=1 才允许 POST /api/system/restart
    // 重启 khaen-rt-host；handler 不读环境，解析后注入 DaemonState。
    let restart_policy = khaen_daemon::system::RestartPolicy::from_env();
    // 通道识别测试音（T71）：KHAEN_SPEAKER_TEST=on 才启用；KHAEN_SOUND_WINDOW 配置声音窗口。
    // 非法值启动即失败（与本文件其它配置同样的 fail-closed 策略）；handler 不读环境。
    let speaker_test = match khaen_daemon::speaker_test::SpeakerTestConfig::from_env() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("khaen-daemon: {error}");
            std::process::exit(2);
        }
    };
    // 启动下发开关（T303）：KHAEN_APPLY_ON_START（默认 1=开启；0=关闭，排障用）。
    // 非法值启动即失败（与本文件其它配置同样的 fail-closed 策略）；handler 不读环境。
    let apply_on_start = match khaen_daemon::startup_apply::ApplyOnStartConfig::from_env() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("khaen-daemon: {error}");
            std::process::exit(2);
        }
    };
    // 引擎方案看门狗（T318x）：KHAEN_PLAN_WATCH（默认开）/ KHAEN_PLAN_WATCH_MS（默认 1000）；
    // 非法值启动即失败（与本文件其它配置同样的 fail-closed 策略）；线程不读环境变量。
    let plan_watch = match khaen_daemon::plan_watch::PlanWatchConfig::from_env() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("khaen-daemon: {error}");
            std::process::exit(2);
        }
    };
    // 软件总音量恢复看门狗（D-030）：KHAEN_VOLUME_RESTORE（默认开）/ KHAEN_VOLUME_RESTORE_MS
    // （默认 2000）；非法值启动即失败（与其它开关同样的 fail-closed 策略）；线程不读环境变量。
    let volume_restore = match khaen_daemon::volume::RestoreConfig::from_env() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("khaen-daemon: {error}");
            std::process::exit(2);
        }
    };
    // 用户静音意图恢复（T42）：KHAEN_MUTE_RESTORE（默认开）/ KHAEN_MUTE_RESTORE_MS（默认 1000）；
    // 非法值启动即失败（与其它开关同样的 fail-closed 策略）；线程不读环境变量。
    let mute_restore = match khaen_daemon::mute_restore::RestoreConfig::from_env() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("khaen-daemon: {error}");
            std::process::exit(2);
        }
    };
    // MOTU 控制面（T57）：默认跟随 crate 默认检测（/proc/asound/cards + 169.254.111.126:1280）；
    // KHAEN_MOTU_* 覆盖地址/密码/超时或显式关闭，非法值启动即失败（与 bind 同样的 fail-closed）。
    let motu_config = match MotuConfig::from_env() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("khaen-daemon: {error}");
            std::process::exit(2);
        }
    };
    let motu_control: Arc<dyn MotuControl> = Arc::new(NativeMotu::new(motu_config.clone()));
    let mut state = DaemonState::new(config)?
        .with_bind(bind)
        .with_device(device_monitor(plan_rate))
        .with_rt_status_file(rt_status_file)
        .with_restart_policy(restart_policy.clone())
        .with_host_link(host_link)
        .with_motu(Arc::clone(&motu_control))
        .with_speaker_test(speaker_test);
    // 校准 job 生产后端（T70h-b）：默认在 daemon 状态目录下接线 JobManager + 离线 backend。
    // 初始化失败（目录不可写/索引损坏）时如实降级为 not_wired + 真实原因，不静默吞掉；
    // KHAEN_CAL_BACKEND=off 显式关闭（保留上传/向导，job 写操作 503 not_wired）。
    let calibration_backend = match std::env::var("KHAEN_CAL_BACKEND").ok().as_deref() {
        Some("off") | Some("0") => Err(
            "KHAEN_CAL_BACKEND=off: the calibration job backend is disabled by configuration"
                .to_string(),
        ),
        _ => khaen_daemon::calibration::backend::JobManagerCalibration::new(state.state_dir()),
    };
    match calibration_backend {
        Ok(backend) => {
            let status =
                khaen_daemon::calibration::CalibrationService::status(&backend).unwrap_or_default();
            println!(
                "khaen-daemon calibration backend wired=true state_dir={} engine={}",
                state.state_dir().display(),
                status.engine.as_deref().unwrap_or("-")
            );
            state = state.with_calibration(Arc::new(backend));
        }
        Err(reason) => {
            eprintln!("khaen-daemon calibration backend not wired: {reason}");
            state = state.with_calibration(Arc::new(
                khaen_daemon::calibration::NotWiredCalibration::with_reason(format!(
                    "calibration job backend failed to initialize: {reason}"
                )),
            ));
        }
    }
    // 一键自动更新（T48）：KHAEN_UPDATE（默认开；0/false/off 关闭）/ KHAEN_UPDATE_SOURCE（默认
    // GitHub Releases）/ KHAEN_UPDATE_DIR / KHAEN_UPDATE_DEPLOY_ROOT / KHAEN_UPDATE_INSTALL_TIMEOUT_MS /
    // KHAEN_UPDATE_AUTO_ROLLBACK / KHAEN_UPDATE_WATCHDOG_MS。非法值按 fail-closed 降级并写进
    // status.reasons；handler 不读环境。
    //
    // 为什么在 Arc::new 之前接线：更新中心要和 daemon 状态同生命周期，且启动对账/看门狗
    // 需要它的 Arc。expected_target 取构建目标三元组：manifest.target 与它不一致时拒绝安装
    // （防止把 aarch64 包装到 x86_64 主机上）。
    let expected_target = state.build_info().target.clone();
    let update_config = khaen_daemon::update::UpdateConfig::from_env(state.state_dir())
        .with_expected_target(Some(expected_target));
    state = state.with_update(update_config);
    println!(
        "khaen-daemon update enabled={} source={} deploy_root={} auto_rollback={} install_timeout_ms={}",
        state.update().config().enabled(),
        state.update().config().source(),
        state.update().config().deploy_root().display(),
        state.update().config().auto_rollback(),
        state.update().config().install_timeout_ms(),
    );
    let state = Arc::new(state);

    // T48 启动对账：上一次更新/回滚是否已经把 daemon 换到目标版本（install.sh 会重启 daemon，
    // 结论只能在下一个进程里收）；版本没变记 failed 并按配置自动回滚（同样脱离生命周期执行）。
    {
        let reconcile_state = Arc::clone(&state);
        let line = tokio::task::spawn_blocking(move || {
            reconcile_state
                .update()
                .reconcile_startup(reconcile_state.build_info())
        })
        .await
        .unwrap_or_else(|error| Some(format!("startup reconcile task failed: {error}")));
        if let Some(line) = line {
            println!("khaen-daemon update {line}");
        }
    }
    // T48 看门狗：交棒后安装脚本早退（daemon 没重启）时按 INSTALL_TIMEOUT_MS 收尾并自动回滚。
    if state.update().config().enabled() {
        let watchdog_state = Arc::clone(&state);
        std::thread::spawn(move || khaen_daemon::update::run_watchdog(watchdog_state));
    }

    // 新装种子（model.json 不存在时）：用运行期快照生成初始模型（DAC 骨架 + 内容声道 + 指纹），
    // cells 恒空（= 静音），不补任何连接。rt-host 还没起来时**不阻塞启动**：后台线程只尝试一次，
    // 运行期不可用就延后 —— 第一次写路由时由写路径补齐内容声道，并随那次写的整份模型落盘。
    // 读路径（GET /api/routing）永远不写 model.json，只做只读推导 + reasons.inputs。
    //
    // T303：同一个后台线程紧接着做**启动下发**（把当前 model.json 编译并下发给引擎）。
    // 顺序固定为先种子后下发：新装现场种子先写出 model.json，下发才有一份真实的“当前模型”可编；
    // 反过来会出现“种子刚写文件、下发已经跳过说没有 model.json”的互文。
    // 两者都不阻塞 daemon 启动：种子失败/下发失败或等待超时只打一行日志并写进
    // /api/status.startup_apply，HTTP 服务照常起来（下发失败绝不阻止启动）。
    let seed_state = Arc::clone(&state);
    std::thread::spawn(move || {
        let outcome = khaen_daemon::model::seed_model_at_startup(&seed_state);
        println!("khaen-daemon {}", outcome.line());
        let applied = khaen_daemon::startup_apply::run(&seed_state, apply_on_start);
        println!("khaen-daemon {}", applied.line());
    });

    // 引擎方案看门狗（T318x）：rt-host 重启后按自己的 KHAEN_PLAN 载入静态方案，与 model.json 分叉
    // （现场 P1：路由/下混/滤波静默失效，WebUI 还显示有路由）。看门狗每秒比较一次引擎自报的
    // graph_id 与“最后一次成功下发的 graph_id”，不一致就把同一份方案再 prepare + commit 一次；
    // 一致时只花一次 status 往返。独立线程 + 退避 + 如实写 /api/status.plan_watch，失败不影响服务。
    let watch_state = Arc::clone(&state);
    std::thread::spawn(move || khaen_daemon::plan_watch::run(watch_state, plan_watch));

    // 软件总音量恢复（D-030）：rt-host 重启后输出级回到 0 dB，这里按 model.json 里持久化的
    // 用户设置重新下发（幂等 op；持久值是 0 dB 时不探测，不给控制通道加无谓负载）。
    println!("khaen-daemon {}", volume_restore.line());
    let volume_state = Arc::clone(&state);
    std::thread::spawn(move || {
        khaen_daemon::volume::run_restore_watch(volume_state, volume_restore)
    });

    // 用户静音意图恢复（T42）：rt-host 重启后 fail-closed 静音（KHAEN_START_MUTED），方案看门狗
    // 先把方案推回去；这里等 plan_watch.in_sync 之后才按 model.json 的 desired_mute 恢复用户意图。
    // 设备缺失/安全故障/输入未就绪时保持静音（fail-closed）并写 /api/status.mute_restore。
    println!("khaen-daemon {}", mute_restore.line());
    let mute_state = Arc::clone(&state);
    std::thread::spawn(move || khaen_daemon::mute_restore::run(mute_state, mute_restore));

    // 校准产物（模态 EQ）现状：启动时只读一行——有没有产物、是哪次校准（session/指纹）、
    // 与当前 model.json 的配置指纹对不对得上。编译时还会再读一次（那是唯一的真相时刻）。
    println!(
        "khaen-daemon {}",
        khaen_daemon::model::calibration::startup_report(
            &khaen_daemon::model::calibration::CalibrationStore::new(state.state_dir()),
            &state.model().model(),
        )
    );

    // PTP（linuxptp）只读探针：后台刷新 /api/status.ptp；非 Linux no-op。
    khaen_daemon::system::ptp::start_background_probe();

    let poll_ms = std::env::var("KHAEN_DEVICE_POLL_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(DEFAULT_POLL_MS)
        .max(1);
    let poll_state = Arc::clone(&state);
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(poll_ms));
        poll_state.poll_device();
    });

    let host_link = state.host_link();
    println!(
        "khaen-daemon host-link target={} socket={} timeout_ms={}",
        host_link.target().as_str(),
        host_link
            .socket()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "-".to_string()),
        host_link.config().timeout.as_millis()
    );
    println!(
        "khaen-daemon system restart rt-host allowed={} reason={}",
        restart_policy.allowed(),
        restart_policy.reason().unwrap_or("-")
    );
    // MOTU 检测结果（只读：Windows/无设备 detected=false 不报错）。
    let motu_detection = motu_control.detection();
    println!(
        "khaen-daemon motu detected={} control_reachable={} model={} reason={} disabled={}",
        motu_detection.detected,
        motu_detection.control_reachable,
        motu_detection.model.as_deref().unwrap_or("-"),
        motu_detection.reason,
        motu_config.disabled,
    );
    println!(
        "khaen-daemon {}",
        khaen_daemon::speaker_test::startup_line(state.speaker_test())
    );
    let device = state.device_json();
    println!(
        "khaen-daemon device wired={} state={} reason={}",
        device["wired"],
        device["state"],
        device["reason"].as_str().unwrap_or("-")
    );

    let listener = TcpListener::bind(bind).await?;
    println!("khaen-daemon listening on http://{bind}");
    serve(listener, state).await?;
    Ok(())
}

/// 按环境变量构造设备监督器；缺少设备标识或速率命令时如实报告 not wired。
fn device_monitor(plan_rate: u32) -> DeviceMonitor {
    let Some(device_id) = std::env::var("KHAEN_DEVICE_ID")
        .ok()
        .filter(|id| !id.is_empty())
    else {
        return DeviceMonitor::disabled(
            "KHAEN_DEVICE_ID is not set: device supervisor disabled (no probe)",
        );
    };
    let rate_read = split_argv("KHAEN_RATE_READ");
    let rate_assert = split_argv("KHAEN_RATE_ASSERT");
    let (Some(rate_read), Some(rate_assert)) = (rate_read, rate_assert) else {
        return DeviceMonitor::disabled(format!(
            "device {device_id} present but KHAEN_RATE_READ/KHAEN_RATE_ASSERT are not configured:              rate ownership disabled (fail-closed)"
        ));
    };
    let mut probe = SysfsProbe::new(device_id.clone()).with_card_match(device_id);
    if let Some(argv) = split_argv("KHAEN_CONTROL_COMMAND") {
        probe = probe.with_control_command(argv);
    }
    DeviceMonitor::with_components(
        plan_rate,
        SupervisorPolicy::default(),
        Box::new(probe),
        Box::new(CommandRateControl::new(rate_read, rate_assert)),
        Box::new(NullStream),
        Box::new(MonotonicClock::new()),
    )
}

fn split_argv(key: &str) -> Option<Vec<String>> {
    let value = std::env::var(key).ok()?;
    let argv: Vec<String> = value.split_whitespace().map(ToString::to_string).collect();
    if argv.is_empty() {
        None
    } else {
        Some(argv)
    }
}
