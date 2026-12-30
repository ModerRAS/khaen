//! L2：扫频采集 -> 反卷积 IR -> 幅度曲线 -> PEQ 拟合 -> 残差判定。
//!
//! 复用 khaen-calibration 的既有实现：反卷积（deconvolve）、IR 提取口径（前 100 ms 直达声）、
//! PEQ fit（fit_peq：模态段 + 宽带段 + 目标 FIR + trim/headroom），本模块只做接线与报告。
//!
//! 输入：
//!
//! - --wav：现场录到的扫频（可以是带前置静音的整段录音，自动找激励起点）；
//! - --ref-wav：可选，播放用的扫频 WAV（khaen-sweep 产物）。不给则按 --sweep-* 参数用
//!   khaen-calibration 的扫频时间轴合成同一条扫频当参考（与 khaen-sweep 同公式）。
//!
//! 判据：拟合后残差 RMS <= --residual-max-db（默认 1.5 dB）。
//!
//! 残差口径（写进报告）：fit_peq 报告里 P 后残差，modal 带 [20,250] Hz 与 wide 带 [250,16000] Hz
//! 各一个 RMS；判定取两者较大者。同时输出 g_residual_curve（逐 1/24 oct 的预测-实测偏差），
//! 作为"预测 vs 实测偏差"证据。

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::analysis;
use super::{all_pass, checks_json, file_sha256, read_wav, Check, StepError, StepResult};

use khaen_calibration::peq_fit::{fit_peq, PeqFitOptions, PeqFitRequest, PositionCurve};
use khaen_calibration::positions::{MultipointPlan, MultipointPosition};
use khaen_designer::modal_peq::CurvePoint;
use khaen_designer::targets::{builtin_target, BuiltinOptions, BuiltinTarget};
use khaen_modal_design::timebase::CommonD0;

/// step 名。
pub const STEP: &str = "l2";
/// 默认残差上限（dB）。
pub const DEFAULT_RESIDUAL_MAX_DB: f64 = 1.5;
/// 默认扫频时长（秒）。
pub const DEFAULT_SWEEP_SECONDS: f64 = 5.0;
/// 默认扫频起频（Hz）。
pub const DEFAULT_SWEEP_START_HZ: f64 = 20.0;
/// 默认扫频止频（Hz）。
pub const DEFAULT_SWEEP_END_HZ: f64 = 20_000.0;
/// 默认反卷积尾部（秒；与 ir_extract::DEFAULT_TAIL_S 一致）。
pub const DEFAULT_TAIL_S: f64 = 0.9;
/// 默认正则化（与 ir_extract::DEFAULT_REG 一致）。
pub const DEFAULT_REG: f64 = 1e-5;
/// 默认 IR 分析长度（秒）。
pub const DEFAULT_IR_SECONDS: f64 = 1.0;
/// 拟合曲线分辨率（octave）。
pub const CURVE_OCTAVE: f64 = 1.0 / 24.0;
/// 拟合曲线频率下界（Hz）。
pub const CURVE_MIN_HZ: f64 = 20.0;
/// 拟合曲线频率上界（Hz）。
pub const CURVE_MAX_HZ: f64 = 20_000.0;
/// IR 峰值前保留（毫秒）。
pub const IR_PRE_MS: f64 = 2.0;

/// L2 配置。
#[derive(Clone, Debug, PartialEq)]
pub struct L2Config {
    /// 参考激励 WAV（可选）。
    pub ref_wav: Option<PathBuf>,
    /// 合成参考用的扫频时长（秒）。
    pub sweep_seconds: f64,
    /// 合成参考用的起频（Hz）。
    pub sweep_start_hz: f64,
    /// 合成参考用的止频（Hz）。
    pub sweep_end_hz: f64,
    /// 反卷积尾部（秒）。
    pub tail_s: f64,
    /// 正则化系数。
    pub reg: f64,
    /// 目标曲线（flat / tilt10）。
    pub target: String,
    /// 残差上限（dB）。
    pub residual_max_db: f64,
    /// IR 分析长度（秒）。
    pub ir_seconds: f64,
    /// 固定激励起点（秒）；不给则自动检测。
    pub offset_seconds: Option<f64>,
}

