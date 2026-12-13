//! 逐频带、逐次事件的时域衰减（用户 2026-12-12 提出的口径）。
//!
//! 为什么不用"停播后的余振"：音乐的低频是间歇的，停播时模态从没被喂饱，
//! 两台设备都瞬间落到本底，分不出来。正确做法是**每次 kick 单独看**：
//! 对每个低频事件、在每个频带里，量它的包络从峰值掉 20 dB 用了多久。
//! 支援开着时，同一个 kick 的低频尾巴应该更短——这才是"按住余振"的直接证据。
//!
//! 全频内容还附带把互调（IMD）暴露出来：如果驱动器在大信号下非线性，
//! 某些带内的衰减会变长（能量被搬到别的频率再漏回来），逐带表能看出来。

use crate::dsp::{next_pow2, Cx, Fft};

/// 三分之一倍频程中心频率（覆盖低频段 + 中低频，够看 kick 的基频与泛音）。
pub const BAND_CENTERS: [f64; 12] = [
    31.5, 40.0, 50.0, 63.0, 80.0, 100.0, 125.0, 160.0, 200.0, 250.0, 315.0, 400.0,
];

pub struct BandRow {
    pub center_hz: f64,
    pub events: usize,
    /// 峰值掉 20 dB 的中位时间（毫秒）；没测到就 NaN
    pub t20_ms: f64,
    /// 带内中位电平（dB SPL）
    pub level_spl: f64,
    /// 事件的中位峰值（dB SPL）
    pub peak_spl: f64,
}

/// STFT 参数：窗 42.7 ms（2048@48k）、跳 5.3 ms（256）。
const WIN: usize = 2048;
const HOP: usize = 256;

pub fn analyse(x: &[f64], fs: f64, drop_db: f64) -> Vec<BandRow> {
    let n = next_pow2(WIN);
    let fft = Fft::new(n);
    let mut hann = vec![0.0f64; WIN];
    for (i, w) in hann.iter_mut().enumerate() {
        *w = 0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / WIN as f64).cos();
    }
    let n_frames = if x.len() > WIN {
        (x.len() - WIN) / HOP + 1
    } else {
        0
    };
    if n_frames == 0 {
        return Vec::new();
    }
    // 每个带一条包络（线性能量）
    let mut edges: Vec<(f64, f64)> = Vec::with_capacity(BAND_CENTERS.len());
    for c in BAND_CENTERS {
        edges.push((c / 2f64.powf(1.0 / 6.0), c * 2f64.powf(1.0 / 6.0)));
    }
    let mut env = vec![vec![0.0f64; n_frames]; BAND_CENTERS.len()];
    let df = fs / n as f64;
    let mut buf: Vec<Cx> = vec![Cx::new(0.0, 0.0); n];
    for f in 0..n_frames {
        let o = f * HOP;
        for i in 0..n {
            buf[i] = Cx::new(if i < WIN { x[o + i] * hann[i] } else { 0.0 }, 0.0);
        }
        fft.forward(&mut buf);
        for (b, (lo, hi)) in edges.iter().enumerate() {
            let k0 = ((lo / df).ceil() as usize).max(1);
            let k1 = ((hi / df).floor() as usize).min(n / 2 - 1);
            let mut e = 0.0;
            for k in k0..=k1 {
                let v = buf[k];
                e += v.re * v.re + v.im * v.im;
            }
            env[b][f] = e;
        }
    }
    let dbspl =
        |e: f64| 10.0 * (e.max(1e-30)).log10() - 20.0 * (WIN as f64).log10() + 112.2 - 0.011;
    let mut rows = Vec::with_capacity(BAND_CENTERS.len());
    for (b, c) in BAND_CENTERS.iter().enumerate() {
        let lv: Vec<f64> = env[b].iter().map(|e| dbspl(*e)).collect();
        let mut sorted = lv.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let level_med = sorted[sorted.len() / 2];
        let floor = sorted[sorted.len() / 10];
        // 事件：局部峰，比本带 10% 分位高 12 dB 以上
        let mut t20: Vec<f64> = Vec::new();
        let mut peaks: Vec<f64> = Vec::new();
        let mut i = 1;
        while i + 1 < lv.len() {
            if lv[i] > lv[i - 1] && lv[i] >= lv[i + 1] && lv[i] > floor + 12.0 {
                peaks.push(lv[i]);
                let target = lv[i] - drop_db;
                let max_len = ((1.0 * fs / HOP as f64) as usize).min(lv.len() - i);
                let mut hit = None;
                for k in 1..max_len {
                    if lv[i + k] <= target {
                        hit = Some(k as f64 * HOP as f64 * 1e3 / fs);
                        break;
                    }
                }
                if let Some(t) = hit {
                    t20.push(t);
                }
                i += 1; // 跳过一个点，避免同一峰反复计
            }
            i += 1;
        }
        t20.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        peaks.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        rows.push(BandRow {
            center_hz: *c,
            events: t20.len(),
            t20_ms: if t20.is_empty() {
                f64::NAN
            } else {
                t20[t20.len() / 2]
            },
            level_spl: level_med,
            peak_spl: if peaks.is_empty() {
                f64::NAN
            } else {
                peaks[peaks.len() / 2]
            },
        });
    }
    rows
}

/// 源文件触发的逐带拖尾对比（用户 2026-12-12 要求的统计口径）。
///
/// 为什么不用各录各的峰：support 会改变波形，两版各自找峰会得到不同的
/// 事件集合（实测 50 Hz 是 202 vs 631 个），中位数根本不是同一批 kick。
/// 所以先在源文件上找 kick（稳定、两版共用），再在两版录音的同一时刻量衰减。
pub struct TriggeredRow {
    pub center_hz: f64,
    pub events: usize,
    /// 源与两者都测到、能配对的 kick 数
    pub pairs_off: usize,
    pub pairs_on: usize,
    pub src_ms: f64,
    pub off_ms: f64,
    pub on_ms: f64,
    /// 配对差值的中位数：录音 t20 − 源 t20（这才是"房间多拖了多久"）
    pub d_off_ms: f64,
    pub d_on_ms: f64,
}

