//! 延迟自由度实验：可选「延迟自由度」层（Dirac ART 类时域对齐思路的频域接入）。
//!
//! **SIMULATED ONLY**：本 crate 是离线设计沙盒；本模块只做设计期计算，不进实时路径。
//!
//! ## 做什么
//! 现有求解在频域逐点做复最小二乘，每个声源每频点一个复权重——它**已经**隐含了
//! "相对时延"：把某个源的复权重整体乘 e^{+jωd} 等价于该源晚 d 个样本到达。为了让
//! 「整数延迟」成为显式、可部署的自由度，本层为每个声源引入 d_i ∈ [0, max_delay]，
//! 按样本量化，并把它放在**声源到座位之间**（即把设计植物旋转成
//!
//!   H'_{m,i}(f_k) = H_{m,i}(f_k) · exp(−j·2π·f_k·d_i/fs)
//!
//! ），然后在这组固定延迟下照旧解频域权重。产物 = 现有 FIR（不变形制）+ 每源整数
//! 延迟 d_i（报告 delay 块）。运行期把 d_i 加在每源 FIR **之后**（等效于每个源
//! 的播放通道晚 d_i 个样本），整组参数在方案切换的块边界一次性生效；不新增实时缓冲
//! （延迟线由现有保护段/通道延迟实现，见报告 §7）。
//!
//! ## 延迟怎么选
//! 目标点是「多源在受控座位上的相干叠加能力」（ART 的时域能量管理在频域的读法）：
//!
//!   G_mk(d) = |Σ_i H_{m,i}(f_k)·e^{−jω_k d_i}|² / (N · Σ_i |H_{m,i}(f_k)|²)  ∈ [0,1]
//!
//! G = 1 表示该座位/频点上所有源同相到达（能量最大），G 小表示互相抵消。搜索最大化
//! 设计点 × 频点上的平均 G（确定性坐标下降：粗扫 1 ms → 细扫 0.125 ms → 1 样本微调，
//! 源 0 固定为参考，其余源相对它延迟）。这是「先粗搜延迟组合使目标点相干能量最大，
//! 再在固定延迟下解频域权重」的实现，对应任务给出的第一种方案。
//!
//! ## 诚实边界（必须与结果一起读）
//! 逐频点复最小二乘对「每源整体相位旋转」是**规范不变**的：把 H 的第 i 列乘 e^{−jωd_i}，
//! 解 f 会乘 e^{+jωd_i}，压力 Σ H f 逐位不变（penalty/帽/权都逐点不变）。因此本层
//! **不可能**改善理想频域解的目标达成度；它改变的是
//!   (a) 延迟向量本身作为可部署参数（受 FIR 抽头/因果/实时预算约束时的实现方式）；
//!   (b) 频域采样 FIR 的时域实现误差（延迟把每源修正量搬到窗内不同位置）。
//! 两者都不改变理想解。早期实现层延迟实验（tests/art_delay.rs）就是去量「实现层」还剩多少
//! 可回收收益；结论（HANDOFF …/ART-DELAY.md）是 ~0。本模块默认关闭，关闭时
//! RunConfig::default().delay.enabled == false 且报告/数值与旧路径逐位一致。

use crate::report::Json;
use crate::solve::Cx;

/// 延迟层配置（默认关闭 = 旧行为逐位不变）。
#[derive(Clone, Debug)]
pub struct DelayConfig {
    /// 是否启用延迟自由度层。
    pub enabled: bool,
    /// 每源最大延迟（ms）。默认 20 ms；样本数 = round(ms·fs/1000)。
    pub max_delay_ms: f64,
    /// 粗扫步长（ms）。默认 1.0。
    pub coarse_step_ms: f64,
    /// 细扫步长（ms）。默认 0.125。
    pub fine_step_ms: f64,
    /// 细扫后的逐样本微调半径（样本）。默认 8。
    pub micro_radius_samples: usize,
    /// 坐标下降轮数。默认 2。
    pub rounds: usize,
}

