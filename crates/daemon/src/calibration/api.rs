//! 校准 REST 的 axum 路由与 handler。
//!
//! # 端点与状态码
//!
//! | 方法 | 路径 | 成功 | 说明 |
//! |---|---|---|---|
//! | POST | /api/calibration/uploads | 201/200 | 原始字节 → `{upload_id,sha256,bytes,created}`；同 sha 幂等（200） |
//! | GET | /api/calibration/jobs | 200 | `{schema,available,reason,engine,active_job_id,total,limit,offset,jobs,reasons}` |
//! | POST | /api/calibration/jobs | 202 | `{job_id,location}`；同刻只允许一个 active job（409 switch_busy） |
//! | GET | /api/calibration/jobs/{id} | 200 | `{schema,job:{...},reasons}` |
//! | POST | /api/calibration/jobs/{id}/cancel | 200 | `{job_id,status}` |
//! | POST | /api/calibration/jobs/{id}/apply | 200 | prepare→commit（现有控制面）+ 回写 |
//! | POST | /api/calibration/jobs/{id}/rollback | 200 | rollback→commit（现有控制面）+ 回写 |
//! | GET | /api/calibration/jobs/{id}/artifacts/{name} | 200 | 白名单产物；按 manifest sha256 校验 |
//! | POST | /api/model/calibration | 200 | **合并** apply：产物 JSON 或 `{"job":"job-00xx"}` → 模态 EQ 合并进 model（路由保留）；见 `model_artifact` |
//! | GET/PUT | /api/calibration/wizard | 200 | 向导配置（wizard.json） |
//! | GET | /api/calibration/wizard/state | 200 | 8 步向导状态（真实来源推导） |
//! | POST | /api/calibration/wizard/apply | 200 | 内部转 job apply |
//! | POST | /api/calibration/mic/calibration | 200 | 原始 UMIK txt（≤1 MiB）→ 校验 + 内容寻址存储 |
//! | GET | /api/calibration/mic | 200 | 当前 MicProfile（无 → profile:null + reasons） |
//! | PUT | /api/calibration/mic | 200 | 部分更新 device/serial/orientation/cal_sha256 |
//! | GET | /api/calibration/mic/status | 200 | profile + rt_host 实时 UMIK 状态（经 host link 的 cal_status；失败如实降级） |
//! | GET | /api/calibration/groups | 200 | 第 2 步：按当前布局派生组（组定义不落盘，见 calib/targets.rs） |
//! | POST/GET | /api/calibration/target-curves | 201/200 | 第 2 步：按组目标曲线（内容寻址落 projects/<id>/targets/） |
//! | GET/PUT/DELETE | /api/calibration/target-curves/{id} | 200/204 | 第 2 步：详情 / 新版本（旧条目 superseded_by）/ 删除 |
//! | GET | /api/calibration/compare | 200 | 第 4 步：三条曲线对比（measured / target / predicted）+ 每项稳定原因码（只读，不写盘） |
//!
//! 所有 /api 路径都过现有 auth 中间件（登录会话；写方法额外 CSRF），错误体固定
//! `{"error":{"code","message","details"}}`（PLAN §4.1）。缺失字段一律 null + `reasons`，
//! 不编数值、不伪造进度。

use std::collections::{BTreeMap, HashMap};
use std::time::SystemTime;

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Map, Value};

use khaen_core::sha256::sha256_hex;

use super::{StagedControlKind, StagedControlOp};
use crate::calibration::budget_design::{
    validate_runtime_stage_delays_json, RuntimeStageDelaysInput, RuntimeStageDelaysOrigin,
};
use crate::calibration::measure_job::{
    MeasureChannelBand, MeasureChannelLevel, MeasureJobInputs, MeasureProbeSpec,
};
use crate::calibration::mic;
use crate::calibration::service::{
    AppliedVersion, ApplyState, CalibrationError, JobApply, JobError, JobInputs, JobQuery,
    JobRecord, JobResult, JobState, JobStep, NewJob, RtHostJobInputs, JOB_KIND_CALIBRATION_SOLVE,
    JOB_KIND_SINGLE_POINT_MEASURE, JOB_KIND_SINGLE_POINT_OFFLINE, JOB_KIND_SINGLE_POINT_RT_HOST,
    RT_HOST_MAX_CHANNELS, RT_HOST_MAX_LEVEL_DBFS, RT_HOST_MIN_LEVEL_DBFS,
};
use crate::calibration::solve_job::{validate_solve_inputs, SolveJobInputs};
use crate::calibration::store::{self, MAX_UPLOAD_BYTES};
use crate::calibration::wizard::{self, MeasurementDraft, WizardStateInputs, WIZARD_SCHEMA};
use crate::calibration::CalibrationHub;
use crate::host_link::{LinkSnapshot, Target, WireReply, HOST_LINK_UNAVAILABLE};
use crate::{error_response, DaemonState};

/// job 列表 schema。
pub const JOBS_SCHEMA: &str = "khaen-calibration-jobs/v1";
/// job 详情 schema。
pub const JOB_SCHEMA: &str = "khaen-calibration-job/v1";
/// 列表默认每页条数。
pub const DEFAULT_LIMIT: usize = 20;
/// 列表最大每页条数。
pub const MAX_LIMIT: usize = 100;
/// JSON 请求体上限（job/wizard 的 JSON 很小）。
pub const MAX_JSON_BODY: usize = 64 * 1024;
/// 单个 job 最多回显的产物数（与 backend manifest 上限一致）。
pub const MAX_LIST_ARTIFACTS: usize = 256;

/// 组装校准 REST 路由（挂到 /api 全局 auth 中间件之下）。
pub fn routes() -> Router<std::sync::Arc<DaemonState>> {
    Router::new()
        .route("/api/calibration/uploads", post(upload))
        .route("/api/calibration/jobs", get(list_jobs).post(create_job))
        .route(
            "/api/calibration/projects/{project_id}/state",
            get(project_state),
        )
        .route(
            "/api/calibration/projects/{project_id}/operations",
            get(operation_by_intent),
        )
        .route(
            "/api/calibration/projects/{project_id}/operations/{operation_id}",
            get(operation_by_id),
        )
        .route(
            "/api/calibration/projects/{project_id}/operations/{operation_id}/reconcile",
            post(operation_reconcile),
        )
        .route("/api/calibration/jobs/{job_id}", get(job_detail))
        .route("/api/calibration/jobs/{job_id}/cancel", post(cancel_job))
        .route("/api/calibration/jobs/{job_id}/apply", post(apply_job))
        .route(
            "/api/calibration/jobs/{job_id}/rollback",
            post(rollback_job),
        )
        .route(
            "/api/calibration/jobs/{job_id}/artifacts/{name}",
            get(download_artifact),
        )
        // 第 4 步 apply 的**合并**入口——把求解结果合并进 model（保留路由/低音管理），
        // 与 raw 的 /jobs/{id}/apply（推 identity 路由的 plan.bin）是两条独立路径。
        .route(
            "/api/model/calibration",
            post(super::model_artifact::model_calibration),
        )
        .route("/api/calibration/wizard", get(get_wizard).put(put_wizard))
        .route("/api/calibration/wizard/state", get(get_wizard_state))
        .route("/api/calibration/wizard/apply", post(wizard_apply))
        // 真实校准输入：MicProfile + UMIK 校准文件（rt-host 未接线，status 如实降级）。
        .route(
            "/api/calibration/mic",
            get(get_mic_profile).put(put_mic_profile),
        )
        .route(
            "/api/calibration/mic/calibration",
            post(upload_mic_calibration),
        )
        .route("/api/calibration/mic/status", get(get_mic_status))
        // D-034 第 2 步：按组目标曲线（组由布局派生、曲线独立于 job 落工程目录）。
        // 纯加法：不动既有路由/handler；实现在 calib/targets.rs（校验 + 落盘 + 回读核对）。
        .route("/api/calibration/groups", get(super::targets::get_groups))
        .route(
            "/api/calibration/target-curves",
            get(super::targets::list_target_curves).post(super::targets::create_target_curve),
        )
        .route(
            "/api/calibration/target-curves/{curve_id}",
            get(super::targets::get_target_curve)
                .put(super::targets::update_target_curve)
                .delete(super::targets::delete_target_curve),
        )
        // 第 4 步「对比」：三条曲线（measured / target / predicted）的只读视图。
        // 纯加法：不写盘、不碰设备；缺项一律 null + 稳定原因码，实现在 calib/compare.rs。
        .route("/api/calibration/compare", get(super::compare::get_compare))
        // 测点布局与已保存测点：GET 读布局+索引，PUT 校验并持久化布局计划。
        .route(
            "/api/calibration/measurement/positions",
            get(super::measurement_positions::get_measurement_positions)
                .put(super::measurement_positions::put_measurement_positions)
                .patch(super::measurement_positions::patch_measurement_positions)
                .delete(super::measurement_positions::delete_measurement_positions),
        )
}

// ---------------------------------------------------------------------------
// 公共小工具
// ---------------------------------------------------------------------------

fn now_rfc3339() -> String {
    crate::status::rfc3339_utc(SystemTime::now())
}

fn ok_json(mut value: Value) -> Response {
    // docs/API.md §1：成功体推荐 ok:true（新端点应带）；对已有对象追加，不改任何既有字段。
    if let Some(object) = value.as_object_mut() {
        object.insert("ok".to_string(), Value::Bool(true));
    }
    (StatusCode::OK, Json(value)).into_response()
}

/// 读 JSON 请求体（空 body → Value::Null，由 handler 决定是否必填）。
async fn read_json_body(body: Body) -> Result<Value, CalibrationError> {
    let bytes = axum::body::to_bytes(body, MAX_JSON_BODY)
        .await
        .map_err(|error| {
            CalibrationError::invalid_request(
                "<body>",
                format!("cannot read request body: {error}"),
            )
        })?;
    if bytes.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&bytes).map_err(|error| {
        CalibrationError::invalid_request(
            "<body>",
            format!("request body must be valid JSON: {error}"),
        )
    })
}

/// 要求 body 是 JSON object。
fn require_body_object(value: Value) -> Result<Map<String, Value>, CalibrationError> {
    match value {
        Value::Object(object) => Ok(object),
        Value::Null => Err(CalibrationError::invalid_request(
            "<body>",
            "request body must be a JSON object",
        )),
        _ => Err(CalibrationError::invalid_request(
            "<body>",
            "request body must be a JSON object",
        )),
    }
}

/// 拒绝未知字段（严格按 REST 契约；未知字段 400）。
fn reject_unknown_fields(
    object: &Map<String, Value>,
    allowed: &[&str],
    prefix: &str,
) -> Result<(), CalibrationError> {
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            let field = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            return Err(CalibrationError::invalid_request(
                &field,
                format!(
                    "unknown field {field:?}: allowed fields are {}",
                    allowed.join(", ")
                ),
            ));
        }
    }
    Ok(())
}

fn required_object<'a>(
    object: &'a Map<String, Value>,
    field: &str,
) -> Result<&'a Map<String, Value>, CalibrationError> {
    match object.get(field) {
        None => Err(CalibrationError::invalid_request(
            field,
            format!("missing required field {field:?}"),
        )),
        Some(Value::Object(nested)) => Ok(nested),
        Some(_) => Err(CalibrationError::invalid_request(
            field,
            format!("{field} must be a JSON object"),
        )),
    }
}

fn required_string(object: &Map<String, Value>, field: &str) -> Result<String, CalibrationError> {
    match object.get(field) {
        None => Err(CalibrationError::invalid_request(
            field,
            format!("missing required field {field:?}"),
        )),
        Some(Value::String(text)) => Ok(text.clone()),
        Some(_) => Err(CalibrationError::invalid_request(
            field,
            format!("{field} must be a string"),
        )),
    }
}

fn required_number(object: &Map<String, Value>, field: &str) -> Result<f64, CalibrationError> {
    match object.get(field) {
        None => Err(CalibrationError::invalid_request(
            field,
            format!("missing required field {field:?}"),
        )),
        Some(Value::Number(number)) => Ok(number.as_f64().unwrap_or(f64::NAN)),
        Some(_) => Err(CalibrationError::invalid_request(
            field,
            format!("{field} must be a number"),
        )),
    }
}

fn required_u64(object: &Map<String, Value>, field: &str) -> Result<u64, CalibrationError> {
    match object.get(field) {
        None => Err(CalibrationError::invalid_request(
            field,
            format!("missing required field {field:?}"),
        )),
        Some(Value::Number(number)) => number.as_u64().ok_or_else(|| {
            CalibrationError::invalid_request(
                field,
                format!("{field} must be a non-negative integer"),
            )
        }),
        Some(_) => Err(CalibrationError::invalid_request(
            field,
            format!("{field} must be a non-negative integer"),
        )),
    }
}

/// job id 校验（路径参数；拒绝分隔符与超长值）。
fn validate_job_id(job_id: &str) -> Result<(), CalibrationError> {
    let ok = !job_id.is_empty()
        && job_id.len() <= 64
        && !job_id.contains("..")
        && job_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    if ok {
        Ok(())
    } else {
        Err(CalibrationError::invalid_request(
            "job_id",
            "job_id must be 1..=64 characters of ASCII letters, digits, '-', '_' or '.'",
        ))
    }
}

fn insert_reason_if_null(
    reasons: &mut BTreeMap<String, String>,
    path: &str,
    is_null: bool,
    reason: impl Into<String>,
) {
    if is_null && !reasons.contains_key(path) {
        reasons.insert(path.to_string(), reason.into());
    }
}

// ---------------------------------------------------------------------------
// 上传
// ---------------------------------------------------------------------------

/// POST /api/calibration/uploads：原始字节 body（64 MiB 上限），内容寻址存盘。
pub(crate) async fn upload(
    State(state): State<std::sync::Arc<DaemonState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    // 1) 媒体类型（先把明显错误的请求挡掉，不读 body）。
    let essence = match store::content_type_essence(&headers) {
        Some(essence) => essence,
        None => {
            return CalibrationError::unsupported_format(None).into_response();
        }
    };
    if !store::is_supported_upload_content_type(&essence) {
        return CalibrationError::unsupported_format(Some(&essence)).into_response();
    }
    // 2) Content-Length 预检（超限直接 413，不读 body）。
    if let Some(length) = content_length(&headers) {
        if length > MAX_UPLOAD_BYTES {
            return CalibrationError::upload_too_large(MAX_UPLOAD_BYTES).into_response();
        }
    }
    // 3) 读取 body（有上限；chunked 超限在读取阶段报错）。
    let bytes = match axum::body::to_bytes(body, MAX_UPLOAD_BYTES as usize).await {
        Ok(bytes) => bytes,
        Err(error) => {
            if is_length_limit_error(&error) {
                return CalibrationError::upload_too_large(MAX_UPLOAD_BYTES).into_response();
            }
            return CalibrationError::invalid_request(
                "<body>",
                format!("cannot read upload body: {error}"),
            )
            .into_response();
        }
    };
    if bytes.is_empty() {
        return CalibrationError::invalid_request("<body>", "upload body must not be empty")
            .into_response();
    }
    // 4) sha256 + 原子写（阻塞 IO 放 spawn_blocking，不堵 async worker）。
    let store = state.calibration().uploads().clone();
    let payload = bytes.clone();
    let stored = tokio::task::spawn_blocking(move || store.save(payload.as_ref())).await;
    match stored {
        Ok(Ok((record, created))) => {
            let status = if created {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            (
                status,
                Json(json!({
                    "upload_id": record.upload_id,
                    "sha256": record.sha256,
                    "bytes": record.bytes,
                    "created": created,
                })),
            )
                .into_response()
        }
        Ok(Err(error)) => error.into_response(),
        Err(join) => {
            CalibrationError::internal(format!("upload worker failed: {join}")).into_response()
        }
    }
}

fn content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
}

/// axum body 读取错误是否是超限（http-body-util 的 LengthLimitError 在错误链里）。
fn is_length_limit_error(error: &axum::Error) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = source {
        if current.to_string().contains("length limit") {
            return true;
        }
        source = current.source();
    }
    false
}

// ---------------------------------------------------------------------------
// jobs 列表 / 创建
// ---------------------------------------------------------------------------

/// GET /api/calibration/jobs?limit=&offset=
pub(crate) async fn list_jobs(
    State(state): State<std::sync::Arc<DaemonState>>,
    query: Result<Query<HashMap<String, String>>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let params = match query {
        Ok(Query(params)) => params,
        Err(error) => {
            return CalibrationError::invalid_request("<query>", error.body_text()).into_response()
        }
    };
    let list_query = match parse_page_query(&params) {
        Ok(query) => query,
        Err(error) => return error.into_response(),
    };
    let hub = state.calibration();
    let calibration = hub.status();
    let page = match hub.service().list_jobs(&list_query) {
        Ok(page) => page,
        Err(error) => return error.into_response(),
    };
    let mut reasons = BTreeMap::new();
    let reason = if calibration.wired {
        calibration.reason.clone()
    } else {
        let text = calibration
            .reason
            .clone()
            .unwrap_or_else(|| crate::calibration::NOT_WIRED_REASON.to_string());
        reasons.insert("jobs".to_string(), text.clone());
        Some(text)
    };
    insert_reason_if_null(
        &mut reasons,
        "engine",
        calibration.engine.is_none(),
        "engine is reported by the calibration job backend when it exposes one; this daemon has no engine source for offline jobs",
    );
    insert_reason_if_null(
        &mut reasons,
        "active_job_id",
        calibration.active_job.is_none(),
        if calibration.wired {
            "no calibration job is active"
        } else {
            crate::calibration::NOT_WIRED_REASON
        },
    );
    let jobs: Vec<Value> = page
        .jobs
        .iter()
        .take(list_query.limit)
        .map(|summary| {
            let record_json = json!({
                "id": summary.job_id,
                "kind": summary.kind,
                "status": summary.state.as_str(),
                "verdict": summary.verdict,
                "created_at": summary.created_at,
                "created_unix": summary.created_unix,
                "started_at": summary.started_at,
                "finished_at": summary.finished_at,
                "updated_unix": summary.updated_unix,
                "progress": summary.progress,
                "duration_ms": summary.duration_ms,
                "error": summary.error.as_ref().map(job_error_json),
                "reason": summary.reason,
            });
            record_json
        })
        .collect();
    ok_json(json!({
        "schema": JOBS_SCHEMA,
        "available": calibration.wired,
        "reason": reason,
        "engine": calibration.engine,
        "active_job_id": calibration.active_job,
        "total": page.total,
        "limit": list_query.limit,
        "offset": list_query.offset,
        "jobs": jobs,
        "reasons": reasons,
    }))
}

fn parse_page_query(params: &HashMap<String, String>) -> Result<JobQuery, CalibrationError> {
    for key in params.keys() {
        if key != "limit" && key != "offset" {
            return Err(CalibrationError::invalid_request(
                key,
                format!("unknown query parameter {key:?}: allowed parameters are limit, offset"),
            ));
        }
    }
    let limit = match params.get("limit") {
        None => DEFAULT_LIMIT,
        Some(text) => {
            let value = text.trim().parse::<usize>().map_err(|_| {
                CalibrationError::invalid_request("limit", "limit must be an integer")
            })?;
            if !(1..=MAX_LIMIT).contains(&value) {
                return Err(CalibrationError::invalid_request(
                    "limit",
                    format!("limit must be in 1..={MAX_LIMIT}"),
                ));
            }
            value
        }
    };
    let offset = match params.get("offset") {
        None => 0,
        Some(text) => text.trim().parse::<usize>().map_err(|_| {
            CalibrationError::invalid_request("offset", "offset must be a non-negative integer")
        })?,
    };
    Ok(JobQuery { limit, offset })
}

