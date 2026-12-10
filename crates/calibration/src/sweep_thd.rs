//! 对数扫频一次录音同时给出**频响**与**逐频点 THD**（Farina 式谐波时间分离）。
//!
//! # 为什么必须留着原始录音
//!
//! `deconvolve`（以及 `ir_extract`）返回的 IR 是**截断**到 `sweep_frames + tail_s` 的。
//! 对数扫频的各阶谐波在反卷积结果里落在**线性 IR 之前**（负时间 → 按圆周卷积绕到数组尾部），
//! 那一段正好被截断掉。也就是说：**只有 IR 算不出失真**。要算失真必须回到
//! `recording + sweep` 这两个原始输入，自己决定 `nfft` 与窗口。
//! [`analyze`] 因此只吃原始录音，不接 `DeconvolvedIr`。
//!
//! # 时间轴约定（全部数值都从这里来）
//!
//! 激励（与 `ir_extract::render_sweep` 同一公式）是上升对数扫频：
//!
//! `text
//!   f(t)     = f0 * r^(t/T),          r = f1 / f0
//!   phase(t) = 2*pi*f0*T/ln(r) * (exp(t/T*ln(r)) - 1)
//! `
//!
//! 第 n 阶谐波（n>=2）在反卷积结果里出现在线性 IR **之前**
//!
//! `text
//!   lead_n = T * ln(n) / ln(r)          [秒]
//! `
//!
//! 即「第 n 阶谐波比基频早到 lead_n」。把窗口放在 `峰值 ± lead_n`（按 `nfft` 取模）
//! 就能把各阶谐波在时间上分开 —— 这是对数扫频相比单频逐点扫描的唯一优势，
//! 也是本模块存在的理由。
//!
//! 频点 f 处第 n 阶谐波的**输出频率**是 `n*f`，所以
//!
//! `text
//!   THD(f) = sqrt( sum_{n>=2} |H_n(n*f)|^2 ) / |H_1(f)|
//! `
//!
//! 其中 `H_1` 是线性 IR 窗的谱、`H_n` 是第 n 阶窗的谱。两者用**同一个窗形与窗长**，
//! 归一化因子在比值里抵消（这是本模块能出绝对百分比 % 而不是相对值的原因）。
//!
//! # 诚实边界（写进数据，不靠注释纪律）
//!
//! - 窗口长度 = `window_fraction × 最小阶间距`。窗越短，低频分辨率越差（12 Hz 量级），
//!   所以低频点会被判成 [`ThdStatus::BelowNoiseFloor`] 或由上层包络标成外推/代理，
//!   **不会**悄悄给出一个看起来很像实测的数字。
//! - 某一阶的 `n*f` 超过 Nyquist 或超过扫频上限 `f1` 时，该阶**丢掉**并把点标成
//!   [`ThdStatus::Partial`]（此时 THD 只会低估，是下界）。
//! - 基频信噪比不足时判 [`ThdStatus::BelowNoiseFloor`]，`thd_ratio` 为 `None`。
//! - 本模块只做离线数学：不打开声卡、不碰设备、不出声。

use crate::ir_extract::render_sweep as render_timeline_stimulus;
use crate::microfft::{irfft, next_pow2_at_least, rfft, C64};
use crate::sweep::SweepTimeline;

/// 频响/失真形状非法（扫频区间、帧数、峰值）。
pub const BAD_SHAPE: &str = "E_SWEEP_THD_SHAPE";
/// 分析配置非法（阶次、窗占比、频点表）。
pub const BAD_CONFIG: &str = "E_SWEEP_THD_CONFIG";
/// 输入非法（录音为空、录音短于一个扫频、窗口落不进数组）。
pub const BAD_INPUT: &str = "E_SWEEP_THD_INPUT";

/// 默认最高谐波阶次（THD 到 5 阶；2-5 阶足以覆盖软削波的台面）。
pub const DEFAULT_HARMONIC_ORDER: u8 = 5;
/// 默认窗长占「相邻阶间距」的比例。
///
/// 取 0.5：既要装下谐波脉冲，又要和相邻阶隔开半个间距。
/// 调到 0.9 会开始吃到邻阶，调到 0.1 则频率分辨率太差。
pub const DEFAULT_WINDOW_FRACTION: f64 = 0.5;
/// 基频信噪比门限（dB）：低于它该频点不出 THD 数字。
pub const DEFAULT_MIN_FUNDAMENTAL_SNR_DB: f64 = 20.0;
/// 最短窗口（秒）：再短就没有频率分辨能力了。
pub const MIN_WINDOW_SECONDS: f64 = 0.01;
/// 直达声搜索窗（秒；与 `ir_extract::DIRECT_SOUND_SEARCH_S` 同口径）。
pub const DIRECT_SOUND_SEARCH_S: f64 = 0.1;
/// 反卷积尾部默认长度（秒；与 `ir_extract::DEFAULT_TAIL_S` 同口径）。
pub const DEFAULT_TAIL_S: f64 = 0.9;
/// 反卷积正则化（与 `ir_extract::DEFAULT_REG` 同口径）。
pub const DEFAULT_REG: f64 = 1e-5;

