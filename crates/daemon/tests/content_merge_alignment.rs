//! T318d：内容声道与**当前** AES67 配置对齐（0.2.4 现场硬阻塞的回归测试）。
//!
//! 现场（N150，2026-12-12）：aes67-input.json 里有两条流 —— 2ch@槽位 0-1 与 8ch@槽位 3-10 —
//! 但 model.json 的 content_channels 只有 2 条，于是 GET /api/routing 的 inputs 只有 2 个：
//! 8 声道那一路的 8 个输入在矩阵里根本不存在，用户接不上 5.1.2 -> 4.1.2。
//!
//! 根因（已定位）：启动下发与校准 apply 走 fill_content_from_runtime，它**只在空表时补**；
//! 模型里已有 2 条旧声道就直接 return，新流的通道永远补不进来。GET 也没有调用合并。
//!
//! 本文件的判据：
//! ① 2 条旧声道 + 运行期 2ch/8ch -> 10 条（前 2 条 id 与内容原样，新增 8 条稳定 id）；
//! ② 幂等：连续合并两次，数量与 id 都不变；
//! ③ 删掉 8ch 流后：没有 cell 引用的回收，有引用的保留并标 orphaned（沿用既有规则）；
//! ④ GET /api/routing 返回 10 个 inputs，且磁盘 model.json 一个字节都没动（GET 只读）；
//! ⑤ PUT /api/aes67/input(apply=false) 之后 model.json 里就是 10 个通道（落盘路径）。

mod support;

use std::sync::Arc;

use khaen_daemon::model::{
    content_slots, merge_content_from_runtime, ContentChannel, Model, Runtime, StreamInfo,
};
use khaen_host::EngineConfig;
use serde_json::{json, Value};

use support::host_link_fake::{channels_status_document, rt_status_document, FakeTransport};
use support::TempStateDir;

// 现场两条流的稳定 id（stream_key = group:port，分隔符是 `/`，流内通道号从 0 起）。
const A0: &str = "s:239.69.67.1:5004/0";
const A1: &str = "s:239.69.67.1:5004/1";
const B3: &str = "s:239.69.69.1:5004/3";

/// 期望的 10 条内容声道（按当前槽位摆放：0,1,3,4,...,10）。
fn expected_ids() -> Vec<String> {
    let mut ids = vec![A0.to_string(), A1.to_string()];
    ids.extend((0..8).map(|channel| format!("s:239.69.69.1:5004/{channel}")));
    ids
}

fn stream(id: &str, group: &str, channels: u16, map: Vec<u16>) -> StreamInfo {
    serde_json::from_value(json!({
        "id": id,
        "group": group,
        "port": 5004,
        "payload_type": 96,
        "channels": channels,
        "map": map,
    }))
    .expect("StreamInfo")
}

/// 现场流表：A = 2ch@槽位 0-1；B = 8ch@槽位 3-10（槽位 2 故意留空）。
fn two_streams() -> Vec<StreamInfo> {
    vec![
        stream("aes67-239.69.67.1", "239.69.67.1", 2, vec![0, 1]),
        stream("aes67-239.69.69.1", "239.69.69.1", 8, (3..=10).collect()),
    ]
}

fn runtime(streams: Vec<StreamInfo>, input_channels: u16) -> Runtime {
    Runtime {
        block_frames: 128,
        sample_rate: 48_000,
        input_channels,
        dac_channels: 22,
        streams,
        source: "test",
        aes67_channels: None,
        input_mode: None,
    }
}
/// 现场 model.json 的形状：2 条旧内容声道（id / label / stream_id 都是稳定方案下的真实值），
/// 版本 7，没有任何 cells。
fn model_with_the_old_two_channels() -> Model {
    serde_json::from_value(json!({
        "schema": "khaen-model/v1",
        "version": 7,
        "dac_channels": 22,
        "content_id_scheme": "stable-v2",
        "content_channels": [
            {
                "id": A0,
                "label": "239.69.67.1:5004 ch0",
                "stream_id": "aes67-239.69.67.1",
                "channel_in_stream": 0,
                "orphaned": false,
            },
            {
                "id": A1,
                "label": "239.69.67.1:5004 ch1",
                "stream_id": "aes67-239.69.67.1",
                "channel_in_stream": 1,
                "orphaned": false,
            },
        ],
        "channels": [],
        "cells": [],
    }))
    .expect("model with the two old content channels")
}

/// 同上，但有一条重组接在 8ch 流的第 3 路上（该路 id 是 s:239.69.69.1:5004/3）。
fn model_with_a_cell_on_the_new_stream() -> Model {
    let mut model = model_with_the_old_two_channels();
    model.cells = vec![serde_json::from_value(json!({
        "in_channel": B3,
        "out_channel": "motu:5",
        "gain_db": -6.0,
        "connected": true,
    }))
    .expect("Cell")];
    model
}

