//! T311c：/api/aes67/input-buffers（恒 200）+ PUT /api/aes67/input 的缓冲设置回执。
//!
//! 真 TCP + 真 axum 路由（support::spawn_*），只注入 rt-host 状态文件路径，不 mock 数据：
//! 能拿到就逐流给出真值，拿不到一律 null + 具体原因（不填 0、不编数值）。

mod support;

use serde_json::{json, Value};
use support::{spawn_at_with_rt_status_file, TempStateDir};

/// rt-host 状态文件夹具：两路流，一路 adaptive（带 probe + 两次调整），一路 fixed。
const STATUS_FILE: &str = r#"{
    "schema": "khaen-rt-status/v1",
    "input_mode": "aes67",
    "input_buffers": [
        {
            "stream_id": "239.69.16.150:5004",
            "mode": "adaptive",
            "mode_source": "config",
            "target_ms": 4.0,
            "latency_frames": 192,
            "starting": false,
            "probe": {"min_ms": -0.25, "max_ms": 0.75, "samples": 120},
            "probe_reason": null,
            "alignment": null,
            "alignment_reason": "PTP is NOT_WIRED in this build",
            "adjustments": [
                {"before_frames": 192, "after_frames": 448, "reason": "raise",
                 "cause": "underrun_raise", "deficit_frames": 384, "floor_frames": 448,
                 "at_ns": 1000}
            ],
            "adjustments_count": 1,
            "adjustments_reason": null,
            "counters": {
                "underruns": 1,
                "underruns_after_decrease": 0,
                "not_due": null,
                "not_due_reason": "no not-due status on this path",
                "skips": null,
                "skips_reason": "no skipped setpoint on this path"
            }
        },
        {
            "stream_id": "239.69.16.151:5004",
            "mode": "fixed",
            "mode_source": "default",
            "target_ms": 4.0,
            "latency_frames": 192,
            "starting": false,
            "probe": null,
            "probe_reason": "no probe window yet",
            "alignment": null,
            "alignment_reason": "PTP is NOT_WIRED in this build",
            "adjustments": [],
            "adjustments_count": 0,
            "counters": {"underruns": 0}
        }
    ]
}"#;

async fn write_status(dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("rt-host-status.json");
    std::fs::write(&path, STATUS_FILE).expect("write rt-host status file");
    path
}

#[tokio::test]
async fn input_buffers_endpoint_reports_per_stream_live_state() {
    let state_dir = TempStateDir::new("input-buffers-ok");
    let status = write_status(state_dir.path()).await;
    let mut server = spawn_at_with_rt_status_file(state_dir.path(), status).await;
    server.sign_in().await;

    let response = support::request(&server, "GET", "/api/aes67/input-buffers").await;
    assert_eq!(
        response.status,
        200,
        "GET must always answer 200: {}",
        response.body_text()
    );
    let body = response.json();
    assert_eq!(body["schema"], json!("khaen-aes67-input-buffers/v1"));
    assert_eq!(body["available"], json!(true));
    assert_eq!(body["input_mode"], json!("aes67"));
    assert!(body["stale_after_ms"].as_u64().is_some());
    assert!(body["status_age_ms"].as_u64().is_some(), "age 必须是真实值");
    let streams = body["streams"].as_array().expect("streams");
    assert_eq!(streams.len(), 2);
    assert_eq!(streams[0]["mode"], json!("adaptive"));
    assert_eq!(streams[0]["target_ms"], json!(4.0));
    assert_eq!(streams[0]["latency_frames"], json!(192));
    assert_eq!(streams[0]["probe"]["samples"], json!(120));
    assert_eq!(streams[0]["adjustments_count"], json!(1));
    assert_eq!(streams[0]["adjustments"][0]["reason"], json!("raise"));
    // T311d：三列「为什么调」由 rt-host 落盘，daemon 原样透传（不从 reason 反推）。
    assert_eq!(
        streams[0]["adjustments"][0]["cause"],
        json!("underrun_raise")
    );
    assert!(streams[0]["adjustments"][0]["cause_reason"].is_null());
    assert_eq!(streams[0]["adjustments"][0]["deficit_frames"], json!(384));
    assert!(streams[0]["adjustments"][0]["deficit_frames_reason"].is_null());
    assert_eq!(streams[0]["adjustments"][0]["floor_frames"], json!(448));
    assert!(streams[0]["adjustments"][0]["floor_frames_reason"].is_null());
    assert_eq!(streams[0]["counters"]["underruns"], json!(1));
    assert_eq!(streams[1]["mode"], json!("fixed"));
    assert_eq!(streams[1]["adjustments"], json!([]));
    // 交接用样例：真实响应逐字段打印（cargo test -- --nocapture 可见，字段名/类型即契约）。
    println!(
        "input-buffers sample: {}",
        serde_json::to_string_pretty(&streams[0]).expect("json")
    );
}

