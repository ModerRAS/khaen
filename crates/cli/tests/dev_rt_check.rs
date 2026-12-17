//! `khaen dev rt-check`：研发期 RT 契约检查在 `khaen` 进程内走库入口（D-040）。
//! 只跑离线检查；不碰设备。

use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_khaen");

fn run(args: &[&str]) -> Output {
    Command::new(BIN).args(args).output().expect("spawn khaen")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn dev_rt_check_help_and_checks_are_forwarded_to_the_rt_check_library() {
    let help = run(&["dev", "rt-check", "--help"]);
    assert_eq!(help.status.code(), Some(0));
    let stdout = text(&help.stdout);
    assert!(stdout.contains("rt-check "), "stdout: {stdout}");
    assert!(stdout.contains("abi-layout"), "stdout: {stdout}");
    assert!(!stdout.contains("未迁移"), "stdout: {stdout}");
    let check = run(&["dev", "rt-check", "abi-layout"]);
    assert_eq!(check.status.code(), Some(0));
    let out = text(&check.stdout);
    assert!(out.starts_with("PASS abi-layout"), "stdout: {out}");
}

#[test]
fn dev_rt_check_bare_and_unknown_match_the_old_exit_codes() {
    let bare = run(&["dev", "rt-check"]);
    assert_eq!(bare.status.code(), Some(2));
    let err = format!("{}{}", text(&bare.stdout), text(&bare.stderr));
    assert!(
        err.contains("rt-check") && err.contains("用法"),
        "output: {err}"
    );
    let unknown = run(&["dev", "rt-check", "bogus-subcommand"]);
    assert_eq!(unknown.status.code(), Some(2));
    let err = text(&unknown.stderr);
    assert!(
        err.contains("unknown command: bogus-subcommand"),
        "stderr: {err}"
    );
    assert!(!err.contains("未迁移"), "stderr: {err}");
}

#[test]
fn dev_list_reports_rt_check_as_migrated() {
    let output = run(&["dev", "list"]);
    assert_eq!(output.status.code(), Some(0));
    let stdout = text(&output.stdout);
    assert!(
        stdout.contains("已接入口：参数与 rt-check 逐字一致"),
        "stdout: {stdout}"
    );
    assert!(stdout.contains("khaen dev rt-check"), "stdout: {stdout}");
    assert!(
        !stdout.contains("原工具 rt-check             未迁移"),
        "stdout: {stdout}"
    );
}
