//! 求解 job 的 stage backend（M1-04 / M1-05）：冻结输入快照 -> 真实求解 -> 不可变 bundle。
//!
//! 计划仍是 validate -> solve_g -> bundle；本模块不再从工程目录直接求解/读当前文件：
//! - validate：等待受理线程把冻结输入绑定到 solves/<job_id>/inputs/，对账快照与布局/组；
//! - solve_g：调用 solve_job::solve_frozen_job（只读冻结字节，私有 work 目录跑真实
//!   analysis -> quality gate -> PEQ -> compile -> admission，成功后发布 solves/<job_id>/）；
//! - bundle：只从该 job 的 bundle manifest 逐项对账、解码 raw plan 校验身份，
//!   并把 job 侧证据 report.json 写进 job artifacts（不是求解产物来源）。

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use khaen_calibration::job::{
    sha256_hex, ArtifactKind, CalibrationJobBackend, JobStage, StageCtx, StageFailure,
};
use khaen_core::plan::Plan;

use super::measure_job::{PROJECT_MEASUREMENT_DIR, PROJECT_MEASUREMENT_INDEX};
use super::service::JOB_KIND_CALIBRATION_SOLVE;
use super::solution_bundle;
use super::solve_job::{
    solve_frozen_job, FrozenSolveOutcome, SolveJobInputs, E_SOLVE_GROUP_UNKNOWN, E_SOLVE_INPUT,
    E_SOLVE_IO, E_SOLVE_MEASUREMENT, E_SOLVE_PLAN, E_SOLVE_PROJECT, SOLUTION_SCHEMA,
};

/// job 目录里的求解报告（job 侧证据；登记进 job artifacts 与 artifacts.manifest.json）。
pub const SOLVE_REPORT_ARTIFACT: &str = "report.json";
/// 求解报告 schema。
pub const SOLVE_REPORT_SCHEMA: &str = "khaen-calibration-solve-report/v1";
/// bundle 内 solution 的相对路径（与 solve_job 的目录常量同源）。
pub const SOLVE_SOLUTION_RELATIVE: &str = "solution/solution.json";
/// bundle 内 raw plan 的相对路径。
pub const SOLVE_PLAN_RELATIVE: &str = "plan/plan.bin";
/// REST 下载名：solution.json。
pub const SOLVE_SOLUTION_ARTIFACT_NAME: &str = "solution.json";
/// REST 下载名：plan.bin（raw plan）。
pub const SOLVE_PLAN_ARTIFACT_NAME: &str = "plan.bin";
/// 旧常量名保留（值 = bundle manifest 文件名，兼容外部引用）。
pub const PROJECT_MANIFEST_FILE: &str = super::measure_job::PROJECT_MANIFEST_FILE;

/// 求解 job 的运行配置（工程根 + 默认工程 + 状态目录）。状态目录只用于解析默认工程与
/// 受理期冻结（prepare_solve_inputs）；求解阶段不再读 live state。
#[derive(Clone, Debug)]
pub struct SolveJobConfig {
    pub projects_root: PathBuf,
    pub default_project: String,
    pub state_dir: PathBuf,
}

/// 求解 job 的 backend：一次 job 一个实例；solve 阶段的结果交给 bundle 阶段复核。
pub struct SolveJobBackend {
    config: SolveJobConfig,
    inputs: SolveJobInputs,
    frozen: Option<FrozenSolveOutcome>,
}

impl SolveJobBackend {
    pub fn new(config: SolveJobConfig, inputs: SolveJobInputs) -> Self {
        Self {
            config,
            inputs,
            frozen: None,
        }
    }

    fn project_id(&self) -> &str {
        self.inputs
            .project
            .as_deref()
            .unwrap_or(&self.config.default_project)
    }

    fn project_dir(&self) -> PathBuf {
        self.config.projects_root.join(self.project_id())
    }

