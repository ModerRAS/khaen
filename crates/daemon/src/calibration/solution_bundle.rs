//! 求解输入快照与每次求解的不可变产物 bundle（M1-04 / M1-05）。
//!
//! # 目录约定（都在工程目录下，不改动旧工程文件）
//!
//! ```text
//! projects/<id>/solves/<job_id>/
//!   inputs/                     受理时冻结的只读输入（measurement/、targets/<curve_id>.json、config/）
//!     snapshot.json             SolveSnapshot 文档（记录每份输入 sha256、请求/预算/布局/target 绑定）
//!   snapshot.json               inputs/snapshot.json 的同字节副本（含 job_id；与 snapshot.sha256 对账）
//!   snapshot.sha256             snapshot.json 的 sha256（发布后只读）
//!   analysis/                   真实分析报告 + 每通道/每位置 IR（从求解工作区发布）
//!   plan/plan.bin               求解器编译出的原始 plan（raw plan，不冒充最终合并图）
//!   solution/solution.json      求解结果（内含 job_id / snapshot_sha256 / targets 绑定）
//!   manifest.sha256             求解器封存清单（solution + plan）
//!   manifest.json               本模块的 bundle manifest（最后原子写入 = 发布提交点）
//! ```
//!
//! 读取一律只从 `solves/<job_id>/`，逐项对账 manifest（job_id、solution_sha256、
//! raw_plan_sha256、snapshot_sha256、manifest_sha256、每个 artifact 的 sha256/字节数）。
//! 缺失返回 NotFound，摘要不符返回 ShaMismatch；绝不回落到工程当前文件。

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use khaen_calibration::job::sha256_hex;

/// 工程目录下求解产物根目录。
pub const SOLVES_DIR: &str = "solves";
/// 冻结输入目录（`solves/<job_id>/inputs`）。
pub const INPUTS_DIR: &str = "inputs";
/// 快照文档文件名。
pub const SNAPSHOT_FILE: &str = "snapshot.json";
/// 快照 sha256 文件名（hex + 换行）。
pub const SNAPSHOT_SHA_FILE: &str = "snapshot.sha256";
/// bundle manifest 文件名（发布提交点）。
pub const BUNDLE_MANIFEST_FILE: &str = "manifest.json";
/// 绑定中止标记（受理后冻结/绑定失败时写，工作线程等待时看到即失败）。
pub const ABORT_FILE: &str = "BINDING_ABORTED";

/// 快照文档 schema。
pub const SNAPSHOT_SCHEMA: &str = "khaen-calibration-solve-snapshot/v1";
/// bundle manifest schema。
pub const BUNDLE_MANIFEST_SCHEMA: &str = "khaen-calibration-solution-bundle/v1";

/// REST 下载名：solution.json。
pub const ARTIFACT_SOLUTION: &str = "solution.json";
/// REST 下载名：plan.bin（raw plan）。
pub const ARTIFACT_PLAN: &str = "plan.bin";
/// REST 下载名：bundle manifest。
pub const ARTIFACT_BUNDLE_MANIFEST: &str = "manifest.json";
/// REST 下载名：sealed manifest.sha256。
pub const ARTIFACT_SEALED_MANIFEST: &str = "manifest.sha256";
/// REST 下载名：snapshot.json。
pub const ARTIFACT_SNAPSHOT: &str = "snapshot.json";

/// 一个冻结输入文件的记录（path 相对 `inputs/`，'/' 分隔）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotFile {
    pub path: String,
    pub sha256: String,
    pub bytes: u64,
    pub role: String,
}

/// 冻结的测量/配置输入文件集合。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotFileSet {
    #[serde(default)]
    pub files: Vec<SnapshotFile>,
}

/// 按组目标曲线与求解绑定（curve_id + 内容 sha256；声明组/布局来自曲线文件本身）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetBinding {
    pub group: String,
    pub curve_id: String,
    /// 相对 `inputs/` 的路径（例如 `targets/<curve_id>.json`）；缺失时为 None。
    #[serde(default)]
    pub path: Option<String>,
    pub present: bool,
    /// 曲线文件字节 sha256（到达 bundle 的完整性摘要）；缺失时为 None。
    #[serde(default)]
    pub sha256: Option<String>,
    /// 曲线声明的内容内容寻址 sha256（= 曲线文件 id/version，求解 solution.targets[].curve_sha256）；缺失时为 None。
    #[serde(default)]
    pub content_sha256: Option<String>,
    #[serde(default)]
    pub bytes: Option<u64>,
    #[serde(default)]
    pub curve_group: Option<String>,
    #[serde(default)]
    pub curve_layout: Option<String>,
    #[serde(default)]
    pub curve_version: Option<Value>,
}

