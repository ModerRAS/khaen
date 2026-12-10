//! 低音炮唤醒阶段（wake-up prelude）。
//!
//! # 为什么需要（实测，不是推测）
//!
//! ch7（低音炮）在静默一段时间之后，头 8 秒**不响应**：功放/低音炮自身有待机唤醒或静音检测，
//! 前奏不足时录到的是静音。
//!
//! 后果不是「报错」，而是**静音被当成测量结果**：
//! 峰值低、SNR 崩，但延迟与模态 EQ 仍然会照算——算出来的是一个静音通道的到达时间，
//! 而且全程没有任何一处会喊「这只喇叭根本没响」。这正是本项目反复踩的那类错误：
//! 错的数据看起来正常。所以唤醒必须**显式执行、显式记录、显式报告有没有响应**。
//!
//! # 为什么不是「多测一遍」
//!
//! 备选：直接重复正式扫频两遍，取第二遍。否决——第一遍的 8 秒本来就在测静音，
//! 等于用一次完整测量去换一次唤醒，声音预算翻倍且结论不可信；而且低频前奏的能量集中在
//! 低音炮的通带内，比宽带扫频更有效地把炮叫醒。
//!
//! # 声音规矩
//!
//! 单次连续发声 <= 10 s（khaen-sound 硬闸门），默认 8 s；唤醒与随后的正式测量之间
//! 必须留静音间隔（由 `GapKeeper` 的 min_gap 强制），**不得连续叠加**。

use crate::plan::Gates;

/// 唤醒阶段的配置。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WakeupConfig {
    /// 是否执行唤醒阶段。
    pub enabled: bool,
    /// 低频前奏时长（秒）。默认 8.0——实测 ch7 需要这么久才响应。
    pub seconds: f64,
    /// 前奏扫频下界（Hz）。25 Hz 是协议文档实测有效的频带下沿。
    pub f_lo_hz: f64,
    /// 前奏扫频上界（Hz）。90 Hz 是实测有效的频带上沿。
    pub f_hi_hz: f64,
    /// 前奏幅度（dBFS 峰值）。
    ///
    /// **不得高于测量扫频幅度**（`run()` 会在启动前拒掉更高的值）。
    /// 理由：前奏是 **8 s 持续低频**，是整个流程里最容易扰邻的一段；
    /// 低音炮的唤醒只需要「有能量」，不需要「更响」，把它做成最响的信号是纯粹的风险，
    /// 没有对应的收益。`main` 会把这里的值直接对齐到本次的 `--sweep` 幅度。
    pub amp_db: f64,
    /// 前奏淡入淡出（秒），防止起止爆音。
    pub fade_s: f64,
    /// 播放前预录（秒），与正式测量一致，便于定位发声起点。
    pub lead_s: f64,
    /// 播放后继续录（秒）。
    pub tail_s: f64,
}

impl Default for WakeupConfig {
    fn default() -> WakeupConfig {
        WakeupConfig {
            enabled: true,
            seconds: 8.0,
            f_lo_hz: 25.0,
            f_hi_hz: 90.0,
            // 与 SweepSpec 的默认幅度一致（-24 dBFS）；不得更高，见字段文档。
            amp_db: -24.0,
            fade_s: 0.05,
            lead_s: 1.5,
            tail_s: 0.5,
        }
    }
}

impl WakeupConfig {
    /// 前奏时长。
    pub fn burst_s(&self) -> f64 {
        self.seconds
    }

    /// 录音总长（lead + 前奏 + tail）。
    pub fn capture_s(&self) -> f64 {
        self.lead_s + self.seconds + self.tail_s
    }

    /// 自检：时长必须是正数且不超过单次发声上限。
    pub fn check(&self, max_burst_s: f64) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }
        if !(self.seconds.is_finite() && self.seconds > 0.0) {
            return Err(format!("唤醒时长 {} s 非法", self.seconds));
        }
        if self.seconds > max_burst_s + 1e-9 {
            return Err(format!(
                "唤醒时长 {:.2} s 超过单次发声上限 {:.2} s —— 拒绝启动",
                self.seconds, max_burst_s
            ));
        }
        if !(self.f_lo_hz.is_finite() && self.f_lo_hz > 0.0 && self.f_hi_hz > self.f_lo_hz) {
            return Err(format!(
                "唤醒扫频 {} -> {} Hz 非法",
                self.f_lo_hz, self.f_hi_hz
            ));
        }
        Ok(())
    }
}

