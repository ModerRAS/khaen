//! `khaen dev`：**开发期工具命名空间**（不用于用户环境，也不随发布件分发）。
//!
//! 为什么需要它（产品与开发命令隔离约束）：发布件只允许 `khaen` / `khaen-daemon` / `khaen-rt-host` 三个
//! 可执行文件，研发期工具（`khaen-sound`、`khaen-analyze`、`khaen-cal-tools` …）不再分发；
//! 但它们的能力还在，于是统一挂到 `khaen dev …` 下面：入口唯一，产品面干净。
//!
//! 纪律：7 个 dev 工具现在全部已接入口、真能用（**进程内**复用库逻辑，见 [`sound`]）；
//! 保留 `NotImplemented` 兜底，只用于以后新增工具时如实报「未迁移 + 原可执行文件名」并返回 4。

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::args::{DevCommand, DEV_TOOLS};
use crate::{EXIT_FAILURE, EXIT_NOT_IMPLEMENTED, EXIT_OK};

/// `khaen dev …` 的分派。
pub fn run(command: &DevCommand) -> i32 {
    match command {
        DevCommand::List => list(),
        DevCommand::NotImplemented { tool } => not_migrated(tool),
        DevCommand::Sound(sound) => sound::run(sound),
        DevCommand::Measure { argv } => measure::run(argv),
        DevCommand::Motu { argv } => motu::run(argv),
        DevCommand::RtCheck { argv } => rt_check::run(argv),
        DevCommand::Analyze { argv } => analyze::run(argv),
        DevCommand::Render { argv } => render::run(argv),
        DevCommand::CalTools { argv } => cal_tools::run(argv),
    }
}

/// `khaen dev list`：工具表 + 迁移状态（这张表就是「发布件里为什么没有它们」的说明）。
fn list() -> i32 {
    println!("khaen dev —— 开发期工具（开发期工具，不用于用户环境；不随发布件分发）");
    println!();
    for tool in DEV_TOOLS {
        println!(
            "  khaen dev {:<11} 原工具 {:<20} {}",
            tool.name, tool.original, tool.status
        );
    }
    println!();
    println!("  发布件只装 khaen / khaen-daemon / khaen-rt-host 三个可执行文件。");
    println!("  khaen dev sound 的子命令与参数与 khaen-sound 逐字一致（17 个名字，全部在 khaen 进程内执行）。");
    println!("  khaen dev measure 的参数与 khaen-measure 逐字一致（全部在 khaen 进程内执行）。");
    println!("  khaen dev motu 的参数与 khaen-motu 逐字一致（全部在 khaen 进程内执行）。");
    println!("  khaen dev rt-check 的参数与 rt-check 逐字一致（全部在 khaen 进程内执行）。");
    println!("  khaen dev analyze 的参数与 khaen-analyze 逐字一致（全部在 khaen 进程内执行）。");
    println!("  khaen dev render 的参数与 khaen-render 逐字一致（全部在 khaen 进程内执行）。");
    println!("  khaen dev cal-tools <工具> [参数…] 的 13 个工具参数与旧 khaen-* 逐一逐字一致（全部在 khaen 进程内执行）。");
    EXIT_OK
}

fn original_of(tool: &str) -> &str {
    DEV_TOOLS
        .iter()
        .find(|entry| entry.name == tool)
        .map(|entry| entry.original)
        .unwrap_or(tool)
}

fn not_migrated(tool: &str) -> i32 {
    eprintln!("khaen dev {tool}: 未迁移");
    eprintln!(
        "  原工具：{}（只在工作区构建，不进发布件）",
        original_of(tool)
    );
    eprintln!("  已接入：khaen dev sound（与 khaen-sound 逐字一致）、khaen dev measure（与 khaen-measure 逐字一致）、khaen dev motu（与 khaen-motu 逐字一致）、khaen dev rt-check（与 rt-check 逐字一致）、khaen dev analyze（与 khaen-analyze 逐字一致）、khaen dev render（与 khaen-render 逐字一致）、khaen dev cal-tools（13 个工具与旧 khaen-* 逐字一致）");
    EXIT_NOT_IMPLEMENTED
}

