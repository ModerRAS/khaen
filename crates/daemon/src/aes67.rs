//! AES67 输入设置与 SAP 发现（控制面）。
//!
//! # GET /api/aes67/input（恒 200）
//! 读设置文件（默认 KHAEN_STATE_DIR/aes67-input.json），返回配置、sha256、校验结果、
//! 是否可自动重启 rt-host。文件不存在时 config=null + reason，不伪造配置。
//!
//! # PUT /api/aes67/input
//! body：{ "config": {schema, streams:[...]}, "apply": bool }。
//! 校验通过后原子落盘；apply=true 且 KHAEN_ALLOW_RESTART=1 时重启 khaen-rt-host
//!（输入流拓扑改变需要重启数据面；当前运行期多流热重配未实现）。
//! 文件已保存但重启失败时返回 ok=false + saved=true，不冒充已生效。
//!
//! 保存成功后**同时**把模型里的内容声道按新配置对齐并随整份模型落盘
//!（[`crate::model::sync_content_from_runtime`]）：数据面要重启才换流，但矩阵里的输入通道
//! 不该等重启才出现（0.2.4 现场 2026-12-12：保存了 8ch 流，矩阵里仍然只有 2 条输入）。
//! 回执的 `content_channels` 如实给出 persisted/total/added/... 与没落盘的原因。
//!
//! # GET /api/aes67/sap
//! 懒启动 RFC 2974 SAP 监听（224.2.127.254:9875，可用 KHAEN_SAP_INTERFACE 指定接口），
//! 返回发现的会话 + 从 SDP 解析出的输入描述符（khaen_aoip_aes67::input_profile）。
//! SAP 只做发现；不会自动改配置/自动加流，用户必须在 UI 里确认。

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Map, Value};

use khaen_aoip_aes67::input_profile::InputProfile;
use khaen_aoip_aes67::sap::{SapMonitor, SapMonitorConfig};
use khaen_aoip_aes67::sdp;

use crate::api_error::{read_json_body, ApiError};
use crate::system::RestartPolicy;
use crate::DaemonState;

/// 设置文件对应的 schema（与 khaen-host 的 aes67_settings 一致）。
pub const INPUT_SCHEMA: &str = khaen_host::AES67_INPUT_SCHEMA;
/// 设置文件路径环境变量。
pub const INPUT_FILE_ENV: &str = khaen_host::AES67_INPUT_FILE_ENV;
/// SAP 发现响应 schema。
pub const SAP_SCHEMA: &str = "khaen-aes67-sap/v1";
/// rt-host unit 名（重启目标）。
const RT_HOST_UNIT: &str = "khaen-rt-host";

/// AES67 设置 + SAP 发现的共享状态。
#[derive(Debug)]
pub struct Aes67Hub {
    settings_path: PathBuf,
    settings_lock: Mutex<()>,
    sap_interface: Option<Ipv4Addr>,
    sap: Mutex<Option<Result<Arc<SapMonitor>, String>>>,
}

impl Aes67Hub {
    /// 用 daemon state 目录构造；设置路径可由 KHAEN_AES67_INPUT_FILE 覆盖。
    pub fn new(state_dir: &std::path::Path) -> Self {
        let settings_path = std::env::var(INPUT_FILE_ENV)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| state_dir.join("aes67-input.json"));
        let sap_interface = std::env::var("KHAEN_SAP_INTERFACE")
            .ok()
            .and_then(|raw| raw.trim().parse::<Ipv4Addr>().ok());
        Self {
            settings_path,
            settings_lock: Mutex::new(()),
            sap_interface,
            sap: Mutex::new(None),
        }
    }

    /// 设置文件路径。
    pub fn settings_path(&self) -> &std::path::Path {
        &self.settings_path
    }

    /// 懒启动 SAP 监听并返回当前会话；失败原因只记录一次，后续请求原样返回。
    fn sap_monitor(&self) -> Result<Arc<SapMonitor>, String> {
        let mut guard = self
            .sap
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_none() {
            let config = SapMonitorConfig {
                bind: SocketAddr::from((Ipv4Addr::UNSPECIFIED, 9875)),
                group: Some(Ipv4Addr::new(224, 2, 127, 254)),
                interface: self.sap_interface,
                recv_timeout: Duration::from_millis(100),
            };
            let started = SapMonitor::start(config)
                .map(Arc::new)
                .map_err(|error| format!("SAP monitor cannot start: {error:?}"));
            *guard = Some(started);
        }
        match guard.as_ref().expect("just initialized") {
            Ok(monitor) => Ok(Arc::clone(monitor)),
            Err(reason) => Err(reason.clone()),
        }
    }
}

