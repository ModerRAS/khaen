//! 系统级多位置复数频域预算 HF FIR 优化器。
//!
//! 与逐 lane 幅度/参考位设计不同，本模块把固定 LF 解之后的整套系统残差
//! `Y[p,i,k] = LF[p,i,k] + C_HP[k]·H[p,i,k]·W_HF[i,k]` 直接写入统一目标：
//! 多位置加权 RMS 幅度、参考位复误差与跨位置复方差共同决定每个 HF FIR。
//! 每个 HF FIR 仍遵守同一抽头长度与共同系统总延迟 D_sys：逐 lane 声明 FIR 主峰
//! `D_lane = D_sys − 该 lane 支路（C_HP·H）IR 峰`，保护窗
//! `[0, D_lane-pre_window_samples)` 的系数严格为零。候选回代 `total_response` 并用
//! `objective_from_total` 复核，只有统一 J 严格下降且所有主峰等于各自 D_lane 才替换。
//!
//! 边界：这是固定 LF 解下的系统级 HF 块优化，不是 LF/HF 全局最优证明，
//! 也不把内部质量门当成 Dirac 合格。

use anyhow::{bail, Result};
use serde::Serialize;

use crate::crossover::Crossover;
use crate::joint::{objective_from_total, JointOptions, Objective};
use crate::linalg::{Cx, Fft};
use crate::metrics::reference_position;
use crate::model::{
    total_response, DualRateConfig, HfMode, HfSolution, LfSolution, PlantSet, TargetCurve,
    TotalResponse, Weights,
};

/// 统一目标之外的辅助诊断：全部位置等权（不采用声学位置权重）、按统一频权重归一化的相对幅度对数平方和。
/// `log_mag_weight=0` 时返回 0；用于让求解器同时压低平均绝对幅度偏差，不改变 `Objective`。
/// 注意：`metrics::BandMetrics` 的逐位置幅度偏差仍按声学位置权重统计，二者仅共享量纲目标。
pub fn system_log_magnitude_penalty(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    target: &TargetCurve,
    weights: &Weights,
    total: &TotalResponse,
    log_mag_weight: f64,
) -> f64 {
    if !log_mag_weight.is_finite() || log_mag_weight <= 0.0 {
        return 0.0;
    }
    let bins = total.freqs.len();
    if bins == 0 || total.total.is_empty() {
        return 0.0;
    }
    let t_all = target.complex(cfg);
    let n_hf = plants.n_hf_speakers;
    let n_i = plants.n_inputs.min(total.total[0].len());
    let n_p = plants.n_positions().min(total.total.len());
    let mut norm = 0.0f64;
    for k in 0..bins {
        let w = weights.joint_freq[k];
        let t_pow = t_all[k].norm_sqr();
        for i in 0..n_i {
            let target_pow = if i < n_hf {
                t_pow
            } else {
                t_pow * total.c_lp[k].norm_sqr()
            };
            norm += w * target_pow;
        }
    }
    let inv_norm = 1.0 / norm.max(1e-30);
    let mut sum = 0.0f64;
    for k in 0..bins {
        let w = weights.joint_freq[k];
        if w <= 0.0 {
            continue;
        }
        for i in 0..n_i {
            let target_c = if i < n_hf {
                t_all[k]
            } else {
                t_all[k] * total.c_lp[k]
            };
            let tmag = target_c.norm().max(1e-12);
            let mut per = 0.0f64;
            for p in 0..n_p {
                let ymag = total.total[p][i][k].norm().max(1e-12);
                let l = (ymag / tmag).ln();
                // 辅助罚项把全部座位等权看待，避免只为参考位压低平均误差；显示指标仍按声学权重。
                per += l * l / n_p.max(1) as f64;
            }
            sum += w * per;
        }
    }
    log_mag_weight * inv_norm * sum
}

/// 系统级 HF 优化参数。
#[derive(Clone, Debug, Serialize)]
pub struct SystemHfOptions {
    /// 最大非线性共轭梯度迭代数（逐 lane）。
    pub max_iterations: usize,
    /// 梯度最大分量的收敛门限（归一化目标，内部数值）。
    pub tolerance: f64,
    /// 时域系数平方正则权重（相对于归一化统一目标）。
    pub regularization: f64,
    /// 超过 `weights.hf_max_gain_db` 时的软约束惩罚权重。
    pub gain_penalty: f64,
    /// 各 lane 声明 FIR 主峰之前允许保留的峰前时间窗（48 kHz samples）；更早系数严格为零。
    /// 默认 96 samples 对应主扬声器 2 ms 的 Dirac 前振铃时间窗；不是总延迟档位。
    pub pre_window_samples: usize,
    /// 可选：多位置相对目标幅度对数误差（ln(|Y|/|T|)）平方的附加权重，用于直接压低
    /// 系统级平均绝对幅度偏差。0.0 保持原统一 J；>0 仍以统一 J 为主并同时优化该诊断量。
    pub log_mag_weight: f64,
    /// 逐位置幅度一致性（离散度）罚项权重：压低各位置 |Y| 相对 |T| 的平方偏差，
    /// 避免只约束功率平均幅度时不同位置正负偏差互相抵消。0 保持旧行为。
    pub mag_dispersion_weight: f64,
    /// 可选：按声学位置权重统计的逐位置平均绝对 dB 幅度偏差（平滑 L1）罚项权重。
    /// 这与系统质量门的 `mag_mean_abs_dev_db` 同口径；0.0 保持旧行为。
    pub log_abs_weight: f64,
    /// 可选：逐输入/逐座位相对目标相位的 RMS 误差平方（度²）直接罚项权重。
    /// 每个频点用加权相位差平方，梯度从相位残差解析求得；不是幅度罚项或单纯选择门。
    /// 0.0 保持旧行为；正值改变真实FIR优化目标，非Dirac/实测合格保证。
    pub phase_rms_weight: f64,
    /// 可选：直接压制逐输入、逐座位时域总输出在 `target_delay - pre_window_samples`
    /// 之前的平方和（真实波形预响应，而非频率域替代量）。值只作为权重，0.0 保持旧行为。
    /// 仅改变研究优化器的可微罚项，不把内部权重当作用户阈值或声学合格门。
    pub pre_response_weight: f64,
    /// 可选：同一前窗早期波形样本的平滑四次矩罚项权重，`Σ pw·Σ y[n]^4`；
    /// 相比平方能量更重视高峰值样本，是 L∞ 峰值的可微代理，不是硬峰值门或 Dirac 认证。
    pub pre_response_quartic_weight: f64,
    /// 可选：仅作用于二次时域能量项的逐座位乘数，长度须等于位置数且至少一项>0；
    /// 空 vec 等价全1。用于针对回退座位施加定向能量约束，不改变频率权重或四次项的位置权重。
    /// 乘数0表示该座不参与二次项（仍受全局四次项约束），并非关闭其频率/声学评价。
    pub pre_response_quadratic_seat_weights: Vec<f64>,
    /// 可选：逐座峰前能量比（`max_pre_energy_db = 10log10(E_pre/E_tot)`，与审计同口径）相对
    /// `pre_response_ratio_target_db` 的正超出量平方罚项权重；直接惩罚归一化比值而非绝对峰前能量。
    /// 与二次时域项共用 `pre_response_quadratic_seat_weights` 座位掩码与 `pre_response_cut`；
    /// 0.0 保持旧行为，正值只改研究优化目标（非用户门槛/Dirac 认证）。
    pub pre_response_ratio_weight: f64,
    /// 启用 `pre_response_ratio_weight > 0` 时的逐座比值目标（dB，长度须等于位置数且全部有限）；
    /// 通常取参考基线审计的逐座 `max_pre_energy_db`，使仅高于参考的座位受罚，低于目标不再拉低。
    pub pre_response_ratio_target_db: Vec<f64>,
    /// 可选：仅作用于峰前能量比罚项的逐座位乘数；空 vec 沿用 `pre_response_quadratic_seat_weights`
    /// （旧行为）；非空时长度须等于位置数、有限非负且至少一项 > 0。用于让比值目标可独立施加到
    /// 未被定向二次掩码覆盖的座位，不改频率权重、二次项掩码或声学评价。
    pub pre_response_ratio_seat_weights: Vec<f64>,
    /// 可选：计算逐座比值目标时叠加的 dB 偏移（仅 ratio_weight>0 生效；空保持参考审计原值，
    /// 单元素广播到全部座位，否则长度须等于审计座位数逐座指定；负值把目标收紧，要求座位
    /// 比参考基线再低若干 dB）；全部须有限，非用户门槛或 Dirac 认证。
    pub pre_response_ratio_target_shift_db: Vec<f64>,
}

impl Default for SystemHfOptions {
    fn default() -> Self {
        Self {
            max_iterations: 160,
            tolerance: 1e-5,
            regularization: 1e-9,
            gain_penalty: 8.0,
            pre_window_samples: 96,
            log_mag_weight: 0.0,
            mag_dispersion_weight: 0.0,
            log_abs_weight: 0.0,
            phase_rms_weight: 0.0,
            pre_response_weight: 0.0,
            pre_response_quartic_weight: 0.0,
            pre_response_quadratic_seat_weights: Vec::new(),
            pre_response_ratio_weight: 0.0,
            pre_response_ratio_target_db: Vec::new(),
            pre_response_ratio_seat_weights: Vec::new(),
            pre_response_ratio_target_shift_db: Vec::new(),
        }
    }
}

