//! D-030 软件总音量：`GET/PUT /api/volume`（真 axum + 真 TCP）+ 持久化 + 引擎重启恢复。
//!
//! 不 mock 控制通道：注入 `FakeTransport`（与生产同一条行协议/重试语义），它把 `master_volume`
//! op 记成假引擎状态并让 `status` 回读新值——所以“下发后回读变化”是真被验证的，不是摆设。

mod support;

use serde_json::{json, Value};
use support::host_link_fake::{rt_status_document, FakeTransport};
use support::{injected_link, spawn, spawn_at_with_link, spawn_with_link, TempStateDir};

fn engine_link(
    transport: &std::sync::Arc<FakeTransport>,
) -> std::sync::Arc<khaen_daemon::host_link::HostLink> {
    injected_link(std::sync::Arc::clone(transport))
}

/// 建一份 model.json（持久化路径的前置条件：daemon 不为了一个音量值凭空造模型文件）。
fn seed_model(server: &support::TestServer) {
    server
        .state
        .model()
        .save(khaen_daemon::model::Model::empty(2))
        .expect("seed model.json");
}

fn persisted_db(server: &support::TestServer) -> Option<Value> {
    let path = server.state_dir.join("model.json");
    let text = std::fs::read_to_string(path).expect("model.json");
    let value: Value = serde_json::from_str(&text).expect("model.json json");
    value.get("master_volume_db").cloned()
}

#[tokio::test]
async fn get_volume_reports_engine_readback_and_persisted_setting() {
    let transport = FakeTransport::with_rt_status(rt_status_document());
    let server = spawn_with_link(engine_link(&transport), None).await;

    let response = support::request(&server, "GET", "/api/volume").await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();
    assert_eq!(body["ok"], json!(true));
    assert_eq!(body["source"], json!("rt-host"));
    assert_eq!(body["db"], json!(0.0), "default must be 0 dB");
    assert_eq!(body["muted"], json!(false));
    assert_eq!(body["available"], json!(true));
    assert_eq!(body["reason"], Value::Null);
    // 从未设置过 → 持久值 null（不是编出来的 0）。
    assert_eq!(body["persisted_db"], Value::Null);
}

