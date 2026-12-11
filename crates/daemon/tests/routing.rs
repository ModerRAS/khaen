//! T92：GET /api/routing 只读路由矩阵 —— 端到端测试（真实 TCP 打真实 axum 服务）。
//!
//! 覆盖：① 未登录 401；② 登录后 200 且响应含 `ok`/`rows`/`columns`/`crosspoints`/`reasons`/`source`；
//! ③ 没有任何数据源时 `reasons` 有说明且 `crosspoints` 为空；④ channels status 不可用时回退
//! daemon 方案库的解码方案结构（`source="plan-inspect"`）。
//!
//! rt-host 用与生产同一份行协议编解码的脚本化假传输（Windows 可跑）；真机 N150 的
//! channels status 空口验证属 NOT_RUN。

mod support;

use std::sync::Arc;

use khaen_host::plan::RoutingSection;
use serde_json::{json, Value};

use support::host_link_fake::{channels_status_document, rt_status_document, FakeTransport};
use support::TempStateDir;

/// rt-host 控制 status 文档：指定当前 graph_id（方案库关联键）。
fn rt_status(graph_id: &str) -> Value {
    let mut status = rt_status_document();
    status["graph_id"] = json!(graph_id);
    status
}

/// channels status 文档：补齐真实 rt-host 现在会报的 content_channels / channels / input_mode。
fn channels_status(content_channels: u64, channels: u64) -> Value {
    let mut document = channels_status_document();
    document["current"]["content_channels"] = json!(content_channels);
    document["current"]["channels"] = json!(channels);
    document["format"]["channels"] = json!(channels);
    document["input_mode"] = json!("aes67");
    document
}

/// 一份 routing.dac_channels=4 的 identity 方案（content.in_channels=2）。
fn plan_with_routing() -> (Vec<u8>, String) {
    let mut plan = support::plan_fixture::identity_plan();
    plan.routing = Some(RoutingSection {
        dac_channels: 4,
        routes: vec![(0, 0), (1, 2)],
    });
    let graph_id = plan.graph_id_hex();
    (plan.encode_checked().expect("encode plan"), graph_id)
}

// ---------------------------------------------------------------------------
// ① 认证：与其它 /api 端点同一守卫
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn routing_requires_a_session() {
    let dir = TempStateDir::new("routing-anon");
    let server = support::spawn_at(dir.path()).await;
    let response = support::request_with(&server, "GET", "/api/routing", &[], None).await;
    assert_eq!(response.status, 401, "{}", response.body_text());
    assert_eq!(response.json()["error"]["code"], "unauthorized");
}

// ---------------------------------------------------------------------------
// ② 主来源：rt-host channels status
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn routing_reports_the_live_channels_status_matrix() {
    let fake =
        FakeTransport::with_rt_status_and_channels(rt_status("graph-live"), channels_status(2, 4));
    let link = support::injected_link(Arc::clone(&fake));
    let server = support::spawn_with_link(link, None).await;

    let response = support::request(&server, "GET", "/api/routing").await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();

    // 形状：ok / rows / columns / crosspoints / reasons / source 全在，来源是 channels status。
    assert_eq!(body["ok"], true);
    assert_eq!(body["schema"], "khaen-routing/v1");
    assert_eq!(body["source"], "rt-host-channels-status");

    // columns = 输出通道（DAC 0..3），来自 channels_status.current.channels。
    let columns = body["columns"].as_array().expect("columns array");
    assert_eq!(columns.len(), 4);
    assert_eq!(columns[0], json!({"id": 0, "label": "DAC 0"}));
    assert_eq!(columns[3], json!({"id": 3, "label": "DAC 3"}));

    // rows = 内容声道（content_channels=2）；名字来自默认 profile 的 AES67 ch0=L / ch1=R。
    let rows = body["rows"].as_array().expect("rows array");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0], json!({"id": "L", "label": "L"}));
    assert_eq!(rows[1], json!({"id": "R", "label": "R"}));

    // crosspoints：现有来源没有 per-crosspoint 的 gain/polarity/delay -> 空数组 + 原因。
    assert_eq!(body["crosspoints"], json!([]));
    let reasons = body["reasons"].as_object().expect("reasons object");
    assert!(
        reasons["crosspoints"]
            .as_str()
            .is_some_and(|reason| reason.contains("0 dB")),
        "crosspoints must be explained: {body}"
    );
    assert!(!reasons.contains_key("rows"), "rows are known: {body}");
    assert!(
        !reasons.contains_key("columns"),
        "columns are known: {body}"
    );
    assert!(!reasons.contains_key("source"), "source is known: {body}");

    // 数据确实只来自 status + channels_status，没有读别的来源。
    let ops: Vec<String> = fake
        .calls()
        .iter()
        .filter_map(|call| call["op"].as_str().map(str::to_string))
        .collect();
    assert_eq!(ops, vec!["status", "channels_status"]);
}

