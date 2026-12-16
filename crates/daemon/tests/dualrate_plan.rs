//! 真实 dualrate-cal 4.1.2 13-lane 分支 FIR 方案经 daemon `/api/plan/upload` → prepare → commit。
//!
//! 这是 T403/分支 FIR 生产链路的“daemon 能收并下发”验证：plan 是 ABI v3、`post_fir=None`，
//! 13 lane（7 LF + 6 HF），22 DAC 路由只写 7 个 DAC。真实 plan 数据不进仓库，测试默认 ignore；
//! 运行时设置 `KHAEN_DUALRATE_PLAN` 指向 dualrate.plan（建议 `evidence/demo-412-device22/dualrate.plan`）。
//! 使用 fake rt-host（不连设备、不出声）。

mod support;

use std::sync::Arc;

use khaen_host::engine::EngineConfig;
use khaen_host::plan::Plan;
use khaen_host::sha256_hex;
use serde_json::{json, Value};

use support::host_link_fake::{rt_status_document, FakeTransport};

#[tokio::test(flavor = "current_thread")]
#[ignore = "real data: set KHAEN_DUALRATE_PLAN to a 13-lane dualrate plan (block 128)"]
async fn real_dualrate_13_lane_plan_uploads_prepares_and_commits_through_daemon() {
    let path = std::env::var("KHAEN_DUALRATE_PLAN").expect("KHAEN_DUALRATE_PLAN");
    let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    let plan = Plan::decode(&bytes).expect("decode dualrate plan");
    assert!(
        plan.post_fir.is_none(),
        "branch plan must be ABI v3 / post_fir=None"
    );
    assert_eq!(plan.sample_rate, 48_000);
    assert_eq!(plan.block_size, 128);
    let routing = plan.routing.as_ref().expect("routing");
    assert_eq!(routing.dac_channels, 22);
    assert_eq!(plan.content.as_ref().map(|c| c.out_lanes), Some(13));
    let graph_id = plan.graph_id_hex();
    let sha = sha256_hex(&bytes);

    let mut status = rt_status_document();
    status["graph_id"] = json!(graph_id);
    status["format"]["sample_rate"] = json!(48_000);
    status["format"]["block_size"] = json!(128);
    status["format"]["channels"] = json!(22);
    status["control_format"] = status["format"].clone();
    let fake = FakeTransport::with_rt_status(status);
    let link = support::injected_link(Arc::clone(&fake));
    let engine = EngineConfig {
        block_frames: 128,
        sample_rate: 48_000,
        input_channels: 22,
        output_channels: 22,
    };
    let server = support::spawn_with_engine_and_link(engine, link).await;
    // FakeTransport 默认 prepare/commit 固定回 graph-2；真实 rt-host 会回传 plan.graph_id。
    // 这里脚本化两次回执，让 daemon 按真实 graph_id 关联 plan（否则 history 的 sha 关联不上）。
    fake.push_reply(json!({
        "ok": true,
        "engine_token": "0123456789abcdef",
        "planned_version": 2,
        "graph_id": graph_id,
        "admission": { "accepted": true, "budget": {} },
    }));
    fake.push_reply(json!({
        "ok": true,
        "applied_block": 11,
        "version": 2,
        "all_ack": true,
        "graph_id": graph_id,
    }));

    // 1) 上传：13 lane / 22 DAC / 4 段？plan 有 content/crossover/matrix/routing（无 protection）→ 4 段。
    let response = support::request_bytes(
        &server,
        "POST",
        &format!("/api/plan/upload?sha256={sha}"),
        "application/octet-stream",
        &bytes,
    )
    .await;
    assert_eq!(response.status, 201, "{}", response.body_text());
    let body = response.json();
    assert_eq!(body["sha256"], Value::String(sha.clone()));
    assert_eq!(body["graph_id"], Value::String(graph_id.clone()));
    assert_eq!(body["block_size"], Value::from(128));
    assert_eq!(body["sample_rate"], Value::from(48_000));
    assert_eq!(body["layout"]["out_lanes"], Value::from(13));
    assert_eq!(body["layout"]["in_channels"], Value::from(22));
    assert_eq!(body["routing"]["dac_channels"], Value::from(22));
    assert_eq!(body["routing"]["mapping"].as_array().map(Vec::len), Some(7));
    assert_eq!(body["admission"]["accepted"], Value::Bool(true));
    assert_eq!(body["created"], Value::Bool(true));

    // 2) prepare：daemon 读同一份 plan 文件并生成 engine_token；fake rt-host 收到 prepare。
    let temp = support::plan_fixture::TempPlan::new("dualrate-branch", &bytes);
    let prepare_body = json!({
        "plan_path": temp.path(),
        "plan_sha256": temp.sha256(),
    })
    .to_string();
    let response = support::request_json(&server, "POST", "/api/prepare", &prepare_body).await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let prepare = response.json();
    assert_eq!(prepare["graph_id"], Value::String(graph_id.clone()));
    let token = prepare["engine_token"]
        .as_str()
        .expect("prepare engine_token")
        .to_string();
    assert_eq!(fake.op_count("prepare"), 1);

    // 3) commit：fake 记录，daemon 返回版本与 graph；保持 13-lane 路由结构。
    let commit_body = json!({ "engine_token": token }).to_string();
    let response = support::request_json(&server, "POST", "/api/commit", &commit_body).await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let commit = response.json();
    assert_eq!(commit["graph_id"], Value::String(graph_id.clone()));
    assert!(commit["version"].as_u64().is_some(), "{commit}");
    assert_eq!(fake.op_count("prepare"), 1);
    assert_eq!(fake.op_count("commit"), 1);

    // 4) history：刚 commit 的版本在 entries 里，带 plan sha / graph / 真实来源。
    let response = support::request(&server, "GET", "/api/plan/history?limit=10").await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let history = response.json();
    let entries = history["entries"].as_array().expect("entries");
    let entry = entries
        .iter()
        .find(|e| e["graph_id"] == json!(graph_id) && e["sha256"] == json!(sha))
        .expect("committed dualrate plan entry");
    assert_eq!(entry["source"], Value::String("commit".into()));
    assert!(entry["applied_block"].as_u64().is_some());
}
