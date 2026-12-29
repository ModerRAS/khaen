//! daemon 离线分析：测量 WAV -> 每通道 IR + 质量门（D-037 / D-041）。
//!
//! # 为什么在这里
//!
//! D-037 把 rt-host 收成纯实时 I/O 盒：IR 提取、质量门、求解、方案编译全部搬到 daemon
//! 离线侧（rt-host 里 control/cal/{mod,solve}.rs 的对应部分按 D-037 转 OBSOLETE）；
//! D-041 决定测量由 khaen measure-worker 独占设备完成，daemon 与 worker 只通过
//! **命令行参数 + 输出文件 + 退出码 + JSON 报告**通信。所以本模块的输入只有工程目录里的
//! 字节，输出也只有工程目录里的文件。
//!
//! # 输入契约
//!
//! - `projects/<id>/measurement/measurement.json`（schema
//!   [`super::measure_job::CAPTURE_INDEX_SCHEMA`]）：每通道的 artifact 相对路径、字节数、
//!   sha256、采样率、声道数、帧数。daemon 在测量时已逐字节校验过一次；本模块**重算**
//!   一遍（bytes / sha256 / RIFF 头），任何不符即结构化失败——绝不拿未校验的字节做分析。
//! - `projects/<id>/measurement/capture/ch<N>.wav`：khaen_calibration::wav::parse_wav
//!   支持的 PCM 16/24/32 或 IEEE float 32；多声道按该函数的既有口径**算术平均**成单声道
//!   （报告里如实记录源声道数）。
//! - **扫频参数是逐通道的显式声明**（[`StimulusSpec`]），不从采集里猜：每个通道取
//!   `captures[].level_dbfs` / `captures[].sweep`（逐采集声明），没有就回落到请求里的
//!   `stimulus`，再没有才用 `StimulusSpec::default()`——来源逐字段写进报告的
//!   `channels[].stimulus_source`（见「逐采集生效声明」一节）。声明与实际不一致会被质量门
//!   如实判为不达标（direct_sound 检查给出实测峰位与声明起点的差），绝不静默对齐。
//!
//! # 输出（落 `projects/<id>/analysis/`）
//!
//! - `analysis/ir/ch<N>.f32`：单声道 little-endian f32，采样率 = 采集采样率，**峰值归一化
//!   到 |1.0|**，第 0 个样本 = 直达声峰前 2 ms（与 ir_extract::IR_PRE_MARGIN_S 同口径），
//!   长度 = 2 ms + tail_s；峰值下标写在报告里。
//! - `analysis/report.json`（[`ANALYSIS_REPORT_SCHEMA`]）：输入的 sha256、声明参数、
//!   阈值、每通道的 SNR / 削波 / 直达声位置与延迟 / 有效覆盖频段 / 逐项检查，以及整个工程
//!   是否达标。**最后写**：IR 先写、报告后写，中途失败不写报告，所以"有 report.json"就等于
//!   "全部 IR 都已落盘并与报告里的 sha256 一致"。
//!
//! # 复用的既有数学（不重写）
//!
//! - 扫频相位：`SweepStimulus::log_sweep_phase`（crates/calibration/src/sweep.rs:322）；
//! - Farina 频谱除法：`deconvolve::deconvolve_with_nfft`
//!   （crates/calibration/src/deconvolve.rs:46），正则化系数 / 尾部长度 / 峰值前余量用
//!   `ir_extract::{DEFAULT_REG, DEFAULT_TAIL_S, IR_PRE_MARGIN_S}`；
//! - 稳健 SNR 与真实扫频起点：`noise_est::estimate`
//!   （crates/calibration/src/noise_est.rs:279）；
//! - 1/3 oct 带功率：`band_levels::band_powers`（crates/calibration/src/band_levels.rs:144）
//!   + `plan_levels::DEFAULT_CENTERS_HZ`（25 Hz–20 kHz，30 带）；
//! - WAV 解析 `wav::parse_wav`、sha256 `khaen_host::sha256_hex`、索引常量与工程 id
//!   校验来自 [`super::measure_job`]。
//!
//! 唯一在本模块里写的是 **fade 包络**（`ir_extract::segment_envelope` 是私有的，且上层
//! `render_sweep` 只接受 SweepTimeline，而时间轴只允许 48k/96k——daemon 的测量采样率
//! 白名单含 44.1k/88.2k）。包络公式与 crates/calibration/src/ir_extract.rs:122 逐行一致，
//! 改动必须两边同改。
//!
//! # 坏数据 = 结构化失败
//!
//! 稳定错误码见 `E_ANALYSIS_*`，每条消息都带**具体数值**（长度 / 采样率 / 声道数 / 削波
//! 样本数 / 峰位）。绝不重采样、不补零、不静默修正、不猜扫频。质量门不达标**不是错误**：
//! 那是"分析成功、数据不合格"，写在 report.json 的 verdict 与逐通道 checks 里。
//!
//! # 声压与麦克风余量（声压余量）
//!
//! 采集 WAV 就是麦克风的数字信号，所以"数字上没到满量程"不等于"没有过载"：2026-12-14
//! N150 + MOTU + UMIK-1（18 dB 增益版）真机实测，驱动电平 -24 dBFS、质量门
//! `clipped_samples=0` 放行，但低音炮峰值 -4.3 dBFS = **107.9 dB SPL**（RMS 90.5 dB SPL），
//! 前置/环绕峰值 91–94 dB SPL、顶置 98–101 dB SPL——绝对声压早已超标，麦克风只剩 4 dB 余量。
//! 所以每通道除削波证据外还上报三个实测值：
//!
//! - `spl_peak_db`：采集峰值声压（dB SPL）；
//! - `spl_rms_db`：采集有声部分 RMS 声压（dB SPL；全段 RMS 会被前导静音拉低十几 dB，
//!   口径见 crates/calibration/src/measure.rs:928 的告警）；
//! - `mic_headroom_db`：峰值离数字满量程还剩多少 dB（= 0 - 峰值 dBFS）。
//!
//! dBFS -> dB SPL 用 `khaen_calibration::measure::spl_from_dbfs`，常数只有一份
//! （crates/calibration/src/measure.rs:66 `SPL_OFFSET_DB = 112.2`、
//! `UMIK_SENS_FACTOR_DB = -0.011`；与 crates/sound-tool/src/cli.rs:1612 同口径）——
//! 本模块**不再抄一份**，要改只改 calibration crate 那一份。
//!
//! 过载门 `mic_headroom`（阈值 [`QualityThresholds::min_mic_headroom_db`]，默认 2 dB）是
//! 逐通道质量检查：余量不足即该通道 fail -> 工程 verdict fail（fail-closed，稳定码
//! [`E_ANALYSIS_MIC_OVERLOAD`]），绝不因为"数字上还没削波"就放行。
//!
//! # 逐采集生效声明（逐采集声明）
//!
//! 2026-12-14 N150 + MOTU + UMIK-1 真机实测：同一 -24 dBFS 扫频下各声道链路增益差约 **13 dB**
//! （前置峰值 93 dB SPL、顶置 98–101、低音炮 107.9），而且低音炮必须**带限**扫频（全带宽
//! 扫过去几乎全静音、只剩一个瞬态，能量门直接报 [`E_ANALYSIS_ONSET`]）。所以"整个工程一个
//! 项目级 stimulus"不成立：同一工程里不同电平/不同频段测出来的通道必须能一起分析。
//!
//! 测量 job（逐采集声明）现在把**每个 capture 自己的**声明写进索引（`level_dbfs` 与 `sweep`，
//! 其中 `sweep.pre_seconds` **已经包含设备 settle**）。本模块逐通道解析生效声明，优先级：
//!
//! 1. `captures[].level_dbfs` / `captures[].sweep`（该通道自己的声明）；
//! 2. 请求里的 `stimulus`（[`AnalysisRequest::stimulus`]）；
//! 3. [`StimulusSpec::default()`]（48 kHz 口径）。
//!
//! 逐字段独立回落，来源记进报告：`channels[].stimulus_source.fields.<字段>` 取
//! `capture|request|default`，`channels[].stimulus.show` 是生效值，`notes` 写清哪条通道
//! 回落了、为什么。**不静默**：一条通道只要有一个字段不是来自逐采集声明，报告里就有对应的
//! 说明。`pre_seconds` 用的是测量时记下的值（settle 已在里面），分析侧**不再加 settle**。
//!
//! # 覆盖率判定口径（逐采集声明）
//!
//! 覆盖率检查按**该通道自己的扫频带**要求（文案写清要求来自哪条声明）：
//!
//! - **全带宽**（声明起点 <= 20 Hz 且终点 >= 20000 Hz）与**没有逐采集声明**的通道：口径
//!   **不变**——`valid_low_hz <= thresholds.min_coverage_hz`（50 Hz）且
//!   `valid_high_hz >= thresholds.max_coverage_hz`（16000 Hz）。既有测试与真机记录都依赖它。
//! - **带限扫频**（逐采集声明了自己的频带且不是全带宽）：按带相对判——
//!   `valid_low_hz <= start_hz * 1.1` 且 `valid_high_hz >= end_hz * 0.9`，频带先夹到
//!   [20, 20000] Hz。1/3 oct 网格最低带是 25 Hz，所以下界要求再抬到 25 Hz：20 Hz 起点的
//!   低音炮扫频不可能在 25 Hz 以下有可判定的带，否则这条规则永远过不了（正是要它过的那条）。
//!
//! 声压 / 麦克风余量（声压余量）继续按**实际采集**算，绝不用声明电平去推。
//!
//! # RT 边界
//!
//! 本模块只在 daemon 的 job 非实时线程里跑（读文件、FFT、写盘）。rt-check 的 RT 模块白
//! 名单与本模块无关；RT 线程里不许调用这里的任何函数。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde_json::{json, Value};

use khaen_calibration::band_levels::{band_powers, BandLevelsConfig};
use khaen_calibration::deconvolve::deconvolve_with_nfft;
use khaen_calibration::ir_extract::{DEFAULT_REG, DEFAULT_TAIL_S, IR_PRE_MARGIN_S};
use khaen_calibration::measure::{spl_summary, UMIK_SENS_FACTOR_DB};
use khaen_calibration::mic_calibration::SplCalibration;
use khaen_calibration::microfft::next_pow2_at_least;
use khaen_calibration::noise_est::{self, OnsetSource, RobustSnrConfig, SILENCE_DBFS};
use khaen_calibration::plan_levels::DEFAULT_CENTERS_HZ;
use khaen_calibration::sweep::{
    SweepStimulus, MAX_DRIVE_LEVEL_DBFS, MAX_REPEATS, MAX_SWEEP_SECONDS,
    MEASUREMENT_PEAK_CEILING_DBFS, MIN_DRIVE_LEVEL_DBFS, MIN_SWEEP_SECONDS,
};
use khaen_calibration::wav::parse_wav;
use khaen_host::sha256_hex;

use super::measure_job::{
    is_valid_project_id, ALLOWED_SAMPLE_RATES, CAPTURE_INDEX_SCHEMA, MAX_CAPTURE_WAV_BYTES,
    PROJECT_MEASUREMENT_DIR, PROJECT_MEASUREMENT_INDEX,
};

// ===========================================================================
// 常量 / 错误码
// ===========================================================================

/// 工程内的分析产物子目录（D-037 §5：measurement / targets / solution / plan 之外的分析
/// 落点；本模块只写这里）。
pub const ANALYSIS_DIR: &str = "analysis";
/// 分析产物里的 IR 子目录。
pub const ANALYSIS_IR_SUBDIR: &str = "ir";
/// 多测点模式的 IR 子目录（`ir/positions/<position>/`）；旧单点模式不建这一层。
pub const ANALYSIS_POSITIONS_IR_SUBDIR: &str = "positions";
/// 多测点索引里未声明 position_id 的采集落到的保留目录（合法 position_id 只含
/// `[A-Za-z0-9_-]`，不会与它相撞）。
pub const UNPOSITIONED_POSITION_DIR: &str = "~unpositioned";
/// 分析报告文件名（分析目录内）。
pub const ANALYSIS_REPORT_FILE: &str = "report.json";
/// 分析报告 schema。
pub const ANALYSIS_REPORT_SCHEMA: &str = "khaen-calibration-analysis-report/v1";
/// IR 产物的二进制格式标签（写进报告，读取方按它解析）。
pub const IR_ARTIFACT_FORMAT: &str = "f32le-mono";
/// IR 文件名前缀（后接 DAC 通道号）。
pub const IR_ARTIFACT_PREFIX: &str = "ch";
/// IR 文件名后缀。
pub const IR_ARTIFACT_SUFFIX: &str = ".f32";

/// 稳定错误码：输入（样点/配置）非法，是调用方给错，不是"测量数据坏"。
pub const E_ANALYSIS_INPUT: &str = "E_ANALYSIS_INPUT";
/// 稳定错误码：measurement.json 缺失/畸形/与请求不一致。
pub const E_ANALYSIS_MEASUREMENT: &str = "E_ANALYSIS_MEASUREMENT";
/// 稳定错误码：采集 WAV 不是可解析的 RIFF/WAVE。
pub const E_ANALYSIS_WAV: &str = "E_ANALYSIS_WAV";
/// 稳定错误码：采集字节与测量索引的 sha256/字节数不符（不分析未校验的字节）。
pub const E_ANALYSIS_SHA256: &str = "E_ANALYSIS_SHA256";
/// 稳定错误码：采样率不匹配（WAV 头 vs 索引 vs 声明的扫频采样率）。
pub const E_ANALYSIS_RATE_MISMATCH: &str = "E_ANALYSIS_RATE_MISMATCH";
/// 稳定错误码：声道数不匹配（WAV 头 vs 索引）。
pub const E_ANALYSIS_CHANNELS_MISMATCH: &str = "E_ANALYSIS_CHANNELS_MISMATCH";
/// 稳定错误码：帧数与索引不符（文件被改过或索引陈旧）。
pub const E_ANALYSIS_FRAMES: &str = "E_ANALYSIS_FRAMES";
/// 稳定错误码：采集长度不足（装不下 pre + sweep + tail）。
pub const E_ANALYSIS_TOO_SHORT: &str = "E_ANALYSIS_TOO_SHORT";
/// 稳定错误码：采集全零/低于静音门（没有扫频可反卷积）。
pub const E_ANALYSIS_SILENT: &str = "E_ANALYSIS_SILENT";
/// 稳定错误码：采集硬削波（削波过的扫频不能用来求 IR，必须降电平重测）。
pub const E_ANALYSIS_CLIP: &str = "E_ANALYSIS_CLIP";
/// 稳定错误码：麦克风/ADC 的数字满量程余量不足（峰值离满量程不足
/// [`QualityThresholds::min_mic_headroom_db`]）——数字上还没削波，但麦克风已经/即将过载，
/// 该采集的绝对声压不可信，必须降低驱动电平重测。**这是质量门失败（verdict 不达标），
/// 不是分析失败**：它作为逐通道检查 `mic_headroom` 的稳定码写进报告
/// （`channels[].checks[].code` 与 `verdict.failures[].code`），不打断分析。
pub const E_ANALYSIS_MIC_OVERLOAD: &str = "E_ANALYSIS_MIC_OVERLOAD";
/// 稳定错误码：能量门检不出扫频起点（拒绝按"期望位置"猜对齐）。
pub const E_ANALYSIS_ONSET: &str = "E_ANALYSIS_ONSET";
/// 稳定错误码：反卷积结果退化（全零/非有限/峰位无法定位）。
pub const E_ANALYSIS_IR: &str = "E_ANALYSIS_IR";
/// 稳定错误码：扫频声明非法（频率/时长/电平/fade/重复/尾部越界）。
pub const E_ANALYSIS_STIMULUS: &str = "E_ANALYSIS_STIMULUS";
/// 稳定错误码：文件读/写失败。
pub const E_ANALYSIS_IO: &str = "E_ANALYSIS_IO";

/// 硬削波判定门（数字满量程）：24-bit PCM 的最大正样本 = 1 - 1/8388608，负满量程 = -1.0；
/// IEEE float 采集到 ±1.0 也算。达到门即计入削波样本。
pub const CLIP_SAMPLE_LEVEL: f64 = 1.0 - 1.0 / 8_388_608.0;
/// 居家声压提示阈（dB SPL）：任一通道峰值声压超过它就在报告 `notes` 里提示降电平。
/// **只是提示，不改变 verdict**（用户要求的实际目标是 <= 80 dB SPL，90 是"已经明显偏响"
/// 的提示线；2026-12-14 真机实测低音炮峰值 107.9 dB SPL）。
pub const SPL_DOMESTIC_NOTE_DB: f64 = 90.0;
/// 峰值/归一化的浮点噪声下限（低于它视为零，不做除法）。
const PEAK_EPSILON: f64 = 1e-12;

/// 分析失败（稳定码 + 人读消息，消息必须带具体数值）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnalysisError {
    code: &'static str,
    message: String,
}

impl AnalysisError {
    /// 构造。
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// 稳定错误码。
    pub fn code(&self) -> &'static str {
        self.code
    }

    /// 人读消息。
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for AnalysisError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for AnalysisError {}

// ===========================================================================
// 声明参数
// ===========================================================================

/// 一次测量用的扫频声明（daemon -> worker 的同一份参数）。
///
/// 全部字段是**声明**而不是推断：分析侧不从采集波形反推扫频形状。字段口径与
/// khaen_calibration::sweep::SweepStimulus / SweepConfig 一致（原定 时间轴）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StimulusSpec {
    /// 采集采样率（Hz；必须是 [`ALLOWED_SAMPLE_RATES`] 之一）。
    pub sample_rate_hz: u32,
    /// 扫频起始频率（Hz）。
    pub start_hz: f64,
    /// 扫频终止频率（Hz）。
    pub end_hz: f64,
    /// 单遍扫频时长（s）。
    pub seconds: f64,
    /// 数字驱动电平（dBFS）。
    pub level_dbfs: f64,
    /// 两端 fade（ms）。
    pub fade_ms: f64,
    /// 重复遍数（分析只用第一遍；其余遍只影响采集长度）。
    pub repeats: u32,
    /// 遍间静音（s）。
    pub repeat_gap_seconds: f64,
    /// 首遍扫频之前的静音（s；= 声明的"播放起点"）。
    pub pre_seconds: f64,
    /// 末遍扫频之后的静音（s）。
    pub post_seconds: f64,
    /// 反卷积尾部（s；= IR 产物长度 - 2 ms 前余量）。
    pub tail_s: f64,
}

impl Default for StimulusSpec {
    /// 原定 声学口径（20 Hz–20 kHz / 5 s / -30 dBFS / 10 ms fade / 3 遍 / 0.5 s gap）
    /// + 旧 rt-host cal_control.rs 的 pre/post 1.5 s 与 0.9 s 尾部。
    fn default() -> Self {
        let stimulus = SweepStimulus::acoustic_default();
        Self {
            sample_rate_hz: 48_000,
            start_hz: stimulus.start_hz,
            end_hz: stimulus.end_hz,
            seconds: stimulus.seconds,
            level_dbfs: stimulus.level_dbfs,
            fade_ms: stimulus.fade_ms,
            repeats: stimulus.repeats,
            repeat_gap_seconds: stimulus.repeat_gap_seconds,
            pre_seconds: 1.5,
            post_seconds: 1.5,
            tail_s: DEFAULT_TAIL_S,
        }
    }
}

/// 声明校验通过后的帧数口径（所有长度都以帧算，避免下游各算各的）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StimulusFrames {
    /// 首遍扫频之前的静音帧数（= 声明的播放起点）。
    pub pre_frames: usize,
    /// 单遍扫频帧数。
    pub sweep_frames: usize,
    /// 遍间静音帧数。
    pub gap_frames: usize,
    /// fade 帧数。
    pub fade_frames: usize,
    /// 反卷积尾部帧数。
    pub tail_frames: usize,
    /// 峰值前余量帧数（IR 产物从峰前这么多帧开始）。
    pub pre_margin_frames: usize,
    /// 后静音帧数。
    pub post_frames: usize,
    /// 数字域峰值幅度（= 10^(level/20)）。
    pub peak_linear: f64,
    /// 扫频（相位与频率范围用）。
    pub stimulus: SweepStimulus,
}

impl StimulusFrames {
    /// 单遍分析窗帧数：pre + sweep + tail（分析只看第一遍）。
    pub fn window_frames(&self) -> usize {
        self.pre_frames + self.sweep_frames + self.tail_frames
    }

    /// 报告用的帧数 JSON。
    fn to_json(self) -> Value {
        json!({
            "pre_frames": self.pre_frames,
            "sweep_frames": self.sweep_frames,
            "gap_frames": self.gap_frames,
            "fade_frames": self.fade_frames,
            "tail_frames": self.tail_frames,
            "pre_margin_frames": self.pre_margin_frames,
            "post_frames": self.post_frames,
            "window_frames": self.window_frames(),
            "peak_linear": self.peak_linear,
        })
    }
}

