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
//! # fake 后端的语义（E2E 专用；常数是假的，不是标定）
//!
//! `KHAEN_CAL_MEASURE_TOOL=fake` 只为一件事存在：**离线验证闭环收敛**（daemon 的编排 +
//! `level_search` 的判决），不提供任何声压真值。它按请求电平**线性**回话：
//!
//! - 录音峰值 `peak_dbfs = 请求的驱动电平 + FAKE_CHAIN_GAIN_DB`（常数见
//!   [`FAKE_CHAIN_GAIN_DB`]）；daemon 用 `spl_from_dbfs` 读回，于是 fake 测到的峰值声压
//!   恒等于"驱动电平 + 140 dB"，默认起点 −60 dBFS 正好落在默认目标 80 dB SPL 上——
//!   2026-12-14 那次"fake 每路恒 0 dBFS → 实测恒 112.2 dB SPL → 闭环 1 轮就
//!   `E_LEVEL_SEARCH_IMPOSSIBLE`"就是这么修掉的；
//! - **逐通道电平请求**（`--channel-level-dbfs`，闭环探针与显式 levels）时按通道加固定偏差
//!   （[`FAKE_CHANNEL_OFFSETS_DB`]）：闭环因此必须给不同通道不同的电平才能都进容差，
//!   "逐通道配平到各自电平"这条行为没有设备也能验；
//! - 请求电平高到峰值 > 0 dBFS 时 24-bit PCM 表示不了：fake 钳在满量程（像真链路过载），
//!   不假装还有动态余量；
//! - 回执**只声明请求真的给了的东西**：逐采集 `level_dbfs` 来自 `--channel-level-dbfs`，
//!   逐采集 `sweep` 来自 `--sweep-seconds`/`--repeats`/`--channel-band`；默认请求
//!   （没给任何电平/扫频形状）的回执形状与改动前逐键一致。
//!
//! **常数是假的**：真机同一个 −24 dBFS 在五只喇叭上是 57–108 dB SPL、且随电平压缩 6–8 dB
//! （实测见 `level_search` 模块文档），fake 的"单常数 + 线性"与真机没有任何可比性。
//! fake 报出 80 dB SPL 只证明闭环逻辑能收敛，**不证明房间有多响**；别把这里的数值写进
//! 标定产物或对外报告。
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
//! # 起 worker 前的设备独占守卫（T382）
//!
//! 2026-12-14 下午 N150 真机实测三次失败：job-0065 的 worker 已经在测通道 0（-60 dBFS）后
//! 退 4，同一时刻 daemon journal 有 `rt-host control socket ... Connection refused`，而
//! `/proc/asound/card0/pcm0p/sub0/status` 是 `state RUNNING, owner_pid = khaen-rt-host`——
//! **停 rt-host 与 worker 抢设备之间有竞态**：rt-host还没真正让出 PCM，worker 起来必然拿不到。
//! 另有 job-0059/0062 被**另一个会话**反复 `systemctl stop/start khaen-daemon` 打断成
//! `ABANDONED`。所以"测量要独占设备"必须在竞态下**要么成功、要么明确失败**：
//!
//! 1. 停 rt-host（[`RtHostLifecycle::suspend`]）之后、spawn worker **之前**先过守位
//!    （[`ExclusivityGuard`]）：确认 rt-host 已停（[`RtHostLifecycle::stopped`]：
//!    systemd `is-active` + 控制 socket 是否仍可达）且目标播放设备空闲（探测可注入；默认读
//!    `/proc/asound/card*/pcm*p/sub*/status` 的 `state`/`owner_pid`）；仍被占用就有界重试
//!    （[`DEVICE_GUARD_PROBES`] × [`DEVICE_GUARD_INTERVAL`] = 5 s），耗尽即
//!    [`E_MEASURE_DEVICE_BUSY`]，消息点名**设备名与持有者 pid**；
//! 2. 测完启回 rt-host 失败绝不报成功：测量本身成功 -> [`E_MEASURE_RT_HOST_RESTART`]；
//!    测量也失败 -> 保留原码并在 details 里写 `rt_host_restart_failed`；
//! 3. worker 失败/超时/取消一律 kill + wait 回收，诊断（`exit_code`、`worker_output` 尾部
//!    ≤ 4 KB、`worker_pid`、`worker_reaped`）进 [`MeasureError::details`]——绝不
//!    再出现只有 `exit status: 4` 的哑错误。
//!
//! # RT 线程边界
//!
//! 本模块只在 daemon 的**控制面/job 非实时线程**里执行：`Command::spawn`、文件读写、锁都
//! 在这里；rt-check 的 RT 路径（[scan] 模块）与本模块无关，不许在 RT 线程里引入文件 I/O
//! 或分配。WAV 生成（`FakeMeasure`）也只发生在非 RT 线程。

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

// fake 链路的假常数要用 daemon 自己的 dBFS→dB SPL 口径（spl_from_dbfs 的两项）反推峰值：
// 这样"默认起点 = 默认目标的收敛点"是算出来的，不是抄一个数。
use khaen_calibration::measure::{SPL_OFFSET_DB, UMIK_SENS_FACTOR_DB};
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

// ---------------------------------------------------------------------------
// T382：设备独占守卫 / worker 诊断的稳定形状
// ---------------------------------------------------------------------------

/// 稳定错误码：停掉 rt-host 之后目标播放设备仍被占用（另一个会话/服务还握着它）。
///
/// 消息点名设备名（如 `hw:CARD=UltraLitemk5,DEV=0`）与持有者 pid，并提示"另一个会话/服务
/// 正在使用设备"；此时 **worker 一次都没起**，没有第二份 PCM 被打开。
pub const E_MEASURE_DEVICE_BUSY: &str = "E_MEASURE_DEVICE_BUSY";
/// 稳定错误码：测量成功/失败之后 rt-host 没能启回来（数据面没人管，必须显式失败）。
pub const E_MEASURE_RT_HOST_RESTART: &str = "E_MEASURE_RT_HOST_RESTART";
/// 守卫默认探测次数（21 × 250 ms = 5 s；与任务书"≤5 s、每 250 ms 一次"同一口径）。
pub const DEVICE_GUARD_PROBES: u32 = 21;
/// 守卫默认探测间隔。
pub const DEVICE_GUARD_INTERVAL: Duration = Duration::from_millis(250);
/// worker 输出尾部字节上限（进 `details.worker_output`）。
pub const MAX_WORKER_OUTPUT_BYTES: usize = 4096;
/// worker 输出尾部每路保留的行数（stdout/stderr 各取最后 N 行）。
pub const WORKER_OUTPUT_TAIL_LINES: usize = 20;
/// 默认 /proc/asound 根（Linux；测试可注入 fixture 目录）。
pub const PROC_ASOUND_ROOT: &str = "/proc/asound";
/// 默认 rt-host 控制 socket 路径（与 deploy 的 `/run/khaen/rt-host.sock` 一致）。
pub const DEFAULT_RT_HOST_SOCKET: &str = "/run/khaen/rt-host.sock";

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
    /// 采集读取宽度（`--capture-channels`；None = worker 缺省 2）。
    pub capture_channels: Option<u16>,
    /// 单一输入端物理通道索引（`KHAEN_CAL_CAPTURE_CHANNEL`；None = worker 缺省 ch0）。
    pub capture_channel: Option<u16>,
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

/// 测量失败（稳定码 + 人读消息 + 机器可读细节）。
#[derive(Debug, Clone, PartialEq)]
pub struct MeasureError {
    /// 稳定错误码（`E_MEASURE_TOOL` / `E_MEASURE_DEVICE_BUSY` / `E_MEASURE_RT_HOST_RESTART`
    /// 或工具自己的稳定码）。
    pub code: String,
    /// 人读消息（**一句话人话**：设备名、持有者 pid、worker 退出码可以点出来，
    /// 但完整的 worker 输出尾部只进 `details.worker_output`，不往 message 里塞 JSON）。
    pub message: String,
    /// 机器可读细节（进 job `error.details` 与失败版 `report.json`）。
    ///
    /// 约定键（T382）：`exit_code` / `worker_output`(≤4 KB 尾部) / `worker_pid` /
    /// `worker_reaped` / `worker_started` / `timed_out` / `device` / `holder_pid` /
    /// `pcm_node` / `state` / `probes` / `waited_ms` / `rt_host_restart_failed`。
    /// 没有细节 = 空表（不编）。
    pub details: BTreeMap<String, Value>,
    /// true = 协作式取消（不是真实失败；job 应以 `cancelled` 终态收尾，不冒充失败）。
    pub cancelled: bool,
}

impl MeasureError {
    /// 构造（没有细节）。
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details: BTreeMap::new(),
            cancelled: false,
        }
    }

    /// 工具层失败（固定 `E_MEASURE_TOOL`）。
    pub fn tool(message: impl Into<String>) -> Self {
        Self::new(E_MEASURE_TOOL, message)
    }

    /// 协作式取消（worker 已被 kill + wait 回收；`details` 照常带 pid/reaped/output）。
    pub fn cancelled(message: impl Into<String>) -> Self {
        Self {
            code: "CANCELLED".to_string(),
            message: message.into(),
            details: BTreeMap::new(),
            cancelled: true,
        }
    }

    /// 加一条机器可读细节（链式）。
    pub fn with_detail(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.details.insert(key.into(), value.into());
        self
    }

    /// details 的 JSON 对象（空表 -> `None`：不把空对象/空字符串塞给调用方）。
    pub fn details_json(&self) -> Option<Value> {
        if self.details.is_empty() {
            return None;
        }
        Some(Value::Object(self.details.clone().into_iter().collect()))
    }
}

impl std::fmt::Display for MeasureError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for MeasureError {}

/// rt-host 停掉之后的状态（[`RtHostLifecycle::stopped`] 的结果，T382）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RtHostStopped {
    /// 已停：进程不在、控制 socket 也不再可达。
    Stopped {
        /// 判据（systemctl 的输出 / socket 探测；进守卫回执，供排障）。
        evidence: String,
    },
    /// 仍在运行：systemd 说 active，或控制 socket 还能连上（= 设备可能还被它握着）。
    Running {
        /// 判据。
        evidence: String,
    },
    /// 判断不了（没有 systemctl、平台不支持、探测失败）：**不因探测不到而阻塞测量**，
    /// 原因进守卫回执；设备占用探测仍是第二道判据。
    Unknown {
        /// 为什么判断不了。
        reason: String,
    },
}

impl RtHostStopped {
    /// 机器名（回执/details 用）。
    pub fn as_str(&self) -> &'static str {
        match self {
            RtHostStopped::Stopped { .. } => "stopped",
            RtHostStopped::Running { .. } => "running",
            RtHostStopped::Unknown { .. } => "unknown",
        }
    }
}

/// 真实的 rt-host 停/启抽象（D-038：工具执行期间设备必须归工具独占）。
///
/// 生产实现走 systemd；测试只在构造层面覆盖选择逻辑，**不执行**（不碰设备、不动服务）。
pub trait RtHostLifecycle: Send + Sync {
    /// 停掉 rt-host，释放 ALSA 设备。
    fn suspend(&self) -> Result<(), MeasureError>;
    /// 启回 rt-host（它会重新编排并继续播放；plan_watch 约 1 s 内重推方案）。
    fn resume(&self) -> Result<(), MeasureError>;
    /// 停掉之后 rt-host 是否真的已经让出设备/退出（T382 守卫的第一道判据）。
    ///
    /// 默认实现 = [`RtHostStopped::Unknown`]（不因"这个实现不报存活"而阻塞测量）；
    /// 真实实现见 [`SystemdRtHostLifecycle`]。
    fn stopped(&self) -> Result<RtHostStopped, MeasureError> {
        Ok(RtHostStopped::Unknown {
            reason: "this rt-host lifecycle implementation does not report liveness".to_string(),
        })
    }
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

/// rt-host 存活探测（可注入：生产走 systemd + 控制 socket；测试用假实现）。
pub trait RtHostLiveness: Send + Sync {
    /// `Ok(true)` = 仍在运行；`Ok(false)` = 已停；`Err(reason)` = 判断不了（原因进守卫回执）。
    fn running(&self) -> Result<bool, String>;
}

/// 生产存活探测：`systemctl is-active --quiet <unit>` + 控制 socket 是否仍可连接。
///
/// 为什么要看 socket：真机实测（2026-12-14）systemd 的 stop 已经返回、socket 也 Connection
/// refused，但 rt-host 进程仍持有 `card0`——所以"控制面不可达"与"设备已释放"是两件事，
/// 守卫两道判据都要过（进程/控制面看这里，PCM 占用看设备探测）。
#[derive(Debug, Clone)]
pub struct SystemdLiveness {
    unit: String,
    socket: Option<PathBuf>,
}

impl SystemdLiveness {
    /// 指定单元名（默认控制 socket = [`DEFAULT_RT_HOST_SOCKET`]）。
    pub fn new(unit: impl Into<String>) -> Self {
        Self {
            unit: unit.into(),
            socket: Some(PathBuf::from(DEFAULT_RT_HOST_SOCKET)),
        }
    }

