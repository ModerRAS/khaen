//! T461：合并 apply 的可回滚快照。
//!
//! `/api/model/calibration {"job": ...}`（merged apply）只返回合并回执，不把 job 标成 applied
//! （T454 约定：raw 排障入口仍可用）。因此控制面 `service.rollback` 会以 `rollback_unavailable`
//! 拒绝它。本模块只在合并 apply 成功前保存旧 `model.json` 与旧校准产物，并在 legacy
//! `POST /api/calibration/jobs/{job_id}/rollback {}` 时由 REST 层调用：先按旧控制面版本回滚引擎，
//! 再恢复旧模型/旧产物；任何一步失败都回退到合并后的快照，避免半回滚。
//!
//! 快照只对 `{"job": ...}` 入口记录；直接上传 artifact body 的合并没有 job，也没有可回滚的回执。

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::host_link::{LinkSnapshot, Target};
use crate::model::calibration::CalibrationStore;
use crate::model::{ApiError, Model};
use crate::DaemonState;

const ROLLBACK_DIR: &str = "merged-rollback";
const RECORD_FILE: &str = "record.json";
const MODEL_BACKUP: &str = "model.json";
const ARTIFACT_BACKUP: &str = "apply-plan.json";
const SCHEMA: &str = "khaen-merged-rollback/v1";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct MergedRollbackRecord {
    pub schema: String,
    pub job_id: String,
    pub previous_control_version: u64,
    pub model_before_version: u64,
    pub model_after_version: u64,
    pub has_previous_artifact: bool,
    /// 合并 apply 落盘后的 model.json 字节 sha256：版本号不涨的写入（AES67 内容对齐/mute 等）
    /// 也必须被识别为“模型已变”，否则回滚会覆盖这些后续写入。旧记录没有该字段时按 None 兼容。
    #[serde(default)]
    pub model_after_sha256: Option<String>,
}

/// 合并 apply 之前落盘的备份。`finalize` 成功后才成为可回滚记录；apply 失败时按当前模型版本清理。
pub(crate) struct PendingMergedRollback {
    job_id: String,
    record: MergedRollbackRecord,
}

/// 合并后当前磁盘状态，用于恢复失败时回退，避免留下“引擎已回滚、模型半恢复”。
pub(crate) struct MergedStateSnapshot {
    pub model_bytes: Vec<u8>,
    pub artifact: Option<Vec<u8>>,
}

pub(crate) struct LoadedMergedRollback {
    pub record: MergedRollbackRecord,
    pub previous_model_bytes: Vec<u8>,
    pub previous_artifact: Option<Vec<u8>>,
}

pub(crate) enum MergedRollbackLookup {
    /// 没有该 job 的快照：调用方保留原来的 `rollback_unavailable` 响应。
    Missing,
    /// 快照存在但当前状态不匹配/不可读：安全拒绝，绝不覆盖。
    Stale(String),
    Ready(LoadedMergedRollback),
}

fn internal(message: impl Into<String>) -> ApiError {
    ApiError::internal(message)
}

