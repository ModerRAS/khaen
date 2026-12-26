//! 跨扬声器 HF 矩阵的因果时域 FIR 可行性研究原型。
//!
//! 该模块不是 ABI v3 生产解：现行 `HfSolution` 只表示逐输入对角 HF FIR。
//! 这里让每个上游内容输入 i < n_hf 驱动所有 n_hf 只高频扬声器，求有限抽头、
//! 因果（系数支撑严格在 0..hf_taps）的实数 FIR，再以同一 `TotalResponse` 口径
//! 计算统一目标与四频带指标。用于检验“跨扬声器 HF 矩阵在时域可达”这一研究问题；
//! 不约束共同 D_sys/逐路峰值/前振铃时间窗，不导出方案、不接 daemon/WebUI。

use anyhow::{bail, Result};

use crate::crossover::Crossover;
use crate::joint::{objective_from_total, Objective};
use crate::linalg::{Cx, Fft};
use crate::metrics::{evaluate_system, reference_position, BandMetrics};
use crate::model::{
    total_response, DualRateConfig, HfMode, HfSolution, LfSolution, PhaseMode, PlantSet,
    TargetCurve, TotalResponse, Weights,
};

/// 跨扬声器 HF 因果 FIR 原型参数。
#[derive(Clone, Debug)]
pub struct HfMatrixFirOptions {
    pub max_iterations: usize,
    pub tolerance: f64,
    pub regularization: f64,
    pub gain_penalty: f64,
    /// 平滑 L1 逐位置对数幅度偏差罚项权重（同 system_budget）。
    pub log_abs_weight: f64,
}

impl Default for HfMatrixFirOptions {
    fn default() -> Self {
        Self {
            max_iterations: 160,
            tolerance: 1e-4,
            regularization: 1e-9,
            gain_penalty: 8.0,
            log_abs_weight: 0.0,
        }
    }
}

/// 跨扬声器 HF 矩阵 FIR 原型结果。
#[derive(Clone, Debug)]
pub struct HfMatrixFirResult {
    /// `[输入 i < n_hf][HF 扬声器 s < n_hf][抽头 t < cfg.hf_taps]`。
    pub filters: Vec<Vec<Vec<f64>>>,
    /// 以矩阵 FIR 重构的总响应，仅供目标/指标评估。
    pub total: TotalResponse,
    pub objective: Objective,
    pub metrics: Vec<BandMetrics>,
    pub iterations: Vec<usize>,
    pub converged: Vec<bool>,
    pub max_gain_db_all: f64,
    pub max_gain_db_cap_band: f64,
}

struct MatrixLaneProblem<'a> {
    fft: &'a Fft,
    nfft: usize,
    taps: usize,
    freqs: &'a [f64],
    n_hf: usize,
    pw: &'a [f64],
    refp: usize,
    lf: Vec<Vec<Cx>>,
    a: Vec<Vec<Vec<Cx>>>,
    target: Vec<Cx>,
    w: &'a [f64],
    ws: &'a [f64],
    mu: f64,
    inv_norm: f64,
    log_abs_weight: f64,
    gain_penalty: f64,
    cap: f64,
    cap_band: (f64, f64),
    regularization: f64,
}

