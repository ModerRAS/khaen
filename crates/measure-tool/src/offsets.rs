//! 多支麦之间的采集流起点偏移估计（纯逻辑，无 IO、无设备）。
//!
//! 移植自 run_p5.py 的 estimate_stream_offsets（行 835-865）。
//!
//! 原理（原注释保留）：三只麦间距 <= 30 cm（空气声程差 <= 0.9 ms = 43 样本），
//! 而 arecord 进程启动时刻差的量级是 10..50 ms。因此对每只麦取「跨所有喇叭的 peak_idx
//! 中位数」，再对基准麦（第 0 只）相减，残差只剩声程差（<=1 ms），做低频相位对齐够用。
//!
//! 为什么单独成模块：这是唯一一处"跨组统计"，写错了不会立刻炸，只会让相位对不齐。
//! 纯函数 + 合成数据即可覆盖，不需要设备。

/// 中位数（与 numpy.median 同口径：偶数个取中间两个的平均）。
pub fn median(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted: Vec<f64> = values.to_vec();
    sorted.sort_by(|left, right| left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal));
    let n = sorted.len();
    if n % 2 == 1 {
        Some(sorted[n / 2])
    } else {
        Some((sorted[n / 2 - 1] + sorted[n / 2]) / 2.0)
    }
}

/// 中位绝对偏差（MAD），乘 1.4826 使其在正态分布下与标准差同量纲。
pub fn mad(values: &[f64], center: f64) -> f64 {
    let deviations: Vec<f64> = values.iter().map(|value| (value - center).abs()).collect();
    median(&deviations).unwrap_or(0.0) * 1.4826
}

/// 一只麦的偏移统计。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MicOffset {
    /// 跨组 peak_idx 中位数（样本）；无有效组时为 None
    pub median_samples: Option<f64>,
    /// 散布（MAD，样本数换算前）
    pub spread_samples: f64,
    /// 散布（毫秒）
    pub spread_ms: f64,
    /// 参与统计的组数
    pub observations: usize,
}

/// 整轮偏移估计结果。
#[derive(Clone, Debug, PartialEq)]
pub struct OffsetEstimate {
    /// 每只麦的统计（下标与 plan.mics 一致）
    pub mics: Vec<MicOffset>,
    /// 相对第 0 只麦的偏移（样本；正 = 该流的直达声出现得更晚）
    pub relative: Vec<i64>,
}

impl OffsetEstimate {
    /// 基准麦下标（固定第 0 只，与 Python 一致）。
    pub const REFERENCE: usize = 0;
}

/// 从每只麦的 peak_idx 观测值估计偏移。
///
/// observations[i] = 第 i 只麦在各 (位置, 喇叭) 组里有效且 peak_idx >= 0 的峰位。
/// 与 Python 的行为逐项一致：无有效组 -> 0；基准麦无有效组 -> 全部 0；
/// 相对偏移用 int() 截断（向零取整），不是四舍五入。
pub fn estimate(observations: &[Vec<f64>], sample_rate: f64) -> OffsetEstimate {
    let mut mics = Vec::with_capacity(observations.len());
    for values in observations {
        match median(values) {
            Some(center) => mics.push(MicOffset {
                median_samples: Some(center),
                spread_samples: mad(values, center),
                spread_ms: mad(values, center) / sample_rate * 1e3,
                observations: values.len(),
            }),
            None => mics.push(MicOffset {
                median_samples: None,
                spread_samples: 0.0,
                spread_ms: 0.0,
                observations: 0,
            }),
        }
    }
    let base = mics
        .get(OffsetEstimate::REFERENCE)
        .and_then(|mic| mic.median_samples);
    let relative = mics
        .iter()
        .map(|mic| match (mic.median_samples, base) {
            (Some(value), Some(base)) => (value - base) as i64,
            _ => 0,
        })
        .collect();
    OffsetEstimate { mics, relative }
}