fn safe_job_id(job_id: &str) -> bool {
    !job_id.is_empty()
        && job_id.len() <= 64
        && job_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn rollback_root(state: &DaemonState) -> PathBuf {
    CalibrationStore::new(state.state_dir())
        .dir()
        .join(ROLLBACK_DIR)
}

fn job_dir(state: &DaemonState, job_id: &str) -> Option<PathBuf> {
    safe_job_id(job_id).then(|| rollback_root(state).join(job_id))
}

fn current_control_version(state: &DaemonState) -> Option<u64> {
    match state.host_link().target() {
        Target::Process => state
            .control()
            .status_json()
            .get("actual_version")
            .and_then(serde_json::Value::as_u64),
        Target::RtHost => match state.host_link().status_snapshot() {
            LinkSnapshot::Socket { status, .. } => status
                .get("actual_version")
                .and_then(serde_json::Value::as_u64),
            _ => None,
        },
    }
}

fn artifact_path(state: &DaemonState) -> PathBuf {
    CalibrationStore::new(state.state_dir()).path()
}

/// 在合并 apply 之前保存当前 `model.json`、旧产物（若有）和控制面 `actual_version`。
/// 没有旧 model / 拿不到控制面版本 / job_id 不安全时返回 `Ok(None)`，不改变原有 apply 行为。
pub(crate) fn prepare(
    state: &DaemonState,
    job_id: &str,
) -> Result<Option<PendingMergedRollback>, ApiError> {
    let Some(dir) = job_dir(state, job_id) else {
        return Ok(None);
    };
    // 0 = 合并应用前没有可用的控制面版本（例如一次性离线测试栈尚未下发过方案）：
    // 仍保存旧 model/产物，使回滚可以重新编译并下发这份旧模型，而不是无从恢复。
    let previous_control_version = current_control_version(state).unwrap_or(0);
    let snapshot = state.model().snapshot();
    if !snapshot.exists || snapshot.error.is_some() {
        return Ok(None);
    }
    let model_bytes = match std::fs::read(state.model().path()) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(internal(format!(
                "cannot read model.json for merged rollback: {err}"
            )))
        }
    };
    if serde_json::from_slice::<Model>(&model_bytes).is_err() {
        return Ok(None);
    }
    let previous_artifact = match std::fs::read(artifact_path(state)) {
        Ok(bytes) => Some(bytes),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            return Err(internal(format!(
                "cannot read calibration artifact for merged rollback: {err}"
            )))
        }
    };
    if dir.exists() {
        std::fs::remove_dir_all(&dir)
            .map_err(|err| internal(format!("cannot replace merged rollback snapshot: {err}")))?;
    }
    std::fs::create_dir_all(&dir)
        .map_err(|err| internal(format!("cannot create merged rollback snapshot: {err}")))?;
    let write_result = (|| -> std::io::Result<()> {
        std::fs::write(dir.join(MODEL_BACKUP), &model_bytes)?;
        if let Some(artifact) = &previous_artifact {
            std::fs::write(dir.join(ARTIFACT_BACKUP), artifact)?;
        }
        let record = MergedRollbackRecord {
            schema: SCHEMA.to_string(),
            job_id: job_id.to_string(),
            previous_control_version,
            model_before_version: snapshot.model.version,
            model_after_version: snapshot.model.version.saturating_add(1),
            has_previous_artifact: previous_artifact.is_some(),
            model_after_sha256: None,
        };
        let bytes = serde_json::to_vec_pretty(&record)
            .map_err(|err| std::io::Error::other(err.to_string()))?;
        std::fs::write(dir.join(RECORD_FILE), bytes)
    })();
    if let Err(err) = write_result {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(internal(format!(
            "cannot write merged rollback snapshot: {err}"
        )));
    }
    let record = MergedRollbackRecord {
        schema: SCHEMA.to_string(),
        job_id: job_id.to_string(),
        previous_control_version,
        model_before_version: snapshot.model.version,
        model_after_version: snapshot.model.version.saturating_add(1),
        has_previous_artifact: previous_artifact.is_some(),
        model_after_sha256: None,
    };
    Ok(Some(PendingMergedRollback {
        job_id: job_id.to_string(),
        record,
    }))
}

