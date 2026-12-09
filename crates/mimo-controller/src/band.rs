//! 频带定义、mask、默认 W、目标幅度 A —— 全部设计器共用的同一套词汇。
//!
//! # 为什么这些必须是常量而不是参数
//!
//! 20–200 Hz 的 11 个 1/3-oct 中心、mask 的过渡比例、λ 扫描网格：这些都写进了
//! REPORT.md 的口径，改任何一个，历史数字立刻不可比。所以它们是常量，
//! 要改就得新开一个设计版本，而不是传个参数进来。

/// 默认采样率：MOTU 与 UMIK-1 全链路固定 48 kHz。
pub const FS_DEFAULT: f64 = 48_000.0;

/// 声速 [m/s]（`Delta_i = |x_master - x_i| / c` 用）。
pub const C_SOUND: f64 = 343.0;

/// 20–200 Hz 的 11 个 1/3-oct 中心频率 [Hz]（与 RESULTS.md 完全一致）。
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
///
/// # 为什么 200 Hz 带的 1/3-oct 上边是 224.49 Hz
///
/// 分析带 = 首带几何下边 .. 末带几何上边 = [17.82, 224.49]，它比「20–200 Hz」**宽**一点。
/// 这解释了为什么设计点能量统计与「只给 20–200 Hz 数据的 npz」会有一点点差。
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

/// 分析带下限 `BAND_LO_HZ[0]` = 17.818 Hz。
pub const FL_BAND_HZ: f64 = BAND_LO_HZ[0];

/// 分析带上限 `BAND_HI_HZ[10]` = 224.492 Hz。
pub const FH_BAND_HZ: f64 = BAND_HI_HZ[10];

/// λ 扫描网格（十进制，与参考实现一致）。
pub const LAM_GRID: [f64; 11] = [
    1e-6, 3e-6, 1e-5, 3e-5, 1e-4, 3e-4, 1e-3, 3e-3, 1e-2, 3e-2, 1e-1,
];

/// mask 下边过渡的起始比例。
const MASK_LO_FRAC: f64 = 0.70;

/// mask 上边过渡的结束比例。
const MASK_HI_FRAC: f64 = 1.45;

/// `mask > 1e-3` 的 bin 才参与求解（与 Python 侧 `np.where(mask > 1e-3)` 一致）。
pub const MASK_FLOOR: f64 = 1e-3;

/// 带内 1、带外升余弦过渡再归零的实数 mask。
///
/// `[flo, fhi]` 内 = 1；`[flo*lo_frac, flo)` 与 `(fhi, fhi*hi_frac]` 上是 `0.5-0.5cos` 的过渡；
/// 更外面 = 0。`W = 1/mask` 于是带内 1、带外很大 —— 这就是「带外 >10」的具体实现。
///
/// 为什么用升余弦而不是砖墙：砖墙的时域核是 sinc，尾巴按 1/t 衰减，会把能量铺到整段缓冲；
/// 升余弦的过渡带只有 30% / 45%，时域尾巴衰减快得多。
pub fn make_mask(f: &[f64]) -> Vec<f64> {
    make_mask_in(f, FL_BAND_HZ, FH_BAND_HZ, MASK_LO_FRAC, MASK_HI_FRAC)
}

/// `make_mask` 的显式参数版本（供测试与其它频带使用）。
pub fn make_mask_in(f: &[f64], flo: f64, fhi: f64, lo_frac: f64, hi_frac: f64) -> Vec<f64> {
    let mut mask = vec![0.0f64; f.len()];
    for (m, &freq) in mask.iter_mut().zip(f.iter()) {
        if freq >= flo && freq <= fhi {
            *m = 1.0;
        }
    }
    // 下边过渡：从 0 升到 1（升余弦的前半段）。
    let (a, b) = (flo * lo_frac, flo);
    for (m, &freq) in mask.iter_mut().zip(f.iter()) {
        if freq > a && freq < b {
            let phase = std::f64::consts::PI * (freq - a) / (b - a);
            *m = 0.5 - 0.5 * phase.cos();
        }
    }
    // 上边过渡：从 1 降到 0（升余弦的后半段）。
    let (a2, b2) = (fhi, fhi * hi_frac);
    for (m, &freq) in mask.iter_mut().zip(f.iter()) {
        if freq > a2 && freq < b2 {
            let phase = std::f64::consts::PI * (freq - a2) / (b2 - a2);
            *m = 0.5 + 0.5 * phase.cos();
        }
    }
    mask
}

