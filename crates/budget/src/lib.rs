//! 增益预算下的低频修正：一台房间的「性价比」曲线（离线仿真，不碰设备）。
//!
//! # 口径（与 docs/algorithms/modal/METRICS.md 一致；任何数字都必须带这套口径）
//!
//! | 项 | 定义 |
//! | --- | --- |
//! | 采样率 | 48000 Hz |
//! | 分析频带 | 50–200 Hz |
//! | 带限方式 | `khaen_lab.dsp.bandpass_linear`：时域 FIR 8193 抽头、**线性**卷积、`mode='same'` |
//! | 混响 late50 | 「峰值后 50 ms 起的能量」/「峰值后的总能量」x100%（**主口径**，与项目既有 8.5% / 7.9% / 45.8% 一串数字同口径；已核对 `D0_flat_r1 = 8.539%`） |
//! | 平坦度 B | 50/63/80/100/125/160/200 Hz 七个 1/3 倍频程电平 p95−p5（dB） |
//! | 最大增益 | FIR 在 50–200 Hz 内 |G(f)| 的最大值，dB，相对 0 dB 直通；从**实际实现、截断后**的 FIR 上量 |
//!
//! # 为什么带限必须用 8193 抽头时域 FIR，不能用频域矩形窗
//!
//! 频域矩形窗等价于在循环缓冲区上硬切，会把带外能量绕回窗口另一端，凭空造出
//! 「窗口末尾的峰」。2026-12-08 就是这么误判了「时间折叠」（METRICS.md §9）。
//! 时域 FIR 线性卷积不绕回。
//!
//! # 这个 crate 回答什么
//!
//! 「给多少 dB 的增益预算，能把房间压平多少、代价（后振铃）多大」。
//! 它是设计前的**可行性判断**，不产 FIR 给 DSP 用（那是 `mimo-controller` 的事）。

pub mod curve;
pub mod realise;

pub use curve::{Designer, SmoothCurve, Target};
pub use realise::{
    apply_filter, design_complex, fir_response_db, group_delay_ms, linphase_fir, measure,
    minphase_fir, realise, realize_minphase, ComplexInfo, MeasureRow, Realised,
};

/// 采样率 [Hz]（MOTU 与 UMIK-1 全链路固定）。
pub const FS: f64 = 48_000.0;

/// 分析频带 [Hz]。
pub const BAND: (f64, f64) = (50.0, 200.0);

/// 平坦度 B 用的 7 个 1/3 倍频程中心频率。
pub const FC: [f64; 7] = [50.0, 63.0, 80.0, 100.0, 125.0, 160.0, 200.0];

/// late50 的起点（峰值后 ms）。
pub const LATE_MS: f64 = 50.0;

/// 默认 FIR 抽头数（4096 = 85.3 ms）。
pub const TAPS_DEFAULT: usize = 4096;

/// 设计用的变换长度（2^18）。
pub const NFFT_DESIGN: usize = 1 << 18;

/// 评估用的变换长度（2^17）。
pub const NFFT_EVAL: usize = 1 << 17;

/// 带限 FIR 的默认抽头数（`khaen_lab.dsp.bandpass_linear` 用 8193）。
pub const BANDPASS_TAPS: usize = 8193;

/// 判断一个频率是否落在分析带内。
pub fn band_of(f: f64) -> bool {
    f >= BAND.0 && f <= BAND.1
}

/// 时域线性带限（Hamming 窗 sinc 差分，`mode='same'`）。
///
/// 与 `khaen_lab.dsp.bandpass_linear` 逐项同口径：**不是**频域掩蔽、**不是** IIR。
/// 两条低通相减（`hi` 减 `lo`）构造带通；注意差分里 DC 归一化**不会**抵消，
/// 所以两条 lowpass 必须用同一个归一化公式（这里都不归一化，与 Python 一致）。
pub fn bandpass_linear(signal: &[f64], lo: f64, hi: f64) -> Vec<f64> {
    let kernel = bandpass_kernel(lo, hi, BANDPASS_TAPS);
    convolve_same(signal, &kernel)
}

