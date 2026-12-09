//! 带限 FIR 核 + Schroeder EDC + LSQ 衰减时间拟合（T20 / T30 / Ttail）。
//!
//! # 带限为什么用 Hann 窗 FIR，而不是频域砖墙或 IIR
//!
//! 砖墙（直接 FFT 乘掩蔽）的冲激响应是 sinc，尾巴按 1/t 衰减，在 5 s 缓冲里会把起始能量
//! 铺到末尾，把 EDC 的 −5…−15 dB 窗污染掉。Python 侧实测：砖墙对 T60=0.6 s 的单模态读成
//! 0.14 s（差 4 倍）。Hann 窗 FIR 的振铃有限、会衰减，同一个单模态在所有 f0 上都读回 0.60 s。
//!
//! 也不用 IIR：20–50 Hz 的 butter SOS 条件数差，没必要冒这个险。
//!
//! # 名义带宽 vs 实际 −3 dB 带宽
//!
//! 实际 −3 dB 带宽比名义 `[f_lo, f_hi]` 宽约 1.4–1.5 倍（Hann 窗平滑 + taper 共同造成）。
//! 这是**刻意**换来的：宁可带宽宽一点，也要让滤波器自己的振铃衰减掉，
//! 否则 T20 直接被滤波器地板吃掉。

use std::f64::consts::PI;

use realfft::num_complex::Complex;

use crate::envelope::envelope;
use crate::fft::{next_pow2, rfftfreq, IrfftPlan, RfftPlan};
use crate::{db10, EPS, FS_DEFAULT};

/// 带限核的半长 [ms]（默认 ±100 ms）。
pub const KERNEL_HALF_MS: f64 = 100.0;

/// 带边余弦 taper 的宽度（占 f_lo / f_hi 的比例）。
pub const KERNEL_TAPER: f64 = 0.10;

/// −60 dB 的对数衰减常数：`sigma = ln(1000) = 6.9078`，用于把 T60 换成指数衰减率。
///
/// 为什么不是 ln(10^6)/... ：T60 的定义就是振幅掉到 1/1000，`ln(1000)` 精确。
pub const DECAY_LOG_60: f64 = 6.9078;

/// 带限核：FFT 掩蔽 + 循环移正 + Hann 窗截到 ±`half_ms`。
///
/// 返回长度 `2 * L` 的对称核，其中 `L = round(half_ms * 1e-3 * fs)`。
/// 索引 `i` 对应的时间偏移是 `(i - L)` 个采样（核在 `i = L` 处是 t=0）。
pub fn band_kernel(f_lo: f64, f_hi: f64, fs: f64, taper: f64, half_ms: f64) -> Vec<f64> {
    let taps = (half_ms * 1e-3 * fs).round() as usize;
    let nfft = next_pow2((4 * taps).max(1024));
    let mask = band_mask(&rfftfreq(nfft, 1.0 / fs), f_lo, f_hi, taper);
    // mask 是实数，irfft 直接接受复数半谱。
    let spec: Vec<Complex<f64>> = mask.iter().map(|&v| Complex::new(v, 0.0)).collect();
    let mut kernel_full = vec![0.0f64; nfft];
    let plan = IrfftPlan::new(nfft);
    let mut spec_copy = spec;
    plan.process(&mut spec_copy, &mut kernel_full);

    // idx = [-L, 0) ∪ [0, L)，即 2L 个采样（t=0 在 i=L 处，取自 kernel_full[0]）。
    // Hann 窗取 2L+1 点的**前** 2L 点（Python 侧 `np.hanning(2*L+1)[:2*L]`）：
    // 对称窗的中点正好在 i=L 上，于是核关于中点对称。
    let hann = hann_window(2 * taps + 1);
    let mut kernel = vec![0.0f64; 2 * taps];
    for (i, slot) in kernel.iter_mut().enumerate() {
        let index = i as i64 - taps as i64;
        let wrapped = index.rem_euclid(nfft as i64) as usize;
        *slot = kernel_full[wrapped] * hann[i];
    }
    kernel
}

/// 带限：零相位 FIR 线性卷积，`mode='same'`（输出与输入等长，居中）。
pub fn band_limit(x: &[f64], fs: f64, f_lo: f64, f_hi: f64, taper: f64, half_ms: f64) -> Vec<f64> {
    let kernel = band_kernel(f_lo, f_hi, fs, taper, half_ms);
    convolve_same(x, &kernel)
}

