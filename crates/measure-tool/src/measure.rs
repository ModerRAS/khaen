//! measure 子命令：daemon 的**真实测量 worker**（D-038 / D-041）。
//!
//! # 为什么要有这个子命令（背景/前因）
//!
//! 用户 2026-12-13 定（D-038/D-040/D-041）：rt-host 是纯实时 I/O 盒，完全不知道校准存在；
//! 测量由一个**专用进程独占声卡**完成——播预生成扫频、录回、把 WAV + 元数据 + sha256 写进
//! 工程目录。daemon 只做编排（停 rt-host -> spawn worker -> 启 rt-host）与校验（逐字节重算
//! sha256、解析 RIFF 头），契约写在 crates/daemon/src/calibration/measure_tool.rs：
//!
//! - 程序：<khaen-bin-dir>/khaen（与 khaen-daemon 并排的那个），子命令 measure-worker；
//! - argv：measure --project <id> --output-dir <dir> --audible --channels 0,2
//!   --level-dbfs -30 --sample-rate-hz 48000 --json；
//!
//! 在它落地之前 khaen-measure 只有 plan/gate/snapshot/run 四个子命令，daemon 调 measure
//! 一律拿到「未知子命令」退出码 2，发布件上的四步校准第 1 步（测量只录）根本测不了。
//!
//! # 备选方案（否决理由）
//!
//! - (A) 在 rt-host 里继续做测量：否决。D-038 把 rt-host 收敛成纯 I/O 盒；而且 daemon 要
//!   「先停 rt-host 再测量」，测量不能住在一个正要被停掉的进程里。
//! - (B) worker 再 spawn khaen-sound：否决。khaen-sound 不在发布件里（D-040 恰好三个可执行），
//!   D-039 也明确测量不得经过它。
//! - (C) 在本 crate 里重写一套扫频渲染 / S24_3LE 编码 / 设备会话：否决。两份信号 = 两个真相源；
//!   扫频相位、fade、电平、播放宽度与采集字节的口径全都在 khaen-calibration。
//! - (D) 自己写 ALSA FFI（libasound 绑定）：否决。会新增 C 依赖、破坏「零外部依赖、可交叉编译
//!   到 N150」的前提；而本仓库既定的板端工具链（arecord/aplay + S24_3LE raw，见
//!   calibrate/BOARD-T1-T5-RUNBOOK.md）已经在 khaen_calibration::stage_backend::ToolsEngine 里实现。
//!
//! # 选择
//!
//! 复用 khaen-calibration 的既有测量脊柱，只补 daemon 要的那一段「只录」：
//!
//! - SweepConfig / SweepPlayer / TimelinePlaybackSource：逐 block 渲染该通道的对数扫频
//!   （含前后静音、fade、峰值门），编码成 S24_3LE 设备字节；
//! - ToolsEngine（真实：arecord + aplay，S24_3LE，独占打开 hw: 设备）或 FakeEngine
//!   （测试：确定性合成采集）执行一次「播放 + 采集」会话；
//! - encode_wav_pcm24_interleaved：把采集到的设备字节写成 44B 头 + PCM 24bit 的 WAV；
//! - 本模块只负责：argv 解析、逐通道循环、文件落盘、sha256、回执 JSON、退出码。
//!
//! 真实路径与假路径**共用**同一条「采集字节 -> WAV -> 回执」链路，差别只在注入哪个
//! StageAudioEngine：本机（Windows 开发机）没有 ALSA，测试走 --backend fake，真设备走
//! --backend alsa（默认）。fake 的产物在回执/JSON 里标 simulated:true，**不会**冒充真设备测量。
//!
//! # 逐通道驱动电平（T370b：2026-12-14 真机实测的链路增益差）
//!
//! 背景：一个 job 里所有通道原先共用一个驱动电平（--level-dbfs）。2026-12-14 在真机上用**同一个**
//! -24 dBFS 扫频逐通道回采，峰值差得离谱——前置 93 dB SPL、顶置 98–101 dB SPL、低音炮
//! **107.9 dB SPL（RMS 90.5 dB SPL）**（SPL = 采到的 dBFS + 112.2 - 0.011 的 UMIK 口径，见
//! crates/sound-tool/src/cli.rs:1612）。即低音炮的播放链路比前置高约 15 dB。按一个电平测全部通道
//! 只有两种结果：为低音炮把整体压低（前置就太安静），或者按前置定电平（低音炮震、超出房间线性区）。
//! 这不是 SNR/底噪不足，而是**通道之间的固定增益差**，调一次全局电平消不掉。
//!
//! 选择：新增可重复的 --channel-level-dbfs <ch>:<db>，逐通道覆盖驱动电平；**没列出的通道完全
//! 走原来的路径**（--level-dbfs，缺省 DEFAULT_LEVEL_DBFS），既有行为逐字不变。回执新增 levels
//! 数组，逐个记下本次实际测的通道用了多少 dBFS、来源是 channel-arg 还是 default；根键
//! level_dbfs 保持原语义（全局/缺省值），schema 字符串不动（新增字段向后兼容，旧消费者忽略即可：
//! daemon 的 parse_tool_receipt 只取具名键）。
//!
//! 代价 / 边界：daemon 侧负责算出每个通道该用多少（本 worker 只照参数执行，不做电平校准，见下面的
//! 质量门；D-038）；逐通道电平仍受 [MIN_LEVEL_DBFS, MAX_LEVEL_DBFS] 与峰值门约束，越界一律拒绝。
//!
//! # 逐通道带限扫频（T369：给低音炮跑全带宽扫频是方法错误）
//!
//! 背景：2026-12-14 在 N150 上给 ch7 低音炮跑「20 Hz–20 kHz / 5 s 全带宽扫频」，采集 WAV 的
//! 扫频段 RMS 只有 **-64.8 dBFS**（几乎全静音），整段只剩一个瞬态（峰值 -4.3 dBFS =
//! **107.9 dB SPL**；SPL = 采到的 dBFS + 112.2 - 0.011，UMIK-1 口径见
//! crates/sound-tool/src/cli.rs:1612），分析侧因此报 E_ANALYSIS_ONSET（找不到扫频起点）。
//! 不是设备坏：低音炮只重放低频段，20 Hz–20 kHz 扫频在它那里其余频段时间等于在放静音，
//! 于是扫频被切成一个「咔哒」。同一个 -24 dBFS 扫频下各声道峰值还差 13 dB（前置 93 dB SPL、
//! 顶置 98–101、低音炮 107.9），所以低音炮既需要更低的电平（--channel-level-dbfs，T370b）
//! 又需要只扫它真正重放的频段（本项）。
//!
//! 选择：新增可重复的 --channel-band <ch>:<low_hz>-<high_hz>（例：--channel-band 7:20-200）。
//! **没列出的通道完全走原来的路径**（SWEEP_START_HZ..SWEEP_END_HZ = 20 Hz–20 kHz、
//! DEFAULT_FADE_MS），既有行为逐字不变；有效频段只有一个入口 MeasureConfig::effective_band
//! （与 effective_level_dbfs 同一个写法），播放渲染与回执都走它。
//!
//! 回执契约（daemon 侧要读；字段名逐字稳定）：每个 captures[i] 带它**自己**的 stimulus——
//! captures[i].level_dbfs = 该通道实际驱动电平；captures[i].sweep =
//! {start_hz, end_hz, seconds, fade_ms, repeats, repeat_gap_seconds, pre_seconds, post_seconds}
//! = 该通道实际用的值。根键 sweep / level_dbfs / schema 字符串一律不动（daemon 的
//! parse_tool_receipt 只取具名键，新增字段向后兼容）。
//!
//! 带限必须是真的：只把 log_sweep 的上下界换成 (low, high) 还不够——10 ms 的 fade 相对 20 Hz
//! 的一个周期（50 ms）太短，淡入本身就是宽带瞬态：朴素 DFT 实测，20 Hz 起扫、1 s 时长时
//! 10 Hz 处的能量只比带内平均功率低 14 dB（5 s 时 21 dB），「带限」名不副实。所以带限通道的
//! fade 按带内最低频率的 BAND_FADE_CYCLES = 5 个周期加长（20 Hz -> 250 ms），同一口径下
//! 10 Hz 处低 48 dB（见 tests::banded_sweep_render_is_really_band_limited）。实际用的 fade
//! 逐 capture 写进回执，绝不假装还是 10 ms。
//!
//! 代价 / 边界：daemon 侧必须按 captures[i].sweep 的**实际**值构造自己的分析/反卷积
//! stimulus，否则带限通道的 start/end/fade 会与真实播放不一致；fade 加长让带限通道最开始的
//! 几个低频周期被淡入（对低音炮正是最小重放的 20–23 Hz 那一小段）。参数校验按
//! (0, MAX_BAND_HZ = 24000] Hz 收，而 SweepStimulus 自己还要求
//! 20 Hz <= low < high <= min(20000, fs/2-1)：超出后者时 build_sweep 以 E_MEASURE_USAGE
//! 明确报「sweep config rejected: stimulus.*」，不静默夹紧。fade 因扫频太短（不足 4 个周期）
//! 被截短时，回执 warnings 会点名说明带外抑制只做到一部分。
//!
//! # 质量门（如实标注，不做假）
//!
//! 本子命令是「测量只录」：不做 IR 提取、不做 SNR/削波/onset 质量门、不做电平校准（白噪声
//! PID）、不清洗采集。回执与 JSON 里写 quality_gate.performed=false 并给出原因——daemon 的
//! measure-only job 本来也只录不算（它自己的 report 也写 verdict=null）。这里绝不写 PASS。
//!
//! # 代价 / 边界
//!
//! - 真实路径需要 Linux + ALSA（arecord/aplay 在 PATH 里）；Windows 上会如实失败
//!   （E_MEASURE_DEVICE），不会退化成假测量。
//! - 采样率只支持 48000/96000（SweepConfig 的运行时口径 + S24_3LE 设备宽度）；UMIK-1 只支持
//!   48 kHz，选 96 kHz 时采集侧会由设备自己拒绝，错误原样上报。
//! - 独占由「daemon 先停 rt-host + 直接打开 hw: 设备」保证；若把设备名配成 default/plughw:
//!   这类 dmix/插件名，排他性就不由本进程保证。JSON 的 warnings 会点出来。
//! - 一次测量一个通道一次会话（与 rt-host 的既有口径一致：多通道同会话会让稳健噪声底把后一路
//!   扫频当噪声）。
//!
//! # 违背信号
//!
//! - 回执里出现没有真实采集字节支撑的 sha256/frames；fake 结果被标成真设备测量；
//! - worker 开始自己算 IR / 质量门 / 求解（那是 daemon 离线侧的工作，D-038）；
//! - 为了「让校准页能点」而静默降级成 synthesized 数据或吞掉设备错误。

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use khaen_calibration::job::{sha256_hex, CancelToken};
use khaen_calibration::stage_backend::{
    encode_wav_pcm24_interleaved, AudioCaptureResult, AudioSessionRequest, FakeEngine,
    FakeEngineConfig, SessionPlayback, StageAudioEngine, StageDeviceConfig, StageError,
    StageMeasurementMode, TimelinePlaybackSource, ToolsEngine,
};
use khaen_calibration::sweep::{
    SweepConfig, SweepOutput, SweepPlayer, SweepStimulus, ACOUSTIC_REPEAT_GAP_SECONDS,
    DEFAULT_FADE_MS,
};

use crate::json::{obj, Json};

// ---------------------------------------------------------------------------
// 契约常量（必须与 daemon 那侧逐字一致；改一处就要同时改两边）
// ---------------------------------------------------------------------------

/// 工具回执文件名（daemon 只认这个文件；与 measure_tool::TOOL_RECEIPT_FILE 同一口径）。
pub const TOOL_RECEIPT_FILE: &str = "tool-receipt.json";
/// 工具回执 schema（daemon 的 parse_tool_receipt 会逐字比对这个字符串）。
pub const TOOL_RECEIPT_SCHEMA: &str = "khaen-measure-tool-receipt/v1";
/// 采集 WAV 的目录名（measurement 目录内；daemon 记录 artifact 时带上这一段）。
pub const CAPTURE_DIR: &str = "capture";
/// 本子命令 stdout 单行 JSON 的 schema（daemon 不解析 stdout，只给人看/排障）。
pub const WORKER_RESULT_SCHEMA: &str = "khaen-measure-worker-result/v1";
/// 回执里的工具名（非空字符串；daemon 只要求非空）。
pub const TOOL_NAME: &str = "khaen-measure";

/// 缺省采样率（Hz；UMIK-1 与 rt-host 运行时都是 48 kHz）。
pub const DEFAULT_SAMPLE_RATE_HZ: u32 = 48_000;
/// 本子命令支持的采样率（SweepConfig / stage 设备口径；192 kHz 一律拒绝）。
pub const SUPPORTED_SAMPLE_RATES_HZ: [u32; 2] = [48_000, 96_000];
/// 缺省驱动电平（dBFS；T2/T4 声学扫频口径 ACOUSTIC_LEVEL_DBFS）。
pub const DEFAULT_LEVEL_DBFS: f64 = -30.0;
/// 允许的驱动电平下限（dBFS；与 daemon 服务层的 RT_HOST_MIN_LEVEL_DBFS 一致）。
pub const MIN_LEVEL_DBFS: f64 = -60.0;
/// 允许的驱动电平上限（dBFS；与 daemon 服务层的 RT_HOST_MAX_LEVEL_DBFS 一致）。
pub const MAX_LEVEL_DBFS: f64 = -1.0;
/// 缺省单遍扫频时长（秒；rt-host 校准口径 SWEEP_SECONDS=5.0）。
pub const DEFAULT_SWEEP_SECONDS: f64 = 5.0;
/// 缺省重复遍数（T61/T62 声学口径 3 遍：时钟 ppm 需要多遍）。
pub const DEFAULT_REPEATS: u32 = 3;
/// 缺省扫频前静音（秒；旧 cal_control 预延迟 1.5 s）。
pub const DEFAULT_PRE_SECONDS: f64 = 1.5;
/// 缺省扫频后静音（秒）。
pub const DEFAULT_POST_SECONDS: f64 = 1.5;
/// 扫频频率下界（Hz）。
pub const SWEEP_START_HZ: f64 = 20.0;
/// 扫频频率上界（Hz）。
pub const SWEEP_END_HZ: f64 = 20_000.0;
/// --channel-band 允许的频段上界（Hz；48 kHz S24_3LE 测量路径的奈奎斯特）。
pub const MAX_BAND_HZ: f64 = 24_000.0;
/// 带限通道的 fade 至少覆盖带内最低频率的这么多周期（见 MeasureConfig::effective_fade_ms）。
pub const BAND_FADE_CYCLES: f64 = 5.0;
/// 带限通道的 fade 上限（ms；SweepStimulus 校验 fade_ms ∈ 0.01..=500）。
pub const MAX_BAND_FADE_MS: f64 = 500.0;
/// ALSA period 帧数（与 rt-host 运行时 BLOCK_SIZES 口径一致）。
pub const DEFAULT_BLOCK_FRAMES: u16 = 128;
/// ALSA buffer 帧数（period 的 4 倍）。
pub const DEFAULT_BUFFER_FRAMES: u32 = 512;
/// 采集先起后等待的 settle（ms；板端实测建议 >=1000）。
pub const DEFAULT_SETTLE_MS: u64 = 1_200;
/// 会话超时裕量（ms；真实设备在 aplay drain 上可能比名义时长慢很多）。
pub const SESSION_TIMEOUT_MARGIN_MS: u64 = 30_000;
/// 缺省播放设备：**与 rt-host 一致**（KHAEN_ALSA_DEVICE 的默认值，见 crates/rt-host/src/main.rs）。
pub const DEFAULT_PLAYBACK_DEVICE: &str = "default";
/// 缺省采集设备：**与 rt-host 校准一致**（KHAEN_UMIK_DEVICE 的默认值，见
/// crates/rt-host/src/control/cal/mod.rs）。
pub const DEFAULT_CAPTURE_DEVICE: &str = "hw:0,0";
/// 缺省采集读块通道数（rt-host 校准的 KHAEN_CAL_CAPTURE_CHANNELS 默认 2）。
pub const DEFAULT_CAPTURE_CHANNELS: u16 = 2;
/// 缺省播放通道数（rt-host 的 KHAEN_OUTPUT_CHANNELS / KHAEN_CHANNELS 默认 2）。
pub const DEFAULT_PLAYBACK_CHANNELS: u16 = 2;
/// 采集设备宽度上限：真实接口（如 MOTU UltraLite-mk5）固定 20 通道采集。
/// 落盘给 daemon 的 WAV 仍须 ≤8 声道（parse_wav_header 只接受 1..=8），
/// 因此宽度 >8 时必须在 `KHAEN_CAL_CAPTURE_CHANNEL` 选定单声道输入（见 write_capture）。
pub const MAX_CAPTURE_CHANNELS: u16 = 20;
/// 运行期允许的最大播放通道数（khaen_core::rt::MAX_OUTPUT_CHANNELS；本 crate 不直接依赖 core）。
pub const MAX_PLAYBACK_CHANNELS: u16 = 22;
/// 稳定错误码：argv 用法/配置错误。
pub const E_MEASURE_USAGE: &str = "E_MEASURE_USAGE";
/// 稳定错误码：缺少 --audible 可闻授权——拒绝出声。
pub const E_MEASURE_AUTHORIZATION: &str = "E_MEASURE_AUTHORIZATION";
/// 稳定错误码：--output-dir 不存在或不是目录（daemon 负责创建，worker 不自己造工程目录）。
pub const E_MEASURE_OUTPUT_DIR: &str = "E_MEASURE_OUTPUT_DIR";
/// 稳定错误码：输出目录不可写（建不了 capture/ 或写不了 WAV/回执）。
pub const E_MEASURE_OUTPUT_NOT_WRITABLE: &str = "E_MEASURE_OUTPUT_NOT_WRITABLE";
/// 稳定错误码：通道越界/重复，或播放宽度覆盖不了要测的通道。
pub const E_MEASURE_CHANNEL: &str = "E_MEASURE_CHANNEL";
/// 稳定错误码：设备/会话失败（开不了设备、播放失败、采集失败、超时）。
pub const E_MEASURE_DEVICE: &str = "E_MEASURE_DEVICE";
/// 稳定错误码：采集覆盖不了扫频时间轴（不伪造、不补齐）。
pub const E_MEASURE_CAPTURE_INCOMPLETE: &str = "E_MEASURE_CAPTURE_INCOMPLETE";
/// 稳定错误码：回执写不出来/写不完整。
pub const E_MEASURE_RECEIPT: &str = "E_MEASURE_RECEIPT";

