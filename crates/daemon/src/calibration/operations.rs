//! 校准合并应用/回滚的持久操作回执与刷新恢复事实源。
//!
//! 兼容保留既有的成功回执流水（`calibration-operations/`），M1-09 起新增按工程持久化的
//! 操作状态机（`projects/<id>/operations/<op_id>.json`）：先落 `prepared` 再写盘/提交，同一
//! `project + intent_id` 永远指向同一 op。状态为真实阶段，不把提交成功说成已经读回生效。

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const DIR: &str = "calibration-operations";
/// M1-09：工程目录下的操作日志目录（`projects/<project>/operations/<op_id>.json`）。
pub const PROJECT_OPERATIONS_DIR: &str = "operations";
pub const OPERATION_SCHEMA: &str = "khaen-calibration-operation/v2";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Operation {
    pub schema: String,
    pub operation_id: String,
    pub project: String,
    pub intent_id: String,
    pub kind: String,
    pub job_id: String,
    /// 请求的 CAS 前置模型版本；None = 旧客户端未传。
    #[serde(default)]
    pub expected_model_version: Option<u64>,
    /// 开始操作时真实已提交模型版本。
    pub base_model_version: u64,
    #[serde(default)]
    pub new_model_version: Option<u64>,
    #[serde(default)]
    pub graph_id: Option<String>,
    /// 控制面提交回执里的运行图版本（与 model.json 的 config_version 是两套计数）。
    #[serde(default)]
    pub runtime_version: Option<u64>,
    /// prepared / committing / applied_unverified / succeeded / failed / failed_verify / needs_reconcile / rolled_back
    pub status: String,
    #[serde(default)]
    pub error_code: Option<String>,
    #[serde(default)]
    pub error_message: Option<String>,
    pub created_unix: u64,
    #[serde(default)]
    pub original_response: Option<Value>,
}

pub fn project_operations_dir(state_dir: &Path, project: &str) -> PathBuf {
    state_dir
        .join("projects")
        .join(project)
        .join(PROJECT_OPERATIONS_DIR)
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn operation_path(state_dir: &Path, project: &str, operation_id: &str) -> PathBuf {
    project_operations_dir(state_dir, project).join(format!("{operation_id}.json"))
}

fn persist(state_dir: &Path, operation: &Operation) -> std::io::Result<()> {
    let dir = project_operations_dir(state_dir, &operation.project);
    std::fs::create_dir_all(&dir)?;
    let bytes = serde_json::to_vec_pretty(operation)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    let final_path = operation_path(state_dir, &operation.project, &operation.operation_id);
    let tmp = final_path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes)?;
    if final_path.exists() {
        std::fs::remove_file(&final_path)?;
    }
    std::fs::rename(&tmp, &final_path)?;
    Ok(())
}

/// 读一项工程的全部可解析操作；损坏文件不伪装成有效历史。最新在前。
pub fn list_project(state_dir: &Path, project: &str) -> Vec<Operation> {
    let Ok(entries) = std::fs::read_dir(project_operations_dir(state_dir, project)) else {
        return Vec::new();
    };
    let mut records: Vec<Operation> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".json"))
        .filter_map(|entry| std::fs::read(entry.path()).ok())
        .filter_map(|bytes| serde_json::from_slice::<Operation>(&bytes).ok())
        .filter(|record| record.schema == OPERATION_SCHEMA && !record.operation_id.is_empty())
        .collect();
    records.sort_by(|left, right| {
        right
            .created_unix
            .cmp(&left.created_unix)
            .then_with(|| right.operation_id.cmp(&left.operation_id))
    });
    records
}

pub fn find_intent(state_dir: &Path, project: &str, intent_id: &str) -> Option<Operation> {
    list_project(state_dir, project)
        .into_iter()
        .find(|operation| operation.intent_id == intent_id)
}

pub fn load(state_dir: &Path, project: &str, operation_id: &str) -> Option<Operation> {
    let safe = !operation_id.is_empty()
        && operation_id.len() <= 80
        && operation_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !safe {
        return None;
    }
    let bytes = std::fs::read(operation_path(state_dir, project, operation_id)).ok()?;
    let operation: Operation = serde_json::from_slice(&bytes).ok()?;
    (operation.schema == OPERATION_SCHEMA && operation.project == project).then_some(operation)
}

/// 是否为仍占用工程 apply 通道的非终态操作。`failed_verify`/`needs_reconcile` 也阻挡新的写，
/// 必须由对账/回滚显式收敛，不能在用户重试时静默覆盖。
pub fn blocks_new_apply(status: &str) -> bool {
    !matches!(status, "succeeded" | "failed" | "rolled_back")
}

