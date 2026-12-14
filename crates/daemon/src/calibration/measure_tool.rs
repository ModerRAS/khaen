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
//! - `ExternalTool`：真实用，默认调用**发布件里的同一个 `khaen` 二进制**的隐藏子命令
//!   （`<khaen-bin>/khaen measure-worker measure …`，D-040/D-041：不新增第 4 个可执行，
//!   也不 shell out 已不再分发的 `khaen-measure`）；**不做时间窗/配额判断**（时间窗只是
//!   开发期在设备上手动测试的纪律，不是产品功能；生产授权就是"用户在界面上点了开始校准"）。
//! - 选择：`parse_tool_selection`（`KHAEN_CAL_MEASURE_TOOL=fake|external`，默认
//!   external；`KHAEN_CAL_MEASURE_PROGRAM` 覆盖程序——显式覆盖时**不加**隐藏子命令，
//!   保持老部署/测试里"程序自己吃 `measure` 子命令"的旧用法；
//!   `KHAEN_CAL_MEASURE_RT_HOST_UNIT` 覆盖停/启的 systemd 单元名，`off` 表示不管理 rt-host）。
//!
//! # 设备参数（T366）
//!
//! worker 自己会从环境变量取设备缺省（`--playback-device` 读 `KHAEN_ALSA_DEVICE` 再缺省
//! `default`；`--capture-device` 读 `KHAEN_UMIK_DEVICE` 再缺省 **`hw:0,0`**），但那两个变量
//! 只写在 **rt-host 的** env 里（`deploy/rt-host.env.example`），daemon 的 env 里没有：新装机器上
//! daemon 编排的测量会去采 `hw:0,0`（MOTU 自己的输入）而不是 UMIK，录回来近似静音、质量门必然失败
//! （2026-12-14 真机排查）。所以 daemon 必须**显式**传设备：`playback_device` 来自 daemon 自己的
//! `KHAEN_ALSA_DEVICE`，`capture_device` 来自已保存的 `MicProfile.device`（测量链路以 profile 为准）。
//! 两者都是 `Option`：None = 不传这个开关，保留 worker 自己的缺省（旧行为不变）。
//!
//! # 尚未落地的一段（如实写在这里，不许在文档里假装能测）
//!
//! worker 那一侧目前只有 `khaen-measure` 的既有子命令（`plan`/`gate`/`snapshot`/`run`），
//! **没有**本模块调用的 `measure --project … --output-dir … --json` 契约，也没有
//! `tool-receipt.json` 回执；`khaen-measure` 的真测量出口还要 spawn `khaen-sound`（发布件里
//! 没有）。因此本模块的默认调用目前会拿到 worker 的"未知子命令"失败（退出码 2）——这是
//! 真实测量实现与 worker 参数契约尚未裁决的缺口，不是配置问题；daemon 不会伪造测量数据。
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
/// 环境变量：覆盖真实测量**程序**。
///
/// 显式给出时按旧用法处理：程序自己吃 `measure …`，**不加**隐藏子命令
/// （兼容老部署、把工具装到别处的设备、以及测试脚本）。
pub const PROGRAM_ENV: &str = "KHAEN_CAL_MEASURE_PROGRAM";
/// 环境变量：调用工具前后停/启的 rt-host systemd 单元（`off` = 不管理）。
pub const RT_HOST_UNIT_ENV: &str = "KHAEN_CAL_MEASURE_RT_HOST_UNIT";
/// 默认 rt-host systemd 单元名（与 deploy/khaen-rt-host.service 一致）。
pub const DEFAULT_RT_HOST_UNIT: &str = "khaen-rt-host";
/// 发布件里的默认程序名：与 daemon 同目录的 `khaen`（找不到就退回 PATH 里的 `khaen`）。
///
/// D-040/D-041：测量 worker 是同一个 `khaen` 二进制的隐藏子命令，不是第 4 个可执行，
/// 也不是单独分发的 `khaen-measure`（后者自 D-040 起不再随发布件提供）。
pub const DEFAULT_PROGRAM: &str = "khaen";
/// worker 的隐藏子命令名（与 `crates/cli` 的 `MEASURE_WORKER_SUBCOMMAND` 同一口径）。
///
/// 改名会让发布件里的测量 job 找不到 worker：两边是同一条约定，必须一起改。
pub const MEASURE_WORKER_SUBCOMMAND: &str = "measure-worker";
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
    /// 播放设备（ALSA 名，如 `hw:CARD=UltraLitemk5,DEV=0`；T366）。
    ///
    /// Some = daemon 显式把 `--playback-device <dev>` 传给 worker；None = 不传，
    /// 保留 worker 自己的缺省（`KHAEN_ALSA_DEVICE`，再缺省 `default`）。
    pub playback_device: Option<String>,
    /// 采集设备（ALSA 名，如 `hw:CARD=U18dB,DEV=0`；T366）。
    ///
    /// Some = daemon 显式把 `--capture-device <dev>` 传给 worker；None = 不传，
    /// 保留 worker 自己的缺省（`KHAEN_UMIK_DEVICE`，再缺省 `hw:0,0`——新装机器上通常是错的）。
    pub capture_device: Option<String>,
    /// 逐通道驱动电平（dBFS；T372b：闭环搜索给出的每通道电平）。
    ///
    /// 空 = 不传 `--channel-level-dbfs`，该通道走 `level_dbfs` / worker 缺省（旧行为逐字不变）。
    /// 每个 `(channel, level_dbfs)` 拼成一条 `--channel-level-dbfs <ch>:<db>`。
    pub channel_levels: Vec<(u32, f64)>,
    /// 逐通道扫频带限（Hz；T369 的 `--channel-band`，T372b 起由 job 直接给出）。
    ///
    /// 空 = 不传 `--channel-band`（全带宽 20 Hz–20 kHz）。每个
    /// `(channel, start_hz, end_hz)` 拼成一条 `--channel-band <ch>:<low>-<high>`。
    pub channel_bands: Vec<(u32, f64, f64)>,
    /// 单遍扫频时长（秒；T372b：探针用短扫频）。
    ///
    /// None = 不传 `--sweep-seconds`，worker 用缺省 5 s（**正式测量就是这个口径**）。
    pub sweep_seconds: Option<f64>,
    /// 每通道重复遍数（T372b：探针 1 遍）。
    ///
    /// None = 不传 `--repeats`，worker 用缺省 3 遍（**正式测量就是这个口径**）。
    pub repeats: Option<u32>,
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