// ---------------------------------------------------------------------------
// ③ 没有任何数据源：空数组 + reasons 说明（绝不编数值）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn routing_without_a_source_is_empty_and_explained() {
    // process 目标：没有 rt-host channels status，方案库也没有记录。
    let server = support::spawn().await;
    let response = support::request(&server, "GET", "/api/routing").await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();

    assert_eq!(body["ok"], true);
    assert_eq!(body["rows"], json!([]));
    assert_eq!(body["columns"], json!([]));
    assert_eq!(body["crosspoints"], json!([]));
    assert!(body["source"].is_null(), "{body}");

    let reasons = body["reasons"].as_object().expect("reasons object");
    for path in ["rows", "columns", "crosspoints", "source"] {
        let reason = reasons
            .get(path)
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("reasons.{path} must explain the missing data: {body}"));
        assert!(
            !reason.is_empty(),
            "reasons.{path} must not be empty: {body}"
        );
    }
    // crosspoints 空是因为没有数据源，不是因为"全 0 dB"。
    assert!(
        reasons["crosspoints"]
            .as_str()
            .is_some_and(|reason| reason.contains("placeholders")),
        "{body}"
    );
}

// ---------------------------------------------------------------------------
// ④ 回退：channels status 不可用 -> 方案库的解码方案结构（source="plan-inspect"）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn routing_falls_back_to_the_decoded_plan_when_channels_status_fails() {
    let (bytes, graph_id) = plan_with_routing();
    // rt-host 的 status 可用（报当前 graph_id），但 channels_status 没接通（旧 rt-host）。
    let fake = FakeTransport::with_rt_status(rt_status(&graph_id));
    fake.push_reply(rt_status(&graph_id));
    fake.push_error_reply("unsupported", "channels ops are not wired in this rt-host");
    let link = support::injected_link(Arc::clone(&fake));
    let server = support::spawn_with_link(link, None).await;

    let upload = support::request_bytes(
        &server,
        "POST",
        "/api/plan/upload",
        "application/octet-stream",
        &bytes,
    )
    .await;
    assert_eq!(upload.status, 201, "{}", upload.body_text());

    let response = support::request(&server, "GET", "/api/routing").await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();

    assert_eq!(body["source"], "plan-inspect");
    // rows = 方案 content.in_channels（2），columns = 方案 routing.dac_channels（4）。
    assert_eq!(body["rows"].as_array().map(Vec::len), Some(2));
    assert_eq!(body["columns"].as_array().map(Vec::len), Some(4));
    assert_eq!(body["columns"][2], json!({"id": 2, "label": "DAC 2"}));
    // 输入模式未知（channels status 不可用）：不猜内容声道名字，如实 null + 原因。
    assert!(body["rows"][0]["label"].is_null(), "{body}");
    let reasons = body["reasons"].as_object().expect("reasons object");
    assert!(
        reasons["rows.labels"]
            .as_str()
            .is_some_and(|reason| reason.contains("input mode")),
        "{body}"
    );
    assert!(reasons["crosspoints"].as_str().is_some());
    assert!(!reasons.contains_key("rows"), "{body}");
    assert!(!reasons.contains_key("columns"), "{body}");
}

