//! `khaen dev`：**开发期工具命名空间**（不用于用户环境，也不随发布件分发）。
//!
//! 为什么需要它（T98-01）：发布件只允许 `khaen` / `khaen-daemon` / `khaen-rt-host` 三个
//! 可执行文件，研发期工具（`khaen-sound`、`khaen-analyze`、`khaen-cal-tools` …）不再分发；
//! 但它们的能力还在，于是统一挂到 `khaen dev …` 下面：入口唯一，产品面干净。
//!
//! 纪律：已迁移的就真能用（复用库逻辑），没迁移的只报「未迁移 + 原可执行文件名」并返回 4。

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
    println!("  khaen dev sound 的子命令与参数与 khaen-sound 逐字一致（gate / inspect / play / measure …）。");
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
    eprintln!("  已接入：khaen dev sound（子命令与 khaen-sound 逐字一致）");
    EXIT_NOT_IMPLEMENTED
}

/// `khaen dev sound …`。
///
/// 转发优先：找得到 `khaen-sound`（同目录 → PATH）就把 argv **逐字**交给它，stdio 继承、
/// 退出码原样返回。这样 `gate` / `inspect` / `play` / `measure` 的行为、输出与审计记录跟
/// 旧工具完全一致——AGENTS.md §5.1 的四步协议正是按这些名字与退出码写的，改名即失效。
///
/// 找不到二进制时（发布件不带它）：`gate` / `inspect` 用 `khaen_sound` 库兜底（同一套闸门
/// 判定与 WAV 包络，不碰 ALSA）；`play` / `measure` 要开播放设备、必须过原工具的闸门与审计，
/// 因此如实报「未迁移」并返回 4，不假装能播。
pub mod sound {
    use std::path::Path;

    use super::{find_binary, forward};
    use crate::args::SoundCommand;
    use crate::{EXIT_DENIED, EXIT_NOT_IMPLEMENTED, EXIT_OK, EXIT_USAGE};
    use khaen_sound::{gate, wav};

    /// 原工具的二进制名（逐字转发时用）。
    pub const BINARY: &str = "khaen-sound";
    /// RMS 包络窗口（秒）与门限（相对本文件峰值的 dB）：与 `crates/sound-tool/src/main.rs`
    /// 的 `ENV_WINDOW_S` / `ENV_THRESHOLD_REL_DB` 同一口径（兜底实现必须给出同样的判定）。
    pub const ENVELOPE_WINDOW_S: f64 = 0.02;
    /// 包络门限。
    pub const ENVELOPE_THRESHOLD_REL_DB: f64 = -40.0;

    /// 执行 `khaen dev sound <argv…>`。
    pub fn run(command: &SoundCommand) -> i32 {
        let argv = command.argv.as_slice();
        match find_binary() {
            Some(binary) => forward(&binary, argv),
            None => fallback(argv),
        }
    }

    pub(crate) fn fallback(argv: &[String]) -> i32 {
        match argv.first().map(String::as_str) {
            Some("gate") => gate_fallback(),
            Some("inspect") => inspect_fallback(&argv[1..]),
            Some("-h" | "--help" | "help") => {
                print_usage();
                EXIT_OK
            }
            Some(other) => not_migrated(other),
            None => {
                print_usage();
                EXIT_USAGE
            }
        }
    }

    fn print_usage() {
        println!("khaen dev sound —— 出声/测量入口（子命令与参数与 {BINARY} 逐字一致）");
        println!();
        println!("  khaen dev sound gate                    现在能不能出声（0=允许 / 3=拒绝）");
        println!("  khaen dev sound inspect <WAV>            看文件响多久、最长连续几秒（不播放）");
        println!("  khaen dev sound play <WAV> [--device DEV] [--dry-run]");
        println!(
            "  khaen dev sound measure --wav <WAV> --out <DIR> --tag <NAME> [--lead] [--tail] [--gain-db] [--dry-run]"
        );
        println!();
        println!("  转发：同目录或 PATH 上有 {BINARY} 时逐字转发（行为/输出/审计与旧工具一致）；");
        println!(
            "        没有时 gate/inspect 走 khaen_sound 库兜底，其余子命令报未迁移（退出码 4）。"
        );
    }

    fn not_migrated(sub: &str) -> i32 {
        eprintln!("khaen dev sound {sub}: 未迁移（需要 {BINARY} 二进制）");
        eprintln!("  原工具：{BINARY} {sub} …（只在工作区构建，不进发布件）");
        eprintln!("  已兜底实现：gate / inspect（走 khaen_sound 库，不碰 ALSA）");
        eprintln!("  要开播放设备的子命令必须经过原工具的闸门与审计，CLI 还没有等价实现。");
        EXIT_NOT_IMPLEMENTED
    }

