//! 校准产物 -> khaen-render spec 的桥（2026-12-09 集成要求）。
//!
//! # 为什么需要这个模块
//!
//! khaen-render 的输入 spec 里，每个声道每一段要有三样东西：
//! `hz`（1/3 倍频程中心）、`spl_db`（**实测** dB SPL）、`reference_dbfs`
//! （校准那次播放的文件在该声道的该频段电平）。三样里 `reference_dbfs` 最容易被漏：
//! 它必须由校准链路自己算出来，手填就会把「口径」变成人的记忆。
//!
//! 增益公式（render 侧）：
//!
//! ```text
//!   SPL_达成(g) = 10*log10( 2 * Σ_i ms_i * 10^(sens_i/10) ) + g
//!   sens_i      = spl_db_i - reference_dbfs_i
//! ```
//!
//! 所以本模块只需要做两件事：逐声道逐频段量出 `spl_db`（来自校准/爬坡产物）与
//! `reference_dbfs`（来自播放文件），然后按 render 的字段名写 JSON。
//!
//! # 口径必须与 crates/render/src/band.rs 逐位一致
//!
//! 那边的 1/3 倍频程电平是：周期 Hann 窗 -> nfft = next_pow2(2n) -> 单边功率谱
//! ms_k = 2|X_k|^2/(nfft*Σw^2)（k=0 与 Nyquist 不加倍）-> 频段内 Σms -> dBFS = 10log10(2*ms)
//! （即满幅正弦读 0 dBFS）。这里照抄同一套式子，**并由 cal-tools 的
//! `tests/render_spec_alignment.rs` 直接调用 khaen_render::band::Spectrum 做逐值对拍**——
//! 单靠文档对齐，下次谁改一边都不会有人发现。
//!
//! 边界：本模块只读文件、只算数、只写 JSON；不渲染、不碰设备。

use std::f64::consts::PI;
use std::path::Path;

use crate::microfft::{next_pow2_at_least, rfft};

/// 标准 1/3 倍频程中心频率（25 Hz ~ 1 kHz；与 khaen-render::band::THIRD_OCTAVE_CENTERS 同表）。
pub const THIRD_OCTAVE_CENTERS: [f64; 17] = [
    25.0, 31.5, 40.0, 50.0, 63.0, 80.0, 100.0, 125.0, 160.0, 200.0, 250.0, 315.0, 400.0, 500.0,
    630.0, 800.0, 1000.0,
];

/// 中心频率的上下边频（乘/除 2^(1/6)）。
pub fn band_edges(center_hz: f64) -> (f64, f64) {
    let k = 2f64.powf(1.0 / 6.0);
    (center_hz / k, center_hz * k)
}

/// 均方 -> dBFS（满幅正弦 = 0 dBFS）。
pub fn ms_to_dbfs(ms: f64) -> f64 {
    if ms.is_nan() || ms <= 0.0 {
        return f64::NEG_INFINITY;
    }
    10.0 * (2.0 * ms).log10()
}

/// dBFS -> 均方（ms_to_dbfs 的逆）。
pub fn dbfs_to_ms(dbfs: f64) -> f64 {
    if dbfs == f64::NEG_INFINITY {
        return 0.0;
    }
    0.5 * 10f64.powf(dbfs / 10.0)
}

/// 单边功率谱（与 khaen-render::band::Spectrum 同口径）。
#[derive(Clone, Debug)]
pub struct BandSpectrum {
    /// 采样率（Hz）。
    pub sample_rate_hz: f64,
    /// 变换长度。
    pub nfft: usize,
    /// 频率格子宽度（Hz）。
    pub bin_hz: f64,
    ms: Vec<f64>,
}

