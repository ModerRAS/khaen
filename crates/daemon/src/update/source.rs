//! 更新源读取与解析（T48）。
//!
//! 支持三种来源，都用可注入的 [UpdateTransport] 抽象：
//! - 默认 GitHub Releases API：JSON 数组，取第一条非 draft / 非 prerelease；
//! - 任意 http(s) URL：同一份 JSON 形状（GitHub 原生对象或本模块的归一化文档）；
//! - file: 本地目录或文件（离线/测试用，读 <dir>/release.json）：归一化文档，资产用相对路径。
//!
//! 归一化文档 schema（khaen-update-source/v1，测试与离线镜像用）：
//!
//! ```text
//! {
//!   "schema": "khaen-update-source/v1",
//!   "version": "0.3.0",
//!   "notes": "...",                 // 可选
//!   "published_at": "2026-12-13T...", // 可选
//!   "asset": { "name": "khaen-0.3.0-linux-x86_64.tar.gz",
//!              "url": "khaen-0.3.0-linux-x86_64.tar.gz",   // 可相对 release.json
//!              "size": 12345678, "sha256": "<64 hex>" }
//! }
//! ```
//!
//! GitHub 原生对象照原样读：tag_name / body / published_at / assets[{name,size,browser_download_url,digest}]，
//! 资产名含 linux-x86_64.tar.gz（可由 KHAEN_UPDATE 配置的 asset_marker 换架构），同名 .sha256 资产
//! 会被自动拉取并解析（发布流水线上传的就是 sha256sum 格式）。
//!
//! 网络边界（为什么不用 reqwest）：仓库依赖离线且不新增外部依赖。https 走系统 curl/wget
//! （N150 的 deploy/install-and-verify.sh 已强制要求 curl）；http 用 std 的最小实现（含 chunked
//! 与重定向，够离线镜像与测试）；file 直接读。任何失败都带真实原因，不吞。

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use super::SOURCE_SCHEMA;

/// 元数据文档的最大字节数（防止源返回超大页面把内存吃满）。
const MAX_METADATA_BYTES: usize = 8 * 1024 * 1024;
/// 发布包的最大字节数（超过它直接拒绝下载）。
const MAX_ARCHIVE_BYTES: u64 = 1024 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const READ_TIMEOUT: Duration = Duration::from_secs(120);

/// 读取/解析更新源的失败分类（映射到稳定错误码）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchError {
    /// 源本身不可用（本地文件不存在、scheme 不支持）。
    Source(String),
    /// 网络层失败（连不上、HTTP 非 200、curl 失败）。
    Network(String),
    /// 拿到了内容但不是合法发布文档。
    Parse(String),
}

impl FetchError {
    pub fn source(reason: impl Into<String>) -> Self {
        Self::Source(reason.into())
    }

    pub fn network(reason: impl Into<String>) -> Self {
        Self::Network(reason.into())
    }

    pub fn parse(reason: impl Into<String>) -> Self {
        Self::Parse(reason.into())
    }
}

/// 更新源传输（生产 [SystemTransport]；测试注入假实现，绝不联网）。
pub trait UpdateTransport: Send + Sync {
    /// 读一段小文本（源文档或 .sha256 资产）。
    fn fetch_text(&self, url: &str) -> Result<String, FetchError>;

    /// 把资产下载到 dest，每读到一块调用 progress(已写字节)；返回总字节数。
    fn download(
        &self,
        url: &str,
        dest: &Path,
        progress: &mut dyn FnMut(u64),
    ) -> Result<u64, FetchError>;
}

/// 解析出来的一条发布（URL 已按来源类型解析成 transport 可直接读的形式）。
#[derive(Debug, Clone, PartialEq)]
pub struct SourceRelease {
    pub version: String,
    pub notes: Option<String>,
    pub published_at: Option<String>,
    pub asset_name: String,
    pub asset_url: String,
    pub asset_size: Option<u64>,
    pub sha256: Option<String>,
    pub sha256_url: Option<String>,
}

/* ------------------------------------------------------------------ 传输 */

/// 系统传输：file / http / https。
#[derive(Debug, Clone, Default)]
pub struct SystemTransport;