/// 默认 W 的对角值：带内 1，带外 `1/max(mask, 1e-3)`（>10，实际到 1000）。
///
/// [2013 §V penalty filter]：W 的作用是 (a) 频带限制、(b) 可选的每喇叭缩放（喇叭保护 / 禁用零空间方向）。
pub fn default_w(f: &[f64]) -> Vec<f64> {
    make_mask(f)
        .iter()
        .map(|&m| 1.0 / m.max(MASK_FLOOR))
        .collect()
}

/// 目标幅度 `A = sqrt(mean(|H[:, 0, :]|^2))`：主喇叭在全部设计点 / 全部频点上的宽带 RMS。
///
/// 物理含义：主喇叭单独发声时，设计体积内的 20–200 Hz 宽带 RMS 电平。
/// 目标 d 用它标定，于是「把响应压平到 A」所需的 |g| 平均本来就 ≈1 ——
/// 控制增益的 dB 数因此可以直接当作 DSP 需要预留的提升余量。
///
/// `h` 是行优先的 `p × l × nbin` 复数数组（只读第 0 只喇叭）。
pub fn target_amp(h_rows: usize, channels: usize, nbin: usize, re: &[f64], im: &[f64]) -> f64 {
    // INVARIANT: 调用方给的行/列数与缓冲区长度一致；不一致说明数据装载错了。
    assert_eq!(
        re.len(),
        h_rows * channels * nbin,
        "target_amp: re 长度不符"
    );
    assert_eq!(
        im.len(),
        h_rows * channels * nbin,
        "target_amp: im 长度不符"
    );
    if h_rows == 0 || channels == 0 || nbin == 0 {
        return f64::NAN;
    }
    let mut sum = 0.0f64;
    for point in 0..h_rows {
        for bin in 0..nbin {
            let index = point * channels * nbin + bin; // 第 0 只喇叭
            sum += re[index] * re[index] + im[index] * im[index];
        }
    }
    (sum / (h_rows * nbin) as f64).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_is_one_inside_and_zero_far_outside() {
        let f: Vec<f64> = (0..2000).map(|i| 10.0 + 0.25 * i as f64).collect();
        let mask = make_mask(&f);
        for (index, &freq) in f.iter().enumerate() {
            if (FL_BAND_HZ..=FH_BAND_HZ).contains(&freq) {
                assert!((mask[index] - 1.0).abs() < 1e-12);
            } else if freq < FL_BAND_HZ * MASK_LO_FRAC || freq > FH_BAND_HZ * MASK_HI_FRAC {
                assert_eq!(mask[index], 0.0);
            }
        }
    }

    #[test]
    fn default_w_is_reciprocal_of_mask() {
        let f: Vec<f64> = (0..2000).map(|i| 10.0 + 0.25 * i as f64).collect();
        let w = default_w(&f);
        let mask = make_mask(&f);
        for (index, &m) in mask.iter().enumerate() {
            assert!((w[index] - 1.0 / m.max(1e-3)).abs() < 1e-12);
        }
    }

    #[test]
    fn target_amp_is_rms_of_first_speaker() {
        // p = 2 点、l = 2 喇叭、3 个 bin；只读第 0 只喇叭。
        let nbin = 3usize;
        let mut re = vec![0.0f64; 2 * 2 * nbin];
        let mut im = vec![0.0f64; 2 * 2 * nbin];
        for point in 0..2 {
            for bin in 0..nbin {
                re[point * 2 * nbin + bin] = 1.0; // 喇叭 0
                re[point * 2 * nbin + nbin + bin] = 9.0; // 喇叭 1（不该被读到）
                im[point * 2 * nbin + bin] = 1.0;
            }
        }
        let a = target_amp(2, 2, nbin, &re, &im);
        assert!((a - 2.0f64.sqrt()).abs() < 1e-12, "A = {a}");
    }
}
