//! 校准 job 生产后端（T70h-b 接线）：daemon 的 CalibrationService 由
//! khaen_calibration::job::JobManager + khaen_calibration::offline_job::OfflineJobBackend 实现。
//!
//! # 结构
//!
//! - 执行：JobManager（crates/calibration，T35/T60）持有唯一 active job、stage 状态机、
//!   checkpoint、artifact ledger 与 sha256 manifest；离线 job 真正的分析在
//!   OfflineJobBackend（T70h-b，已随 calibration crate 交付）。
//! - daemon 侧索引：JobManager 只保留 active + last_finished；REST 需要完整 job 历史，
//!   因此本模块在 <state>/calibration/jobs-index.json 持久化一份审计索引（原子写）。
//!   索引只是缓存：每次访问先 sync() 从 JobManager 快照刷新 active/last job，索引损坏时
//!   初始化失败并如实报 not_wired 原因，不静默丢失历史。
//! - artifacts：REST 白名单是 bare filename（report.json / plan.bin / predicted.json /
//!   observed.json / artifacts.manifest.json），本模块把 offline job 的嵌套相对路径
//!   （closed-loop/report.json 等）映射到白名单名字；下载时重算 sha256 与 manifest 比对。
//! - apply/rollback：本层只负责「job 产物 -> 控制面 plan 引用 / 回滚目标版本」；
//!   prepare->commit->abort 的跨进程控制由 REST 层（api.rs）按 host_link.target 路由。
//!
//! # 诚实性
//!
//! - 不假成功：真实执行失败进 job error（稳定码来自 backend），取消进 cancelled；
//! - 不编数值：拿不到的字段一律 null + reason；measured 只来自上传录音的内容寻址 id，
//!   simulated 明确标注是方案预测电平；
//! - 不开设备：离线 job 的 stage 计划不含任何 needs_calibration_device 的阶段，Safety 实现
//!   任何设备动作都 fail-closed（真被调用即报错，不静默装作成功）。
//!
//! # NOT_RUN
//!
//! 真机 UMIK/MOTU 采集（T70f-c）、rt-host 目标下的真实 apply（会重开 PCM/出声，需设备窗口）。
//! C3b2b 的 compile/apply 接线用脚本化 rt-host 回执 + 临时 plan 文件测过；真机 plan 回读与
//! 真机两阶段 apply 仍是 NOT_RUN（需设备窗口与用户授权），不得当成已实测。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use khaen_calibration::job::{
    sha256_hex, ExitDisposition, FailureDetail, InputHash, JobError as CalJobError,
    JobKind as CalJobKind, JobManager, JobManagerConfig, JobRequest, JobSnapshot,
    JobState as CalJobState, SafeOutputController, SafetyError, ARTIFACT_MANIFEST_FILE_NAME,
};
use khaen_calibration::offline_job::{
    OfflineJobBackend, OfflineJobConfig, CLOSED_LOOP_REPORT_FILE, COMPILE_REPORT_FILE,
    OBSERVED_FILE, PLAN_FILE, PREDICTED_FILE,
};
use khaen_core::plan::Plan;

use super::measure_job::{
    resolve_project_id, validate_measure_inputs, MeasureJobBackend, MeasureJobConfig,
    MeasureJobInputs, CAPTURE_INDEX_ARTIFACT, CAPTURE_INDEX_ARTIFACT_NAME, PROJECTS_DIR,
};
use super::measure_tool::{tool_from_env, MeasureTool};
use super::mic::{MicProfile, MicProfileStore};
use super::rt_host_backend::{
    RtHostJobBackend, RtHostJobConfig, COMPILE_REPORT_ARTIFACT, COMPILE_REPORT_ARTIFACT_NAME,
    DESIGN_ARTIFACT, MEASUREMENT_ARTIFACT, PLAN_ARTIFACT, PLAN_ARTIFACT_NAME, QUALITY_ARTIFACT,
    REPORT_ARTIFACT,
};
use super::service::{
    job_step_names, AppliedVersion, ApplyPlan, ApplyState, ArtifactInfo, BandResult,
    CalibrationError, CalibrationService, CalibrationStatus, JobApply, JobError, JobInputs,
    JobMeasured, JobPage, JobQuery, JobRecord, JobResult, JobSimulated, JobSink, JobState, JobStep,
    JobSummary, NewJob, PlanResult, RollbackTarget, RtHostJobInputs, SolveJobSummary, StepState,
    JOB_KIND_CALIBRATION_SOLVE, JOB_KIND_SINGLE_POINT_MEASURE, JOB_KIND_SINGLE_POINT_RT_HOST,
    OFFLINE_JOB_STEPS, RT_HOST_MAX_CHANNELS, RT_HOST_MAX_LEVEL_DBFS, RT_HOST_MIN_LEVEL_DBFS,
};
use super::solution_bundle;
use super::solve_apply::{verify_solve_plan, SolvePlanExpectation};
use super::solve_backend::{
    SolveJobBackend, SolveJobConfig, SOLVE_REPORT_ARTIFACT, SOLVE_SOLUTION_ARTIFACT_NAME,
};
use super::solve_job::{
    bind_staged_solve_inputs, discard_staged_solve_inputs, prepare_solve_inputs,
    resolve_solve_request, runtime_plan_channels, settle_plan_channels, SolveJobInputs,
    SolveRequest,
};
use super::store::{self, UploadStore};
use super::targets::{groups_from_state_dir, GroupsDerivation};

use crate::host_link::{HostLink, HostLinkConfig, Target};

/// 状态目录下的后端子目录（jobs 产物 / checkpoint / 索引）。
const BACKEND_DIR: &str = "calibration";
/// 每 job artifacts 目录的父目录名（<state>/calibration/jobs/job-NNNN）。
const ARTIFACTS_DIR: &str = "jobs";
/// JobManager checkpoint 文件名。
const CHECKPOINT_FILE: &str = "job.checkpoint";
/// daemon 侧 job 审计索引文件名。
const INDEX_FILE: &str = "jobs-index.json";
/// 审计索引 schema（字段只增不改；破坏性变更升 v2）。
const INDEX_SCHEMA: &str = "khaen-daemon-calibration-index/v1";
/// 离线 job 类型机器名（与 REST 合同一致）。
const JOB_KIND: &str = "single_point_offline";
/// /api/status 的 calibration.engine 文案（如实说明是离线 JobManager，不是采集引擎）。
const ENGINE_NAME: &str = "offline single-point calibration (khaen-calibration JobManager)";
/// /api/status 的 calibration.engine 文案（rt-host 真实测量模式）。
const RT_HOST_ENGINE_NAME: &str =
    "rt-host single-point measurement (cal_enter/cal_measure/cal_status/cal_leave over the host link)";
/// 环境变量：校准后端选择（main 仍负责 off 开关；backend 负责 offline/rt-host/auto 的语义）。
const BACKEND_ENV: &str = "KHAEN_CAL_BACKEND";
/// job id 前缀（与 JobId::to_string 的 job-NNNN 一致）。
const JOB_PREFIX: &str = "job-";
/// 取消后等待终态的时长上限（REST cancel 是同步接口；超时则如实返回当前状态）。
const CANCEL_WAIT: Duration = Duration::from_secs(3);
/// 离线 job 的固定测点名（单点/皇帝位；多点属 NOT_AVAILABLE）。
const DEFAULT_POINT: &str = "P01";
/// 离线 job 的固定 lane（预测侧取 lane 0；lane 语义属方案层）。
const DEFAULT_LANE: u16 = 0;

/// 白名单产物：REST 名字 -> offline job 相对路径。
///
/// 只暴露 daemon store::ARTIFACT_WHITELIST 内的名字；其余中间产物通过
/// artifacts.manifest.json 审计（下载清单即含 sha256/bytes）。
const EXPOSED_ARTIFACTS_OFFLINE: [(&str, &str); 4] = [
    ("plan.bin", PLAN_FILE),
    ("predicted.json", PREDICTED_FILE),
    ("observed.json", OBSERVED_FILE),
    ("report.json", CLOSED_LOOP_REPORT_FILE),
];

/// 白名单产物：REST 名字 -> rt-host 真实测量 job 相对路径（C3b1 测量 + C3b2a solve +
/// C3b2b compile）。
///
/// design.json 是 cal_solve 的真实回执（predicted-only 设计）；plan.bin 是 compile 从
/// rt-host 回执路径读回并校验过的 ABI v3 方案字节，compile-report.json 是它的验证记录。
/// 三者都只是**证据**：apply 仍是用户显式两阶段控制面操作，job 不自动 apply。
const EXPOSED_ARTIFACTS_RT_HOST: [(&str, &str); 6] = [
    ("measurement.json", MEASUREMENT_ARTIFACT),
    ("quality.json", QUALITY_ARTIFACT),
    ("design.json", DESIGN_ARTIFACT),
    (PLAN_ARTIFACT_NAME, PLAN_ARTIFACT),
    (COMPILE_REPORT_ARTIFACT_NAME, COMPILE_REPORT_ARTIFACT),
    ("report.json", REPORT_ARTIFACT),
];

/// 白名单产物：REST 名字 -> measure-only job 相对路径（T97/D-038）。
///
/// 只有索引与报告：采集 WAV 本身在工程目录（`projects/<id>/measurement/`）里，由工程根
/// `manifest.sha256` 封存（sha256sum 格式），不是 job 目录产物。
const EXPOSED_ARTIFACTS_MEASURE: [(&str, &str); 2] = [
    (CAPTURE_INDEX_ARTIFACT_NAME, CAPTURE_INDEX_ARTIFACT),
    ("report.json", REPORT_ARTIFACT),
];

/// 白名单产物：REST 名字 -> solve job 相对路径（T28）。
///
/// 只有 job 目录里的 `report.json`：solution/plan 的**唯一副本在工程目录**（solve_job 的
/// "一个 plan 一条路径"契约），下载由 backend 以只读视图直接读工程目录文件并重算 sha256，
/// 不复制第二份进 job 目录；见 `JobManagerCalibration::read_solve_artifact`。
const EXPOSED_ARTIFACTS_SOLVE: [(&str, &str); 1] = [(SOLVE_REPORT_ARTIFACT, SOLVE_REPORT_ARTIFACT)];

/// 按 job 种类取可下载产物映射（未知 kind 按离线，契约由创建路径保证）。
fn exposed_artifacts(kind: &str) -> &'static [(&'static str, &'static str)] {
    if kind == JOB_KIND_SINGLE_POINT_RT_HOST {
        &EXPOSED_ARTIFACTS_RT_HOST
    } else if kind == JOB_KIND_SINGLE_POINT_MEASURE {
        &EXPOSED_ARTIFACTS_MEASURE
    } else if kind == JOB_KIND_CALIBRATION_SOLVE {
        &EXPOSED_ARTIFACTS_SOLVE
    } else {
        &EXPOSED_ARTIFACTS_OFFLINE
    }
}

// ---------------------------------------------------------------------------
// 持久化模型
// ---------------------------------------------------------------------------

/// 审计索引文件（原子写；job 按 job_id 升序存储）。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedIndex {
    schema: String,
    jobs: Vec<PersistedJob>,
}

/// 一个 job 的审计快照（daemon 侧；不含 artifacts 文件内容，只含 manifest 摘要）。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedJob {
    job_id: String,
    kind: String,
    /// daemon 状态机器名（queued/running/succeeded/failed/cancelled；canonical 双 l）。
    state: String,
    active_step: Option<String>,
    verdict: Option<String>,
    created_unix: u64,
    updated_unix: u64,
    started_unix: Option<u64>,
    finished_unix: Option<u64>,
    stage_index: u32,
    stage_count: u32,
    progress: f64,
    /// 创建时的输入；索引损坏/从 checkpoint 重建时可能为 None（REST 如实 null + reason）。
    inputs: Option<JobInputs>,
    artifacts: Vec<PersistedArtifact>,
    error: Option<JobError>,
    /// 失败/取消发生在哪个步骤（index）。
    ///
    /// JobManager 在**任何终态**都把 snapshot.stage_index 置为 stage_count（见 job.rs
    /// finish_complete/finish_non_complete），所以不能拿终态 stage_index 推导步骤状态；
    /// 这里单独记录失败阶段（failure.stage 精确值，缺失时用最后一个观察到的运行中 index 兜底）。
    #[serde(default)]
    failure_stage_index: Option<u32>,
    plan: Option<PlanResult>,
    result: Option<JobResult>,
    apply: JobApply,
    /// rt-host 真实测量 job 的会话输入与真实回执摘要（C3b1；离线 job 为 None）。
    #[serde(default)]
    rt_host: Option<PersistedRtHost>,
    /// measure-only job（T97/D-038）的工程与工具摘要；其他 kind 为 None。
    #[serde(default)]
    measure: Option<PersistedMeasure>,
    /// solve job（T28）的工程、产物身份与判定摘要；其他 kind 为 None。
    #[serde(default)]
    solve: Option<PersistedSolve>,
}

/// measure-only job 的持久化元数据（只存真实产物里的字段，缺失即 None）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedMeasure {
    /// 工程 id（创建时解析；从 checkpoint 重建时可能丢失）。
    project: Option<String>,
    /// 创建时的会话输入（REST inputs_measure 回显用）。
    inputs: Option<MeasureJobInputs>,
    /// 测量工具名（来自 job 目录里的采集索引）。
    tool: Option<String>,
    /// 采集 WAV 份数（= 测量通道数）。
    captures: Option<u64>,
    /// 采样率（Hz；采集索引里的第一项）。
    sample_rate_hz: Option<u64>,
    /// 总帧数（点位数）。
    frames: Option<u64>,
}

/// solve job（T28）的持久化元数据：工程、产物身份与判定摘要（缺失即 None，不补值）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedSolve {
    /// 工程 id（创建时解析；从 checkpoint 重建时可能丢失）。
    project: Option<String>,
    /// 创建时的输入（REST inputs_solve 回显用；原始请求形状，不补默认值）。
    inputs: Option<SolveJobInputs>,
    /// 工程目录内 `solution/solution.json` 的 sha256。
    solution_sha256: Option<String>,
    /// 工程目录内 `plan/plan.bin` 的 sha256。
    plan_sha256: Option<String>,
    /// 方案的 graph_id（ABI v3 契约值）。
    plan_graph_id: Option<String>,
    /// 工程根 `manifest.sha256` 的 sha256。
    manifest_sha256: Option<String>,
    /// 被处理的 DAC 通道（升序）。
    #[serde(default)]
    channels: Vec<u16>,
    /// 准入预算是否通过。
    admission_accepted: Option<bool>,
    /// 求解判定（恒 PREDICTED_ONLY；不是测量 PASS）。
    verdict: Option<String>,
    /// 求解器 warnings 条数。
    warnings: Option<u64>,
}

/// rt-host 真实测量 job 的持久化元数据（只存真实回执字段，缺失即 None）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedRtHost {
    /// 创建时的会话输入（audible/channels/level_dbfs）。
    inputs: Option<RtHostJobInputs>,
    /// rt-host cal_measure 分配的 measure_id。
    measure_id: Option<u64>,
    /// rt-host 分配的 session_id。
    session_id: Option<String>,
    /// 测量引擎名（rt-host cal_status engine）。
    engine: Option<String>,
    /// 是否离线合成引擎（rt-host cal_status simulated）。
    simulated: Option<bool>,
    /// 是否有真实采集（rt-host cal_status real_capture）。
    real_capture: Option<bool>,
    /// quality.json 的 available（None = 还没读到）。
    quality_available: Option<bool>,
}

/// 一个可下载产物的审计记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedArtifact {
    /// REST 白名单名字（bare filename）。
    name: String,
    /// 产物相对路径。默认是 **job artifacts 目录内**的相对路径；solve job 的
    /// `solution.json`/`plan.bin` 例外，它是**工程目录内**的相对路径（唯一副本在
    /// `projects/<id>/` 下，下载走 `read_solve_artifact` 的只读视图，不复制）。
    relative_path: String,
    sha256: String,
    bytes: u64,
}

impl PersistedJob {
    /// 新 job（queued；时间来自 daemon 时钟，stage 刷新后以 JobManager 快照为准）。
    fn queued(job_id: String, inputs: JobInputs, created_unix: u64) -> Self {
        Self {
            job_id,
            kind: JOB_KIND.to_string(),
            state: JobState::Queued.as_str().to_string(),
            active_step: None,
            verdict: None,
            created_unix,
            updated_unix: created_unix,
            started_unix: None,
            finished_unix: None,
            stage_index: 0,
            stage_count: OFFLINE_JOB_STEPS.len() as u32,
            progress: 0.0,
            inputs: Some(inputs),
            artifacts: Vec::new(),
            error: None,
            failure_stage_index: None,
            plan: None,
            result: None,
            apply: JobApply::default(),
            rt_host: None,
            measure: None,
            solve: None,
        }
    }

    /// 新 measure-only job（queued；D-038：测量由工具写工程目录，job 只索引与校验）。
    fn measure_queued(
        job_id: String,
        project: String,
        inputs: MeasureJobInputs,
        created_unix: u64,
    ) -> Self {
        Self {
            job_id,
            kind: JOB_KIND_SINGLE_POINT_MEASURE.to_string(),
            state: JobState::Queued.as_str().to_string(),
            active_step: None,
            verdict: None,
            created_unix,
            updated_unix: created_unix,
            started_unix: None,
            finished_unix: None,
            stage_index: 0,
            stage_count: job_step_names(JOB_KIND_SINGLE_POINT_MEASURE).len() as u32,
            progress: 0.0,
            inputs: None,
            artifacts: Vec::new(),
            error: None,
            failure_stage_index: None,
            plan: None,
            result: None,
            apply: JobApply::default(),
            rt_host: None,
            measure: Some(PersistedMeasure {
                project: Some(project),
                inputs: Some(inputs),
                ..PersistedMeasure::default()
            }),
            solve: None,
        }
    }

    /// 新 rt-host 真实测量 job（queued；kind/steps 与离线 job 不同）。
    fn rt_host_queued(job_id: String, inputs: RtHostJobInputs, created_unix: u64) -> Self {
        Self {
            job_id,
            kind: JOB_KIND_SINGLE_POINT_RT_HOST.to_string(),
            state: JobState::Queued.as_str().to_string(),
            active_step: None,
            verdict: None,
            created_unix,
            updated_unix: created_unix,
            started_unix: None,
            finished_unix: None,
            stage_index: 0,
            stage_count: job_step_names(JOB_KIND_SINGLE_POINT_RT_HOST).len() as u32,
            progress: 0.0,
            inputs: None,
            artifacts: Vec::new(),
            error: None,
            failure_stage_index: None,
            plan: None,
            result: None,
            apply: JobApply::default(),
            rt_host: Some(PersistedRtHost {
                inputs: Some(inputs),
                ..PersistedRtHost::default()
            }),
            measure: None,
            solve: None,
        }
    }

    /// 新求解 job（T28，queued；不测量：只吃工程目录里已落盘的测量/分析产物）。
    fn solve_queued(
        job_id: String,
        project: String,
        inputs: SolveJobInputs,
        created_unix: u64,
    ) -> Self {
        Self {
            job_id,
            kind: JOB_KIND_CALIBRATION_SOLVE.to_string(),
            state: JobState::Queued.as_str().to_string(),
            active_step: None,
            verdict: None,
            created_unix,
            updated_unix: created_unix,
            started_unix: None,
            finished_unix: None,
            stage_index: 0,
            stage_count: job_step_names(JOB_KIND_CALIBRATION_SOLVE).len() as u32,
            progress: 0.0,
            inputs: None,
            artifacts: Vec::new(),
            error: None,
            failure_stage_index: None,
            plan: None,
            result: None,
            apply: JobApply::default(),
            rt_host: None,
            measure: None,
            solve: Some(PersistedSolve {
                project: Some(project),
                inputs: Some(inputs),
                ..PersistedSolve::default()
            }),
        }
    }

