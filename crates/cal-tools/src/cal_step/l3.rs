//! L3：分频 / FIR 判据（交叉点电平差、两侧斜率、群延迟恒定）。
//!
//! 输入：两个 WAV（低音支路 + 高音支路），各自是"该支路的冲激响应"或"该支路扫频录音 + --ref-wav"。
//! 单文件模式（只给一个 --wav）时按全频响应检查交叉点连续性与群延迟恒定，不判两侧斜率（无法分离支路）。
//!
//! 判据（默认值，全部可被 CLI 覆盖）：
//!
//! - 交叉点两侧差 <= 1 dB（各自相对本身通带电平，在 fc 处的手递差）；
//! - 斜率偏差 <= 2 dB/oct（低音支路 fc*2..fc*4 的 -24 dB/oct，高音支路 fc/4..fc/2 的 +24 dB/oct）；
//! - 群延迟恒定 <= 0.2 ms（各自通带窗内群延迟极差）。
//!
//! 全部离线：只读 WAV，不发声、不碰设备。

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::analysis;
use super::{all_pass, checks_json, file_sha256, read_wav, Check, StepError, StepResult};

/// step 名。
pub const STEP: &str = "l3";
/// 默认交叉点电平差上限（dB）。
pub const DEFAULT_LEVEL_TOLERANCE_DB: f64 = 1.0;
/// 默认斜率偏差上限（dB/oct）。
pub const DEFAULT_SLOPE_TOLERANCE_DB_OCT: f64 = 2.0;
/// 默认群延迟恒定性上限（ms）。
pub const DEFAULT_GD_TOLERANCE_MS: f64 = 0.2;
/// 默认低音支路斜率目标（dB/oct，LR4）。
pub const DEFAULT_LOW_SLOPE_DB_OCT: f64 = -24.0;
/// 默认高音支路斜率目标（dB/oct，LR4）。
pub const DEFAULT_HIGH_SLOPE_DB_OCT: f64 = 24.0;
/// 默认 IR 分析长度（秒）。
pub const DEFAULT_IR_SECONDS: f64 = 0.5;
/// 频率网格分辨率（octave）。
pub const GRID_OCTAVE: f64 = 1.0 / 24.0;
/// 分析频率下界（Hz）。
pub const MIN_FREQ_HZ: f64 = 20.0;
/// 分析频率上界（Hz；同时受 Nyquist 限制）。
pub const MAX_FREQ_HZ: f64 = 20_000.0;
/// IR 峰值前保留（毫秒）。
pub const IR_PRE_MS: f64 = 2.0;
/// 反卷积尾部（秒）。
pub const DECONV_TAIL_S: f64 = 0.2;

/// 支路角色。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// 低音支路（低通侧）。
    Low,
    /// 高音支路（高通侧）。
    High,
    /// 单文件全频模式。
    Full,
}

impl Role {
    /// 字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Low => "low",
            Role::High => "high",
            Role::Full => "full",
        }
    }

    /// 解析 CLI 上的 low= / high= 前缀。
    pub fn parse_prefix(raw: &str) -> Option<Self> {
        match raw {
            "low" => Some(Role::Low),
            "high" => Some(Role::High),
            "full" => Some(Role::Full),
            _ => None,
        }
    }
}

/// L3 配置。
#[derive(Clone, Debug, PartialEq)]
pub struct L3Config {
    /// 交叉点频率（Hz）。
    pub crossover_hz: f64,
    /// 可选参考激励 WAV（有则把 WAV 当扫频录音反卷积；无则把 WAV 当 IR）。
    pub ref_wav: Option<PathBuf>,
    /// 低音支路斜率目标（dB/oct）。
    pub low_slope_db_oct: f64,
    /// 高音支路斜率目标（dB/oct）。
    pub high_slope_db_oct: f64,
    /// 斜率偏差上限（dB/oct）。
    pub slope_tolerance_db_oct: f64,
    /// 交叉点电平差上限（dB）。
    pub level_tolerance_db: f64,
    /// 群延迟极差上限（ms）。
    pub gd_tolerance_ms: f64,
    /// IR 分析长度（秒）。
    pub ir_seconds: f64,
}

