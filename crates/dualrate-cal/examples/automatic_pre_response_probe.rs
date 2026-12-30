//! 五座合成研究：基线→全局四次峰敏感→仅对实测能量回退座位定向二次，再联合非回归选择（非生产/非实测）。
use anyhow::{ensure, Result};
use khaen_dualrate_cal::crossover::Crossover;
use khaen_dualrate_cal::joint::JointOptions;
use khaen_dualrate_cal::model::{DualRateConfig, PlantSet, Weights};
use khaen_dualrate_cal::multipoint_compromise::{
    adaptive_ratio_mask_shift_variant_profiles, audit_compromise_hf_fir_acoustically,
    augment_plants_with_training_perturbations_and_weight_scale, plants_with_position_weights,
    research_adaptive_pre_response_profiles, research_perturbed_plant_sets,
    seat_pre_response_risk_rows, select_robust_resolution_index,
    solve_adaptive_pre_response_common_reference_with_policy_hf_fir,
    solve_adaptive_pre_response_compromise_with_common_reference_refinement_hf_fir,
    solve_adaptive_pre_response_compromise_with_common_reference_residual_refinement_hf_fir,
    solve_adaptive_pre_response_compromise_with_perturbation_guided_refinement_hf_fir,
    solve_adaptive_pre_response_compromise_with_training_and_audit_plants_hf_fir,
    solve_automatic_pre_response_compromise_hf_fir, solve_automatic_pre_response_portfolio_hf_fir,
    worst_seat_pre_response_risk_row, AcousticCompromiseAudit,
    AdaptiveAllTrialsCommonReferenceSelection, AdaptivePreResponseResult,
    AdaptiveRatioMaskShiftVariant, CommonReferenceAdmissionPolicy, CommonReferenceGuardTolerance,
    CompromiseEmphasis, PerturbationGuidedMaskMode, PerturbedPlantAcousticSummary,
    PreResponseTrialStage, RobustFallbackPolicy, RobustReferenceChoice, RobustResolutionPolicy,
    BALANCED_PHASE_LOG_ABS_WEIGHT, COMPROMISE_FULL_BAND_HZ,
};
use khaen_dualrate_cal::selected_plan_time_domain::AcousticReferenceCheckOptions;
use khaen_dualrate_cal::sim::{synthetic_plants, synthetic_target, SimSpec};
use khaen_dualrate_cal::system_budget::SystemHfOptions;
use khaen_dualrate_cal::system_budget_search::SystemBudgetSearchOptions;
use serde_json::{json, Value};
use std::fs;

