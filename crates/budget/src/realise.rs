//! FIR 实现层：曲线 -> FIR -> 卷积 -> 全部指标，含最小相位/线性相位/复相位受限逆滤波。
//!
//! # 最小相位为什么后振铃最小
//!
//! 在给定幅度响应下，最小相位因果系统的能量最集中在时间原点 —— 也就是说，
//! 它的「尾巴」在所有同幅度的因果实现里最短（Paley-Wiener）。
//! 代价是相位不是零，所以**不能**与其它通道做相位对消；单通道 EQ 用它最划算。
//!
//! 倒谱法（cepstrum）是最小相位的标准构造：`log|G|` -> 折叠 -> 加窗 -> 指数。
//!
//! # 线性相位为什么一定会前振铃
//!
//! 零相位幅度 + 居中 + Hann 窗 = 关于中心对称的 FIR，因果实现要延迟 taps/2。
//! 对称核在 t<0 侧本来就有能量，延迟之后那部分能量落在「峰之前」—— 就是前振铃。
//! 这不是 bug，是对称性的定义使然。

use realfft::num_complex::Complex;
use realfft::RealFftPlanner;

use crate::curve::{percentile, realfft_freqs};
use crate::{band_of, FS, LATE_MS};

/// 一条实现出来的 FIR 及其读数。
#[derive(Clone, Debug, PartialEq)]
pub struct Realised {
    /// FIR 抽头。
    pub fir: Vec<f64>,
    /// 延迟（采样）。
    pub delay: usize,
    /// 实现方式（`"min"` / `"lin"`）。
    pub kind: &'static str,
    /// 截断损失的能量占比（最小相位法才有；线性相位记 0）。
    pub energy_lost: f64,
    /// 带内实测最大增益 [dB]。
    pub actual_max_db: f64,
    /// 带内实测最小增益 [dB]。
    pub actual_min_db: f64,
    /// 带内实测平均增益 [dB]（能量平均）。
    pub actual_mean_db: f64,
}

/// 把 `fgrid` 上的增益曲线铺到全频栅：带内插值、带边升余弦锥形、外面 0。
///
/// 返回 `(f, G_db)`，长度 = `nfft/2 + 1`。
pub fn full_spectrum_db(
    fgrid: &[f64],
    gdb: &[f64],
    nfft: usize,
    lo0: f64,
    lo1: f64,
    hi0: f64,
    hi1: f64,
) -> (Vec<f64>, Vec<f64>) {
    let f = realfft_freqs(nfft, FS);
    let mut g = vec![0.0f64; f.len()];
    for (index, &freq) in f.iter().enumerate() {
        if freq >= lo1 && freq <= hi0 {
            g[index] = interp(freq, fgrid, gdb);
        }
    }
    let g_lo = gdb.first().copied().unwrap_or(0.0);
    let g_hi = gdb.last().copied().unwrap_or(0.0);
    for (index, &freq) in f.iter().enumerate() {
        if freq > lo0 && freq < lo1 {
            let phase = std::f64::consts::PI * (freq - lo0) / (lo1 - lo0);
            g[index] = (0.5 - 0.5 * phase.cos()) * g_lo;
        } else if freq > hi0 && freq < hi1 {
            let phase = std::f64::consts::PI * (freq - hi0) / (hi1 - hi0);
            g[index] = (0.5 + 0.5 * phase.cos()) * g_hi;
        }
    }
    (f, g)
}

/// 线性插值（`np.interp` 的等价物；端点外取端点值）。
pub fn interp(x: f64, xs: &[f64], ys: &[f64]) -> f64 {
    if xs.is_empty() || ys.is_empty() {
        return 0.0;
    }
    if x <= xs[0] {
        return ys[0];
    }
    if x >= xs[xs.len() - 1] {
        return ys[ys.len() - 1];
    }
    let upper = xs.partition_point(|&v| v < x);
    let lower = upper.saturating_sub(1);
    let span = xs[upper] - xs[lower];
    if span <= 0.0 {
        return ys[lower];
    }
    let weight = (x - xs[lower]) / span;
    ys[lower] * (1.0 - weight) + ys[upper] * weight
}