impl Default for L3Config {
    fn default() -> Self {
        Self {
            crossover_hz: 80.0,
            ref_wav: None,
            low_slope_db_oct: DEFAULT_LOW_SLOPE_DB_OCT,
            high_slope_db_oct: DEFAULT_HIGH_SLOPE_DB_OCT,
            slope_tolerance_db_oct: DEFAULT_SLOPE_TOLERANCE_DB_OCT,
            level_tolerance_db: DEFAULT_LEVEL_TOLERANCE_DB,
            gd_tolerance_ms: DEFAULT_GD_TOLERANCE_MS,
            ir_seconds: DEFAULT_IR_SECONDS,
        }
    }
}

/// 一条支路的测量。
#[derive(Clone, Debug, PartialEq)]
pub struct L3Band {
    /// 角色。
    pub role: &'static str,
    /// 文件路径。
    pub path: String,
    /// sha256。
    pub sha256: String,
    /// 采样率（Hz）。
    pub sample_rate_hz: f64,
    /// 时长（秒）。
    pub duration_s: f64,
    /// 输入模式（ir / deconvolved）。
    pub input_mode: &'static str,
    /// IR 峰值位置（样本）。
    pub ir_peak_index: usize,
    /// 通带中位电平（dB，未归一）。
    pub passband_db: f64,
    /// 交叉点处电平（dB）。
    pub at_crossover_db: f64,
    /// 交叉点处相对通带电平（dB）。
    pub at_crossover_rel_db: f64,
    /// 斜率（dB/oct；低音 = mag(4fc)-mag(2fc)，高音 = mag(fc/2)-mag(fc/4)）。
    pub slope_db_oct: f64,
    /// 通带窗（Hz）。
    pub gd_window_hz: [f64; 2],
    /// 群延迟中位数（ms）。
    pub group_delay_median_ms: f64,
    /// 群延迟极差（ms）。
    pub group_delay_variation_ms: f64,
    /// 曲线（freq, mag_db, gd_ms）——写 CSV 证据。
    pub curve: Vec<[f64; 3]>,
}

/// L3 结论。
#[derive(Clone, Debug, PartialEq)]
pub struct L3Outcome {
    /// 输入模式：two_band / full_range。
    pub mode: &'static str,
    /// 交叉点（Hz）。
    pub crossover_hz: f64,
    /// 逐支路测量。
    pub bands: Vec<L3Band>,
    /// 交叉点两侧电平差（dB；two_band 用相对通带，full_range 用 fc 两侧 1/3 oct）。
    pub crossover_level_diff_db: f64,
    /// 斜率偏差（dB/oct；每支路一个）。
    pub slope_deviation_db_oct: Vec<f64>,
    /// 群延迟极差（ms；每支路一个）。
    pub group_delay_variation_ms: Vec<f64>,
    /// 判据。
    pub checks: Vec<Check>,
    /// 告警。
    pub warnings: Vec<String>,
}

impl L3Outcome {
    /// 判据是否全过。
    pub fn pass(&self) -> bool {
        all_pass(&self.checks)
    }

    /// criteria JSON。
    pub fn criteria_json(&self, config: &L3Config) -> Value {
        json!({
            "crossover_hz": config.crossover_hz,
            "mode": self.mode,
            "level_tolerance_db": config.level_tolerance_db,
            "level_metric": if self.mode == "two_band" {
                "两支路在 fc 处的绝对电平差（同一采集增益下才有意义）"
            } else {
                "fc 两侧 1/3 oct（fc*2^(1/3) 与 fc*2^(-1/3)）的幅度差"
            },
            "slope_tolerance_db_oct": config.slope_tolerance_db_oct,
            "low_slope_db_oct": config.low_slope_db_oct,
            "high_slope_db_oct": config.high_slope_db_oct,
            "slope_metric": "低音 fc*2..fc*4、高音 fc/4..fc/2 的每 octave 幅度差",
            "gd_tolerance_ms": config.gd_tolerance_ms,
            "gd_metric": "各自通带窗内群延迟（-dphi/domega）极差",
            "ir_seconds": config.ir_seconds,
            "grid_octave": GRID_OCTAVE,
            "checks": checks_json(&self.checks),
        })
    }

