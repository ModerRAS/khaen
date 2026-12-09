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
//!
//! # 跨会话漂移
//!
//! 上面的 [`MAX_ERROR_SECONDS`]（0.5 ms）只能证明「**这一次**测量自洽」；
//! 12-05 → 12-09 的 ch4 差 15 ms 恰恰是**跨会话比对**才暴露的：单次内部完全自洽，
//! 换个会话整条时基就挪了，入库门槛一次都没报过。
//!
//! 所以另有 [`compare_with_baseline`]：拿上一次会话的到达时间指纹（[`SessionFingerprint`]）
//! 与这一次逐通道比，门槛是 [`SESSION_DRIFT_MAX_SECONDS`]（1 ms）。
//! 两个门槛**用途不同、不可混用**：同会话要求相位级一致（同一批录音、同一个时基），
//! 跨会话要经过两次播放 + 两套时钟，0.5 ms 只会把正常抖动误报成漂移。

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

/// 跨会话漂移门槛（秒）。
///
/// 比同会话的 [`MAX_ERROR_SECONDS`]（0.5 ms）宽，两者**不可混用**：
/// 同会话是同一批录音、同一个时基，要求相位级一致；
/// 跨会话要经过两次播放、两次采集、两套时钟，拿 0.5 ms 去判会天天误报。
pub const SESSION_DRIFT_MAX_SECONDS: f64 = 0.001;

/// 一次测量会话的到达时间指纹。
///
/// `measured_at` 由调用方传入——**本模块不看时钟**：判定必须可重放，
/// 同一份数据今天跑和下周跑必须给同一结论。
#[derive(Clone, Debug, PartialEq)]
pub struct SessionFingerprint {
    /// 会话标识（批次 / 日期 / 任务号），用于在报告里指回是哪一次测量。
    pub session_id: String,
    /// 调用方记录的时间戳。本模块只原样保留，不解析、不参与比较。
    pub measured_at: String,
    /// 相对最早通道的到达时间（秒），按 stable 通道序排列。
    pub relative_arrival_seconds: Vec<f64>,
}

/// 与上一基线的比较结论。
#[derive(Clone, Debug, PartialEq)]
pub enum SessionBaseline {
    /// 没有上一份基线可比——**由调用方判定**，本模块的 [`compare_with_baseline`] 不会返回它。
    First,
    /// 每个通道都在门槛内。
    Consistent,
    /// 至少一个通道超出门槛；`channels` 按 `channel` 升序。
    Drifted { channels: Vec<ChannelDrift> },
}

impl SessionBaseline {
    /// 是否判为漂移（`First` 与 `Consistent` 都不是）。
    pub fn is_drifted(&self) -> bool {
        matches!(self, Self::Drifted { .. })
    }

    /// 漂移时返回可直接写进日志/报错的一句话；不漂移返回 `None`。
    ///
    /// 刻意包含三项：哪个通道、两边各是多少、差多少——缺任一项都定位不了。
    pub fn message(&self) -> Option<String> {
        let Self::Drifted { channels } = self else {
            return None;
        };
        let worst = channels
            .iter()
            .max_by(|a, b| a.delta_seconds.total_cmp(&b.delta_seconds))?;
        Some(format!(
            "session drift: {} channel(s) above {:.3} ms; worst is channel {} (baseline {:.6} s, now {:.6} s, delta {:.3} ms)",
            channels.len(),
            SESSION_DRIFT_MAX_SECONDS * 1e3,
            worst.channel,
            worst.baseline_seconds,
            worst.current_seconds,
            worst.delta_seconds * 1e3,
        ))
    }
}

/// 单通道的跨会话漂移量。
#[derive(Clone, Debug, PartialEq)]
pub struct ChannelDrift {
    /// 通道下标（与[`SessionFingerprint`] 的 stable 通道序一致）。
    pub channel: usize,
    /// 基线里的相对到达（秒）。
    pub baseline_seconds: f64,
    /// 本次的相对到达（秒）。
    pub current_seconds: f64,
    /// 绝对差值（秒）：`|current − baseline|`，就是拿去和门槛比的那个数。
    pub delta_seconds: f64,
}

