//! 测量工具适配器（D-038：测量不再经过 rt-host）。
//!
//! # 为什么是适配器
//!
//! 用户 2026-12-13 定（D-038）：rt-host 是**纯实时 I/O 盒**，完全不知道校准存在——没有
//! 校准旁通、不需要 cal_* 扩展。测量改由一个**专用工具**独占 ALSA 设备完成：播放预生成的
//! 扫频缓冲、录回、把 WAV + 元数据 + sha256 写进**工程目录**；daemon 在调用工具前后负责
//! 停/启 rt-host（释放/收回设备，由 `RtHostLifecycle` 抽象，真实实现走 systemd）。
//! 因此 daemon 的 measure-only job 只通过本模块的 `MeasureTool` trait 发起测量，不直接
//! shell out、也不碰 rt-host 的控制通道；测试用 `FakeMeasure` 直接产出预置 WAV，不需要
//! 设备、不出声。
//!
//! # 文件契约（daemon 只认文件，不认 stdout 摘要）
//!
//! 工具必须把产物写进 `request.measurement_dir`：
//! - `capture/ch<channel>.wav`：采集 WAV（daemon 会重算 sha256、解析 RIFF/WAVE 头）；
//! - `tool-receipt.json`（schema `TOOL_RECEIPT_SCHEMA`）：工具自报的 WAV 路径 / sha256 /
//!   bytes / 采样率 / 声道数 / 帧数 / 时间戳。daemon 逐项校验后才落工程索引与 manifest，
//!   任何不一致都失败（`E_MEASURE_TOOL`），绝不把未校验的字节当测量数据。
//!
//! # 两个实现与选择
//!
//! - `FakeMeasure`：测试/嵌入用，确定性生成合法 WAV + 回执（不碰设备）；
//! - `ExternalTool`：真实用，按配置程序（默认 `khaen-measure`，可被环境变量覆盖）执行
//!   `measure` 子命令；**不经过 khaen-sound、不做时间窗/配额判断**（时间窗只是开发期在
//!   设备上手动测试的纪律，不是产品功能；生产授权就是"用户在界面上点了开始校准"）。
//! - 选择：`parse_tool_selection`（`KHAEN_CAL_MEASURE_TOOL=fake|external`，默认
//!   external；`KHAEN_CAL_MEASURE_PROGRAM` 覆盖程序；`KHAEN_CAL_MEASURE_RT_HOST_UNIT`
//!   覆盖停/启的 systemd 单元名，`off` 表示不管理 rt-host）。
//!
//! # RT 线程边界
//!
//! 本模块只在 daemon 的**控制面/job 非实时线程**里执行：`Command::spawn`、文件读写、锁都
//! 在这里；rt-check 的 RT 路径（[scan] 模块）与本模块无关，不许在 RT 线程里引入文件 I/O
//! 或分配。WAV 生成（`FakeMeasure`）也只发生在非 RT 线程。

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use khaen_host::sha256_hex;

