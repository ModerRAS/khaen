//! rt-host 控制通道客户端：**一行 JSON 请求 / 一行 JSON 响应**。
//!
//! 协议出处（本模块不另立契约，只照抄）：
//! - 传输：`crates/rt-host/src/control/transport.rs`（`serve_connection`：逐行读、逐行回）；
//! - op 与错误形状：`crates/host/src/control/mod.rs`（`{"ok":true,…}` / `{"ok":false,"error":…}`）。
//!
//! 本模块只做编码/解码与一次往返，**不解释业务字段**（解释在 commands/dev 里）。
//! 平台边界：rt-host 的控制面是 Unix domain socket，只有 unix 构建能连；其它平台返回
//! [`RtError::Unsupported`]，不假装成功。

use std::path::PathBuf;

use serde_json::{json, Value};

/// rt-host 控制 socket 的标准路径（与 rt-host 的 `DEFAULT_CONTROL_SOCKET` 一致）。
pub const DEFAULT_SOCKET: &str = "/run/khaen/rt-host.sock";
/// rt-host 侧的环境变量名。
pub const SOCKET_ENV: &str = "KHAEN_CONTROL_SOCKET";
/// daemon 侧的环境变量名（`crates/daemon/src/host_link/mod.rs` 的 `SOCKET_ENV`）。
///
/// 两个名字指同一条 socket：部署里 daemon 与 rt-host 用各自的变量，CLI 两个都认，
/// 先看 rt-host 的那个（它是 socket 的拥有者）。
pub const DAEMON_SOCKET_ENV: &str = "KHAEN_RT_SOCKET";
/// 一次往返的读超时（毫秒）。比 daemon 默认的 10 s 短：CLI 是交互式命令，不该挂住。
pub const RESPONSE_TIMEOUT_MS: u64 = 5_000;
/// 单行响应的上限（字节）。超了就报协议错误，不无限读。
pub const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// rt-host 控制通道的错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RtError {
    /// 本构建没有 Unix domain socket 客户端。
    Unsupported { platform: &'static str },
    /// 连不上：socket 不存在、权限不够，或 rt-host 没在跑。
    Unavailable { path: String, reason: String },
    /// 连上了但读写失败（超时、被对端关掉）。
    Io { path: String, reason: String },
    /// 对端回的不是协议要求的一行 JSON。
    Protocol { reason: String },
    /// 对端明确拒绝（`ok:false`）。
    Rejected { code: String, message: String },
}

impl std::fmt::Display for RtError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RtError::Unsupported { platform } => write!(
                f,
                "当前平台（{platform}）没有 Unix domain socket 客户端：rt-host 控制通道只在 unix 构建里可用"
            ),
            RtError::Unavailable { path, reason } => write!(
                f,
                "连不上 rt-host 控制 socket {path}：{reason}（rt-host 没在跑，或 KHAEN_CONTROL_SOCKET / KHAEN_RT_SOCKET 与部署不一致）"
            ),
            RtError::Io { path, reason } => write!(f, "控制通道读写失败 {path}：{reason}"),
            RtError::Protocol { reason } => write!(f, "控制通道协议不符：{reason}"),
            RtError::Rejected { code, message } => {
                write!(f, "rt-host 拒绝（{code}）：{message}")
            }
        }
    }
}

impl std::error::Error for RtError {}

fn protocol(reason: impl Into<String>) -> RtError {
    RtError::Protocol {
        reason: reason.into(),
    }
}

/// socket 路径：`KHAEN_CONTROL_SOCKET` > `KHAEN_RT_SOCKET` > [`DEFAULT_SOCKET`]。
pub fn socket_path() -> PathBuf {
    for name in [SOCKET_ENV, DAEMON_SOCKET_ENV] {
        if let Ok(value) = std::env::var(name) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
    }
    PathBuf::from(DEFAULT_SOCKET)
}

/// 只读状态请求（`op:status`）。
pub fn status_request() -> String {
    encode(&json!({ "op": "status" }))
}

/// 软件总音量请求（D-030 的 `master_volume` op，范围 [-60, 0] dB 由 rt-host 校验）。
pub fn master_volume_request(db: f64) -> String {
    encode(&json!({ "op": "master_volume", "db": db }))
}

/// 静音开关请求（`program_mute`，复用既有 `mute` op）。
pub fn mute_request(muted: bool) -> String {
    encode(&json!({ "op": "mute", "mute": muted }))
}

/// JSON 值 → 一行请求（紧凑输出，字符串里的换行会被转义，所以天然单行）。
fn encode(value: &Value) -> String {
    value.to_string()
}

