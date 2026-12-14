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
//!   - `measurement.json`：daemon 的采集索引（schema `CAPTURE_INDEX_SCHEMA`；同一工程分批
//!     测量时按声道**累加**，见「跨批次合并」一节）；
//! - `manifest.sha256`：工程根下的 sha256sum 清单（每行 `<sha256>  <相对路径>`），覆盖
//!   `measurement/` 下全部文件；bundle 会重读清单并逐行复算，任何不符即失败。
//!
//! job 目录（`jobs/job-NNNN/`）仍按既有约定持有 `capture/capture-index.json`（工程索引的
//! 拷贝，登记进 job ledger 与 `artifacts.manifest.json`）和 `report.json`（汇总报告，
//! 明确写 plan/design/applied = false）。旧 kind 的计划与行为不变（D-029）。
//!
//! # 跨批次合并（T365）
//!
//! 同一工程可以分批测：先 `channels=[0,1]`、再 `channels=[2,3,4,5,7]`。写 `measurement.json`
//! 前必须读回**上一份**索引并合并，否则第二份会把第一份整份覆盖——磁盘上的 ch0/ch1.wav 还在，
//! 索引却不再列它们，后续求解会以为"这些声道没测过"（2026-12-14 N150 真机实测：第二批之后
//! `front` 组求解直接 `E_SOLVE_NO_CHANNELS`）。
//!
//! 合并规则（只有"读得出来、认得 schema、属于同一工程、条目全部成形"才合并）：
//!
//! - 本次测到的声道：用本次 job 的 capture 条目**替换**旧条目（同声道以最新一次为准）；
//! - 本次没测的声道：**原样保留**旧条目（artifact/sha256/bytes/frames/recorded_unix 不变）；
//! - `points`/`frames`/`total_bytes`/`sample_rates_hz` 按**合并后**的全部捕获重算；
//! - `job_id` 记最后写入的 job；`tool_receipt` 保持最后一份的形状（兼容旧读端），另加加法字段
//!   `tool_receipts: [{job_id, artifact, sha256, bytes}, ...]`（按时间序，最多 32 条，超出丢最旧）、
//!   `merged: true` 与 `merged_from_jobs`（参与合并的 job，最多 32 条）；
//! - 上一份索引不存在/不是 JSON/schema 不认识/属于别的工程/条目畸形：**整份不合并**（不猜、
//!   不半份合并），索引退回"只用本次捕获"，原因写进 `merge_skipped_reason`。
//!
//! 合并只搬索引条目，**不重读旧 WAV**：旧字节的身份是产生它的 job 校验过的；`bundle` 会按索引
//! 逐份复算，文件被删/被改会在那里如实失败。manifest 仍由 `write_project_manifest` 按
//! `measurement/` 下真实文件重算，旧 WAV 天然被覆盖。
//!
//! # 逐采集测量声明（T371）
//!
//! 2026-12-14 N150 + MOTU + UMIK-1 真机实测暴露两件事：① 同一 -24 dBFS 扫频下各声道链路增益
//! 差 **13 dB**（前置峰值 93 dB SPL、顶置 98–101、低音炮 107.9），所以电平必须**逐通道**给；
//! ② 低音炮必须**带限**扫频（全带宽扫过炮后几乎全静音，分析报 `E_ANALYSIS_ONSET`）。在这之前
//! 索引里只有一个"项目级"刺激声明（来自请求），同一工程里用不同电平/不同频段测出来的通道
//! 没法一起求解，只能拆成两个工程。
//!
//! 所以索引的**每个 capture 条目**可以带两个加法字段（既有字段与 schema 不变）：
//!
//! - `level_dbfs`：该通道**实际**驱动电平（dBFS）；
//! - `sweep`：该通道**生效**的扫频声明，字段
//!   `start_hz/end_hz/seconds/fade_ms/repeats/repeat_gap_seconds/pre_seconds/post_seconds`；
//! - `stimulus_source`：逐字段的人读来源（哪个回执键、pre 的两半怎么相加），只供排障。
//!
//! **生效口径**：`sweep.pre_seconds` **已经包含设备 settle**——采集文件里扫频起点在
//! settle + pre（先起录、settle 之后才放扫频），所以这里写的是
//! `回执 sweep.pre_seconds + 回执 devices.settle_ms/1000`（µs 取整），与 T368（`154ce43`）
//! 在求解侧推导缺省 stimulus 的口径**完全一致**。分析侧因此不需要知道 settle、也不会重复加。
//!
//! **缺字段不编**：上游（回执）没给的字段就不写进索引，读侧回落到请求里的 `stimulus`，再否则
//! `StimulusSpec::default()`。`pre_seconds` 尤其严格：回执有 `sweep.pre_seconds` 但**没有**
//! `devices.settle_ms` 时不写（只写 pre 会少算整段 settle，正是 T368 那个坑），来源说明里写明原因。
//!
//! 取值优先级（回执内部）：逐采集键（T369 的 `captures[].level_dbfs`/`.sweep`）> 回执根键
//! （T370b 的 `levels[channel].level_dbfs`、根 `sweep`）> 不写。**合并（T365）时这些字段跟着
//! 每条 capture 走**：两个不同电平/频段的 job 合并后，每个 capture 保留自己那一份，互不覆盖。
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
// T366：采集设备以已保存的 MicProfile 为准（与 REST 层同一个状态目录下的 mic.json）。
use super::mic::{MicProfileLoad, MicProfileStore};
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
/// 环境变量：daemon 自己的播放设备（T366：编排测量时**显式**传给 worker）。
///
/// 未设置/空 = 不传 `--playback-device`（保留 worker 自己的缺省 `default`）。生产上与 rt-host 的
/// `KHAEN_ALSA_DEVICE` 同名同值，但必须写进 daemon 自己的 `/etc/khaen/daemon.env`——**不靠**
/// daemon 环境里恰好有 worker 需要的那两个变量（`KHAEN_UMIK_DEVICE` 只写在 rt-host 的 env 里）。
pub const PLAYBACK_DEVICE_ENV: &str = "KHAEN_ALSA_DEVICE";
/// 单次测量最多允许的通道数（与 rt-host 运行时上限同源）。
pub const MAX_MEASURE_CHANNELS: usize = RT_HOST_MAX_CHANNELS;
/// 测量采样率白名单（与 JobRequest 的部署口径一致）。
pub const ALLOWED_SAMPLE_RATES: [u32; 4] = [44_100, 48_000, 88_200, 96_000];
/// 索引里 `tool_receipts` 最多保留的回执条数（跨批次累加，超出丢最旧）。
pub const MAX_TOOL_RECEIPTS: usize = 32;
/// 索引里 `merged_from_jobs` 最多列出的 job 数（超出丢最旧）。
pub const MAX_MERGED_JOBS: usize = 32;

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

/// measure-only job 的配置（工程根 + 默认工程 + 工具适配器 + MicProfile 存储）。
#[derive(Clone)]
pub struct MeasureJobConfig {
    /// 工程根（daemon 状态目录下的 `projects/`）。
    pub projects_root: PathBuf,
    /// 默认工程 id（`KHAEN_CAL_MEASURE_PROJECT`）。
    pub default_project: String,
    /// 测量工具适配器。
    pub tool: Arc<dyn MeasureTool>,
    /// MicProfile 存储（T366b：与 daemon/REST 层**同一个**实例；采集设备只看它）。
    ///
    /// 显式注入而不是从 `projects_root` 推导状态目录：推导是隐式约定，布局一变就静默退回
    /// worker 的 `hw:0,0` 缺省（新装机器上采到的往往是 MOTU 自己的输入）。
    pub mic_profile: MicProfileStore,
}

impl MeasureJobConfig {
    /// 构造（默认工程从环境变量读一次，缺省 `default`）。
    ///
    /// `mic_profile` 是调用方手里那个 `MicProfileStore`（生产上即 `JobManagerCalibration`
    /// 与 REST 层共用的实例）：测量 job 的采集设备只从它读，见 [`Self::capture_device`]。
    pub fn new(
        projects_root: PathBuf,
        tool: Arc<dyn MeasureTool>,
        mic_profile: MicProfileStore,
    ) -> Self {
        Self {
            projects_root,
            default_project: default_project_from_env(),
            tool,
            mic_profile,
        }
    }

