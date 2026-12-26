//! 跨扬声器 HF 矩阵（对角校准之外的架构选项）的频域可达性预言机。
//!
//! 这里**不是**可执行 FIR 方案，也不改变生产分频支路架构：它暂时去掉
//! 抽头长度、因果性、共同主峰延迟与前振铃限制，对每个内容输入、每个频点
//! 求解跨扬声器复增益矩阵 `W_HF[s][i][k]` 的多位置加权复数最小二乘，再对每个
//! `|W_HF[s][i][k]|` 做 `weights.hf_max_gain_db` 径向限幅，用来量化“若允许 HF
//! 跨扬声器混合，系统幅度/相位门是否还有可达空间”。预言机解忽略时域 FIR 实现、
//! 因果性、共同主峰延迟与 Dirac 预响应；限幅后是可行频域点而非最优，结果只是乐观边界。

use anyhow::{bail, Result};

use crate::crossover::Crossover;
use crate::linalg::Cx;
use crate::model::{
    total_response, DualRateConfig, HfMode, HfSolution, LfSolution, PhaseMode, PlantSet,
    TargetCurve, TotalResponse, Weights,
};

/// 无约束跨扬声器 HF 复增益预言机结果。
#[derive(Clone, Debug)]
pub struct HfMatrixOracle {
    /// 用预言机 HF 贡献替换后的完整系统响应（仅用于指标/目标评估）。
    pub total: TotalResponse,
    /// 无约束频域复增益 `[输入 i][HF 扬声器 s][bin]`（仅 i < n_inputs 且 s < n_hf_speakers）。
    pub gains: Vec<Vec<Vec<Cx>>>,
    /// 所有求解频点上 |W| 的最大 dB（每项已径向限幅到 `weights.hf_max_gain_db`）。
    pub max_gain_db_all: f64,
    /// 仅 `weights.hf_cap_band` 内 |W| 的最大 dB（同一限幅后）。
    pub max_gain_db_cap_band: f64,
}

fn solve_complex_system(mut a: Vec<Vec<Cx>>, mut b: Vec<Cx>) -> Option<Vec<Cx>> {
    let n = b.len();
    for col in 0..n {
        let mut pivot = col;
        let mut best = a[col][col].norm_sqr();
        for row in (col + 1)..n {
            let v = a[row][col].norm_sqr();
            if v > best {
                best = v;
                pivot = row;
            }
        }
        if !best.is_finite() || best <= 1e-30 {
            return None;
        }
        if pivot != col {
            a.swap(col, pivot);
            b.swap(col, pivot);
        }
        let diag = a[col][col];
        for row in (col + 1)..n {
            let factor = a[row][col] / diag;
            if factor.norm_sqr() == 0.0 {
                continue;
            }
            for k in col..n {
                let v = factor * a[col][k];
                a[row][k] -= v;
            }
            let v = factor * b[col];
            b[row] -= v;
        }
    }
    let mut x = vec![Cx::new(0.0, 0.0); n];
    for row in (0..n).rev() {
        let mut sum = b[row];
        for k in (row + 1)..n {
            sum -= a[row][k] * x[k];
        }
        x[row] = sum / a[row][row];
        if !x[row].re.is_finite() || !x[row].im.is_finite() {
            return None;
        }
    }
    Some(x)
}

