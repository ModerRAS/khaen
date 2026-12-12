//! rt-check CLI 入口（WBS T06）。
//!
//! 退出码：0 = PASS；1 = 检查失败；2 = 用法/未知命令；3 = 子命令尚未实现（有明确 owner）。
//! 工具离线运行、无外部依赖、不参与 RT 路径。
//!
//! 已接 CI（2026-12-12，T321）：`.github/workflows/ci.yml` 的 "RT contract checks" 步骤执行
//! abi-layout / forbid / drop-audit / coverage；RT 模块清单见 `crates/rt-check/rt-modules.txt`。

use std::path::PathBuf;
use std::process::ExitCode;

use khaen_rt_check::{abi_layout, coverage, deps, drop_audit, forbid, Report, TOOL_VERSION};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("abi-layout") => run_report("abi-layout", abi_layout::run()),
        Some("forbid") => match root_arg(&args[2..]) {
            Ok(root) => match forbid::scan_path(&root) {
                Ok(report) => run_report("forbid", report),
                Err(err) => fail_io("forbid", err),
            },
            Err(code) => code,
        },
        Some("drop-audit") => {
            let mut report = drop_audit::audit_types();
            match root_arg(&args[2..]) {
                Ok(root) => match drop_audit::scan_path(&root) {
                    Ok(scanned) => report.merge(scanned),
                    Err(err) => return fail_io("drop-audit", err),
                },
                Err(code) => return code,
            }
            run_report("drop-audit", report)
        }
        Some("coverage") => match coverage_args(&args[2..]) {
            Ok((root, manifest)) => match coverage::run(&root, &manifest) {
                Ok(report) => run_coverage(report),
                Err(err) => fail_io("coverage", err),
            },
            Err(code) => code,
        },
        Some("deps") => match deps_args(&args[2..]) {
            Ok((root, manifest, strict)) => match deps::run(&root, &manifest, strict) {
                Ok(report) => run_deps(report),
                Err(err) => fail_io("deps", err),
            },
            Err(code) => code,
        },
        Some("plan-hash") => not_implemented("plan-hash", "T12/T13（plan 打包与 graph_id 规范化）"),
        Some("state-machine") => not_implemented("state-machine", "T21/T26（状态机模型测试）"),
        Some("-h") | Some("--help") => {
            print_help();
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("rt-check: unknown command: {other}");
            print_help();
            ExitCode::from(2)
        }
        None => {
            print_help();
            ExitCode::from(2)
        }
    }
}

fn root_arg(args: &[String]) -> Result<PathBuf, ExitCode> {
    let mut root: Option<PathBuf> = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--root" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    eprintln!("rt-check: --root 需要路径参数");
                    return Err(ExitCode::from(2));
                };
                root = Some(PathBuf::from(value));
            }
            other if other.starts_with("--") => {
                eprintln!("rt-check: 未知参数: {other}");
                return Err(ExitCode::from(2));
            }
            other => root = Some(PathBuf::from(other)),
        }
        index += 1;
    }
    Ok(root.unwrap_or_else(|| PathBuf::from("crates")))
}

/// coverage 参数：--root（默认 crates）、--manifest（默认 crate 自带 rt-modules.txt）。
fn coverage_args(args: &[String]) -> Result<(PathBuf, PathBuf), ExitCode> {
    let mut root: Option<PathBuf> = None;
    let mut manifest: Option<PathBuf> = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--root" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    eprintln!("rt-check: --root 需要路径参数");
                    return Err(ExitCode::from(2));
                };
                root = Some(PathBuf::from(value));
            }
            "--manifest" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    eprintln!("rt-check: --manifest 需要路径参数");
                    return Err(ExitCode::from(2));
                };
                manifest = Some(PathBuf::from(value));
            }
            other if other.starts_with("--") => {
                eprintln!("rt-check: 未知参数: {other}");
                return Err(ExitCode::from(2));
            }
            other => root = Some(PathBuf::from(other)),
        }
        index += 1;
    }
    Ok((
        root.unwrap_or_else(|| PathBuf::from("crates")),
        manifest.unwrap_or_else(coverage::default_manifest),
    ))
}

