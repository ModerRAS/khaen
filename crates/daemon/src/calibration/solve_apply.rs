//! 求解 job 的 apply 前置校验（T38）：把工程目录里的那份方案接进既有两阶段控制面 apply。
//!
//! # 背景（为什么现在做）
//!
//! 四步链的第 3 步（[`super::solve_job`]）把方案落在 `projects/<id>/plan/plan.bin`：唯一副本在
//! 工程目录，并由工程根 `manifest.sha256` 与 `solution/solution.json` 一起封存；
//! [`super::solve_backend`] 的 bundle 只复核了**落盘那一刻**的字节。第 4 步"应用"此前对本 kind
//! 显式返回 409 `plan_unavailable`（不假成功），用户只能自己下载 plan.bin 绕开 daemon 的对账。
//!
//! 本模块补的正是"应用前再对一次账"：从 solution.json 读方案身份（`plan.sha256` /
//! `plan.bytes` / `plan.graph_id`），与工程 `manifest.sha256` 行、job 报告记录、磁盘字节四方
//! 对账；**只有全部一致**才把方案交给既有控制面两阶段 apply（[`super::api`] 的
//! prepare -> commit，按 `host_link.target` 路由）。本模块不调用控制面、不改运行态。
//!
//! # 备选方案（与被否掉的理由）
//!
//! - **在 REST 层另写一套 apply**：否。prepare/commit/abort、一次性 engine_token、幂等、按目标
//!   路由都已经在 `api.rs` 落地并有测试；第二套只会产生"两套应用语义"。
//! - **信任 job 目录里的 report.json 就 apply（不重算字节）**：否。report 是 job 侧记录，工程
//!   目录是另一份真相；"记录 + 磁盘字节 + 工程封存"三方对账才能发现"求解之后有人换过 plan"。
//! - **对账失败时尽力 apply**：否（明确禁止）。方案字节不可信时下发会直接改变出声行为，必须
//!   结构化失败并在 job 的 `apply.error` 留痕，绝不"尽力而为"。
//!
//! # 校验顺序（任一步失败都结构化失败，绝不 apply）
//!
//! 1. `solution/solution.json` 可读、schema 正确、声明了 `plan.{sha256,bytes,graph_id}`；
//! 2. 工程根 `manifest.sha256` 可读、格式正确，且含 `solution/solution.json` 与 `plan/plan.bin` 两行；
//! 3. solution 字节的 sha256 与 manifest 行、job 报告记录一致；
//! 4. plan 字节的 sha256 与字节数与 solution 声明、manifest 行、job 报告记录一致；
//! 5. plan 能解码为 khaen plan ABI v3，解码出的 graph_id 与 solution/job 记录一致，
//!    采样率/块长/通道数与 solution 声明一致。
//!
//! 失败码：[`super::service::code::SOLVE_PLAN_MISMATCH`]（409；`details.step` 指出哪一步、并带
//! 期望/实际 sha256 与字节数）；文件不存在/读不出来仍是既有的 `plan_unavailable`（409）——
//! "没有方案"和"方案对不上账"是两件事，码不混用。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use axum::http::StatusCode;
use serde_json::Value;

use khaen_core::plan::Plan;
use khaen_core::sha256::sha256_hex;

use super::service::{code, CalibrationError};
use super::solve_backend::{PROJECT_MANIFEST_FILE, SOLVE_PLAN_RELATIVE, SOLVE_SOLUTION_RELATIVE};
use super::solve_job::SOLUTION_SCHEMA;

/// 失败步骤名：solution.json 的形状/身份缺失。
pub const STEP_SOLUTION: &str = "solution";
/// 失败步骤名：工程 manifest.sha256（格式/缺行/自身被改）。
pub const STEP_MANIFEST: &str = "manifest";
/// 失败步骤名：solution 字节与 job 报告记录不符。
pub const STEP_SOLUTION_SHA256: &str = "solution_sha256";
/// 失败步骤名：plan 字节数与 solution 声明不符。
pub const STEP_PLAN_BYTES: &str = "plan_bytes";
/// 失败步骤名：plan 字节 sha256 与 solution 声明不符（篡改的主路径）。
pub const STEP_PLAN_SHA256: &str = "plan_sha256";
/// 失败步骤名：plan 不能解码为 ABI v3。
pub const STEP_PLAN_DECODE: &str = "plan_decode";
/// 失败步骤名：解码出的 graph_id 与记录不符。
pub const STEP_GRAPH_ID: &str = "graph_id";
/// 失败步骤名：解码出的采样率/块长/通道数与 solution 声明不符。
pub const STEP_PLAN_GEOMETRY: &str = "plan_geometry";
/// 失败步骤名：磁盘字节与 job 报告记录不符。
pub const STEP_JOB_RECORD: &str = "job_record";