    /// 覆盖控制 socket 路径（`None` = 不探测 socket）。
    pub fn with_socket(mut self, socket: Option<PathBuf>) -> Self {
        self.socket = socket;
        self
    }
}

impl RtHostLiveness for SystemdLiveness {
    fn running(&self) -> Result<bool, String> {
        let output = Command::new("systemctl")
            .arg("is-active")
            .arg("--quiet")
            .arg(&self.unit)
            .output();
        match output {
            Ok(output) if output.status.success() => Ok(true),
            // systemd 说它没在跑：再看控制 socket（防"systemd 说停了、进程还在"的真机情况）。
            Ok(_) => Ok(self
                .socket
                .as_deref()
                .map(control_socket_reachable)
                .unwrap_or(false)),
            Err(error) => match self.socket.as_deref() {
                Some(path) if control_socket_reachable(path) => Ok(true),
                Some(path) => Err(format!(
                    "systemctl is-active {} cannot be executed ({error}) and the control socket {} is not reachable",
                    self.unit,
                    path.display()
                )),
                None => Err(format!(
                    "systemctl is-active {} cannot be executed: {error}",
                    self.unit
                )),
            },
        }
    }
}

/// 控制 socket 是否还能连上（能连 = 进程还在，哪怕 systemd 说它停了）。
#[cfg(unix)]
fn control_socket_reachable(path: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(path).is_ok()
}

/// 非 unix 平台没有 unix domain socket 探测（真实部署在 Linux）：恒不可达。
#[cfg(not(unix))]
fn control_socket_reachable(_path: &Path) -> bool {
    false
}

/// systemd 停/启 `khaen-rt-host`（真实生产路径）。
#[derive(Clone)]
pub struct SystemdRtHostLifecycle {
    unit: String,
    liveness: Arc<dyn RtHostLiveness>,
}

impl std::fmt::Debug for SystemdRtHostLifecycle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SystemdRtHostLifecycle")
            .field("unit", &self.unit)
            .finish_non_exhaustive()
    }
}

impl SystemdRtHostLifecycle {
    /// 指定单元名（默认 `DEFAULT_RT_HOST_UNIT`）。
    pub fn new(unit: impl Into<String>) -> Self {
        let unit = unit.into();
        Self {
            liveness: Arc::new(SystemdLiveness::new(unit.clone())),
            unit,
        }
    }

    /// 注入存活探测（测试/嵌入式；生产用 systemd + 控制 socket）。
    pub fn with_liveness(mut self, liveness: Arc<dyn RtHostLiveness>) -> Self {
        self.liveness = liveness;
        self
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

    fn stopped(&self) -> Result<RtHostStopped, MeasureError> {
        match self.liveness.running() {
            Ok(true) => Ok(RtHostStopped::Running {
                evidence: format!(
                    "{} is still active (systemctl is-active says active, or the control socket still answers)",
                    self.unit
                ),
            }),
            Ok(false) => Ok(RtHostStopped::Stopped {
                evidence: format!(
                    "{} is inactive and its control socket is gone",
                    self.unit
                ),
            }),
            Err(reason) => Ok(RtHostStopped::Unknown { reason }),
        }
    }
}

// ---------------------------------------------------------------------------
// T382：起 worker 前的设备独占守卫（停 rt-host 之后、spawn worker 之前）
// ---------------------------------------------------------------------------

/// 一次设备占用探测的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceOccupancy {
    /// 空闲：目标 PCM 没有别的进程打开。
    Free,
    /// 仍被占用：点名 PCM 节点、状态与持有者 pid。
    Busy {
        /// `/proc/asound` 下的节点（例如 `card0/pcm0p/sub0`）。
        node: String,
        /// `status` 里的 `state:`（真机实测 rt-host 持有时是 `RUNNING`）。
        state: String,
        /// `status` 里的 `owner_pid`（拿不到就是 None，不编）。
        owner_pid: Option<u32>,
    },
    /// 判断不了（不是 `hw:` 名字、没有 /proc/asound、平台不支持）：不因探测不到而阻塞测量。
    Unknown {
        /// 为什么判断不了。
        reason: String,
    },
}

/// 设备占用探测（**可注入**：生产读 `/proc/asound`，测试用假实现/别的根目录）。
pub trait DeviceOccupancyProbe: Send + Sync {
    /// 探测一次 `device`（ALSA 名，如 `hw:CARD=UltraLitemk5,DEV=0`；None = 请求没点名设备）。
    fn occupancy(&self, device: Option<&str>) -> DeviceOccupancy;
}

/// 默认探测：读 `/proc/asound`（Linux；别处读不到 = `Unknown`，不阻塞）。
///
/// 只读两个东西：`cards`（`hw:CARD=<id>,DEV=<n>` 的卡名 -> card 序号）与
/// `card<N>/pcm<M>p/sub<K>/status` 的 `state`/`owner_pid`。`state != CLOSED` 就算占用
/// （真机实测：rt-host 持有 card0 时是 `state: RUNNING, owner_pid: khaen-rt-host`）。
pub struct ProcAsoundProbe {
    root: PathBuf,
}

impl ProcAsoundProbe {
    /// 默认根 `/proc/asound`。
    pub fn new() -> Self {
        Self {
            root: PathBuf::from(PROC_ASOUND_ROOT),
        }
    }

    /// 指向别的根（测试 fixture：解析逻辑与生产完全同一条）。
    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

impl Default for ProcAsoundProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl DeviceOccupancyProbe for ProcAsoundProbe {
    fn occupancy(&self, device: Option<&str>) -> DeviceOccupancy {
        let Some(device) = device.map(str::trim).filter(|value| !value.is_empty()) else {
            return DeviceOccupancy::Unknown {
                reason: "the request names no playback device (the worker would use its own default), so /proc/asound cannot tell which PCM node it needs".to_string(),
            };
        };
        let Some((card, _index)) = parse_hw_device_name(device) else {
            return DeviceOccupancy::Unknown {
                reason: format!(
                    "{device:?} is not a hw:/plughw: device name, so it cannot be mapped to one /proc/asound PCM node"
                ),
            };
        };
        let cards_path = self.root.join("cards");
        let cards = match std::fs::read_to_string(&cards_path) {
            Ok(cards) => cards,
            Err(error) => {
                return DeviceOccupancy::Unknown {
                    reason: format!(
                        "cannot read {} ({error}), so the device is not proven free",
                        cards_path.display()
                    ),
                }
            }
        };
        let Some(card_index) = parse_asound_card_index(&cards, &card) else {
            return DeviceOccupancy::Unknown {
                reason: format!(
                    "{} has no card named {card:?}, so the device is not proven free",
                    cards_path.display()
                ),
            };
        };
        let card_dir = self.root.join(format!("card{card_index}"));
        let card_name = format!("card{card_index}");
        let Ok(entries) = std::fs::read_dir(&card_dir) else {
            return DeviceOccupancy::Unknown {
                reason: format!(
                    "cannot list {} , so the device is not proven free",
                    card_dir.display()
                ),
            };
        };
        let mut pcm_dirs: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(is_playback_pcm_dir_name)
            })
            .collect();
        pcm_dirs.sort();
        for pcm_dir in pcm_dirs {
            let pcm_name = pcm_dir
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("pcm?")
                .to_string();
            let Ok(sub_entries) = std::fs::read_dir(&pcm_dir) else {
                continue;
            };
            let mut sub_dirs: Vec<PathBuf> = sub_entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with("sub"))
                })
                .collect();
            sub_dirs.sort();
            for sub_dir in sub_dirs {
                let status_path = sub_dir.join("status");
                let Ok(status) = std::fs::read_to_string(&status_path) else {
                    continue;
                };
                let (state, owner_pid) = parse_asound_status(&status);
                let Some(state) = state else {
                    continue;
                };
                if status_is_busy(&state) {
                    let sub_name = sub_dir
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("sub?");
                    return DeviceOccupancy::Busy {
                        node: format!("{card_name}/{pcm_name}/{sub_name}"),
                        state,
                        owner_pid,
                    };
                }
            }
        }
        DeviceOccupancy::Free
    }
}

/// 回退探测（测试/嵌入式）：恒"判断不了"，即"不因为设备探测而阻塞"的旧行为。
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopDeviceProbe;

impl DeviceOccupancyProbe for NoopDeviceProbe {
    fn occupancy(&self, _device: Option<&str>) -> DeviceOccupancy {
        DeviceOccupancy::Unknown {
            reason: "device occupancy probing is not configured (noop probe)".to_string(),
        }
    }
}

/// `pcm<M>p` = 播放 PCM 节点（任务书要求只读 `pcm*p`；采集节点 `pcm<M>c` 不动）。
fn is_playback_pcm_dir_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("pcm") else {
        return false;
    };
    let digits = rest.trim_end_matches('p');
    !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) && rest.ends_with('p')
}

/// 解析 ALSA hw 设备名：`hw:CARD=UltraLitemk5,DEV=0` / `plughw:CARD=X,DEV=1` / `hw:0,0`。
///
/// 返回 `(card, dev)`：`card` 要么是 `CARD=` 的 id，要么是数字形式的卡序号（"0"）；
/// `dev` 是 `DEV=`（数字形式取第二个数）。不是 hw/plughw 名字 -> None（= 判断不了）。
fn parse_hw_device_name(device: &str) -> Option<(String, Option<u32>)> {
    let rest = device
        .strip_prefix("plughw:")
        .or_else(|| device.strip_prefix("hw:"))?;
    let mut card = None;
    let mut index = None;
    let mut dev = None;
    for part in rest.split(',') {
        let part = part.trim();
        if let Some(value) = part.strip_prefix("CARD=") {
            let value = value.trim();
            if !value.is_empty() {
                card = Some(value.to_string());
            }
        } else if let Some(value) = part.strip_prefix("DEV=") {
            dev = value.trim().parse::<u32>().ok();
        } else if let Ok(value) = part.parse::<u32>() {
            if index.is_none() {
                index = Some(value);
            } else if dev.is_none() {
                dev = Some(value);
            }
        }
    }
    let card = card.or_else(|| index.map(|index| index.to_string()))?;
    Some((card, dev))
}

/// 从 `/proc/asound/cards` 找卡序号（按方括号里的 id 或数字序号匹配，大小写不敏感）。
fn parse_asound_card_index(cards: &str, card: &str) -> Option<u32> {
    let wanted = card.trim();
    let numeric = wanted.parse::<u32>().ok();
    for line in cards.lines() {
        let trimmed = line.trim();
        let Some(open) = trimmed.find('[') else {
            continue;
        };
        let Some(close) = trimmed.find(']') else {
            continue;
        };
        if close < open {
            continue;
        }
        let Ok(index) = trimmed[..open].trim().parse::<u32>() else {
            continue;
        };
        let id = trimmed[open + 1..close].trim();
        if id.eq_ignore_ascii_case(wanted) || numeric == Some(index) {
            return Some(index);
        }
    }
    None
}

