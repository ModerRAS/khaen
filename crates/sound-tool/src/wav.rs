//! 最小 WAV 读取 + 包络分析。
//!
//! 闸门需要知道"这次播放最长会连续响多久"，而不是"文件多长"：
//! 2026-12-05 那种 7 段 x 3 s、段间 2 s 静音的 39 s 文件是合规的，
//! 而一个 15 s 不间断扫频不合规。只看文件时长会把两者判成一样。

pub struct WavInfo {
    pub channels: u16,
    pub bits: u16,
    pub sample_rate: u32,
    pub frames: u64,
    pub data_offset: usize,
    pub bytes: Vec<u8>,
}

impl WavInfo {
    pub fn duration_s(&self) -> f64 {
        self.frames as f64 / self.sample_rate as f64
    }

    /// 取第 i 帧各声道的绝对值最大者，归一化到 [0, 1]。
    fn frame_peak(&self, i: u64) -> f32 {
        let ch = self.channels as usize;
        let nbytes = (self.bits as usize) / 8;
        let base = self.data_offset + (i as usize) * ch * nbytes;
        let mut m: i32 = 0;
        for c in 0..ch {
            let off = base + c * nbytes;
            if off + nbytes > self.bytes.len() {
                break;
            }
            let v = match nbytes {
                4 => i32::from_le_bytes([
                    self.bytes[off],
                    self.bytes[off + 1],
                    self.bytes[off + 2],
                    self.bytes[off + 3],
                ]),
                3 => {
                    let b = [self.bytes[off], self.bytes[off + 1], self.bytes[off + 2]];
                    let raw = (b[0] as i32) | ((b[1] as i32) << 8) | ((b[2] as i32) << 16);
                    if raw & 0x80_0000 != 0 {
                        raw - (1 << 24)
                    } else {
                        raw
                    }
                }
                _ => i16::from_le_bytes([self.bytes[off], self.bytes[off + 1]]) as i32,
            };
            if v.abs() > m {
                m = v.abs();
            }
        }
        let full = match nbytes {
            4 => i32::MAX as f32,
            3 => 8_388_608.0,
            _ => 32_768.0,
        };
        m as f32 / full
    }

    /// 全文件绝对峰值（0..1 满量程）。
    pub fn peak_abs(&self) -> f32 {
        let mut m = 0f32;
        for i in 0..self.frames {
            let p = self.frame_peak(i);
            if p > m {
                m = p;
            }
        }
        m
    }

    /// 时间窗 `[start_s, start_s + dur_s)` 内的绝对峰值（0..1 满量程）。
    ///
    /// 为什么需要它（2026-12-13）：[`WavInfo::peak_abs`] 是**全文件**峰值，
    /// 而激励文件里唤醒前导 / 滤波尾巴都可能比测量段更响。拿全文件峰值算
    /// "测量段预测声压"，等于把别处的峰值当成测量段的电平——预测会系统性偏高，
    /// 2026-12-12 那次「预测 69.9 / 实测 49.6 dB SPL」就是这个口径混用的现场。
    /// 有了它，`measure` 才能按 stim.json 的段偏移（或 `--segment`）单独报一行。
    pub fn peak_run(&self, start_s: f64, dur_s: f64) -> f32 {
        if self.frames == 0 || self.sample_rate == 0 || dur_s <= 0.0 || !start_s.is_finite() {
            return 0.0;
        }
        let rate = self.sample_rate as f64;
        let start = (start_s.max(0.0) * rate).round() as u64;
        let n = (dur_s * rate).round() as u64;
        let end = start.saturating_add(n.max(1)).min(self.frames);
        if start >= end {
            return 0.0;
        }
        let mut m = 0f32;
        for i in start..end {
            let p = self.frame_peak(i);
            if p > m {
                m = p;
            }
        }
        m
    }

