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
//! # GET /api/aes67/input-buffers（恒 200）
//! 逐流转出 rt-host 状态文件 `/var/lib/khaen/rt-host-status.json` 的 `input_buffers[]`：
//! mode/mode_source/target_ms/latency_frames/starting/probe/adjustments/counters/alignment。
//! 数据面只在状态文件里写这件事（控制通道的 channels_status 只有配置推导的 mode），
//! 所以本端点**只读状态文件**，不拿配置值冒充实时值；拿不到的字段一律 null + 具体原因。
//! 新鲜度窗口是 [`INPUT_BUFFERS_STALE_MS`]（不是 status 模块的 2 s）：状态文件按
//! `KHAEN_STATS_EVERY_BLOCKS`（默认 4000 块 ≈ 10.7 s）周期落盘。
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

/// 输入缓冲状态响应 schema（`GET /api/aes67/input-buffers`）。
pub const INPUT_BUFFERS_SCHEMA: &str = "khaen-aes67-input-buffers/v1";
/// PUT 回执里缓冲设置那一块的 schema。
pub const INPUT_BUFFER_SETTINGS_SCHEMA: &str = "khaen-aes67-input-buffer-settings/v1";

/// 设置文件没写 `mode` 时 rt-host 采用的**缺省**缓冲模式（T311e：默认开自适应）。
///
/// 单一事实来源是 rt-host 的 `app::DEFAULT_BUFFER_MODE`（crates/rt-host/src/main.rs）；
/// daemon 与它不在同一 crate，只能按同一契约各留一份常量，两边都有测试锁住。
pub const INPUT_BUFFER_DEFAULT_MODE: &str = "adaptive";
/// 状态文件对"输入缓冲快照"的可用窗口（毫秒）。
///
/// 为什么不是 status 模块的 [`crate::status::FRESH_MS`]（2 s）：rt-host 每
/// `KHAEN_STATS_EVERY_BLOCKS` 块（默认 4000，128 帧 @48k ≈ 10.7 s）原子写一次状态文件，
/// 2 s 窗口会把**正常**快照判成过期、让界面永远看不到数据。这里取 30 s ≈ 2.8 个写盘周期
/// （容忍一次写盘被状态写线程丢弃）。超过窗口仍如实 `available:false` + 原因：那时数据
/// 已经不是"当前缓冲状态"，不能当实时值展示。
pub const INPUT_BUFFERS_STALE_MS: u64 = 30_000;
/// 状态文件没有 `input_buffers`（旧 rt-host / 段缺失）时的原因。
const INPUT_BUFFERS_ABSENT_REASON: &str = "the rt-host status file (khaen-rt-status/v1) does not report input_buffers: the running rt-host predates the T311/T311b per-stream buffer snapshot (or wrote a partial document), so per-stream buffer state is unknown rather than empty";
/// `input_buffers` 不是数组时的原因。
const INPUT_BUFFERS_SHAPE_REASON: &str = "the rt-host status file (khaen-rt-status/v1) reports input_buffers but it is not a JSON array, so no per-stream entry can be read";
/// `input_buffers` 是空数组时的原因（不是缺数据：这路数据面确实没有 AES67 输入）。
const INPUT_BUFFERS_EMPTY_REASON: &str = "the rt-host status file (khaen-rt-status/v1) reports input_buffers as an empty array: this data plane has no AES67 input stream";
/// 状态文件不写输入来源模式时的原因。
const INPUT_MODE_ABSENT_REASON: &str = "the rt-host status file (khaen-rt-status/v1) does not report input_mode (older rt-host?): whether this data plane receives AES67 or ALSA capture is unknown";
/// `alignment` 在整条链上都没有数据来源时的兜底原因（正常由 rt-host 的 `alignment_reason` 覆盖）。
const INPUT_ALIGNMENT_ABSENT_REASON: &str = "cross-stream alignment needs per-stream SDP ts-refclk/mediaclk plus a locked PTP clock; this build reports neither, so no alignment group is invented";
/// `adjustments[].cause` 为 null 的原因（旧 rt-host / 部分记录没落这个字段）。
///
/// T311d 之后 rt-host 会写 `cause`；这句话只描述「字段不在」的诚实情况（升级前写入的
/// 状态文件、或一条被截断的记录），不是当前数据面的常态。
pub const INPUT_ADJUSTMENT_CAUSE_REASON: &str = "the rt-host status file (khaen-rt-status/v1) does not report this adjustment record's cause (underrun_raise|deficit_raise|drain_after_stable|floor_guard): the running rt-host predates the T311d adjustment-record fields (or wrote a partial record), so cause is null instead of being inferred from reason";
/// `adjustments[].deficit_frames` 为 null 的原因（同上：字段缺失，不是当前常态）。
pub const INPUT_ADJUSTMENT_DEFICIT_REASON: &str = "the rt-host status file (khaen-rt-status/v1) does not report this adjustment record's deficit_frames (the controller's late-evidence bound): the running rt-host predates the T311d adjustment-record fields (or wrote a partial record), so deficit_frames is null instead of being derived";
/// `adjustments[].floor_frames` 为 null 的原因（同上：字段缺失，不是当前常态）。
pub const INPUT_ADJUSTMENT_FLOOR_REASON: &str = "the rt-host status file (khaen-rt-status/v1) does not report this adjustment record's floor_frames (failure memory = the target at the last underrun evidence plus margin): the running rt-host predates the T311d adjustment-record fields (or wrote a partial record), so floor_frames is null instead of being guessed";
/// 数据面为什么必须重启才认缓冲设置（PUT 回执与 docs/API.md §5.6 共用同一段说明）。
pub const INPUT_BUFFER_RESTART_REASON: &str = "the buffer mode (fixed|adaptive) and latency_ms are read when rt-host builds its AES67 input bus at startup: saving the settings file does not change the running data plane, and multi-stream input hot reconfigure is not implemented (docs/API.md §5.6)";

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
        .route("/api/aes67/input-buffers", get(get_input_buffers))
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
    let (path, sha256, changed, previous) = {
        let hub = state.aes67();
        let _guard = hub
            .settings_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let old_text = std::fs::read_to_string(hub.settings_path()).ok();
        // 上一份设置文件：只用来给 changed / 每路缓冲的 changed 做对比；读不到时如实 null。
        let previous = old_text
            .as_deref()
            .and_then(|text| khaen_host::InputSettings::from_json(text).ok());
        let changed = previous.as_ref() != Some(&settings);
        let sha256 = match write_settings_atomic(hub.settings_path(), &settings) {
            Ok(sha256) => sha256,
            Err(error) => return error.into_response(),
        };
        (
            hub.settings_path().display().to_string(),
            sha256,
            changed,
            previous,
        )
    };
    // 设置文件已经落盘：控制面的“有哪些输入”立刻按新配置对齐（并随整份模型落盘）。
    // 数据面要重启 rt-host 才换流，但矩阵里的输入通道不该等重启才出现；运行期格式/流表
    // 拿不到或模型不可用时只如实说明原因，绝不编造通道（见 ContentSync::skipped 的各条原因）。
    // T472：与合并 apply/回滚/其他 model 写入共用 FLOW_LOCK——sync 读快照→探测运行期→落盘
    // 的“读-改-写”若不在锁内，可能与合并 apply 交叉并把新通道对齐结果覆盖丢失。
    // T477：guard 留在 handler 作用域，覆盖同步之后的 apply=true `restart_rt_host`；
    // 之前把它 move 进同步闭包，闭包返回即释放，重启会落在合并流程的窗口里。
    let _flow = crate::calibration::merged_rollback::lock_flow().await;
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
    // 缓冲设置回执：没改动时 restart_required=false（这次保存没有让数据面需要重启），
    // 其余情况如实 true + 原因，直到 apply=true 且真重启成功才转 false。
    let mut buffers = buffer_settings_receipt(&settings, previous.as_ref());
    if !changed {
        buffers["restart_required"] = json!(false);
        buffers["reason"] = Value::Null;
    }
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
        // 加法字段：每路缓冲设置（mode/latency_ms）写成了什么，以及数据面何时才认。
        "buffers": buffers,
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
                // 真重启成功：设置已被数据面重新读取，缓冲设置不再需要"等重启"。
                body["buffers"]["restart_required"] = json!(false);
                body["buffers"]["reason"] = Value::Null;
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

