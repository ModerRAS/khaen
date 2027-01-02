//! LR4（Linkwitz-Riley 4 阶）分频器：LP/HP 二阶 Butterworth 级联（a0 归一化 biquad）。
//!
//! 设计公式与 daemon/designer 的 LR4 一致：两级相同 2 阶 Butterworth（Q=1/√2）级联；
//! 在 fc 处每支路 −6 dB，LP+HP 为全通（幅度 1，相位随频率旋转）。

use std::f64::consts::PI;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

use crate::linalg::Cx;

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Biquad {
    pub b0: f64,
    pub b1: f64,
    pub b2: f64,
    pub a1: f64,
    pub a2: f64,
}

/// 数字 biquad 频响（z = e^{jω}，ω = 2π f / fs）。
pub fn biquad_response(bq: &Biquad, omega: f64) -> Cx {
    let z1 = Cx::from_polar(1.0, -omega);
    let z2 = z1 * z1;
    let num = Cx::new(bq.b0, 0.0) + z1 * bq.b1 + z2 * bq.b2;
    let den = Cx::new(1.0, 0.0) + z1 * bq.a1 + z2 * bq.a2;
    num / den
}

/// 2 阶 Butterworth（LP 或 HP），RBJ 双线性形式。
pub fn butterworth2(fc_hz: f64, fs: f64, highpass: bool) -> Biquad {
    let q = std::f64::consts::FRAC_1_SQRT_2;
    let w0 = 2.0 * PI * fc_hz / fs;
    let (cs, sn) = (w0.cos(), w0.sin());
    let alpha = sn / (2.0 * q);
    let a0 = 1.0 + alpha;
    let (b0, b1, b2) = if highpass {
        ((1.0 + cs) / 2.0, -(1.0 + cs), (1.0 + cs) / 2.0)
    } else {
        ((1.0 - cs) / 2.0, 1.0 - cs, (1.0 - cs) / 2.0)
    };
    Biquad {
        b0: b0 / a0,
        b1: b1 / a0,
        b2: b2 / a0,
        a1: -2.0 * cs / a0,
        a2: (1.0 - alpha) / a0,
    }
}

