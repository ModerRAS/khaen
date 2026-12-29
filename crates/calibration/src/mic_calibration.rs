//! 麦克风校准曲线与 dBFS→dB SPL 换算链（纯离线、可注入）。
//!
//! 为什么单独一层：过去 `SPL = dBFS + 112.2 - 0.011` 把 UMIK-1 的 USB 链路常数写死，
//! 换 MA1（Neumann，经 MOTU 模拟前放）或换接口增益后既算不对、也说不清数字从哪来。
//! 这里把三件事拆开并分别留痕：
//!
//! - **麦克风灵敏度**：UMIK 用校准文件首行的 `Sens Factor`（dB，叠加在既有链路常数上）；
//!   MA1 用原始 Neumann 文件头声明的参考灵敏度（`relative to 31.3 mV/Pa`，即 -30.09 dBV/Pa）。
//! - **接口增益**：XLR 麦必须由 [`SplCalibration::from_sensitivity_and_interface`] 显式给出
//!   前放增益与 ADC 满度参考（dBV）；缺任何一项就是**未标定**，不猜、不冒充已标定。
//! - **频响修正**：[`MicResponseCurve`] 保存按频率排序的修正 dB，语义统一为 **ADD**
//!   （`corrected_db = measured_db + correction_db`）；inverted 原始文件在解析时归一到正常曲线。
//!   UMIK 与 MA1 归档报告都按 ADD 语义使用校准文件（2026-12-14 实测记录）。
//!
//! 本模块不读文件、不碰设备：解析在 daemon `mic.rs`，设备传输在 measure-tool。

use crate::measure::{SPL_OFFSET_DB, UMIK_SENS_FACTOR_DB};

/// 94 dB SPL = 1 Pa RMS（声压参考 20 µPa）。
pub const SPL_AT_ONE_PASCAL_DB: f64 = 94.0;

/// 校准曲线的来源（用于报告/追溯；不参与数值计算）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MicResponseSource {
    /// miniDSP UMIK-1 校准 txt（miniDSP 导出文件本身即修正值，ADD 语义）。
    UmikTxt,
    /// Neumann MA1 原始 `Frequency response in dB relative to 31.3 mV/Pa` 文件（ADD 语义）。
    Ma1Frd,
}

impl MicResponseSource {
    /// 机器可读标识（写进 JSON 报告）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UmikTxt => "umik_txt",
            Self::Ma1Frd => "ma1_frd",
        }
    }

    /// 从报告/快照里的机器可读标识还原；未知字符串返回 None。
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "umik_txt" => Some(Self::UmikTxt),
            "ma1_frd" => Some(Self::Ma1Frd),
            _ => None,
        }
    }
}

/// 一条 ADD 语义的麦克风频响修正曲线（频点 Hz -> 修正 dB）。
#[derive(Clone, Debug, PartialEq)]
pub struct MicResponseCurve {
    points: Vec<(f64, f64)>,
    source: MicResponseSource,
    /// 原始文件头声明为 `Inverted ...`，解析时已取反归一到正常 ADD 曲线。
    source_was_inverted: bool,
}

/// 曲线至少要有两个点？—— 官方校准文件都是几百到上千点；
/// 但测试/通用文件允许 1 个点（常量修正）。上限在解析层限制。
impl MicResponseCurve {
    /// 构造并校验：频率有限且 > 0、严格递增、dB 有限、至少 1 点。
    ///
    /// 输入不需要预排序：按频率升序稳定排序；重复频率拒绝（不静默合并）。
    pub fn new(
        mut points: Vec<(f64, f64)>,
        source: MicResponseSource,
        source_was_inverted: bool,
    ) -> Result<Self, String> {
        if points.is_empty() {
            return Err("calibration curve has no points".to_string());
        }
        for (index, (freq, db)) in points.iter().enumerate() {
            if !freq.is_finite() || *freq <= 0.0 {
                return Err(format!(
                    "calibration curve point {index} has invalid frequency {freq} Hz (must be finite and > 0)"
                ));
            }
            if !db.is_finite() {
                return Err(format!(
                    "calibration curve point {index} has non-finite correction {db} dB"
                ));
            }
        }
        points.sort_by(|a, b| a.0.total_cmp(&b.0));
        for pair in points.windows(2) {
            if pair[0].0 == pair[1].0 {
                return Err(format!(
                    "calibration curve has duplicate frequency {} Hz",
                    pair[0].0
                ));
            }
        }
        Ok(Self {
            points,
            source,
            source_was_inverted,
        })
    }

    /// 曲线来源。
    pub fn source(&self) -> MicResponseSource {
        self.source
    }

    /// 原始文件是否是 inverted 头（已归一）。
    pub fn source_was_inverted(&self) -> bool {
        self.source_was_inverted
    }

