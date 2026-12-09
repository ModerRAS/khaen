//! plant 产物与实测录音的时基一致性检查（**入库门槛**）。
//!
//! # 为什么需要它
//!
//! 2026-12-09 查出两类缺陷，本质相同：**切窗起点没有锚定到真实播放时刻**。
//!
//! - `plant.rs` 早期版本对每只喇叭各自用互相关峰截窗，把喇叭间真实传播延迟整段抹掉；
//! - 12-05 那批数据用写死的 `k0`，单次测量内部完全自洽，但**跨会话比对才发现 ch4 差了 15 ms**。
//!
//! 两类问题的共同点：**错的数字看起来完全正常**，没有任何环节会报错。
//! 所以必须有一个独立于构造过程的一致性检查，把「plant 说每只喇叭什么时候到」
//! 与「真实录音里每只喇叭什么时候到」逐只对齐比一遍。
//!
//! # 判别口径
//!
//! 输入是**相对到达延迟**（每只喇叭相对同一参考的样本偏移），不是绝对时刻——
//! 公共常数在 MIMO 相对设计里会抵消，比它没有意义。
//!
//! 判据：**任一通道的差超过 [`MAX_ERROR_SECONDS`] 即不通过**。
//! 打印的信息必须包含：哪一只、差多少样本、参考录音是哪一份——缺任何一项都不够定位。

use std::fmt;

/// 时基不一致（拒绝入库）。
pub const INCONSISTENT: &str = "E_PLANT_TIME_INCONSISTENT";
/// 输入非法（长度不匹配 / 空 / 非法采样率）。
pub const BAD_INPUT: &str = "E_PLANT_TIME_AUDIT_INPUT";

/// 允许的最大逐通道相对到达误差（秒）。
///
/// 0.5 ms 的来源：MIMO 相位判据要求 200 Hz 处相位误差远小于 45°，即 < 0.62 ms；
/// 入库门槛取 0.5 ms，比判据略紧，避免「刚好卡在线上」的数据混进来。
pub const MAX_ERROR_SECONDS: f64 = 0.0005;

/// 单通道的一次比对结果。
#[derive(Clone, Debug, PartialEq)]
pub struct ChannelDelayError {
    /// 通道下标（与 plant 的 speaker 维一致）。
    pub channel: usize,
    /// plant 认为的相对到达（样本，带符号，负值表示在窗起点之前）。
    pub plant_samples: i64,
    /// 参考录音测出的相对到达（样本）。
    pub reference_samples: i64,
    /// 差值（plant − reference，样本）。
    pub error_samples: i64,
    /// 差值（秒）。
    pub error_seconds: f64,
}

/// 一次时基审计的完整结果。
#[derive(Clone, Debug, PartialEq)]
pub struct PlantTimeAudit {
    /// 参考录音的标识（路径或标签）——**必须能指回是哪一份**，否则没法复查。
    pub reference_label: String,
    /// 逐通道结果，顺序与 plant 的 speaker 维一致。
    pub channels: Vec<ChannelDelayError>,
    /// 最大绝对误差（秒）。
    pub max_abs_error_seconds: f64,
    /// 误差最大的通道下标。
    pub worst_channel: usize,
}

impl PlantTimeAudit {
    /// 是否通过入库门槛。
    pub fn passed(&self) -> bool {
        self.max_abs_error_seconds <= MAX_ERROR_SECONDS
    }

    /// 不通过时返回可直接放进日志 / 报错的信息。
    ///
    /// 刻意包含四项：哪一只、差多少样本、差多少毫秒、参考来自哪份录音。
    pub fn failure_message(&self) -> Option<String> {
        if self.passed() {
            return None;
        }
        let worst = &self.channels[self.worst_channel];
        Some(format!(
            "plant timebase inconsistent: channel {} is off by {} samples ({:.3} ms) against reference {}; allowed {:.3} ms",
            worst.channel,
            worst.error_samples,
            worst.error_seconds * 1000.0,
            self.reference_label,
            MAX_ERROR_SECONDS * 1000.0,
        ))
    }

    /// 人读摘要（逐通道列出差值，便于粘进交接报告）。
    pub fn summary(&self) -> String {
        let mut text = String::new();
        text.push_str(&format!("reference: {}\n", self.reference_label));
        for channel in &self.channels {
            text.push_str(&format!(
                "  ch{}: plant {:>6}  reference {:>6}  diff {:>6} samples ({:+.3} ms)\n",
                channel.channel,
                channel.plant_samples,
                channel.reference_samples,
                channel.error_samples,
                channel.error_seconds * 1000.0,
            ));
        }
        text.push_str(&format!(
            "max |diff| = {:.3} ms (ch{}) -> {}\n",
            self.max_abs_error_seconds * 1000.0,
            self.worst_channel,
            if self.passed() { "PASS" } else { "FAIL" },
        ));
        text
    }
}