impl BandSpectrum {
    /// 计算一段信号的功率谱。
    ///
    /// 归一化推导（改之前先看懂）：Y = x*w（周期 Hann），X = DFT(Y)，补零到 nfft；
    /// ms_k = 2|X_k|^2/(nfft*Σw^2)，k=0 与 Nyquist 不加倍。
    /// 于是 Σ ms ≈ 信号均方，满幅正弦 Σms ≈ 0.5，读出 0 dBFS。
    pub fn of(signal: &[f64], sample_rate_hz: f64) -> Result<BandSpectrum, String> {
        if !(sample_rate_hz.is_finite() && sample_rate_hz > 0.0) {
            return Err("band spectrum: sample rate must be > 0".to_string());
        }
        let n = signal.len();
        let nfft = next_pow2_at_least((2 * n).max(4));
        let half = nfft / 2;
        if n == 0 {
            return Ok(BandSpectrum {
                sample_rate_hz,
                nfft,
                bin_hz: sample_rate_hz / nfft as f64,
                ms: vec![0.0; half + 1],
            });
        }
        let mut windowed = Vec::with_capacity(n);
        let mut window_sum_sq = 0.0f64;
        for (index, value) in signal.iter().enumerate() {
            let window = if n == 1 {
                1.0
            } else {
                0.5 - 0.5 * (2.0 * PI * index as f64 / n as f64).cos()
            };
            window_sum_sq += window * window;
            windowed.push(value * window);
        }
        let spec = rfft(&windowed, nfft);
        let scale = 2.0 / (nfft as f64 * window_sum_sq);
        let mut ms = Vec::with_capacity(half + 1);
        for (k, value) in spec.iter().enumerate() {
            let power = value.norm_sqr();
            // k=0 与 Nyquist 在单边谱里没有共轭搭档，不加倍。
            let single = k == 0 || k == half;
            ms.push(scale * power * if single { 0.5 } else { 1.0 });
        }
        Ok(BandSpectrum {
            sample_rate_hz,
            nfft,
            bin_hz: sample_rate_hz / nfft as f64,
            ms,
        })
    }

    /// 频段内均方（Σ ms_k，k 从 ceil(lo/bin) 到 floor(hi/bin)）。
    ///
    /// 注意两端都是**闭**的（与 render 的循环 `k_lo..=k_hi` 一致；那边文档写的是
    /// lo <= f < hi，代码是闭区间，以代码为准，否则带边那个 bin 会两边不一致）。
    pub fn band_ms(&self, lo_hz: f64, hi_hz: f64) -> f64 {
        if self.bin_hz <= 0.0 || !(hi_hz > lo_hz) {
            return 0.0;
        }
        let k_lo = ((lo_hz / self.bin_hz).ceil() as isize).max(0) as usize;
        let k_hi = ((hi_hz / self.bin_hz).floor() as isize).max(0) as usize;
        let mut acc = 0.0;
        for k in k_lo..=k_hi.min(self.ms.len().saturating_sub(1)) {
            acc += self.ms[k];
        }
        acc
    }

    /// 频段电平（dBFS）。
    pub fn band_dbfs(&self, lo_hz: f64, hi_hz: f64) -> f64 {
        ms_to_dbfs(self.band_ms(lo_hz, hi_hz))
    }