/// POST /api/calibration/jobs：校验 kind/inputs/上传，交给服务创建（202）。
pub(crate) async fn create_job(
    State(state): State<std::sync::Arc<DaemonState>>,
    body: Body,
) -> Response {
    let value = match read_json_body(body).await {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };
    let object = match require_body_object(value) {
        Ok(object) => object,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = reject_unknown_fields(&object, &["kind", "inputs"], "") {
        return error.into_response();
    }
    let kind = match required_string(&object, "kind") {
        Ok(kind) => kind,
        Err(error) => return error.into_response(),
    };
    match kind.as_str() {
        JOB_KIND_SINGLE_POINT_OFFLINE => {
            let inputs_object = match required_object(&object, "inputs") {
                Ok(inputs) => inputs,
                Err(error) => return error.into_response(),
            };
            if let Err(error) = reject_unknown_fields(
                inputs_object,
                &[
                    "plan_sha",
                    "baseline_upload_id",
                    "applied_upload_id",
                    "centers_hz",
                    "tolerance_db",
                    "min_bands",
                ],
                "inputs",
            ) {
                return error.into_response();
            }
            let inputs = match parse_job_inputs(state.calibration(), inputs_object) {
                Ok(inputs) => inputs,
                Err(error) => return error.into_response(),
            };
            let new_job = match resolve_uploads(state.calibration(), &inputs) {
                Ok(new_job) => new_job,
                Err(error) => return error.into_response(),
            };
            match state.calibration().service().start_job(&new_job) {
                Ok(record) => accepted_job_response(record),
                Err(error) => error.into_response(),
            }
        }
        // rt-host 真实测量 job。创建期由服务层校验 MicProfile/rt-host 可用性；这里只做
        // REST 输入形状校验（P08 可闻授权必须显式 true；未知字段 400）。
        JOB_KIND_SINGLE_POINT_RT_HOST => {
            let inputs_object = match required_object(&object, "inputs") {
                Ok(inputs) => inputs,
                Err(error) => return error.into_response(),
            };
            if let Err(error) = reject_unknown_fields(
                inputs_object,
                &["audible", "channels", "level_dbfs"],
                "inputs",
            ) {
                return error.into_response();
            }
            let inputs = match parse_rt_host_inputs(inputs_object) {
                Ok(inputs) => inputs,
                Err(error) => return error.into_response(),
            };
            match state
                .calibration()
                .service()
                .start_rt_host_job(&inputs)
            {
                Ok(record) => accepted_job_response(record),
                Err(error) => error.into_response(),
            }
        }
        // D-038：只录测量 job。测量不经过 rt-host：服务层通过测量工具适配器让专用工具
        // 独占设备、把 WAV 写进工程目录；这里只校验 REST 输入形状（P08 可闻授权必须显式 true）。
        JOB_KIND_SINGLE_POINT_MEASURE => {
            let inputs_object = match required_object(&object, "inputs") {
                Ok(inputs) => inputs,
                Err(error) => return error.into_response(),
            };
            if let Err(error) = reject_unknown_fields(
                inputs_object,
                &[
                    "audible",
                    "project",
                    "channels",
                    "level_dbfs",
                    "sample_rate_hz",
                    // D-050：按目标 SPL 的闭环逐通道配平与逐通道带限。
                    // 解析在 parse_measure_inputs 里；白名单漏了它们会让 REST 直接 400，
                    // 而单测只调 parser 不经过这里，所以曾一度全绿但线上必然被拒。
                    "target_spl_db",
                    "levels",
                    "bands",
                    "probe",
                    // 多测点位置元数据（可选；语义校验在 validate_measure_inputs）。
                    "position_id",
                    "position_label",
                    "position_role",
                    "position_weight",
                ],
                "inputs",
            ) {
                return error.into_response();
            }
            let inputs = match parse_measure_inputs(inputs_object) {
                Ok(inputs) => inputs,
                Err(error) => return error.into_response(),
            };
            match state.calibration().service().start_measure_job(&inputs) {
                Ok(record) => accepted_job_response(record),
                Err(error) => error.into_response(),
            }
        }
        // 求解 job（四步链的第 3 步）。**不测量、不开设备、不出声**：读工程目录里已落盘的
        // 测量/分析产物 + 按组目标曲线，产出 solution/solution.json + plan/plan.bin。
        // 这里只做 REST 形状校验（未知字段 400、字段类型/范围 400），语义与产物由服务/求解器负责。
        JOB_KIND_CALIBRATION_SOLVE => {
            let inputs_object = match required_object(&object, "inputs") {
                Ok(inputs) => inputs,
                Err(error) => return error.into_response(),
            };
            if let Err(error) = reject_unknown_fields(
                inputs_object,
                &[
                    "project",
                    "group_curves",
                    "stimulus",
                    "block_size",
                    "channels",
                    "fir",
                    "total_latency_budget_ms",
                    "runtime_stage_delays_ms",
                ],
                "inputs",
            ) {
                return error.into_response();
            }
            let mut inputs = match parse_solve_inputs(inputs_object) {
                Ok(inputs) => inputs,
                Err(error) => return error.into_response(),
            };
            // 用户显式提供的 runtime_stage_delays_ms 优先，不被自动填充覆盖；未提供（或空对象）时
            // 从 rt-host status 文件顶层 latency 对象只读换算（配置值，非实测）。读取失败/过期/
            // 字段不全时不注入，后续求解继续按 NOT_WIRED 披露。
            if inputs
                .runtime_stage_delays_ms
                .as_ref()
                .is_some_and(RuntimeStageDelaysInput::is_provided)
            {
                inputs.runtime_stage_delays_origin = Some(RuntimeStageDelaysOrigin::SolveInputs);
            } else if let Some(delays) = runtime_stage_delays_from_rt_status(state.rt_status_file()) {
                inputs.runtime_stage_delays_ms = Some(delays);
                inputs.runtime_stage_delays_origin = Some(RuntimeStageDelaysOrigin::RtHostStatusFile);
            }
            match state.calibration().service().start_solve_job(&inputs) {
                Ok(record) => accepted_job_response(record),
                Err(error) => error.into_response(),
            }
        }
        other => CalibrationError::invalid_request(
            "kind",
            format!(
                "unsupported job kind {other:?}: defined kinds are {JOB_KIND_SINGLE_POINT_OFFLINE:?} (offline closed-loop evidence), {JOB_KIND_SINGLE_POINT_RT_HOST:?} (legacy rt-host measurement chain), {JOB_KIND_SINGLE_POINT_MEASURE:?} (measure-only: capture WAV into a project directory) and {JOB_KIND_CALIBRATION_SOLVE:?} (solve: project measurement + per-group target curves -> solution + plan, no measurement)"
            ),
        )
        .into_response(),
    }
}

/// 解析求解 job 的 inputs（形状校验后交给服务层/求解器再校验一次，不信任调用方）。
///
/// 复用 `SolveJobInputs` 的 serde 定义（`deny_unknown_fields`）：嵌套对象（stimulus/group_curves）
/// 的字段类型也在这里被拒收；顶层未知字段已由调用方的 `reject_unknown_fields` 给出字段级错误。
fn parse_solve_inputs(object: &Map<String, Value>) -> Result<SolveJobInputs, CalibrationError> {
    if let Some(value) = object.get("total_latency_budget_ms") {
        match value {
            Value::Null => {}
            Value::Number(number) if number.as_f64().is_some_and(f64::is_finite) => {}
            _ => {
                return Err(CalibrationError::invalid_request(
                    "inputs.total_latency_budget_ms",
                    "must be a finite number of milliseconds or null",
                ))
            }
        }
    }
    if let Some(value) = object.get("runtime_stage_delays_ms") {
        validate_runtime_stage_delays_json("inputs.runtime_stage_delays_ms", value)
            .map_err(|(field, reason)| CalibrationError::invalid_request(&field, reason))?;
    }
    let inputs: SolveJobInputs =
        serde_json::from_value(Value::Object(object.clone())).map_err(|error| {
            CalibrationError::invalid_request(
                "inputs",
                format!("inputs is not a valid calibration_solve inputs object: {error}"),
            )
        })?;
    // 语义校验（组 id/曲线 id/块长/通道范围）统一走求解器自己的判据，错误带字段路径。
    validate_solve_inputs(&inputs)
        .map_err(|(field, reason)| CalibrationError::invalid_request(&field, reason))?;
    Ok(inputs)
}

/// 只读地把 rt-host 状态文件（khaen-rt-status/v1）顶层 `latency` 对象里**已配置**的运行时阶段
/// 延迟换算成毫秒；文件缺失、过期（[`crate::status::read_rt_status`] 的新鲜度窗口）、解析失败、
/// `latency` 缺失或没有任何可换算字段时返回 None，调用方保持 NOT_WIRED。
///
/// 全部是 rt-host 运行时配置值，不是设备实测：
/// - `input_jitter_buffer_ms` = max(input_jitter_target_frames, asrc_target_fill_frames) / fs * 1000
///   （asrc_target_fill 是 jitter 目标的同源派生预填，取较大者、不重复计入）；
/// - `asrc_ms` = asrc_output_delay_frames / fs * 1000（ASRC 关闭/null 时省略，不伪造 0）；
/// - `block_scheduling_ms` = block_frames / fs * 1000（保守预留 1 块）；
/// - `device_buffer_ms` = device_buffer_frames / fs * 1000（requested_buffer_periods() * block_frames
///   的配置请求值，不是 hw_params 实测）。
fn runtime_stage_delays_from_rt_status(path: &std::path::Path) -> Option<RuntimeStageDelaysInput> {
    let crate::status::RtFile::Fresh { document, .. } =
        crate::status::read_rt_status(path, SystemTime::now())
    else {
        return None;
    };
    let latency = document.get("latency")?.as_object()?;
    let fs = latency
        .get("sample_rate_hz")
        .and_then(Value::as_f64)
        .filter(|fs| fs.is_finite() && *fs > 0.0)?;
    let frames = |key: &str| -> Option<f64> {
        latency
            .get(key)
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite() && *value >= 0.0)
    };
    let jitter_frames = match (
        frames("input_jitter_target_frames"),
        frames("asrc_target_fill_frames"),
    ) {
        (Some(input), Some(fill)) => Some(input.max(fill)),
        (input, None) => input,
        (None, Some(fill)) => Some(fill),
    };
    let to_ms = |frames: f64| frames / fs * 1000.0;
    let delays = RuntimeStageDelaysInput {
        input_jitter_buffer: jitter_frames.map(to_ms),
        asrc: frames("asrc_output_delay_frames").map(to_ms),
        block_scheduling: frames("block_frames").map(to_ms),
        device_buffer: frames("device_buffer_frames").map(to_ms),
    };
    if delays == RuntimeStageDelaysInput::default() {
        return None;
    }
    // 构造后仍走既有强类型校验（有限非负、总和有限）：不合法就不注入。
    let value = serde_json::to_value(&delays).ok()?;
    validate_runtime_stage_delays_json("rt-host status latency", &value).ok()?;
    Some(delays)
}

/// 202 创建回执（离线/rt-host job 共用同一形状）。
fn accepted_job_response(record: JobRecord) -> Response {
    let location = format!("/api/calibration/jobs/{}", record.job_id);
    (
        StatusCode::ACCEPTED,
        Json(json!({
            "ok": true,
            "job_id": record.job_id,
            "state": record.state.as_str(),
            "location": location,
        })),
    )
        .into_response()
}

/// 解析 rt-host 真实测量 job 的 inputs（{audible:true, channels?,[u32], level_dbfs?:f64}）。
fn parse_rt_host_inputs(object: &Map<String, Value>) -> Result<RtHostJobInputs, CalibrationError> {
    let audible = match object.get("audible") {
        Some(Value::Bool(value)) => *value,
        Some(_) => {
            return Err(CalibrationError::invalid_request(
                "inputs.audible",
                "inputs.audible must be a boolean",
            ))
        }
        None => {
            return Err(CalibrationError::invalid_request(
                "inputs.audible",
                "missing required field \"audible\": a real measurement plays an audible sweep, so the request must explicitly authorize it (audible:true)",
            ))
        }
    };
    if !audible {
        return Err(CalibrationError::invalid_request(
            "inputs.audible",
            "inputs.audible must be true: a real rt-host measurement plays an audible sweep (P08); the daemon never starts a silent measurement",
        ));
    }
    let channels = match object.get("channels") {
        None | Some(Value::Null) => None,
        Some(Value::Array(values)) => {
            if values.is_empty() {
                return Err(CalibrationError::invalid_request(
                    "inputs.channels",
                    "inputs.channels must not be empty when provided",
                ));
            }
            if values.len() > RT_HOST_MAX_CHANNELS {
                return Err(CalibrationError::invalid_request(
                    "inputs.channels",
                    format!(
                        "inputs.channels has {} entries; at most {RT_HOST_MAX_CHANNELS} are supported",
                        values.len()
                    ),
                ));
            }
            let mut channels = Vec::with_capacity(values.len());
            let mut seen = Vec::with_capacity(values.len());
            for value in values {
                let number = value.as_u64().ok_or_else(|| {
                    CalibrationError::invalid_request(
                        "inputs.channels",
                        "inputs.channels entries must be non-negative integers",
                    )
                })?;
                let channel = u32::try_from(number).map_err(|_| {
                    CalibrationError::invalid_request(
                        "inputs.channels",
                        format!("inputs.channels entry {number} does not fit in u32"),
                    )
                })?;
                if seen.contains(&channel) {
                    return Err(CalibrationError::invalid_request(
                        "inputs.channels",
                        format!("inputs.channels contains duplicate channel {channel}"),
                    ));
                }
                seen.push(channel);
                channels.push(channel);
            }
            Some(channels)
        }
        Some(_) => {
            return Err(CalibrationError::invalid_request(
                "inputs.channels",
                "inputs.channels must be an array of non-negative integers",
            ))
        }
    };
    let level_dbfs = match object.get("level_dbfs") {
        None | Some(Value::Null) => None,
        Some(Value::Number(_)) => {
            let level = object
                .get("level_dbfs")
                .and_then(Value::as_f64)
                .expect("number is f64");
            if !level.is_finite()
                || !(RT_HOST_MIN_LEVEL_DBFS..=RT_HOST_MAX_LEVEL_DBFS).contains(&level)
            {
                return Err(CalibrationError::invalid_request(
                    "inputs.level_dbfs",
                    format!(
                        "inputs.level_dbfs must be a finite number in [{RT_HOST_MIN_LEVEL_DBFS}, {RT_HOST_MAX_LEVEL_DBFS}] dBFS"
                    ),
                ));
            }
            Some(level)
        }
        Some(_) => {
            return Err(CalibrationError::invalid_request(
                "inputs.level_dbfs",
                "inputs.level_dbfs must be a number",
            ))
        }
    };
    Ok(RtHostJobInputs {
        audible,
        channels,
        level_dbfs,
    })
}

/// 解析 measure-only job 的 inputs（{audible:true, project?, channels?, level_dbfs?,
/// sample_rate_hz?}）。这里只做 REST 形状/类型校验；工程 id/通道/电平/采样率的语义校验
/// 由服务层统一做（同一个函数 backend 也会再兜底一次，不信任调用方）。
fn parse_measure_inputs(object: &Map<String, Value>) -> Result<MeasureJobInputs, CalibrationError> {
    let audible = match object.get("audible") {
        Some(Value::Bool(value)) => *value,
        Some(_) => {
            return Err(CalibrationError::invalid_request(
                "inputs.audible",
                "inputs.audible must be a boolean",
            ))
        }
        None => {
            return Err(CalibrationError::invalid_request(
                "inputs.audible",
                "missing required field \"audible\": a real measurement plays an audible sweep, so the request must explicitly authorize it (audible:true)",
            ))
        }
    };
    if !audible {
        return Err(CalibrationError::invalid_request(
            "inputs.audible",
            "inputs.audible must be true: the measurement plays an audible sweep; the daemon never starts a silent measurement",
        ));
    }
    let project = match object.get("project") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.clone()),
        Some(_) => {
            return Err(CalibrationError::invalid_request(
                "inputs.project",
                "inputs.project must be a string",
            ))
        }
    };
    let channels = match object.get("channels") {
        None | Some(Value::Null) => None,
        Some(Value::Array(values)) => {
            let mut channels = Vec::with_capacity(values.len());
            for value in values {
                let number = value.as_u64().ok_or_else(|| {
                    CalibrationError::invalid_request(
                        "inputs.channels",
                        "inputs.channels entries must be non-negative integers",
                    )
                })?;
                channels.push(u32::try_from(number).map_err(|_| {
                    CalibrationError::invalid_request(
                        "inputs.channels",
                        format!("inputs.channels entry {number} does not fit in u32"),
                    )
                })?);
            }
            Some(channels)
        }
        Some(_) => {
            return Err(CalibrationError::invalid_request(
                "inputs.channels",
                "inputs.channels must be an array of non-negative integers",
            ))
        }
    };
    let level_dbfs = match object.get("level_dbfs") {
        None | Some(Value::Null) => None,
        Some(Value::Number(_)) => object.get("level_dbfs").and_then(Value::as_f64),
        Some(_) => {
            return Err(CalibrationError::invalid_request(
                "inputs.level_dbfs",
                "inputs.level_dbfs must be a number",
            ))
        }
    };
    let sample_rate_hz = match object.get("sample_rate_hz") {
        None | Some(Value::Null) => None,
        Some(Value::Number(_)) => {
            let rate = object
                .get("sample_rate_hz")
                .and_then(Value::as_u64)
                .ok_or_else(|| {
                    CalibrationError::invalid_request(
                        "inputs.sample_rate_hz",
                        "inputs.sample_rate_hz must be a non-negative integer",
                    )
                })?;
            Some(u32::try_from(rate).map_err(|_| {
                CalibrationError::invalid_request(
                    "inputs.sample_rate_hz",
                    format!("inputs.sample_rate_hz {rate} does not fit in u32"),
                )
            })?)
        }
        Some(_) => {
            return Err(CalibrationError::invalid_request(
                "inputs.sample_rate_hz",
                "inputs.sample_rate_hz must be an integer",
            ))
        }
    };
    // 按目标声压的闭环逐通道配平。这里只校验形状/类型（范围、通道子集、预算由服务层
    // `validate_measure_inputs` 统一兜底，同一个函数 backend 也会再跑一次）。
    let target_spl_db = optional_number(object, "target_spl_db", "inputs.target_spl_db")?;
    let levels = parse_measure_levels(object)?;
    let bands = parse_measure_bands(object)?;
    let probe = parse_measure_probe(object)?;
    let position_id = optional_string(object, "position_id", "inputs.position_id")?;
    let position_label = optional_string(object, "position_label", "inputs.position_label")?;
    let position_role = optional_string(object, "position_role", "inputs.position_role")?;
    let position_weight = optional_number(object, "position_weight", "inputs.position_weight")?;
    Ok(MeasureJobInputs {
        project,
        channels,
        level_dbfs,
        sample_rate_hz,
        target_spl_db,
        levels,
        bands,
        probe,
        position_id,
        position_label,
        position_role,
        position_weight,
    })
}

/// 可选数字字段（缺省/`null` = None；不是数字 -> 400，字段名带完整路径）。
fn optional_number(
    object: &Map<String, Value>,
    key: &str,
    field: &str,
) -> Result<Option<f64>, CalibrationError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => Ok(Some(number.as_f64().unwrap_or(f64::NAN))),
        Some(_) => Err(CalibrationError::invalid_request(
            field,
            format!("{field} must be a number"),
        )),
    }
}

/// 可选字符串字段（缺省/`null` = None；不是字符串 -> 400，字段名带完整路径）。
fn optional_string(
    object: &Map<String, Value>,
    key: &str,
    field: &str,
) -> Result<Option<String>, CalibrationError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(CalibrationError::invalid_request(
            field,
            format!("{field} must be a string"),
        )),
    }
}

/// 可选数组字段（缺省/`null` = None；不是数组 -> 400，字段名带完整路径）。
fn optional_array<'a>(
    object: &'a Map<String, Value>,
    key: &str,
    field: &str,
) -> Result<Option<&'a Vec<Value>>, CalibrationError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(entries)) => Ok(Some(entries)),
        Some(_) => Err(CalibrationError::invalid_request(
            field,
            format!("{field} must be an array"),
        )),
    }
}

/// 嵌套对象里的必填数字（错误信息与 `details.field` 都用完整路径 `field`）。
fn nested_number(
    object: &Map<String, Value>,
    key: &str,
    field: &str,
) -> Result<f64, CalibrationError> {
    match object.get(key) {
        Some(Value::Number(number)) => Ok(number.as_f64().unwrap_or(f64::NAN)),
        Some(_) => Err(CalibrationError::invalid_request(
            field,
            format!("{field} must be a number"),
        )),
        None => Err(CalibrationError::invalid_request(
            field,
            format!("missing required field {field:?}"),
        )),
    }
}

/// 嵌套对象里的必填非负整数（通道号；错误信息与 `details.field` 都用完整路径）。
fn nested_u32(
    object: &Map<String, Value>,
    key: &str,
    field: &str,
) -> Result<u32, CalibrationError> {
    let number = match object.get(key) {
        Some(Value::Number(number)) => number.as_u64().ok_or_else(|| {
            CalibrationError::invalid_request(
                field,
                format!("{field} must be a non-negative integer"),
            )
        })?,
        Some(_) => {
            return Err(CalibrationError::invalid_request(
                field,
                format!("{field} must be a non-negative integer"),
            ))
        }
        None => {
            return Err(CalibrationError::invalid_request(
                field,
                format!("missing required field {field:?}"),
            ))
        }
    };
    u32::try_from(number).map_err(|_| {
        CalibrationError::invalid_request(field, format!("{field} {number} does not fit in u32"))
    })
}

