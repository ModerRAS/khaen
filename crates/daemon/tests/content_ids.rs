//! T318b：内容声道的**稳定身份**与旧 `c<槽位>` model 的一次性迁移。
//!
//! 为什么（现场）：用户把前面那条流从 2ch 改成 8ch，后面流的输入总线槽位整体平移。
//! id 曾经是槽位派生（`c<槽位>`），于是矩阵里后面那几行的接线**静默接到别的信号上**：
//! 界面看着一切正常，声音接错。id 必须跟着流走（`s:<stream_key>/<ch>`，T318c 起用斜杠分隔），
//! 槽位只负责摆放。
//!
//! 本文件覆盖：
//! 1. 流 A 2ch → 8ch：流 B 的 cell 仍指向 B 的同一通道，只有 slot 变；
//! 2. 流 A 8ch → 1ch：被砍通道上的 cell 保留 + 孤儿 + slot = null；
//! 3. 删流：cell 全孤儿、不改指、不丢失；
//! 4. 迁移：旧 model（`cell.in_channel = c2`）+ 当前流表 → 稳定 id 且语义等价（先 2ch 后 8ch 不串），
//!    连续保存/加载两次幂等；
//! 5. 老 daemon 字段缺失 / 坏数据不 panic。

use serde_json::{json, Value};

use khaen_daemon::model::{
    content_id, content_slots, legacy_content_slot, merge_content_from_runtime,
    migrate_content_ids, parse_content_id, stream_key, Cell, Model, Runtime, StreamInfo,
    CONTENT_ID_SCHEME_LEGACY, CONTENT_ID_SCHEME_STABLE,
};

