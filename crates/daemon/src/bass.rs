//! GET / PUT /api/bass：低音分配关系与按角色的分频（新契约）。
//!
//! # 语义
//!
//! - `relations` 是“哪个角色也送进哪个炮”的显式关系（`from_role -> to_sub`，可禁用）；
//! - `role_crossovers` 是**角色级**的分频设计（没有对应通道时先存在模型里，编译到通道时生效）；
//!   PUT 的规范字段名就是 `role_crossovers`；`crossovers` 只是旧别名（GET 的 `crossovers` 是
//!   **通道对**数组，两同名不同义，同时出现一律 422）。
//! - 两者都只是**模型里的一段数据**，不触发任何自动推导：PUT 只改模型里这两段，
//!   然后走与 PUT /api/routing 完全相同的落地管线（编译 -> prepare -> commit -> 版本 +1）。
//!
//! # 为什么 PUT 是全量替换
//!
//! 前端在低音页看到的就是一张表，局部 patch 无法表达“删除一条关系”；整表替换让
//! “请求里的数组就是最终关系表”这条语义与路由页完全一致，也不会出现两边合并顺序不同。
//!
//! # 边界
//!
//! - 角色必须在模型里真实存在（通道的 `role`），否则 422，绝不按名字猜硬件；
//! - 采样率未知时 crossover 的 `latency_ms` 给 null + `reasons`（不假定 48000）。

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::model::{
    ApiError, BassRelation, CrossoverMode, FilterType, RoleCrossover, Source, MAIN_HPF_MAX_HZ,
    SUB_LPF_MAX_HZ,
};
use crate::DaemonState;

/// `/api/bass` 响应的 schema。
pub const SCHEMA: &str = "khaen-bass/v1";

/// 组装 /api/bass 路由（挂在全局 auth 中间件之下）。
pub fn routes() -> Router<Arc<DaemonState>> {
    Router::new().route("/api/bass", get(get_bass).put(put_bass))
}

/// GET /api/bass：关系表 + 按角色的分频（恒 200；采样率未知时 latency_ms 为 null + 原因）。
pub(crate) async fn get_bass(State(state): State<Arc<DaemonState>>) -> Response {
    let worker = Arc::clone(&state);
    match tokio::task::spawn_blocking(move || compose(&worker)).await {
        Ok(body) => (StatusCode::OK, Json(body)).into_response(),
        Err(join_error) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "schema": SCHEMA,
                "relations": [],
                "crossovers": [],
                "calibration_suggestion": Value::Null,
                "version": Value::Null,
                "config_version": Value::Null,
                "reasons": {
                    "bass": format!("the bass aggregation task failed: {join_error}"),
                },
            })),
        )
            .into_response(),
    }
}

/// PUT /api/bass：整表替换关系/分频，然后走统一的落地管线。
pub(crate) async fn put_bass(
    State(state): State<Arc<DaemonState>>,
    Json(payload): Json<Value>,
) -> Response {
    // T471：低音关系/分频写入会改 model；与校准 apply/rollback 共用流程锁。
    let _flow = crate::calibration::merged_rollback::lock_flow().await;
    let worker = Arc::clone(&state);
    match tokio::task::spawn_blocking(move || put_bass_sync(&worker, payload)).await {
        Ok(Ok(body)) => (StatusCode::OK, Json(body)).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(join_error) => {
            ApiError::internal(format!("bass write task failed: {join_error}")).into_response()
        }
    }
}

/// 采样率（拿不到就是 None，调用方不假定 48000）。
fn runtime_sample_rate(state: &DaemonState) -> Option<u32> {
    let (runtime, _) = crate::model::probe_runtime(state);
    runtime.map(|runtime| runtime.sample_rate)
}

/// 合成 GET /api/bass 响应。
fn compose(state: &DaemonState) -> Value {
    let mut reasons: BTreeMap<String, String> = BTreeMap::new();
    let mut model = state.model().snapshot().model;
    crate::model::ensure_structure(state, &mut model);
    let sample_rate = runtime_sample_rate(state);
    if sample_rate.is_none() {
        reasons.insert(
            "sample_rate".to_string(),
            "the current plan sample rate is unknown, so crossover latency_ms stays null (the daemon does not assume 48000 Hz)".to_string(),
        );
    }
    let mut view = crate::model::bass_view(&model, sample_rate.unwrap_or(0));
    if let Some(object) = view.as_object_mut() {
        object.insert("ok".to_string(), json!(true));
        object.insert("schema".to_string(), json!(SCHEMA));
        object.insert("sample_rate".to_string(), json!(sample_rate));
        object.insert("reasons".to_string(), json!(reasons));
    }
    view
}