impl Default for DelayConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_delay_ms: 20.0,
            coarse_step_ms: 1.0,
            fine_step_ms: 0.125,
            micro_radius_samples: 8,
            rounds: 2,
        }
    }
}

impl DelayConfig {
    /// 最大延迟样本数（四舍五入，至少 0）。
    pub fn max_delay_samples(&self, fs: f64) -> usize {
        if !(fs.is_finite() && fs > 0.0) || !self.max_delay_ms.is_finite() {
            return 0;
        }
        (self.max_delay_ms * fs / 1000.0).round().max(0.0) as usize
    }

    /// 启用层的便利构造（其余参数取默认）。
    pub fn enabled(max_delay_ms: f64) -> Self {
        Self {
            enabled: true,
            max_delay_ms,
            ..Self::default()
        }
    }

    /// 报告用 JSON。
    pub fn json(&self, fs: f64) -> Json {
        Json::Obj(vec![
            ("enabled".to_string(), Json::Bool(self.enabled)),
            ("max_delay_ms".to_string(), Json::num(self.max_delay_ms)),
            (
                "max_delay_samples".to_string(),
                Json::Num(self.max_delay_samples(fs) as f64),
            ),
            ("coarse_step_ms".to_string(), Json::num(self.coarse_step_ms)),
            ("fine_step_ms".to_string(), Json::num(self.fine_step_ms)),
            (
                "micro_radius_samples".to_string(),
                Json::Num(self.micro_radius_samples as f64),
            ),
            ("rounds".to_string(), Json::Num(self.rounds as f64)),
            (
                "search_objective".to_string(),
                Json::str("maximize mean coherent gain G_mk over design points x bins"),
            ),
            (
                "note".to_string(),
                Json::str(
                    "d_i is applied after each source FIR (integer samples); the per-bin complex LS is gauge-invariant under source phase rotation, so this layer cannot change the ideal target attainment",
                ),
            ),
        ])
    }
}

/// 延迟搜索结果。
#[derive(Clone, Debug)]
pub struct DelaySearch {
    /// 每源整数延迟（样本），与 source 顺序一致；最小值为 0（源 0 固定为参考）。
    pub delays_samples: Vec<usize>,
    /// 搜索前（全 0 延迟）设计点 × 频点的平均相干增益 ∈ [0,1]。
    pub coherence_before: f64,
    /// 搜索后平均相干增益。
    pub coherence_after: f64,
    /// 10·log10(after/before)（dB；>0 = 相干叠加变强）。
    pub coherence_gain_db: f64,
    /// 实际评估的候选数。
    pub candidates_evaluated: u64,
}

impl DelaySearch {
    /// 每源延迟（ms）。
    pub fn delays_ms(&self, fs: f64) -> Vec<f64> {
        self.delays_samples
            .iter()
            .map(|d| 1000.0 * *d as f64 / fs)
            .collect()
    }

    /// 报告用 JSON（source_ids 用于逐源标注）。
    pub fn json(&self, fs: f64, source_ids: &[String]) -> Json {
        let ms = self.delays_ms(fs);
        let sources: Vec<Json> = self
            .delays_samples
            .iter()
            .enumerate()
            .map(|(i, d)| {
                Json::Obj(vec![
                    (
                        "id".to_string(),
                        Json::str(
                            source_ids
                                .get(i)
                                .cloned()
                                .unwrap_or_else(|| format!("S{}", i + 1)),
                        ),
                    ),
                    ("delay_samples".to_string(), Json::Num(*d as f64)),
                    ("delay_ms".to_string(), Json::num(ms[i])),
                ])
            })
            .collect();
        Json::Obj(vec![
            ("sources".to_string(), Json::Arr(sources)),
            (
                "coherence_before".to_string(),
                Json::num(self.coherence_before),
            ),
            (
                "coherence_after".to_string(),
                Json::num(self.coherence_after),
            ),
            (
                "coherence_gain_db".to_string(),
                Json::num(self.coherence_gain_db),
            ),
            (
                "candidates_evaluated".to_string(),
                Json::Num(self.candidates_evaluated as f64),
            ),
        ])
    }
}