fn main() -> Result<()> {
    let cfg = DualRateConfig::default();
    let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
    let mut sim = SimSpec {
        n_positions: 5,
        ..SimSpec::default()
    };
    if let Ok(raw) = std::env::var("SIM_SEED") {
        sim.seed = raw.trim().parse()?;
    }
    let (plants, _) = synthetic_plants(&cfg, &sim)?;
    // 研究性座位权重：逗号分隔 f64，未设置/留空保持库默认；校验（含参考位索引0权重最大）
    // 由 plants_with_position_weights 完成。权重只改加权折中与守卫口径，不改 acoustic 审计窗。
    let position_weights: Option<Vec<f64>> = match std::env::var("ADAPTIVE_POSITION_WEIGHTS") {
        Ok(raw) if !raw.trim().is_empty() => Some(
            raw.split(',')
                .map(|part| {
                    let trimmed = part.trim();
                    Ok(trimmed.parse::<f64>()?)
                })
                .collect::<Result<Vec<f64>>>()?,
        ),
        _ => None,
    };
    let plants = plants_with_position_weights(&plants, position_weights.as_deref())?;
    let effective_position_weights = plants
        .positions
        .iter()
        .map(|position| position.weight)
        .collect::<Vec<_>>();
    let target = synthetic_target(&cfg);
    let weights = Weights::default_for(&cfg);
    let mut joint = JointOptions::from_config(&cfg);
    joint.joint_rounds = 2;
    let hf = SystemHfOptions {
        pre_window_samples: 96,
        max_iterations: 160,
        log_abs_weight: match std::env::var("HF_LOG_ABS_WEIGHT") {
            Ok(raw) => raw.trim().parse()?,
            Err(_) => BALANCED_PHASE_LOG_ABS_WEIGHT,
        },
        log_mag_weight: match std::env::var("HF_LOG_MAG_WEIGHT") {
            Ok(raw) => raw.trim().parse()?,
            Err(_) => 0.0,
        },
        mag_dispersion_weight: match std::env::var("HF_MAG_DISPERSION_WEIGHT") {
            Ok(raw) => raw.trim().parse()?,
            Err(_) => 0.0,
        },
        phase_rms_weight: match std::env::var("HF_PHASE_RMS_WEIGHT") {
            Ok(raw) => raw.trim().parse()?,
            Err(_) => 0.0,
        },
        pre_response_quartic_weight: std::env::var("PRE_RESPONSE_QUARTIC_WEIGHT")
            .unwrap_or_else(|_| "500000000".into())
            .parse()?,
        ..SystemHfOptions::default()
    };
    let target_weight: f64 = std::env::var("TARGET_QUADRATIC_WEIGHT")
        .unwrap_or_else(|_| "2000".into())
        .parse()?;
    let target_weights: Vec<f64> = match std::env::var("TARGET_QUADRATIC_WEIGHTS") {
        Ok(raw) => raw
            .split(",")
            .map(|part| part.trim().parse::<f64>())
            .collect::<std::result::Result<Vec<_>, _>>()?,
        Err(_) => vec![target_weight],
    };
    let mut budget = SystemBudgetSearchOptions::new(60.0, 20.0);
    budget.candidate_system_delays_samples = vec![960];
    budget.candidate_hf_taps = vec![1024];
    budget.pre_window_samples = 96;
    budget.max_outer_rounds = 3;
    let emphasis_weight = |name: &str| -> Result<f64> {
        Ok(match std::env::var(name) {
            Ok(raw) => raw.trim().parse()?,
            Err(_) => 1.0,
        })
    };
    let emphasis = CompromiseEmphasis {
        reference: emphasis_weight("COMPROMISE_REFERENCE_WEIGHT")?,
        other_weighted_average: emphasis_weight("COMPROMISE_OTHER_WEIGHT")?,
        worst_other: emphasis_weight("COMPROMISE_WORST_OTHER_WEIGHT")?,
    };
    let acoustic = AcousticReferenceCheckOptions::for_config(&cfg);
    let portfolio_strengths: Option<Vec<f64>> = std::env::var("PRE_RESPONSE_QUARTIC_WEIGHTS")
        .ok()
        .map(|raw| {
            raw.split(",")
                .map(|part| part.trim().parse::<f64>())
                .collect::<std::result::Result<Vec<_>, _>>()
        })
        .transpose()?;
    let started = std::time::Instant::now();
    let adaptive_requested = std::env::var("ADAPTIVE_PROFILES")
        .map(|raw| !raw.trim().is_empty() && raw.trim() != "0")
        .unwrap_or(false);
    if adaptive_requested {
        // 显式有限研究配置集：来自默认/异种子的真实合成实验，非普适最优/生产默认。
        // 每个配置都重新完整实算自己的基线/探索/定向；只从守卫合规改善中取真实加权 cost 最低者。
        let parse_weight_override = |name: &str, default: Vec<f64>| -> Result<(Vec<f64>, bool)> {
            match std::env::var(name) {
                Ok(raw) => {
                    let weights = raw
                        .split(',')
                        .filter(|part| !part.trim().is_empty())
                        .map(|part| part.trim().parse::<f64>().map_err(Into::into))
                        .collect::<Result<Vec<f64>>>()?;
                    Ok((weights, true))
                }
                Err(_) => Ok((default, false)),
            }
        };
        let default_profiles = research_adaptive_pre_response_profiles(&hf);
        let (original_quartic, original_quartic_overridden) = parse_weight_override(
            "ADAPTIVE_ORIGINAL_QUARTIC_WEIGHTS",
            default_profiles[0].exploration_quartic_weights.clone(),
        )?;
        let (original_targeted, original_targeted_overridden) = parse_weight_override(
            "ADAPTIVE_ORIGINAL_TARGETED_WEIGHTS",
            default_profiles[0].targeted_quadratic_weights.clone(),
        )?;
        let (balanced_quartic, balanced_quartic_overridden) = parse_weight_override(
            "ADAPTIVE_BALANCED_QUARTIC_WEIGHTS",
            default_profiles[1].exploration_quartic_weights.clone(),
        )?;
        let (balanced_targeted, balanced_targeted_overridden) = parse_weight_override(
            "ADAPTIVE_BALANCED_TARGETED_WEIGHTS",
            default_profiles[1].targeted_quadratic_weights.clone(),
        )?;
        let parse_scalar_override = |name: &str, default: f64| -> Result<(f64, bool)> {
            match std::env::var(name) {
                Ok(raw) => Ok((raw.trim().parse::<f64>()?, true)),
                Err(_) => Ok((default, false)),
            }
        };
        let (balanced_phase_rms_weight, balanced_phase_overridden) = parse_scalar_override(
            "ADAPTIVE_BALANCED_PHASE_RMS_WEIGHT",
            default_profiles[1].hf.phase_rms_weight,
        )?;
        let (balanced_log_mag_weight, balanced_logmag_overridden) = parse_scalar_override(
            "ADAPTIVE_BALANCED_LOG_MAG_WEIGHT",
            default_profiles[1].hf.log_mag_weight,
        )?;
        let (phase_light_quartic, phase_light_quartic_overridden) = parse_weight_override(
            "ADAPTIVE_PHASE_LIGHT_QUARTIC_WEIGHTS",
            default_profiles[2].exploration_quartic_weights.clone(),
        )?;
        let (phase_light_targeted, phase_light_targeted_overridden) = parse_weight_override(
            "ADAPTIVE_PHASE_LIGHT_TARGETED_WEIGHTS",
            default_profiles[2].targeted_quadratic_weights.clone(),
        )?;
        let (phase_light_phase_rms_weight, phase_light_phase_overridden) = parse_scalar_override(
            "ADAPTIVE_PHASE_LIGHT_PHASE_RMS_WEIGHT",
            default_profiles[2].hf.phase_rms_weight,
        )?;
        let (phase_light_log_mag_weight, phase_light_logmag_overridden) = parse_scalar_override(
            "ADAPTIVE_PHASE_LIGHT_LOG_MAG_WEIGHT",
            default_profiles[2].hf.log_mag_weight,
        )?;
        let (phase_light_pre_response_weight, phase_light_pre_response_overridden) =
            parse_scalar_override(
                "ADAPTIVE_PHASE_LIGHT_PRE_RESPONSE_WEIGHT",
                default_profiles[2].hf.pre_response_weight,
            )?;
        ensure!(
            phase_light_pre_response_weight.is_finite() && phase_light_pre_response_weight >= 0.0,
            "ADAPTIVE_PHASE_LIGHT_PRE_RESPONSE_WEIGHT 必须为有限非负数"
        );
        let (original_ratio_weight, original_ratio_overridden) = parse_scalar_override(
            "ADAPTIVE_ORIGINAL_PRE_RESPONSE_RATIO_WEIGHT",
            default_profiles[0].hf.pre_response_ratio_weight,
        )?;
        let (balanced_ratio_weight, balanced_ratio_overridden) = parse_scalar_override(
            "ADAPTIVE_BALANCED_PRE_RESPONSE_RATIO_WEIGHT",
            default_profiles[1].hf.pre_response_ratio_weight,
        )?;
        let (phase_light_ratio_weight, phase_light_ratio_overridden) = parse_scalar_override(
            "ADAPTIVE_PHASE_LIGHT_PRE_RESPONSE_RATIO_WEIGHT",
            default_profiles[2].hf.pre_response_ratio_weight,
        )?;
        for (name, value) in [
            (
                "ADAPTIVE_ORIGINAL_PRE_RESPONSE_RATIO_WEIGHT",
                original_ratio_weight,
            ),
            (
                "ADAPTIVE_BALANCED_PRE_RESPONSE_RATIO_WEIGHT",
                balanced_ratio_weight,
            ),
            (
                "ADAPTIVE_PHASE_LIGHT_PRE_RESPONSE_RATIO_WEIGHT",
                phase_light_ratio_weight,
            ),
        ] {
            ensure!(value.is_finite() && value >= 0.0, "{name} 必须为有限非负数");
        }
        let ratio_target_shift_db: Vec<f64> =
            match std::env::var("ADAPTIVE_REFERENCE_RATIO_TARGET_SHIFT_DB") {
                Ok(raw) => raw
                    .split(',')
                    .filter(|part| !part.trim().is_empty())
                    .map(|part| part.trim().parse::<f64>().map_err(Into::into))
                    .collect::<Result<Vec<f64>>>()?,
                Err(_) => Vec::new(),
            };
        ensure!(
            ratio_target_shift_db.iter().all(|value| value.is_finite()),
            "ADAPTIVE_REFERENCE_RATIO_TARGET_SHIFT_DB 必须全部有限"
        );
        // 默认标签保持与历史 E2E 证据可直接对照；显式覆写权重时标签写出实际列表，
        // 避免沿用旧名称误导证据读者。
        let original_label = if original_quartic_overridden
            || original_targeted_overridden
            || original_ratio_overridden
        {
            format!(
                "original_env_quartic{original_quartic:?}_targets{original_targeted:?}_ratio{original_ratio_weight}"
            )
        } else {
            "original_no_phase_mag_training_quartic5e8_targets2000".into()
        };
        let balanced_label = if balanced_quartic_overridden
            || balanced_targeted_overridden
            || balanced_phase_overridden
            || balanced_logmag_overridden
            || balanced_ratio_overridden
        {
            format!(
                "balanced_env_phase{balanced_phase_rms_weight}_logmag{balanced_log_mag_weight}_quartic{balanced_quartic:?}_targets{balanced_targeted:?}_ratio{balanced_ratio_weight}"
            )
        } else {
            "balanced_phase005_logmag01_quartic2p5e8_targets4000_3000".into()
        };
        let phase_light_label = if phase_light_quartic_overridden
            || phase_light_targeted_overridden
            || phase_light_phase_overridden
            || phase_light_logmag_overridden
            || phase_light_pre_response_overridden
            || phase_light_ratio_overridden
        {
            format!(
                "phase_light_env_phase{phase_light_phase_rms_weight}_logmag{phase_light_log_mag_weight}_pre{phase_light_pre_response_weight}_quartic{phase_light_quartic:?}_targets{phase_light_targeted:?}_ratio{phase_light_ratio_weight}"
            )
        } else {
            default_profiles[2].label.clone()
        };
        // 三套默认研究配置由库函数研究构造；环境变量仅覆写显式研究权重并反映在标签中。
        let mut profiles = default_profiles;
        profiles[0].label = original_label;
        profiles[0].hf.pre_response_ratio_weight = original_ratio_weight;
        profiles[0].exploration_quartic_weights = original_quartic;
        profiles[0].targeted_quadratic_weights = original_targeted;
        profiles[1].label = balanced_label;
        profiles[1].hf.pre_response_ratio_weight = balanced_ratio_weight;
        profiles[1].hf.log_mag_weight = balanced_log_mag_weight;
        profiles[1].hf.mag_dispersion_weight = 0.0;
        profiles[1].hf.phase_rms_weight = balanced_phase_rms_weight;
        profiles[1].exploration_quartic_weights = balanced_quartic;
        profiles[1].targeted_quadratic_weights = balanced_targeted;
        profiles[2].label = phase_light_label;
        profiles[2].hf.log_mag_weight = phase_light_log_mag_weight;
        profiles[2].hf.mag_dispersion_weight = 0.0;
        profiles[2].hf.phase_rms_weight = phase_light_phase_rms_weight;
        profiles[2].hf.pre_response_weight = phase_light_pre_response_weight;
        profiles[2].hf.pre_response_ratio_weight = phase_light_ratio_weight;
        profiles[2].exploration_quartic_weights = phase_light_quartic;
        profiles[2].targeted_quadratic_weights = phase_light_targeted;
        for profile in &mut profiles {
            profile.hf.pre_response_ratio_target_shift_db = ratio_target_shift_db.clone();
            if !ratio_target_shift_db.is_empty() {
                profile
                    .label
                    .push_str(&format!("_rshift{ratio_target_shift_db:?}"));
            }
        }
        // 研究：把逐座比值目标施加到所有审计座位，而不是仅沿用定向二次掩码内的座位。
        let ratio_penalty_all_seats = match std::env::var("ADAPTIVE_RATIO_PENALTY_ALL_SEATS") {
            Ok(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" => true,
                "0" | "false" | "no" | "" => false,
                _ => anyhow::bail!("ADAPTIVE_RATIO_PENALTY_ALL_SEATS 必须是 0/1/true/false 或留空"),
            },
            Err(_) => false,
        };
        if ratio_penalty_all_seats {
            for profile in &mut profiles {
                profile.hf.pre_response_ratio_seat_weights = vec![1.0; plants.n_positions()];
            }
        }
        let parse_shift_vector = |raw: &str, context: &str| -> Result<Vec<f64>> {
            let values = raw
                .split(',')
                .filter(|part| !part.trim().is_empty())
                .map(|part| part.trim().parse::<f64>().map_err(Into::into))
                .collect::<Result<Vec<f64>>>()?;
            ensure!(
                !values.is_empty() && values.iter().all(|value| value.is_finite()),
                "{context} 每个变体必须是非空有限 dB 向量"
            );
            Ok(values)
        };
        let mut variant_specs: Vec<AdaptiveRatioMaskShiftVariant> = Vec::new();
        match std::env::var("ADAPTIVE_PHASE_LIGHT_RATIO_SHIFT_VARIANTS") {
            Ok(raw) if !raw.trim().is_empty() => {
                let mut count = 0usize;
                for token in raw.split(';') {
                    let token = token.trim();
                    if token.is_empty() {
                        continue;
                    }
                    variant_specs.push(AdaptiveRatioMaskShiftVariant {
                        ratio_penalty_all_audit_positions: ratio_penalty_all_seats,
                        ratio_target_shift_db: parse_shift_vector(
                            token,
                            "ADAPTIVE_PHASE_LIGHT_RATIO_SHIFT_VARIANTS",
                        )?,
                    });
                    count += 1;
                    ensure!(
                        count <= 4,
                        "ADAPTIVE_PHASE_LIGHT_RATIO_SHIFT_VARIANTS 最多 4 个变体"
                    );
                }
            }
            _ => {}
        }
        match std::env::var("ADAPTIVE_PHASE_LIGHT_RATIO_MASK_VARIANTS") {
            Ok(raw) if !raw.trim().is_empty() => {
                let mut count = 0usize;
                for token in raw.split(';') {
                    let token = token.trim();
                    if token.is_empty() {
                        continue;
                    }
                    let Some((mask_name, shift_raw)) = token.split_once(':') else {
                        anyhow::bail!(
                            "ADAPTIVE_PHASE_LIGHT_RATIO_MASK_VARIANTS 每个变体须为 all:<shiftvec> 或 shared:<shiftvec>"
                        );
                    };
                    let all_seats = match mask_name.trim().to_ascii_lowercase().as_str() {
                        "all" | "all_seats" | "allseats" => true,
                        "shared" | "shared_mask" | "quadratic" => false,
                        _ => anyhow::bail!(
                            "ADAPTIVE_PHASE_LIGHT_RATIO_MASK_VARIANTS 掩码须为 all 或 shared"
                        ),
                    };
                    variant_specs.push(AdaptiveRatioMaskShiftVariant {
                        ratio_penalty_all_audit_positions: all_seats,
                        ratio_target_shift_db: parse_shift_vector(
                            shift_raw,
                            "ADAPTIVE_PHASE_LIGHT_RATIO_MASK_VARIANTS",
                        )?,
                    });
                    count += 1;
                    ensure!(
                        count <= 4,
                        "ADAPTIVE_PHASE_LIGHT_RATIO_MASK_VARIANTS 最多 4 个变体"
                    );
                }
            }
            _ => {}
        }
        for variant in adaptive_ratio_mask_shift_variant_profiles(
            &profiles[2],
            plants.n_positions(),
            &variant_specs,
        )? {
            profiles.push(variant);
        }
        let reference_profile_index = match std::env::var("ADAPTIVE_REFERENCE_PROFILE_INDEX") {
            Ok(raw) => raw.trim().parse::<usize>()?,
            Err(_) => 0,
        };
        let allow_unqualified_reference =
            match std::env::var("ADAPTIVE_ALLOW_UNQUALIFIED_REFERENCE") {
                Ok(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                    "1" | "true" | "yes" => true,
                    "0" | "false" | "no" | "" => false,
                    _ => anyhow::bail!(
                        "ADAPTIVE_ALLOW_UNQUALIFIED_REFERENCE 必须是 0/1/true/false 或留空"
                    ),
                },
                Err(_) => false,
            };
        let nominal_guard_slack_db = match std::env::var("ADAPTIVE_NOMINAL_GUARD_SLACK_DB") {
            Ok(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    0.0
                } else {
                    let value = trimmed.parse::<f64>()?;
                    ensure!(
                        value.is_finite() && value >= 0.0,
                        "ADAPTIVE_NOMINAL_GUARD_SLACK_DB 必须为有限非负数"
                    );
                    value
                }
            }
            Err(_) => 0.0,
        };
        let nominal_phase_guard_slack_deg =
            match std::env::var("ADAPTIVE_NOMINAL_PHASE_GUARD_SLACK_DEG") {
                Ok(raw) => {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        0.0
                    } else {
                        let value = trimmed.parse::<f64>()?;
                        ensure!(
                            value.is_finite() && value >= 0.0,
                            "ADAPTIVE_NOMINAL_PHASE_GUARD_SLACK_DEG 必须为有限非负数"
                        );
                        value
                    }
                }
                Err(_) => 0.0,
            };
        let nominal_reference_frequency_slack_db =
            match std::env::var("ADAPTIVE_NOMINAL_REFERENCE_FREQUENCY_SLACK_DB") {
                Ok(raw) => {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        0.0
                    } else {
                        let value = trimmed.parse::<f64>()?;
                        ensure!(
                            value.is_finite() && value >= 0.0,
                            "ADAPTIVE_NOMINAL_REFERENCE_FREQUENCY_SLACK_DB 必须为有限非负数"
                        );
                        value
                    }
                }
                Err(_) => 0.0,
            };
        let guard_tolerance = CommonReferenceGuardTolerance {
            weighted_cost_db: 0.0,
            pre_response_db: nominal_guard_slack_db,
            phase_rms_deg: nominal_phase_guard_slack_deg,
            reference_frequency_db: nominal_reference_frequency_slack_db,
        };
        let robust_selection_requested = match std::env::var("ADAPTIVE_ROBUST_SELECTION") {
            Ok(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" => true,
                "0" | "false" | "no" | "" => false,
                _ => anyhow::bail!("ADAPTIVE_ROBUST_SELECTION 必须是 0/1/true/false 或留空"),
            },
            Err(_) => false,
        };
        // 扰动感知训练（研究）：可选地把求解/基线/守卫所用的设计 plant 换成单个确定性扰动 plant，
        // 随后仍以原始名义 plant 的留出扰动集合评估鲁棒性。这不是生产默认，也不能当作真实房间鲁棒。
        let (training_perturbation, training_plants) = match std::env::var(
            "ADAPTIVE_TRAIN_PERTURBATION_SEED",
        ) {
            Ok(raw) if !raw.trim().is_empty() => {
                let seed = raw.trim().parse::<u64>()?;
                let amplitude_db = match std::env::var("ADAPTIVE_TRAIN_PERTURBATION_AMP_DB") {
                    Ok(value) => value.trim().parse::<f64>()?,
                    Err(_) => 0.5,
                };
                let phase_deg = match std::env::var("ADAPTIVE_TRAIN_PERTURBATION_PHASE_DEG") {
                    Ok(value) => value.trim().parse::<f64>()?,
                    Err(_) => 3.0,
                };
                ensure!(
                    amplitude_db.is_finite()
                        && amplitude_db >= 0.0
                        && phase_deg.is_finite()
                        && phase_deg >= 0.0,
                    "ADAPTIVE_TRAIN_PERTURBATION_AMP_DB/PHASE_DEG 必须为有限非负数"
                );
                ensure!(
                    amplitude_db > 0.0 || phase_deg > 0.0,
                    "训练扰动幅度与相位不能同时为 0"
                );
                let mut sets =
                    research_perturbed_plant_sets(&plants, amplitude_db, phase_deg, &[seed], 1)?;
                let training = sets
                    .pop()
                    .ok_or_else(|| anyhow::anyhow!("训练扰动 plant 生成失败"))?;
                (
                    Some(json!({
                        "enabled": true,
                        "amplitude_db": amplitude_db,
                        "phase_deg": phase_deg,
                        "seed": seed,
                        "note": "求解/内部守卫/参考基线均在训练扰动 plant 上计算；robustness 在原始名义 plant 的扰动集上评估；训练种子与测试种子重叠时非留出"
                    })),
                    training,
                )
            }
            _ => (Some(json!({"enabled": false})), plants.clone()),
        };
        // 训练扰动追加（研究）：把名义 PlantSet 与若干训练扰动 PlantSet 的座位合并为联合 plant 集，
        // 让基线/探索/定向细化/公共参考守卫直接在名义+训练扰动座位上求解与核对；测试扰动评估仍用
        // 原始名义 plants，训练种子与 ROBUSTNESS_SEEDS 重叠时非留出。
        let augment_seeds: Vec<u64> =
            match std::env::var("ADAPTIVE_AUGMENT_TRAINING_PERTURBATION_SEEDS") {
                Ok(raw) => {
                    let mut parsed = Vec::new();
                    for part in raw.split(',') {
                        let trimmed = part.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        parsed.push(trimmed.parse::<u64>()?);
                    }
                    ensure!(
                        parsed.len() <= 8,
                        "ADAPTIVE_AUGMENT_TRAINING_PERTURBATION_SEEDS 最多 8 个"
                    );
                    parsed
                }
                Err(_) => Vec::new(),
            };
        let augment_trials: usize =
            match std::env::var("ADAPTIVE_AUGMENT_TRAINING_PERTURBATION_TRIALS") {
                Ok(raw) => raw.trim().parse::<usize>()?,
                Err(_) => 1,
            };
        let augment_amplitude_db: f64 =
            match std::env::var("ADAPTIVE_AUGMENT_TRAINING_PERTURBATION_AMP_DB") {
                Ok(raw) => raw.trim().parse::<f64>()?,
                Err(_) => 0.5,
            };
        let augment_phase_deg: f64 =
            match std::env::var("ADAPTIVE_AUGMENT_TRAINING_PERTURBATION_PHASE_DEG") {
                Ok(raw) => raw.trim().parse::<f64>()?,
                Err(_) => 3.0,
            };
        let augment_weight_scale: f64 =
            match std::env::var("ADAPTIVE_AUGMENT_TRAINING_PERTURBATION_WEIGHT_SCALE") {
                Ok(raw) => raw.trim().parse::<f64>()?,
                Err(_) => 1.0,
            };
        ensure!(
            augment_amplitude_db.is_finite()
                && augment_amplitude_db >= 0.0
                && augment_phase_deg.is_finite()
                && augment_phase_deg >= 0.0
                && augment_weight_scale.is_finite()
                && augment_weight_scale >= 0.0,
            "ADAPTIVE_AUGMENT_TRAINING_PERTURBATION_AMP_DB/PHASE_DEG/WEIGHT_SCALE 必须为有限非负数"
        );
        ensure!(
            augment_amplitude_db > 0.0 || augment_phase_deg > 0.0,
            "训练追加扰动幅度与相位不能同时为 0"
        );
        ensure!(
            augment_trials > 0 && augment_seeds.len().saturating_mul(augment_trials) <= 8,
            "训练追加扰动总组数须在 1..=8"
        );
        let pool_base_training_plants = training_plants.clone();
        let (training_plants, augmented_training_perturbation) = if augment_seeds.is_empty() {
            (training_plants, json!({"enabled": false}))
        } else {
            let sets = research_perturbed_plant_sets(
                &training_plants,
                augment_amplitude_db,
                augment_phase_deg,
                &augment_seeds,
                augment_trials,
            )?;
            let perturbed_sets = sets.len();
            let augmented = augment_plants_with_training_perturbations_and_weight_scale(
                &training_plants,
                &sets,
                augment_weight_scale,
            )?;
            let augmented_positions = augmented.n_positions();
            (
                augmented,
                json!({
                    "enabled": true,
                    "seeds": augment_seeds.clone(),
                    "trials_per_seed": augment_trials,
                    "amplitude_db": augment_amplitude_db,
                    "phase_deg": augment_phase_deg,
                    "perturbed_sets": perturbed_sets,
                    "augmented_positions": augmented_positions,
                    "weight_scale": augment_weight_scale,
                        "note": "名义座位后追加训练扰动座位（权重按 weight_scale 缩放后再限制在名义参考权重以内）；启用 ADAPTIVE_SEPARATE_TRAINING_AUDIT=1 时无罚项基线与公共参考固定在纯名义 plant 求解、训练集合只驱动探索/定向候选（相对公共参考回退座位的定向二次掩码按座位名映射到训练集合同名座与训练扰动副本，可配合参考残余迭代细化），否则也参与基线与公共参考守卫；robustness 仍在原始名义 plant 的测试扰动上评估，训练种子与测试种子重叠时非留出；仅研究非实测/通用"
                }),
            )
        };
        // 扰动引导候选生成（研究）：在训练扰动 plant 上实算每个探索候选的峰前风险座位，并入
        // 定向二次掩码后再真实重算候选；只在启用时生效，评估仍用下方 ROBUSTNESS 扰动集合。
        let guided_seeds: Vec<u64> = match std::env::var("ADAPTIVE_GUIDED_REFINEMENT_SEEDS") {
            Ok(raw) => {
                let mut parsed = Vec::new();
                for part in raw.split(',') {
                    let trimmed = part.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    parsed.push(trimmed.parse::<u64>()?);
                }
                ensure!(
                    parsed.len() <= 8,
                    "ADAPTIVE_GUIDED_REFINEMENT_SEEDS 最多 8 个"
                );
                parsed
            }
            Err(_) => Vec::new(),
        };
        let guided_requested = !guided_seeds.is_empty();
        let training_perturbation_requested = training_perturbation
            .as_ref()
            .and_then(|value| value["enabled"].as_bool())
            .unwrap_or(false);
        let reference_refinement_requested = match std::env::var("ADAPTIVE_REFERENCE_REFINEMENT") {
            Ok(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" => true,
                "0" | "false" | "no" | "" => false,
                _ => anyhow::bail!("ADAPTIVE_REFERENCE_REFINEMENT 必须是 0/1/true/false 或留空"),
            },
            Err(_) => false,
        };
        let reference_residual_weights: Vec<f64> =
            match std::env::var("ADAPTIVE_REFERENCE_RESIDUAL_WEIGHTS") {
                Ok(raw) => {
                    let mut parsed = Vec::new();
                    for part in raw.split(',') {
                        let trimmed = part.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        parsed.push(trimmed.parse::<f64>()?);
                    }
                    ensure!(
                        parsed.len() <= 8,
                        "ADAPTIVE_REFERENCE_RESIDUAL_WEIGHTS 最多 8 个"
                    );
                    ensure!(
                        parsed
                            .iter()
                            .all(|weight| weight.is_finite() && *weight > 0.0),
                        "ADAPTIVE_REFERENCE_RESIDUAL_WEIGHTS 必须全部为有限正数"
                    );
                    parsed
                }
                Err(_) => Vec::new(),
            };
        ensure!(
            !(reference_refinement_requested && guided_requested),
            "ADAPTIVE_REFERENCE_REFINEMENT 与 ADAPTIVE_GUIDED_REFINEMENT_SEEDS 不能同时启用"
        );
        ensure!(
            reference_residual_weights.is_empty() || reference_refinement_requested,
            "ADAPTIVE_REFERENCE_RESIDUAL_WEIGHTS 需要 ADAPTIVE_REFERENCE_REFINEMENT=1"
        );
        let separate_training_audit_requested =
            match std::env::var("ADAPTIVE_SEPARATE_TRAINING_AUDIT") {
                Ok(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                    "1" | "true" | "yes" => true,
                    "0" | "false" | "no" | "" => false,
                    _ => anyhow::bail!(
                        "ADAPTIVE_SEPARATE_TRAINING_AUDIT 必须是 0/1/true/false 或留空"
                    ),
                },
                Err(_) => false,
            };
        ensure!(
            !separate_training_audit_requested || !augment_seeds.is_empty(),
            "ADAPTIVE_SEPARATE_TRAINING_AUDIT 需要 ADAPTIVE_AUGMENT_TRAINING_PERTURBATION_SEEDS"
        );
        ensure!(
            !separate_training_audit_requested || reference_refinement_requested,
            "ADAPTIVE_SEPARATE_TRAINING_AUDIT 需要 ADAPTIVE_REFERENCE_REFINEMENT=1"
        );
        ensure!(
            !(separate_training_audit_requested && guided_requested),
            "ADAPTIVE_SEPARATE_TRAINING_AUDIT 与 ADAPTIVE_GUIDED_REFINEMENT_SEEDS 不能同时启用"
        );
        // 多训练集候选池融合（研究）：不对多个训练种子做联合座位增广，而是对每个训练种子分别
        // 完整求解各自候选，再合并 profile 池统一进入公共参考守卫/稳健解析；校准 E2E 用，
        // 默认关闭，不改变已有联合增广语义。
        let multi_training_pool_fusion = match std::env::var("ADAPTIVE_MULTI_TRAINING_POOL_FUSION")
        {
            Ok(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" => true,
                "0" | "false" | "no" | "" => false,
                _ => anyhow::bail!(
                    "ADAPTIVE_MULTI_TRAINING_POOL_FUSION 必须是 0/1/true/false 或留空"
                ),
            },
            Err(_) => false,
        };
        ensure!(
            !multi_training_pool_fusion
                || (separate_training_audit_requested && augment_seeds.len() >= 2),
            "ADAPTIVE_MULTI_TRAINING_POOL_FUSION 需要 ADAPTIVE_SEPARATE_TRAINING_AUDIT=1 且至少 2 个训练种子"
        );
        let (guided_plant_sets, guided_refinement, guided_mask_mode) = if guided_requested {
            ensure!(
                !training_perturbation_requested,
                "ADAPTIVE_TRAIN_PERTURBATION_SEED 与 ADAPTIVE_GUIDED_REFINEMENT_SEEDS 不能同时启用"
            );
            let amplitude_db = match std::env::var("ADAPTIVE_GUIDED_REFINEMENT_AMP_DB") {
                Ok(value) => value.trim().parse::<f64>()?,
                Err(_) => 0.5,
            };
            let phase_deg = match std::env::var("ADAPTIVE_GUIDED_REFINEMENT_PHASE_DEG") {
                Ok(value) => value.trim().parse::<f64>()?,
                Err(_) => 3.0,
            };
            let trials_per_seed = match std::env::var("ADAPTIVE_GUIDED_REFINEMENT_TRIALS") {
                Ok(value) => value.trim().parse::<usize>()?,
                Err(_) => 1,
            };
            ensure!(
                amplitude_db.is_finite()
                    && amplitude_db >= 0.0
                    && phase_deg.is_finite()
                    && phase_deg >= 0.0,
                "ADAPTIVE_GUIDED_REFINEMENT_AMP_DB/PHASE_DEG 必须为有限非负数"
            );
            ensure!(
                amplitude_db > 0.0 || phase_deg > 0.0,
                "引导细化扰动幅度与相位不能同时为 0"
            );
            ensure!(
                (1..=8).contains(&trials_per_seed),
                "ADAPTIVE_GUIDED_REFINEMENT_TRIALS 须在 1..=8"
            );
            let mask_mode = match std::env::var("ADAPTIVE_GUIDED_REFINEMENT_MASK") {
                Ok(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                    "" | "union" => PerturbationGuidedMaskMode::UnionWithRegressed,
                    "risk_only" | "risk-only" | "risk" => PerturbationGuidedMaskMode::RiskOnly,
                    "worst_seat" | "worst-seat" | "worst_risk_seat" => {
                        PerturbationGuidedMaskMode::WorstRiskSeatOnly
                    }
                    _ => anyhow::bail!(
                        "ADAPTIVE_GUIDED_REFINEMENT_MASK 必须是 union、risk_only 或 worst_seat"
                    ),
                },
                Err(_) => PerturbationGuidedMaskMode::UnionWithRegressed,
            };
            let sets = research_perturbed_plant_sets(
                &plants,
                amplitude_db,
                phase_deg,
                &guided_seeds,
                trials_per_seed,
            )?;
            let metadata = json!({
                "enabled": true,
                "seeds": guided_seeds,
                "trials_per_seed": trials_per_seed,
                "amplitude_db": amplitude_db,
                "phase_deg": phase_deg,
                "perturbation_count": sets.len(),
                "mask_mode": mask_mode,
                "note": "仅用于扩展候选生成：训练扰动 plant 上越过内部线的座位（union=并入名义回退座位；risk_only=只取风险座位；worst_seat=只取越线最严重单座）写入定向二次掩码并真实重算；名义守卫/选择/参考基线未改；种子与 ROBUSTNESS 测试集重叠时非留出"
            });
            (sets, metadata, mask_mode)
        } else {
            (
                Vec::new(),
                json!({"enabled": false}),
                PerturbationGuidedMaskMode::UnionWithRegressed,
            )
        };
        let admission_policy = if allow_unqualified_reference {
            CommonReferenceAdmissionPolicy::RequireQualifiedCandidate
        } else {
            CommonReferenceAdmissionPolicy::RequireQualifiedReference
        };
        let (result, resolved_common_reference) = if separate_training_audit_requested {
            let result = if multi_training_pool_fusion {
                let mut pooled_profiles = Vec::new();
                for (pool_index, &training_seed) in augment_seeds.iter().enumerate() {
                    let sets = research_perturbed_plant_sets(
                        &pool_base_training_plants,
                        augment_amplitude_db,
                        augment_phase_deg,
                        &[training_seed],
                        augment_trials,
                    )?;
                    let pool_training_plants =
                        augment_plants_with_training_perturbations_and_weight_scale(
                            &pool_base_training_plants,
                            &sets,
                            augment_weight_scale,
                        )?;
                    let pool_result =
                        solve_adaptive_pre_response_compromise_with_training_and_audit_plants_hf_fir(
                            &cfg,
                            &xover,
                            &target,
                            &pool_training_plants,
                            &plants,
                            &weights,
                            &joint,
                            &profiles,
                            &budget,
                            None,
                            COMPROMISE_FULL_BAND_HZ,
                            &emphasis,
                            &acoustic,
                            &reference_residual_weights,
                        )?;
                    for mut profile in pool_result.profiles {
                        profile.label =
                            format!("pool{pool_index}_train{training_seed}_{}", profile.label);
                        pooled_profiles.push(profile);
                    }
                }
                AdaptivePreResponseResult::from_profile_results(pooled_profiles)?
            } else {
                solve_adaptive_pre_response_compromise_with_training_and_audit_plants_hf_fir(
                    &cfg,
                    &xover,
                    &target,
                    &training_plants,
                    &plants,
                    &weights,
                    &joint,
                    &profiles,
                    &budget,
                    None,
                    COMPROMISE_FULL_BAND_HZ,
                    &emphasis,
                    &acoustic,
                    &reference_residual_weights,
                )?
            };
            let resolution = result.resolve_all_trials_against_common_reference_with_policy(
                reference_profile_index,
                admission_policy,
            )?;
            (result, resolution)
        } else if guided_requested {
            let result =
                solve_adaptive_pre_response_compromise_with_perturbation_guided_refinement_hf_fir(
                    &cfg,
                    &xover,
                    &target,
                    &training_plants,
                    &weights,
                    &joint,
                    &profiles,
                    &budget,
                    None,
                    COMPROMISE_FULL_BAND_HZ,
                    &emphasis,
                    &acoustic,
                    &guided_plant_sets,
                    guided_mask_mode,
                )?;
            let resolution = result.resolve_all_trials_against_common_reference_with_policy(
                reference_profile_index,
                admission_policy,
            )?;
            (result, resolution)
        } else if reference_refinement_requested {
            let result = if reference_residual_weights.is_empty() {
                solve_adaptive_pre_response_compromise_with_common_reference_refinement_hf_fir(
                    &cfg,
                    &xover,
                    &target,
                    &training_plants,
                    &weights,
                    &joint,
                    &profiles,
                    &budget,
                    None,
                    COMPROMISE_FULL_BAND_HZ,
                    &emphasis,
                    &acoustic,
                )?
            } else {
                solve_adaptive_pre_response_compromise_with_common_reference_residual_refinement_hf_fir(
                    &cfg,
                    &xover,
                    &target,
                    &training_plants,
                    &weights,
                    &joint,
                    &profiles,
                    &budget,
                    None,
                    COMPROMISE_FULL_BAND_HZ,
                    &emphasis,
                    &acoustic,
                    &reference_residual_weights,
                )?
            };
            let resolution = result.resolve_all_trials_against_common_reference_with_policy(
                reference_profile_index,
                admission_policy,
            )?;
            (result, resolution)
        } else {
            let solved = solve_adaptive_pre_response_common_reference_with_policy_hf_fir(
                &cfg,
                &xover,
                &target,
                &training_plants,
                &weights,
                &joint,
                &profiles,
                &budget,
                None,
                COMPROMISE_FULL_BAND_HZ,
                &emphasis,
                &acoustic,
                reference_profile_index,
                admission_policy,
            )?;
            (solved.result, solved.resolution)
        };
        let path = std::env::var("OUT_AUTO").unwrap_or_else(|_| "automatic-adaptive.json".into());
        // 以第一个 profile 的真实基线为唯一公共参考再评估所有已算最终产物：
        // 其他 profile 的合格回退基线也可成为候选，但必须相对公共参考逐项不退化。
        let common_reference = result.select_against_common_reference(reference_profile_index)?;
        // 同样以 profile 0 真实基线为公共参考，但候选扩大为每个 profile 的全部已实算试验
        // （含被自身内部选择拒绝的探索/定向候选）；只有真实 artifact 与解析出的 trial 一致才可入选。
        let admission_policy = if allow_unqualified_reference {
            CommonReferenceAdmissionPolicy::RequireQualifiedCandidate
        } else {
            CommonReferenceAdmissionPolicy::RequireQualifiedReference
        };
        let common_reference_all_trials = result
            .select_all_trials_against_common_reference_with_policy_and_guard_tolerance(
                reference_profile_index,
                admission_policy,
                guard_tolerance,
            )?;
        // 同一只读评估对“每个 profile 的真实基线分别作为公共参考”各做一次，仅用于显示参考选择
        // 对合格集/最终候选的影响；推荐入口与 wrapper 仍固定 profile 0 为公共参考。
        let reference_sensitivity = result.select_all_trials_against_all_reference_baselines()?;
        let robustness = compute_plant_perturbation_robustness(
            &cfg,
            &xover,
            &plants,
            &result,
            &resolved_common_reference,
            &common_reference_all_trials,
            reference_profile_index,
            &acoustic,
            allow_unqualified_reference,
            robust_selection_requested,
            nominal_guard_slack_db,
            nominal_phase_guard_slack_deg,
            nominal_reference_frequency_slack_db,
            &augment_seeds,
        )?;
        let has_guard_compliant_improvement = result.has_guard_compliant_improvement();
        let selected_profile_index = result.selected_profile_index;
        let selected_label = result.selected_label.clone();
        let summary = json!({
            "schema": "khaen.adaptive-pre-response.v9",
            "sim_seed": sim.seed,
            "elapsed_seconds": started.elapsed().as_secs_f64(),
            "note": "五座合成研究；有限显式配置集按真实守卫合规改善与实测加权代价自适应选择；common_reference 以指定参考 profile（默认0）真实基线评估全部最终产物；common_reference_all_trials 将候选扩大到每个 profile 的全部已实算试验（含被拒中间候选），按同一联合非回归守卫取合格中最低真实 cost；resolved_common_reference 在无 eligible 候选时显式回退参考基线 FIR 并标记；reference_sensitivity 对各 profile 基线轮流作参考各评估一次；allow_unqualified_reference=false（默认）要求参考与候选均过内部线，true 时 common_reference_all_trials/resolved_common_reference 改用显式恢复准入：候选须过内部线且相对参考全部不退化，参考可自身不合格并在 reference_within_internal_acoustic_limits 如实记录；robustness 启用时另对全部 nominal eligible 候选按确定性合成 plant 扰动评估并按最差内部线余量排序；ADAPTIVE_ROBUST_SELECTION=1（需同时启用非零扰动）时由库稳健解析在这些扰动审计上选真实 FIR，仅当存在跨全部扰动 within 的候选才升级为 RobustCandidate，否则保留 nominal 选中候选或参考基线回退并在 robustness.robust_selection 如实标记 outcome；仅研究压力测试，非实测/生产默认/Dirac/声学合格认证",
            "allow_unqualified_reference": allow_unqualified_reference,
            "nominal_guard_slack_db": nominal_guard_slack_db,
            "nominal_phase_guard_slack_deg": nominal_phase_guard_slack_deg,
            "nominal_reference_frequency_slack_db": nominal_reference_frequency_slack_db,
            "ratio_penalty_all_seats": ratio_penalty_all_seats,
            "position_weights": effective_position_weights,
            "reference_profile_index": reference_profile_index,
            "robust_selection_requested": robust_selection_requested,
            "training_perturbation": training_perturbation,
            "augmented_training_perturbation": augmented_training_perturbation,
            "separate_training_audit": separate_training_audit_requested,
            "multi_training_pool_fusion": multi_training_pool_fusion,
            "guided_refinement": guided_refinement,
            "reference_refinement": reference_refinement_requested,
            "reference_residual_weights": reference_residual_weights,
            "reference_ratio_target_shift_db": ratio_target_shift_db,
            "final_resolved_artifact_source": if robust_selection_requested {
                "robustness.resolved_artifact"
            } else {
                "resolved_common_reference"
            },
            "has_guard_compliant_improvement": has_guard_compliant_improvement,
            "selected_profile_index": selected_profile_index,
            "selected_label": selected_label,
            "common_reference": common_reference,
            "common_reference_all_trials": common_reference_all_trials,
            "resolved_common_reference": resolved_common_reference,
            "reference_sensitivity": reference_sensitivity,
            "robustness": robustness,
            "result": result,
        });
        fs::write(&path, serde_json::to_vec_pretty(&summary)?)?;
        println!(
            "admission_policy allow_unqualified_reference={} reference_profile_index={} schema=khaen.adaptive-pre-response.v9",
            allow_unqualified_reference, reference_profile_index
        );
        println!("position_weights {:?}", effective_position_weights);
        println!("nominal_guard_slack_db {}", nominal_guard_slack_db);
        println!(
            "nominal_phase_guard_slack_deg {}",
            nominal_phase_guard_slack_deg
        );
        println!("ratio_penalty_all_seats {}", ratio_penalty_all_seats);
        println!(
            "nominal_reference_frequency_slack_db {}",
            nominal_reference_frequency_slack_db
        );
        if let Some(training) = &training_perturbation {
            println!("training_perturbation {}", training);
        }
        println!("guided_refinement {}", guided_refinement);
        println!("reference_refinement {}", reference_refinement_requested);
        if !ratio_target_shift_db.is_empty() {
            println!(
                "reference_ratio_target_shift_db {:?}",
                ratio_target_shift_db
            );
        }
        println!(
            "separate_training_audit {}",
            separate_training_audit_requested
        );
        if !reference_residual_weights.is_empty() {
            println!(
                "reference_residual_weights {:?}",
                reference_residual_weights
            );
        }
        if !robustness.is_null() {
            println!("robustness {}", robustness);
            if robust_selection_requested {
                let selection = &robustness["robust_selection"];
                println!(
                "robust_selection outcome={} reference_choice={} resolution_reference_profile_index={} selected_profile={:?} selected_stage={:?} selected_cost={:?} fallback={:?} nominal_within={:?} all_perturbed_within={:?} margin={:?} within_trial_count={:?}",
                selection["outcome"],
                selection["reference_choice"],
                selection["resolution_reference_profile_index"],
                selection["selected_profile_index"],
                selection["selected_stage"],
                selection["selected_nominal_weighted_cost_db"],
                selection["fallback_to_reference_baseline"],
                selection["nominal_within_internal_acoustic_limits"],
                selection["all_perturbed_trials_within_internal_acoustic_limits"],
                robustness["resolved_artifact"]["worst_internal_acoustic_margin_db"],
                robustness["resolved_artifact"]["within_trial_count"]
            );
                println!(
                    "resolved_risk worst_position={} excess_db={} metric={}",
                    robustness["resolved_worst_risk_position"],
                    robustness["resolved_worst_risk_excess_db"],
                    robustness["resolved_worst_risk_metric"]
                );
            }
        }
        for (profile_index, profile) in result.profiles.iter().enumerate() {
            let search = &profile.search;
            println!(
                "profile_index={} label={} exploration_quartic_weights={:?} targeted_quadratic_weights={:?}",
                profile_index,
                profile.label,
                profile.exploration_quartic_weights,
                profile.targeted_quadratic_weights
            );
            println!(
                "  baseline cost={:.9} worst_peak={:.6}@{:?} worst_energy={:.6}@{:?} baseline_within_internal_acoustic_limits={}",
                search.baseline.compromise.weighted_cost_db,
                search.baseline.acoustic_audit.worst_pre_peak_db,
                search.baseline.acoustic_audit.worst_pre_peak_positions,
                search.baseline.acoustic_audit.worst_pre_energy_db,
                search.baseline.acoustic_audit.worst_pre_energy_positions,
                search.baseline_within_internal_acoustic_limits
            );
            for (strength_index, attempt) in search.attempts.iter().enumerate() {
                println!(
                    "  strength_index={} quartic_weight={} exploration_cost={:.9} regressed={:?} regressed_peak={:?}",
                    strength_index,
                    attempt.quartic_weight,
                    attempt.exploration.compromise.weighted_cost_db,
                    attempt.regressed_energy_positions,
                    attempt.regressed_peak_positions
                );
                for (target_index, refinement) in attempt.refinements.iter().enumerate() {
                    println!(
                        "    target_index={} target_weight={} cost={:.9} worst_peak={:.6} worst_energy={:.6}",
                        target_index,
                        refinement.target_quadratic_weight,
                        refinement.trial.compromise.weighted_cost_db,
                        refinement.trial.acoustic_audit.worst_pre_peak_db,
                        refinement.trial.acoustic_audit.worst_pre_energy_db
                    );
                }
            }
            println!(
                "  selected_strength_index={:?} selected_target_weight_index={:?} selected={:?} baseline_within_internal_acoustic_limits={} selected_within_internal_acoustic_limits={}",
                search.selected_strength_index,
                search.selected_target_weight_index,
                search.selected_stage,
                search.baseline_within_internal_acoustic_limits,
                search.selected_within_internal_acoustic_limits
            );
        }
        println!(
            "selected_profile_index={:?} selected_label={:?} has_guard_compliant_improvement={} elapsed_s={:.3} out={}",
            result.selected_profile_index,
            result.selected_label,
            result.has_guard_compliant_improvement(),
            started.elapsed().as_secs_f64(),
            path
        );
        println!(
            "common_reference_profile={} reference_within_internal_acoustic_limits={} common_selected_profile_index={:?} common_selected_label={:?} eligible_profiles={:?}",
            common_reference.reference_profile_index,
            common_reference.reference_within_internal_acoustic_limits,
            common_reference.selected_profile_index,
            common_reference.selected_label,
            common_reference
                .evaluations
                .iter()
                .filter(|evaluation| evaluation.eligible)
                .map(|evaluation| evaluation.profile_index)
                .collect::<Vec<_>>()
        );
        println!(
            "common_reference_all_trials profile={} reference_within={} evaluated_candidates={} eligible_candidates={} selected_profile_index={:?} selected_label={:?} selected_stage={:?} selected_strength_index={:?} selected_target_weight_index={:?} selected_cost={:?}",
            common_reference_all_trials.reference_profile_index,
            common_reference_all_trials.reference_within_internal_acoustic_limits,
            common_reference_all_trials.evaluated_candidates,
            common_reference_all_trials
                .evaluations
                .iter()
                .filter(|evaluation| evaluation.eligible)
                .count(),
            common_reference_all_trials.selected_profile_index,
            common_reference_all_trials.selected_label,
            common_reference_all_trials.selected_stage,
            common_reference_all_trials.selected_strength_index,
            common_reference_all_trials.selected_target_weight_index,
            common_reference_all_trials.selected_weighted_cost_db
        );
        println!(
            "resolved_common_reference reference_profile={} fallback_to_reference_baseline={} within_internal_acoustic_limits={} selected_profile_index={:?} selected_stage={:?} resolved_cost={:.9}",
            resolved_common_reference.selection.reference_profile_index,
            resolved_common_reference.fallback_to_reference_baseline,
            resolved_common_reference.within_internal_acoustic_limits,
            resolved_common_reference
                .selection
                .selected_profile_index,
            resolved_common_reference.selection.selected_stage,
            resolved_common_reference
                .resolved_artifact
                .compromise
                .weighted_cost_db
        );
        for sensitivity in &reference_sensitivity {
            println!(
                "reference_sensitivity reference_profile={} reference_within={} evaluated_candidates={} eligible_candidates={} selected_profile_index={:?} selected_stage={:?} selected_strength_index={:?} selected_target_weight_index={:?} selected_cost={:?}",
                sensitivity.reference_profile_index,
                sensitivity.reference_within_internal_acoustic_limits,
                sensitivity.evaluated_candidates,
                sensitivity
                    .evaluations
                    .iter()
                    .filter(|evaluation| evaluation.eligible)
                    .count(),
                sensitivity.selected_profile_index,
                sensitivity.selected_stage,
                sensitivity.selected_strength_index,
                sensitivity.selected_target_weight_index,
                sensitivity.selected_weighted_cost_db
            );
        }
        return Ok(());
    }
    if let Some(strengths) = portfolio_strengths {
        let result = solve_automatic_pre_response_portfolio_hf_fir(
            &cfg,
            &xover,
            &target,
            &plants,
            &weights,
            &joint,
            &hf,
            &budget,
            None,
            COMPROMISE_FULL_BAND_HZ,
            &emphasis,
            &strengths,
            &target_weights,
            &acoustic,
        )?;
        let path = std::env::var("OUT_AUTO")
            .unwrap_or_else(|_| "automatic-pre-response-portfolio.json".into());
        let summary = json!({
            "schema": "khaen.automatic-pre-response-portfolio.v2",
            "sim_seed": sim.seed,
            "requested_quartic_weights": strengths,
            "requested_target_quadratic_weights": target_weights,
            "elapsed_seconds": started.elapsed().as_secs_f64(),
            "note": "五座合成研究；非实测、非生产默认、非Dirac/声学合格认证",
            "result": result,
        });
        fs::write(&path, serde_json::to_vec_pretty(&summary)?)?;
        let print_trial =
            |t: &khaen_dualrate_cal::multipoint_compromise::PreResponseTrial| {
                println!(
                "stage={:?} penalty={:?} cost={:.9} worst_peak={:.6}@{:?} worst_energy={:.6}@{:?}",
                t.stage, t.penalty, t.compromise.weighted_cost_db,
                t.acoustic_audit.worst_pre_peak_db,
                t.acoustic_audit.worst_pre_peak_positions,
                t.acoustic_audit.worst_pre_energy_db,
                t.acoustic_audit.worst_pre_energy_positions
            );
            };
        print_trial(&result.baseline);
        for (strength_index, attempt) in result.attempts.iter().enumerate() {
            println!(
                "strength_index={} quartic_weight={} regressed={:?} regressed_peak={:?}",
                strength_index,
                attempt.quartic_weight,
                attempt.regressed_energy_positions,
                attempt.regressed_peak_positions
            );
            print_trial(&attempt.exploration);
            for (target_index, refinement) in attempt.refinements.iter().enumerate() {
                println!(
                    "target_index={} target_weight={}",
                    target_index, refinement.target_quadratic_weight
                );
                print_trial(&refinement.trial);
            }
        }
        println!(
            "selected_strength_index={:?} selected_target_weight_index={:?} selected={:?} baseline_within_internal_acoustic_limits={} selected_within_internal_acoustic_limits={} elapsed_s={:.3} out={}",
            result.selected_strength_index,
            result.selected_target_weight_index,
            result.selected_stage,
            result.baseline_within_internal_acoustic_limits,
            result.selected_within_internal_acoustic_limits,
            started.elapsed().as_secs_f64(),
            path
        );
        return Ok(());
    }
    let result = solve_automatic_pre_response_compromise_hf_fir(
        &cfg,
        &xover,
        &target,
        &plants,
        &weights,
        &joint,
        &hf,
        &budget,
        None,
        COMPROMISE_FULL_BAND_HZ,
        &emphasis,
        target_weight,
        &acoustic,
    )?;
    let path = std::env::var("OUT_AUTO").unwrap_or_else(|_| "automatic-pre-response.json".into());
    let summary = json!({
        "schema": "khaen.automatic-pre-response.v1",
        "sim_seed": sim.seed,
        "elapsed_seconds": started.elapsed().as_secs_f64(),
        "note": "五座合成研究；非实测、非生产默认、非Dirac/声学合格认证",
        "result": result,
    });
    fs::write(&path, serde_json::to_vec_pretty(&summary)?)?;
    for t in &result.trials {
        println!(
            "stage={:?} penalty={:?} cost={:.9} worst_peak={:.6}@{:?} worst_energy={:.6}@{:?}",
            t.stage,
            t.penalty,
            t.compromise.weighted_cost_db,
            t.acoustic_audit.worst_pre_peak_db,
            t.acoustic_audit.worst_pre_peak_positions,
            t.acoustic_audit.worst_pre_energy_db,
            t.acoustic_audit.worst_pre_energy_positions
        );
    }
    println!(
        "regressed={:?} regressed_peak={:?} selected={:?} elapsed_s={:.3} out={}",
        result.regressed_energy_positions,
        result.regressed_peak_positions,
        result.selected_stage,
        started.elapsed().as_secs_f64(),
        path
    );
    Ok(())
}

