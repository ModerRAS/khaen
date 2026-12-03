//! L1：采集链自检（本底噪声 / 1 kHz 频段电平 / 多文件重复性）。
//!
//! 输入是一段或多段已有 WAV（默认不录音；需要现场录时给 --cmd 让 CLI 跑外部录音命令）。
//! 全部离线计算，不打开声卡、不发声。
//!
//! 判据（默认值，全部可被 CLI 覆盖）：
//!
//! - 本底噪声（A 计权，dBFS）<= -70；
//! - 多文件 IR 峰位置漂移 <= 1 样本；
//! - 多文件 1 kHz 频段电平极差 <= 0.2 dB。
//!
//! 口径：
//!
//! - 0 dBFS = 满幅正弦 RMS；-20 dBFS 振幅的正弦读 -20.000 dBFS；
//! - 本底噪声 = 逐 8192 帧块（Hann、50% overlap）A 计权均方的块中位数；
//! - 1 kHz 电平 = 1/3 oct 带（中心 1000 Hz，891..1122 Hz）的块中位数均方；
//! - 漂移：给 --ref-wav 时用参考激励反卷积出 IR 的绝对峰位置差（direct sound，前 100 ms），
//!   不给时用两段采集的归一化互相关峰位差（同激励同链路的等价口径），报告里 method 会写清楚。

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::analysis::{self, DEFAULT_BLOCK_FRAMES};
use super::{all_pass, checks_json, file_sha256, read_wav, Check, StepError, StepResult};

/// step 名。
pub const STEP: &str = "l1";
/// 默认本底噪声上限（dBFS A）。
pub const DEFAULT_NOISE_MAX_DBFS: f64 = -70.0;
/// 默认漂移上限（样本）。
pub const DEFAULT_DRIFT_MAX_SAMPLES: f64 = 1.0;
/// 默认多文件 1 kHz 电平极差上限（dB）。
pub const DEFAULT_LEVEL_TOLERANCE_DB: f64 = 0.2;
/// 默认分析时长（秒；只取开头这么多，块谱统计已经足够）。
pub const DEFAULT_ANALYZE_SECONDS: f64 = 30.0;
/// 默认互相关搜索半径（毫秒）。
pub const DEFAULT_MAX_LAG_MS: f64 = 20.0;
/// IR 分析尾部（秒）。
pub const IR_TAIL_S: f64 = 0.5;

/// L1 配置。
#[derive(Clone, Debug, PartialEq)]
pub struct L1Config {
    /// 本底噪声上限（dBFS A；越小越严）。
    pub noise_max_dbfs: f64,
    /// IR 峰位置漂移上限（样本）。
    pub drift_max_samples: f64,
    /// 多文件 1 kHz 电平极差上限（dB）。
    pub level_tolerance_db: f64,
    /// 只分析开头这么多秒。
    pub analyze_seconds: f64,
    /// 块谱块长（帧）。
    pub block_frames: usize,
    /// 可选参考激励 WAV（有则用 IR 峰位置差算漂移）。
    pub ref_wav: Option<PathBuf>,
    /// 互相关搜索半径（毫秒）。
    pub max_lag_ms: f64,
}

impl Default for L1Config {
    fn default() -> Self {
        Self {
            noise_max_dbfs: DEFAULT_NOISE_MAX_DBFS,
            drift_max_samples: DEFAULT_DRIFT_MAX_SAMPLES,
            level_tolerance_db: DEFAULT_LEVEL_TOLERANCE_DB,
            analyze_seconds: DEFAULT_ANALYZE_SECONDS,
            block_frames: DEFAULT_BLOCK_FRAMES,
            ref_wav: None,
            max_lag_ms: DEFAULT_MAX_LAG_MS,
        }
    }
}