fn ids(content: &[ContentChannel]) -> Vec<String> {
    content.iter().map(|channel| channel.id.clone()).collect()
}

// ---------------------------------------------------------------------------
// ① 新增流的通道补进模型，旧的 2 条原样
// ---------------------------------------------------------------------------

#[test]
fn a_new_stream_adds_its_channels_and_keeps_the_existing_two() {
    let mut model = model_with_the_old_two_channels();
    let before = model.content.clone();
    let outcome = merge_content_from_runtime(&mut model, &runtime(two_streams(), 2));
    assert_eq!(
        outcome.added, 8,
        "2ch 那一路已经在模型里，只新增 8ch 的 8 条"
    );
    assert_eq!(outcome.updated, 0, "旧 2 条的元数据本来就与流表一致");
    assert_eq!(outcome.orphaned, 0);
    assert_eq!(outcome.removed, 0);
    assert_eq!(model.content.len(), 10);
    // 前 2 条 id 与内容一个字段都没变（用户的旧接线不受影响）。
    assert_eq!(&model.content[..2], &before[..]);
    assert_eq!(
        ids(&model.content),
        expected_ids(),
        "新增 8 条必须是稳定 id s:239.69.69.1:5004/<流内通道>"
    );
    // 槽位只影响摆放：B 的第 0 路在槽位 3、第 7 路在槽位 10。
    // 槽位要在**够宽的输入总线**上算（承载两路流至少要 11 格：最大槽位 10 + 1）；
    // 比槽位窄的总线算不出槽位（编译期同样 fail-closed 拒绝），派生本身不受宽度影响。
    let slots = content_slots(&model.content, &two_streams(), 11);
    assert_eq!(slots.get("s:239.69.69.1:5004/0"), Some(&3));
    assert_eq!(slots.get("s:239.69.69.1:5004/7"), Some(&10));
    assert!(model.content.iter().all(|channel| !channel.orphaned));
    // 内容声道从来不是连接：cells 一条都不补。
    assert!(model.cells.is_empty());
}

// ---------------------------------------------------------------------------
// ② 幂等：连续合并两次，数量与 id 都不变
// ---------------------------------------------------------------------------

#[test]
fn merging_twice_is_idempotent() {
    let mut model = model_with_the_old_two_channels();
    let streams = two_streams();
    merge_content_from_runtime(&mut model, &runtime(streams.clone(), 2));
    let after_first = model.content.clone();
    let outcome = merge_content_from_runtime(&mut model, &runtime(streams, 2));
    assert!(outcome.is_empty(), "第二次合并只能是空操作: {outcome:?}");
    assert_eq!(model.content, after_first, "数量与每一条内容都不变");
    assert_eq!(model.content.len(), 10);
    assert_eq!(ids(&model.content), expected_ids());
}
// ---------------------------------------------------------------------------
// ③ 删掉 8ch 流：没引用的回收，有引用的保留并标孤儿
// ---------------------------------------------------------------------------

#[test]
fn removing_a_stream_reclaims_unreferenced_channels_and_keeps_referenced_ones() {
    let only_first = vec![stream("aes67-239.69.67.1", "239.69.67.1", 2, vec![0, 1])];

    // 一个 cell 都不引用：8 条全部回收，回到 2 条。
    let mut unreferenced = model_with_the_old_two_channels();
    merge_content_from_runtime(&mut unreferenced, &runtime(two_streams(), 2));
    let outcome = merge_content_from_runtime(&mut unreferenced, &runtime(only_first.clone(), 2));
    assert_eq!(outcome.removed, 8);
    assert_eq!(outcome.orphaned, 0);
    assert_eq!(
        ids(&unreferenced.content),
        vec![A0.to_string(), A1.to_string()]
    );
    assert!(unreferenced.content.iter().all(|channel| !channel.orphaned));

    // 第 3 路还在被一条 cell 引用：**保留原 id** 并标 orphaned，绝不改指到别的通道。
    let mut referenced = model_with_a_cell_on_the_new_stream();
    merge_content_from_runtime(&mut referenced, &runtime(two_streams(), 2));
    let outcome = merge_content_from_runtime(&mut referenced, &runtime(only_first.clone(), 2));
    assert_eq!(outcome.orphaned, 1, "被引用的那一条保留并标记");
    assert_eq!(outcome.removed, 7, "其余没人引用的 7 条回收");
    let kept: Vec<&ContentChannel> = referenced
        .content
        .iter()
        .filter(|channel| channel.id.starts_with("s:239.69.69.1:5004/"))
        .collect();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].id, B3);
    assert!(kept[0].orphaned, "必须标 orphaned，不能静默删");
    assert_eq!(kept[0].channel_in_stream, 3, "id 与流内通道原样保留");
    assert_eq!(referenced.cells[0].in_channel, B3, "cell 的接线绝不被改写");
    // 孤儿没有槽位（对外 slot = null）。
    let slots = content_slots(&referenced.content, &only_first, 2);
    assert_eq!(slots.get(B3), None);
}

