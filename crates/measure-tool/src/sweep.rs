//! 扫频信号与 S24_3LE 落盘（薄封装：数学来自 khaen-calibration，不在这里重写）。
//!
//! 移植自 run_p5.py 的 sweep_signal / float_to_s24le_bytes / write_wav_24 / make_play_wav
//! （行 162-209）。
//!
//! 为什么相位不自己写：对数扫频的相位公式在 run_p5.py、measure.py、measure_4way.py 里各有一份
//! 逐字相同的副本，v2 仓库已经把它收敛到 khaen-calibration 的 SweepStimulus::log_sweep_phase
//! （并带「升序分支与历史实现逐位相同」的注释与测试）。这里只负责「取样本 + 加淡入淡出 +
//! 乘电平」，相位仍走那一份，避免出现第四个副本。

use std::fmt::Write as _;
use std::path::Path;

use khaen_calibration::sweep::SweepStimulus;

use crate::plan::FS;

/// 扫频参数（对应 run_p5.py 的 DEFAULT_SWEEP）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SweepSpec {
    /// 起始频率（Hz）
    pub f1: f64,
    /// 终止频率（Hz）
    pub f2: f64,
    /// 时长（秒）
    pub seconds: f64,
    /// 淡入淡出（秒）
    pub fade_s: f64,
    /// 单通道播放电平（dBFS）
    pub amp_db: f64,
}

impl Default for SweepSpec {
    fn default() -> SweepSpec {
        SweepSpec {
            f1: 20.0,
            f2: 20_000.0,
            seconds: 5.0,
            fade_s: 0.01,
            amp_db: -24.0,
        }
    }
}

impl SweepSpec {
    /// 采样点数（= int(T * FS)，与 Python 的 int 截断一致）。
    pub fn frames(&self) -> usize {
        (self.seconds * FS) as usize
    }

    /// 可听时长（秒）。
    pub fn burst_s(&self) -> f64 {
        self.frames() as f64 / FS
    }

    /// 生成扫频样本（float，[-1,1] 之外不裁剪：电平由 amp_db 决定，默认 -24 dBFS）。
    pub fn samples(&self) -> Vec<f64> {
        self.samples_with_rate(FS)
    }

    /// 指定采样率生成（测试用；生产固定 48 k）。
    pub fn samples_with_rate(&self, sample_rate: f64) -> Vec<f64> {
        let frames = (self.seconds * sample_rate) as usize;
        if frames == 0 {
            return Vec::new();
        }
        let stimulus = SweepStimulus::log_sweep(
            self.f1,
            self.f2,
            self.seconds,
            self.amp_db,
            self.fade_s * 1e3,
            1,
            0.5,
        );
        let mut out: Vec<f64> = (0..frames)
            .map(|index| {
                // u = t / T，t = index / sample_rate -> u = index / frames
                let u = index as f64 / frames as f64;
                stimulus.log_sweep_phase(u, self.seconds).sin()
            })
            .collect();

        let fade = (self.fade_s * sample_rate) as usize;
        if fade > 0 && fade * 2 <= frames {
            for (index, sample) in out.iter_mut().enumerate().take(fade) {
                // Python: np.linspace(0, 1, fade)[index] = index/(fade-1)；fade==1 时是 [0]
                let factor = if fade == 1 {
                    0.0
                } else {
                    index as f64 / (fade - 1) as f64
                };
                *sample *= factor;
            }
            for index in 0..fade {
                // Python: x[-fade:] *= linspace(1, 0, fade)[index]
                let factor = if fade == 1 {
                    1.0
                } else {
                    1.0 - index as f64 / (fade - 1) as f64
                };
                out[frames - fade + index] *= factor;
            }
            // 端点必须精确为 0（Python 的 linspace 端点亦然）
            out[0] = 0.0;
            out[frames - 1] = 0.0;
        }
        let level = 10.0f64.powf(self.amp_db / 20.0);
        for sample in out.iter_mut() {
            *sample *= level;
        }
        out
    }

    /// 文本描述（日志用）。
    pub fn describe(&self) -> String {
        let mut out = String::new();
        let _ = write!(
            out,
            "扫频：{:.1}-{:.1} Hz, {:.2} s, fade {:.0} ms, 幅度 {:.1} dBFS（可听 {:.2} s）",
            self.f1,
            self.f2,
            self.burst_s(),
            self.fade_s * 1e3,
            self.amp_db,
            self.burst_s()
        );
        out
    }
}