/// 发布件默认程序：与 daemon 同目录的 `khaen`；找不到就退回 PATH 里的 `khaen`。
///
/// 为什么先看同目录：发布件 `/opt/khaen/current/bin/` 里 `khaen-daemon` 与 `khaen` 并排，
/// 而 PATH 可能指向另一份（开发机、旧版本、用户自己装的），同目录是唯一确定的那个。
pub fn default_program() -> String {
    program_near_exe(std::env::current_exe().ok().as_deref())
}

/// 纯函数版：`exe`（daemon 自己的路径）的同级有没有 `khaen`；有就用绝对路径，否则交给 PATH。
fn program_near_exe(exe: Option<&Path>) -> String {
    let Some(dir) = exe.and_then(Path::parent) else {
        return DEFAULT_PROGRAM.to_string();
    };
    let candidate = dir.join(format!("{DEFAULT_PROGRAM}{}", std::env::consts::EXE_SUFFIX));
    if is_executable_file(&candidate) {
        candidate.display().to_string()
    } else {
        DEFAULT_PROGRAM.to_string()
    }
}

/// 文件存在且可执行（Windows 上按扩展名判定，见 `file_name` 已带 `EXE_SUFFIX`）。
///
/// 与 `crates/cli/src/dev.rs` 找同目录工具的口径一致：发布件的可执行位丢了要能发现。
fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// 真实测量 worker（默认 `khaen measure-worker`，可配置）：工具运行期间独占设备。
///
/// 调用序列：停 rt-host（`RtHostLifecycle::suspend`）-> 执行 worker 的 `measure` 子命令 ->
/// 启回 rt-host（`RtHostLifecycle::resume`；工具失败也一定尝试启回，失败如实报）。
/// worker 负责在 `--output-dir` 下写 WAV 与 `tool-receipt.json`；daemon 只认文件。
///
/// 两种调用形状（默认 + 兼容开关）：
/// - **发布件默认**（`program` = 同目录 `khaen`，`subcommand` = `Some(measure-worker)`）：
///   `<khaen-bin>/khaen measure-worker measure …`——同一个 `khaen` 二进制的第二个角色；
/// - **显式覆盖**（`KHAEN_CAL_MEASURE_PROGRAM=…`）：`<程序> measure …`，**不加**子命令，
///   保持老部署/测试脚本的旧用法。
pub struct ExternalTool {
    program: String,
    /// `Some(MEASURE_WORKER_SUBCOMMAND)` = 发布件默认调用；`None` = 显式覆盖（旧契约）。
    subcommand: Option<&'static str>,
    timeout: Duration,
    rt_host: Arc<dyn RtHostLifecycle>,
}

