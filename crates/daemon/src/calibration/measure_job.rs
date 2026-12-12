//! measure-only job backend（T97，D-038）：把"测量"从全链 job 里单独拆出来。
//!
//! # 为什么
//!
//! 用户 2026-12-13 定：rt-host 是纯实时 I/O 盒、完全不知道校准存在；测量由专用工具独占
//! ALSA 设备完成（daemon 先停 rt-host，工具播预生成扫频并录回，daemon 再启回 rt-host）。
//! 旧 job（single_point_rt_host）把 validate/sweep/quality/solve/compile 串在一起，求解只
//! 吃 rt-host 内存里的测量结果，"测完再决定"没有可复用的数据。本 backend 只跑
//! `validate -> measure -> bundle`：通过 `MeasureTool` 适配器让工具把 WAV 写进
//! 工程目录，daemon 只做**索引与校验**（路径 + sha256 + 元数据），**不求解、不编译、
//! 不产 plan/design**。
//!
//! # 工程目录（D-038）
//!
//! `<state>/projects/<id>/` 是工程根：
//!
//! - `measurement/`：本次测量产物（本 job 写这里；`targets/ solution/ plan/` 属后续工作线，
//!   本任务不做）；
//!   - `capture/ch<channel>.wav`：工具写出的采集 WAV（daemon 逐字节重算 sha256）；
//!   - `tool-receipt.json`：工具回执（路径/sha256/采样率/声道/帧数/时间戳）；
//!   - `measurement.json`：daemon 的采集索引（schema `CAPTURE_INDEX_SCHEMA`）；
//! - `manifest.sha256`：工程根下的 sha256sum 清单（每行 `<sha256>  <相对路径>`），覆盖
//!   `measurement/` 下全部文件；bundle 会重读清单并逐行复算，任何不符即失败。
//!
//! job 目录（`jobs/job-NNNN/`）仍按既有约定持有 `capture/capture-index.json`（工程索引的
//! 拷贝，登记进 job ledger 与 `artifacts.manifest.json`）和 `report.json`（汇总报告，
//! 明确写 plan/design/applied = false）。旧 kind 的计划与行为不变（D-029）。
//!
//! # RT 线程边界
//!
//! 本模块只在 job 的非实时 stage 线程里跑（shell out 在适配器里、写盘/哈希/JSON 在这里），
//! 不触碰 rt-check 的 RT 路径；RT 线程不许引入文件 I/O 或分配。

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use khaen_calibration::job::{
    sha256_hex, ArtifactKind, CalibrationJobBackend, JobStage, StageCtx, StageFailure,
};

use super::measure_tool::{
    read_tool_receipt, MeasureRequest, MeasureTool, MeasuredCapture, TOOL_RECEIPT_FILE,
};
use super::service::{RT_HOST_MAX_CHANNELS, RT_HOST_MAX_LEVEL_DBFS, RT_HOST_MIN_LEVEL_DBFS};

/// 工程目录名（daemon 状态目录下）。
pub const PROJECTS_DIR: &str = "projects";
/// 工程内的测量产物子目录（D-038：targets/solution/plan 是后续工作线）。
pub const PROJECT_MEASUREMENT_DIR: &str = "measurement";
/// 工程根下的 sha256sum 清单文件名。
pub const PROJECT_MANIFEST_FILE: &str = "manifest.sha256";
/// 工程测量目录内的 daemon 采集索引文件名。
pub const PROJECT_MEASUREMENT_INDEX: &str = "measurement.json";
/// job 目录内的采集索引 artifact（相对路径；登记进 job ledger / manifest）。
pub const CAPTURE_INDEX_ARTIFACT: &str = "capture/capture-index.json";
/// 采集索引在 job.artifacts / REST 下载里的展示名（bare filename，store 白名单同名）。
pub const CAPTURE_INDEX_ARTIFACT_NAME: &str = "capture-index.json";
/// job 目录内的汇总报告 artifact。
pub const REPORT_ARTIFACT: &str = "report.json";
/// 采集索引 schema。
pub const CAPTURE_INDEX_SCHEMA: &str = "khaen-calibration-measure-capture-index/v1";
/// measure-only report schema。
pub const MEASURE_REPORT_SCHEMA: &str = "khaen-calibration-measure-report/v1";
/// 稳定错误码：job 输入非法（工程 id/通道/电平/采样率；API 层已校验，这里兜底）。
pub const E_MEASURE_INPUT: &str = "E_MEASURE_INPUT";
/// 稳定错误码：工程目录不可创建/不可写。
pub const E_MEASURE_PROJECT: &str = "E_MEASURE_PROJECT";
/// 稳定错误码：采集 WAV/索引/manifest 校验失败（不复制未校验的字节、不伪造索引）。
pub const E_MEASURE_CAPTURE: &str = "E_MEASURE_CAPTURE";
/// 单个采集 WAV 的大小上限。
pub const MAX_CAPTURE_WAV_BYTES: u64 = 64 * 1024 * 1024;
/// 单次测量全部采集 WAV 的总字节上限。
pub const MAX_CAPTURE_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
/// 工程 id 最大字符数。
pub const MAX_PROJECT_ID_CHARS: usize = 64;
/// 默认工程 id（未传 project 且未配置 KHAEN_CAL_MEASURE_PROJECT 时）。
pub const DEFAULT_PROJECT: &str = "default";
/// 环境变量：默认工程 id。
pub const PROJECT_ENV: &str = "KHAEN_CAL_MEASURE_PROJECT";
/// 单次测量最多允许的通道数（与 rt-host 运行时上限同源）。
pub const MAX_MEASURE_CHANNELS: usize = RT_HOST_MAX_CHANNELS;
/// 测量采样率白名单（与 JobRequest 的部署口径一致）。
pub const ALLOWED_SAMPLE_RATES: [u32; 4] = [44_100, 48_000, 88_200, 96_000];