/// 一帧 24 bit 小端样本的编码（与 write_wav_24 用的 8388607 标度一致）。
pub fn encode_s24_3le(sample: f64) -> [u8; 3] {
    let clamped = if sample.is_nan() {
        0.0
    } else {
        sample.clamp(-1.0, 1.0)
    };
    let value = (clamped * 8_388_607.0).round() as i32;
    let raw = (value & 0xFF_FFFF) as u32;
    [
        (raw & 0xFF) as u8,
        ((raw >> 8) & 0xFF) as u8,
        ((raw >> 16) & 0xFF) as u8,
    ]
}

/// 把多通道信号交错编码成 S24_3LE 字节（每帧按 channels 顺序）。
pub fn encode_interleaved_s24_3le(channels: &[Vec<f64>]) -> Vec<u8> {
    if channels.is_empty() {
        return Vec::new();
    }
    let frames = channels.iter().map(Vec::len).min().unwrap_or(0);
    let mut out = Vec::with_capacity(frames * channels.len() * 3);
    for frame in 0..frames {
        for channel in channels {
            out.extend_from_slice(&encode_s24_3le(channel[frame]));
        }
    }
    out
}

/// 写 arecord 风格的裸 S24_3LE 文件（交错，逐帧）。
pub fn write_raw_s24_3le(path: &Path, channels: &[Vec<f64>]) -> std::io::Result<()> {
    std::fs::write(path, encode_interleaved_s24_3le(channels))
}