    /// measurements JSON。
    pub fn measurements_json(&self) -> Value {
        json!({
            "mode": self.mode,
            "crossover_hz": self.crossover_hz,
            "crossover_level_diff_db": self.crossover_level_diff_db,
            "bands": self.bands.iter().map(|band| json!({
                "role": band.role,
                "path": band.path,
                "sha256": band.sha256,
                "sample_rate_hz": band.sample_rate_hz,
                "duration_s": band.duration_s,
                "input_mode": band.input_mode,
                "ir_peak_index": band.ir_peak_index,
                "passband_db": band.passband_db,
                "at_crossover_db": band.at_crossover_db,
                "at_crossover_rel_db": band.at_crossover_rel_db,
                "slope_db_oct": band.slope_db_oct,
                "gd_window_hz": band.gd_window_hz,
                "group_delay_median_ms": band.group_delay_median_ms,
                "group_delay_variation_ms": band.group_delay_variation_ms,
            })).collect::<Vec<_>>(),
            "slope_deviation_db_oct": self.slope_deviation_db_oct,
            "group_delay_variation_ms": self.group_delay_variation_ms,
        })
    }

    /// 频响证据 CSV。
    pub fn response_csv(&self) -> String {
        let mut out = String::from("freq_hz");
        for band in &self.bands {
            out.push_str(&format!(",mag_{}_db,gd_{}_ms", band.role, band.role));
        }
        out.push('\n');
        let rows = self.bands.first().map(|band| band.curve.len()).unwrap_or(0);
        for row in 0..rows {
            let first = self.bands.first().and_then(|band| band.curve.get(row));
            let Some(first) = first else { break };
            out.push_str(&format!("{:.4}", first[0]));
            for band in &self.bands {
                match band.curve.get(row) {
                    Some(point) => out.push_str(&format!(",{:.4},{:.6}", point[1], point[2])),
                    None => out.push_str(",,"),
                }
            }
            out.push('\n');
        }
        out
    }
}

/// 载入后的一条支路 IR。
struct LoadedIr {
    sample_rate_hz: f64,
    duration_s: f64,
    channels: u16,
    ir: Vec<f64>,
    input_mode: &'static str,
    peak_index: usize,
}

/// 载入一条支路的 IR（IR 模式直接截取，扫频模式反卷积）。
fn load_ir(path: &Path, config: &L3Config) -> StepResult<LoadedIr> {
    let wav = read_wav(path)?;
    let sample_rate_hz = wav.sample_rate_hz;
    if sample_rate_hz <= 0.0 {
        return Err(StepError::input(format!(
            "{}: sample rate is zero",
            path.display()
        )));
    }
    let duration = wav.samples.len() as f64 / sample_rate_hz;
    let ir_limit = (config.ir_seconds * sample_rate_hz) as usize;
    match &config.ref_wav {
        Some(reference_path) => {
            let reference_wav = read_wav(reference_path)?;
            if (reference_wav.sample_rate_hz - sample_rate_hz).abs() > 1e-9 {
                return Err(StepError::input(format!(
                    "reference sample rate {} Hz != {} Hz",
                    reference_wav.sample_rate_hz, sample_rate_hz
                )));
            }
            let pad = ((0.002 * sample_rate_hz) as usize).max(1);
            let reference = analysis::trim_silence(&reference_wav.samples, 1e-4, pad).to_vec();
            let tail_frames = (DECONV_TAIL_S * sample_rate_hz).max(1.0) as usize;
            let onset = analysis::detect_onset(&wav.samples, sample_rate_hz);
            let start = onset.saturating_sub(((0.05 * sample_rate_hz) as usize).max(1));
            let end = wav.samples.len().min(onset + reference.len() + tail_frames);
            if end <= start + reference.len() / 2 {
                return Err(StepError::input(format!(
                    "{}: too short for one sweep around onset {onset}",
                    path.display()
                )));
            }
            let ir = analysis::deconvolve_capture(
                &wav.samples[start..end],
                &reference,
                tail_frames,
                1e-5,
            );
            let (trimmed, peak_index) =
                analysis::trim_ir(&ir, sample_rate_hz, IR_PRE_MS, config.ir_seconds);
            Ok(LoadedIr {
                sample_rate_hz,
                duration_s: duration,
                channels: wav.channels,
                ir: trimmed,
                input_mode: "deconvolved",
                peak_index,
            })
        }
        None => {
            let take = wav.samples.len().min(ir_limit.max(256));
            let ir = wav.samples[..take].to_vec();
            let peak_index = analysis::find_peak(&ir, take);
            Ok(LoadedIr {
                sample_rate_hz,
                duration_s: duration,
                channels: wav.channels,
                ir,
                input_mode: "ir",
                peak_index,
            })
        }
    }
}