    /// 频点与修正 dB（已按频率升序）。
    pub fn points(&self) -> &[(f64, f64)] {
        &self.points
    }

    /// 覆盖范围 `(最低 Hz, 最高 Hz)`。
    pub fn range_hz(&self) -> (f64, f64) {
        (self.points[0].0, self.points[self.points.len() - 1].0)
    }

    /// 在 `freq_hz` 处的修正 dB（对数频率线性插值；范围外钳到端点值）。
    ///
    /// 边界：校准文件之外的高/低频沿用最近端点修正（不外推斜率），调用方在报告里
    /// 记录 `range_hz`，让超出校准范围的频段可被识别。非有限/非正频率返回 0（不修正）。
    pub fn correction_db_at(&self, freq_hz: f64) -> f64 {
        if !freq_hz.is_finite() || freq_hz <= 0.0 {
            return 0.0;
        }
        let first = self.points[0];
        let last = self.points[self.points.len() - 1];
        if freq_hz <= first.0 {
            return first.1;
        }
        if freq_hz >= last.0 {
            return last.1;
        }
        // 二分找到最后一个 <= freq 的点。
        let upper = self.points.partition_point(|(freq, _)| *freq <= freq_hz);
        let lower = upper - 1;
        let (f0, v0) = self.points[lower];
        let (f1, v1) = self.points[upper];
        if f1 <= f0 {
            return v0;
        }
        let ratio = (freq_hz.ln() - f0.ln()) / (f1.ln() - f0.ln());
        v0 + ratio * (v1 - v0)
    }

    /// 把修正加到一组 (freq, magnitude_db) 上（ADD 语义：`measured + correction`）。
    pub fn apply_add(&self, freqs_hz: &[f64], magnitudes_db: &mut [f64]) {
        for (freq, magnitude) in freqs_hz.iter().zip(magnitudes_db.iter_mut()) {
            *magnitude += self.correction_db_at(*freq);
        }
    }
}

/// dBFS→dB SPL 链路的可追溯状态。
///
/// `offset_db` 始终可直接用于 `spl = dbfs + offset_db`，但只有在 `calibrated == true` 时
/// 才允许对外称作绝对 SPL；未标定时保留 legacy 默认值供旧流程显示，并在 `reasons` 说明。
#[derive(Clone, Debug, PartialEq)]
pub struct SplCalibration {
    /// 是否已用有效校准信息标定。
    pub calibrated: bool,
    /// `SPL = dBFS + offset_db`。
    pub offset_db: f64,
    /// 偏移的来源标识（`umik_calibration_file` / `ma1_sensitivity+interface_calibration` / ...）。
    pub source: String,
    /// UMIK `Sens Factor`（dB），若有。
    pub mic_sens_factor_db: Option<f64>,
    /// 麦克风灵敏度（dBV/Pa），若有。
    pub mic_sensitivity_dbv_per_pa: Option<f64>,
    /// 接口前放增益（dB），若有。
    pub interface_gain_db: Option<f64>,
    /// ADC 0 dBFS 参考电压（dBV），若有。
    pub adc_reference_dbv: Option<f64>,
    /// 麦克风校准文件 sha256（追溯用）。
    pub mic_cal_sha256: Option<String>,
    /// 接口校准记录 sha256（追溯用）。
    pub interface_cal_sha256: Option<String>,
    /// 未标定的原因（calibrated=false 时至少一条）。
    pub reasons: Vec<String>,
}

impl SplCalibration {
    fn from_parts(calibrated: bool, offset_db: f64, source: &str, reasons: Vec<String>) -> Self {
        Self {
            calibrated,
            offset_db,
            source: source.to_string(),
            mic_sens_factor_db: None,
            mic_sensitivity_dbv_per_pa: None,
            interface_gain_db: None,
            adc_reference_dbv: None,
            mic_cal_sha256: None,
            interface_cal_sha256: None,
            reasons,
        }
    }

    /// 旧口径：UMIK 校准文件 `Sens Factor` 叠加在既有链路常数上。
    ///
    /// `sym` 为 Some 时已标定：offset = 112.2 + sens。None 时沿用 legacy 默认 -0.011，
    /// 但 `calibrated=false` 且 reasons 说明这不是校准结果。
    pub fn from_umik_sens_factor(sens_factor_db: Option<f64>, cal_sha256: Option<String>) -> Self {
        let mut calibration = match sens_factor_db {
            Some(sens) => Self::from_parts(
                true,
                SPL_OFFSET_DB + sens,
                "umik_calibration_file",
                Vec::new(),
            ),
            None => Self::from_parts(
                false,
                SPL_OFFSET_DB + UMIK_SENS_FACTOR_DB,
                "legacy_umik_default",
                vec![
                    "UMIK calibration file does not declare a Sens Factor; the legacy default -0.011 dB is shown for compatibility only and is not an absolute SPL calibration".to_string(),
                ],
            ),
        };
        calibration.mic_sens_factor_db = sens_factor_db;
        calibration.mic_cal_sha256 = cal_sha256;
        calibration
    }