    /// 从 JobManager 快照重建最小记录（索引缺失/损坏时用；inputs 无法还原 -> None）。
    fn from_snapshot(snapshot: &JobSnapshot) -> Self {
        Self {
            job_id: snapshot.job_id.to_string(),
            kind: snapshot.request.kind.as_str().to_string(),
            state: map_state(snapshot.state).as_str().to_string(),
            active_step: snapshot.stage.map(|stage| stage.as_str().to_string()),
            verdict: None,
            created_unix: snapshot.created_unix,
            updated_unix: snapshot.updated_unix,
            started_unix: snapshot.started_unix,
            finished_unix: snapshot.finished_unix,
            stage_index: snapshot.stage_index,
            stage_count: snapshot.stage_count,
            progress: f64::from(snapshot.overall_progress),
            inputs: None,
            artifacts: Vec::new(),
            error: snapshot.failure.as_ref().map(|failure| JobError {
                code: failure.code.clone(),
                message: failure.message.clone(),
                details: failure_details(&failure.details),
            }),
            failure_stage_index: None,
            plan: None,
            result: None,
            apply: JobApply::default(),
            rt_host: if snapshot.request.kind == CalJobKind::SinglePointRtHost {
                Some(PersistedRtHost::default())
            } else {
                None
            },
            measure: if snapshot.request.kind == CalJobKind::SinglePointMeasure {
                Some(PersistedMeasure::default())
            } else {
                None
            },
            solve: if snapshot.request.kind == CalJobKind::CalibrationSolve {
                Some(PersistedSolve::default())
            } else {
                None
            },
        }
    }
}

// ---------------------------------------------------------------------------
// 服务
// ---------------------------------------------------------------------------

/// 校准后端的执行模式（C3b1：离线 job 保持现状，rt-host 真实测量按环境选择）。
#[derive(Debug, Clone)]
enum BackendMode {
    /// 离线 job backend（默认；auto 探测失败时降级到这里并带真实原因）。
    Offline {
        /// 降级原因（正常 offline 为 None）。
        degraded: Option<String>,
    },
    /// rt-host 真实测量模式（离线 job 仍可用；single_point_rt_host 走 rt-host 控制通道）。
    RtHost {
        /// 控制通道客户端。
        link: Arc<HostLink>,
        /// 轮询/超时配置。
        config: RtHostJobConfig,
        /// 当前不可用的稳定原因（None = 可用）。
        unavailable: Option<String>,
    },
}

/// KHAEN_CAL_BACKEND 的请求值（main 已单独处理 off/0）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestedBackend {
    /// 只跑离线 job（默认）。
    Offline,
    /// 显式 rt-host 真实测量。
    RtHost,
    /// 探测 rt-host；不可用则降级 offline 并如实说明原因。
    Auto,
}

/// 解析 KHAEN_CAL_BACKEND（纯函数，测试不读进程环境；未知值 fail-closed）。
fn parse_backend_mode(value: Option<&str>) -> Result<RequestedBackend, String> {
    match value.map(str::trim) {
        None | Some("") => Ok(RequestedBackend::Offline),
        Some(value) if value.eq_ignore_ascii_case("offline") => Ok(RequestedBackend::Offline),
        Some(value) if value.eq_ignore_ascii_case("rt-host") || value.eq_ignore_ascii_case("rt_host") => {
            Ok(RequestedBackend::RtHost)
        }
        Some(value) if value.eq_ignore_ascii_case("auto") => Ok(RequestedBackend::Auto),
        Some("off") | Some("0") => Err(
            "KHAEN_CAL_BACKEND=off: the calibration job backend is disabled by configuration"
                .to_string(),
        ),
        Some(value) => Err(format!(
            "invalid {BACKEND_ENV} value {value:?}: expected \"offline\" (default), \"rt-host\" or \"auto\" (\"off\" disables calibration in main)"
        )),
    }
}

/// 按环境变量构造 rt-host 控制通道客户端（与 daemon 主 host link 同配置；
/// backend 在 main 构造服务时只建一个实例，不参与 REST handler 的 host link）。
fn host_link_from_env() -> Result<Arc<HostLink>, String> {
    let config = HostLinkConfig::from_env().map_err(|error| {
        format!("cannot build the rt-host control link for the calibration backend: {error}")
    })?;
    Ok(HostLink::new(config))
}

/// 构造 rt-host 模式（目标不是 rt-host 时保留服务但标记不可用，离线 job 不受影响）。
fn rt_host_mode(link: Arc<HostLink>, config: RtHostJobConfig) -> BackendMode {
    let unavailable = if link.target() == Target::RtHost {
        None
    } else {
        Some(format!(
            "host link target is {}: single_point_rt_host jobs need the rt-host control channel (KHAEN_RT_TARGET=rt-host); offline single_point_offline jobs are unaffected",
            link.target().as_str()
        ))
    };
    BackendMode::RtHost {
        link,
        config,
        unavailable,
    }
}

/// auto 模式的启动探测：只读 cal_status（不切模式、不出声、不测量）。
fn probe_rt_host(link: &Arc<HostLink>) -> Result<(), String> {
    if link.target() != Target::RtHost {
        return Err(format!(
            "host link target is {} (not rt-host)",
            link.target().as_str()
        ));
    }
    match link.call(serde_json::json!({ "op": "cal_status" })) {
        Ok(crate::host_link::WireReply::Success(_)) => Ok(()),
        Ok(crate::host_link::WireReply::Failure { code, message, .. }) => {
            Err(format!("rt-host rejected cal_status ({code}): {message}"))
        }
        Err(error) => Err(error.message),
    }
}

/// measure-only job 的运行配置（D-038：工程根 + 测量工具；选择失败时带稳定原因）。
struct MeasureSetup {
    /// 工程根（`<state>/projects`）。
    projects_root: PathBuf,
    /// 默认工程 id（`KHAEN_CAL_MEASURE_PROJECT`）。
    default_project: String,
    /// 测量工具适配器（`KHAEN_CAL_MEASURE_TOOL` 选择；None = 不可用）。
    tool: Option<Arc<dyn MeasureTool>>,
    /// 不可用原因（None = 可用）。
    unavailable: Option<String>,
}

impl MeasureSetup {
    /// 从环境变量构造（工具选择非法时只标记不可用，不让整个后端起不来）。
    fn from_env(projects_root: PathBuf) -> Self {
        let default_project = super::measure_job::default_project_from_env();
        match tool_from_env() {
            Ok(tool) => Self {
                projects_root,
                default_project,
                tool: Some(tool),
                unavailable: None,
            },
            Err(reason) => Self {
                projects_root,
                default_project,
                tool: None,
                unavailable: Some(format!(
                    "the measurement tool for single_point_measure jobs is not usable: {reason}"
                )),
            },
        }
    }

    /// 注入测试工具（不读环境）。
    fn with_tool(projects_root: PathBuf, tool: Arc<dyn MeasureTool>) -> Self {
        Self {
            projects_root,
            default_project: super::measure_job::default_project_from_env(),
            tool: Some(tool),
            unavailable: None,
        }
    }

    /// 可用于创建 measure job 的配置；不可用时给稳定原因。
    ///
    /// `mic_profile` 由调用方传入 daemon 手里**已有的**那个 [`MicProfileStore`]（与 REST 层
    /// 同一个实例/状态目录，T366b）：measure job 的采集设备只认它，不从工程根推导状态目录。
    fn config(&self, mic_profile: &MicProfileStore) -> Result<MeasureJobConfig, String> {
        if let Some(reason) = &self.unavailable {
            return Err(reason.clone());
        }
        let tool = self.tool.clone().ok_or_else(|| {
            "single_point_measure jobs are not wired to a measurement tool in this daemon configuration".to_string()
        })?;
        Ok(MeasureJobConfig {
            projects_root: self.projects_root.clone(),
            default_project: self.default_project.clone(),
            tool,
            mic_profile: mic_profile.clone(),
        })
    }
}

/// 生产校准服务：JobManager + 离线/rt-host backend + daemon 审计索引。
pub struct JobManagerCalibration {
    manager: JobManager,
    uploads: UploadStore,
    artifacts_root: PathBuf,
    index_path: PathBuf,
    /// daemon 状态目录（solve job 的组派生要读 audio-profile.json / model.json；backend 不持有
    /// `DaemonState`，判据与 REST 共用 `targets::groups_from_state_dir`）。
    state_dir: PathBuf,
    jobs: Mutex<BTreeMap<u64, PersistedJob>>,
    sink: Mutex<Option<Arc<dyn JobSink>>>,
    /// 后端执行模式（offline / rt-host）。
    mode: BackendMode,
    /// MicProfile 存储（真实测量创建期与 stage 内读取；与 REST 层同一个状态目录）。
    mic: MicProfileStore,
    /// measure-only job 的工程根与测量工具（D-038）。
    measure: MeasureSetup,
}

impl std::fmt::Debug for JobManagerCalibration {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let jobs = self.lock();
        let mode = match &self.mode {
            BackendMode::Offline { degraded } => {
                format!("offline(degraded={})", degraded.is_some())
            }
            BackendMode::RtHost { unavailable, .. } => {
                format!("rt-host(unavailable={})", unavailable.is_some())
            }
        };
        formatter
            .debug_struct("JobManagerCalibration")
            .field("artifacts_root", &self.artifacts_root)
            .field("index_path", &self.index_path)
            .field("jobs", &jobs.len())
            .field("mode", &mode)
            .field(
                "measure_tool",
                &self
                    .measure
                    .tool
                    .as_ref()
                    .map(|tool| tool.name().to_string())
                    .unwrap_or_else(|| format!("unavailable: {:?}", self.measure.unavailable)),
            )
            .finish()
    }
}

impl JobManagerCalibration {
    /// 在 daemon 状态目录下创建生产后端（按 KHAEN_CAL_BACKEND 选择 offline/rt-host/auto）。
    ///
    /// 语义（C3b1）：
    /// - 未设置/空/offline：离线 job backend（与既有行为一致）；
    /// - rt-host：真实测量模式；控制通道按 KHAEN_RT_TARGET/KHAEN_RT_SOCKET/KHAEN_RT_TIMEOUT_MS
    ///   构造（与 daemon 主 host link 同一组配置，进程内是同一 socket 的独立短连接客户端）；
    /// - auto：先做一次只读 cal_status 探测；成功进入 rt-host 模式，失败降级离线并把真实原因
    ///   写进 /api/status 的 calibration.reason 与 single_point_rt_host 创建错误里（不静默）。
    ///
    /// 失败（目录不可写/索引损坏/环境值非法）由调用方如实降级为 not_wired + 真实原因。
    pub fn new(state_dir: &Path) -> Result<Self, String> {
        let mode_value = std::env::var(BACKEND_ENV).ok();
        Self::new_with_mode(state_dir, mode_value.as_deref(), None, None)
    }

    /// 测试/嵌入用：显式注入 rt-host 控制通道（不读环境、不做 auto 探测）。
    ///
    /// 注入的 link 目标不是 rt-host 时仍会构造成功，但 single_point_rt_host 创建如实 503。
    /// 测量工具仍按环境选择（生产口径），测试要固定工具请用 [`Self::new_with_measure_tool`]。
    pub fn new_with_rt_host(
        state_dir: &Path,
        link: Arc<HostLink>,
        config: RtHostJobConfig,
    ) -> Result<Self, String> {
        Self::new_with_mode(state_dir, Some("rt-host"), Some((link, config)), None)
    }

    /// 测试/嵌入用：注入 measure-only job 的测量工具（不读 `KHAEN_CAL_MEASURE_TOOL`）。
    ///
    /// 后端模式保持 offline（测量不再经过 rt-host，与 KHAEN_CAL_BACKEND 无关）。
    pub fn new_with_measure_tool(
        state_dir: &Path,
        tool: Arc<dyn MeasureTool>,
    ) -> Result<Self, String> {
        Self::new_with_mode(state_dir, Some("offline"), None, Some(tool))
    }