/// 默认分析频点：1/3 倍频程 31.5 Hz - 16 kHz（28 点）。
pub const DEFAULT_CENTERS_HZ: [f64; 28] = [
    31.5, 40.0, 50.0, 63.0, 80.0, 100.0, 125.0, 160.0, 200.0, 250.0, 315.0, 400.0, 500.0, 630.0,
    800.0, 1000.0, 1250.0, 1600.0, 2000.0, 2500.0, 3150.0, 4000.0, 5000.0, 6300.0, 8000.0, 10000.0,
    12500.0, 16000.0,
];

/// 失真分析错误（稳定码 + 人读消息；风格同 crate 内其它错误）。
#[derive(Clone, Debug, PartialEq)]
pub struct SweepThdError {
    code: &'static str,
    message: String,
}

impl SweepThdError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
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

impl std::fmt::Display for SweepThdError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for SweepThdError {}

/// 扫频激励形状：把「渲染波形」与「时间轴换算」需要的东西一次说清。
///
/// 与 `SweepTimeline` 解耦的理由：离线回放/回归要用显式参数造激励，
/// 但公式必须与播放侧完全一致，所以 [`SweepShape::from_timeline`] +
/// [`SweepShape::render`] 与 `ir_extract::render_sweep` 由测试逐样本对拍。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SweepShape {
    /// 起始频率（Hz）。
    pub start_hz: f64,
    /// 结束频率（Hz）。
    pub end_hz: f64,
    /// 实际单遍时长（秒；block 对齐后的 `actual.seconds`）。
    pub seconds: f64,
    /// 实际单遍帧数。
    pub frames: usize,
    /// 两端 fade 帧数（各 fade_frames）。
    pub fade_frames: usize,
    /// 数字域峰值（线性，`10^(effective_dbfs/20)`）。
    pub peak_linear: f64,
    /// 采样率（Hz）。
    pub sample_rate_hz: f64,
}

impl SweepShape {
    /// 从 T61 时间轴取形状（与播放侧同一组 actual 值）。
    pub fn from_timeline(timeline: &SweepTimeline) -> Result<Self, SweepThdError> {
        let frames = timeline.actual_stimulus.sweep_frames as usize;
        let shape = SweepShape {
            start_hz: timeline.stimulus.start_hz,
            end_hz: timeline.stimulus.end_hz,
            seconds: timeline.actual_stimulus.seconds,
            frames,
            fade_frames: timeline.actual_stimulus.fade_frames as usize,
            peak_linear: timeline.level.peak_linear,
            sample_rate_hz: timeline.sample_rate as f64,
        };
        shape.validate()?;
        Ok(shape)
    }

    /// 校验：区间、帧数、峰值、采样率。
    pub fn validate(&self) -> Result<(), SweepThdError> {
        if !self.start_hz.is_finite() || self.start_hz <= 0.0 {
            return Err(SweepThdError::new(
                BAD_SHAPE,
                format!("start_hz {} must be finite and > 0", self.start_hz),
            ));
        }
        if !self.end_hz.is_finite() || self.end_hz <= self.start_hz {
            return Err(SweepThdError::new(
                BAD_SHAPE,
                format!(
                    "end_hz {} must be finite and > start_hz {}",
                    self.end_hz, self.start_hz
                ),
            ));
        }
        if !self.seconds.is_finite() || self.seconds <= 0.0 || self.frames == 0 {
            return Err(SweepThdError::new(
                BAD_SHAPE,
                "sweep seconds and frames must be positive",
            ));
        }
        if !self.sample_rate_hz.is_finite() || self.sample_rate_hz <= 0.0 {
            return Err(SweepThdError::new(
                BAD_SHAPE,
                "sample_rate_hz must be finite and > 0",
            ));
        }
        if !self.peak_linear.is_finite() || self.peak_linear <= 0.0 {
            return Err(SweepThdError::new(
                BAD_SHAPE,
                "peak_linear must be finite and > 0",
            ));
        }
        if self.fade_frames * 2 >= self.frames {
            return Err(SweepThdError::new(
                BAD_SHAPE,
                format!(
                    "fade_frames {} covers the whole sweep ({} frames)",
                    self.fade_frames, self.frames
                ),
            ));
        }
        Ok(())
    }