/// 线性卷积的 `'same'` 模式：输出长度 = 输入长度，窗口居中。
///
/// 短信号（比核短）走直接卷积（Python 侧同样用 `np.convolve`），长信号走 FFT —— 两者结果
/// 在线性卷积的定义下相同，差别只在浮点末位。
pub fn convolve_same(x: &[f64], kernel: &[f64]) -> Vec<f64> {
    if kernel.is_empty() {
        return x.to_vec();
    }
    let full = if x.len() < kernel.len() {
        direct_convolve(x, kernel)
    } else {
        fft_convolve(x, kernel)
    };
    let start = (kernel.len() - 1) / 2;
    full.into_iter().skip(start).take(x.len()).collect()
}

/// 直接线性卷积（`np.convolve(x, k, 'full')`）。
fn direct_convolve(x: &[f64], kernel: &[f64]) -> Vec<f64> {
    if x.is_empty() || kernel.is_empty() {
        return Vec::new();
    }
    let mut out = vec![0.0f64; x.len() + kernel.len() - 1];
    for (i, &a) in x.iter().enumerate() {
        if a == 0.0 {
            continue;
        }
        for (j, &b) in kernel.iter().enumerate() {
            out[i + j] += a * b;
        }
    }
    out
}

/// FFT 线性卷积（补零到 `len(x) + len(k) - 1` 的下一个 2 的幂）。
fn fft_convolve(x: &[f64], kernel: &[f64]) -> Vec<f64> {
    if x.is_empty() || kernel.is_empty() {
        return Vec::new();
    }
    let need = x.len() + kernel.len() - 1;
    let nfft = next_pow2(need);

    let forward = RfftPlan::new(nfft);
    let mut xs = vec![Complex::new(0.0, 0.0); forward.bins];
    let mut ks = vec![Complex::new(0.0, 0.0); forward.bins];
    forward.process(x, &mut xs);
    forward.process(kernel, &mut ks);
    for (a, b) in xs.iter_mut().zip(ks.iter()) {
        *a *= *b;
    }
    let inverse = IrfftPlan::new(nfft);
    let mut out = vec![0.0f64; nfft];
    inverse.process(&mut xs, &mut out);
    out.truncate(need);
    out
}

/// 实数掩蔽：`[f_lo, f_hi]` 内 1，两侧按 `taper` 比例的余弦过渡。
fn band_mask(f: &[f64], f_lo: f64, f_hi: f64, taper: f64) -> Vec<f64> {
    let mut mask = vec![0.0f64; f.len()];
    for (m, &freq) in mask.iter_mut().zip(f.iter()) {
        if freq >= f_lo && freq <= f_hi {
            *m = 1.0;
        }
    }
    let (a, b) = (f_lo * (1.0 - taper), f_lo);
    for (m, &freq) in mask.iter_mut().zip(f.iter()) {
        if freq > a && freq < b {
            *m = 0.5 - 0.5 * (PI * (freq - a) / (b - a)).cos();
        }
    }
    let (a2, b2) = (f_hi, f_hi * (1.0 + taper));
    for (m, &freq) in mask.iter_mut().zip(f.iter()) {
        if freq > a2 && freq < b2 {
            *m = 0.5 + 0.5 * (PI * (freq - a2) / (b2 - a2)).cos();
        }
    }
    mask
}

/// Hann 窗（`np.hanning(n)`）。
///
/// 注意 numpy 的 hanning 是**对称**窗：`0.5 - 0.5*cos(2*pi*k/(n-1))`，两端正好是 0。
/// 用周期窗（除 n）会让核端点不为 0，带外抑制差 6 dB 量级。
pub fn hann_window(n: usize) -> Vec<f64> {
    if n <= 1 {
        return vec![1.0; n];
    }
    (0..n)
        .map(|k| 0.5 - 0.5 * (2.0 * PI * k as f64 / (n - 1) as f64).cos())
        .collect()
}