/// PUT 的同步主体。
fn put_bass_sync(state: &DaemonState, payload: Value) -> Result<Value, ApiError> {
    let object = payload.as_object().ok_or_else(|| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "the request body must be a JSON object",
        )
    })?;
    // GET 的 crossovers 是**通道对**，PUT 的是**角色级**设计：同一个名字两种语义。
    // 契约 v45 起 PUT 只接受 role_crossovers，旧名 crossovers 明确拒绝（别名只会让误用更晚发生）。
    if object.get("crossovers").is_some() {
        return Err(ApiError::invalid_range(
            "crossovers",
            "crossovers is GET's channel-pair field; PUT /api/bass takes role_crossovers (role-level designs) - send {\"role_crossovers\": [...]}",
        ));
    }
    // 未知顶层字段一律拒（与 PUT /api/routing 同一条防线）。
    crate::model::reject_unknown_fields(
        object,
        &[
            "relations",
            "role_crossovers",
            "expected_version",
            "request_id",
        ],
        "PUT /api/bass",
        "replaces the whole bass table (relations / role_crossovers)",
    )?;
    let request_id = match object.get("request_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) if !id.trim().is_empty() => Some(id.trim().to_string()),
        Some(_) => {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "bad_request",
                "field request_id must be a non-empty string",
            )
            .with_field("request_id"))
        }
    };
    if let Some(id) = &request_id {
        if let Some(replay) = state.model().replay(id) {
            return Ok(replay);
        }
    }
    let snapshot = state.model().snapshot();
    if let Some(expected) = object.get("expected_version") {
        let expected = expected.as_u64().ok_or_else(|| {
            ApiError::invalid_range(
                "expected_version",
                "expected_version must be an integer config_version",
            )
        })?;
        if expected != snapshot.version() {
            return Err(ApiError::version_conflict(expected, snapshot.version()));
        }
    }
    let mut candidate = snapshot.model.clone();
    crate::model::ensure_structure(state, &mut candidate);
    let known_roles: Vec<String> = candidate
        .channels
        .iter()
        .filter_map(|channel| channel.role.clone())
        .collect();
    if let Some(relations) = object.get("relations") {
        candidate.bass.relations = parse_relations(relations, &known_roles)?;
    }
    if let Some(crossovers) = object.get("role_crossovers") {
        candidate.bass.crossovers = parse_crossovers(crossovers, &known_roles)?;
    }
    let applied = crate::model::apply_model(state, candidate)?;
    let mut view = crate::model::bass_view(&applied.model, runtime_sample_rate(state).unwrap_or(0));
    if let Some(object) = view.as_object_mut() {
        object.insert("ok".to_string(), json!(true));
        object.insert("schema".to_string(), json!(SCHEMA));
        object.insert("graph_id".to_string(), json!(applied.graph_id));
        object.insert("apply_at".to_string(), applied.apply_at);
        object.insert("calibration".to_string(), applied.calibration.clone());
        object.insert("version".to_string(), json!(applied.model.version));
        object.insert("config_version".to_string(), json!(applied.model.version));
    }
    if let Some(id) = request_id {
        state.model().remember(&id, view.clone());
    }
    Ok(view)
}