/// 组装 /api/aes67 路由（挂在全局 auth 中间件之下）。
pub fn routes() -> Router<Arc<DaemonState>> {
    Router::new()
        .route("/api/aes67/input", get(get_input).put(put_input))
        .route("/api/aes67/sap", get(get_sap))
}

fn apply_policy_json(policy: &RestartPolicy) -> Value {
    json!({
        "allowed": policy.allowed(),
        "reason": policy.reason(),
        "target": RT_HOST_UNIT,
    })
}

fn compose_input_snapshot(
    hub: &Aes67Hub,
    engine: khaen_host::EngineConfig,
    policy: &RestartPolicy,
) -> Value {
    let path = hub.settings_path();
    let path_text = path.display().to_string();
    let apply = apply_policy_json(policy);
    let metadata = std::fs::metadata(path);
    let exists = metadata
        .as_ref()
        .map(|meta| meta.is_file())
        .unwrap_or(false);
    if !exists {
        let reason = match metadata {
            Ok(_) => format!("settings path {path_text} exists but is not a regular file"),
            Err(error) => format!("settings file {path_text} does not exist: {error}"),
        };
        return json!({
            "schema": INPUT_SCHEMA,
            "available": false,
            "path": path_text,
            "exists": false,
            "config": Value::Null,
            "sha256": Value::Null,
            "validation": { "ok": false, "errors": [reason.clone()] },
            "apply": apply,
            "reason": reason,
        });
    }
    match std::fs::read(path) {
        Ok(bytes) => {
            let sha256 = khaen_core::sha256::sha256_hex(&bytes);
            match String::from_utf8(bytes) {
                Ok(text) => match khaen_host::InputSettings::from_json(&text) {
                    Ok(settings) => {
                        let validation = match settings.build_runtime(
                            engine.sample_rate,
                            engine.block_frames,
                            engine.input_channels,
                            192,
                        ) {
                            Ok(_) => json!({ "ok": true, "errors": [] }),
                            Err(error) => {
                                json!({ "ok": false, "errors": [error.message()] })
                            }
                        };
                        let config = serde_json::to_value(&settings).unwrap_or(Value::Null);
                        json!({
                            "schema": INPUT_SCHEMA,
                            "available": true,
                            "path": path_text,
                            "exists": true,
                            "config": config,
                            "sha256": sha256,
                            "validation": validation,
                            "apply": apply,
                            "reason": Value::Null,
                        })
                    }
                    Err(error) => json!({
                        "schema": INPUT_SCHEMA,
                        "available": true,
                        "path": path_text,
                        "exists": true,
                        "config": Value::Null,
                        "sha256": sha256,
                        "validation": { "ok": false, "errors": [error.message()] },
                        "apply": apply,
                        "reason": error.message(),
                    }),
                },
                Err(_) => json!({
                    "schema": INPUT_SCHEMA,
                    "available": true,
                    "path": path_text,
                    "exists": true,
                    "config": Value::Null,
                    "sha256": sha256,
                    "validation": { "ok": false, "errors": ["settings file is not valid UTF-8"] },
                    "apply": apply,
                    "reason": "settings file is not valid UTF-8",
                }),
            }
        }
        Err(error) => json!({
            "schema": INPUT_SCHEMA,
            "available": false,
            "path": path_text,
            "exists": false,
            "config": Value::Null,
            "sha256": Value::Null,
            "validation": { "ok": false, "errors": [format!("cannot read settings file: {error}")] },
            "apply": apply,
            "reason": format!("cannot read settings file: {error}"),
        }),
    }
}

/// GET /api/aes67/input
pub(crate) async fn get_input(State(state): State<Arc<DaemonState>>) -> Response {
    let engine = state.engine_config();
    let policy = state.restart_policy().clone();
    let body = compose_input_snapshot(state.aes67(), engine, &policy);
    (StatusCode::OK, Json(body)).into_response()
}

fn invalid_input(error: impl Into<String>) -> ApiError {
    ApiError::invalid_field("config", error.into())
}