/// 倒谱法最小相位 FIR：同样的幅度下后振铃最小、严格因果、无额外延迟。
///
/// 返回 `(fir, lost)`，`lost` 是被截断掉的那部分能量占比。
///
/// # 实现要点（每一步都踩过）
///
/// 1. 把对数幅度做**偶对称延拓**成实倒谱的输入；
/// 2. 逆变换得到倒谱 `cep`；
/// 3. 最小相位窗 `w = [1, 2, 2, ..., 2, 1]`（只要正时间）；
/// 4. `exp(rfft(cep*w))` 必须是**复数**指数：只取实部再 exp 会退化成零相位核；
/// 5. 逆变换时要喂 rfft 格式（`n/2+1` 个 bin），全长的数组会让 realfft 静默失败返回全零。
pub fn minphase_fir(
    fgrid: &[f64],
    gdb: &[f64],
    taps: usize,
    nfft: Option<usize>,
) -> (Vec<f64>, f64) {
    let nfft = nfft.unwrap_or_else(|| (1 << 17).max(16 * taps));
    let (_, db) = full_spectrum_db(fgrid, gdb, nfft, 42.0, 50.0, 200.0, 215.0);
    let log_mag: Vec<f64> = db
        .iter()
        .map(|v| (10.0f64.powf(v / 20.0)).max(1e-9).ln())
        .collect();
    // 偶对称延拓：full = [lm, lm[-2:0:-1]]（长度 2*(len-1)，要裁/补到 nfft）
    let mut full = Vec::with_capacity(nfft);
    full.extend_from_slice(&log_mag);
    for index in (1..log_mag.len() - 1).rev() {
        full.push(log_mag[index]);
    }
    full.resize(nfft, 0.0);
    let cep = inverse_real(&full, nfft);

    // 最小相位窗：只要正时间的倒谱。
    let mut window = vec![0.0f64; nfft];
    window[0] = 1.0;
    for slot in window.iter_mut().take(nfft / 2).skip(1) {
        *slot = 2.0;
    }
    window[nfft / 2] = 1.0;
    let weighted: Vec<f64> = cep.iter().zip(window.iter()).map(|(a, b)| a * b).collect();

    let min_log = forward_complex(&weighted, nfft);
    let spectrum: Vec<Complex<f64>> = min_log.iter().map(|v| v.exp()).collect();
    let g = inverse_complex(&spectrum, nfft);
    let total: f64 = g.iter().map(|v| v * v).sum();
    let kept: f64 = g.iter().take(taps).map(|v| v * v).sum();
    let lost = if total > 0.0 { 1.0 - kept / total } else { 0.0 };
    (g.into_iter().take(taps).collect(), lost)
}

/// 零相位幅度 -> 线性相位 FIR（居中 + Hann 窗），与项目既有 cut/MIMO 实现一致。
pub fn linphase_fir(fgrid: &[f64], gdb: &[f64], taps: usize, nfft: Option<usize>) -> Vec<f64> {
    let nfft = nfft.unwrap_or_else(|| (1 << 17).max(16 * taps));
    let (_, db) = full_spectrum_db(fgrid, gdb, nfft, 42.0, 50.0, 200.0, 215.0);
    let magnitude: Vec<Complex<f64>> = db
        .iter()
        .map(|v| Complex::new(10.0f64.powf(v / 20.0), 0.0))
        .collect();
    let g0 = inverse_complex(&magnitude, nfft);
    let window = hann(taps + 2);
    // np.roll(g0, taps//2) 是**向后**移：out[i] = g0[(i - taps//2) mod n]。
    // 写成 (i + taps//2) 会把核推到缓冲末尾（实测峰位落在 taps-1）。
    let delay = taps / 2;
    let mut out = vec![0.0f64; taps];
    for (index, slot) in out.iter_mut().enumerate() {
        let rotated = (index + nfft - delay) % nfft;
        *slot = g0[rotated] * window[index + 1];
    }
    out
}

