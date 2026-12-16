//! 求解 job 的 stage backend（T28）：把 solve_job 的确定性流水线接进 JobManager。
//!
//! # 为什么（背景）
//!
//! 校准四步的分工（D-037/D-038/D-034）：测量（measure_job）只录数据、分析只出 IR 与质量门，
//! 第 3 步"求解"吃"工程里的测量 + 按组目标曲线"产出"求解结果 + 编译好的方案"。
//! `crate::calibration::solve_job` 已实现完整流水线（validate -> quality_check -> solve_g ->
//! compile -> bundle），但它此前只能由测试显式调用：`khaen_calibration::job::JobKind` 是闭枚举，
//! 没有可以启动它的 job 类型。本模块把它接进 JobManager：
//! `POST /api/calibration/jobs {"kind":"calibration_solve"}` 会真的排队、执行、可轮询、可下载产物。
//!
//! # 计划：validate -> solve_g -> bundle（**不测量**）
//!
//! - `validate`：输入形状/工程 id/块长/通道（`resolve_solve_request`）+ 工程目录与测量索引存在性
//!   + 声明组在当前布局里可派生（`groups_from_state_dir`，与 `/api/calibration/groups` 同一判据）；
//! - `solve_g`：一次确定性的求解通过（`solve_project`）——重跑质量门、按组取用户曲线、PEQ 拟合、
//!   plan 编译、准入预算；产物落**工程目录**（`solution/solution.json` + `plan/plan.bin`，
//!   由工程根 `manifest.sha256` 封存）。求解器自己的细粒度步骤（quality_check/solve_g/compile）
//!   与稳定码原样进入 job error 的 message（不改码、不吞）；
//! - `bundle`：**只从磁盘复核**（solution/plan 的 sha256 与工程 manifest 逐行相符、plan 可解码为
//!   ABI v3 且 graph_id/采样率/块长与 solution 一致）并把 job 侧证据 `report.json` 写进 job 目录。
//!
//! 计划里没有任何 `needs_calibration_device` 的 stage，也没有测量 stage：测量/分析产物是前两步
//! 已经落盘的字节。取消在 stage 边界生效（`solve_project` 是一次不可中断的离线数学通过，
//! 不出声、不碰设备，没有需要尽快停下的物理动作）。
//!
//! # 产物与"哪份是真的"
//!
//! | 产物 | 位置 | 谁写 | REST 下载名 |
//! |---|---|---|---|
//! | `solution/solution.json` | **工程目录** | solve_g（求解器） | `solution.json` |
//! | `plan/plan.bin` | **工程目录** | solve_g（plan_compile） | `plan.bin` |
//! | `manifest.sha256` | **工程目录** | solve_g（封存）/ measure job（测量行） | —（不是 job 产物） |
//! | `report.json` | **job 目录** `jobs/job-NNNN/report.json` | bundle | `report.json` |
//! | `artifacts.manifest.json` | job 目录 | JobManager（终态） | `artifacts.manifest.json` |
//!
//! `solution.json`/`plan.bin` **不复制进 job 目录**：新链路里 apply 侧读的是工程目录那一份
//! （solve_job 的路径契约），复制会产生"两份同名字节、哪份是真的"的第二真相。REST 的下载是
//! **只读视图**：daemon 直接读工程目录文件并重算 sha256，与登记值/工程 manifest 对账（不符即
//! `artifact_sha_mismatch`/`E_SOLVE_*` 结构化失败，绝不把改过的字节当产物发出去）。
//!
//! # 诚实边界
//!
//! - 不测量、不开设备、不出声、**不 apply**（应用仍是用户显式两阶段控制面操作，且本 kind 的
//!   apply 尚未接线——`POST .../apply` 会如实拒绝并指出 plan 在哪）；
//! - 判定恒 `PREDICTED_ONLY`（拟合残差 + 准入预算），没有 remeasure/holdout，**不是测量 PASS**；
//! - 幂等：solution.json 里没有墙钟时间戳，同输入重复求解得到逐字节相同的 solution/plan；
//! - 失败码来自求解器（`E_SOLVE_*`、`E_TARGET_CURVE_INVALID`），本模块只补"哪一步"与路径，
//!   不改码、不降级、不伪造产物。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use khaen_calibration::job::{
    sha256_hex, ArtifactKind, CalibrationJobBackend, JobStage, StageCtx, StageFailure,
};
use khaen_core::plan::Plan;

