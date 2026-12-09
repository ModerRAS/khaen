//! 离线测量分析：raw 解码、.npy 读取、线性相位带限、IR 指标与声压级换算。
//!
//! # 为什么有这个模块（2026-12-09）
//!
//! 用户明确要求「不要再写 Python」：这批指标原先散在 tmp/_lead/bench/ 的
//! an_d12.py / an_1500b.py / an_rep.py / _spl.py / build_plant3.py 里，同一段反卷积、
//! 同一段带限写了十几遍，而且 tmp 是临时区，任务结束就删。这里把**口径**固化下来：
//!
//! | 量 | 定义 | 来源 |
//! | --- | --- | --- |
//! | 系统 IR | 录音对已知扫频做 Farina 反卷积，峰值前 20 ms 起截 4 s | an_d12.py system_ir |
//! | B | 7 个 1/3 oct 带（50..200 Hz）电平的 p95 − p5（dB） | khaen_lab.metrics.flatness_b |
//! | late50 | 50-200 Hz 线性带限后，峰值后 50 ms 起的能量 ÷ 峰值后总能量（%） | an_d12.py |
//! | 200-300ms | 同一带限，峰值后 200–300 ms 内最大绝对值 ÷ 峰值（dB） | an_d12.py |
//! | EDT/T20/T30 | 对**再次**带限的 IR 做 Schroeder 反向积分，在 0..-10 / -5..-25 / -5..-35 dB 拟合 | khaen_lab.metrics.decay_times |
//! | SPL | dBFS + 112.2 + SensFactor | _spl.py |
//!
//! # 为什么带限必须用 8193 抽头时域 FIR
//!
//! docs/algorithms/modal/METRICS.md §12 实测：同一批采集换五种带限方式，收尾时间从
//! 24.9 ms 跨到 64.0 ms。频域矩形窗等价于在循环缓冲区上硬切，会把带外能量绕回窗口另一端，
//! 凭空造出「末尾的峰」（2026-12-08 就是据此误判了「时间折叠」）。因此这里与 Python 一样
//! 用 Hamming 窗 sinc 低通相减，并用 FFT 做**线性**卷积（不是循环）。
//!
//! # 为什么不能直接复用 khaen-bench 的 lowpass_fir
//!
//! 那条实现（crates/khaen-bench/src/lib.rs:660）是 Hann 窗 + DC 归一化 + cycles-per-sample
//! 单位；而 Python 侧是 Hamming 窗 + 不归一 + Hz 单位。带通是两条低通相减，**DC 归一化在
//! 差分里不抵消**，换过去会整体改变带限增益、历史数字立刻不可比。故只复用它的思路，不用它。

use std::f64::consts::PI;
use std::path::Path;

use crate::deconvolve::deconvolve_with_nfft;
use crate::microfft::{irfft, next_pow2_at_least, rfft, C64};
use crate::rt60::{linear_fit, percentile_linear};

/// 采样率：MOTU 与 UMIK-1 全链路固定 48 kHz。
pub const SAMPLE_RATE_HZ: f64 = 48_000.0;

/// 平坦度 B 用的 7 个 1/3 倍频程中心频率（METRICS.md §2.1）。
pub const MEASURE_BANDS_HZ: [f64; 7] = [50.0, 63.0, 80.0, 100.0, 125.0, 160.0, 200.0];

/// 反卷积变换长度（2^21 = 43.7 s；与 Python 侧 `N=1<<21` 同值）。
///
/// 为什么不用「两段之和的下一个 2 的幂」：9–10 s 录音 + 3 s 扫频只到 2^20（21.8 s），
/// 房间长尾会绕回开头；Python 侧固定 2^21，离线对拍必须同一个窗口。
pub const DEFAULT_DECONV_NFFT: usize = 1 << 21;

/// 频谱网格长度（2^19；与 Python `ev()` 里 `np.fft.rfft(h, 1<<19)` 同网格）。
pub const DEFAULT_SPEC_NFFT: usize = 1 << 19;

/// 系统 IR 保留长度（s）。
pub const DEFAULT_KEEP_SECONDS: f64 = 4.0;

/// 峰值前保留量（s）：IR 峰值不一定在第 0 点，前面要留一段才能看到前响应。
pub const PRE_PEAK_SECONDS: f64 = 0.02;

/// 线性相位带限抽头数（METRICS.md §12.4 规定指标固定用 FIR 8193）。
pub const DEFAULT_BANDPASS_TAPS: usize = 8193;

/// 反卷积正则化（相对 max|X|^2；离线分析脚本同值）。
pub const DEFAULT_DECONV_REG: f64 = 1e-6;

/// 声压级换算常数：SPL = dBFS + 112.2 + SensFactor。
pub const SPL_OFFSET_DB: f64 = 112.2;

/// 本机 UMIK 的 SensFactor（dB；见 _spl.py 与 CAL 标定记录）。
pub const UMIK_SENS_FACTOR_DB: f64 = -0.011;

/// Schroeder 曲线的积分下限（dB）：更低的部分是噪声尾巴，会拟合出假斜率。
pub const DECAY_NOISE_FLOOR_DB: f64 = -60.0;

/// late50 的起点（峰值后 s）。
pub const LATE_AFTER_SECONDS: f64 = 0.05;

/// 200–300 ms 尾窗的起点（峰值后 s）。
pub const TAIL_WINDOW_START_S: f64 = 0.2;
/// 200–300 ms 尾窗的终点（峰值后 s）。
pub const TAIL_WINDOW_END_S: f64 = 0.3;

/// 浮点下限（与 Python 的 `+ 1e-30` 同口径，避免 log10(0)）。
const TINY: f64 = 1e-30;

// ---------------------------------------------------------------------------
// 原始录音：S24_3LE 交错字节
// ---------------------------------------------------------------------------

/// 单通道选择方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelSelection {
    /// 只取一个物理通道（plant 构建：UMIK ch0 / MOTU ch0、ch1）。
    Single(usize),
    /// 所有通道算术平均（指标反解：UMIK 两路实测相关系数 1.0000，平均只为降噪）。
    Mean,
}

/// 解码后的一段录音。
#[derive(Clone, Debug, PartialEq)]
pub struct RawRecording {
    /// 帧数（已解码样本数）。
    pub frames: usize,
    /// 文件里的通道数。
    pub channels: usize,
    /// 采样率（Hz）。
    pub sample_rate_hz: f64,
    /// 选定通道的样本（已归一化到 [-1, 1)）。
    pub samples: Vec<f64>,
    /// 不足一帧、被丢掉的尾部字节数（Python 同样截掉；留档是为了不静默吞数据）。
    pub trailing_bytes: usize,
}

/// 24-bit 小端三字节 → 有符号整数（两补码）。
fn s24_le(raw: &[u8]) -> i32 {
    let value = i32::from(raw[0]) | (i32::from(raw[1]) << 8) | (i32::from(raw[2]) << 16);
    // 手工符号扩展：24 位里最高位是 bit23。
    (value << 8) >> 8
}

/// 解码 S24_3LE 交错字节（frame, channel, byte 交错）。
///
/// 归一化除数 8388608 = 2^23（与 Python `/ 8388608.0` 一致；满量程正弦峰值不是 1.0，
/// 而是 0.99999988，这一点在 SPL 换算里也被沿用，不做「修正」）。
pub fn decode_s24_3le(
    bytes: &[u8],
    channels: usize,
    selection: ChannelSelection,
) -> Result<RawRecording, String> {
    if channels == 0 {
        return Err("decode_s24_3le: channels must be >= 1".to_string());
    }
    let frame_bytes = channels * 3;
    let frames = bytes.len() / frame_bytes;
    if frames == 0 {
        return Err(format!(
            "decode_s24_3le: {} bytes is shorter than one {}-channel frame",
            bytes.len(),
            channels
        ));
    }
    if let ChannelSelection::Single(channel) = selection {
        if channel >= channels {
            return Err(format!(
                "decode_s24_3le: channel {channel} out of range for {channels} channels"
            ));
        }
    }
    let mut samples = Vec::with_capacity(frames);
    for frame in 0..frames {
        let base = frame * frame_bytes;
        match selection {
            ChannelSelection::Single(channel) => {
                let offset = base + channel * 3;
                samples.push(f64::from(s24_le(&bytes[offset..offset + 3])) / 8_388_608.0);
            }
            ChannelSelection::Mean => {
                let mut sum = 0i64;
                for channel in 0..channels {
                    let offset = base + channel * 3;
                    sum += i64::from(s24_le(&bytes[offset..offset + 3]));
                }
                // 先整数求和再除：与「逐通道各自除 2^23 再平均」数学等价，
                // 但少一次舍入，且避免大通道数（20 路 MOTU）时的累加噪声。
                samples.push(sum as f64 / (8_388_608.0 * channels as f64));
            }
        }
    }
    Ok(RawRecording {
        frames,
        channels,
        sample_rate_hz: SAMPLE_RATE_HZ,
        samples,
        trailing_bytes: bytes.len() - frames * frame_bytes,
    })
}