impl MatrixLaneProblem<'_> {
    fn evaluate(&self, x: &[Vec<f64>], need_grad: bool) -> (f64, Vec<Vec<f64>>) {
        let fs: Vec<Vec<Cx>> = x.iter().map(|xs| self.fft.rfft(xs)).collect();
        let bins = fs[0].len();
        let np = self.pw.len();
        let mut d = if need_grad {
            vec![vec![Cx::new(0.0, 0.0); bins]; self.n_hf]
        } else {
            Vec::new()
        };
        let mut cost = 0.0f64;
        let mut y = vec![Cx::new(0.0, 0.0); np];
        for k in 0..bins {
            let wk = self.w[k];
            let wsk = self.ws[k];
            let in_cap = self.freqs[k] >= self.cap_band.0 && self.freqs[k] <= self.cap_band.1;
            let mut any = wk != 0.0 || (wsk != 0.0 && self.mu != 0.0);
            for s in 0..self.n_hf {
                let mag = fs[s][k].norm();
                if in_cap && mag > self.cap {
                    let excess = mag / self.cap - 1.0;
                    cost += self.gain_penalty * excess * excess;
                    any = true;
                    if need_grad {
                        d[s][k] +=
                            fs[s][k].conj() * (self.gain_penalty * excess / (self.cap * mag));
                    }
                }
            }
            if !any {
                continue;
            }
            for p in 0..np {
                let mut v = self.lf[p][k];
                for s in 0..self.n_hf {
                    v += self.a[p][s][k] * fs[s][k];
                }
                y[p] = v;
            }
            let tmag = self.target[k].norm().max(1e-12);
            let mut mean = Cx::new(0.0, 0.0);
            let mut pw_sum = 0.0f64;
            for p in 0..np {
                mean += y[p] * self.pw[p];
                pw_sum += self.pw[p] * y[p].norm_sqr();
            }
            let rms = pw_sum.sqrt();
            let dm = rms - self.target[k].norm();
            let e_ref = y[self.refp] - self.target[k];
            let mut sp = 0.0f64;
            for p in 0..np {
                sp += self.pw[p] * (y[p] - mean).norm_sqr();
            }
            let mut log_abs_sum = 0.0f64;
            if self.log_abs_weight > 0.0 && wk > 0.0 {
                for p in 0..np {
                    let mag = y[p].norm().max(1e-12);
                    let l = (mag / tmag).ln();
                    log_abs_sum += self.pw[p] * (l * l + 1e-4).sqrt();
                }
            }
            cost += (wk * (dm * dm + e_ref.norm_sqr())
                + self.mu * wsk * sp
                + self.log_abs_weight * wk * log_abs_sum * (20.0 / 10.0f64.ln()))
                * self.inv_norm;
            if !need_grad {
                continue;
            }
            // 每个扬声器的判别式中除相位/空间均值和增益罚项外，形式与单标量核一致。
            for s in 0..self.n_hf {
                let mut dk = Cx::new(0.0, 0.0);
                if wk != 0.0 {
                    dk += e_ref.conj() * self.a[self.refp][s][k] * wk;
                    if rms > 1e-30 {
                        let mut s_amp = Cx::new(0.0, 0.0);
                        for p in 0..np {
                            s_amp += y[p].conj() * self.a[p][s][k] * self.pw[p];
                        }
                        dk += s_amp * (wk * dm / rms);
                    }
                }
                if wsk != 0.0 && self.mu != 0.0 {
                    let mut s_amp = Cx::new(0.0, 0.0);
                    let mut mean_a = Cx::new(0.0, 0.0);
                    for p in 0..np {
                        s_amp += y[p].conj() * self.a[p][s][k] * self.pw[p];
                        mean_a += self.a[p][s][k] * self.pw[p];
                    }
                    dk += (s_amp - mean.conj() * mean_a) * (wsk * self.mu);
                }
                if self.log_abs_weight > 0.0 && wk > 0.0 {
                    let db = 20.0 / 10.0f64.ln();
                    let alpha = self.log_abs_weight * wk * db;
                    for p in 0..np {
                        let mag = y[p].norm().max(1e-12);
                        let l = (mag / tmag).ln();
                        let smooth = (l * l + 1e-4).sqrt();
                        // 该罚项对实系数的导数在 2·Re(FFT(d)) 口径下系数为 1/2。
                        dk += y[p].conj()
                            * self.a[p][s][k]
                            * (0.5 * alpha * self.pw[p] * l / (smooth * mag * mag));
                    }
                }
                d[s][k] += dk * self.inv_norm;
            }
        }
        let x_sq: f64 = x.iter().flat_map(|xs| xs.iter()).map(|v| v * v).sum();
        cost += self.regularization * x_sq;
        if !need_grad {
            return (cost, Vec::new());
        }
        let mut g = vec![vec![0.0f64; self.taps]; self.n_hf];
        for s in 0..self.n_hf {
            let mut full = vec![Cx::new(0.0, 0.0); self.nfft];
            full[..bins].copy_from_slice(&d[s]);
            self.fft.forward(&mut full);
            for t in 0..self.taps {
                g[s][t] = 2.0 * full[t].re + 2.0 * self.regularization * x[s][t];
            }
        }
        (cost, g)
    }
}

