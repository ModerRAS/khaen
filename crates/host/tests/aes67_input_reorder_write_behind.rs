//! 接收侧重排的写回与吸收窗口（T322）。
//!
//! # 造流形状（与真机一致，别改）
//!
//! - ptime **2 ms** @48 kHz ⇒ **96 帧/包**；L24 2 声道 ⇒ 载荷 96×2×3 = **576 B**；
//! - 块长 = ptime（96 帧），预填目标 640 帧（13.3 ms）⇒ 环容量 1024 帧 = **21.3 ms**；
//! - 因此「43 包」的重排 = 43 × 2 ms = **86 ms**，远远超过 21.3 ms 环：物理上吸收不了。
//!
//! # 吸收能力口径（与发送端对齐）
//!
//! 吸收能力**不是**环容量，而是播放延迟（读游标滞后）：
//!
//! ```text
//! write_behind_window_ms = min(环剩余容量, 读游标滞后) × 1000 / sample_rate
//! ```
//!
//! 只有还没被读游标消费的帧能写回；写回还需要环里有余量（满环时窗口 0）。
//! 环容量/播放延迟都不许为了指标自行放大（不许拿延迟换指标）。
//!
//! 因此本文件验证的是：窗口内吸收（计数增长、不重锚）、窗口外如实重锚并如实记录深度。

use std::net::Ipv4Addr;

use khaen_host::aes67_input::{Aes67Input, Aes67InputConfig, BlockStatus, FeedOutcome, RingMode};

const PT: u8 = 98;
const SSRC: u32 = 0x0bad_cafe;
const SAMPLE_RATE: u32 = 48_000;
/// ptime 2 ms @48k = 96 帧/包（与真机一致）。
const PTIME_FRAMES: usize = 96;
/// L24 2 声道 ⇒ 每包 576 B 载荷（与真机一致）。
const PAYLOAD_BYTES: usize = PTIME_FRAMES * 2 * 3;

fn config() -> Aes67InputConfig {
    Aes67InputConfig {
        multicast_addr: Ipv4Addr::new(239, 69, 0, 1),
        port: 5004,
        payload_type: PT,
        sample_rate: SAMPLE_RATE,
        channels: 2,
        channels_map: vec![0, 1],
        output_channels: 2,
        block_frames: PTIME_FRAMES,
        // 真机预填目标 640 帧 → 容量 1024 帧（21.3 ms）。
        jitter_target_frames: 640,
        expected_ssrc: None,
        adaptive: false,
        adaptive_min_frames: 0,
    }
}

fn l24(value: i32) -> [u8; 3] {
    let raw = (value as u32) & 0x00ff_ffff;
    [(raw >> 16) as u8, (raw >> 8) as u8, raw as u8]
}

/// 顺序包：seq = n、时间戳 = 96n，2 声道、每声道 96 帧，样本值编入帧号（便于断言连续）。
fn sequential_packet(sequence: u16) -> Vec<u8> {
    let base = i32::from(sequence) * PTIME_FRAMES as i32;
    build_packet(sequence, base as u32, |frame| base + frame as i32)
}

/// 指定时间戳/样本值的包（重排、写回用例）。
fn packet_at(sequence: u16, timestamp: u32, value: i32) -> Vec<u8> {
    build_packet(sequence, timestamp, |_| value)
}

fn build_packet(sequence: u16, timestamp: u32, sample: impl Fn(usize) -> i32) -> Vec<u8> {
    let mut bytes = vec![0u8; 12 + PAYLOAD_BYTES];
    bytes[0] = 0x80;
    bytes[1] = PT;
    bytes[2..4].copy_from_slice(&sequence.to_be_bytes());
    bytes[4..8].copy_from_slice(&timestamp.to_be_bytes());
    bytes[8..12].copy_from_slice(&SSRC.to_be_bytes());
    for frame in 0..PTIME_FRAMES {
        for channel in 0..2 {
            let offset = 12 + (frame * 2 + channel) * 3;
            bytes[offset..offset + 3].copy_from_slice(&l24(sample(frame)));
        }
    }
    bytes
}

fn feed(input: &mut Aes67Input, packet: &[u8]) -> FeedOutcome {
    input.feed_packet(packet).expect("feed")
}

fn fill(input: &mut Aes67Input) -> (BlockStatus, Vec<f32>) {
    let mut out = vec![0.0f32; input.samples_per_block()];
    let outcome = input.fill_block(&mut out);
    (outcome.status, out)
}

/// 造出「写游标 = 96k、读游标 = 96j」的状态。
///
/// 两个约束（真机同形）：
/// - 预填门 640 帧 = 7 包：越不过它，`fill_block` 只会欠载、读游标不动；
/// - 环容量 1024 帧：喂包时落后超过 9 包（864 帧）就先放一块，避免喂的过程本身溢出。
fn prime(input: &mut Aes67Input, k: u16, j: u16) {
    let mut fed = 0u16;
    let mut played = 0u16;
    while fed < k {
        if fed.saturating_sub(played) >= 9 {
            let _ = fill(input);
            played += 1;
        }
        assert_eq!(
            feed(input, &sequential_packet(fed)),
            FeedOutcome::Accepted {
                frames: PTIME_FRAMES
            }
        );
        fed += 1;
    }
    while played < j {
        let _ = fill(input);
        played += 1;
    }
    let (read, written, _) = input.cursor_state();
    assert_eq!(
        (read, written),
        (u64::from(j) * 96, u64::from(k) * 96),
        "prime 后的游标必须等于目标（k={k}, j={j}）"
    );
}