/// 系统级 HF 优化结果。
#[derive(Clone, Debug)]
pub struct SystemHfOptimization {
    /// 被接受的 HF FIR（严格改善且主峰锚定时为新解，否则原样回退）。
    pub solution: HfSolution,
    /// 返回 HF 回代后的完整系统响应。
    pub total: TotalResponse,
    /// 返回 HF 的统一目标。
    pub objective: Objective,
    /// 逐 lane 声明的 HF FIR 主峰 index（`D − 支路 IR 峰`）。
    pub lane_anchors: Vec<usize>,
    /// 未被锚点/保护窗投影的初始 HF 统一目标（仅诊断；不是可行基线）。
    pub before: Objective,
    /// 初始 HF 经共同 D 锚点、2ms 等调用方保护窗投影后的可行基线统一目标；
    /// 优化候选只与此基线比较，避免把单纯删除峰前能量误算为算法收益。
    pub feasible_before: Objective,
    /// 返回 HF 相对可行基线是否严格改善。
    pub improved: bool,
    /// 各 HF lane 实际迭代数。
    pub lane_iterations: Vec<usize>,
    /// 各 HF lane 是否达到梯度门限。
    pub lane_converged: Vec<bool>,
    /// 候选解（接受前）的统一目标，用于判断未接受时距基线多远。
    pub candidate_objective: Option<Objective>,
    /// 候选解（接受前）的各 HF FIR 实际主峰 index。
    pub candidate_peak_indices: Vec<usize>,
    /// 候选解的所有 HF lane 主峰是否都精确等于各自声明 `lane_anchors[i]`。
    pub candidate_anchored: bool,
    /// 返回 HF FIR 在整个设计网格上的最大幅度增益（dB）。
    pub max_gain_db: f64,
}

struct LaneProblem<'a> {
    fft: &'a Fft,
    nfft: usize,
    taps: usize,
    support_start: usize,
    freqs: &'a [f64],
    lf: Vec<Vec<Cx>>,
    a: Vec<Vec<Cx>>,
    pw: &'a [f64],
    target: &'a [Cx],
    w: &'a [f64],
    ws: &'a [f64],
    mu: f64,
    inv_norm: f64,
    regularization: f64,
    gain_penalty: f64,
    cap: f64,
    cap_band: (f64, f64),
    refp: usize,
    log_mag_weight: f64,
    mag_dispersion_weight: f64,
    log_abs_weight: f64,
    phase_rms_weight: f64,
    pre_response_weight: f64,
    pre_response_quartic_weight: f64,
    quadratic_position_weights: Vec<f64>,
    ratio_position_weights: Vec<f64>,
    pre_response_ratio_weight: f64,
    pre_response_ratio_target_db: Vec<f64>,
    pre_response_cut: usize,
}

impl LaneProblem<'_> {
    fn evaluate(&self, x: &[f64], need_grad: bool) -> (f64, Vec<f64>) {
        let f = self.fft.rfft(x);
        let bins = f.len();
        let np = self.pw.len();
        let mut cost = 0.0f64;
        let mut d = if need_grad {
            vec![Cx::new(0.0, 0.0); bins]
        } else {
            Vec::new()
        };
        let mut y = vec![Cx::new(0.0, 0.0); np];
        let needs_pre_response = self.pre_response_weight > 0.0
            || self.pre_response_quartic_weight > 0.0
            || self.pre_response_ratio_weight > 0.0;
        // 时域罚项必须使用整个频谱重建的波形；这里保留每个 bin 的 y_p[k]，
        // 不能沿用仅服务频域循环、最后只剩 Nyquist 值的临时 y[p]。
        let mut y_by_bin = if needs_pre_response {
            vec![vec![Cx::new(0.0, 0.0); bins]; np]
        } else {
            Vec::new()
        };
        for k in 0..bins {
            let wk = self.w[k];
            let wsk = self.ws[k];
            let in_cap = self.freqs[k] >= self.cap_band.0 && self.freqs[k] <= self.cap_band.1;
            let fk = f[k];
            let gain_excess = if in_cap {
                let mag = fk.norm();
                if mag > self.cap {
                    mag / self.cap - 1.0
                } else {
                    0.0
                }
            } else {
                0.0
            };
            if wk == 0.0
                && wsk == 0.0
                && gain_excess == 0.0
                && self.pre_response_weight == 0.0
                && self.pre_response_quartic_weight == 0.0
            {
                continue;
            }
            for p in 0..np {
                y[p] = self.lf[p][k] + self.a[p][k] * fk;
                if needs_pre_response {
                    y_by_bin[p][k] = y[p];
                }
            }
            let mut mean = Cx::new(0.0, 0.0);
            let mut mean_a = Cx::new(0.0, 0.0);
            let mut pw_sum = 0.0f64;
            for p in 0..np {
                mean += y[p] * self.pw[p];
                mean_a += self.a[p][k] * self.pw[p];
                pw_sum += self.pw[p] * y[p].norm_sqr();
            }
            let dm = pw_sum.sqrt() - self.target[k].norm();
            let e_ref = y[self.refp] - self.target[k];
            let mut sp = 0.0f64;
            for p in 0..np {
                sp += self.pw[p] * (y[p] - mean).norm_sqr();
            }
            let log_tmag = self.target[k].norm().max(1e-12);
            let mut log_sum = 0.0f64;
            let mut disp_sum = 0.0f64;
            let mut log_abs_sum = 0.0f64;
            let mut phase_rms_sum = 0.0f64;
            if self.log_mag_weight > 0.0 && wk > 0.0 {
                for p in 0..np {
                    let mag = y[p].norm().max(1e-12);
                    let l = (mag / log_tmag).ln();
                    log_sum += l * l;
                }
            }
            if self.mag_dispersion_weight > 0.0 && wk > 0.0 {
                let tmag = self.target[k].norm();
                for p in 0..np {
                    let d = y[p].norm() - tmag;
                    disp_sum += d * d;
                }
            }
            if self.log_abs_weight > 0.0 && wk > 0.0 {
                for p in 0..np {
                    let mag = y[p].norm().max(1e-12);
                    let l = (mag / log_tmag).ln();
                    log_abs_sum += self.pw[p] * (l * l + 1e-4).sqrt();
                }
            }
            let phase_degrees_sq = (180.0 / std::f64::consts::PI).powi(2);
            if self.phase_rms_weight > 0.0 && wk > 0.0 && log_tmag > 1e-12 {
                let t = self.target[k];
                for p in 0..np {
                    let yp = y[p];
                    if yp.norm_sqr() > 1e-30 {
                        let cross = yp.im * t.re - yp.re * t.im;
                        let dot = yp.re * t.re + yp.im * t.im;
                        let theta = cross.atan2(dot);
                        phase_rms_sum += self.pw[p] * theta * theta;
                    }
                }
            }
            let upw = 1.0 / np.max(1) as f64;
            cost += (wk * (dm * dm + e_ref.norm_sqr())
                + self.mu * wsk * sp
                + self.log_mag_weight * wk * log_sum * upw
                + self.mag_dispersion_weight * wk * disp_sum * upw
                + self.log_abs_weight * wk * log_abs_sum * (20.0 / 10.0f64.ln())
                + self.phase_rms_weight * wk * phase_rms_sum * upw * phase_degrees_sq)
                * self.inv_norm;
            if need_grad {
                let mut dk = Cx::new(0.0, 0.0);
                if wk != 0.0 {
                    dk += e_ref.conj() * self.a[self.refp][k] * wk;
                    let rms = pw_sum.sqrt();
                    if rms > 1e-30 {
                        let mut s_amp = Cx::new(0.0, 0.0);
                        for p in 0..np {
                            s_amp += y[p].conj() * self.a[p][k] * self.pw[p];
                        }
                        dk += s_amp * (wk * dm / rms);
                    }
                }
                if wsk != 0.0 && self.mu != 0.0 {
                    let mut s_amp = Cx::new(0.0, 0.0);
                    for p in 0..np {
                        s_amp += y[p].conj() * self.a[p][k] * self.pw[p];
                    }
                    dk += (s_amp - mean.conj() * mean_a) * (wsk * self.mu);
                }
                if self.log_mag_weight > 0.0 && wk > 0.0 {
                    for p in 0..np {
                        let yp = y[p];
                        let mag = yp.norm().max(1e-12);
                        let l = (mag / log_tmag).ln();
                        let alpha = self.log_mag_weight * wk * upw;
                        dk += yp.conj() * self.a[p][k] * (alpha * 2.0 * l / (mag * mag));
                    }
                }
                if self.mag_dispersion_weight > 0.0 && wk > 0.0 {
                    let tmag = self.target[k].norm();
                    for p in 0..np {
                        let yp = y[p];
                        let mag = yp.norm().max(1e-12);
                        let alpha = self.mag_dispersion_weight * wk * upw;
                        dk += yp.conj() * self.a[p][k] * (alpha * 2.0 * (mag - tmag) / mag);
                    }
                }
                if self.log_abs_weight > 0.0 && wk > 0.0 {
                    let db = 20.0 / 10.0f64.ln();
                    let alpha = self.log_abs_weight * wk * db;
                    for p in 0..np {
                        let yp = y[p];
                        let mag = yp.norm().max(1e-12);
                        let l = (mag / log_tmag).ln();
                        let smooth = (l * l + 1e-4).sqrt();
                        dk += yp.conj()
                            * self.a[p][k]
                            * (alpha * self.pw[p] * l / (smooth * mag * mag));
                    }
                }
                if self.phase_rms_weight > 0.0 && wk > 0.0 && log_tmag > 1e-12 {
                    let alpha = self.phase_rms_weight * wk * upw * phase_degrees_sq;
                    let t = self.target[k];
                    for p in 0..np {
                        let yp = y[p];
                        if yp.norm_sqr() > 1e-30 {
                            let cross = yp.im * t.re - yp.re * t.im;
                            let dot = yp.re * t.re + yp.im * t.im;
                            let theta = cross.atan2(dot);
                            let rotated = self.a[p][k] / yp * (alpha * 2.0 * theta * self.pw[p]);
                            // d(theta)/df = Im(a/y)，乘以 -i 取实部对应 θ 的 Wirtinger 梯度。
                            dk += Cx::new(rotated.im, -rotated.re);
                        }
                    }
                }
                d[k] += dk * self.inv_norm;
            }
            if gain_excess > 0.0 {
                cost += self.gain_penalty * gain_excess * gain_excess;
                if need_grad {
                    let mag = fk.norm();
                    d[k] += fk.conj() * (self.gain_penalty * gain_excess / (self.cap * mag));
                }
            }
        }
        if self.pre_response_weight > 0.0
            || self.pre_response_quartic_weight > 0.0
            || self.pre_response_ratio_weight > 0.0
        {
            let cut = self.pre_response_cut.min(self.nfft);
            let mut pre_energy = 0.0f64;
            let mut pre_quartic = 0.0f64;
            let mut pre_ratio = 0.0f64;
            let quadratic_grad = need_grad && self.pre_response_weight > 0.0;
            let quartic_grad = need_grad && self.pre_response_quartic_weight > 0.0;
            let ratio_grad = need_grad && self.pre_response_ratio_weight > 0.0;
            let mut pre_grad = if quadratic_grad {
                vec![Cx::new(0.0, 0.0); bins]
            } else {
                Vec::new()
            };
            let mut quartic_pre_grad = if quartic_grad {
                vec![Cx::new(0.0, 0.0); bins]
            } else {
                Vec::new()
            };
            let mut ratio_db_grad = if ratio_grad {
                vec![Cx::new(0.0, 0.0); bins]
            } else {
                Vec::new()
            };
            for p in 0..np {
                let y_time = self.fft.irfft(&y_by_bin[p]);
                let seat_weight = self.quadratic_position_weights[p];
                let ratio_seat_weight = if self.pre_response_ratio_weight > 0.0 {
                    self.ratio_position_weights[p]
                } else {
                    0.0
                };
                let energy: f64 = y_time[..cut].iter().map(|v| v * v).sum();
                let ratio_active = self.pre_response_ratio_weight > 0.0;
                let total_energy: f64 = if ratio_active {
                    y_time.iter().map(|v| v * v).sum()
                } else {
                    0.0
                };
                if self.pre_response_weight > 0.0 {
                    pre_energy += self.pw[p] * seat_weight * energy;
                }
                if self.pre_response_quartic_weight > 0.0 {
                    let fourth: f64 = y_time[..cut]
                        .iter()
                        .map(|v| {
                            let square = v * v;
                            square * square
                        })
                        .sum();
                    pre_quartic += self.pw[p] * fourth;
                }
                let ratio_excess = if ratio_active {
                    let ratio_db = 10.0 * (energy.max(1e-300) / total_energy.max(1e-300)).log10();
                    (ratio_db - self.pre_response_ratio_target_db[p]).max(0.0)
                } else {
                    0.0
                };
                if ratio_active && ratio_seat_weight > 0.0 {
                    pre_ratio += self.pw[p] * ratio_seat_weight * ratio_excess * ratio_excess;
                }
                let need_quad_grad = quadratic_grad && seat_weight > 0.0;
                let need_ratio_grad = ratio_grad && ratio_excess > 0.0 && ratio_seat_weight > 0.0;
                if need_quad_grad || need_ratio_grad {
                    let mut masked = vec![Cx::new(0.0, 0.0); self.nfft];
                    for (slot, value) in masked.iter_mut().zip(&y_time[..cut]) {
                        slot.re = *value;
                    }
                    self.fft.forward(&mut masked);
                    if need_quad_grad {
                        // P=Σ pw·Σ_{n<cut} y[n]²；对实系数 x 的梯度取自掩码时域
                        // 相关 R=FFT(mask·y)，正半谱累加 2/N·pow·a·conj(R)。
                        for k in 0..bins {
                            // 0与Nyquist自共轭；后续 g=2Re(FFT(d_half)) 还会乘2，端点系数须减半。
                            let edge_factor = if k == 0 || k == self.nfft / 2 {
                                1.0
                            } else {
                                2.0
                            };
                            let scale = edge_factor * self.pw[p] * seat_weight / self.nfft as f64;
                            pre_grad[k] += self.a[p][k] * masked[k].conj() * scale;
                        }
                    }
                    if need_ratio_grad {
                        // 比值 R=10log10(E_pre/E_tot) 的 dB 超出量平方罚项：
                        // d(excess²)/dx = 2·excess·(10/ln10)·(dE_pre/E_pre − dE_tot/E_tot)；
                        // 总能量项使用完整时域 y 的掩码 FFT，符号为负，直接抵消分母下降。
                        let mut full_time = vec![Cx::new(0.0, 0.0); self.nfft];
                        for (slot, value) in full_time.iter_mut().zip(&y_time) {
                            slot.re = *value;
                        }
                        self.fft.forward(&mut full_time);
                        let outer = self.pw[p]
                            * ratio_seat_weight
                            * 2.0
                            * ratio_excess
                            * (10.0 / std::f64::consts::LN_10);
                        let energy_safe = energy.max(1e-300);
                        let total_safe = total_energy.max(1e-300);
                        for k in 0..bins {
                            let edge_factor = if k == 0 || k == self.nfft / 2 {
                                1.0
                            } else {
                                2.0
                            };
                            let base_scale = edge_factor / self.nfft as f64;
                            let d_pre = self.a[p][k] * masked[k].conj() * base_scale / energy_safe;
                            let d_tot =
                                self.a[p][k] * full_time[k].conj() * base_scale / total_safe;
                            ratio_db_grad[k] += (d_pre - d_tot) * outer;
                        }
                    }
                }
                // 四次项是全局罚项（不乘二次座位掩码），梯度也必须对每个座位计算，
                // 否则二次掩码为0的座位会出现代价含四次项而梯度缺失的不一致。
                if quartic_grad {
                    let mut masked_cubes = vec![Cx::new(0.0, 0.0); self.nfft];
                    for (slot, value) in masked_cubes.iter_mut().zip(&y_time[..cut]) {
                        slot.re = *value * *value * *value;
                    }
                    self.fft.forward(&mut masked_cubes);
                    // Q=Σ pw·Σ_{n<cut} y[n]^4；类似平方项但以 y³ 作时域权重，
                    // 正半谱解析梯度系数为 4/N·pw·a·conj(FFT(mask·y³))。
                    for k in 0..bins {
                        let edge_factor = if k == 0 || k == self.nfft / 2 {
                            2.0
                        } else {
                            4.0
                        };
                        let scale = edge_factor * self.pw[p] / self.nfft as f64;
                        quartic_pre_grad[k] += self.a[p][k] * masked_cubes[k].conj() * scale;
                    }
                }
            }
            cost += self.pre_response_weight * self.inv_norm * pre_energy;
            cost += self.pre_response_quartic_weight * self.inv_norm * pre_quartic;
            cost += self.pre_response_ratio_weight * self.inv_norm * pre_ratio;
            if quadratic_grad {
                let weight = self.pre_response_weight * self.inv_norm;
                for k in 0..bins {
                    d[k] += 2.0 * pre_grad[k] * weight;
                }
            }
            if quartic_grad {
                let weight = self.pre_response_quartic_weight * self.inv_norm;
                for k in 0..bins {
                    d[k] += 2.0 * quartic_pre_grad[k] * weight;
                }
            }
            if ratio_grad {
                let weight = self.pre_response_ratio_weight * self.inv_norm;
                for k in 0..bins {
                    d[k] += 2.0 * ratio_db_grad[k] * weight;
                }
            }
        }
        let x_sq: f64 = x.iter().map(|v| v * v).sum();
        cost += self.regularization * x_sq;
        if !need_grad {
            return (cost, Vec::new());
        }
        let mut full = vec![Cx::new(0.0, 0.0); self.nfft];
        full[..bins].copy_from_slice(&d);
        self.fft.forward(&mut full);
        let mut g = vec![0.0f64; self.taps];
        for t in 0..self.taps {
            if t >= self.support_start {
                g[t] = 2.0 * full[t].re + 2.0 * self.regularization * x[t];
            }
        }
        (cost, g)
    }
}

