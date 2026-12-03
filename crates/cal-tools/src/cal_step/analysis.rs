//! 离线分析数学：块谱/带电平、A 计权、互相关、IR 频响与群延迟、扫频参考合成。
//!
//! 全部只用 std + khaen-calibration 的 microfft/ir_extract，纯离线、确定性，不碰设备。
//!
//! dBFS 口径（三步统一，报告里也会写）：
//!   0 dBFS = 满幅正弦（峰值 1.0）的 RMS；即某段样本均方为 p 时电平 = 10*log10(2p)。
//!   因此满幅 1 kHz 正弦读 0.000 dBFS；-20 dBFS 振幅正弦读 -20.000 dBFS。
//!   A 计权用 IEC 61672 解析式（1 kHz 归一为 0 dB），在频域把功率乘以 |H_A(f)|^2。

use std::f64::consts::PI;

use khaen_calibration::microfft::{irfft, next_pow2_at_least, rfft, C64};

/// dBFS 下限（全零段）。
pub const DBFS_FLOOR: f64 = -200.0;

/// 0 dBFS = 满幅正弦 RMS；均方 p -> 10log10(2p)。
pub fn dbfs_from_mean_square(power: f64) -> f64 {
    if power <= 0.0 || !power.is_finite() {
        return DBFS_FLOOR;
    }
    (10.0 * (2.0 * power).log10()).max(DBFS_FLOOR)
}

/// 均方（时间域）。
pub fn mean_square(samples: &[f64]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    samples.iter().map(|value| value * value).sum::<f64>() / samples.len() as f64
}

/// 峰值绝对值。
pub fn peak_abs(samples: &[f64]) -> f64 {
    samples
        .iter()
        .fold(0.0f64, |acc, value| acc.max(value.abs()))
}

/// A 计权（IEC 61672 解析近似；1 kHz 归一 0 dB）。返回 dB。
pub fn a_weight_db(freq_hz: f64) -> f64 {
    if freq_hz <= 1.0 {
        return -200.0;
    }
    let f2 = freq_hz * freq_hz;
    let c1 = 20.6f64 * 20.6;
    let c2 = 107.7f64 * 107.7;
    let c3 = 737.9f64 * 737.9;
    let c4 = 12_194.0f64 * 12_194.0;
    let numerator = c4 * f2 * f2;
    let denominator = (f2 + c1) * ((f2 + c2) * (f2 + c3)).sqrt() * (f2 + c4);
    let gain_db = 20.0 * (numerator / denominator).log10() + 2.0;
    gain_db.max(-200.0)
}

/// 1/3 oct 带中心频率（沿用 plan_levels 的 30 个中心）。
pub fn third_octave_centers() -> Vec<f64> {
    khaen_calibration::plan_levels::DEFAULT_CENTERS_HZ.to_vec()
}

/// 以 center 为中心的 1/3 oct 带上下边（含）。
pub fn third_octave_edges(center_hz: f64) -> (f64, f64) {
    (
        center_hz * 2.0f64.powf(-1.0 / 6.0),
        center_hz * 2.0f64.powf(1.0 / 6.0),
    )
}

/// 对数频率网格（含端点；step_octave 为每格 octave 数）。
pub fn log_grid(fmin: f64, fmax: f64, step_octave: f64) -> Vec<f64> {
    if !(fmin.is_finite() && fmax.is_finite() && step_octave.is_finite())
        || fmin <= 0.0
        || fmax < fmin
        || step_octave <= 0.0
    {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut index = 0usize;
    loop {
        let freq = fmin * 2.0f64.powf(index as f64 * step_octave);
        if freq > fmax * (1.0 + 1e-12) {
            break;
        }
        out.push(freq);
        index += 1;
        if index > 100_000 {
            break;
        }
    }
    if let Some(last) = out.last() {
        if (last - fmax).abs() > 1e-9 {
            out.push(fmax);
        }
    }
    out
}

fn median_of(values: &mut [f64]) -> f64 {
    if values.is_empty() {
        return f64::NAN;
    }
    values.sort_by(|left, right| left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal));
    let middle = values.len() / 2;
    if values.len() % 2 == 1 {
        values[middle]
    } else {
        0.5 * (values[middle - 1] + values[middle])
    }
}