/// measure-only job 的输入（REST：`inputs`；不读任何上传录音、也不碰 rt-host 会话）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeasureJobInputs {
    /// 工程 id（None = 配置的默认工程）。
    #[serde(default)]
    pub project: Option<String>,
    /// 要测量的 DAC 通道（None = 工具自己的默认配置）。
    #[serde(default)]
    pub channels: Option<Vec<u32>>,
    /// 驱动电平（dBFS；None = 工具自己的默认配置）。
    #[serde(default)]
    pub level_dbfs: Option<f64>,
    /// 采样率（Hz；None = 工具自己的默认配置）。
    #[serde(default)]
    pub sample_rate_hz: Option<u32>,
}

/// measure-only job 的配置（工程根 + 默认工程 + 工具适配器）。
#[derive(Clone)]
pub struct MeasureJobConfig {
    /// 工程根（daemon 状态目录下的 `projects/`）。
    pub projects_root: PathBuf,
    /// 默认工程 id（`KHAEN_CAL_MEASURE_PROJECT`）。
    pub default_project: String,
    /// 测量工具适配器。
    pub tool: Arc<dyn MeasureTool>,
}

impl MeasureJobConfig {
    /// 构造（默认工程从环境变量读一次，缺省 `default`）。
    pub fn new(projects_root: PathBuf, tool: Arc<dyn MeasureTool>) -> Self {
        Self {
            projects_root,
            default_project: default_project_from_env(),
            tool,
        }
    }
}

/// 默认工程 id（`KHAEN_CAL_MEASURE_PROJECT`；空值/缺省回落 `DEFAULT_PROJECT`）。
pub fn default_project_from_env() -> String {
    std::env::var(PROJECT_ENV)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_PROJECT.to_string())
}

/// 工程 id 是否合法：ASCII 字母数字 + `-`/`_`，1..=64 字符，不含路径分隔符与 `..`。
pub fn is_valid_project_id(value: &str) -> bool {
    !value.is_empty()
        && value.chars().count() <= MAX_PROJECT_ID_CHARS
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        && value != "."
        && value != ".."
}

/// 解析工程 id（输入优先，其次默认；非法值给出稳定字段原因）。
pub fn resolve_project_id(
    inputs: &MeasureJobInputs,
    default_project: &str,
) -> Result<String, (String, String)> {
    if let Some(project) = inputs.project.as_deref() {
        let project = project.trim();
        if !is_valid_project_id(project) {
            return Err((
                "inputs.project".to_string(),
                format!(
                    "inputs.project must be 1..={MAX_PROJECT_ID_CHARS} ASCII letters/digits/-/_ (no path separators), got {project:?}"
                ),
            ));
        }
        return Ok(project.to_string());
    }
    if !is_valid_project_id(default_project) {
        return Err((
            "project".to_string(),
            format!(
                "the configured default project {default_project:?} is not a valid project id (1..={MAX_PROJECT_ID_CHARS} ASCII letters/digits/-/_)"
            ),
        ));
    }
    Ok(default_project.to_string())
}

/// 服务层/backend 共用的输入校验（返回 `(字段, 原因)`）。
pub fn validate_measure_inputs(inputs: &MeasureJobInputs) -> Result<(), (String, String)> {
    if let Some(channels) = &inputs.channels {
        if channels.is_empty() {
            return Err((
                "inputs.channels".to_string(),
                "inputs.channels must not be empty when provided".to_string(),
            ));
        }
        if channels.len() > MAX_MEASURE_CHANNELS {
            return Err((
                "inputs.channels".to_string(),
                format!(
                    "inputs.channels has {} entries; at most {MAX_MEASURE_CHANNELS} channels are supported",
                    channels.len()
                ),
            ));
        }
        let mut seen = Vec::with_capacity(channels.len());
        for channel in channels {
            if seen.contains(channel) {
                return Err((
                    "inputs.channels".to_string(),
                    format!("inputs.channels contains duplicate channel {channel}"),
                ));
            }
            seen.push(*channel);
        }
    }
    if let Some(level) = inputs.level_dbfs {
        if !level.is_finite() || !(RT_HOST_MIN_LEVEL_DBFS..=RT_HOST_MAX_LEVEL_DBFS).contains(&level)
        {
            return Err((
                "inputs.level_dbfs".to_string(),
                format!(
                    "inputs.level_dbfs must be a finite number in [{RT_HOST_MIN_LEVEL_DBFS}, {RT_HOST_MAX_LEVEL_DBFS}]"
                ),
            ));
        }
    }
    if let Some(sample_rate) = inputs.sample_rate_hz {
        if !ALLOWED_SAMPLE_RATES.contains(&sample_rate) {
            return Err((
                "inputs.sample_rate_hz".to_string(),
                format!(
                    "inputs.sample_rate_hz must be one of {ALLOWED_SAMPLE_RATES:?}, got {sample_rate}"
                ),
            ));
        }
    }
    Ok(())
}

/// measure-only job 的 backend：一次 job 一个实例（持有配置与输入）。
pub struct MeasureJobBackend {
    config: MeasureJobConfig,
    inputs: MeasureJobInputs,
}