/// job 报告里对方案的期望身份（来自 job 的 `solve` 元数据；缺失即 None，不补默认值）。
///
/// 为什么单独传：job 记录是"agent 侧"的固定证据，工程目录是"用户可写"的真相；两边都要参与对账。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SolvePlanExpectation {
    /// job 报告记录的 `plan/plan.bin` sha256。
    pub plan_sha256: Option<String>,
    /// job 报告记录的 graph_id。
    pub plan_graph_id: Option<String>,
    /// job 报告记录的 `solution/solution.json` sha256。
    pub solution_sha256: Option<String>,
    /// job 报告记录的工程 `manifest.sha256` 的 sha256（工程是否在求解后被改过）。
    pub manifest_sha256: Option<String>,
}

/// 对账通过后的方案引用（apply 用它的路径与已复核的 sha256）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedSolvePlan {
    /// 工程目录内 `plan/plan.bin` 的绝对/真实路径。
    pub plan_path: PathBuf,
    /// 磁盘字节的 sha256（= solution 声明 = manifest 行 = job 记录）。
    pub plan_sha256: String,
    /// 解码出的 graph_id（ABI v3 契约值）。
    pub plan_graph_id: String,
    /// `solution/solution.json` 磁盘字节的 sha256。
    pub solution_sha256: String,
    /// 工程 `manifest.sha256` 磁盘字节的 sha256。
    pub manifest_sha256: String,
    /// 方案字节数。
    pub plan_bytes: u64,
}

