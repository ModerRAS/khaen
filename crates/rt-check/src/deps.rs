//! deps：依赖方向门禁 —— [scan] 的 RT 模块不得引用 [exclude] 的控制面模块（D-037 / T21）。
//!
//! 为什么需要：coverage 只回答"每个文件归到哪一类"，回答不了"RT 模块有没有把控制面拽进
//! 音频线程"。rt-host 收口成"纯实时 I/O 盒"之后，ABI/RT 契约的下游不得依赖控制面状态机
//! （校准编排、热重配协议、设备所有权注册表、准入预算……）；否则一次"顺手 import"就把
//! 控制线程的代码路径接到块线程上，而 forbid/drop-audit 只扫文件头写了 RT-MODULE 的模块，
//! 看不见这种方向错误。
//!
//! 规则（扫 use 路径，静态、离线）：
//! - 对 rt-modules.txt 的每个 [scan] 文件，解析 use 树的叶子路径；
//! - 把 crate:: / self:: / super:: / khaen_host:: / khaen_rt_host:: 解析成模块路径，并取
//!   "最深一个真实存在的模块文件"作为依赖目标（use super::command::X 的依赖是
//!   control/command.rs，不是它的父模块 control/mod.rs）；
//! - 目标文件在 [exclude] 且不是记录在 [allow-dep] 的基线耦合 → FAIL（C-DEP）。
//!
//! [allow-dep] 是**已评审的基线**而不是免检区：每行必须写理由；条目指向的引用一旦消失
//! （C-DEP-STALE）或两端分类不匹配（C-DEP-SCOPE）同样 FAIL，豁免不得腐烂。
//! --strict 忽略基线（后续把耦合消掉之后用来收紧门禁）。
//!
//! 已知边界（如实）：
//! - 只扫 use 路径；crate::foo::Bar 这种行内全限定路径、宏展开、泛型实参产生的依赖都不在
//!   静态扫描范围内（任务口径：扫 use 路径即可）；
//! - 不对 #[cfg(test)] 模块做特殊处理：测试里的引用同样算耦合（基线里逐条写明理由）。

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::Path;

use crate::coverage::{DepAllowance, Manifest};
use crate::Report;

/// RT 模块引用控制面模块（未被 [allow-dep] 基线覆盖）。
pub const RULE_DEP: &str = "C-DEP";
/// [allow-dep] 条目已不再被引用（豁免腐烂）。
pub const RULE_STALE: &str = "C-DEP-STALE";
/// [allow-dep] 两端分类不匹配（左必须是 [scan]，右必须是 [exclude]）。
pub const RULE_SCOPE: &str = "C-DEP-SCOPE";

/// 依赖方向检查结果。
#[derive(Debug, Default, Clone)]
pub struct DepReport {
    /// 扫描的 [scan] 文件数。
    pub scanned: usize,
    /// 扫到的 RT -> 控制面引用条数（含被基线豁免的）。
    pub refs: usize,
    /// 被 [allow-dep] 基线覆盖的条数。
    pub allowed: usize,
    /// 违规（空 = PASS）。
    pub report: Report,
}

impl DepReport {
    /// 是否 PASS（无违规）。
    pub fn ok(&self) -> bool {
        self.report.ok()
    }
}

/// 一条命中的引用（保留行号与原始 use 文本用于报错）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepHit {
    /// 引用方行号（1-based）。
    pub line: usize,
    /// 被引用的控制面模块文件（相对 --root，/ 分隔）。
    pub control: String,
    /// 原始 use 语句（单行化，过长截断）。
    pub use_text: String,
}

/// 模块索引：模块路径 -> 清单里的文件路径 + 是否属于 [exclude]。
#[derive(Debug, Default, Clone)]
pub struct ModuleIndex {
    map: BTreeMap<String, (String, bool)>,
}

impl ModuleIndex {
    /// 由清单构造索引（[scan] 与 [exclude] 一起，[exclude] 覆盖同名键）。
    pub fn from_manifest(manifest: &Manifest) -> Self {
        let mut map = BTreeMap::new();
        for entry in &manifest.scan {
            if let Some(key) = module_key(&entry.path) {
                map.insert(key, (entry.path.clone(), false));
            }
        }
        for entry in &manifest.exclude {
            if let Some(key) = module_key(&entry.path) {
                map.insert(key, (entry.path.clone(), true));
            }
        }
        Self { map }
    }