impl MeasureJobBackend {
    /// 构造。
    pub fn new(config: MeasureJobConfig, inputs: MeasureJobInputs) -> Self {
        Self { config, inputs }
    }

    /// 解析本 job 的工程 id（输入非法给稳定码）。
    fn project(&self) -> Result<String, StageFailure> {
        resolve_project_id(&self.inputs, &self.config.default_project).map_err(|(field, reason)| {
            StageFailure::failed(E_MEASURE_INPUT, format!("{field}: {reason}"))
        })
    }

    fn project_dir(&self, project: &str) -> PathBuf {
        self.config.projects_root.join(project)
    }

    fn measurement_dir(&self, project: &str) -> PathBuf {
        self.project_dir(project).join(PROJECT_MEASUREMENT_DIR)
    }

    // -----------------------------------------------------------------
    // validate
    // -----------------------------------------------------------------

    fn validate(&mut self, ctx: &mut StageCtx<'_>) -> Result<(), StageFailure> {
        ctx.cancel_token().check()?;
        // 真实测量会出声/采音：显式可闻授权（生产上 = 用户在界面点了开始校准）。
        if !ctx.request().audible_sweep_authorized {
            return Err(StageFailure::failed(
                E_MEASURE_INPUT,
                "a measure-only job plays an audible sweep: the job request must set audible_sweep_authorized=true",
            ));
        }
        validate_measure_inputs(&self.inputs).map_err(|(field, reason)| {
            StageFailure::failed(E_MEASURE_INPUT, format!("{field}: {reason}"))
        })?;
        let project = self.project()?;
        let measurement_dir = self.measurement_dir(&project);
        fs::create_dir_all(&measurement_dir).map_err(|error| {
            StageFailure::failed(
                E_MEASURE_PROJECT,
                format!(
                    "cannot create the project measurement directory {}: {error}",
                    measurement_dir.display()
                ),
            )
        })?;
        ctx.report_progress(1.0);
        Ok(())
    }

    // -----------------------------------------------------------------
    // measure：调用测量工具 -> 校验 WAV -> 写工程索引 + manifest
    // -----------------------------------------------------------------