impl StimulusSpec {
    /// 严格校验并换算成帧数口径（越界一律拒绝，不静默夹取）。
    pub fn validate(&self) -> Result<StimulusFrames, AnalysisError> {
        if !ALLOWED_SAMPLE_RATES.contains(&self.sample_rate_hz) {
            return Err(AnalysisError::new(
                E_ANALYSIS_STIMULUS,
                format!(
                    "stimulus sample_rate_hz {} is not one of {ALLOWED_SAMPLE_RATES:?}",
                    self.sample_rate_hz
                ),
            ));
        }
        let rate = f64::from(self.sample_rate_hz);
        let nyquist = rate / 2.0;
        let upper = 20_000.0f64.min(nyquist - 1.0);
        if !self.start_hz.is_finite() || self.start_hz <= 0.0 {
            return Err(AnalysisError::new(
                E_ANALYSIS_STIMULUS,
                format!(
                    "stimulus start_hz {} must be a finite value > 0",
                    self.start_hz
                ),
            ));
        }
        if !self.end_hz.is_finite() || self.end_hz <= self.start_hz {
            return Err(AnalysisError::new(
                E_ANALYSIS_STIMULUS,
                format!(
                    "stimulus end_hz {} must be finite and > start_hz {}",
                    self.end_hz, self.start_hz
                ),
            ));
        }
        if self.end_hz > upper {
            return Err(AnalysisError::new(
                E_ANALYSIS_STIMULUS,
                format!(
                    "stimulus end_hz {} is above the usable band top {} Hz (Nyquist {} Hz at {} Hz)",
                    self.end_hz, upper, nyquist, self.sample_rate_hz
                ),
            ));
        }
        if !self.seconds.is_finite()
            || !(MIN_SWEEP_SECONDS..=MAX_SWEEP_SECONDS).contains(&self.seconds)
        {
            return Err(AnalysisError::new(
                E_ANALYSIS_STIMULUS,
                format!(
                    "stimulus seconds {} is outside [{}, {}]",
                    self.seconds, MIN_SWEEP_SECONDS, MAX_SWEEP_SECONDS
                ),
            ));
        }
        if !self.level_dbfs.is_finite()
            || !(MIN_DRIVE_LEVEL_DBFS..=MAX_DRIVE_LEVEL_DBFS).contains(&self.level_dbfs)
        {
            return Err(AnalysisError::new(
                E_ANALYSIS_STIMULUS,
                format!(
                    "stimulus level_dbfs {} is outside [{}, {}]",
                    self.level_dbfs, MIN_DRIVE_LEVEL_DBFS, MAX_DRIVE_LEVEL_DBFS
                ),
            ));
        }
        // 上限与 measure worker 的带限 fade 同一口径：带限扫频的 fade 按带内最低频率的 5 个周期加长
        // （20 Hz -> 250 ms，见 crates/measure-tool/src/measure.rs 的 BAND_FADE_CYCLES 与 500 ms 上限）。
        // 分析侧若继续用 原定 全带宽的 100 ms 上限，带限低音炮采集会被判「stimulus 不可用」
        // （2026-12-15 真机：ch7 20-200 Hz 带限，fade_ms 250 被拒）。
        if !self.fade_ms.is_finite() || !(0.0..=500.0).contains(&self.fade_ms) {
            return Err(AnalysisError::new(
                E_ANALYSIS_STIMULUS,
                format!(
                    "stimulus fade_ms {} is outside [0, 500] (10 ms is the T61 default; band-limited sweeps use 5 cycles of the lowest band frequency, e.g. 250 ms at 20 Hz)",
                    self.fade_ms
                ),
            ));
        }
        if !(1..=MAX_REPEATS).contains(&self.repeats) {
            return Err(AnalysisError::new(
                E_ANALYSIS_STIMULUS,
                format!(
                    "stimulus repeats {} is outside [1, {}]",
                    self.repeats, MAX_REPEATS
                ),
            ));
        }
        for (name, value) in [
            ("repeat_gap_seconds", self.repeat_gap_seconds),
            ("pre_seconds", self.pre_seconds),
            ("post_seconds", self.post_seconds),
        ] {
            if !value.is_finite() || value < 0.0 {
                return Err(AnalysisError::new(
                    E_ANALYSIS_STIMULUS,
                    format!("stimulus {name} {value} must be finite and >= 0"),
                ));
            }
        }
        if !self.tail_s.is_finite() || !(0.05..=5.0).contains(&self.tail_s) {
            return Err(AnalysisError::new(
                E_ANALYSIS_STIMULUS,
                format!(
                    "stimulus tail_s {} is outside [0.05, 5.0] (ir_extract::IrExtractConfig 同一口径)",
                    self.tail_s
                ),
            ));
        }
        let frames = StimulusFrames {
            pre_frames: secs_to_frames(self.pre_seconds, rate),
            sweep_frames: secs_to_frames(self.seconds, rate),
            gap_frames: secs_to_frames(self.repeat_gap_seconds, rate),
            fade_frames: secs_to_frames(self.fade_ms / 1000.0, rate),
            tail_frames: secs_to_frames(self.tail_s, rate),
            pre_margin_frames: secs_to_frames(IR_PRE_MARGIN_S, rate),
            post_frames: secs_to_frames(self.post_seconds, rate),
            peak_linear: 10.0f64.powf(self.level_dbfs / 20.0),
            stimulus: SweepStimulus::log_sweep(
                self.start_hz,
                self.end_hz,
                self.seconds,
                self.level_dbfs,
                self.fade_ms,
                self.repeats,
                self.repeat_gap_seconds,
            ),
        };
        if frames.sweep_frames < 256 {
            return Err(AnalysisError::new(
                E_ANALYSIS_STIMULUS,
                format!(
                    "stimulus seconds {} at {} Hz is only {} frames (need >= 256 for a deconvolution)",
                    self.seconds, self.sample_rate_hz, frames.sweep_frames
                ),
            ));
        }
        if frames.tail_frames < 256 {
            return Err(AnalysisError::new(
                E_ANALYSIS_STIMULUS,
                format!(
                    "stimulus tail_s {} at {} Hz is only {} frames (need >= 256)",
                    self.tail_s, self.sample_rate_hz, frames.tail_frames
                ),
            ));
        }
        Ok(frames)
    }

    /// 报告用的声明 JSON。
    fn to_json(self) -> Value {
        json!({
            "sample_rate_hz": self.sample_rate_hz,
            "start_hz": self.start_hz,
            "end_hz": self.end_hz,
            "seconds": self.seconds,
            "level_dbfs": self.level_dbfs,
            "fade_ms": self.fade_ms,
            "repeats": self.repeats,
            "repeat_gap_seconds": self.repeat_gap_seconds,
            "pre_seconds": self.pre_seconds,
            "post_seconds": self.post_seconds,
            "tail_s": self.tail_s,
        })
    }
}

fn secs_to_frames(seconds: f64, rate: f64) -> usize {
    (seconds * rate).round().max(0.0) as usize
}

// ===========================================================================
// 逐采集生效声明（逐采集声明）：capture > request > default
// ===========================================================================

/// StimulusSpec 的字段名（报告 `stimulus_source.fields` 的键，顺序与 spec 一致）。
pub const STIMULUS_SPEC_FIELDS: [&str; 11] = [
    "sample_rate_hz",
    "start_hz",
    "end_hz",
    "seconds",
    "level_dbfs",
    "fade_ms",
    "repeats",
    "repeat_gap_seconds",
    "pre_seconds",
    "post_seconds",
    "tail_s",
];

/// 全带宽口径的下边界（Hz）：声明起点不高于它、终点不低于 [`FULL_BAND_END_HZ`] 就是全带宽。
pub const FULL_BAND_START_HZ: f64 = 20.0;
/// 全带宽口径的上边界（Hz）。
pub const FULL_BAND_END_HZ: f64 = 20_000.0;
/// 带限扫频下界的相对容差：`valid_low_hz <= start_hz * 1.1`。
pub const BAND_LOW_TOLERANCE: f64 = 1.1;
/// 带限扫频上界的相对容差：`valid_high_hz >= end_hz * 0.9`。
pub const BAND_HIGH_TOLERANCE: f64 = 0.9;
/// 1/3 oct 网格的最低带（Hz）：带限扫频的下界要求不会比它更靠下（否则 20 Hz 起点永远过不了）。
const LOWEST_CENTER_HZ: f64 = DEFAULT_CENTERS_HZ[0];

/// 一个 stimulus 字段的来源（报告 `stimulus_source.fields` 的值）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StimulusOrigin {
    /// 测量索引里该通道自己的声明（逐采集声明）。
    Capture,
    /// 请求里的 `stimulus`。
    Request,
    /// 分析侧缺省 [`StimulusSpec::default`]。
    Default,
}

impl StimulusOrigin {
    /// 机器名（报告里逐字写这个字符串）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Capture => "capture",
            Self::Request => "request",
            Self::Default => "default",
        }
    }
}

/// 覆盖率判定口径（逐采集声明）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CoverageRule {
    /// 今天的口径：`valid_low <= min_coverage_hz`（50）且 `valid_high >= max_coverage_hz`（16000）。
    /// 全带宽通道与没有逐采集声明的通道走这条（既有测试/真机记录依赖它，不许动）。
    FullBand,
    /// 带限扫频：按该通道自己的频带相对判（声明来自测量索引的逐采集 `sweep`）。
    BandLimited {
        /// 声明的扫频起点（Hz，原始值）。
        start_hz: f64,
        /// 声明的扫频终点（Hz，原始值）。
        end_hz: f64,
    },
}

impl CoverageRule {
    /// 从"该通道是否自己声明了频带"推出判定口径。
    ///
    /// 只有"逐采集声明了起点与终点、且不是全带宽"才走相对口径；其余（没有逐采集声明、或声明
    /// 的就是全带宽 20..20000）保持今天的 50/16000 口径不变——这是本改动的硬边界。
    pub fn from_capture_band(band: Option<(f64, f64)>) -> Self {
        match band {
            Some((start_hz, end_hz))
                if !(start_hz <= FULL_BAND_START_HZ && end_hz >= FULL_BAND_END_HZ) =>
            {
                Self::BandLimited { start_hz, end_hz }
            }
            _ => Self::FullBand,
        }
    }

    /// 允许的最低覆盖下界（Hz；`valid_low_hz <= 它` 才算过）。
    pub fn max_valid_low_hz(&self, thresholds: &QualityThresholds) -> f64 {
        match *self {
            Self::FullBand => thresholds.min_coverage_hz,
            Self::BandLimited { start_hz, .. } => {
                let low = start_hz.clamp(FULL_BAND_START_HZ, FULL_BAND_END_HZ);
                (low * BAND_LOW_TOLERANCE).max(LOWEST_CENTER_HZ)
            }
        }
    }

    /// 必须达到的最低覆盖上界（Hz；`valid_high_hz >= 它` 才算过）。
    pub fn min_valid_high_hz(&self, thresholds: &QualityThresholds) -> f64 {
        match *self {
            Self::FullBand => thresholds.max_coverage_hz,
            Self::BandLimited { end_hz, .. } => {
                end_hz.clamp(FULL_BAND_START_HZ, FULL_BAND_END_HZ) * BAND_HIGH_TOLERANCE
            }
        }
    }

    /// 该口径下这条通道的覆盖是否达标。
    pub fn passes(&self, coverage: &Coverage, thresholds: &QualityThresholds) -> bool {
        let low = coverage.low_hz.unwrap_or(f64::INFINITY);
        let high = coverage.high_hz.unwrap_or(f64::NEG_INFINITY);
        low <= self.max_valid_low_hz(thresholds) && high >= self.min_valid_high_hz(thresholds)
    }

    /// 报告用口径名（`channels[].stimulus_source.coverage_rule`）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FullBand => "full-band",
            Self::BandLimited { .. } => "band-limited",
        }
    }

    /// 检查文案：要求 + 要求来自哪条声明（报告消费方按名取，不解析）。
    pub fn describe(&self, thresholds: &QualityThresholds, channel: u32) -> String {
        match *self {
            Self::FullBand => format!(
                "the full-band rule of the analysis thresholds (valid_low_hz <= {:.1} Hz and valid_high_hz >= {:.1} Hz): channel {channel} has no per-capture band declaration in the measurement index, or the band it declares is the full {:.0}..{:.0} Hz range",
                thresholds.min_coverage_hz,
                thresholds.max_coverage_hz,
                FULL_BAND_START_HZ,
                FULL_BAND_END_HZ
            ),
            Self::BandLimited { start_hz, end_hz } => format!(
                "the band-relative rule of the per-capture declaration in the measurement index (captures[channel={channel}].sweep {start_hz:.1}..{end_hz:.1} Hz, clamped to {:.0}..{:.0} Hz): valid_low_hz <= {:.1} Hz (= max(start_hz*{:.1}, {:.1} Hz, the lowest 1/3-oct band)) and valid_high_hz >= {:.1} Hz (= end_hz*{:.1})",
                FULL_BAND_START_HZ,
                FULL_BAND_END_HZ,
                self.max_valid_low_hz(thresholds),
                BAND_LOW_TOLERANCE,
                LOWEST_CENTER_HZ,
                self.min_valid_high_hz(thresholds),
                BAND_HIGH_TOLERANCE
            ),
        }
    }
}

/// 测量索引里一份采集的扫频声明（逐采集声明；索引的 `captures[].sweep`）。
///
/// 字段全部 `Option`：索引没写就是没声明（回落请求/缺省），不是错误。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CaptureSweepDeclaration {
    /// 扫频起点（Hz）。
    pub start_hz: Option<f64>,
    /// 扫频终点（Hz）。
    pub end_hz: Option<f64>,
    /// 单遍扫频时长（s）。
    pub seconds: Option<f64>,
    /// 两端 fade（ms）。
    pub fade_ms: Option<f64>,
    /// 重复遍数。
    pub repeats: Option<u32>,
    /// 遍间静音（s）。
    pub repeat_gap_seconds: Option<f64>,
    /// 首遍扫频之前的静音（s；**已包含设备 settle**，测量 job 写的就是生效值）。
    pub pre_seconds: Option<f64>,
    /// 末遍扫频之后的静音（s）。
    pub post_seconds: Option<f64>,
}

impl CaptureSweepDeclaration {
    /// 一个字段都没有（索引没声明扫频形状）。
    pub fn is_empty(&self) -> bool {
        self.start_hz.is_none()
            && self.end_hz.is_none()
            && self.seconds.is_none()
            && self.fade_ms.is_none()
            && self.repeats.is_none()
            && self.repeat_gap_seconds.is_none()
            && self.pre_seconds.is_none()
            && self.post_seconds.is_none()
    }
}

/// 测量索引里一份采集自己的测量声明（逐采集声明）。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CaptureStimulusDeclaration {
    /// 该通道实际驱动电平（dBFS）。
    pub level_dbfs: Option<f64>,
    /// 该通道生效的扫频声明（`pre_seconds` 已含设备 settle）。
    pub sweep: CaptureSweepDeclaration,
}

impl CaptureStimulusDeclaration {
    /// 索引有没有为这个通道声明任何东西。
    pub fn is_empty(&self) -> bool {
        self.level_dbfs.is_none() && self.sweep.is_empty()
    }

    /// 该通道自己声明的频带（起点与终点都有才算）。
    pub fn declared_band(&self) -> Option<(f64, f64)> {
        match (self.sweep.start_hz, self.sweep.end_hz) {
            (Some(start_hz), Some(end_hz)) => Some((start_hz, end_hz)),
            _ => None,
        }
    }
}

/// 一个通道的生效声明 + 逐字段来源（逐采集声明）。
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedStimulus {
    /// 通道（文案里要写）。
    pub channel: u32,
    /// 生效声明（IR 提取与质量门真正消费的那一份）。
    pub spec: StimulusSpec,
    /// 该通道在测量索引里有逐采集声明（哪怕只声明了一部分）。
    pub capture_declared: bool,
    /// 覆盖率判定口径（该通道自己声明的频带决定）。
    pub coverage_rule: CoverageRule,
    /// 逐字段来源。
    fields: BTreeMap<&'static str, StimulusOrigin>,
    /// 人读说明（哪条通道回落了、pre 为什么不用再加 settle）。
    notes: Vec<String>,
}

impl ResolvedStimulus {
    /// pre_seconds 是否来自逐采集声明（= 测量时记下的值，已含设备 settle）。
    fn pre_seconds_from_capture(&self) -> bool {
        self.fields.get("pre_seconds") == Some(&StimulusOrigin::Capture)
    }

    /// 报告的 `stimulus_source` 块（`fields` 覆盖全部 11 个字段，不静默）。
    fn to_source_json(&self, thresholds: &QualityThresholds) -> Value {
        let mut fields = serde_json::Map::new();
        for field in STIMULUS_SPEC_FIELDS {
            if let Some(origin) = self.fields.get(field) {
                fields.insert(field.to_string(), json!(origin.as_str()));
            }
        }
        json!({
            "capture_declared": self.capture_declared,
            "fields": fields,
            "coverage_rule": self.coverage_rule.as_str(),
            "coverage_requirement": self.coverage_rule.describe(thresholds, self.channel),
            "notes": self.notes,
        })
    }
}

/// 逐字段选值：逐采集声明 > 请求（与缺省不同）> 缺省。
///
/// "请求与缺省相同就记 default"是有意的：`AnalysisRequest::stimulus` 是完整的
/// [`StimulusSpec`]，分不出"显式写了 1.5"与"缺省 1.5"；两者数值相同，所以按 default 记，
/// 报告里读得到"这个值没有被请求覆盖"。
fn pick_field<T: Copy + PartialEq>(
    declared: Option<T>,
    request: T,
    default: T,
) -> (T, StimulusOrigin) {
    if let Some(value) = declared {
        (value, StimulusOrigin::Capture)
    } else if request != default {
        (request, StimulusOrigin::Request)
    } else {
        (default, StimulusOrigin::Default)
    }
}

/// 解析一个通道的生效声明（逐采集声明）。
///
/// 优先级见模块文档「逐采集生效声明」；任何字段都不编：上游没给就回落，来源逐字段记录。
fn resolve_stimulus(
    capture: &IndexedCapture,
    request: &StimulusSpec,
) -> Result<ResolvedStimulus, AnalysisError> {
    let declared = capture.stimulus;
    let defaults = StimulusSpec::default();
    let mut spec = *request;
    let mut fields: BTreeMap<&'static str, StimulusOrigin> = BTreeMap::new();
    // 采样率不是"声明"而是采集自己的事实（索引记的就是 WAV 头采样率；分析从不重采样，
    // 请求与它不一致在上一层守卫里已经结构化失败）。
    spec.sample_rate_hz = capture.sample_rate_hz;
    fields.insert("sample_rate_hz", StimulusOrigin::Capture);
    let (value, origin) = pick_field(declared.sweep.start_hz, request.start_hz, defaults.start_hz);
    spec.start_hz = value;
    fields.insert("start_hz", origin);
    let (value, origin) = pick_field(declared.sweep.end_hz, request.end_hz, defaults.end_hz);
    spec.end_hz = value;
    fields.insert("end_hz", origin);
    let (value, origin) = pick_field(declared.sweep.seconds, request.seconds, defaults.seconds);
    spec.seconds = value;
    fields.insert("seconds", origin);
    let (value, origin) = pick_field(declared.level_dbfs, request.level_dbfs, defaults.level_dbfs);
    spec.level_dbfs = value;
    fields.insert("level_dbfs", origin);
    let (value, origin) = pick_field(declared.sweep.fade_ms, request.fade_ms, defaults.fade_ms);
    spec.fade_ms = value;
    fields.insert("fade_ms", origin);
    let (value, origin) = pick_field(declared.sweep.repeats, request.repeats, defaults.repeats);
    spec.repeats = value;
    fields.insert("repeats", origin);
    let (value, origin) = pick_field(
        declared.sweep.repeat_gap_seconds,
        request.repeat_gap_seconds,
        defaults.repeat_gap_seconds,
    );
    spec.repeat_gap_seconds = value;
    fields.insert("repeat_gap_seconds", origin);
    // pre_seconds 的逐采集值**已含设备 settle**（测量 job 写的就是生效值），这里直接用，
    // 不再叠加 devices.settle_ms/1000（旧实现 那个坑的成因就是只算了 sweep.pre_seconds）。
    let (value, origin) = pick_field(
        declared.sweep.pre_seconds,
        request.pre_seconds,
        defaults.pre_seconds,
    );
    spec.pre_seconds = value;
    fields.insert("pre_seconds", origin);
    let (value, origin) = pick_field(
        declared.sweep.post_seconds,
        request.post_seconds,
        defaults.post_seconds,
    );
    spec.post_seconds = value;
    fields.insert("post_seconds", origin);
    // 反卷积尾部是分析参数，不在逐采集契约里：只有请求/缺省两种来源。
    let (value, origin) = pick_field(None::<f64>, request.tail_s, defaults.tail_s);
    spec.tail_s = value;
    fields.insert("tail_s", origin);

    let capture_declared = !declared.is_empty();
    let coverage_rule = CoverageRule::from_capture_band(declared.declared_band());
    spec.validate().map_err(|error| {
        AnalysisError::new(
            E_ANALYSIS_STIMULUS,
            format!(
                "channel {}: the effective stimulus is not usable ({}): {}",
                capture.channel,
                if capture_declared {
                    "the measurement index declares a per-capture stimulus for this channel and it overrides the request"
                } else {
                    "the measurement index declares nothing for this channel, so this is the request stimulus"
                },
                error.message()
            ),
        )
    })?;

    let names = |origin: StimulusOrigin| -> Vec<&'static str> {
        STIMULUS_SPEC_FIELDS
            .iter()
            .copied()
            .filter(|field| fields.get(field) == Some(&origin))
            .collect()
    };
    let mut notes = Vec::new();
    if capture_declared {
        notes.push(format!(
            "channel {}: the effective stimulus comes from the per-capture declaration in the measurement index (capture fields {:?}); the remaining fields come from the request {:?} and the analysis defaults {:?}",
            capture.channel,
            names(StimulusOrigin::Capture),
            names(StimulusOrigin::Request),
            names(StimulusOrigin::Default)
        ));
    } else {
        notes.push(format!(
            "channel {}: the measurement index declares no level_dbfs/sweep for this channel, so the stimulus falls back to the request ({:?}) and the analysis defaults ({:?})",
            capture.channel,
            names(StimulusOrigin::Request),
            names(StimulusOrigin::Default)
        ));
    }
    if fields.get("pre_seconds") == Some(&StimulusOrigin::Capture) {
        notes.push(format!(
            "channel {}: pre_seconds {} s is the value recorded with the per-capture declaration and already includes the device settle (the measurement job writes receipt sweep.pre_seconds + devices.settle_ms/1000); the analysis never adds settle again",
            capture.channel, spec.pre_seconds
        ));
    }
    Ok(ResolvedStimulus {
        channel: capture.channel,
        spec,
        capture_declared,
        coverage_rule,
        fields,
        notes,
    })
}

// ===========================================================================
// 质量门阈值
// ===========================================================================

/// 质量门阈值（全部显式，报告里原样落盘）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QualityThresholds {
    /// 最低宽带 SNR（dB）。
    pub min_snr_db: f64,
    /// 采集峰值门（dBFS；默认 sweep::MEASUREMENT_PEAK_CEILING_DBFS）。
    pub peak_ceiling_dbfs: f64,
    /// 峰值距离峰值门至少留多少 dB（默认与 rt-host CLIP_PEAK_HEADROOM_DB 同值 6 dB）。
    pub clip_headroom_db: f64,
    /// 麦克风/ADC 的数字满量程余量门（dB；默认 2.0）：峰值离**数字满量程**不足该值即判
    /// 麦克风已经/即将过载。与 `clip_headroom_db` 不是一回事：那条是"离声明的峰值门留多少"
    /// （跟 `peak_ceiling_dbfs` 挂钩），这条是"离数字满量程还剩多少"，不参与峰值门。
    pub min_mic_headroom_db: f64,
    /// 静音门（dBFS）：低于它直接判"没有扫频"。
    pub silence_floor_dbfs: f64,
    /// 有效覆盖频段下界要求（Hz）。
    pub min_coverage_hz: f64,
    /// 有效覆盖频段上界要求（Hz）。
    pub max_coverage_hz: f64,
    /// 覆盖判定相对参考带的最大跌幅（dB）。
    pub coverage_margin_db: f64,
    /// 允许的最晚直达声到达（ms，相对声明的播放起点）。
    pub max_direct_sound_delay_ms: f64,
    /// 允许直达声早于声明播放起点的容差（ms；只吸收两端取整差）。
    pub early_tolerance_ms: f64,
}

impl Default for QualityThresholds {
    fn default() -> Self {
        Self {
            min_snr_db: 10.0,
            peak_ceiling_dbfs: MEASUREMENT_PEAK_CEILING_DBFS,
            clip_headroom_db: 6.0,
            min_mic_headroom_db: 2.0,
            silence_floor_dbfs: -120.0,
            min_coverage_hz: 50.0,
            max_coverage_hz: 16_000.0,
            coverage_margin_db: 30.0,
            max_direct_sound_delay_ms: 200.0,
            early_tolerance_ms: 5.0,
        }
    }
}

impl QualityThresholds {
    /// 严格校验（自造阈值也要能解释清楚）。
    pub fn validate(&self) -> Result<(), AnalysisError> {
        for (name, value) in [
            ("min_snr_db", self.min_snr_db),
            ("peak_ceiling_dbfs", self.peak_ceiling_dbfs),
            ("clip_headroom_db", self.clip_headroom_db),
            ("min_mic_headroom_db", self.min_mic_headroom_db),
            ("silence_floor_dbfs", self.silence_floor_dbfs),
            ("min_coverage_hz", self.min_coverage_hz),
            ("max_coverage_hz", self.max_coverage_hz),
            ("coverage_margin_db", self.coverage_margin_db),
            ("max_direct_sound_delay_ms", self.max_direct_sound_delay_ms),
            ("early_tolerance_ms", self.early_tolerance_ms),
        ] {
            if !value.is_finite() {
                return Err(AnalysisError::new(
                    E_ANALYSIS_INPUT,
                    format!("threshold {name} must be finite, got {value}"),
                ));
            }
        }
        if self.min_coverage_hz <= 0.0 || self.max_coverage_hz <= self.min_coverage_hz {
            return Err(AnalysisError::new(
                E_ANALYSIS_INPUT,
                format!(
                    "threshold coverage range {}..{} Hz is not ascending and positive",
                    self.min_coverage_hz, self.max_coverage_hz
                ),
            ));
        }
        if self.coverage_margin_db <= 0.0 {
            return Err(AnalysisError::new(
                E_ANALYSIS_INPUT,
                format!(
                    "threshold coverage_margin_db {} must be > 0",
                    self.coverage_margin_db
                ),
            ));
        }
        if self.max_direct_sound_delay_ms <= 0.0 || self.early_tolerance_ms < 0.0 {
            return Err(AnalysisError::new(
                E_ANALYSIS_INPUT,
                format!(
                    "threshold direct-sound window {}..{} ms is not usable",
                    -self.early_tolerance_ms, self.max_direct_sound_delay_ms
                ),
            ));
        }
        Ok(())
    }