/// 工具回执文件名（工具写进 measurement 目录；daemon 只认这个文件）。
pub const TOOL_RECEIPT_FILE: &str = "tool-receipt.json";
/// 工具回执 schema。
pub const TOOL_RECEIPT_SCHEMA: &str = "khaen-measure-tool-receipt/v1";
/// 工具写采集 WAV 的目录名（measurement 目录内）。
pub const MEASUREMENT_CAPTURE_DIR: &str = "capture";
/// 稳定错误码：测量工具不可用 / 执行失败 / 回执畸形（不伪造测量数据）。
pub const E_MEASURE_TOOL: &str = "E_MEASURE_TOOL";
/// 环境变量：选择适配器（`fake` | `external`；默认 `external`）。
pub const TOOL_ENV: &str = "KHAEN_CAL_MEASURE_TOOL";
/// 环境变量：真实测量工具的路径/程序名（默认 `khaen-measure`）。
pub const PROGRAM_ENV: &str = "KHAEN_CAL_MEASURE_PROGRAM";
/// 环境变量：调用工具前后停/启的 rt-host systemd 单元（`off` = 不管理）。
pub const RT_HOST_UNIT_ENV: &str = "KHAEN_CAL_MEASURE_RT_HOST_UNIT";
/// 默认 rt-host systemd 单元名（与 deploy/khaen-rt-host.service 一致）。
pub const DEFAULT_RT_HOST_UNIT: &str = "khaen-rt-host";
/// 默认真实测量工具程序名。
pub const DEFAULT_PROGRAM: &str = "khaen-measure";
/// 工具回执文件大小上限（只含元数据；WAV 单独按 byte 校验）。
pub const MAX_TOOL_RECEIPT_BYTES: u64 = 1024 * 1024;
/// 默认工具执行超时（扫频 + 录回；真实工具自己有更细的超时）。
pub const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// 一次测量的请求（daemon -> 工具）。
#[derive(Debug, Clone, PartialEq)]
pub struct MeasureRequest {
    /// 工程 id（工具写进回执，daemon 用来落工程目录）。
    pub project: String,
    /// 工具的输出目录（`projects/<id>/measurement/`；daemon 已创建）。
    pub measurement_dir: PathBuf,
    /// 要测量的 DAC 通道（None = 工具自己的默认配置）。
    pub channels: Option<Vec<u32>>,
    /// 驱动电平（dBFS；None = 工具自己的默认配置）。
    pub level_dbfs: Option<f64>,
    /// 采样率（Hz；None = 工具自己的默认配置）。
    pub sample_rate_hz: Option<u32>,
    /// 是否已授权可闻扫频（P08：生产上就是用户在界面点了开始校准）。
    pub audible: bool,
}

/// 工具回执里的一份采集 WAV（工具自报；daemon 逐项校验）。
#[derive(Debug, Clone, PartialEq)]
pub struct MeasuredCapture {
    /// DAC 通道。
    pub channel: u32,
    /// WAV 的绝对路径。
    pub path: PathBuf,
    /// 工具声明的 sha256（daemon 会重算比对）。
    pub sha256: String,
    /// 工具声明的字节数（daemon 会与真实文件长度比对）。
    pub bytes: u64,
    /// 采样率（Hz；daemon 会与 WAV 头比对）。
    pub sample_rate_hz: u32,
    /// 声道数（daemon 会与 WAV 头比对）。
    pub channels: u16,
    /// 帧数（点位数；daemon 会与 WAV 头比对）。
    pub frames: u64,
    /// 采集完成时刻（unix 秒；工具时钟）。
    pub recorded_unix: u64,
}

/// 解析后的工具回执。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolReceipt {
    /// 工具名（写进 measurement.json / report.json）。
    pub tool: String,
    /// 工具版本（可缺省）。
    pub tool_version: Option<String>,
    /// 采集完成时刻（unix 秒）。
    pub recorded_unix: u64,
    /// 采集 WAV 列表（非空）。
    pub captures: Vec<MeasuredCapture>,
    /// 回执原文（job 产物逐字段拷贝用）。
    pub raw: Value,
}

/// 测量失败（稳定码 + 人读消息）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeasureError {
    /// 稳定错误码（`E_MEASURE_TOOL` 或工具自己的稳定码）。
    pub code: String,
    /// 人读消息。
    pub message: String,
}

impl MeasureError {
    /// 构造。
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }

    /// 工具层失败（固定 `E_MEASURE_TOOL`）。
    pub fn tool(message: impl Into<String>) -> Self {
        Self::new(E_MEASURE_TOOL, message)
    }
}

impl std::fmt::Display for MeasureError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for MeasureError {}

/// 真实的 rt-host 停/启抽象（D-038：工具执行期间设备必须归工具独占）。
///
/// 生产实现走 systemd；测试只在构造层面覆盖选择逻辑，**不执行**（不碰设备、不动服务）。
pub trait RtHostLifecycle: Send + Sync {
    /// 停掉 rt-host，释放 ALSA 设备。
    fn suspend(&self) -> Result<(), MeasureError>;
    /// 启回 rt-host（它会重新编排并继续播放；plan_watch 约 1 s 内重推方案）。
    fn resume(&self) -> Result<(), MeasureError>;
}