/// 中位数（会排序副本）。
pub fn median(values: &[f64]) -> f64 {
    let mut owned = values.to_vec();
    median_of(&mut owned)
}

/// L1 本底噪声取样：最安静的这一比例块（至少 1 块）取平均。
pub const QUIET_BLOCK_FRACTION: f64 = 0.05;

/// 安静段功率：按块功率升序取最安静的 max(1, 5%) 块求平均。
///
/// 用"最安静块"而不是中位数/分位插值：L1 文件里常常是"先静音再放激励"，
/// 中位数会被激励块拉高；线性插值在功率域跨几个数量级时会严重虚高（实测过）。
/// 精确为零的块（数字静音/掉采样）不计入，避免一整块 0 把本底拉到 -200 dBFS。
pub fn quiet_power(values: &[f64]) -> f64 {
    let mut positive: Vec<f64> = values
        .iter()
        .copied()
        .filter(|value| value.is_finite() && *value > 0.0)
        .collect();
    if positive.is_empty() {
        return 0.0;
    }
    positive.sort_by(|left, right| left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal));
    let count = ((positive.len() as f64 * QUIET_BLOCK_FRACTION) as usize).max(1);
    let slice = &positive[..count];
    slice.iter().sum::<f64>() / count as f64
}

// ---------------------------------------------------------------------------
// 块谱 / 带电平
// ---------------------------------------------------------------------------

/// 逐块谱统计（每块一行：Z 均方、A 计权均方、各 1/3 oct 带均方）。
#[derive(Clone, Debug, PartialEq)]
pub struct BlockStats {
    /// 每块的 Z 计权均方。
    pub mean_square_z: Vec<f64>,
    /// 每块的 A 计权均方（已乘 |H_A|^2）。
    pub mean_square_a: Vec<f64>,
    /// 每块各带均方 [block][band]。
    pub band_power: Vec<Vec<f64>>,
    /// 带中心频率。
    pub band_centers_hz: Vec<f64>,
}

impl BlockStats {
    /// 块数。
    pub fn blocks(&self) -> usize {
        self.mean_square_z.len()
    }

    /// 安静段（最安静的 5% 块）A 计权均方 -> dBFS(A)：L1 的本底噪声口径。
    pub fn noise_floor_dbfs_a(&self) -> f64 {
        dbfs_from_mean_square(quiet_power(&self.mean_square_a))
    }

    /// 中位数块 A 计权均方 -> dBFS(A)：记录用（有激励的块会被算进来）。
    pub fn noise_floor_median_dbfs_a(&self) -> f64 {
        dbfs_from_mean_square(median(&self.mean_square_a))
    }

    /// 安静段（最安静的 5% 块）Z 计权均方 -> dBFS(Z)：只记录，不判定。
    pub fn noise_floor_dbfs_z(&self) -> f64 {
        dbfs_from_mean_square(quiet_power(&self.mean_square_z))
    }

    /// 指定带的中位数块均方 -> dBFS。
    pub fn band_level_dbfs(&self, band: usize) -> f64 {
        let values: Vec<f64> = self
            .band_power
            .iter()
            .map(|row| row.get(band).copied().unwrap_or(0.0))
            .collect();
        dbfs_from_mean_square(median(&values))
    }

    /// 每个带的中位数块均方 -> dBFS（证据 CSV 用）。
    pub fn band_levels_dbfs(&self) -> Vec<f64> {
        (0..self.band_centers_hz.len())
            .map(|band| self.band_level_dbfs(band))
            .collect()
    }
}

/// 默认分析块长（帧）。
pub const DEFAULT_BLOCK_FRAMES: usize = 8192;