    /// 最深一个真实存在的模块文件（先深后浅）。
    fn deepest(&self, scope: &str, segs: &[String]) -> Option<&(String, bool)> {
        for take in (1..=segs.len()).rev() {
            let key = module_key_from_parts(scope, &segs[..take]);
            if let Some(target) = self.map.get(&key) {
                return Some(target);
            }
        }
        None
    }
}

/// 文件路径 -> 模块键（"host/src/graph/mod.rs" -> "host/graph"，"host/src/lib.rs" -> "host/"）。
fn module_key(file: &str) -> Option<String> {
    let (scope, segs) = split_module_path(file)?;
    Some(module_key_from_parts(&scope, &segs))
}

fn module_key_from_parts(scope: &str, segs: &[String]) -> String {
    let mut key = String::with_capacity(scope.len() + 8);
    key.push_str(scope);
    key.push('/');
    key.push_str(&segs.join("/"));
    key
}

/// 拆出 crate 作用域与模块段（路径必须落在 <crate>/src/ 下）。
pub fn split_module_path(file: &str) -> Option<(String, Vec<String>)> {
    let (scope, rest) = file.split_once("/src/")?;
    let rest = rest.strip_suffix(".rs")?;
    let mut segs: Vec<String> = rest.split('/').map(str::to_string).collect();
    if segs.last().map(String::as_str) == Some("mod") {
        segs.pop();
    }
    if segs.len() == 1 && matches!(segs[0].as_str(), "lib" | "main") {
        segs.clear();
    }
    Some((scope.to_string(), segs))
}

/// 解析一条 use 路径 -> (crate 作用域, 模块段全路径)；非本 crate 的根（std/外部依赖）返回 None。
fn resolve_use(path: &str, scope: &str, file_mods: &[String]) -> Option<(String, Vec<String>)> {
    let parts: Vec<&str> = path.split("::").filter(|part| !part.is_empty()).collect();
    let head = *parts.first()?;
    let mut segs: Vec<String> = Vec::new();
    let resolved_scope: String = match head {
        "crate" => scope.to_string(),
        "self" => {
            segs.extend(file_mods.iter().cloned());
            scope.to_string()
        }
        "super" => {
            let levels = parts.iter().take_while(|part| **part == "super").count();
            if levels > file_mods.len() {
                return None;
            }
            segs.extend(file_mods[..file_mods.len() - levels].iter().cloned());
            scope.to_string()
        }
        "khaen_host" => "host".to_string(),
        "khaen_rt_host" => "rt-host".to_string(),
        _ => return None,
    };
    let start = match head {
        "super" => parts.iter().take_while(|part| **part == "super").count(),
        _ => 1,
    };
    for part in parts.iter().skip(start) {
        if *part == "*" || *part == "self" {
            continue;
        }
        segs.push((*part).to_string());
    }
    Some((resolved_scope, segs))
}

/// 把一条 use 树展开成叶子路径（a::{b, c::{d, e}} -> a::b / a::c::d / a::c::e）。
pub fn expand_use_tree(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    expand_into(Vec::new(), body, &mut out);
    out
}

fn expand_into(prefix: Vec<String>, body: &str, out: &mut Vec<String>) {
    for part in split_top_level(body) {
        let part = part.trim().trim_end_matches(',').trim();
        if part.is_empty() {
            continue;
        }
        match find_group(part) {
            Some((open, close)) => {
                let head = part[..open].trim().trim_end_matches("::").trim();
                let mut next = prefix.clone();
                next.extend(
                    head.split("::")
                        .filter(|seg| !seg.trim().is_empty())
                        .map(|seg| seg.trim().to_string()),
                );
                expand_into(next, &part[open + 1..close], out);
            }
            None => {
                let mut path = prefix.clone();
                path.extend(
                    part.split("::")
                        .filter(|seg| !seg.trim().is_empty())
                        .map(|seg| seg.trim().to_string()),
                );
                out.push(path.join("::"));
            }
        }
    }
}

/// 顶层逗号切分（忽略花括号内的逗号）。
fn split_top_level(body: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (index, ch) in body.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                out.push(&body[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    if start < body.len() {
        out.push(&body[start..]);
    }
    out
}

/// 找到第一组花括号的 (开括号位置, 匹配的闭括号位置)。
fn find_group(part: &str) -> Option<(usize, usize)> {
    let open = part.find('{')?;
    let mut depth = 0usize;
    for (offset, ch) in part[open..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some((open, open + offset));
                }
            }
            _ => {}
        }
    }
    None
}

