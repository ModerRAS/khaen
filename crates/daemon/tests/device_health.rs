//! T72 设备健康门与速率判据的真机回归（`/api/mute`、`PUT /api/volume {muted:false}`）。
//!
//! 现场（N150，0.2.24，2026-12-13）：用户在网页点「解除静音」被 409 拒，回复是
//! `409 E_MUTE_BLOCKED_BY_DEVICE` + `details.device.faults = ["rt-host reports
//! rate_asserted=false: the device rate does not match the plan yet"]`。可同一时刻 rt-host
//! 控制面是 `device_state=present`、`output_started=true`、`plan_rate=48000`、
//! **`device_rate=null`**、`rate_asserted=false` —— 这台设备**根本没配置速率断言**
//! （rt-host 只在 `KHAEN_RATE_READ`/`KHAEN_RATE_ASSERT` 都配置时才装速率监督器，否则用
//! `NoDeviceDriver`：state 恒 absent、device_rate 恒 null、rate_asserted 恒 false），
//! 于是那条“速率不匹配”是**假故障**，用户永远解除不了静音。
//!
//! 本文件锁住 T72 的语义（判据实现在 `crate::lib.rs::rate_fault`，纯函数单测在同文件的
//! `rate_criteria_tests`）：
//! 1. **未知/未配置 ≠ 不匹配**：`device_rate=null` 不产生 fault、不阻塞解除静音；
//! 2. **真不匹配照样 fail-closed**：`device_rate=44100` vs `plan_rate=48000` → 409，且 faults
//!    文案点名两个数值；
//! 3. 嵌套 `/device/rate_asserted=false` 在速率监督器未接线时被忽略（不是硬件判据）；
//! 4. 既有 fail-closed 判据（absent / fault / faulted / silent+mute=false）各自的 409 不回归。
//!
//! 全部用注入的假 rt-host 控制面（`FakeTransport`）+ 假设备组件；**不连设备、不出声**。

mod support;

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use khaen_daemon::mute_audit::MuteAudit;
use khaen_daemon::DeviceMonitor;
use khaen_host::owner::DeviceId;
use khaen_host::supervisor::{
    ClockSource, DeviceProbe, ProbeError, RateControl, StreamControl, SupervisorPolicy,
};
use serde_json::{json, Value};
use support::host_link_fake::{rt_status_document, FakeTransport};
use support::{injected_link, spawn_with_device, TestServer};

const PLAN_RATE: u32 = 48_000;

// ---------------------------------------------------------------------------
// 假设备组件（与 tests/device.rs 同构）：只为让 daemon 侧监督器“已接线且健康”，
// 不连任何真实设备。
// ---------------------------------------------------------------------------

struct FakeProbe {
    id: DeviceId,
    present: Arc<AtomicBool>,
}

impl DeviceProbe for FakeProbe {
    fn device_id(&self) -> &DeviceId {
        &self.id
    }

    fn is_present(&mut self) -> bool {
        self.present.load(Ordering::SeqCst)
    }