impl UpdateTransport for SystemTransport {
    fn fetch_text(&self, url: &str) -> Result<String, FetchError> {
        if let Some(path) = file_url_path(url) {
            let path = if path.is_dir() {
                path.join("release.json")
            } else {
                path
            };
            let text = std::fs::read_to_string(&path).map_err(|error| {
                FetchError::source(format!("cannot read {}: {error}", path.display()))
            })?;
            return Ok(text);
        }
        let bytes = fetch_http_bytes(url, MAX_METADATA_BYTES)?;
        String::from_utf8(bytes)
            .map_err(|error| FetchError::parse(format!("{url} is not valid UTF-8: {error}")))
    }

    fn download(
        &self,
        url: &str,
        dest: &Path,
        progress: &mut dyn FnMut(u64),
    ) -> Result<u64, FetchError> {
        if let Some(path) = file_url_path(url) {
            return copy_file_with_progress(&path, dest, progress);
        }
        if url.starts_with("http://") {
            let bytes = fetch_http_bytes(url, MAX_ARCHIVE_BYTES as usize)?;
            return write_with_progress(&bytes, dest, progress);
        }
        if url.starts_with("https://") {
            return external_download(url, dest);
        }
        Err(FetchError::source(format!(
            "unsupported update source {url:?}: use an http(s) URL or a file: path"
        )))
    }
}

/// file: URL 或裸路径 → 本地路径；不是本地形式返回 None。
pub fn file_url_path(url: &str) -> Option<PathBuf> {
    let raw = if let Some(rest) = url.strip_prefix("file://") {
        // file:///tmp/x 与 file://C:/x 都收：多余的第一个斜杠去掉（Windows 盘符形式）。
        match rest.strip_prefix('/') {
            Some(without_slash) if looks_like_windows_drive(without_slash) => without_slash,
            _ => rest,
        }
    } else if url.contains("://") {
        return None;
    } else {
        url
    };
    if raw.is_empty() {
        return None;
    }
    Some(PathBuf::from(raw))
}

fn looks_like_windows_drive(text: &str) -> bool {
    let mut chars = text.chars();
    matches!((chars.next(), chars.next()), (Some(letter), Some(':')) if letter.is_ascii_alphabetic())
}

fn copy_file_with_progress(
    from: &Path,
    dest: &Path,
    progress: &mut dyn FnMut(u64),
) -> Result<u64, FetchError> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            FetchError::source(format!("cannot create {}: {error}", parent.display()))
        })?;
    }
    let mut source = std::fs::File::open(from)
        .map_err(|error| FetchError::source(format!("cannot open {}: {error}", from.display())))?;
    let mut target = std::fs::File::create(dest).map_err(|error| {
        FetchError::source(format!("cannot create {}: {error}", dest.display()))
    })?;
    let mut buffer = vec![0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let read = source.read(&mut buffer).map_err(|error| {
            FetchError::source(format!("cannot read {}: {error}", from.display()))
        })?;
        if read == 0 {
            break;
        }
        target.write_all(&buffer[..read]).map_err(|error| {
            FetchError::source(format!("cannot write {}: {error}", dest.display()))
        })?;
        total += read as u64;
        progress(total);
    }
    Ok(total)
}

fn write_with_progress(
    bytes: &[u8],
    dest: &Path,
    progress: &mut dyn FnMut(u64),
) -> Result<u64, FetchError> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            FetchError::source(format!("cannot create {}: {error}", parent.display()))
        })?;
    }
    let mut target = std::fs::File::create(dest).map_err(|error| {
        FetchError::source(format!("cannot create {}: {error}", dest.display()))
    })?;
    let mut total: u64 = 0;
    for chunk in bytes.chunks(64 * 1024) {
        target.write_all(chunk).map_err(|error| {
            FetchError::source(format!("cannot write {}: {error}", dest.display()))
        })?;
        total += chunk.len() as u64;
        progress(total);
    }
    Ok(total)
}

/* ------------------------------------------------------------------ HTTP */

struct UrlParts {
    scheme: String,
    host: String,
    port: u16,
    path: String,
}