/// 用法文本（khaen-measure measure --help 打印这一段）。
pub const USAGE: &str = "khaen-measure measure —— daemon 的真实测量 worker（测量只录，独占声卡）

用法:
  khaen-measure measure --project ID --output-dir DIR --audible [选项]

必填:
  --project ID         工程 id（写进回执；daemon 用它在 projects/<id>/measurement 下落盘）
  --output-dir DIR     测量输出目录（daemon 已创建；worker 只往里写，不自己造工程目录）
  --audible            可闻扫频授权（P08）。没有它就拒绝出声，退出码 3

测量选项:
  --channels 0,2       要测的播放通道（缺省 0；每个通道一次独立会话）
  --level-dbfs -30     驱动电平（dBFS；允许 -60..=-1）；未在 --channel-level-dbfs 里列出的通道用它
  --channel-level-dbfs CH:DB
                       给单个通道单独驱动电平（可重复：--channel-level-dbfs 7:-47 --channel-level-dbfs 0:-40；
                       允许 -60..=-1；同一通道给两次以最后一次为准并在 stderr 提示）
  --channel-band CH:LOW-HIGH
                       给单个通道限定扫频频段（Hz；可重复：--channel-band 7:20-200；要求 0 < LOW < HIGH <= 24000；
                       同一通道给两次以最后一次为准并在 stderr 提示；未列出的通道仍走 20 Hz–20 kHz、带限通道的 fade 按频段加长）
  --sample-rate-hz 48000  采样率（只支持 48000/96000）
  --sweep-seconds 5.0  单遍扫频时长（秒）
  --repeats 3          每通道重复遍数（1..=10）
  --pre-seconds 1.5    扫频前静音（秒）
  --post-seconds 1.5   扫频后静音（秒）

设备选项（缺省与 rt-host 当前用的那对一致）:
  --playback-device DEV  播放设备（缺省 $KHAEN_ALSA_DEVICE，再缺省 default）
  --capture-device DEV   采集设备（缺省 $KHAEN_UMIK_DEVICE，再缺省 hw:0,0）
  --playback-channels N  播放宽度（缺省 $KHAEN_OUTPUT_CHANNELS / $KHAEN_CHANNELS，再缺省 2）
  --capture-channels N   采集读块通道数（缺省 $KHAEN_CAL_CAPTURE_CHANNELS，再缺省 2）
  --backend alsa|fake    alsa = 真设备（默认）；fake = 合成采集，只给单测用（回执标 simulated）

输出:
  --json                stdout 只输出一行 JSON 结果（其余日志走 stderr）

退出码: 0 成功 / 2 用法或配置错误 / 3 缺少 --audible 授权 / 4 设备或运行错误
";

// ---------------------------------------------------------------------------
// 结果/错误
// ---------------------------------------------------------------------------

/// 测量后端。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeasureBackend {
    /// 真实 ALSA 设备（arecord + aplay，独占 hw: 设备）。
    Alsa,
    /// 合成采集（测试用；回执标 simulated:true）。
    Fake,
}

impl MeasureBackend {
    /// 机器名（回执/JSON 用）。
    pub const fn as_str(self) -> &'static str {
        match self {
            MeasureBackend::Alsa => "alsa",
            MeasureBackend::Fake => "fake",
        }
    }

    /// 是否是「不碰设备的合成结果」（回执必须如实标注）。
    pub const fn is_simulated(self) -> bool {
        matches!(self, MeasureBackend::Fake)
    }

    /// 解析 --backend / KHAEN_MEASURE_BACKEND 的取值（未知值返回 None，调用方 fail-closed）。
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "alsa" => Some(MeasureBackend::Alsa),
            "fake" => Some(MeasureBackend::Fake),
            _ => None,
        }
    }
}

/// 一次 worker 失败：稳定码 + 人读原因 + 退出码（daemon 只看退出码，原因进 job error）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeasureError {
    /// 稳定错误码（E_MEASURE_*）。
    pub code: &'static str,
    /// 人读原因（英文：它会原样进 daemon 的 job error）。
    pub message: String,
    /// 进程退出码（0 不会出现在这里）。
    pub exit_code: u8,
}

impl MeasureError {
    fn new(code: &'static str, message: impl Into<String>, exit_code: u8) -> Self {
        MeasureError {
            code,
            message: message.into(),
            exit_code,
        }
    }

    /// 用法/配置错误（退出码 2）。
    pub fn usage(message: impl Into<String>) -> Self {
        Self::new(E_MEASURE_USAGE, message, 2)
    }

    /// 缺少可闻授权（退出码 3，与 gate 的「被闸门拒绝」同一语义）。
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(E_MEASURE_AUTHORIZATION, message, 3)
    }

    /// 输出目录不存在/不是目录（退出码 2）。
    pub fn output_dir(message: impl Into<String>) -> Self {
        Self::new(E_MEASURE_OUTPUT_DIR, message, 2)
    }

    /// 输出目录不可写（退出码 2）。
    pub fn not_writable(message: impl Into<String>) -> Self {
        Self::new(E_MEASURE_OUTPUT_NOT_WRITABLE, message, 2)
    }

    /// 通道配置错误（退出码 2）。
    pub fn channel(message: impl Into<String>) -> Self {
        Self::new(E_MEASURE_CHANNEL, message, 2)
    }

    /// 设备/会话错误（退出码 4）。
    pub fn device(message: impl Into<String>) -> Self {
        Self::new(E_MEASURE_DEVICE, message, 4)
    }

    /// 采集不完整（退出码 4）。
    pub fn incomplete(message: impl Into<String>) -> Self {
        Self::new(E_MEASURE_CAPTURE_INCOMPLETE, message, 4)
    }

    /// 回执写失败（退出码 4）。
    pub fn receipt(message: impl Into<String>) -> Self {
        Self::new(E_MEASURE_RECEIPT, message, 4)
    }

    /// stdout/日志用的单行 JSON（--json 失败时 stdout 也只留这一行）。
    pub fn to_json(&self) -> Json {
        obj(vec![
            ("schema", Json::s(WORKER_RESULT_SCHEMA)),
            ("ok", Json::Bool(false)),
            (
                "error",
                obj(vec![
                    ("code", Json::s(self.code)),
                    ("message", Json::s(self.message.clone())),
                    ("exit_code", uint(u64::from(self.exit_code))),
                ]),
            ),
        ])
    }
}

impl fmt::Display for MeasureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for MeasureError {}

// ---------------------------------------------------------------------------
// 逐通道驱动电平（T370b）：参数、来源与回执元素
// ---------------------------------------------------------------------------

/// 一条 --channel-level-dbfs：某个播放通道的驱动电平覆盖。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChannelLevel {
    /// 播放通道（0 起）。
    pub channel: u32,
    /// 该通道的驱动电平（dBFS；已校验在 [MIN_LEVEL_DBFS, MAX_LEVEL_DBFS] 内）。
    pub level_dbfs: f64,
}

/// 有效驱动电平的来源（回执 levels[].origin 的取值，字符串稳定）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LevelOrigin {
    /// 显式 --channel-level-dbfs 给这个通道的。
    ChannelArg,
    /// 回落到全局电平：--level-dbfs（没给就是 DEFAULT_LEVEL_DBFS）。含没给 --level-dbfs 的情况。
    Default,
}

impl LevelOrigin {
    /// 机器名（回执/JSON/日志用；改这两个字符串就是改回执契约）。
    pub const fn as_str(self) -> &'static str {
        match self {
            LevelOrigin::ChannelArg => "channel-arg",
            LevelOrigin::Default => "default",
        }
    }
}

/// 回执 levels 的一个元素：本次**实际测量的**那个通道用了多少电平、来自哪里。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChannelLevelEntry {
    /// 播放通道。
    pub channel: u32,
    /// 该通道的有效驱动电平（dBFS）。
    pub level_dbfs: f64,
    /// 来源（--channel-level-dbfs 还是全局 --level-dbfs/缺省）。
    pub origin: LevelOrigin,
}

// ---------------------------------------------------------------------------
// 逐通道带限扫频（T369）：参数、来源与「该通道实际用的 stimulus」
// ---------------------------------------------------------------------------

/// 一条 --channel-band：某个播放通道的扫频频率范围覆盖。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChannelBand {
    /// 播放通道（0 起）。
    pub channel: u32,
    /// 频段下界（Hz；已校验 0 < low_hz < high_hz）。
    pub low_hz: f64,
    /// 频段上界（Hz；已校验 high_hz <= MAX_BAND_HZ）。
    pub high_hz: f64,
}

/// 有效频段的来源（日志口径的取值，字符串稳定）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BandOrigin {
    /// 显式 --channel-band 给这个通道的。
    ChannelArg,
    /// 回落到全局口径：SWEEP_START_HZ..SWEEP_END_HZ（20 Hz–20 kHz）。含没给 --channel-band 的情况。
    Default,
}

impl BandOrigin {
    /// 机器名（日志用；改这个字符串就是改口径）。
    pub const fn as_str(self) -> &'static str {
        match self {
            BandOrigin::ChannelArg => "channel-arg",
            BandOrigin::Default => "default",
        }
    }
}

/// 该通道**实际**播放的扫频参数（回执 captures[i].sweep；T369）。
///
/// 字段名与根键 sweep 逐字一致；根键是全局/缺省口径，这里是被 --channel-band
/// （以及由频段决定的 fade）改写之后的实际值，播放与回执共用同一个入口
/// [MeasureConfig::effective_sweep]。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CaptureSweep {
    /// 频率下界（Hz）。
    pub start_hz: f64,
    /// 频率上界（Hz）。
    pub end_hz: f64,
    /// 单遍扫频时长（秒）。
    pub seconds: f64,
    /// fade 时长（ms）。
    pub fade_ms: f64,
    /// 重复遍数。
    pub repeats: u32,
    /// 遍间静音（秒）。
    pub repeat_gap_seconds: f64,
    /// 扫频前静音（秒）。
    pub pre_seconds: f64,
    /// 扫频后静音（秒）。
    pub post_seconds: f64,
}

// ---------------------------------------------------------------------------
// argv（纯解析，不读环境）+ 解析出的配置（注入环境默认值）
// ---------------------------------------------------------------------------

/// measure 的原始 argv（未套用环境默认值；可纯测试）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MeasureArgs {
    project: Option<String>,
    output_dir: Option<String>,
    channels: Option<Vec<u32>>,
    level_dbfs: Option<f64>,
    /// --channel-level-dbfs（可重复；同一通道给两次时后者覆盖前者，只留一条）。
    channel_levels: Vec<ChannelLevel>,
    /// 同一通道给了两次时的提示：不许静默（cmd 打到 stderr，同时进回执 warnings）。
    channel_level_notes: Vec<String>,
    /// --channel-band（可重复；同一通道给两次时后者覆盖前者，只留一条）。
    channel_bands: Vec<ChannelBand>,
    /// 同一通道的频段给了两次时的提示：不许静默（cmd 打到 stderr，同时进回执 warnings）。
    channel_band_notes: Vec<String>,
    sample_rate_hz: Option<u32>,
    sweep_seconds: Option<f64>,
    repeats: Option<u32>,
    pre_seconds: Option<f64>,
    post_seconds: Option<f64>,
    playback_device: Option<String>,
    capture_device: Option<String>,
    playback_channels: Option<u16>,
    capture_channels: Option<u16>,
    backend: Option<String>,
    audible: bool,
    json: bool,
    help: bool,
}

impl MeasureArgs {
    /// 是否请求了 --help。
    pub fn help_requested(&self) -> bool {
        self.help
    }
}

/// 环境里给 worker 的缺省值（生产上就是 rt-host 那套变量；测试可直接构造）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MeasureEnv {
    /// KHAEN_ALSA_DEVICE（rt-host 播放设备）。
    pub playback_device: Option<String>,
    /// KHAEN_UMIK_DEVICE（rt-host 校准采集设备）。
    pub capture_device: Option<String>,
    /// KHAEN_CAL_CAPTURE_CHANNELS（rt-host 校准采集宽度）。
    pub capture_channels: Option<u16>,
    /// KHAEN_OUTPUT_CHANNELS / KHAEN_CHANNELS（rt-host 播放宽度）。
    pub playback_channels: Option<u16>,
    /// KHAEN_MEASURE_BACKEND（alsa/fake；未设为 alsa）。
    pub backend: Option<String>,
}

impl MeasureEnv {
    /// 从进程环境读一次（空值视为未设置）。
    pub fn from_process() -> Self {
        MeasureEnv {
            playback_device: env_text("KHAEN_ALSA_DEVICE"),
            capture_device: env_text("KHAEN_UMIK_DEVICE"),
            capture_channels: env_u16("KHAEN_CAL_CAPTURE_CHANNELS"),
            playback_channels: env_u16("KHAEN_OUTPUT_CHANNELS")
                .or_else(|| env_u16("KHAEN_CHANNELS")),
            backend: env_text("KHAEN_MEASURE_BACKEND"),
        }
    }
}

