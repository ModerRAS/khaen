use std::f64::consts::PI;

use crate::fft::Fft;

/// 带前视的逆滤波器设计。
///
/// 目标：让 g 与房间响应卷积后，在 delay 个采样处成为一个脉冲。
/// 做法：G(f) = H*(f) / (|H(f)|^2 + reg^2) 再乘 exp(-j2πf·delay/fs)，
/// 反变换后取前 len 个抽头。delay 是滤波器总延迟；
/// 真正用到的「未来」= delay 减去房间直达声在窗内的位置。
///
/// 返回 (g, 带内增益峰值 dB, 归一化用的中位增益)。
pub fn design_inverse(
    seg: &[f64],
    n: usize,
    delay: usize,
    len: usize,
    rel: f64,
    band: (f64, f64),
    fs: f64,
) -> (Vec<f64>, f64, f64) {
    let fft = Fft::new(n);
    let mut a = fft.forward_real(seg);

    let mut maxm = 0.0f64;
    for k in 0..n / 2 + 1 {
        let m = (a[k].0 * a[k].0 + a[k].1 * a[k].1).sqrt();
        if m > maxm {
            maxm = m;
        }
    }
    let reg = maxm * rel;

    for k in 0..=n / 2 {
        let (hr, hi) = a[k];
        let d = hr * hr + hi * hi + reg * reg;
        let gr = hr / d;
        let gi = -hi / d;
        let ang = -2.0 * PI * (k as f64) * (delay as f64) / (n as f64);
        let (c, s) = (ang.cos(), ang.sin());
        let v = (gr * c - gi * s, gr * s + gi * c);
        a[k] = v;
        if k > 0 && k < n / 2 {
            a[n - k] = (v.0, -v.1);
        }
    }
    a[0].1 = 0.0;
    a[n / 2].1 = 0.0;
    fft.inverse(&mut a);
    let mut g: Vec<f64> = a.iter().map(|v| v.0).collect();
    g.truncate(len);

    // 带内中位增益归一化：让中位 |G| = 1，输出电平与输入可比。
    let gf = fft.forward_real(&g);
    let mut mags: Vec<f64> = Vec::new();
    for k in 1..n / 2 {
        let f = k as f64 * fs / n as f64;
        if f >= band.0 && f <= band.1 {
            mags.push((gf[k].0 * gf[k].0 + gf[k].1 * gf[k].1).sqrt());
        }
    }
    mags.sort_by(|x, y| x.partial_cmp(y).unwrap());
    let med = if mags.is_empty() { 1.0 } else { mags[mags.len() / 2] };
    let peak = mags.iter().cloned().fold(0.0f64, f64::max);
    let peak_db = if med > 0.0 { 20.0 * (peak / med).log10() } else { 0.0 };
    if med > 0.0 {
        for v in g.iter_mut() {
            *v /= med;
        }
    }
    (g, peak_db, med)
}

/// 带增益上限、并归一化到「峰值增益 = 1（0 dB）」的逆滤波器（即只衰减、不提升）。
///
/// cap_db = 允许的最大增益（相对带内中位增益，dB）。f64::INFINITY 表示不限。
/// 归一化到峰值 1 之后，输出电平会整体下降 —— 衰减类指标是比值，不受影响。
pub fn design_inverse_capped(
    seg: &[f64],
    n: usize,
    delay: usize,
    len: usize,
    rel: f64,
    band: (f64, f64),
    fs: f64,
    cap_db: f64,
) -> (Vec<f64>, f64, f64) {
    let fft = Fft::new(n);
    let mut a = fft.forward_real(seg);
    let mut maxm = 0.0f64;
    for k in 0..n / 2 + 1 {
        let m = (a[k].0 * a[k].0 + a[k].1 * a[k].1).sqrt();
        if m > maxm { maxm = m; }
    }
    let reg = maxm * rel;
    for k in 0..=n / 2 {
        let (hr, hi) = a[k];
        let dd = hr * hr + hi * hi + reg * reg;
        let mut gr = hr / dd;
        let mut gi = -hi / dd;
        let ang = -2.0 * PI * (k as f64) * (delay as f64) / (n as f64);
        let (c, s) = (ang.cos(), ang.sin());
        let v = (gr * c - gi * s, gr * s + gi * c);
        gr = v.0; gi = v.1;
        a[k] = (gr, gi);
        if k > 0 && k < n / 2 { a[n - k] = (gr, -gi); }
    }
    a[0].1 = 0.0;
    a[n / 2].1 = 0.0;

    // 1) 带内中位增益
    let mut mags: Vec<f64> = Vec::new();
    for k in 1..n / 2 {
        let f = k as f64 * fs / n as f64;
        if f >= band.0 && f <= band.1 {
            mags.push((a[k].0 * a[k].0 + a[k].1 * a[k].1).sqrt());
        }
    }
    mags.sort_by(|x, y| x.partial_cmp(y).unwrap());
    let med = if mags.is_empty() { 1.0 } else { mags[mags.len() / 2] };
    let limit = med * 10.0f64.powf(cap_db / 20.0);

    // 2) 限幅（超过中位 cap_db 的部分削平），只作用于带内
    for k in 1..n / 2 {
        let f = k as f64 * fs / n as f64;
        if f >= band.0 && f <= band.1 {
            let m = (a[k].0 * a[k].0 + a[k].1 * a[k].1).sqrt();
            if m > limit && m > 0.0 {
                let sc = limit / m;
                let (r, i) = a[k];
                a[k] = (r * sc, i * sc);
                a[n - k] = (r * sc, -i * sc);
            }
        }
    }
    fft.inverse(&mut a);
    let mut g: Vec<f64> = a.iter().map(|v| v.0).collect();
    g.truncate(len);

    // 3) 归一化到「峰值增益 = 1」：只衰减不提升
    let gf = fft.forward_real(&g);
    let mut m2: Vec<f64> = Vec::new();
    for k in 1..n / 2 {
        let f = k as f64 * fs / n as f64;
        if f >= band.0 && f <= band.1 {
            m2.push((gf[k].0 * gf[k].0 + gf[k].1 * gf[k].1).sqrt());
        }
    }
    let peak = m2.iter().cloned().fold(0.0f64, f64::max);
    let peak_rel_db = if med > 0.0 && peak > 0.0 { 20.0 * (peak / med).log10() } else { 0.0 };
    if peak > 0.0 {
        for v in g.iter_mut() { *v /= peak; }
    }
    (g, peak_rel_db, med)
}
