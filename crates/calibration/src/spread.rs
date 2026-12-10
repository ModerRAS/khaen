//! [NONRT] 频响展宽判据：v1 `cut_eq_design.py` 的 `band_spread` / `band_spread_oct` 的
//! **逐语义移植**（见 `docs/algorithms/modal/reference/cut_eq_design.py`）。
//!
//! 这两个函数是模态剪峰 EQ 那条线唯一的「尺子」：v1 用它们在真机上量到
//! 削峰前 12.92 dB → 削峰后 3.88 dB、逆滤波预测 3.751967523986247 → 0.8833297160003494。
//! 没有这把尺子，新实现无法与历史数字比较；因此这里**不改口径**，只做语言迁移：
//!
//! 1. `band_spread`：带内取 bin → `20*log10(max(mag, 1e-12))` → **减中位数** → `p95 - p5`；
//! 2. `band_spread_oct`：先在**线性幅度**上做 1/`frac` 倍频程**算术均值**平滑，再走 `band_spread`；
//!    不是先转 dB 再平滑，也不是能量（平方）均值；
//! 3. 平滑窗用 `searchsorted(f, x, side="left")`（= 第一个 `f[i] >= x` 的下标），
//!    上界再取 `b = max(b, a+1)` 保证窗非空；
//! 4. `f < 5 Hz` 的 bin 一律复制 `mag[5]`（v1 对 DC/次声频点的兜底，不是笔误）；
//! 5. 分位数用 numpy 默认的 **`method="linear"`**：虚拟下标 `(n-1)*p/100`，
//!    在 `floor`/`ceil` 两个秩之间线性插值——**不是**最近秩、不是四舍五入。
//!
//! 输入口径：`mag` 是**线性幅度**（|H|，不是 dB），`freqs` 与 `mag` 等长、非降序。
//! 非法输入（长度不等、空、`freqs` 非升序、带内出现 NaN）统一返回 `f64::NAN`，不 panic。
//!
//! **证据**：模块末尾的实测 parity 用 `ir_cut6-1.npz` 的实测总响应回放 v1 的四个数字
//! （3.751967523986247 / 1.1217924472284686 / 0.8833297160003494 / 0.15586079896686514），
//! 与 `eq_inv.json` 逐位一致；数据文件在仓库外（`tmp/spread-parity/`），缺失时该测试显式 SKIP。

/// `band_spread` 里幅度的数值下限（对应 Python `np.maximum(mag, 1e-12)`）。
pub const MAG_FLOOR: f64 = 1e-12;

/// `band_spread_oct` 默认平滑带宽（1/3 倍频程）。
pub const DEFAULT_SMOOTH_FRAC: f64 = 3.0;

/// 展宽判据的下分位（%）。
pub const SPREAD_LOW_PERCENTILE: f64 = 5.0;

/// 展宽判据的上分位（%）。
pub const SPREAD_HIGH_PERCENTILE: f64 = 95.0;

/// 平滑时低于该频率的 bin 直接复制 `mag[SMOOTH_FALLBACK_INDEX]`（v1 的 `fi < 5`）。
pub const SMOOTH_MIN_HZ: f64 = 5.0;

/// 上述兜底 bin 的取值下标（v1 的 `mag[5]`）。
pub const SMOOTH_FALLBACK_INDEX: usize = 5;

/// 判定 `freqs`/`mag` 是否构成合法输入：等长、非空、`freqs` 非降序且无 NaN。
fn inputs_ok(freqs: &[f64], mag: &[f64]) -> bool {
    freqs.len() == mag.len() && !freqs.is_empty() && freqs.windows(2).all(|pair| pair[0] <= pair[1])
}

/// `np.searchsorted(sorted, x, side="left")`：第一个 `sorted[i] >= x` 的下标。
///
/// 前提：`sorted` 非降序且无 NaN（由 [`inputs_ok`] 保证）。
fn searchsorted_left(sorted: &[f64], x: f64) -> usize {
    sorted.partition_point(|value| *value < x)
}