    /// 对数扫频比的自然对数 `ln(f1/f0)`。
    pub fn log_ratio(&self) -> f64 {
        (self.end_hz / self.start_hz).ln()
    }

    /// 第 n 阶谐波在线性 IR 之前出现的秒数 `T*ln(n)/ln(r)`（n=1 时为 0）。
    pub fn harmonic_lead_seconds(&self, order: u8) -> f64 {
        if order <= 1 {
            return 0.0;
        }
        self.seconds * (order as f64).ln() / self.log_ratio()
    }

    /// 按播放侧同一公式渲染激励（与 `ir_extract::render_sweep` 逐样本一致）。
    pub fn render(&self) -> Result<Vec<f64>, SweepThdError> {
        self.validate()?;
        let sample_rate = self.sample_rate_hz;
        let duration = self.seconds;
        let log_ratio = self.log_ratio();
        let mut out = Vec::with_capacity(self.frames);
        for t in 0..self.frames {
            let time = t as f64 / sample_rate;
            let phase = 2.0 * std::f64::consts::PI * self.start_hz * duration / log_ratio
                * ((time / duration * log_ratio).exp() - 1.0);
            let envelope = segment_envelope(t, self.frames, self.fade_frames);
            out.push(self.peak_linear * envelope * phase.sin());
        }
        Ok(out)
    }
}

/// fade 包络（与 `ir_extract::segment_envelope` / `sweep.rs` 同一公式）。
fn segment_envelope(t: usize, frames: usize, fade: usize) -> f64 {
    if fade == 0 || frames == 0 {
        return 1.0;
    }
    if t < fade {
        let denom = fade as f64 - 1.0;
        if denom <= 0.0 {
            return 1.0;
        }
        return 0.5 * (1.0 - (std::f64::consts::PI * t as f64 / denom).cos());
    }
    if t + fade >= frames {
        let local = t.saturating_sub(frames.saturating_sub(fade));
        let denom = fade as f64 - 1.0;
        if denom <= 0.0 {
            return 0.0;
        }
        return 0.5 * (1.0 + (std::f64::consts::PI * local as f64 / denom).cos());
    }
    1.0
}

/// 失真分析配置。
#[derive(Clone, Debug, PartialEq)]
pub struct SweepThdConfig {
    /// 最高谐波阶次（含）；必须 2..=9。
    pub harmonic_order: u8,
    /// 窗长占最小相邻阶间距的比例（0.05..=0.9）。
    pub window_fraction: f64,
    /// 分析频点（Hz，严格升序、两两不同）。
    pub centers_hz: Vec<f64>,
    /// 基频信噪比门限（dB）。
    pub min_fundamental_snr_db: f64,
    /// 反卷积正则化（相对）。
    pub deconv_reg: f64,
    /// 反卷积尾巴长度（秒）。
    pub tail_s: f64,
}

impl Default for SweepThdConfig {
    fn default() -> Self {
        Self {
            harmonic_order: DEFAULT_HARMONIC_ORDER,
            window_fraction: DEFAULT_WINDOW_FRACTION,
            centers_hz: DEFAULT_CENTERS_HZ.to_vec(),
            min_fundamental_snr_db: DEFAULT_MIN_FUNDAMENTAL_SNR_DB,
            deconv_reg: DEFAULT_REG,
            tail_s: DEFAULT_TAIL_S,
        }
    }
}