/// 单个文件的 L1 测量。
#[derive(Clone, Debug, PartialEq)]
pub struct L1File {
    /// 文件路径（显示用）。
    pub path: String,
    /// 文件 sha256。
    pub sha256: String,
    /// 采样率（Hz）。
    pub sample_rate_hz: f64,
    /// 源文件声道数。
    pub channels: u16,
    /// 时长（秒）。
    pub duration_s: f64,
    /// 参与分析的帧数。
    pub analyzed_frames: usize,
    /// 块数。
    pub blocks: usize,
    /// 本底噪声（dBFS A，最安静的 5% 块 = 安静段）。
    pub noise_floor_dbfs_a: f64,
    /// 块中位数电平（dBFS A；仅记录，有激励时会明显偏高）。
    pub noise_floor_median_dbfs_a: f64,
    /// 本底噪声（dBFS Z，块中位数；仅记录，不参与判定）。
    pub noise_floor_dbfs_z: f64,
    /// 1 kHz 1/3 oct 带电平（dBFS）。
    pub level_1k_dbfs: f64,
    /// 全段 RMS（dBFS）。
    pub rms_dbfs: f64,
    /// 全段峰值（dBFS）。
    pub peak_dbfs: f64,
    /// 带中心（Hz）。
    pub band_centers_hz: Vec<f64>,
    /// 每带电平（dBFS）。
    pub band_levels_dbfs: Vec<f64>,
}

/// 一对文件的重复性比较。
#[derive(Clone, Debug, PartialEq)]
pub struct RepeatPair {
    /// 基准文件下标。
    pub from: usize,
    /// 对比文件下标。
    pub to: usize,
    /// 漂移（样本；相对基准）。
    pub drift_samples: f64,
    /// 1 kHz 电平差（dB）。
    pub level_diff_db: f64,
}

/// 多文件重复性。
#[derive(Clone, Debug, PartialEq)]
pub struct L1Repeatability {
    /// 漂移算法：ir_peak（有 --ref-wav）或 xcorr（无参考）。
    pub method: &'static str,
    /// 最大漂移（样本）。
    pub drift_samples: f64,
    /// 最大漂移（毫秒）。
    pub drift_ms: f64,
    /// 1 kHz 电平极差（dB）。
    pub level_1k_spread_db: f64,
    /// 逐对明细。
    pub pairs: Vec<RepeatPair>,
}

/// L1 结论。
#[derive(Clone, Debug, PartialEq)]
pub struct L1Outcome {
    /// 逐文件测量。
    pub files: Vec<L1File>,
    /// 多文件重复性（只有一个文件时为 None）。
    pub repeatability: Option<L1Repeatability>,
    /// 判据。
    pub checks: Vec<Check>,
    /// 告警。
    pub warnings: Vec<String>,
}

impl L1Outcome {
    /// 判据是否全过。
    pub fn pass(&self) -> bool {
        all_pass(&self.checks)
    }

    /// criteria JSON。
    pub fn criteria_json(&self, config: &L1Config) -> Value {
        let drift_metric = if config.ref_wav.is_some() {
            "参考激励反卷积 IR 直达声峰位置差（前 100 ms argmax）"
        } else {
            "两段采集归一化互相关峰位差（无 --ref-wav 时的等价口径）"
        };
        json!({
            "noise_max_dbfs": config.noise_max_dbfs,
            "noise_metric": "A 计权块均方里最安静的 5% 块的平均（避开激励块；IEC 61672 解析式，1 kHz 归一 0 dB）",
            "drift_max_samples": config.drift_max_samples,
            "drift_metric": drift_metric,
            "level_tolerance_db": config.level_tolerance_db,
            "level_metric": "1/3 oct 带（中心 1000 Hz）块中位数电平的多文件极差",
            "dbfs_reference": "0 dBFS = 满幅正弦 RMS",
            "block_frames": config.block_frames,
            "analyze_seconds": config.analyze_seconds,
            "checks": checks_json(&self.checks),
        })
    }

    /// measurements JSON。
    pub fn measurements_json(&self) -> Value {
        let files: Vec<Value> = self
            .files
            .iter()
            .map(|file| {
                json!({
                    "path": file.path,
                    "sha256": file.sha256,
                    "sample_rate_hz": file.sample_rate_hz,
                    "channels": file.channels,
                    "duration_s": file.duration_s,
                    "analyzed_frames": file.analyzed_frames,
                    "blocks": file.blocks,
                    "noise_floor_dbfs_a": file.noise_floor_dbfs_a,
                    "noise_floor_median_dbfs_a": file.noise_floor_median_dbfs_a,
                    "noise_floor_dbfs_z": file.noise_floor_dbfs_z,
                    "level_1k_dbfs": file.level_1k_dbfs,
                    "rms_dbfs": file.rms_dbfs,
                    "peak_dbfs": file.peak_dbfs,
                })
            })
            .collect();
        let repeatability = match &self.repeatability {
            Some(repeat) => json!({
                "method": repeat.method,
                "drift_samples": repeat.drift_samples,
                "drift_ms": repeat.drift_ms,
                "level_1k_spread_db": repeat.level_1k_spread_db,
                "pairs": repeat.pairs.iter().map(|pair| json!({
                    "from": pair.from,
                    "to": pair.to,
                    "drift_samples": pair.drift_samples,
                    "level_diff_db": pair.level_diff_db,
                })).collect::<Vec<_>>(),
            }),
            None => Value::Null,
        };
        json!({
            "files": files,
            "repeatability": repeatability,
            "band_centers_hz": self.files.first().map(|file| file.band_centers_hz.clone()),
            "band_levels_dbfs": self
                .files
                .iter()
                .map(|file| file.band_levels_dbfs.clone())
                .collect::<Vec<_>>(),
        })
    }