/// 解析 `inputs.levels`：`[{channel, level_dbfs}]`（显式逐通道电平）。
fn parse_measure_levels(
    object: &Map<String, Value>,
) -> Result<Option<Vec<MeasureChannelLevel>>, CalibrationError> {
    let Some(entries) = optional_array(object, "levels", "inputs.levels")? else {
        return Ok(None);
    };
    let mut levels = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let field = format!("inputs.levels[{index}]");
        let Some(entry) = entry.as_object() else {
            return Err(CalibrationError::invalid_request(
                &field,
                format!("{field} must be an object with channel and level_dbfs"),
            ));
        };
        reject_unknown_fields(entry, &["channel", "level_dbfs"], &field)?;
        levels.push(MeasureChannelLevel {
            channel: nested_u32(entry, "channel", &format!("{field}.channel"))?,
            level_dbfs: nested_number(entry, "level_dbfs", &format!("{field}.level_dbfs"))?,
        });
    }
    Ok(Some(levels))
}

/// 解析 `inputs.bands`：`[{channel, start_hz, end_hz}]`（逐通道带限）。
fn parse_measure_bands(
    object: &Map<String, Value>,
) -> Result<Option<Vec<MeasureChannelBand>>, CalibrationError> {
    let Some(entries) = optional_array(object, "bands", "inputs.bands")? else {
        return Ok(None);
    };
    let mut bands = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let field = format!("inputs.bands[{index}]");
        let Some(entry) = entry.as_object() else {
            return Err(CalibrationError::invalid_request(
                &field,
                format!("{field} must be an object with channel, start_hz and end_hz"),
            ));
        };
        reject_unknown_fields(entry, &["channel", "start_hz", "end_hz"], &field)?;
        bands.push(MeasureChannelBand {
            channel: nested_u32(entry, "channel", &format!("{field}.channel"))?,
            start_hz: nested_number(entry, "start_hz", &format!("{field}.start_hz"))?,
            end_hz: nested_number(entry, "end_hz", &format!("{field}.end_hz"))?,
        });
    }
    Ok(Some(bands))
}

/// 解析 `inputs.probe`：`{seconds?, repeats?}`（探针扫频形状；缺省 1 s × 1 遍）。
fn parse_measure_probe(
    object: &Map<String, Value>,
) -> Result<Option<MeasureProbeSpec>, CalibrationError> {
    let Some(value) = object.get("probe") else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(entry) = value.as_object() else {
        return Err(CalibrationError::invalid_request(
            "inputs.probe",
            "inputs.probe must be an object with optional seconds and repeats",
        ));
    };
    reject_unknown_fields(entry, &["seconds", "repeats"], "inputs.probe")?;
    let defaults = MeasureProbeSpec::default();
    let seconds = match entry.get("seconds") {
        None | Some(Value::Null) => defaults.seconds,
        Some(Value::Number(number)) => number.as_f64().unwrap_or(f64::NAN),
        Some(_) => {
            return Err(CalibrationError::invalid_request(
                "inputs.probe.seconds",
                "inputs.probe.seconds must be a number",
            ))
        }
    };
    let repeats = match entry.get("repeats") {
        None | Some(Value::Null) => defaults.repeats,
        Some(Value::Number(number)) => number
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
            .ok_or_else(|| {
                CalibrationError::invalid_request(
                    "inputs.probe.repeats",
                    "inputs.probe.repeats must be a non-negative integer",
                )
            })?,
        Some(_) => {
            return Err(CalibrationError::invalid_request(
                "inputs.probe.repeats",
                "inputs.probe.repeats must be a non-negative integer",
            ))
        }
    };
    Ok(Some(MeasureProbeSpec { seconds, repeats }))
}

fn parse_job_inputs(
    hub: &CalibrationHub,
    object: &Map<String, Value>,
) -> Result<JobInputs, CalibrationError> {
    let plan_sha = required_string(object, "plan_sha")?;
    if !store::is_sha256_hex(&plan_sha) {
        return Err(CalibrationError::invalid_request(
            "inputs.plan_sha",
            "plan_sha must be a 64-character hex sha256",
        ));
    }
    let baseline_upload_id = required_string(object, "baseline_upload_id")?;
    if !store::is_upload_id(&baseline_upload_id) {
        return Err(CalibrationError::invalid_upload(format!(
            "inputs.baseline_upload_id must be 64 lowercase hex characters, got {baseline_upload_id:?}"
        ))
        .with_detail("field", json!("inputs.baseline_upload_id")));
    }
    let applied_upload_id = required_string(object, "applied_upload_id")?;
    if !store::is_upload_id(&applied_upload_id) {
        return Err(CalibrationError::invalid_upload(format!(
            "inputs.applied_upload_id must be 64 lowercase hex characters, got {applied_upload_id:?}"
        ))
        .with_detail("field", json!("inputs.applied_upload_id")));
    }
    // 提前校验存在性（在服务调用前给出稳定 404，而不是把坏 id 传给后端）。
    if hub.uploads().lookup(&baseline_upload_id)?.is_none() {
        return Err(CalibrationError::upload_not_found(&baseline_upload_id)
            .with_detail("field", json!("inputs.baseline_upload_id")));
    }
    if hub.uploads().lookup(&applied_upload_id)?.is_none() {
        return Err(CalibrationError::upload_not_found(&applied_upload_id)
            .with_detail("field", json!("inputs.applied_upload_id")));
    }
    let centers_hz = parse_centers(object.get("centers_hz"))?;
    let tolerance_db = required_number(object, "tolerance_db")?;
    if !tolerance_db.is_finite() || tolerance_db <= 0.0 || tolerance_db > wizard::MAX_TOLERANCE_DB {
        return Err(CalibrationError::invalid_request(
            "inputs.tolerance_db",
            format!(
                "tolerance_db must be a finite number in (0, {}]",
                wizard::MAX_TOLERANCE_DB
            ),
        ));
    }
    let min_bands = required_u64(object, "min_bands")?;
    let min_bands = u32::try_from(min_bands).map_err(|_| {
        CalibrationError::invalid_request("inputs.min_bands", "min_bands does not fit in u32")
    })?;
    if min_bands == 0 {
        return Err(CalibrationError::invalid_request(
            "inputs.min_bands",
            "min_bands must be >= 1",
        ));
    }
    if min_bands as usize > centers_hz.len() {
        return Err(CalibrationError::invalid_request(
            "inputs.min_bands",
            format!(
                "min_bands ({min_bands}) must not exceed the number of centers_hz ({})",
                centers_hz.len()
            ),
        ));
    }
    Ok(JobInputs {
        plan_sha: plan_sha.to_ascii_lowercase(),
        baseline_upload_id,
        applied_upload_id,
        centers_hz,
        tolerance_db,
        min_bands,
    })
}

fn parse_centers(value: Option<&Value>) -> Result<Vec<f64>, CalibrationError> {
    let values = match value {
        None => {
            return Err(CalibrationError::invalid_request(
                "inputs.centers_hz",
                "missing required field \"centers_hz\"",
            ))
        }
        Some(Value::Array(values)) => values,
        Some(_) => {
            return Err(CalibrationError::invalid_request(
                "inputs.centers_hz",
                "centers_hz must be an array of numbers",
            ))
        }
    };
    if values.is_empty() {
        return Err(CalibrationError::invalid_request(
            "inputs.centers_hz",
            "centers_hz must not be empty",
        ));
    }
    if values.len() > wizard::MAX_CENTERS {
        return Err(CalibrationError::invalid_request(
            "inputs.centers_hz",
            format!(
                "centers_hz must have at most {} entries",
                wizard::MAX_CENTERS
            ),
        ));
    }
    let mut centers = Vec::with_capacity(values.len());
    for value in values {
        let center = value.as_f64().ok_or_else(|| {
            CalibrationError::invalid_request(
                "inputs.centers_hz",
                "centers_hz entries must be numbers",
            )
        })?;
        if !center.is_finite() || center < wizard::MIN_CENTER_HZ || center > wizard::MAX_CENTER_HZ {
            return Err(CalibrationError::invalid_request(
                "inputs.centers_hz",
                format!(
                    "centers_hz entries must be finite Hz values in [{}, {}]",
                    wizard::MIN_CENTER_HZ,
                    wizard::MAX_CENTER_HZ
                ),
            ));
        }
        centers.push(center);
    }
    for pair in centers.windows(2) {
        // 上面已校验每个值有限且 > 0，可直接比较（不会出现 NaN）。
        if pair[0] >= pair[1] {
            return Err(CalibrationError::invalid_request(
                "inputs.centers_hz",
                "centers_hz must be strictly increasing",
            ));
        }
    }
    Ok(centers)
}

fn resolve_uploads(hub: &CalibrationHub, inputs: &JobInputs) -> Result<NewJob, CalibrationError> {
    let baseline = hub
        .uploads()
        .lookup(&inputs.baseline_upload_id)?
        .ok_or_else(|| CalibrationError::upload_not_found(&inputs.baseline_upload_id))?;
    let applied = hub
        .uploads()
        .lookup(&inputs.applied_upload_id)?
        .ok_or_else(|| CalibrationError::upload_not_found(&inputs.applied_upload_id))?;
    Ok(NewJob {
        kind: crate::calibration::service::JOB_KIND_SINGLE_POINT_OFFLINE.to_string(),
        inputs: inputs.clone(),
        baseline: baseline.as_ref_record(),
        applied: applied.as_ref_record(),
    })
}

// ---------------------------------------------------------------------------
// job 详情 / 取消
// ---------------------------------------------------------------------------

/// GET /api/calibration/projects/{project_id}/state
///
/// 只读聚合：模型版本/落盘摘要、最近 job 事实、持久化的合并应用/回滚操作及当前
/// 可回滚性。用于刷新、第二客户端与重启后的状态恢复；不触发出声、求解或写入。
pub(crate) async fn project_state(
    State(state): State<std::sync::Arc<DaemonState>>,
    Path(project_id): Path<String>,
) -> Response {
    let valid_project = !project_id.is_empty()
        && project_id.len() <= 64
        && project_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !valid_project {
        return CalibrationError::invalid_request(
            "project",
            "project id must be 1-64 ASCII letters, digits, '-' or '_'",
        )
        .into_response();
    }
    let snapshot = state.model().snapshot();
    let model_path = state.state_dir().join("model.json");
    let model_sha256 = std::fs::read(&model_path)
        .ok()
        .map(|bytes| khaen_host::sha256_hex(&bytes));
    let hub = state.calibration();
    let calibration = hub.status();
    let page = match hub.service().list_jobs(&JobQuery {
        limit: 100,
        offset: 0,
    }) {
        Ok(page) => page,
        Err(error) => return error.into_response(),
    };
    // 工程聚合只包含属于 <project_id> 的 job：求解从冻结 summary.project 判定，测量从持久化
    // inputs_measure.project 判定（缺省 project=default 与测量写盘口径一致）；未知归属不臆测。
    let service = hub.service();
    let project_jobs: Vec<&super::service::JobSummary> = page
        .jobs
        .iter()
        .filter(|job| {
            if job.kind == JOB_KIND_CALIBRATION_SOLVE {
                service
                    .solve_summary(&job.job_id)
                    .map(|summary| summary.project == project_id)
                    .unwrap_or(false)
            } else if job.kind.contains("measure") {
                service
                    .measure_inputs(&job.job_id)
                    .map(|inputs| inputs.project.as_deref().unwrap_or("default") == project_id)
                    .unwrap_or(false)
            } else {
                false
            }
        })
        .collect();
    let jobs: Vec<Value> = project_jobs
        .iter()
        .map(|job| {
            json!({
                "id": job.job_id,
                "kind": job.kind,
                "status": job.state.as_str(),
                "progress": job.progress,
                "verdict": job.verdict,
                "created_unix": job.created_unix,
                "updated_unix": job.updated_unix,
                "finished_at": job.finished_at,
                "duration_ms": job.duration_ms,
                "error": job.error,
            })
        })
        .collect();
    let latest_measure_job = project_jobs
        .iter()
        .find(|job| job.kind.contains("measure"))
        .map(|job| job.job_id.clone());
    let operations = super::operations::list(state.state_dir());
    let latest_operation = operations.first().cloned();
    let active_job_id = calibration.active_job.clone();
    let active_task = active_job_id.as_ref().and_then(|active_id| {
        project_jobs
            .iter()
            .find(|job| &job.job_id == active_id)
            .map(|job| {
                json!({
                    "job_id": job.job_id,
                    "kind": job.kind,
                    "status": job.state.as_str(),
                        "progress": job.progress,
                    "created_unix": job.created_unix,
                    "updated_unix": job.updated_unix,
                    "project": project_id,
                })
            })
    });
    // 世代是可重读的磁盘/任务事实摘要，不是猜测的客户端计时器。
    let latest_job_updated_unix = project_jobs.iter().filter_map(|job| job.updated_unix).max();
    let job_generation = json!({
        "project_jobs": project_jobs.len(),
        "latest_measure_job_id": latest_measure_job,
        "latest_job_updated_unix": latest_job_updated_unix,
        "active_job_id": active_job_id,
    });
    let rollback = match &latest_operation {
        Some(op) if op["kind"] == json!("apply") => {
            let job_id = op["job_id"].as_str().unwrap_or_default();
            match super::merged_rollback::load(&state, job_id) {
                super::merged_rollback::MergedRollbackLookup::Ready(loaded) => json!({
                    "can_rollback": active_job_id.is_none(),
                    "job_id": job_id,
                    "restore_version": loaded.record.model_before_version,
                    "reason": if active_job_id.is_none() { Value::Null } else { json!("another calibration job is active; wait for its terminal state") },
                }),
                super::merged_rollback::MergedRollbackLookup::Stale(reason) => json!({
                    "can_rollback": false, "job_id": job_id, "restore_version": Value::Null,
                    "reason": reason,
                }),
                super::merged_rollback::MergedRollbackLookup::Missing => json!({
                    "can_rollback": false, "job_id": job_id, "restore_version": Value::Null,
                    "reason": "the merged rollback snapshot is missing or was already consumed; apply a new solution before rolling back",
                }),
            }
        }
        Some(op) if op["kind"] == json!("rollback") => json!({
            "can_rollback": false,
            "job_id": op["job_id"],
            "restore_version": Value::Null,
            "reason": "the latest operation is already a successful rollback; there is no later applied calibration to roll back",
        }),
        _ => json!({
            "can_rollback": false,
            "job_id": Value::Null,
            "restore_version": Value::Null,
            "reason": "no merged calibration apply has been recorded yet",
        }),
    };
    let operation_views: Vec<Value> =
        super::operations::list_project(state.state_dir(), &project_id)
            .iter()
            .map(|operation| calibration_operation_view(&state, &project_id, operation))
            .collect();
    let latest_operation_view = operation_views.first().cloned();
    let latest_solve_job = project_jobs
        .iter()
        .find(|job| job.kind == JOB_KIND_CALIBRATION_SOLVE)
        .map(|job| job.job_id.clone());
    let latest_solve = latest_solve_job.as_ref().and_then(|job_id| {
        let summary = hub.service().solve_summary(job_id)?;
        (summary.project == project_id).then(|| {
            json!({
                "job_id": job_id,
                "project": summary.project,
                "solution_sha256": summary.solution_sha256,
                "plan_sha256": summary.plan_sha256,
                "plan_graph_id": summary.plan_graph_id,
                "manifest_sha256": summary.manifest_sha256,
                "channels": summary.channels,
                "admission_accepted": summary.admission_accepted,
                "verdict": summary.verdict,
                "fit_warnings": summary.fit_warnings,
                "predicted_only": true,
                "remeasured_after_apply": false,
            })
        })
    });
    let measurement_path = state
        .state_dir()
        .join("projects")
        .join(&project_id)
        .join("measurement")
        .join("measurement.json");
    // 最近一次成功测量作业是“可能等待用户移麦确认”的候选。守护进程不持久物理移麦确认，
    // 该事实必须保持 null 并由客户端在用户明确确认后才允许排队下一点；绝不伪造确认成功。
    let mut awaiting_confirmation = project_jobs
        .iter()
        .find(|job| job.kind.contains("measure") && job.state == JobState::Succeeded)
        .map(|job| {
            let inputs = service.measure_inputs(&job.job_id);
            json!({
                "job_id": job.job_id,
                "project": project_id,
                "status": job.state.as_str(),
                "position_id": inputs.as_ref().and_then(|value| value.position_id.clone()),
                "position_label": inputs.as_ref().and_then(|value| value.position_label.clone()),
                "position_role": inputs.as_ref().and_then(|value| value.position_role.clone()),
                "channels": inputs.as_ref().and_then(|value| value.channels.clone()),
                "capture_persisted": Value::Null,
                "physical_move_confirmed": Value::Null,
                "physical_move_confirmed_source": Value::Null,
                "requires_client_confirmation": true,
                "reason": "the daemon persists measurement captures but no physical microphone-move acknowledgement; the client must not queue the next position until the user confirms",
            })
        })
        .unwrap_or(Value::Null);
    let measurements = match std::fs::read(&measurement_path) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes)
            .map_err(|error| error.to_string())
            .and_then(|raw| {
                super::analysis::parse_measurement_index(&raw).map_err(|error| error.to_string())
            }) {
            Ok(index) => {
                if awaiting_confirmation.is_object() {
                    let wanted = awaiting_confirmation["position_id"]
                        .as_str()
                        .map(str::to_string);
                    let recorded_for_position = index
                        .captures
                        .iter()
                        .filter(|capture| match &wanted {
                            Some(position) => {
                                capture.position_id.as_deref() == Some(position.as_str())
                            }
                            None => true,
                        })
                        .count();
                    awaiting_confirmation["capture_persisted"] = json!(recorded_for_position > 0);
                    awaiting_confirmation["recorded_captures_for_position"] =
                        json!(recorded_for_position);
                }
                json!({
                    "state": "persisted",
                    "capture_count": index.captures.len(),
                    "captures": index.captures.iter().map(|capture| json!({
                        "channel": capture.channel,
                        "position_id": capture.position_id,
                        "position_label": capture.position_label,
                        "position_role": capture.position_role,
                        "sha256": capture.sha256,
                        "bytes": capture.bytes,
                        "artifact": capture.artifact,
                        "confirmation": "recorded_capture",
                    })).collect::<Vec<_>>(),
                    "pending_confirmation": if awaiting_confirmation.is_object() { vec![awaiting_confirmation.clone()] } else { Vec::new() },
                    "awaiting_confirmation": awaiting_confirmation.clone(),
                    "note": "a persisted capture is recorded input, not acoustic re-verification or proof that a measurement position was physically moved; physical_move_confirmed remains null on the daemon",
                })
            }
            Err(reason) => json!({
                "state": "invalid",
                "capture_count": null,
                "captures": [],
                "reason": reason,
            }),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({
            "state": "none",
            "capture_count": 0,
            "captures": [],
            "pending_confirmation": [],
        }),
        Err(error) => json!({
            "state": "unreadable",
            "capture_count": null,
            "captures": [],
            "reason": error.to_string(),
        }),
    };
    Json(json!({
        "schema": "khaen-calibration-project-state/v1",
        "project": project_id,
        "active_job_id": active_job_id,
        "measurement_backend_wired": calibration.wired,
        "jobs": jobs,
        "latest_measure_job_id": latest_measure_job,
        "latest_solve_job_id": latest_solve_job,
        "model": {
            "version": snapshot.model.version,
            "sha256": model_sha256,
            "path": model_path.file_name().and_then(|name| name.to_str()),
            "reason": if snapshot.error.is_some() { json!("model snapshot reported an error; version comes from the daemon snapshot") } else { Value::Null },
        },
        "latest_operation": latest_operation,
        "operations": operations,
        "latest_operation_v2": latest_operation_view,
        "operation_views": operation_views,
        "runtime": project_runtime_facts(&state),
        "active_task": active_task,
        "job_generation": job_generation,
        "latest_solve": latest_solve,
        "measurements": measurements,
        "awaiting_confirmation": awaiting_confirmation,
        "rollback": rollback,
    }))
    .into_response()
}