    /// 最长连续发声时长（秒）。
    ///
    /// 必须按**块 RMS 包络**判定，不能按瞬时采样：扫频/正弦每个过零点都会掉到
    /// 门限以下，瞬时判据量到的是最低频率的半个周期（41 Hz 时约 12 ms），
    /// 于是 60 秒连续单音也会被判成 0.01 秒，上限形同虚设。
    ///
    /// `window_s` 取 20 ms（50 Hz 正好一个周期，包络平稳）；
    /// `threshold_rms` 是相对满量程正弦 RMS 的门限，0.01 约等于 -37 dBFS。
    /// 相对本文件峰值的连续发声时长（判定用这个）。
    ///
    /// 为什么要有它（2026-12-12）：`--gain-db` 把文件压到 −52 dBFS 之后，
    /// 绝对门限 0.01（约 −37 dBFS）会把整段判成静音，run_s = 0，
    /// 于是「连续 ≤600 s」与日配额双双失效——**安静的长文件能整段绕过去**。
    /// 判据必须相对内容本身：比本文件峰值低不到 40 dB 就算有声。
    pub fn longest_run_s_rel(&self, window_s: f64, rel_db: f64) -> f64 {
        let peak = self.peak_abs() as f64;
        let thr = (peak * 10f64.powf(rel_db / 20.0)) as f32;
        self.longest_run_s(window_s, thr.max(1e-9))
    }

    pub fn longest_run_s(&self, window_s: f64, threshold_rms: f32) -> f64 {
        if self.frames == 0 || self.sample_rate == 0 {
            return 0.0;
        }
        let block = ((self.sample_rate as f64 * window_s).round() as u64).max(1);
        let mut best: u64 = 0;
        let mut cur: u64 = 0;
        let mut i = 0u64;
        while i < self.frames {
            let end = (i + block).min(self.frames);
            let mut acc = 0f64;
            for k in i..end {
                let p = self.frame_peak(k) as f64;
                acc += p * p;
            }
            let n = (end - i) as f64;
            let rms = (acc / n).sqrt() as f32;
            if rms > threshold_rms {
                cur += end - i;
                if cur > best {
                    best = cur;
                }
            } else {
                cur = 0;
            }
            i = end;
        }
        best as f64 / self.sample_rate as f64
    }
}

pub fn read(path: &std::path::Path) -> Result<WavInfo, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读不了 {}: {e}", path.display()))?;
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(format!("不是 WAV: {}", path.display()));
    }
    let mut pos = 12usize;
    let mut channels = 0u16;
    let mut bits = 0u16;
    let mut sample_rate = 0u32;
    let mut data_offset = 0usize;
    let mut data_len = 0usize;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let sz = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        let body = pos + 8;
        if id == b"fmt " && body + 16 <= bytes.len() {
            channels = u16::from_le_bytes([bytes[body + 2], bytes[body + 3]]);
            sample_rate = u32::from_le_bytes([
                bytes[body + 4],
                bytes[body + 5],
                bytes[body + 6],
                bytes[body + 7],
            ]);
            bits = u16::from_le_bytes([bytes[body + 14], bytes[body + 15]]);
        } else if id == b"data" {
            data_offset = body;
            data_len = sz.min(bytes.len().saturating_sub(body));
            break;
        }
        pos = body + sz + (sz & 1);
    }
    if channels == 0 || bits == 0 || data_offset == 0 {
        return Err(format!("WAV 头不完整: {}", path.display()));
    }
    let nbytes = (bits as usize) / 8;
    let frames = (data_len / (channels as usize * nbytes)) as u64;
    Ok(WavInfo {
        channels,
        bits,
        sample_rate,
        frames,
        data_offset,
        bytes,
    })
}

impl WavInfo {
    /// 按增益改写成新的 WAV 文件（只缩放 data 块里的样本，头部原样保留）。
    ///
    /// 为什么在这里：2026-12-12 我在测量窗口里用 Python 脚本给渲染文件做衰减，
    /// 用户明确要求整条工具链不许再有脚本（"用 Rust 既不会有 Bash 的问题，也不会有 PY 的问题"）。
    /// 衰减是测量链的一环——算错一档就是 5 dB 的声压级误差，必须由 Rust 一次算准、可复核。
    pub fn write_with_gain(&self, out: &std::path::Path, gain_db: f64) -> std::io::Result<()> {
        let nbytes = (self.bits as usize) / 8;
        if nbytes != 2 && nbytes != 3 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("只支持 16/24 bit 整数 PCM，实际 {} bit", self.bits),
            ));
        }
        let g = 10f64.powf(gain_db / 20.0);
        let full: f64 = if nbytes == 3 { 8_388_608.0 } else { 32_768.0 };
        let hi = full - 1.0;
        let mut bytes = self.bytes.clone();
        let mut i = self.data_offset;
        while i + nbytes <= bytes.len() {
            let v: i64 = if nbytes == 3 {
                let raw = (bytes[i] as i64)
                    | ((bytes[i + 1] as i64) << 8)
                    | ((bytes[i + 2] as i64) << 16);
                if raw & 0x80_0000 != 0 {
                    raw - (1 << 24)
                } else {
                    raw
                }
            } else {
                i16::from_le_bytes([bytes[i], bytes[i + 1]]) as i64
            };
            let s = ((v as f64) * g).round().clamp(-full, hi) as i64;
            if nbytes == 3 {
                let u = (s & 0xFF_FFFF) as u32;
                bytes[i] = (u & 0xFF) as u8;
                bytes[i + 1] = ((u >> 8) & 0xFF) as u8;
                bytes[i + 2] = ((u >> 16) & 0xFF) as u8;
            } else {
                bytes[i..i + 2].copy_from_slice(&(s as i16).to_le_bytes());
            }
            i += nbytes;
        }
        std::fs::write(out, &bytes)
    }
} // impl WavInfo