/// 求解方案的应用前对账：全部一致才返回可交给控制面 prepare 的方案引用。
///
/// 失败语义：文件缺失/不可读 -> 既有 `plan_unavailable`；任何"读到了但对不上" -> 新稳定码
/// `E_SOLVE_PLAN_MISMATCH`（409）。两种失败都带结构化 `details`，绝不返回一个"看起来能 apply"
/// 的方案。
pub fn verify_solve_plan(
    project_dir: &Path,
    job_id: &str,
    expected: &SolvePlanExpectation,
) -> Result<VerifiedSolvePlan, CalibrationError> {
    // ---- 1) solution.json：可读 + schema + 声明的方案身份 --------------------
    let solution_path = project_dir.join(SOLVE_SOLUTION_RELATIVE);
    let solution_bytes = fs::read(&solution_path).map_err(|error| {
        CalibrationError::plan_unavailable(
            job_id,
            format!(
                "the project has no readable {} ({error}): the solve step never wrote a result for this project, so there is nothing to apply",
                solution_path.display()
            ),
        )
    })?;
    let solution: Value = serde_json::from_slice(&solution_bytes).map_err(|error| {
        mismatched(
            job_id,
            project_dir,
            STEP_SOLUTION,
            format!(
                "{} is not valid JSON ({error}); a solve result that cannot be parsed is never applied",
                solution_path.display()
            ),
        )
    })?;
    let schema = solution.get("schema").and_then(Value::as_str);
    if schema != Some(SOLUTION_SCHEMA) {
        return Err(mismatched(
            job_id,
            project_dir,
            STEP_SOLUTION,
            format!(
                "{} declares schema {schema:?}, expected {SOLUTION_SCHEMA}: this daemon does not know how to reconcile that result, so it is not applied",
                solution_path.display()
            ),
        ));
    }
    let declared = solution.get("plan").ok_or_else(|| {
        mismatched(
            job_id,
            project_dir,
            STEP_SOLUTION,
            format!(
                "{} has no plan object: it does not record which plan was solved, so nothing can be reconciled",
                solution_path.display()
            ),
        )
    })?;
    let declared_sha256 = solution_identity(declared, "sha256", job_id, project_dir)?.to_string();
    if !is_sha256_hex(&declared_sha256) {
        return Err(mismatched(
            job_id,
            project_dir,
            STEP_SOLUTION,
            format!(
                "{} records plan.sha256 {declared_sha256:?}, which is not 64 hexadecimal characters",
                solution_path.display()
            ),
        ));
    }
    let declared_bytes = declared
        .get("bytes")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            mismatched(
                job_id,
                project_dir,
                STEP_SOLUTION,
                format!(
                    "{} does not record an integer plan.bytes: the plan size cannot be reconciled",
                    solution_path.display()
                ),
            )
        })?;
    let declared_graph_id =
        solution_identity(declared, "graph_id", job_id, project_dir)?.to_string();
    if declared_graph_id.is_empty() {
        return Err(mismatched(
            job_id,
            project_dir,
            STEP_SOLUTION,
            format!(
                "{} records an empty plan.graph_id: the plan identity cannot be reconciled",
                solution_path.display()
            ),
        ));
    }

    // ---- 2) 工程 manifest.sha256：可读 + 格式 + 含两行 ----------------------
    let manifest_path = project_dir.join(PROJECT_MANIFEST_FILE);
    let manifest_bytes = fs::read(&manifest_path).map_err(|error| {
        CalibrationError::plan_unavailable(
            job_id,
            format!(
                "the project manifest {} is unreadable ({error}): the solve result was never sealed, so it is not applied",
                manifest_path.display()
            ),
        )
    })?;
    let manifest_sha256 = sha256_hex(&manifest_bytes);
    if let Some(recorded) = expected.manifest_sha256.as_deref() {
        if !recorded.eq_ignore_ascii_case(&manifest_sha256) {
            return Err(sha_mismatch(
                job_id,
                project_dir,
                STEP_MANIFEST,
                format!(
                    "the project manifest {} was modified after the job sealed it",
                    manifest_path.display()
                ),
                recorded,
                &manifest_sha256,
            )
            .with_detail(
                "note",
                serde_json::json!(
                    "manifest.sha256 is the project's seal: a different file means the project (measurement, solution or plan) changed after the solve"
                ),
            ));
        }
    }
    let entries = parse_manifest(&manifest_path, &manifest_bytes, project_dir, job_id)?;

    // ---- 3) solution 字节：manifest 行 + job 记录 --------------------------
    let solution_sha256 = sha256_hex(&solution_bytes);
    let sealed_solution = sealed_sha(
        &entries,
        SOLVE_SOLUTION_RELATIVE,
        &manifest_path,
        project_dir,
        job_id,
    )?;
    if !sealed_solution.eq_ignore_ascii_case(&solution_sha256) {
        return Err(sha_mismatch(
            job_id,
            project_dir,
            STEP_MANIFEST,
            format!(
                "the project manifest lists {SOLVE_SOLUTION_RELATIVE}, but the file hashes to a different value"
            ),
            &sealed_solution,
            &solution_sha256,
        )
        .with_detail("expected_source", serde_json::json!("manifest.sha256"))
        .with_detail("actual_source", serde_json::json!("solution/solution.json bytes")));
    }
    if let Some(recorded) = expected.solution_sha256.as_deref() {
        if !recorded.eq_ignore_ascii_case(&solution_sha256) {
            return Err(sha_mismatch(
                job_id,
                project_dir,
                STEP_SOLUTION_SHA256,
                "solution.json does not match what the job report recorded".to_string(),
                recorded,
                &solution_sha256,
            )
            .with_detail("expected_source", serde_json::json!("job report.json"))
            .with_detail(
                "actual_source",
                serde_json::json!("solution/solution.json bytes"),
            ));
        }
    }

    // ---- 4) plan 字节：字节数 + sha256（solution / manifest / job 三方）----
    let plan_path = project_dir.join(SOLVE_PLAN_RELATIVE);
    let plan_bytes = fs::read(&plan_path).map_err(|error| {
        CalibrationError::plan_unavailable(
            job_id,
            format!(
                "the project plan {} is unreadable ({error}): there is no plan to apply",
                plan_path.display()
            ),
        )
    })?;
    let plan_sha256 = sha256_hex(&plan_bytes);
    let plan_len = plan_bytes.len() as u64;
    if plan_len != declared_bytes {
        return Err(bytes_mismatch(
            job_id,
            project_dir,
            STEP_PLAN_BYTES,
            format!(
                "{} is {plan_len} bytes, but solution.json records {declared_bytes} bytes for the solved plan",
                plan_path.display()
            ),
            declared_bytes,
            plan_len,
        )
        .with_detail("expected_sha256", serde_json::json!(declared_sha256))
        .with_detail("actual_sha256", serde_json::json!(plan_sha256)));
    }
    if !plan_sha256.eq_ignore_ascii_case(&declared_sha256) {
        return Err(sha_mismatch(
            job_id,
            project_dir,
            STEP_PLAN_SHA256,
            format!(
                "{} hashes to {plan_sha256} ({plan_len} bytes), but solution.json records {declared_sha256} ({declared_bytes} bytes): the plan was modified after the solve",
                plan_path.display()
            ),
            &declared_sha256,
            &plan_sha256,
        )
        .with_detail("expected_bytes", serde_json::json!(declared_bytes))
        .with_detail("actual_bytes", serde_json::json!(plan_len))
        .with_detail("expected_source", serde_json::json!("solution.json plan.sha256"))
        .with_detail("actual_source", serde_json::json!("plan/plan.bin bytes")));
    }
    let sealed_plan = sealed_sha(
        &entries,
        SOLVE_PLAN_RELATIVE,
        &manifest_path,
        project_dir,
        job_id,
    )?;
    if !sealed_plan.eq_ignore_ascii_case(&plan_sha256) {
        return Err(sha_mismatch(
            job_id,
            project_dir,
            STEP_MANIFEST,
            format!(
                "the project manifest lists {SOLVE_PLAN_RELATIVE} as a different plan than solution.json records (the solve result and the project seal disagree)"
            ),
            &sealed_plan,
            &plan_sha256,
        )
        .with_detail("expected_source", serde_json::json!("manifest.sha256"))
        .with_detail("actual_source", serde_json::json!("plan/plan.bin bytes"))
        .with_detail("solution_sha256", serde_json::json!(declared_sha256))
        .with_detail("plan_bytes", serde_json::json!(plan_len)));
    }
    if let Some(recorded) = expected.plan_sha256.as_deref() {
        if !recorded.eq_ignore_ascii_case(&plan_sha256) {
            return Err(sha_mismatch(
                job_id,
                project_dir,
                STEP_JOB_RECORD,
                "the project plan does not match the sha256 the job report recorded".to_string(),
                recorded,
                &plan_sha256,
            )
            .with_detail("expected_source", serde_json::json!("job report.json"))
            .with_detail("actual_source", serde_json::json!("plan/plan.bin bytes"))
            .with_detail("plan_bytes", serde_json::json!(plan_len)));
        }
    }

    // ---- 5) 解码：真 ABI v3 + graph_id / 几何身份 --------------------------
    let plan = Plan::decode(&plan_bytes).map_err(|error| {
        mismatched(
            job_id,
            project_dir,
            STEP_PLAN_DECODE,
            format!(
                "{} does not decode as a khaen plan ABI v3 file ({error}): a plan that cannot be decoded is never applied",
                plan_path.display()
            ),
        )
        .with_detail("expected_sha256", serde_json::json!(declared_sha256))
        .with_detail("actual_sha256", serde_json::json!(plan_sha256))
        .with_detail("expected_bytes", serde_json::json!(declared_bytes))
        .with_detail("actual_bytes", serde_json::json!(plan_len))
    })?;
    let plan_graph_id = plan.graph_id_hex();
    if !plan_graph_id.eq_ignore_ascii_case(&declared_graph_id) {
        return Err(mismatched(
            job_id,
            project_dir,
            STEP_GRAPH_ID,
            format!(
                "the decoded plan has graph_id {plan_graph_id}, but solution.json records {declared_graph_id}: the plan bytes are not the plan that was solved"
            ),
        )
        .with_detail("expected_graph_id", serde_json::json!(declared_graph_id))
        .with_detail("actual_graph_id", serde_json::json!(plan_graph_id))
        .with_detail("plan_sha256", serde_json::json!(plan_sha256)));
    }
    if let Some(recorded) = expected.plan_graph_id.as_deref() {
        if !recorded.eq_ignore_ascii_case(&plan_graph_id) {
            return Err(mismatched(
                job_id,
                project_dir,
                STEP_JOB_RECORD,
                format!(
                    "the decoded plan has graph_id {plan_graph_id}, but the job report records {recorded}"
                ),
            )
            .with_detail("expected_graph_id", serde_json::json!(recorded))
            .with_detail("actual_graph_id", serde_json::json!(plan_graph_id))
            .with_detail("plan_sha256", serde_json::json!(plan_sha256)));
        }
    }
    check_geometry(&plan, declared, &plan_path, project_dir, job_id)?;

    Ok(VerifiedSolvePlan {
        plan_path,
        plan_sha256,
        plan_graph_id,
        solution_sha256,
        manifest_sha256,
        plan_bytes: plan_len,
    })
}