fn valid_project_id(project_id: &str) -> bool {
    !project_id.is_empty()
        && project_id.len() <= 64
        && project_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn project_runtime_facts(state: &DaemonState) -> Value {
    let runtime = super::model_artifact::runtime_control_identity(state);
    let graph_id = runtime.as_ref().and_then(|value| value.0.clone());
    let version = runtime.as_ref().and_then(|value| value.1);
    json!({
        "graph_id": graph_id,
        "version": version,
        "source": match state.host_link().target() {
            Target::Process => "process control status",
            Target::RtHost => "rt-host link snapshot",
        },
        "model_version": state.model().snapshot().model.version,
    })
}

/// 只读操作对账视图：持久化阶段 + 当前真实运行图 + 可回滚性。
/// 查询本身绝不改变阶段；observed_matches 只给事实，不能把 applied_unverified 冒充 succeeded。
pub(crate) fn calibration_operation_view(
    state: &DaemonState,
    project: &str,
    op: &super::operations::Operation,
) -> Value {
    let snapshot = state.model().snapshot();
    let runtime = super::model_artifact::runtime_control_identity(state);
    let actual_graph = runtime.as_ref().and_then(|value| value.0.clone());
    let actual_version = runtime.as_ref().and_then(|value| value.1);
    let observed_available = actual_graph.is_some() && actual_version.is_some();
    let graph_matches = op.graph_id.is_some() && op.graph_id == actual_graph;
    // actual_version 是控制面运行图版本；updated_at/模型 config_version 不参与该比较。
    let version_matches = op.runtime_version.is_some() && op.runtime_version == actual_version;
    let observed_matches = observed_available && graph_matches && version_matches;
    let verified = op.status == "succeeded";
    let (verified_effective, reconcile_reason) = if verified {
        (true, Value::Null)
    } else if observed_matches
        && matches!(
            op.status.as_str(),
            "applied_unverified" | "failed_verify" | "needs_reconcile"
        )
    {
        (false, json!("runtime now matches the committed graph and version, but this read-only query does not advance the operation status; an explicit reconciliation is required"))
    } else if !observed_available {
        (false, json!("runtime graph/version is unavailable; do not assume the applied calibration is active"))
    } else if matches!(
        op.status.as_str(),
        "failed" | "prepared" | "committing" | "rolled_back"
    ) {
        (
            false,
            json!(format!(
                "operation is {}; it is not a verified applied calibration",
                op.status
            )),
        )
    } else {
        (
            false,
            json!("runtime graph/version does not match this operation's committed target"),
        )
    };
    let active_job = state.calibration().status().active_job;
    let latest_v2 = super::operations::list_project(state.state_dir(), project);
    let newer_success = latest_v2.iter().any(|other| {
        other.operation_id != op.operation_id
            && other.kind == "apply"
            && other.status == "succeeded"
            && other.new_model_version.unwrap_or(0) > op.new_model_version.unwrap_or(0)
    });
    let (mut can_rollback, rollback_job_id, mut rollback_reason, restore_version) =
        if op.kind != "apply" {
            (
                false,
                Value::Null,
                json!("this operation is not a merged calibration apply"),
                Value::Null,
            )
        } else if op.status != "succeeded" || !verified_effective {
            (
                false,
                json!(op.job_id),
                json!("only a succeeded apply with verified runtime readback can be rolled back"),
                Value::Null,
            )
        } else if newer_success || snapshot.model.version != op.new_model_version.unwrap_or(0) {
            (
                false,
                json!(op.job_id),
                json!("a newer model/apply is current; blind rollback is refused"),
                Value::Null,
            )
        } else {
            match super::merged_rollback::load(state, &op.job_id) {
                super::merged_rollback::MergedRollbackLookup::Ready(loaded) => (
                    true,
                    json!(op.job_id),
                    Value::Null,
                    json!(loaded.record.model_before_version),
                ),
                super::merged_rollback::MergedRollbackLookup::Stale(reason) => {
                    (false, json!(op.job_id), json!(reason), Value::Null)
                }
                super::merged_rollback::MergedRollbackLookup::Missing => (
                    false,
                    json!(op.job_id),
                    json!("rollback snapshot is missing or already consumed"),
                    Value::Null,
                ),
            }
        };
    if active_job.is_some() {
        can_rollback = false;
        rollback_reason = json!("another calibration job is active; wait for its terminal state");
    }
    json!({
        "schema": "khaen-calibration-operation-view/v1",
        "project": project,
        "operation": op,
        "runtime": project_runtime_facts(state),
        "reconcile": {
            "verified": verified_effective,
            "persisted_status": op.status,
            "observed_matches": observed_matches,
            "graph_matches": observed_available && graph_matches,
            "version_matches": observed_available && version_matches,
            "reason": reconcile_reason,
        },
        "can_rollback": can_rollback,
        "rollback_job_id": rollback_job_id,
        "rollback_reason": rollback_reason,
        "rollback_restore_version": restore_version,
    })
}

/// GET /api/calibration/projects/{project_id}/operations/{operation_id}
pub(crate) async fn operation_by_id(
    State(state): State<std::sync::Arc<DaemonState>>,
    Path((project_id, operation_id)): Path<(String, String)>,
) -> Response {
    if !valid_project_id(&project_id) {
        return CalibrationError::invalid_request(
            "project",
            "project id must be 1-64 ASCII letters, digits, '-' or '_'",
        )
        .into_response();
    }
    let valid_operation = !operation_id.is_empty()
        && operation_id.len() <= 128
        && operation_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' || c == ':');
    if !valid_operation {
        return CalibrationError::invalid_request(
            "operation_id",
            "operation id must be 1-128 ASCII letters, digits, '-', '_', ':' or '.'",
        )
        .into_response();
    }
    match super::operations::list_project(state.state_dir(), &project_id)
        .into_iter()
        .find(|op| op.operation_id == operation_id)
    {
        Some(op) => Json(calibration_operation_view(&state, &project_id, &op)).into_response(),
        None => CalibrationError::new(
            StatusCode::NOT_FOUND,
            "operation_not_found",
            "no persisted calibration operation with this id in this project",
        )
        .into_response(),
    }
}

/// GET /api/calibration/projects/{project_id}/operations?intent_id=...
pub(crate) async fn operation_by_intent(
    State(state): State<std::sync::Arc<DaemonState>>,
    Path(project_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !valid_project_id(&project_id) {
        return CalibrationError::invalid_request(
            "project",
            "project id must be 1-64 ASCII letters, digits, '-' or '_'",
        )
        .into_response();
    }
    let Some(intent_id) = query
        .get("intent_id")
        .filter(|value| !value.is_empty() && value.len() <= 128)
    else {
        return CalibrationError::invalid_request(
            "intent_id",
            "intent_id query parameter is required and must be 1-128 characters",
        )
        .into_response();
    };
    match super::operations::find_intent(state.state_dir(), &project_id, intent_id) {
        Some(op) => Json(calibration_operation_view(&state, &project_id, &op)).into_response(),
        None => CalibrationError::new(
            StatusCode::NOT_FOUND,
            "operation_not_found",
            "no persisted calibration operation for this intent in this project",
        )
        .into_response(),
    }
}

/// POST /api/calibration/projects/{project_id}/operations/{operation_id}/reconcile
///
/// 显式对账是唯一会把未确认操作推进为 succeeded 的入口：必须重新读到实际运行图/版本同时等于
/// 已提交目标；读不到或不一致不改阶段、不报成功。不重写模型、不触发引擎/测量。
pub(crate) async fn operation_reconcile(
    State(state): State<std::sync::Arc<DaemonState>>,
    Path((project_id, operation_id)): Path<(String, String)>,
) -> Response {
    if !valid_project_id(&project_id) {
        return CalibrationError::invalid_request(
            "project",
            "project id must be 1-64 ASCII letters, digits, '-' or '_'",
        )
        .into_response();
    }
    let valid_operation = !operation_id.is_empty()
        && operation_id.len() <= 128
        && operation_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' || c == ':');
    if !valid_operation {
        return CalibrationError::invalid_request(
            "operation_id",
            "operation id must be 1-128 ASCII letters, digits, '-', '_', ':' or '.'",
        )
        .into_response();
    }
    let _flow = super::merged_rollback::lock_flow().await;
    let Some(mut operation) = super::operations::list_project(state.state_dir(), &project_id)
        .into_iter()
        .find(|operation| operation.operation_id == operation_id)
    else {
        return CalibrationError::new(
            StatusCode::NOT_FOUND,
            "operation_not_found",
            "no persisted calibration operation with this id in this project",
        )
        .into_response();
    };
    if operation.status == "succeeded" {
        return Json(calibration_operation_view(&state, &project_id, &operation)).into_response();
    }
    if !matches!(
        operation.status.as_str(),
        "applied_unverified" | "failed_verify" | "needs_reconcile"
    ) {
        return CalibrationError::new(
            StatusCode::CONFLICT,
            "operation_not_reconcilable",
            format!(
                "operation {} is {}; only a committed but unverified apply can be reconciled",
                operation.operation_id, operation.status
            ),
        )
        .with_detail("operation_id", json!(operation.operation_id))
        .with_detail("status", json!(operation.status))
        .into_response();
    }
    let (Some(expected_runtime_version), Some(expected_graph)) =
        (operation.runtime_version, operation.graph_id.clone())
    else {
        return CalibrationError::new(
            StatusCode::CONFLICT,
            "operation_still_unverified",
            "the operation has no committed runtime graph version and graph target to verify; it must not be reported as applied",
        )
        .with_detail("operation_id", json!(operation.operation_id))
        .with_detail("status", json!(operation.status))
        .into_response();
    };
    let readback = super::model_artifact::runtime_control_identity(&state);
    let actual_graph = readback.as_ref().and_then(|value| value.0.clone());
    let actual_version = readback.as_ref().and_then(|value| value.1);
    if actual_graph.as_deref() != Some(expected_graph.as_str())
        || actual_version != Some(expected_runtime_version)
    {
        return CalibrationError::new(
            StatusCode::CONFLICT,
            "operation_still_unverified",
            format!("runtime readback still does not confirm graph {expected_graph} / runtime version {expected_runtime_version}; operation remains {}", operation.status),
        )
        .with_detail("operation_id", json!(operation.operation_id))
        .with_detail("status", json!(operation.status))
        .with_detail("expected_graph_id", json!(expected_graph))
        .with_detail("actual_graph_id", json!(actual_graph))
        .with_detail("expected_version", json!(expected_runtime_version))
        .with_detail("actual_version", json!(actual_version))
        .into_response();
    }
    let mut receipt = operation
        .original_response
        .clone()
        .unwrap_or_else(|| json!({}));
    if let Some(object) = receipt.as_object_mut() {
        object.insert("operation_id".to_string(), json!(operation.operation_id));
        object.insert("operation_status".to_string(), json!("succeeded"));
        object.insert("reconciled_after_readback".to_string(), json!(true));
    }
    if let Err(error) =
        super::operations::record_success(state.state_dir(), &mut operation, receipt)
    {
        return CalibrationError::internal(format!("runtime confirmed the operation, but its succeeded status could not be persisted: {error}")).into_response();
    }
    Json(calibration_operation_view(&state, &project_id, &operation)).into_response()
}

/// GET /api/calibration/jobs/{id}
pub(crate) async fn job_detail(
    State(state): State<std::sync::Arc<DaemonState>>,
    Path(job_id): Path<String>,
) -> Response {
    if let Err(error) = validate_job_id(&job_id) {
        return error.into_response();
    }
    let hub = state.calibration();
    match hub.service().job(&job_id) {
        Ok(record) => {
            let job = job_json(&record);
            let mut body = json!({
                "schema": JOB_SCHEMA,
                "job": job,
                // docs/API.md §7 加法：详情顶层也暴露 result/artifacts/error（与 job 内同源）。
                "result": job["result"].clone(),
                "artifacts": job["artifacts"].clone(),
                "error": job["error"].clone(),
                "reasons": job_reasons(&record),
            });
            // 加法字段：rt-host 真实测量 job 的会话输入（离线 job 无此字段；离线输入仍走 inputs）。
            if record.kind == JOB_KIND_SINGLE_POINT_RT_HOST {
                if let Some(inputs) = hub.service().rt_host_inputs(&record.job_id) {
                    body["inputs_rt_host"] = json!({
                        "audible": inputs.audible,
                        "channels": inputs.channels,
                        "level_dbfs": inputs.level_dbfs,
                    });
                }
            }
            // 加法：求解 job 的输入与结果摘要（不测量；apply 是显式两阶段操作，
            // 判定恒 PREDICTED_ONLY）。
            if record.kind == JOB_KIND_CALIBRATION_SOLVE {
                if let Some(inputs) = hub.service().solve_inputs(&record.job_id) {
                    body["inputs_solve"] = solve_inputs_json(&inputs);
                }
                if let Some(summary) = hub.service().solve_summary(&record.job_id) {
                    body["solve"] = json!({
                        "project": summary.project,
                        "solution": {
                            "name": "solution.json",
                            "artifact": "projects/<project>/solution/solution.json",
                            "sha256": summary.solution_sha256,
                        },
                        "plan": {
                            "name": "plan.bin",
                            "artifact": "projects/<project>/plan/plan.bin",
                            "sha256": summary.plan_sha256,
                            "graph_id": summary.plan_graph_id,
                        },
                        "manifest_sha256": summary.manifest_sha256,
                        "channels": summary.channels,
                        "admission_accepted": summary.admission_accepted,
                        "verdict": summary.verdict,
                        "fit_warnings": summary.fit_warnings,
                        // 这里如实反映 apply 段（此前恒 false）。方案身份来自 job 报告，
                        // apply 回执来自 job.apply：两者是不同的事实，不互相推断。
                        "applied": record.apply.state == ApplyState::Applied,
                        "note": "the verdict is PREDICTED_ONLY (fit residual + admission budget): no remeasure/holdout was run, so this is not a measured PASS; the job itself never applies the plan (applying is a separate explicit two-phase control-plane operation on projects/<project>/plan/plan.bin, with solution.json / manifest.sha256 / job-report reconciliation first)",
                    });
                    // 派生自真实冻结请求/求解配置/产物，显示请求值、有效限额及其来源；
                    // 不把缺省硬上限说成用户预算，也不把实际消耗冒充限额。
                    let requested_ms = hub
                        .service()
                        .solve_inputs(&record.job_id)
                        .and_then(|inputs| inputs.total_latency_budget_ms);
                    let solution_path = state
                        .state_dir()
                        .join("projects")
                        .join(&summary.project)
                        .join("solves")
                        .join(&record.job_id)
                        .join("solution")
                        .join("solution.json");
                    let solution = std::fs::read(&solution_path)
                        .ok()
                        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
                    let sample_rate_hz = solution
                        .as_ref()
                        .and_then(|value| value.pointer("/plan/sample_rate_hz"))
                        .and_then(Value::as_u64)
                        .filter(|rate| *rate > 0);
                    let hard_limit_samples =
                        khaen_host::AdmissionLimits::default().max_latency_samples;
                    let requested_samples = solution.as_ref().map(|_| {
                        requested_ms.map(|ms| {
                            (ms * sample_rate_hz.unwrap_or(0) as f64 / 1000.0).floor() as u64
                        })
                    });
                    let effective_samples = if requested_ms.is_some() {
                        requested_samples.flatten()
                    } else {
                        Some(hard_limit_samples)
                    };
                    let effective_ms = if let Some(ms) = requested_ms {
                        Some(ms)
                    } else {
                        sample_rate_hz.map(|rate| hard_limit_samples as f64 * 1000.0 / rate as f64)
                    };
                    let measured_latency_samples = solution
                        .as_ref()
                        .and_then(|value| value.pointer("/admission/budget/latency_samples"))
                        .and_then(Value::as_u64);
                    body["solve"]["budget_echo"] = json!({
                        "requested_ms": requested_ms,
                        "requested_present": requested_ms.is_some(),
                        "effective_limit_ms": effective_ms,
                        "effective_limit_samples": effective_samples,
                        "source": if requested_ms.is_some() { "solve_request.total_latency_budget_ms" } else { "host_admission_hard_limit" },
                        "host_hard_limit_samples": hard_limit_samples,
                        "sample_rate_hz": sample_rate_hz,
                        "plan_latency_samples": measured_latency_samples,
                        "plan_latency_ms": measured_latency_samples.zip(sample_rate_hz).map(|(samples, rate)| samples as f64 * 1000.0 / rate as f64),
                        "basis": "solve job admission: requested explicit budget tightens the host hard limit; omitted means host hard limit. Final merged apply may additionally be constrained by the current model budget; inspect its receipt final_graph.budget_ms/budget_source for that separate operation.",
                    });
                    // 同一对象已落盘于本 job 不可变 solution.json；只读透传，不从当前工程/新解猜测。
                    if let Some(preview) = solution
                        .as_ref()
                        .and_then(|value| value.pointer("/solve/group_mapping_preview"))
                        .cloned()
                    {
                        body["solve"]["group_mapping_preview"] = preview;
                    }
                }
            }
            // D-038 加法：measure-only job 的工程与会话输入（不读上传、不碰 rt-host）。
            if record.kind == JOB_KIND_SINGLE_POINT_MEASURE {
                if let Some(inputs) = hub.service().measure_inputs(&record.job_id) {
                    body["inputs_measure"] = json!({
                        "project": inputs.project,
                        "channels": inputs.channels,
                        "level_dbfs": inputs.level_dbfs,
                        "sample_rate_hz": inputs.sample_rate_hz,
                    });
                }
            }
            ok_json(body)
        }
        Err(error) => error.into_response(),
    }
}

/// POST /api/calibration/jobs/{id}/cancel
pub(crate) async fn cancel_job(
    State(state): State<std::sync::Arc<DaemonState>>,
    Path(job_id): Path<String>,
) -> Response {
    if let Err(error) = validate_job_id(&job_id) {
        return error.into_response();
    }
    match state.calibration().service().cancel(&job_id) {
        Ok(record) => ok_json(json!({
            "job_id": record.job_id,
            "status": record.state.as_str(),
            "state": record.state.as_str(),
        })),
        Err(error) => error.into_response(),
    }
}

/// 单个 job 的 REST JSON（job 对象；缺失字段 null，原因在 job_reasons）。
fn job_json(record: &JobRecord) -> Value {
    // 步骤名按 job 种类取（离线 5 步 / rt-host 6 步）：固定用离线步骤会把 rt-host 的
    // sweep_capture/quality_check/solve_g 抹成 compile/levels/closed_loop 占位（不诚实）。
    let step_names = crate::calibration::service::job_step_names(&record.kind);
    let steps: Vec<Value> = step_names
        .iter()
        .map(|name| {
            let step = record
                .steps
                .iter()
                .find(|step| step.name == *name)
                .map(step_json)
                .unwrap_or_else(|| {
                    json!({
                        "name": name,
                        "status": "pending",
                        "started_at": Value::Null,
                        "finished_at": Value::Null,
                        "sha256": Value::Null,
                        "detail": Value::Null,
                    })
                });
            step
        })
        .collect();
    let artifacts: Vec<Value> = record
        .artifacts
        .iter()
        .take(MAX_LIST_ARTIFACTS)
        .map(|artifact| {
            json!({
                "name": artifact.name,
                "sha256": artifact.sha256,
                "bytes": artifact.bytes,
                "content_type": artifact
                    .content_type
                    .clone()
                    .unwrap_or_else(|| store::artifact_content_type(&artifact.name).to_string()),
                "downloadable": store::is_whitelisted_artifact(&artifact.name),
            })
        })
        .collect();
    json!({
        "id": record.job_id,
        "kind": record.kind,
        "status": record.state.as_str(),
        "step": record.active_step,
        "verdict": record.verdict,
        "created_at": record.created_at,
        "created_unix": record.created_unix,
        "started_at": record.started_at,
        "finished_at": record.finished_at,
        "updated_unix": record.updated_unix,
        "progress": record.progress,
        "duration_ms": record.duration_ms,
        "engine": record.engine,
        "steps": steps,
        "artifacts": artifacts,
        "inputs": record.inputs.as_ref().map(inputs_json),
        "result": record.result.as_ref().map(result_json),
        "error": record.error.as_ref().map(job_error_json),
        "reason": record.reasons.get("state").cloned(),
        "apply_state": record.apply.state.as_str(),
        "applied_version": record.apply.applied_version,
        // apply 是否已生效的布尔（apply_state 的机器可读简写；GET 详情直接看这一位）。
        "applied": record.apply.state == ApplyState::Applied,
        "apply": apply_json(&record.apply),
    })
}

fn step_json(step: &JobStep) -> Value {
    json!({
        "name": step.name,
        "status": step.state.as_str(),
        "started_at": step.started_at,
        "finished_at": step.finished_at,
        "sha256": step.sha256,
        "detail": step.detail,
    })
}

/// 求解 job 的 inputs 回显（原始请求形状：project/group_curves/stimulus/block_size/channels/fir，
/// 不补默认值——缺省由求解器按 StimulusSpec::default / DEFAULT_BLOCK_SIZE 解释）。
fn solve_inputs_json(inputs: &SolveJobInputs) -> Value {
    let mut value = json!({
        "project": inputs.project,
        "group_curves": inputs.group_curves,
        "stimulus": inputs
            .stimulus
            .as_ref()
            .map(|stimulus| serde_json::to_value(stimulus).unwrap_or(Value::Null))
            .unwrap_or(Value::Null),
        "block_size": inputs.block_size,
        "channels": inputs.channels,
        "fir": inputs.fir,
        "total_latency_budget_ms": inputs.total_latency_budget_ms,
    });
    if let Some(delays) = inputs
        .runtime_stage_delays_ms
        .as_ref()
        .filter(|delays| delays.is_provided())
    {
        value["runtime_stage_delays_ms"] = serde_json::to_value(delays).unwrap_or(Value::Null);
    }
    value
}

fn inputs_json(inputs: &JobInputs) -> Value {
    json!({
        "plan_sha": inputs.plan_sha,
        "baseline_upload_id": inputs.baseline_upload_id,
        "applied_upload_id": inputs.applied_upload_id,
        "centers_hz": inputs.centers_hz,
        "tolerance_db": inputs.tolerance_db,
        "min_bands": inputs.min_bands,
    })
}

fn result_json(result: &JobResult) -> Value {
    let bands: Vec<Value> = result
        .bands
        .iter()
        .map(|band| {
            json!({
                "hz": band.hz,
                "predicted_db": band.predicted_db,
                "observed_db": band.observed_db,
                "delta_db": band.delta_db,
                "missing": band.missing,
            })
        })
        .collect();
    json!({
        "verdict": result.verdict,
        "max_delta_db": result.max_delta_db,
        "compared_bands": result.compared_bands,
        "missing_bands": result.missing_bands,
        "violations": result.violations,
        "bands": bands,
        "design": result.design.as_ref().map(|design| json!({
            "residual": design.residual,
            "admission": {
                "accepted": design.admission_accepted,
                "code": design.admission_code,
                "reason": design.admission_reason,
            },
        })),
        "plan": result.plan.as_ref().map(|plan| json!({
            "sha256": plan.sha256,
            "graph_id": plan.graph_id,
        })),
        // 合同 §7：measured（上传录音）与 simulated（方案预测电平）必须如实分开标注。
        "measured": result.measured.as_ref().map(|measured| json!({
            "baseline_upload_id": measured.baseline_upload_id,
            "applied_upload_id": measured.applied_upload_id,
            "sample_rate_hz": measured.sample_rate_hz,
            "source": measured.source,
        })),
        "simulated": result.simulated.as_ref().map(|simulated| json!({
            "predicted_from": simulated.predicted_from,
            "plan_sha256": simulated.plan_sha256,
            "graph_id": simulated.graph_id,
        })),
    })
}

fn apply_json(apply: &JobApply) -> Value {
    json!({
        "state": apply.state.as_str(),
        "applied_version": apply.applied_version,
        "previous_version": apply.previous_version,
        "applied_at": apply.applied_at,
        "plan_sha256": apply.plan_sha256,
        // 最近一次 apply 尝试的结构化失败（稳定码 + 人读）；成功 apply 后为 null。
        "error": apply.error.as_ref().map(job_error_json),
    })
}

/// job 失败体：`{code, message}`，**只有确实有细节时**才多一个 `details`。
///
/// 为什么不无条件写 `"details": null`：REST 契约是"缺字段即可"（前端/脚本按键是否存在判断），
/// 给所有既有失败路径加一个 null 键等于改变响应形状；空对象也一样省略。
/// 细节来自 backend 的 `StageFailure.details`（例：measure job 的 `exit_code` / `worker_output` /
/// `device` / `holder_pid`），见 docs/API.md §7.2.1.2。
fn job_error_json(error: &JobError) -> Value {
    let mut object = Map::new();
    object.insert("code".to_string(), Value::String(error.code.clone()));
    object.insert("message".to_string(), Value::String(error.message.clone()));
    if let Some(details) = &error.details {
        if !details.is_empty() {
            let details: Map<String, Value> = details
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            object.insert("details".to_string(), Value::Object(details));
        }
    }
    Value::Object(object)
}

/// job 缺失字段的原因（服务给的原因 + daemon 推导，不编值）。
fn job_reasons(record: &JobRecord) -> Map<String, Value> {
    let mut reasons: BTreeMap<String, String> = record.reasons.clone();
    let state = record.state.as_str();
    let rt_host = record.kind == crate::calibration::service::JOB_KIND_SINGLE_POINT_RT_HOST;
    let measure = record.kind == crate::calibration::service::JOB_KIND_SINGLE_POINT_MEASURE;
    let solve = record.kind == JOB_KIND_CALIBRATION_SOLVE;
    insert_reason_if_null(
        &mut reasons,
        "verdict",
        record.verdict.is_none(),
        if measure {
            format!(
                "job is {state}: a measure-only job records captured WAV bytes + sha256 into the project directory and never reports a PASS (no closed-loop quality gate, no design, no plan)"
            )
        } else if solve {
            format!(
                "job is {state}: a solve job never reports a measured PASS (the design verdict is PREDICTED_ONLY, from fit residual + admission budget; no remeasure/holdout exists in this chain)"
            )
        } else if rt_host {
            format!(
                "job is {state}: a real measurement job reports no PASS (a closed-loop quality verdict is not wired yet; quality.json records available:false with the reason); design.json is a predicted-only design, never a measured PASS"
            )
        } else {
            format!("job is {state}: the verdict is produced by the closed_loop stage")
        },
    );
    insert_reason_if_null(
        &mut reasons,
        "created_at",
        record.created_at.is_none(),
        "the calibration backend did not report a creation timestamp",
    );
    insert_reason_if_null(
        &mut reasons,
        "started_at",
        record.started_at.is_none(),
        if record.state == JobState::Queued {
            "job has not started yet (queued)".to_string()
        } else {
            "the calibration backend did not report a start timestamp".to_string()
        },
    );
    insert_reason_if_null(
        &mut reasons,
        "finished_at",
        record.finished_at.is_none(),
        if record.state.is_terminal() {
            "the calibration backend did not report a finish timestamp".to_string()
        } else {
            format!("job is not finished yet (state={state})")
        },
    );
    insert_reason_if_null(
        &mut reasons,
        "duration_ms",
        record.duration_ms.is_none(),
        "duration_ms is derived by the backend from its stage timestamps; it is null until those exist",
    );
    insert_reason_if_null(
        &mut reasons,
        "engine",
        record.engine.is_none(),
        if solve {
            "a solve job runs inside this daemon process (offline PEQ fit + plan compile): it opens no audio engine, so there is no engine name to report"
        } else if measure {
            "the measurement tool name is copied from the tool receipt/index once the measurement completes; the daemon does not invent an engine"
        } else if rt_host {
            "the rt-host engine name is copied from the cal_status reply once the measurement completes; the daemon does not invent an engine"
        } else {
            "offline single-point jobs do not open an audio engine in the daemon process; engine is reported by the job backend when it has one"
        },
    );
    insert_reason_if_null(
        &mut reasons,
        "inputs",
        record.inputs.is_none(),
        if solve {
            "solve jobs take no uploaded recordings and no rt-host session inputs: project/group_curves/stimulus/block_size/channels/fir are echoed as inputs_solve"
        } else if measure {
            "measure-only jobs take no uploaded recordings and no rt-host session inputs: project/channels/level_dbfs/sample_rate_hz are echoed as inputs_measure"
        } else if rt_host {
            "rt-host measurement jobs take no uploaded recordings: session inputs (audible/channels/level_dbfs) are echoed as inputs_rt_host"
        } else {
            "the calibration backend did not persist the job inputs; the daemon only echoes what the backend reports"
        },
    );
    insert_reason_if_null(
        &mut reasons,
        "result",
        record.result.is_none(),
        if solve {
            format!(
                "job is {state}: a solve job has no closed-loop comparison result; it writes projects/<project>/solution/solution.json + projects/<project>/plan/plan.bin (sealed by projects/<project>/manifest.sha256) and the job's own evidence is report.json; the design verdict is PREDICTED_ONLY, not a measured PASS"
            )
        } else if measure {
            format!(
                "job is {state}: measure-only jobs have no closed-loop comparison result; the captured WAV files live in projects/<id>/measurement/capture/ and are sealed by projects/<id>/manifest.sha256, and the job's evidence is capture-index.json + report.json"
            )
        } else if rt_host {
            format!(
                "job is {state}: rt-host measurement jobs have no closed-loop comparison result (a predicted-only solve design is in design.json, a verified but unapplied plan is in plan.bin/compile-report.json; applying is a separate explicit two-phase operation); measurement evidence is in measurement.json/quality.json/design.json/report.json"
            )
        } else {
            format!(
                "job is {state}: analysis results exist after the closed_loop and bundle stages"
            )
        },
    );
    insert_reason_if_null(
        &mut reasons,
        "apply.applied_version",
        record.apply.applied_version.is_none(),
        "job has not been applied to the control plane (apply_state=not_applied)".to_string(),
    );
    insert_reason_if_null(
        &mut reasons,
        "apply.previous_version",
        record.apply.previous_version.is_none(),
        "no version was running before the job was applied",
    );
    insert_reason_if_null(
        &mut reasons,
        "apply.plan_sha256",
        record.apply.plan_sha256.is_none(),
        "the job has not been applied, so there is no applied plan sha256 yet",
    );
    reasons
        .into_iter()
        .map(|(key, value)| (key, Value::String(value)))
        .collect()
}

// ---------------------------------------------------------------------------
// apply / rollback（两阶段：服务取 plan/目标版本 → 现有控制面 prepare/commit）
// ---------------------------------------------------------------------------

/// POST /api/calibration/jobs/{id}/apply
///
/// 无 stage 字段 = 旧单发语义（prepare+commit 一次完成，现有前端/测试兼容）；
/// stage=prepare|commit|abort = 两阶段（token 只能消费一次；apply 按 host_link.target 路由）。
pub(crate) async fn apply_job(
    State(state): State<std::sync::Arc<DaemonState>>,
    Path(job_id): Path<String>,
    body: Body,
) -> Response {
    if let Err(error) = validate_job_id(&job_id) {
        return error.into_response();
    }
    let parsed = parse_staged_request(body).await;
    // 与合并 apply / rollback 共用同一把流程锁，避免并发读同一旧版本或回滚中插入新合并。
    let _flow = super::merged_rollback::lock_flow().await;
    match parsed {
        Ok(StagedRequest::Legacy) => apply_flow(&state, &job_id).await,
        Ok(StagedRequest::Prepare) => apply_prepare(&state, &job_id).await,
        Ok(StagedRequest::Commit { engine_token }) => {
            apply_commit(&state, &job_id, &engine_token).await
        }
        Ok(StagedRequest::Abort { engine_token }) => {
            apply_abort(&state, &job_id, &engine_token).await
        }
        Err(error) => error.into_response(),
    }
}

/// POST /api/calibration/wizard/apply {job_id?}
pub(crate) async fn wizard_apply(
    State(state): State<std::sync::Arc<DaemonState>>,
    body: Body,
) -> Response {
    let value = match read_json_body(body).await {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };
    let job_id = match value {
        Value::Null => None,
        Value::Object(object) => {
            if let Err(error) = reject_unknown_fields(&object, &["job_id"], "") {
                return error.into_response();
            }
            match object.get("job_id") {
                None | Some(Value::Null) => None,
                Some(Value::String(job_id)) => {
                    if let Err(error) = validate_job_id(job_id) {
                        return error.into_response();
                    }
                    Some(job_id.clone())
                }
                Some(_) => {
                    return CalibrationError::invalid_request(
                        "job_id",
                        "job_id must be a string or null",
                    )
                    .into_response()
                }
            }
        }
        _ => {
            return CalibrationError::invalid_request("<body>", "body must be a JSON object")
                .into_response()
        }
    };
    let job_id = match job_id {
        Some(job_id) => job_id,
        None => {
            let calibration = state.calibration().status();
            if !calibration.wired {
                return CalibrationError::not_wired(
                    calibration
                        .reason
                        .as_deref()
                        .unwrap_or(crate::calibration::NOT_WIRED_REASON),
                )
                .into_response();
            }
            match calibration.last_job_id {
                Some(job_id) => job_id,
                None => {
                    return CalibrationError::no_applicable_job(
                        "body has no job_id and no calibration job has run yet",
                    )
                    .into_response()
                }
            }
        }
    };
    let _flow = super::merged_rollback::lock_flow().await;
    apply_flow(&state, &job_id).await
}

async fn apply_flow(state: &std::sync::Arc<DaemonState>, job_id: &str) -> Response {
    let service = std::sync::Arc::clone(state.calibration().service());
    // 1) 服务侧校验 job 状态并给出 plan 引用。
    let apply_plan = match service.apply(job_id) {
        Ok(plan) => plan,
        Err(error) => return error.into_response(),
    };
    // 2) 记录 apply 前的运行状态（snapshot：回滚目标）。
    let before = control_status(state).await;
    let plan_path = apply_plan.plan_path.to_string_lossy().to_string();
    // 3) 控制面两阶段：prepare -> commit（按 host_link.target 路由：process=进程内，
    //    rt-host=控制通道；绝不把 rt-host 的 apply 打到 daemon 进程内引擎）。
    let prepare = match control_prepare_plan(state, &plan_path, &apply_plan.plan_sha256).await {
        Ok(prepare) => prepare,
        Err(response) => return response,
    };
    let Some(engine_token) = prepare["engine_token"].as_str() else {
        return CalibrationError::internal("control plane prepare response has no engine_token")
            .into_response();
    };
    // 先 commit（process 目标下是同步的，不引入 await 空隙让别人顶掉草稿），
    // 再 best-effort 记录方案元数据；记录失败不影响已成功的 commit。
    let commit = match control_commit(state, engine_token).await {
        Ok(commit) => commit,
        Err(response) => {
            // apply 草稿已签发但 commit 被拒绝；best-effort abort 清掉引擎草稿/旧 token。
            let _ = control_abort(state, engine_token).await;
            return response;
        }
    };
    crate::record_prepared_plan(state, plan_path.clone()).await;
    crate::record_commit(state, &commit);
    let readback = control_status(state).await;
    let version = commit["version"].as_u64();
    let graph_id = commit["graph_id"].as_str().unwrap_or_default().to_string();
    let previous_version = before["actual_version"].as_u64();
    let applied_at = now_rfc3339();
    let mut reasons: BTreeMap<String, String> = BTreeMap::new();
    reasons.insert(
        "snapshot.sha256".to_string(),
        "the control plane status does not expose the running plan sha256; only version/graph_id are available".to_string(),
    );
    let job_json = match version {
        Some(version) => {
            let applied = AppliedVersion {
                version,
                graph_id: graph_id.clone(),
                previous_version,
            };
            match service.apply_committed(job_id, &applied) {
                Ok(record) => {
                    reasons.extend(record.reasons.clone());
                    // raw apply 已取代这个 job 之前的 merged apply，旧快照不再有效。
                    super::merged_rollback::discard(state, job_id);
                    json!({
                        "schema": JOB_SCHEMA,
                        "job": job_json(&record),
                    })
                }
                Err(error) => {
                    // 控制面已经生效；回写失败只影响 job 记录，不能让调用方以为没生效。
                    reasons.insert(
                        "job".to_string(),
                        format!(
                            "the plan was applied but the calibration service could not record it: {}",
                            error.message()
                        ),
                    );
                    Value::Null
                }
            }
        }
        None => {
            reasons.insert(
                "applied_version".to_string(),
                "control plane commit response has no version field".to_string(),
            );
            Value::Null
        }
    };
    ok_json(json!({
        "applied": true,
        "job_id": job_id,
        "applied_version": version,
        "applied_block": commit["applied_block"].clone(),
        "graph_id": graph_id,
        "sha256": apply_plan.plan_sha256,
        "snapshot": {
            "version": previous_version,
            "graph_id": before["graph_id"].clone(),
            "sha256": Value::Null,
        },
        "ack": { "synthetic": false, "actual": true },
        "readback": readback,
        "applied_at": applied_at,
        "job": job_json,
    "reasons": reasons.into_iter().map(|(key, value)| (key, Value::String(value))).collect::<Map<String, Value>>(),
    }))
}

/// POST /api/calibration/jobs/{id}/rollback
///
/// 无 stage 字段 = 旧单发语义（prepare+commit 一次完成，现有前端/测试兼容）；
/// stage=prepare|commit|abort = 两阶段（token 只能消费一次；按 host_link.target 路由）。
pub(crate) async fn rollback_job(
    State(state): State<std::sync::Arc<DaemonState>>,
    Path(job_id): Path<String>,
    body: Body,
) -> Response {
    if let Err(error) = validate_job_id(&job_id) {
        return error.into_response();
    }
    let parsed = parse_staged_request(body).await;
    let _flow = super::merged_rollback::lock_flow().await;
    match parsed {
        Ok(StagedRequest::Legacy) => rollback_flow(&state, &job_id).await,
        Ok(StagedRequest::Prepare) => rollback_prepare(&state, &job_id).await,
        Ok(StagedRequest::Commit { engine_token }) => {
            rollback_commit(&state, &job_id, &engine_token).await
        }
        Ok(StagedRequest::Abort { engine_token }) => {
            rollback_abort(&state, &job_id, &engine_token).await
        }
        Err(error) => error.into_response(),
    }
}

/// 旧单发语义的 rollback 流程（prepare -> commit 一次完成）。
async fn rollback_flow(state: &std::sync::Arc<DaemonState>, job_id: &str) -> Response {
    let state = std::sync::Arc::clone(state);
    let job_id = job_id.to_string();
    let service = std::sync::Arc::clone(state.calibration().service());
    let target = match service.rollback(&job_id) {
        Ok(target) => target,
        Err(error) => {
            // merged apply 不把 job 标成 applied，service.rollback 因此返回
            // rollback_unavailable。若该 job 留有合并前快照且当前模型仍是合并后的版本，
            // 走模型/产物级回滚；其它情况保留原来的错误响应。
            if error.code() == crate::calibration::service::code::ROLLBACK_UNAVAILABLE {
                match super::merged_rollback::load(&state, &job_id) {
                    super::merged_rollback::MergedRollbackLookup::Ready(loaded) => {
                        return rollback_merged_flow(&state, &job_id, loaded).await;
                    }
                    super::merged_rollback::MergedRollbackLookup::Stale(reason) => {
                        return CalibrationError::rollback_unavailable(
                            &job_id,
                            format!("merged apply rollback is no longer available: {reason}"),
                        )
                        .into_response();
                    }
                    super::merged_rollback::MergedRollbackLookup::Missing => {}
                }
            }
            return error.into_response();
        }
    };
    let before = control_status(&state).await;
    let prepare = match control_rollback(&state, Some(target.target_version)).await {
        Ok(prepare) => prepare,
        Err(response) => return response,
    };
    let Some(engine_token) = prepare["engine_token"].as_str() else {
        return CalibrationError::internal("control plane rollback response has no engine_token")
            .into_response();
    };
    let commit = match control_commit(&state, engine_token).await {
        Ok(commit) => commit,
        Err(response) => {
            // commit 失败后引擎可能仍握着已签发的 rollback 草稿；best-effort abort，
            // 避免旧 token 还能被重放 commit（rt-host 的 rollback_json 会覆盖旧草稿，
            // 下一次 prepare 并不依赖这里；这是清理，不是硬阻塞的唯一修复）。
            let _ = control_abort(&state, engine_token).await;
            return response;
        }
    };
    crate::record_commit(&state, &commit);
    // 原始 apply 的 job 不可能同时保留有效的 merged 快照；清掉同 job 的遗留快照，
    // 防止 raw rollback 后再次调用 rollback 时误走 merged 分支。
    super::merged_rollback::discard(&state, &job_id);
    let readback = control_status(&state).await;
    let version = commit["version"].as_u64();
    let graph_id = commit["graph_id"].as_str().unwrap_or_default().to_string();
    let rolled_back_at = now_rfc3339();
    let mut reasons: BTreeMap<String, String> = BTreeMap::new();
    reasons.insert(
        "sha256".to_string(),
        "the control plane rollback response does not expose the restored plan sha256; only version/graph_id are available".to_string(),
    );
    reasons.insert(
        "snapshot".to_string(),
        format!(
            "rollback target was version {}; the pre-rollback running version was {} (reported by control status, may be null)",
            target.target_version,
            before["actual_version"]
                .as_u64()
                .map(|version| version.to_string())
                .unwrap_or_else(|| "unknown".to_string())
        ),
    );
    let job_value = match version {
        Some(version) => {
            let applied = AppliedVersion {
                version,
                graph_id: graph_id.clone(),
                previous_version: Some(target.target_version),
            };
            match service.rollback_committed(&job_id, &applied) {
                Ok(record) => json!({
                    "schema": JOB_SCHEMA,
                    "job": job_json(&record),
                }),
                Err(error) => {
                    reasons.insert(
                        "job".to_string(),
                        format!(
                            "the plan was rolled back but the calibration service could not record it: {}",
                            error.message()
                        ),
                    );
                    Value::Null
                }
            }
        }
        None => Value::Null,
    };
    ok_json(json!({
        "rolled_back": true,
        "job_id": job_id,
        "restored_version": target.target_version,
        "applied_version": version,
        "graph_id": graph_id,
        "sha256": Value::Null,
        "readback": readback,
        "rolled_back_at": rolled_back_at,
        "job": job_value,
        "reasons": reasons.into_iter().map(|(key, value)| (key, Value::String(value))).collect::<Map<String, Value>>(),
    }))
}

/// 真实 daemon 的 merged apply → legacy rollback。
///
/// 顺序：先按合并前的控制面版本 prepare（拿不到 token 时不改磁盘）→ 恢复旧产物/旧 model →
/// commit 引擎；commit 失败则把 model/产物恢复成合并后的快照。成功后 job 以 rolled_back 记账，
/// 并删除快照；响应形状与 raw rollback 的 legacy 流程一致。
/// 合并应用之前没有控制面版本（离线/一次性栈）：恢复旧 model 与旧产物，重新编译并下发旧模型，
/// 再核对实际运行图；最后把磁盘 model.json 恢复成逐字节旧版本。失败不留下半回滚。
async fn rollback_merged_without_prior_control_version(
    state: &std::sync::Arc<DaemonState>,
    job_id: &str,
    loaded: super::merged_rollback::LoadedMergedRollback,
) -> Response {
    let current = match super::merged_rollback::capture_state(state) {
        Ok(current) => current,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = super::merged_rollback::restore_state(
        state,
        &loaded.previous_model_bytes,
        loaded.previous_artifact.as_deref(),
    ) {
        return error.into_response();
    }
    let restored_model: crate::model::Model =
        match serde_json::from_slice(&loaded.previous_model_bytes) {
            Ok(model) => model,
            Err(error) => {
                let _ = super::merged_rollback::restore_state(
                    state,
                    &current.model_bytes,
                    current.artifact.as_deref(),
                );
                return CalibrationError::internal(format!(
                    "cannot parse rollback model backup: {error}"
                ))
                .into_response();
            }
        };
    let applied = match crate::model::apply_model(state, restored_model) {
        Ok(applied) => applied,
        Err(error) => {
            let _ = super::merged_rollback::restore_state(
                state,
                &current.model_bytes,
                current.artifact.as_deref(),
            );
            return error.into_response();
        }
    };
    if let Err(error) = super::merged_rollback::restore_state(
        state,
        &loaded.previous_model_bytes,
        loaded.previous_artifact.as_deref(),
    ) {
        let _ = super::merged_rollback::restore_state(
            state,
            &current.model_bytes,
            current.artifact.as_deref(),
        );
        return error.into_response();
    }
    let mut readback = control_status(state).await;
    if readback.get("graph_id").and_then(Value::as_str).is_none()
        && state.host_link().target() == Target::Process
    {
        // 进程内测试引擎没有音频驱动线程：真实处理一块，使已 commit 的方案在块边界生效后再读回。
        let mut control = state.control();
        let format = control
            .status_json()
            .get("format")
            .cloned()
            .unwrap_or(Value::Null);
        let frames = format
            .get("block_size")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let channels = format
            .get("input_channels")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        if frames > 0 && channels > 0 {
            let input = vec![0.0f32; frames * channels];
            if control.engine_mut().run_block(&input).is_ok() {
                readback = control.status_json();
            }
        }
    }
    let actual_graph = readback.get("graph_id").and_then(Value::as_str);
    if actual_graph != Some(applied.graph_id.as_str()) {
        let _ = super::merged_rollback::restore_state(
            state,
            &current.model_bytes,
            current.artifact.as_deref(),
        );
        return CalibrationError::internal(format!(
            "restored plan graph {} was not confirmed by the engine (actual {:?}, status={}); original state restored",
            applied.graph_id, actual_graph, readback
        )).into_response();
    }
    let rolled_back_at = now_rfc3339();
    let mut reasons = std::collections::BTreeMap::new();
    let applied_record = AppliedVersion {
        version: applied.model.version,
        graph_id: applied.graph_id.clone(),
        previous_version: Some(loaded.record.model_before_version),
    };
    let job_value = match state
        .calibration()
        .service()
        .rollback_committed(job_id, &applied_record)
    {
        Ok(record) => json!({"schema": JOB_SCHEMA, "job": job_json(&record)}),
        Err(error) => {
            reasons.insert(
                "job".to_string(),
                format!(
                    "the restored model is running, but rollback bookkeeping failed: {}",
                    error.message()
                ),
            );
            Value::Null
        }
    };
    let response = json!({
        "rolled_back": true,
        "job_id": job_id,
        "restored_version": loaded.record.model_before_version,
        "applied_version": applied.model.version,
        "graph_id": applied.graph_id,
        "sha256": Value::Null,
        "readback": readback,
        "rolled_back_at": rolled_back_at,
        "job": job_value,
        "reasons": reasons,
    });
    if let Err(error) = super::operations::record(state.state_dir(), "rollback", job_id, &response)
    {
        return CalibrationError::internal(format!(
            "rollback succeeded but its receipt could not be persisted: {error}"
        ))
        .into_response();
    }
    if let Err(error) = super::operations::mark_rolled_back(state.state_dir(), job_id) {
        return CalibrationError::internal(format!(
            "rollback succeeded but its v2 operation state could not be persisted: {error}"
        ))
        .into_response();
    }
    ok_json(response)
}

async fn rollback_merged_flow(
    state: &std::sync::Arc<DaemonState>,
    job_id: &str,
    loaded: super::merged_rollback::LoadedMergedRollback,
) -> Response {
    if loaded.record.previous_control_version == 0 {
        return rollback_merged_without_prior_control_version(state, job_id, loaded).await;
    }
    let current = match super::merged_rollback::capture_state(state) {
        Ok(current) => current,
        Err(error) => return error.into_response(),
    };
    let prepare = match control_rollback(state, Some(loaded.record.previous_control_version)).await
    {
        Ok(prepare) => prepare,
        Err(response) => return response,
    };
    let Some(engine_token) = prepare["engine_token"].as_str() else {
        return CalibrationError::internal("control plane rollback response has no engine_token")
            .into_response();
    };
    if let Err(error) = super::merged_rollback::restore_state(
        state,
        &loaded.previous_model_bytes,
        loaded.previous_artifact.as_deref(),
    ) {
        let _ = super::merged_rollback::restore_state(
            state,
            &current.model_bytes,
            current.artifact.as_deref(),
        );
        // restore 或 commit 失败时引擎可能仍握着刚签发的 rollback 草稿；
        // best-effort abort 清掉它（rt-host 的下一次 rollback prepare 会覆盖旧草稿，
        // 但遗留 token 仍可被重放 commit；staged 路径同样需要清理）。
        let _ = control_abort(state, engine_token).await;
        return error.into_response();
    }
    let commit = match control_commit(state, engine_token).await {
        Ok(commit) => commit,
        Err(response) => {
            // 引擎没有切到旧版本：恢复合并后的 model/产物，保持回滚前现场。
            let _ = super::merged_rollback::restore_state(
                state,
                &current.model_bytes,
                current.artifact.as_deref(),
            );
            let _ = control_abort(state, engine_token).await;
            return response;
        }
    };
    crate::record_commit(state, &commit);
    super::merged_rollback::discard(state, job_id);
    let readback = control_status(state).await;
    let version = commit["version"].as_u64();
    let graph_id = commit["graph_id"].as_str().unwrap_or_default().to_string();
    let rolled_back_at = now_rfc3339();
    let mut reasons: BTreeMap<String, String> = BTreeMap::new();
    reasons.insert(
        "sha256".to_string(),
        "the control plane rollback response does not expose the restored plan sha256; only version/graph_id are available".to_string(),
    );
    reasons.insert(
        "merged_rollback".to_string(),
        format!(
            "restored model.json version {} -> {} and calibration artifact from the snapshot saved before merged apply (previous_control_version={})",
            loaded.record.model_after_version,
            loaded.record.model_before_version,
            loaded.record.previous_control_version
        ),
    );
    let service = std::sync::Arc::clone(state.calibration().service());
    let job_value = match version {
        Some(version) => {
            let applied = AppliedVersion {
                version,
                graph_id: graph_id.clone(),
                previous_version: Some(loaded.record.previous_control_version),
            };
            match service.rollback_committed(job_id, &applied) {
                Ok(record) => json!({
                    "schema": JOB_SCHEMA,
                    "job": job_json(&record),
                }),
                Err(error) => {
                    reasons.insert(
                        "job".to_string(),
                        format!(
                            "the plan was rolled back and model restored, but the calibration service could not record it: {}",
                            error.message()
                        ),
                    );
                    Value::Null
                }
            }
        }
        None => {
            reasons.insert(
                "job".to_string(),
                "the control plane rollback response has no version, so the calibration service was not updated".to_string(),
            );
            Value::Null
        }
    };
    let response = json!({
        "rolled_back": true,
        "job_id": job_id,
        "restored_version": loaded.record.previous_control_version,
        "applied_version": version,
        "graph_id": graph_id,
        "sha256": Value::Null,
        "readback": readback,
        "rolled_back_at": rolled_back_at,
        "job": job_value,
        "reasons": reasons.into_iter().map(|(key, value)| (key, Value::String(value))).collect::<Map<String, Value>>(),
    });
    if let Err(error) = super::operations::record(state.state_dir(), "rollback", job_id, &response)
    {
        return CalibrationError::internal(format!(
            "rollback succeeded but its durable operation receipt could not be written: {error}"
        ))
        .into_response();
    }
    if let Err(error) = super::operations::mark_rolled_back(state.state_dir(), job_id) {
        return CalibrationError::internal(format!(
            "rollback succeeded but its v2 operation state could not be persisted: {error}"
        ))
        .into_response();
    }
    ok_json(response)
}

// ---------------------------------------------------------------------------
// 两阶段控制面路由（process / rt-host）与 apply/rollback staged 流程
// ---------------------------------------------------------------------------

/// apply/rollback 请求体的 stage 分支（无 stage = 旧单发语义）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum StagedRequest {
    /// 旧单发：prepare+commit 一次完成。
    Legacy,
    /// 只 prepare，返回 token。
    Prepare,
    /// 用 prepare 的 token 生效。
    Commit { engine_token: String },
    /// 丢弃 prepare 的草稿。
    Abort { engine_token: String },
}

/// 读 apply/rollback 请求体：空 body / 无 stage = Legacy；其它严格校验（未知字段 400）。
async fn parse_staged_request(body: Body) -> Result<StagedRequest, CalibrationError> {
    let value = read_json_body(body).await?;
    let object = match value {
        Value::Null => return Ok(StagedRequest::Legacy),
        Value::Object(object) => object,
        _ => {
            return Err(CalibrationError::invalid_request(
                "<body>",
                "request body must be a JSON object or empty",
            ))
        }
    };
    reject_unknown_fields(&object, &["stage", "engine_token"], "")?;
    let Some(stage) = object.get("stage") else {
        if object.contains_key("engine_token") {
            return Err(CalibrationError::invalid_request(
                "stage",
                "engine_token requires stage \"commit\" or stage \"abort\"",
            ));
        }
        return Ok(StagedRequest::Legacy);
    };
    let stage = stage
        .as_str()
        .ok_or_else(|| CalibrationError::invalid_request("stage", "stage must be a string"))?;
    match stage {
        "prepare" => Ok(StagedRequest::Prepare),
        "commit" => Ok(StagedRequest::Commit {
            engine_token: required_string(&object, "engine_token")?,
        }),
        "abort" => Ok(StagedRequest::Abort {
            engine_token: required_string(&object, "engine_token")?,
        }),
        other => Err(CalibrationError::invalid_request(
            "stage",
            format!("unknown stage {other:?}: expected prepare, commit or abort"),
        )),
    }
}

/// 未知/已消费 token（409 engine_token_invalid；不泄露其它 job 的草稿信息）。
fn engine_token_invalid(engine_token: &str) -> CalibrationError {
    CalibrationError::new(
        StatusCode::CONFLICT,
        super::service::code::ENGINE_TOKEN_INVALID,
        format!(
            "engine_token {engine_token:?} is unknown or was already consumed: it must come from a prepare response of this same job"
        ),
    )
}

/// 控制面 prepare（方案草稿）：process 目标走进程内控制线程，rt-host 目标走控制通道转发。
#[allow(clippy::result_large_err)] // Err 是已经构造好的 axum Response：必须原样保留转发状态码/错误体
async fn control_prepare_plan(
    state: &std::sync::Arc<DaemonState>,
    plan_path: &str,
    plan_sha256: &str,
) -> Result<Value, Response> {
    if state.host_link().target() == Target::Process {
        return state
            .control()
            .prepare_json(plan_path, plan_sha256)
            .map_err(|error| error_response(error).into_response());
    }
    if let Err(reason) = crate::plan_abi::ensure_plan_abi_supported(state, plan_path) {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({
                "ok": false,
                "error": crate::plan_abi::PLAN_ABI_UNSUPPORTED,
                "message": reason,
            })),
        )
            .into_response());
    }
    let reply = crate::forward(
        state,
        json!({ "op": "prepare", "plan_path": plan_path, "plan_sha256": plan_sha256 }),
    )
    .await;
    control_reply(reply)
}

