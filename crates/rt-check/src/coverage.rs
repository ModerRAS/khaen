//! coverage：RT 模块清单覆盖检查（防止新模块默认免检）。
//!
//! 为什么需要：forbid / drop-audit 只检查文件头写了 RT-MODULE 标记的模块——一个新加的
//! crates/host/src/foo.rs 如果没写标记、也没人评审，就静默地不受任何 RT 规则约束。
//! 本检查把「哪些文件属于 RT 扫描对象」变成显式清单（crates/rt-check/rt-modules.txt）：
//! host/src 与 rt-host/src 下的每个 .rs 必须出现在 [scan] 或 [exclude] 之一
//! （排除必须写理由），不在清单里 = FAIL；清单里指向已删文件的条目同样 FAIL（防清单腐烂）。
//!
//! 规则 ID：C-UNLISTED / C-MISSING / C-NOREASON / C-DUPLICATE / C-OUTOFSCOPE / C-SYNTAX / C-ROOT。
//!
//! 同一份清单还驱动 [crate::deps] 的依赖方向门禁（T21）：[scan] 的 RT 模块不得引用
//! [exclude] 的控制面模块；已评审的既有耦合写在 `[allow-dep]` 段（每行必须写理由，
//! 失效的豁免 FAIL）。coverage 子命令把两类检查一起跑，所以 CI 现有的 coverage 步骤
//! 同时覆盖依赖方向，不需要改工作流。

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::{collect_rs_files, Report};

/// 默认清单路径（随 crate 走：cargo run 与 CI 都从仓库根执行，清单不依赖 cwd）。
pub fn default_manifest() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("rt-modules.txt")
}

/// 覆盖检查的扫描根（相对 --root，默认 --root crates）。
pub const SCAN_ROOTS: &[&str] = &["host/src", "rt-host/src"];

/// 一条清单条目（保留行号用于报错）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestEntry {
    /// 清单文件中的 1-based 行号。
    pub line: usize,
    /// 相对 --root 的路径（已归一化为 /）。
    pub path: String,
    /// 行尾 # 后的理由（[exclude] 必填，[scan] 可省略）。
    pub reason: Option<String>,
}

/// 一条 `[allow-dep]` 基线（RT 模块 -> 它引用的控制面模块；带理由）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepAllowance {
    /// 清单文件中的 1-based 行号。
    pub line: usize,
    /// 引用方 RT 模块（必须在 [scan] 里）。
    pub rt: String,
    /// 被引用的控制面模块（必须在 [exclude] 里）。
    pub control: String,
    /// 行尾 # 后的理由（必填）。
    pub reason: Option<String>,
}

/// 解析后的清单。
#[derive(Debug, Default, Clone)]
pub struct Manifest {
    /// [scan]：RT 规则扫描对象。
    pub scan: Vec<ManifestEntry>,
    /// [exclude]：显式排除（带理由）。
    pub exclude: Vec<ManifestEntry>,
    /// [allow-dep]：已评审的 RT -> 控制面耦合基线（带理由）。
    pub allow: Vec<DepAllowance>,
}

/// 覆盖检查结果。
#[derive(Debug, Default, Clone)]
pub struct CoverageReport {
    /// 实际扫描到的 .rs 文件数（PASS 时恒等于 scan + exclude）。
    pub scanned: usize,
    /// [scan] 条目数。
    pub scan: usize,
    /// [exclude] 条目数。
    pub exclude: usize,
    /// 依赖方向：RT -> 控制面引用条数（含基线豁免的）。
    pub deps_refs: usize,
    /// 依赖方向：被 [allow-dep] 基线覆盖的条数。
    pub deps_allow: usize,
    /// 违规（空 = PASS）。
    pub report: Report,
}

impl CoverageReport {
    /// 是否 PASS（无违规）。
    pub fn ok(&self) -> bool {
        self.report.ok()
    }
}