/// 读一个 S24_3LE 交错 raw 文件并按 selection 取出单通道。
pub fn read_s24_3le_file(
    path: &Path,
    channels: usize,
    selection: ChannelSelection,
) -> Result<RawRecording, String> {
    let bytes = std::fs::read(path).map_err(|error| format!("read {}: {error}", path.display()))?;
    decode_s24_3le(&bytes, channels, selection)
}

// ---------------------------------------------------------------------------
// .npy：扫频参考与频率轴
// ---------------------------------------------------------------------------

/// 一个已解析的 .npy 数组（一律转成 f64，C 序展平）。
#[derive(Clone, Debug, PartialEq)]
pub struct NpyArray {
    /// 形状（如 `[144000]`）。
    pub shape: Vec<usize>,
    /// 展平后的数据。
    pub data: Vec<f64>,
}

impl NpyArray {
    /// 元素个数。
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// 当作一维数组取用（多维直接报错，避免静默按错误步长解释）。
    pub fn as_1d(&self) -> Result<&[f64], String> {
        if self.shape.len() != 1 {
            return Err(format!(
                "npy: expected a 1-D array, got shape {:?}",
                self.shape
            ));
        }
        Ok(&self.data)
    }
}

/// 解析 .npy 头部描述字典里的形状。
fn parse_shape(header: &str) -> Option<Vec<usize>> {
    let start = header
        .find("'shape'")
        .or_else(|| header.find("\"shape\""))?;
    let rest = &header[start..];
    let open = rest.find('(')?;
    let close = rest[open..].find(')')? + open;
    let inner = &rest[open + 1..close];
    let mut shape = Vec::new();
    for item in inner.split(',') {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        shape.push(item.parse::<usize>().ok()?);
    }
    Some(shape)
}

/// 解析 .npy 头部的 descr 字段。
fn parse_descr(header: &str) -> Option<String> {
    let start = header
        .find("'descr'")
        .or_else(|| header.find("\"descr\""))?;
    let rest = &header[start..];
    let colon = rest.find(':')?;
    let after = &rest[colon..];
    let quote = after.find('\'')?;
    let tail = &after[quote + 1..];
    let end = tail.find('\'')?;
    Some(tail[..end].to_string())
}

/// 解析 .npy 字节（v1.0/2.0/3.0 头；只支持小端 f8/f4 与 C 序）。
///
/// 为什么自己写：仓库里没有任何 npy/npz 读取实现，而扫频参考只能是 .npy
/// （`sweep_hi.npy` 144000 个 f64）。npy 格式本身只有「magic + 头长 + ASCII 字典 + 裸数据」，
/// 为它引一个 crate 不划算（离线依赖要能命中缓存）。
pub fn parse_npy(bytes: &[u8]) -> Result<NpyArray, String> {
    const MAGIC: [u8; 6] = [0x93, b'N', b'U', b'M', b'P', b'Y'];
    if bytes.len() < 10 || bytes[..6] != MAGIC {
        return Err("npy: bad magic (not a .npy file)".to_string());
    }
    let major = bytes[6];
    let header_len = match major {
        1 => usize::from(u16::from_le_bytes([bytes[8], bytes[9]])),
        2 | 3 => {
            if bytes.len() < 12 {
                return Err("npy: truncated v2/v3 header".to_string());
            }
            u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize
        }
        other => return Err(format!("npy: unsupported format version {other}")),
    };
    let header_start: usize = if major == 1 { 10 } else { 12 };
    let header_end = header_start
        .checked_add(header_len)
        .filter(|end| *end <= bytes.len())
        .ok_or_else(|| "npy: truncated header".to_string())?;
    let header = std::str::from_utf8(&bytes[header_start..header_end])
        .map_err(|error| format!("npy: header is not UTF-8/ASCII: {error}"))?;
    if let Some(order_start) = header.find("'fortran_order'") {
        if header[order_start..].contains("True") {
            return Err("npy: Fortran-order arrays are not supported".to_string());
        }
    }
    let shape =
        parse_shape(header).ok_or_else(|| "npy: header has no parsable shape".to_string())?;
    if shape.is_empty() {
        return Err("npy: scalar (0-d) arrays are not supported".to_string());
    }
    let descr =
        parse_descr(header).ok_or_else(|| "npy: header has no parsable descr".to_string())?;
    let element_bytes = match descr.as_str() {
        "<f8" | "|f8" => 8usize,
        "<f4" | "|f4" => 4,
        other => {
            return Err(format!(
                "npy: unsupported dtype {other:?} (only little-endian <f8/<f4)"
            ))
        }
    };
    let count: usize = shape.iter().product();
    let payload = &bytes[header_end..];
    let needed = count
        .checked_mul(element_bytes)
        .ok_or_else(|| "npy: shape overflows".to_string())?;
    if payload.len() < needed {
        return Err(format!(
            "npy: payload {} bytes is shorter than {} elements x {} bytes",
            payload.len(),
            count,
            element_bytes
        ));
    }
    let mut data = Vec::with_capacity(count);
    for index in 0..count {
        let offset = index * element_bytes;
        if element_bytes == 8 {
            let mut raw = [0u8; 8];
            raw.copy_from_slice(&payload[offset..offset + 8]);
            data.push(f64::from_le_bytes(raw));
        } else {
            let mut raw = [0u8; 4];
            raw.copy_from_slice(&payload[offset..offset + 4]);
            data.push(f64::from(f32::from_le_bytes(raw)));
        }
    }
    Ok(NpyArray { shape, data })
}

/// 读一个 .npy 文件。
pub fn read_npy(path: &Path) -> Result<NpyArray, String> {
    let bytes = std::fs::read(path).map_err(|error| format!("read {}: {error}", path.display()))?;
    parse_npy(&bytes)
}

// ---------------------------------------------------------------------------
// 线性插值 / 窗函数法 FIR / 线性卷积
// ---------------------------------------------------------------------------

/// 一维线性插值（与 np.interp 同口径：区间外夹取端点值）。
pub fn interp_linear(x: &[f64], xp: &[f64], fp: &[f64]) -> Result<Vec<f64>, String> {
    if xp.len() != fp.len() || xp.is_empty() {
        return Err("interp_linear: xp/fp length mismatch or empty".to_string());
    }
    let mut out = Vec::with_capacity(x.len());
    for value in x {
        if !value.is_finite() {
            return Err("interp_linear: non-finite query".to_string());
        }
        if *value <= xp[0] {
            out.push(fp[0]);
            continue;
        }
        if *value >= xp[xp.len() - 1] {
            out.push(fp[fp.len() - 1]);
            continue;
        }
        // 单调升序网格（rfftfreq 天然如此）：二分定位后线性插值。
        let mut low = 0usize;
        let mut high = xp.len() - 1;
        while high - low > 1 {
            let middle = (low + high) / 2;
            if xp[middle] <= *value {
                low = middle;
            } else {
                high = middle;
            }
        }
        let span = xp[high] - xp[low];
        let weight = if span.abs() > 0.0 {
            (*value - xp[low]) / span
        } else {
            0.0
        };
        out.push(fp[low] * (1.0 - weight) + fp[high] * weight);
    }
    Ok(out)
}

/// np.sinc(x) = sin(pi x) / (pi x)（注意不是 sin(x)/x）。
fn np_sinc(x: f64) -> f64 {
    if x.abs() < 1.0e-12 {
        1.0
    } else {
        (PI * x).sin() / (PI * x)
    }
}

