//! 同一组播组+端口承载多路流：按 RTP SSRC 分流（兼容手段，不是推荐配置）。
//!
//! 内核按「组播组+端口」投递，无法区分两台发送端；因此同组同端口的每条流必须在配置里
//! 显式给出 SSRC，运行期按 SSRC 过滤。这里验证三件事：
//! 1) 每路只吃自己的 SSRC，别人的包计 foreign 且**不触发重锚**；
//! 2) 未知 SSRC 的包不进任何一路；
//! 3) 没配 SSRC 时行为完全不变（换流仍按原样重锚）。

use std::net::Ipv4Addr;

use khaen_host::aes67_input::{Aes67Input, Aes67InputConfig, FeedOutcome, L24_SAMPLE_BYTES};

const PT: u8 = 96;
const SSRC_A: u32 = 0x1111_2222;
const SSRC_B: u32 = 0x3333_4444;
const SSRC_OTHER: u32 = 0xdead_beef;
const BLOCK: usize = 64;
const CHANNELS: usize = 2;

/// 同组同端口的一路输入：组/端口完全相同，只有期望 SSRC 不同。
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
        adaptive_min_frames: 0,
        jitter_target_frames: 0,
    }
}

/// 组一个 RTP 包（12 字节头 + L24 静音 payload）。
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

#[test]
fn two_streams_on_one_group_split_by_ssrc() {
    let mut a = Aes67Input::new(config(Some(SSRC_A))).expect("valid config A");
    let mut b = Aes67Input::new(config(Some(SSRC_B))).expect("valid config B");

    let from_a = packet(SSRC_A, 1, 0);
    let from_b = packet(SSRC_B, 1, 0);

    // 各自的包被接受。
    assert!(matches!(
        a.feed_packet(&from_a),
        Ok(FeedOutcome::Accepted { .. })
    ));
    assert!(matches!(
        b.feed_packet(&from_b),
        Ok(FeedOutcome::Accepted { .. })
    ));

    // 对方的包：计 foreign，且**不重锚**（SSRC 仍指向本流）。
    assert!(matches!(
        a.feed_packet(&from_b),
        Ok(FeedOutcome::ForeignSsrc)
    ));
    assert!(matches!(
        b.feed_packet(&from_a),
        Ok(FeedOutcome::ForeignSsrc)
    ));

    let stats_a = a.stats();
    assert_eq!(stats_a.foreign_ssrc, 1, "对方 SSRC 计 foreign_ssrc");
    assert_eq!(stats_a.foreign_payloads, 1, "foreign 总数包含 foreign_ssrc");
    assert_eq!(stats_a.ssrc_changes, 0, "别人的包不得触发重锚");
    assert_eq!(stats_a.ssrc, Some(SSRC_A), "本流 SSRC 不变");
    assert_eq!(stats_a.expected_ssrc, Some(SSRC_A), "快照回显配置值");

    let stats_b = b.stats();
    assert_eq!(stats_b.foreign_ssrc, 1);
    assert_eq!(stats_b.ssrc_changes, 0);
    assert_eq!(stats_b.ssrc, Some(SSRC_B));
}

#[test]
fn unknown_ssrc_enters_no_stream() {
    let mut a = Aes67Input::new(config(Some(SSRC_A))).expect("valid config");
    a.feed_packet(&packet(SSRC_A, 1, 0)).expect("own packet");

    let foreign = a
        .feed_packet(&packet(SSRC_OTHER, 1, 0))
        .expect("foreign packet");
    assert_eq!(foreign.name(), "foreign_ssrc");

    let stats = a.stats();
    assert_eq!(stats.foreign_ssrc, 1);
    assert_eq!(stats.packets, 2);
    assert_eq!(stats.ssrc, Some(SSRC_A), "未知 SSRC 不接管本流");
    assert_eq!(stats.ssrc_changes, 0);
}

#[test]
fn without_configured_ssrc_any_ssrc_still_reanchors() {
    // 不配 expected_ssrc = 旧行为：换了 SSRC 就是换了流，重锚并计数。
    let mut input = Aes67Input::new(config(None)).expect("valid config");
    input
        .feed_packet(&packet(SSRC_A, 1, 0))
        .expect("first stream");
    let outcome = input
        .feed_packet(&packet(SSRC_B, 1, 0))
        .expect("second stream");
    assert_eq!(outcome.name(), "restarted");
    let stats = input.stats();
    assert_eq!(stats.ssrc_changes, 1, "未配置 SSRC 时换流照旧重锚");
    assert_eq!(stats.foreign_ssrc, 0);
    assert_eq!(stats.expected_ssrc, None);
}