/// 解析清单文本（纯函数；语法/理由错误进返回的 Report）。
pub fn parse_manifest(text: &str) -> (Manifest, Report) {
    let mut manifest = Manifest::default();
    let mut report = Report::default();
    let mut section: Option<Section> = None;
    for (index, raw) in text.lines().enumerate() {
        let line_no = index + 1;
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.eq_ignore_ascii_case("[scan]") {
            section = Some(Section::Scan);
            continue;
        }
        if line.eq_ignore_ascii_case("[exclude]") {
            section = Some(Section::Exclude);
            continue;
        }
        if line.eq_ignore_ascii_case("[allow-dep]") {
            section = Some(Section::Allow);
            continue;
        }
        if line.starts_with('[') {
            report.push(
                "rt-modules.txt",
                line_no,
                "C-SYNTAX",
                format!("未知段: {line}（只支持 [scan] / [exclude]）"),
            );
            continue;
        }
        let Some(current) = section.as_ref() else {
            report.push(
                "rt-modules.txt",
                line_no,
                "C-SYNTAX",
                format!("条目出现在段头之前: {line}（先写 [scan] 或 [exclude]）"),
            );
            continue;
        };
        let (path_part, reason_part) = match line.split_once('#') {
            Some((path, reason)) => (path.trim(), Some(reason.trim())),
            None => (line, None),
        };
        if matches!(current, Section::Allow) {
            let reason = reason_part.filter(|reason| !reason.is_empty());
            match parse_allowance(path_part) {
                Ok((rt, control)) => {
                    if reason.is_none() {
                        report.push(
                            "rt-modules.txt",
                            line_no,
                            "C-NOREASON",
                            format!("[allow-dep] 缺理由: {rt} -> {control} —— 请在行尾写 # 为什么允许这条依赖"),
                        );
                    }
                    manifest.allow.push(DepAllowance {
                        line: line_no,
                        rt,
                        control,
                        reason: reason.map(str::to_string),
                    });
                }
                Err(detail) => report.push("rt-modules.txt", line_no, "C-SYNTAX", detail),
            }
            continue;
        }
        let Some(path) = normalize_entry(path_part) else {
            report.push(
                "rt-modules.txt",
                line_no,
                "C-SYNTAX",
                format!("条目必须是 crates 下的相对路径: {line}"),
            );
            continue;
        };
        let reason = reason_part.filter(|reason| !reason.is_empty());
        let entry = ManifestEntry {
            line: line_no,
            path,
            reason: reason.map(str::to_string),
        };
        match current {
            Section::Scan => manifest.scan.push(entry),
            Section::Exclude => {
                if entry.reason.is_none() {
                    report.push(
                        "rt-modules.txt",
                        line_no,
                        "C-NOREASON",
                        format!("排除项缺理由: {} —— 请在行尾写 # 为什么排除", entry.path),
                    );
                }
                manifest.exclude.push(entry);
            }
            // [allow-dep] 条目在上面的分支里已解析并 continue，不会走到这里。
            Section::Allow => {}
        }
    }
    if section.is_none() {
        report.push(
            "rt-modules.txt",
            0,
            "C-SYNTAX",
            "清单里没有任何段头（至少要 [scan] 与 [exclude]）".to_string(),
        );
    }
    (manifest, report)
}

/// 覆盖检查纯函数入口：清单文本 + 磁盘上实际存在的文件（相对 --root，/ 分隔）。
pub fn check(manifest_text: &str, files: &[String]) -> CoverageReport {
    let (manifest, report) = parse_manifest(manifest_text);
    check_parsed(&manifest, report, files)
}

/// 覆盖检查主体（清单已解析；report 里带解析阶段违规）。
fn check_parsed(manifest: &Manifest, mut report: Report, files: &[String]) -> CoverageReport {
    // 去重 + 作用域检查（同一路径写两遍也算清单腐烂）。
    let mut unique: BTreeMap<String, usize> = BTreeMap::new();
    for entry in manifest.scan.iter().chain(manifest.exclude.iter()) {
        match unique.get(&entry.path) {
            Some(first) => report.push(
                &entry.path,
                entry.line,
                "C-DUPLICATE",
                format!("清单重复条目: {}（第 {first} 行已列出）", entry.path),
            ),
            None => {
                unique.insert(entry.path.clone(), entry.line);
            }
        }
        if !in_scope(&entry.path) {
            report.push(
                &entry.path,
                entry.line,
                "C-OUTOFSCOPE",
                format!(
                    "清单条目不在扫描范围: {} —— 只允许 {} 下的文件",
                    entry.path,
                    SCAN_ROOTS.join(" 与 ")
                ),
            );
        }
    }

    let mut on_disk: Vec<&str> = files.iter().map(String::as_str).collect();
    on_disk.sort_unstable();
    on_disk.dedup();

    for (path, line) in &unique {
        if in_scope(path) && on_disk.binary_search(&path.as_str()).is_err() {
            report.push(
                path,
                *line,
                "C-MISSING",
                format!("清单条目已失效: {path} —— 文件不存在，请从清单删除"),
            );
        }
    }

    for file in &on_disk {
        if !unique.contains_key(*file) {
            report.push(
                file,
                0,
                "C-UNLISTED",
                format!("未归类: {file} —— 请决定加入扫描清单或排除清单（排除必须写理由）"),
            );
        }
    }

    CoverageReport {
        scanned: on_disk.len(),
        scan: manifest.scan.len(),
        exclude: manifest.exclude.len(),
        deps_refs: 0,
        deps_allow: 0,
        report,
    }
}

