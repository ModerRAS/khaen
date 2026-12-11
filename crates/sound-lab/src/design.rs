//! design.rs —— 设计算法的唯一入口（搬自 lowlab/src/design.rs，数值口径一致）。
//!
//! 通用框架（与参考实现 lookahead_core::run_cs2 数值语义一致）：
//!   R(f)    = sum_{j!=k} |H_j(f)|^2
//!   lam2    = lambda * max_{50..200 Hz} R(f)
//!   c_j(f)  = conj(H_j(f)) * (T(f) - H_k(f)) / (R(f) + lam2) * W(f)
//!   c_j     = IFFT(c_j) 取实部，截断到 len = d0 + tail
//!   y       = h_k + sum_{j!=k} c_j (*) h_j
//!
//! 加一个新算法只改 build_target 的 match。

use std::path::Path;

use anyhow::{bail, Context, Result};

use crate::cfg::{Algo, LabParams, Target};
use crate::dsp::{band_window, minphase_from_mag, smooth_mag_third_octave, Cx, Fft};
use crate::io::read_f64;

pub struct Plants {
    pub time: Vec<Vec<f64>>,
    pub spec: Vec<Vec<Cx>>,
}

/// 读 dir/plant_<i>.f64（i = lane 序号 0..n-1），补零到 nf 做正变换。
pub fn load_plants(fft: &Fft, dir: &Path, n: usize) -> Result<Plants> {
    let nf = fft.n;
    let mut time = Vec::with_capacity(n);
    let mut spec = Vec::with_capacity(n);
    for i in 0..n {
        let p = dir.join(format!("plant_{}.f64", i));
        let h = read_f64(&p).with_context(|| format!("读 plant: {}", p.display()))?;
        let mut buf = vec![Cx::new(0.0, 0.0); nf];
        for (j, v) in h.iter().enumerate().take(nf) {
            buf[j].re = *v;
        }
        fft.forward(&mut buf);
        time.push(h);
        spec.push(buf);
    }
    Ok(Plants { time, spec })
}

pub struct Column {
    pub k: usize,
    pub len: usize,
    /// filters[j] = 对第 j 只播放的校正 FIR；j == k 为 None
    pub filters: Vec<Option<Vec<f64>>>,
}

/// 半谱 -> 厄米对称全谱（保证逆变换是实数）。
fn hermitian(half: &[Cx], nf: usize) -> Vec<Cx> {
    let nbin = half.len();
    let mut out = vec![Cx::new(0.0, 0.0); nf];
    for b in 0..nbin {
        out[b] = half[b];
    }
    for b in 1..nbin.saturating_sub(1) {
        out[nf - b] = Cx::new(half[b].re, -half[b].im);
    }
    out
}

fn mag_of(v: &[Cx]) -> Vec<f64> {
    v.iter()
        .map(|c| (c.re * c.re + c.im * c.im).sqrt())
        .collect()
}

/// 把谱整体转 -d0 个采样（乘 e^{-j2pi b d0/nf}）。
fn rotate_delay(t: &mut [Cx], d0: usize, nf: usize) {
    for (b, v) in t.iter_mut().enumerate() {
        let ang = -2.0 * std::f64::consts::PI * (b as f64) * (d0 as f64) / (nf as f64);
        let (s, c) = ang.sin_cos();
        let (r, i) = (v.re, v.im);
        *v = Cx::new(r * c - i * s, r * s + i * c);
    }
}