/// 不管理 rt-host（测试/嵌入式；真实环境里若 rt-host 仍独占设备，工具会自己如实失败）。
#[derive(Debug, Default)]
pub struct NoopRtHostLifecycle;

impl RtHostLifecycle for NoopRtHostLifecycle {
    fn suspend(&self) -> Result<(), MeasureError> {
        Ok(())
    }

    fn resume(&self) -> Result<(), MeasureError> {
        Ok(())
    }
}

/// systemd 停/启 `khaen-rt-host`（真实生产路径）。
#[derive(Debug, Clone)]
pub struct SystemdRtHostLifecycle {
    unit: String,
}

impl SystemdRtHostLifecycle {
    /// 指定单元名（默认 `DEFAULT_RT_HOST_UNIT`）。
    pub fn new(unit: impl Into<String>) -> Self {
        Self { unit: unit.into() }
    }

    fn run(&self, action: &str) -> Result<(), MeasureError> {
        let output = Command::new("systemctl")
            .arg(action)
            .arg(&self.unit)
            .output()
            .map_err(|error| {
                MeasureError::tool(format!(
                    "systemctl {action} {} cannot be executed: {error}",
                    self.unit
                ))
            })?;
        if output.status.success() {
            return Ok(());
        }
        Err(MeasureError::tool(format!(
            "systemctl {action} {} failed ({}): {}",
            self.unit,
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

impl RtHostLifecycle for SystemdRtHostLifecycle {
    fn suspend(&self) -> Result<(), MeasureError> {
        self.run("stop")
    }

    fn resume(&self) -> Result<(), MeasureError> {
        self.run("start")
    }
}

/// 测量工具适配器：跑一次测量，把 WAV + 回执写进 `request.measurement_dir`。
///
/// 实现方**必须**只在非 RT 线程被调用（本模块的调用点是 daemon 的 job 非实时 stage）。
pub trait MeasureTool: Send + Sync {
    /// 工具标识（写进 measurement.json / report.json；不参与能力上报）。
    fn name(&self) -> &str;

    /// 跑一次测量；成功时 `request.measurement_dir` 里已有 WAV 与 `tool-receipt.json`。
    fn measure(&self, request: &MeasureRequest) -> Result<(), MeasureError>;
}

/// 测试用假测量工具：不碰设备、不出声；按参数生成确定性 WAV + 回执。
///
/// WAV 是 24-bit PCM（与 rt-host 采集同格式族），首帧 1.0 之后指数衰减的冲激，长度固定；
/// 回执逐字段与文件真实字节一致（除非显式打开 `corrupt_receipt_sha256` 做负向测试）。
pub struct FakeMeasure {
    state: Mutex<FakeState>,
}

struct FakeState {
    calls: Vec<MeasureRequest>,
    sample_rate_hz: u32,
    capture_channels: u16,
    frames: u64,
    corrupt_receipt_sha256: bool,
}

impl Default for FakeMeasure {
    fn default() -> Self {
        Self {
            state: Mutex::new(FakeState {
                calls: Vec::new(),
                sample_rate_hz: 48_000,
                capture_channels: 2,
                frames: 4_096,
                corrupt_receipt_sha256: false,
            }),
        }
    }
}

impl FakeMeasure {
    /// 新建（Arc 直接交给 backend）。
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// 覆盖生成的采样率/声道数/帧数（测试断言用）。
    pub fn with_shape(
        self: Arc<Self>,
        sample_rate_hz: u32,
        capture_channels: u16,
        frames: u64,
    ) -> Arc<Self> {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.sample_rate_hz = sample_rate_hz;
            state.capture_channels = capture_channels.max(1);
            state.frames = frames.max(1);
        }
        self
    }

    /// 让回执里的 sha256 与真实文件不符（负向测试：daemon 必须拒绝）。
    pub fn corrupt_receipt_sha256(&self) {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .corrupt_receipt_sha256 = true;
    }

    /// 调用记录（断言 daemon 传了什么）。
    pub fn calls(&self) -> Vec<MeasureRequest> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .calls
            .clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl MeasureTool for FakeMeasure {
    fn name(&self) -> &str {
        "fake-measure"
    }

    fn measure(&self, request: &MeasureRequest) -> Result<(), MeasureError> {
        let (sample_rate_hz, capture_channels, frames, corrupt) = {
            let mut state = self.lock();
            state.calls.push(request.clone());
            (
                state.sample_rate_hz,
                state.capture_channels,
                state.frames,
                state.corrupt_receipt_sha256,
            )
        };
        let capture_dir = request.measurement_dir.join(MEASUREMENT_CAPTURE_DIR);
        std::fs::create_dir_all(&capture_dir).map_err(|error| {
            MeasureError::tool(format!(
                "fake measure cannot create {}: {error}",
                capture_dir.display()
            ))
        })?;
        let channels = match &request.channels {
            Some(channels) if !channels.is_empty() => channels.clone(),
            _ => vec![0],
        };
        let pcm = impulse_pcm24(capture_channels, frames);
        let mut captures = Vec::with_capacity(channels.len());
        for channel in channels {
            let bytes = khaen_calibration::stage_backend::encode_wav_pcm24_interleaved(
                &pcm,
                capture_channels,
                sample_rate_hz,
            );
            let path = capture_dir.join(format!("ch{channel}.wav"));
            std::fs::write(&path, &bytes).map_err(|error| {
                MeasureError::tool(format!(
                    "fake measure cannot write {}: {error}",
                    path.display()
                ))
            })?;
            let sha256 = if corrupt {
                "0".repeat(64)
            } else {
                sha256_hex(&bytes)
            };
            captures.push(json!({
                "channel": channel,
                "path": path.display().to_string(),
                "sha256": sha256,
                "bytes": bytes.len(),
                "sample_rate_hz": sample_rate_hz,
                "channels": capture_channels,
                "frames": frames,
                "recorded_unix": unix_now(),
            }));
        }
        let receipt = json!({
            "schema": TOOL_RECEIPT_SCHEMA,
            "tool": self.name(),
            "tool_version": env!("CARGO_PKG_VERSION"),
            "recorded_unix": unix_now(),
            "audible": request.audible,
            "project": request.project,
            "sample_rate_hz": sample_rate_hz,
            "captures": captures,
        });
        let receipt_bytes = serde_json::to_vec_pretty(&receipt).map_err(|error| {
            MeasureError::tool(format!(
                "fake measure cannot serialize its receipt: {error}"
            ))
        })?;
        std::fs::write(
            request.measurement_dir.join(TOOL_RECEIPT_FILE),
            receipt_bytes,
        )
        .map_err(|error| {
            MeasureError::tool(format!(
                "fake measure cannot write {}: {error}",
                request.measurement_dir.join(TOOL_RECEIPT_FILE).display()
            ))
        })?;
        Ok(())
    }
}

/// 真实测量工具（默认 `khaen-measure`，可配置）：工具运行期间独占设备。
///
/// 调用序列：停 rt-host（`RtHostLifecycle::suspend`）-> 执行工具 `measure` 子命令 ->
/// 启回 rt-host（`RtHostLifecycle::resume`；工具失败也一定尝试启回，失败如实报）。
/// 工具负责在 `--output-dir` 下写 WAV 与 `tool-receipt.json`；daemon 只认文件。
pub struct ExternalTool {
    program: String,
    timeout: Duration,
    rt_host: Arc<dyn RtHostLifecycle>,
}

impl ExternalTool {
    /// 默认：systemd 管理 `khaen-rt-host`。
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            timeout: DEFAULT_TOOL_TIMEOUT,
            rt_host: Arc::new(SystemdRtHostLifecycle::new(DEFAULT_RT_HOST_UNIT)),
        }
    }

    /// 注入 rt-host 生命周期实现（测试/嵌入式；生产用 systemd）。
    pub fn with_rt_host_lifecycle(mut self, lifecycle: Arc<dyn RtHostLifecycle>) -> Self {
        self.rt_host = lifecycle;
        self
    }

    /// 覆盖执行超时。
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// 从环境变量构造（`KHAEN_CAL_MEASURE_PROGRAM` / `KHAEN_CAL_MEASURE_RT_HOST_UNIT`）。
    pub fn from_env(program: Option<&str>, rt_host_unit: Option<&str>) -> Self {
        let program = program
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(DEFAULT_PROGRAM)
            .to_string();
        let mut tool = ExternalTool {
            program,
            timeout: DEFAULT_TOOL_TIMEOUT,
            rt_host: Arc::new(NoopRtHostLifecycle),
        };
        match rt_host_unit.map(str::trim) {
            None | Some("") => {
                tool.rt_host = Arc::new(SystemdRtHostLifecycle::new(DEFAULT_RT_HOST_UNIT));
            }
            Some(value)
                if value.eq_ignore_ascii_case("off") || value.eq_ignore_ascii_case("none") =>
            {
                tool.rt_host = Arc::new(NoopRtHostLifecycle);
            }
            Some(unit) => {
                tool.rt_host = Arc::new(SystemdRtHostLifecycle::new(unit));
            }
        }
        tool
    }

    fn command(&self, request: &MeasureRequest) -> Command {
        let mut command = Command::new(&self.program);
        command.arg("measure");
        command.arg("--project").arg(&request.project);
        command.arg("--output-dir").arg(&request.measurement_dir);
        if request.audible {
            command.arg("--audible");
        }
        if let Some(channels) = &request.channels {
            let list = channels
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",");
            command.arg("--channels").arg(list);
        }
        if let Some(level) = request.level_dbfs {
            command.arg("--level-dbfs").arg(level.to_string());
        }
        if let Some(sample_rate) = request.sample_rate_hz {
            command.arg("--sample-rate-hz").arg(sample_rate.to_string());
        }
        command
            .arg("--json")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn run_tool(&self, request: &MeasureRequest) -> Result<(), MeasureError> {
        let mut child = self.command(request).spawn().map_err(|error| {
            MeasureError::tool(format!(
                "measurement tool {:?} cannot be executed: {error} (set {PROGRAM_ENV} to the khaen-measure binary)",
                self.program
            ))
        })?;
        let deadline = Instant::now() + self.timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let output = child.wait_with_output().map_err(|error| {
                        MeasureError::tool(format!(
                            "measurement tool {:?} finished but its output cannot be collected: {error}",
                            self.program
                        ))
                    })?;
                    if status.success() {
                        return Ok(());
                    }
                    return Err(MeasureError::tool(format!(
                        "measurement tool {:?} failed ({}): {}",
                        self.program,
                        status,
                        String::from_utf8_lossy(&output.stderr).trim()
                    )));
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(MeasureError::tool(format!(
                            "measurement tool {:?} did not finish within {:?}; it was killed and no measurement is recorded",
                            self.program, self.timeout
                        )));
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(error) => {
                    return Err(MeasureError::tool(format!(
                        "measurement tool {:?} cannot be observed: {error}",
                        self.program
                    )))
                }
            }
        }
    }
}

impl MeasureTool for ExternalTool {
    fn name(&self) -> &str {
        "external-tool"
    }

