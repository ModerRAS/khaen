//! `khaen dev measure`（D-040）：研发期测量工具在 `khaen` 进程内走 `khaen_measure::cli` 库，
//! argv 原样传递、退出码与旧 `khaen-measure` 一致；发布件不新增第 4 个可执行。

use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_khaen");

fn run(args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .output()
        .expect("spawn the khaen binary")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn dev_measure_help_is_forwarded_to_the_measure_tool() {
    let output = run(&["dev", "measure", "--help"]);
    assert_eq!(output.status.code(), Some(0));
    let stdout = text(&output.stdout);
    assert!(stdout.contains("khaen-measure"), "stdout: {stdout}");
    assert!(stdout.contains("用法:"), "stdout: {stdout}");
    assert!(!stdout.contains("未迁移"), "stdout: {stdout}");
}

#[test]
fn dev_measure_bare_and_unknown_match_the_old_exit_codes() {
    let bare = run(&["dev", "measure"]);
    assert_eq!(bare.status.code(), Some(2));
    let bare_out = format!("{}{}", text(&bare.stdout), text(&bare.stderr));
    assert!(bare_out.contains("khaen-measure"), "output: {bare_out}");
    let unknown = run(&["dev", "measure", "bogus-subcommand"]);
    assert_eq!(unknown.status.code(), Some(2));
    let stderr = text(&unknown.stderr);
    assert!(stderr.contains("未知子命令"), "stderr: {stderr}");
    assert!(!stderr.contains("未迁移"), "stderr: {stderr}");
}

#[test]
fn dev_list_reports_measure_as_migrated() {
    let output = run(&["dev", "list"]);
    assert_eq!(output.status.code(), Some(0));
    let stdout = text(&output.stdout);
    assert!(
        stdout.contains("已接入口：参数与 khaen-measure 逐字一致"),
        "stdout: {stdout}"
    );
    assert!(stdout.contains("khaen dev measure"), "stdout: {stdout}");
    assert!(
        !stdout.contains("原工具 khaen-measure        未迁移"),
        "stdout: {stdout}"
    );
}
