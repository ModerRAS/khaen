//! `khaen doctor`：环境自检。
//!
//! 只读：不写设备、不发声、不改配置。每条检查都基于当场能观测到的事实，给
//! `ok` / `warn` / `fail` + 人读原因；有 `fail` 就以非 0 退出（`warn` 不影响退出码）。

use serde_json::{json, Value};

use crate::args::DEV_TOOLS;
use crate::commands;
use crate::rt;
use crate::{EXIT_FAILURE, EXIT_OK};

/// 检查结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// 正常。
    Ok,
    /// 可疑但不影响使用（例如发布件里混进了开发期工具）。
    Warn,
    /// 不可用；`doctor` 因此返回非 0。
    Fail,
}

impl Level {
    /// 稳定字符串（`--json` 与文本输出共用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Ok => "ok",
            Level::Warn => "warn",
            Level::Fail => "fail",
        }
    }
}

/// 一条检查结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    /// 检查项名字（稳定，便于脚本 grep）。
    pub name: &'static str,
    /// 结论。
    pub level: Level,
    /// 人读原因 / 事实。
    pub detail: String,
}

impl Check {
    fn new(name: &'static str, level: Level, detail: impl Into<String>) -> Self {
        Self {
            name,
            level,
            detail: detail.into(),
        }
    }
}

/// 发布件里允许出现的可执行文件（用户 2026-12-13 裁决：只有三个）。
pub const RELEASE_BINARIES: &[&str] = &["khaen", "khaen-daemon", "khaen-rt-host"];

/// `khaen doctor [--json]`。
pub fn run(json: bool) -> i32 {
    let checks = collect();
    let failed = checks.iter().any(|check| check.level == Level::Fail);

    if json {
        let document: Vec<Value> = checks
            .iter()
            .map(|check| {
                json!({
                    "name": check.name,
                    "level": check.level.as_str(),
                    "detail": check.detail,
                })
            })
            .collect();
        let document = Value::Array(document);
        println!(
            "{}",
            serde_json::to_string_pretty(&document).unwrap_or_else(|_| document.to_string())
        );
    } else {
        println!("khaen doctor —— 只读自检（不写设备、不发声）");
        for check in &checks {
            println!(
                "  [{}] {}：{}",
                check.level.as_str(),
                check.name,
                check.detail
            );
        }
        println!();
        if failed {
            println!("结论：有失败项（退出码 1）");
        } else {
            println!("结论：没有失败项");
        }
    }

    if failed {
        EXIT_FAILURE
    } else {
        EXIT_OK
    }
}

/// 跑全部检查（顺序固定，输出可 diff）。
pub fn collect() -> Vec<Check> {
    vec![
        platform_check(),
        socket_check(),
        daemon_check(),
        env_check(),
        release_layout_check(),
    ]
}

fn platform_check() -> Check {
    if cfg!(unix) {
        Check::new(
            "platform",
            Level::Ok,
            format!(
                "{}：可用 Unix domain socket（rt-host 控制通道）",
                std::env::consts::OS
            ),
        )
    } else {
        Check::new(
            "platform",
            Level::Fail,
            format!(
                "{} 构建：rt-host 控制通道是 Unix domain socket，本构建连不上；请在设备/目标主机（linux）上运行",
                std::env::consts::OS
            ),
        )
    }
}

fn socket_check() -> Check {
    let path = rt::socket_path();
    match rt::call(&rt::status_request()) {
        Ok(reply) => Check::new(
            "rt-host-socket",
            Level::Ok,
            format!(
                "{} 应答 status（runtime_state={}）",
                path.display(),
                reply
                    .get("runtime_state")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
            ),
        ),
        Err(error) => Check::new(
            "rt-host-socket",
            Level::Fail,
            format!("{}：{error}", path.display()),
        ),
    }
}

fn daemon_check() -> Check {
    match commands::healthz() {
        Ok(reply) => Check::new(
            "daemon-healthz",
            Level::Ok,
            format!(
                "{} 应答 /healthz（version={}）",
                commands::daemon_url(),
                reply
                    .get("version")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
            ),
        ),
        Err(reason) => Check::new(
            "daemon-healthz",
            Level::Fail,
            format!("{}：{reason}", commands::daemon_url()),
        ),
    }
}

/// 部署里 rt-host 读 `KHAEN_CONTROL_SOCKET`、daemon 读 `KHAEN_RT_SOCKET`；两者不一致就是配错了。
fn env_check() -> Check {
    let rt_host = std::env::var(rt::SOCKET_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty());
    let daemon = std::env::var(rt::DAEMON_SOCKET_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty());
    match (rt_host, daemon) {
        (Some(rt_host), Some(daemon)) if rt_host.trim() != daemon.trim() => Check::new(
            "env",
            Level::Warn,
            format!(
                "{}={} 与 {}={} 不一致（rt-host 听前者、daemon 连后者）",
                rt::SOCKET_ENV,
                rt_host.trim(),
                rt::DAEMON_SOCKET_ENV,
                daemon.trim()
            ),
        ),
        _ => Check::new(
            "env",
            Level::Ok,
            format!(
                "控制 socket 取 {}（{} 优先）",
                rt::socket_path().display(),
                rt::SOCKET_ENV
            ),
        ),
    }
}

/// 发布件布局：同目录只允许三个可执行；混进开发期工具就 warn（不是 fail：开发机构建本来就混着）。
fn release_layout_check() -> Check {
    let Ok(exe) = std::env::current_exe() else {
        return Check::new(
            "release-layout",
            Level::Warn,
            "取不到自身可执行路径，跳过发布件布局检查",
        );
    };
    let Some(dir) = exe.parent() else {
        return Check::new(
            "release-layout",
            Level::Warn,
            "自身可执行路径没有父目录，跳过发布件布局检查",
        );
    };
    let dev_names: Vec<&str> = DEV_TOOLS.iter().map(|tool| tool.original).collect();
    let mut found: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if dev_names.iter().any(|dev| *dev == name) {
                found.push(name);
            }
        }
    }
    found.sort();
    if found.is_empty() {
        Check::new(
            "release-layout",
            Level::Ok,
            format!(
                "{} 里没有开发期工具（发布件只允许 {}）",
                dir.display(),
                RELEASE_BINARIES.join(" / ")
            ),
        )
    } else {
        Check::new(
            "release-layout",
            Level::Warn,
            format!(
                "{} 里混进了开发期工具：{}（发布件只允许 {}）",
                dir.display(),
                found.join(", "),
                RELEASE_BINARIES.join(" / ")
            ),
        )
    }
}