/// 分块谱分析（Hann 窗、50% overlap）。
///
/// 归一化：N 点 FFT，单边谱每 bin 功率 = |X_k|^2 * (2 或 1) / (N * sum(w^2))，
/// 使得对满幅正弦 sum(bin) ≈ 均方 0.5；A 计权再乘 |H_A(f_k)|^2。
pub fn analyze_blocks(
    samples: &[f64],
    sample_rate_hz: f64,
    centers_hz: &[f64],
    block_frames: usize,
) -> Result<BlockStats, String> {
    if samples.is_empty() {
        return Err("analyze_blocks: empty samples".to_string());
    }
    if sample_rate_hz <= 0.0 {
        return Err("analyze_blocks: sample rate must be > 0".to_string());
    }
    let block = block_frames.max(256);
    if samples.len() < block {
        return Err(format!(
            "analyze_blocks: {} samples is shorter than one block ({block})",
            samples.len()
        ));
    }
    let hop = (block / 2).max(1);
    let nfft = next_pow2_at_least(block);
    let window: Vec<f64> = (0..block)
        .map(|index| 0.5 - 0.5 * (2.0 * PI * index as f64 / block as f64).cos())
        .collect();
    let window_ss: f64 = window.iter().map(|value| value * value).sum();
    if window_ss <= 0.0 {
        return Err("analyze_blocks: degenerate window".to_string());
    }
    let normalization = 1.0 / (nfft as f64 * window_ss);
    let df = sample_rate_hz / nfft as f64;
    let bins = nfft / 2 + 1;

    // 预计算每 bin 的单边权重、A 计权增益平方、所属带号。
    let mut one_sided = vec![2.0f64; bins];
    one_sided[0] = 1.0;
    one_sided[bins - 1] = 1.0;
    let mut a_gain = vec![0.0f64; bins];
    let mut band_of_bin = vec![usize::MAX; bins];
    let edges: Vec<(f64, f64)> = centers_hz.iter().map(|c| third_octave_edges(*c)).collect();
    for bin in 0..bins {
        let freq = bin as f64 * df;
        let weight_db = a_weight_db(freq);
        a_gain[bin] = 10.0f64.powf(weight_db / 10.0);
        for (band, (low, high)) in edges.iter().enumerate() {
            if freq >= *low && freq <= *high {
                band_of_bin[bin] = band;
                break;
            }
        }
    }

    let mut mean_square_z = Vec::new();
    let mut mean_square_a = Vec::new();
    let mut band_power = Vec::new();
    let mut start = 0usize;
    while start + block <= samples.len() {
        let chunk = &samples[start..start + block];
        let mut re: Vec<f64> = chunk
            .iter()
            .zip(window.iter())
            .map(|(sample, gain)| sample * gain)
            .collect();
        re.resize(nfft, 0.0);
        // rfft 需要 &[f64] 输入长度 <= nfft；直接用整段（window 已乘）。
        let spec = rfft(&re, nfft);
        let mut z = 0.0f64;
        let mut a = 0.0f64;
        let mut bands = vec![0.0f64; centers_hz.len()];
        for (bin, value) in spec.iter().enumerate() {
            let power = value.norm_sqr() * one_sided[bin] * normalization;
            z += power;
            a += power * a_gain[bin];
            let band = band_of_bin[bin];
            if band != usize::MAX {
                bands[band] += power;
            }
        }
        mean_square_z.push(z);
        mean_square_a.push(a);
        band_power.push(bands);
        start += hop;
    }
    if mean_square_z.is_empty() {
        return Err("analyze_blocks: no complete block".to_string());
    }
    Ok(BlockStats {
        mean_square_z,
        mean_square_a,
        band_power,
        band_centers_hz: centers_hz.to_vec(),
    })
}

// ---------------------------------------------------------------------------
// 互相关
// ---------------------------------------------------------------------------

fn parabolic_peak(previous: f64, center: f64, next: f64) -> f64 {
    let denominator = previous - 2.0 * center + next;
    if !denominator.is_finite() || denominator.abs() < 1e-30 {
        return 0.0;
    }
    let delta = 0.5 * (previous - next) / denominator;
    if delta.is_finite() {
        delta.clamp(-0.5, 0.5)
    } else {
        0.0
    }
}