/// 分位数（numpy 默认 `method="linear"`：在 `floor`/`ceil` 两秩之间线性插值）。
///
/// # 参数
/// - `sorted_values`：**已升序**的样本；空数组返回 `f64::NAN`；
/// - `percent`：0..=100 的百分位；越界返回 `f64::NAN`（numpy 在越界时抛错，这里折算成 NaN）。
///
/// 与 `crossover` 模块里那个私有 `percentile(sorted, p)` 的关系：算法同源（虚拟下标线性插值），
/// 但那个按 0..=1 的分位且会把 `p` 夹到区间内；本函数按百分比且越界返回 NaN，**不要互相替换**。
pub fn percentile_linear(sorted_values: &[f64], percent: f64) -> f64 {
    if sorted_values.is_empty() || !(0.0..=100.0).contains(&percent) {
        return f64::NAN;
    }
    let n = sorted_values.len();
    if n == 1 {
        return sorted_values[0];
    }
    // numpy: virtual_index = (n - 1) * q，q = p / 100
    let virtual_index = (n - 1) as f64 * (percent / 100.0);
    let lower = virtual_index.floor();
    let lower_index = lower as usize;
    let upper_index = (lower_index + 1).min(n - 1);
    let weight = virtual_index - lower;
    let low = sorted_values[lower_index];
    let high = sorted_values[upper_index];
    low + (high - low) * weight
}

/// 中位数（numpy `np.median`：偶数个取中间两个的均值）。`values` 必须已升序且无 NaN。
fn median_sorted(values: &[f64]) -> f64 {
    let n = values.len();
    if n == 0 {
        return f64::NAN;
    }
    if n % 2 == 1 {
        values[n / 2]
    } else {
        0.5 * (values[n / 2 - 1] + values[n / 2])
    }
}

/// 1/`frac` 倍频程平滑（**线性幅度算术均值**），逐 bin 复刻 Python 循环。
///
/// 返回长度与 `mag` 相同的平滑幅度；输入非法（长度不等、空、`freqs` 非升序、
/// `frac` 非正/非有限、**需要** `mag[5]` 兜底但 `mag` 不足 6 个）时返回**空 `Vec`**
/// （对应 Python 会抛错的情形）。`freqs` 全 >= 5 Hz 时用不到兜底，长度 1..=5 也是合法输入
/// （v1 同样能跑），这里不额外加限制。
pub fn octave_smooth(freqs: &[f64], mag: &[f64], frac: f64) -> Vec<f64> {
    if !inputs_ok(freqs, mag) {
        return Vec::new();
    }
    if !frac.is_finite() || frac <= 0.0 {
        return Vec::new();
    }
    // 只有 f[0] < 5 时才会走到 mag[5]；此时长度不足 6 在 Python 里是 IndexError。
    if freqs[0] < SMOOTH_MIN_HZ && freqs.len() <= SMOOTH_FALLBACK_INDEX {
        return Vec::new();
    }
    let n = freqs.len();
    // Python: fi*2**(-1/(2*frac)) 与 fi*2**(1/(2*frac))；用 powf(2, x) 与 numpy 的 power 对齐。
    let half_octave = 1.0 / (2.0 * frac);
    let lower_ratio = 2.0f64.powf(-half_octave);
    let upper_ratio = 2.0f64.powf(half_octave);
    let mut smoothed = vec![0.0f64; n];
    for i in 0..n {
        let fi = freqs[i];
        if fi < SMOOTH_MIN_HZ {
            smoothed[i] = mag[SMOOTH_FALLBACK_INDEX];
            continue;
        }
        let a = searchsorted_left(freqs, fi * lower_ratio);
        let b = searchsorted_left(freqs, fi * upper_ratio).max(a + 1);
        if a >= n {
            // Python 会对空切片取均值（nan）；这里显式给 NaN，不 panic。
            smoothed[i] = f64::NAN;
            continue;
        }
        let window = &mag[a..b.min(n)];
        let mut sum = 0.0f64;
        for value in window {
            sum += *value;
        }
        smoothed[i] = sum / window.len() as f64;
    }
    smoothed
}