/// Schroeder 能量衰减曲线 + 可选扣本底。
#[derive(Clone, Debug, PartialEq)]
pub struct SchroederEdc {
    /// 时间轴 [ms]（从 onset 起）。
    pub t_ms: Vec<f64>,
    /// EDC [dB]，以扣本底后的总能量为 0 dB，且强制单调不增。
    pub edc_db: Vec<f64>,
    /// onset 偏移 [ms]。
    pub onset_ms: f64,
    /// 估计的噪声每样本能量 N（`noise_sub = false` 时为 0）。
    pub n_power: f64,
    /// 噪声电平 [dB]（`10*log10(N)`，N=0 时是 −300 dB 量级）。
    pub noise_db: f64,
    /// 未扣本底的总能量 `sum(h^2)`（从 onset 起算）。
    pub e0: f64,
    /// 未扣本底的累积能量序列。
    pub cumulative: Vec<f64>,
    /// 样本数（= onset 之后的长度）。
    pub n: usize,
    /// 扣本底搬走的总能量比 [dB]（`10*log10(lin[0] / c[0])`，<=0）。
    pub loss_db: f64,
}

/// Schroeder 能量衰减曲线 + 可选**扣本底**。
///
/// 口径（与 Python 侧 `metrics.schroeder_edc` 逐项一致）：
///
/// 1. `E(n) = sum_{m>=n} h[m]^2`（从 onset 起算；onset 前的能量不算衰减）；
/// 2. 扣本底：`N = mean(h[-nseg:]^2)`，`E_corr(n) = E(n) - N*(剩余样本数)`，
///    夹在 `E_corr[0]*1e-9`（−90 dB）地板上，并强制单调不增（Schroeder 的定义）；
/// 3. EDC 以 `E_corr[0]` 为 0 dB（扣本底后总能量变小，用扣后总量归一，曲线才从 0 dB 起）。
///
/// **为什么扣本底**：不扣的话 IR 尾巴上的测量噪声会形成平台，把拟合窗的有效斜率拉平，
/// 长 T60 被系统性低估。
pub fn schroeder_edc(
    h: &[f64],
    fs: f64,
    onset_idx: usize,
    noise_frac: f64,
    noise_sub: bool,
) -> SchroederEdc {
    let n_total = h.len();
    let onset = onset_idx.min(n_total.saturating_sub(1));
    let tail = &h[onset..];
    let n = tail.len();
    let mut cumulative = vec![0.0f64; n];
    let mut running = 0.0f64;
    for i in (0..n).rev() {
        running += tail[i] * tail[i];
        cumulative[i] = running;
    }
    // 注意：Python 侧 nseg 只做 max(8, ...)，不夹到尾部长度；h[-nseg:] 在越界时自动给整段。
    let nseg = ((noise_frac * n as f64).round() as usize).max(8);
    let n_power = if noise_sub {
        let start = n_total.saturating_sub(nseg);
        let slice = &h[start..];
        if slice.is_empty() {
            0.0
        } else {
            slice.iter().map(|v| v * v).sum::<f64>() / slice.len() as f64
        }
    } else {
        0.0
    };

    let mut lin = vec![0.0f64; n];
    if noise_sub {
        let floor = cumulative[0] * 1e-9;
        for i in 0..n {
            let remaining = (n - i) as f64;
            lin[i] = (cumulative[i] - n_power * remaining).max(floor);
        }
    } else {
        lin.copy_from_slice(&cumulative);
    }
    let reference = lin[0].max(EPS);
    let mut edc_db = vec![0.0f64; n];
    let mut minimum = f64::INFINITY;
    for i in 0..n {
        let level = 10.0 * (lin[i].max(EPS) / reference).log10();
        // 强制单调不增：Schroeder 积分在数值上会因为扣本底而出现极小的回升。
        minimum = minimum.min(level);
        edc_db[i] = minimum;
    }

    // Python 侧是 10*log10(max(lin[0], _EPS) / max(c[0], _EPS))；先算，再移动 cumulative。
    let loss_db = 10.0 * (lin[0].max(EPS) / cumulative[0].max(EPS)).log10();
    let e0 = cumulative[0];
    SchroederEdc {
        t_ms: (0..n).map(|i| i as f64 / fs * 1e3).collect(),
        edc_db,
        onset_ms: onset as f64 / fs * 1e3,
        n_power,
        // Python 侧是 10*log10(max(N, _EPS))；N=0 时给出 −300 dB 量级而不是 −inf。
        noise_db: db10(n_power),
        e0,
        cumulative,
        n,
        loss_db,
    }
}