    /// 指定中心频率集合的 1/3 倍频程电平（dBFS）。
    pub fn center_levels_dbfs(&self, centers_hz: &[f64]) -> Vec<f64> {
        centers_hz
            .iter()
            .map(|center| {
                let (lo, hi) = band_edges(*center);
                self.band_dbfs(lo, hi)
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// 校准播放文件：逐声道读出
// ---------------------------------------------------------------------------

/// 播放文件的样本格式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackFormat {
    /// RIFF/WAVE（PCM 16/24/32 或 IEEE float 32/64，按 fmt 块判断）。
    Wav,
    /// 交错 little-endian float64（render 自己在用的裸格式）。
    F64Le,
    /// 交错 little-endian float32。
    F32Le,
}

impl PlaybackFormat {
    /// 从命令行字符串解析。
    pub fn parse(text: &str) -> Option<PlaybackFormat> {
        match text.to_ascii_lowercase().as_str() {
            "wav" | "wave" => Some(PlaybackFormat::Wav),
            "f64le" | "f64" | "float64" => Some(PlaybackFormat::F64Le),
            "f32le" | "f32" | "float32" => Some(PlaybackFormat::F32Le),
            _ => None,
        }
    }

    /// 按扩展名猜。
    pub fn from_extension(path: &Path) -> Option<PlaybackFormat> {
        let extension = path.extension()?.to_str()?.to_ascii_lowercase();
        match extension.as_str() {
            "wav" => Some(PlaybackFormat::Wav),
            "f64" => Some(PlaybackFormat::F64Le),
            "f32" => Some(PlaybackFormat::F32Le),
            _ => None,
        }
    }
}

/// 逐声道播放样本。
#[derive(Clone, Debug, PartialEq)]
pub struct PlaybackChannels {
    /// 采样率（Hz）。
    pub sample_rate_hz: f64,
    /// 声道数。
    pub channels: usize,
    /// 每声道样本（长度一致）。
    pub samples: Vec<Vec<f64>>,
}

impl PlaybackChannels {
    /// 帧数。
    pub fn frames(&self) -> usize {
        self.samples
            .first()
            .map(|channel| channel.len())
            .unwrap_or(0)
    }

    /// 取第 channel 路。
    pub fn channel(&self, channel: usize) -> Result<&[f64], String> {
        self.samples
            .get(channel)
            .map(|values| values.as_slice())
            .ok_or_else(|| {
                format!(
                    "playback has {} channels, channel {channel} requested",
                    self.channels
                )
            })
    }
}

fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice = bytes.get(offset..offset + 2)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset + 4)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// 从 PCM/float 字节里取出第 frame 帧、第 channel 路的样本。
fn decode_frame(
    format: u16,
    bits: u16,
    bytes: &[u8],
    frame: usize,
    channel: usize,
    channels: usize,
) -> Result<f64, String> {
    let width = usize::from(bits / 8);
    if width == 0 {
        return Err("playback wav: zero sample width".to_string());
    }
    let offset = (frame * channels + channel) * width;
    let slice = bytes
        .get(offset..offset + width)
        .ok_or_else(|| "playback wav: data chunk is truncated".to_string())?;
    match (format, bits) {
        (1, 16) => Ok(f64::from(i16::from_le_bytes([slice[0], slice[1]])) / 32_768.0),
        (1, 24) => {
            let value =
                i32::from(slice[0]) | (i32::from(slice[1]) << 8) | (i32::from(slice[2]) << 16);
            Ok(f64::from((value << 8) >> 8) / 8_388_608.0)
        }
        (1, 32) => Ok(f64::from(i32::from_le_bytes([
            slice[0], slice[1], slice[2], slice[3],
        ])) / 2_147_483_648.0),
        (3, 32) => Ok(f64::from(f32::from_le_bytes([
            slice[0], slice[1], slice[2], slice[3],
        ]))),
        (3, 64) => Ok(f64::from_le_bytes([
            slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
        ])),
        (format_code, bits) => Err(format!(
            "playback wav: unsupported format code {format_code} with {bits} bits (PCM 16/24/32 and float 32/64 only)"
        )),
    }
}

/// 读多声道播放文件。
///
/// **为什么不复用 `khaen_calibration::wav::parse_wav`**：那个函数故意把 1..=8 声道
/// 算术平均成单声道（对相对电平够用），而这里必须逐路保留——每个声道的
/// reference_dbfs 是独立的校准量，混了就全错。
pub fn read_playback(
    path: &Path,
    format: PlaybackFormat,
    channels: usize,
    sample_rate_hz: f64,
) -> Result<PlaybackChannels, String> {
    let bytes = std::fs::read(path).map_err(|error| format!("read {}: {error}", path.display()))?;
    match format {
        PlaybackFormat::F64Le | PlaybackFormat::F32Le => {
            let width = if format == PlaybackFormat::F64Le {
                8
            } else {
                4
            };
            if channels == 0 {
                return Err("playback: channels must be >= 1".to_string());
            }
            let frame_bytes = channels * width;
            let frames = bytes.len() / frame_bytes;
            if frames == 0 {
                return Err(format!(
                    "playback: {} bytes is shorter than one {channels}-channel frame",
                    bytes.len()
                ));
            }
            let mut samples = vec![Vec::with_capacity(frames); channels];
            for frame in 0..frames {
                for (channel, out) in samples.iter_mut().enumerate() {
                    let offset = frame * frame_bytes + channel * width;
                    let value = if width == 8 {
                        let mut raw = [0u8; 8];
                        raw.copy_from_slice(&bytes[offset..offset + 8]);
                        f64::from_le_bytes(raw)
                    } else {
                        let mut raw = [0u8; 4];
                        raw.copy_from_slice(&bytes[offset..offset + 4]);
                        f64::from(f32::from_le_bytes(raw))
                    };
                    out.push(value);
                }
            }
            Ok(PlaybackChannels {
                sample_rate_hz,
                channels,
                samples,
            })
        }
        PlaybackFormat::Wav => {
            if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
                return Err("playback wav: not a RIFF/WAVE file".to_string());
            }
            let mut format: Option<(u16, u16, u32, u16)> = None;
            let mut data: Option<(usize, usize)> = None;
            let mut offset = 12usize;
            while offset + 8 <= bytes.len() {
                let id = &bytes[offset..offset + 4];
                let size = read_u32(&bytes, offset + 4).unwrap_or(0) as usize;
                let start = offset + 8;
                if id == b"fmt " && size >= 16 {
                    let code = read_u16(&bytes, start).unwrap_or(0);
                    let channel_count = read_u16(&bytes, start + 2).unwrap_or(0);
                    let rate = read_u32(&bytes, start + 4).unwrap_or(0);
                    let bits = read_u16(&bytes, start + 14).unwrap_or(0);
                    format = Some((code, bits, rate, channel_count));
                } else if id == b"data" {
                    data = Some((start, (start + size).min(bytes.len())));
                }
                let next = start + size + (size % 2);
                if next <= offset {
                    break;
                }
                offset = next;
            }
            let (code, bits, rate, channel_count) =
                format.ok_or_else(|| "playback wav: missing fmt chunk".to_string())?;
            let (start, end) =
                data.ok_or_else(|| "playback wav: missing data chunk".to_string())?;
            if channel_count == 0 {
                return Err("playback wav: zero channels".to_string());
            }
            let width = usize::from(bits / 8);
            if width == 0 {
                return Err("playback wav: zero sample width".to_string());
            }
            let frame_bytes = width * usize::from(channel_count);
            let frames = (end - start) / frame_bytes;
            let payload = &bytes[start..start + frames * frame_bytes];
            let mut samples = vec![Vec::with_capacity(frames); channel_count as usize];
            for frame in 0..frames {
                for (channel, out) in samples.iter_mut().enumerate() {
                    out.push(decode_frame(
                        code,
                        bits,
                        payload,
                        frame,
                        channel,
                        channel_count as usize,
                    )?);
                }
            }
            Ok(PlaybackChannels {
                sample_rate_hz: f64::from(rate),
                channels: usize::from(channel_count),
                samples,
            })
        }
    }
}

// ---------------------------------------------------------------------------
// 校准表 -> render spec
// ---------------------------------------------------------------------------

/// 某声道在一组频段上的实测 SPL。
#[derive(Clone, Debug, PartialEq)]
pub struct ChannelMeasurement {
    /// 设计产物里的喇叭序号。
    pub speaker: usize,
    /// 播放声道号。
    pub channel: usize,
    /// 角色（lf / sub / hf；影响 render 的唤醒段默认打给谁）。
    pub role: String,
    /// 频带中心（Hz，必须是标准 1/3 倍频程中心）。
    pub bands_hz: Vec<f64>,
    /// 每带实测 dB SPL。
    pub spl_db: Vec<f64>,
}

impl ChannelMeasurement {
    /// 校验（维度、中心频率是否在标准表上、SPL 是否有限）。
    pub fn validate(&self) -> Result<(), String> {
        if self.bands_hz.len() != self.spl_db.len() {
            return Err(format!(
                "channel {}: {} bands but {} SPL values",
                self.channel,
                self.bands_hz.len(),
                self.spl_db.len()
            ));
        }
        if self.bands_hz.is_empty() {
            return Err(format!("channel {}: empty band table", self.channel));
        }
        for hz in &self.bands_hz {
            if !THIRD_OCTAVE_CENTERS
                .iter()
                .any(|center| (*center - *hz).abs() <= 1e-6)
            {
                return Err(format!(
                    "channel {}: {hz} Hz is not a standard 1/3-octave center; render derives its bands from that table",
                    self.channel
                ));
            }
        }
        // render 的 Plan::validate 要求每个声道的 bands 按 hz **严格递增**。
        // 在这里提前拦，报的是「哪一路、第几个带」，而不是等 render 报个下标。
        for pair in self.bands_hz.windows(2) {
            if !(pair[1] > pair[0]) {
                return Err(format!(
                    "channel {}: band centers must be strictly increasing, got {} then {}",
                    self.channel, pair[0], pair[1]
                ));
            }
        }
        for spl in &self.spl_db {
            if !spl.is_finite() {
                return Err(format!(
                    "channel {}: non-finite measured SPL ({spl}); refusing to put a fake number into the render spec",
                    self.channel
                ));
            }
        }
        Ok(())
    }
}

/// render spec 的顶层配置（每一项都在 render 的 spec 里是必填 / 有意义）。
#[derive(Clone, Debug, PartialEq)]
pub struct RenderLevelSpecConfig {
    /// 采样率（Hz）。
    pub sample_rate: u32,
    /// 输出声道数（MOTU 22）。
    pub output_channels: usize,
    /// 目标 SPL（dB）。
    pub target_spl_db: f64,
    /// 目标频段（Hz，闭区间）。
    pub target_band_hz: (f64, f64),
    /// 允许的 SPL 偏差（dB）。
    pub spl_tolerance_db: f64,
    /// **必填**峰值上限（dBFS；不写 render 直接拒）。
    pub peak_ceiling_dbfs: f64,
    /// 单声道最大增益（dB）。
    pub max_gain_db: f64,
}

impl Default for RenderLevelSpecConfig {
    fn default() -> Self {
        RenderLevelSpecConfig {
            sample_rate: 48_000,
            output_channels: 22,
            target_spl_db: 80.0,
            target_band_hz: (50.0, 200.0),
            spl_tolerance_db: 0.5,
            peak_ceiling_dbfs: -24.0,
            max_gain_db: 30.0,
        }
    }
}

impl RenderLevelSpecConfig {
    /// 校验。
    pub fn validate(&self) -> Result<(), String> {
        if self.sample_rate == 0 {
            return Err("render spec: sample_rate must be > 0".to_string());
        }
        if self.output_channels == 0 {
            return Err("render spec: output_channels must be > 0".to_string());
        }
        if !self.target_spl_db.is_finite() {
            return Err("render spec: target_spl_db must be finite".to_string());
        }
        if !(self.target_band_hz.0.is_finite()
            && self.target_band_hz.1.is_finite()
            && self.target_band_hz.1 > self.target_band_hz.0)
        {
            return Err("render spec: target_band_hz must be a valid range".to_string());
        }
        if !self.spl_tolerance_db.is_finite() || self.spl_tolerance_db <= 0.0 {
            return Err("render spec: spl_tolerance_db must be > 0".to_string());
        }
        if !self.peak_ceiling_dbfs.is_finite() || self.peak_ceiling_dbfs > 0.0 {
            return Err(
                "render spec: peak_ceiling_dbfs is mandatory and must be <= 0 dBFS".to_string(),
            );
        }
        if !self.max_gain_db.is_finite() || self.max_gain_db <= 0.0 {
            return Err("render spec: max_gain_db must be > 0".to_string());
        }
        Ok(())
    }
}

/// 一只喇叭的校准记录（对齐 render 的 Speaker.bands）。
#[derive(Clone, Debug, PartialEq)]
pub struct CalibratedSpeaker {
    /// 喇叭序号。
    pub speaker: usize,
    /// 播放声道。
    pub channel: usize,
    /// 角色。
    pub role: String,
    /// 每带的 (hz, spl_db, reference_dbfs)。
    pub bands: Vec<(f64, f64, f64)>,
}

/// 完整的 render spec（校准链路产出的那一半：不含 sweep 文件内容与 FIR）。
#[derive(Clone, Debug, PartialEq)]
pub struct RenderLevelSpec {
    /// 配置。
    pub config: RenderLevelSpecConfig,
    /// 播放文件路径（写进 JSON，便于追责）。
    pub playback_path: String,
    /// sweep 的 f64le 路径（相对 spec 文件）。
    pub sweep_path: String,
    /// sweep 帧数。
    pub sweep_frames: usize,
    /// 每只喇叭。
    pub speakers: Vec<CalibratedSpeaker>,
    /// 校准是否全部达标（不达标时 render 会自己再判「不可用于测量」）。
    pub usable_for_measurement: bool,
    /// 说明（写进 JSON 的 calibration.notes）。
    pub notes: Vec<String>,
}

/// 由「播放文件 + 实测 SPL 表」生成 render spec 的校准部分。
///
/// reference_dbfs 一律由 playback 现算（逐声道逐频段），不接受调用方传入——
/// 这是 2026-12-09 的明确要求：不许靠人手填。
#[allow(clippy::too_many_arguments)]
pub fn build_render_level_spec(
    config: &RenderLevelSpecConfig,
    playback: &PlaybackChannels,
    measurements: &[ChannelMeasurement],
    playback_path: &str,
    sweep_path: &str,
    sweep_frames: usize,
    notes: Vec<String>,
) -> Result<RenderLevelSpec, String> {
    config.validate()?;
    if measurements.is_empty() {
        return Err("render spec: no channel measurements".to_string());
    }
    if playback.sample_rate_hz != f64::from(config.sample_rate) {
        return Err(format!(
            "render spec: playback is {} Hz but sample_rate is {} Hz",
            playback.sample_rate_hz, config.sample_rate
        ));
    }
    let mut speakers = Vec::with_capacity(measurements.len());
    let mut usable = true;
    for measurement in measurements {
        measurement.validate()?;
        let samples = playback.channel(measurement.channel)?;
        let spectrum = BandSpectrum::of(samples, playback.sample_rate_hz)?;
        let reference = spectrum.center_levels_dbfs(&measurement.bands_hz);
        let mut bands = Vec::with_capacity(measurement.bands_hz.len());
        for (index, hz) in measurement.bands_hz.iter().enumerate() {
            let reference_dbfs = reference[index];
            if !reference_dbfs.is_finite() {
                return Err(format!(
                    "render spec: channel {} band {hz} Hz has no energy in the playback file (reference_dbfs = -inf); check the playback file and the channel mapping",
                    measurement.channel
                ));
            }
            // 只在目标频段内判「是否达标」，频段外的带不参与 SPL 判定（render 同样只看 target_band_hz）。
            if *hz >= config.target_band_hz.0
                && *hz <= config.target_band_hz.1
                && (measurement.spl_db[index] - config.target_spl_db).abs()
                    > config.spl_tolerance_db + 1e-9
            {
                usable = false;
            }
            bands.push((*hz, measurement.spl_db[index], reference_dbfs));
        }
        speakers.push(CalibratedSpeaker {
            speaker: measurement.speaker,
            channel: measurement.channel,
            role: measurement.role.clone(),
            bands,
        });
    }
    Ok(RenderLevelSpec {
        config: config.clone(),
        playback_path: playback_path.to_string(),
        sweep_path: sweep_path.to_string(),
        sweep_frames,
        speakers,
        usable_for_measurement: usable,
        notes,
    })
}

impl RenderLevelSpec {
    /// 确定性 JSON：字段名逐字对齐 crates/render/src/plan.rs 的解析器。
    ///
    /// 额外多了一个顶层 calibration 对象（render 不会读它）：把「这次校准的目标 / 容差 /
    /// 上限 / 是否达标 / 来源」一起带上，免得目标 SPL 与峰值上限在两边各写一份、慢慢漂移。
    pub fn to_json(&self) -> String {
        let mut out = String::with_capacity(2_048);
        out.push('{');
        out.push_str(&format!(
            "\"sample_rate\":{},\"output_channels\":{},\"target_spl_db\":{},\"target_band_hz\":[{},{}],\"spl_tolerance_db\":{},\"peak_ceiling_dbfs\":{},\"max_gain_db\":{}",
            self.config.sample_rate,
            self.config.output_channels,
            number(self.config.target_spl_db),
            number(self.config.target_band_hz.0),
            number(self.config.target_band_hz.1),
            number(self.config.spl_tolerance_db),
            number(self.config.peak_ceiling_dbfs),
            number(self.config.max_gain_db)
        ));
        out.push_str(",\"sweep\":{\"path\":");
        push_string(&mut out, &self.sweep_path);
        out.push_str(&format!(
            ",\"format\":\"f64le\",\"sample_rate\":{},\"normalize_peak\":false}}",
            self.config.sample_rate
        ));
        out.push_str(",\"speakers\":[");
        for (index, speaker) in self.speakers.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            out.push_str(&format!(
                "{{\"speaker\":{},\"channel\":{},\"role\":",
                speaker.speaker, speaker.channel
            ));
            push_string(&mut out, &speaker.role);
            out.push_str(",\"bands\":[");
            for (band_index, (hz, spl_db, reference_dbfs)) in speaker.bands.iter().enumerate() {
                if band_index > 0 {
                    out.push(',');
                }
                out.push_str(&format!(
                    "{{\"hz\":{},\"spl_db\":{},\"reference_dbfs\":{}}}",
                    number(*hz),
                    number(*spl_db),
                    number(*reference_dbfs)
                ));
            }
            out.push_str("]}");
        }
        out.push(']');
        out.push_str(",\"calibration\":{");
        out.push_str(&format!(
            "\"schema\":\"khaen-render-levels/v1\",\"usable_for_measurement\":{},\"playback\":",
            self.usable_for_measurement
        ));
        push_string(&mut out, &self.playback_path);
        out.push_str(&format!(
            ",\"sweep_frames\":{},\"target_spl_db\":{},\"spl_tolerance_db\":{},\"peak_ceiling_dbfs\":{},\"notes\":[",
            self.sweep_frames,
            number(self.config.target_spl_db),
            number(self.config.spl_tolerance_db),
            number(self.config.peak_ceiling_dbfs)
        ));
        for (index, note) in self.notes.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            push_string(&mut out, note);
        }
        out.push_str("]}}");
        out
    }
}

