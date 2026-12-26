use khaen_core::plan::Plan;
use khaen_host::{measure_exported_plan_electrical_latency, ElectricalLatencyOptions};
use serde_json::json;
use std::{env, fs};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = env::var("PLAN").map_err(|_| "PLAN env var required")?;
    let bytes = fs::read(&path)?;
    let plan = Plan::decode(&bytes).map_err(|e| format!("decode: {e}"))?;
    let frames = env::var("FRAMES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(32_768);
    let max_delay = env::var("MAX_DELAY").ok().and_then(|v| v.parse().ok());
    let mut admission_limits = khaen_host::AdmissionLimits::default();
    if let Some(v) = env::var("MAX_LATENCY").ok().and_then(|v| v.parse().ok()) {
        admission_limits.max_latency_samples = v;
    }
    let auto_expand_impulse_frames = env::var("AUTO_EXPAND")
        .map(|v| !matches!(v.as_str(), "0" | "false" | "FALSE"))
        .unwrap_or(true);
    let options = ElectricalLatencyOptions {
        impulse_frames: frames,
        magnitude_floor: 1e-7,
        max_delay_samples: max_delay,
        admission_limits,
        auto_expand_impulse_frames,
    };
    let report = measure_exported_plan_electrical_latency(&plan, &options)
        .map_err(|e| format!("electrical latency: {e}"))?;
    let report_json = serde_json::to_value(&report)?;
    println!(
        "{}",
        serde_json::to_string(&json!({
            "schema": "khaen-plan-electrical-latency/v1",
            "plan_bytes": bytes.len(),
            "stage_count": plan.stage_count(),
            "post_fir_present": plan.post_fir.is_some(),
            "electrical": report_json,
        }))?
    );
    if !report.passed_budget {
        return Err(format!(
            "electrical latency budget/estimate violations: {:?}",
            report.violations
        )
        .into());
    }
    Ok(())
}