/// 二阶 peaking EQ（RBJ，最小相位）；用于 HF 的 PEQ 模式。
pub fn peaking_biquad(fc_hz: f64, q: f64, gain_db: f64, fs: f64) -> Biquad {
    let a = 10f64.powf(gain_db / 40.0);
    let w0 = 2.0 * PI * fc_hz / fs;
    let (cs, sn) = (w0.cos(), w0.sin());
    let alpha = sn / (2.0 * q.max(1e-6));
    let a0 = 1.0 + alpha / a;
    Biquad {
        b0: (1.0 + alpha * a) / a0,
        b1: (-2.0 * cs) / a0,
        b2: (1.0 - alpha * a) / a0,
        a1: (-2.0 * cs) / a0,
        a2: (1.0 - alpha / a) / a0,
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Crossover {
    pub fc_hz: f64,
    pub fs: f64,
    /// LR4 低通：两级相同 2 阶 Butterworth 低通。
    pub lp: [Biquad; 2],
    /// LR4 高通：两级相同 2 阶 Butterworth 高通。
    pub hp: [Biquad; 2],
}

impl Crossover {
    /// 校验分频器参数：采样率与期望一致、fc 有限且落在 (0, fs/2)、全部 biquad 系数有限。
    /// 仅针对模型输入合法性，不改变 LR4 设计公式或数值。
    pub fn validate(&self, expected_fs: f64) -> Result<()> {
        if !expected_fs.is_finite() || expected_fs <= 0.0 {
            bail!("期望采样率必须有限且 > 0，得到 {expected_fs}");
        }
        if !self.fs.is_finite() || (self.fs - expected_fs).abs() > 1e-9 {
            bail!("xover.fs={} 与 cfg.fs={} 不一致", self.fs, expected_fs);
        }
        if !self.fc_hz.is_finite() || self.fc_hz <= 0.0 || self.fc_hz >= expected_fs / 2.0 {
            bail!(
                "xover.fc_hz={} 必须为有限值且落在 (0, fs/2={}) 内",
                self.fc_hz,
                expected_fs / 2.0
            );
        }
        for (name, stages) in [("lp", &self.lp), ("hp", &self.hp)] {
            for (index, bq) in stages.iter().enumerate() {
                for (coef, value) in [
                    ("b0", bq.b0),
                    ("b1", bq.b1),
                    ("b2", bq.b2),
                    ("a1", bq.a1),
                    ("a2", bq.a2),
                ] {
                    if !value.is_finite() {
                        bail!("xover.{name}[{index}].{coef} 必须为有限值，得到 {value}");
                    }
                }
            }
        }
        Ok(())
    }

    pub fn lr4(fc_hz: f64, fs: f64) -> Self {
        let lp = butterworth2(fc_hz, fs, false);
        let hp = butterworth2(fc_hz, fs, true);
        Self {
            fc_hz,
            fs,
            lp: [lp, lp],
            hp: [hp, hp],
        }
    }

    /// 单频点复数响应 (C_LP, C_HP)。
    pub fn response_at(&self, f: f64) -> (Cx, Cx) {
        let w = 2.0 * PI * f / self.fs;
        let mut lp = Cx::new(1.0, 0.0);
        let mut hp = Cx::new(1.0, 0.0);
        for bq in &self.lp {
            lp *= biquad_response(bq, w);
        }
        for bq in &self.hp {
            hp *= biquad_response(bq, w);
        }
        (lp, hp)
    }

    pub fn responses(&self, freqs: &[f64]) -> (Vec<Cx>, Vec<Cx>) {
        let mut lp = Vec::with_capacity(freqs.len());
        let mut hp = Vec::with_capacity(freqs.len());
        for f in freqs {
            let (l, h) = self.response_at(*f);
            lp.push(l);
            hp.push(h);
        }
        (lp, hp)
    }

    /// 时域处理（DF2T，f64）；`highpass=false` 走 LP，true 走 HP。
    pub fn process(&self, x: &[f64], highpass: bool) -> Vec<f64> {
        let bqs = if highpass { &self.hp } else { &self.lp };
        let mut y = x.to_vec();
        for bq in bqs {
            let mut z1 = 0.0f64;
            let mut z2 = 0.0f64;
            let mut out = Vec::with_capacity(y.len());
            for &v in &y {
                let o = bq.b0 * v + z1;
                z1 = bq.b1 * v - bq.a1 * o + z2;
                z2 = bq.b2 * v - bq.a2 * o;
                out.push(o);
            }
            y = out;
        }
        y
    }

    /// 群延迟（ms）：LP、HP、LP+HP（全通）三条；f 必须单调递增且 >0。
    pub fn group_delay_ms(&self, freqs: &[f64]) -> (Vec<f64>, Vec<f64>, Vec<f64>) {
        let n = freqs.len();
        let mut ph_lp = Vec::with_capacity(n);
        let mut ph_hp = Vec::with_capacity(n);
        let mut ph_ap = Vec::with_capacity(n);
        for f in freqs {
            let (l, h) = self.response_at(*f);
            ph_lp.push(l.arg());
            ph_hp.push(h.arg());
            ph_ap.push((l + h).arg());
        }
        let unwrap = |p: &[f64]| -> Vec<f64> {
            let mut out = Vec::with_capacity(p.len());
            let mut acc = 0.0f64;
            let mut prev = 0.0f64;
            for (i, v) in p.iter().enumerate() {
                if i == 0 {
                    out.push(*v);
                    prev = *v;
                    continue;
                }
                let mut d = *v - prev;
                while d > PI {
                    d -= 2.0 * PI;
                }
                while d < -PI {
                    d += 2.0 * PI;
                }
                acc += d;
                out.push(acc);
                prev = *v;
            }
            out
        };
        let gd = |p: &[f64]| -> Vec<f64> {
            let u = unwrap(p);
            let mut out = vec![0.0f64; n];
            for k in 1..n.saturating_sub(1) {
                let df = freqs[k + 1] - freqs[k - 1];
                // φ 以弧度、f 以 Hz：GD 样本 = -(dφ/df)·fs/(2π)
                let dphi_df = (u[k + 1] - u[k - 1]) / df;
                out[k] = -dphi_df * self.fs / (2.0 * PI) / self.fs * 1e3;
            }
            out
        };
        (gd(&ph_lp), gd(&ph_hp), gd(&ph_ap))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_rejects_non_finite_or_out_of_range_crossover() {
        let good = Crossover::lr4(200.0, 48_000.0);
        good.validate(48_000.0).expect("合法 LR4 分频器通过校验");
        let mut bad_fc = good.clone();
        bad_fc.fc_hz = f64::NAN;
        assert!(bad_fc
            .validate(48_000.0)
            .expect_err("NaN fc 必须拒绝")
            .to_string()
            .contains("fc_hz"));
        let mut high_fc = good.clone();
        high_fc.fc_hz = 24_000.0;
        assert!(high_fc.validate(48_000.0).is_err());
        let mut wrong_fs = good.clone();
        wrong_fs.fs = 44_100.0;
        assert!(wrong_fs
            .validate(48_000.0)
            .expect_err("采样率不一致必须拒绝")
            .to_string()
            .contains("不一致"));
        let mut bad_coef = good.clone();
        bad_coef.lp[0].b0 = f64::INFINITY;
        assert!(bad_coef
            .validate(48_000.0)
            .expect_err("Inf biquad 必须拒绝")
            .to_string()
            .contains("lp[0].b0"));
        let mut nan_coef = good.clone();
        nan_coef.hp[1].a2 = f64::NAN;
        assert!(nan_coef
            .validate(48_000.0)
            .expect_err("NaN biquad 必须拒绝")
            .to_string()
            .contains("hp[1].a2"));
    }

    #[test]
    fn lr4_magnitude_phase_and_allpass_sum() {
        let x = Crossover::lr4(200.0, 48_000.0);
        let f = 200.0;
        let (lp, hp) = x.response_at(f);
        assert!(
            (lp.norm() - 0.5).abs() < 1e-6,
            "LP at fc = -6 dB, got {}",
            lp.norm()
        );
        assert!(
            (hp.norm() - 0.5).abs() < 1e-6,
            "HP at fc = -6 dB, got {}",
            hp.norm()
        );
        // fc 处 LP = HP = -0.5（同相），和为 -1（全通，幅度 1）
        assert!((lp.re + 0.5).abs() < 1e-6 && lp.im.abs() < 1e-6);
        assert!((hp.re + 0.5).abs() < 1e-6 && hp.im.abs() < 1e-6);
        for &f in &[
            20.0, 45.0, 100.0, 150.0, 250.0, 500.0, 1000.0, 5000.0, 15000.0,
        ] {
            let (l, h) = x.response_at(f);
            let sum = l + h;
            assert!(
                (sum.norm() - 1.0).abs() < 1e-9,
                "|LP+HP| at {f} Hz = {}",
                sum.norm()
            );
        }
        // 低频：LP≈1，HP 衰减（24 dB/oct 远处）
        let (l20, h20) = x.response_at(20.0);
        assert!(l20.norm() > 0.999);
        assert!(h20.norm() < 0.01);
        // 高频：HP≈1，LP 衰减
        let (l5k, h5k) = x.response_at(5000.0);
        assert!(h5k.norm() > 0.99);
        assert!(l5k.norm() < 0.01);
        // 1.5 kHz（3 kHz 域 Nyquist）处 LP 抗混叠能力：<= -45 dB
        let (l15, _) = x.response_at(1500.0);
        assert!(
            20.0 * l15.norm().log10() < -45.0,
            "LP@1500Hz = {} dB",
            20.0 * l15.norm().log10()
        );
    }

    #[test]
    fn time_domain_sum_is_allpass_like_frequency_domain() {
        let x = Crossover::lr4(200.0, 48_000.0);
        let n = 4096usize;
        let mut imp = vec![0.0f64; n];
        imp[0] = 1.0;
        let lp = x.process(&imp, false);
        let hp = x.process(&imp, true);
        let sum: Vec<f64> = lp.iter().zip(hp.iter()).map(|(a, b)| a + b).collect();
        // 与频域 C_LP+C_HP 的 IFFT 对照（同一 biquad 定义）
        let fft = crate::linalg::Fft::new(n);
        let freqs: Vec<f64> = (0..=n / 2)
            .map(|k| k as f64 * 48_000.0 / n as f64)
            .collect();
        let (c_lp, c_hp) = x.responses(&freqs);
        let sum_spec: Vec<Cx> = c_lp.iter().zip(c_hp.iter()).map(|(a, b)| *a + *b).collect();
        let ref_imp = fft.irfft(&sum_spec);
        for i in 0..512 {
            assert!(
                (sum[i] - ref_imp[i]).abs() < 1e-9,
                "impulse {i}: {} vs {}",
                sum[i],
                ref_imp[i]
            );
        }
        // 群延迟（全通）在 200 Hz 附近有限且为正；LP 在 50–100 Hz 约 2–3 ms
        let f: Vec<f64> = (1..=2000).map(|k| k as f64 * 10.0).collect();
        let (g_lp, _g_hp, g_ap) = x.group_delay_ms(&f);
        let at = |v: &[f64], hz: f64| v[((hz / 10.0).round() as usize).saturating_sub(1)];
        let lp100 = at(&g_lp, 100.0);
        assert!((1.5..4.0).contains(&lp100), "LR4 LP GD @100Hz = {lp100} ms");
        let ap200 = at(&g_ap, 200.0);
        assert!(
            ap200 > 0.0 && ap200 < 10.0,
            "allpass GD @200Hz = {ap200} ms"
        );
    }

    #[test]
    fn peaking_biquad_hits_gain_at_center() {
        let bq = peaking_biquad(3000.0, 2.0, 6.0, 48_000.0);
        let h = biquad_response(&bq, 2.0 * PI * 3000.0 / 48_000.0);
        assert!(
            (20.0 * h.norm().log10() - 6.0).abs() < 0.05,
            "gain at fc = {} dB",
            20.0 * h.norm().log10()
        );
    }
}
