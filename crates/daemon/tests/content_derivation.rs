//! T313 + T318b：内容声道由当前 AES67 配置派生，**身份是 (流, 流内通道) 而不是槽位**。
//!
//! 现场 1（T313）：两条流都保存成功，但路由矩阵里只有 2 个输入——新流的 8 个通道根本不存在，
//! 用户没法把它们接进矩阵。根因是 content 只在空表时补一次。
//! 现场 2（T318b）：id 曾经是槽位派生（`c<槽位>`）。用户把前面那条流从 2ch 改成 8ch，后面流的
//! 槽位整体平移，于是接线**静默接到别的信号上**（界面正常、声音接错）。
//!
//! 本文件的判据：id 只由 (流稳定键, 流内通道) 决定；槽位只影响顺序与 `inputs[].slot`。

use serde_json::json;

use khaen_daemon::model::{
    content_from_streams, content_slots, merge_content_from_runtime, Cell, Model, Runtime,
    StreamInfo,
};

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

fn model_with(cells: Vec<Cell>) -> Model {
    serde_json::from_value(json!({
        "schema": "khaen-model/v1",
        "version": 1,
        "dac_channels": 22,
        "content_channels": [],
        "channels": [],
        "cells": cells,
    }))
    .expect("Model")
}

fn cell(in_channel: &str, out_channel: &str) -> Cell {
    serde_json::from_value(json!({
        "in_channel": in_channel,
        "out_channel": out_channel,
        "gain_db": 0.0,
    }))
    .expect("Cell")
}

/// 两路流：A（有名）2ch → 槽位 0,1；B（有名）8ch → 槽位 3..10（故意留一个槽位 2 的空洞）。
fn two_streams() -> Vec<StreamInfo> {
    vec![
        stream("Zidoo bridge 2ch", "239.69.67.1", 2, vec![0, 1]),
        stream("192.168.63.63:252d", "239.69.0.1", 8, (3..=10).collect()),
    ]
}

/// 稳定 id 是 `s:<group:port>/<流内通道>`：与槽位无关。
const A0: &str = "s:239.69.67.1:5004/0";
const A1: &str = "s:239.69.67.1:5004/1";
const B0: &str = "s:239.69.0.1:5004/0";
const B2: &str = "s:239.69.0.1:5004/2";

#[test]
fn content_follows_the_current_aes67_configuration() {
    let mut model = model_with(Vec::new());
    let outcome = merge_content_from_runtime(&mut model, &runtime(two_streams(), 22));
    assert_eq!(outcome.added, 10, "2 + 8 个槽位都应出现");
    let ids: Vec<&str> = model.content.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            A0,
            A1,
            B0,
            "s:239.69.0.1:5004/1",
            B2,
            "s:239.69.0.1:5004/3",
            "s:239.69.0.1:5004/4",
            "s:239.69.0.1:5004/5",
            "s:239.69.0.1:5004/6",
            "s:239.69.0.1:5004/7",
        ],
        "id 由 (流, 流内通道) 决定、按槽位升序摆放；槽位 2 的空洞不产生任何 id"
    );
    assert!(model.content.iter().all(|c| !c.orphaned));
    // 标签来自流名 + 流内序号（不是槽位号）。
    assert_eq!(model.content[0].label, "Zidoo bridge 2ch ch0");
    assert_eq!(model.content[2].label, "192.168.63.63:252d ch0");
    assert_eq!(model.content[2].channel_in_stream, 0);
    // 槽位只用于摆放：B 的第一路现在落在槽位 3。
    let slots = content_slots(&model.content, &two_streams(), 22);
    assert_eq!(slots.get(B0), Some(&3));
    assert_eq!(slots.get(B2), Some(&5));
}