/// 合并 apply 成功后把 record 的 `model_after_version` 与 model.json 字节 sha256 固定为真实落盘结果。
pub(crate) fn after_apply(
    state: &DaemonState,
    pending: Option<&PendingMergedRollback>,
    applied_model_version: Option<u64>,
) {
    let Some(pending) = pending else {
        return;
    };
    let Some(dir) = job_dir(state, &pending.job_id) else {
        return;
    };
    let mut record = pending.record.clone();
    if let Some(applied_version) = applied_model_version {
        record.model_after_version = applied_version;
    }
    // 读磁盘字节而不是缓存：快照校验的就是落盘内容。读失败时保持 None（旧版弱校验），不阻止 apply。
    if let Ok(bytes) = std::fs::read(state.model().path()) {
        record.model_after_sha256 = Some(khaen_host::sha256_hex(&bytes));
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(&record) {
        let _ = std::fs::write(dir.join(RECORD_FILE), bytes);
    }
}

/// 合并 apply 失败：如果模型没有写成新版本，则清掉这次未生效的备份，避免留下脏目录。
pub(crate) fn after_failed_apply(state: &DaemonState, pending: Option<&PendingMergedRollback>) {
    let Some(pending) = pending else {
        return;
    };
    let snapshot = state.model().snapshot();
    if snapshot.exists && snapshot.model.version == pending.record.model_after_version {
        return;
    }
    discard(state, &pending.job_id);
}

/// 读取并校验该 job 的合并回滚快照；当前模型版本必须正好等于那次合并写入的版本。
pub(crate) fn load(state: &DaemonState, job_id: &str) -> MergedRollbackLookup {
    let Some(dir) = job_dir(state, job_id) else {
        return MergedRollbackLookup::Missing;
    };
    let record_path = dir.join(RECORD_FILE);
    if !record_path.exists() {
        return MergedRollbackLookup::Missing;
    }
    let stale = |reason: String| MergedRollbackLookup::Stale(reason);
    let record_bytes = match std::fs::read(&record_path) {
        Ok(bytes) => bytes,
        Err(err) => return stale(format!("merged rollback record cannot be read: {err}")),
    };
    let record: MergedRollbackRecord = match serde_json::from_slice(&record_bytes) {
        Ok(record) => record,
        Err(err) => return stale(format!("merged rollback record is not valid JSON: {err}")),
    };
    if record.schema != SCHEMA || record.job_id != job_id {
        return stale("merged rollback record does not match this job".to_string());
    }
    let snapshot = state.model().snapshot();
    if !snapshot.exists {
        return stale("current model.json is missing".to_string());
    }
    if let Some(err) = snapshot.error {
        return stale(format!("current model.json cannot be loaded: {err}"));
    }
    if snapshot.model.version != record.model_after_version {
        return stale(format!(
            "current model version {} does not match the merged apply result {} (model changed after merged apply)",
            snapshot.model.version, record.model_after_version
        ));
    }
    // T472：版本号不涨的写入（AES67 内容对齐 / mute 等）也会改 model.json；用字节 hash 兜底，
    // 任何合并后的模型改动都必须让旧快照失效，绝不能回滚时把后续写入一起抹掉。
    if let Some(expected_sha256) = &record.model_after_sha256 {
        let current_bytes = match std::fs::read(state.model().path()) {
            Ok(bytes) => bytes,
            Err(err) => return stale(format!("current model.json cannot be read: {err}")),
        };
        let actual_sha256 = khaen_host::sha256_hex(&current_bytes);
        if &actual_sha256 != expected_sha256 {
            return stale(format!(
                "current model.json content changed after merged apply (sha256 {actual_sha256} != {expected_sha256})"
            ));
        }
    }
    let model_bytes = match std::fs::read(dir.join(MODEL_BACKUP)) {
        Ok(bytes) => bytes,
        Err(err) => return stale(format!("backup model.json cannot be read: {err}")),
    };
    let previous_model: Model = match serde_json::from_slice(&model_bytes) {
        Ok(model) => model,
        Err(err) => return stale(format!("backup model.json is not a valid model: {err}")),
    };
    if previous_model.version != record.model_before_version {
        return stale(format!(
            "backup model version {} does not match the recorded previous version {}",
            previous_model.version, record.model_before_version
        ));
    }
    let previous_artifact = if record.has_previous_artifact {
        match std::fs::read(dir.join(ARTIFACT_BACKUP)) {
            Ok(bytes) => Some(bytes),
            Err(err) => return stale(format!("backup calibration artifact cannot be read: {err}")),
        }
    } else {
        None
    };
    MergedRollbackLookup::Ready(LoadedMergedRollback {
        record,
        previous_model_bytes: model_bytes,
        previous_artifact,
    })
}

/// 捕获当前（合并后的）模型原始字节与产物；回滚中途失败时用它恢复现场（字节级恢复）。
pub(crate) fn capture_state(state: &DaemonState) -> Result<MergedStateSnapshot, ApiError> {
    let snapshot = state.model().snapshot();
    if !snapshot.exists {
        return Err(internal("current model.json is missing"));
    }
    if let Some(err) = snapshot.error {
        return Err(internal(format!(
            "current model.json cannot be loaded: {err}"
        )));
    }
    let model_bytes = match std::fs::read(state.model().path()) {
        Ok(bytes) => bytes,
        Err(err) => return Err(internal(format!("cannot read current model.json: {err}"))),
    };
    if serde_json::from_slice::<Model>(&model_bytes).is_err() {
        return Err(internal("current model.json is not a valid model"));
    }
    let artifact = match std::fs::read(artifact_path(state)) {
        Ok(bytes) => Some(bytes),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            return Err(internal(format!(
                "cannot read current calibration artifact: {err}"
            )))
        }
    };
    Ok(MergedStateSnapshot {
        model_bytes,
        artifact,
    })
}