fn envelopes(x: &[f64], fs: f64) -> Vec<Vec<f64>> {
    use crate::dsp::{next_pow2, Cx, Fft};
    let win = 2048usize;
    let hop = 256usize;
    let n = next_pow2(win);
    let fft = Fft::new(n);
    let hann: Vec<f64> = (0..win)
        .map(|i| 0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / win as f64).cos())
        .collect();
    let nf = if x.len() > win {
        (x.len() - win) / hop + 1
    } else {
        0
    };
    let df = fs / n as f64;
    let edges: Vec<(f64, f64)> = BAND_CENTERS
        .iter()
        .map(|c| (c / 2f64.powf(1.0 / 6.0), c * 2f64.powf(1.0 / 6.0)))
        .collect();
    let mut env = vec![vec![0.0; nf]; edges.len()];
    let mut buf = vec![Cx::new(0.0, 0.0); n];
    for f in 0..nf {
        let o = f * hop;
        for i in 0..n {
            buf[i] = Cx::new(if i < win { x[o + i] * hann[i] } else { 0.0 }, 0.0);
        }
        fft.forward(&mut buf);
        for (b, (lo, hi)) in edges.iter().enumerate() {
            let k0 = ((lo / df).ceil() as usize).max(1);
            let k1 = ((hi / df).floor() as usize).min(n / 2 - 1);
            let mut e = 0.0;
            for k in k0..=k1 {
                let v = buf[k];
                e += v.re * v.re + v.im * v.im;
            }
            env[b][f] = 10.0 * e.max(1e-30).log10();
        }
    }
    env
}

fn median(v: &mut [f64]) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    v[v.len() / 2]
}

/// 在 src 上找 kick，然后在 off/on 的同一时刻量掉 drop_db 用时（中位数）。
pub fn triggered(src: &[f64], off: &[f64], on: &[f64], fs: f64, drop_db: f64) -> Vec<TriggeredRow> {
    let hop_s = 256.0 / fs;
    let es = envelopes(src, fs);
    let eo = envelopes(off, fs);
    let en = envelopes(on, fs);
    let nb = es.len();
    let sum = |e: &Vec<Vec<f64>>| -> Vec<f64> {
        (0..e[0].len())
            .map(|k| e.iter().map(|b| b[k]).sum::<f64>())
            .collect()
    };
    let ss = sum(&es);
    let lag_of = |rec: &Vec<Vec<f64>>| -> isize {
        let sr = sum(rec);
        let max_lag = (1.5 / hop_s) as isize;
        let mut best = (f64::NEG_INFINITY, 0isize);
        for lag in 0..max_lag {
            let mut acc = 0.0;
            for k in 0..ss.len() {
                let j = k + lag as usize;
                if j < sr.len() {
                    acc += ss[k] * sr[j];
                }
            }
            if acc > best.0 {
                best = (acc, lag);
            }
        }
        best.1
    };
    let lag_o = lag_of(&eo);
    let lag_n = lag_of(&en);
    let mut rows = Vec::with_capacity(nb);
    for b in 0..nb {
        let sv = &es[b];
        let mut sorted = sv.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let floor = sorted[sorted.len() / 10];
        let mut events: Vec<usize> = Vec::new();
        let mut i = 2;
        while i + 1 < sv.len() {
            if sv[i] > sv[i - 1] && sv[i] >= sv[i + 1] && sv[i] > floor + 12.0 {
                events.push(i);
                i += (0.08 / hop_s) as usize;
            }
            i += 1;
        }
        // 逐 kick 配对：同一次 kick 在源与录音里的 t20 都测到才算一对，
        // 差值取配对中位数（用户 2026-12-12：两个中位数相减会被分布差异带偏）。
        let decay = |env: &Vec<f64>, lag: isize, e: usize| -> Option<f64> {
            let j = e as isize + lag;
            if j < 1 || j as usize >= env.len() {
                return None;
            }
            let j = j as usize;
            let target = env[j] - drop_db;
            let max_len = ((1.0 / hop_s) as usize).min(env.len() - j);
            for k in 1..max_len {
                if env[j + k] <= target {
                    return Some(k as f64 * hop_s * 1e3);
                }
            }
            None
        };
        let (mut all_s, mut all_o, mut all_n) = (Vec::new(), Vec::new(), Vec::new());
        let (mut d_o, mut d_n) = (Vec::new(), Vec::new());
        for &e in &events {
            let s = decay(sv, 0, e);
            let o = decay(&eo[b], lag_o, e);
            let n = decay(&en[b], lag_n, e);
            if let Some(s) = s {
                all_s.push(s);
                if let Some(o) = o {
                    d_o.push(o - s);
                }
                if let Some(n) = n {
                    d_n.push(n - s);
                }
            }
            if let Some(o) = o {
                all_o.push(o);
            }
            if let Some(n) = n {
                all_n.push(n);
            }
        }
        rows.push(TriggeredRow {
            center_hz: BAND_CENTERS[b],
            events: events.len(),
            pairs_off: d_o.len(),
            pairs_on: d_n.len(),
            src_ms: median(&mut all_s),
            off_ms: median(&mut all_o),
            on_ms: median(&mut all_n),
            d_off_ms: median(&mut d_o),
            d_on_ms: median(&mut d_n),
        });
    }
    rows
}

