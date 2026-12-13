//! T42 用户静音意图恢复：`/api/mute` 与 `PUT /api/volume {muted}` 持久化**用户意图**，
//! rt-host（重新）启动后由看门狗在**方案重推完成**（`plan_watch.in_sync`）且安全门放行之后
//! 恢复；设备缺失/安全故障时保持 fail-closed。
//!
//! 不 mock 控制通道：注入 `FakeTransport`（与生产同一条行协议/重试语义），它的 `status` 会
//! 回读 `mute` op 改过的用户静音标志，所以“恢复 -> 回读变化”是真被验证的。

mod support;

use std::time::{Duration, Instant};

use serde_json::{json, Value};
use support::host_link_fake::{rt_status_document, FakeTransport};
use support::{injected_link, spawn_at_with_link, spawn_with_link, TempStateDir};

fn engine_link(
    transport: &std::sync::Arc<FakeTransport>,
) -> std::sync::Arc<khaen_daemon::host_link::HostLink> {
    injected_link(std::sync::Arc::clone(transport))
}

/// 建一份 model.json（`desired_mute` 持久化的前置条件：daemon 不为了一个开关凭空造模型文件）。
fn seed_model(server: &support::TestServer) {
    server
        .state
        .model()
        .save(khaen_daemon::model::Model::empty(2))
        .expect("seed model.json");
}

/// 让方案看门狗报告 in_sync：记录“最后一次成功下发的 graph_id”，再跑一轮真实的 tick。
///
/// 这就是“方案重推完成”的判据（引擎自报 graph == daemon 最后成功下发的那份）。
fn mark_plan_in_sync(server: &support::TestServer) {
    server.state.record_applied_plan("cafebabe0011");
    let mut watch = khaen_daemon::plan_watch::WatchLoop::new(
        khaen_daemon::plan_watch::PlanWatchConfig::enabled(),
    );
    watch.tick(&server.state, Instant::now());
    let status = server.state.plan_watch_status();
    assert_eq!(
        status["in_sync"],
        json!(true),
        "fixture must report the engine in sync: {status}"
    );
}