    /// XLR 麦克风（如 MA1）+ 模拟接口：灵敏度与接口增益/满度参考分开记录。
    ///
    /// `SPL = dBFS + 94 - sensitivity_dBV_per_pa - gain_db + adc_reference_dbv`。
    /// 任一项缺失即未标定：offset 回落到 legacy UMIK 默认值，但 `calibrated=false` 且 reasons 写明。
    pub fn from_sensitivity_and_interface(
        mic_sensitivity_dbv_per_pa: Option<f64>,
        interface_gain_db: Option<f64>,
        adc_reference_dbv: Option<f64>,
        mic_cal_sha256: Option<String>,
        interface_cal_sha256: Option<String>,
    ) -> Self {
        let mut reasons: Vec<String> = Vec::new();
        if mic_sensitivity_dbv_per_pa.is_none() {
            reasons.push(
                "microphone calibration does not declare a sensitivity reference (dBV/Pa)"
                    .to_string(),
            );
        }
        if interface_gain_db.is_none() {
            reasons.push(
                "no interface input gain calibration is saved for this capture route".to_string(),
            );
        }
        if adc_reference_dbv.is_none() {
            reasons.push(
                "no interface ADC full-scale reference (dBV) is saved for this capture route"
                    .to_string(),
            );
        }
        let complete = reasons.is_empty();
        let offset_db = if complete {
            let sensitivity = mic_sensitivity_dbv_per_pa.unwrap_or(0.0);
            let gain = interface_gain_db.unwrap_or(0.0);
            let reference = adc_reference_dbv.unwrap_or(0.0);
            SPL_AT_ONE_PASCAL_DB - sensitivity - gain + reference
        } else {
            // 未标定：保留 legacy 数值只供显示，不冒充已标定。
            SPL_OFFSET_DB + UMIK_SENS_FACTOR_DB
        };
        let source = if complete {
            "ma1_sensitivity+interface_calibration"
        } else {
            "uncalibrated_legacy_default"
        };
        let mut calibration = Self::from_parts(complete, offset_db, source, reasons);
        calibration.mic_sensitivity_dbv_per_pa = mic_sensitivity_dbv_per_pa;
        calibration.interface_gain_db = interface_gain_db;
        calibration.adc_reference_dbv = adc_reference_dbv;
        calibration.mic_cal_sha256 = mic_cal_sha256;
        calibration.interface_cal_sha256 = interface_cal_sha256;
        calibration
    }

    /// 完全是 legacy UMIK 默认常数（没有档案/未知麦克风）：明确未标定。
    pub fn uncalibrated_legacy(reason: &str) -> Self {
        Self::from_parts(
            false,
            SPL_OFFSET_DB + UMIK_SENS_FACTOR_DB,
            "uncalibrated_legacy_default",
            vec![reason.to_string()],
        )
    }

    /// dBFS → dB SPL（使用本链路状态）。
    pub fn spl_from_dbfs(&self, dbfs: f64) -> f64 {
        dbfs + self.offset_db
    }
}