/// 目标输入集合 + 绑定。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotTargets {
    #[serde(default)]
    pub files: Vec<SnapshotFile>,
    #[serde(default)]
    pub bindings: Vec<TargetBinding>,
}

/// 冻结的求解输入快照文档（`solves/<job_id>/inputs/snapshot.json`）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotDocument {
    pub schema: String,
    #[serde(default)]
    pub job_id: String,
    pub project: String,
    pub captured_unix: u64,
    /// 已解析的求解请求（含已落定的 channels、stimulus spec+来源、预算请求等）。
    pub request: Value,
    /// 布局/组派生（groups_from_state_dir 的冻结副本）。
    pub layout: Value,
    pub measurement: SnapshotFileSet,
    pub config: SnapshotFileSet,
    pub targets: SnapshotTargets,
}

/// bundle manifest 里的一个产物。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleArtifact {
    /// REST 下载名。
    pub name: String,
    /// 相对 `solves/<job_id>/` 的路径。
    pub path: String,
    pub sha256: String,
    pub bytes: u64,
    pub kind: String,
}

/// 每次求解的 bundle manifest（`solves/<job_id>/manifest.json`）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleManifest {
    pub schema: String,
    pub job_id: String,
    pub project_id: String,
    pub created_unix: u64,
    /// 冻结快照文档的 sha256（= snapshot.json 字节摘要）。
    pub snapshot_sha256: String,
    /// solution/solution.json 的 sha256。
    pub solution_sha256: String,
    /// plan/plan.bin（raw plan）的 sha256。
    pub raw_plan_sha256: String,
    /// raw plan 的 graph_id（不是最终合并应用图）。
    pub raw_plan_graph_id: String,
    /// 求解器封存清单 manifest.sha256 文件的 sha256。
    pub manifest_sha256: String,
    /// analysis/report.json 的 sha256（如果有）。
    #[serde(default)]
    pub analysis_report_sha256: Option<String>,
    /// 求解时绑定的按组曲线 id（= 内容 sha256）。
    pub group_curves: BTreeMap<String, String>,
    /// 曲线绑定（组、curve_id、sha256、声明组/布局）。
    pub targets: Vec<TargetBinding>,
    pub artifacts: Vec<BundleArtifact>,
}

/// bundle 读取错误类别。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BundleErrorKind {
    /// 没有该 bundle / 没有该产物。
    NotFound,
    /// 摘要/身份对不上（被改动或 manifest 自相矛盾）。
    ShaMismatch,
    /// 结构非法/IO 失败/未完成发布。
    Invalid,
}

/// bundle 读取/写入错误（稳定码 + 人读说明）。
#[derive(Clone, Debug)]
pub struct BundleError {
    pub kind: BundleErrorKind,
    pub code: &'static str,
    pub message: String,
}

impl BundleError {
    pub fn not_found(message: impl Into<String>) -> Self {
        Self {
            kind: BundleErrorKind::NotFound,
            code: "artifact_not_found",
            message: message.into(),
        }
    }
    pub fn mismatch(message: impl Into<String>) -> Self {
        Self {
            kind: BundleErrorKind::ShaMismatch,
            code: "artifact_sha_mismatch",
            message: message.into(),
        }
    }
    pub fn invalid(message: impl Into<String>) -> Self {
        Self {
            kind: BundleErrorKind::Invalid,
            code: "solution_bundle_invalid",
            message: message.into(),
        }
    }
}

impl std::fmt::Display for BundleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for BundleError {}

static UNIQUE: AtomicU64 = AtomicU64::new(0);

/// 一个安全单段路径名（job id / 文件名）：非空、无路径分隔符、无 `..`。
pub fn is_safe_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains(':')
        && name
            .bytes()
            .all(|b| b.is_ascii_graphic() && !b.is_ascii_control())
}

/// 相对路径只允许普通段（防目录穿越）。
pub fn is_safe_relative(path: &str) -> bool {
    if path.is_empty() || path.starts_with('/') || path.contains('\\') || path.contains(':') {
        return false;
    }
    Path::new(path)
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn unique_suffix() -> String {
    let seq = UNIQUE.fetch_add(1, Ordering::Relaxed);
    format!("{}-{}-{}", std::process::id(), now_unix(), seq)
}

/// 同目录临时文件 -> fsync -> 原子 rename。
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), BundleError> {
    let parent = path.parent().ok_or_else(|| {
        BundleError::invalid(format!("path {} has no parent directory", path.display()))
    })?;
    fs::create_dir_all(parent)
        .map_err(|e| BundleError::invalid(format!("cannot create {}: {e}", parent.display())))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| BundleError::invalid(format!("path {} has no file name", path.display())))?;
    let tmp = parent.join(format!(".{file_name}.tmp-{}", unique_suffix()));
    let result = (|| -> Result<(), std::io::Error> {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&tmp);
        return Err(BundleError::invalid(format!(
            "cannot atomically write {}: {error}",
            path.display()
        )));
    }
    Ok(())
}

