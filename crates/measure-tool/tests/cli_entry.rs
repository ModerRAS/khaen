//! 冒烟：把命令行搬进库之后，旧 `khaen-measure` 可执行（薄壳）仍然给出同样的退出码与用法。
//!
//! 为什么要有这条集成测试：`khaen measure-worker` 与旧 bin 共用 `khaen_measure::cli`，
//! 只测库入口不够——还要证明 `main.rs` 这个薄壳没有把退出码或 usage 弄丢（D-041 的
//! 「行为逐字不变」）。真设备测量不在本机跑（NOT_RUN）。

use std::process::{Command, Output};

/// cargo 传给集成测试的「本 crate 的 bin」路径。
const BIN: &str = env!("CARGO_BIN_EXE_khaen-measure");

fn run(args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .output()
        .expect("spawn the khaen-measure binary")
}

#[test]
fn help_exits_zero_and_prints_the_usage() {
    let output = run(&["--help"]);
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("khaen-measure plan"),
        "用法文本不见了：{stdout}"
    );
    assert!(
        stdout.contains("khaen-measure snapshot"),
        "用法文本不完全：{stdout}"
    );
}

#[test]
fn no_args_and_unknown_subcommands_are_usage_errors() {
    assert_eq!(run(&[]).status.code(), Some(2));
    let output = run(&["bogus"]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("bogus"), "错误里没点名子命令：{stderr}");
}
