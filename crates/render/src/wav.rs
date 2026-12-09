//! WAV 读写：只做测量链路要用的那一小块——RIFF/WAVE、PCM、24 bit 小端（S24_3LE）。
//!
//! 为什么自己写头：@khaen-render@ 的产出必须字节级可控（22 声道 / 3 字节 / 48000 Hz），
//! 而且这个 crate 只允许改自己目录、不能为它加依赖；WAV 头是 44 字节的固定结构，
//! 手写反而比引 crate 更容易验证（见本文件测试里的逐字节断言）。
//!
//! 24 bit 的取整口径：@x * 2^23@ 四舍五入后饱和到 [-2^23, 2^23-1]。
//! 负值在内存里就是二进制补码，取低 3 字节小端写出即可（-0.5 → 0xC00000 → 00 00 C0）。

use std::path::Path;

/// 满量程：2^23。用 2^23 而不是 2^23-1，量化步长才是干净的 2^-23，0 映射到 0。
pub const FULL_SCALE: f64 = 8_388_608.0;

/// 浮点样点 → 24 bit 整数（含饱和）。
pub fn sample_to_i24(x: f64) -> i32 {
    if !x.is_finite() {
        // NaN/inf 不应该出现（渲染侧会校验）；万一出现，按 0 处理而不是写出未定义字节。
        return 0;
    }
    let scaled = (x * FULL_SCALE).round();
    if scaled >= (FULL_SCALE - 1.0) {
        (FULL_SCALE - 1.0) as i32
    } else if scaled <= -FULL_SCALE {
        -FULL_SCALE as i32
    } else {
        scaled as i32
    }
}

/// 24 bit 整数 → 小端 3 字节（S24_3LE）。
pub fn i24_to_le_bytes(v: i32) -> [u8; 3] {
    let u = (v as u32) & 0x00FF_FFFF;
    [u as u8, (u >> 8) as u8, (u >> 16) as u8]
}

/// 小端 3 字节 → 24 bit 整数（符号扩展到 i32）。
pub fn le_bytes_to_i24(b: &[u8]) -> i32 {
    let raw = (b[0] as i32) | ((b[1] as i32) << 8) | ((b[2] as i32) << 16);
    if raw & 0x0080_0000 != 0 {
        raw - (1 << 24)
    } else {
        raw
    }
}

/// 浮点样点 → S24_3LE 三字节。
pub fn f64_to_s24_le(x: f64) -> [u8; 3] {
    i24_to_le_bytes(sample_to_i24(x))
}

/// 读回来的 WAV（只支持本工具关心的 PCM 8/16/24/32 bit，且只保留数据区切片）。
pub struct Wav {
    pub channels: usize,
    pub bits: u16,
    pub sample_rate: u32,
    pub frames: usize,
    data: Vec<u8>,
}

impl Wav {
    fn bytes_per_sample(&self) -> usize {
        (self.bits as usize).div_ceil(8)
    }

    /// 取一帧里某声道的样点（归一化到 [-1, 1]）。
    pub fn sample(&self, frame: usize, channel: usize) -> f64 {
        if frame >= self.frames || channel >= self.channels {
            return 0.0;
        }
        let n = self.bytes_per_sample();
        let off = (frame * self.channels + channel) * n;
        if off + n > self.data.len() {
            return 0.0;
        }
        match n {
            3 => le_bytes_to_i24(&self.data[off..off + 3]) as f64 / FULL_SCALE,
            4 => {
                i32::from_le_bytes([
                    self.data[off],
                    self.data[off + 1],
                    self.data[off + 2],
                    self.data[off + 3],
                ]) as f64
                    / 2_147_483_648.0
            }
            2 => i16::from_le_bytes([self.data[off], self.data[off + 1]]) as f64 / 32_768.0,
            _ => (self.data[off] as f64 - 128.0) / 128.0,
        }
    }

    /// 某声道整段拷贝成浮点样本。
    pub fn channel_samples(&self, channel: usize) -> Vec<f64> {
        (0..self.frames).map(|f| self.sample(f, channel)).collect()
    }

    /// 某声道峰值（0..1 满幅）。
    pub fn channel_peak(&self, channel: usize) -> f64 {
        (0..self.frames)
            .map(|f| self.sample(f, channel).abs())
            .fold(0.0, f64::max)
    }