impl Default for L2Config {
    fn default() -> Self {
        Self {
            ref_wav: None,
            sweep_seconds: DEFAULT_SWEEP_SECONDS,
            sweep_start_hz: DEFAULT_SWEEP_START_HZ,
            sweep_end_hz: DEFAULT_SWEEP_END_HZ,
            tail_s: DEFAULT_TAIL_S,
            reg: DEFAULT_REG,
            target: "flat".to_string(),
            residual_max_db: DEFAULT_RESIDUAL_MAX_DB,
            ir_seconds: DEFAULT_IR_SECONDS,
            offset_seconds: None,
        }
    }
}

/// 输入采集文件信息。
#[derive(Clone, Debug, PartialEq)]
pub struct L2Capture {
    /// 路径。
    pub path: String,
    /// sha256。
    pub sha256: String,
    /// 采样率（Hz）。
    pub sample_rate_hz: f64,
    /// 声道数。
    pub channels: u16,
    /// 时长（秒）。
    pub duration_s: f64,
}

/// 参考激励信息。
#[derive(Clone, Debug, PartialEq)]
pub struct L2Reference {
    /// wav 或 synthesized。
    pub source: &'static str,
    /// 参考 WAV 路径（synthesized 时为 None）。
    pub path: Option<String>,
    /// 参考 WAV 的 sha256（synthesized 时为 None）。
    pub sha256: Option<String>,
    /// 参考样本数。
    pub samples: usize,
    /// 扫频起频（Hz；--ref-wav 时从参数回填，仅记录）。
    pub sweep_start_hz: f64,
    /// 扫频止频（Hz）。
    pub sweep_end_hz: f64,
    /// 扫频时长（秒）。
    pub sweep_seconds: f64,
}

/// IR 提取结果。
#[derive(Clone, Debug, PartialEq)]
pub struct L2Ir {
    /// 激励起点（样本）。
    pub onset_samples: usize,
    /// IR 内直达声峰下标。
    pub peak_index: usize,
    /// 分析用 IR 长度（样本）。
    pub length: usize,
    /// 峰值幅度（归一化前）。
    pub peak_amplitude: f64,
    /// 极性（峰值为正/负）。
    pub polarity: &'static str,
}

/// 拟合结果摘要。
#[derive(Clone, Debug, PartialEq)]
pub struct L2Fit {
    /// 目标名。
    pub target: String,
    /// PEQ 段总数。
    pub bands: usize,
    /// 模态段数。
    pub modal_bands: usize,
    /// 宽带段数。
    pub wide_bands: usize,
    /// shelf 段数。
    pub shelf_count: usize,
    /// trim（dB）。
    pub trim_db: f64,
    /// 预测峰值（dBFS）。
    pub predicted_peak_dbfs: f64,
    /// headroom（dB）。
    pub headroom_db: f64,
    /// headroom 判定。
    pub headroom_pass: bool,
    /// 目标 FIR 抽头数。
    pub target_fir_taps: usize,
    /// 目标 FIR 群延迟（ms）。
    pub target_fir_group_delay_ms: f64,
    /// 目标 FIR 最大偏差（dB）。
    pub target_fir_max_deviation_db: f64,
    /// 目标 FIR 最大正增益（dB）。
    pub target_fir_max_positive_db: f64,
}

/// 残差结果。
#[derive(Clone, Debug, PartialEq)]
pub struct L2Residual {
    /// 模态带残差 RMS（dB）。
    pub modal_rms_after_db: f64,
    /// 模态带残差峰值（dB）。
    pub modal_max_after_db: f64,
    /// 宽带残差 RMS（dB；None = 报告没给）。
    pub wide_rms_after_db: Option<f64>,
    /// 宽带残差峰值（dB）。
    pub wide_max_after_db: Option<f64>,
    /// 判定用残差（dB）：modal/wide RMS 取大。
    pub residual_db: f64,
    /// g_residual_curve 的 RMS（dB）。
    pub predicted_vs_measured_rms_db: f64,
    /// g_residual_curve 的最大绝对值（dB）。
    pub predicted_vs_measured_max_abs_db: f64,
    /// g_residual_curve 点数。
    pub residual_points: usize,
}

