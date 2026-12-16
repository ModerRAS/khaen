//! 控制通道行为测试：协议核心 + 假块线程/真 SlotEngine + 内存双工/回环/Unix socket。
//!
//! 覆盖点（对应 T70f-a 验收）：
//! - 协议错误码：坏 JSON / 未知 op / 字段缺失与类型 / 超长行 / 未接通界面；
//! - 能力上报：status.wired / not_wired / surfaces / reasons 与快照 age；
//! - mute 块边界生效与幂等；prepare -> commit 在块边界换图（真 SlotEngine 验证）；
//! - surface volume/routing/layout/mode 补丁的接收形状与真实生效（冲激响应）；
//! - rollback 前进式提交与历史有限；format 两阶段（control-plane only，如实 device_restart_required）；
//! - inspect 只读；coeff 真实版本；abort 不销毁错 token 草稿；
//! - 传输：内存双工（平台无关）、TCP 回环（多连接串行化）、Unix socket 端到端（cfg(unix)）；
//! - Runtime 适配层：ControlTarget for Runtime + 命令回执 + 格式不匹配拒绝 + 快照发布。

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::bridge::capture_snapshot;
use super::core::DeviceRateProbe;
use super::snapshot::SharedSnapshot;
use super::test_support::*;
use super::transport::serve_connection;
use super::{ControlBridge, ControlConfig, ControlCore, ControlCoreConfig};
use crate::control::command::{CommandReply, ControlCommand};
use crate::recovery::DeviceLifecycle;
use khaen_host::control::{error, RuntimeMode, WIRED_OPS};
use khaen_host::runtime::compile_plan_draft;

fn assert_ok(value: &Value) {
    assert_eq!(
        value["ok"],
        Value::Bool(true),
        "expected ok response, got: {value}"
    );
}

fn assert_error(value: &Value, code: &str) {
    assert_eq!(
        value["ok"],
        Value::Bool(false),
        "expected error {code}, got: {value}"
    );
    assert_eq!(
        value["error"],
        Value::String(code.to_string()),
        "unexpected error code in: {value}"
    );
    assert!(
        value["message"]
            .as_str()
            .is_some_and(|message| !message.is_empty()),
        "error response must carry a message: {value}"
    );
}

/// 校准未装配时（KHAEN_CAL=off / 测试夹具默认）：cal_* 必须如实进 not_wired，
/// status.calibration 如实报 enabled=false，且 wired 不含 cal_*。
fn assert_calibration_disabled(response: &Value) {
    let wired = response["wired"].as_array().expect("wired array");
    for op in crate::control::cal::CAL_OPS {
        assert!(
            !wired.iter().any(|value| value.as_str() == Some(op)),
            "cal op {op} must not be reported wired when calibration is off: {response}"
        );
    }
    let not_wired = response["not_wired"].as_array().expect("not_wired array");
    for op in crate::control::cal::CAL_OPS {
        assert!(
            not_wired
                .iter()
                .any(|entry| entry["op"].as_str() == Some(op)),
            "cal op {op} must be listed in not_wired when calibration is off: {response}"
        );
    }
    assert_eq!(response["calibration"]["enabled"], json!(false));
    assert_eq!(response["calibration"]["mode"], json!("playback"));
    assert_eq!(response["calibration"]["real_capture"], json!(false));
}

fn text(value: &Value) -> String {
    value["engine_token"]
        .as_str()
        .expect("engine_token string")
        .to_string()
}

fn commit_token(harness: &mut Harness, token: &str) -> Value {
    harness.call_json(&json!({ "op": "commit", "engine_token": token }))
}

fn prepare_plan(harness: &mut Harness, plan: &std::path::Path, sha: &str) -> Value {
    harness.call_json(&json!({
        "op": "prepare",
        "plan_path": plan.display().to_string(),
        "plan_sha256": sha,
    }))
}

fn prepare_commit_identity(harness: &mut Harness) -> Value {
    let plan = identity_plan();
    let bytes = encode_plan(&plan);
    let file = TempPlan::new("prepare-commit", &bytes);
    harness.publish();
    let prepared = prepare_plan(harness, file.path(), &file.sha256());
    assert_ok(&prepared);
    let committed = commit_token(harness, &text(&prepared));
    assert_ok(&committed);
    harness.run_blocks(1);
    committed
}

/// 读一次 status（快照取数的默认入口）。
fn read_status(harness: &mut Harness) -> Value {
    harness.call_json(&json!({"op": "status"}))
}

/// 快照写者竞态的有界重试上限：正常一次就收敛（同一条命令块线程只写一份快照）。
const SNAPSHOT_RETRIES: usize = 8;

/// 反复取值直到满足 `expected`；每轮不满足就重发一份本测试线程的快照。
///
/// # 为什么需要它（快照槽有两个写者）
///
/// 写者一是本测试线程（`run_blocks` 末尾的 `publish` / 显式 `Harness::publish`），二是夹具里的
/// 假块线程（每条命令执行后发布一份）。块线程那份是在目标锁内采集的——**命令执行完、块边界
/// 之前**——却在放锁之后才写进快照槽（见 `test_support.rs` 的假块线程循环：`capture_snapshot`
/// 在锁内，写槽在锁外）。因此 status 可能读到两个方向上的旧值：
/// - 命令刚受理时块线程还没发布 → 读到上一条命令之前的快照（`requested_db` 之类还是旧值）；
/// - 本测试 `publish` 之后块线程那份后落地 → status 被打回命令/块边界之前
///   （`actual_version=null`、`switch_pending=true`、`mute`/总音量还是旧值）。
///
/// CI run 49107290966 的偶发红就是第二种（`left: Null, right: Number(1)`）；块线程自身的换图
/// 语义没有坏（`crates/host/src/engine.rs` 的 `SlotEngine::run_block`：块边界换图、本块从头用新图）。
///
/// # 为什么这样收敛是确定的
///
/// `Harness::publish` 按当前目标状态重新采集（块线程唯一的真源），重发一次就能覆盖任何后落地的
/// 旧快照；而读到旧快照本身说明块线程那次写已经落地（每条命令它只写一次），所以重发之后的下一次
/// 读一定是最新的。这里没有 sleep，也不是「跑到碰巧对上」：`expected` 不满足只可能来自旧快照，
/// 或者真的没生效——后者会在重试用尽后带着整份响应报出来，而不是抛一个 left/right 断言。
fn fetch_until(
    harness: &mut Harness,
    mut fetch: impl FnMut(&mut Harness) -> Value,
    expected: impl Fn(&Value) -> bool,
) -> Value {
    let mut value = fetch(harness);
    for _ in 0..SNAPSHOT_RETRIES {
        if expected(&value) {
            return value;
        }
        harness.publish();
        value = fetch(harness);
    }
    assert!(
        expected(&value),
        "the fixture never published the expected runtime state after {SNAPSHOT_RETRIES} republish(es): {value}"
    );
    value
}

/// 读一个由块线程快照派生的 op（如 `coeff` 的版本字段）直到 `expected` 满足（竞态见 [`fetch_until`]）。
fn call_until(harness: &mut Harness, request: &Value, expected: impl Fn(&Value) -> bool) -> Value {
    fetch_until(harness, |harness| harness.call_json(request), expected)
}

/// 跑一块再读 status（`fetch` 让 Unix socket 这类异步取数也能用同一套收敛）。
fn run_block_then_status_with(
    harness: &mut Harness,
    fetch: impl FnMut(&mut Harness) -> Value,
    expected: impl Fn(&Value) -> bool,
) -> Value {
    harness.run_blocks(1);
    fetch_until(harness, fetch, expected)
}

/// 跑一块再读 status：`expected` 用来确认取到的是「块边界之后」发布的快照（通常是块号）。
fn run_block_then_status(harness: &mut Harness, expected: impl Fn(&Value) -> bool) -> Value {
    run_block_then_status_with(harness, read_status, expected)
}

// ===========================================================================
// 协议层：错误码与能力上报
// ===========================================================================