fn parse_http_url(url: &str) -> Result<UrlParts, FetchError> {
    let (scheme, rest) = if let Some(rest) = url.strip_prefix("http://") {
        ("http", rest)
    } else if let Some(rest) = url.strip_prefix("https://") {
        ("https", rest)
    } else {
        return Err(FetchError::source(format!("not an http(s) URL: {url:?}")));
    };
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], rest[index..].to_string()),
        None => (rest, "/".to_string()),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => {
            let port = port
                .parse::<u16>()
                .map_err(|error| FetchError::source(format!("bad port in {url:?}: {error}")))?;
            (host.to_string(), port)
        }
        None => (
            authority.to_string(),
            if scheme == "https" { 443 } else { 80 },
        ),
    };
    if host.is_empty() {
        return Err(FetchError::source(format!("no host in {url:?}")));
    }
    Ok(UrlParts {
        scheme: scheme.to_string(),
        host,
        port,
        path,
    })
}

/// 一个 HTTP 响应头集合（响应头名已转小写）。
type HttpHeaders = Vec<(String, String)>;
/// (状态码, 响应头, 响应体)。
type HttpResponseParts = (u16, HttpHeaders, Vec<u8>);

fn fetch_http_bytes(url: &str, max_bytes: usize) -> Result<Vec<u8>, FetchError> {
    let parts = parse_http_url(url)?;
    if parts.scheme == "https" {
        let text = external_text(url)?;
        if text.len() > max_bytes {
            return Err(FetchError::network(format!(
                "{url} returned more than {max_bytes} bytes"
            )));
        }
        return Ok(text.into_bytes());
    }
    let (status, headers, body) = http_request(&parts, url)?;
    if (300..400).contains(&status) {
        if let Some(location) = header_value(&headers, "location") {
            let next = resolve_http_location(&parts, &location);
            return fetch_http_bytes(&next, max_bytes);
        }
    }
    if status != 200 {
        return Err(FetchError::network(format!("HTTP {status} from {url}")));
    }
    let body = if header_value(&headers, "transfer-encoding")
        .map(|value| value.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false)
    {
        decode_chunked(&body)?
    } else {
        body
    };
    if body.len() > max_bytes {
        return Err(FetchError::network(format!(
            "{url} returned more than {max_bytes} bytes"
        )));
    }
    Ok(body)
}

fn resolve_http_location(parts: &UrlParts, location: &str) -> String {
    if location.starts_with("http://") || location.starts_with("https://") {
        return location.to_string();
    }
    if let Some(rest) = location.strip_prefix('/') {
        return format!("http://{}:{}/{rest}", parts.host, parts.port);
    }
    let base = match parts.path.rfind('/') {
        Some(index) => &parts.path[..=index],
        None => "/",
    };
    format!("http://{}:{}{}{}", parts.host, parts.port, base, location)
}

