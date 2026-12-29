//! 研究诊断：从已有自适应搜索 JSON 的 trial artifacts 重新做参考位时域核对，
//! 输出逐座峰前能量比、绝对峰前能量与总能量，用于判断“峰前比回退”来自分子还是分母。
//! 只读诊断，不修改 FIR、不改变守卫/优化目标，也不代表实测或 Dirac 认证。
use anyhow::{bail, Context, Result};
use khaen_dualrate_cal::crossover::Crossover;
use khaen_dualrate_cal::linalg::Fft;
use khaen_dualrate_cal::model::{
    total_response, DualRateConfig, HfMode, HfSolution, LfSolution, PhaseMode,
};
use khaen_dualrate_cal::selected_plan_time_domain::{
    verify_selected_plan_acoustic_positions, AcousticReferenceCheckOptions,
};
use khaen_dualrate_cal::sim::{synthetic_plants, SimSpec};
use serde_json::Value;
use std::fs;

fn number_array2(value: &Value, what: &str) -> Result<Vec<Vec<f64>>> {
    value
        .as_array()
        .with_context(|| format!("{what} 必须是二维数组"))?
        .iter()
        .map(|row| {
            row.as_array()
                .with_context(|| format!("{what} 行必须是数组"))?
                .iter()
                .map(|item| {
                    item.as_f64()
                        .with_context(|| format!("{what} 元素必须为数字"))
                })
                .collect()
        })
        .collect()
}