/// L2 结论。
#[derive(Clone, Debug, PartialEq)]
pub struct L2Outcome {
    /// 采集文件。
    pub capture: L2Capture,
    /// 参考激励。
    pub reference: L2Reference,
    /// IR 信息。
    pub ir: L2Ir,
    /// 拟合摘要。
    pub fit: L2Fit,
    /// 残差。
    pub residual: L2Residual,
    /// 分析用 IR 样本（写 CSV 证据）。
    pub ir_samples: Vec<f64>,
    /// 逐点残差曲线（freq_hz, dB）。
    pub residual_curve: Vec<[f64; 2]>,
    /// PEQ 设计 JSON（khaen-modal-peq/v1）。
    pub peq_json: String,
    /// fit_peq 报告 JSON（khaen-peq-fit/v1）。
    pub fit_report_json: String,
    /// 判据。
    pub checks: Vec<Check>,
    /// 告警。
    pub warnings: Vec<String>,
}

impl L2Outcome {
    /// 判据是否全过。
    pub fn pass(&self) -> bool {
        all_pass(&self.checks)
    }

    /// criteria JSON。
    pub fn criteria_json(&self, config: &L2Config) -> Value {
        json!({
            "residual_max_db": config.residual_max_db,
            "residual_metric": "fit_peq 报告 P 后残差 RMS：modal 带 [20,250] 与 wide 带 [250,16000] 取大者",
            "target": config.target,
            "tail_s": config.tail_s,
            "reg": config.reg,
            "ir_seconds": config.ir_seconds,
            "curve_octave": CURVE_OCTAVE,
            "curve_band_hz": [CURVE_MIN_HZ, CURVE_MAX_HZ],
            "checks": checks_json(&self.checks),
        })
    }

    /// measurements JSON。
    pub fn measurements_json(&self) -> Value {
        json!({
            "capture": {
                "path": self.capture.path,
                "sha256": self.capture.sha256,
                "sample_rate_hz": self.capture.sample_rate_hz,
                "channels": self.capture.channels,
                "duration_s": self.capture.duration_s,
            },
            "reference": {
                "source": self.reference.source,
                "path": self.reference.path,
                "sha256": self.reference.sha256,
                "samples": self.reference.samples,
                "sweep_start_hz": self.reference.sweep_start_hz,
                "sweep_end_hz": self.reference.sweep_end_hz,
                "sweep_seconds": self.reference.sweep_seconds,
            },
            "ir": {
                "onset_samples": self.ir.onset_samples,
                "peak_index": self.ir.peak_index,
                "length": self.ir.length,
                "peak_amplitude": self.ir.peak_amplitude,
                "polarity": self.ir.polarity,
            },
            "fit": {
                "target": self.fit.target,
                "bands": self.fit.bands,
                "modal_bands": self.fit.modal_bands,
                "wide_bands": self.fit.wide_bands,
                "shelf_count": self.fit.shelf_count,
                "trim_db": self.fit.trim_db,
                "predicted_peak_dbfs": self.fit.predicted_peak_dbfs,
                "headroom_db": self.fit.headroom_db,
                "headroom_pass": self.fit.headroom_pass,
                "target_fir_taps": self.fit.target_fir_taps,
                "target_fir_group_delay_ms": self.fit.target_fir_group_delay_ms,
                "target_fir_max_deviation_db": self.fit.target_fir_max_deviation_db,
                "target_fir_max_positive_db": self.fit.target_fir_max_positive_db,
            },
            "residual": {
                "modal_rms_after_db": self.residual.modal_rms_after_db,
                "modal_max_after_db": self.residual.modal_max_after_db,
                "wide_rms_after_db": self.residual.wide_rms_after_db,
                "wide_max_after_db": self.residual.wide_max_after_db,
                "residual_db": self.residual.residual_db,
                "predicted_vs_measured_rms_db": self.residual.predicted_vs_measured_rms_db,
                "predicted_vs_measured_max_abs_db": self.residual.predicted_vs_measured_max_abs_db,
                "residual_points": self.residual.residual_points,
            },
        })
    }

    /// IR CSV（index, time_ms, amplitude）。
    pub fn ir_csv(&self) -> String {
        let mut out = String::from("index,time_ms,amplitude\n");
        for (index, value) in self.ir_samples.iter().enumerate() {
            let time_ms = index as f64 / self.capture.sample_rate_hz * 1000.0;
            out.push_str(&format!("{index},{time_ms:.6},{value:.9}\n"));
        }
        out
    }

    /// 残差曲线 CSV（freq_hz, residual_db）。
    pub fn residual_csv(&self) -> String {
        let mut out = String::from("freq_hz,residual_db\n");
        for point in &self.residual_curve {
            out.push_str(&format!("{:.4},{:.6}\n", point[0], point[1]));
        }
        out
    }
}

