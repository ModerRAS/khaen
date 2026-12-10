//! 原始录音保留：失真的**唯一可复算来源**。
//!
//! # 为什么单独留一份
//!
//! `ir_extract` 交给下游的是「已截断、已峰值归一化」的 IR。峰值归一化会把电平信息
//! 抹掉（后面算「允许的最大输出」就没基准了），截断会把谐波段整个丢掉（见
//! `sweep_thd` 模块文档）。所以校准流程必须把**这一段原始录音**按字节留下来：
//!
//! - 换 `nfft` / 换窗长 / 换谐波阶次重算失真，都只能靠它；
//! - 事后复现「当时到底是什么声音进了麦克风」，也只能靠它；
//! - 包络是每次校准重算的，重算的输入就是这里的样本，不是上一次的结论。
//!
//! # 落盘形态
//!
//! 本 crate 只产出**字节**，不写文件（保持「不读仓库外路径、不碰设备」的边界）。
//! 字节是 32 bit IEEE float 单声道 WAV：与 `measure::decode_s24_3le` 解码后的
//! 归一化口径一致，能直接被 `crate::wav::parse_wav` 读回（往返测试保证）。
//! 用 float 而不是 16/24 bit 定点：量化噪声会把低失真的谐波埋掉，
//! 而失真测量的动态范围就是本任务的产出本身。

use crate::wav::parse_wav;

/// 原始录音非法（空样本、采样率非法）。
pub const BAD_INPUT: &str = "E_RECORDING_INPUT";

/// WAV 写入的每次采样位数（32 bit IEEE float）。
pub const FLOAT_BITS: u16 = 32;

/// 原始录音错误（稳定码 + 人读消息）。
#[derive(Clone, Debug, PartialEq)]
pub struct RecordingError {
    code: &'static str,
    message: String,
}

impl RecordingError {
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

impl std::fmt::Display for RecordingError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for RecordingError {}

/// 这段录音的来路（缺任何一项，事后都无法判断「这个失真数说的是谁」）。
#[derive(Clone, Debug, PartialEq)]
pub struct RecordingProvenance {
    /// 校准会话 id。
    pub session_id: String,
    /// 喇叭标签（如 FL）。
    pub speaker: String,
    /// layout 容器槽位。
    pub slot: u32,
    /// 播放设备通道号。
    pub playback_channel: u32,
    /// 采集阶段名（measure / remeasure / holdout）。
    pub stage: String,
    /// 本次播放的数字域峰值电平（dBFS）。
    pub drive_level_dbfs: f64,
    /// 扫频起始频率（Hz）。
    pub sweep_start_hz: f64,
    /// 扫频结束频率（Hz）。
    pub sweep_end_hz: f64,
    /// 扫频单遍时长（秒）。
    pub sweep_seconds: f64,
    /// 这一遍在录音里的起点（采样下标）。
    pub start_sample: u64,
    /// 重复遍数（本次录音里包含的遍数）。
    pub repeats: u32,
}

impl RecordingProvenance {
    /// 校验：字符串非空、数值有限。
    pub fn validate(&self) -> Result<(), RecordingError> {
        for (name, value) in [
            ("session_id", self.session_id.as_str()),
            ("speaker", self.speaker.as_str()),
            ("stage", self.stage.as_str()),
        ] {
            if value.trim().is_empty() {
                return Err(RecordingError::new(
                    BAD_INPUT,
                    format!("{name} must not be empty"),
                ));
            }
        }
        if !self.drive_level_dbfs.is_finite() {
            return Err(RecordingError::new(
                BAD_INPUT,
                "drive_level_dbfs must be finite",
            ));
        }
        if !(self.sweep_start_hz > 0.0) || !(self.sweep_end_hz > self.sweep_start_hz) {
            return Err(RecordingError::new(
                BAD_INPUT,
                format!(
                    "sweep range {}..{} Hz is invalid",
                    self.sweep_start_hz, self.sweep_end_hz
                ),
            ));
        }
        if !(self.sweep_seconds > 0.0) || !self.sweep_seconds.is_finite() {
            return Err(RecordingError::new(
                BAD_INPUT,
                "sweep_seconds must be finite and > 0",
            ));
        }
        if self.repeats == 0 {
            return Err(RecordingError::new(BAD_INPUT, "repeats must be >= 1"));
        }
        Ok(())
    }
}

/// 保留下来的一段原始录音。
#[derive(Clone, Debug, PartialEq)]
pub struct RetainedRecording {
    /// 采样率（Hz）。
    pub sample_rate_hz: f64,
    /// 样本（已归一化到 [-1, 1]）。
    pub samples: Vec<f64>,
    /// 来路。
    pub provenance: RecordingProvenance,
}

impl RetainedRecording {
    /// 构造并校验。
    pub fn new(
        sample_rate_hz: f64,
        samples: Vec<f64>,
        provenance: RecordingProvenance,
    ) -> Result<Self, RecordingError> {
        if !sample_rate_hz.is_finite() || sample_rate_hz <= 0.0 {
            return Err(RecordingError::new(
                BAD_INPUT,
                "sample_rate_hz must be finite and > 0",
            ));
        }
        if samples.is_empty() {
            return Err(RecordingError::new(BAD_INPUT, "samples is empty"));
        }
        if samples.iter().any(|value| !value.is_finite()) {
            return Err(RecordingError::new(
                BAD_INPUT,
                "samples contain a non-finite value",
            ));
        }
        provenance.validate()?;
        Ok(Self {
            sample_rate_hz,
            samples,
            provenance,
        })
    }