    /// 兜底 `gate`：与 `khaen-sound gate` 同一套判定，并照写审计行（配额统计不能断）。
    fn gate_fallback() -> i32 {
        let now = gate::now_epoch();
        let audit = gate::Audit::from_env();
        let used = audit.used_today_s();
        let head = format!(
            "现在 {}，今日已用 {:.0}/{:.0} 秒",
            gate::fmt_local(now),
            used,
            gate::DAILY_BUDGET_S
        );
        println!("（兜底实现：没有找到 {BINARY}，用 khaen_sound::gate 的同一套判定，审计行照写）");
        match gate::check_window(now) {
            Ok(()) => {
                println!("ALLOW  {head}");
                let _ = audit.append("gate", "-", &audit_extra("allowed", None));
                EXIT_OK
            }
            Err(deny) => {
                println!("DENY   {head}");
                println!("       原因: {deny}");
                let _ = audit.append("gate", "-", &audit_extra("denied", Some(&deny.to_string())));
                EXIT_DENIED
            }
        }
    }

    /// 兜底 `inspect`：同一套 WAV 包络；**不**打印 SPL 预测（链路增益常数在旧 bin 里，编不得）。
    fn inspect_fallback(args: &[String]) -> i32 {
        let positionals = positionals(args);
        let Some(path) = positionals.first() else {
            eprintln!("用法: khaen dev sound inspect <WAV>");
            return EXIT_USAGE;
        };
        let info = match wav::read(Path::new(path)) {
            Ok(info) => info,
            Err(reason) => {
                eprintln!("{reason}");
                return EXIT_USAGE;
            }
        };
        let run_s = info.longest_run_s_rel(ENVELOPE_WINDOW_S, ENVELOPE_THRESHOLD_REL_DB);
        println!("（兜底实现：没有找到 {BINARY}；同一套 WAV 包络，未打印 SPL 预测——链路增益在旧 bin 内）");
        println!("文件        {path}");
        println!(
            "格式        {} 声道 / {} bit / {} Hz",
            info.channels, info.bits, info.sample_rate
        );
        println!("文件时长    {:.2} s", info.duration_s());
        println!(
            "峰值        {:.1} dBFS",
            20.0 * (info.peak_abs() as f64).max(1e-12).log10()
        );
        println!(
            "最长连续    {:.2} s   （{:.0} ms RMS 包络 / 门限 峰值{:.0} dB / 上限 {:.0} s）",
            run_s,
            ENVELOPE_WINDOW_S * 1000.0,
            ENVELOPE_THRESHOLD_REL_DB,
            gate::MAX_CONTINUOUS_S
        );
        if run_s > gate::MAX_CONTINUOUS_S {
            println!("判定        不合规：连续发声太长");
            EXIT_DENIED
        } else {
            println!("判定        时长合规（还要看时间窗与日配额）");
            EXIT_OK
        }
    }

    /// 审计行附加字段：与 `crates/sound-tool/src/main.rs::extra` 同形。
    ///
    /// `Audit::used_today_s()` 按 `"day"` / `"status"` / `"planned_s"` 三个键统计，
    /// 形状一变配额就统计不到——所以这里刻意逐字复刻，迁移完成后应改为库函数。
    fn audit_extra(status: &str, note: Option<&str>) -> String {
        let now = gate::now_epoch();
        let mut extra = format!(
            ",\"status\":\"{status}\",\"day\":\"{}\",\"planned_s\":0.000",
            gate::local_day_key(now)
        );
        if let Some(note) = note.filter(|note| !note.is_empty()) {
            extra.push_str(&format!(",\"note\":\"{}\"", escape(note)));
        }
        extra
    }

    fn escape(text: &str) -> String {
        text.replace('\\', "\\\\").replace('"', "\\\"")
    }

    /// 位置参数抽取：与 `khaen-sound` 的 `positional()` 同规则（`--dry-run` 是无值开关）。
    fn positionals(args: &[String]) -> Vec<&str> {
        let mut out = Vec::new();
        let mut index = 0;
        while index < args.len() {
            let arg = args[index].as_str();
            if arg.starts_with("--") {
                let takes_value = !matches!(arg, "--dry-run");
                index += if takes_value { 2 } else { 1 };
                continue;
            }
            out.push(arg);
            index += 1;
        }
        out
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
            eprintln!(
                "khaen dev sound: 启动 {} 失败：{error}（改用兜底判断）",
                binary.display()
            );
            sound::fallback(argv)
        }
    }
}
