//! 统一评价指标：目标误差、幅度偏差、相位误差、空间一致性、群延迟。
//!
//! 指标口径（重要，避免把物理上不可控的量误当“校准失败”）：
//! - **逐位置复误差** `rms_complex_err_db`：Σ_{p,i,k} wp|y_p − T|² / Σ wp|T|²（含跨位置相位差）；
//! - **参考位复误差** `ref_rms_complex_err_db`：主听位（位置权重最大者）上的复误差；
//! - **平均幅度偏差** `avg_mag_dev_mean_db`：多位置功率平均幅度 `sqrt(Σ_p wp|y_p|²)` 相对目标幅度的偏差（dB，带内均值/最大）
//!   —— HF 常规校准的“目标曲线拟合”指标；
//! - **逐位置幅度偏差** `mag_mean_abs_dev_db` / `mag_max_abs_dev_db`：每个位置各自相对目标幅度的偏差；
//! - **跨位置幅度标准差** `spatial_std_mean_db` / `spatial_std_max_db`：空间一致性（幅度）；
//! - **相位误差 RMS** `phase_rms_err_deg`、**群延迟**（参考位置，跨输入）`mean_group_delay_ms` / `max_group_delay_ms`。
//!
//! 说明：在 HF 频段，不同座位到同一扬声器的传播延迟差可达 ~1–4 ms（远大于 HF 周期），
//! 逐扬声器 HF 滤波器无法同时对齐所有座位的 HF 相位；因此 HF 的“目标曲线”看平均幅度偏差与参考位复误差，
//! 逐位置复误差在 HF 段由跨位置相位差主导（物理下限），在 LF 段则由 MIMO 控制。

use std::f64::consts::PI;

use serde::Serialize;

use crate::linalg::Cx;
use crate::model::{input_targets_with_lp, DualRateConfig, PlantSet, TargetCurve, TotalResponse};

#[derive(Clone, Debug, Serialize, Default)]
pub struct BandMetrics {
    pub name: String,
    pub f_lo_hz: f64,
    pub f_hi_hz: f64,
    /// 逐位置复数误差 RMS：10·log10( Σ wp|meas−T|² / Σ wp|T|² )，dB（含跨位置相位差）。
    pub rms_complex_err_db: f64,
    /// 参考位（主听位）复数误差：10·log10( Σ_{i,k}|y_ref−T|² / Σ_{i,k}|T|² )，dB。
    pub ref_rms_complex_err_db: f64,
    /// 功率平均幅度目标曲线偏差：|20·log10( sqrt(Σ_p wp|y_p|²) / |T| )| 的带内均值（dB）。
    pub avg_mag_dev_mean_db: f64,
    /// 同上，最大值（dB）。
    pub avg_mag_dev_max_db: f64,
    /// 逐位置幅度偏差绝对值均值（每位置、每输入、每 bin，dB）。
    pub mag_mean_abs_dev_db: f64,
    /// 逐位置幅度偏差绝对值最大值（dB）。
    pub mag_max_abs_dev_db: f64,
    /// 相位误差 RMS（度，逐位置/逐输入，按 |T| 阈值）。
    pub phase_rms_err_deg: f64,
    /// 跨位置幅度标准差（每频点、每输入，dB）在频带内的均值。
    pub spatial_std_mean_db: f64,
    /// 跨位置幅度标准差在频带内的最大值（dB）。
    pub spatial_std_max_db: f64,
    /// 频带内群延迟均值（ms，参考位置，跨输入平均）。
    pub mean_group_delay_ms: f64,
    /// 频带内群延迟最大值（ms）。
    pub max_group_delay_ms: f64,
}

/// 相位解卷绕（弧度）。
pub fn unwrap_phase(phases: &[f64]) -> Vec<f64> {
    let mut out = Vec::with_capacity(phases.len());
    let mut acc = 0.0f64;
    let mut prev = 0.0f64;
    for (i, p) in phases.iter().enumerate() {
        if i == 0 {
            acc = *p;
            out.push(acc);
            prev = *p;
            continue;
        }
        let mut d = *p - prev;
        while d > PI {
            d -= 2.0 * PI;
        }
        while d < -PI {
            d += 2.0 * PI;
        }
        acc += d;
        out.push(acc);
        prev = *p;
    }
    out
}

/// 参考位置（主听位）：位置权重最大者；并列取下标最小；全 0 权重取 0。
pub fn reference_position(plants: &PlantSet) -> usize {
    let mut best = 0usize;
    let mut bw = f64::NEG_INFINITY;
    for (i, p) in plants.positions.iter().enumerate() {
        if p.weight > bw {
            bw = p.weight;
            best = i;
        }
    }
    best
}

