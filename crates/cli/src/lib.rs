//! khaen 统一入口：**薄客户端 + 运维入口**（T98-01）。
//!
//! 定位（用户已裁决，不再讨论）：
//! - 发布件 `/opt/khaen/current/bin` **只装三个可执行文件**：`khaen`、`khaen-daemon`、
//!   `khaen-rt-host`。本 crate 产出的 `khaen` 是对用户/运维的唯一界面。
//! - 研发期工具（`khaen-sound` / `khaen-analyze` / `khaen-cal-tools` / `khaen-sweep` /
//!   `khaen-render` / `khaen-measure` / `khaen-closed-loop-run` …）继续可以在工作区构建，
//!   但**不进发布件**；要用就走 `khaen dev …` 命名空间。
//!
//! 测量链路（D-041）：用户/网页入口 `khaen measure`（经 daemon 编排）+ **隐藏子命令**
//! `khaen measure-worker`（同一二进制，不列进 `--help`，只由 daemon 的测量 job 调用）。
//! 它不是第 4 个可执行，也不是 `khaen dev` 下的研发工具。
//!
//! 两条纪律：
//! 1. 能直连就直连（rt-host 控制 socket、daemon `/healthz`），不另造状态源；
//! 2. 做不到就明说「未实现 / 未迁移」并返回非 0，**不打印编造的成功**。

pub mod args;
pub mod commands;
pub mod dev;
pub mod doctor;
pub mod help;
pub mod http;
pub mod measure_worker;
pub mod rt;

/// 成功。
pub const EXIT_OK: i32 = 0;
/// 运行失败：连不上控制通道、契约不符、自检有失败项。
pub const EXIT_FAILURE: i32 = 1;
/// 用法错误：未知子命令、参数不认识、字段越界。
pub const EXIT_USAGE: i32 = 2;
/// 出声闸门拒绝（与 `khaen-sound gate` 既有约定一致：0=允许，3=拒绝）。
///
/// 2026-12-13 起 `khaen dev sound gate` 走 `khaen_sound::cli` 库、3 由库直接返回，CLI 自己
/// 不再判定闸门；这个常量保留为**口径说明**（数值必须与库一致，`docs/CLI.md` §5 也按它写）。
pub const EXIT_DENIED: i32 = 3;
/// 未实现：产品占位命令、还没迁移的 dev 工具。
pub const EXIT_NOT_IMPLEMENTED: i32 = 4;

/// 构建期版本行。
///
/// `KHAEN_BUILD_VERSION` 由 `deploy/build-release.sh` 注入（与 daemon 的 /healthz 同一事实源）；
/// 本机开发构建没有它，就如实说明「未注入」，不冒充发布版本。
pub fn version_line() -> String {
    let crate_version = env!("CARGO_PKG_VERSION");
    match option_env!("KHAEN_BUILD_VERSION") {
        Some(release) => format!("khaen {release}（crate {crate_version}）"),
        None => format!("khaen {crate_version}（本机构建：未注入 KHAEN_BUILD_VERSION）"),
    }
}

/// 读进程参数并执行（`main` 用的入口；退出码直接给 `std::process::exit`）。
pub fn run_from_env() -> i32 {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    run(&argv)
}

/// 执行一次命令行（纯入口：参数进来，退出码出去）。
pub fn run(argv: &[String]) -> i32 {
    match args::parse(argv) {
        Ok(command) => dispatch(&command),
        Err(error) => {
            eprintln!("khaen: {error}");
            eprintln!();
            eprintln!("{}", help::USAGE_HINT);
            EXIT_USAGE
        }
    }
}

fn dispatch(command: &args::Command) -> i32 {
    match command {
        args::Command::Help => {
            print!("{}", help::HELP);
            EXIT_OK
        }
        args::Command::Version => {
            println!("{}", version_line());
            EXIT_OK
        }
        args::Command::Status { json } => commands::status(*json),
        args::Command::Doctor { json } => doctor::run(*json),
        args::Command::Volume(volume) => commands::volume(volume),
        args::Command::NotImplemented { product } => commands::not_implemented(*product),
        // 隐藏子命令（D-041）：daemon 的测量 worker。参数与退出码都来自 khaen-measure，
        // CLI 只做转发；它不在产品命令表里，也不打印任何"成功"。
        args::Command::MeasureWorker { argv } => measure_worker::run(argv),
        args::Command::Dev(dev) => dev::run(dev),
    }
}