/// 实现一条增益曲线，返回 FIR + 延迟 + 实测读数。
///
/// # 当前只支持两种相位，且**不能指定**
///
/// `kind` 只有两个合法值（见下面对 `match` 的分支）：
///
/// - `"min"`：倒谱法最小相位。相位由传入的**幅度曲线**经 Hilbert 变换唯一确定，**不可另行指定**；
/// - `"lin"`：线性相位（居中 + Hann 窗），相位恒为 0（只剩 `taps/2` 的纯延迟）。
///
/// 因此**混相（mixed phase）在当前链路里不存在**：本函数入参是 dB 曲线 `(fgrid, gdb)`，
/// 没有接受复数目标或相位目标的位置。
/// `design_complex()` 算出的复数谱无法经由本函数落地——
/// 那条路径的相位会在这一步被丢弃。要支持混相，必须新增一个接受复数 FIR 的入口，
/// 并把 `kind` 扩成三态；在有用例需要之前不做（没有使用者的能力是负债）。
pub fn realise(fgrid: &[f64], gdb: &[f64], kind: &str, taps: usize) -> Result<Realised, String> {
    match kind {
        "min" => Ok(realize_minphase(fgrid, gdb, taps)),
        "lin" => {
            let g = linphase_fir(fgrid, gdb, taps, None);
            let (f, mag_db) = fir_response_db(&g, crate::NFFT_EVAL);
            Ok(Realised {
                fir: g,
                delay: taps / 2,
                kind: "lin",
                energy_lost: 0.0,
                actual_max_db: band_max(&f, &mag_db),
                actual_min_db: band_min(&f, &mag_db),
                actual_mean_db: band_mean_energy(&f, &mag_db),
            })
        }
        other => Err(format!("realise: 未知 kind {other}（用 min / lin）")),
    }
}

/// 最小相位实现。
pub fn realize_minphase(fgrid: &[f64], gdb: &[f64], taps: usize) -> Realised {
    let (g, lost) = minphase_fir(fgrid, gdb, taps, None);
    let peak = g
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
        .map(|(i, _)| i)
        .unwrap_or(0);
    let (f, mag_db) = fir_response_db(&g, crate::NFFT_EVAL);
    Realised {
        fir: g,
        delay: peak,
        kind: "min",
        energy_lost: lost,
        actual_max_db: band_max(&f, &mag_db),
        actual_min_db: band_min(&f, &mag_db),
        actual_mean_db: band_mean_energy(&f, &mag_db),
    }
}

/// FIR 的幅度响应 [dB]（`20*log10(|rfft(g, nfft)|)`，地板 1e-12）。
///
/// 必须取复数半谱的**模**：只取实部会在相位非零处给出负数，
/// 再夹到地板就变成一串 −240 dB 的假读数（踩过）。
pub fn fir_response_db(g: &[f64], nfft: usize) -> (Vec<f64>, Vec<f64>) {
    let f = realfft_freqs(nfft, FS);
    let spectrum = forward_complex(g, nfft);
    let magnitude: Vec<f64> = spectrum
        .iter()
        .map(|v| 20.0 * v.norm().max(1e-12).log10())
        .collect();
    (f, magnitude)
}

/// 带内群延迟 [ms]（相位解缠后的负导数）。
pub fn group_delay_ms(g: &[f64], nfft: usize) -> (Vec<f64>, Vec<f64>) {
    let f = realfft_freqs(nfft, FS);
    let spectrum = forward_complex(g, nfft);
    let phase: Vec<f64> = spectrum.iter().map(|v| v.im.atan2(v.re)).collect();
    let unwrapped = unwrap(&phase);
    let mut gd = Vec::with_capacity(unwrapped.len().saturating_sub(1));
    for index in 0..unwrapped.len().saturating_sub(1) {
        let dphi = unwrapped[index + 1] - unwrapped[index];
        let df = f[index + 1] - f[index];
        gd.push(-dphi / (2.0 * std::f64::consts::PI * df) * 1e3);
    }
    (f[..f.len().saturating_sub(1)].to_vec(), gd)
}

/// 把 FIR 卷到 IR 上（`mode="full"` 之后按延迟切回）。
pub fn apply_filter(hc: &[f64], g: &[f64], delay: usize) -> Vec<f64> {
    let full = convolve_full(hc, g);
    let start = delay.min(full.len());
    let end = (delay + hc.len() + g.len()).min(full.len());
    full[start..end].to_vec()
}