fn allowed_sample_rate(sample_rate_hz: f64) -> Option<u32> {
    let rounded = sample_rate_hz.round();
    if (sample_rate_hz - rounded).abs() > 1e-6 {
        return None;
    }
    let rate = rounded as u32;
    if matches!(rate, 44_100 | 48_000 | 88_200 | 96_000) {
        Some(rate)
    } else {
        None
    }
}

fn target_of(name: &str) -> StepResult<(BuiltinTarget, f64)> {
    match name {
        "flat" => Ok((BuiltinTarget::Flat, 0.0)),
        "tilt10" => Ok((BuiltinTarget::Tilt10, 0.0)),
        other => Err(StepError::usage(format!(
            "--target must be flat or tilt10, got {other:?}"
        ))),
    }
}

/// 反卷积 + IR 裁剪。
fn extract_ir(
    capture: &[f64],
    reference: &[f64],
    sample_rate_hz: f64,
    config: &L2Config,
) -> StepResult<(usize, Vec<f64>, usize, f64)> {
    let tail_frames = (config.tail_s * sample_rate_hz).max(1.0) as usize;
    let onset = match config.offset_seconds {
        Some(seconds) => {
            if !seconds.is_finite() || seconds < 0.0 {
                return Err(StepError::usage("--offset-s must be finite and >= 0"));
            }
            ((seconds * sample_rate_hz) as usize).min(capture.len().saturating_sub(1))
        }
        None => analysis::detect_onset(capture, sample_rate_hz),
    };
    let pre_pad = ((0.05 * sample_rate_hz) as usize).max(1);
    let start = onset.saturating_sub(pre_pad);
    let end = capture
        .len()
        .min(onset + reference.len() + tail_frames + pre_pad);
    if end <= start + reference.len() / 2 {
        return Err(StepError::input(format!(
            "capture too short around onset {onset}: need ~{} samples ({} s sweep + tail), have {}",
            reference.len(),
            config.sweep_seconds,
            capture.len().saturating_sub(onset)
        )));
    }
    let ir = analysis::deconvolve_capture(&capture[start..end], reference, tail_frames, config.reg);
    if ir.is_empty() {
        return Err(StepError::input("deconvolution produced an empty IR"));
    }
    let search = ((0.1 * sample_rate_hz) as usize).max(1).min(ir.len());
    let peak = analysis::find_peak(&ir, search);
    let peak_amplitude = ir[peak].abs();
    if peak_amplitude <= 0.0 {
        return Err(StepError::input("deconvolved IR is all-zero"));
    }
    let (trimmed, peak_index) =
        analysis::trim_ir(&ir, sample_rate_hz, IR_PRE_MS, config.ir_seconds);
    if trimmed.len() < 256 {
        return Err(StepError::input(format!(
            "trimmed IR too short ({} samples)",
            trimmed.len()
        )));
    }
    Ok((onset, trimmed, peak_index, peak_amplitude))
}

/// 从 IR 算 1/24 oct 幅度曲线（相对 1 kHz，dB）。
fn curve_from_ir(ir: &[f64], sample_rate_hz: f64) -> (Vec<f64>, Vec<f64>) {
    let grid = analysis::log_grid(CURVE_MIN_HZ, CURVE_MAX_HZ, CURVE_OCTAVE);
    let response = analysis::response_on_grid(ir, sample_rate_hz, &grid);
    let anchor = response
        .nearest(&response.magnitude_db, 1_000.0)
        .unwrap_or(0.0);
    let magnitude: Vec<f64> = response
        .magnitude_db
        .iter()
        .map(|value| value - anchor)
        .collect();
    (response.freq_hz, magnitude)
}

