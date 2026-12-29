//! M1-07：最终合并图在写盘/prepare 前的预算、模型设置、采样率与引擎硬上限复核。
//!
//! 离线纯逻辑测试：用真实 `Model` / `Runtime` 与真实产物转换+编译+admission，
//! 不碰设备、不出声、不启动 HTTP 服务。

use serde_json::{json, Value};

use khaen_daemon::calibration::model_artifact::{
    artifact_from_solution, check_final_merge, record_solve_plan_identity, ArtifactContext,
};
use khaen_daemon::calibration::solve_job::{JOB_KIND_CALIBRATION_SOLVE, SOLUTION_SCHEMA};
use khaen_daemon::model::calibration::{live_config_fingerprint, CalibrationArtifact};
use khaen_daemon::model::{Model, Runtime, StreamInfo};
use khaen_host::admission::AdmissionLimits;

const RATE: u32 = 48_000;

fn model() -> Model {
    let value = json!({
        "schema": "khaen-model/v1",
        "version": 3,
        "dac_channels": 8,
        "content_id_scheme": "stable-v2",
        "content_channels": [
            { "id": "s:bus/0", "label": "L", "stream_id": "bus", "channel_in_stream": 0 },
            { "id": "s:bus/1", "label": "R", "stream_id": "bus", "channel_in_stream": 1 },
            { "id": "s:bus/2", "label": "C", "stream_id": "bus", "channel_in_stream": 2 },
            { "id": "s:bus/3", "label": "LFE", "stream_id": "bus", "channel_in_stream": 3 }
        ],
        "channels": [
            {
                "id": "motu:0", "sink_id": "motu", "index": 0, "role": "L", "name": "front-left",
                "design": { "hpf_hz": 80.0, "hpf_type": "LR4", "lpf_hz": 0.0, "lpf_type": "LR4" }
            },
            {
                "id": "motu:7", "sink_id": "motu", "index": 7, "role": "Sub", "name": "sub",
                "design": { "hpf_hz": 0.0, "hpf_type": "LR4", "lpf_hz": 120.0, "lpf_type": "LR4" }
            }
        ],
        "cells": [
            { "in_channel": "s:bus/0", "out_channel": "motu:0", "gain_db": 0.0, "connected": true },
            { "in_channel": "s:bus/0", "out_channel": "motu:7", "gain_db": -6.0, "connected": true },
            { "in_channel": "s:bus/3", "out_channel": "motu:0", "gain_db": 0.0, "connected": true },
            { "in_channel": "s:bus/3", "out_channel": "motu:7", "gain_db": 0.0, "connected": true }
        ]
    });
    let mut model: Model = serde_json::from_value(value).expect("model fixture");
    model.normalize();
    model
}

fn runtime() -> Runtime {
    Runtime {
        block_frames: 128,
        sample_rate: RATE,
        input_channels: 4,
        dac_channels: 8,
        streams: vec![StreamInfo {
            id: "bus".to_string(),
            group: "239.69.69.1".to_string(),
            port: 5004,
            payload_type: 96,
            channels: 4,
            map: vec![0, 1, 2, 3],
        }],
        source: "test",
        aes67_channels: Some(4),
        input_mode: Some("aes67".to_string()),
    }
}

/// 一条已知稳定的 RBJ 双二阶段（与既有夹具一致）。
fn band() -> Value {
    json!({
        "type": "peaking",
        "freq_hz": 63.0,
        "q": 8.0,
        "gain_db": -4.5,
        "b": [0.5, -0.5, 0.25],
        "a": [1.0, -0.5, 0.25],
    })
}

fn artifact_bytes(model: &Model, bands: Vec<Value>, sample_rate: u32) -> Vec<u8> {
    let solution = json!({
        "schema": SOLUTION_SCHEMA,
        "kind": JOB_KIND_CALIBRATION_SOLVE,
        "project": "default",
        "verdict": { "status": "PREDICTED_ONLY", "applied": false },
        "channels": [{
            "dac": 0,
            "name": "FRONT-L",
            "group": "subs",
            "curve": Value::Null,
            "peq": { "band_count": bands.len(), "bands": bands },
            "fit": Value::Null,
        }],
        "plan": {
            "path": "plan/plan.bin",
            "sample_rate_hz": sample_rate,
            "block_size": 128,
            "channels": 8,
        },
        "notes": [],
    })
    .to_string()
    .into_bytes();
    let context = ArtifactContext {
        config_fingerprint: live_config_fingerprint(model),
        sample_rate,
        lanes: 8,
        session_id: "cal-final-budget".to_string(),
    };
    artifact_from_solution(&solution, &context, None)
        .expect("solution converts to an artifact")
        .bytes
}

fn parsed(model: &Model, bands: Vec<Value>, sample_rate: u32) -> CalibrationArtifact {
    let bytes = artifact_bytes(model, bands, sample_rate);
    CalibrationArtifact::parse(&bytes).expect("artifact parses")
}