/// 复相位受限逆滤波的设计值统计。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ComplexInfo {
    /// 预算上限 [dB]。
    pub cap_db: f64,
    /// 抽头地板 [dB]。
    pub floor_db: f64,
    /// 目标电平 [dB]。
    pub target_db: f64,
    /// 设计最大增益 [dB]。
    pub design_max_db: f64,
    /// 设计最小增益 [dB]。
    pub design_min_db: f64,
    /// 设计平均增益 [dB]。
    pub design_mean_db: f64,
}

/// 复相位受限逆滤波：`G = clip(T/|H|, floor, cap) * exp(-j arg H)`。
///
/// 性质：`H*G = |H|*gmag`，**恒为实数正数**，相位被完全对消。
/// 所以「总响应」在带内永远是零相位；幅度 = `min(T, cap*|H|)`（受预算约束的谷填不满）。
/// `cap_db = 0` 时等价于「只削峰 + 相位对消」，不需要任何放大。
///
/// # ⚠ 本函数**没有任何生产消费者**（2026-12-10 核实）
///
/// 全仓唯一调用方是 `examples/parity.rs`（与 Python 参考实现对拍），不是生产路径。
/// 原因：下游的 `realise()` 只接受**幅度曲线**并只产生 `min` / `lin` 两种相位，
/// 接不住本函数返回的复数谱。
///
/// **所以上面那句「相位被完全对消」在当前交付链路里并未发生**——
/// 它描述的是本函数自身的数学性质，不是系统的实际行为。
/// 该链路要真正可用，还需要一个接受复数 FIR 的落地入口（见 `realise()` 的文档）。
/// 在有用例需要之前不补：没有使用者的能力是负债。
pub fn design_complex(
    hc: &[f64],
    cap_db: f64,
    floor_db: f64,
    target: Option<f64>,
    nfft: usize,
) -> (Vec<f64>, Vec<Complex<f64>>, ComplexInfo) {
    let spectrum = forward_complex(hc, nfft);
    let f = realfft_freqs(nfft, FS);
    let band: Vec<bool> = f.iter().map(|&v| band_of(v)).collect();
    let m_db: Vec<f64> = spectrum
        .iter()
        .map(|v| 20.0 * v.norm().max(1e-20).log10())
        .collect();
    let t_db = match target {
        Some(value) => value,
        None => {
            let values: Vec<f64> = m_db
                .iter()
                .zip(band.iter())
                .filter(|(_, &inside)| inside)
                .map(|(&v, _)| v)
                .collect();
            percentile(&values, 50.0)
        }
    };
    let g_db: Vec<f64> = m_db
        .iter()
        .map(|&value| (t_db - value).clamp(floor_db, cap_db))
        .collect();
    let gmag: Vec<f64> = g_db.iter().map(|v| 10.0f64.powf(v / 20.0)).collect();
    let mut g = vec![Complex::new(0.0, 0.0); f.len()];
    for (index, &inside) in band.iter().enumerate() {
        if inside {
            let angle = spectrum[index].im.atan2(spectrum[index].re);
            // G = gmag * exp(-j*arg H)：相位被完全对消。
            g[index] = Complex::new(gmag[index], 0.0) * Complex::new(0.0, -angle).exp();
        }
    }
    let g_lo = gmag
        .iter()
        .zip(band.iter())
        .find(|(_, &b)| b)
        .map(|(&v, _)| v)
        .unwrap_or(1.0);
    // 用 rev().find() 而不是 filter().last()：后者会把整个迭代器走完再取末项。
    let g_hi = gmag
        .iter()
        .zip(band.iter())
        .rev()
        .find(|(_, &b)| b)
        .map(|(&v, _)| v)
        .unwrap_or(1.0);
    for (index, &freq) in f.iter().enumerate() {
        let angle = spectrum[index].im.atan2(spectrum[index].re);
        if freq > 42.0 && freq < 50.0 {
            let phase = std::f64::consts::PI * (freq - 42.0) / (50.0 - 42.0);
            let weight = 0.5 - 0.5 * phase.cos();
            g[index] = Complex::new(weight * g_lo, 0.0) * Complex::new(0.0, -angle).exp();
        } else if freq > 200.0 && freq < 215.0 {
            let phase = std::f64::consts::PI * (freq - 200.0) / (215.0 - 200.0);
            let weight = 0.5 + 0.5 * phase.cos();
            g[index] = Complex::new(weight * g_hi, 0.0) * Complex::new(0.0, -angle).exp();
        } else if freq <= 42.0 || freq >= 215.0 {
            g[index] = Complex::new(0.0, 0.0);
        }
    }
    let band_db: Vec<f64> = g_db
        .iter()
        .zip(band.iter())
        .filter(|(_, &inside)| inside)
        .map(|(&v, _)| v)
        .collect();
    let info = ComplexInfo {
        cap_db,
        floor_db,
        target_db: t_db,
        design_max_db: band_db.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        design_min_db: band_db.iter().copied().fold(f64::INFINITY, f64::min),
        design_mean_db: band_db.iter().sum::<f64>() / band_db.len().max(1) as f64,
    };
    (f, g, info)
}