    /// 本 job 显式传给 worker 的采集设备（T366）：**以已保存的 MicProfile.device 为准**。
    ///
    /// 只从注入的 [`MicProfileStore`] 读（与 REST 层同一个状态目录/实例）；没有可用 profile 时
    /// 给 None——不猜设备，worker 退回自己的缺省 `hw:0,0`（新装机器上那通常是 MOTU 自己的输入，
    /// 采回来近似静音、质量门必然失败，2026-12-14 真机排查）。
    fn capture_device(&self) -> Option<String> {
        capture_device_from_profile(&self.mic_profile.load())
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

/// 规范化 ALSA 设备名：trim；空/缺失 = None（**不编**默认值，让 worker 用它自己的缺省）。
fn normalize_device_name(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// daemon 编排测量时显式传给 worker 的播放设备（T366）：只读 daemon 自己的
/// `KHAEN_ALSA_DEVICE`（未设置/空 = None = 不传，保留 worker 缺省）。
///
/// 不去猜 MOTU 的名字：设备名按机器而变（N150 上是 `hw:CARD=UltraLitemk5,DEV=0`），猜错比
/// 不传更糟——worker 会拿一个打不开的设备名失败，而不是退回它自己的缺省。
fn playback_device_from_env() -> Option<String> {
    let raw = std::env::var(PLAYBACK_DEVICE_ENV).ok();
    normalize_device_name(raw.as_deref())
}

/// 采集设备（T366）：已保存 `MicProfile.device`（如 `hw:CARD=U18dB,DEV=0`）；读不到 profile 就是
/// None（不编设备名，worker 退回自己的缺省 `hw:0,0`）。
fn capture_device_from_profile(load: &MicProfileLoad) -> Option<String> {
    load.profile
        .as_ref()
        .and_then(|profile| normalize_device_name(Some(profile.device.as_str())))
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

    /// 本 job 要发给测量 worker 的请求（T366：设备在这里**显式**填好，不靠环境里恰好有）。
    ///
    /// - `capture_device`：已保存 MicProfile 的 `device`（读不到 = None，worker 用自己的缺省）；
    /// - `playback_device`：daemon 自己的 `KHAEN_ALSA_DEVICE`（未设置 = None）。
    fn measure_request(&self, project: &str, measurement_dir: &Path) -> MeasureRequest {
        MeasureRequest {
            project: project.to_string(),
            measurement_dir: measurement_dir.to_path_buf(),
            channels: self.inputs.channels.clone(),
            level_dbfs: self.inputs.level_dbfs,
            sample_rate_hz: self.inputs.sample_rate_hz,
            audible: true,
            playback_device: playback_device_from_env(),
            capture_device: self.config.capture_device(),
        }
    }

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
        // T366：设备显式传给 worker（采集以 MicProfile 为准、播放取 daemon 自己的
        // KHAEN_ALSA_DEVICE），不依赖 daemon 环境里恰好有 worker 需要的那两个缺省变量。
        let request = self.measure_request(&project, &measurement_dir);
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
        // T371：每份采集自己的电平/扫频声明（回执畸形就失败，不把猜出来的声明写进工程索引）。
        let declarations = receipt_stimulus_declarations(&receipt)
            .map_err(|reason| StageFailure::failed(E_MEASURE_CAPTURE, reason))?;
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
        // T365：同一工程分批测量要"累加"——写索引前读回上一份工程索引，把本次没测的声道并进来
        // （同声道以本次为准）。上一份读不出来就整份不合并（不猜），原因写进索引供排查。
        let index_path = measurement_dir.join(PROJECT_MEASUREMENT_INDEX);
        let previous_index = read_previous_index(&index_path, &project);
        let job_id = ctx.job_id().to_string();
        let index = capture_index_json(
            &job_id,
            &project,
            &receipt,
            &receipt_bytes,
            &verified,
            &declarations,
            previous_index,
        );
        let index_bytes = serde_json::to_vec_pretty(&index).map_err(|error| {
            StageFailure::failed(
                E_MEASURE_CAPTURE,
                format!("cannot serialize the measurement index: {error}"),
            )
        })?;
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

// ---------------------------------------------------------------------------
// 逐采集测量声明（T371）：电平 / 扫频形状从回执搬进索引，每条 capture 各带自己的那一份
// ---------------------------------------------------------------------------

/// 一层扫频声明（回执根键 `sweep` 与 T369 的逐采集 `captures[].sweep` 同形状）。
///
/// 八个字段全部 `Option`：上游没给就不写进索引，读侧回落（T371：不编、不猜）。
#[derive(Clone, Debug, Default, PartialEq)]
struct SweepDeclaration {
    start_hz: Option<f64>,
    end_hz: Option<f64>,
    seconds: Option<f64>,
    fade_ms: Option<f64>,
    repeats: Option<u32>,
    repeat_gap_seconds: Option<f64>,
    pre_seconds: Option<f64>,
    post_seconds: Option<f64>,
}

impl SweepDeclaration {
    /// 一个字段都没有（上游什么都没声明 -> 不写 `sweep` 键）。
    fn is_empty(&self) -> bool {
        self.start_hz.is_none()
            && self.end_hz.is_none()
            && self.seconds.is_none()
            && self.fade_ms.is_none()
            && self.repeats.is_none()
            && self.repeat_gap_seconds.is_none()
            && self.pre_seconds.is_none()
            && self.post_seconds.is_none()
    }

    /// 只写有的字段（不补默认值）。
    fn to_json(&self) -> Value {
        let mut object = serde_json::Map::new();
        if let Some(value) = self.start_hz {
            object.insert("start_hz".to_string(), json!(value));
        }
        if let Some(value) = self.end_hz {
            object.insert("end_hz".to_string(), json!(value));
        }
        if let Some(value) = self.seconds {
            object.insert("seconds".to_string(), json!(value));
        }
        if let Some(value) = self.fade_ms {
            object.insert("fade_ms".to_string(), json!(value));
        }
        if let Some(value) = self.repeats {
            object.insert("repeats".to_string(), json!(value));
        }
        if let Some(value) = self.repeat_gap_seconds {
            object.insert("repeat_gap_seconds".to_string(), json!(value));
        }
        if let Some(value) = self.pre_seconds {
            object.insert("pre_seconds".to_string(), json!(value));
        }
        if let Some(value) = self.post_seconds {
            object.insert("post_seconds".to_string(), json!(value));
        }
        Value::Object(object)
    }
}

/// 一份采集的测量声明（T371）：回执为这个通道实际用的电平与扫频形状 + 人读来源。
#[derive(Clone, Debug, Default, PartialEq)]
struct CaptureStimulus {
    /// DAC 通道（从回执里按它取声明）。
    channel: u32,
    /// 该通道实际驱动电平（dBFS；None = 回执没给，不写）。
    level_dbfs: Option<f64>,
    /// 该通道生效的扫频声明（`pre_seconds` 已含设备 settle）。
    sweep: SweepDeclaration,
    /// 逐字段来源（写进索引 `captures[].stimulus_source`，人读排障用）。
    source: serde_json::Map<String, Value>,
}

impl CaptureStimulus {
    /// 什么都取不到（回执没声明）：索引条目里不加任何 T371 字段。
    fn is_empty(&self) -> bool {
        self.level_dbfs.is_none() && self.sweep.is_empty() && self.source.is_empty()
    }
}

/// 微秒取整：settle 只到 ms 精度，取整不损失真实信息，也避免 `2.7000000000000002`
/// （与 T368 在 solve_job 里推导 pre_seconds 的写法同口径）。
fn round_microseconds(seconds: f64) -> f64 {
    (seconds * 1_000_000.0).round() / 1_000_000.0
}

/// 读一个 JSON 数字（整数/浮点都算）。缺失或 `null` = 上游没给（`Ok(None)`）；
/// 类型不对或非有限 = 回执畸形（`Err`，不猜）。
fn receipt_number(value: Option<&Value>, key: &str) -> Result<Option<f64>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(raw) => {
            let number = raw
                .as_f64()
                .ok_or_else(|| format!("{key} is not a JSON number ({raw})"))?;
            if !number.is_finite() {
                return Err(format!("{key} is not finite ({number})"));
            }
            Ok(Some(number))
        }
    }
}

/// 读一个计数字段（整数或整值浮点）。
fn receipt_count(value: Option<&Value>, key: &str) -> Result<Option<u32>, String> {
    let Some(number) = receipt_number(value, key)? else {
        return Ok(None);
    };
    if number < 0.0 || number.fract() != 0.0 || number > f64::from(u32::MAX) {
        return Err(format!(
            "{key} is {number}, but a repeat count must be a non-negative integer <= {}",
            u32::MAX
        ));
    }
    Ok(Some(number as u32))
}

/// 解析一层扫频声明（回执 `sweep` / 索引 `captures[].sweep` 同形状）。
///
/// 只认八个已知键：未知键**忽略**（将来加字段不至于让读取方失败）；类型不对整份拒绝。
fn sweep_from_object(
    object: &serde_json::Map<String, Value>,
    context: &str,
) -> Result<SweepDeclaration, String> {
    Ok(SweepDeclaration {
        start_hz: receipt_number(object.get("start_hz"), &format!("{context}.start_hz"))?,
        end_hz: receipt_number(object.get("end_hz"), &format!("{context}.end_hz"))?,
        seconds: receipt_number(object.get("seconds"), &format!("{context}.seconds"))?,
        fade_ms: receipt_number(object.get("fade_ms"), &format!("{context}.fade_ms"))?,
        repeats: receipt_count(object.get("repeats"), &format!("{context}.repeats"))?,
        repeat_gap_seconds: receipt_number(
            object.get("repeat_gap_seconds"),
            &format!("{context}.repeat_gap_seconds"),
        )?,
        pre_seconds: receipt_number(object.get("pre_seconds"), &format!("{context}.pre_seconds"))?,
        post_seconds: receipt_number(
            object.get("post_seconds"),
            &format!("{context}.post_seconds"),
        )?,
    })
}

/// 回执里一条 `levels[]`（T370b）：通道 + 有效电平 + 来源字符串。
struct ReceiptLevel {
    channel: u32,
    level_dbfs: f64,
    origin: Option<String>,
}

/// 从回执里取每份采集的生效声明（T371），顺序/通道与 `receipt.captures` 一致。
///
/// 优先级：逐采集键（`captures[].level_dbfs` / `captures[].sweep`）> 回执根键
/// （`levels[channel].level_dbfs`、`level_dbfs`、`sweep`）> 不写。`pre_seconds` 最后再加上
/// `devices.settle_ms`（T368 口径：采集里扫频起点在 settle + pre）。
fn receipt_stimulus_declarations(
    receipt: &super::measure_tool::ToolReceipt,
) -> Result<Vec<CaptureStimulus>, String> {
    let context = "the measurement tool receipt";
    let Some(object) = receipt.raw.as_object() else {
        return Ok(Vec::new());
    };
    // 回执根键：这批测量共用的扫频形状（老 worker 只有这一份）。
    let root_sweep = match object.get("sweep") {
        None | Some(Value::Null) => None,
        Some(Value::Object(sweep)) => Some(sweep_from_object(sweep, &format!("{context} sweep"))?),
        Some(raw) => {
            return Err(format!(
                "{context} field sweep is not a JSON object ({raw})"
            ))
        }
    };
    let root_level = receipt_number(object.get("level_dbfs"), &format!("{context} level_dbfs"))?;
    let settle_ms = receipt_number(
        object
            .get("devices")
            .and_then(|devices| devices.get("settle_ms")),
        &format!("{context} devices.settle_ms"),
    )?;
    let levels = receipt_levels(object, context)?;
    let raw_captures: &[Value] = object
        .get("captures")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut declarations = Vec::with_capacity(receipt.captures.len());
    for capture in &receipt.captures {
        let channel = capture.channel;
        let channel_context = format!("{context} captures[channel={channel}]");
        let capture_object = raw_captures.iter().find_map(|entry| {
            let map = entry.as_object()?;
            let raw_channel = map.get("channel").and_then(Value::as_u64)?;
            (u32::try_from(raw_channel).ok() == Some(channel)).then_some(map)
        });
        let mut source = serde_json::Map::new();
        // 电平：逐采集 > levels[channel] > 根键 > 不写。
        let mut level_dbfs = None;
        if let Some(map) = capture_object {
            if let Some(level) = receipt_number(
                map.get("level_dbfs"),
                &format!("{channel_context}.level_dbfs"),
            )? {
                level_dbfs = Some(level);
                source.insert(
                    "level_dbfs".to_string(),
                    json!(format!(
                        "{channel_context}.level_dbfs (T369 per-capture level)"
                    )),
                );
            }
        }
        if level_dbfs.is_none() {
            if let Some(entry) = levels.iter().find(|entry| entry.channel == channel) {
                level_dbfs = Some(entry.level_dbfs);
                let origin = entry
                    .origin
                    .as_deref()
                    .map(|origin| format!(", origin {origin}"))
                    .unwrap_or_default();
                source.insert(
                    "level_dbfs".to_string(),
                    json!(format!(
                        "{context} levels[channel={channel}] level_dbfs {}{origin} (T370b per-channel level)",
                        entry.level_dbfs
                    )),
                );
            }
        }
        if level_dbfs.is_none() {
            if let Some(level) = root_level {
                level_dbfs = Some(level);
                source.insert(
                    "level_dbfs".to_string(),
                    json!(format!(
                        "{context} level_dbfs {level} (the global level of this job: the receipt declares no per-channel level)"
                    )),
                );
            }
        }
        // 扫频形状：逐采集 > 根键 > 不写。
        let mut sweep = SweepDeclaration::default();
        let mut sweep_context = None;
        if let Some(map) = capture_object {
            match map.get("sweep") {
                None | Some(Value::Null) => {}
                Some(Value::Object(inner)) => {
                    let inner_context = format!("{channel_context}.sweep");
                    sweep = sweep_from_object(inner, &inner_context)?;
                    sweep_context = Some(format!("{inner_context} (T369 per-capture sweep)"));
                }
                Some(raw) => {
                    return Err(format!(
                        "{channel_context}.sweep is not a JSON object ({raw})"
                    ))
                }
            }
        }
        // 逐采集的 sweep 是空对象（什么都没声明）时不算声明，仍然回落到根键。
        if sweep.is_empty() {
            sweep_context = None;
            if let Some(inner) = &root_sweep {
                sweep = inner.clone();
                sweep_context = Some(format!(
                    "{context} sweep (the shared sweep declaration of this job)"
                ));
            }
        }
        // pre_seconds：采集里扫频起点 = settle + pre，所以写进索引的值必须把 settle 加进去
        // （T368 / 154ce43 同口径）。两半缺一半就不写：只写 sweep.pre_seconds 会少算整段
        // settle，正是 T368 在真机上踩到的坑。
        if let Some(pre) = sweep.pre_seconds {
            let sweep_origin = sweep_context.as_deref().unwrap_or(&channel_context);
            match settle_ms {
                Some(settle_ms) => {
                    let derived = round_microseconds(pre + settle_ms / 1000.0);
                    sweep.pre_seconds = Some(derived);
                    source.insert(
                        "pre_seconds".to_string(),
                        json!(format!(
                            "{sweep_origin}.pre_seconds {pre} + {context} devices.settle_ms {settle_ms}/1000 = {derived} s: in the capture the sweep starts at settle + pre, so readers use this value as the playback start and never add settle again"
                        )),
                    );
                }
                None => {
                    sweep.pre_seconds = None;
                    source.insert(
                        "pre_seconds".to_string(),
                        json!(format!(
                            "omitted: {sweep_origin}.pre_seconds is {pre} but {context} has no devices.settle_ms, and sweep.pre_seconds alone would under-declare the playback start by the whole settle time (T368); readers fall back to the request instead of guessing"
                        )),
                    );
                }
            }
        }
        if let Some(origin) = sweep_context {
            if !sweep.is_empty() {
                source.insert("sweep".to_string(), json!(origin));
            }
        }
        declarations.push(CaptureStimulus {
            channel,
            level_dbfs,
            sweep,
            source,
        });
    }
    Ok(declarations)
}

/// 回执的 `levels[]`（T370b 逐通道有效电平与来源）；畸形一律拒绝（不猜）。
fn receipt_levels(
    object: &serde_json::Map<String, Value>,
    context: &str,
) -> Result<Vec<ReceiptLevel>, String> {
    let Some(raw) = object.get("levels") else {
        return Ok(Vec::new());
    };
    if raw.is_null() {
        return Ok(Vec::new());
    }
    let entries = raw
        .as_array()
        .ok_or_else(|| format!("{context} field levels is not a JSON array ({raw})"))?;
    let mut levels = Vec::with_capacity(entries.len());
    for (position, entry) in entries.iter().enumerate() {
        let map = entry
            .as_object()
            .ok_or_else(|| format!("{context} levels[{position}] is not a JSON object"))?;
        let channel = map
            .get("channel")
            .and_then(Value::as_u64)
            .and_then(|channel| u32::try_from(channel).ok())
            .ok_or_else(|| {
                format!("{context} levels[{position}] has no unsigned integer field channel")
            })?;
        let level_dbfs = receipt_number(
            map.get("level_dbfs"),
            &format!("{context} levels[{position}].level_dbfs"),
        )?
        .ok_or_else(|| format!("{context} levels[{position}] has no numeric field level_dbfs"))?;
        let origin = match map.get("origin") {
            None | Some(Value::Null) => None,
            Some(Value::String(origin)) => Some(origin.clone()),
            Some(other) => {
                return Err(format!(
                    "{context} levels[{position}].origin is not a JSON string ({other})"
                ))
            }
        };
        levels.push(ReceiptLevel {
            channel,
            level_dbfs,
            origin,
        });
    }
    Ok(levels)
}

/// 本次 job 校验过的捕获 -> 索引条目（形状与上一份索引里的 captures 完全一致 + T371 加法字段）。
///
/// 逐采集声明按**声道**挂到对应条目上：合并时每条 capture 各带自己那一份电平/频段，
/// 不同 job 之间互不覆盖。
fn captured_entries(verified: &[VerifiedCapture], declarations: &[CaptureStimulus]) -> Vec<Value> {
    verified
        .iter()
        .map(|capture| {
            let mut entry = json!({
                "channel": capture.channel,
                "artifact": capture.artifact,
                "bytes": capture.bytes,
                "sha256": capture.sha256,
                "sample_rate_hz": capture.sample_rate_hz,
                "channels": capture.channels,
                "frames": capture.frames,
                "recorded_unix": capture.recorded_unix,
            });
            // 回执什么都没声明就不加任何 T371 字段（读侧回落到请求/缺省，绝不编）。
            if let Some(declaration) = declarations
                .iter()
                .find(|declaration| declaration.channel == capture.channel)
                .filter(|declaration| !declaration.is_empty())
            {
                if let Some(level) = declaration.level_dbfs {
                    entry["level_dbfs"] = json!(level);
                }
                if !declaration.sweep.is_empty() {
                    entry["sweep"] = declaration.sweep.to_json();
                }
                if !declaration.source.is_empty() {
                    entry["stimulus_source"] = Value::Object(declaration.source.clone());
                }
            }
            entry
        })
        .collect()
}

/// 上一份工程索引的读取结果（T365 跨批次合并的来源）。
enum PreviousIndex {
    /// 可合并的旧索引内容。
    Usable(MergeSource),
    /// 不合并的原因（人读；原样写进索引的 `merge_skipped_reason`）。
    Unusable(String),
}

/// 可合并的上一份索引：旧捕获条目 + 写入历史（都按时间序，供累加）。
struct MergeSource {
    /// 规范化后的旧捕获条目（本次没测的声道原样保留）。
    captures: Vec<Value>,
    /// 旧索引里参与过合并的 job（`merged_from_jobs` 的前缀）。
    jobs: Vec<String>,
    /// 旧索引的回执历史（`tool_receipts` 的前缀）。
    receipts: Vec<Value>,
}

/// 合并结果（写索引用）：捕获条目 + 历史 + 是否真的合并 / 不合并的原因。
struct IndexMerge {
    captures: Vec<Value>,
    merged: bool,
    jobs: Vec<String>,
    receipts: Vec<Value>,
    skipped_reason: Option<String>,
}

/// 读上一份工程索引；文件不存在也是 `Unusable`（第一次测量本来就没有可合并的东西）。
fn read_previous_index(index_path: &Path, project: &str) -> PreviousIndex {
    let bytes = match fs::read(index_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return PreviousIndex::Unusable(format!(
                "no previous measurement index at {}: this job is the first measurement recorded for project {project:?}",
                index_path.display()
            ))
        }
        Err(error) => {
            return PreviousIndex::Unusable(format!(
                "the previous measurement index {} cannot be read: {error}",
                index_path.display()
            ))
        }
    };
    let raw: Value = match serde_json::from_slice(&bytes) {
        Ok(raw) => raw,
        Err(error) => {
            return PreviousIndex::Unusable(format!(
                "the previous measurement index {} is not valid JSON: {error}",
                index_path.display()
            ))
        }
    };
    match parse_previous_index(&raw, project) {
        Ok(source) => PreviousIndex::Usable(source),
        Err(reason) => PreviousIndex::Unusable(reason),
    }
}

/// 纯函数：解析上一份索引（畸形一律 Err 原因；不做任何"尽量用"的猜测）。
fn parse_previous_index(raw: &Value, project: &str) -> Result<MergeSource, String> {
    let object = raw
        .as_object()
        .ok_or_else(|| "the previous measurement index is not a JSON object".to_string())?;
    let schema = object.get("schema").and_then(Value::as_str).unwrap_or("");
    if schema != CAPTURE_INDEX_SCHEMA {
        return Err(format!(
            "the previous measurement index schema {schema:?} is not {CAPTURE_INDEX_SCHEMA:?}"
        ));
    }
    let previous_project = object.get("project").and_then(Value::as_str).unwrap_or("");
    if previous_project != project {
        return Err(format!(
            "the previous measurement index belongs to project {previous_project:?}, not {project:?}: refusing to merge captures across projects"
        ));
    }
    let job_id = object
        .get("job_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|job_id| !job_id.is_empty())
        .ok_or_else(|| {
            "the previous measurement index has no non-empty string field job_id".to_string()
        })?
        .to_string();
    let captures = object
        .get("captures")
        .and_then(Value::as_array)
        .ok_or_else(|| "the previous measurement index has no captures array".to_string())?;
    let mut normalized = Vec::with_capacity(captures.len());
    let mut seen: Vec<u32> = Vec::with_capacity(captures.len());
    for (position, capture) in captures.iter().enumerate() {
        let (channel, entry) = normalize_previous_capture(capture, position)?;
        if seen.contains(&channel) {
            return Err(format!(
                "the previous measurement index lists channel {channel} twice (captures[{position}]): a merged index must keep exactly one capture per channel"
            ));
        }
        seen.push(channel);
        normalized.push(entry);
    }
    let jobs = previous_jobs(object, &job_id)?;
    let receipts = previous_receipts(object, &job_id)?;
    Ok(MergeSource {
        captures: normalized,
        jobs,
        receipts,
    })
}

/// 规范化一条旧捕获条目（只认本索引自己写的字段；值原样保留，畸形整条拒绝）。
fn normalize_previous_capture(capture: &Value, position: usize) -> Result<(u32, Value), String> {
    let context = format!("the previous measurement index captures[{position}]");
    let object = capture
        .as_object()
        .ok_or_else(|| format!("{context} is not a JSON object"))?;
    let channel = u32::try_from(index_field_u64(object, "channel", &context)?)
        .map_err(|_| format!("{context} channel does not fit u32"))?;
    let artifact = index_field_str(object, "artifact", &context)?.to_string();
    if !is_normal_relative_path(&artifact) {
        return Err(format!(
            "{context} artifact {artifact:?} is not a normal relative path: refusing to carry a capture path that can escape the project measurement directory"
        ));
    }
    let sha256 = index_field_sha256(object, &context)?;
    let bytes = index_field_u64(object, "bytes", &context)?;
    if bytes == 0 || bytes > MAX_CAPTURE_WAV_BYTES {
        return Err(format!(
            "{context} bytes {bytes} is outside 1..={MAX_CAPTURE_WAV_BYTES}"
        ));
    }
    let sample_rate_hz = u32::try_from(index_field_u64(object, "sample_rate_hz", &context)?)
        .map_err(|_| format!("{context} sample_rate_hz does not fit u32"))?;
    if sample_rate_hz == 0 {
        return Err(format!("{context} sample_rate_hz is 0"));
    }
    let channels = u16::try_from(index_field_u64(object, "channels", &context)?)
        .map_err(|_| format!("{context} channels does not fit u16"))?;
    if !(1..=8).contains(&channels) {
        return Err(format!("{context} channels {channels} is outside 1..=8"));
    }
    let frames = index_field_u64(object, "frames", &context)?;
    if frames == 0 {
        return Err(format!("{context} frames is 0"));
    }
    let recorded_unix = index_field_u64(object, "recorded_unix", &context)?;
    let mut entry = json!({
        "channel": channel,
        "artifact": artifact,
        "bytes": bytes,
        "sha256": sha256,
        "sample_rate_hz": sample_rate_hz,
        "channels": channels,
        "frames": frames,
        "recorded_unix": recorded_unix,
    });
    // T371：逐采集声明跟着条目走——两个不同电平/频段的 job 合并后，每条 capture 保留
    // 自己那一份。形状不对就整份不合并（与本函数其余字段同一判据：不猜、不平半份）。
    if let Some(raw) = object.get("level_dbfs") {
        let level = raw
            .as_f64()
            .filter(|level| level.is_finite())
            .ok_or_else(|| format!("{context} level_dbfs is not a finite number ({raw})"))?;
        entry["level_dbfs"] = json!(level);
    }
    if let Some(raw) = object.get("sweep") {
        let sweep = raw
            .as_object()
            .ok_or_else(|| format!("{context} sweep is not a JSON object ({raw})"))?;
        // 只校验已知字段的类型；未知键原样保留（将来加字段不会在合并时被丢掉）。
        sweep_from_object(sweep, &format!("{context} sweep"))?;
        entry["sweep"] = raw.clone();
    }
    if let Some(raw) = object.get("stimulus_source") {
        let source = raw
            .as_object()
            .ok_or_else(|| format!("{context} stimulus_source is not a JSON object ({raw})"))?;
        if let Some((key, value)) = source.iter().find(|(_, value)| !value.is_string()) {
            return Err(format!(
                "{context} stimulus_source.{key} is not a JSON string ({value})"
            ));
        }
        entry["stimulus_source"] = raw.clone();
    }
    Ok((channel, entry))
}

/// 只允许普通相对路径组件（无盘符/绝对路径/`..`），与 `verify_captures` 同一判据。
fn is_normal_relative_path(relative: &str) -> bool {
    if relative.is_empty() {
        return false;
    }
    let path = Path::new(relative);
    !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn index_field_u64(
    object: &serde_json::Map<String, Value>,
    field: &str,
    context: &str,
) -> Result<u64, String> {
    object
        .get(field)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("{context} has no unsigned integer field {field}"))
}

fn index_field_str<'a>(
    object: &'a serde_json::Map<String, Value>,
    field: &str,
    context: &str,
) -> Result<&'a str, String> {
    object
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("{context} has no non-empty string field {field}"))
}