/// 载入或合成参考激励（返回报告项 + 实际样本）。
fn load_reference(
    config: &L2Config,
    sample_rate: u32,
    sample_rate_hz: f64,
) -> StepResult<(L2Reference, Vec<f64>)> {
    match &config.ref_wav {
        Some(path) => {
            let wav = read_wav(path)?;
            if (wav.sample_rate_hz - sample_rate_hz).abs() > 1e-9 {
                return Err(StepError::input(format!(
                    "reference sample rate {} Hz != capture {} Hz",
                    wav.sample_rate_hz, sample_rate_hz
                )));
            }
            let pad = ((0.002 * sample_rate_hz) as usize).max(1);
            let trimmed = analysis::trim_silence(&wav.samples, 1e-4, pad).to_vec();
            let info = L2Reference {
                source: "wav",
                path: Some(path.display().to_string()),
                sha256: Some(file_sha256(path)?),
                samples: trimmed.len(),
                sweep_start_hz: config.sweep_start_hz,
                sweep_end_hz: config.sweep_end_hz,
                sweep_seconds: config.sweep_seconds,
            };
            Ok((info, trimmed))
        }
        None => {
            let samples = analysis::synthesize_sweep(
                config.sweep_seconds,
                config.sweep_start_hz,
                config.sweep_end_hz,
                sample_rate,
            )
            .map_err(StepError::input)?;
            let info = L2Reference {
                source: "synthesized",
                path: None,
                sha256: None,
                samples: samples.len(),
                sweep_start_hz: config.sweep_start_hz,
                sweep_end_hz: config.sweep_end_hz,
                sweep_seconds: config.sweep_seconds,
            };
            Ok((info, samples))
        }
    }
}