/// LSQ 直线拟合的结果（`-60/slope` 即衰减时间）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DecayFit {
    /// 衰减时间 [s]（斜率 >= 0 或点数不足时为 NaN）。
    pub time_s: f64,
    /// 斜率 [dB/s]。
    pub slope_db_per_s: f64,
    /// 窗口内点数。
    pub count: usize,
    /// 决定系数 R²。
    pub r2: f64,
}

/// 在 `[lo_db, hi_db]` 窗内做 LSQ 直线拟合（`lo_db > hi_db`，两者都是负 dB）。
///
/// 返回 `T = -60 / slope`；斜率 >= 0（不衰减）时 T 是 NaN —— 不编数值。
pub fn fit_decay_time(
    edc_db: &[f64],
    t_s: &[f64],
    lo_db: f64,
    hi_db: f64,
    min_pts: usize,
) -> DecayFit {
    let mut xs = Vec::new();
    let mut ys = Vec::new();
    for (level, time) in edc_db.iter().zip(t_s.iter()) {
        // INVARIANT: edc_db 与 t_s 由 schroeder_edc 一起产出，长度一致；不一致时按短的来。
        if level.is_finite() && *level <= lo_db && *level >= hi_db {
            xs.push(*time);
            ys.push(*level);
        }
    }
    let count = xs.len();
    if count < min_pts {
        return DecayFit {
            time_s: f64::NAN,
            slope_db_per_s: f64::NAN,
            count,
            r2: f64::NAN,
        };
    }
    let (slope, intercept) = linear_fit(&xs, &ys);
    // 写成 `!(slope < 0.0)` 是为了把 NaN 也挡在这里（NaN 比较全假）。
    // clippy 要求用 partial_cmp 明确表达"可能不可比"。
    if !matches!(slope.partial_cmp(&0.0), Some(std::cmp::Ordering::Less)) {
        return DecayFit {
            time_s: f64::NAN,
            slope_db_per_s: slope,
            count,
            r2: f64::NAN,
        };
    }
    let mean_y = ys.iter().sum::<f64>() / count as f64;
    let mut ss_res = 0.0f64;
    let mut ss_tot = 0.0f64;
    for (x, y) in xs.iter().zip(ys.iter()) {
        let predicted = slope * x + intercept;
        ss_res += (y - predicted) * (y - predicted);
        ss_tot += (y - mean_y) * (y - mean_y);
    }
    DecayFit {
        time_s: -60.0 / slope,
        slope_db_per_s: slope,
        count,
        r2: if ss_tot > 0.0 {
            1.0 - ss_res / ss_tot
        } else {
            f64::NAN
        },
    }
}

/// 最小二乘直线：返回 (斜率, 截距)。
fn linear_fit(xs: &[f64], ys: &[f64]) -> (f64, f64) {
    let n = xs.len() as f64;
    let mean_x = xs.iter().sum::<f64>() / n;
    let mean_y = ys.iter().sum::<f64>() / n;
    let mut sxy = 0.0f64;
    let mut sxx = 0.0f64;
    for (x, y) in xs.iter().zip(ys.iter()) {
        sxy += (x - mean_x) * (y - mean_y);
        sxx += (x - mean_x) * (x - mean_x);
    }
    let slope = if sxx > 0.0 { sxy / sxx } else { f64::NAN };
    (slope, mean_y - slope * mean_x)
}

/// onset 对齐：包络峰值往前退到 `env < thr * 峰值`，返回 (onset, peak) 下标。
///
/// **为什么需要它**：IR 的 t=0 不是第一个采样。不用 onset 对齐，EDC 的起点会混进
/// 峰值前的直达声前振铃能量，T20 被系统性拉长（Python 侧实测差 15%）。
pub fn onset_index(env: &[f64], thr: f64) -> (usize, usize) {
    let ipk = env
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))
        .map(|(i, _)| i)
        .unwrap_or(0);
    let peak = env.get(ipk).copied().unwrap_or(0.0);
    if peak <= 0.0 {
        return (0, ipk);
    }
    let mut j = ipk;
    while j > 0 && env[j] > thr * peak {
        j -= 1;
    }
    (j, ipk)
}