fn index_field_sha256(
    object: &serde_json::Map<String, Value>,
    context: &str,
) -> Result<String, String> {
    let sha256 = index_field_str(object, "sha256", context)?;
    if sha256.len() != 64 || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!(
            "{context} sha256 {sha256:?} is not 64 hex characters"
        ));
    }
    Ok(sha256.to_ascii_lowercase())
}

/// 旧索引里参与过合并的 job（按时间序；没有历史字段时就是它自己的 job_id）。
fn previous_jobs(
    object: &serde_json::Map<String, Value>,
    job_id: &str,
) -> Result<Vec<String>, String> {
    let mut jobs: Vec<String> = Vec::new();
    if let Some(raw) = object.get("merged_from_jobs") {
        let entries = raw.as_array().ok_or_else(|| {
            "the previous measurement index field merged_from_jobs is not an array".to_string()
        })?;
        for entry in entries {
            let job = entry
                .as_str()
                .map(str::trim)
                .filter(|job| !job.is_empty())
                .ok_or_else(|| {
                    "the previous measurement index merged_from_jobs has a non-string or empty entry"
                        .to_string()
                })?;
            if !jobs.iter().any(|existing| existing == job) {
                jobs.push(job.to_string());
            }
        }
    }
    // 旧索引自己的 job_id 一定写过这份索引（历史字段可能被手工删掉/截断）。
    if !jobs.iter().any(|job| job == job_id) {
        jobs.push(job_id.to_string());
    }
    Ok(jobs)
}