/// 生成低频前奏（对数扫频，20 -> 120 Hz，带淡入淡出）。
///
/// 用扫频而不是单频：单频可能正好落在房间零点或喇叭的非线性段上，
/// 扫频在整个低频带都有能量，把炮叫醒更稳。
pub fn prelude_samples(config: &WakeupConfig, sample_rate: f64) -> Vec<f64> {
    let total = (config.seconds * sample_rate).round().max(1.0) as usize;
    let peak = 10f64.powf(config.amp_db / 20.0);
    let ratio = config.f_hi_hz / config.f_lo_hz;
    let k = 2.0 * std::f64::consts::PI * config.f_lo_hz * config.seconds / ratio.ln();
    let fade = (config.fade_s * sample_rate).round().max(1.0) as usize;
    let mut out = Vec::with_capacity(total);
    for index in 0..total {
        let t = index as f64 / sample_rate;
        let phase = k * (ratio.powf(t / config.seconds) - 1.0);
        let mut value = phase.sin();
        // 淡入淡出：不做窗会在起止处砸出两个爆音，低频尤其明显。
        if index < fade {
            value *= index as f64 / fade as f64;
        }
        let tail_index = total.saturating_sub(index);
        if tail_index <= fade {
            value *= tail_index as f64 / fade as f64;
        }
        out.push(value * peak);
    }
    out
}

/// 第一遍越过阈值的样本下标（相对 `from`）。
///
/// 阈值取 `max(noise_rms * 4, 1e-4)`：**相对噪声地板**而不是绝对幅度，
/// 否则换一套增益就有意义的阈值立刻失效。
pub fn first_response_index(samples: &[f64], from: usize, threshold: f64) -> Option<usize> {
    samples
        .iter()
        .skip(from)
        .position(|value| value.abs() > threshold)
}

/// 噪声地板（RMS）。取发声前的一段，避开 lead 末尾。
pub fn noise_rms(samples: &[f64], gates: &Gates, lead_s: f64) -> f64 {
    let window = crate::gates::noise_window(lead_s, gates, samples.len());
    if window == 0 {
        return 0.0;
    }
    let sum: f64 = samples[..window].iter().map(|v| v * v).sum();
    (sum / window as f64).sqrt()
}

/// 单路采集的唤醒判定结果。
#[derive(Clone, Debug, PartialEq)]
pub struct WakeupStream {
    /// 采集流名。
    pub stream: String,
    /// 麦克风名。
    pub mic: String,
    /// 是否检测到响应。
    pub responded: bool,
    /// 从发声起点算起的启动时间（毫秒；未响应时 None）。
    pub startup_ms: Option<f64>,
    /// 发声窗内峰值。
    pub peak: f64,
    /// 发声前噪声地板（RMS）。
    pub noise_rms: f64,
}

/// 一只喇叭的唤醒阶段结果。
#[derive(Clone, Debug, PartialEq)]
pub struct WakeupOutcome {
    /// 喇叭名。
    pub speaker: String,
    /// 播放通道。
    pub channel: usize,
    /// 是否真的执行了（false = 未开启/被跳过）。
    pub executed: bool,
    /// 请求的前奏时长（秒）。
    pub requested_s: f64,
    /// 实际计划发声时长（秒；计入可听总量）。
    pub audible_s: f64,
    /// 各路采集的判定。
    pub streams: Vec<WakeupStream>,
}

impl WakeupOutcome {
    /// 未执行时的占位（产物里要写明「未执行」，不能默默没有这一项）。
    pub fn skipped(speaker: &str, channel: usize, requested_s: f64) -> WakeupOutcome {
        WakeupOutcome {
            speaker: speaker.to_string(),
            channel,
            executed: false,
            requested_s,
            audible_s: 0.0,
            streams: Vec::new(),
        }
    }

    /// 是否所有路都响应了。
    pub fn responded(&self) -> bool {
        self.executed && !self.streams.is_empty() && self.streams.iter().all(|s| s.responded)
    }

    /// 最慢的启动时间（毫秒）。
    pub fn slowest_startup_ms(&self) -> Option<f64> {
        self.streams
            .iter()
            .filter_map(|stream| stream.startup_ms)
            .fold(None, |acc: Option<f64>, value| {
                Some(match acc {
                    Some(current) if current >= value => current,
                    _ => value,
                })
            })
    }
}