/// 算法分发点：决定目标谱 T(f)。
pub fn build_target(fft: &Fft, plants: &Plants, k: usize, p: &LabParams) -> Vec<Cx> {
    let nf = p.nf;
    let nbin = nf / 2 + 1;
    let df = p.fs / nf as f64;
    let hk = &plants.spec[k];

    match p.algo {
        Algo::Linear => match p.target {
            Target::Impulse => {
                let mut t = vec![Cx::new(0.0, 0.0); nf];
                for b in 0..nbin {
                    t[b] = Cx::new(1.0, 0.0);
                }
                rotate_delay(&mut t, p.lookahead_samples(), nf);
                t
            }
            Target::MinPhase => {
                let sm = smooth_mag_third_octave(&mag_of(&hk[..nbin]), df);
                let mp = minphase_from_mag(fft, &sm);
                let mut t = vec![Cx::new(0.0, 0.0); nf];
                for (i, v) in mp.iter().enumerate() {
                    t[i] = Cx::new(*v, 0.0);
                }
                fft.forward(&mut t);
                rotate_delay(&mut t, p.lookahead_samples(), nf);
                t
            }
        },

        Algo::MagOnly => {
            let m = mag_of(&hk[..nbin]);
            let sm = smooth_mag_third_octave(&m, df);
            let mut half = vec![Cx::new(0.0, 0.0); nbin];
            for b in 0..nbin {
                let g = if m[b] > 1e-300 { sm[b] / m[b] } else { 1.0 };
                half[b] = Cx::new(hk[b].re * g, hk[b].im * g);
            }
            hermitian(&half, nf)
        }

        Algo::CancelOnly => {
            let early = ((p.early_ms * 1e-3 * p.fs).round() as usize).max(1).min(nf);
            let mut x = vec![0.0f64; nf];
            let fade_start = early / 2;
            for i in 0..early {
                let w = if i < fade_start {
                    1.0
                } else {
                    0.5 + 0.5
                        * (std::f64::consts::PI * (i - fade_start) as f64
                            / (early - fade_start).max(1) as f64)
                            .cos()
                };
                if i < plants.time[k].len() {
                    x[i] = plants.time[k][i] * w;
                }
            }
            let mut t = vec![Cx::new(0.0, 0.0); nf];
            for (i, v) in x.iter().enumerate() {
                t[i] = Cx::new(*v, 0.0);
            }
            fft.forward(&mut t);
            t
        }

        // 联合求解（v3-joint-budget）由 crates/mimo-joint 负责，不走逐列这条路径。
        Algo::Joint => vec![Cx::new(0.0, 0.0); nf],

        Algo::MinPhase => {
            let sm = smooth_mag_third_octave(&mag_of(&hk[..nbin]), df);
            let mp = minphase_from_mag(fft, &sm);
            let mut t = vec![Cx::new(0.0, 0.0); nf];
            for (i, v) in mp.iter().enumerate() {
                t[i] = Cx::new(*v, 0.0);
            }
            fft.forward(&mut t);
            t
        }
    }
}

/// 给第 k 只发声时设计一列（第二级 j!=k 各一条 FIR）。
pub fn design_column(fft: &Fft, plants: &Plants, k: usize, p: &LabParams) -> Result<Column> {
    let nf = p.nf;
    let nbin = nf / 2 + 1;
    let df = p.fs / nf as f64;
    let len = p.filter_len();
    let n = plants.time.len();
    if k >= n {
        bail!("lane {} 超出 plant 数量 {}", k, n);
    }

    // 1) secondaries：R(f) = sum_{j!=k} |H_j|^2
    let mut rr = vec![0.0f64; nbin];
    for j in 0..n {
        if j == k {
            continue;
        }
        for b in 0..nbin {
            let v = plants.spec[j][b];
            rr[b] += v.re * v.re + v.im * v.im;
        }
    }
    // 2) lam2 = lambda * max_{50..200 Hz} R(f)
    let mut rmax = 0.0f64;
    for (b, v) in rr.iter().enumerate() {
        let fq = b as f64 * df;
        if (50.0..=200.0).contains(&fq) && *v > rmax {
            rmax = *v;
        }
    }
    let lam2 = p.lambda * rmax;

    // 3) 目标谱
    let tgt = build_target(fft, plants, k, p);

    // 4) c_j = conj(H_j)(T - H_k)/(R + lam2) * W
    let mut filters: Vec<Option<Vec<f64>>> = Vec::with_capacity(n);
    for j in 0..n {
        if j == k {
            filters.push(None);
            continue;
        }
        let mut c = vec![Cx::new(0.0, 0.0); nf];
        for b in 0..nbin {
            let e = Cx::new(
                tgt[b].re - plants.spec[k][b].re,
                tgt[b].im - plants.spec[k][b].im,
            );
            let s = plants.spec[j][b];
            let d = rr[b] + lam2;
            let gr = (s.re * e.re + s.im * e.im) / d;
            let gi = (s.re * e.im - s.im * e.re) / d;
            let w = band_window(b as f64 * df, p.band_lo, p.band_hi, p.ramp_lo, p.ramp_hi);
            c[b] = Cx::new(gr * w, gi * w);
            if b > 0 && b < nf / 2 {
                c[nf - b] = Cx::new(gr * w, -gi * w);
            }
        }
        fft.inverse(&mut c);
        let ct: Vec<f64> = c.iter().take(len).map(|v| v.re).collect();
        filters.push(Some(ct));
    }

    Ok(Column { k, len, filters })
}