/// 投影到声明主峰约束：保留 `w[D]` 的符号，且 `|w[t]| <= |w[D]|`（所有 `t != D`）。
/// 主峰系数允许为负（混合相位常见）；配合线搜索可保持 D 是主峰。
fn project_anchor(x: &mut [f64], anchor: usize) {
    if anchor >= x.len() {
        return;
    }
    let max_other = x
        .iter()
        .enumerate()
        .filter(|(t, _)| *t != anchor)
        .map(|(_, v)| v.abs())
        .fold(0.0f64, f64::max);
    let old = x[anchor];
    let sign = if old.is_finite() && old < 0.0 {
        -1.0
    } else {
        1.0
    };
    let lim = old.abs().max(if max_other.is_finite() {
        max_other * (1.0 + 1e-9)
    } else {
        0.0
    });
    x[anchor] = sign * lim;
    for (t, v) in x.iter_mut().enumerate() {
        if t != anchor && v.abs() > lim {
            *v = lim.copysign(*v);
        }
    }
}

fn fir_peak_index(fir: &[f64]) -> usize {
    fir.iter()
        .enumerate()
        .fold((0usize, -1.0f64), |(bi, bv), (t, v)| {
            let av = v.abs();
            if av > bv {
                (t, av)
            } else {
                (bi, bv)
            }
        })
        .0
}