// ---------------------------------------------------------------- 模型误差
//
// 2026-12-13 重做。旧版把「按 plant 预测的麦克风信号」与「实测录音」整段直接做
// FFT、按互谱报增益/相位，在真机数据上给出增益误差 +30…+45 dB、相位 130–180°，
// 全是假象，两个根因：
//
// 1. **标度**：plant 文件与播放驱动不是同一绝对标度（stim 逐文件归一的根因已由
//    T351 修，但历史 plant 不可逆）。整体差 20–40 dB 会被当成「逐带模型误差」；
//    现在先用最小二乘拟合一个全局复数增益 g（实测 ≈ g·预测），把整体标度与
//    全局相位从逐带误差里除掉，g 单独报告成 dB 与度。
// 2. **对齐**：录音有起播/起录之间几十毫秒的不确定度；固定 --rec-skip 会让相位
//    整体旋转（50 Hz 上 10 ms = 180°）。现在先包络互相关粗对齐（搜索半径
//    max_lag_s，默认 ±250 ms），再在 ±2 ms 内逐样本精修，把整数样本偏移写进结果。
// 3. **可用性**（新口径，原先没有）：某带实测电平距本底（预测静音段，即起播前
//    lead 与乐句间隙）不足 min_snr_db（默认 20 dB）就标 usable=false：该带不参与
//    结论，也**不参与 g 的拟合**——本底会把 g 拉偏，而 g 又是所有带共用的。
//
// 不变的部分：预测仍是 Σ_j drive_j ⊗ plant_j；逐带仍是 1/3 倍频程；相干仍是
// 互谱归一化后的模。

/// 模型误差的参数（口径见 model_error）。
#[derive(Clone, Copy, Debug)]
pub struct ModelErrConfig {
    /// 采样率（Hz）。
    pub fs: f64,
    /// 对齐搜索半径（秒）。必须 ≥ 0.2：50 Hz 上 10 ms 就是 180°，
    /// 起播/起录之间几十毫秒的不确定度必须有地方找。
    pub max_lag_s: f64,
    /// 可用性门限：带内实测电平距本底不足这么多 dB 就标 usable=false。
    pub min_snr_db: f64,
}

impl Default for ModelErrConfig {
    fn default() -> Self {
        ModelErrConfig {
            fs: 48_000.0,
            max_lag_s: 0.25,
            min_snr_db: 20.0,
        }
    }
}

/// 本底从哪来（写进输出，便于审计）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoiseFloorSource {
    /// 预测（对齐后）静音段：起播前 lead 与乐句间隙。首选口径，最接近真实本底。
    PredSilence,
    /// 预测静音段不足时的退化口径：实测各带能量的最低十分位。
    /// 偏保守（本底只会偏高、SNR 只会偏低）：宁可把可用带判成不可用，也不给假数。
    QuietDecile,
}

/// 一个频带的模型误差。
#[derive(Clone, Debug)]
pub struct ModelErrRow {
    pub center_hz: f64,
    /// 实测/预测 的电平比（dB），**已除掉全局增益 g**：>0 = 实测比模型在该带给得多
    pub gain_err_db: f64,
    /// 实测相对预测的相位差（度），**已除掉 g 的相位**
    pub phase_err_deg: f64,
    /// 相干系数（0..1）：低说明两者不成比例（模型结构或本底问题）
    pub coherence: f64,
    /// 带内实测电平（dB；与本底同一归一，只用于比 SNR）
    pub level_db: f64,
    /// 本底（dB，同上）
    pub noise_db: f64,
    /// 实测有用电平高出本底多少 dB
    pub snr_db: f64,
    /// SNR 够不够；false 的带不参与结论、也不参与 g 的拟合
    pub usable: bool,
}

/// 模型误差结果。谁读这个数，先看 lag_samples / gain_db / rows[].usable。
#[derive(Clone, Debug)]
pub struct ModelErrReport {
    /// 实测相对预测的整数样本偏移：rec[t] ≈ g · pred[t - lag]
    pub lag_samples: isize,
    /// 同一个偏移换成毫秒
    pub lag_ms: f64,
    /// 粗对齐（包络互相关）的归一化相关（0..1）
    pub lag_corr: f64,
    /// 次峰/主峰（0..1）：越接近 1 越说明偏移有歧义（周期性内容、录音太短、SNR 不够）
    pub lag_ambiguity: f64,
    /// 全局复数增益 g 的幅度（dB）
    pub gain_db: f64,
    /// 全局复数增益 g 的相位（度）
    pub gain_phase_deg: f64,
    /// 本底口径
    pub noise_source: NoiseFloorSource,
    /// 用来估本底的静音帧数（QuietDecile 时为 0）
    pub noise_frames: usize,
    pub rows: Vec<ModelErrRow>,
}

/// 静音帧至少这么多才用「预测静音段」估本底（1 帧也能出数，3 帧以上中位数才稳）。
const MIN_SILENCE_FRAMES: usize = 3;
/// 频谱帧长（秒）：170 ms @ 48k → 5.9 Hz，31.5 Hz 带里还有 2 个 bin。
/// 公开是因为 khaen-sound 打印「录音太短」时要引用这个窗长。
pub const MODEL_WIN_S: f64 = 0.17;
/// 对齐包络：窗 8 ms、跳 1 ms。
const ENV_WIN_S: f64 = 0.008;
const ENV_HOP_S: f64 = 0.001;
/// 精修互相关取 pred 能量最大的一段，最长 0.5 s。
const FINE_SEG_S: f64 = 0.5;

fn rms_env(x: &[f64], win: usize, hop: usize) -> Vec<f64> {
    if win == 0 || hop == 0 || x.len() < win {
        return Vec::new();
    }
    let nf = (x.len() - win) / hop + 1;
    let mut out = Vec::with_capacity(nf);
    for f in 0..nf {
        let o = f * hop;
        let mut s = 0.0;
        for v in &x[o..o + win] {
            s += v * v;
        }
        out.push((s / win as f64).sqrt());
    }
    out
}

