//! 单组分析 + 四条门禁判定（纯计算，不碰设备、不写文件）。
//!
//! 移植自 run_p5.py 的 analyze_group / gate_group（行 309-341）。
//!
//! 分工：反卷积本体在 khaen-calibration（deconvolve_spectrum + irfft），这里只做
//! 「取哪一段、算哪些指标、四条门限怎么判」。门限口径（任务书）：
//! 1) capture_peak >= peak_min（默认 0.05，"疑似无声/MOTU 全零"）
//! 2) snr_db >= snr_min（默认 30 dB；历史实测只有 15..33 dB）
//! 3) IR 峰位落在 [lead + lo_ms, lead + hi_ms]（默认 [-2, +60] ms）
//! 4) 无削波（|sample| >= clip_abs 的样本数为 0）
//!
//! 判定符号与 Python 逐字一致：**等号算通过**（Python 用的是 < 与 >）。
//! 这一条必须写测试盯住：把等号判成失败会让边缘组整批误杀，反过来会放过死通道。

use std::fmt::Write as _;

use khaen_calibration::deconvolve::deconvolve_spectrum;
use khaen_calibration::microfft::{irfft, C64};

use crate::plan::{Gates, FS, TIKHONOV};

/// 分析失败原因（数据本身不可用，不是门禁不通过）。
#[derive(Clone, Debug, PartialEq)]
pub enum AnalyzeError {
    /// 采集为空
    EmptyCapture,
    /// 参考扫频为空
    EmptyReference,
    /// 参考扫频比变换长度还长
    ReferenceTooLong {
        /// 参考长度
        reference: usize,
        /// 变换长度
        nfft: usize,
    },
    /// 变换长度不是 2 的幂
    NfftNotPowerOfTwo {
        /// 变换长度
        nfft: usize,
    },
}

impl std::fmt::Display for AnalyzeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AnalyzeError::EmptyCapture => write!(f, "empty_capture"),
            AnalyzeError::EmptyReference => write!(f, "empty_reference"),
            AnalyzeError::ReferenceTooLong { reference, nfft } => {
                write!(f, "参考扫频 {reference} 点超过变换长度 {nfft}")
            }
            AnalyzeError::NfftNotPowerOfTwo { nfft } => {
                write!(f, "变换长度 {nfft} 不是 2 的幂")
            }
        }
    }
}

impl std::error::Error for AnalyzeError {}

/// 一组（某只麦的一路采集）的分析结果。ir/spectrum 由调用方决定是否保留。
#[derive(Clone, Debug, PartialEq)]
pub struct GroupMetrics {
    /// 冲激响应（长度 nfft；峰值索引在其内部）
    pub ir: Vec<f64>,
    /// 传递函数谱（nfft/2+1 点）
    pub spectrum: Vec<C64>,
    /// |ir| 的峰位
    pub peak_idx: usize,
    /// |ir| 的峰值
    pub peak_ir: f64,
    /// 播放前静音窗的 RMS
    pub noise_rms: f64,
    /// SNR（dB，相对峰值与噪声）
    pub snr_db: f64,
    /// 采集绝对峰值
    pub cap_peak: f64,
    /// 削波样本数
    pub clipped: usize,
}

/// 一条门禁不通过的理由。
#[derive(Clone, Debug, PartialEq)]
pub enum GateFailure {
    /// 采集峰值太小
    CapturePeak {
        /// 实测
        value: f64,
        /// 门限
        min: f64,
    },
    /// SNR 太低
    Snr {
        /// 实测
        value: f64,
        /// 门限
        min: f64,
    },
    /// IR 峰位不在预期窗
    PeakPosition {
        /// 峰位样本
        index: i64,
        /// 窗下界
        lo: i64,
        /// 窗上界
        hi: i64,
    },
    /// 有削波样本
    Clipped {
        /// 削波样本数
        count: usize,
    },
    /// 本组播放/采集整体失败（传输层失败，不是指标不达标）
    BurstFailed {
        /// 失败原因
        message: String,
    },
    /// 采集为空（文件缺失/零长度）
    EmptyCapture,
    /// 采集电平贴着噪声地板：这只喇叭很可能**根本没响**。
    ///
    /// 与 [`GateFailure::CapturePeak`] 的分工：那条用**绝对**门限（峰值 < peak_min），
    /// 这条用**相对**噪声地板（峰值 <= k × 噪声 RMS）。换一套增益/前端之后绝对门限会失效，
    /// 相对判定仍然成立。
    ///
    /// 为什么必须有这条：低音炮没被叫醒时测到的是静音，而绝对门限可能刚好漏过；
    /// 那样延迟与模态 EQ 会照常按静音算出来，**且不报错**——这是唯一会真正害人的情况。
    /// 命中即表示**该喇叭数据不可信**，不得当成正常测量参与后续计算。
    AtNoiseFloor {
        /// 采集峰值
        cap_peak: f64,
        /// 噪声地板（RMS）
        noise_rms: f64,
    },
}

