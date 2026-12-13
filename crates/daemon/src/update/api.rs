//! /api/update/* handler（T48）。
//!
//! - GET  /api/update/status   200：当前版本 / latest / job / rollback / 能力（永远 200，坏状态文件只降级）
//! - POST /api/update/check    200：只读检查更新源（失败 502/503 + 稳定码）
//! - POST /api/update/apply    202：开始更新 job（同步校验失败给 4xx，job 内部失败写状态）
//! - POST /api/update/rollback 202：开始回滚 job
//!
//! 阻塞边界：更新源读取/下载/解包/校验都是阻塞 IO，全部放进 tokio blocking 线程池，
//! 不占 axum reactor。写接口的会话 + CSRF 由全局 auth 中间件统一守（与其它写端点一致）。

use std::sync::Arc;

use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::Value;

use crate::api_error::{read_json_body, ApiError};
use crate::update::ApplyRequest;
use crate::DaemonState;

/// 组装 /api/update/* 路由（挂到全局 auth 中间件之下）。
pub fn routes() -> Router<Arc<DaemonState>> {
    Router::new()
        .route("/api/update/status", get(status))
        .route("/api/update/check", post(check))
        .route("/api/update/apply", post(apply))
        .route("/api/update/rollback", post(rollback))
}

fn join_failure(action: &str, error: tokio::task::JoinError) -> ApiError {
    ApiError::internal(format!("the update {action} task panicked: {error}"))
}

/// GET /api/update/status：状态永远 200（读失败的原因进 reasons，不 500）。
pub(crate) async fn status(State(state): State<Arc<DaemonState>>) -> Response {
    let worker = Arc::clone(&state);
    let result = tokio::task::spawn_blocking(move || {
        let hub = Arc::clone(worker.update());
        hub.status_json(worker.build_info())
    })
    .await;
    match result {
        Ok(body) => (StatusCode::OK, Json(body)).into_response(),
        Err(error) => join_failure("status", error).into_response(),
    }
}

/// POST /api/update/check：只读拉取更新源元数据。
pub(crate) async fn check(State(state): State<Arc<DaemonState>>) -> Response {
    let worker = Arc::clone(&state);
    let result = tokio::task::spawn_blocking(move || {
        let hub = Arc::clone(worker.update());
        let build = worker.build_info().clone();
        hub.check(&build)
    })
    .await;
    match result {
        Ok(Ok(body)) => (StatusCode::OK, Json(body)).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(error) => join_failure("check", error).into_response(),
    }
}

/// POST /api/update/apply {version?, allow_downgrade?}：202 + 当前状态快照。
pub(crate) async fn apply(State(state): State<Arc<DaemonState>>, body: Body) -> Response {
    let request = match parse_apply_request(body).await {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    let worker = Arc::clone(&state);
    let result = tokio::task::spawn_blocking(move || {
        let hub = Arc::clone(worker.update());
        let build = worker.build_info().clone();
        hub.apply(&build, &request)
    })
    .await;
    match result {
        Ok(Ok(body)) => (StatusCode::ACCEPTED, Json(body)).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(error) => join_failure("apply", error).into_response(),
    }
}

/// POST /api/update/rollback：202 + 当前状态快照。
pub(crate) async fn rollback(State(state): State<Arc<DaemonState>>) -> Response {
    let worker = Arc::clone(&state);
    let result = tokio::task::spawn_blocking(move || {
        let hub = Arc::clone(worker.update());
        let build = worker.build_info().clone();
        hub.rollback(&build)
    })
    .await;
    match result {
        Ok(Ok(body)) => (StatusCode::ACCEPTED, Json(body)).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(error) => join_failure("rollback", error).into_response(),
    }
}

async fn parse_apply_request(body: Body) -> Result<ApplyRequest, ApiError> {
    let object = read_json_body(body).await?;
    let version = match object.get("version") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(other) => {
            return Err(ApiError::invalid_field(
                "version",
                format!("must be a string, got {}", json_kind(other)),
            ));
        }
    };
    let allow_downgrade = match object.get("allow_downgrade") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(other) => {
            return Err(ApiError::invalid_field(
                "allow_downgrade",
                format!("must be a boolean, got {}", json_kind(other)),
            ));
        }
    };
    Ok(ApplyRequest {
        version,
        allow_downgrade,
    })
}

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