/// 解一行响应：`ok:true` 返回整个对象，`ok:false` 变成 [`RtError::Rejected`]。
pub fn parse_reply(line: &str) -> Result<Value, RtError> {
    let text = line.trim();
    if text.is_empty() {
        return Err(protocol("rt-host 回了空行"));
    }
    let value: Value =
        serde_json::from_str(text).map_err(|error| protocol(format!("响应不是 JSON：{error}")))?;
    match value.get("ok") {
        Some(Value::Bool(true)) => Ok(value),
        Some(Value::Bool(false)) => {
            let code = value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown_error")
                .to_string();
            let message = value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            Err(RtError::Rejected { code, message })
        }
        _ => Err(protocol(
            "响应缺少 ok 布尔字段（协议要求 ok:true / ok:false）",
        )),
    }
}

/// 一次往返：发一行请求，读一行响应。
#[cfg(unix)]
pub fn call(request: &str) -> Result<Value, RtError> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    validate_request(request)?;
    let path = socket_path();
    let display = path.display().to_string();
    let stream = UnixStream::connect(&path).map_err(|error| RtError::Unavailable {
        path: display.clone(),
        reason: error.to_string(),
    })?;
    let timeout = Some(Duration::from_millis(RESPONSE_TIMEOUT_MS));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);

    let mut writer = stream.try_clone().map_err(|error| RtError::Io {
        path: display.clone(),
        reason: error.to_string(),
    })?;
    let mut payload = String::with_capacity(request.len() + 1);
    payload.push_str(request);
    payload.push('\n');
    writer
        .write_all(payload.as_bytes())
        .and_then(|()| writer.flush())
        .map_err(|error| RtError::Io {
            path: display.clone(),
            reason: error.to_string(),
        })?;

    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    let read = reader
        .read_until(b'\n', &mut line)
        .map_err(|error| RtError::Io {
            path: display.clone(),
            reason: error.to_string(),
        })?;
    if read == 0 {
        return Err(protocol("rt-host 在回响应前关闭了连接"));
    }
    if line.len() > MAX_RESPONSE_BYTES {
        return Err(protocol(format!(
            "响应超过 {MAX_RESPONSE_BYTES} 字节上限，拒收"
        )));
    }
    let text = String::from_utf8_lossy(&line).into_owned();
    parse_reply(&text)
}

/// 非 unix 构建：控制面不可用，如实报平台限制。
#[cfg(not(unix))]
pub fn call(_request: &str) -> Result<Value, RtError> {
    Err(RtError::Unsupported {
        platform: std::env::consts::OS,
    })
}

/// 请求必须是一行（协议按行分帧）；换行会被对端当成两个请求。
#[cfg(unix)]
fn validate_request(request: &str) -> Result<(), RtError> {
    if request.contains('\n') || request.contains('\r') {
        return Err(protocol("请求里不能有换行（协议是一行一个 JSON）"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 请求必须恰好是一行 JSON（协议按行分帧），且 op 名与 rt-host 的分派表一致。
    #[test]
    fn control_requests_are_one_json_line_and_replies_are_checked() {
        // 单键请求可以逐字断言；多键请求的键序由 serde_json 决定（对象键序无语义），
        // 因此断言字段值，不断言字符串顺序。
        assert_eq!(status_request(), r#"{"op":"status"}"#);
        let volume: Value = serde_json::from_str(&master_volume_request(-12.5)).expect("合法 JSON");
        assert_eq!(volume["op"], json!("master_volume"));
        assert_eq!(volume["db"], json!(-12.5));
        let mute: Value = serde_json::from_str(&mute_request(true)).expect("合法 JSON");
        assert_eq!(mute["op"], json!("mute"));
        assert_eq!(mute["mute"], json!(true));
        for request in [
            status_request(),
            master_volume_request(0.0),
            mute_request(false),
        ] {
            assert!(!request.contains('\n'), "请求不能带换行：{request}");
            let decoded: Value = serde_json::from_str(&request).expect("请求必须是合法 JSON");
            assert!(
                decoded.get("op").and_then(Value::as_str).is_some(),
                "{request}"
            );
        }

        // ok:true → 原样返回；ok:false → Rejected（带稳定错误码）；缺 ok → 协议错误。
        let reply = parse_reply("{\"ok\":true,\"runtime_state\":\"running\"}\n").expect("ok 响应");
        assert_eq!(reply["runtime_state"], json!("running"));
        let rejected = parse_reply(r#"{"ok":false,"error":"unknown_op","message":"no such op"}"#)
            .expect_err("拒绝要变成错误");
        assert_eq!(
            rejected,
            RtError::Rejected {
                code: "unknown_op".to_string(),
                message: "no such op".to_string()
            }
        );
        assert!(matches!(parse_reply("   "), Err(RtError::Protocol { .. })));
        assert!(matches!(parse_reply("{}"), Err(RtError::Protocol { .. })));
    }
}
