//! 校准产物（`khaen-delay-proposal/v1`）落到 daemon 的端到端测试。
//!
//! 覆盖三件事（都是任务验收里的硬判据）：
//! 1. **原子 apply**：延迟写入 model.hot.delay_ms + 产物落盘是同一次动作；成功后两个文件都在，
//!    回执里能看出 session_id / 指纹 / 实际写入的延迟；
//! 2. **失败整体回退**：控制面 prepare 被拒（admission_rejected）时 model.json 一个字节都不变、
//!    产物不落盘、不残留临时文件；
//! 3. **可追溯 + fail-closed**：指纹不符时模态 EQ 不使用（回执与 GET /api/channels 的
//!    reasons 都能看到原因）；index 越界（拓扑不一致）直接 422，什么都不写。
//!
//! 控制面用与生产同一份行协议编解码的脚本化假传输（Windows 可跑），没有真实设备写入。

mod support;

use std::sync::Arc;

use serde_json::{json, Value};

use khaen_daemon::model::calibration::{live_config_fingerprint, CalibrationStore};
use khaen_daemon::model::{Model, MODEL_SCHEMA};
use support::host_link_fake::{channels_status_document, rt_status_document, FakeTransport};
use support::TempStateDir;

/// rt-host channels status 文档：补齐写路径需要的 content_channels / channels / input_mode。
fn channels_status(content_channels: u64, channels: u64) -> Value {
    let mut document = channels_status_document();
    document["current"]["content_channels"] = json!(content_channels);
    document["current"]["channels"] = json!(channels);
    document["format"]["channels"] = json!(channels);
    document["input_mode"] = json!("aes67");
    document
}

/// 写一份已知的 model.json（4 个 DAC、无分频设计），返回模型本身。
fn seed_model(state_dir: &std::path::Path) -> Model {
    let mut model = Model::empty(4);
    model.schema = MODEL_SCHEMA.to_string();
    let bytes = serde_json::to_vec_pretty(&model).expect("encode model");
    std::fs::write(state_dir.join("model.json"), bytes).expect("write model.json");
    model
}

fn modal_entry(channel: &str, index: u16) -> Value {
    json!({
        "channel": channel,
        "index": index,
        "bands": [{
            "type": "peaking",
            "freq_hz": 63.0,
            "q": 8.0,
            "gain_db": -4.5,
            "b": [0.5, -0.5, 0.25],
            "a": [1.0, -0.5, 0.25],
        }],
    })
}

fn artifact_bytes(
    session: &str,
    fingerprint: &str,
    delays: Vec<Value>,
    modal: Vec<Value>,
) -> Vec<u8> {
    json!({
        "schema": "khaen-delay-proposal/v1",
        "session_id": session,
        "sample_rate": 48_000,
        "config_fingerprint": fingerprint,
        "delay": { "reference_channel": "motu:0", "channels": delays },
        "modal_eq": { "include": true, "channels": modal },
        "excluded": [{ "channel": "motu:5", "why": "no_arrival_data" }],
        "notes": [],
        "diagnostics": null,
    })
    .to_string()
    .into_bytes()
}

fn delay_entry(channel: &str, proposed_ms: f64) -> Value {
    json!({
        "channel": channel,
        "arrival_ms": proposed_ms,
        "current_delay_ms": 0.0,
        "proposed_delay_ms": proposed_ms,
        "delta_ms": proposed_ms,
        "exceeds_limit": false,
    })
}

fn stored_model(state_dir: &std::path::Path) -> Value {
    let bytes = std::fs::read(state_dir.join("model.json")).expect("read model.json");
    serde_json::from_slice(&bytes).expect("model.json is JSON")
}