/// 旧索引的回执历史（按时间序）。
///
/// T365 之前的索引只有单条 `tool_receipt`（`{artifact, sha256, bytes}`）：历史由它与旧
/// `job_id` 合成一条——旧索引本来就是那样写的，不是猜。
fn previous_receipts(
    object: &serde_json::Map<String, Value>,
    job_id: &str,
) -> Result<Vec<Value>, String> {
    if let Some(raw) = object.get("tool_receipts") {
        let entries = raw.as_array().ok_or_else(|| {
            "the previous measurement index field tool_receipts is not an array".to_string()
        })?;
        let mut receipts = Vec::with_capacity(entries.len());
        for entry in entries {
            receipts.push(normalize_receipt_entry(entry)?);
        }
        return Ok(receipts);
    }
    let context = "the previous measurement index tool_receipt";
    let raw = object.get("tool_receipt").ok_or_else(|| {
        "the previous measurement index has neither tool_receipts nor tool_receipt: cannot tell which tool receipt it recorded".to_string()
    })?;
    let receipt = raw
        .as_object()
        .ok_or_else(|| format!("{context} is not a JSON object"))?;
    let artifact = index_field_str(receipt, "artifact", context)?;
    let sha256 = index_field_sha256(receipt, context)?;
    let bytes = index_field_u64(receipt, "bytes", context)?;
    Ok(vec![receipt_history_entry(
        job_id, artifact, &sha256, bytes,
    )])
}

/// 回执历史里的一条（加法字段 `tool_receipts` 的元素）。
fn receipt_history_entry(job_id: &str, artifact: &str, sha256: &str, bytes: u64) -> Value {
    json!({
        "job_id": job_id,
        "artifact": artifact,
        "sha256": sha256,
        "bytes": bytes,
    })
}

/// 规范化旧索引 `tool_receipts` 的一条（形状不对就整份不合并）。
fn normalize_receipt_entry(entry: &Value) -> Result<Value, String> {
    let context = "the previous measurement index tool_receipts entry";
    let object = entry
        .as_object()
        .ok_or_else(|| format!("{context} is not a JSON object"))?;
    let job_id = index_field_str(object, "job_id", context)?;
    let artifact = index_field_str(object, "artifact", context)?;
    let sha256 = index_field_sha256(object, context)?;
    let bytes = index_field_u64(object, "bytes", context)?;
    Ok(receipt_history_entry(job_id, artifact, &sha256, bytes))
}

/// 合并捕获条目：同声道用本次 job 的条目替换旧条目，本次没测的声道原样保留；按声道升序。
fn merge_capture_entries(previous: Vec<Value>, current: &[Value]) -> Vec<Value> {
    let measured: Vec<u32> = current.iter().filter_map(entry_channel).collect();
    let mut merged: Vec<Value> = previous
        .into_iter()
        .filter(|entry| match entry_channel(entry) {
            Some(channel) => !measured.contains(&channel),
            None => true,
        })
        .collect();
    merged.extend(current.iter().cloned());
    merged.sort_by_key(|entry| entry_channel(entry).unwrap_or(u32::MAX));
    merged
}

/// 索引条目的声道（`None` = 条目里没有可用的 channel）。
fn entry_channel(entry: &Value) -> Option<u32> {
    entry
        .get("channel")
        .and_then(Value::as_u64)
        .and_then(|channel| u32::try_from(channel).ok())
}