use super::measure_job::{PROJECT_MEASUREMENT_DIR, PROJECT_MEASUREMENT_INDEX};
use super::service::JOB_KIND_CALIBRATION_SOLVE;
use super::solve_job::{
    resolve_solve_request, resolve_stimulus, runtime_plan_channels, settle_plan_channels,
    solve_project_with_stimulus, SolveJobInputs, SolveRequest, E_SOLVE_GROUP_UNKNOWN,
    E_SOLVE_INPUT, E_SOLVE_IO, E_SOLVE_MANIFEST, E_SOLVE_MEASUREMENT, E_SOLVE_PLAN,
    E_SOLVE_PROJECT, PLAN_FILE, SOLUTION_FILE, SOLUTION_SCHEMA,
};
use super::targets::{groups_from_state_dir, GroupsDerivation};

/// job 目录里的求解报告（job 侧证据；登记进 job ledger 与 artifacts.manifest.json）。
pub const SOLVE_REPORT_ARTIFACT: &str = "report.json";
/// 求解报告 schema。
pub const SOLVE_REPORT_SCHEMA: &str = "khaen-calibration-solve-report/v1";
/// 工程目录内 solution 的相对路径（与 solve_job 的目录常量同源，不另起第二个约定）。
pub const SOLVE_SOLUTION_RELATIVE: &str = "solution/solution.json";
/// 工程目录内 plan 的相对路径。
pub const SOLVE_PLAN_RELATIVE: &str = "plan/plan.bin";
/// REST 下载名：solution.json（store 白名单同名）。
pub const SOLVE_SOLUTION_ARTIFACT_NAME: &str = SOLUTION_FILE;
/// REST 下载名：plan.bin（store 白名单同名）。
pub const SOLVE_PLAN_ARTIFACT_NAME: &str = PLAN_FILE;
/// 工程根清单文件名（sha256sum 格式；measure job 与 solve job 共用）。
pub const PROJECT_MANIFEST_FILE: &str = super::measure_job::PROJECT_MANIFEST_FILE;

/// 求解 job 的运行配置（工程根 + 默认工程 + 状态目录）。
///
/// 为什么带 state_dir：组由当前布局派生，而布局的运行时真相是状态目录下的
/// `audio-profile.json`/`model.json`；job backend 由 main 用状态目录构造，拿不到 `DaemonState`。
#[derive(Clone, Debug)]
pub struct SolveJobConfig {
    /// 工程根（daemon 状态目录下的 `projects/`）。
    pub projects_root: PathBuf,
    /// 默认工程 id（`KHAEN_CAL_MEASURE_PROJECT`，与 measure job 同一解析）。
    pub default_project: String,
    /// daemon 状态目录（组派生读 audio-profile.json / model.json）。
    pub state_dir: PathBuf,
}

/// 求解 job 的 backend：一次 job 一个实例（持有配置与输入）。
pub struct SolveJobBackend {
    config: SolveJobConfig,
    inputs: SolveJobInputs,
}

impl SolveJobBackend {
    /// 构造。
    pub fn new(config: SolveJobConfig, inputs: SolveJobInputs) -> Self {
        Self { config, inputs }
    }

    /// 解析输入成强类型请求（输入非法给求解器自己的稳定码 E_SOLVE_INPUT）。
    fn request(&self) -> Result<SolveRequest, StageFailure> {
        let request = resolve_solve_request(&self.inputs, &self.config.default_project)
            .map_err(|error| StageFailure::failed(error.code(), error.message().to_string()))?;
        // 方案宽度必须等于运行期引擎通道数（见 solve_job::settle_plan_channels 的注释）：
        // job 创建期与执行期各落定一次，执行期这次才是真正写进 plan 的宽度。
        settle_plan_channels(request, runtime_plan_channels(&self.config.state_dir))
            .map_err(|error| StageFailure::failed(error.code(), error.message().to_string()))
    }

    fn project_dir(&self, request: &SolveRequest) -> PathBuf {
        self.config.projects_root.join(&request.project)
    }