impl ExternalTool {
    /// 显式程序（旧契约：程序直接吃 `measure …`，不加隐藏子命令）。
    ///
    /// 给显式配置与测试用；发布件默认走 [`ExternalTool::worker`]。
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            subcommand: None,
            timeout: DEFAULT_TOOL_TIMEOUT,
            rt_host: Arc::new(SystemdRtHostLifecycle::new(DEFAULT_RT_HOST_UNIT)),
        }
    }

    /// 发布件默认：同目录的 `khaen` + 隐藏子命令 `measure-worker`（D-041）。
    pub fn worker() -> Self {
        Self {
            subcommand: Some(MEASURE_WORKER_SUBCOMMAND),
            ..Self::new(default_program())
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
    ///
    /// `program` 为 `None`/空 = 发布件默认（同目录 `khaen` + `measure-worker`）；
    /// 显式值 = 覆盖程序且**不加**子命令（旧用法，兼容老部署与测试脚本）。
    pub fn from_env(program: Option<&str>, rt_host_unit: Option<&str>) -> Self {
        let explicit = program.map(str::trim).filter(|value| !value.is_empty());
        let mut tool = match explicit {
            Some(program) => ExternalTool::new(program),
            None => ExternalTool::worker(),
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

    /// 人读调用标签（错误信息里点名「到底跑了什么」）。
    fn invocation(&self) -> String {
        match self.subcommand {
            Some(subcommand) => format!("{} {subcommand}", self.program),
            None => self.program.clone(),
        }
    }

    /// 启动失败时的固定措辞：点名发布件里的真实形状（`<dir>/khaen measure-worker`），
    /// 而不是让用户去找已经不再分发的 `khaen-measure`。
    fn cannot_execute(&self, error: &std::io::Error) -> MeasureError {
        MeasureError::tool(format!(
            "measurement worker {:?} cannot be executed: {error}; in a published install the worker is <khaen-bin-dir>/khaen {MEASURE_WORKER_SUBCOMMAND} next to khaen-daemon ({PROGRAM_ENV} overrides the program only, and then no worker subcommand is added)",
            self.invocation()
        ))
    }

    fn command(&self, request: &MeasureRequest) -> Command {
        let mut command = Command::new(&self.program);
        if let Some(subcommand) = self.subcommand {
            // D-041：发布件里 worker 是 `khaen` 的隐藏子命令，必须拼在最前面。
            command.arg(subcommand);
        }
        command.arg("measure");
        command.arg("--project").arg(&request.project);
        command.arg("--output-dir").arg(&request.measurement_dir);
        if request.audible {
            command.arg("--audible");
        }
        // T366：设备显式传给 worker，紧跟在 --audible 之后、--channels 之前。
        // worker 的缺省采集设备是 hw:0,0（MOTU 自己的输入），靠 env 缺省只在新装机器上出错；
        // Some 才传，None 保持旧行为（不传这个开关）。
        if let Some(device) = &request.playback_device {
            command.arg("--playback-device").arg(device);
        }
        if let Some(device) = &request.capture_device {
            command.arg("--capture-device").arg(device);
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
        // T372b：逐通道电平/带限 + 探针扫频形状。空/None 一律**不传**，worker 走它自己的
        // 缺省（旧行为逐字不变：没有 target_spl_db 的请求拼出来的 argv 与 T371 完全一致）。
        for (channel, level_dbfs) in &request.channel_levels {
            command
                .arg("--channel-level-dbfs")
                .arg(format!("{channel}:{level_dbfs}"));
        }
        for (channel, start_hz, end_hz) in &request.channel_bands {
            command
                .arg("--channel-band")
                .arg(format!("{channel}:{start_hz}-{end_hz}"));
        }
        if let Some(seconds) = request.sweep_seconds {
            command.arg("--sweep-seconds").arg(seconds.to_string());
        }
        if let Some(repeats) = request.repeats {
            command.arg("--repeats").arg(repeats.to_string());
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
        let mut child = self
            .command(request)
            .spawn()
            .map_err(|error| self.cannot_execute(&error))?;
        let deadline = Instant::now() + self.timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let output = child.wait_with_output().map_err(|error| {
                        MeasureError::tool(format!(
                            "measurement worker {:?} finished but its output cannot be collected: {error}",
                            self.invocation()
                        ))
                    })?;
                    if status.success() {
                        return Ok(());
                    }
                    return Err(MeasureError::tool(format!(
                        "measurement worker {:?} failed ({}): {}",
                        self.invocation(),
                        status,
                        String::from_utf8_lossy(&output.stderr).trim()
                    )));
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(MeasureError::tool(format!(
                            "measurement worker {:?} did not finish within {:?}; it was killed and no measurement is recorded",
                            self.invocation(), self.timeout
                        )));
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(error) => {
                    return Err(MeasureError::tool(format!(
                        "measurement worker {:?} cannot be observed: {error}",
                        self.invocation()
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
                "measurement worker refuses an unauthorized run: request.audible must be true (P08)",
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
    /// 真实外部程序。
    External {
        /// `KHAEN_CAL_MEASURE_PROGRAM` 的显式程序；`None` = 发布件默认
        /// （同目录 `khaen` + 隐藏子命令 `measure-worker`）。
        program: Option<String>,
    },
}

/// 解析适配器选择（纯函数；测试不读进程环境）。
///
/// - 缺省/空/external：真实 worker；
/// - fake：测试用假工具（显式选择才会用；生产配置误写 fake 是显式意图）；
/// - `program` 为 `None`/空：发布件默认（`<同目录>/khaen measure-worker`）；显式值：覆盖
///   程序（**不加**子命令，保持旧用法）；
/// - 其他值：拒绝（fail-closed，不静默降级）。
pub fn parse_tool_selection(
    tool: Option<&str>,
    program: Option<&str>,
) -> Result<ToolSelection, MeasureError> {
    let program = program
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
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
            program.as_deref(),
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

    fn request() -> MeasureRequest {
        MeasureRequest {
            project: "p1".to_string(),
            measurement_dir: std::env::temp_dir().join("khaen-measure-worker"),
            channels: Some(vec![0, 2]),
            level_dbfs: Some(-30.0),
            sample_rate_hz: Some(48_000),
            audible: true,
            // T366：默认请求不传设备（保留 worker 自己的缺省，与旧行为一致）。
            playback_device: None,
            capture_device: None,
            // T372b：默认请求不带逐通道电平/带限，也不覆盖扫频形状（= T371 的 argv）。
            channel_levels: Vec::new(),
            channel_bands: Vec::new(),
            sweep_seconds: None,
            repeats: None,
        }
    }

    fn args_for(tool: &ExternalTool, request: &MeasureRequest) -> Vec<String> {
        tool.command(request)
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    fn args_of(tool: &ExternalTool) -> Vec<String> {
        args_for(tool, &request())
    }

    /// 参数里某个开关的值（开关不存在 -> None；断言时同时证明开关没被拼坏）。
    fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        let index = args.iter().position(|arg| arg == flag)?;
        args.get(index + 1).map(String::as_str)
    }

    /// 开关在 argv 里的位置（不存在 -> panic，附完整 argv 便于定位）。
    fn flag_index(args: &[String], flag: &str) -> usize {
        args.iter()
            .position(|arg| arg == flag)
            .unwrap_or_else(|| panic!("{flag} missing from {args:?}"))
    }

    #[test]
    fn tool_selection_is_strict_and_defaults_to_the_external_worker() {
        assert_eq!(
            parse_tool_selection(None, None).expect("default selection"),
            ToolSelection::External { program: None }
        );
        assert_eq!(
            parse_tool_selection(Some(""), Some("  ")).expect("empty defaults"),
            ToolSelection::External { program: None }
        );
        assert_eq!(
            parse_tool_selection(Some("EXTERNAL"), Some("/opt/khaen/bin/legacy-measure"))
                .expect("explicit external"),
            ToolSelection::External {
                program: Some("/opt/khaen/bin/legacy-measure".to_string())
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

    /// 发布件默认调用：`<同目录>/khaen measure-worker measure …`（D-041）。
    ///
    /// 断言的是 daemon 真正拼出来的 argv（不是常量）：子命令在最前面、原来的
    /// `measure --project/--output-dir/… --json` 形状一个都不许动。
    #[test]
    fn default_invocation_is_the_hidden_measure_worker_of_khaen() {
        let tool = ExternalTool::from_env(None, Some("off"));
        assert_eq!(tool.subcommand, Some(MEASURE_WORKER_SUBCOMMAND));
        let args = args_of(&tool);
        assert_eq!(
            args.first().map(String::as_str),
            Some(MEASURE_WORKER_SUBCOMMAND)
        );
        assert_eq!(args.get(1).map(String::as_str), Some("measure"));
        assert_eq!(args.get(2).map(String::as_str), Some("--project"));
        assert_eq!(args.get(3).map(String::as_str), Some("p1"));
        assert!(args.contains(&"--output-dir".to_string()));
        assert!(args.contains(&"--audible".to_string()));
        assert!(args.contains(&"--channels".to_string()));
        assert!(args.contains(&"--level-dbfs".to_string()));
        assert!(args.contains(&"--sample-rate-hz".to_string()));
        assert_eq!(args.last().map(String::as_str), Some("--json"));
        assert_eq!(
            tool.invocation(),
            format!("{} {MEASURE_WORKER_SUBCOMMAND}", tool.program)
        );
    }

    /// T366：Some/Some -> worker 的 argv 里同时有 `--playback-device` 与 `--capture-device`，
    /// 且**紧跟在 `--audible` 之后、`--channels` 之前**（与 daemon 的调用约定一致）。
    #[test]
    fn request_with_devices_passes_them_to_the_worker() {
        let tool = ExternalTool::from_env(None, Some("off"));
        let mut request = request();
        request.playback_device = Some("hw:CARD=UltraLitemk5,DEV=0".to_string());
        request.capture_device = Some("hw:CARD=U18dB,DEV=0".to_string());
        let args = args_for(&tool, &request);
        assert_eq!(
            flag_value(&args, "--playback-device"),
            Some("hw:CARD=UltraLitemk5,DEV=0"),
            "{args:?}"
        );
        assert_eq!(
            flag_value(&args, "--capture-device"),
            Some("hw:CARD=U18dB,DEV=0"),
            "{args:?}"
        );
        let audible = flag_index(&args, "--audible");
        let playback = flag_index(&args, "--playback-device");
        let capture = flag_index(&args, "--capture-device");
        let channels = flag_index(&args, "--channels");
        assert_eq!(playback, audible + 1, "{args:?}");
        assert_eq!(capture, playback + 2, "{args:?}");
        assert!(capture < channels, "{args:?}");
    }

    /// T366：None/None -> 参数里没有这两个开关，worker 的缺省与旧行为不变。
    #[test]
    fn request_without_devices_keeps_worker_defaults() {
        let tool = ExternalTool::from_env(None, Some("off"));
        let args = args_of(&tool);
        assert!(
            !args.iter().any(|arg| arg == "--playback-device"),
            "{args:?}"
        );
        assert!(
            !args.iter().any(|arg| arg == "--capture-device"),
            "{args:?}"
        );
        // 旧形状一个都不许动：子命令 + measure + --project p1 + … --json。
        assert_eq!(
            args.first().map(String::as_str),
            Some(MEASURE_WORKER_SUBCOMMAND)
        );
        assert_eq!(args.get(1).map(String::as_str), Some("measure"));
        assert_eq!(args.last().map(String::as_str), Some("--json"));
        assert!(args.contains(&"--audible".to_string()));
    }

    /// T366：只给采集设备（播放设备未知）-> 只有 `--capture-device`，不编播放设备。
    #[test]
    fn request_with_only_a_capture_device_passes_only_that_switch() {
        let tool = ExternalTool::from_env(None, Some("off"));
        let mut request = request();
        request.capture_device = Some("hw:CARD=U18dB,DEV=0".to_string());
        let args = args_for(&tool, &request);
        assert_eq!(
            flag_value(&args, "--capture-device"),
            Some("hw:CARD=U18dB,DEV=0"),
            "{args:?}"
        );
        assert!(
            !args.iter().any(|arg| arg == "--playback-device"),
            "{args:?}"
        );
        assert!(flag_index(&args, "--capture-device") < flag_index(&args, "--channels"));
    }

    /// T372b：闭环搜索的逐通道电平/带限 + 探针短扫频真的进了 argv（worker 的**真名**：
    /// `--channel-level-dbfs`/`--channel-band`/`--sweep-seconds`/`--repeats`）。
    #[test]
    fn probe_plan_passes_channel_levels_bands_and_the_short_sweep() {
        let tool = ExternalTool::from_env(None, Some("off"));
        let mut request = request();
        request.channel_levels = vec![(0, -40.0), (7, -52.375)];
        request.channel_bands = vec![(7, 20.0, 200.0)];
        request.sweep_seconds = Some(1.0);
        request.repeats = Some(1);
        let args = args_for(&tool, &request);
        // 同一个开关可重复出现：逐条断言拼接形状（worker 用 split_once(':') 解析）。
        let levels: Vec<&String> = args
            .iter()
            .enumerate()
            .filter(|(_, arg)| arg.as_str() == "--channel-level-dbfs")
            .filter_map(|(index, _)| args.get(index + 1))
            .collect();
        assert_eq!(levels, vec!["0:-40", "7:-52.375"], "{args:?}");
        assert_eq!(flag_value(&args, "--channel-band"), Some("7:20-200"));
        assert_eq!(flag_value(&args, "--sweep-seconds"), Some("1"));
        assert_eq!(flag_value(&args, "--repeats"), Some("1"));
        // 位置：逐通道电平在 `--level-dbfs` 之后、`--sample-rate-hz` 之前（与 daemon 的调用约定一致）。
        assert!(flag_index(&args, "--channel-level-dbfs") > flag_index(&args, "--level-dbfs"));
        assert!(flag_index(&args, "--repeats") < flag_index(&args, "--sample-rate-hz"));
    }

    /// T372b 的回归：没有逐通道计划时 argv 与 T371 **逐字一致**（一个新开关都不许出现）。
    #[test]
    fn request_without_a_level_plan_adds_no_new_switches() {
        let tool = ExternalTool::from_env(None, Some("off"));
        let args = args_of(&tool);
        for flag in [
            "--channel-level-dbfs",
            "--channel-band",
            "--sweep-seconds",
            "--repeats",
        ] {
            assert!(
                !args.iter().any(|arg| arg == flag),
                "{flag} must not appear for a request that carries no level plan: {args:?}"
            );
        }
    }

    /// 默认程序解析：同目录有 `khaen` 就用它的绝对路径，否则退回 PATH 里的 `khaen`。
    #[test]
    fn default_program_prefers_the_khaen_binary_next_to_the_daemon() {
        let dir = std::env::temp_dir().join(format!(
            "khaen-measure-worker-program-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let daemon = dir.join(format!("khaen-daemon{}", std::env::consts::EXE_SUFFIX));
        // 同目录没有 khaen -> 退回 PATH 里同名程序（交给 OS 解析）。
        assert_eq!(program_near_exe(Some(&daemon)), DEFAULT_PROGRAM);
        assert_eq!(program_near_exe(None), DEFAULT_PROGRAM);
        // 同目录有 khaen -> 用绝对路径（发布件布局：两个二进制并排）。
        let khaen = dir.join(format!("khaen{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&khaen, b"stub").expect("write stub khaen");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&khaen, std::fs::Permissions::from_mode(0o755))
                .expect("chmod stub khaen");
        }
        assert_eq!(program_near_exe(Some(&daemon)), khaen.display().to_string());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 显式 `KHAEN_CAL_MEASURE_PROGRAM`：用给的程序，**不加**隐藏子命令（旧用法兼容）。
    #[test]
    fn explicit_program_keeps_the_legacy_invocation() {
        let tool = ExternalTool::from_env(Some("/opt/khaen/bin/legacy-measure"), Some("off"));
        assert_eq!(tool.subcommand, None);
        assert_eq!(tool.program, "/opt/khaen/bin/legacy-measure");
        let args = args_of(&tool);
        assert_eq!(args.first().map(String::as_str), Some("measure"));
        assert!(!args.iter().any(|arg| arg == MEASURE_WORKER_SUBCOMMAND));
        assert_eq!(tool.invocation(), "/opt/khaen/bin/legacy-measure");
    }

    /// 程序不存在时的错误要点名发布件的真实形状（`<dir>/khaen measure-worker`），
    /// 而不是让用户去装已经不再分发的 `khaen-measure`。
    #[test]
    fn spawn_failure_names_the_published_worker_path() {
        let not_found = || std::io::Error::new(std::io::ErrorKind::NotFound, "boom");
        let tool = ExternalTool::from_env(None, Some("off"));
        let error = tool.cannot_execute(&not_found());
        assert_eq!(error.code, E_MEASURE_TOOL);
        assert!(
            error
                .message
                .contains("<khaen-bin-dir>/khaen measure-worker"),
            "{}",
            error.message
        );
        assert!(error.message.contains(PROGRAM_ENV), "{}", error.message);
        // 显式覆盖时调用标签是覆盖后的程序，但提示里仍然给出发布件形状。
        let explicit = ExternalTool::from_env(Some("vendor-measure"), Some("off"));
        let error = explicit.cannot_execute(&not_found());
        assert!(
            error.message.contains("\"vendor-measure\""),
            "{}",
            error.message
        );
        assert!(
            error
                .message
                .contains("<khaen-bin-dir>/khaen measure-worker"),
            "{}",
            error.message
        );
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