/// 频带内 bin 下标。
pub fn band_indices(cfg: &DualRateConfig, band: (f64, f64)) -> Vec<usize> {
    let freqs = cfg.freqs();
    freqs
        .iter()
        .enumerate()
        .filter(|(_, f)| **f >= band.0 - 1e-9 && **f <= band.1 + 1e-9)
        .map(|(k, _)| k)
        .collect()
}

/// 群延迟统计（ms）：对给定位置的所有 HF 卫星输入，按相位解缠中心差分计算，
/// Sub 输入不计入。全负群延迟（相位超前）保留真实负最大值，不再被 0 夹断；
/// 无有效样本时 mean/max 均为 NaN。
pub(crate) fn group_delay_stats_ms(
    total: &TotalResponse,
    position: usize,
    n_hf: usize,
    idx: &[usize],
    df: f64,
) -> (f64, f64) {
    let mut gd_sum = 0.0f64;
    let mut gd_max = f64::NEG_INFINITY;
    let mut gd_cnt = 0.0f64;
    for i in 0..n_hf {
        let phases: Vec<f64> = (0..total.freqs.len())
            .map(|k| total.total[position][i][k].arg())
            .collect();
        let u = unwrap_phase(&phases);
        for &k in idx {
            if k == 0 || k + 1 >= total.freqs.len() {
                continue;
            }
            let dphi = (u[k + 1] - u[k - 1]) / (2.0 * df);
            let gd_ms = -dphi / (2.0 * PI) * 1000.0;
            gd_sum += gd_ms;
            gd_cnt += 1.0;
            if gd_ms > gd_max {
                gd_max = gd_ms;
            }
        }
    }
    if gd_cnt > 0.0 {
        (gd_sum / gd_cnt, gd_max)
    } else {
        (f64::NAN, f64::NAN)
    }
}

/// 单频带指标。`total` 可来自任意阶段（基线、仅 LF、LF+HF、联合）。
pub fn evaluate_band(
    cfg: &DualRateConfig,
    plants: &PlantSet,
    total: &TotalResponse,
    target: &TargetCurve,
    band: (f64, f64),
    name: &str,
) -> BandMetrics {
    let targets = input_targets_with_lp(plants, cfg, target, &total.c_lp);
    evaluate_band_with_input_targets(cfg, plants, total, &targets, band, name)
}