    /// 当前布局派生出的组（与 REST /api/calibration/groups 同一判据）。
    fn derivation(&self) -> GroupsDerivation {
        groups_from_state_dir(&self.config.state_dir)
    }

    // -----------------------------------------------------------------
    // validate
    // -----------------------------------------------------------------

    fn validate(&mut self, ctx: &mut StageCtx<'_>) -> Result<(), StageFailure> {
        ctx.cancel_token().check()?;
        let request = self.request()?;
        let project_dir = self.project_dir(&request);
        if !project_dir.is_dir() {
            return Err(StageFailure::failed(
                E_SOLVE_PROJECT,
                format!(
                    "the project directory {} does not exist: run the measure-only job (kind single_point_measure) for project {:?} first; the solve job never captures audio itself",
                    project_dir.display(),
                    request.project
                ),
            ));
        }
        let measurement_index = project_dir
            .join(PROJECT_MEASUREMENT_DIR)
            .join(PROJECT_MEASUREMENT_INDEX);
        if !measurement_index.is_file() {
            return Err(StageFailure::failed(
                E_SOLVE_MEASUREMENT,
                format!(
                    "the project has no measurement index at {}: run the measure-only job first, then create the per-group target curves",
                    measurement_index.display()
                ),
            ));
        }
        // 布局 -> 组：声明了但布局里没有的组直接失败（不静默忽略用户的选择）。
        let derivation = self.derivation();
        if derivation.layout.is_none() || derivation.groups.is_empty() {
            let reasons: Vec<String> = derivation.reasons.values().cloned().collect();
            return Err(StageFailure::failed(
                E_SOLVE_GROUP_UNKNOWN,
                format!(
                    "the speaker layout is unavailable, so no group can be resolved (save an audio profile or write a channel model first): {}",
                    reasons.join("; ")
                ),
            ));
        }
        let mut available: Vec<&str> = derivation.groups.iter().map(|view| view.id).collect();
        available.sort_unstable();
        for group in request.group_curves.keys() {
            if derivation.group(group).is_none() {
                return Err(StageFailure::failed(
                    E_SOLVE_GROUP_UNKNOWN,
                    format!(
                        "group {group:?} is declared in inputs.group_curves but the current layout only derives {available:?}"
                    ),
                ));
            }
        }
        ctx.report_progress(1.0);
        Ok(())
    }

    // -----------------------------------------------------------------
    // solve_g：一次确定性的求解通过（质量门 + 拟合 + 编译 + 准入）
    // -----------------------------------------------------------------

    fn solve(&mut self, ctx: &mut StageCtx<'_>) -> Result<(), StageFailure> {
        ctx.cancel_token().check()?;
        let request = self.request()?;
        let derivation = self.derivation();
        let project_dir = self.project_dir(&request);
        ctx.report_progress(0.1);
        // 失败码原样透传：求解器自己的 E_SOLVE_*/E_TARGET_CURVE_INVALID，加上它报告的细粒度
        // 步骤（quality_check/solve_g/compile/bundle）——本模块不改码、不把细步骤抹成笼统失败。
        // T368：请求里没给的 stimulus 字段从测量回执推导（pre_seconds = 回执 sweep.pre_seconds +
        // devices.settle_ms/1000；显式声明优先）。推导结果与逐字段来源一起写进 solution.json 的
        // inputs.stimulus / stimulus_source / notes，所以这里必须把解析结果一起交给求解。
        let stimulus = resolve_stimulus(self.inputs.stimulus.as_ref(), &project_dir);
        solve_project_with_stimulus(&project_dir, &request, &derivation, &stimulus).map_err(
            |error| {
                StageFailure::failed(
                    error.code(),
                    format!(
                        "{} step {}: {}",
                        JOB_KIND_CALIBRATION_SOLVE,
                        error.stage(),
                        error.message()
                    ),
                )
            },
        )?;
        ctx.report_progress(1.0);
        Ok(())
    }

    // -----------------------------------------------------------------
    // bundle：只从磁盘复核 + 写 job 侧报告
    // -----------------------------------------------------------------