fn ms(frames: u64) -> u64 {
    frames * 1_000 / u64::from(SAMPLE_RATE)
}
/// 环容量/模式：本任务不改容量、不做自适应放大。
#[test]
fn ring_capacity_and_mode_are_unchanged() {
    let input = Aes67Input::new(config()).expect("input");
    assert_eq!(input.capacity_frames(), 1024, "容量 = 21.3 ms @48k");
    let stats = input.stats();
    assert_eq!(stats.ring_mode, RingMode::Normal);
    assert_eq!(stats.ring_mode.name(), "normal");
    assert_eq!(stats.ring_capacity_factor_percent, 100);
}

/// 吸收窗口 = min(环剩余容量, 读游标滞后)：两个分支都要被走到。
#[test]
fn write_behind_window_is_min_of_free_capacity_and_cursor_lag() {
    // 分支一：滞后更小（8 包 = 768 帧写入、6 块 = 576 帧播掉）→ 滞后 192、余量 832。
    let mut lag_small = Aes67Input::new(config()).expect("input");
    prime(&mut lag_small, 8, 6);
    let stats = lag_small.stats();
    assert_eq!(stats.read_cursor_lag_ms, ms(192), "滞后 4 ms");
    assert_eq!(
        stats.write_behind_window_ms,
        ms(192),
        "min(1024−192=832, 192) = 192 帧 = 4 ms"
    );

    // 分支二：环剩余容量更小（13 包 = 1248 帧写入、6 块 = 576 帧播掉）→ 滞后 672、余量 352。
    let mut lag_large = Aes67Input::new(config()).expect("input");
    prime(&mut lag_large, 13, 6);
    let stats = lag_large.stats();
    assert_eq!(stats.read_cursor_lag_ms, ms(672), "滞后 14 ms");
    assert_eq!(
        stats.write_behind_window_ms,
        ms(352),
        "min(1024−672=352, 672) = 352 帧 = 7 ms（取整）"
    );
}

/// 窗口内：写回被接受、计数增长、吸收量按帧记录、不重锚。
#[test]
fn reorder_within_the_window_is_absorbed_without_reanchor() {
    let mut input = Aes67Input::new(config()).expect("input");
    prime(&mut input, 8, 6); // 读 576、写 768、滞后 192 帧（4 ms）
    assert_eq!(input.stats().write_behind_window_ms, 4);
    // 重排：帧 576..672 那一段的包晚到（seq 8，紧接 last_seq=7），它落在
    // [读游标 576, 写游标 768)。
    assert_eq!(
        feed(&mut input, &packet_at(8, 576, 55)),
        FeedOutcome::Accepted {
            frames: PTIME_FRAMES
        }
    );
    let stats = input.stats();
    assert_eq!(stats.write_behind_accepted, 1, "窗口内必须接受写回");
    assert_eq!(stats.reanchors, 0, "窗口内不许重锚");
    assert_eq!(stats.late, 0, "它不是 late（还没被读走）");
    assert_eq!(
        stats.reorder_absorbed_ms,
        ms(192),
        "吸收量 = 写游标 768 − 包起点 576"
    );
    assert_eq!(stats.lost_sequence, 0);
}

/// 窗口外（已被读游标消费）：只能如实按 late 处理，连续 4 个才重锚。
#[test]
fn reorder_beyond_the_window_is_dropped_and_reanchors_honestly() {
    let mut input = Aes67Input::new(config()).expect("input");
    // 读游标 576 帧 > 重锚阈值 4 块 = 384 帧：连续 4 个已消费包才会触发 late 自愈重锚。
    prime(&mut input, 11, 6);
    for sequence in 100..103u16 {
        assert_eq!(
            feed(&mut input, &packet_at(sequence, 0, 1)),
            FeedOutcome::Late {
                frames: PTIME_FRAMES
            }
        );
    }
    let stats = input.stats();
    assert_eq!(stats.late, 3);
    assert_eq!(stats.write_behind_accepted, 0, "已消费的包不许算写回");
    assert_eq!(stats.reanchors, 0);
    // 第 4 个连续 late 包：按原语义重锚（该重锚就重锚，不许静默吞掉）。
    assert_eq!(
        feed(&mut input, &packet_at(103, 0, 1)),
        FeedOutcome::Reanchored {
            frames: PTIME_FRAMES
        }
    );
    let after = input.stats();
    assert_eq!(after.reanchors, 1);
    // 会话边界：重锚 = 新会话（session_index +1、起点墙钟刷新），累计计数不归零。
    assert_eq!(after.session_index, 1, "重锚必须换会话号");
    assert!(
        after.session_started_unix_ms >= 1_600_000_000_000,
        "会话起点必须是真实 Unix 毫秒：{}",
        after.session_started_unix_ms
    );
    assert_eq!(after.late, 3, "累计计数跨会话保留（归因需要）");
}