/// 估计结果的文本形式（对应 Python 的两行日志 + 说明）。
pub fn describe(names: &[String], estimate: &OffsetEstimate) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for (index, mic) in estimate.mics.iter().enumerate() {
        let name = names.get(index).map(String::as_str).unwrap_or("?");
        match mic.median_samples {
            Some(center) => {
                let _ = writeln!(
                    out,
                    "  流偏移估计 {:9} 中位 {:8.1} 样本，散布(MAD) {:5.1} 样本 = {:.2} ms",
                    name, center, mic.spread_samples, mic.spread_ms
                );
            }
            None => {
                let _ = writeln!(out, "  流偏移估计 {:9} 无有效组", name);
            }
        }
    }
    let _ = writeln!(
        out,
        "  说明：三麦间距 <=30 cm（声程差 <=0.9 ms），流偏移估计残差约 +-0.5 ms"
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names() -> Vec<String> {
        vec![
            "UMIK-1".to_string(),
            "MOTU-in1".to_string(),
            "MOTU-in2".to_string(),
        ]
    }

    #[test]
    fn median_matches_numpy_convention() {
        assert_eq!(median(&[]), None);
        assert_eq!(median(&[5.0]), Some(5.0));
        assert_eq!(median(&[3.0, 1.0, 2.0]), Some(2.0));
        // 偶数个：取中间两个平均（不是取其中一个）
        assert_eq!(median(&[1.0, 2.0, 3.0, 4.0]), Some(2.5));
        assert_eq!(median(&[4.0, 1.0]), Some(2.5));
    }

    #[test]
    fn mad_is_scaled_median_absolute_deviation() {
        // 偏差 [0,1,1,0] -> 中位 0.5 -> *1.4826
        let values = [9.0, 10.0, 12.0, 9.0];
        let center = median(&values).expect("median");
        assert!((center - 9.5).abs() < 1e-12);
        let spread = mad(&values, center);
        // 偏差 [0.5, 0.5, 2.5, 0.5] -> 中位 0.5
        assert!((spread - 0.5 * 1.4826).abs() < 1e-12, "spread={spread}");
    }

    #[test]
    fn estimate_recovers_injected_stream_lag() {
        // 合成：umik 峰位 ~72800，motu 两路因 arecord 晚启动 173 样本 -> 峰位早 173
        let umik: Vec<f64> = (0..14).map(|i| 72_800.0 + (i % 5) as f64).collect();
        let motu_in1: Vec<f64> = umik.iter().map(|value| value - 173.0).collect();
        // 第二路再偏 2 样本（模拟两路 MOTU 各自的通道延迟）：中位差 -171
        let motu_in2: Vec<f64> = umik.iter().map(|value| value - 173.0 + 2.0).collect();
        let estimate = estimate(&[umik, motu_in1, motu_in2], crate::plan::FS);
        assert_eq!(estimate.relative, vec![0, -173, -171]);
        assert_eq!(estimate.mics[0].median_samples, Some(72_802.0));
        assert_eq!(estimate.mics[1].observations, 14);
        // 散布是 MAD：umik 的 (i%5) 抖动 -> 约 1 样本量级，换算成 ms 很小
        assert!(estimate.mics[0].spread_ms < 1.0);
    }

    #[test]
    fn mic_without_valid_groups_reports_zero_and_none() {
        let umik: Vec<f64> = vec![72_000.0; 14];
        let estimate = estimate(&[umik, Vec::new(), vec![71_900.0; 14]], crate::plan::FS);
        assert_eq!(estimate.relative, vec![0, 0, -100]);
        assert_eq!(estimate.mics[1].median_samples, None);
        assert_eq!(estimate.mics[1].observations, 0);
        assert_eq!(estimate.mics[1].spread_samples, 0.0);
    }

    #[test]
    fn missing_reference_forces_all_zero() {
        // 基准麦没有有效组时，其它麦也不给相对值（与 Python 的 base is None 分支一致）
        let estimate = estimate(
            &[Vec::new(), vec![71_900.0; 3], vec![71_800.0; 3]],
            crate::plan::FS,
        );
        assert_eq!(estimate.relative, vec![0, 0, 0]);
        assert_eq!(estimate.mics[1].median_samples, Some(71_900.0));
    }

    #[test]
    fn relative_offset_truncates_toward_zero_like_python_int() {
        // 中位差 0.5 -> int() 截断为 0（不是四舍五入成 1）
        let base_mic = vec![100.0, 101.0];
        let late_mic = vec![100.5, 101.5];
        let result = estimate(&[base_mic.clone(), late_mic], crate::plan::FS);
        assert_eq!(result.relative[0], 0);
        assert_eq!(result.relative[1], 0);
        // 差 -0.5 同样截断为 0（向零）
        let early_mic = vec![99.5, 100.5];
        let result = estimate(&[base_mic, early_mic], crate::plan::FS);
        assert_eq!(result.relative[1], 0);
    }

    #[test]
    fn empty_input_is_safe() {
        let estimate = estimate(&[], crate::plan::FS);
        assert!(estimate.mics.is_empty());
        assert!(estimate.relative.is_empty());
        let text = describe(&names(), &estimate);
        assert!(text.contains("说明"));
    }

    #[test]
    fn describe_prints_per_mic_line_and_notes() {
        let estimate = estimate(
            &[vec![72_000.0; 4], vec![71_900.0; 4], vec![71_800.0; 4]],
            crate::plan::FS,
        );
        let text = describe(&names(), &estimate);
        assert!(text.contains("UMIK-1"), "{text}");
        assert!(text.contains("MOTU-in1"), "{text}");
        assert!(text.contains("MOTU-in2"), "{text}");
        assert!(text.contains("说明"), "{text}");
    }
}