#[cfg(test)]
mod tests {
    use super::*;

    fn make_wav(samples: &[i32], channels: u16, rate: u32) -> Vec<u8> {
        let bits = 24u16;
        let nbytes = 3usize;
        let data_len = samples.len() * nbytes;
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
        v.extend_from_slice(b"WAVE");
        v.extend_from_slice(b"fmt ");
        v.extend_from_slice(&16u32.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&channels.to_le_bytes());
        v.extend_from_slice(&rate.to_le_bytes());
        v.extend_from_slice(&(rate * channels as u32 * nbytes as u32).to_le_bytes());
        v.extend_from_slice(&(channels * nbytes as u16).to_le_bytes());
        v.extend_from_slice(&bits.to_le_bytes());
        v.extend_from_slice(b"data");
        v.extend_from_slice(&(data_len as u32).to_le_bytes());
        for s in samples {
            let b = s.to_le_bytes();
            v.extend_from_slice(&b[0..3]);
        }
        v
    }

    #[test]
    fn burst_length_is_not_file_length() {
        // 1 s 静音 + 2 s 满幅 + 3 s 静音 = 6 s 文件，但最长连续只有 2 s
        let rate = 8000u32;
        let mut s = vec![0i32; rate as usize];
        s.extend(std::iter::repeat_n(4_000_000i32, 2 * rate as usize));
        s.extend(std::iter::repeat_n(0i32, 3 * rate as usize));
        let bytes = make_wav(&s, 1, rate);
        let p = std::env::temp_dir().join("khaen_sound_burst.wav");
        std::fs::write(&p, &bytes).unwrap();
        let w = read(&p).unwrap();
        assert!((w.duration_s() - 6.0).abs() < 0.01, "文件时长应约 6 s");
        let run = w.longest_run_s(0.02, 0.01);
        assert!((run - 2.0).abs() < 0.01, "最长连续应为 2 s，实际 {run}");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn continuous_long_tone_is_detected() {
        let rate = 8000u32;
        let s = vec![4_000_000i32; 15 * rate as usize];
        let bytes = make_wav(&s, 1, rate);
        let p = std::env::temp_dir().join("khaen_sound_long.wav");
        std::fs::write(&p, &bytes).unwrap();
        let w = read(&p).unwrap();
        assert!(w.longest_run_s(0.02, 0.01) > 14.9);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn sine_is_not_chopped_into_half_periods() {
        // 50 Hz 正弦连续 5 s：瞬时判据只会在过零点断开，量出约 10 ms；
        // 块 RMS 包络必须量出整段 5 s。
        let rate = 48000u32;
        let n = 5 * rate as usize;
        let s: Vec<i32> = (0..n)
            .map(|i| {
                let ph = 2.0 * std::f64::consts::PI * 50.0 * (i as f64) / (rate as f64);
                (0.9 * ph.sin() * 8_388_607.0) as i32
            })
            .collect();
        let bytes = make_wav(&s, 1, rate);
        let p = std::env::temp_dir().join("khaen_sound_sine.wav");
        std::fs::write(&p, &bytes).unwrap();
        let w = read(&p).unwrap();
        let run = w.longest_run_s(0.02, 0.01);
        assert!((run - 5.0).abs() < 0.05, "应为 5 s，实际 {run}");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn quiet_file_still_counts_as_audible() {
        // −52 dBFS 正弦：绝对门限（0.01 ≈ −37 dBFS）会判成静音——这正是 2026-12-12
        // 发现的绕过口子（加衰减后的文件 run_s = 0，连续时长与配额一起失效）。
        // 相对门限必须照样量出全长。
        let rate = 48_000u32;
        let amp = 8_388_607.0 * 10f64.powf(-52.0 / 20.0);
        let s: Vec<i32> = (0..rate * 3)
            .map(|i| {
                (amp * (2.0 * std::f64::consts::PI * 50.0 * i as f64 / rate as f64).sin()) as i32
            })
            .collect();
        let p = std::env::temp_dir().join("khaen_sound_quiet.wav");
        std::fs::write(&p, make_wav(&s, 1, rate)).unwrap();
        let w = read(&p).unwrap();
        assert_eq!(w.longest_run_s(0.02, 0.01), 0.0, "绝对门限本应判成静音");
        let rel = w.longest_run_s_rel(0.02, -40.0);
        assert!((rel - 3.0).abs() < 0.05, "相对门限必须量出 3 s，实际 {rel}");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn gain_scaling_is_exact() {
        let rate = 48_000u32;
        let s = vec![8_000_000i32; 480];
        let p = std::env::temp_dir().join("khaen_sound_gain_in.wav");
        std::fs::write(&p, make_wav(&s, 1, rate)).unwrap();
        let w = read(&p).unwrap();
        let q = std::env::temp_dir().join("khaen_sound_gain_out.wav");
        w.write_with_gain(&q, -20.0).unwrap();
        let back = read(&q).unwrap();
        let d = 20.0 * ((back.peak_abs() / w.peak_abs()) as f64).log10();
        assert!((d + 20.0).abs() < 0.01, "应衰减 20 dB，实际 {d:.3}");
        // +20 dB 会撞顶：必须夹住，不能回绕成负峰
        w.write_with_gain(&q, 20.0).unwrap();
        let back = read(&q).unwrap();
        assert!(back.peak_abs() <= 1.0 && back.peak_abs() > 0.9);
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(&q);
    }

    /// 测量段口径必须只量那一段：前导更响时，全文件峰值不能用来说测量段电平。
    #[test]
    fn segment_peak_ignores_a_louder_preamble() {
        // 1 s 前导 0.5（−6 dBFS）+ 2 s 测量段 0.05（−26 dBFS）：两者差 20 dB。
        let rate = 48_000u32;
        let mut s = vec![4_194_304i32; rate as usize]; // 0.5 满量程
        let seg = 419_430i32; // 0.05 满量程
        s.extend(std::iter::repeat_n(seg, 2 * rate as usize));
        let p = std::env::temp_dir().join("khaen_sound_segment.wav");
        std::fs::write(&p, make_wav(&s, 1, rate)).unwrap();
        let w = read(&p).unwrap();
        let full = 20.0 * (w.peak_abs() as f64).log10();
        let segpk = 20.0 * (w.peak_run(1.0, 2.0) as f64).log10();
        assert!(
            (full + 6.02).abs() < 0.05,
            "全文件峰值应 −6 dBFS，实际 {full:.2}"
        );
        assert!(
            (segpk + 26.02).abs() < 0.05,
            "测量段峰值应 −26 dBFS，实际 {segpk:.2}"
        );
        assert!(
            (full - segpk - 20.0).abs() < 0.1,
            "口径差应约 20 dB，实际 {:.2}",
            full - segpk
        );
        // 窗口越界必须夹住，既不能 panic 也不能拿别的段充数。
        assert_eq!(w.peak_run(10.0, 1.0), 0.0, "窗在文件之外应返回 0");
        assert_eq!(w.peak_run(0.0, 0.0), 0.0, "零长窗应返回 0");
        assert!(
            (w.peak_run(2.0, 5.0) as f64 - 419_430.0 / 8_388_608.0).abs() < 1e-6,
            "窗尾越界只截到文件末尾"
        );
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn negative_samples_count_too() {
        let rate = 8000u32;
        let s = vec![-4_000_000i32; rate as usize];
        let bytes = make_wav(&s, 1, rate);
        let p = std::env::temp_dir().join("khaen_sound_neg.wav");
        std::fs::write(&p, &bytes).unwrap();
        let w = read(&p).unwrap();
        assert!((w.longest_run_s(0.02, 0.01) - 1.0).abs() < 0.01);
        let _ = std::fs::remove_file(&p);
    }
}