/// 解析 PCM status 的 `state:` 与 `owner_pid`（形如 `owner_pid   : 4711`）。
fn parse_asound_status(status: &str) -> (Option<String>, Option<u32>) {
    let mut state = None;
    let mut owner_pid = None;
    for line in status.lines() {
        if let Some(value) = line.strip_prefix("state:") {
            let value = value.trim();
            if !value.is_empty() {
                state = Some(value.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("owner_pid") {
            owner_pid = rest
                .split_once(':')
                .and_then(|(_, value)| value.trim().parse::<u32>().ok());
        }
    }
    (state, owner_pid)
}

/// `state != CLOSED` 就是有人在用（真机实测 rt-host 持有时是 `RUNNING`）。
fn status_is_busy(state: &str) -> bool {
    !state.trim().eq_ignore_ascii_case("CLOSED")
}

/// 守卫策略：最多探测几次、每次间隔多久（默认 21 × 250 ms = 5 s）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuardPolicy {
    /// 最多探测次数（含第一次；0 会被当成 1）。
    pub probes: u32,
    /// 两次探测之间的等待。
    pub interval: Duration,
}

impl Default for GuardPolicy {
    fn default() -> Self {
        Self {
            probes: DEVICE_GUARD_PROBES,
            interval: DEVICE_GUARD_INTERVAL,
        }
    }
}

/// 守卫回执（成功时记在工具上；失败时同样的证据进 [`MeasureError::details`]）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExclusivityReceipt {
    /// 探测的目标设备（None = 请求没点名设备，跳过设备探测）。
    pub device: Option<String>,
    /// 实际探测次数。
    pub probes: u32,
    /// 守卫总共花了多久（毫秒）。
    pub waited_ms: u64,
    /// rt-host 的状态：`stopped` / `running` / `unknown`。
    pub rt_host: &'static str,
    /// 设备占用结论：`free` / `busy` / `unknown`。
    pub occupancy: &'static str,
    /// 人读判据（"判断不了"的原因也在这里，便于排障）。
    pub note: String,
}

impl ExclusivityReceipt {
    /// JSON 形状（进 diagnostics / 失败报告；键名稳定）。
    pub fn to_json(&self) -> Value {
        json!({
            "device": self.device,
            "probes": self.probes,
            "waited_ms": self.waited_ms,
            "rt_host": self.rt_host,
            "occupancy": self.occupancy,
            "note": self.note,
        })
    }
}

/// 起 worker 前的独占守卫：停 rt-host 之后确认 (a) rt-host 已停、(b) 目标 PCM 空闲。
///
/// 两道判据都过才 spawn worker；仍被占用就按 [`GuardPolicy`] 有界重试，耗尽即
/// [`E_MEASURE_DEVICE_BUSY`]（消息点名设备与持有者 pid）。此时 **worker 一次都没起**，
/// 不会出现"两个进程抢一块 PCM"。
pub struct ExclusivityGuard {
    device: Arc<dyn DeviceOccupancyProbe>,
    policy: GuardPolicy,
}

impl ExclusivityGuard {
    /// 指定探测实现与策略。
    pub fn new(device: Arc<dyn DeviceOccupancyProbe>, policy: GuardPolicy) -> Self {
        Self { device, policy }
    }

    /// 生产默认：读 `/proc/asound` + 默认策略（21 × 250 ms）。
    pub fn system() -> Self {
        Self::new(Arc::new(ProcAsoundProbe::new()), GuardPolicy::default())
    }

    /// 不探测设备（测试/嵌入式：等价于旧行为，只等 rt-host 停）。
    pub fn noop() -> Self {
        Self::new(Arc::new(NoopDeviceProbe), GuardPolicy::default())
    }

    /// 当前策略。
    pub fn policy(&self) -> GuardPolicy {
        self.policy
    }

    /// 等设备空出来：`rt_host_stopped` 每次探测都会调用（返回 [`RtHostStopped`]）。
    pub fn wait<F>(
        &self,
        device: Option<&str>,
        mut rt_host_stopped: F,
    ) -> Result<ExclusivityReceipt, MeasureError>
    where
        F: FnMut() -> RtHostStopped,
    {
        let started = Instant::now();
        let max_probes = self.policy.probes.max(1);
        let mut probes = 0u32;
        let mut last_rt_host;
        let mut last_occupancy;
        loop {
            probes = probes.saturating_add(1);
            last_rt_host = rt_host_stopped();
            last_occupancy = self.device.occupancy(device);
            let rt_host_running = matches!(last_rt_host, RtHostStopped::Running { .. });
            let device_busy = matches!(last_occupancy, DeviceOccupancy::Busy { .. });
            if !rt_host_running && !device_busy {
                return Ok(ExclusivityReceipt {
                    device: device.map(str::to_string),
                    probes,
                    waited_ms: started.elapsed().as_millis() as u64,
                    rt_host: last_rt_host.as_str(),
                    occupancy: occupancy_word(&last_occupancy),
                    note: format!(
                        "rt-host: {}; device: {}",
                        rt_host_note(&last_rt_host),
                        occupancy_note(&last_occupancy)
                    ),
                });
            }
            if probes >= max_probes {
                break;
            }
            std::thread::sleep(self.policy.interval);
        }
        let waited_ms = started.elapsed().as_millis() as u64;
        let (reason, evidence) = match (&last_rt_host, &last_occupancy) {
            (RtHostStopped::Running { evidence }, _) => (
                "rt_host_running",
                format!("rt-host did not stop: {evidence}"),
            ),
            (
                _,
                DeviceOccupancy::Busy {
                    node,
                    state,
                    owner_pid,
                },
            ) => (
                "device_held",
                match owner_pid {
                    Some(pid) => format!("{node} reports state={state}, owner_pid={pid}"),
                    None => format!("{node} reports state={state}, owner pid unknown"),
                },
            ),
            _ => (
                "device_held",
                "the device could not be proven free".to_string(),
            ),
        };
        let mut error = MeasureError::new(
            E_MEASURE_DEVICE_BUSY,
            format!(
                "the measurement device {} is still in use after {:.1} s ({} probe(s) every {:?}): {evidence}. Another session or service (typically khaen-rt-host, or a second daemon session restarting it) is still holding the device; stop it and retry - the measurement worker was NOT started, so no PCM was opened twice and no sweep was played",
                device.unwrap_or("<the worker default device>"),
                waited_ms as f64 / 1000.0,
                probes,
                self.policy.interval
            ),
        );
        error
            .details
            .insert("reason".to_string(), Value::from(reason));
        error.details.insert(
            "device".to_string(),
            device.map(Value::from).unwrap_or(Value::Null),
        );
        error
            .details
            .insert("probes".to_string(), Value::from(probes));
        error
            .details
            .insert("waited_ms".to_string(), Value::from(waited_ms));
        error
            .details
            .insert("rt_host".to_string(), Value::from(last_rt_host.as_str()));
        error.details.insert(
            "rt_host_evidence".to_string(),
            Value::from(rt_host_note(&last_rt_host)),
        );
        if let DeviceOccupancy::Busy {
            node,
            state,
            owner_pid,
        } = &last_occupancy
        {
            error
                .details
                .insert("pcm_node".to_string(), Value::from(node.clone()));
            error
                .details
                .insert("state".to_string(), Value::from(state.clone()));
            error.details.insert(
                "holder_pid".to_string(),
                owner_pid.map(Value::from).unwrap_or(Value::Null),
            );
        }
        Err(error)
    }
}

/// 占用结论的机器名。
fn occupancy_word(occupancy: &DeviceOccupancy) -> &'static str {
    match occupancy {
        DeviceOccupancy::Free => "free",
        DeviceOccupancy::Busy { .. } => "busy",
        DeviceOccupancy::Unknown { .. } => "unknown",
    }
}

/// 人读的 rt-host 判据。
fn rt_host_note(stopped: &RtHostStopped) -> String {
    match stopped {
        RtHostStopped::Stopped { evidence } => format!("stopped ({evidence})"),
        RtHostStopped::Running { evidence } => format!("still running ({evidence})"),
        RtHostStopped::Unknown { reason } => format!("liveness unknown ({reason})"),
    }
}