fn http_request(parts: &UrlParts, url: &str) -> Result<HttpResponseParts, FetchError> {
    let address = format!("{}:{}", parts.host, parts.port);
    let socket = address
        .to_socket_addrs()
        .map_err(|error| FetchError::network(format!("cannot resolve {address}: {error}")))?
        .next()
        .ok_or_else(|| FetchError::network(format!("cannot resolve {address}")))?;
    let mut stream = connect_with_timeout(&socket, url)?;
    let request = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: khaen-daemon/{}\r\nAccept: */*\r\nConnection: close\r\n\r\n",
        parts.path,
        parts.host,
        crate::VERSION
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|error| FetchError::network(format!("cannot send a request to {url}: {error}")))?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).map_err(|error| {
        FetchError::network(format!("cannot read the response from {url}: {error}"))
    })?;
    split_http_response(&raw).ok_or_else(|| {
        FetchError::network(format!("{url} did not return a complete HTTP/1.1 response"))
    })
}

fn connect_with_timeout(socket: &SocketAddr, url: &str) -> Result<TcpStream, FetchError> {
    let stream = TcpStream::connect_timeout(socket, CONNECT_TIMEOUT).map_err(|error| {
        FetchError::network(format!("cannot connect to {} for {url}: {error}", socket))
    })?;
    stream
        .set_read_timeout(Some(READ_TIMEOUT))
        .map_err(|error| {
            FetchError::network(format!("cannot set a read timeout for {url}: {error}"))
        })?;
    Ok(stream)
}

fn split_http_response(raw: &[u8]) -> Option<HttpResponseParts> {
    let split = raw.windows(4).position(|window| window == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..split]).ok()?;
    let body = raw[split + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()?
        .split_whitespace()
        .nth(1)?
        .parse::<u16>()
        .ok()?;
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    Some((status, headers, body))
}

fn header_value(headers: &HttpHeaders, name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.clone())
}

/// 解 Transfer-Encoding: chunked（GitHub API 默认就是 chunked）。
fn decode_chunked(body: &[u8]) -> Result<Vec<u8>, FetchError> {
    let mut decoded = Vec::with_capacity(body.len());
    let mut rest = body;
    loop {
        let Some(line_end) = rest.windows(2).position(|window| window == b"\r\n") else {
            return Err(FetchError::network("truncated chunked response"));
        };
        let size_line = std::str::from_utf8(&rest[..line_end])
            .map_err(|error| FetchError::network(format!("bad chunk header: {error}")))?;
        let size_text = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16).map_err(|error| {
            FetchError::network(format!("bad chunk size {size_text:?}: {error}"))
        })?;
        rest = &rest[line_end + 2..];
        if size == 0 {
            return Ok(decoded);
        }
        if rest.len() < size {
            return Err(FetchError::network("truncated chunked response"));
        }
        decoded.extend_from_slice(&rest[..size]);
        rest = &rest[size..];
        if rest.starts_with(b"\r\n") {
            rest = &rest[2..];
        }
    }
}

/* ------------------------------------------------------------- 外部命令 */

fn external_text(url: &str) -> Result<String, FetchError> {
    if let Some(output) = run_tool("curl", &["-fsSL", "--max-time", "120", url]) {
        if output.0 {
            return String::from_utf8(output.1)
                .map_err(|error| FetchError::parse(format!("{url} is not valid UTF-8: {error}")));
        }
        let stderr = String::from_utf8_lossy(&output.2).trim().to_string();
        return Err(FetchError::network(format!(
            "curl failed for {url}: {stderr}"
        )));
    }
    if let Some(output) = run_tool("wget", &["-q", "-O", "-", url]) {
        if output.0 {
            return String::from_utf8(output.1)
                .map_err(|error| FetchError::parse(format!("{url} is not valid UTF-8: {error}")));
        }
        let stderr = String::from_utf8_lossy(&output.2).trim().to_string();
        return Err(FetchError::network(format!(
            "wget failed for {url}: {stderr}"
        )));
    }
    Err(FetchError::network(format!(
        "no https client available for {url}: install curl or wget on the host"
    )))
}

fn external_download(url: &str, dest: &Path) -> Result<u64, FetchError> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            FetchError::source(format!("cannot create {}: {error}", parent.display()))
        })?;
    }
    let dest_text = dest.display().to_string();
    if let Some(output) = run_tool(
        "curl",
        &["-fsSL", "--max-time", "600", "-o", &dest_text, url],
    ) {
        if output.0 {
            let bytes = std::fs::metadata(dest)
                .map(|metadata| metadata.len())
                .map_err(|error| {
                    FetchError::source(format!("cannot stat {}: {error}", dest.display()))
                })?;
            return Ok(bytes);
        }
        let stderr = String::from_utf8_lossy(&output.2).trim().to_string();
        return Err(FetchError::network(format!(
            "curl failed for {url}: {stderr}"
        )));
    }
    if let Some(output) = run_tool("wget", &["-q", "-O", &dest_text, url]) {
        if output.0 {
            let bytes = std::fs::metadata(dest)
                .map(|metadata| metadata.len())
                .map_err(|error| {
                    FetchError::source(format!("cannot stat {}: {error}", dest.display()))
                })?;
            return Ok(bytes);
        }
        let stderr = String::from_utf8_lossy(&output.2).trim().to_string();
        return Err(FetchError::network(format!(
            "wget failed for {url}: {stderr}"
        )));
    }
    Err(FetchError::network(format!(
        "no https client available for {url}: install curl or wget on the host"
    )))
}