/// 带内偏离曲线：`20*log10(max(mag, 1e-12))` 取 `[lo_hz, hi_hz]` 的 bin（**两端都含**）后减中位数。
///
/// 返回 `None` 表示该带没有可用 bin 或带内有 NaN（对应 Python 得 NaN 的情形）。
fn band_deviations_db(freqs: &[f64], mag: &[f64], lo_hz: f64, hi_hz: f64) -> Option<Vec<f64>> {
    let mut deviations: Vec<f64> = freqs
        .iter()
        .zip(mag.iter())
        .filter(|(freq, _)| **freq >= lo_hz && **freq <= hi_hz)
        .map(|(_, value)| {
            // 注意：f64::max 在 NaN 时返回另一侧（与 numpy 的 maximum 相反），故先单独拦住 NaN。
            let floor_ok = if value.is_nan() || *value > MAG_FLOOR {
                *value
            } else {
                MAG_FLOOR
            };
            20.0 * floor_ok.log10()
        })
        .collect();
    if deviations.is_empty() || deviations.iter().any(|value| value.is_nan()) {
        return None;
    }
    deviations.sort_by(|a, b| a.total_cmp(b));
    let median = median_sorted(&deviations);
    for value in deviations.iter_mut() {
        *value -= median;
    }
    Some(deviations)
}

/// `[lo_hz, hi_hz]` 内的频响展宽（dB，`p95 - p5`），即 v1 的 `band_spread`。
///
/// 口径：`mag` 是线性幅度；带边**双端包含**；先取 `20*log10(max(mag,1e-12))`，
/// 减带内中位数（只影响绝对位置，不改变差值），再取 `p95 - p5`（线性插值分位数）。
pub fn band_spread(freqs: &[f64], mag: &[f64], lo_hz: f64, hi_hz: f64) -> f64 {
    spread_from(freqs, mag, lo_hz, hi_hz)
}

/// 1/`frac` 倍频程平滑后再算展宽，即 v1 的 `band_spread_oct`（`frac = 3` 为 1/3 倍频程）。
pub fn band_spread_oct(freqs: &[f64], mag: &[f64], lo_hz: f64, hi_hz: f64, frac: f64) -> f64 {
    if !inputs_ok(freqs, mag) {
        return f64::NAN;
    }
    let smoothed = octave_smooth(freqs, mag, frac);
    if smoothed.len() != mag.len() {
        return f64::NAN;
    }
    spread_from(freqs, &smoothed, lo_hz, hi_hz)
}