/// 提取文件里的 use 语句（支持跨行；返回 (起始行号, 去掉分号的正文)）。
pub fn use_statements(text: &str) -> Vec<(usize, String)> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    let mut index = 0usize;
    while index < lines.len() {
        let trimmed = lines[index].trim();
        if let Some(body) = strip_use_prefix(trimmed) {
            let start = index;
            let mut collected = body.to_string();
            while !collected.contains(';') && index + 1 < lines.len() {
                index += 1;
                collected.push(' ');
                collected.push_str(lines[index].trim());
            }
            if let Some(end) = collected.find(';') {
                collected.truncate(end);
            }
            out.push((start + 1, collected));
        }
        index += 1;
    }
    out
}

/// 去掉 pub / pub(crate) 等可见性前缀，返回 use 之后的正文。
fn strip_use_prefix(line: &str) -> Option<&str> {
    if line.starts_with("//") {
        return None;
    }
    let mut rest = line;
    if let Some(after) = rest.strip_prefix("pub") {
        rest = after.trim_start();
        if rest.starts_with('(') {
            let close = rest.find(')')?;
            rest = rest[close + 1..].trim_start();
        }
    }
    rest.strip_prefix("use ")
}

/// 每一行开始处"内联模块"（mod tests { ... }）的嵌套层数。
///
/// 为什么需要：use super::*; 写在 #[cfg(test)] mod tests { } 里时指向**这个文件所属的模块**，
/// 不是父目录的 mod.rs；不把它们算进来，测试模块里的 super 会被误判成依赖控制面父模块。
/// 内联模块的名字对"解析到哪个文件"没有意义（它们没有独立文件），只需要层数。
fn inline_module_depths(text: &str) -> Vec<usize> {
    let mut depths = Vec::new();
    let mut depth = 0usize;
    let mut stack: Vec<usize> = Vec::new();
    let mut pending_mod = false;
    for line in text.lines() {
        depths.push(stack.len());
        let mut word = String::new();
        for ch in strip_noise(line).chars() {
            if ch.is_alphanumeric() || ch == '_' {
                word.push(ch);
                continue;
            }
            if !word.is_empty() {
                // mod NAME { ... }：见到 mod 就等下一个 '{' 开块。
                if word == "mod" {
                    pending_mod = true;
                }
                word.clear();
            }
            match ch {
                '{' => {
                    if pending_mod {
                        stack.push(depth);
                        pending_mod = false;
                    }
                    depth += 1;
                }
                '}' => {
                    depth = depth.saturating_sub(1);
                    if stack.last().is_some_and(|opened| depth <= *opened) {
                        stack.pop();
                    }
                    pending_mod = false;
                }
                ';' => pending_mod = false,
                _ => {}
            }
        }
        if !word.is_empty() && word == "mod" {
            pending_mod = true;
        }
    }
    depths
}

/// 去掉行注释（只保留代码骨架，用于花括号/关键字计数）。
fn strip_noise(line: &str) -> &str {
    let trimmed = line.trim_start();
    if trimmed.starts_with("//") {
        return "";
    }
    match line.find("//") {
        Some(position) => &line[..position],
        None => line,
    }
}

/// 扫描一个 RT 模块的文本，返回它引用的控制面模块。
pub fn scan_text(rt_file: &str, text: &str, index: &ModuleIndex) -> Vec<DepHit> {
    let Some((scope, file_mods)) = split_module_path(rt_file) else {
        return Vec::new();
    };
    let inline_depths = inline_module_depths(text);
    let mut hits: Vec<DepHit> = Vec::new();
    for (line, body) in use_statements(text) {
        // 所在内联模块的层数：super 先把这些层弹掉，再回到文件所属模块。
        let mut mods = file_mods.clone();
        let nested = inline_depths
            .get(line.saturating_sub(1))
            .copied()
            .unwrap_or(0);
        mods.extend(std::iter::repeat_n(String::new(), nested));
        for leaf in expand_use_tree(&body) {
            let Some((target_scope, segs)) = resolve_use(&leaf, &scope, &mods) else {
                continue;
            };
            let Some((control, excluded)) = index.deepest(&target_scope, &segs) else {
                continue;
            };
            if !*excluded {
                continue;
            }
            // 同一条 use 里的多个名字指向同一个控制面模块时只记一条（报错一行一个目标）。
            if hits
                .iter()
                .any(|hit| hit.line == line && hit.control == *control)
            {
                continue;
            }
            hits.push(DepHit {
                line,
                control: control.clone(),
                use_text: shorten(&format!("use {body};")),
            });
        }
    }
    hits
}

fn shorten(text: &str) -> String {
    const LIMIT: usize = 140;
    if text.chars().count() <= LIMIT {
        return text.to_string();
    }
    let mut out: String = text.chars().take(LIMIT).collect();
    out.push('…');
    out
}