    fn run_measurement(&mut self, ctx: &mut StageCtx<'_>) -> Result<(), StageFailure> {
        ctx.cancel_token().check()?;
        let project = self.project()?;
        let project_dir = self.project_dir(&project);
        let measurement_dir = self.measurement_dir(&project);
        fs::create_dir_all(&measurement_dir).map_err(|error| {
            StageFailure::failed(
                E_MEASURE_PROJECT,
                format!(
                    "cannot create the project measurement directory {}: {error}",
                    measurement_dir.display()
                ),
            )
        })?;
        let request = MeasureRequest {
            project: project.clone(),
            measurement_dir: measurement_dir.clone(),
            channels: self.inputs.channels.clone(),
            level_dbfs: self.inputs.level_dbfs,
            sample_rate_hz: self.inputs.sample_rate_hz,
            audible: true,
        };
        ctx.report_progress(0.1);
        // 工具执行在非实时线程（本 stage）；任何失败都如实进 job error（不伪造测量数据）。
        self.config.tool.measure(&request).map_err(|error| {
            StageFailure::failed(
                error.code,
                format!("measurement tool failed: {}", error.message),
            )
        })?;
        ctx.report_progress(0.6);
        ctx.cancel_token().check()?;
        // 只认文件：读工具回执，逐份校验 WAV（路径在工程目录内、sha256/bytes/头字段一致）。
        let receipt = read_tool_receipt(&measurement_dir)
            .map_err(|error| StageFailure::failed(error.code, error.message))?;
        let verified = verify_captures(&measurement_dir, &receipt)?;
        ctx.report_progress(0.8);
        let receipt_bytes = fs::read(measurement_dir.join(TOOL_RECEIPT_FILE)).map_err(|error| {
            StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "cannot re-read the measurement tool receipt {} to record its sha256: {error}",
                    measurement_dir.join(TOOL_RECEIPT_FILE).display()
                ),
            )
        })?;
        let index = capture_index_json(ctx, &project, &receipt, &receipt_bytes, &verified);
        let index_bytes = serde_json::to_vec_pretty(&index).map_err(|error| {
            StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!("cannot serialize the measurement index: {error}"),
            )
        })?;
        let index_path = measurement_dir.join(PROJECT_MEASUREMENT_INDEX);
        fs::write(&index_path, &index_bytes).map_err(|error| {
            StageFailure::failed(
                E_MEASURE_PROJECT,
                format!(
                    "cannot write the measurement index {}: {error}",
                    index_path.display()
                ),
            )
        })?;
        // 工程根 manifest.sha256：覆盖 measurement/ 下全部文件（含索引与回执）。
        let (manifest_text, manifest_sha256) = write_project_manifest(&project_dir)?;
        let manifest_bytes = manifest_text.len();
        ctx.report_progress(0.9);
        // job 目录内的索引拷贝（登记进 job ledger 与 artifacts.manifest.json）。
        ctx.write_artifact(
            ArtifactKind::Other("measure_capture_index".to_string()),
            CAPTURE_INDEX_ARTIFACT,
            &index_bytes,
            CAPTURE_INDEX_SCHEMA,
        )?;
        // 让后面的 report 能引用本次 manifest 身份（重读校验时以磁盘上的为准）。
        let _ = (manifest_sha256, manifest_bytes);
        ctx.report_progress(1.0);
        Ok(())
    }

    // -----------------------------------------------------------------
    // bundle：复核工程 manifest + 写 report.json（不 apply、不产 plan）
    // -----------------------------------------------------------------

    fn bundle(&mut self, ctx: &mut StageCtx<'_>) -> Result<(), StageFailure> {
        ctx.cancel_token().check()?;
        let project = self.project()?;
        let project_dir = self.project_dir(&project);
        let measurement_dir = self.measurement_dir(&project);
        let index_path = measurement_dir.join(PROJECT_MEASUREMENT_INDEX);
        let index_bytes = fs::read(&index_path).map_err(|error| {
            StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "cannot read the measurement index {}: {error}; the measure-only job has no recorded measurement to bundle",
                    index_path.display()
                ),
            )
        })?;
        let index: Value = serde_json::from_slice(&index_bytes).map_err(|error| {
            StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!("measurement index is not valid JSON: {error}"),
            )
        })?;
        let captures = index
            .get("captures")
            .and_then(Value::as_array)
            .filter(|captures| !captures.is_empty())
            .ok_or_else(|| {
                StageFailure::failed(
                    E_MEASURE_CAPTURE,
                    "measurement index has no non-empty captures array: refuse to report a measurement without captured WAV files",
                )
            })?;
        let mut entries = Vec::with_capacity(captures.len());
        let mut total_frames = 0u64;
        let mut total_bytes = 0u64;
        for capture in captures {
            ctx.cancel_token().check()?;
            let artifact = capture
                .get("artifact")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    StageFailure::failed(
                        E_MEASURE_CAPTURE,
                        "measurement index capture has no string field artifact",
                    )
                })?;
            let path = safe_join(&measurement_dir, artifact)?;
            let bytes = fs::read(&path).map_err(|error| {
                StageFailure::failed(
                    E_MEASURE_CAPTURE,
                    format!(
                        "captured WAV {} cannot be re-read for the bundle: {error}",
                        path.display()
                    ),
                )
            })?;
            let actual = sha256_hex(&bytes);
            let declared = capture
                .get("sha256")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    StageFailure::failed(
                        E_MEASURE_CAPTURE,
                        "measurement index capture has no string field sha256",
                    )
                })?;
            if !actual.eq_ignore_ascii_case(declared.trim()) {
                return Err(StageFailure::failed(
                    E_MEASURE_CAPTURE,
                    format!(
                        "captured WAV {artifact} hashes to {actual}, but the measurement index declares {}: the project measurement directory was modified after the job recorded it",
                        declared.trim()
                    ),
                ));
            }
            total_frames = total_frames
                .saturating_add(capture.get("frames").and_then(Value::as_u64).unwrap_or(0));
            total_bytes = total_bytes.saturating_add(bytes.len() as u64);
            entries.push(json!({
                "channel": capture.get("channel").cloned().unwrap_or(Value::Null),
                "sample_rate_hz": capture.get("sample_rate_hz").cloned().unwrap_or(Value::Null),
                "channels": capture.get("channels").cloned().unwrap_or(Value::Null),
                "frames": capture.get("frames").cloned().unwrap_or(Value::Null),
                "recorded_unix": capture.get("recorded_unix").cloned().unwrap_or(Value::Null),
                "bytes": bytes.len(),
                "sha256": actual,
                "artifact": artifact,
            }));
        }
        ctx.report_progress(0.5);
        let (manifest_text, manifest_sha256) = verify_project_manifest(&project_dir)?;
        ctx.report_progress(0.7);
        let report = json!({
            "schema": MEASURE_REPORT_SCHEMA,
            "job_id": ctx.job_id().to_string(),
            "kind": "single_point_measure",
            "generated_unix": unix_now(),
            "project": project,
            "project_dir": project_dir.display().to_string(),
            "measurement_dir": measurement_dir.display().to_string(),
            "tool": index.get("tool").cloned().unwrap_or(Value::Null),
            "tool_version": index.get("tool_version").cloned().unwrap_or(Value::Null),
            "recorded_unix": index.get("recorded_unix").cloned().unwrap_or(Value::Null),
            "imported_unix": index.get("imported_unix").cloned().unwrap_or(Value::Null),
            "measurement_index": {
                "artifact": CAPTURE_INDEX_ARTIFACT,
                "path": index_path.display().to_string(),
                "sha256": sha256_hex(&index_bytes),
                "bytes": index_bytes.len(),
            },
            "project_manifest": {
                "path": project_dir.join(PROJECT_MANIFEST_FILE).display().to_string(),
                "sha256": manifest_sha256,
                "bytes": manifest_text.len(),
            },
            "points": entries.len(),
            "frames": total_frames,
            "total_bytes": total_bytes,
            "captures": entries,
            "verdict": Value::Null,
            "verdict_reason": "a measure-only job records captured WAV bytes + sha256 into the project directory; it does not run a closed-loop quality gate, solve a design, compile a plan or apply anything, so it reports no PASS",
            "plan": {
                "available": false,
                "reason": "the measure-only job never solves or compiles: no plan.bin/compile-report.json is produced. targets/solution/plan are later project stages",
            },
            "design": {
                "available": false,
                "reason": "no design/quality artifact exists for this job; IR extraction, quality gates and the FIR design are daemon-offline work that consumes these WAV files",
            },
            "applied": false,
            "notes": [
                "captured WAV files live in <project>/measurement/capture/ and are sealed by <project>/manifest.sha256 (sha256sum format)",
                "every sha256 in this report was recomputed by the daemon from the bytes on disk and compared with the measurement index before the report was written",
                "the job never touches the running data plane: applying a plan is a separate project stage that does not exist yet",
            ],
        });
        let report_bytes = serde_json::to_vec_pretty(&report).map_err(|error| {
            StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!("cannot serialize report.json: {error}"),
            )
        })?;
        ctx.write_artifact(
            ArtifactKind::Other("measure_report".to_string()),
            REPORT_ARTIFACT,
            &report_bytes,
            &format!("khaen-measure-report/{}", sha256_hex(&report_bytes)),
        )?;
        ctx.report_progress(1.0);
        Ok(())
    }
}