    fn measure(&self, request: &MeasureRequest) -> Result<(), MeasureError> {
        if !request.audible {
            return Err(MeasureError::tool(
                "measurement tool refuses an unauthorized run: request.audible must be true (P08)",
            ));
        }
        self.rt_host.suspend()?;
        let outcome = self.run_tool(request);
        let resumed = self.rt_host.resume();
        match (outcome, resumed) {
            (Ok(()), Ok(())) => Ok(()),
            (Ok(()), Err(error)) => Err(MeasureError::tool(format!(
                "measurement finished but rt-host could not be started again: {}",
                error.message
            ))),
            (Err(error), Ok(())) => Err(error),
            (Err(error), Err(resume_error)) => Err(MeasureError::tool(format!(
                "{}; additionally rt-host could not be started again: {}",
                error.message, resume_error.message
            ))),
        }
    }
}

/// 适配器选择（`KHAEN_CAL_MEASURE_TOOL` 的解析结果）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolSelection {
    /// 测试用假工具。
    Fake,
    /// 真实外部工具（程序可配置）。
    External {
        /// 程序路径/名（默认 `khaen-measure`）。
        program: String,
    },
}

/// 解析适配器选择（纯函数；测试不读进程环境）。
///
/// - 缺省/空/external：真实工具；
/// - fake：测试用假工具（显式选择才会用；生产配置误写 fake 是显式意图）；
/// - 其他值：拒绝（fail-closed，不静默降级）。
pub fn parse_tool_selection(
    tool: Option<&str>,
    program: Option<&str>,
) -> Result<ToolSelection, MeasureError> {
    let program = program
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_PROGRAM)
        .to_string();
    match tool
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        None | Some("") | Some("external") => Ok(ToolSelection::External { program }),
        Some("fake") => Ok(ToolSelection::Fake),
        Some(other) => Err(MeasureError::tool(format!(
            "invalid {TOOL_ENV} value {other:?}: expected \"external\" (default) or \"fake\" (tests only)"
        ))),
    }
}