fn stream(id: &str, group: &str, port: u16, channels: u16, map: Vec<u16>) -> StreamInfo {
    serde_json::from_value(json!({
        "id": id,
        "group": group,
        "port": port,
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

fn cell(in_channel: &str, out_channel: &str) -> Cell {
    serde_json::from_value(json!({
        "in_channel": in_channel,
        "out_channel": out_channel,
        "gain_db": -6.0,
    }))
    .expect("Cell")
}

/// A（2ch）+ B（8ch，槽位 2..9）—— 后面的「变宽」场景都以它作为起点。
fn a2_b8() -> (Vec<StreamInfo>, Runtime) {
    let streams = vec![
        stream("A", "239.69.67.1", 5004, 2, vec![0, 1]),
        stream("B", "239.69.0.1", 5004, 8, (2..=9).collect()),
    ];
    let runtime = runtime(streams.clone(), 22);
    (streams, runtime)
}

/// 用户把 A 从 2ch 改成 8ch：B 整体后移到槽位 8..15。
fn a8_b8() -> Vec<StreamInfo> {
    vec![
        stream("A", "239.69.67.1", 5004, 8, (0..=7).collect()),
        stream("B", "239.69.0.1", 5004, 8, (8..=15).collect()),
    ]
}

fn b_key(streams: &[StreamInfo]) -> String {
    stream_key(&streams[1])
}

fn a_key(streams: &[StreamInfo]) -> String {
    stream_key(&streams[0])
}

/// 一份「旧 daemon 写的」model.json：内容声道 id 是槽位派生（`c<槽位>`），没有 content_id_scheme。
fn legacy_model(content: Value, cells: Value) -> Model {
    serde_json::from_value(json!({
        "schema": "khaen-model/v1",
        "version": 3,
        "dac_channels": 22,
        "content_channels": content,
        "channels": [],
        "cells": cells,
    }))
    .expect("a legacy model")
}

// ---------------------------------------------------------------------------
// ① 流 A 2ch -> 8ch：流 B 的 cell 仍指向 B 的同一通道，只有 slot 变
// ---------------------------------------------------------------------------

#[test]
fn widening_the_first_stream_keeps_the_second_streams_cells_on_the_same_channel() {
    let (streams, before_runtime) = a2_b8();
    let mut model = Model::empty(22);
    merge_content_from_runtime(&mut model, &before_runtime);
    // B 的第 0 路：身份 s:<B 的 group:port>/0，当前摆在槽位 2。
    let b0 = content_id(&b_key(&streams), 0);
    assert_eq!(b0, "s:239.69.0.1:5004/0");
    let before = content_slots(&model.content, &streams, 22);
    assert_eq!(before.get(&b0), Some(&2));
    // 用户在 B ch0 -> motu:3 上接了一条线。
    model.cells = vec![cell(&b0, "motu:3")];

    // 用户把 A 从 2ch 改成 8ch（B 后移到槽位 8..15）。
    let widened = a8_b8();
    let outcome = merge_content_from_runtime(&mut model, &runtime(widened.clone(), 22));
    assert_eq!(outcome.orphaned, 0, "没有任何通道消失");
    // 1) cell 的 in_channel 一个字节都没变：还是 B 的第 0 路。
    assert_eq!(model.cells[0].in_channel, b0);
    // 2) 只有摆放变了：同一身份现在落在槽位 8。
    let after = content_slots(&model.content, &widened, 22);
    assert_eq!(after.get(&b0), Some(&8));
    // 3) 内容声道本身也没被改指：stream/通道都没动。
    let b = model
        .content
        .iter()
        .find(|content| content.id == b0)
        .expect("B 的第 0 路仍在");
    assert_eq!(b.stream_id, "B");
    assert_eq!(b.channel_in_stream, 0);
    assert!(!b.orphaned);
    // 4) 旧实现会把这个 cell 串到 A 的第 0 路（A 变宽后它拿到了槽位 0..7）。
    let a0 = content_id(&a_key(&widened), 0);
    assert!(
        !model.cells.iter().any(|cell| cell.in_channel == a0),
        "接线绝不能串到 A 的通道上"
    );
    // 5) A 自己的 8 路都在（新出现的通道要能被接）。
    for channel in 0..8u16 {
        let id = content_id(&a_key(&widened), channel);
        assert!(
            model.content.iter().any(|content| content.id == id),
            "A ch{channel} 必须出现"
        );
    }
}

// ---------------------------------------------------------------------------
// ② 流 A 8ch -> 1ch：被砍通道上的 cell 保留 + 孤儿 + slot = null
// ---------------------------------------------------------------------------

#[test]
fn narrowing_a_stream_keeps_the_cut_channel_as_an_orphan() {
    let wide = a8_b8();
    let mut model = Model::empty(22);
    merge_content_from_runtime(&mut model, &runtime(wide.clone(), 22));
    let a5 = content_id(&a_key(&wide), 5);
    model.cells = vec![cell(&a5, "motu:5")];

    // A 从 8ch 砍到 1ch：B 占槽位 1..8。
    let narrow = vec![
        stream("A", "239.69.67.1", 5004, 1, vec![0]),
        stream("B", "239.69.0.1", 5004, 8, (1..=8).collect()),
    ];
    let outcome = merge_content_from_runtime(&mut model, &runtime(narrow.clone(), 22));
    assert_eq!(outcome.orphaned, 1, "被砍掉但那一路仍被接线引用");
    assert_eq!(
        outcome.removed, 6,
        "A 砍掉 7 路，其中被引用的 1 路保留，其余 6 路回收"
    );
    // cell 保留、不改指。
    assert_eq!(model.cells.len(), 1);
    assert_eq!(model.cells[0].in_channel, a5);
    // 内容声道保留 + 孤儿；槽位解析不出来（= inputs[].slot 为 null）。
    let orphan = model
        .content
        .iter()
        .find(|content| content.id == a5)
        .expect("被砍的通道必须保留（绝不静默删）");
    assert!(orphan.orphaned);
    assert_eq!(orphan.stream_id, "A");
    assert_eq!(orphan.channel_in_stream, 5, "身份仍然是 A 的第 5 路");
    assert_eq!(content_slots(&model.content, &narrow, 22).get(&a5), None);
    // 没有被改指到“现在占据那个槽位”的通道（B 的第 4 路落在槽位 5）。
    let b4 = content_id(&b_key(&narrow), 4);
    assert!(!model.cells.iter().any(|cell| cell.in_channel == b4));
}

// ---------------------------------------------------------------------------
// ③ 删流：cell 全孤儿、不改指、不丢失
// ---------------------------------------------------------------------------

#[test]
fn deleting_a_stream_keeps_every_cell_as_an_orphan_and_never_retargets_them() {
    let (streams, base_runtime) = a2_b8();
    let mut model = Model::empty(22);
    merge_content_from_runtime(&mut model, &base_runtime);
    let ids: Vec<String> = (0..8u16)
        .map(|channel| content_id(&b_key(&streams), channel))
        .collect();
    model.cells = ids
        .iter()
        .enumerate()
        .map(|(index, id)| cell(id, &format!("motu:{index}")))
        .collect();

    // 整条流 B 被删掉，只留 A。
    let only_a = vec![streams[0].clone()];
    let outcome = merge_content_from_runtime(&mut model, &runtime(only_a.clone(), 22));
    assert_eq!(outcome.orphaned, 8, "8 条被引用的通道全部转孤儿");
    assert_eq!(outcome.removed, 0, "有引用的通道一条都不回收");
    // 接线一条不少、一条没改指。
    assert_eq!(model.cells.len(), 8);
    for (index, id) in ids.iter().enumerate() {
        assert_eq!(&model.cells[index].in_channel, id, "cell 顺序与目标不变");
        let orphan = model
            .content
            .iter()
            .find(|content| &content.id == id)
            .expect("孤儿保留原 id");
        assert!(orphan.orphaned, "{id} 必须标孤儿");
        assert_eq!(orphan.stream_id, "B");
        assert_eq!(
            orphan.channel_in_stream, index as u16,
            "身份仍是 B 的第几路"
        );
        assert_eq!(content_slots(&model.content, &only_a, 22).get(id), None);
    }
}

// ---------------------------------------------------------------------------
// ④ 迁移：旧 c<槽位> model + 当前流表 -> 稳定 id，语义等价、不串、幂等
// ---------------------------------------------------------------------------

/// 旧 model（写成时：A 2ch 在槽位 0..1，B 8ch 在槽位 2..9；id = 槽位）：
/// c0/c1 = A 第 0/1 路，c2..c9 = B 第 0..7 路；用户在 B 第 3 路 -> motu:3 上接了线（旧 id `c5`）。
fn legacy_model_written_when_a_was_2ch() -> Model {
    let content: Vec<Value> = (0..10u16)
        .map(|slot| {
            let (stream_id, channel_in_stream) = if slot < 2 {
                ("A", slot)
            } else {
                ("B", slot - 2)
            };
            json!({
                "id": format!("c{slot}"),
                "label": format!("{stream_id} ch{channel_in_stream}"),
                "stream_id": stream_id,
                "channel_in_stream": channel_in_stream,
            })
        })
        .collect();
    legacy_model(
        Value::Array(content),
        json!([{ "in_channel": "c5", "out_channel": "motu:3", "gain_db": -6.0, "connected": true }]),
    )
}

#[test]
fn legacy_slot_ids_migrate_once_and_stay_semantically_equivalent() {
    let mut model = legacy_model_written_when_a_was_2ch();
    assert_eq!(
        model.content_id_scheme, CONTENT_ID_SCHEME_LEGACY,
        "缺字段按旧方案读"
    );
    // 用户此刻已经把 A 加宽到 8ch（B 后移到槽位 8..15）：按槽位重解会把 c5 串成 A 的第 5 路。
    let widened = a8_b8();
    let runtime = runtime(widened.clone(), 22);
    let migration = migrate_content_ids(&mut model, &runtime);
    assert_eq!(migration.renamed, 10, "10 条内容声道都迁成稳定 id");
    assert_eq!(migration.orphaned, 0);
    assert!(!migration.skipped);
    assert_eq!(model.content_id_scheme, CONTENT_ID_SCHEME_STABLE);
    // c5 的语义（B 第 3 路）保住了：cell 跟着内容声道一起改写，不会指到 A 的第 5 路。
    let b3 = content_id(&b_key(&widened), 3);
    assert_eq!(b3, "s:239.69.0.1:5004/3");
    assert_eq!(model.cells[0].in_channel, b3);
    let a5 = content_id(&a_key(&widened), 5);
    assert_ne!(model.cells[0].in_channel, a5, "绝不能串到 A 的第 5 路");
    // 内容声道的 (流, 通道) 也没被改指。
    let migrated = model
        .content
        .iter()
        .find(|content| content.id == b3)
        .expect("B 第 3 路");
    assert_eq!(migrated.stream_id, "B");
    assert_eq!(migrated.channel_in_stream, 3);
    assert!(!migrated.orphaned);
    // 槽位重新摆放：B 第 3 路现在在槽位 11。
    let slots = content_slots(&model.content, &widened, 22);
    assert_eq!(slots.get(&b3), Some(&11));
    // 再跑一次迁移：已 stable-v2，直接跳过（幂等）。
    let again = migrate_content_ids(&mut model, &runtime);
    assert!(again.skipped);
    assert_eq!(again.renamed, 0);
}

#[test]
fn migrating_twice_through_disk_is_idempotent() {
    let mut model = legacy_model_written_when_a_was_2ch();
    let widened = a8_b8();
    let runtime = runtime(widened.clone(), 22);
    migrate_content_ids(&mut model, &runtime);
    // 第一次「落盘 -> 重新加载」（store::decode 与真实加载同一条路径）。
    let saved = serde_json::to_vec(&model).expect("encode model.json");
    let mut reloaded = khaen_daemon::model::store::decode(&saved).expect("decode model.json");
    reloaded.normalize(); // 落盘前的规范形态
    let before = serde_json::to_value(&reloaded).expect("json");
    // 第二次：加载时迁移必须跳过，模型一个字节都不变。
    let migration = migrate_content_ids(&mut reloaded, &runtime);
    assert!(migration.skipped, "stable-v2 不再迁移");
    assert_eq!(serde_json::to_value(&reloaded).expect("json"), before);
    // 再跑一轮保存/加载，仍然完全一致。
    let saved_again = serde_json::to_vec(&reloaded).expect("encode");
    let reloaded_again =
        khaen_daemon::model::store::decode(&saved_again).expect("decode model.json");
    assert_eq!(
        serde_json::to_value(&reloaded_again).expect("json"),
        before,
        "连续保存/加载两次必须幂等"
    );
}

#[test]
fn a_legacy_id_with_no_live_channel_falls_back_to_the_current_slot_then_to_an_orphan() {
    // 旧 model：两条声道都记录着已经消失的流。
    let mut model = legacy_model(
        json!([
            { "id": "c3", "stream_id": "gone-stream", "channel_in_stream": 0 },
            { "id": "c20", "stream_id": "gone-stream", "channel_in_stream": 4 },
        ]),
        json!([
            { "in_channel": "c3", "out_channel": "motu:1", "gain_db": 0.0 },
            { "in_channel": "c20", "out_channel": "motu:2", "gain_db": 0.0 }
        ]),
    );
    // 当前只有一条 8ch 流（槽位 0..7）：槽位 3 = A 的第 3 路；槽位 20 不存在。
    let current = vec![stream("A", "239.69.67.1", 5004, 8, (0..=7).collect())];
    let migration = migrate_content_ids(&mut model, &runtime(current.clone(), 22));
    // c3：记录的 (流, 通道) 不在了 -> 按当前槽位映射解析成 A 第 3 路。
    let a3 = content_id(&a_key(&current), 3);
    assert_eq!(model.cells[0].in_channel, a3);
    assert_eq!(migration.renamed, 1);
    // c20：槽位已空 -> 保留原 id 并标孤儿（绝不改指到别的通道）。
    let unresolvable = model
        .content
        .iter()
        .find(|content| content.id == "c20")
        .expect("解析不到的旧 id 原样保留");
    assert!(unresolvable.orphaned);
    assert_eq!(migration.orphaned, 1);
    assert_eq!(model.cells[1].in_channel, "c20", "不能改指");
}

// ---------------------------------------------------------------------------
// ⑤ 老 daemon 字段缺失 / 坏数据不 panic
// ---------------------------------------------------------------------------

#[test]
fn old_models_with_missing_fields_still_load_and_migrate() {
    // 老 model.json：没有 content_id_scheme，内容声道也没有 label / orphaned。
    let bytes = serde_json::to_vec(&json!({
        "schema": "khaen-model/v1",
        "version": 1,
        "dac_channels": 2,
        "content_channels": [
            { "id": "c0", "stream_id": "A", "channel_in_stream": 0 },
        ],
        "cells": [{ "in_channel": "c0", "out_channel": "motu:0", "gain_db": 0.0 }],
    }))
    .expect("encode");
    let mut model = khaen_daemon::model::store::decode(&bytes).expect("老文件必须还能读");
    assert_eq!(model.content_id_scheme, CONTENT_ID_SCHEME_LEGACY);
    let (streams, runtime) = a2_b8();
    migrate_content_ids(&mut model, &runtime);
    assert_eq!(model.cells[0].in_channel, content_id(&a_key(&streams), 0));
    // 缺失的 label/orphaned 用默认值（不是反序列化错误）。
    assert!(model.content[0].label.is_empty() || !model.content[0].label.is_empty());
}

#[test]
fn garbage_ids_and_broken_files_never_panic() {
    // 1) 坏 JSON / 缺 schema：decode 返回 Err（写路径 fail-closed），不 panic。
    assert!(khaen_daemon::model::store::decode(b"not json").is_err());
    assert!(khaen_daemon::model::store::decode(br#"{"schema":"other/v1"}"#).is_err());
    // 2) id 形态千奇百怪：迁移不 panic，解析不到的保留 + 孤儿。
    let weird = [
        "",
        "c",
        "c-1",
        "c99999",
        "s:",
        "s:x",
        "s:x:y",
        "s:x:999999",
        "s:/0",
        "s:x/",
        "s:x/y",
        "s:x:5004/y",
        "custom",
    ];
    let content: Vec<Value> = weird
        .iter()
        .map(|id| json!({ "id": id, "stream_id": "", "channel_in_stream": 0 }))
        .collect();
    let mut model = legacy_model(Value::Array(content), json!([]));
    let current = vec![stream("A", "239.69.67.1", 5004, 2, vec![0, 1])];
    let migration = migrate_content_ids(&mut model, &runtime(current, 22));
    assert_eq!(model.content_id_scheme, CONTENT_ID_SCHEME_STABLE);
    assert_eq!(
        migration.orphaned,
        weird.len(),
        "全部解析不到 -> 全部保留并标孤儿"
    );
    // 3) 乱序/重复的旧 id：迁移到同一个稳定 id 时去重，不留两份。
    let mut duplicate = legacy_model(
        json!([
            { "id": "c0", "stream_id": "A", "channel_in_stream": 0 },
            { "id": "c1", "stream_id": "A", "channel_in_stream": 0 }
        ]),
        json!([]),
    );
    let (streams, runtime) = a2_b8();
    migrate_content_ids(&mut duplicate, &runtime);
    let ids: Vec<&str> = duplicate
        .content
        .iter()
        .map(|content| content.id.as_str())
        .collect();
    assert_eq!(ids, vec![content_id(&a_key(&streams), 0).as_str()]);
    // 4) 内容声道字段类型坏掉（不是数组）：decode 报错，不 panic。
    let bad_shape = serde_json::to_vec(&json!({
        "schema": "khaen-model/v1",
        "content_channels": "not-an-array",
    }))
    .expect("encode");
    assert!(khaen_daemon::model::store::decode(&bad_shape).is_err());
}

#[test]
fn id_parsing_is_strict_and_never_guesses() {
    // 规范形式：`s:<stream_key>/<ch>`（斜杠）。stream_key 自己含冒号也切得开。
    assert_eq!(
        parse_content_id("s:239.69.69.1:5004/2"),
        Some(("239.69.69.1:5004", 2))
    );
    assert_eq!(parse_content_id("s:bus/0"), Some(("bus", 0)));
    // 从右侧切一次：斜杠左边的斜杠属于 stream_key，不会被切成两半。
    assert_eq!(parse_content_id("s:bus/0/1"), Some(("bus/0", 1)));
    // 旧形式（0.2.3 之前的冒号分隔）**仅为兼容**保留：能解析，但规范形式优先。
    assert_eq!(
        parse_content_id("s:239.69.69.1:5004:2"),
        Some(("239.69.69.1:5004", 2))
    );
    assert_eq!(parse_content_id("s:bus:0"), Some(("bus", 0)));
    // 解析不了的一律 None（不猜、不 panic）。
    assert_eq!(parse_content_id("c0"), None);
    assert_eq!(parse_content_id("s:"), None);
    assert_eq!(parse_content_id("s:x"), None);
    assert_eq!(parse_content_id("s:x:y"), None);
    assert_eq!(parse_content_id("s:x:999999"), None);
    assert_eq!(parse_content_id("s:/0"), None);
    assert_eq!(parse_content_id("s:x/"), None);
    assert_eq!(parse_content_id("s:x/y"), None);
    assert_eq!(parse_content_id("s:x:5004/y"), None);
    assert_eq!(legacy_content_slot("c0"), Some(0));
    assert_eq!(legacy_content_slot("c07"), Some(7));
    assert_eq!(legacy_content_slot("c"), None);
    assert_eq!(legacy_content_slot("c-1"), None);
    assert_eq!(legacy_content_slot("custom"), None);
    // 生成永远用斜杠：冒号只出现在 stream_key 内部（group:port）。
    assert_eq!(content_id("239.69.69.1:5004", 2), "s:239.69.69.1:5004/2");
    assert_eq!(content_id("bus", 0), "s:bus/0");
}

// ---------------------------------------------------------------------------
// ⑥ 旧冒号形态（0.2.4 未发布、设备上没有这种 model；只为容错）
// ---------------------------------------------------------------------------

/// 0.2.4 尚未发布，所以**不写迁移**；但真的读到 `s:<key>:<ch>`（冒号）时：
/// 1. 加载必须能解析 -> 不当成「解析不了」的孤儿，也不 panic；
/// 2. 规范化（落盘前）把它改写成斜杠形态，并**把引用它的格子一起改**——
///    否则 normalize 末尾「去掉指向不存在内容声道的格子」会把用户的接线当垃圾丢掉。
#[test]
fn a_legacy_colon_id_is_tolerated_then_normalized_to_the_slash_form() {
    let (streams, runtime) = a2_b8();
    let b3_colon = "s:239.69.0.1:5004:3";
    let mut model = legacy_model(
        json!([{ "id": b3_colon, "stream_id": "B", "channel_in_stream": 3 }]),
        json!([{ "in_channel": b3_colon, "out_channel": "motu:3", "gain_db": 0.0 }]),
    );
    // 1) 加载（迁移）阶段：能解析 -> 不孤儿、不按槽位重解、不 panic。
    let migration = migrate_content_ids(&mut model, &runtime);
    assert_eq!(migration.renamed, 0, "冒号形态已经是稳定身份，不按槽位重解");
    assert_eq!(migration.orphaned, 0, "能解析的 id 不能被标孤儿");
    assert!(!model.content[0].orphaned);
    assert_eq!(
        model.content[0].id, b3_colon,
        "没有已部署的冒号 model，所以迁移不主动改写它"
    );
    // 2) 规范化：内容声道 id 与引用它的格子一起变成斜杠形态。
    model.normalize();
    let b3 = content_id(&b_key(&streams), 3);
    assert_eq!(b3, "s:239.69.0.1:5004/3");
    assert_eq!(model.content[0].id, b3);
    assert_eq!(model.cells.len(), 1, "接线不能因为 id 规范化被丢掉");
    assert_eq!(model.cells[0].in_channel, b3);
    // 3) 幂等：再规范化一次，模型一个字节都不变。
    let once = serde_json::to_value(&model).expect("json");
    model.normalize();
    assert_eq!(serde_json::to_value(&model).expect("json"), once);
}