fn parse_relations(value: &Value, known_roles: &[String]) -> Result<Vec<BassRelation>, ApiError> {
    let array = value.as_array().ok_or_else(|| {
        ApiError::invalid_range(
            "relations",
            "relations must be an array of {from_role, to_sub, enabled}",
        )
    })?;
    let mut relations = Vec::with_capacity(array.len());
    for (index, entry) in array.iter().enumerate() {
        let field = format!("relations[{index}]");
        let object = entry.as_object().ok_or_else(|| {
            ApiError::invalid_range(field.clone(), "each relation must be an object")
        })?;
        let from_role = object
            .get("from_role")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| {
                ApiError::invalid_range(format!("{field}.from_role"), "from_role must be a string")
            })?;
        let to_sub = object
            .get("to_sub")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| {
                ApiError::invalid_range(format!("{field}.to_sub"), "to_sub must be a string")
            })?;
        for (key, role) in [("from_role", &from_role), ("to_sub", &to_sub)] {
            if !known_roles.iter().any(|known| known == role) {
                return Err(ApiError::invalid_range(
                    format!("{field}.{key}"),
                    format!(
                        "unknown role {role:?}; the model has roles {known_roles:?} (roles come from the channels, they are not guessed)"
                    ),
                ));
            }
        }
        if from_role == to_sub {
            return Err(ApiError::invalid_range(
                format!("{field}.to_sub"),
                "a bass relation must point at another role (from_role == to_sub)",
            ));
        }
        let enabled = match object.get("enabled") {
            None => true,
            Some(Value::Bool(enabled)) => *enabled,
            Some(_) => {
                return Err(ApiError::invalid_range(
                    format!("{field}.enabled"),
                    "enabled must be a boolean",
                ))
            }
        };
        relations.push(BassRelation {
            from_role,
            to_sub,
            enabled,
        });
    }
    Ok(relations)
}