fn optimize_lane(
    problem: &MatrixLaneProblem<'_>,
    x: &mut Vec<Vec<f64>>,
    options: &HfMatrixFirOptions,
) -> (usize, bool, f64) {
    let nf = x.len();
    let taps = x[0].len();
    let (mut cost, mut g) = problem.evaluate(x, true);
    let mut direction = g.clone();
    for s in 0..nf {
        for t in 0..taps {
            direction[s][t] = -g[s][t];
        }
    }
    let mut iter = 0usize;
    let mut converged = false;
    while iter < options.max_iterations {
        let gmax = g
            .iter()
            .flat_map(|r| r.iter())
            .fold(0.0f64, |m, v| m.max(v.abs()));
        if !gmax.is_finite() {
            break;
        }
        if gmax <= options.tolerance {
            converged = true;
            break;
        }
        let g2_old: f64 = g.iter().flat_map(|r| r.iter()).map(|v| v * v).sum();
        let mut gd: f64 = g
            .iter()
            .zip(&direction)
            .flat_map(|(a, b)| a.iter().zip(b).map(|(x, y)| x * y))
            .sum();
        if !gd.is_finite() || gd >= 0.0 {
            for s in 0..nf {
                for t in 0..taps {
                    direction[s][t] = -g[s][t];
                }
            }
            gd = g.iter().flat_map(|r| r.iter()).map(|v| -v * v).sum();
        }
        let mut alpha = 1.0f64;
        let mut accepted = false;
        let mut x_new = vec![vec![0.0f64; taps]; nf];
        for _ in 0..36 {
            for s in 0..nf {
                for t in 0..taps {
                    x_new[s][t] = x[s][t] + alpha * direction[s][t];
                }
            }
            let (trial_cost, _) = problem.evaluate(&x_new, false);
            if trial_cost.is_finite() && trial_cost <= cost + 1e-4 * alpha * gd {
                accepted = true;
                break;
            }
            alpha *= 0.5;
        }
        if !accepted {
            break;
        }
        *x = x_new;
        let (new_cost, new_g) = problem.evaluate(x, true);
        cost = new_cost;
        g = new_g;
        let g2: f64 = g.iter().flat_map(|r| r.iter()).map(|v| v * v).sum();
        let beta = if g2_old > 1e-30 {
            (g2 / g2_old).max(0.0)
        } else {
            0.0
        };
        for s in 0..nf {
            for t in 0..taps {
                direction[s][t] = -g[s][t] + beta * direction[s][t];
            }
        }
        iter += 1;
    }
    (iter, converged, cost)
}