/// 按环境变量构造工具（daemon 启动时一次；错误作为不可用原因交给服务层，不 panic）。
pub fn tool_from_env() -> Result<Arc<dyn MeasureTool>, String> {
    let tool = std::env::var(TOOL_ENV).ok();
    let program = std::env::var(PROGRAM_ENV).ok();
    let unit = std::env::var(RT_HOST_UNIT_ENV).ok();
    match parse_tool_selection(tool.as_deref(), program.as_deref())
        .map_err(|error| error.message)?
    {
        ToolSelection::Fake => Ok(FakeMeasure::new()),
        ToolSelection::External { program } => Ok(Arc::new(ExternalTool::from_env(
            Some(&program),
            unit.as_deref(),
        ))),
    }
}

/// 读并解析工具回执（只接受结构/类型正确的回执；畸形一律报原因，不猜成功）。
pub fn read_tool_receipt(measurement_dir: &Path) -> Result<ToolReceipt, MeasureError> {
    let path = measurement_dir.join(TOOL_RECEIPT_FILE);
    let metadata = std::fs::symlink_metadata(&path).map_err(|error| {
        MeasureError::tool(format!(
            "measurement tool receipt {} cannot be inspected: {error}; no measurement data is fabricated",
            path.display()
        ))
    })?;
    if !metadata.file_type().is_file() {
        return Err(MeasureError::tool(format!(
            "measurement tool receipt {} is not a regular file",
            path.display()
        )));
    }
    let size = metadata.len();
    if size == 0 || size > MAX_TOOL_RECEIPT_BYTES {
        return Err(MeasureError::tool(format!(
            "measurement tool receipt {} is {size} bytes (expected 1..={MAX_TOOL_RECEIPT_BYTES})",
            path.display()
        )));
    }
    let bytes = std::fs::read(&path).map_err(|error| {
        MeasureError::tool(format!(
            "measurement tool receipt {} cannot be read: {error}",
            path.display()
        ))
    })?;
    let raw: Value = serde_json::from_slice(&bytes).map_err(|error| {
        MeasureError::tool(format!(
            "measurement tool receipt {} is not valid JSON: {error}",
            path.display()
        ))
    })?;
    parse_tool_receipt(&raw)
}

