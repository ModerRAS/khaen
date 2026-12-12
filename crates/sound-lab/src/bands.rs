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

/// 模型误差：把「按 plant 预测的麦克风信号」与「实测录音」逐带对比。
///
/// 存在理由（2026-12-12）：配对分析显示支援在 50/200 Hz 有效、在 63–125 Hz 反而更差。
/// 若模型在那几个带里本来就错（增益/相位），抵消就会变成反相加能量——这是直接证据。
pub struct ModelErrRow {
    pub center_hz: f64,
    /// 实测/预测 的电平比（dB）：>0 实测更响 = 现场给了更多（或抵消不足）
    pub gain_err_db: f64,
    /// 实测相对预测的相位差（度）
    pub phase_err_deg: f64,
    /// 相干系数（0..1），低说明两者不成比例，模型结构就错了
    pub coherence: f64,
}

pub fn model_error(
    drive: &[Vec<f64>],
    plants: &[Vec<f64>],
    rec: &[f64],
    fs: f64,
) -> Vec<ModelErrRow> {
    use crate::dsp::{next_pow2, Cx, Fft};
    let n = drive
        .iter()
        .map(|d| d.len())
        .max()
        .unwrap_or(0)
        .min(rec.len());
    if n == 0 {
        return Vec::new();
    }
    let mut pred = vec![0.0f64; n];
    for (j, d) in drive.iter().enumerate() {
        if j >= plants.len() {
            continue;
        }
        let m = d.len().min(n);
        let nfft = next_pow2(m + plants[j].len());
        let fft = Fft::new(nfft);
        let y = fft.convolve(d, &plants[j], d.len() + plants[j].len() - 1);
        for (t, v) in y.iter().enumerate().take(n) {
            pred[t] += *v;
        }
    }
    let nfft = next_pow2(n);
    let fft = Fft::new(nfft);
    let mut a: Vec<Cx> = pred.iter().map(|v| Cx::new(*v, 0.0)).collect();
    let mut b: Vec<Cx> = (0..n).map(|i| Cx::new(rec[i], 0.0)).collect();
    a.resize(nfft, Cx::new(0.0, 0.0));
    b.resize(nfft, Cx::new(0.0, 0.0));
    fft.forward(&mut a);
    fft.forward(&mut b);
    let df = fs / nfft as f64;
    let mut rows = Vec::new();
    for c in BAND_CENTERS {
        let lo = c / 2f64.powf(1.0 / 6.0);
        let hi = c * 2f64.powf(1.0 / 6.0);
        let k0 = ((lo / df).ceil() as usize).max(1);
        let k1 = ((hi / df).floor() as usize).min(nfft / 2 - 1);
        let (mut ea, mut eb, mut cr, mut ci) = (0.0, 0.0, 0.0, 0.0);
        for k in k0..=k1 {
            let (pa, pb) = (a[k], b[k]);
            ea += pa.re * pa.re + pa.im * pa.im;
            eb += pb.re * pb.re + pb.im * pb.im;
            // 互谱 b·conj(a)
            cr += pb.re * pa.re + pb.im * pa.im;
            ci += pb.im * pa.re - pb.re * pa.im;
        }
        if ea <= 0.0 || eb <= 0.0 {
            continue;
        }
        let gain_db = 10.0 * (eb / ea).log10();
        let phase = ci.atan2(cr).to_degrees();
        let coh = ((cr * cr + ci * ci) / (ea * eb)).sqrt().clamp(0.0, 1.0);
        rows.push(ModelErrRow {
            center_hz: c,
            gain_err_db: gain_db,
            phase_err_deg: phase,
            coherence: coh,
        });
    }
    rows
}
