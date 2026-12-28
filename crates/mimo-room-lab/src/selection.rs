//! 拟合内部轮流留一，或固定线性组合。均不按外层成绩拼接滤波器。
use anyhow::{ensure, Result};
use serde::Serialize;

use crate::adapt::{
    blend_with_identity, guard_fit, identity_lf, shorten_from_measurements, solution_digest,
    TRIAL_V1_IDENTITY_BLEND,
};
use crate::{
    edc50_db, first_arrival_sample, replay_lf, solve_from_measurements, FrozenLf, PositionRole,
    SolveInput, FS_HZ,
};

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Strategy {
    Flat,
    Guarded,
    Identity,
}

impl Strategy {
    fn solve(self, fit: &SolveInput) -> Result<FrozenLf> {
        match self {
            Self::Flat => {
                blend_with_identity(fit, &solve_from_measurements(fit)?, TRIAL_V1_IDENTITY_BLEND)
            }
            Self::Guarded => guard_fit(fit, &shorten_from_measurements(fit)?),
            Self::Identity => identity_lf(fit),
        }
    }
}

#[derive(Debug, PartialEq, Serialize)]
pub struct Fold {
    position: String,
    flat_g_db: Vec<f64>,
    guarded_g_db: Vec<f64>,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct Selection {
    pub folds: Vec<Fold>,
    pub selected: Strategy,
}

fn select(mut flat: Vec<f64>, mut guarded: Vec<f64>) -> Strategy {
    fn eligible(values: &mut [f64]) -> Option<f64> {
        values.sort_by(f64::total_cmp);
        let n = values.len();
        (values[0] >= -1.0).then(|| (values[n / 2] + values[(n - 1) / 2]) * 0.5)
    }
    match (eligible(&mut flat), eligible(&mut guarded)) {
        (None, None) => Strategy::Identity,
        (Some(a), Some(b)) if b > a => Strategy::Guarded,
        (Some(_), _) => Strategy::Flat,
        (None, Some(_)) => Strategy::Guarded,
    }
}

fn predict(
    fit: &SolveInput,
    p: usize,
    baseline: &[Vec<f64>],
    strategy: Strategy,
) -> Result<Vec<f64>> {
    let y = replay_lf(fit, &strategy.solve(fit)?, p)?;
    baseline
        .iter()
        .zip(y)
        .enumerate()
        .map(|(i, (before, after))| {
            let start = first_arrival_sample(before, 0.05)
                .ok_or_else(|| anyhow::anyhow!("留一位置无基线"))?;
            ensure!(fit.irs[p][i].len() > start + 2400, "留一位置录回不足 50 ms");
            let g = edc50_db(before, FS_HZ, start, 0.05)? - edc50_db(&after, FS_HZ, start, 0.05)?;
            ensure!(g.is_finite(), "留一分数非法");
            Ok(g)
        })
        .collect()
}

/// 内层用频域预测，选定后用全部四个拟合点重算；外层另走冻结的时域重放。
pub fn choose(input: &SolveInput) -> Result<(Selection, FrozenLf)> {
    ensure!(input.positions.len() == input.irs.len(), "位置与响应数不符");
    let (positions, irs): (Vec<_>, Vec<_>) = input
        .positions
        .iter()
        .zip(&input.irs)
        .filter(|(p, _)| p.role == PositionRole::Fit && p.weight > 0.)
        .map(|(p, ir)| (p.clone(), ir.clone()))
        .unzip();
    ensure!(positions.len() == 4, "四折留一要求四个正权拟合点");
    let mut fit = SolveInput {
        speakers: input.speakers.clone(),
        positions,
        irs,
        system: input.system.clone(),
        fs_hz: input.fs_hz,
    };
    fit.validate()?;
    let mut folds = Vec::new();
    for p in 0..fit.positions.len() {
        fit.positions[p].role = PositionRole::Check;
        let baseline = replay_lf(&fit, &identity_lf(&fit)?, p)?;
        folds.push(Fold {
            position: fit.positions[p].id.clone(),
            flat_g_db: predict(&fit, p, &baseline, Strategy::Flat)?,
            guarded_g_db: predict(&fit, p, &baseline, Strategy::Guarded)?,
        });
        fit.positions[p].role = PositionRole::Fit;
    }
    let selected = select(
        folds
            .iter()
            .flat_map(|f| f.flat_g_db.iter().copied())
            .collect(),
        folds
            .iter()
            .flat_map(|f| f.guarded_g_db.iter().copied())
            .collect(),
    );
    let frozen = selected.solve(&fit)?;
    Ok((Selection { folds, selected }, frozen))
}

/// 两个解来自同一输入。raw 是尚未与单位阵混合的公共目标解。
pub(crate) fn compose(raw: &FrozenLf, guarded: &FrozenLf) -> Result<FrozenLf> {
    let a = TRIAL_V1_IDENTITY_BLEND;
    mix(raw, guarded, &vec![1.0 - a; raw.solution.filters.len()], a)
}

/// 匹配拟合点的低通声压，不使用任何检查点，也不优化外层 EDC。
pub(crate) fn relative(input: &SolveInput, raw: &FrozenLf, guarded: &FrozenLf) -> Result<FrozenLf> {
    input.validate()?;
    let mut energy = vec![[0.; 2]; input.system.n_inputs];
    for (p, pos) in input.positions.iter().enumerate() {
        if pos.role != PositionRole::Fit || pos.weight == 0. {
            continue;
        }
        for (j, fir) in [raw, guarded].into_iter().enumerate() {
            for (total, ir) in energy.iter_mut().zip(replay_lf(input, fir, p)?) {
                total[j] += pos.weight * ir.iter().map(|v| v * v).sum::<f64>();
            }
        }
    }
    let mut scales = Vec::new();
    for [common, independent] in energy {
        let k = 0.5 * (independent / common).sqrt();
        ensure!(k.is_finite() && k > 0., "公共或独立分量能量非法");
        scales.push(k);
    }
    mix(raw, guarded, &scales, 1.)
}

fn mix(raw: &FrozenLf, guarded: &FrozenLf, scales: &[f64], a: f64) -> Result<FrozenLf> {
    ensure!(
        raw.digest == solution_digest(&raw.solution)
            && guarded.digest == solution_digest(&guarded.solution),
        "组合前 FIR 已变化"
    );
    ensure!(
        raw.cfg.fs == guarded.cfg.fs
            && raw.cfg.fc_hz == guarded.cfg.fc_hz
            && raw.cfg.lf_factor == guarded.cfg.lf_factor
            && raw.solution.taps == guarded.solution.taps
            && raw.solution.filters.len() == guarded.solution.filters.len(),
        "组合矩阵配置不同"
    );
    let mut combined = raw.clone();
    for (row, other) in combined
        .solution
        .filters
        .iter_mut()
        .zip(&guarded.solution.filters)
    {
        ensure!(
            row.len() == other.len() && row.len() == scales.len(),
            "组合列数不符"
        );
        for ((fir, correction), &k) in row.iter_mut().zip(other).zip(scales) {
            ensure!(fir.len() == correction.len(), "组合抽头长度不符");
            for (w, &v) in fir.iter_mut().zip(correction) {
                *w = k * *w + a * v;
                ensure!(w.is_finite(), "组合抽头非有限");
            }
        }
    }
    combined.digest = solution_digest(&combined.solution);
    combined.solve_note = format!(
        "composite guarded_weight={a} common_weights={scales:?} flat=({}) guarded=({})",
        raw.solve_note, guarded.solve_note
    );
    Ok(combined)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn common_drive_is_relative_to_the_fit_signal_not_the_ir_units() {
        let mut input =
            crate::scene::render_solve_input(&crate::scene::furnished_scene(6), 0.001).unwrap();
        for row in &mut input.irs {
            for ir in row {
                *ir = vec![0.; 5000];
                ir[100] = 1.;
            }
        }
        let guarded = identity_lf(&input).unwrap();
        let first = relative(&input, &guarded, &guarded).unwrap();
        assert!((first.solution.filters[0][0][0] - 1.5).abs() < 1e-12);
        let mut scaled = guarded.clone();
        for (i, row) in scaled.solution.filters.iter_mut().enumerate() {
            row[i][0] *= 0.25;
        }
        scaled.digest = solution_digest(&scaled.solution);
        for row in &mut input.irs {
            for ir in row {
                ir[100] *= 4.;
            }
        }
        input.irs[4][0][3000] = 1e6;
        assert_eq!(
            first.digest,
            relative(&input, &scaled, &guarded).unwrap().digest
        );
    }

    #[test]
    fn composite_uses_the_whole_guarded_matrix_instead_of_dry_identity() {
        let cfg = khaen_dualrate_cal::DualRateConfig::default();
        let solution = khaen_dualrate_cal::LfSolution::identity(&cfg, 2, 2);
        let mut raw = FrozenLf {
            cfg,
            digest: crate::adapt::solution_digest(&solution),
            solution,
            solve_note: String::new(),
        };
        let mut guarded = raw.clone();
        guarded.solution.filters[0][1][511] = -0.3;
        guarded.digest = crate::adapt::solution_digest(&guarded.solution);
        let combined = compose(&raw, &guarded).unwrap();
        assert_eq!(combined.solution.filters[0][0][0], 1.);
        assert!((combined.solution.filters[0][1][511] + 0.045).abs() < 1e-12);
        assert_eq!(
            combined.digest,
            crate::adapt::solution_digest(&combined.solution)
        );
        raw.solution.filters[0][0][0] = 0.;
        assert!(compose(&raw, &guarded).is_err());
    }

    #[test]
    fn rejects_regression_and_breaks_ties_without_check_scores() {
        assert_eq!(select(vec![-1.01, 9.], vec![-1., 2.]), Strategy::Guarded);
        assert_eq!(select(vec![-1.01, 9.], vec![-1.1, 2.]), Strategy::Identity);
        assert_eq!(select(vec![1., 2.], vec![0., 3.]), Strategy::Flat);
        assert_eq!(select(vec![1., 2.], vec![2., 3.]), Strategy::Guarded);
    }
}