impl std::fmt::Display for GateFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GateFailure::CapturePeak { value, min } => {
                write!(
                    f,
                    "capture_peak {value:.4} < {min:.3}（疑似无声/MOTU 全零）"
                )
            }
            GateFailure::Snr { value, min } => write!(f, "SNR {value:.1} dB < {min:.1} dB"),
            GateFailure::AtNoiseFloor {
                cap_peak,
                noise_rms,
            } => write!(
                f,
                "采集峰值 {cap_peak:.5} 仅 {:.1}× 噪声地板 {noise_rms:.5}（疑似该喇叭未响/低音炮未唤醒，数据不可信）",
                cap_peak / noise_rms
            ),
            GateFailure::PeakPosition { index, lo, hi } => {
                write!(f, "IR 峰位 {index} 不在预期窗 [{lo}, {hi}]")
            }
            GateFailure::Clipped { count } => write!(f, "削波样本 {count} 个"),
            GateFailure::BurstFailed { message } => write!(f, "burst_failed: {message}"),
            GateFailure::EmptyCapture => write!(f, "empty_capture"),
        }
    }
}

/// 预期峰位窗（样本，相对整段采集）。与 Python 的 int() 一致：向零截断。
pub fn peak_window(lead_s: f64, gates: &Gates) -> (i64, i64) {
    let lead_samples = lead_s * FS;
    let lo = (lead_samples + gates.peak_pos_lo_ms * 1e-3 * FS) as i64;
    let hi = (lead_samples + gates.peak_pos_hi_ms * 1e-3 * FS) as i64;
    (lo, hi)
}

/// 噪声估计窗长度（样本）：min(noise_sec, max(0.2, lead*0.8)) * FS，再夹到 [1, len]。
pub fn noise_window(lead_s: f64, gates: &Gates, capture_len: usize) -> usize {
    let seconds = gates.noise_sec.min((lead_s * 0.8).max(0.2));
    let samples = (seconds * FS) as usize;
    samples.clamp(1, capture_len.max(1))
}

/// 对一只麦的一路采集做反卷积 + 指标计算（不做判定）。
pub fn analyze_capture(
    capture: &[f64],
    reference: &[f64],
    lead_s: f64,
    gates: &Gates,
    nfft: usize,
) -> Result<GroupMetrics, AnalyzeError> {
    if capture.is_empty() {
        return Err(AnalyzeError::EmptyCapture);
    }
    if reference.is_empty() {
        return Err(AnalyzeError::EmptyReference);
    }
    if !nfft.is_power_of_two() {
        return Err(AnalyzeError::NfftNotPowerOfTwo { nfft });
    }
    if reference.len() > nfft {
        return Err(AnalyzeError::ReferenceTooLong {
            reference: reference.len(),
            nfft,
        });
    }
    let segment = if capture.len() >= nfft {
        &capture[..nfft]
    } else {
        capture
    };
    // 反卷积本体走 khaen-calibration（与参考实现同一份实现），这里只决定 nfft 与正则。
    let spectrum = deconvolve_spectrum(segment, reference, nfft, TIKHONOV);
    let ir = irfft(&spectrum, nfft);

    let mut peak_idx = 0usize;
    let mut peak_ir = 0.0f64;
    for (index, value) in ir.iter().enumerate() {
        let magnitude = value.abs();
        // 严格大于：与 numpy.argmax 的「首个最大值」一致
        if magnitude > peak_ir {
            peak_ir = magnitude;
            peak_idx = index;
        }
    }

    let window = noise_window(lead_s, gates, capture.len());
    let mut energy = 0.0f64;
    for value in &capture[..window] {
        energy += value * value;
    }
    let noise_rms = (energy / window as f64).sqrt();
    let snr_db = 20.0 * (peak_ir.max(1e-12) / noise_rms.max(1e-12)).log10();

    let mut cap_peak = 0.0f64;
    let mut clipped = 0usize;
    for value in capture {
        let magnitude = value.abs();
        if magnitude > cap_peak {
            cap_peak = magnitude;
        }
        if magnitude >= gates.clip_abs {
            clipped += 1;
        }
    }

    Ok(GroupMetrics {
        ir,
        spectrum,
        peak_idx,
        peak_ir,
        noise_rms,
        snr_db,
        cap_peak,
        clipped,
    })
}