/// deps 参数：--root（默认 crates）、--manifest（默认 crate 自带）、--strict（忽略 [allow-dep] 基线）。
fn deps_args(args: &[String]) -> Result<(PathBuf, PathBuf, bool), ExitCode> {
    let mut root: Option<PathBuf> = None;
    let mut manifest: Option<PathBuf> = None;
    let mut strict = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--root" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    eprintln!("rt-check: --root 需要路径参数");
                    return Err(ExitCode::from(2));
                };
                root = Some(PathBuf::from(value));
            }
            "--manifest" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    eprintln!("rt-check: --manifest 需要路径参数");
                    return Err(ExitCode::from(2));
                };
                manifest = Some(PathBuf::from(value));
            }
            "--strict" => strict = true,
            other if other.starts_with("--") => {
                eprintln!("rt-check: 未知参数: {other}");
                return Err(ExitCode::from(2));
            }
            other => root = Some(PathBuf::from(other)),
        }
        index += 1;
    }
    Ok((
        root.unwrap_or_else(|| PathBuf::from("crates")),
        manifest.unwrap_or_else(coverage::default_manifest),
        strict,
    ))
}

fn run_report(kind: &str, report: Report) -> ExitCode {
    if report.ok() {
        println!("PASS {kind} scanned={}", report.scanned);
        ExitCode::SUCCESS
    } else {
        for violation in &report.violations {
            eprintln!(
                "FAIL {}:{} [{}] {}",
                violation.file, violation.line, violation.rule, violation.detail
            );
        }
        eprintln!(
            "FAIL {kind} scanned={} violations={}",
            report.scanned,
            report.violations.len()
        );
        ExitCode::from(1)
    }
}

/// coverage 的专用输出：违规行就是给作者的修法提示。
fn run_coverage(report: coverage::CoverageReport) -> ExitCode {
    if report.ok() {
        println!(
            "PASS coverage scanned={} scan={} exclude={} deps_refs={} deps_allow={}",
            report.scanned, report.scan, report.exclude, report.deps_refs, report.deps_allow
        );
        return ExitCode::SUCCESS;
    }
    for violation in &report.report.violations {
        eprintln!("FAIL coverage [{}] {}", violation.rule, violation.detail);
    }
    eprintln!(
        "FAIL coverage scanned={} scan={} exclude={} deps_refs={} deps_allow={} violations={}",
        report.scanned,
        report.scan,
        report.exclude,
        report.deps_refs,
        report.deps_allow,
        report.report.violations.len()
    );
    ExitCode::from(1)
}

/// deps 的专用输出：每条违规点名「哪个 RT 模块引用了哪个控制面模块」。
fn run_deps(report: deps::DepReport) -> ExitCode {
    if report.ok() {
        println!(
            "PASS deps scanned={} refs={} allow={}",
            report.scanned, report.refs, report.allowed
        );
        return ExitCode::SUCCESS;
    }
    for violation in &report.report.violations {
        eprintln!(
            "FAIL {}:{} [{}] {}",
            violation.file, violation.line, violation.rule, violation.detail
        );
    }
    eprintln!(
        "FAIL deps scanned={} refs={} allow={} violations={}",
        report.scanned,
        report.refs,
        report.allowed,
        report.report.violations.len()
    );
    ExitCode::from(1)
}

fn fail_io(kind: &str, err: std::io::Error) -> ExitCode {
    eprintln!("FAIL {kind}: io error: {err}");
    ExitCode::from(2)
}

fn not_implemented(kind: &str, owner: &str) -> ExitCode {
    eprintln!("NOT_IMPLEMENTED {kind}: T06 scaffold 只提供入口；实现 owner = {owner}");
    ExitCode::from(3)
}

fn print_help() {
    println!(
        "rt-check {} — KHAEN 离线契约检查（WBS T06 scaffold）",
        TOOL_VERSION
    );
    println!("用法:");
    println!("  rt-check abi-layout                  # core-v1 §11 ABI 布局 + §3 时限/容量向量");
    println!("  rt-check forbid [--root PATH]        # RT-MODULE 文件 F-01..F-44 子集扫描（默认 crates）");
    println!("  rt-check drop-audit [--root PATH]    # §13 无 RT 析构类型清单 + RT 模块扫描（默认 crates）");
    println!("  rt-check coverage [--root PATH] [--manifest PATH]");
    println!("                                       # host/rt-host 下每个 .rs 必须在 rt-modules.txt 里归类");
    println!(
        "                                       # 并跑依赖方向门禁（RT 模块不得引用控制面模块）"
    );
    println!("  rt-check deps [--root PATH] [--manifest PATH] [--strict]");
    println!("                                       # 依赖方向门禁单独入口；--strict 忽略 [allow-dep] 基线");
    println!("  rt-check plan-hash                   # NOT_IMPLEMENTED（owner T12/T13）");
    println!("  rt-check state-machine               # NOT_IMPLEMENTED（owner T21/T26）");
    println!("退出码: 0=PASS 1=检查失败 2=用法/IO 3=尚未实现");
}