/// 带通核：`lowpass(hi) - lowpass(lo)`。
pub fn bandpass_kernel(lo: f64, hi: f64, taps: usize) -> Vec<f64> {
    let a = lowpass_kernel(hi, taps);
    let b = lowpass_kernel(lo, taps);
    a.iter().zip(b.iter()).map(|(x, y)| x - y).collect()
}

/// 加 Hamming 窗的 sinc 低通核（`khaen_lab.dsp._lowpass_kernel`）。
pub fn lowpass_kernel(fc: f64, taps: usize) -> Vec<f64> {
    let window = hamming(taps);
    let center = (taps as f64 - 1.0) / 2.0;
    (0..taps)
        .map(|index| {
            let n = index as f64 - center;
            let x = 2.0 * fc / FS * n;
            let sinc = if x.abs() < 1e-12 {
                1.0
            } else {
                (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x)
            };
            2.0 * fc / FS * sinc * window[index]
        })
        .collect()
}

/// Hamming 窗（`np.hamming` 的对称版本）。
pub fn hamming(n: usize) -> Vec<f64> {
    if n <= 1 {
        return vec![1.0; n];
    }
    (0..n)
        .map(|k| 0.54 - 0.46 * (2.0 * std::f64::consts::PI * k as f64 / (n - 1) as f64).cos())
        .collect()
}

/// 线性卷积的 `'same'` 模式（输出与输入等长、居中）。
pub fn convolve_same(signal: &[f64], kernel: &[f64]) -> Vec<f64> {
    if kernel.is_empty() {
        return signal.to_vec();
    }
    let full = convolve_full(signal, kernel);
    let start = (kernel.len() - 1) / 2;
    full.into_iter().skip(start).take(signal.len()).collect()
}

/// 线性卷积（`mode='full'`）：短走直接卷积、长走 FFT。
fn convolve_full(x: &[f64], kernel: &[f64]) -> Vec<f64> {
    if x.is_empty() || kernel.is_empty() {
        return Vec::new();
    }
    if x.len() < kernel.len() {
        let mut out = vec![0.0f64; x.len() + kernel.len() - 1];
        for (i, &a) in x.iter().enumerate() {
            if a == 0.0 {
                continue;
            }
            for (j, &b) in kernel.iter().enumerate() {
                out[i + j] += a * b;
            }
        }
        return out;
    }
    let need = x.len() + kernel.len() - 1;
    let n = need.next_power_of_two();
    let a = rfft_complex(x, n);
    let b = rfft_complex(kernel, n);
    let mut product = vec![realfft::num_complex::Complex::new(0.0, 0.0); a.len()];
    for index in 0..a.len() {
        product[index] = a[index] * b[index];
    }
    let mut out = irfft(&product, n);
    out.truncate(need);
    out
}

/// 实数前向 FFT（补零到 n）。
pub fn rfft_complex(x: &[f64], n: usize) -> Vec<realfft::num_complex::Complex<f64>> {
    let mut planner = realfft::RealFftPlanner::<f64>::new();
    let fft = planner.plan_fft_forward(n);
    let mut buffer = fft.make_input_vec();
    for (index, slot) in buffer.iter_mut().enumerate() {
        *slot = x.get(index).copied().unwrap_or(0.0);
    }
    let mut spec = fft.make_output_vec();
    // INVARIANT: n 是 2 的幂、缓冲区长度匹配，realfft 不会失败。
    let _ = fft.process(&mut buffer, &mut spec);
    spec
}