/// 扫描磁盘并对清单做覆盖检查。
pub fn run(root: &Path, manifest_path: &Path) -> io::Result<CoverageReport> {
    let text = fs::read_to_string(manifest_path)?;
    let mut root_report = Report::default();
    let mut files = Vec::new();
    for scope in SCAN_ROOTS {
        let dir = root.join(scope);
        if !dir.is_dir() {
            root_report.push(
                scope,
                0,
                "C-ROOT",
                format!(
                    "扫描根不存在: {} —— --root 应指向 crates/（默认 crates），cwd 应为仓库根",
                    dir.display()
                ),
            );
            continue;
        }
        let mut found = Vec::new();
        collect_rs_files(&dir, &mut found)?;
        for file in found {
            files.push(relative_display(root, &file));
        }
    }
    if !root_report.ok() {
        // 扫描根都不存在时不再逐文件报「清单失效/未归类」，否则 44 条噪声盖掉真正原因。
        let (manifest, mut report) = parse_manifest(&text);
        report.violations.extend(root_report.violations);
        return Ok(CoverageReport {
            scanned: files.len(),
            scan: manifest.scan.len(),
            exclude: manifest.exclude.len(),
            deps_refs: 0,
            deps_allow: 0,
            report,
        });
    }
    let (manifest, report) = parse_manifest(&text);
    let mut coverage = check_parsed(&manifest, report, &files);
    // 依赖方向门禁与覆盖检查共用同一份清单：CI 的 coverage 步骤同时覆盖两者。
    let deps = crate::deps::check(&manifest, root, false)?;
    coverage.deps_refs = deps.refs;
    coverage.deps_allow = deps.allowed;
    coverage.report.violations.extend(deps.report.violations);
    Ok(coverage)
}

/// 解析阶段用的段标记。
#[derive(Debug, Clone, Copy)]
enum Section {
    Scan,
    Exclude,
    Allow,
}

/// 解析一条 [allow-dep] 条目（"a -> b"）；两端都必须是规范化相对路径。
fn parse_allowance(raw: &str) -> Result<(String, String), String> {
    let Some((left, right)) = raw.split_once("->") else {
        return Err(format!(
            "[allow-dep] 条目必须写成 \"RT 模块 -> 控制面模块 # 理由\": {raw}"
        ));
    };
    let rt = normalize_entry(left)
        .ok_or_else(|| format!("[allow-dep] 左端必须是 crates 下的相对路径（RT 模块）: {raw}"))?;
    let control = normalize_entry(right).ok_or_else(|| {
        format!("[allow-dep] 右端必须是 crates 下的相对路径（控制面模块）: {raw}")
    })?;
    Ok((rt, control))
}

/// 归一化一个清单条目；不是合法相对路径时返回 None。
fn normalize_entry(raw: &str) -> Option<String> {
    let mut path = raw.trim().replace(std::path::MAIN_SEPARATOR, "/");
    while let Some(rest) = path.strip_prefix("./") {
        path = rest.to_string();
    }
    let bad_part = path
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..");
    if path.is_empty() || path.starts_with('/') || path.contains(':') || bad_part {
        return None;
    }
    Some(path)
}

/// 条目是否落在某个扫描根之下。
fn in_scope(path: &str) -> bool {
    SCAN_ROOTS.iter().any(|root| {
        path.len() > root.len() && path.starts_with(root) && path.as_bytes()[root.len()] == b'/'
    })
}

/// root 下的相对路径（统一 /）。
fn relative_display(root: &Path, file: &Path) -> String {
    let rel = file.strip_prefix(root).unwrap_or(file);
    rel.to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, "/")
}