    fn bring_up_control(&mut self) -> Result<(), ProbeError> {
        Ok(())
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

/// 未接线的设备监督器（本机没有 `KHAEN_DEVICE_ID`/`KHAEN_RATE_*` 的生产形状）。
///
/// 现场 N150 的 daemon 侧就是这个形状；它**不是**“设备不在”，只是没有意见。
fn unwired_monitor() -> DeviceMonitor {
    DeviceMonitor::disabled(
        "T72: KHAEN_DEVICE_ID / KHAEN_RATE_READ / KHAEN_RATE_ASSERT are not configured here",
    )
}

/// 已接线的设备监督器，驱动到 `streaming`（设备在、速率已断言、无锁存）。
///
/// 用途：验证“rt-host 真报速率不匹配”时 409 只由**速率判据**引起，而不是被 daemon 侧
/// 监督器的 absent/锁存顺带判红（否则测试会因为错误的原因通过）。
fn wired_streaming_monitor() -> DeviceMonitor {
    // 单设备所有权（DeviceGuard）是进程级全局状态：并行测试必须用不同设备标识。
    static NEXT_DEVICE: AtomicU32 = AtomicU32::new(0);
    let now_ms = Arc::new(AtomicU64::new(0));
    let mut monitor = DeviceMonitor::with_components(
        PLAN_RATE,
        SupervisorPolicy::default(),
        Box::new(FakeProbe {
            id: DeviceId::new(format!(
                "t72-device-health-{}",
                NEXT_DEVICE.fetch_add(1, Ordering::SeqCst)
            )),
            present: Arc::new(AtomicBool::new(true)),
        }),
        Box::new(FakeRate {
            device_rate: Arc::new(AtomicU32::new(PLAN_RATE)),
        }),
        Box::new(FakeStream),
        Box::new(FakeClock {
            now_ms: Arc::clone(&now_ms),
        }),
    );
    for _ in 0..40 {
        now_ms.fetch_add(1_000, Ordering::SeqCst);
        let snapshot = monitor.poll();
        if snapshot["state"] == json!("streaming") {
            assert!(
                !monitor.requires_mute(),
                "the fixture must be a healthy supervisor: {}",
                monitor.status()
            );
            return monitor;
        }
    }
    panic!(
        "the fake device supervisor never reached streaming: {}",
        monitor.status()
    );
}

// ---------------------------------------------------------------------------
// rt-host 控制 status 的形状（证据：2026-12-13 N150 实测）
// ---------------------------------------------------------------------------

/// 现场那一份：设备在、输出已起，速率监督器**未接线** → device_rate=null、
/// rate_asserted=false（嵌套与顶层都是 false，因为 NoDeviceDriver 恒如此）。
fn unconfigured_rate_status() -> Value {
    let mut document = rt_status_document();
    document["device"] = json!({
        "state": "absent",
        "plan_rate": PLAN_RATE,
        "device_rate": Value::Null,
        "rate_asserted": false,
        "last_error": Value::Null,
        "attempts": 0,
        "since_ms": 0,
    });
    document["device_state"] = json!("present");
    document["output_started"] = json!(true);
    document["plan_rate"] = json!(PLAN_RATE);
    document["device_rate"] = Value::Null;
    document["rate_asserted"] = json!(false);
    document
}

/// 真不匹配：设备真的跑在 44.1 kHz，方案要 48 kHz。
fn rate_mismatch_status() -> Value {
    let mut document = rt_status_document();
    document["plan_rate"] = json!(PLAN_RATE);
    document["device_rate"] = json!(44_100);
    document["rate_asserted"] = json!(false);
    document["device"]["device_rate"] = json!(44_100);
    document["device"]["rate_asserted"] = json!(false);
    document
}

// ---------------------------------------------------------------------------
// 工具
// ---------------------------------------------------------------------------

/// 起一个真实 axum 服务：注入假 rt-host 控制面 + 指定设备监督器（自动 setup/login）。
async fn spawn(transport: &Arc<FakeTransport>, monitor: DeviceMonitor) -> TestServer {
    let server = spawn_with_device(
        injected_link(Arc::clone(transport)),
        monitor,
        MuteAudit::silent(),
    )
    .await;
    // 让“用户意图落盘”走真实路径（否则 model.json 不存在，persisted 恒 false）。
    server
        .state
        .model()
        .save(khaen_daemon::model::Model::empty(2))
        .expect("seed model.json");
    server
}

/// 最近一次真的发出去的 `mute` op。
fn last_mute_call(transport: &FakeTransport) -> Value {
    transport
        .calls()
        .into_iter()
        .rev()
        .find(|call| call["op"] == json!("mute"))
        .expect("expected a mute op on the control channel")
}

/// `409` 回复里的不健康原因列表（`details.device.faults`）。
fn faults(body: &Value) -> Vec<String> {
    body["error"]["details"]["device"]["faults"]
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// 1. 现场缺陷本身：速率没配（device_rate=null + rate_asserted=false）不许拦解除静音
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn an_unconfigured_rate_supervisor_does_not_block_the_unmute() {
    let transport = FakeTransport::with_rt_status(unconfigured_rate_status());
    let server = spawn(&transport, unwired_monitor()).await;

    // 网页「解除静音」按钮打的就是这一条。
    let response = support::request_json(&server, "POST", "/api/mute", r#"{"mute":false}"#).await;
    assert_eq!(
        response.status,
        200,
        "an unconfigured rate supervisor must not fabricate a device fault: {}",
        response.body_text()
    );
    let body = response.json();
    assert_eq!(body["mute"], json!(false), "{body}");
    assert_eq!(body["persisted"], json!(true), "{body}");
    // 真的下发了 unmute（不是假成功），用户意图也落盘。
    assert_eq!(last_mute_call(&transport)["mute"], json!(false));
    assert_eq!(server.state.model().desired_mute(), Some(false));

    // 音量页的「解除静音」过同一道健康门，同样放行。
    let response = support::request_json(&server, "PUT", "/api/volume", r#"{"muted":false}"#).await;
    assert_eq!(response.status, 200, "{}", response.body_text());
}

// ---------------------------------------------------------------------------
// 2. 没有速率故障时 faults 里也不许冒出速率文案（用一条真故障把 details 逼出来）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn an_unconfigured_rate_supervisor_adds_no_rate_fault() {
    let mut document = unconfigured_rate_status();
    document["device_state"] = json!("absent");
    document["absent_since"] = json!(1_234);
    let transport = FakeTransport::with_rt_status(document);
    let server = spawn(&transport, unwired_monitor()).await;

    let response = support::request_json(&server, "POST", "/api/mute", r#"{"mute":false}"#).await;
    assert_eq!(response.status, 409, "{}", response.body_text());
    let body = response.json();
    assert_eq!(
        body["error"]["code"],
        json!("E_MUTE_BLOCKED_BY_DEVICE"),
        "{body}"
    );
    let faults = faults(&body);
    assert!(
        faults
            .iter()
            .any(|fault| fault.contains("device_state=absent")),
        "the real (device absent) fault must be named: {faults:?}"
    );
    assert!(
        !faults.iter().any(|fault| fault.contains("rate")),
        "an unconfigured rate supervisor must not add a rate fault: {faults:?}"
    );
    // details 如实给出判据的输入：速率未知（null），监督器未接线。
    let rt_host = &body["error"]["details"]["device"]["rt_host"];
    assert_eq!(rt_host["plan_rate"], json!(PLAN_RATE), "{body}");
    assert_eq!(rt_host["device_rate"], Value::Null, "{body}");
    assert_eq!(rt_host["rate_asserted"], Value::Null, "{body}");
    assert_eq!(rt_host["rate_supervisor_wired"], json!(false), "{body}");
    assert_eq!(transport.op_count("mute"), 0, "no mute op may be sent");
}

// ---------------------------------------------------------------------------
// 3. 真不匹配照样 fail-closed，并且点名两个数值
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn a_real_rate_mismatch_blocks_the_unmute_and_names_both_numbers() {
    let transport = FakeTransport::with_rt_status(rate_mismatch_status());
    let server = spawn(&transport, wired_streaming_monitor()).await;

    let response = support::request_json(&server, "POST", "/api/mute", r#"{"mute":false}"#).await;
    assert_eq!(response.status, 409, "{}", response.body_text());
    let body = response.json();
    assert_eq!(
        body["error"]["code"],
        json!("E_MUTE_BLOCKED_BY_DEVICE"),
        "{body}"
    );
    let message = body["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        message.contains("44100") && message.contains("48000"),
        "the refusal must name both rates: {message}"
    );
    let faults = faults(&body);
    assert_eq!(
        faults.len(),
        1,
        "only the real rate mismatch may be reported: {faults:?}"
    );
    assert!(
        faults[0].contains("device_rate=44100") && faults[0].contains("plan_rate=48000"),
        "the fault must name both numbers: {faults:?}"
    );
    // 速率监督器已接线时，把监督器自己的结论也带出来（排障用；它不是判据本身）。
    assert!(faults[0].contains("rate_asserted=false"), "{faults:?}");
    // fail-closed：一个 mute 请求都不发，也不写用户意图。
    assert_eq!(transport.op_count("mute"), 0, "no mute op may be sent");
    assert_eq!(server.state.model().desired_mute(), None);
    // details 里两个数值都是真实读到的。
    let rt_host = &body["error"]["details"]["device"]["rt_host"];
    assert_eq!(rt_host["device_rate"], json!(44_100), "{body}");
    assert_eq!(rt_host["plan_rate"], json!(PLAN_RATE), "{body}");
    assert_eq!(rt_host["rate_supervisor_wired"], json!(true), "{body}");
}

// ---------------------------------------------------------------------------
// 4. 嵌套 /device/rate_asserted=false 单独一条不是故障（速率读到了且一致）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn a_nested_rate_assertion_flag_alone_is_not_a_device_fault() {
    // 速率读到了且与方案一致，只是嵌套监督器还没把“断言”算完成（进行中，不是不匹配）。
    let mut document = rt_status_document();
    document["plan_rate"] = json!(PLAN_RATE);
    document["device_rate"] = json!(PLAN_RATE);
    document["device"]["rate_asserted"] = json!(false);
    let transport = FakeTransport::with_rt_status(document);
    let server = spawn(&transport, wired_streaming_monitor()).await;

    let response = support::request_json(&server, "POST", "/api/mute", r#"{"mute":false}"#).await;
    assert_eq!(
        response.status,
        200,
        "a pending assertion over a matching rate is not a mismatch: {}",
        response.body_text()
    );
    assert_eq!(last_mute_call(&transport)["mute"], json!(false));
}

// ---------------------------------------------------------------------------
// 5. 过修正守卫：监督器接线了、但 rt-host 还没读到速率 —— 仍不是“不匹配”
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn a_rate_supervisor_that_has_not_read_the_rate_yet_is_not_a_mismatch() {
    let transport = FakeTransport::with_rt_status(unconfigured_rate_status());
    let server = spawn(&transport, wired_streaming_monitor()).await;

    let response = support::request_json(&server, "POST", "/api/mute", r#"{"mute":false}"#).await;
    assert_eq!(
        response.status,
        200,
        "unknown is not mismatch, even with a wired supervisor: {}",
        response.body_text()
    );
    assert_eq!(last_mute_call(&transport)["mute"], json!(false));
    assert_eq!(server.state.model().desired_mute(), Some(false));
}

// ---------------------------------------------------------------------------
// 6. 既有 fail-closed 判据逐条不回归（absent / fault / faulted / silent+mute=false）
// ---------------------------------------------------------------------------

/// 一条 fail-closed 判据：状态文档、faults 里必须出现的判据片段、是否需要脚本化 status。
struct FailClosedCase {
    name: &'static str,
    document: Value,
    expect: &'static str,
    /// `FakeTransport` 会把 status 里的 mute/silent 按它自己的假引擎状态重写
    /// （`patch_engine_state`），`silent=true && mute=false` 只能用一次性脚本回复喂进去。
    scripted: bool,
}

#[tokio::test(flavor = "current_thread")]
async fn the_existing_fail_closed_criteria_still_block_the_unmute() {
    // 基线：速率未知（不参与判据），只留待测的那一条真故障。
    let base = unconfigured_rate_status();
    let cases = [
        {
            let mut document = base.clone();
            document["device_state"] = json!("absent");
            document["absent_since"] = json!(1_234);
            FailClosedCase {
                name: "rt-host device_state=absent",
                document,
                expect: "device_state=absent",
                scripted: false,
            }
        },
        {
            let mut document = base.clone();
            document["fault"] = json!({
                "code": "input_underrun",
                "scope": "input",
                "reason": "the input queue underran",
            });
            FailClosedCase {
                name: "a latched safety fault",
                document,
                expect: "status.fault=",
                scripted: false,
            }
        },
        {
            let mut document = base.clone();
            document["runtime_state"] = json!("faulted");
            FailClosedCase {
                name: "runtime_state=faulted",
                document,
                expect: "runtime_state=faulted",
                scripted: false,
            }
        },
        {
            let mut document = base.clone();
            document["silent"] = json!(true);
            document["mute"] = json!(false);
            FailClosedCase {
                name: "silent while the user mute flag is off",
                document,
                expect: "silent=true, mute=false",
                scripted: true,
            }
        },
    ];

    for case in cases {
        let transport = FakeTransport::with_rt_status(case.document.clone());
        if case.scripted {
            transport.push_reply(case.document.clone());
        }
        let server = spawn(&transport, unwired_monitor()).await;

        let response =
            support::request_json(&server, "POST", "/api/mute", r#"{"mute":false}"#).await;
        assert_eq!(
            response.status,
            409,
            "{}: fail-closed must not regress: {}",
            case.name,
            response.body_text()
        );
        let body = response.json();
        assert_eq!(
            body["error"]["code"],
            json!("E_MUTE_BLOCKED_BY_DEVICE"),
            "{}: {body}",
            case.name
        );
        let faults = faults(&body);
        assert!(
            faults.iter().any(|fault| fault.contains(case.expect)),
            "{}: expected {:?} among {faults:?}",
            case.name,
            case.expect
        );
        assert!(
            !faults.iter().any(|fault| fault.contains("rate")),
            "{}: no rate fault may be invented here: {faults:?}",
            case.name
        );
        // fail-closed 的两条硬要求：不发任何 mute 请求、不写用户意图。
        assert_eq!(
            transport.op_count("mute"),
            0,
            "{}: no mute op may be sent",
            case.name
        );
        assert_eq!(
            server.state.model().desired_mute(),
            None,
            "{}: the user intent must not be written",
            case.name
        );
    }
}