/// 按合并后的**全部**捕获重算汇总（`points` 由 `captures.len()` 给出）。
fn capture_totals(captures: &[Value]) -> (Vec<u32>, u64, u64) {
    let mut sample_rates: Vec<u32> = Vec::new();
    let mut frames = 0u64;
    let mut total_bytes = 0u64;
    for capture in captures {
        if let Some(rate) = capture.get("sample_rate_hz").and_then(Value::as_u64) {
            let rate = rate as u32;
            if !sample_rates.contains(&rate) {
                sample_rates.push(rate);
            }
        }
        frames = frames.saturating_add(capture.get("frames").and_then(Value::as_u64).unwrap_or(0));
        total_bytes =
            total_bytes.saturating_add(capture.get("bytes").and_then(Value::as_u64).unwrap_or(0));
    }
    (sample_rates, frames, total_bytes)
}

/// 保留最新的 `limit` 条（超出丢最旧）。
fn truncate_oldest<T>(entries: &mut Vec<T>, limit: usize) {
    if entries.len() > limit {
        let excess = entries.len() - limit;
        entries.drain(0..excess);
    }
}

/// 把上一份索引并进本次捕获（累加而不是覆盖）；上一份不可用时退回"只用本次捕获"。
fn merge_previous_index(
    previous: PreviousIndex,
    current: Vec<Value>,
    job_id: &str,
    receipt_bytes: &[u8],
) -> IndexMerge {
    let receipt_entry = receipt_history_entry(
        job_id,
        TOOL_RECEIPT_FILE,
        &sha256_hex(receipt_bytes),
        receipt_bytes.len() as u64,
    );
    let (captures, merged, mut jobs, mut receipts, skipped_reason) = match previous {
        PreviousIndex::Usable(source) => {
            let mut jobs = source.jobs;
            jobs.retain(|job| job != job_id);
            jobs.push(job_id.to_string());
            let mut receipts = source.receipts;
            receipts.retain(|entry| entry.get("job_id").and_then(Value::as_str) != Some(job_id));
            receipts.push(receipt_entry);
            (
                merge_capture_entries(source.captures, &current),
                true,
                jobs,
                receipts,
                None,
            )
        }
        PreviousIndex::Unusable(reason) => (
            current,
            false,
            Vec::new(),
            vec![receipt_entry],
            Some(reason),
        ),
    };
    truncate_oldest(&mut jobs, MAX_MERGED_JOBS);
    truncate_oldest(&mut receipts, MAX_TOOL_RECEIPTS);
    IndexMerge {
        captures,
        merged,
        jobs,
        receipts,
        skipped_reason,
    }
}