fn temp_files_in_calibration_dir(state_dir: &std::path::Path) -> Vec<String> {
    let dir = state_dir.join("calibration");
    match std::fs::read_dir(&dir) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => Vec::new(),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn calibration_apply_writes_delays_and_persists_the_artifact_after_commit() {
    let dir = TempStateDir::new("model-cal-apply");
    let model = seed_model(dir.path());
    let fingerprint = live_config_fingerprint(&model);
    let fake = FakeTransport::with_channels_status(channels_status(2, 4));
    let link = support::injected_link(Arc::clone(&fake));
    let mut server = support::spawn_at_with_link(dir.path(), link, None).await;
    server.sign_in().await;

    let bytes = artifact_bytes(
        "cal-2026-12-10-apply",
        &fingerprint,
        vec![delay_entry("motu:0", 4.33), delay_entry("motu:1", 7.5)],
        vec![modal_entry("SUB1", 0)],
    );
    let applied = khaen_daemon::model::apply_calibration_artifact(&server.state, &bytes)
        .expect("calibration apply must succeed");

    // 1) model.hot.delay_ms 真的写进去并落盘（版本 +1，来源 = calibration）。
    assert_eq!(
        applied.model.version, 1,
        "a successful apply bumps the version once"
    );
    let stored = stored_model(dir.path());
    assert_eq!(stored["version"], json!(1), "{stored}");
    let channels = stored["channels"].as_array().expect("channels");
    let channel = |index: u16| -> &Value {
        channels
            .iter()
            .find(|channel| channel["index"] == json!(index))
            .expect("channel")
    };
    assert_eq!(channel(0)["hot"]["delay_ms"], json!(4.33), "{stored}");
    assert_eq!(
        channel(0)["hot"]["source"],
        json!("calibration"),
        "{stored}"
    );
    assert_eq!(channel(1)["hot"]["delay_ms"], json!(7.5), "{stored}");
    assert_eq!(channel(2)["hot"]["delay_ms"], json!(0.0), "{stored}");

    // 2) 产物落盘在 <state_dir>/calibration/apply-plan.json，字节与提交的一致。
    let artifact_path = CalibrationStore::new(dir.path()).path();
    let persisted = std::fs::read(&artifact_path).expect("artifact must be persisted");
    assert_eq!(persisted, bytes, "the artifact is stored byte for byte");
    assert!(
        temp_files_in_calibration_dir(dir.path())
            .iter()
            .all(|name| name == "apply-plan.json"),
        "no temporary file may survive a successful apply: {:?}",
        temp_files_in_calibration_dir(dir.path())
    );

    // 3) 可追溯：回执里能看出这次用了哪次校准（session_id）与指纹、写了哪些延迟。
    let calibration = &applied.calibration;
    assert_eq!(calibration["used"], json!(true), "{calibration}");
    assert_eq!(
        calibration["session_id"],
        json!("cal-2026-12-10-apply"),
        "{calibration}"
    );
    assert_eq!(
        calibration["config_fingerprint"],
        json!(fingerprint),
        "{calibration}"
    );
    assert_eq!(calibration["modal_bands"], json!(1), "{calibration}");
    assert_eq!(
        calibration["lanes"][0]["channel"],
        json!("motu:0"),
        "{calibration}"
    );
    assert_eq!(
        calibration["artifact_install"]["persisted"],
        json!(true),
        "{calibration}"
    );
    assert_eq!(
        calibration["artifact_install"]["sha256"],
        json!(khaen_host::sha256_hex(&bytes)),
        "{calibration}"
    );
    let changes = calibration["delay_writes"]["changes"]
        .as_array()
        .expect("delay changes");
    assert_eq!(changes.len(), 2, "{calibration}");
    assert_eq!(changes[0]["channel"], json!("motu:0"), "{calibration}");
    assert_eq!(changes[0]["to_ms"], json!(4.33), "{calibration}");
    let skipped = calibration["delay_writes"]["skipped"]
        .as_array()
        .expect("skipped");
    assert!(skipped.is_empty(), "{calibration}");

    // 4) 控制面确实走过 prepare + commit（不是假成功）。
    let ops: Vec<String> = fake
        .calls()
        .iter()
        .filter_map(|call| call["op"].as_str().map(str::to_string))
        .collect();
    assert!(ops.contains(&"prepare".to_string()), "{ops:?}");
    assert!(ops.contains(&"commit".to_string()), "{ops:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn calibration_apply_rolls_back_when_the_control_plane_rejects_prepare() {
    let dir = TempStateDir::new("model-cal-reject");
    let model = seed_model(dir.path());
    let fingerprint = live_config_fingerprint(&model);
    let before = std::fs::read(dir.path().join("model.json")).expect("read model");
    let fake = FakeTransport::new();
    // 第一次 host 调用是运行期探测（channels_status），第二次才是 prepare：让它被拒。
    fake.push_reply(channels_status(2, 4));
    fake.push_error_reply(
        "admission_rejected",
        "test: the data plane rejected the staged plan",
    );
    let link = support::injected_link(Arc::clone(&fake));
    let mut server = support::spawn_at_with_link(dir.path(), link, None).await;
    server.sign_in().await;

    let bytes = artifact_bytes(
        "cal-2026-12-10-rejected",
        &fingerprint,
        vec![delay_entry("motu:0", 4.33)],
        vec![modal_entry("SUB1", 0)],
    );
    let error = khaen_daemon::model::apply_calibration_artifact(&server.state, &bytes)
        .expect_err("a rejected prepare must fail the whole apply");
    assert_eq!(error.code(), "admission_rejected", "{error:?}");
    assert_eq!(error.status().as_u16(), 409, "{error:?}");

    // model.hot.delay_ms 一个字节都没变（不是“写了一半再回滚”的观察窗）。
    let after = std::fs::read(dir.path().join("model.json")).expect("read model");
    assert_eq!(
        before, after,
        "model.json must be untouched when prepare fails"
    );
    // 产物不落盘、不残留临时文件。
    let artifact_path = CalibrationStore::new(dir.path()).path();
    assert!(
        !artifact_path.exists(),
        "the calibration artifact must not be persisted when prepare fails"
    );
    assert!(
        temp_files_in_calibration_dir(dir.path()).is_empty(),
        "a failed apply must leave no temporary file: {:?}",
        temp_files_in_calibration_dir(dir.path())
    );
}

#[tokio::test(flavor = "current_thread")]
async fn calibration_apply_rejects_an_out_of_range_dac_index_without_writing() {
    let dir = TempStateDir::new("model-cal-index");
    let model = seed_model(dir.path());
    let fingerprint = live_config_fingerprint(&model);
    let before = std::fs::read(dir.path().join("model.json")).expect("read model");
    let fake = FakeTransport::with_channels_status(channels_status(2, 4));
    let link = support::injected_link(Arc::clone(&fake));
    let mut server = support::spawn_at_with_link(dir.path(), link, None).await;
    server.sign_in().await;

    // 4 条 lane，产物却指向 index 5：产物本身合法，但拓扑上一定是上游传错了 DAC 序号。
    let bytes = artifact_bytes(
        "cal-2026-12-10-bad-index",
        &fingerprint,
        vec![delay_entry("motu:0", 4.33)],
        vec![modal_entry("SUB1", 5)],
    );
    let error = khaen_daemon::model::apply_calibration_artifact(&server.state, &bytes)
        .expect_err("an out-of-range DAC index must fail the apply");
    assert_eq!(error.code(), "invalid_calibration", "{error:?}");
    assert!(
        error.message().contains("DAC index 5") && error.message().contains("4 lanes"),
        "the error must name the index and the lane count: {}",
        error.message()
    );
    let after = std::fs::read(dir.path().join("model.json")).expect("read model");
    assert_eq!(
        before, after,
        "nothing may be written when the index is out of range"
    );
    assert!(!CalibrationStore::new(dir.path()).path().exists());
}

#[tokio::test(flavor = "current_thread")]
async fn calibration_apply_keeps_delays_but_never_applies_a_stale_modal_eq() {
    let dir = TempStateDir::new("model-cal-stale");
    seed_model(dir.path());
    let fake = FakeTransport::with_channels_status(channels_status(2, 4));
    let link = support::injected_link(Arc::clone(&fake));
    let mut server = support::spawn_at_with_link(dir.path(), link, None).await;
    server.sign_in().await;

    let stale = "fnv1a64:0000000000000000";
    let bytes = artifact_bytes(
        "cal-2026-12-10-stale",
        stale,
        vec![delay_entry("motu:0", 4.33)],
        vec![modal_entry("SUB1", 0)],
    );
    let applied = khaen_daemon::model::apply_calibration_artifact(&server.state, &bytes)
        .expect("delays are applied even when the modal EQ is stale");
    let calibration = &applied.calibration;
    assert_eq!(calibration["used"], json!(false), "{calibration}");
    let reason = calibration["reason"].as_str().expect("reason");
    assert!(reason.contains(stale), "{reason}");
    assert!(reason.contains("live fingerprints"), "{reason}");
    assert_eq!(
        applied.model.channel_at(0).expect("channel").hot.delay_ms,
        4.33,
        "the delay write is independent of the stale modal EQ"
    );
    // 产物照常落盘（它就是“这次校准”的记录），但 GET /api/channels 会如实说模态 EQ 没用。
    assert!(CalibrationStore::new(dir.path()).path().exists());
    let response = support::request(&server, "GET", "/api/channels").await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();
    assert_eq!(body["calibration"]["used"], json!(false), "{body}");
    let reason = body["reasons"]["calibration.modal_eq"]
        .as_str()
        .unwrap_or_else(|| panic!("reasons.calibration.modal_eq missing: {body}"));
    assert!(reason.contains(stale), "{reason}");
}

#[tokio::test(flavor = "current_thread")]
async fn calibration_apply_rejects_a_malformed_artifact_before_touching_anything() {
    let dir = TempStateDir::new("model-cal-malformed");
    let model = seed_model(dir.path());
    let fingerprint = live_config_fingerprint(&model);
    let before = std::fs::read(dir.path().join("model.json")).expect("read model");
    let fake = FakeTransport::with_channels_status(channels_status(2, 4));
    let link = support::injected_link(Arc::clone(&fake));
    let mut server = support::spawn_at_with_link(dir.path(), link, None).await;
    server.sign_in().await;

    // a0 未归一化：拒绝，且不做任何写入（连运行期探测都不需要就已经是 422）。
    let bytes = artifact_bytes(
        "cal-2026-12-10-bad-a0",
        &fingerprint,
        Vec::new(),
        vec![modal_entry("SUB1", 0)],
    );
    let mut value: Value = serde_json::from_slice(&bytes).expect("artifact json");
    value["modal_eq"]["channels"][0]["bands"][0]["a"][0] = json!(2.0);
    let bytes = value.to_string().into_bytes();
    let error = khaen_daemon::model::apply_calibration_artifact(&server.state, &bytes)
        .expect_err("a malformed artifact must be rejected");
    assert_eq!(error.code(), "invalid_calibration", "{error:?}");
    let after = std::fs::read(dir.path().join("model.json")).expect("read model");
    assert_eq!(before, after);
    assert!(!CalibrationStore::new(dir.path()).path().exists());
}

fn fir_entry(lane: u16, phase_family: u8, coeffs: &[f64]) -> Value {
    let f32_coeffs: Vec<f32> = coeffs.iter().map(|value| *value as f32).collect();
    json!({
        "lane": lane,
        "phase_family": phase_family,
        "coeffs": coeffs,
        "coeff_sha256": khaen_daemon::model::calibration::fir_coeffs_sha256(&f32_coeffs),
    })
}

fn fir_artifact_bytes(
    session: &str,
    fingerprint: &str,
    latency: u32,
    entries: Vec<Value>,
) -> Vec<u8> {
    let mut value: Value =
        serde_json::from_slice(&artifact_bytes(session, fingerprint, vec![], vec![]))
            .expect("artifact json");
    value["fir_lanes"] = json!({
        "schema": "khaen-fir-lanes/v1",
        "latency_samples": latency,
        "entries": entries,
    });
    serde_json::to_vec(&value).expect("encode fir artifact")
}

#[tokio::test(flavor = "current_thread")]
async fn calibration_apply_with_fir_lanes_compiles_abi_v4_and_reports_post_fir_latency() {
    let dir = TempStateDir::new("model-cal-fir");
    let model = seed_model(dir.path());
    let fingerprint = live_config_fingerprint(&model);
    // 新 rt-host：status 广告 plan_abi_max=4，v4 prepare 才允许转发。
    let fake =
        FakeTransport::with_rt_status_and_channels(rt_status_document(), channels_status(2, 4));
    let link = support::injected_link(Arc::clone(&fake));
    let mut server = support::spawn_at_with_link(dir.path(), link, None).await;
    server.sign_in().await;

    let mut lane0 = vec![0.0f64; 9];
    lane0[8] = 1.0;
    let mut lane1 = vec![0.0f64; 10];
    lane1[0] = 0.25;
    lane1[8] = 0.5;
    lane1[9] = 0.125;
    let entries = vec![
        fir_entry(0, 0, &lane0),
        fir_entry(1, 0, &lane1),
        fir_entry(2, 0, &lane0),
        fir_entry(3, 0, &lane0),
    ];
    let bytes = fir_artifact_bytes("cal-fir-apply", &fingerprint, 8, entries);
    let applied = khaen_daemon::model::apply_calibration_artifact(&server.state, &bytes)
        .expect("FIR artifact apply must succeed on a v4-capable rt-host");
    assert_eq!(
        applied.latency["parts"]["post_fir_samples"],
        json!(8),
        "{}",
        applied.latency
    );
    assert_eq!(
        applied.latency["total_samples"],
        json!(8),
        "{}",
        applied.latency
    );
    assert_eq!(
        applied.latency["admission_samples"],
        json!(8),
        "{}",
        applied.latency
    );
    assert_eq!(
        std::fs::read(CalibrationStore::new(dir.path()).path()).expect("artifact persisted"),
        bytes
    );

    let calls = fake.calls();
    let prepare = calls
        .iter()
        .find(|call| call["op"] == json!("prepare"))
        .expect("prepare must be forwarded on a v4-capable rt-host");
    let plan_path = prepare["plan_path"].as_str().expect("plan_path");
    let plan_bytes = std::fs::read(plan_path).expect("compiled plan file exists");
    assert_eq!(
        u16::from_le_bytes([plan_bytes[8], plan_bytes[9]]),
        4,
        "a plan with post_fir must be encoded as ABI v4"
    );
    let plan = khaen_core::plan::Plan::decode(&plan_bytes).expect("v4 plan decodes");
    let fir = plan.post_fir.expect("post_fir section present");
    assert_eq!(fir.latency_samples, 8);
    assert_eq!(fir.entries.len(), 4);
    assert_eq!(fir.entries[0].coeffs[8], 1.0);
    assert_eq!(fir.entries[1].coeffs[8], 0.5);

    // 重启重放/GET 用同一份已安装产物解析 FIR；延迟口径与写路径一致。
    let store = CalibrationStore::new(dir.path());
    let installed = khaen_daemon::model::calibration::resolve_post_fir_for_compile(
        &store,
        &applied.model,
        4,
        Some(48_000),
    )
    .expect("installed FIR resolves after apply");
    let latency = khaen_daemon::model::compile::latency_of_model_with_post_fir(
        &applied.model,
        4,
        48_000,
        Some(&installed),
    )
    .to_json();
    assert_eq!(latency["parts"]["post_fir_samples"], json!(8), "{latency}");

    // GET /api/routing 也读同一份已安装产物：latency 不能少报 post_fir。
    let response = support::request(&server, "GET", "/api/routing").await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let routing = response.json();
    assert_eq!(
        routing["latency"]["parts"]["post_fir_samples"],
        json!(8),
        "GET /api/routing must report the installed post_fir latency: {routing}"
    );
    let ops: Vec<String> = calls
        .iter()
        .filter_map(|call| call["op"].as_str().map(str::to_string))
        .collect();
    let status = ops
        .iter()
        .position(|op| op == "status")
        .expect("gate read status");
    let prepared = ops.iter().position(|op| op == "prepare").expect("prepare");
    assert!(
        status < prepared,
        "the ABI gate must read status before forwarding prepare: {ops:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn calibration_apply_with_fir_lanes_is_refused_before_prepare_on_old_rt_host() {
    let dir = TempStateDir::new("model-cal-fir-old");
    let model = seed_model(dir.path());
    let fingerprint = live_config_fingerprint(&model);
    let before = std::fs::read(dir.path().join("model.json")).expect("read model");
    // 旧 rt-host（status 不报 plan_abi_max）：v4 prepare 不允许转发。
    let fake = FakeTransport::with_channels_status(channels_status(2, 4));
    let link = support::injected_link(Arc::clone(&fake));
    let mut server = support::spawn_at_with_link(dir.path(), link, None).await;
    server.sign_in().await;

    let mut lane0 = vec![0.0f64; 9];
    lane0[8] = 1.0;
    let entries = vec![
        fir_entry(0, 0, &lane0),
        fir_entry(1, 0, &lane0),
        fir_entry(2, 0, &lane0),
        fir_entry(3, 0, &lane0),
    ];
    let bytes = fir_artifact_bytes("cal-fir-old", &fingerprint, 8, entries);
    let error = khaen_daemon::model::apply_calibration_artifact(&server.state, &bytes)
        .expect_err("old rt-host must refuse a v4 plan before prepare");
    assert_eq!(error.code(), "plan_abi_unsupported", "{error:?}");
    assert_eq!(error.status().as_u16(), 409, "{error:?}");
    let ops: Vec<String> = fake
        .calls()
        .iter()
        .filter_map(|call| call["op"].as_str().map(str::to_string))
        .collect();
    assert!(
        !ops.iter().any(|op| op == "prepare"),
        "prepare must not be forwarded to an old rt-host: {ops:?}"
    );
    let after = std::fs::read(dir.path().join("model.json")).expect("read model");
    assert_eq!(before, after, "model.json must be untouched");
    assert!(
        !CalibrationStore::new(dir.path()).path().exists(),
        "the FIR artifact must not be persisted when prepare is refused"
    );
}