/// 窗函数法低通核：`2*fc/fs * sinc(2*fc/fs*n) * hamming(taps)`。
///
/// 与 Python `khaen_lab.dsp._lowpass_kernel` 逐项一致（Hamming 0.54/0.46，不归一化 DC）。
pub fn lowpass_kernel(
    cutoff_hz: f64,
    taps: usize,
    sample_rate_hz: f64,
) -> Result<Vec<f64>, String> {
    if taps < 3 {
        return Err(format!("lowpass_kernel: taps {taps} must be >= 3"));
    }
    // 抽头数为偶数时，「same」取样的中心落在半样本上，与 scipy 的取法不再一致。
    if taps % 2 == 0 {
        return Err(format!("lowpass_kernel: taps {taps} must be odd"));
    }
    if !(cutoff_hz.is_finite() && cutoff_hz > 0.0 && cutoff_hz < sample_rate_hz / 2.0) {
        return Err(format!(
            "lowpass_kernel: cutoff {cutoff_hz} Hz must be in (0, Nyquist)"
        ));
    }
    if !(sample_rate_hz.is_finite() && sample_rate_hz > 0.0) {
        return Err("lowpass_kernel: sample rate must be > 0".to_string());
    }
    let middle = (taps - 1) as f64 / 2.0;
    let normalized = 2.0 * cutoff_hz / sample_rate_hz;
    let mut kernel = Vec::with_capacity(taps);
    for index in 0..taps {
        let offset = index as f64 - middle;
        let window = 0.54 - 0.46 * (2.0 * PI * index as f64 / (taps - 1) as f64).cos();
        kernel.push(normalized * np_sinc(normalized * offset) * window);
    }
    Ok(kernel)
}

/// 带通核 = 高边低通 − 低边低通（与 Python `bandpass_linear` 同构造）。
pub fn bandpass_kernel(
    low_hz: f64,
    high_hz: f64,
    taps: usize,
    sample_rate_hz: f64,
) -> Result<Vec<f64>, String> {
    if !(high_hz > low_hz) {
        return Err(format!(
            "bandpass_kernel: require high {high_hz} > low {low_hz}"
        ));
    }
    let high = lowpass_kernel(high_hz, taps, sample_rate_hz)?;
    let low = lowpass_kernel(low_hz, taps, sample_rate_hz)?;
    Ok(high
        .iter()
        .zip(low.iter())
        .map(|(high_value, low_value)| high_value - low_value)
        .collect())
}

/// 线性卷积并取「same」段（等价 scipy.signal.fftconvolve(..., mode="same")）。
///
/// 用 FFT 而不是直接卷积：8193 抽头 × 192000 样本直接卷是 1.5 G 次乘加，
/// 而 FFT 只要 3 次 2^18 点变换。用线性卷积而不是频域乘窗，是为了不产生
/// 「带外能量绕回窗口另一端」的假峰（METRICS.md §9）。
pub fn convolve_same(signal: &[f64], kernel: &[f64]) -> Result<Vec<f64>, String> {
    if signal.is_empty() {
        return Ok(Vec::new());
    }
    if kernel.is_empty() {
        return Err("convolve_same: empty kernel".to_string());
    }
    let nfft = next_pow2_at_least(signal.len() + kernel.len() - 1);
    let first = rfft(signal, nfft);
    let second = rfft(kernel, nfft);
    let product: Vec<C64> = first
        .iter()
        .zip(second.iter())
        .map(|(left, right)| {
            C64::new(
                left.re * right.re - left.im * right.im,
                left.re * right.im + left.im * right.re,
            )
        })
        .collect();
    let full = irfft(&product, nfft);
    let start = (kernel.len() - 1) / 2;
    Ok(full[start..start + signal.len()].to_vec())
}

/// 50–200 Hz（或任意区间）线性相位带限。
pub fn bandpass_linear(
    signal: &[f64],
    low_hz: f64,
    high_hz: f64,
    taps: usize,
    sample_rate_hz: f64,
) -> Result<Vec<f64>, String> {
    let kernel = bandpass_kernel(low_hz, high_hz, taps, sample_rate_hz)?;
    convolve_same(signal, &kernel)
}

// ---------------------------------------------------------------------------
// 频谱 / 带电平 / 平坦度 B
// ---------------------------------------------------------------------------

/// 一到多个 1/3 倍频程带的平均功率电平（dB，未归一）。
///
/// 口径：`|rfft(ir, nfft)|` 取模，平方，然后在 [fc·2^(-1/6), fc·2^(+1/6)] **闭区间**内取
/// 算术平均，再 10log10。与 Python `ev()` 的 `(Hm[mask]**2).mean()` 逐项一致，
/// 含「闭区间」这一点（开区间会少算两端的 bin）。
pub fn third_octave_power_levels(
    ir: &[f64],
    nfft: usize,
    sample_rate_hz: f64,
    centers_hz: &[f64],
) -> Result<Vec<f64>, String> {
    if ir.is_empty() {
        return Err("third_octave_power_levels: empty IR".to_string());
    }
    if !nfft.is_power_of_two() || nfft < ir.len() {
        return Err(format!(
            "third_octave_power_levels: nfft {nfft} must be a power of two >= IR length {}",
            ir.len()
        ));
    }
    if !(sample_rate_hz.is_finite() && sample_rate_hz > 0.0) {
        return Err("third_octave_power_levels: sample rate must be > 0".to_string());
    }
    let spec = rfft(ir, nfft);
    let power: Vec<f64> = spec.iter().map(|value| value.norm_sqr()).collect();
    let df = sample_rate_hz / nfft as f64;
    let mut levels = Vec::with_capacity(centers_hz.len());
    for center in centers_hz {
        if !(center.is_finite() && *center > 0.0) {
            return Err(format!(
                "third_octave_power_levels: bad band center {center}"
            ));
        }
        let low = center / 2.0f64.powf(1.0 / 6.0);
        let high = center * 2.0f64.powf(1.0 / 6.0);
        // 闭区间：ceil/floor 后两端都可能落进来（与 numpy 的 >= / <= 一致）。
        let first = (low / df).ceil().max(0.0) as usize;
        let last = ((high / df).floor() as usize).min(power.len().saturating_sub(1));
        if first > last {
            return Err(format!(
                "third_octave_power_levels: band {center} Hz has no bins on a {nfft}-point grid"
            ));
        }
        let sum: f64 = power[first..=last].iter().sum();
        let mean = sum / (last - first + 1) as f64;
        levels.push(10.0 * (mean + TINY).log10());
    }
    Ok(levels)
}

/// 平坦度 B：7 个带电平的 p95 − p5（dB，越小越平）。
///
/// 7 个点时 p95/p5 是线性插值出来的，不等于 max−min；沿用 numpy 的插值口径
/// （复用了 rt60 里同一份 `percentile_linear`）。
pub fn flatness_b(levels_db: &[f64]) -> f64 {
    if levels_db.is_empty() {
        return f64::NAN;
    }
    percentile_linear(levels_db, 95.0) - percentile_linear(levels_db, 5.0)
}

// ---------------------------------------------------------------------------
// 系统 IR 与指标
// ---------------------------------------------------------------------------

/// 反解系统 IR 的配置。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SystemIrConfig {
    /// 采样率（Hz）。
    pub sample_rate_hz: f64,
    /// 反卷积变换长度（2 的幂，且 >= 录音长度）。
    pub nfft: usize,
    /// 保留时长（s）。
    pub keep_seconds: f64,
    /// 频谱除法正则化（相对 max|X|^2）。
    pub reg: f64,
}

impl Default for SystemIrConfig {
    fn default() -> Self {
        SystemIrConfig {
            sample_rate_hz: SAMPLE_RATE_HZ,
            nfft: DEFAULT_DECONV_NFFT,
            keep_seconds: DEFAULT_KEEP_SECONDS,
            reg: DEFAULT_DECONV_REG,
        }
    }
}

