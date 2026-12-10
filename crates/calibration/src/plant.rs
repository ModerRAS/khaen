//! plant（房间传递函数 H）构建：从一次多通道 raw 录音反解 H[麦, 喇叭, 频点]。
//!
//! 口径来自 tmp/_lead/bench/build_plant3.py（2026-12-09 实跑 PL3/PL4/PL5/PL6）。
//! 与旧 mk_seqH.py 的三条差别，就是本模块存在的理由：
//!
//! 1. **扫频起点用互相关自动定位**，不假设 aplay 准时。旧流程用固定 k0，
//!    aplay 晚启动 0.3–1 s 就会把扫频头部切掉（旧 plant 第 7 段异常的可能来源）。
//! 2. **切段窗口 = 扫频 + 尾音窗（默认 1.5 s）**，不再正好等于扫频长度：
//!    房间衰减尾音若被丢掉，会绕回开头变成假的后段能量。
//! 3. **构建后自检**：每段 IR 的峰位与 0–50 Hz 能量占比。旧 plant 第 7 只
//!    「14.8% 低频频能量」就是靠这条判出来的异常；PL3 的实测是 97.4%，判 FAIL。
//!
//! 为什么 H 用「反卷积谱 + 线性插值到粗频点」而不是先逆变换再变换：
//! Python 侧就是 $$\mathrm{Hs} = Z\,\overline{X}/(|X|^2+reg)$$ 之后直接在谱上插值，
//! 少一次变换、少一次窗函数引入的误差，且与 10923 点的既有网格逐点对得上。

use crate::deconvolve::deconvolve_spectrum;
use crate::measure::{argmax_abs, interp_linear, SAMPLE_RATE_HZ};
use crate::microfft::{irfft, next_pow2_at_least, rfft, C64};

/// 尾音窗长度（s；与 build_plant3.py 的 TAILWIN 同值）。
pub const PLANT_TAILWIN_SECONDS: f64 = 1.5;

/// 相邻两次扫频起点之间的最小间隔（s；互相关抑制半径）。
///
/// 2.5 s ≈ 一个 3 s 扫频 + 前后静音，比它近的两个峰必定是同一次扫频的旁瓣。
pub const PLANT_ONSET_MIN_GAP_SECONDS: f64 = 2.5;

/// 每段反卷积的变换长度（2^19；与 Python 的 nfft 同值）。
pub const PLANT_NFFT: usize = 1 << 19;

/// 每段反卷积的正则化（相对 max|X|^2；Python 侧 reg = 1e-3 * max|X|^2）。
pub const PLANT_REG: f64 = 1e-3;

/// 7 个**播放通道**接在 MOTU 的哪些物理通道上（ch6 空着，与 khaen_lab.io 同表）。
///
/// **注意：这不是 7 只低音炮。** 7 个通道 = 5.1.2 的 6 只卫星箱（ch0–ch5）
/// + **1 只低音炮（ch7）**。依据 `docs/algorithms/calibration/measurement-protocol-2026-12-09.md`
/// 的逐声道声压级表，该表明确标注 `ch7（低音炮）`。
///
/// 这条区别会改变结论：卫星箱在 20–200 Hz 远低于其通带，其低频响应相对低音炮
/// 天然带约 180° 相移——**在那个频段比较它们的极性没有意义**，不能据此判断接线错误。
pub const PLANT_SPEAKER_CHANNELS: [usize; 7] = [0, 1, 2, 3, 4, 5, 7];

/// 频率轴上限（Hz）。既有网格 H3.npz 是 0..999.9 Hz 共 10923 点。
pub const PLANT_FMAX_HZ: f64 = 1000.0;

/// 自检：0–50 Hz 能量占比超过这个百分比就判该喇叭异常（与 build_plant3.py 同阈值）。
pub const PLANT_SELF_CHECK_MAX_LOW_PCT: f64 = 5.0;

/// 设计频段（50–200 Hz）的信噪比下限（dB）。
///
/// **2026-12-09 新增**：旧判据（0–50 Hz 能量占比 >5%）是错的，而且错得比最初判断更彻底。
///
/// 根因（用户 2026-12-09 指出）：**除了低音炮，其它音箱在 0–50 Hz 几乎不发声**，
/// 这一频段对它们来说只有本底噪声。所以：
/// - 旧判据实际语义是「这只喇叭不像低音炮就判异常」，正好反了；
///   真正会被抓出来的只有低音炮，而它本来该在 0–50 Hz 有能量。
/// - 实测 0–50 Hz 信噪比 PL3 10.0 / PL4 6.6 / PL6 6.4 / PL5 0.5 dB，
///   而设计频段 50–200 Hz 有 22–47 dB —— 差距来自「该频段有没有信号」，不是电平。
/// - 同批录音电平越低旧占比越高（0.17% @−0.9 dBFS → 54.7% @−36 dBFS），
///   因为信号更弱而噪声不变，占比自然上升。
///
/// 正确的判据是**设计频段（50–200 Hz）的信噪比**：所有喇叭在这个带里都有输出，
/// 低于阈值说明这份采集在该带被噪声污染，plant 不可用于设计。
///
/// 改判设计频段的信噪比：低于此值说明该频段被噪声污染，plant 不可用于设计。
pub const PLANT_SELF_CHECK_MIN_SNR_DB: f64 = 20.0;

/// 设计频段（Hz）。当前所有低频设计的判据都落在这个带里。
pub const PLANT_DESIGN_BAND_HZ: (f64, f64) = (50.0, 200.0);

/// 互相关的默认最小变换长度（2^21；与 Python 的 `1<<21` 同值）。
pub const PLANT_ONSET_NFFT: usize = 1 << 21;

/// 播放栅格模式下的默认前置余量（帧）。
///
/// 含义：切窗起点取 `onsets[0] + k*period - pre_roll_frames`。为什么必须往回退一段：
///
/// 1. **0 号喇叭不一定最早到**。`common = onsets[0]` 只是"检测到的第一段"，它自己
///    含 0 号喇叭的传播延迟；若别的喇叭更早到（离麦更近），它的直达声会落在
///    窗口起点**之前**而被切掉，那段 H 的幅度和相位都会坏。
/// 2. **互相关定位本身有偏差**。2026-12-09 实测（PL4/PL6，48 kHz）：
///    检测起点相对理想 5 s 栅格的累计偏差到 −765 样本；跨喇叭真实传播时延
///    展布 17 ms ≈ 816 样本。两者相加约 1.6 k，2048 留了约 30% 余量。
///
/// 这个余量是**公共常数**：所有喇叭同样后移，在"相对"设计里完全抵消
/// （`sum_l H_l` 只差一个共同的线性相位 `e^{-j2πf·pre_roll/sr}`），
/// 因此不会引入偏差——它只影响"窗里放得下多少尾音"。
pub const PLANT_PRE_ROLL_FRAMES: usize = 2048;

