//! 把实测得到的扬声器冲激响应整理为双采样率优化器使用的频域 plant。
//!
//! 这一层只做形状、采样率、有限值校验与实数 FFT：不去卷积、不加窗、不截取直达声、
//! 不修正录音增益或时间零点。调用方必须先把测量整理为与系统配置一致的 48 kHz（`cfg.fs`）
//! 时域冲激响应，并确认各扬声器响应的时基与物理单位一致；这里不会凭空补偿这些差异。
//!
//! `speaker_ir[s]` 是第 s 只扬声器单独激励时在同一测点录到的冲激响应（电压/数字口径由调用方统一）。
//! 长度可小于 `cfg.nfft`（补零到设计网格），但不得大于它：超长会被拒绝，避免静默丢掉尾部。

use anyhow::{bail, Result};

use crate::linalg::{Cx, Fft};
use crate::model::{DualRateConfig, PlantSet, PositionPlant};

/// 单个测点的实测时域冲激响应集。
#[derive(Clone, Debug)]
pub struct MeasuredPositionIrs {
    /// 测点名称，写入优化诊断，必须非空白且在同一批中唯一。
    pub name: String,
    /// 测点在 fit/优化中的非负有限权重；0 表示只保留作评估/留出，不赋予拟合权重。
    pub weight: f64,
    /// 该批冲激响应的采样率；必须与 `DualRateConfig::fs` 一致。
    pub sample_rate_hz: f64,
    /// 逐扬声器时域响应：`speaker_ir[s][n]`；行数必须等于配置的扬声器/输入数。
    pub speaker_ir: Vec<Vec<f64>>,
}