/// 四条门禁判定，返回全部不通过的理由（空 = 通过）。
pub fn judge(metrics: &GroupMetrics, lead_s: f64, gates: &Gates) -> Vec<GateFailure> {
    let mut reasons = Vec::new();
    if metrics.cap_peak < gates.peak_min {
        reasons.push(GateFailure::CapturePeak {
            value: metrics.cap_peak,
            min: gates.peak_min,
        });
    }
    if metrics.snr_db < gates.snr_min {
        reasons.push(GateFailure::Snr {
            value: metrics.snr_db,
            min: gates.snr_min,
        });
    }
    // 相对判定：峰值贴着噪声地板 = 这只喇叭没响。
    //
    // 绝对门限（peak_min）挡不住的情况：低音炮未被叫醒时，采集里有的是环境噪声，
    // 峰值可能刚好在 peak_min 之上，于是整组"通过"，延迟和模态 EQ 照着静音算。
    // 用「峰值 / 噪声地板」判定与增益无关，是这类静默唯一可靠的识别方式。
    const NOISE_FLOOR_RATIO: f64 = 4.0;
    if metrics.noise_rms > 0.0 && metrics.cap_peak <= metrics.noise_rms * NOISE_FLOOR_RATIO {
        reasons.push(GateFailure::AtNoiseFloor {
            cap_peak: metrics.cap_peak,
            noise_rms: metrics.noise_rms,
        });
    }
    let (lo, hi) = peak_window(lead_s, gates);
    let index = metrics.peak_idx as i64;
    if index < lo || index > hi {
        reasons.push(GateFailure::PeakPosition { index, lo, hi });
    }
    if metrics.clipped > 0 {
        reasons.push(GateFailure::Clipped {
            count: metrics.clipped,
        });
    }
    reasons
}