    /// 某声道首个/末个超过门限的帧号（没有活动时为 None）。
    pub fn active_span(&self, channel: usize, threshold: f64) -> Option<(usize, usize)> {
        let mut first = None;
        let mut last = None;
        for f in 0..self.frames {
            if self.sample(f, channel).abs() > threshold {
                first.get_or_insert(f);
                last = Some(f);
            }
        }
        Some((first?, last?))
    }

    /// 最长连续发声时长（秒），按 20 ms 块 RMS 判定（与 khaen-sound 的闸门口径一致）。
    ///
    /// 必须按包络判：瞬时判据在低频每个过零点都会断，41 Hz 时把 60 秒连续音判成 12 ms。
    /// 这里是"任一声道有声"的口径（播放闸门关心的就是整体有没有出声）。
    pub fn longest_run_s(&self, window_s: f64, threshold_dbfs: f64) -> f64 {
        self.run_len(None, window_s, threshold_dbfs)
    }

    /// 单声道的连续发声时长；用来核对"唤醒段只出现在某个声道"这类断言。
    pub fn channel_longest_run_s(&self, channel: usize, window_s: f64, threshold_dbfs: f64) -> f64 {
        self.run_len(Some(channel), window_s, threshold_dbfs)
    }

    fn run_len(&self, channel: Option<usize>, window_s: f64, threshold_dbfs: f64) -> f64 {
        if self.frames == 0 || self.sample_rate == 0 {
            return 0.0;
        }
        let threshold = 10f64.powf(threshold_dbfs / 20.0);
        let block = ((self.sample_rate as f64 * window_s).round() as usize).max(1);
        let mut best = 0usize;
        let mut cur = 0usize;
        let mut i = 0usize;
        while i < self.frames {
            let end = (i + block).min(self.frames);
            let mut acc = 0.0;
            for f in i..end {
                let peak = match channel {
                    Some(c) => self.sample(f, c).abs(),
                    None => (0..self.channels)
                        .map(|c| self.sample(f, c).abs())
                        .fold(0.0f64, f64::max),
                };
                acc += peak * peak;
            }
            let rms = (acc / (end - i) as f64).sqrt();
            if rms > threshold {
                cur += end - i;
                best = best.max(cur);
            } else {
                cur = 0;
            }
            i = end;
        }
        best as f64 / self.sample_rate as f64
    }
}

/// 读 WAV 头 + 数据区。只接受 PCM（format=1）与 WAVE_FORMAT_EXTENSIBLE 里的 PCM 子格式。
pub fn read(path: &Path) -> Result<Wav, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读不了 {}：{e}", path.display()))?;
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(format!("不是 WAV（缺 RIFF/WAVE 头）：{}", path.display()));
    }
    let mut pos = 12usize;
    let mut channels = 0usize;
    let mut bits = 0u16;
    let mut sample_rate = 0u32;
    let mut fmt_ok = false;
    let mut data: Vec<u8> = Vec::new();
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        let body = pos + 8;
        if id == b"fmt " && body + 16 <= bytes.len() {
            let format = u16::from_le_bytes([bytes[body], bytes[body + 1]]);
            channels = u16::from_le_bytes([bytes[body + 2], bytes[body + 3]]) as usize;
            sample_rate = u32::from_le_bytes([
                bytes[body + 4],
                bytes[body + 5],
                bytes[body + 6],
                bytes[body + 7],
            ]);
            bits = u16::from_le_bytes([bytes[body + 14], bytes[body + 15]]);
            // 1 = PCM；0xFFFE = WAVE_FORMAT_EXTENSIBLE（子格式在扩展区，本工具也只当 PCM 读）
            fmt_ok = format == 1 || format == 0xFFFE;
        } else if id == b"data" {
            let end = (body + size).min(bytes.len());
            data = bytes[body..end].to_vec();
            break;
        }
        pos = body + size + (size & 1);
    }
    if !fmt_ok {
        return Err(format!(
            "只支持整数 PCM 的 WAV（不是 PCM 或缺少 fmt 块）：{}",
            path.display()
        ));
    }
    if channels == 0 || bits == 0 {
        return Err(format!("WAV 头里的声道数/位深为 0：{}", path.display()));
    }
    let frame_bytes = channels * (bits as usize).div_ceil(8);
    let frames = data.len() / frame_bytes;
    Ok(Wav {
        channels,
        bits,
        sample_rate,
        frames,
        data,
    })
}