/// `khaen dev measure …`：argv 原样交给 `khaen_measure::cli`（与旧 `khaen-measure` 同一份实现）。
///
/// 为什么走库：发布件只装三个可执行（D-040），不再分发 `khaen-measure`；这里不是重写测量工具，
/// 而是把既有 argv 解析/执行/退出码原样复用。它不接 daemon 的产品测量编排（那是隐藏子命令
/// `khaen measure-worker` 的职责，D-041），只服务研发/排障。
pub mod measure {
    /// 执行 `khaen dev measure <argv…>`。
    pub fn run(argv: &[String]) -> i32 {
        i32::from(khaen_measure::cli::exit_code(argv.iter().cloned()))
    }
}

/// `khaen dev motu …`：argv 原样交给 `khaen_motu_cuemix::cli::run_with_args`（与旧 `khaen-motu` 同一份实现）。
/// 密码仍只从 `KHAEN_CUEMIX_PASSWORD` 读；这里不打印、不落盘，也不改设备。
pub mod motu {
    pub fn run(argv: &[String]) -> i32 {
        let password = std::env::var(khaen_motu_cuemix::cli::PASSWORD_ENV).ok();
        khaen_motu_cuemix::cli::run_with_args(argv, password)
    }
}

/// `khaen dev rt-check …`：argv 原样交给 `khaen_rt_check::cli::run`（与旧 `rt-check` 同一份实现）。
/// 只做离线契约检查，不碰设备；退出码 0/1/2/3 原样保留。
pub mod rt_check {
    pub fn run(argv: &[String]) -> i32 {
        khaen_rt_check::cli::run(argv)
    }
}

/// `khaen dev analyze …`：argv 原样交给 `khaen_analyze::cli::run`（与旧 `khaen-analyze` 同一份实现）。
/// 只读 WAV、只写 JSON，不碰设备；退出码 0/1/2 原样保留。
pub mod analyze {
    pub fn run(argv: &[String]) -> i32 {
        i32::from(khaen_analyze::cli::run(argv))
    }
}

/// `khaen dev render …`：argv 原样交给 `khaen_render::cli::run`（与旧 `khaen-render` 同一份实现）。
/// 只做离线 WAV 渲染/回读/频段电平，不碰 ALSA；退出码 0/2/3 原样保留。
pub mod render {
    pub fn run(argv: &[String]) -> i32 {
        khaen_render::cli::run(argv)
    }
}

/// `khaen dev cal-tools …`：argv 原样交给 `khaen_cal_tools::cli::run`（13 个旧 `khaen-*` 校准 CLI 的组入口）。
/// `<工具>` 可写全名或短名；工具自己的退出码原样保留，组入口用法错误返回 2。
pub mod cal_tools {
    pub fn run(argv: &[String]) -> i32 {
        khaen_cal_tools::cli::run(argv)
    }
}

/// `khaen dev sound …`：**库优先**，外部二进制只在库不认识该子命令时才用。
///
/// 为什么优先级是这个顺序（D-040，2026-12-13）：发布件里只有 `khaen` 一个入口，`khaen-sound`
/// 二进制不再分发。旧的「先找二进制、找不到才 gate/inspect 兜底」在发布件里等于一半子命令
/// 不可用（退出码 4）。现在命令行实现住在 `khaen_sound::cli` 库里（旧 bin 只是它的薄壳），
/// `khaen dev sound …` 直接把 argv **逐字**交给它，在 khaen 进程内执行：输出、退出码、闸门
/// 判定与审计行都与旧 `khaen-sound` 逐字一致，不需要第 4 个可执行。
///
/// 保留外部二进制这条路的唯一理由：工作区里万一有「旧 bin 有、库还没搬」的子命令（例如以后
/// 旧工具加了新名字而库没跟上），此时按「同目录 → PATH」找 `khaen-sound` 逐字转发；两处都
/// 没有就如实报未迁移（4），不假装成功。
pub mod sound {
    use super::{find_binary, forward};
    use crate::args::SoundCommand;
    use crate::{EXIT_NOT_IMPLEMENTED, EXIT_OK, EXIT_USAGE};