/// plant 构建配置。
#[derive(Clone, Debug, PartialEq)]
pub struct PlantConfig {
    /// 采样率（Hz）。
    pub sample_rate_hz: f64,
    /// 每段反卷积变换长度。
    pub nfft: usize,
    /// 尾音窗（s）。
    pub tailwin_seconds: f64,
    /// 正则化（相对 max|X|^2）。
    pub reg: f64,
    /// 频率轴上限（Hz）。
    pub fmax_hz: f64,
    /// 互相关抑制半径（s）。
    pub min_gap_seconds: f64,
    /// 互相关最小变换长度（2 的幂）。
    ///
    /// 单独开一个口子是为了让单元测试能用小长度跑（2^21 在 debug 构建下要几秒）；
    /// 生产默认值必须保持 2^21，否则与历史 H 对不上。
    pub onset_nfft: usize,
    /// 每只喇叭对应的播放通道（写进产物，供渲染侧对应）。
    pub speaker_channels: Vec<usize>,
    /// 播放栅格周期（s）。默认 `None`。
    ///
    /// # `None`（旧行为，**有缺陷**）
    ///
    /// **NOTE(legacy-defect)**：逐喇叭用互相关检测到的起点切窗，等价于把每只喇叭的
    /// 相位零点都重置到它**自己**的检测起点。于是喇叭之间真实的传播时延被抹掉，
    /// 窗里只剩下「检测误差」这一点残差。后果：
    ///
    /// - 幅度 `|H|` 不受影响（每段都是「扫频 ⊛ 房间 IR」，与窗口起点无关）；
    /// - `sum_l H_l` 不再等于「7 只同时播放」时的传递函数，**MIMO 的相位预测无效**。
    ///
    /// 2026-12-09 实测（mic0/UMIK，50–200 Hz，PL4/PL6）：`sum_l H_l` 与真实同时播放
    /// 相差 **9.3 dB / 15.0 dB**，形状相关 **0.403 / 0.259**。
    /// 真机上 MIMO/sysIR 设计在仿真里 J 很小、上机却失效，这就是根因之一。
    ///
    /// # `Some(period)`（栅格模式）
    ///
    /// 所有喇叭共用同一个时间零点（`onsets[0]`），按录好的播放栅格切窗：
    /// `start_k = onsets[0] + round(k*period*sr) - pre_roll_frames`。
    /// 于是窗内每只喇叭的 IR 起点 = 它的真实传播延迟 + 同一个常数
    /// （`pre_roll_frames` 减去播放起点相对 `onsets[0]` 的偏差）；公共常数在相对设计里
    /// 抵消，`sum_l H_l` 恢复成真实同时播放的响应（只差一个公共线性相位）。
    ///
    /// 前提：录音确实是按这个周期播放的。`tmp/_lead/bench/mk_plant3.py` 写出的
    /// `play_plant3.wav` 段长 = 144000 扫频 + 96000 间隔 = 240000 样本 = **5.000 s**，
    /// 所以 7 段 plant 采集就是 `period = 5.0`；换成别的播放器/间隔就必须改这个值。
    pub play_period_seconds: Option<f64>,
    /// 栅格模式下的前置余量（帧）。`play_period_seconds` 为 `None` 时忽略。
    ///
    /// 必须覆盖「跨喇叭传播时延展布 + 互相关定位偏差」，见 [`PLANT_PRE_ROLL_FRAMES`]。
    /// 默认 2048 样本 = 42.7 ms @48 kHz。
    pub pre_roll_frames: usize,
}

impl Default for PlantConfig {
    fn default() -> Self {
        PlantConfig {
            sample_rate_hz: SAMPLE_RATE_HZ,
            nfft: PLANT_NFFT,
            tailwin_seconds: PLANT_TAILWIN_SECONDS,
            reg: PLANT_REG,
            fmax_hz: PLANT_FMAX_HZ,
            min_gap_seconds: PLANT_ONSET_MIN_GAP_SECONDS,
            onset_nfft: PLANT_ONSET_NFFT,
            speaker_channels: PLANT_SPEAKER_CHANNELS.to_vec(),
            // 默认保持旧行为：不能悄悄改掉既有 plant 产物的语义。
            // 需要正确时基的调用方必须显式给 Some(period)，并把这两个值写进产物 provenance。
            play_period_seconds: None,
            pre_roll_frames: PLANT_PRE_ROLL_FRAMES,
        }
    }
}

impl PlantConfig {
    /// 校验。
    pub fn validate(&self) -> Result<(), String> {
        if !(self.sample_rate_hz.is_finite() && self.sample_rate_hz > 0.0) {
            return Err("plant: sample rate must be > 0".to_string());
        }
        if !self.nfft.is_power_of_two() {
            return Err(format!("plant: nfft {} must be a power of two", self.nfft));
        }
        if !(self.tailwin_seconds.is_finite() && self.tailwin_seconds > 0.0) {
            return Err("plant: tailwin_seconds must be > 0".to_string());
        }
        if !(self.fmax_hz.is_finite() && self.fmax_hz > 0.0) {
            return Err("plant: fmax_hz must be > 0".to_string());
        }
        if !(self.min_gap_seconds.is_finite() && self.min_gap_seconds > 0.0) {
            return Err("plant: min_gap_seconds must be > 0".to_string());
        }
        if !self.onset_nfft.is_power_of_two() {
            return Err(format!(
                "plant: onset_nfft {} must be a power of two",
                self.onset_nfft
            ));
        }
        if self.speaker_channels.is_empty() {
            return Err("plant: speaker_channels must not be empty".to_string());
        }
        if let Some(period) = self.play_period_seconds {
            if !(period.is_finite() && period > 0.0) {
                return Err(format!(
                    "plant: play_period_seconds {period} must be a finite value > 0"
                ));
            }
            if self.play_period_frames().unwrap_or(0) == 0 {
                return Err(format!(
                    "plant: play_period_seconds {period} rounds to 0 frames at {} Hz",
                    self.sample_rate_hz
                ));
            }
        }
        Ok(())
    }

    /// 每段切窗长度（帧）。
    pub fn window_frames(&self, sweep_frames: usize) -> usize {
        sweep_frames + (self.tailwin_seconds * self.sample_rate_hz).round() as usize
    }

    /// 播放栅格的周期（帧）。`None` 表示不用栅格（旧行为）。
    pub fn play_period_frames(&self) -> Option<usize> {
        self.play_period_seconds
            .map(|period| (period * self.sample_rate_hz).round() as usize)
    }

    /// 每只喇叭的切窗起点（帧）。
    ///
    /// - `play_period_seconds = None`：直接用互相关检测到的起点（旧行为，
    ///   见字段文档里的 NOTE(legacy-defect)）。检测到的起点不足 `n_speakers` 个时
    ///   只返回检测到的那些——缺的段在 [`build_plant`] 里留 0，不补也不 panic。
    /// - `play_period_seconds = Some(period)`：`common = onsets[0]`，
    ///   `start_k = common + k*period_frames - pre_roll_frames`，
    ///   残差恒为 0（不再由检测定位，检测只用来定公共零点）。
    ///
    /// 栅格模式下「装不下」必须**报错**，不能静默截断：静默截断会让某只喇叭的窗里
    /// 少一段扫频，反卷积出来的 |H| 系统性偏低，而产物里没有任何提示——
    /// 2026-12-09 那次失效之所以难查，正是因为有缺陷的中间产物看起来完全正常。
    pub fn window_starts(
        &self,
        onsets: &[usize],
        n_speakers: usize,
        n_samples: usize,
        sweep_frames: usize,
    ) -> Result<Vec<usize>, String> {
        let Some(period_frames) = self.play_period_frames() else {
            return Ok(onsets.iter().copied().take(n_speakers).collect());
        };
        let Some(common) = onsets.first().copied() else {
            return Err(
                "plant: play grid mode needs at least one detected onset to anchor the grid"
                    .to_string(),
            );
        };
        let pre_roll = self.pre_roll_frames;
        if common < pre_roll {
            return Err(format!(
                "plant: first onset {common} is smaller than pre_roll_frames {pre_roll}; refusing to truncate the pre-roll"
            ));
        }
        let mut starts = Vec::with_capacity(n_speakers);
        for speaker in 0..n_speakers {
            let start = common + speaker * period_frames - pre_roll;
            let end = start + sweep_frames;
            if end > n_samples {
                return Err(format!(
                    "plant: speaker {speaker} window {start}..{end} runs past {n_samples} samples (play period {period_frames} frames, pre_roll {pre_roll}); refusing to truncate the sweep"
                ));
            }
            starts.push(start);
        }
        Ok(starts)
    }
}

