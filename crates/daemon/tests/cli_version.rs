//! `khaen-daemon --version` / `-V` / `--help` 必须**打印后 exit 0**，绝不启动服务。
//!
//! 为什么在子进程级别测：`--version` 不被识别时进程会继续启动（起线程、绑监听端口、永不退出），
//! 函数级单测看不见这种缺陷——只有真的拉起这个二进制、给它一个截止时间，才能证明"它会退出、
//! 而且是在启动服务之前退出"。所以这里把"超时未退出"直接判失败（并 kill 掉，别把守护进程留在
//! CI 机器上）：超时 = 缺陷复现（2026-12-13 实测正是如此）。

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_khaen-daemon");

/// 拉起二进制并限时等待退出；超时 kill 并返回 None（= 它没有退出，即缺陷复现）。
fn run_with_deadline(args: &[&str], timeout: Duration) -> Option<(i32, String, String)> {
    let mut child = Command::new(BIN)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn khaen-daemon");
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait().expect("try_wait") {
            Some(status) => {
                let mut stdout = String::new();
                let mut stderr = String::new();
                if let Some(mut pipe) = child.stdout.take() {
                    let _ = pipe.read_to_string(&mut stdout);
                }
                if let Some(mut pipe) = child.stderr.take() {
                    let _ = pipe.read_to_string(&mut stderr);
                }
                return Some((status.code().unwrap_or(-1), stdout, stderr));
            }
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

const TIMEOUT: Duration = Duration::from_secs(15);

#[test]
fn version_flag_prints_and_exits_zero_without_starting_the_service() {
    let (code, stdout, stderr) = run_with_deadline(&["--version"], TIMEOUT)
        .expect("khaen-daemon --version 没有在 15 s 内退出：说明它启动服务了（--version 应立即打印并 exit 0）");
    assert_eq!(code, 0, "stdout={stdout} stderr={stderr}");
    assert!(stdout.starts_with("khaen-daemon "), "stdout={stdout}");
    assert!(
        stdout.contains(env!("CARGO_PKG_VERSION")),
        "版本行必须带 crate 版本: {stdout}"
    );
    assert!(stderr.is_empty(), "--version 不该有 stderr: {stderr}");
}

#[test]
fn short_version_flag_is_equivalent() {
    let (code, stdout, stderr) =
        run_with_deadline(&["-V"], TIMEOUT).expect("-V 没有在 15 s 内退出");
    assert_eq!(code, 0, "stdout={stdout} stderr={stderr}");
    assert!(
        stdout.contains(env!("CARGO_PKG_VERSION")),
        "版本行必须带 crate 版本: {stdout}"
    );
}

#[test]
fn help_flag_prints_usage_and_exits_zero() {
    let (code, stdout, stderr) =
        run_with_deadline(&["--help"], TIMEOUT).expect("--help 没有在 15 s 内退出");
    assert_eq!(code, 0, "stdout={stdout} stderr={stderr}");
    assert!(stdout.contains("khaen-daemon"), "stdout={stdout}");
    assert!(
        stdout.contains("--version"),
        "用法里应提到 --version: {stdout}"
    );
}

#[test]
fn unknown_argument_exits_two_instead_of_starting_the_service() {
    // fail-closed：打错一个字符就静默启动服务（还去抢 80 端口）正是要根除的行为。
    let (code, _, stderr) = run_with_deadline(&["--config"], TIMEOUT)
        .expect("不认识的参数导致进程一直不退出：它启动服务了");
    assert_eq!(code, 2, "stderr={stderr}");
    assert!(stderr.contains("--config"), "stderr={stderr}");
}