/// L2 主入口。
pub fn run(capture_path: &Path, config: &L2Config) -> StepResult<L2Outcome> {
    let (target, _) = target_of(&config.target)?;
    if config.tail_s <= 0.0 {
        return Err(StepError::usage("--tail-s must be > 0"));
    }
    if !(0.0..=1.0).contains(&config.reg) {
        return Err(StepError::usage("--reg must be in 0..=1"));
    }
    if config.residual_max_db <= 0.0 {
        return Err(StepError::usage("--residual-max-db must be > 0"));
    }
    let capture_wav = read_wav(capture_path)?;
    let sample_rate_hz = capture_wav.sample_rate_hz;
    let sample_rate = allowed_sample_rate(sample_rate_hz).ok_or_else(|| {
        StepError::input(format!(
            "{}: sample rate {sample_rate_hz} is not one of 44100/48000/88200/96000",
            capture_path.display()
        ))
    })?;

    let (reference, reference_samples) = load_reference(config, sample_rate, sample_rate_hz)?;
    if reference_samples.len() < 4096 {
        return Err(StepError::input(format!(
            "reference stimulus too short ({} samples)",
            reference_samples.len()
        )));
    }
    let (onset, ir_samples, peak_index, peak_amplitude) = extract_ir(
        &capture_wav.samples,
        &reference_samples,
        sample_rate_hz,
        config,
    )?;

    let (freqs, magnitudes) = curve_from_ir(&ir_samples, sample_rate_hz);
    if freqs.len() < 8 {
        return Err(StepError::input("measured curve is too short"));
    }
    let curve: Vec<CurvePoint> = freqs
        .iter()
        .zip(magnitudes.iter())
        .map(|(freq, magnitude)| CurvePoint::new(*freq, *magnitude))
        .collect();

    let target_curve = builtin_target(target, &BuiltinOptions::new(sample_rate_hz))
        .map_err(|error| StepError::input(error.to_string()))?;
    let positions = vec![
        MultipointPosition::design("D1", 1.0)
            .map_err(|error| StepError::input(error.to_string()))?
            .with_mic_orientation("90deg"),
        MultipointPosition::validation("H1", 1.0)
            .map_err(|error| StepError::input(error.to_string()))?
            .with_mic_orientation("90deg"),
    ];
    let plan = MultipointPlan::new(
        "khaen-cal-step-l2",
        "4.1.2",
        sample_rate,
        vec!["FL".to_string()],
        CommonD0::zero(),
        "aligned_segment",
        positions,
    )
    .map_err(|error| StepError::input(error.to_string()))?;
    let curves = vec![
        PositionCurve::new("D1", "FL", curve.clone()),
        PositionCurve::new("H1", "FL", curve),
    ];
    let options = PeqFitOptions {
        require_design_quality: false,
        require_position_minimums: false,
        ..PeqFitOptions::default()
    };
    let request = PeqFitRequest::new(&plan, &target_curve, &curves).with_options(options);
    let output = fit_peq(&request)
        .map_err(|error| StepError::new("E_FIT", format!("{}: {}", error.code(), error.message)))?;
    let channel = output
        .report
        .channels
        .first()
        .ok_or_else(|| StepError::input("fit_peq report has no channels"))?;

    let modal = channel.modal_residual_after_p;
    let wide = channel.wide_residual_after_p;
    let mut residuals = vec![modal.rms_after_db];
    if let Some(wide) = wide {
        residuals.push(wide.rms_after_db);
    }
    let residual_db = residuals
        .iter()
        .fold(f64::NEG_INFINITY, |acc, value| acc.max(*value));
    if !residual_db.is_finite() {
        return Err(StepError::input("fit_peq residual is not finite"));
    }
    let curve_values: Vec<f64> = channel
        .g_residual_curve
        .iter()
        .map(|point| point[1])
        .collect();
    let predicted_rms = if curve_values.is_empty() {
        f64::NAN
    } else {
        (curve_values.iter().map(|value| value * value).sum::<f64>() / curve_values.len() as f64)
            .sqrt()
    };
    let predicted_max = curve_values
        .iter()
        .fold(0.0f64, |acc, value| acc.max(value.abs()));

    let residual = L2Residual {
        modal_rms_after_db: modal.rms_after_db,
        modal_max_after_db: modal.max_after_db,
        wide_rms_after_db: wide.map(|stats| stats.rms_after_db),
        wide_max_after_db: wide.map(|stats| stats.max_after_db),
        residual_db,
        predicted_vs_measured_rms_db: predicted_rms,
        predicted_vs_measured_max_abs_db: predicted_max,
        residual_points: curve_values.len(),
    };
    let fit = L2Fit {
        target: config.target.clone(),
        bands: channel.band_count,
        modal_bands: channel.modal_band_count,
        wide_bands: channel.wide_band_count,
        shelf_count: channel.shelf_count,
        trim_db: channel.trim_db,
        predicted_peak_dbfs: channel.predicted_peak_dbfs,
        headroom_db: channel.headroom_db,
        headroom_pass: channel.headroom_pass,
        target_fir_taps: channel.target_fir_taps,
        target_fir_group_delay_ms: channel.target_fir_group_delay_ms,
        target_fir_max_deviation_db: channel.target_fir_max_deviation_db,
        target_fir_max_positive_db: channel.target_fir_max_positive_db,
    };
    let mut warnings = Vec::new();
    if !channel.headroom_pass {
        warnings.push(format!(
            "headroom {} dB 未过（预测峰值 {} dBFS）：trim/增益需要复核",
            channel.headroom_db, channel.predicted_peak_dbfs
        ));
    }
    if !channel.boost_limits_pass {
        warnings.push(format!(
            "boost 限额未过：单段最大 {} dB、正增益和 {} dB",
            channel.single_filter_max_boost_db, channel.filter_positive_sum_db
        ));
    }
    if residual_db > config.residual_max_db {
        warnings.push(format!(
            "残差 {residual_db:.3} dB 超上限 {} dB：检查目标曲线/测量质量",
            config.residual_max_db
        ));
    }
    let checks = vec![Check::max(
        "residual_db",
        residual_db,
        config.residual_max_db,
        "fit_peq P 后残差 RMS（modal/wide 取大，dB）",
    )];
    let ir = L2Ir {
        onset_samples: onset,
        peak_index,
        length: ir_samples.len(),
        peak_amplitude,
        polarity: if ir_samples.get(peak_index).copied().unwrap_or(0.0) >= 0.0 {
            "positive"
        } else {
            "negative"
        },
    };
    Ok(L2Outcome {
        capture: L2Capture {
            path: capture_path.display().to_string(),
            sha256: file_sha256(capture_path)?,
            sample_rate_hz,
            channels: capture_wav.channels,
            duration_s: capture_wav.samples.len() as f64 / sample_rate_hz,
        },
        reference,
        ir,
        fit,
        residual,
        ir_samples,
        residual_curve: channel.g_residual_curve.clone(),
        peq_json: output.peq.to_json(),
        fit_report_json: output.report.to_json(),
        checks,
        warnings,
    })
}

