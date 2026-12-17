//! `khaen dev motu`：研发期 MOTU CueMix 控制在 `khaen` 进程内走库入口（D-040）。
//! 只跑不带设备参数的调用；不探测、不写设备。

use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_khaen");

fn run(args: &[&str]) -> Output {
    Command::new(BIN).args(args).output().expect("spawn khaen")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn dev_motu_help_and_version_are_forwarded_to_the_motu_tool() {
    let help = run(&["dev", "motu", "--help"]);
    assert_eq!(help.status.code(), Some(0));
    let stdout = text(&help.stdout);
    assert!(
        stdout.contains("khaen-motu - MOTU UltraLite-mk5 CueMix 5 control"),
        "stdout: {stdout}"
    );
    assert!(stdout.contains("USAGE:"), "stdout: {stdout}");
    assert!(!stdout.contains("未迁移"), "stdout: {stdout}");
    let version = run(&["dev", "motu", "--version"]);
    assert_eq!(version.status.code(), Some(0));
    assert!(
        text(&version.stdout).starts_with("khaen-motu "),
        "stdout: {}",
        text(&version.stdout)
    );
}

#[test]
fn dev_motu_bare_and_unknown_match_the_old_exit_codes() {
    let bare = run(&["dev", "motu"]);
    assert_eq!(bare.status.code(), Some(2));
    let err = format!("{}{}", text(&bare.stdout), text(&bare.stderr));
    assert!(err.contains("khaen-motu:"), "output: {err}");
    let unknown = run(&["dev", "motu", "bogus-subcommand"]);
    assert_eq!(unknown.status.code(), Some(2));
    let err = text(&unknown.stderr);
    assert!(err.contains("khaen-motu:"), "stderr: {err}");
    assert!(!err.contains("未迁移"), "stderr: {err}");
}

#[test]
fn dev_list_reports_motu_as_migrated() {
    let output = run(&["dev", "list"]);
    assert_eq!(output.status.code(), Some(0));
    let stdout = text(&output.stdout);
    assert!(
        stdout.contains("已接入口：参数与 khaen-motu 逐字一致"),
        "stdout: {stdout}"
    );
    assert!(stdout.contains("khaen dev motu"), "stdout: {stdout}");
    assert!(
        !stdout.contains("原工具 khaen-motu           未迁移"),
        "stdout: {stdout}"
    );
}