    /// 时长（秒）。
    pub fn duration_seconds(&self) -> f64 {
        self.samples.len() as f64 / self.sample_rate_hz
    }

    /// 内容的 SHA-256（十六进制；与 `sweep_thd::SweepThdAnalysis::recording_sha256`
    /// 同一编码：f32 LE）。
    pub fn sha256_hex(&self) -> String {
        let mut bytes = Vec::with_capacity(self.samples.len() * 4);
        for sample in &self.samples {
            bytes.extend_from_slice(&(*sample as f32).to_le_bytes());
        }
        crate::job::sha256_hex(&bytes)
    }

    /// 写成 32 bit float 单声道 WAV 字节（调用方负责落盘/登记 artifact）。
    ///
    /// 手写而不是引入 wav 依赖：本 crate 的写侧只需要这一个确定性的最小实现。
    pub fn to_wav_f32(&self) -> Vec<u8> {
        let channels: u16 = 1;
        let sample_rate = self.sample_rate_hz.round() as u32;
        let bits = FLOAT_BITS;
        let block_align = channels * bits / 8;
        let byte_rate = sample_rate * u32::from(block_align);
        let data_len = (self.samples.len() * usize::from(block_align)) as u32;
        let riff_len = 36u32.saturating_add(data_len);

        let mut out = Vec::with_capacity(44 + data_len as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&riff_len.to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        // format 3 = IEEE float（WAVE_FORMAT_IEEE_FLOAT）
        out.extend_from_slice(&3u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&bits.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        for sample in &self.samples {
            out.extend_from_slice(&(*sample as f32).to_le_bytes());
        }
        out
    }

    /// 从 32 bit float WAV 字节读回（校验声道数、位深与采样率）。
    pub fn from_wav_f32(
        bytes: &[u8],
        provenance: RecordingProvenance,
    ) -> Result<Self, RecordingError> {
        let wav = parse_wav(bytes).map_err(|err| {
            RecordingError::new(BAD_INPUT, format!("{}: {}", err.code(), err.message()))
        })?;
        if wav.channels != 1 {
            return Err(RecordingError::new(
                BAD_INPUT,
                format!("expected mono float32 WAV, got {} channel(s)", wav.channels),
            ));
        }
        Self::new(wav.sample_rate_hz, wav.samples, provenance)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provenance() -> RecordingProvenance {
        RecordingProvenance {
            session_id: "cal-1".to_string(),
            speaker: "FL".to_string(),
            slot: 0,
            playback_channel: 0,
            stage: "measure".to_string(),
            drive_level_dbfs: -30.0,
            sweep_start_hz: 20.0,
            sweep_end_hz: 20_000.0,
            sweep_seconds: 1.0,
            start_sample: 4800,
            repeats: 1,
        }
    }

    #[test]
    fn wav_round_trip_preserves_samples_within_float32() {
        let samples: Vec<f64> = (0..4800)
            .map(|index| 0.4 * (0.01 * index as f64).sin())
            .collect();
        let recording =
            RetainedRecording::new(48_000.0, samples.clone(), provenance()).expect("recording");
        let bytes = recording.to_wav_f32();
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        let back = RetainedRecording::from_wav_f32(&bytes, provenance()).expect("read back");
        assert_eq!(back.samples.len(), samples.len());
        for (index, (left, right)) in samples.iter().zip(back.samples.iter()).enumerate() {
            assert!(
                (left - right).abs() < 1e-7,
                "sample {index}: {left} vs {right}"
            );
        }
    }

    #[test]
    fn sha256_tracks_content_and_is_stable() {
        let recording =
            RetainedRecording::new(48_000.0, vec![0.1, 0.2, 0.3], provenance()).expect("recording");
        let first = recording.sha256_hex();
        let second = recording.sha256_hex();
        assert_eq!(first, second);
        assert_eq!(first.len(), 64);
        let mut other = recording.clone();
        other.samples[1] = 0.25;
        assert_ne!(first, other.sha256_hex());
    }

    #[test]
    fn empty_samples_are_rejected() {
        let err = RetainedRecording::new(48_000.0, Vec::new(), provenance()).unwrap_err();
        assert_eq!(err.code(), BAD_INPUT);
    }
}