/// 读文件并算 sha256；缺失返回 NotFound。
pub fn read_file_hashed(path: &Path) -> Result<(Vec<u8>, String), BundleError> {
    let bytes = fs::read(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            BundleError::not_found(format!("bundle artifact {} does not exist", path.display()))
        } else {
            BundleError::invalid(format!("cannot read {}: {error}", path.display()))
        }
    })?;
    let sha = sha256_hex(&bytes);
    Ok((bytes, sha))
}

fn walk_files(root: &Path, current: &Path, out: &mut Vec<String>) -> Result<(), BundleError> {
    if !current.is_dir() {
        return Ok(());
    }
    let entries = fs::read_dir(current)
        .map_err(|e| BundleError::invalid(format!("cannot list {}: {e}", current.display())))?;
    for entry in entries {
        let entry = entry
            .map_err(|e| BundleError::invalid(format!("cannot list {}: {e}", current.display())))?;
        let path = entry.path();
        if path.is_dir() {
            walk_files(root, &path, out)?;
        } else if path.is_file() {
            let relative = path.strip_prefix(root).map_err(|_| {
                BundleError::invalid(format!("{} is outside {}", path.display(), root.display()))
            })?;
            out.push(relative.to_string_lossy().replace('\\', "/"));
        }
    }
    out.sort();
    Ok(())
}

/// 递归列目录内文件（相对路径，'/' 分隔，已排序）。
pub fn list_files(root: &Path) -> Result<Vec<String>, BundleError> {
    let mut out = Vec::new();
    walk_files(root, root, &mut out)?;
    Ok(out)
}

/// 复制一个输入目录树到 `dest_root`（真实字节 + 重新计算 sha256）；返回记录列表。
/// 源目录不存在时返回空列表（受理仍成功，求解阶段按真实原因失败）。
pub fn copy_input_tree(
    source_dir: &Path,
    dest_root: &Path,
    role: &str,
) -> Result<Vec<SnapshotFile>, BundleError> {
    let mut files = Vec::new();
    if !source_dir.is_dir() {
        return Ok(files);
    }
    for relative in list_files(source_dir)? {
        if !is_safe_relative(&relative) {
            return Err(BundleError::invalid(format!(
                "unsafe input path {relative:?}"
            )));
        }
        let source = source_dir.join(&relative);
        // 记录路径相对 inputs/ 根（例如 measurement/measurement.json），与工作区布局一致。
        let recorded = format!("{role}/{relative}");
        let dest = dest_root.join(&recorded);
        files.extend(copy_input_file(&source, &dest, &recorded, role)?);
    }
    Ok(files)
}

/// 复制单个输入文件到冻结目录（真实写入 + 回读哈希）；源缺失返回空列表。
pub fn copy_input_file(
    source: &Path,
    dest: &Path,
    relative: &str,
    role: &str,
) -> Result<Vec<SnapshotFile>, BundleError> {
    if !source.is_file() {
        return Ok(Vec::new());
    }
    if !is_safe_relative(relative) {
        return Err(BundleError::invalid(format!(
            "unsafe input path {relative:?}"
        )));
    }
    let bytes = fs::read(source).map_err(|e| {
        BundleError::invalid(format!(
            "cannot read frozen input source {}: {e}",
            source.display()
        ))
    })?;
    write_atomic(dest, &bytes)?;
    let (read_back, sha) = read_file_hashed(dest)?;
    if read_back != bytes || sha != sha256_hex(&bytes) {
        return Err(BundleError::mismatch(format!(
            "frozen input {} did not read back byte-identically",
            dest.display()
        )));
    }
    Ok(vec![SnapshotFile {
        path: relative.to_string(),
        sha256: sha,
        bytes: read_back.len() as u64,
        role: role.to_string(),
    }])
}

/// 写快照文档（紧凑 pretty JSON + 尾换行），返回字节与 sha256。
pub fn snapshot_bytes(document: &SnapshotDocument) -> Result<(Vec<u8>, String), BundleError> {
    let mut bytes = serde_json::to_vec_pretty(document)
        .map_err(|e| BundleError::invalid(format!("cannot serialize snapshot: {e}")))?;
    bytes.push(b'\n');
    let sha = sha256_hex(&bytes);
    Ok((bytes, sha))
}