/// `t20_mode` 的完整结果。
#[derive(Clone, Debug, PartialEq)]
pub struct T20Mode {
    /// 中心频率（`f0 = None` 时为 None）。
    pub f0: Option<f64>,
    /// 实际带边 [Hz]。
    pub f_lo: f64,
    /// 实际带边 [Hz]。
    pub f_hi: f64,
    /// T20 [s]（无效为 NaN）。
    pub t20: f64,
    /// T30 [s]（无效为 NaN）。
    pub t30: f64,
    /// Ttail [s]（无效为 NaN）。
    pub ttail: f64,
    /// T20 的拟合斜率 [dB/s]。
    pub t20_slope_db_per_s: f64,
    /// T30 的拟合斜率 [dB/s]。
    pub t30_slope_db_per_s: f64,
    /// Ttail 的拟合斜率 [dB/s]。
    pub ttail_slope_db_per_s: f64,
    /// T20 是否可算。
    pub t20_valid: bool,
    /// T30 是否可算。
    pub t30_valid: bool,
    /// Ttail 是否可算。
    pub ttail_valid: bool,
    /// T20 拟合窗点数。
    pub n_t20: usize,
    /// T30 拟合窗点数。
    pub n_t30: usize,
    /// Ttail 拟合窗点数。
    pub n_ttail: usize,
    /// T20 拟合 R²。
    pub r2_t20: f64,
    /// T30 拟合 R²。
    pub r2_t30: f64,
    /// Ttail 拟合 R²。
    pub r2_ttail: f64,
    /// onset 偏移 [ms]。
    pub onset_ms: f64,
    /// 包络峰值位置 [ms]。
    pub peak_ms: f64,
    /// 噪声电平 [dB]。
    pub noise_db: f64,
    /// 扣本底搬走的总能量比 [dB]。
    pub loss_db: f64,
    /// −15 dB 点残余比噪声高多少 [dB]。
    pub residual_over_noise_db: f64,
    /// 判据：残余比 >= 25 dB 才算可信（sim_decay/RESULTS.md）。
    pub t20_ok: bool,
    /// 可靠性：扣本底没搬走 >1 dB 的总能量（否则 EDC 被尾巴压平 → T20 无意义）。
    pub t20_reliable: bool,
    /// 可选：返回 EDC 曲线。
    pub curve: Option<(Vec<f64>, Vec<f64>)>,
}

/// `t20_mode` 的参数（对应 Python 侧的关键字参数）。
#[derive(Clone, Copy, Debug)]
pub struct T20Config {
    /// 采样率 [Hz]。
    pub fs: f64,
    /// 带边 taper 宽度。
    pub taper: f64,
    /// 带限核半长 [ms]。
    pub half_ms: f64,
    /// T20 拟合窗 [dB]。
    pub fit_db: (f64, f64),
    /// T30 拟合窗 [dB]。
    pub t30_db: (f64, f64),
    /// Ttail 拟合窗 [dB]。
    pub ttail_db: (f64, f64),
    /// 是否扣本底。
    pub noise_sub: bool,
    /// 本底估计用的末段占比。
    pub noise_frac: f64,
    /// onset 对齐的包络阈值。
    pub onset_thr: f64,
}

impl Default for T20Config {
    fn default() -> Self {
        Self {
            fs: FS_DEFAULT,
            taper: KERNEL_TAPER,
            half_ms: KERNEL_HALF_MS,
            fit_db: (-5.0, -15.0),
            t30_db: (-5.0, -35.0),
            ttail_db: (-25.0, -35.0),
            noise_sub: true,
            noise_frac: 0.10,
            onset_thr: 0.1,
        }
    }
}

