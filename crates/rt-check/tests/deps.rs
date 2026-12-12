//! T21 自证：rt-check deps —— 依赖方向门禁（[scan] 的 RT 模块不得引用 [exclude] 的控制面模块）。
//!
//! 覆盖点：
//! - use 树展开 / 跨行 use / 最深模块文件解析（super::command 不算父模块 mod.rs）；
//! - 干净树 PASS；引用控制面 FAIL 且信息点名「哪个 RT 模块引用哪个控制面模块」；
//! - [allow-dep] 基线放行、--strict 忽略基线；失效豁免（STALE）/ 两端分类错误（SCOPE）/ 缺理由（NOREASON）；
//! - CLI：fixture pass/fail 退出码；真实仓库 deps PASS 且基线全覆盖，coverage 输出带 deps 计数。

use std::path::PathBuf;
use std::process::Command;

use khaen_rt_check::coverage;
use khaen_rt_check::deps::{
    self, expand_use_tree, use_statements, DepReport, RULE_DEP, RULE_SCOPE, RULE_STALE,
};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_rt-check")
}

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn fixtures() -> PathBuf {
    manifest_dir().join("fixtures/deps")
}

fn repo_root() -> PathBuf {
    manifest_dir().join("../..")
}

fn read_manifest(name: &str) -> String {
    std::fs::read_to_string(fixtures().join("manifests").join(name)).expect("read manifest fixture")
}

/// 跑 fixture：先解析清单（语法/理由违规），再做依赖方向检查。
fn scan_manifest(name: &str, strict: bool) -> DepReport {
    let (manifest, parse_report) = coverage::parse_manifest(&read_manifest(name));
    let mut report = deps::check(&manifest, &fixtures().join("root"), strict).expect("deps::check");
    let mut violations = parse_report.violations;
    violations.append(&mut report.report.violations);
    report.report.violations = violations;
    report
}

fn rules(report: &DepReport) -> Vec<&'static str> {
    report.report.violations.iter().map(|v| v.rule).collect()
}

#[test]
fn expand_use_tree_handles_groups_glob_and_self() {
    assert_eq!(expand_use_tree("crate::a::b"), vec!["crate::a::b"]);
    assert_eq!(
        expand_use_tree("crate::a::{b, c::{d, e}}"),
        vec!["crate::a::b", "crate::a::c::d", "crate::a::c::e"]
    );
    assert_eq!(expand_use_tree("super::*"), vec!["super::*"]);
    assert_eq!(
        expand_use_tree("crate::control::{self, ControlThing}"),
        vec!["crate::control::self", "crate::control::ControlThing"]
    );
}

#[test]
fn use_statements_reads_multiline_imports() {
    let text = "use crate::a::{b, c};\nuse crate::d::{\n    e,\n    f,\n};\npub use crate::g;\n";
    let statements = use_statements(text);
    assert_eq!(statements.len(), 3, "{statements:?}");
    assert_eq!(statements[0].0, 1);
    assert_eq!(statements[1].0, 2);
    assert!(statements[1].1.contains("crate::d"), "{:?}", statements[1]);
    assert!(statements[1].1.contains('f'), "{:?}", statements[1]);
    assert_eq!(statements[2].0, 6);
}

#[test]
fn clean_tree_passes() {
    let report = scan_manifest("pass.txt", false);
    assert!(report.ok(), "{:?}", report.report.violations);
    assert_eq!(report.refs, 0);
    assert_eq!(report.scanned, 4);
}

#[test]
fn control_plane_import_fails_with_both_paths() {
    let report = scan_manifest("fail.txt", false);
    assert!(!report.ok());
    assert_eq!(rules(&report), vec![RULE_DEP, RULE_DEP]);
    let messages: Vec<&str> = report
        .report
        .violations
        .iter()
        .map(|violation| violation.detail.as_str())
        .collect();
    assert!(
        messages
            .iter()
            .any(|message| message.contains("host/src/rt_bad.rs")
                && message.contains("host/src/control_thing.rs")),
        "{messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|message| message.contains("rt-host/src/control/needy.rs")
                && message.contains("rt-host/src/control/mod.rs")),
        "{messages:?}"
    );
}

#[test]
fn nested_module_file_wins_over_parent_mod_rs() {
    // bridge.rs 用 use super::command::Command：依赖目标是 rt-host/src/control/command.rs（[scan]），
    // 不是父模块 rt-host/src/control/mod.rs（[exclude]）——否则每个子模块都会误报。
    let report = scan_manifest("pass.txt", false);
    assert!(
        !report
            .report
            .violations
            .iter()
            .any(|v| v.file.contains("bridge.rs")),
        "{:?}",
        report.report.violations
    );
}