// ---------------------------------------------------------------------------
// ④ GET /api/routing：内存里合并出 10 个 inputs，磁盘 model.json 不动
// ---------------------------------------------------------------------------

/// 现场 aes67-input.json（两路流：2ch@0-1 + 8ch@3-10）。
fn field_settings() -> Value {
    json!({
        "schema": "khaen-aes67-input/v1",
        "streams": [
            {"group": "239.69.67.1", "port": 5004, "payload_type": 96, "channels": 2, "map": [0, 1]},
            {
                "group": "239.69.69.1",
                "port": 5004,
                "payload_type": 96,
                "channels": 8,
                "map": [3, 4, 5, 6, 7, 8, 9, 10],
            },
        ],
    })
}

fn read_channels_status(content_channels: u64, channels: u64) -> Value {
    let mut document = channels_status_document();
    document["current"]["content_channels"] = json!(content_channels);
    document["current"]["channels"] = json!(channels);
    document["format"]["channels"] = json!(channels);
    document["input_mode"] = json!("aes67");
    document
}

fn fake_rt_host(content_channels: u64, channels: u64) -> Arc<FakeTransport> {
    FakeTransport::with_rt_status_and_channels(
        rt_status_document(),
        read_channels_status(content_channels, channels),
    )
}

fn settings_path(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join("aes67-input.json")
}