/// 一路麦克风的输入（每路都要和同一个扫频对齐）。
#[derive(Clone, Debug, PartialEq)]
pub struct PlantMicInput {
    /// 名称（"umik" / "motu"；写进产物便于追责）。
    pub label: String,
    /// 该路取自 raw 的哪个物理通道。
    pub channel: usize,
    /// 样本（已归一化到 [-1, 1)）。
    pub samples: Vec<f64>,
    /// 扫频开始之前的静音段（可选；用于算设计频段信噪比）。
    ///
    /// 2026-12-09 加：plant 自检原来只看 0–50 Hz 占比，而那一段基本是噪声，
    /// 于是"电平越低越像坏喇叭"。有了静音段才能直接算设计频段的信噪比。
    pub quiet: Option<Vec<f64>>,
}

/// 频率轴（Hz）：取 DFT 网格上 0..=fmax 的频点。
///
/// 为什么是 floor(fmax/df)+1 而不是四舍五入：既有网格 H3.npz 是
/// 1000/0.091552734375 = 10922.66 → 取前 10923 个 bin，正好到 999.91 Hz。
/// 换成四舍五入会多/少一个点，后续 3×7×N 的数组直接对不上。
pub fn frequency_axis(sample_rate_hz: f64, nfft: usize, fmax_hz: f64) -> Result<Vec<f64>, String> {
    if !(sample_rate_hz.is_finite() && sample_rate_hz > 0.0) {
        return Err("frequency_axis: sample rate must be > 0".to_string());
    }
    if !nfft.is_power_of_two() || nfft < 2 {
        return Err(format!(
            "frequency_axis: nfft {nfft} must be a power of two >= 2"
        ));
    }
    if !(fmax_hz.is_finite() && fmax_hz > 0.0) {
        return Err("frequency_axis: fmax must be > 0".to_string());
    }
    let df = sample_rate_hz / nfft as f64;
    let bins = (fmax_hz / df).floor() as usize + 1;
    let bins = bins.min(nfft / 2 + 1);
    Ok((0..bins).map(|bin| bin as f64 * df).collect())
}

/// 互相关找扫频起点：返回按时间升序的起点样本下标与整条互相关包络。
///
/// 抑制半径 min_gap 同时向前后清零（Python: `tmp[lo:k+min_gap] = 0`，lo = max(0, k-min_gap)），
/// 因此一次扫频只会贡献一个峰。
pub fn find_onsets(
    samples: &[f64],
    sweep: &[f64],
    count: usize,
    min_gap: usize,
    onset_nfft: usize,
) -> Result<(Vec<usize>, Vec<f64>), String> {
    if samples.is_empty() || sweep.is_empty() {
        return Err("find_onsets: empty samples or sweep".to_string());
    }
    let nfft = onset_nfft.max(next_pow2_at_least(samples.len()));
    if samples.len() > nfft || sweep.len() > nfft {
        return Err(format!(
            "find_onsets: nfft {nfft} is smaller than samples {} / sweep {}",
            samples.len(),
            sweep.len()
        ));
    }
    let x = rfft(sweep, nfft);
    let y = rfft(samples, nfft);
    // Y * conj(X)：互相关（Python: np.fft.irfft(Y * np.conj(X), nf)）。
    let cross: Vec<C64> = y
        .iter()
        .zip(x.iter())
        .map(|(y_k, x_k)| {
            let conj = x_k.conj();
            C64::new(
                y_k.re * conj.re - y_k.im * conj.im,
                y_k.re * conj.im + y_k.im * conj.re,
            )
        })
        .collect();
    let corr = irfft(&cross, nfft);
    let mut envelope = Vec::with_capacity(nfft);
    for value in &corr {
        envelope.push(value.abs());
    }
    let mut masked = envelope.clone();
    let mut onsets = Vec::with_capacity(count);
    for _ in 0..count {
        let peak = match argmax_abs(&masked) {
            Some(index) => index,
            None => break,
        };
        onsets.push(peak);
        let low = peak.saturating_sub(min_gap);
        let high = (peak + min_gap).min(masked.len());
        for value in &mut masked[low..high] {
            *value = 0.0;
        }
    }
    onsets.sort_unstable();
    Ok((onsets, envelope))
}

/// 每只喇叭的自检结果。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpeakerCheck {
    /// 喇叭序号（0..7）。
    pub speaker: usize,
    /// IR 峰值下标（在自检用的逆变换里）。
    pub ir_peak: usize,
    /// 0–50 Hz 能量占比（%）。**仅作诊断记录**：扫频在该频段几乎没能量，
    /// 这个数字基本反映电平高低而不是喇叭好坏（见 PLANT_SELF_CHECK_MIN_SNR_DB 的说明）。
    pub low_pct: f64,
    /// 50–200 Hz 能量占比（%）。
    pub mid_pct: f64,
    /// 设计频段（50–200 Hz）的信噪比（dB）。调用方拿不到静音段时为 None。
    pub design_band_snr_db: Option<f64>,
    /// 是否判为异常。
    ///
    /// 2026-12-09 起判据改为**设计频段信噪比不足**（[`design_band_snr_db`] <
    /// [`PLANT_SELF_CHECK_MIN_SNR_DB`]），不再用低频占比。
    /// 低频占比过高只说明电平低，不代表这只喇叭有问题。
    pub bad: bool,
}

/// 一路麦克风在构建过程中的中间结果。
#[derive(Clone, Debug, PartialEq)]
pub struct PlantMicReport {
    /// 名称。
    pub label: String,
    /// 取自 raw 的通道。
    pub channel: usize,
    /// 本次构建**实际使用的时基**：每段反卷积窗口的起点（样本）。
    ///
    /// - `play_period_seconds = None`（旧行为）：等于互相关检测到的起点；
    /// - `play_period_seconds = Some(period)`：`onsets[k] = onsets[0] + k*period - pre_roll`，
    ///   与检测值无关（残差恒为 0）。
    ///
    /// 2026-12-09 起这个字段的语义是「时基」。它以前等于检测值，是因为旧路径直接拿
    /// 检测值当时基——那正是缺陷本身。需要看检测结果请读 [`PlantMicReport::detected_onsets`]。
    pub onsets: Vec<usize>,
    /// 本次构建实际使用的时基（秒，便于人读）。
    pub onsets_seconds: Vec<f64>,
    /// 互相关**检测**到的扫频起点（样本，诊断用）。
    ///
    /// 栅格模式下它只用来锚定公共零点（`detected_onsets[0]`），不再决定每段的窗口起点；
    /// 两者之差就是「如果按旧路径做，误差会有多大」。
    pub detected_onsets: Vec<usize>,
    /// 互相关检测到的扫频起点（秒，便于人读）。
    pub detected_onsets_seconds: Vec<f64>,
}