/// 采集索引 JSON（daemon 侧；逐字段来自对字节的校验，不从回执里照抄未校验值）。
///
/// T365：`previous` 可用时把旧索引里本次没测的声道并进来（同一工程分批测量 = 累加）。
/// T371：`declarations` 是回执里逐采集的生效声明（电平/扫频形状），按声道写进 capture 条目。
fn capture_index_json(
    job_id: &str,
    project: &str,
    receipt: &super::measure_tool::ToolReceipt,
    receipt_bytes: &[u8],
    verified: &[VerifiedCapture],
    declarations: &[CaptureStimulus],
    previous: PreviousIndex,
) -> Value {
    let merged = merge_previous_index(
        previous,
        captured_entries(verified, declarations),
        job_id,
        receipt_bytes,
    );
    let (sample_rates_hz, frames, total_bytes) = capture_totals(&merged.captures);
    let mut index = json!({
        "schema": CAPTURE_INDEX_SCHEMA,
        "job_id": job_id,
        "kind": "single_point_measure",
        "project": project,
        "tool": receipt.tool,
        "tool_version": receipt.tool_version,
        "recorded_unix": receipt.recorded_unix,
        "imported_unix": unix_now(),
        "sample_rates_hz": sample_rates_hz,
        "points": merged.captures.len(),
        "frames": frames,
        "total_bytes": total_bytes,
        "captures": merged.captures,
        "tool_receipt": {
            "artifact": TOOL_RECEIPT_FILE,
            "sha256": sha256_hex(receipt_bytes),
            "bytes": receipt_bytes.len(),
        },
        "tool_receipts": merged.receipts,
        "merged": merged.merged,
        "merged_from_jobs": merged.jobs,
        "source": "captured WAV bytes written by the measurement tool into <project>/measurement/capture/; the daemon recomputed every sha256 and checked every RIFF/WAVE header against the tool receipt before writing this index (the receipt is not trusted on its own)",
        "consumer": "daemon-offline calibration stages (IR extraction / quality gates / FIR solve / plan compile) read these WAV files + this index; no target/solution/plan exists yet",
    });
    if let Some(reason) = merged.skipped_reason {
        index["merge_skipped_reason"] = Value::String(reason);
    }
    index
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
    use crate::calibration::measure_tool::{FakeMeasure, ToolReceipt};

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

    /// 默认配置：MicProfile 存储也指向同一个临时状态目录（T366b：显式注入的 store）。
    fn config(root: PathBuf) -> MeasureJobConfig {
        let mic_profile = MicProfileStore::new(&root);
        config_with_mic(root, mic_profile)
    }

    fn config_with_mic(root: PathBuf, mic_profile: MicProfileStore) -> MeasureJobConfig {
        MeasureJobConfig {
            projects_root: root.join(PROJECTS_DIR),
            default_project: DEFAULT_PROJECT.to_string(),
            tool: FakeMeasure::new(),
            mic_profile,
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

    /// 往注入的 store 里写一份已保存的 MicProfile（T366b：采集设备只认这个 store）。
    fn save_profile(store: &MicProfileStore, device: &str) {
        use crate::calibration::mic::{MicParsed, MicProfile};
        let cal_sha256 = "a".repeat(64);
        let profile = MicProfile {
            device: device.to_string(),
            serial: "7187696".to_string(),
            orientation: "0deg".to_string(),
            cal_sha256: cal_sha256.clone(),
            cal_filename: "umik1_90deg.txt".to_string(),
            cal_path: store
                .calibration_path(&cal_sha256)
                .expect("content-addressed calibration path")
                .display()
                .to_string(),
            parsed: MicParsed {
                serno: "7187696".to_string(),
                sens_factor_db: None,
                points: 2,
            },
            updated_at: "2026-12-14T00:00:00Z".to_string(),
        };
        store.save(profile).expect("save microphone profile");
    }

    fn measure_inputs() -> MeasureJobInputs {
        MeasureJobInputs {
            project: Some("demo".to_string()),
            channels: Some(vec![0]),
            level_dbfs: None,
            sample_rate_hz: None,
        }
    }

    /// T366：发给 worker 的请求里带着已保存 MicProfile 的采集设备（不是 worker 的 hw:0,0 缺省），
    /// 播放设备只来自 daemon 自己的 `KHAEN_ALSA_DEVICE`（T366b：profile 来自**注入的** store）。
    #[test]
    fn measure_request_carries_the_saved_capture_device() {
        let root = temp_project("request-device");
        let mic_profile = MicProfileStore::new(&root);
        save_profile(&mic_profile, "hw:CARD=U18dB,DEV=0");
        let backend =
            MeasureJobBackend::new(config_with_mic(root.clone(), mic_profile), measure_inputs());
        let measurement_dir = root
            .join(PROJECTS_DIR)
            .join("demo")
            .join(PROJECT_MEASUREMENT_DIR);
        let request = backend.measure_request("demo", &measurement_dir);
        assert_eq!(
            request.capture_device.as_deref(),
            Some("hw:CARD=U18dB,DEV=0"),
            "{request:?}"
        );
        let expected_playback = std::env::var(PLAYBACK_DEVICE_ENV)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        assert_eq!(request.playback_device, expected_playback, "{request:?}");
        assert!(request.audible, "{request:?}");
        assert_eq!(request.channels, Some(vec![0]), "{request:?}");
        assert_eq!(request.measurement_dir, measurement_dir, "{request:?}");
        let _ = fs::remove_dir_all(root);
    }

    /// T366：没有可用 profile 时**不编**采集设备（None = 不传 --capture-device，worker 用缺省）。
    #[test]
    fn measure_request_omits_devices_when_no_profile_is_saved() {
        let root = temp_project("request-no-profile");
        let mic_profile = MicProfileStore::new(&root);
        let backend =
            MeasureJobBackend::new(config_with_mic(root.clone(), mic_profile), measure_inputs());
        let measurement_dir = root
            .join(PROJECTS_DIR)
            .join("demo")
            .join(PROJECT_MEASUREMENT_DIR);
        let request = backend.measure_request("demo", &measurement_dir);
        assert_eq!(request.capture_device, None, "{request:?}");
        // 损坏的 profile 同样不猜设备。
        let calibration_dir = root.join(crate::calibration::mic::MIC_DIR);
        fs::create_dir_all(&calibration_dir).expect("calibration dir");
        fs::write(
            calibration_dir.join(crate::calibration::mic::MIC_PROFILE_FILE),
            b"{ not json",
        )
        .expect("write corrupt profile");
        let request = backend.measure_request("demo", &measurement_dir);
        assert_eq!(request.capture_device, None, "{request:?}");
        let _ = fs::remove_dir_all(root);
    }

    /// T366b：采集设备只来自**注入的** store——工程根旁边有 mic.json 也不会被推导出来
    /// （旧实现按 `projects_root.parent()` 推导状态目录，这条用例就是它的回归测试）。
    #[test]
    fn capture_device_comes_only_from_the_injected_store() {
        let root = temp_project("request-injected-store");
        // 旧推导会找到的目录：确实写着一份有效 profile。
        save_profile(&MicProfileStore::new(&root), "hw:CARD=U18dB,DEV=0");
        let measurement_dir = root
            .join(PROJECTS_DIR)
            .join("demo")
            .join(PROJECT_MEASUREMENT_DIR);
        // 注入一个空的 store（另一个目录）：请求里不许出现采集设备。
        let empty = MicProfileStore::new(&root.join("empty-state"));
        let backend =
            MeasureJobBackend::new(config_with_mic(root.clone(), empty), measure_inputs());
        let request = backend.measure_request("demo", &measurement_dir);
        assert_eq!(request.capture_device, None, "{request:?}");
        // 换成持有 profile 的 store：同一个请求立刻带上已保存的设备。
        let backend = MeasureJobBackend::new(
            config_with_mic(root.clone(), MicProfileStore::new(&root)),
            measure_inputs(),
        );
        let request = backend.measure_request("demo", &measurement_dir);
        assert_eq!(
            request.capture_device.as_deref(),
            Some("hw:CARD=U18dB,DEV=0"),
            "{request:?}"
        );
        let _ = fs::remove_dir_all(root);
    }

    /// T366：设备名规范化（trim；空/缺失 = None）与"不猜"的边界（load 来自注入的 store）。
    #[test]
    fn device_names_are_normalized_and_never_invented() {
        assert_eq!(PLAYBACK_DEVICE_ENV, "KHAEN_ALSA_DEVICE");
        assert_eq!(normalize_device_name(None), None);
        assert_eq!(normalize_device_name(Some("")), None);
        assert_eq!(normalize_device_name(Some("   ")), None);
        assert_eq!(
            normalize_device_name(Some(" hw:CARD=UltraLitemk5,DEV=0 ")),
            Some("hw:CARD=UltraLitemk5,DEV=0".to_string())
        );
        let root = temp_project("device-normalize");
        let missing = MicProfileStore::new(&root).load();
        assert_eq!(capture_device_from_profile(&missing), None);
        let _ = fs::remove_dir_all(root);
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

    // -----------------------------------------------------------------
    // T365：跨批次合并（tmpdir + 直接调用内部函数，不连真 daemon）
    // -----------------------------------------------------------------

    fn hex(seed: u8) -> String {
        format!("{seed:02x}").repeat(32)
    }

    fn receipt_stub() -> ToolReceipt {
        ToolReceipt {
            tool: "fake-measure".to_string(),
            tool_version: Some("test".to_string()),
            recorded_unix: 1_700_000_500,
            captures: Vec::new(),
            raw: json!({}),
        }
    }

    fn capture_entry(channel: u32, sha_seed: u8, bytes: u64) -> Value {
        json!({
            "channel": channel,
            "artifact": format!("capture/ch{channel}.wav"),
            "bytes": bytes,
            "sha256": hex(sha_seed),
            "sample_rate_hz": 48_000,
            "channels": 2,
            "frames": 4_096,
            "recorded_unix": 1_700_000_000u64 + u64::from(channel),
        })
    }

    fn previous_index_json(job_id: &str, project: &str, captures: Vec<Value>) -> Value {
        json!({
            "schema": CAPTURE_INDEX_SCHEMA,
            "job_id": job_id,
            "kind": "single_point_measure",
            "project": project,
            "tool": "fake-measure",
            "tool_version": "test",
            "recorded_unix": 1_700_000_000u64,
            "imported_unix": 1_700_000_001u64,
            "sample_rates_hz": [48_000],
            "points": captures.len(),
            "frames": 4_096u64 * captures.len() as u64,
            "total_bytes": 1u64,
            "captures": captures,
            "tool_receipt": {
                "artifact": TOOL_RECEIPT_FILE,
                "sha256": hex(0x11),
                "bytes": 10,
            },
            "tool_receipts": [{
                "job_id": job_id,
                "artifact": TOOL_RECEIPT_FILE,
                "sha256": hex(0x11),
                "bytes": 10,
            }],
        })
    }

    fn write_index(measurement_dir: &Path, index: &Value) {
        fs::create_dir_all(measurement_dir).expect("measurement dir");
        fs::write(
            measurement_dir.join(PROJECT_MEASUREMENT_INDEX),
            serde_json::to_vec_pretty(index).expect("serialize index"),
        )
        .expect("write index");
    }

    fn verified_capture(channel: u32, sha_seed: u8, bytes: u64) -> VerifiedCapture {
        VerifiedCapture {
            channel,
            artifact: format!("capture/ch{channel}.wav"),
            bytes,
            sha256: hex(sha_seed),
            sample_rate_hz: 48_000,
            channels: 2,
            frames: 4_096,
            recorded_unix: 1_700_000_500 + u64::from(channel),
        }
    }

    /// 一次分批测量的后半段：读回旧索引，再用本次捕获生成新索引（回执没有 T371 声明）。
    fn next_batch(
        measurement_dir: &Path,
        job_id: &str,
        receipt_bytes: &[u8],
        measured: &[VerifiedCapture],
    ) -> Value {
        next_batch_with_receipt(
            measurement_dir,
            job_id,
            &receipt_stub(),
            receipt_bytes,
            measured,
        )
    }

    /// 同上，但用给定回执：T371 的逐采集电平/扫频声明从 `receipt.raw` 里取。
    fn next_batch_with_receipt(
        measurement_dir: &Path,
        job_id: &str,
        receipt: &ToolReceipt,
        receipt_bytes: &[u8],
        measured: &[VerifiedCapture],
    ) -> Value {
        let declarations =
            receipt_stimulus_declarations(receipt).expect("per-capture stimulus declarations");
        capture_index_json(
            job_id,
            "demo",
            receipt,
            receipt_bytes,
            measured,
            &declarations,
            read_previous_index(&measurement_dir.join(PROJECT_MEASUREMENT_INDEX), "demo"),
        )
    }

    /// 回执原文换成给定 JSON（T371：回执新增 `levels`/`devices`/`sweep` 与逐采集键）。
    ///
    /// `channels` 必须与本次"测到的"通道一致：逐采集声明是按 `receipt.captures` 里的通道
    /// 挂到索引条目上的（生产上这张表就是 worker 回执里校验过的采集）。
    fn receipt_with_raw(raw: Value, channels: &[u32]) -> ToolReceipt {
        let captures = channels
            .iter()
            .map(
                |channel| crate::calibration::measure_tool::MeasuredCapture {
                    channel: *channel,
                    path: PathBuf::from(format!("ch{channel}.wav")),
                    sha256: hex(0xa0),
                    bytes: 1_234,
                    sample_rate_hz: 48_000,
                    channels: 2,
                    frames: 4_096,
                    recorded_unix: 1_700_000_500 + u64::from(*channel),
                },
            )
            .collect();
        ToolReceipt {
            captures,
            raw,
            ..receipt_stub()
        }
    }

    /// T365 验收 1：旧索引有 ch0/ch1、新 job 只测 ch2 -> 合并成 3 条，ch0/ch1 的 sha/bytes 未变。
    #[test]
    fn merge_keeps_captures_of_channels_the_new_job_did_not_measure() {
        let root = temp_project("merge-keep");
        let measurement_dir = root.join("measurement");
        write_index(
            &measurement_dir,
            &previous_index_json(
                "job-0035",
                "demo",
                vec![capture_entry(0, 0xa0, 1_234), capture_entry(1, 0xb0, 2_345)],
            ),
        );
        let receipt_bytes = b"receipt-0036";
        let index = next_batch(
            &measurement_dir,
            "job-0036",
            receipt_bytes,
            &[verified_capture(2, 0xc0, 3_456)],
        );
        assert_eq!(index["points"], json!(3), "{index}");
        assert_eq!(index["merged"], json!(true), "{index}");
        assert_eq!(
            index["merged_from_jobs"],
            json!(["job-0035", "job-0036"]),
            "{index}"
        );
        assert_eq!(index["merge_skipped_reason"], Value::Null, "{index}");
        let captures = index["captures"].as_array().expect("captures");
        assert_eq!(captures.len(), 3, "{index}");
        // 本次没测的声道：artifact/sha256/bytes/frames/recorded_unix 原样保留。
        assert_eq!(captures[0]["channel"], json!(0));
        assert_eq!(captures[0]["artifact"], json!("capture/ch0.wav"));
        assert_eq!(captures[0]["sha256"], json!(hex(0xa0)));
        assert_eq!(captures[0]["bytes"], json!(1_234));
        assert_eq!(captures[0]["frames"], json!(4_096));
        assert_eq!(captures[0]["recorded_unix"], json!(1_700_000_000u64));
        assert_eq!(captures[1]["channel"], json!(1));
        assert_eq!(captures[1]["sha256"], json!(hex(0xb0)));
        assert_eq!(captures[1]["bytes"], json!(2_345));
        // 本次测的声道：本次 job 的条目。
        assert_eq!(captures[2]["channel"], json!(2));
        assert_eq!(captures[2]["sha256"], json!(hex(0xc0)));
        assert_eq!(captures[2]["bytes"], json!(3_456));
        // 汇总按合并后的全部捕获重算。
        assert_eq!(index["frames"], json!(4_096 * 3), "{index}");
        assert_eq!(
            index["total_bytes"],
            json!(1_234 + 2_345 + 3_456),
            "{index}"
        );
        assert_eq!(index["sample_rates_hz"], json!([48_000]), "{index}");
        // job_id 是最后写入的；tool_receipt 保持单条形状；tool_receipts 按时间序累加。
        assert_eq!(index["job_id"], json!("job-0036"), "{index}");
        assert_eq!(
            index["tool_receipt"]["sha256"],
            json!(sha256_hex(receipt_bytes)),
            "{index}"
        );
        assert_eq!(
            index["tool_receipts"],
            json!([
                {
                    "job_id": "job-0035",
                    "artifact": TOOL_RECEIPT_FILE,
                    "sha256": hex(0x11),
                    "bytes": 10,
                },
                {
                    "job_id": "job-0036",
                    "artifact": TOOL_RECEIPT_FILE,
                    "sha256": sha256_hex(receipt_bytes),
                    "bytes": receipt_bytes.len(),
                },
            ]),
            "{index}"
        );
        let _ = fs::remove_dir_all(root);
    }

    /// T365 验收 2：旧索引有 ch0/ch1、新 job 也测了 ch1（新 sha）-> ch1 只有一条且是新 sha。
    #[test]
    fn merge_replaces_a_remeasured_channel_with_the_newest_capture() {
        let root = temp_project("merge-replace");
        let measurement_dir = root.join("measurement");
        write_index(
            &measurement_dir,
            &previous_index_json(
                "job-0035",
                "demo",
                vec![capture_entry(0, 0xa0, 1_234), capture_entry(1, 0xb0, 2_345)],
            ),
        );
        let receipt_bytes = b"receipt-0036";
        let index = next_batch(
            &measurement_dir,
            "job-0036",
            receipt_bytes,
            &[verified_capture(1, 0xd0, 9_999)],
        );
        assert_eq!(index["points"], json!(2), "{index}");
        let captures = index["captures"].as_array().expect("captures");
        assert_eq!(captures.len(), 2, "{index}");
        assert_eq!(captures[0]["channel"], json!(0));
        assert_eq!(captures[0]["sha256"], json!(hex(0xa0)), "{index}");
        let channel_one: Vec<&Value> = captures
            .iter()
            .filter(|capture| capture["channel"] == json!(1))
            .collect();
        assert_eq!(channel_one.len(), 1, "重测的声道不许出现两条: {index}");
        assert_eq!(channel_one[0]["sha256"], json!(hex(0xd0)), "{index}");
        assert_eq!(channel_one[0]["bytes"], json!(9_999), "{index}");
        // 重测不重复计数：frames/total_bytes 按合并后的两条算。
        assert_eq!(index["frames"], json!(4_096 * 2), "{index}");
        assert_eq!(index["total_bytes"], json!(1_234 + 9_999), "{index}");
        assert_eq!(
            index["merged_from_jobs"],
            json!(["job-0035", "job-0036"]),
            "{index}"
        );
        let _ = fs::remove_dir_all(root);
    }

    /// T365 验收 3：旧索引不存在 / JSON 坏掉 -> 与旧行为一致（只有本次捕获），并写
    /// merge_skipped_reason。
    #[test]
    fn merge_skips_when_the_previous_index_is_missing_or_corrupt() {
        let root = temp_project("merge-skip");
        let measurement_dir = root.join("measurement");
        fs::create_dir_all(&measurement_dir).expect("measurement dir");
        // ① 第一次测量：工程里还没有旧索引。
        let index = next_batch(
            &measurement_dir,
            "job-0035",
            b"receipt-0035",
            &[verified_capture(0, 0xa0, 1_234)],
        );
        assert_eq!(index["points"], json!(1), "{index}");
        assert_eq!(index["merged"], json!(false), "{index}");
        assert_eq!(index["merged_from_jobs"], json!([]), "{index}");
        assert_eq!(index["captures"][0]["channel"], json!(0), "{index}");
        let reason = index["merge_skipped_reason"].as_str().unwrap_or("");
        assert!(reason.contains("no previous measurement index"), "{index}");
        // 不合并时回执历史从本次起算。
        assert_eq!(
            index["tool_receipts"].as_array().map(Vec::len),
            Some(1),
            "{index}"
        );
        // ② 旧索引存在但不是 JSON：也不猜，只用本次捕获。
        fs::write(
            measurement_dir.join(PROJECT_MEASUREMENT_INDEX),
            b"{not json",
        )
        .expect("write broken index");
        let index = next_batch(
            &measurement_dir,
            "job-0036",
            b"receipt-0036",
            &[verified_capture(2, 0xc0, 3_456)],
        );
        assert_eq!(index["points"], json!(1), "{index}");
        assert_eq!(index["merged"], json!(false), "{index}");
        assert_eq!(index["captures"][0]["channel"], json!(2), "{index}");
        let reason = index["merge_skipped_reason"].as_str().unwrap_or("");
        assert!(reason.contains("not valid JSON"), "{index}");
        let _ = fs::remove_dir_all(root);
    }

    /// T365：旧索引属于别的工程 / 有条目畸形 -> 整份不合并（不跨工程、不半份合并）。
    #[test]
    fn merge_skips_when_the_previous_index_is_foreign_or_malformed() {
        let root = temp_project("merge-foreign");
        let measurement_dir = root.join("measurement");
        // ① 属于别的工程：不许把别的工程的捕获搬进来。
        write_index(
            &measurement_dir,
            &previous_index_json("job-0035", "other", vec![capture_entry(0, 0xa0, 1_234)]),
        );
        let index = next_batch(
            &measurement_dir,
            "job-0036",
            b"receipt-0036",
            &[verified_capture(2, 0xc0, 3_456)],
        );
        assert_eq!(index["merged"], json!(false), "{index}");
        assert_eq!(index["points"], json!(1), "{index}");
        let reason = index["merge_skipped_reason"].as_str().unwrap_or("");
        assert!(reason.contains("belongs to project"), "{index}");
        // ② 同工程但有畸形条目（缺 sha256）：整份不合并，不平半份。
        let mut broken = previous_index_json(
            "job-0035",
            "demo",
            vec![capture_entry(0, 0xa0, 1_234), capture_entry(1, 0xb0, 2_345)],
        );
        broken["captures"][1]
            .as_object_mut()
            .expect("capture object")
            .remove("sha256");
        write_index(&measurement_dir, &broken);
        let index = next_batch(
            &measurement_dir,
            "job-0036",
            b"receipt-0036",
            &[verified_capture(2, 0xc0, 3_456)],
        );
        assert_eq!(index["merged"], json!(false), "{index}");
        assert_eq!(index["points"], json!(1), "畸形索引不半份合并: {index}");
        assert_eq!(index["merged_from_jobs"], json!([]), "{index}");
        let reason = index["merge_skipped_reason"].as_str().unwrap_or("");
        assert!(reason.contains("captures[1]"), "{index}");
        let _ = fs::remove_dir_all(root);
    }

    /// T365：回执/job 历史按时间序累加、最多 32 条（超出丢最旧）；旧版索引只有单条
    /// tool_receipt 时用它 + job_id 起一条历史（旧索引本来就那样写，不是猜）。
    #[test]
    fn merge_history_is_chronological_and_capped() {
        let root = temp_project("merge-history");
        let measurement_dir = root.join("measurement");
        let jobs: Vec<String> = (0..40u32).map(|index| format!("job-{index:04}")).collect();
        let receipts: Vec<Value> = jobs
            .iter()
            .enumerate()
            .map(|(index, job)| {
                json!({
                    "job_id": job,
                    "artifact": TOOL_RECEIPT_FILE,
                    "sha256": hex(index as u8),
                    "bytes": 10 + index as u64,
                })
            })
            .collect();
        let mut previous =
            previous_index_json("job-0039", "demo", vec![capture_entry(0, 0xa0, 1_234)]);
        previous["merged_from_jobs"] = json!(jobs);
        previous["tool_receipts"] = json!(receipts);
        write_index(&measurement_dir, &previous);
        let receipt_bytes = b"receipt-0040";
        let index = next_batch(
            &measurement_dir,
            "job-0040",
            receipt_bytes,
            &[verified_capture(2, 0xc0, 3_456)],
        );
        assert_eq!(index["merged"], json!(true), "{index}");
        let merged_jobs = index["merged_from_jobs"].as_array().expect("merged jobs");
        assert_eq!(merged_jobs.len(), MAX_MERGED_JOBS, "{index}");
        assert_eq!(
            merged_jobs.first().and_then(Value::as_str),
            Some("job-0009")
        );
        assert_eq!(merged_jobs.last().and_then(Value::as_str), Some("job-0040"));
        let receipts = index["tool_receipts"].as_array().expect("receipts");
        assert_eq!(receipts.len(), MAX_TOOL_RECEIPTS, "{index}");
        assert_eq!(
            receipts.last().and_then(|entry| entry["job_id"].as_str()),
            Some("job-0040"),
            "{index}"
        );
        assert_eq!(
            receipts.last().and_then(|entry| entry["sha256"].as_str()),
            Some(sha256_hex(receipt_bytes).as_str()),
            "{index}"
        );
        // 旧版索引（只有单条 tool_receipt、没有 tool_receipts）也能沿用出历史。
        let mut legacy =
            previous_index_json("job-0035", "demo", vec![capture_entry(0, 0xa0, 1_234)]);
        legacy
            .as_object_mut()
            .expect("index object")
            .remove("tool_receipts");
        write_index(&measurement_dir, &legacy);
        let receipt_bytes = b"receipt-0036";
        let index = next_batch(
            &measurement_dir,
            "job-0036",
            receipt_bytes,
            &[verified_capture(2, 0xc0, 3_456)],
        );
        assert_eq!(index["merged"], json!(true), "{index}");
        assert_eq!(
            index["tool_receipts"],
            json!([
                {
                    "job_id": "job-0035",
                    "artifact": TOOL_RECEIPT_FILE,
                    "sha256": hex(0x11),
                    "bytes": 10,
                },
                {
                    "job_id": "job-0036",
                    "artifact": TOOL_RECEIPT_FILE,
                    "sha256": sha256_hex(receipt_bytes),
                    "bytes": receipt_bytes.len(),
                },
            ]),
            "{index}"
        );
        let _ = fs::remove_dir_all(root);
    }

    // -----------------------------------------------------------------
    // 逐采集测量声明（T371）：电平 / 扫频形状跟着每条 capture 走
    // -----------------------------------------------------------------

    /// 一份全带宽的根键扫频声明（老 worker 的形状：一批测量共用一份）。
    fn full_band_root_sweep(seconds: f64) -> Value {
        json!({
            "start_hz": 20.0,
            "end_hz": 20_000.0,
            "seconds": seconds,
            "fade_ms": 10.0,
            "repeats": 3,
            "repeat_gap_seconds": 0.5,
            "pre_seconds": 1.5,
            "post_seconds": 1.5,
        })
    }

    /// T371 验收 ①：两个 job 用不同电平/不同频段测不同通道，合并后**每个 capture 保留自己
    /// 那一份** level_dbfs / sweep（互不覆盖）。
    #[test]
    fn merged_captures_keep_their_own_level_and_sweep() {
        let root = temp_project("merge-per-capture-stimulus");
        let measurement_dir = root.join("measurement");
        // job-0035：全带宽、-24 dBFS、settle 1200 ms（根键声明，T370b 之前的老形状）。
        let first = receipt_with_raw(
            json!({
                "level_dbfs": -24.0,
                "devices": { "settle_ms": 1_200 },
                "sweep": full_band_root_sweep(5.0),
                "captures": [],
            }),
            &[0],
        );
        let index = next_batch_with_receipt(
            &measurement_dir,
            "job-0035",
            &first,
            b"receipt-0035",
            &[verified_capture(0, 0xa0, 1_234)],
        );
        let capture = &index["captures"][0];
        assert_eq!(capture["level_dbfs"], json!(-24.0), "{index}");
        assert_eq!(capture["sweep"]["start_hz"], json!(20.0), "{index}");
        assert_eq!(capture["sweep"]["end_hz"], json!(20_000.0), "{index}");
        // pre = 回执 sweep.pre_seconds 1.5 + devices.settle_ms 1200/1000 = 2.7（T368 口径）。
        assert_eq!(capture["sweep"]["pre_seconds"], json!(2.7), "{index}");
        write_index(&measurement_dir, &index);

        // job-0036：低音炮 8 号通道带限 20–200 Hz、单独给了 -6 dBFS（T369 逐采集键）。
        let second = receipt_with_raw(
            json!({
                "level_dbfs": -24.0,
                "devices": { "settle_ms": 1_200 },
                "sweep": full_band_root_sweep(5.0),
                "captures": [{
                    "channel": 8,
                    "level_dbfs": -6.0,
                    "sweep": {
                        "start_hz": 20.0,
                        "end_hz": 200.0,
                        "seconds": 8.0,
                        "fade_ms": 10.0,
                        "repeats": 2,
                        "repeat_gap_seconds": 1.0,
                        "pre_seconds": 0.8,
                        "post_seconds": 2.0,
                    },
                }],
            }),
            &[8],
        );
        let index = next_batch_with_receipt(
            &measurement_dir,
            "job-0036",
            &second,
            b"receipt-0036",
            &[verified_capture(8, 0xc0, 3_456)],
        );
        assert_eq!(index["merged"], json!(true), "{index}");
        assert_eq!(index["points"], json!(2), "{index}");
        let captures = index["captures"].as_array().expect("captures");
        assert_eq!(captures.len(), 2, "{index}");
        // ch0 还是 job-0035 那一份：合并没有把它的电平/频段覆盖成低音炮的。
        assert_eq!(captures[0]["channel"], json!(0), "{index}");
        assert_eq!(captures[0]["level_dbfs"], json!(-24.0), "{index}");
        assert_eq!(captures[0]["sweep"]["end_hz"], json!(20_000.0), "{index}");
        assert_eq!(captures[0]["sweep"]["seconds"], json!(5.0), "{index}");
        assert_eq!(captures[0]["sweep"]["pre_seconds"], json!(2.7), "{index}");
        // ch8 是 job-0036 自己那一份：不同电平、不同频段、不同 pre（0.8 + 1.2 = 2.0）。
        assert_eq!(captures[1]["channel"], json!(8), "{index}");
        assert_eq!(captures[1]["level_dbfs"], json!(-6.0), "{index}");
        assert_eq!(captures[1]["sweep"]["start_hz"], json!(20.0), "{index}");
        assert_eq!(captures[1]["sweep"]["end_hz"], json!(200.0), "{index}");
        assert_eq!(captures[1]["sweep"]["seconds"], json!(8.0), "{index}");
        assert_eq!(captures[1]["sweep"]["repeats"], json!(2), "{index}");
        assert_eq!(captures[1]["sweep"]["pre_seconds"], json!(2.0), "{index}");
        // 来源逐条写清：谁说明低音炮这条的电平是从 captures[channel=8] 来的。
        let level_source = captures[1]["stimulus_source"]["level_dbfs"]
            .as_str()
            .unwrap_or("");
        assert!(
            level_source.contains("captures[channel=8].level_dbfs"),
            "{level_source}"
        );
        let sweep_source = captures[1]["stimulus_source"]["sweep"]
            .as_str()
            .unwrap_or("");
        assert!(
            sweep_source.contains("captures[channel=8].sweep"),
            "{sweep_source}"
        );
        let pre_source = captures[1]["stimulus_source"]["pre_seconds"]
            .as_str()
            .unwrap_or("");
        assert!(
            pre_source.contains("devices.settle_ms 1200"),
            "{pre_source}"
        );
        // ch0 的来源指向回执根键（同一份索引里两种来源并存）。
        let root_source = captures[0]["stimulus_source"]["sweep"]
            .as_str()
            .unwrap_or("");
        assert!(root_source.contains("sweep"), "{root_source}");
        let _ = fs::remove_dir_all(root);
    }

    /// T371：pre_seconds 写进索引时**只加一次**设备 settle；缺 settle 时不写（不猜，写明原因）。
    #[test]
    fn capture_sweep_pre_seconds_adds_the_device_settle_exactly_once() {
        let root = temp_project("per-capture-pre");
        let measurement_dir = root.join("measurement");
        let receipt = receipt_with_raw(
            json!({
                "level_dbfs": -24.0,
                "devices": { "settle_ms": 1_200, "playback": "hw:1,0", "capture": "hw:2,0" },
                "sweep": full_band_root_sweep(5.0),
            }),
            &[0],
        );
        let index = next_batch_with_receipt(
            &measurement_dir,
            "job-0035",
            &receipt,
            b"receipt-0035",
            &[verified_capture(0, 0xa0, 1_234)],
        );
        let capture = &index["captures"][0];
        assert_eq!(capture["sweep"]["pre_seconds"], json!(2.7), "{index}");
        let source = capture["stimulus_source"]["pre_seconds"]
            .as_str()
            .unwrap_or("");
        assert!(source.contains("devices.settle_ms 1200"), "{source}");
        assert!(source.contains("1.5"), "{source}");
        assert!(source.contains("never add settle"), "{source}");
        // 缺 devices.settle_ms：pre_seconds 不写（只写 sweep.pre_seconds 会少算整段 settle）。
        let receipt = receipt_with_raw(
            json!({
                "level_dbfs": -24.0,
                "sweep": full_band_root_sweep(5.0),
            }),
            &[1],
        );
        let index = next_batch_with_receipt(
            &measurement_dir,
            "job-0036",
            &receipt,
            b"receipt-0036",
            &[verified_capture(1, 0xb0, 2_345)],
        );
        let capture = &index["captures"][0];
        let sweep = capture["sweep"].as_object().expect("sweep object");
        assert!(
            !sweep.contains_key("pre_seconds"),
            "缺 settle 时不许写 pre_seconds: {index}"
        );
        // 其余扫频字段照写（缺的只有 pre）。
        assert_eq!(sweep.get("start_hz"), Some(&json!(20.0)), "{index}");
        let source = capture["stimulus_source"]["pre_seconds"]
            .as_str()
            .unwrap_or("");
        assert!(source.contains("omitted"), "{source}");
        assert!(source.contains("devices.settle_ms"), "{source}");
        let _ = fs::remove_dir_all(root);
    }

    /// T371：回执什么都没声明时索引不加任何新字段（读侧回落请求/缺省，绝不编）。
    #[test]
    fn capture_stimulus_is_omitted_when_the_receipt_declares_nothing() {
        let root = temp_project("per-capture-none");
        let measurement_dir = root.join("measurement");
        let index = next_batch(
            &measurement_dir,
            "job-0035",
            b"receipt-0035",
            &[verified_capture(0, 0xa0, 1_234)],
        );
        let capture = index["captures"][0].as_object().expect("capture object");
        for field in ["level_dbfs", "sweep", "stimulus_source"] {
            assert!(
                !capture.contains_key(field),
                "回执没声明就不写 {field}: {index}"
            );
        }
        // 既有字段一个不少（T371 只做加法）。
        for field in [
            "channel",
            "artifact",
            "bytes",
            "sha256",
            "sample_rate_hz",
            "channels",
            "frames",
            "recorded_unix",
        ] {
            assert!(capture.contains_key(field), "缺既有字段 {field}: {index}");
        }
        let _ = fs::remove_dir_all(root);
    }

    /// T371：旧索引里的逐采集声明畸形 -> 整份不合并（与本模块其余字段同一判据）；
    /// 旧索引没有这些字段（T371 之前写的）-> 正常合并，新捕获带自己的声明。
    #[test]
    fn a_malformed_capture_stimulus_in_the_previous_index_skips_the_merge() {
        let root = temp_project("merge-bad-stimulus");
        let measurement_dir = root.join("measurement");
        let mut previous =
            previous_index_json("job-0035", "demo", vec![capture_entry(0, 0xa0, 1_234)]);
        previous["captures"][0]["level_dbfs"] = json!("loud");
        write_index(&measurement_dir, &previous);
        let index = next_batch(
            &measurement_dir,
            "job-0036",
            b"receipt-0036",
            &[verified_capture(2, 0xc0, 3_456)],
        );
        assert_eq!(index["merged"], json!(false), "{index}");
        assert_eq!(index["points"], json!(1), "{index}");
        let reason = index["merge_skipped_reason"].as_str().unwrap_or("");
        assert!(reason.contains("level_dbfs"), "{index}");
        // T371 之前写的旧索引（没有逐采集声明）：合并照旧，新捕获带自己的那一份。
        write_index(
            &measurement_dir,
            &previous_index_json("job-0035", "demo", vec![capture_entry(0, 0xa0, 1_234)]),
        );
        let receipt = receipt_with_raw(
            json!({
                "level_dbfs": -24.0,
                "devices": { "settle_ms": 1_200 },
                "sweep": full_band_root_sweep(5.0),
            }),
            &[2],
        );
        let index = next_batch_with_receipt(
            &measurement_dir,
            "job-0036",
            &receipt,
            b"receipt-0036",
            &[verified_capture(2, 0xc0, 3_456)],
        );
        assert_eq!(index["merged"], json!(true), "{index}");
        let captures = index["captures"].as_array().expect("captures");
        assert_eq!(captures.len(), 2, "{index}");
        assert_eq!(captures[0]["channel"], json!(0), "{index}");
        assert!(captures[0].get("level_dbfs").is_none(), "{index}");
        assert_eq!(captures[1]["channel"], json!(2), "{index}");
        assert_eq!(captures[1]["level_dbfs"], json!(-24.0), "{index}");
        assert_eq!(captures[1]["sweep"]["pre_seconds"], json!(2.7), "{index}");
        let _ = fs::remove_dir_all(root);
    }
}
