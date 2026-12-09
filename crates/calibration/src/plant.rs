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

/// 7 只炮接在 MOTU 的哪些物理通道上（通道 6 空着，与 khaen_lab.io 同表）。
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
        Ok(())
    }

    /// 每段切窗长度（帧）。
    pub fn window_frames(&self, sweep_frames: usize) -> usize {
        sweep_frames + (self.tailwin_seconds * self.sample_rate_hz).round() as usize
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
    /// 检测到的扫频起点（样本）。
    pub onsets: Vec<usize>,
    /// 检测到的扫频起点（秒，便于人读）。
    pub onsets_seconds: Vec<f64>,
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
        let onsets_seconds: Vec<f64> = onsets
            .iter()
            .map(|onset| *onset as f64 / config.sample_rate_hz)
            .collect();
        for (speaker, onset) in onsets.iter().enumerate().take(n_speakers) {
            // 零填充到 nfft：Python 侧也是 np.zeros(nfft) 后填前 L 个。
            let mut segment = vec![0.0f64; config.nfft];
            let available = mic.samples.len().saturating_sub(*onset);
            let copy = window.min(config.nfft).min(available);
            segment[..copy].copy_from_slice(&mic.samples[*onset..*onset + copy]);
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
            onsets,
            onsets_seconds,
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
}