/// 从一段录音的「扫频开始之前」的静音段，估计噪声在设计频段内的功率占比。
///
/// 为什么需要它：plant 自检原来只看 0–50 Hz 能量占比，但扫频在该频段几乎没能量，
/// 那一列基本是噪声。2026-12-09 实测：同一批录音电平越低该占比越高
/// （0.17% @−0.9 dBFS → 54.7% @−36 dBFS），说明它反映的是信噪比而不是喇叭缺陷。
/// 要判断「这份 plant 能不能用」，必须直接比「设计频段的信号」与「设计频段的噪声」。
///
/// 返回：**单位样本**在设计频段内的平均功率（线性）。
///
/// 必须与信号侧用同一口径（同一采样率、同一窗长、同样除以样本数）才能相除成信噪比；
/// 拿它去比 IR 频谱的占比是量纲错误（IR 是另一个域，频谱形状由 H 决定，与录音电平无关）。
pub fn band_power_per_sample(
    segment: &[f64],
    sample_rate_hz: f64,
    design_band_hz: (f64, f64),
) -> Option<f64> {
    if segment.len() < 64 || !sample_rate_hz.is_finite() || sample_rate_hz <= 0.0 {
        return None;
    }
    // 用 2 的幂做变换长度，避免引入额外的补零偏差。
    let nfft = segment.len().next_power_of_two().max(1024);
    let mut buf = vec![0.0f64; nfft];
    buf[..segment.len()].copy_from_slice(segment);
    let spectrum = rfft(&buf, nfft);
    let band_freq = sample_rate_hz / nfft as f64;
    let (lo, hi) = design_band_hz;
    let mut total = 0.0f64;
    let mut band = 0.0f64;
    let mut band_bins = 0usize;
    for (bin, value) in spectrum.iter().enumerate() {
        let power = value.norm_sqr();
        total += power;
        let freq = bin as f64 * band_freq;
        if freq >= lo && freq <= hi {
            band += power;
            band_bins += 1;
        }
    }
    if band_bins == 0 || !band.is_finite() {
        return None;
    }
    let _ = total;
    // 除以窗内样本数：得到"每样本带内功率"，与信号侧同口径。
    Some(band / band_bins as f64 * spectrum.len() as f64 / segment.len() as f64)
}

/// 构建好的 plant。
#[derive(Clone, Debug, PartialEq)]
pub struct PlantBuild {
    /// 采样率（Hz）。
    pub sample_rate_hz: f64,
    /// 反卷积变换长度。
    pub nfft: usize,
    /// 尾音窗（s）。
    pub tailwin_seconds: f64,
    /// 麦数（= 输入路数）。
    pub n_mics: usize,
    /// 喇叭数。
    pub n_speakers: usize,
    /// 每只喇叭的播放通道。
    pub speaker_channels: Vec<usize>,
    /// 构建这份 H 用的播放栅格周期（s）。`None` = 旧行为，时基不可用于 MIMO 相位设计。
    ///
    /// 必须写进产物 provenance：否则一份「逐喇叭重定相位零点」的 H 和一份「公共栅格」的 H
    /// 在文件里长得一模一样——这正是 2026-12-09 那次失效难查的原因之一。
    pub play_period_seconds: Option<f64>,
    /// 构建这份 H 用的前置余量（帧）。
    pub pre_roll_frames: usize,
    /// 频率轴（Hz）。
    pub f: Vec<f64>,
    /// H 实部，C 序 [mic][speaker][bin]。
    pub h_re: Vec<f64>,
    /// H 虚部，C 序 [mic][speaker][bin]。
    pub h_im: Vec<f64>,
    /// 每路麦克风报告。
    pub mics: Vec<PlantMicReport>,
    /// 每只喇叭的自检。
    pub checks: Vec<SpeakerCheck>,
    /// 自检是否全部通过。
    pub self_check_ok: bool,
}

/// 从多路麦克风录音构建 H。
///
/// 与 Python build_plant3.py main() 逐句对应：每路先互相关找 count 个起点，
/// 再对每个起点切 [s0, s0+sweep+tailwin) 零填充到 nfft、做频谱除法、插值到 f 网格。
///
/// 起点少于喇叭数时不报错也不补零：缺的那几段直接留 0（Python 也是跳过），
/// 但报告里会如实列出每路检测到几个起点，让调用方看到「7 只只找到 6 段」。
pub fn build_plant(
    mics: &[PlantMicInput],
    sweep: &[f64],
    config: &PlantConfig,
) -> Result<PlantBuild, String> {
    config.validate()?;
    if mics.is_empty() {
        return Err("build_plant: no mic inputs".to_string());
    }
    if sweep.is_empty() {
        return Err("build_plant: empty sweep".to_string());
    }
    if sweep.len() > config.nfft {
        return Err(format!(
            "build_plant: sweep {} samples exceeds nfft {}",
            sweep.len(),
            config.nfft
        ));
    }
    let n_speakers = config.speaker_channels.len();
    let f = frequency_axis(config.sample_rate_hz, config.nfft, config.fmax_hz)?;
    let bins = f.len();
    if bins == 0 {
        return Err("build_plant: empty frequency axis".to_string());
    }
    let window = config.window_frames(sweep.len());
    let min_gap = (config.min_gap_seconds * config.sample_rate_hz).round() as usize;
    if min_gap == 0 {
        return Err("build_plant: min_gap rounds to 0 samples".to_string());
    }
    // 反卷积谱的完整网格：nfft/2+1 个频点（插值源）。
    let df = config.sample_rate_hz / config.nfft as f64;
    let source_freqs: Vec<f64> = (0..config.nfft / 2 + 1)
        .map(|bin| bin as f64 * df)
        .collect();

    let mut h_re = vec![0.0f64; mics.len() * n_speakers * bins];
    let mut h_im = vec![0.0f64; mics.len() * n_speakers * bins];
    let mut reports = Vec::with_capacity(mics.len());
    for (mic_index, mic) in mics.iter().enumerate() {
        if mic.samples.is_empty() {
            return Err(format!("build_plant: mic {} has no samples", mic.label));
        }
        let (raw_onsets, _envelope) =
            find_onsets(&mic.samples, sweep, n_speakers, min_gap, config.onset_nfft)?;
        // NOTE(legacy-defect): Python build_plant3.py 直接 `y[s0:s0+L]`，
        // 当互相关峰落在录音长度之外（循环相关在末尾的负 lag 峰）时，numpy 会抛
        // 「could not broadcast」而不是给个空切片。这里把「装不下一个完整扫频」的起点
        // 过滤掉并在报告里只列可用的，行为上更安全；真实数据（PL3–PL6）没有命中这条路径。
        let sweep_frames = sweep.len();
        let onsets: Vec<usize> = raw_onsets
            .into_iter()
            .filter(|onset| {
                *onset < mic.samples.len()
                    && mic.samples.len() - *onset >= sweep_frames.min(mic.samples.len())
            })
            .collect();
        let detected_onsets_seconds: Vec<f64> = onsets
            .iter()
            .map(|onset| *onset as f64 / config.sample_rate_hz)
            .collect();
        // 真正用来切窗的起点（时基）：旧行为 = 检测到的起点；
        // 栅格模式 = 公共零点 + k*period - pre_roll。两者必须分开记录，
        // 否则「检测到的」会被当成「时基」——2026-12-09 的根因。
        let starts = config.window_starts(&onsets, n_speakers, mic.samples.len(), sweep_frames)?;
        let starts_seconds: Vec<f64> = starts
            .iter()
            .map(|start| *start as f64 / config.sample_rate_hz)
            .collect();
        for (speaker, start) in starts.iter().enumerate().take(n_speakers) {
            // 零填充到 nfft：Python 侧也是 np.zeros(nfft) 后填前 L 个。
            let mut segment = vec![0.0f64; config.nfft];
            let available = mic.samples.len().saturating_sub(*start);
            let copy = window.min(config.nfft).min(available);
            segment[..copy].copy_from_slice(&mic.samples[*start..*start + copy]);
            let spectrum = deconvolve_spectrum(&segment, sweep, config.nfft, config.reg);
            let real: Vec<f64> = spectrum.iter().map(|value| value.re).collect();
            let imag: Vec<f64> = spectrum.iter().map(|value| value.im).collect();
            let real_on_grid = interp_linear(&f, &source_freqs, &real)?;
            let imag_on_grid = interp_linear(&f, &source_freqs, &imag)?;
            let base = (mic_index * n_speakers + speaker) * bins;
            h_re[base..base + bins].copy_from_slice(&real_on_grid);
            h_im[base..base + bins].copy_from_slice(&imag_on_grid);
        }
        reports.push(PlantMicReport {
            label: mic.label.clone(),
            channel: mic.channel,
            onsets: starts,
            onsets_seconds: starts_seconds,
            detected_onsets: onsets,
            detected_onsets_seconds,
        });
    }

    // 设计频段信噪比：逐喇叭比较「扫频窗」与「静音窗」的单位样本带内功率。
    // 两者来自同一段录音、同一采样率、同一口径，相除才有意义。
    let design_snr = mics.first().zip(reports.first()).and_then(|(mic, report)| {
        let quiet_power = mic
            .quiet
            .as_ref()
            .and_then(|q| band_power_per_sample(q, config.sample_rate_hz, PLANT_DESIGN_BAND_HZ))?;
        let win = sweep.len() + (config.tailwin_seconds * config.sample_rate_hz) as usize;
        let mut values = Vec::with_capacity(n_speakers);
        // report.onsets 是**实际时基**（栅格模式下已含前置余量），信噪比必须和
        // 产生 H 的那段窗同口径。
        for start in report.onsets.iter().take(n_speakers) {
            let end = (*start + win).min(mic.samples.len());
            let value = if end > *start {
                band_power_per_sample(
                    &mic.samples[*start..end],
                    config.sample_rate_hz,
                    PLANT_DESIGN_BAND_HZ,
                )
                .map(|power| 10.0 * (power / quiet_power.max(1e-30)).log10())
            } else {
                None
            };
            values.push(value.unwrap_or(f64::NAN));
        }
        while values.len() < n_speakers {
            values.push(f64::NAN);
        }
        Some(values)
    });
    let checks = plant_self_check_with_noise(
        &h_re,
        &h_im,
        &f,
        config.sample_rate_hz,
        n_speakers,
        bins,
        design_snr.as_deref(),
    )?;
    let self_check_ok = checks.iter().all(|check| !check.bad);
    Ok(PlantBuild {
        sample_rate_hz: config.sample_rate_hz,
        nfft: config.nfft,
        tailwin_seconds: config.tailwin_seconds,
        n_mics: mics.len(),
        n_speakers,
        speaker_channels: config.speaker_channels.clone(),
        play_period_seconds: config.play_period_seconds,
        pre_roll_frames: config.pre_roll_frames,
        f,
        h_re,
        h_im,
        mics: reports,
        checks,
        self_check_ok,
    })
}