fn parse_tool_receipt(raw: &Value) -> Result<ToolReceipt, MeasureError> {
    let object = raw
        .as_object()
        .ok_or_else(|| MeasureError::tool("measurement tool receipt must be a JSON object"))?;
    let schema = object.get("schema").and_then(Value::as_str).unwrap_or("");
    if schema != TOOL_RECEIPT_SCHEMA {
        return Err(MeasureError::tool(format!(
            "measurement tool receipt schema {schema:?} is not {TOOL_RECEIPT_SCHEMA:?}"
        )));
    }
    let tool = string_field(object, "tool")?;
    let tool_version = object
        .get("tool_version")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let recorded_unix = object
        .get("recorded_unix")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            MeasureError::tool("measurement tool receipt has no u64 field recorded_unix")
        })?;
    let captures = object
        .get("captures")
        .and_then(Value::as_array)
        .filter(|captures| !captures.is_empty())
        .ok_or_else(|| {
            MeasureError::tool(
                "measurement tool receipt has no non-empty captures array: a measurement without a captured WAV is not recorded",
            )
        })?;
    let mut parsed = Vec::with_capacity(captures.len());
    for capture in captures {
        let capture = capture.as_object().ok_or_else(|| {
            MeasureError::tool("measurement tool receipt captures entries must be objects")
        })?;
        let channel = u32::try_from(capture.get("channel").and_then(Value::as_u64).ok_or_else(
            || MeasureError::tool("measurement tool receipt capture has no u64 field channel"),
        )?)
        .map_err(|_| {
            MeasureError::tool("measurement tool receipt capture channel does not fit u32")
        })?;
        let path = string_field(capture, "path")?;
        let path = PathBuf::from(path);
        if !path.is_absolute() {
            return Err(MeasureError::tool(format!(
                "measurement tool receipt capture path {} is not absolute: the daemon reads the exact file the tool reported",
                path.display()
            )));
        }
        let sha256 = string_field(capture, "sha256")?;
        if sha256.len() != 64 || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(MeasureError::tool(format!(
                "measurement tool receipt capture sha256 {sha256:?} is not 64 hex chars"
            )));
        }
        let bytes = capture
            .get("bytes")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                MeasureError::tool("measurement tool receipt capture has no u64 field bytes")
            })?;
        let sample_rate_hz = u32::try_from(
            capture
                .get("sample_rate_hz")
                .and_then(Value::as_u64)
                .ok_or_else(|| {
                    MeasureError::tool(
                        "measurement tool receipt capture has no u64 field sample_rate_hz",
                    )
                })?,
        )
        .map_err(|_| {
            MeasureError::tool("measurement tool receipt capture sample_rate_hz does not fit u32")
        })?;
        let channels = u16::try_from(capture.get("channels").and_then(Value::as_u64).ok_or_else(
            || MeasureError::tool("measurement tool receipt capture has no u64 field channels"),
        )?)
        .map_err(|_| {
            MeasureError::tool("measurement tool receipt capture channels does not fit u16")
        })?;
        let frames = capture
            .get("frames")
            .and_then(Value::as_u64)
            .filter(|frames| *frames > 0)
            .ok_or_else(|| {
                MeasureError::tool(
                    "measurement tool receipt capture has no positive u64 field frames (point count)",
                )
            })?;
        let recorded_unix = capture
            .get("recorded_unix")
            .and_then(Value::as_u64)
            .unwrap_or(recorded_unix);
        parsed.push(MeasuredCapture {
            channel,
            path,
            sha256,
            bytes,
            sample_rate_hz,
            channels,
            frames,
            recorded_unix,
        });
    }
    Ok(ToolReceipt {
        tool,
        tool_version,
        recorded_unix,
        captures: parsed,
        raw: raw.clone(),
    })
}