    /// 证据 CSV：每带电平（行 = 带中心，列 = 文件）。
    pub fn bands_csv(&self) -> String {
        let mut out = String::from("center_hz");
        for file in &self.files {
            out.push(',');
            out.push_str(&file_label(&file.path));
        }
        out.push('\n');
        if let Some(first) = self.files.first() {
            for (index, center) in first.band_centers_hz.iter().enumerate() {
                out.push_str(&format!("{center:.4}"));
                for file in &self.files {
                    let level = file
                        .band_levels_dbfs
                        .get(index)
                        .copied()
                        .unwrap_or(f64::NAN);
                    out.push(',');
                    out.push_str(&format!("{level:.3}"));
                }
                out.push('\n');
            }
        }
        out
    }
}

/// 文件短标签（去掉目录与扩展名）。
pub fn file_label(path: &str) -> String {
    Path::new(path)
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string())
}

/// L1 主入口：读 WAV -> 逐文件块谱 -> 重复性 -> 判据。
pub fn analyze(paths: &[PathBuf], config: &L1Config) -> StepResult<L1Outcome> {
    if paths.is_empty() {
        return Err(StepError::usage(
            "l1 needs at least one --wav (or --record-seconds/--cmd writing one)",
        ));
    }
    if config.analyze_seconds <= 0.0 {
        return Err(StepError::usage("--analyze-seconds must be > 0"));
    }
    let centers = analysis::third_octave_centers();
    let reference: Option<Vec<f64>> = match &config.ref_wav {
        Some(path) => {
            let wav = read_wav(path)?;
            if wav.samples.len() < 1024 {
                return Err(StepError::input(format!(
                    "{}: reference wav is shorter than 1024 samples",
                    path.display()
                )));
            }
            Some(wav.samples)
        }
        None => None,
    };
    let mut files = Vec::with_capacity(paths.len());
    let mut samples_per_file: Vec<Vec<f64>> = Vec::with_capacity(paths.len());
    let mut warnings = Vec::new();
    for path in paths {
        let wav = read_wav(path)?;
        let sample_rate = wav.sample_rate_hz;
        if sample_rate <= 0.0 {
            return Err(StepError::input(format!(
                "{}: sample rate is zero",
                path.display()
            )));
        }
        let mut limit = wav.samples.len();
        if config.analyze_seconds.is_finite() {
            let cap = (config.analyze_seconds * sample_rate) as usize;
            limit = limit.min(cap.max(1));
        }
        if limit < config.block_frames {
            return Err(StepError::input(format!(
                "{}: {} samples is shorter than one analysis block ({} frames)",
                path.display(),
                limit,
                config.block_frames
            )));
        }
        let samples: Vec<f64> = wav.samples[..limit].to_vec();
        let stats = analysis::analyze_blocks(&samples, sample_rate, &centers, config.block_frames)
            .map_err(StepError::input)?;
        let band_levels = stats.band_levels_dbfs();
        let band_1k = centers
            .iter()
            .position(|center| (*center - 1_000.0).abs() < 1.0)
            .ok_or_else(|| StepError::input("no 1 kHz band in centers table"))?;
        let peak = analysis::peak_abs(&samples);
        let level_1k = stats.band_level_dbfs(band_1k);
        if level_1k < -90.0 {
            warnings.push(format!(
                "{}: 1 kHz 带电平 {level_1k:.3} dBFS，几乎无能量（检查激励/增益）",
                path.display()
            ));
        }
        files.push(L1File {
            path: path.display().to_string(),
            sha256: file_sha256(path)?,
            sample_rate_hz: sample_rate,
            channels: wav.channels,
            duration_s: wav.samples.len() as f64 / sample_rate,
            analyzed_frames: samples.len(),
            blocks: stats.blocks(),
            noise_floor_dbfs_a: stats.noise_floor_dbfs_a(),
            noise_floor_median_dbfs_a: stats.noise_floor_median_dbfs_a(),
            noise_floor_dbfs_z: stats.noise_floor_dbfs_z(),
            level_1k_dbfs: level_1k,
            rms_dbfs: analysis::dbfs_from_mean_square(analysis::mean_square(&samples)),
            peak_dbfs: analysis::dbfs_from_mean_square(peak * peak),
            band_centers_hz: centers.clone(),
            band_levels_dbfs: band_levels,
        });
        samples_per_file.push(samples);
    }
    for pair in files.windows(2) {
        if (pair[0].sample_rate_hz - pair[1].sample_rate_hz).abs() > 1e-9 {
            return Err(StepError::input(format!(
                "sample rate mismatch: {} Hz vs {} Hz",
                pair[0].sample_rate_hz, pair[1].sample_rate_hz
            )));
        }
    }
    let repeatability =
        compute_repeatability(&files, &samples_per_file, reference.as_deref(), config)?;
    let checks = build_checks(&files, repeatability.as_ref(), config);
    if let Some(repeat) = &repeatability {
        if repeat.level_1k_spread_db > config.level_tolerance_db {
            warnings.push(format!(
                "1 kHz 电平极差 {} dB 超过 {} dB：多次采集的增益/位置/时钟可能不同",
                repeat.level_1k_spread_db, config.level_tolerance_db
            ));
        }
    }
    Ok(L1Outcome {
        files,
        repeatability,
        checks,
        warnings,
    })
}