/// solution.json 的 `plan.<field>` 必须是字符串（缺失即结构化失败，不补值）。
fn solution_identity<'a>(
    declared: &'a Value,
    field: &str,
    job_id: &str,
    project_dir: &Path,
) -> Result<&'a str, CalibrationError> {
    declared.get(field).and_then(Value::as_str).ok_or_else(|| {
        mismatched(
            job_id,
            project_dir,
            STEP_SOLUTION,
            format!("solution.json does not record a string plan.{field}: the plan identity cannot be reconciled"),
        )
    })
}

/// 解码出的方案几何（采样率/块长/通道数）必须与 solution.json 的声明一致。
fn check_geometry(
    plan: &Plan,
    declared: &Value,
    plan_path: &Path,
    project_dir: &Path,
    job_id: &str,
) -> Result<(), CalibrationError> {
    let channels = plan
        .routing
        .as_ref()
        .map(|routing| routing.dac_channels)
        .unwrap_or(0);
    let checks: [(&str, u64, u64); 3] = [
        (
            "sample_rate_hz",
            declared
                .get("sample_rate_hz")
                .and_then(Value::as_u64)
                .unwrap_or(u64::MAX),
            u64::from(plan.sample_rate),
        ),
        (
            "block_size",
            declared
                .get("block_size")
                .and_then(Value::as_u64)
                .unwrap_or(u64::MAX),
            u64::from(plan.block_size),
        ),
        (
            "channels",
            declared
                .get("channels")
                .and_then(Value::as_u64)
                .unwrap_or(u64::MAX),
            u64::from(channels),
        ),
    ];
    for (field, expected, actual) in checks {
        if expected != actual {
            return Err(mismatched(
                job_id,
                project_dir,
                STEP_PLAN_GEOMETRY,
                format!(
                    "{} decodes to {actual} for {field}, but solution.json records {expected}: the plan was not compiled for the geometry that was solved",
                    plan_path.display()
                ),
            )
            .with_detail("field", serde_json::json!(field))
            .with_detail("expected", serde_json::json!(expected))
            .with_detail("actual", serde_json::json!(actual)));
        }
    }
    Ok(())
}