impl SweepThdConfig {
    /// 校验。
    pub fn validate(&self) -> Result<(), SweepThdError> {
        if !(2..=9).contains(&self.harmonic_order) {
            return Err(SweepThdError::new(
                BAD_CONFIG,
                format!("harmonic_order {} must be in 2..=9", self.harmonic_order),
            ));
        }
        if !self.window_fraction.is_finite() || !(0.05..=0.9).contains(&self.window_fraction) {
            return Err(SweepThdError::new(
                BAD_CONFIG,
                format!(
                    "window_fraction {} must be finite and in 0.05..=0.9",
                    self.window_fraction
                ),
            ));
        }
        if self.centers_hz.is_empty() {
            return Err(SweepThdError::new(BAD_CONFIG, "centers_hz is empty"));
        }
        let mut previous = 0.0f64;
        for (index, center) in self.centers_hz.iter().enumerate() {
            if !center.is_finite() || *center <= 0.0 {
                return Err(SweepThdError::new(
                    BAD_CONFIG,
                    format!("centers_hz[{index}] = {center} must be finite and > 0"),
                ));
            }
            if index > 0 && *center <= previous {
                return Err(SweepThdError::new(
                    BAD_CONFIG,
                    format!("centers_hz must be strictly ascending ({previous} then {center})"),
                ));
            }
            previous = *center;
        }
        if !self.min_fundamental_snr_db.is_finite() {
            return Err(SweepThdError::new(
                BAD_CONFIG,
                "min_fundamental_snr_db must be finite",
            ));
        }
        if !self.deconv_reg.is_finite() || !(0.0..=1.0).contains(&self.deconv_reg) {
            return Err(SweepThdError::new(
                BAD_CONFIG,
                format!("deconv_reg {} must be in 0..=1", self.deconv_reg),
            ));
        }
        if !self.tail_s.is_finite() || !(0.05..=5.0).contains(&self.tail_s) {
            return Err(SweepThdError::new(
                BAD_CONFIG,
                format!("tail_s {} must be in 0.05..=5.0", self.tail_s),
            ));
        }
        Ok(())
    }
}

/// 一个谐波窗（`order = 1` 是线性 IR 窗）。
#[derive(Clone, Debug, PartialEq)]
pub struct HarmonicWindow {
    /// 阶次（1 = 基频）。
    pub order: u8,
    /// 相对线性 IR 早到的秒数（阶 1 为 0）。
    pub lead_seconds: f64,
    /// 窗中心样本（已按 `nfft` 取模）。
    pub center_sample: usize,
    /// 窗起点样本（阶 > 1 时按取模后的实际下标）。
    pub start_sample: usize,
    /// 窗长（样本）。
    pub len: usize,
    /// 窗口起点越过了数组首端（阶 > 1 的常规情形；读取时按取模拼窗）。
    pub wrapped: bool,
}

/// 频点为什么没测出来（稳定枚举，不是字符串）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThdNotRunReason {
    /// 频点在扫频区间之外。
    OutOfSweepRange,
    /// 该频点的所有阶次都超过 Nyquist 或扫频上限。
    AllHarmonicsOutOfRange,
    /// 扫频太短，谐波窗落不进反卷积数组。
    WindowDoesNotFit,
    /// 调用方没要求分析这个频点。
    NotRequested,
}

impl ThdNotRunReason {
    /// 稳定码（报告/UI 据此区分，不要改字符串）。
    pub fn code(self) -> &'static str {
        match self {
            Self::OutOfSweepRange => "out_of_sweep_range",
            Self::AllHarmonicsOutOfRange => "all_harmonics_out_of_range",
            Self::WindowDoesNotFit => "window_does_not_fit",
            Self::NotRequested => "not_requested",
        }
    }
}

/// 逐频点失真状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThdStatus {
    /// 计划阶次全部可用，基频信噪比达标。
    Measured,
    /// 有阶次因 Nyquist / 扫频上限被丢掉：THD 是**下界**（只会低估）。
    Partial {
        /// 被丢掉的阶次。
        dropped_orders: Vec<u8>,
    },
    /// 基频信噪比不足：不给数字。
    BelowNoiseFloor,
    /// 没测（原因）。
    NotRun(ThdNotRunReason),
}

impl ThdStatus {
    /// 稳定码。
    pub fn code(&self) -> &'static str {
        match self {
            Self::Measured => "measured",
            Self::Partial { .. } => "partial_harmonics",
            Self::BelowNoiseFloor => "below_noise_floor",
            Self::NotRun(_) => "not_run",
        }
    }

    /// 是否给出了可信 THD 数字。
    pub fn has_number(&self) -> bool {
        matches!(self, Self::Measured | Self::Partial { .. })
    }
}

/// 一个谐波分量。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HarmonicComponent {
    /// 阶次（>=2）。
    pub order: u8,
    /// 输出频率（Hz；= order × 基频）。
    pub hz: f64,
    /// 该阶输出电平（dB，与基频同一归一化）。
    pub dbfs: f64,
}

/// 一个频点的测量结果。
#[derive(Clone, Debug, PartialEq)]
pub struct ThdPoint {
    /// 基频（Hz）。
    pub hz: f64,
    /// 状态。
    pub status: ThdStatus,
    /// 基频电平（dB，反卷积窗谱幅度，未做绝对 SPL 标定）。
    pub fundamental_dbfs: f64,
    /// 基频信噪比（dB）。
    pub fundamental_snr_db: f64,
    /// 频响（dB，相对本次扫频最大值 = 0 dB）。
    pub response_db: f64,
    /// 各阶谐波（只含未被丢掉的阶）。
    pub harmonics: Vec<HarmonicComponent>,
    /// THD（幅度比，1.0 = 100%）；没有可信数字时为 `None`。
    pub thd_ratio: Option<f64>,
}