/// 按备份字节恢复 `model.json` 与 `calibration/apply-plan.json`，再刷新 ModelStore 缓存。
/// 先恢复产物再写模型；失败由调用方再恢复当前快照。模型保持合并前磁盘上的原始字节（不经规范化改写）。
pub(crate) fn restore_state(
    state: &DaemonState,
    model_bytes: &[u8],
    artifact: Option<&[u8]>,
) -> Result<(), ApiError> {
    let expected_model: Model = serde_json::from_slice(model_bytes)
        .map_err(|err| internal(format!("cannot parse model backup: {err}")))?;
    let store = CalibrationStore::new(state.state_dir());
    match artifact {
        Some(bytes) => {
            let mut pending = store
                .stage(bytes)
                .map_err(|err| internal(format!("cannot stage calibration artifact: {err}")))?;
            pending
                .install()
                .map_err(|err| internal(format!("cannot install calibration artifact: {err}")))?;
        }
        None => match std::fs::remove_file(store.path()) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(internal(format!(
                    "cannot remove merged calibration artifact: {err}"
                )))
            }
        },
    }
    crate::plan_store::write_atomic(state.state_dir(), &state.model().path(), model_bytes)
        .map_err(|err| internal(format!("cannot restore model.json: {err}")))?;
    let snapshot = state.model().reload();
    if !snapshot.exists || snapshot.error.is_some() {
        return Err(internal("restored model.json cannot be reloaded"));
    }
    if snapshot.model.version != expected_model.version {
        return Err(internal(format!(
            "restored model version {} does not match backup version {}",
            snapshot.model.version, expected_model.version
        )));
    }
    Ok(())
}

/// 清掉某个 job 的合并回滚快照（best effort）。
pub(crate) fn discard(state: &DaemonState, job_id: &str) {
    let Some(dir) = job_dir(state, job_id) else {
        return;
    };
    if dir.exists() {
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// T470：串行化会改 `model.json` / 回滚快照的校准 apply 与 rollback 流程。
///
/// 合并 apply 是“读当前 model → 合并 → 写新版本”，两个并发请求在没有串行化时会读到同一个旧版本
/// 并各自写出 version+1（实测两个 200 都报 version=4，最后一层覆盖另一层）。rollback 也需要与新的
/// apply 互斥，否则可能在恢复旧 model 后又有人基于旧快照合并。路由 handler 在进入流程前持有此锁；
/// 同步的 `merged_calibration_sync` 只从已持锁的 handler 的 blocking 任务里调用（测试可直接调用）。
/// T471：直接改 model 的四个 HTTP 写入口（`PUT /api/channels/{id}`、`PUT /api/routing`、
/// `POST /api/routing:preset`、`PUT /api/bass`）也持有同一把锁，避免这些编辑插进合并 apply 的
/// 读-改-写窗口造成 version 覆盖；之后才到达的编辑仍会让旧快照因 model 版本不符而被 409 拒绝。
/// T472：AES67 内容对齐与合并回滚的 `model_after_sha256` 也在这把锁内；T473：volume/mute/
/// audio-profile 三段写路径的提交分支同样持锁。T474：启动下发与 plan_watch 的后台重编译/重推
/// 用 [`lock_flow_blocking`] 等待此锁，避免在 HTTP prepare 与 commit 之间抢草稿或绕过 CAS 窗口。
/// T477：系统页 `POST /api/system/engine`（start/stop）与 `POST /api/system/restart` 也持此锁，
/// 避免在合并流程的读-改-写/引擎下发窗口内通过 systemctl 启停或重启 rt-host。
/// 同轮把 `PUT /api/aes67/input`（apply=true）的 FLOW_LOCK guard 生命周期修正为覆盖同步后的重启。
/// T478：`POST /api/speaker-test` 起测试音也持此锁到转发回执返回（`/stop` 不取锁、保持即时）。
/// 边界：仍不经此锁的只有一次性初始化/迁移/测试写入；任何新的 HTTP/后台 model 写入口都必须
/// 先持此锁，并补并发测试。
static FLOW_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(crate) async fn lock_flow() -> tokio::sync::MutexGuard<'static, ()> {
    FLOW_LOCK.lock().await
}

/// T474：给 **同步 std::thread 后台路径**（启动下发、plan_watch tick/重推）使用的阻塞版锁。
/// 调用方必须不在 tokio runtime 线程中（生产里是 main / `std::thread::spawn`，单测是 `#[test]`）；
/// `blocking_lock` 会等待 HTTP handler 持有的 async guard 释放，再读 model 快照并编译下发。
pub(crate) fn lock_flow_blocking() -> tokio::sync::MutexGuard<'static, ()> {
    FLOW_LOCK.blocking_lock()
}