/// **带限 T20（主指标）+ T30 + Ttail**。
///
/// 流程（与 sim_decay/RESULTS.md 定义对齐）：
///
/// 1. 带限：`f0` 给定 → ±1/3 oct；`f0 = None` → `[f_lo, f_hi]`（默认 20–200 全带）；
/// 2. onset 对齐：包络峰值往前回到 −20 dB（thr=0.1）交点作为 t=0；
/// 3. 扣本底：末段 10% 的每样本能量 N，`E_corr(n) = E(n) - N*(剩余样本数)`；
/// 4. LSQ：`T = -60/slope`，窗 −5…−15（T20）/ −5…−35（T30）/ −25…−35（Ttail）。
///
/// **纯指数衰减三者相等**；不等 ⇔ 多斜率 / 噪声底 / 陷波振铃。
///
/// 另外返回 `residual_over_noise_db`（−15 dB 点残余比噪声高多少 dB）：
/// sim_decay/RESULTS.md 的判据是 <25 dB 时 −15 dB 点不可信（`t20_ok = false`）。
pub fn t20_mode(
    ir: &[f64],
    f0: Option<f64>,
    band: (f64, f64),
    config: &T20Config,
    return_curve: bool,
) -> T20Mode {
    let fs = config.fs;
    let (f_lo, f_hi) = match f0 {
        Some(center) => third_oct_edges(center),
        None => band,
    };
    // INVARIANT: 带边必须落在 (0, fs/2) 内；调用方传错就是参数错误。
    assert!(
        f_lo > 0.0 && f_lo < f_hi && f_hi < fs / 2.0,
        "t20_mode: 带边非法 {f_lo}..{f_hi} (fs={fs})"
    );
    let banded = band_limit(ir, fs, f_lo, f_hi, config.taper, config.half_ms);
    let env = envelope(&banded);
    let (onset, ipk) = onset_index(&env, config.onset_thr);
    let d = schroeder_edc(&banded, fs, onset, config.noise_frac, config.noise_sub);
    let t_s: Vec<f64> = d.t_ms.iter().map(|v| v * 1e-3).collect();
    let fit20 = fit_decay_time(&d.edc_db, &t_s, config.fit_db.0, config.fit_db.1, 6);
    let fit30 = fit_decay_time(&d.edc_db, &t_s, config.t30_db.0, config.t30_db.1, 6);
    let fitt = fit_decay_time(&d.edc_db, &t_s, config.ttail_db.0, config.ttail_db.1, 6);

    // 残余/噪声比：在 −15 dB 点，未扣本底的累积能量 vs 剩余噪声能量。
    let k15 = first_at_least(&d.edc_db, 15.0);
    let residual_over_noise_db = if k15 < d.n && d.n_power > 0.0 {
        let resid = d.cumulative[k15] / (d.n_power * (d.n - k15) as f64).max(EPS);
        db10(resid.max(EPS))
    } else {
        f64::NAN
    };

    T20Mode {
        f0,
        f_lo,
        f_hi,
        t20: fit20.time_s,
        t30: fit30.time_s,
        ttail: fitt.time_s,
        t20_slope_db_per_s: fit20.slope_db_per_s,
        t30_slope_db_per_s: fit30.slope_db_per_s,
        ttail_slope_db_per_s: fitt.slope_db_per_s,
        t20_valid: fit20.time_s.is_finite(),
        t30_valid: fit30.time_s.is_finite(),
        ttail_valid: fitt.time_s.is_finite(),
        n_t20: fit20.count,
        n_t30: fit30.count,
        n_ttail: fitt.count,
        r2_t20: fit20.r2,
        r2_t30: fit30.r2,
        r2_ttail: fitt.r2,
        onset_ms: d.onset_ms,
        peak_ms: ipk as f64 / fs * 1e3,
        noise_db: d.noise_db,
        loss_db: d.loss_db,
        residual_over_noise_db,
        t20_ok: fit20.time_s.is_finite()
            && (!residual_over_noise_db.is_finite() || residual_over_noise_db >= 25.0),
        t20_reliable: fit20.time_s.is_finite() && d.loss_db.abs() <= 1.0,
        curve: if return_curve {
            Some((d.t_ms.clone(), d.edc_db.clone()))
        } else {
            None
        },
    }
}

/// **带限地板**：一个理想脉冲过同一套带限 + EDC 流程得到的 T20。
///
/// 任何「实测/预测 T20」都不可能显著低于它（带宽决定的下限）。
/// 逐模态 T20 解释时必附这个数。
pub fn t20_floor(f0: f64, config: &T20Config, lead_ms: f64, dur_s: f64) -> T20Mode {
    let n = (dur_s * config.fs).max(1.0) as usize;
    let mut ir = vec![0.0f64; n];
    let index = ((lead_ms * 1e-3 * config.fs) as usize).min(n - 1);
    ir[index] = 1.0;
    t20_mode(
        &ir,
        Some(f0),
        (crate::band::F_LO_HZ, crate::band::F_HI_HZ),
        config,
        false,
    )
}

/// 从 onset 起做一遍端到端 EDC（供画图 / 核对）。
///
/// `band` 给出时先带限，再按包络 10% 自动对齐 onset。
pub fn edc(
    ir: &[f64],
    fs: f64,
    band: Option<(f64, f64)>,
    onset_idx: Option<usize>,
    noise_sub: bool,
    noise_frac: f64,
) -> SchroederEdc {
    let mut h = ir.to_vec();
    if let Some((lo, hi)) = band {
        h = band_limit(&h, fs, lo, hi, KERNEL_TAPER, KERNEL_HALF_MS);
    }
    let onset = match onset_idx {
        Some(index) => index,
        None => onset_index(&envelope(&h), 0.1).0,
    };
    schroeder_edc(&h, fs, onset, noise_frac, noise_sub)
}