/// 工程目录下的 solves 根。
pub fn solves_root(project_dir: &Path) -> PathBuf {
    project_dir.join(SOLVES_DIR)
}

/// 某 job 的 bundle 目录。
pub fn job_bundle_dir(project_dir: &Path, job_id: &str) -> PathBuf {
    solves_root(project_dir).join(job_id)
}

/// 创建受理期暂存目录（与最终 solves/<job_id>/inputs 同卷，绑定即 rename）。
pub fn new_staging_inputs_dir(project_dir: &Path) -> Result<PathBuf, BundleError> {
    let root = solves_root(project_dir);
    fs::create_dir_all(&root)
        .map_err(|e| BundleError::invalid(format!("cannot create {}: {e}", root.display())))?;
    let dir = root.join(format!(".staging-inputs-{}", unique_suffix()));
    fs::create_dir_all(&dir)
        .map_err(|e| BundleError::invalid(format!("cannot create {}: {e}", dir.display())))?;
    Ok(dir)
}

/// 绑定结果：job 目录与快照 sha256。
#[derive(Clone, Debug)]
pub struct BoundSolveInputs {
    pub job_dir: PathBuf,
    pub snapshot_sha256: String,
}

/// 把暂存输入（含 snapshot 文档）绑定为 `solves/<job_id>/inputs/` 并写出根副本 + sha。
/// 只在 job_id 已知（JobManager.start 返回）后调用；同一 job_id 不可重复绑定。
pub fn bind_staged_inputs(
    project_dir: &Path,
    job_id: &str,
    staging_dir: &Path,
    document: &mut SnapshotDocument,
) -> Result<BoundSolveInputs, BundleError> {
    if !is_safe_name(job_id) {
        return Err(BundleError::invalid(format!(
            "job id {job_id:?} is not a safe bundle directory name"
        )));
    }
    let job_dir = job_bundle_dir(project_dir, job_id);
    if job_dir.exists() {
        return Err(BundleError::invalid(format!(
            "solve bundle {} already exists",
            job_dir.display()
        )));
    }
    document.job_id = job_id.to_string();
    document.schema = SNAPSHOT_SCHEMA.to_string();
    let (bytes, sha) = snapshot_bytes(document)?;
    fs::create_dir_all(&job_dir)
        .map_err(|e| BundleError::invalid(format!("cannot create {}: {e}", job_dir.display())))?;
    write_atomic(&staging_dir.join(SNAPSHOT_FILE), &bytes)?;
    let inputs_dir = job_dir.join(INPUTS_DIR);
    if let Err(error) = fs::rename(staging_dir, &inputs_dir) {
        let _ = fs::remove_dir_all(&job_dir);
        return Err(BundleError::invalid(format!(
            "cannot bind staged inputs {} -> {}: {error}",
            staging_dir.display(),
            inputs_dir.display()
        )));
    }
    write_atomic(&job_dir.join(SNAPSHOT_FILE), &bytes)?;
    write_atomic(
        &job_dir.join(SNAPSHOT_SHA_FILE),
        format!("{sha}\n").as_bytes(),
    )?;
    Ok(BoundSolveInputs {
        job_dir,
        snapshot_sha256: sha,
    })
}

/// 写绑定失败标记（工作线程等待绑定时看到即失败，不会卡到超时）。
pub fn abort_job_binding(project_dir: &Path, job_id: &str, reason: &str) {
    if !is_safe_name(job_id) {
        return;
    }
    let dir = job_bundle_dir(project_dir, job_id);
    let _ = fs::create_dir_all(&dir);
    let _ = write_atomic(&dir.join(ABORT_FILE), format!("{reason}\n").as_bytes());
}

/// 绑定是否就绪（worker 轮询用）。
pub fn binding_ready(project_dir: &Path, job_id: &str) -> bool {
    let job_dir = job_bundle_dir(project_dir, job_id);
    job_dir.join(INPUTS_DIR).join(SNAPSHOT_FILE).is_file()
        && job_dir.join(SNAPSHOT_FILE).is_file()
        && job_dir.join(SNAPSHOT_SHA_FILE).is_file()
}

/// 读取绑定失败原因（若存在）。
pub fn binding_abort_reason(project_dir: &Path, job_id: &str) -> Option<String> {
    let path = job_bundle_dir(project_dir, job_id).join(ABORT_FILE);
    fs::read_to_string(path).ok()
}