/// 一条测量结果（对 IR 做的全部分析）。
#[derive(Clone, Debug, PartialEq)]
pub struct MeasureRow {
    /// 未带限 IR 的平坦度 B [dB]。
    pub b_raw: f64,
    /// 带限 IR 的平坦度 B [dB]。
    pub b_band: f64,
    /// 收尾时间 t(−10) [ms]。
    pub t10_ms: f64,
    /// 峰值位置 [ms]。
    pub peak_ms: f64,
    /// 峰值相对参考的移动 [ms]（给了 base_pk 才有意义，否则 NaN）。
    pub peak_shift_ms: f64,
    /// late50（峰值后 50 ms 起的能量 / 峰值后的总能量）[%] —— **主口径**。
    pub late50: f64,
    /// 峰固定为未处理 IR 峰位的 late50 [%]（抗「峰漂移」）。
    pub late50_fixed: f64,
    /// late50 的分母换成整段带限能量 [%]。
    pub late50_total: f64,
    /// 同上，峰固定版。
    pub late50_total_fixed: f64,
    /// 峰前能量占比 [%]（late50 看不见这一项）。
    pub pre_share: f64,
    /// 整段带限总能量（绝对量，仅在同一条基线内可比）。
    pub abs_total: f64,
    /// 峰值后的晚到能量（绝对量）。
    pub abs_late: f64,
    /// 峰值后 50 ms 内的早到能量（绝对量）。
    pub abs_early: f64,
    /// 带限 IR 的峰值下标。
    pub pk: usize,
}

/// 对 `y` 做全套测量。
///
/// `pk_fixed` 是「峰固定」版本的参考峰位（一般是未处理 IR 的峰位）；
/// `base_pk` 给了就额外报峰位移。
pub fn measure(y: &[f64], pk_fixed: usize, base_pk: Option<usize>) -> MeasureRow {
    let hb = crate::bandpass_linear(y, crate::BAND.0, crate::BAND.1);
    let energy: Vec<f64> = hb.iter().map(|v| v * v).collect();
    let pk = hb
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
        .map(|(i, _)| i)
        .unwrap_or(0);
    let skip = (LATE_MS * 1e-3 * FS) as usize;
    let i50o = pk + skip;
    let i50f = pk_fixed + skip;
    let total: f64 = energy.iter().sum();
    let late_o: f64 = energy.get(i50o..).map(|s| s.iter().sum()).unwrap_or(0.0);
    let late_f: f64 = energy.get(i50f..).map(|s| s.iter().sum()).unwrap_or(0.0);
    let after_peak: f64 = energy.get(pk..).map(|s| s.iter().sum()).unwrap_or(0.0);
    let after_fixed: f64 = energy
        .get(pk_fixed..)
        .map(|s| s.iter().sum())
        .unwrap_or(0.0);
    let early_o: f64 = energy
        .get(pk..(pk + skip).min(energy.len()))
        .map(|s| s.iter().sum())
        .unwrap_or(0.0);
    let pre_share = if total > 0.0 {
        energy
            .get(..pk)
            .map(|s| s.iter().sum::<f64>())
            .unwrap_or(0.0)
            / total
            * 100.0
    } else {
        f64::NAN
    };
    let ratio = |numerator: f64, denominator: f64| {
        if denominator > 0.0 {
            numerator / denominator * 100.0
        } else {
            f64::NAN
        }
    };
    MeasureRow {
        b_raw: crate::flatness_b(y),
        b_band: crate::flatness_b(&hb),
        t10_ms: crate::t10_ms(y),
        peak_ms: pk as f64 / FS * 1e3,
        peak_shift_ms: base_pk
            .map(|base| (pk as f64 - base as f64) / FS * 1e3)
            .unwrap_or(f64::NAN),
        late50: ratio(late_o, after_peak),
        late50_fixed: ratio(late_f, after_fixed),
        late50_total: ratio(late_o, total),
        late50_total_fixed: ratio(late_f, total),
        pre_share,
        abs_total: total,
        abs_late: late_o,
        abs_early: early_o,
        pk,
    }
}