/// 审计错误。
#[derive(Clone, Debug, PartialEq)]
pub struct PlantTimeAuditError {
    code: &'static str,
    message: String,
}

impl PlantTimeAuditError {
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

impl fmt::Display for PlantTimeAuditError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for PlantTimeAuditError {}

/// 把 IR 峰位换算成**带符号**的到达样本（处理 `irfft` 的环绕）。
///
/// `peak > nfft/2` 视为负时间：这是 `irfft` 把窗起点之前的响应折到缓冲区末尾的结果。
/// **调用方必须自己把两侧归到同一参考**（都减去各自的最小值），本函数不做归一化。
pub fn wrapped_peak_delays(peaks: &[usize], nfft: usize) -> Vec<i64> {
    let half = (nfft / 2) as i64;
    peaks
        .iter()
        .map(|&peak| {
            let peak = peak as i64;
            if peak > half {
                peak - nfft as i64
            } else {
                peak
            }
        })
        .collect()
}

/// 把一组（带符号的）延迟减去最小值，得到相对到达。
pub fn normalize_to_earliest(delays: &[i64]) -> Vec<i64> {
    match delays.iter().min() {
        Some(&earliest) => delays.iter().map(|delay| delay - earliest).collect(),
        None => Vec::new(),
    }
}

/// 逐通道比对相对到达，判定是否可入库。
///
/// `plant_samples` / `reference_samples` 必须是**已归一到同一参考的相对到达**
/// （用 [`normalize_to_earliest`] 或等价做法）。`sample_rate_hz` 用于把样本差换算成秒。
///
/// `reference_label` 会原样出现在失败信息里，**必须能指回是哪一份参考录音**。
pub fn audit_relative_delays(
    plant_samples: &[i64],
    reference_samples: &[i64],
    sample_rate_hz: f64,
    reference_label: &str,
) -> Result<PlantTimeAudit, PlantTimeAuditError> {
    if plant_samples.is_empty() {
        return Err(PlantTimeAuditError::new(BAD_INPUT, "no channels to audit"));
    }
    if plant_samples.len() != reference_samples.len() {
        return Err(PlantTimeAuditError::new(
            BAD_INPUT,
            format!(
                "channel count mismatch: plant has {} but reference has {}",
                plant_samples.len(),
                reference_samples.len()
            ),
        ));
    }
    if !sample_rate_hz.is_finite() || sample_rate_hz <= 0.0 {
        return Err(PlantTimeAuditError::new(
            BAD_INPUT,
            format!("sample rate {sample_rate_hz} must be finite and > 0"),
        ));
    }
    if reference_label.trim().is_empty() {
        return Err(PlantTimeAuditError::new(
            BAD_INPUT,
            "reference label must not be empty (it is what lets a later reader find the recording)",
        ));
    }

    let mut channels = Vec::with_capacity(plant_samples.len());
    let mut max_abs_error_seconds = 0.0_f64;
    let mut worst_channel = 0_usize;
    for (channel, (&plant, &reference)) in plant_samples
        .iter()
        .zip(reference_samples.iter())
        .enumerate()
    {
        let error_samples = plant - reference;
        let error_seconds = error_samples as f64 / sample_rate_hz;
        let magnitude = error_seconds.abs();
        if magnitude > max_abs_error_seconds {
            max_abs_error_seconds = magnitude;
            worst_channel = channel;
        }
        channels.push(ChannelDelayError {
            channel,
            plant_samples: plant,
            reference_samples: reference,
            error_samples,
            error_seconds,
        });
    }

    Ok(PlantTimeAudit {
        reference_label: reference_label.to_string(),
        channels,
        max_abs_error_seconds,
        worst_channel,
    })
}

/// 审计并在不通过时返回 [`INCONSISTENT`] 错误——**落盘前调用这个**。
pub fn require_consistent(
    plant_samples: &[i64],
    reference_samples: &[i64],
    sample_rate_hz: f64,
    reference_label: &str,
) -> Result<PlantTimeAudit, PlantTimeAuditError> {
    let audit = audit_relative_delays(
        plant_samples,
        reference_samples,
        sample_rate_hz,
        reference_label,
    )?;
    match audit.failure_message() {
        Some(message) => Err(PlantTimeAuditError::new(INCONSISTENT, message)),
        None => Ok(audit),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS: f64 = 48_000.0;

    #[test]
    fn identical_delays_pass() {
        let delays = [223, 209, 36, 0, 57, 40, 78];
        let audit =
            audit_relative_delays(&delays, &delays, FS, "PL4/seq1_umik.raw").expect("audit");
        assert!(audit.passed());
        assert!(audit.failure_message().is_none());
        assert_eq!(audit.max_abs_error_seconds, 0.0);
        assert_eq!(audit.worst_channel, 0);
    }

    #[test]
    fn exactly_half_a_millisecond_passes() {
        // 48 kHz 下 0.5 ms = 24 样本，判据是 <=，所以恰好 24 要通过。
        let plant = [0_i64, 24];
        let reference = [0_i64, 0];
        let audit = audit_relative_delays(&plant, &reference, FS, "ref.raw").expect("audit");
        assert!((audit.max_abs_error_seconds - MAX_ERROR_SECONDS).abs() < 1e-12);
        assert!(audit.passed(), "{}", audit.summary());
    }

    #[test]
    fn one_sample_past_the_threshold_fails() {
        let plant = [0_i64, 25];
        let reference = [0_i64, 0];
        let audit =
            audit_relative_delays(&plant, &reference, FS, "PL4/seq1_umik.raw").expect("audit");
        assert!(!audit.passed());
        assert_eq!(audit.worst_channel, 1);
    }

    #[test]
    fn failure_message_names_channel_samples_ms_and_reference() {
        // 15 ms ≈ 719 样本：正是 12-05 与 12-09 之间 ch4 的差。
        let plant = [219, 205, 40, 0, 51, 33, 70];
        let reference = [210, 200, 37, 0, 770, 41, 82];
        let audit =
            audit_relative_delays(&plant, &reference, FS, "PL4/seq1_umik.raw").expect("audit");
        assert!(!audit.passed());
        assert_eq!(audit.worst_channel, 4);
        let message = audit.failure_message().expect("must fail");
        // 四项必须齐全：通道、样本差、毫秒差、参考来源。
        assert!(message.contains("channel 4"), "{message}");
        assert!(message.contains("-719 samples"), "{message}");
        assert!(message.contains("ms"), "{message}");
        assert!(message.contains("PL4/seq1_umik.raw"), "{message}");
    }

    #[test]
    fn require_consistent_rejects_with_stable_code() {
        let plant = [0_i64, 100];
        let reference = [0_i64, 0];
        let error = require_consistent(&plant, &reference, FS, "ref.raw")
            .expect_err("100 samples is far past the threshold");
        assert_eq!(error.code(), INCONSISTENT);
    }

    #[test]
    fn require_consistent_accepts_within_threshold() {
        let plant = [0_i64, 10];
        let reference = [0_i64, 0];
        assert!(require_consistent(&plant, &reference, FS, "ref.raw").is_ok());
    }

    #[test]
    fn worst_channel_is_the_largest_error_not_the_first() {
        let plant = [0_i64, 30, 5, 200];
        let reference = [0_i64, 0, 0, 0];
        let audit = audit_relative_delays(&plant, &reference, FS, "ref.raw").expect("audit");
        assert_eq!(audit.worst_channel, 3);
        assert_eq!(audit.channels[3].error_samples, 200);
    }

    #[test]
    fn mismatched_or_empty_inputs_are_rejected() {
        assert_eq!(
            audit_relative_delays(&[0, 1], &[0], FS, "ref.raw")
                .expect_err("length mismatch")
                .code(),
            BAD_INPUT
        );
        assert_eq!(
            audit_relative_delays(&[], &[], FS, "ref.raw")
                .expect_err("empty")
                .code(),
            BAD_INPUT
        );
        assert_eq!(
            audit_relative_delays(&[0], &[0], 0.0, "ref.raw")
                .expect_err("bad rate")
                .code(),
            BAD_INPUT
        );
        // 参考标识不许空：空字符串等于「以后无从复查」。
        assert_eq!(
            audit_relative_delays(&[0], &[0], FS, "  ")
                .expect_err("empty label")
                .code(),
            BAD_INPUT
        );
    }

    #[test]
    fn wrapped_peak_delays_handles_the_irfft_wrap() {
        // nfft=1024：峰在 524（>=512）折成负时间，峰在 100 保持正数。
        let peaks = [100_usize, 524, 1023];
        assert_eq!(wrapped_peak_delays(&peaks, 1024), vec![100, -500, -1]);
    }

    #[test]
    fn normalize_to_earliest_makes_the_smallest_zero() {
        assert_eq!(
            normalize_to_earliest(&[-636, -650, -815]),
            vec![179, 165, 0]
        );
        let empty: [i64; 0] = [];
        assert!(normalize_to_earliest(&empty).is_empty());
    }

    #[test]
    fn summary_lists_every_channel_and_the_verdict() {
        let delays = [0_i64, 0];
        let audit = audit_relative_delays(&delays, &delays, FS, "ref.raw").expect("audit");
        let text = audit.summary();
        assert!(text.contains("ch0"), "{text}");
        assert!(text.contains("ch1"), "{text}");
        assert!(text.contains("PASS"), "{text}");
    }
}