/// 互相关峰值位置（样本）。
///
/// 约定：b 相对 a 延迟 lag 个样本（b[n] ≈ a[n - lag]）时返回 +lag。
/// 归一化互相关在 FFT 上算，max_lag 限制搜索范围；峰值抛物线插值到分数样本。
/// 返回 None 当信号全零或长度不足。
pub fn xcorr_lag(a: &[f64], b: &[f64], max_lag: usize) -> Option<f64> {
    if a.is_empty() || b.is_empty() {
        return None;
    }
    let nfft = next_pow2_at_least(a.len() + b.len());
    let fa = rfft(a, nfft);
    let fb = rfft(b, nfft);
    let cross: Vec<C64> = fa
        .iter()
        .zip(fb.iter())
        .map(|(left, right)| {
            let left = left.conj();
            C64::new(
                left.re * right.re - left.im * right.im,
                left.re * right.im + left.im * right.re,
            )
        })
        .collect();
    let corr = irfft(&cross, nfft);
    if corr.iter().all(|value| !value.is_finite()) {
        return None;
    }
    let limit = max_lag.min(nfft / 2 - 1);
    let mut best_index = 0usize;
    let mut best_value = f64::NEG_INFINITY;
    for (index, sample) in corr.iter().enumerate().take(limit + 1) {
        let value = sample.abs();
        if value > best_value {
            best_value = value;
            best_index = index;
        }
    }
    for index in 1..=limit {
        let value = corr[nfft - index].abs();
        if value > best_value {
            best_value = value;
            best_index = nfft - index;
        }
    }
    if best_value <= 0.0 {
        return None;
    }
    let previous = if best_index == 0 {
        corr[nfft - 1].abs()
    } else {
        corr[best_index - 1].abs()
    };
    let next = corr[(best_index + 1) % nfft].abs();
    let delta = parabolic_peak(previous, corr[best_index].abs(), next);
    let signed = if best_index > nfft / 2 {
        best_index as f64 - nfft as f64
    } else {
        best_index as f64
    };
    Some(signed + delta)
}

// ---------------------------------------------------------------------------
// 反卷积 / IR
// ---------------------------------------------------------------------------

/// 用已知激励参考波形对采集段做 Farina 反卷积（转调 khaen-calibration）。
pub fn deconvolve_capture(
    capture: &[f64],
    reference: &[f64],
    tail_frames: usize,
    reg: f64,
) -> Vec<f64> {
    khaen_calibration::deconvolve(capture, reference, tail_frames, reg)
}

/// 找前 limit 个样本内的绝对值峰。
pub fn find_peak(samples: &[f64], limit: usize) -> usize {
    let limit = limit.min(samples.len()).max(1);
    let mut best_index = 0usize;
    let mut best_value = f64::NEG_INFINITY;
    for (index, value) in samples.iter().take(limit).enumerate() {
        if value.abs() > best_value {
            best_value = value.abs();
            best_index = index;
        }
    }
    best_index
}

/// 把 IR 截成 [peak - pre_frames, peak + post_frames)，返回 (ir, 峰值在新 IR 内的下标)。
pub fn trim_ir(
    ir: &[f64],
    sample_rate_hz: f64,
    pre_ms: f64,
    post_seconds: f64,
) -> (Vec<f64>, usize) {
    if ir.is_empty() {
        return (Vec::new(), 0);
    }
    let search = ((0.1 * sample_rate_hz) as usize).max(1).min(ir.len());
    let peak = find_peak(ir, search);
    let pre_frames = ((pre_ms / 1000.0) * sample_rate_hz) as usize;
    let post_frames = (post_seconds * sample_rate_hz) as usize;
    let start = peak.saturating_sub(pre_frames);
    let end = (peak + post_frames).min(ir.len());
    (ir[start..end].to_vec(), peak - start)
}

/// 一条 IR 的频响（指定频率网格上的幅度 dB 与群延迟 ms）。
#[derive(Clone, Debug, PartialEq)]
pub struct Response {
    /// 频率（Hz，升序）。
    pub freq_hz: Vec<f64>,
    /// 幅度（dB，未归一；同一文件内相对关系有效）。
    pub magnitude_db: Vec<f64>,
    /// 群延迟（ms；由未缠绕相位差换算）。
    pub group_delay_ms: Vec<f64>,
}