/// 受理/去重：同 intent 返回既有 op（不新建、不重复写）；否则先检查版本 CAS 与未决操作，
/// 再原子落盘 `prepared` 后才允许调用方进入准备阶段。
pub fn begin(
    state_dir: &Path,
    project: &str,
    kind: &str,
    job_id: &str,
    intent_id: &str,
    expected_model_version: Option<u64>,
    current_model_version: u64,
) -> Result<Operation, (u16, &'static str, String, Option<Value>)> {
    if let Some(existing) = find_intent(state_dir, project, intent_id) {
        return Ok(existing);
    }
    if let Some(open) = list_project(state_dir, project)
        .into_iter()
        .find(|operation| operation.kind == "apply" && blocks_new_apply(&operation.status))
    {
        return Err((
            409,
            "operation_in_progress",
            format!(
                "operation {} is {}; wait for it or reconcile it before starting another apply",
                open.operation_id, open.status
            ),
            Some(json!({
                "operation_id": open.operation_id,
                "status": open.status,
                "job_id": open.job_id,
                "current_model_version": current_model_version,
            })),
        ));
    }
    if let Some(expected) = expected_model_version {
        if expected != current_model_version {
            return Err((
                409,
                "model_version_conflict",
                format!(
                    "apply expected model version {expected}, but the current committed model is version {current_model_version}; refresh before applying"
                ),
                Some(json!({
                    "expected_model_version": expected,
                    "current_model_version": current_model_version,
                })),
            ));
        }
    }
    let nanos = now_nanos();
    let operation = Operation {
        schema: OPERATION_SCHEMA.to_string(),
        operation_id: format!("op-{nanos}"),
        project: project.to_string(),
        intent_id: intent_id.to_string(),
        kind: kind.to_string(),
        job_id: job_id.to_string(),
        expected_model_version,
        base_model_version: current_model_version,
        new_model_version: None,
        graph_id: None,
        runtime_version: None,
        status: "prepared".to_string(),
        error_code: None,
        error_message: None,
        created_unix: now_unix(),
        original_response: None,
    };
    persist(state_dir, &operation).map_err(|error| {
        (
            500,
            "operation_log_failed",
            format!("cannot persist prepared operation before applying: {error}"),
            None,
        )
    })?;
    Ok(operation)
}

/// 将操作推进到真实阶段并持久化。状态只允许调用方按业务顺序传入；本函数不伪造结果。
pub fn transition(
    state_dir: &Path,
    operation: &mut Operation,
    status: &str,
    new_model_version: Option<u64>,
    graph_id: Option<String>,
) -> std::io::Result<()> {
    operation.status = status.to_string();
    if new_model_version.is_some() {
        operation.new_model_version = new_model_version;
    }
    if graph_id.is_some() {
        operation.graph_id = graph_id;
    }
    persist(state_dir, operation)
}

pub fn record_failure(state_dir: &Path, operation: &mut Operation, code: &str, message: &str) {
    operation.error_code = Some(code.to_string());
    operation.error_message = Some(message.to_string());
    let _ = persist(state_dir, operation);
}

pub fn record_success(
    state_dir: &Path,
    operation: &mut Operation,
    response: Value,
) -> std::io::Result<()> {
    operation.status = "succeeded".to_string();
    operation.error_code = None;
    operation.error_message = None;
    operation.original_response = Some(response);
    persist(state_dir, operation)
}

/// 回滚已读回确认后，把该 job 仍标为 succeeded 的 v2 apply 操作推进 rolled_back。
/// 只改持久状态，不触发任何引擎/模型动作；找不到 v2 操作（旧客户端未带 intent）时返回空。
pub fn mark_rolled_back(state_dir: &Path, job_id: &str) -> std::io::Result<Vec<Operation>> {
    let mut changed = Vec::new();
    let projects = state_dir.join("projects");
    let Ok(entries) = std::fs::read_dir(&projects) else {
        return Ok(changed);
    };
    for entry in entries.flatten() {
        if !entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
            continue;
        }
        let project = entry.file_name().to_string_lossy().to_string();
        for mut operation in list_project(state_dir, &project) {
            if operation.kind == "apply"
                && operation.job_id == job_id
                && operation.status == "succeeded"
            {
                transition(state_dir, &mut operation, "rolled_back", None, None)?;
                changed.push(operation);
            }
        }
    }
    Ok(changed)
}

pub fn operations_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(DIR)
}

// ---------------------------------------------------------------------------
// 兼容：合并应用/回滚成功后的不可变回执流水（供 GET state 的最新操作与回滚快照使用）。
// 新状态机的 `projects/<id>/operations` 不替代这些已有回执；M1-11 再统一聚合。
// ---------------------------------------------------------------------------

pub fn record(
    state_dir: &Path,
    kind: &str,
    job_id: &str,
    receipt: &Value,
) -> std::io::Result<PathBuf> {
    let dir = operations_dir(state_dir);
    std::fs::create_dir_all(&dir)?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let record = json!({
        "schema": "khaen-calibration-operation/v1",
        "operation_id": format!("op-{nanos}"),
        "kind": kind,
        "job_id": job_id,
        "status": "succeeded",
        "recorded_unix_ns": nanos as u64,
        "receipt": receipt,
    });
    let final_path = dir.join(format!("op-{nanos}.json"));
    let tmp_path = dir.join(format!("op-{nanos}.json.tmp"));
    let bytes = serde_json::to_vec_pretty(&record)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    std::fs::write(&tmp_path, bytes)?;
    std::fs::rename(&tmp_path, &final_path)?;
    Ok(final_path)
}

/// 只返回可解析的已记录操作，最新在前；损坏文件不伪装成成功操作。
pub fn list(state_dir: &Path) -> Vec<Value> {
    let Ok(entries) = std::fs::read_dir(operations_dir(state_dir)) else {
        return Vec::new();
    };
    let mut records: Vec<Value> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".json"))
        .filter_map(|entry| std::fs::read(entry.path()).ok())
        .filter_map(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter(|record| {
            record.get("schema").and_then(Value::as_str) == Some("khaen-calibration-operation/v1")
                && record.get("receipt").is_some_and(Value::is_object)
        })
        .collect();
    records.sort_by_key(|record| {
        std::cmp::Reverse(
            record
                .get("recorded_unix_ns")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        )
    });
    records
}