/// 对账已绑定快照：根副本 == inputs 副本、sha 文件匹配、job_id 匹配、每个冻结输入文件哈希匹配。
pub fn verify_bound_snapshot(
    project_dir: &Path,
    job_id: &str,
) -> Result<(SnapshotDocument, String), BundleError> {
    if !is_safe_name(job_id) {
        return Err(BundleError::invalid(format!(
            "job id {job_id:?} is not a safe bundle directory name"
        )));
    }
    let job_dir = job_bundle_dir(project_dir, job_id);
    let (root_bytes, root_sha) = read_file_hashed(&job_dir.join(SNAPSHOT_FILE))?;
    let (inputs_bytes, inputs_sha) =
        read_file_hashed(&job_dir.join(INPUTS_DIR).join(SNAPSHOT_FILE))?;
    let recorded = fs::read_to_string(job_dir.join(SNAPSHOT_SHA_FILE)).map_err(|e| {
        BundleError::invalid(format!("cannot read snapshot.sha256 for {job_id}: {e}"))
    })?;
    let recorded = recorded.trim();
    if root_bytes != inputs_bytes || root_sha != inputs_sha {
        return Err(BundleError::mismatch(format!(
            "snapshot.json of {job_id} differs from its frozen inputs copy: root {root_sha}, inputs {inputs_sha}"
        )));
    }
    if !root_sha.eq_ignore_ascii_case(recorded) {
        return Err(BundleError::mismatch(format!(
            "snapshot {job_id} hashes to {root_sha}, but snapshot.sha256 records {recorded}"
        )));
    }
    let document: SnapshotDocument = serde_json::from_slice(&root_bytes).map_err(|e| {
        BundleError::invalid(format!("snapshot of {job_id} is not valid JSON: {e}"))
    })?;
    if document.schema != SNAPSHOT_SCHEMA {
        return Err(BundleError::invalid(format!(
            "snapshot of {job_id} declares schema {:?}, expected {SNAPSHOT_SCHEMA}",
            document.schema
        )));
    }
    if document.job_id != job_id {
        return Err(BundleError::mismatch(format!(
            "snapshot bound to job {:?} was read as {job_id}",
            document.job_id
        )));
    }
    let inputs_dir = job_dir.join(INPUTS_DIR);
    let all_files = document
        .measurement
        .files
        .iter()
        .chain(document.config.files.iter())
        .chain(document.targets.files.iter());
    for file in all_files {
        if !is_safe_relative(&file.path) {
            return Err(BundleError::invalid(format!(
                "snapshot of {job_id} lists unsafe path {:?}",
                file.path
            )));
        }
        let (_, actual) = read_file_hashed(&inputs_dir.join(&file.path)).map_err(|error| {
            BundleError::not_found(format!(
                "frozen input {} of {job_id} is missing: {}",
                file.path, error.message
            ))
        })?;
        if !actual.eq_ignore_ascii_case(&file.sha256) {
            return Err(BundleError::mismatch(format!(
                "frozen input {} of {job_id} was modified after acceptance: expected {}, got {actual}",
                file.path, file.sha256
            )));
        }
    }
    Ok((document, root_sha))
}

/// 把冻结输入（按快照逐文件校验后）物化到求解私有工作区；求解器只读这份字节。
pub fn materialize_inputs(
    project_dir: &Path,
    job_id: &str,
    document: &SnapshotDocument,
    work_root: &Path,
) -> Result<(), BundleError> {
    let inputs_dir = job_bundle_dir(project_dir, job_id).join(INPUTS_DIR);
    let all_files = document
        .measurement
        .files
        .iter()
        .chain(document.config.files.iter())
        .chain(document.targets.files.iter());
    for file in all_files {
        if !is_safe_relative(&file.path) {
            return Err(BundleError::invalid(format!(
                "snapshot lists unsafe path {:?}",
                file.path
            )));
        }
        let source = inputs_dir.join(&file.path);
        let (bytes, sha) = read_file_hashed(&source)?;
        if !sha.eq_ignore_ascii_case(&file.sha256) || bytes.len() as u64 != file.bytes {
            return Err(BundleError::mismatch(format!(
                "frozen input {} changed before solve: expected {} ({} bytes), got {sha} ({} bytes)",
                file.path, file.sha256, file.bytes, bytes.len()
            )));
        }
        let dest = work_root.join(&file.path);
        write_atomic(&dest, &bytes)?;
        let (_, copied_sha) = read_file_hashed(&dest)?;
        if copied_sha != sha {
            return Err(BundleError::mismatch(format!(
                "materialized input {} in the solve work dir hashes to {copied_sha}, expected {sha}", file.path
            )));
        }
    }
    Ok(())
}

/// 发布结果。
#[derive(Clone, Debug)]
pub struct PublishResult {
    pub manifest: BundleManifest,
    pub manifest_bytes: Vec<u8>,
    pub bundle_manifest_sha256: String,
    pub job_dir: PathBuf,
}

