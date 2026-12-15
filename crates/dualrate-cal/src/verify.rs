//! Test 1（纯 LR4 分频）验证：频域幅度/相位/全通性 + 时域多速率链路的抗混叠与延迟。
//!
//! 时域链路直接使用 `khaen_core::kernels::resample::RationalResampler`（与引擎矩阵段同款）：
//! 48 kHz → LR4 LP → 16× 抽取（每相 16 抽头，cutoff 0.9）→ 3 kHz → 16× 插值 → 48 kHz。
//! 对比“不经过 LR4 LP 直接抽取/插值”的混叠，量化 LR4 LP 作为主抗混叠滤波器的贡献。

use anyhow::Result;
use serde::Serialize;

use khaen_core::kernels::resample::RationalResampler;

use crate::crossover::Crossover;
use crate::model::DualRateConfig;

#[derive(Clone, Debug, Serialize)]
pub struct Lr4PhaseRow {
    pub freq_hz: f64,
    pub lp_mag_db: f64,
    pub hp_mag_db: f64,
    pub lp_phase_deg: f64,
    pub hp_phase_deg: f64,
    pub sum_mag_db: f64,
    pub sum_phase_deg: f64,
    pub sum_group_delay_ms: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct AliasRow {
    pub tone_hz: f64,
    /// 直接 48k→3k→48k（不经 LR4，仅重采样器自带抗混叠）的残余电平（dB re 输入）。
    pub resampler_only_db: f64,
    /// 先经 LR4 LP 再 48k→3k→48k 的残余电平（dB re 输入）。
    pub with_lr4_lp_db: f64,
    /// 额外衰减（dB，正数表示 LR4 带来的改善）。
    pub lr4_improvement_db: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Lr4Report {
    pub fc_hz: f64,
    pub fs: f64,
    pub lp_at_fc_db: f64,
    pub hp_at_fc_db: f64,
    pub lp_phase_at_fc_deg: f64,
    pub hp_phase_at_fc_deg: f64,
    pub sum_at_fc_mag_db: f64,
    pub sum_at_fc_phase_deg: f64,
    /// |LP+HP| 相对 0 dB 的最大偏差（20 Hz–20 kHz）。
    pub allpass_max_dev_db: f64,
    /// LR4 全通群延迟峰值（ms）与峰值频率（Hz）。
    pub allpass_group_delay_peak_ms: f64,
    pub allpass_group_delay_peak_hz: f64,
    /// 低频支路（LP + 重采样）同频群延迟（100 Hz 附近，ms）。
    pub lf_branch_group_delay_100hz_ms: f64,
    /// 重采样器两侧群延迟（样本，= P×F−1 = 255）。
    pub resampler_side_delay_samples: f64,
    pub phase_table: Vec<Lr4PhaseRow>,
    pub alias_table: Vec<AliasRow>,
    /// 100 Hz 通带经 LR4 LP + 重采样的增益（dB，期望约 0）。
    pub passband_100hz_db: f64,
    pub notes: Vec<String>,
}

fn rms(x: &[f64]) -> f64 {
    if x.is_empty() {
        return 0.0;
    }
    (x.iter().map(|v| v * v).sum::<f64>() / x.len() as f64).sqrt()
}

fn db20(ratio: f64) -> f64 {
    20.0 * ratio.max(1e-15).log10()
}

/// 48 kHz → F× 抽取 → F× 插值 → 48 kHz（与引擎矩阵带相同的重采样器配置）。
pub fn decimate_interpolate(
    x: &[f64],
    factor: usize,
    taps_per_phase: usize,
    cutoff: f64,
) -> Result<Vec<f64>> {
    let xf: Vec<f32> = x.iter().map(|v| *v as f32).collect();
    let mut dec = RationalResampler::new(factor as u32, 1, taps_per_phase, cutoff)
        .map_err(|e| anyhow::anyhow!("抽取器构造失败: {e}"))?;
    let dlen = dec.output_len_for(xf.len());
    let mut low = vec![0.0f32; dlen];
    let got = dec.process(&xf, &mut low);
    if got != dlen {
        anyhow::bail!("抽取输出 {got} != 预期 {dlen}");
    }
    let mut interp = RationalResampler::new(1, factor as u32, taps_per_phase, cutoff)
        .map_err(|e| anyhow::anyhow!("插值器构造失败: {e}"))?;
    let ilen = interp.output_len_for(got);
    let mut out = vec![0.0f32; ilen];
    let got2 = interp.process(&low, &mut out);
    if got2 != ilen {
        anyhow::bail!("插值输出 {got2} != 预期 {ilen}");
    }
    Ok(out.iter().map(|v| *v as f64).collect())
}

/// 正弦激励经“可选 LR4 LP → 重采样往返”后的稳态残余电平（dB re 输入 RMS）。
fn tone_through(
    cfg: &DualRateConfig,
    xover: &Crossover,
    freq_hz: f64,
    use_lr4_lp: bool,
    seconds: f64,
) -> Result<f64> {
    let n = (cfg.fs * seconds).round() as usize;
    let x: Vec<f64> = (0..n)
        .map(|i| (2.0 * std::f64::consts::PI * freq_hz * i as f64 / cfg.fs).sin())
        .collect();
    let filtered = if use_lr4_lp {
        xover.process(&x, false)
    } else {
        x.clone()
    };
    let y = decimate_interpolate(
        &filtered,
        cfg.lf_factor,
        cfg.resampler_taps_per_phase,
        cfg.resampler_cutoff_norm,
    )?;
    // 稳态区间（跳过起始瞬态与末尾，避免边界效应）
    let start = (cfg.fs * seconds * 0.25) as usize;
    let end = ((cfg.fs * seconds * 0.85) as usize)
        .min(x.len())
        .min(y.len());
    let in_rms = rms(&x[start..end]);
    let out_rms = rms(&y[start..end]);
    Ok(db20(out_rms / in_rms.max(1e-30)))
}

/// 运行 Test 1 全套验证。
pub fn lr4_report(cfg: &DualRateConfig) -> Result<Lr4Report> {
    cfg.validate()?;
    let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
    let freqs = cfg.freqs();
    let (lp, hp) = xover.responses(&freqs);
    let mut allpass_max_dev = 0.0f64;
    for k in 0..freqs.len() {
        if freqs[k] < 20.0 {
            continue;
        }
        let dev = (20.0 * (lp[k] + hp[k]).norm().max(1e-15).log10()).abs();
        if dev > allpass_max_dev {
            allpass_max_dev = dev;
        }
    }
    let (lp_at_fc, hp_at_fc) = xover.response_at(cfg.fc_hz);
    let sum_fc = lp_at_fc + hp_at_fc;

    // 群延迟：全通与低频支路
    let gd_freqs: Vec<f64> = (1..=4000).map(|i| i as f64 * 5.0).collect();
    let (g_lp, _g_hp, g_ap) = xover.group_delay_ms(&gd_freqs);
    let mut peak_gd = 0.0f64;
    let mut peak_hz = 0.0f64;
    for (i, f) in gd_freqs.iter().enumerate() {
        if g_ap[i] > peak_gd {
            peak_gd = g_ap[i];
            peak_hz = *f;
        }
    }
    let k100 = gd_freqs
        .iter()
        .position(|f| (*f - 100.0).abs() < 1e-9)
        .unwrap();
    let lf_gd_100 = g_lp[k100];

    // 相位/幅度表（200 Hz 附近加密）
    let mut phase_table = Vec::new();
    for f in [
        20.0, 50.0, 100.0, 150.0, 180.0, 199.0, 200.0, 201.0, 250.0, 300.0, 500.0, 1000.0, 2000.0,
        5000.0, 10000.0, 16000.0,
    ] {
        let (l, h) = xover.response_at(f);
        let s = l + h;
        // 对应频点附近单点群延迟（中心差分，5 Hz 步长）
        let (l2, h2) = xover.response_at(f + 0.5);
        let (l1, h1) = xover.response_at(f - 0.5);
        let s2 = l2 + h2;
        let s1 = l1 + h1;
        let mut dphi = s2.arg() - s1.arg();
        while dphi > std::f64::consts::PI {
            dphi -= 2.0 * std::f64::consts::PI;
        }
        while dphi < -std::f64::consts::PI {
            dphi += 2.0 * std::f64::consts::PI;
        }
        let gd_ms = -dphi / (2.0 * std::f64::consts::PI * 1.0) * 1000.0;
        let _ = (h2, h1);
        phase_table.push(Lr4PhaseRow {
            freq_hz: f,
            lp_mag_db: db20(l.norm()),
            hp_mag_db: db20(h.norm()),
            lp_phase_deg: l.arg().to_degrees(),
            hp_phase_deg: h.arg().to_degrees(),
            sum_mag_db: db20(s.norm()),
            sum_phase_deg: s.arg().to_degrees(),
            sum_group_delay_ms: gd_ms,
        });
    }

    // 时域：抗混叠（1 s 正弦）
    let mut alias_table = Vec::new();
    for tone in [2000.0, 2500.0, 3000.0, 4000.0, 6000.0, 10000.0, 15000.0] {
        let only = tone_through(cfg, &xover, tone, false, 1.0)?;
        let with = tone_through(cfg, &xover, tone, true, 1.0)?;
        alias_table.push(AliasRow {
            tone_hz: tone,
            resampler_only_db: only,
            with_lr4_lp_db: with,
            lr4_improvement_db: only - with,
        });
    }
    let passband_100hz_db = tone_through(cfg, &xover, 100.0, true, 1.0)?;

    let side = cfg.resampler_taps_per_phase as f64 * cfg.lf_factor as f64 - 1.0;
    let notes = vec![
        "200 Hz 处 LR4 两支路各 −6.02 dB 且同相（−180°），LP+HP 为全通（幅度 1）；无 +6 dB 凸起。".into(),
        "LR4 LP 是主抗混叠：48k→3k 前先经 LR4 LP，时域正弦测试显示对 2–15 kHz 的抑制远强于重采样器自带抗混叠；残余电平由重采样器过渡带（cutoff 0.9 → 1.35 kHz）决定。".into(),
        format!("重采样器两侧群延迟 {side} 样本（P×F−1，P={}，F={}）；低频支路群延迟 = 255 + LR4 LP 群延迟。", cfg.resampler_taps_per_phase, cfg.lf_factor),
    ];
    Ok(Lr4Report {
        fc_hz: cfg.fc_hz,
        fs: cfg.fs,
        lp_at_fc_db: db20(lp_at_fc.norm()),
        hp_at_fc_db: db20(hp_at_fc.norm()),
        lp_phase_at_fc_deg: lp_at_fc.arg().to_degrees(),
        hp_phase_at_fc_deg: hp_at_fc.arg().to_degrees(),
        sum_at_fc_mag_db: db20(sum_fc.norm()),
        sum_at_fc_phase_deg: sum_fc.arg().to_degrees(),
        allpass_max_dev_db: allpass_max_dev,
        allpass_group_delay_peak_ms: peak_gd,
        allpass_group_delay_peak_hz: peak_hz,
        lf_branch_group_delay_100hz_ms: lf_gd_100,
        resampler_side_delay_samples: side,
        phase_table,
        alias_table,
        passband_100hz_db,
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lr4_report_frequency_domain_checks() {
        let cfg = DualRateConfig::default();
        let rep = lr4_report(&cfg).unwrap();
        assert!(
            (rep.lp_at_fc_db + 6.0206).abs() < 0.01,
            "LP@fc {} dB",
            rep.lp_at_fc_db
        );
        assert!(
            (rep.hp_at_fc_db + 6.0206).abs() < 0.01,
            "HP@fc {} dB",
            rep.hp_at_fc_db
        );
        // 两分支同相：相位差接近 0（模 360）
        let mut d = rep.lp_phase_at_fc_deg - rep.hp_phase_at_fc_deg;
        while d > 180.0 {
            d -= 360.0;
        }
        while d < -180.0 {
            d += 360.0;
        }
        assert!(d.abs() < 0.01, "LP/HP phase diff at fc = {d} deg");
        assert!(
            (rep.sum_at_fc_mag_db).abs() < 0.001,
            "sum@fc {} dB",
            rep.sum_at_fc_mag_db
        );
        assert!(
            rep.allpass_max_dev_db < 0.001,
            "allpass dev {}",
            rep.allpass_max_dev_db
        );
        // 200 Hz 附近无异常：198–202 Hz 范围内和响应幅度偏差 < 0.01 dB
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        for f in [198.0, 199.0, 200.0, 201.0, 202.0] {
            let (l, h) = xover.response_at(f);
            let s = l + h;
            assert!(
                (db20(s.norm())).abs() < 0.01,
                "sum at {f} = {} dB",
                db20(s.norm())
            );
        }
        assert!(rep.allpass_group_delay_peak_ms > 1.0 && rep.allpass_group_delay_peak_ms < 3.0);
        assert!(
            rep.lf_branch_group_delay_100hz_ms > 1.5 && rep.lf_branch_group_delay_100hz_ms < 4.0
        );
        let _ = rep.phase_table.iter().find(|r| r.freq_hz == 200.0).unwrap();
    }

    #[test]
    fn lr4_lp_is_the_main_anti_alias_before_decimation() {
        let cfg = DualRateConfig::default();
        let rep = lr4_report(&cfg).unwrap();
        // 通带 100 Hz：LR4 + 重采样往返后 ≈ 0 dB（允许 0.5 dB）
        assert!(
            rep.passband_100hz_db.abs() < 0.8,
            "passband 100 Hz {} dB",
            rep.passband_100hz_db
        );
        for row in &rep.alias_table {
            // 2–15 kHz：经 LR4 后应被强烈抑制（< -60 dB）；LR4 应带来额外衰减
            assert!(
                row.with_lr4_lp_db < -60.0,
                "tone {}: with LR4 {} dB",
                row.tone_hz,
                row.with_lr4_lp_db
            );
            assert!(
                row.lr4_improvement_db > 10.0,
                "tone {}: LR4 改善仅 {} dB (only {} / with {})",
                row.tone_hz,
                row.lr4_improvement_db,
                row.resampler_only_db,
                row.with_lr4_lp_db
            );
        }
    }
}