/// 解析 sha256sum 清单（`<sha256>  <相对路径>`；空行忽略）。
fn parse_manifest(
    manifest_path: &Path,
    bytes: &[u8],
    project_dir: &Path,
    job_id: &str,
) -> Result<BTreeMap<String, String>, CalibrationError> {
    let text = std::str::from_utf8(bytes).map_err(|error| {
        mismatched(
            job_id,
            project_dir,
            STEP_MANIFEST,
            format!(
                "the project manifest {} is not valid UTF-8 ({error}); it cannot be reconciled, so the plan is not applied",
                manifest_path.display()
            ),
        )
    })?;
    let mut entries = BTreeMap::new();
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let Some((sha256, relative)) = line.split_once("  ") else {
            return Err(mismatched(
                job_id,
                project_dir,
                STEP_MANIFEST,
                format!(
                    "the project manifest {} line {} is not \"<sha256>  <relative path>\"",
                    manifest_path.display(),
                    index + 1
                ),
            ));
        };
        entries.insert(relative.trim().to_string(), sha256.trim().to_string());
    }
    Ok(entries)
}

/// 清单里某条路径的 sha256（缺行即结构化失败：没封存就等于没对账）。
fn sealed_sha(
    entries: &BTreeMap<String, String>,
    relative: &str,
    manifest_path: &Path,
    project_dir: &Path,
    job_id: &str,
) -> Result<String, CalibrationError> {
    entries.get(relative).cloned().ok_or_else(|| {
        mismatched(
            job_id,
            project_dir,
            STEP_MANIFEST,
            format!(
                "the project manifest {} does not list {relative}: the solve result was not sealed, so it is not applied",
                manifest_path.display()
            ),
        )
    })
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// 对账不符（409 `E_SOLVE_PLAN_MISMATCH`）：消息点名 job/工程/步骤，details 带机器可读步骤名。
fn mismatched(
    job_id: &str,
    project_dir: &Path,
    step: &str,
    message: impl Into<String>,
) -> CalibrationError {
    CalibrationError::new(
        StatusCode::CONFLICT,
        code::SOLVE_PLAN_MISMATCH,
        format!(
            "the solved plan of calibration job {job_id} was not applied: {}",
            message.into()
        ),
    )
    .with_detail("job_id", serde_json::json!(job_id))
    .with_detail(
        "project_dir",
        serde_json::json!(project_dir.display().to_string()),
    )
    .with_detail("step", serde_json::json!(step))
}

/// sha256 对不上：expected/actual 都进 details（前端/CLI 不必解析人读消息）。
fn sha_mismatch(
    job_id: &str,
    project_dir: &Path,
    step: &str,
    message: impl Into<String>,
    expected: &str,
    actual: &str,
) -> CalibrationError {
    mismatched(job_id, project_dir, step, message)
        .with_detail("expected_sha256", serde_json::json!(expected))
        .with_detail("actual_sha256", serde_json::json!(actual))
}

/// 字节数对不上：expected/actual 都进 details。
fn bytes_mismatch(
    job_id: &str,
    project_dir: &Path,
    step: &str,
    message: impl Into<String>,
    expected: u64,
    actual: u64,
) -> CalibrationError {
    mismatched(job_id, project_dir, step, message)
        .with_detail("expected_bytes", serde_json::json!(expected))
        .with_detail("actual_bytes", serde_json::json!(actual))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    use serde_json::json;

    use khaen_calibration::plan_compile::{compile_peq_design, PlanCompileOptions};
    use khaen_designer::modal_peq::{ChannelPeq, DesignMode, PeqDesign};

    use super::super::solve_backend::{SOLVE_PLAN_RELATIVE, SOLVE_SOLUTION_RELATIVE};
    use super::super::solve_job::{PLAN_SCHEMA, SOLUTION_SCHEMA};

    const BLOCK_SIZE: u32 = 128;

    /// 临时工程目录（Drop 时删除）。
    struct TempProject(PathBuf);

    impl TempProject {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let mut path = std::env::temp_dir();
            path.push(format!(
                "khaen-solve-apply-{}-{tag}-{unique}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(path.join("solution")).expect("solution dir");
            fs::create_dir_all(path.join("plan")).expect("plan dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempProject {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// ABI v3 identity 方案（单通道 L、无 PEQ）：真实可解码的 plan 字节。
    fn identity_plan(sample_rate: u32) -> (Vec<u8>, String, String) {
        let mut design = PeqDesign::new(sample_rate, DesignMode::ModalOnly).expect("peq design");
        design
            .add_channel(ChannelPeq::new("L", 0).expect("channel"))
            .expect("add identity channel");
        let compiled = compile_peq_design(
            &design,
            &PlanCompileOptions {
                sample_rate,
                block_size: BLOCK_SIZE,
                channels: 2,
                lane_gain_db: Vec::new(),
                lane_delay: Vec::new(),
            },
        )
        .expect("compile identity plan");
        assert_eq!(compiled.sha256, sha256_hex(&compiled.bytes));
        (compiled.bytes, compiled.sha256, compiled.graph_id)
    }

    fn write_plan(project: &Path, bytes: &[u8]) {
        fs::write(project.join(SOLVE_PLAN_RELATIVE), bytes).expect("write plan");
    }

    #[allow(clippy::too_many_arguments)]
    fn write_solution(
        project: &Path,
        plan_sha256: &str,
        plan_bytes: usize,
        graph_id: &str,
        sample_rate_hz: u64,
        block_size: u64,
        channels: u64,
    ) -> String {
        let solution = json!({
            "schema": SOLUTION_SCHEMA,
            "plan": {
                "path": SOLVE_PLAN_RELATIVE,
                "sha256": plan_sha256,
                "bytes": plan_bytes,
                "graph_id": graph_id,
                "schema": PLAN_SCHEMA,
                "sample_rate_hz": sample_rate_hz,
                "block_size": block_size,
                "channels": channels,
                "lanes": 1,
            },
        });
        let bytes = serde_json::to_vec_pretty(&solution).expect("solution json");
        fs::write(project.join(SOLVE_SOLUTION_RELATIVE), &bytes).expect("write solution");
        sha256_hex(&bytes)
    }

    /// 写一份只覆盖给定文件的 sha256sum 清单（返回清单自身的 sha256）。
    fn seal(project: &Path, files: &[&str]) -> String {
        let mut entries: Vec<(String, String)> = files
            .iter()
            .map(|relative| {
                let bytes = fs::read(project.join(relative)).expect("seal file");
                ((*relative).to_string(), sha256_hex(&bytes))
            })
            .collect();
        entries.sort();
        let mut text = String::new();
        for (relative, sha256) in &entries {
            text.push_str(sha256);
            text.push_str("  ");
            text.push_str(relative);
            text.push('\n');
        }
        fs::write(project.join(PROJECT_MANIFEST_FILE), text.as_bytes()).expect("write manifest");
        sha256_hex(text.as_bytes())
    }

    /// 一套对得上账的工程：真 plan 字节 + solution.json + 封存清单。
    struct Sealed {
        project: TempProject,
        plan_sha256: String,
        graph_id: String,
        plan_len: usize,
        solution_sha256: String,
        manifest_sha256: String,
    }

    fn sealed_project(tag: &str) -> Sealed {
        let project = TempProject::new(tag);
        let (plan, plan_sha256, graph_id) = identity_plan(48_000);
        write_plan(project.path(), &plan);
        let solution_sha256 = write_solution(
            project.path(),
            &plan_sha256,
            plan.len(),
            &graph_id,
            48_000,
            u64::from(BLOCK_SIZE),
            2,
        );
        let manifest_sha256 = seal(
            project.path(),
            &[SOLVE_SOLUTION_RELATIVE, SOLVE_PLAN_RELATIVE],
        );
        Sealed {
            project,
            plan_sha256,
            graph_id,
            plan_len: plan.len(),
            solution_sha256,
            manifest_sha256,
        }
    }

    fn expectation(fixture: &Sealed) -> SolvePlanExpectation {
        SolvePlanExpectation {
            plan_sha256: Some(fixture.plan_sha256.clone()),
            plan_graph_id: Some(fixture.graph_id.clone()),
            solution_sha256: Some(fixture.solution_sha256.clone()),
            manifest_sha256: Some(fixture.manifest_sha256.clone()),
        }
    }

    fn expect_mismatch(error: CalibrationError, step: &str) -> CalibrationError {
        assert_eq!(error.code(), code::SOLVE_PLAN_MISMATCH, "{error}");
        assert_eq!(error.status(), StatusCode::CONFLICT, "{error}");
        assert_eq!(error.details().get("step"), Some(&json!(step)), "{error}");
        assert!(
            error.details().contains_key("job_id"),
            "details must name the job: {error}"
        );
        error
    }

    #[test]
    fn verified_plan_matches_every_recorded_identity() {
        let fixture = sealed_project("happy");
        let verified =
            verify_solve_plan(fixture.project.path(), "job-0001", &expectation(&fixture))
                .expect("a fully sealed project plan is applicable");
        assert_eq!(verified.plan_sha256, fixture.plan_sha256);
        assert_eq!(verified.plan_graph_id, fixture.graph_id);
        assert_eq!(verified.solution_sha256, fixture.solution_sha256);
        assert_eq!(verified.manifest_sha256, fixture.manifest_sha256);
        assert_eq!(verified.plan_bytes, fixture.plan_len as u64);
        assert_eq!(
            verified.plan_path,
            fixture.project.path().join(SOLVE_PLAN_RELATIVE)
        );
        // 没有任何期望值（job 索引缺记录）也必须靠工程自身对账通过。
        verify_solve_plan(
            fixture.project.path(),
            "job-0001",
            &SolvePlanExpectation::default(),
        )
        .expect("the project is self-consistent without the job report");
    }

    #[test]
    fn one_tampered_plan_byte_is_a_structured_mismatch() {
        let fixture = sealed_project("tampered-plan");
        let path = fixture.project.path().join(SOLVE_PLAN_RELATIVE);
        let mut bytes = fs::read(&path).expect("read plan");
        let index = bytes.len() / 2;
        bytes[index] ^= 0x01;
        fs::write(&path, &bytes).expect("tamper plan");
        let tampered_sha256 = sha256_hex(&bytes);
        let error = verify_solve_plan(fixture.project.path(), "job-0001", &expectation(&fixture))
            .expect_err("a tampered plan must never be applied");
        assert_ne!(tampered_sha256, fixture.plan_sha256);
        let error = expect_mismatch(error, STEP_PLAN_SHA256);
        assert_eq!(
            error.details().get("expected_sha256"),
            Some(&json!(fixture.plan_sha256))
        );
        assert_eq!(
            error.details().get("actual_sha256"),
            Some(&json!(tampered_sha256))
        );
        // 改一个字节不改长度：字节数仍然一致，必须靠 sha256 抓到。
        assert_eq!(
            error.details().get("expected_bytes"),
            Some(&json!(fixture.plan_len as u64))
        );
        assert_eq!(
            error.details().get("actual_bytes"),
            Some(&json!(fixture.plan_len as u64))
        );
        let message = error.message();
        assert!(message.contains(&fixture.plan_sha256), "{message}");
        assert!(message.contains(&tampered_sha256), "{message}");
    }

    #[test]
    fn manifest_that_disagrees_with_solution_is_rejected() {
        let fixture = sealed_project("manifest-disagrees");
        // 只改清单里 plan 那一行（工程文件未动）：solution 与 manifest 互相矛盾。
        let manifest_path = fixture.project.path().join(PROJECT_MANIFEST_FILE);
        let text = fs::read_to_string(&manifest_path).expect("manifest");
        let wrong = "0".repeat(64);
        let rewritten: String = text
            .lines()
            .map(|line| {
                if line.ends_with(SOLVE_PLAN_RELATIVE) {
                    format!("{wrong}  {SOLVE_PLAN_RELATIVE}\n")
                } else {
                    format!("{line}\n")
                }
            })
            .collect();
        fs::write(&manifest_path, rewritten.as_bytes()).expect("rewrite manifest");
        let error = verify_solve_plan(
            fixture.project.path(),
            "job-0001",
            &SolvePlanExpectation::default(),
        )
        .expect_err("a manifest that seals a different plan must block the apply");
        let error = expect_mismatch(error, STEP_MANIFEST);
        assert_eq!(error.details().get("expected_sha256"), Some(&json!(wrong)));
        assert_eq!(
            error.details().get("actual_sha256"),
            Some(&json!(fixture.plan_sha256))
        );
    }

    #[test]
    fn project_modified_after_the_job_sealed_it_is_rejected() {
        let fixture = sealed_project("manifest-changed");
        // 清单自身被改（或工程在求解后被改）：job 记录的 manifest sha256 对不上。
        let manifest_path = fixture.project.path().join(PROJECT_MANIFEST_FILE);
        let mut text = fs::read_to_string(&manifest_path).expect("manifest");
        text.push('\n');
        fs::write(&manifest_path, text.as_bytes()).expect("rewrite manifest");
        let error = verify_solve_plan(fixture.project.path(), "job-0001", &expectation(&fixture))
            .expect_err("the project seal changed after the solve");
        let error = expect_mismatch(error, STEP_MANIFEST);
        assert_eq!(
            error.details().get("expected_sha256"),
            Some(&json!(fixture.manifest_sha256))
        );
    }

    #[test]
    fn missing_plan_file_keeps_the_existing_plan_unavailable_code() {
        let fixture = sealed_project("missing-plan");
        fs::remove_file(fixture.project.path().join(SOLVE_PLAN_RELATIVE)).expect("remove plan");
        let error = verify_solve_plan(fixture.project.path(), "job-0001", &expectation(&fixture))
            .expect_err("no plan file means nothing to apply");
        assert_eq!(error.code(), code::PLAN_UNAVAILABLE, "{error}");
        assert_eq!(error.status(), StatusCode::CONFLICT, "{error}");
        assert!(
            error.message().contains("plan.bin"),
            "the message must name the missing plan: {error}"
        );
    }

    #[test]
    fn undecodable_plan_fails_even_when_every_hash_agrees() {
        let fixture = sealed_project("undecodable");
        // 同长度垃圾字节 + 把 solution/manifest 都改成与它一致：只有"能不能解码"能抓到。
        let garbage = vec![0x5au8; fixture.plan_len];
        write_plan(fixture.project.path(), &garbage);
        let garbage_sha256 = sha256_hex(&garbage);
        write_solution(
            fixture.project.path(),
            &garbage_sha256,
            garbage.len(),
            &fixture.graph_id,
            48_000,
            u64::from(BLOCK_SIZE),
            2,
        );
        seal(
            fixture.project.path(),
            &[SOLVE_SOLUTION_RELATIVE, SOLVE_PLAN_RELATIVE],
        );
        let error = verify_solve_plan(
            fixture.project.path(),
            "job-0001",
            &SolvePlanExpectation::default(),
        )
        .expect_err("bytes that are not a plan ABI v3 file must never be applied");
        expect_mismatch(error, STEP_PLAN_DECODE);
    }

    #[test]
    fn graph_id_that_disagrees_with_the_plan_is_rejected() {
        let fixture = sealed_project("graph-id");
        // 全流程自洽（solution/manifest/磁盘 sha 都一致），只有 graph_id 被改过。
        let wrong_graph = "deadbeefdeadbeef";
        write_solution(
            fixture.project.path(),
            &fixture.plan_sha256,
            fixture.plan_len,
            wrong_graph,
            48_000,
            u64::from(BLOCK_SIZE),
            2,
        );
        seal(
            fixture.project.path(),
            &[SOLVE_SOLUTION_RELATIVE, SOLVE_PLAN_RELATIVE],
        );
        let error = verify_solve_plan(
            fixture.project.path(),
            "job-0001",
            &SolvePlanExpectation::default(),
        )
        .expect_err("the decoded graph_id must match the solved identity");
        let error = expect_mismatch(error, STEP_GRAPH_ID);
        assert_eq!(
            error.details().get("expected_graph_id"),
            Some(&json!(wrong_graph))
        );
        assert_eq!(
            error.details().get("actual_graph_id"),
            Some(&json!(fixture.graph_id))
        );
    }

    #[test]
    fn job_record_that_disagrees_with_the_project_is_rejected() {
        let fixture = sealed_project("job-record");
        let wrong = "1".repeat(64);
        let mut expected = expectation(&fixture);
        expected.plan_sha256 = Some(wrong.clone());
        let error = verify_solve_plan(fixture.project.path(), "job-0001", &expected)
            .expect_err("the job report must agree with the project bytes");
        let error = expect_mismatch(error, STEP_JOB_RECORD);
        assert_eq!(error.details().get("expected_sha256"), Some(&json!(wrong)));
        assert_eq!(
            error.details().get("actual_sha256"),
            Some(&json!(fixture.plan_sha256))
        );
    }

    #[test]
    fn solution_without_a_plan_identity_is_rejected() {
        let fixture = sealed_project("no-identity");
        let solution =
            json!({ "schema": SOLUTION_SCHEMA, "plan": { "path": SOLVE_PLAN_RELATIVE } });
        fs::write(
            fixture.project.path().join(SOLVE_SOLUTION_RELATIVE),
            serde_json::to_vec_pretty(&solution).expect("json"),
        )
        .expect("write solution");
        seal(
            fixture.project.path(),
            &[SOLVE_SOLUTION_RELATIVE, SOLVE_PLAN_RELATIVE],
        );
        let error = verify_solve_plan(
            fixture.project.path(),
            "job-0001",
            &SolvePlanExpectation::default(),
        )
        .expect_err("a solution that does not record a plan identity cannot be reconciled");
        expect_mismatch(error, STEP_SOLUTION);
    }

    #[test]
    fn geometry_that_disagrees_with_the_solution_is_rejected() {
        let fixture = sealed_project("geometry");
        write_solution(
            fixture.project.path(),
            &fixture.plan_sha256,
            fixture.plan_len,
            &fixture.graph_id,
            48_000,
            u64::from(BLOCK_SIZE),
            3,
        );
        seal(
            fixture.project.path(),
            &[SOLVE_SOLUTION_RELATIVE, SOLVE_PLAN_RELATIVE],
        );
        let error = verify_solve_plan(
            fixture.project.path(),
            "job-0001",
            &SolvePlanExpectation::default(),
        )
        .expect_err("the decoded geometry must match what was solved");
        let error = expect_mismatch(error, STEP_PLAN_GEOMETRY);
        assert_eq!(error.details().get("field"), Some(&json!("channels")));
    }
}
