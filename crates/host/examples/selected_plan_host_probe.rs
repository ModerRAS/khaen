use khaen_core::plan::Plan;
use khaen_host::{admit, AdmissionLimits, EngineConfig, PlanGraph, Processor};
use serde_json::json;
use std::env;
use std::fs;

fn peak_index(values: &[f32]) -> Option<usize> {
    let mut best = (0usize, 0.0f32);
    for (i, v) in values.iter().enumerate() {
        if v.abs() > best.1 {
            best = (i, v.abs());
        }
    }
    (best.1 > 0.0).then_some(best.0)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = env::var("PLAN").map_err(|_| "PLAN env var required")?;
    let bytes = fs::read(&path)?;
    let plan = Plan::decode(&bytes).map_err(|e| format!("decode: {e}"))?;
    let admission = admit(&plan, &AdmissionLimits::default());
    let in_ch = plan
        .content
        .as_ref()
        .map(|c| c.in_channels as usize)
        .unwrap_or(1);
    let out_ch = plan
        .routing
        .as_ref()
        .map(|r| r.dac_channels as usize)
        .unwrap_or_else(|| plan.matrix.as_ref().map(|m| m.rows as usize).unwrap_or(1));
    let cfg = EngineConfig {
        block_frames: plan.block_size as usize,
        sample_rate: plan.sample_rate,
        input_channels: in_ch,
        output_channels: out_ch,
    };
    let mut graph = PlanGraph::compile(&plan, &cfg, &AdmissionLimits::default())
        .map_err(|e| format!("compile: {e}"))?;
    let reported = graph.estimated_latency_samples();
    let fold_peaks: Vec<_> = plan
        .content
        .as_ref()
        .map(|c| {
            c.folds
                .iter()
                .enumerate()
                .filter_map(|(idx, fold)| {
                    fold.filter
                        .as_ref()?
                        .taps
                        .as_slice()
                        .len()
                        .checked_sub(1)
                        .map(|_| {
                            json!({
                                "fold_index": idx, "src": fold.src, "dst": fold.dst,
                                "taps": fold.filter.as_ref().unwrap().taps.len(),
                                "peak_tap": peak_index(&fold.filter.as_ref().unwrap().taps),
                            })
                        })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let matrix_info = plan.matrix.as_ref().map(|m| json!({
        "rows": m.rows, "cols": m.cols, "decimation": m.decimation, "interpolation": m.interpolation,
        "taps": m.taps, "main_peak_flat_index": peak_index(&m.coeffs),
        "bands": m.bands.iter().map(|b| json!({
            "decimation": b.decimation, "interpolation": b.interpolation, "taps": b.taps,
            "peak_flat_index": peak_index(&b.coeffs),
        })).collect::<Vec<_>>(),
    }));
    let frames = env::var("FRAMES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(32768usize);
    let mut results = Vec::new();
    for input_channel in 0..in_ch {
        let mut x = vec![0.0f32; frames * in_ch];
        x[input_channel] = 1.0;
        let mut y = vec![0.0f32; frames * out_ch];
        graph.process(&x, &mut y);
        let mut peaks = Vec::new();
        for out in 0..out_ch {
            let mut peak_idx = 0usize;
            let mut peak_abs = 0.0f32;
            for n in 0..frames {
                let v = y[n * out_ch + out].abs();
                if v > peak_abs {
                    peak_abs = v;
                    peak_idx = n;
                }
            }
            if peak_abs > 1e-7 {
                peaks.push(json!({"out": out, "peak_idx": peak_idx, "peak_abs": peak_abs}));
            }
        }
        results.push(json!({"in": input_channel, "peaks": peaks}));
    }
    let report = json!({
        "plan": path, "plan_block_size": plan.block_size, "plan_sample_rate": plan.sample_rate,
        "admission_accepted": admission.accepted, "admission_summary": admission.summary(),
        "reported_latency_samples": reported, "estimated_latency_samples": reported,
        "frames": frames, "in_channels": in_ch, "out_channels": out_ch,
        "fold_filters": fold_peaks, "matrix": matrix_info, "results": results
    });
    fs::write(env::var("OUT")?, serde_json::to_string_pretty(&report)?)?;
    println!(
        "admission accepted={} summary={}",
        admission.accepted,
        admission.summary()
    );
    println!("reported_latency={reported} in={in_ch} out={out_ch}");
    println!("fold_filters={fold_peaks:?}");
    println!("matrix={matrix_info:?}");
    for r in results {
        println!("{r}");
    }
    Ok(())
}
