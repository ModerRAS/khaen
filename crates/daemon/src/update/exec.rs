//! 更新用的外部执行器：脱离 daemon 生命周期的命令、磁盘探针、tar.gz 解包（T48）。
//!
//! 为什么必须脱离生命周期：deploy/install.sh 的最后一步是 systemctl restart khaen-daemon。
//! daemon 的直接子进程与 daemon 在同一个 systemd cgroup 里，restart 时会被一起 SIGTERM；
//! 用 setsid/nohup 只脱离进程组，不脱离 cgroup，仍会被杀（假隔离）。所以真正的实现是
//! systemd-run 起一个瞬态 unit（--collect，跑完自动清理）；安装脚本因此活在 daemon 的 unit
//! 之外，能把服务重启完。测试注入假执行器只记录命令，绝不真装。
//!
//! 平台边界：只有 Linux + systemd 能提供这种隔离；其它平台 available() 如实返回原因，
//! apply/rollback 因此返回 503 E_UPDATE_UNSUPPORTED（不假装能更新）。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

/// 解包/df 这类同步外部命令的超时。
const EXTRACT_TIMEOUT: Duration = Duration::from_secs(300);
// df / systemd-run 的查询超时只在 Linux 分支用到。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const QUERY_TIMEOUT: Duration = Duration::from_secs(30);

/// 一条要脱离 daemon 生命周期执行的命令。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetachedCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    /// 脚本的 stdout/stderr 落到这个文件（安装日志，诊断用）。
    pub log_path: PathBuf,
    pub working_dir: Option<PathBuf>,
    /// systemd 瞬态 unit 名（None = 执行器自己生成）。
    pub unit: Option<String>,
}

/// 交棒成功的回执（runner 名称 + 细节，进状态文件/日志）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecReceipt {
    pub runner: String,
    pub detail: String,
}

/// 脱离生命周期的执行器（生产 [SystemRunner]；测试注入只记录命令的假实现）。
pub trait DetachedRunner: Send + Sync {
    /// 本机能不能可靠地把命令从 daemon 的 cgroup 里放出去；不能就返回人读原因。
    fn available(&self) -> Result<(), String>;

    /// 拉起命令（不等待它结束）；返回交棒回执。
    fn run(&self, command: &DetachedCommand) -> Result<ExecReceipt, String>;
}

/// systemd-run 执行器（Linux）：瞬态 unit + 日志 append。
#[derive(Debug, Clone)]
pub struct SystemRunner {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    unit_prefix: String,
}

impl Default for SystemRunner {
    fn default() -> Self {
        Self {
            unit_prefix: "khaen-update".to_string(),
        }
    }
}

impl SystemRunner {
    pub fn new(unit_prefix: impl Into<String>) -> Self {
        Self {
            unit_prefix: unit_prefix.into(),
        }
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn unit_name(&self, command: &DetachedCommand) -> String {
        match &command.unit {
            Some(unit) => sanitize_unit_name(unit),
            None => sanitize_unit_name(&format!("{}-{}", self.unit_prefix, unix_seconds())),
        }
    }
}

impl DetachedRunner for SystemRunner {
    fn available(&self) -> Result<(), String> {
        if cfg!(not(target_os = "linux")) {
            return Err(format!(
                "auto update runs deploy/install.sh under systemd-run on a Linux host; this build targets {} (start the update from the daemon on the device)",
                std::env::consts::OS
            ));
        }
        if !program_available("systemd-run") {
            return Err(
                "systemd-run is not available: an update script must run outside the daemon's systemd cgroup, otherwise restarting khaen-daemon would kill it mid-install".to_string(),
            );
        }
        Ok(())
    }

    fn run(&self, command: &DetachedCommand) -> Result<ExecReceipt, String> {
        if let Some(parent) = command.log_path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                format!(
                    "cannot create the update log directory {}: {error}",
                    parent.display()
                )
            })?;
        }
        if cfg!(not(target_os = "linux")) {
            return Err(self
                .available()
                .err()
                .unwrap_or_else(|| "auto update needs a Linux host with systemd".to_string()));
        }
        #[cfg(target_os = "linux")]
        {
            let unit = self.unit_name(command);
            let log = command.log_path.display().to_string();
            let mut args: Vec<String> = vec![
                format!("--unit={unit}"),
                "--collect".to_string(),
                "--quiet".to_string(),
                format!("--property=StandardOutput=append:{log}"),
                format!("--property=StandardError=append:{log}"),
            ];
            if let Some(working_dir) = &command.working_dir {
                args.push(format!(
                    "--property=WorkingDirectory={}",
                    working_dir.display()
                ));
            }
            args.push("--".to_string());
            args.push(command.program.display().to_string());
            args.extend(command.args.iter().cloned());
            let mut systemd_run = Command::new("systemd-run");
            systemd_run.args(&args);
            let output = run_capture(systemd_run, QUERY_TIMEOUT)?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                let status = match output.status.code() {
                    Some(code) => format!("exit status {code}"),
                    None => "killed by a signal".to_string(),
                };
                return Err(format!(
                    "systemd-run --unit={unit} failed: {}",
                    if stderr.is_empty() { status } else { stderr }
                ));
            }
            return Ok(ExecReceipt {
                runner: "systemd-run".to_string(),
                detail: format!("unit {unit}, log {log}"),
            });
        }
        #[allow(unreachable_code)]
        Err("auto update needs a Linux host with systemd".to_string())
    }
}