#[test]
fn reordering_the_map_keeps_existing_cells_valid() {
    let mut model = model_with(vec![cell(B2, "motu:3")]);
    merge_content_from_runtime(&mut model, &runtime(two_streams(), 22));
    // 第二路 map 反序：槽位集合不变，但每路流的“第几路”落在哪个槽位变了。
    let reversed: Vec<u16> = (3..=10).rev().collect();
    let reordered = vec![
        stream("Zidoo bridge 2ch", "239.69.67.1", 2, vec![0, 1]),
        stream("192.168.63.63:252d", "239.69.0.1", 8, reversed),
    ];
    let outcome = merge_content_from_runtime(&mut model, &runtime(reordered.clone(), 22));
    assert_eq!(outcome.added, 0, "重排不应新增声道");
    assert_eq!(outcome.orphaned, 0);
    let b2 = model
        .content
        .iter()
        .find(|c| c.id == B2)
        .expect("B 的第 2 路仍在");
    assert_eq!(b2.channel_in_stream, 2, "身份是流内第 2 路，不随槽位变");
    assert_eq!(b2.stream_id, "192.168.63.63:252d");
    assert!(model.cells.iter().any(|cell| cell.in_channel == B2));
    // 槽位跟着 map 走：反序后流内第 2 路落在槽位 8（map[2] = 8）。
    let slots = content_slots(&model.content, &reordered, 22);
    assert_eq!(slots.get(B2), Some(&8));
}

#[test]
fn removing_a_stream_keeps_referenced_channels_as_orphans() {
    let mut model = model_with(vec![cell(B2, "motu:3")]);
    merge_content_from_runtime(&mut model, &runtime(two_streams(), 22));
    // 只留第一路。
    let only_first = vec![stream("Zidoo bridge 2ch", "239.69.67.1", 2, vec![0, 1])];
    let outcome = merge_content_from_runtime(&mut model, &runtime(only_first.clone(), 22));
    assert_eq!(
        outcome.orphaned, 1,
        "B 的第 2 路被 cell 引用，必须保留并标记"
    );
    assert!(outcome.removed >= 7, "其余没人引用的通道应回收");
    let b2 = model
        .content
        .iter()
        .find(|c| c.id == B2)
        .expect("孤儿保留原 id");
    assert!(b2.orphaned, "必须标 orphaned，不能静默删");
    assert_eq!(b2.stream_id, "192.168.63.63:252d");
    assert_eq!(b2.channel_in_stream, 2);
    // 孤儿没有槽位（= inputs[].slot 为 null）。
    assert_eq!(content_slots(&model.content, &only_first, 22).get(B2), None);
    let ids: Vec<&str> = model.content.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, vec![A0, A1, B2]);
}

#[test]
fn content_from_streams_ids_do_not_depend_on_slots() {
    let content = content_from_streams(&two_streams(), 22);
    let ids: Vec<&str> = content.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids.first(), Some(&A0));
    assert_eq!(ids.last(), Some(&"s:239.69.0.1:5004/7"));
    assert!(
        !ids.iter().any(|id| id.starts_with("c")),
        "不能再出现槽位 id"
    );
    // 同一份流表换个 map（槽位整体后移 1）：id 一个都不变，只有槽位变。
    let shifted = vec![
        stream("Zidoo bridge 2ch", "239.69.67.1", 2, vec![0, 1]),
        stream("192.168.63.63:252d", "239.69.0.1", 8, (4..=11).collect()),
    ];
    let moved = content_from_streams(&shifted, 22);
    let moved_ids: Vec<&str> = moved.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, moved_ids, "槽位平移不改身份");
    let slots = content_slots(&moved, &shifted, 22);
    assert_eq!(slots.get(B0), Some(&4));
}

/// 现场回归（2026-12-11，0.2.3 设备）：运行期 content_channels 只有 **2**，
/// 而 8ch 流的 map 用到槽位 3..10。旧实现按 slot >= input_channels 静默丢弃，
/// 于是矩阵里只剩 2 条，用户根本没有格子可接。
///
/// 派生必须按**实际用到的最大槽位**给出 10 条；宽度事实交给建 plan 时扩宽。
#[test]
fn narrow_runtime_width_does_not_drop_stream_channels() {
    let mut model = model_with(Vec::new());
    let outcome = merge_content_from_runtime(&mut model, &runtime(two_streams(), 2));
    assert_eq!(outcome.added, 10, "宽度 2 时仍应派生 10 条");
    assert_eq!(model.content.len(), 10);
    let wide = khaen_daemon::model::input_width_for_streams(&two_streams(), 2);
    assert_eq!(
        wide, 11,
        "建 plan 时输入总线必须扩到 11 格（最大槽位 10 + 1）"
    );
}

