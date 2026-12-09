//! 峰单元 / 谷单元：以「测点 × 1/3-oct 带」为单元，按参考电平正负分类。
//!
//! 口径照 sim_mimo/RESULTS.md §6：峰 = 参考 > thr，谷 = 参考 < −|thr|。
//! 压制量 = 峰上「参考均值 − 当前均值」；填充量 = 谷上「当前均值 − 参考均值」。
//!
//! # 为什么用单元而不是逐频点
//!
//! 逐频点会把「同一个坑」数很多次（网格 0.183 Hz，一个模态跨几十个点），
//! 压制量的分母被网格密度决定；按 1/3-oct 带聚合才是「每只喇叭每个带一个可听单元」。

use crate::band::{third_oct_levels, BANDS_HZ};

/// `peak_dip` 的结果。
#[derive(Clone, Debug, PartialEq)]
pub struct PeakDip {
    /// 判定阈值 [dB]（峰 > thr，谷 < −|thr|）。
    pub thr_db: f64,
    /// 参与统计的带中心频率 [Hz]（band 过滤后）。
    pub bands: Vec<f64>,
    /// 单元总数 = 测点数 × 参与带数。
    pub n_units: usize,
    /// 峰单元数。
    pub n_peak: usize,
    /// 谷单元数。
    pub n_dip: usize,
    /// 峰单元上的参考均值 [dB]（无峰时为 NaN）。
    pub ref_peak_db: f64,
    /// 峰单元上的当前均值 [dB]（无峰时为 NaN）。
    pub cur_peak_db: f64,
    /// 谷单元上的参考均值 [dB]（无谷时为 NaN）。
    pub ref_dip_db: f64,
    /// 谷单元上的当前均值 [dB]（无谷时为 NaN）。
    pub cur_dip_db: f64,
    /// 压制量 = ref_peak − cur_peak [dB]。
    pub suppression_db: f64,
    /// 填充量 = cur_dip − ref_dip [dB]。
    pub fill_db: f64,
    /// 当前带电平（测点 × 参与带），行优先。
    pub units_db: Vec<Vec<f64>>,
    /// 参考带电平（测点 × 参与带），行优先。
    pub ref_units_db: Vec<Vec<f64>>,
}

/// 计算峰/谷统计。
///
/// `level_db` 是 `n_points * nf` 行优先的细频点电平；`f` 是频率轴。
/// `level_ref_db = None` 时以自身为参考 —— 此时 suppression/fill 只是「离目标多远」，
/// **不是**控制效果，报告里必须写明。
pub fn peak_dip(
    level_db: &[Vec<f64>],
    f: &[f64],
    level_ref_db: Option<&[Vec<f64>]>,
    thr_db: f64,
    band: (f64, f64),
) -> PeakDip {
    let n_points = level_db.len();
    let mut cur = Vec::with_capacity(n_points);
    for row in level_db {
        cur.push(third_oct_levels(row, f));
    }
    let ref_levels = match level_ref_db {
        Some(rows) => {
            // INVARIANT: 形状必须一致，否则下面按列取平均会读越界。
            assert_eq!(
                rows.len(),
                n_points,
                "peak_dip: 形状不一致 {} vs {}",
                rows.len(),
                n_points
            );
            rows.iter()
                .map(|row| third_oct_levels(row, f))
                .collect::<Vec<_>>()
        }
        None => cur.clone(),
    };

    let keep: Vec<usize> = (0..BANDS_HZ.len())
        .filter(|&k| BANDS_HZ[k] >= band.0 && BANDS_HZ[k] <= band.1)
        .collect();
    let bands: Vec<f64> = keep.iter().map(|&k| BANDS_HZ[k]).collect();

    let pick = |levels: &[[f64; 11]]| -> Vec<Vec<f64>> {
        levels
            .iter()
            .map(|row| keep.iter().map(|&k| row[k]).collect())
            .collect()
    };
    let cur_units = pick(&cur);
    let ref_units = pick(&ref_levels);

    let mut ref_peak_sum = 0.0f64;
    let mut cur_peak_sum = 0.0f64;
    let mut ref_dip_sum = 0.0f64;
    let mut cur_dip_sum = 0.0f64;
    let mut n_peak = 0usize;
    let mut n_dip = 0usize;
    let limit = thr_db.abs();
    for point in 0..n_points {
        for k in 0..bands.len() {
            let reference = ref_units[point][k];
            if reference > thr_db {
                n_peak += 1;
                ref_peak_sum += reference;
                cur_peak_sum += cur_units[point][k];
            } else if reference < -limit {
                n_dip += 1;
                ref_dip_sum += reference;
                cur_dip_sum += cur_units[point][k];
            }
        }
    }

    let mean = |sum: f64, count: usize| {
        if count == 0 {
            f64::NAN
        } else {
            sum / count as f64
        }
    };
    let ref_peak_db = mean(ref_peak_sum, n_peak);
    let cur_peak_db = mean(cur_peak_sum, n_peak);
    let ref_dip_db = mean(ref_dip_sum, n_dip);
    let cur_dip_db = mean(cur_dip_sum, n_dip);

    PeakDip {
        thr_db,
        bands,
        n_units: n_points * keep.len(),
        n_peak,
        n_dip,
        ref_peak_db,
        cur_peak_db,
        ref_dip_db,
        cur_dip_db,
        suppression_db: ref_peak_db - cur_peak_db,
        fill_db: cur_dip_db - ref_dip_db,
        units_db: cur_units,
        ref_units_db: ref_units,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid() -> Vec<f64> {
        (0..=1800).map(|i| 20.0 + 0.1 * i as f64).collect()
    }

    #[test]
    fn flat_reference_has_no_peak_or_dip() {
        let f = grid();
        let flat = vec![0.0f64; f.len()];
        let out = peak_dip(std::slice::from_ref(&flat), &f, None, 0.0, (20.0, 200.0));
        assert_eq!(out.n_peak, 0);
        assert_eq!(out.n_dip, 0);
        assert_eq!(out.n_units, 11);
        assert!(out.suppression_db.is_nan());
        assert!(out.fill_db.is_nan());
    }

    #[test]
    fn positive_reference_is_a_peak() {
        let f = grid();
        let flat = vec![3.0f64; f.len()];
        let out = peak_dip(&[flat], &f, None, 0.0, (20.0, 200.0));
        assert_eq!(out.n_peak, 11);
        assert_eq!(out.n_dip, 0);
        assert!((out.suppression_db).abs() < 1e-12);
    }

    #[test]
    fn suppression_counts_reference_minus_current() {
        let f = grid();
        let reference = vec![4.0f64; f.len()];
        let current = vec![1.0f64; f.len()];
        let out = peak_dip(&[current], &f, Some(&[reference]), 0.0, (20.0, 200.0));
        assert_eq!(out.n_peak, 11);
        assert!((out.suppression_db - 3.0).abs() < 1e-12);
    }
}
