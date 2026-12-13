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

// ---------------------------------------------------------------------------
// 测量 worker（daemon 的 measure 契约；D-038/D-041）
// ---------------------------------------------------------------------------

fn temp_dir(tag: &str) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU32, Ordering};
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "khaen-measure-cli-{}-{tag}-{unique}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// 没有 --audible = 允许出声：退出码 3，stdout 仍然只有一行 JSON，且不写任何产物。
#[test]
fn measure_without_audible_is_refused_with_its_own_exit_code() {
    let dir = temp_dir("unauthorized");
    let output = dir.display().to_string();
    let result = run(&[
        "measure",
        "--project",
        "demo",
        "--output-dir",
        &output,
        "--backend",
        "fake",
        "--json",
    ]);
    assert_eq!(result.status.code(), Some(3));
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert_eq!(
        stdout.lines().count(),
        1,
        "--json 时 stdout 只许一行 JSON：{stdout}"
    );
    let json = khaen_measure::Json::parse(stdout.trim()).expect("stdout is JSON");
    assert_eq!(
        json.get("ok").and_then(khaen_measure::Json::as_bool),
        Some(false)
    );
    assert_eq!(
        json.get("error").and_then(|error| error.get_str("code")),
        Some("E_MEASURE_AUTHORIZATION")
    );
    assert!(!dir.join("capture").exists(), "拒绝时不许写采集");
    assert!(!dir.join("tool-receipt.json").exists(), "拒绝时不许写回执");
    let _ = std::fs::remove_dir_all(&dir);
}

/// fake 后端的一整轮测量：退出 0、stdout 一行 JSON、capture/ch0.wav + 回执按契约落盘。
#[test]
fn fake_measure_writes_the_daemon_contract_files_and_one_json_line() {
    let dir = temp_dir("fake");
    let output = dir.display().to_string();
    let result = run(&[
        "measure",
        "--project",
        "demo",
        "--output-dir",
        &output,
        "--audible",
        "--backend",
        "fake",
        "--channels",
        "0",
        "--sweep-seconds",
        "0.1",
        "--pre-seconds",
        "0.1",
        "--post-seconds",
        "0.1",
        "--json",
    ]);
    assert_eq!(
        result.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert_eq!(
        stdout.lines().count(),
        1,
        "--json 时 stdout 只许一行：{stdout}"
    );
    let json = khaen_measure::Json::parse(stdout.trim()).expect("stdout is JSON");
    assert_eq!(
        json.get("ok").and_then(khaen_measure::Json::as_bool),
        Some(true)
    );
    assert_eq!(json.get_str("backend"), Some("fake"));
    assert_eq!(
        json.get("simulated").and_then(khaen_measure::Json::as_bool),
        Some(true)
    );
    let capture = dir.join("capture").join("ch0.wav");
    assert!(capture.is_file(), "capture/ch0.wav 没写出来");
    let receipt = dir.join("tool-receipt.json");
    assert!(receipt.is_file(), "tool-receipt.json 没写出来");
    let receipt_text = std::fs::read_to_string(&receipt).expect("read receipt");
    let receipt = khaen_measure::Json::parse(&receipt_text).expect("receipt is JSON");
    assert_eq!(
        receipt.get_str("schema"),
        Some("khaen-measure-tool-receipt/v1")
    );
    assert!(receipt.get_arr("captures").expect("captures").len() == 1);
    // 日志走 stderr，不污染 stdout 的那一行 JSON。
    assert!(
        !String::from_utf8_lossy(&result.stderr).is_empty(),
        "日志应当走 stderr"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