/// 真机情形之一：43 包重排（= 86 ms ≫ 21.3 ms 环）——**如实上报深度**，不静默截断。
///
/// 到达顺序：一个远超窗口的超前包（按溢出如实丢）＋ 补发 43 个包。
/// 补发包的序号整体后退 43，`reorder_depth_max_pkts/_ms` 必须如实记录；
/// 它们落在写游标之前但环容量装不下整段，因此一个都不算"吸收"（`write_behind_accepted == 0`）。
#[test]
fn forty_three_packet_reorder_reports_depth_honestly() {
    let mut input = Aes67Input::new(config()).expect("input");
    prime(&mut input, 8, 6);
    let capacity = input.capacity_frames();
    let depth_packets = 43u16;
    let first_far = 8 + depth_packets; // seq 51 = 帧 4896（86 ms 之后）
    assert_eq!(
        feed(&mut input, &sequential_packet(first_far)),
        FeedOutcome::Overflow {
            frames: PTIME_FRAMES
        },
        "超出一个环容量的超前包必须如实记溢出（不许静默截断）"
    );
    // 补发过程中：能装下的写进环、装不下的如实记溢出——绝不允许静默丢。
    for sequence in 8..first_far {
        let outcome = feed(&mut input, &sequential_packet(sequence));
        assert!(
            matches!(
                outcome,
                FeedOutcome::Late { .. }
                    | FeedOutcome::Accepted { .. }
                    | FeedOutcome::Overflow { .. }
                    | FeedOutcome::Reanchored { .. }
            ),
            "seq={sequence} outcome={outcome:?}"
        );
    }
    let stats = input.stats();
    assert_eq!(
        stats.reorder_depth_max_pkts,
        u64::from(depth_packets),
        "后退深度（包）必须如实上报"
    );
    assert_eq!(
        stats.reorder_depth_max_ms,
        ms(u64::from(depth_packets) * 96),
        "43 包 × 2 ms = 86 ms"
    );
    assert!(stats.overruns >= 1, "超窗口的包必须如实记 overrun");
    assert_eq!(
        stats.write_behind_accepted, 0,
        "86 ms 的重排超过 21.3 ms 环，一个包都不能算吸收"
    );
    assert_eq!(input.capacity_frames(), capacity, "不许为了吸收放大环");
}

/// 真机情形之二：连续两个超前包 → 前向时间轴跳变自愈（该重锚就重锚）。
///
/// 重锚会重置序号基准（`last_seq = None`），因此**重锚之后**不再能观测到旧时间线上的
/// 后退深度——这是如实的能力边界，不是"吞掉"：重锚本身已由 `future_reanchors` 计数。
#[test]
fn reorder_deeper_than_the_ring_reanchors_honestly() {
    let mut input = Aes67Input::new(config()).expect("input");
    prime(&mut input, 8, 6);
    let capacity = input.capacity_frames();
    assert_eq!(
        feed(&mut input, &sequential_packet(51)),
        FeedOutcome::Overflow {
            frames: PTIME_FRAMES
        }
    );
    assert_eq!(
        feed(&mut input, &sequential_packet(52)),
        FeedOutcome::Reanchored {
            frames: PTIME_FRAMES
        },
        "连续第二个超前包按前向跳变重锚——如实行为"
    );
    let stats = input.stats();
    assert_eq!(stats.future_reanchors, 1, "前向重锚必须计数");
    assert_eq!(stats.reanchors, 1);
    assert_eq!(stats.write_behind_accepted, 0);
    assert_eq!(input.capacity_frames(), capacity);
}

/// 未消费但已在写游标之前：接受 + 计数（这就是"写回"的定义）。
#[test]
fn write_behind_packet_is_accepted_and_counted() {
    let mut input = Aes67Input::new(config()).expect("input");
    for sequence in 0..4u16 {
        assert_eq!(
            feed(&mut input, &sequential_packet(sequence)),
            FeedOutcome::Accepted {
                frames: PTIME_FRAMES
            }
        );
    }
    // 帧 0..384 已写入、读游标还在 0：重发帧 96..192（seq 9、时间戳 96）。
    assert_eq!(input.cursor_state().0, 0);
    assert_eq!(input.cursor_state().1, 384);
    assert_eq!(
        feed(&mut input, &packet_at(9, 96, 77)),
        FeedOutcome::Accepted {
            frames: PTIME_FRAMES
        }
    );
    let stats = input.stats();
    assert_eq!(stats.write_behind_accepted, 1);
    assert_eq!(stats.late, 0);
    assert_eq!(stats.reanchors, 0);
    assert_eq!(stats.reorder_absorbed_ms, ms(384 - 96));
    assert_eq!(input.cursor_state().0, 0, "写回不推进播放游标");
}