fn compute_repeatability(
    files: &[L1File],
    samples: &[Vec<f64>],
    reference: Option<&[f64]>,
    config: &L1Config,
) -> StepResult<Option<L1Repeatability>> {
    if files.len() < 2 {
        return Ok(None);
    }
    let sample_rate = files[0].sample_rate_hz;
    let max_lag = ((config.max_lag_ms / 1000.0) * sample_rate)
        .round()
        .max(1.0) as usize;

    // 有参考激励：每个文件反卷积出 IR，取前 100 ms 的绝对峰位置。
    let peaks: Option<Vec<f64>> = match reference {
        Some(reference) => {
            let tail_frames = (IR_TAIL_S * sample_rate) as usize;
            let mut offsets = Vec::with_capacity(samples.len());
            for samples in samples {
                let take = samples.len().min(reference.len() + tail_frames);
                let ir =
                    analysis::deconvolve_capture(&samples[..take], reference, tail_frames, 1e-5);
                let search = ((0.1 * sample_rate) as usize).max(1).min(ir.len());
                offsets.push(analysis::find_peak(&ir, search) as f64);
            }
            Some(offsets)
        }
        None => None,
    };

    let method = if peaks.is_some() { "ir_peak" } else { "xcorr" };
    let mut pairs = Vec::new();
    let mut drift_max = 0.0f64;
    for from in 0..files.len() {
        for to in (from + 1)..files.len() {
            let drift = match &peaks {
                Some(offsets) => (offsets[to] - offsets[from]).abs(),
                None => {
                    let lag = analysis::xcorr_lag(&samples[from], &samples[to], max_lag)
                        .ok_or_else(|| {
                            StepError::input(format!(
                                "xcorr failed between {} and {}",
                                files[from].path, files[to].path
                            ))
                        })?;
                    lag.abs()
                }
            };
            if !drift.is_finite() {
                return Err(StepError::input("drift is not finite"));
            }
            let level_diff = (files[to].level_1k_dbfs - files[from].level_1k_dbfs).abs();
            drift_max = drift_max.max(drift);
            pairs.push(RepeatPair {
                from,
                to,
                drift_samples: drift,
                level_diff_db: level_diff,
            });
        }
    }
    let levels: Vec<f64> = files.iter().map(|file| file.level_1k_dbfs).collect();
    let spread = levels
        .iter()
        .fold(f64::NEG_INFINITY, |acc, value| acc.max(*value))
        - levels
            .iter()
            .fold(f64::INFINITY, |acc, value| acc.min(*value));
    Ok(Some(L1Repeatability {
        method,
        drift_samples: drift_max,
        drift_ms: drift_max / sample_rate * 1000.0,
        level_1k_spread_db: spread,
        pairs,
    }))
}