/// 纯函数：把 `current` 与 `baseline` 逐通道比一遍。
///
/// 判据：**任一通道 `|current − baseline|` 严格大于 [`SESSION_DRIFT_MAX_SECONDS`] 即漂移**；
/// 恰好等于门槛**不算**漂移（与 [`PlantTimeAudit::passed`] 的 `<=` 口径一致）。
///
/// **不判断 [`SessionBaseline::First`]**：空基线不会传进来，
/// 「有没有上一份基线」由调用方决定；本函数拿到两份指纹就一定会比。
///
/// 三种输入缺陷返回 `Err`：空指纹、含 NaN/inf、两侧长度不等。
/// 长度不等**不**退化成「只比前 N 个」——截断比较正是让 12-09 那批数据骗过所有检查的写法。
/// 错误消息统一以 [`BAD_INPUT`] 开头，与 [`audit_relative_delays`] 共用错误码命名空间。
pub fn compare_with_baseline(
    baseline: &SessionFingerprint,
    current: &SessionFingerprint,
) -> Result<SessionBaseline, String> {
    let baseline_values = &baseline.relative_arrival_seconds;
    let current_values = &current.relative_arrival_seconds;

    if baseline_values.is_empty() || current_values.is_empty() {
        return Err(format!(
            "{BAD_INPUT}: empty fingerprint (baseline {} has {} channels, current {} has {} channels)",
            baseline.session_id,
            baseline_values.len(),
            current.session_id,
            current_values.len(),
        ));
    }
    if baseline_values.len() != current_values.len() {
        return Err(format!(
            "{BAD_INPUT}: channel count mismatch: baseline {} has {} channels but current {} has {} channels; refusing to compare only the first {} of them",
            baseline.session_id,
            baseline_values.len(),
            current.session_id,
            current_values.len(),
            baseline_values.len().min(current_values.len()),
        ));
    }
    // NaN/inf 必须先挡：NaN 与任何数的比较都是 false，
    // 放过去会被静默判成 Consistent——「测不出来的东西」绝不能算「没漂」。
    for (channel, (&base, &now)) in baseline_values
        .iter()
        .zip(current_values.iter())
        .enumerate()
    {
        if !base.is_finite() || !now.is_finite() {
            return Err(format!(
                "{BAD_INPUT}: channel {channel} is not finite (baseline {base}, current {now})"
            ));
        }
    }

    let mut channels = Vec::new();
    for (channel, (&base, &now)) in baseline_values
        .iter()
        .zip(current_values.iter())
        .enumerate()
    {
        let delta_seconds = (now - base).abs();
        if delta_seconds > SESSION_DRIFT_MAX_SECONDS {
            channels.push(ChannelDrift {
                channel,
                baseline_seconds: base,
                current_seconds: now,
                delta_seconds,
            });
        }
    }

    if channels.is_empty() {
        Ok(SessionBaseline::Consistent)
    } else {
        // 迭代顺序即通道序，所以 channels 天然升序。
        Ok(SessionBaseline::Drifted { channels })
    }
}