impl CalibrationJobBackend for MeasureJobBackend {
    fn run_stage(&mut self, stage: JobStage, ctx: &mut StageCtx<'_>) -> Result<(), StageFailure> {
        match stage {
            JobStage::Validate => self.validate(ctx),
            JobStage::Measure => self.run_measurement(ctx),
            JobStage::Bundle => self.bundle(ctx),
            other => Err(StageFailure::failed(
                E_MEASURE_INPUT,
                format!(
                    "stage {} is not part of the single_point_measure plan (validate -> measure -> bundle)",
                    other.as_str()
                ),
            )),
        }
    }
}

/// 校验工具交回的每份采集 WAV（路径在工程测量目录内、sha256/bytes/头字段与回执一致）。
fn verify_captures(
    measurement_dir: &Path,
    receipt: &super::measure_tool::ToolReceipt,
) -> Result<Vec<VerifiedCapture>, StageFailure> {
    // 不做 fs::canonicalize：Windows 上某些 temp/subst 盘会返回 os error 1；改成"路径必须是
    // 工程测量目录下的普通相对路径"的词典序检查 + 逐组件拒绝 .. / 绝对路径。
    let mut verified = Vec::with_capacity(receipt.captures.len());
    let mut total_bytes = 0u64;
    let mut seen_channels: Vec<u32> = Vec::new();
    for capture in &receipt.captures {
        if seen_channels.contains(&capture.channel) {
            return Err(StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "measurement tool reported channel {} twice: a channel must have exactly one capture",
                    capture.channel
                ),
            ));
        }
        seen_channels.push(capture.channel);
        let relative = capture.path.strip_prefix(measurement_dir).map_err(|_| {
            StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "measurement tool reported capture {} outside the project measurement directory {}: the daemon only records files the tool wrote into its requested output directory",
                    capture.path.display(),
                    measurement_dir.display()
                ),
            )
        })?;
        let mut normal = true;
        for component in relative.components() {
            if !matches!(component, Component::Normal(_)) {
                normal = false;
                break;
            }
        }
        if !normal || relative.as_os_str().is_empty() {
            return Err(StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "measurement tool reported capture {} with a non-normal relative path: refusing to record a path that can escape the project measurement directory",
                    capture.path.display()
                ),
            ));
        }
        let metadata = fs::symlink_metadata(&capture.path).map_err(|error| {
            StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "captured WAV {} cannot be inspected: {error}",
                    capture.path.display()
                ),
            )
        })?;
        if !metadata.file_type().is_file() {
            return Err(StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "captured WAV {} is not a regular file",
                    capture.path.display()
                ),
            ));
        }
        let size = metadata.len();
        if size == 0 || size > MAX_CAPTURE_WAV_BYTES {
            return Err(StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "captured WAV {} is {size} bytes (expected 1..={MAX_CAPTURE_WAV_BYTES})",
                    capture.path.display()
                ),
            ));
        }
        total_bytes = total_bytes.saturating_add(size);
        if total_bytes > MAX_CAPTURE_TOTAL_BYTES {
            return Err(StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "the measurement totals {total_bytes} bytes, above the {MAX_CAPTURE_TOTAL_BYTES} byte limit"
                ),
            ));
        }
        let bytes = fs::read(&capture.path).map_err(|error| {
            StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "captured WAV {} cannot be read: {error}",
                    capture.path.display()
                ),
            )
        })?;
        if bytes.len() as u64 != size {
            return Err(StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "captured WAV {} changed while it was read ({} bytes on disk, {} read)",
                    capture.path.display(),
                    size,
                    bytes.len()
                ),
            ));
        }
        let actual = sha256_hex(&bytes);
        if !actual.eq_ignore_ascii_case(capture.sha256.trim()) {
            return Err(StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "captured WAV {} hashes to {actual}, but the measurement tool receipt declares {}: refusing to record unverified bytes",
                    capture.path.display(),
                    capture.sha256.trim()
                ),
            ));
        }
        let Some(header) = parse_wav_header(&bytes) else {
            return Err(StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "captured WAV {} is not a supported RIFF/WAVE file (PCM 16/24/32 or IEEE float 32, 1..=8 channels): refusing to record an unreadable capture",
                    capture.path.display()
                ),
            ));
        };
        if header.sample_rate_hz != capture.sample_rate_hz {
            return Err(capture_mismatch(
                capture,
                "sample_rate_hz",
                u64::from(header.sample_rate_hz),
            ));
        }
        if header.channels != capture.channels {
            return Err(capture_mismatch(
                capture,
                "channels",
                u64::from(header.channels),
            ));
        }
        if header.frames != capture.frames {
            return Err(capture_mismatch(capture, "frames", header.frames));
        }
        // artifact 是相对工程测量目录的路径（含工具自己建的 capture/ 段），不重复加前缀。
        let relative = relative.to_string_lossy().replace('\\', "/");
        verified.push(VerifiedCapture {
            channel: capture.channel,
            artifact: relative,
            bytes: bytes.len() as u64,
            sha256: actual,
            sample_rate_hz: header.sample_rate_hz,
            channels: header.channels,
            frames: header.frames,
            recorded_unix: capture.recorded_unix,
        });
    }
    if verified.is_empty() {
        return Err(StageFailure::failed(
            E_MEASURE_CAPTURE,
            "the measurement tool receipt carried no captures",
        ));
    }
    Ok(verified)
}