    fn wait_for_binding(&self, job_id: &str) -> Result<(), StageFailure> {
        let project_dir = self.project_dir();
        let started = Instant::now();
        loop {
            if let Some(reason) = solution_bundle::binding_abort_reason(&project_dir, job_id) {
                return Err(StageFailure::failed(
                    E_SOLVE_IO,
                    format!(
                        "frozen solve inputs for {job_id} failed to bind: {}",
                        reason.trim()
                    ),
                ));
            }
            if solution_bundle::binding_ready(&project_dir, job_id) {
                return Ok(());
            }
            if started.elapsed() > Duration::from_secs(60) {
                return Err(StageFailure::failed(
                    E_SOLVE_IO,
                    format!("solve job {job_id} has no frozen inputs at acceptance (timed out waiting for solves/{job_id}/inputs/snapshot.json)"),
                ));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn validate(&mut self, ctx: &mut StageCtx<'_>) -> Result<(), StageFailure> {
        ctx.cancel_token().check()?;
        let job_id = ctx.job_id().to_string();
        self.wait_for_binding(&job_id)?;
        let project_dir = self.project_dir();
        let (document, _snapshot_sha256) =
            solution_bundle::verify_bound_snapshot(&project_dir, &job_id).map_err(|error| {
                StageFailure::failed(
                    E_SOLVE_IO,
                    format!(
                        "frozen solve inputs of {job_id} failed verification: {}",
                        error.message
                    ),
                )
            })?;
        if !document.request["source"]["project_present"]
            .as_bool()
            .unwrap_or(false)
        {
            return Err(StageFailure::failed(
                E_SOLVE_PROJECT,
                format!(
                    "the project directory {} did not exist when solve job {job_id} was accepted (frozen snapshot records project_present=false): run the measure-only job first",
                    project_dir.display()
                ),
            ));
        }
        let has_measurement_index = document.measurement.files.iter().any(|file| {
            file.path == format!("{PROJECT_MEASUREMENT_DIR}/{PROJECT_MEASUREMENT_INDEX}")
        });
        if !has_measurement_index {
            return Err(StageFailure::failed(
                E_SOLVE_MEASUREMENT,
                format!(
                    "the frozen inputs of solve job {job_id} have no measurement index: run the measure-only job first, then create the per-group target curves"
                ),
            ));
        }
        let layout = document.layout["layout"].as_str();
        let groups: Vec<&str> = document.layout["groups"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|group| group["id"].as_str())
            .collect();
        if layout.is_none() || groups.is_empty() {
            let reasons: Vec<String> = document.layout["reasons"]
                .as_object()
                .map(|reasons| {
                    reasons
                        .values()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            return Err(StageFailure::failed(
                E_SOLVE_GROUP_UNKNOWN,
                format!(
                    "the speaker layout frozen at acceptance is unavailable, so no group can be resolved (save an audio profile or write a channel model first): {}",
                    reasons.join("; ")
                ),
            ));
        }
        let mut available: Vec<&str> = groups.clone();
        available.sort_unstable();
        if let Some(declared) = document.request["group_curves"].as_object() {
            for group in declared.keys() {
                if !groups.iter().any(|candidate| candidate == group) {
                    return Err(StageFailure::failed(
                        E_SOLVE_GROUP_UNKNOWN,
                        format!(
                            "group {group:?} is declared in inputs.group_curves but the frozen layout only derives {available:?}"
                        ),
                    ));
                }
            }
        }
        ctx.report_progress(1.0);
        Ok(())
    }

    fn solve(&mut self, ctx: &mut StageCtx<'_>) -> Result<(), StageFailure> {
        ctx.cancel_token().check()?;
        ctx.report_progress(0.1);
        let job_id = ctx.job_id().to_string();
        let project_dir = self.project_dir();
        let frozen = solve_frozen_job(&project_dir, &job_id).map_err(|error| {
            StageFailure::failed(
                error.code(),
                format!(
                    "{} step {}: {}",
                    JOB_KIND_CALIBRATION_SOLVE,
                    error.stage(),
                    error.message()
                ),
            )
        })?;
        self.frozen = Some(frozen);
        ctx.report_progress(0.9);
        Ok(())
    }

    fn bundle(&mut self, ctx: &mut StageCtx<'_>) -> Result<(), StageFailure> {
        ctx.cancel_token().check()?;
        let job_id = ctx.job_id().to_string();
        let project_dir = self.project_dir();
        let Some(frozen) = self.frozen.as_ref() else {
            return Err(StageFailure::failed(
                E_SOLVE_IO,
                format!("solve stage did not complete for {job_id}: nothing to bundle"),
            ));
        };
        let (manifest, _manifest_bytes) =
            solution_bundle::read_bundle_manifest(&project_dir, &job_id).map_err(|error| {
                StageFailure::failed(
                    E_SOLVE_IO,
                    format!(
                        "solve bundle of {job_id} failed manifest verification: {}",
                        error.message
                    ),
                )
            })?;
        if manifest.job_id != job_id {
            return Err(StageFailure::failed(
                E_SOLVE_IO,
                format!(
                    "solve bundle manifest belongs to job {:?}, not {job_id}",
                    manifest.job_id
                ),
            ));
        }
        let solution_bytes =
            solution_bundle::read_bundle_artifact(&project_dir, &job_id, "solution.json").map_err(
                |error| {
                    StageFailure::failed(
                        E_SOLVE_IO,
                        format!(
                            "cannot read verified solution.json of {job_id}: {}",
                            error.message
                        ),
                    )
                },
            )?;
        let solution: Value = serde_json::from_slice(&solution_bytes).map_err(|error| {
            StageFailure::failed(
                E_SOLVE_IO,
                format!("solve bundle solution.json of {job_id} is not valid JSON: {error}"),
            )
        })?;
        if solution["schema"].as_str() != Some(SOLUTION_SCHEMA) {
            return Err(StageFailure::failed(
                E_SOLVE_IO,
                format!(
                    "solve bundle solution.json of {job_id} declares schema {:?}, expected {SOLUTION_SCHEMA}",
                    solution["schema"]
                ),
            ));
        }
        if solution["job_id"].as_str() != Some(job_id.as_str()) {
            return Err(StageFailure::failed(
                E_SOLVE_IO,
                format!(
                    "solve bundle solution.json of {job_id} declares job_id {:?}: identity mismatch",
                    solution["job_id"]
                ),
            ));
        }
        if solution["snapshot_sha256"].as_str() != Some(manifest.snapshot_sha256.as_str())
            || frozen.snapshot_sha256 != manifest.snapshot_sha256
        {
            return Err(StageFailure::failed(
                E_SOLVE_IO,
                format!(
                    "solve bundle of {job_id} snapshot identity mismatch: solution {:?}, manifest {}, solve {}",
                    solution["snapshot_sha256"], manifest.snapshot_sha256, frozen.snapshot_sha256
                ),
            ));
        }
        ctx.report_progress(0.3);
        let plan_bytes = solution_bundle::read_bundle_artifact(&project_dir, &job_id, "plan.bin")
            .map_err(|error| {
            StageFailure::failed(
                E_SOLVE_PLAN,
                format!(
                    "cannot read verified raw plan of {job_id}: {}",
                    error.message
                ),
            )
        })?;
        let plan_sha256 = sha256_hex(&plan_bytes);
        let recorded = &solution["plan"];
        let recorded_sha256 = recorded["sha256"].as_str().unwrap_or_default();
        if !plan_sha256.eq_ignore_ascii_case(recorded_sha256)
            || !plan_sha256.eq_ignore_ascii_case(&manifest.raw_plan_sha256)
        {
            return Err(StageFailure::failed(
                E_SOLVE_PLAN,
                format!(
                    "raw plan of {job_id} hashes to {plan_sha256}, solution.json records {recorded_sha256}, bundle manifest records {}",
                    manifest.raw_plan_sha256
                ),
            ));
        }
        if recorded["bytes"].as_u64() != Some(plan_bytes.len() as u64) {
            return Err(StageFailure::failed(
                E_SOLVE_PLAN,
                format!(
                    "raw plan of {job_id} is {} bytes, but solution.json records {:?}",
                    plan_bytes.len(),
                    recorded["bytes"]
                ),
            ));
        }
        let plan = Plan::decode(&plan_bytes).map_err(|error| {
            StageFailure::failed(
                E_SOLVE_PLAN,
                format!("raw plan of {job_id} does not decode as a khaen plan (ABI v3/v4) file: {error}"),
            )
        })?;
        let graph_id = plan.graph_id_hex();
        if recorded["graph_id"].as_str() != Some(graph_id.as_str())
            || manifest.raw_plan_graph_id != graph_id
        {
            return Err(StageFailure::failed(
                E_SOLVE_PLAN,
                format!(
                    "raw plan of {job_id} decodes to graph_id {graph_id}, but solution.json records {:?} and manifest records {}",
                    recorded["graph_id"], manifest.raw_plan_graph_id
                ),
            ));
        }
        if recorded["sample_rate_hz"].as_u64() != Some(u64::from(plan.sample_rate))
            || recorded["block_size"].as_u64() != Some(u64::from(plan.block_size))
        {
            return Err(StageFailure::failed(
                E_SOLVE_PLAN,
                format!(
                    "raw plan of {job_id} decodes to {} Hz / {} frames, but solution.json records {:?} Hz / {:?} frames",
                    plan.sample_rate, plan.block_size, recorded["sample_rate_hz"], recorded["block_size"]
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
                    "raw plan of {job_id} routes {plan_channels} DAC channels, but solution.json records {:?}",
                    recorded["channels"]
                ),
            ));
        }
        ctx.report_progress(0.6);
        let reported_channels: Vec<u16> = solution["channels"]
            .as_array()
            .map(|channels| {
                channels
                    .iter()
                    .filter_map(|channel| channel["dac"].as_u64())
                    .filter_map(|dac| u16::try_from(dac).ok())
                    .collect()
            })
            .unwrap_or_default();
        let report = json!({
            "schema": SOLVE_REPORT_SCHEMA,
            "job_id": job_id,
            "kind": JOB_KIND_CALIBRATION_SOLVE,
            "generated_unix": SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
            "project": manifest.project_id,
            "bundle": {
                "dir": manifest_dir_join(&project_dir, &job_id).display().to_string(),
                "manifest": solution_bundle::BUNDLE_MANIFEST_FILE,
                "manifest_sha256": frozen.bundle_manifest_sha256,
                "snapshot_sha256": manifest.snapshot_sha256,
                "solution_sha256": manifest.solution_sha256,
                "raw_plan_sha256": manifest.raw_plan_sha256,
                "raw_plan_graph_id": manifest.raw_plan_graph_id,
                "sealed_manifest_sha256": manifest.manifest_sha256,
            },
            "solution": {
                "artifact": SOLVE_SOLUTION_ARTIFACT_NAME,
                "path": SOLVE_SOLUTION_RELATIVE,
                "sha256": manifest.solution_sha256,
                "bytes": solution_bytes.len(),
            },
            "plan": {
                "artifact": SOLVE_PLAN_ARTIFACT_NAME,
                "path": SOLVE_PLAN_RELATIVE,
                "sha256": manifest.raw_plan_sha256,
                "bytes": plan_bytes.len(),
                "graph_id": manifest.raw_plan_graph_id,
                "schema": recorded["schema"],
                "sample_rate_hz": plan.sample_rate,
                "block_size": plan.block_size,
                "channels": plan_channels,
                "lanes": recorded["lanes"],
            },
            "manifest": {
                "relative": "manifest.sha256",
                "sha256": manifest.manifest_sha256,
                "bundle_manifest": "manifest.json",
                "bundle_manifest_sha256": frozen.bundle_manifest_sha256,
            },
            "channels": reported_channels,
            "fit": solution["fit"],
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
            "targets_bound": manifest.targets,
            "group_curves": manifest.group_curves,
            "admission": solution["admission"],
            "verdict": solution["verdict"],
            "inputs": solution["inputs"],
            "stimulus_source": solution["stimulus_source"],
            "applied": false,
            "artifacts": {
                "downloadable": [SOLVE_SOLUTION_ARTIFACT_NAME, SOLVE_PLAN_ARTIFACT_NAME, SOLVE_REPORT_ARTIFACT],
                "solution": SOLVE_SOLUTION_ARTIFACT_NAME,
                "plan": SOLVE_PLAN_ARTIFACT_NAME,
            },
            "notes": [
                "solution.json and raw plan.bin live only in this job's immutable bundle under solves/<job_id>/ (published with manifest.json), never in the project's current solution/plan files",
                "reads verify the job id, solution_sha256, raw_plan_sha256, snapshot_sha256, manifest_sha256 and every artifact sha256 recorded in the bundle manifest",
                "the raw plan bytes were re-decoded as a khaen plan (ABI v3, or v4 with post_fir) and their graph_id/sample_rate/block_size/channels were compared with solution.json and manifest before this report was written",
                "verdict is PREDICTED_ONLY (fit residual + admission budget): no remeasure/holdout was run, so this is not a measured PASS; the job never applies the plan"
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

fn manifest_dir_join(project_dir: &std::path::Path, job_id: &str) -> PathBuf {
    solution_bundle::job_bundle_dir(project_dir, job_id)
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