impl SystemIrConfig {
    /// 校验。
    pub fn validate(&self, recording_len: usize, sweep_len: usize) -> Result<(), String> {
        if !(self.sample_rate_hz.is_finite() && self.sample_rate_hz > 0.0) {
            return Err("system_ir: sample rate must be > 0".to_string());
        }
        if !self.nfft.is_power_of_two() {
            return Err(format!(
                "system_ir: nfft {} must be a power of two",
                self.nfft
            ));
        }
        if recording_len > self.nfft || sweep_len > self.nfft {
            // 给出所需的最小 2 的幂，而不是只说「太小」。
            // NOTE(legacy-defect): Python 的 an_d12.py 固定 N=1<<21 且不校验，
            // 超过 43.7 s 的录音会被 np.fft.rfft 静默截断；Rust 侧改成立即报错。
            return Err(format!(
                "system_ir: nfft {} is smaller than recording {} / sweep {} samples (raise --deconv-nfft to at least {})",
                self.nfft,
                recording_len,
                sweep_len,
                crate::microfft::next_pow2_at_least(recording_len.max(sweep_len))
            ));
        }
        if !(self.keep_seconds.is_finite() && self.keep_seconds > 0.0) {
            return Err("system_ir: keep_seconds must be > 0".to_string());
        }
        if !(self.reg.is_finite() && self.reg >= 0.0) {
            return Err("system_ir: reg must be finite and >= 0".to_string());
        }
        Ok(())
    }
}

/// 反解出来的系统 IR（已按「峰值前 20 ms」对齐截取）。
#[derive(Clone, Debug, PartialEq)]
pub struct SystemIr {
    /// IR 样本（定长 `keep_seconds * fs`）。
    pub samples: Vec<f64>,
    /// 峰值下标（在 `samples` 内）。
    pub peak_index: usize,
    /// 峰值时刻（ms，相对截取窗起点）。
    pub peak_ms: f64,
    /// 反卷积后整段 IR 里的峰值下标（未截取前；用于判断 lead 是否合理）。
    pub absolute_peak_index: usize,
}

/// 用已知扫频对录音做反卷积，并按峰值对齐截出一段系统 IR。
///
/// 与 Python `an_d12.py:system_ir` 同口径：反卷积 → 全段找峰 → 峰值前 20 ms 起截 4 s
/// → 不足补零。
pub fn system_ir(
    recording: &[f64],
    sweep: &[f64],
    config: &SystemIrConfig,
) -> Result<SystemIr, String> {
    config.validate(recording.len(), sweep.len())?;
    if recording.is_empty() {
        return Err("system_ir: empty recording".to_string());
    }
    if sweep.is_empty() {
        return Err("system_ir: empty sweep".to_string());
    }
    // tail = nfft - sweep：让 deconvolve 返回整段 IR（找峰需要看整个窗口）。
    let tail_frames = config.nfft.saturating_sub(sweep.len());
    let full = deconvolve_with_nfft(recording, sweep, config.nfft, tail_frames, config.reg);
    let absolute_peak = argmax_abs(&full).ok_or_else(|| "system_ir: all-zero IR".to_string())?;
    let pre_frames = (PRE_PEAK_SECONDS * config.sample_rate_hz).max(0.0) as usize;
    let keep_frames = (config.keep_seconds * config.sample_rate_hz).round() as usize;
    if keep_frames == 0 {
        return Err("system_ir: keep_seconds rounds to 0 frames".to_string());
    }
    let start = absolute_peak.saturating_sub(pre_frames);
    let mut samples = vec![0.0f64; keep_frames];
    let available = (full.len() - start).min(keep_frames);
    samples[..available].copy_from_slice(&full[start..start + available]);
    let peak_index = absolute_peak - start;
    Ok(SystemIr {
        peak_ms: peak_index as f64 / config.sample_rate_hz * 1000.0,
        samples,
        peak_index,
        absolute_peak_index: absolute_peak,
    })
}

/// 绝对值最大的下标（并列取第一个，与 np.argmax 一致）。
pub(crate) fn argmax_abs(values: &[f64]) -> Option<usize> {
    let mut best: Option<(usize, f64)> = None;
    for (index, value) in values.iter().enumerate() {
        let magnitude = value.abs();
        if !magnitude.is_finite() {
            continue;
        }
        match best {
            Some((_, current)) if magnitude <= current => {}
            _ => best = Some((index, magnitude)),
        }
    }
    best.map(|(index, _)| index)
}

/// IR 指标分析配置。
#[derive(Clone, Debug, PartialEq)]
pub struct IrMetricsConfig {
    /// 采样率（Hz）。
    pub sample_rate_hz: f64,
    /// 频谱网格长度（B 用）。
    pub spec_nfft: usize,
    /// 带限抽头数。
    pub taps: usize,
    /// B 的 7 个中心频率（默认见 `MEASURE_BANDS_HZ`）。
    pub bands_hz: Vec<f64>,
    /// Schroeder 积分下限（dB）。
    pub noise_floor_db: f64,
}

impl Default for IrMetricsConfig {
    fn default() -> Self {
        IrMetricsConfig {
            sample_rate_hz: SAMPLE_RATE_HZ,
            spec_nfft: DEFAULT_SPEC_NFFT,
            taps: DEFAULT_BANDPASS_TAPS,
            bands_hz: MEASURE_BANDS_HZ.to_vec(),
            noise_floor_db: DECAY_NOISE_FLOOR_DB,
        }
    }
}

/// 一条系统 IR 的全部指标。
#[derive(Clone, Debug, PartialEq)]
pub struct IrMetrics {
    /// 7 个带的电平（dB，未归一）。
    pub band_levels_db: Vec<f64>,
    /// 平坦度 B（p95 − p5，dB）。
    pub flatness_b_db: f64,
    /// 带限后峰值下标。
    pub peak_index: usize,
    /// 带限后峰值时刻（ms，相对传入 IR 起点）。
    pub peak_ms: f64,
    /// 峰值后 50 ms 起的能量占比（%）。
    pub late50_pct: f64,
    /// 峰值后 200–300 ms 内最大绝对值 ÷ 峰值（dB）。
    pub tail_200_300_db: f64,
    /// EDT（ms）。
    pub edt_ms: f64,
    /// T20（ms）。
    pub t20_ms: f64,
    /// T30（ms）。
    pub t30_ms: f64,
}

/// Schroeder 反向积分曲线：返回 (时间秒, 相对峰值 dB)。
///
/// **注意**：本函数内部会对传入信号做一次 50–200 Hz 带限。Python
/// `metrics.schroeder_decay` 收到的已经是带限过的 IR，却又带限了一次；口径必须照抄，
/// 否则 EDT/T20/T30 与历史数字不可比（METRICS.md §12：这些时间对带限方式极度敏感）。
/// 因此调用方要传**带限过一次**的信号（见 `@analyze_ir_metrics` 里的 banded）。
pub fn schroeder_decay_levels(
    ir: &[f64],
    config: &IrMetricsConfig,
    low_hz: f64,
    high_hz: f64,
) -> Result<(Vec<f64>, Vec<f64>), String> {
    let banded = bandpass_linear(ir, low_hz, high_hz, config.taps, config.sample_rate_hz)?;
    let peak = argmax_abs(&banded).ok_or_else(|| "schroeder: all-zero IR".to_string())?;
    let tail = &banded[peak..];
    let mut energy = Vec::with_capacity(tail.len());
    for value in tail {
        energy.push(value * value);
    }
    // 反向累积：edc[n] = sum(energy[n..])。
    let mut cumulative = vec![0.0f64; energy.len()];
    let mut running = 0.0f64;
    for index in (0..energy.len()).rev() {
        running += energy[index];
        cumulative[index] = running;
    }
    let total = cumulative.first().copied().unwrap_or(0.0);
    if !(total > 0.0) {
        return Ok((vec![0.0], vec![0.0]));
    }
    let mut times = Vec::with_capacity(cumulative.len());
    let mut levels = Vec::with_capacity(cumulative.len());
    for (index, value) in cumulative.iter().enumerate() {
        times.push(index as f64 / config.sample_rate_hz);
        levels.push(10.0 * (value / total + TINY).log10());
    }
    Ok((times, levels))
}