// ---------------------------------------------------------------------------
// ⑤ 新装（全新状态目录）+ rt-host 可达：inputs 按运行期流表只读推导，PUT c0 能落地
//    （0.1.92 的 P0：inputs=[]，PUT 任何格子 422 `known: []`，新装建不起路由矩阵）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn fresh_state_dir_can_route_a_runtime_content_channel() {
    let fake =
        FakeTransport::with_rt_status_and_channels(rt_status("graph-fresh"), channels_status(2, 2));
    let link = support::injected_link(Arc::clone(&fake));
    // 自动 setup/login 的服务；model.json 由本测试自己检查（daemon 测试进程不跑 main 的种子线程）。
    let server = support::spawn_with_link(link, None).await;
    let model_path = server.state_dir.join("model.json");

    // 1) GET /api/routing：磁盘上还没有 model.json，inputs 仍按**同一份** channels_status 推导。
    let response = support::request(&server, "GET", "/api/routing").await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();
    assert_eq!(body["inputs"].as_array().map(Vec::len), Some(2), "{body}");
    assert_eq!(body["inputs"][0]["id"], json!("s:bus/0"));
    assert_eq!(body["inputs"][0]["source"], json!("bus:0"));
    assert_eq!(body["inputs"][1]["id"], json!("s:bus/1"));
    assert!(
        body["reasons"]["inputs"]
            .as_str()
            .is_some_and(|reason| reason.contains("首次写入路由时会落盘")),
        "derived inputs must be explained: {body}"
    );
    // 推导只补“有哪些输入”，不补任何连接：空 cells 仍然是静音。
    assert_eq!(body["cells"], json!([]));
    assert!(!model_path.exists(), "GET must not write model.json");
    // 一次 GET 仍然只发 status + channels_status 两个控制请求（复用同一份文档，不额外往返）。
    let ops: Vec<String> = fake
        .calls()
        .iter()
        .filter_map(|call| call["op"].as_str().map(str::to_string))
        .collect();
    assert_eq!(ops, vec!["status", "channels_status"], "{body}");

    // 2) PUT c0 -> motu:0：0.1.92 这里是 422 `known: []`；现在必须 200 并把内容声道落盘。
    let response = support::request_json(
        &server,
        "PUT",
        "/api/routing",
        &json!({ "cells": [{ "in_channel": "s:bus/0", "out_channel": "motu:0", "gain_db": -6.0, "connected": true }] })
            .to_string(),
    )
    .await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();
    assert_eq!(body["cells"].as_array().map(Vec::len), Some(1), "{body}");
    assert_eq!(body["cells"][0]["in_channel"], json!("s:bus/0"));
    assert_eq!(body["cells"][0]["out_channel"], json!("motu:0"));
    assert_eq!(body["config_version"], json!(1));

    // 3) 落盘：model.json 里 content_channels 已持久化（不是只活在内存里）。
    let raw = std::fs::read(&model_path).expect("the first routing write persists model.json");
    let stored: Value = serde_json::from_slice(&raw).expect("model.json json");
    let ids: Vec<Value> = stored["content_channels"]
        .as_array()
        .expect("content channels")
        .iter()
        .map(|content| content["id"].clone())
        .collect();
    assert_eq!(ids, vec![json!("s:bus/0"), json!("s:bus/1")]);
    assert_eq!(stored["cells"].as_array().map(Vec::len), Some(1));
    assert_eq!(stored["cells"][0]["in_channel"], json!("s:bus/0"));
}
// ---------------------------------------------------------------------------
// ⑥ 交点滤波（T308）：PUT 原样落盘、GET 原样回显；非法值 400（真实 HTTP）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn cell_filter_round_trips_through_the_routing_api_and_rejects_invalid_values() {
    let fake = FakeTransport::with_rt_status_and_channels(
        rt_status("graph-filter"),
        channels_status(2, 2),
    );
    let link = support::injected_link(Arc::clone(&fake));
    let server = support::spawn_with_link(link, None).await;

    let filter = json!({
        "kind": "low_cut",
        "hz": 63.5,
        "filter_type": "LR4",
        "mode": "iir",
        "taps": null
    });
    let response = support::request_json(
        &server,
        "PUT",
        "/api/routing",
        &json!({
            "cells": [{
                "in_channel": "s:bus/0",
                "out_channel": "motu:0",
                "gain_db": -6.0,
                "connected": true,
                "filter": filter
            }]
        })
        .to_string(),
    )
    .await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();
    assert_eq!(body["cells"][0]["filter"], filter, "{body}");

    // GET 原样回显（hz 不取整，taps 形状一致）。
    let response = support::request(&server, "GET", "/api/routing").await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();
    assert_eq!(body["cells"][0]["filter"], filter, "{body}");

    // filter:null = 明确无滤波（与缺字段等价）。
    let response = support::request_json(
        &server,
        "PUT",
        "/api/routing",
        &json!({
            "cells": [{
                "in_channel": "s:bus/0",
                "out_channel": "motu:0",
                "gain_db": -6.0,
                "connected": true,
                "filter": null
            }]
        })
        .to_string(),
    )
    .await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    assert_eq!(response.json()["cells"][0]["filter"], Value::Null);

    // 非法滤波 -> 400 + 明确原因（不是 200，也不是静默清掉）。
    for bad in [
        json!({ "kind": "low_cut", "hz": 30000.0, "filter_type": "LR4", "mode": "iir" }),
        json!({ "kind": "bandpass", "hz": 60.0, "filter_type": "LR4", "mode": "iir" }),
    ] {
        let response = support::request_json(
            &server,
            "PUT",
            "/api/routing",
            &json!({
                "cells": [{
                    "in_channel": "s:bus/0",
                    "out_channel": "motu:0",
                    "gain_db": -6.0,
                    "filter": bad
                }]
            })
            .to_string(),
        )
        .await;
        assert_eq!(response.status, 400, "{}", response.body_text());
        let error = response.json();
        assert_eq!(error["error"]["code"], "bad_request", "{error}");
        assert!(
            error["error"]["message"]
                .as_str()
                .is_some_and(|message| !message.is_empty()),
            "{error}"
        );
    }
}

