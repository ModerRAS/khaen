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
use khaen_daemon::model::{Cell, ContentChannel, Model, MODEL_SCHEMA};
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

/// `mixed_phase_design --coeffs` 的 CSV 解析（`n,coeff`，跳过表头；与 plan-builder 示例同口径）。
fn parse_fir_coeff_csv(text: &str) -> Vec<f32> {
    let mut coeffs: Vec<f32> = Vec::new();
    for (line_index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split(',');
        let Some(n) = parts.next() else { continue };
        let Ok(n) = n.trim().parse::<usize>() else {
            assert_eq!(
                line_index, 0,
                "only the header may be non-numeric: {line:?}"
            );
            continue;
        };
        let value: f32 = parts
            .next()
            .unwrap_or_else(|| panic!("missing coefficient at line {}", line_index + 1))
            .trim()
            .parse()
            .unwrap_or_else(|error| panic!("bad coefficient at line {}: {error}", line_index + 1));
        assert_eq!(n, coeffs.len(), "coefficient indices must be contiguous");
        coeffs.push(value);
    }
    assert!(!coeffs.is_empty(), "empty coefficient CSV");
    coeffs
}

/// 真实工程的离线端到端（默认不跑；不依赖仓库内 fixture）：
///
/// `KHAEN_MEASURED_REPLAY_SOLUTION=<projects/full-1215-1004/solution/solution.json>`
/// `KHAEN_MEASURED_REPLAY_FIR="0=<coeff_ch0.csv>;2=<coeff_ch2.csv>;5=<coeff_ch5.csv>"`
/// 可选 `KHAEN_MEASURED_REPLAY_LANES`（默认 22）、`KHAEN_MEASURED_REPLAY_LATENCY`（默认 480）。
///
/// 用真实 solution.json（58 段 PEQ）+ 真实系数（3 条 FIR + 19 条 δ@D）拼出产物，
/// 经 daemon 的合并 apply 编译成 ABI v4 plan，逐项核对 22 lane 覆盖/峰位/延迟/落盘/GET。
#[tokio::test(flavor = "current_thread")]
#[ignore = "real-data measured replay: set KHAEN_MEASURED_REPLAY_SOLUTION and KHAEN_MEASURED_REPLAY_FIR to local project files"]
async fn replay_project_artifact_with_fir_lanes_compiles_to_22_lane_abi_v4() {
    use khaen_daemon::calibration::model_artifact::{
        artifact_from_solution, attach_fir_lanes_to_artifact, ArtifactContext, FirLaneDesign,
    };
    let solution_path = std::env::var("KHAEN_MEASURED_REPLAY_SOLUTION")
        .expect("set KHAEN_MEASURED_REPLAY_SOLUTION to projects/<id>/solution/solution.json");
    let fir_spec = std::env::var("KHAEN_MEASURED_REPLAY_FIR")
        .expect("set KHAEN_MEASURED_REPLAY_FIR to lane=csv pairs separated by ';'");
    let lanes: u16 = std::env::var("KHAEN_MEASURED_REPLAY_LANES")
        .ok()
        .map(|value| {
            value
                .parse()
                .expect("KHAEN_MEASURED_REPLAY_LANES is an integer")
        })
        .unwrap_or(22);
    let latency: u32 = std::env::var("KHAEN_MEASURED_REPLAY_LATENCY")
        .ok()
        .map(|value| {
            value
                .parse()
                .expect("KHAEN_MEASURED_REPLAY_LATENCY is an integer")
        })
        .unwrap_or(480);
    let mut designs: Vec<FirLaneDesign> = Vec::new();
    for item in fir_spec
        .split(';')
        .map(str::trim)
        .filter(|item| !item.is_empty())
    {
        let (lane, path) = item.split_once('=').unwrap_or_else(|| {
            panic!("KHAEN_MEASURED_REPLAY_FIR item must be lane=path: {item:?}")
        });
        let lane: u16 = lane.trim().parse().expect("FIR lane is an integer");
        let text = std::fs::read_to_string(path.trim())
            .unwrap_or_else(|error| panic!("read {path}: {error}"));
        designs.push(FirLaneDesign {
            lane,
            phase_family: 0,
            coeffs: parse_fir_coeff_csv(&text),
        });
    }
    assert!(
        !designs.is_empty(),
        "KHAEN_MEASURED_REPLAY_FIR must name at least one lane"
    );

    let dir = TempStateDir::new("model-cal-measured-replay");
    let mut model = Model::empty(lanes);
    model.schema = MODEL_SCHEMA.to_string();
    // 真实基线的形状：22 个内容声道 → 22×22 恒等矩阵 → 22 lane 全部接 DAC 0..21。
    // 临时状态目录没有 AES67 settings 文件，运行时流表回落到单条 "bus"（22 槽）；
    // 这里按该槽位写 22 条 content 与 22 个对角连接，保证 plan 真正把 22 lane 接到 DAC。
    for index in 0..lanes {
        let id = format!("s:bus/{index}");
        model.content.push(ContentChannel {
            id: id.clone(),
            label: format!("CH{index}"),
            stream_id: "bus".to_string(),
            channel_in_stream: index,
            orphaned: false,
        });
        model.cells.push(Cell {
            in_channel: id,
            out_channel: format!("motu:{index}"),
            gain_db: 0.0,
            connected: true,
            last_connected_gain_db: None,
            connected_at_version: None,
            filter: None,
        });
    }
    std::fs::write(
        dir.path().join("model.json"),
        serde_json::to_vec_pretty(&model).expect("encode model"),
    )
    .expect("write model.json");
    let fingerprint = live_config_fingerprint(&model);
    let solution_bytes = std::fs::read(&solution_path)
        .unwrap_or_else(|error| panic!("read {solution_path}: {error}"));
    let context = ArtifactContext {
        config_fingerprint: fingerprint.clone(),
        sample_rate: 48_000,
        lanes,
        session_id: "cal-measured-replay-offline".to_string(),
    };
    let base = artifact_from_solution(&solution_bytes, &context, Some("full-1215-1004"))
        .expect("the measured replay solution converts into an artifact");
    let bytes = attach_fir_lanes_to_artifact(&base.bytes, lanes, latency, &designs)
        .expect("measured replay FIR lanes attach to the artifact");
    let parsed = khaen_daemon::model::calibration::CalibrationArtifact::parse(&bytes)
        .expect("assembled artifact parses");
    assert_eq!(parsed.modal_eq.channels.len(), 7, "7 solved channels");
    assert_eq!(parsed.modal_band_count(), base.bands, "bands preserved");
    let fir_section = parsed.fir_lanes.as_ref().expect("fir_lanes present");
    assert_eq!(fir_section.lanes, lanes);
    assert_eq!(fir_section.latency_samples, latency);
    assert_eq!(fir_section.entries.len(), usize::from(lanes));
    let designed_lanes: Vec<u16> = designs.iter().map(|design| design.lane).collect();
    for design in &designs {
        let entry = &fir_section.entries[usize::from(design.lane)];
        assert_eq!(
            entry.coeffs, design.coeffs,
            "lane {} coeffs round-trip",
            design.lane
        );
        assert_eq!(
            entry.peak_index(),
            latency as usize,
            "lane {} peaks at D",
            design.lane
        );
    }
    for lane in 0..lanes {
        if designed_lanes.contains(&lane) {
            continue;
        }
        let entry = &fir_section.entries[usize::from(lane)];
        assert_eq!(entry.phase_family, 0, "lane {lane}");
        assert_eq!(
            entry.coeffs.len(),
            latency as usize + 1,
            "lane {lane} delta taps"
        );
        assert_eq!(
            entry.coeffs[latency as usize], 1.0,
            "lane {lane} delta at D"
        );
    }

    let mut runtime_channels = channels_status(u64::from(lanes), u64::from(lanes));
    // aes67_channels 决定运行期流宽：与 22 个内容声道一致（否则流表回落的 bus 只有 2 槽）。
    runtime_channels["current"]["aes67_channels"] = json!(u64::from(lanes));
    runtime_channels["current"]["aes67_map"] = json!((0..lanes).collect::<Vec<_>>());
    let fake = FakeTransport::with_rt_status_and_channels(rt_status_document(), runtime_channels);
    let link = support::injected_link(Arc::clone(&fake));
    let mut server = support::spawn_at_with_link(dir.path(), link, None).await;
    server.sign_in().await;
    let applied = khaen_daemon::model::apply_calibration_artifact(&server.state, &bytes)
        .expect("the measured replay artifact applies through the merged apply path");
    assert_eq!(applied.model.dac_channels, lanes);
    assert_eq!(
        applied.latency["parts"]["post_fir_samples"],
        json!(latency),
        "{}",
        applied.latency
    );
    assert_eq!(
        applied.latency["total_samples"],
        json!(latency),
        "{}",
        applied.latency
    );
    assert_eq!(
        applied.latency["admission_samples"],
        json!(latency),
        "{}",
        applied.latency
    );
    assert_eq!(
        std::fs::read(CalibrationStore::new(dir.path()).path()).expect("artifact persisted"),
        bytes
    );
    // 最终下发的 plan 必须是 ABI v4、22 lane，且每 lane 的 FIR 系数与产物一致。
    let calls = fake.calls();
    let prepare = calls
        .iter()
        .find(|call| call["op"] == json!("prepare"))
        .expect("prepare forwarded");
    let plan_path = prepare["plan_path"].as_str().expect("plan_path");
    let plan_bytes = std::fs::read(plan_path).expect("compiled plan file");
    assert_eq!(
        u16::from_le_bytes([plan_bytes[8], plan_bytes[9]]),
        4,
        "a plan with post_fir must be ABI v4"
    );
    let plan = khaen_core::plan::Plan::decode(&plan_bytes).expect("v4 plan decodes");
    // 22 条 content fold + 22×22 矩阵把 22 个输入 lane 一一接到 DAC 0..21（真实基线形状）。
    let folds = plan
        .content
        .as_ref()
        .map(|content| content.folds.clone())
        .unwrap_or_default();
    assert_eq!(folds.len(), usize::from(lanes), "22 content folds");
    // 格子/通道按字符串 id 规范排序（motu:10 在 motu:2 前），所以按 (src,dst) 排序后比恒等。
    let mut fold_pairs: Vec<(u16, u16)> = folds.iter().map(|fold| (fold.src, fold.dst)).collect();
    fold_pairs.sort_unstable();
    assert_eq!(
        fold_pairs,
        (0..lanes).map(|lane| (lane, lane)).collect::<Vec<_>>(),
        "folds must map input slot i -> lane i"
    );
    for fold in &folds {
        assert!((fold.gain - 1.0).abs() < 1e-6, "fold gain must be unity");
    }
    let routes = plan
        .routing
        .as_ref()
        .map(|routing| routing.routes.clone())
        .unwrap_or_default();
    assert_eq!(
        routes,
        (0..lanes).map(|lane| (lane, lane)).collect::<Vec<_>>(),
        "routing must be the 22 lane -> DAC identity"
    );
    let matrix_lanes = plan
        .matrix
        .as_ref()
        .map(|matrix| matrix.rows as usize)
        .unwrap_or(0);
    assert_eq!(matrix_lanes, usize::from(lanes), "matrix rows = lanes");
    let plan_fir = plan.post_fir.as_ref().expect("post_fir in plan");
    assert_eq!(plan_fir.lanes, lanes);
    assert_eq!(plan_fir.entries.len(), usize::from(lanes));
    for lane in 0..lanes {
        let entry = &plan_fir.entries[usize::from(lane)];
        assert_eq!(entry.lane, lane);
        assert_eq!(
            entry.peak_index(),
            latency as usize,
            "plan lane {lane} peak"
        );
        assert_eq!(
            entry.coeffs,
            fir_section.entries[usize::from(lane)].coeffs,
            "plan lane {lane} coefficients differ from the artifact"
        );
    }
    let plan_peq_bands: usize = plan
        .protection
        .as_ref()
        .map(|protection| protection.entries.iter().map(|entry| entry.peq.len()).sum())
        .unwrap_or(0);
    assert_eq!(
        plan_peq_bands, base.bands,
        "the real modal EQ bands reached the plan"
    );

    // 不靠 fake transport 的“假成功”：用 host 自己的准入与图编译再验一遍。
    let limits = khaen_host::admission::AdmissionLimits::default();
    let admission = khaen_host::admission::admit(&plan, &limits);
    assert!(
        admission.accepted,
        "the compiled v4 plan must pass admission: {}",
        admission.summary()
    );
    assert_eq!(
        admission.budget.latency_samples,
        u64::from(latency),
        "admission latency must include the worst post_fir peak"
    );
    let engine_config = khaen_host::engine::EngineConfig {
        block_frames: plan.block_size as usize,
        sample_rate: plan.sample_rate,
        input_channels: plan
            .content
            .as_ref()
            .map_or(matrix_lanes, |content| content.in_channels as usize),
        output_channels: plan
            .routing
            .as_ref()
            .map_or(matrix_lanes, |routing| routing.dac_channels as usize),
    };
    let graph = khaen_host::graph::PlanGraph::compile(&plan, &engine_config, &limits)
        .expect("the engine's own graph compiler accepts the plan");
    assert_eq!(
        graph.estimated_latency_samples(),
        u64::from(latency),
        "graph latency must report post_fir (matrix latency is 0 in this 1-tap topology)"
    );

    // 可选：把真实输入生成的产物/plan 落到证据目录，交给 plan_admit/plan_probe 独立复核。
    if let Ok(out_dir) = std::env::var("KHAEN_MEASURED_REPLAY_OUT") {
        let out_dir = std::path::PathBuf::from(out_dir);
        std::fs::create_dir_all(&out_dir).expect("create KHAEN_MEASURED_REPLAY_OUT");
        std::fs::write(out_dir.join("artifact.json"), &bytes).expect("write artifact evidence");
        std::fs::write(out_dir.join("plan.bin"), &plan_bytes).expect("write plan evidence");
        std::fs::write(
            out_dir.join("apply_summary.json"),
            serde_json::to_vec_pretty(&json!({
                "solution_sha256": base.solution_sha256,
                "artifact_sha256": khaen_host::sha256_hex(&bytes),
                "artifact_bytes": bytes.len(),
                "plan_sha256": khaen_host::sha256_hex(&plan_bytes),
                "plan_bytes": plan_bytes.len(),
                "model_dac_channels": applied.model.dac_channels,
                "model_version": applied.model.version,
                "config_fingerprint": fingerprint,
                "lanes": lanes,
                "latency_samples": latency,
                "designed_fir_lanes": designs.iter().map(|design| design.lane).collect::<Vec<_>>(),
                "modal_eq_channels": base.lanes,
                "modal_eq_bands": base.bands,
                "plan_modal_eq_bands": plan_peq_bands,
                "admission_accepted": admission.accepted,
                "admission_latency_samples": admission.budget.latency_samples,
                "graph_estimated_latency_samples": graph.estimated_latency_samples(),
                "apply_latency": applied.latency,
            }))
            .expect("encode apply summary"),
        )
        .expect("write apply summary evidence");
    }

    // GET /api/routing 与写路径同口径。
    let response = support::request(&server, "GET", "/api/routing").await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let routing = response.json();
    assert_eq!(
        routing["latency"]["parts"]["post_fir_samples"],
        json!(latency),
        "GET /api/routing latency: {routing}"
    );
}