/// 以调用方给出的对角 FIR 为起点，求跨扬声器 HF 矩阵的因果有限抽头原型。
///
/// 仅研究：不约束共同目标延迟/主峰/预响应，不保证统一 J 或质量门改善；
/// 返回完整指标供调用方独立判定，不能直接作为生产方案。
pub fn design_cross_speaker_hf_fir(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    weights: &Weights,
    lf: &LfSolution,
    initial_hf: &HfSolution,
    options: &HfMatrixFirOptions,
) -> Result<HfMatrixFirResult> {
    plants.validate(cfg)?;
    if initial_hf.mode != HfMode::Fir {
        bail!("跨扬声器 HF FIR 原型只接受 FIR 起点");
    }
    if options.max_iterations == 0 {
        bail!("max_iterations 必须 > 0");
    }
    if !options.tolerance.is_finite() || options.tolerance <= 0.0 {
        bail!("tolerance 必须为有限正数");
    }
    if !options.regularization.is_finite() || options.regularization < 0.0 {
        bail!("regularization 必须为有限非负数");
    }
    if !options.gain_penalty.is_finite() || options.gain_penalty < 0.0 {
        bail!("gain_penalty 必须为有限非负数");
    }
    if !options.log_abs_weight.is_finite() || options.log_abs_weight < 0.0 {
        bail!("log_abs_weight 必须为有限非负数");
    }
    let n_hf = plants.n_hf_speakers;
    if n_hf == 0 || n_hf > plants.n_inputs || n_hf > plants.n_speakers {
        bail!("n_hf 必须落在 1..=min(n_inputs,n_speakers)");
    }
    if initial_hf.fir.len() != n_hf {
        bail!("初始 HF FIR 路数 {} != n_hf={n_hf}", initial_hf.fir.len());
    }
    if !weights.hf_max_gain_db.is_finite() {
        bail!("hf_max_gain_db 必须有限");
    }
    let cap = 10f64.powf(weights.hf_max_gain_db / 20.0);
    if !cap.is_finite() || cap <= 0.0 {
        bail!("HF 增益上限非法");
    }
    let taps = cfg.hf_taps;
    let zero_hf = HfSolution {
        mode: HfMode::Fir,
        phase: PhaseMode::Mixed,
        fir: vec![vec![0.0; taps]; n_hf],
        peq: vec![Vec::new(); n_hf],
    };
    let base = total_response(plants, lf, &zero_hf, xover, cfg)?;
    let bins = cfg.bins();
    let np = plants.n_positions();
    let pw = plants.position_weights();
    let refp = reference_position(plants);
    let freqs = cfg.freqs();
    let t_all = target.complex(cfg);
    let mut norm = 0.0f64;
    for i in 0..plants.n_inputs {
        for k in 0..bins {
            let tk = if i < n_hf {
                t_all[k]
            } else {
                t_all[k] * base.c_lp[k]
            };
            norm += weights.joint_freq[k] * tk.norm_sqr();
        }
    }
    let inv_norm = 1.0 / norm.max(1e-30);
    let fft = Fft::new(cfg.nfft);
    let mut filters = vec![vec![vec![0.0f64; taps]; n_hf]; n_hf];
    for s in 0..n_hf {
        for (t, v) in initial_hf.fir[s].iter().take(taps).enumerate() {
            filters[s][s][t] = *v;
        }
    }
    let mut iterations = Vec::with_capacity(n_hf);
    let mut converged = Vec::with_capacity(n_hf);
    for i in 0..n_hf {
        let mut lf_i = vec![vec![Cx::new(0.0, 0.0); bins]; np];
        for p in 0..np {
            lf_i[p].copy_from_slice(&base.lf[p][i]);
        }
        let mut a = vec![vec![vec![Cx::new(0.0, 0.0); bins]; n_hf]; np];
        for p in 0..np {
            for s in 0..n_hf {
                for k in 0..bins {
                    a[p][s][k] = base.c_hp[k] * plants.positions[p].h[s][k];
                }
            }
        }
        let problem = MatrixLaneProblem {
            fft: &fft,
            nfft: cfg.nfft,
            taps,
            freqs: &freqs,
            n_hf,
            pw: &pw,
            refp,
            lf: lf_i,
            a,
            target: t_all.clone(),
            w: &weights.joint_freq,
            ws: &weights.joint_spatial_freq,
            mu: weights.joint_spatial_weight,
            inv_norm,
            log_abs_weight: options.log_abs_weight,
            gain_penalty: options.gain_penalty,
            cap,
            cap_band: weights.hf_cap_band,
            regularization: options.regularization,
        };
        let (it, conv, _c) = optimize_lane(&problem, &mut filters[i], options);
        iterations.push(it);
        converged.push(conv);
    }
    let mut total = base.clone();
    let mut max_all = 0.0f64;
    let mut max_cap = 0.0f64;
    let (c_lo, c_hi) = weights.hf_cap_band;
    for i in 0..n_hf {
        let mut fs = Vec::with_capacity(n_hf);
        for s in 0..n_hf {
            fs.push(fft.rfft(&filters[i][s]));
            for k in 0..bins {
                let db = 20.0 * fs[s][k].norm().max(1e-30).log10();
                if !db.is_finite() {
                    bail!("输入 {i} 扬声器 {s} bin {k} 增益非有限");
                }
                max_all = max_all.max(db);
                if freqs[k] >= c_lo && freqs[k] <= c_hi {
                    max_cap = max_cap.max(db);
                }
            }
        }
        for p in 0..np {
            for k in 0..bins {
                let mut hf = Cx::new(0.0, 0.0);
                for s in 0..n_hf {
                    hf += base.c_hp[k] * plants.positions[p].h[s][k] * fs[s][k];
                }
                total.hf[p][i][k] = hf;
                total.total[p][i][k] = total.lf[p][i][k] + hf;
            }
        }
    }
    let objective = objective_from_total(plants, cfg, target, weights, &total);
    if !objective.j_total.is_finite() {
        bail!("跨扬声器 HF FIR 目标非有限");
    }
    let metrics = evaluate_system(cfg, plants, &total, target);
    Ok(HfMatrixFirResult {
        filters,
        total,
        objective,
        metrics,
        iterations,
        converged,
        max_gain_db_all: max_all,
        max_gain_db_cap_band: max_cap,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matrix_gradient_matches_finite_difference() {
        let nfft = 256usize;
        let bins = nfft / 2 + 1;
        let taps = 8usize;
        let n_hf = 2usize;
        let np = 2usize;
        let fft = Fft::new(nfft);
        let freqs: Vec<f64> = (0..bins)
            .map(|k| 48000.0 * k as f64 / nfft as f64)
            .collect();
        let pw = vec![0.65, 0.35];
        let w: Vec<f64> = freqs.iter().map(|f| (f / 1000.0).exp().min(1.0)).collect();
        let ws: Vec<f64> = freqs.iter().map(|f| (f / 2500.0).min(1.0)).collect();
        let mut lf = vec![vec![Cx::new(0.0, 0.0); bins]; np];
        let mut a = vec![vec![vec![Cx::new(0.0, 0.0); bins]; n_hf]; np];
        let mut target = vec![Cx::new(0.0, 0.0); bins];
        for k in 0..bins {
            target[k] = Cx::from_polar(1.0, -0.001 * k as f64);
            for p in 0..np {
                lf[p][k] = Cx::new(0.11 * (p + 1) as f64, -0.07 * (p + 1) as f64);
                for s in 0..n_hf {
                    let r = 0.2 + 0.05 * (p + s) as f64;
                    a[p][s][k] = Cx::from_polar(r, 0.01 * (k as f64) * (p + s + 1) as f64);
                }
            }
        }
        let problem = MatrixLaneProblem {
            fft: &fft,
            nfft,
            taps,
            freqs: &freqs,
            n_hf,
            pw: &pw,
            refp: 0,
            lf,
            a,
            target,
            w: &w,
            ws: &ws,
            mu: 0.3,
            inv_norm: 2.5,
            log_abs_weight: 0.4,
            gain_penalty: 0.9,
            cap: 0.6,
            cap_band: (100.0, 20000.0),
            regularization: 1e-4,
        };
        let x: Vec<Vec<f64>> = (0..n_hf)
            .map(|s| {
                (0..taps)
                    .map(|t| 0.07 * ((s + 1) * (t + 2)) as f64 * (-1.0f64).powi((s + t) as i32))
                    .collect()
            })
            .collect();
        let (_, g) = problem.evaluate(&x, true);
        let eps = 1e-6;
        for s in 0..n_hf {
            for t in 0..taps {
                let mut xp = x.clone();
                let mut xm = x.clone();
                xp[s][t] += eps;
                xm[s][t] -= eps;
                let (cp, _) = problem.evaluate(&xp, false);
                let (cm, _) = problem.evaluate(&xm, false);
                let fd = (cp - cm) / (2.0 * eps);
                let analytic = g[s][t];
                let err = (fd - analytic).abs();
                let scale = fd.abs().max(analytic.abs()).max(1.0);
                assert!(
                    err / scale < 2e-4,
                    "s={s} t={t} fd={fd} an={analytic} rel={}",
                    err / scale
                );
            }
        }
    }
}