fn octave_ratio(factor: f64) -> f64 {
    factor.log2()
}

/// 单条支路测量。
fn measure_band(
    role: Role,
    path: &Path,
    config: &L3Config,
    warnings: &mut Vec<String>,
) -> StepResult<L3Band> {
    let LoadedIr {
        sample_rate_hz,
        duration_s: duration,
        channels: _channels,
        ir,
        input_mode,
        peak_index,
    } = load_ir(path, config)?;
    if ir.len() < 64 {
        return Err(StepError::input(format!(
            "{}: IR too short ({} samples)",
            path.display(),
            ir.len()
        )));
    }
    let nyquist = sample_rate_hz / 2.0;
    let max_freq = MAX_FREQ_HZ.min(nyquist * 0.95);
    if config.crossover_hz <= MIN_FREQ_HZ || config.crossover_hz >= max_freq {
        return Err(StepError::usage(format!(
            "--crossover-hz {} outside analysis band ({}..{} Hz)",
            config.crossover_hz, MIN_FREQ_HZ, max_freq
        )));
    }
    let grid = analysis::log_grid(MIN_FREQ_HZ, max_freq, GRID_OCTAVE);
    let response = analysis::response_on_grid(&ir, sample_rate_hz, &grid);
    let fc = config.crossover_hz;
    let at_crossover_db = response
        .nearest(&response.magnitude_db, fc)
        .ok_or_else(|| StepError::input("no grid point at crossover"))?;

    // 通带与群延迟窗。
    let (passband_window, gd_window, slope_window) = match role {
        Role::Low => (
            [MIN_FREQ_HZ.max(fc * 0.125), fc * 0.5],
            [MIN_FREQ_HZ.max(fc * 0.125), fc],
            [fc * 2.0, fc * 4.0],
        ),
        Role::High => (
            [fc * 2.0, (fc * 4.0).min(max_freq)],
            [fc, (fc * 8.0).min(max_freq)],
            [fc * 0.25, fc * 0.5],
        ),
        Role::Full => (
            [MIN_FREQ_HZ, MIN_FREQ_HZ.max(fc * 0.5)],
            [MIN_FREQ_HZ.max(fc * 0.125), (fc * 8.0).min(max_freq)],
            [MIN_FREQ_HZ, MIN_FREQ_HZ],
        ),
    };
    let passband_db = response
        .median_magnitude_db(passband_window[0], passband_window[1])
        .ok_or_else(|| {
            StepError::input(format!(
                "{}: no grid point in passband window {:?}",
                path.display(),
                passband_window
            ))
        })?;
    let at_crossover_rel_db = at_crossover_db - passband_db;

    let slope_db_oct = if role == Role::Full {
        f64::NAN
    } else {
        let high = response
            .nearest(&response.magnitude_db, slope_window[1])
            .ok_or_else(|| StepError::input("no grid point at slope window top"))?;
        let low = response
            .nearest(&response.magnitude_db, slope_window[0])
            .ok_or_else(|| StepError::input("no grid point at slope window bottom"))?;
        if slope_window[1] > max_freq {
            warnings.push(format!(
                "{}: slope window {:?} exceeds analysis band {} Hz",
                path.display(),
                slope_window,
                max_freq
            ));
        }
        (high - low) / octave_ratio(slope_window[1] / slope_window[0])
    };
    let (group_delay_median_ms, group_delay_variation_ms) = response
        .group_delay_range_ms(gd_window[0], gd_window[1])
        .ok_or_else(|| {
            StepError::input(format!(
                "{}: no group-delay points in window {:?}",
                path.display(),
                gd_window
            ))
        })?;
    let curve: Vec<[f64; 3]> = response
        .freq_hz
        .iter()
        .zip(response.magnitude_db.iter())
        .zip(response.group_delay_ms.iter())
        .map(|((freq, magnitude), delay)| [*freq, *magnitude, *delay])
        .collect();
    Ok(L3Band {
        role: role.as_str(),
        path: path.display().to_string(),
        sha256: file_sha256(path)?,
        sample_rate_hz,
        duration_s: duration,
        input_mode,
        ir_peak_index: peak_index,
        passband_db,
        at_crossover_db,
        at_crossover_rel_db,
        slope_db_oct,
        gd_window_hz: gd_window,
        group_delay_median_ms,
        group_delay_variation_ms,
        curve,
    })
}

