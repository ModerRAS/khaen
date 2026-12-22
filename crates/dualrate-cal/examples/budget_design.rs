//! 预算耦合设计的可运行离线入口（合成单参考位夹具；不是实测或生产部署）。
//!
//! 用法（仓库根）：
//!   cargo run -p khaen-dualrate-cal --release --example budget_design -- \
//!     --out <目录> --total-delay-ms 200 --other-stages-ms 20 [--diagnostics-json <文件>] [--joint-rounds 1]
//!     [--taps 1024,4096] [--delay-fractions 0.5] [--phase-fractions 1.0,0.5]
//!     [`--diagnostics-json` 单独写JSON诊断；即使质量门拒绝也不会写 plan/filters。]
//!
//! 产出一份 ABI v3 分频支路 FIR 方案、滤波包、JSON 诊断。总预算包含调用方给出的
//! other_stages_ms，但该值不会被本工具自动推算；支持退让/压力重分配与跨阶段联合未启用。

use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use khaen_dualrate_cal::budget_pipeline::calibrate_with_hf_delay_budget;
use khaen_dualrate_cal::crossover::Crossover;
use khaen_dualrate_cal::export::{
    build_filter_package, build_plan, write_filter_package, write_plan, PlanExportOptions,
};
use khaen_dualrate_cal::hf_mixed_phase::{HfMixedPhaseBudgetMode, HfMixedPhaseOptions};
use khaen_dualrate_cal::joint::JointOptions;
use khaen_dualrate_cal::metrics::BandMetrics;
use khaen_dualrate_cal::sim::{synthetic_plants, synthetic_target, SimSpec};
use khaen_dualrate_cal::{DualRateConfig, Weights};
use serde_json::json;

const USAGE: &str = "用法: budget_design --out <目录> --total-delay-ms <ms> --other-stages-ms <ms> [--diagnostics-json <文件>] [--joint-rounds N] [--taps a,b] [--delay-fractions f,g] [--phase-fractions f,g]";