fn capture_mismatch(capture: &MeasuredCapture, field: &str, actual: u64) -> StageFailure {
    StageFailure::failed(
        E_MEASURE_CAPTURE,
        format!(
            "captured WAV {} header {field} is {actual}, but the measurement tool receipt declares a different value: the receipt is not trusted over the bytes",
            capture.path.display()
        ),
    )
}

/// 校验过的一份采集（daemon 从字节重算的身份）。
struct VerifiedCapture {
    channel: u32,
    artifact: String,
    bytes: u64,
    sha256: String,
    sample_rate_hz: u32,
    channels: u16,
    frames: u64,
    recorded_unix: u64,
}

/// 采集索引 JSON（daemon 侧；逐字段来自对字节的校验，不从回执里照抄未校验值）。
fn capture_index_json(
    ctx: &StageCtx<'_>,
    project: &str,
    receipt: &super::measure_tool::ToolReceipt,
    receipt_bytes: &[u8],
    verified: &[VerifiedCapture],
) -> Value {
    let mut sample_rates: Vec<u32> = Vec::new();
    let mut frames = 0u64;
    let mut total_bytes = 0u64;
    let captures = verified
        .iter()
        .map(|capture| {
            if !sample_rates.contains(&capture.sample_rate_hz) {
                sample_rates.push(capture.sample_rate_hz);
            }
            frames = frames.saturating_add(capture.frames);
            total_bytes = total_bytes.saturating_add(capture.bytes);
            json!({
                "channel": capture.channel,
                "artifact": capture.artifact,
                "bytes": capture.bytes,
                "sha256": capture.sha256,
                "sample_rate_hz": capture.sample_rate_hz,
                "channels": capture.channels,
                "frames": capture.frames,
                "recorded_unix": capture.recorded_unix,
            })
        })
        .collect::<Vec<Value>>();
    json!({
        "schema": CAPTURE_INDEX_SCHEMA,
        "job_id": ctx.job_id().to_string(),
        "kind": "single_point_measure",
        "project": project,
        "tool": receipt.tool,
        "tool_version": receipt.tool_version,
        "recorded_unix": receipt.recorded_unix,
        "imported_unix": unix_now(),
        "sample_rates_hz": sample_rates,
        "points": captures.len(),
        "frames": frames,
        "total_bytes": total_bytes,
        "captures": captures,
        "tool_receipt": {
            "artifact": TOOL_RECEIPT_FILE,
            "sha256": sha256_hex(receipt_bytes),
            "bytes": receipt_bytes.len(),
        },
        "source": "captured WAV bytes written by the measurement tool into <project>/measurement/capture/; the daemon recomputed every sha256 and checked every RIFF/WAVE header against the tool receipt before writing this index (the receipt is not trusted on its own)",
        "consumer": "daemon-offline calibration stages (IR extraction / quality gates / FIR solve / plan compile) read these WAV files + this index; no target/solution/plan exists yet",
    })
}

/// 写工程根 manifest.sha256（覆盖 measurement/ 下全部文件，按路径排序）；返回（文本, sha256）。
fn write_project_manifest(project_dir: &Path) -> Result<(String, String), StageFailure> {
    let measurement_dir = project_dir.join(PROJECT_MEASUREMENT_DIR);
    let mut files = Vec::new();
    // 清单行号相对工程根（manifest.sha256 在工程根），所以前缀是 measurement/。
    collect_files(
        &measurement_dir,
        Path::new(PROJECT_MEASUREMENT_DIR),
        &mut files,
    )?;
    if files.is_empty() {
        return Err(StageFailure::failed(
            E_MEASURE_CAPTURE,
            format!(
                "the project measurement directory {} has no files: refusing to seal an empty measurement",
                measurement_dir.display()
            ),
        ));
    }
    files.sort();
    let mut manifest = String::new();
    for relative in files {
        let path = project_dir.join(&relative);
        let bytes = fs::read(&path).map_err(|error| {
            StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "cannot read {} while sealing the project: {error}",
                    path.display()
                ),
            )
        })?;
        manifest.push_str(&format!("{}  {}\n", sha256_hex(&bytes), relative));
    }
    let manifest_path = project_dir.join(PROJECT_MANIFEST_FILE);
    fs::write(&manifest_path, manifest.as_bytes()).map_err(|error| {
        StageFailure::failed(
            E_MEASURE_PROJECT,
            format!(
                "cannot write the project manifest {}: {error}",
                manifest_path.display()
            ),
        )
    })?;
    let sha256 = sha256_hex(manifest.as_bytes());
    Ok((manifest, sha256))
}

