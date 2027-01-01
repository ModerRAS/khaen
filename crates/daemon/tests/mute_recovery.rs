//! 静音恢复（A：解除静音先清陈旧锁存 + 设备健康门；审计：谁把静音改了）与 B 的配置语义。
//!
//! 现场（2026-12-13，用户实测）：点网页「保存并重启」后没声音；之后在网页解除静音也像没反应——
//! 手动下发 mute=false 后 1 s status 又变回 mute=true，只有 systemctl restart rt-host 再 unmute
//! 才恢复。根因有两条，本文件逐条锁定：
//!
//! 1. **陈旧的安全锁存会永久压住用户意图**：设备监督器的 requires_mute() 是锁存语义
//!    （clear_fault() 只从 Faulted 成功、latched 后 poll() 提前返回），设备早就恢复也不会自己清；
//!    daemon 每 500 ms 的 poll_device() 就把用户的解除静音压回去。现在：用户显式解除静音时
//!    先判设备**此刻**健康 → 健康就先清锁存再下发；不健康就不下发，返回 409
//!    E_MUTE_BLOCKED_BY_DEVICE（带 device/fault 字段）。
//! 2. **意图未知时永远静音**：升级上来的 model.json 没有开关；旧实现"什么都不做"，而 rt-host
//!    启动是 fail-closed 静音 → 永远静音。现在：开关缺失 = 默认有声音（basis=default），
//!    过方案门 + 安全门后下发一次 unmute，且不把默认值写回配置。
//!
//! 全部用假传输（FakeTransport）与假设备组件；**不连设备、不出声**。

mod support;

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use khaen_daemon::mute_audit::MuteAudit;
use khaen_daemon::DeviceMonitor;
use khaen_host::owner::DeviceId;
use khaen_host::supervisor::{
    ClockSource, DeviceProbe, ProbeError, RateControl, StreamControl, SupervisorPolicy,
};
use serde_json::{json, Value};
use support::host_link_fake::{rt_status_document, FakeTransport};
use support::{injected_link, spawn_at_with_link, spawn_with_device, TempStateDir};

const PLAN_RATE: u32 = 48_000;

// ---------------------------------------------------------------------------
// 假设备组件：设备一直在总线上，但控制通道先坏掉，让监督器耗尽重试并**锁存**。
//
// 锁存之后 poll() 直接提前返回（不再尝试 bring_up_control），所以把控制通道"修好"也不会
// 自己清除 —— 这正是现场那个"设备已恢复、锁存清不掉"的死结。
// ---------------------------------------------------------------------------

struct FakeHandles {
    present: Arc<AtomicBool>,
    bring_up_ok: Arc<AtomicBool>,
    device_rate: Arc<AtomicU32>,
    now_ms: Arc<AtomicU64>,
}

struct FakeProbe {
    id: DeviceId,
    present: Arc<AtomicBool>,
    bring_up_ok: Arc<AtomicBool>,
}

impl DeviceProbe for FakeProbe {
    fn device_id(&self) -> &DeviceId {
        &self.id
    }

    fn is_present(&mut self) -> bool {
        self.present.load(Ordering::SeqCst)
    }

    fn bring_up_control(&mut self) -> Result<(), ProbeError> {
        if self.bring_up_ok.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(ProbeError::new("fake control channel refused"))
        }
    }
}

struct FakeRate {
    device_rate: Arc<AtomicU32>,
}

impl RateControl for FakeRate {
    fn read_rate(&mut self) -> Result<u32, ProbeError> {
        Ok(self.device_rate.load(Ordering::SeqCst))
    }

    fn assert_rate(&mut self, rate: u32) -> Result<u32, ProbeError> {
        self.device_rate.store(rate, Ordering::SeqCst);
        Ok(rate)
    }
}

struct FakeStream;

impl StreamControl for FakeStream {
    fn open_stream(&mut self, _rate: u32) -> Result<(), ProbeError> {
        Ok(())
    }

    fn close_stream(&mut self) -> Result<(), ProbeError> {
        Ok(())
    }
}