/// ±1/3 oct 带边：(f0 · 2^(−1/6), f0 · 2^(+1/6))。
pub fn third_oct_edges(f0: f64) -> (f64, f64) {
    let ratio = 2.0f64.powf(1.0 / 3.0);
    (f0 * ratio.powf(-0.5), f0 * ratio.powf(0.5))
}

/// 第一个满足 `y <= threshold` 的下标（`np.searchsorted(-y, -threshold)` 的等价物）。
///
/// Python 侧用 `np.searchsorted(-edc_db, 15.0)` 找「EDC 跌到 −15 dB」的位置。
fn first_at_least(y: &[f64], threshold: f64) -> usize {
    match y.iter().position(|&v| v <= -threshold) {
        Some(index) => index,
        None => y.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synth_mode(f0: f64, t60: f64, fs: f64, dur: f64) -> Vec<f64> {
        let n = (dur * fs) as usize;
        let sigma = DECAY_LOG_60 / t60;
        (0..n)
            .map(|i| {
                let t = i as f64 / fs;
                (-sigma * t).exp() * (2.0 * PI * f0 * t).sin()
            })
            .collect()
    }

    #[test]
    fn schroeder_edc_starts_at_zero_and_is_monotone() {
        let ir = synth_mode(60.0, 0.6, 48_000.0, 3.0);
        let d = edc(&ir, 48_000.0, Some((53.4, 67.4)), None, true, 0.10);
        assert!(d.edc_db[0].abs() < 1e-9, "start {}", d.edc_db[0]);
        for pair in d.edc_db.windows(2) {
            assert!(pair[1] <= pair[0] + 1e-9, "not monotone");
        }
        let minimum = d.edc_db.iter().copied().fold(f64::INFINITY, f64::min);
        assert!(minimum <= -60.0, "min level {minimum}");
    }

    #[test]
    fn t20_reads_back_known_exponential() {
        // metrics.selftest 第 3 条：60 Hz、T60=0.6 s 应读回 0.60（地板 0.10 s → 不受污染）。
        let fs = 48_000.0;
        let ir = synth_mode(60.0, 0.60, fs, 3.0);
        let config = T20Config::default();
        let r = t20_mode(&ir, Some(60.0), (20.0, 200.0), &config, false);
        assert!((r.t20 - 0.60).abs() <= 0.03, "T20 = {}", r.t20);
    }

    #[test]
    fn t30_and_ttail_agree_with_t20_for_pure_exponential() {
        let fs = 48_000.0;
        let f0 = 6.9078 * 100.0 / (PI * 0.60);
        let ir = synth_mode(f0, 0.60, fs, 3.0);
        let r = t20_mode(&ir, Some(f0), (20.0, 200.0), &T20Config::default(), false);
        assert!(
            (r.t30 - r.t20).abs() <= 0.03,
            "T30 {} vs T20 {}",
            r.t30,
            r.t20
        );
        assert!(
            (r.ttail - r.t20).abs() <= 0.05,
            "Ttail {} vs T20 {}",
            r.ttail,
            r.t20
        );
    }

    #[test]
    fn floor_is_below_the_synthetic_mode() {
        let config = T20Config::default();
        let floor = t20_floor(60.0, &config, 50.0, 1.0);
        assert!(floor.t20.is_finite());
        assert!(floor.t20 < 0.6, "floor {} should be < 0.6 s", floor.t20);
    }

    #[test]
    fn band_kernel_is_symmetric_and_unit_peak_at_centre() {
        let kernel = band_kernel(50.0, 200.0, 48_000.0, KERNEL_TAPER, 10.0);
        let taps = kernel.len() / 2;
        // t=0 在 i = taps 处；核关于它对称（零相位）。
        for offset in 1..taps {
            let a = kernel[taps + offset];
            let b = kernel[taps - offset];
            assert!((a - b).abs() < 1e-12, "asymmetry at {offset}: {a} vs {b}");
        }
        assert!(kernel[taps] > 0.0, "centre tap must be positive");
    }
}