    fn bundle(&mut self, ctx: &mut StageCtx<'_>) -> Result<(), StageFailure> {
        ctx.cancel_token().check()?;
        let request = self.request()?;
        let project_dir = self.project_dir(&request);
        let solution_path = project_dir.join(SOLVE_SOLUTION_RELATIVE);
        let solution_bytes = fs::read(&solution_path).map_err(|error| {
            StageFailure::failed(
                E_SOLVE_IO,
                format!(
                    "cannot read the solve result {} while bundling: {error}",
                    solution_path.display()
                ),
            )
        })?;
        let solution: Value = serde_json::from_slice(&solution_bytes).map_err(|error| {
            StageFailure::failed(
                E_SOLVE_IO,
                format!(
                    "the solve result {} is not valid JSON: {error}",
                    solution_path.display()
                ),
            )
        })?;
        if solution["schema"].as_str() != Some(SOLUTION_SCHEMA) {
            return Err(StageFailure::failed(
                E_SOLVE_IO,
                format!(
                    "the solve result {} declares schema {:?}, expected {SOLUTION_SCHEMA}",
                    solution_path.display(),
                    solution["schema"]
                ),
            ));
        }
        ctx.report_progress(0.3);
        ctx.cancel_token().check()?;
        let plan_path = project_dir.join(SOLVE_PLAN_RELATIVE);
        let plan_bytes = fs::read(&plan_path).map_err(|error| {
            StageFailure::failed(
                E_SOLVE_PLAN,
                format!(
                    "cannot read the compiled plan {} while bundling: {error}",
                    plan_path.display()
                ),
            )
        })?;
        let plan_sha256 = sha256_hex(&plan_bytes);
        let recorded = &solution["plan"];
        let recorded_sha256 = recorded["sha256"].as_str().unwrap_or_default();
        if !plan_sha256.eq_ignore_ascii_case(recorded_sha256) {
            return Err(StageFailure::failed(
                E_SOLVE_PLAN,
                format!(
                    "the compiled plan {} hashes to {plan_sha256}, but solution.json records {recorded_sha256}: the plan was replaced after the solve, so it is not bundled",
                    plan_path.display()
                ),
            ));
        }
        if recorded["bytes"].as_u64() != Some(plan_bytes.len() as u64) {
            return Err(StageFailure::failed(
                E_SOLVE_PLAN,
                format!(
                    "the compiled plan {} is {} bytes, but solution.json records {:?}",
                    plan_path.display(),
                    plan_bytes.len(),
                    recorded["bytes"]
                ),
            ));
        }
        // plan 必须真的能解回 ABI v3，且身份/几何与 solution 记录一致（不靠"看起来像"）。
        let plan = Plan::decode(&plan_bytes).map_err(|error| {
            StageFailure::failed(
                E_SOLVE_PLAN,
                format!(
                    "the compiled plan {} does not decode as a khaen plan (ABI v3/v4) file: {error}",
                    plan_path.display()
                ),
            )
        })?;
        let graph_id = plan.graph_id_hex();
        if recorded["graph_id"].as_str() != Some(graph_id.as_str()) {
            return Err(StageFailure::failed(
                E_SOLVE_PLAN,
                format!(
                    "the compiled plan {} decodes to graph_id {graph_id}, but solution.json records {:?}",
                    plan_path.display(),
                    recorded["graph_id"]
                ),
            ));
        }
        if recorded["sample_rate_hz"].as_u64() != Some(u64::from(plan.sample_rate))
            || recorded["block_size"].as_u64() != Some(u64::from(plan.block_size))
        {
            return Err(StageFailure::failed(
                E_SOLVE_PLAN,
                format!(
                    "the compiled plan decodes to {} Hz / {} frames, but solution.json records {:?} Hz / {:?} frames",
                    plan.sample_rate,
                    plan.block_size,
                    recorded["sample_rate_hz"],
                    recorded["block_size"]
                ),
            ));
        }
        let plan_channels = plan
            .routing
            .as_ref()
            .map(|routing| routing.dac_channels)
            .unwrap_or(0);
        if recorded["channels"].as_u64() != Some(u64::from(plan_channels)) {
            return Err(StageFailure::failed(
                E_SOLVE_PLAN,
                format!(
                    "the compiled plan routes {plan_channels} DAC channels, but solution.json records {:?}",
                    recorded["channels"]
                ),
            ));
        }
        ctx.report_progress(0.6);
        // 工程根 manifest.sha256：逐行复算（measure 行 + solve 行），returned map 用于对账。
        let manifest_path = project_dir.join(PROJECT_MANIFEST_FILE);
        let (manifest, manifest_sha256) = verify_project_manifest(&project_dir, &manifest_path)?;
        let solution_sha256 = sha256_hex(&solution_bytes);
        for (relative, sha256) in [
            (SOLVE_SOLUTION_RELATIVE, solution_sha256.as_str()),
            (SOLVE_PLAN_RELATIVE, plan_sha256.as_str()),
        ] {
            match manifest.get(relative) {
                Some(recorded) if recorded.eq_ignore_ascii_case(sha256) => {}
                Some(recorded) => {
                    return Err(StageFailure::failed(
                        E_SOLVE_PLAN,
                        format!(
                            "the project manifest lists {relative} as {recorded}, but the file hashes to {sha256}: the project was modified after it was sealed"
                        ),
                    ))
                }
                None => {
                    return Err(StageFailure::failed(
                        E_SOLVE_PLAN,
                        format!(
                            "the project manifest {} does not list {relative}: the solve result was never sealed",
                            manifest_path.display()
                        ),
                    ))
                }
            }
        }
        ctx.report_progress(0.8);
        let channels: Vec<u64> = solution["channels"]
            .as_array()
            .map(|channels| {
                channels
                    .iter()
                    .filter_map(|channel| channel["dac"].as_u64())
                    .collect()
            })
            .unwrap_or_default();
        let report = json!({
            "schema": SOLVE_REPORT_SCHEMA,
            "job_id": ctx.job_id().to_string(),
            "kind": JOB_KIND_CALIBRATION_SOLVE,
            "generated_unix": unix_now(),
            "project": request.project,
            "project_dir": project_dir.display().to_string(),
            "solution": {
                "artifact": SOLVE_SOLUTION_RELATIVE,
                "path": solution_path.display().to_string(),
                "sha256": solution_sha256,
                "bytes": solution_bytes.len(),
            },
            "plan": {
                "artifact": SOLVE_PLAN_RELATIVE,
                "path": plan_path.display().to_string(),
                "sha256": plan_sha256,
                "bytes": plan_bytes.len(),
                "graph_id": graph_id,
                "schema": recorded["schema"],
                "sample_rate_hz": plan.sample_rate,
                "block_size": plan.block_size,
                "channels": plan_channels,
                "lanes": recorded["lanes"],
            },
            "manifest": {
                "path": manifest_path.display().to_string(),
                "relative": PROJECT_MANIFEST_FILE,
                "sha256": manifest_sha256,
                "lines": manifest.len(),
            },
            "measurement": {
                "index": solution["measurement"]["index"],
                "index_sha256": solution["measurement"]["index_sha256"],
            },
            "analysis": {
                "report": solution["analysis"]["report"],
                "report_sha256": solution["analysis"]["report_sha256"],
                "pass": solution["analysis"]["pass"],
            },
            "targets": solution["targets"],
            "admission": solution["admission"],
            "fit": solution["fit"],
            "verdict": solution["verdict"],
            "channels": channels,
            "inputs": solution["inputs"],
            "stimulus_source": solution["stimulus_source"],
            "applied": false,
            "artifacts": {
                "downloadable": [SOLVE_SOLUTION_ARTIFACT_NAME, SOLVE_PLAN_ARTIFACT_NAME, SOLVE_REPORT_ARTIFACT],
                "solution": SOLVE_SOLUTION_ARTIFACT_NAME,
                "plan": SOLVE_PLAN_ARTIFACT_NAME,
            },
            "notes": [
                "solution/solution.json and plan/plan.bin are the only copies: they live in the project directory and the job's own artifacts directory does not get a second copy (one plan, one path). The REST download is a read-only view over the project file, re-hashed on every request",
                "the plan bytes were re-decoded as a khaen plan (ABI v3, or v4 with post_fir) and their graph_id/sample_rate/block_size were compared with solution.json before this report was written",
                "every sha256 in this report was recomputed by the daemon from the bytes on disk and checked against the project manifest (sha256sum format) before the report was written",
                "verdict is PREDICTED_ONLY (fit residual + admission budget): no remeasure/holdout was run, so this is not a measured PASS; the job never applies the plan (applying is a separate explicit two-phase control-plane operation that is not wired for this kind yet)",
            ],
        });
        let report_bytes = serde_json::to_vec_pretty(&report).map_err(|error| {
            StageFailure::failed(
                E_SOLVE_IO,
                format!("cannot serialize the solve report: {error}"),
            )
        })?;
        ctx.write_artifact(
            ArtifactKind::Other("solve_report".to_string()),
            SOLVE_REPORT_ARTIFACT,
            &report_bytes,
            SOLVE_REPORT_SCHEMA,
        )?;
        ctx.report_progress(1.0);
        Ok(())
    }
}

