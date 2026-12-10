//! khaen 构建入口（`cargo xtask`）。
//!
//! # 为什么需要它
//!
//! `crates/daemon/build.rs` 在**编译期**把仓库根 `webui/dist` 编进 daemon 二进制，
//! 所以「先 `pnpm build`，再 `cargo build`」是硬顺序。这个顺序以前只写在
//! `webui/README.md` 和人的记忆里，踩过两次坑：
//!
//! 1. 改了前端源码没重建 dist -> daemon 内嵌的还是旧资源，测试假绿/假红；
//! 2. 全新克隆的机器直接 `cargo build` -> build.rs 明确失败，但人不知道该跑什么。
//!
//! 这里把顺序固化成一条命令，本地与 CI 用同一条。
//!
//! # 命令
//!
//! ```text
//! cargo xtask ui          构建前端到 webui/dist（安装依赖 + vite build）
//! cargo xtask ui-check    把前端构建到临时目录，与 webui/dist 逐字节比对（不写仓库）
//! cargo xtask versions    打印 webui 与 workspace 版本；--strict 不一致时失败
//! cargo xtask check       fmt --check + clippy -D warnings + test + ui-check
//! cargo xtask build       ui + cargo build --release
//! ```
//!
//! # 边界
//!
//! - **不**联网安装 Rust 依赖；前端依赖由 `pnpm install --frozen-lockfile` 负责；
//! - `ui-check` 只读仓库、写临时目录，跑完即删；**永远不覆盖 `webui/dist`**；
//! - 不引入任何第三方 crate：这个工具要在 Windows 开发机、Linux CI、N150 三处都能直接跑。

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

/// 仓库根（`xtask/` 的上一级）。
fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask must live inside the repository root")
        .to_path_buf()
}

/// 前端目录。
fn webui() -> PathBuf {
    root().join("webui")
}

/// 前端构建产物目录（daemon 内嵌的来源）。
fn dist() -> PathBuf {
    webui().join("dist")
}

/// 在 Windows 上 `pnpm` 是 `.cmd`，必须经 `cmd /C` 才能启动。
fn pnpm_command() -> Command {
    if cfg!(windows) {
        let mut command = Command::new("cmd");
        command.arg("/C").arg("pnpm");
        command
    } else {
        Command::new("pnpm")
    }
}

/// 运行一条命令；失败时打印命令行并返回 false（不 panic：构建工具要能继续报告下一步）。
fn run(mut command: Command, label: &str) -> bool {
    let status = match command.status() {
        Ok(status) => status,
        Err(error) => {
            eprintln!("xtask: {label} 无法启动: {error}");
            return false;
        }
    };
    if status.success() {
        true
    } else {
        eprintln!("xtask: {label} 失败（{status}）");
        false
    }
}

/// 在指定目录里跑 pnpm。
fn pnpm(dir: &Path, args: &[&str]) -> bool {
    let mut command = pnpm_command();
    command.current_dir(dir).args(args);
    let label = format!("pnpm {}", args.join(" "));
    run(command, &label)
}

/// `cargo xtask ui`：安装依赖并构建到 `webui/dist`。
fn cmd_ui() -> bool {
    let dir = webui();
    if !dir.is_dir() {
        eprintln!("xtask: 找不到前端目录 {}", dir.display());
        return false;
    }
    if !pnpm(&dir, &["install", "--frozen-lockfile"]) {
        return false;
    }
    pnpm(&dir, &["build"])
}