/// 逆实数 FFT（**除以 n**，即 numpy 的 `irfft` 语义）。
pub fn irfft(spec: &[realfft::num_complex::Complex<f64>], n: usize) -> Vec<f64> {
    let mut planner = realfft::RealFftPlanner::<f64>::new();
    let fft = planner.plan_fft_inverse(n);
    // 逆变换的**输入**是 n/2+1 个 bin、**输出**是 n 个实数。
    // 用 make_output_vec().len()（= n）去 reshape 输入会让 realfft 因长度不符
    // 静默返回全零——于是整条带限链路输出 0，看起来像"指标算错了"（踩过）。
    let bins = fft.make_input_vec().len();
    let mut buffer = spec.to_vec();
    buffer.resize(bins, realfft::num_complex::Complex::new(0.0, 0.0));
    let mut out = fft.make_output_vec();
    let _ = fft.process(&mut buffer, &mut out);
    let scale = 1.0 / n as f64;
    out.iter().map(|v| v * scale).collect()
}

/// 平坦度 B：50–200 Hz 内 7 个 1/3 倍频程电平的 p95 − p5 [dB]。
///
/// **看不见什么**：完全看不见时间行为。一个又平又拖的系统 B 也可以很小。
pub fn flatness_b(impulse: &[f64]) -> f64 {
    let nfft = 1 << 19;
    let spectrum = rfft_complex(impulse, nfft);
    let power: Vec<f64> = spectrum.iter().map(|v| v.norm_sqr()).collect();
    let freqs = crate::curve::realfft_freqs(nfft, FS);
    let levels = third_octave_levels(&power, &freqs, &FC);
    let finite: Vec<f64> = levels.iter().copied().filter(|v| v.is_finite()).collect();
    if finite.len() < 2 {
        return f64::NAN;
    }
    curve::percentile(&finite, 95.0) - curve::percentile(&finite, 5.0)
}

/// 把功率谱归到 1/3 倍频程带，返回各带电平 [dB]。
pub fn third_octave_levels(power: &[f64], freqs: &[f64], centers: &[f64]) -> Vec<f64> {
    let ratio = 2.0f64.powf(1.0 / 6.0);
    centers
        .iter()
        .map(|&fc| {
            let (lo, hi) = (fc / ratio, fc * ratio);
            let mut sum = 0.0f64;
            let mut count = 0usize;
            for (index, &freq) in freqs.iter().enumerate() {
                if freq >= lo && freq <= hi {
                    sum += power[index];
                    count += 1;
                }
            }
            if count == 0 {
                f64::NEG_INFINITY
            } else {
                10.0 * (sum / count as f64 + 1e-30).log10()
            }
        })
        .collect()
}