/// 把 `mV/Pa` 灵敏度换成 `dBV/Pa`（`20*log10(mV/1000)`）。
pub fn mv_per_pa_to_dbv_per_pa(mv_per_pa: f64) -> f64 {
    20.0 * (mv_per_pa / 1000.0).log10()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curve_interpolates_log_frequency_and_clamps_outside_range() {
        let curve = MicResponseCurve::new(
            vec![(100.0, 0.0), (1000.0, 2.0), (10_000.0, 4.0)],
            MicResponseSource::Ma1Frd,
            false,
        )
        .expect("valid curve");
        assert_eq!(curve.range_hz(), (100.0, 10_000.0));
        // 10 Hz 低于范围 -> 钳到首点
        assert_eq!(curve.correction_db_at(10.0), 0.0);
        // 100 Hz 正好首点
        assert_eq!(curve.correction_db_at(100.0), 0.0);
        // 100 Hz..1 kHz 的对数倍频程中点 = sqrt(100*1000) ~ 316.23 Hz -> 1 dB
        let mid = curve.correction_db_at(316.227_766_016_837_9);
        assert!((mid - 1.0).abs() < 1e-9, "{mid}");
        assert_eq!(curve.correction_db_at(1000.0), 2.0);
        assert_eq!(curve.correction_db_at(50_000.0), 4.0);
        // 非法频率不修正
        assert_eq!(curve.correction_db_at(0.0), 0.0);
        assert_eq!(curve.correction_db_at(f64::NAN), 0.0);
    }

    #[test]
    fn curve_sorts_and_rejects_bad_points() {
        let curve = MicResponseCurve::new(
            vec![(200.0, 2.0), (100.0, 1.0)],
            MicResponseSource::UmikTxt,
            false,
        )
        .expect("sorted");
        assert_eq!(curve.points()[0].0, 100.0);
        assert!(MicResponseCurve::new(Vec::new(), MicResponseSource::UmikTxt, false).is_err());
        assert!(MicResponseCurve::new(
            vec![(100.0, 1.0), (100.0, 2.0)],
            MicResponseSource::UmikTxt,
            false
        )
        .is_err());
        assert!(
            MicResponseCurve::new(vec![(0.0, 1.0)], MicResponseSource::UmikTxt, false).is_err()
        );
        assert!(
            MicResponseCurve::new(vec![(100.0, f64::NAN)], MicResponseSource::UmikTxt, false)
                .is_err()
        );
    }

    #[test]
    fn apply_add_uses_additive_semantics() {
        let curve = MicResponseCurve::new(
            vec![(100.0, -1.5), (10_000.0, 3.0)],
            MicResponseSource::UmikTxt,
            false,
        )
        .expect("valid");
        let freqs = [100.0, 10_000.0];
        let mut mags = [-10.0, -10.0];
        curve.apply_add(&freqs, &mut mags);
        assert!((mags[0] - -11.5).abs() < 1e-12);
        assert!((mags[1] - -7.0).abs() < 1e-12);
    }

    #[test]
    fn umik_sens_factor_calibration_matches_legacy_formula_only_when_declared() {
        let calibrated =
            SplCalibration::from_umik_sens_factor(Some(-0.010_999_9), Some("abc".to_string()));
        assert!(calibrated.calibrated);
        assert_eq!(calibrated.source, "umik_calibration_file");
        assert!((calibrated.offset_db - (SPL_OFFSET_DB - 0.010_999_9)).abs() < 1e-12);
        assert!((calibrated.spl_from_dbfs(-23.8) - (-23.8 + 112.189_000_1)).abs() < 1e-9);
        let uncalibrated = SplCalibration::from_umik_sens_factor(None, None);
        assert!(!uncalibrated.calibrated);
        assert_eq!(uncalibrated.source, "legacy_umik_default");
        assert!(!uncalibrated.reasons.is_empty());
        assert!((uncalibrated.offset_db - (SPL_OFFSET_DB + UMIK_SENS_FACTOR_DB)).abs() < 1e-12);
    }

    #[test]
    fn xlr_mic_requires_both_gain_and_adc_reference_to_be_calibrated() {
        let sensitivity = mv_per_pa_to_dbv_per_pa(31.3);
        assert!(
            (sensitivity - (-30.089_113_249_071_03)).abs() < 1e-9,
            "{sensitivity}"
        );
        // 没有接口标定 -> 未标定
        let uncalibrated = SplCalibration::from_sensitivity_and_interface(
            Some(sensitivity),
            None,
            None,
            None,
            None,
        );
        assert!(!uncalibrated.calibrated);
        assert_eq!(uncalibrated.source, "uncalibrated_legacy_default");
        assert_eq!(uncalibrated.reasons.len(), 2);
        assert!(uncalibrated.offset_db.is_finite());
        // 三项都有 -> 已标定，offset = 94 - (-30.09) - gain + ref
        let calibrated = SplCalibration::from_sensitivity_and_interface(
            Some(sensitivity),
            Some(-8.0),
            Some(-19.900_112_9),
            Some("mic-sha".to_string()),
            Some("iface-sha".to_string()),
        );
        assert!(calibrated.calibrated);
        assert!(calibrated.reasons.is_empty());
        assert_eq!(calibrated.source, "ma1_sensitivity+interface_calibration");
        assert!((calibrated.offset_db - (94.0 - sensitivity + 8.0 - 19.900_112_9)).abs() < 1e-9);
        // 同一物理声场：MA1 在 -8 dB 前放下测得 dBFS 与 UMIK 相同（2026-12-14 对拍）时两口径一致在 0.1 dB 内。
        let umik = SplCalibration::from_umik_sens_factor(Some(-0.010_999_9), None);
        assert!((calibrated.offset_db - umik.offset_db).abs() < 1e-5);
    }

    #[test]
    fn uncalibrated_legacy_is_never_reported_as_calibrated() {
        let legacy = SplCalibration::uncalibrated_legacy("no mic profile");
        assert!(!legacy.calibrated);
        assert!(!legacy.reasons.is_empty());
        assert!((legacy.offset_db - 112.189).abs() < 1e-9);
    }
}