/// L3 主入口。inputs 为 (role, path)，顺序与 CLI 一致。
pub fn run(inputs: &[(Role, PathBuf)], config: &L3Config) -> StepResult<L3Outcome> {
    if inputs.is_empty() {
        return Err(StepError::usage("l3 needs at least one --wav"));
    }
    if inputs.len() > 2 {
        return Err(StepError::usage(
            "l3 takes at most two --wav (low then high)",
        ));
    }
    if !(config.crossover_hz.is_finite()) || config.crossover_hz <= 0.0 {
        return Err(StepError::usage("--crossover-hz must be > 0"));
    }
    if config.slope_tolerance_db_oct <= 0.0 {
        return Err(StepError::usage("--slope-tolerance-db-oct must be > 0"));
    }
    if config.level_tolerance_db <= 0.0 {
        return Err(StepError::usage("--level-tolerance-db must be > 0"));
    }
    if config.gd_tolerance_ms <= 0.0 {
        return Err(StepError::usage("--gd-tolerance-ms must be > 0"));
    }
    let mut warnings = Vec::new();
    if inputs.len() == 2 && inputs.iter().any(|(role, _)| *role == Role::Full) {
        return Err(StepError::usage(
            "full= role is only valid when a single --wav is given",
        ));
    }
    if inputs.len() == 2 {
        let roles: Vec<Role> = inputs.iter().map(|(role, _)| *role).collect();
        if roles[0] != Role::Low || roles[1] != Role::High {
            return Err(StepError::usage(
                "two --wav must be given as low then high (or low= / high=)",
            ));
        }
    }
    let mode = if inputs.len() == 1 {
        "full_range"
    } else {
        "two_band"
    };
    if inputs.len() == 1 && config.ref_wav.is_none() {
        warnings.push(
            "未给 --ref-wav：把 WAV 当作冲激响应直接做 FFT；若给的是扫频录音请补 --ref-wav"
                .to_string(),
        );
    }
    let roles: Vec<Role> = if inputs.len() == 1 {
        vec![Role::Full]
    } else {
        vec![Role::Low, Role::High]
    };
    let mut bands = Vec::with_capacity(inputs.len());
    for (index, (_role, path)) in inputs.iter().enumerate() {
        bands.push(measure_band(roles[index], path, config, &mut warnings)?);
    }

    let mut checks = Vec::new();
    let crossover_level_diff_db;
    let mut slope_deviation_db_oct = Vec::new();
    let mut group_delay_variation_ms = Vec::new();
    match mode {
        "two_band" => {
            let low = &bands[0];
            let high = &bands[1];
            // 两支路同一次采集链路下，fc 处的绝对电平应当相等（LR4 约 -6 dB、1 阶约 -3 dB）。
            // 这条同时抓住"某支路整体电平不对"的情况；两次录音增益不同时请先归一。
            crossover_level_diff_db = (low.at_crossover_db - high.at_crossover_db).abs();
            checks.push(Check::max(
                "crossover_level_diff_db",
                crossover_level_diff_db,
                config.level_tolerance_db,
                "fc 处两支路绝对电平差（dB；同一采集增益口径）",
            ));
            for (band, target) in [
                (&bands[0], config.low_slope_db_oct),
                (&bands[1], config.high_slope_db_oct),
            ] {
                let deviation = (band.slope_db_oct - target).abs();
                slope_deviation_db_oct.push(deviation);
                checks.push(Check::max(
                    format!("slope_deviation_{}_db_oct", band.role),
                    deviation,
                    config.slope_tolerance_db_oct,
                    format!("斜率 {} dB/oct 与目标 {target} dB/oct 的偏差", band.role),
                ));
            }
            for band in &bands {
                group_delay_variation_ms.push(band.group_delay_variation_ms);
                checks.push(Check::max(
                    format!("group_delay_variation_{}_ms", band.role),
                    band.group_delay_variation_ms,
                    config.gd_tolerance_ms,
                    format!("{} 通带内群延迟极差（ms）", band.role),
                ));
            }
        }
        _ => {
            let full = &bands[0];
            let max_freq = MAX_FREQ_HZ.min(full.sample_rate_hz / 2.0 * 0.95);
            let upper = (config.crossover_hz * 2.0f64.powf(1.0 / 3.0)).min(max_freq);
            let lower = (config.crossover_hz * 2.0f64.powf(-1.0 / 3.0)).max(MIN_FREQ_HZ);
            let upper_db = response_value(full, upper)?;
            let lower_db = response_value(full, lower)?;
            crossover_level_diff_db = (upper_db - lower_db).abs();
            checks.push(Check::max(
                "crossover_balance_db",
                crossover_level_diff_db,
                config.level_tolerance_db,
                "fc 两侧 1/3 oct 幅度差（dB）",
            ));
            group_delay_variation_ms.push(full.group_delay_variation_ms);
            checks.push(Check::max(
                "group_delay_variation_ms",
                full.group_delay_variation_ms,
                config.gd_tolerance_ms,
                "群延迟极差（ms）",
            ));
            slope_deviation_db_oct.push(f64::NAN);
        }
    }
    Ok(L3Outcome {
        mode,
        crossover_hz: config.crossover_hz,
        bands,
        crossover_level_diff_db,
        slope_deviation_db_oct,
        group_delay_variation_ms,
        checks,
        warnings,
    })
}