impl ThdPoint {
    /// THD 百分比；没有可信数字时 `None`（**不是 0**）。
    pub fn thd_percent(&self) -> Option<f64> {
        self.thd_ratio.map(|ratio| ratio * 100.0)
    }

    /// THD dB（相对基频）。
    pub fn thd_db(&self) -> Option<f64> {
        self.thd_ratio.map(|ratio| {
            if ratio > 0.0 {
                20.0 * ratio.log10()
            } else {
                f64::NEG_INFINITY
            }
        })
    }

    /// 是否给得出 THD 数字。
    pub fn has_thd(&self) -> bool {
        self.thd_ratio.is_some() && self.status.has_number()
    }
}

/// 一次扫频的失真分析结果（连同窗口与时间轴证据，便于复算/审计）。
#[derive(Clone, Debug, PartialEq)]
pub struct SweepThdAnalysis {
    /// 激励形状（本次分析用的实际值）。
    pub shape: SweepShape,
    /// 本次使用的最高阶次。
    pub harmonic_order: u8,
    /// 反卷积变换长度。
    pub nfft: usize,
    /// 线性 IR 峰值样本。
    pub peak_sample: usize,
    /// 每个谐波窗的落点。
    pub windows: Vec<HarmonicWindow>,
    /// 逐频点结果（与配置的 `centers_hz` 同序）。
    pub points: Vec<ThdPoint>,
    /// 信号外区域的噪声 RMS（dB）。判 `BelowNoiseFloor` 用的就是它。
    pub noise_floor_dbfs: f64,
    /// 录音内容的 SHA-256（十六进制）：失真结论必须能追到那一段录音。
    pub recording_sha256: String,
}

impl SweepThdAnalysis {
    /// 某个频点的结果。
    pub fn point(&self, hz: f64) -> Option<&ThdPoint> {
        self.points
            .iter()
            .find(|point| (point.hz - hz).abs() <= f64::EPSILON.max(hz * 1e-9))
    }

    /// 有可信 THD 数字的频点数。
    pub fn measured_count(&self) -> usize {
        self.points.iter().filter(|point| point.has_thd()).count()
    }
}

fn argmax_abs(values: &[f64]) -> usize {
    let mut best = 0usize;
    let mut best_val = f64::NEG_INFINITY;
    for (index, value) in values.iter().enumerate() {
        let magnitude = value.abs();
        if magnitude > best_val {
            best_val = magnitude;
            best = index;
        }
    }
    best
}

/// 逐样本取模读取（窗口跨数组尾/首时用来拼窗）。
fn wrapped_slice(ir: &[f64], start: usize, len: usize) -> Vec<f64> {
    let n = ir.len();
    let mut out = Vec::with_capacity(len);
    for index in 0..len {
        out.push(ir[(start + index) % n]);
    }
    out
}

/// 对称 Hann 窗（长度 <= 1 时取 1.0）。
fn hann(len: usize) -> Vec<f64> {
    if len <= 1 {
        return vec![1.0; len.max(1)];
    }
    let denom = (len - 1) as f64;
    (0..len)
        .map(|index| 0.5 - 0.5 * (2.0 * std::f64::consts::PI * index as f64 / denom).cos())
        .collect()
}

/// 窗内信号在 `bin` 处的单边幅度谱值。
///
/// 取相邻三格的最大值：短窗主瓣会跨两格，只读最近一格会低估 1-2 dB。
fn bin_magnitude(spectrum: &[C64], bin: usize) -> f64 {
    let clamped = bin.min(spectrum.len() - 1);
    let mut best = spectrum[clamped].abs();
    if clamped > 0 {
        best = best.max(spectrum[clamped - 1].abs());
    }
    if clamped + 1 < spectrum.len() {
        best = best.max(spectrum[clamped + 1].abs());
    }
    best
}

/// 只用于哈希的确定性字节序（f32 LE；不落盘）。
fn recording_f32_le_bytes(samples: &[f64]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples.len() * 4);
    for sample in samples {
        bytes.extend_from_slice(&(*sample as f32).to_le_bytes());
    }
    bytes
}