/// 控制面 commit（块边界生效）。
#[allow(clippy::result_large_err)] // Err 是已经构造好的 axum Response：必须原样保留转发状态码/错误体
async fn control_commit(
    state: &std::sync::Arc<DaemonState>,
    engine_token: &str,
) -> Result<Value, Response> {
    if state.host_link().target() == Target::Process {
        return state
            .control()
            .commit_json(engine_token)
            .map_err(|error| error_response(error).into_response());
    }
    let reply = crate::forward(
        state,
        json!({ "op": "commit", "engine_token": engine_token }),
    )
    .await;
    control_reply(reply)
}

/// 控制面 abort（丢弃草稿）。
#[allow(clippy::result_large_err)] // Err 是已经构造好的 axum Response：必须原样保留转发状态码/错误体
async fn control_abort(
    state: &std::sync::Arc<DaemonState>,
    engine_token: &str,
) -> Result<Value, Response> {
    if state.host_link().target() == Target::Process {
        return state
            .control()
            .abort_json(engine_token)
            .map_err(|error| error_response(error).into_response());
    }
    let reply = crate::forward(
        state,
        json!({ "op": "abort", "engine_token": engine_token }),
    )
    .await;
    control_reply(reply)
}

/// 控制面 rollback 草稿（第一个阶段）。
#[allow(clippy::result_large_err)] // Err 是已经构造好的 axum Response：必须原样保留转发状态码/错误体
async fn control_rollback(
    state: &std::sync::Arc<DaemonState>,
    target: Option<u64>,
) -> Result<Value, Response> {
    if state.host_link().target() == Target::Process {
        return state
            .control()
            .rollback_json(target)
            .map_err(|error| error_response(error).into_response());
    }
    let mut request = json!({ "op": "rollback" });
    if let Some(version) = target {
        request["target"] = json!(version);
    }
    control_reply(crate::forward(state, request).await)
}