/// 单频带指标核心：`targets[i][k]` 是已经算好的逐输入目标复响应（卫星为其目标曲线，
/// Sub 为单一系统目标 `T·C_LP`）。`evaluate_band` / `evaluate_system` 与
/// `evaluate_system_with_lane_targets` 共用同一套指标逻辑，保证逐 lane 目标与单目标口径一致。
fn evaluate_band_with_input_targets(
    cfg: &DualRateConfig,
    plants: &PlantSet,
    total: &TotalResponse,
    targets: &[Vec<Cx>],
    band: (f64, f64),
    name: &str,
) -> BandMetrics {
    let freqs = &total.freqs;
    let idx = band_indices(cfg, band);
    // 逐输入系统目标由调用方给定：卫星（i < n_hf）为其目标曲线（逐 lane 或单一 T）；
    // Sub（i >= n_hf，只 LF）为 T_sub = T·C_LP。Sub 无 HF 目标；其只 LF 的职责存在于
    // LF / 交越 / Full 低频段评估。
    let pweights = plants.position_weights();
    let n_p = plants.n_positions();
    let n_i = plants.n_inputs;
    let n_hf = plants.n_hf_speakers;
    let refp = reference_position(plants);
    // Sub 只在 <= 250 Hz（LF / 交越）进入指标；HF 段及 Full 高频段只评卫星。
    let in_scope = |i: usize, k: usize| -> bool { i < n_hf || freqs[k] <= 250.0 + 1e-9 };
    let mut err_pow = 0.0f64;
    let mut tgt_pow = 0.0f64;
    let mut ref_err_pow = 0.0f64;
    let mut ref_tgt_pow = 0.0f64;
    let mut avg_dev_sum = 0.0f64;
    let mut avg_dev_max = 0.0f64;
    let mut avg_dev_cnt = 0.0f64;
    let mut mag_sum = 0.0f64;
    let mut mag_max = 0.0f64;
    let mut mag_w = 0.0f64;
    let mut ph_num = 0.0f64;
    let mut ph_den = 0.0f64;
    for p in 0..n_p {
        let wp = pweights[p];
        for i in 0..n_i {
            for &k in &idx {
                if !in_scope(i, k) {
                    continue;
                }
                let m = total.total[p][i][k];
                let tk = targets[i][k];
                let e = m - tk;
                err_pow += wp * e.norm_sqr();
                tgt_pow += wp * tk.norm_sqr();
                if p == refp {
                    ref_err_pow += e.norm_sqr();
                    ref_tgt_pow += tk.norm_sqr();
                }
                let d = 20.0 * (m.norm().max(1e-12) / tk.norm().max(1e-12)).log10();
                let ad = d.abs();
                mag_sum += wp * ad;
                mag_w += wp;
                if ad > mag_max {
                    mag_max = ad;
                }
                // 相位只对卫星（i < n_hf）；Sub 无 HF 相位/目标。
                if i < n_hf && tk.norm() > 1e-6 {
                    let dphi = (m * tk.conj()).arg();
                    ph_num += wp * dphi * dphi;
                    ph_den += wp;
                }
            }
        }
    }
    // 平均幅度偏差（功率平均幅度 vs 目标）
    for i in 0..n_i {
        for &k in &idx {
            if !in_scope(i, k) {
                continue;
            }
            let mut pw = 0.0f64;
            for p in 0..n_p {
                pw += pweights[p] * total.total[p][i][k].norm_sqr();
            }
            let rms = pw.sqrt();
            let tk = targets[i][k].norm();
            let dev = (20.0 * rms.max(1e-12).log10() - 20.0 * tk.max(1e-12).log10()).abs();
            avg_dev_sum += dev;
            avg_dev_cnt += 1.0;
            if dev > avg_dev_max {
                avg_dev_max = dev;
            }
        }
    }
    let rms_complex_err_db = if tgt_pow > 1e-30 {
        10.0 * (err_pow / tgt_pow).log10()
    } else {
        f64::NAN
    };
    let ref_rms_complex_err_db = if ref_tgt_pow > 1e-30 {
        10.0 * (ref_err_pow / ref_tgt_pow).log10()
    } else {
        f64::NAN
    };
    // 空间标准差（跨位置，幅度 dB）
    let mut std_sum = 0.0f64;
    let mut std_max = 0.0f64;
    let mut std_cnt = 0.0f64;
    for &k in &idx {
        for i in 0..n_i {
            if !in_scope(i, k) {
                continue;
            }
            let mut mean = 0.0f64;
            for p in 0..n_p {
                mean += pweights[p] * 20.0 * total.total[p][i][k].norm().max(1e-12).log10();
            }
            let mut var = 0.0f64;
            for p in 0..n_p {
                let d = 20.0 * total.total[p][i][k].norm().max(1e-12).log10() - mean;
                var += pweights[p] * d * d;
            }
            let sd = var.sqrt();
            std_sum += sd;
            std_cnt += 1.0;
            if sd > std_max {
                std_max = sd;
            }
        }
    }
    // 群延迟：参考位置，跨输入统计（只看卫星；Sub 无 HF 相位/延迟目标）。
    let df = cfg.fs / cfg.nfft as f64;
    let (mean_group_delay_ms, max_group_delay_ms) =
        group_delay_stats_ms(total, refp, n_hf, &idx, df);
    BandMetrics {
        name: name.to_string(),
        f_lo_hz: band.0,
        f_hi_hz: band.1,
        rms_complex_err_db,
        ref_rms_complex_err_db,
        avg_mag_dev_mean_db: if avg_dev_cnt > 0.0 {
            avg_dev_sum / avg_dev_cnt
        } else {
            f64::NAN
        },
        avg_mag_dev_max_db: avg_dev_max,
        mag_mean_abs_dev_db: if mag_w > 0.0 {
            mag_sum / mag_w
        } else {
            f64::NAN
        },
        mag_max_abs_dev_db: mag_max,
        phase_rms_err_deg: if ph_den > 0.0 {
            (ph_num / ph_den).sqrt() * 180.0 / PI
        } else {
            f64::NAN
        },
        spatial_std_mean_db: if std_cnt > 0.0 {
            std_sum / std_cnt
        } else {
            f64::NAN
        },
        spatial_std_max_db: std_max,
        mean_group_delay_ms,
        max_group_delay_ms,
    }
}

/// 标准四频带：LF 25–150、Crossover 150–250、HF 250–16k、Full 25–16k。
pub const STANDARD_BANDS: [(&str, (f64, f64)); 4] = [
    ("LF 25-150", (25.0, 150.0)),
    ("Xover 150-250", (150.0, 250.0)),
    ("HF 250-16k", (250.0, 16_000.0)),
    ("Full 25-16k", (25.0, 16_000.0)),
];

/// 对四频带统一评估。
pub fn evaluate_system(
    cfg: &DualRateConfig,
    plants: &PlantSet,
    total: &TotalResponse,
    target: &TargetCurve,
) -> Vec<BandMetrics> {
    STANDARD_BANDS
        .iter()
        .map(|(name, band)| evaluate_band(cfg, plants, total, target, *band, name))
        .collect()
}