/// 计算 IR 频响：FFT（补零到 >= 2*len，保证相位差不缠绕）+ 相位 unwrap + 群延迟。
pub fn response_on_grid(ir: &[f64], sample_rate_hz: f64, freqs_hz: &[f64]) -> Response {
    let nfft = next_pow2_at_least(ir.len().saturating_mul(2).max(16_384));
    let spec = rfft(ir, nfft);
    let df = sample_rate_hz / nfft as f64;
    let bins = spec.len();
    let mut magnitude_db = vec![0.0f64; bins];
    for (index, value) in spec.iter().enumerate() {
        magnitude_db[index] = 20.0 * value.abs().max(1e-30).log10();
    }
    // 相位 unwrap（只到 Nyquist 之前的 bin）。
    let mut phase = vec![0.0f64; bins];
    let mut previous = 0.0f64;
    for (index, value) in spec.iter().enumerate() {
        let mut current = value.im.atan2(value.re);
        if index > 0 {
            while current - previous > PI {
                current -= 2.0 * PI;
            }
            while current - previous < -PI {
                current += 2.0 * PI;
            }
        }
        phase[index] = current;
        previous = current;
    }
    let mut group_delay_ms = vec![0.0f64; bins];
    for index in 1..bins {
        let delta_phase = phase[index] - phase[index - 1];
        let delay_seconds = -delta_phase / (2.0 * PI * df);
        group_delay_ms[index] = delay_seconds * 1000.0;
    }
    if bins > 1 {
        group_delay_ms[0] = group_delay_ms[1];
    }
    let mut out_freq = Vec::with_capacity(freqs_hz.len());
    let mut out_mag = Vec::with_capacity(freqs_hz.len());
    let mut out_gd = Vec::with_capacity(freqs_hz.len());
    for freq in freqs_hz {
        let index = ((freq / df).round() as usize).clamp(1, bins - 1);
        out_freq.push(index as f64 * df);
        out_mag.push(magnitude_db[index]);
        out_gd.push(group_delay_ms[index]);
    }
    Response {
        freq_hz: out_freq,
        magnitude_db: out_mag,
        group_delay_ms: out_gd,
    }
}

impl Response {
    /// 最近网格点的值。
    pub fn nearest(&self, values: &[f64], freq_hz: f64) -> Option<f64> {
        if values.is_empty() || self.freq_hz.len() != values.len() {
            return None;
        }
        let mut best = 0usize;
        let mut best_distance = f64::INFINITY;
        for (index, freq) in self.freq_hz.iter().enumerate() {
            let distance = (freq - freq_hz).abs();
            if distance < best_distance {
                best_distance = distance;
                best = index;
            }
        }
        values.get(best).copied()
    }

    /// [low, high] 区间内幅度的中位数。
    pub fn median_magnitude_db(&self, low_hz: f64, high_hz: f64) -> Option<f64> {
        let values: Vec<f64> = self
            .freq_hz
            .iter()
            .zip(self.magnitude_db.iter())
            .filter(|(freq, _)| **freq >= low_hz && **freq <= high_hz)
            .map(|(_, magnitude)| *magnitude)
            .collect();
        if values.is_empty() {
            return None;
        }
        Some(median(&values))
    }

    /// [low, high] 区间内群延迟中位数与极差（ms）。
    pub fn group_delay_range_ms(&self, low_hz: f64, high_hz: f64) -> Option<(f64, f64)> {
        let values: Vec<f64> = self
            .freq_hz
            .iter()
            .zip(self.group_delay_ms.iter())
            .filter(|(freq, _)| **freq >= low_hz && **freq <= high_hz)
            .map(|(_, delay)| *delay)
            .collect();
        if values.len() < 2 {
            return None;
        }
        let middle = median(&values);
        let low = values
            .iter()
            .fold(f64::INFINITY, |acc, value| acc.min(*value));
        let high = values
            .iter()
            .fold(f64::NEG_INFINITY, |acc, value| acc.max(*value));
        Some((middle, high - low))
    }
}

// ---------------------------------------------------------------------------
// 扫频参考合成
// ---------------------------------------------------------------------------

/// 用 khaen-calibration 的 T61 时间轴合成与真机播放同一条对数扫频（含 fade/电平）。
///
/// 与 cal-tools 的 khaen-sweep 生成的波形同公式（相位项一致；fade 逐样本差异 < 1 样本量级），
/// 因此离线拿它当反卷积参考，等价于拿 sweep WAV 当参考。
pub fn synthesize_sweep(
    seconds: f64,
    start_hz: f64,
    end_hz: f64,
    sample_rate_hz: u32,
) -> Result<Vec<f64>, String> {
    use khaen_calibration::ir_extract::render_sweep;
    use khaen_calibration::sweep::{compile_timeline, SweepConfig, SweepOutput, SweepStimulus};

    if !seconds.is_finite() || seconds <= 0.0 {
        return Err("sweep seconds must be > 0".to_string());
    }
    if start_hz <= 0.0 || end_hz <= start_hz {
        return Err("sweep range must satisfy 0 < start_hz < end_hz".to_string());
    }
    if end_hz >= f64::from(sample_rate_hz) / 2.0 {
        return Err(format!(
            "sweep end {end_hz} Hz must be below Nyquist {} Hz",
            f64::from(sample_rate_hz) / 2.0
        ));
    }
    let mut config = SweepConfig::acoustic("khaen-cal-step-l2", vec![SweepOutput::new(0, "FL", 0)]);
    config.sample_rate = sample_rate_hz;
    config.stimulus = SweepStimulus::log_sweep(start_hz, end_hz, seconds, -30.0, 10.0, 1, 0.5);
    let timeline = compile_timeline(&config).map_err(|error| error.to_string())?;
    render_sweep(&timeline)
}