/// JSON 数字：非有限值写 null。
fn number(value: f64) -> String {
    if value.is_finite() {
        format!("{value}")
    } else {
        "null".to_string()
    }
}

fn push_string(out: &mut String, value: &str) {
    out.push('"');
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq_hz: f64, amplitude: f64, seconds: f64, rate: f64) -> Vec<f64> {
        let frames = (seconds * rate).round() as usize;
        (0..frames)
            .map(|index| amplitude * (2.0 * PI * freq_hz * index as f64 / rate).sin())
            .collect()
    }

    #[test]
    fn full_scale_sine_reads_zero_dbfs_in_its_band() {
        // 与 khaen-render::band 的口径契约：满幅正弦 = 0 dBFS。
        let spectrum =
            BandSpectrum::of(&sine(1000.0, 1.0, 0.5, 48_000.0), 48_000.0).expect("spectrum");
        let (lo, hi) = band_edges(1000.0);
        let db = spectrum.band_dbfs(lo, hi);
        assert!(db.abs() < 0.05, "expect ~0 dBFS, got {db}");
        for (amplitude, want) in [(0.5, -6.0206), (0.1, -20.0)] {
            let spectrum = BandSpectrum::of(&sine(1000.0, amplitude, 0.5, 48_000.0), 48_000.0)
                .expect("spectrum");
            let got = spectrum.band_dbfs(lo, hi);
            assert!(
                (got - want).abs() < 0.05,
                "amp {amplitude}: {got} vs {want}"
            );
        }
    }

    #[test]
    fn centers_and_edges_match_the_render_grid() {
        assert_eq!(THIRD_OCTAVE_CENTERS.len(), 17);
        assert_eq!(THIRD_OCTAVE_CENTERS[3], 50.0);
        assert_eq!(THIRD_OCTAVE_CENTERS[9], 200.0);
        assert_eq!(THIRD_OCTAVE_CENTERS[16], 1000.0);
        let (lo, hi) = band_edges(100.0);
        assert!((lo - 89.09).abs() < 0.01 && (hi - 112.25).abs() < 0.02);
    }

    #[test]
    fn ms_dbfs_roundtrip() {
        for ms in [0.5, 0.25, 1e-6] {
            let back = dbfs_to_ms(ms_to_dbfs(ms));
            assert!((back - ms).abs() < 1e-12, "{ms} -> {back}");
        }
        assert_eq!(ms_to_dbfs(0.0), f64::NEG_INFINITY);
    }

    #[test]
    fn reads_interleaved_f64_and_reports_per_channel_levels() {
        let frames = 24_000usize;
        let left = sine(100.0, 1.0, 0.5, 48_000.0);
        let right = sine(1000.0, 0.5, 0.5, 48_000.0);
        let mut bytes = Vec::with_capacity(frames * 2 * 8);
        for frame in 0..frames {
            bytes.extend_from_slice(&left[frame].to_le_bytes());
            bytes.extend_from_slice(&right[frame].to_le_bytes());
        }
        let dir = std::env::temp_dir().join(format!("khaen-render-spec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("play.f64");
        std::fs::write(&path, &bytes).expect("write");
        let playback = read_playback(&path, PlaybackFormat::F64Le, 2, 48_000.0).expect("read");
        assert_eq!(playback.channels, 2);
        assert_eq!(playback.frames(), frames);
        let left_bands = BandSpectrum::of(playback.channel(0).expect("ch0"), 48_000.0)
            .expect("spec")
            .center_levels_dbfs(&[100.0, 1000.0]);
        let right_bands = BandSpectrum::of(playback.channel(1).expect("ch1"), 48_000.0)
            .expect("spec")
            .center_levels_dbfs(&[100.0, 1000.0]);
        assert!(
            left_bands[0].abs() < 0.05,
            "ch0 @100 Hz = {}",
            left_bands[0]
        );
        assert!(left_bands[1] < -60.0, "ch0 @1 kHz = {}", left_bands[1]);
        assert!(right_bands[0] < -60.0, "ch1 @100 Hz = {}", right_bands[0]);
        assert!(
            (right_bands[1] + 6.0206).abs() < 0.05,
            "ch1 @1 kHz = {}",
            right_bands[1]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_non_standard_band_centers_and_non_finite_spl() {
        let mut measurement = ChannelMeasurement {
            speaker: 0,
            channel: 0,
            role: "lf".to_string(),
            bands_hz: vec![50.0],
            spl_db: vec![75.0],
        };
        assert!(measurement.validate().is_ok());
        measurement.bands_hz = vec![55.0];
        assert!(measurement.validate().unwrap_err().contains("standard"));
        measurement.bands_hz = vec![50.0];
        measurement.spl_db = vec![f64::NAN];
        assert!(measurement.validate().unwrap_err().contains("non-finite"));
    }

    #[test]
    fn spec_json_uses_the_render_field_names() {
        let playback = PlaybackChannels {
            sample_rate_hz: 48_000.0,
            channels: 1,
            samples: vec![sine(100.0, 0.5, 0.2, 48_000.0)],
        };
        let measurement = ChannelMeasurement {
            speaker: 0,
            channel: 0,
            role: "lf".to_string(),
            bands_hz: vec![100.0],
            spl_db: vec![80.0],
        };
        let config = RenderLevelSpecConfig::default();
        let spec = build_render_level_spec(
            &config,
            &playback,
            &[measurement],
            "play.f64",
            "sweep.f64",
            9_600,
            vec!["from ramp artifact".to_string()],
        )
        .expect("spec");
        let text = spec.to_json();
        let parsed: serde_json::Value = serde_json::from_str(&text).expect("valid json");
        assert_eq!(parsed["sample_rate"], 48_000);
        assert_eq!(parsed["output_channels"], 22);
        assert_eq!(parsed["peak_ceiling_dbfs"], -24.0);
        assert_eq!(parsed["sweep"]["format"], "f64le");
        assert_eq!(parsed["sweep"]["path"], "sweep.f64");
        assert_eq!(parsed["speakers"][0]["channel"], 0);
        assert_eq!(parsed["speakers"][0]["role"], "lf");
        let band = &parsed["speakers"][0]["bands"][0];
        assert_eq!(band["hz"], 100.0);
        assert_eq!(band["spl_db"], 80.0);
        let reference = band["reference_dbfs"].as_f64().expect("reference");
        assert!((reference + 6.0206).abs() < 0.1, "reference {reference}");
        assert_eq!(parsed["calibration"]["usable_for_measurement"], true);
        assert_eq!(text, spec.to_json());
    }

    #[test]
    fn spec_marks_unusable_when_the_spl_is_off_target() {
        let playback = PlaybackChannels {
            sample_rate_hz: 48_000.0,
            channels: 1,
            samples: vec![sine(100.0, 0.5, 0.2, 48_000.0)],
        };
        let measurement = ChannelMeasurement {
            speaker: 0,
            channel: 0,
            role: "lf".to_string(),
            bands_hz: vec![100.0],
            spl_db: vec![70.0], // 目标是 80 且容差 0.5
        };
        let spec = build_render_level_spec(
            &RenderLevelSpecConfig::default(),
            &playback,
            &[measurement],
            "play.f64",
            "sweep.f64",
            9_600,
            Vec::new(),
        )
        .expect("spec");
        assert!(!spec.usable_for_measurement);
        assert!(spec.to_json().contains("\"usable_for_measurement\":false"));
    }

    #[test]
    fn spec_rejects_a_band_with_no_playback_energy() {
        let playback = PlaybackChannels {
            sample_rate_hz: 48_000.0,
            channels: 1,
            samples: vec![vec![0.0; 9_600]],
        };
        let measurement = ChannelMeasurement {
            speaker: 0,
            channel: 0,
            role: "lf".to_string(),
            bands_hz: vec![100.0],
            spl_db: vec![80.0],
        };
        let error = build_render_level_spec(
            &RenderLevelSpecConfig::default(),
            &playback,
            &[measurement],
            "play.f64",
            "sweep.f64",
            9_600,
            Vec::new(),
        )
        .expect_err("must reject");
        assert!(error.contains("no energy"), "{error}");
    }
}