fn env_text(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn env_u16(key: &str) -> Option<u16> {
    env_text(key).and_then(|value| value.parse::<u16>().ok())
}

/// 解析完成、可直接执行的测量配置。
#[derive(Debug, Clone, PartialEq)]
pub struct MeasureConfig {
    /// 工程 id（回执用）。
    pub project: String,
    /// 输出目录（daemon 已创建）。
    pub output_dir: PathBuf,
    /// 要测的播放通道（顺序即会话顺序）。
    pub channels: Vec<u32>,
    /// 全局驱动电平（dBFS）：没被 --channel-level-dbfs 覆盖的通道都用它（回执根键 level_dbfs 同值）。
    pub level_dbfs: f64,
    /// 逐通道驱动电平覆盖（--channel-level-dbfs；只对列出的通道生效）。
    pub channel_levels: Vec<ChannelLevel>,
    /// 参数期的非致命提示（同名重复覆盖、给了不测的通道）：进回执 warnings，不许静默。
    pub channel_level_notes: Vec<String>,
    /// 逐通道频段覆盖（--channel-band；只对列出的通道生效）。
    pub channel_bands: Vec<ChannelBand>,
    /// 频段参数期的非致命提示（同名重复覆盖、给了不测的通道、fade 被截短）：进回执 warnings。
    pub channel_band_notes: Vec<String>,
    /// 采样率（Hz）。
    pub sample_rate_hz: u32,
    /// 单遍扫频时长（秒）。
    pub sweep_seconds: f64,
    /// 重复遍数。
    pub repeats: u32,
    /// 扫频前静音（秒）。
    pub pre_seconds: f64,
    /// 扫频后静音（秒）。
    pub post_seconds: f64,
    /// 播放设备（ALSA 名）。
    pub playback_device: String,
    /// 采集设备（ALSA 名）。
    pub capture_device: String,
    /// 播放设备宽度。
    pub playback_channels: u16,
    /// 采集读块通道数。
    pub capture_channels: u16,
    /// 后端（真实 / 合成）。
    pub backend: MeasureBackend,
    /// --json：stdout 只留一行 JSON。
    pub json: bool,
}

impl MeasureConfig {
    /// 该通道的逐通道覆盖（None = 回落到全局电平）。
    pub fn channel_level(&self, channel: u32) -> Option<f64> {
        self.channel_levels
            .iter()
            .find(|entry| entry.channel == channel)
            .map(|entry| entry.level_dbfs)
    }

    /// 该通道的有效驱动电平：--channel-level-dbfs 优先，否则 --level-dbfs（缺省 DEFAULT_LEVEL_DBFS）。
    ///
    /// 播放（build_sweep）与回执（levels）必须走这一个函数，不许两处各算一遍。
    pub fn effective_level_dbfs(&self, channel: u32) -> f64 {
        self.channel_level(channel).unwrap_or(self.level_dbfs)
    }

    /// 该通道有效电平的来源（回执 levels[].origin）。
    pub fn level_origin(&self, channel: u32) -> LevelOrigin {
        if self.channel_level(channel).is_some() {
            LevelOrigin::ChannelArg
        } else {
            LevelOrigin::Default
        }
    }

    /// 本次**实际测量的**每个通道各自的有效电平（回执 levels；顺序 = channels 顺序）。
    pub fn channel_level_entries(&self) -> Vec<ChannelLevelEntry> {
        self.channels
            .iter()
            .map(|channel| ChannelLevelEntry {
                channel: *channel,
                level_dbfs: self.effective_level_dbfs(*channel),
                origin: self.level_origin(*channel),
            })
            .collect()
    }

    /// 该通道的频段覆盖（None = 回落到全局口径 20 Hz–20 kHz）。
    pub fn channel_band(&self, channel: u32) -> Option<(f64, f64)> {
        self.channel_bands
            .iter()
            .find(|entry| entry.channel == channel)
            .map(|entry| (entry.low_hz, entry.high_hz))
    }

    /// 该通道的有效频段（Hz）：--channel-band 优先，否则 SWEEP_START_HZ..SWEEP_END_HZ。
    ///
    /// 播放（build_sweep）与回执（captures[].sweep）必须走这一个函数，不许两处各算一遍。
    pub fn effective_band(&self, channel: u32) -> (f64, f64) {
        self.channel_band(channel)
            .unwrap_or((SWEEP_START_HZ, SWEEP_END_HZ))
    }

    /// 该通道有效频段的来源（日志用）。
    pub fn band_origin(&self, channel: u32) -> BandOrigin {
        if self.channel_band(channel).is_some() {
            BandOrigin::ChannelArg
        } else {
            BandOrigin::Default
        }
    }

    /// 该通道实际用的 fade（ms）：未列出的通道 = DEFAULT_FADE_MS；带限通道按频段加长。
    ///
    /// 为什么带限通道不能继续用 10 ms：fade 相对带内最低频率的一个周期太短时，淡入本身就是
    /// 宽带瞬态。2026-12-14 用朴素 DFT 量到：20 Hz 起扫、1 s 时长、10 ms fade 时 10 Hz 处的
    /// 能量只比带内平均功率低 14 dB（5 s 时 21 dB）——「带限」名不副实。按 5 个周期加长
    /// （20 Hz -> 250 ms）后同一口径下 10 Hz 处低 48 dB。
    pub fn effective_fade_ms(&self, channel: u32) -> f64 {
        match self.channel_band(channel) {
            None => DEFAULT_FADE_MS,
            Some((low_hz, _)) => band_fade_ms(low_hz, self.sweep_seconds),
        }
    }

    /// 该通道**实际**播放的扫频参数（回执 captures[i].sweep 与 build_sweep 共用这一个入口）。
    pub fn effective_sweep(&self, channel: u32) -> CaptureSweep {
        let (start_hz, end_hz) = self.effective_band(channel);
        CaptureSweep {
            start_hz,
            end_hz,
            seconds: self.sweep_seconds,
            fade_ms: self.effective_fade_ms(channel),
            repeats: self.repeats,
            repeat_gap_seconds: ACOUSTIC_REPEAT_GAP_SECONDS,
            pre_seconds: self.pre_seconds,
            post_seconds: self.post_seconds,
        }
    }
}

/// 带限通道实际用的 fade（ms）：至少 DEFAULT_FADE_MS，并按带内最低频率的
/// BAND_FADE_CYCLES 个周期加长；受 MAX_BAND_FADE_MS 与扫频时长的 1/4 两道上限约束。
fn band_fade_ms(low_hz: f64, sweep_seconds: f64) -> f64 {
    if !low_hz.is_finite() || low_hz <= 0.0 {
        return DEFAULT_FADE_MS;
    }
    let needed_ms = BAND_FADE_CYCLES * 1_000.0 / low_hz;
    // 每端 fade 最多吃掉扫频时长的 1/4（SweepStimulus 校验要求两端 fade 之和 <= 扫频时长，
    // 这里再留一半余量，别让带限通道整条扫频都在淡入淡出），同时不超过 fade 的硬上限。
    let ceiling_ms = (sweep_seconds * 250.0).clamp(DEFAULT_FADE_MS, MAX_BAND_FADE_MS);
    needed_ms.clamp(DEFAULT_FADE_MS, ceiling_ms)
}

/// 解析 measure 之后的 argv（不含子命令名本身；纯函数，不读环境）。
pub fn parse_argv(args: &[String]) -> Result<MeasureArgs, MeasureError> {
    let mut parsed = MeasureArgs::default();
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "--audible" => {
                parsed.audible = true;
                index += 1;
            }
            "--json" => {
                parsed.json = true;
                index += 1;
            }
            "-h" | "--help" => {
                parsed.help = true;
                index += 1;
            }
            "--project" => {
                parsed.project = Some(next_value(args, &mut index, "--project")?);
            }
            "--output-dir" => {
                parsed.output_dir = Some(next_value(args, &mut index, "--output-dir")?);
            }
            "--channels" => {
                let text = next_value(args, &mut index, "--channels")?;
                parsed.channels = Some(parse_channels(&text)?);
            }
            "--level-dbfs" => {
                let text = next_value(args, &mut index, "--level-dbfs")?;
                parsed.level_dbfs = Some(parse_f64("--level-dbfs", &text)?);
            }
            "--channel-level-dbfs" => {
                let text = next_value(args, &mut index, "--channel-level-dbfs")?;
                let entry = parse_channel_level(&text)?;
                match parsed
                    .channel_levels
                    .iter_mut()
                    .find(|existing| existing.channel == entry.channel)
                {
                    None => parsed.channel_levels.push(entry),
                    // 后者覆盖前者，但必须留痕（回执 warnings + stderr）：静默吞掉会让人以为
                    // 第一个值生效，而实际播放用的是第二个。
                    Some(existing) => {
                        parsed.channel_level_notes.push(format!(
                            "--channel-level-dbfs {} given more than once: keeping {} dBFS (the last value); the earlier {} dBFS is dropped",
                            entry.channel, entry.level_dbfs, existing.level_dbfs
                        ));
                        *existing = entry;
                    }
                }
            }
            "--channel-band" => {
                let text = next_value(args, &mut index, "--channel-band")?;
                let entry = parse_channel_band(&text)?;
                match parsed
                    .channel_bands
                    .iter_mut()
                    .find(|existing| existing.channel == entry.channel)
                {
                    None => parsed.channel_bands.push(entry),
                    // 后者覆盖前者，但必须留痕（回执 warnings + stderr）：静默吞掉会让人以为
                    // 第一个频段生效，而实际播放用的是第二个。
                    Some(existing) => {
                        parsed.channel_band_notes.push(format!(
                            "--channel-band {} given more than once: keeping {}..{} Hz (the last value); the earlier {}..{} Hz is dropped",
                            entry.channel, entry.low_hz, entry.high_hz, existing.low_hz, existing.high_hz
                        ));
                        *existing = entry;
                    }
                }
            }
            "--sample-rate-hz" => {
                let text = next_value(args, &mut index, "--sample-rate-hz")?;
                parsed.sample_rate_hz = Some(parse_u32("--sample-rate-hz", &text)?);
            }
            "--sweep-seconds" => {
                let text = next_value(args, &mut index, "--sweep-seconds")?;
                parsed.sweep_seconds = Some(parse_f64("--sweep-seconds", &text)?);
            }
            "--repeats" => {
                let text = next_value(args, &mut index, "--repeats")?;
                parsed.repeats = Some(parse_u32("--repeats", &text)?);
            }
            "--pre-seconds" => {
                let text = next_value(args, &mut index, "--pre-seconds")?;
                parsed.pre_seconds = Some(parse_f64("--pre-seconds", &text)?);
            }
            "--post-seconds" => {
                let text = next_value(args, &mut index, "--post-seconds")?;
                parsed.post_seconds = Some(parse_f64("--post-seconds", &text)?);
            }
            "--playback-device" => {
                parsed.playback_device = Some(next_value(args, &mut index, "--playback-device")?);
            }
            "--capture-device" => {
                parsed.capture_device = Some(next_value(args, &mut index, "--capture-device")?);
            }
            "--playback-channels" => {
                let text = next_value(args, &mut index, "--playback-channels")?;
                parsed.playback_channels = Some(parse_u16("--playback-channels", &text)?);
            }
            "--capture-channels" => {
                let text = next_value(args, &mut index, "--capture-channels")?;
                parsed.capture_channels = Some(parse_u16("--capture-channels", &text)?);
            }
            "--backend" => {
                parsed.backend = Some(next_value(args, &mut index, "--backend")?);
            }
            other => {
                return Err(MeasureError::usage(format!(
                    "unknown argument {other:?} (usage: khaen-measure measure --help)"
                )))
            }
        }
    }
    Ok(parsed)
}

fn next_value(args: &[String], index: &mut usize, name: &str) -> Result<String, MeasureError> {
    let value = args.get(*index + 1).ok_or_else(|| {
        MeasureError::usage(format!(
            "option {name} needs a value (usage: khaen-measure measure --help)"
        ))
    })?;
    *index += 2;
    Ok(value.clone())
}

fn parse_channels(text: &str) -> Result<Vec<u32>, MeasureError> {
    let mut channels: Vec<u32> = Vec::new();
    for item in text.split(',') {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let channel = item.parse::<u32>().map_err(|_| {
            MeasureError::channel(format!("--channels has a non-integer entry {item:?}"))
        })?;
        if channels.contains(&channel) {
            return Err(MeasureError::channel(format!(
                "--channels lists channel {channel} twice: a channel gets exactly one capture"
            )));
        }
        channels.push(channel);
    }
    if channels.is_empty() {
        return Err(MeasureError::channel(
            "--channels is empty: name at least one channel (for example --channels 0)",
        ));
    }
    Ok(channels)
}

/// 解析一条 `--channel-level-dbfs <ch>:<db>`（T370b）。
///
/// 错误码按「这一半是谁的口径」分：通道那半沿用 --channels 的稳定码 E_MEASURE_CHANNEL
/// （非整数 / 越界都算通道错），电平那半沿用 --level-dbfs 的稳定码 E_MEASURE_USAGE
/// （不是数字 / 越界都是用法错）。两者退出码都是 2，错误信息一律点名 --channel-level-dbfs。
fn parse_channel_level(text: &str) -> Result<ChannelLevel, MeasureError> {
    let entry_text = text.trim();
    let Some((channel_text, level_text)) = entry_text.split_once(':') else {
        return Err(MeasureError::usage(format!(
            "--channel-level-dbfs needs <channel>:<db>, got {entry_text:?} (for example --channel-level-dbfs 7:-47)"
        )));
    };
    let channel = channel_text.trim().parse::<u32>().map_err(|_| {
        MeasureError::channel(format!(
            "--channel-level-dbfs has a non-integer channel {:?} in {entry_text:?}",
            channel_text.trim()
        ))
    })?;
    if channel >= u32::from(MAX_PLAYBACK_CHANNELS) {
        return Err(MeasureError::channel(format!(
            "--channel-level-dbfs names channel {channel}, which is outside 0..{MAX_PLAYBACK_CHANNELS}"
        )));
    }
    let level_text = level_text.trim();
    let level_dbfs = level_text.parse::<f64>().map_err(|_| {
        MeasureError::usage(format!(
            "--channel-level-dbfs level {level_text:?} for channel {channel} is not a number"
        ))
    })?;
    // "nan"/"inf" 能被 f64::from_str 吃下去，所以必须查 is_finite（与 --level-dbfs 同口径）。
    if !level_dbfs.is_finite() || !(MIN_LEVEL_DBFS..=MAX_LEVEL_DBFS).contains(&level_dbfs) {
        return Err(MeasureError::usage(format!(
            "--channel-level-dbfs {level_dbfs} for channel {channel} is outside [{MIN_LEVEL_DBFS}, {MAX_LEVEL_DBFS}] dBFS"
        )));
    }
    Ok(ChannelLevel {
        channel,
        level_dbfs,
    })
}

/// 解析一条 `--channel-band <ch>:<low_hz>-<high_hz>`（T369）。
///
/// 错误码按「这一半是谁的口径」分：通道那半沿用 --channels 的稳定码 E_MEASURE_CHANNEL
/// （非整数 / 越界都算通道错），频率那半沿用扫频范围（SWEEP_START_HZ/SWEEP_END_HZ 的缺省
/// 口径）的稳定码 E_MEASURE_USAGE（不是数字 / 不是有限值 / 越界 / low >= high 都是用法错）。
/// 两者退出码都是 2，错误信息一律点名 --channel-band。
fn parse_channel_band(text: &str) -> Result<ChannelBand, MeasureError> {
    let entry_text = text.trim();
    let Some((channel_text, band_text)) = entry_text.split_once(':') else {
        return Err(MeasureError::usage(format!(
            "--channel-band needs <channel>:<low_hz>-<high_hz>, got {entry_text:?} (for example --channel-band 7:20-200)"
        )));
    };
    let channel = channel_text.trim().parse::<u32>().map_err(|_| {
        MeasureError::channel(format!(
            "--channel-band has a non-integer channel {:?} in {entry_text:?}",
            channel_text.trim()
        ))
    })?;
    if channel >= u32::from(MAX_PLAYBACK_CHANNELS) {
        return Err(MeasureError::channel(format!(
            "--channel-band names channel {channel}, which is outside 0..{MAX_PLAYBACK_CHANNELS}"
        )));
    }
    let (low_hz, high_hz) = parse_band_edges(band_text.trim(), channel)?;
    // "nan"/"inf" 能被 f64::from_str 吃下去，所以必须查 is_finite（与 --level-dbfs 同口径）。
    for (edge, hz) in [("low", low_hz), ("high", high_hz)] {
        if !hz.is_finite() || hz <= 0.0 || hz > MAX_BAND_HZ {
            return Err(MeasureError::usage(format!(
                "--channel-band {edge} edge {hz} for channel {channel} is outside (0, {MAX_BAND_HZ}] Hz"
            )));
        }
    }
    if low_hz >= high_hz {
        return Err(MeasureError::usage(format!(
            "--channel-band needs low < high, got {low_hz} Hz >= {high_hz} Hz for channel {channel}"
        )));
    }
    Ok(ChannelBand {
        channel,
        low_hz,
        high_hz,
    })
}

/// 解析 `<low_hz>-<high_hz>`：逐个 '-' 位置试着切开，两边都能读成 f64 才算数
/// （这样 `-5-100` 这种负下界会落到「下界不在 (0, 24000]」而不是「格式错」）。
fn parse_band_edges(text: &str, channel: u32) -> Result<(f64, f64), MeasureError> {
    let mut saw_dash = false;
    for (index, character) in text.char_indices() {
        if character != '-' {
            continue;
        }
        saw_dash = true;
        let low = text[..index].trim().parse::<f64>();
        let high = text[index + 1..].trim().parse::<f64>();
        if let (Ok(low_hz), Ok(high_hz)) = (low, high) {
            return Ok((low_hz, high_hz));
        }
    }
    if saw_dash {
        return Err(MeasureError::usage(format!(
            "--channel-band band {text:?} for channel {channel} is not <low_hz>-<high_hz> (for example 20-200)"
        )));
    }
    Err(MeasureError::usage(format!(
        "--channel-band band {text:?} for channel {channel} needs <low_hz>-<high_hz>, got {text:?} (for example 20-200)"
    )))
}

fn parse_f64(name: &str, text: &str) -> Result<f64, MeasureError> {
    text.trim()
        .parse::<f64>()
        .map_err(|_| MeasureError::usage(format!("{name} needs a number, got {text:?}")))
}

fn parse_u32(name: &str, text: &str) -> Result<u32, MeasureError> {
    text.trim()
        .parse::<u32>()
        .map_err(|_| MeasureError::usage(format!("{name} needs an integer, got {text:?}")))
}

fn parse_u16(name: &str, text: &str) -> Result<u16, MeasureError> {
    text.trim()
        .parse::<u16>()
        .map_err(|_| MeasureError::usage(format!("{name} needs an integer, got {text:?}")))
}