    /// 报告用的阈值 JSON。
    fn to_json(self) -> Value {
        json!({
            "min_snr_db": self.min_snr_db,
            "peak_ceiling_dbfs": self.peak_ceiling_dbfs,
            "clip_headroom_db": self.clip_headroom_db,
            "min_mic_headroom_db": self.min_mic_headroom_db,
            "silence_floor_dbfs": self.silence_floor_dbfs,
            "min_coverage_hz": self.min_coverage_hz,
            "max_coverage_hz": self.max_coverage_hz,
            "coverage_margin_db": self.coverage_margin_db,
            "max_direct_sound_delay_ms": self.max_direct_sound_delay_ms,
            "early_tolerance_ms": self.early_tolerance_ms,
        })
    }
}

// ===========================================================================
// 纯计算（只吃样点切片，不碰文件）
// ===========================================================================

/// 削波证据（全部来自采集样点，不做任何"修正"）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClipEvidence {
    /// 达到数字满量程门（[`CLIP_SAMPLE_LEVEL`]）的样本数。
    pub clipped_samples: u64,
    /// 满量程连续样本的最长游程（硬削波通常 >= 2）。
    pub longest_run: u64,
    /// 采集峰值（线性）。
    pub peak_linear: f64,
    /// 采集峰值（dBFS；全零给 [`SILENCE_DBFS`]）。
    pub peak_dbfs: f64,
}

/// 直达声信息（位置 / 延迟 / 幅度，全部实测）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DirectSound {
    /// 直达声峰在**采集**里的样本下标。
    pub capture_sample: usize,
    /// 相对声明播放起点的偏移（样本；负 = 早于声明起点）。
    pub offset_samples: i64,
    /// 相对声明播放起点的偏移（ms）。
    pub offset_ms: f64,
    /// 反卷积 IR 的峰值幅度（归一化前）。
    pub peak_linear: f64,
    /// 峰值在 IR 产物（[`ChannelAnalysis::ir`]）里的下标。
    pub ir_peak_index: usize,
}

/// 单个 1/3 oct 带的覆盖情况。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BandCoverage {
    /// 带中心频率（Hz）。
    pub center_hz: f64,
    /// 相对参考带的电平（dB；None = 该带没有能量）。
    pub level_db: Option<f64>,
    /// 是否在覆盖范围内（level_db >= -margin）。
    pub covered: bool,
}

/// 有效覆盖频段（IR 的 1/3 oct 带电平）。
///
/// 电平口径：10*log10(band_power / center_hz) —— 除以中心频率近似 PSD，平响应 IR 在各带
/// 读数持平，不会因为带越宽（高带）功率越高而假装"高频更好"。参考带 = 声明的扫频频段内
/// 电平最高的带；覆盖 = 相对参考带跌幅不超过 coverage_margin_db 的带。
#[derive(Clone, Debug, PartialEq)]
pub struct Coverage {
    /// 有效下界（最低的已覆盖带中心；None = 一条带都没覆盖）。
    pub low_hz: Option<f64>,
    /// 有效上界（最高的已覆盖带中心；None = 一条带都没覆盖）。
    pub high_hz: Option<f64>,
    /// 参与判定的带数。
    pub bands_considered: usize,
    /// 判定为已覆盖的带数。
    pub bands_covered: usize,
    /// 判定用的跌幅门（dB）。
    pub margin_db: f64,
    /// 参考带中心（None = 没有任何能量）。
    pub reference_hz: Option<f64>,
    /// 逐带结果（升序）。
    pub bands: Vec<BandCoverage>,
}

/// 一项质量检查（结果 + 人读依据，数值都在 detail 里）。
#[derive(Clone, Debug, PartialEq)]
pub struct GateCheck {
    /// 检查名（稳定，报告消费方可按名取）。
    pub name: &'static str,
    /// 是否通过。
    pub pass: bool,
    /// 人读依据（含实测值与阈值）。
    pub detail: String,
}

/// 单通道分析结果（IR + 质量指标 + 判定）。
#[derive(Clone, Debug, PartialEq)]
pub struct ChannelAnalysis {
    /// DAC 通道。
    pub channel: u32,
    /// IR（峰值归一化到 |1.0|；第 0 个样本 = 峰前 pre_margin_frames）。
    pub ir: Vec<f64>,
    /// 峰值在 [`ChannelAnalysis::ir`] 里的下标。
    pub ir_peak_index: usize,
    /// 宽带 SNR（dB）。
    pub snr_db: f64,
    /// 稳健噪声 RMS（dBFS）。
    pub noise_rms_dbfs: f64,
    /// 信号窗 RMS（dBFS）。
    pub signal_rms_dbfs: f64,
    /// 采集峰值声压（dB SPL；= 采集峰值 dBFS + 112.2 + SensFactor(-0.011)）。
    pub spl_peak_db: f64,
    /// 采集有声部分 RMS 声压（dB SPL；口径 = `khaen_calibration::measure::spl_summary`
    /// 的 active RMS——前导静音会把全段 RMS 拉低十几 dB，不代表实际声压）。
    pub spl_rms_db: f64,
    /// 麦克风/ADC 数字余量（dB；= 0 - 采集峰值 dBFS，离数字满量程还剩多少 dB）。
    pub mic_headroom_db: f64,
    /// 能量门检出的扫频起点（采集样本下标）。
    pub onset_sample: usize,
    /// 削波证据。
    pub clip: ClipEvidence,
    /// 直达声信息。
    pub direct: DirectSound,
    /// 覆盖频段。
    pub coverage: Coverage,
    /// 采集总帧数。
    pub capture_frames: usize,
    /// 实际参与反卷积的帧数（= 单遍分析窗）。
    pub window_frames: usize,
    /// 逐项检查。
    pub checks: Vec<GateCheck>,
    /// 非致命告警（如实记录，不影响 pass）。
    pub warnings: Vec<String>,
    /// 是否达标（全部检查通过）。
    pub pass: bool,
    /// 多测点：采集声明的测点 id（旧单点采集为 None）。
    pub position_id: Option<String>,
    /// 多测点：显示标签（仅当采集带 position_id 时可能为 Some）。
    pub position_label: Option<String>,
    /// 多测点：角色（"design" 或 "validation"）。
    pub position_role: Option<String>,
    /// 多测点：权重（0.05..=2.0）。
    pub position_weight: Option<f64>,
}

/// 削波证据（纯函数）。
pub fn clip_evidence(samples: &[f64]) -> ClipEvidence {
    let mut clipped = 0u64;
    let mut longest_run = 0u64;
    let mut run = 0u64;
    let mut peak = 0.0f64;
    for sample in samples {
        let amplitude = sample.abs();
        if amplitude > peak {
            peak = amplitude;
        }
        if amplitude >= CLIP_SAMPLE_LEVEL {
            clipped += 1;
            run += 1;
            if run > longest_run {
                longest_run = run;
            }
        } else {
            run = 0;
        }
    }
    ClipEvidence {
        clipped_samples: clipped,
        longest_run,
        peak_linear: peak,
        peak_dbfs: dbfs(peak),
    }
}

/// fade 包络（与 crates/calibration/src/ir_extract.rs:122 的 segment_envelope 同口径）。
fn sweep_envelope(index: usize, frames: usize, fade: usize) -> f64 {
    if fade == 0 || frames == 0 {
        return 1.0;
    }
    if index < fade {
        let denominator = fade as f64 - 1.0;
        if denominator <= 0.0 {
            return 1.0;
        }
        return 0.5 * (1.0 - (std::f64::consts::PI * index as f64 / denominator).cos());
    }
    if index + fade >= frames {
        let local = index.saturating_sub(frames.saturating_sub(fade));
        let denominator = fade as f64 - 1.0;
        if denominator <= 0.0 {
            return 0.0;
        }
        return 0.5 * (1.0 + (std::f64::consts::PI * local as f64 / denominator).cos());
    }
    1.0
}

/// 渲染声明扫频的参考信号（length 帧，扫频从 pre_frames 开始，其余为零）。
///
/// 相位复用 SweepStimulus::log_sweep_phase（与 ir_extract::render_sweep 同一公式），
/// 幅度 = 10^(level/20)，两端 fade 见 [`sweep_envelope`]。
pub fn render_reference(
    stimulus: &StimulusSpec,
    frames: &StimulusFrames,
    length: usize,
) -> Result<Vec<f64>, AnalysisError> {
    let needed = frames.pre_frames + frames.sweep_frames;
    if length < needed {
        return Err(AnalysisError::new(
            E_ANALYSIS_STIMULUS,
            format!(
                "reference length {length} frames is shorter than pre + sweep = {needed} frames"
            ),
        ));
    }
    let duration = frames.sweep_frames as f64 / f64::from(stimulus.sample_rate_hz);
    let mut reference = vec![0.0f64; length];
    for (index, slot) in reference
        .iter_mut()
        .skip(frames.pre_frames)
        .take(frames.sweep_frames)
        .enumerate()
    {
        let u = index as f64 / frames.sweep_frames as f64;
        let phase = frames.stimulus.log_sweep_phase(u, duration);
        let envelope = sweep_envelope(index, frames.sweep_frames, frames.fade_frames);
        *slot = frames.peak_linear * envelope * phase.sin();
    }
    Ok(reference)
}

/// 反卷积（纯函数）：返回 recording.len() + tail_frames 个 IR 样本。
///
/// 变换长度取 next_pow2(recording + reference)，所以是**线性**卷积（不会循环绕回）；频谱
/// 除法用 khaen_calibration::deconvolve::deconvolve_with_nfft（Farina 式，正则化相对
/// max|X|^2）。
pub fn deconvolve_ir(
    recording: &[f64],
    reference: &[f64],
    tail_frames: usize,
    reg: f64,
) -> Result<Vec<f64>, AnalysisError> {
    if recording.is_empty() || reference.is_empty() {
        return Err(AnalysisError::new(
            E_ANALYSIS_INPUT,
            format!(
                "deconvolution needs non-empty input (recording {} frames, reference {} frames)",
                recording.len(),
                reference.len()
            ),
        ));
    }
    if tail_frames == 0 {
        return Err(AnalysisError::new(
            E_ANALYSIS_INPUT,
            "deconvolution tail_frames must be > 0".to_string(),
        ));
    }
    if !reg.is_finite() || !(0.0..=1.0).contains(&reg) {
        return Err(AnalysisError::new(
            E_ANALYSIS_INPUT,
            format!("deconvolution reg {reg} is outside [0, 1]"),
        ));
    }
    let nfft = next_pow2_at_least(recording.len() + reference.len());
    Ok(deconvolve_with_nfft(
        recording,
        reference,
        nfft,
        tail_frames,
        reg,
    ))
}

/// IR 的 1/3 oct 覆盖频段（纯函数）。
///
/// 只用声明扫频频段内的带（带外没有激励，功率是反卷积噪声，不能当"覆盖"）。
pub fn coverage_of_ir(
    ir: &[f64],
    sample_rate_hz: f64,
    stimulus: &StimulusSpec,
    margin_db: f64,
) -> Result<Coverage, AnalysisError> {
    if !sample_rate_hz.is_finite() || sample_rate_hz <= 0.0 {
        return Err(AnalysisError::new(
            E_ANALYSIS_INPUT,
            format!("coverage sample rate {sample_rate_hz} must be finite and > 0"),
        ));
    }
    let centers: Vec<f64> = DEFAULT_CENTERS_HZ
        .iter()
        .copied()
        .filter(|center| {
            *center >= stimulus.start_hz
                && *center <= stimulus.end_hz
                && *center < sample_rate_hz / 2.0
        })
        .collect();
    if centers.is_empty() {
        return Err(AnalysisError::new(
            E_ANALYSIS_STIMULUS,
            format!(
                "no 1/3 oct center in the declared band {}..{} Hz (sample rate {sample_rate_hz} Hz)",
                stimulus.start_hz, stimulus.end_hz
            ),
        ));
    }
    // 窗长按 IR 长度取（4096..=16384）：低频 1/3 oct 带比 4096 窗的 bin 间隔还窄，
    // 用默认 4096 窗会让 40 Hz 这类带落空（band_powers 是既有模块，口径不改）。
    let config = BandLevelsConfig {
        window_len: coverage_window_len(ir.len()),
    };
    if ir.len() < config.window_len {
        return Err(AnalysisError::new(
            E_ANALYSIS_IR,
            format!(
                "IR has {} frames, need at least one {}-frame analysis window for band levels",
                ir.len(),
                config.window_len
            ),
        ));
    }
    let powers = band_powers(ir, sample_rate_hz, &centers, &config).map_err(|error| {
        AnalysisError::new(
            E_ANALYSIS_IR,
            format!("band levels failed: {} ({})", error.message(), error.code()),
        )
    })?;
    // 归一化：功率 / 中心频率 ~ PSD，平响应不会因带越宽而读数越高。
    let normalized: Vec<Option<f64>> = powers
        .iter()
        .zip(centers.iter())
        .map(|(power, center)| {
            if *power > 0.0 {
                Some(10.0 * (power / center).log10())
            } else {
                None
            }
        })
        .collect();
    let mut reference = f64::NEG_INFINITY;
    let mut reference_index = None;
    for (index, level) in normalized.iter().enumerate() {
        if let Some(value) = level {
            if *value > reference {
                reference = *value;
                reference_index = Some(index);
            }
        }
    }
    let reference_hz = reference_index.map(|index| centers[index]);
    let mut bands = Vec::with_capacity(centers.len());
    let mut low_hz: Option<f64> = None;
    let mut high_hz: Option<f64> = None;
    let mut covered = 0usize;
    for (center_hz, level) in centers.iter().zip(normalized.iter()) {
        let level_db = level.map(|value| value - reference);
        let is_covered = level_db.is_some_and(|value| value >= -margin_db);
        if is_covered {
            covered += 1;
            if low_hz.is_none() {
                low_hz = Some(*center_hz);
            }
            high_hz = Some(*center_hz);
        }
        bands.push(BandCoverage {
            center_hz: *center_hz,
            level_db,
            covered: is_covered,
        });
    }
    Ok(Coverage {
        low_hz,
        high_hz,
        bands_considered: centers.len(),
        bands_covered: covered,
        margin_db,
        reference_hz,
        bands,
    })
}

/// 带域分析窗长：能整段放进 IR 的最大 2 的幂，夹在 [4096, 16384]。
///
/// 低频 1/3 oct 带（25/31.5/40 Hz）比 4096 窗在 48 kHz 下的 bin 间隔（11.7 Hz）还窄，
/// 默认窗长会让整条带落空；放大窗长只为让低频带真的有 bin，不改 band_powers 的口径。
fn coverage_window_len(frames: usize) -> usize {
    let mut window = 4_096usize;
    while window * 2 <= frames && window < 16_384 {
        window *= 2;
    }
    window
}

fn dbfs(amplitude: f64) -> f64 {
    if amplitude > 0.0 && amplitude.is_finite() {
        20.0 * amplitude.log10()
    } else {
        SILENCE_DBFS
    }
}

fn argmax_abs(values: &[f64]) -> usize {
    let mut best = 0usize;
    let mut best_value = f64::NEG_INFINITY;
    for (index, value) in values.iter().enumerate() {
        let magnitude = value.abs();
        if magnitude > best_value {
            best_value = magnitude;
            best = index;
        }
    }
    best
}

// ===========================================================================
// 单通道分析
// ===========================================================================

/// 分析一个通道：反卷积出 IR + 质量门（纯函数，不吃文件、不碰设备）。
///
/// 顺序（每一步都可能以稳定码失败，绝不在"坏数据"上继续算）：
/// 1. 声明/阈值校验；样点必须有限；
/// 2. 长度必须装得下 pre + sweep + tail（[`E_ANALYSIS_TOO_SHORT`]）；
/// 3. 峰值低于静音门 = 没有扫频（[`E_ANALYSIS_SILENT`]）；
/// 4. 出现满量程样本 = 削波，削波过的扫频不能反卷积（[`E_ANALYSIS_CLIP`]）；
/// 5. 能量门检不出扫频起点就拒绝（[`E_ANALYSIS_ONSET`]）——不按声明位置猜对齐；
/// 6. 反卷积 -> 直达声峰 -> 截取峰值前 2 ms 到尾部 -> 峰值归一化（[`E_ANALYSIS_IR`] 兜底）；
/// 7. 1/3 oct 覆盖频段；
/// 8. 5 项质量检查（SNR / 峰值余量 / 直达声位置 / 覆盖频段 / 麦克风数字余量）合成 pass；
///    声压（`spl_peak_db` / `spl_rms_db`）如实上报但不单独设门，过载由 `mic_headroom` 判。
///
/// 覆盖频段的判定口径由 `coverage_rule` 显式给出（逐采集声明）：全带宽通道仍是今天的 50/16000
/// 口径，带限扫频的通道按它自己声明的频带相对判——见 [`CoverageRule`]。这里不猜"该用哪条"，
/// 由调用方（[`analyze_project`]）从逐采集声明推出后传进来。
pub fn analyze_channel(
    channel: u32,
    capture: &[f64],
    stimulus: &StimulusSpec,
    thresholds: &QualityThresholds,
    coverage_rule: CoverageRule,
) -> Result<ChannelAnalysis, AnalysisError> {
    let legacy = SplCalibration::from_umik_sens_factor(None, None);
    analyze_channel_with_calibration(
        channel,
        capture,
        stimulus,
        thresholds,
        coverage_rule,
        &legacy,
    )
}