// ---------------------------------------------------------------------------
// ⑦ audio-profile 回读的输入槽位：同一套稳定解析（T318c）
// ---------------------------------------------------------------------------

/// `GET /api/audio-profile` 的 `inputs.sources[aes67].channels[].channel` 必须报**真实总线槽位**，
/// 不是 content 列表位置：旧实现只解析 `c<槽位>`，稳定 id 下退化成位置序，
/// 槽位有空洞时（2ch@0-1 + 8ch@3-10）每条声道的槽位都报偏。
#[test]
fn audio_profile_readback_reports_the_real_bus_slots_for_stable_ids() {
    let streams = two_streams();
    let input_channels = khaen_daemon::model::input_width_for_streams(&streams, 2);
    assert_eq!(
        input_channels, 11,
        "8ch 流的 map 用到槽位 10 -> 总线要 11 格"
    );
    let content = content_from_streams(&streams, input_channels);
    let model: Model = serde_json::from_value(json!({
        "schema": "khaen-model/v1",
        "version": 1,
        "dac_channels": 2,
        "content_id_scheme": "stable-v2",
        "content_channels": serde_json::to_value(&content).expect("content channels"),
        "channels": [],
        "cells": [],
        "fingerprint": {
            "streams": serde_json::to_value(&streams).expect("fingerprint streams"),
            "input_channels": input_channels,
            "block_frames": 128,
            "sample_rate": 48_000,
            "digest": "",
        },
    }))
    .expect("model with a recorded stream table");

    let profile =
        khaen_daemon::audio_profile::model::AudioProfile::from_model_with_reasons(&model).0;
    assert_eq!(profile.input_channels, 11, "输入宽度取模型指纹");
    let aes67 = profile
        .sources
        .iter()
        .find(|source| source.kind == khaen_daemon::audio_profile::model::SourceKind::Aes67)
        .expect("aes67 source");
    let slots: Vec<u16> = aes67
        .channels
        .iter()
        .map(|channel| channel.channel)
        .collect();
    assert_eq!(
        slots,
        vec![0, 1, 3, 4, 5, 6, 7, 8, 9, 10],
        "槽位来自稳定 id + 模型流表（0,1,3..10），不是 content 列表位置序 0..9"
    );
    assert_eq!(aes67.channels.len(), 10, "10 条内容声道一条不少");
    assert!(
        profile.sources.iter().any(|source| !matches!(
            source.kind,
            khaen_daemon::audio_profile::model::SourceKind::Aes67
        )),
        "声卡输入那条仍然在（保持默认）"
    );
}

/// 稳定 id 但流表里没有它（孤儿）：槽位**未知**，不许拿列表位置冒充。
#[test]
fn audio_profile_readback_does_not_guess_slots_for_orphaned_stable_ids() {
    let streams = two_streams();
    let content = content_from_streams(&streams, 11);
    // 指纹里只留第一路流：8ch 那条派生出来的 8 条声道都成了孤儿（槽位未知）。
    let only_first = vec![streams[0].clone()];
    let model: Model = serde_json::from_value(json!({
        "schema": "khaen-model/v1",
        "version": 1,
        "dac_channels": 2,
        "content_id_scheme": "stable-v2",
        "content_channels": serde_json::to_value(&content).expect("content channels"),
        "channels": [],
        "cells": [],
        "fingerprint": {
            "streams": serde_json::to_value(&only_first).expect("fingerprint streams"),
            "input_channels": 11,
            "block_frames": 128,
            "sample_rate": 48_000,
            "digest": "",
        },
    }))
    .expect("model with only the first stream");

    let (profile, reasons) =
        khaen_daemon::audio_profile::model::AudioProfile::from_model_with_reasons(&model);
    let aes67 = profile
        .sources
        .iter()
        .find(|source| source.kind == khaen_daemon::audio_profile::model::SourceKind::Aes67)
        .expect("aes67 source");
    let slots: Vec<u16> = aes67
        .channels
        .iter()
        .map(|channel| channel.channel)
        .collect();
    assert_eq!(slots, vec![0, 1], "只报真实存在的两条（A 的 2ch）");
    assert!(
        reasons
            .keys()
            .any(|key| key.starts_with("profile.inputs.sources[aes67].channels[")),
        "解析不出槽位的孤儿必须留原因: {reasons:?}"
    );
}