/// 对四频带统一评估，HF 卫星输入可用各自的逐 lane 目标曲线。
///
/// - `hf_lane_targets` 为空：与 [`evaluate_system`] 完全等价（返回 `Ok`，旧行为逐字段不变）。
/// - 非空：长度必须等于 `plants.n_hf_speakers`；第 i 个 HF 卫星输入（`i < n_hf_speakers`）
///   的目标复响应为 `hf_lane_targets[i].complex(cfg)`；低音炮输入（`i >= n_hf_speakers`，
///   只有 LF 支路）仍用单一系统目标 `target.complex(cfg) · total.c_lp`（旧口径）。
/// - 目标曲线 `gain_db` 长度必须等于 `cfg.bins()`（不匹配返回 `Err`，不 panic）。
///
/// 四频带（LF / Xover / HF / Full）的误差、幅度、相位、空间 std 与群延迟全部按上述逐输入
/// 目标评估。LF MIMO 种子/重解、联合目标/阶段指标与固定预算 HF 下的 LF 重优化可由
/// `joint::run_joint_calibration_with_lane_targets` /
/// `joint::optimize_lf_with_fixed_hf_with_lane_targets` 使用同一套逐输入目标（卫星逐 lane、
/// sub 单一系统目标）；本函数只负责按给定逐输入目标评估四频带指标。
pub fn evaluate_system_with_lane_targets(
    cfg: &DualRateConfig,
    plants: &PlantSet,
    total: &TotalResponse,
    target: &TargetCurve,
    hf_lane_targets: &[TargetCurve],
) -> anyhow::Result<Vec<BandMetrics>> {
    evaluate_system_with_lane_and_sub_targets(cfg, plants, total, target, hf_lane_targets, &[])
}

/// 与 [`evaluate_system_with_lane_targets`] 相同，并可另外给出逐 sub lane 目标曲线。
///
/// - `hf_lane_targets` 与 `sub_lane_targets` 都为空：与 [`evaluate_system`] 完全等价（旧行为逐字段不变）。
/// - `hf_lane_targets` 非空：卫星输入 `i < n_hf` 的目标为 `hf_lane_targets[i].complex(cfg)`。
/// - `sub_lane_targets` 非空：低音炮输入 `i >= n_hf` 的第 `j = i - n_hf` 个目标为
///   `sub_lane_targets[j].complex(cfg) · total.c_lp`（即 `S_j·C_LP`）；为空时低音炮仍为
///   单一系统目标 `target.complex(cfg) · total.c_lp`。
/// - 维度不合法（lane 数量不等于卫星/低音炮输入数，或 `gain_db` 长度不等于 `cfg.bins()`，
///   或 sub 曲线非有限）返回 `Err`，不 panic。
pub fn evaluate_system_with_lane_and_sub_targets(
    cfg: &DualRateConfig,
    plants: &PlantSet,
    total: &TotalResponse,
    target: &TargetCurve,
    hf_lane_targets: &[TargetCurve],
    sub_lane_targets: &[TargetCurve],
) -> anyhow::Result<Vec<BandMetrics>> {
    if hf_lane_targets.is_empty() && sub_lane_targets.is_empty() {
        return Ok(evaluate_system(cfg, plants, total, target));
    }
    let bins = cfg.bins();
    let n_hf_val = plants.n_hf_speakers;
    let n_sub_val = plants.n_inputs.saturating_sub(n_hf_val);
    let mut need_target_len = false;
    if !hf_lane_targets.is_empty() {
        if hf_lane_targets.len() != n_hf_val {
            anyhow::bail!(
                "逐 HF lane 目标曲线数量 {} 必须等于 HF 卫星数 n_hf_speakers={}",
                hf_lane_targets.len(),
                n_hf_val
            );
        }
        need_target_len = true;
        for (lane, curve) in hf_lane_targets.iter().enumerate() {
            if curve.gain_db.len() != bins {
                anyhow::bail!(
                    "HF lane {lane} 目标曲线 gain_db 长度 {} 必须等于频点数 cfg.bins()={bins}",
                    curve.gain_db.len()
                );
            }
        }
    }
    if !sub_lane_targets.is_empty() {
        if sub_lane_targets.len() != n_sub_val {
            anyhow::bail!(
                "逐 sub lane 目标曲线数量 {} 必须等于低音炮输入数 n_inputs - n_hf_speakers={n_sub_val}",
                sub_lane_targets.len()
            );
        }
        need_target_len = true;
        for (lane, curve) in sub_lane_targets.iter().enumerate() {
            if curve.gain_db.len() != bins {
                anyhow::bail!(
                    "sub lane {lane} 目标曲线 gain_db 长度 {} 必须等于频点数 cfg.bins()={bins}",
                    curve.gain_db.len()
                );
            }
            if !curve.gain_db.iter().all(|g| g.is_finite()) {
                anyhow::bail!("sub lane {lane} 目标曲线 gain_db 必须全为有限值");
            }
        }
    }
    if need_target_len && target.gain_db.len() != bins {
        anyhow::bail!(
            "单一系统目标曲线 gain_db 长度 {} 必须等于频点数 cfg.bins()={bins}",
            target.gain_db.len()
        );
    }
    if total.c_lp.len() < bins {
        anyhow::bail!(
            "TotalResponse.c_lp 长度 {} 小于频点数 cfg.bins()={bins}",
            total.c_lp.len()
        );
    }
    let n_i = plants.n_inputs;
    let base = target.complex(cfg);
    let sub_complex: Vec<Vec<Cx>> = sub_lane_targets
        .iter()
        .map(|curve| curve.complex(cfg))
        .collect();
    let mut targets: Vec<Vec<Cx>> = Vec::with_capacity(n_i);
    for i in 0..n_i {
        if i < n_hf_val {
            if hf_lane_targets.is_empty() {
                targets.push(base.clone());
            } else {
                targets.push(hf_lane_targets[i].complex(cfg));
            }
        } else {
            let j = i - n_hf_val;
            if sub_complex.is_empty() {
                targets.push(
                    (0..bins)
                        .map(|k| base[k] * total.c_lp[k])
                        .collect::<Vec<Cx>>(),
                );
            } else {
                targets.push(
                    (0..bins)
                        .map(|k| sub_complex[j][k] * total.c_lp[k])
                        .collect::<Vec<Cx>>(),
                );
            }
        }
    }
    Ok(STANDARD_BANDS
        .iter()
        .map(|(name, band)| {
            evaluate_band_with_input_targets(cfg, plants, total, &targets, *band, name)
        })
        .collect())
}