#[tokio::test]
async fn put_volume_applies_persists_and_refreshes_from_readback() {
    let transport = FakeTransport::with_rt_status(rt_status_document());
    let server = spawn_with_link(engine_link(&transport), None).await;
    seed_model(&server);

    let response = support::request_json(&server, "PUT", "/api/volume", r#"{"db":-6}"#).await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();
    assert_eq!(body["ok"], json!(true));
    assert_eq!(body["op"], json!("master_volume"));
    assert_eq!(body["receipt"]["op"], json!("master_volume"));
    assert_eq!(body["receipt"]["previous_db"], json!(0.0));
    assert_eq!(body["receipt"]["db"], json!(-6.0));
    assert_eq!(body["applied_block"], json!(1));
    assert_eq!(body["idempotent"], json!(false));
    // 回读值来自 rt-host（下发后它报 -6），不是把请求原样回显。
    assert_eq!(body["db"], json!(-6.0));
    assert_eq!(body["available"], json!(true));
    assert_eq!(body["persisted"], json!(true));
    assert_eq!(body["persisted_db"], json!(-6.0));
    assert_eq!(transport.reported_master_volume_db(), Some(-6.0));

    // 控制通道上真的是 master_volume op（不是本地状态）。
    let calls = transport.calls();
    assert!(
        calls
            .iter()
            .any(|call| call["op"] == json!("master_volume") && call["db"] == json!(-6.0)),
        "expected a master_volume op, got {calls:?}"
    );
    // 持久化到既有设置文件 model.json（不新开配置文件）。
    assert_eq!(persisted_db(&server), Some(json!(-6.0)));
    assert!(!server.state_dir.join("volume.json").exists());

    // 再次 GET：页面拿到的是回读值 + 持久值。
    let again = support::request(&server, "GET", "/api/volume").await.json();
    assert_eq!(again["db"], json!(-6.0));
    assert_eq!(again["persisted_db"], json!(-6.0));
}

#[tokio::test]
async fn put_volume_rejects_out_of_range_with_field_and_range_in_message() {
    let transport = FakeTransport::with_rt_status(rt_status_document());
    let server = spawn_with_link(engine_link(&transport), None).await;
    seed_model(&server);

    for db in [0.5f64, 1.0, 12.0, -60.5, -120.0] {
        let body = json!({ "db": db }).to_string();
        let response = support::request_json(&server, "PUT", "/api/volume", &body).await;
        assert_eq!(response.status, 400, "db={db}: {}", response.body_text());
        let body = response.json();
        assert_eq!(body["error"]["code"], json!("bad_request"), "{body}");
        assert_eq!(body["error"]["details"]["field"], json!("db"), "{body}");
        let message = body["error"]["message"].as_str().expect("message");
        assert!(
            message.contains("db") && message.contains("[-60, 0]"),
            "the message must name the field and the range: {message}"
        );
    }
    // 越界请求一个控制 op 都没发出去，也没写 model.json。
    assert!(!transport
        .calls()
        .iter()
        .any(|call| call["op"] == json!("master_volume")));
    assert_eq!(persisted_db(&server), None);
}

#[tokio::test]
async fn put_volume_muted_reuses_the_existing_mute_op() {
    let transport = FakeTransport::with_rt_status(rt_status_document());
    let server = spawn_with_link(engine_link(&transport), None).await;
    seed_model(&server);

    let response = support::request_json(&server, "PUT", "/api/volume", r#"{"muted":true}"#).await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();
    assert_eq!(body["op"], json!("mute"));
    assert_eq!(body["receipt"]["mute"], json!(true));
    assert_eq!(body["muted"], json!(true));
    // 复用既有 program_mute：控制通道上是 mute op，不是另造的 volume 状态。
    assert!(
        transport
            .calls()
            .iter()
            .any(|call| call["op"] == json!("mute") && call["mute"] == json!(true)),
        "mute must go through the existing mute op: {:?}",
        transport.calls()
    );
    // 静音不持久化（启动静音策略 KHAEN_START_MUTED 仍是唯一来源）。
    assert_eq!(persisted_db(&server), None);

    let unmuted = support::request_json(&server, "PUT", "/api/volume", r#"{"muted":false}"#)
        .await
        .json();
    assert_eq!(unmuted["muted"], json!(false));
}

#[tokio::test]
async fn put_volume_requires_exactly_one_of_db_or_muted() {
    let transport = FakeTransport::with_rt_status(rt_status_document());
    let server = spawn_with_link(engine_link(&transport), None).await;

    for body in [
        r#"{}"#,
        r#"{"db":-6,"muted":true}"#,
        r#"{"db":"-6"}"#,
        r#"{"muted":"yes"}"#,
    ] {
        let response = support::request_json(&server, "PUT", "/api/volume", body).await;
        assert_eq!(response.status, 400, "{body}: {}", response.body_text());
        assert_eq!(
            response.json()["error"]["code"],
            json!("bad_request"),
            "{body}"
        );
    }
    assert!(
        transport.calls().is_empty(),
        "no control call for invalid requests"
    );
}

#[tokio::test]
async fn process_target_reports_unavailable_and_never_fakes_success() {
    let server = spawn().await;

    let body = support::request(&server, "GET", "/api/volume").await.json();
    assert_eq!(body["ok"], json!(true));
    assert_eq!(body["available"], json!(false));
    assert_eq!(body["db"], Value::Null);
    assert_eq!(body["muted"], Value::Null);
    assert_eq!(body["applied_block"], Value::Null);
    assert_eq!(body["source"], json!("daemon-process"));
    let reason = body["reason"].as_str().expect("reason");
    assert!(
        reason.contains("process") && reason.contains("output stage"),
        "the reason must say why: {reason}"
    );

    let response = support::request_json(&server, "PUT", "/api/volume", r#"{"db":-6}"#).await;
    assert_eq!(response.status, 503, "{}", response.body_text());
    let body = response.json();
    assert_eq!(body["error"]["code"], json!("host_link_unsupported"));
    assert!(!body["error"]["message"].as_str().unwrap_or("").is_empty());
}

#[tokio::test]
async fn persisted_volume_is_reapplied_after_an_engine_restart() {
    let transport = FakeTransport::with_rt_status(rt_status_document());
    let server = spawn_with_link(engine_link(&transport), None).await;
    seed_model(&server);

    let applied = support::request_json(&server, "PUT", "/api/volume", r#"{"db":-12}"#)
        .await
        .json();
    assert_eq!(applied["persisted"], json!(true));

    // 引擎重启：输出级回到 0 dB（rt-host 没有自己的设置文件）。
    transport.simulate_engine_restart();
    assert_eq!(transport.reported_master_volume_db(), Some(0.0));
    let line = khaen_daemon::volume::restore_once(&server.state).expect("restore must run");
    assert!(
        line.contains("-12"),
        "restore line must name the value: {line}"
    );
    assert_eq!(transport.reported_master_volume_db(), Some(-12.0));

    // 再跑一轮：值一致 → 不再下发（只做一次 status 探测，不发 master_volume op）。
    let op_count = |calls: &[Value]| {
        calls
            .iter()
            .filter(|call| call["op"] == json!("master_volume"))
            .count()
    };
    let ops_before = op_count(&transport.calls());
    assert_eq!(khaen_daemon::volume::restore_once(&server.state), None);
    assert_eq!(
        op_count(&transport.calls()),
        ops_before,
        "in-sync must not push a master_volume op"
    );

    // 0 dB（默认）不探测：引擎重启后本来就是 0 dB，没有恢复这回事。
    let fresh_transport = FakeTransport::with_rt_status(rt_status_document());
    let fresh = spawn_with_link(engine_link(&fresh_transport), None).await;
    seed_model(&fresh);
    assert_eq!(khaen_daemon::volume::restore_once(&fresh.state), None);
    assert!(
        fresh_transport.calls().is_empty(),
        "0 dB must not touch the link"
    );
}

#[tokio::test]
async fn persisted_volume_survives_a_daemon_restart() {
    let dir = TempStateDir::new("volume-restart");
    let first_transport = FakeTransport::with_rt_status(rt_status_document());
    {
        let mut server = spawn_at_with_link(dir.path(), engine_link(&first_transport), None).await;
        server.sign_in().await;
        seed_model(&server);
        let body = support::request_json(&server, "PUT", "/api/volume", r#"{"db":-18}"#)
            .await
            .json();
        assert_eq!(body["persisted"], json!(true), "{body}");
    }

    // daemon 重启：同一状态目录，新引擎进程（输出级回到 0 dB）。
    let second_transport = FakeTransport::with_rt_status(rt_status_document());
    let mut server = spawn_at_with_link(dir.path(), engine_link(&second_transport), None).await;
    server.sign_in().await;
    let body = support::request(&server, "GET", "/api/volume").await.json();
    assert_eq!(body["db"], json!(0.0), "the fresh engine reports 0 dB");
    assert_eq!(body["persisted_db"], json!(-18.0), "the setting survived");
    let line = khaen_daemon::volume::restore_once(&server.state).expect("restore must run");
    assert!(line.contains("-18"), "{line}");
    assert_eq!(second_transport.reported_master_volume_db(), Some(-18.0));
}