/// 把理由列表拼成一段（日志/JSON 用）。
pub fn reasons_text(reasons: &[GateFailure]) -> String {
    let mut out = String::new();
    for (index, reason) in reasons.iter().enumerate() {
        if index > 0 {
            out.push_str("; ");
        }
        let _ = write!(out, "{reason}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gates() -> Gates {
        Gates::default()
    }

    /// 合成一条已知峰位的 IR 采集：真值 IR 在 arrive 处有一个尖峰（用于验证反卷积链路）。
    fn capture_with_peak(reference: &[f64], arrive: usize, gain: f64) -> Vec<f64> {
        // 直接把扫频搬运到 arrive 处并缩放：反卷积应还原出 arrive 处的一个冲激。
        let mut capture = vec![0.0f64; reference.len() + arrive + 16];
        for (index, value) in reference.iter().enumerate() {
            capture[arrive + index] += value * gain;
        }
        capture
    }

    #[test]
    fn analyze_recovers_the_delay_of_a_known_impulse() {
        let reference = crate::sweep::SweepSpec {
            f1: 100.0,
            f2: 8_000.0,
            seconds: 0.05,
            fade_s: 0.0,
            amp_db: 0.0,
        }
        .samples_with_rate(48_000.0);
        let arrive = 1_200usize;
        let capture = capture_with_peak(&reference, arrive, 0.25);
        let metrics = analyze_capture(&capture, &reference, 0.0, &gates(), 8_192).expect("analyze");
        // 反卷积是循环的：真实延迟可能落在 nfft - arrive 附近，取两者中较近的一个
        let delta = (metrics.peak_idx as i64 - arrive as i64).abs();
        let wrapped = (metrics.peak_idx as i64 - (8_192 - arrive) as i64).abs();
        assert!(
            delta.min(wrapped) <= 2,
            "peak_idx={} 期望 ~{}（或绕回 {}）",
            metrics.peak_idx,
            arrive,
            8_192 - arrive
        );
        assert!(metrics.peak_ir > 0.05, "峰值 {} 太小", metrics.peak_ir);
    }

    #[test]
    fn silence_is_reported_as_zero_peak_and_terrible_snr() {
        let reference = vec![0.0f64; 64];
        let capture = vec![0.0f64; 4_096];
        let metrics = analyze_capture(&capture, &reference, 1.5, &gates(), 4_096).expect("analyze");
        assert_eq!(metrics.cap_peak, 0.0);
        assert_eq!(metrics.clipped, 0);
        // 峰值与噪声都是 0：Python 里 max(x,1e-12) 同除 -> 20*log10(1) = 0 dB。
        // 这里刻意保持同一行为（不"改良"成 -inf），门禁靠 snr < 30 照旧会拒。
        assert_eq!(metrics.snr_db, 0.0);
        let reasons = judge(&metrics, 1.5, &gates());
        // 全零采集：峰值 + SNR + 峰位三条都必须报
        assert!(reasons
            .iter()
            .any(|reason| matches!(reason, GateFailure::CapturePeak { .. })));
        assert!(reasons
            .iter()
            .any(|reason| matches!(reason, GateFailure::Snr { .. })));
        assert!(reasons
            .iter()
            .any(|reason| matches!(reason, GateFailure::PeakPosition { .. })));
    }

    #[test]
    fn analyze_rejects_unusable_inputs_without_panicking() {
        assert_eq!(
            analyze_capture(&[], &[1.0], 0.0, &gates(), 8),
            Err(AnalyzeError::EmptyCapture)
        );
        assert_eq!(
            analyze_capture(&[1.0], &[], 0.0, &gates(), 8),
            Err(AnalyzeError::EmptyReference)
        );
        assert_eq!(
            analyze_capture(&[1.0], &[1.0], 0.0, &gates(), 9),
            Err(AnalyzeError::NfftNotPowerOfTwo { nfft: 9 })
        );
        assert_eq!(
            analyze_capture(&[1.0], &[1.0; 16], 0.0, &gates(), 8),
            Err(AnalyzeError::ReferenceTooLong {
                reference: 16,
                nfft: 8
            })
        );
    }

    #[test]
    fn peak_window_boundaries_are_inclusive() {
        let gates = gates();
        let (lo, hi) = peak_window(1.5, &gates);
        // lead 1.5 s = 72000 样本；lo = 72000 - 2 ms(=96)，hi = 72000 + 60 ms(=2880)
        assert_eq!(lo, 72_000 - 96);
        assert_eq!(hi, 72_000 + 2_880);

        let metrics = |index: usize| GroupMetrics {
            ir: vec![0.0],
            spectrum: vec![C64::new(0.0, 0.0)],
            peak_idx: index,
            peak_ir: 1.0,
            noise_rms: 1e-6,
            snr_db: 99.0,
            cap_peak: 0.5,
            clipped: 0,
        };
        // 边界：正好等于 lo / hi 通过，差一个样本失败（Python 用 < / >，等号通过）
        assert!(judge(&metrics(lo as usize), 1.5, &gates).is_empty());
        assert!(judge(&metrics(hi as usize), 1.5, &gates).is_empty());
        assert!(!judge(&metrics((lo - 1) as usize), 1.5, &gates).is_empty());
        assert!(!judge(&metrics((hi + 1) as usize), 1.5, &gates).is_empty());
    }

    #[test]
    fn value_gates_use_strict_less_than_so_equality_passes() {
        let gates = gates();
        let base = GroupMetrics {
            ir: vec![0.0],
            spectrum: vec![C64::new(0.0, 0.0)],
            peak_idx: 72_000,
            peak_ir: 1.0,
            noise_rms: 1e-6,
            snr_db: gates.snr_min,
            cap_peak: gates.peak_min,
            clipped: 0,
        };
        // 恰好等于门限 -> 通过（与 Python 的 < 语义一致）
        assert!(judge(&base, 1.5, &gates).is_empty());

        let low_peak = GroupMetrics {
            cap_peak: gates.peak_min - 1e-9,
            ..base.clone()
        };
        let reasons = judge(&low_peak, 1.5, &gates);
        assert_eq!(reasons.len(), 1);
        assert!(matches!(reasons[0], GateFailure::CapturePeak { .. }));
        assert!(format!("{}", reasons[0]).contains("疑似无声/MOTU 全零"));

        let low_snr = GroupMetrics {
            snr_db: gates.snr_min - 1e-9,
            ..base.clone()
        };
        let reasons = judge(&low_snr, 1.5, &gates);
        assert_eq!(reasons.len(), 1);
        assert!(matches!(reasons[0], GateFailure::Snr { .. }));

        // 削波阈值同样是 >= 计数：等于 clip_abs 就算削波
        let clipped = GroupMetrics {
            clipped: 1,
            ..base.clone()
        };
        let reasons = judge(&clipped, 1.5, &gates);
        assert_eq!(reasons.len(), 1);
        assert!(matches!(reasons[0], GateFailure::Clipped { count: 1 }));
    }

    #[test]
    fn clipping_counts_samples_at_or_above_the_threshold() {
        let gates = gates();
        let reference = vec![0.0f64; 16];
        let mut capture = vec![0.0f64; 1_024];
        // 恰好等于阈值 -> 计数；略小 -> 不计数
        capture[10] = gates.clip_abs;
        capture[11] = -gates.clip_abs;
        capture[12] = gates.clip_abs - 1e-6;
        let metrics = analyze_capture(&capture, &reference, 0.0, &gates, 1_024).expect("analyze");
        assert_eq!(metrics.clipped, 2);
    }

    #[test]
    fn multiple_failures_are_all_reported() {
        let gates = gates();
        let bad = GroupMetrics {
            ir: vec![0.0],
            spectrum: vec![C64::new(0.0, 0.0)],
            peak_idx: 5,
            peak_ir: 1.0,
            noise_rms: 1.0,
            snr_db: -3.0,
            cap_peak: 0.0,
            clipped: 7,
        };
        let reasons = judge(&bad, 1.5, &gates);
        // 峰值 0.0 / 噪声地板 1.0：除了绝对门限，相对判定（贴着噪声地板）也会命中。
        assert_eq!(reasons.len(), 5);
        let text = reasons_text(&reasons);
        assert!(text.contains("capture_peak"));
        assert!(text.contains("数据不可信"), "{text}");
        assert!(text.contains("SNR"));
        assert!(text.contains("IR 峰位"));
        assert!(text.contains("削波样本 7 个"));
    }

    #[test]
    fn noise_window_follows_the_python_clamp() {
        // lead 1.5 -> max(0.2, 1.2) = 1.2 -> min(1.25, 1.2) = 1.2 s -> 57600 样本
        assert_eq!(noise_window(1.5, &gates(), 200_000), 57_600);
        // lead 很小 -> 0.2 s 保底
        assert_eq!(noise_window(0.1, &gates(), 200_000), 9_600);
        // 采集比窗还短 -> 夹到采集长度
        assert_eq!(noise_window(1.5, &gates(), 100), 100);
        // 采集为空也至少 1
        assert_eq!(noise_window(1.5, &gates(), 0), 1);
    }
    #[test]
    fn a_level_sitting_on_the_noise_floor_is_flagged_untrustworthy() {
        // 低音炮没被叫醒时测到的是静音：采集峰值贴着噪声地板。
        // 绝对门限（peak_min）可能刚好放它过去，所以必须有相对判定——
        // 否则延迟与模态 EQ 会照着静音算出来，且不报错。
        let gates = gates();
        let metrics = |noise_rms: f64| GroupMetrics {
            ir: vec![0.0],
            spectrum: vec![C64::new(0.0, 0.0)],
            peak_idx: 72_000,
            peak_ir: 1.0,
            noise_rms,
            snr_db: 99.0,   // 即便 SNR 被算成很高，也不该放过静音
            cap_peak: 0.06, // 高于 peak_min(0.05)，绝对门限会放行
            clipped: 0,
        };

        let silent = judge(&metrics(0.02), 1.5, &gates);
        assert!(
            silent
                .iter()
                .any(|reason| matches!(reason, GateFailure::AtNoiseFloor { .. })),
            "{silent:?}"
        );
        assert!(
            reasons_text(&silent).contains("数据不可信"),
            "{}",
            reasons_text(&silent)
        );

        // 同样的绝对电平、但噪声地板低 -> 正常数据，不得被标
        let healthy = judge(&metrics(1e-4), 1.5, &gates);
        assert!(
            healthy
                .iter()
                .all(|reason| !matches!(reason, GateFailure::AtNoiseFloor { .. })),
            "{healthy:?}"
        );
    }
}
