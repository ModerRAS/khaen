//! GET /api/sinks：输出端点（DAC 设备）清单（新契约）。
//!
//! # 数据来源（都是真的，不编）
//!
//! - **通道与角色**来自 model.json：每个 `sink_id` 一组，通道 id 就是 `motu:N`；
//! - **设备识别**来自 daemon 的设备监督器快照（`state.device_json()`）原样透传，
//!   没接线/没设备时如实给 null，不假设“一定有一台 MOTU”；
//! - `config_version` 与其它端点同源（model 的版本）。
//!
//! # 边界
//!
//! - model 还没配过通道时按运行期 DAC 数建骨架（cells 仍为空 = 全静音），
//!   所以 `channels` 数是设备真实通道数，不是“建议值”。
//! - 本端点只读。

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Map, Value};

use crate::DaemonState;

/// `/api/sinks` 响应的 schema。
pub const SCHEMA: &str = "khaen-sinks/v1";

/// 组装 /api/sinks 路由（挂在全局 auth 中间件之下）。
pub fn routes() -> Router<Arc<DaemonState>> {
    Router::new().route("/api/sinks", get(get_sinks))
}

/// GET /api/sinks：输出端点清单（恒 200；设备不可读时 `device` 为 null + `reasons`）。
pub(crate) async fn get_sinks(State(state): State<Arc<DaemonState>>) -> Response {
    let worker = Arc::clone(&state);
    match tokio::task::spawn_blocking(move || compose(&worker)).await {
        Ok(body) => (StatusCode::OK, Json(body)).into_response(),
        Err(join_error) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "schema": SCHEMA,
                "config_version": Value::Null,
                "sinks": [],
                "device": Value::Null,
                "reasons": {
                    "sinks": format!("the sinks aggregation task failed: {join_error}"),
                },
            })),
        )
            .into_response(),
    }
}

/// 合成 GET /api/sinks 响应（同步；调用方在 blocking 线程池里）。
fn compose(state: &DaemonState) -> Value {
    let mut reasons: BTreeMap<String, String> = BTreeMap::new();
    let mut model = state.model().snapshot().model;
    crate::model::ensure_structure(state, &mut model);

    // sink_id -> 通道（顺序按 index，保证稳定）。
    let mut grouped: BTreeMap<String, Vec<&crate::model::Channel>> = BTreeMap::new();
    for channel in &model.channels {
        grouped
            .entry(channel.sink_id.clone())
            .or_default()
            .push(channel);
    }
    if grouped.is_empty() {
        reasons.insert(
            "sinks".to_string(),
            "the model has no output channels yet and the runtime DAC count is unknown, so no sink can be listed".to_string(),
        );
    }
    let device = state.device_json();
    let device_value = if device.is_null() {
        reasons.insert(
            "device".to_string(),
            "the daemon device supervisor has no snapshot (no device probe is wired in this process)".to_string(),
        );
        Value::Null
    } else {
        device
    };
    let sinks: Vec<Value> = grouped
        .into_iter()
        .map(|(sink_id, channels)| {
            let mut channel_ids: Vec<Value> = Vec::with_capacity(channels.len());
            let mut roles = Map::new();
            for channel in channels {
                channel_ids.push(json!(channel.id));
                if let Some(role) = &channel.role {
                    roles.insert(role.clone(), json!(channel.id));
                }
            }
            json!({
                "id": sink_id,
                "channel_count": channel_ids.len(),
                "channels": channel_ids,
                "roles": Value::Object(roles),
            })
        })
        .collect();
    json!({
        "ok": true,
        "schema": SCHEMA,
        "config_version": model.version,
        "sinks": sinks,
        "device": device_value,
        "reasons": reasons_json(&reasons),
    })
}

fn reasons_json(reasons: &BTreeMap<String, String>) -> Value {
    let mut object = Map::new();
    for (path, reason) in reasons {
        object.insert(path.clone(), Value::String(reason.clone()));
    }
    Value::Object(object)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    use khaen_host::EngineConfig;

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "khaen-daemon-sinks-{}-{tag}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn state(tag: &str) -> (TempDir, DaemonState) {
        let dir = TempDir::new(tag);
        let state = DaemonState::new_with_auth(
            EngineConfig {
                block_frames: 128,
                sample_rate: 48_000,
                input_channels: 2,
                output_channels: 4,
            },
            crate::auth::AuthConfig::for_tests(&dir.0),
        )
        .expect("daemon state");
        (
            dir,
            state.with_host_link(crate::host_link::HostLink::process()),
        )
    }

    /// 输出端点按 model 的通道分组；没有模型时按运行期 DAC 数建骨架（不是编造）。
    #[test]
    fn sinks_group_channels_by_sink_id() {
        let (_dir, state) = state("list");
        let body = compose(&state);
        assert_eq!(body["ok"], json!(true));
        assert_eq!(body["schema"], json!(SCHEMA));
        assert_eq!(body["config_version"], json!(0));
        let sinks = body["sinks"].as_array().expect("sinks");
        assert_eq!(sinks.len(), 1);
        assert_eq!(sinks[0]["id"], json!("motu"));
        assert_eq!(sinks[0]["channel_count"], json!(4));
        assert_eq!(sinks[0]["channels"][0], json!("motu:0"));
        assert_eq!(sinks[0]["channels"][3], json!("motu:3"));
        // 没有角色时 roles 是空对象（不按下标猜 L/R）。
        assert_eq!(sinks[0]["roles"], json!({}));
        // 设备监督器快照原样透传（没接线时是 {wired:false,...}，不是编造的 detected）。
        assert_eq!(body["device"], state.device_json());
    }

    /// 通道角色出现在 roles 里（role 是模型数据，不是推出来的）。
    #[test]
    fn sinks_report_roles_from_the_model() {
        let (_dir, state) = state("roles");
        let mut model = state.model().snapshot().model;
        crate::model::ensure_structure(&state, &mut model);
        model.channels[0].role = Some("L".to_string());
        model.channels[1].role = Some("R".to_string());
        state.model().save(model).expect("save");
        let body = compose(&state);
        assert_eq!(body["sinks"][0]["roles"]["L"], json!("motu:0"));
        assert_eq!(body["sinks"][0]["roles"]["R"], json!("motu:1"));
    }
}
