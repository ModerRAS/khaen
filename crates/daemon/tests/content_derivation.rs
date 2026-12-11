//! T313：内容声道必须由当前 AES67 配置派生（槽位为 id、合并而非重建）。
//!
//! 现场：两条流都保存成功，但路由矩阵里只有 2 个输入——新流的 8 个通道根本不存在，
//! 用户没法把它们接进矩阵。根因是 content 只在空表时补一次。

use serde_json::json;

use khaen_daemon::model::{
    content_from_streams, merge_content_from_runtime, Cell, Model, Runtime, StreamInfo,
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

fn two_streams() -> Vec<StreamInfo> {
    vec![
        stream("Zidoo bridge 2ch", "239.69.67.1", 2, vec![0, 1]),
        stream("192.168.63.63:252d", "239.69.0.1", 8, (3..=10).collect()),
    ]
}

#[test]
fn content_follows_the_current_aes67_configuration() {
    let mut model = model_with(Vec::new());
    let outcome = merge_content_from_runtime(&mut model, &runtime(two_streams(), 22));
    assert_eq!(outcome.added, 10, "2 + 8 个槽位都应出现");
    let ids: Vec<&str> = model.content.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["c0", "c1", "c3", "c4", "c5", "c6", "c7", "c8", "c9", "c10"],
        "id 取自槽位，且按槽位升序；不连续处不产生空洞 id"
    );
    assert!(model.content.iter().all(|c| !c.orphaned));
    // 标签来自流名 + 流内序号（不是槽位号）。
    assert_eq!(model.content[0].label, "Zidoo bridge 2ch ch0");
    assert_eq!(model.content[2].label, "192.168.63.63:252d ch0");
    assert_eq!(model.content[2].channel_in_stream, 0);
}

#[test]
fn reordering_the_map_keeps_existing_cells_valid() {
    let mut model = model_with(vec![cell("c5", "motu:3")]);
    merge_content_from_runtime(&mut model, &runtime(two_streams(), 22));
    // 第二路 map 反序：槽位集合不变，id 就不变。
    let reversed: Vec<u16> = (3..=10).rev().collect();
    let reordered = vec![
        stream("Zidoo bridge 2ch", "239.69.67.1", 2, vec![0, 1]),
        stream("192.168.63.63:252d", "239.69.0.1", 8, reversed),
    ];
    let outcome = merge_content_from_runtime(&mut model, &runtime(reordered, 22));
    assert_eq!(outcome.added, 0, "重排不应新增声道");
    assert_eq!(outcome.orphaned, 0);
    let c5 = model
        .content
        .iter()
        .find(|c| c.id == "c5")
        .expect("c5 仍在");
    assert_eq!(c5.channel_in_stream, 5, "c5 现在对应流内第 5 个通道");
    assert!(model.cells.iter().any(|cell| cell.in_channel == "c5"));
}

#[test]
fn removing_a_stream_keeps_referenced_channels_as_orphans() {
    let mut model = model_with(vec![cell("c5", "motu:3")]);
    merge_content_from_runtime(&mut model, &runtime(two_streams(), 22));
    // 只留第一路。
    let only_first = vec![stream("Zidoo bridge 2ch", "239.69.67.1", 2, vec![0, 1])];
    let outcome = merge_content_from_runtime(&mut model, &runtime(only_first, 22));
    assert_eq!(outcome.orphaned, 1, "c5 被 cell 引用，必须保留并标记");
    assert!(outcome.removed >= 7, "其余没人引用的槽位应回收");
    let c5 = model
        .content
        .iter()
        .find(|c| c.id == "c5")
        .expect("c5 保留");
    assert!(c5.orphaned, "必须标 orphaned，不能静默删");
    let ids: Vec<&str> = model.content.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, vec!["c0", "c1", "c5"]);
}

#[test]
fn content_from_streams_uses_slots_not_sequence() {
    let content = content_from_streams(&two_streams(), 22);
    let ids: Vec<&str> = content.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids.first(), Some(&"c0"));
    assert_eq!(ids.last(), Some(&"c10"));
    assert!(!ids.contains(&"c2"), "槽位 2 没被用，不产生空洞 id");
}

/// 现场回归（2026-12-11，0.2.3 设备）：运行期 content_channels 只有 **2**，
/// 而 8ch 流的 map 用到槽位 3..10。旧实现按 slot >= input_channels 静默丢弃，
/// 于是矩阵里只剩 c0/c1，用户根本没有格子可接。
///
/// 派生必须按**实际用到的最大槽位**给出 10 条；宽度事实交给建 plan 时扩宽。
#[test]
fn narrow_runtime_width_does_not_drop_stream_channels() {
    let mut model = model_with(Vec::new());
    let outcome = merge_content_from_runtime(&mut model, &runtime(two_streams(), 2));
    assert_eq!(
        outcome.added, 10,
        "宽度 2 时仍应派生 10 条（c0,c1,c3..c10）"
    );
    let ids: Vec<&str> = model.content.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["c0", "c1", "c3", "c4", "c5", "c6", "c7", "c8", "c9", "c10"]
    );
    let wide = khaen_daemon::model::input_width_for_streams(&two_streams(), 2);
    assert_eq!(
        wide, 11,
        "建 plan 时输入总线必须扩到 11 格（最大槽位 10 + 1）"
    );
}