/// 把求解工作区的产物发布到 `solves/<job_id>/`，并最后原子写 `manifest.json`（提交点）。
/// 发布前逐文件回读哈希；manifest 未出现前读取一律 NotFound。
pub fn publish_bundle(
    project_dir: &Path,
    job_id: &str,
    work_dir: &Path,
    snapshot_sha256: &str,
    group_curves: &BTreeMap<String, String>,
    targets: &[TargetBinding],
) -> Result<PublishResult, BundleError> {
    if !is_safe_name(job_id) {
        return Err(BundleError::invalid(format!(
            "job id {job_id:?} is not a safe bundle directory name"
        )));
    }
    let job_dir = job_bundle_dir(project_dir, job_id);
    if !job_dir.join(INPUTS_DIR).is_dir() {
        return Err(BundleError::invalid(format!(
            "cannot publish {job_id}: frozen inputs are missing"
        )));
    }
    let (snapshot_bytes, snapshot_sha) = read_file_hashed(&job_dir.join(SNAPSHOT_FILE))?;
    if !snapshot_sha.eq_ignore_ascii_case(snapshot_sha256) {
        return Err(BundleError::mismatch(format!(
            "snapshot of {job_id} hashes to {snapshot_sha}, but the solve used {snapshot_sha256}"
        )));
    }
    let inputs_snapshot_bytes =
        fs::read(job_dir.join(INPUTS_DIR).join(SNAPSHOT_FILE)).map_err(|e| {
            BundleError::invalid(format!(
                "cannot read frozen inputs snapshot of {job_id}: {e}"
            ))
        })?;
    if inputs_snapshot_bytes != snapshot_bytes {
        return Err(BundleError::mismatch(format!(
            "frozen inputs snapshot of {job_id} differs from its bound copy"
        )));
    }
    let solution_bytes =
        fs::read(work_dir.join("solution").join("solution.json")).map_err(|e| {
            BundleError::invalid(format!(
                "cannot read solved solution.json in {}: {e}",
                work_dir.display()
            ))
        })?;
    let plan_bytes = fs::read(work_dir.join("plan").join("plan.bin")).map_err(|e| {
        BundleError::invalid(format!(
            "cannot read solved plan/plan.bin in {}: {e}",
            work_dir.display()
        ))
    })?;
    let sealed_manifest_bytes = fs::read(work_dir.join("manifest.sha256")).map_err(|e| {
        BundleError::invalid(format!(
            "cannot read solved manifest.sha256 in {}: {e}",
            work_dir.display()
        ))
    })?;
    let solution_sha256 = sha256_hex(&solution_bytes);
    let raw_plan_sha256 = sha256_hex(&plan_bytes);
    let manifest_sha256 = sha256_hex(&sealed_manifest_bytes);
    let solution: Value = serde_json::from_slice(&solution_bytes).map_err(|e| {
        BundleError::invalid(format!(
            "solved solution.json of {job_id} is not valid JSON: {e}"
        ))
    })?;
    let raw_plan_graph_id = solution["plan"]["graph_id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    if raw_plan_graph_id.is_empty() {
        return Err(BundleError::invalid(format!(
            "solved solution.json of {job_id} has no plan.graph_id"
        )));
    }
    let project_id = solution["inputs"]["project"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let mut artifacts: Vec<BundleArtifact> = Vec::new();
    // 1) 冻结输入（含 inputs/snapshot.json）全部纳入 manifest 对账。
    let inputs_dir = job_dir.join(INPUTS_DIR);
    for relative in list_files(&inputs_dir)? {
        if !is_safe_relative(&relative) {
            return Err(BundleError::invalid(format!(
                "unsafe frozen input path {relative:?}"
            )));
        }
        let (bytes, sha) = read_file_hashed(&inputs_dir.join(&relative))?;
        artifacts.push(BundleArtifact {
            name: format!("{INPUTS_DIR}/{relative}"),
            path: format!("{INPUTS_DIR}/{relative}"),
            sha256: sha,
            bytes: bytes.len() as u64,
            kind: "frozen_input".to_string(),
        });
    }
    artifacts.push(BundleArtifact {
        name: ARTIFACT_SNAPSHOT.to_string(),
        path: SNAPSHOT_FILE.to_string(),
        sha256: snapshot_sha.clone(),
        bytes: snapshot_bytes.len() as u64,
        kind: "snapshot".to_string(),
    });
    // 2) analysis/ 下的报告与每通道/每位置 IR。
    let analysis_dir = work_dir.join("analysis");
    let mut analysis_report_sha256 = None;
    for relative in list_files(&analysis_dir)? {
        if !is_safe_relative(&relative) {
            return Err(BundleError::invalid(format!(
                "unsafe analysis output path {relative:?}"
            )));
        }
        let (bytes, sha) = read_file_hashed(&analysis_dir.join(&relative))?;
        let relative_bundle = format!("analysis/{relative}");
        write_atomic(&job_dir.join(&relative_bundle), &bytes)?;
        if relative == "report.json" {
            analysis_report_sha256 = Some(sha.clone());
        }
        artifacts.push(BundleArtifact {
            name: relative_bundle.clone(),
            path: relative_bundle,
            sha256: sha,
            bytes: bytes.len() as u64,
            kind: if relative == "report.json" {
                "analysis_report"
            } else {
                "analysis_artifact"
            }
            .to_string(),
        });
    }
    // 3) raw plan / solution / sealed manifest。
    write_atomic(&job_dir.join("plan").join("plan.bin"), &plan_bytes)?;
    write_atomic(
        &job_dir.join("solution").join("solution.json"),
        &solution_bytes,
    )?;
    write_atomic(&job_dir.join("manifest.sha256"), &sealed_manifest_bytes)?;
    artifacts.push(BundleArtifact {
        name: ARTIFACT_SOLUTION.to_string(),
        path: "solution/solution.json".to_string(),
        sha256: solution_sha256.clone(),
        bytes: solution_bytes.len() as u64,
        kind: "solution".to_string(),
    });
    artifacts.push(BundleArtifact {
        name: ARTIFACT_PLAN.to_string(),
        path: "plan/plan.bin".to_string(),
        sha256: raw_plan_sha256.clone(),
        bytes: plan_bytes.len() as u64,
        kind: "raw_plan".to_string(),
    });
    artifacts.push(BundleArtifact {
        name: ARTIFACT_SEALED_MANIFEST.to_string(),
        path: "manifest.sha256".to_string(),
        sha256: manifest_sha256.clone(),
        bytes: sealed_manifest_bytes.len() as u64,
        kind: "sealed_manifest".to_string(),
    });
    let manifest = BundleManifest {
        schema: BUNDLE_MANIFEST_SCHEMA.to_string(),
        job_id: job_id.to_string(),
        project_id,
        created_unix: now_unix(),
        snapshot_sha256: snapshot_sha.clone(),
        solution_sha256,
        raw_plan_sha256,
        raw_plan_graph_id,
        manifest_sha256,
        analysis_report_sha256,
        group_curves: group_curves.clone(),
        targets: targets.to_vec(),
        artifacts,
    };
    let mut manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| BundleError::invalid(format!("cannot serialize bundle manifest: {e}")))?;
    manifest_bytes.push(b'\n');
    let bundle_manifest_sha256 = sha256_hex(&manifest_bytes);
    // 提交点：manifest.json 最后原子落盘；此前所有被引用文件已落盘。
    write_atomic(&job_dir.join(BUNDLE_MANIFEST_FILE), &manifest_bytes)?;
    Ok(PublishResult {
        manifest,
        manifest_bytes,
        bundle_manifest_sha256,
        job_dir,
    })
}