#[test]
fn final_graph_within_budget_and_hard_limits_passes_with_actual_identity() {
    let model = model();
    let runtime = runtime();
    let artifact = parsed(&model, vec![band()], RATE);

    let checked = check_final_merge(&model, &runtime, &artifact, None, None, None)
        .expect("a valid final merged graph passes the final check");
    assert_eq!(checked.sample_rate, RATE);
    assert_eq!(
        checked.budget_samples,
        AdmissionLimits::default().max_latency_samples,
        "without a user budget the host hard limit applies"
    );
    assert_eq!(checked.graph_id.len(), 64, "a real compiled ABI graph id");
    assert!(checked.graph_id.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(checked.plan_sha256.len(), 64, "final compiled plan digest");
    assert!(checked.plan_sha256.chars().all(|c| c.is_ascii_hexdigit()));
    assert!(
        checked.latency_samples <= checked.budget_samples,
        "latency {} must fit budget {}",
        checked.latency_samples,
        checked.budget_samples
    );
}

#[test]
fn final_graph_over_the_user_latency_budget_is_rejected() {
    let mut model = model();
    // 1.0 ms user delay on lane 0 = 48 samples, which already exceeds the 0.1 ms budget
    // (0.1 ms at 48 kHz floors to 4 samples).
    model.channels[0].hot.delay_ms = 1.0;
    model.total_latency_budget_ms = Some(0.1);
    let runtime = runtime();
    let artifact = parsed(&model, vec![band()], RATE);

    let error = check_final_merge(&model, &runtime, &artifact, None, None, None)
        .expect_err("the final graph must respect the user's total latency budget");
    assert_eq!(error.status().as_u16(), 422, "{error:?}");
    assert!(
        matches!(
            error.code(),
            "final_graph_compile_rejected" | "final_graph_budget_rejected"
        ),
        "unexpected code {}: {error:?}",
        error.code()
    );
    let message = error.message().to_string();
    assert!(
        message.contains("budget")
            || message.contains("total_latency")
            || message.contains("latency"),
        "{message}"
    );
}

#[test]
fn final_graph_over_the_engine_admission_hard_limit_is_rejected() {
    let model = model();
    let runtime = runtime();
    // 65 bands stays under the plan-encode/compile u16 section limit, but exceeds the engine
    // admission hard limit of 64 protection biquads per lane (plus the DC blocker).
    let artifact = parsed(&model, vec![band(); 65], RATE);

    let error = check_final_merge(&model, &runtime, &artifact, None, None, None)
        .expect_err("the engine admission hard limit must reject the final merged graph");
    assert_eq!(error.status().as_u16(), 409, "{error:?}");
    assert_eq!(error.code(), "final_graph_over_hard_limit", "{error:?}");
    let message = error.message().to_string();
    assert!(
        message.contains("admission") || message.contains("protection"),
        "{message}"
    );
}

#[test]
fn final_graph_with_a_mismatched_sample_rate_is_rejected() {
    let model = model();
    let runtime = runtime();
    // The artifact was computed at 44.1 kHz while the actual runtime runs at 48 kHz.
    let artifact = parsed(&model, vec![band()], 44_100);

    let error = check_final_merge(&model, &runtime, &artifact, None, None, None)
        .expect_err("a 44.1 kHz artifact must never be compiled into a 48 kHz final graph");
    assert_eq!(error.status().as_u16(), 409, "{error:?}");
    assert_eq!(
        error.code(),
        "calibration_sample_rate_mismatch",
        "{error:?}"
    );
    assert!(error.message().contains("44100"), "{error:?}");
    assert!(error.message().contains("48000"), "{error:?}");
}

#[test]
fn solve_plan_digest_and_final_graph_id_are_recorded_as_distinct_identities() {
    let raw_plan_sha256 = "1".repeat(64);
    let solve_plan_graph_id = "graph-solved-fixture";
    let final_graph_id = "2".repeat(64);
    let mut response = json!({
        "ok": true,
        "graph_id": final_graph_id,
        "source": { "kind": "solve_job", "job_id": "job-0001" },
    });

    record_solve_plan_identity(&mut response, &raw_plan_sha256, solve_plan_graph_id);

    assert_eq!(response["graph_id"], json!(final_graph_id));
    assert_eq!(response["raw_plan_sha256"], json!(raw_plan_sha256));
    assert_eq!(response["solve_plan_graph_id"], json!(solve_plan_graph_id));
    assert_eq!(
        response["source"]["raw_plan_sha256"],
        json!(raw_plan_sha256)
    );
    assert_eq!(
        response["source"]["solve_plan_graph_id"],
        json!(solve_plan_graph_id)
    );
    assert_eq!(response["source"]["final_graph_id"], json!(final_graph_id));
    assert_ne!(
        response["raw_plan_sha256"], response["graph_id"],
        "the solve plan digest must not be mistaken for the final graph id"
    );
}

/// M1-07：最终合并除了当前模型预算，还必须服从绑定求解请求的显式总延迟预算。
/// 同一条 1 ms 热通路延迟：无求解预算时可通过；请求只给 0.1 ms 时必须拒绝。
#[test]
fn final_merge_honours_the_explicit_solve_request_budget() {
    let runtime = runtime();
    let mut with_hot_delay = model();
    with_hot_delay.channels[0].hot.delay_ms = 1.0;
    with_hot_delay.total_latency_budget_ms = None;
    let artifact = parsed(&with_hot_delay, vec![band()], RATE);

    let unbounded = check_final_merge(&with_hot_delay, &runtime, &artifact, None, None, None)
        .expect("model has no explicit budget and engine hard limits permit 1 ms");
    assert_eq!(unbounded.budget_ms, None);
    assert_eq!(unbounded.budget_source, "hard_limit");

    let error = check_final_merge(&with_hot_delay, &runtime, &artifact, None, None, Some(0.1))
        .expect_err("explicit 0.1 ms solve budget must constrain the final merged graph");
    assert!(
        matches!(
            error.code(),
            "final_graph_compile_rejected"
                | "final_graph_budget_rejected"
                | "final_graph_over_hard_limit"
        ),
        "unexpected final budget rejection: {:?}",
        error
    );
    let message = error.message().to_string();
    assert!(
        message.contains("budget")
            || message.contains("latency")
            || message.contains("total_latency"),
        "{message}"
    );
}