/// 在 [start_db, end_db] 区间做最小二乘直线拟合，把斜率外推到 60 dB，返回秒。
fn decay_from_slope(
    times: &[f64],
    levels: &[f64],
    start_db: f64,
    end_db: f64,
    minimum_points: usize,
) -> f64 {
    let mut xs = Vec::new();
    let mut ys = Vec::new();
    for (time, level) in times.iter().zip(levels.iter()) {
        if *level <= start_db && *level >= end_db {
            xs.push(*time);
            ys.push(*level);
        }
    }
    if xs.len() < minimum_points {
        return f64::NAN;
    }
    match linear_fit(&xs, &ys) {
        Some((slope, _, _)) if slope.is_finite() && slope < 0.0 => -60.0 / slope,
        _ => f64::NAN,
    }
}

/// 由 Schroeder 曲线算 EDT / T20 / T30（秒；无效项为 NaN）。
///
/// 口径（与 `khaen_lab.metrics.decay_times` 一致）：
/// 1. 曲线只保留到最后一个 >= noise_floor_db 的点（更低的噪声尾巴会把斜率拉平）；
/// 2. EDT 拟合 0..-10 dB，T20 拟合 -5..-25 dB，T30 拟合 -5..-35 dB；
/// 3. 每个区间至少 10 个点，否则 NaN（不编数值）；
/// 4. 斜率 >= 0（不衰减）也判 NaN。
pub fn decay_times_seconds(times: &[f64], levels: &[f64], noise_floor_db: f64) -> (f64, f64, f64) {
    if times.len() != levels.len() || times.len() < 10 {
        return (f64::NAN, f64::NAN, f64::NAN);
    }
    let mut end = 0usize;
    for (index, level) in levels.iter().enumerate() {
        if *level >= noise_floor_db {
            end = index + 1;
        }
    }
    if end < 10 {
        return (f64::NAN, f64::NAN, f64::NAN);
    }
    let times = &times[..end];
    let levels = &levels[..end];
    (
        decay_from_slope(times, levels, 0.0, -10.0, 10),
        decay_from_slope(times, levels, -5.0, -25.0, 10),
        decay_from_slope(times, levels, -5.0, -35.0, 10),
    )
}

/// 算一条系统 IR 的全部指标（B / late50 / 200–300 ms / EDT / T20 / T30）。
pub fn analyze_ir_metrics(ir: &[f64], config: &IrMetricsConfig) -> Result<IrMetrics, String> {
    if ir.is_empty() {
        return Err("analyze_ir_metrics: empty IR".to_string());
    }
    if config.bands_hz.is_empty() {
        return Err("analyze_ir_metrics: no bands".to_string());
    }
    let band_levels = third_octave_power_levels(
        ir,
        config.spec_nfft,
        config.sample_rate_hz,
        &config.bands_hz,
    )?;
    let flatness = flatness_b(&band_levels);

    let banded = bandpass_linear(ir, 50.0, 200.0, config.taps, config.sample_rate_hz)?;
    let peak_index =
        argmax_abs(&banded).ok_or_else(|| "analyze_ir_metrics: all-zero IR".to_string())?;
    let peak_abs = banded[peak_index].abs();
    if !(peak_abs > 0.0) {
        return Err("analyze_ir_metrics: zero peak".to_string());
    }

    // late50：峰值之后（含峰值）的能量，去掉前 50 ms 后还剩多少百分比。
    let after = &banded[peak_index..];
    let total_energy: f64 = after.iter().map(|value| value * value).sum();
    let skip = (LATE_AFTER_SECONDS * config.sample_rate_hz).round() as usize;
    let late_energy: f64 = after
        .iter()
        .skip(skip.min(after.len()))
        .map(|value| value * value)
        .sum();
    let late50_pct = 100.0 * late_energy / total_energy.max(TINY);

    // 200–300 ms 窗内最大绝对值 ÷ 峰值（dB）。
    let start = (peak_index + (TAIL_WINDOW_START_S * config.sample_rate_hz).round() as usize)
        .min(banded.len() - 1);
    let end = (peak_index + (TAIL_WINDOW_END_S * config.sample_rate_hz).round() as usize)
        .min(banded.len());
    let tail_db = if end > start {
        let max_abs = banded[start..end]
            .iter()
            .fold(0.0f64, |acc, value| acc.max(value.abs()));
        20.0 * (max_abs / peak_abs + TINY).log10()
    } else {
        f64::NAN
    };

    // 口径（2026-12-09 与 Python 对拍时抓到的 bug）：EDC 的输入是**已经带限过一次**的
    // banded，schroeder_decay_levels 内部还会再带限一次。Python 的
    // decay_times(hb) -> schroeder_decay(hb) -> bandpass_linear(hb) 就是两次。
    // 少做一次时 B / late50 / 200-300ms 完全对得上，只有 EDT/T30 偏（flat 档
    // EDT 351 vs 415、s4k 档 T30 2046 vs 1884），很容易被当成「拟合不稳定」放过去。
    let (times, levels) = schroeder_decay_levels(&banded, config, 50.0, 200.0)?;
    let (edt, t20, t30) = decay_times_seconds(&times, &levels, config.noise_floor_db);

    Ok(IrMetrics {
        band_levels_db: band_levels,
        flatness_b_db: flatness,
        peak_index,
        peak_ms: peak_index as f64 / config.sample_rate_hz * 1000.0,
        late50_pct,
        tail_200_300_db: tail_db,
        edt_ms: edt * 1000.0,
        t20_ms: t20 * 1000.0,
        t30_ms: t30 * 1000.0,
    })
}

// ---------------------------------------------------------------------------
// 声压级换算
// ---------------------------------------------------------------------------

/// dBFS → dB SPL（UMIK 标定口径）：`dBFS + 112.2 + SensFactor`。
pub fn spl_from_dbfs(dbfs: f64, sens_factor_db: f64) -> f64 {
    dbfs + SPL_OFFSET_DB + sens_factor_db
}

/// 一段录音的声压级摘要（对应 `_spl.py` 的四个数）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SplSummary {
    /// 峰值（dBFS）。
    pub peak_dbfs: f64,
    /// 峰值（dB SPL）。
    pub peak_spl_db: f64,
    /// 全段 RMS（dBFS）。
    pub rms_dbfs: f64,
    /// 全段 RMS（dB SPL）。
    pub rms_spl_db: f64,
    /// 「有声部分」RMS（dBFS）：只统计 |x| > 峰值 1% 的样本。
    pub active_rms_dbfs: f64,
    /// 「有声部分」RMS（dB SPL）。
    pub active_rms_spl_db: f64,
    /// 用到的 SensFactor（dB）。
    pub sens_factor_db: f64,
}

/// 算声压级摘要。
///
/// 为什么分「全段 RMS」和「有声部分 RMS」两个：整段录音里绝大部分是静音 lead，
/// 全段 RMS 会被拉低十几 dB，拿去和 SPL 目标比毫无意义；`_spl.py` 用的是
/// 「|x| > 峰值 1%」的样本，这里照抄，两个都给出来避免再出现口径误用。
pub fn spl_summary(samples: &[f64], sens_factor_db: f64) -> SplSummary {
    let peak = samples
        .iter()
        .fold(0.0f64, |acc, value| acc.max(value.abs()));
    let peak_dbfs = if peak > 0.0 {
        20.0 * peak.log10()
    } else {
        f64::NEG_INFINITY
    };
    let mean_square = if samples.is_empty() {
        0.0
    } else {
        samples.iter().map(|value| value * value).sum::<f64>() / samples.len() as f64
    };
    let rms_dbfs = if mean_square > 0.0 {
        10.0 * mean_square.log10()
    } else {
        f64::NEG_INFINITY
    };
    let threshold = 0.01 * peak;
    let mut active_count = 0usize;
    let mut active_sum = 0.0f64;
    for value in samples {
        if value.abs() > threshold {
            active_count += 1;
            active_sum += value * value;
        }
    }
    let active_dbfs = if active_count > 0 && active_sum > 0.0 {
        10.0 * (active_sum / active_count as f64).log10()
    } else {
        f64::NEG_INFINITY
    };
    SplSummary {
        peak_dbfs,
        peak_spl_db: spl_from_dbfs(peak_dbfs, sens_factor_db),
        rms_dbfs,
        rms_spl_db: spl_from_dbfs(rms_dbfs, sens_factor_db),
        active_rms_dbfs: active_dbfs,
        active_rms_spl_db: spl_from_dbfs(active_dbfs, sens_factor_db),
        sens_factor_db,
    }
}