fn build_checks(
    files: &[L1File],
    repeatability: Option<&L1Repeatability>,
    config: &L1Config,
) -> Vec<Check> {
    let mut checks = Vec::new();
    for file in files {
        checks.push(Check::max(
            format!("noise_floor_dbfs_a[{}]", file_label(&file.path)),
            file.noise_floor_dbfs_a,
            config.noise_max_dbfs,
            "A 计权最安静 5% 块（dBFS，0 dBFS = 满幅正弦 RMS）",
        ));
    }
    if let Some(repeat) = repeatability {
        checks.push(Check::max(
            "drift_samples",
            repeat.drift_samples,
            config.drift_max_samples,
            if repeat.method == "ir_peak" {
                "参考激励 IR 直达声峰位置差（样本）"
            } else {
                "互相关峰位差（样本）"
            },
        ));
        checks.push(Check::max(
            "level_1k_spread_db",
            repeat.level_1k_spread_db,
            config.level_tolerance_db,
            "多文件 1 kHz 带电平极差（dB）",
        ));
    }
    checks
}

/// markdown 报告。
pub fn report_markdown(
    outcome: &L1Outcome,
    config: &L1Config,
    artifacts: &[super::Artifact],
) -> String {
    let pass = outcome.pass();
    let mut out = super::md_header(STEP, pass, "L1 采集链自检");
    out.push_str("## 判据\n\n");
    out.push_str(&super::md_checks_table(&outcome.checks));
    out.push_str("\n## 逐文件测量\n\n");
    out.push_str("| 文件 | 采样率 | 时长 s | 本底 dBFS(A) | 本底中位 dBFS(A) | 1 kHz dBFS | RMS dBFS | 峰值 dBFS |\n");
    out.push_str("| --- | --- | --- | --- | --- | --- | --- | --- |\n");
    for (index, file) in outcome.files.iter().enumerate() {
        out.push_str(&format!(
            "| {} ({}) | {:.0} | {:.2} | {} | {} | {} | {} | {} |\n",
            file_label(&file.path),
            index,
            file.sample_rate_hz,
            file.duration_s,
            super::num(file.noise_floor_dbfs_a),
            super::num(file.noise_floor_median_dbfs_a),
            super::num(file.level_1k_dbfs),
            super::num(file.rms_dbfs),
            super::num(file.peak_dbfs),
        ));
    }
    if let Some(repeat) = &outcome.repeatability {
        out.push_str("\n## 多文件重复性\n\n");
        out.push_str(&super::md_kv(&[
            ("method", repeat.method.to_string()),
            (
                "最大漂移",
                format!("{} 样本", super::num(repeat.drift_samples)),
            ),
            ("最大漂移", format!("{} ms", super::num(repeat.drift_ms))),
            (
                "1 kHz 电平极差",
                format!("{} dB", super::num(repeat.level_1k_spread_db)),
            ),
        ]));
        out.push_str(
            "\n| 基准 | 对比 | 漂移（样本） | 1 kHz 电平差 dB |\n| --- | --- | --- | --- |\n",
        );
        for pair in &repeat.pairs {
            out.push_str(&format!(
                "| {} | {} | {} | {} |\n",
                pair.from,
                pair.to,
                super::num(pair.drift_samples),
                super::num(pair.level_diff_db)
            ));
        }
    }
    out.push_str("\n## 口径\n\n");
    out.push_str("- 0 dBFS = 满幅正弦（峰值 1.0）的 RMS；-20 dBFS 振幅正弦读 -20.000 dBFS。\n");
    out.push_str(
        "- 本底噪声 = 逐块 A 计权均方的块中位数（Hann 窗、50% overlap），不是严格 SPL 计权。\n",
    );
    out.push_str("- 1 kHz 电平 = 1/3 oct 带块中位数；不做绝对 SPL 校准（dBFS，不是 dBA SPL）。\n");
    out.push_str(&format!(
        "- 分析块长 {} 帧，分析时长上限 {} s。\n\n",
        config.block_frames, config.analyze_seconds
    ));
    if !outcome.warnings.is_empty() {
        out.push_str("## 告警\n\n");
        for warning in &outcome.warnings {
            out.push_str(&format!("- {warning}\n"));
        }
        out.push('\n');
    }
    out.push_str("## 产物\n\n");
    out.push_str(&super::md_artifacts_table(artifacts));
    out
}