/// 核心：用显式激励波形做一次分析。
///
/// `stimulus` 必须与录音里实际播放的那段一致（同一个 [`SweepShape::render`] 的结果，
/// 或 `ir_extract::render_sweep` 的结果 —— 二者逐样本相同，由测试保证）。
pub fn analyze_with_stimulus(
    recording: &[f64],
    shape: &SweepShape,
    stimulus: &[f64],
    config: &SweepThdConfig,
) -> Result<SweepThdAnalysis, SweepThdError> {
    config.validate()?;
    shape.validate()?;
    if recording.is_empty() {
        return Err(SweepThdError::new(BAD_INPUT, "recording is empty"));
    }
    if stimulus.len() != shape.frames {
        return Err(SweepThdError::new(
            BAD_INPUT,
            format!(
                "stimulus length {} does not match shape.frames {}",
                stimulus.len(),
                shape.frames
            ),
        ));
    }
    if recording.len() < shape.frames {
        return Err(SweepThdError::new(
            BAD_INPUT,
            format!(
                "recording has {} frames, shorter than one sweep ({} frames)",
                recording.len(),
                shape.frames
            ),
        ));
    }

    let sample_rate = shape.sample_rate_hz;
    let tail_frames = (config.tail_s * sample_rate).round() as usize;
    let seg_len = (shape.frames + tail_frames).min(recording.len());
    let seg: &[f64] = &recording[..seg_len];
    let nfft = next_pow2_at_least(seg_len + stimulus.len());
    let spectrum = crate::deconvolve::deconvolve_spectrum(seg, stimulus, nfft, config.deconv_reg);
    let ir = irfft(&spectrum, nfft);

    let search = ((DIRECT_SOUND_SEARCH_S * sample_rate) as usize)
        .min(nfft / 2)
        .max(1);
    let peak_sample = argmax_abs(&ir[..search]);

    // 窗长 = window_fraction × 最小相邻阶间距（相邻阶 = 1,2,3..harmonic_order）。
    let mut min_separation = f64::INFINITY;
    for order in 2..=config.harmonic_order {
        let lead = shape.harmonic_lead_seconds(order);
        let previous = shape.harmonic_lead_seconds(order - 1);
        min_separation = min_separation.min(lead - previous);
    }
    if !min_separation.is_finite() || min_separation <= 0.0 {
        return Err(SweepThdError::new(
            BAD_CONFIG,
            "sweep is too short for harmonic separation",
        ));
    }
    let window_seconds = (config.window_fraction * min_separation).max(MIN_WINDOW_SECONDS);
    let window_len = (window_seconds * sample_rate).round().max(16.0) as usize;
    if window_len >= nfft / 4 {
        return Err(SweepThdError::new(
            BAD_INPUT,
            format!("analysis window {window_len} samples does not fit nfft {nfft}"),
        ));
    }
    let half = window_len / 2;
    let taper = hann(window_len);
    let window_energy: f64 = taper.iter().map(|weight| weight * weight).sum();

    let mut windows = Vec::with_capacity(config.harmonic_order as usize);
    let mut windowed_spectra: Vec<Vec<C64>> = Vec::with_capacity(config.harmonic_order as usize);

    for order in 1..=config.harmonic_order {
        let lead_seconds = shape.harmonic_lead_seconds(order);
        let lead_samples = (lead_seconds * sample_rate).round() as usize;
        // 所有窗都以「脉冲位置」为中心；脉冲落在数组首端附近时窗口绕到数组尾部。
        // 绕过去的这一段是负时间轴，那里只有更早的谐波（距离 >= t_2 - 半窗），
        // 半窗 < 0.45*t_2 保证不会吃进去 —— 这是窗长上限的另一种说法。
        let lead_offset = if order == 1 { 0 } else { lead_samples % nfft };
        let center_sample = (peak_sample + nfft - lead_offset) % nfft;
        let start_sample = (center_sample + nfft - half) % nfft;
        let wrapped = center_sample < half;
        let len = window_len;
        if len < 16 {
            return Err(SweepThdError::new(
                BAD_INPUT,
                format!("harmonic window {order} has only {len} samples"),
            ));
        }
        let segment = wrapped_slice(&ir, start_sample, len);
        let mut tapered = vec![0.0f64; len];
        for (index, sample) in segment.iter().enumerate() {
            tapered[index] = sample * taper[index];
        }
        windowed_spectra.push(rfft(&tapered, nfft));
        windows.push(HarmonicWindow {
            order,
            lead_seconds,
            center_sample,
            start_sample,
            len,
            wrapped,
        });
    }

    // 噪声地板：取「比最高阶谐波还要早」的那一段（那里没有信号）。
    let max_lead_samples =
        (shape.harmonic_lead_seconds(config.harmonic_order) * sample_rate).round() as usize;
    let noise_region_len = max_lead_samples.saturating_sub(half) / 2;
    let noise_region_start = nfft - max_lead_samples.min(nfft / 2) + half;
    let noise_floor_dbfs =
        if noise_region_len >= 64 && noise_region_start + noise_region_len <= nfft {
            let region = &ir[noise_region_start..noise_region_start + noise_region_len];
            let rms = (region.iter().map(|value| value * value).sum::<f64>() / region.len() as f64)
                .sqrt();
            20.0 * rms.log10()
        } else {
            f64::NEG_INFINITY
        };

    let nyquist = sample_rate / 2.0;
    let bin_hz = sample_rate / nfft as f64;
    let mut points = Vec::with_capacity(config.centers_hz.len());
    let mut fundamental_db: Vec<f64> = Vec::with_capacity(config.centers_hz.len());

    for center in &config.centers_hz {
        let hz = *center;
        let bin = (hz / bin_hz).round() as usize;
        let magnitude = if bin < windowed_spectra[0].len() {
            bin_magnitude(&windowed_spectra[0], bin)
        } else {
            0.0
        };
        let dbfs = if magnitude > 0.0 {
            20.0 * magnitude.log10()
        } else {
            f64::NEG_INFINITY
        };
        fundamental_db.push(dbfs);
        let snr_db = dbfs - noise_floor_dbfs;

        if hz < shape.start_hz || hz > shape.end_hz {
            points.push(ThdPoint {
                hz,
                status: ThdStatus::NotRun(ThdNotRunReason::OutOfSweepRange),
                fundamental_dbfs: dbfs,
                fundamental_snr_db: snr_db,
                response_db: 0.0,
                harmonics: Vec::new(),
                thd_ratio: None,
            });
            continue;
        }

        let mut harmonics = Vec::new();
        let mut dropped = Vec::new();
        let mut sum_sq = 0.0f64;
        for order in 2..=config.harmonic_order {
            let harmonic_hz = order as f64 * hz;
            if harmonic_hz > shape.end_hz || harmonic_hz >= nyquist {
                dropped.push(order);
                continue;
            }
            let harmonic_bin = (harmonic_hz / bin_hz).round() as usize;
            let index = (order - 1) as usize;
            let amp = if harmonic_bin < windowed_spectra[index].len() {
                bin_magnitude(&windowed_spectra[index], harmonic_bin)
            } else {
                0.0
            };
            let harmonic_dbfs = if amp > 0.0 {
                20.0 * amp.log10()
            } else {
                f64::NEG_INFINITY
            };
            sum_sq += amp * amp;
            harmonics.push(HarmonicComponent {
                order,
                hz: harmonic_hz,
                dbfs: harmonic_dbfs,
            });
        }

        // 噪声地板驱动的「THD 下界」：白噪声经窗后的 bin 幅度 RMS 约为
        // sigma*sqrt(sum(w^2))，各阶独立叠加，所以噪声能伪造的最小 THD 是可算的。
        // 实测 THD 低于它的 2 倍（+6 dB）时，这个数字分不清是失真还是本底 —— 不给。
        let noise_amplitude = 10f64.powf(noise_floor_dbfs / 20.0);
        let noise_bin = noise_amplitude * window_energy.sqrt();
        let orders_used = harmonics.len() as f64;
        let noise_floor_ratio = if magnitude > 0.0 {
            (orders_used * noise_bin * noise_bin).sqrt() / magnitude
        } else {
            f64::INFINITY
        };
        let total_ratio = if magnitude > 0.0 {
            sum_sq.sqrt() / magnitude
        } else {
            f64::INFINITY
        };
        let status = if harmonics.is_empty() {
            ThdStatus::NotRun(ThdNotRunReason::AllHarmonicsOutOfRange)
        } else if snr_db < config.min_fundamental_snr_db
            || !(magnitude > 0.0)
            || !(total_ratio > 2.0 * noise_floor_ratio)
        {
            ThdStatus::BelowNoiseFloor
        } else if dropped.is_empty() {
            ThdStatus::Measured
        } else {
            ThdStatus::Partial {
                dropped_orders: dropped,
            }
        };
        let thd_ratio = if status.has_number() {
            Some(total_ratio)
        } else {
            None
        };
        points.push(ThdPoint {
            hz,
            status,
            fundamental_dbfs: dbfs,
            fundamental_snr_db: snr_db,
            response_db: 0.0,
            harmonics,
            thd_ratio,
        });
    }

    // 频响归一化到本次最强点（0 dB = 本次扫频最优点）。
    let max_db = fundamental_db
        .iter()
        .cloned()
        .fold(f64::NEG_INFINITY, f64::max);
    for (point, dbfs) in points.iter_mut().zip(fundamental_db.iter()) {
        point.response_db = if dbfs.is_finite() && max_db.is_finite() {
            dbfs - max_db
        } else {
            f64::NEG_INFINITY
        };
    }

    Ok(SweepThdAnalysis {
        shape: *shape,
        harmonic_order: config.harmonic_order,
        nfft,
        peak_sample,
        windows,
        points,
        noise_floor_dbfs,
        recording_sha256: crate::job::sha256_hex(&recording_f32_le_bytes(recording)),
    })
}