/// 两个包络在帧滞后 lag 上的皮尔逊相关（只用重叠段，逐 lag 去均值）。
fn env_corr(a: &[f64], b: &[f64], lag: isize) -> Option<(f64, usize)> {
    let ia = if lag >= 0 { 0 } else { -lag };
    let ib = if lag >= 0 { lag } else { 0 };
    let m = (a.len() as isize - ia).min(b.len() as isize - ib);
    if m < 4 {
        return None;
    }
    let (ia, ib, m) = (ia as usize, ib as usize, m as usize);
    let (mut sa, mut sb) = (0.0, 0.0);
    for k in 0..m {
        sa += a[ia + k];
        sb += b[ib + k];
    }
    let (ma, mb) = (sa / m as f64, sb / m as f64);
    let (mut num, mut da, mut db) = (0.0, 0.0, 0.0);
    for k in 0..m {
        let x = a[ia + k] - ma;
        let y = b[ib + k] - mb;
        num += x * y;
        da += x * x;
        db += y * y;
    }
    if da <= 0.0 || db <= 0.0 {
        return None;
    }
    Some((num / (da * db).sqrt(), m))
}

/// 精修：粗对齐 ±guard 样本内逐样本归一化互相关（零均值，重叠段内）。
fn refine_lag(pred: &[f64], rec: &[f64], coarse: isize, guard: isize, fs: f64) -> (isize, f64) {
    if pred.is_empty() || rec.is_empty() || guard <= 0 {
        return (coarse, 0.0);
    }
    let seg = ((FINE_SEG_S * fs) as usize).min(pred.len());
    if seg < 32 {
        return (coarse, 0.0);
    }
    let pk = crate::dsp::argmax_abs(pred);
    let start = pk.saturating_sub(seg / 2).min(pred.len() - seg);
    let mut best = (f64::NEG_INFINITY, coarse);
    for lag in (coarse - guard)..=(coarse + guard) {
        let base = start as isize + lag;
        let t0 = 0isize.max(-base);
        let t1 = (seg as isize).min(rec.len() as isize - base);
        if t1 - t0 < 32 {
            continue;
        }
        let n = (t1 - t0) as usize;
        let (mut sa, mut sb) = (0.0, 0.0);
        for t in t0..t1 {
            sa += pred[start + t as usize];
            sb += rec[(base + t) as usize];
        }
        let (ma, mb) = (sa / n as f64, sb / n as f64);
        let (mut num, mut da, mut db) = (0.0, 0.0, 0.0);
        for t in t0..t1 {
            let x = pred[start + t as usize] - ma;
            let y = rec[(base + t) as usize] - mb;
            num += x * y;
            da += x * x;
            db += y * y;
        }
        if da <= 0.0 || db <= 0.0 {
            continue;
        }
        let r = num / (da * db).sqrt();
        if r > best.0 {
            best = (r, lag);
        }
    }
    (best.1, best.0)
}

/// 估计「实测相对预测」的整数样本偏移：rec[t] ≈ g·pred[t-lag]。
///
/// 粗：包络互相关（跳 1 ms，搜索半径 max_lag_s，皮尔逊相关、逐 lag 去均值）；
/// 细：在粗值 ±2 ms 内用逐样本归一化互相关精修（取预测能量最大的一段，最长 0.5 s）。
/// 返回（lag 样本、粗相关、次峰/主峰）。
fn estimate_lag(pred: &[f64], rec: &[f64], fs: f64, max_lag_s: f64) -> (isize, f64, f64) {
    let win = ((ENV_WIN_S * fs) as usize).max(2);
    let hop = ((ENV_HOP_S * fs) as usize).max(1);
    let ea = rms_env(pred, win, hop);
    let eb = rms_env(rec, win, hop);
    if ea.len() < 8 || eb.len() < 8 || fs.is_nan() || fs <= 0.0 {
        return (0, 0.0, 1.0);
    }
    let max_frames = ((max_lag_s.max(0.0) * fs) as isize / hop as isize).max(1);
    let mut best = (f64::NEG_INFINITY, 0isize);
    let mut vals: Vec<(f64, isize)> = Vec::with_capacity((2 * max_frames + 1) as usize);
    for l in -max_frames..=max_frames {
        if let Some((r, _)) = env_corr(&ea, &eb, l) {
            vals.push((r, l));
            if r > best.0 {
                best = (r, l);
            }
        }
    }
    if !best.0.is_finite() {
        return (0, 0.0, 1.0);
    }
    let mut second = f64::NEG_INFINITY;
    for (r, l) in &vals {
        if (*l - best.1).abs() > 3 && *r > second {
            second = *r;
        }
    }
    let ambiguity = if best.0 > 0.0 && second.is_finite() {
        (second / best.0).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let coarse = best.1 * hop as isize;
    let (lag, _) = refine_lag(pred, rec, coarse, 2 * hop as isize, fs);
    (lag, best.0, ambiguity)
}

/// 每帧每带的预测/实测带能量与互谱（索引 b * nf + f）。
struct BandFrames {
    nf: usize,
    ea: Vec<f64>,
    eb: Vec<f64>,
    cr: Vec<f64>,
    ci: Vec<f64>,
}

fn band_frames(pa: &[f64], rb: &[f64], fs: f64) -> Option<BandFrames> {
    let nb = BAND_CENTERS.len();
    let mut win = next_pow2((MODEL_WIN_S * fs) as usize);
    while win > 256 && win * 4 > pa.len() {
        win /= 2;
    }
    if win > pa.len() || pa.len() < 2 * win {
        return None;
    }
    let hop = win / 2;
    let nf = (pa.len() - win) / hop + 1;
    if nf == 0 {
        return None;
    }
    let fft = Fft::new(win);
    let hann: Vec<f64> = (0..win)
        .map(|i| 0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / win as f64).cos())
        .collect();
    let df = fs / win as f64;
    let ranges: Vec<(usize, usize)> = BAND_CENTERS
        .iter()
        .map(|c| {
            let lo = c / 2f64.powf(1.0 / 6.0);
            let hi = c * 2f64.powf(1.0 / 6.0);
            (
                ((lo / df).ceil() as usize).max(1),
                ((hi / df).floor() as usize).min(win / 2 - 1),
            )
        })
        .collect();
    let mut out = BandFrames {
        nf,
        ea: vec![0.0; nb * nf],
        eb: vec![0.0; nb * nf],
        cr: vec![0.0; nb * nf],
        ci: vec![0.0; nb * nf],
    };
    let mut a = vec![Cx::new(0.0, 0.0); win];
    let mut b = vec![Cx::new(0.0, 0.0); win];
    for f in 0..nf {
        let o = f * hop;
        for i in 0..win {
            a[i] = Cx::new(pa[o + i] * hann[i], 0.0);
            b[i] = Cx::new(rb[o + i] * hann[i], 0.0);
        }
        fft.forward(&mut a);
        fft.forward(&mut b);
        for (bi, (k0, k1)) in ranges.iter().enumerate() {
            let (mut ea, mut eb, mut cr, mut ci) = (0.0, 0.0, 0.0, 0.0);
            for k in *k0..=*k1 {
                let (ar, ai) = (a[k].re, a[k].im);
                let (br, bi2) = (b[k].re, b[k].im);
                ea += ar * ar + ai * ai;
                eb += br * br + bi2 * bi2;
                cr += br * ar + bi2 * ai;
                ci += bi2 * ar - br * ai;
            }
            let i = bi * nf + f;
            out.ea[i] = ea;
            out.eb[i] = eb;
            out.cr[i] = cr;
            out.ci[i] = ci;
        }
    }
    Some(out)
}