/// 校验工程根 manifest.sha256：逐行复算、拒绝越界路径，且 measurement/ 下每个文件都必须被清单覆盖。
fn verify_project_manifest(project_dir: &Path) -> Result<(String, String), StageFailure> {
    let manifest_path = project_dir.join(PROJECT_MANIFEST_FILE);
    let manifest_bytes = fs::read(&manifest_path).map_err(|error| {
        StageFailure::failed(
            E_MEASURE_CAPTURE,
            format!(
                "cannot read the project manifest {}: {error}",
                manifest_path.display()
            ),
        )
    })?;
    let manifest = String::from_utf8(manifest_bytes.clone()).map_err(|error| {
        StageFailure::failed(
            E_MEASURE_CAPTURE,
            format!(
                "project manifest {} is not valid UTF-8: {error}",
                manifest_path.display()
            ),
        )
    })?;
    let mut listed = Vec::new();
    for (index, line) in manifest.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let Some((sha256, relative)) = line.split_once("  ") else {
            return Err(StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "project manifest {} line {} is not \"<sha256>  <relative path>\"",
                    manifest_path.display(),
                    index + 1
                ),
            ));
        };
        let path = safe_join(project_dir, relative.trim())?;
        let bytes = fs::read(&path).map_err(|error| {
            StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "project manifest lists {} but it cannot be read: {error}",
                    path.display()
                ),
            )
        })?;
        let actual = sha256_hex(&bytes);
        if !actual.eq_ignore_ascii_case(sha256.trim()) {
            return Err(StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "project manifest lists {} with sha256 {}, but the file hashes to {actual}",
                    path.display(),
                    sha256.trim()
                ),
            ));
        }
        listed.push(relative.trim().to_string());
    }
    let measurement_dir = project_dir.join(PROJECT_MEASUREMENT_DIR);
    let mut files = Vec::new();
    collect_files(
        &measurement_dir,
        Path::new(PROJECT_MEASUREMENT_DIR),
        &mut files,
    )?;
    for relative in &files {
        if !listed.iter().any(|item| item == relative) {
            return Err(StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!(
                    "the project measurement file {relative} is not covered by {}: the manifest is incomplete",
                    manifest_path.display()
                ),
            ));
        }
    }
    let sha256 = sha256_hex(&manifest_bytes);
    Ok((manifest, sha256))
}

/// 递归列出目录下的普通文件（相对 `prefix`；按字节序排序交给调用方）。
fn collect_files(dir: &Path, prefix: &Path, out: &mut Vec<String>) -> Result<(), StageFailure> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(StageFailure::failed(
                E_MEASURE_PROJECT,
                format!("cannot list {}: {error}", dir.display()),
            ))
        }
    };
    for entry in entries {
        let entry = entry.map_err(|error| {
            StageFailure::failed(
                E_MEASURE_PROJECT,
                format!("cannot list {}: {error}", dir.display()),
            )
        })?;
        let file_type = entry.file_type().map_err(|error| {
            StageFailure::failed(
                E_MEASURE_PROJECT,
                format!("cannot stat {}: {error}", entry.path().display()),
            )
        })?;
        let relative = prefix.join(entry.file_name());
        if file_type.is_dir() {
            collect_files(&entry.path(), &relative, out)?;
        } else if file_type.is_file() {
            out.push(relative.to_string_lossy().replace('\\', "/"));
        }
    }
    Ok(())
}

/// 安全拼接：只允许普通相对路径组件（无 `..`/绝对路径/盘符）。
fn safe_join(root: &Path, relative: &str) -> Result<PathBuf, StageFailure> {
    let candidate = Path::new(relative);
    if candidate.is_absolute() {
        return Err(StageFailure::failed(
            E_MEASURE_CAPTURE,
            format!("path {relative:?} must be relative to the project directory"),
        ));
    }
    let mut joined = root.to_path_buf();
    for component in candidate.components() {
        match component {
            Component::Normal(part) => joined.push(part),
            Component::CurDir => {}
            _ => {
                return Err(StageFailure::failed(
                    E_MEASURE_CAPTURE,
                    format!("path {relative:?} contains a non-normal component"),
                ))
            }
        }
    }
    Ok(joined)
}

/// 解析 RIFF/WAVE 头（PCM 16/24/32 或 IEEE float 32；帧数 = data 字节 / block_align）。
fn parse_wav_header(bytes: &[u8]) -> Option<WavHeader> {
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut format: Option<(u16, u16, u32, u16, u16)> = None;
    let mut data_size: Option<usize> = None;
    let mut offset = 12usize;
    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let size = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;
        let payload = offset + 8;
        let end = payload.checked_add(size)?;
        if end > bytes.len() {
            return None;
        }
        if id == b"fmt " {
            if size < 16 {
                return None;
            }
            let format_tag = u16::from_le_bytes([bytes[payload], bytes[payload + 1]]);
            let channels = u16::from_le_bytes([bytes[payload + 2], bytes[payload + 3]]);
            let sample_rate = u32::from_le_bytes([
                bytes[payload + 4],
                bytes[payload + 5],
                bytes[payload + 6],
                bytes[payload + 7],
            ]);
            let block_align = u16::from_le_bytes([bytes[payload + 12], bytes[payload + 13]]);
            let bits = u16::from_le_bytes([bytes[payload + 14], bytes[payload + 15]]);
            format = Some((format_tag, channels, sample_rate, block_align, bits));
        } else if id == b"data" {
            data_size = Some(size);
        }
        offset = end + (size % 2);
    }
    let (format_tag, channels, sample_rate_hz, block_align, bits) = format?;
    let data_size = data_size?;
    let bytes_per_sample = match (format_tag, bits) {
        (1, 16) => 2usize,
        (1, 24) => 3usize,
        (1, 32) => 4usize,
        (3, 32) => 4usize,
        _ => return None,
    };
    if channels == 0 || channels > 8 || sample_rate_hz == 0 {
        return None;
    }
    let expected_block_align = usize::from(channels).checked_mul(bytes_per_sample)?;
    if usize::from(block_align) != expected_block_align || block_align == 0 {
        return None;
    }
    if data_size % expected_block_align != 0 {
        return None;
    }
    Some(WavHeader {
        sample_rate_hz,
        channels,
        frames: (data_size / expected_block_align) as u64,
    })
}