struct FakeClock {
    now_ms: Arc<AtomicU64>,
}

impl ClockSource for FakeClock {
    fn now_ms(&mut self) -> u64 {
        self.now_ms.load(Ordering::SeqCst)
    }
}

fn advance(monitor: &mut DeviceMonitor, handles: &FakeHandles) {
    handles.now_ms.fetch_add(1_000, Ordering::SeqCst);
    monitor.poll();
}

/// 设备一直在总线上，但控制通道坏到让监督器**锁存**；随后（调用方）把设备修好也不清锁存。
fn latched_but_healthy() -> (DeviceMonitor, FakeHandles) {
    static NEXT_DEVICE: AtomicU32 = AtomicU32::new(0);
    let handles = FakeHandles {
        present: Arc::new(AtomicBool::new(true)),
        bring_up_ok: Arc::new(AtomicBool::new(false)),
        device_rate: Arc::new(AtomicU32::new(PLAN_RATE)),
        now_ms: Arc::new(AtomicU64::new(0)),
    };
    let probe = FakeProbe {
        id: DeviceId::new(format!(
            "mute-recovery-fake-{}",
            NEXT_DEVICE.fetch_add(1, Ordering::SeqCst)
        )),
        present: Arc::clone(&handles.present),
        bring_up_ok: Arc::clone(&handles.bring_up_ok),
    };
    let rate = FakeRate {
        device_rate: Arc::clone(&handles.device_rate),
    };
    let clock = FakeClock {
        now_ms: Arc::clone(&handles.now_ms),
    };
    let mut monitor = DeviceMonitor::with_components(
        PLAN_RATE,
        SupervisorPolicy::default(),
        Box::new(probe),
        Box::new(rate),
        Box::new(FakeStream),
        Box::new(clock),
    );
    // absent -> enumerated（第 1 次），随后 4 次 bring_up 失败 > retry_limit(3) -> 锁存。
    for _ in 0..6 {
        advance(&mut monitor, &handles);
    }
    assert!(
        monitor.requires_mute(),
        "fixture must start with a latched safety fault: {:?}",
        monitor.status()
    );
    assert_eq!(
        monitor.state().map(|state| state.as_str()),
        Some("enumerated"),
        "the device is still on the bus: the latch is stale"
    );
    (monitor, handles)
}

fn engine_link(transport: &Arc<FakeTransport>) -> Arc<khaen_daemon::host_link::HostLink> {
    injected_link(Arc::clone(transport))
}

fn seed_model(server: &support::TestServer) {
    server
        .state
        .model()
        .save(khaen_daemon::model::Model::empty(2))
        .expect("seed model.json");
}

fn mark_plan_in_sync(server: &support::TestServer) {
    server.state.record_applied_plan("cafebabe0011");
    let mut watch = khaen_daemon::plan_watch::WatchLoop::new(
        khaen_daemon::plan_watch::PlanWatchConfig::enabled(),
    );
    watch.tick(&server.state, Instant::now());
    assert_eq!(
        server.state.plan_watch_status()["in_sync"],
        json!(true),
        "fixture must report the engine in sync"
    );
}

fn last_mute_call(transport: &FakeTransport) -> Value {
    transport
        .calls()
        .into_iter()
        .rev()
        .find(|call| call["op"] == json!("mute"))
        .expect("expected a mute op on the control channel")
}

fn model_file(server: &support::TestServer) -> String {
    std::fs::read_to_string(server.state_dir.join("model.json")).expect("model.json must exist")
}

fn device_state(server: &support::TestServer) -> bool {
    server.state.device().requires_mute()
}