/// 按 plant 预测麦克风信号：Σ_j drive_j ⊗ plant_j，截到 n 点。
fn predict(drive: &[Vec<f64>], plants: &[Vec<f64>], n: usize) -> Vec<f64> {
    let mut pred = vec![0.0f64; n];
    if n == 0 {
        return pred;
    }
    for (j, d) in drive.iter().enumerate() {
        let Some(pl) = plants.get(j) else { continue };
        if d.is_empty() || pl.is_empty() {
            continue;
        }
        let nfft = next_pow2(d.len() + pl.len());
        let fft = Fft::new(nfft);
        let y = fft.convolve(d, pl, (d.len() + pl.len() - 1).min(nfft));
        for (t, v) in y.iter().enumerate().take(n) {
            pred[t] += *v;
        }
    }
    pred
}

fn wrap_deg(d: f64) -> f64 {
    if !d.is_finite() {
        return d;
    }
    let mut w = (d + 180.0) % 360.0;
    if w < 0.0 {
        w += 360.0;
    }
    w - 180.0
}

fn empty_report(lag: isize, fs: f64, lag_corr: f64, ambiguity: f64) -> ModelErrReport {
    ModelErrReport {
        lag_samples: lag,
        lag_ms: if fs > 0.0 { lag as f64 * 1e3 / fs } else { 0.0 },
        lag_corr,
        lag_ambiguity: ambiguity,
        gain_db: 0.0,
        gain_phase_deg: 0.0,
        noise_source: NoiseFloorSource::PredSilence,
        noise_frames: 0,
        rows: Vec::new(),
    }
}