/// 套用环境默认值并把 argv 解析成可执行配置（所有校验都在这里做完，之后再碰设备）。
pub fn resolve(args: &MeasureArgs, env: &MeasureEnv) -> Result<MeasureConfig, MeasureError> {
    if !args.audible {
        return Err(MeasureError::unauthorized(
            "measure plays an audible sweep and records the room: pass --audible to authorize it (P08; in production the daemon sets this flag after the user pressed start). Without it the worker refuses to make a sound",
        ));
    }
    let project = args
        .project
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| MeasureError::usage("measure requires --project <id>"))?;
    let output_dir = args
        .output_dir
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            MeasureError::usage(
                "measure requires --output-dir <dir>: the daemon creates <project>/measurement and the worker writes captured WAV files into it",
            )
        })?;
    let mut channels = args.channels.clone().unwrap_or_else(|| vec![0]);
    channels.sort_unstable();
    channels.dedup();
    let sample_rate_hz = args.sample_rate_hz.unwrap_or(DEFAULT_SAMPLE_RATE_HZ);
    if !SUPPORTED_SAMPLE_RATES_HZ.contains(&sample_rate_hz) {
        return Err(MeasureError::usage(format!(
            "--sample-rate-hz {sample_rate_hz} is not supported by the S24_3LE measurement path; expected one of {SUPPORTED_SAMPLE_RATES_HZ:?}"
        )));
    }
    let level_dbfs = args.level_dbfs.unwrap_or(DEFAULT_LEVEL_DBFS);
    if !level_dbfs.is_finite() || !(MIN_LEVEL_DBFS..=MAX_LEVEL_DBFS).contains(&level_dbfs) {
        return Err(MeasureError::usage(format!(
            "--level-dbfs {level_dbfs} is outside [{MIN_LEVEL_DBFS}, {MAX_LEVEL_DBFS}] dBFS"
        )));
    }
    // 逐通道电平（T370b）：参数的形状在 parse 期已校验，这里只做「和本次要测的通道对不对得上」。
    // 给了不测的通道不是错误（daemon 可能按整条输出布局给电平、只测其中几路），但也不许静默。
    let mut channel_level_notes = args.channel_level_notes.clone();
    for entry in &args.channel_levels {
        if !channels.contains(&entry.channel) {
            channel_level_notes.push(format!(
                "--channel-level-dbfs {} sets {} dBFS for a channel this run does not measure (channels: {channels:?}); the entry is ignored",
                entry.channel, entry.level_dbfs
            ));
        }
    }
    let sweep_seconds = args.sweep_seconds.unwrap_or(DEFAULT_SWEEP_SECONDS);
    if !sweep_seconds.is_finite() || !(0.05..=120.0).contains(&sweep_seconds) {
        return Err(MeasureError::usage(format!(
            "--sweep-seconds {sweep_seconds} is outside [0.05, 120]"
        )));
    }
    // 逐通道频段（T369）：参数形状在 parse 期已校验，这里只做「和本次要测的通道对不对得上」，
    // 以及 fade 被上限截短时如实留痕（截短 = 带外抑制做不到 40 dB，不许假装没这回事）。
    let mut channel_band_notes = args.channel_band_notes.clone();
    for entry in &args.channel_bands {
        if !channels.contains(&entry.channel) {
            channel_band_notes.push(format!(
                "--channel-band {} sets {}..{} Hz for a channel this run does not measure (channels: {channels:?}); the entry is ignored",
                entry.channel, entry.low_hz, entry.high_hz
            ));
            continue;
        }
        let fade_ms = band_fade_ms(entry.low_hz, sweep_seconds);
        let needed_ms = BAND_FADE_CYCLES * 1_000.0 / entry.low_hz;
        if fade_ms + 1e-9 < needed_ms {
            channel_band_notes.push(format!(
                "--channel-band {}:{}-{}: band-limiting the {} Hz edge needs a {needed_ms:.1} ms fade, but the fade is capped at {fade_ms:.1} ms (max {MAX_BAND_FADE_MS} ms, and at most a quarter of the {sweep_seconds} s sweep), so energy below {} Hz is only partially suppressed",
                entry.channel, entry.low_hz, entry.high_hz, entry.low_hz, entry.low_hz
            ));
        }
    }
    let repeats = args.repeats.unwrap_or(DEFAULT_REPEATS);
    if !(1..=10).contains(&repeats) {
        return Err(MeasureError::usage(format!(
            "--repeats {repeats} is outside [1, 10]"
        )));
    }
    let pre_seconds = args.pre_seconds.unwrap_or(DEFAULT_PRE_SECONDS);
    let post_seconds = args.post_seconds.unwrap_or(DEFAULT_POST_SECONDS);
    for (name, value) in [
        ("--pre-seconds", pre_seconds),
        ("--post-seconds", post_seconds),
    ] {
        if !value.is_finite() || !(0.1..=10.0).contains(&value) {
            return Err(MeasureError::usage(format!(
                "{name} {value} is outside [0.1, 10] seconds"
            )));
        }
    }
    let backend_text = args
        .backend
        .clone()
        .or_else(|| env.backend.clone())
        .unwrap_or_else(|| "alsa".to_string());
    let backend = MeasureBackend::parse(&backend_text).ok_or_else(|| {
        MeasureError::usage(format!(
            "--backend {backend_text:?} is not one of alsa/fake (fake is for tests only)"
        ))
    })?;
    let playback_device = pick_device(
        args.playback_device.as_deref(),
        env.playback_device.as_deref(),
        DEFAULT_PLAYBACK_DEVICE,
    );
    let capture_device = pick_device(
        args.capture_device.as_deref(),
        env.capture_device.as_deref(),
        DEFAULT_CAPTURE_DEVICE,
    );
    let capture_channels = args
        .capture_channels
        .or(env.capture_channels)
        .unwrap_or(DEFAULT_CAPTURE_CHANNELS);
    if !(1..=MAX_CAPTURE_CHANNELS).contains(&capture_channels) {
        return Err(MeasureError::usage(format!(
            "--capture-channels {capture_channels} is outside [1, {MAX_CAPTURE_CHANNELS}]: capture width must be within the device's S24_3LE frame (the daemon's RIFF parser still accepts WAVs with 1..=8 channels; select one input with KHAEN_CAL_CAPTURE_CHANNEL when the device is wider)"
        )));
    }
    let needed = channels
        .iter()
        .copied()
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    if needed > u32::from(MAX_PLAYBACK_CHANNELS) {
        return Err(MeasureError::channel(format!(
            "channel {} is outside 0..{MAX_PLAYBACK_CHANNELS}",
            needed - 1
        )));
    }
    let playback_channels = match args.playback_channels {
        Some(explicit) => {
            if u32::from(explicit) < needed {
                return Err(MeasureError::channel(format!(
                    "--playback-channels {explicit} cannot carry channel {}: at least {needed} playback channels are needed",
                    needed - 1
                )));
            }
            explicit
        }
        None => env
            .playback_channels
            .unwrap_or(DEFAULT_PLAYBACK_CHANNELS)
            .max(needed as u16)
            .min(MAX_PLAYBACK_CHANNELS),
    };
    Ok(MeasureConfig {
        project: project.to_string(),
        output_dir: PathBuf::from(output_dir),
        channels,
        level_dbfs,
        channel_levels: args.channel_levels.clone(),
        channel_level_notes,
        channel_bands: args.channel_bands.clone(),
        channel_band_notes,
        sample_rate_hz,
        sweep_seconds,
        repeats,
        pre_seconds,
        post_seconds,
        playback_device,
        capture_device,
        playback_channels,
        capture_channels,
        backend,
        json: args.json,
    })
}

fn pick_device(explicit: Option<&str>, env: Option<&str>, default: &str) -> String {
    explicit
        .or(env)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(default)
        .to_string()
}

// ---------------------------------------------------------------------------
// 产物
// ---------------------------------------------------------------------------

/// 一份校验过的采集（回执里的一个元素）。
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureRecord {
    /// 播放通道。
    pub channel: u32,
    /// 该通道实际驱动电平（dBFS；T369：每个 capture 自己的 stimulus 描述之一）。
    pub level_dbfs: f64,
    /// 该通道实际播放的扫频参数（T369；可能与根键 sweep 的全局/缺省口径不同）。
    pub sweep: CaptureSweep,
    /// WAV 的绝对路径。
    pub path: PathBuf,
    /// 文件字节的 sha256（daemon 会重算比对）。
    pub sha256: String,
    /// 文件字节数。
    pub bytes: u64,
    /// 采样率（Hz）。
    pub sample_rate_hz: u32,
    /// WAV 通道数（= 采集设备宽度）。
    pub channels: u16,
    /// 帧数（= data 字节 / block_align）。
    pub frames: u64,
    /// 采集会话报的 overrun/xrun 数（如实记录，不隐瞒）。
    pub xruns: u64,
    /// 采集会话报的 underrun 数。
    pub underruns: u64,
    /// 录制完成时刻（unix 秒）。
    pub recorded_unix: u64,
}

/// 一次成功测量的结果。
#[derive(Debug, Clone, PartialEq)]
pub struct MeasureOutcome {
    /// 工程 id。
    pub project: String,
    /// 输出目录（绝对路径）。
    pub output_dir: PathBuf,
    /// 采集目录（绝对路径）。
    pub capture_dir: PathBuf,
    /// 回执路径（绝对路径）。
    pub receipt_path: PathBuf,
    /// 后端。
    pub backend: MeasureBackend,
    /// 采样率（Hz）。
    pub sample_rate_hz: u32,
    /// 全局驱动电平（dBFS；回执根键 level_dbfs 同值，语义与 T370b 之前一致）。
    pub level_dbfs: f64,
    /// 本次实际测量的每个通道的有效电平与来源（回执 levels；T370b）。
    pub levels: Vec<ChannelLevelEntry>,
    /// 采集。
    pub captures: Vec<CaptureRecord>,
    /// 如实提示（非致命）。
    pub warnings: Vec<String>,
    /// 录制完成时刻（unix 秒）。
    pub recorded_unix: u64,
}

impl MeasureOutcome {
    /// 是否是合成结果（fake 后端）。
    pub fn simulated(&self) -> bool {
        self.backend.is_simulated()
    }

    /// --json 的单行结果。
    pub fn to_json(&self) -> Json {
        obj(vec![
            ("schema", Json::s(WORKER_RESULT_SCHEMA)),
            ("ok", Json::Bool(true)),
            ("tool", Json::s(TOOL_NAME)),
            ("tool_version", Json::s(env!("CARGO_PKG_VERSION"))),
            ("project", Json::s(self.project.clone())),
            ("output_dir", Json::s(display(&self.output_dir))),
            ("capture_dir", Json::s(display(&self.capture_dir))),
            ("receipt", Json::s(display(&self.receipt_path))),
            ("backend", Json::s(self.backend.as_str())),
            ("simulated", Json::Bool(self.simulated())),
            ("audible", Json::Bool(true)),
            ("sample_rate_hz", uint(u64::from(self.sample_rate_hz))),
            ("level_dbfs", Json::Num(self.level_dbfs)),
            (
                "levels",
                Json::Arr(self.levels.iter().map(channel_level_json).collect()),
            ),
            ("recorded_unix", uint(self.recorded_unix)),
            ("quality_gate", quality_gate_json()),
            (
                "captures",
                Json::Arr(self.captures.iter().map(capture_json).collect()),
            ),
            (
                "warnings",
                Json::Arr(
                    self.warnings
                        .iter()
                        .map(|line| Json::s(line.clone()))
                        .collect(),
                ),
            ),
        ])
    }
}

/// 回执 levels 的一个元素（T370b）：本次实际测的通道 + 有效电平 + 来源。
///
/// channel 写成 JSON 整数（daemon 风格：as_u64 读不到 "0.0"）；level_dbfs 是数字（f64），
/// origin 只有 "channel-arg" / "default" 两个值。
fn channel_level_json(entry: &ChannelLevelEntry) -> Json {
    obj(vec![
        ("channel", uint(u64::from(entry.channel))),
        ("level_dbfs", Json::Num(entry.level_dbfs)),
        ("origin", Json::s(entry.origin.as_str())),
    ])
}

fn capture_json(record: &CaptureRecord) -> Json {
    obj(vec![
        ("channel", uint(u64::from(record.channel))),
        // T369：这个 capture 自己的 stimulus（daemon 按通道读它，不再只看根键 sweep）。
        ("level_dbfs", Json::Num(record.level_dbfs)),
        ("sweep", capture_sweep_json(&record.sweep)),
        ("path", Json::s(display(&record.path))),
        ("sha256", Json::s(record.sha256.clone())),
        ("bytes", uint(record.bytes)),
        ("sample_rate_hz", uint(u64::from(record.sample_rate_hz))),
        ("channels", uint(u64::from(record.channels))),
        ("frames", uint(record.frames)),
        ("xruns", uint(record.xruns)),
        ("underruns", uint(record.underruns)),
        ("recorded_unix", uint(record.recorded_unix)),
    ])
}

/// 回执 captures[i].sweep（T369）：该通道实际用的扫频参数，字段名与根键 sweep 逐字一致。
///
/// repeats 写成 JSON 整数（daemon 风格：as_u64 读不到 "3.0"），其余是数字（f64）。
fn capture_sweep_json(stimulus: &CaptureSweep) -> Json {
    obj(vec![
        ("start_hz", Json::Num(stimulus.start_hz)),
        ("end_hz", Json::Num(stimulus.end_hz)),
        ("seconds", Json::Num(stimulus.seconds)),
        ("fade_ms", Json::Num(stimulus.fade_ms)),
        ("repeats", uint(u64::from(stimulus.repeats))),
        ("repeat_gap_seconds", Json::Num(stimulus.repeat_gap_seconds)),
        ("pre_seconds", Json::Num(stimulus.pre_seconds)),
        ("post_seconds", Json::Num(stimulus.post_seconds)),
    ])
}

/// 「本子命令没做质量门」的如实标注（回执与 JSON 共用同一段文字，避免两处口径漂移）。
fn quality_gate_json() -> Json {
    obj(vec![
        ("performed", Json::Bool(false)),
        (
            "reason",
            Json::s(
                "the measure worker only records raw captures: IR extraction, protection/quality gates and level calibration run offline in the daemon (D-038). No gate verdict is claimed here",
            ),
        ),
    ])
}

fn uint(value: u64) -> Json {
    // Json::Num 的紧凑序列化对整数值输出 "3"（不是 "3.0"），daemon 的 as_u64 才认。
    Json::Num(value as f64)
}

fn display(path: &Path) -> String {
    path.display().to_string()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// 执行
// ---------------------------------------------------------------------------

/// 执行一次测量：逐通道「渲染扫频 -> 播放 + 采集 -> 落 WAV」，最后写回执。
///
/// log 收人读日志（--json 时由 CLI 接到 stderr，否则接 stdout）。
pub fn run(
    config: &MeasureConfig,
    log: &mut dyn FnMut(&str),
) -> Result<MeasureOutcome, MeasureError> {
    log(&format!(
        "measure worker：工程 {}，后端 {}，采样率 {} Hz，电平 {} dBFS",
        config.project,
        config.backend.as_str(),
        config.sample_rate_hz,
        config.level_dbfs
    ));
    let output_dir = absolute_path(&config.output_dir)?;
    let capture_dir = prepare_output_dir(&output_dir)?;
    let devices = build_devices(config)?;
    log(&format!(
        "播放设备 {}（{} ch）-> 采集设备 {}（{} ch），通道 {:?}",
        devices.playback_device,
        devices.playback_channels,
        devices.capture_device,
        devices.capture_channels,
        config.channels
    ));
    let mut warnings = exclusivity_warnings(config);
    if config.backend.is_simulated() {
        warnings.push(
            "backend=fake: the captures in this run are deterministic synthetic data, not a device measurement"
                .to_string(),
        );
    }
    // 逐通道电平的参数期提示（同名重复覆盖 / 给了不测的通道）：如实进回执，不只在终端闪一下。
    warnings.extend(config.channel_level_notes.iter().cloned());
    // 逐通道频段的参数期提示（同名重复覆盖 / 给了不测的通道 / fade 被截短）：同样进回执。
    warnings.extend(config.channel_band_notes.iter().cloned());
    let mut captures: Vec<CaptureRecord> = Vec::with_capacity(config.channels.len());
    for channel in &config.channels {
        let (band_low_hz, band_high_hz) = config.effective_band(*channel);
        log(&format!(
            "通道 {channel}：开始测量（独占设备，请勿同时播放），驱动电平 {} dBFS（origin {}），扫频 {band_low_hz}-{band_high_hz} Hz（fade {} ms，频段 origin {}）",
            config.effective_level_dbfs(*channel),
            config.level_origin(*channel).as_str(),
            config.effective_fade_ms(*channel),
            config.band_origin(*channel).as_str()
        ));
        let capture = measure_channel(config, &devices, *channel)?;
        let record = write_capture(config, &capture_dir, *channel, &capture, log)?;
        log(&format!(
            "通道 {channel}：已写 {}（{} 帧，{} 字节，sha256 {}）",
            record.path.display(),
            record.frames,
            record.bytes,
            record.sha256
        ));
        captures.push(record);
    }
    let recorded_unix = unix_now();
    let receipt_path = output_dir.join(TOOL_RECEIPT_FILE);
    let receipt = receipt_json(config, &devices, &captures, recorded_unix, &warnings);
    let receipt_bytes = receipt.to_pretty(2).into_bytes();
    std::fs::write(&receipt_path, &receipt_bytes).map_err(|error| {
        MeasureError::receipt(format!(
            "cannot write the tool receipt {}: {error}",
            receipt_path.display()
        ))
    })?;
    log(&format!(
        "回执：{}（{} 字节）",
        receipt_path.display(),
        receipt_bytes.len()
    ));
    Ok(MeasureOutcome {
        project: config.project.clone(),
        output_dir,
        capture_dir,
        receipt_path,
        backend: config.backend,
        sample_rate_hz: config.sample_rate_hz,
        level_dbfs: config.level_dbfs,
        levels: config.channel_level_entries(),
        captures,
        warnings,
        recorded_unix,
    })
}

/// --output-dir 必须以绝对路径写进回执（daemon 拒绝相对路径）；相对路径按当前目录补齐。
fn absolute_path(path: &Path) -> Result<PathBuf, MeasureError> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    let cwd = std::env::current_dir().map_err(|error| {
        MeasureError::usage(format!(
            "--output-dir {} is relative and the current directory cannot be read: {error}",
            path.display()
        ))
    })?;
    Ok(cwd.join(path))
}

/// 输出目录必须**已存在**（daemon 建 <project>/measurement）且能建出 capture/。
fn prepare_output_dir(output_dir: &Path) -> Result<PathBuf, MeasureError> {
    match std::fs::metadata(output_dir) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => {
            return Err(MeasureError::output_dir(format!(
                "--output-dir {} exists but is not a directory",
                output_dir.display()
            )))
        }
        Err(error) => {
            return Err(MeasureError::output_dir(format!(
                "--output-dir {} cannot be inspected ({error}): the daemon creates <project>/measurement before it spawns the worker, and the worker never invents a project directory",
                output_dir.display()
            )))
        }
    }
    let capture_dir = output_dir.join(CAPTURE_DIR);
    std::fs::create_dir_all(&capture_dir).map_err(|error| {
        MeasureError::not_writable(format!(
            "cannot create the capture directory {}: {error}",
            capture_dir.display()
        ))
    })?;
    Ok(capture_dir)
}