/// 判定一路采集有没有被唤醒，并给出实测启动时间。
///
/// `lead_s` 是发声起点之前预录的秒数——启动时间是**相对发声起点**算的，
/// 不是相对录音开头，否则换一个 lead 就换一个数。
pub fn analyze_stream(
    stream: &str,
    mic: &str,
    samples: &[f64],
    config: &WakeupConfig,
    gates: &Gates,
    sample_rate: f64,
) -> WakeupStream {
    let noise = noise_rms(samples, gates, config.lead_s);
    let threshold = (noise * 4.0).max(1e-4);
    let start = (config.lead_s * sample_rate).round().max(0.0) as usize;
    let stop = ((config.lead_s + config.seconds) * sample_rate).round() as usize;
    let stop = stop.min(samples.len());
    let window = if start < stop {
        &samples[start..stop]
    } else {
        &[]
    };
    let peak = window.iter().fold(0.0f64, |acc, v| acc.max(v.abs()));
    let startup_ms = first_response_index(window, 0, threshold)
        .map(|offset| offset as f64 / sample_rate * 1000.0);
    WakeupStream {
        stream: stream.to_string(),
        mic: mic.to_string(),
        responded: startup_ms.is_some(),
        startup_ms,
        peak,
        noise_rms: noise,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f64 = 48_000.0;

    #[test]
    fn prelude_length_and_peak_follow_the_config() {
        let config = WakeupConfig::default();
        let samples = prelude_samples(&config, SR);
        assert_eq!(samples.len(), (config.seconds * SR) as usize);
        let peak = samples.iter().fold(0.0f64, |acc, v| acc.max(v.abs()));
        let expected = 10f64.powf(config.amp_db / 20.0);
        assert!(
            (peak - expected).abs() < 0.02,
            "峰值 {peak} 应接近 {expected}"
        );
    }

    #[test]
    fn prelude_fades_in_and_out_so_it_does_not_click() {
        // 低频起止的爆音比高频更明显；淡入淡出是硬要求。
        let config = WakeupConfig::default();
        let samples = prelude_samples(&config, SR);
        assert!(
            samples[0].abs() < 1e-12,
            "首样本必须为 0，实际 {}",
            samples[0]
        );
        assert!(
            samples[samples.len() - 1].abs() < 1e-3,
            "尾样本应接近 0，实际 {}",
            samples[samples.len() - 1]
        );
    }

    #[test]
    fn first_response_index_reports_the_offset_it_scans_from() {
        let samples = vec![0.0, 0.0, 0.5, 0.0];
        assert_eq!(first_response_index(&samples, 0, 0.1), Some(2));
        assert_eq!(first_response_index(&samples, 1, 0.1), Some(1));
        assert_eq!(first_response_index(&samples, 3, 0.1), None);
    }

    #[test]
    fn startup_is_measured_from_the_sound_start_not_the_recording_start() {
        // lead 1.5 s 静音 -> 再静 2.0 s -> 音起来：启动时间必须是 2000 ms。
        let config = WakeupConfig::default();
        let total = (config.capture_s() * SR) as usize;
        let sound_start = ((config.lead_s + 2.0) * SR) as usize;
        let mut samples = vec![1e-5; total];
        for (index, value) in samples.iter_mut().enumerate().skip(sound_start) {
            let t = (index - sound_start) as f64 / SR;
            *value = (2.0 * std::f64::consts::PI * 45.0 * t).sin() * 0.1;
        }

        let gates = Gates::default();
        let judged = analyze_stream("u18", "umik1", &samples, &config, &gates, SR);
        assert!(judged.responded, "{judged:?}");
        let startup = judged.startup_ms.expect("startup");
        assert!(
            (startup - 2000.0).abs() < 1.0,
            "启动 {startup} ms 应约 2000 ms"
        );
    }

    #[test]
    fn silence_is_reported_as_no_response() {
        // 这正是要修的那件事：静音必须被标成「没响应」，而不是被当成一次正常测量。
        let config = WakeupConfig::default();
        let total = (config.capture_s() * SR) as usize;
        let samples = vec![1e-6; total];
        let gates = Gates::default();
        let judged = analyze_stream("u18", "umik1", &samples, &config, &gates, SR);
        assert!(!judged.responded, "{judged:?}");
        assert!(judged.startup_ms.is_none(), "{judged:?}");
    }

    #[test]
    fn a_prelude_longer_than_the_burst_limit_is_refused() {
        // khaen-sound 的硬闸门是单次 10 s；超过就不许启动，不能"试一下再说"。
        let config = WakeupConfig {
            seconds: 12.0,
            ..WakeupConfig::default()
        };
        let error = config.check(10.0).expect_err("超过上限必须被拒");
        assert!(error.contains("上限"), "{error}");
    }

    #[test]
    fn a_skipped_wakeup_says_it_did_not_run() {
        let outcome = WakeupOutcome::skipped("ch7", 7, 8.0);
        assert!(!outcome.executed);
        assert!(!outcome.responded(), "未执行不能算作已响应");
        assert_eq!(outcome.audible_s, 0.0);
        assert!(outcome.slowest_startup_ms().is_none());
    }

    #[test]
    fn slowest_startup_picks_the_last_mic_to_respond() {
        let outcome = WakeupOutcome {
            speaker: "ch7".to_string(),
            channel: 7,
            executed: true,
            requested_s: 8.0,
            audible_s: 8.0,
            streams: vec![
                WakeupStream {
                    stream: "a".to_string(),
                    mic: "m1".to_string(),
                    responded: true,
                    startup_ms: Some(120.0),
                    peak: 0.3,
                    noise_rms: 1e-4,
                },
                WakeupStream {
                    stream: "b".to_string(),
                    mic: "m2".to_string(),
                    responded: true,
                    startup_ms: Some(640.0),
                    peak: 0.2,
                    noise_rms: 1e-4,
                },
            ],
        };
        assert!(outcome.responded());
        assert_eq!(outcome.slowest_startup_ms(), Some(640.0));
    }
}