#[test]
fn malformed_requests_get_stable_error_codes() {
    let mut harness = Harness::new();
    for (request, code) in [
        (r#"not json at all"#, error::BAD_REQUEST),
        ("", error::BAD_REQUEST),
        ("[]", error::BAD_REQUEST),
        ("{}", error::BAD_REQUEST),
        (r#"{"op":42}"#, error::BAD_REQUEST),
        (r#"{"op":"frobnicate"}"#, error::UNKNOWN_OP),
        (r#"{"op":"mute"}"#, error::BAD_REQUEST),
        (r#"{"op":"mute","mute":"yes"}"#, error::BAD_REQUEST),
        (r#"{"op":"prepare"}"#, error::BAD_REQUEST),
        (
            r#"{"op":"prepare","plan_path":"x.plan"}"#,
            error::BAD_REQUEST,
        ),
        (
            r#"{"op":"prepare","plan_path":42,"plan_sha256":"00"}"#,
            error::BAD_REQUEST,
        ),
        (r#"{"op":"commit"}"#, error::BAD_REQUEST),
        (r#"{"op":"commit","engine_token":42}"#, error::BAD_REQUEST),
        (r#"{"op":"abort","engine_token":null}"#, error::BAD_REQUEST),
        (r#"{"op":"surface"}"#, error::BAD_REQUEST),
        (
            r#"{"op":"surface","surface":"volume","data":[]}"#,
            error::NO_BASE_PLAN,
        ),
        (
            r#"{"op":"surface","surface":"frobnicate","data":{}}"#,
            error::BAD_REQUEST,
        ),
        (r#"{"op":"rollback"}"#, error::NO_HISTORY),
        (r#"{"op":"format"}"#, error::BAD_REQUEST),
    ] {
        let response = harness.call(request);
        assert_error(&response, code);
    }

    // 单行超过上限：控制核心自己也做长度检查（传输层还会在更前面丢弃并回错误）。
    let huge = format!(r#"{{"op":"status","pad":"{}"}}"#, "x".repeat(70_000));
    let response = harness.call(&huge);
    assert_error(&response, error::BAD_REQUEST);
    assert!(response["message"]
        .as_str()
        .expect("message")
        .contains("exceeds"));
}

fn expected_wired() -> Value {
    let mut wired = WIRED_OPS.to_vec();
    wired.extend(crate::control::command::MASTER_VOLUME_OPS);
    wired.extend(crate::control::test_tone::TEST_TONE_OPS);
    json!(wired)
}

#[test]
fn status_before_first_snapshot_is_honest() {
    let mut harness = Harness::new();
    let response = harness.call_json(&json!({"op": "status"}));
    assert_ok(&response);
    assert_eq!(response["runtime_state"], json!("starting"));
    assert_eq!(response["blocks"], Value::Null);
    assert_eq!(response["age_ms"], Value::Null);
    assert!(
        response["reasons"]["snapshot"].is_string(),
        "pending snapshot must have a reason: {response}"
    );
    // 能力列表不依赖快照：wired 完整、surfaces 全 true。
    assert_eq!(response["wired"], expected_wired());
    for surface in ["volume", "routing", "layout", "format", "mode"] {
        assert_eq!(
            response["surfaces"][surface],
            json!(true),
            "surface {surface}"
        );
    }
    assert!(response["surface_reasons"]
        .as_object()
        .expect("surface_reasons object")
        .is_empty());
    assert_calibration_disabled(&response);
}

#[test]
fn status_reports_snapshot_fields_capabilities_and_age() {
    let mut harness = Harness::new();
    harness.publish();
    let response = harness.call_json(&json!({"op": "status"}));
    assert_ok(&response);
    assert_eq!(
        response["protocol_version"],
        json!(khaen_host::control::PROTOCOL_VERSION)
    );
    // T403b：控制面能力——运行中的 rt-host 能解码的最高 plan ABI（daemon 用它做 v4 版本门）。
    assert_eq!(
        response["plan_abi_max"],
        json!(khaen_core::plan::PLAN_ABI_MAX),
        "{response}"
    );
    assert_eq!(response["runtime_state"], json!("running"));
    assert_eq!(response["blocks"], json!(0));
    assert_eq!(response["mute"], json!(false));
    assert_eq!(response["silent"], json!(false));
    assert_eq!(response["safe_mode"], json!(false));
    assert_eq!(response["mode"], json!("aes67"));
    // 没有已 commit 方案：readback 可读性为 false + 原因，不拿默认布局冒充当前值。
    assert_eq!(response["readback"]["available"], json!(false));
    assert!(response["readback"]["reason"].is_string(), "{response}");
    assert_eq!(response["wired"], expected_wired());
    assert_calibration_disabled(&response);
    // 没有已生效方案：图字段为 null 且必须给原因，不允许编数。
    assert_eq!(response["graph_id"], Value::Null);
    assert_eq!(response["actual_version"], Value::Null);
    assert_eq!(response["epoch"], Value::Null);
    for field in ["graph_id", "actual_version", "epoch"] {
        assert!(
            response["reasons"][field].is_string(),
            "field {field} must have a reason: {response}"
        );
    }
    // 格式与设备字段来自真实快照。
    assert_eq!(response["format"]["sample_rate"], json!(SAMPLE_RATE));
    assert_eq!(response["format"]["block_size"], json!(BLOCK_FRAMES));
    assert_eq!(response["format"]["channels"], json!(CHANNELS));
    assert_eq!(response["format"]["encoding"], json!("S24_3LE"));
    assert_eq!(response["control_format"], response["format"]);
    assert_eq!(response["format_mismatch"], json!(false));
    assert_eq!(response["device_restart_required"], json!(false));
    assert_eq!(response["device_state"], json!("present"));
    assert!(
        response["age_ms"].as_u64().is_some(),
        "age_ms must be a number"
    );
}

#[test]
fn status_age_grows_and_marks_stale_snapshots() {
    let mut harness = Harness::new();
    harness.publish_with_age(Duration::from_millis(5_000));
    let response = harness.call_json(&json!({"op": "status"}));
    assert_ok(&response);
    let age = response["age_ms"].as_u64().expect("age_ms");
    assert!(age >= 5_000, "age_ms must reflect capture time, got {age}");
    assert_eq!(response["stale"], json!(true));
    assert_eq!(response["snapshot_interval_ms"], json!(100));
}

#[test]
fn status_reports_absent_device_fail_closed() {
    let mut harness = Harness::new();
    harness.publish();
    harness
        .lifecycle_mut()
        .note_absent(1_234, "alsa pcm open failed: device absent");
    harness.publish();
    let response = harness.call_json(&json!({"op": "status"}));
    assert_ok(&response);
    assert_eq!(response["device_state"], json!("absent"));
    assert_eq!(response["absent_since"], json!(1_234));
    assert_eq!(response["safe_mode"], json!(true));
    assert_eq!(response["silent"], json!(true));
    assert!(response["reasons"]["safe_mode"].is_string());
}

// ===========================================================================
// mute / mode
// ===========================================================================

#[test]
fn mute_takes_effect_at_block_boundary_and_is_idempotent() {
    let mut harness = Harness::new();
    harness.publish();

    let first = harness.call_json(&json!({"op": "mute", "mute": true}));
    assert_ok(&first);
    assert_eq!(first["mute"], json!(true));
    assert_eq!(first["applied_block"], json!(1));
    assert_eq!(first["idempotent"], json!(false));

    // 块边界前状态诚实地还是旧的。
    let status = harness.call_json(&json!({"op": "status"}));
    assert_eq!(status["mute"], json!(false));
    assert_eq!(status["blocks"], json!(0));

    let status = run_block_then_status(&mut harness, |status| status["blocks"] == json!(1));
    assert_eq!(status["mute"], json!(true));
    assert_eq!(status["silent"], json!(true));
    assert_eq!(status["blocks"], json!(1));

    let repeat = harness.call_json(&json!({"op": "mute", "mute": true}));
    assert_eq!(repeat["idempotent"], json!(true));
    assert_eq!(repeat["applied_block"], json!(1));

    let unmute = harness.call_json(&json!({"op": "mute", "mute": false}));
    assert_ok(&unmute);
    assert_eq!(unmute["idempotent"], json!(false));
    assert_eq!(unmute["applied_block"], json!(2));
    let status = run_block_then_status(&mut harness, |status| status["blocks"] == json!(2));
    assert_eq!(status["mute"], json!(false));
}

#[test]
fn master_volume_takes_effect_at_block_boundary_and_reads_back() {
    let mut harness = Harness::new();
    harness.publish();

    // 默认 0 dB（不改变电平）。
    let status = harness.call_json(&json!({"op": "status"}));
    assert_eq!(status["master_volume_db"], json!(0.0));
    assert_eq!(status["master_volume_applied_block"], json!(0));
    assert_eq!(status["master_volume_gain"], json!(1.0));
    assert_eq!(status["master_volume_silent"], json!(false));

    let receipt = harness.call_json(&json!({"op": "master_volume", "db": -6.0}));
    assert_ok(&receipt);
    assert_eq!(receipt["op"], json!("master_volume"));
    assert_eq!(receipt["previous_db"], json!(0.0));
    assert_eq!(receipt["db"], json!(-6.0));
    assert_eq!(receipt["applied_block"], json!(1));
    assert_eq!(receipt["idempotent"], json!(false));
    assert_eq!(receipt["limit_db"], json!(0.0));
    assert_eq!(receipt["mute_floor_db"], json!(-60.0));

    // 块边界前：状态诚实地还是旧值（requested 已经受理；这里等块线程把这份状态发布出来）。
    let status = fetch_until(&mut harness, read_status, |status| {
        status["master_volume_requested_db"] == json!(-6.0)
    });
    assert_eq!(status["master_volume_db"], json!(0.0));
    assert_eq!(status["master_volume_requested_db"], json!(-6.0));

    let status = run_block_then_status(&mut harness, |status| status["blocks"] == json!(1));
    assert_eq!(status["master_volume_db"], json!(-6.0));
    assert_eq!(status["master_volume_applied_block"], json!(1));
    let gain = status["master_volume_gain"].as_f64().expect("gain");
    assert!((gain - 0.501_187_2).abs() < 1e-5, "gain {gain}");
    assert_eq!(status["blocks"], json!(1));

    // 同值幂等：返回同一生效块号，不排队。
    let repeat = harness.call_json(&json!({"op": "master_volume", "db": -6.0}));
    assert_ok(&repeat);
    assert_eq!(repeat["idempotent"], json!(true));
    assert_eq!(repeat["applied_block"], json!(1));

    // −60 dB = 静音（0 增益）；0 dB 回来仍是 0 dB。
    let floor = harness.call_json(&json!({"op": "master_volume", "db": -60.0}));
    assert_ok(&floor);
    let status = run_block_then_status(&mut harness, |status| status["blocks"] == json!(2));
    assert_eq!(status["master_volume_db"], json!(-60.0));
    assert_eq!(status["master_volume_gain"], json!(0.0));
    assert_eq!(status["master_volume_silent"], json!(true));
    let back = harness.call_json(&json!({"op": "master_volume", "db": 0.0}));
    assert_ok(&back);
    assert_eq!(back["db"], json!(0.0));
}

#[test]
fn master_volume_rejects_values_outside_minus_60_to_0_db() {
    let mut harness = Harness::new();
    harness.publish();

    // >0 dB：软件总音量上限恒为 0（D-030），显式拒绝而不是静默钳制。
    for db in [0.5f64, 1.0, 12.0] {
        let response = harness.call_json(&json!({"op": "master_volume", "db": db}));
        assert_error(&response, error::BAD_REQUEST);
        let message = response["message"].as_str().expect("message");
        assert!(
            message.contains("db") && message.contains("[-60, 0]"),
            "the message must name the field and the range: {message}"
        );
    }
    // <−60 dB：静音下限之外。
    for db in [-60.5f64, -61.0, -120.0] {
        let response = harness.call_json(&json!({"op": "master_volume", "db": db}));
        assert_error(&response, error::BAD_REQUEST);
    }
    // 字段缺失 / 类型不对 / null：都是 bad_request。
    for request in [
        json!({"op": "master_volume"}),
        json!({"op": "master_volume", "db": "-6"}),
        json!({"op": "master_volume", "db": null}),
        json!({"op": "master_volume", "db": true}),
    ] {
        let response = harness.call_json(&request);
        assert_error(&response, error::BAD_REQUEST);
    }
    // 越界请求不得改变当前值（不是“夹一下就算成功”）。
    let status = harness.call_json(&json!({"op": "status"}));
    assert_eq!(status["master_volume_db"], json!(0.0));
    assert_eq!(status["master_volume_requested_db"], json!(0.0));
}

#[test]
fn master_volume_and_mute_are_independent() {
    let mut harness = Harness::new();
    harness.publish();

    assert_ok(&harness.call_json(&json!({"op": "master_volume", "db": -12.0})));
    assert_ok(&harness.call_json(&json!({"op": "mute", "mute": true})));
    let status = run_block_then_status(&mut harness, |status| status["blocks"] == json!(1));
    assert_eq!(status["mute"], json!(true));
    assert_eq!(status["master_volume_db"], json!(-12.0));
    // 解除静音不会改动总音量，反之亦然。
    assert_ok(&harness.call_json(&json!({"op": "mute", "mute": false})));
    let status = run_block_then_status(&mut harness, |status| status["blocks"] == json!(2));
    assert_eq!(status["mute"], json!(false));
    assert_eq!(status["master_volume_db"], json!(-12.0));
    assert_ok(&harness.call_json(&json!({"op": "master_volume", "db": 0.0})));
    let status = run_block_then_status(&mut harness, |status| status["blocks"] == json!(3));
    assert_eq!(status["master_volume_db"], json!(0.0));
    assert_eq!(status["mute"], json!(false));
}

#[test]
fn mode_surface_switches_output_enable_at_block_boundary() {
    let mut harness = Harness::new();
    harness.publish();

    let prepared = harness.call_json(&json!({
        "op": "surface",
        "surface": "mode",
        "data": {"mode": "off"},
    }));
    assert_ok(&prepared);
    assert_eq!(prepared["surface"], json!("mode"));
    assert_eq!(prepared["mode"], json!("off"));
    assert_eq!(prepared["changed"], json!(true));
    assert_eq!(
        prepared["applies_to"],
        json!("control-plane engine (output enable)")
    );
    let token = text(&prepared);
    let committed = commit_token(&mut harness, &token);
    assert_ok(&committed);
    assert_eq!(committed["changed"], json!(true));
    assert_eq!(committed["applied_block"], json!(1));
    let status = run_block_then_status(&mut harness, |status| status["blocks"] == json!(1));
    assert_eq!(status["mode"], json!("off"));
    assert_eq!(status["mute"], json!(true));

    // 回到 aes67：解除静音。同值重复 -> changed=false、commit 为空操作。
    let prepared = harness.call_json(&json!({
        "op": "surface",
        "surface": "mode",
        "data": {"mode": "aes67"},
    }));
    assert_ok(&prepared);
    assert_eq!(prepared["changed"], json!(true));
    let committed = commit_token(&mut harness, &text(&prepared));
    assert_eq!(committed["applied_block"], json!(2));
    let status = run_block_then_status(&mut harness, |status| status["blocks"] == json!(2));
    assert_eq!(status["mode"], json!("aes67"));
    assert_eq!(status["mute"], json!(false));

    let same = harness.call_json(&json!({
        "op": "surface",
        "surface": "mode",
        "data": {"mode": "aes67"},
    }));
    assert_eq!(same["changed"], json!(false));
    let noop = commit_token(&mut harness, &text(&same));
    assert_eq!(noop["changed"], json!(false));
    assert_eq!(noop["applied_block"], Value::Null);

    // 未实现的采集源显式拒绝，不假装可选。
    let unsupported = harness.call_json(&json!({
        "op": "surface",
        "surface": "mode",
        "data": {"mode": "toslink"},
    }));
    assert_error(&unsupported, error::BAD_REQUEST);
    assert!(unsupported["message"]
        .as_str()
        .expect("message")
        .contains("not wired"));
}

// ===========================================================================
// prepare / commit / abort / inspect / coeff
// ===========================================================================

#[test]
fn prepare_then_commit_switches_graph_at_block_boundary() {
    let mut harness = Harness::new();
    let plan = identity_plan();
    let bytes = encode_plan(&plan);
    let file = TempPlan::new("identity", &bytes);
    harness.publish();

    let prepared = prepare_plan(&mut harness, file.path(), &file.sha256());
    assert_ok(&prepared);
    let token = text(&prepared);
    assert_eq!(token.len(), 32, "engine_token is 16+16 hex chars");
    assert!(token.chars().all(|character| character.is_ascii_hexdigit()));
    assert_eq!(prepared["planned_version"], json!(1));
    assert_eq!(prepared["graph_id"], json!(plan.graph_id_hex()));
    assert_eq!(prepared["admission"]["accepted"], json!(true));
    assert_eq!(
        prepared["admission"]["budget"]["plan_bytes"],
        json!(bytes.len())
    );

    let committed = commit_token(&mut harness, &token);
    assert_ok(&committed);
    assert_eq!(committed["applied_block"], json!(1));
    assert_eq!(committed["version"], json!(1));
    assert_eq!(committed["all_ack"], json!(true));
    assert_eq!(committed["graph_id"], prepared["graph_id"]);

    // 块边界前：图还没生效（status 如实报 null + switch_pending；readback 说明还没有已生效方案）。
    let status = fetch_until(&mut harness, read_status, |status| {
        status["switch_pending"] == json!(true)
    });
    assert_eq!(status["actual_version"], Value::Null);
    assert_eq!(status["switch_pending"], json!(true));
    assert_eq!(status["readback"]["available"], json!(true));
    assert_eq!(status["readback"]["source"], json!("base_plan"));

    // 跑一块 -> 图在本块入口生效（status 必须来自块边界之后发布的快照，见 fetch_until）。
    let status = run_block_then_status(&mut harness, |status| status["blocks"] == json!(1));
    assert_eq!(status["actual_version"], json!(1));
    assert_eq!(status["graph_id"], json!(plan.graph_id_hex()));
    assert_eq!(status["epoch"], json!(1));
    assert_eq!(status["blocks"], json!(1));
    assert_eq!(status["switch_pending"], json!(false));

    // readback：已生效方案的只读语义（不是系数确认）；只暴露 UI 当前值需要的小字段。
    let readback = &status["readback"];
    assert_eq!(readback["available"], json!(true), "{status}");
    assert_eq!(readback["source"], json!("base_plan"));
    assert_eq!(readback["sample_rate"], json!(SAMPLE_RATE));
    assert_eq!(readback["block_size"], json!(BLOCK_FRAMES));
    assert_eq!(readback["content"]["in_channels"], json!(CHANNELS));
    assert_eq!(readback["content"]["out_lanes"], json!(CHANNELS));
    assert_eq!(
        readback["content"]["folds"].as_array().map(Vec::len),
        Some(CHANNELS)
    );
    assert_eq!(readback["crossover"]["lanes"], json!(CHANNELS));
    assert_eq!(readback["crossover"]["filters"][0]["taps"], json!(1));
    assert_eq!(readback["matrix"]["rows"], json!(CHANNELS));
    assert_eq!(readback["matrix"]["cols"], json!(CHANNELS));
    assert_eq!(readback["matrix"]["decimation"], json!(1));
    assert_eq!(readback["protection"]["lanes"], json!(CHANNELS));
    assert_eq!(readback["protection"]["entries"][0]["gain_db"], json!(0.0));
    assert_eq!(readback["routing"]["dac_channels"], json!(CHANNELS));
    assert_eq!(
        readback["routing"]["routes"][0],
        json!({"lane": 0, "dac": 0})
    );
    assert!(
        readback["matrix"].get("coeffs").is_none(),
        "readback must not copy matrix coeffs"
    );
    assert!(
        readback["crossover"]["filters"][0].get("coeffs").is_none(),
        "readback must not copy FIR coeffs"
    );

    // coeff 报真实版本与可回滚列表（版本字段来自块线程快照：同样等它发布出来）。
    let coeff = call_until(&mut harness, &json!({"op": "coeff"}), |coeff| {
        coeff["version"] == json!(1)
    });
    assert_ok(&coeff);
    assert_eq!(coeff["version"], json!(1));
    assert_eq!(coeff["last_good_version"], json!(1));
    assert_eq!(coeff["graph_id"], json!(plan.graph_id_hex()));
    assert_eq!(coeff["applied_block"], json!(1));
    assert_eq!(coeff["available_versions"], json!([1]));
}

#[test]
fn prepare_commit_abi_v4_post_fir_plan_applies_at_block_boundary() {
    // T403b：控制面/控制核必须接受 ABI v4 plan（post_fir = 每 lane δ@D 延迟占位，D=4）。
    // prepare 走解码→准入→图编译；commit 在块边界换图；status 报 v4 plan 的 graph_id。
    let mut harness = Harness::new();
    let plan = post_fir_identity_plan(4);
    let bytes = encode_plan(&plan);
    assert_eq!(
        u16::from_le_bytes([bytes[8], bytes[9]]),
        4,
        "post_fir plan must encode as ABI v4"
    );
    let file = TempPlan::new("post-fir-v4", &bytes);
    harness.publish();

    let prepared = prepare_plan(&mut harness, file.path(), &file.sha256());
    assert_ok(&prepared);
    assert_eq!(prepared["graph_id"], json!(plan.graph_id_hex()));
    assert_eq!(prepared["admission"]["accepted"], json!(true));
    // matrix 全速率恒等延迟 0；crossover [1.0] 折叠；protection delay 0；post_fir δ@4 → 4。
    assert_eq!(prepared["admission"]["budget"]["latency_samples"], json!(4));
    assert_eq!(
        prepared["admission"]["budget"]["plan_bytes"],
        json!(bytes.len())
    );

    let committed = commit_token(&mut harness, &text(&prepared));
    assert_ok(&committed);
    assert_eq!(committed["graph_id"], json!(plan.graph_id_hex()));
    let status = run_block_then_status(&mut harness, |status| status["blocks"] == json!(1));
    assert_eq!(status["actual_version"], json!(1));
    assert_eq!(status["graph_id"], json!(plan.graph_id_hex()));
    assert_eq!(status["switch_pending"], json!(false));

    // v4 readback：post_fir 摘要（不复制系数数组）；v3 方案不出现该键。
    let readback = &status["readback"];
    assert_eq!(readback["post_fir"]["lanes"], json!(2));
    assert_eq!(readback["post_fir"]["latency_samples"], json!(4));
    assert_eq!(readback["post_fir"]["entries"][0]["taps"], json!(5));
    assert_eq!(readback["post_fir"]["entries"][0]["peak_index"], json!(4));
    assert_eq!(readback["post_fir"]["entries"][1]["lane"], json!(1));
}

#[test]
fn block_boundary_status_recovers_from_a_late_stale_snapshot() {
    // CI run 49107290966 的失败模式：假块线程在 commit 之后写的那份「块边界前」快照后落地，
    // status 于是回到 actual_version=null / switch_pending=true。这里让第一次取数就返回这样
    // 一份旧快照，验证 fetch_until 会重发本测试的快照、拿到块边界之后的状态，而不是把这个
    // 竞态丢给断言（本文件里只要断言的是块线程发布的状态，都走同一套收敛）。
    let mut harness = Harness::new();
    let plan = identity_plan();
    let bytes = encode_plan(&plan);
    let file = TempPlan::new("late-stale-snapshot", &bytes);
    harness.publish();
    let prepared = prepare_plan(&mut harness, file.path(), &file.sha256());
    assert_ok(&prepared);
    let committed = commit_token(&mut harness, &text(&prepared));
    assert_ok(&committed);

    // 块线程那份快照的内容：图只 stage 了、还没到块边界（switch_pending 为真）。
    let stale = fetch_until(&mut harness, read_status, |status| {
        status["switch_pending"] == json!(true)
    });
    assert_eq!(stale["actual_version"], Value::Null);
    assert_eq!(stale["switch_pending"], json!(true));

    let mut served = 0;
    let status = run_block_then_status_with(
        &mut harness,
        |harness: &mut Harness| {
            served += 1;
            // 第一次取数模拟「块线程那份旧快照后落地」。
            if served == 1 {
                stale.clone()
            } else {
                read_status(harness)
            }
        },
        |status| status["blocks"] == json!(1),
    );
    assert_eq!(status["actual_version"], json!(1));
    assert_eq!(status["graph_id"], json!(plan.graph_id_hex()));
    assert_eq!(status["switch_pending"], json!(false));
    assert_eq!(status["blocks"], json!(1));
}

#[test]
fn prepare_rejects_bad_files_sha_and_admission() {
    let mut harness = Harness::new();

    let missing = std::env::temp_dir().join("khaen-rt-host-control-definitely-missing.plan");
    let response = prepare_plan(&mut harness, &missing, "00");
    assert_error(&response, error::BAD_REQUEST);
    assert!(response["message"]
        .as_str()
        .expect("message")
        .contains("cannot read plan file"));

    let plan = identity_plan();
    let bytes = encode_plan(&plan);
    let file = TempPlan::new("sha-mismatch", &bytes);
    let response = prepare_plan(&mut harness, file.path(), &"0".repeat(64));
    assert_error(&response, error::BAD_REQUEST);
    assert!(response["message"]
        .as_str()
        .expect("message")
        .contains("sha256 mismatch"));

    let garbage = TempPlan::new("garbage", b"not an ABI v3 plan");
    let response = prepare_plan(&mut harness, garbage.path(), &garbage.sha256());
    assert_error(&response, error::BAD_REQUEST);
    assert!(response["message"]
        .as_str()
        .expect("message")
        .contains("cannot decode"));

    // 33 lane 超准入默认上限 32 -> admission_rejected（fail-closed）。
    let wide = wide_plan(33);
    let wide_file = TempPlan::new("wide", &encode_plan(&wide));
    let response = prepare_plan(&mut harness, wide_file.path(), &wide_file.sha256());
    assert_error(&response, error::ADMISSION_REJECTED);
    assert!(response["message"]
        .as_str()
        .expect("message")
        .contains("admission"));
}

#[test]
fn prepare_is_idempotent_for_same_plan_token() {
    let mut harness = Harness::new();
    let plan = identity_plan();
    let bytes = encode_plan(&plan);
    let file = TempPlan::new("idempotent", &bytes);

    let first = prepare_plan(&mut harness, file.path(), &file.sha256());
    assert_ok(&first);
    let second = prepare_plan(&mut harness, file.path(), &file.sha256());
    assert_eq!(first, second, "same token must return the same response");

    // 不同内容 -> 不同 token，但仍是同一个 planned_version（commit 前不消耗版本号）。
    let other = TempPlan::new("idempotent-other", &encode_plan(&variant_plan()));
    let third = prepare_plan(&mut harness, other.path(), &other.sha256());
    assert_ok(&third);
    assert_ne!(text(&third), text(&first));
    assert_eq!(third["planned_version"], first["planned_version"]);
}

#[test]
fn abort_and_commit_token_semantics() {
    let mut harness = Harness::new();
    // 没有草稿：commit/abort 都回 engine_token_invalid。
    assert_error(
        &commit_token(&mut harness, "deadbeef"),
        error::ENGINE_TOKEN_INVALID,
    );
    assert_error(
        &harness.call_json(&json!({"op": "abort", "engine_token": "deadbeef"})),
        error::ENGINE_TOKEN_INVALID,
    );

    let file = TempPlan::new("abort", &encode_plan(&identity_plan()));
    let prepared = prepare_plan(&mut harness, file.path(), &file.sha256());
    let token = text(&prepared);

    // 错 token 的 abort 不销毁草稿：之后用正确 token 还能 commit。
    let wrong = harness.call_json(&json!({"op": "abort", "engine_token": "beef"}));
    assert_error(&wrong, error::ENGINE_TOKEN_INVALID);
    let wrong_commit = commit_token(&mut harness, "beef");
    assert_error(&wrong_commit, error::ENGINE_TOKEN_INVALID);

    let aborted = harness.call_json(&json!({"op": "abort", "engine_token": token}));
    assert_ok(&aborted);
    assert_eq!(aborted["aborted"], json!(true));
    assert_error(
        &commit_token(&mut harness, &token),
        error::ENGINE_TOKEN_INVALID,
    );
    assert_error(
        &harness.call_json(&json!({"op": "abort", "engine_token": token})),
        error::ENGINE_TOKEN_INVALID,
    );
}

#[test]
fn coeff_before_any_plan_is_null_with_reasons() {
    let mut harness = Harness::new();
    harness.publish();
    let response = harness.call_json(&json!({"op": "coeff"}));
    assert_ok(&response);
    for field in ["version", "last_good_version", "graph_id", "applied_block"] {
        assert_eq!(response[field], Value::Null, "field {field}");
        assert!(
            response["reasons"][field].is_string(),
            "field {field} must carry a reason: {response}"
        );
    }
    assert_eq!(response["available_versions"], json!([]));
}

#[test]
fn inspect_is_read_only_and_reports_admission_and_compile() {
    let mut harness = Harness::new();
    harness.publish();
    let plan = identity_plan();
    let bytes = encode_plan(&plan);
    let file = TempPlan::new("inspect", &bytes);

    let response = harness.call_json(&json!({
        "op": "inspect",
        "plan_path": file.path().display().to_string(),
        "plan_sha256": file.sha256(),
    }));
    assert_ok(&response);
    assert_eq!(response["staged"], json!(false));
    assert_eq!(response["sha256"], json!(file.sha256()));
    assert_eq!(response["graph_id"], json!(plan.graph_id_hex()));
    assert_eq!(response["plan"]["block_size"], json!(BLOCK_FRAMES));
    assert_eq!(response["plan"]["sample_rate"], json!(SAMPLE_RATE));
    assert_eq!(response["admission"]["accepted"], json!(true));
    assert_eq!(response["compile"]["compiled"], json!(true));
    assert!(response["compile"]["latency_samples"].is_u64());

    // 只读：没有草稿（commit 回 token invalid），状态也没变。
    assert_error(
        &commit_token(&mut harness, "deadbeef"),
        error::ENGINE_TOKEN_INVALID,
    );
    let status = harness.call_json(&json!({"op": "status"}));
    assert_eq!(status["actual_version"], Value::Null);

    // sha 不符 / 不可解码 -> bad_request。
    let response = harness.call_json(&json!({
        "op": "inspect",
        "plan_path": file.path().display().to_string(),
        "plan_sha256": "0".repeat(64),
    }));
    assert_error(&response, error::BAD_REQUEST);
    let garbage = TempPlan::new("inspect-garbage", b"garbage");
    let response = harness.call_json(&json!({
        "op": "inspect",
        "plan_path": garbage.path().display().to_string(),
    }));
    assert_error(&response, error::BAD_REQUEST);

    // 准入拒绝仍然 ok:true（一次看到多个问题），但 accepted/compiled 如实为 false。
    let wide_file = TempPlan::new("inspect-wide", &encode_plan(&wide_plan(33)));
    let response = harness.call_json(&json!({
        "op": "inspect",
        "plan_path": wide_file.path().display().to_string(),
    }));
    assert_ok(&response);
    assert_eq!(response["admission"]["accepted"], json!(false));
    assert_eq!(response["compile"]["compiled"], json!(false));
    assert_eq!(
        response["compile"]["error_code"],
        json!(error::ADMISSION_REJECTED)
    );
    assert!(!response["admission"]["rejections"]
        .as_array()
        .expect("rejections")
        .is_empty());
}

// ===========================================================================
// surface：volume / routing / layout
// ===========================================================================

#[test]
fn surface_requires_a_committed_base_plan() {
    let mut harness = Harness::new();
    for request in [
        json!({"op": "surface", "surface": "volume", "data": {"gains_db": [{"lane": 0, "gain_db": -3.0}]}}),
        json!({"op": "surface", "surface": "routing", "data": {"routes": [[0, 0], [1, 1]]}}),
        json!({"op": "surface", "surface": "layout", "data": {"in_channels": 2, "out_lanes": 2, "folds": [[0, 0, 1.0], [1, 1, 1.0]]}}),
    ] {
        let response = harness.call_json(&request);
        assert_error(&response, error::NO_BASE_PLAN);
    }
}

#[test]
fn surface_volume_patch_applies_gain_at_block_boundary() {
    let mut harness = Harness::new();
    prepare_commit_identity(&mut harness);

    // 恒等方案的冲激响应：输出 = 输入（图执行器 identity 判据）。
    let size = BLOCK_FRAMES * CHANNELS;
    let mut impulse = vec![0.0f32; size];
    impulse[0] = 1.0;
    harness.run_block_input(&impulse);
    let output = harness.last_output();
    assert!(
        (output[0] - 1.0).abs() < 1e-6,
        "identity plan must pass lane 0"
    );
    assert!(output[1].abs() < 1e-6);

    // -6.0206 dB = 0.5 倍。
    let prepared = harness.call_json(&json!({
        "op": "surface",
        "surface": "volume",
        "data": {"gains_db": [{"lane": 0, "gain_db": -6.020_599_9}]},
    }));
    assert_ok(&prepared);
    assert_eq!(prepared["surface"], json!("volume"));
    assert_eq!(prepared["planned_version"], json!(2));
    let token = text(&prepared);
    let committed = commit_token(&mut harness, &token);
    assert_ok(&committed);
    // 前面已跑过一块（冲激响应），所以新图将在第 3 块入口生效。
    assert_eq!(committed["applied_block"], json!(3));
    harness.run_block_input(&impulse);
    let output = harness.last_output();
    assert!(
        (output[0] - 0.5).abs() < 0.01,
        "volume patch must scale lane 0 by 0.5, got {}",
        output[0]
    );
    // 两块已由 run_block_input 跑过（块号 3）：等块线程那份快照之后，再读块边界之后的状态。
    let status = fetch_until(&mut harness, read_status, |status| {
        status["blocks"] == json!(3)
    });
    assert_eq!(status["actual_version"], json!(2));
    assert_eq!(status["blocks"], json!(3));

    // 非法补丁：空表 / 未知 lane / 非有限值（JSON 里用字符串表达类型错误）。
    for data in [
        json!({"gains_db": []}),
        json!({"gains_db": [{"lane": 9, "gain_db": -3.0}]}),
        json!({"gains_db": [{"lane": 0, "gain_db": "loud"}]}),
        json!({"gains_db": [{"lane": -1, "gain_db": -3.0}]}),
    ] {
        let response =
            harness.call_json(&json!({"op": "surface", "surface": "volume", "data": data}));
        assert_error(&response, error::BAD_REQUEST);
    }
}

#[test]
fn surface_routing_and_layout_patches_change_the_running_graph() {
    let mut harness = Harness::new();
    prepare_commit_identity(&mut harness);
    let size = BLOCK_FRAMES * CHANNELS;
    let mut impulse = vec![0.0f32; size];
    impulse[0] = 1.0;

    // routing: lane 0 -> dac 1, lane 1 -> dac 0（交换）。
    let prepared = harness.call_json(&json!({
        "op": "surface",
        "surface": "routing",
        "data": {"routes": [[0, 1], [1, 0]], "dac_channels": 2},
    }));
    assert_ok(&prepared);
    assert_eq!(prepared["planned_version"], json!(2));
    let committed = commit_token(
        &mut harness,
        prepared["engine_token"].as_str().expect("token"),
    );
    assert_ok(&committed);
    harness.run_block_input(&impulse);
    let output = harness.last_output();
    assert!(output[0].abs() < 1e-6, "dac 0 must be silent after swap");
    assert!((output[1] - 1.0).abs() < 1e-6, "lane 0 must reach dac 1");

    // layout: 交换 content 折叠（in 0 -> lane 1），叠加在已交换的 routing 上 =
    // 冲激从 dac 0 出来。
    let prepared = harness.call_json(&json!({
        "op": "surface",
        "surface": "layout",
        "data": {
            "in_channels": 2,
            "out_lanes": 2,
            "folds": [[1, 0, 1.0], [0, 1, 1.0]],
        },
    }));
    assert_ok(&prepared);
    assert_eq!(prepared["planned_version"], json!(3));
    let committed = commit_token(
        &mut harness,
        prepared["engine_token"].as_str().expect("token"),
    );
    assert_ok(&committed);
    harness.run_block_input(&impulse);
    let output = harness.last_output();
    assert!(
        (output[0] - 1.0).abs() < 1e-6,
        "double swap must route lane 1 back to dac 0"
    );

    // routing 越界：dac 必须 < dac_channels；空表拒绝。
    for data in [
        json!({"routes": [[0, 2]], "dac_channels": 2}),
        json!({"routes": []}),
        json!({"routes": [[0]]}),
    ] {
        let response =
            harness.call_json(&json!({"op": "surface", "surface": "routing", "data": data}));
        assert_error(&response, error::BAD_REQUEST);
    }
}

// ===========================================================================
// rollback
// ===========================================================================

#[test]
fn rollback_requires_history_and_rolls_forward_with_a_new_version() {
    let mut harness = Harness::new();
    assert_error(
        &harness.call_json(&json!({"op": "rollback"})),
        error::NO_HISTORY,
    );

    // v1: 恒等；v2: lane0 -3 dB。
    let v1_plan = identity_plan();
    let v1_file = TempPlan::new("rollback-v1", &encode_plan(&v1_plan));
    harness.publish();
    let prepared = prepare_plan(&mut harness, v1_file.path(), &v1_file.sha256());
    assert_eq!(
        commit_token(&mut harness, &text(&prepared))["version"],
        json!(1)
    );
    harness.run_blocks(1);
    let v1_graph = v1_plan.graph_id_hex();

    let v2_plan = variant_plan();
    let v2_file = TempPlan::new("rollback-v2", &encode_plan(&v2_plan));
    let prepared = prepare_plan(&mut harness, v2_file.path(), &v2_file.sha256());
    assert_eq!(
        commit_token(&mut harness, &text(&prepared))["version"],
        json!(2)
    );
    harness.run_blocks(1);
    let coeff = harness.call_json(&json!({"op": "coeff"}));
    assert_eq!(coeff["available_versions"], json!([1, 2]));

    // 回滚 = 前进式提交：版本 3，历史不改写，内容来自版本 1。
    let rolled = harness.call_json(&json!({"op": "rollback"}));
    assert_ok(&rolled);
    assert_eq!(rolled["rolled_back_to"], json!(1));
    assert_eq!(rolled["planned_version"], json!(3));
    assert_eq!(rolled["graph_id"], json!(v1_graph));
    let committed = commit_token(&mut harness, &text(&rolled));
    assert_ok(&committed);
    assert_eq!(committed["version"], json!(3));
    let status = run_block_then_status(&mut harness, |status| status["blocks"] == json!(3));
    assert_eq!(status["actual_version"], json!(3));
    assert_eq!(status["graph_id"], json!(v1_graph));
    let coeff = harness.call_json(&json!({"op": "coeff"}));
    assert_eq!(coeff["available_versions"], json!([1, 2, 3]));

    // target = 当前版本 / 不存在版本 / 唯一版本时缺省回滚 -> bad_request。
    for request in [
        json!({"op": "rollback", "target": 3}),
        json!({"op": "rollback", "target": 99}),
    ] {
        assert_error(&harness.call_json(&request), error::BAD_REQUEST);
    }
}

#[test]
fn rollback_with_single_version_and_default_target_is_rejected() {
    let mut harness = Harness::new();
    let file = TempPlan::new("rollback-single", &encode_plan(&identity_plan()));
    harness.publish();
    let prepared = prepare_plan(&mut harness, file.path(), &file.sha256());
    commit_token(&mut harness, &text(&prepared));
    let response = harness.call_json(&json!({"op": "rollback"}));
    assert_error(&response, error::BAD_REQUEST);
    assert!(response["message"]
        .as_str()
        .expect("message")
        .contains("nothing to roll back"));
}

// ===========================================================================
// format
// ===========================================================================

#[test]
fn format_noop_and_control_plane_only_change_are_honest() {
    let mut harness = Harness::new();
    harness.publish();

    // 同格式：changed=false，commit 空操作。
    let same = harness.call_json(&json!({"op": "format", "sample_rate": SAMPLE_RATE}));
    assert_ok(&same);
    assert_eq!(same["changed"], json!(false));
    assert_eq!(same["device_restart_required"], json!(false));
    let noop = commit_token(&mut harness, &text(&same));
    assert_ok(&noop);
    assert_eq!(noop["changed"], json!(false));
    assert_eq!(noop["applied_block"], Value::Null);

    // 目标格式变更：两阶段只改控制面编译格式，数据面不动，如实报 device_restart_required。
    let changed = harness.call_json(&json!({"op": "format", "sample_rate": 96_000}));
    assert_ok(&changed);
    assert_eq!(changed["changed"], json!(true));
    assert_eq!(changed["device_restart_required"], json!(true));
    assert_eq!(changed["format"]["sample_rate"], json!(96_000));
    let committed = commit_token(&mut harness, &text(&changed));
    assert_ok(&committed);
    assert_eq!(committed["changed"], json!(true));
    assert_eq!(
        committed["applied_block"],
        Value::Null,
        "no data-plane block action happened"
    );
    assert_eq!(committed["pcm_reconfigured"], json!(false));
    assert_eq!(committed["device_restart_required"], json!(true));
    assert_eq!(committed["applies_to"], json!("control-plane engine"));

    harness.publish();
    let status = harness.call_json(&json!({"op": "status"}));
    assert_eq!(
        status["format"]["sample_rate"],
        json!(SAMPLE_RATE),
        "running data plane keeps its format"
    );
    assert_eq!(status["control_format"]["sample_rate"], json!(96_000));
    assert_eq!(status["format_mismatch"], json!(true));
    assert_eq!(status["device_restart_required"], json!(true));
    assert!(status["reasons"]["device_restart_required"].is_string());

    // 控制面按 96 kHz 编译：48 kHz 方案现在编译不过（bad_request，不静默接受）。
    let mismatched = TempPlan::new("format-48k", &encode_plan(&identity_plan()));
    let response = prepare_plan(&mut harness, mismatched.path(), &mismatched.sha256());
    assert_error(&response, error::BAD_REQUEST);

    // 96 kHz 方案可以准备，但 commit 必须如实回 not_applied（数据面格式不匹配）。
    let mut plan96 = identity_plan();
    plan96.sample_rate = 96_000;
    let file96 = TempPlan::new("format-96k", &encode_plan(&plan96));
    let prepared = prepare_plan(&mut harness, file96.path(), &file96.sha256());
    assert_ok(&prepared);
    let token = text(&prepared);
    let rejected = commit_token(&mut harness, &token);
    assert_error(&rejected, error::NOT_APPLIED);
    assert!(rejected["message"]
        .as_str()
        .expect("message")
        .contains("restart"));
    // 草稿仍在：可 abort（错 token 不销毁的同一语义）。
    let aborted = harness.call_json(&json!({"op": "abort", "engine_token": token}));
    assert_ok(&aborted);

    // 把控制面格式改回数据面格式：mismatch 清零，正常准备/提交换图恢复可用。
    let back = harness.call_json(&json!({"op": "format", "sample_rate": SAMPLE_RATE}));
    assert_eq!(back["changed"], json!(true));
    let committed = commit_token(&mut harness, &text(&back));
    assert_ok(&committed);
    assert_eq!(committed["device_restart_required"], json!(false));
    harness.publish();
    let status = harness.call_json(&json!({"op": "status"}));
    assert_eq!(status["format_mismatch"], json!(false));

    let file = TempPlan::new("format-recovered", &encode_plan(&identity_plan()));
    let prepared = prepare_plan(&mut harness, file.path(), &file.sha256());
    assert_ok(&prepared);
    assert_ok(&commit_token(&mut harness, &text(&prepared)));
    let status = run_block_then_status(&mut harness, |status| status["blocks"] == json!(1));
    // 版本号单调递增、不复用：两次 format commit 已消耗版本 1/2，这份方案是版本 3。
    assert_eq!(status["actual_version"], json!(3));
}

#[test]
fn format_rejects_invalid_targets() {
    let mut harness = Harness::new();
    for request in [
        json!({"op": "format", "sample_rate": 44_100}),
        json!({"op": "format", "chunksize": 999}),
        json!({"op": "format"}),
        json!({"op": "format", "sample_rate": "fast"}),
        json!({"op": "format", "sample_rate": -1}),
        json!({"op": "format", "chunksize": 70_000}),
    ] {
        assert_error(&harness.call_json(&request), error::BAD_REQUEST);
    }
}

// ===========================================================================
// 跨线程语义：命令超时 / 通道关闭 / bridge 空操作
// ===========================================================================

#[test]
fn command_without_block_loop_returns_not_applied() {
    // 接收端存在但没人消费：等 ack 超时 -> not_applied（不得假报成功）。
    let (command_tx, _command_rx) = std::sync::mpsc::channel();
    let snapshot = std::sync::Arc::new(std::sync::Mutex::new(None));
    let mut core = ControlCore::new(ControlCoreConfig {
        data_plane_format: test_config(),
        limits: khaen_host::AdmissionLimits::default(),
        commands: command_tx,
        snapshot,
        mode: RuntimeMode::Aes67,
        initial_plan: None,
        initial_version: 0,
        command_timeout: Duration::from_millis(100),
        calibration: None,
        channels: None,
        reconfigure: None,
        rt_purity: None,
    });
    let started = Instant::now();
    let response: Value =
        serde_json::from_str(&core.handle_line(r#"{"op":"mute","mute":true}"#)).expect("json");
    assert_error(&response, error::NOT_APPLIED);
    assert!(
        started.elapsed() >= Duration::from_millis(90),
        "must actually wait for the ack before giving up"
    );

    // 接收端已经关闭：立即回 not_applied，消息说明块循环不在跑。
    let (command_tx, command_rx) = std::sync::mpsc::channel();
    drop(command_rx);
    let snapshot = std::sync::Arc::new(std::sync::Mutex::new(None));
    let mut core = ControlCore::new(ControlCoreConfig {
        data_plane_format: test_config(),
        limits: khaen_host::AdmissionLimits::default(),
        commands: command_tx,
        snapshot,
        mode: RuntimeMode::Aes67,
        initial_plan: None,
        initial_version: 0,
        command_timeout: Duration::from_millis(100),
        calibration: None,
        channels: None,
        reconfigure: None,
        rt_purity: None,
    });
    let response: Value =
        serde_json::from_str(&core.handle_line(r#"{"op":"mute","mute":true}"#)).expect("json");
    assert_error(&response, error::NOT_APPLIED);
    assert!(response["message"]
        .as_str()
        .expect("message")
        .contains("not running"));
}

#[test]
fn disabled_bridge_is_a_no_op() {
    let mut runtime = fake_runtime();
    let mut bridge = ControlBridge::disabled();
    assert!(!bridge.enabled());
    let mut lifecycle = DeviceLifecycle::new();
    assert_eq!(bridge.poll_commands(&mut runtime, &mut lifecycle, 0), 0);
    bridge.maybe_publish(&runtime, &lifecycle);
    // 不 panic、不改变运行期状态即可。
    assert_eq!(runtime.blocks(), 0);
}

// ===========================================================================
// Runtime 适配层（ControlTarget for Runtime<P>）
// ===========================================================================

#[test]
fn control_target_runtime_applies_commands_and_rejects_format_mismatch() {
    let mut runtime = fake_runtime();
    let (command_tx, command_rx) = std::sync::mpsc::channel();
    let snapshot = std::sync::Arc::new(std::sync::Mutex::new(None));
    let mut bridge = ControlBridge::new(command_rx, std::sync::Arc::clone(&snapshot), 1);
    let mut lifecycle = DeviceLifecycle::new();
    bridge.publish(&runtime, &lifecycle);

    // mute：回执 applied_block=1，块边界后才生效。
    let (ack_tx, ack_rx) = std::sync::mpsc::channel();
    command_tx
        .send(ControlCommand::Mute {
            mute: true,
            ack: ack_tx,
        })
        .expect("queue mute");
    assert_eq!(bridge.poll_commands(&mut runtime, &mut lifecycle, 0), 1);
    match ack_rx.recv().expect("mute ack") {
        CommandReply::Mute {
            mute,
            applied_block,
            idempotent,
        } => {
            assert!(mute);
            assert_eq!(applied_block, 1);
            assert!(!idempotent);
        }
        other => panic!("unexpected reply: {other:?}"),
    }
    assert!(!runtime.muted(), "mute must not be applied before a block");
    runtime.run_block().expect("block");
    assert!(runtime.muted());

    // commit：控制线程编译草稿 -> 命令 -> 块边界换图。
    let plan = identity_plan();
    let draft = compile_plan_draft(
        &plan,
        &runtime.config().engine,
        &khaen_host::AdmissionLimits::default(),
        1,
    )
    .expect("compile draft");
    let (ack_tx, ack_rx) = std::sync::mpsc::channel();
    command_tx
        .send(ControlCommand::CommitPlan {
            draft,
            format: runtime.config().engine.clone(),
            ack: ack_tx,
        })
        .expect("queue commit");
    assert_eq!(bridge.poll_commands(&mut runtime, &mut lifecycle, 0), 1);
    match ack_rx.recv().expect("commit ack") {
        CommandReply::PlanApplied { applied_block } => assert_eq!(applied_block, 2),
        other => panic!("unexpected reply: {other:?}"),
    }
    runtime.run_block().expect("block");
    assert_eq!(runtime.graph_info().version, Some(1));
    assert_eq!(runtime.graph_info().applied_block, Some(2));

    // 快照反映真实引擎状态（bridge 命令后已发布）。
    bridge.publish(&runtime, &lifecycle);
    let snapshot = snapshot
        .lock()
        .expect("snapshot lock")
        .clone()
        .expect("snapshot");
    assert_eq!(snapshot.status.graph.version, Some(1));
    assert_eq!(snapshot.status.blocks, 2);
    assert_eq!(snapshot.format, test_config());

    // 格式不匹配（96 kHz 草稿）必须被块线程如实拒绝：不 stage、不改变正在跑的图。
    let mut plan96 = identity_plan();
    plan96.sample_rate = 96_000;
    let config96 = khaen_host::engine::EngineConfig {
        sample_rate: 96_000,
        ..test_config()
    };
    let draft96 = compile_plan_draft(
        &plan96,
        &config96,
        &khaen_host::AdmissionLimits::default(),
        2,
    )
    .expect("compile 96k draft");
    let (ack_tx, ack_rx) = std::sync::mpsc::channel();
    command_tx
        .send(ControlCommand::CommitPlan {
            draft: draft96,
            format: config96,
            ack: ack_tx,
        })
        .expect("queue mismatched commit");
    assert_eq!(bridge.poll_commands(&mut runtime, &mut lifecycle, 0), 1);
    match ack_rx.recv().expect("reject ack") {
        CommandReply::Rejected { code, message } => {
            assert_eq!(code, error::NOT_APPLIED);
            assert!(message.contains("not staged"));
            assert!(message.contains("channels_prepare"));
        }
        other => panic!("unexpected reply: {other:?}"),
    }
    assert_eq!(runtime.graph_info().version, Some(1));
}

// ===========================================================================
// 传输：内存双工（所有平台）
// ===========================================================================

#[test]
fn serve_connection_answers_one_line_per_request() {
    let mut harness = Harness::new();
    harness.publish();
    let core = harness.core();
    let responses = serve_in_memory(
        &core,
        b"{\"op\":\"status\"}\nnot json at all\n{\"op\":\"frobnicate\"}\n",
    );
    assert_eq!(responses.len(), 3);
    let status: Value = serde_json::from_str(&responses[0]).expect("status json");
    assert_eq!(status["ok"], json!(true));
    let bad: Value = serde_json::from_str(&responses[1]).expect("bad json");
    assert_eq!(bad["error"], json!(error::BAD_REQUEST));
    let unknown: Value = serde_json::from_str(&responses[2]).expect("unknown json");
    assert_eq!(unknown["error"], json!(error::UNKNOWN_OP));
    for response in &responses {
        assert!(!response.starts_with('\u{feff}'), "no BOM allowed");
        assert!(!response.contains('\n'), "one JSON object per line");
    }
}

#[test]
fn serve_connection_rejects_oversized_line_and_resyncs() {
    let mut harness = Harness::new();
    harness.publish();
    let core = harness.core();
    let mut input = Vec::new();
    input.extend_from_slice(
        format!(r#"{{"op":"status","pad":"{}"}}"#, "x".repeat(70_000)).as_bytes(),
    );
    input.push(b'\n');
    input.extend_from_slice(b"{\"op\":\"status\"}\n");
    let responses = serve_in_memory(&core, &input);
    assert_eq!(
        responses.len(),
        2,
        "oversized line -> one error, then resync"
    );
    let error_response: Value = serde_json::from_str(&responses[0]).expect("error json");
    assert_eq!(error_response["error"], json!(error::BAD_REQUEST));
    let status: Value = serde_json::from_str(&responses[1]).expect("status json");
    assert_eq!(status["ok"], json!(true));
}

#[test]
fn serve_connection_handles_final_line_without_newline() {
    let mut harness = Harness::new();
    harness.publish();
    let core = harness.core();
    let responses = serve_in_memory(&core, b"{\"op\":\"status\"}");
    assert_eq!(responses.len(), 1);
    let status: Value = serde_json::from_str(&responses[0]).expect("status json");
    assert_eq!(status["ok"], json!(true));
}

// ===========================================================================
// 传输：TCP 回环（所有平台；验证每连接一个处理线程 + 共享核心串行化）
// ===========================================================================

#[test]
fn tcp_loopback_serves_concurrent_clients_with_serialized_core() {
    use std::io::{BufRead, BufReader, BufWriter, Write};
    use std::net::{TcpListener, TcpStream};

    let mut harness = Harness::new();
    harness.publish();
    let core = harness.core();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let address = listener.local_addr().expect("local addr");
    let server_core = std::sync::Arc::clone(&core);
    let server = std::thread::spawn(move || {
        let mut handlers = Vec::new();
        for _ in 0..2 {
            let (stream, _) = listener.accept().expect("accept");
            let connection_core = std::sync::Arc::clone(&server_core);
            handlers.push(std::thread::spawn(move || {
                let write = stream.try_clone().expect("clone stream");
                let mut reader = BufReader::new(stream);
                let mut writer = BufWriter::new(write);
                serve_connection(&mut reader, &mut writer, &connection_core)
                    .expect("serve connection");
            }));
        }
        for handler in handlers {
            handler.join().expect("handler join");
        }
    });

    let clients: Vec<TcpStream> = (0..2)
        .map(|_| TcpStream::connect(address).expect("connect"))
        .collect();
    let mut client_threads = Vec::new();
    for client in clients {
        client_threads.push(std::thread::spawn(move || {
            let mut writer = client.try_clone().expect("clone client");
            let mut reader = BufReader::new(client);
            for _ in 0..3 {
                writer
                    .write_all(b"{\"op\":\"status\"}\n")
                    .expect("write request");
                writer.flush().expect("flush request");
                let mut line = String::new();
                reader.read_line(&mut line).expect("read response");
                let response: Value = serde_json::from_str(line.trim_end()).expect("response json");
                assert_eq!(response["ok"], json!(true), "response: {response}");
            }
        }));
    }
    for thread in client_threads {
        thread.join().expect("client join");
    }
    server.join().expect("server join");
}

// ===========================================================================
// 传输：Unix domain socket 端到端（cfg(unix)；Linux CI 覆盖）
// ===========================================================================

#[cfg(unix)]
fn unique_socket_path(tag: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "khaen-rt-host-control-{}-{tag}.sock",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    path
}

#[cfg(unix)]
#[test]
fn unix_socket_end_to_end_status_mute_prepare_commit() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    let mut harness = Harness::new();
    harness.publish();
    let path = unique_socket_path("e2e");
    let server = super::start(
        &ControlConfig {
            enabled: true,
            socket_path: path.clone(),
        },
        harness.core(),
    )
    .expect("start unix control server");
    assert_eq!(server.socket_path(), Some(path.as_path()));

    let stream = UnixStream::connect(&path).expect("connect unix socket");
    let mut writer = stream.try_clone().expect("clone stream");
    let mut reader = BufReader::new(stream);
    let mut call = |request: Value| -> Value {
        let line = request.to_string();
        writer.write_all(line.as_bytes()).expect("write request");
        writer.write_all(b"\n").expect("write newline");
        writer.flush().expect("flush request");
        let mut response = String::new();
        reader.read_line(&mut response).expect("read response");
        serde_json::from_str(response.trim_end()).expect("response json")
    };

    assert_ok(&call(json!({"op": "status"})));

    let mute = call(json!({"op": "mute", "mute": true}));
    assert_ok(&mute);
    assert_eq!(mute["applied_block"], json!(1));

    let plan = identity_plan();
    let bytes = encode_plan(&plan);
    let file = TempPlan::new("unix-e2e", &bytes);
    let prepared = call(json!({
        "op": "prepare",
        "plan_path": file.path().display().to_string(),
        "plan_sha256": file.sha256(),
    }));
    assert_ok(&prepared);
    let token = prepared["engine_token"]
        .as_str()
        .expect("engine token")
        .to_string();
    let committed = call(json!({"op": "commit", "engine_token": token}));
    assert_ok(&committed);
    assert_eq!(committed["version"], json!(1));

    // 块线程侧（本测试的假块线程）跑一块，图在块边界生效。
    // status 必须来自「块边界之后」发布的快照：假块线程命令后那份「块边界前」的快照可能后落地，
    // 把 status 打回块边界前（见 fetch_until 的竞态说明）——
    // 所以这里跑到生效可见为止，并断言块号推进与生效版本的关系。
    let status = run_block_then_status_with(
        &mut harness,
        |_: &mut Harness| call(json!({"op": "status"})),
        |status| status["blocks"] == json!(1),
    );
    assert_eq!(status["actual_version"], json!(1));
    assert_eq!(status["graph_id"], json!(plan.graph_id_hex()));
    assert_eq!(status["switch_pending"], json!(false));
    assert_eq!(status["blocks"], json!(1));
    assert_eq!(status["mute"], json!(true));

    // 错误请求不中断连接：坏 JSON 之后还能继续用同一连接。
    let bad = call(json!({"op": "frobnicate"}));
    assert_error(&bad, error::UNKNOWN_OP);
    assert_ok(&call(json!({"op": "status"})));

    drop(reader);
    drop(writer);
    drop(server);
    // Drop 时监听线程退出并移除 socket 文件。
    assert!(
        !path.exists(),
        "control socket file must be removed on shutdown"
    );
}

#[cfg(unix)]
#[test]
fn unix_socket_replaces_stale_file_and_refuses_live_listener() {
    use std::os::unix::net::{UnixListener, UnixStream};

    let mut harness = Harness::new();
    harness.publish();

    // 陈旧 socket 文件（没有监听者）：删掉重建，不该让会话起不来。
    let path = unique_socket_path("stale");
    std::fs::write(&path, b"stale socket file").expect("write stale file");
    let server = super::start(
        &ControlConfig {
            enabled: true,
            socket_path: path.clone(),
        },
        harness.core(),
    )
    .expect("stale socket file is replaced");
    let stream = UnixStream::connect(&path).expect("connect after stale replacement");
    drop(stream);
    drop(server);
    let _ = std::fs::remove_file(&path);

    // 活着的监听者：拒绝启动（避免两个 rt-host 抢同一个控制面）。
    let live_path = unique_socket_path("live");
    let live = UnixListener::bind(&live_path).expect("bind live listener");
    let err = super::start(
        &ControlConfig {
            enabled: true,
            socket_path: live_path.clone(),
        },
        harness.core(),
    )
    .expect_err("live listener must be refused");
    assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
    drop(live);
    let _ = std::fs::remove_file(&live_path);
}

// ===========================================================================
// 配置解析
// ===========================================================================

#[test]
fn control_config_parses_env_values() {
    assert_eq!(
        ControlConfig::parse(None, None).expect("default"),
        ControlConfig::default()
    );
    for off in ["off", "OFF", "0", "false", "False"] {
        let config = ControlConfig::parse(Some(off.to_string()), None).expect("off value");
        assert!(!config.enabled, "{off} must disable the control channel");
    }
    for on in ["on", "1", "true", "ON"] {
        let config = ControlConfig::parse(Some(on.to_string()), None).expect("on value");
        assert!(config.enabled, "{on} must enable the control channel");
    }
    let error = ControlConfig::parse(Some("maybe".to_string()), None).expect_err("bogus value");
    assert!(error.message().contains("KHAEN_CONTROL"));
    let error = ControlConfig::parse(None, Some(String::new())).expect_err("empty socket path");
    assert!(error.message().contains("KHAEN_CONTROL_SOCKET"));
    let custom = ControlConfig::parse(None, Some("/tmp/khaen-test.sock".to_string()))
        .expect("custom socket path");
    assert_eq!(
        custom.socket_path,
        std::path::PathBuf::from("/tmp/khaen-test.sock")
    );
}

/// T21 / D-037：rt_purity 报的是块线程登记的实测值（这里是夹具登记的值）；
/// 平台相关的调度/内存锁读数在非 Linux 上必须 supported=false + 原因，不许编数。
#[test]
fn rt_purity_reports_audio_thread_facts_and_block_window() {
    use crate::control::rt_purity::{AudioThreadFacts, MlockOutcome, RtPurityState, SchedOutcome};

    let purity = std::sync::Arc::new(RtPurityState::new());
    purity.install_audio_thread(AudioThreadFacts {
        tid: None,
        stack_bytes: Some(2 * 1024 * 1024),
        requested_priority: Some(80),
        sched: SchedOutcome::Applied,
        mlock: MlockOutcome::Applied,
        nominal_block_us: 2_667,
    });
    purity.record_block(
        1_000,
        Duration::from_micros(3_100),
        Duration::from_micros(80),
    );
    let (command_tx, _command_rx) = std::sync::mpsc::channel();
    let snapshot = std::sync::Arc::new(std::sync::Mutex::new(None));
    let mut core = ControlCore::new(ControlCoreConfig {
        data_plane_format: test_config(),
        limits: khaen_host::AdmissionLimits::default(),
        commands: command_tx,
        snapshot,
        mode: RuntimeMode::Aes67,
        initial_plan: None,
        initial_version: 0,
        command_timeout: Duration::from_millis(100),
        calibration: None,
        channels: None,
        reconfigure: None,
        rt_purity: Some(std::sync::Arc::clone(&purity)),
    });
    let status: Value =
        serde_json::from_str(&core.handle_line(r#"{"op":"status"}"#)).expect("json");
    let wired = status["wired"].as_array().expect("wired array");
    assert!(
        wired.iter().any(|op| op.as_str() == Some("rt_purity")),
        "rt_purity 接通时必须出现在 wired 里: {status}"
    );

    let report: Value =
        serde_json::from_str(&core.handle_line(r#"{"op":"rt_purity"}"#)).expect("json");
    assert_ok(&report);
    assert_eq!(report["op"], json!("rt_purity"));
    assert_eq!(report["platform"], json!(std::env::consts::OS));
    assert_eq!(report["audio_thread"]["supported"], json!(true));
    assert_eq!(
        report["audio_thread"]["stack"]["bytes"],
        json!(2 * 1024 * 1024)
    );
    assert_eq!(report["blocking"]["nominal_block_ms"], json!(2.667));
    assert_eq!(report["blocking"]["max_block_ms"], json!(3.1));
    assert_eq!(report["blocking"]["covered_ms"], json!(1_000));
    assert_eq!(report["blocking"]["blocks_over_budget"], json!(1));
    // 没有块线程发布快照：xrun 必须是 null + 原因，而不是 0。
    assert_eq!(report["xruns"]["output"], Value::Null);
    assert!(report["reasons"]["xruns"].as_str().is_some());
    assert!(report["audio_thread"]["scheduling"]["requested_priority"]
        .as_i64()
        .is_some());
    #[cfg(not(target_os = "linux"))]
    {
        // 非 Linux：/proc 不存在 -> supported=false + 原因，数值字段一律 null。
        assert_eq!(
            report["audio_thread"]["scheduling"]["supported"],
            json!(false)
        );
        assert_eq!(
            report["audio_thread"]["scheduling"]["priority"],
            Value::Null
        );
        assert!(report["audio_thread"]["scheduling"]["reason"]
            .as_str()
            .is_some());
        assert_eq!(
            report["audio_thread"]["memory_lock"]["supported"],
            json!(false)
        );
        assert_eq!(
            report["audio_thread"]["memory_lock"]["vmlck_kb"],
            Value::Null
        );
    }
    #[cfg(target_os = "linux")]
    {
        // 注意：install_audio_thread 在 tid 为 None 时会登记**调用线程**的 tid
        // （真实调用点是块线程自己，见 recovery.rs）。所以 Linux 上这里读得到真实
        // /proc 数据：supported=true、priority 有值、VmLck 有值——不是"没有 tid"。
        assert_eq!(
            report["audio_thread"]["scheduling"]["supported"],
            json!(true)
        );
        assert!(report["audio_thread"]["scheduling"]["priority"]
            .as_i64()
            .is_some());
        assert_eq!(
            report["audio_thread"]["memory_lock"]["supported"],
            json!(true)
        );
    }
}

/// 没有接通块线程探针槽：rt_purity 必须 unsupported + 原因，不能假报能力。
#[test]
fn rt_purity_without_probe_slot_is_unsupported() {
    let (command_tx, _command_rx) = std::sync::mpsc::channel();
    let snapshot = std::sync::Arc::new(std::sync::Mutex::new(None));
    let mut core = ControlCore::new(ControlCoreConfig {
        data_plane_format: test_config(),
        limits: khaen_host::AdmissionLimits::default(),
        commands: command_tx,
        snapshot,
        mode: RuntimeMode::Aes67,
        initial_plan: None,
        initial_version: 0,
        command_timeout: Duration::from_millis(100),
        calibration: None,
        channels: None,
        reconfigure: None,
        rt_purity: None,
    });
    let report: Value =
        serde_json::from_str(&core.handle_line(r#"{"op":"rt_purity"}"#)).expect("json");
    assert_error(&report, error::UNSUPPORTED);
    let status: Value =
        serde_json::from_str(&core.handle_line(r#"{"op":"status"}"#)).expect("json");
    let not_wired = status["not_wired"].as_array().expect("not_wired array");
    assert!(
        not_wired
            .iter()
            .any(|entry| entry["op"].as_str() == Some("rt_purity")),
        "未接通时 rt_purity 必须进 not_wired: {status}"
    );
}

// ===========================================================================
// T392：设备实际播放速率回读（status 的 device_rate / rate_asserted / rate_mismatch）
// ===========================================================================

/// 现场形态的 `/proc/asound/cards`（N150：MOTU UltraLite-mk5 在 card2）。
const RATE_CARDS: &str = " 0 [HDMI           ]: HDA-Intel - HDA Intel HDMI\n 2 [UltraLitemk5   ]: USB-Audio - UltraLite mk5\n";
/// 现场设备名：只有 `hw:` 直连写法能映射到 `/proc/asound` 的 PCM 节点。
const RATE_DEVICE: &str = "hw:CARD=UltraLitemk5,DEV=0";

/// 造一棵 `/proc/asound` fixture 根（并行安全：目录名带 pid + 原子计数）。
fn rate_fixture(tag: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let root = std::env::temp_dir().join(format!(
        "khaen-rt-host-rate-{}-{tag}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("fixture root");
    for (relative, text) in files {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("fixture dir");
        }
        std::fs::write(&path, text).expect("fixture file");
    }
    root
}

/// 一个只带 status 的控制核心：手写快照（FakeTarget 的 plan_rate=48000）+ 注入的只读探测。
fn rate_core(
    probe: std::sync::Arc<DeviceRateProbe>,
    supervisor: Option<(u32, bool)>,
) -> ControlCore {
    let mut snapshot = capture_snapshot(
        &FakeTarget::new(test_config()),
        &DeviceLifecycle::new(),
        None,
    );
    if let Some((rate, asserted)) = supervisor {
        // 监督器接线：它自报的回读值与断言口径（本任务不改它的语义）。
        snapshot.status.device_rate = Some(rate);
        snapshot.status.rate_asserted = asserted;
        snapshot.status.device.device_rate = Some(rate);
        snapshot.status.device.rate_asserted = asserted;
    }
    let (commands, _commands_rx) = std::sync::mpsc::channel();
    ControlCore::new(ControlCoreConfig {
        data_plane_format: test_config(),
        limits: khaen_host::AdmissionLimits::default(),
        commands,
        snapshot: std::sync::Arc::new(std::sync::Mutex::new(Some(snapshot))),
        mode: RuntimeMode::Aes67,
        initial_plan: None,
        initial_version: 0,
        command_timeout: Duration::from_secs(1),
        calibration: None,
        channels: None,
        reconfigure: None,
        rt_purity: None,
    })
    .with_device_rate(probe)
}

/// 发一次 status 并解析成 JSON。
fn rate_status(core: &mut ControlCore) -> Value {
    serde_json::from_str(&core.handle_line(r#"{"op":"status"}"#)).expect("status json")
}

/// T392：读到 48000 Hz == plan 48000 Hz -> device_rate/rate_asserted 断言成功（来源 hw_params）。
#[test]
fn status_asserts_the_device_rate_read_from_proc_asound() {
    let root = rate_fixture(
        "asserted",
        &[
            ("cards", RATE_CARDS),
            (
                "card2/pcm0p/sub0/hw_params",
                "access: MMAP_INTERLEAVED\nformat: S32_LE\nchannels: 22\nrate: 48000 (48000/1)\n",
            ),
        ],
    );
    let probe = std::sync::Arc::new(
        DeviceRateProbe::new(RATE_DEVICE, Some(root.clone())).with_refresh(Duration::ZERO),
    );
    let mut core = rate_core(std::sync::Arc::clone(&probe), None);
    let status = rate_status(&mut core);
    assert_eq!(status["plan_rate"], json!(48_000));
    assert_eq!(status["device_rate"], json!(48_000));
    assert_eq!(status["rate_asserted"], json!(true));
    assert_eq!(status["rate_mismatch"], Value::Null);
    assert_eq!(status["rate_readback"]["provenance"], json!("proc_asound"));
    assert_eq!(status["rate_readback"]["source"], json!("hw_params"));
    assert_eq!(status["rate_readback"]["card"], json!(2));
    assert_eq!(status["rate_readback"]["pcm"], json!(0));
    assert_eq!(status["rate_readback"]["reason"], Value::Null);
    assert!(status["reasons"]["device_rate"].is_null(), "{status}");
    // 非 RT：结论变化时只打一行，且点名速率。
    let log = probe.last_log().expect("one readback log line");
    assert!(log.contains("48000 Hz"), "{log}");
    assert_eq!(probe.log_lines(), 1);
    // 再取一次 status：结论没变，不重复打日志（daemon 多秒轮询不刷屏）。
    let again = rate_status(&mut core);
    assert_eq!(again["device_rate"], json!(48_000));
    assert_eq!(probe.log_lines(), 1);
    std::fs::remove_dir_all(&root).expect("cleanup");
}

/// T392：设备被外部改到 192 kHz -> rate_asserted=false + rate_mismatch 点名两个数值 + 一行日志。
#[test]
fn status_reports_a_device_rate_mismatch_with_both_numbers() {
    let root = rate_fixture(
        "mismatch",
        &[
            ("cards", RATE_CARDS),
            (
                "card2/pcm0p/sub0/hw_params",
                "channels: 22\nrate: 192000 (192000/1)\n",
            ),
        ],
    );
    let probe = std::sync::Arc::new(
        DeviceRateProbe::new(RATE_DEVICE, Some(root.clone())).with_refresh(Duration::ZERO),
    );
    let mut core = rate_core(std::sync::Arc::clone(&probe), None);
    let status = rate_status(&mut core);
    assert_eq!(status["plan_rate"], json!(48_000));
    assert_eq!(status["device_rate"], json!(192_000));
    assert_eq!(status["rate_asserted"], json!(false));
    assert_eq!(
        status["rate_mismatch"],
        json!({ "device": 192_000, "plan": 48_000 })
    );
    // 可诊断：reasons 点名两个数值（daemon 把这段文本原样带给用户）。
    let reason = status["reasons"]["rate_asserted"]
        .as_str()
        .expect("rate_asserted reason");
    assert!(reason.contains("192000"), "{reason}");
    assert!(reason.contains("48000"), "{reason}");
    let log = probe.last_log().expect("one readback log line");
    assert!(log.contains("192000") && log.contains("48000"), "{log}");
    std::fs::remove_dir_all(&root).expect("cleanup");
}

/// T392：只有 stream0（hw_params 报 closed）时兜底读到速率。
#[test]
fn status_falls_back_to_stream0_when_hw_params_is_closed() {
    let root = rate_fixture(
        "stream0",
        &[
            ("cards", RATE_CARDS),
            ("card2/pcm0p/sub0/hw_params", "closed\n"),
            (
                "card2/stream0",
                "MOTU UltraLite mk5 at usb-0000:00:14.0-1, high speed : USB Audio\n\nPlayback:\n  Status: Running\n    Momentary freq = 48000 Hz (0x6.0000)\n",
            ),
        ],
    );
    let mut core = rate_core(
        std::sync::Arc::new(
            DeviceRateProbe::new(RATE_DEVICE, Some(root.clone())).with_refresh(Duration::ZERO),
        ),
        None,
    );
    let status = rate_status(&mut core);
    assert_eq!(status["device_rate"], json!(48_000));
    assert_eq!(status["rate_asserted"], json!(true));
    assert_eq!(status["rate_readback"]["source"], json!("stream0"));
    std::fs::remove_dir_all(&root).expect("cleanup");
}

/// T392：读不到（本平台没有 /proc/asound，例如 Windows 开发机）-> null/false + 原因，**不编**。
#[test]
fn status_without_a_readback_source_reports_null_and_a_reason() {
    let probe =
        std::sync::Arc::new(DeviceRateProbe::new(RATE_DEVICE, None).with_refresh(Duration::ZERO));
    let mut core = rate_core(std::sync::Arc::clone(&probe), None);
    let status = rate_status(&mut core);
    assert_eq!(status["device_rate"], Value::Null);
    assert_eq!(status["rate_asserted"], json!(false));
    // 读不到不许变成“不一致”（未知 != 不匹配）。
    assert_eq!(status["rate_mismatch"], Value::Null);
    assert_eq!(status["rate_readback"]["provenance"], Value::Null);
    let reason = status["rate_readback"]["reason"]
        .as_str()
        .expect("readback reason");
    assert!(reason.contains("/proc/asound"), "{reason}");
    assert!(status["reasons"]["device_rate"].is_string(), "{status}");
    let log = probe.last_log().expect("one readback log line");
    assert!(log.contains("unavailable"), "{log}");
}

/// T392：设备名不是 `hw:` / 卡在 cards 里但 PCM 节点读不到 -> null + 点名原因（如实失败）。
#[test]
fn status_reports_why_the_device_rate_cannot_be_read() {
    let root = rate_fixture("absent", &[("cards", RATE_CARDS)]);
    let mut core = rate_core(
        std::sync::Arc::new(
            DeviceRateProbe::new("default", Some(root.clone())).with_refresh(Duration::ZERO),
        ),
        None,
    );
    let status = rate_status(&mut core);
    assert_eq!(status["device_rate"], Value::Null);
    let reason = status["rate_readback"]["reason"]
        .as_str()
        .expect("readback reason");
    assert!(reason.contains("hw:"), "{reason}");

    let mut core = rate_core(
        std::sync::Arc::new(
            DeviceRateProbe::new(RATE_DEVICE, Some(root.clone())).with_refresh(Duration::ZERO),
        ),
        None,
    );
    let status = rate_status(&mut core);
    assert_eq!(status["device_rate"], Value::Null);
    let reason = status["rate_readback"]["reason"]
        .as_str()
        .expect("readback reason");
    assert!(reason.contains("hw_params"), "{reason}");
    assert!(reason.contains("stream0"), "{reason}");
    std::fs::remove_dir_all(&root).expect("cleanup");
}

/// T392：设备监督器接线时以它的口径为准（探测不被采信，也不去读 /proc）。
#[test]
fn status_keeps_the_device_supervisor_readback_when_it_is_wired() {
    // fixture 说 48000，但监督器回读 48000 且“连续稳定回读还没凑齐”（asserted=false）：
    // 接线时保持监督器口径（本任务不改它的断言语义），不拿探测把 false 改成 true。
    let root = rate_fixture(
        "supervisor",
        &[
            ("cards", RATE_CARDS),
            ("card2/pcm0p/sub0/hw_params", "rate: 48000 (48000/1)\n"),
        ],
    );
    let probe = std::sync::Arc::new(
        DeviceRateProbe::new(RATE_DEVICE, Some(root.clone())).with_refresh(Duration::ZERO),
    );
    let mut core = rate_core(std::sync::Arc::clone(&probe), Some((48_000, false)));
    let status = rate_status(&mut core);
    assert_eq!(status["plan_rate"], json!(48_000));
    assert_eq!(status["device_rate"], json!(48_000));
    assert_eq!(status["rate_asserted"], json!(false));
    assert_eq!(status["rate_mismatch"], Value::Null);
    assert_eq!(
        status["rate_readback"]["provenance"],
        json!("device_supervisor")
    );
    // 监督器负责时不去读 /proc：探测一次都没被触发。
    assert_eq!(probe.log_lines(), 0);
    std::fs::remove_dir_all(&root).expect("cleanup");
}

/// T392：还没有快照（方案速率未知）时仍如实回读设备速率，但**不许断言**。
#[test]
fn status_without_a_snapshot_still_reports_the_read_rate_but_never_asserts() {
    let root = rate_fixture(
        "no-snapshot",
        &[
            ("cards", RATE_CARDS),
            ("card2/pcm0p/sub0/hw_params", "rate: 48000 (48000/1)\n"),
        ],
    );
    let (commands, _commands_rx) = std::sync::mpsc::channel();
    let snapshot: SharedSnapshot = std::sync::Arc::new(std::sync::Mutex::new(None));
    let mut core = ControlCore::new(ControlCoreConfig {
        data_plane_format: test_config(),
        limits: khaen_host::AdmissionLimits::default(),
        commands,
        snapshot,
        mode: RuntimeMode::Aes67,
        initial_plan: None,
        initial_version: 0,
        command_timeout: Duration::from_secs(1),
        calibration: None,
        channels: None,
        reconfigure: None,
        rt_purity: None,
    })
    .with_device_rate(std::sync::Arc::new(
        DeviceRateProbe::new(RATE_DEVICE, Some(root.clone())).with_refresh(Duration::ZERO),
    ));
    let status = rate_status(&mut core);
    assert_eq!(status["runtime_state"], json!("starting"));
    assert_eq!(status["device_rate"], json!(48_000));
    assert_eq!(status["rate_asserted"], json!(false));
    assert_eq!(status["rate_mismatch"], Value::Null);
    std::fs::remove_dir_all(&root).expect("cleanup");
}