fn response_value(band: &L3Band, freq_hz: f64) -> StepResult<f64> {
    let mut best = f64::INFINITY;
    let mut value = None;
    for point in &band.curve {
        let distance = (point[0] - freq_hz).abs();
        if distance < best {
            best = distance;
            value = Some(point[1]);
        }
    }
    value.ok_or_else(|| StepError::input("empty response curve"))
}

/// markdown 报告。
pub fn report_markdown(
    outcome: &L3Outcome,
    config: &L3Config,
    artifacts: &[super::Artifact],
) -> String {
    let mut out = super::md_header(STEP, outcome.pass(), "L3 分频 / FIR 判据");
    out.push_str("## 判据\n\n");
    out.push_str(&super::md_checks_table(&outcome.checks));
    out.push_str("\n## 输入\n\n");
    out.push_str(&super::md_kv(&[
        ("模式", outcome.mode.to_string()),
        ("交叉点 Hz", super::num(outcome.crossover_hz)),
        (
            "参考激励",
            config
                .ref_wav
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "无（WAV 直接当 IR）".to_string()),
        ),
    ]));
    out.push_str("\n## 支路测量\n\n");
    out.push_str("| 支路 | 输入 | 通带 dB | fc 处 dB | fc 相对通带 dB | 斜率 dB/oct | GD 窗 Hz | GD 中位 ms | GD 极差 ms |\n");
    out.push_str("| --- | --- | --- | --- | --- | --- | --- | --- | --- |\n");
    for band in &outcome.bands {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {}..{} | {} | {} |\n",
            band.role,
            band.input_mode,
            super::num(band.passband_db),
            super::num(band.at_crossover_db),
            super::num(band.at_crossover_rel_db),
            super::num(band.slope_db_oct),
            super::num(band.gd_window_hz[0]),
            super::num(band.gd_window_hz[1]),
            super::num(band.group_delay_median_ms),
            super::num(band.group_delay_variation_ms),
        ));
    }
    out.push_str("\n## 汇总\n\n");
    out.push_str(&super::md_kv(&[
        (
            "交叉点电平差 dB",
            super::num(outcome.crossover_level_diff_db),
        ),
        (
            "斜率偏差 dB/oct",
            outcome
                .slope_deviation_db_oct
                .iter()
                .map(|value| super::num(*value))
                .collect::<Vec<_>>()
                .join(" / "),
        ),
        (
            "GD 极差 ms",
            outcome
                .group_delay_variation_ms
                .iter()
                .map(|value| super::num(*value))
                .collect::<Vec<_>>()
                .join(" / "),
        ),
    ]));
    out.push_str("\n## 口径\n\n");
    out.push_str("- 频响：IR 的 rfft（补零到 >= 2 倍长度保证相位不缠绕），网格 1/24 oct。\n");
    out.push_str(
        "- 斜率：低音 fc*2..fc*4、高音 fc/4..fc/2 的每 octave 幅度差（渐近区，不含通带平段）。\n",
    );
    out.push_str("- 群延迟：-dphi/domega 在各自通带窗内的极差；单文件模式窗覆盖 fc 附近。\n\n");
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