/// systemd unit 名只允许 [A-Za-z0-9:_.-]，并且要短（< 255）；非法字符换 '-'。
pub fn sanitize_unit_name(raw: &str) -> String {
    let mut sanitized: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, ':' | '_' | '.' | '-') {
                ch
            } else {
                '-'
            }
        })
        .collect();
    if sanitized.is_empty() {
        sanitized.push_str("khaen-update");
    }
    sanitized.truncate(200);
    sanitized
}

fn unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn program_available(program: &str) -> bool {
    Command::new(program)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

/// 跑一个同步命令并捕获输出；超时/启动失败给真实原因。
pub fn run_capture(mut command: Command, timeout: Duration) -> Result<Output, String> {
    let program = command.get_program().to_string_lossy().into_owned();
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("cannot start {program}: {error}"))?;
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(child.wait_with_output());
    });
    match receiver.recv_timeout(timeout) {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(error)) => Err(format!("cannot wait for {program}: {error}")),
        Err(_) => Err(format!(
            "{program} did not finish within {} ms (the process may still be running)",
            timeout.as_millis()
        )),
    }
}

/// 磁盘可用空间探针（生产 df；测试注入假实现）。
pub trait DiskSpace: Send + Sync {
    fn available_bytes(&self, path: &Path) -> Result<u64, String>;
}

/// 系统磁盘探针：Linux 上解析 df -P -k 的 Available 列。
#[derive(Debug, Clone, Default)]
pub struct SystemDisk;

impl DiskSpace for SystemDisk {
    fn available_bytes(&self, path: &Path) -> Result<u64, String> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = path;
            Err("df is only available on Linux hosts".to_string())
        }
        #[cfg(target_os = "linux")]
        {
            let probe = existing_ancestor(path);
            let mut df = Command::new("df");
            df.arg("-P").arg("-k").arg(&probe);
            let output = run_capture(df, QUERY_TIMEOUT)?;
            if !output.status.success() {
                return Err(format!(
                    "df failed for {}: {}",
                    probe.display(),
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
            let text = String::from_utf8_lossy(&output.stdout);
            let line = text
                .lines()
                .filter(|line| !line.trim().is_empty())
                .next_back()
                .ok_or_else(|| "df printed no output".to_string())?;
            let available_kb = line
                .split_whitespace()
                .nth(3)
                .ok_or_else(|| format!("unexpected df output: {line:?}"))?
                .parse::<u64>()
                .map_err(|error| format!("unexpected df available column {line:?}: {error}"))?;
            Ok(available_kb.saturating_mul(1024))
        }
    }
}

/// 取一个存在的祖先目录（df 不接受还不存在的路径）。
pub fn existing_ancestor(path: &Path) -> PathBuf {
    let mut current = path.to_path_buf();
    loop {
        if current.exists() {
            return current;
        }
        if !current.pop() {
            return PathBuf::from(".");
        }
    }
}

/// 解包 tar.gz 到 destination，返回包内唯一顶层目录（发布件 layout 的 <stage>/）。
pub fn extract_archive(archive: &Path, destination: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(destination).map_err(|error| {
        format!(
            "cannot create the extraction directory {}: {error}",
            destination.display()
        )
    })?;
    let mut tar = Command::new("tar");
    tar.arg("-xzf").arg(archive).arg("-C").arg(destination);
    let output = run_capture(tar, EXTRACT_TIMEOUT)?;
    if !output.status.success() {
        return Err(format!(
            "tar -xzf {} failed: {}",
            archive.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let mut directories: Vec<PathBuf> = Vec::new();
    let entries = std::fs::read_dir(destination)
        .map_err(|error| format!("cannot list {}: {error}", destination.display()))?;
    for entry in entries {
        let entry =
            entry.map_err(|error| format!("cannot list {}: {error}", destination.display()))?;
        let path = entry.path();
        if path.is_dir() {
            directories.push(path);
        }
    }
    match directories.len() {
        1 => Ok(directories.remove(0)),
        0 => Err(format!(
            "{} unpacked no top-level directory (not a khaen release archive?)",
            archive.display()
        )),
        count => Err(format!(
            "{} unpacked {count} top-level directories; expected exactly one",
            archive.display()
        )),
    }
}

/// 文件 sha256（十六进制小写）；读失败给真实原因（不返回空串）。
pub fn sha256_file_hex(path: &Path) -> Result<String, String> {
    let bytes =
        std::fs::read(path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    Ok(khaen_core::sha256::sha256_hex(&bytes))
}

/// 写一行日志到 stderr（安装阶段的进度同时进状态文件与进程日志）。
pub fn note(message: &str) {
    let mut stderr = std::io::stderr();
    let _ = writeln!(stderr, "khaen-daemon update: {message}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_names_are_sanitized_and_bounded() {
        assert_eq!(sanitize_unit_name("khaen-update-1"), "khaen-update-1");
        assert_eq!(sanitize_unit_name("a b/c"), "a-b-c");
        assert_eq!(sanitize_unit_name(""), "khaen-update");
        assert_eq!(sanitize_unit_name(&"x".repeat(500)).len(), 200);
    }

    #[test]
    fn existing_ancestor_walks_up_to_a_real_directory() {
        let dir =
            std::env::temp_dir().join(format!("khaen-update-ancestor-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let nested = dir.join("a").join("b");
        assert_eq!(existing_ancestor(&nested), dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sha256_file_hex_matches_the_known_vector() {
        let dir = std::env::temp_dir().join(format!("khaen-update-sha-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let file = dir.join("abc.txt");
        std::fs::write(&file, b"abc").expect("write");
        assert_eq!(
            sha256_file_hex(&file).expect("digest"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