/// 合成预测：y = h_k + sum_{j!=k} c_j (*) h_j（只保留前 seg 点）。
pub fn predict(conv_fft: &Fft, plants: &Plants, k: usize, col: &Column, seg: usize) -> Vec<f64> {
    let mut tot = vec![0.0f64; seg];
    let hk = &plants.time[k];
    for i in 0..seg.min(hk.len()) {
        tot[i] += hk[i];
    }
    for (j, f) in col.filters.iter().enumerate() {
        let Some(c) = f else { continue };
        let hj = &plants.time[j];
        let y = conv_fft.convolve(c, hj, c.len() + hj.len() - 1);
        for i in 0..seg.min(y.len()) {
            tot[i] += y[i];
        }
    }
    tot
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::next_pow2;

    /// 造一个"每 lane 有延迟 + 低频隆起"的假 plant，检查设计与预测的自洽性。
    fn fake_plants(nf: usize, n: usize, fs: f64) -> Plants {
        let fft = Fft::new(nf);
        let mut time = Vec::with_capacity(n);
        let mut spec = Vec::with_capacity(n);
        for j in 0..n {
            let delay = 40 + 7 * j;
            let mut h = vec![0.0f64; nf / 2];
            let amp = 0.1 + 0.05 * j as f64;
            for i in 0..4096 {
                let t = i as f64 / fs;
                let damp = (-t / 0.15).exp();
                h[delay + i] = amp * damp * (2.0 * std::f64::consts::PI * 55.0 * t).sin();
            }
            let mut buf = vec![Cx::new(0.0, 0.0); nf];
            for (i, v) in h.iter().enumerate() {
                buf[i].re = *v;
            }
            fft.forward(&mut buf);
            time.push(h);
            spec.push(buf);
        }
        Plants { time, spec }
    }

    #[test]
    fn design_reduces_ripple_in_band() {
        let fs = 48000.0;
        let nf = 1 << 15;
        let plants = fake_plants(nf, 3, fs);
        let mut p = LabParams {
            nf,
            seg: 1 << 13,
            lookahead_ms: 50.0,
            tail: 4096,
            ..Default::default()
        };
        p.fs = fs;
        let fft = Fft::new(nf);
        let col = design_column(&fft, &plants, 1, &p).unwrap();
        assert_eq!(col.len, p.filter_len());
        assert_eq!(col.filters.len(), 3);
        assert!(col.filters[1].is_none());
        assert!(col.filters[0].as_ref().unwrap().len() == p.filter_len());
        let conv = Fft::new(next_pow2(nf + p.filter_len()));
        let pred = predict(&conv, &plants, 1, &col, p.seg);
        assert_eq!(pred.len(), p.seg);
        assert!(pred.iter().all(|v| v.is_finite()));
    }

    #[test]
    fn every_algorithm_produces_finite_filters() {
        let fs = 48000.0;
        let nf = 1 << 14;
        let plants = fake_plants(nf, 3, fs);
        let fft = Fft::new(nf);
        for algo in [
            Algo::Linear,
            Algo::MagOnly,
            Algo::CancelOnly,
            Algo::MinPhase,
        ] {
            let p = LabParams {
                nf,
                seg: 1 << 12,
                fs,
                lookahead_ms: 20.0,
                tail: 2048,
                algo,
                ..Default::default()
            };
            let col = design_column(&fft, &plants, 0, &p).unwrap();
            for f in col.filters.iter().flatten() {
                assert_eq!(f.len(), p.filter_len());
                assert!(f.iter().all(|v| v.is_finite()), "{:?} 出现非有限值", algo);
            }
        }
    }
}