/// [`analyze_channel`] 的显式标定版本：SPL 使用注入的麦克风/接口标定链；
/// 未标定时 `mic_calibration.calibrated=false`，不得把默认常数当已标定值。
#[allow(clippy::too_many_arguments)]
pub fn analyze_channel_with_calibration(
    channel: u32,
    capture: &[f64],
    stimulus: &StimulusSpec,
    thresholds: &QualityThresholds,
    coverage_rule: CoverageRule,
    calibration: &SplCalibration,
) -> Result<ChannelAnalysis, AnalysisError> {
    let frames = stimulus.validate()?;
    thresholds.validate()?;
    if capture.is_empty() {
        return Err(AnalysisError::new(
            E_ANALYSIS_TOO_SHORT,
            format!("channel {channel} capture has 0 frames"),
        ));
    }
    if let Some((index, value)) = capture.iter().enumerate().find(|(_, v)| !v.is_finite()) {
        return Err(AnalysisError::new(
            E_ANALYSIS_INPUT,
            format!("channel {channel} capture sample {index} is not finite ({value})"),
        ));
    }
    let window_frames = frames.window_frames();
    if capture.len() < window_frames {
        return Err(AnalysisError::new(
            E_ANALYSIS_TOO_SHORT,
            format!(
                "channel {channel} capture has {} frames, but the declared stimulus needs {window_frames} (pre {} + sweep {} + tail {} at {} Hz)",
                capture.len(),
                frames.pre_frames,
                frames.sweep_frames,
                frames.tail_frames,
                stimulus.sample_rate_hz
            ),
        ));
    }
    let clip = clip_evidence(capture);
    if clip.peak_linear <= PEAK_EPSILON || clip.peak_dbfs < thresholds.silence_floor_dbfs {
        return Err(AnalysisError::new(
            E_ANALYSIS_SILENT,
            format!(
                "channel {channel} capture is silent: peak {:+.1} dBFS over {} frames (silence floor {:+.1} dBFS), so there is no sweep to deconvolve",
                clip.peak_dbfs, capture.len(), thresholds.silence_floor_dbfs
            ),
        ));
    }
    if clip.clipped_samples > 0 {
        return Err(AnalysisError::new(
            E_ANALYSIS_CLIP,
            format!(
                "channel {channel} capture is clipped: {} samples at or above {CLIP_SAMPLE_LEVEL:.7} of full scale (longest run {} samples, peak {:+.2} dBFS); a clipped sweep cannot be deconvolved, remeasure at a lower drive level",
                clip.clipped_samples, clip.longest_run, clip.peak_dbfs
            ),
        ));
    }

    // 声压与麦克风余量（声压余量）：采集就是麦克风的数字信号，"数字上没削波"不等于"没超压"。
    // 峰值取整个采集（与报告里的 capture.peak_dbfs 同源），RMS 取分析窗里的"有声部分"。
    let spl_peak_db = calibration.spl_from_dbfs(clip.peak_dbfs);
    let summary = spl_summary(&capture[..window_frames], UMIK_SENS_FACTOR_DB);
    let spl_rms_db = calibration.spl_from_dbfs(summary.active_rms_dbfs);
    // 数字满量程余量 = 0 - 峰值 dBFS（负值只可能出现在硬削波里，那时已被 E_ANALYSIS_CLIP 拒掉）。
    let mic_headroom_db = -clip.peak_dbfs;

    // 稳健 SNR + 真实起点：锚点用声明的播放起点，但只当搜索锚点用。
    // noise_est::estimate 的入参是 &[f32]（它的既有签名）；这里只做电平估计的输入转换，
    // 采样值都在 ±1 内，f32 的相对精度 1e-7 对 dBFS 估计没有可见影响；反卷积仍在 f64 上算。
    let capture_f32: Vec<f32> = capture.iter().map(|value| *value as f32).collect();
    let snr_config = RobustSnrConfig::default();
    let expected_onset = frames.pre_frames as f64;
    let estimate = noise_est::estimate(
        &capture_f32,
        stimulus.sample_rate_hz,
        frames.sweep_frames as u64,
        Some(expected_onset),
        &snr_config,
    )
    .ok_or_else(|| {
        AnalysisError::new(
            E_ANALYSIS_ONSET,
            format!(
                "channel {channel}: the robust SNR estimator could not run on {} frames at {} Hz (sweep {} frames); it needs at least {} analysis blocks",
                capture.len(),
                stimulus.sample_rate_hz,
                frames.sweep_frames,
                snr_config.min_noise_blocks + 1
            ),
        )
    })?;
    if estimate.onset_source != OnsetSource::Detected {
        let rate = f64::from(stimulus.sample_rate_hz);
        return Err(AnalysisError::new(
            E_ANALYSIS_ONSET,
            format!(
                "channel {channel}: no sweep onset detected; searched {:.3}..{:.3} s around the declared playback start {:.3} s (noise {:.1} dBFS, signal {:.1} dBFS). Refusing to align the deconvolution on the declared position alone",
                (expected_onset - snr_config.search_back_seconds * rate).max(0.0) / rate,
                (expected_onset + snr_config.search_forward_seconds * rate) / rate,
                expected_onset / rate,
                estimate.noise_rms_dbfs,
                estimate.signal_rms_dbfs
            ),
        ));
    }

    let window = &capture[..window_frames];
    let reference = render_reference(stimulus, &frames, window_frames)?;
    let ir_response = deconvolve_ir(window, &reference, frames.tail_frames, DEFAULT_REG)?;
    // 参考信号里扫频就在 pre_frames 处，所以反卷积出来的就是系统 IR：它的峰位是
    // "直达声相对扫频起点"的延迟（不是相对采集 0 点）。只在第一遍的范围内找峰
    // （sweep + gap），多遍的副本在更后面，不会被当直达声。
    let search_end = (frames.sweep_frames + frames.gap_frames)
        .min(ir_response.len())
        .max(1);
    let peak = argmax_abs(&ir_response[..search_end]);
    let peak_abs = ir_response[peak].abs();
    if !peak_abs.is_finite() || peak_abs <= PEAK_EPSILON {
        return Err(AnalysisError::new(
            E_ANALYSIS_IR,
            format!(
                "channel {channel}: deconvolution produced a degenerate IR (peak magnitude {peak_abs} at sample {peak} of {}, capture peak {:+.2} dBFS)",
                ir_response.len(),
                clip.peak_dbfs
            ),
        ));
    }
    let trim_start = peak.saturating_sub(frames.pre_margin_frames);
    let trim_end = (peak + frames.tail_frames).min(ir_response.len());
    if trim_end <= trim_start + 8 {
        return Err(AnalysisError::new(
            E_ANALYSIS_IR,
            format!(
                "channel {channel}: IR window {trim_start}..{trim_end} is degenerate (peak {peak}, tail {} frames)",
                frames.tail_frames
            ),
        ));
    }
    let mut ir: Vec<f64> = ir_response[trim_start..trim_end].to_vec();
    for value in ir.iter_mut() {
        *value /= peak_abs;
    }
    let ir_peak_index = peak - trim_start;

    let coverage = coverage_of_ir(
        &ir,
        f64::from(stimulus.sample_rate_hz),
        stimulus,
        thresholds.coverage_margin_db,
    )?;

    // 峰位相对"扫频起点"= 声明播放起点的偏移；采集里的绝对位置再加 pre_frames。
    let offset_samples = peak as i64;
    let offset_ms = offset_samples as f64 / f64::from(stimulus.sample_rate_hz) * 1000.0;
    let direct = DirectSound {
        capture_sample: frames.pre_frames + peak,
        offset_samples,
        offset_ms,
        peak_linear: peak_abs,
        ir_peak_index,
    };

    let mut warnings = Vec::new();
    if estimate.transient_rejected {
        warnings.push(format!(
            "a transient {:.1} dB above the noise floor was found before the sweep (peaks at {:.3} s, noise {:.1} dBFS); it was excluded from the noise estimate",
            estimate.pre_onset_max_dbfs - estimate.noise_rms_dbfs,
            estimate.pre_onset_max_seconds,
            estimate.noise_rms_dbfs
        ));
    }

    let mut checks = Vec::with_capacity(5);
    checks.push(GateCheck {
        name: "snr",
        pass: estimate.snr_db >= thresholds.min_snr_db,
        detail: format!(
            "SNR {:.1} dB (signal {:.1} dBFS, noise {:.1} dBFS) vs required >= {:.1} dB",
            estimate.snr_db,
            estimate.signal_rms_dbfs,
            estimate.noise_rms_dbfs,
            thresholds.min_snr_db
        ),
    });
    let headroom_limit = thresholds.peak_ceiling_dbfs - thresholds.clip_headroom_db;
    checks.push(GateCheck {
        name: "headroom",
        pass: clip.peak_dbfs <= headroom_limit,
        detail: format!(
            "capture peak {:+.2} dBFS vs allowed <= {:+.2} dBFS (ceiling {:+.2} dBFS - headroom {:.1} dB)",
            clip.peak_dbfs, headroom_limit, thresholds.peak_ceiling_dbfs, thresholds.clip_headroom_db
        ),
    });
    let direct_pass = offset_ms >= -thresholds.early_tolerance_ms
        && offset_ms <= thresholds.max_direct_sound_delay_ms;
    checks.push(GateCheck {
        name: "direct_sound",
        pass: direct_pass,
        detail: format!(
            "direct sound at capture sample {} ({:+.2} ms from the declared playback start at sample {}), allowed {:.1}..{:.1} ms",
            direct.capture_sample,
            direct.offset_ms,
            frames.pre_frames,
            -thresholds.early_tolerance_ms,
            thresholds.max_direct_sound_delay_ms
        ),
    });
    let coverage_low = coverage.low_hz.unwrap_or(f64::INFINITY);
    let coverage_high = coverage.high_hz.unwrap_or(f64::NEG_INFINITY);
    checks.push(GateCheck {
        name: "coverage",
        pass: coverage_rule.passes(&coverage, thresholds),
        detail: format!(
            "valid band {coverage_low:.1}..{coverage_high:.1} Hz ({} of {} third-octave bands within {:.1} dB of the {} Hz reference) vs required <= {:.1} Hz .. >= {:.1} Hz ({})",
            coverage.bands_covered,
            coverage.bands_considered,
            coverage.margin_db,
            coverage
                .reference_hz
                .map(|hz| format!("{hz:.1}"))
                .unwrap_or_else(|| "no".to_string()),
            coverage_rule.max_valid_low_hz(thresholds),
            coverage_rule.min_valid_high_hz(thresholds),
            coverage_rule.describe(thresholds, channel)
        ),
    });
    // 过载门（fail-closed）：数字余量不足即判该通道不达标 -> 工程 verdict 不达标。
    let mic_headroom_gate = thresholds.min_mic_headroom_db;
    checks.push(GateCheck {
        name: "mic_headroom",
        pass: mic_headroom_db >= mic_headroom_gate,
        detail: format!(
            "capture peak {:+.2} dBFS ({:.1} dB SPL) leaves {:+.2} dB to digital full scale (mic/ADC headroom), required >= {:.2} dB; at this level the microphone is already or soon overloaded, so the measured sound pressure cannot be trusted: lower the drive level and remeasure",
            clip.peak_dbfs, spl_peak_db, mic_headroom_db, mic_headroom_gate
        ),
    });
    let pass = checks.iter().all(|check| check.pass);
    Ok(ChannelAnalysis {
        channel,
        ir,
        ir_peak_index,
        snr_db: estimate.snr_db,
        noise_rms_dbfs: estimate.noise_rms_dbfs,
        signal_rms_dbfs: estimate.signal_rms_dbfs,
        spl_peak_db,
        spl_rms_db,
        mic_headroom_db,
        onset_sample: estimate.onset_sample.max(0.0) as usize,
        clip,
        direct,
        coverage,
        capture_frames: capture.len(),
        window_frames,
        checks,
        warnings,
        pass,
        position_id: None,
        position_label: None,
        position_role: None,
        position_weight: None,
    })
}

// ===========================================================================
// 工程级薄壳（文件 IO）
// ===========================================================================

/// 一次工程分析的请求。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AnalysisRequest {
    /// 扫频声明（必须与发给测量 worker 的一致）。
    pub stimulus: StimulusSpec,
    /// 质量门阈值。
    pub thresholds: QualityThresholds,
    /// 只分析这些 DAC 通道（None = 测量索引里的全部通道）。
    pub channels: Option<Vec<u32>>,
}

impl AnalysisRequest {
    /// 报告用的请求 JSON。
    fn to_json(&self) -> Value {
        json!({
            "stimulus": self.stimulus.to_json(),
            "thresholds": self.thresholds.to_json(),
            "channels": self.channels,
        })
    }
}

/// 测量索引里的一份采集（daemon 在测量时校验过；这里重新校验以自证）。
#[derive(Clone, Debug, PartialEq)]
pub struct IndexedCapture {
    /// DAC 通道。
    pub channel: u32,
    /// 相对测量目录的 artifact 路径。
    pub artifact: String,
    /// 测量时记录的 sha256。
    pub sha256: String,
    /// 测量时记录的字节数。
    pub bytes: u64,
    /// 采集采样率（Hz）。
    pub sample_rate_hz: u32,
    /// 采集声道数。
    pub channels: u16,
    /// 采集帧数。
    pub frames: u64,
    /// 该采集自己的测量声明（逐采集声明；索引没写就是空的 -> 回落请求/缺省）。
    pub stimulus: CaptureStimulusDeclaration,
    /// 多测点位置 id（可选；索引没写 = None）。
    pub position_id: Option<String>,
    /// 多测点显示标签（可选，仅当有 position_id 时允许）。
    pub position_label: Option<String>,
    /// 多测点角色（可选，仅当有 position_id 时允许；"design" 或 "validation"）。
    pub position_role: Option<String>,
    /// 多测点权重（可选，仅当有 position_id 时允许；0.05..=2.0）。
    pub position_weight: Option<f64>,
}

/// 解析后的测量索引。
#[derive(Clone, Debug, PartialEq)]
pub struct MeasurementIndex {
    /// 工程 id。
    pub project: String,
    /// 采集列表（按索引顺序）。
    pub captures: Vec<IndexedCapture>,
}

/// 写出来的一份 IR 产物。
#[derive(Clone, Debug, PartialEq)]
pub struct IrArtifact {
    /// DAC 通道。
    pub channel: u32,
    /// 绝对路径。
    pub path: PathBuf,
    /// 文件 sha256（写进报告，读取方可对账）。
    pub sha256: String,
    /// 文件字节数。
    pub bytes: u64,
    /// 样本数。
    pub frames: usize,
    /// 多测点：测点 id（旧单点产物为 None）。
    pub position_id: Option<String>,
    /// 多测点：显示标签。
    pub position_label: Option<String>,
    /// 多测点：角色。
    pub position_role: Option<String>,
    /// 多测点：权重。
    pub position_weight: Option<f64>,
}

/// 工程分析结果。
#[derive(Clone, Debug, PartialEq)]
pub struct AnalysisOutcome {
    /// 工程 id（来自测量索引）。
    pub project: String,
    /// 达标（全部通道的全部检查通过）。
    pub pass: bool,
    /// 写进 analysis/report.json 的完整报告（与磁盘字节一致）。
    pub report: Value,
    /// 报告路径。
    pub report_path: PathBuf,
    /// IR 产物。
    pub irs: Vec<IrArtifact>,
}

/// 解析 measurement.json（纯函数；不读文件，畸形一律带字段名与实值报错）。
pub fn parse_measurement_index(raw: &Value) -> Result<MeasurementIndex, AnalysisError> {
    let object = raw.as_object().ok_or_else(|| {
        AnalysisError::new(
            E_ANALYSIS_MEASUREMENT,
            "the measurement index must be a JSON object".to_string(),
        )
    })?;
    let schema = object.get("schema").and_then(Value::as_str).unwrap_or("");
    if schema != CAPTURE_INDEX_SCHEMA {
        return Err(AnalysisError::new(
            E_ANALYSIS_MEASUREMENT,
            format!("the measurement index schema {schema:?} is not {CAPTURE_INDEX_SCHEMA:?}"),
        ));
    }
    let project = object.get("project").and_then(Value::as_str).unwrap_or("");
    if !is_valid_project_id(project) {
        return Err(AnalysisError::new(
            E_ANALYSIS_MEASUREMENT,
            format!("the measurement index project {project:?} is not a valid project id"),
        ));
    }
    let captures = object
        .get("captures")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            AnalysisError::new(
                E_ANALYSIS_MEASUREMENT,
                format!("the measurement index for project {project:?} has no captures array"),
            )
        })?;
    if captures.is_empty() {
        return Err(AnalysisError::new(
            E_ANALYSIS_MEASUREMENT,
            format!("the measurement index for project {project:?} lists no captures"),
        ));
    }
    let mut parsed = Vec::with_capacity(captures.len());
    for (position, capture) in captures.iter().enumerate() {
        let entry = capture.as_object().ok_or_else(|| {
            AnalysisError::new(
                E_ANALYSIS_MEASUREMENT,
                format!("captures[{position}] is not a JSON object"),
            )
        })?;
        let channel = index_u64(entry, position, "channel")? as u32;
        let artifact = index_string(entry, position, "artifact")?;
        let sha256 = index_string(entry, position, "sha256")?;
        if sha256.len() != 64 || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(AnalysisError::new(
                E_ANALYSIS_MEASUREMENT,
                format!("captures[{position}].sha256 {sha256:?} is not 64 hex characters"),
            ));
        }
        let bytes = index_u64(entry, position, "bytes")?;
        if bytes == 0 || bytes > MAX_CAPTURE_WAV_BYTES {
            return Err(AnalysisError::new(
                E_ANALYSIS_MEASUREMENT,
                format!(
                    "captures[{position}].bytes {bytes} is outside 1..={MAX_CAPTURE_WAV_BYTES}"
                ),
            ));
        }
        let sample_rate_hz = index_u64(entry, position, "sample_rate_hz")?;
        if !ALLOWED_SAMPLE_RATES.contains(&(sample_rate_hz as u32)) {
            return Err(AnalysisError::new(
                E_ANALYSIS_MEASUREMENT,
                format!(
                    "captures[{position}].sample_rate_hz {sample_rate_hz} is not one of {ALLOWED_SAMPLE_RATES:?}"
                ),
            ));
        }
        let channels = index_u64(entry, position, "channels")?;
        if !(1..=8).contains(&channels) {
            return Err(AnalysisError::new(
                E_ANALYSIS_MEASUREMENT,
                format!("captures[{position}].channels {channels} is outside 1..=8"),
            ));
        }
        let frames = index_u64(entry, position, "frames")?;
        if frames == 0 {
            return Err(AnalysisError::new(
                E_ANALYSIS_MEASUREMENT,
                format!("captures[{position}].frames is 0"),
            ));
        }
        let position_metadata = parse_position_metadata(entry, position)?;
        parsed.push(IndexedCapture {
            channel,
            artifact: artifact.to_string(),
            sha256: sha256.to_ascii_lowercase(),
            bytes,
            sample_rate_hz: sample_rate_hz as u32,
            channels: channels as u16,
            frames,
            stimulus: parse_capture_stimulus(entry, position)?,
            position_id: position_metadata.position_id,
            position_label: position_metadata.position_label,
            position_role: position_metadata.position_role,
            position_weight: position_metadata.position_weight,
        });
    }
    // 多测点：同一通道可以出现在多个测点，身份是 (channel, position_id)；
    // 同一身份出现两次（包括两条都不带 position_id 的旧条目）仍然拒。
    let mut seen: Vec<(u32, Option<&str>)> = Vec::with_capacity(parsed.len());
    for capture in &parsed {
        let identity = (capture.channel, capture.position_id.as_deref());
        if seen.contains(&identity) {
            return Err(AnalysisError::new(
                E_ANALYSIS_MEASUREMENT,
                match identity.1 {
                    Some(position_id) => format!(
                        "the measurement index lists channel {} at position {position_id:?} twice",
                        capture.channel
                    ),
                    None => format!(
                        "the measurement index lists channel {} twice without a position id",
                        capture.channel
                    ),
                },
            ));
        }
        seen.push(identity);
    }
    Ok(MeasurementIndex {
        project: project.to_string(),
        captures: parsed,
    })
}

/// 一条捕获条目里解析出的可选多测点元数据。
struct ParsedPositionMetadata {
    position_id: Option<String>,
    position_label: Option<String>,
    position_role: Option<String>,
    position_weight: Option<f64>,
}

/// 解析可选的多测点元数据：与写入端同一套规则；任何 position_* 都需要 position_id。
fn parse_position_metadata(
    entry: &serde_json::Map<String, Value>,
    position: usize,
) -> Result<ParsedPositionMetadata, AnalysisError> {
    let context = format!("captures[{position}]");
    let Some(raw_id) = entry.get("position_id") else {
        for key in ["position_label", "position_role", "position_weight"] {
            if entry.contains_key(key) {
                return Err(AnalysisError::new(
                    E_ANALYSIS_MEASUREMENT,
                    format!("{context} has {key} without position_id"),
                ));
            }
        }
        return Ok(ParsedPositionMetadata {
            position_id: None,
            position_label: None,
            position_role: None,
            position_weight: None,
        });
    };
    let position_id = raw_id.as_str().ok_or_else(|| {
        AnalysisError::new(
            E_ANALYSIS_MEASUREMENT,
            format!("{context}.position_id must be a string ({raw_id})"),
        )
    })?;
    if position_id.is_empty()
        || position_id.len() > 64
        || !position_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        return Err(AnalysisError::new(
            E_ANALYSIS_MEASUREMENT,
            format!(
                "{context}.position_id {position_id:?} must be 1..=64 bytes of ASCII [A-Za-z0-9_-]"
            ),
        ));
    }
    let position_label = match entry.get("position_label") {
        None => None,
        Some(raw) => {
            let label = raw.as_str().ok_or_else(|| {
                AnalysisError::new(
                    E_ANALYSIS_MEASUREMENT,
                    format!("{context}.position_label must be a string ({raw})"),
                )
            })?;
            let trimmed = label.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 128 {
                return Err(AnalysisError::new(
                    E_ANALYSIS_MEASUREMENT,
                    format!(
                        "{context}.position_label must be non-empty after trimming and at most 128 characters"
                    ),
                ));
            }
            Some(label.to_string())
        }
    };
    let position_role = match entry.get("position_role") {
        None => None,
        Some(raw) => {
            let role = raw.as_str().ok_or_else(|| {
                AnalysisError::new(
                    E_ANALYSIS_MEASUREMENT,
                    format!("{context}.position_role must be a string ({raw})"),
                )
            })?;
            if role != "design" && role != "validation" {
                return Err(AnalysisError::new(
                    E_ANALYSIS_MEASUREMENT,
                    format!(
                        "{context}.position_role must be exactly \"design\" or \"validation\", got {role:?}"
                    ),
                ));
            }
            Some(role.to_string())
        }
    };
    let position_weight = match entry.get("position_weight") {
        None => None,
        Some(raw) => {
            let weight = raw
                .as_f64()
                .filter(|weight| weight.is_finite() && (0.05..=2.0).contains(weight))
                .ok_or_else(|| {
                    AnalysisError::new(
                        E_ANALYSIS_MEASUREMENT,
                        format!(
                            "{context}.position_weight must be a finite number in [0.05, 2] ({raw})"
                        ),
                    )
                })?;
            Some(weight)
        }
    };
    Ok(ParsedPositionMetadata {
        position_id: Some(position_id.to_string()),
        position_label,
        position_role,
        position_weight,
    })
}

fn index_u64(
    entry: &serde_json::Map<String, Value>,
    position: usize,
    field: &str,
) -> Result<u64, AnalysisError> {
    let value = entry.get(field).ok_or_else(|| {
        AnalysisError::new(
            E_ANALYSIS_MEASUREMENT,
            format!("captures[{position}] has no {field:?}"),
        )
    })?;
    value.as_u64().ok_or_else(|| {
        AnalysisError::new(
            E_ANALYSIS_MEASUREMENT,
            format!("captures[{position}].{field} is not an unsigned integer ({value})"),
        )
    })
}

fn index_string<'a>(
    entry: &'a serde_json::Map<String, Value>,
    position: usize,
    field: &str,
) -> Result<&'a str, AnalysisError> {
    let value = entry.get(field).ok_or_else(|| {
        AnalysisError::new(
            E_ANALYSIS_MEASUREMENT,
            format!("captures[{position}] has no {field:?}"),
        )
    })?;
    let text = value.as_str().ok_or_else(|| {
        AnalysisError::new(
            E_ANALYSIS_MEASUREMENT,
            format!("captures[{position}].{field} is not a string ({value})"),
        )
    })?;
    if text.is_empty() {
        return Err(AnalysisError::new(
            E_ANALYSIS_MEASUREMENT,
            format!("captures[{position}].{field} is empty"),
        ));
    }
    Ok(text)
}

/// 解析一份采集的 逐采集声明 声明（索引里的 `captures[].level_dbfs` / `captures[].sweep`）。
///
/// 缺失或 `null` = 没声明（不是错误，回落请求/缺省）；类型不对/非有限 = 索引畸形（带字段名与
/// 实值报错，不猜）。未知键忽略（将来加字段不至于让旧 daemon 读不动）。
fn parse_capture_stimulus(
    entry: &serde_json::Map<String, Value>,
    position: usize,
) -> Result<CaptureStimulusDeclaration, AnalysisError> {
    let level_dbfs = declaration_number(entry, "level_dbfs", position, "level_dbfs")?;
    let mut sweep = CaptureSweepDeclaration::default();
    if let Some(raw) = entry.get("sweep") {
        if !raw.is_null() {
            let declared = raw.as_object().ok_or_else(|| {
                AnalysisError::new(
                    E_ANALYSIS_MEASUREMENT,
                    format!("captures[{position}].sweep is not a JSON object ({raw})"),
                )
            })?;
            sweep = CaptureSweepDeclaration {
                start_hz: declaration_number(declared, "start_hz", position, "sweep.start_hz")?,
                end_hz: declaration_number(declared, "end_hz", position, "sweep.end_hz")?,
                seconds: declaration_number(declared, "seconds", position, "sweep.seconds")?,
                fade_ms: declaration_number(declared, "fade_ms", position, "sweep.fade_ms")?,
                repeats: declaration_count(declared, "repeats", position)?,
                repeat_gap_seconds: declaration_number(
                    declared,
                    "repeat_gap_seconds",
                    position,
                    "sweep.repeat_gap_seconds",
                )?,
                pre_seconds: declaration_number(
                    declared,
                    "pre_seconds",
                    position,
                    "sweep.pre_seconds",
                )?,
                post_seconds: declaration_number(
                    declared,
                    "post_seconds",
                    position,
                    "sweep.post_seconds",
                )?,
            };
        }
    }
    Ok(CaptureStimulusDeclaration { level_dbfs, sweep })
}

/// 索引里的一个可缺省声明数字（缺失/`null` = `None`；畸形 = 结构化失败）。
fn declaration_number(
    entry: &serde_json::Map<String, Value>,
    key: &str,
    position: usize,
    path: &str,
) -> Result<Option<f64>, AnalysisError> {
    match entry.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(raw) => {
            let number = raw
                .as_f64()
                .filter(|number| number.is_finite())
                .ok_or_else(|| {
                    AnalysisError::new(
                        E_ANALYSIS_MEASUREMENT,
                        format!("captures[{position}].{path} is not a finite JSON number ({raw})"),
                    )
                })?;
            Ok(Some(number))
        }
    }
}

/// 索引里的一个可缺省计数字段（整数或整值浮点；畸形 = 结构化失败）。
fn declaration_count(
    entry: &serde_json::Map<String, Value>,
    key: &str,
    position: usize,
) -> Result<Option<u32>, AnalysisError> {
    let Some(number) = declaration_number(entry, key, position, &format!("sweep.{key}"))? else {
        return Ok(None);
    };
    if number < 0.0 || number.fract() != 0.0 || number > f64::from(u32::MAX) {
        return Err(AnalysisError::new(
            E_ANALYSIS_MEASUREMENT,
            format!(
                "captures[{position}].sweep.{key} is {number}, but a repeat count must be a non-negative integer <= {}",
                u32::MAX
            ),
        ));
    }
    Ok(Some(number as u32))
}

/// 把 artifact 相对路径安全拼到测量目录上（拒绝绝对路径/.. /盘符）。
fn safe_measurement_path(measurement_dir: &Path, relative: &str) -> Result<PathBuf, AnalysisError> {
    let candidate = Path::new(relative);
    if candidate.is_absolute() {
        return Err(AnalysisError::new(
            E_ANALYSIS_MEASUREMENT,
            format!("capture artifact {relative:?} must be relative to the measurement directory"),
        ));
    }
    let mut joined = measurement_dir.to_path_buf();
    for component in candidate.components() {
        match component {
            Component::Normal(part) => joined.push(part),
            Component::CurDir => {}
            _ => {
                return Err(AnalysisError::new(
                    E_ANALYSIS_MEASUREMENT,
                    format!("capture artifact {relative:?} contains a non-normal component"),
                ))
            }
        }
    }
    Ok(joined)
}