/// 基线键（RT 文件 -> 控制面文件）。
fn allow_key(rt: &str, control: &str) -> String {
    format!("{rt} -> {control}")
}

/// 依赖方向检查：读 [scan] 文件、解析 use 树、对照 [exclude] 与 [allow-dep]。
///
/// strict = true 时忽略 [allow-dep] 基线（所有既有耦合都算违规）。
pub fn check(manifest: &Manifest, root: &Path, strict: bool) -> io::Result<DepReport> {
    let index = ModuleIndex::from_manifest(manifest);
    let mut report = Report::default();
    let mut allowed = 0usize;
    let mut refs = 0usize;
    let mut used_allows: BTreeSet<String> = BTreeSet::new();

    // 基线两端必须是 RT 模块与控制面模块，否则清单本身就是错的。
    let scan_paths: BTreeSet<&str> = manifest
        .scan
        .iter()
        .map(|entry| entry.path.as_str())
        .collect();
    let exclude_paths: BTreeSet<&str> = manifest
        .exclude
        .iter()
        .map(|entry| entry.path.as_str())
        .collect();
    let mut allow_keys: BTreeMap<String, &DepAllowance> = BTreeMap::new();
    // 分类不对的豁免已经报了 C-DEP-SCOPE，不再重复报「失效」。
    let mut invalid_allows: BTreeSet<String> = BTreeSet::new();
    for allowance in &manifest.allow {
        let key = allow_key(&allowance.rt, &allowance.control);
        if !scan_paths.contains(allowance.rt.as_str()) {
            report.push(
                "rt-modules.txt",
                allowance.line,
                RULE_SCOPE,
                format!(
                    "[allow-dep] 左端必须是 [scan] 里的 RT 模块: {} —— 实际不在 [scan] 清单里",
                    allowance.rt
                ),
            );
            invalid_allows.insert(key.clone());
        }
        if !exclude_paths.contains(allowance.control.as_str()) {
            report.push(
                "rt-modules.txt",
                allowance.line,
                RULE_SCOPE,
                format!(
                    "[allow-dep] 右端必须是 [exclude] 里的控制面模块: {} —— 实际不在 [exclude] 清单里",
                    allowance.control
                ),
            );
            invalid_allows.insert(key.clone());
        }
        allow_keys.insert(key, allowance);
    }

    let mut scanned = 0usize;
    for entry in &manifest.scan {
        let path = root.join(entry.path.replace('/', std::path::MAIN_SEPARATOR_STR));
        let Ok(text) = fs::read_to_string(&path) else {
            continue; // 文件缺失由 coverage 的 C-MISSING 报，这里不重复
        };
        scanned += 1;
        for hit in scan_text(&entry.path, &text, &index) {
            refs += 1;
            let key = allow_key(&entry.path, &hit.control);
            if allow_keys.contains_key(&key) && !strict {
                allowed += 1;
                used_allows.insert(key);
            } else {
                let hint = if strict {
                    "（--strict 忽略 [allow-dep] 基线）".to_string()
                } else {
                    "；若确属块边界契约（评审通过），在 rt-modules.txt 的 [allow-dep] 写明理由"
                        .to_string()
                };
                report.push(
                    &entry.path,
                    hit.line,
                    RULE_DEP,
                    format!(
                        "RT 模块 {} 引用了控制面模块 [exclude] {}: {}{}",
                        entry.path, hit.control, hit.use_text, hint
                    ),
                );
            }
        }
    }

    if !strict {
        // 豁免不得腐烂：没人再引用的基线条目必须删掉。
        for (key, allowance) in &allow_keys {
            if !used_allows.contains(key) && !invalid_allows.contains(key) {
                report.push(
                    "rt-modules.txt",
                    allowance.line,
                    RULE_STALE,
                    format!("[allow-dep] 已失效: {key} —— 该引用已不存在，请删除这条豁免"),
                );
            }
        }
    }

    Ok(DepReport {
        scanned,
        refs,
        allowed,
        report,
    })
}

/// CLI 入口：读清单文件并跑依赖方向检查（清单语法错误一并上报）。
pub fn run(root: &Path, manifest_path: &Path, strict: bool) -> io::Result<DepReport> {
    let text = fs::read_to_string(manifest_path)?;
    let (manifest, parse_report) = crate::coverage::parse_manifest(&text);
    let mut report = check(&manifest, root, strict)?;
    let mut violations = parse_report.violations;
    violations.append(&mut report.report.violations);
    report.report.violations = violations;
    Ok(report)
}