/// 写 S24_3LE WAV。`data` 按输出声道索引排列；空 Vec 表示该声道整段静音
/// （不必为 22 声道里没信号的 15 路各分配几百 KB）。
///
/// 返回写出的字节数，便于报告里如实给出文件大小。
pub fn write_s24_3le(
    path: &Path,
    sample_rate: u32,
    channels: usize,
    frames: usize,
    data: &[Vec<f64>],
) -> Result<u64, String> {
    if channels == 0 || frames == 0 {
        return Err("声道数与帧数都必须大于 0".to_string());
    }
    if sample_rate == 0 {
        return Err("采样率必须大于 0".to_string());
    }
    for (ch, buf) in data.iter().enumerate() {
        if !buf.is_empty() && buf.len() != frames {
            return Err(format!(
                "声道 {ch} 的样本数 {} 与总帧数 {frames} 不一致",
                buf.len()
            ));
        }
    }
    let block_align = (channels * 3) as u16;
    let data_len = channels
        .checked_mul(3)
        .and_then(|b| b.checked_mul(frames))
        .ok_or_else(|| "文件太大（数据长度溢出）".to_string())?;
    let riff_len = 36u32
        .checked_add(data_len as u32)
        .ok_or_else(|| "文件太大（超过 4 GiB 的 WAV 上限）".to_string())?;

    let mut out = Vec::with_capacity(44 + data_len);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_len.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&(channels as u16).to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * channels as u32 * 3).to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data_len as u32).to_le_bytes());
    for frame in 0..frames {
        for ch in 0..channels {
            let x = match data.get(ch) {
                Some(buf) if !buf.is_empty() => buf[frame],
                _ => 0.0,
            };
            out.extend_from_slice(&f64_to_s24_le(x));
        }
    }
    std::fs::write(path, &out).map_err(|e| format!("写不了 {}：{e}", path.display()))?;
    Ok(out.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn s24_bytes_are_two_complement_little_endian() {
        // 这是硬性要求：24 bit 小端 + 负值补码。逐值钉死。
        assert_eq!(f64_to_s24_le(0.0), [0x00, 0x00, 0x00]);
        assert_eq!(f64_to_s24_le(0.5), [0x00, 0x00, 0x40]); // +2^22
        assert_eq!(f64_to_s24_le(-0.5), [0x00, 0x00, 0xC0]); // -2^22 → 0xC00000
        assert_eq!(f64_to_s24_le(1.0), [0xFF, 0xFF, 0x7F]); // 饱和到 +2^23-1
        assert_eq!(f64_to_s24_le(-1.0), [0x00, 0x00, 0x80]); // -2^23
                                                             // 最小步长：-1/2^23 → -1 → 0xFFFFFF
        assert_eq!(f64_to_s24_le(-1.0 / FULL_SCALE), [0xFF, 0xFF, 0xFF]);
        assert_eq!(f64_to_s24_le(1.0 / FULL_SCALE), [0x01, 0x00, 0x00]);
        // 超出满量程不绕圈，饱和
        assert_eq!(f64_to_s24_le(2.0), [0xFF, 0xFF, 0x7F]);
        assert_eq!(f64_to_s24_le(-2.0), [0x00, 0x00, 0x80]);
    }

    #[test]
    fn sign_bit_is_the_top_byte() {
        // 24 bit 补码：最高位为 1 一定是负值。抽样验证符号扩展恒定成立。
        for i in (-1000..=1000).step_by(7) {
            let unit = i as f64 / 1024.0;
            let b = f64_to_s24_le(unit);
            let back = le_bytes_to_i24(&b);
            let expect = sample_to_i24(unit);
            assert_eq!(back, expect, "unit={unit} 往返不一致");
            if unit < 0.0 {
                assert!(b[2] & 0x80 != 0, "负值最高字节的符号位必须是 1");
            } else {
                assert!(b[2] & 0x80 == 0, "正值最高字节的符号位必须是 0");
            }
        }
    }

    #[test]
    fn i24_byte_roundtrip_covers_full_range() {
        let mut v = -8_388_608i32;
        while v <= 8_388_607 {
            let b = i24_to_le_bytes(v);
            assert_eq!(le_bytes_to_i24(&b), v, "24 bit 往返失败：{v}");
            v += 65_531; // 素数步长，覆盖到全部三段字节
        }
        assert_eq!(le_bytes_to_i24(&i24_to_le_bytes(8_388_607)), 8_388_607);
        assert_eq!(le_bytes_to_i24(&i24_to_le_bytes(-8_388_608)), -8_388_608);
    }

    #[test]
    fn write_then_read_roundtrip() {
        let dir = std::env::temp_dir().join("khaen_render_wav_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rt.wav");
        let frames = 64usize;
        let mut ch0 = vec![0.0; frames];
        for (i, v) in ch0.iter_mut().enumerate() {
            *v = (i as f64 / frames as f64) * 0.9 - 0.45;
        }
        let ch3 = vec![-0.25; frames];
        let data = vec![ch0.clone(), Vec::new(), Vec::new(), ch3];
        let bytes = write_s24_3le(&path, 48_000, 22, frames, &data).unwrap();
        assert_eq!(bytes, (44 + frames * 22 * 3) as u64);

        let w = read(&path).unwrap();
        assert_eq!(w.channels, 22);
        assert_eq!(w.bits, 24);
        assert_eq!(w.sample_rate, 48_000);
        assert_eq!(w.frames, frames);
        for (f, expect) in ch0.iter().enumerate() {
            let a = w.sample(f, 0);
            assert!(
                (a - expect).abs() < 1.0 / FULL_SCALE,
                "第 {f} 帧声道 0 回读误差过大：{a} vs {expect}"
            );
            assert!((w.sample(f, 3) - -0.25).abs() < 1.0 / FULL_SCALE);
            // 没给的声道必须是数字静音
            assert_eq!(w.sample(f, 1), 0.0);
            assert_eq!(w.sample(f, 21), 0.0);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn header_is_pcm_24bit_and_sizes_consistent() {
        let dir = std::env::temp_dir().join("khaen_render_wav_hdr");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hdr.wav");
        write_s24_3le(&path, 48_000, 2, 10, &[vec![0.1; 10], vec![0.2; 10]]).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(&bytes[12..16], b"fmt ");
        assert_eq!(u32::from_le_bytes(bytes[16..20].try_into().unwrap()), 16);
        assert_eq!(u16::from_le_bytes(bytes[20..22].try_into().unwrap()), 1); // PCM
        assert_eq!(u16::from_le_bytes(bytes[22..24].try_into().unwrap()), 2); // 2 声道
        assert_eq!(
            u32::from_le_bytes(bytes[24..28].try_into().unwrap()),
            48_000
        );
        assert_eq!(
            u32::from_le_bytes(bytes[28..32].try_into().unwrap()),
            48_000 * 2 * 3
        );
        assert_eq!(u16::from_le_bytes(bytes[32..34].try_into().unwrap()), 6);
        assert_eq!(u16::from_le_bytes(bytes[34..36].try_into().unwrap()), 24);
        assert_eq!(&bytes[36..40], b"data");
        let data_len = u32::from_le_bytes(bytes[40..44].try_into().unwrap()) as usize;
        assert_eq!(data_len, 10 * 2 * 3);
        assert_eq!(bytes.len(), 44 + data_len);
        let riff_len = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
        assert_eq!(riff_len, 36 + data_len);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mismatch_frame_count_is_rejected() {
        let dir = std::env::temp_dir().join("khaen_render_wav_bad");
        std::fs::create_dir_all(&dir).unwrap();
        let err = write_s24_3le(&dir.join("bad.wav"), 48_000, 2, 10, &[vec![0.0; 9]]);
        assert!(err.is_err(), "帧数不一致必须报错");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_rejects_non_wav() {
        let dir = std::env::temp_dir().join("khaen_render_wav_notwav");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("x.txt");
        std::fs::write(&path, b"hello").unwrap();
        assert!(read(&path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn longest_run_uses_envelope_not_instants() {
        let dir = std::env::temp_dir().join("khaen_render_wav_run");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("run.wav");
        let fs = 8_000u32;
        // 1 s 静音 + 2 s 满幅 + 1 s 静音 = 4 s 文件，最长连续 2 s
        let mut buf = vec![0.0f64; fs as usize];
        buf.extend(std::iter::repeat_n(0.5, 2 * fs as usize));
        buf.extend(std::iter::repeat_n(0.0, fs as usize));
        let frames = buf.len();
        write_s24_3le(&path, fs, 1, frames, &[buf]).unwrap();
        let w = read(&path).unwrap();
        let run = w.longest_run_s(0.02, -20.0);
        assert!((run - 2.0).abs() < 0.05, "最长连续应约 2 s，实际 {run}");
        let (a, b) = w.active_span(0, 0.01).unwrap();
        assert_eq!(a, fs as usize);
        assert_eq!(b, 3 * fs as usize - 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