fn csv<T: std::str::FromStr>(raw: &str, name: &str) -> Result<Vec<T>> {
    let parsed: std::result::Result<Vec<T>, _> = raw.split(',').map(|s| s.trim().parse()).collect();
    parsed.map_err(|_| anyhow::anyhow!("{name} 不是合法逗号分隔数值: {raw}"))
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut out = PathBuf::from("dualrate-budget-out");
    let mut diagnostics_json: Option<PathBuf> = None;
    let mut total_delay_ms: Option<f64> = None;
    let mut other_stages_ms: Option<f64> = None;
    let mut joint_rounds: Option<usize> = None;
    let mut taps = Vec::new();
    let mut delay_fractions = Vec::new();
    let mut phase_fractions = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        if flag == "--help" {
            println!("{USAGE}");
            return Ok(());
        }
        let value = args
            .get(i + 1)
            .with_context(|| format!("{flag} 缺少值；{USAGE}"))?;
        match flag {
            "--out" => out = PathBuf::from(value),
            "--total-delay-ms" => {
                total_delay_ms = Some(value.parse().context("总预算不是有限 ms 数值")?)
            }
            "--other-stages-ms" => {
                other_stages_ms = Some(value.parse().context("其他阶段延迟不是有限 ms 数值")?)
            }
            "--joint-rounds" => {
                joint_rounds = Some(value.parse().context("joint-rounds 必须是正整数")?)
            }
            "--taps" => taps = csv(value, "taps")?,
            "--delay-fractions" => delay_fractions = csv(value, "delay-fractions")?,
            "--phase-fractions" => phase_fractions = csv(value, "phase-fractions")?,
            "--diagnostics-json" => diagnostics_json = Some(PathBuf::from(value)),
            _ => bail!("未知参数 {flag}；{USAGE}"),
        }
        i += 2;
    }
    let total = total_delay_ms.context(format!("缺少 --total-delay-ms；{USAGE}"))?;
    let other = other_stages_ms.context(format!(
        "缺少 --other-stages-ms（其他数字阶段延迟，不默认 0）；{USAGE}"
    ))?;
    let cfg = DualRateConfig::default();
    let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
    let (plants, _) =
        synthetic_plants(&cfg, &SimSpec::default()).context("生成合成测量夹具失败")?;
    let target = synthetic_target(&cfg);
    let weights = Weights::default_for(&cfg);
    let mut joint = JointOptions::from_config(&cfg);
    if let Some(n) = joint_rounds {
        if n == 0 {
            bail!("--joint-rounds 必须 >= 1");
        }
        joint.joint_rounds = n;
    }
    let mut mode = HfMixedPhaseBudgetMode::new(total, Some(other));
    if !taps.is_empty() {
        mode.taps_candidates = taps;
    }
    if !delay_fractions.is_empty() {
        mode.delay_fractions = delay_fractions;
    }
    if !phase_fractions.is_empty() {
        mode.phase_budget_fractions = phase_fractions;
    }
    let hf = HfMixedPhaseOptions {
        target_delay_samples: None,
        budget: Some(mode),
        ..HfMixedPhaseOptions::default()
    };
    let outcome =
        calibrate_with_hf_delay_budget(&plants, &cfg, &xover, &target, &weights, &joint, &hf)
            .context("预算耦合设计失败（不会回退到旧固定档/仅替换结果）")?;
    let quality_gate = check_export_quality(&outcome.system_metrics);
    let gate_passed = quality_gate.is_ok();
    if let Some(path) = &diagnostics_json {
        let diagnostic = json!({
            "schema": "khaen-budget-design-diagnostics/v1",
            "evidence_kind": "synthetic_single_reference_demo_not_measured",
            "total_delay_budget_ms": total,
            "other_stages_delay_ms": other,
            "quality_gate_passed": gate_passed,
            "quality_gate_note": "internal conservative export gate, not a Dirac qualification",
            "quality_gate_error": quality_gate.as_ref().err().map(|e| format!("{e:#}")),
            "target_delay_samples": outcome.config.target_delay,
            "coupling": outcome.coupling,
            "hf_budget_report": outcome.budget_report,
            "system_metrics": outcome.system_metrics,
            "limitations": [
                "single-reference synthetic fixture, not real-room/multipoint validation",
                "other_stages_delay_ms is caller input; full-chain digital latency accounting is not automatic",
                "block-coordinate descent over discrete candidates, not global optimum or Dirac qualification",
                "support withdrawal/pressure redistribution is not enabled in this CLI",
            ],
        });
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("无法创建诊断目录 {}", parent.display()))?;
        }
        std::fs::write(path, serde_json::to_string_pretty(&diagnostic)?)
            .with_context(|| format!("无法写诊断JSON {}", path.display()))?;
    }
    quality_gate?;
    std::fs::create_dir_all(&out).with_context(|| format!("无法创建输出目录 {}", out.display()))?;
    let plan = build_plan(
        &outcome.config,
        &xover,
        &outcome.joint.lf,
        &outcome.joint.hf,
        &PlanExportOptions::default(),
    )
    .context("构建 ABI v3 方案失败")?;
    let plan_path = out.join("plan.bin");
    let plan_bytes = write_plan(&plan_path, &plan).context("写 ABI v3 方案失败")?;
    let pkg = build_filter_package(
        &outcome.config,
        &xover,
        &outcome.joint.lf,
        &outcome.joint.hf,
        &target,
        &weights,
        vec![
            "synthetic budget coupling demo; not a measurement or deployment approval".to_string(),
        ],
    )?;
    write_filter_package(&out.join("filters.json"), &pkg).context("写滤波包失败")?;
    let selected = outcome
        .hf
        .budget
        .as_ref()
        .context("预算设计成功但缺少预算明细")?
        .selected
        .system_target_delay_samples;
    let report = json!({
        "schema": "khaen-budget-calibration-demo/v1",
        "evidence_kind": "synthetic_single_reference_demo_not_measured",
        "total_delay_budget_ms": total,
        "other_stages_delay_ms": other,
        "target_delay_samples": outcome.config.target_delay,
        "target_delay_ms": outcome.config.target_delay as f64 * 1000.0 / cfg.fs,
        "selected_budget_delay_samples": selected,
        "coupling": {
            "max_outer_rounds": outcome.coupling.max_outer_rounds,
            "outer_rounds": outcome.coupling.outer_rounds,
            "converged": outcome.coupling.converged,
            "delay_history_samples": outcome.coupling.delay_history_samples,
            "hf_targets_from_lf": outcome.coupling.hf_targets_from_lf,
            "evaluated_combinations": outcome.coupling.evaluated_combinations,
            "accepted_refinements": outcome.coupling.accepted_refinements,
            "objective_history": outcome.coupling.objective_history,
            "note": outcome.coupling.note,
        },
        "hf_budget_report": outcome.budget_report,
        "system_metrics": outcome.system_metrics,
        "plan": { "path": "plan.bin", "bytes": plan_bytes, "abi_version": 3, "post_fir": false },
        "limitations": [
            "single-reference synthetic fixture, not real-room/multipoint validation",
            "other_stages_delay_ms is caller input; full-chain digital latency accounting is not automatic",
            "block-coordinate descent over discrete candidates, not global optimum or Dirac qualification",
            "support withdrawal/pressure redistribution is not enabled in this CLI",
        ],
    });
    std::fs::write(
        out.join("result.json"),
        serde_json::to_string_pretty(&report)?,
    )?;
    println!("合成夹具（非实测）：总预算 {total} ms，其他阶段输入 {other} ms；D_sys={} samples，耦合 {} 轮，评估 {} 组合，接受改进 {} 次", outcome.config.target_delay, outcome.coupling.outer_rounds, outcome.coupling.evaluated_combinations, outcome.coupling.accepted_refinements);
    println!("J 历史：{:?}", outcome.coupling.objective_history);
    println!("已写 {}、result.json、filters.json", plan_path.display());
    Ok(())
}