/// `band_spread` / `band_spread_oct` 共用的收尾：带内 dB → 减中位数 → `p95 - p5`。
fn spread_from(freqs: &[f64], mag: &[f64], lo_hz: f64, hi_hz: f64) -> f64 {
    if !inputs_ok(freqs, mag) {
        return f64::NAN;
    }
    match band_deviations_db(freqs, mag, lo_hz, hi_hz) {
        Some(deviations) => {
            percentile_linear(&deviations, SPREAD_HIGH_PERCENTILE)
                - percentile_linear(&deviations, SPREAD_LOW_PERCENTILE)
        }
        None => f64::NAN,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    /// 实测 parity 数据目录（环境变量优先；默认是 2026-12-10 那次生成的位置）。
    const PARITY_DIR_ENV: &str = "KHAEN_SPREAD_PARITY_DIR";
    const PARITY_DIR_DEFAULT: &str = r"C:\WorkSpace\Audio\tmp\spread-parity";
    const PARITY_META_FILE: &str = "spread_parity.json";

    /// v1 `eq_inv.json` 里记的历史值（硬标准：必须逐位复现，容差 1e-9）。
    const HIST_SPREAD_BEFORE: f64 = 3.751_967_523_986_247;
    const HIST_SPREAD_BEFORE_13OCT: f64 = 1.121_792_447_228_468_6;
    const HIST_SPREAD_AFTER_PRED: f64 = 0.883_329_716_000_349_4;
    const HIST_SPREAD_AFTER_PRED_13OCT: f64 = 0.155_860_798_966_865_14;
    /// v1 数据来源与口径（写进断言失败信息，方便复核）。
    const HIST_SOURCE: &str =
        "tmp/_lead/meas/eq_inv.json <- cut_eq_design.py --total-ir ir_cut6-1.npz --inverse";

    fn parity_dir() -> Option<PathBuf> {
        let dir = std::env::var(PARITY_DIR_ENV)
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(PARITY_DIR_DEFAULT));
        if dir.join(PARITY_META_FILE).is_file() {
            Some(dir)
        } else {
            eprintln!(
                "SKIP measured parity: {PARITY_META_FILE} not found under {} (set {PARITY_DIR_ENV})",
                dir.display()
            );
            None
        }
    }

    fn read_f64le(path: &Path) -> Option<Vec<f64>> {
        let bytes = std::fs::read(path).ok()?;
        if bytes.is_empty() || bytes.len() % 8 != 0 {
            return None;
        }
        Some(
            bytes
                .chunks_exact(8)
                .map(|chunk| {
                    f64::from_le_bytes([
                        chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6],
                        chunk[7],
                    ])
                })
                .collect(),
        )
    }

    fn parity_array(dir: &Path, meta: &serde_json::Value, key: &str) -> Vec<f64> {
        let file = meta["arrays"][key]["file"]
            .as_str()
            .unwrap_or_else(|| panic!("missing array {key} in {PARITY_META_FILE}"));
        let path = dir.join(file);
        read_f64le(&path).unwrap_or_else(|| panic!("cannot read f64le array {}", path.display()))
    }

    fn expected(meta: &serde_json::Value, key: &str) -> f64 {
        meta["expected"][key]
            .as_f64()
            .unwrap_or_else(|| panic!("missing expected.{key}"))
    }

    fn assert_close(actual: f64, expected: f64, tolerance: f64, what: &str) {
        let diff = (actual - expected).abs();
        assert!(
            diff <= tolerance,
            "{what}: rust={actual:.17e} python={expected:.17e} diff={diff:.3e} > {tolerance:.1e}"
        );
    }

    /// numpy 默认 `method="linear"` 的插值基准（数值来自 numpy 2.5.2，手算可复核）。
    #[test]
    fn percentile_linear_matches_numpy_linear_method() {
        let cases: [(Vec<f64>, f64, f64); 12] = [
            // n=4：虚拟下标 (4-1)*0.95 = 2.85 -> 2 + 0.85*(3-2)
            (vec![0.0, 1.0, 2.0, 3.0], 95.0, 2.849_999_999_999_999_6),
            (vec![0.0, 1.0, 2.0, 3.0], 5.0, 0.150_000_000_000_000_02),
            // n=2：最近秩会得 1.0/0.0，线性插值必须得 0.95/0.05
            (vec![0.0, 1.0], 95.0, 0.95),
            (vec![0.0, 1.0], 5.0, 0.05),
            // n=5：[0,0,0,0,100] 虚拟下标 3.8 -> 0 + 0.8*100；最近秩会是 100
            (vec![0.0, 0.0, 0.0, 0.0, 100.0], 95.0, 79.999_999_999_999_99),
            (vec![0.0, 0.0, 0.0, 0.0, 100.0], 5.0, 0.0),
            // 单元素
            (vec![5.0], 95.0, 5.0),
            (vec![5.0], 5.0, 5.0),
            // n=21：虚拟下标正好落在整数秩 19 / 1 上
            ((0..=20).map(|v| v as f64).collect::<Vec<f64>>(), 95.0, 19.0),
            ((0..=20).map(|v| v as f64).collect::<Vec<f64>>(), 5.0, 1.0),
            // n=10：虚拟下标 8.55 / 0.45
            (
                (0..10).map(|v| v as f64).collect::<Vec<f64>>(),
                95.0,
                8.549_999_999_999_999,
            ),
            ((0..10).map(|v| v as f64).collect::<Vec<f64>>(), 5.0, 0.45),
        ];
        for (values, percent, want) in cases {
            let got = percentile_linear(&values, percent);
            assert_close(
                got,
                want,
                1e-12,
                &format!("percentile({values:?}, {percent})"),
            );
        }
    }

    #[test]
    fn percentile_linear_rejects_out_of_range_and_empty() {
        assert!(percentile_linear(&[], 95.0).is_nan());
        assert!(percentile_linear(&[1.0, 2.0], -1.0).is_nan());
        assert!(percentile_linear(&[1.0, 2.0], 100.5).is_nan());
        assert!(percentile_linear(&[1.0, 2.0], f64::NAN).is_nan());
        // 端点不越界：p=0 取最小、p=100 取最大
        assert_close(percentile_linear(&[1.0, 2.0, 3.0], 0.0), 1.0, 0.0, "p=0");
        assert_close(
            percentile_linear(&[1.0, 2.0, 3.0], 100.0),
            3.0,
            0.0,
            "p=100",
        );
    }

    /// 带边双端包含：lo=20.0 与 hi=200.0 正好落在 bin 上时都必须计入。
    /// 把 200.1 那个 bin（+40 dB）算进来会得 54 dB，把 20.0（-40 dB）漏掉也会变值。
    #[test]
    fn band_spread_includes_both_band_edges() {
        let freqs = [19.9, 20.0, 100.0, 200.0, 200.1];
        let mag = [100.0, 0.01, 0.1, 1.0, 100.0];
        // 带内 [20.0, 20.0, 200.0] -> 20log10 = [-40, -20, 0]；-中位数 -20 -> [-20, 0, 20]
        // p95 = 18, p5 = -18（numpy linear） -> 36 dB
        assert_close(
            band_spread(&freqs, &mag, 20.0, 200.0),
            36.0,
            1e-12,
            "双端包含",
        );
        // 收紧到 [20.0, 199.9] 只剩两个 bin：[-40, -20] -> 减中位数 -30 后 [-10, 10]
        // p95 = -10 + 0.95*20 = 9, p5 = -10 + 0.05*20 = -9 -> 18 dB
        assert_close(
            band_spread(&freqs, &mag, 20.0, 199.9),
            18.0,
            1e-12,
            "上边界外",
        );
    }

    /// `20*log10(max(mag, 1e-12))` 的下限必须生效（否则 log10(1e-20) = -200 dB 会放大展宽）。
    #[test]
    fn band_spread_clamps_magnitude_floor() {
        let freqs = [20.0, 100.0, 200.0];
        let mag = [1e-20, 1.0, 1.0];
        // 下限后 [-240, 0, 0]；中位数 0；p95 = 0；p5 = -240 + 0.1*240 = -216 -> 216 dB
        assert_close(
            band_spread(&freqs, &mag, 20.0, 200.0),
            216.0,
            1e-9,
            "幅度下限",
        );
    }

    /// 逐 bin 复刻 v1 循环：f<5 的 bin 复制 mag[5]、searchsorted(left)、b=max(b,a+1)。
    #[test]
    fn octave_smooth_reproduces_reference_loop() {
        let freqs = [1.0, 2.0, 3.0, 4.0, 5.0, 10.0, 20.0, 40.0, 80.0];
        let mag = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0];
        // i=0..3 (f<5) -> mag[5] = 6；f=5 的窗 [4.45, 5.61) 只含 f=5 -> 5；其余单 bin
        let want = [6.0, 6.0, 6.0, 6.0, 5.0, 6.0, 7.0, 8.0, 9.0];
        let got = octave_smooth(&freqs, &mag, DEFAULT_SMOOTH_FRAC);
        assert_eq!(got.len(), want.len());
        for (index, (got, want)) in got.iter().zip(want.iter()).enumerate() {
            assert_close(*got, *want, 1e-12, &format!("smoothed[{index}]"));
        }
        // frac=1（1/1 倍频程）时窗口变宽：f=1000 覆盖 [707, 1414) -> 均值(3,4,5,6,7) = 5
        let freqs = [5.0, 100.0, 1000.0, 1100.0, 1200.0, 1300.0, 1400.0];
        let mag = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0];
        let got = octave_smooth(&freqs, &mag, 1.0);
        let want = [1.0, 2.0, 5.0, 5.0, 5.0, 5.0, 5.0];
        for (index, (got, want)) in got.iter().zip(want.iter()).enumerate() {
            assert_close(*got, *want, 1e-12, &format!("smoothed_1oct[{index}]"));
        }
    }

    /// 平滑是**线性幅度算术均值**：不是能量（RMS）均值，也不是 dB 均值。
    #[test]
    fn octave_smooth_uses_linear_mean_and_frac() {
        let freqs = [5.0, 100.0, 1100.0, 1200.0];
        let mag = [1.0, 1.0, 1.0, 3.0];
        let got = octave_smooth(&freqs, &mag, DEFAULT_SMOOTH_FRAC);
        // f=1100 窗 [980, 1235) 与 f=1200 窗 [1069, 1347) 都只覆盖 1100、1200 两个 bin
        // -> 线性幅度均值 (1+3)/2 = 2；能量均值 sqrt((1+9)/2) = 2.236，dB 均值 sqrt(3) = 1.732
        assert_eq!(got.len(), 4);
        assert_close(got[2], 2.0, 1e-12, "linear-mean @1100");
        assert_close(got[3], 2.0, 1e-12, "linear-mean @1200");
        // 反例口径（改口径就会落到这些值上）：RMS = sqrt((1+9)/2) = 2.236，几何均值 = sqrt(3) = 1.732
        assert!(
            (got[3] - 2.236_067_977_499_79).abs() > 0.2,
            "不得是能量均值"
        );
        assert!(
            (got[3] - 1.732_050_807_568_877).abs() > 0.2,
            "不得是 dB 均值"
        );
        // 多 bin 窗（1/3 oct，3 个 bin）：f=1200 窗 [1069, 1347) -> 均值(4,5,6) = 5
        let freqs = [5.0, 100.0, 1000.0, 1100.0, 1200.0, 1300.0, 1400.0];
        let mag = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0];
        let got = octave_smooth(&freqs, &mag, DEFAULT_SMOOTH_FRAC);
        let want = [1.0, 2.0, 3.5, 4.0, 5.0, 6.0, 6.5];
        for (index, (got, want)) in got.iter().zip(want.iter()).enumerate() {
            assert_close(*got, *want, 1e-12, &format!("smoothed_multi[{index}]"));
        }
    }

    #[test]
    fn octave_smooth_rejects_invalid_input() {
        // 长度不等
        assert!(octave_smooth(&[5.0, 10.0, 20.0, 40.0, 80.0, 160.0], &[1.0; 5], 3.0).is_empty());
        // 空
        assert!(octave_smooth(&[], &[], 3.0).is_empty());
        // 非升序
        assert!(octave_smooth(&[160.0, 80.0, 40.0, 20.0, 10.0, 5.0], &[1.0; 6], 3.0).is_empty());
        // 长度 <= 5（v1 会取 mag[5]，越界；这里显式拒绝而不是 panic）
        assert!(octave_smooth(&[1.0, 2.0, 3.0, 4.0, 5.0], &[1.0; 5], 3.0).is_empty());
        // frac 非法
        let freqs = [5.0, 10.0, 20.0, 40.0, 80.0, 160.0];
        let mag = [1.0; 6];
        assert!(octave_smooth(&freqs, &mag, 0.0).is_empty());
        assert!(octave_smooth(&freqs, &mag, -3.0).is_empty());
        assert!(octave_smooth(&freqs, &mag, f64::NAN).is_empty());
    }

    /// 顺序不能反：先平滑线性幅度再转 dB。先转 dB 再平滑会落到另一个数上。
    #[test]
    fn band_spread_oct_smooths_before_going_to_db() {
        let freqs = [5.0, 100.0, 1100.0, 1200.0];
        let mag = [1.0, 1.0, 1.0, 3.0];
        // 未平滑：带内 [1,1,3] -> 20log10 = [0,0,9.5424]；p95 = 0.9*9.5424 -> 8.5882
        assert_close(
            band_spread(&freqs, &mag, 100.0, 1200.0),
            8.588_182_584_953_923,
            1e-9,
            "band_spread",
        );
        // 平滑后 [1,1,2,2]：带内 [0, 6.0206, 6.0206] -> 减中位数后 [-6.0206, 0, 0]
        // p95 = 0，p5 = -6.0206 + 0.1*6.0206 = -5.4185 -> 5.4185
        assert_close(
            band_spread_oct(&freqs, &mag, 100.0, 1200.0, DEFAULT_SMOOTH_FRAC),
            5.418_539_921_951_662,
            1e-9,
            "band_spread_oct",
        );
    }

    #[test]
    fn invalid_inputs_return_nan() {
        // 长度不等
        assert!(band_spread(&[20.0, 100.0], &[1.0], 20.0, 100.0).is_nan());
        // 空
        assert!(band_spread(&[], &[], 20.0, 100.0).is_nan());
        // f 非升序
        assert!(band_spread(&[100.0, 20.0], &[1.0, 1.0], 20.0, 100.0).is_nan());
        // 带内没有 bin
        assert!(band_spread(&[900.0, 1000.0], &[1.0, 1.0], 20.0, 200.0).is_nan());
        // lo > hi
        assert!(band_spread(&[20.0, 100.0], &[1.0, 1.0], 200.0, 20.0).is_nan());
        // 带内 NaN 幅度（numpy 同样得 nan）
        assert!(band_spread(&[20.0, 100.0, 200.0], &[1.0, f64::NAN, 1.0], 20.0, 200.0).is_nan());
        // band_spread_oct 的非法输入
        assert!(band_spread_oct(&[20.0, 100.0], &[1.0], 20.0, 100.0, 3.0).is_nan());
        // 需要 mag[5] 兜底但只有 5 个 bin（v1 到这里会 IndexError）
        let short = [1.0, 10.0, 20.0, 40.0, 80.0];
        assert!(band_spread_oct(&short, &[1.0; 5], 20.0, 80.0, 3.0).is_nan());
        assert!(band_spread_oct(&short, &[1.0; 5], 20.0, 80.0, 0.0).is_nan());
        // f 全 >= 5 Hz 时用不到兜底，长度 5 合法（与 v1 一致），不得误判成 NaN
        let no_fallback = [5.0, 10.0, 20.0, 40.0, 80.0];
        assert!(!band_spread_oct(&no_fallback, &[1.0; 5], 20.0, 80.0, 3.0).is_nan());
    }

    /// 端到端回测：用 `ir_cut6-1.npz` 的实测总响应复现 v1 `eq_inv.json` 的四个数字。
    ///
    /// 数据在仓库外（`tmp/spread-parity/`，由 `gen_parity.py` 生成）；缺失时显式 SKIP，
    /// 不假装通过——见模块文档的「证据」段。
    #[test]
    fn measured_parity_reproduces_v1_spread_numbers() {
        let Some(dir) = parity_dir() else {
            return;
        };
        let meta: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join(PARITY_META_FILE)).expect("read parity meta"),
        )
        .expect("parse parity meta");
        let freqs = parity_array(&dir, &meta, "freqs");
        let mag = parity_array(&dir, &meta, "mag");
        let mag_after = parity_array(&dir, &meta, "mag_after");
        let smooth13 = parity_array(&dir, &meta, "smooth13");
        let band_d_sorted = parity_array(&dir, &meta, "band_d_sorted");
        assert_eq!(freqs.len(), mag.len());
        assert_eq!(freqs.len(), 131_073, "N = 1<<18 的 rfft 半谱长度");
        let lo = meta["band_hz"][0].as_f64().expect("band lo");
        let hi = meta["band_hz"][1].as_f64().expect("band hi");
        assert_eq!(lo, 20.0);
        assert_eq!(hi, 200.0);

        // 1) 未平滑：3.751967523986247
        let before = band_spread(&freqs, &mag, lo, hi);
        assert_close(
            before,
            HIST_SPREAD_BEFORE,
            1e-9,
            &format!("spread_before vs eq_inv.json ({HIST_SOURCE})"),
        );
        assert_close(
            before,
            expected(&meta, "spread_before"),
            1e-9,
            "spread_before",
        );

        // 2) 1/3 oct 平滑：1.1217924472284686
        let before_13oct = band_spread_oct(&freqs, &mag, lo, hi, DEFAULT_SMOOTH_FRAC);
        assert_close(
            before_13oct,
            HIST_SPREAD_BEFORE_13OCT,
            1e-9,
            &format!("spread_before_13oct vs eq_inv.json ({HIST_SOURCE})"),
        );
        assert_close(
            before_13oct,
            expected(&meta, "spread_before_13oct"),
            1e-9,
            "spread_before_13oct",
        );

        // 3) 逆滤波预测后（mag * |H_fir|）：0.8833297160003494
        let after = band_spread(&freqs, &mag_after, lo, hi);
        assert_close(
            after,
            HIST_SPREAD_AFTER_PRED,
            1e-9,
            &format!("spread_after_pred vs eq_inv.json ({HIST_SOURCE})"),
        );
        assert_close(
            after,
            expected(&meta, "spread_after_pred"),
            1e-9,
            "spread_after_pred",
        );

        // 4) 逆滤波后 1/3 oct：0.15586079896686514
        let after_13oct = band_spread_oct(&freqs, &mag_after, lo, hi, DEFAULT_SMOOTH_FRAC);
        assert_close(
            after_13oct,
            HIST_SPREAD_AFTER_PRED_13OCT,
            1e-9,
            &format!("spread_after_pred_13oct vs eq_inv.json ({HIST_SOURCE})"),
        );
        assert_close(
            after_13oct,
            expected(&meta, "spread_after_pred_13oct"),
            1e-9,
            "spread_after_pred_13oct",
        );

        // 5) 平滑后的逐点数值（线性幅度均值）与 Python 一致
        let smoothed = octave_smooth(&freqs, &mag, DEFAULT_SMOOTH_FRAC);
        assert_eq!(smoothed.len(), smooth13.len());
        let mut max_rel: f64 = 0.0;
        let mut worst = 0_usize;
        for (index, (got, want)) in smoothed.iter().zip(smooth13.iter()).enumerate() {
            let scale = got.abs().max(want.abs());
            let rel = if scale > 0.0 {
                (got - want).abs() / scale
            } else {
                0.0
            };
            if rel > max_rel {
                max_rel = rel;
                worst = index;
            }
        }
        assert!(
            max_rel <= 1e-13,
            "octave_smooth 与 Python 的差异 {max_rel:.3e} @ index {worst} (got {:.17e}, want {:.17e})",
            smoothed[worst],
            smooth13[worst]
        );

        // 6) 分位数本身：带内 983 个偏离值（已减中位数并升序）的 p95 / p5
        assert_eq!(band_d_sorted.len(), 983, "20..200 Hz 内 bin 数");
        assert_close(
            percentile_linear(&band_d_sorted, SPREAD_HIGH_PERCENTILE),
            expected(&meta, "p95"),
            1e-12,
            "p95",
        );
        assert_close(
            percentile_linear(&band_d_sorted, SPREAD_LOW_PERCENTILE),
            expected(&meta, "p5"),
            1e-12,
            "p5",
        );
        assert_close(
            percentile_linear(&band_d_sorted, 95.0) - percentile_linear(&band_d_sorted, 5.0),
            HIST_SPREAD_BEFORE,
            1e-9,
            "p95 - p5 组装回 spread_before",
        );

        eprintln!(
            "measured parity OK: before={before:.17} / before_1/3oct={before_13oct:.17} / \
             after={after:.17} / after_1/3oct={after_13oct:.17} / smooth max_rel={max_rel:.3e}"
        );
    }
}