/// [`compare_with_baseline`] 的常用入口：没有上一份基线时返回 [`SessionBaseline::First`]。
///
/// 这样 [`SessionBaseline::First`] 由本模块产生，调用方不必自己拼；
/// 且**即使没有基线，本次指纹本身仍会被校验**（空指纹 / NaN 一律 `Err`）——
/// 第一次测量也该是干净的，不能因为是首次就放过。
pub fn compare_against_baseline(
    baseline: Option<&SessionFingerprint>,
    current: &SessionFingerprint,
) -> Result<SessionBaseline, String> {
    if current.relative_arrival_seconds.is_empty() {
        return Err(format!(
            "{BAD_INPUT}: current fingerprint {} has no channels",
            current.session_id
        ));
    }
    if let Some((channel, bad)) = current
        .relative_arrival_seconds
        .iter()
        .enumerate()
        .find(|(_, value)| !value.is_finite())
    {
        return Err(format!(
            "{BAD_INPUT}: current fingerprint channel {channel} is not finite ({bad})"
        ));
    }
    match baseline {
        None => Ok(SessionBaseline::First),
        Some(baseline) => compare_with_baseline(baseline, current),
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

    fn fingerprint(session_id: &str, seconds: &[f64]) -> SessionFingerprint {
        SessionFingerprint {
            session_id: session_id.to_string(),
            measured_at: "2026-12-09T10:30:00+08:00".to_string(),
            relative_arrival_seconds: seconds.to_vec(),
        }
    }

    #[test]
    fn channel_off_by_1_5ms_is_reported_as_drifted() {
        // 7 通道，只把 ch3 往后挪 1.5 ms：超过 1 ms 门槛，但远没到 12-05 那种 15 ms。
        let baseline_seconds = [0.0, 0.0005, 0.0012, 0.0021, 0.0017, 0.0009, 0.0031];
        let mut current_seconds = baseline_seconds;
        current_seconds[3] += 0.0015;
        let baseline = fingerprint("2026-12-08/seq1", &baseline_seconds);
        let current = fingerprint("2026-12-09/seq1", &current_seconds);

        match compare_with_baseline(&baseline, &current).expect("compare") {
            SessionBaseline::Drifted { channels } => {
                assert_eq!(channels.len(), 1, "只该报 ch3: {channels:?}");
                assert_eq!(channels[0].channel, 3);
                assert_eq!(channels[0].baseline_seconds, 0.0021);
                assert!(
                    (channels[0].delta_seconds - 0.0015).abs() < 1e-12,
                    "{:?}",
                    channels[0]
                );
                // delta 是绝对差，且能被两侧反推出来（报告要能自证）。
                assert!(
                    (channels[0].delta_seconds
                        - (channels[0].current_seconds - channels[0].baseline_seconds).abs())
                    .abs()
                        < 1e-12,
                    "{:?}",
                    channels[0]
                );
            }
            other => panic!("expected Drifted, got {other:?}"),
        }
    }

    #[test]
    fn exactly_at_threshold_is_not_drift() {
        // 判据是「严格大于」：恰好 0.001 s 要判 Consistent，与 MAX_ERROR_SECONDS 的 <= 一致。
        let baseline = fingerprint("baseline", &[0.0, 0.0, 0.0]);
        let at_threshold = fingerprint("current", &[0.0, SESSION_DRIFT_MAX_SECONDS, 0.0]);
        assert_eq!(
            compare_with_baseline(&baseline, &at_threshold).expect("compare"),
            SessionBaseline::Consistent
        );
        // 再多一个 ULP 就必须报漂移，用来钉死「不是 >= 被写反了」。
        let just_past = f64::from_bits(SESSION_DRIFT_MAX_SECONDS.to_bits() + 1);
        let past = fingerprint("past", &[0.0, just_past, 0.0]);
        assert!(
            matches!(
                compare_with_baseline(&baseline, &past).expect("compare"),
                SessionBaseline::Drifted { .. }
            ),
            "{just_past} should be past the threshold"
        );
    }

    #[test]
    fn length_mismatch_is_rejected() {
        let seven = fingerprint("7ch", &[0.0; 7]);
        let six = fingerprint("6ch", &[0.0; 6]);
        let message = compare_with_baseline(&seven, &six).expect_err("7 vs 6 must be refused");
        // 两边长度都要写进消息，否则看日志的人不知道是哪种不一致。
        assert!(message.contains('7'), "{message}");
        assert!(message.contains('6'), "{message}");
        // 反向（少比多）同样拒绝：不能只按短的一边截断比较。
        assert!(compare_with_baseline(&six, &seven).is_err());
    }

    #[test]
    fn non_finite_values_are_rejected() {
        let ok_seconds = [0.0, 0.001, 0.002, 0.003, 0.004, 0.005, 0.006];
        let baseline = fingerprint("baseline", &ok_seconds);

        let nan = fingerprint("nan", &[0.0, f64::NAN, 0.002, 0.003, 0.004, 0.005, 0.006]);
        let infinite = fingerprint(
            "inf",
            &[0.0, 0.001, 0.002, f64::INFINITY, 0.004, 0.005, 0.006],
        );
        let negative_inf = fingerprint(
            "neg-inf",
            &[0.0, 0.001, 0.002, 0.003, 0.004, 0.005, f64::NEG_INFINITY],
        );
        for bad in [&nan, &infinite, &negative_inf] {
            let message =
                compare_with_baseline(&baseline, bad).expect_err("NaN/inf must be refused");
            assert!(message.contains("not finite"), "{message}");
        }
        // 基线侧同样要挡：NaN 在左两侧比较都是 false，漏过去会静默判 Consistent。
        assert!(compare_with_baseline(&nan, &baseline).is_err());
        assert!(compare_with_baseline(&infinite, &baseline).is_err());
    }

    #[test]
    fn empty_fingerprint_is_rejected() {
        let empty = fingerprint("empty", &[]);
        let seven = fingerprint("7ch", &[0.0; 7]);
        // 空对非空、非空对空、空对空，全部拒绝——空指纹不是「一致」。
        assert!(compare_with_baseline(&empty, &seven).is_err());
        assert!(compare_with_baseline(&seven, &empty).is_err());
        assert!(compare_with_baseline(&empty, &empty).is_err());
    }
}

#[cfg(test)]
mod session_baseline_entry_tests {
    use super::*;

    fn fp(id: &str, values: &[f64]) -> SessionFingerprint {
        SessionFingerprint {
            session_id: id.to_string(),
            measured_at: "2026-12-10T09:05:00+08:00".to_string(),
            relative_arrival_seconds: values.to_vec(),
        }
    }

    #[test]
    fn no_baseline_yields_first() {
        let current = fp("s2", &[0.0, 0.001, 0.002]);
        let verdict = compare_against_baseline(None, &current).expect("first run");
        assert_eq!(verdict, SessionBaseline::First);
        assert!(!verdict.is_drifted());
        assert!(verdict.message().is_none());
    }

    #[test]
    fn no_baseline_still_rejects_an_unusable_current_fingerprint() {
        // 第一次测量也该是干净的：没有基线不等于可以放过坏数据。
        let empty = compare_against_baseline(None, &fp("s1", &[])).expect_err("empty");
        assert!(empty.contains(BAD_INPUT), "{empty}");
        let nan = compare_against_baseline(None, &fp("s1", &[0.0, f64::NAN])).expect_err("nan");
        assert!(nan.contains(BAD_INPUT), "{nan}");
    }

    #[test]
    fn drift_message_names_channel_and_both_values() {
        let baseline = fp("s1", &[0.0, 0.001, 0.002, 0.003]);
        let current = fp("s2", &[0.0, 0.001, 0.0035, 0.003]);
        let verdict = compare_against_baseline(Some(&baseline), &current).expect("compare");
        assert!(verdict.is_drifted(), "{verdict:?}");
        let message = verdict.message().expect("message");
        assert!(message.contains("channel 2"), "{message}");
        assert!(message.contains("0.002000"), "{message}");
        assert!(message.contains("0.003500"), "{message}");
        assert!(message.contains("1.500 ms"), "{message}");
    }

    #[test]
    fn consistent_verdict_has_no_message() {
        let baseline = fp("s1", &[0.0, 0.001, 0.002]);
        let current = fp("s2", &[0.0, 0.0011, 0.0019]);
        let verdict = compare_against_baseline(Some(&baseline), &current).expect("compare");
        assert_eq!(verdict, SessionBaseline::Consistent);
        assert!(!verdict.is_drifted());
        assert!(verdict.message().is_none());
    }
}