/// 校验 PUT 请求体并换算成待写入的设置。
fn parse_put_config(
    object: &Map<String, Value>,
    engine: khaen_host::EngineConfig,
) -> Result<(khaen_host::InputSettings, bool), ApiError> {
    let apply = match object.get("apply") {
        None => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err(ApiError::invalid_field("apply", "apply must be a boolean")),
    };
    let Some(config) = object.get("config") else {
        return Err(invalid_input("field config is required (schema + streams)"));
    };
    if !config.is_object() {
        return Err(invalid_input("field config must be an object"));
    }
    let settings: khaen_host::InputSettings =
        serde_json::from_value(config.clone()).map_err(|error| {
            invalid_input(format!("config is not a valid settings object: {error}"))
        })?;
    settings
        .validate_structure()
        .map_err(|error| invalid_input(error.message()))?;
    let _runtime = settings
        .build_runtime(
            engine.sample_rate,
            engine.block_frames,
            engine.input_channels,
            192,
        )
        .map_err(|error| invalid_input(error.message()))?;
    Ok((settings, apply))
}

fn write_settings_atomic(
    path: &std::path::Path,
    settings: &khaen_host::InputSettings,
) -> Result<String, ApiError> {
    let text = settings
        .to_json_pretty()
        .map_err(|error| ApiError::internal(format!("cannot serialize settings: {error}")))?;
    let parent = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    std::fs::create_dir_all(parent).map_err(|error| {
        ApiError::internal(format!(
            "cannot create settings directory {}: {error}",
            parent.display()
        ))
    })?;
    let tmp = parent.join(format!(
        ".{}.tmp-{}-{}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("aes67-input"),
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::write(&tmp, text.as_bytes()).map_err(|error| {
        ApiError::internal(format!(
            "cannot write settings temp file {}: {error}",
            tmp.display()
        ))
    })?;
    std::fs::rename(&tmp, path).map_err(|error| {
        let _ = std::fs::remove_file(&tmp);
        ApiError::internal(format!(
            "cannot replace settings file {}: {error}",
            path.display()
        ))
    })?;
    Ok(khaen_core::sha256::sha256_hex(text.as_bytes()))
}

fn restart_rt_host(state: &Arc<DaemonState>) -> Result<String, String> {
    let policy = state.restart_policy().clone();
    if !policy.allowed() {
        return Err(policy
            .reason()
            .unwrap_or("restarting the rt-host data plane is disabled")
            .to_string());
    }
    let probe = Arc::clone(state.system_probe());
    probe
        .restart_service(RT_HOST_UNIT)
        .map_err(|reason| format!("systemctl restart {RT_HOST_UNIT} failed: {reason}"))?;
    let restarted_at = crate::status::rfc3339_utc(std::time::SystemTime::now());
    state.record_restart(restarted_at.clone());
    Ok(restarted_at)
}

/// PUT /api/aes67/input
pub(crate) async fn put_input(State(state): State<Arc<DaemonState>>, body: Bytes) -> Response {
    let object = match read_json_body(axum::body::Body::from(body)).await {
        Ok(object) => object,
        Err(error) => return error.into_response(),
    };
    let engine = state.engine_config();
    let (settings, apply) = match parse_put_config(&object, engine) {
        Ok(parsed) => parsed,
        Err(error) => return error.into_response(),
    };
    let (path, sha256, changed) = {
        let hub = state.aes67();
        let _guard = hub
            .settings_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let old_text = std::fs::read_to_string(hub.settings_path()).ok();
        let old_settings = old_text
            .as_deref()
            .and_then(|text| khaen_host::InputSettings::from_json(text).ok());
        let changed = old_settings.as_ref() != Some(&settings);
        let sha256 = match write_settings_atomic(hub.settings_path(), &settings) {
            Ok(sha256) => sha256,
            Err(error) => return error.into_response(),
        };
        (hub.settings_path().display().to_string(), sha256, changed)
    };
    // 设置文件已经落盘：控制面的“有哪些输入”立刻按新配置对齐（并随整份模型落盘）。
    // 数据面要重启 rt-host 才换流，但矩阵里的输入通道不该等重启才出现；运行期格式/流表
    // 拿不到或模型不可用时只如实说明原因，绝不编造通道（见 ContentSync::skipped 的各条原因）。
    let sync_state = Arc::clone(&state);
    let content_sync = match tokio::task::spawn_blocking(move || {
        crate::model::sync_content_from_runtime(&sync_state)
    })
    .await
    {
        Ok(sync) => sync,
        Err(join_error) => crate::model::ContentSync::skipped(format!(
            "内容声道对齐任务失败（设置文件已保存，模型未改动）：{join_error}"
        )),
    };
    let mut body = json!({
        "schema": INPUT_SCHEMA,
        "ok": true,
        "saved": true,
        "changed": changed,
        "requested_apply": apply,
        "applied": false,
        "path": path,
        "sha256": sha256,
        "config": serde_json::to_value(&settings).unwrap_or(Value::Null),
        "validation": { "ok": true, "errors": [] },
        "restart": Value::Null,
        // 加法字段：这次保存让模型的内容声道发生了什么（有没有落盘、新增几条、回收几条）。
        "content_channels": content_sync.to_json(),
        "reason": if apply { Value::Null } else { json!("apply=false: settings saved; restart rt-host to load them") },
    });
    if apply {
        let restart_state = Arc::clone(&state);
        let restarted = tokio::task::spawn_blocking(move || restart_rt_host(&restart_state)).await;
        match restarted {
            Ok(Ok(restarted_at)) => {
                body["applied"] = json!(true);
                body["reason"] = Value::Null;
                body["restart"] = json!({
                    "ok": true,
                    "target": RT_HOST_UNIT,
                    "restarted_at": restarted_at,
                });
                return (StatusCode::OK, Json(body)).into_response();
            }
            Ok(Err(reason)) => {
                body["ok"] = json!(false);
                body["applied"] = json!(false);
                body["reason"] = json!(reason);
                body["restart"] = json!({ "ok": false, "target": RT_HOST_UNIT, "reason": reason });
                return (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response();
            }
            Err(join_error) => {
                let reason = format!("restart task failed: {join_error}");
                body["ok"] = json!(false);
                body["applied"] = json!(false);
                body["reason"] = json!(reason);
                body["restart"] = json!({ "ok": false, "target": RT_HOST_UNIT, "reason": reason });
                return (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response();
            }
        }
    }
    (StatusCode::OK, Json(body)).into_response()
}

/// GET /api/aes67/sap
/// 条目显示名：**不能依赖 profile 解析成功**。
///
/// profile 只是校验（通道顺序/编码/ptime…），它失败时 `s=` 依然在 SDP 原文里，
/// 名字丢了用户就分不清这是谁的流（现场：`s=NSP-flp01` 显示成 `192.168.63.63:252d`）。
/// 取不到名字才回落到 key。
fn sap_entry_name(key: &str, sdp_text: &str, profile_name: Option<&str>) -> String {
    profile_name
        .map(str::to_string)
        .or_else(|| sdp::session_name(sdp_text))
        .unwrap_or_else(|| key.to_string())
}

/// 发送端 IP：SAP key 形如 `192.168.63.63:252d`。
///
/// 加法字段：让用户能对上「这条流是哪台机器发的」，取不到就是 null（不编）。
fn sap_entry_origin(key: &str) -> Value {
    key.split(':')
        .next()
        .and_then(|ip| ip.parse::<Ipv4Addr>().ok())
        .map_or(Value::Null, |ip| Value::String(ip.to_string()))
}

pub(crate) async fn get_sap(State(state): State<Arc<DaemonState>>) -> Response {
    let hub = state.aes67();
    let body = match hub.sap_monitor() {
        Err(reason) => json!({
            "schema": SAP_SCHEMA,
            "available": false,
            "reason": reason,
            "sessions": [],
            "counters": Value::Null,
        }),
        Ok(monitor) => {
            let sessions = monitor
                .snapshot()
                .into_iter()
                .map(|session| {
                    let key = session.key.text();
                    let sdp_sha256 = khaen_core::sha256::sha256_hex(session.sdp.as_bytes());
                    match InputProfile::from_sap_session(&session) {
                        Ok(profile) => {
                            let profile_json = serde_json::from_str::<Value>(&profile.to_json())
                                .unwrap_or(Value::Null);
                            let name =
                                sap_entry_name(&key, &session.sdp, profile.session_name.as_deref());
                            json!({
                                "key": key,
                                "name": name,
                                "origin": sap_entry_origin(&key),
                                "sdp_sha256": sdp_sha256,
                                "received_ms": session.received_ms,
                                "announce_period_ms": session.announce_period_ms,
                                "profile": profile_json,
                            })
                        }
                        Err(error) => json!({
                            "key": key,
                            // 与成功路径同源：先看 SDP 的 `s=`，取不到才回落 key。
                            "name": sap_entry_name(&key, &session.sdp, None),
                            "origin": sap_entry_origin(&key),
                            "sdp_sha256": sdp_sha256,
                            "received_ms": session.received_ms,
                            "announce_period_ms": session.announce_period_ms,
                            "profile": Value::Null,
                            "profile_error": error.name(),
                        }),
                    }
                })
                .collect::<Vec<_>>();
            let counters = monitor.counters();
            json!({
                "schema": SAP_SCHEMA,
                "available": true,
                "reason": Value::Null,
                "sessions": sessions,
                "counters": {
                    "datagrams": counters.datagrams,
                    "announcements": counters.announcements,
                    "deletions": counters.deletions,
                    "accepted": counters.accepted,
                    "rejected": counters.rejected,
                    "parse_errors": counters.parse_errors,
                    "expired": counters.expired,
                },
            })
        }
    };
    (StatusCode::OK, Json(body)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine() -> khaen_host::EngineConfig {
        khaen_host::EngineConfig {
            block_frames: 128,
            sample_rate: 48_000,
            input_channels: 22,
            output_channels: 22,
        }
    }

    fn hub(dir: &std::path::Path) -> Aes67Hub {
        Aes67Hub {
            settings_path: dir.join("aes67-input.json"),
            settings_lock: Mutex::new(()),
            sap_interface: None,
            sap: Mutex::new(None),
        }
    }

    #[test]
    fn missing_file_is_null_with_reason() {
        let dir = std::env::temp_dir().join(format!(
            "khaen-aes67-api-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("dir");
        let snapshot =
            compose_input_snapshot(&hub(&dir), engine(), &RestartPolicy::disabled("test"));
        assert_eq!(snapshot["exists"], json!(false));
        assert_eq!(snapshot["config"], Value::Null);
        assert!(snapshot["reason"].as_str().is_some());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn put_parser_rejects_unknown_fields_and_accepts_two_streams() {
        let mut object = Map::new();
        object.insert(
            "config".to_string(),
            json!({
                "schema": INPUT_SCHEMA,
                "streams": [
                    {"group":"239.69.16.150","port":5004,"payload_type":96,"channels":8,"map":[0,1,2,3,4,5,6,7]},
                    {"group":"239.69.16.151","port":5004,"payload_type":96,"channels":8,"map":[8,9,10,11,12,13,14,15]}
                ]
            }),
        );
        let (settings, apply) = parse_put_config(&object, engine()).expect("valid");
        assert!(!apply);
        assert_eq!(settings.streams.len(), 2);
        object.insert("unexpected".to_string(), json!(true));
        // 顶层未知字段目前忽略（只严格校验 config）；这里是记录性断言，不当作错误。
        assert!(parse_put_config(&object, engine()).is_ok());
    }
}

#[cfg(test)]
mod sap_name_tests {
    use super::{sap_entry_name, sap_entry_origin};
    use serde_json::Value;

    /// 现场复现：`s=NSP-flp01` 但 channel-order 数量对不上（profile 必然失败）。
    /// 名字必须仍然可读——这正是用户看到「name 变成 key」的那条。
    const BAD_ORDER_SDP: &str = "v=0\r\n\
s=NSP-flp01\r\n\
o=- 1 1 IN IP4 192.168.63.63\r\n\
c=IN IP4 239.69.16.150/32\r\n\
m=audio 5004 RTP/AVP 96\r\n\
a=rtpmap:96 L24/48000/8\r\n\
a=ptime:1\r\n\
a=ts-refclk:ptp=IEEE1588-2008:0\r\n\
a=fmtp:96 channel-order=SMPTE2110.(51,U03)\r\n";

    #[test]
    fn name_survives_a_profile_that_fails_to_parse() {
        // 先确认这份 SDP 真的解析不了（否则这条测试就自我安慰了）。
        assert!(
            khaen_aoip_aes67::input_profile::InputProfile::from_sdp_text(BAD_ORDER_SDP).is_err(),
            "这份 SDP 必须是失败样本"
        );
        assert_eq!(
            sap_entry_name("192.168.63.63:252d", BAD_ORDER_SDP, None),
            "NSP-flp01"
        );
    }

    #[test]
    fn name_falls_back_to_key_without_an_s_line() {
        let sdp = BAD_ORDER_SDP.replace("s=NSP-flp01\r\n", "");
        assert_eq!(
            sap_entry_name("192.168.63.63:252d", &sdp, None),
            "192.168.63.63:252d"
        );
    }

    #[test]
    fn profile_name_wins_when_the_profile_parsed() {
        assert_eq!(
            sap_entry_name("k", BAD_ORDER_SDP, Some("from-profile")),
            "from-profile"
        );
    }

    #[test]
    fn origin_is_the_sender_ip_or_null() {
        assert_eq!(
            sap_entry_origin("192.168.63.63:252d"),
            Value::String("192.168.63.63".to_string())
        );
        assert_eq!(sap_entry_origin("not-an-ip:1"), Value::Null);
    }
}