/// 固定 LF 解，以完整系统复数/幅度/空间统一目标重新求解所有 HF FIR。
///
/// 输入 `initial_hf` 必须为 FIR 解；`cfg.hf_taps` 定义返回 FIR 长度。每条 HF lane 的声明
/// FIR 主峰 = 共同系统目标延迟 − 该 lane 支路（`C_HP·H`）IR 峰。只有新解的统一 `j_total`
/// 严格更低**且**全部候选 FIR 主峰精确等于各自声明主峰才接受；
/// 否则返回初始 HF 与原目标，`improved=false`。
pub fn optimize_hf_system_response(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    weights: &Weights,
    lf: &LfSolution,
    initial_hf: &HfSolution,
    options: &SystemHfOptions,
) -> Result<SystemHfOptimization> {
    plants.validate(cfg)?;
    if initial_hf.mode != HfMode::Fir {
        bail!("系统级 HF 优化只接受 FIR 初始解");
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
    if !options.log_mag_weight.is_finite() || options.log_mag_weight < 0.0 {
        bail!("log_mag_weight 必须为有限非负数");
    }
    if !options.mag_dispersion_weight.is_finite() || options.mag_dispersion_weight < 0.0 {
        bail!("mag_dispersion_weight 必须为有限非负数");
    }
    if !options.log_abs_weight.is_finite() || options.log_abs_weight < 0.0 {
        bail!("log_abs_weight 必须为有限非负数");
    }
    if !options.phase_rms_weight.is_finite() || options.phase_rms_weight < 0.0 {
        bail!("phase_rms_weight 必须为有限非负数");
    }
    if !options.pre_response_weight.is_finite() || options.pre_response_weight < 0.0 {
        bail!("pre_response_weight 必须为有限非负数");
    }
    if !options.pre_response_quartic_weight.is_finite() || options.pre_response_quartic_weight < 0.0
    {
        bail!("pre_response_quartic_weight 必须为有限非负数");
    }
    if !options.pre_response_quadratic_seat_weights.is_empty() {
        let ws = &options.pre_response_quadratic_seat_weights;
        if ws.len() != plants.n_positions()
            || ws.iter().any(|w| !w.is_finite() || *w < 0.0)
            || !ws.iter().any(|w| *w > 0.0)
        {
            bail!("pre_response_quadratic_seat_weights 长度须等于位置数、有限非负且至少一项>0");
        }
    }
    if !options.pre_response_ratio_weight.is_finite() || options.pre_response_ratio_weight < 0.0 {
        bail!("pre_response_ratio_weight 必须为有限非负数");
    }
    if options
        .pre_response_ratio_target_shift_db
        .iter()
        .any(|value| !value.is_finite())
    {
        bail!("pre_response_ratio_target_shift_db 所有元素必须有限");
    }
    if options.pre_response_ratio_weight > 0.0
        && (options.pre_response_ratio_target_db.len() != plants.n_positions()
            || options
                .pre_response_ratio_target_db
                .iter()
                .any(|value| !value.is_finite()))
    {
        bail!("启用 pre_response_ratio_weight 时 pre_response_ratio_target_db 长度须等于位置数且全部有限");
    }
    let taps = cfg.hf_taps;
    let d = cfg.target_delay;
    if d >= taps {
        bail!("声明主峰 target_delay={d} 必须落在 HF FIR 长度 {taps} 内");
    }
    let n_hf = plants.n_hf_speakers;
    if initial_hf.fir.len() < n_hf {
        bail!(
            "初始 HF FIR 只有 {} lane，少于 n_hf_speakers={n_hf}",
            initial_hf.fir.len()
        );
    }
    if initial_hf.fir.iter().any(|v| v.len() > cfg.nfft) {
        bail!("初始 HF FIR 长度超过 nfft={}", cfg.nfft);
    }
    let fft = Fft::new(cfg.nfft);
    let refp = reference_position(plants);
    let (_, c_hp_bins) = xover.responses(&cfg.freqs());
    let mut lane_anchors = Vec::with_capacity(n_hf);
    for i in 0..n_hf {
        let branch: Vec<Cx> = (0..cfg.bins())
            .map(|k| c_hp_bins[k] * plants.positions[refp].h[i][k])
            .collect();
        let ir = fft.irfft(&branch);
        let branch_peak = fir_peak_index(&ir);
        let Some(anchor) = d.checked_sub(branch_peak) else {
            bail!("HF lane {i} 支路 IR 峰 {branch_peak} 晚于共同总延迟 D={d}，无法用因果 FIR 对齐");
        };
        lane_anchors.push(anchor);
    }
    let base_total = total_response(plants, lf, initial_hf, xover, cfg)?;
    let before = objective_from_total(plants, cfg, target, weights, &base_total);
    let freqs = cfg.freqs();
    let bins = freqs.len();
    let n_p = plants.n_positions();
    let pw = plants.position_weights();
    let quadratic_position_weights = if options.pre_response_quadratic_seat_weights.is_empty() {
        vec![1.0; n_p]
    } else {
        options.pre_response_quadratic_seat_weights.clone()
    };
    if !options.pre_response_ratio_seat_weights.is_empty()
        && (options.pre_response_ratio_seat_weights.len() != plants.n_positions()
            || options
                .pre_response_ratio_seat_weights
                .iter()
                .any(|weight| !weight.is_finite() || *weight < 0.0)
            || !options
                .pre_response_ratio_seat_weights
                .iter()
                .any(|weight| *weight > 0.0))
    {
        bail!("pre_response_ratio_seat_weights 长度须等于位置数、有限非负且至少一项>0");
    }
    let ratio_position_weights = if options.pre_response_ratio_seat_weights.is_empty() {
        quadratic_position_weights.clone()
    } else {
        options.pre_response_ratio_seat_weights.clone()
    };
    let t_all = target.complex(cfg);
    // 与 `objective_from_total` 的分母保持一致：含全部输入（含只走 LF 的低音炮）的目标功率。
    let mut norm = 0.0f64;
    for k in 0..bins {
        let w = weights.joint_freq[k];
        let t_pow = t_all[k].norm_sqr();
        norm += w * (n_hf as f64 * t_pow);
        for _ in n_hf..plants.n_inputs {
            norm += w * t_pow * base_total.c_lp[k].norm_sqr();
        }
    }
    let inv_norm = 1.0 / norm.max(1e-30);
    let cap = 10f64.powf(weights.hf_max_gain_db / 20.0);
    // 先把初始 FIR 的主峰平移到声明 D，保持波形形状作为可行热启动；避免从零/双峰
    // 开始导致非凸主峰约束把统一目标推到很远。
    let mut candidate_fir: Vec<Vec<f64>> = (0..n_hf)
        .map(|i| {
            let anchor = lane_anchors[i];
            let src: Vec<f64> = initial_hf.fir[i].iter().take(taps).copied().collect();
            let old_peak = fir_peak_index(&src);
            let mut x = vec![0.0; taps];
            for t in 0..taps {
                let src_t = t as isize + old_peak as isize - anchor as isize;
                if src_t >= 0 && (src_t as usize) < src.len() {
                    x[t] = src[src_t as usize];
                }
            }
            let start = anchor.saturating_sub(options.pre_window_samples).min(taps);
            for v in x.iter_mut().take(start) {
                *v = 0.0;
            }
            project_anchor(&mut x, anchor);
            x
        })
        .collect();
    // 可行基线 = 同一锚点/保护窗投影后的初始解，作为公平对照；后续候选必须严格优于它。
    let feasible_baseline_hf = HfSolution {
        mode: HfMode::Fir,
        phase: initial_hf.phase,
        fir: candidate_fir.clone(),
        peq: initial_hf.peq.clone(),
    };
    let feasible_baseline_total = total_response(plants, lf, &feasible_baseline_hf, xover, cfg)?;
    let feasible_before =
        objective_from_total(plants, cfg, target, weights, &feasible_baseline_total);
    let mut lane_iterations = vec![0usize; n_hf];
    let mut lane_converged = vec![false; n_hf];
    let mut finite = true;
    for i in 0..n_hf {
        let anchor = lane_anchors[i];
        let support_start = anchor.saturating_sub(options.pre_window_samples).min(taps);
        let mut lf_lane = vec![vec![Cx::new(0.0, 0.0); bins]; n_p];
        let mut a_lane = vec![vec![Cx::new(0.0, 0.0); bins]; n_p];
        for p in 0..n_p {
            for k in 0..bins {
                lf_lane[p][k] = base_total.lf[p][i][k];
                a_lane[p][k] = base_total.c_hp[k] * plants.positions[p].h[i][k];
            }
        }
        let problem = LaneProblem {
            fft: &fft,
            nfft: cfg.nfft,
            taps,
            support_start,
            freqs: &freqs,
            lf: lf_lane,
            a: a_lane,
            pw: &pw,
            target: &t_all,
            w: &weights.joint_freq,
            ws: &weights.joint_spatial_freq,
            mu: weights.joint_spatial_weight,
            inv_norm,
            regularization: options.regularization,
            gain_penalty: options.gain_penalty,
            cap,
            cap_band: weights.hf_cap_band,
            refp,
            log_mag_weight: options.log_mag_weight,
            mag_dispersion_weight: options.mag_dispersion_weight,
            log_abs_weight: options.log_abs_weight,
            phase_rms_weight: options.phase_rms_weight,
            pre_response_weight: options.pre_response_weight,
            pre_response_quartic_weight: options.pre_response_quartic_weight,
            quadratic_position_weights: quadratic_position_weights.clone(),
            ratio_position_weights: ratio_position_weights.clone(),
            pre_response_ratio_weight: options.pre_response_ratio_weight,
            pre_response_ratio_target_db: options.pre_response_ratio_target_db.clone(),
            pre_response_cut: cfg
                .target_delay
                .saturating_sub(options.pre_window_samples)
                .min(cfg.nfft),
        };
        let mut x = candidate_fir[i].clone();
        let (mut cost, mut g) = problem.evaluate(&x, true);
        if !cost.is_finite() || g.iter().any(|v| !v.is_finite()) {
            finite = false;
            break;
        }
        let mut direction = vec![0.0; taps];
        for t in 0..taps {
            direction[t] = if t >= support_start { -g[t] } else { 0.0 };
        }
        let mut alpha = 1.0f64;
        let mut iter = 0usize;
        let mut converged = false;
        while iter < options.max_iterations {
            let gmax = g.iter().fold(0.0f64, |m, v| m.max(v.abs()));
            if gmax <= options.tolerance {
                converged = true;
                break;
            }
            let mut gd = 0.0f64;
            for t in 0..taps {
                gd += g[t] * direction[t];
            }
            if !gd.is_finite() || gd >= 0.0 {
                for t in 0..taps {
                    direction[t] = if t >= support_start { -g[t] } else { 0.0 };
                }
                gd = -g.iter().map(|v| v * v).sum::<f64>();
                alpha = 1.0;
            }
            let mut accepted = false;
            let mut x_new = vec![0.0f64; taps];
            for _ in 0..36 {
                for t in 0..taps {
                    x_new[t] = if t >= support_start {
                        x[t] + alpha * direction[t]
                    } else {
                        0.0
                    };
                }
                project_anchor(&mut x_new, anchor);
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
            x = x_new;
            let g2_old: f64 = g.iter().map(|v| v * v).sum();
            let (new_cost, new_g) = problem.evaluate(&x, true);
            cost = new_cost;
            g = new_g;
            if g.iter().any(|v| !v.is_finite()) {
                finite = false;
                break;
            }
            let g2: f64 = g.iter().map(|v| v * v).sum();
            let beta = if g2_old > 1e-30 {
                (g2 / g2_old).max(0.0)
            } else {
                0.0
            };
            for t in 0..taps {
                direction[t] = if t >= support_start {
                    -g[t] + beta * direction[t]
                } else {
                    0.0
                };
            }
            alpha = (alpha * 1.5).min(1.0);
            iter += 1;
        }
        if !finite {
            break;
        }
        candidate_fir[i] = x;
        lane_iterations[i] = iter;
        lane_converged[i] = converged;
    }
    let candidate_hf = HfSolution {
        mode: HfMode::Fir,
        phase: initial_hf.phase,
        fir: candidate_fir,
        peq: initial_hf.peq.clone(),
    };
    let candidate_total = if finite {
        Some(total_response(plants, lf, &candidate_hf, xover, cfg)?)
    } else {
        None
    };
    let candidate_obj = candidate_total
        .as_ref()
        .map(|t| objective_from_total(plants, cfg, target, weights, t));
    let candidate_peak_indices: Vec<usize> =
        candidate_hf.fir.iter().map(|f| fir_peak_index(f)).collect();
    let candidate_anchored = candidate_peak_indices
        .iter()
        .zip(lane_anchors.iter())
        .all(|(idx, anchor)| idx == anchor);
    let feasible_aux = system_log_magnitude_penalty(
        plants,
        cfg,
        target,
        weights,
        &feasible_baseline_total,
        options.log_mag_weight,
    );
    let candidate_aux = candidate_total.as_ref().map(|t| {
        system_log_magnitude_penalty(plants, cfg, target, weights, t, options.log_mag_weight)
    });
    let improved = finite
        && candidate_anchored
        && candidate_obj.as_ref().is_some_and(|o| {
            o.j_total.is_finite()
                && feasible_before.j_total.is_finite()
                && candidate_aux.is_some_and(|aux| {
                    aux.is_finite()
                        && o.j_total + aux < feasible_before.j_total + feasible_aux - 1e-12
                })
        });
    let (solution, total, objective) = if improved {
        (
            candidate_hf,
            candidate_total.expect("improved candidate has total"),
            candidate_obj
                .clone()
                .expect("improved candidate has objective"),
        )
    } else {
        (
            feasible_baseline_hf,
            feasible_baseline_total,
            feasible_before.clone(),
        )
    };
    let mut max_mag = 0.0f64;
    for fir in solution.fir.iter().take(n_hf) {
        for k in fft.rfft(fir) {
            max_mag = max_mag.max(k.norm());
        }
    }
    Ok(SystemHfOptimization {
        solution,
        total,
        objective,
        lane_anchors,
        before,
        feasible_before,
        improved,
        lane_iterations,
        lane_converged,
        candidate_objective: candidate_obj,
        candidate_peak_indices,
        candidate_anchored,
        max_gain_db: 20.0 * max_mag.max(1e-30).log10(),
    })
}

/// 系统级 HF 块与固定 HF 的 LF 块交替优化的结果。
#[derive(Clone, Debug)]
pub struct SystemJointOptimization {
    /// 最后接受的 LF 解。
    pub lf: LfSolution,
    /// 最后接受的 HF 解。
    pub hf: HfSolution,
    /// 最终解回代完整模型的总响应。
    pub total: TotalResponse,
    /// 最终解的统一目标。
    pub objective: Objective,
    /// 进入交替优化前的统一目标（由同一模型重算）。
    pub baseline_objective: Objective,
    /// 实际完成的交替轮数（每轮分别尝试一次 HF 块与一次 LF 块）。
    pub rounds: usize,
    /// HF 系统块被接受的次数。
    pub hf_updates: usize,
    /// LF 固定 HF 块被接受的次数。
    pub lf_updates: usize,
    /// 每轮后重新回代得到的统一 J；索引 0 为初始解。
    pub objective_history: Vec<f64>,
    /// 初始解的幅度对数辅助罚项（`log_mag_weight=0` 时为 0）。
    pub baseline_log_mag_penalty: f64,
    /// 最终解的幅度对数辅助罚项。
    pub log_mag_penalty: f64,
}

impl SystemJointOptimization {
    /// 最终统一 J 是否严格低于进入交替前的统一 J。
    pub fn improved(&self) -> bool {
        self.objective.j_total + self.log_mag_penalty
            < self.baseline_objective.j_total + self.baseline_log_mag_penalty - 1e-12
    }
}

/// 对固定共同总延迟 D_sys 的 LF/HF 做块坐标交替：先用系统级多位置复数 HF 块
/// 优化整套 HF FIR，再用固定 HF 的 LF 块重解 LF；每块先回代完整系统、重算统一 J，
/// 只有有限且严格更低才接受。HF 保持调用方给出的 FIR 抽头数与目标延迟不变。
///
/// 边界：这是两个坐标块的局部下降，不是全网全局最优或 Dirac 合格证明；
/// 不扩展共同 D 或抽头候选，不做全链路数字预算合计。
pub fn optimize_system_hf_lf_alternating(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    weights: &Weights,
    initial_lf: &LfSolution,
    initial_hf: &HfSolution,
    hf_options: &SystemHfOptions,
    lf_options: &JointOptions,
    max_outer_rounds: usize,
) -> Result<SystemJointOptimization> {
    plants.validate(cfg)?;
    weights.validate(cfg)?;
    if max_outer_rounds == 0 {
        bail!("max_outer_rounds 必须 > 0");
    }
    if initial_hf.mode != HfMode::Fir || lf_options.hf_mode != HfMode::Fir {
        bail!("系统联合交替只接受 FIR HF 解与 HfMode::Fir");
    }
    let baseline_total = total_response(plants, initial_lf, initial_hf, xover, cfg)?;
    let baseline_objective = objective_from_total(plants, cfg, target, weights, &baseline_total);
    if !baseline_objective.j_total.is_finite() {
        bail!("初始解统一目标非有限，不能启动系统联合交替");
    }
    let baseline_aux = system_log_magnitude_penalty(
        plants,
        cfg,
        target,
        weights,
        &baseline_total,
        hf_options.log_mag_weight,
    );
    let mut lf = initial_lf.clone();
    let mut hf = initial_hf.clone();
    let mut objective = baseline_objective.clone();
    let mut history = vec![objective.j_total];
    let mut rounds = 0usize;
    let mut hf_updates = 0usize;
    let mut lf_updates = 0usize;
    let mut current_score = objective.j_total + baseline_aux;
    for _ in 0..max_outer_rounds {
        let mut changed = false;
        let before_hf =
            optimize_hf_system_response(plants, cfg, xover, target, weights, &lf, &hf, hf_options)?;
        if before_hf.improved {
            let candidate_total = total_response(plants, &lf, &before_hf.solution, xover, cfg)?;
            let candidate_obj =
                objective_from_total(plants, cfg, target, weights, &candidate_total);
            let candidate_aux = system_log_magnitude_penalty(
                plants,
                cfg,
                target,
                weights,
                &candidate_total,
                hf_options.log_mag_weight,
            );
            let candidate_score = candidate_obj.j_total + candidate_aux;
            if candidate_obj.j_total.is_finite()
                && candidate_aux.is_finite()
                && candidate_score < current_score - 1e-12
            {
                hf = before_hf.solution;
                objective = candidate_obj;
                current_score = candidate_score;
                hf_updates += 1;
                history.push(objective.j_total);
                changed = true;
            }
        }
        let lf_candidate = crate::joint::optimize_lf_with_fixed_hf(
            plants, cfg, xover, target, weights, lf_options, &lf, &hf,
        )?;
        let candidate_total = total_response(plants, &lf_candidate.lf, &hf, xover, cfg)?;
        let candidate_obj = objective_from_total(plants, cfg, target, weights, &candidate_total);
        let candidate_aux = system_log_magnitude_penalty(
            plants,
            cfg,
            target,
            weights,
            &candidate_total,
            hf_options.log_mag_weight,
        );
        let candidate_score = candidate_obj.j_total + candidate_aux;
        if candidate_obj.j_total.is_finite()
            && candidate_aux.is_finite()
            && candidate_score < current_score - 1e-12
        {
            lf = lf_candidate.lf;
            objective = candidate_obj;
            current_score = candidate_score;
            lf_updates += 1;
            history.push(objective.j_total);
            changed = true;
        }
        if !changed {
            break;
        }
        rounds += 1;
    }
    // 返回前最后回代，防止块内报告与权威 full-model 评估不一致。
    let final_total = total_response(plants, &lf, &hf, xover, cfg)?;
    let final_obj = objective_from_total(plants, cfg, target, weights, &final_total);
    let final_aux = system_log_magnitude_penalty(
        plants,
        cfg,
        target,
        weights,
        &final_total,
        hf_options.log_mag_weight,
    );
    if !final_obj.j_total.is_finite()
        || !final_aux.is_finite()
        || final_obj.j_total + final_aux > baseline_objective.j_total + baseline_aux + 1e-12
    {
        bail!("系统联合交替最终统一目标退化或非有限，拒绝返回");
    }
    Ok(SystemJointOptimization {
        lf,
        hf,
        total: final_total,
        objective: final_obj,
        baseline_objective,
        rounds,
        hf_updates,
        lf_updates,
        objective_history: history,
        baseline_log_mag_penalty: baseline_aux,
        log_mag_penalty: final_aux,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crossover::Crossover;
    use crate::linalg::Cx;
    use crate::model::{
        DualRateConfig, HfMode, HfSolution, LfSolution, PhaseMode, PlantSet, PositionPlant,
        TargetCurve, Weights,
    };

    fn flat_cfg(
        n_hf: usize,
        n_pos: usize,
    ) -> (DualRateConfig, PlantSet, Crossover, TargetCurve, Weights) {
        let cfg = DualRateConfig {
            nfft: 512,
            lf_factor: 16,
            lf_taps: 16,
            hf_taps: 160,
            target_delay: 32,
            fc_hz: 200.0,
            ..DualRateConfig::default()
        };
        let freqs = cfg.freqs();
        let positions = (0..n_pos)
            .map(|p| PositionPlant {
                name: format!("pos-{p}"),
                weight: 1.0,
                h: vec![vec![Cx::new(1.0, 0.0); freqs.len()]; n_hf],
            })
            .collect();
        let plants = PlantSet {
            positions,
            n_speakers: n_hf,
            n_inputs: n_hf,
            n_hf_speakers: n_hf,
            freqs: cfg.freqs(),
            fs: cfg.fs,
        };
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let target = TargetCurve::flat(&cfg.freqs(), 0.0, cfg.target_delay);
        let weights = Weights::default_for(&cfg);
        (cfg, plants, xover, target, weights)
    }

    fn zero_lf(cfg: &DualRateConfig, n_hf: usize) -> LfSolution {
        LfSolution {
            taps: cfg.lf_taps,
            filters: vec![vec![vec![0.0; cfg.lf_taps]; n_hf]; n_hf],
        }
    }

    fn delayed_hf(cfg: &DualRateConfig, n_hf: usize, amp: f64) -> HfSolution {
        let mut fir = vec![vec![0.0; cfg.hf_taps]; n_hf];
        for lane in 0..n_hf {
            fir[lane][cfg.target_delay] = amp;
        }
        HfSolution {
            mode: HfMode::Fir,
            phase: PhaseMode::Mixed,
            fir,
            peq: vec![Vec::new(); n_hf],
        }
    }

    #[test]
    fn auxiliary_magnitude_and_time_penalty_gradients_match_finite_difference() {
        let cfg = DualRateConfig {
            nfft: 64,
            lf_factor: 16,
            lf_taps: 4,
            hf_taps: 8,
            target_delay: 2,
            fc_hz: 200.0,
            ..DualRateConfig::default()
        };
        let freqs = cfg.freqs();
        let bins = freqs.len();
        let fft = Fft::new(cfg.nfft);
        let pw = vec![0.6, 0.4];
        let lf = vec![vec![Cx::new(0.0, 0.0); bins]; 2];
        let a_target = TargetCurve::flat(&freqs, -1.5, 2).complex(&cfg);
        let a = vec![
            vec![Cx::new(1.0, 0.0); bins],
            a_target
                .iter()
                .map(|v| Cx::new(v.re * 0.8 + 0.1, v.im * 0.8 - 0.05))
                .collect(),
        ];
        let w = vec![1.0; bins];
        let ws = vec![0.0; bins];
        let mut problem = LaneProblem {
            fft: &fft,
            nfft: cfg.nfft,
            taps: cfg.hf_taps,
            support_start: 0,
            freqs: &freqs,
            lf,
            a,
            pw: &pw,
            target: &a_target,
            w: &w,
            ws: &ws,
            mu: 0.0,
            inv_norm: 1.0,
            regularization: 1e-5,
            gain_penalty: 0.0,
            cap: 100.0,
            cap_band: (0.0, f64::INFINITY),
            refp: 0,
            log_mag_weight: 0.7,
            mag_dispersion_weight: 0.2,
            log_abs_weight: 3.0,
            phase_rms_weight: 12.0,
            pre_response_weight: 8.0,
            pre_response_quartic_weight: 100_000.0,
            pre_response_cut: 5,
            quadratic_position_weights: vec![0.3, 0.9],
            ratio_position_weights: vec![0.3, 0.9],
            pre_response_ratio_weight: 0.0,
            pre_response_ratio_target_db: Vec::new(),
        };
        let x: Vec<f64> = (0..cfg.hf_taps)
            .map(|t| 0.07 * ((t as f64) * 0.9).sin())
            .collect();
        let (_, g) = problem.evaluate(&x, true);
        assert!(g.iter().all(|v| v.is_finite()));
        problem.phase_rms_weight = 0.0;
        let (_, g_without_phase) = problem.evaluate(&x, true);
        problem.phase_rms_weight = 12.0;
        let phase_signal = g
            .iter()
            .zip(&g_without_phase)
            .map(|(with, without)| 0.5 * (with - without).abs())
            .fold(0.0f64, f64::max);
        assert!(
            phase_signal > 1e-4,
            "相位残差训练梯度应实际非零: {phase_signal}"
        );
        let eps = 1e-6;
        for t in 0..cfg.hf_taps {
            let mut xp = x.clone();
            let mut xm = x.clone();
            xp[t] += eps;
            xm[t] -= eps;
            let cp = problem.evaluate(&xp, false).0;
            let cm = problem.evaluate(&xm, false).0;
            let fd = (cp - cm) / (2.0 * eps);
            // 析出 g 的整体2倍系数后，与真实代价的实系数中心差分核对。
            let analytic = 0.5 * g[t];
            assert!(
                (fd - analytic).abs() <= 1e-3 * (1.0 + fd.abs()),
                "tap {t}: analytic={analytic} finite_diff={fd}"
            );
        }
        // 单独隔离四次矩项：与关闭四次项的梯度/代价做差，避免其被其它罚项量级掩盖。
        // 单独用较大系数激发四次矩，避免小信号导数被其它辅助项舍入掩盖。
        let xq: Vec<f64> = (0..cfg.hf_taps)
            .map(|t| 0.8 * ((t as f64) * 0.9).sin())
            .collect();
        problem.pre_response_quartic_weight = 0.0;
        let (_, without_quartic) = problem.evaluate(&xq, true);
        problem.pre_response_quartic_weight = 1.0e15;
        let (_, with_quartic) = problem.evaluate(&xq, true);
        let mut significant = 0.0f64;
        for t in 0..cfg.hf_taps {
            let mut xp = xq.clone();
            let mut xm = xq.clone();
            xp[t] += eps;
            xm[t] -= eps;
            let cp = problem.evaluate(&xp, false).0;
            let cm = problem.evaluate(&xm, false).0;
            problem.pre_response_quartic_weight = 0.0;
            let c0p = problem.evaluate(&xp, false).0;
            let c0m = problem.evaluate(&xm, false).0;
            problem.pre_response_quartic_weight = 1.0e15;
            let fd = ((cp - c0p) - (cm - c0m)) / (2.0 * eps);
            let analytic = 0.5 * (with_quartic[t] - without_quartic[t]);
            significant = significant.max(analytic.abs());
            assert!(
                (fd - analytic).abs() <= 1e-3 * (analytic.abs() + 1e-9),
                "quartic tap {t}: analytic={analytic} finite_diff={fd}"
            );
        }
        assert!(significant > 1.0e6, "四次矩梯度应实际非零: {significant}");

        // 单独隔离归一化峰前能量比罚项：以 xq 的逐座比值下移 0.5 dB 为目标，使两座均处于
        // 正超出平方 hinge 激活区；核对代价数值与逐 tap 中心差分梯度（含总能量分母项）。
        problem.pre_response_weight = 0.0;
        problem.pre_response_quartic_weight = 0.0;
        let f_ratio = problem.fft.rfft(&xq);
        let cut_ratio = problem.pre_response_cut.min(problem.nfft);
        let mut ratio_targets = Vec::new();
        let mut expected_ratio_penalty = 0.0f64;
        for p in 0..pw.len() {
            let half: Vec<Cx> = (0..bins)
                .map(|k| problem.lf[p][k] + problem.a[p][k] * f_ratio[k])
                .collect();
            let y_time = problem.fft.irfft(&half);
            let pre = y_time[..cut_ratio].iter().map(|v| v * v).sum::<f64>();
            let total = y_time.iter().map(|v| v * v).sum::<f64>();
            let ratio_db = 10.0 * (pre.max(1e-300) / total.max(1e-300)).log10();
            ratio_targets.push(ratio_db - 0.5);
            expected_ratio_penalty += pw[p] * problem.quadratic_position_weights[p] * 0.5 * 0.5;
        }
        problem.pre_response_ratio_target_db = ratio_targets;
        problem.pre_response_ratio_weight = 0.0;
        let (plain_ratio_cost, plain_ratio_grad) = problem.evaluate(&xq, true);
        problem.pre_response_ratio_weight = 1.0e3;
        let (taxed_ratio_cost, taxed_ratio_grad) = problem.evaluate(&xq, true);
        let observed_ratio_tax = taxed_ratio_cost - plain_ratio_cost;
        let expected_ratio_tax = 1.0e3 * expected_ratio_penalty;
        assert!(expected_ratio_tax > 0.0);
        assert!(
            (observed_ratio_tax - expected_ratio_tax).abs()
                <= 1e-9 * expected_ratio_tax.abs().max(1.0),
            "峰前能量比 hinge 实际代价不一致: observed={observed_ratio_tax} expected={expected_ratio_tax}"
        );
        let mut ratio_signal = 0.0f64;
        for t in 0..cfg.hf_taps {
            let mut xp = xq.clone();
            let mut xm = xq.clone();
            xp[t] += eps;
            xm[t] -= eps;
            problem.pre_response_ratio_weight = 1.0e3;
            let cp = problem.evaluate(&xp, false).0;
            let cm = problem.evaluate(&xm, false).0;
            problem.pre_response_ratio_weight = 0.0;
            let c0p = problem.evaluate(&xp, false).0;
            let c0m = problem.evaluate(&xm, false).0;
            problem.pre_response_ratio_weight = 1.0e3;
            let fd = ((cp - c0p) - (cm - c0m)) / (2.0 * eps);
            let analytic = 0.5 * (taxed_ratio_grad[t] - plain_ratio_grad[t]);
            ratio_signal = ratio_signal.max(analytic.abs());
            assert!(
                (fd - analytic).abs() <= 2e-3 * (analytic.abs() + 1e-9),
                "ratio tap {t}: analytic={analytic} finite_diff={fd}"
            );
        }
        assert!(
            ratio_signal > 1e-4,
            "峰前能量比梯度应实际非零: {ratio_signal}"
        );
        problem.pre_response_ratio_weight = 0.0;
        problem.pre_response_ratio_target_db = Vec::new();
        problem.pre_response_weight = 8.0;
        problem.pre_response_quartic_weight = 100_000.0;

        // 直接按完整频谱重建 y_p 再算时域平方/四次矩，核对优化器真正加进 cost 的量；
        // 此回归可抓住只取最后一个频点或端点错误等“梯度自洽但不是物理波形”的缺陷。
        problem.pre_response_weight = 0.0;
        problem.pre_response_quartic_weight = 0.0;
        let plain_time = problem.evaluate(&xq, false).0;
        problem.pre_response_weight = 8.0;
        problem.pre_response_quartic_weight = 1.0e15;
        let taxed_time = problem.evaluate(&xq, false).0;
        let f = problem.fft.rfft(&xq);
        let cut = problem.pre_response_cut.min(problem.nfft);
        let mut expected_square = 0.0f64;
        let mut expected_quartic = 0.0f64;
        for p in 0..pw.len() {
            let half: Vec<Cx> = (0..bins)
                .map(|k| problem.lf[p][k] + problem.a[p][k] * f[k])
                .collect();
            let y_time = problem.fft.irfft(&half);
            expected_square += pw[p]
                * problem.quadratic_position_weights[p]
                * y_time[..cut].iter().map(|v| v * v).sum::<f64>();
            expected_quartic += pw[p] * y_time[..cut].iter().map(|v| v * v * v * v).sum::<f64>();
        }
        let expected_tax = 8.0 * expected_square + 1.0e15 * expected_quartic;
        let observed_tax = taxed_time - plain_time;
        assert!(expected_quartic > 0.0);
        assert!(
            (observed_tax - expected_tax).abs() <= 1e-10 * expected_tax.abs(),
            "完整时域波形的二次/四次矩实际代价不一致: observed={observed_tax} expected={expected_tax}"
        );
        // 四次项梯度不随二次座位掩码为0而丢失，且比值罚项可独立作用到二次掩码之外的座位。
        problem.pre_response_weight = 0.0;
        problem.pre_response_quartic_weight = 100_000.0;
        problem.pre_response_ratio_weight = 0.0;
        problem.quadratic_position_weights = vec![0.0, 0.9];
        problem.ratio_position_weights = vec![0.0, 0.0];
        let (_, zero_quad_grad) = problem.evaluate(&xq, true);
        let mut quartic_signal = 0.0f64;
        let last_tap = xq.len() - 1;
        for t in [0usize, 2.min(last_tap), last_tap] {
            let mut xp = xq.clone();
            let mut xm = xq.clone();
            xp[t] += eps;
            xm[t] -= eps;
            let fd =
                (problem.evaluate(&xp, false).0 - problem.evaluate(&xm, false).0) / (2.0 * eps);
            let analytic = 0.5 * zero_quad_grad[t];
            quartic_signal = quartic_signal.max(analytic.abs());
            assert!(
                (fd - analytic).abs() <= 2e-3 * (analytic.abs() + 1e-9),
                "quartic zero-mask tap {t}: analytic={analytic} finite_diff={fd}"
            );
        }
        assert!(quartic_signal > 1e-6);
        problem.pre_response_quartic_weight = 0.0;
        problem.pre_response_ratio_weight = 1.0e3;
        problem.pre_response_ratio_target_db = vec![0.0, 0.0];
        problem.quadratic_position_weights = vec![0.0, 0.0];
        problem.ratio_position_weights = vec![0.8, 0.3];
        let (_, ratio_mask_grad) = problem.evaluate(&xq, true);
        let mut ratio_mask_signal = 0.0f64;
        for t in [0usize, 2.min(last_tap), last_tap] {
            let mut xp = xq.clone();
            let mut xm = xq.clone();
            xp[t] += eps;
            xm[t] -= eps;
            let fd =
                (problem.evaluate(&xp, false).0 - problem.evaluate(&xm, false).0) / (2.0 * eps);
            let analytic = 0.5 * ratio_mask_grad[t];
            ratio_mask_signal = ratio_mask_signal.max(analytic.abs());
            assert!(
                (fd - analytic).abs() <= 2e-3 * (analytic.abs() + 1e-9),
                "ratio mask tap {t}: analytic={analytic} finite_diff={fd}"
            );
        }
        assert!(ratio_mask_signal > 1e-6);
    }

    #[test]
    fn direct_time_penalty_weights_require_finite_nonnegative_values() {
        for (pre, quartic) in [
            (-1.0, 0.0),
            (0.0, -1.0),
            (f64::NAN, 0.0),
            (0.0, f64::NAN),
            (f64::INFINITY, 1.0),
            (1.0, f64::INFINITY),
        ] {
            let (cfg, plants, xover, target, weights) = flat_cfg(2, 2);
            let lf = zero_lf(&cfg, 2);
            let initial = delayed_hf(&cfg, 2, 0.5);
            let options = SystemHfOptions {
                pre_response_weight: pre,
                pre_response_quartic_weight: quartic,
                pre_response_quadratic_seat_weights: Vec::new(),
                ..SystemHfOptions::default()
            };
            assert!(
                optimize_hf_system_response(
                    &plants, &cfg, &xover, &target, &weights, &lf, &initial, &options
                )
                .is_err(),
                "pre={pre}, quartic={quartic} 应被拒绝"
            );
        }
    }

    #[test]
    fn ratio_penalty_weight_and_targets_validate() {
        for (weight, targets) in [
            (-1.0, vec![-40.0, -40.0]),
            (f64::NAN, vec![-40.0, -40.0]),
            (f64::INFINITY, vec![-40.0, -40.0]),
            (1.0, vec![-40.0]),
            (1.0, vec![-40.0, f64::NAN]),
        ] {
            let (cfg, plants, xover, target, weights) = flat_cfg(2, 2);
            let lf = zero_lf(&cfg, 2);
            let initial = delayed_hf(&cfg, 2, 0.5);
            let options = SystemHfOptions {
                pre_response_ratio_weight: weight,
                pre_response_ratio_target_db: targets,
                ..SystemHfOptions::default()
            };
            assert!(
                optimize_hf_system_response(
                    &plants, &cfg, &xover, &target, &weights, &lf, &initial, &options
                )
                .is_err(),
                "ratio weight={weight} 非法时应被拒绝"
            );
        }
        let (cfg, plants, xover, target, weights) = flat_cfg(2, 2);
        let lf = zero_lf(&cfg, 2);
        let initial = delayed_hf(&cfg, 2, 0.5);
        let options = SystemHfOptions {
            pre_response_ratio_weight: 0.0,
            pre_response_ratio_target_db: Vec::new(),
            ..SystemHfOptions::default()
        };
        assert!(optimize_hf_system_response(
            &plants, &cfg, &xover, &target, &weights, &lf, &initial, &options
        )
        .is_ok());
    }

    #[test]
    fn ratio_target_shift_must_be_finite() {
        for shift in [
            vec![f64::NAN],
            vec![-1.0, f64::INFINITY],
            vec![f64::NEG_INFINITY, -1.0, -2.0],
        ] {
            let (cfg, plants, xover, target, weights) = flat_cfg(2, 2);
            let lf = zero_lf(&cfg, 2);
            let initial = delayed_hf(&cfg, 2, 0.5);
            let options = SystemHfOptions {
                pre_response_ratio_target_shift_db: shift.clone(),
                ..SystemHfOptions::default()
            };
            assert!(
                optimize_hf_system_response(
                    &plants, &cfg, &xover, &target, &weights, &lf, &initial, &options
                )
                .is_err(),
                "ratio target shift={shift:?} 非有限时应被拒绝"
            );
        }
    }

    #[test]
    fn ratio_seat_weights_require_matching_positions_nonnegative_and_nonzero() {
        for bad in [
            vec![1.0],
            vec![1.0, 2.0, 3.0],
            vec![-0.1, 1.0],
            vec![f64::NAN, 1.0],
            vec![f64::INFINITY, 1.0],
            vec![0.0, 0.0],
        ] {
            let (cfg, plants, xover, target, weights) = flat_cfg(2, 2);
            let lf = zero_lf(&cfg, 2);
            let initial = delayed_hf(&cfg, 2, 0.5);
            let options = SystemHfOptions {
                pre_response_ratio_weight: 1.0,
                pre_response_ratio_target_db: vec![-40.0, -40.0],
                pre_response_ratio_seat_weights: bad.clone(),
                ..SystemHfOptions::default()
            };
            assert!(
                optimize_hf_system_response(
                    &plants, &cfg, &xover, &target, &weights, &lf, &initial, &options
                )
                .is_err(),
                "ratio seat weights={bad:?} 非法时应被拒绝"
            );
        }
        let (cfg, plants, xover, target, weights) = flat_cfg(2, 2);
        let lf = zero_lf(&cfg, 2);
        let initial = delayed_hf(&cfg, 2, 0.5);
        let options = SystemHfOptions {
            pre_response_ratio_weight: 1.0,
            pre_response_ratio_target_db: vec![-40.0, -40.0],
            pre_response_ratio_seat_weights: vec![1.0, 0.0],
            ..SystemHfOptions::default()
        };
        assert!(optimize_hf_system_response(
            &plants, &cfg, &xover, &target, &weights, &lf, &initial, &options
        )
        .is_ok());
    }

    #[test]
    fn quadratic_seat_weights_require_matching_positions_nonnegative_and_nonzero() {
        for bad in [
            vec![1.0],
            vec![1.0, 2.0, 3.0],
            vec![-0.1, 1.0],
            vec![f64::NAN, 1.0],
            vec![f64::INFINITY, 1.0],
            vec![0.0, 0.0],
        ] {
            let (cfg, plants, xover, target, weights) = flat_cfg(2, 2);
            let lf = zero_lf(&cfg, 2);
            let initial = delayed_hf(&cfg, 2, 0.5);
            let options = SystemHfOptions {
                pre_response_quadratic_seat_weights: bad,
                ..SystemHfOptions::default()
            };
            assert!(optimize_hf_system_response(
                &plants, &cfg, &xover, &target, &weights, &lf, &initial, &options
            )
            .is_err());
        }
        let (cfg, plants, xover, target, weights) = flat_cfg(2, 2);
        let lf = zero_lf(&cfg, 2);
        let initial = delayed_hf(&cfg, 2, 0.5);
        let targeted = SystemHfOptions {
            pre_response_weight: 2000.0,
            pre_response_quadratic_seat_weights: vec![0.0, 1.0],
            ..SystemHfOptions::default()
        };
        assert!(optimize_hf_system_response(
            &plants, &cfg, &xover, &target, &weights, &lf, &initial, &targeted
        )
        .is_ok());
    }

    #[test]
    fn smoothed_log_absolute_penalty_lowers_positional_mean_absolute_deviation() {
        let (cfg, plants, xover, target, weights) = flat_cfg(2, 2);
        let mut plants = plants;
        let ref_mag = plants.positions[0].h[0][0].norm();
        for k in 0..plants.bins() {
            plants.positions[1].h[0][k] = plants.positions[0].h[0][k] * 0.65;
            plants.positions[1].h[1][k] = plants.positions[0].h[1][k] * 0.65;
        }
        assert!(ref_mag > 0.0);
        let lf = zero_lf(&cfg, 2);
        let initial = delayed_hf(&cfg, 2, 0.5);
        let base_opts = SystemHfOptions {
            max_iterations: 400,
            tolerance: 1e-9,
            regularization: 1e-12,
            gain_penalty: 20.0,
            pre_window_samples: 0,
            log_mag_weight: 0.0,
            mag_dispersion_weight: 0.0,
            log_abs_weight: 0.0,
            phase_rms_weight: 0.0,
            pre_response_weight: 0.0,
            pre_response_quartic_weight: 0.0,
            pre_response_quadratic_seat_weights: Vec::new(),
            pre_response_ratio_weight: 0.0,
            pre_response_ratio_target_db: Vec::new(),
            pre_response_ratio_seat_weights: Vec::new(),
            pre_response_ratio_target_shift_db: Vec::new(),
        };
        let plain = optimize_hf_system_response(
            &plants, &cfg, &xover, &target, &weights, &lf, &initial, &base_opts,
        )
        .unwrap();
        let weighted = optimize_hf_system_response(
            &plants,
            &cfg,
            &xover,
            &target,
            &weights,
            &lf,
            &initial,
            &SystemHfOptions {
                log_abs_weight: 20.0,
                ..base_opts
            },
        )
        .unwrap();
        let m_plain = crate::metrics::evaluate_band(
            &cfg,
            &plants,
            &plain.total,
            &target,
            (250.0, 16_000.0),
            "HF",
        );
        let m_weighted = crate::metrics::evaluate_band(
            &cfg,
            &plants,
            &weighted.total,
            &target,
            (250.0, 16_000.0),
            "HF",
        );
        let plain_metric = m_plain.mag_mean_abs_dev_db;
        let weighted_metric = m_weighted.mag_mean_abs_dev_db;
        assert!(
            weighted_metric < plain_metric,
            "dB L1 辅助罚项应降低与质量门同口径的逐位置幅度偏差：plain={plain_metric} weighted={weighted_metric}"
        );
        assert!(
            weighted_metric < plain_metric - 0.01,
            "构造的两位置幅度失配应能被 L1 罚项压低：plain={plain_metric} weighted={weighted_metric}"
        );
    }

    #[test]
    fn system_hf_optimizer_lowers_unified_objective_on_multiposition_case() {
        let (cfg, plants, xover, target, weights) = flat_cfg(1, 2);
        let lf = zero_lf(&cfg, 1);
        let initial = delayed_hf(&cfg, 1, 0.5);
        let options = SystemHfOptions {
            max_iterations: 240,
            tolerance: 1e-10,
            regularization: 1e-12,
            gain_penalty: 20.0,
            pre_window_samples: 0,
            log_mag_weight: 0.0,
            mag_dispersion_weight: 0.0,
            log_abs_weight: 0.0,
            phase_rms_weight: 0.0,
            pre_response_weight: 0.0,
            pre_response_quartic_weight: 0.0,
            pre_response_quadratic_seat_weights: Vec::new(),
            pre_response_ratio_weight: 0.0,
            pre_response_ratio_target_db: Vec::new(),
            pre_response_ratio_seat_weights: Vec::new(),
            pre_response_ratio_target_shift_db: Vec::new(),
        };
        let out = optimize_hf_system_response(
            &plants, &cfg, &xover, &target, &weights, &lf, &initial, &options,
        )
        .unwrap();
        assert!(out.candidate_anchored, "主峰必须锁在声明 D");
        assert_eq!(out.candidate_peak_indices, out.lane_anchors);
        assert!(
            out.improved,
            "系统级优化应降低统一目标：before={:?} after={:?}",
            out.before.j_total, out.objective.j_total
        );
        assert!(out.objective.j_total < out.before.j_total);
        assert!(out.candidate_anchored);
        let peak_lane = out
            .solution
            .fir
            .iter()
            .map(|f| {
                f.iter()
                    .enumerate()
                    .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
                    .unwrap()
                    .0
            })
            .collect::<Vec<_>>();
        assert_eq!(peak_lane, out.lane_anchors);
    }

    #[test]
    fn system_hf_optimizer_enforces_declared_pre_window_support() {
        let (cfg, plants, xover, target, weights) = flat_cfg(1, 1);
        let lf = zero_lf(&cfg, 1);
        let initial = delayed_hf(&cfg, 1, 0.5);
        let pre = 12usize;
        let options = SystemHfOptions {
            max_iterations: 120,
            tolerance: 1e-10,
            regularization: 1e-12,
            gain_penalty: 20.0,
            pre_window_samples: pre,
            log_mag_weight: 0.0,
            mag_dispersion_weight: 0.0,
            log_abs_weight: 0.0,
            phase_rms_weight: 0.0,
            pre_response_weight: 0.0,
            pre_response_quartic_weight: 0.0,
            pre_response_quadratic_seat_weights: Vec::new(),
            pre_response_ratio_weight: 0.0,
            pre_response_ratio_target_db: Vec::new(),
            pre_response_ratio_seat_weights: Vec::new(),
            pre_response_ratio_target_shift_db: Vec::new(),
        };
        let out = optimize_hf_system_response(
            &plants, &cfg, &xover, &target, &weights, &lf, &initial, &options,
        )
        .unwrap();
        if out.improved {
            let start = out.lane_anchors[0] - pre;
            assert!(out.solution.fir[0][..start].iter().all(|v| *v == 0.0));
        }
        assert!(out.candidate_anchored);
    }

    #[test]
    fn system_hf_optimizer_rejects_unsupported_inputs() {
        let (cfg, plants, xover, target, weights) = flat_cfg(1, 1);
        let lf = zero_lf(&cfg, 1);
        let initial = delayed_hf(&cfg, 1, 0.5);
        let mut bad = SystemHfOptions::default();
        bad.max_iterations = 0;
        assert!(optimize_hf_system_response(
            &plants, &cfg, &xover, &target, &weights, &lf, &initial, &bad
        )
        .is_err());
        let mut bad_cfg = cfg.clone();
        bad_cfg.target_delay = bad_cfg.hf_taps;
        assert!(optimize_hf_system_response(
            &plants,
            &bad_cfg,
            &xover,
            &target,
            &weights,
            &lf,
            &initial,
            &SystemHfOptions::default()
        )
        .is_err());
        let mut bad_initial = initial.clone();
        bad_initial.mode = HfMode::Peq;
        assert!(optimize_hf_system_response(
            &plants,
            &cfg,
            &xover,
            &target,
            &weights,
            &lf,
            &bad_initial,
            &SystemHfOptions::default()
        )
        .is_err());
    }

    #[test]
    fn alternating_system_blocks_strictly_lower_unified_objective() {
        let (cfg, plants, xover, target, weights) = flat_cfg(1, 3);
        let initial_lf = zero_lf(&cfg, 1);
        let initial_hf = delayed_hf(&cfg, 1, 0.5);
        let hf_options = SystemHfOptions {
            max_iterations: 160,
            tolerance: 1e-8,
            regularization: 1e-10,
            gain_penalty: 10.0,
            pre_window_samples: 0,
            log_mag_weight: 0.0,
            mag_dispersion_weight: 0.0,
            log_abs_weight: 0.0,
            phase_rms_weight: 0.0,
            pre_response_weight: 0.0,
            pre_response_quartic_weight: 0.0,
            pre_response_quadratic_seat_weights: Vec::new(),
            pre_response_ratio_weight: 0.0,
            pre_response_ratio_target_db: Vec::new(),
            pre_response_ratio_seat_weights: Vec::new(),
            pre_response_ratio_target_shift_db: Vec::new(),
        };
        let joint_opts = JointOptions {
            lf_taps: cfg.lf_taps,
            hf_taps: cfg.hf_taps,
            hf_mode: HfMode::Fir,
            hf_phase: PhaseMode::Mixed,
            lf_max_iterations: 20,
            lf_tolerance: 1e-6,
            joint_rounds: 1,
            ..JointOptions::from_config(&cfg)
        };
        let out = optimize_system_hf_lf_alternating(
            &plants,
            &cfg,
            &xover,
            &target,
            &weights,
            &initial_lf,
            &initial_hf,
            &hf_options,
            &joint_opts,
            2,
        )
        .unwrap();
        assert!(out.improved(), "交替后统一 J 必须低于初始解");
        assert!(out.hf_updates >= 1, "至少应接受一次系统级 HF 块更新");
        assert!(out.lf_updates >= 1, "固定 HF 的 LF 块也应严格降低统一 J");
        assert_eq!(
            out.objective_history.len(),
            out.hf_updates + out.lf_updates + 1
        );
        assert_eq!(out.objective_history[0], out.baseline_objective.j_total);
        let final_total = total_response(&plants, &out.lf, &out.hf, &xover, &cfg).unwrap();
        let final_obj = objective_from_total(&plants, &cfg, &target, &weights, &final_total);
        assert_eq!(out.objective.j_total, final_obj.j_total);
    }
}