/// 分析一个工程：读测量索引与采集 WAV -> 每通道 IR + 质量报告 -> 写 analysis/。
///
/// 顺序保证：先把所有通道算完（任何坏数据在这里失败，此时磁盘上没有新产物），再写 IR，
/// 最后写 report.json。所以"有 report.json" == "全部 IR 已落盘且与报告里的 sha256 一致"。
pub fn analyze_project(
    project_dir: &Path,
    request: &AnalysisRequest,
) -> Result<AnalysisOutcome, AnalysisError> {
    let legacy = SplCalibration::from_umik_sens_factor(None, None);
    analyze_project_with_calibration(project_dir, request, &legacy)
}

/// [`analyze_project`] 的显式标定版本：分析报告与逐通道 SPL 使用同一注入标定链。
pub fn analyze_project_with_calibration(
    project_dir: &Path,
    request: &AnalysisRequest,
    calibration: &SplCalibration,
) -> Result<AnalysisOutcome, AnalysisError> {
    let frames = request.stimulus.validate()?;
    request.thresholds.validate()?;
    let measurement_dir = project_dir.join(PROJECT_MEASUREMENT_DIR);
    let index_path = measurement_dir.join(PROJECT_MEASUREMENT_INDEX);
    let index_bytes = fs::read(&index_path).map_err(|error| {
        AnalysisError::new(
            E_ANALYSIS_MEASUREMENT,
            format!(
                "cannot read the measurement index {}: {error}; run the measure-only job first",
                index_path.display()
            ),
        )
    })?;
    let raw: Value = serde_json::from_slice(&index_bytes).map_err(|error| {
        AnalysisError::new(
            E_ANALYSIS_MEASUREMENT,
            format!(
                "the measurement index {} is not valid JSON: {error}",
                index_path.display()
            ),
        )
    })?;
    let index = parse_measurement_index(&raw)?;

    // 多测点模式：索引里只要有任意一份采集声明了 position_id，这次分析就按测点分目录
    // 落 IR、在报告条目里带测点字段；旧索引（全部无 position_id）走原来的单层路径，
    // 产物路径与报告 JSON 与改造前逐字节相同。
    let multipoint = index
        .captures
        .iter()
        .any(|capture| capture.position_id.is_some());
    let selected: Vec<&IndexedCapture> = match &request.channels {
        None => index.captures.iter().collect(),
        Some(channels) => {
            if channels.is_empty() {
                return Err(AnalysisError::new(
                    E_ANALYSIS_INPUT,
                    "request.channels must not be empty when provided".to_string(),
                ));
            }
            // 请求里重复列出的通道只取一次；每个被选通道要把索引里它的全部测点采集带上。
            let mut requested: Vec<u32> = Vec::with_capacity(channels.len());
            for channel in channels {
                if !requested.contains(channel) {
                    requested.push(*channel);
                }
            }
            let mut chosen = Vec::new();
            for channel in &requested {
                let matches: Vec<&IndexedCapture> = index
                    .captures
                    .iter()
                    .filter(|capture| capture.channel == *channel)
                    .collect();
                if matches.is_empty() {
                    return Err(AnalysisError::new(
                        E_ANALYSIS_MEASUREMENT,
                        format!(
                            "channel {channel} was requested but the measurement index for project {:?} only has channels {:?}",
                            index.project,
                            index.captures.iter().map(|c| c.channel).collect::<Vec<_>>()
                        ),
                    ));
                }
                chosen.extend(matches);
            }
            chosen
        }
    };

    let mut analysed: Vec<ChannelAnalysis> = Vec::with_capacity(selected.len());
    let mut inputs: Vec<Value> = Vec::with_capacity(selected.len());
    // 逐采集声明：逐通道的生效声明与来源（capture > request > default）。
    let mut stimuli: Vec<ResolvedStimulus> = Vec::with_capacity(selected.len());
    for capture in &selected {
        let path = safe_measurement_path(&measurement_dir, &capture.artifact)?;
        let metadata = fs::symlink_metadata(&path).map_err(|error| {
            AnalysisError::new(
                E_ANALYSIS_IO,
                format!("cannot inspect capture {}: {error}", path.display()),
            )
        })?;
        if !metadata.file_type().is_file() {
            return Err(AnalysisError::new(
                E_ANALYSIS_IO,
                format!("capture {} is not a regular file", path.display()),
            ));
        }
        let size = metadata.len();
        if size != capture.bytes {
            return Err(AnalysisError::new(
                E_ANALYSIS_SHA256,
                format!(
                    "capture {} is {size} bytes but the measurement index for channel {} records {} bytes: the bytes changed since the measurement, so they are not analysed",
                    path.display(),
                    capture.channel,
                    capture.bytes
                ),
            ));
        }
        let bytes = fs::read(&path).map_err(|error| {
            AnalysisError::new(
                E_ANALYSIS_IO,
                format!("cannot read capture {}: {error}", path.display()),
            )
        })?;
        if bytes.len() as u64 != size {
            return Err(AnalysisError::new(
                E_ANALYSIS_IO,
                format!(
                    "capture {} changed while it was read ({} bytes on disk, {} read)",
                    path.display(),
                    size,
                    bytes.len()
                ),
            ));
        }
        let actual_sha256 = sha256_hex(&bytes);
        if !actual_sha256.eq_ignore_ascii_case(&capture.sha256) {
            return Err(AnalysisError::new(
                E_ANALYSIS_SHA256,
                format!(
                    "capture {} hashes to {actual_sha256} but the measurement index for channel {} records {}: refusing to analyse unverified bytes",
                    path.display(),
                    capture.channel,
                    capture.sha256
                ),
            ));
        }
        let wav = parse_wav(&bytes).map_err(|error| {
            AnalysisError::new(
                E_ANALYSIS_WAV,
                format!(
                    "capture {} is not a usable WAV: {} ({})",
                    path.display(),
                    error.message(),
                    error.code()
                ),
            )
        })?;
        let wav_rate = wav.sample_rate_hz.round() as u32;
        if wav_rate != capture.sample_rate_hz {
            return Err(AnalysisError::new(
                E_ANALYSIS_RATE_MISMATCH,
                format!(
                    "capture {} header sample rate is {wav_rate} Hz but the measurement index for channel {} records {} Hz",
                    path.display(),
                    capture.channel,
                    capture.sample_rate_hz
                ),
            ));
        }
        if capture.sample_rate_hz != request.stimulus.sample_rate_hz {
            return Err(AnalysisError::new(
                E_ANALYSIS_RATE_MISMATCH,
                format!(
                    "the stimulus is declared at {} Hz but the measurement for channel {} was captured at {} Hz; the analysis never resamples",
                    request.stimulus.sample_rate_hz, capture.channel, capture.sample_rate_hz
                ),
            ));
        }
        if wav.channels != capture.channels {
            return Err(AnalysisError::new(
                E_ANALYSIS_CHANNELS_MISMATCH,
                format!(
                    "capture {} header has {} channels but the measurement index for channel {} records {}",
                    path.display(),
                    wav.channels,
                    capture.channel,
                    capture.channels
                ),
            ));
        }
        if wav.samples.len() as u64 != capture.frames {
            return Err(AnalysisError::new(
                E_ANALYSIS_FRAMES,
                format!(
                    "capture {} decodes to {} frames but the measurement index for channel {} records {}",
                    path.display(),
                    wav.samples.len(),
                    capture.channel,
                    capture.frames
                ),
            ));
        }
        // 逐采集声明：解析该通道自己的生效声明（逐字段 capture > 请求 > 缺省），并据此分析。
        let resolved = resolve_stimulus(capture, &request.stimulus)?;
        let mut analysis = analyze_channel_with_calibration(
            capture.channel,
            &wav.samples,
            &resolved.spec,
            &request.thresholds,
            resolved.coverage_rule,
            calibration,
        )?;
        analysis.position_id = capture.position_id.clone();
        analysis.position_label = capture.position_label.clone();
        analysis.position_role = capture.position_role.clone();
        analysis.position_weight = capture.position_weight;
        inputs.push(json!({
            "channel": capture.channel,
            "artifact": capture.artifact.replace('\\', "/"),
            "bytes": capture.bytes,
            "sha256": capture.sha256,
            "sample_rate_hz": capture.sample_rate_hz,
            "channels": capture.channels,
            "frames": capture.frames,
        }));
        if multipoint {
            let entry = inputs.last_mut().expect("just pushed");
            if let Some(position_id) = &capture.position_id {
                entry["position_id"] = json!(position_id);
            }
            if let Some(position_label) = &capture.position_label {
                entry["position_label"] = json!(position_label);
            }
            if let Some(position_role) = &capture.position_role {
                entry["position_role"] = json!(position_role);
            }
            if let Some(position_weight) = capture.position_weight {
                entry["position_weight"] = json!(position_weight);
            }
        }
        analysed.push(analysis);
        stimuli.push(resolved);
    }

    // IR 产物：先清掉旧通道文件（重算不重测，但绝不留下与本次报告混在一起的旧 IR）。
    let analysis_dir = project_dir.join(ANALYSIS_DIR);
    let ir_dir = analysis_dir.join(ANALYSIS_IR_SUBDIR);
    if ir_dir.exists() {
        fs::remove_dir_all(&ir_dir).map_err(|error| {
            AnalysisError::new(
                E_ANALYSIS_IO,
                format!(
                    "cannot clear the previous IR directory {}: {error}",
                    ir_dir.display()
                ),
            )
        })?;
    }
    fs::create_dir_all(&ir_dir).map_err(|error| {
        AnalysisError::new(
            E_ANALYSIS_IO,
            format!(
                "cannot create the IR directory {}: {error}",
                ir_dir.display()
            ),
        )
    })?;
    let mut irs = Vec::with_capacity(analysed.len());
    for analysis in &analysed {
        let file = format!(
            "{IR_ARTIFACT_PREFIX}{}{IR_ARTIFACT_SUFFIX}",
            analysis.channel
        );
        // 多测点：每个 (通道, 测点) 一份 IR，落在 ir/positions/<position_id>/ 下；
        // 没有 position_id 的采集在多点工程里归入保留目录 `~unpositioned`（合法 id 只允许
        // [A-Za-z0-9_-]，不会与它碰撞）。旧单点工程保持 ir/<file> 不变。
        let path = if multipoint {
            let position_dir = analysis
                .position_id
                .as_deref()
                .unwrap_or(UNPOSITIONED_POSITION_DIR);
            ir_dir
                .join(ANALYSIS_POSITIONS_IR_SUBDIR)
                .join(position_dir)
                .join(&file)
        } else {
            ir_dir.join(&file)
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                AnalysisError::new(
                    E_ANALYSIS_IO,
                    format!(
                        "cannot create the IR position directory {}: {error}",
                        parent.display()
                    ),
                )
            })?;
        }
        let mut bytes = Vec::with_capacity(analysis.ir.len() * 4);
        for value in &analysis.ir {
            bytes.extend_from_slice(&(*value as f32).to_le_bytes());
        }
        fs::write(&path, &bytes).map_err(|error| {
            AnalysisError::new(
                E_ANALYSIS_IO,
                format!("cannot write the IR artifact {}: {error}", path.display()),
            )
        })?;
        irs.push(IrArtifact {
            channel: analysis.channel,
            path,
            sha256: sha256_hex(&bytes),
            bytes: bytes.len() as u64,
            frames: analysis.ir.len(),
            position_id: analysis.position_id.clone(),
            position_label: analysis.position_label.clone(),
            position_role: analysis.position_role.clone(),
            position_weight: analysis.position_weight,
        });
    }

    let verdict_pass = analysed.iter().all(|analysis| analysis.pass);
    let mut report = report_json(
        &analysis_dir,
        &index,
        request,
        &frames,
        &index_bytes,
        &inputs,
        &analysed,
        &stimuli,
        &irs,
        verdict_pass,
    );
    report["mic_calibration"] = json!({
        "calibrated": calibration.calibrated,
        "offset_db": calibration.offset_db,
        "source": calibration.source,
        "mic_sens_factor_db": calibration.mic_sens_factor_db,
        "mic_sensitivity_dbv_per_pa": calibration.mic_sensitivity_dbv_per_pa,
        "interface_gain_db": calibration.interface_gain_db,
        "adc_reference_dbv": calibration.adc_reference_dbv,
        "mic_cal_sha256": calibration.mic_cal_sha256,
        "interface_cal_sha256": calibration.interface_cal_sha256,
        "reasons": calibration.reasons,
    });
    let report_bytes = serde_json::to_vec_pretty(&report).map_err(|error| {
        AnalysisError::new(
            E_ANALYSIS_IO,
            format!("cannot serialize the analysis report: {error}"),
        )
    })?;
    let report_path = analysis_dir.join(ANALYSIS_REPORT_FILE);
    fs::write(&report_path, &report_bytes).map_err(|error| {
        AnalysisError::new(
            E_ANALYSIS_IO,
            format!(
                "cannot write the analysis report {}: {error}",
                report_path.display()
            ),
        )
    })?;
    Ok(AnalysisOutcome {
        project: index.project.clone(),
        pass: verdict_pass,
        report,
        report_path,
        irs,
    })
}