/// 收尾时间 t(−10) [ms]：50–200 Hz 带限能量衰减到峰值 1/10 所需毫秒数。
///
/// **看不见什么**：同样是累积量，看不见二次隆起。
pub fn t10_ms(impulse: &[f64]) -> f64 {
    let hb = bandpass_linear(impulse, BAND.0, BAND.1);
    let energy: Vec<f64> = hb.iter().map(|v| v * v).collect();
    let peak = hb
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
        .map(|(i, _)| i)
        .unwrap_or(0);
    if peak >= energy.len() {
        return f64::NAN;
    }
    let mut cumulative = vec![0.0f64; energy.len()];
    let mut running = 0.0f64;
    for index in (0..energy.len()).rev() {
        running += energy[index];
        cumulative[index] = running;
    }
    let reference = cumulative[peak];
    // reference 为 0 或 NaN 都判无效（clippy 要求 partial_cmp 明确表达不可比）。
    if !matches!(
        reference.partial_cmp(&0.0),
        Some(std::cmp::Ordering::Greater)
    ) {
        return f64::NAN;
    }
    let threshold = 0.1 * reference;
    match cumulative[peak..].iter().position(|&v| v <= threshold) {
        Some(offset) => offset as f64 / FS * 1000.0,
        None => f64::NAN,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bandpass_linear_passes_in_band_tone() {
        // 与 Python `khaen_lab.dsp.bandpass_linear` 对同一条 120 Hz 正弦的结果对拍：
        // x[2048] = 0.6845471059286846 -> y[2048] = 0.6837145212415301。
        let n = 4096usize;
        let x: Vec<f64> = (0..n)
            .map(|i| (2.0 * std::f64::consts::PI * 120.0 * i as f64 / FS).sin())
            .collect();
        let y = bandpass_linear(&x, 50.0, 200.0);
        let center = n / 2;
        assert!(
            (y[center] - 0.6837145212415301).abs() < 1e-12,
            "y[center] = {}，期望 0.6837145212415301",
            y[center]
        );
        // 核的和（DC 增益）必须是小的负数，不能是 0 或大数。
        let kernel = bandpass_kernel(50.0, 200.0, BANDPASS_TAPS);
        let dc: f64 = kernel.iter().sum();
        assert!(
            (dc + 0.0005661860131264389).abs() < 1e-15,
            "kernel 和 = {dc:e}，期望 -0.0005661860131264389"
        );
        assert!((kernel.iter().cloned().fold(f64::NEG_INFINITY, f64::max) - 0.00625).abs() < 1e-15);
    }

    #[test]
    fn bandpass_long_signal_peak_stays_near_start() {
        // Python：filt_ir.npy 带限后峰在 1004（原峰 1000，偏移 4 点）。
        // 长信号走 FFT 卷积分支，这条测试钉住它和直接卷积给出同一结果。
        let path = std::env::var("KHAEN_PARITY_IR")
            .unwrap_or_else(|_| "lab-data/decay/filt_ir.npy".to_string());
        let Ok(raw) = std::fs::read(&path) else {
            eprintln!("跳过：{path} 不存在");
            return;
        };
        let start = 128; // v1.0 header
        let body = &raw[start..];
        let hc: Vec<f64> = body
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| f64::from_le_bytes(*c))
            .collect();
        assert_eq!(hc.len(), 432000, "IR 长度");
        let hb = bandpass_linear(&hc, 50.0, 200.0);
        let (pk, amp) = hb
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
            .unwrap();
        println!("bandlimited peak index = {pk}, amp = {amp:e}");
        println!("hb[0..4] = {:?}", &hb[..4]);
        assert!(
            (pk as i64 - 1004).abs() <= 2,
            "带限后峰应在 1004 附近，实际 {pk}"
        );
        assert!((amp - 0.001568013269240855).abs() < 1e-12, "峰幅度 {amp:e}");
    }

    #[test]
    fn hamming_window_matches_numpy() {
        let w = hamming(5);
        // numpy.hamming(5) = [0.08, 0.54, 1.0, 0.54, 0.08]
        let expect = [0.08, 0.54, 1.0, 0.54, 0.08];
        for (got, want) in w.iter().zip(expect.iter()) {
            assert!((got - want).abs() < 1e-12, "got {got} want {want}");
        }
    }

    #[test]
    fn flatness_of_flat_spectrum_is_zero() {
        // 白噪声的 1/3-oct 电平起伏很小；用一段平坦幅度谱的解析信号更直接：
        // 直接给功率谱全 1，B 必须是 0。
        let nfft = 1 << 19;
        let freqs = crate::curve::realfft_freqs(nfft, FS);
        let power = vec![1.0f64; freqs.len()];
        let levels = third_octave_levels(&power, &freqs, &FC);
        let finite: Vec<f64> = levels.into_iter().filter(|v| v.is_finite()).collect();
        let b = curve::percentile(&finite, 95.0) - curve::percentile(&finite, 5.0);
        assert!(b.abs() < 1e-9, "B = {b}");
    }

    #[test]
    fn bandpass_kernel_is_symmetric() {
        let kernel = bandpass_kernel(50.0, 200.0, 8193);
        assert_eq!(kernel.len(), 8193);
        for offset in 1..100 {
            let a = kernel[kernel.len() / 2 + offset];
            let b = kernel[kernel.len() / 2 - offset];
            assert!((a - b).abs() < 1e-15, "asymmetry at {offset}: {a} vs {b}");
        }
    }
}
