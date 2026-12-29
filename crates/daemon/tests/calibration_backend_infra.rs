//! 校准后端基础设施 HTTP 集成测试：布局写/读/重载与 MA1 真实标定链（真实 TCP + 状态目录）。

mod support;

use std::fs;

use serde_json::{json, Value};

use support::{request, request_bytes, request_json, TestServer};

const POSITIONS: &str = "/api/calibration/measurement/positions";

fn err_code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or("")
}

fn ma1_file() -> Vec<u8> {
    concat!(
        "\"Frequency in Hz\" \"Frequency response in dB relative to 31.3 mV/Pa\"\n",
        "9.84 1.45\n",
        "1000 0.0\n",
        "10000 -1.25\n"
    )
    .as_bytes()
    .to_vec()
}

async fn layout_roundtrip_and_restart(state_dir: &std::path::Path) {
    fs::create_dir_all(state_dir.join("projects/demo")).expect("create project dir");
    let server = support::spawn_at(state_dir).await;
    let server = {
        let mut server = server;
        server.sign_in().await;
        server
    };
    // 尚无 measurement.json：只保存布局也应能读取（不 404）。
    let put = request_json(
        &server,
        "PUT",
        &format!("{POSITIONS}?project=demo"),
        &json!({
            "schema": "khaen-measurement-layout/v1",
            "positions": [{"position_id": "MLP", "label": "Main listening position"}]
        })
        .to_string(),
    )
    .await;
    assert_eq!(put.status, 200, "{}", put.body_text());
    let body = put.json();
    assert_eq!(body["layout"]["layout_id"], json!("single"));
    assert_eq!(body["layout"]["positions"][0]["role"], json!("design"));
    assert_eq!(body["layout"]["positions"][0]["weight"], json!(1.0));

    let get = request(&server, "GET", &format!("{POSITIONS}?project=demo")).await;
    assert_eq!(get.status, 200, "{}", get.body_text());
    let body = get.json();
    assert_eq!(body["mode"], json!("none"));
    assert_eq!(body["positions"], json!([]));
    assert_eq!(body["layout"]["layout_id"], json!("single"));

    // 同一物理点冒充 validation：400，且磁盘上的旧布局不被破坏。
    let bad = request_json(
        &server,
        "PUT",
        &format!("{POSITIONS}?project=demo"),
        &json!({
            "schema": "khaen-measurement-layout/v1",
            "positions": [
                {"position_id": "D1", "label": "Seat", "role": "design", "physical_point_id": "seat-a"},
                {"position_id": "V1", "label": "Seat retake", "role": "validation", "physical_point_id": "seat-a"}
            ]
        })
        .to_string(),
    )
    .await;
    assert_eq!(bad.status, 400, "{}", bad.body_text());
    assert_eq!(err_code(&bad.json()), "invalid_request");
    let on_disk: Value = serde_json::from_slice(
        &fs::read(state_dir.join("projects/demo/measurement/layout-plan.json"))
            .expect("layout file"),
    )
    .expect("layout json");
    assert_eq!(on_disk["layout_id"], json!("single"));

    // 多点 design + 可选 validation（不同物理点）合法。
    let multi = request_json(
        &server,
        "PUT",
        &format!("{POSITIONS}?project=demo"),
        &json!({
            "schema": "khaen-measurement-layout/v1",
            "positions": [
                {"position_id": "D1", "label": "Left seat", "role": "design", "weight": 1.0},
                {"position_id": "D2", "label": "Right seat", "role": "design", "weight": 0.5},
                {"position_id": "V1", "label": "Rear validation", "role": "validation", "weight": 1.0}
            ]
        })
        .to_string(),
    )
    .await;
    assert_eq!(multi.status, 200, "{}", multi.body_text());
    assert_eq!(multi.json()["layout"]["layout_id"], json!("multi"));
    assert_eq!(
        multi.json()["layout"]["positions"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

#[tokio::test]
async fn layout_persists_across_reload_without_measurement_index() {
    let owned = state_dir_fixture("layout-restart");
    layout_roundtrip_and_restart(owned.as_path()).await;
    // 新 server 实例（同 state_dir）读回同一布局：重启不丢。
    let mut server = support::spawn_at(owned.as_path()).await;
    server.sign_in().await;
    let get = request(&server, "GET", &format!("{POSITIONS}?project=demo")).await;
    assert_eq!(get.status, 200, "{}", get.body_text());
    assert_eq!(get.json()["layout"]["layout_id"], json!("multi"));
    let _ = fs::remove_dir_all(&owned);
}

fn state_dir_fixture(tag: &str) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU32, Ordering};
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "khaen-calib-backend-infra-{}-{tag}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).expect("temp state dir");
    path
}

#[tokio::test]
async fn ma1_upload_and_interface_calibration_transition_are_traceable() {
    let server: TestServer = support::spawn().await;
    let bytes = ma1_file();
    let upload = request_bytes(
        &server,
        "POST",
        "/api/calibration/mic/calibration",
        "application/octet-stream",
        &bytes,
    )
    .await;
    assert_eq!(upload.status, 200, "{}", upload.body_text());
    let uploaded = upload.json();
    assert_eq!(uploaded["format"], json!("ma1_frd"));
    assert_eq!(uploaded["serial"], json!(""));
    let sha = uploaded["sha256"].as_str().expect("sha").to_string();
    assert!(
        (uploaded["sensitivity_dbv_per_pa"]
            .as_f64()
            .expect("sensitivity")
            + 30.089_113_249_071_03)
            .abs()
            < 1e-6
    );

    // MA1 无 SERNO：不提供 serial 创建 profile 必须 400。
    let missing_serial = request_json(
        &server,
        "PUT",
        "/api/calibration/mic",
        &json!({"device": "hw:CARD=MOTU,DEV=0", "orientation": "90deg", "cal_sha256": sha})
            .to_string(),
    )
    .await;
    assert_eq!(missing_serial.status, 400, "{}", missing_serial.body_text());

    // 无接口增益/ADC 参考：保存成功但明确 uncalibrated，不冒充绝对 SPL。
    let saved = request_json(
        &server,
        "PUT",
        "/api/calibration/mic",
        &json!({
            "device": "hw:CARD=MOTU,DEV=0",
            "serial": "6086517654",
            "orientation": "90deg",
            "cal_sha256": sha,
            "capture_route": {"schema": "khaen-capture-route/v1", "device": "hw:CARD=MOTU,DEV=0", "input_channels": [0]},
            "interface_calibration": {"schema": "khaen-interface-calibration/v1", "label": "MOTU mic in 1"}
        })
        .to_string(),
    )
    .await;
    assert_eq!(saved.status, 200, "{}", saved.body_text());
    let body = saved.json();
    assert_eq!(body["calibration"]["state"], json!("uncalibrated"));
    assert_eq!(body["calibration"]["calibrated"], json!(false));
    assert_eq!(body["profile"]["format"], json!("ma1_frd"));
    assert_eq!(body["calibration"]["response_curve_available"], json!(true));

    let calibrated = request_json(
        &server,
        "PUT",
        "/api/calibration/mic",
        &json!({
            "interface_calibration": {
                "schema": "khaen-interface-calibration/v1",
                "label": "MOTU mic in 1",
                "gain_db": -8.0,
                "adc_reference_dbv": -19.9
            }
        })
        .to_string(),
    )
    .await;
    assert_eq!(calibrated.status, 200, "{}", calibrated.body_text());
    let body = calibrated.json();
    assert_eq!(body["calibration"]["state"], json!("calibrated"));
    assert_eq!(body["calibration"]["calibrated"], json!(true));
    assert_eq!(
        body["calibration"]["source"],
        json!("ma1_sensitivity+interface_calibration")
    );
    assert_eq!(body["calibration"]["interface_gain_db"], json!(-8.0));
    assert!(body["calibration"]["mic_cal_sha256"].as_str().is_some());
    assert!(body["calibration"]["interface_cal_sha256"]
        .as_str()
        .is_some());
    // 刷新 GET 一致。
    let get = request(&server, "GET", "/api/calibration/mic").await;
    assert_eq!(get.status, 200);
    assert_eq!(get.json()["calibration"]["state"], json!("calibrated"));
}