    fn new_with_mode(
        state_dir: &Path,
        mode_value: Option<&str>,
        injected: Option<(Arc<HostLink>, RtHostJobConfig)>,
        injected_measure_tool: Option<Arc<dyn MeasureTool>>,
    ) -> Result<Self, String> {
        let requested = parse_backend_mode(mode_value)?;
        let mode = match requested {
            RequestedBackend::Offline => BackendMode::Offline { degraded: None },
            RequestedBackend::RtHost => {
                let (link, config) = match injected {
                    Some(injected) => injected,
                    None => (host_link_from_env()?, RtHostJobConfig::default()),
                };
                rt_host_mode(link, config)
            }
            RequestedBackend::Auto => {
                let (link, config) = match injected {
                    Some(injected) => injected,
                    None => (host_link_from_env()?, RtHostJobConfig::default()),
                };
                match probe_rt_host(&link) {
                    Ok(()) => rt_host_mode(link, config),
                    Err(reason) => BackendMode::Offline {
                        degraded: Some(format!(
                            "{BACKEND_ENV}=auto degraded to the offline job backend: the rt-host calibration probe failed: {reason}"
                        )),
                    },
                }
            }
        };
        let base = state_dir.join(BACKEND_DIR);
        fs::create_dir_all(&base)
            .map_err(|error| format!("create calibration state dir {}: {error}", base.display()))?;
        let artifacts_root = base.join(ARTIFACTS_DIR);
        let index_path = base.join(INDEX_FILE);
        let checkpoint_path = base.join(CHECKPOINT_FILE);
        let config = JobManagerConfig {
            artifacts_root: artifacts_root.clone(),
            checkpoint_path: Some(checkpoint_path),
            apply_confirm_timeout: None,
        };
        let safety: Arc<dyn SafeOutputController> = match &mode {
            BackendMode::Offline { .. } => Arc::new(OfflineJobSafety),
            // rt-host 模式：设备 owner 在 rt-host 侧，由 cal_enter/cal_leave 交接；本端
            // acquire/release 只记录"远端已交接"，不打开任何本地设备。
            BackendMode::RtHost { .. } => Arc::new(RemoteCalibrationSafety),
        };
        let manager = JobManager::new(config, safety)
            .map_err(|error| format!("create calibration job manager: {error}"))?;
        let jobs = load_index(&index_path)?;
        let projects_root = state_dir.join(PROJECTS_DIR);
        let measure = match injected_measure_tool {
            Some(tool) => MeasureSetup::with_tool(projects_root, tool),
            None => MeasureSetup::from_env(projects_root),
        };
        let service = Self {
            manager,
            uploads: UploadStore::new(state_dir),
            artifacts_root,
            index_path,
            state_dir: state_dir.to_path_buf(),
            jobs: Mutex::new(jobs),
            sink: Mutex::new(None),
            mode,
            mic: MicProfileStore::new(state_dir),
            measure,
        };
        service.recover_pending()?;
        Ok(service)
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<u64, PersistedJob>> {
        self.jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn sink(&self) -> Option<Arc<dyn JobSink>> {
        self.sink
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 推一个 job 事件给 daemon（Telemetry 用；sink 未注入时静默跳过）。
    fn emit(&self, job_id: &str, state: JobState, verdict: Option<String>) {
        if let Some(sink) = self.sink() {
            sink.job_event(super::service::JobEvent {
                job_id: job_id.to_string(),
                state,
                verdict,
                at: Some(now_rfc3339()),
            });
        }
    }

    /// 原子写审计索引。
    fn persist(&self) -> Result<(), String> {
        let bytes = {
            let jobs = self.lock();
            let index = PersistedIndex {
                schema: INDEX_SCHEMA.to_string(),
                jobs: jobs.values().cloned().collect(),
            };
            serde_json::to_vec_pretty(&index)
                .map_err(|error| format!("serialize calibration job index: {error}"))?
        };
        store::write_atomic(&self.index_path, &bytes, 0o600).map_err(|error| {
            format!(
                "write calibration job index {}: {error}",
                self.index_path.display()
            )
        })
    }

    /// 从 JobManager 快照刷新索引。返回是否有 job 数据变化（用于事件推送）。
    fn sync(&self) -> bool {
        let Some(snapshot) = self.manager.snapshot() else {
            return false;
        };
        let id = snapshot.job_id.0;
        let (mut changed, transition) = {
            let mut jobs = self.lock();
            let entry = jobs
                .entry(id)
                .or_insert_with(|| PersistedJob::from_snapshot(&snapshot));
            let old_state = entry.state.clone();
            let changed = apply_snapshot(
                &self.artifacts_root,
                &self.measure.projects_root,
                entry,
                &snapshot,
            );
            let transition = if entry.state != old_state {
                JobState::parse(&entry.state)
            } else {
                None
            };
            (changed, transition)
        };
        // 竞态：JobManager 先把状态置 Complete、再落 artifacts.manifest.json；首个读到的
        // 终态快照可能还没有 manifest。这里等待（最多 ~10s；并行跑整个 workspace 时
        // worker 可能被 CPU 调度推迟，2s 仍不够）并补登一次，保证 REST 第一次看到终态时
        // 审计产物完整（不伪造：等不到就是没有）。
        //
        // 注意判据是"job 是否已登记 manifest"，不是"manifest 文件是否存在"：
        // apply_snapshot 里的 fs::read 可能恰好落在 manifest 原子 rename 的前一刻而失败，
        // 此时文件已存在但登记为空；若按文件存在跳过等待，终态记录就会永久缺 bundle 的
        // sha256（CI 偶发 offline_pipeline 失败的根因）。
        if snapshot.state.is_terminal() && !self.manifest_registered(id) {
            for _ in 0..5000 {
                std::thread::sleep(Duration::from_millis(2));
                if self.manifest_present(id) {
                    break;
                }
            }
            if self.manifest_present(id) {
                let mut jobs = self.lock();
                if let Some(entry) = jobs.get_mut(&id) {
                    if collect_artifacts(&self.artifacts_root, entry, &snapshot) {
                        changed = true;
                    }
                }
            }
        }
        if changed {
            if let Err(error) = self.persist() {
                eprintln!("khaen-daemon: calibration job index: {error}");
            }
        }
        if let Some(state) = transition {
            self.emit(&snapshot.job_id.to_string(), state, None);
        }
        changed
    }

    /// job 的产物登记里是否已经有 manifest（判据见 sync 的竞态注释）。
    fn manifest_registered(&self, id: u64) -> bool {
        self.lock().get(&id).is_some_and(|job| {
            job.artifacts
                .iter()
                .any(|artifact| artifact.name == ARTIFACT_MANIFEST_FILE_NAME)
        })
    }

    /// 启动时恢复 pending checkpoint（daemon 重启中断的 job）。
    ///
    /// 能恢复就恢复（输入都落盘：上传内容寻址 + 方案 ABI）；不能恢复就 abandon 成 failed
    /// 并带真实原因——绝不假装 job 还在跑。
    fn recover_pending(&self) -> Result<(), String> {
        let Some(pending) = self.manager.pending_resume() else {
            return Ok(());
        };
        if pending.request.kind == CalJobKind::SinglePointRtHost {
            return self.abandon_rt_host_pending(&pending);
        }
        if pending.request.kind == CalJobKind::SinglePointMeasure {
            return self.abandon_measure_pending(&pending);
        }
        if pending.request.kind == CalJobKind::CalibrationSolve {
            return self.abandon_solve_pending(&pending);
        }
        let id = pending.job_id.0;
        let inputs = self.lock().get(&id).and_then(|job| job.inputs.clone());
        let resume = match inputs {
            Some(inputs) => match self.build_offline_config(&inputs) {
                Ok(config) => self
                    .manager
                    .resume(Box::new(OfflineJobBackend::new(config)))
                    .map_err(|error| format!("resume: {error}")),
                Err(error) => Err(format!(
                    "cannot rebuild offline job inputs: {}",
                    error.message()
                )),
            },
            None => Err(
                "the persisted job index has no inputs for this job (index missing or corrupt)"
                    .to_string(),
            ),
        };
        match resume {
            Ok(job_id) => {
                self.sync();
                eprintln!(
                    "khaen-daemon: calibration job {} resumed from checkpoint after restart",
                    job_id
                );
                Ok(())
            }
            Err(reason) => {
                let abandon_reason = format!(
                    "daemon restarted while calibration job {} was running and it cannot be resumed: {reason}",
                    pending.job_id
                );
                match self.manager.abandon(&abandon_reason) {
                    Ok(snapshot) => {
                        self.sync();
                        let _ = self.persist();
                        eprintln!(
                            "khaen-daemon: calibration job {} abandoned after restart: {abandon_reason}",
                            snapshot.job_id
                        );
                        Ok(())
                    }
                    Err(error) => Err(format!(
                        "calibration job {} is stuck in a pending checkpoint (resume failed: {reason}; abandon failed: {error})",
                        pending.job_id
                    )),
                }
            }
        }
    }

    /// 重启时 rt-host 测量 job 的处置：**不恢复**（rt-host 会话状态在内存里，重跑会二次
    /// cal_enter/cal_measure 并可能冲突），安全优先地尽力 cal_leave 后 abandon，如实带原因。
    fn abandon_rt_host_pending(&self, pending: &JobSnapshot) -> Result<(), String> {
        let leave_note = match &self.mode {
            BackendMode::RtHost {
                link, unavailable, ..
            } => {
                if let Some(reason) = unavailable {
                    Some(format!(
                        "the rt-host control channel is unavailable: {reason}"
                    ))
                } else {
                    match link.call(serde_json::json!({ "op": "cal_leave" })) {
                        Ok(crate::host_link::WireReply::Success(_)) => None,
                        Ok(crate::host_link::WireReply::Failure { code, message, .. }) => {
                            Some(format!("cal_leave was rejected ({code}): {message}"))
                        }
                        Err(error) => Some(format!("cal_leave link error: {}", error.message)),
                    }
                }
            }
            BackendMode::Offline { .. } => Some(
                "the calibration backend is not in rt-host mode, so no cal_leave was attempted"
                    .to_string(),
            ),
        };
        let reason = format!(
            "daemon restarted while rt-host measurement job {} was running: rt-host measurement sessions live in rt-host memory and are not resumable across daemon restarts, so the job is abandoned without reporting a measurement{}",
            pending.job_id,
            leave_note
                .map(|note| format!(" (cal_leave attempt: {note})"))
                .unwrap_or_default()
        );
        match self.manager.abandon(&reason) {
            Ok(snapshot) => {
                self.sync();
                let _ = self.persist();
                eprintln!(
                    "khaen-daemon: calibration job {} abandoned after restart (rt-host measurement job): {reason}",
                    snapshot.job_id
                );
                Ok(())
            }
            Err(error) => Err(format!(
                "calibration job {} is stuck in a pending rt-host checkpoint (abandon failed: {error})",
                pending.job_id
            )),
        }
    }

    /// 重启时 measure-only job 的处置：**不恢复**（测量工具在 daemon 进程外独占设备，
    /// 它的输出没有 checkpoint；重跑会在未知设备状态下再播扫频），安全优先地 abandon 并
    /// 如实带原因。这里不发任何 rt-host 控制 op（D-038：rt-host 不知道校准存在）。
    fn abandon_measure_pending(&self, pending: &JobSnapshot) -> Result<(), String> {
        let reason = format!(
            "daemon restarted while measure-only job {} was running: the measurement tool owns the audio device outside this process and its output is not checkpointed, so the job is abandoned without reporting a measurement (re-run it; check that rt-host was started again)",
            pending.job_id
        );
        match self.manager.abandon(&reason) {
            Ok(snapshot) => {
                self.sync();
                let _ = self.persist();
                eprintln!(
                    "khaen-daemon: calibration job {} abandoned after restart (measure-only job): {reason}",
                    snapshot.job_id
                );
                Ok(())
            }
            Err(error) => Err(format!(
                "calibration job {} is stuck in a pending measure-only checkpoint (abandon failed: {error})",
                pending.job_id
            )),
        }
    }

    /// 重启时 solve job 的处置：**不恢复**（它的输入是工程目录里的测量/分析与曲线，
    /// 同一条请求重提即可；daemon 不为一个只读工程目录的确定性通过保留半程状态）。
    ///
    /// 诚实性：abandon 带真实原因（不是"已完成"），job 终态是 failed，错误码
    /// `DAEMON_RESTART` 由 JobManager 的 abandon 写入，不伪造求解结果。
    fn abandon_solve_pending(&self, pending: &JobSnapshot) -> Result<(), String> {
        let reason = format!(
            "daemon restarted while solve job {} was running: the solve job is a deterministic pass over the project measurement/analysis files and the group target curves, so it is not resumed automatically (re-submit the same request; nothing was applied and no plan was written unless bundle had already completed)",
            pending.job_id
        );
        match self.manager.abandon(&reason) {
            Ok(snapshot) => {
                self.sync();
                let _ = self.persist();
                eprintln!(
                    "khaen-daemon: calibration job {} abandoned after restart (solve job): {reason}",
                    snapshot.job_id
                );
                Ok(())
            }
            Err(error) => Err(format!(
                "calibration job {} is stuck in a pending solve checkpoint (abandon failed: {error})",
                pending.job_id
            )),
        }
    }

    /// 上传 sha -> 真实上传记录（baseline/applied/plan 三个上传必须都存在）。
    fn job_upload(
        &self,
        upload_id: &str,
        field: &str,
    ) -> Result<store::UploadRecord, CalibrationError> {
        self.uploads.lookup(upload_id)?.ok_or_else(|| {
            CalibrationError::upload_not_found(upload_id)
                .with_detail("field", serde_json::json!(field))
        })
    }

    /// 构造离线 backend 配置（路径只用于读输入，不写进确定性证据）。
    fn build_offline_config(
        &self,
        inputs: &JobInputs,
    ) -> Result<OfflineJobConfig, CalibrationError> {
        let plan = self.job_upload(&inputs.plan_sha, "inputs.plan_sha")?;
        let baseline = self.job_upload(&inputs.baseline_upload_id, "inputs.baseline_upload_id")?;
        let applied = self.job_upload(&inputs.applied_upload_id, "inputs.applied_upload_id")?;
        let mut config = OfflineJobConfig::new(baseline.path, applied.path);
        config.plan_bin = Some(plan.path);
        config.design_json = None;
        config.point = DEFAULT_POINT.to_string();
        config.lane = DEFAULT_LANE;
        config.centers_hz = inputs.centers_hz.clone();
        config.tolerance_db = inputs.tolerance_db;
        config.min_compared_bands = inputs.min_bands as usize;
        config.window_len = 0;
        Ok(config)
    }

    /// 构造 JobRequest（离线 job 不出声：audible_sweep_authorized=false 是诚实标注）。
    fn build_request(&self, inputs: &JobInputs, sample_rate: u32) -> JobRequest {
        JobRequest {
            kind: CalJobKind::SinglePointOffline,
            label: format!(
                "offline single-point job for plan {}",
                short_sha(&inputs.plan_sha)
            ),
            layout: "single_point".to_string(),
            sample_rate,
            design_points: 1,
            holdout_points: 1,
            repeats: 1,
            drive_level_dbfs: -30.0,
            audible_sweep_authorized: false,
            auto_apply: false,
            expected_applied_version: None,
            inputs: vec![
                InputHash {
                    name: "plan".to_string(),
                    sha256: inputs.plan_sha.clone(),
                },
                InputHash {
                    name: "baseline".to_string(),
                    sha256: inputs.baseline_upload_id.clone(),
                },
                InputHash {
                    name: "applied".to_string(),
                    sha256: inputs.applied_upload_id.clone(),
                },
            ],
        }
    }

    /// 读方案上传并解码（start 阶段先验证「上传的确实是 ABI v3 方案」）。
    fn decode_uploaded_plan(
        &self,
        plan_sha: &str,
    ) -> Result<(store::UploadRecord, Plan), CalibrationError> {
        let record = self.job_upload(plan_sha, "inputs.plan_sha")?;
        let bytes = fs::read(&record.path).map_err(|error| {
            CalibrationError::internal(format!(
                "read uploaded plan {}: {error}",
                record.path.display()
            ))
        })?;
        let plan = Plan::decode(&bytes).map_err(|error| {
            CalibrationError::invalid_request(
                "inputs.plan_sha",
                format!("uploaded plan is not a valid khaen plan ABI v3 file: {error}"),
            )
        })?;
        Ok((record, plan))
    }

    fn job_dir(&self, id: u64) -> PathBuf {
        job_dir(&self.artifacts_root, id)
    }

    /// artifacts.manifest.json 是否已落盘（终态审计完整性用）。
    fn manifest_present(&self, id: u64) -> bool {
        self.job_dir(id).join(ARTIFACT_MANIFEST_FILE_NAME).is_file()
    }

    /// 解析 REST 的 job id（job-NNNN），非法即 404（不泄露内部格式错误细节）。
    fn parse_job_id(job_id: &str) -> Result<u64, CalibrationError> {
        job_id
            .strip_prefix(JOB_PREFIX)
            .and_then(|rest| rest.parse::<u64>().ok())
            .ok_or_else(|| CalibrationError::job_not_found(job_id))
    }

    /// 当前索引里的 job（不触发 sync；调用方负责先 sync）。
    fn require_job(&self, job_id: &str) -> Result<PersistedJob, CalibrationError> {
        let id = Self::parse_job_id(job_id)?;
        self.lock()
            .get(&id)
            .cloned()
            .ok_or_else(|| CalibrationError::job_not_found(job_id))
    }

    fn record(&self, job: &PersistedJob) -> JobRecord {
        let state = JobState::parse(&job.state).unwrap_or(JobState::Failed);
        let rt_host = job.rt_host.as_ref();
        let mut reasons = BTreeMap::new();
        if job.kind == JOB_KIND_SINGLE_POINT_RT_HOST {
            reasons.insert(
                "inputs".to_string(),
                "rt-host measurement jobs do not take uploaded recordings: their session inputs (audible/channels/level_dbfs) are echoed as inputs_rt_host; playback/decision evidence lives in measurement.json/quality.json/report.json".to_string(),
            );
            reasons.insert(
                "result".to_string(),
                "this job records a real rt-host measurement, a predicted-only design (design.json) and a verified plan (plan/plan.bin + compile/compile-report.json, verdict PREDICTED_ONLY); it does not run a closed-loop comparison and never applies the plan (applying is a separate user-driven two-phase prepare/commit operation), so result stays null and no PASS is reported".to_string(),
            );
            reasons.insert(
                "plan".to_string(),
                match &job.plan {
                    Some(plan) => format!(
                        "the job compiled and verified plan/plan.bin (sha256 {}, graph_id {}): the daemon re-read the bytes rt-host cal_solve wrote and checked sha256/KHAENPLN/ABI v3. The plan is not applied by the job; call POST /api/calibration/jobs/{{id}}/apply with stage=prepare then stage=commit to apply it explicitly",
                        plan.sha256, plan.graph_id
                    ),
                    None => "the job has no compile/compile-report.json plan record; apply is unavailable for this job".to_string(),
                },
            );
            if job.verdict.is_none() {
                reasons.insert(
                    "verdict".to_string(),
                    "the rt-host cal_status reply carried no quality/verdict object, so no PASS is reported (quality.json records available:false with the reason); the design verdict PREDICTED_ONLY is not a PASS and no remeasure/holdout verification was run".to_string(),
                );
            }
        } else if job.kind == JOB_KIND_SINGLE_POINT_MEASURE {
            reasons.insert(
                "inputs".to_string(),
                "measure-only jobs take no uploaded recordings and no rt-host session inputs: their project/channels/level_dbfs/sample_rate_hz are echoed as inputs_measure".to_string(),
            );
            reasons.insert(
                "result".to_string(),
                "a measure-only job has no closed-loop comparison result: it records captured WAV bytes + sha256 into the project directory (projects/<id>/measurement/) and only indexes/verifies them; the job's evidence is capture-index.json + report.json".to_string(),
            );
            reasons.insert(
                "plan".to_string(),
                "the measure-only job never solves or compiles: no plan.bin/compile-report.json/design.json exists for it; targets/solution/plan are later project stages".to_string(),
            );
            if job.verdict.is_none() {
                reasons.insert(
                    "verdict".to_string(),
                    format!(
                        "job is {}: a measure-only job never reports a PASS (no closed-loop quality gate, no design); the captured WAV files are sealed by the project manifest.sha256",
                        state.as_str()
                    ),
                );
            }
        } else if job.kind == JOB_KIND_CALIBRATION_SOLVE {
            reasons.insert(
                "inputs".to_string(),
                "solve jobs take no uploaded recordings and no rt-host session inputs: project/group_curves/stimulus/block_size/channels/fir are echoed as inputs_solve".to_string(),
            );
            reasons.insert(
                "result".to_string(),
                format!(
                    "job is {}: a solve job has no closed-loop comparison result. It solves a PEQ design (plus optional T403 per-lane FIR when inputs.fir is given) from the project measurement + the per-group target curves and compiles it into projects/<project>/plan/plan.bin (ABI v3, or v4 with post_fir), recording projects/<project>/solution/solution.json; the job's own evidence is report.json. The verdict is PREDICTED_ONLY (fit residual (+ designer gate) + admission budget), not a measured PASS",
                    state.as_str()
                ),
            );
            reasons.insert(
                "plan".to_string(),
                match job.solve.as_ref() {
                    Some(meta)
                        if meta.plan_sha256.is_some() && meta.plan_graph_id.is_some() =>
                    {
                        format!(
                            "the project plan is projects/{}/plan/plan.bin (sha256 {}, graph_id {}): it was compiled by the solve step and re-decoded by the bundle stage (ABI v3, or v4 when the solve included T403 post_fir). The job itself never applies it: applying is a separate explicit two-phase control-plane operation (POST /api/calibration/jobs/{{id}}/apply with stage=prepare then stage=commit), and the daemon re-verifies solution.json / the project manifest.sha256 / the plan bytes against this job's report before it hands the plan to the control plane",
                            meta.project.as_deref().unwrap_or("?"),
                            meta.plan_sha256.as_deref().unwrap_or("?"),
                            meta.plan_graph_id.as_deref().unwrap_or("?")
                        )
                    }
                    _ => "the job has no bundled solution/plan record yet (solve_g/bundle have not completed); apply is unavailable for this job".to_string(),
                },
            );
            if job.verdict.is_none() {
                reasons.insert(
                    "verdict".to_string(),
                    format!(
                        "job is {}: a solve job never reports a measured PASS: the design verdict is PREDICTED_ONLY (fit residual + admission budget) and no remeasure/holdout verification exists in this chain",
                        state.as_str()
                    ),
                );
            }
        } else if job.result.is_some() {
            reasons.insert(
                "result.design".to_string(),
                "offline single-point jobs do not run host admission in the job backend: the plan is decoded/re-encoded and compared with the measured recordings, so design.residual/admission are null instead of invented".to_string(),
            );
        }
        if job.inputs.is_none()
            && job.kind != JOB_KIND_SINGLE_POINT_RT_HOST
            && job.kind != JOB_KIND_SINGLE_POINT_MEASURE
            && job.kind != JOB_KIND_CALIBRATION_SOLVE
        {
            reasons.insert(
                "inputs".to_string(),
                "the daemon job index did not have the inputs for this job (recovered from a JobManager checkpoint or a corrupt index); replay the job request to recover them".to_string(),
            );
        }
        JobRecord {
            job_id: job.job_id.clone(),
            kind: job.kind.clone(),
            state,
            // T390：运行中 `active_step` 由 JobManager 快照的 active stage 直接刷新；终态
            // JobManager 会清空快照的 stage，这里用「最后一个进入过的阶段」补位（与 steps
            // 同一套冻结阶段名），不再让 REST 的 `step` 在结束时恒为 null。
            active_step: job
                .active_step
                .clone()
                .or_else(|| last_entered_step_name(job, state)),
            verdict: job.verdict.clone(),
            created_at: Some(rfc3339(job.created_unix)),
            created_unix: Some(job.created_unix),
            started_at: job.started_unix.map(rfc3339),
            finished_at: job.finished_unix.map(rfc3339),
            updated_unix: Some(job.updated_unix),
            duration_ms: duration_ms(job.started_unix, job.finished_unix),
            progress: Some(job.progress),
            engine: rt_host
                .and_then(|meta| meta.engine.clone())
                .or_else(|| job.measure.as_ref().and_then(|meta| meta.tool.clone())),
            steps: derive_steps(job),
            artifacts: job
                .artifacts
                .iter()
                .map(|artifact| ArtifactInfo {
                    name: artifact.name.clone(),
                    sha256: artifact.sha256.clone(),
                    bytes: artifact.bytes,
                    content_type: None,
                })
                .collect(),
            inputs: job.inputs.clone(),
            result: job.result.clone(),
            error: job.error.clone(),
            apply: job.apply.clone(),
            reasons,
        }
    }

    fn summary(&self, job: &PersistedJob) -> JobSummary {
        let state = JobState::parse(&job.state).unwrap_or(JobState::Failed);
        JobSummary {
            job_id: job.job_id.clone(),
            kind: job.kind.clone(),
            state,
            verdict: job.verdict.clone(),
            created_at: Some(rfc3339(job.created_unix)),
            created_unix: Some(job.created_unix),
            started_at: job.started_unix.map(rfc3339),
            finished_at: job.finished_unix.map(rfc3339),
            updated_unix: Some(job.updated_unix),
            progress: Some(job.progress),
            duration_ms: duration_ms(job.started_unix, job.finished_unix),
            error: job.error.clone(),
            reason: Some(format!(
                "state is reported by the khaen-calibration JobManager ({})",
                job.state
            )),
        }
    }

    /// 读一个白名单产物（重算 sha256 与索引/manifest 比对，防篡改）。
    fn read_exposed_artifact(
        &self,
        job: &PersistedJob,
        name: &str,
    ) -> Result<Vec<u8>, CalibrationError> {
        let artifact = job
            .artifacts
            .iter()
            .find(|artifact| artifact.name == name)
            .ok_or_else(|| CalibrationError::artifact_not_found(&job.job_id, name))?;
        let id = Self::parse_job_id(&job.job_id)?;
        let path = self.job_dir(id).join(&artifact.relative_path);
        let bytes = fs::read(&path).map_err(|error| {
            CalibrationError::artifact_not_found(&job.job_id, name).with_detail(
                "reason",
                serde_json::json!(format!(
                    "artifact file {} is unreadable: {error}",
                    path.display()
                )),
            )
        })?;
        let actual = sha256_hex(&bytes);
        if !actual.eq_ignore_ascii_case(artifact.sha256.trim()) {
            return Err(CalibrationError::artifact_sha_mismatch(
                &job.job_id,
                name,
                artifact.sha256.trim(),
                &actual,
            ));
        }
        Ok(bytes)
    }

    /// 求解 job 的产物下载（M1-05）：只读该 job 的不可变 bundle（solves/<job_id>/），
    /// 逐项对账 bundle manifest（job_id / solution_sha256 / raw_plan_sha256 / snapshot_sha256 /
    /// manifest_sha256 / 每个 artifact sha256）后返回字节；**永不回退工程当前文件**。
    ///
    /// 失败语义：bundle/产物不存在 -> 404 artifact_not_found；摘要/身份不符 -> 409
    /// artifact_sha_mismatch（带 reason，绝不把改过的字节当产物发出去）。
    fn read_solve_artifact(
        &self,
        job: &PersistedJob,
        name: &str,
    ) -> Result<Vec<u8>, CalibrationError> {
        let Some(project) = job.solve.as_ref().and_then(|meta| meta.project.clone()) else {
            return Err(CalibrationError::artifact_not_found(&job.job_id, name).with_detail(
                "reason",
                serde_json::json!(
                    "the job index has no solve project id for this job (recovered from a checkpoint or a corrupt index), so the solve bundle cannot be located"
                ),
            ));
        };
        let project_dir = self.measure.projects_root.join(&project);
        match solution_bundle::read_bundle_artifact(&project_dir, &job.job_id, name) {
            Ok(bytes) => Ok(bytes),
            Err(error) if error.kind == solution_bundle::BundleErrorKind::NotFound => {
                Err(CalibrationError::artifact_not_found(&job.job_id, name)
                    .with_detail("reason", serde_json::json!(error.message)))
            }
            Err(error) => Err(CalibrationError::artifact_sha_mismatch(
                &job.job_id,
                name,
                "bundle manifest",
                &error.message,
            )
            .with_detail("reason", serde_json::json!(error.message))),
        }
    }

    /// 求解 job 的 apply 第一阶段（T38）：把工程目录里的方案接进既有两阶段控制面。
    ///
    /// 顺序（前两步是服务侧职责，后两步在 REST 层）：
    /// 1. job 必须 succeeded（调用方已查）；同一 job 已有应用回执 -> 409 `apply_already_applied`
    ///    （**不重复下发**，details.receipt 给既有回执）；
    /// 2. 工程目录的 solution.json / manifest.sha256 / plan.bin 与 job 报告四方对账
    ///    （[`verify_solve_plan`]）：任一项不符即 409 `E_SOLVE_PLAN_MISMATCH`，并把稳定码写进
    ///    job 的 `apply.error`（GET /jobs/{id} 可见）；文件缺失仍是既有的 `plan_unavailable`；
    /// 3. REST 层用返回的 plan 路径 + 已复核 sha256 走既有控制面 prepare -> commit；
    /// 4. commit 成功后 [`CalibrationService::apply_committed`] 回写回执。
    ///
    /// 这里**不调用控制面、不打开设备、不出声**：对账失败时连 prepare 都不会发出去。
    fn apply_solve(&self, job: &PersistedJob) -> Result<ApplyPlan, CalibrationError> {
        let job_id = job.job_id.as_str();
        if job.apply.state == ApplyState::Applied {
            return Err(CalibrationError::apply_already_applied(job_id, &job.apply));
        }
        let Some(meta) = job.solve.as_ref() else {
            return Err(self.record_apply_failure(
                job_id,
                CalibrationError::plan_unavailable(
                    job_id,
                    "the daemon job index has no solve record for this job (recovered from a JobManager checkpoint or a corrupt index), so the project plan cannot be located",
                ),
            ));
        };
        let Some(project) = meta.project.clone() else {
            return Err(self.record_apply_failure(
                job_id,
                CalibrationError::plan_unavailable(
                    job_id,
                    "the job index has no solve project id for this job (recovered from a JobManager checkpoint or a corrupt index), so the project plan cannot be located",
                ),
            ));
        };
        let project_dir = self.measure.projects_root.join(&project);
        let expected = SolvePlanExpectation {
            plan_sha256: meta.plan_sha256.clone(),
            plan_graph_id: meta.plan_graph_id.clone(),
            solution_sha256: meta.solution_sha256.clone(),
            manifest_sha256: meta.manifest_sha256.clone(),
        };
        // M1-05/M1-09 接线：新求解的产物只在 solves/<job_id>/ 的已封存 bundle。
        // 有该目录即严格走 bundle（缺失/篡改绝不回退读工程当前文件）；仅旧夹具没有 solves 记录时
        // 保留历史 verify_solve_plan 以覆盖旧 raw/rt-host 流程。
        let bundle_dir = solution_bundle::job_bundle_dir(&project_dir, job_id);
        if bundle_dir.exists() {
            let bundle_failure = |step: &str, message: String| {
                CalibrationError::new(
                    axum::http::StatusCode::CONFLICT,
                    "E_SOLVE_PLAN_MISMATCH",
                    format!(
                        "the solved plan of calibration job {job_id} was not applied: {message}"
                    ),
                )
                .with_detail("job_id", serde_json::json!(job_id))
                .with_detail("step", serde_json::json!(step))
            };
            let (manifest, _) = match solution_bundle::read_bundle_manifest(&project_dir, job_id) {
                Ok(found) => found,
                Err(error) if error.kind == solution_bundle::BundleErrorKind::NotFound => {
                    let failure = CalibrationError::plan_unavailable(job_id, error.message);
                    return Err(self.record_apply_failure(job_id, failure));
                }
                Err(error) => {
                    let failure = bundle_failure("bundle_manifest", error.message);
                    return Err(self.record_apply_failure(job_id, failure));
                }
            };
            let identities = [
                (
                    "solution_sha256",
                    &expected.solution_sha256,
                    &manifest.solution_sha256,
                ),
                (
                    "raw_plan_sha256",
                    &expected.plan_sha256,
                    &manifest.raw_plan_sha256,
                ),
                (
                    "raw_plan_graph_id",
                    &expected.plan_graph_id,
                    &manifest.raw_plan_graph_id,
                ),
                (
                    "sealed_manifest_sha256",
                    &expected.manifest_sha256,
                    &manifest.manifest_sha256,
                ),
            ];
            for (step, wanted, actual) in identities {
                if let Some(wanted) = wanted.as_deref() {
                    if wanted != actual {
                        let failure = bundle_failure(step, format!("job report/frozen identity {wanted} differs from the immutable bundle ({actual})"));
                        return Err(self.record_apply_failure(job_id, failure));
                    }
                }
            }
            // read_bundle_artifact 会对整份 manifest 的摘要/长度逐项复核；三件套必须全可读。
            for artifact_name in [
                "solution.json",
                "plan.bin",
                "manifest.sha256",
                "snapshot.json",
            ] {
                if let Err(error) =
                    solution_bundle::read_bundle_artifact(&project_dir, job_id, artifact_name)
                {
                    let failure = if error.kind == solution_bundle::BundleErrorKind::NotFound {
                        CalibrationError::plan_unavailable(job_id, error.message)
                    } else {
                        bundle_failure(artifact_name, error.message)
                    };
                    return Err(self.record_apply_failure(job_id, failure));
                }
            }
            self.clear_apply_failure(job_id);
            return Ok(ApplyPlan {
                job_id: job_id.to_string(),
                plan_path: bundle_dir.join("plan").join("plan.bin"),
                plan_sha256: manifest.raw_plan_sha256,
            });
        }
        let verified = match verify_solve_plan(&project_dir, job_id, &expected) {
            Ok(verified) => verified,
            Err(error) => return Err(self.record_apply_failure(job_id, error)),
        };
        // 对账通过：清掉上一次失败留痕（下一次 commit 若失败，REST 响应自己带码）。
        self.clear_apply_failure(job_id);
        Ok(ApplyPlan {
            job_id: job_id.to_string(),
            plan_path: verified.plan_path,
            plan_sha256: verified.plan_sha256,
        })
    }

    /// 把一次 apply 失败写进 job 的 `apply.error`（幂等；索引写失败只打日志，不改变返回值）。
    ///
    /// 为什么在服务侧记：失败码要能从 GET /jobs/{id} 看到，而 REST 层拿到的是 `CalibrationError`；
    /// 在这里记可以保证"检测到失败的地方"与"留下失败码的地方"是同一处，中间不会丢。
    fn record_apply_failure(&self, job_id: &str, error: CalibrationError) -> CalibrationError {
        let Ok(id) = Self::parse_job_id(job_id) else {
            return error;
        };
        let failed = JobError {
            code: error.code().to_string(),
            message: error.message().to_string(),
            // apply 对账失败是 REST 4xx 的同一份错误（details 走 M1 错误体），
            // job 的 apply.error 保持既有 {code,message} 形状（T382：不加细节，不改变契约）。
            details: None,
        };
        let changed = {
            let mut jobs = self.lock();
            match jobs.get_mut(&id) {
                Some(job) if job.apply.error.as_ref() != Some(&failed) => {
                    job.apply.error = Some(failed);
                    job.updated_unix = now_unix();
                    true
                }
                _ => false,
            }
        };
        if changed {
            if let Err(persist_error) = self.persist() {
                eprintln!("khaen-daemon: calibration job index: {persist_error}");
            }
        }
        error
    }

    /// 清掉 `apply.error`（对账重新通过；失败留痕只保留最近一次）。
    fn clear_apply_failure(&self, job_id: &str) {
        let Ok(id) = Self::parse_job_id(job_id) else {
            return;
        };
        let changed = {
            let mut jobs = self.lock();
            match jobs.get_mut(&id) {
                Some(job) if job.apply.error.is_some() => {
                    job.apply.error = None;
                    job.updated_unix = now_unix();
                    true
                }
                _ => false,
            }
        };
        if changed {
            if let Err(persist_error) = self.persist() {
                eprintln!("khaen-daemon: calibration job index: {persist_error}");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// CalibrationService 实现
// ---------------------------------------------------------------------------

impl CalibrationService for JobManagerCalibration {
    fn status(&self) -> Result<CalibrationStatus, CalibrationError> {
        self.sync();
        let jobs = self.lock();
        let active = jobs
            .values()
            .rev()
            .find(|job| {
                JobState::parse(&job.state)
                    .map(|state| !state.is_terminal())
                    .unwrap_or(true)
            })
            .map(|job| job.job_id.clone());
        let last = jobs.values().next_back();
        let (engine, reason) = match &self.mode {
            BackendMode::Offline { degraded } => (ENGINE_NAME, degraded.clone()),
            BackendMode::RtHost { unavailable, .. } => (RT_HOST_ENGINE_NAME, unavailable.clone()),
        };
        Ok(CalibrationStatus {
            wired: true,
            engine: Some(engine.to_string()),
            active_job: active,
            last_job_id: last.map(|job| job.job_id.clone()),
            last_verdict: last.and_then(|job| job.verdict.clone()),
            reason,
        })
    }

    fn start_rt_host_job(&self, inputs: &RtHostJobInputs) -> Result<JobRecord, CalibrationError> {
        // 创建期校验（不排队假 job）：
        // 1) 后端必须是 rt-host 模式且控制通道可用；否则 503 not_wired + 稳定 reason。
        let (link, config) = match &self.mode {
            BackendMode::Offline { degraded } => {
                let reason = degraded.clone().unwrap_or_else(|| {
                    "the calibration backend runs offline single-point jobs only; set KHAEN_CAL_BACKEND=rt-host (or auto) to enable real rt-host measurement jobs".to_string()
                });
                return Err(CalibrationError::not_wired(&reason));
            }
            BackendMode::RtHost {
                link,
                config,
                unavailable,
            } => {
                if let Some(reason) = unavailable {
                    return Err(CalibrationError::not_wired(reason));
                }
                (Arc::clone(link), config.clone())
            }
        };
        // 2) 真实测量必须有已保存的 MicProfile（409 mic_profile_missing，不排队）。
        let load = self.mic.load();
        let profile = match load.profile {
            Some(profile) => profile,
            None => {
                return Err(CalibrationError::mic_profile_missing(
                    load.reasons.join("; "),
                ))
            }
        };
        // 3) 会话输入兜底校验（API 层已校验；服务层不信任调用方）。
        validate_rt_host_inputs(inputs)?;
        self.sync();
        if let Some(pending) = self.manager.pending_resume() {
            return Err(CalibrationError::internal(format!(
                "a calibration job checkpoint is pending recovery ({}); restart the daemon to resume it before starting a new job",
                pending.job_id
            )));
        }
        if let Some(snapshot) = self.manager.snapshot() {
            if !snapshot.state.is_terminal() {
                return Err(CalibrationError::switch_busy(&snapshot.job_id.to_string()));
            }
        }
        let job_request = build_rt_host_request(inputs, &profile)?;
        let backend = RtHostJobBackend::new(link, self.mic.clone(), inputs.clone(), config);
        let job_id = self
            .manager
            .start(job_request, Box::new(backend))
            .map_err(start_error)?;
        let created_unix = now_unix();
        {
            let mut jobs = self.lock();
            jobs.insert(
                job_id.0,
                PersistedJob::rt_host_queued(job_id.to_string(), inputs.clone(), created_unix),
            );
        }
        if let Err(error) = self.persist() {
            eprintln!("khaen-daemon: calibration job index: {error}");
        }
        self.sync();
        self.emit(&job_id.to_string(), JobState::Queued, None);
        let record = self.require_job(&job_id.to_string())?;
        Ok(self.record(&record))
    }

    fn start_measure_job(&self, inputs: &MeasureJobInputs) -> Result<JobRecord, CalibrationError> {
        // 1) 测量工具必须可用（选择失败/没接线都给 503 not_wired + 真实原因，不排队假 job）。
        let config = self
            .measure
            .config(&self.mic)
            .map_err(|reason| CalibrationError::not_wired(&reason))?;
        // 1b) 采集设备必须来自有效 MicProfile；缺失/损坏时拒绝排队，绝不回落 worker 缺省设备。
        let mic_load = self.mic.load();
        if mic_load.profile.is_none() {
            return Err(CalibrationError::mic_profile_missing(
                mic_load.reasons.join("; "),
            ));
        }
        // 2) 输入校验（API 层已校验；服务层不信任调用方）。
        validate_measure_inputs(inputs)
            .map_err(|(field, reason)| CalibrationError::invalid_request(&field, reason))?;
        let project = resolve_project_id(inputs, &config.default_project)
            .map_err(|(field, reason)| CalibrationError::invalid_request(&field, reason))?;
        // 3) 单 job 互斥与 pending checkpoint（与离线/rt-host 路径同一规则）。
        self.sync();
        if let Some(pending) = self.manager.pending_resume() {
            return Err(CalibrationError::internal(format!(
                "a calibration job checkpoint is pending recovery ({}); restart the daemon to resume it before starting a new job",
                pending.job_id
            )));
        }
        if let Some(snapshot) = self.manager.snapshot() {
            if !snapshot.state.is_terminal() {
                return Err(CalibrationError::switch_busy(&snapshot.job_id.to_string()));
            }
        }
        let job_request = build_measure_request(inputs, &project)?;
        let backend = MeasureJobBackend::new(config, inputs.clone());
        let job_id = self
            .manager
            .start(job_request, Box::new(backend))
            .map_err(start_error)?;
        let created_unix = now_unix();
        {
            let mut jobs = self.lock();
            jobs.insert(
                job_id.0,
                PersistedJob::measure_queued(
                    job_id.to_string(),
                    project,
                    inputs.clone(),
                    created_unix,
                ),
            );
        }
        if let Err(error) = self.persist() {
            eprintln!("khaen-daemon: calibration job index: {error}");
        }
        self.sync();
        self.emit(&job_id.to_string(), JobState::Queued, None);
        let record = self.require_job(&job_id.to_string())?;
        Ok(self.record(&record))
    }

    fn start_solve_job(&self, inputs: &SolveJobInputs) -> Result<JobRecord, CalibrationError> {
        // 1) 输入形状 + 工程 id（API 层已校验；服务层不信任调用方）。默认工程与测量 job 同一条配置。
        let request =
            resolve_solve_request(inputs, &self.measure.default_project).map_err(|error| {
                CalibrationError::invalid_request("inputs", error.message().to_string())
            })?;
        // 方案宽度必须等于运行期引擎通道数（否则第 4 步 apply 会在控制面编译期被拒
        // `{stage} channel mismatch`）：客户端没给宽度时按 model.json 的 dac_channels 落定。
        let request = settle_plan_channels(request, runtime_plan_channels(&self.state_dir))
            .map_err(|error| {
                CalibrationError::invalid_request("inputs", error.message().to_string())
            })?;
        // 2) 单 job 互斥与 pending checkpoint（与离线/rt-host/measure 同一规则）。
        self.sync();
        if let Some(pending) = self.manager.pending_resume() {
            return Err(CalibrationError::internal(format!(
                "a calibration job checkpoint is pending recovery ({}); restart the daemon to resume it before starting a new job",
                pending.job_id
            )));
        }
        if let Some(snapshot) = self.manager.snapshot() {
            if !snapshot.state.is_terminal() {
                return Err(CalibrationError::switch_busy(&snapshot.job_id.to_string()));
            }
        }
        // 3) 受理临界区（同一 jobs 锁）：冻结输入 -> 启动 job -> 把冻结输入绑定到 job_id ->
        //    登记 job 记录。冻结必须在返回 202 之前真实落盘；worker 在 validate/solve 等待
        //    绑定完成（solve_frozen_job），求解阶段只读 solves/<job_id>/inputs/ 的冻结字节。
        let derivation = groups_from_state_dir(&self.state_dir);
        let job_request = build_solve_request(&request, &derivation)?;
        let config = SolveJobConfig {
            projects_root: self.measure.projects_root.clone(),
            default_project: self.measure.default_project.clone(),
            state_dir: self.state_dir.clone(),
        };
        let mut jobs = self.lock();
        let staged = prepare_solve_inputs(
            &self.measure.projects_root,
            &self.state_dir,
            &self.measure.default_project,
            inputs,
        )
        .map_err(|error| {
            CalibrationError::invalid_request(
                "inputs",
                format!(
                    "cannot freeze solve inputs ({} at {}): {}",
                    error.code(),
                    error.stage(),
                    error.message()
                ),
            )
        })?;
        let backend = SolveJobBackend::new(config, inputs.clone());
        let job_id = match self.manager.start(job_request, Box::new(backend)) {
            Ok(job_id) => job_id,
            Err(error) => {
                discard_staged_solve_inputs(&staged);
                return Err(start_error(error));
            }
        };
        if let Err(error) = bind_staged_solve_inputs(&staged, &job_id.to_string()) {
            discard_staged_solve_inputs(&staged);
            return Err(CalibrationError::internal(format!(
                "cannot bind frozen solve inputs to {job_id}: {} ({})",
                error.message(),
                error.code()
            )));
        }
        let created_unix = now_unix();
        jobs.insert(
            job_id.0,
            PersistedJob::solve_queued(
                job_id.to_string(),
                request.project.clone(),
                inputs.clone(),
                created_unix,
            ),
        );
        drop(jobs);
        if let Err(error) = self.persist() {
            eprintln!("khaen-daemon: calibration job index: {error}");
        }
        self.sync();
        self.emit(&job_id.to_string(), JobState::Queued, None);
        let record = self.require_job(&job_id.to_string())?;
        Ok(self.record(&record))
    }

    fn solve_inputs(&self, job_id: &str) -> Option<SolveJobInputs> {
        let id = Self::parse_job_id(job_id).ok()?;
        self.sync();
        let jobs = self.lock();
        jobs.get(&id)
            .and_then(|job| job.solve.as_ref())
            .and_then(|meta| meta.inputs.clone())
    }

    fn solve_summary(&self, job_id: &str) -> Option<SolveJobSummary> {
        let id = Self::parse_job_id(job_id).ok()?;
        self.sync();
        let jobs = self.lock();
        let job = jobs.get(&id)?;
        let solve = job.solve.as_ref()?;
        Some(SolveJobSummary {
            project: solve.project.clone()?,
            solution_sha256: solve.solution_sha256.clone()?,
            plan_sha256: solve.plan_sha256.clone()?,
            plan_graph_id: solve.plan_graph_id.clone()?,
            manifest_sha256: solve.manifest_sha256.clone()?,
            channels: solve.channels.clone(),
            admission_accepted: solve.admission_accepted?,
            verdict: solve.verdict.clone()?,
            fit_warnings: solve.warnings?,
        })
    }

    fn measure_inputs(&self, job_id: &str) -> Option<MeasureJobInputs> {
        let id = Self::parse_job_id(job_id).ok()?;
        self.sync();
        let jobs = self.lock();
        jobs.get(&id)
            .and_then(|job| job.measure.as_ref())
            .and_then(|meta| meta.inputs.clone())
    }

    fn rt_host_inputs(&self, job_id: &str) -> Option<RtHostJobInputs> {
        let id = Self::parse_job_id(job_id).ok()?;
        self.sync();
        let jobs = self.lock();
        jobs.get(&id)
            .and_then(|job| job.rt_host.as_ref())
            .and_then(|meta| meta.inputs.clone())
    }

    fn start_job(&self, request: &NewJob) -> Result<JobRecord, CalibrationError> {
        if request.kind != JOB_KIND {
            return Err(CalibrationError::invalid_request(
                "kind",
                format!(
                    "unsupported calibration job kind {:?}: only {:?} is defined",
                    request.kind, JOB_KIND
                ),
            ));
        }
        self.sync();
        // 单 job 互斥（比 JobManager 更早给出稳定 409，而不是把它当内部错误）。
        if let Some(pending) = self.manager.pending_resume() {
            return Err(CalibrationError::internal(format!(
                "a calibration job checkpoint is pending recovery ({}); restart the daemon to resume it before starting a new job",
                pending.job_id
            )));
        }
        if let Some(snapshot) = self.manager.snapshot() {
            if !snapshot.state.is_terminal() {
                return Err(CalibrationError::switch_busy(&snapshot.job_id.to_string()));
            }
        }
        // 方案上传必须是真实可解码的 ABI v3 文件（校验不重复造在 REST 层）。
        let (_, plan) = self.decode_uploaded_plan(&request.inputs.plan_sha)?;
        let config = self.build_offline_config(&request.inputs)?;
        let job_request = self.build_request(&request.inputs, plan.sample_rate);
        let job_id = self
            .manager
            .start(job_request, Box::new(OfflineJobBackend::new(config)))
            .map_err(start_error)?;
        let created_unix = now_unix();
        {
            let mut jobs = self.lock();
            jobs.insert(
                job_id.0,
                PersistedJob::queued(job_id.to_string(), request.inputs.clone(), created_unix),
            );
        }
        if let Err(error) = self.persist() {
            eprintln!("khaen-daemon: calibration job index: {error}");
        }
        self.sync();
        self.emit(&job_id.to_string(), JobState::Queued, None);
        let record = self.require_job(&job_id.to_string())?;
        Ok(self.record(&record))
    }

    fn list_jobs(&self, query: &JobQuery) -> Result<JobPage, CalibrationError> {
        self.sync();
        let jobs = self.lock();
        let total = jobs.len();
        let summaries = jobs
            .values()
            .rev()
            .skip(query.offset)
            .take(query.limit)
            .map(|job| self.summary(job))
            .collect();
        Ok(JobPage {
            jobs: summaries,
            total,
        })
    }

    fn job(&self, job_id: &str) -> Result<JobRecord, CalibrationError> {
        Self::parse_job_id(job_id)?;
        self.sync();
        let job = self.require_job(job_id)?;
        Ok(self.record(&job))
    }

    fn cancel(&self, job_id: &str) -> Result<JobRecord, CalibrationError> {
        let id = Self::parse_job_id(job_id)?;
        self.sync();
        let current = self.require_job(job_id)?;
        if JobState::parse(&current.state)
            .map(|state| state.is_terminal())
            .unwrap_or(true)
        {
            // 已经结束：如实返回终态，不伪造一个 cancelled。
            return Ok(self.record(&current));
        }
        match self.manager.cancel() {
            Ok(cancelled) => {
                if cancelled.0 == id {
                    // 协作式取消；等一会儿让 stage 边界收敛。超时也返回真实状态。
                    let _ = self.manager.wait_terminal(CANCEL_WAIT);
                }
            }
            Err(CalJobError::NoActiveJob) => {}
            Err(error) => return Err(manager_error(&error)),
        }
        self.sync();
        let job = self.require_job(job_id)?;
        Ok(self.record(&job))
    }

    fn artifacts(&self, job_id: &str) -> Result<Vec<ArtifactInfo>, CalibrationError> {
        self.sync();
        let job = self.require_job(job_id)?;
        Ok(job
            .artifacts
            .iter()
            .map(|artifact| ArtifactInfo {
                name: artifact.name.clone(),
                sha256: artifact.sha256.clone(),
                bytes: artifact.bytes,
                content_type: None,
            })
            .collect())
    }

    fn read_artifact(&self, job_id: &str, name: &str) -> Result<Vec<u8>, CalibrationError> {
        self.sync();
        let job = self.require_job(job_id)?;
        // 求解 job：除 job 侧证据 report/artifacts.manifest 外，所有可下载产物都只从该 job
        // 的不可变 bundle（solves/<job_id>/manifest.json 列出的 artifact）校验返回。
        if job.kind == JOB_KIND_CALIBRATION_SOLVE
            && name != SOLVE_REPORT_ARTIFACT
            && name != "artifacts.manifest.json"
        {
            return self.read_solve_artifact(&job, name);
        }
        self.read_exposed_artifact(&job, name)
    }

    /// 取 apply 所需的 job 产物（C3b2b 起 rt-host 真实测量 job 也走同一条通用路径）。
    ///
    /// 只做“job 成功 + compile 报告记录的 plan 存在 + job 目录内 plan 字节重算 sha256 与
    /// 记录一致”三件事；真正的两阶段 prepare/commit 由 REST 层按 host_link.target 路由。
    /// 这里**不做任何 apply 动作**，也不把 PREDICTED_ONLY 设计当成 PASS。
    ///
    /// T38：kind `calibration_solve` 的方案不在 job 目录而在工程目录，走 [`Self::apply_solve`]
    /// （先与 solution.json / 工程 manifest / job 报告四方对账再交出方案路径）。
    fn apply(&self, job_id: &str) -> Result<ApplyPlan, CalibrationError> {
        let id = Self::parse_job_id(job_id)?;
        self.sync();
        let job = self.require_job(job_id)?;
        let state = JobState::parse(&job.state).unwrap_or(JobState::Failed);
        if state != JobState::Succeeded {
            return Err(CalibrationError::job_not_succeeded(job_id, state.as_str()));
        }
        if job.kind == JOB_KIND_CALIBRATION_SOLVE {
            // 求解 job 的 plan 是**工程目录**产物（projects/<id>/plan/plan.bin）：先与 solution.json /
            // 工程 manifest / job 报告四方对账，通过后把这份方案交给 REST 层的既有两阶段控制面
            // apply（prepare -> commit，按 host_link.target 路由）——本函数只做对账，不碰设备。
            return self.apply_solve(&job);
        }
        let plan = job.plan.as_ref().ok_or_else(|| {
            CalibrationError::plan_unavailable(
                job_id,
                "the job did not produce compile/compile-report.json with plan_sha256/graph_id",
            )
        })?;
        let path = self.job_dir(id).join(PLAN_FILE);
        let bytes = fs::read(&path).map_err(|error| {
            CalibrationError::plan_unavailable(
                job_id,
                format!("plan artifact {} is unreadable: {error}", path.display()),
            )
        })?;
        let actual = sha256_hex(&bytes);
        if !actual.eq_ignore_ascii_case(plan.sha256.trim()) {
            return Err(CalibrationError::plan_unavailable(
                job_id,
                format!(
                    "plan artifact sha256 mismatch: manifest records {}, file is {}",
                    plan.sha256.trim(),
                    actual
                ),
            ));
        }
        Ok(ApplyPlan {
            job_id: job.job_id.clone(),
            plan_path: path,
            plan_sha256: plan.sha256.clone(),
        })
    }

    fn apply_committed(
        &self,
        job_id: &str,
        applied: &AppliedVersion,
    ) -> Result<JobRecord, CalibrationError> {
        let id = Self::parse_job_id(job_id)?;
        self.sync();
        {
            let mut jobs = self.lock();
            let job = jobs
                .get_mut(&id)
                .ok_or_else(|| CalibrationError::job_not_found(job_id))?;
            // 幂等：同一版本重复回写不改动任何字段。
            if job.apply.state == ApplyState::Applied
                && job.apply.applied_version == Some(applied.version)
            {
                return Ok(self.record(job));
            }
            // 方案身份按 kind 取：离线/rt-host job 的方案在 job 目录（job.plan），求解 job 的
            // 方案在工程目录（job.solve 的元数据，bundle 已复核过同一份字节）。两条都缺才留 None
            // （不编一个"看起来对"的 sha）。
            let applied_plan_sha256 = job
                .plan
                .as_ref()
                .map(|plan| plan.sha256.clone())
                .or_else(|| job.solve.as_ref().and_then(|meta| meta.plan_sha256.clone()));
            job.apply.state = ApplyState::Applied;
            job.apply.applied_version = Some(applied.version);
            job.apply.previous_version = applied.previous_version.or(job.apply.previous_version);
            job.apply.applied_at = Some(now_rfc3339());
            job.apply.plan_sha256 = applied_plan_sha256;
            job.apply.error = None;
            job.updated_unix = now_unix();
        }
        if let Err(error) = self.persist() {
            eprintln!("khaen-daemon: calibration job index: {error}");
        }
        let job = self.require_job(job_id)?;
        self.emit(job_id, JobState::Succeeded, job.verdict.clone());
        Ok(self.record(&job))
    }

    fn rollback(&self, job_id: &str) -> Result<RollbackTarget, CalibrationError> {
        Self::parse_job_id(job_id)?;
        self.sync();
        let job = self.require_job(job_id)?;
        if job.apply.state != ApplyState::Applied {
            return Err(CalibrationError::rollback_unavailable(
                job_id,
                format!(
                    "job apply_state is {}: only an applied job can be rolled back",
                    job.apply.state.as_str()
                ),
            ));
        }
        let target = job.apply.previous_version.ok_or_else(|| {
            CalibrationError::rollback_unavailable(
                job_id,
                "the job was applied when no previous version was running, so there is no version to roll back to",
            )
        })?;
        if job.apply.applied_version == Some(target) {
            return Err(CalibrationError::rollback_unavailable(
                job_id,
                format!("rollback target version {target} is the version the job already applied"),
            ));
        }
        Ok(RollbackTarget {
            job_id: job.job_id.clone(),
            target_version: target,
        })
    }

    fn rollback_committed(
        &self,
        job_id: &str,
        applied: &AppliedVersion,
    ) -> Result<JobRecord, CalibrationError> {
        let id = Self::parse_job_id(job_id)?;
        self.sync();
        {
            let mut jobs = self.lock();
            let job = jobs
                .get_mut(&id)
                .ok_or_else(|| CalibrationError::job_not_found(job_id))?;
            if job.apply.state == ApplyState::RolledBack
                && job.apply.applied_version == Some(applied.version)
            {
                return Ok(self.record(job));
            }
            job.apply.state = ApplyState::RolledBack;
            job.apply.applied_version = Some(applied.version);
            job.apply.applied_at = Some(now_rfc3339());
            job.updated_unix = now_unix();
        }
        if let Err(error) = self.persist() {
            eprintln!("khaen-daemon: calibration job index: {error}");
        }
        let job = self.require_job(job_id)?;
        self.emit(job_id, JobState::Succeeded, job.verdict.clone());
        Ok(self.record(&job))
    }

    fn attach_sink(&self, sink: Arc<dyn JobSink>) {
        *self
            .sink
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(sink);
    }
}

// ---------------------------------------------------------------------------
// 辅助
// ---------------------------------------------------------------------------

/// rt-host 模式的设备交接守卫（C3b1）。
///
/// 真实测量的设备 owner 在 rt-host 进程：模式切换与"交还播放"由 rt-host 的 cal_enter /
/// cal_leave 完成，daemon 侧不打开/不抢占任何本地设备。因此 acquire/release 记录"远端已
/// 交接"并成功。C3b2b 的 compile 只产出 job 产物、不 apply；apply 是 REST 层按
/// host_link.target 路由的显式两阶段控制面操作，不经过 job backend 的 Safety 接口，所以
/// job 内的 restore_last_good/activate_safe_mute 仍不可达；任何真实调用仍 fail-closed，
/// 绝不静默假装恢复。
struct RemoteCalibrationSafety;

const REMOTE_CALIBRATION_DEVICE_ERROR: &str = "rt-host jobs never apply through the job backend: applying a compiled plan is a separate explicit two-phase control-plane operation routed by host_link.target, so last-good/safe-mute recovery is not reachable from this job kind";

impl SafeOutputController for RemoteCalibrationSafety {
    fn acquire_calibration_owner(&self) -> Result<(), SafetyError> {
        // 设备交接由 rt-host cal_enter 完成（含 UMIK probe/静音检查），daemon 不碰设备。
        Ok(())
    }

    fn release_calibration_owner(&self, _disposition: ExitDisposition) -> Result<(), SafetyError> {
        // 交还播放由 rt-host cal_leave 完成（backend 保证任何退出路径都调用它）。
        Ok(())
    }

    fn restore_last_good(&self) -> Result<String, SafetyError> {
        Err(SafetyError::new(
            "RT_HOST_CALIBRATION_NO_APPLY",
            REMOTE_CALIBRATION_DEVICE_ERROR,
        ))
    }

    fn activate_safe_mute(&self) -> Result<(), SafetyError> {
        Err(SafetyError::new(
            "RT_HOST_CALIBRATION_NO_APPLY",
            REMOTE_CALIBRATION_DEVICE_ERROR,
        ))
    }

    fn last_good_version(&self) -> Option<String> {
        None
    }
}

/// 设备动作守卫：离线 job 从不需要设备；任何真实调用都 fail-closed（不静默成功）。
struct OfflineJobSafety;

const OFFLINE_DEVICE_ERROR: &str =
    "offline single-point calibration jobs never own or touch the audio device";

impl SafeOutputController for OfflineJobSafety {
    fn acquire_calibration_owner(&self) -> Result<(), SafetyError> {
        Err(SafetyError::new("OFFLINE_JOB_DEVICE", OFFLINE_DEVICE_ERROR))
    }

    fn release_calibration_owner(&self, _disposition: ExitDisposition) -> Result<(), SafetyError> {
        Err(SafetyError::new("OFFLINE_JOB_DEVICE", OFFLINE_DEVICE_ERROR))
    }

    fn restore_last_good(&self) -> Result<String, SafetyError> {
        Err(SafetyError::new("OFFLINE_JOB_DEVICE", OFFLINE_DEVICE_ERROR))
    }

    fn activate_safe_mute(&self) -> Result<(), SafetyError> {
        Err(SafetyError::new("OFFLINE_JOB_DEVICE", OFFLINE_DEVICE_ERROR))
    }

    fn last_good_version(&self) -> Option<String> {
        None
    }
}

/// JobManager 快照状态 -> daemon 五态（canonical：queued/running/succeeded/failed/cancelled）。
fn map_state(state: CalJobState) -> JobState {
    match state {
        CalJobState::Queued => JobState::Queued,
        CalJobState::Active(_) => JobState::Running,
        // 离线 job 执行成功 = 证据链完成；apply 的失败/回滚在 apply 段如实表达。
        CalJobState::Complete => JobState::Succeeded,
        CalJobState::Failed => JobState::Failed,
        CalJobState::Cancelled => JobState::Cancelled,
        // rollback 只属于 Full kind；离线 job 不会产生。真出现时执行本身已结束，
        // apply 段会给出 rolled_back，这里不新造 REST 状态名。
        CalJobState::RolledBack => JobState::Succeeded,
    }
}

/// backend 的失败细节（`khaen-calibration` 的依赖无关表示）-> job `error.details` 的 JSON。
///
/// T382：`StageFailure.details` 是 `None`（既有 backend 都是）时 job error 就没有 details；
/// 空表也归一成 `None`，保证 REST 里**省略**这个键而不是给 `null`/`{}`。
fn failure_details(
    details: &Option<BTreeMap<String, FailureDetail>>,
) -> Option<BTreeMap<String, Value>> {
    let details = details.as_ref().filter(|details| !details.is_empty())?;
    Some(
        details
            .iter()
            .map(|(key, detail)| (key.clone(), failure_detail_json(detail)))
            .collect(),
    )
}

/// 一条失败细节 -> JSON 值（Text/Integer/Unsigned/Bool/Null，扁平、可点）。
fn failure_detail_json(detail: &FailureDetail) -> Value {
    match detail {
        FailureDetail::Text(text) => Value::String(text.clone()),
        FailureDetail::Integer(value) => Value::from(*value),
        FailureDetail::Unsigned(value) => Value::from(*value),
        FailureDetail::Bool(value) => Value::Bool(*value),
        FailureDetail::Null => Value::Null,
    }
}

/// 把 JobManager 快照刷新进索引；返回是否有字段变化。
fn apply_snapshot(
    artifacts_root: &Path,
    projects_root: &Path,
    job: &mut PersistedJob,
    snapshot: &JobSnapshot,
) -> bool {
    let mut changed = false;
    let state = map_state(snapshot.state).as_str().to_string();
    if job.state != state {
        job.state = state;
        changed = true;
    }
    let active_step = snapshot.stage.map(|stage| stage.as_str().to_string());
    if job.active_step != active_step {
        job.active_step = active_step;
        changed = true;
    }
    let progress = f64::from(snapshot.overall_progress);
    if (job.progress - progress).abs() > f64::EPSILON {
        job.progress = progress;
        changed = true;
    }
    if job.updated_unix != snapshot.updated_unix {
        job.updated_unix = snapshot.updated_unix;
        changed = true;
    }
    if job.started_unix != snapshot.started_unix {
        job.started_unix = snapshot.started_unix;
        changed = true;
    }
    if job.finished_unix != snapshot.finished_unix {
        job.finished_unix = snapshot.finished_unix;
        changed = true;
    }
    let last_running_index = job.stage_index;
    if job.stage_index != snapshot.stage_index {
        job.stage_index = snapshot.stage_index;
        changed = true;
    }
    if snapshot.state.is_terminal() {
        // failure.stage -> plan 下标是精确值；没有 failure（例如用户取消）时用最后一个
        // 观察到的运行中 index 兜底（< stage_count 才算有效观测）。
        let from_failure = snapshot
            .failure
            .as_ref()
            .and_then(|failure| failure.stage)
            .and_then(|stage| {
                snapshot
                    .request
                    .kind
                    .plan()
                    .iter()
                    .position(|candidate| *candidate == stage)
            })
            .map(|index| index as u32);
        let fallback = if last_running_index < snapshot.stage_count {
            Some(last_running_index)
        } else {
            None
        };
        let failure_stage = from_failure.or(fallback);
        if job.failure_stage_index != failure_stage {
            job.failure_stage_index = failure_stage;
            changed = true;
        }
    }
    if job.stage_count != snapshot.stage_count {
        job.stage_count = snapshot.stage_count;
        changed = true;
    }
    let error = snapshot.failure.as_ref().map(|failure| JobError {
        code: failure.code.clone(),
        message: failure.message.clone(),
        details: failure_details(&failure.details),
    });
    if job.error != error {
        job.error = error;
        changed = true;
    }
    // 终态写 manifest 与 snapshot 可见之间存在竞态：产物登记必须可增量补齐（幂等），
    // 不能只在 artifacts 为空时跑一次，否则 manifest 永远补不上。
    if snapshot.state.is_terminal() && collect_artifacts(artifacts_root, job, snapshot) {
        changed = true;
    }
    if snapshot.state == CalJobState::Complete {
        if job.kind == JOB_KIND_SINGLE_POINT_RT_HOST {
            if collect_rt_host_completion(artifacts_root, job, snapshot) {
                changed = true;
            }
        } else if job.kind == JOB_KIND_SINGLE_POINT_MEASURE {
            if collect_measure_completion(artifacts_root, job, snapshot) {
                changed = true;
            }
        } else if job.kind == JOB_KIND_CALIBRATION_SOLVE {
            if collect_solve_completion(artifacts_root, projects_root, job, snapshot) {
                changed = true;
            }
        } else if job.result.is_none() {
            collect_completion(artifacts_root, job, snapshot);
            changed = true;
        }
    }
    changed
}

/// 终态时登记白名单产物（用 ledger 的 sha/bytes，不重复读大文件；manifest 现算一次）。
///
/// 幂等/可增量：已登记的名字不重复登记；manifest 由 JobManager 在状态变 Complete 之后才
/// 落盘，因此每轮 sync 都允许把后到的产物补上。返回是否有新增。
fn collect_artifacts(
    artifacts_root: &Path,
    job: &mut PersistedJob,
    snapshot: &JobSnapshot,
) -> bool {
    let dir = job_dir(artifacts_root, snapshot.job_id.0);
    let mut changed = false;
    for &(name, relative_path) in exposed_artifacts(&job.kind) {
        if job.artifacts.iter().any(|artifact| artifact.name == name) {
            continue;
        }
        let entry = snapshot
            .artifacts
            .iter()
            .find(|artifact| artifact.relative_path == relative_path)
            .map(|record| PersistedArtifact {
                name: name.to_string(),
                relative_path: relative_path.to_string(),
                sha256: record.sha256.clone(),
                bytes: record.bytes,
            })
            .or_else(|| {
                fs::read(dir.join(relative_path))
                    .ok()
                    .map(|bytes| PersistedArtifact {
                        name: name.to_string(),
                        relative_path: relative_path.to_string(),
                        sha256: sha256_hex(&bytes),
                        bytes: bytes.len() as u64,
                    })
            });
        if let Some(entry) = entry {
            job.artifacts.push(entry);
            changed = true;
        }
    }
    if !job
        .artifacts
        .iter()
        .any(|artifact| artifact.name == ARTIFACT_MANIFEST_FILE_NAME)
    {
        if let Ok(bytes) = fs::read(dir.join(ARTIFACT_MANIFEST_FILE_NAME)) {
            job.artifacts.push(PersistedArtifact {
                name: ARTIFACT_MANIFEST_FILE_NAME.to_string(),
                relative_path: ARTIFACT_MANIFEST_FILE_NAME.to_string(),
                sha256: sha256_hex(&bytes),
                bytes: bytes.len() as u64,
            });
            changed = true;
        }
    }
    changed
}

/// 成功终态时读取编译报告与闭环报告，填充 plan / verdict / result（measured+simulated 分离）。
fn collect_completion(artifacts_root: &Path, job: &mut PersistedJob, snapshot: &JobSnapshot) {
    let dir = job_dir(artifacts_root, snapshot.job_id.0);
    let plan = read_json(&dir.join(COMPILE_REPORT_FILE)).and_then(|report| {
        let sha256 = report["plan_sha256"].as_str()?.to_string();
        let graph_id = report["graph_id"].as_str()?.to_string();
        Some(PlanResult { sha256, graph_id })
    });
    let report = read_json(&dir.join(CLOSED_LOOP_REPORT_FILE));
    job.verdict = report
        .as_ref()
        .and_then(|report| report["verdict"].as_str())
        .map(str::to_string);
    job.plan = plan.clone();
    job.result = match (report, plan) {
        (Some(report), Some(plan)) => Some(build_result(
            &report,
            plan,
            job.inputs.as_ref(),
            snapshot.request.sample_rate,
        )),
        _ => None,
    };
}

/// rt-host 真实测量成功终态时读取 measurement.json/quality.json，填充真实回执摘要。
///
/// 只搬 artifact 里实际存在且类型正确的字段：measure_id/session_id/engine/simulated/
/// real_capture 来自 rt-host cal_status 快照；verdict 只从 quality.json 拷贝（rt-host 没给
/// 就是 null，绝不填 PASS）。返回是否有变化。
fn collect_rt_host_completion(
    artifacts_root: &Path,
    job: &mut PersistedJob,
    snapshot: &JobSnapshot,
) -> bool {
    let dir = job_dir(artifacts_root, snapshot.job_id.0);
    let mut changed = false;
    if job.rt_host.is_none() {
        job.rt_host = Some(PersistedRtHost::default());
        changed = true;
    }
    if let Some(measurement) = read_json(&dir.join(MEASUREMENT_ARTIFACT)) {
        let measure_id = measurement.get("measure_id").and_then(Value::as_u64);
        let session_id = measurement
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_string);
        let engine = measurement
            .get("engine")
            .and_then(Value::as_str)
            .map(str::to_string);
        let simulated = measurement.get("simulated").and_then(Value::as_bool);
        let real_capture = measurement.get("real_capture").and_then(Value::as_bool);
        let meta = job.rt_host.as_mut().expect("rt_host initialized above");
        if meta.measure_id != measure_id {
            meta.measure_id = measure_id;
            changed = true;
        }
        if meta.session_id != session_id {
            meta.session_id = session_id;
            changed = true;
        }
        if meta.engine != engine {
            meta.engine = engine;
            changed = true;
        }
        if meta.simulated != simulated {
            meta.simulated = simulated;
            changed = true;
        }
        if meta.real_capture != real_capture {
            meta.real_capture = real_capture;
            changed = true;
        }
    }
    if let Some(quality) = read_json(&dir.join(QUALITY_ARTIFACT)) {
        let available = quality.get("available").and_then(Value::as_bool);
        let verdict = quality
            .get("verdict")
            .and_then(Value::as_str)
            .map(str::to_string);
        let meta = job.rt_host.as_mut().expect("rt_host initialized above");
        if meta.quality_available != available {
            meta.quality_available = available;
            changed = true;
        }
        if job.verdict != verdict {
            job.verdict = verdict;
            changed = true;
        }
    }
    // compile（C3b2b）：plan 几何只从 compile/compile-report.json 的记录来——compile stage
    // 已重读并校验过 plan 字节，这里不重算 sha/ABI、不补 result/verdict。
    if let Some(compile) = read_json(&dir.join(COMPILE_REPORT_ARTIFACT)) {
        let plan = compile
            .get("plan_sha256")
            .and_then(Value::as_str)
            .zip(compile.get("graph_id").and_then(Value::as_str))
            .map(|(sha256, graph_id)| PlanResult {
                sha256: sha256.to_string(),
                graph_id: graph_id.to_string(),
            });
        if job.plan != plan {
            job.plan = plan;
            changed = true;
        }
    }
    changed
}

/// measure-only job 成功终态时读 job 目录里的采集索引，填充工程/工具摘要。
///
/// 只搬索引里实际存在且类型正确的字段（project/tool/captures/sample_rate_hz/frames）；
/// 不产生 verdict（measure-only job 没有闭环质量门，绝不填 PASS）。返回是否有变化。
fn collect_measure_completion(
    artifacts_root: &Path,
    job: &mut PersistedJob,
    snapshot: &JobSnapshot,
) -> bool {
    let dir = job_dir(artifacts_root, snapshot.job_id.0);
    let mut changed = false;
    if job.measure.is_none() {
        job.measure = Some(PersistedMeasure::default());
        changed = true;
    }
    if let Some(index) = read_json(&dir.join(CAPTURE_INDEX_ARTIFACT)) {
        let project = index
            .get("project")
            .and_then(Value::as_str)
            .map(str::to_string);
        let tool = index
            .get("tool")
            .and_then(Value::as_str)
            .map(str::to_string);
        let captures = index
            .get("captures")
            .and_then(Value::as_array)
            .map(|captures| captures.len() as u64);
        let sample_rate_hz = index
            .get("sample_rates_hz")
            .and_then(Value::as_array)
            .and_then(|rates| rates.first())
            .and_then(Value::as_u64);
        let frames = index.get("frames").and_then(Value::as_u64);
        let meta = job.measure.as_mut().expect("measure initialized above");
        if project.is_some() && meta.project != project {
            meta.project = project;
            changed = true;
        }
        if meta.tool != tool {
            meta.tool = tool;
            changed = true;
        }
        if meta.captures != captures {
            meta.captures = captures;
            changed = true;
        }
        if meta.sample_rate_hz != sample_rate_hz {
            meta.sample_rate_hz = sample_rate_hz;
            changed = true;
        }
        if meta.frames != frames {
            meta.frames = frames;
            changed = true;
        }
    }
    changed
}

/// solve job 成功终态时读 job 目录里的 report.json，填充产物身份摘要，并把**工程目录**里的
/// solution.json / plan.bin 登记成可下载产物（不复制文件：下载是工程文件的只读视图）。
///
/// 诚实性：只搬 report.json 里实际存在且类型正确的字段；登记的 sha256 **必须**同时等于
/// report 记录值与磁盘当前字节的 sha256，否则不登记（少一个可下载产物，而不是发出一个对不上账的
/// 文件）。返回是否有变化。
fn collect_solve_completion(
    artifacts_root: &Path,
    projects_root: &Path,
    job: &mut PersistedJob,
    snapshot: &JobSnapshot,
) -> bool {
    let dir = job_dir(artifacts_root, snapshot.job_id.0);
    let mut changed = false;
    if job.solve.is_none() {
        job.solve = Some(PersistedSolve::default());
        changed = true;
    }
    let Some(report) = read_json(&dir.join(SOLVE_REPORT_ARTIFACT)) else {
        return changed;
    };
    let project = report
        .get("project")
        .and_then(Value::as_str)
        .map(str::to_string);
    let solution_sha256 = report
        .pointer("/solution/sha256")
        .and_then(Value::as_str)
        .map(str::to_string);
    let plan_sha256 = report
        .pointer("/plan/sha256")
        .and_then(Value::as_str)
        .map(str::to_string);
    let plan_graph_id = report
        .pointer("/plan/graph_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let manifest_sha256 = report
        .pointer("/manifest/sha256")
        .and_then(Value::as_str)
        .map(str::to_string);
    let channels: Vec<u16> = report
        .get("channels")
        .and_then(Value::as_array)
        .map(|channels| {
            channels
                .iter()
                .filter_map(Value::as_u64)
                .filter_map(|channel| u16::try_from(channel).ok())
                .collect()
        })
        .unwrap_or_default();
    let admission_accepted = report
        .pointer("/admission/accepted")
        .and_then(Value::as_bool);
    let verdict = report
        .pointer("/verdict/status")
        .and_then(Value::as_str)
        .map(str::to_string);
    let warnings = report
        .pointer("/fit/warnings")
        .and_then(Value::as_array)
        .map(|warnings| warnings.len() as u64);
    let meta = job.solve.as_mut().expect("solve initialized above");
    if project.is_some() && meta.project != project {
        meta.project = project.clone();
        changed = true;
    }
    for (slot, value) in [
        (&mut meta.solution_sha256, solution_sha256.clone()),
        (&mut meta.plan_sha256, plan_sha256.clone()),
        (&mut meta.plan_graph_id, plan_graph_id.clone()),
        (&mut meta.manifest_sha256, manifest_sha256.clone()),
        (&mut meta.verdict, verdict.clone()),
    ] {
        if value.is_some() && *slot != value {
            *slot = value;
            changed = true;
        }
    }
    if !channels.is_empty() && meta.channels != channels {
        meta.channels = channels;
        changed = true;
    }
    if admission_accepted.is_some() && meta.admission_accepted != admission_accepted {
        meta.admission_accepted = admission_accepted;
        changed = true;
    }
    if warnings.is_some() && meta.warnings != warnings {
        meta.warnings = warnings;
        changed = true;
    }
    // M1-05：求解产物只登记该 job 的不可变 bundle（solves/<job_id>/manifest.json 已逐项对账），
    // 不再读/登记工程当前 solution|plan 文件。job 侧 report.json 由 JobManager 自行登记。
    // 仅在 bundle 尚未成功登记时做全面哈希对账。manifest.json 只会在 read_bundle_manifest
    // 完整校验并登记该 manifest 引用的全部产物之后加入；它已存在说明已验过。否则每次 GET
    // 状态/job 详情（job_detail 本身会调用多次 sync）都会重读并哈希所有冻结 WAV/IR，多点
    // 多组求解的 bundle 可达几十 MB，持续轮询会让单核饱和、正常读回超时，看起来像任务卡死。
    let bundle_already_registered = job
        .artifacts
        .iter()
        .any(|artifact| artifact.name == "manifest.json");
    if project.is_some() && !bundle_already_registered {
        let job_id_text = snapshot.job_id.to_string();
        let project_dir = projects_root.join(project.as_deref().unwrap_or_default());
        match solution_bundle::read_bundle_manifest(&project_dir, &job_id_text) {
            Ok((manifest, manifest_bytes)) => {
                for artifact in &manifest.artifacts {
                    if !matches!(
                        artifact.kind.as_str(),
                        "solution" | "raw_plan" | "sealed_manifest" | "snapshot"
                    ) {
                        continue;
                    }
                    if job
                        .artifacts
                        .iter()
                        .any(|existing| existing.name == artifact.name)
                    {
                        continue;
                    }
                    job.artifacts.push(PersistedArtifact {
                        name: artifact.name.clone(),
                        relative_path: format!("solves/{job_id_text}/{}", artifact.path),
                        sha256: artifact.sha256.clone(),
                        bytes: artifact.bytes,
                    });
                    changed = true;
                }
                // bundle manifest 自身也可下载（其摘要由下载响应重算；不在自身 artifacts 列表里）。
                if !job
                    .artifacts
                    .iter()
                    .any(|existing| existing.name == "manifest.json")
                {
                    job.artifacts.push(PersistedArtifact {
                        name: "manifest.json".to_string(),
                        relative_path: format!("solves/{job_id_text}/manifest.json"),
                        sha256: sha256_hex(&manifest_bytes),
                        bytes: manifest_bytes.len() as u64,
                    });
                    changed = true;
                }
            }
            Err(error) => eprintln!(
                "khaen-daemon: calibration job {}: solve bundle is not verifiable for download: {}",
                snapshot.job_id, error.message
            ),
        }
    }
    changed
}

/// 闭环报告 JSON -> daemon JobResult（bands 来自 report.points[0].bands）。
fn build_result(
    report: &Value,
    plan: PlanResult,
    inputs: Option<&JobInputs>,
    sample_rate_hz: u32,
) -> JobResult {
    let bands = report["points"]
        .as_array()
        .and_then(|points| points.first())
        .and_then(|point| point["bands"].as_array())
        .map(|bands| {
            bands
                .iter()
                .filter_map(|band| {
                    let hz = band["center_hz"].as_f64()?;
                    let predicted_db = band["predicted_db"].as_f64();
                    let observed_db = band["observed_db"].as_f64();
                    let delta_db = band["delta_db"].as_f64();
                    let within_tolerance = band["within_tolerance"].as_bool();
                    Some(BandResult {
                        hz,
                        predicted_db,
                        observed_db,
                        delta_db,
                        missing: predicted_db.is_none()
                            || observed_db.is_none()
                            || within_tolerance.is_none(),
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let violations = report["violations"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    JobResult {
        verdict: report["verdict"].as_str().map(str::to_string),
        max_delta_db: report["max_abs_delta_db"].as_f64(),
        compared_bands: report["compared_bands"].as_u64(),
        missing_bands: report["missing_bands"].as_u64(),
        violations,
        bands,
        design: None,
        plan: Some(plan.clone()),
        measured: inputs.map(|inputs| JobMeasured {
            baseline_upload_id: inputs.baseline_upload_id.clone(),
            applied_upload_id: inputs.applied_upload_id.clone(),
            sample_rate_hz,
            source: "uploaded WAV recordings (offline single-point job, content-addressed uploads)"
                .to_string(),
        }),
        simulated: Some(JobSimulated {
            predicted_from: "khaen-calibration plan_levels: predicted band levels from plan.bin (simulated, not measured)".to_string(),
            plan_sha256: plan.sha256,
            graph_id: plan.graph_id,
        }),
    }
}

/// job 终态时「最后一个进入过的阶段」名（T390：REST `step` 的补位来源，**只加不改**）。
///
/// # 为什么需要它
///
/// `khaen-calibration` 在**任何终态**都把快照的 `stage` 置 `None`（见 `job.rs` 的
/// finish_complete / finish_non_complete），于是 [`apply_snapshot`] 把
/// `PersistedJob.active_step` 清成 `None`，REST 的 `job.step` 就在 job 结束后恒为 null；
/// 而同一个 job 的 `steps` 仍由 [`derive_steps`] 按 `stage_index`/`failure_stage_index` 推导，
/// 于是出现「`step=null` + 三个阶段全 succeeded」的自相矛盾（2026-12-14 真机实测：
/// 0.2.43 的 measure/solve job，T389 报告 §5 P2）。
///
/// # 口径（与 [`derive_steps`] 同一套冻结阶段名，不新造名字）
///
/// - `succeeded`：最后一个阶段（全部阶段都已进入过；measure/solve 是 `bundle`）；
/// - `failed` / `cancelled`：失败/取消所在阶段——`failure_stage_index` 是精确值，缺失时
///   退回索引里最后一个观测到的 `stage_index`；指不出可信阶段（下标越界、索引里没有阶段
///   记录，例如从 checkpoint 恢复的重建快照）时返回 `None`，**不编**；
/// - `queued` / `running`：运行中的 `step` 由 [`apply_snapshot`] 按快照的 active stage
///   直接上报（JobManager 保证 running 的 stage 非空），这里不补；还没进入任何阶段就是 `None`。
fn last_entered_step_name(job: &PersistedJob, state: JobState) -> Option<String> {
    let names = job_step_names(&job.kind);
    let count = names.len().max(job.stage_count as usize);
    let index = match state {
        JobState::Succeeded => count.checked_sub(1)?,
        JobState::Failed | JobState::Cancelled => {
            job.failure_stage_index.unwrap_or(job.stage_index) as usize
        }
        JobState::Queued | JobState::Running => return None,
    };
    names.get(index).map(|name| (*name).to_string())
}

/// 由审计快照推导步骤（不伪造逐 stage 时间戳：只有 job 级时间可用）。
///
/// 步骤名与数量按 job 种类取（离线 5 步 / rt-host 6 步），与 JobManager plan 同源。
fn derive_steps(job: &PersistedJob) -> Vec<JobStep> {
    let state = JobState::parse(&job.state).unwrap_or(JobState::Failed);
    let names = job_step_names(&job.kind);
    let count = names.len().max(job.stage_count as usize);
    // 终态 stage_index 恒为 stage_count，失败/取消必须用记录下来的 failure_stage_index，
    // 否则会把"validate 就失败"的 job 的全部步骤标成 succeeded（不诚实）。
    let effective_index = if matches!(state, JobState::Failed | JobState::Cancelled) {
        job.failure_stage_index.unwrap_or(job.stage_index)
    } else {
        job.stage_index
    };
    (0..count)
        .map(|index| {
            let name = names.get(index).copied().unwrap_or("bundle").to_string();
            let index_u32 = index as u32;
            let step_state = if state == JobState::Succeeded || index_u32 < effective_index {
                StepState::Succeeded
            } else if index_u32 == effective_index {
                match state {
                    JobState::Failed => StepState::Failed,
                    JobState::Cancelled => StepState::Cancelled,
                    JobState::Running => StepState::Running,
                    _ => StepState::Pending,
                }
            } else if state == JobState::Cancelled {
                StepState::Cancelled
            } else {
                StepState::Pending
            };
            JobStep {
                name: name.clone(),
                state: step_state,
                started_at: None,
                finished_at: None,
                sha256: stage_sha(job, &name),
                detail: None,
            }
        })
        .collect()
}

/// 步骤对应的产物 sha256（validate 的输入不在 REST 白名单内，故为 None）。
fn stage_sha(job: &PersistedJob, step: &str) -> Option<String> {
    let name = if job.kind == JOB_KIND_SINGLE_POINT_RT_HOST {
        match step {
            "sweep_capture" => MEASUREMENT_ARTIFACT,
            "quality_check" => QUALITY_ARTIFACT,
            "solve_g" => DESIGN_ARTIFACT,
            "compile" => PLAN_ARTIFACT_NAME,
            "bundle" => REPORT_ARTIFACT,
            _ => return None,
        }
    } else if job.kind == JOB_KIND_SINGLE_POINT_MEASURE {
        // measure-only：measure 产出采集索引，bundle 产出汇总报告（没有 plan/design）。
        match step {
            "measure" => CAPTURE_INDEX_ARTIFACT_NAME,
            "bundle" => REPORT_ARTIFACT,
            _ => return None,
        }
    } else if job.kind == JOB_KIND_CALIBRATION_SOLVE {
        // solve：solve_g 产出工程目录里的 solution.json（plan.bin 与它同源、同一次通过），
        // bundle 产出 job 目录里的汇总报告。validate 只读，没有产物。
        match step {
            "solve_g" => SOLVE_SOLUTION_ARTIFACT_NAME,
            "bundle" => SOLVE_REPORT_ARTIFACT,
            _ => return None,
        }
    } else {
        // 离线 job 的 REST 产物名是 bare filename（文件在 artifacts 目录的嵌套子目录里，
        // 映射见 EXPOSED_ARTIFACTS_OFFLINE）；这里按 REST 名字查登记表。
        match step {
            "compile" => "plan.bin",
            "levels" => "predicted.json",
            "closed_loop" => "report.json",
            "bundle" => ARTIFACT_MANIFEST_FILE_NAME,
            _ => return None,
        }
    };
    job.artifacts
        .iter()
        .find(|artifact| artifact.name == name)
        .map(|artifact| artifact.sha256.clone())
}

/// rt-host 会话输入的服务层校验（API 层已校验；这里兜底并给出稳定字段原因）。
fn validate_rt_host_inputs(inputs: &RtHostJobInputs) -> Result<(), CalibrationError> {
    if !inputs.audible {
        return Err(CalibrationError::invalid_request(
            "inputs.audible",
            "inputs.audible must be true: a real rt-host measurement plays an audible sweep (P08)",
        ));
    }
    if let Some(channels) = &inputs.channels {
        if channels.is_empty() {
            return Err(CalibrationError::invalid_request(
                "inputs.channels",
                "inputs.channels must not be empty when provided",
            ));
        }
        if channels.len() > RT_HOST_MAX_CHANNELS {
            return Err(CalibrationError::invalid_request(
                "inputs.channels",
                format!(
                    "inputs.channels has {} entries; at most {} are supported",
                    channels.len(),
                    RT_HOST_MAX_CHANNELS
                ),
            ));
        }
        let mut seen = Vec::with_capacity(channels.len());
        for channel in channels {
            if seen.contains(channel) {
                return Err(CalibrationError::invalid_request(
                    "inputs.channels",
                    format!("inputs.channels contains duplicate channel {channel}"),
                ));
            }
            seen.push(*channel);
        }
    }
    if let Some(level) = inputs.level_dbfs {
        if !level.is_finite() || !(RT_HOST_MIN_LEVEL_DBFS..=RT_HOST_MAX_LEVEL_DBFS).contains(&level)
        {
            return Err(CalibrationError::invalid_request(
                "inputs.level_dbfs",
                format!(
                    "inputs.level_dbfs must be a finite number in [{}, {}]",
                    RT_HOST_MIN_LEVEL_DBFS, RT_HOST_MAX_LEVEL_DBFS
                ),
            ));
        }
    }
    Ok(())
}

/// 构造 khaen-calibration 的 JobRequest（真实测量 job）。
///
/// 注意：khaen-calibration JobRequest 的 sample_rate/drive_level_dbfs 只用于 job 状态机与
/// 审计快照，不参与设备配置；真实采样率/电平来自 rt-host cal_enter + cal_status 回执，
/// 并被逐字段写进 measurement.json（不靠这里的占位值冒充实测）。
fn build_rt_host_request(
    inputs: &RtHostJobInputs,
    profile: &MicProfile,
) -> Result<JobRequest, CalibrationError> {
    let request = JobRequest {
        kind: CalJobKind::SinglePointRtHost,
        label: format!("rt-host single-point measurement (UMIK {})", profile.serial),
        layout: "single_point".to_string(),
        // UMIK-1 只支持 48 kHz（rt-host 校准要求数据面 48 kHz）；真实速率以回执为准。
        sample_rate: 48_000,
        design_points: 1,
        holdout_points: 1,
        repeats: 1,
        drive_level_dbfs: inputs.level_dbfs.unwrap_or(-12.0) as f32,
        audible_sweep_authorized: true,
        auto_apply: false,
        expected_applied_version: None,
        inputs: vec![InputHash {
            name: "mic_cal".to_string(),
            sha256: profile.cal_sha256.clone(),
        }],
    };
    request
        .validate()
        .map_err(|message| CalibrationError::invalid_request("job", message))?;
    Ok(request)
}

/// 构造 measure-only job 的 JobRequest（D-038）。
///
/// 真实测量会出声/采音，所以 audible_sweep_authorized 恒 true（调用方已经在服务层要求
/// 用户显式发起；JobRequest::validate 是最后一道 fail-closed）。sample_rate/drive_level
/// 只是 job 状态机与审计快照的字段，真实测量参数由测量工具/输入决定。
fn build_measure_request(
    inputs: &MeasureJobInputs,
    project: &str,
) -> Result<JobRequest, CalibrationError> {
    let request = JobRequest {
        kind: CalJobKind::SinglePointMeasure,
        label: format!("measure-only job for project {project}"),
        layout: "single_point".to_string(),
        sample_rate: inputs.sample_rate_hz.unwrap_or(48_000),
        design_points: 1,
        holdout_points: 1,
        repeats: 1,
        drive_level_dbfs: inputs.level_dbfs.unwrap_or(-12.0) as f32,
        audible_sweep_authorized: true,
        auto_apply: false,
        expected_applied_version: None,
        inputs: Vec::new(),
    };
    request
        .validate()
        .map_err(|message| CalibrationError::invalid_request("job", message))?;
    Ok(request)
}

/// 构造 solve job 的 JobRequest（T28：**不测量、不出声**）。
///
/// `audible_sweep_authorized=false` 是诚实标注（这个 job 不播扫频）；`drive_level_dbfs` 取最保守的
/// -60 dBFS——求解不需要电平，JobRequest 的这个字段只是审计占位，绝不编一个"测量电平"。
/// 绑定的 input hash 是**该组曲线 id**（曲线 id 就是内容 sha256），所以 stale 判定有真实依据。
fn build_solve_request(
    request: &SolveRequest,
    derivation: &GroupsDerivation,
) -> Result<JobRequest, CalibrationError> {
    if !matches!(
        request.stimulus.sample_rate_hz,
        44_100 | 48_000 | 88_200 | 96_000
    ) {
        return Err(CalibrationError::invalid_request(
            "inputs.stimulus.sample_rate_hz",
            format!(
                "inputs.stimulus.sample_rate_hz must be one of [44100, 48000, 88200, 96000] Hz (the job state machine's supported rates), got {}",
                request.stimulus.sample_rate_hz
            ),
        ));
    }
    let layout = derivation
        .layout
        .clone()
        .unwrap_or_else(|| "unavailable".to_string());
    let mut inputs: Vec<InputHash> = request
        .group_curves
        .iter()
        .map(|(group, curve)| InputHash {
            name: format!("curve-{group}"),
            sha256: curve.clone(),
        })
        .collect();
    inputs.sort_by(|left, right| left.name.cmp(&right.name));
    let job_request = JobRequest {
        kind: CalJobKind::CalibrationSolve,
        label: format!(
            "solve job for project {} ({} group curve(s))",
            request.project,
            request.group_curves.len()
        ),
        layout,
        sample_rate: request.stimulus.sample_rate_hz,
        design_points: 1,
        holdout_points: 1,
        repeats: 1,
        drive_level_dbfs: -60.0,
        audible_sweep_authorized: false,
        auto_apply: false,
        expected_applied_version: None,
        inputs,
    };
    job_request
        .validate()
        .map_err(|message| CalibrationError::invalid_request("job", message))?;
    Ok(job_request)
}

fn load_index(path: &Path) -> Result<BTreeMap<u64, PersistedJob>, String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => {
            return Err(format!(
                "read calibration job index {}: {error}",
                path.display()
            ))
        }
    };
    let index: PersistedIndex = serde_json::from_slice(&bytes).map_err(|error| {
        format!(
            "parse calibration job index {}: {error} (delete/repair the file to re-enable calibration jobs)",
            path.display()
        )
    })?;
    if index.schema != INDEX_SCHEMA {
        return Err(format!(
            "calibration job index {} has unsupported schema {:?} (expected {INDEX_SCHEMA})",
            path.display(),
            index.schema
        ));
    }
    let mut jobs = BTreeMap::new();
    for job in index.jobs {
        let id = JobManagerCalibration::parse_job_id(&job.job_id).map_err(|_| {
            format!(
                "calibration job index {} contains an invalid job id {:?}",
                path.display(),
                job.job_id
            )
        })?;
        jobs.insert(id, job);
    }
    Ok(jobs)
}

fn job_dir(artifacts_root: &Path, id: u64) -> PathBuf {
    artifacts_root.join(format!("job-{id:04}"))
}

fn read_json(path: &Path) -> Option<Value> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn short_sha(sha256: &str) -> &str {
    sha256.get(..12).unwrap_or(sha256)
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn rfc3339(unix: u64) -> String {
    crate::status::rfc3339_utc(UNIX_EPOCH + Duration::from_secs(unix))
}

fn now_rfc3339() -> String {
    crate::status::rfc3339_utc(SystemTime::now())
}

fn duration_ms(started_unix: Option<u64>, finished_unix: Option<u64>) -> Option<u64> {
    match (started_unix, finished_unix) {
        (Some(started), Some(finished)) => {
            Some(finished.saturating_sub(started).saturating_mul(1000))
        }
        _ => None,
    }
}

fn start_error(error: CalJobError) -> CalibrationError {
    match error {
        CalJobError::Busy => CalibrationError::new(
            axum::http::StatusCode::CONFLICT,
            super::service::code::SWITCH_BUSY,
            "another calibration job is active",
        ),
        CalJobError::InvalidRequest(message) => CalibrationError::invalid_request("job", message),
        other => CalibrationError::internal(format!("cannot start calibration job: {other}")),
    }
}

fn manager_error(error: &CalJobError) -> CalibrationError {
    match error {
        CalJobError::InvalidState(message) => {
            CalibrationError::invalid_request("state", message.clone())
        }
        other => CalibrationError::internal(format!("calibration job manager: {other}")),
    }
}
// ---------------------------------------------------------------------------
// 测试（离线：合成 WAV + ABI v3 方案，不打开设备、不出声）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::super::service::{
        AppliedVersion, JobInputs, NewJob, UploadRef, JOB_KIND_SINGLE_POINT_OFFLINE,
    };
    use super::super::solve_job::E_SOLVE_INPUT;
    use super::*;
    use khaen_calibration::plan_compile::{compile_peq_design, PlanCompileOptions};
    use khaen_designer::modal_peq::{ChannelPeq, DesignMode, PeqDesign};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Instant;

    const SAMPLE_RATE: u32 = 48_000;
    const TONE_HZ: f64 = 1_000.0;

    fn temp_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut path = std::env::temp_dir();
        path.push(format!(
            "khaen-cal-backend-{}-{tag}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("temp dir");
        path
    }

    /// T382：`khaen-calibration` 的 `FailureDetail` -> job `error.details` 的 JSON 映射：
    /// 空表归一成 `None`（REST 里省略 `details` 键），扁平标量逐个翻译，不猜、不丢。
    #[test]
    fn failure_details_map_to_flat_json_and_empty_becomes_none() {
        use serde_json::json;
        assert_eq!(failure_details(&None), None);
        assert_eq!(failure_details(&Some(BTreeMap::new())), None);
        let mut details = BTreeMap::new();
        details.insert("exit_code".to_string(), FailureDetail::Integer(4));
        details.insert("worker_pid".to_string(), FailureDetail::Unsigned(4242));
        details.insert("worker_reaped".to_string(), FailureDetail::Bool(false));
        details.insert(
            "worker_output".to_string(),
            FailureDetail::Text("stdout:\npcm busy".to_string()),
        );
        details.insert("holder_pid".to_string(), FailureDetail::Null);
        let mapped = failure_details(&Some(details)).expect("details");
        assert_eq!(mapped.get("exit_code"), Some(&json!(4)));
        assert_eq!(mapped.get("worker_pid"), Some(&json!(4242)));
        assert_eq!(mapped.get("worker_reaped"), Some(&json!(false)));
        assert_eq!(
            mapped.get("worker_output"),
            Some(&json!("stdout:\npcm busy"))
        );
        assert_eq!(mapped.get("holder_pid"), Some(&Value::Null));
    }

    // ---- 方案宽度（T360）：只测一组时方案宽度必须等于运行期通道数，否则第 4 步 apply 必挂 ----

    fn solve_inputs(channels: Option<u16>) -> SolveJobInputs {
        let curve_id = "a".repeat(64);
        SolveJobInputs {
            project: Some("plan-width".to_string()),
            group_curves: BTreeMap::from([("front".to_string(), curve_id)]),
            stimulus: None,
            block_size: None,
            channels,
            fir: None,
            total_latency_budget_ms: None,
        }
    }

    #[test]
    fn runtime_plan_channels_reads_model_json_dac_channels() {
        let dir = temp_dir("plan-width-model");
        fs::write(
            dir.join("model.json"),
            br#"{"schema":"khaen-model/v1","dac_channels":22}"#,
        )
        .expect("write model");
        assert_eq!(runtime_plan_channels(&dir), Some(22));

        // 字段缺失 / 非 JSON / 0 → None：保留旧行为（不从被处理通道猜宽度），也不编数。
        fs::write(dir.join("model.json"), br#"{"schema":"khaen-model/v1"}"#).expect("write");
        assert_eq!(runtime_plan_channels(&dir), None);
        fs::write(dir.join("model.json"), b"not json").expect("write");
        assert_eq!(runtime_plan_channels(&dir), None);
        fs::write(dir.join("model.json"), br#"{"dac_channels":0}"#).expect("write");
        assert_eq!(runtime_plan_channels(&dir), None);
        fs::remove_file(dir.join("model.json")).expect("rm");
        assert_eq!(runtime_plan_channels(&dir), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn settle_plan_channels_defaults_to_running_width() {
        let request = resolve_solve_request(&solve_inputs(None), "default").expect("resolve");
        assert_eq!(request.channels, None);
        let settled = settle_plan_channels(request, Some(22)).expect("settle");
        assert_eq!(settled.channels, Some(22), "没给宽度时必须取运行期通道数");
    }

    #[test]
    fn settle_plan_channels_rejects_width_that_can_never_apply() {
        let request = resolve_solve_request(&solve_inputs(Some(2)), "default").expect("resolve");
        let error = settle_plan_channels(request, Some(22)).expect_err("必须拒绝");
        assert_eq!(error.code(), E_SOLVE_INPUT);
        assert!(
            error.message().contains("22") && error.message().contains("2"),
            "错误里要同时给出想要的宽度与运行期宽度：{}",
            error.message()
        );
        // 与运行期一致就放行。
        let ok = settle_plan_channels(
            resolve_solve_request(&solve_inputs(Some(22)), "default").expect("resolve"),
            Some(22),
        )
        .expect("相等应放行");
        assert_eq!(ok.channels, Some(22));
    }

    #[test]
    fn settle_plan_channels_keeps_old_behaviour_without_runtime_width() {
        // model.json 缺失（运行期通道数未知）时不能把请求改掉：沿用「从被处理通道推导」。
        let request = resolve_solve_request(&solve_inputs(None), "default").expect("resolve");
        let settled = settle_plan_channels(request, None).expect("settle");
        assert_eq!(settled.channels, None);
    }

    fn wav_bytes(samples: &[f64], sample_rate: u32) -> Vec<u8> {
        let data_bytes = (samples.len() * 2) as u32;
        let mut out = Vec::with_capacity(44 + samples.len() * 2);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&1u16.to_le_bytes()); // mono
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes()); // block align
        out.extend_from_slice(&16u16.to_le_bytes()); // bits
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_bytes.to_le_bytes());
        for sample in samples {
            let clamped = sample.clamp(-1.0, 1.0);
            let scaled = (clamped * 32767.0).round() as i32;
            out.extend_from_slice(&(scaled as i16).to_le_bytes());
        }
        out
    }

    fn tone(amplitude: f64, seconds: f64) -> Vec<f64> {
        let count = (f64::from(SAMPLE_RATE) * seconds).round() as usize;
        (0..count)
            .map(|index| {
                amplitude
                    * (2.0 * std::f64::consts::PI * TONE_HZ * index as f64 / f64::from(SAMPLE_RATE))
                        .sin()
            })
            .collect()
    }

    fn identity_plan_bytes() -> Vec<u8> {
        let mut design = PeqDesign::new(SAMPLE_RATE, DesignMode::ModalOnly).expect("design");
        design
            .add_channel(ChannelPeq::new("L", 0).expect("channel"))
            .expect("add channel");
        compile_peq_design(
            &design,
            &PlanCompileOptions {
                sample_rate: SAMPLE_RATE,
                block_size: 128,
                channels: 2,
                lane_gain_db: Vec::new(),
                lane_delay: Vec::new(),
            },
        )
        .expect("compile identity plan")
        .bytes
    }

    fn upload(store: &UploadStore, bytes: &[u8]) -> UploadRef {
        let (record, _) = store.save(bytes).expect("save upload");
        record.as_ref_record()
    }

    fn new_job(store: &UploadStore, baseline: &[u8], applied: &[u8]) -> NewJob {
        let plan = upload(store, &identity_plan_bytes());
        let baseline_ref = upload(store, baseline);
        let applied_ref = upload(store, applied);
        NewJob {
            kind: JOB_KIND_SINGLE_POINT_OFFLINE.to_string(),
            inputs: JobInputs {
                plan_sha: plan.sha256.clone(),
                baseline_upload_id: baseline_ref.upload_id.clone(),
                applied_upload_id: applied_ref.upload_id.clone(),
                centers_hz: vec![TONE_HZ],
                tolerance_db: 2.0,
                min_bands: 1,
            },
            baseline: baseline_ref,
            applied: applied_ref,
        }
    }

    fn wait_terminal(
        service: &JobManagerCalibration,
        job_id: &str,
        timeout: Duration,
    ) -> JobRecord {
        let deadline = Instant::now() + timeout;
        loop {
            let record = service.job(job_id).expect("job detail");
            if record.state.is_terminal() {
                return record;
            }
            assert!(
                Instant::now() < deadline,
                "job {job_id} did not reach a terminal state in {timeout:?}; last={record:?}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn offline_pipeline_is_auditable_and_apply_is_two_phase() {
        let dir = temp_dir("pipeline");
        let store = UploadStore::new(&dir);
        let service = JobManagerCalibration::new(&dir).expect("backend");
        let samples = tone(0.5, 1.0);
        let job = new_job(
            &store,
            &wav_bytes(&samples, SAMPLE_RATE),
            &wav_bytes(&samples, SAMPLE_RATE),
        );
        let started = service.start_job(&job).expect("start job");
        // 返回时 worker 可能已经进入首个 stage（queued -> running），两者都是真实状态。
        assert!(
            matches!(started.state, JobState::Queued | JobState::Running),
            "unexpected initial state: {:?}",
            started.state
        );
        assert!(started.created_unix.is_some());
        let job_id = started.job_id.clone();

        let done = wait_terminal(&service, &job_id, Duration::from_secs(60));
        assert_eq!(
            done.state,
            JobState::Succeeded,
            "job error: {:?}",
            done.error
        );
        assert_eq!(done.verdict.as_deref(), Some("PASS"));
        assert_eq!(done.progress, Some(1.0));
        assert!(done.created_unix.unwrap_or(0) > 0);
        assert!(done.updated_unix.unwrap_or(0) >= done.created_unix.unwrap_or(0));
        assert!(done.error.is_none());

        // 5 个步骤与产物 sha 都来自真实 ledger（不是编的）。
        assert_eq!(done.steps.len(), 5);
        let step_names: Vec<&str> = done.steps.iter().map(|step| step.name.as_str()).collect();
        assert_eq!(
            step_names,
            ["validate", "compile", "levels", "closed_loop", "bundle"]
        );
        for step in ["compile", "levels", "closed_loop", "bundle"] {
            let found = done
                .steps
                .iter()
                .find(|item| item.name == step)
                .and_then(|item| item.sha256.clone());
            assert!(
                found.is_some(),
                "step {step} must carry its artifact sha256"
            );
        }

        // 白名单产物 + manifest 审计。
        let names: Vec<&str> = done
            .artifacts
            .iter()
            .map(|artifact| artifact.name.as_str())
            .collect();
        for expected in [
            "plan.bin",
            "predicted.json",
            "observed.json",
            "report.json",
            "artifacts.manifest.json",
        ] {
            assert!(
                names.contains(&expected),
                "missing artifact {expected}: {names:?}"
            );
        }
        assert!(done
            .artifacts
            .iter()
            .all(|artifact| { artifact.sha256.len() == 64 && artifact.bytes > 0 }));
        let report_bytes = service
            .read_artifact(&job_id, "report.json")
            .expect("report artifact");
        let report_sha = done
            .artifacts
            .iter()
            .find(|artifact| artifact.name == "report.json")
            .map(|artifact| artifact.sha256.clone())
            .expect("report artifact record");
        assert_eq!(sha256_hex(&report_bytes), report_sha);
        let report: Value = serde_json::from_slice(&report_bytes).expect("report json");
        assert_eq!(
            report["schema"],
            serde_json::json!("khaen-closed-loop-report/v1")
        );
        let manifest_bytes = service
            .read_artifact(&job_id, "artifacts.manifest.json")
            .expect("manifest artifact");
        let manifest: Value = serde_json::from_slice(&manifest_bytes).expect("manifest json");
        assert_eq!(
            manifest["schema"],
            serde_json::json!("khaen-calibration-artifacts/v1")
        );

        // 实测/模拟分离（合同要求：模拟不得写成实测）。
        let result = done.result.expect("job result");
        let measured = result.measured.expect("measured block");
        assert_eq!(measured.baseline_upload_id, job.inputs.baseline_upload_id);
        assert_eq!(measured.applied_upload_id, job.inputs.applied_upload_id);
        assert_eq!(measured.sample_rate_hz, SAMPLE_RATE);
        let simulated = result.simulated.expect("simulated block");
        assert_eq!(simulated.plan_sha256, job.inputs.plan_sha);
        assert!(result.plan.is_some());

        // /api/status 来源：接线、无 active、最近 job + verdict。
        let status = service.status().expect("status");
        assert!(status.wired);
        assert!(status.active_job.is_none());
        assert_eq!(status.last_job_id.as_deref(), Some(job_id.as_str()));
        assert_eq!(status.last_verdict.as_deref(), Some("PASS"));
        let page = service
            .list_jobs(&JobQuery {
                limit: 20,
                offset: 0,
            })
            .expect("list jobs");
        assert_eq!(page.total, 1);
        assert_eq!(page.jobs[0].created_unix, done.created_unix);
        assert_eq!(page.jobs[0].progress, Some(1.0));

        // apply 两阶段：产物 -> 控制面 plan 引用（sha 与文件一致）。
        let apply_plan = service.apply(&job_id).expect("apply phase 1");
        assert_eq!(apply_plan.plan_sha256, simulated.plan_sha256);
        assert!(apply_plan.plan_path.ends_with(Path::new("plan/plan.bin")));
        let applied = service
            .apply_committed(
                &job_id,
                &AppliedVersion {
                    version: 1,
                    graph_id: simulated.graph_id.clone(),
                    previous_version: None,
                },
            )
            .expect("apply committed");
        assert_eq!(applied.apply.state, ApplyState::Applied);
        assert_eq!(applied.apply.applied_version, Some(1));
        assert!(applied.apply.applied_at.is_some());
        // 没有更旧版本 -> 回滚必须如实拒绝（不是假成功）。
        let no_target = service.rollback(&job_id).expect_err("no previous version");
        assert_eq!(no_target.code(), "rollback_unavailable");
        // 有旧版本时，回滚第一阶段给出目标版本；commit 后 job 记录 rolled_back。
        let reapplied = service
            .apply_committed(
                &job_id,
                &AppliedVersion {
                    version: 2,
                    graph_id: simulated.graph_id.clone(),
                    previous_version: Some(1),
                },
            )
            .expect("apply committed v2");
        assert_eq!(reapplied.apply.applied_version, Some(2));
        let target = service.rollback(&job_id).expect("rollback phase 1");
        assert_eq!(target.target_version, 1);
        let rolled_back = service
            .rollback_committed(
                &job_id,
                &AppliedVersion {
                    version: 3,
                    graph_id: simulated.graph_id.clone(),
                    previous_version: Some(1),
                },
            )
            .expect("rollback committed");
        assert_eq!(rolled_back.apply.state, ApplyState::RolledBack);
        assert_eq!(rolled_back.apply.applied_version, Some(3));

        // 审计索引跨实例持久化（daemon 重启后历史仍在，不要求自动 resume）。
        let reopened = JobManagerCalibration::new(&dir).expect("reopen backend");
        let persisted = reopened.job(&job_id).expect("persisted job");
        assert_eq!(persisted.state, JobState::Succeeded);
        assert_eq!(persisted.verdict.as_deref(), Some("PASS"));
        assert_eq!(persisted.artifacts.len(), done.artifacts.len());
        assert_eq!(
            reopened
                .list_jobs(&JobQuery {
                    limit: 20,
                    offset: 0
                })
                .expect("persisted list")
                .total,
            1
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_wav_fails_honestly_with_a_stable_code() {
        let dir = temp_dir("invalid-wav");
        let store = UploadStore::new(&dir);
        let service = JobManagerCalibration::new(&dir).expect("backend");
        let samples = tone(0.5, 1.0);
        let job = new_job(
            &store,
            b"this is not a RIFF/WAVE file",
            &wav_bytes(&samples, SAMPLE_RATE),
        );
        let started = service.start_job(&job).expect("start job");
        let done = wait_terminal(&service, &started.job_id, Duration::from_secs(60));
        assert_eq!(done.state, JobState::Failed);
        let error = done.error.expect("failed job must report an error");
        assert_eq!(error.code, "E_OFFLINE_JOB_INPUT");
        assert!(!error.message.is_empty());
        assert!(done.verdict.is_none());
        // 步骤状态必须诚实：失败发生在 validate 就只能是 validate=failed，其余 pending；
        // 绝不能因为终态 stage_index=stage_count 而把全部步骤标成 succeeded。
        assert_eq!(done.steps.len(), 5);
        assert_eq!(done.steps[0].state, StepState::Failed);
        assert!(done.steps[1..]
            .iter()
            .all(|step| step.state == StepState::Pending));
        // 失败 job 不可 apply：409 job_not_succeeded（不假成功）。
        let rejected = service
            .apply(&started.job_id)
            .expect_err("failed job apply");
        assert_eq!(rejected.code(), "job_not_succeeded");
        let status = service.status().expect("status");
        assert!(status.active_job.is_none());
        assert_eq!(status.last_job_id.as_deref(), Some(started.job_id.as_str()));
        assert!(status.last_verdict.is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    // ---- T390：REST step 与 steps 同口径（终态不再恒 null）----

    /// 造一个 measure job 的索引快照（只填 step 相关字段；其余继承 queued 默认值）。
    fn persisted_measure_job(
        state: JobState,
        stage_index: u32,
        failure_stage_index: Option<u32>,
        active_step: Option<&str>,
    ) -> PersistedJob {
        let mut job = PersistedJob::measure_queued(
            "job-0001".to_string(),
            "proj".to_string(),
            MeasureJobInputs::default(),
            1_700_000_000,
        );
        job.state = state.as_str().to_string();
        job.stage_index = stage_index;
        job.failure_stage_index = failure_stage_index;
        job.active_step = active_step.map(str::to_string);
        job
    }

    /// 造一个 solve job 的索引快照（同上）。
    fn persisted_solve_job(
        state: JobState,
        stage_index: u32,
        failure_stage_index: Option<u32>,
        active_step: Option<&str>,
    ) -> PersistedJob {
        let mut job = PersistedJob::solve_queued(
            "job-0002".to_string(),
            "plan-width".to_string(),
            solve_inputs(None),
            1_700_000_000,
        );
        job.state = state.as_str().to_string();
        job.stage_index = stage_index;
        job.failure_stage_index = failure_stage_index;
        job.active_step = active_step.map(str::to_string);
        job
    }

    /// 走真实 record()：step 只来自索引快照 + 冻结阶段表，不需要真跑 job（不测设备/不出声）。
    fn record_for(job: &PersistedJob) -> JobRecord {
        let dir = temp_dir("step-report");
        let service = JobManagerCalibration::new_with_mode(&dir, Some("offline"), None, None)
            .expect("backend");
        let record = service.record(job);
        let _ = fs::remove_dir_all(&dir);
        record
    }

    /// (name, state) 列表：断言 step 与 steps 不打架时用。
    fn step_states(record: &JobRecord) -> Vec<(&str, StepState)> {
        record
            .steps
            .iter()
            .map(|step| (step.name.as_str(), step.state))
            .collect()
    }

    #[test]
    fn measure_job_reports_the_running_stage_as_the_current_step() {
        let job = persisted_measure_job(JobState::Running, 1, None, Some("measure"));
        let record = record_for(&job);
        assert_eq!(record.state, JobState::Running);
        assert_eq!(record.active_step.as_deref(), Some("measure"));
        // 运行中 step 就是 steps 里标 Running 的那一个（同一套阶段名，不是新造字符串）。
        let running: Vec<&str> = record
            .steps
            .iter()
            .filter(|step| step.state == StepState::Running)
            .map(|step| step.name.as_str())
            .collect();
        assert_eq!(running, ["measure"], "steps: {:?}", step_states(&record));
    }

    #[test]
    fn succeeded_measure_job_reports_the_last_stage_instead_of_null() {
        // JobManager 终态会把快照的 stage 清成 None（active_step=None）——正是缺陷现场。
        let job = persisted_measure_job(JobState::Succeeded, 3, None, None);
        let record = record_for(&job);
        assert_eq!(record.active_step.as_deref(), Some("bundle"));
        assert!(record
            .steps
            .iter()
            .all(|step| step.state == StepState::Succeeded));
        // 与 steps 一致：最后一步就是它。
        assert_eq!(
            record.active_step.as_deref(),
            record.steps.last().map(|step| step.name.as_str())
        );
    }

    #[test]
    fn failed_measure_job_reports_the_failing_stage() {
        let job = persisted_measure_job(JobState::Failed, 3, Some(1), None);
        let record = record_for(&job);
        assert_eq!(record.active_step.as_deref(), Some("measure"));
        assert_eq!(
            step_states(&record),
            [
                ("validate", StepState::Succeeded),
                ("measure", StepState::Failed),
                ("bundle", StepState::Pending)
            ]
        );
    }

    #[test]
    fn queued_measure_job_that_entered_no_stage_reports_null_step() {
        let job = persisted_measure_job(JobState::Queued, 0, None, None);
        let record = record_for(&job);
        assert_eq!(record.active_step, None);
        assert!(record
            .steps
            .iter()
            .all(|step| step.state == StepState::Pending));
    }

    #[test]
    fn succeeded_solve_job_reports_the_last_stage_instead_of_null() {
        let record = record_for(&persisted_solve_job(JobState::Succeeded, 3, None, None));
        assert_eq!(record.active_step.as_deref(), Some("bundle"));
        assert_eq!(
            record.active_step.as_deref(),
            record.steps.last().map(|step| step.name.as_str())
        );
    }

    #[test]
    fn failed_solve_job_reports_the_failing_stage() {
        let job = persisted_solve_job(JobState::Failed, 3, Some(1), None);
        let record = record_for(&job);
        assert_eq!(record.active_step.as_deref(), Some("solve_g"));
        assert_eq!(
            step_states(&record),
            [
                ("validate", StepState::Succeeded),
                ("solve_g", StepState::Failed),
                ("bundle", StepState::Pending)
            ]
        );
    }

    #[test]
    fn an_unresolvable_failure_stage_is_reported_as_null_not_invented() {
        // 索引里没有可信的阶段记录（两个下标都越界）：null，不 panic、不编一个阶段名。
        let job = persisted_measure_job(JobState::Failed, 9, Some(9), None);
        assert_eq!(record_for(&job).active_step, None);
        // cancelled 没有 failure 记录时退回最后一个观测到的 index；终态 stage_index
        // 就是阶段总数（= 没有可信观测），同样如实给 null。
        let job = persisted_measure_job(JobState::Cancelled, 3, None, None);
        assert_eq!(record_for(&job).active_step, None);
    }

    fn rt_host_inputs() -> RtHostJobInputs {
        RtHostJobInputs {
            audible: true,
            channels: Some(vec![0, 1]),
            level_dbfs: Some(-12.0),
        }
    }

    #[test]
    fn rt_host_mode_selection_and_auto_degrade_are_honest() {
        // 纯解析：未设置/空/offline=离线；rt-host/rt_host/auto 各自语义；未知值 fail-closed。
        assert_eq!(parse_backend_mode(None), Ok(RequestedBackend::Offline));
        assert_eq!(parse_backend_mode(Some("")), Ok(RequestedBackend::Offline));
        assert_eq!(
            parse_backend_mode(Some("OFFLINE")),
            Ok(RequestedBackend::Offline)
        );
        assert_eq!(
            parse_backend_mode(Some("rt-host")),
            Ok(RequestedBackend::RtHost)
        );
        assert_eq!(
            parse_backend_mode(Some("rt_host")),
            Ok(RequestedBackend::RtHost)
        );
        assert_eq!(parse_backend_mode(Some("auto")), Ok(RequestedBackend::Auto));
        assert!(parse_backend_mode(Some("bogus")).is_err());
        assert!(parse_backend_mode(Some("off")).is_err());

        let dir = temp_dir("rt-host-mode");

        // offline 模式：rt-host 创建如实 503 not_wired，不排队假 job。
        let offline =
            JobManagerCalibration::new_with_mode(&dir, None, None, None).expect("offline backend");
        let rejected = offline
            .start_rt_host_job(&rt_host_inputs())
            .expect_err("offline mode must not queue a real measurement job");
        assert_eq!(
            rejected.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(rejected.code(), "not_wired");
        assert!(rejected.message().contains("KHAEN_CAL_BACKEND=rt-host"));
        let status = offline.status().expect("status");
        assert!(status.engine.unwrap_or_default().contains("offline"));
        assert!(
            status.reason.is_none(),
            "plain offline mode has no degrade reason"
        );
        assert!(offline.rt_host_inputs("job-0001").is_none());

        // rt-host 模式 + process 目标：服务可用（离线 job 不受影响），真实测量 503 +
        // status.reason 如实说明目标不对。
        let process_backend = JobManagerCalibration::new_with_mode(
            &dir,
            Some("rt-host"),
            Some((HostLink::process(), RtHostJobConfig::default())),
            None,
        )
        .expect("rt-host backend with process target");
        let status = process_backend.status().expect("status");
        assert!(status.engine.unwrap_or_default().contains("rt-host"));
        assert!(
            status
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("daemon-process")),
            "{:?}",
            status.reason
        );
        let rejected = process_backend
            .start_rt_host_job(&rt_host_inputs())
            .expect_err("process target must not queue a real measurement job");
        assert_eq!(rejected.code(), "not_wired");
        assert!(rejected.message().contains("daemon-process"));

        // auto + 连不上的 socket：降级 offline，status/job 错误都带真实原因（不静默）。
        let down = HostLink::new(
            HostLinkConfig::rt_host("/nonexistent/khaen-rt-host-test.sock")
                .with_timeout(Duration::from_millis(50)),
        );
        let auto = JobManagerCalibration::new_with_mode(
            &dir,
            Some("auto"),
            Some((down, RtHostJobConfig::default())),
            None,
        )
        .expect("auto backend");
        let status = auto.status().expect("status");
        assert!(status.engine.unwrap_or_default().contains("offline"));
        let reason = status.reason.expect("auto degrade must be reported");
        assert!(reason.contains("auto degraded"), "{reason}");
        let rejected = auto
            .start_rt_host_job(&rt_host_inputs())
            .expect_err("degraded auto mode must not queue a real measurement job");
        assert_eq!(rejected.code(), "not_wired");
        assert!(rejected.message().contains("auto degraded"), "{rejected}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn single_job_mutex_and_cancel_are_honest() {
        let dir = temp_dir("busy-cancel");
        let store = UploadStore::new(&dir);
        let service = JobManagerCalibration::new(&dir).expect("backend");
        // 60 s WAV 让 job 有足够时间停在 stage 里；取消是协作式的。
        let samples = tone(0.5, 60.0);
        let baseline = wav_bytes(&samples, SAMPLE_RATE);
        let job = new_job(&store, &baseline, &baseline);
        let started = service.start_job(&job).expect("start long job");
        // 单 job 互斥：第二个 job 在 active 期间必须 409 switch_busy。
        let second = new_job(&store, &baseline, &baseline);
        let busy = service
            .start_job(&second)
            .expect_err("second job must be busy");
        assert_eq!(busy.code(), "switch_busy");
        // 取消：如实进 cancelled 终态（若已完成则如实返回终态，不伪造 cancelled）。
        let cancelled = service.cancel(&started.job_id).expect("cancel");
        assert!(
            matches!(cancelled.state, JobState::Cancelled | JobState::Succeeded),
            "cancel must converge to a real terminal state, got {:?}",
            cancelled.state
        );
        if cancelled.state == JobState::Cancelled {
            assert!(cancelled.error.is_none());
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