fn number_array3(value: &Value, what: &str) -> Result<Vec<Vec<Vec<f64>>>> {
    value
        .as_array()
        .with_context(|| format!("{what} 必须是三维数组"))?
        .iter()
        .map(|layer| number_array2(layer, what))
        .collect()
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let Some(path) = args.get(1) else {
        bail!(
            "用法: pre_response_ratio_diagnostic <adaptive-json> [profile_index] [strength_index]"
        );
    };
    let profile_filter = args
        .get(2)
        .map(|raw| raw.trim().parse::<usize>())
        .transpose()
        .context("profile_index 必须是整数")?;
    let strength_filter = args
        .get(3)
        .map(|raw| raw.trim().parse::<usize>())
        .transpose()
        .context("strength_index 必须是整数")?;
    let raw = fs::read_to_string(path).with_context(|| format!("读取 {path} 失败"))?;
    let root: Value = serde_json::from_str(&raw).context("解析搜索 JSON 失败")?;
    let sim_seed = std::env::var("SIM_SEED")
        .ok()
        .map(|raw| raw.trim().parse::<u64>())
        .transpose()
        .context("SIM_SEED 必须是整数")?
        .unwrap_or(20261221);
    let base_cfg = DualRateConfig::default();
    let xover = Crossover::lr4(base_cfg.fc_hz, base_cfg.fs);
    let sim = SimSpec {
        n_positions: 5,
        seed: sim_seed,
        ..SimSpec::default()
    };
    let (plants, _) = synthetic_plants(&base_cfg, &sim)?;
    let mut acoustic_options = AcousticReferenceCheckOptions::for_config(&base_cfg);
    // 诊断要保留越线/未合格的中间候选，关闭早停阈值；输出仍标明这些仅内部参考线。
    acoustic_options.max_pre_peak_db = f64::MAX;
    acoustic_options.max_pre_energy_db = f64::MAX;
    let profiles = root["result"]["profiles"]
        .as_array()
        .context("JSON 缺少 result.profiles")?;
    println!("profile,stage,strength_index,target_index,position,max_pre_energy_db,max_pre_peak_db,pre_energy_abs_db,total_energy_abs_db,delta_ratio_vs_p0_baseline_db,delta_pre_abs_db,delta_total_abs_db");
    let mut baseline: Option<Vec<(f64, f64, f64)>> = None;
    let mut rows = Vec::new();
    for (profile_index, profile) in profiles.iter().enumerate() {
        let Some(artifacts) = profile["search"]["trial_artifacts"].as_array() else {
            continue;
        };
        for artifact_entry in artifacts {
            let stage = artifact_entry["stage"].as_str().unwrap_or("?").to_string();
            let strength = artifact_entry["strength_index"].as_u64();
            let target = artifact_entry["target_index"].as_u64();
            let keep_baseline = profile_index == 0 && stage == "Baseline";
            let keep_report = profile_filter.is_none_or(|filter| filter == profile_index)
                && strength_filter.is_none_or(|filter| strength == Some(filter as u64));
            if !keep_baseline && !keep_report {
                continue;
            }
            let artifact = &artifact_entry["artifact"];
            let mut cfg = base_cfg.clone();
            cfg.target_delay = artifact["system_delay_samples"]
                .as_u64()
                .context("artifact 缺少 system_delay_samples")?
                as usize;
            cfg.hf_taps = artifact["hf_taps"]
                .as_u64()
                .context("artifact 缺少 hf_taps")? as usize;
            let lf = LfSolution {
                taps: artifact["lf_taps"]
                    .as_u64()
                    .context("artifact 缺少 lf_taps")? as usize,
                filters: number_array3(&artifact["lf_filters"], "lf_filters")?,
            };
            let hf = HfSolution {
                mode: HfMode::Fir,
                phase: PhaseMode::Mixed,
                fir: number_array2(&artifact["hf_fir"], "hf_fir")?,
                peq: Vec::new(),
            };
            if std::env::var("DIAG_LANE_RATIOS").is_ok() {
                let total = total_response(&plants, &lf, &hf, &xover, &cfg)?;
                let fft = Fft::new(cfg.nfft);
                let cut = cfg
                    .target_delay
                    .saturating_sub(acoustic_options.pre_window_samples)
                    .min(cfg.nfft);
                for (position, inputs) in total.total.iter().enumerate() {
                    for (input, spectrum) in inputs.iter().enumerate() {
                        let y_time = fft.irfft(spectrum);
                        let pre = y_time[..cut].iter().map(|v| v * v).sum::<f64>();
                        let all = y_time.iter().map(|v| v * v).sum::<f64>();
                        let ratio_db = 10.0 * (pre.max(1e-300) / all.max(1e-300)).log10();
                        println!(
                            "LANERATIO {profile_index} {stage} {} {} {position} {input} {ratio_db:.6}",
                            strength.map_or("-".to_string(), |v| v.to_string()),
                            target.map_or("-".to_string(), |v| v.to_string()),
                        );
                    }
                }
            }
            let reports = verify_selected_plan_acoustic_positions(
                &plants,
                &cfg,
                &xover,
                &lf,
                &hf,
                &acoustic_options,
            )
            .with_context(|| {
                format!(
                    "profile {profile_index} {stage} si={strength:?} ti={target:?} 重建审计失败"
                )
            })?;
            let mut per_position = Vec::new();
            for position in &reports {
                let worst = position
                    .channels
                    .iter()
                    .max_by(|a, b| {
                        a.pre_energy_db
                            .partial_cmp(&b.pre_energy_db)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .context("参考位审计缺少声道")?;
                per_position.push((
                    position.max_pre_energy_db,
                    position.max_pre_peak_db,
                    worst.pre_energy_abs_db,
                    worst.total_energy_abs_db,
                ));
            }
            if profile_index == 0 && stage == "Baseline" && baseline.is_none() {
                baseline = Some(
                    per_position
                        .iter()
                        .map(|entry| (entry.0, entry.2, entry.3))
                        .collect(),
                );
            }
            rows.push((profile_index, stage, strength, target, per_position));
        }
    }
    let baseline = baseline.context("找不到 profile 0 Baseline 参考审计")?;
    for (profile_index, stage, strength, target, per_position) in rows {
        if let Some(filter) = profile_filter {
            if profile_index != filter {
                continue;
            }
        }
        for (position_index, (ratio, peak, pre_abs, total_abs)) in per_position.iter().enumerate() {
            let base = &baseline[position_index];
            println!(
                "{profile_index},{stage},{},{},{position_index},{ratio:.6},{peak:.6},{pre_abs:.6},{total_abs:.6},{:.6},{:.6},{:.6}",
                strength.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
                target.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
                ratio - base.0,
                pre_abs - base.1,
                total_abs - base.2
            );
        }
    }
    Ok(())
}