/// 递归收集目录下的 (相对路径, 内容)。
fn snapshot(base: &Path) -> Result<BTreeMap<String, Vec<u8>>, String> {
    fn walk(dir: &Path, base: &Path, out: &mut BTreeMap<String, Vec<u8>>) -> Result<(), String> {
        let entries =
            fs::read_dir(dir).map_err(|error| format!("读目录 {}: {error}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|error| format!("读目录项: {error}"))?;
            let path = entry.path();
            if path.is_dir() {
                walk(&path, base, out)?;
            } else if path.is_file() {
                let relative = path
                    .strip_prefix(base)
                    .map_err(|error| format!("相对路径: {error}"))?
                    .to_string_lossy()
                    .replace('\\', "/");
                let bytes =
                    fs::read(&path).map_err(|error| format!("读 {}: {error}", path.display()))?;
                out.insert(relative, bytes);
            }
        }
        Ok(())
    }
    let mut out = BTreeMap::new();
    walk(base, base, &mut out)?;
    Ok(out)
}

/// `cargo xtask ui-check`：构建到临时目录，与提交进仓库的 `webui/dist` 逐字节比对。
///
/// 这条命令回答的问题是「**提交进 git 的 dist，是不是当前 src 的构建产物**」——
/// 也就是 CI 里那个 `Committed dist is up to date` 检查的本地版本，但更强：
/// 它不看 git status（那会被一次没提交的构建骗过），而是真的重算一遍再比字节。
fn cmd_ui_check() -> bool {
    let dir = webui();
    let committed = dist();
    if !committed.is_dir() {
        eprintln!("xtask: 找不到已提交的 {}", committed.display());
        return false;
    }
    let stamp = std::process::id();
    let temp = env::temp_dir().join(format!("khaen-dist-check-{stamp}"));
    if temp.exists() {
        let _ = fs::remove_dir_all(&temp);
    }
    if !pnpm(
        &dir,
        &[
            "exec",
            "vite",
            "build",
            "--outDir",
            &temp.to_string_lossy(),
            "--emptyOutDir",
        ],
    ) {
        let _ = fs::remove_dir_all(&temp);
        return false;
    }
    let fresh = match snapshot(&temp) {
        Ok(map) => map,
        Err(error) => {
            eprintln!("xtask: 读临时构建失败: {error}");
            let _ = fs::remove_dir_all(&temp);
            return false;
        }
    };
    let old = match snapshot(&committed) {
        Ok(map) => map,
        Err(error) => {
            eprintln!("xtask: 读 webui/dist 失败: {error}");
            let _ = fs::remove_dir_all(&temp);
            return false;
        }
    };
    let _ = fs::remove_dir_all(&temp);

    let mut problems: Vec<String> = Vec::new();
    for (path, bytes) in &fresh {
        match old.get(path) {
            None => problems.push(format!("  缺少: {path}")),
            Some(committed_bytes) if committed_bytes != bytes => {
                problems.push(format!("  内容不同: {path}"))
            }
            Some(_) => {}
        }
    }
    for path in old.keys() {
        if !fresh.contains_key(path) {
            problems.push(format!("  多余: {path}"));
        }
    }
    if problems.is_empty() {
        println!("xtask: webui/dist 与源码一致（{} 个文件）", fresh.len());
        true
    } else {
        eprintln!("xtask: webui/dist 与 webui/src 不一致——改了前端源码但没重建 dist。");
        for problem in &problems {
            eprintln!("{problem}");
        }
        eprintln!("xtask: 修复：cargo xtask ui 然后提交 webui/dist");
        false
    }
}

/// 从 `webui/package.json` 里取 `version`（不引 serde：只找第一个 "version" 键）。
fn webui_version() -> Option<String> {
    let text = fs::read_to_string(webui().join("package.json")).ok()?;
    let key = "\"version\"";
    let start = text.find(key)? + key.len();
    let rest = &text[start..];
    let colon = rest.find(':')?;
    let rest = &rest[colon + 1..];
    let quote = rest.find('"')?;
    let rest = &rest[quote + 1..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

/// `cargo xtask versions`：webui 版本 vs workspace 版本。
///
/// 目前两者**并不相等**（webui 0.3.0 / workspace 0.1.93），页面上会同时显示这两个数。
/// 所以默认只报告；`--strict` 时才把不一致当失败——等决定「两个版本号怎么联动」后再开。
fn cmd_versions(strict: bool) -> bool {
    let workspace = env!("CARGO_PKG_VERSION");
    match webui_version() {
        Some(web) => {
            println!("workspace(daemon) = {workspace}");
            println!("webui             = {web}");
            if web == workspace {
                println!("xtask: 两个版本号一致");
                true
            } else {
                println!("xtask: 两个版本号不同（当前预期如此：webui 与 daemon 各自演进）");
                !strict
            }
        }
        None => {
            eprintln!("xtask: 读不到 webui/package.json 的 version");
            false
        }
    }
}

/// `cargo xtask check`：本地等价于 CI 的一组门禁。
fn cmd_check() -> bool {
    let mut ok = true;
    let mut command = Command::new("cargo");
    command.args(["fmt", "--all", "--check"]);
    ok &= run(command, "cargo fmt --check");

    let mut command = Command::new("cargo");
    command.args([
        "clippy",
        "--workspace",
        "--all-targets",
        "--",
        "-D",
        "warnings",
    ]);
    ok &= run(command, "cargo clippy");

    let mut command = Command::new("cargo");
    command.args(["test", "--workspace"]);
    ok &= run(command, "cargo test");

    ok &= cmd_ui_check();
    ok
}

/// `cargo xtask build`：先构建前端再编 release（顺序不能反）。
fn cmd_build() -> bool {
    if !cmd_ui() {
        return false;
    }
    let mut command = Command::new("cargo");
    command.args(["build", "--release"]);
    run(command, "cargo build --release")
}

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let command = args.next().unwrap_or_default();
    let rest: Vec<String> = args.collect();
    let ok = match command.as_str() {
        "ui" => cmd_ui(),
        "ui-check" => cmd_ui_check(),
        "versions" => cmd_versions(rest.iter().any(|arg| arg == "--strict")),
        "check" => cmd_check(),
        "build" => cmd_build(),
        "" | "--help" | "-h" | "help" => {
            println!("用法: cargo xtask <ui|ui-check|versions [--strict]|check|build>");
            true
        }
        other => {
            eprintln!("xtask: 未知命令 {other:?}");
            eprintln!("用法: cargo xtask <ui|ui-check|versions [--strict]|check|build>");
            false
        }
    };
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