/// 保守导出闸门：只阻止明显不可用的系统级响应被写成可应用方案，绝不是 Dirac 合格线。
fn check_export_quality(metrics: &[BandMetrics]) -> Result<()> {
    const MAX_BAND_RMS_COMPLEX_DB: f64 = -6.0;
    const MAX_BAND_MEAN_MAG_DB: f64 = 1.0;
    if metrics.is_empty() {
        bail!("系统级指标为空，不能导出方案");
    }
    for m in metrics {
        if !m.rms_complex_err_db.is_finite()
            || !m.avg_mag_dev_mean_db.is_finite()
            || !m.mag_mean_abs_dev_db.is_finite()
            || !m.phase_rms_err_deg.is_finite()
        {
            bail!("系统级指标 {} 非有限，不能导出方案", m.name);
        }
        if m.rms_complex_err_db > MAX_BAND_RMS_COMPLEX_DB
            || m.avg_mag_dev_mean_db > MAX_BAND_MEAN_MAG_DB
            || m.mag_mean_abs_dev_db > MAX_BAND_MEAN_MAG_DB
        {
            bail!(
                "系统级质量门未通过（内部保守导出闸门，不是 Dirac 合格线）：{} 复误差RMS {:.2} dB（要求≤{:.1}）、平均幅度偏差 {:.2} dB / 平均绝对偏差 {:.2} dB（要求≤{:.1}）、相位RMS {:.1}°；拒绝写出 plan/filters",
                m.name, m.rms_complex_err_db, MAX_BAND_RMS_COMPLEX_DB, m.avg_mag_dev_mean_db, m.mag_mean_abs_dev_db, MAX_BAND_MEAN_MAG_DB, m.phase_rms_err_deg
            );
        }
    }
    Ok(())
}