/// 模型误差：把「按 plant 预测的麦克风信号」与「实测录音」对齐、定标后逐带对比。
///
/// 步骤（2026-12-13 重做，理由见本节顶部）：
/// 1. 预测 pred = Σ_j drive_j ⊗ plant_j（截到录音长度）；
/// 2. 自动对齐：包络互相关粗对齐 + 逐样本精修，得到整数样本偏移 lag；
/// 3. 统一到录音时间轴 pa[t] = pred[t - lag]，逐帧算每带的预测/实测能量与互谱；
/// 4. 用「预测静音帧」上的实测能量估每带本底，得到每带 SNR 与 usable；
/// 5. 只用可用带做最小二乘拟合全局复数增益 g（实测 ≈ g·预测），再给每带
///    「除掉 g 之后」的增益/相位误差与相干。
pub fn model_error(
    drive: &[Vec<f64>],
    plants: &[Vec<f64>],
    rec: &[f64],
    cfg: &ModelErrConfig,
) -> ModelErrReport {
    let fs = cfg.fs;
    if rec.is_empty() || fs.is_nan() || fs <= 0.0 {
        return empty_report(0, fs, 0.0, 1.0);
    }
    let pred = predict(drive, plants, rec.len());
    let (lag, lag_corr, lag_ambiguity) = estimate_lag(&pred, rec, fs, cfg.max_lag_s);
    // 统一到录音时间轴：pa[t] = pred[t - lag]；越界补 0（起播前/停播后都成了静音帧，
    // 正好用录音 lead 估本底）。
    let n = rec.len();
    let mut pa = vec![0.0f64; n];
    for (t, v) in pred.iter().enumerate() {
        let idx = t as isize + lag;
        if idx >= 0 && (idx as usize) < n {
            pa[idx as usize] = *v;
        }
    }
    let Some(bf) = band_frames(&pa, rec, fs) else {
        return empty_report(lag, fs, lag_corr, lag_ambiguity);
    };
    let nb = BAND_CENTERS.len();
    let nf = bf.nf;

    // 预测帧总能量：判「预测静音帧」（起播前 lead、乐句间隙、停播后）。
    let mut faa = vec![0.0f64; nf];
    for f in 0..nf {
        for b in 0..nb {
            faa[f] += bf.ea[b * nf + f];
        }
    }
    let peak: f64 = faa.iter().cloned().fold(0.0, f64::max);
    let silence: Vec<usize> = if peak > 0.0 {
        (0..nf).filter(|f| faa[*f] <= peak * 1e-8).collect()
    } else {
        (0..nf).collect()
    };

    // 每带本底。
    let mut noise = vec![0.0f64; nb];
    let mut noise_source = NoiseFloorSource::PredSilence;
    let mut noise_frames = silence.len();
    if silence.len() >= MIN_SILENCE_FRAMES {
        for (b, slot) in noise.iter_mut().enumerate() {
            let mut v: Vec<f64> = silence.iter().map(|f| bf.eb[b * nf + *f]).collect();
            *slot = median(&mut v).max(0.0);
        }
    } else {
        noise_source = NoiseFloorSource::QuietDecile;
        noise_frames = 0;
        for (b, slot) in noise.iter_mut().enumerate() {
            let mut v: Vec<f64> = (0..nf).map(|f| bf.eb[b * nf + f]).collect();
            v.sort_by(|x, y| x.partial_cmp(y).unwrap_or(std::cmp::Ordering::Equal));
            *slot = v[(nf / 10).min(nf.saturating_sub(1))].max(0.0);
        }
    }

    // 逐带聚合（只聚合预测有能量的帧）→ 电平/本底/SNR/可用性。
    struct Stat {
        sa: f64,
        sb: f64,
        re: f64,
        im: f64,
        level: f64,
        noise: f64,
        snr: f64,
        usable: bool,
    }
    let mut stats: Vec<Stat> = Vec::with_capacity(nb);
    for b in 0..nb {
        let mut pk = 0.0f64;
        for f in 0..nf {
            pk = pk.max(bf.ea[b * nf + f]);
        }
        let mut active: Vec<usize> = Vec::new();
        if pk > 0.0 {
            let thr = pk * 0.01;
            for f in 0..nf {
                if bf.ea[b * nf + f] >= thr {
                    active.push(f);
                }
            }
        }
        let (mut sa, mut sb, mut re, mut im, mut eb_sum) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for f in &active {
            let i = b * nf + *f;
            sa += bf.ea[i];
            sb += bf.eb[i];
            re += bf.cr[i];
            im += bf.ci[i];
            eb_sum += bf.eb[i];
        }
        let level = if active.is_empty() {
            f64::NAN
        } else {
            eb_sum / active.len() as f64
        };
        let floor = if level.is_finite() {
            noise[b].max(level * 1e-30)
        } else {
            noise[b].max(1e-300)
        };
        let snr = if level.is_finite() && floor > 0.0 {
            10.0 * ((level - floor).max(level * 1e-30) / floor).log10()
        } else {
            f64::NEG_INFINITY
        };
        let usable =
            snr.is_finite() && snr >= cfg.min_snr_db && active.len() >= 2 && sa > 0.0 && sb > 0.0;
        stats.push(Stat {
            sa,
            sb,
            re,
            im,
            level,
            noise: floor,
            snr,
            usable,
        });
    }

    // 全局复数增益：只用可用带做最小二乘（min Σ|B - g·A|² 的闭式解）。
    let (mut gaa, mut gre, mut gim) = (0.0, 0.0, 0.0);
    for s in &stats {
        if s.usable {
            gaa += s.sa;
            gre += s.re;
            gim += s.im;
        }
    }
    let g = if gaa > 0.0 {
        Cx::new(gre / gaa, gim / gaa)
    } else {
        Cx::new(1.0, 0.0)
    };
    let g_abs = g.norm().max(1e-300);
    let g_arg = g.arg();

    let mut rows = Vec::with_capacity(nb);
    for (b, s) in stats.iter().enumerate() {
        let (gain_err_db, phase_err_deg, coherence) = if s.sa > 0.0 && s.sb > 0.0 {
            let gb = Cx::new(s.re / s.sa, s.im / s.sa);
            let coh = ((s.re * s.re + s.im * s.im) / (s.sa * s.sb))
                .sqrt()
                .clamp(0.0, 1.0);
            (
                20.0 * (gb.norm().max(1e-300) / g_abs).log10(),
                wrap_deg((gb.arg() - g_arg).to_degrees()),
                coh,
            )
        } else {
            (f64::NAN, f64::NAN, f64::NAN)
        };
        rows.push(ModelErrRow {
            center_hz: BAND_CENTERS[b],
            gain_err_db,
            phase_err_deg,
            coherence,
            level_db: if s.level.is_finite() && s.level > 0.0 {
                10.0 * s.level.log10()
            } else {
                f64::NAN
            },
            noise_db: if s.noise > 0.0 {
                10.0 * s.noise.log10()
            } else {
                f64::NAN
            },
            snr_db: s.snr,
            usable: s.usable,
        });
    }
    ModelErrReport {
        lag_samples: lag,
        lag_ms: lag as f64 * 1e3 / fs,
        lag_corr,
        lag_ambiguity,
        gain_db: 20.0 * g_abs.log10(),
        gain_phase_deg: g_arg.to_degrees(),
        noise_source,
        noise_frames,
        rows,
    }
}

// ---------------------------------------------------------------- 模型误差测试
//
// 全部离线合成：plant + 驱动 -> 预测；再人为做「整体 ×g、平移 shift 样本、给某带
// 加 SNR 噪声」，看新版能不能把三件事都还原出来。真机数据在本任务里是 NOT_RUN
// （历史 plant 的逐路标度不可逆，得用 T351 之后的 plant 重录）。

#[cfg(test)]
mod model_error_tests {
    use super::*;
    use std::f64::consts::PI;

    const FS: f64 = 48_000.0;
    /// 起播前静音长度（秒）：本底就从这段估。
    const LEAD_S: f64 = 0.6;
    const DUR_S: f64 = 2.6;