// ---------------------------------------------------------------------------
// 起跳点 / 静音裁剪
// ---------------------------------------------------------------------------

/// 用 10 ms 能量包络找激励起点（绝对值阈值 = 峰值包络 -20 dB）。
///
/// 用于把长采集切成"激励那一段再做反卷积"，不依赖外部时基。
pub fn detect_onset(samples: &[f64], sample_rate_hz: f64) -> usize {
    if samples.is_empty() || sample_rate_hz <= 0.0 {
        return 0;
    }
    let hop = ((0.01 * sample_rate_hz) as usize).max(1);
    let mut envelope = Vec::with_capacity(samples.len() / hop + 1);
    let mut start = 0usize;
    while start + hop <= samples.len() {
        let power = mean_square(&samples[start..start + hop]);
        envelope.push(power);
        start += hop;
    }
    if envelope.is_empty() {
        return 0;
    }
    let peak = envelope.iter().fold(0.0f64, |acc, value| acc.max(*value));
    if peak <= 0.0 {
        return 0;
    }
    let threshold = peak * 0.01;
    for (index, power) in envelope.iter().enumerate() {
        if *power >= threshold {
            // 往回退一个 hop，给 fade 起点留余量。
            return index.saturating_sub(1) * hop;
        }
    }
    0
}

