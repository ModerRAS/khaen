//! 时域评分。EDC 的分母是 t0 之后的能量，不按每条波形的最大峰重找 t0。

use anyhow::{bail, Result};

/// `t0` 之后 `tail_s` 的剩余能量，相对 `t0` 之后总能量，单位 dB。
pub fn edc50_db(ir: &[f64], fs_hz: f64, t0: usize, tail_s: f64) -> Result<f64> {
    if ir.is_empty() {
        bail!("空冲激响应不能评分");
    }
    if t0 >= ir.len() {
        bail!("t0 超出冲激响应长度");
    }
    if !(fs_hz > 0.0 && tail_s > 0.0) {
        bail!("评分参数非法");
    }
    let tail = ((tail_s * fs_hz).round() as usize).max(1);
    let start_tail = (t0 + tail).min(ir.len());
    let mut total = 0.0;
    let mut remain = 0.0;
    for (n, &v) in ir.iter().enumerate().skip(t0) {
        let e = v * v;
        total += e;
        if n >= start_tail {
            remain += e;
        }
    }
    if total <= 0.0 {
        bail!("t0 之后没有能量");
    }
    let ratio = (remain / total).max(1e-30);
    Ok(10.0 * ratio.log10())
}

/// 基线 EDC50 减候选 EDC50，正数表示拖尾更短。
pub fn improvement_g(baseline_edc50_db: f64, candidate_edc50_db: f64) -> f64 {
    baseline_edc50_db - candidate_edc50_db
}

/// 用拟合点稳态能量算一次公共增益，使候选与基线响度一致。
pub fn common_gain(baseline: &[f64], candidate: &[f64], t0: usize) -> Result<f64> {
    let e0 = energy_from(baseline, t0)?;
    let e1 = energy_from(candidate, t0)?;
    if e1 <= 0.0 {
        bail!("候选在 t0 之后没有能量");
    }
    Ok((e0 / e1).sqrt())
}

pub fn apply_gain(ir: &[f64], gain: f64) -> Vec<f64> {
    ir.iter().map(|v| v * gain).collect()
}

/// 预先登记的到达时刻：第一个超过峰值给定比例的样本。
pub fn first_arrival_sample(ir: &[f64], rel_threshold: f64) -> Option<usize> {
    let peak = ir.iter().fold(0.0_f64, |m, v| m.max(v.abs()));
    if peak <= 0.0 {
        return None;
    }
    let thr = peak * rel_threshold;
    ir.iter().position(|v| v.abs() >= thr)
}

fn energy_from(ir: &[f64], t0: usize) -> Result<f64> {
    if t0 >= ir.len() {
        bail!("t0 超出长度");
    }
    Ok(ir[t0..].iter().map(|v| v * v).sum())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_equal_pulses_edc50_is_minus_3db() {
        let fs = 48_000.0;
        let mut ir = vec![0.0; 48_000];
        ir[100] = 1.0;
        ir[100 + 2880] = 1.0; // 60 ms later
        let edc = edc50_db(&ir, fs, 100, 0.050).unwrap();
        assert!((edc - (-3.0103)).abs() < 0.01, "edc={edc}");
    }

    #[test]
    fn half_amplitude_does_not_change_edc() {
        let fs = 48_000.0;
        let mut a = vec![0.0; 8_000];
        a[10] = 1.0;
        a[10 + 2880] = 0.5;
        let mut b = a.clone();
        for v in &mut b {
            *v *= 0.5;
        }
        let ea = edc50_db(&a, fs, 10, 0.050).unwrap();
        let eb = edc50_db(&b, fs, 10, 0.050).unwrap();
        assert!((ea - eb).abs() < 1e-12);
    }
}