/// 写 WAV（PCM 24 bit）文件头 + 数据。
pub fn write_wav_s24_3le(
    path: &Path,
    channels: &[Vec<f64>],
    sample_rate: u32,
) -> std::io::Result<()> {
    let nch = channels.len();
    let frames = channels.iter().map(Vec::len).min().unwrap_or(0);
    let data = encode_interleaved_s24_3le(channels);
    let nch = nch.max(1) as u32;
    let block_align = nch * 3;
    let byte_rate = sample_rate * block_align;
    let data_len = frames as u32 * block_align;
    let mut out = Vec::with_capacity(44 + data.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&(nch as u16).to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&(block_align as u16).to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(&data);
    std::fs::write(path, out)
}

/// 把单通道信号放到 nch 通道 WAV 的第 ch 路（其余全零）——对应 make_play_wav。
pub fn write_play_wav(
    path: &Path,
    signal: &[f64],
    ch: usize,
    nch: usize,
    sample_rate: u32,
) -> std::io::Result<()> {
    let mut channels: Vec<Vec<f64>> = (0..nch.max(ch + 1))
        .map(|_| vec![0.0; signal.len()])
        .collect();
    channels[ch] = signal.to_vec();
    write_wav_s24_3le(path, &channels, sample_rate)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "khaen-measure-sweep-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn sweep_length_level_and_endpoints_match_the_python_shape() {
        let spec = SweepSpec {
            seconds: 0.5,
            ..SweepSpec::default()
        };
        let samples = spec.samples();
        assert_eq!(samples.len(), (0.5 * FS) as usize);
        // 电平 -24 dBFS；端点被 fade 精确压到 0
        assert_eq!(samples[0], 0.0);
        assert_eq!(samples[samples.len() - 1], 0.0);
        let peak = samples.iter().fold(0.0f64, |acc, v| acc.max(v.abs()));
        let expected = 10.0f64.powf(-24.0 / 20.0);
        assert!(
            (peak - expected).abs() < 0.02 * expected,
            "峰值 {peak} 与 {expected} 差太多"
        );
        // 内部样本都不超过电平上限
        assert!(peak <= expected + 1e-12);
    }

    #[test]
    fn sweep_phase_matches_the_reference_formula() {
        // 独立算一遍 run_p5.py 的公式：2*pi*f1*T/k*(exp(t/T*k)-1)，k=ln(f2/f1)
        let spec = SweepSpec {
            f1: 100.0,
            f2: 1_000.0,
            seconds: 0.2,
            fade_s: 0.0,
            amp_db: 0.0,
        };
        let samples = spec.samples_with_rate(8_000.0);
        let frames = (0.2 * 8_000.0) as usize;
        assert_eq!(samples.len(), frames);
        let k = (spec.f2 / spec.f1).ln();
        for index in [0usize, 1, 100, frames / 2, frames - 1] {
            let t = index as f64 / 8_000.0;
            let phase = 2.0 * std::f64::consts::PI * spec.f1 * spec.seconds / k
                * ((t / spec.seconds * k).exp() - 1.0);
            assert!(
                (samples[index] - phase.sin()).abs() < 1e-12,
                "index {index}: {} != {}",
                samples[index],
                phase.sin()
            );
        }
    }

    #[test]
    fn fade_ramps_are_exactly_the_python_linspace_windows() {
        // |样本| 本身不单调（20 kHz 段每个周期只有 2.4 个样本），所以不能拿相邻样本比大小；
        // 正确做法：与「无 fade」的同一信号逐点相除，得到的必须正好是 linspace 窗。
        let faded_spec = SweepSpec {
            seconds: 0.1,
            fade_s: 0.01,
            amp_db: 0.0,
            ..SweepSpec::default()
        };
        let plain_spec = SweepSpec {
            fade_s: 0.0,
            ..faded_spec
        };
        let faded = faded_spec.samples();
        let plain = plain_spec.samples();
        assert_eq!(faded.len(), plain.len());
        let fade = (0.01 * FS) as usize;

        for index in [1usize, 2, fade / 2, fade - 1] {
            let expected = index as f64 / (fade - 1) as f64;
            let ratio = faded[index] / plain[index];
            assert!(
                (ratio - expected).abs() < 1e-9,
                "淡入 index {index}: {ratio} != {expected}"
            );
        }
        for offset in [1usize, 2, fade - 1] {
            let index = plain.len() - fade + offset;
            let expected = 1.0 - offset as f64 / (fade - 1) as f64;
            let ratio = faded[index] / plain[index];
            assert!(
                (ratio - expected).abs() < 1e-9,
                "淡出 offset {offset}: {ratio} != {expected}"
            );
        }
        // 端点精确为 0，窗内部严格非零
        assert_eq!(faded[0], 0.0);
        assert_eq!(faded[faded.len() - 1], 0.0);
        assert_ne!(faded[fade], 0.0);
    }

    #[test]
    fn s24_3le_encoding_round_trips_through_calibration_decoder() {
        let values = [0.0, 0.5, -0.5, 1.0, -1.0, 0.9999999, f64::NAN, 2.0];
        let bytes: Vec<u8> = values
            .iter()
            .flat_map(|value| encode_s24_3le(*value).to_vec())
            .collect();
        let decoded = khaen_calibration::measure::decode_s24_3le(
            &bytes,
            1,
            khaen_calibration::measure::ChannelSelection::Single(0),
        )
        .expect("decode");
        assert_eq!(decoded.frames, values.len());
        // 0.5 / -0.5 精确；1.0 被 clamp 到 8388607 即 0.99999988
        assert!((decoded.samples[1] - 0.5).abs() < 1e-6);
        assert!((decoded.samples[2] + 0.5).abs() < 1e-6);
        assert!(decoded.samples[3] < 1.0 && decoded.samples[3] > 0.9999);
        assert_eq!(decoded.samples[6], 0.0); // NaN -> 0
    }

    #[test]
    fn play_wav_is_readable_by_the_gate_binary_parser() {
        // 关键交叉验证：khaen-sound 用自己的 WAV 解析器算包络再判闸门，
        // 我们写出的文件必须能被它解析出正确的通道/位深/帧数与峰值。
        let dir = temp_dir("wav");
        let path = dir.join("burst.wav");
        let spec = SweepSpec {
            seconds: 0.2,
            ..SweepSpec::default()
        };
        let signal = spec.samples();
        write_play_wav(&path, &signal, 3, 22, 48_000).expect("write wav");
        let info = khaen_sound::wav::read(&path).expect("gate binary parser reads our wav");
        assert_eq!(info.channels, 22);
        assert_eq!(info.bits, 24);
        assert_eq!(info.sample_rate, 48_000);
        assert_eq!(info.frames, signal.len() as u64);
        let expected_peak = signal.iter().fold(0.0f64, |acc, v| acc.max(v.abs()));
        assert!(
            (info.peak_abs() as f64 - expected_peak).abs() < 1e-3,
            "peak {} vs {}",
            info.peak_abs(),
            expected_peak
        );
        // 22 通道里只有第 3 路有信号：其余通道等价于静音
        let run = info.longest_run_s(0.02, 0.01f32);
        assert!(run > 0.0 && run <= 0.2 + 1e-9, "run={run}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn raw_s24_3le_file_decodes_back_to_the_interleaved_matrix() {
        let dir = temp_dir("raw");
        let path = dir.join("cap.raw");
        let left: Vec<f64> = (0..64).map(|index| index as f64 / 128.0).collect();
        let right: Vec<f64> = (0..64).map(|index| -(index as f64) / 128.0).collect();
        write_raw_s24_3le(&path, &[left.clone(), right]).expect("write raw");
        let recording = khaen_calibration::measure::read_s24_3le_file(
            &path,
            2,
            khaen_calibration::measure::ChannelSelection::Single(0),
        )
        .expect("decode");
        assert_eq!(recording.frames, 64);
        assert_eq!(recording.channels, 2);
        for (index, value) in left.iter().enumerate() {
            assert!((recording.samples[index] - value).abs() < 1e-6);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