/// 读取并全面对账某 job 的 bundle manifest：job 身份、schema、每个 artifact 的 sha256/字节数、
/// 以及 top-level solution_sha256 / raw_plan_sha256 / snapshot_sha256 / manifest_sha256 交叉一致。
pub fn read_bundle_manifest(
    project_dir: &Path,
    job_id: &str,
) -> Result<(BundleManifest, Vec<u8>), BundleError> {
    if !is_safe_name(job_id) {
        return Err(BundleError::invalid(format!(
            "job id {job_id:?} is not a safe bundle directory name"
        )));
    }
    let job_dir = job_bundle_dir(project_dir, job_id);
    let manifest_path = job_dir.join(BUNDLE_MANIFEST_FILE);
    let manifest_bytes = fs::read(&manifest_path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            BundleError::not_found(format!(
                "solve job {job_id} has no published bundle at {}",
                manifest_path.display()
            ))
        } else {
            BundleError::invalid(format!("cannot read {}: {error}", manifest_path.display()))
        }
    })?;
    let manifest: BundleManifest = serde_json::from_slice(&manifest_bytes).map_err(|e| {
        BundleError::invalid(format!(
            "bundle manifest of {job_id} is not valid JSON: {e}"
        ))
    })?;
    if manifest.schema != BUNDLE_MANIFEST_SCHEMA {
        return Err(BundleError::invalid(format!(
            "bundle manifest of {job_id} declares schema {:?}, expected {BUNDLE_MANIFEST_SCHEMA}",
            manifest.schema
        )));
    }
    if manifest.job_id != job_id {
        return Err(BundleError::mismatch(format!(
            "bundle manifest belongs to job {:?}, not {job_id}",
            manifest.job_id
        )));
    }
    let mut seen: BTreeMap<&str, &BundleArtifact> = BTreeMap::new();
    for artifact in &manifest.artifacts {
        if !is_safe_relative(&artifact.path) {
            return Err(BundleError::invalid(format!(
                "bundle manifest of {job_id} lists unsafe path {:?}",
                artifact.path
            )));
        }
        let (bytes, actual) = read_file_hashed(&job_dir.join(&artifact.path))?;
        if bytes.len() as u64 != artifact.bytes {
            return Err(BundleError::mismatch(format!(
                "artifact {} of {job_id} is {} bytes, manifest records {}",
                artifact.name,
                bytes.len(),
                artifact.bytes
            )));
        }
        if !actual.eq_ignore_ascii_case(&artifact.sha256) {
            return Err(BundleError::mismatch(format!(
                "artifact {} of {job_id} hashes to {actual}, manifest records {}",
                artifact.name, artifact.sha256
            )));
        }
        seen.insert(artifact.name.as_str(), artifact);
    }
    let expect = |name: &str, recorded: &str, kind: &str| -> Result<(), BundleError> {
        let Some(artifact) = seen.get(name).copied() else {
            return Err(BundleError::mismatch(format!(
                "bundle manifest of {job_id} records {kind} {name} sha256 {recorded} but has no artifact entry for it"
            )));
        };
        if !artifact.sha256.eq_ignore_ascii_case(recorded) {
            return Err(BundleError::mismatch(format!(
                "bundle manifest of {job_id} is inconsistent: {kind} sha256 {recorded} vs artifact {} sha256 {}",
                artifact.name, artifact.sha256
            )));
        }
        Ok(())
    };
    expect(ARTIFACT_SOLUTION, &manifest.solution_sha256, "solution")?;
    expect(ARTIFACT_PLAN, &manifest.raw_plan_sha256, "raw plan")?;
    expect(ARTIFACT_SNAPSHOT, &manifest.snapshot_sha256, "snapshot")?;
    expect(
        ARTIFACT_SEALED_MANIFEST,
        &manifest.manifest_sha256,
        "sealed manifest",
    )?;
    let snapshot_input = seen
        .iter()
        .find(|(_, artifact)| artifact.path == format!("{INPUTS_DIR}/{SNAPSHOT_FILE}"))
        .map(|(_, artifact)| *artifact)
        .ok_or_else(|| {
            BundleError::mismatch(format!(
                "bundle manifest of {job_id} has no frozen inputs snapshot entry"
            ))
        })?;
    if !snapshot_input
        .sha256
        .eq_ignore_ascii_case(&manifest.snapshot_sha256)
    {
        return Err(BundleError::mismatch(format!(
            "frozen inputs snapshot of {job_id} hashes to {}, manifest.snapshot_sha256 is {}",
            snapshot_input.sha256, manifest.snapshot_sha256
        )));
    }
    Ok((manifest, manifest_bytes))
}

