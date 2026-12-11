//! 同一组播组+端口承载多路流：**每条流都必须显式给 ssrc**，否则拒绝。
//!
//! 内核按「组播组+端口」投递，看不到发送端身份；两条流共享一个 group+port 时，
//! 用户态只能按 RTP SSRC 分流（分流实现见 T317）。因此：
//! - 两条都给了 `ssrc` → 允许；
//! - 任意一条没给 `ssrc` → 拒绝，文案点名两条流下标与完整的 group:port；
//! - 不同 group / 不同 port → 不干预（常规单流、独立组播组）。
//! - 两条流在同组同端口上声明**同一个** SSRC → 同样分不开，拒绝。
//!
//! 这些文案会被界面原样显示，所以按**完整字符串**断言，而不是只 `contains("ssrc")`。

use khaen_host::aes67_settings::{InputSettings, StreamEntry, SCHEMA};

const ENDPOINT_A: &str = "239.69.67.1";
const ENDPOINT_B: &str = "239.69.67.2";
const SSRC_A: u32 = 0x00AA_BBCC;
const SSRC_B: u32 = 0x00DD_EEFF;

fn stream_json(
    group: &str,
    port: u16,
    first_slot: u16,
    channels: usize,
    ssrc: Option<u32>,
) -> String {
    let map = (first_slot..first_slot + channels as u16)
        .map(|slot| slot.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let ssrc = match ssrc {
        Some(ssrc) => format!(r#","ssrc":{ssrc}"#),
        None => String::new(),
    };
    format!(
        r#"{{"group":"{group}","port":{port},"payload_type":96,"channels":{channels},"map":[{map}]{ssrc}}}"#
    )
}

fn settings_json(streams: &[String]) -> String {
    format!(
        r#"{{"schema":"{SCHEMA}","streams":[{}]}}"#,
        streams.join(",")
    )
}

fn parse(streams: &[String]) -> Result<InputSettings, String> {
    InputSettings::from_json(&settings_json(streams)).map_err(|error| error.to_string())
}

fn entry(
    group: &str,
    port: u16,
    first_slot: u16,
    channels: usize,
    ssrc: Option<u32>,
) -> StreamEntry {
    StreamEntry {
        group: group.to_string(),
        port,
        payload_type: 96,
        channels,
        map: Some((first_slot..first_slot + channels as u16).collect()),
        jitter_frames: None,
        mode: None,
        latency_ms: None,
        ssrc,
        name: None,
    }
}

/// 两条流同组同端口、都给了 ssrc → 允许，且各自的 ssrc 进到运行时配置里。
#[test]
fn every_stream_with_ssrc_on_one_endpoint_is_allowed() {
    let streams = vec![
        stream_json(ENDPOINT_A, 5004, 0, 2, Some(SSRC_A)),
        stream_json(ENDPOINT_A, 5004, 2, 2, Some(SSRC_B)),
    ];
    let settings = parse(&streams).expect("every stream declares ssrc");
    let runtime = settings
        .build_runtime(48_000, 128, 22, 192)
        .expect("shared endpoint with distinct ssrc is allowed");
    assert_eq!(runtime.primary.expected_ssrc, Some(SSRC_A));
    assert_eq!(runtime.additional[0].expected_ssrc, Some(SSRC_B));
    assert_eq!(runtime.primary.multicast_addr.to_string(), ENDPOINT_A);
    assert_eq!(runtime.primary.port, 5004);
}

/// 第二条缺 ssrc → 拒绝；文案点名 [0]/[1] 与完整端点。
#[test]
fn missing_ssrc_on_the_second_stream_is_rejected_with_both_indices() {
    let streams = vec![
        stream_json(ENDPOINT_A, 5004, 0, 2, Some(SSRC_A)),
        stream_json(ENDPOINT_A, 5004, 2, 2, None),
    ];
    let error = parse(&streams).expect_err("shared endpoint needs ssrc on every stream");
    assert_eq!(
        error,
        "streams[0] and streams[1] share 239.69.67.1:5004; sharing one multicast group+port needs an explicit ssrc on every stream that shares it"
    );
}

/// 第一条缺 ssrc（后面的都有）→ 同样拒绝，且顺序按流下标报。
#[test]
fn missing_ssrc_on_the_first_stream_is_rejected_with_both_indices() {
    let streams = vec![
        stream_json(ENDPOINT_A, 5004, 0, 2, None),
        stream_json(ENDPOINT_A, 5004, 2, 2, Some(SSRC_B)),
    ];
    let error = parse(&streams).expect_err("shared endpoint needs ssrc on every stream");
    assert_eq!(
        error,
        "streams[0] and streams[1] share 239.69.67.1:5004; sharing one multicast group+port needs an explicit ssrc on every stream that shares it"
    );
}

/// 三条流共享一端点、第三条缺 ssrc → 点名 [0]（最早占用者）与 [2]。
#[test]
fn third_stream_sharing_the_endpoint_without_ssrc_is_named() {
    let streams = vec![
        stream_json(ENDPOINT_A, 5004, 0, 1, Some(SSRC_A)),
        stream_json(ENDPOINT_A, 5004, 1, 1, Some(SSRC_B)),
        stream_json(ENDPOINT_A, 5004, 2, 1, None),
    ];
    let error = parse(&streams).expect_err("third stream must declare ssrc too");
    assert_eq!(
        error,
        "streams[0] and streams[2] share 239.69.67.1:5004; sharing one multicast group+port needs an explicit ssrc on every stream that shares it"
    );
}

/// 同一个 SSRC 声明两次：分流按 SSRC 匹配，两条流会同时收下同一台发送端 → 拒绝。
#[test]
fn same_ssrc_twice_on_one_endpoint_is_rejected() {
    let streams = vec![
        stream_json(ENDPOINT_A, 5004, 0, 2, Some(SSRC_A)),
        stream_json(ENDPOINT_A, 5004, 2, 2, Some(SSRC_A)),
    ];
    let error = parse(&streams).expect_err("duplicate ssrc cannot be split");
    assert_eq!(
        error,
        "streams[0] and streams[1] share 239.69.67.1:5004 and both declare ssrc 11189196 (0x00AABBCC); streams that share one multicast group+port need distinct ssrc values"
    );
}

/// 不同组播组/不同端口各用自己的 SSRC：不冲突，也不需要 ssrc。
#[test]
fn distinct_endpoints_never_conflict() {
    let same_ssrc_two_groups = vec![
        stream_json(ENDPOINT_A, 5004, 0, 2, Some(SSRC_A)),
        stream_json(ENDPOINT_B, 5004, 2, 2, Some(SSRC_A)),
    ];
    parse(&same_ssrc_two_groups).expect("不同组播组可以用同一个 ssrc");

    let same_group_two_ports = vec![
        stream_json(ENDPOINT_A, 5004, 0, 2, None),
        stream_json(ENDPOINT_A, 5006, 2, 2, None),
    ];
    parse(&same_group_two_ports).expect("同一组播组的不同端口互不相干");
}

/// build_runtime 自己也要拒绝（不只 from_json）：直接构造结构体绕过解析。
#[test]
fn build_runtime_rejects_shared_endpoint_without_ssrc() {
    let settings = InputSettings {
        schema: SCHEMA.to_string(),
        streams: vec![
            entry(ENDPOINT_A, 5004, 0, 2, Some(SSRC_A)),
            entry(ENDPOINT_A, 5004, 2, 2, None),
        ],
    };
    let error = settings
        .build_runtime(48_000, 128, 22, 192)
        .expect_err("build_runtime must reject too");
    assert_eq!(
        error.message(),
        "streams[0] and streams[1] share 239.69.67.1:5004; sharing one multicast group+port needs an explicit ssrc on every stream that shares it"
    );
}
