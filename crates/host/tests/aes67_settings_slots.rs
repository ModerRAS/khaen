//! 输入总线槽位**跨流独占**：两条流不能写同一个槽位。
//!
//! 现场：流1 `map=[0,1]`、流2 `map=[3..10]` 不冲突；但流1 一旦改成 8 声道就会和流2 打架，
//! 而 daemon 以前只校验单流内不重复，跨流是 last-wins——用户看不出少了一路。

use khaen_host::aes67_settings::InputSettings;

fn settings(streams: &str) -> String {
    format!(
        r#"{{"schema":"khaen-aes67-input/v1","streams":[{}]}}"#,
        streams
    )
}

fn build(text: &str) -> Result<(), String> {
    InputSettings::from_json(text)
        .map_err(|error| error.to_string())
        .and_then(|settings| {
            settings
                .build_runtime(48_000, 128, 22, 192)
                .map(|_| ())
                .map_err(|error| error.to_string())
        })
}

#[test]
fn overlapping_slots_name_both_streams_and_the_slot() {
    let text = settings(concat!(
        r#"{"group":"239.69.67.1","port":5004,"payload_type":96,"channels":4,"map":[0,1,2,3],"name":"Zidoo bridge 2ch"}"#,
        ",",
        r#"{"group":"239.69.0.1","port":5004,"payload_type":96,"channels":2,"map":[3,4],"name":"NSP-flp01"}"#
    ));
    let error = build(&text).expect_err("槽位 3 被两条流占用，必须拒绝");
    assert!(
        error.contains("streams[1]"),
        "必须点名冲突的流下标: {error}"
    );
    assert!(error.contains("NSP-flp01"), "必须点名第二条流: {error}");
    assert!(error.contains("streams[0]"), "必须点名先占用的流: {error}");
    assert!(
        error.contains("Zidoo bridge 2ch"),
        "必须点名第一条流: {error}"
    );
    assert!(error.contains("slot 3"), "必须点明槽位号: {error}");
    assert!(
        error.contains("channel 0"),
        "必须点明冲突流内的通道号: {error}"
    );
    assert!(
        error.contains("channel 3"),
        "必须点明先占用流的通道号: {error}"
    );
    assert!(
        error.contains("slots must not be shared"),
        "必须说明规则: {error}"
    );
}

#[test]
fn disjoint_slots_still_pass() {
    let text = settings(concat!(
        r#"{"group":"239.69.67.1","port":5004,"payload_type":96,"channels":2,"map":[0,1]}"#,
        ",",
        r#"{"group":"239.69.0.1","port":5004,"payload_type":96,"channels":8,"map":[3,4,5,6,7,8,9,10]}"#
    ));
    build(&text).expect("不重叠必须通过");
}

#[test]
fn duplicate_within_one_stream_keeps_the_old_message() {
    let text = settings(
        r#"{"group":"239.69.67.1","port":5004,"payload_type":96,"channels":2,"map":[5,5]}"#,
    );
    let error = build(&text).expect_err("单流内重复必须拒绝");
    assert!(error.contains("slot 5"), "必须点名重复槽位: {error}");
    assert!(
        !error.contains("slots must not be shared"),
        "单流错误不能被跨流文案顶替: {error}"
    );
}

#[test]
fn map_length_mismatch_is_not_swallowed() {
    let text = settings(
        r#"{"group":"239.69.67.1","port":5004,"payload_type":96,"channels":8,"map":[0,1]}"#,
    );
    let error = build(&text).expect_err("长度不符必须拒绝");
    assert!(
        error.contains("has 2 entries") && error.contains("channels is 8"),
        "既有错误必须保留数字: {error}"
    );
}
/// 验收对：`[0,1]` + `[2,3]` 相邻但不重叠 → 通过。
#[test]
fn adjacent_but_disjoint_slots_pass() {
    let text = settings(concat!(
        r#"{"group":"239.69.16.150","port":5004,"payload_type":96,"channels":2,"map":[0,1]}"#,
        ",",
        r#"{"group":"239.69.16.151","port":5004,"payload_type":96,"channels":2,"map":[2,3]}"#
    ));
    build(&text).expect("相邻但不重叠必须通过");
}

/// 验收对：`[0,1]` + `[1,2]` 只重叠槽位 1 → 拒绝，且点名两条流与槽位。
#[test]
fn one_shared_slot_is_enough_to_reject() {
    let text = settings(concat!(
        r#"{"group":"239.69.16.150","port":5004,"payload_type":96,"channels":2,"map":[0,1],"name":"A"}"#,
        ",",
        r#"{"group":"239.69.16.151","port":5004,"payload_type":96,"channels":2,"map":[1,2],"name":"B"}"#
    ));
    let error = build(&text).expect_err("槽位 1 重叠必须拒绝");
    assert!(
        error.contains("streams[1]") && error.contains("streams[0]"),
        "必须点名两条流: {error}"
    );
    assert!(error.contains("slot 1"), "必须点名槽位: {error}");
    assert!(
        error.contains("A") && error.contains("B"),
        "必须带流名: {error}"
    );
    assert!(
        error.contains("slots must not be shared"),
        "必须说明规则: {error}"
    );
}