fn string_field(
    object: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<String, MeasureError> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            MeasureError::tool(format!(
                "measurement tool receipt field {key} is missing, not a string, or empty"
            ))
        })
}

fn impulse_pcm24(channels: u16, frames: u64) -> Vec<u8> {
    let channels = u64::from(channels.max(1));
    let mut pcm = Vec::with_capacity((frames.saturating_mul(channels) * 3) as usize);
    for frame in 0..frames {
        let value = if frame == 0 {
            1.0f64
        } else {
            (-(frame as f64) / 512.0).exp() * 0.5
        };
        let sample = (value.clamp(-1.0, 1.0) * 8_388_607.0).round() as i32;
        let bytes = sample.to_le_bytes();
        for _ in 0..channels {
            pcm.extend_from_slice(&bytes[0..3]);
        }
    }
    pcm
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

    #[test]
    fn tool_selection_is_strict_and_defaults_to_the_external_tool() {
        assert_eq!(
            parse_tool_selection(None, None).expect("default selection"),
            ToolSelection::External {
                program: DEFAULT_PROGRAM.to_string()
            }
        );
        assert_eq!(
            parse_tool_selection(Some(""), Some("")).expect("empty defaults"),
            ToolSelection::External {
                program: DEFAULT_PROGRAM.to_string()
            }
        );
        assert_eq!(
            parse_tool_selection(Some("EXTERNAL"), Some("/opt/khaen/bin/khaen-measure"))
                .expect("explicit external"),
            ToolSelection::External {
                program: "/opt/khaen/bin/khaen-measure".to_string()
            }
        );
        assert_eq!(
            parse_tool_selection(Some("fake"), None).expect("fake"),
            ToolSelection::Fake
        );
        // 未知值 fail-closed（不静默降级成 external）。
        let error = parse_tool_selection(Some("sandbox"), None).expect_err("unknown selection");
        assert_eq!(error.code, E_MEASURE_TOOL);
        assert!(error.message.contains(TOOL_ENV), "{}", error.message);
    }

    #[test]
    fn receipt_parsing_rejects_malformed_receipts_instead_of_guessing() {
        // 绝对路径要在 Windows/Linux 都是绝对的，用系统临时目录拼一个。
        let abs_path = std::env::temp_dir().join("khaen-receipt-abs.wav");
        let valid_capture = json!({
            "channel": 0,
            "path": abs_path.display().to_string(),
            "sha256": "a".repeat(64),
            "bytes": 100,
            "sample_rate_hz": 48_000,
            "channels": 2,
            "frames": 10,
            "recorded_unix": 1_700_000_000,
        });
        let valid = json!({
            "schema": TOOL_RECEIPT_SCHEMA,
            "tool": "fake-measure",
            "tool_version": "test",
            "recorded_unix": 1_700_000_000,
            "captures": [valid_capture],
        });
        let receipt = parse_tool_receipt(&valid).expect("valid receipt");
        assert_eq!(receipt.tool, "fake-measure");
        assert_eq!(receipt.captures.len(), 1);
        assert_eq!(receipt.captures[0].frames, 10);

        for malformed in [
            json!({}),
            json!({ "schema": "other", "tool": "x", "recorded_unix": 1, "captures": [valid_capture] }),
            json!({ "schema": TOOL_RECEIPT_SCHEMA, "tool": "", "recorded_unix": 1, "captures": [valid_capture] }),
            json!({ "schema": TOOL_RECEIPT_SCHEMA, "tool": "x", "captures": [valid_capture] }),
            json!({ "schema": TOOL_RECEIPT_SCHEMA, "tool": "x", "recorded_unix": 1, "captures": [] }),
            json!({ "schema": TOOL_RECEIPT_SCHEMA, "tool": "x", "recorded_unix": 1, "captures": [{ "channel": 0 }] }),
        ] {
            let error = parse_tool_receipt(&malformed).expect_err("malformed receipt");
            assert_eq!(error.code, E_MEASURE_TOOL, "{malformed}");
        }
        // 相对路径 / 帧数为 0 / sha 不是 64 hex：都拒绝。
        for (key, value) in [
            ("path", json!("relative/ch0.wav")),
            ("frames", json!(0)),
            ("sha256", json!("zz")),
        ] {
            let mut capture = valid_capture.clone();
            capture[key] = value;
            let receipt = json!({
                "schema": TOOL_RECEIPT_SCHEMA,
                "tool": "x",
                "recorded_unix": 1,
                "captures": [capture],
            });
            assert!(parse_tool_receipt(&receipt).is_err(), "{key}");
        }
    }
}