/// 跑一个命令行工具：None = 工具不存在；Some((成功, stdout, stderr)) = 跑过了。
fn run_tool(program: &str, args: &[&str]) -> Option<(bool, Vec<u8>, Vec<u8>)> {
    let output = std::process::Command::new(program).args(args).output();
    match output {
        Ok(output) => Some((output.status.success(), output.stdout, output.stderr)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => Some((false, Vec::new(), error.to_string().into_bytes())),
    }
}

/* ------------------------------------------------------------------ 解析 */

fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

fn string_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn u64_field(value: &Value, key: &str) -> Option<u64> {
    value.get(key).and_then(Value::as_u64)
}

/// 解析更新源文档（GitHub 原生对象/数组或归一化文档）。
pub fn parse_release(
    text: &str,
    source: &str,
    asset_marker: &str,
) -> Result<SourceRelease, FetchError> {
    let value: Value = serde_json::from_str(text)
        .map_err(|error| FetchError::parse(format!("invalid JSON: {error}")))?;
    let release = match &value {
        Value::Array(items) => {
            let picked = items
                .iter()
                .find(|item| github_release_is_published(item))
                .or_else(|| items.first())
                .ok_or_else(|| FetchError::parse("the release list is empty"))?;
            picked
        }
        Value::Object(_) => &value,
        other => {
            return Err(FetchError::parse(format!(
                "expected a release object or array, got {}",
                json_kind(other)
            )));
        }
    };
    if release.get("tag_name").is_some() {
        parse_github_release(release, asset_marker)
    } else {
        parse_normalized_release(release, source, asset_marker)
    }
}

fn github_release_is_published(value: &Value) -> bool {
    let draft = value.get("draft").and_then(Value::as_bool).unwrap_or(false);
    let prerelease = value
        .get("prerelease")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    !draft && !prerelease
}

fn parse_github_release(value: &Value, asset_marker: &str) -> Result<SourceRelease, FetchError> {
    let version = string_field(value, "tag_name")
        .or_else(|| string_field(value, "name"))
        .ok_or_else(|| FetchError::parse("the GitHub release has no tag_name"))?;
    let assets = value
        .get("assets")
        .and_then(Value::as_array)
        .ok_or_else(|| FetchError::parse("the GitHub release has no assets array"))?;
    let pick = |predicate: &dyn Fn(&str) -> bool| -> Option<&Value> {
        assets.iter().find(|asset| {
            asset
                .get("name")
                .and_then(Value::as_str)
                .map(predicate)
                .unwrap_or(false)
        })
    };
    let archive = pick(&|name| name.contains(asset_marker) && name.ends_with(".tar.gz"))
        .or_else(|| pick(&|name: &str| name.ends_with(".tar.gz")))
        .ok_or_else(|| {
            FetchError::parse(format!(
                "the release {version} has no .tar.gz asset matching {asset_marker}"
            ))
        })?;
    let asset_name = string_field(archive, "name")
        .ok_or_else(|| FetchError::parse("the release asset has no name"))?;
    let asset_url = string_field(archive, "browser_download_url").ok_or_else(|| {
        FetchError::parse(format!(
            "the asset {asset_name} has no browser_download_url"
        ))
    })?;
    let sha_asset_name = format!("{asset_name}.sha256");
    let sha256_url = pick(&|name| name == sha_asset_name)
        .and_then(|asset| string_field(asset, "browser_download_url"));
    let sha256 = string_field(archive, "digest").and_then(|digest| {
        digest
            .strip_prefix("sha256:")
            .map(|stripped| stripped.trim().to_string())
    });
    Ok(SourceRelease {
        version,
        notes: string_field(value, "body"),
        published_at: string_field(value, "published_at"),
        asset_name,
        asset_url,
        asset_size: u64_field(archive, "size"),
        sha256,
        sha256_url,
    })
}

fn parse_normalized_release(
    value: &Value,
    source: &str,
    asset_marker: &str,
) -> Result<SourceRelease, FetchError> {
    if let Some(schema) = string_field(value, "schema") {
        if schema != SOURCE_SCHEMA {
            return Err(FetchError::parse(format!(
                "unsupported update source schema {schema:?} (expected {SOURCE_SCHEMA})"
            )));
        }
    }
    let version = string_field(value, "version")
        .ok_or_else(|| FetchError::parse("the source document has no version field"))?;
    let asset = value.get("asset");
    let (name, reference) = match asset {
        Some(Value::String(reference)) => (None, reference.clone()),
        Some(Value::Object(object)) => {
            let reference = object
                .get("url")
                .or_else(|| object.get("path"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| FetchError::parse("asset.url is missing"))?;
            (
                string_field(&Value::Object(object.clone()), "name"),
                reference,
            )
        }
        _ => {
            let reference = string_field(value, "asset_url").ok_or_else(|| {
                FetchError::parse("the source document has no asset (or asset_url) field")
            })?;
            (string_field(value, "asset_name"), reference)
        }
    };
    let asset_url = resolve_reference(source, &reference);
    let asset_name = match name {
        Some(name) => name,
        None => asset_url
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("release.tar.gz")
            .to_string(),
    };
    if !asset_name.is_empty() && !asset_marker.is_empty() && !asset_name.contains(asset_marker) {
        return Err(FetchError::parse(format!(
            "the source asset {asset_name:?} does not match this host's release marker {asset_marker:?}"
        )));
    }
    let (sha256, asset_size) = match asset {
        Some(Value::Object(object)) => (
            object
                .get("sha256")
                .and_then(Value::as_str)
                .map(|sha| sha.trim().to_string()),
            object.get("size").and_then(Value::as_u64),
        ),
        _ => (string_field(value, "sha256"), u64_field(value, "size")),
    };
    Ok(SourceRelease {
        version,
        notes: string_field(value, "notes"),
        published_at: string_field(value, "published_at"),
        asset_name,
        asset_url,
        asset_size,
        sha256,
        sha256_url: None,
    })
}

/// 把源文档里的相对资产引用解析成 transport 能直接读的形式。
fn resolve_reference(source: &str, reference: &str) -> String {
    if reference.starts_with("http://")
        || reference.starts_with("https://")
        || reference.starts_with("file://")
    {
        return reference.to_string();
    }
    if let Some(base) = file_reference_base(source) {
        return base.join(reference).display().to_string();
    }
    if source.starts_with("http://") || source.starts_with("https://") {
        if let Some(rest) = reference.strip_prefix('/') {
            return match source.split_once("://") {
                Some((scheme, tail)) => {
                    let authority = tail.split('/').next().unwrap_or(tail);
                    format!("{scheme}://{authority}/{rest}")
                }
                None => reference.to_string(),
            };
        }
        let base = match source.rfind('/') {
            Some(index) => &source[..=index],
            None => source,
        };
        return format!("{base}{reference}");
    }
    reference.to_string()
}

fn file_reference_base(source: &str) -> Option<PathBuf> {
    let path = file_url_path(source)?;
    if path.is_dir() {
        return Some(path);
    }
    if path.is_file() {
        return path.parent().map(Path::to_path_buf);
    }
    // 路径还不存在（离线测试先写文档后落资产也会走到这里）：按扩展名猜文档还是目录。
    if path.extension().is_some() {
        path.parent().map(Path::to_path_buf)
    } else {
        Some(path)
    }
}

/// 从 sha256sum 格式（<hex>  <name>）或纯 hex 里取第一个 64 位十六进制摘要。
pub fn parse_sha256_text(text: &str) -> Option<String> {
    let mut token = String::new();
    let mut found: Option<String> = None;
    for ch in text.chars().chain(std::iter::once(' ')) {
        if ch.is_ascii_hexdigit() {
            token.push(ch.to_ascii_lowercase());
        } else {
            if token.len() == 64 && found.is_none() {
                found = Some(token.clone());
            }
            token.clear();
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn normalized_doc(sha: &str) -> String {
        format!(
            r#"{{"schema":"khaen-update-source/v1","version":"0.3.0","notes":"notes","published_at":"2026-12-13T00:00:00Z","asset":{{"name":"khaen-0.3.0-linux-x86_64.tar.gz","url":"khaen-0.3.0-linux-x86_64.tar.gz","size":42,"sha256":"{sha}"}}}}"#
        )
    }

    #[test]
    fn normalized_source_resolves_a_relative_asset_next_to_the_document() {
        let dir =
            std::env::temp_dir().join(format!("khaen-update-source-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let doc = dir.join("release.json");
        std::fs::write(&doc, normalized_doc(&"a".repeat(64))).expect("write doc");
        let release = parse_release(
            &normalized_doc(&"a".repeat(64)),
            &doc.display().to_string(),
            "linux-x86_64.tar.gz",
        )
        .expect("parsed");
        assert_eq!(release.version, "0.3.0");
        assert_eq!(release.asset_size, Some(42));
        assert_eq!(release.sha256.as_deref(), Some("a".repeat(64).as_str()));
        assert_eq!(
            PathBuf::from(&release.asset_url),
            dir.join("khaen-0.3.0-linux-x86_64.tar.gz")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn github_release_object_is_parsed_with_the_sha256_sibling_asset() {
        let text = r#"{
          "tag_name": "v0.3.0",
          "body": "release notes",
          "published_at": "2026-12-13T00:00:00Z",
          "assets": [
            {"name": "khaen-0.3.0-linux-x86_64.tar.gz", "size": 123, "browser_download_url": "https://example.test/a.tar.gz", "digest": "sha256:abcdef"},
            {"name": "khaen-0.3.0-linux-x86_64.tar.gz.sha256", "size": 90, "browser_download_url": "https://example.test/a.tar.gz.sha256"},
            {"name": "khaen-0.3.0-linux-aarch64.tar.gz", "size": 456, "browser_download_url": "https://example.test/arm.tar.gz"}
          ]
        }"#;
        let release = parse_release(text, "https://api.test/releases", "linux-x86_64.tar.gz")
            .expect("parsed");
        assert_eq!(release.version, "v0.3.0");
        assert_eq!(release.asset_name, "khaen-0.3.0-linux-x86_64.tar.gz");
        assert_eq!(release.asset_url, "https://example.test/a.tar.gz");
        assert_eq!(release.sha256.as_deref(), Some("abcdef"));
        assert_eq!(
            release.sha256_url.as_deref(),
            Some("https://example.test/a.tar.gz.sha256")
        );
        assert_eq!(release.asset_size, Some(123));
    }

    #[test]
    fn release_list_picks_the_first_published_entry() {
        let text = r#"[
          {"tag_name": "v0.4.0", "draft": true, "assets": []},
          {"tag_name": "v0.3.0", "assets": [{"name": "khaen-0.3.0-linux-x86_64.tar.gz", "size": 1, "browser_download_url": "https://example.test/a.tar.gz"}]}
        ]"#;
        let release = parse_release(text, "https://api.test/releases", "linux-x86_64.tar.gz")
            .expect("parsed");
        assert_eq!(release.version, "v0.3.0");
    }

    #[test]
    fn bad_json_and_unsupported_documents_are_parse_errors() {
        assert!(matches!(
            parse_release("not json", "x", "marker"),
            Err(FetchError::Parse(_))
        ));
        assert!(matches!(
            parse_release(r#"{"schema":"other/v1","version":"1"}"#, "x", "marker"),
            Err(FetchError::Parse(_))
        ));
        assert!(matches!(
            parse_release(r#"{"schema":"khaen-update-source/v1"}"#, "x", "marker"),
            Err(FetchError::Parse(_))
        ));
    }

    #[test]
    fn sha256_text_parses_sha256sum_and_bare_digest() {
        let hex = "b".repeat(64);
        assert_eq!(
            parse_sha256_text(&format!("{hex}  khaen-0.3.0-linux-x86_64.tar.gz\n")).as_deref(),
            Some(hex.as_str())
        );
        assert_eq!(parse_sha256_text(&hex).as_deref(), Some(hex.as_str()));
        assert_eq!(parse_sha256_text("no digest here"), None);
    }

    #[test]
    fn file_url_path_accepts_bare_paths_and_file_scheme() {
        assert_eq!(
            file_url_path("/tmp/x/release.json"),
            Some(PathBuf::from("/tmp/x/release.json"))
        );
        assert_eq!(
            file_url_path("file:///tmp/x/release.json"),
            Some(PathBuf::from("/tmp/x/release.json"))
        );
        assert_eq!(file_url_path("https://example.test/a.json"), None);
    }

    #[test]
    fn chunked_bodies_are_decoded() {
        let body = b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        assert_eq!(
            decode_chunked(body).expect("decoded"),
            b"hello world".to_vec()
        );
    }
}