/// 固定 LF 解，求每个内容输入/频点的跨扬声器 HF 复数最小二乘增益，并按
/// `weights.hf_max_gain_db` 对每个增益的模逐项径向限幅（限幅后非最优点）。
///
/// `regularization` 为相对各法方程对角均值尺度的 Tikhonov 系数，必须有限且 >= 0；
/// 矩阵奇异时返回错误，绝不输出 NaN/Inf。调用方必须把结果标为预言机边界，
/// 不可导出为 FIR、方案或宣称生产/Dirac 合格。
pub fn cross_speaker_hf_frequency_oracle(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    target: &TargetCurve,
    weights: &Weights,
    lf: &LfSolution,
    regularization: f64,
) -> Result<HfMatrixOracle> {
    plants.validate(cfg)?;
    if !regularization.is_finite() || regularization < 0.0 {
        bail!("regularization 必须为有限非负数");
    }
    let n_hf = plants.n_hf_speakers;
    let n_i = plants.n_inputs;
    if n_hf == 0 {
        bail!("跨扬声器 HF 预言机要求 n_hf_speakers > 0");
    }
    if !weights.hf_max_gain_db.is_finite() {
        bail!("hf_max_gain_db 必须有限");
    }
    let cap_mag = 10f64.powf(weights.hf_max_gain_db / 20.0);
    if !cap_mag.is_finite() || cap_mag <= 0.0 {
        bail!("HF 增益上限非法");
    }
    if n_hf > n_i || n_hf > plants.n_speakers {
        bail!(
            "n_hf_speakers={n_hf} 必须 <= n_inputs={n_i} 且 <= n_speakers={}",
            plants.n_speakers
        );
    }
    let hf_zero = HfSolution {
        mode: HfMode::Fir,
        phase: PhaseMode::Mixed,
        fir: vec![vec![0.0; cfg.hf_taps]; n_hf],
        peq: vec![Vec::new(); n_hf],
    };
    let base = total_response(plants, lf, &hf_zero, xover, cfg)?;
    let bins = cfg.bins();
    let n_p = plants.n_positions();
    let freqs = cfg.freqs();
    let t = target.complex(cfg);
    let pw = plants.position_weights();
    let mut gains = vec![vec![vec![Cx::new(0.0, 0.0); bins]; n_hf]; n_i];
    let mut hf_out = vec![vec![vec![Cx::new(0.0, 0.0); bins]; n_i]; n_p];
    let mut total = base.clone();
    for i in 0..n_hf {
        for k in 0..bins {
            let mut m = vec![vec![Cx::new(0.0, 0.0); n_hf]; n_hf];
            let mut rhs = vec![Cx::new(0.0, 0.0); n_hf];
            for p in 0..n_p {
                let wp = pw[p];
                let residual = t[k] - base.lf[p][i][k];
                let cols: Vec<Cx> = (0..n_hf)
                    .map(|s| base.c_hp[k] * plants.positions[p].h[s][k])
                    .collect();
                for s in 0..n_hf {
                    rhs[s] += cols[s].conj() * residual * wp;
                    for q in 0..n_hf {
                        m[s][q] += cols[s].conj() * cols[q] * wp;
                    }
                }
            }
            let trace = (0..n_hf).map(|s| m[s][s].re).sum::<f64>();
            let scale = trace / n_hf as f64;
            if !scale.is_finite() {
                bail!("输入 {i} bin {k} 跨扬声器 HF 法方程尺度非有限");
            }
            // C_HP 在极低频/DC 可为零：该频点所有列均为零，无任何可调自由度，保持零增益。
            let w = if scale <= f64::MIN_POSITIVE {
                vec![Cx::new(0.0, 0.0); n_hf]
            } else {
                // 归一化到单位平均对角，避免极低频 C_HP 很小时的绝对阈值误判与数值消去。
                let inv_scale = 1.0 / scale;
                for s in 0..n_hf {
                    rhs[s] *= inv_scale;
                    for q in 0..n_hf {
                        m[s][q] *= inv_scale;
                    }
                    m[s][s].re += regularization;
                }
                let Some(w) = solve_complex_system(m, rhs) else {
                    bail!(
                        "输入 {i} bin {k} 跨扬声器 HF 法方程奇异；提高 regularization 或报告不可行"
                    );
                };
                w
            };
            for s in 0..n_hf {
                let w = if w[s].norm() > cap_mag {
                    w[s] * (cap_mag / w[s].norm())
                } else {
                    w[s]
                };
                gains[i][s][k] = w;
            }
            for p in 0..n_p {
                let mut y = Cx::new(0.0, 0.0);
                for s in 0..n_hf {
                    y += base.c_hp[k] * plants.positions[p].h[s][k] * gains[i][s][k];
                }
                hf_out[p][i][k] = y;
                total.total[p][i][k] = total.lf[p][i][k] + y;
            }
        }
    }
    total.hf = hf_out;
    let mut max_all = 0.0f64;
    let mut max_cap = 0.0f64;
    let (f_lo, f_hi) = weights.hf_cap_band;
    for i in 0..n_hf {
        for s in 0..n_hf {
            for k in 0..bins {
                let db = 20.0 * gains[i][s][k].norm().max(1e-30).log10();
                if !db.is_finite() {
                    bail!("输入 {i} 扬声器 {s} bin {k} 预言机增益非有限");
                }
                max_all = max_all.max(db);
                if freqs[k] >= f_lo && freqs[k] <= f_hi {
                    max_cap = max_cap.max(db);
                }
            }
        }
    }
    Ok(HfMatrixOracle {
        total,
        gains,
        max_gain_db_all: max_all,
        max_gain_db_cap_band: max_cap,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::evaluate_system;
    use crate::model::{PositionPlant, Weights};

    fn simple_fixture(
        n_hf: usize,
        n_pos: usize,
    ) -> (
        DualRateConfig,
        PlantSet,
        Crossover,
        TargetCurve,
        Weights,
        LfSolution,
    ) {
        let cfg = DualRateConfig {
            nfft: 512,
            lf_factor: 16,
            lf_taps: 8,
            hf_taps: 96,
            target_delay: 24,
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
        let lf = LfSolution {
            taps: cfg.lf_taps,
            filters: vec![vec![vec![0.0; cfg.lf_taps]; n_hf]; n_hf],
        };
        (cfg, plants, xover, target, weights, lf)
    }

    #[test]
    fn frequency_oracle_fits_single_position_and_is_finite() {
        let (cfg, plants, xover, target, weights, lf) = simple_fixture(2, 1);
        let o =
            cross_speaker_hf_frequency_oracle(&plants, &cfg, &xover, &target, &weights, &lf, 1e-12)
                .unwrap();
        let metrics = evaluate_system(&cfg, &plants, &o.total, &target);
        let hf = &metrics[2];
        assert!(
            hf.rms_complex_err_db < -50.0,
            "HF oracle RMS={}",
            hf.rms_complex_err_db
        );
        assert!(o.max_gain_db_cap_band.is_finite());
        assert!(o.total.total[0][0]
            .iter()
            .all(|v| v.re.is_finite() && v.im.is_finite()));
    }

    #[test]
    fn frequency_oracle_rejects_bad_inputs() {
        let (cfg, plants, xover, target, weights, lf) = simple_fixture(2, 1);
        assert!(cross_speaker_hf_frequency_oracle(
            &plants, &cfg, &xover, &target, &weights, &lf, -1.0
        )
        .is_err());
        let mut no_hf = plants.clone();
        no_hf.n_hf_speakers = 0;
        assert!(cross_speaker_hf_frequency_oracle(
            &no_hf, &cfg, &xover, &target, &weights, &lf, 1e-9
        )
        .is_err());
    }
}
