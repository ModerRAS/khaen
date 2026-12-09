//! 1/3 倍频程带电平：把细频点电平压成 11 个带（20…200 Hz 中心）。
//!
//! # 口径来源
//!
//! 与 Python 侧 `design.py::band_levels` / `metrics.third_oct_levels` **逐位一致**：
//! `L_band = 10*log10( mean_f( 10^(L(f)/10) ) )`。
//! 两处自检（metrics.selftest 第 8 条）互验过到 1e-12 dB，所以这里也照抄同一个平均，
//! 不做插值、不做加权。

use crate::db10;

/// 20–200 Hz 的 11 个 1/3 倍频程中心频率 [Hz]。
pub const BANDS_HZ: [f64; 11] = [
    20.0, 25.0, 31.5, 40.0, 50.0, 63.0, 80.0, 100.0, 125.0, 160.0, 200.0,
];

/// 每个带的几何下边 `f0 * 2^(-1/6)`（17.82 .. 179.72 Hz）。
pub const BAND_LO_HZ: [f64; 11] = [
    17.817_974_362_806_787,
    22.272_467_953_508_48,
    28.063_309_621_420_686,
    35.635_948_725_613_574,
    44.544_935_907_016_96,
    56.126_619_242_841_37,
    71.271_897_451_227_15,
    89.089_871_814_033_93,
    111.362_339_767_542_41,
    142.543_794_902_454_3,
    178.179_743_628_067_85,
];

/// 每个带的几何上边 `f0 * 2^(+1/6)`（22.45 .. 224.49 Hz）。
pub const BAND_HI_HZ: [f64; 11] = [
    22.449_240_966_187_46,
    28.061_551_207_734_325,
    35.357_554_521_745_25,
    44.898_481_932_374_92,
    56.123_102_415_468_65,
    70.715_109_043_490_5,
    89.796_963_864_749_84,
    112.246_204_830_937_3,
    140.307_756_038_671_64,
    179.593_927_729_499_68,
    224.492_409_661_874_6,
];

/// 分析带下限 20 Hz（表里所有「20–200 Hz」统计都用它）。
pub const F_LO_HZ: f64 = 20.0;

/// 分析带上限 200 Hz。
pub const F_HI_HZ: f64 = 200.0;

/// 把一个细频点电平序列压成 11 个 1/3-oct 带电平。
///
/// - `level_db` 与 `f` 等长；`f` 单调递增。
/// - 带内没有频点时该带是 `NaN`（Python 侧是 `np.nan`，不是 0 也不是 -inf）。
///   **为什么保留 NaN 而不是给个地板**：数据只到 200 Hz 时 200 Hz 带只覆盖
///   [178.2, 200)，若频率网格更稀就会整带落空；给地板会把「没测到」伪装成「很安静」。
///
/// # Panics
///
/// `level_db.len() != f.len()` 时 panic（调用方错误；Python 侧抛 ValueError）。
pub fn third_oct_levels(level_db: &[f64], f: &[f64]) -> [f64; 11] {
    assert_eq!(
        level_db.len(),
        f.len(),
        "third_oct_levels: f 长度 {} != 电平长度 {}",
        f.len(),
        level_db.len()
    );
    let mut out = [f64::NAN; 11];
    for (k, slot) in out.iter_mut().enumerate() {
        let (lo, hi) = (BAND_LO_HZ[k], BAND_HI_HZ[k]);
        let mut sum = 0.0f64;
        let mut count = 0usize;
        for (index, &freq) in f.iter().enumerate() {
            // 注意与 Python 的 (f >= lo) & (f < hi) 一致：上边是开区间。
            if freq >= lo && freq < hi {
                sum += 10.0f64.powf(level_db[index] / 10.0);
                count += 1;
            }
        }
        if count > 0 {
            *slot = db10(sum / count as f64);
        }
    }
    out
}

/// 单条曲线按给定带边界取能量平均电平（dB re 同一参考）。
///
/// `band_lo` / `band_hi` 是**闭区间**两端都取（与 Python 侧
/// `spread_db` 在 11 个带中心上取百分位时用的 `(fk >= band[0]) & (fk <= band[1])` 一致）。
/// 返回 `None` 表示带内没有频点。
pub fn band_mean_level(level_db: &[f64], f: &[f64], band_lo: f64, band_hi: f64) -> Option<f64> {
    let mut sum = 0.0f64;
    let mut count = 0usize;
    for (index, &freq) in f.iter().enumerate() {
        if freq >= band_lo && freq <= band_hi {
            sum += 10.0f64.powf(level_db[index] / 10.0);
            count += 1;
        }
    }
    if count == 0 {
        None
    } else {
        Some(db10(sum / count as f64))
    }
}

/// 在给定的带中心上取能量平均电平（供 pred_B / 平坦度 B 这类 7 带口径使用）。
///
/// 带边界 = `fc / 2^(1/6) .. fc * 2^(1/6)`，**两端都取**。
/// 这与 `third_oct_levels` 的开区间上界不同，是刻意的：
/// `khaen_lab.metrics.flatness_b` 与 `blib.band_levels` 用的是闭区间版本，
/// 两者在同一批数据上差 1e-12 dB 量级（边界恰好落在网格点上时才会真的差一个点）。
pub fn band_levels_at(level_db: &[f64], f: &[f64], centers: &[f64]) -> Vec<Option<f64>> {
    let ratio = 2.0f64.powf(1.0 / 6.0);
    centers
        .iter()
        .map(|&fc| band_mean_level(level_db, f, fc / ratio, fc * ratio))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_curve_keeps_zero_level() {
        let f: Vec<f64> = (0..=1800).map(|i| 20.0 + 0.1 * i as f64).collect();
        let levels = vec![0.0f64; f.len()];
        let out = third_oct_levels(&levels, &f);
        for (k, value) in out.iter().enumerate() {
            assert!(
                (value - 0.0).abs() < 1e-12,
                "band {k} level {value} should be 0 dB"
            );
        }
    }

    #[test]
    fn missing_band_is_nan_not_floor() {
        // 只有 20 Hz 附近有点：其余带必须是 NaN，不能是地板。
        let f = vec![20.0, 20.5, 21.0];
        let levels = vec![0.0, 0.0, 0.0];
        let out = third_oct_levels(&levels, &f);
        assert!(out[0].is_finite());
        for value in &out[1..] {
            assert!(value.is_nan());
        }
    }

    #[test]
    fn band_edges_match_third_octave_definition() {
        let ratio = 2.0f64.powf(1.0 / 6.0);
        for (k, &fc) in BANDS_HZ.iter().enumerate() {
            assert!((BAND_LO_HZ[k] - fc / ratio).abs() < 1e-9);
            assert!((BAND_HI_HZ[k] - fc * ratio).abs() < 1e-9);
        }
    }
}