/// 组装 T67 stage 设备配置（几何口径与 rt-host 校准一致：128 帧 / 512 buffer / 1200 ms settle）。
fn build_devices(config: &MeasureConfig) -> Result<StageDeviceConfig, MeasureError> {
    let devices = StageDeviceConfig {
        playback_device: config.playback_device.clone(),
        playback_channels: config.playback_channels,
        capture_device: config.capture_device.clone(),
        capture_channels: config.capture_channels,
        capture_channel: Some(0),
        sample_rate: config.sample_rate_hz,
        block_frames: DEFAULT_BLOCK_FRAMES,
        buffer_frames: DEFAULT_BUFFER_FRAMES,
        settle_ms: DEFAULT_SETTLE_MS,
        // sample_format 常量在 calibration 内部（legacy_contract 是 pub(crate)），这里取默认值。
        sample_format: StageDeviceConfig::default().sample_format,
    };
    devices.validate().map_err(|failure| {
        MeasureError::usage(format!(
            "measurement device configuration rejected: {}: {}",
            failure.code, failure.message
        ))
    })?;
    Ok(devices)
}

/// 排他性提示（不改行为，只如实写出来）：只有直接打开 hw: 设备才由本进程保证独占。
fn exclusivity_warnings(config: &MeasureConfig) -> Vec<String> {
    let mut warnings = Vec::new();
    for (role, device) in [
        ("playback", config.playback_device.as_str()),
        ("capture", config.capture_device.as_str()),
    ] {
        if !device.starts_with("hw:") {
            warnings.push(format!(
                "{role} device {device:?} is not a direct hw: device: ALSA may route it through dmix/plug, so exclusive access is only guaranteed because the daemon stops rt-host before spawning the worker"
            ));
        }
    }
    warnings
}

/// 逐通道一次「播放 + 采集」会话，返回采集到的设备字节。
fn measure_channel(
    config: &MeasureConfig,
    devices: &StageDeviceConfig,
    channel: u32,
) -> Result<AudioCaptureResult, MeasureError> {
    let sweep = build_sweep(config, devices, channel)?;
    let player = SweepPlayer::new(sweep).map_err(|error| {
        MeasureError::usage(format!(
            "channel {channel}: sweep timeline rejected: {error}"
        ))
    })?;
    let timeline_frames = player.total_frames();
    let cancel = CancelToken::new();
    let mut source = TimelinePlaybackSource::new(
        player,
        devices,
        cancel,
        khaen_calibration::sweep::MEASUREMENT_PEAK_CEILING_DBFS,
    )
    .map_err(|failure| {
        MeasureError::usage(format!(
            "channel {channel}: playback source rejected: {}: {}",
            failure.code, failure.message
        ))
    })?;
    let request = AudioSessionRequest {
        mode: StageMeasurementMode::AcousticUmik,
        sample_rate: devices.sample_rate,
        block_frames: u32::from(devices.block_frames),
        playback_channels: devices.playback_channels,
        capture_channels: devices.capture_channels,
        capture_channel: devices.capture_channel,
        sample_format: devices.sample_format,
        playback_device: devices.playback_device.clone(),
        capture_device: devices.capture_device.clone(),
        settle_ms: devices.settle_ms,
        timeout_ms: session_timeout_ms(timeline_frames, devices),
        expected_capture_frames: timeline_frames,
        playback: SessionPlayback::Aplay,
    };
    let mut engine: Box<dyn StageAudioEngine> = match config.backend {
        MeasureBackend::Alsa => Box::new(ToolsEngine::new()),
        MeasureBackend::Fake => Box::new(FakeEngine::new(FakeEngineConfig::default())),
    };
    let capture = engine
        .run_session(&request, &mut source)
        .map_err(|error| session_error(channel, &error))?;
    if capture.capture_frames as f64 + capture.seed_render_frame < timeline_frames as f64 {
        return Err(MeasureError::incomplete(format!(
            "channel {channel}: capture covers {} frames (seed {}), timeline {}; refusing to record a capture that cannot hold the whole sweep ({})",
            capture.capture_frames, capture.seed_render_frame, timeline_frames, capture.notes
        )));
    }
    Ok(capture)
}

fn session_error(channel: u32, error: &StageError) -> MeasureError {
    MeasureError::device(format!(
        "channel {channel}: measurement session failed: {}: {}",
        error.code, error.message
    ))
}

/// 组装该通道的 T61 扫频会话（单输出；频率/电平/fade/gap 走同一个 effective_sweep 入口）。
fn build_sweep(
    config: &MeasureConfig,
    devices: &StageDeviceConfig,
    channel: u32,
) -> Result<SweepConfig, MeasureError> {
    // 该通道实际用的 stimulus（T369：频段 + 由频段决定的 fade + T370b 的逐通道电平）。
    let stimulus = config.effective_sweep(channel);
    let mut sweep = SweepConfig::acoustic(
        format!("measure-ch{channel}"),
        vec![SweepOutput::new(0, format!("C{channel}"), channel)],
    );
    sweep.sample_rate = config.sample_rate_hz;
    sweep.block_frames = devices.block_frames;
    sweep.playback_channels = devices.playback_channels;
    // n_in 是 block 描述里的输入通道数；这里如实写采集宽度。
    sweep.n_in = devices.capture_channels;
    sweep.stimulus = SweepStimulus::log_sweep(
        // 逐通道有效频段（T369）：--channel-band 优先，否则仍是 20 Hz–20 kHz 的老口径。
        stimulus.start_hz,
        stimulus.end_hz,
        stimulus.seconds,
        // 逐通道有效电平（T370b）：列了就用 --channel-level-dbfs，没列仍是全局 --level-dbfs。
        config.effective_level_dbfs(channel),
        // 带限通道的 fade 按频段加长（见 effective_fade_ms），未列出的通道仍是 DEFAULT_FADE_MS。
        stimulus.fade_ms,
        stimulus.repeats,
        stimulus.repeat_gap_seconds,
    );
    sweep.pre_seconds = stimulus.pre_seconds;
    sweep.post_seconds = stimulus.post_seconds;
    sweep.validate().map_err(|error| {
        MeasureError::usage(format!("channel {channel}: sweep config rejected: {error}"))
    })?;
    Ok(sweep)
}

/// 会话超时：settle + 名义播放时长 + 裕量（aplay drain 在真实设备上比名义时长慢）。
fn session_timeout_ms(timeline_frames: u64, devices: &StageDeviceConfig) -> u64 {
    let rate = u64::from(devices.sample_rate.max(1));
    let playback_ms = timeline_frames.saturating_mul(1_000) / rate + 1;
    devices
        .settle_ms
        .saturating_add(playback_ms)
        .saturating_add(SESSION_TIMEOUT_MARGIN_MS)
}

/// 把采集字节写成 capture/ch<ch>.wav（24-bit PCM，宽度 = 采集设备宽度）。
fn write_capture(
    config: &MeasureConfig,
    capture_dir: &Path,
    channel: u32,
    capture: &AudioCaptureResult,
    log: &mut dyn FnMut(&str),
) -> Result<CaptureRecord, MeasureError> {
    let capture_channels = config.capture_channels;
    let frame_bytes = usize::from(capture_channels) * 3;
    // 短路：frame_bytes == 0 时不会走到 is_multiple_of(0)。
    if frame_bytes == 0 || !capture.raw.len().is_multiple_of(frame_bytes) {
        return Err(MeasureError::device(format!(
            "channel {channel}: captured {} bytes is not a whole number of {capture_channels}-channel S24_3LE frames",
            capture.raw.len()
        )));
    }
    let frames = (capture.raw.len() / frame_bytes) as u64;
    if frames == 0 {
        return Err(MeasureError::device(format!(
            "channel {channel}: the device session returned zero captured frames; refusing to write an empty WAV"
        )));
    }
    // 真实音频接口（如 MOTU UltraLite-mk5）的采集 PCM 是硬件固定多通道，
    // 校准麦克风只占其中一个输入（MA1 在 Mic In1 = 捕获 ch0）。默认保持原有整块采集；
    // 隔离真实硬件验收可用 KHAEN_CAL_CAPTURE_CHANNEL 选择一个输入，写成单声道捕获。
    let selected_raw;
    let (raw, wav_channels) = match std::env::var("KHAEN_CAL_CAPTURE_CHANNEL") {
        Ok(text) => {
            let selected: usize = text.trim().parse().map_err(|_| {
                MeasureError::usage(format!(
                    "KHAEN_CAL_CAPTURE_CHANNEL={text:?} is not a non-negative channel index"
                ))
            })?;
            if selected >= usize::from(capture_channels) {
                return Err(MeasureError::usage(format!(
                    "KHAEN_CAL_CAPTURE_CHANNEL={selected} is outside capture width {capture_channels}"
                )));
            }
            selected_raw = capture
                .raw
                .chunks_exact(frame_bytes)
                .flat_map(|frame| {
                    let at = selected * 3;
                    frame[at..at + 3].iter().copied()
                })
                .collect::<Vec<u8>>();
            (selected_raw.as_slice(), 1u16)
        }
        Err(std::env::VarError::NotPresent) => (capture.raw.as_slice(), capture_channels),
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(MeasureError::usage(
                "KHAEN_CAL_CAPTURE_CHANNEL is not valid UTF-8".to_string(),
            ))
        }
    };
    if wav_channels > 8 {
        return Err(MeasureError::usage(format!(
            "channel {channel}: captured WAV would have {wav_channels} channels but the daemon's RIFF parser accepts 1..=8; set KHAEN_CAL_CAPTURE_CHANNEL to select the microphone input"
        )));
    }
    let wav = encode_wav_pcm24_interleaved(raw, wav_channels, config.sample_rate_hz);
    let path = capture_dir.join(format!("ch{channel}.wav"));
    std::fs::write(&path, &wav).map_err(|error| {
        MeasureError::not_writable(format!("cannot write {}: {error}", path.display()))
    })?;
    if capture.xruns > 0 || capture.underruns > 0 {
        log(&format!(
            "通道 {channel}：采集报了 {} 次 overrun / {} 次 underrun（已如实写进回执）",
            capture.xruns, capture.underruns
        ));
    }
    Ok(CaptureRecord {
        channel,
        // T369：这个 capture 自己的 stimulus 描述（与 build_sweep 同源，都是 effective_*）。
        level_dbfs: config.effective_level_dbfs(channel),
        sweep: config.effective_sweep(channel),
        path,
        sha256: sha256_hex(&wav),
        bytes: wav.len() as u64,
        sample_rate_hz: config.sample_rate_hz,
        channels: wav_channels,
        frames,
        xruns: capture.xruns,
        underruns: capture.underruns,
        recorded_unix: unix_now(),
    })
}

/// 工具回执（字段与 daemon 的 parse_tool_receipt 逐项对齐；多出来的键 daemon 会忽略）。
fn receipt_json(
    config: &MeasureConfig,
    devices: &StageDeviceConfig,
    captures: &[CaptureRecord],
    recorded_unix: u64,
    warnings: &[String],
) -> Json {
    obj(vec![
        ("schema", Json::s(TOOL_RECEIPT_SCHEMA)),
        ("tool", Json::s(TOOL_NAME)),
        ("tool_version", Json::s(env!("CARGO_PKG_VERSION"))),
        ("recorded_unix", uint(recorded_unix)),
        ("audible", Json::Bool(true)),
        ("project", Json::s(config.project.clone())),
        ("backend", Json::s(config.backend.as_str())),
        ("simulated", Json::Bool(config.backend.is_simulated())),
        ("sample_rate_hz", uint(u64::from(config.sample_rate_hz))),
        // 根键 level_dbfs 保持 T370b 之前的语义（全局/缺省值），既有消费者（daemon 的
        // solve_job 从回执根键推导 stimulus）不受影响；逐通道的值只在新增的 levels 里。
        ("level_dbfs", Json::Num(config.level_dbfs)),
        (
            "levels",
            Json::Arr(
                config
                    .channel_level_entries()
                    .iter()
                    .map(channel_level_json)
                    .collect(),
            ),
        ),
        ("quality_gate", quality_gate_json()),
        (
            "devices",
            obj(vec![
                ("playback", Json::s(config.playback_device.clone())),
                (
                    "playback_channels",
                    uint(u64::from(config.playback_channels)),
                ),
                ("capture", Json::s(config.capture_device.clone())),
                ("capture_channels", uint(u64::from(config.capture_channels))),
                ("block_frames", uint(u64::from(devices.block_frames))),
                ("buffer_frames", uint(u64::from(devices.buffer_frames))),
                ("settle_ms", uint(devices.settle_ms)),
            ]),
        ),
        (
            "sweep",
            obj(vec![
                ("start_hz", Json::Num(SWEEP_START_HZ)),
                ("end_hz", Json::Num(SWEEP_END_HZ)),
                ("seconds", Json::Num(config.sweep_seconds)),
                ("fade_ms", Json::Num(DEFAULT_FADE_MS)),
                ("repeats", uint(u64::from(config.repeats))),
                ("repeat_gap_seconds", Json::Num(ACOUSTIC_REPEAT_GAP_SECONDS)),
                ("pre_seconds", Json::Num(config.pre_seconds)),
                ("post_seconds", Json::Num(config.post_seconds)),
            ]),
        ),
        (
            "captures",
            Json::Arr(captures.iter().map(capture_json).collect()),
        ),
        (
            "warnings",
            Json::Arr(warnings.iter().map(|line| Json::s(line.clone())).collect()),
        ),
    ])
}

// ---------------------------------------------------------------------------
// CLI 入口（khaen-measure measure 与 khaen measure-worker measure 共用）
// ---------------------------------------------------------------------------

/// 执行 measure 子命令，返回进程退出码（0/2/3/4）。
pub fn cmd(args: &[String]) -> i32 {
    let json_requested = args.iter().any(|arg| arg == "--json");
    let args = match parse_argv(args) {
        Ok(parsed) => parsed,
        Err(error) => return finish_error(&error, json_requested),
    };
    if args.help_requested() {
        println!("{USAGE}");
        return 0;
    }
    // 同名 --channel-level-dbfs 重复给的提示打到 stderr（--json 时 stdout 只留一行 JSON；
    // 回执 warnings 里还有同一份提示）。不许静默：否则人以为第一个值生效，实际播的是最后一个。
    for note in &args.channel_level_notes {
        eprintln!("warning: {note}");
    }
    // 同理：同名 --channel-band 重复给的提示（回执 warnings 里也有同一份）。
    for note in &args.channel_band_notes {
        eprintln!("warning: {note}");
    }
    let config = match resolve(&args, &MeasureEnv::from_process()) {
        Ok(config) => config,
        Err(error) => return finish_error(&error, args.json),
    };
    if config.json {
        let mut log = |text: &str| eprintln!("{text}");
        match run(&config, &mut log) {
            Ok(outcome) => finish_ok(&outcome, true),
            Err(error) => finish_error(&error, true),
        }
    } else {
        let mut log = |text: &str| println!("{text}");
        match run(&config, &mut log) {
            Ok(outcome) => finish_ok(&outcome, false),
            Err(error) => finish_error(&error, false),
        }
    }
}

fn finish_ok(outcome: &MeasureOutcome, json: bool) -> i32 {
    if json {
        println!("{}", outcome.to_json().to_compact());
    } else {
        println!(
            "完成：{} 个通道，回执 {}",
            outcome.captures.len(),
            outcome.receipt_path.display()
        );
    }
    0
}

