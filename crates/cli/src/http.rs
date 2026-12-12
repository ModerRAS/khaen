//! 最小 HTTP/1.1 GET 客户端：**只**服务 daemon 的匿名只读探活（`/healthz`）。
//!
//! 为什么不用 reqwest / ureq：本 crate 要交叉编译到设备，只打一个 `http://127.0.0.1` 的匿名
//! 端点，为此拖 TLS + 异步栈不划算。边界（如实写在能力上）：
//! - 只支持 `http`（`https` 直接报错，不悄悄降级）；
//! - 不支持 IPv6 字面量、重定向、认证、代理；一次请求一条连接（`Connection: close`）；
//! - 只解析 `200` + JSON 体；分块传输（chunked）与 Content-Length 都认。

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use serde_json::Value;

/// 解析出来的 `host:port`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    /// 主机名或点分 IPv4。
    pub host: String,
    /// 端口（`http://` 默认 80）。
    pub port: u16,
}

/// 探活的错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpError {
    /// 地址写法不支持。
    InvalidUrl { url: String, reason: String },
    /// TCP 连不上。
    Connect { address: String, reason: String },
    /// 连上了但读写失败。
    Io { address: String, reason: String },
    /// 响应不合 HTTP/1.1。
    Protocol { reason: String },
    /// HTTP 状态不是 200。
    Status { status: u16, body: String },
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HttpError::InvalidUrl { url, reason } => write!(f, "地址不支持 {url}：{reason}"),
            HttpError::Connect { address, reason } => write!(f, "连不上 {address}：{reason}"),
            HttpError::Io { address, reason } => write!(f, "读写 {address} 失败：{reason}"),
            HttpError::Protocol { reason } => write!(f, "响应不合 HTTP/1.1：{reason}"),
            HttpError::Status { status, body } => {
                write!(f, "HTTP {status}：{body}")
            }
        }
    }
}

impl std::error::Error for HttpError {}

fn protocol(reason: impl Into<String>) -> HttpError {
    HttpError::Protocol {
        reason: reason.into(),
    }
}

/// 解析基地址：`http://host[:port]`、`host[:port]`、`host` 都接受。
pub fn parse_base_url(url: &str) -> Result<Endpoint, HttpError> {
    let trimmed = url.trim();
    let rest = if let Some(rest) = trimmed.strip_prefix("http://") {
        rest
    } else if trimmed.starts_with("https://") {
        return Err(HttpError::InvalidUrl {
            url: trimmed.to_string(),
            reason: "只支持 http（daemon 在本机明文监听；不悄悄降级）".to_string(),
        });
    } else {
        trimmed
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => {
            let port = port.parse::<u16>().map_err(|_| HttpError::InvalidUrl {
                url: trimmed.to_string(),
                reason: "端口不是 0..65535 的数字".to_string(),
            })?;
            (host, port)
        }
        None => (authority, 80),
    };
    if host.is_empty() {
        return Err(HttpError::InvalidUrl {
            url: trimmed.to_string(),
            reason: "缺主机名".to_string(),
        });
    }
    Ok(Endpoint {
        host: host.to_string(),
        port,
    })
}

/// GET 一个路径并把 JSON 体解析出来（非 200 一律报错，不把错误页当数据）。
pub fn get_json(base: &str, path: &str, timeout: Duration) -> Result<Value, HttpError> {
    let endpoint = parse_base_url(base)?;
    let address = format!("{}:{}", endpoint.host, endpoint.port);
    let mut stream = TcpStream::connect(&address).map_err(|error| HttpError::Connect {
        address: address.clone(),
        reason: error.to_string(),
    })?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {address}\r\nUser-Agent: khaen-cli\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|error| HttpError::Io {
            address: address.clone(),
            reason: error.to_string(),
        })?;
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|error| HttpError::Io {
            address: address.clone(),
            reason: error.to_string(),
        })?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (status, body) = parse_response(&text)?;
    if status != 200 {
        return Err(HttpError::Status {
            status,
            body: body.chars().take(200).collect(),
        });
    }
    serde_json::from_str(&body)
        .map_err(|error| protocol(format!("{path} 的响应不是 JSON：{error}")))
}