#[test]
fn allow_baseline_passes_and_strict_ignores_it() {
    let report = scan_manifest("allow.txt", false);
    assert!(report.ok(), "{:?}", report.report.violations);
    assert_eq!(report.refs, 2);
    assert_eq!(report.allowed, 2);
    let strict = scan_manifest("allow.txt", true);
    assert!(!strict.ok());
    assert_eq!(rules(&strict), vec![RULE_DEP, RULE_DEP]);
}

#[test]
fn stale_allowance_fails() {
    let report = scan_manifest("stale.txt", false);
    assert!(!report.ok());
    assert_eq!(rules(&report), vec![RULE_STALE]);
    assert!(report.report.violations[0]
        .detail
        .contains("host/src/rt_ok.rs -> host/src/control_thing.rs"));
}

#[test]
fn allowance_with_wrong_sections_fails() {
    let report = scan_manifest("scope.txt", false);
    assert!(!report.ok());
    assert_eq!(rules(&report), vec![RULE_SCOPE]);
    assert!(report.report.violations[0].detail.contains("[exclude]"));
}

#[test]
fn allowance_without_reason_fails() {
    let report = scan_manifest("noreason.txt", false);
    assert!(!report.ok());
    assert!(
        rules(&report).contains(&"C-NOREASON"),
        "{:?}",
        report.report.violations
    );
}

#[test]
fn cli_fixture_pass_exit_0() {
    let output = Command::new(bin())
        .args(["deps", "--root"])
        .arg(fixtures().join("root"))
        .arg("--manifest")
        .arg(fixtures().join("manifests/allow.txt"))
        .output()
        .expect("run rt-check deps");
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("PASS deps scanned=6 refs=2 allow=2"),
        "stdout={stdout}"
    );
}

#[test]
fn cli_fixture_fail_exit_1() {
    let output = Command::new(bin())
        .args(["deps", "--root"])
        .arg(fixtures().join("root"))
        .arg("--manifest")
        .arg(fixtures().join("manifests/fail.txt"))
        .output()
        .expect("run rt-check deps");
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("[C-DEP]"), "stderr={stderr}");
    assert!(stderr.contains("host/src/rt_bad.rs"), "stderr={stderr}");
    assert!(
        stderr.contains("host/src/control_thing.rs"),
        "stderr={stderr}"
    );
}

#[test]
fn cli_real_repo_passes_and_baseline_covers_every_reference() {
    let output = Command::new(bin())
        .arg("deps")
        .current_dir(repo_root())
        .output()
        .expect("run rt-check deps");
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.starts_with("PASS deps "), "stdout={stdout}");
    let refs = field(&stdout, "refs");
    let allow = field(&stdout, "allow");
    assert!(
        refs > 0,
        "真实仓库必须至少扫到基线里的耦合: stdout={stdout}"
    );
    assert_eq!(
        refs, allow,
        "基线必须逐条覆盖，不许静默放行: stdout={stdout}"
    );
}

#[test]
fn cli_coverage_runs_dep_gate_too() {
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
    let refs = field(&stdout, "deps_refs");
    let allow = field(&stdout, "deps_allow");
    assert_eq!(
        refs, allow,
        "coverage 步骤必须同时守住依赖方向: stdout={stdout}"
    );
}

/// 内联模块（#[cfg(test)] mod tests { }）里的 use super::* 指向**本文件所属模块**，
/// 不是父目录的 mod.rs：不把内联层数算进去就会把每个测试模块误判成依赖控制面父模块。
#[test]
fn super_inside_inline_test_module_resolves_to_own_module() {
    let manifest = "[scan]\nrt-host/src/control/nested.rs\n[exclude]\nrt-host/src/control/mod.rs  # 控制面父模块\n";
    let (manifest, report) = coverage::parse_manifest(manifest);
    assert!(report.ok(), "{:?}", report.violations);
    let index = khaen_rt_check::deps::ModuleIndex::from_manifest(&manifest);
    let nested =
        "//! x\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn t() {}\n}\n";
    assert!(
        deps::scan_text("rt-host/src/control/nested.rs", nested, &index).is_empty(),
        "内联测试模块里的 super::* 不是对父模块的依赖"
    );
    // 文件级（不在内联模块里）的 use super::X 仍然是依赖父目录 mod.rs。
    let top_level = "use super::ControlThing;\n\nmod tests {\n    use super::*;\n}\n";
    let hits = deps::scan_text("rt-host/src/control/nested.rs", top_level, &index);
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!(hits[0].control, "rt-host/src/control/mod.rs");
}

/// 从 `PASS xxx name=N` 里取数字。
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