/// 去掉首尾静音（阈值 = 峰值 * relative_threshold），两端各留 pad_frames。
pub fn trim_silence(samples: &[f64], relative_threshold: f64, pad_frames: usize) -> &[f64] {
    if samples.is_empty() {
        return samples;
    }
    let peak = peak_abs(samples);
    if peak <= 0.0 {
        return samples;
    }
    let threshold = peak * relative_threshold.max(0.0);
    let first = samples
        .iter()
        .position(|value| value.abs() > threshold)
        .unwrap_or(0);
    let last = samples
        .iter()
        .rposition(|value| value.abs() > threshold)
        .unwrap_or(samples.len().saturating_sub(1));
    let start = first.saturating_sub(pad_frames);
    let end = (last + 1 + pad_frames).min(samples.len());
    if end <= start {
        return samples;
    }
    &samples[start..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq_hz: f64, amplitude: f64, seconds: f64, rate: f64) -> Vec<f64> {
        let frames = (seconds * rate) as usize;
        (0..frames)
            .map(|index| amplitude * (2.0 * PI * freq_hz * index as f64 / rate).sin())
            .collect()
    }

    #[test]
    fn dbfs_reference_is_full_scale_sine() {
        let rate = 48_000.0;
        let samples = sine(1_000.0, 1.0, 0.2, rate);
        let level = dbfs_from_mean_square(mean_square(&samples));
        assert!(level.abs() < 0.01, "full-scale sine is {level} dBFS");
        let half = sine(1_000.0, 10.0f64.powf(-20.0 / 20.0), 0.2, rate);
        let level = dbfs_from_mean_square(mean_square(&half));
        assert!((level + 20.0).abs() < 0.01, "-20 dBFS sine is {level}");
        assert_eq!(dbfs_from_mean_square(0.0), DBFS_FLOOR);
    }

    #[test]
    fn a_weighting_is_zero_at_1k_and_negative_at_both_ends() {
        assert!(a_weight_db(1_000.0).abs() < 0.05);
        assert!(a_weight_db(20.0) < -40.0);
        assert!(a_weight_db(10_000.0) < -1.0);
        assert!(a_weight_db(0.0) < -100.0);
    }

    #[test]
    fn band_level_of_tone_matches_amplitude() {
        let rate = 48_000.0;
        let centers = third_octave_centers();
        let tone = sine(1_000.0, 10.0f64.powf(-20.0 / 20.0), 0.5, rate);
        let stats = analyze_blocks(&tone, rate, &centers, DEFAULT_BLOCK_FRAMES).expect("stats");
        let band = centers
            .iter()
            .position(|center| (*center - 1_000.0).abs() < 1.0)
            .expect("1 kHz band");
        let level = stats.band_level_dbfs(band);
        assert!(
            (level + 20.0).abs() < 0.1,
            "1 kHz band level {level} dBFS should be ~-20"
        );
        assert!(stats.mean_square_z.len() > 1);
    }

    #[test]
    fn white_noise_noise_floor_is_below_its_rms() {
        let rate = 48_000.0;
        let centers = third_octave_centers();
        let mut state = 0x1234_5678_u64;
        let mut noise: Vec<f64> = Vec::with_capacity(48_000);
        for _ in 0..48_000 {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let uniform = ((state >> 11) as f64 + 1.0) / ((1u64 << 53) as f64);
            noise.push(10.0f64.powf(-20.0 / 20.0) * (2.0 * uniform - 1.0));
        }
        let stats = analyze_blocks(&noise, rate, &centers, DEFAULT_BLOCK_FRAMES).expect("stats");
        // A 计权对宽带噪声总功率单调衰减；Z 计权应贴着均方。
        let z = stats.noise_floor_dbfs_z();
        let a = stats.noise_floor_dbfs_a();
        assert!(a < z, "A-weighted {a} should be below Z {z}");
        assert!(z < -5.0 && z > -25.0, "unexpected white noise level {z}");
    }

    #[test]
    fn xcorr_recovers_known_delay() {
        let rate = 48_000.0;
        let mut state = 0xCAFE_BABE_u64;
        let mut base: Vec<f64> = Vec::with_capacity(12_000);
        for _ in 0..12_000 {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let uniform = ((state >> 11) as f64 + 1.0) / ((1u64 << 53) as f64);
            base.push(uniform - 0.5);
        }
        let delay = 7usize;
        let mut delayed = vec![0.0f64; base.len() + delay];
        delayed[delay..].copy_from_slice(&base);
        let lag = xcorr_lag(&base, &delayed, 64).expect("lag");
        assert!((lag - delay as f64).abs() < 0.01, "lag {lag} != {delay}");
        let zero = xcorr_lag(&base, &base, 64).expect("lag");
        assert!(zero.abs() < 0.01, "self lag {zero}");
        let _ = rate;
    }

    #[test]
    fn group_delay_of_delayed_impulse_is_constant() {
        let rate = 48_000.0;
        let delay = 32usize;
        let mut ir = vec![0.0f64; 2048];
        ir[delay] = 1.0;
        let grid = log_grid(100.0, 10_000.0, 1.0 / 12.0);
        let response = response_on_grid(&ir, rate, &grid);
        for delay_ms in &response.group_delay_ms {
            let expected = delay as f64 / rate * 1000.0;
            assert!(
                (delay_ms - expected).abs() < 0.01,
                "group delay {delay_ms} ms != {expected} ms"
            );
        }
        let magnitude = response.median_magnitude_db(100.0, 10_000.0).expect("mag");
        // 单点脉冲的幅度谱是 0 dB。
        assert!(magnitude.abs() < 0.01, "impulse magnitude {magnitude}");
    }

    #[test]
    fn log_grid_is_monotonic_and_inclusive() {
        let grid = log_grid(20.0, 20_000.0, 1.0 / 24.0);
        assert!(grid.len() > 100);
        assert!((grid[0] - 20.0).abs() < 1e-9);
        assert!((grid[grid.len() - 1] - 20_000.0).abs() < 1e-6);
        for pair in grid.windows(2) {
            assert!(pair[1] > pair[0]);
        }
    }

    #[test]
    fn synthesized_sweep_is_finite_and_bounded() {
        let sweep = synthesize_sweep(0.2, 100.0, 10_000.0, 48_000).expect("sweep");
        assert_eq!(sweep.len(), (0.2 * 48_000.0) as usize);
        assert!(sweep.iter().all(|value| value.is_finite()));
        let peak = peak_abs(&sweep);
        assert!(peak > 0.01 && peak <= 1.0, "peak {peak}");
    }
}