/// 解析一整条 HTTP/1.1 响应（状态码 + 解好的体）。
pub fn parse_response(raw: &str) -> Result<(u16, String), HttpError> {
    let (head, body) =
        split_head_body(raw).ok_or_else(|| protocol("响应缺少空行分隔的头部与体"))?;
    let mut lines = head.lines();
    let status = parse_status_line(lines.next().unwrap_or_default())?;
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        match name.as_str() {
            "content-length" => content_length = value.parse::<usize>().ok(),
            "transfer-encoding" => chunked = value.to_ascii_lowercase().contains("chunked"),
            _ => {}
        }
    }
    let body = if chunked {
        decode_chunked(body)?
    } else if let Some(length) = content_length {
        let bytes = body.as_bytes();
        if bytes.len() >= length {
            String::from_utf8_lossy(&bytes[..length]).into_owned()
        } else {
            body.to_string()
        }
    } else {
        body.to_string()
    };
    Ok((status, body))
}

/// 头部与体的分界：优先 CRLFCRLF，其次 LFLF（宽容解析）。
fn split_head_body(raw: &str) -> Option<(&str, &str)> {
    if let Some(index) = raw.find("\r\n\r\n") {
        return Some((&raw[..index], &raw[index + 4..]));
    }
    let index = raw.find("\n\n")?;
    Some((&raw[..index], &raw[index + 2..]))
}

fn parse_status_line(line: &str) -> Result<u16, HttpError> {
    let mut parts = line.split_whitespace();
    let version = parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/") {
        return Err(protocol(format!("状态行不是 HTTP：{line}")));
    }
    let status = parts
        .next()
        .and_then(|token| token.parse::<u16>().ok())
        .ok_or_else(|| protocol(format!("状态行缺状态码：{line}")))?;
    Ok(status)
}

/// 解 `Transfer-Encoding: chunked` 的体。
fn decode_chunked(body: &str) -> Result<String, HttpError> {
    let mut out = String::new();
    let mut rest = body;
    loop {
        let Some((size_line, after)) = rest.split_once("\r\n") else {
            return Err(protocol("chunked 体缺少块长度行"));
        };
        let size_text = size_line.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| protocol(format!("chunked 块长度看不懂：{size_text}")))?;
        if size == 0 {
            return Ok(out);
        }
        let Some((chunk, after_chunk)) = after.split_at_checked(size) else {
            return Err(protocol("chunked 块比声明的短"));
        };
        out.push_str(chunk);
        rest = after_chunk
            .strip_prefix("\r\n")
            .ok_or_else(|| protocol("chunked 块后缺少 CRLF"))?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 基地址与 `Content-Length` / `chunked` 两种体都要能解（axum 两种都可能给）。
    #[test]
    fn http_endpoint_and_response_parsing() {
        assert_eq!(
            parse_base_url("http://127.0.0.1:8730"),
            Ok(Endpoint {
                host: "127.0.0.1".to_string(),
                port: 8730
            })
        );
        assert_eq!(
            parse_base_url("127.0.0.1:80")
                .expect("裸 host:port 也要认")
                .port,
            80
        );
        assert!(matches!(
            parse_base_url("https://x"),
            Err(HttpError::InvalidUrl { .. })
        ));

        let fixed = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\n\r\n{\"ok\":true}";
        let (status, body) = parse_response(fixed).expect("Content-Length 响应");
        assert_eq!(status, 200);
        assert_eq!(body, "{\"ok\":true}");

        let chunked =
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nb\r\n{\"ok\":true}\r\n0\r\n\r\n";
        let (status, body) = parse_response(chunked).expect("chunked 响应");
        assert_eq!(status, 200);
        assert_eq!(body, "{\"ok\":true}");

        let (status, _) = parse_response("HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
            .expect("非 200 也能解析（由调用方判定失败）");
        assert_eq!(status, 404);
        assert!(matches!(
            parse_response("garbage"),
            Err(HttpError::Protocol { .. })
        ));
    }
}