/// 用形状自己渲染激励后分析（离线/回归路径）。
pub fn analyze(
    recording: &[f64],
    shape: &SweepShape,
    config: &SweepThdConfig,
) -> Result<SweepThdAnalysis, SweepThdError> {
    let stimulus = shape.render()?;
    analyze_with_stimulus(recording, shape, &stimulus, config)
}

/// 直接从 T61 时间轴分析一次录音（激励用播放侧同一份渲染）。
pub fn analyze_timeline(
    recording: &[f64],
    timeline: &SweepTimeline,
    config: &SweepThdConfig,
) -> Result<SweepThdAnalysis, SweepThdError> {
    let shape = SweepShape::from_timeline(timeline)?;
    let stimulus = render_timeline_stimulus(timeline)
        .map_err(|message| SweepThdError::new(BAD_INPUT, message))?;
    analyze_with_stimulus(recording, &shape, &stimulus, config)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(seconds: f64) -> SweepShape {
        SweepShape {
            start_hz: 20.0,
            end_hz: 20_000.0,
            seconds,
            frames: (seconds * 48_000.0) as usize,
            fade_frames: 480,
            peak_linear: 0.5,
            sample_rate_hz: 48_000.0,
        }
    }

    #[test]
    fn harmonic_leads_match_farina_formula() {
        let shape = shape(5.0);
        let expected_two = 5.0 * 2.0f64.ln() / (20_000.0f64 / 20.0).ln();
        assert!((shape.harmonic_lead_seconds(2) - expected_two).abs() < 1e-12);
        assert_eq!(shape.harmonic_lead_seconds(1), 0.0);
        assert!(shape.harmonic_lead_seconds(3) > shape.harmonic_lead_seconds(2));
    }

    #[test]
    fn render_matches_ir_extract_formula_for_same_parameters() {
        // 与 ir_extract::render_sweep 逐样本对拍：公式只能有一份。
        use crate::sweep::{SweepConfig, SweepOutput, SweepPlayer, SweepSessionKind};
        let mut config =
            SweepConfig::acoustic("thd-render-parity", vec![SweepOutput::new(0, "FL", 0)]);
        config.stimulus.seconds = 0.2;
        config.stimulus.repeats = 1;
        config.playback_channels = 1;
        config.session_kind = SweepSessionKind::Acoustic;
        let player = SweepPlayer::new(config).expect("timeline");
        let timeline = player.timeline().clone();
        let reference = render_timeline_stimulus(&timeline).expect("reference render");
        let shape = SweepShape::from_timeline(&timeline).expect("shape");
        let mine = shape.render().expect("render");
        assert_eq!(mine.len(), reference.len());
        for (index, (left, right)) in mine.iter().zip(reference.iter()).enumerate() {
            assert!(
                (left - right).abs() < 1e-12,
                "sample {index}: {left} vs {right}"
            );
        }
    }

    #[test]
    fn config_validation_rejects_bad_input() {
        let mut config = SweepThdConfig::default();
        config.harmonic_order = 1;
        assert_eq!(config.validate().unwrap_err().code(), BAD_CONFIG);
        let mut config = SweepThdConfig::default();
        config.centers_hz = vec![100.0, 100.0];
        assert_eq!(config.validate().unwrap_err().code(), BAD_CONFIG);
        let mut config = SweepThdConfig::default();
        config.window_fraction = 0.99;
        assert_eq!(config.validate().unwrap_err().code(), BAD_CONFIG);
    }

    #[test]
    fn empty_recording_is_rejected() {
        let shape = shape(0.2);
        let stimulus = shape.render().expect("render");
        let config = SweepThdConfig::default();
        let err = analyze_with_stimulus(&[], &shape, &stimulus, &config).unwrap_err();
        assert_eq!(err.code(), BAD_INPUT);
    }
}