/// markdown 报告。
pub fn report_markdown(
    outcome: &L2Outcome,
    config: &L2Config,
    artifacts: &[super::Artifact],
) -> String {
    let mut out = super::md_header(STEP, outcome.pass(), "L2 扫频 -> IR -> PEQ 拟合");
    out.push_str("## 判据\n\n");
    out.push_str(&super::md_checks_table(&outcome.checks));
    out.push_str("\n## 输入\n\n");
    out.push_str(&super::md_kv(&[
        (
            "采集文件",
            format!(
                "{} (sha256 {})",
                outcome.capture.path,
                &outcome.capture.sha256[..16.min(outcome.capture.sha256.len())]
            ),
        ),
        ("采样率 Hz", super::num(outcome.capture.sample_rate_hz)),
        ("时长 s", super::num(outcome.capture.duration_s)),
        (
            "参考激励",
            format!(
                "{}（{} 样本，{}..{} Hz，{} s）",
                outcome.reference.source,
                outcome.reference.samples,
                super::num(outcome.reference.sweep_start_hz),
                super::num(outcome.reference.sweep_end_hz),
                super::num(outcome.reference.sweep_seconds)
            ),
        ),
        ("激励起点（样本）", outcome.ir.onset_samples.to_string()),
        (
            "IR 峰（样本 / 极性）",
            format!("{} / {}", outcome.ir.peak_index, outcome.ir.polarity),
        ),
    ]));
    out.push_str("\n## 拟合\n\n");
    out.push_str(&super::md_kv(&[
        ("目标", outcome.fit.target.clone()),
        (
            "PEQ 段（总/模态/宽带/shelf）",
            format!(
                "{} / {} / {} / {}",
                outcome.fit.bands,
                outcome.fit.modal_bands,
                outcome.fit.wide_bands,
                outcome.fit.shelf_count
            ),
        ),
        ("trim dB", super::num(outcome.fit.trim_db)),
        ("预测峰值 dBFS", super::num(outcome.fit.predicted_peak_dbfs)),
        ("headroom dB", super::num(outcome.fit.headroom_db)),
        (
            "目标 FIR（taps / GD ms / 最大偏差 dB）",
            format!(
                "{} / {} / {}",
                outcome.fit.target_fir_taps,
                super::num(outcome.fit.target_fir_group_delay_ms),
                super::num(outcome.fit.target_fir_max_deviation_db)
            ),
        ),
    ]));
    out.push_str("\n## 残差（预测 vs 实测偏差）\n\n");
    out.push_str(&super::md_kv(&[
        (
            "modal 带 RMS dB",
            super::num(outcome.residual.modal_rms_after_db),
        ),
        (
            "modal 带峰值 dB",
            super::num(outcome.residual.modal_max_after_db),
        ),
        (
            "wide 带 RMS dB",
            outcome
                .residual
                .wide_rms_after_db
                .map_or_else(|| "n/a".to_string(), super::num),
        ),
        (
            "wide 带峰值 dB",
            outcome
                .residual
                .wide_max_after_db
                .map_or_else(|| "n/a".to_string(), super::num),
        ),
        ("判定用残差 dB", super::num(outcome.residual.residual_db)),
        (
            "g_residual_curve（RMS / 最大绝对值 / 点数）",
            format!(
                "{} / {} / {}",
                super::num(outcome.residual.predicted_vs_measured_rms_db),
                super::num(outcome.residual.predicted_vs_measured_max_abs_db),
                outcome.residual.residual_points
            ),
        ),
    ]));
    out.push_str("\n## 口径\n\n");
    out.push_str(
        "- 反卷积：Farina 式频谱除法（khaen-calibration deconvolve，reg 见 criteria）。\n",
    );
    out.push_str("- IR：前 100 ms 内绝对值峰为直达声，裁成 [峰前 2 ms, 峰后 --ir-seconds]。\n");
    out.push_str("- 拟合：fit_peq（模态段 + 宽带段 + 目标 FIR + trim/headroom），单测点 D1 + 复核点 H1，同一曲线。\n");
    out.push_str(
        "- 残差 = 拟合后逐 1/24 oct 预测-实测偏差的 RMS；modal 带与 wide 带取大者判定。\n\n",
    );
    if !outcome.warnings.is_empty() {
        out.push_str("## 告警\n\n");
        for warning in &outcome.warnings {
            out.push_str(&format!("- {warning}\n"));
        }
        out.push('\n');
    }
    out.push_str("## 产物\n\n");
    out.push_str(&super::md_artifacts_table(artifacts));
    out.push_str(
        "\n> 说明：本步只读 WAV、只写产物，不录音、不下发方案、不碰设备（真机复测属 NOT_RUN）。\n",
    );
    let _ = config;
    out
}