struct WavHeader {
    sample_rate_hz: u32,
    channels: u16,
    frames: u64,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calibration::measure_tool::FakeMeasure;

    fn temp_project(tag: &str) -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let unique = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut path = std::env::temp_dir();
        path.push(format!(
            "khaen-measure-job-{}-{tag}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("temp dir");
        path
    }

    fn config(root: PathBuf) -> MeasureJobConfig {
        MeasureJobConfig {
            projects_root: root.join(PROJECTS_DIR),
            default_project: DEFAULT_PROJECT.to_string(),
            tool: FakeMeasure::new(),
        }
    }

    #[test]
    fn project_ids_are_strict_and_resolved_from_inputs_or_config() {
        for valid in ["demo", "living-room_2", "a"] {
            assert!(is_valid_project_id(valid), "{valid}");
        }
        for invalid in ["", "..", "../escape", "a/b", "a\\b", "a.b", &"x".repeat(65)] {
            assert!(!is_valid_project_id(invalid), "{invalid:?}");
        }
        let inputs = MeasureJobInputs {
            project: Some("demo".to_string()),
            channels: None,
            level_dbfs: None,
            sample_rate_hz: None,
        };
        assert_eq!(
            resolve_project_id(&inputs, DEFAULT_PROJECT).expect("explicit project"),
            "demo"
        );
        let inputs = MeasureJobInputs {
            project: None,
            channels: None,
            level_dbfs: None,
            sample_rate_hz: None,
        };
        assert_eq!(
            resolve_project_id(&inputs, DEFAULT_PROJECT).expect("default project"),
            DEFAULT_PROJECT
        );
        let bad = MeasureJobInputs {
            project: Some("../escape".to_string()),
            channels: None,
            level_dbfs: None,
            sample_rate_hz: None,
        };
        let (field, reason) = resolve_project_id(&bad, DEFAULT_PROJECT).expect_err("bad project");
        assert_eq!(field, "inputs.project");
        assert!(reason.contains("path separators"), "{reason}");
    }

    #[test]
    fn measure_inputs_reject_duplicate_channels_and_out_of_range_levels() {
        let ok = MeasureJobInputs {
            project: None,
            channels: Some(vec![0, 1]),
            level_dbfs: Some(-12.0),
            sample_rate_hz: Some(48_000),
        };
        validate_measure_inputs(&ok).expect("valid inputs");
        for (name, inputs) in [
            (
                "empty channels",
                MeasureJobInputs {
                    project: None,
                    channels: Some(Vec::new()),
                    level_dbfs: None,
                    sample_rate_hz: None,
                },
            ),
            (
                "duplicate channels",
                MeasureJobInputs {
                    project: None,
                    channels: Some(vec![0, 0]),
                    level_dbfs: None,
                    sample_rate_hz: None,
                },
            ),
            (
                "level too high",
                MeasureJobInputs {
                    project: None,
                    channels: None,
                    level_dbfs: Some(1.0),
                    sample_rate_hz: None,
                },
            ),
            (
                "unsupported rate",
                MeasureJobInputs {
                    project: None,
                    channels: None,
                    level_dbfs: None,
                    sample_rate_hz: Some(7_000),
                },
            ),
        ] {
            let (field, _) = validate_measure_inputs(&inputs).expect_err(name);
            assert!(field.starts_with("inputs."), "{name}: {field}");
        }
    }

    #[test]
    fn wav_header_parsing_reads_rate_channels_and_frames_from_the_bytes() {
        let pcm = vec![0u8; 3 * 2 * 10]; // 10 帧 × 2 声道 × 24-bit
        let wav = khaen_calibration::stage_backend::encode_wav_pcm24_interleaved(&pcm, 2, 48_000);
        let header = parse_wav_header(&wav).expect("valid wav");
        assert_eq!(header.sample_rate_hz, 48_000);
        assert_eq!(header.channels, 2);
        assert_eq!(header.frames, 10);
        // 非法/截断的字节不解析成功（不猜采样率）。
        assert!(parse_wav_header(b"not a wav").is_none());
        assert!(parse_wav_header(&wav[..30]).is_none());
    }

    #[test]
    fn dead_code_free_backend_reports_no_plan() {
        // 计划与 stage 名称与 khaen-calibration 的冻结表一致（只增不改）。
        assert_eq!(
            khaen_calibration::job::JobKind::SinglePointMeasure
                .plan()
                .iter()
                .map(|stage| stage.as_str())
                .collect::<Vec<_>>(),
            ["validate", "measure", "bundle"]
        );
        // 工程根不在目标目录时也能构造配置（真实创建发生在 validate）。
        let root = temp_project("config");
        let config = config(root.clone());
        assert_eq!(config.projects_root, root.join(PROJECTS_DIR));
        let _ = fs::remove_dir_all(root);
    }
}