/// Real-data HTTP e2e (default ignored): apply the artifact produced by the real
/// `full-1215-1004` solve + FIR round through `POST /api/model/calibration`
/// (artifact bytes, one-shot merged apply) against a copy of the real 22-lane model.json.
///
/// Env: `KHAEN_MEASURED_REPLAY_ARTIFACT=<apply-plan-with-fir.json>`
///      `KHAEN_MEASURED_REPLAY_MODEL=<model.json>`
///      optional `KHAEN_MEASURED_REPLAY_OUT=<dir>` for plan/summary evidence.
#[tokio::test(flavor = "current_thread")]
#[ignore = "real-data measured replay HTTP merged apply: set KHAEN_MEASURED_REPLAY_ARTIFACT and KHAEN_MEASURED_REPLAY_MODEL"]
async fn replay_project_solve_artifact_http_merged_apply_compiles_22_lane_abi_v4() {
    use khaen_daemon::model::calibration::CalibrationArtifact;
    let artifact_path = std::env::var("KHAEN_MEASURED_REPLAY_ARTIFACT")
        .expect("set KHAEN_MEASURED_REPLAY_ARTIFACT to apply-plan-with-fir.json");
    let model_path = std::env::var("KHAEN_MEASURED_REPLAY_MODEL")
        .expect("set KHAEN_MEASURED_REPLAY_MODEL to the real model.json");
    let bytes = std::fs::read(&artifact_path).expect("read real artifact");
    let model_bytes = std::fs::read(&model_path).expect("read real model.json");
    let model = khaen_daemon::model::store::decode(&model_bytes).expect("real model decodes");
    let lanes = model.dac_channels;
    assert_eq!(lanes, 22, "the measured replay model is 22 DAC lanes");
    let fingerprint = live_config_fingerprint(&model);
    let parsed = CalibrationArtifact::parse(&bytes).expect("real artifact parses");
    assert_eq!(
        parsed.config_fingerprint, fingerprint,
        "artifact was produced for this real model"
    );
    assert_eq!(parsed.sample_rate, 48_000);
    let artifact_fir = parsed.fir_lanes.as_ref().expect("artifact has fir_lanes");
    assert_eq!(artifact_fir.lanes, lanes);
    assert_eq!(artifact_fir.latency_samples, 480);
    assert_eq!(artifact_fir.entries.len(), usize::from(lanes));
    let modal_lanes = parsed.modal_eq.channels.len();
    let modal_bands = parsed.modal_band_count();
    assert_eq!(modal_lanes, 7, "7 solved channels from the real solution");
    assert_eq!(modal_bands, 58, "58 real modal bands");

    let dir = TempStateDir::new("model-cal-measured-replay-http");
    std::fs::write(dir.path().join("model.json"), &model_bytes).expect("seed real model.json");
    // The real model's content channels refer to the real AES67 input stream names (Zidoo bridge 2ch /
    // NSP-FLP01 flow0); without the matching aes67-input.json the daemon correctly refuses to compile
    // ("stream is not in the current AES67 stream list"). Stage the read-only copy alongside model.json.
    let aes67_path = std::env::var("KHAEN_MEASURED_REPLAY_AES67")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            std::path::PathBuf::from(&model_path).with_file_name("aes67-input.json")
        });
    let aes67_bytes = std::fs::read(&aes67_path).unwrap_or_else(|error| {
        panic!("read real AES67 settings {}: {error}", aes67_path.display())
    });
    std::fs::write(dir.path().join("aes67-input.json"), &aes67_bytes)
        .expect("seed real aes67-input.json");
    let mut runtime_channels = channels_status(u64::from(lanes), u64::from(lanes));
    runtime_channels["current"]["aes67_channels"] = json!(u64::from(lanes));
    runtime_channels["current"]["aes67_map"] = json!((0..lanes).collect::<Vec<_>>());
    let fake = FakeTransport::with_rt_status_and_channels(rt_status_document(), runtime_channels);
    let link = support::injected_link(Arc::clone(&fake));
    let mut server = support::spawn_at_with_link(dir.path(), link, None).await;
    server.sign_in().await;

    // One-shot merged apply over HTTP (artifact bytes body; not raw plan push).
    let response = support::request_bytes(
        &server,
        "POST",
        "/api/model/calibration",
        "application/json",
        &bytes,
    )
    .await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();
    assert_eq!(body["ok"], json!(true), "{body}");
    assert_eq!(body["mode"], json!("merged"), "{body}");
    assert_eq!(body["model_written"], json!(true), "{body}");
    assert_eq!(body["applied"]["dac_channels"], json!(22), "{body}");
    let latency = &body["applied"]["latency"];
    assert_eq!(
        latency["parts"]["post_fir_samples"],
        json!(480),
        "merged apply latency must include per-lane post-FIR: {latency}"
    );
    assert_eq!(
        body["applied"]["calibration"]["used"],
        json!(true),
        "the real artifact must be merged (not ignored as stale): {body}"
    );
    // Artifact is persisted byte-for-byte after the successful commit.
    let persisted = CalibrationStore::new(dir.path()).path();
    assert_eq!(
        std::fs::read(&persisted).expect("artifact persisted"),
        bytes,
        "POST /api/model/calibration must persist the exact artifact bytes"
    );
    // model.json was written: version bumped, DAC width stays 22.
    let stored = stored_model(dir.path());
    assert_eq!(stored["dac_channels"], json!(22), "{stored}");
    assert_eq!(
        stored["version"].as_u64(),
        Some(model.version + 1),
        "merged apply bumps the model version once: before={} after={}",
        model.version,
        stored["version"]
    );

    // Fake transport saw prepare -> commit; the prepared plan must be ABI v4 with 22 FIR lanes.
    let calls = fake.calls();
    let ops: Vec<String> = calls
        .iter()
        .filter_map(|call| call["op"].as_str().map(str::to_string))
        .collect();
    let prepare_index = ops
        .iter()
        .position(|op| op == "prepare")
        .expect("prepare forwarded");
    let commit_index = ops
        .iter()
        .position(|op| op == "commit")
        .expect("commit forwarded");
    assert!(
        prepare_index < commit_index,
        "prepare must precede commit: {ops:?}"
    );
    let prepare = &calls[prepare_index];
    let plan_path = prepare["plan_path"].as_str().expect("plan_path in prepare");
    let plan_bytes = std::fs::read(plan_path).expect("compiled plan bytes");
    assert_eq!(
        u16::from_le_bytes([plan_bytes[8], plan_bytes[9]]),
        4,
        "a merged apply with per-lane post-FIR must compile ABI v4"
    );
    let plan = khaen_core::plan::Plan::decode(&plan_bytes).expect("v4 plan decodes");
    assert_eq!(
        body["graph_id"],
        json!(plan.graph_id_hex()),
        "response graph_id matches prepared plan"
    );
    let post_fir = plan.post_fir.as_ref().expect("post_fir in compiled plan");
    assert_eq!(post_fir.lanes, lanes);
    assert_eq!(post_fir.latency_samples, 480);
    assert_eq!(post_fir.entries.len(), usize::from(lanes));
    for lane in 0..lanes {
        let entry = &post_fir.entries[usize::from(lane)];
        let artifact_entry = &artifact_fir.entries[usize::from(lane)];
        assert_eq!(entry.lane, lane);
        assert_eq!(
            entry.phase_family, artifact_entry.phase_family,
            "lane {lane}"
        );
        assert_eq!(
            entry.coeffs, artifact_entry.coeffs,
            "lane {lane} plan FIR differs from artifact"
        );
        assert_eq!(entry.peak_index(), 480, "lane {lane} peak");
    }
    for lane in [0u16, 2, 5] {
        assert_eq!(
            post_fir.entries[usize::from(lane)].coeffs.len(),
            2048,
            "applied lane {lane} taps"
        );
    }
    for lane in 0..lanes {
        if ![0u16, 2, 5].contains(&lane) {
            assert_eq!(
                post_fir.entries[usize::from(lane)].coeffs.len(),
                481,
                "delta lane {lane} taps"
            );
            assert_eq!(
                post_fir.entries[usize::from(lane)].coeffs[480],
                1.0,
                "delta lane {lane} at D"
            );
        }
    }
    let plan_peq_bands: usize = plan
        .protection
        .as_ref()
        .map(|protection| protection.entries.iter().map(|entry| entry.peq.len()).sum())
        .unwrap_or(0);
    assert!(
        plan_peq_bands >= modal_bands,
        "the merged plan must contain the {modal_bands} modal bands (got {plan_peq_bands})"
    );

    // Independent host checks: admission + graph compile + latency accounting.
    let limits = khaen_host::admission::AdmissionLimits::default();
    let admission = khaen_host::admission::admit(&plan, &limits);
    assert!(
        admission.accepted,
        "merged v4 plan must pass host admission: {}",
        admission.summary()
    );
    let engine_config = khaen_host::engine::EngineConfig {
        block_frames: plan.block_size as usize,
        sample_rate: plan.sample_rate,
        input_channels: plan
            .content
            .as_ref()
            .map_or(usize::from(lanes), |content| content.in_channels as usize),
        output_channels: plan
            .routing
            .as_ref()
            .map_or(usize::from(lanes), |routing| routing.dac_channels as usize),
    };
    let graph = khaen_host::graph::PlanGraph::compile(&plan, &engine_config, &limits)
        .expect("the engine graph compiler accepts the merged real plan");
    assert_eq!(
        admission.budget.latency_samples,
        graph.estimated_latency_samples(),
        "admission latency must equal the graph latency (includes post_fir)"
    );
    assert_eq!(
        latency["total_samples"],
        json!(graph.estimated_latency_samples()),
        "apply latency total must include post_fir and matrix/crossover: {latency}"
    );

    // Readback after apply: the same latency parts (GET /api/routing uses the installed artifact).
    let routing_response = support::request(&server, "GET", "/api/routing").await;
    assert_eq!(
        routing_response.status,
        200,
        "{}",
        routing_response.body_text()
    );
    let routing = routing_response.json();
    assert_eq!(
        routing["latency"]["parts"]["post_fir_samples"],
        json!(480),
        "GET /api/routing must report post_fir after the merged apply: {routing}"
    );
    assert_eq!(
        routing["latency"]["total_samples"], latency["total_samples"],
        "GET /api/routing total latency must match the apply receipt"
    );
    // The persisted calibration artifacts directory still holds exactly the applied bytes.
    assert_eq!(
        std::fs::read(CalibrationStore::new(dir.path()).path()).expect("persisted after readback"),
        bytes
    );

    if let Ok(out_dir) = std::env::var("KHAEN_MEASURED_REPLAY_OUT") {
        let out_dir = std::path::PathBuf::from(out_dir);
        std::fs::create_dir_all(&out_dir).expect("create KHAEN_MEASURED_REPLAY_OUT");
        std::fs::write(out_dir.join("plan-http-v4.bin"), &plan_bytes).expect("write plan evidence");
        let summary = json!({
            "artifact_path": artifact_path,
            "artifact_sha256": khaen_host::sha256_hex(&bytes),
            "artifact_bytes": bytes.len(),
            "model_path": model_path,
            "model_version_before": model.version,
            "model_version_after": stored["version"],
            "config_fingerprint": fingerprint,
            "lanes": lanes,
            "modal_eq_channels": modal_lanes,
            "modal_eq_bands": modal_bands,
            "plan_peq_bands": plan_peq_bands,
            "plan_path": plan_path,
            "plan_sha256": khaen_host::sha256_hex(&plan_bytes),
            "plan_bytes": plan_bytes.len(),
            "graph_id": plan.graph_id_hex(),
            "latency": latency,
            "routing_latency": routing["latency"],
            "modal_eq": body["applied"]["modal_eq"],
            "calibration": body["applied"]["calibration"],
            "admission_accepted": admission.accepted,
            "admission_latency_samples": admission.budget.latency_samples,
            "graph_latency_samples": graph.estimated_latency_samples(),
            "plan_post_fir_lanes": post_fir.lanes,
            "plan_post_fir_latency_samples": post_fir.latency_samples,
            "fake_ops": ops,
        });
        std::fs::write(
            out_dir.join("http_apply_summary.json"),
            serde_json::to_vec_pretty(&summary).expect("encode http apply summary"),
        )
        .expect("write http apply summary");
    }
}