// ---------------------------------------------------------------------------
// ⑦ 非法 in_channel 的错误文案锁定稳定 id 的**斜杠**形态（T318c）
// ---------------------------------------------------------------------------

/// 0.2.4 之前 daemon 曾把稳定 id 写成 `s:<stream_key>:<ch>`（冒号）；统一成斜杠后，
/// 用户可见的错误文案必须教用户用斜杠形态，否则刚收口的格式又会被文案传播回去。
#[tokio::test(flavor = "current_thread")]
async fn invalid_in_channel_error_names_the_slash_id_shape() {
    let fake = FakeTransport::with_rt_status_and_channels(
        rt_status("graph-id-shape"),
        channels_status(2, 2),
    );
    let link = support::injected_link(Arc::clone(&fake));
    let server = support::spawn_with_link(link, None).await;

    // 缺 in_channel -> 422 invalid_range：message 必须给出 `s:<stream_key>/<ch>` 与斜杠示例。
    let response = support::request_json(
        &server,
        "PUT",
        "/api/routing",
        &json!({ "cells": [{ "out_channel": "motu:0", "gain_db": 0.0 }] }).to_string(),
    )
    .await;
    assert_eq!(response.status, 422, "{}", response.body_text());
    let error = response.json();
    assert_eq!(error["error"]["code"], "invalid_range", "{error}");
    let message = error["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("s:<stream_key>/<ch>"),
        "错误文案必须给出斜杠形态的 id 形状: {error}"
    );
    assert!(
        message.contains("s:239.69.69.1:5004/2"),
        "示例也必须用斜杠形态（冒号只属于 group:port 内部）: {error}"
    );
    assert!(
        !message.contains("s:<stream_key>:<ch>"),
        "不能再教用户用冒号分隔: {error}"
    );
}