/// 人读的设备占用判据。
fn occupancy_note(occupancy: &DeviceOccupancy) -> String {
    match occupancy {
        DeviceOccupancy::Free => "free".to_string(),
        DeviceOccupancy::Busy {
            node,
            state,
            owner_pid,
        } => match owner_pid {
            Some(pid) => format!("{node} state={state} owner_pid={pid}"),
            None => format!("{node} state={state} owner pid unknown"),
        },
        DeviceOccupancy::Unknown { reason } => format!("unknown ({reason})"),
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

    /// 可取消版本（T382）：默认 = 忽略取消、直接 [`MeasureTool::measure`]。
    ///
    /// 真实 worker 的实现在轮询循环里检查 `cancelled`，取消时 **kill + wait 回收**子进程
    /// （不能让一个进程继续占着设备），并返回 [`MeasureError::cancelled`] 让 job 以
    /// `cancelled` 终态收尾（不冒充失败）。
    fn measure_cancellable(
        &self,
        request: &MeasureRequest,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), MeasureError> {
        let _ = cancelled;
        self.measure(request)
    }
}

// ---------------------------------------------------------------------------
// fake 后端的假链路（E2E 专用；常数是假的，不是标定）
// ---------------------------------------------------------------------------

/// fake 链路的增益（dB）：**录音峰值 = 请求的驱动电平 + 这个值**。
///
/// 这是**假的**，只用于 `KHAEN_CAL_MEASURE_TOOL=fake` 的 E2E：真机链路的隐含增益既不是常数、
/// 也不是同一个数（2026-12-14 实测同一 −24 dBFS 在五只喇叭上是 57–108 dB SPL，见
/// `level_search` 模块文档）。所以它**不是标定值**，不许写进产物、也不许拿它反推声压。
///
/// 取值 = 140.0 − (`SPL_OFFSET_DB` 112.2 + `UMIK_SENS_FACTOR_DB` −0.011) = 27.811 dB：
/// daemon 用 `spl_from_dbfs` 读回，于是 fake 的峰值声压 = 驱动电平 + 140 dB，默认起点
/// −60 dBFS（`DEFAULT_MIN_LEVEL_DBFS`）正好是默认目标 80 dB SPL（`DEFAULT_TARGET_SPL_DB`）
/// 的收敛点——闭环不会再把"够得着"的目标判成不可能。140 这个数没有任何物理意义：
/// 改它唯一的后果是"目标落在哪个驱动电平上"。
pub const FAKE_CHAIN_GAIN_DB: f64 = 140.0 - SPL_OFFSET_DB - UMIK_SENS_FACTOR_DB;

/// 请求没给任何电平（worker 用自己的缺省）时，fake 模拟的驱动电平（dBFS）。
///
/// 默认路径（`inputs.level_dbfs` 也不给）就是这种请求；回执**不**声明 `level_dbfs`
/// （不编请求没给的数值，读侧按 T371 回落到请求/分析缺省）。
pub const FAKE_DEFAULT_LEVEL_DBFS: f64 = -30.0;

/// fake 各通道的固定偏差（dB；`(channel, offset)`，表里没有的通道按 0.0）。
///
/// 只在**逐通道电平请求**（闭环探针 / 显式 levels）下生效：该路的实测声压 =
/// 请求电平 + 140 + offset，闭环因此要给不同通道不同的电平才能都进容差——这正是真机上
/// 要验的逐通道配平。全部取 ≤ 0.0：默认起点 −60 dBFS 已经是允许的**最低**电平，正偏差会把
/// 80 dB 目标推到下限以下，闭环会如实判 `E_LEVEL_SEARCH_IMPOSSIBLE`；假后端不替真机
/// 掩盖这条边界（要正偏差就得同时把起始电平抬高，那是调度侧的决定）。
pub const FAKE_CHANNEL_OFFSETS_DB: [(u32, f64); 3] = [(0, 0.0), (1, -1.5), (2, -3.0)];

/// 测试用假测量工具：不碰设备、不出声；按请求电平生成确定性 WAV + 回执。
///
/// WAV 是 24-bit PCM（与 rt-host 采集同格式族），首帧 = 请求电平换算出的峰值、之后指数衰减，
/// 长度固定；回执逐字段与文件真实字节一致（除非显式打开 `corrupt_receipt_sha256` 做负向测试）。
///
/// 它按请求电平**线性**响应（见模块文档"fake 后端的语义"），只用于离线验证闭环收敛；
/// 常数是假的，不是标定。
pub struct FakeMeasure {
    state: Mutex<FakeState>,
}

struct FakeState {
    calls: Vec<MeasureRequest>,
    sample_rate_hz: u32,
    capture_channels: u16,
    frames: u64,
    corrupt_receipt_sha256: bool,
    /// 假链路增益（dB；默认 [`FAKE_CHAIN_GAIN_DB`]，测试可用 `with_chain_gain_db` 覆盖）。
    chain_gain_db: f64,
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
                chain_gain_db: FAKE_CHAIN_GAIN_DB,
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

    /// 覆盖假链路增益（**只给测试**：用来演"目标不可达"仍然 fail-closed）。
    ///
    /// 默认就是 [`FAKE_CHAIN_GAIN_DB`]（默认目标 80 dB SPL 在默认起点 −60 dBFS 上有解）；
    /// 调小它就能让 fake 假装一条"怎么推都到不了目标"的链路，断言闭环仍然如实判失败，
    /// 而不是把最后一轮电平当收敛。
    pub fn with_chain_gain_db(self: Arc<Self>, chain_gain_db: f64) -> Arc<Self> {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.chain_gain_db = chain_gain_db;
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
        let (sample_rate_hz, capture_channels, frames, corrupt, chain_gain_db) = {
            let mut state = self.lock();
            state.calls.push(request.clone());
            (
                state.sample_rate_hz,
                state.capture_channels,
                state.frames,
                state.corrupt_receipt_sha256,
                state.chain_gain_db,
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
        // 仅一次性浏览器验收栈启用：仍由 FakeMeasure 生成文件，但输出现实扫频形状，
        // 让真实分析/质量/求解器走完整路径（不是跳过校验）。默认路径逐字节不变。
        let synthetic_sweep = std::env::var("KHAEN_CAL_MEASURE_SYNTHETIC_SWEEP")
            .ok()
            .as_deref()
            == Some("1");
        let mut captures = Vec::with_capacity(channels.len());
        for channel in channels {
            // 这一路**请求的**驱动电平：只有 `--channel-level-dbfs` 是逐通道声明；
            // 全局 `--level-dbfs` 与“什么都没给”也参与模拟，但不写进回执（见模块文档）。
            let declared_level_dbfs = request
                .channel_levels
                .iter()
                .find(|(planned, _)| *planned == channel)
                .map(|(_, level_dbfs)| *level_dbfs);
            let simulated_level_dbfs = declared_level_dbfs
                .or(request.level_dbfs)
                .unwrap_or(FAKE_DEFAULT_LEVEL_DBFS);
            // 通道偏差只在逐通道计划里生效：只给一个全局电平时所有通道一视同仁
            // （老回归里“两路 WAV 逐字节相同”因此仍然成立）。
            let channel_offset_db = declared_level_dbfs
                .map(|_| fake_channel_offset_db(channel))
                .unwrap_or(0.0);
            let peak_dbfs = simulated_level_dbfs + channel_offset_db + chain_gain_db;
            let (pcm, effective_frames, effective_rate) = if synthetic_sweep {
                synthetic_sweep_pcm24(capture_channels, peak_dbfs)?
            } else {
                (
                    impulse_pcm24_at_peak(capture_channels, frames, peak_dbfs),
                    frames,
                    sample_rate_hz,
                )
            };
            let bytes = khaen_calibration::stage_backend::encode_wav_pcm24_interleaved(
                &pcm,
                capture_channels,
                effective_rate,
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
            let mut capture = json!({
                "channel": channel,
                "path": path.display().to_string(),
                "sha256": sha256,
                "bytes": bytes.len(),
                "sample_rate_hz": effective_rate,
                "channels": capture_channels,
                "frames": effective_frames,
                "recorded_unix": unix_now(),
            });
            // T371 的逐采集声明：只写请求真的给了的值（worker 的缺省不在 fake 这边编）。
            if let Some(level_dbfs) = declared_level_dbfs {
                capture["level_dbfs"] = json!(level_dbfs);
            }
            if let Some(sweep) = fake_sweep_declaration(request, channel) {
                capture["sweep"] = sweep;
            }
            if synthetic_sweep {
                capture["sweep"] = synthetic_sweep_declaration();
            }
            captures.push(capture);
        }
        let mut receipt = json!({
            "schema": TOOL_RECEIPT_SCHEMA,
            "tool": self.name(),
            "tool_version": env!("CARGO_PKG_VERSION"),
            "recorded_unix": unix_now(),
            "audible": request.audible,
            "project": request.project,
            "sample_rate_hz": if synthetic_sweep { 96_000 } else { sample_rate_hz },
            "captures": captures,
        });
        if synthetic_sweep {
            receipt["sweep"] = synthetic_sweep_declaration();
        }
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
    /// T382：停 rt-host 之后、spawn worker 之前的独占守卫（设备真的空出来才起 worker）。
    guard: ExclusivityGuard,
    /// 上一次守卫回执（诊断/测试；REST 读的是 job 的 `error.details`）。
    last_guard: Mutex<Option<ExclusivityReceipt>>,
    /// 测试接缝：注入 runner 而不真的 spawn 子进程（生产恒 None）。
    runner: Option<Arc<WorkerRunner>>,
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
            guard: ExclusivityGuard::system(),
            last_guard: Mutex::new(None),
            runner: None,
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

    /// 注入设备占用探测 + 守卫策略（测试/嵌入式；生产读 `/proc/asound`）。
    pub fn with_device_guard(
        mut self,
        probe: Arc<dyn DeviceOccupancyProbe>,
        policy: GuardPolicy,
    ) -> Self {
        self.guard = ExclusivityGuard::new(probe, policy);
        self
    }

    /// 关掉设备探测（测试/嵌入式：只等 rt-host 停，等价于旧行为）。
    pub fn with_noop_device_guard(mut self) -> Self {
        self.guard = ExclusivityGuard::noop();
        self
    }

    /// 测试接缝：注入 runner 而不 spawn 子进程（生产恒 `None`）。
    pub fn with_runner(mut self, runner: Arc<WorkerRunner>) -> Self {
        self.runner = Some(runner);
        self
    }

    /// 上一次守卫回执（None = 还没跑过）。
    pub fn last_guard(&self) -> Option<ExclusivityReceipt> {
        self.last_guard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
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
        .with_detail("worker_started", false)
        .with_detail("spawn_error", error.to_string())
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
        if let Some(width) = request.capture_channels {
            command.arg("--capture-channels").arg(width.to_string());
        }
        if let Some(channel) = request.capture_channel {
            command.env("KHAEN_CAL_CAPTURE_CHANNEL", channel.to_string());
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

    /// 停 rt-host 之后、spawn 之前的守卫 + 一次可取消的 worker 执行。
    fn guarded_measure(
        &self,
        request: &MeasureRequest,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), MeasureError> {
        let lifecycle = Arc::clone(&self.rt_host);
        let receipt = self.guard.wait(request.playback_device.as_deref(), || {
            lifecycle
                .stopped()
                .unwrap_or_else(|error| RtHostStopped::Unknown {
                    reason: error.message,
                })
        })?;
        *self
            .last_guard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(receipt);
        self.run_worker(request, cancelled).map(|_| ())
    }

    /// 跑一次 worker（生产 = spawn 子进程；测试可注入 runner）。
    ///
    /// 两条路都必须过同一道"结果判定"（[`worker_outcome`]）：注入的 runner 也可能
    /// 交回失败报告，绝不能因为"跑完了"就当成功。
    fn run_worker(
        &self,
        request: &MeasureRequest,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<WorkerReport, MeasureError> {
        match &self.runner {
            Some(runner) => {
                let report = runner(request, cancelled)?;
                worker_outcome(&self.invocation(), report, self.timeout)
            }
            None => self.spawn_worker(request, cancelled),
        }
    }

    /// 真实 spawn：读干净 stdout/stderr（只留尾部）、poll 退出/取消/超时，失败带完整诊断。
    fn spawn_worker(
        &self,
        request: &MeasureRequest,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<WorkerReport, MeasureError> {
        let started = Instant::now();
        let mut child = self
            .command(request)
            .spawn()
            .map_err(|error| self.cannot_execute(&error))?;
        let pid = child.id();
        let stdout = child.stdout.take().map(pump_tail);
        let stderr = child.stderr.take().map(pump_tail);
        let deadline = started + self.timeout;
        let exit = wait_child(&mut child, deadline, cancelled);
        let stdout_tail = join_tail(stdout);
        let stderr_tail = join_tail(stderr);
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let mut report = WorkerReport {
            exit_code: None,
            stdout_tail,
            stderr_tail,
            pid: Some(pid),
            reaped: false,
            elapsed_ms,
            success: false,
            timed_out: false,
        };
        match exit {
            ChildExit::Exited(status) => {
                report.exit_code = status.code();
                report.reaped = true;
                report.success = status.success();
                worker_outcome(&self.invocation(), report, self.timeout)
            }
            ChildExit::Cancelled { reaped } => {
                report.reaped = reaped;
                Err(cancelled_worker_failure(&self.invocation(), &report))
            }
            ChildExit::TimedOut { reaped } => {
                report.reaped = reaped;
                report.timed_out = true;
                Err(worker_failure(
                    &self.invocation(),
                    &report,
                    &format!(
                        "did not finish within {:?}; it was killed and no measurement is recorded",
                        self.timeout
                    ),
                ))
            }
            ChildExit::Unobservable { error, reaped } => {
                report.reaped = reaped;
                Err(worker_failure(
                    &self.invocation(),
                    &report,
                    &format!("cannot be observed: {error}"),
                ))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// T382：worker 子进程的观察与失败诊断（纯逻辑 + 可单测；不依赖 job 运行时）
// ---------------------------------------------------------------------------

/// worker 轮询间隔（取消/超时要在一个可控的延迟内被发现）。
const WORKER_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// worker 一次运行的实体结果（成功/失败都有：失败诊断全靠它）。
#[derive(Clone, Debug, PartialEq)]
pub struct WorkerReport {
    /// 退出码（被信号杀掉时 None；不编 0）。
    pub exit_code: Option<i32>,
    /// stdout 尾部（原始字节，已按 `MAX_WORKER_OUTPUT_BYTES * 2` 滚动截断）。
    pub stdout_tail: Vec<u8>,
    /// stderr 尾部。
    pub stderr_tail: Vec<u8>,
    /// 子进程 pid（spawn 之后就有；拿不到为 None）。
    pub pid: Option<u32>,
    /// 子进程是否已被回收（`wait()` 成功；false = 可能还残留，必须如实报）。
    pub reaped: bool,
    /// 本次执行耗时（毫秒）。
    pub elapsed_ms: u64,
    /// 是否以成功状态退出。
    pub success: bool,
    /// 是否因超时被杀。
    pub timed_out: bool,
}

impl WorkerReport {
    /// 合并后的输出尾部：stdout 最后 [`WORKER_OUTPUT_TAIL_LINES`] 行 + stderr 最后同样行数，
    /// 从尾部截断到 ≤ [`MAX_WORKER_OUTPUT_BYTES`]（尾部优先：最后一行通常就是原因）。
    pub fn output_tail(&self) -> String {
        let stdout = last_lines(&self.stdout_tail, WORKER_OUTPUT_TAIL_LINES);
        let stderr = last_lines(&self.stderr_tail, WORKER_OUTPUT_TAIL_LINES);
        let mut text = String::new();
        if !stdout.trim().is_empty() {
            text.push_str("stdout:\n");
            text.push_str(&stdout);
            text.push('\n');
        }
        if !stderr.trim().is_empty() {
            text.push_str("stderr:\n");
            text.push_str(&stderr);
            text.push('\n');
        }
        truncate_tail(&text, MAX_WORKER_OUTPUT_BYTES)
    }

    /// 失败细节（扁平键，直接进 job `error.details` 与失败版 `report.json`）。
    pub fn failure_details(&self) -> BTreeMap<String, Value> {
        let mut details = BTreeMap::new();
        details.insert("worker_started".to_string(), Value::Bool(true));
        details.insert(
            "exit_code".to_string(),
            self.exit_code.map(Value::from).unwrap_or(Value::Null),
        );
        details.insert(
            "worker_pid".to_string(),
            self.pid.map(Value::from).unwrap_or(Value::Null),
        );
        details.insert("worker_reaped".to_string(), Value::Bool(self.reaped));
        details.insert("timed_out".to_string(), Value::Bool(self.timed_out));
        details.insert("elapsed_ms".to_string(), Value::from(self.elapsed_ms));
        details.insert(
            "worker_output".to_string(),
            Value::String(self.output_tail()),
        );
        details
    }
}

/// worker 执行接缝（生产 = spawn 子进程；测试注入假 runner：不碰设备、不出声）。
pub type WorkerRunner =
    dyn Fn(&MeasureRequest, &dyn Fn() -> bool) -> Result<WorkerReport, MeasureError> + Send + Sync;

/// 子进程的观察结果。
#[derive(Clone, Debug, PartialEq)]
enum ChildExit {
    /// 自己退出了。
    Exited(ExitStatus),
    /// 被取消：已经 kill + wait（`reaped` = wait 是否成功收尸）。
    Cancelled { reaped: bool },
    /// 超时：已经 kill + wait。
    TimedOut { reaped: bool },
    /// 观察不了（`try_wait` 出错）：已尽力 kill + wait。
    Unobservable { error: String, reaped: bool },
}

/// 轮询子进程：退出 -> 结果；取消/超时 -> kill + wait 再返回（**不留占设备的进程**）。
fn wait_child(child: &mut Child, deadline: Instant, cancelled: &dyn Fn() -> bool) -> ChildExit {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return ChildExit::Exited(status),
            Ok(None) => {
                if cancelled() {
                    return ChildExit::Cancelled {
                        reaped: kill_and_wait(child),
                    };
                }
                if Instant::now() >= deadline {
                    return ChildExit::TimedOut {
                        reaped: kill_and_wait(child),
                    };
                }
                std::thread::sleep(WORKER_POLL_INTERVAL);
            }
            Err(error) => {
                return ChildExit::Unobservable {
                    error: error.to_string(),
                    reaped: kill_and_wait(child),
                }
            }
        }
    }
}

/// kill + wait；返回是否成功收尸（false = 进程可能还残留，调用方必须如实报出来）。
fn kill_and_wait(child: &mut Child) -> bool {
    let _ = child.kill();
    child.wait().is_ok()
}

/// 后台把一条管道读干净、只留尾部（worker 日志可能很长：不能无限占内存，也不能因为
/// 管道写满把 worker 卡死）。
fn pump_tail<R: Read + Send + 'static>(mut reader: R) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let keep = MAX_WORKER_OUTPUT_BYTES.saturating_mul(2).max(1);
        let mut tail: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => {
                    tail.extend_from_slice(&chunk[..read]);
                    if tail.len() > keep {
                        let drain = tail.len() - keep;
                        tail.drain(..drain);
                    }
                }
                Err(_) => break,
            }
        }
        tail
    })
}

/// 收读管线程的结果（线程 panic/被杀 = 空尾部，不 panic 调用方）。
fn join_tail(handle: Option<std::thread::JoinHandle<Vec<u8>>>) -> Vec<u8> {
    match handle {
        Some(handle) => handle.join().unwrap_or_default(),
        None => Vec::new(),
    }
}

/// 取一段输出的最后 `lines` 行（非法 UTF-8 用替换字符，不丢行数）。
fn last_lines(bytes: &[u8], lines: usize) -> String {
    let text = String::from_utf8_lossy(bytes);
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join(
        "
",
    )
}

/// 从**尾部**截断到 `limit` 字节（UTF-8 边界用 lossy 处理；尾部信息最重要）。
fn truncate_tail(text: &str, limit: usize) -> String {
    let bytes = text.as_bytes();
    if bytes.len() <= limit {
        return text.to_string();
    }
    String::from_utf8_lossy(&bytes[bytes.len() - limit..]).into_owned()
}

/// 把一次 worker 运行的实体结果翻成 `Result`：成功通过；失败/超时都带完整诊断。
///
/// spawn 与注入 runner 两条路共用这一道判定（"跑完了"不等于"成功"）。
fn worker_outcome(
    invocation: &str,
    report: WorkerReport,
    timeout: Duration,
) -> Result<WorkerReport, MeasureError> {
    if report.success {
        return Ok(report);
    }
    let reason = if report.timed_out {
        format!("did not finish within {timeout:?}; it was killed and no measurement is recorded")
    } else {
        "exited with a failure status".to_string()
    };
    Err(worker_failure(invocation, &report, &reason))
}

/// worker 失败 -> 可诊断的 [`MeasureError`]（退出码/pid/回收状态进 message 的**人话**，
/// 输出尾部等大字段进 `details`——绝不再出现只有 `exit status: 4` 的哑错误）。
fn worker_failure(invocation: &str, report: &WorkerReport, reason: &str) -> MeasureError {
    let status = match report.exit_code {
        Some(code) => format!("exit status: {code}"),
        None => "no exit status (killed by a signal or never started)".to_string(),
    };
    let pid = report
        .pid
        .map(|pid| pid.to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let mut error = MeasureError::tool(format!(
        "measurement worker {invocation:?} {reason} ({status}; worker_pid={pid}; worker_reaped={}; elapsed_ms={})",
        report.reaped, report.elapsed_ms
    ));
    error.details = report.failure_details();
    error
}

/// 取消 -> `cancelled` 语义（不是失败），但诊断与失败同款（pid / reaped / 输出尾部）。
fn cancelled_worker_failure(invocation: &str, report: &WorkerReport) -> MeasureError {
    let pid = report
        .pid
        .map(|pid| pid.to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let mut error = MeasureError::cancelled(format!(
        "the measurement was cancelled while worker {invocation:?} was running; the worker was {} (worker_pid={pid})",
        if report.reaped {
            "killed and reaped"
        } else {
            "killed but could NOT be reaped, so it may still hold the device"
        }
    ));
    error.details = report.failure_details();
    error
        .details
        .insert("cancelled".to_string(), Value::Bool(true));
    error
}

/// 测量结果与 rt-host 恢复结果的合并（**纯函数**，便于单测；绝不把失败吞成成功）。
///
/// - 测量成功 + 恢复成功：OK；
/// - 测量成功 + 恢复失败：[`E_MEASURE_RT_HOST_RESTART`]（数据面没人管，绝不报成功）；
/// - 测量失败 + 恢复成功：原错误原样；
/// - 都失败：保留原码（更接近第一现场），message 追加恢复失败并置
///   `details.rt_host_restart_failed`。
fn finish_measurement(
    outcome: Result<(), MeasureError>,
    resumed: Result<(), MeasureError>,
) -> Result<(), MeasureError> {
    match (outcome, resumed) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(restart)) => {
            let reason = restart.message;
            Err(MeasureError::new(
                E_MEASURE_RT_HOST_RESTART,
                format!(
                    "the measurement finished but rt-host could not be started again, so the audio data plane is down: {reason}"
                ),
            )
            .with_detail("rt_host_restart_failed", true)
            .with_detail("rt_host_error", reason))
        }
        (Err(error), Ok(())) => Err(error),
        (Err(mut error), Err(restart)) => {
            error.message = format!(
                "{}; additionally rt-host could not be started again ({E_MEASURE_RT_HOST_RESTART}), so the audio data plane is down: {}",
                error.message, restart.message
            );
            error
                .details
                .insert("rt_host_restart_failed".to_string(), Value::Bool(true));
            error
                .details
                .insert("rt_host_error".to_string(), Value::String(restart.message));
            Err(error)
        }
    }
}

impl MeasureTool for ExternalTool {
    fn name(&self) -> &str {
        "external-tool"
    }

    fn measure(&self, request: &MeasureRequest) -> Result<(), MeasureError> {
        self.measure_cancellable(request, &|| false)
    }

    fn measure_cancellable(
        &self,
        request: &MeasureRequest,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), MeasureError> {
        if !request.audible {
            return Err(MeasureError::tool(
                "measurement worker refuses an unauthorized run: request.audible must be true (P08)",
            ));
        }
        self.rt_host.suspend()?;
        // T382：停 rt-host 之后先过独占守卫，再跑（可取消的）worker；无论走哪条路都必须
        // 尝试把 rt-host 启回来（失败要显式进 error.code / details，不吞）。
        let outcome = self.guarded_measure(request, cancelled);
        let resumed = self.rt_host.resume();
        finish_measurement(outcome, resumed)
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

/// fake 采集的 24-bit PCM：首帧 = 换算出的峰值，其余帧指数衰减（与旧版同形，只按峰值缩放）。
///
/// `peak_dbfs` 由请求电平 + 假链路增益算出来；超过 0 dBFS 时 24-bit PCM 表示不了，
/// 钳在满量程（像真链路过载），**不假装还有动态余量**——闭环读到 112.2 dB SPL 会往下调。
fn impulse_pcm24_at_peak(channels: u16, frames: u64, peak_dbfs: f64) -> Vec<u8> {
    let channels = u64::from(channels.max(1));
    let amplitude = if peak_dbfs.is_finite() {
        10.0f64.powf(peak_dbfs / 20.0).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let mut pcm = Vec::with_capacity((frames.saturating_mul(channels) * 3) as usize);
    for frame in 0..frames {
        let shape = if frame == 0 {
            1.0f64
        } else {
            (-(frame as f64) / 512.0).exp() * 0.5
        };
        let value = (shape * amplitude).clamp(-1.0, 1.0);
        let sample = (value * 8_388_607.0).round() as i32;
        let bytes = sample.to_le_bytes();
        for _ in 0..channels {
            pcm.extend_from_slice(&bytes[0..3]);
        }
    }
    pcm
}

/// 用默认声明的对数扫频与一个固定轻度多径响应合成 24-bit 采集，按请求峰值缩放。
///
/// 只供 `KHAEN_CAL_MEASURE_SYNTHETIC_SWEEP=1` 的隔离浏览器验收使用：文件随后经过
/// 真实 sweep 分析、质量门、求解与编译。返回 (原始 PCM 字节, 帧数, 采样率)。
fn synthetic_sweep_pcm24(
    channels: u16,
    peak_dbfs: f64,
) -> Result<(Vec<u8>, u64, u32), MeasureError> {
    use khaen_calibration::microfft::{irfft, next_pow2_at_least, rfft, C64};
    let spec = synthetic_stimulus();
    let frames = spec
        .validate()
        .map_err(|error| MeasureError::tool(format!("synthetic sweep declaration: {error}")))?;
    let window = frames.window_frames();
    let reference = crate::calibration::analysis::render_reference(&spec, &frames, window)
        .map_err(|error| MeasureError::tool(format!("synthetic sweep reference: {error}")))?;
    // 固定响应：直达声 + 一个短早期反射，形成温和的宽带梳状起伏（让校准产生真实 PEQ 变化，
    // 同时所有频段仍在质量门的 30 dB 有效范围内）。
    let mut ir = vec![0.0f64; 1024];
    ir[240] = 1.0;
    ir[264] = 0.55;
    ir[300] = 0.35;
    let nfft = next_pow2_at_least(reference.len() + ir.len());
    let fa = rfft(&reference, nfft);
    let fb = rfft(&ir, nfft);
    let product: Vec<C64> = fa
        .iter()
        .zip(fb.iter())
        .map(|(x, y)| C64::new(x.re * y.re - x.im * y.im, x.re * y.im + x.im * y.re))
        .collect();
    let mut capture = irfft(&product, nfft);
    capture.truncate((window + ir.len() - 1) as usize);
    let peak = capture
        .iter()
        .fold(0.0f64, |acc, value| acc.max(value.abs()));
    let amplitude = if peak_dbfs.is_finite() && peak > 0.0 {
        (10.0f64.powf(peak_dbfs / 20.0) / peak).clamp(0.0, 1.5)
    } else {
        0.0
    };
    let channel_count = u64::from(channels.max(1));
    let mut pcm = Vec::with_capacity(capture.len() * channel_count as usize * 3);
    for sample in &capture {
        let value = (sample * amplitude).clamp(-1.0, 1.0);
        let int = (value * 8_388_607.0).round() as i32;
        let bytes = int.to_le_bytes();
        for _ in 0..channel_count {
            pcm.extend_from_slice(&bytes[0..3]);
        }
    }
    Ok((pcm, capture.len() as u64, spec.sample_rate_hz))
}

/// 一次性校准栈的测试引擎固定 96 kHz；合成扫频声明与运行图同采样率。
fn synthetic_stimulus() -> crate::calibration::analysis::StimulusSpec {
    crate::calibration::analysis::StimulusSpec {
        sample_rate_hz: 96_000,
        ..Default::default()
    }
}

/// 合成扫频实际采用的声明（与合成波形同源，daemon 索引与求解器都据此分析）。
fn synthetic_sweep_declaration() -> Value {
    let spec = synthetic_stimulus();
    json!({
        "start_hz": spec.start_hz,
        "end_hz": spec.end_hz,
        "seconds": spec.seconds,
        "fade_ms": spec.fade_ms,
        "repeats": spec.repeats,
        "repeat_gap_seconds": spec.repeat_gap_seconds,
        "pre_seconds": spec.pre_seconds,
        "post_seconds": spec.post_seconds,
    })
}

/// 通道的假偏差（dB；表里没有的通道按 0.0，见 [`FAKE_CHANNEL_OFFSETS_DB`]）。
fn fake_channel_offset_db(channel: u32) -> f64 {
    FAKE_CHANNEL_OFFSETS_DB
        .iter()
        .find(|(planned, _)| *planned == channel)
        .map(|(_, offset_db)| *offset_db)
        .unwrap_or(0.0)
}

/// fake 回执的逐采集 `sweep` 声明：**只写请求真的给了的字段**（worker 的缺省不在这边编）。
///
/// daemon 的 T371 读侧就是从这里知道"这一遍扫频是什么形状"的：探针请求
/// （`--sweep-seconds` / `--repeats`）与带限请求（`--channel-band`）因此能被如实记录；
/// 默认请求（三个都不给）不写 `sweep`，回执形状与改动前一致。
fn fake_sweep_declaration(request: &MeasureRequest, channel: u32) -> Option<Value> {
    let mut sweep = serde_json::Map::new();
    if let Some((_, start_hz, end_hz)) = request
        .channel_bands
        .iter()
        .find(|(planned, _, _)| *planned == channel)
    {
        sweep.insert("start_hz".to_string(), json!(start_hz));
        sweep.insert("end_hz".to_string(), json!(end_hz));
    }
    if let Some(seconds) = request.sweep_seconds {
        sweep.insert("seconds".to_string(), json!(seconds));
    }
    if let Some(repeats) = request.repeats {
        sweep.insert("repeats".to_string(), json!(repeats));
    }
    if sweep.is_empty() {
        None
    } else {
        Some(Value::Object(sweep))
    }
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
    // T386：闭环在 fake 后端的 E2E 走生产的那几个接缝（电平搜索编排 + 探针读数口径）。
    use crate::calibration::level_search::{
        LevelProbe, LevelSearchConfig, RoundStatus, DEFAULT_MAX_LEVEL_DBFS, DEFAULT_MIN_LEVEL_DBFS,
        DEFAULT_TARGET_SPL_DB, DEFAULT_TOLERANCE_DB, E_LEVEL_SEARCH_IMPOSSIBLE,
    };
    use crate::calibration::measure_job::{
        run_level_search, MeasureProbeSpec, ProbeRoundPlan, ProbeRoundResult,
        LEVEL_SEARCH_MAX_ROUNDS, LEVEL_SEARCH_MAX_STEP_DB, PROBE_SILENCE_PEAK_DBFS,
    };
    use khaen_calibration::job::StageFailure;
    use khaen_calibration::measure::spl_from_dbfs;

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
            capture_channels: None,
            capture_channel: None,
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

    // -----------------------------------------------------------------
    // T382：设备独占守卫 / worker 诊断 / rt-host 恢复
    // -----------------------------------------------------------------

    /// 临时目录（测试之间互不共享；结束自己删）。
    fn temp_dir(tag: &str) -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let unique = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut path = std::env::temp_dir();
        path.push(format!(
            "khaen-measure-tool-{}-{tag}-{unique}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("temp dir");
        path
    }

    /// 一台按脚本回答案的假设备探测（探测次数可断言；脚本用完回落到 fallback）。
    struct ScriptedProbe {
        script: Mutex<std::collections::VecDeque<DeviceOccupancy>>,
        fallback: DeviceOccupancy,
        calls: std::sync::atomic::AtomicU32,
    }

    impl ScriptedProbe {
        fn new(script: Vec<DeviceOccupancy>, fallback: DeviceOccupancy) -> Arc<Self> {
            Arc::new(Self {
                script: Mutex::new(script.into()),
                fallback,
                calls: std::sync::atomic::AtomicU32::new(0),
            })
        }

        fn calls(&self) -> u32 {
            self.calls.load(std::sync::atomic::Ordering::Relaxed)
        }
    }

    impl DeviceOccupancyProbe for ScriptedProbe {
        fn occupancy(&self, _device: Option<&str>) -> DeviceOccupancy {
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.script
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .pop_front()
                .unwrap_or_else(|| self.fallback.clone())
        }
    }

    /// `Arc<ScriptedProbe>` -> 守卫要的 trait object（保留另一个 handle 以便断言探测次数）。
    fn probe_object(probe: &Arc<ScriptedProbe>) -> Arc<dyn DeviceOccupancyProbe> {
        probe.clone()
    }

    fn busy(state: &str, owner_pid: Option<u32>) -> DeviceOccupancy {
        DeviceOccupancy::Busy {
            node: "card0/pcm0p/sub0".to_string(),
            state: state.to_string(),
            owner_pid,
        }
    }

    fn free_device() -> DeviceOccupancy {
        DeviceOccupancy::Free
    }

    fn rt_host_stopped() -> RtHostStopped {
        RtHostStopped::Stopped {
            evidence: "test: systemctl is-active says inactive".to_string(),
        }
    }

    fn quick_policy(probes: u32) -> GuardPolicy {
        GuardPolicy {
            probes,
            interval: Duration::from_millis(1),
        }
    }

    /// 固定答案的存活探测（不执行 systemctl，不碰设备）。
    struct FixedLiveness {
        running: Result<bool, String>,
    }

    impl RtHostLiveness for FixedLiveness {
        fn running(&self) -> Result<bool, String> {
            self.running.clone()
        }
    }

    /// 已停的 rt-host（suspend/resume 都成功）。
    struct StoppedRtHostLifecycle;

    impl RtHostLifecycle for StoppedRtHostLifecycle {
        fn suspend(&self) -> Result<(), MeasureError> {
            Ok(())
        }

        fn resume(&self) -> Result<(), MeasureError> {
            Ok(())
        }

        fn stopped(&self) -> Result<RtHostStopped, MeasureError> {
            Ok(rt_host_stopped())
        }
    }

    /// 启回 rt-host 会失败（测量本身没问题）。
    struct FailingResumeLifecycle;

    impl RtHostLifecycle for FailingResumeLifecycle {
        fn suspend(&self) -> Result<(), MeasureError> {
            Ok(())
        }

        fn resume(&self) -> Result<(), MeasureError> {
            Err(MeasureError::tool(
                "systemctl start khaen-rt-host failed (exit status: 1): Unit khaen-rt-host not found",
            ))
        }

        fn stopped(&self) -> Result<RtHostStopped, MeasureError> {
            Ok(rt_host_stopped())
        }
    }

    fn free_report(pid: u32) -> WorkerReport {
        WorkerReport {
            exit_code: Some(0),
            stdout_tail: b"measure ok\n".to_vec(),
            stderr_tail: Vec::new(),
            pid: Some(pid),
            reaped: true,
            elapsed_ms: 12,
            success: true,
            timed_out: false,
        }
    }

    fn failing_report(pid: u32) -> WorkerReport {
        WorkerReport {
            exit_code: Some(4),
            stdout_tail:
                b"channel 0: opening hw:CARD=UltraLitemk5,DEV=0\npcm open failed: Device or resource busy\n"
                    .to_vec(),
            stderr_tail: b"worker: measurement aborted\n".to_vec(),
            pid: Some(pid),
            reaped: true,
            elapsed_ms: 812,
            success: false,
            timed_out: false,
        }
    }

    fn runner_of(report: WorkerReport) -> Arc<WorkerRunner> {
        Arc::new(move |_request: &MeasureRequest, _cancelled: &dyn Fn() -> bool| Ok(report.clone()))
    }

    fn spawn_long_running_child() -> Child {
        #[cfg(windows)]
        {
            Command::new("cmd")
                .args(["/c", "ping -n 30 127.0.0.1 > nul"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn a long-running child")
        }
        #[cfg(unix)]
        {
            Command::new("sh")
                .args(["-c", "sleep 30"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn a long-running child")
        }
    }

    /// ① 停 rt-host 之后设备仍被占用 -> 重试预算用完 -> `E_MEASURE_DEVICE_BUSY`，
    /// 消息点名设备与持有者 pid（worker 一次都没起）。
    #[test]
    fn a_busy_device_fails_the_guard_with_the_holder_pid_after_the_retry_budget() {
        let probe = ScriptedProbe::new(Vec::new(), busy("RUNNING", Some(4711)));
        let guard = ExclusivityGuard::new(probe_object(&probe), quick_policy(3));
        let error = guard
            .wait(Some("hw:CARD=UltraLitemk5,DEV=0"), rt_host_stopped)
            .expect_err("设备仍被占用");
        assert_eq!(error.code, E_MEASURE_DEVICE_BUSY);
        assert!(
            error.message.contains("hw:CARD=UltraLitemk5,DEV=0"),
            "{}",
            error.message
        );
        assert!(error.message.contains("4711"), "{}", error.message);
        assert!(error.message.contains("RUNNING"), "{}", error.message);
        assert!(error.message.contains("NOT started"), "{}", error.message);
        assert_eq!(error.details.get("holder_pid"), Some(&json!(4711)));
        assert_eq!(
            error.details.get("device"),
            Some(&json!("hw:CARD=UltraLitemk5,DEV=0"))
        );
        assert_eq!(error.details.get("reason"), Some(&json!("device_held")));
        assert_eq!(
            error.details.get("pcm_node"),
            Some(&json!("card0/pcm0p/sub0"))
        );
        assert_eq!(error.details.get("state"), Some(&json!("RUNNING")));
        assert_eq!(probe.calls(), 3, "守卫必须用完重试预算才判失败");
    }

    /// ② 占用在前 2 次探测后消失 -> 第 3 次成功继续（不误报，也不多探）。
    #[test]
    fn the_guard_accepts_the_device_when_it_frees_up_inside_the_budget() {
        let probe = ScriptedProbe::new(
            vec![busy("RUNNING", Some(11)), busy("RUNNING", Some(11))],
            free_device(),
        );
        let guard = ExclusivityGuard::new(probe_object(&probe), quick_policy(5));
        let receipt = guard
            .wait(Some("hw:CARD=UltraLitemk5,DEV=0"), rt_host_stopped)
            .expect("第 3 次探测时设备已空出");
        assert_eq!(receipt.probes, 3, "{receipt:?}");
        assert_eq!(receipt.occupancy, "free");
        assert_eq!(receipt.rt_host, "stopped");
        assert_eq!(
            receipt.device.as_deref(),
            Some("hw:CARD=UltraLitemk5,DEV=0")
        );
        assert_eq!(probe.calls(), 3);
    }

    /// rt-host 没停（控制 socket 还可达）同样按"设备被占"失败，原因可机读。
    #[test]
    fn a_still_running_rt_host_keeps_the_guard_waiting_and_fails_as_device_busy() {
        let probe = ScriptedProbe::new(Vec::new(), free_device());
        let guard = ExclusivityGuard::new(probe_object(&probe), quick_policy(2));
        let error = guard
            .wait(Some("hw:CARD=UltraLitemk5,DEV=0"), || {
                RtHostStopped::Running {
                    evidence: "control socket /run/khaen/rt-host.sock answered".to_string(),
                }
            })
            .expect_err("rt-host 还在跑");
        assert_eq!(error.code, E_MEASURE_DEVICE_BUSY);
        assert_eq!(error.details.get("reason"), Some(&json!("rt_host_running")));
        assert_eq!(error.details.get("rt_host"), Some(&json!("running")));
        assert!(error.message.contains("rt-host"), "{}", error.message);
        assert!(error.message.contains("did not stop"), "{}", error.message);
    }

    /// 默认探测读 /proc/asound 的口径：cards 映射卡序号、status 的 state/owner_pid、
    /// 只有 `state == CLOSED` 才算空闲；不是 hw 名字/找不到卡 = 判断不了（不阻塞）。
    #[test]
    fn the_proc_asound_probe_reads_the_pcm_state_and_the_owner_pid() {
        let root = temp_dir("proc-asound");
        std::fs::create_dir_all(root.join("card0/pcm0p/sub0")).expect("card0");
        std::fs::create_dir_all(root.join("card1/pcm0p/sub0")).expect("card1");
        std::fs::write(
            root.join("cards"),
            " 0 [UltraLitemk5   ]: USB-Audio - UltraLite mk5\n 1 [U18dB          ]: USB-Audio - U18dB\n",
        )
        .expect("cards");
        std::fs::write(
            root.join("card0/pcm0p/sub0/status"),
            "state: RUNNING\nowner_pid   : 4711\ntrigger_time: 1234.567890000\n",
        )
        .expect("status busy");
        std::fs::write(root.join("card1/pcm0p/sub0/status"), "state: CLOSED\n")
            .expect("status free");
        let probe = ProcAsoundProbe::with_root(&root);
        assert_eq!(
            probe.occupancy(Some("hw:CARD=UltraLitemk5,DEV=0")),
            DeviceOccupancy::Busy {
                node: "card0/pcm0p/sub0".to_string(),
                state: "RUNNING".to_string(),
                owner_pid: Some(4711),
            }
        );
        assert_eq!(
            probe.occupancy(Some("hw:CARD=U18dB,DEV=0")),
            DeviceOccupancy::Free
        );
        // 判断不了的三条：非 hw 名字 / 没点名设备 / 卡不存在。都不许冒充"忙"。
        for device in [Some("default"), None, Some("hw:CARD=Missing,DEV=0")] {
            assert!(
                matches!(probe.occupancy(device), DeviceOccupancy::Unknown { .. }),
                "{device:?}"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// systemd 生命周期把存活探测映射成 stopped/running/unknown（不执行 systemctl）。
    #[test]
    fn the_systemd_lifecycle_maps_liveness_to_stopped_running_and_unknown() {
        let stopped = SystemdRtHostLifecycle::new("khaen-rt-host")
            .with_liveness(Arc::new(FixedLiveness { running: Ok(false) }));
        assert!(matches!(
            stopped.stopped().expect("stopped"),
            RtHostStopped::Stopped { .. }
        ));
        let running = SystemdRtHostLifecycle::new("khaen-rt-host")
            .with_liveness(Arc::new(FixedLiveness { running: Ok(true) }));
        assert!(matches!(
            running.stopped().expect("running"),
            RtHostStopped::Running { .. }
        ));
        let unknown =
            SystemdRtHostLifecycle::new("khaen-rt-host").with_liveness(Arc::new(FixedLiveness {
                running: Err("systemctl is not installed".to_string()),
            }));
        assert!(matches!(
            unknown.stopped().expect("unknown"),
            RtHostStopped::Unknown { .. }
        ));
    }

    /// ③ worker 失败：`details` 带退出码/pid/是否回收/输出尾部，message 有值得读的人话。
    #[test]
    fn a_failed_worker_reports_the_exit_code_and_the_output_tail_in_details() {
        let tool = ExternalTool::new("khaen")
            .with_noop_device_guard()
            .with_rt_host_lifecycle(Arc::new(StoppedRtHostLifecycle))
            .with_runner(runner_of(failing_report(4242)));
        let error = tool.measure(&request()).expect_err("worker 退出 4");
        assert_eq!(error.code, E_MEASURE_TOOL);
        assert!(
            error.message.contains("exit status: 4"),
            "{}",
            error.message
        );
        assert!(
            error.message.contains("exited with a failure status"),
            "哑错误回归：{}",
            error.message
        );
        assert!(
            error.message.contains("worker_pid=4242"),
            "{}",
            error.message
        );
        assert!(
            error.message.contains("worker_reaped=true"),
            "{}",
            error.message
        );
        assert_eq!(error.details.get("exit_code"), Some(&json!(4)));
        assert_eq!(error.details.get("worker_pid"), Some(&json!(4242)));
        assert_eq!(error.details.get("worker_reaped"), Some(&json!(true)));
        assert_eq!(error.details.get("worker_started"), Some(&json!(true)));
        assert_eq!(error.details.get("timed_out"), Some(&json!(false)));
        let output = error
            .details
            .get("worker_output")
            .and_then(Value::as_str)
            .expect("worker_output 必须有");
        assert!(output.contains("pcm open failed"), "{output}");
        assert!(output.contains("worker: measurement aborted"), "{output}");
        assert!(output.len() <= MAX_WORKER_OUTPUT_BYTES, "{}", output.len());
    }

    /// ④ 取消：子进程必须被 kill + 回收（不能留一个进程继续占设备）。
    #[test]
    fn a_cancelled_worker_is_killed_and_reaped_instead_of_left_holding_the_device() {
        let mut child = spawn_long_running_child();
        let started = Instant::now();
        let exit = wait_child(
            &mut child,
            Instant::now() + Duration::from_secs(30),
            &|| started.elapsed() > Duration::from_millis(50),
        );
        assert!(
            matches!(exit, ChildExit::Cancelled { reaped: true }),
            "{exit:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "取消必须在轮询延迟内生效"
        );
        assert!(
            child.try_wait().expect("reap check").is_some(),
            "取消后子进程必须已被回收"
        );
    }

    /// 超时同样 kill + 回收；诊断里带 timed_out（不把超时当成普通失败）。
    #[test]
    fn a_worker_that_overruns_its_deadline_is_killed_and_reaped() {
        let mut child = spawn_long_running_child();
        let exit = wait_child(
            &mut child,
            Instant::now() + Duration::from_millis(30),
            &|| false,
        );
        assert!(
            matches!(exit, ChildExit::TimedOut { reaped: true }),
            "{exit:?}"
        );
        assert!(child.try_wait().expect("reap check").is_some());
    }

    /// ⑤ 测量成功但 rt-host 启不回来：稳定码 + 明确不是成功。
    #[test]
    fn a_failed_rt_host_restart_is_never_reported_as_a_successful_measurement() {
        let tool = ExternalTool::new("khaen")
            .with_noop_device_guard()
            .with_rt_host_lifecycle(Arc::new(FailingResumeLifecycle))
            .with_runner(runner_of(free_report(777)));
        let error = tool.measure(&request()).expect_err("rt-host 没启回来");
        assert_eq!(error.code, E_MEASURE_RT_HOST_RESTART);
        assert!(
            error.message.contains("rt-host could not be started again"),
            "{}",
            error.message
        );
        assert!(
            error.message.contains("data plane is down"),
            "{}",
            error.message
        );
        assert_eq!(
            error.details.get("rt_host_restart_failed"),
            Some(&json!(true))
        );
        let restart_error = error
            .details
            .get("rt_host_error")
            .and_then(Value::as_str)
            .expect("rt_host_error");
        assert!(
            restart_error.contains("Unit khaen-rt-host not found"),
            "{restart_error}"
        );
    }

    /// 测量失败 + 恢复失败：保留第一现场的码，追加恢复失败，不吞任何一边。
    #[test]
    fn a_measurement_failure_keeps_its_code_and_marks_the_restart_failure() {
        let error = finish_measurement(
            Err(MeasureError::new(
                E_MEASURE_DEVICE_BUSY,
                "the measurement device is still in use",
            )),
            Err(MeasureError::tool("systemctl start khaen-rt-host failed")),
        )
        .expect_err("两个都失败");
        assert_eq!(
            error.code, E_MEASURE_DEVICE_BUSY,
            "原错误码不能被恢复失败吞掉"
        );
        assert!(
            error.message.contains(E_MEASURE_RT_HOST_RESTART),
            "{}",
            error.message
        );
        assert_eq!(
            error.details.get("rt_host_restart_failed"),
            Some(&json!(true))
        );
    }

    /// ⑥ 空闲设备回归：守卫不改变 worker argv，成功路径行为与今天一致（一次测量、一次探测）。
    #[test]
    fn an_idle_device_leaves_the_worker_invocation_and_success_path_untouched() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&calls);
        let runner: Arc<WorkerRunner> = Arc::new(
            move |request: &MeasureRequest, _cancelled: &dyn Fn() -> bool| {
                sink.lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(request.clone());
                Ok(free_report(777))
            },
        );
        let probe = ScriptedProbe::new(Vec::new(), free_device());
        let tool = ExternalTool::from_env(None, Some("off"))
            .with_rt_host_lifecycle(Arc::new(StoppedRtHostLifecycle))
            .with_device_guard(probe_object(&probe), quick_policy(3))
            .with_runner(runner);
        let before = args_of(&tool);
        tool.measure_cancellable(&request(), &|| false)
            .expect("空闲设备路径必须成功");
        assert_eq!(
            args_of(&tool),
            before,
            "守卫不能改变 worker 的 argv（一个开关都不许加）"
        );
        for flag in ["--device-guard", "--wait-device", "--guard"] {
            assert!(!before.iter().any(|arg| arg == flag), "{flag}");
        }
        assert_eq!(probe.calls(), 1, "空闲设备只需一次探测");
        let receipt = tool.last_guard().expect("成功要留下守卫回执");
        assert_eq!(receipt.occupancy, "free");
        assert_eq!(receipt.rt_host, "stopped");
        assert_eq!(receipt.probes, 1);
        let calls = calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(calls.len(), 1, "一次测量只跑一次 worker");
        assert_eq!(*calls.first().expect("recorded request"), request());
    }

    /// 输出尾部：只留最后 N 行、从尾部截到 ≤4 KB（最早的日志必须被丢掉）。
    #[test]
    fn the_worker_output_tail_keeps_the_last_lines_and_stays_bounded() {
        let mut stdout = Vec::new();
        for index in 0..2_000 {
            stdout.extend_from_slice(format!("line {index:04}\n").as_bytes());
        }
        let report = WorkerReport {
            exit_code: Some(4),
            stdout_tail: stdout,
            stderr_tail: b"final error\n".to_vec(),
            pid: Some(1),
            reaped: true,
            elapsed_ms: 1,
            success: false,
            timed_out: false,
        };
        let tail = report.output_tail();
        assert!(tail.len() <= MAX_WORKER_OUTPUT_BYTES, "{}", tail.len());
        assert!(tail.contains("line 1999"), "{tail}");
        assert!(tail.contains("final error"), "{tail}");
        assert!(tail.contains("stderr:\n"), "{tail}");
        assert!(!tail.contains("line 0000"), "最早的日志必须被截掉: {tail}");
    }

    // -----------------------------------------------------------------
    // T386：fake 后端按请求电平线性响应（离线验证闭环收敛）
    // -----------------------------------------------------------------

    /// 闭环探针的假执行器：走**生产那条接缝**（MeasureRequest -> FakeMeasure -> 回执 ->
    /// WAV 峰值 -> spl_from_dbfs），只把 worker 换成 fake（不碰设备、不出声）。
    fn fake_probe_round(
        tool: &Arc<FakeMeasure>,
        probe_root: &Path,
        plan: &ProbeRoundPlan,
    ) -> Result<ProbeRoundResult, StageFailure> {
        let round_dir = probe_root.join(format!("round-{}", plan.round));
        std::fs::create_dir_all(&round_dir).map_err(|error| {
            StageFailure::failed(
                "E_FAKE_PROBE",
                format!("cannot create {}: {error}", round_dir.display()),
            )
        })?;
        let channels: Vec<u32> = plan
            .channel_levels
            .iter()
            .map(|(channel, _)| *channel)
            .collect();
        let request = MeasureRequest {
            project: "e2e-fake-chain".to_string(),
            measurement_dir: round_dir.clone(),
            channels: Some(channels.clone()),
            level_dbfs: None,
            sample_rate_hz: Some(48_000),
            audible: true,
            playback_device: None,
            capture_device: None,
            capture_channels: None,
            capture_channel: None,
            channel_levels: plan.channel_levels.clone(),
            channel_bands: plan.channel_bands.clone(),
            sweep_seconds: Some(plan.seconds),
            repeats: Some(plan.repeats),
        };
        tool.measure(&request)
            .map_err(|error| StageFailure::failed(error.code, error.message))?;
        // 以下与 daemon 的探针读数路径同口径：回执 -> 文件字节 -> WAV -> 峰值 -> 声压。
        let receipt = read_tool_receipt(&round_dir)
            .map_err(|error| StageFailure::failed(error.code, error.message))?;
        let mut probes = Vec::with_capacity(receipt.captures.len());
        for capture in &receipt.captures {
            let bytes = std::fs::read(&capture.path).map_err(|error| {
                StageFailure::failed(
                    "E_FAKE_PROBE",
                    format!("cannot read {}: {error}", capture.path.display()),
                )
            })?;
            if sha256_hex(&bytes) != capture.sha256 {
                return Err(StageFailure::failed(
                    "E_FAKE_PROBE",
                    format!(
                        "fake capture {} does not hash to the value its receipt declares",
                        capture.path.display()
                    ),
                ));
            }
            let wav = khaen_calibration::wav::parse_wav(&bytes).map_err(|error| {
                StageFailure::failed(
                    "E_FAKE_PROBE",
                    format!("{} is not a usable WAV: {error}", capture.path.display()),
                )
            })?;
            let peak = crate::calibration::analysis::clip_evidence(&wav.samples);
            if peak.peak_dbfs < PROBE_SILENCE_PEAK_DBFS {
                return Err(StageFailure::failed(
                    E_LEVEL_SEARCH_IMPOSSIBLE,
                    format!(
                        "fake probe capture for channel {} peaks at {:.1} dBFS, below the {:.1} dBFS silence floor",
                        capture.channel, peak.peak_dbfs, PROBE_SILENCE_PEAK_DBFS
                    ),
                ));
            }
            probes.push(LevelProbe {
                channel: capture.channel,
                level_dbfs: plan.level_for(capture.channel, DEFAULT_MIN_LEVEL_DBFS),
                spl_peak_db: spl_from_dbfs(peak.peak_dbfs, UMIK_SENS_FACTOR_DB),
            });
        }
        probes.sort_by_key(|probe| probe.channel);
        let mut seen: Vec<u32> = probes.iter().map(|probe| probe.channel).collect();
        let mut planned = channels;
        seen.sort_unstable();
        planned.sort_unstable();
        if seen != planned {
            return Err(StageFailure::failed(
                "E_FAKE_PROBE",
                format!("fake probe captured channels {seen:?} but the round drove {planned:?}"),
            ));
        }
        Ok(ProbeRoundResult {
            probes,
            elapsed_seconds: 0.0,
        })
    }

    /// 闭环配置：与生产的 level_search_config 同口径（起点 = 最低允许电平，不是声压预测）。
    fn fake_chain_search_config(target_spl_db: f64, start_offset_db: f64) -> LevelSearchConfig {
        LevelSearchConfig {
            target_spl_db,
            tolerance_db: DEFAULT_TOLERANCE_DB,
            max_rounds: LEVEL_SEARCH_MAX_ROUNDS,
            start_offset_db,
            max_step_db: LEVEL_SEARCH_MAX_STEP_DB,
            min_level_dbfs: DEFAULT_MIN_LEVEL_DBFS,
            max_level_dbfs: DEFAULT_MAX_LEVEL_DBFS,
        }
    }

    /// T386 常数是**假的**，但口径必须锁住：FAKE_CHAIN_GAIN_DB 让默认起点 -60 dBFS
    /// 正好落在默认目标 80 dB SPL 上（闭环能收敛的唯一来源），且峰值仍在 PCM 可表示范围内。
    #[test]
    fn the_fake_chain_gain_puts_the_default_target_at_the_default_start_level() {
        assert!(
            (FAKE_CHAIN_GAIN_DB - 27.811).abs() < 1e-9,
            "假链路常数变了：{FAKE_CHAIN_GAIN_DB}"
        );
        let peak_dbfs = DEFAULT_MIN_LEVEL_DBFS + FAKE_CHAIN_GAIN_DB;
        let spl = spl_from_dbfs(peak_dbfs, UMIK_SENS_FACTOR_DB);
        assert!(
            (spl - DEFAULT_TARGET_SPL_DB).abs() < 1e-9,
            "默认起点 {DEFAULT_MIN_LEVEL_DBFS} dBFS 必须正好是 {DEFAULT_TARGET_SPL_DB} dB SPL：{spl}"
        );
        assert!(
            peak_dbfs < 0.0,
            "默认起点的峰值必须仍在 PCM 可表示范围内：{peak_dbfs}"
        );
        // 通道偏差全部 <= 0：正偏差会把默认目标推到下限以下（闭环会如实判 Impossible）。
        for (channel, offset_db) in FAKE_CHANNEL_OFFSETS_DB {
            assert!(
                offset_db <= 0.0,
                "通道 {channel} 的正偏差会把默认目标推到下限以下：{offset_db}"
            );
        }
    }

    /// T386 ①：闭环真的在 fake 下收敛——2 通道、目标 80 dB SPL、起点 -60 dBFS、容差 1 dB、
    /// 6 轮上限；两通道的假偏差不同，所以必须落在**不同**的 final 电平上（逐通道配平）。
    #[test]
    fn the_closed_loop_converges_against_the_linear_fake_backend() {
        let root = temp_dir("fake-closed-loop");
        let probe_root = root.join("probe");
        let tool = FakeMeasure::new();
        let config = fake_chain_search_config(DEFAULT_TARGET_SPL_DB, DEFAULT_MIN_LEVEL_DBFS);
        let mut plans: Vec<ProbeRoundPlan> = Vec::new();
        let outcome = run_level_search(
            &config,
            &[0, 1],
            &[],
            MeasureProbeSpec::default(),
            |plan| {
                plans.push(plan.clone());
                fake_probe_round(&tool, &probe_root, plan)
            },
            |_round| Ok(()),
        );
        assert!(outcome.failure.is_none(), "{:?}", outcome.failure);
        assert!(outcome.run.converged, "{:?}", outcome.run.rounds);
        assert!(
            outcome.run.rounds.len() <= LEVEL_SEARCH_MAX_ROUNDS as usize,
            "{:?}",
            outcome.run.rounds
        );
        // 首轮就是默认起点（下限电平），探针是短扫频 1 s x 1 遍。
        assert_eq!(
            plans[0].channel_levels,
            vec![(0, DEFAULT_MIN_LEVEL_DBFS), (1, DEFAULT_MIN_LEVEL_DBFS)]
        );
        assert_eq!(plans[0].seconds, MeasureProbeSpec::default().seconds);
        assert_eq!(plans[0].repeats, MeasureProbeSpec::default().repeats);
        assert_eq!(outcome.run.rounds[0].status, RoundStatus::Continue);
        // 两通道的假偏差不同 -> final 电平不同。
        let final_levels = &outcome.run.final_levels;
        assert_eq!(final_levels.len(), 2, "{final_levels:?}");
        // 24-bit PCM 量化让实测 SPL 有 ~1e-5 dB 的抖动，所以按 0.001 dB 断言（语义不变）。
        assert!(
            (final_levels[0].1 - DEFAULT_MIN_LEVEL_DBFS).abs() < 1e-3,
            "{final_levels:?}"
        );
        let expected_second = DEFAULT_MIN_LEVEL_DBFS - fake_channel_offset_db(1);
        assert!(
            (final_levels[1].1 - expected_second).abs() < 1e-3,
            "{final_levels:?} 期望 ch1 收敛到 {expected_second} dBFS"
        );
        assert!(
            final_levels[0].1 < final_levels[1].1,
            "两通道必须收敛到不同电平：{final_levels:?}"
        );
        // 最后一轮每通道都在目标容差内（不是把上一轮当收敛）。
        let last = outcome.run.rounds.last().expect("至少一轮");
        for probe in &last.probes {
            assert!(
                (probe.spl_peak_db - DEFAULT_TARGET_SPL_DB).abs() <= DEFAULT_TOLERANCE_DB,
                "{last:?}"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// T386 ②：目标不可达仍然 fail-closed——假链路调成 SPL = 电平 + 70 dB，电平顶到上限
    /// -1 dBFS 还差 11 dB，闭环必须报 E_LEVEL_SEARCH_IMPOSSIBLE，不许把最后一轮当收敛。
    #[test]
    fn an_unreachable_target_still_fails_closed_against_the_fake_backend() {
        let root = temp_dir("fake-unreachable");
        let probe_root = root.join("probe");
        // 假链路增益：让 spl_from_dbfs(电平 + gain) = 电平 + 70 dB。
        let chain_gain_db = 70.0 - SPL_OFFSET_DB - UMIK_SENS_FACTOR_DB;
        let tool = FakeMeasure::new().with_chain_gain_db(chain_gain_db);
        // 起点 -20 dBFS：每一轮的峰值都远高于 -70 dBFS 静音门（失败原因是"不可达"而不是"没声"）。
        let config = fake_chain_search_config(DEFAULT_TARGET_SPL_DB, -20.0);
        let outcome = run_level_search(
            &config,
            &[1],
            &[],
            MeasureProbeSpec::default(),
            |plan| fake_probe_round(&tool, &probe_root, plan),
            |_round| Ok(()),
        );
        assert!(!outcome.run.converged, "{:?}", outcome.run.rounds);
        assert!(
            outcome.run.final_levels.is_empty(),
            "没收敛就没有 final_levels：{:?}",
            outcome.run.final_levels
        );
        let failure = outcome.failure.expect("目标不可达必须失败");
        assert_eq!(
            failure.code, E_LEVEL_SEARCH_IMPOSSIBLE,
            "{}",
            failure.message
        );
        let last_level = outcome.run.rounds.last().expect("至少一轮").probes[0].level_dbfs;
        assert!(
            (last_level - DEFAULT_MAX_LEVEL_DBFS).abs() < 1e-6,
            "最后一轮电平 {last_level} dBFS 应顶到上限 {DEFAULT_MAX_LEVEL_DBFS}"
        );
        for round in &outcome.run.rounds {
            let probe = &round.probes[0];
            assert!(
                probe.spl_peak_db < DEFAULT_TARGET_SPL_DB - DEFAULT_TOLERANCE_DB,
                "{round:?}"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// T386 ③：回执的逐采集 level_dbfs / sweep 如实反映**收到的**请求（逐通道电平 + 探针形状），
    /// 且 WAV 峰值 = 请求电平 + 假链路增益 + 该通道偏差，读回声压 = 电平 + 140 + 偏差。
    #[test]
    fn the_fake_receipt_reports_the_requested_per_channel_levels_and_probe_shape() {
        let root = temp_dir("fake-receipt-levels");
        let tool = FakeMeasure::new();
        let request = MeasureRequest {
            project: "e2e-receipt".to_string(),
            measurement_dir: root.clone(),
            channels: Some(vec![0, 7]),
            level_dbfs: None,
            sample_rate_hz: Some(48_000),
            audible: true,
            playback_device: None,
            capture_device: None,
            capture_channels: None,
            capture_channel: None,
            channel_levels: vec![(0, -40.0), (7, -52.375)],
            channel_bands: vec![(7, 20.0, 200.0)],
            sweep_seconds: Some(1.0),
            repeats: Some(1),
        };
        tool.measure(&request).expect("fake measure");
        let receipt = read_tool_receipt(&root).expect("fake receipt 必须合法");
        assert_eq!(receipt.captures.len(), 2, "{receipt:?}");
        let captures = receipt.raw["captures"].as_array().expect("captures");
        assert_eq!(captures.len(), 2, "{captures:?}");
        for (capture, (channel, requested_level)) in
            captures.iter().zip([(0u32, -40.0), (7u32, -52.375)])
        {
            assert_eq!(capture["channel"], json!(channel));
            assert_eq!(
                capture["level_dbfs"],
                json!(requested_level),
                "逐采集 level_dbfs 必须等于请求电平：{capture}"
            );
            let sweep = &capture["sweep"];
            assert_eq!(sweep["seconds"], json!(1.0), "{capture}");
            assert_eq!(sweep["repeats"], json!(1), "{capture}");
            if channel == 7 {
                assert_eq!(sweep["start_hz"], json!(20.0), "{capture}");
                assert_eq!(sweep["end_hz"], json!(200.0), "{capture}");
            } else {
                assert!(
                    sweep.get("start_hz").is_none(),
                    "ch0 没有带限请求，不许编：{capture}"
                );
            }
            let path = capture["path"].as_str().expect("capture path");
            let bytes = std::fs::read(path).expect("wav bytes");
            let wav = khaen_calibration::wav::parse_wav(&bytes).expect("wav");
            let peak = crate::calibration::analysis::clip_evidence(&wav.samples).peak_dbfs;
            let offset_db = fake_channel_offset_db(channel);
            let expected_peak = requested_level + offset_db + FAKE_CHAIN_GAIN_DB;
            assert!(
                (peak - expected_peak).abs() < 1e-3,
                "ch{channel} 峰值 {peak} != {expected_peak}"
            );
            let spl = spl_from_dbfs(peak, UMIK_SENS_FACTOR_DB);
            let expected_spl = requested_level + 140.0 + offset_db;
            assert!(
                (spl - expected_spl).abs() < 1e-3,
                "ch{channel} 声压 {spl} != {expected_spl}"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// T386 ④：默认请求（没给 target/levels、也没给扫频形状）的回执形状与改动前**逐键一致**：
    /// 顶层 8 个键、每条采集 8 个键，没有凭空多出来的 level_dbfs / sweep。
    #[test]
    fn the_default_request_keeps_the_receipt_shape_unchanged() {
        let root = temp_dir("fake-default-shape");
        let tool = FakeMeasure::new();
        let mut request = request();
        request.measurement_dir = root.clone();
        request.channels = Some(vec![0, 2]);
        tool.measure(&request).expect("fake measure");
        let receipt = read_tool_receipt(&root).expect("fake receipt 必须合法");
        let raw = receipt.raw.as_object().expect("receipt object");
        let mut keys: Vec<&str> = raw.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "audible",
                "captures",
                "project",
                "recorded_unix",
                "sample_rate_hz",
                "schema",
                "tool",
                "tool_version",
            ],
            "{raw:?}"
        );
        let captures = raw["captures"].as_array().expect("captures");
        assert_eq!(captures.len(), 2, "{captures:?}");
        for capture in captures {
            let capture = capture.as_object().expect("capture object");
            let mut keys: Vec<&str> = capture.keys().map(String::as_str).collect();
            keys.sort_unstable();
            assert_eq!(
                keys,
                [
                    "bytes",
                    "channel",
                    "channels",
                    "frames",
                    "path",
                    "recorded_unix",
                    "sample_rate_hz",
                    "sha256",
                ],
                "{capture:?}"
            );
            // 回执仍逐字段与文件真实字节一致（峰值改成随电平变，这条不变）。
            let path = capture["path"].as_str().expect("path");
            let bytes = std::fs::read(path).expect("wav bytes");
            assert_eq!(capture["sha256"], json!(sha256_hex(&bytes)));
            assert_eq!(capture["bytes"], json!(bytes.len()));
        }
        let _ = std::fs::remove_dir_all(root);
    }
}