/// 自检：用第一路麦克风（UMIK）的 H 逆变换回 IR，看峰位与低频能量占比。
///
/// 为什么用第 0 路：build_plant3.py 也是 `H[0, s]`，UMIK 是声学参考，
/// MOTU 通道是电学参考（只用来对齐时基），不该拿它判「喇叭异常」。
///
/// 为什么逆变换要先补零到 N/2+1：f 轴只到 1 kHz（10923 点），numpy 的
/// `irfft(a, n=N)` 对不足一半的谱是**零填充**的；照抄这一点，
/// 否则尾部高频会被当成 0 功率硬截，低频占比被系统性放大。
pub fn plant_self_check(
    h_re: &[f64],
    h_im: &[f64],
    f: &[f64],
    sample_rate_hz: f64,
    n_speakers: usize,
    bins: usize,
) -> Result<Vec<SpeakerCheck>, String> {
    plant_self_check_with_noise(h_re, h_im, f, sample_rate_hz, n_speakers, bins, None)
}

/// 带静音段参考的自检。
///
/// `noise_power`：静音段在「设计频段」内的平均功率与整段平均功率之比（线性），
/// 由 [`noise_reference`] 从录音的扫频前静音段算出。给了它才能算设计频段信噪比，
/// 判据也才落在 [`PLANT_SELF_CHECK_MIN_SNR_DB`] 上；不给则 `design_band_snr_db` 为 None，
/// 回退到旧的低频占比判据（并如实标注这是旧口径）。
pub fn plant_self_check_with_noise(
    h_re: &[f64],
    h_im: &[f64],
    f: &[f64],
    sample_rate_hz: f64,
    n_speakers: usize,
    bins: usize,
    design_band_snr_db: Option<&[f64]>,
) -> Result<Vec<SpeakerCheck>, String> {
    if f.len() < 2 || bins == 0 {
        return Err("plant_self_check: frequency axis is too short".to_string());
    }
    if h_re.len() != h_im.len() || h_re.len() < bins * n_speakers {
        return Err(format!(
            "plant_self_check: H has {} real / {} imag values, need at least {}",
            h_re.len(),
            h_im.len(),
            bins * n_speakers
        ));
    }
    let df = f[1] - f[0];
    if !(df.is_finite() && df > 0.0) {
        return Err("plant_self_check: degenerate frequency step".to_string());
    }
    let n = (sample_rate_hz / df).round() as usize;
    if !n.is_power_of_two() {
        return Err(format!(
            "plant_self_check: sample_rate/df = {} is not a power of two",
            n
        ));
    }
    let half = n / 2 + 1;
    if bins > half {
        return Err(format!(
            "plant_self_check: {} bins exceed {n}-point spectrum",
            bins
        ));
    }
    let mut checks = Vec::with_capacity(n_speakers);
    for speaker in 0..n_speakers {
        // 第 0 路麦克风（UMIK）。
        let base = speaker * bins;
        let mut spec = vec![C64::new(0.0, 0.0); half];
        for bin in 0..bins {
            spec[bin] = C64::new(h_re[base + bin], h_im[base + bin]);
        }
        let ir = irfft(&spec, n);
        let peak = argmax_abs(&ir)
            .ok_or_else(|| format!("plant_self_check: speaker {speaker} IR is all-zero"))?;
        let spectrum = rfft(&ir, n);
        let band_freq = sample_rate_hz / n as f64;
        let mut total = 0.0f64;
        let mut low = 0.0f64;
        let mut mid = 0.0f64;
        for (bin, value) in spectrum.iter().enumerate() {
            let power = value.norm_sqr();
            total += power;
            let freq = bin as f64 * band_freq;
            if freq <= 50.0 {
                low += power;
            } else if freq <= 200.0 {
                mid += power;
            }
        }
        let low_pct = 100.0 * low / total.max(1e-30);
        let mid_pct = 100.0 * mid / total.max(1e-30);
        let design_band_snr_db = design_band_snr_db
            .and_then(|values| values.get(speaker).copied())
            .filter(|value| value.is_finite());
        checks.push(SpeakerCheck {
            speaker,
            ir_peak: peak,
            low_pct,
            mid_pct,
            design_band_snr_db,
            // 2026-12-09 起：有静音段参考就按设计频段信噪比判；
            // 没有才退回旧的低频占比判据（并保留旧阈值语义）。
            bad: match design_band_snr_db {
                Some(snr) => snr < PLANT_SELF_CHECK_MIN_SNR_DB,
                None => low_pct > PLANT_SELF_CHECK_MAX_LOW_PCT,
            },
        });
    }
    Ok(checks)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f64 = 48_000.0;

    fn short_sweep(frames: usize, amplitude: f64) -> Vec<f64> {
        // 线性扫频：频率从 100 Hz 到 1000 Hz。只要求「已知参考」，公式不参与口径。
        let mut out = Vec::with_capacity(frames);
        let mut phase = 0.0f64;
        for index in 0..frames {
            let u = index as f64 / frames as f64;
            let freq = 100.0 + 900.0 * u;
            phase += 2.0 * std::f64::consts::PI * freq / RATE;
            out.push(amplitude * phase.sin());
        }
        out
    }

    fn delayed(signal: &[f64], delay: usize, total: usize) -> Vec<f64> {
        let mut out = vec![0.0f64; total];
        for (index, value) in signal.iter().enumerate() {
            if index + delay < total {
                out[index + delay] = *value;
            }
        }
        out
    }

    fn test_config() -> PlantConfig {
        PlantConfig {
            sample_rate_hz: RATE,
            nfft: 8_192,
            tailwin_seconds: 0.01,
            reg: 1e-3,
            fmax_hz: 1_000.0,
            min_gap_seconds: 0.02,
            // 测试用小互相关长度：2^21 在 debug 构建下是几秒的量级。
            onset_nfft: 16_384,
            speaker_channels: vec![0, 1, 2],
            // 默认保持旧行为；要测栅格的测试自己改成 Some(...)。
            play_period_seconds: None,
            pre_roll_frames: PLANT_PRE_ROLL_FRAMES,
        }
    }

    #[test]
    fn frequency_axis_matches_the_existing_h3_grid() {
        let axis = frequency_axis(RATE, 1 << 19, 1000.0).expect("axis");
        // 既有 H3.npz：10923 点，df = 48000/524288 = 0.091552734375 Hz。
        assert_eq!(axis.len(), 10_923);
        assert!((axis[1] - 48_000.0 / 524_288.0).abs() < 1e-15);
        assert!((axis[axis.len() - 1] - 10_922.0 * 48_000.0 / 524_288.0).abs() < 1e-12);
        assert!(axis[axis.len() - 1] < 1000.0);
        assert!(frequency_axis(RATE, 3, 1000.0).is_err());
        assert!(frequency_axis(0.0, 4, 1000.0).is_err());
    }

    #[test]
    fn find_onsets_recovers_known_sweep_positions() {
        let sweep = short_sweep(1_024, 0.5);
        let mut recording = vec![0.0f64; 12_000];
        let positions = [700usize, 4_500, 8_300];
        for (index, position) in positions.iter().enumerate() {
            let echo = delayed(&sweep, *position, recording.len());
            let gain = 1.0 - 0.2 * index as f64;
            for (slot, value) in recording.iter_mut().zip(echo.iter()) {
                *slot += gain * value;
            }
        }
        let (onsets, envelope) = find_onsets(&recording, &sweep, 3, 1_024, 16_384).expect("onsets");
        assert_eq!(onsets.len(), 3);
        for (got, want) in onsets.iter().zip(positions.iter()) {
            assert!(
                (*got as i64 - *want as i64).abs() <= 2,
                "onset {got} should be ~{want}"
            );
        }
        assert!(!envelope.is_empty());
    }

    #[test]
    fn build_plant_recovers_each_echo_gain() {
        // 三个纯延迟「喇叭」，增益 1.0 / 0.7 / 0.5：反卷积后每段的 |H| 应等于对应增益。
        let sweep = short_sweep(2_048, 0.5);
        let config = test_config();
        let mut samples = vec![0.0f64; 12_000];
        let cases = [(500usize, 1.0f64), (4_100, 0.7), (7_700, 0.5)];
        for (onset, gain) in cases {
            let echo = delayed(&sweep, onset, samples.len());
            for (slot, value) in samples.iter_mut().zip(echo.iter()) {
                *slot += gain * value;
            }
        }
        let mics = vec![PlantMicInput {
            label: "umik".to_string(),
            channel: 0,
            samples,
            quiet: None,
        }];
        let plant = build_plant(&mics, &sweep, &config).expect("plant");
        assert_eq!(plant.n_mics, 1);
        assert_eq!(plant.n_speakers, 3);
        assert_eq!(
            plant.f.len(),
            (1_000.0 / (RATE / 8_192.0)).floor() as usize + 1
        );
        assert_eq!(plant.h_re.len(), plant.f.len() * 3);
        assert_eq!(plant.mics[0].onsets.len(), 3);
        for (got, (want, _)) in plant.mics[0].onsets.iter().zip(cases.iter()) {
            assert!(
                (*got as i64 - *want as i64).abs() <= 2,
                "onset {got} should be ~{want}"
            );
        }
        // 每只喇叭的 |H| 在 100–900 Hz 内应等于它自己的增益。
        let bins = plant.f.len();
        for (speaker, (_, gain)) in cases.iter().enumerate() {
            let mut checked = 0usize;
            for (bin, freq) in plant.f.iter().enumerate() {
                if (100.0..=900.0).contains(freq) {
                    let index = speaker * bins + bin;
                    let magnitude = (plant.h_re[index].powi(2) + plant.h_im[index].powi(2)).sqrt();
                    assert!(
                        (magnitude - gain).abs() < 0.05 * gain,
                        "speaker {speaker} at {freq} Hz: magnitude {magnitude} vs gain {gain}"
                    );
                    checked += 1;
                }
            }
            assert!(checked > 100, "only {checked} bins checked");
        }
        // 自检数值必须有限且自洽。**注意**：这里不断言 self_check_ok ——
        // 一条理想平直的 H（0-1 kHz 全通、之上为 0）在自检里 0-50 Hz 恰好占
        // 9/171 = 5.26% 的 bin，天然越过 5% 阈值；这个阈值是为真机数据（低频远少于
        // 中频）标定的，flat 响应是个边界样本。真机数据见报告里的 PL3 对拍。
        assert_eq!(plant.checks.len(), 3);
        for check in &plant.checks {
            assert!(check.low_pct.is_finite() && check.mid_pct.is_finite());
            assert_eq!(check.bad, check.low_pct > PLANT_SELF_CHECK_MAX_LOW_PCT);
            // 平直响应下中频占比应明显大于低频占比。
            assert!(check.mid_pct > check.low_pct, "{check:?}");
        }
    }

    /// 旧判据（无静音段参考时的回退口径）。
    ///
    /// **2026-12-09 更正**：这个判据本身是错的——除了低音炮，其它音箱在 0–50 Hz
    /// 本来就不发声，所以"低频占比高"反过来说才是有问题的信号。
    /// 保留这条测试是为了锁住回退路径的行为，不再代表推荐判据。
    #[test]
    fn legacy_low_pct_criterion_still_works_as_fallback() {
        // 造一条「只有低频」的 H：0–50 Hz 平坦，50 Hz 以上为 0。
        let bins = 64usize;
        let df = RATE / 8_192.0;
        let f: Vec<f64> = (0..bins).map(|bin| bin as f64 * df).collect();
        let h_re = vec![1.0f64; bins];
        let h_im = vec![0.0f64; bins];
        let checks = plant_self_check(&h_re, &h_im, &f, RATE, 1, bins).expect("checks");
        assert_eq!(checks.len(), 1);
        // 矩形谱逆变换 = 有限带宽 sinc：直流附近能量占绝对多数。
        assert!(
            checks[0].low_pct > PLANT_SELF_CHECK_MAX_LOW_PCT,
            "low_pct {} should exceed the threshold",
            checks[0].low_pct
        );
        assert!(checks[0].bad);
    }

    #[test]
    fn self_check_uses_design_band_snr_when_noise_reference_is_given() {
        // 设计与故障的真实形态（2026-12-09 PL3/PL4 实测）：
        // 同一条 H 在「有静音参考」时按设计频段信噪比判；
        // 信噪比达标就不该因为 0–50 Hz 占比高而被判坏（那正是低音炮的正常形态）。
        let bins = 64usize;
        let df = RATE / 8_192.0;
        let f: Vec<f64> = (0..bins).map(|bin| bin as f64 * df).collect();
        let h_re = vec![1.0f64; bins];
        let h_im = vec![0.0f64; bins];
        // 低音炮形态：0–50 Hz 占比很高（旧判据会判坏），但设计频段信噪比 45 dB。
        let good_snr = [45.0f64];
        let checks = plant_self_check_with_noise(&h_re, &h_im, &f, RATE, 1, bins, Some(&good_snr))
            .expect("checks");
        assert!(
            checks[0].low_pct > PLANT_SELF_CHECK_MAX_LOW_PCT,
            "这条 H 的低频占比本来就高（低音炮形态），实际 {}",
            checks[0].low_pct
        );
        assert!(
            !checks[0].bad,
            "设计频段信噪比 45 dB 达标，不该判坏：{:?}",
            checks[0]
        );
        assert_eq!(checks[0].design_band_snr_db, Some(45.0));
    }

    #[test]
    fn self_check_flags_speaker_whose_design_band_is_buried_in_noise() {
        // PL3 低音炮那次：3 s 扫频段比本底高不了多少，设计频段信噪比只有 4.2 dB。
        let bins = 64usize;
        let df = RATE / 8_192.0;
        let f: Vec<f64> = (0..bins).map(|bin| bin as f64 * df).collect();
        let h_re = vec![1.0f64; bins];
        let h_im = vec![0.0f64; bins];
        let buried = [4.2f64];
        let checks = plant_self_check_with_noise(&h_re, &h_im, &f, RATE, 1, bins, Some(&buried))
            .expect("checks");
        assert!(
            checks[0].bad,
            "信噪比 4.2 dB 低于 {} dB，必须判坏",
            PLANT_SELF_CHECK_MIN_SNR_DB
        );
    }

    #[test]
    fn band_power_per_sample_scales_with_amplitude_squared() {
        // 关键性质：这个量必须与幅度平方成正比，否则两边相除不成信噪比。
        let rate = 48_000.0;
        let n = 4_096usize;
        let tone = |amp: f64| -> Vec<f64> {
            (0..n)
                .map(|i| amp * (2.0 * std::f64::consts::PI * 100.0 * i as f64 / rate).sin())
                .collect()
        };
        let a = band_power_per_sample(&tone(0.5), rate, PLANT_DESIGN_BAND_HZ).expect("a");
        let b = band_power_per_sample(&tone(0.25), rate, PLANT_DESIGN_BAND_HZ).expect("b");
        assert!(a > 0.0 && b > 0.0, "100 Hz 在带内，功率必须为正");
        let ratio = a / b;
        assert!(
            (ratio - 4.0).abs() < 0.05,
            "幅度减半应得到 1/4 功率，实际比值 {ratio}"
        );
    }

    #[test]
    fn build_plant_reports_missing_onsets_instead_of_padding_them() {
        // 只有一次扫频，但配置了 3 只喇叭：其余两段留 0，报告里如实列出 1 个起点。
        let sweep = short_sweep(512, 0.5);
        let mut samples = vec![0.0f64; 6_000];
        let echo = delayed(&sweep, 400, samples.len());
        // 只造一段：其余两段的互相关峰可能落在录音之外（循环相关），
        // build_plant 必须过滤掉它们而不是越界 panic（legacy-defect）。
        for (slot, value) in samples.iter_mut().zip(echo.iter()) {
            *slot += value;
        }
        let config = test_config();
        let mics = vec![PlantMicInput {
            label: "motu".to_string(),
            channel: 1,
            samples,
            quiet: None,
        }];
        let plant = build_plant(&mics, &sweep, &config).expect("plant");
        assert_eq!(plant.mics[0].onsets.len(), 1);
        // 未覆盖的两段 H 全 0。
        let bins = plant.f.len();
        for speaker in 1..3 {
            let base = speaker * bins;
            assert!(plant.h_re[base..base + bins]
                .iter()
                .all(|value| *value == 0.0));
        }
    }

    #[test]
    fn build_plant_rejects_bad_configuration() {
        let sweep = short_sweep(256, 0.5);
        let mics = vec![PlantMicInput {
            label: "umik".to_string(),
            channel: 0,
            samples: vec![0.1f64; 4_000],
            quiet: None,
        }];
        let mut config = test_config();
        config.nfft = 1_000; // 非 2 的幂
        assert!(build_plant(&mics, &sweep, &config).is_err());
        let mut config = test_config();
        config.tailwin_seconds = 0.0;
        assert!(build_plant(&mics, &sweep, &config).is_err());
        let mut config = test_config();
        config.speaker_channels.clear();
        assert!(build_plant(&mics, &sweep, &config).is_err());
        let config = test_config();
        assert!(build_plant(&[], &sweep, &config).is_err());
        assert!(build_plant(&mics, &[], &config).is_err());
    }

    // ---------- 播放栅格（时基）修复的回归测试 ----------

    /// 默认必须是旧行为：不能悄悄改掉既有 plant 产物的语义。
    #[test]
    fn play_grid_is_opt_in_and_defaults_to_the_legacy_path() {
        let config = PlantConfig::default();
        assert_eq!(config.play_period_seconds, None);
        assert_eq!(config.pre_roll_frames, PLANT_PRE_ROLL_FRAMES);
        assert_eq!(config.play_period_frames(), None);
        let mut bad = config;
        bad.play_period_seconds = Some(0.0);
        assert!(bad.validate().is_err(), "周期 0 必须被拒绝");
        bad.play_period_seconds = Some(f64::NAN);
        assert!(bad.validate().is_err(), "NaN 周期必须被拒绝");
    }

    /// `window_starts` 的算术：栅格模式下残差恒为 0，与检测值无关。
    #[test]
    fn grid_window_starts_ignore_per_speaker_detection() {
        let mut config = test_config();
        config.play_period_seconds = Some(0.1); // 4800 帧
        config.pre_roll_frames = 128;
        // 检测值故意带 ±600 样本的抖动：2026-12-09 PL4/PL6 实测就是这个量级
        // （检测起点相对 5 s 网格的累计偏差到 −765 样本）。
        let onsets = [5_000usize, 9_247, 14_911];
        let starts = config
            .window_starts(&onsets, 3, 100_000, 2_048)
            .expect("starts");
        for (speaker, start) in starts.iter().enumerate() {
            assert_eq!(
                *start,
                onsets[0] + speaker * 4_800 - 128,
                "speaker {speaker}: 栅格起点必须精确等于公共零点 + k*period - pre_roll"
            );
        }
        // 旧行为：直接照抄检测值（这正是 NOTE(legacy-defect) 描述的那条路径）。
        let mut legacy = config;
        legacy.play_period_seconds = None;
        assert_eq!(
            legacy
                .window_starts(&onsets, 3, 100_000, 2_048)
                .expect("legacy"),
            vec![5_000, 9_247, 14_911]
        );
    }

    /// 栅格模式下「装不下」必须报错，不能静默截断。
    ///
    /// 静默截断会让某只喇叭的窗里少一段扫频，反卷积出来的 |H| 系统性偏低，
    /// 而产物里没有任何提示——2026-12-09 那次失效难查，正是因为坏掉的中间产物
    /// 看起来完全正常。
    #[test]
    fn grid_mode_refuses_to_truncate() {
        let mut config = test_config();
        config.play_period_seconds = Some(0.1);
        config.pre_roll_frames = 2_048;
        // 公共零点在 pre_roll 之内。
        let err = config
            .window_starts(&[1_000], 3, 400_000, 2_048)
            .expect_err("must reject");
        assert!(err.contains("pre_roll"), "{err}");
        // 最后一段窗跑出录音末尾。
        config.pre_roll_frames = 128;
        let err = config
            .window_starts(&[5_000], 3, 12_000, 2_048)
            .expect_err("must reject");
        assert!(err.contains("runs past"), "{err}");
        // 一个起点都没有：栅格没有公共零点，也必须报错。
        let err = config
            .window_starts(&[], 3, 400_000, 2_048)
            .expect_err("must reject");
        assert!(err.contains("at least one detected onset"), "{err}");
    }

    /// 相对 0 号喇叭的延迟（样本）：在 `H_k` 与 `H_0` 的互谱上搜 τ，使
    /// `Σ_b H_k(f_b)·conj(H_0(f_b))·e^{j2πf_b τ/sr}` 的幅度最大。
    ///
    /// 为什么不拟合相位斜率：真实延迟 770 样本在 900 Hz 已是 90 rad，相位绕很多圈，
    /// 线性拟合会绕晕。时域搜索的物理意义就是「以 0 号喇叭的 IR 为参考，
    /// 看 k 号喇叭的 IR 落在第几个样本」。
    fn relative_delay_samples(
        h_re: &[f64],
        h_im: &[f64],
        f: &[f64],
        bins: usize,
        speaker: usize,
    ) -> isize {
        let mut best = (0isize, f64::NEG_INFINITY);
        for tau in -200isize..=1_200 {
            let mut re = 0.0f64;
            let mut im = 0.0f64;
            for bin in 0..bins {
                let freq = f[bin];
                if !(300.0..=900.0).contains(&freq) {
                    continue;
                }
                let (ar, ai) = (h_re[speaker * bins + bin], h_im[speaker * bins + bin]);
                let (br, bi) = (h_re[bin], h_im[bin]);
                // H_k · conj(H_0)
                let xr = ar * br + ai * bi;
                let xi = ai * br - ar * bi;
                let theta = 2.0 * std::f64::consts::PI * freq * tau as f64 / RATE;
                let (sin, cos) = theta.sin_cos();
                re += xr * cos - xi * sin;
                im += xr * sin + xi * cos;
            }
            let mag = re * re + im * im;
            if mag > best.1 {
                best = (tau, mag);
            }
        }
        best.0
    }

    /// **时基本体的回归**：造一条「已知真实传播延迟」的 3 喇叭录音，
    /// 证明旧行为把相对延迟抹成 0，栅格模式如实还原。
    ///
    /// 这是 2026-12-09 那次失效的最小复现：plant 的 |H| 一直是对的，
    /// 错的是「每只喇叭的相位零点被重置到它自己的检测起点」。
    #[test]
    fn build_plant_keeps_true_relative_delays_only_in_grid_mode() {
        let sweep = short_sweep(2_048, 0.5);
        let period_frames = 4_800usize; // 0.1 s
        let pre_roll = 256usize;
        let base = 6_000usize; // 0 号喇叭的播放起点
                               // 真实传播延迟（相对 0 号喇叭）。量级取自 2026-12-09 PL4/PL6 实测 17 ms ≈ 816 样本。
        let true_delay = [0usize, 200, 770];
        let gains = [1.0f64, 0.7, 0.5];
        let n_samples = 20_000usize;
        let mut samples = vec![0.0f64; n_samples];
        let mut echoes = Vec::new();
        for speaker in 0..3 {
            let position = base + speaker * period_frames + true_delay[speaker];
            echoes.push(position);
            let echo = delayed(&sweep, position, n_samples);
            for (slot, value) in samples.iter_mut().zip(echo.iter()) {
                *slot += gains[speaker] * value;
            }
        }
        let mics = vec![PlantMicInput {
            label: "umik".to_string(),
            channel: 0,
            samples,
            quiet: None,
        }];
        let mut config = test_config();
        // df = 48000/65536 = 0.732 Hz：τ 的周期模糊边界 1/df = 1365 样本，
        // 大于下面的搜索上界 1200，所以时域搜出来的峰是唯一的。
        config.nfft = 65_536;
        config.min_gap_seconds = 0.01;
        // 尾音窗必须盖得住「前置余量 + 最大跨喇叭延迟」（256 + 770 = 1026 帧），
        // 否则栅格窗会在扫频尾部截断——那是调用方的配置错误，生产里
        // tailwin 1.5 s = 72000 帧远大于 2048 + 816，不存在这个问题。
        config.tailwin_seconds = 0.05; // 2400 帧

        let legacy = build_plant(&mics, &sweep, &config).expect("legacy plant");
        let mut grid = config.clone();
        grid.play_period_seconds = Some(period_frames as f64 / RATE);
        grid.pre_roll_frames = pre_roll;
        let fixed = build_plant(&mics, &sweep, &grid).expect("grid plant");

        // 检测没变，变的只是怎么切窗——这正是这次修复的全部内容。
        assert_eq!(
            legacy.mics[0].detected_onsets,
            fixed.mics[0].detected_onsets
        );
        for (got, want) in legacy.mics[0].detected_onsets.iter().zip(echoes.iter()) {
            assert!(
                (*got as i64 - *want as i64).abs() <= 2,
                "onset {got} should be ~{want}"
            );
        }
        // 旧路径：时基 = 检测起点 → 窗内 IR 起点恒为 0 → 相对延迟被抹掉。
        assert_eq!(legacy.mics[0].onsets, legacy.mics[0].detected_onsets);
        assert_eq!(legacy.play_period_seconds, None);
        // 栅格路径：时基 = 公共零点 + k*period - pre_roll，残差恒为 0。
        for (speaker, start) in fixed.mics[0].onsets.iter().enumerate() {
            assert_eq!(
                *start,
                fixed.mics[0].detected_onsets[0] + speaker * period_frames - pre_roll,
                "speaker {speaker}"
            );
        }
        assert_eq!(fixed.play_period_seconds, Some(period_frames as f64 / RATE));
        assert_eq!(fixed.pre_roll_frames, pre_roll);

        let bins = legacy.f.len();
        let measure = |plant: &PlantBuild| -> Vec<isize> {
            (0..3)
                .map(|speaker| {
                    relative_delay_samples(&plant.h_re, &plant.h_im, &plant.f, bins, speaker)
                })
                .collect()
        };
        // 幅度不能被这次修复弄坏。两条断言：
        // (1) 两种模式的 |H| **逐点完全相同**——时移只改相位、不改幅度，
        //     所以只要栅格窗把整段扫频装进去了，|H| 就必须一模一样；
        //     装不下（切掉扫频头/尾）会立刻让这条断言炸掉。
        // (2) 带内 |H| 的峰值仍等于增益（正则化只压低、不抬高，峰值处 P≈max|X|²）。
        for speaker in 0..3 {
            for bin in 0..bins {
                let index = speaker * bins + bin;
                let a = (legacy.h_re[index].powi(2) + legacy.h_im[index].powi(2)).sqrt();
                let b = (fixed.h_re[index].powi(2) + fixed.h_im[index].powi(2)).sqrt();
                assert!(
                    (a - b).abs() <= 1e-9 * a.max(1e-12),
                    "speaker {speaker} bin {bin}: 时基修复不得改变 |H|（{a} -> {b}）"
                );
            }
            let peak = (0..bins)
                .filter(|bin| (300.0..=900.0).contains(&fixed.f[*bin]))
                .map(|bin| {
                    let index = speaker * bins + bin;
                    (fixed.h_re[index].powi(2) + fixed.h_im[index].powi(2)).sqrt()
                })
                .fold(f64::NEG_INFINITY, f64::max);
            let gain = gains[speaker];
            assert!(
                (peak / gain - 1.0).abs() < 0.02,
                "speaker {speaker}: 带内 |H| 峰值 {peak} 应≈增益 {gain}（窗里必须装得下整段扫频）"
            );
        }
        // 旧行为：相对延迟 ≈ 0（真实值 0/200/770 样本）。
        for (speaker, delay) in measure(&legacy).iter().enumerate() {
            assert!(
                delay.abs() <= 4,
                "旧路径应把相对延迟抹成 0，speaker {speaker} 却测出 {delay} 样本"
            );
        }
        // 修复后：相对延迟必须是真实值（±2 样本）。
        for (speaker, delay) in measure(&fixed).iter().enumerate() {
            let want = true_delay[speaker] as isize;
            assert!(
                (delay - want).abs() <= 2,
                "栅格模式必须还原真实相对延迟：speaker {speaker} 应为 {want} 样本，实测 {delay}"
            );
        }
    }
}
