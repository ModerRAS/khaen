//! 每条流的状态回显：**当前 SSRC + 它的来源**（`config` / `learned`）。
//!
//! 前端要用稳定 id 认流：光有 `expected_ssrc`（配置里写的）不够——首包还没来时
//! 配置值不等于"现在正收的是谁"；而没有配置时 SSRC 是首包学来的，来源必须能区分。
//! 因此 [Aes67InputStats] 回显两个字段：
//! - `ssrc`：当前流的 SSRC（尚未收到任何包时为 None）；
//! - `ssrc_source()`：`"config"`（配置钉住）或 `"learned"`（首包学来）。
//!
//! 这里把两种来源、以及总线逐路快照都钉死。

use std::net::Ipv4Addr;

use khaen_host::aes67_bus::Aes67InputBus;
use khaen_host::aes67_input::{Aes67Input, Aes67InputConfig, L24_SAMPLE_BYTES};

const PT: u8 = 96;
const SSRC_CONFIGURED: u32 = 0x1111_2222;
const SSRC_OTHER: u32 = 0x3333_4444;
const SSRC_LEARNED: u32 = 0x5555_6666;
const BLOCK: usize = 64;
const CHANNELS: usize = 2;

fn config(expected_ssrc: Option<u32>) -> Aes67InputConfig {
    Aes67InputConfig {
        multicast_addr: Ipv4Addr::new(239, 69, 67, 1),
        port: 5004,
        payload_type: PT,
        sample_rate: 48_000,
        channels: CHANNELS,
        channels_map: (0..CHANNELS as u16).collect(),
        output_channels: CHANNELS,
        block_frames: BLOCK,
        expected_ssrc,
        adaptive: false,
        jitter_target_frames: 0,
        adaptive_min_frames: 0,
    }
}

fn packet(ssrc: u32, seq: u16, timestamp: u32) -> Vec<u8> {
    let samples = BLOCK * CHANNELS;
    let mut bytes = vec![0u8; 12 + samples * L24_SAMPLE_BYTES];
    bytes[0] = 0x80;
    bytes[1] = PT;
    bytes[2..4].copy_from_slice(&seq.to_be_bytes());
    bytes[4..8].copy_from_slice(&timestamp.to_be_bytes());
    bytes[8..12].copy_from_slice(&ssrc.to_be_bytes());
    bytes
}

/// 配置钉住 SSRC：来源是 config；首包前当前值为 None，首包后等于配置值。
#[test]
fn configured_ssrc_reports_config_as_the_source() {
    let mut input = Aes67Input::new(config(Some(SSRC_CONFIGURED))).expect("valid config");

    let before = input.stats();
    assert_eq!(before.ssrc, None, "首包前还没有当前流");
    assert_eq!(before.expected_ssrc, Some(SSRC_CONFIGURED));
    assert_eq!(before.ssrc_source(), "config");

    input
        .feed_packet(&packet(SSRC_CONFIGURED, 1, 0))
        .expect("own packet");
    let after = input.stats();
    assert_eq!(after.ssrc, Some(SSRC_CONFIGURED), "当前值 = 配置值");
    assert_eq!(after.ssrc_source(), "config");
}

/// 别人的包不改变「当前 SSRC / 来源」：只计 foreign，绝不接管本流。
#[test]
fn foreign_packets_do_not_change_the_reported_identity() {
    let mut input = Aes67Input::new(config(Some(SSRC_CONFIGURED))).expect("valid config");
    input
        .feed_packet(&packet(SSRC_CONFIGURED, 1, 0))
        .expect("own packet");
    input
        .feed_packet(&packet(SSRC_OTHER, 2, BLOCK as u32))
        .expect("foreign packet");

    let stats = input.stats();
    assert_eq!(stats.ssrc, Some(SSRC_CONFIGURED), "当前流仍是自己的");
    assert_eq!(stats.ssrc_source(), "config");
    assert_eq!(stats.foreign_ssrc, 1);
    assert_eq!(stats.ssrc_changes, 0, "别人的包不得触发重锚");
}

/// 没配置 SSRC：来源是 learned；当前值来自首包，换流后跟着变，来源仍是 learned。
#[test]
fn unconfigured_ssrc_is_learned_from_the_first_packet() {
    let mut input = Aes67Input::new(config(None)).expect("valid config");
    assert_eq!(input.stats().ssrc_source(), "learned");
    assert_eq!(input.stats().ssrc, None);

    input
        .feed_packet(&packet(SSRC_LEARNED, 1, 0))
        .expect("first packet");
    let learned = input.stats();
    assert_eq!(learned.ssrc, Some(SSRC_LEARNED), "当前值 = 首包学来的");
    assert_eq!(learned.expected_ssrc, None, "配置里没有期望值");
    assert_eq!(learned.ssrc_source(), "learned");

    input
        .feed_packet(&packet(SSRC_OTHER, 1, 0))
        .expect("stream changed");
    let changed = input.stats();
    assert_eq!(changed.ssrc, Some(SSRC_OTHER), "换流后当前值跟着变");
    assert_eq!(
        changed.ssrc_source(),
        "learned",
        "来源不因为换流而变成 config"
    );
    assert_eq!(changed.ssrc_changes, 1);
}

/// 总线逐路回显：两路同组同端口、各钉一个 SSRC，每条流都要能对上自己的 id 与来源。
#[test]
fn bus_stats_report_identity_per_stream() {
    let mut bus = Aes67InputBus::new_with_asrc(
        vec![config(Some(SSRC_CONFIGURED)), config(Some(SSRC_OTHER))],
        None,
    )
    .expect("bus");

    bus.feed_packet(0, &packet(SSRC_CONFIGURED, 1, 0))
        .expect("stream 0 packet");
    bus.feed_packet(1, &packet(SSRC_OTHER, 1, 0))
        .expect("stream 1 packet");

    let stats = bus.stats();
    assert_eq!(stats.streams.len(), 2);
    assert_eq!(stats.streams[0].ssrc, Some(SSRC_CONFIGURED));
    assert_eq!(stats.streams[0].ssrc_source(), "config");
    assert_eq!(stats.streams[1].ssrc, Some(SSRC_OTHER));
    assert_eq!(stats.streams[1].ssrc_source(), "config");
    assert_eq!(stats.streams[0].ssrc_changes, 0);
    assert_eq!(stats.streams[1].ssrc_changes, 0);
}