/// 复用库内已校验的扰动审计摘要（非有限/座位或参考线不一致会直接报错而不是静默丢项）。
fn summarize_robustness_audits(audits: &[AcousticCompromiseAudit]) -> Result<Value> {
    Ok(serde_json::to_value(
        PerturbedPlantAcousticSummary::from_audits(audits)?,
    )?)
}

/// 仅当显式给出 ROBUSTNESS_AMP_DB 或 ROBUSTNESS_PHASE_DEG（非零）时，对推荐最终 FIR 与
/// 参考 profile 保留的基线 FIR 在确定性扰动后的合成 plant 上重做逐座声学审计。
/// 扰动是每个位置/扬声器/频点独立的幅度±amp_db、相位±phase_deg乘性误差；仅研究性压力测试，
/// 不是实测房间/麦克风噪声，不能替代真实多点测量。
#[allow(clippy::too_many_arguments)]
fn compute_plant_perturbation_robustness(
    cfg: &DualRateConfig,
    xover: &Crossover,
    plants: &PlantSet,
    result: &khaen_dualrate_cal::multipoint_compromise::AdaptivePreResponseResult,
    resolved: &khaen_dualrate_cal::multipoint_compromise::AdaptiveCommonReferenceResolution,
    common_reference_all_trials: &AdaptiveAllTrialsCommonReferenceSelection,
    reference_profile_index: usize,
    acoustic: &AcousticReferenceCheckOptions,
    allow_unqualified_reference: bool,
    robust_selection_requested: bool,
    nominal_guard_slack_db: f64,
    nominal_phase_guard_slack_deg: f64,
    nominal_reference_frequency_slack_db: f64,
    training_perturbation_seeds: &[u64],
) -> Result<Value> {
    let parse_f64 = |name: &str| -> Result<f64> {
        Ok(match std::env::var(name) {
            Ok(raw) => raw.trim().parse::<f64>()?,
            Err(_) => 0.0,
        })
    };
    let amplitude_db = parse_f64("ROBUSTNESS_AMP_DB")?;
    let phase_deg = parse_f64("ROBUSTNESS_PHASE_DEG")?;
    ensure!(
        amplitude_db.is_finite() && amplitude_db >= 0.0,
        "ROBUSTNESS_AMP_DB 必须为有限非负数"
    );
    ensure!(
        phase_deg.is_finite() && phase_deg >= 0.0,
        "ROBUSTNESS_PHASE_DEG 必须为有限非负数"
    );
    if amplitude_db == 0.0 && phase_deg == 0.0 {
        ensure!(
            !robust_selection_requested,
            "ADAPTIVE_ROBUST_SELECTION=1 需要非零 ROBUSTNESS_AMP_DB 或 ROBUSTNESS_PHASE_DEG 扰动"
        );
        return Ok(Value::Null);
    }
    let trials = match std::env::var("ROBUSTNESS_TRIALS") {
        Ok(raw) => raw.trim().parse::<usize>()?,
        Err(_) => 3,
    };
    let seed = match std::env::var("ROBUSTNESS_SEED") {
        Ok(raw) => raw.trim().parse::<u64>()?,
        Err(_) => 20261229,
    };
    ensure!((1..=32).contains(&trials), "ROBUSTNESS_TRIALS 须在 1..=32");
    // 可选多扰动种子：一组扰动种子的压力结果比单一固定种子更难事后命中；
    // 未设置时保持旧行为（仅 ROBUSTNESS_SEED 一个种子）。
    let seeds: Vec<u64> = match std::env::var("ROBUSTNESS_SEEDS") {
        Ok(raw) => {
            let mut parsed = Vec::new();
            for part in raw.split(',') {
                let trimmed = part.trim();
                if trimmed.is_empty() {
                    continue;
                }
                parsed.push(trimmed.parse::<u64>()?);
            }
            ensure!(!parsed.is_empty(), "ROBUSTNESS_SEEDS 不能为空");
            ensure!(parsed.len() <= 32, "ROBUSTNESS_SEEDS 最多 32 个");
            parsed
        }
        Err(_) => vec![seed],
    };

    let reference_baseline_artifact = Some(
        result
            .artifact_at_trial_coordinates(
                reference_profile_index,
                PreResponseTrialStage::Baseline,
                None,
                None,
            )?
            .clone(),
    );

    let perturbed_plant_sets =
        research_perturbed_plant_sets(plants, amplitude_db, phase_deg, &seeds, trials)?;
    let total_trials = perturbed_plant_sets.len();
    if robust_selection_requested {
        // 显式 opt-in 稳健解析：由库方法对参考基线与全部 nominal eligible 候选做扰动审计，
        // 只在存在跨全部扰动 within 的候选时升级为 RobustCandidate；否则如实保留 nominal
        // 选中候选/参考基线回退。探针不再重复审计，也不把扰动压力测试当实测认证。
        let policy = if allow_unqualified_reference {
            CommonReferenceAdmissionPolicy::RequireQualifiedCandidate
        } else {
            CommonReferenceAdmissionPolicy::RequireQualifiedReference
        };
        let guard_tolerance = CommonReferenceGuardTolerance {
            weighted_cost_db: 0.0,
            pre_response_db: nominal_guard_slack_db,
            phase_rms_deg: nominal_phase_guard_slack_deg,
            reference_frequency_db: nominal_reference_frequency_slack_db,
        };
        let fallback_policy = match std::env::var("ADAPTIVE_ROBUST_FALLBACK") {
            Ok(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                "" | "nominal" | "nominal_selection" => RobustFallbackPolicy::NominalSelection,
                "best_effort" | "best-effort" | "best_effort_margin" | "margin" => {
                    RobustFallbackPolicy::BestEffortMargin
                }
                _ => anyhow::bail!("ADAPTIVE_ROBUST_FALLBACK 必须是 nominal 或 best_effort"),
            },
            Err(_) => RobustFallbackPolicy::NominalSelection,
        };
        let robust_reference_choice_best = match std::env::var("ADAPTIVE_ROBUST_REFERENCE_CHOICE") {
            Ok(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                "" | "selected" | "given" => false,
                "best" | "best_in_scan" | "best-in-scan" => true,
                _ => anyhow::bail!(
                    "ADAPTIVE_ROBUST_REFERENCE_CHOICE 必须是 selected 或 best_in_scan"
                ),
            },
            Err(_) => false,
        };
        let robust_reference_scan_flag = match std::env::var("ADAPTIVE_ROBUST_REFERENCE_SCAN") {
            Ok(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" => true,
                "0" | "false" | "no" | "" => false,
                _ => anyhow::bail!("ADAPTIVE_ROBUST_REFERENCE_SCAN 必须是 0/1/true/false 或留空"),
            },
            Err(_) => false,
        };
        let robust_reference_scan_requested =
            robust_reference_scan_flag || robust_reference_choice_best;
        let resolution_policy = RobustResolutionPolicy {
            admission_policy: policy,
            fallback_policy,
            reference_choice: if robust_reference_choice_best {
                RobustReferenceChoice::BestInScan
            } else {
                RobustReferenceChoice::SelectedReference
            },
            guard_tolerance,
        };
        let scanned_resolutions = if robust_reference_scan_requested {
            Some(
                result
                    .resolve_robust_candidate_scanning_reference_profiles_with_policy_and_guard_tolerance(
                        cfg,
                        xover,
                        policy,
                        fallback_policy,
                        guard_tolerance,
                        &perturbed_plant_sets,
                        acoustic,
                    )?,
            )
        } else {
            None
        };
        let (robust, resolution_reference_profile_index) = if robust_reference_choice_best {
            let resolutions = scanned_resolutions
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("best_in_scan 需要参考扫描结果"))?;
            let chosen = select_robust_resolution_index(
                resolutions,
                RobustReferenceChoice::BestInScan,
                reference_profile_index,
            )
            .ok_or_else(|| anyhow::anyhow!("参考扫描没有可用的稳健解析结果"))?;
            (resolutions[chosen].clone(), chosen)
        } else {
            let (chosen_reference, resolution) = result
                .resolve_robust_candidate_with_policy_config(
                    cfg,
                    xover,
                    reference_profile_index,
                    resolution_policy.clone(),
                    &perturbed_plant_sets,
                    acoustic,
                )?;
            (resolution, chosen_reference)
        };
        let rows: Vec<Value> = robust
            .robust_candidates
            .iter()
            .map(|candidate| {
                json!({
                    "profile_index": candidate.profile_index,
                    "label": candidate.label,
                    "stage": candidate.stage,
                    "strength_index": candidate.strength_index,
                    "target_index": candidate.target_index,
                    "weighted_cost_db": candidate.weighted_cost_db,
                    "worst_internal_acoustic_margin_db": candidate.robustness.worst_internal_acoustic_margin_db,
                    "robustness": candidate.robustness,
                })
            })
            .collect();
        let robust_best_candidate = rows.first().cloned().unwrap_or(Value::Null);
        let selection = json!({
            "outcome": robust.outcome,
            "fallback_policy": fallback_policy,
            "nominal_guard_slack_db": nominal_guard_slack_db,
            "nominal_phase_guard_slack_deg": nominal_phase_guard_slack_deg,
            "nominal_reference_frequency_slack_db": nominal_reference_frequency_slack_db,
            "reference_choice": if robust_reference_choice_best {
                "best_in_scan"
            } else {
                "selected"
            },
            "resolution_reference_profile_index": resolution_reference_profile_index,
            "selected_profile_index": robust.selected_profile_index,
            "selected_label": robust.selected_label,
            "selected_stage": robust.selected_stage,
            "selected_strength_index": robust.selected_strength_index,
            "selected_target_index": robust.selected_target_index,
            "selected_nominal_weighted_cost_db": robust.selected_nominal_weighted_cost_db,
            "fallback_to_reference_baseline": robust.fallback_to_reference_baseline,
            "nominal_within_internal_acoustic_limits": robust.nominal_within_internal_acoustic_limits,
            "all_perturbed_trials_within_internal_acoustic_limits": robust.all_perturbed_trials_within_internal_acoustic_limits,
            "resolved_artifact_cost_db": robust.resolved_artifact.compromise.weighted_cost_db,
        });
        let robust_reference_scan = scanned_resolutions
            .as_ref()
            .map(|resolutions| {
                resolutions
                    .iter()
                    .enumerate()
                    .map(|(reference_profile_index, resolution)| {
                        json!({
                            "reference_profile_index": reference_profile_index,
                            "outcome": resolution.outcome,
                            "selected_profile_index": resolution.selected_profile_index,
                            "selected_stage": resolution.selected_stage,
                            "selected_strength_index": resolution.selected_strength_index,
                            "selected_target_index": resolution.selected_target_index,
                            "selected_nominal_weighted_cost_db": resolution.selected_nominal_weighted_cost_db,
                            "resolved_artifact_cost_db": resolution.resolved_artifact.compromise.weighted_cost_db,
                            "fallback_to_reference_baseline": resolution.fallback_to_reference_baseline,
                            "nominal_within_internal_acoustic_limits": resolution.nominal_within_internal_acoustic_limits,
                            "all_perturbed_trials_within_internal_acoustic_limits": resolution.all_perturbed_trials_within_internal_acoustic_limits,
                            "worst_internal_acoustic_margin_db": resolution.resolved_robustness.worst_internal_acoustic_margin_db,
                            "within_trial_count": resolution.resolved_robustness.within_trial_count,
                            "overall_worst_pre_peak_db": resolution.resolved_robustness.overall_worst_pre_peak_db,
                            "overall_worst_pre_energy_db": resolution.resolved_robustness.overall_worst_pre_energy_db,
                            "resolved_artifact": &resolution.resolved_artifact,
                            "resolved_robustness": &resolution.resolved_robustness,
                            "reference_baseline_robustness": &resolution.reference_baseline_robustness,
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let nominal_resolved_audit = audit_compromise_hf_fir_acoustically(
            cfg,
            xover,
            plants,
            &robust.resolved_artifact,
            acoustic,
        )?;
        let resolved_risk_rows =
            seat_pre_response_risk_rows(&nominal_resolved_audit, &robust.resolved_robustness)?;
        let worst_risk_row = worst_seat_pre_response_risk_row(&resolved_risk_rows);
        let worst_risk_position = worst_risk_row.map(|row| row.reference_position);
        let worst_risk_excess_db = worst_risk_row.map(|row| {
            row.perturbed_peak_excess_db
                .max(row.perturbed_energy_excess_db)
        });
        let worst_risk_metric = worst_risk_row.map(|row| {
            if row.perturbed_peak_excess_db >= row.perturbed_energy_excess_db {
                "peak"
            } else {
                "energy"
            }
        });
        // 可选留出扰动审计：显式给出 HOLDOUT_ROBUSTNESS_SEEDS 时，另用与排序/守卫无关的扰动种子
        // 对最终选中的真实产物与参考基线重做逐座声学审计；只报告留出结果，不回写选择或候选行，
        // 防止把用于候选排序的扰动种子误称为留出。仍为合成扰动，非实测/生产/Dirac。
        let holdout_robustness = match std::env::var("HOLDOUT_ROBUSTNESS_SEEDS") {
            Ok(raw) if !raw.trim().is_empty() => {
                let holdout_seeds: Vec<u64> = raw
                    .split(',')
                    .map(|part| part.trim())
                    .filter(|part| !part.is_empty())
                    .map(|part| part.parse::<u64>())
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                ensure!(
                    !holdout_seeds.is_empty(),
                    "HOLDOUT_ROBUSTNESS_SEEDS 不能为空"
                );
                ensure!(
                    holdout_seeds.len() <= 32,
                    "HOLDOUT_ROBUSTNESS_SEEDS 最多 32 个"
                );
                let holdout_trials = match std::env::var("HOLDOUT_ROBUSTNESS_TRIALS") {
                    Ok(value) => value.trim().parse::<usize>()?,
                    Err(_) => trials,
                };
                ensure!(
                    (1..=32).contains(&holdout_trials),
                    "HOLDOUT_ROBUSTNESS_TRIALS 须在 1..=32"
                );
                let holdout_sets = research_perturbed_plant_sets(
                    plants,
                    amplitude_db,
                    phase_deg,
                    &holdout_seeds,
                    holdout_trials,
                )?;
                let mut holdout_resolved_audits = Vec::with_capacity(holdout_sets.len());
                let mut holdout_baseline_audits = Vec::with_capacity(holdout_sets.len());
                for perturbed in &holdout_sets {
                    holdout_resolved_audits.push(audit_compromise_hf_fir_acoustically(
                        cfg,
                        xover,
                        perturbed,
                        &robust.resolved_artifact,
                        acoustic,
                    )?);
                    if let Some(baseline_artifact) = &reference_baseline_artifact {
                        holdout_baseline_audits.push(audit_compromise_hf_fir_acoustically(
                            cfg,
                            xover,
                            perturbed,
                            baseline_artifact,
                            acoustic,
                        )?);
                    }
                }
                let holdout_all_eligible = match std::env::var("HOLDOUT_ROBUSTNESS_ALL_ELIGIBLE") {
                    Ok(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                        "1" | "true" | "yes" => true,
                        "0" | "false" | "no" | "" => false,
                        _ => anyhow::bail!(
                            "HOLDOUT_ROBUSTNESS_ALL_ELIGIBLE 必须是 0/1/true/false 或留空"
                        ),
                    },
                    Err(_) => false,
                };
                let holdout_eligible_candidates = if holdout_all_eligible {
                    let mut entries = Vec::with_capacity(robust.robust_candidates.len());
                    for candidate in &robust.robust_candidates {
                        let profile = result
                            .profiles
                            .get(candidate.profile_index)
                            .ok_or_else(|| anyhow::anyhow!("留出审计候选 profile 越界"))?;
                        let artifact = profile
                            .search
                            .trial_artifacts
                            .iter()
                            .find(|item| {
                                item.stage == candidate.stage
                                    && item.strength_index == candidate.strength_index
                                    && item.target_index == candidate.target_index
                            })
                            .map(|item| &item.artifact)
                            .ok_or_else(|| anyhow::anyhow!("留出审计找不到候选产物"))?;
                        let mut audits = Vec::with_capacity(holdout_sets.len());
                        for perturbed in &holdout_sets {
                            audits.push(audit_compromise_hf_fir_acoustically(
                                cfg, xover, perturbed, artifact, acoustic,
                            )?);
                        }
                        entries.push(json!({
                            "profile_index": candidate.profile_index,
                            "label": candidate.label,
                            "stage": candidate.stage,
                            "strength_index": candidate.strength_index,
                            "target_index": candidate.target_index,
                            "weighted_cost_db": candidate.weighted_cost_db,
                            "holdout": summarize_robustness_audits(&audits)?,
                        }));
                    }
                    Value::Array(entries)
                } else {
                    Value::Null
                };
                json!({
                    "seeds": holdout_seeds,
                    "trials_per_seed": holdout_trials,
                    "trials": holdout_sets.len(),
                    "resolved_artifact": summarize_robustness_audits(&holdout_resolved_audits)?,
                    "reference_baseline_artifact": if holdout_baseline_audits.is_empty() {
                        Value::Null
                    } else {
                        summarize_robustness_audits(&holdout_baseline_audits)?
                    },
                    "eligible_candidates": holdout_eligible_candidates,
                    "holdout_seed_overlaps_training_perturbation": holdout_seeds
                        .iter()
                        .copied()
                        .filter(|seed| training_perturbation_seeds.contains(seed))
                        .collect::<Vec<u64>>(),
                    "holdout_seed_overlaps_selection": holdout_seeds
                        .iter()
                        .copied()
                        .filter(|seed| seeds.contains(seed))
                        .collect::<Vec<u64>>(),
                    "note": "留出扰动种子只用于最终产物稳健审计，不参与候选排序、公共参考守卫或参考基线选择；仍为合成扰动，非实测/生产/Dirac"
                })
            }
            _ => Value::Null,
        };
        return Ok(json!({
            "amplitude_db": amplitude_db,
            "phase_deg": phase_deg,
            "nominal_guard_slack_db": nominal_guard_slack_db,
            "nominal_phase_guard_slack_deg": nominal_phase_guard_slack_deg,
            "nominal_reference_frequency_slack_db": nominal_reference_frequency_slack_db,
            "trials": total_trials,
            "trials_per_seed": trials,
            "seeds": seeds,
            "training_perturbation_seeds": training_perturbation_seeds,
            "selection_seed_overlaps_training_perturbation": seeds
                .iter()
                .copied()
                .filter(|seed| training_perturbation_seeds.contains(seed))
                .collect::<Vec<u64>>(),
            "seed": seeds.first().copied().unwrap_or(seed),
            "resolved_artifact": robust.resolved_robustness,
            "reference_baseline_artifact": robust.reference_baseline_robustness,
            "eligible_candidate_robustness": rows,
            "robust_best_candidate": robust_best_candidate,
            "resolved_risk_rows": resolved_risk_rows,
            "resolved_worst_risk_position": worst_risk_position,
            "resolved_worst_risk_excess_db": worst_risk_excess_db,
            "resolved_worst_risk_metric": worst_risk_metric,
            "robust_selection": selection,
            "robust_reference_choice": if robust_reference_choice_best {
                "best_in_scan"
            } else {
                "selected"
            },
            "robust_resolution_reference_profile_index": resolution_reference_profile_index,
            "robust_reference_scan_requested": robust_reference_scan_requested,
            "robust_reference_scan": if robust_reference_scan_requested {
                Value::Array(robust_reference_scan)
            } else {
                Value::Null
            },
            "selection_note": if holdout_robustness.is_null() {
                "候选排序与报告使用同一组 ROBUSTNESS_* 扰动种子；未设置 HOLDOUT_ROBUSTNESS_SEEDS，因此报告的 resolved_artifact 不是留出结果"
            } else {
                "候选排序/参考基线选择使用 ROBUSTNESS_* 扰动；最终产物与参考基线在 HOLDOUT_ROBUSTNESS_* 种子上独立审计，未参与选择"
            },
            "holdout_robustness": holdout_robustness,
        }));
    }
    let mut resolved_audits = Vec::with_capacity(total_trials);
    let mut baseline_audits = Vec::with_capacity(total_trials);
    for perturbed in &perturbed_plant_sets {
        resolved_audits.push(audit_compromise_hf_fir_acoustically(
            cfg,
            xover,
            perturbed,
            &resolved.resolved_artifact,
            acoustic,
        )?);
        if let Some(baseline_artifact) = &reference_baseline_artifact {
            baseline_audits.push(audit_compromise_hf_fir_acoustically(
                cfg,
                xover,
                perturbed,
                baseline_artifact,
                acoustic,
            )?);
        }
    }
    let resolved_summary = summarize_robustness_audits(&resolved_audits)?;
    let baseline_summary = if baseline_audits.is_empty() {
        Value::Null
    } else {
        summarize_robustness_audits(&baseline_audits)?
    };
    // 对公共参考策略下全部 nominal eligible 候选在同一组扰动 plant 上做真实审计，并按
    // `min(峰前瞬时余量, 峰前能量余量)` 的最差值排序；这只给研究性稳健候选排序，
    // 不改求解器或拟合目标，也不是实测房间/生产认证。余量并列时优先较低真实加权 cost。
    let mut candidate_rows = Vec::new();
    for evaluation in &common_reference_all_trials.evaluations {
        if !evaluation.eligible {
            continue;
        }
        let candidate_artifact = result.artifact_at_trial_coordinates(
            evaluation.profile_index,
            evaluation.stage,
            evaluation.strength_index,
            evaluation.target_index,
        )?;
        let mut audits = Vec::with_capacity(total_trials);
        for perturbed in &perturbed_plant_sets {
            audits.push(audit_compromise_hf_fir_acoustically(
                cfg,
                xover,
                perturbed,
                candidate_artifact,
                acoustic,
            )?);
        }
        let robustness = PerturbedPlantAcousticSummary::from_audits(&audits)?;
        candidate_rows.push(json!({
            "profile_index": evaluation.profile_index,
            "label": evaluation.label,
            "stage": evaluation.stage,
            "strength_index": evaluation.strength_index,
            "target_index": evaluation.target_index,
            "weighted_cost_db": evaluation.weighted_cost_db,
            "worst_internal_acoustic_margin_db": robustness.worst_internal_acoustic_margin_db,
            "robustness": robustness,
        }));
    }
    candidate_rows.sort_by(|left, right| {
        let left_margin = left["worst_internal_acoustic_margin_db"]
            .as_f64()
            .unwrap_or(f64::NEG_INFINITY);
        let right_margin = right["worst_internal_acoustic_margin_db"]
            .as_f64()
            .unwrap_or(f64::NEG_INFINITY);
        let left_cost = left["weighted_cost_db"].as_f64().unwrap_or(f64::INFINITY);
        let right_cost = right["weighted_cost_db"].as_f64().unwrap_or(f64::INFINITY);
        right_margin
            .total_cmp(&left_margin)
            .then_with(|| left_cost.total_cmp(&right_cost))
    });
    let robust_best_candidate = candidate_rows.first().cloned().unwrap_or(Value::Null);
    Ok(json!({
        "note": "合成plant每位置/扬声器/频点独立乘性扰动，确定性随机；仅研究性压力测试，不是实测房间/麦克风误差，不是Dirac/生产认证",
        "amplitude_db": amplitude_db,
        "phase_deg": phase_deg,
        "nominal_guard_slack_db": nominal_guard_slack_db,
        "trials": total_trials,
        "trials_per_seed": trials,
        "seeds": seeds,
        "seed": seeds.first().copied().unwrap_or(seed),
        "resolved_artifact": resolved_summary,
        "reference_baseline_artifact": baseline_summary,
        "eligible_candidate_robustness": candidate_rows,
        "robust_best_candidate": robust_best_candidate,
    }))
}