// ---------------------------------------------------------------------------
// FFT 小工具（薄封 realfft，全部归一化为 numpy 语义）
// ---------------------------------------------------------------------------

/// 实数前向 FFT（补零到 n），返回复数半谱。
pub(crate) fn forward_complex(x: &[f64], n: usize) -> Vec<Complex<f64>> {
    let mut planner = RealFftPlanner::<f64>::new();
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
pub(crate) fn inverse_complex(spec: &[Complex<f64>], n: usize) -> Vec<f64> {
    let mut planner = RealFftPlanner::<f64>::new();
    let fft = planner.plan_fft_inverse(n);
    // 逆变换的**输入**是 n/2+1 个复数 bin、**输出**是 n 个实数。
    // 用 make_output_vec().len()（= n）去 reshape 输入会让 realfft 因长度不符静默返回全零。
    let bins = fft.make_input_vec().len();
    let mut buffer = spec.to_vec();
    buffer.resize(bins, Complex::new(0.0, 0.0));
    let mut out = fft.make_output_vec();
    let _ = fft.process(&mut buffer, &mut out);
    let scale = 1.0 / n as f64;
    out.iter().map(|v| v * scale).collect()
}

/// 实对称谱（长度 n）的逆变换。
///
/// **必须只取前 n/2+1 个 bin 交给 irfft**：全长 n 的数组不是 rfft 的输入格式，
/// 直接传给 realfft 会因长度不匹配静默失败、返回全零（踩过：FIR 幅度变成 −240 dB 地板）。
/// 这里的谱来自对称延拓，本来满足 Hermitian 对称，取半边是无损的。
pub(crate) fn inverse_real(spec_re: &[f64], n: usize) -> Vec<f64> {
    let half = n / 2 + 1;
    let spec: Vec<Complex<f64>> = spec_re
        .iter()
        .take(half)
        .map(|&v| Complex::new(v, 0.0))
        .collect();
    inverse_complex(&spec, n)
}

fn convolve_full(x: &[f64], g: &[f64]) -> Vec<f64> {
    if x.is_empty() || g.is_empty() {
        return Vec::new();
    }
    if x.len() < g.len() {
        let mut out = vec![0.0f64; x.len() + g.len() - 1];
        for (i, &a) in x.iter().enumerate() {
            if a == 0.0 {
                continue;
            }
            for (j, &b) in g.iter().enumerate() {
                out[i + j] += a * b;
            }
        }
        return out;
    }
    let need = x.len() + g.len() - 1;
    let n = need.next_power_of_two();
    let a = forward_complex(x, n);
    let b = forward_complex(g, n);
    let mut product = vec![Complex::new(0.0, 0.0); a.len()];
    for index in 0..a.len() {
        product[index] = a[index] * b[index];
    }
    let mut out = inverse_complex(&product, n);
    out.truncate(need);
    out
}

fn hann(n: usize) -> Vec<f64> {
    if n <= 1 {
        return vec![1.0; n];
    }
    (0..n)
        .map(|k| 0.5 - 0.5 * (2.0 * std::f64::consts::PI * k as f64 / (n - 1) as f64).cos())
        .collect()
}

fn unwrap(phase: &[f64]) -> Vec<f64> {
    let mut out = Vec::with_capacity(phase.len());
    if phase.is_empty() {
        return out;
    }
    out.push(phase[0]);
    let mut offset = 0.0f64;
    for index in 1..phase.len() {
        let mut delta = phase[index] - phase[index - 1];
        while delta > std::f64::consts::PI {
            offset -= 2.0 * std::f64::consts::PI;
            delta -= 2.0 * std::f64::consts::PI;
        }
        while delta < -std::f64::consts::PI {
            offset += 2.0 * std::f64::consts::PI;
            delta += 2.0 * std::f64::consts::PI;
        }
        out.push(phase[index] + offset);
    }
    out
}

fn band_max(f: &[f64], values: &[f64]) -> f64 {
    f.iter()
        .zip(values.iter())
        .filter(|(&freq, _)| band_of(freq))
        .map(|(_, &v)| v)
        .fold(f64::NEG_INFINITY, f64::max)
}

fn band_min(f: &[f64], values: &[f64]) -> f64 {
    f.iter()
        .zip(values.iter())
        .filter(|(&freq, _)| band_of(freq))
        .map(|(_, &v)| v)
        .fold(f64::INFINITY, f64::min)
}

fn band_mean_energy(f: &[f64], values: &[f64]) -> f64 {
    let powers: Vec<f64> = f
        .iter()
        .zip(values.iter())
        .filter(|(&freq, _)| band_of(freq))
        .map(|(_, &v)| 10.0f64.powf(v / 10.0))
        .collect();
    if powers.is_empty() {
        f64::NAN
    } else {
        10.0 * (powers.iter().sum::<f64>() / powers.len() as f64).log10()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpolate_hits_knots() {
        let xs = [50.0, 100.0, 200.0];
        let ys = [-3.0, 0.0, 3.0];
        assert!((interp(50.0, &xs, &ys) + 3.0).abs() < 1e-12);
        assert!((interp(100.0, &xs, &ys)).abs() < 1e-12);
        assert!((interp(200.0, &xs, &ys) - 3.0).abs() < 1e-12);
        assert!((interp(75.0, &xs, &ys) + 1.5).abs() < 1e-12);
    }

    #[test]
    fn flat_curve_gives_flat_fir_response() {
        // 0 dB 平坦增益 -> 响应在带内应当 ≈ 0 dB。
        let fgrid = crate::curve::geomspace(50.0, 200.0, 64);
        let gdb = vec![0.0f64; 64];
        let realised = realise(&fgrid, &gdb, "min", 4096).unwrap();
        assert!(
            realised.actual_max_db.abs() < 0.6,
            "max {} dB",
            realised.actual_max_db
        );
        assert!(
            realised.actual_min_db.abs() < 0.6,
            "min {} dB",
            realised.actual_min_db
        );
    }

    #[test]
    fn minphase_has_no_preringing() {
        // 最小相位 FIR 的能量应当集中在开头：峰位远小于 taps/2。
        let fgrid = crate::curve::geomspace(50.0, 200.0, 64);
        let gdb: Vec<f64> = fgrid.iter().map(|_| 0.0).collect();
        let realised = realise(&fgrid, &gdb, "min", 4096).unwrap();
        assert!(realised.delay < 4096 / 8, "delay {}", realised.delay);
        // 截断损失应当很小（最小相位能量本来就集中在开头）。
        assert!(
            realised.energy_lost < 0.05,
            "energy lost {}",
            realised.energy_lost
        );
    }

    #[test]
    fn linphase_is_symmetric_around_its_delay() {
        let fgrid = crate::curve::geomspace(50.0, 200.0, 64);
        let gdb = vec![0.0f64; 64];
        let g = linphase_fir(&fgrid, &gdb, 1024, None);
        let peak = g
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
            .map(|(i, _)| i)
            .unwrap();
        assert!(
            (peak as i64 - 512).abs() < 4,
            "linphase peak at {peak}, expected near 512"
        );
    }
}