/// 通过真实 REST 入口表达用户意图（`POST /api/mute`），并断言落盘成功。
async fn set_desired(server: &support::TestServer, mute: bool) -> Value {
    let body = format!(r#"{{"mute":{mute}}}"#);
    let response = support::request_json(server, "POST", "/api/mute", &body).await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let value = response.json();
    assert_eq!(
        value["persisted"],
        json!(true),
        "the user mute intent must be persisted: {value}"
    );
    value
}

/// 直接写配置里的开关（等价“用户以前写过这个值”）。
///
/// T47 起 `POST /api/mute {mute:false}` 在设备不健康时会**正当拒绝**（409
/// E_MUTE_BLOCKED_BY_DEVICE，且不发任何请求），所以“设备坏着但配置里写着要出声”这种前置条件
/// 只能从持久化路径构造。入口拒绝行为由 `tests/mute_recovery.rs` 覆盖。
fn seed_switch(server: &support::TestServer, mute: bool) {
    assert_eq!(
        server
            .state
            .model()
            .set_desired_mute(mute)
            .expect("seed the persisted mute switch"),
        Some(mute),
        "model.json must exist before seeding the switch"
    );
}

fn restore_status(server: &support::TestServer) -> Value {
    server.state.mute_restore_status()
}

/// 控制通道上最后一次 `mute` op 的请求体（回执/回读核对之后 `calls` 末尾可能是 `status`）。
fn last_mute_call(transport: &FakeTransport) -> Value {
    transport
        .calls()
        .into_iter()
        .rev()
        .find(|call| call["op"] == json!("mute"))
        .expect("expected a mute op on the control channel")
}

#[tokio::test]
async fn persisted_unmute_intent_is_restored_after_a_restart_with_a_checked_receipt() {
    let transport = FakeTransport::with_rt_status(rt_status_document());
    let server = spawn_with_link(engine_link(&transport), None).await;
    seed_model(&server);
    mark_plan_in_sync(&server);

    // 用户之前明确“不要静音”（真实 REST 入口 -> 落盘 model.json）。
    set_desired(&server, false).await;
    assert_eq!(server.state.model().desired_mute(), Some(false));
    let user_ops = transport.op_count("mute");
    assert_eq!(user_ops, 1, "the user request itself is one mute op");

    // rt-host 重启：KHAEN_START_MUTED=1 -> fail-closed 静音，方案稍后由看门狗推回。
    transport.simulate_engine_restart_muted();
    let line = khaen_daemon::mute_restore::restore_once(&server.state).expect("restore must run");
    assert!(
        line.contains("mute=false") && line.contains("readback confirmed"),
        "the log line must say what was confirmed: {line}"
    );

    // 只发了一次 mute=false，且回执/回读都被核对过（status 回读已变 false）。
    assert_eq!(transport.op_count("mute"), user_ops + 1);
    let last = last_mute_call(&transport);
    assert_eq!(
        last["mute"],
        json!(false),
        "the restore must unmute: {last}"
    );
    let status = restore_status(&server);
    assert_eq!(status["restore_state"], json!("restored"), "{status}");
    assert_eq!(status["desired_mute"], json!(false), "{status}");
    assert_eq!(status["actual_mute"], json!(false), "{status}");
    assert!(status["blocked_reason"].is_null(), "{status}");

    // 再跑一轮：一致 -> 一个请求都不发（幂等）。
    assert_eq!(
        khaen_daemon::mute_restore::restore_once(&server.state),
        None
    );
    assert_eq!(transport.op_count("mute"), user_ops + 1);
}

#[tokio::test]
async fn persisted_muted_intent_after_a_restart_sends_no_request_at_all() {
    let transport = FakeTransport::with_rt_status(rt_status_document());
    let server = spawn_with_link(engine_link(&transport), None).await;
    seed_model(&server);
    mark_plan_in_sync(&server);

    set_desired(&server, true).await;
    transport.simulate_engine_restart_muted();
    let before = transport.op_count("mute");

    let line = khaen_daemon::mute_restore::restore_once(&server.state);
    assert!(line.is_none(), "nothing to do, nothing to log: {line:?}");
    assert_eq!(
        transport.op_count("mute"),
        before,
        "a persisted muted intent must not send any request"
    );
    let status = restore_status(&server);
    assert_eq!(status["restore_state"], json!("restored"), "{status}");
    assert_eq!(status["desired_mute"], json!(true));
    assert_eq!(status["actual_mute"], json!(true));
}

#[tokio::test]
async fn a_missing_device_blocks_the_unmute_and_records_the_reason() {
    let mut document = rt_status_document();
    document["runtime_state"] = json!("muted");
    document["safe_mode"] = json!(true);
    document["device_state"] = json!("absent");
    document["device"]["state"] = json!("absent");
    document["absent_since"] = json!(1234);
    let transport = FakeTransport::with_rt_status(document);
    let server = spawn_with_link(engine_link(&transport), None).await;
    seed_model(&server);
    mark_plan_in_sync(&server);

    seed_switch(&server, false);
    transport.simulate_engine_restart_muted();
    let before = transport.op_count("mute");

    assert_eq!(
        khaen_daemon::mute_restore::restore_once(&server.state),
        None
    );
    assert_eq!(
        transport.op_count("mute"),
        before,
        "the device is absent: no unmute request may go out"
    );
    let status = restore_status(&server);
    assert_eq!(status["restore_state"], json!("blocked"), "{status}");
    assert_eq!(
        status["restore_basis"],
        json!("config"),
        "the switch is persisted: the basis must say so: {status}"
    );
    let reason = status["blocked_reason"].as_str().expect("a blocked reason");
    assert!(
        reason.contains("absent"),
        "the reason must name the missing device: {reason}"
    );
}

/// 缺陷 2（2026-12-13 四步 E2E 实测）：measure job 让 rt-host 重启后，现场是**顶层
/// `device_state=present` + `output_started=true` + 块照常出**，只有**嵌套** `device.state=absent`
/// —— 那是未配置（`KHAEN_DEVICE_ID` 未设置）的速率监督器。旧判据把嵌套 absent 当"设备不在"，
/// 于是每次重启后的自动静音恢复都被误判 blocked（用户："重启后没声音"，只能人工发 mute op）。
/// 现在硬件存在性只看顶层 device_state：这条路径必须恢复、且真的发出 mute=false。
#[tokio::test]
async fn an_unconfigured_rate_supervisor_does_not_block_the_restore() {
    // 字段形状 = evidence/11（顶层 present / output_started=true；嵌套监督器未配置 -> 恒 absent）。
    let mut document = rt_status_document();
    document["device"] = json!({
        "state": "absent",
        "plan_rate": 48000,
        "device_rate": null,
        "rate_asserted": false,
        "last_error": null,
        "attempts": 0,
        "since_ms": 0
    });
    document["device_state"] = json!("present");
    document["output_started"] = json!(true);
    let transport = FakeTransport::with_rt_status(document);
    let server = spawn_with_link(engine_link(&transport), None).await;
    seed_model(&server);
    mark_plan_in_sync(&server);
    // "配置里写着要出声"从持久化路径构造（与 tests/mute_restore.rs 的其它前置条件同一做法）：
    // 本用例只关心 restore 判据。（T72 起 /api/mute 的设备健康门也不再因 rate_asserted=false
    // 拒绝 —— 未接线的速率监督器不是硬件判据，见 tests/device_health.rs。）
    seed_switch(&server, false);
    transport.simulate_engine_restart_muted();
    let before = transport.op_count("mute");

    let line = khaen_daemon::mute_restore::restore_once(&server.state)
        .expect("an unconfigured rate supervisor must not block the unmute");
    assert!(
        line.contains("mute=false"),
        "the restore must send the unmute: {line}"
    );
    assert!(line.contains("readback confirmed"), "{line}");
    assert_eq!(
        transport.op_count("mute"),
        before + 1,
        "exactly one mute op must go out"
    );
    assert_eq!(last_mute_call(&transport)["mute"], json!(false));

    let status = restore_status(&server);
    assert_eq!(status["restore_state"], json!("restored"), "{status}");
    assert!(status["blocked_reason"].is_null(), "{status}");
    assert_eq!(status["actual_mute"], json!(false), "{status}");
}

/// 反方向：**顶层** device_state=absent 才是"设备真的不在"。嵌套 supervisor 报 streaming
/// 也不能放行 —— fail-closed 语义不变，且 reason 必须点名判据、说明嵌套字段不参与。
#[tokio::test]
async fn a_top_level_absent_device_still_blocks_even_when_the_supervisor_reports_present() {
    let mut document = rt_status_document();
    document["runtime_state"] = json!("muted");
    document["device_state"] = json!("absent");
    document["absent_since"] = json!(1234);
    document["output_started"] = json!(false);
    document["device"]["state"] = json!("streaming");
    let transport = FakeTransport::with_rt_status(document);
    let server = spawn_with_link(engine_link(&transport), None).await;
    seed_model(&server);
    mark_plan_in_sync(&server);
    seed_switch(&server, false);
    transport.simulate_engine_restart_muted();
    let before = transport.op_count("mute");

    assert_eq!(
        khaen_daemon::mute_restore::restore_once(&server.state),
        None
    );
    assert_eq!(
        transport.op_count("mute"),
        before,
        "a really absent device must keep the engine muted (fail-closed)"
    );
    let status = restore_status(&server);
    assert_eq!(status["restore_state"], json!("blocked"), "{status}");
    let reason = status["blocked_reason"].as_str().expect("a blocked reason");
    assert!(
        reason.contains("top-level device_state=absent"),
        "the reason must name the top-level criterion: {reason}"
    );
    assert!(
        reason.contains("device.state=\"streaming\""),
        "the reason must show the supervisor field it ignores: {reason}"
    );
    assert!(
        reason.contains("NOT used as the presence criterion"),
        "the reason must separate 'hardware absent' from 'supervisor unconfigured': {reason}"
    );
}

/// 顶层 present 但 output_started=false（输出后端还没起、没有块在写）：不恢复，记 pending；
/// 输出起来后的下一轮再恢复（"现在不行、条件会变"用 pending，不是 blocked）。
#[tokio::test]
async fn a_present_device_with_a_stopped_output_keeps_pending_until_it_starts() {
    let mut document = rt_status_document();
    document["device_state"] = json!("present");
    document["output_started"] = json!(false);
    let transport = FakeTransport::with_rt_status(document);
    let server = spawn_with_link(engine_link(&transport), None).await;
    seed_model(&server);
    mark_plan_in_sync(&server);
    seed_switch(&server, false);
    transport.simulate_engine_restart_muted();
    let before = transport.op_count("mute");

    assert_eq!(
        khaen_daemon::mute_restore::restore_once(&server.state),
        None
    );
    assert_eq!(
        transport.op_count("mute"),
        before,
        "no unmute may go out while the output backend is not writing blocks"
    );
    let pending = restore_status(&server);
    assert_eq!(pending["restore_state"], json!("pending"), "{pending}");
    let detail = pending["detail"].as_str().expect("a pending detail");
    assert!(
        detail.contains("output_started=false"),
        "the detail must name the real condition: {pending}"
    );

    // 输出后端起来（下一份 status 报 output_started=true、引擎仍在 fail-closed 静音）：下一轮恢复。
    let mut started = rt_status_document();
    started["runtime_state"] = json!("muted");
    started["device_state"] = json!("present");
    started["output_started"] = json!(true);
    started["program_mute"] = json!(true);
    started["mute"] = json!(true);
    started["silent"] = json!(true);
    started["safe_mode"] = json!(true);
    transport.push_reply(started);
    let line = khaen_daemon::mute_restore::restore_once(&server.state)
        .expect("the restore must run once the output has started");
    assert!(line.contains("mute=false"), "{line}");
    assert_eq!(transport.op_count("mute"), before + 1);
    assert_eq!(restore_status(&server)["restore_state"], json!("restored"));
}

#[tokio::test]
async fn a_latched_safety_fault_blocks_the_unmute() {
    let mut document = rt_status_document();
    document["runtime_state"] = json!("faulted");
    document["safe_mode"] = json!(true);
    document["fault"] = json!({
        "reason": "underrun",
        "scope": "input",
        "recoverability": "automatic",
        "message": "the input underran and the engine is fail-closed muted",
    });
    let transport = FakeTransport::with_rt_status(document);
    let server = spawn_with_link(engine_link(&transport), None).await;
    seed_model(&server);
    mark_plan_in_sync(&server);

    seed_switch(&server, false);
    // 引擎因保护静音（配置里的开关本身是“出声”）：mute=true 由假引擎回读。
    transport.set_program_mute(true);
    let before = transport.op_count("mute");
    assert_eq!(
        khaen_daemon::mute_restore::restore_once(&server.state),
        None
    );
    assert_eq!(transport.op_count("mute"), before);
    let status = restore_status(&server);
    assert_eq!(status["restore_state"], json!("blocked"), "{status}");
    let reason = status["blocked_reason"].as_str().expect("a blocked reason");
    assert!(
        reason.contains("safe mode") || reason.contains("fault"),
        "the reason must name the safety fault: {reason}"
    );
}

#[tokio::test]
async fn a_failed_restore_is_bounded_retried_then_reported_failed_with_backoff() {
    let transport = FakeTransport::with_rt_status(rt_status_document());
    let server = spawn_with_link(engine_link(&transport), None).await;
    seed_model(&server);
    mark_plan_in_sync(&server);

    set_desired(&server, false).await;
    transport.simulate_engine_restart_muted();
    transport.fail_mute_requests("not_applied", "the fake engine rejected the mute request");
    let before = transport.op_count("mute");

    let mut runtime = khaen_daemon::mute_restore::RestoreLoop::new(
        khaen_daemon::mute_restore::RestoreConfig::enabled(),
    );
    let line = runtime
        .tick(&server.state, Instant::now())
        .expect("a failure must be logged");
    assert!(
        line.contains("could not restore") && line.contains("not_applied"),
        "the log line must carry the real error: {line}"
    );
    assert_eq!(
        transport.op_count("mute") - before,
        khaen_daemon::mute_restore::MAX_ATTEMPTS as usize,
        "the restore must try exactly MAX_ATTEMPTS times"
    );
    let status = restore_status(&server);
    assert_eq!(status["restore_state"], json!("failed"), "{status}");
    assert_eq!(
        status["attempts"],
        json!(khaen_daemon::mute_restore::MAX_ATTEMPTS)
    );
    assert!(
        status["blocked_reason"]
            .as_str()
            .expect("a failure reason")
            .contains("not_applied"),
        "{status}"
    );

    // 退避窗口内只观察，不重复打。
    let attempted = transport.op_count("mute");
    assert_eq!(
        runtime.tick(&server.state, Instant::now()),
        None,
        "inside the backoff window nothing is sent"
    );
    assert_eq!(transport.op_count("mute"), attempted);

    // 故障清掉 + 冷却过后：下一轮恢复成功，状态回到 restored（不静默放弃）。
    transport.clear_mute_failure();
    let restarted_at = Instant::now() + Duration::from_secs(60);
    let line = runtime
        .tick(&server.state, restarted_at)
        .expect("the retry must run after the backoff");
    assert!(line.contains("mute=false"), "{line}");
    assert_eq!(transport.op_count("mute"), attempted + 1);
    let status = restore_status(&server);
    assert_eq!(status["restore_state"], json!("restored"), "{status}");
    assert_eq!(status["actual_mute"], json!(false), "{status}");
}

#[tokio::test]
async fn the_latest_intent_wins_when_the_user_changes_their_mind() {
    let transport = FakeTransport::with_rt_status(rt_status_document());
    let server = spawn_with_link(engine_link(&transport), None).await;
    seed_model(&server);
    mark_plan_in_sync(&server);

    // 先表达“不要静音”，随后改主意要静音：重启后应保持静音、不发请求。
    set_desired(&server, false).await;
    set_desired(&server, true).await;
    transport.simulate_engine_restart_muted();
    let before = transport.op_count("mute");
    assert_eq!(
        khaen_daemon::mute_restore::restore_once(&server.state),
        None
    );
    assert_eq!(transport.op_count("mute"), before);
    assert_eq!(restore_status(&server)["restore_state"], json!("restored"));

    // 再改回“不要静音”，重启后按**最新**意图恢复。
    set_desired(&server, false).await;
    transport.simulate_engine_restart_muted();
    let before = transport.op_count("mute");
    khaen_daemon::mute_restore::restore_once(&server.state)
        .expect("the latest intent must be restored");
    assert_eq!(transport.op_count("mute"), before + 1);
    assert_eq!(last_mute_call(&transport)["mute"], json!(false));
    let status = restore_status(&server);
    assert_eq!(status["desired_mute"], json!(false), "{status}");
}

#[tokio::test]
async fn repeated_restores_are_idempotent() {
    let transport = FakeTransport::with_rt_status(rt_status_document());
    let server = spawn_with_link(engine_link(&transport), None).await;
    seed_model(&server);
    mark_plan_in_sync(&server);
    set_desired(&server, false).await;
    transport.simulate_engine_restart_muted();

    khaen_daemon::mute_restore::restore_once(&server.state).expect("first restore");
    let after_first = transport.op_count("mute");
    for _ in 0..3 {
        assert_eq!(
            khaen_daemon::mute_restore::restore_once(&server.state),
            None,
            "repeated restores must not send anything"
        );
    }
    assert_eq!(transport.op_count("mute"), after_first);
    let status = restore_status(&server);
    assert_eq!(status["restore_state"], json!("restored"), "{status}");
}

#[tokio::test]
async fn an_engine_that_is_not_running_the_intended_plan_keeps_pending_and_sends_nothing() {
    let transport = FakeTransport::with_rt_status(rt_status_document());
    let server = spawn_with_link(engine_link(&transport), None).await;
    seed_model(&server);
    // 故意不建 in_sync：引擎还跑着 KHAEN_PLAN 的静态方案（方案重推未完成）。
    set_desired(&server, false).await;
    transport.simulate_engine_restart_muted();
    let before = transport.op_count("mute");

    assert_eq!(
        khaen_daemon::mute_restore::restore_once(&server.state),
        None
    );
    assert_eq!(
        transport.op_count("mute"),
        before,
        "unmuting before the plan is back would make the wrong plan audible"
    );
    let status = restore_status(&server);
    assert_eq!(status["restore_state"], json!("pending"), "{status}");
    assert!(
        status["detail"]
            .as_str()
            .expect("a pending detail")
            .contains("plan_watch"),
        "{status}"
    );

    // 方案重推完成后（in_sync）同一轮条件就满足 -> 恢复。
    mark_plan_in_sync(&server);
    khaen_daemon::mute_restore::restore_once(&server.state).expect("restore after in_sync");
    assert_eq!(transport.op_count("mute"), before + 1);
    assert_eq!(restore_status(&server)["restore_state"], json!("restored"));
}

#[tokio::test]
async fn a_paused_input_keeps_pending_until_it_resumes() {
    let mut document = rt_status_document();
    document["runtime_state"] = json!("muted");
    document["mute"] = json!(true);
    document["silent"] = json!(true);
    document["input_paused"] = json!(true);
    let transport = FakeTransport::with_rt_status(document);
    let server = spawn_with_link(engine_link(&transport), None).await;
    seed_model(&server);
    mark_plan_in_sync(&server);
    set_desired(&server, false).await;
    transport.simulate_engine_restart_muted();
    let before = transport.op_count("mute");

    assert_eq!(
        khaen_daemon::mute_restore::restore_once(&server.state),
        None
    );
    assert_eq!(transport.op_count("mute"), before);
    let status = restore_status(&server);
    assert_eq!(status["restore_state"], json!("pending"), "{status}");
    assert!(
        status["detail"]
            .as_str()
            .expect("a pending detail")
            .contains("input is paused"),
        "{status}"
    );
}

#[tokio::test]
async fn an_engine_restart_without_a_persisted_switch_defaults_to_audible() {
    let transport = FakeTransport::with_rt_status(rt_status_document());
    let server = spawn_with_link(engine_link(&transport), None).await;
    seed_model(&server);
    mark_plan_in_sync(&server);

    // T47（用户原话「直接把是否静音写到配置里，到下一次启动的时候直接读」）：
    // 配置里还没有开关（老版本升级上来从没写过）→ 产品默认“有声音”，过完方案门 + 安全门后
    // 下发一次 unmute，状态里标 restore_basis=default。
    transport.simulate_engine_restart_muted();
    let line = khaen_daemon::mute_restore::restore_once(&server.state)
        .expect("the default basis must restore audible output");
    assert!(
        line.contains("restore_basis=default") && line.contains("defaulted"),
        "the log line must say the restore used the default basis: {line}"
    );
    assert_eq!(transport.op_count("mute"), 1);
    assert_eq!(last_mute_call(&transport)["mute"], json!(false));
    assert_eq!(
        server.state.model().desired_mute(),
        None,
        "the default must never be written back as a user intent"
    );
    let status = restore_status(&server);
    assert_eq!(status["restore_state"], json!("restored"), "{status}");
    assert_eq!(status["restore_basis"], json!("default"), "{status}");
    assert_eq!(status["desired_mute"], Value::Null, "{status}");
    assert_eq!(status["actual_mute"], json!(false), "{status}");

    // 幂等：下一轮一个请求都不发。
    assert_eq!(
        khaen_daemon::mute_restore::restore_once(&server.state),
        None
    );
    assert_eq!(transport.op_count("mute"), 1);
}

#[tokio::test]
async fn daemon_restart_restores_the_persisted_intent_from_model_json() {
    let dir = TempStateDir::new("mute-restart");
    let first_transport = FakeTransport::with_rt_status(rt_status_document());
    {
        let mut server = spawn_at_with_link(dir.path(), engine_link(&first_transport), None).await;
        server.sign_in().await;
        seed_model(&server);
        mark_plan_in_sync(&server);
        set_desired(&server, false).await;
    }

    // daemon 重启：同一状态目录，新的假 rt-host（fail-closed 静音、方案要重新推）。
    let second_transport = FakeTransport::with_rt_status(rt_status_document());
    second_transport.simulate_engine_restart_muted();
    let mut server = spawn_at_with_link(dir.path(), engine_link(&second_transport), None).await;
    server.sign_in().await;
    assert_eq!(
        server.state.model().desired_mute(),
        Some(false),
        "the user intent must survive the daemon restart"
    );

    mark_plan_in_sync(&server);
    khaen_daemon::mute_restore::restore_once(&server.state).expect("restore after daemon restart");
    let calls = second_transport.calls();
    assert!(
        calls
            .iter()
            .any(|call| call["op"] == json!("mute") && call["mute"] == json!(false)),
        "expected one unmute op after the daemon restart: {calls:?}"
    );
    assert_eq!(restore_status(&server)["restore_state"], json!("restored"));
}

#[tokio::test]
async fn the_status_endpoint_exposes_the_four_restore_fields() {
    let transport = FakeTransport::with_rt_status(rt_status_document());
    let server = spawn_with_link(engine_link(&transport), None).await;
    seed_model(&server);
    mark_plan_in_sync(&server);
    set_desired(&server, false).await;
    transport.simulate_engine_restart_muted();
    khaen_daemon::mute_restore::restore_once(&server.state).expect("restore");

    let body = support::request(&server, "GET", "/api/status").await.json();
    assert_eq!(body["desired_mute"], json!(false), "{body}");
    assert_eq!(body["actual_mute"], json!(false), "{body}");
    assert_eq!(body["restore_state"], json!("restored"), "{body}");
    assert!(body["blocked_reason"].is_null(), "{body}");
    let block = &body["mute_restore"];
    assert_eq!(block["desired_mute"], json!(false), "{block}");
    assert_eq!(block["actual_mute"], json!(false), "{block}");
    assert_eq!(block["restore_state"], json!("restored"), "{block}");
    assert_eq!(block["enabled"], json!(true), "{block}");
    assert!(block["restored_at"].is_string(), "{block}");
}
#[tokio::test]
async fn a_stale_plan_watch_verdict_is_not_enough_when_the_engine_graph_changed() {
    let transport = FakeTransport::with_rt_status(rt_status_document());
    let server = spawn_with_link(engine_link(&transport), None).await;
    seed_model(&server);
    mark_plan_in_sync(&server);
    set_desired(&server, false).await;
    transport.simulate_engine_restart_muted();

    // 模拟“看门狗的结论还是 in_sync，但 rt-host 刚又重启、回到 KHAEN_PLAN 的静态方案”：
    // 本轮 status 自己报的 graph_id 与期望不同 -> 不许解除静音。
    let mut restarted = rt_status_document();
    restarted["graph_id"] = json!("a0aaf3360000");
    restarted["runtime_state"] = json!("muted");
    restarted["program_mute"] = json!(true);
    restarted["mute"] = json!(true);
    restarted["silent"] = json!(true);
    restarted["safe_mode"] = json!(true);
    transport.push_reply(restarted);
    let before = transport.op_count("mute");

    assert_eq!(
        khaen_daemon::mute_restore::restore_once(&server.state),
        None
    );
    assert_eq!(
        transport.op_count("mute"),
        before,
        "unmuting while the engine runs a different graph would make the wrong plan audible"
    );
    let status = restore_status(&server);
    assert_eq!(status["restore_state"], json!("pending"), "{status}");
    assert!(
        status["detail"]
            .as_str()
            .expect("a pending detail")
            .contains("a0aaf3360000"),
        "the detail must name the graph the engine actually runs: {status}"
    );
}