// ---------------------------------------------------------------------------
// A：用户显式解除静音 —— 健康就清锁存，不健康就不发请求
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn an_explicit_unmute_clears_a_stale_latch_and_really_sends_mute_false() {
    let (monitor, handles) = latched_but_healthy();
    let transport = FakeTransport::with_rt_status(rt_status_document());
    let server = spawn_with_device(engine_link(&transport), monitor, MuteAudit::silent()).await;
    seed_model(&server);
    assert!(device_state(&server), "fixture must start latched");

    // 设备已经好了（控制通道恢复）：锁存不会自己清，但健康判据应判它健康。
    handles.bring_up_ok.store(true, Ordering::SeqCst);

    let response = support::request_json(&server, "POST", "/api/mute", r#"{"mute":false}"#).await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();
    assert_eq!(body["mute"], json!(false), "{body}");
    assert_eq!(body["muted"], json!(false), "{body}");
    assert_eq!(body["persisted"], json!(true), "{body}");
    assert!(
        body["latch_cleared"].is_string(),
        "the response must say which stale latch was cleared: {body}"
    );

    // 真的下发了 mute=false（不是假成功），且锁存被清掉、用户意图落盘。
    assert_eq!(last_mute_call(&transport)["mute"], json!(false));
    assert!(!device_state(&server), "the stale latch must be cleared");
    assert_eq!(server.state.model().desired_mute(), Some(false));
}

#[tokio::test(flavor = "current_thread")]
async fn an_unhealthy_device_blocks_the_explicit_unmute_and_sends_nothing() {
    let (monitor, _handles) = latched_but_healthy();
    let mut document = rt_status_document();
    document["runtime_state"] = json!("muted");
    document["device_state"] = json!("absent");
    document["device"]["state"] = json!("absent");
    document["absent_since"] = json!(1234);
    let transport = FakeTransport::with_rt_status(document);
    let server = spawn_with_device(engine_link(&transport), monitor, MuteAudit::silent()).await;
    seed_model(&server);

    let response = support::request_json(&server, "POST", "/api/mute", r#"{"mute":false}"#).await;
    assert_eq!(response.status, 409, "{}", response.body_text());
    let body = response.json();
    assert_eq!(
        body["error"]["code"],
        json!("E_MUTE_BLOCKED_BY_DEVICE"),
        "{body}"
    );
    assert!(
        body["error"]["details"]["device"].is_object()
            && body["error"]["details"]["fault"].is_array(),
        "the refusal must carry the device/fault fields: {body}"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("retry")),
        "the message must say to retry after the device recovers: {body}"
    );
    // 一个 mute 请求都不发；锁存不动；用户意图不写（不留假成功）。
    assert_eq!(transport.op_count("mute"), 0, "no mute op may be sent");
    assert!(
        device_state(&server),
        "the latch must stay set while unhealthy"
    );
    assert_eq!(server.state.model().desired_mute(), None);

    // 审计里有一条 source=user:/api/mute outcome=blocked。
    let events = server.state.mute_audit().events();
    assert!(
        events
            .iter()
            .any(|event| event.source() == "user:/api/mute" && event.outcome() == "blocked"),
        "the refusal must be audited: {events:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn the_volume_unmute_goes_through_the_same_health_gate() {
    // 健康 + 陈旧锁存：PUT /api/volume {muted:false} 也要先清锁存再真的下发 unmute。
    let (monitor, handles) = latched_but_healthy();
    let transport = FakeTransport::with_rt_status(rt_status_document());
    let server = spawn_with_device(engine_link(&transport), monitor, MuteAudit::silent()).await;
    seed_model(&server);
    handles.bring_up_ok.store(true, Ordering::SeqCst);

    let response = support::request_json(&server, "PUT", "/api/volume", r#"{"muted":false}"#).await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();
    assert_eq!(body["muted"], json!(false), "{body}");
    assert!(body["latch_cleared"].is_string(), "{body}");
    assert_eq!(last_mute_call(&transport)["mute"], json!(false));
    assert!(!device_state(&server));

    // 不健康时同一入口也拒绝，且不发请求。
    let (monitor, _handles) = latched_but_healthy();
    let mut document = rt_status_document();
    document["fault"] = json!({ "reason": "underrun", "scope": "input" });
    document["runtime_state"] = json!("faulted");
    let transport = FakeTransport::with_rt_status(document);
    let server = spawn_with_device(engine_link(&transport), monitor, MuteAudit::silent()).await;
    seed_model(&server);
    let response = support::request_json(&server, "PUT", "/api/volume", r#"{"muted":false}"#).await;
    assert_eq!(response.status, 409, "{}", response.body_text());
    assert_eq!(
        response.json()["error"]["code"],
        json!("E_MUTE_BLOCKED_BY_DEVICE")
    );
    assert_eq!(transport.op_count("mute"), 0);
}

// ---------------------------------------------------------------------------
// A：poll_device 的“用户意图优先”（但真故障照旧 fail-closed）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn device_poll_does_not_fight_an_explicit_unmute_when_the_device_is_healthy() {
    let (monitor, handles) = latched_but_healthy();
    let transport = FakeTransport::with_rt_status(rt_status_document());
    let server = spawn_with_device(engine_link(&transport), monitor, MuteAudit::silent()).await;
    seed_model(&server);
    handles.bring_up_ok.store(true, Ordering::SeqCst);
    // 用户已持久表达“要出声”（配置里就是它），而监督器的锁存还留着。
    server
        .state
        .model()
        .set_desired_mute(false)
        .expect("switch");
    assert!(device_state(&server));

    server.state.poll_device();

    assert_eq!(
        transport.op_count("mute"),
        0,
        "the poll must not force mute back over a healthy device and an explicit unmute"
    );
    assert!(
        !device_state(&server),
        "the stale latch must be cleared by the poll, not re-asserted"
    );
    let events = server.state.mute_audit().events();
    assert!(
        events
            .iter()
            .any(|event| event.source() == "poll_device:intent_priority"
                && event.outcome() == "latch_cleared"),
        "the latch override must be audited: {events:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn device_poll_still_forces_the_fail_closed_mute_on_a_real_fault() {
    let (monitor, _handles) = latched_but_healthy();
    let mut document = rt_status_document();
    document["fault"] = json!({ "reason": "underrun", "scope": "input" });
    document["runtime_state"] = json!("faulted");
    let transport = FakeTransport::with_rt_status(document);
    let server = spawn_with_device(engine_link(&transport), monitor, MuteAudit::silent()).await;
    seed_model(&server);
    server
        .state
        .model()
        .set_desired_mute(false)
        .expect("switch");

    server.state.poll_device();

    assert_eq!(
        last_mute_call(&transport)["mute"],
        json!(true),
        "a real fault must still be forced to mute (fail-closed)"
    );
    assert!(
        device_state(&server),
        "the latch must stay set on a real fault"
    );
    let events = server.state.mute_audit().events();
    assert!(
        events
            .iter()
            .any(|event| event.source() == "poll_device:requires_mute"),
        "the forced mute must be audited: {events:?}"
    );

    // 反复轮询不刷屏：第二次（幂等/状态没变）不再记一条。
    let before = server.state.mute_audit().events().len();
    server.state.poll_device();
    assert_eq!(
        server.state.mute_audit().events().len(),
        before,
        "an unchanged forced mute must not spam the audit"
    );
}

// ---------------------------------------------------------------------------
// 审计：每次真的改了静音都有一条带 source 的记录，并且 /api/status 能读
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn every_real_mute_change_is_audited_with_its_source() {
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&seen);
    let audit = MuteAudit::with_sink(Arc::new(
        move |event: &khaen_daemon::mute_audit::MuteAuditEvent| {
            captured
                .lock()
                .unwrap()
                .push(format!("{}:{}", event.source(), event.outcome()));
        },
    ));
    let (monitor, handles) = latched_but_healthy();
    let transport = FakeTransport::with_rt_status(rt_status_document());
    let server = spawn_with_device(engine_link(&transport), monitor, audit).await;
    seed_model(&server);
    handles.bring_up_ok.store(true, Ordering::SeqCst);

    let response = support::request_json(&server, "POST", "/api/mute", r#"{"mute":false}"#).await;
    assert_eq!(response.status, 200, "{}", response.body_text());

    let seen = seen.lock().unwrap().clone();
    assert!(
        seen.contains(&"user:/api/mute:latch_cleared".to_string()),
        "the stale latch clear must be audited: {seen:?}"
    );
    assert!(
        seen.contains(&"user:/api/mute:applied".to_string()),
        "the real unmute must be audited: {seen:?}"
    );

    // /api/status.mute_audit 暴露同一份数据（每条都有稳定 source 与 outcome）。
    let body = support::request(&server, "GET", "/api/status").await.json();
    let events = body["mute_audit"]["events"]
        .as_array()
        .expect("mute_audit.events must be an array");
    assert!(!events.is_empty(), "{body}");
    assert!(
        events.iter().all(|event| {
            event["source"]
                .as_str()
                .is_some_and(|source| !source.is_empty())
                && event["outcome"].as_str().is_some()
        }),
        "every audit entry must carry a stable source and outcome: {body}"
    );
    assert!(
        body["mute_audit"]["total"].as_u64().unwrap_or(0) >= 2,
        "{body}"
    );
}

// ---------------------------------------------------------------------------
// B：配置里的开关（缺省 = 有声音；用户写了才写配置；保护性静音不写配置）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn a_missing_switch_defaults_to_audible_and_never_writes_the_default_back() {
    let transport = FakeTransport::with_rt_status(rt_status_document());
    let server = support::spawn_with_link(engine_link(&transport), None).await;
    seed_model(&server);
    mark_plan_in_sync(&server);
    transport.simulate_engine_restart_muted();

    let line = khaen_daemon::mute_restore::restore_once(&server.state)
        .expect("the default basis must restore audible output");
    assert!(line.contains("restore_basis=default"), "{line}");
    assert_eq!(last_mute_call(&transport)["mute"], json!(false));
    assert_eq!(
        server.state.model().desired_mute(),
        None,
        "the default must not be persisted as a user intent"
    );
    assert!(
        !model_file(&server).contains("desired_mute"),
        "the config file must not gain a fabricated switch: {}",
        model_file(&server)
    );
    let status = server.state.mute_restore_status();
    assert_eq!(status["restore_basis"], json!("default"), "{status}");
    assert_eq!(status["restore_state"], json!("restored"), "{status}");
}

#[tokio::test(flavor = "current_thread")]
async fn the_user_switch_is_written_to_the_config_and_read_after_a_restart() {
    let dir = TempStateDir::new("mute-recovery-config");
    {
        let transport = FakeTransport::with_rt_status(rt_status_document());
        let mut server = spawn_at_with_link(dir.path(), engine_link(&transport), None).await;
        server.sign_in().await;
        seed_model(&server);
        // 用户显式要出声（设备健康：假 rt-host 报 present/streaming）。
        let response =
            support::request_json(&server, "POST", "/api/mute", r#"{"mute":false}"#).await;
        assert_eq!(response.status, 200, "{}", response.body_text());
        assert_eq!(response.json()["persisted"], json!(true));
        // 断言**文件内容**（不是内存缓存）：开关真的写进配置里了。
        let raw = model_file(&server);
        assert!(
            raw.contains("\"desired_mute\": false"),
            "the switch must be persisted to model.json: {raw}"
        );
    }

    // daemon 重启 + rt-host 重启（fail-closed 静音）：直接读配置，按它恢复出声。
    let transport = FakeTransport::with_rt_status(rt_status_document());
    transport.simulate_engine_restart_muted();
    let mut server = spawn_at_with_link(dir.path(), engine_link(&transport), None).await;
    server.sign_in().await;
    assert_eq!(server.state.model().desired_mute(), Some(false));
    mark_plan_in_sync(&server);
    khaen_daemon::mute_restore::restore_once(&server.state).expect("restore after restart");
    assert_eq!(last_mute_call(&transport)["mute"], json!(false));
    let status = server.state.mute_restore_status();
    assert_eq!(status["restore_basis"], json!("config"), "{status}");
    assert_eq!(status["restore_state"], json!("restored"), "{status}");
}

#[tokio::test(flavor = "current_thread")]
async fn a_protective_mute_is_never_written_to_the_config() {
    // 引擎因安全故障静音（保护性静音）：那是运行态，不是用户的开关 —— 配置不许多出条目。
    let mut document = rt_status_document();
    document["runtime_state"] = json!("faulted");
    document["silent"] = json!(true);
    document["fault"] = json!({ "reason": "underrun", "scope": "input" });
    let transport = FakeTransport::with_rt_status(document);
    let server = support::spawn_with_link(engine_link(&transport), None).await;
    seed_model(&server);
    mark_plan_in_sync(&server);
    transport.set_program_mute(true);

    khaen_daemon::mute_restore::restore_once(&server.state);
    assert_eq!(
        server.state.model().desired_mute(),
        None,
        "a protective mute must never become a user intent"
    );
    assert!(
        !model_file(&server).contains("desired_mute"),
        "the config file must stay free of a fabricated switch: {}",
        model_file(&server)
    );
    let status = server.state.mute_restore_status();
    assert_eq!(status["restore_state"], json!("blocked"), "{status}");
    assert_eq!(status["restore_basis"], json!("default"), "{status}");
    assert_eq!(transport.op_count("mute"), 0, "no unmute may be sent");
}

#[tokio::test(flavor = "current_thread")]
async fn the_default_restore_still_waits_for_the_plan_gate() {
    let transport = FakeTransport::with_rt_status(rt_status_document());
    let server = support::spawn_with_link(engine_link(&transport), None).await;
    seed_model(&server);
    // 故意不建 in_sync：引擎还跑着 KHAEN_PLAN 的静态方案。
    transport.simulate_engine_restart_muted();
    assert_eq!(
        khaen_daemon::mute_restore::restore_once(&server.state),
        None
    );
    assert_eq!(
        transport.op_count("mute"),
        0,
        "the default basis must not bypass the plan gate"
    );
    let status = server.state.mute_restore_status();
    assert_eq!(status["restore_state"], json!("pending"), "{status}");
    assert_eq!(status["restore_basis"], json!("default"), "{status}");

    mark_plan_in_sync(&server);
    khaen_daemon::mute_restore::restore_once(&server.state).expect("restore after in_sync");
    assert_eq!(last_mute_call(&transport)["mute"], json!(false));
}

#[tokio::test(flavor = "current_thread")]
async fn the_restore_never_unmutes_without_a_device() {
    let mut document = rt_status_document();
    document["runtime_state"] = json!("muted");
    document["device_state"] = json!("absent");
    document["device"]["state"] = json!("absent");
    document["absent_since"] = json!(99);
    let transport = FakeTransport::with_rt_status(document);
    let server = support::spawn_with_link(engine_link(&transport), None).await;
    seed_model(&server);
    mark_plan_in_sync(&server);
    transport.simulate_engine_restart_muted();

    khaen_daemon::mute_restore::restore_once(&server.state);
    assert_eq!(
        transport.op_count("mute"),
        0,
        "a missing device must block the default unmute"
    );
    let status = server.state.mute_restore_status();
    assert_eq!(status["restore_state"], json!("blocked"), "{status}");
    assert_eq!(status["restore_basis"], json!("default"), "{status}");
}

#[tokio::test(flavor = "current_thread")]
async fn the_status_endpoint_reports_the_restore_basis() {
    let transport = FakeTransport::with_rt_status(rt_status_document());
    let server = support::spawn_with_link(engine_link(&transport), None).await;
    seed_model(&server);
    mark_plan_in_sync(&server);
    transport.simulate_engine_restart_muted();
    khaen_daemon::mute_restore::restore_once(&server.state).expect("default restore");

    let body = support::request(&server, "GET", "/api/status").await.json();
    assert_eq!(body["restore_basis"], json!("default"), "{body}");
    assert_eq!(body["restore_state"], json!("restored"), "{body}");
    assert_eq!(body["desired_mute"], Value::Null, "{body}");
    assert_eq!(
        body["mute_restore"]["restore_basis"],
        json!("default"),
        "{body}"
    );
    assert_eq!(body["actual_mute"], json!(false), "{body}");
}