fn write_json(path: &std::path::Path, value: &Value) {
    std::fs::write(path, serde_json::to_vec_pretty(value).expect("encode json"))
        .expect("write json file");
}
#[tokio::test(flavor = "current_thread")]
async fn routing_get_reports_the_new_streams_inputs_without_writing_the_model() {
    let dir = TempStateDir::new("content-merge-get");
    write_json(&settings_path(dir.path()), &field_settings());
    let model_path = dir.path().join("model.json");
    write_json(&model_path, &json!(model_with_the_old_two_channels()));
    let before_bytes = std::fs::read(&model_path).expect("model bytes");
    let before_mtime = std::fs::metadata(&model_path)
        .expect("model metadata")
        .modified()
        .expect("model mtime");

    // rt-host 报的运行期输入总线宽度必须装得下两路流（最大槽位 10 -> 至少 11 格；设备上
    // KHAEN_INPUT_CHANNELS 与 daemon 同值）：否则这些槽位算不出来，编译期也会 fail-closed。
    // 通道本身来自模型合并 —— 数据面此时还跑着旧方案，模型才是“有哪些输入”的真相。
    let fake = fake_rt_host(11, 22);
    let mut server =
        support::spawn_at_with_link(dir.path(), support::injected_link(Arc::clone(&fake)), None)
            .await;
    server.sign_in().await;

    let response = support::request(&server, "GET", "/api/routing").await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();

    let inputs = body["inputs"].as_array().expect("inputs array");
    assert_eq!(inputs.len(), 10, "8ch 流的 8 条必须出现: {body}");
    let input_ids: Vec<&str> = inputs
        .iter()
        .filter_map(|input| input["id"].as_str())
        .collect();
    let expected = expected_ids();
    let expected_refs: Vec<&str> = expected.iter().map(String::as_str).collect();
    assert_eq!(input_ids, expected_refs);
    // 槽位 = 当前流表下的真实摆放（0,1,3..10），不是列表位置序。
    let slots: Vec<Value> = inputs.iter().map(|input| input["slot"].clone()).collect();
    assert_eq!(
        slots,
        vec![
            json!(0),
            json!(1),
            json!(3),
            json!(4),
            json!(5),
            json!(6),
            json!(7),
            json!(8),
            json!(9),
            json!(10),
        ]
    );
    assert!(
        inputs.iter().all(|input| input["orphaned"] == json!(false)),
        "当前流表里都还在，没有孤儿: {body}"
    );
    // 只在内存里：说明新增几条，且**没有**“磁盘上还没有内容声道”的那条（磁盘上有 2 条）。
    let merge_reason = body["reasons"]["inputs.merge"]
        .as_str()
        .unwrap_or_else(|| panic!("GET 必须说明这次只在内存里对齐: {body}"));
    assert!(merge_reason.contains("新增 8 条"), "{merge_reason}");
    assert!(
        body["reasons"].get("inputs").is_none(),
        "磁盘上本来就有内容声道，不该报“尚未写入模型”: {body}"
    );

    // GET 只读：磁盘上的 model.json 一个字节都没动，mtime 也没变。
    assert_eq!(
        std::fs::read(&model_path).expect("model bytes after GET"),
        before_bytes,
        "GET 绝不写 model.json"
    );
    assert_eq!(
        std::fs::metadata(&model_path)
            .expect("model metadata")
            .modified()
            .expect("model mtime"),
        before_mtime,
        "GET 连 mtime 都不许改"
    );
    // 没有写事务在途，缓存里的模型也没被改（GET 只改克隆）。
    assert_eq!(server.state.model().writes_in_flight(), 0);
    assert_eq!(server.state.model().snapshot().model.content.len(), 2);
    // 旧字段 rows 仍然来自运行期（current.content_channels = 11），新契约 inputs 是模型侧真相。
    assert_eq!(body["rows"].as_array().map(Vec::len), Some(11));
}
// ---------------------------------------------------------------------------
// ⑤ PUT /api/aes67/input(apply=false)：合并结果随整份模型落盘
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn saving_the_aes67_settings_persists_the_merged_content_channels() {
    let dir = TempStateDir::new("content-merge-put");
    // 保存前：设置文件里只有 2ch 那一路，模型里也就 2 条内容声道。
    write_json(
        &settings_path(dir.path()),
        &json!({
            "schema": "khaen-aes67-input/v1",
            "streams": [
                {"group": "239.69.67.1", "port": 5004, "payload_type": 96, "channels": 2, "map": [0, 1]},
            ],
        }),
    );
    let model_path = dir.path().join("model.json");
    write_json(&model_path, &json!(model_with_the_old_two_channels()));

    // 写路径按 EngineConfig.input_channels 校验输入总线槽位：8ch 流用到槽位 10，总线必须够宽
    // （设备上的真实配置是 KHAEN_INPUT_CHANNELS=22）。
    let engine = EngineConfig {
        block_frames: 128,
        sample_rate: 48_000,
        input_channels: 22,
        output_channels: 22,
    };
    let fake = fake_rt_host(2, 22);
    let mut server = support::spawn_at_with_engine_and_link(
        dir.path(),
        engine,
        support::injected_link(Arc::clone(&fake)),
    )
    .await;
    server.sign_in().await;

    let payload = json!({"config": field_settings(), "apply": false});
    let response =
        support::request_json(&server, "PUT", "/api/aes67/input", &payload.to_string()).await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();
    assert_eq!(body["saved"], json!(true), "{body}");
    assert_eq!(body["applied"], json!(false), "{body}");
    // 回执里的加法字段如实给出这次对齐的结果。
    let sync = &body["content_channels"];
    assert_eq!(sync["persisted"], json!(true), "{body}");
    assert_eq!(sync["total"], json!(10), "{body}");
    assert_eq!(sync["added"], json!(8), "{body}");
    assert_eq!(sync["removed"], json!(0), "{body}");
    assert_eq!(sync["reason"], Value::Null, "{body}");

    // 落盘路径：直接读文件（不靠内存缓存），10 条内容声道都在。
    let stored: Value =
        serde_json::from_slice(&std::fs::read(&model_path).expect("model.json")).expect("json");
    println!(
        "model.json content_channels = {}",
        serde_json::to_string_pretty(&stored["content_channels"]).expect("json")
    );
    let stored_ids: Vec<&str> = stored["content_channels"]
        .as_array()
        .expect("content channels")
        .iter()
        .filter_map(|channel| channel["id"].as_str())
        .collect();
    let expected = expected_ids();
    let expected_refs: Vec<&str> = expected.iter().map(String::as_str).collect();
    assert_eq!(stored_ids, expected_refs);
    assert_eq!(stored["content_id_scheme"], json!("stable-v2"));
    assert_eq!(
        stored["version"],
        json!(7),
        "对齐不是一次 commit：版本号不动"
    );
    assert_eq!(stored["cells"], json!([]), "内容声道不补任何连接");
    // 缓存也更新了（后续写路径看到的是同一份模型）。
    assert_eq!(server.state.model().snapshot().model.content.len(), 10);

    // 幂等：同样的设置再保存一次，内容声道不变、也不再写盘（回执说“已经一致”）。
    let response =
        support::request_json(&server, "PUT", "/api/aes67/input", &payload.to_string()).await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();
    assert_eq!(
        body["content_channels"]["persisted"],
        json!(false),
        "{body}"
    );
    assert_eq!(body["content_channels"]["total"], json!(10), "{body}");
    assert!(
        body["content_channels"]["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("一致")),
        "{body}"
    );
}