    /// 确定性伪随机（测试可复现，不引 rand 依赖）。
    fn lcg(n: usize, seed: u64) -> Vec<f64> {
        let mut st = seed | 1;
        (0..n)
            .map(|_| {
                st = st
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                ((st >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0
            })
            .collect()
    }

    fn rms(x: &[f64]) -> f64 {
        (x.iter().map(|v| v * v).sum::<f64>() / x.len().max(1) as f64).sqrt()
    }

    /// 合成 plant：直达（小延时）+ 一个衰减模态，模拟真实低频链路的幅度/相位。
    fn synth_plant(id: usize, len: usize) -> Vec<f64> {
        let (f0, d) = match id % 3 {
            0 => (38.0f64, 24usize),
            1 => (46.0, 31),
            _ => (52.5, 18),
        };
        let mut h = vec![0.0f64; len];
        h[d] = 0.5;
        for (i, v) in h.iter_mut().enumerate() {
            let t = i as f64 / FS;
            *v += 0.6 * (-t / 0.02).exp() * (2.0 * PI * f0 * t).sin();
        }
        h
    }

    /// 合成驱动：0.6 s 起播前静音 + 不规则 kick（45 Hz 基频 + 90 Hz 分量）。
    /// 45/90 两音让 63 Hz 带天然是个「谷」——那正是要加噪声、应该被标不可用的带。
    fn synth_drive(n: usize, seed: u64) -> Vec<f64> {
        let lead = (LEAD_S * FS) as usize;
        let attack = (0.003 * FS) as usize; // 3 ms 余弦起振：别造假宽带的咔哒
        let mut x = vec![0.0f64; n];
        let mut st = seed | 1;
        let mut t = lead;
        while t < n {
            st = st
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let u = (st >> 11) as f64 / (1u64 << 53) as f64;
            let len = ((0.6 * FS) as usize).min(n - t);
            for i in 0..len {
                let tt = i as f64 / FS;
                let env = if i < attack {
                    0.5 - 0.5 * (PI * i as f64 / attack as f64).cos()
                } else {
                    1.0
                };
                let v = env
                    * ((-tt / 0.12).exp() * (2.0 * PI * 45.0 * tt).sin()
                        + 0.8 * (-tt / 0.08).exp() * (2.0 * PI * 90.0 * tt).sin());
                x[t + i] += v;
            }
            t += ((0.15 + 0.2 * u) * FS) as usize;
        }
        x
    }

    /// 窄带噪声：频域掩蔽白噪声，能量正好落在 [lo, hi]。
    fn band_noise(n: usize, seed: u64, lo: f64, hi: f64) -> Vec<f64> {
        let nfft = next_pow2(n);
        let fft = Fft::new(nfft);
        let mut a: Vec<Cx> = lcg(nfft, seed).iter().map(|v| Cx::new(*v, 0.0)).collect();
        fft.forward(&mut a);
        let df = FS / nfft as f64;
        for k in 0..=nfft / 2 {
            let f = k as f64 * df;
            if f < lo || f > hi {
                a[k] = Cx::new(0.0, 0.0);
                if k > 0 && k < nfft / 2 {
                    a[nfft - k] = Cx::new(0.0, 0.0);
                }
            }
        }
        fft.inverse(&mut a);
        a[..n].iter().map(|v| v.re).collect()
    }

    /// 整段汉宁窗 FFT 量一个 1/3 倍频程带的能量（测试夹具的独立口径，
    /// 故意不复用实现里的分帧统计）。
    fn band_power(x: &[f64], center: f64) -> f64 {
        let n = x.len();
        let nfft = next_pow2(n);
        let fft = Fft::new(nfft);
        let den = (n as f64 - 1.0).max(1.0);
        let mut a: Vec<Cx> = (0..nfft)
            .map(|i| {
                let w = if i < n {
                    0.5 - 0.5 * (2.0 * PI * i as f64 / den).cos()
                } else {
                    0.0
                };
                Cx::new(x.get(i).copied().unwrap_or(0.0) * w, 0.0)
            })
            .collect();
        fft.forward(&mut a);
        let df = FS / nfft as f64;
        let lo = center / 2f64.powf(1.0 / 6.0);
        let hi = center * 2f64.powf(1.0 / 6.0);
        let k0 = ((lo / df).ceil() as usize).max(1);
        let k1 = ((hi / df).floor() as usize).min(nfft / 2 - 1);
        let mut e = 0.0;
        for k in k0..=k1 {
            e += a[k].re * a[k].re + a[k].im * a[k].im;
        }
        e
    }

    struct Synth {
        drives: Vec<Vec<f64>>,
        plants: Vec<Vec<f64>>,
        pred: Vec<f64>,
        rec: Vec<f64>,
    }

    /// 造一套「两路播放 -> plant -> 录音」：整体乘 gain_db、平移 shift 样本、
    /// 可选给 63 Hz 带加 smr_db 的噪声（按有用段的每帧 SNR 折算）。
    fn synth(shift: isize, gain_db: f64, band_snr_db: Option<f64>) -> Synth {
        let n = (DUR_S * FS) as usize;
        let lead = (LEAD_S * FS) as usize;
        let drives = vec![synth_drive(n, 7), synth_drive(n, 23)];
        let plants = vec![synth_plant(0, 2048), synth_plant(1, 2048)];
        let pred = predict(&drives, &plants, n);
        let g = 10f64.powf(gain_db / 20.0);
        let mut clean = vec![0.0f64; n];
        for t in 0..n {
            let src = t as isize - shift;
            if src >= 0 && (src as usize) < n {
                clean[t] = g * pred[src as usize];
            }
        }
        let mut rec = clean.clone();
        // 宽带底噪 -80 dB：真实录音永远有底噪，也给 SNR 一个有限上限。
        let pr = rms(&clean);
        for (r, w) in rec.iter_mut().zip(lcg(n, 99).iter()) {
            *r += w * pr * 1e-4;
        }
        if let Some(snr) = band_snr_db {
            let lo = 63.0 / 2f64.powf(1.0 / 6.0);
            let hi = 63.0 * 2f64.powf(1.0 / 6.0);
            let nb = band_noise(n, 12345, lo, hi);
            // 噪声铺满整段、信号只在有用段：按「段长/有用段长」折算能量。
            let active_frac = (n - lead) as f64 / n as f64;
            let want = 10f64.powf(snr / 10.0);
            let k =
                (band_power(&clean, 63.0) / band_power(&nb, 63.0) / (want * active_frac)).sqrt();
            for (r, b) in rec.iter_mut().zip(nb.iter()) {
                *r += b * k;
            }
        }
        Synth {
            drives,
            plants,
            pred,
            rec,
        }
    }

    fn print_report(tag: &str, rep: &ModelErrReport) {
        println!(
            "== {tag}：对齐偏移 {:+.0} 样本（{:+.2} ms）粗相关 {:.3} 次峰/主峰 {:.3}；g = {:+.2} dB / {:+.1}°；本底 {:?} {} 帧",
            rep.lag_samples,
            rep.lag_ms,
            rep.lag_corr,
            rep.lag_ambiguity,
            rep.gain_db,
            rep.gain_phase_deg,
            rep.noise_source,
            rep.noise_frames
        );
        for r in &rep.rows {
            println!(
                "  {:>6.1} Hz  实测 {:>8.2}  本底 {:>8.2}  SNR {:>6.1} dB  增益误差 {:>+7.2} dB  相位误差 {:>+7.2}°  相干 {:.2}  可用 {}",
                r.center_hz,
                r.level_db,
                r.noise_db,
                r.snr_db,
                r.gain_err_db,
                r.phase_err_deg,
                r.coherence,
                r.usable
            );
        }
    }

    fn row_at(rep: &ModelErrReport, hz: f64) -> &ModelErrRow {
        rep.rows
            .iter()
            .find(|r| (r.center_hz - hz).abs() < 0.5)
            .unwrap_or_else(|| panic!("报告里没有 {hz} Hz 带"))
    }

    /// 验收 A：整体 -12 dB + 平移 37 样本 + 63 Hz 带 SNR=10 dB。
    /// 断言：对齐=37±1、g=-12±0.2 dB、63 Hz usable=false、其余带 usable 且误差 <1 dB/<10°。
    #[test]
    fn distorted_case_is_repaired_and_noisy_band_is_flagged() {
        let s = synth(37, -12.0, Some(10.0));
        let rep = model_error(&s.drives, &s.plants, &s.rec, &ModelErrConfig::default());
        print_report("失真组（×-12 dB，+37 样本，63 Hz 带 SNR 10 dB）", &rep);
        println!(
            "  预测峰值 {:.3}，录音峰值 {:.3}",
            s.pred.iter().fold(0.0f64, |a, v| a.max(v.abs())),
            s.rec.iter().fold(0.0f64, |a, v| a.max(v.abs()))
        );

        assert!(
            (rep.lag_samples - 37).abs() <= 1,
            "对齐应估出 37±1 样本，实际 {}",
            rep.lag_samples
        );
        assert!(
            (rep.gain_db + 12.0).abs() <= 0.2,
            "全局增益应 -12±0.2 dB，实际 {:+.2} dB",
            rep.gain_db
        );
        let noisy = row_at(&rep, 63.0);
        assert!(
            !noisy.usable,
            "63 Hz 带 SNR {:.1} dB 距本底不足 20 dB，必须标 usable=false",
            noisy.snr_db
        );
        assert!(
            (4.0..16.0).contains(&noisy.snr_db),
            "63 Hz 带 SNR 应在 10 dB 附近，实际 {:.1} dB",
            noisy.snr_db
        );
        for r in &rep.rows {
            if (r.center_hz - 63.0).abs() < 0.5 {
                continue;
            }
            assert!(
                r.usable,
                "{:.0} Hz 带本应可用（SNR {:.1} dB，本底 {:.2}）",
                r.center_hz, r.snr_db, r.noise_db
            );
            assert!(
                r.gain_err_db.abs() < 1.0,
                "{:.0} Hz 带增益误差应 <1 dB，实际 {:+.2} dB",
                r.center_hz,
                r.gain_err_db
            );
            assert!(
                r.phase_err_deg.abs() < 10.0,
                "{:.0} Hz 带相位误差应 <10°，实际 {:+.2}°",
                r.center_hz,
                r.phase_err_deg
            );
        }
    }

    /// 验收 B：无失真（偏移 0、增益 0 dB）不许报假误差。
    #[test]
    fn clean_case_has_no_fake_error() {
        let s = synth(0, 0.0, None);
        let rep = model_error(&s.drives, &s.plants, &s.rec, &ModelErrConfig::default());
        print_report("无失真组（偏移 0，0 dB，只有 -80 dB 底噪）", &rep);

        assert!(
            rep.lag_samples.abs() <= 1,
            "偏移应估出 0±1，实际 {}",
            rep.lag_samples
        );
        assert!(
            rep.gain_db.abs() <= 0.1,
            "全局增益应 0±0.1 dB，实际 {:+.2} dB",
            rep.gain_db
        );
        for r in &rep.rows {
            assert!(
                r.usable,
                "{:.0} Hz 带本应可用（SNR {:.1} dB）",
                r.center_hz, r.snr_db
            );
            assert!(
                r.gain_err_db.abs() < 0.5,
                "{:.0} Hz 带增益误差应 <0.5 dB，实际 {:+.2} dB",
                r.center_hz,
                r.gain_err_db
            );
            assert!(
                r.phase_err_deg.abs() < 10.0,
                "{:.0} Hz 带相位误差应 <10°，实际 {:+.2}°",
                r.center_hz,
                r.phase_err_deg
            );
        }
    }

    /// 大偏移（25 ms / 1234 样本）：粗对齐的搜索半径内要能找到，且增益不受影响。
    #[test]
    fn coarse_alignment_finds_large_shift() {
        let s = synth(1234, 0.0, None);
        let rep = model_error(&s.drives, &s.plants, &s.rec, &ModelErrConfig::default());
        print_report("大偏移组（+1234 样本 = 25.7 ms）", &rep);
        assert!(
            (rep.lag_samples - 1234).abs() <= 1,
            "对齐应估出 1234±1 样本，实际 {}",
            rep.lag_samples
        );
        assert!(
            rep.gain_db.abs() <= 0.1,
            "全局增益应 0±0.1 dB，实际 {:+.2} dB",
            rep.gain_db
        );
    }

    /// 负偏移：符号约定必须是 rec[t] = g·pred[t-lag]，别把方向搞反。
    #[test]
    fn negative_shift_sign_convention() {
        let s = synth(-37, 0.0, None);
        let rep = model_error(&s.drives, &s.plants, &s.rec, &ModelErrConfig::default());
        print_report("负偏移组（-37 样本）", &rep);
        assert!(
            (rep.lag_samples + 37).abs() <= 1,
            "对齐应估出 -37±1 样本，实际 {}",
            rep.lag_samples
        );
    }
}