// ===== 输入缓冲 / 自适应快照（T311/T311b 的状态出口） =====
//
// 数据来源只有一处：rt-host 状态文件的 input_buffers[]。控制通道的
// channels_status.input_streams[].mode 是启动配置推导值（reconfigure.rs 由 config.adaptive
// 算出来），不是运行中的实时状态，所以本模块不拿它填 mode/target：那等于把配置冒充成实时值。

/// 逐字段缺失原因（field 是完整路径，例如 input_buffers[0].mode）。
fn missing_buffer_field(field: &str) -> String {
    format!(
        "the rt-host status file (khaen-rt-status/v1) does not report {field}, so it is null instead of being invented"
    )
}

/// 字段类型不符的原因（不静默转换：3.5 不变成 3、字符串 "8" 不变成 8）。
fn buffer_field_type(field: &str, value: &Value, expected: &str) -> String {
    let kind = match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    };
    format!("{field} is {kind} in the rt-host status file, expected {expected}, so it is null instead of being coerced")
}

/// 记一条「为什么是 null」（路径键 -> 原因）。
fn record_reason(reasons: &mut Map<String, Value>, key: &str, reason: String) {
    reasons.insert(key.to_string(), Value::String(reason));
}

/// 上游自带的 *_reason（rt-host 已经写清楚为什么 null）优先，没有才用本 daemon 生成的原因。
fn prefer_upstream_reason(
    upstream: &Map<String, Value>,
    upstream_key: &str,
    fallback: String,
) -> String {
    upstream
        .get(upstream_key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map_or(fallback, str::to_string)
}

/// 取字符串字段；缺失/类型不符给 null 并记原因。
fn take_string(
    object: &Map<String, Value>,
    key: &str,
    path: &str,
    reasons: &mut Map<String, Value>,
) -> Value {
    match object.get(key) {
        Some(Value::String(text)) => json!(text),
        Some(other) if !other.is_null() => {
            record_reason(reasons, key, buffer_field_type(path, other, "a string"));
            Value::Null
        }
        _ => {
            record_reason(reasons, key, missing_buffer_field(path));
            Value::Null
        }
    }
}

/// 取非负整数字段（负数/小数/字符串都算类型不符，不截断）。
fn take_u64(
    object: &Map<String, Value>,
    key: &str,
    path: &str,
    reasons: &mut Map<String, Value>,
) -> Value {
    match object.get(key) {
        Some(Value::Number(number)) => match number.as_u64() {
            Some(value) => json!(value),
            None => {
                record_reason(
                    reasons,
                    key,
                    buffer_field_type(
                        path,
                        &Value::Number(number.clone()),
                        "a non-negative integer",
                    ),
                );
                Value::Null
            }
        },
        Some(other) if !other.is_null() => {
            record_reason(
                reasons,
                key,
                buffer_field_type(path, other, "a non-negative integer"),
            );
            Value::Null
        }
        _ => {
            record_reason(reasons, key, missing_buffer_field(path));
            Value::Null
        }
    }
}

/// 取有限浮点字段（probe 的 min_ms 可以是负数，这里不夹）。
fn take_f64(
    object: &Map<String, Value>,
    key: &str,
    path: &str,
    reasons: &mut Map<String, Value>,
) -> Value {
    match object.get(key) {
        Some(Value::Number(number)) => match number.as_f64() {
            Some(value) if value.is_finite() => json!(value),
            _ => {
                record_reason(
                    reasons,
                    key,
                    buffer_field_type(path, &Value::Number(number.clone()), "a finite number"),
                );
                Value::Null
            }
        },
        Some(other) if !other.is_null() => {
            record_reason(
                reasons,
                key,
                buffer_field_type(path, other, "a finite number"),
            );
            Value::Null
        }
        _ => {
            record_reason(reasons, key, missing_buffer_field(path));
            Value::Null
        }
    }
}

/// 取布尔字段（字符串 "true" 不算）。
fn take_bool(
    object: &Map<String, Value>,
    key: &str,
    path: &str,
    reasons: &mut Map<String, Value>,
) -> Value {
    match object.get(key) {
        Some(Value::Bool(value)) => json!(value),
        Some(other) if !other.is_null() => {
            record_reason(reasons, key, buffer_field_type(path, other, "a boolean"));
            Value::Null
        }
        _ => {
            record_reason(reasons, key, missing_buffer_field(path));
            Value::Null
        }
    }
}

/// 值不是 null 时 *_reason 恒 null（有值就没有「为什么没有值」）；是 null 时给原因，
/// 允许上游同名 reason 覆盖（rt-host 的 probe_reason 等比通用文案具体）。
fn null_reason(
    value: &Value,
    reasons: &mut Map<String, Value>,
    key: &str,
    upstream: Option<(&Map<String, Value>, &str)>,
) -> Value {
    if !value.is_null() {
        return Value::Null;
    }
    let mut text = reasons
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("the value is null and its source did not say why")
        .to_string();
    if let Some((object, upstream_key)) = upstream {
        text = prefer_upstream_reason(object, upstream_key, text);
    }
    record_reason(reasons, key, text.clone());
    json!(text)
}

/// 把若干条字段原因合成一句（probe 的三个子字段同时不可读时）。
fn join_reasons(reasons: &Map<String, Value>) -> String {
    let mut parts: Vec<&str> = reasons.values().filter_map(Value::as_str).collect();
    parts.sort_unstable();
    parts.join("; ")
}

/// 调整记录的某个「为什么调」字段为 null 的原因。
///
/// 字段本身缺失（旧 rt-host 没落这个字段）用稳定原因 `absent`；字段在但值不可用
/// （空串 / 类型不符）用 `take_*` 已经记下的那句具体原因，并把同一句话写回 reasons
/// 映射——这样 `streams[].reasons` 与 `adjustments[].*_reason` 说的是同一件事。
fn adjustment_null_reason(
    object: &Map<String, Value>,
    key: &str,
    reasons: &mut Map<String, Value>,
    absent: &str,
) -> String {
    let text = match object.get(key) {
        None | Some(Value::Null) => absent.to_string(),
        Some(_) => reasons
            .get(key)
            .and_then(Value::as_str)
            .map_or_else(|| absent.to_string(), str::to_string),
    };
    record_reason(reasons, key, text.clone());
    text
}

/// 调整记录的控制器原因：只认非空字符串。
///
/// 不校验四种枚举值（`underrun_raise`/`deficit_raise`/`drain_after_stable`/
/// `floor_guard`）：枚举契约属于 rt-host 的 `AdaptiveCause::as_str`，这里只做类型判断；
/// 未知字符串原样透传，读方（webui）对未知 cause 会原样显示而不是猜。
fn take_adjustment_cause(
    object: &Map<String, Value>,
    path: &str,
    reasons: &mut Map<String, Value>,
) -> (Value, Value) {
    let cause = take_string(object, "cause", path, reasons);
    let cause = match cause.as_str() {
        Some("") => {
            record_reason(
                reasons,
                "cause",
                format!(
                    "{path} is an empty string in the rt-host status file, expected underrun_raise|deficit_raise|drain_after_stable|floor_guard, so cause is null instead of being guessed"
                ),
            );
            Value::Null
        }
        _ => cause,
    };
    let reason = if cause.is_null() {
        json!(prefer_upstream_reason(
            object,
            "cause_reason",
            adjustment_null_reason(object, "cause", reasons, INPUT_ADJUSTMENT_CAUSE_REASON),
        ))
    } else {
        Value::Null
    };
    (cause, reason)
}

/// 调整记录的帧数字段（deficit_frames / floor_frames）：只认非负整数
/// （负数 / 小数 / 字符串都算类型不符，不截断、不取整）。
///
/// 返回 (值, `*_reason`)；原因规则同 [take_adjustment_cause]。
fn take_adjustment_frames(
    object: &Map<String, Value>,
    key: &str,
    path: &str,
    absent: &str,
    reasons: &mut Map<String, Value>,
) -> (Value, Value) {
    let value = take_u64(object, key, path, reasons);
    let reason = if value.is_null() {
        json!(prefer_upstream_reason(
            object,
            &format!("{key}_reason"),
            adjustment_null_reason(object, key, reasons, absent),
        ))
    } else {
        Value::Null
    };
    (value, reason)
}

/// 一次自适应调整 -> JSON。
///
/// cause / deficit_frames / floor_frames 由 rt-host 的 write_status_file 落盘（T311d）：
/// 有真值原样透传；旧 rt-host（或部分记录）没有这三项时仍给 null + 具体原因，
/// **不从 reason 反推 cause、不把缺口/下限算出来**。
fn adjustment_json(
    record: &Value,
    stream_index: usize,
    record_index: usize,
    reasons: &mut Map<String, Value>,
) -> Value {
    let Some(object) = record.as_object() else {
        let path = format!("input_buffers[{stream_index}].adjustments[{record_index}]");
        record_reason(
            reasons,
            &format!("adjustments[{record_index}]"),
            buffer_field_type(&path, record, "an object"),
        );
        return json!({
            "before_frames": Value::Null,
            "after_frames": Value::Null,
            "reason": Value::Null,
            "at_ns": Value::Null,
            "cause": Value::Null,
            "cause_reason": INPUT_ADJUSTMENT_CAUSE_REASON,
            "deficit_frames": Value::Null,
            "deficit_frames_reason": INPUT_ADJUSTMENT_DEFICIT_REASON,
            "floor_frames": Value::Null,
            "floor_frames_reason": INPUT_ADJUSTMENT_FLOOR_REASON,
        });
    };
    let root = format!("input_buffers[{stream_index}].adjustments[{record_index}]");
    let before_frames = take_u64(
        object,
        "before_frames",
        &format!("{root}.before_frames"),
        reasons,
    );
    let after_frames = take_u64(
        object,
        "after_frames",
        &format!("{root}.after_frames"),
        reasons,
    );
    let reason = take_string(object, "reason", &format!("{root}.reason"), reasons);
    let at_ns = take_u64(object, "at_ns", &format!("{root}.at_ns"), reasons);
    // 「为什么调」三列（T311d）：rt-host 现在会落盘，读到真值就原样透传。
    let (cause, cause_reason) = take_adjustment_cause(object, &format!("{root}.cause"), reasons);
    let (deficit_frames, deficit_frames_reason) = take_adjustment_frames(
        object,
        "deficit_frames",
        &format!("{root}.deficit_frames"),
        INPUT_ADJUSTMENT_DEFICIT_REASON,
        reasons,
    );
    let (floor_frames, floor_frames_reason) = take_adjustment_frames(
        object,
        "floor_frames",
        &format!("{root}.floor_frames"),
        INPUT_ADJUSTMENT_FLOOR_REASON,
        reasons,
    );
    json!({
        "before_frames": before_frames,
        "after_frames": after_frames,
        "reason": reason,
        "at_ns": at_ns,
        "cause": cause,
        "cause_reason": cause_reason,
        "deficit_frames": deficit_frames,
        "deficit_frames_reason": deficit_frames_reason,
        "floor_frames": floor_frames,
        "floor_frames_reason": floor_frames_reason,
    })
}

/// 一路输入缓冲 -> JSON（字段名/类型与 rt-host 状态文件的 input_buffers[] 同形）。
///
/// 加法：每个可空字段旁边多一个 *_reason 写明这个 null 为什么是 null（上游没报 / 类型不符 /
/// 这条链上根本没有这个数据），rt-host 自带的 reason 优先。整条流的逐字段原因另放在
/// reasons 映射里（路径 -> 原因），方便一次看全。
fn input_buffer_json(stream: &Map<String, Value>, index: usize) -> Value {
    let mut reasons: Map<String, Value> = Map::new();
    let root = format!("input_buffers[{index}]");

    let stream_id = take_string(
        stream,
        "stream_id",
        &format!("{root}.stream_id"),
        &mut reasons,
    );
    let stream_id_reason = null_reason(
        &stream_id,
        &mut reasons,
        "stream_id",
        Some((stream, "stream_id_reason")),
    );

    // mode 只认 fixed|adaptive：别的字符串按类型不符处理（不猜 fixed）。
    let mode = take_string(stream, "mode", &format!("{root}.mode"), &mut reasons);
    let mode_text = mode.as_str().map(str::to_string);
    let mode = match mode_text.as_deref() {
        Some("fixed") | Some("adaptive") => mode,
        Some(other) => {
            record_reason(
                &mut reasons,
                "mode",
                format!(
                    "{root}.mode is {other:?} in the rt-host status file, expected \"fixed\" or \"adaptive\"; the buffer mode is null instead of being guessed"
                ),
            );
            Value::Null
        }
        None => mode,
    };
    let mode_reason = null_reason(&mode, &mut reasons, "mode", None);

    let mode_source = take_string(
        stream,
        "mode_source",
        &format!("{root}.mode_source"),
        &mut reasons,
    );
    let mode_source_text = mode_source.as_str().map(str::to_string);
    let mode_source = match mode_source_text.as_deref() {
        Some("default") | Some("config") => mode_source,
        Some(other) => {
            record_reason(
                &mut reasons,
                "mode_source",
                format!(
                    "{root}.mode_source is {other:?} in the rt-host status file, expected \"default\" or \"config\""
                ),
            );
            Value::Null
        }
        None => mode_source,
    };
    let mode_source_reason = null_reason(&mode_source, &mut reasons, "mode_source", None);

    let target_ms = take_f64(
        stream,
        "target_ms",
        &format!("{root}.target_ms"),
        &mut reasons,
    );
    let target_ms_reason = null_reason(&target_ms, &mut reasons, "target_ms", None);
    let latency_frames = take_u64(
        stream,
        "latency_frames",
        &format!("{root}.latency_frames"),
        &mut reasons,
    );
    let latency_frames_reason = null_reason(&latency_frames, &mut reasons, "latency_frames", None);
    let starting = take_bool(
        stream,
        "starting",
        &format!("{root}.starting"),
        &mut reasons,
    );
    let starting_reason = null_reason(&starting, &mut reasons, "starting", None);

    // probe：{min_ms,max_ms,samples}；rt-host 的 probe_reason 比通用文案具体，优先用它。
    let (probe, probe_reason) = match stream.get("probe") {
        Some(Value::Object(peek)) => {
            let mut inner = Map::new();
            let min_ms = take_f64(peek, "min_ms", &format!("{root}.probe.min_ms"), &mut inner);
            let max_ms = take_f64(peek, "max_ms", &format!("{root}.probe.max_ms"), &mut inner);
            let samples = take_u64(
                peek,
                "samples",
                &format!("{root}.probe.samples"),
                &mut inner,
            );
            if inner.is_empty() {
                (
                    json!({ "min_ms": min_ms, "max_ms": max_ms, "samples": samples }),
                    Value::Null,
                )
            } else {
                let reason = prefer_upstream_reason(stream, "probe_reason", join_reasons(&inner));
                record_reason(&mut reasons, "probe", reason.clone());
                (Value::Null, json!(reason))
            }
        }
        other => {
            let fallback = match other {
                None | Some(Value::Null) => missing_buffer_field(&format!("{root}.probe")),
                Some(value) => buffer_field_type(
                    &format!("{root}.probe"),
                    value,
                    "an object {min_ms,max_ms,samples}",
                ),
            };
            let reason = prefer_upstream_reason(stream, "probe_reason", fallback);
            record_reason(&mut reasons, "probe", reason.clone());
            (Value::Null, json!(reason))
        }
    };

    // alignment：上游现在恒 null + alignment_reason；将来给了对象就原样透传（不重算）。
    let alignment = match stream.get("alignment") {
        Some(Value::Null) | None => Value::Null,
        Some(value) => value.clone(),
    };
    let alignment_reason = if alignment.is_null() {
        json!(prefer_upstream_reason(
            stream,
            "alignment_reason",
            INPUT_ALIGNMENT_ABSENT_REASON.to_string(),
        ))
    } else {
        Value::Null
    };

    let adjustments_count = take_u64(
        stream,
        "adjustments_count",
        &format!("{root}.adjustments_count"),
        &mut reasons,
    );
    let adjustments_count_reason =
        null_reason(&adjustments_count, &mut reasons, "adjustments_count", None);
    let (adjustments, adjustments_reason) = match stream.get("adjustments") {
        Some(Value::Array(items)) => (
            Value::Array(
                items
                    .iter()
                    .enumerate()
                    .map(|(record_index, item)| {
                        adjustment_json(item, index, record_index, &mut reasons)
                    })
                    .collect(),
            ),
            Value::Null,
        ),
        other => {
            let fallback = match other {
                None | Some(Value::Null) => missing_buffer_field(&format!("{root}.adjustments")),
                Some(value) => buffer_field_type(
                    &format!("{root}.adjustments"),
                    value,
                    "an array of adjustment records",
                ),
            };
            let reason = prefer_upstream_reason(stream, "adjustments_reason", fallback);
            record_reason(&mut reasons, "adjustments", reason.clone());
            (Value::Null, json!(reason))
        }
    };

    // counters：underruns 是累计真值；not_due/skips 这条链上不存在（host 恒 null + 原因），
    // underruns_after_decrease 只在自适应下调之后才有意义。
    let (counters, counters_reason) = match stream.get("counters") {
        Some(Value::Object(counters)) => {
            let mut inner = Map::new();
            let underruns = take_u64(
                counters,
                "underruns",
                &format!("{root}.counters.underruns"),
                &mut inner,
            );
            let underruns_reason = null_reason(&underruns, &mut inner, "underruns", None);
            let underruns_after_decrease = take_u64(
                counters,
                "underruns_after_decrease",
                &format!("{root}.counters.underruns_after_decrease"),
                &mut inner,
            );
            let underruns_after_decrease_reason = null_reason(
                &underruns_after_decrease,
                &mut inner,
                "underruns_after_decrease",
                Some((counters, "underruns_after_decrease_reason")),
            );
            let not_due = take_u64(
                counters,
                "not_due",
                &format!("{root}.counters.not_due"),
                &mut inner,
            );
            let not_due_reason = null_reason(
                &not_due,
                &mut inner,
                "not_due",
                Some((counters, "not_due_reason")),
            );
            let skips = take_u64(
                counters,
                "skips",
                &format!("{root}.counters.skips"),
                &mut inner,
            );
            let skips_reason = null_reason(
                &skips,
                &mut inner,
                "skips",
                Some((counters, "skips_reason")),
            );
            (
                json!({
                    "underruns": underruns,
                    "underruns_reason": underruns_reason,
                    "underruns_after_decrease": underruns_after_decrease,
                    "underruns_after_decrease_reason": underruns_after_decrease_reason,
                    "not_due": not_due,
                    "not_due_reason": not_due_reason,
                    "skips": skips,
                    "skips_reason": skips_reason,
                }),
                Value::Null,
            )
        }
        other => {
            let reason = match other {
                None | Some(Value::Null) => missing_buffer_field(&format!("{root}.counters")),
                Some(value) => {
                    buffer_field_type(&format!("{root}.counters"), value, "an object of counters")
                }
            };
            (Value::Null, json!(reason))
        }
    };

    json!({
        "stream_id": stream_id,
        "stream_id_reason": stream_id_reason,
        "mode": mode,
        "mode_reason": mode_reason,
        "mode_source": mode_source,
        "mode_source_reason": mode_source_reason,
        "target_ms": target_ms,
        "target_ms_reason": target_ms_reason,
        "latency_frames": latency_frames,
        "latency_frames_reason": latency_frames_reason,
        "starting": starting,
        "starting_reason": starting_reason,
        "probe": probe,
        "probe_reason": probe_reason,
        "alignment": alignment,
        "alignment_reason": alignment_reason,
        "adjustments": adjustments,
        "adjustments_reason": adjustments_reason,
        "adjustments_count": adjustments_count,
        "adjustments_count_reason": adjustments_count_reason,
        "counters": counters,
        "counters_reason": counters_reason,
        "reasons": Value::Object(reasons),
    })
}

/// 不可用时的统一响应体（schema 完整、available=false + 原因，不编流表）。
fn unavailable_input_buffers(
    path_text: &str,
    status_at: &Value,
    status_age_ms: &Value,
    reason: &str,
) -> Value {
    let mut reasons = Map::new();
    reasons.insert("streams".to_string(), json!(reason));
    input_buffers_body(
        path_text,
        status_at,
        status_age_ms,
        Value::Null,
        false,
        json!(reason),
        Value::Null,
        Vec::new(),
        reasons,
    )
}

/// 组装 GET /api/aes67/input-buffers 的响应体（纯函数；now 由调用方给，便于覆盖过期路径）。
fn compose_input_buffers(status_file: &std::path::Path, now: std::time::SystemTime) -> Value {
    let file = crate::status::read_rt_status_with_window(status_file, now, INPUT_BUFFERS_STALE_MS);
    let path_text = status_file.display().to_string();
    let status_at = file.mtime().map_or(Value::Null, |mtime| {
        Value::String(crate::status::rfc3339_utc(mtime))
    });
    let status_age_ms = file.age_ms().map_or(Value::Null, |age| json!(age));

    if let crate::status::RtFile::Fresh { document, .. } = &file {
        let mut reasons = Map::new();
        let input_mode = match document.get("input_mode") {
            Some(Value::String(mode)) => json!(mode),
            _ => {
                reasons.insert("input_mode".to_string(), json!(INPUT_MODE_ABSENT_REASON));
                Value::Null
            }
        };
        match document.get("input_buffers") {
            Some(Value::Array(items)) => {
                let streams = items
                    .iter()
                    .enumerate()
                    .map(|(index, item)| match item {
                        Value::Object(stream) => input_buffer_json(stream, index),
                        // 非对象项是坏文件边界：各字段都不可读，沿用逐字段「没有报」原因，
                        // 不给它第二套形状（读方拿到的仍是同样的 null 语义）。
                        _ => input_buffer_json(&Map::new(), index),
                    })
                    .collect::<Vec<_>>();
                let streams_reason = if streams.is_empty() {
                    json!(INPUT_BUFFERS_EMPTY_REASON)
                } else {
                    Value::Null
                };
                input_buffers_body(
                    &path_text,
                    &status_at,
                    &status_age_ms,
                    input_mode,
                    true,
                    Value::Null,
                    streams_reason,
                    streams,
                    reasons,
                )
            }
            Some(_) => unavailable_input_buffers(
                &path_text,
                &status_at,
                &status_age_ms,
                INPUT_BUFFERS_SHAPE_REASON,
            ),
            None => unavailable_input_buffers(
                &path_text,
                &status_at,
                &status_age_ms,
                INPUT_BUFFERS_ABSENT_REASON,
            ),
        }
    } else {
        let reason = file.unavailable_reason().map_or_else(
            || format!("rt-host status file {path_text} is not available"),
            str::to_string,
        );
        unavailable_input_buffers(&path_text, &status_at, &status_age_ms, &reason)
    }
}

/// 响应骨架：正常/降级两条路径共用，保证字段集完全一致。
#[allow(clippy::too_many_arguments)]
fn input_buffers_body(
    path_text: &str,
    status_at: &Value,
    status_age_ms: &Value,
    input_mode: Value,
    available: bool,
    reason: Value,
    streams_reason: Value,
    streams: Vec<Value>,
    reasons: Map<String, Value>,
) -> Value {
    json!({
        "schema": INPUT_BUFFERS_SCHEMA,
        "available": available,
        "source": "rt-host status file",
        "path": path_text,
        "status_at": status_at,
        "status_age_ms": status_age_ms,
        "stale_after_ms": INPUT_BUFFERS_STALE_MS,
        "input_mode": input_mode,
        "reason": reason,
        "streams_reason": streams_reason,
        "streams": streams,
        "reasons": Value::Object(reasons),
    })
}

/// 聚合任务 panic 时的兜底体（字段集完整、available=false + 原因，仍然 200）。
fn degraded_input_buffers(reason: &str) -> Value {
    unavailable_input_buffers("", &Value::Null, &Value::Null, reason)
}

/// GET /api/aes67/input-buffers（恒 200）。
pub(crate) async fn get_input_buffers(State(state): State<Arc<DaemonState>>) -> Response {
    let path = state.rt_status_file().to_path_buf();
    let body = match tokio::task::spawn_blocking(move || {
        compose_input_buffers(&path, std::time::SystemTime::now())
    })
    .await
    {
        Ok(body) => body,
        Err(join_error) => degraded_input_buffers(&format!(
            "input buffer aggregation task failed: {join_error}"
        )),
    };
    (StatusCode::OK, Json(body)).into_response()
}

/// PUT 回执的加法块：这次保存把每路的缓冲设置写成了什么，以及数据面何时才认。
///
/// 为什么单独一块：mode/latency_ms 是 rt-host 启动期装配输入总线时读的设置文件字段，保存文件
/// 不会改变运行中的数据面（多流输入热重配未实现）。与 applied 分开，UI 才不会把「文件已写」
/// 显示成「已生效」。
fn buffer_settings_receipt(
    settings: &khaen_host::InputSettings,
    previous: Option<&khaen_host::InputSettings>,
) -> Value {
    let streams = settings
        .streams
        .iter()
        .enumerate()
        .map(|(index, stream)| {
            let old = previous.and_then(|old| old.streams.get(index));
            // 缺省 mode 的语义由 rt-host 的设置映射定：没写 mode ⇒ adaptive（T311e）。
            // 回执必须与 rt-host 同口径，否则"保存成了什么"会骗人（旧口径 fixed 已作废）。
            let mode = stream.mode.as_deref().unwrap_or(INPUT_BUFFER_DEFAULT_MODE);
            let mode_source = if stream.mode.is_some() {
                "config"
            } else {
                "default"
            };
            // changed 只能是「相对上一份设置文件」的结论；上一份拿不到时如实 null（不猜）。
            // 两边都按**生效值**比较：上一份没写 mode（缺省 adaptive）与这一份显式写
            // "adaptive" 是同一个模式，不能报成"改了"。
            let (mode_changed, latency_changed) = match old {
                Some(old) => (
                    Value::Bool(old.mode.as_deref().unwrap_or(INPUT_BUFFER_DEFAULT_MODE) != mode),
                    Value::Bool(old.latency_ms != stream.latency_ms),
                ),
                None => (Value::Null, Value::Null),
            };
            json!({
                "index": index,
                "group": stream.group,
                "port": stream.port,
                "name": stream.name,
                "mode": mode,
                "mode_source": mode_source,
                "latency_ms": stream.latency_ms.map_or(Value::Null, |ms| json!(ms)),
                "jitter_frames": stream.jitter_frames.map_or(Value::Null, |frames| json!(frames)),
                "changed": {
                    "mode": mode_changed,
                    "latency_ms": latency_changed,
                },
            })
        })
        .collect::<Vec<_>>();
    json!({
        "schema": INPUT_BUFFER_SETTINGS_SCHEMA,
        "applies_at": "rt-host restart",
        "restart_required": true,
        "reason": INPUT_BUFFER_RESTART_REASON,
        "streams": streams,
    })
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

    /* ---------------------------------------------- 输入缓冲 / 自适应快照 */

    /// 临时目录（Drop 不清理：测试进程结束由系统回收，路径唯一不冲突）。
    fn buffer_temp_dir(tag: &str) -> std::path::PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "khaen-aes67-buffers-{}-{tag}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    /// 写一份 rt-host 状态文件并返回路径（内容与 crates/rt-host write_status_file 同形）。
    fn write_status(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
        let path = dir.join("rt-host-status.json");
        std::fs::write(&path, body).expect("write status file");
        path
    }

    const STATUS_WITH_BUFFERS: &str = r#"{
        "schema": "khaen-rt-status/v1",
        "input_mode": "aes67",
        "input_buffers": [
            {
                "stream_id": "239.69.16.150:5004",
                "stream_id_reason": null,
                "mode": "adaptive",
                "mode_source": "config",
                "target_ms": 4.0,
                "latency_frames": 192,
                "starting": false,
                "probe": {"min_ms": -0.5, "max_ms": 1.25, "samples": 42},
                "probe_reason": null,
                "alignment": null,
                "alignment_reason": "PTP is NOT_WIRED in this build",
                "adjustments": [
                    {"before_frames": 192, "after_frames": 448, "reason": "raise",
                     "cause": "underrun_raise", "deficit_frames": 384, "floor_frames": 448,
                     "at_ns": 3000000000},
                    {"before_frames": 448, "after_frames": 512, "reason": "raise",
                     "cause": "deficit_raise", "deficit_frames": 512, "floor_frames": 448,
                     "at_ns": 9000000000}
                ],
                "adjustments_count": 2,
                "adjustments_reason": null,
                "counters": {
                    "not_due": null,
                    "not_due_reason": "the host production ring has no NotDue status",
                    "skips": null,
                    "skips_reason": "no skipped setpoint on this path",
                    "underruns": 3,
                    "underruns_after_decrease": 2,
                    "underruns_after_decrease_reason": null
                }
            },
            {
                "stream_id": "239.69.16.151:5004",
                "mode": "fixed",
                "mode_source": "default",
                "target_ms": 4.0,
                "latency_frames": 192,
                "starting": false,
                "probe": null,
                "probe_reason": "no probe window yet",
                "alignment": null,
                "alignment_reason": "PTP is NOT_WIRED in this build",
                "adjustments": [],
                "adjustments_count": 0,
                "counters": {"underruns": 0}
            }
        ]
    }"#;

    #[test]
    fn input_buffers_without_status_file_is_null_with_reason() {
        let dir = buffer_temp_dir("missing");
        let path = dir.join("rt-host-status.json");
        let body = compose_input_buffers(&path, std::time::SystemTime::now());
        assert_eq!(body["schema"], json!(INPUT_BUFFERS_SCHEMA));
        assert_eq!(body["available"], json!(false));
        assert_eq!(body["streams"], json!([]));
        assert_eq!(
            body["status_age_ms"],
            Value::Null,
            "拿不到 mtime 时 age 必须是 null"
        );
        assert_eq!(body["input_mode"], Value::Null);
        let reason = body["reason"]
            .as_str()
            .expect("missing file must carry a reason");
        assert!(
            reason.contains("is not available"),
            "原因必须点明取数路径不可用: {reason}"
        );
        // 不编数值：降级体里没有任何"0 次调整/0 ms"。
        assert!(body["reasons"]["streams"].as_str().is_some());
    }

    #[test]
    fn input_buffers_adaptive_stream_maps_probe_adjustments_and_counters() {
        let dir = buffer_temp_dir("adaptive");
        let path = write_status(&dir, STATUS_WITH_BUFFERS);
        let body = compose_input_buffers(&path, std::time::SystemTime::now());
        assert_eq!(body["available"], json!(true));
        assert_eq!(body["input_mode"], json!("aes67"));
        assert!(body["reason"].is_null());
        let streams = body["streams"].as_array().expect("streams array");
        assert_eq!(streams.len(), 2);

        let adaptive = &streams[0];
        assert_eq!(adaptive["stream_id"], json!("239.69.16.150:5004"));
        assert_eq!(adaptive["mode"], json!("adaptive"));
        assert_eq!(adaptive["mode_source"], json!("config"));
        assert_eq!(adaptive["target_ms"], json!(4.0));
        assert_eq!(adaptive["latency_frames"], json!(192));
        assert_eq!(adaptive["starting"], json!(false));
        assert!(adaptive["mode_reason"].is_null());
        // probe 真值透传
        assert_eq!(adaptive["probe"]["min_ms"], json!(-0.5));
        assert_eq!(adaptive["probe"]["max_ms"], json!(1.25));
        assert_eq!(adaptive["probe"]["samples"], json!(42));
        assert!(adaptive["probe_reason"].is_null());
        // 调整记录：before/after/reason/cause/deficit/floor/at_ns 全是真值（T311d 起
        // rt-host 落盘这三列），有值的地方 *_reason 必须是 null（有值就没有「为什么没有值」）。
        assert_eq!(adaptive["adjustments_count"], json!(2));
        assert!(adaptive["adjustments_reason"].is_null());
        let first = &adaptive["adjustments"][0];
        assert_eq!(first["before_frames"], json!(192));
        assert_eq!(first["after_frames"], json!(448));
        assert_eq!(first["reason"], json!("raise"));
        assert_eq!(first["at_ns"], json!(3_000_000_000u64));
        assert_eq!(first["cause"], json!("underrun_raise"));
        assert!(first["cause_reason"].is_null());
        assert_eq!(first["deficit_frames"], json!(384));
        assert!(first["deficit_frames_reason"].is_null());
        assert_eq!(first["floor_frames"], json!(448));
        assert!(first["floor_frames_reason"].is_null());
        // 第二条记录带着自己的 cause（不是复制第一条的）。
        let second = &adaptive["adjustments"][1];
        assert_eq!(second["before_frames"], json!(448));
        assert_eq!(second["after_frames"], json!(512));
        assert_eq!(second["cause"], json!("deficit_raise"));
        assert_eq!(second["deficit_frames"], json!(512));
        assert_eq!(second["floor_frames"], json!(448));
        assert!(second["cause_reason"].is_null());
        // 有真值的字段不进 reasons 映射（reasons 只回答「哪些字段为什么是 null」）。
        assert!(adaptive["reasons"].get("cause").is_none());
        // counters：underruns 真值；not_due/skips 透传上游原因，不填 0
        assert_eq!(adaptive["counters"]["underruns"], json!(3));
        assert_eq!(adaptive["counters"]["underruns_after_decrease"], json!(2));
        assert_eq!(adaptive["counters"]["not_due"], Value::Null);
        assert_eq!(
            adaptive["counters"]["not_due_reason"],
            json!("the host production ring has no NotDue status")
        );
        assert_eq!(adaptive["counters"]["skips"], Value::Null);
        // alignment：null + rt-host 自己的原因
        assert_eq!(adaptive["alignment"], Value::Null);
        assert_eq!(
            adaptive["alignment_reason"],
            json!("PTP is NOT_WIRED in this build")
        );

        // fixed 流：probe null 但有原因；没有调整记录是事实（空数组），不是"未知"。
        let fixed = &streams[1];
        assert_eq!(fixed["mode"], json!("fixed"));
        assert_eq!(fixed["mode_source"], json!("default"));
        assert_eq!(fixed["probe"], Value::Null);
        assert_eq!(fixed["probe_reason"], json!("no probe window yet"));
        assert_eq!(fixed["adjustments"], json!([]));
        assert_eq!(fixed["adjustments_count"], json!(0));
        assert!(fixed["adjustments_reason"].is_null());
        // 缺字段（这里没给 mode_reason 之类）不会让整条流消失，缺的字段单独给原因。
        assert!(fixed["reasons"].is_object());
    }

    /// 旧 rt-host（T311d 之前）只落 before/after/reason/at_ns：三列必须是 null + 稳定原因，
    /// 不许从 reason 反推 cause，也不许把 deficit/floor 算成 0。
    #[test]
    fn adjustments_without_cause_fields_are_null_with_reason() {
        let dir = buffer_temp_dir("old-rt-host");
        let mut old: Value = serde_json::from_str(STATUS_WITH_BUFFERS).expect("status fixture");
        for record in old["input_buffers"][0]["adjustments"]
            .as_array_mut()
            .expect("adjustments array")
        {
            let object = record.as_object_mut().expect("record object");
            object.remove("cause");
            object.remove("deficit_frames");
            object.remove("floor_frames");
        }
        let path = write_status(&dir, &serde_json::to_string(&old).expect("json"));
        let body = compose_input_buffers(&path, std::time::SystemTime::now());

        let first = &body["streams"][0]["adjustments"][0];
        assert_eq!(first["cause"], Value::Null);
        assert_eq!(first["cause_reason"], json!(INPUT_ADJUSTMENT_CAUSE_REASON));
        assert_eq!(first["deficit_frames"], Value::Null);
        assert_eq!(
            first["deficit_frames_reason"],
            json!(INPUT_ADJUSTMENT_DEFICIT_REASON)
        );
        assert_eq!(first["floor_frames"], Value::Null);
        assert_eq!(
            first["floor_frames_reason"],
            json!(INPUT_ADJUSTMENT_FLOOR_REASON)
        );
        // 字段缺失只影响它自己：有真值的字段照给。
        assert_eq!(first["before_frames"], json!(192));
        assert_eq!(first["reason"], json!("raise"));
        // 原因同时进 reasons 映射（键是字段名），读方一次能看全。
        assert!(body["streams"][0]["reasons"]["cause"]
            .as_str()
            .is_some_and(|reason| reason.contains("predates")));
    }

    /// 字段在但值不可用（类型不符 / 空串）：null + 具体原因，且不能冒充成「旧 rt-host」。
    #[test]
    fn adjustments_with_unusable_cause_fields_are_null_with_type_reason() {
        let dir = buffer_temp_dir("bad-adjustment-fields");
        let mut broken: Value = serde_json::from_str(STATUS_WITH_BUFFERS).expect("status fixture");
        let records = broken["input_buffers"][0]["adjustments"]
            .as_array_mut()
            .expect("adjustments array");
        records[0]["cause"] = json!(42);
        records[0]["deficit_frames"] = json!(-1);
        records[0]["floor_frames"] = json!(3.5);
        records[1]["cause"] = json!("");
        let path = write_status(&dir, &serde_json::to_string(&broken).expect("json"));
        let body = compose_input_buffers(&path, std::time::SystemTime::now());

        let first = &body["streams"][0]["adjustments"][0];
        assert_eq!(first["cause"], Value::Null);
        let cause_reason = first["cause_reason"].as_str().expect("cause reason");
        assert!(cause_reason.contains("expected a string"), "{cause_reason}");
        assert!(
            !cause_reason.contains("predates"),
            "类型不符不能说成旧 rt-host: {cause_reason}"
        );
        for field in ["deficit_frames", "floor_frames"] {
            assert_eq!(first[field], Value::Null, "{field}");
            let key = format!("{field}_reason");
            let reason = first[key.as_str()].as_str().expect("frame reason");
            assert!(
                reason.contains("non-negative integer"),
                "{field} 的原因必须点明类型要求: {reason}"
            );
        }

        // 空串不是「没落盘」：借旧 rt-host 的文案就是编原因。
        let second = &body["streams"][0]["adjustments"][1];
        assert_eq!(second["cause"], Value::Null);
        let empty_reason = second["cause_reason"].as_str().expect("cause reason");
        assert!(empty_reason.contains("empty string"), "{empty_reason}");
        assert!(!empty_reason.contains("predates"), "{empty_reason}");
    }

    #[test]
    fn input_buffers_stale_status_file_is_unavailable_with_real_age() {
        let dir = buffer_temp_dir("stale");
        let path = write_status(&dir, STATUS_WITH_BUFFERS);
        // 窗口是 INPUT_BUFFERS_STALE_MS；用未来的 now 模拟"文件 31 s 没更新"。
        let now = std::time::SystemTime::now()
            + std::time::Duration::from_millis(INPUT_BUFFERS_STALE_MS + 1_000);
        let body = compose_input_buffers(&path, now);
        assert_eq!(body["available"], json!(false));
        assert_eq!(body["streams"], json!([]));
        assert_eq!(
            body["stale_after_ms"],
            json!(INPUT_BUFFERS_STALE_MS),
            "窗口必须如实上报，UI 才能解释为什么不可用"
        );
        let age = body["status_age_ms"].as_u64().expect("age 是真实值");
        assert!(age >= INPUT_BUFFERS_STALE_MS, "age 必须是真的年龄: {age}");
        let reason = body["reason"].as_str().expect("stale reason");
        assert!(reason.contains("stale"), "原因必须说清是过期: {reason}");
    }

    #[test]
    fn input_buffers_without_the_section_is_unavailable_not_empty() {
        let dir = buffer_temp_dir("absent");
        let path = write_status(
            &dir,
            r#"{"schema":"khaen-rt-status/v1","input_mode":"alsa_capture"}"#,
        );
        let body = compose_input_buffers(&path, std::time::SystemTime::now());
        assert_eq!(body["available"], json!(false));
        assert_eq!(body["streams"], json!([]));
        let reason = body["reason"].as_str().expect("reason");
        assert!(
            reason.contains("does not report input_buffers"),
            "旧 rt-host 缺段必须说清是缺段而不是空: {reason}"
        );
    }

    #[test]
    fn input_buffers_wrong_types_are_null_with_specific_reasons() {
        let dir = buffer_temp_dir("types");
        let path = write_status(
            &dir,
            r#"{
                "schema": "khaen-rt-status/v1",
                "input_mode": "aes67",
                "input_buffers": [
                    {"stream_id": 7, "mode": "bogus", "target_ms": "4", "latency_frames": 3.5,
                     "probe": {"min_ms": "x"}, "counters": {"underruns": "many"}}
                ]
            }"#,
        );
        let body = compose_input_buffers(&path, std::time::SystemTime::now());
        let stream = &body["streams"][0];
        assert_eq!(stream["stream_id"], Value::Null);
        assert!(stream["stream_id_reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("stream_id")));
        assert_eq!(stream["mode"], Value::Null);
        assert!(
            stream["mode_reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("expected \"fixed\" or \"adaptive\"")),
            "未知 mode 不许当成 fixed: {}",
            stream["mode_reason"]
        );
        assert_eq!(stream["target_ms"], Value::Null);
        assert!(stream["target_ms_reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("expected a finite number")));
        assert_eq!(stream["latency_frames"], Value::Null, "3.5 不是整数帧");
        assert_eq!(stream["probe"], Value::Null);
        assert!(stream["probe_reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("probe")));
        assert_eq!(stream["counters"]["underruns"], Value::Null);
        // 逐字段原因映射里能查到具体路径。
        let reasons = stream["reasons"].as_object().expect("reasons map");
        assert!(reasons.contains_key("mode"));
        assert!(reasons.contains_key("target_ms"));
    }

    #[test]
    fn buffer_settings_receipt_reports_mode_and_restart_requirement() {
        // 上一份：用户显式关过自适应（mode:"fixed"），这一份改回 adaptive —— 才知道
        // changed.mode 能真的报 true（若上一份没写 mode，缺省本身就是 adaptive，改动就
        // 只剩 latency_ms）。
        let previous = khaen_host::InputSettings::from_json(
            r#"{"schema":"khaen-aes67-input/v1","streams":[
                {"group":"239.69.16.150","port":5004,"payload_type":96,"channels":2,"map":[0,1],"mode":"fixed"}
            ]}"#,
        )
        .expect("previous settings");
        let next = khaen_host::InputSettings::from_json(
            r#"{"schema":"khaen-aes67-input/v1","streams":[
                {"group":"239.69.16.150","port":5004,"payload_type":96,"channels":2,"map":[0,1],
                 "mode":"adaptive","latency_ms":8.0}
            ]}"#,
        )
        .expect("next settings");
        let receipt = buffer_settings_receipt(&next, Some(&previous));
        assert_eq!(receipt["schema"], json!(INPUT_BUFFER_SETTINGS_SCHEMA));
        assert_eq!(receipt["applies_at"], json!("rt-host restart"));
        assert_eq!(receipt["restart_required"], json!(true));
        assert!(
            receipt["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("startup")),
            "必须说清为什么保存不等于生效: {}",
            receipt["reason"]
        );
        let stream = &receipt["streams"][0];
        assert_eq!(stream["mode"], json!("adaptive"));
        assert_eq!(stream["mode_source"], json!("config"));
        assert_eq!(stream["latency_ms"], json!(8.0));
        assert_eq!(stream["jitter_frames"], Value::Null);
        assert_eq!(stream["changed"]["mode"], json!(true));
        assert_eq!(stream["changed"]["latency_ms"], json!(true));

        // 上一份设置拿不到时 changed 只能是 null（不猜）。
        let unknown = buffer_settings_receipt(&next, None);
        assert_eq!(unknown["streams"][0]["changed"]["mode"], Value::Null);
    }

    /// T311e：没写 mode 的流，回执必须说 adaptive + default（旧的"缺省 fixed"作废）；
    /// 同时显式 `mode:"fixed"` 仍然能回退，回执如实说 fixed + config。
    #[test]
    fn buffer_settings_receipt_defaults_to_adaptive_and_still_allows_explicit_fixed() {
        let defaulted = khaen_host::InputSettings::from_json(
            r#"{"schema":"khaen-aes67-input/v1","streams":[
                {"group":"239.69.16.150","port":5004,"payload_type":96,"channels":2,"map":[0,1]}
            ]}"#,
        )
        .expect("default settings");
        let receipt = buffer_settings_receipt(&defaulted, None);
        let stream = &receipt["streams"][0];
        assert_eq!(stream["mode"], json!("adaptive"), "没写 mode ⇒ 缺省自适应");
        assert_eq!(
            stream["mode_source"],
            json!("default"),
            "缺省来源必须如实标 default（不是 config）"
        );
        assert_eq!(stream["latency_ms"], Value::Null);
        assert_eq!(stream["jitter_frames"], Value::Null);

        // 显式 fixed：PUT 必须能回退（用户设置优先于缺省），回执如实说 fixed + config。
        let fixed = khaen_host::InputSettings::from_json(
            r#"{"schema":"khaen-aes67-input/v1","streams":[
                {"group":"239.69.16.150","port":5004,"payload_type":96,"channels":2,"map":[0,1],"mode":"fixed"}
            ]}"#,
        )
        .expect("fixed settings");
        let receipt = buffer_settings_receipt(&fixed, Some(&defaulted));
        let stream = &receipt["streams"][0];
        assert_eq!(stream["mode"], json!("fixed"));
        assert_eq!(stream["mode_source"], json!("config"));
        assert_eq!(
            stream["changed"]["mode"],
            json!(true),
            "缺省 adaptive -> 显式 fixed 是真改动"
        );

        // 缺省 -> 显式 adaptive：**生效模式没变**，不能报成"改了模式"。
        let explicit_adaptive = khaen_host::InputSettings::from_json(
            r#"{"schema":"khaen-aes67-input/v1","streams":[
                {"group":"239.69.16.150","port":5004,"payload_type":96,"channels":2,"map":[0,1],"mode":"adaptive"}
            ]}"#,
        )
        .expect("explicit adaptive settings");
        let receipt = buffer_settings_receipt(&explicit_adaptive, Some(&defaulted));
        let stream = &receipt["streams"][0];
        assert_eq!(stream["mode"], json!("adaptive"));
        assert_eq!(stream["mode_source"], json!("config"));
        assert_eq!(
            stream["changed"]["mode"],
            json!(false),
            "生效模式没变（缺省 = adaptive）⇒ changed.mode=false"
        );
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