/// 当前控制面 status 快照（拿不到返回 null，由调用方如实处理）。
async fn control_status(state: &std::sync::Arc<DaemonState>) -> Value {
    if state.host_link().target() == Target::Process {
        // 与 runtime_control_identity 同一隔离替身规则：仅 debug + 显式验收开关时驱动一个零块，
        // 让 rollback commit 的待生效图真实跨过块边界；生产/一般开发读状态绝不驱动引擎。
        #[cfg(debug_assertions)]
        {
            let mut control = state.control();
            if std::env::var_os("KHAEN_CALIBRATION_E2E_PUMP_GRAPH").is_some() {
                let _ = control.run_one_block_for_isolated_calibration_test();
            }
            return control.status_json();
        }
        #[cfg(not(debug_assertions))]
        return state.control().status_json();
    }
    let worker = std::sync::Arc::clone(state);
    match tokio::task::spawn_blocking(move || worker.host_link().status_snapshot()).await {
        Ok(LinkSnapshot::Socket { status, .. }) => status,
        _ => Value::Null,
    }
}

/// 转发应答 -> 成功取 body / 失败原样返回（保留 rt-host 的业务错误码与 HTTP 映射）。
#[allow(clippy::result_large_err)] // Err 是已经构造好的 axum Response（转发状态码/错误体原样保留）
fn control_reply((status, Json(body)): (StatusCode, Json<Value>)) -> Result<Value, Response> {
    if status.is_success() {
        Ok(body)
    } else {
        Err((status, Json(body)).into_response())
    }
}

/// apply 第一阶段：job 产物 -> 控制面 prepare 草稿 + 一次性 token。
async fn apply_prepare(state: &std::sync::Arc<DaemonState>, job_id: &str) -> Response {
    let service = std::sync::Arc::clone(state.calibration().service());
    let apply_plan = match service.apply(job_id) {
        Ok(plan) => plan,
        Err(error) => return error.into_response(),
    };
    let before = control_status(state).await;
    let plan_path = apply_plan.plan_path.to_string_lossy().to_string();
    let prepare = match control_prepare_plan(state, &plan_path, &apply_plan.plan_sha256).await {
        Ok(prepare) => prepare,
        Err(response) => return response,
    };
    let Some(engine_token) = prepare["engine_token"].as_str().map(str::to_string) else {
        return CalibrationError::internal("control plane prepare response has no engine_token")
            .into_response();
    };
    crate::record_prepared_plan(state, plan_path).await;
    let previous_version = before["actual_version"].as_u64();
    state.calibration().staging().stage(StagedControlOp {
        job_id: job_id.to_string(),
        kind: StagedControlKind::Apply,
        control_token: engine_token.clone(),
        plan_sha256: Some(apply_plan.plan_sha256.clone()),
        target_version: None,
        previous_version,
        merged_rollback: false,
        created_at: now_rfc3339(),
    });
    let mut body = prepare;
    if let Some(object) = body.as_object_mut() {
        object.insert("stage".to_string(), json!("prepare"));
        object.insert("job_id".to_string(), json!(job_id));
        object.insert("plan_sha256".to_string(), json!(apply_plan.plan_sha256));
        object.insert("previous_version".to_string(), json!(previous_version));
        object.insert("engine_token".to_string(), json!(engine_token));
    }
    ok_json(body)
}

/// apply 第二阶段：commit 生效并回写 job apply 记录。
async fn apply_commit(
    state: &std::sync::Arc<DaemonState>,
    job_id: &str,
    engine_token: &str,
) -> Response {
    let Some(op) =
        state
            .calibration()
            .staging()
            .take(engine_token, job_id, StagedControlKind::Apply)
    else {
        return engine_token_invalid(engine_token).into_response();
    };
    let commit = match control_commit(state, engine_token).await {
        Ok(commit) => commit,
        Err(response) => {
            // staged apply 的 daemon token 已在 take() 里消费；commit 被拒时
            // 引擎还握着 apply 草稿，best-effort abort，避免旧 token 可被重放 commit。
            let _ = control_abort(state, engine_token).await;
            return response;
        }
    };
    crate::record_commit(state, &commit);
    // raw apply 已提交（即使下面的 job 回写失败），旧的 merged 快照不再能代表当前现场。
    super::merged_rollback::discard(state, job_id);
    let version = commit["version"].as_u64();
    let graph_id = commit["graph_id"].as_str().unwrap_or_default().to_string();
    let readback = control_status(state).await;
    let service = std::sync::Arc::clone(state.calibration().service());
    let mut reasons: BTreeMap<String, String> = BTreeMap::new();
    let job_value = match version {
        Some(version) => {
            let applied = AppliedVersion {
                version,
                graph_id: graph_id.clone(),
                previous_version: op.previous_version,
            };
            match service.apply_committed(job_id, &applied) {
                Ok(record) => job_json(&record),
                Err(error) => {
                    reasons.insert(
                        "job".to_string(),
                        format!(
                            "the plan was applied but the calibration service could not record it: {}",
                            error.message()
                        ),
                    );
                    Value::Null
                }
            }
        }
        None => {
            reasons.insert(
                "applied_version".to_string(),
                "control plane commit response has no version field".to_string(),
            );
            Value::Null
        }
    };
    ok_json(json!({
        "stage": "commit",
        "applied": true,
        "job_id": job_id,
        "applied_version": version,
        "applied_block": commit["applied_block"].clone(),
        "graph_id": graph_id,
        "sha256": op.plan_sha256,
        "previous_version": op.previous_version,
        "readback": readback,
        "job": job_value,
        "reasons": reasons,
    }))
}