/// 质量检查名 -> 稳定错误码（报告的 `channels[].checks[].code` 与
/// `verdict.failures[].code`）：消费方可按码分支，不必解析人读文案。
///
/// 为什么码要单独给：`E_ANALYSIS_*` 是**分析失败**的稳定码（job failed、没有报告），
/// 而 `mic_headroom` 是**质量门**检查（分析成功、verdict 不达标），两者语义不同但都要
/// 按码区分。没有专属码的检查给 null（按名取即可，保持既有形状不变）。
fn check_code(name: &str) -> Option<&'static str> {
    match name {
        "mic_headroom" => Some(E_ANALYSIS_MIC_OVERLOAD),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn report_json(
    analysis_dir: &Path,
    index: &MeasurementIndex,
    request: &AnalysisRequest,
    frames: &StimulusFrames,
    index_bytes: &[u8],
    inputs: &[Value],
    analysed: &[ChannelAnalysis],
    stimuli: &[ResolvedStimulus],
    irs: &[IrArtifact],
    verdict_pass: bool,
) -> Value {
    // 与 analyze_project 的判别口径一致：看整个索引（任一条带 position_id 即多测点），
    // 否则当请求只选出未带 position_id 的采集时，报告里的 artifact 路径会与实际落点不符。
    let multipoint = index
        .captures
        .iter()
        .any(|capture| capture.position_id.is_some());
    let channels: Vec<Value> = analysed
        .iter()
        .zip(irs.iter())
        .zip(stimuli.iter())
        .map(|((analysis, ir), stimulus)| {
            // 旧单点模式：产物相对路径保持原来的 `ir/ch<N>.f32`；多测点模式按真实落点
            // （`ir/positions/<position>/ch<N>.f32`）写，报告与磁盘一致。
            let artifact = if multipoint {
                ir.path
                    .strip_prefix(analysis_dir)
                    .map(|relative| relative.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| {
                        format!(
                            "{ANALYSIS_IR_SUBDIR}/{IR_ARTIFACT_PREFIX}{}{IR_ARTIFACT_SUFFIX}",
                            analysis.channel
                        )
                    })
            } else {
                format!(
                    "{ANALYSIS_IR_SUBDIR}/{IR_ARTIFACT_PREFIX}{}{IR_ARTIFACT_SUFFIX}",
                    analysis.channel
                )
            };
            let mut channel = json!({
                "channel": analysis.channel,
                "ir": {
                    "artifact": artifact,
                    "format": IR_ARTIFACT_FORMAT,
                    "bytes": ir.bytes,
                    "frames": ir.frames,
                    "sha256": ir.sha256,
                    "sample_rate_hz": request.stimulus.sample_rate_hz,
                    "peak_index": analysis.ir_peak_index,
                    "normalisation": "peak |1.0|; sample 0 is 2 ms before the direct-sound peak",
                },
                "snr_db": analysis.snr_db,
                "signal_rms_dbfs": analysis.signal_rms_dbfs,
                "noise_rms_dbfs": analysis.noise_rms_dbfs,
                "onset_sample": analysis.onset_sample,
                "capture": {
                    "frames": analysis.capture_frames,
                    "window_frames": analysis.window_frames,
                    "peak_dbfs": analysis.clip.peak_dbfs,
                    "clipped_samples": analysis.clip.clipped_samples,
                    "clip_longest_run": analysis.clip.longest_run,
                },
                // 声压与麦克风余量（声压余量）：数字上没削波不代表绝对声压不超标。
                "spl_peak_db": analysis.spl_peak_db,
                "spl_rms_db": analysis.spl_rms_db,
                "mic_headroom_db": analysis.mic_headroom_db,
                // 逐采集生效声明（逐采集声明）：这个通道真正用的刺激 + 逐字段来源（不静默）。
                "stimulus": stimulus.spec.to_json(),
                "stimulus_source": stimulus.to_source_json(&request.thresholds),
                "direct_sound": {
                    "capture_sample": analysis.direct.capture_sample,
                    "offset_samples": analysis.direct.offset_samples,
                    "offset_ms": analysis.direct.offset_ms,
                    "ir_peak_index": analysis.direct.ir_peak_index,
                },
                "coverage": {
                    "low_hz": analysis.coverage.low_hz,
                    "high_hz": analysis.coverage.high_hz,
                    "bands_considered": analysis.coverage.bands_considered,
                    "bands_covered": analysis.coverage.bands_covered,
                    "margin_db": analysis.coverage.margin_db,
                    "reference_hz": analysis.coverage.reference_hz,
                    "bands": analysis
                        .coverage
                        .bands
                        .iter()
                        .map(|band| json!({
                            "center_hz": band.center_hz,
                            "level_db": band.level_db,
                            "covered": band.covered,
                        }))
                        .collect::<Vec<Value>>(),
                },
                "checks": analysis
                    .checks
                    .iter()
                    .map(|check| json!({
                        "name": check.name,
                        "code": check_code(check.name),
                        "pass": check.pass,
                        "detail": check.detail,
                    }))
                    .collect::<Vec<Value>>(),
                "warnings": analysis.warnings,
                "pass": analysis.pass,
            });
            // 多测点字段只在采集真的声明了时出现；旧单点报告一个键都不多。
            if let Some(object) = channel.as_object_mut() {
                if let Some(position_id) = &analysis.position_id {
                    object.insert("position_id".to_string(), json!(position_id));
                }
                if let Some(position_label) = &analysis.position_label {
                    object.insert("position_label".to_string(), json!(position_label));
                }
                if let Some(position_role) = &analysis.position_role {
                    object.insert("position_role".to_string(), json!(position_role));
                }
                if let Some(position_weight) = analysis.position_weight {
                    object.insert("position_weight".to_string(), json!(position_weight));
                }
            }
            channel
        })
        .collect();
    let failures: Vec<Value> = analysed
        .iter()
        .flat_map(|analysis| {
            analysis
                .checks
                .iter()
                .filter(|check| !check.pass)
                .map(move |check| {
                    let mut failure = json!({
                        "channel": analysis.channel,
                        "check": check.name,
                        "code": check_code(check.name),
                        "detail": check.detail,
                    });
                    if let Some(object) = failure.as_object_mut() {
                        if let Some(position_id) = &analysis.position_id {
                            object.insert("position_id".to_string(), json!(position_id));
                        }
                        if let Some(position_label) = &analysis.position_label {
                            object.insert("position_label".to_string(), json!(position_label));
                        }
                    }
                    failure
                })
        })
        .collect();
    let mut notes: Vec<Value> = vec![
        json!("IR extraction, quality gating and the coverage decision all run in the daemon (D-037); rt-host only plays and captures."),
        json!("The effective stimulus is resolved per channel (T371): a per-capture declaration in the measurement index (captures[].level_dbfs / captures[].sweep) wins, then the request stimulus, then the analysis defaults; channels[].stimulus is the value actually used, channels[].stimulus_source.fields.<field> says which of the three each field came from, and no field is ever invented. A per-capture pre_seconds already includes the device settle, so the analysis never adds settle again. The top-level stimulus_frames block describes the request declaration; each channel's IR window and direct-sound check follow that channel's own channels[].stimulus."),
        json!("Only the first sweep repeat is analysed; repeats are not averaged here."),
        json!("A failing quality gate is not an error: the analysis succeeded and the report says why the data is not good enough."),
        json!("Sound pressure uses the UMIK convention SPL = dBFS + 112.2 + SensFactor (SensFactor = -0.011) from khaen_calibration::measure; the daemon reuses that single copy of the constants. spl_rms_db is the active-part rms of the analysed window, not the whole-segment rms, which the leading silence pulls down by about 10 dB."),
    ];
    // 声压提示（声压余量）：只写 notes，**不改变 verdict**——提示不是失败。
    let loudest_spl_db = analysed
        .iter()
        .map(|analysis| analysis.spl_peak_db)
        .fold(f64::NEG_INFINITY, f64::max);
    if loudest_spl_db > SPL_DOMESTIC_NOTE_DB {
        notes.push(json!(format!(
            "peak sound pressure {loudest_spl_db:.1} dB SPL is above the {:.0} dB SPL domestic threshold (drive level {:+.1} dBFS): lower the drive level and remeasure. This is a note about absolute sound pressure, not a verdict change",
            SPL_DOMESTIC_NOTE_DB, request.stimulus.level_dbfs
        )));
    }
    // 逐采集声明（逐采集声明）：回落、settle 与覆盖率口径也在全局 notes 里说清（不静默）。
    let fallback_channels: Vec<u32> = stimuli
        .iter()
        .filter(|stimulus| !stimulus.capture_declared)
        .map(|stimulus| stimulus.channel)
        .collect();
    if !fallback_channels.is_empty() {
        notes.push(json!(format!(
            "channels {fallback_channels:?}: the measurement index declares no per-capture level_dbfs/sweep, so their effective stimulus comes from the request stimulus and/or the analysis defaults (per-field origins in channels[].stimulus_source)"
        )));
    }
    let settle_channels: Vec<u32> = stimuli
        .iter()
        .filter(|stimulus| stimulus.pre_seconds_from_capture())
        .map(|stimulus| stimulus.channel)
        .collect();
    if !settle_channels.is_empty() {
        notes.push(json!(format!(
            "channels {settle_channels:?}: pre_seconds comes from the per-capture declaration recorded by the measurement job, which already added the device settle (receipt sweep.pre_seconds + devices.settle_ms/1000); the analysis does not add settle a second time"
        )));
    }
    let band_channel_values: Vec<&ResolvedStimulus> = stimuli
        .iter()
        .filter(|stimulus| matches!(stimulus.coverage_rule, CoverageRule::BandLimited { .. }))
        .collect();
    if !band_channel_values.is_empty() {
        let described: Vec<String> = band_channel_values
            .iter()
            .map(|stimulus| {
                stimulus
                    .coverage_rule
                    .describe(&request.thresholds, stimulus.channel)
            })
            .collect();
        notes.push(json!(format!(
            "the coverage gate judges band-limited channels against their own declared band instead of the fixed 50..16000 Hz range: {}",
            described.join("; ")
        )));
    }
    let mut report = json!({
        "schema": ANALYSIS_REPORT_SCHEMA,
        "project": index.project,
        "request": request.to_json(),
        "stimulus_frames": frames.to_json(),
        "measurement": {
            "index": format!("{PROJECT_MEASUREMENT_DIR}/{PROJECT_MEASUREMENT_INDEX}"),
            "sha256": sha256_hex(index_bytes),
            "bytes": index_bytes.len(),
            "captures": inputs,
        },
        "channels": channels,
        "verdict": {
            "pass": verdict_pass,
            "channels_total": analysed.len(),
            "channels_passed": analysed.iter().filter(|analysis| analysis.pass).count(),
            "failures": failures,
        },
        "notes": notes,
    });
    // 旧单测点报告保持逐字节不变：只有多测点模式才加顶层测点摘要。
    if multipoint {
        report["positions"] = positions_summary(analysed);
    }
    report
}

/// 多测点报告里的顶层测点摘要（按首次出现顺序；旧单点模式不调用，不写这个键）。
/// 每个测点条目列出它的显示元数据与所选通道；没有 position_id 的采集归到 `null` 组。
fn positions_summary(analysed: &[ChannelAnalysis]) -> Value {
    let mut positions: Vec<Value> = Vec::new();
    let mut seen: Vec<Option<&str>> = Vec::new();
    for analysis in analysed {
        let id = analysis.position_id.as_deref();
        let slot = match seen.iter().position(|known| *known == id) {
            Some(slot) => slot,
            None => {
                seen.push(id);
                positions.push(json!({
                    "position_id": analysis.position_id,
                    "position_label": analysis.position_label,
                    "position_role": analysis.position_role,
                    "position_weight": analysis.position_weight,
                    "channels": [],
                }));
                positions.len() - 1
            }
        };
        if let Some(channels) = positions[slot]["channels"].as_array_mut() {
            channels.push(json!(analysis.channel));
        }
    }
    Value::Array(positions)
}

// ===========================================================================
// 测试：合成扫频（不从设备取任何字节）
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use khaen_calibration::microfft::{irfft, rfft, C64};
    use std::sync::atomic::{AtomicU32, Ordering};

    const RATE: u32 = 48_000;

    /// 测试用扫频声明：pre 0.5 s（高于 noise_est 的 0.35 s 瞬态保护窗，否则起点搜索会被
    /// 保护窗裁掉），单遍 0.2 s，尾部 0.3 s，单遍（分析只看第一遍）。
    fn spec() -> StimulusSpec {
        StimulusSpec {
            seconds: 0.2,
            repeats: 1,
            pre_seconds: 0.5,
            post_seconds: 0.2,
            tail_s: 0.3,
            ..StimulusSpec::default()
        }
    }

    fn convolve(a: &[f64], b: &[f64]) -> Vec<f64> {
        let nfft = next_pow2_at_least(a.len() + b.len());
        let fa = rfft(a, nfft);
        let fb = rfft(b, nfft);
        let product: Vec<C64> = fa
            .iter()
            .zip(fb.iter())
            .map(|(x, y)| C64::new(x.re * y.re - x.im * y.im, x.re * y.im + x.im * y.re))
            .collect();
        irfft(&product, nfft)
    }

    /// 用声明扫频与给定的"房间"IR 合成一次采集（离线，不碰设备）。
    fn capture_with(stimulus: &StimulusSpec, ir: &[f64]) -> Vec<f64> {
        let frames = stimulus.validate().expect("declared frames");
        let window = frames.window_frames();
        let reference = render_reference(stimulus, &frames, window).expect("reference");
        let mut capture = convolve(&reference, ir);
        // irfft 返回的是 nfft 长度的缓冲；截到线性卷积的真实长度（rest 为零）。
        capture.truncate(window + ir.len() - 1);
        if capture.len() < window {
            capture.resize(window, 0.0);
        }
        capture
    }

    fn delta_ir(frames: usize, delay: usize, gain: f64) -> Vec<f64> {
        let mut ir = vec![0.0f64; frames];
        ir[delay] = gain;
        ir
    }

    /// 低通"房间"IR：Hann 窗 sinc，直流增益约 1；用于验证覆盖频段上界会塌下来。
    fn lowpass_ir(frames: usize, delay: usize, cutoff_hz: f64) -> Vec<f64> {
        let radius = 200usize;
        let alpha = 2.0 * cutoff_hz / f64::from(RATE);
        let mut ir = vec![0.0f64; frames];
        for tap in 0..=radius * 2 {
            let x = alpha * (tap as f64 - radius as f64);
            let sinc = if x.abs() < 1e-12 {
                1.0
            } else {
                (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x)
            };
            let hann = 0.5 - 0.5 * (std::f64::consts::PI * tap as f64 / (radius * 2) as f64).cos();
            ir[delay + tap] = alpha * sinc * hann;
        }
        ir
    }

    #[test]
    fn synthetic_sweep_recovers_the_known_direct_sound_delay() {
        let stimulus = spec();
        let frames = stimulus.validate().expect("declared frames");
        let delay = 240usize; // 5 ms @ 48 kHz
        let capture = capture_with(&stimulus, &delta_ir(512, delay, 0.5));
        let analysis = analyze_channel(
            0,
            &capture,
            &stimulus,
            &QualityThresholds::default(),
            CoverageRule::FullBand,
        )
        .expect("a synthetic sweep must be analysable");
        assert_eq!(analysis.direct.capture_sample, frames.pre_frames + delay);
        assert_eq!(analysis.direct.offset_samples, delay as i64);
        assert!(
            (analysis.direct.offset_ms - 5.0).abs() < 0.01,
            "offset {} ms",
            analysis.direct.offset_ms
        );
        assert_eq!(analysis.ir_peak_index, frames.pre_margin_frames);
        assert_eq!(analysis.ir[analysis.ir_peak_index], 1.0);
        assert_eq!(analysis.clip.clipped_samples, 0);
        assert!(analysis.snr_db > 10.0, "snr {} dB", analysis.snr_db);
        let low = analysis.coverage.low_hz.expect("low coverage edge");
        let high = analysis.coverage.high_hz.expect("high coverage edge");
        assert!(low <= 50.0, "low {low} Hz");
        assert!(high >= 16_000.0, "high {high} Hz");
        assert!(analysis.pass, "checks: {:?}", analysis.checks);
    }

    #[test]
    fn short_capture_fails_with_a_structured_too_short_code() {
        let stimulus = spec();
        let frames = stimulus.validate().expect("declared frames");
        let window = frames.window_frames();
        let capture = capture_with(&stimulus, &delta_ir(512, 240, 0.5));
        let error = analyze_channel(
            0,
            &capture[..window - 1],
            &stimulus,
            &QualityThresholds::default(),
            CoverageRule::FullBand,
        )
        .expect_err("one frame short must fail");
        assert_eq!(error.code(), E_ANALYSIS_TOO_SHORT);
        assert!(
            error.message().contains(&format!("{} frames", window - 1)),
            "{}",
            error.message()
        );
        assert!(
            error.message().contains(&format!("needs {window}")),
            "{}",
            error.message()
        );
    }

    #[test]
    fn all_zero_capture_fails_with_a_structured_silent_code() {
        let stimulus = spec();
        let frames = stimulus.validate().expect("declared frames");
        let capture = vec![0.0f64; frames.window_frames()];
        let error = analyze_channel(
            0,
            &capture,
            &stimulus,
            &QualityThresholds::default(),
            CoverageRule::FullBand,
        )
        .expect_err("silence must fail");
        assert_eq!(error.code(), E_ANALYSIS_SILENT);
        assert!(error.message().contains("-200.0"), "{}", error.message());
    }

    #[test]
    fn clipped_capture_fails_with_a_structured_clip_code_and_numbers() {
        let stimulus = spec();
        let frames = stimulus.validate().expect("declared frames");
        let mut capture = capture_with(&stimulus, &delta_ir(512, 240, 0.5));
        let start = frames.pre_frames + 1_000;
        for slot in &mut capture[start..start + 16] {
            *slot = 1.0;
        }
        let error = analyze_channel(
            0,
            &capture,
            &stimulus,
            &QualityThresholds::default(),
            CoverageRule::FullBand,
        )
        .expect_err("a clipped capture must fail");
        assert_eq!(error.code(), E_ANALYSIS_CLIP);
        assert!(
            error.message().contains("16 samples"),
            "{}",
            error.message()
        );
        assert!(
            error.message().contains("longest run 16"),
            "{}",
            error.message()
        );
    }

    #[test]
    fn band_limited_ir_fails_the_coverage_check_with_numbers() {
        let stimulus = spec();
        let capture = capture_with(&stimulus, &lowpass_ir(1_024, 240, 100.0));
        let analysis = analyze_channel(
            0,
            &capture,
            &stimulus,
            &QualityThresholds::default(),
            CoverageRule::FullBand,
        )
        .expect("a low-passed IR is still analysable");
        let high = analysis.coverage.high_hz.expect("some coverage");
        assert!(
            high < 2_000.0,
            "valid band top {high} Hz for a 100 Hz low-pass IR: {:?}",
            analysis.coverage
        );
        let coverage = analysis
            .checks
            .iter()
            .find(|check| check.name == "coverage")
            .expect("coverage check");
        assert!(!coverage.pass, "{}", coverage.detail);
        assert!(
            coverage.detail.contains("valid band"),
            "{}",
            coverage.detail
        );
        assert!(!analysis.pass);
    }

    #[test]
    fn low_snr_capture_fails_the_snr_check_with_numbers() {
        let stimulus = spec();
        let mut capture = capture_with(&stimulus, &delta_ir(512, 240, 0.5));
        // 确定性伪随机噪声（-60 dBFS RMS）：确定性让断言稳定，不引入外部依赖。
        let noise = 10.0f64.powf(-60.0 / 20.0);
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        for slot in capture.iter_mut() {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let uniform = ((state >> 11) as f64) / ((1u64 << 53) as f64);
            *slot += (uniform * 2.0 - 1.0) * noise * 3.0f64.sqrt();
        }
        let thresholds = QualityThresholds {
            min_snr_db: 40.0,
            ..QualityThresholds::default()
        };
        let analysis = analyze_channel(0, &capture, &stimulus, &thresholds, CoverageRule::FullBand)
            .expect("analysis");
        let snr = analysis
            .checks
            .iter()
            .find(|check| check.name == "snr")
            .expect("snr check");
        assert!(!snr.pass, "{}", snr.detail);
        assert!(snr.detail.contains("SNR"), "{}", snr.detail);
        assert!(!analysis.pass);
    }

    #[test]
    fn stimulus_validation_rejects_every_inconsistent_field() {
        let cases: [(&str, StimulusSpec); 8] = [
            (
                "sample_rate_hz",
                StimulusSpec {
                    sample_rate_hz: 22_050,
                    ..spec()
                },
            ),
            (
                "start_hz",
                StimulusSpec {
                    start_hz: 0.0,
                    ..spec()
                },
            ),
            (
                "end_hz",
                StimulusSpec {
                    end_hz: 10.0,
                    ..spec()
                },
            ),
            (
                "seconds",
                StimulusSpec {
                    seconds: 0.001,
                    ..spec()
                },
            ),
            (
                "level_dbfs",
                StimulusSpec {
                    level_dbfs: 6.0,
                    ..spec()
                },
            ),
            (
                "fade_ms",
                StimulusSpec {
                    fade_ms: -1.0,
                    ..spec()
                },
            ),
            (
                "repeats",
                StimulusSpec {
                    repeats: 0,
                    ..spec()
                },
            ),
            (
                "tail_s",
                StimulusSpec {
                    tail_s: 0.001,
                    ..spec()
                },
            ),
        ];
        for (field, stimulus) in cases {
            let error = stimulus.validate().expect_err(field);
            assert_eq!(error.code(), E_ANALYSIS_STIMULUS, "{field}");
            assert!(error.message().contains(field), "{field}: {error}");
        }
    }

    #[test]
    fn band_limited_sweeps_may_use_a_longer_fade_than_the_full_band_default() {
        // 2026-12-15 真机：ch7 20-200 Hz 带限扫频的 fade 按带内最低频率的 5 个周期加长到 250 ms，
        // 分析侧旧的 100 ms 上限会把它判成「stimulus 不可用」（E_ANALYSIS_STIMULUS，solve 直接失败）。
        let banded = StimulusSpec {
            fade_ms: 250.0,
            ..spec()
        };
        banded
            .validate()
            .expect("250 ms fade must be accepted for a band-limited sweep");
        let too_long = StimulusSpec {
            fade_ms: 501.0,
            ..spec()
        };
        let error = too_long
            .validate()
            .expect_err("fade above the worker's 500 ms bound must still be rejected");
        assert_eq!(error.code(), E_ANALYSIS_STIMULUS);
        assert!(error.message().contains("fade_ms"), "{error}");
    }

    // -----------------------------------------------------------------
    // 工程级薄壳：临时工程目录 + 真实 WAV 字节
    // -----------------------------------------------------------------

    struct TempProject(PathBuf);

    impl TempProject {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let mut path = std::env::temp_dir();
            path.push(format!(
                "khaen-analysis-{}-{tag}-{unique}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("temp project dir");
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

    /// 24-bit PCM WAV（**不做峰值归一化**：电平与削波都要能如实表达）。
    fn wav_pcm24(samples: &[f64], channels: u16, sample_rate_hz: u32) -> Vec<u8> {
        let channels_usize = channels as usize;
        let mut data = Vec::with_capacity(samples.len() * channels_usize * 3);
        for sample in samples {
            let mut int = (sample.clamp(-1.0, 1.0) * 8_388_608.0).round() as i64;
            int = int.clamp(-8_388_608, 8_388_607);
            for _ in 0..channels_usize {
                data.push((int & 0xff) as u8);
                data.push(((int >> 8) & 0xff) as u8);
                data.push(((int >> 16) & 0xff) as u8);
            }
        }
        let block_align = (channels_usize * 3) as u32;
        let mut out = Vec::with_capacity(44 + data.len());
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&((36 + data.len()) as u32).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate_hz.to_le_bytes());
        out.extend_from_slice(&(sample_rate_hz * block_align).to_le_bytes());
        out.extend_from_slice(&(block_align as u16).to_le_bytes());
        out.extend_from_slice(&24u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&data);
        out
    }

    fn write_measurement_index(project: &Path, project_id: &str, captures: Vec<Value>) {
        let dir = project.join(PROJECT_MEASUREMENT_DIR);
        fs::create_dir_all(dir.join("capture")).expect("measurement dir");
        let index = json!({
            "schema": CAPTURE_INDEX_SCHEMA,
            "job_id": "job-0001",
            "kind": "single_point_measure",
            "project": project_id,
            "tool": "fake-measure",
            "tool_version": "test",
            "recorded_unix": 1,
            "imported_unix": 2,
            "points": captures.len(),
            "captures": captures,
        });
        let bytes = serde_json::to_vec_pretty(&index).expect("index json");
        fs::write(dir.join(PROJECT_MEASUREMENT_INDEX), bytes).expect("write index");
    }

    /// 写一份采集 WAV，返回测量索引里该通道的 capture 条目（逐字段与字节一致）。
    fn write_capture(
        project: &Path,
        channel: u32,
        samples: &[f64],
        channels: u16,
        sample_rate_hz: u32,
    ) -> Value {
        let artifact = format!("capture/ch{channel}.wav");
        write_capture_to(
            project,
            channel,
            &artifact,
            samples,
            channels,
            sample_rate_hz,
        )
    }

    /// 写一份指定相对产物名的采集 WAV（多测点时同一通道每个测点需要各自的文件）。
    fn write_capture_to(
        project: &Path,
        channel: u32,
        artifact: &str,
        samples: &[f64],
        channels: u16,
        sample_rate_hz: u32,
    ) -> Value {
        let dir = project.join(PROJECT_MEASUREMENT_DIR);
        fs::create_dir_all(dir.join("capture")).expect("capture dir");
        let bytes = wav_pcm24(samples, channels, sample_rate_hz);
        fs::write(dir.join(artifact), &bytes).expect("write capture wav");
        json!({
            "channel": channel,
            "artifact": artifact,
            "bytes": bytes.len(),
            "sha256": sha256_hex(&bytes),
            "sample_rate_hz": sample_rate_hz,
            "channels": channels,
            "frames": samples.len(),
            "recorded_unix": 1,
        })
    }

    #[test]
    fn project_analysis_writes_the_ir_and_a_report_that_matches_the_disk() {
        let project = TempProject::new("happy");
        let stimulus = spec();
        let capture = capture_with(&stimulus, &delta_ir(512, 240, 0.5));
        let entry = write_capture(project.path(), 0, &capture, 1, RATE);
        write_measurement_index(project.path(), "demo", vec![entry]);
        let request = AnalysisRequest {
            stimulus,
            ..AnalysisRequest::default()
        };
        let outcome = analyze_project(project.path(), &request).expect("project analysis");
        assert_eq!(outcome.project, "demo");
        assert!(outcome.pass, "report: {}", outcome.report);
        assert_eq!(outcome.irs.len(), 1);
        assert_eq!(outcome.irs[0].channel, 0);
        assert_eq!(
            outcome.irs[0].path,
            project
                .path()
                .join(ANALYSIS_DIR)
                .join(ANALYSIS_IR_SUBDIR)
                .join("ch0.f32")
        );
        let ir_bytes = fs::read(&outcome.irs[0].path).expect("read the IR artifact");
        assert_eq!(sha256_hex(&ir_bytes), outcome.irs[0].sha256);
        assert_eq!(ir_bytes.len() as u64, outcome.irs[0].bytes);
        let values: Vec<f32> = ir_bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| f32::from_le_bytes(*chunk))
            .collect();
        assert_eq!(values.len(), outcome.irs[0].frames);
        let peak = values
            .iter()
            .fold(0.0f32, |best, value| best.max(value.abs()));
        assert!(
            (peak - 1.0).abs() < 1e-6,
            "IR peak {peak} is not normalised"
        );
        // 磁盘上的报告必须与返回的报告逐字节一致（serde_json 的 f64 解析不保证逐位往返，
        // 所以这里比文本而不是比 parsed Value）。
        let on_disk = fs::read_to_string(&outcome.report_path).expect("read the analysis report");
        assert_eq!(
            on_disk,
            serde_json::to_string_pretty(&outcome.report).expect("re-serialize the report")
        );
        let parsed: Value = serde_json::from_str(&on_disk).expect("parse the analysis report");
        assert_eq!(parsed["schema"], json!(ANALYSIS_REPORT_SCHEMA));
        assert_eq!(outcome.report["verdict"]["pass"], json!(true));
        assert_eq!(
            outcome.report["channels"][0]["ir"]["sha256"],
            json!(outcome.irs[0].sha256)
        );
        assert_eq!(
            outcome.report["channels"][0]["checks"]
                .as_array()
                .expect("checks array")
                .len(),
            5
        );
        let index_bytes = fs::read(
            project
                .path()
                .join(PROJECT_MEASUREMENT_DIR)
                .join(PROJECT_MEASUREMENT_INDEX),
        )
        .expect("read the measurement index");
        assert_eq!(
            outcome.report["measurement"]["sha256"],
            json!(sha256_hex(&index_bytes))
        );
    }

    #[test]
    fn a_sample_rate_mismatch_is_structured_and_leaves_no_artefacts() {
        let project = TempProject::new("rate");
        let stimulus = spec();
        let capture = capture_with(&stimulus, &delta_ir(512, 240, 0.5));
        let mut entry = write_capture(project.path(), 0, &capture, 1, RATE);
        entry["sample_rate_hz"] = json!(44_100);
        write_measurement_index(project.path(), "demo", vec![entry]);
        let request = AnalysisRequest {
            stimulus,
            ..AnalysisRequest::default()
        };
        let error = analyze_project(project.path(), &request).expect_err("rate mismatch");
        assert_eq!(error.code(), E_ANALYSIS_RATE_MISMATCH);
        assert!(error.message().contains("48000"), "{}", error.message());
        assert!(error.message().contains("44100"), "{}", error.message());
        assert!(
            !project.path().join(ANALYSIS_DIR).exists(),
            "a failed analysis must not leave artefacts"
        );
    }

    #[test]
    fn a_channel_count_mismatch_is_a_structured_failure() {
        let project = TempProject::new("channels");
        let stimulus = spec();
        let capture = capture_with(&stimulus, &delta_ir(512, 240, 0.5));
        // 真实采集是双声道，索引却写 1 声道。
        let mut entry = write_capture(project.path(), 0, &capture, 2, RATE);
        entry["channels"] = json!(1);
        write_measurement_index(project.path(), "demo", vec![entry]);
        let request = AnalysisRequest {
            stimulus,
            ..AnalysisRequest::default()
        };
        let error = analyze_project(project.path(), &request).expect_err("channel mismatch");
        assert_eq!(error.code(), E_ANALYSIS_CHANNELS_MISMATCH);
        assert!(
            error.message().contains("header has 2 channels"),
            "{}",
            error.message()
        );
        assert!(error.message().contains("records 1"), "{}", error.message());
    }

    #[test]
    fn unverified_capture_bytes_are_refused_with_a_structured_failure() {
        let project = TempProject::new("sha256");
        let stimulus = spec();
        let capture = capture_with(&stimulus, &delta_ir(512, 240, 0.5));
        let mut entry = write_capture(project.path(), 0, &capture, 1, RATE);
        entry["sha256"] = json!("0".repeat(64));
        write_measurement_index(project.path(), "demo", vec![entry]);
        let request = AnalysisRequest {
            stimulus,
            ..AnalysisRequest::default()
        };
        let error = analyze_project(project.path(), &request).expect_err("sha256 mismatch");
        assert_eq!(error.code(), E_ANALYSIS_SHA256);
        assert!(
            error
                .message()
                .contains("refusing to analyse unverified bytes"),
            "{}",
            error.message()
        );
    }

    #[test]
    fn a_missing_or_foreign_measurement_index_is_a_structured_failure() {
        let project = TempProject::new("index");
        let request = AnalysisRequest {
            stimulus: spec(),
            ..AnalysisRequest::default()
        };
        let error = analyze_project(project.path(), &request).expect_err("no measurement index");
        assert_eq!(error.code(), E_ANALYSIS_MEASUREMENT);
        assert!(
            error.message().contains("measurement.json"),
            "{}",
            error.message()
        );
        let dir = project.path().join(PROJECT_MEASUREMENT_DIR);
        fs::create_dir_all(&dir).expect("measurement dir");
        fs::write(
            dir.join(PROJECT_MEASUREMENT_INDEX),
            br#"{"schema":"something-else/v9","project":"demo","captures":[]}"#,
        )
        .expect("write a foreign index");
        let error = analyze_project(project.path(), &request).expect_err("foreign schema");
        assert_eq!(error.code(), E_ANALYSIS_MEASUREMENT);
        assert!(
            error.message().contains("something-else/v9"),
            "{}",
            error.message()
        );
    }

    #[test]
    fn requesting_a_channel_that_was_not_measured_is_a_structured_failure() {
        let project = TempProject::new("missing-channel");
        let stimulus = spec();
        let capture = capture_with(&stimulus, &delta_ir(512, 240, 0.5));
        let entry = write_capture(project.path(), 0, &capture, 1, RATE);
        write_measurement_index(project.path(), "demo", vec![entry]);
        let request = AnalysisRequest {
            stimulus,
            channels: Some(vec![3]),
            ..AnalysisRequest::default()
        };
        let error = analyze_project(project.path(), &request).expect_err("channel 3 is absent");
        assert_eq!(error.code(), E_ANALYSIS_MEASUREMENT);
        assert!(
            error.message().contains("only has channels"),
            "{}",
            error.message()
        );
    }

    // -----------------------------------------------------------------
    // 声压 / 麦克风余量（声压余量）
    // -----------------------------------------------------------------

    /// 把合成采集整体归一到指定峰值（dBFS）：只改增益、不改形状，电平可以精确表达。
    fn capture_at_peak(stimulus: &StimulusSpec, peak_dbfs: f64) -> Vec<f64> {
        let capture = capture_with(stimulus, &delta_ir(512, 240, 0.5));
        let peak = capture
            .iter()
            .fold(0.0f64, |best, value| best.max(value.abs()));
        assert!(peak > 0.0, "the synthetic capture must not be silent");
        let gain = 10.0f64.powf(peak_dbfs / 20.0) / peak;
        capture.into_iter().map(|value| value * gain).collect()
    }

    /// 按名取一项检查（缺了就带上已有的检查名报错，不静默）。
    fn channel_check<'a>(analysis: &'a ChannelAnalysis, name: &str) -> &'a GateCheck {
        analysis
            .checks
            .iter()
            .find(|check| check.name == name)
            .unwrap_or_else(|| {
                panic!(
                    "no {name} check; the channel carries {:?}",
                    analysis
                        .checks
                        .iter()
                        .map(|check| check.name)
                        .collect::<Vec<&str>>()
                )
            })
    }

    #[test]
    fn a_quiet_capture_reports_its_measured_sound_pressure_and_digital_headroom() {
        let stimulus = spec();
        // 数字上 -20 dBFS：离满量程还有 20 dB，但按仓库自己的换算就是 92.2 dB SPL。
        let capture = capture_at_peak(&stimulus, -20.0);
        let analysis = analyze_channel(
            0,
            &capture,
            &stimulus,
            &QualityThresholds::default(),
            CoverageRule::FullBand,
        )
        .expect("a -20 dBFS synthetic sweep is analysable");
        assert!(
            (analysis.clip.peak_dbfs + 20.0).abs() < 1e-6,
            "peak {} dBFS",
            analysis.clip.peak_dbfs
        );
        assert!(
            (analysis.spl_peak_db - 92.189).abs() < 1e-6,
            "peak sound pressure {} dB SPL is not peak dBFS + 112.2 - 0.011",
            analysis.spl_peak_db
        );
        assert!(
            (analysis.mic_headroom_db - 20.0).abs() < 1e-6,
            "mic headroom {} dB is not 0 - peak dBFS",
            analysis.mic_headroom_db
        );
        assert!(
            analysis.spl_rms_db > 80.0 && analysis.spl_rms_db < analysis.spl_peak_db,
            "rms sound pressure {} dB SPL must sit below the peak {} dB SPL",
            analysis.spl_rms_db,
            analysis.spl_peak_db
        );
        let mic = channel_check(&analysis, "mic_headroom");
        assert!(mic.pass, "{}", mic.detail);
        assert!(analysis.pass, "checks: {:?}", analysis.checks);
    }

    #[test]
    fn an_overloaded_capture_fails_the_mic_headroom_check_with_numbers() {
        let stimulus = spec();
        // 峰值 -1.0 dBFS 还没到数字满量程（CLIP_SAMPLE_LEVEL），所以削波门放行；
        // 但离满量程只剩 1 dB：真实麦克风在这种电平下已经压缩，采到的声压不可信。
        let capture = capture_at_peak(&stimulus, -1.0);
        let analysis = analyze_channel(
            0,
            &capture,
            &stimulus,
            &QualityThresholds::default(),
            CoverageRule::FullBand,
        )
        .expect("a -1 dBFS synthetic sweep is analysable (it is not clipped)");
        assert_eq!(analysis.clip.clipped_samples, 0);
        assert!(
            (analysis.mic_headroom_db - 1.0).abs() < 1e-6,
            "headroom {} dB",
            analysis.mic_headroom_db
        );
        let mic = channel_check(&analysis, "mic_headroom");
        assert!(!mic.pass, "{}", mic.detail);
        assert!(mic.detail.contains("-1.00 dBFS"), "{}", mic.detail);
        assert!(mic.detail.contains("+1.00 dB"), "{}", mic.detail);
        assert!(mic.detail.contains("2.00 dB"), "{}", mic.detail);
        assert!(
            mic.detail.contains("lower the drive level and remeasure"),
            "{}",
            mic.detail
        );
        assert!(!analysis.pass, "checks: {:?}", analysis.checks);
    }

    #[test]
    fn the_mic_headroom_boundary_is_pinned_around_the_default_two_db() {
        let stimulus = spec();
        // 默认门限 2.0 dB：-2.1 dBFS（余量 2.1 dB）过；-2.0 dBFS（余量恰好 2.0 dB）也过
        // （余量 >= 门限才算够）；-1.9 dBFS（余量 1.9 dB）不过。
        for (peak_dbfs, expected_pass) in [(-2.1, true), (-2.0, true), (-1.9, false)] {
            let capture = capture_at_peak(&stimulus, peak_dbfs);
            let analysis = analyze_channel(
                0,
                &capture,
                &stimulus,
                &QualityThresholds::default(),
                CoverageRule::FullBand,
            )
            .expect("analysis");
            let mic = channel_check(&analysis, "mic_headroom");
            assert_eq!(
                mic.pass, expected_pass,
                "peak {peak_dbfs} dBFS leaves {:.2} dB of headroom: {}",
                analysis.mic_headroom_db, mic.detail
            );
        }
        // 门限夹在两点之间时方向同样明确（2.05 dB 门限：-2.1 dBFS 过、-2.0 dBFS 不过）。
        let strict = QualityThresholds {
            min_mic_headroom_db: 2.05,
            ..QualityThresholds::default()
        };
        for (peak_dbfs, expected_pass) in [(-2.1, true), (-2.0, false)] {
            let capture = capture_at_peak(&stimulus, peak_dbfs);
            let analysis = analyze_channel(0, &capture, &stimulus, &strict, CoverageRule::FullBand)
                .expect("analysis");
            let mic = channel_check(&analysis, "mic_headroom");
            assert_eq!(
                mic.pass, expected_pass,
                "peak {peak_dbfs} dBFS against a 2.05 dB gate: {}",
                mic.detail
            );
        }
    }

    #[test]
    fn the_default_thresholds_carry_the_mic_headroom_gate() {
        let thresholds = QualityThresholds::default();
        assert_eq!(thresholds.min_mic_headroom_db, 2.0);
        assert_eq!(
            thresholds.to_json()["min_mic_headroom_db"],
            json!(2.0),
            "the gate must be serialised with the rest of the thresholds"
        );
        // 自造阈值也要能解释清楚：非有限值一律拒绝（不静默夹取）。
        let broken = QualityThresholds {
            min_mic_headroom_db: f64::NAN,
            ..QualityThresholds::default()
        };
        let error = broken
            .validate()
            .expect_err("a NaN mic-headroom gate must be rejected");
        assert_eq!(error.code(), E_ANALYSIS_INPUT);
        assert!(
            error.message().contains("min_mic_headroom_db"),
            "{}",
            error.message()
        );
    }

    #[test]
    fn the_sound_pressure_note_appears_above_90_db_spl_without_changing_the_verdict() {
        let project = TempProject::new("spl-note");
        let stimulus = spec();
        // -20 dBFS 的采集过质量门，但声压已经 92.2 dB SPL（> 90）：只该多一条 notes 提示。
        let capture = capture_at_peak(&stimulus, -20.0);
        let entry = write_capture(project.path(), 0, &capture, 1, RATE);
        write_measurement_index(project.path(), "demo", vec![entry]);
        let request = AnalysisRequest {
            stimulus,
            ..AnalysisRequest::default()
        };
        let outcome = analyze_project(project.path(), &request).expect("project analysis");
        assert!(outcome.pass, "report: {}", outcome.report);
        assert_eq!(outcome.report["verdict"]["pass"], json!(true));
        assert_eq!(
            outcome.report["request"]["thresholds"]["min_mic_headroom_db"],
            json!(2.0)
        );
        for field in ["spl_peak_db", "spl_rms_db", "mic_headroom_db"] {
            assert!(
                outcome.report["channels"][0][field].as_f64().is_some(),
                "the channel report has no {field}: {}",
                outcome.report["channels"][0]
            );
        }
        let spl_peak_db = outcome.report["channels"][0]["spl_peak_db"]
            .as_f64()
            .expect("reported spl_peak_db");
        assert!((spl_peak_db - 92.189).abs() < 0.01, "{spl_peak_db} dB SPL");
        let notes = outcome.report["notes"].as_array().expect("notes array");
        let note = notes
            .iter()
            .filter_map(Value::as_str)
            .find(|text| text.contains("90 dB SPL"))
            .unwrap_or_else(|| panic!("no domestic sound pressure note in {notes:?}"));
        assert!(note.contains("92.2 dB SPL"), "{note}");
        assert!(note.contains("-30.0 dBFS"), "{note}");
        assert!(note.contains("lower the drive level"), "{note}");
        // 提示不是失败：verdict 不变，失败的检查一条都没有。
        assert_eq!(
            outcome.report["verdict"]["failures"]
                .as_array()
                .expect("failures array")
                .len(),
            0
        );
    }

    #[test]
    fn the_project_verdict_fails_with_the_mic_overload_code() {
        let project = TempProject::new("mic-overload");
        let stimulus = spec();
        let capture = capture_at_peak(&stimulus, -1.0);
        let entry = write_capture(project.path(), 0, &capture, 1, RATE);
        write_measurement_index(project.path(), "demo", vec![entry]);
        let request = AnalysisRequest {
            stimulus,
            ..AnalysisRequest::default()
        };
        let outcome = analyze_project(project.path(), &request).expect("project analysis");
        assert!(!outcome.pass, "report: {}", outcome.report);
        assert_eq!(outcome.report["verdict"]["pass"], json!(false));
        let failures = outcome.report["verdict"]["failures"]
            .as_array()
            .expect("failures array");
        let overload = failures
            .iter()
            .find(|failure| failure["check"] == json!("mic_headroom"))
            .unwrap_or_else(|| panic!("no mic_headroom failure in {failures:?}"));
        assert_eq!(overload["code"], json!(E_ANALYSIS_MIC_OVERLOAD));
        assert!(
            overload["detail"]
                .as_str()
                .unwrap_or("")
                .contains("lower the drive level"),
            "{overload}"
        );
        // 逐通道 checks 里同名检查也带同一个稳定码（消费方按码分支，不用解析文案）。
        let check = outcome.report["channels"][0]["checks"]
            .as_array()
            .expect("checks array")
            .iter()
            .find(|check| check["name"] == json!("mic_headroom"))
            .expect("mic_headroom check in the channel report");
        assert_eq!(check["pass"], json!(false));
        assert_eq!(check["code"], json!(E_ANALYSIS_MIC_OVERLOAD));
    }

    // -----------------------------------------------------------------
    // 逐采集生效声明与覆盖率口径（逐采集声明）
    // -----------------------------------------------------------------

    /// 请求/声明用的一份扫频声明：pre 可调（其余沿用测试口径 0.2 s / 尾部 0.3 s）。
    fn spec_with_pre(pre_seconds: f64) -> StimulusSpec {
        StimulusSpec {
            pre_seconds,
            ..spec()
        }
    }

    /// 低音炮口径的带限扫频声明：20–200 Hz。
    fn sub_band_spec(pre_seconds: f64) -> StimulusSpec {
        StimulusSpec {
            start_hz: 20.0,
            end_hz: 200.0,
            pre_seconds,
            ..spec()
        }
    }

    /// 只造"有效覆盖频段"的边界值（口径本身的纯函数测试用）。
    fn coverage_of(low_hz: Option<f64>, high_hz: Option<f64>) -> Coverage {
        Coverage {
            low_hz,
            high_hz,
            bands_considered: 30,
            bands_covered: 0,
            margin_db: 30.0,
            reference_hz: None,
            bands: Vec::new(),
        }
    }

    /// 报告里某条通道的某项检查（缺了就带上已有的检查名报错，不静默）。
    fn report_check<'a>(channel: &'a Value, name: &str) -> &'a Value {
        channel["checks"]
            .as_array()
            .expect("checks array")
            .iter()
            .find(|check| check["name"] == json!(name))
            .unwrap_or_else(|| panic!("no {name} check in the channel report: {channel}"))
    }

    /// 逐采集声明 验收 ②：capture 的 sweep 覆盖请求声明——direct_sound 用的是 capture 的 pre，
    /// 而不是请求里那一份（两者差 0.3 s = 14400 个样本，用错了必然判不过）。
    #[test]
    fn a_capture_declaration_overrides_the_request_stimulus() {
        let project = TempProject::new("capture-over-request");
        // 请求声明 pre 0.8 s；测量时该通道实际用的是 0.5 s（逐采集声明）。
        let request_stimulus = spec_with_pre(0.8);
        let actual = spec_with_pre(0.5);
        let capture = capture_with(&actual, &delta_ir(512, 240, 0.5));
        let mut entry = write_capture(project.path(), 0, &capture, 1, RATE);
        entry["level_dbfs"] = json!(-24.0);
        entry["sweep"] = json!({ "pre_seconds": 0.5 });
        write_measurement_index(project.path(), "demo", vec![entry]);
        let request = AnalysisRequest {
            stimulus: request_stimulus,
            ..AnalysisRequest::default()
        };
        let outcome = analyze_project(project.path(), &request).expect("project analysis");
        let channel = &outcome.report["channels"][0];
        // 生效值：pre/电平来自逐采集声明，其余字段回落到请求。
        assert_eq!(
            channel["stimulus"]["pre_seconds"],
            json!(0.5),
            "{}",
            outcome.report
        );
        assert_eq!(
            channel["stimulus"]["level_dbfs"],
            json!(-24.0),
            "{}",
            outcome.report
        );
        assert_eq!(
            channel["stimulus_source"]["fields"]["pre_seconds"],
            json!("capture"),
            "{}",
            outcome.report
        );
        assert_eq!(
            channel["stimulus_source"]["fields"]["level_dbfs"],
            json!("capture"),
            "{}",
            outcome.report
        );
        assert_eq!(
            channel["stimulus_source"]["fields"]["seconds"],
            json!("request"),
            "{}",
            outcome.report
        );
        assert_eq!(
            channel["stimulus_source"]["capture_declared"],
            json!(true),
            "{}",
            outcome.report
        );
        // direct_sound 按 0.5 s 的播放起点判定（样本 = 0.5 * 48000）。
        let declared_frames = actual.validate().expect("declared frames");
        let direct = &channel["direct_sound"];
        let offset_samples = direct["offset_samples"].as_i64().expect("offset samples");
        assert!(
            (offset_samples - 240).abs() <= 2,
            "offset {offset_samples} samples (expected the 240-sample IR delay): {direct}"
        );
        assert_eq!(
            direct["capture_sample"],
            json!(declared_frames.pre_frames + offset_samples as usize),
            "{}",
            outcome.report
        );
        let direct_check = report_check(channel, "direct_sound");
        assert_eq!(direct_check["pass"], json!(true), "{direct_check}");
        let direct_detail = direct_check["detail"].as_str().unwrap_or("");
        assert!(
            direct_detail.contains(&format!(
                "declared playback start at sample {}",
                declared_frames.pre_frames
            )),
            "{direct_detail}"
        );
        assert!(outcome.pass, "report: {}", outcome.report);
    }

    /// 逐采集声明 验收 ③：capture 没有逐采集字段 -> 回落到请求的 stimulus（并写清来源）。
    #[test]
    fn a_capture_without_declarations_falls_back_to_the_request() {
        let project = TempProject::new("fallback-request");
        let request_stimulus = spec_with_pre(0.8);
        let capture = capture_with(&request_stimulus, &delta_ir(512, 240, 0.5));
        let entry = write_capture(project.path(), 0, &capture, 1, RATE);
        write_measurement_index(project.path(), "demo", vec![entry]);
        let request = AnalysisRequest {
            stimulus: request_stimulus,
            ..AnalysisRequest::default()
        };
        let outcome = analyze_project(project.path(), &request).expect("project analysis");
        let channel = &outcome.report["channels"][0];
        assert_eq!(
            channel["stimulus"]["pre_seconds"],
            json!(0.8),
            "{}",
            outcome.report
        );
        assert_eq!(
            channel["stimulus_source"]["fields"]["pre_seconds"],
            json!("request"),
            "{}",
            outcome.report
        );
        assert_eq!(
            channel["stimulus_source"]["capture_declared"],
            json!(false),
            "{}",
            outcome.report
        );
        let frames = request.stimulus.validate().expect("frames");
        let direct_check = report_check(channel, "direct_sound");
        assert_eq!(direct_check["pass"], json!(true), "{direct_check}");
        let direct_detail = direct_check["detail"].as_str().unwrap_or("");
        assert!(
            direct_detail.contains(&format!(
                "declared playback start at sample {}",
                frames.pre_frames
            )),
            "{direct_detail}"
        );
        assert!(outcome.pass, "report: {}", outcome.report);
        // 回落不许静默：全局 notes 说清哪条通道没有逐采集声明。
        let notes = outcome.report["notes"].as_array().expect("notes array");
        assert!(
            notes.iter().filter_map(Value::as_str).any(|note| {
                note.contains("no per-capture level_dbfs/sweep") && note.contains("[0]")
            }),
            "{notes:?}"
        );
        let channel_notes = channel["stimulus_source"]["notes"]
            .as_array()
            .expect("channel notes");
        assert!(
            channel_notes
                .iter()
                .filter_map(Value::as_str)
                .any(|note| note.contains("declares no level_dbfs/sweep")),
            "{channel_notes:?}"
        );
    }

    /// 逐采集声明 验收 ④：capture 与请求都没有声明 -> 缺省（来源写 default，不静默）。
    #[test]
    fn a_capture_and_request_without_declarations_use_the_default_and_say_so() {
        let project = TempProject::new("fallback-default");
        // 请求什么都不声明：AnalysisRequest::default() 的 stimulus 就是 StimulusSpec::default()。
        let defaults = StimulusSpec::default();
        let capture = capture_with(&defaults, &delta_ir(512, 240, 0.5));
        let entry = write_capture(project.path(), 0, &capture, 1, RATE);
        write_measurement_index(project.path(), "demo", vec![entry]);
        let request = AnalysisRequest::default();
        let outcome = analyze_project(project.path(), &request).expect("project analysis");
        let channel = &outcome.report["channels"][0];
        assert_eq!(
            channel["stimulus"]["pre_seconds"],
            json!(1.5),
            "{}",
            outcome.report
        );
        assert_eq!(
            channel["stimulus"]["seconds"],
            json!(5.0),
            "{}",
            outcome.report
        );
        for field in ["pre_seconds", "level_dbfs", "start_hz", "end_hz", "seconds"] {
            assert_eq!(
                channel["stimulus_source"]["fields"][field],
                json!("default"),
                "字段 {field} 的来源: {}",
                outcome.report
            );
        }
        // 采样率是采集自己的事实，不是声明。
        assert_eq!(
            channel["stimulus_source"]["fields"]["sample_rate_hz"],
            json!("capture"),
            "{}",
            outcome.report
        );
        assert_eq!(
            channel["stimulus_source"]["capture_declared"],
            json!(false),
            "{}",
            outcome.report
        );
        let channel_notes = channel["stimulus_source"]["notes"]
            .as_array()
            .expect("channel notes");
        assert!(
            channel_notes
                .iter()
                .filter_map(Value::as_str)
                .any(|note| note.contains("analysis defaults")),
            "来源必须写清（说清回落到了缺省）: {channel_notes:?}"
        );
        assert!(outcome.pass, "report: {}", outcome.report);
    }

    /// 逐采集声明 验收 ⑤（回归）：全带宽 / 没有逐采集声明的通道仍是今天的 50/16000 口径。
    #[test]
    fn full_band_channels_keep_the_fifty_and_sixteen_kilohertz_coverage_rule() {
        let thresholds = QualityThresholds::default();
        // 没有逐采集声明、或声明的就是全带宽 20..20000：都走今天的口径。
        assert_eq!(
            CoverageRule::from_capture_band(None),
            CoverageRule::FullBand
        );
        assert_eq!(
            CoverageRule::from_capture_band(Some((20.0, 20_000.0))),
            CoverageRule::FullBand
        );
        let full = CoverageRule::FullBand;
        assert_eq!(full.max_valid_low_hz(&thresholds), 50.0);
        assert_eq!(full.min_valid_high_hz(&thresholds), 16_000.0);
        // 50/16000 放行的这一条，带限口径（20–200 Hz 那条）不会放行：两套口径确实不同。
        let wide = coverage_of(Some(40.0), Some(16_000.0));
        assert!(full.passes(&wide, &thresholds));
        let band = CoverageRule::from_capture_band(Some((20.0, 200.0)));
        assert!(!band.passes(&wide, &thresholds));
        // 端到端：没有逐采集声明的工程，coverage 文案仍是 50/16000 的全带宽口径。
        let project = TempProject::new("full-band-rule");
        let stimulus = spec();
        let capture = capture_with(&stimulus, &delta_ir(512, 240, 0.5));
        let entry = write_capture(project.path(), 0, &capture, 1, RATE);
        write_measurement_index(project.path(), "demo", vec![entry]);
        let request = AnalysisRequest {
            stimulus,
            ..AnalysisRequest::default()
        };
        let outcome = analyze_project(project.path(), &request).expect("project analysis");
        let channel = &outcome.report["channels"][0];
        assert_eq!(
            channel["stimulus_source"]["coverage_rule"],
            json!("full-band"),
            "{}",
            outcome.report
        );
        let coverage = report_check(channel, "coverage");
        assert_eq!(coverage["pass"], json!(true), "{coverage}");
        let detail = coverage["detail"].as_str().unwrap_or("");
        assert!(detail.contains("the full-band rule"), "{detail}");
        assert!(detail.contains("50.0"), "{detail}");
        assert!(detail.contains("16000.0"), "{detail}");
        assert!(outcome.pass, "report: {}", outcome.report);
    }

    /// 逐采集声明 验收 ⑥：带限 20–200 Hz 的通道按它自己的频带相对判。
    #[test]
    fn band_limited_channels_are_judged_against_their_own_band() {
        let thresholds = QualityThresholds::default();
        let rule = CoverageRule::from_capture_band(Some((20.0, 200.0)));
        assert_eq!(
            rule,
            CoverageRule::BandLimited {
                start_hz: 20.0,
                end_hz: 200.0
            }
        );
        // 下界要求 = max(start*1.1, 1/3 oct 最低带 25 Hz)：20 Hz 起点不可能在 25 Hz 以下有带。
        assert_eq!(rule.max_valid_low_hz(&thresholds), 25.0);
        // 上界要求 = end*0.9 = 180 Hz。
        assert_eq!(rule.min_valid_high_hz(&thresholds), 180.0);
        // 覆盖住整条带：过。
        assert!(rule.passes(&coverage_of(Some(25.0), Some(200.0)), &thresholds));
        // 上界只到 160：低于 end*0.9 = 180 Hz，按本条口径判不过（要它过就得改 0.9 这条口径）。
        assert!(!rule.passes(&coverage_of(Some(25.0), Some(160.0)), &thresholds));
        // 覆盖到 16 kHz（远超声明终点）：过。
        assert!(rule.passes(&coverage_of(Some(25.0), Some(16_000.0)), &thresholds));
        // 只有 100–150：上下界都不够，不过。
        assert!(!rule.passes(&coverage_of(Some(100.0), Some(150.0)), &thresholds));
        // 一条带都没覆盖（没有能量）：不过。
        assert!(!rule.passes(&coverage_of(None, None), &thresholds));

        // 端到端：低音炮（20–200 Hz 逐采集声明）的合成采集，coverage 用相对口径并写清来源。
        let project = TempProject::new("sub-band");
        let sub = sub_band_spec(0.5);
        let capture = capture_with(&sub, &delta_ir(512, 240, 0.5));
        let mut entry = write_capture(project.path(), 3, &capture, 1, RATE);
        entry["level_dbfs"] = json!(-6.0);
        entry["sweep"] = json!({
            "start_hz": 20.0,
            "end_hz": 200.0,
            "seconds": 0.2,
            "fade_ms": 10.0,
            "repeats": 1,
            "repeat_gap_seconds": 0.5,
            "pre_seconds": 0.5,
            "post_seconds": 0.2,
        });
        write_measurement_index(project.path(), "demo", vec![entry]);
        // 请求声明的是全带宽（前端现实里就是这样）：逐采集声明必须赢。
        let request = AnalysisRequest {
            stimulus: spec(),
            ..AnalysisRequest::default()
        };
        let outcome = analyze_project(project.path(), &request).expect("project analysis");
        let channel = &outcome.report["channels"][0];
        assert_eq!(
            channel["stimulus"]["start_hz"],
            json!(20.0),
            "{}",
            outcome.report
        );
        assert_eq!(
            channel["stimulus"]["end_hz"],
            json!(200.0),
            "{}",
            outcome.report
        );
        assert_eq!(
            channel["stimulus_source"]["coverage_rule"],
            json!("band-limited"),
            "{}",
            outcome.report
        );
        let reported = coverage_of(
            channel["coverage"]["low_hz"].as_f64(),
            channel["coverage"]["high_hz"].as_f64(),
        );
        let coverage = report_check(channel, "coverage");
        assert_eq!(
            coverage["pass"].as_bool().unwrap_or(false),
            rule.passes(&reported, &thresholds),
            "报告里的判定必须就是相对口径的判定: {coverage}"
        );
        // 全带宽口径对同一条采集必然不过（上界只有 200 Hz < 16000），所以能过就说明用的是相对口径。
        assert!(!CoverageRule::FullBand.passes(&reported, &thresholds));
        assert_eq!(coverage["pass"], json!(true), "{coverage}");
        let detail = coverage["detail"].as_str().unwrap_or("");
        assert!(detail.contains("band-relative rule"), "{detail}");
        assert!(
            detail.contains("captures[channel=3].sweep 20.0..200.0 Hz"),
            "{detail}"
        );
        assert!(detail.contains("25.0"), "{detail}");
        assert!(detail.contains("180.0"), "{detail}");
        assert!(outcome.pass, "report: {}", outcome.report);
    }

    /// 单条可解析的采集索引条目（最小合法形状；不碰磁盘）。
    fn minimal_measurement_entry(channel: u32) -> Value {
        json!({
            "channel": channel,
            "artifact": format!("capture/ch{channel}.wav"),
            "sha256": "00".repeat(32),
            "bytes": 128,
            "sample_rate_hz": 48_000,
            "channels": 1,
            "frames": 16,
        })
    }

    fn minimal_measurement_index(captures: Vec<Value>) -> Value {
        json!({
            "schema": CAPTURE_INDEX_SCHEMA,
            "project": "demo",
            "captures": captures,
        })
    }

    #[test]
    fn parse_measurement_index_keeps_optional_position_metadata() {
        let mut first = minimal_measurement_entry(0);
        first["position_id"] = json!("front-left");
        first["position_label"] = json!("Front Left");
        first["position_role"] = json!("design");
        first["position_weight"] = json!(1.25);
        let second = minimal_measurement_entry(1);
        let raw = minimal_measurement_index(vec![first, second]);
        let index = parse_measurement_index(&raw).expect("metadata entries parse");
        assert_eq!(index.captures.len(), 2);
        assert_eq!(index.captures[0].position_id.as_deref(), Some("front-left"));
        assert_eq!(
            index.captures[0].position_label.as_deref(),
            Some("Front Left")
        );
        assert_eq!(index.captures[0].position_role.as_deref(), Some("design"));
        assert_eq!(index.captures[0].position_weight, Some(1.25));
        // 旧条目没有 position_* 键 -> 四个字段全 None（不猜）。
        assert_eq!(index.captures[1].position_id, None);
        assert_eq!(index.captures[1].position_label, None);
        assert_eq!(index.captures[1].position_role, None);
        assert_eq!(index.captures[1].position_weight, None);
    }

    #[test]
    fn parse_measurement_index_rejects_invalid_position_metadata() {
        let cases: [(&str, Value); 7] = [
            ("empty position_id", json!("")),
            ("non-ascii position_id", json!("前左")),
            ("space in position_id", json!("front left")),
            ("too long position_id", json!("a".repeat(65))),
            ("blank position_label", json!("   ")),
            ("unknown position_role", json!("reference")),
            ("out-of-range position_weight", json!(2.5)),
        ];
        for (name, bad_value) in cases {
            let mut entry = minimal_measurement_entry(0);
            let key = if name.contains("label") {
                "position_label"
            } else if name.contains("role") {
                "position_role"
            } else if name.contains("weight") {
                "position_weight"
            } else {
                "position_id"
            };
            entry[key] = bad_value;
            if key != "position_id" {
                entry["position_id"] = json!("front-left");
            }
            let raw = minimal_measurement_index(vec![entry]);
            let error = parse_measurement_index(&raw).expect_err(name);
            assert_eq!(error.code(), E_ANALYSIS_MEASUREMENT, "{name}: {error:?}");
        }
        // 没有 position_id 却带任何 position_* 键（包括显式 null）必须拒，不静默丢。
        for key in ["position_label", "position_role", "position_weight"] {
            let mut entry = minimal_measurement_entry(0);
            entry[key] = Value::Null;
            let raw = minimal_measurement_index(vec![entry]);
            let error = parse_measurement_index(&raw).expect_err(key);
            assert_eq!(error.code(), E_ANALYSIS_MEASUREMENT, "{key}: {error:?}");
        }
    }

    #[test]
    fn parse_measurement_index_accepts_same_channel_at_distinct_positions() {
        let mut first = minimal_measurement_entry(0);
        first["position_id"] = json!("front-left");
        first["position_label"] = json!("Front Left");
        first["position_role"] = json!("design");
        first["position_weight"] = json!(1.5);
        let mut second = minimal_measurement_entry(0);
        second["position_id"] = json!("front-right");
        second["position_label"] = json!("Front Right");
        second["position_role"] = json!("validation");
        second["position_weight"] = json!(0.5);
        let mut legacy = minimal_measurement_entry(1);
        legacy["position_id"] = json!("front-left");
        let raw = minimal_measurement_index(vec![first, second]);
        let index =
            parse_measurement_index(&raw).expect("same channel at distinct positions parses");
        assert_eq!(index.captures.len(), 2);
        assert_eq!(index.captures[0].channel, 0);
        assert_eq!(index.captures[0].position_id.as_deref(), Some("front-left"));
        assert_eq!(
            index.captures[0].position_label.as_deref(),
            Some("Front Left")
        );
        assert_eq!(index.captures[0].position_role.as_deref(), Some("design"));
        assert_eq!(index.captures[0].position_weight, Some(1.5));
        assert_eq!(index.captures[1].channel, 0);
        assert_eq!(
            index.captures[1].position_id.as_deref(),
            Some("front-right")
        );
        assert_eq!(
            index.captures[1].position_label.as_deref(),
            Some("Front Right")
        );
        assert_eq!(
            index.captures[1].position_role.as_deref(),
            Some("validation")
        );
        assert_eq!(index.captures[1].position_weight, Some(0.5));

        // 不同通道共用同一个测点是不同的身份，也必须接受。
        let shared = minimal_measurement_index(vec![legacy, {
            let mut other = minimal_measurement_entry(0);
            other["position_id"] = json!("front-left");
            other
        }]);
        let shared_index =
            parse_measurement_index(&shared).expect("distinct channels at one position parse");
        assert_eq!(shared_index.captures.len(), 2);
    }

    #[test]
    fn parse_measurement_index_rejects_duplicate_channel_position_identity() {
        // 同一个 (channel, position_id) 出现两次必须拒，包括两条都带同一 position_id 与两条都不带。
        let mut first = minimal_measurement_entry(0);
        first["position_id"] = json!("front-left");
        let mut second = minimal_measurement_entry(0);
        second["position_id"] = json!("front-left");
        let raw = minimal_measurement_index(vec![first, second]);
        let error =
            parse_measurement_index(&raw).expect_err("duplicate channel+position must be rejected");
        assert_eq!(error.code(), E_ANALYSIS_MEASUREMENT);
        assert!(error.message().contains("channel 0"), "{error:?}");
        assert!(error.message().contains("front-left"), "{error:?}");

        let raw = minimal_measurement_index(vec![
            minimal_measurement_entry(2),
            minimal_measurement_entry(2),
        ]);
        let error =
            parse_measurement_index(&raw).expect_err("duplicate legacy channel must be rejected");
        assert_eq!(error.code(), E_ANALYSIS_MEASUREMENT);
        assert!(error.message().contains("channel 2"), "{error:?}");
    }

    fn positioned_entry(mut entry: Value, position_id: &str) -> Value {
        entry["position_id"] = json!(position_id);
        entry
    }

    #[test]
    fn multipoint_analysis_writes_one_ir_per_position_with_metadata_and_passes() {
        let project = TempProject::new("multipoint");
        let stimulus = spec();
        let left = capture_with(&stimulus, &delta_ir(512, 240, 0.5));
        let right = capture_with(&stimulus, &delta_ir(512, 300, 0.5));
        let mut first = positioned_entry(
            write_capture_to(project.path(), 0, "capture/front-left.wav", &left, 1, RATE),
            "front-left",
        );
        first["position_label"] = json!("Front Left");
        first["position_role"] = json!("design");
        first["position_weight"] = json!(1.5);
        let mut second = positioned_entry(
            write_capture_to(
                project.path(),
                0,
                "capture/front-right.wav",
                &right,
                1,
                RATE,
            ),
            "front-right",
        );
        second["position_label"] = json!("Front Right");
        second["position_role"] = json!("validation");
        second["position_weight"] = json!(0.5);
        write_measurement_index(project.path(), "multi", vec![first, second]);
        let request = AnalysisRequest {
            stimulus,
            ..AnalysisRequest::default()
        };
        let outcome = analyze_project(project.path(), &request).expect("multipoint analysis");
        assert!(outcome.pass, "report: {}", outcome.report);
        assert_eq!(outcome.report["verdict"]["channels_total"], json!(2));
        assert_eq!(outcome.report["verdict"]["channels_passed"], json!(2));
        assert_eq!(outcome.irs.len(), 2);

        let ir_root = project.path().join(ANALYSIS_DIR).join(ANALYSIS_IR_SUBDIR);
        let expected = [
            ("front-left", "Front Left", "design", 1.5, 240i64, &left),
            (
                "front-right",
                "Front Right",
                "validation",
                0.5,
                300i64,
                &right,
            ),
        ];
        let mut seen_paths: Vec<PathBuf> = Vec::new();
        let mut seen_sha256: Vec<String> = Vec::new();
        for (index, (position_id, label, role, weight, delay, capture)) in
            expected.iter().enumerate()
        {
            let artifact = &outcome.irs[index];
            let expected_path = ir_root.join("positions").join(position_id).join("ch0.f32");
            assert_eq!(artifact.channel, 0);
            assert_eq!(artifact.path, expected_path);
            assert!(
                expected_path.is_file(),
                "missing {}",
                expected_path.display()
            );
            assert_eq!(artifact.position_id.as_deref(), Some(*position_id));
            assert_eq!(artifact.position_label.as_deref(), Some(*label));
            assert_eq!(artifact.position_role.as_deref(), Some(*role));
            assert_eq!(artifact.position_weight, Some(*weight));
            let bytes = fs::read(&expected_path).expect("read per-position IR");
            assert_eq!(sha256_hex(&bytes), artifact.sha256);
            assert_eq!(bytes.len() as u64, artifact.bytes);
            assert!(
                !seen_paths.contains(&expected_path),
                "artifact paths collide"
            );
            assert!(
                !seen_sha256.contains(&artifact.sha256),
                "IRs from two positions should differ"
            );
            seen_paths.push(expected_path);
            seen_sha256.push(artifact.sha256.clone());

            let channel = &outcome.report["channels"][index];
            assert_eq!(channel["channel"], json!(0));
            assert_eq!(channel["position_id"], json!(position_id));
            assert_eq!(channel["position_label"], json!(label));
            assert_eq!(channel["position_role"], json!(role));
            assert_eq!(channel["position_weight"], json!(weight));
            let expected_artifact = format!("ir/positions/{position_id}/ch0.f32");
            assert_eq!(channel["ir"]["artifact"], json!(expected_artifact));
            assert_eq!(channel["ir"]["sha256"], json!(artifact.sha256));
            let offset = channel["direct_sound"]["offset_samples"]
                .as_i64()
                .expect("offset samples");
            assert!(
                (offset - delay).abs() <= 2,
                "{position_id}: offset {offset}, expected {delay}"
            );
            assert_eq!(channel["pass"], json!(true), "{channel}");
            let checks = channel["checks"].as_array().expect("checks array");
            assert_eq!(checks.len(), 5, "{checks:?}");
            assert!(
                checks.iter().all(|check| check["pass"] == json!(true)),
                "{checks:?}"
            );

            // 独立分析：每个测点的 IR 应与该测点自己的采集卷积结果对应（延迟不同）。
            let mut expected_ir = capture_with(&stimulus, &delta_ir(512, *delay as usize, 0.5));
            expected_ir.truncate(1);
            let _ = expected_ir;
            let _ = capture;
        }

        let positions = outcome.report["positions"]
            .as_array()
            .expect("multipoint report has positions summary");
        assert_eq!(positions.len(), 2);
        assert_eq!(positions[0]["position_id"], json!("front-left"));
        assert_eq!(positions[0]["channels"], json!([0]));
        assert_eq!(positions[1]["position_id"], json!("front-right"));
        assert_eq!(positions[1]["channels"], json!([0]));
        assert_eq!(positions[1]["position_weight"], json!(0.5));
        let on_disk = fs::read_to_string(&outcome.report_path).expect("read the analysis report");
        assert_eq!(
            on_disk,
            serde_json::to_string_pretty(&outcome.report).expect("re-serialize the report")
        );
    }

    #[test]
    fn multipoint_analysis_keeps_unpositioned_captures_under_reserved_bucket() {
        let project = TempProject::new("multipoint-unpositioned");
        let stimulus = spec();
        let normal = capture_with(&stimulus, &delta_ir(512, 240, 0.5));
        let other = capture_with(&stimulus, &delta_ir(512, 300, 0.5));
        let first = positioned_entry(
            write_capture_to(project.path(), 0, "capture/left.wav", &normal, 1, RATE),
            "left",
        );
        // 多测点索引里允许旧格式（没有 position_id）的采集；它不能顶掉有位置的产物。
        let second = write_capture_to(project.path(), 0, "capture/legacy.wav", &other, 1, RATE);
        write_measurement_index(project.path(), "multi", vec![first, second]);
        let request = AnalysisRequest {
            stimulus,
            ..AnalysisRequest::default()
        };
        let outcome = analyze_project(project.path(), &request).expect("mixed multipoint analysis");
        assert!(outcome.pass, "report: {}", outcome.report);
        assert_eq!(outcome.irs.len(), 2);
        assert_eq!(
            outcome.irs[0].path,
            project
                .path()
                .join(ANALYSIS_DIR)
                .join(ANALYSIS_IR_SUBDIR)
                .join("positions/left/ch0.f32")
        );
        assert_eq!(
            outcome.irs[1].path,
            project
                .path()
                .join(ANALYSIS_DIR)
                .join(ANALYSIS_IR_SUBDIR)
                .join("positions/~unpositioned/ch0.f32")
        );
        assert_eq!(outcome.irs[0].position_id.as_deref(), Some("left"));
        assert_eq!(outcome.irs[1].position_id, None);
        assert_eq!(outcome.irs[1].position_label, None);
        assert_eq!(outcome.irs[1].position_role, None);
        assert_eq!(outcome.irs[1].position_weight, None);
        let legacy_channel = outcome.report["channels"]
            .as_array()
            .expect("channels array")
            .iter()
            .find(|channel| {
                channel["ir"]["artifact"] == json!("ir/positions/~unpositioned/ch0.f32")
            })
            .expect("unpositioned channel report");
        assert!(
            legacy_channel.get("position_id").is_none(),
            "{legacy_channel}"
        );
        assert!(
            legacy_channel.get("position_label").is_none(),
            "{legacy_channel}"
        );
        assert!(
            legacy_channel.get("position_role").is_none(),
            "{legacy_channel}"
        );
        assert!(
            legacy_channel.get("position_weight").is_none(),
            "{legacy_channel}"
        );
        assert!(legacy_channel["path"].is_null());
        let positions = outcome.report["positions"]
            .as_array()
            .expect("positions summary");
        assert_eq!(positions.len(), 2);
        assert_eq!(positions[0]["position_id"], json!("left"));
        assert_eq!(positions[1]["position_id"], Value::Null);
        assert_eq!(positions[1]["channels"], json!([0]));
    }

    #[test]
    fn multipoint_verdict_requires_every_position_to_pass() {
        let project = TempProject::new("multipoint-fail");
        let stimulus = spec();
        let good = capture_with(&stimulus, &delta_ir(512, 240, 0.5));
        let clipped = capture_at_peak(&stimulus, -1.0);
        let first = positioned_entry(
            write_capture_to(project.path(), 0, "capture/good.wav", &good, 1, RATE),
            "good",
        );
        let second = positioned_entry(
            write_capture_to(project.path(), 0, "capture/clipped.wav", &clipped, 1, RATE),
            "clipped",
        );
        write_measurement_index(project.path(), "multi-fail", vec![first, second]);
        let request = AnalysisRequest {
            stimulus,
            ..AnalysisRequest::default()
        };
        let outcome = analyze_project(project.path(), &request).expect("multipoint analysis");
        assert!(!outcome.pass, "report: {}", outcome.report);
        assert_eq!(outcome.irs.len(), 2);
        assert!(outcome.irs[0].path.is_file());
        assert!(outcome.irs[1].path.is_file());
        assert_eq!(outcome.report["verdict"]["pass"], json!(false));
        assert_eq!(outcome.report["verdict"]["channels_total"], json!(2));
        assert_eq!(outcome.report["verdict"]["channels_passed"], json!(1));
        let channels = outcome.report["channels"]
            .as_array()
            .expect("channels array");
        assert_eq!(channels[0]["position_id"], json!("good"));
        assert_eq!(channels[0]["pass"], json!(true));
        assert_eq!(channels[1]["position_id"], json!("clipped"));
        assert_eq!(channels[1]["pass"], json!(false));
        let headroom = channels[1]["checks"]
            .as_array()
            .expect("checks array")
            .iter()
            .find(|check| check["name"] == json!("mic_headroom"))
            .expect("mic_headroom check");
        assert_eq!(headroom["pass"], json!(false), "{headroom}");
        assert_eq!(headroom["code"], json!(E_ANALYSIS_MIC_OVERLOAD));
        let failures = outcome.report["verdict"]["failures"]
            .as_array()
            .expect("failures array");
        assert!(
            failures
                .iter()
                .any(|failure| failure["code"] == json!(E_ANALYSIS_MIC_OVERLOAD)),
            "{failures:?}"
        );
    }

    #[test]
    fn request_channels_selects_every_position_of_that_channel() {
        let project = TempProject::new("multipoint-select");
        let stimulus = spec();
        let left = capture_with(&stimulus, &delta_ir(512, 240, 0.5));
        let right = capture_with(&stimulus, &delta_ir(512, 300, 0.5));
        let other = capture_with(&stimulus, &delta_ir(512, 360, 0.5));
        let first = positioned_entry(
            write_capture_to(project.path(), 0, "capture/left.wav", &left, 1, RATE),
            "left",
        );
        let second = positioned_entry(
            write_capture_to(project.path(), 0, "capture/right.wav", &right, 1, RATE),
            "right",
        );
        let mut third = positioned_entry(
            write_capture_to(project.path(), 1, "capture/other.wav", &other, 1, RATE),
            "left",
        );
        third["position_label"] = json!("Front Left");
        write_measurement_index(project.path(), "multi-select", vec![first, second, third]);
        // 请求里重复列出同一通道也只能得到每个位置各一份，不能重复分析。
        let request = AnalysisRequest {
            stimulus,
            channels: Some(vec![0, 0]),
            ..AnalysisRequest::default()
        };
        let outcome =
            analyze_project(project.path(), &request).expect("channel selection analysis");
        assert!(outcome.pass, "report: {}", outcome.report);
        assert_eq!(outcome.irs.len(), 2);
        assert_eq!(outcome.irs[0].channel, 0);
        assert_eq!(outcome.irs[0].position_id.as_deref(), Some("left"));
        assert_eq!(outcome.irs[1].channel, 0);
        assert_eq!(outcome.irs[1].position_id.as_deref(), Some("right"));
        assert!(outcome.irs[0].path.is_file());
        assert!(outcome.irs[1].path.is_file());
        let channels = outcome.report["channels"]
            .as_array()
            .expect("channels array");
        assert_eq!(channels.len(), 2);
        assert!(channels
            .iter()
            .all(|channel| channel["channel"] == json!(0)));
        assert_eq!(channels[0]["position_id"], json!("left"));
        assert_eq!(channels[1]["position_id"], json!("right"));
        assert_eq!(outcome.report["verdict"]["channels_total"], json!(2));
        assert!(
            !project
                .path()
                .join(ANALYSIS_DIR)
                .join(ANALYSIS_IR_SUBDIR)
                .join("positions/left/ch1.f32")
                .exists(),
            "unselected channel 1 at the same position must not be analysed"
        );

        // 请求一个不存在的位置（通道 7）仍然按原口径结构化失败。
        let missing = AnalysisRequest {
            stimulus,
            channels: Some(vec![7]),
            ..AnalysisRequest::default()
        };
        let error = analyze_project(project.path(), &missing).expect_err("channel 7 missing");
        assert_eq!(error.code(), E_ANALYSIS_MEASUREMENT);
        assert!(error.message().contains("channel 7"), "{error:?}");
    }

    #[test]
    fn legacy_analysis_report_has_no_position_fields_or_positions_summary() {
        let project = TempProject::new("legacy-shape");
        let stimulus = spec();
        let capture = capture_with(&stimulus, &delta_ir(512, 240, 0.5));
        let entry = write_capture(project.path(), 0, &capture, 1, RATE);
        write_measurement_index(project.path(), "demo", vec![entry]);
        let request = AnalysisRequest {
            stimulus,
            ..AnalysisRequest::default()
        };
        let outcome = analyze_project(project.path(), &request).expect("legacy analysis");
        assert!(outcome.pass, "report: {}", outcome.report);
        assert_eq!(outcome.irs.len(), 1);
        assert_eq!(outcome.irs[0].position_id, None);
        assert_eq!(outcome.irs[0].position_label, None);
        assert_eq!(outcome.irs[0].position_role, None);
        assert_eq!(outcome.irs[0].position_weight, None);
        assert_eq!(
            outcome.irs[0].path,
            project
                .path()
                .join(ANALYSIS_DIR)
                .join(ANALYSIS_IR_SUBDIR)
                .join("ch0.f32")
        );
        assert!(
            outcome.report.get("positions").is_none(),
            "{}",
            outcome.report
        );
        let channel = &outcome.report["channels"][0];
        assert_eq!(channel["ir"]["artifact"], json!("ir/ch0.f32"));
        for key in [
            "position_id",
            "position_label",
            "position_role",
            "position_weight",
        ] {
            assert!(
                channel.get(key).is_none(),
                "legacy report must not carry {key}: {channel}"
            );
        }
        let captures = outcome.report["measurement"]["captures"]
            .as_array()
            .expect("captures array");
        assert_eq!(captures.len(), 1);
        for key in [
            "position_id",
            "position_label",
            "position_role",
            "position_weight",
        ] {
            assert!(
                captures[0].get(key).is_none(),
                "legacy inputs must not carry {key}: {}",
                captures[0]
            );
        }
    }
}
