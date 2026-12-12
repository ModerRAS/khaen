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
    let n_frames = if x.len() > WIN { (x.len() - WIN) / HOP + 1 } else { 0 };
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
    let dbspl = |e: f64| 10.0 * (e.max(1e-30)).log10() - 20.0 * (WIN as f64).log10() + 112.2 - 0.011;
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
            t20_ms: if t20.is_empty() { f64::NAN } else { t20[t20.len() / 2] },
            level_spl: level_med,
            peak_spl: if peaks.is_empty() { f64::NAN } else { peaks[peaks.len() / 2] },
        });
    }
    rows
}