/// 每源每频点的复相位 e^{−jω_k d_i}（d_i 为样本）。
fn delay_phases(freqs_hz: &[f64], fs: f64, delays: &[usize]) -> Result<Vec<Vec<Cx>>, String> {
    if !(fs.is_finite() && fs > 0.0) {
        return Err(format!("delay: fs={fs} 非法"));
    }
    let mut out: Vec<Vec<Cx>> = Vec::with_capacity(delays.len());
    for d in delays {
        let mut row = Vec::with_capacity(freqs_hz.len());
        for f in freqs_hz {
            if !f.is_finite() || *f < 0.0 {
                return Err(format!("delay: 频点 {f} 非法"));
            }
            let w = std::f64::consts::TAU * f / fs;
            row.push(Cx::exp_neg_j(w * *d as f64));
        }
        out.push(row);
    }
    Ok(out)
}

/// 把每源整数延迟并入植物：H'[m][k][i] = H[m][k][i]·e^{−jω_k d_i}。
///
/// delays.len() 必须等于声源数；返回结构与输入相同（[mic][bin][source]）。
pub fn h_with_delays(
    h: &[Vec<Vec<Cx>>],
    freqs_hz: &[f64],
    fs: f64,
    delays: &[usize],
) -> Result<Vec<Vec<Vec<Cx>>>, String> {
    let n_src = h
        .first()
        .and_then(|mic| mic.first())
        .map(|hk| hk.len())
        .unwrap_or(0);
    if n_src == 0 {
        return Err("delay: 空 H".to_string());
    }
    if delays.len() != n_src {
        return Err(format!(
            "delay: delays.len()={} != n_src={}",
            delays.len(),
            n_src
        ));
    }
    let phases = delay_phases(freqs_hz, fs, delays)?;
    let mut out: Vec<Vec<Vec<Cx>>> = Vec::with_capacity(h.len());
    for mic in h {
        let mut per_bin: Vec<Vec<Cx>> = Vec::with_capacity(mic.len());
        for (ki, hk) in mic.iter().enumerate() {
            let mut row = Vec::with_capacity(n_src);
            for (ni, value) in hk.iter().enumerate() {
                let ph = phases[ni].get(ki).copied().unwrap_or_else(Cx::one);
                row.push(value.mul(ph));
            }
            per_bin.push(row);
        }
        out.push(per_bin);
    }
    Ok(out)
}

/// 设计点 × 频点的平均相干增益 ∈ [0,1]（1 = 所有源同相到达）。
///
/// G_mk = |Σ_i H_{m,i}(f_k)·e^{−jω_k d_i}|² / (N·Σ_i |H_{m,i}(f_k)|²)
pub fn mean_coherence(
    h_design: &[Vec<Vec<Cx>>],
    freqs_hz: &[f64],
    fs: f64,
    delays: &[usize],
) -> Result<f64, String> {
    let n_src = h_design
        .first()
        .and_then(|mic| mic.first())
        .map(|hk| hk.len())
        .unwrap_or(0);
    if n_src == 0 {
        return Err("delay: 空 H".to_string());
    }
    if delays.len() != n_src {
        return Err("delay: delays 长度 != 声源数".to_string());
    }
    let phases = delay_phases(freqs_hz, fs, delays)?;
    let mut sum = 0.0f64;
    let mut cells = 0usize;
    for mic in h_design {
        for (ki, hk) in mic.iter().enumerate() {
            let mut coherent = Cx::zero();
            let mut total_power = 0.0f64;
            for (ni, value) in hk.iter().enumerate() {
                coherent = coherent.add(value.mul(phases[ni][ki]));
                total_power += value.norm_sqr();
            }
            let denom = n_src as f64 * total_power;
            if denom > 0.0 {
                sum += coherent.norm_sqr() / denom;
                cells += 1;
            }
        }
    }
    if cells == 0 {
        return Err("delay: 无有效 (mic,bin) 单元".to_string());
    }
    Ok(sum / cells as f64)
}