fn finish_error(error: &MeasureError, json: bool) -> i32 {
    eprintln!("{error}");
    if json {
        println!("{}", error.to_json().to_compact());
    }
    i32::from(error.exit_code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn temp_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "khaen-measure-worker-{}-{tag}-{unique}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    /// daemon 真正会拼出来的那一套测量参数（只把后端换成 fake，其余形状不变）。
    fn daemon_shaped_argv(dir: &Path, channels: &str) -> Vec<String> {
        let mut args = argv(&["--project", "demo", "--output-dir"]);
        args.push(dir.display().to_string());
        for item in [
            "--audible",
            "--backend",
            "fake",
            "--channels",
            channels,
            "--sweep-seconds",
            "0.1",
            "--pre-seconds",
            "0.1",
            "--post-seconds",
            "0.1",
        ] {
            args.push(item.to_string());
        }
        args
    }

    fn run_config(dir: &Path, channels: &str) -> Result<MeasureOutcome, MeasureError> {
        let args = parse_argv(&daemon_shaped_argv(dir, channels)).expect("argv parses");
        let config = resolve(&args, &MeasureEnv::default()).expect("config resolves");
        let mut log = |_text: &str| {};
        run(&config, &mut log)
    }

    fn run_fake(dir: &Path, channels: &str) -> MeasureOutcome {
        run_config(dir, channels).expect("fake measurement succeeds")
    }

    /// 错误路径：先试解析，解析通过再试 resolve（两者都产出同一组稳定码）。
    fn expect_error(args: &[String], env: &MeasureEnv) -> MeasureError {
        match parse_argv(args) {
            Err(error) => error,
            Ok(parsed) => resolve(&parsed, env).expect_err("expected a configuration error"),
        }
    }

    /// 只在 Windows 的「没有 ALSA 必须如实失败」用例里用；Linux 上那个用例被编译掉，
    /// 这个 helper 也要一起编译掉，否则 CI 的 `clippy -D warnings` 会报 dead_code
    /// （2026-12-13 CI 实测：本机 Windows 绿、Linux 红）。
    #[cfg(target_os = "windows")]
    fn replace_backend(args: &mut [String], backend: &str) {
        let index = args
            .iter()
            .position(|item| item == "--backend")
            .expect("--backend present");
        args[index + 1] = backend.to_string();
    }

    /// daemon 用 serde_json 的 as_u64 读这些都必须是整数：JSON 里写成 3.0 会直接变 null，
    /// 回执就会被判畸形。这里盯住所有出现的同名键，逐个检查值不是浮点写法。
    fn assert_json_integer_everywhere(text: &str, key: &str) {
        let needle = format!("\"{key}\"");
        let mut search = 0usize;
        let mut matched = 0usize;
        while let Some(offset) = text[search..].find(&needle) {
            let start = search + offset;
            let rest = text[start + needle.len()..].trim_start();
            let rest = rest
                .strip_prefix(':')
                .unwrap_or_else(|| panic!("{key} has no value"))
                .trim_start();
            let token: String = rest
                .chars()
                .take_while(|character| character.is_ascii_digit() || *character == '-')
                .collect();
            assert!(
                !token.is_empty(),
                "{key} is not written as a number: {rest}"
            );
            assert!(
                !rest[token.len()..].starts_with('.'),
                "{key} is written as a float ({}{}), but the daemon reads it with as_u64",
                token,
                &rest[token.len()..token.len() + 2]
            );
            matched += 1;
            search = start + needle.len();
        }
        assert!(matched > 0, "no {key} field in the receipt/result");
    }

    // -- 用法/授权 ---------------------------------------------------------

    /// P08：没有 --audible 就一个字都不许写、一个音都不许发（退出码 3，与闸门拒绝同语义）。
    #[test]
    fn measure_refuses_to_run_without_the_audible_flag() {
        let dir = temp_dir("unauthorized");
        let mut args = daemon_shaped_argv(&dir, "0");
        args.retain(|item| item != "--audible");
        let error = expect_error(&args, &MeasureEnv::default());
        assert_eq!(error.code, E_MEASURE_AUTHORIZATION);
        assert_eq!(error.exit_code, 3);
        assert!(error.message.contains("--audible"), "{}", error.message);
        assert!(
            !dir.join(CAPTURE_DIR).exists(),
            "refused runs write nothing"
        );
        assert!(!dir.join(TOOL_RECEIPT_FILE).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 用法文本要把 daemon 契约里的每一项都写出来（它是隐藏子命令，这是唯一的自解释入口）。
    #[test]
    fn usage_documents_the_daemon_contract() {
        for fragment in [
            "--project",
            "--output-dir",
            "--audible",
            "--channels",
            "--level-dbfs",
            "--channel-level-dbfs",
            "--channel-band",
            "--sample-rate-hz",
            "--backend",
            "--json",
            "退出码",
        ] {
            assert!(USAGE.contains(fragment), "用法里缺 {fragment}");
        }
    }

    #[test]
    fn usage_errors_name_the_offending_option() {
        let dir = temp_dir("usage");
        let cases: [(Vec<&str>, &str); 8] = [
            (vec!["--sample-rate-hz", "44100"], "--sample-rate-hz"),
            (vec!["--level-dbfs", "0"], "--level-dbfs"),
            (vec!["--repeats", "0"], "--repeats"),
            (vec!["--sweep-seconds", "0"], "--sweep-seconds"),
            (vec!["--pre-seconds", "0"], "--pre-seconds"),
            (vec!["--capture-channels", "21"], "--capture-channels"),
            (vec!["--backend", "sandbox"], "--backend"),
            (vec!["--nonsense", "1"], "--nonsense"),
        ];
        for (items, fragment) in cases {
            let mut args = daemon_shaped_argv(&dir, "0");
            args.extend(items.iter().map(|item| (*item).to_string()));
            let error = expect_error(&args, &MeasureEnv::default());
            assert_eq!(error.code, E_MEASURE_USAGE, "{items:?}");
            assert_eq!(error.exit_code, 2, "{items:?}");
            assert!(
                error.message.contains(fragment),
                "{items:?}: {} 里没点名 {fragment}",
                error.message
            );
        }
        // 缺值也要报用法错误（不是 panic，也不是静默当 false）。
        let error = expect_error(&argv(&["--project"]), &MeasureEnv::default());
        assert_eq!(error.code, E_MEASURE_USAGE);
        assert!(error.message.contains("--project"), "{}", error.message);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn channel_errors_are_explicit() {
        let dir = temp_dir("channels");
        // 解析期：重复 / 非整数 / 空列表。
        for channels in ["0,0", "x", ""] {
            let error = expect_error(&daemon_shaped_argv(&dir, channels), &MeasureEnv::default());
            assert_eq!(error.code, E_MEASURE_CHANNEL, "{channels:?}");
        }
        // 解析期后：通道越界（0..22）。
        let error = expect_error(&daemon_shaped_argv(&dir, "22"), &MeasureEnv::default());
        assert_eq!(error.code, E_MEASURE_CHANNEL);
        assert!(error.message.contains("22"), "{}", error.message);
        // 显式播放宽度必须真的覆盖要测的通道。
        let mut args = daemon_shaped_argv(&dir, "5");
        args.extend(argv(&["--playback-channels", "2"]));
        let error = expect_error(&args, &MeasureEnv::default());
        assert_eq!(error.code, E_MEASURE_CHANNEL);
        assert!(
            error.message.contains("--playback-channels"),
            "{}",
            error.message
        );
        assert!(!dir.join(TOOL_RECEIPT_FILE).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backend_selection_is_fail_closed() {
        let dir = temp_dir("backend");
        // 显式 --backend 优先。
        let args = parse_argv(&daemon_shaped_argv(&dir, "0")).expect("argv");
        assert_eq!(
            resolve(&args, &MeasureEnv::default())
                .expect("config")
                .backend,
            MeasureBackend::Fake
        );
        // 不带 --backend 时缺省是 alsa（真设备）。
        let mut args_only = daemon_shaped_argv(&dir, "0");
        let index = args_only
            .iter()
            .position(|item| item == "--backend")
            .expect("--backend");
        let _ = args_only.drain(index..index + 2);
        let parsed = parse_argv(&args_only).expect("argv");
        assert_eq!(
            resolve(&parsed, &MeasureEnv::default())
                .expect("config")
                .backend,
            MeasureBackend::Alsa
        );
        // 环境里给了未知后端：拒绝，不静默降级（生产上静默降级 = 假测量）。
        let env = MeasureEnv {
            backend: Some("sandbox".to_string()),
            ..MeasureEnv::default()
        };
        let error = expect_error(&args_only, &env);
        assert_eq!(error.code, E_MEASURE_USAGE);
        assert!(error.message.contains("sandbox"), "{}", error.message);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 设备缺省必须与 rt-host 当前用的那对一致，而不是随便猜一个。
    #[test]
    fn device_defaults_follow_rt_host_and_the_requested_channels() {
        let dir = temp_dir("defaults");
        let plain = resolve(
            &parse_argv(&daemon_shaped_argv(&dir, "0")).expect("argv"),
            &MeasureEnv::default(),
        )
        .expect("defaults");
        assert_eq!(plain.playback_device, DEFAULT_PLAYBACK_DEVICE);
        assert_eq!(plain.capture_device, DEFAULT_CAPTURE_DEVICE);
        assert_eq!(plain.playback_channels, DEFAULT_PLAYBACK_CHANNELS);
        assert_eq!(plain.capture_channels, DEFAULT_CAPTURE_CHANNELS);
        assert_eq!(plain.sample_rate_hz, DEFAULT_SAMPLE_RATE_HZ);
        assert_eq!(plain.level_dbfs, DEFAULT_LEVEL_DBFS);
        assert_eq!(plain.repeats, DEFAULT_REPEATS);
        // 要测通道 2 就得有 3 路播放宽度：缺省值只会被抬到能覆盖，不缩水。
        let two = resolve(
            &parse_argv(&daemon_shaped_argv(&dir, "0,2")).expect("argv"),
            &MeasureEnv::default(),
        )
        .expect("channel 2");
        assert_eq!(two.playback_channels, 3);
        // 环境变量（rt-host 那套）优先于内置缺省。
        let env = MeasureEnv {
            playback_device: Some("hw:CARD=UltraLite,DEV=0".to_string()),
            capture_device: Some("hw:CARD=UMIK,DEV=0".to_string()),
            capture_channels: Some(2),
            playback_channels: Some(22),
            backend: None,
        };
        let from_env = resolve(
            &parse_argv(&daemon_shaped_argv(&dir, "3")).expect("argv"),
            &env,
        )
        .expect("env defaults");
        assert_eq!(from_env.playback_device, "hw:CARD=UltraLite,DEV=0");
        assert_eq!(from_env.capture_device, "hw:CARD=UMIK,DEV=0");
        assert_eq!(from_env.playback_channels, 22);
        assert_eq!(from_env.capture_channels, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- 输出目录 ---------------------------------------------------------

    /// 目录不存在 / 被文件占着 / capture 建不出来：各自有稳定码与点名原因的 message。
    #[test]
    fn output_directory_problems_are_reported_with_their_own_codes() {
        // 1) 目录不存在（daemon 负责建；worker 不自己造工程目录）。
        let missing = temp_dir("missing-parent").join("measurement");
        let error = run_config(&missing, "0").expect_err("missing output dir");
        assert_eq!(error.code, E_MEASURE_OUTPUT_DIR);
        assert_eq!(error.exit_code, 2);
        assert!(error.message.contains("--output-dir"), "{}", error.message);
        assert!(error.message.contains("daemon"), "{}", error.message);

        // 2) 输出目录位置被一个普通文件占着。
        let holder = temp_dir("as-file");
        let not_a_dir = holder.join("measurement");
        std::fs::write(&not_a_dir, b"not a directory").expect("write file");
        let error = run_config(&not_a_dir, "0").expect_err("output dir is a file");
        assert_eq!(error.code, E_MEASURE_OUTPUT_DIR);
        assert!(
            error.message.contains("not a directory"),
            "{}",
            error.message
        );

        // 3) capture/ 被一个文件占着 -> 建不出来 = 不可写。
        let blocked = temp_dir("blocked");
        std::fs::write(blocked.join(CAPTURE_DIR), b"blocker").expect("write blocker");
        let error = run_config(&blocked, "0").expect_err("capture dir is blocked");
        assert_eq!(error.code, E_MEASURE_OUTPUT_NOT_WRITABLE);
        assert!(error.message.contains(CAPTURE_DIR), "{}", error.message);
        assert!(!blocked.join(TOOL_RECEIPT_FILE).exists());
        let _ = std::fs::remove_dir_all(&holder);
        let _ = std::fs::remove_dir_all(&blocked);
    }

    // -- 产物 -------------------------------------------------------------

    /// fake 后端的端到端产物：逐通道 WAV + 回执，字段/字节数/sha256 与 daemon 的校验口径自洽。
    #[test]
    fn fake_run_writes_per_channel_wavs_and_a_self_consistent_receipt() {
        let dir = temp_dir("fake");
        let outcome = run_fake(&dir, "0,2");
        assert!(outcome.simulated(), "fake 后端必须在结果里如实标注");
        assert_eq!(outcome.captures.len(), 2);
        assert_eq!(outcome.receipt_path, dir.join(TOOL_RECEIPT_FILE));
        for channel in [0u32, 2u32] {
            assert!(dir
                .join(CAPTURE_DIR)
                .join(format!("ch{channel}.wav"))
                .is_file());
        }
        let receipt_text = std::fs::read_to_string(&outcome.receipt_path).expect("read receipt");
        let receipt = Json::parse(&receipt_text).expect("receipt is JSON");
        assert_eq!(receipt.get_str("schema"), Some(TOOL_RECEIPT_SCHEMA));
        assert_eq!(receipt.get_str("tool"), Some(TOOL_NAME));
        assert!(!receipt
            .get_str("tool_version")
            .expect("tool_version is a string")
            .is_empty());
        assert!(receipt.get_f64("recorded_unix").expect("recorded_unix") > 0.0);
        assert_eq!(receipt.get("audible").and_then(Json::as_bool), Some(true));
        assert_eq!(receipt.get("simulated").and_then(Json::as_bool), Some(true));
        assert_eq!(receipt.get_str("backend"), Some("fake"));
        // 质量门如实标注「没做」，不回一个假 PASS。
        let gate = receipt.get("quality_gate").expect("quality_gate");
        assert_eq!(gate.get("performed").and_then(Json::as_bool), Some(false));
        assert!(gate.get_str("reason").expect("reason").contains("offline"));
        let captures = receipt.get_arr("captures").expect("captures array");
        assert_eq!(captures.len(), 2);
        let mut total_bytes = 0u64;
        for (channel, capture) in [0u32, 2u32].iter().zip(captures) {
            assert_eq!(capture.get_f64("channel"), Some(f64::from(*channel)));
            let path_text = capture.get_str("path").expect("capture path");
            let path = PathBuf::from(path_text);
            // daemon 的 verify_captures：绝对路径、在测量目录内、只有普通组件。
            assert!(
                path.is_absolute(),
                "daemon refuses relative paths: {path:?}"
            );
            let relative = path
                .strip_prefix(&outcome.output_dir)
                .expect("capture lives inside the output dir");
            assert!(!relative.as_os_str().is_empty());
            for component in relative.components() {
                assert!(
                    matches!(component, std::path::Component::Normal(_)),
                    "non-normal component in {relative:?}"
                );
            }
            let bytes = std::fs::read(&path).expect("read capture");
            assert_eq!(Some(bytes.len() as f64), capture.get_f64("bytes"));
            assert_eq!(
                capture.get_str("sha256").expect("sha256"),
                sha256_hex(&bytes)
            );
            assert_eq!(capture.get_f64("sample_rate_hz"), Some(48_000.0));
            assert_eq!(capture.get_f64("channels"), Some(2.0));
            let frames = capture.get_f64("frames").expect("frames");
            assert!(frames > 0.0);
            // 独立解析器复核 WAV 头（与 daemon 的 RIFF 口径一致：PCM 24、1..=8 通道、帧数对得上）。
            let info = khaen_sound::wav::read(&path).expect("wav parses");
            assert_eq!(info.channels, 2);
            assert_eq!(info.bits, 24);
            assert_eq!(info.sample_rate, 48_000);
            assert_eq!(info.frames as f64, frames);
            total_bytes = total_bytes.saturating_add(bytes.len() as u64);
        }
        // daemon 的大小上限（单文件 64 MiB / 总计 256 MiB）。
        assert!(total_bytes <= 256 * 1024 * 1024);
        // daemon 的字段类型口径：整数字段必须真的写成 JSON 整数。
        for key in [
            "recorded_unix",
            "channel",
            "bytes",
            "sample_rate_hz",
            "channels",
            "frames",
            "xruns",
            "underruns",
        ] {
            assert_json_integer_everywhere(&receipt_text, key);
        }
        // --json 的结果：一行、ok=true、simulated=true、质量门同样如实。
        let compact = outcome.to_json().to_compact();
        assert_eq!(compact.lines().count(), 1);
        let result = Json::parse(&compact).expect("result JSON");
        assert_eq!(result.get("ok").and_then(Json::as_bool), Some(true));
        assert_eq!(result.get_str("backend"), Some("fake"));
        assert_eq!(result.get("simulated").and_then(Json::as_bool), Some(true));
        assert_eq!(
            result
                .get("quality_gate")
                .and_then(|gate| gate.get("performed"))
                .and_then(Json::as_bool),
            Some(false)
        );
        assert_eq!(
            result.get_arr("captures").expect("result captures").len(),
            2
        );
        assert!(result.get_arr("warnings").expect("warnings").len() >= 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 同样的参数重复跑两次必须逐字节相同（fake 引擎是确定性的；真实设备当然不会）。
    #[test]
    fn fake_captures_are_deterministic_across_runs() {
        let first = run_fake(&temp_dir("det-a"), "0");
        let second = run_fake(&temp_dir("det-b"), "0");
        assert_eq!(first.captures.len(), 1);
        assert_eq!(first.captures[0].frames, second.captures[0].frames);
        assert_eq!(first.captures[0].sha256, second.captures[0].sha256);
    }

    /// 真设备路径没有 ALSA 时必须如实失败（本机 Windows 就是这条），不许退化成假测量。
    #[cfg(target_os = "windows")]
    #[test]
    fn real_backend_fails_honestly_when_alsa_tools_are_absent() {
        let dir = temp_dir("no-alsa");
        let mut args = daemon_shaped_argv(&dir, "0");
        replace_backend(&mut args, "alsa");
        let parsed = parse_argv(&args).expect("argv parses");
        let config = resolve(&parsed, &MeasureEnv::default()).expect("config resolves");
        let mut log = |_text: &str| {};
        let error = run(&config, &mut log).expect_err("no ALSA on Windows");
        assert_eq!(error.code, E_MEASURE_DEVICE);
        assert_eq!(error.exit_code, 4);
        assert!(
            error.message.contains("session failed"),
            "{}",
            error.message
        );
        // 失败不留下任何被当成测量的文件。
        assert!(!dir.join(TOOL_RECEIPT_FILE).exists());
        let capture_dir = dir.join(CAPTURE_DIR);
        let leftovers = std::fs::read_dir(&capture_dir)
            .map(|entries| entries.count())
            .unwrap_or(0);
        assert_eq!(leftovers, 0, "failed sessions must not leave capture files");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- CLI 接线 ---------------------------------------------------------

    /// cli::exit_code 必须把 measure 的三种结局映射成文档里写的退出码。
    #[test]
    fn cli_maps_measure_outcomes_to_the_documented_exit_codes() {
        let dir = temp_dir("cli");
        let output = dir.display().to_string();
        let unauthorized = crate::cli::exit_code(argv(&[
            "measure",
            "--project",
            "demo",
            "--output-dir",
            &output,
            "--backend",
            "fake",
            "--json",
        ]));
        assert_eq!(unauthorized, 3, "没有 --audible 不许出声");
        let usage = crate::cli::exit_code(argv(&[
            "measure",
            "--project",
            "demo",
            "--output-dir",
            &output,
            "--audible",
            "--sample-rate-hz",
            "44100",
            "--json",
        ]));
        assert_eq!(usage, 2, "不支持的采样率是用法错误");
        let missing_dir = dir.join("not-created-yet").display().to_string();
        let missing = crate::cli::exit_code(argv(&[
            "measure",
            "--project",
            "demo",
            "--output-dir",
            &missing_dir,
            "--audible",
            "--backend",
            "fake",
            "--json",
        ]));
        assert_eq!(missing, 2, "目录不存在是配置错误");
        let ok = crate::cli::exit_code(argv(&[
            "measure",
            "--project",
            "demo",
            "--output-dir",
            &output,
            "--audible",
            "--backend",
            "fake",
            "--channels",
            "0",
            "--sweep-seconds",
            "0.1",
            "--pre-seconds",
            "0.1",
            "--post-seconds",
            "0.1",
            "--json",
        ]));
        assert_eq!(ok, 0, "fake 后端的一整轮测量应当成功");
        assert!(dir.join(TOOL_RECEIPT_FILE).is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- 逐通道驱动电平（T370b） -------------------------------------------

    /// ① `<ch>:<db>` 解析正确：通道与电平各落到对应字段，不影响全局 --level-dbfs。
    #[test]
    fn channel_level_argument_parses_one_channel_and_one_level() {
        let dir = temp_dir("ch-level-parse");
        let mut args = daemon_shaped_argv(&dir, "1");
        args.extend(argv(&["--channel-level-dbfs", "1:-40"]));
        let parsed = parse_argv(&args).expect("argv parses");
        assert_eq!(
            parsed.channel_levels,
            vec![ChannelLevel {
                channel: 1,
                level_dbfs: -40.0,
            }]
        );
        assert!(parsed.channel_level_notes.is_empty(), "第一次给不该有提示");
        let config = resolve(&parsed, &MeasureEnv::default()).expect("config resolves");
        // 全局值不动，逐通道值只作用于列出的那个通道。
        assert_eq!(config.level_dbfs, DEFAULT_LEVEL_DBFS);
        assert_eq!(config.effective_level_dbfs(1), -40.0);
        assert_eq!(config.level_origin(1), LevelOrigin::ChannelArg);
        assert_eq!(config.effective_level_dbfs(0), DEFAULT_LEVEL_DBFS);
        assert_eq!(config.level_origin(0), LevelOrigin::Default);
        // 多个通道可以各给各的；奇怪的空格也不许解析失败。
        let mut multi = daemon_shaped_argv(&dir, "0,2");
        multi.extend(argv(&[
            "--channel-level-dbfs",
            "0:-40",
            "--channel-level-dbfs",
            " 2 : -3.5 ",
        ]));
        let parsed = parse_argv(&multi).expect("argv parses");
        let config = resolve(&parsed, &MeasureEnv::default()).expect("config resolves");
        assert_eq!(config.effective_level_dbfs(0), -40.0);
        assert_eq!(config.effective_level_dbfs(2), -3.5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ② 格式非法 / 电平越界一律拒绝，错误码与文案稳定（退出码都是 2）。
    ///
    /// 口径：通道那半是 E_MEASURE_CHANNEL（同 --channels），电平那半是 E_MEASURE_USAGE（同 --level-dbfs）。
    #[test]
    fn channel_level_argument_rejects_malformed_and_out_of_range_values() {
        let dir = temp_dir("ch-level-bad");
        let cases: [(&str, &str, &str); 8] = [
            ("abc:-40", E_MEASURE_CHANNEL, "non-integer channel"),
            ("-1:-40", E_MEASURE_CHANNEL, "non-integer channel"),
            ("22:-40", E_MEASURE_CHANNEL, "outside 0..22"),
            ("1:xx", E_MEASURE_USAGE, "is not a number"),
            ("1:", E_MEASURE_USAGE, "is not a number"),
            ("1:-100", E_MEASURE_USAGE, "outside [-60, -1]"),
            ("1:0", E_MEASURE_USAGE, "outside [-60, -1]"),
            ("1", E_MEASURE_USAGE, "needs <channel>:<db>"),
        ];
        for (value, code, fragment) in cases {
            let mut args = daemon_shaped_argv(&dir, "1");
            args.extend(argv(&["--channel-level-dbfs", value]));
            let error = expect_error(&args, &MeasureEnv::default());
            assert_eq!(error.code, code, "{value:?}");
            assert_eq!(error.exit_code, 2, "{value:?}");
            assert!(
                error.message.contains("--channel-level-dbfs"),
                "{value:?}: 文案没点名选项: {}",
                error.message
            );
            assert!(
                error.message.contains(fragment),
                "{value:?}: 文案里缺 {fragment:?}: {}",
                error.message
            );
        }
        // "nan"/"inf" 能被 f64::from_str 吃下去，必须被 is_finite 拦掉（不许真的播出去）。
        for value in ["1:nan", "1:inf"] {
            let mut args = daemon_shaped_argv(&dir, "1");
            args.extend(argv(&["--channel-level-dbfs", value]));
            let error = expect_error(&args, &MeasureEnv::default());
            assert_eq!(error.code, E_MEASURE_USAGE, "{value:?}");
            assert!(
                error.message.contains("outside [-60, -1]"),
                "{value:?}: {}",
                error.message
            );
        }
        assert!(!dir.join(TOOL_RECEIPT_FILE).exists(), "解析失败不写回执");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ③ 同一个通道给两次：后者覆盖前者，而且留一条提示（不许静默）。
    #[test]
    fn repeated_channel_level_keeps_the_last_value_and_reports_the_override() {
        let dir = temp_dir("ch-level-dup");
        let mut args = daemon_shaped_argv(&dir, "1");
        args.extend(argv(&[
            "--channel-level-dbfs",
            "1:-40",
            "--channel-level-dbfs",
            "1:-48",
        ]));
        let parsed = parse_argv(&args).expect("argv parses");
        assert_eq!(parsed.channel_levels.len(), 1, "同一通道只留一条");
        assert_eq!(
            parsed.channel_levels[0],
            ChannelLevel {
                channel: 1,
                level_dbfs: -48.0,
            },
            "后者覆盖前者"
        );
        assert_eq!(parsed.channel_level_notes.len(), 1, "覆盖必须留痕");
        let note = &parsed.channel_level_notes[0];
        assert!(
            note.contains("given more than once"),
            "提示文案要稳定可检索: {note}"
        );
        assert!(note.contains("keeping -48"), "{note}");
        assert!(note.contains("earlier -40"), "{note}");
        // 有效电平取最后一个值。
        let config = resolve(&parsed, &MeasureEnv::default()).expect("config resolves");
        assert_eq!(config.effective_level_dbfs(1), -48.0);
        // 提示要进回执 warnings（cmd 另有一份 eprintln 到 stderr）。
        let mut log = |_text: &str| {};
        let outcome = run(&config, &mut log).expect("fake measurement succeeds");
        assert!(
            outcome
                .warnings
                .iter()
                .any(|line| line.contains("given more than once")),
            "warnings 里没有重复覆盖的提示: {:?}",
            outcome.warnings
        );
        let receipt_text = std::fs::read_to_string(&outcome.receipt_path).expect("read receipt");
        assert!(receipt_text.contains("given more than once"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ④ 回归：只给 --level-dbfs（或者什么都不给）时，所有通道的有效电平就是它——今天的路径逐字不变。
    #[test]
    fn channels_without_an_override_keep_the_global_level() {
        let dir = temp_dir("ch-level-regression");
        // 显式全局电平：每个待测通道都等于它，origin 全是 default。
        let mut args = daemon_shaped_argv(&dir, "0,2");
        args.extend(argv(&["--level-dbfs", "-42"]));
        let config = resolve(
            &parse_argv(&args).expect("argv parses"),
            &MeasureEnv::default(),
        )
        .expect("config resolves");
        assert_eq!(config.level_dbfs, -42.0);
        assert!(config.channel_levels.is_empty());
        for channel in [0u32, 2u32] {
            assert_eq!(config.effective_level_dbfs(channel), -42.0);
            assert_eq!(config.level_origin(channel), LevelOrigin::Default);
        }
        // 不给 --level-dbfs：等于缺省值（DEFAULT_LEVEL_DBFS）。
        let config = resolve(
            &parse_argv(&daemon_shaped_argv(&dir, "0,2")).expect("argv parses"),
            &MeasureEnv::default(),
        )
        .expect("config resolves");
        for channel in [0u32, 2u32] {
            assert_eq!(config.effective_level_dbfs(channel), DEFAULT_LEVEL_DBFS);
        }
        // 真跑一遍：回执 levels 全是 default、电平一致；根键 level_dbfs 仍是全局值。
        let outcome = run_fake(&dir, "0,2");
        let receipt_text = std::fs::read_to_string(&outcome.receipt_path).expect("read receipt");
        let receipt = Json::parse(&receipt_text).expect("receipt is JSON");
        assert_eq!(receipt.get_f64("level_dbfs"), Some(DEFAULT_LEVEL_DBFS));
        let levels = receipt.get_arr("levels").expect("levels array");
        assert_eq!(levels.len(), 2);
        for entry in levels {
            assert_eq!(entry.get_str("origin"), Some("default"));
            assert_eq!(entry.get_f64("level_dbfs"), Some(DEFAULT_LEVEL_DBFS));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ⑤ 回执 levels 只含本次实际测量的通道、origin 正确；根键 level_dbfs 语义不变、schema 不动。
    #[test]
    fn receipt_levels_list_only_the_measured_channels_with_their_origin() {
        let dir = temp_dir("ch-level-receipt");
        let mut args = daemon_shaped_argv(&dir, "0,2");
        args.extend(argv(&[
            "--channel-level-dbfs",
            "0:-40",
            // 7 号通道这次不测：不进行 levels，但必须留一条非致命提示（不许静默）。
            "--channel-level-dbfs",
            "7:-47",
        ]));
        let config = resolve(
            &parse_argv(&args).expect("argv parses"),
            &MeasureEnv::default(),
        )
        .expect("config resolves");
        let mut log = |_text: &str| {};
        let outcome = run(&config, &mut log).expect("fake measurement succeeds");
        let receipt_text = std::fs::read_to_string(&outcome.receipt_path).expect("read receipt");
        let receipt = Json::parse(&receipt_text).expect("receipt is JSON");
        let levels = receipt.get_arr("levels").expect("levels array");
        assert_eq!(levels.len(), 2, "levels 只列本次测的通道（7 没测，不出现）");
        assert_eq!(levels[0].get_f64("channel"), Some(0.0));
        assert_eq!(levels[0].get_f64("level_dbfs"), Some(-40.0));
        assert_eq!(levels[0].get_str("origin"), Some("channel-arg"));
        assert_eq!(levels[1].get_f64("channel"), Some(2.0));
        assert_eq!(levels[1].get_f64("level_dbfs"), Some(DEFAULT_LEVEL_DBFS));
        assert_eq!(levels[1].get_str("origin"), Some("default"));
        // 根键仍是全局/缺省值，不是最后一条逐通道值（daemon 的 solve_job 靠它推导 stimulus）。
        assert_eq!(receipt.get_f64("level_dbfs"), Some(DEFAULT_LEVEL_DBFS));
        // schema 版本不动：新增字段向后兼容（daemon 的 parse_tool_receipt 只取具名键）。
        assert_eq!(receipt.get_str("schema"), Some(TOOL_RECEIPT_SCHEMA));
        // levels 里的 channel 必须是 JSON 整数（as_u64 读得到）。
        assert_json_integer_everywhere(&receipt_text, "channel");
        assert!(
            outcome
                .warnings
                .iter()
                .any(|line| line.contains("does not measure")),
            "给了不测的通道要有提示: {:?}",
            outcome.warnings
        );
        // --json 的 stdout 结果里也有同一份 levels（同源同值）。
        let result = Json::parse(&outcome.to_json().to_compact()).expect("result is JSON");
        assert_eq!(result.get_f64("level_dbfs"), Some(DEFAULT_LEVEL_DBFS));
        let result_levels = result.get_arr("levels").expect("result levels");
        assert_eq!(result_levels.len(), 2);
        assert_eq!(result_levels[0].get_f64("level_dbfs"), Some(-40.0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- 逐通道带限扫频（T369） ---------------------------------------------

    /// 把 daemon 形状的参数里的某个选项换成别的值（测试里把 0.1 s 换成真实口径）。
    fn set_option(args: &mut [String], name: &str, value: &str) {
        let index = args
            .iter()
            .position(|item| item == name)
            .expect("option present");
        args[index + 1] = value.to_string();
    }

    /// 把某通道的扫频段按生产同一条 SweepPlayer 渲染路径取出来（单通道样本，f64）。
    fn render_sweep_samples(
        config: &MeasureConfig,
        devices: &StageDeviceConfig,
        channel: u32,
    ) -> Vec<f64> {
        let sweep = build_sweep(config, devices, channel).expect("sweep config");
        let player = SweepPlayer::new(sweep).expect("sweep timeline");
        let segment = *player
            .timeline()
            .segments
            .iter()
            .find(|segment| segment.kind.is_sweep() && segment.repeat == Some(0))
            .expect("first sweep segment");
        let block_frames = usize::from(devices.block_frames);
        let channels = usize::from(devices.playback_channels);
        let mut planar = vec![0.0f32; channels * block_frames];
        let mut samples = Vec::with_capacity(segment.frames as usize);
        let base = usize::try_from(channel).expect("channel fits usize") * block_frames;
        for block_seq in segment.start_block_seq..(segment.start_block_seq + segment.blocks) {
            player
                .render_block(block_seq, &mut planar)
                .expect("render block");
            samples.extend(
                planar[base..base + block_frames]
                    .iter()
                    .map(|sample| f64::from(*sample)),
            );
        }
        samples
    }

    /// 朴素 DFT 的单频点功率（矩形窗；只用来比较带内/带外能量，不做绝对标定）。
    ///
    /// 用欧拉公式递推而不是逐样本调 cos/sin：48k 点 x 十几个频点在 debug 测试里也够快，
    /// 数值上只多出舍入误差（旋转矩阵保持模长）。
    fn dft_bin_power(samples: &[f64], sample_rate_hz: f64, hz: f64) -> f64 {
        let omega = -2.0 * std::f64::consts::PI * hz / sample_rate_hz;
        let (cos_step, sin_step) = (omega.cos(), omega.sin());
        let (mut cos_phase, mut sin_phase) = (1.0f64, 0.0f64);
        let (mut real, mut imaginary) = (0.0f64, 0.0f64);
        for sample in samples {
            real += sample * cos_phase;
            imaginary += sample * sin_phase;
            let next_cos = cos_phase * cos_step - sin_phase * sin_step;
            let next_sin = sin_phase * cos_step + cos_phase * sin_step;
            cos_phase = next_cos;
            sin_phase = next_sin;
        }
        (real * real + imaginary * imaginary) / samples.len() as f64
    }

    /// 把渲染出的单通道样本按 S24_3LE 编码成 WAV（与生产落盘同一条编码路径）。
    fn encode_s24_3le_wav(samples: &[f64], sample_rate_hz: u32) -> Vec<u8> {
        let mut raw = Vec::with_capacity(samples.len() * 3);
        for sample in samples {
            let scaled = (sample * 8_388_608.0)
                .round()
                .clamp(-8_388_608.0, 8_388_607.0) as i32;
            let bytes = scaled.to_le_bytes();
            raw.extend_from_slice(&bytes[0..3]);
        }
        encode_wav_pcm24_interleaved(&raw, 1, sample_rate_hz)
    }

    /// ① <ch>:<low>-<high> 解析正确（含空格容错），不影响全局口径与其它通道。
    #[test]
    fn channel_band_argument_parses_one_channel_and_one_band() {
        let dir = temp_dir("ch-band-parse");
        let mut args = daemon_shaped_argv(&dir, "7");
        args.extend(argv(&["--channel-band", "7:20-200"]));
        let parsed = parse_argv(&args).expect("argv parses");
        assert_eq!(
            parsed.channel_bands,
            vec![ChannelBand {
                channel: 7,
                low_hz: 20.0,
                high_hz: 200.0,
            }]
        );
        assert!(parsed.channel_band_notes.is_empty(), "第一次给不该有提示");
        let config = resolve(&parsed, &MeasureEnv::default()).expect("config resolves");
        assert_eq!(config.effective_band(7), (20.0, 200.0));
        assert_eq!(config.band_origin(7), BandOrigin::ChannelArg);
        // 没列出的通道仍是 20 Hz–20 kHz 的老口径。
        assert_eq!(config.effective_band(0), (SWEEP_START_HZ, SWEEP_END_HZ));
        assert_eq!(config.band_origin(0), BandOrigin::Default);
        // 多个通道各给各的；奇怪的空格也不许解析失败。
        let mut multi = daemon_shaped_argv(&dir, "0,7");
        multi.extend(argv(&[
            "--channel-band",
            "0:20-80",
            "--channel-band",
            " 7 : 20 - 200 ",
        ]));
        let config = resolve(
            &parse_argv(&multi).expect("argv parses"),
            &MeasureEnv::default(),
        )
        .expect("config resolves");
        assert_eq!(config.effective_band(0), (20.0, 80.0));
        assert_eq!(config.effective_band(7), (20.0, 200.0));
        // 给了本次不测的通道：不生效，但必须留一条提示（不许静默）。
        let mut stray = daemon_shaped_argv(&dir, "7");
        stray.extend(argv(&["--channel-band", "3:20-200"]));
        let config = resolve(
            &parse_argv(&stray).expect("argv parses"),
            &MeasureEnv::default(),
        )
        .expect("config resolves");
        assert!(
            config
                .channel_band_notes
                .iter()
                .any(|line| line.contains("does not measure")),
            "{:?}",
            config.channel_band_notes
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ② 格式非法 / 频段越界一律拒绝，错误码与文案稳定（退出码都是 2）。
    ///
    /// 口径：通道那半是 E_MEASURE_CHANNEL（同 --channels），频率那半是 E_MEASURE_USAGE
    /// （同扫频范围的缺省口径 SWEEP_START_HZ/SWEEP_END_HZ）。
    #[test]
    fn channel_band_argument_rejects_malformed_and_out_of_range_values() {
        let dir = temp_dir("ch-band-bad");
        let cases: [(&str, &str, &str); 8] = [
            ("abc:20-200", E_MEASURE_CHANNEL, "non-integer channel"),
            ("22:20-200", E_MEASURE_CHANNEL, "outside 0..22"),
            ("7:200-20", E_MEASURE_USAGE, "needs low < high"),
            ("7:20", E_MEASURE_USAGE, "needs <low_hz>-<high_hz>"),
            ("7:0-200", E_MEASURE_USAGE, "outside (0, 24000]"),
            ("7:-5-100", E_MEASURE_USAGE, "outside (0, 24000]"),
            ("7:20-30000", E_MEASURE_USAGE, "outside (0, 24000]"),
            ("7:nan-200", E_MEASURE_USAGE, "outside (0, 24000]"),
        ];
        for (value, code, fragment) in cases {
            let mut args = daemon_shaped_argv(&dir, "7");
            args.extend(argv(&["--channel-band", value]));
            let error = expect_error(&args, &MeasureEnv::default());
            assert_eq!(error.code, code, "{value:?}");
            assert_eq!(error.exit_code, 2, "{value:?}");
            assert!(
                error.message.contains("--channel-band"),
                "{value:?}: 文案没点名选项: {}",
                error.message
            );
            assert!(
                error.message.contains(fragment),
                "{value:?}: 文案里缺 {fragment:?}: {}",
                error.message
            );
        }
        assert!(!dir.join(TOOL_RECEIPT_FILE).exists(), "解析失败不写回执");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ③ 同一个通道给两次频段：后者覆盖前者，而且留一条提示（不许静默）。
    #[test]
    fn repeated_channel_band_keeps_the_last_band_and_reports_the_override() {
        let dir = temp_dir("ch-band-dup");
        let mut args = daemon_shaped_argv(&dir, "7");
        args.extend(argv(&[
            "--channel-band",
            "7:20-200",
            "--channel-band",
            "7:40-160",
        ]));
        let parsed = parse_argv(&args).expect("argv parses");
        assert_eq!(parsed.channel_bands.len(), 1, "同一通道只留一条");
        assert_eq!(
            parsed.channel_bands[0],
            ChannelBand {
                channel: 7,
                low_hz: 40.0,
                high_hz: 160.0,
            },
            "后者覆盖前者"
        );
        assert_eq!(parsed.channel_band_notes.len(), 1, "覆盖必须留痕");
        let note = &parsed.channel_band_notes[0];
        assert!(
            note.contains("given more than once"),
            "提示文案要稳定可检索: {note}"
        );
        assert!(note.contains("keeping 40..160"), "{note}");
        assert!(note.contains("earlier 20..200"), "{note}");
        // 有效频段取最后一个值。
        let config = resolve(&parsed, &MeasureEnv::default()).expect("config resolves");
        assert_eq!(config.effective_band(7), (40.0, 160.0));
        // 提示要进回执 warnings（cmd 另有一份 eprintln 到 stderr）。
        let mut log = |_text: &str| {};
        let outcome = run(&config, &mut log).expect("fake measurement succeeds");
        assert!(
            outcome
                .warnings
                .iter()
                .any(|line| line.contains("given more than once")),
            "warnings 里没有重复覆盖的提示: {:?}",
            outcome.warnings
        );
        let receipt_text = std::fs::read_to_string(&outcome.receipt_path).expect("read receipt");
        assert!(receipt_text.contains("given more than once"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ④ 回归：不给 --channel-band 时，所有通道的有效频段就是老路径（20 Hz–20 kHz / 10 ms fade）。
    #[test]
    fn channels_without_a_band_keep_the_global_sweep_range() {
        let dir = temp_dir("ch-band-regression");
        let config = resolve(
            &parse_argv(&daemon_shaped_argv(&dir, "0,2")).expect("argv parses"),
            &MeasureEnv::default(),
        )
        .expect("config resolves");
        assert!(config.channel_bands.is_empty());
        let devices = build_devices(&config).expect("devices");
        for channel in [0u32, 2u32] {
            assert_eq!(
                config.effective_band(channel),
                (SWEEP_START_HZ, SWEEP_END_HZ)
            );
            assert_eq!(config.band_origin(channel), BandOrigin::Default);
            // 老路径的 fade 就是 DEFAULT_FADE_MS，不因为带了频段概念而变。
            assert_eq!(config.effective_fade_ms(channel), DEFAULT_FADE_MS);
            // 渲染出来的 SweepConfig 与老路径逐字一致：频率、fade、时长、遍数、gap 全是常量。
            let sweep = build_sweep(&config, &devices, channel).expect("sweep config");
            assert_eq!(sweep.stimulus.start_hz, SWEEP_START_HZ);
            assert_eq!(sweep.stimulus.end_hz, SWEEP_END_HZ);
            assert_eq!(sweep.stimulus.fade_ms, DEFAULT_FADE_MS);
            assert_eq!(sweep.stimulus.seconds, config.sweep_seconds);
            assert_eq!(sweep.stimulus.repeats, config.repeats);
            assert_eq!(
                sweep.stimulus.repeat_gap_seconds,
                ACOUSTIC_REPEAT_GAP_SECONDS
            );
            // 回执口径的同一个入口也是老值。
            let stimulus = config.effective_sweep(channel);
            assert_eq!(
                (stimulus.start_hz, stimulus.end_hz),
                (SWEEP_START_HZ, SWEEP_END_HZ)
            );
            assert_eq!(stimulus.fade_ms, DEFAULT_FADE_MS);
        }
        // 真跑一遍：根键 sweep 一个字都不动，captures 里的值也是老口径。
        let outcome = run_fake(&dir, "0,2");
        let receipt =
            Json::parse(&std::fs::read_to_string(&outcome.receipt_path).expect("read receipt"))
                .expect("receipt is JSON");
        let root_sweep = receipt.get("sweep").expect("root sweep");
        assert_eq!(root_sweep.get_f64("start_hz"), Some(SWEEP_START_HZ));
        assert_eq!(root_sweep.get_f64("end_hz"), Some(SWEEP_END_HZ));
        assert_eq!(root_sweep.get_f64("fade_ms"), Some(DEFAULT_FADE_MS));
        for capture in receipt.get_arr("captures").expect("captures array") {
            let sweep = capture.get("sweep").expect("capture sweep");
            assert_eq!(sweep.get_f64("start_hz"), Some(SWEEP_START_HZ));
            assert_eq!(sweep.get_f64("end_hz"), Some(SWEEP_END_HZ));
            assert_eq!(sweep.get_f64("fade_ms"), Some(DEFAULT_FADE_MS));
            assert_eq!(capture.get_f64("level_dbfs"), Some(DEFAULT_LEVEL_DBFS));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// ⑤ 回执每个 capture 都带自己的 stimulus（level_dbfs + sweep），与逐通道/全局参数一致。
    #[test]
    fn receipt_captures_carry_their_own_stimulus_description() {
        let dir = temp_dir("ch-band-receipt");
        let mut args = daemon_shaped_argv(&dir, "0,7");
        args.extend(argv(&[
            "--channel-band",
            "7:20-200",
            "--channel-level-dbfs",
            "7:-47",
        ]));
        let config = resolve(
            &parse_argv(&args).expect("argv parses"),
            &MeasureEnv::default(),
        )
        .expect("config resolves");
        // 0.1 s 的扫频装不下 20 Hz 的 5 个周期（250 ms）：fade 被截到 1/4 时长 = 25 ms，
        // 而且必须留痕（带外抑制只做到一部分）。
        assert_eq!(config.effective_fade_ms(7), 25.0);
        assert!(
            config
                .channel_band_notes
                .iter()
                .any(|line| line.contains("capped")),
            "{:?}",
            config.channel_band_notes
        );
        let mut log = |_text: &str| {};
        let outcome = run(&config, &mut log).expect("fake measurement succeeds");
        let receipt_text = std::fs::read_to_string(&outcome.receipt_path).expect("read receipt");
        let receipt = Json::parse(&receipt_text).expect("receipt is JSON");
        let captures = receipt.get_arr("captures").expect("captures array");
        assert_eq!(captures.len(), 2);
        // 通道 0：没给频段/电平 -> 根键口径的老值。
        let plain = &captures[0];
        assert_eq!(plain.get_f64("channel"), Some(0.0));
        assert_eq!(plain.get_f64("level_dbfs"), Some(DEFAULT_LEVEL_DBFS));
        let sweep = plain.get("sweep").expect("capture sweep");
        assert_eq!(sweep.get_f64("start_hz"), Some(SWEEP_START_HZ));
        assert_eq!(sweep.get_f64("end_hz"), Some(SWEEP_END_HZ));
        assert_eq!(sweep.get_f64("fade_ms"), Some(DEFAULT_FADE_MS));
        assert_eq!(sweep.get_f64("seconds"), Some(config.sweep_seconds));
        assert_eq!(sweep.get_f64("repeats"), Some(f64::from(DEFAULT_REPEATS)));
        assert_eq!(
            sweep.get_f64("repeat_gap_seconds"),
            Some(ACOUSTIC_REPEAT_GAP_SECONDS)
        );
        assert_eq!(sweep.get_f64("pre_seconds"), Some(config.pre_seconds));
        assert_eq!(sweep.get_f64("post_seconds"), Some(config.post_seconds));
        // 通道 7：带限 + 逐通道电平，全部是本通道的实际值。
        let banded = &captures[1];
        assert_eq!(banded.get_f64("channel"), Some(7.0));
        assert_eq!(banded.get_f64("level_dbfs"), Some(-47.0));
        let sweep = banded.get("sweep").expect("capture sweep");
        assert_eq!(sweep.get_f64("start_hz"), Some(20.0));
        assert_eq!(sweep.get_f64("end_hz"), Some(200.0));
        assert_eq!(sweep.get_f64("seconds"), Some(config.sweep_seconds));
        assert_eq!(sweep.get_f64("fade_ms"), Some(25.0));
        assert_eq!(sweep.get_f64("repeats"), Some(f64::from(DEFAULT_REPEATS)));
        assert_eq!(
            sweep.get_f64("repeat_gap_seconds"),
            Some(ACOUSTIC_REPEAT_GAP_SECONDS)
        );
        assert_eq!(sweep.get_f64("pre_seconds"), Some(config.pre_seconds));
        assert_eq!(sweep.get_f64("post_seconds"), Some(config.post_seconds));
        // 根键 sweep / level_dbfs / schema 一律不动（旧消费者与 daemon 的 parse_tool_receipt）。
        assert_eq!(receipt.get_str("schema"), Some(TOOL_RECEIPT_SCHEMA));
        assert_eq!(receipt.get_f64("level_dbfs"), Some(DEFAULT_LEVEL_DBFS));
        let root_sweep = receipt.get("sweep").expect("root sweep");
        assert_eq!(root_sweep.get_f64("start_hz"), Some(SWEEP_START_HZ));
        assert_eq!(root_sweep.get_f64("end_hz"), Some(SWEEP_END_HZ));
        assert_eq!(root_sweep.get_f64("fade_ms"), Some(DEFAULT_FADE_MS));
        // 新字段里的整数必须按 daemon 的读法写成 JSON 整数（as_u64）。
        assert_json_integer_everywhere(&receipt_text, "repeats");
        // --json 的 stdout 结果同源同值。
        let result = Json::parse(&outcome.to_json().to_compact()).expect("result is JSON");
        let result_captures = result.get_arr("captures").expect("result captures");
        assert_eq!(result_captures.len(), 2);
        assert_eq!(result_captures[1].get_f64("level_dbfs"), Some(-47.0));
        assert_eq!(
            result_captures[1]
                .get("sweep")
                .and_then(|sweep| sweep.get_f64("end_hz")),
            Some(200.0)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// ⑥ 带限渲染真的带限：写出来的 WAV 带外能量比带内平均功率低 >= 40 dB。
    ///
    /// 判据来自 T369 任务口径：high*1.5 与 low/2 两处的单点功率都比带内平均功率低 40 dB 以上。
    /// 这条同时盯着「fade 必须按频段加长」——10 ms fade 时 10 Hz 只有 -14 dB，会在这里判红。
    #[test]
    fn banded_sweep_render_is_really_band_limited() {
        let dir = temp_dir("ch-band-fft");
        let mut args = daemon_shaped_argv(&dir, "7");
        // 真实口径的扫频时长：0.1 s 装不下 20 Hz 的 5 个周期 fade，带限做不到 40 dB。
        set_option(&mut args, "--sweep-seconds", "1.0");
        args.extend(argv(&["--channel-band", "7:20-200"]));
        let config = resolve(
            &parse_argv(&args).expect("argv parses"),
            &MeasureEnv::default(),
        )
        .expect("config resolves");
        let devices = build_devices(&config).expect("devices");
        // 频段与 fade 都只有一个入口：20-200 的低端 20 Hz -> 5 个周期 = 250 ms fade。
        assert_eq!(config.effective_band(7), (20.0, 200.0));
        assert_eq!(config.effective_fade_ms(7), 250.0);
        let rendered = render_sweep_samples(&config, &devices, 7);
        assert!(!rendered.is_empty());

        // 渲染出来的 WAV（S24_3LE；量化 1/2^23 约 -138 dBFS，不会改变 40 dB 的结论）。
        let wav_bytes = encode_s24_3le_wav(&rendered, config.sample_rate_hz);
        let wav_path = dir.join("banded-sweep.wav");
        std::fs::write(&wav_path, &wav_bytes).expect("write rendered wav");
        let info = khaen_sound::wav::read(&wav_path).expect("rendered wav parses");
        assert_eq!((info.channels, info.bits), (1, 24));
        assert_eq!(info.sample_rate, config.sample_rate_hz);
        let decoded = khaen_calibration::measure::decode_s24_3le(
            &info.bytes[info.data_offset..],
            1,
            khaen_calibration::measure::ChannelSelection::Single(0),
        )
        .expect("decode rendered wav");
        let samples = decoded.samples;
        assert_eq!(samples.len(), rendered.len());

        // 峰值就是该通道的驱动电平（-30 dBFS）：带限不是把扫频播成静音。
        let expected_peak = 10f64.powf(DEFAULT_LEVEL_DBFS / 20.0);
        let peak = samples.iter().fold(0.0f64, |acc, s| acc.max(s.abs()));
        assert!(
            (peak - expected_peak).abs() / expected_peak < 1e-2,
            "峰值 {peak} 不在驱动电平 {expected_peak} 附近"
        );

        // 带内平均功率：带内（20*1.2 .. 200*0.8 Hz）对数等间隔取 16 个频点。
        let sample_rate_hz = f64::from(config.sample_rate_hz);
        let bins = 16usize;
        let mut in_band = 0.0f64;
        for index in 0..bins {
            let u = index as f64 / (bins - 1) as f64;
            let hz = 24.0 * (160.0f64 / 24.0).powf(u);
            in_band += dft_bin_power(&samples, sample_rate_hz, hz);
        }
        let in_band = in_band / bins as f64;
        assert!(in_band > 0.0, "带内没有能量，扫频没渲染出来");
        for (label, hz) in [("high_hz * 1.5", 200.0 * 1.5), ("low_hz / 2", 20.0 / 2.0)] {
            let power = dft_bin_power(&samples, sample_rate_hz, hz);
            let down_db = 10.0 * (in_band / power).log10();
            assert!(
                down_db >= 40.0,
                "{label}（{hz} Hz）只比带内平均功率低 {down_db:.1} dB：带限没做到（要求 >= 40 dB）"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