// ---------------------------------------------------------------------------
// 分带 SPL（电平校准的测量原语）
// ---------------------------------------------------------------------------

/// 分带 SPL 测量配置。
#[derive(Clone, Debug, PartialEq)]
pub struct BandSplConfig {
    /// 采样率（Hz）。
    pub sample_rate_hz: f64,
    /// 带中心频率（1/3 倍频程）。
    pub centers_hz: Vec<f64>,
    /// 带限抽头数。
    pub taps: usize,
    /// 平稳窗长度（s）：滤波器群延迟约等于抽头/2，两端要先丢掉。
    pub window_seconds: f64,
    /// 平稳窗起点（s）。None = 放在整段中间。
    ///
    /// 为什么需要它：本函数默认取「录音中段」，对稳态激励（白噪/唤醒噪声）正确；
    /// 但校准扫描录音里低频与高频出现在不同时刻，必须由调用方指定窗口位置，
    /// 否则测出来的是「某一瞬间」而不是「该频段的激励电平」。
    pub window_start_seconds: Option<f64>,
    /// SensFactor（dB）。
    pub sens_factor_db: f64,
}

impl Default for BandSplConfig {
    fn default() -> Self {
        BandSplConfig {
            sample_rate_hz: SAMPLE_RATE_HZ,
            centers_hz: MEASURE_BANDS_HZ.to_vec(),
            taps: DEFAULT_BANDPASS_TAPS,
            window_seconds: 0.2,
            window_start_seconds: None,
            sens_factor_db: UMIK_SENS_FACTOR_DB,
        }
    }
}

/// 分带 SPL 表（每声道、每 1/3 倍频程一个 dB SPL 值）。
#[derive(Clone, Debug, PartialEq)]
pub struct BandSpl {
    /// 带中心（Hz）。
    pub centers_hz: Vec<f64>,
    /// 每带电平（dB SPL）。
    pub levels_db_spl: Vec<f64>,
    /// 每带 RMS（dBFS，未经 SPL 换算）。
    pub levels_dbfs: Vec<f64>,
    /// 平稳窗长度（帧）。
    pub window_frames: usize,
    /// 平稳窗起点（帧）。
    pub window_start: usize,
    /// 平稳窗终点（帧）。
    pub window_end: usize,
}