/// apply abort：丢弃控制面草稿，不改变运行态。
async fn apply_abort(
    state: &std::sync::Arc<DaemonState>,
    job_id: &str,
    engine_token: &str,
) -> Response {
    let Some(op) =
        state
            .calibration()
            .staging()
            .take(engine_token, job_id, StagedControlKind::Apply)
    else {
        return engine_token_invalid(engine_token).into_response();
    };
    let abort = match control_abort(state, engine_token).await {
        Ok(abort) => abort,
        Err(response) => return response,
    };
    ok_json(json!({
        "stage": "abort",
        "aborted": true,
        "job_id": job_id,
        "plan_sha256": op.plan_sha256,
        "control": abort,
    }))
}

/// rollback 第一阶段：job apply 前的版本 -> 控制面 rollback 草稿 + token。
/// merged apply 的 legacy 与 staged 共用同一份快照校验；prepare 只签发控制面草稿，不碰磁盘。
async fn rollback_prepare(state: &std::sync::Arc<DaemonState>, job_id: &str) -> Response {
    let service = std::sync::Arc::clone(state.calibration().service());
    let before = control_status(state).await;
    let (target_version, merged_rollback) = match service.rollback(job_id) {
        Ok(target) => (target.target_version, false),
        Err(error) => {
            if error.code() != crate::calibration::service::code::ROLLBACK_UNAVAILABLE {
                return error.into_response();
            }
            match super::merged_rollback::load(state, job_id) {
                super::merged_rollback::MergedRollbackLookup::Ready(loaded) => {
                    (loaded.record.previous_control_version, true)
                }
                super::merged_rollback::MergedRollbackLookup::Stale(reason) => {
                    return CalibrationError::rollback_unavailable(
                        job_id,
                        format!("merged apply rollback is no longer available: {reason}"),
                    )
                    .into_response();
                }
                super::merged_rollback::MergedRollbackLookup::Missing => {
                    return error.into_response();
                }
            }
        }
    };
    let prepare = match control_rollback(state, Some(target_version)).await {
        Ok(prepare) => prepare,
        Err(response) => return response,
    };
    let Some(engine_token) = prepare["engine_token"].as_str().map(str::to_string) else {
        return CalibrationError::internal("control plane rollback response has no engine_token")
            .into_response();
    };
    let previous_version = before["actual_version"].as_u64();
    state.calibration().staging().stage(StagedControlOp {
        job_id: job_id.to_string(),
        kind: StagedControlKind::Rollback,
        control_token: engine_token.clone(),
        plan_sha256: None,
        target_version: Some(target_version),
        previous_version,
        merged_rollback,
        created_at: now_rfc3339(),
    });
    let mut body = prepare;
    if let Some(object) = body.as_object_mut() {
        object.insert("stage".to_string(), json!("prepare"));
        object.insert("job_id".to_string(), json!(job_id));
        object.insert("target_version".to_string(), json!(target_version));
        object.insert("previous_version".to_string(), json!(previous_version));
        object.insert("engine_token".to_string(), json!(engine_token));
        if merged_rollback {
            object.insert("merged_rollback".to_string(), json!(true));
        }
    }
    ok_json(body)
}

/// rollback 第二阶段：commit 生效并回写 job rolled_back 记录。
async fn rollback_commit(
    state: &std::sync::Arc<DaemonState>,
    job_id: &str,
    engine_token: &str,
) -> Response {
    let Some(op) =
        state
            .calibration()
            .staging()
            .take(engine_token, job_id, StagedControlKind::Rollback)
    else {
        return engine_token_invalid(engine_token).into_response();
    };
    // merged apply 的两阶段回滚。commit 引擎前按快照恢复旧 model/产物；
    // commit 失败则恢复合并后的现场，避免留下“引擎旧、模型新”的半回滚。
    let mut rollback_restore: Option<super::merged_rollback::MergedStateSnapshot> = None;
    if op.merged_rollback {
        let loaded = match super::merged_rollback::load(state, job_id) {
            super::merged_rollback::MergedRollbackLookup::Ready(loaded) => loaded,
            super::merged_rollback::MergedRollbackLookup::Stale(reason) => {
                let _ = control_abort(state, engine_token).await;
                return CalibrationError::rollback_unavailable(
                    job_id,
                    format!("merged apply rollback is no longer available: {reason}"),
                )
                .into_response();
            }
            super::merged_rollback::MergedRollbackLookup::Missing => {
                let _ = control_abort(state, engine_token).await;
                return CalibrationError::rollback_unavailable(
                    job_id,
                    "merged rollback snapshot is missing",
                )
                .into_response();
            }
        };
        if op.target_version != Some(loaded.record.previous_control_version) {
            let _ = control_abort(state, engine_token).await;
            return CalibrationError::rollback_unavailable(
                job_id,
                "merged rollback snapshot does not match the staged target version",
            )
            .into_response();
        }
        let current = match super::merged_rollback::capture_state(state) {
            Ok(current) => current,
            Err(error) => {
                let _ = control_abort(state, engine_token).await;
                return error.into_response();
            }
        };
        if let Err(error) = super::merged_rollback::restore_state(
            state,
            &loaded.previous_model_bytes,
            loaded.previous_artifact.as_deref(),
        ) {
            let _ = super::merged_rollback::restore_state(
                state,
                &current.model_bytes,
                current.artifact.as_deref(),
            );
            let _ = control_abort(state, engine_token).await;
            return error.into_response();
        }
        rollback_restore = Some(current);
    }
    let commit = match control_commit(state, engine_token).await {
        Ok(commit) => commit,
        Err(response) => {
            if let Some(current) = rollback_restore.as_ref() {
                let _ = super::merged_rollback::restore_state(
                    state,
                    &current.model_bytes,
                    current.artifact.as_deref(),
                );
            }
            let _ = control_abort(state, engine_token).await;
            return response;
        }
    };
    crate::record_commit(state, &commit);
    // 任何 rollback（raw 或 merged）提交后，这个 job 的旧 merged 快照都不能再被使用。
    super::merged_rollback::discard(state, job_id);
    let version = commit["version"].as_u64();
    let graph_id = commit["graph_id"].as_str().unwrap_or_default().to_string();
    let readback = control_status(state).await;
    let service = std::sync::Arc::clone(state.calibration().service());
    let mut reasons: BTreeMap<String, String> = BTreeMap::new();
    let job_value = match version {
        Some(version) => {
            let applied = AppliedVersion {
                version,
                graph_id: graph_id.clone(),
                previous_version: op.target_version,
            };
            match service.rollback_committed(job_id, &applied) {
                Ok(record) => job_json(&record),
                Err(error) => {
                    reasons.insert(
                        "job".to_string(),
                        format!(
                            "the plan was rolled back but the calibration service could not record it: {}",
                            error.message()
                        ),
                    );
                    Value::Null
                }
            }
        }
        None => {
            reasons.insert(
                "applied_version".to_string(),
                "control plane commit response has no version field".to_string(),
            );
            Value::Null
        }
    };
    ok_json(json!({
        "stage": "commit",
        "rolled_back": true,
        "job_id": job_id,
        "restored_version": op.target_version,
        "applied_version": version,
        "graph_id": graph_id,
        "readback": readback,
        "job": job_value,
        "reasons": reasons,
    }))
}

/// rollback abort：丢弃控制面草稿，不改变运行态。
async fn rollback_abort(
    state: &std::sync::Arc<DaemonState>,
    job_id: &str,
    engine_token: &str,
) -> Response {
    let Some(op) =
        state
            .calibration()
            .staging()
            .take(engine_token, job_id, StagedControlKind::Rollback)
    else {
        return engine_token_invalid(engine_token).into_response();
    };
    let abort = match control_abort(state, engine_token).await {
        Ok(abort) => abort,
        Err(response) => return response,
    };
    ok_json(json!({
        "stage": "abort",
        "aborted": true,
        "job_id": job_id,
        "target_version": op.target_version,
        "control": abort,
    }))
}

// ---------------------------------------------------------------------------
// 产物下载
// ---------------------------------------------------------------------------

/// GET /api/calibration/jobs/{id}/artifacts/{name}
pub(crate) async fn download_artifact(
    State(state): State<std::sync::Arc<DaemonState>>,
    Path((job_id, name)): Path<(String, String)>,
) -> Response {
    if let Err(error) = validate_job_id(&job_id) {
        return error.into_response();
    }
    // 白名单先于任何后端调用：不在白名单的名字一律 404（不泄露存在性）。
    if !store::is_safe_artifact_name(&name) || !store::is_whitelisted_artifact(&name) {
        return CalibrationError::artifact_not_found(&job_id, &name).into_response();
    }
    let service = state.calibration().service();
    let artifacts = match service.artifacts(&job_id) {
        Ok(artifacts) => artifacts,
        Err(error) => return error.into_response(),
    };
    let Some(info) = artifacts.iter().find(|artifact| artifact.name == name) else {
        return CalibrationError::artifact_not_found(&job_id, &name).into_response();
    };
    let bytes = match service.read_artifact(&job_id, &name) {
        Ok(bytes) => bytes,
        Err(error) => return error.into_response(),
    };
    let actual = sha256_hex(&bytes);
    if !actual.eq_ignore_ascii_case(info.sha256.trim()) {
        return CalibrationError::artifact_sha_mismatch(
            &job_id,
            &name,
            info.sha256.trim(),
            &actual,
        )
        .into_response();
    }
    let content_type = info
        .content_type
        .clone()
        .unwrap_or_else(|| store::artifact_content_type(&name).to_string());
    let mut response = (StatusCode::OK, bytes).into_response();
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&content_type) {
        headers.insert(CONTENT_TYPE, value);
    }
    if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
        headers.insert(CONTENT_DISPOSITION, value);
    }
    if let Ok(value) = HeaderValue::from_str(&info.sha256) {
        headers.insert("x-khaen-artifact-sha256", value);
    }
    response
}

// ---------------------------------------------------------------------------
// wizard
// ---------------------------------------------------------------------------

fn wizard_json(load: &wizard::WizardLoad, saved_fields: Option<Vec<String>>) -> Value {
    let mut reasons: Map<String, Value> = wizard::config_reasons(&load.stored);
    if let Some(corruption) = &load.corruption {
        reasons.insert("wizard_store".to_string(), json!(corruption));
    }
    let mut body = json!({
        "schema": WIZARD_SCHEMA,
        "config": load.stored.config_json(),
        "defaults": wizard::WizardStored::defaults_json(),
        "saved": load.saved,
        "updated_at": load.updated_at,
        "reasons": Value::Object(reasons),
    });
    if let Some(fields) = saved_fields {
        body["set_fields"] = json!(fields);
    }
    body
}

/// GET /api/calibration/wizard
pub(crate) async fn get_wizard(State(state): State<std::sync::Arc<DaemonState>>) -> Response {
    let load = state.calibration().wizard().load();
    ok_json(wizard_json(&load, None))
}

/// PUT /api/calibration/wizard（部分字段；未知字段 400）
pub(crate) async fn put_wizard(
    State(state): State<std::sync::Arc<DaemonState>>,
    body: Body,
) -> Response {
    let value = match read_json_body(body).await {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };
    if !value.is_object() {
        return CalibrationError::invalid_request(
            "<body>",
            "wizard PUT body must be a JSON object",
        )
        .into_response();
    }
    let hub = state.calibration();
    let load = hub.wizard().load();
    let outcome = match wizard::apply_wizard_patch(&load.stored, hub.uploads(), hub.mic(), &value) {
        Ok(outcome) => outcome,
        Err(error) => return error.into_response(),
    };
    let updated_at = match hub.wizard().save(&outcome.stored) {
        Ok(updated_at) => updated_at,
        Err(error) => return error.into_response(),
    };
    let saved = wizard::WizardLoad {
        stored: outcome.stored,
        saved: true,
        updated_at: Some(updated_at),
        corruption: None,
    };
    ok_json(wizard_json(&saved, Some(outcome.set_fields)))
}

/// GET /api/calibration/wizard/state
pub(crate) async fn get_wizard_state(State(state): State<std::sync::Arc<DaemonState>>) -> Response {
    let hub = state.calibration();
    let load = hub.wizard().load();
    let aggregated = crate::status::aggregate(&state, SystemTime::now());
    let control_status = state.control().status_json();
    let calibration = hub.status();
    let service = std::sync::Arc::clone(hub.service());
    // 最近 job：优先状态里的 last_job_id，其次列表第一条（后端按新→旧返回）。
    let last_job_id = calibration.last_job_id.clone();
    let last_job = match last_job_id {
        Some(job_id) => service.job(&job_id).ok(),
        None => match service.list_jobs(&JobQuery {
            limit: 1,
            offset: 0,
        }) {
            Ok(page) => page
                .jobs
                .first()
                .and_then(|summary| service.job(&summary.job_id).ok()),
            Err(_) => None,
        },
    };
    let measurement = measurement_draft(hub, &load.stored, last_job.as_ref());
    let updated_at = now_rfc3339();
    let mut value = wizard::derive_state(WizardStateInputs {
        status: &aggregated,
        control_status: &control_status,
        calibration: &calibration,
        last_job: last_job.as_ref(),
        stored: &load.stored,
        measurement: &measurement,
        updated_at: &updated_at,
    });
    // 配置损坏/未保存也要在状态里如实说明（向导配置是第 3 步 gate 的来源）。
    if let Some(corruption) = &load.corruption {
        if let Some(reasons) = value["reasons"].as_object_mut() {
            reasons.insert("wizard_store".to_string(), json!(corruption));
        }
    }
    if !load.saved {
        if let Some(reasons) = value["reasons"].as_object_mut() {
            reasons.insert(
                "wizard".to_string(),
                json!("wizard settings have not been saved yet: PUT /api/calibration/wizard persists them to the state directory"),
            );
        }
    }
    // 测量草稿的缺失原因（step5 刷新恢复依赖它）。
    if let Some(reasons) = value["reasons"].as_object_mut() {
        if measurement.baseline_upload_id.is_none() && measurement.applied_upload_id.is_none() {
            reasons.insert(
                "measurement".to_string(),
                json!("no offline measurement uploads recorded yet: upload the baseline and applied WAV files, then PUT /api/calibration/wizard with measurement (or start a job)"),
            );
        }
    }
    value["updated_at"] = json!(updated_at);
    ok_json(value)
}

/// 组装第 5 步的测量草稿：最近 job inputs 优先，其次 wizard.json 的 measurement。
fn measurement_draft(
    hub: &CalibrationHub,
    stored: &wizard::WizardStored,
    last_job: Option<&JobRecord>,
) -> MeasurementDraft {
    let mut draft = if let Some(inputs) = last_job.and_then(|job| job.inputs.as_ref()) {
        MeasurementDraft {
            baseline_upload_id: Some(inputs.baseline_upload_id.clone()),
            applied_upload_id: Some(inputs.applied_upload_id.clone()),
            baseline_sha256: None,
            applied_sha256: None,
        }
    } else {
        MeasurementDraft {
            baseline_upload_id: stored.measurement.baseline_upload_id.clone(),
            applied_upload_id: stored.measurement.applied_upload_id.clone(),
            baseline_sha256: None,
            applied_sha256: None,
        }
    };
    for (id, sha) in [
        (draft.baseline_upload_id.clone(), &mut draft.baseline_sha256),
        (draft.applied_upload_id.clone(), &mut draft.applied_sha256),
    ] {
        if let Some(upload_id) = id {
            if let Ok(Some(record)) = hub.uploads().lookup(&upload_id) {
                *sha = Some(record.sha256);
            }
        }
    }
    draft
}

// ---------------------------------------------------------------------------
// 麦克风 profile（C1：UMIK 校准文件 + MicProfile；rt-host 未接线时 status 如实降级）
// ---------------------------------------------------------------------------

fn mic_profile_json(load: &mic::MicProfileLoad) -> Value {
    let calibration = match &load.profile {
        Some(profile) => profile.calibration_state_json(),
        None => json!({
            "state": "uncalibrated",
            "calibrated": false,
            "absolute_spl": false,
            "reasons": load.reasons,
        }),
    };
    json!({
        "schema": mic::MIC_PROFILE_SCHEMA,
        "profile": load.profile.as_ref().map(|profile| profile.to_json()),
        "reasons": load.reasons,
        "calibration": calibration,
    })
}

/// GET /api/calibration/mic：当前 MicProfile + reasons（无 profile 时 200 + null + 原因）。
pub(crate) async fn get_mic_profile(State(state): State<std::sync::Arc<DaemonState>>) -> Response {
    let load = state.calibration().mic().load();
    ok_json(mic_profile_json(&load))
}

/// PUT /api/calibration/mic：部分更新（未知字段 400 calibration_mic_unknown_field）。
pub(crate) async fn put_mic_profile(
    State(state): State<std::sync::Arc<DaemonState>>,
    body: Body,
) -> Response {
    let value = match read_json_body(body).await {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };
    let store = state.calibration().mic();
    let current = store.load();
    let profile = match mic::apply_profile_patch(current.profile.as_ref(), store, &value) {
        Ok(profile) => profile,
        Err(error) => return error.into_response(),
    };
    let load = mic::MicProfileLoad {
        profile: Some(profile),
        reasons: Vec::new(),
        corruption: None,
    };
    ok_json(mic_profile_json(&load))
}

// ---------------------------------------------------------------------------
// 实时 rt-host UMIK 状态（GET /api/calibration/mic/status 的 rt_host 段）
// ---------------------------------------------------------------------------

/// process 目标下实时 UMIK 状态的固定降级原因（process 目标没有校准能力）。
pub const PROCESS_TARGET_MIC_REASON: &str =
    "rt-host control target required for live UMIK status (process target cannot calibrate)";
/// rt-host `cal_status` 回执不是可用状态文档时的稳定码（缺 `umik`/字段类型不符）。
pub const MALFORMED_CAL_STATUS: &str = "malformed_cal_status_reply";

/// 不可用的 `rt_host` 段：稳定码 + 含 code/message 的原因（HTTP 仍 200）。
fn rt_host_unavailable(code: &str, reason: impl Into<String>) -> Value {
    json!({
        "available": false,
        "code": code,
        "reason": reason.into(),
    })
}

/// 字段读取：缺失/显式 null → null（不编），类型不符 → Err（由调用方按畸形回执降级）。
fn cal_status_string_field(
    object: &Map<String, Value>,
    key: &str,
    path: &str,
) -> Result<Value, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(Value::Null),
        Some(Value::String(text)) => Ok(Value::String(text.clone())),
        Some(_) => Err(format!("{path} must be a string or null")),
    }
}

fn cal_status_bool_field(
    object: &Map<String, Value>,
    key: &str,
    path: &str,
) -> Result<Value, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(Value::Null),
        Some(Value::Bool(value)) => Ok(Value::Bool(*value)),
        Some(_) => Err(format!("{path} must be a boolean or null")),
    }
}

