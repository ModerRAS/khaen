//! T321 自证：rt-check coverage —— RT 模块清单覆盖（新模块默认免检 = FAIL）。
//!
//! 覆盖点：
//! - 纯函数 `check`：全部归类 PASS；未归类 / 清单失效 / 排除无理由 / 重复 / 越界 各自 FAIL；
//! - CLI：真实仓库（crates/host/src + crates/rt-host/src）必须 PASS，且 scanned == scan + exclude；
//!   fixture 负例以退出码 1 结束并打印「未归类: …」。

use std::path::PathBuf;
use std::process::Command;

use khaen_rt_check::coverage::{self, check};
use khaen_rt_check::Report;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_rt-check")
}

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn fixtures() -> PathBuf {
    manifest_dir().join("fixtures/coverage")
}

fn repo_root() -> PathBuf {
    manifest_dir().join("../..")
}

fn fixture_files() -> Vec<String> {
    vec![
        "host/src/rt_a.rs".to_string(),
        "rt-host/src/rt_b.rs".to_string(),
    ]
}

fn read_manifest(name: &str) -> String {
    std::fs::read_to_string(fixtures().join("manifests").join(name)).expect("read manifest fixture")
}

fn rules(report: &Report) -> Vec<&'static str> {
    report.violations.iter().map(|v| v.rule).collect()
}

/// 从 `PASS coverage scanned=N scan=M exclude=K` 里取数字。
fn field(stdout: &str, name: &str) -> usize {
    let prefix = format!("{name}=");
    let start = stdout
        .find(&prefix)
        .unwrap_or_else(|| panic!("缺少 {prefix}: {stdout}"));
    let digits: String = stdout[start + prefix.len()..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().expect("parse count")
}

#[test]
fn check_passes_when_every_file_is_classified() {
    let report = check(&read_manifest("pass.txt"), &fixture_files());
    assert!(report.ok(), "{:?}", report.report.violations);
    assert_eq!(report.scanned, 2);
    assert_eq!(report.scan, 1);
    assert_eq!(report.exclude, 1);
}

#[test]
fn check_fails_on_unlisted_file() {
    let report = check(&read_manifest("unlisted.txt"), &fixture_files());
    assert!(!report.ok());
    assert!(rules(&report.report).contains(&"C-UNLISTED"));
    let message = &report.report.violations[0].detail;
    assert!(message.contains("未归类: rt-host/src/rt_b.rs"), "{message}");
    assert!(message.contains("排除必须写理由"), "{message}");
}

#[test]
fn check_fails_on_manifest_entry_without_file() {
    let report = check(&read_manifest("missing.txt"), &fixture_files());
    assert!(!report.ok());
    assert!(rules(&report.report).contains(&"C-MISSING"));
    assert!(report
        .report
        .violations
        .iter()
        .any(|v| v.detail.contains("host/src/rt_gone.rs")));
}

#[test]
fn check_fails_on_exclude_without_reason() {
    let report = check(&read_manifest("noreason.txt"), &fixture_files());
    assert!(!report.ok());
    assert_eq!(rules(&report.report), vec!["C-NOREASON"]);
    assert!(report.report.violations[0]
        .detail
        .contains("rt-host/src/rt_b.rs"));
}

#[test]
fn check_fails_on_duplicate_entry() {
    let report = check(&read_manifest("duplicate.txt"), &fixture_files());
    assert!(!report.ok());
    assert!(rules(&report.report).contains(&"C-DUPLICATE"));
}

#[test]
fn check_fails_on_entry_outside_scan_roots() {
    let report = check(&read_manifest("outofscope.txt"), &fixture_files());
    assert!(!report.ok());
    assert!(rules(&report.report).contains(&"C-OUTOFSCOPE"));
    assert!(report
        .report
        .violations
        .iter()
        .any(|v| v.detail.contains("core/src/not_scanned.rs")));
}

#[test]
fn cli_fixture_pass_exit_0() {
    let output = Command::new(bin())
        .args(["coverage", "--root"])
        .arg(fixtures().join("root"))
        .arg("--manifest")
        .arg(fixtures().join("manifests/pass.txt"))
        .output()
        .expect("run rt-check coverage");
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("PASS coverage scanned=2 scan=1 exclude=1"),
        "stdout={stdout}"
    );
}

#[test]
fn cli_fixture_unlisted_exit_1() {
    let output = Command::new(bin())
        .args(["coverage", "--root"])
        .arg(fixtures().join("root"))
        .arg("--manifest")
        .arg(fixtures().join("manifests/unlisted.txt"))
        .output()
        .expect("run rt-check coverage");
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("未归类: rt-host/src/rt_b.rs"),
        "stderr={stderr}"
    );
}

#[test]
fn cli_manifest_argument_requires_value() {
    let output = Command::new(bin())
        .args(["coverage", "--manifest"])
        .output()
        .expect("run rt-check coverage");
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn cli_real_repo_manifest_covers_all_modules() {
    assert_eq!(
        coverage::default_manifest(),
        manifest_dir().join("rt-modules.txt"),
        "默认清单必须随 crate 走（CI 从仓库根跑 cargo run）"
    );
    // 与 CI 完全一致：cwd = 仓库根，--root 用默认值 crates。
    let output = Command::new(bin())
        .arg("coverage")
        .current_dir(repo_root())
        .output()
        .expect("run rt-check coverage");
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.starts_with("PASS coverage "), "stdout={stdout}");
    let scanned = field(&stdout, "scanned");
    let scan = field(&stdout, "scan");
    let exclude = field(&stdout, "exclude");
    assert!(scanned > 0, "stdout={stdout}");
    assert_eq!(
        scanned,
        scan + exclude,
        "每个 host/rt-host 源文件都必须归类: stdout={stdout}"
    );
}