impl CalibrationJobBackend for SolveJobBackend {
    fn run_stage(&mut self, stage: JobStage, ctx: &mut StageCtx<'_>) -> Result<(), StageFailure> {
        match stage {
            JobStage::Validate => self.validate(ctx),
            JobStage::SolveG => self.solve(ctx),
            JobStage::Bundle => self.bundle(ctx),
            other => Err(StageFailure::failed(
                E_SOLVE_INPUT,
                format!(
                    "stage {} is not part of the calibration_solve plan (validate -> solve_g -> bundle): this job never measures, compiles nothing of its own and applies nothing",
                    other.as_str()
                ),
            )),
        }
    }
}

/// 逐行复核工程根 `manifest.sha256`，返回 (相对路径 -> sha256, 清单自身的 sha256)
/// （不覆盖任何文件、不静默修）。
fn verify_project_manifest(
    project_dir: &Path,
    manifest_path: &Path,
) -> Result<(BTreeMap<String, String>, String), StageFailure> {
    let bytes = fs::read(manifest_path).map_err(|error| {
        StageFailure::failed(
            E_SOLVE_MANIFEST,
            format!(
                "cannot read the project manifest {}: {error}",
                manifest_path.display()
            ),
        )
    })?;
    let manifest_sha256 = sha256_hex(&bytes);
    let text = String::from_utf8(bytes).map_err(|error| {
        StageFailure::failed(
            E_SOLVE_MANIFEST,
            format!(
                "the project manifest {} is not valid UTF-8: {error}",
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
            return Err(StageFailure::failed(
                E_SOLVE_MANIFEST,
                format!(
                    "the project manifest {} line {} is not \"<sha256>  <relative path>\"",
                    manifest_path.display(),
                    index + 1
                ),
            ));
        };
        let relative = relative.trim();
        let path = safe_join(project_dir, relative)?;
        let file = fs::read(&path).map_err(|error| {
            StageFailure::failed(
                E_SOLVE_MANIFEST,
                format!("the project manifest lists {relative} but it cannot be read: {error}"),
            )
        })?;
        let actual = sha256_hex(&file);
        if !actual.eq_ignore_ascii_case(sha256.trim()) {
            return Err(StageFailure::failed(
                E_SOLVE_MANIFEST,
                format!(
                    "the project manifest lists {relative} with sha256 {}, but the file hashes to {actual}: the project was modified after it was sealed",
                    sha256.trim()
                ),
            ));
        }
        entries.insert(relative.to_string(), actual);
    }
    Ok((entries, manifest_sha256))
}

/// 安全拼接：只允许普通相对路径组件（无 `..`/绝对路径/盘符）。
fn safe_join(root: &Path, relative: &str) -> Result<PathBuf, StageFailure> {
    let candidate = Path::new(relative);
    if candidate.is_absolute() {
        return Err(StageFailure::failed(
            E_SOLVE_MANIFEST,
            format!("manifest path {relative:?} must be relative to the project directory"),
        ));
    }
    let mut joined = root.to_path_buf();
    for component in candidate.components() {
        match component {
            Component::Normal(part) => joined.push(part),
            Component::CurDir => {}
            _ => {
                return Err(StageFailure::failed(
                    E_SOLVE_MANIFEST,
                    format!("manifest path {relative:?} contains a non-normal component"),
                ))
            }
        }
    }
    Ok(joined)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}