/// 在设计点上搜索每源整数延迟（确定性坐标下降）。
///
/// 目标：最大化 [mean_coherence]；源 0 固定为参考（d_0 = 0），其余源依次在
/// 0..=max_delay 上粗扫 → 细扫 → 逐样本微调，重复 cfg.rounds 轮。
pub fn search_delays(
    h_design: &[Vec<Vec<Cx>>],
    freqs_hz: &[f64],
    fs: f64,
    cfg: &DelayConfig,
) -> Result<DelaySearch, String> {
    if !(fs.is_finite() && fs > 0.0) {
        return Err(format!("delay: fs={fs} 非法"));
    }
    if freqs_hz.is_empty() {
        return Err("delay: 空频点".to_string());
    }
    let n_src = h_design
        .first()
        .and_then(|mic| mic.first())
        .map(|hk| hk.len())
        .unwrap_or(0);
    if n_src == 0 {
        return Err("delay: 空 H".to_string());
    }
    let n_bins = freqs_hz.len();
    let n_mics = h_design.len();
    for (mi, mic) in h_design.iter().enumerate() {
        if mic.len() != n_bins {
            return Err(format!(
                "delay: h[{}].len()={} != n_bins={}",
                mi,
                mic.len(),
                n_bins
            ));
        }
    }
    let max_samples = cfg.max_delay_samples(fs);
    let coarse = ((cfg.coarse_step_ms * fs / 1000.0).round() as usize).max(1);
    let fine = ((cfg.fine_step_ms * fs / 1000.0).round() as usize).max(1);
    let micro = cfg.micro_radius_samples.max(1);
    // 逐 (mic,bin) 的归一化分母 = N·Σ_i|H|²（与延迟无关）
    let mut denom: Vec<Vec<f64>> = Vec::with_capacity(n_mics);
    for mic in h_design {
        let mut row = Vec::with_capacity(n_bins);
        for hk in mic {
            let mut p = 0.0f64;
            for v in hk {
                p += v.norm_sqr();
            }
            row.push(n_src as f64 * p);
        }
        denom.push(row);
    }
    if denom.iter().flatten().all(|d| *d <= 0.0) {
        return Err("delay: H 全零，无法搜索".to_string());
    }
    // 每个候选延迟值的相位表 [0..=max][bin]
    let mut phase_table: Vec<Vec<Cx>> = Vec::with_capacity(max_samples + 1);
    for d in 0..=max_samples {
        let mut row = Vec::with_capacity(n_bins);
        for f in freqs_hz {
            let w = std::f64::consts::TAU * f / fs;
            row.push(Cx::exp_neg_j(w * d as f64));
        }
        phase_table.push(row);
    }
    let mut delays = vec![0usize; n_src];
    let coherence_before = mean_coherence(h_design, freqs_hz, fs, &delays)?;
    let mut candidates_evaluated = 0u64;
    // 预计算各源 H[mi][ki][n]，避免重复索引
    let h_src: Vec<Vec<Vec<Cx>>> = (0..n_src)
        .map(|n| {
            h_design
                .iter()
                .map(|mic| mic.iter().map(|hk| hk[n]).collect())
                .collect()
        })
        .collect();
    // 给定「其他源」的复数和 base[mi][ki]，求第 n 个源取延迟 d 时的平均相干增益。
    let eval = |base: &[Vec<Cx>],
                n: usize,
                d: usize,
                candidates: &mut u64,
                phase: &[Vec<Cx>],
                denom: &[Vec<f64>]|
     -> f64 {
        *candidates += 1;
        let ph = &phase[d];
        let mut sum = 0.0f64;
        let mut cells = 0usize;
        for mi in 0..n_mics {
            for ki in 0..n_bins {
                if denom[mi][ki] <= 0.0 {
                    continue;
                }
                let total = base[mi][ki].add(h_src[n][mi][ki].mul(ph[ki]));
                sum += total.norm_sqr() / denom[mi][ki];
                cells += 1;
            }
        }
        if cells == 0 {
            f64::NEG_INFINITY
        } else {
            sum / cells as f64
        }
    };
    let rounds = cfg.rounds.max(1);
    for _round in 0..rounds {
        for n in 1..n_src {
            // base = 其他源在当前延迟下的复数和：Σ_{i≠n} H_i·e^{-jωd_i}
            let mut base: Vec<Vec<Cx>> = Vec::with_capacity(n_mics);
            for mi in 0..n_mics {
                let mut row = Vec::with_capacity(n_bins);
                for ki in 0..n_bins {
                    let mut acc = Cx::zero();
                    for (i, hk) in h_design[mi][ki].iter().enumerate() {
                        if i == n {
                            continue;
                        }
                        let ph = &phase_table[delays[i]][ki];
                        acc = acc.add(hk.mul(*ph));
                    }
                    row.push(acc);
                }
                base.push(row);
            }
            let mut best_d = delays[n];
            let mut best_obj = eval(
                &base,
                n,
                best_d,
                &mut candidates_evaluated,
                &phase_table,
                &denom,
            );
            // 粗扫
            let mut d = 0usize;
            while d <= max_samples {
                let obj = eval(&base, n, d, &mut candidates_evaluated, &phase_table, &denom);
                if obj > best_obj + 1e-15 {
                    best_obj = obj;
                    best_d = d;
                }
                d += coarse;
            }
            if max_samples % coarse != 0 {
                let obj = eval(
                    &base,
                    n,
                    max_samples,
                    &mut candidates_evaluated,
                    &phase_table,
                    &denom,
                );
                if obj > best_obj + 1e-15 {
                    best_obj = obj;
                    best_d = max_samples;
                }
            }
            // 细扫（粗扫格点邻域）
            let lo = best_d.saturating_sub(coarse);
            let hi = (best_d + coarse).min(max_samples);
            let mut d = lo;
            while d <= hi {
                let obj = eval(&base, n, d, &mut candidates_evaluated, &phase_table, &denom);
                if obj > best_obj + 1e-15 {
                    best_obj = obj;
                    best_d = d;
                }
                d += fine;
            }
            // 逐样本微调
            let lo = best_d.saturating_sub(micro);
            let hi = (best_d + micro).min(max_samples);
            for d in lo..=hi {
                let obj = eval(&base, n, d, &mut candidates_evaluated, &phase_table, &denom);
                if obj > best_obj + 1e-15 {
                    best_obj = obj;
                    best_d = d;
                }
            }
            delays[n] = best_d;
        }
    }
    // 归零参考：所有延迟减去最小值（相干性与整体平移无关；保证最小延迟 = 0，不白增时延）
    let min_d = delays.iter().copied().min().unwrap_or(0);
    for d in delays.iter_mut() {
        *d -= min_d;
    }
    let coherence_after = mean_coherence(h_design, freqs_hz, fs, &delays)?;
    let coherence_gain_db = if coherence_before > 0.0 && coherence_after > 0.0 {
        10.0 * (coherence_after / coherence_before).log10()
    } else {
        f64::NAN
    };
    Ok(DelaySearch {
        delays_samples: delays,
        coherence_before,
        coherence_after,
        coherence_gain_db,
        candidates_evaluated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cx(re: f64, im: f64) -> Cx {
        Cx::new(re, im)
    }

    /// 两个源在单频点、单 mic：H = [1, e^{jπ/2}]（相差 90°）。
    /// 延迟 d=0 时 |1 + j|² = 2，分母 N·Σ|H|² = 2·2 = 4 → G = 0.5；
    /// 延迟 1 样本（π/2）使第二源同相，G = 1。
    #[test]
    fn mean_coherence_hand_computed() {
        let h = vec![vec![vec![cx(1.0, 0.0), cx(0.0, 1.0)]]];
        let freqs = [12000.0f64];
        let g0 = mean_coherence(&h, &freqs, 48000.0, &[0, 0]).expect("g0");
        assert!((g0 - 0.5).abs() < 1e-12, "g0={g0}");
        let g1 = mean_coherence(&h, &freqs, 48000.0, &[0, 1]).expect("g1");
        assert!((g1 - 1.0).abs() < 1e-12, "g1={g1}");
    }

    #[test]
    fn search_delays_finds_alignment_in_toy_problem() {
        let h = vec![vec![vec![cx(1.0, 0.0), cx(0.0, 1.0)]]];
        let freqs = [12000.0f64];
        let cfg = DelayConfig {
            enabled: true,
            max_delay_ms: 1.0,
            coarse_step_ms: 0.5,
            fine_step_ms: 0.25,
            micro_radius_samples: 2,
            rounds: 1,
        };
        let res = search_delays(&h, &freqs, 48000.0, &cfg).expect("search");
        assert_eq!(res.delays_samples.len(), 2);
        assert_eq!(res.delays_samples[0], 0);
        assert_eq!(res.delays_samples[1], 1, "应找到 1 样本（90°）对齐");
        assert!((res.coherence_after - 1.0).abs() < 1e-12);
        assert!(res.candidates_evaluated > 0);
    }

    #[test]
    fn h_with_delays_rotates_only_selected_source() {
        let h = vec![vec![vec![cx(1.0, 0.0), cx(1.0, 0.0)]]];
        let freqs = [12000.0f64];
        let out = h_with_delays(&h, &freqs, 48000.0, &[0, 1]).expect("rot");
        assert!((out[0][0][0].re - 1.0).abs() < 1e-12);
        // 1 样本 @ π/2 → e^{-jπ/2} = -j
        assert!(out[0][0][1].re.abs() < 1e-12);
        assert!((out[0][0][1].im + 1.0).abs() < 1e-12);
        assert!(h_with_delays(&h, &freqs, 48000.0, &[0]).is_err());
    }

    /// **关键回归**：逐频点复最小二乘对每源整体相位旋转是规范不变的。
    /// 把 H 的列乘 e^{-jωd_i}，解出的 F 乘 e^{+jωd_i}，压力 ΣH·F 逐位不变。
    #[test]
    fn weighted_ridge_ls_is_gauge_invariant_under_source_phase_rotation() {
        use crate::solve::weighted_ridge_ls_complex;
        let h = vec![
            vec![cx(1.0, 0.2), cx(0.3, -0.1)],
            vec![cx(0.5, 0.0), cx(1.2, 0.4)],
            vec![cx(0.1, -0.9), cx(0.7, 0.3)],
        ];
        let target = cx(1.0, 0.0);
        let weights = [1.0, 0.7, 1.3];
        let lambda = 1e-3;
        let f = weighted_ridge_ls_complex(&h, target, &weights, lambda).expect("f");
        // 每源单位相位旋转（|p|=1）：gauge 不变性要求列只乘 e^{jθ}
        let phases = [Cx::exp_pos_j(0.7), Cx::exp_pos_j(-2.1)];
        let h_rot: Vec<Vec<Cx>> = h
            .iter()
            .map(|row| {
                row.iter()
                    .zip(phases.iter())
                    .map(|(v, p)| v.mul(*p))
                    .collect()
            })
            .collect();
        let f_rot = weighted_ridge_ls_complex(&h_rot, target, &weights, lambda).expect("f_rot");
        let pressure = |hh: &[Vec<Cx>], ff: &[Cx]| {
            let mut s = Cx::zero();
            for row in hh {
                for (a, b) in row.iter().zip(ff.iter()) {
                    s = s.add(a.mul(*b));
                }
            }
            s
        };
        let p0 = pressure(&h, &f);
        let p1 = pressure(&h_rot, &f_rot);
        assert!(
            (p0.re - p1.re).abs() < 1e-12 && (p0.im - p1.im).abs() < 1e-12,
            "p0={p0:?} p1={p1:?}"
        );
        for (a, b) in f.iter().zip(f_rot.iter()) {
            assert!((a.abs() - b.abs()).abs() < 1e-12, "|F| 应不变");
        }
    }
}