/// 只读某 job 的 bundle 产物并逐项对账；永不读取工程当前文件。
/// `name` 可以是 REST 名（solution.json / plan.bin / manifest.json / manifest.sha256 / snapshot.json）
/// 或 bundle 内 artifact 名（如 analysis/report.json、inputs/targets/<curve_id>.json）。
pub fn read_bundle_artifact(
    project_dir: &Path,
    job_id: &str,
    name: &str,
) -> Result<Vec<u8>, BundleError> {
    if !is_safe_name(job_id) {
        return Err(BundleError::invalid(format!(
            "job id {job_id:?} is not a safe bundle directory name"
        )));
    }
    let (manifest, manifest_bytes) = read_bundle_manifest(project_dir, job_id)?;
    if name == ARTIFACT_BUNDLE_MANIFEST {
        return Ok(manifest_bytes);
    }
    let job_dir = job_bundle_dir(project_dir, job_id);
    let artifact = manifest
        .artifacts
        .iter()
        .find(|artifact| artifact.name == name || artifact.path == name)
        .ok_or_else(|| {
            BundleError::not_found(format!(
                "solve job {job_id} bundle has no artifact {name:?}"
            ))
        })?;
    let (bytes, actual) = read_file_hashed(&job_dir.join(&artifact.path))?;
    if !actual.eq_ignore_ascii_case(&artifact.sha256) {
        return Err(BundleError::mismatch(format!(
            "artifact {} of {job_id} hashes to {actual}, manifest records {}",
            artifact.name, artifact.sha256
        )));
    }
    Ok(bytes)
}