/// 将实测时域冲激响应转换为 `PlantSet` 的频域响应（半谱 `0..=nfft/2`）。
///
/// * `n_hf_speakers`：具有 HF 支路的扬声器数（通常为前若干只卫星；超低音仅 LF）。
/// * 本函数不修改传入的样本，也不估计测量延迟；plant 的相位就是给定样本（补零后）的 FFT 相位。
///   因而调用方负责时域对齐；若不同测点/扬声器用了不同时间基准，优化结果会带着该差异。
/// * 任何非有限数、采样率不一致、空白/重复名称、负权重或超长 IR 都会失败，不静默截断/置零。
pub fn plant_from_measured_irs(
    cfg: &DualRateConfig,
    positions: &[MeasuredPositionIrs],
    n_hf_speakers: usize,
) -> Result<PlantSet> {
    cfg.validate()?;
    if positions.is_empty() {
        bail!("至少需要一个实测位置");
    }
    let n_speakers = positions[0].speaker_ir.len();
    if n_speakers == 0 {
        bail!("{} 没有任何扬声器冲激响应", positions[0].name);
    }
    if n_hf_speakers > n_speakers {
        bail!("n_hf_speakers={n_hf_speakers} 不能超过扬声器数 {n_speakers}");
    }
    let bins = cfg.bins();
    let fft = Fft::new(cfg.nfft);
    let mut seen_names = std::collections::BTreeSet::new();
    let mut out_positions = Vec::with_capacity(positions.len());
    for position in positions {
        let trimmed_name = position.name.trim();
        if trimmed_name.is_empty() {
            bail!("测点名称不能为空或全空白");
        }
        if !seen_names.insert(trimmed_name.to_string()) {
            bail!("测点名称重复：{}", trimmed_name);
        }
        if !position.weight.is_finite() || position.weight < 0.0 {
            bail!(
                "测点 {} 的权重必须是有限非负数，得到 {}",
                trimmed_name,
                position.weight
            );
        }
        if !position.sample_rate_hz.is_finite() || (position.sample_rate_hz - cfg.fs).abs() > 1e-9 {
            bail!(
                "测点 {} 的采样率 {} Hz 与系统配置 {} Hz 不一致",
                trimmed_name,
                position.sample_rate_hz,
                cfg.fs
            );
        }
        if position.speaker_ir.len() != n_speakers {
            bail!(
                "测点 {} 有 {} 路扬声器响应，其他测点为 {n_speakers} 路",
                trimmed_name,
                position.speaker_ir.len()
            );
        }
        let mut h = Vec::with_capacity(n_speakers);
        for (speaker, samples) in position.speaker_ir.iter().enumerate() {
            if samples.is_empty() || samples.len() > cfg.nfft {
                bail!(
                    "测点 {} 扬声器 {speaker} 的 IR 长度 {} 不在 1..={} 内（请先对齐并截到设计窗口，不静默截断）",
                    trimmed_name, samples.len(), cfg.nfft
                );
            }
            for (n, &v) in samples.iter().enumerate() {
                if !v.is_finite() {
                    bail!("测点 {} 扬声器 {speaker} 的样本 {n} 非有限值", trimmed_name);
                }
            }
            let spectrum: Vec<Cx> = fft.rfft(samples);
            if spectrum.len() != bins
                || spectrum
                    .iter()
                    .any(|z| !z.re.is_finite() || !z.im.is_finite())
            {
                bail!(
                    "测点 {} 扬声器 {speaker} 的 FFT 长度或数值异常",
                    trimmed_name
                );
            }
            h.push(spectrum);
        }
        out_positions.push(PositionPlant {
            name: trimmed_name.to_string(),
            weight: position.weight,
            h,
        });
    }
    let plant = PlantSet {
        positions: out_positions,
        n_speakers,
        n_inputs: n_speakers,
        n_hf_speakers,
        freqs: cfg.freqs(),
        fs: cfg.fs,
    };
    plant.validate(cfg)?;
    Ok(plant)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    fn small_config() -> DualRateConfig {
        DualRateConfig {
            fs: 48_000.0,
            lf_factor: 16,
            fc_hz: 200.0,
            nfft: 256,
            lf_taps: 16,
            hf_taps: 64,
            target_delay: 32,
            resampler_taps_per_phase: 8,
            resampler_cutoff_norm: 0.9,
        }
    }

    fn impulse(len: usize, delay: usize, gain: f64) -> Vec<f64> {
        let mut v = vec![0.0; len];
        v[delay] = gain;
        v
    }

    fn sample_positions(cfg: &DualRateConfig) -> Vec<MeasuredPositionIrs> {
        vec![
            MeasuredPositionIrs {
                name: "front".into(),
                weight: 1.0,
                sample_rate_hz: cfg.fs,
                speaker_ir: (0..3)
                    .map(|s| impulse(64, 5 + 3 * s, 1.25 - 0.1 * s as f64))
                    .collect(),
            },
            MeasuredPositionIrs {
                name: "holdout".into(),
                weight: 0.0,
                sample_rate_hz: cfg.fs,
                speaker_ir: (0..3)
                    .map(|s| impulse(cfg.nfft, 20 + 7 * s, -0.75 + 0.5 * s as f64))
                    .collect(),
            },
        ]
    }

    #[test]
    fn impulses_keep_exact_grid_phase_and_pad_short_irs() {
        let cfg = small_config();
        let inputs = sample_positions(&cfg);
        let plant = plant_from_measured_irs(&cfg, &inputs, 2).expect("valid measured plant");
        assert_eq!(plant.n_speakers, 3);
        assert_eq!(plant.n_inputs, 3);
        assert_eq!(plant.n_hf_speakers, 2);
        assert_eq!(plant.freqs, cfg.freqs());
        assert_eq!(plant.positions.len(), 2);
        assert_eq!(plant.positions[0].name, "front");
        assert_eq!(plant.positions[1].weight, 0.0);
        for (p, expected) in inputs.iter().enumerate() {
            assert_eq!(plant.positions[p].h.len(), 3);
            for (s, samples) in expected.speaker_ir.iter().enumerate() {
                let delay = samples.iter().position(|v| *v != 0.0).unwrap();
                let gain = samples[delay];
                let row = &plant.positions[p].h[s];
                assert_eq!(row.len(), cfg.bins());
                for (k, z) in row.iter().enumerate() {
                    let phase = -TAU * k as f64 * delay as f64 / cfg.nfft as f64;
                    assert!(
                        (z.re - gain * phase.cos()).abs() < 1e-9,
                        "p={p} s={s} k={k}"
                    );
                    assert!(
                        (z.im - gain * phase.sin()).abs() < 1e-9,
                        "p={p} s={s} k={k}"
                    );
                }
            }
        }
    }

    #[test]
    fn rejects_ambiguous_or_out_of_window_inputs() {
        let cfg = small_config();
        let base = sample_positions(&cfg);
        let cases = [
            (
                "sample_rate",
                {
                    let mut v = base.clone();
                    v[0].sample_rate_hz = 44_100.0;
                    v
                },
                2,
            ),
            (
                "empty name",
                {
                    let mut v = base.clone();
                    v[0].name = "  ".into();
                    v
                },
                2,
            ),
            (
                "duplicate name",
                {
                    let mut v = base.clone();
                    v[1].name = " front ".into();
                    v
                },
                2,
            ),
            (
                "negative weight",
                {
                    let mut v = base.clone();
                    v[0].weight = -0.1;
                    v
                },
                2,
            ),
            (
                "nan weight",
                {
                    let mut v = base.clone();
                    v[0].weight = f64::NAN;
                    v
                },
                2,
            ),
            (
                "nan sample",
                {
                    let mut v = base.clone();
                    v[0].speaker_ir[1][3] = f64::NAN;
                    v
                },
                2,
            ),
            (
                "infinite sample",
                {
                    let mut v = base.clone();
                    v[0].speaker_ir[2][3] = f64::INFINITY;
                    v
                },
                2,
            ),
            (
                "empty ir",
                {
                    let mut v = base.clone();
                    v[0].speaker_ir[0].clear();
                    v
                },
                2,
            ),
            (
                "too long ir",
                {
                    let mut v = base.clone();
                    v[0].speaker_ir[0] = vec![0.0; cfg.nfft + 1];
                    v
                },
                2,
            ),
            (
                "row count mismatch",
                {
                    let mut v = base.clone();
                    v[1].speaker_ir.pop();
                    v
                },
                2,
            ),
            ("hf count", base.clone(), 4),
            ("no positions", Vec::new(), 2),
        ];
        for (label, inputs, n_hf) in cases {
            assert!(
                plant_from_measured_irs(&cfg, &inputs, n_hf).is_err(),
                "{label} 应被拒绝"
            );
        }
    }

    #[test]
    fn zero_response_and_full_window_ir_are_accepted() {
        let cfg = small_config();
        let inputs = vec![MeasuredPositionIrs {
            name: " silent ".into(),
            weight: 3.0,
            sample_rate_hz: cfg.fs,
            speaker_ir: vec![vec![0.0]; cfg.nfft],
        }];
        let plant =
            plant_from_measured_irs(&cfg, &inputs, 0).expect("zero plant still has valid shape");
        assert_eq!(plant.positions[0].name, "silent");
        for row in &plant.positions[0].h {
            assert_eq!(row.len(), cfg.bins());
            assert!(row.iter().all(|z| z.re == 0.0 && z.im == 0.0));
        }
    }
}