/// 两位置（或任意两组）声场的一致性：位置 a 与位置 b 的幅度 dB 差的均值/最大值。
pub fn inter_position_diff_db(
    cfg: &DualRateConfig,
    total: &TotalResponse,
    band: (f64, f64),
    pos_a: usize,
    pos_b: usize,
) -> (f64, f64) {
    let idx = band_indices(cfg, band);
    let mut sum = 0.0f64;
    let mut max = 0.0f64;
    let mut cnt = 0.0f64;
    for i in 0..total.total[0].len() {
        for &k in &idx {
            let a = 20.0 * total.total[pos_a][i][k].norm().max(1e-12).log10();
            let b = 20.0 * total.total[pos_b][i][k].norm().max(1e-12).log10();
            let d = (a - b).abs();
            sum += d;
            cnt += 1.0;
            if d > max {
                max = d;
            }
        }
    }
    (sum / cnt.max(1.0), max)
}

/// 指标表（Markdown）。
pub fn metrics_table(rows: &[BandMetrics]) -> String {
    let mut s = String::new();
    s.push_str("| 频带 | 逐位置复误差 (dB) | 参考位复误差 (dB) | 平均幅度偏差 均值/最大 (dB) | 逐位置幅度偏差 均值/最大 (dB) | 相位误差 RMS (°) | 跨位置 std 均值/最大 (dB) | 群延迟 均值/最大 (ms) |\n");
    s.push_str("|---|---:|---:|---:|---:|---:|---:|---:|\n");
    for r in rows {
        s.push_str(&format!(
            "| {} | {:.2} | {:.2} | {:.2} / {:.2} | {:.2} / {:.2} | {:.1} | {:.2} / {:.2} | {:.2} / {:.2} |\n",
            r.name,
            r.rms_complex_err_db,
            r.ref_rms_complex_err_db,
            r.avg_mag_dev_mean_db,
            r.avg_mag_dev_max_db,
            r.mag_mean_abs_dev_db,
            r.mag_max_abs_dev_db,
            r.phase_rms_err_deg,
            r.spatial_std_mean_db,
            r.spatial_std_max_db,
            r.mean_group_delay_ms,
            r.max_group_delay_ms
        ));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crossover::Crossover;
    use crate::linalg::Cx;
    use crate::model::{
        total_response, HfSolution, LfSolution, PlantSet, PositionPlant, TargetCurve,
    };

    fn one_plant(cfg: &DualRateConfig) -> PlantSet {
        let freqs = cfg.freqs();
        let bins = freqs.len();
        let mut h = vec![vec![Cx::new(0.0, 0.0); bins]; 2];
        for k in 0..bins {
            let f = freqs[k];
            for s in 0..2 {
                let delay = 100.0 + 30.0 * s as f64;
                h[s][k] = Cx::from_polar(0.5, -2.0 * PI * f * delay / cfg.fs);
            }
        }
        PlantSet {
            positions: vec![PositionPlant {
                name: "P0".into(),
                weight: 1.0,
                h,
            }],
            n_speakers: 2,
            n_inputs: 2,
            n_hf_speakers: 2,
            freqs,
            fs: cfg.fs,
        }
    }

    #[test]
    fn baseline_metrics_sane_and_target_delay_recovered() {
        let cfg = DualRateConfig::default();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let plants = one_plant(&cfg);
        let lf = LfSolution::identity(&cfg, 2, 2);
        let hf = HfSolution::identity(&cfg, 2);
        let tr = total_response(&plants, &lf, &hf, &xover, &cfg).unwrap();
        let target = TargetCurve::flat(&cfg.freqs(), 0.0, cfg.target_delay);
        let rows = evaluate_system(&cfg, &plants, &tr, &target);
        for r in &rows {
            assert!(r.rms_complex_err_db.is_finite());
            assert!(r.mag_mean_abs_dev_db.is_finite());
            assert!(r.avg_mag_dev_mean_db.is_finite());
            assert!(r.ref_rms_complex_err_db.is_finite());
        }
        // 单位置：逐位置 = 参考位；幅度偏差 6.02 dB（H=0.5 vs 目标 1）；平均幅度偏差同为 6.02 dB
        let lf_row = &rows[0];
        assert!(
            (lf_row.mag_mean_abs_dev_db - 6.02).abs() < 0.1,
            "mag dev {}",
            lf_row.mag_mean_abs_dev_db
        );
        assert!(
            (lf_row.avg_mag_dev_mean_db - 6.02).abs() < 0.1,
            "avg mag dev {}",
            lf_row.avg_mag_dev_mean_db
        );
        assert!((lf_row.rms_complex_err_db - lf_row.ref_rms_complex_err_db).abs() < 1e-9);
        // 基线（未校准）不含 target_delay：群延迟 ≈ plant 延迟（100 samples = 2.08 ms）+ LR4 全通群延迟
        let full = &rows[3];
        assert!(
            full.mean_group_delay_ms > 1.8 && full.mean_group_delay_ms < 3.5,
            "gd {}",
            full.mean_group_delay_ms
        );
        assert!(
            full.rms_complex_err_db > 0.5 && full.rms_complex_err_db < 2.0,
            "err {}",
            full.rms_complex_err_db
        );
        let _ = metrics_table(&rows);
    }

    #[test]
    fn group_delay_stats_preserves_negative_max_and_handles_empty_band() {
        let cfg = DualRateConfig::default();
        let freqs = cfg.freqs();
        let bins = freqs.len();
        let mut row = vec![Cx::new(0.0, 0.0); bins];
        for (k, f) in freqs.iter().enumerate() {
            let phase = 2.0 * PI * f * 100.0 / cfg.fs;
            row[k] = Cx::from_polar(1.0, phase);
        }
        let zero = vec![vec![vec![Cx::new(0.0, 0.0); bins]]];
        let total = TotalResponse {
            freqs: freqs.clone(),
            c_lp: vec![Cx::new(1.0, 0.0); bins],
            c_hp: vec![],
            lf: zero.clone(),
            hf: zero.clone(),
            total: vec![vec![row]],
        };
        let idx = band_indices(&cfg, (25.0, 16_000.0));
        let df = cfg.fs / cfg.nfft as f64;
        let (mean, max) = group_delay_stats_ms(&total, 0, 1, &idx, df);
        let expected = -100.0 / cfg.fs * 1000.0;
        assert!(
            (mean - expected).abs() < 0.05,
            "平均群延迟应约为 -2.08 ms，实际 {mean}"
        );
        assert!(
            (max - expected).abs() < 0.05 && max < 0.0,
            "全负群延迟的最大值必须保留真实负值而不是被 0 夹断：{max}"
        );
        let (empty_mean, empty_max) = group_delay_stats_ms(&total, 0, 1, &[0usize], df);
        assert!(
            empty_mean.is_nan() && empty_max.is_nan(),
            "无有效样本时 mean/max 必须为 NaN"
        );
    }

    #[test]
    fn phase_unwrap_handles_wrap() {
        let p = [0.0, 3.0, -3.0, 0.0];
        let u = unwrap_phase(&p);
        assert!((u[1] - 3.0).abs() < 1e-12);
        assert!((u[2] - (3.0 + (2.0 * PI - 6.0))).abs() < 1e-12);
        assert!((u[3] - (u[2] + 3.0)).abs() < 1e-12);
    }

    /// 2 只 HF 卫星 + 1 只 Sub（只 LF）的三输入 plant，用于验证逐 lane 目标与旧单目标路径的
    /// 逐字段等价性（含 sub 用 T·C_LP 的口径）。合成夹具，非实测。
    fn two_hf_plus_sub(cfg: &DualRateConfig) -> PlantSet {
        let freqs = cfg.freqs();
        let bins = freqs.len();
        let n_s = 3usize;
        let mut h = vec![vec![Cx::new(0.0, 0.0); bins]; n_s];
        for k in 0..bins {
            let f = freqs[k];
            for s in 0..n_s {
                let delay = 100.0 + 30.0 * s as f64;
                h[s][k] = Cx::from_polar(0.5, -2.0 * PI * f * delay / cfg.fs);
            }
        }
        PlantSet {
            positions: vec![PositionPlant {
                name: "P0".into(),
                weight: 1.0,
                h,
            }],
            n_speakers: n_s,
            n_inputs: n_s,
            n_hf_speakers: 2,
            freqs,
            fs: cfg.fs,
        }
    }

    fn assert_band_eq(a: &BandMetrics, b: &BandMetrics, label: &str) {
        let fields = [
            (
                "rms_complex_err_db",
                a.rms_complex_err_db,
                b.rms_complex_err_db,
            ),
            (
                "ref_rms_complex_err_db",
                a.ref_rms_complex_err_db,
                b.ref_rms_complex_err_db,
            ),
            (
                "avg_mag_dev_mean_db",
                a.avg_mag_dev_mean_db,
                b.avg_mag_dev_mean_db,
            ),
            (
                "avg_mag_dev_max_db",
                a.avg_mag_dev_max_db,
                b.avg_mag_dev_max_db,
            ),
            (
                "mag_mean_abs_dev_db",
                a.mag_mean_abs_dev_db,
                b.mag_mean_abs_dev_db,
            ),
            (
                "mag_max_abs_dev_db",
                a.mag_max_abs_dev_db,
                b.mag_max_abs_dev_db,
            ),
            (
                "phase_rms_err_deg",
                a.phase_rms_err_deg,
                b.phase_rms_err_deg,
            ),
            (
                "spatial_std_mean_db",
                a.spatial_std_mean_db,
                b.spatial_std_mean_db,
            ),
            (
                "spatial_std_max_db",
                a.spatial_std_max_db,
                b.spatial_std_max_db,
            ),
            (
                "mean_group_delay_ms",
                a.mean_group_delay_ms,
                b.mean_group_delay_ms,
            ),
            (
                "max_group_delay_ms",
                a.max_group_delay_ms,
                b.max_group_delay_ms,
            ),
        ];
        assert_eq!(a.name, b.name, "{label}: name");
        assert_eq!(a.f_lo_hz, b.f_lo_hz, "{label}: f_lo_hz");
        assert_eq!(a.f_hi_hz, b.f_hi_hz, "{label}: f_hi_hz");
        for (field, x, y) in fields {
            assert_eq!(x, y, "{label}: {field}");
        }
    }

    #[test]
    fn lane_targets_empty_and_shared_match_evaluate_system_fieldwise() {
        let cfg = DualRateConfig::default();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let plants = two_hf_plus_sub(&cfg);
        let lf = LfSolution::identity(&cfg, 3, 3);
        let hf = HfSolution::identity(&cfg, 2);
        let tr = total_response(&plants, &lf, &hf, &xover, &cfg).unwrap();
        let target = TargetCurve::flat(&cfg.freqs(), 0.0, cfg.target_delay);
        let single = evaluate_system(&cfg, &plants, &tr, &target);
        let empty = evaluate_system_with_lane_targets(&cfg, &plants, &tr, &target, &[])
            .expect("空逐 lane 目标必须 Ok");
        for (a, b) in single.iter().zip(empty.iter()) {
            assert_band_eq(a, b, "empty lane targets vs evaluate_system");
        }
        // 两条 HF lane 目标都与单一 target 相同：四频带（含 sub 的 T·C_LP）逐字段等于旧路径。
        let shared = evaluate_system_with_lane_targets(
            &cfg,
            &plants,
            &tr,
            &target,
            &[target.clone(), target.clone()],
        )
        .expect("逐 lane 目标与单目标相同时必须 Ok");
        for (a, b) in single.iter().zip(shared.iter()) {
            assert_band_eq(a, b, "shared lane targets vs evaluate_system");
        }
        // 空 slice 保持旧行为：即使 target gain_db 长度不匹配也不报错（旧 evaluate_system 不 panic）。
        let short = TargetCurve {
            gain_db: vec![0.0; 3],
            delay_samples: 0,
        };
        assert!(evaluate_system_with_lane_targets(&cfg, &plants, &tr, &short, &[]).is_ok());
    }

    #[test]
    fn per_lane_targets_change_hf_and_full_metrics() {
        let cfg = DualRateConfig::default();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let plants = one_plant(&cfg);
        let lf = LfSolution::identity(&cfg, 2, 2);
        let hf = HfSolution::identity(&cfg, 2);
        let tr = total_response(&plants, &lf, &hf, &xover, &cfg).unwrap();
        let target = TargetCurve::flat(&cfg.freqs(), 0.0, cfg.target_delay);
        let mut tilted = target.clone();
        for (k, f) in cfg.freqs().iter().enumerate() {
            if *f < 500.0 {
                tilted.gain_db[k] -= 3.0;
            } else if *f > 2_000.0 {
                tilted.gain_db[k] += 6.0;
            }
        }
        let single = evaluate_system(&cfg, &plants, &tr, &target);
        let lanes = [target.clone(), tilted.clone()];
        let per_lane = evaluate_system_with_lane_targets(&cfg, &plants, &tr, &target, &lanes)
            .expect("逐 lane 目标评估必须 Ok");
        assert_eq!(per_lane.len(), 4);
        let hf_mag_diff = (per_lane[2].avg_mag_dev_mean_db - single[2].avg_mag_dev_mean_db).abs();
        let hf_rms_diff = (per_lane[2].rms_complex_err_db - single[2].rms_complex_err_db).abs();
        println!(
            "per-lane vs single: HF rms {:.6} -> {:.6} dB (delta {:.6}); HF avg_mag {:.6} -> {:.6} dB (delta {:.6}); Full rms {:.6} -> {:.6} dB; Full avg_mag {:.6} -> {:.6} dB",
            single[2].rms_complex_err_db,
            per_lane[2].rms_complex_err_db,
            hf_rms_diff,
            single[2].avg_mag_dev_mean_db,
            per_lane[2].avg_mag_dev_mean_db,
            hf_mag_diff,
            single[3].rms_complex_err_db,
            per_lane[3].rms_complex_err_db,
            single[3].avg_mag_dev_mean_db,
            per_lane[3].avg_mag_dev_mean_db
        );
        assert!(
            hf_mag_diff > 0.05 || hf_rms_diff > 1e-3,
            "lane1 目标 +6/-3 dB 必须改变 HF 指标：avg_mag_diff={hf_mag_diff}, rms_diff={hf_rms_diff}"
        );
        // 交换 lane 对应关系后结果必须不同，证明按 lane 使用各自目标而非统一平均。
        let swapped = evaluate_system_with_lane_targets(
            &cfg,
            &plants,
            &tr,
            &target,
            &[tilted, target.clone()],
        )
        .expect("交换 lane 目标评估必须 Ok");
        let swap_diff = (swapped[2].rms_complex_err_db - per_lane[2].rms_complex_err_db).abs();
        assert!(
            swap_diff > 1e-6,
            "交换两条 lane 的目标后 HF 指标必须变化：diff={swap_diff}"
        );
    }

    #[test]
    fn lane_target_length_and_gain_errors() {
        let cfg = DualRateConfig::default();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let plants = one_plant(&cfg);
        let lf = LfSolution::identity(&cfg, 2, 2);
        let hf = HfSolution::identity(&cfg, 2);
        let tr = total_response(&plants, &lf, &hf, &xover, &cfg).unwrap();
        let target = TargetCurve::flat(&cfg.freqs(), 0.0, cfg.target_delay);
        let err = evaluate_system_with_lane_targets(
            &cfg,
            &plants,
            &tr,
            &target,
            std::slice::from_ref(&target),
        )
        .expect_err("lane 数不等于 n_hf_speakers 必须 Err");
        assert!(err.to_string().contains("n_hf_speakers"), "{err}");
        let too_many = vec![target.clone(); 3];
        assert!(evaluate_system_with_lane_targets(&cfg, &plants, &tr, &target, &too_many).is_err());
        let short_lane = TargetCurve {
            gain_db: vec![0.0; 3],
            delay_samples: 0,
        };
        let err = evaluate_system_with_lane_targets(
            &cfg,
            &plants,
            &tr,
            &target,
            &[target.clone(), short_lane],
        )
        .expect_err("lane 目标 gain_db 长度不等于 bins 必须 Err");
        assert!(err.to_string().contains("gain_db"), "{err}");
        let short_base = TargetCurve {
            gain_db: vec![0.0; 3],
            delay_samples: 0,
        };
        assert!(evaluate_system_with_lane_targets(
            &cfg,
            &plants,
            &tr,
            &short_base,
            &[target.clone(), target.clone()],
        )
        .is_err());
    }

    #[test]
    fn reference_position_picks_max_weight() {
        let cfg = DualRateConfig::default();
        let mut plants = one_plant(&cfg);
        plants.positions[0].weight = 0.5;
        let mut p1 = plants.positions[0].clone();
        p1.name = "P1".into();
        p1.weight = 1.0;
        plants.positions.push(p1);
        assert_eq!(reference_position(&plants), 1);
    }
}