    /// 原工具的二进制名（库里没有该子命令时，逐字转发用）。
    pub const BINARY: &str = "khaen-sound";

    /// 一条 `khaen dev sound …` 该走的执行路径。
    ///
    /// 抽成纯函数是为了可测：**17 个名字必须全部落在 [`Route::Library`]**（发布件里没有
    /// `khaen-sound`，落进 [`Route::External`] 就等于那个子命令在设备上不存在）。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Route {
        /// `help` / `-h` / `--help`：打印 `dev sound` 用法（CLI 自己的文本），退出码 0。
        Help,
        /// 裸调用（没有任何参数）：与 `khaen-sound` 裸调用同等效果——打印用法，退出码 2。
        Bare,
        /// 库实现（**优先**）：`khaen_sound::cli` 在进程内执行，argv 逐字。
        Library,
        /// 库不认识这个子命令：退回「找外部 khaen-sound」的旧路径，找不到就是 4。
        External,
    }

    /// 判定一条 argv 走哪条路（纯函数，无 IO）。
    pub fn route(argv: &[String]) -> Route {
        match argv.first().map(String::as_str) {
            Some("-h" | "--help" | "help") => Route::Help,
            None => Route::Bare,
            Some(sub) if khaen_sound::cli::implements(sub) => Route::Library,
            Some(_) => Route::External,
        }
    }

    /// 执行 `khaen dev sound <argv…>`。
    pub fn run(command: &SoundCommand) -> i32 {
        let argv = command.argv.as_slice();
        match route(argv) {
            Route::Help => {
                print_usage();
                EXIT_OK
            }
            Route::Bare => {
                print_usage();
                EXIT_USAGE
            }
            // argv 原样交给库：库自己解析、自己打印、自己给退出码（与旧 bin 逐字一致）。
            Route::Library => khaen_sound::cli::exit_code(argv.iter().cloned()),
            Route::External => external(argv),
        }
    }

    /// 库不认识的子命令：老路径（同目录 → PATH 找 `khaen-sound` 逐字转发），找不到就报未迁移。
    fn external(argv: &[String]) -> i32 {
        let Some(sub) = argv.first().map(String::as_str) else {
            return EXIT_USAGE;
        };
        match find_binary() {
            Some(binary) => forward(&binary, argv),
            None => not_migrated(sub),
        }
    }

    fn print_usage() {
        println!("khaen dev sound —— 出声/测量入口（子命令与参数与 {BINARY} 逐字一致）");
        println!();
        println!("  khaen dev sound gate                    现在能不能出声（0=允许 / 3=拒绝）");
        println!("  khaen dev sound inspect <WAV>            看文件响多久、最长连续几秒（不播放）");
        println!("  khaen dev sound play <WAV> [--device DEV] [--dry-run] [--allow-loud]");
        println!(
            "  khaen dev sound measure --wav <WAV> --out <DIR> --tag <NAME> [--lead] [--tail] [--gain-db] [--dry-run] [--allow-loud]"
        );
        println!(
            "      声压上限 80 dB SPL（预测值超了退 6，不是 3）：先给 --gain-db 降下来，确认安全才 --allow-loud"
        );
        println!("  khaen dev sound status                   今日已用配额与时间窗");
        println!("  khaen dev sound log [--since D] [--last N]   读审计日志");
        println!(
            "  khaen dev sound campaign [--wav-dir D] [--out D] [--schemes a,b] [--gain-db 0] [--pause 3]"
        );
        println!(
            "  khaen dev sound music | decay | banddecay | abkick | modelerr | music-ab | lab …"
        );
        println!();
        println!(
            "  实现：全部 17 个名字在 khaen 进程内执行（khaen_sound 库，与旧 {BINARY} 逐字一致）。"
        );
        println!(
            "        库不认识的名字才退回外部 {BINARY}（同目录 → PATH）；两处都没有就是 4（未迁移）。"
        );
    }

    /// 库与外部二进制都没有这个子命令：如实报未迁移（4），不假装成功。
    fn not_migrated(sub: &str) -> i32 {
        eprintln!(
            "khaen dev sound {sub}: 未迁移（khaen_sound 库里没有这个子命令，也找不到 {BINARY}）"
        );
        eprintln!(
            "  库实现覆盖：{}",
            khaen_sound::cli::SUBCOMMANDS.join(" / ")
        );
        eprintln!("  发布件只装 khaen / khaen-daemon / khaen-rt-host 三个可执行，没有 {BINARY}。");
        EXIT_NOT_IMPLEMENTED
    }
}