/// 把 rt-host `cal_status` 回执映射成 status 的 `rt_host` 段（可用时）。
///
/// 只做加法映射：`mode` ← 顶层 `mode`；`declared`/`open`/`device`/
/// `declaration_source` ← `umik.*`；`reasons` ← 顶层 `reasons.mic`（UMIK 声明缺失
/// 原因）；`calibration.{simulated,engine}` ← 顶层 `simulated`/`engine`。
/// 字段缺失/显式 null 如实 null（不编）；`umik` 缺失或字段类型不符 → Err（畸形回执）。
fn cal_status_rt_host_fields(status: &Value) -> Result<Value, String> {
    let object = status
        .as_object()
        .ok_or_else(|| "reply must be a JSON object".to_string())?;
    if let Some(ok) = object.get("ok") {
        if ok != &Value::Bool(true) {
            return Err(format!("reply ok must be true, got {ok}"));
        }
    }
    let umik = match object.get("umik") {
        Some(Value::Object(umik)) => umik,
        None | Some(Value::Null) => {
            return Err(
                "reply has no umik object (cal_status must report the UMIK declaration)"
                    .to_string(),
            )
        }
        Some(_) => return Err("umik must be a JSON object".to_string()),
    };
    let mode = cal_status_string_field(object, "mode", "mode")?;
    let declared = cal_status_bool_field(umik, "declared", "umik.declared")?;
    let open = cal_status_bool_field(umik, "open", "umik.open")?;
    let device = cal_status_string_field(umik, "device", "umik.device")?;
    let declaration_source =
        cal_status_string_field(umik, "declaration_source", "umik.declaration_source")?;
    // UMIK 声明缺失原因：rt-host 把它放在顶层 reasons.mic（字符串），daemon 原样透出。
    let reasons = match object.get("reasons") {
        None | Some(Value::Null) => Value::Null,
        Some(Value::Object(reasons)) => match reasons.get("mic") {
            None | Some(Value::Null) => Value::Null,
            Some(Value::String(text)) => Value::String(text.clone()),
            Some(_) => return Err("reasons.mic must be a string or null".to_string()),
        },
        Some(_) => return Err("reasons must be a JSON object or null".to_string()),
    };
    let simulated = cal_status_bool_field(object, "simulated", "simulated")?;
    let engine = cal_status_string_field(object, "engine", "engine")?;
    Ok(json!({
        "available": true,
        "reason": Value::Null,
        "mode": mode,
        "declared": declared,
        "open": open,
        "device": device,
        "declaration_source": declaration_source,
        "reasons": reasons,
        "calibration": {
            "simulated": simulated,
            "engine": engine,
        },
    }))
}

/// 读取 rt-host 的实时 UMIK 状态（只读 `cal_status`；阻塞 socket 往返放 blocking 线程池）。
///
/// 只对 `rt-host` 目标发请求；process 目标没有校准能力，如实降级。任何失败（链路不可用、
/// rt-host 未接线/拒绝、回执畸形）都映射成 `available:false` + 稳定 `code` + 含
/// code/message 的 `reason`，不吞错、不编 declared/open；HTTP 状态由调用方保持 200。
async fn live_rt_host_mic_status(state: &std::sync::Arc<DaemonState>) -> Value {
    if state.host_link().target() == Target::Process {
        return rt_host_unavailable("process_target", PROCESS_TARGET_MIC_REASON);
    }
    let link = std::sync::Arc::clone(state.host_link());
    match tokio::task::spawn_blocking(move || link.call(json!({ "op": "cal_status" }))).await {
        Ok(Ok(WireReply::Success(status))) => match cal_status_rt_host_fields(&status) {
            Ok(fields) => fields,
            Err(problem) => rt_host_unavailable(
                MALFORMED_CAL_STATUS,
                format!(
                    "rt-host cal_status reply is malformed ({MALFORMED_CAL_STATUS}): {problem}"
                ),
            ),
        },
        Ok(Ok(WireReply::Failure { code, message, .. })) => rt_host_unavailable(
            &code,
            format!("rt-host rejected cal_status ({code}): {message}"),
        ),
        Ok(Err(error)) => rt_host_unavailable(
            HOST_LINK_UNAVAILABLE,
            format!("{HOST_LINK_UNAVAILABLE}: {}", error.message),
        ),
        Err(join_error) => rt_host_unavailable(
            "internal_error",
            format!("cal_status forwarding task failed (internal_error): {join_error}"),
        ),
    }
}

/// GET /api/calibration/mic/status：MicProfile + rt-host 实时 UMIK 状态（恒 200，只读）。
///
/// profile/reasons 仍来自 MicProfileStore（C1，不受 rt-host 状态影响）；`rt_host` 来自
/// host link 的 `cal_status`。rt-host 未接线/不可用/回执畸形时如实降级为
/// `available:false` + 稳定 code/reason，**绝不编造 declared/open**。
pub(crate) async fn get_mic_status(State(state): State<std::sync::Arc<DaemonState>>) -> Response {
    let load = state.calibration().mic().load();
    let mut body = mic_profile_json(&load);
    body["rt_host"] = live_rt_host_mic_status(&state).await;
    ok_json(body)
}

/// POST /api/calibration/mic/calibration：原始 UMIK txt body（≤1 MiB），校验后内容寻址存盘。
pub(crate) async fn upload_mic_calibration(
    State(state): State<std::sync::Arc<DaemonState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    // 1) 文件名（X-KHAEN-FILENAME 可选；只接受 bare filename，缺省 umik.txt）。
    let filename = match mic::calibration_filename_from_headers(&headers) {
        Ok(filename) => filename,
        Err(error) => return error.into_response(),
    };
    // 2) Content-Length 预检（超限直接 413，不读 body）。
    if let Some(length) = content_length(&headers) {
        if length > mic::MAX_CAL_BYTES {
            return mic::too_large_bytes().into_response();
        }
    }
    // 3) 读取 body（有上限；chunked 超限在读取阶段报错）。
    let bytes = match axum::body::to_bytes(body, mic::MAX_CAL_BYTES as usize).await {
        Ok(bytes) => bytes,
        Err(error) => {
            if is_length_limit_error(&error) {
                return mic::too_large_bytes().into_response();
            }
            return mic::invalid(format!("cannot read microphone calibration body: {error}"))
                .into_response();
        }
    };
    // 4) 解析 + 内容寻址写盘（阻塞 IO 放 spawn_blocking，不堵 async worker）。
    let store = state.calibration().mic().clone();
    let stored =
        tokio::task::spawn_blocking(move || store.store_calibration(&filename, &bytes)).await;
    match stored {
        Ok(Ok(record)) => ok_json(json!({
            "sha256": record.sha256,
            "filename": record.filename,
            "bytes": record.bytes,
            "serial": record.parsed.serno,
            "format": record.parsed.format,
            "sensitivity_dbv_per_pa": record.parsed.sensitivity_dbv_per_pa,
            "reference_mv_per_pa": record.parsed.reference_mv_per_pa,
            "parsed": record.parsed.to_json(),
        })),
        Ok(Err(error)) => error.into_response(),
        Err(join) => {
            CalibrationError::internal(format!("microphone calibration worker failed: {join}"))
                .into_response()
        }
    }
}

// ---------------------------------------------------------------------------
// 单元测试（纯 JSON/校验逻辑；HTTP 端到端在 tests/calibration_*.rs）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calibration::service::code;

    #[test]
    fn page_query_defaults_and_bounds() {
        let mut params = HashMap::new();
        assert_eq!(
            parse_page_query(&params).expect("defaults"),
            JobQuery {
                limit: DEFAULT_LIMIT,
                offset: 0
            }
        );
        params.insert("limit".into(), "5".into());
        params.insert("offset".into(), "10".into());
        assert_eq!(
            parse_page_query(&params).expect("explicit"),
            JobQuery {
                limit: 5,
                offset: 10
            }
        );
        for (key, value) in [
            ("limit", "0"),
            ("limit", "101"),
            ("limit", "x"),
            ("offset", "-1"),
            ("other", "1"),
        ] {
            let mut params = HashMap::new();
            params.insert(key.into(), value.into());
            let error = parse_page_query(&params).expect_err("rejected");
            assert_eq!(error.code(), code::INVALID_REQUEST, "{key}={value}");
        }
    }

    #[test]
    fn job_id_validation_rejects_path_tricks() {
        assert!(validate_job_id("job-0001").is_ok());
        assert!(validate_job_id("a.b_c-1").is_ok());
        for bad in ["", "..", "a/b", "a\\b", "job 1", &"x".repeat(65)] {
            let error = validate_job_id(bad).expect_err("rejected");
            assert_eq!(error.code(), code::INVALID_REQUEST, "{bad:?}");
        }
    }

    /// 失败 job 的 REST 体（`job_json`）在 backend 给了细节时出现 `error.details`，
    /// message 保持人话（排障字段不塞进 message）。
    fn failed_record(error: JobError) -> JobRecord {
        let new_job = NewJob {
            kind: crate::calibration::service::JOB_KIND_SINGLE_POINT_MEASURE.to_string(),
            inputs: JobInputs {
                plan_sha: "0".repeat(64),
                baseline_upload_id: "1".repeat(64),
                applied_upload_id: "2".repeat(64),
                centers_hz: vec![100.0, 1000.0],
                tolerance_db: 2.0,
                min_bands: 1,
            },
            baseline: crate::calibration::service::UploadRef {
                upload_id: "1".repeat(64),
                sha256: "1".repeat(64),
                bytes: 1,
                path: std::path::PathBuf::from("a"),
            },
            applied: crate::calibration::service::UploadRef {
                upload_id: "2".repeat(64),
                sha256: "2".repeat(64),
                bytes: 2,
                path: std::path::PathBuf::from("b"),
            },
        };
        let mut record = JobRecord::new_queued("job-0001", &new_job, None);
        record.state = JobState::Failed;
        record.error = Some(error);
        record
    }

    #[test]
    fn job_error_details_show_up_only_when_the_backend_reported_them() {
        let mut details = BTreeMap::new();
        details.insert("exit_code".to_string(), json!(4));
        details.insert("worker_pid".to_string(), json!(4242));
        details.insert("worker_reaped".to_string(), json!(true));
        details.insert(
            "worker_output".to_string(),
            json!("stdout:\npcm open failed"),
        );
        let record = failed_record(JobError {
            code: "E_MEASURE_TOOL".to_string(),
            message: "measurement tool failed: measurement worker exited with a failure status (exit status: 4)"
                .to_string(),
            details: Some(details),
        });
        let job = job_json(&record);
        let error = job["error"].as_object().expect("error object");
        assert_eq!(error["code"], json!("E_MEASURE_TOOL"));
        let message = error["message"].as_str().expect("message");
        assert!(message.contains("exit status: 4"), "{message}");
        assert!(!message.contains("{\""), "message 不许塞 JSON: {message}");
        assert_eq!(error["details"]["exit_code"], json!(4));
        assert_eq!(error["details"]["worker_pid"], json!(4242));
        assert_eq!(error["details"]["worker_reaped"], json!(true));
        assert_eq!(
            error["details"]["worker_output"],
            json!("stdout:\npcm open failed")
        );
        // 列表行与详情同源（同一个序列化 helper）。
        let summary = crate::calibration::service::JobSummary::from_record(&record);
        let summary_error = summary.error.expect("summary error");
        let summary_json = job_error_json(&summary_error);
        assert_eq!(summary_json["details"]["exit_code"], json!(4));
    }

    /// 需求 5 的既有形状回归：没有细节的失败路径（例：solve 的 `E_SOLVE_QUALITY`）
    /// 响应里**没有** `details` 键（既不是 null 也不是 {}），code/message 逐字不变。
    #[test]
    fn a_failure_without_details_omits_the_details_key_entirely() {
        let solve_message = "the measurement does not pass the quality gate, so nothing is solved (1 failing check(s)): channel 0 check direct_sound: ...";
        let record = failed_record(JobError {
            code: "E_SOLVE_QUALITY".to_string(),
            message: solve_message.to_string(),
            details: None,
        });
        let job = job_json(&record);
        let error = job["error"].as_object().expect("error object");
        assert_eq!(error["code"], json!("E_SOLVE_QUALITY"));
        assert_eq!(error["message"], json!(solve_message));
        assert!(
            error.get("details").is_none(),
            "无细节的失败路径不许出现 details 键: {error:?}"
        );
        // 空表同样省略（归一化在 backend 映射层，序列化层再兜一次）。
        let record = failed_record(JobError {
            code: "E_SOLVE_QUALITY".to_string(),
            message: solve_message.to_string(),
            details: Some(BTreeMap::new()),
        });
        let job = job_json(&record);
        assert!(
            job["error"]
                .as_object()
                .expect("error")
                .get("details")
                .is_none(),
            "空 details 必须省略: {job}"
        );
        // apply.error 走同一条序列化路径。
        let apply = JobApply {
            error: Some(JobError {
                code: "E_SOLVE_PLAN_MISMATCH".to_string(),
                message: "reconcile failed".to_string(),
                details: None,
            }),
            ..JobApply::default()
        };
        let apply_json = apply_json(&apply);
        assert!(apply_json["error"]
            .as_object()
            .expect("apply error")
            .get("details")
            .is_none());
    }

    #[test]
    fn job_reasons_fill_every_missing_field_without_inventing_values() {
        let new_job = NewJob {
            kind: crate::calibration::service::JOB_KIND_SINGLE_POINT_OFFLINE.to_string(),
            inputs: JobInputs {
                plan_sha: "0".repeat(64),
                baseline_upload_id: "1".repeat(64),
                applied_upload_id: "2".repeat(64),
                centers_hz: vec![100.0, 1000.0],
                tolerance_db: 2.0,
                min_bands: 2,
            },
            baseline: crate::calibration::service::UploadRef {
                upload_id: "1".repeat(64),
                sha256: "1".repeat(64),
                bytes: 1,
                path: std::path::PathBuf::from("a"),
            },
            applied: crate::calibration::service::UploadRef {
                upload_id: "2".repeat(64),
                sha256: "2".repeat(64),
                bytes: 2,
                path: std::path::PathBuf::from("b"),
            },
        };
        let record = JobRecord::new_queued("job-0001", &new_job, None);
        let job = job_json(&record);
        assert_eq!(job["id"], json!("job-0001"));
        assert_eq!(job["status"], json!("queued"));
        assert_eq!(job["verdict"], Value::Null);
        assert_eq!(job["steps"].as_array().expect("steps").len(), 5);
        for step in job["steps"].as_array().expect("steps") {
            assert_eq!(step["status"], json!("pending"));
            assert_eq!(step["sha256"], Value::Null);
        }
        let reasons = job_reasons(&record);
        for path in [
            "verdict",
            "created_at",
            "started_at",
            "finished_at",
            "duration_ms",
            "engine",
            "result",
            "apply.applied_version",
        ] {
            assert!(
                reasons.get(path).is_some_and(|value| value.is_string()),
                "{path} 缺原因"
            );
        }
        assert!(
            reasons.get("inputs").is_none(),
            "inputs 有回显，不该有缺失原因"
        );
    }

    #[test]
    fn json_body_helpers_are_strict() {
        let object = serde_json::json!({"a": 1, "b": "x"});
        let object = object.as_object().expect("object");
        assert!(reject_unknown_fields(object, &["a", "b"], "").is_ok());
        let error = reject_unknown_fields(object, &["a"], "").expect_err("unknown");
        assert_eq!(error.code(), code::INVALID_REQUEST);
        assert_eq!(required_string(object, "b").expect("string"), "x");
        assert!(required_string(object, "missing").is_err());
        assert!(required_u64(object, "a").is_ok());
        assert!(required_number(object, "a").is_ok());
    }

    #[test]
    fn centers_validation_rejects_unsorted_and_out_of_range() {
        assert!(parse_centers(Some(&json!([100.0, 1000.0]))).is_ok());
        for bad in [
            json!([]),
            json!([1000.0, 100.0]),
            json!([0.0]),
            json!([25000.0]),
            json!(["100"]),
            json!([100.0, 100.0]),
        ] {
            assert!(parse_centers(Some(&bad)).is_err(), "{bad}");
        }
        assert!(parse_centers(None).is_err());
    }

    /// `inputs.target_spl_db/levels/bands/probe` 的 REST 形状（类型/未知字段一律 400）。
    ///
    /// 这一层只做形状：范围（60..=95 dB SPL、20..=20000 Hz、0.25..=5 s、1..=8 遍）与通道子集
    /// 由服务层 `validate_measure_inputs` 统一判（同一个函数 backend 也会再跑一次），
    /// 所以这里只断言"拼得对、缺省填对、形状错报对字段"。
    #[test]
    fn measure_level_inputs_are_parsed_from_the_request_shape() {
        let mut object = Map::new();
        object.insert("audible".into(), json!(true));
        object.insert("channels".into(), json!([0, 7]));
        object.insert("target_spl_db".into(), json!(80.0));
        object.insert(
            "levels".into(),
            json!([{ "channel": 0, "level_dbfs": -40.0 }]),
        );
        object.insert(
            "bands".into(),
            json!([{ "channel": 7, "start_hz": 20.0, "end_hz": 200.0 }]),
        );
        // probe 只给 seconds：repeats 必须落到缺省 1 遍（不是 0）。
        object.insert("probe".into(), json!({ "seconds": 0.5 }));
        // 多测点位置元数据：REST 只做类型转发，语义校验交给 validate_measure_inputs。
        object.insert("position_id".into(), json!("H03"));
        object.insert("position_label".into(), json!("Main"));
        object.insert("position_role".into(), json!("design"));
        object.insert("position_weight".into(), json!(1.25));
        let inputs = parse_measure_inputs(&object).expect("合法形状");
        assert_eq!(inputs.position_id.as_deref(), Some("H03"), "{inputs:?}");
        assert_eq!(inputs.position_label.as_deref(), Some("Main"), "{inputs:?}");
        assert_eq!(
            inputs.position_role.as_deref(),
            Some("design"),
            "{inputs:?}"
        );
        assert_eq!(inputs.position_weight, Some(1.25), "{inputs:?}");
        assert_eq!(inputs.target_spl_db, Some(80.0), "{inputs:?}");
        assert_eq!(
            inputs.levels,
            Some(vec![MeasureChannelLevel {
                channel: 0,
                level_dbfs: -40.0
            }]),
            "{inputs:?}"
        );
        assert_eq!(
            inputs.bands,
            Some(vec![MeasureChannelBand {
                channel: 7,
                start_hz: 20.0,
                end_hz: 200.0
            }]),
            "{inputs:?}"
        );
        assert_eq!(
            inputs.probe,
            Some(MeasureProbeSpec {
                seconds: 0.5,
                repeats: 1
            }),
            "{inputs:?}"
        );

        // 省略全部新字段 = 空集合（位置字段也全为 None）。
        let mut plain = Map::new();
        plain.insert("audible".into(), json!(true));
        let inputs = parse_measure_inputs(&plain).expect("老形状");
        assert!(inputs.level_inputs().is_empty(), "{inputs:?}");
        assert_eq!(inputs.position_id, None, "{inputs:?}");
        assert_eq!(inputs.position_label, None, "{inputs:?}");
        assert_eq!(inputs.position_role, None, "{inputs:?}");
        assert_eq!(inputs.position_weight, None, "{inputs:?}");
        // 显式 null 与省略等价（None），不会误报类型错。
        for key in [
            "position_id",
            "position_label",
            "position_role",
            "position_weight",
        ] {
            let mut with_null = Map::new();
            with_null.insert("audible".into(), json!(true));
            with_null.insert(key.into(), Value::Null);
            let inputs = parse_measure_inputs(&with_null).expect("null = 缺省");
            assert_eq!(inputs.position_id, None, "{key}");
            assert_eq!(inputs.position_label, None, "{key}");
            assert_eq!(inputs.position_role, None, "{key}");
            assert_eq!(inputs.position_weight, None, "{key}");
        }

        // 形状错：400 + details.field 指到具体字段（稳定码是 invalid_request）。
        for (key, value, field) in [
            ("target_spl_db", json!("loud"), "inputs.target_spl_db"),
            ("levels", json!(5), "inputs.levels"),
            (
                "levels",
                json!([{ "channel": 0 }]),
                "inputs.levels[0].level_dbfs",
            ),
            (
                "levels",
                json!([{ "channel": 0, "level_dbfs": -40.0, "extra": 1 }]),
                "inputs.levels[0].extra",
            ),
            (
                "bands",
                json!([{ "channel": 7, "start_hz": 20.0, "end_hz": "high" }]),
                "inputs.bands[0].end_hz",
            ),
            ("probe", json!([]), "inputs.probe"),
            (
                "probe",
                json!({ "seconds": 1.0, "loops": 2 }),
                "inputs.probe.loops",
            ),
            ("position_id", json!(7), "inputs.position_id"),
            ("position_label", json!([]), "inputs.position_label"),
            ("position_role", json!(false), "inputs.position_role"),
            ("position_weight", json!("heavy"), "inputs.position_weight"),
        ] {
            let mut bad = Map::new();
            bad.insert("audible".into(), json!(true));
            bad.insert(key.into(), value.clone());
            let error = parse_measure_inputs(&bad).expect_err("形状错必须拒");
            assert_eq!(error.code(), code::INVALID_REQUEST, "{key}={value}");
            assert_eq!(
                error.details().get("field"),
                Some(&json!(field)),
                "{key}={value}"
            );
        }
    }
}