fn parse_crossovers(value: &Value, known_roles: &[String]) -> Result<Vec<RoleCrossover>, ApiError> {
    let array = value.as_array().ok_or_else(|| {
        ApiError::invalid_range(
            "role_crossovers",
            "role_crossovers must be an array of {role, hpf_hz, hpf_type, lpf_hz, lpf_type, taps, mode}",
        )
    })?;
    let mut crossovers = Vec::with_capacity(array.len());
    for (index, entry) in array.iter().enumerate() {
        let field = format!("role_crossovers[{index}]");
        let object = entry.as_object().ok_or_else(|| {
            ApiError::invalid_range(field.clone(), "each crossover must be an object")
        })?;
        let role = object
            .get("role")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| {
                ApiError::invalid_range(format!("{field}.role"), "role must be a string")
            })?;
        if !known_roles.iter().any(|known| known == &role) {
            return Err(ApiError::invalid_range(
                format!("{field}.role"),
                format!("unknown role {role:?}; the model has roles {known_roles:?}"),
            ));
        }
        let hpf_hz = object.get("hpf_hz").and_then(Value::as_f64).unwrap_or(0.0);
        let lpf_hz = object.get("lpf_hz").and_then(Value::as_f64).unwrap_or(0.0);
        if !(0.0..=MAIN_HPF_MAX_HZ).contains(&hpf_hz) {
            return Err(ApiError::invalid_range(
                format!("{field}.hpf_hz"),
                format!("hpf_hz {hpf_hz} is outside 0..={MAIN_HPF_MAX_HZ}"),
            ));
        }
        if !(0.0..=SUB_LPF_MAX_HZ).contains(&lpf_hz) {
            return Err(ApiError::invalid_range(
                format!("{field}.lpf_hz"),
                format!("lpf_hz {lpf_hz} is outside 0..={SUB_LPF_MAX_HZ}"),
            ));
        }
        if hpf_hz > 0.0 && lpf_hz > 0.0 && hpf_hz >= lpf_hz {
            return Err(ApiError::invalid_crossover(
                format!("{field}.hpf_hz"),
                format!("hpf_hz {hpf_hz} must be below lpf_hz {lpf_hz}"),
            ));
        }
        let kind = |key: &str| -> Result<FilterType, ApiError> {
            match object.get(key) {
                None => Ok(FilterType::Lr4),
                Some(value) => {
                    let text = value.as_str().ok_or_else(|| {
                        ApiError::invalid_range(
                            format!("{field}.{key}"),
                            "type must be a string such as LR4 / BW3",
                        )
                    })?;
                    FilterType::parse(text).ok_or_else(|| {
                        ApiError::invalid_range(
                            format!("{field}.{key}"),
                            format!(
                                "unknown crossover type {text:?}; allowed: {:?}",
                                FilterType::ALL.map(|kind| kind.as_str())
                            ),
                        )
                    })
                }
            }
        };
        let hpf_type = kind("hpf_type")?;
        let lpf_type = kind("lpf_type")?;
        let mode = match object.get("mode") {
            None => CrossoverMode::Iir,
            Some(Value::String(mode)) => match mode.trim().to_ascii_lowercase().as_str() {
                "iir" => CrossoverMode::Iir,
                "fir" => CrossoverMode::Fir,
                other => {
                    return Err(ApiError::invalid_range(
                        format!("{field}.mode"),
                        format!("unknown mode {other:?}; allowed: \"iir\" or \"fir\""),
                    ))
                }
            },
            Some(_) => {
                return Err(ApiError::invalid_range(
                    format!("{field}.mode"),
                    "mode must be \"iir\" or \"fir\"",
                ))
            }
        };
        let taps = match object.get("taps") {
            None | Some(Value::Null) => None,
            Some(value) => {
                // 只有这一层看得见 JSON：calibration 拿到的是类型化的 mode，taps 在那一步
                // 已经被丢掉，所以 iir + 非 null taps 必须在这里拒（v29）。
                if mode != CrossoverMode::Fir {
                    return Err(ApiError::invalid_range(
                        format!("{field}.taps"),
                        "iir 模式不接受 taps，请删掉该字段",
                    ));
                }
                let taps = value.as_u64().ok_or_else(|| {
                    ApiError::invalid_range(
                        format!("{field}.taps"),
                        "taps must be a positive integer or null",
                    )
                })?;
                let taps = u32::try_from(taps).unwrap_or(u32::MAX);
                if !(crate::model::compile::MIN_CROSSOVER_TAPS
                    ..=crate::model::compile::MAX_CROSSOVER_TAPS)
                    .contains(&taps)
                {
                    return Err(ApiError::invalid_range(
                        format!("{field}.taps"),
                        format!(
                            "taps {taps} is outside {}..={}",
                            crate::model::compile::MIN_CROSSOVER_TAPS,
                            crate::model::compile::MAX_CROSSOVER_TAPS
                        ),
                    ));
                }
                Some(taps)
            }
        };
        crossovers.push(RoleCrossover {
            role,
            hpf_hz,
            hpf_type,
            lpf_hz,
            lpf_type,
            taps,
            mode,
            source: Source::Manual,
        });
    }
    Ok(crossovers)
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
                "khaen-daemon-bass-{}-{tag}-{unique}",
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
                output_channels: 2,
            },
            crate::auth::AuthConfig::for_tests(&dir.0),
        )
        .expect("daemon state");
        (
            dir,
            state.with_host_link(crate::host_link::HostLink::process()),
        )
    }

    /// GET：没有关系/分频时给空表 + 同源版本号（不是 404，也不编 suggestion）。
    #[test]
    fn empty_bass_view_is_not_an_error() {
        let (_dir, state) = state("empty");
        let body = compose(&state);
        assert_eq!(body["ok"], json!(true));
        assert_eq!(body["schema"], json!(SCHEMA));
        assert_eq!(body["relations"], json!([]));
        assert_eq!(body["crossovers"], json!([]));
        assert_eq!(body["calibration_suggestion"], Value::Null);
        assert_eq!(body["config_version"], json!(0));
        assert_eq!(body["sample_rate"], json!(48_000));
    }

    /// PUT：未知角色 422；空表写入成功并让版本 +1。
    #[test]
    fn put_rejects_unknown_roles_and_bumps_the_version() {
        let (_dir, state) = state("put");
        let unknown = put_bass_sync(
            &state,
            json!({ "relations": [{ "from_role": "L", "to_sub": "SW-A", "enabled": true }] }),
        )
        .expect_err("unknown role");
        assert_eq!(unknown.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(unknown.code(), "invalid_range");
        assert_eq!(state.model().version(), 0);
        let body = put_bass_sync(
            &state,
            json!({ "request_id": "bass-1", "expected_version": 0, "relations": [], "role_crossovers": [] }),
        )
        .expect("PUT empty bass tables");
        assert_eq!(body["config_version"], json!(1));
        assert_eq!(body["relations"], json!([]));
        // 幂等重放不再 +1。
        let replay = put_bass_sync(
            &state,
            json!({ "request_id": "bass-1", "expected_version": 0, "relations": [], "role_crossovers": [] }),
        )
        .expect("replay");
        assert_eq!(replay["duplicate"], json!(true));
        assert_eq!(state.model().version(), 1);
    }

    /// 规范字段名 role_crossovers 能写入（与 GET 响应同名同义）。
    #[test]
    fn put_accepts_the_canonical_role_crossovers_field() {
        let (_dir, state) = state("role-crossovers");
        let mut model = state.model().snapshot().model;
        crate::model::ensure_structure(&state, &mut model);
        model.channels[0].role = Some("L".to_string());
        state.model().save(model).expect("save");
        let body = put_bass_sync(
            &state,
            json!({ "role_crossovers": [{ "role": "L", "hpf_hz": 80.0, "mode": "iir", "taps": null }] }),
        )
        .expect("PUT role_crossovers");
        assert_eq!(body["role_crossovers"].as_array().map(Vec::len), Some(1));
        assert_eq!(body["role_crossovers"][0]["role"], json!("L"));
        // GET 的 crossovers 仍是**通道对**数组（不是角色级），这里没有成对的通道所以是空。
        assert_eq!(body["crossovers"], json!([]));
    }

    /// 旧别名 crossovers 已删除（契约 v45）：它和 GET 的通道对同名字，留着只会让误用更晚发生。
    #[test]
    fn put_rejects_the_legacy_crossovers_alias() {
        let (_dir, state) = state("legacy-crossovers");
        let error = put_bass_sync(
            &state,
            json!({ "crossovers": [{ "role": "L", "hpf_hz": 80.0, "mode": "iir", "taps": null }] }),
        )
        .expect_err("legacy alias must be rejected");
        assert_eq!(error.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(error.code(), "invalid_range");
        assert_eq!(error.field(), Some("crossovers"));
    }

    /// 两个字段同时出现 -> 422，且仍然指向 crossovers（不猜哪个是意图）。
    #[test]
    fn put_rejects_both_crossovers_and_role_crossovers() {
        let (_dir, state) = state("both-crossovers");
        let error = put_bass_sync(
            &state,
            json!({
                "crossovers": [],
                "role_crossovers": []
            }),
        )
        .expect_err("both fields must be rejected");
        assert_eq!(error.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(error.code(), "invalid_range");
        assert_eq!(error.field(), Some("crossovers"));
    }

    /// 未知顶层字段一律 422（与 PUT /api/routing 同一条防线）。
    #[test]
    fn put_rejects_unknown_top_level_fields() {
        let (_dir, state) = state("unknown");
        let unknown =
            put_bass_sync(&state, json!({ "foo": 1 })).expect_err("unknown field must be rejected");
        assert_eq!(unknown.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(unknown.code(), "invalid_range");
        assert_eq!(unknown.field(), Some("foo"));
        // 允许集合内照常通过。
        let ok = put_bass_sync(&state, json!({ "relations": [], "role_crossovers": [] }))
            .expect("allowed fields must pass");
        assert_eq!(ok["relations"], json!([]));
    }

    /// SPEC v29：mode=iir 且 taps 非 null -> 422（calibration 侧看不到这个字段）；
    /// taps=null 通过。
    #[test]
    fn iir_rejects_a_non_null_tap_count() {
        let (_dir, state) = state("taps");
        let mut model = state.model().snapshot().model;
        crate::model::ensure_structure(&state, &mut model);
        model.channels[0].role = Some("L".to_string());
        state.model().save(model).expect("save");
        let rejected = put_bass_sync(
            &state,
            json!({ "role_crossovers": [{ "role": "L", "mode": "iir", "taps": 0 }] }),
        )
        .expect_err("iir + taps must be rejected");
        assert_eq!(rejected.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(rejected.code(), "invalid_range");
        let accepted = put_bass_sync(
            &state,
            json!({ "role_crossovers": [{ "role": "L", "mode": "iir", "taps": null }] }),
        )
        .expect("iir + taps=null must pass");
        assert_eq!(accepted["crossovers"].as_array().map(Vec::len), Some(0));
    }

    /// 有角色的通道：关系可以写入，落盘后 GET 读得到（模型是唯一真相）。
    #[test]
    fn relations_round_trip_through_the_model() {
        let (_dir, state) = state("roundtrip");
        let mut model = state.model().snapshot().model;
        crate::model::ensure_structure(&state, &mut model);
        model.channels[0].role = Some("L".to_string());
        model.channels[1].role = Some("SW-A".to_string());
        state.model().save(model).expect("save");
        let body = put_bass_sync(
            &state,
            json!({ "relations": [{ "from_role": "L", "to_sub": "SW-A", "enabled": true }] }),
        )
        .expect("PUT relation");
        assert_eq!(body["relations"][0]["from_role"], json!("L"));
        assert_eq!(body["relations"][0]["to_sub"], json!("SW-A"));
        assert_eq!(body["relations"][0]["enabled"], json!(true));
        let view = compose(&state);
        assert_eq!(view["relations"][0]["from_role"], json!("L"));
    }
}