#[tokio::test]
async fn input_buffers_endpoint_without_status_file_is_null_with_reason() {
    let state_dir = TempStateDir::new("input-buffers-missing");
    // 不写状态文件：daemon 必须如实说"取不到"，不能冒充空流表。
    let mut server = spawn_at_with_rt_status_file(
        state_dir.path(),
        state_dir.path().join("rt-host-status.json"),
    )
    .await;
    server.sign_in().await;

    let response = support::request(&server, "GET", "/api/aes67/input-buffers").await;
    assert_eq!(response.status, 200);
    let body = response.json();
    assert_eq!(body["available"], json!(false));
    assert_eq!(body["streams"], json!([]));
    assert_eq!(body["status_age_ms"], Value::Null);
    let reason = body["reason"].as_str().expect("reason");
    assert!(reason.contains("not available"), "reason: {reason}");
}

#[tokio::test]
async fn put_input_reports_buffer_mode_and_restart_requirement() {
    let state_dir = TempStateDir::new("input-buffers-put");
    let status = write_status(state_dir.path()).await;
    let mut server = spawn_at_with_rt_status_file(state_dir.path(), status).await;
    server.sign_in().await;

    let payload = json!({
        "config": {
            "schema": "khaen-aes67-input/v1",
            "streams": [
                {"group": "239.69.16.150", "port": 5004, "payload_type": 96, "channels": 2,
                 "map": [0, 1], "mode": "adaptive", "latency_ms": 8.0}
            ]
        },
        "apply": false
    });
    let response =
        support::request_json(&server, "PUT", "/api/aes67/input", &payload.to_string()).await;
    assert_eq!(
        response.status,
        200,
        "PUT must save: {}",
        response.body_text()
    );
    let body = response.json();
    assert_eq!(body["saved"], json!(true));
    assert_eq!(body["applied"], json!(false));
    let buffers = &body["buffers"];
    assert_eq!(buffers["applies_at"], json!("rt-host restart"));
    assert_eq!(
        buffers["restart_required"],
        json!(true),
        "文件变了但数据面没重启：必须说还要重启"
    );
    assert!(buffers["reason"]
        .as_str()
        .is_some_and(|reason| reason.contains("startup")));
    assert_eq!(buffers["streams"][0]["mode"], json!("adaptive"));
    assert_eq!(buffers["streams"][0]["mode_source"], json!("config"));
    assert_eq!(buffers["streams"][0]["latency_ms"], json!(8.0));
    // 上一份设置文件不存在时 changed 只能是 null（不猜"改了什么"）。
    assert_eq!(buffers["streams"][0]["changed"]["mode"], Value::Null);

    // 第二次同一份设置：changed=false，因此这次保存不需要重启。
    let again =
        support::request_json(&server, "PUT", "/api/aes67/input", &payload.to_string()).await;
    assert_eq!(again.status, 200);
    let again_body = again.json();
    assert_eq!(again_body["changed"], json!(false));
    assert_eq!(again_body["buffers"]["restart_required"], json!(false));
    assert!(again_body["buffers"]["reason"].is_null());
    // 这次上一份设置文件存在，逐字段 changed 可以是确定值（都是 false）。
    assert_eq!(
        again_body["buffers"]["streams"][0]["changed"]["mode"],
        json!(false)
    );
    assert_eq!(
        again_body["buffers"]["streams"][0]["changed"]["latency_ms"],
        json!(false)
    );
    // 交接用样例：PUT 回执的 buffers 加法块（真实响应；cargo test -- --nocapture 可见）。
    println!(
        "put buffers sample: {}",
        serde_json::to_string_pretty(&body["buffers"]).expect("json")
    );
}

#[tokio::test]
async fn put_input_rejects_unknown_buffer_mode_with_a_readable_error() {
    let state_dir = TempStateDir::new("input-buffers-bad");
    let status = write_status(state_dir.path()).await;
    let mut server = spawn_at_with_rt_status_file(state_dir.path(), status).await;
    server.sign_in().await;

    let payload = json!({
        "config": {
            "schema": "khaen-aes67-input/v1",
            "streams": [
                {"group": "239.69.16.150", "port": 5004, "payload_type": 96, "channels": 2,
                 "map": [0, 1], "mode": "bogus"}
            ]
        }
    });
    let response =
        support::request_json(&server, "PUT", "/api/aes67/input", &payload.to_string()).await;
    assert_eq!(
        response.status,
        400,
        "未知 mode 必须 400: {}",
        response.body_text()
    );
    let body = response.json();
    assert_eq!(body["error"]["code"], json!("bad_request"));
    let message = body["error"]["message"].as_str().expect("message");
    assert!(
        message.contains("mode") && message.contains("fixed"),
        "错误必须点名字段与合法取值: {message}"
    );
    // 越界 latency_ms 同理（同一份 host 校验，不静默 clamp）。
    let too_large = json!({
        "config": {
            "schema": "khaen-aes67-input/v1",
            "streams": [
                {"group": "239.69.16.150", "port": 5004, "payload_type": 96, "channels": 2,
                 "map": [0, 1], "mode": "adaptive", "latency_ms": 60.0}
            ]
        }
    });
    let response =
        support::request_json(&server, "PUT", "/api/aes67/input", &too_large.to_string()).await;
    assert_eq!(response.status, 400, "latency_ms 越界必须 400");
    let message = response.json()["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        message.contains("latency_ms") && message.contains("50"),
        "错误必须点名字段与范围: {message}"
    );
}