/// 从一段录音算分带 SPL 表。
///
/// 为什么必须「带限 + 取中间平稳段」而不是直接做 FFT：8193 抽头 FIR 在 48 kHz 下群延迟
/// 约 85 ms，整段求 RMS 时两端本来就被拖尾污染；而频域硬切又会让带外能量绕回，
/// 让「本来没有低频的声道」看起来有低频（这就是宽带给不出可信分带指标的原因）。
///
/// 用户 2026-12-09 实测：七只喇叭宽带差 13 dB，但 50–200 Hz 分带差到 19–26 dB。
/// 所以校准判据必须是**分带**的，本函数就是那个测量原语。
pub fn band_spl(samples: &[f64], config: &BandSplConfig) -> Result<BandSpl, String> {
    if samples.is_empty() {
        return Err("band_spl: empty samples".to_string());
    }
    if config.centers_hz.is_empty() {
        return Err("band_spl: no band centers".to_string());
    }
    if !(config.window_seconds.is_finite() && config.window_seconds > 0.0) {
        return Err("band_spl: window_seconds must be > 0".to_string());
    }
    let window_frames = ((config.window_seconds * config.sample_rate_hz).round() as usize).max(1);
    let settle = config.taps / 2;
    // 窗放在信号中段：两端各留 settle 帧给滤波器拖尾。
    let usable = samples.len().saturating_sub(2 * settle);
    if usable < window_frames {
        return Err(format!(
            "band_spl: capture {} samples is too short for a {:.0} ms window with {}-tap filters (needs {} samples)",
            samples.len(),
            config.window_seconds * 1000.0,
            config.taps,
            window_frames + 2 * settle
        ));
    }
    let window_start = match config.window_start_seconds {
        Some(seconds) => {
            if !(seconds.is_finite() && seconds >= 0.0) {
                return Err("band_spl: window_start_seconds must be finite and >= 0".to_string());
            }
            let start = (seconds * config.sample_rate_hz).round() as usize;
            if start + window_frames > samples.len() {
                return Err(format!(
                    "band_spl: window {}..{} frames is outside the {}-sample capture",
                    start,
                    start + window_frames,
                    samples.len()
                ));
            }
            start
        }
        None => settle + (usable - window_frames) / 2,
    };
    let window_end = window_start + window_frames;
    let mut levels_db_spl = Vec::with_capacity(config.centers_hz.len());
    let mut levels_dbfs = Vec::with_capacity(config.centers_hz.len());
    for center in &config.centers_hz {
        let low = center / 2.0f64.powf(1.0 / 6.0);
        let high = center * 2.0f64.powf(1.0 / 6.0);
        let banded = bandpass_linear(samples, low, high, config.taps, config.sample_rate_hz)?;
        let window = &banded[window_start..window_end];
        let power = window.iter().map(|value| value * value).sum::<f64>() / window.len() as f64;
        // dBFS 口径：均方 p → 10log10(2p)，即满幅正弦（峰值 1.0）读 0 dBFS。
        // 与 cal_step::analysis::dbfs_from_mean_square 一致（crate 内同一口径）。
        let dbfs = if power > 0.0 {
            10.0 * (2.0 * power).log10()
        } else {
            f64::NEG_INFINITY
        };
        levels_dbfs.push(dbfs);
        levels_db_spl.push(spl_from_dbfs(dbfs, config.sens_factor_db));
    }
    Ok(BandSpl {
        centers_hz: config.centers_hz.clone(),
        levels_db_spl,
        levels_dbfs,
        window_frames,
        window_start,
        window_end,
    })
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
    fn s24_3le_decode_handles_sign_and_channels() {
        // 两帧两通道：+1 LSB / 满量程负 / 0 / -1 LSB。
        let mut bytes = Vec::new();
        for value in [1i32, -8_388_608, 0, -1] {
            let raw = value.to_le_bytes();
            bytes.extend_from_slice(&raw[0..3]);
        }
        let left = decode_s24_3le(&bytes, 2, ChannelSelection::Single(0)).expect("decode");
        assert_eq!(left.frames, 2);
        assert_eq!(left.trailing_bytes, 0);
        assert!((left.samples[0] - 1.0 / 8_388_608.0).abs() < 1e-12);
        assert!((left.samples[1] - 0.0).abs() < 1e-12);
        let right = decode_s24_3le(&bytes, 2, ChannelSelection::Single(1)).expect("decode");
        assert!((right.samples[0] + 1.0).abs() < 1e-12);
        assert!((right.samples[1] + 1.0 / 8_388_608.0).abs() < 1e-12);
        let mean = decode_s24_3le(&bytes, 2, ChannelSelection::Mean).expect("decode");
        assert!((mean.samples[0] - (1.0 - 8_388_608.0) / 2.0 / 8_388_608.0).abs() < 1e-12);
    }

    #[test]
    fn s24_3le_decode_reports_truncated_and_bad_input() {
        let bytes = vec![0u8; 7]; // 2 帧 2 通道 = 12 字节，这里只有 7
        let decoded = decode_s24_3le(&bytes, 2, ChannelSelection::Single(0)).expect("decode");
        assert_eq!(decoded.frames, 1);
        assert_eq!(decoded.trailing_bytes, 1);
        assert!(decode_s24_3le(&[], 2, ChannelSelection::Single(0)).is_err());
        assert!(decode_s24_3le(&bytes, 2, ChannelSelection::Single(2)).is_err());
        assert!(decode_s24_3le(&bytes, 0, ChannelSelection::Mean).is_err());
    }

    #[test]
    fn npy_roundtrip_for_float64_and_float32() {
        let values = [0.5f64, -0.25, 1.0e-3];
        let mut header = String::from("{'descr': '<f8', 'fortran_order': False, 'shape': (3,), }");
        while (10 + header.len() + 1) % 64 != 0 {
            header.push(' ');
        }
        header.push('\n');
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&[0x93, b'N', b'U', b'M', b'P', b'Y', 1, 0]);
        bytes.extend_from_slice(&(header.len() as u16).to_le_bytes());
        bytes.extend_from_slice(header.as_bytes());
        for value in values {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        let array = parse_npy(&bytes).expect("parse f8");
        assert_eq!(array.shape, vec![3]);
        assert_eq!(array.data, values.to_vec());
        assert_eq!(array.as_1d().expect("1d").len(), 3);

        let mut header = String::from("{'descr': '<f4', 'fortran_order': False, 'shape': (2,), }");
        while (10 + header.len() + 1) % 64 != 0 {
            header.push(' ');
        }
        header.push('\n');
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&[0x93, b'N', b'U', b'M', b'P', b'Y', 1, 0]);
        bytes.extend_from_slice(&(header.len() as u16).to_le_bytes());
        bytes.extend_from_slice(header.as_bytes());
        bytes.extend_from_slice(&0.5f32.to_le_bytes());
        bytes.extend_from_slice(&(-1.5f32).to_le_bytes());
        let array = parse_npy(&bytes).expect("parse f4");
        assert_eq!(array.data, vec![0.5, -1.5]);
    }

    #[test]
    fn npy_rejects_non_npy_and_unsupported_dtypes() {
        assert!(parse_npy(b"not an npy file").is_err());
        let mut header = String::from("{'descr': '>f8', 'fortran_order': False, 'shape': (1,)}");
        while (10 + header.len() + 1) % 64 != 0 {
            header.push(' ');
        }
        header.push('\n');
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&[0x93, b'N', b'U', b'M', b'P', b'Y', 1, 0]);
        bytes.extend_from_slice(&(header.len() as u16).to_le_bytes());
        bytes.extend_from_slice(header.as_bytes());
        bytes.extend_from_slice(&[0u8; 8]);
        let error = parse_npy(&bytes).expect_err("big-endian must be rejected");
        assert!(error.contains("unsupported dtype"), "{error}");
    }

    #[test]
    fn interp_matches_numpy_endpoint_clamping() {
        let xp = [0.0, 1.0, 2.0];
        let fp = [10.0, 20.0, 40.0];
        let got = interp_linear(&[-1.0, 0.5, 1.5, 3.0], &xp, &fp).expect("interp");
        assert_eq!(got, vec![10.0, 15.0, 30.0, 40.0]);
    }

    #[test]
    fn bandpass_kernel_has_trimmed_dc_and_unity_midband() {
        let kernel = bandpass_kernel(50.0, 200.0, 8193, 48_000.0).expect("kernel");
        // DC 处应当接近 0，但**不是**精确 0：两条低通的 DC 增益各自是
        // 1 - 窗滚降误差，两者相减留下约 -5.7e-4（实测，见报告里的对拍）。
        // 写死 1e-6 这种阈值会把「正确的实现」判失败。
        let dc: f64 = kernel.iter().sum();
        assert!(dc.abs() < 2e-3, "DC gain {dc}");
        let response = |freq: f64| -> f64 {
            let mut sum = 0.0f64;
            let middle = (kernel.len() - 1) as f64 / 2.0;
            for (index, value) in kernel.iter().enumerate() {
                let angle = 2.0 * PI * freq * (index as f64 - middle) / 48_000.0;
                sum += value * angle.cos();
            }
            sum
        };
        let mid = response(100.0);
        assert!((mid - 1.0).abs() < 0.02, "100 Hz gain {mid}");
        let low_out = response(20.0);
        assert!(low_out.abs() < 0.05, "20 Hz gain {low_out}");
        let high_out = response(2000.0);
        assert!(high_out.abs() < 0.05, "2000 Hz gain {high_out}");
    }

    #[test]
    fn bandpass_rejects_even_taps_and_bad_bands() {
        assert!(lowpass_kernel(100.0, 8192, 48_000.0).is_err());
        assert!(bandpass_kernel(200.0, 50.0, 8193, 48_000.0).is_err());
        assert!(lowpass_kernel(30_000.0, 8193, 48_000.0).is_err());
    }

    #[test]
    fn convolve_same_centers_like_scipy() {
        let signal = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0];
        let kernel = [0.0, 1.0, 0.0];
        let same = convolve_same(&signal, &kernel).expect("convolve");
        // 单位脉冲在中间：same 段应等于原信号（FFT 卷积有 1e-16 量级的舍入，
        // 不能按位比）。
        for (index, (got, want)) in same.iter().zip(signal.iter()).enumerate() {
            assert!(
                (got - want).abs() < 1e-12,
                "sample {index}: {got} vs {want}"
            );
        }
    }

    #[test]
    fn third_octave_levels_track_a_tone() {
        let rate = 48_000.0;
        let ir = sine(100.0, 0.5, 0.5, rate);
        let levels =
            third_octave_power_levels(&ir, 1 << 15, rate, &MEASURE_BANDS_HZ).expect("levels");
        let index = MEASURE_BANDS_HZ
            .iter()
            .position(|center| (*center - 100.0).abs() < 1e-9)
            .expect("100 Hz band");
        // 只比相对关系：本函数与 Python ev() 一样**不做** FFT 归一化，
        // 绝对值取决于 nfft 与录音长度；B 用的也是带间差值，所以口径一致即可。
        assert!(levels[index - 1] < levels[index] - 20.0, "{levels:?}");
        assert!(levels[index + 1] < levels[index] - 20.0, "{levels:?}");
        // 带电平对输入幅度是线性的：幅度减半 → 低 6.02 dB。
        let half = sine(100.0, 0.25, 0.5, rate);
        let half_levels =
            third_octave_power_levels(&half, 1 << 15, rate, &MEASURE_BANDS_HZ).expect("levels");
        assert!(
            (levels[index] - half_levels[index] - 6.0206).abs() < 0.01,
            "{} vs {}",
            levels[index],
            half_levels[index]
        );
    }

    #[test]
    fn flatness_is_p95_minus_p5() {
        // 7 个点时 p95 = 插值到第 5.7 个，p5 = 第 0.3 个。
        let levels = [0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0];
        let got = flatness_b(&levels);
        assert!((got - (5.7 - 0.3)).abs() < 1e-12, "B = {got}");
        assert!(flatness_b(&[]).is_nan());
    }

    #[test]
    fn spl_conversion_matches_the_documented_offset() {
        // -12 dBFS → -12 + 112.2 - 0.011 = 100.189 dB SPL
        assert!((spl_from_dbfs(-12.0, UMIK_SENS_FACTOR_DB) - 100.189).abs() < 1e-9);
    }

    #[test]
    fn spl_summary_separates_whole_and_active_rms() {
        let mut samples = vec![0.0f64; 48_000];
        for (index, value) in samples.iter_mut().enumerate().take(4_800) {
            *value = 0.5 * (2.0 * PI * 100.0 * index as f64 / 48_000.0).sin();
        }
        let summary = spl_summary(&samples, 0.0);
        assert!((summary.peak_dbfs + 6.0206).abs() < 1e-3, "{summary:?}");
        // 整段 RMS 被静音拉低约 10 dB（有声占 10%）。
        assert!(
            summary.rms_dbfs < summary.active_rms_dbfs - 9.0,
            "{summary:?}"
        );
        assert!(
            (summary.active_rms_spl_db - summary.active_rms_dbfs - 112.2).abs() < 1e-9,
            "{summary:?}"
        );
    }

    #[test]
    fn system_ir_finds_the_direct_sound_and_trims_before_peak() {
        let rate = 48_000.0;
        // 录音 = 已知扫频卷一条 1 样本脉冲（直达声在第 0 点）。
        let sweep = sine(500.0, 0.5, 0.05, rate);
        let mut room = vec![0.0f64; 2_048];
        room[0] = 1.0;
        let nfft = 4_096usize;
        let a = rfft(&sweep, nfft);
        let b = rfft(&room, nfft);
        let product: Vec<C64> = a
            .iter()
            .zip(b.iter())
            .map(|(left, right)| {
                C64::new(
                    left.re * right.re - left.im * right.im,
                    left.re * right.im + left.im * right.re,
                )
            })
            .collect();
        let convolved = irfft(&product, nfft);
        let config = SystemIrConfig {
            sample_rate_hz: rate,
            nfft: 8_192,
            keep_seconds: 0.02,
            reg: 1e-6,
        };
        let ir = system_ir(&convolved, &sweep, &config).expect("system ir");
        assert_eq!(ir.samples.len(), 960);
        // 脉冲在 0 点，峰值前 20 ms 无处可留（会补零），峰值下标应为 0。
        assert_eq!(ir.absolute_peak_index, 0);
        assert_eq!(ir.peak_index, 0);
    }

    #[test]
    fn metrics_use_the_documented_double_band_limit_chain() {
        // 防回归：EDT/T20/T30 的输入必须走「带限 -> 再带限 -> Schroeder」。
        // 2026-12-09 第一版只带限一次，B / late50 / 200-300ms 全部对得上，
        // 只有 EDT 差 15%（351 vs 415 ms）、T30 差 8%，很容易漏过去。
        let rate = 48_000.0;
        let frames = (0.6 * rate) as usize;
        let mut ir = Vec::with_capacity(frames);
        for index in 0..frames {
            let time = index as f64 / rate;
            ir.push((-12.0 * time).exp() * (2.0 * PI * 90.0 * time).sin() * (1.0 - time / 0.6));
        }
        let config = IrMetricsConfig::default();
        let metrics = analyze_ir_metrics(&ir, &config).expect("metrics");
        // 手工按文档链路再算一遍。
        let once = bandpass_linear(&ir, 50.0, 200.0, config.taps, rate).expect("band 1");
        let (times, levels) =
            schroeder_decay_levels(&once, &config, 50.0, 200.0).expect("schroeder");
        let (edt, t20, t30) = decay_times_seconds(&times, &levels, config.noise_floor_db);
        assert!(
            (metrics.edt_ms - edt * 1000.0).abs() < 1e-9,
            "{} vs {edt}",
            metrics.edt_ms
        );
        assert!((metrics.t20_ms - t20 * 1000.0).abs() < 1e-9);
        assert!((metrics.t30_ms - t30 * 1000.0).abs() < 1e-9);
        // 只带限一次会给出明显不同的数（证明这条断言真的在守口径）。
        let (times_once, levels_once) =
            schroeder_decay_levels(&ir, &config, 50.0, 200.0).expect("schroeder once");
        let (edt_once, _, _) =
            decay_times_seconds(&times_once, &levels_once, config.noise_floor_db);
        assert!(
            (edt_once * 1000.0 - metrics.edt_ms).abs() > 1.0,
            "single band limit gave the same EDT ({edt_once}); the regression test is toothless"
        );
    }

    #[test]
    fn decay_times_recover_a_known_slope() {
        // 直接给一条已知斜率的衰减曲线：斜率 -60/T60 dB/s → EDT=T20=T30=T60。
        // 这样测的是「区间掩码 + 最小二乘 + 外推」这三步本身，
        // 不被带限滤波器的瞬态混进来（那是另一件事，见 plant/对拍）。
        let rate = 48_000.0;
        let t60 = 0.8f64;
        let frames = (3.0 * rate) as usize;
        let mut times = Vec::with_capacity(frames);
        let mut levels = Vec::with_capacity(frames);
        for index in 0..frames {
            let time = index as f64 / rate;
            times.push(time);
            levels.push(-60.0 * time / t60);
        }
        let (edt, t20, t30) = decay_times_seconds(&times, &levels, -60.0);
        for (name, value) in [("edt", edt), ("t20", t20), ("t30", t30)] {
            assert!((value - t60).abs() < 1e-9, "{name} {value} should be {t60}");
        }
    }

    #[test]
    fn schroeder_levels_are_monotone_and_end_at_zero() {
        // Schroeder 曲线必须单调不增、且从 0 dB 起（EDC 归一化）。
        let rate = 48_000.0;
        let frames = (0.5 * rate) as usize;
        let mut ir = Vec::with_capacity(frames);
        for index in 0..frames {
            let time = index as f64 / rate;
            ir.push((-30.0 * time).exp() * (2.0 * PI * 100.0 * time).sin());
        }
        let (times, levels) = schroeder_decay_levels(&ir, &IrMetricsConfig::default(), 50.0, 200.0)
            .expect("schroeder");
        assert_eq!(times.len(), levels.len());
        assert!(levels[0].abs() < 1e-9, "first level {}", levels[0]);
        for pair in levels.windows(2) {
            assert!(pair[1] <= pair[0] + 1e-12, "not monotone: {pair:?}");
        }
    }

    #[test]
    fn decay_times_refuse_to_invent_numbers() {
        // 完全不衰减：斜率 >= 0，必须返回 NaN 而不是编一个数。
        let times: Vec<f64> = (0..48_000).map(|index| index as f64 / 48_000.0).collect();
        let levels = vec![0.0f64; times.len()];
        let (edt, t20, t30) = decay_times_seconds(&times, &levels, -60.0);
        assert!(edt.is_nan() && t20.is_nan() && t30.is_nan());
    }

    #[test]
    fn band_spl_tracks_a_known_level() {
        let rate = 48_000.0; // 采集 1 s，中间 200 ms 平稳窗
        let tone = sine(100.0, 0.25, 1.0, rate);
        let config = BandSplConfig {
            sample_rate_hz: rate,
            centers_hz: vec![100.0],
            // 必须用与口径一致的 8193 抽头：小抽头的过渡带（3.3*fs/taps ≈ 77 Hz）
            // 比 1/3 倍频程的通带（89-112 Hz）还宽，会把带内电平压低约 6 dB。
            taps: DEFAULT_BANDPASS_TAPS,
            window_seconds: 0.2,
            window_start_seconds: None,
            sens_factor_db: 0.0,
        };
        let table = band_spl(&tone, &config).expect("band spl");
        // dBFS 口径 = 「满幅正弦（峰值 1.0）读 0 dBFS」，即 10log10(2p)；
        // 因此 0.25 幅度正弦读 20log10(0.25) = -12.04 dBFS。
        let expected = 20.0 * 0.25f64.log10();
        assert!(
            (table.levels_dbfs[0] - expected).abs() < 0.6,
            "level {} vs expected {expected}",
            table.levels_dbfs[0]
        );
        assert!((table.levels_db_spl[0] - table.levels_dbfs[0] - 112.2).abs() < 1e-9);
    }

    #[test]
    fn band_spl_honours_an_explicit_window_start() {
        // 扫频录音里低频只出现在开头：窗口位置必须能指定，否则量到的是「某一瞬间」。
        let rate = 48_000.0;
        // 前 0.3 s 是 100 Hz，之后是 1 kHz。
        let mut signal = sine(100.0, 0.25, 0.3, rate);
        signal.extend(sine(1000.0, 0.25, 0.7, rate));
        let base = BandSplConfig {
            sample_rate_hz: rate,
            centers_hz: vec![100.0],
            taps: DEFAULT_BANDPASS_TAPS,
            window_seconds: 0.05,
            window_start_seconds: Some(0.2),
            sens_factor_db: 0.0,
        };
        let early = band_spl(&signal, &base).expect("early window");
        let late = band_spl(
            &signal,
            &BandSplConfig {
                window_start_seconds: Some(0.8),
                ..base.clone()
            },
        )
        .expect("late window");
        assert_eq!(early.window_start, (0.2 * rate).round() as usize);
        assert!(
            early.levels_dbfs[0] > -20.0,
            "early {}",
            early.levels_dbfs[0]
        );
        assert!(late.levels_dbfs[0] < -40.0, "late {}", late.levels_dbfs[0]);
        // 越界窗口必须报错，不能悄悄夹到边界。
        let bad = BandSplConfig {
            window_start_seconds: Some(10.0),
            ..base
        };
        assert!(band_spl(&signal, &bad).is_err());
    }

    #[test]
    fn band_spl_rejects_too_short_captures() {
        let config = BandSplConfig::default();
        let short = vec![0.0f64; 1_000];
        assert!(band_spl(&short, &config).is_err());
    }
}