/// 找原工具：先看自身同目录（发布件 `bin/` 或 `target/<triple>/debug` 都在同一目录），再走 PATH。
fn find_binary() -> Option<PathBuf> {
    let file_name = format!("{}{}", sound::BINARY, std::env::consts::EXE_SUFFIX);
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join(&file_name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(&file_name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        // Windows 上用扩展名判定（`file_name` 已带 EXE_SUFFIX）。
        true
    }
}

/// 逐字转发：argv 原样、stdio 继承、退出码原样返回（用户看到的与直接跑旧工具一致）。
fn forward(binary: &Path, argv: &[String]) -> i32 {
    let status = Command::new(binary)
        .args(argv)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status();
    match status {
        Ok(status) => status.code().unwrap_or(EXIT_FAILURE),
        Err(error) => {
            eprintln!("khaen dev sound: 启动 {} 失败：{error}", binary.display());
            EXIT_FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::SOUND_SUBCOMMANDS;
    use crate::EXIT_USAGE;
    use sound::{route, Route};

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    /// 两条子命令表（CLI 的 `SOUND_SUBCOMMANDS` 与库的 `SUBCOMMANDS`）必须逐字相同：
    /// 任何一边多一个名字，都会让那个名字要么解析失败、要么落进 External 变成退出码 4。
    #[test]
    fn the_dev_sound_table_matches_the_library_table() {
        let mut cli_table = SOUND_SUBCOMMANDS.to_vec();
        let mut library_table = khaen_sound::cli::SUBCOMMANDS.to_vec();
        cli_table.sort_unstable();
        library_table.sort_unstable();
        assert_eq!(cli_table, library_table, "CLI 与库的子命令表必须一份");
        assert_eq!(
            library_table.len(),
            17,
            "17 个名字：14 个子命令 + help/-h/--help"
        );
    }

    /// 每个子命令都走库（发布件里没有 `khaen-sound` 二进制，走 External 就等于不可用）。
    #[test]
    fn every_subcommand_routes_into_the_library() {
        for sub in khaen_sound::cli::SUBCOMMANDS {
            let expected = if matches!(*sub, "-h" | "--help" | "help") {
                Route::Help
            } else {
                Route::Library
            };
            assert_eq!(route(&argv(&[sub])), expected, "{sub} 的路由不对");
        }
        // 参数原样保留不影响路由：只有第一个词决定走哪条路。
        assert_eq!(
            route(&argv(&[
                "measure", "--wav", "a.wav", "--out", "d", "--tag", "t"
            ])),
            Route::Library
        );
    }

    /// 裸调用与库里没有的名字：前者打印用法 + 2，后者退回外部二进制（都没有就是 4）。
    #[test]
    fn bare_and_unknown_arguments_are_routed_explicitly() {
        assert_eq!(route(&[]), Route::Bare);
        assert_eq!(route(&argv(&["bogus"])), Route::External);
    }

    /// 裸调用与 `-h` 的退出码：与旧 `khaen-sound` 一致（2 / 0）。
    #[test]
    fn bare_invocation_is_a_usage_error_and_help_is_zero() {
        let command = |items: &[&str]| crate::args::SoundCommand { argv: argv(items) };
        assert_eq!(sound::run(&command(&[])), EXIT_USAGE);
        assert_eq!(sound::run(&command(&["-h"])), EXIT_OK);
        assert_eq!(sound::run(&command(&["--help"])), EXIT_OK);
        assert_eq!(sound::run(&command(&["help"])), EXIT_OK);
    }
}
