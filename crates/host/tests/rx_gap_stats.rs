//! T341：接收侧到达形态探针（[RxGapStats]）的判据测试。
//!
//! 这套指标只在**给了到达时刻**的路径上有值，因此独立于 `Aes67InputStats`（后者要保持
//! 「带/不带到达时刻逐位一致」）。本文件钉三件事：
//!
//! 1. 到达间隔 p50/p95/p99 是**保守上界**（不会小于真实值），max 是精确值；
//! 2. 环低水位与星期（环空 → 下一个包到达）按时长/收尾突发包数如实记账；
//! 3. 序号后退深度分「稳态（真链路后退）」与「重锚稳定窗内（可能被重锚位移放大）」两个口径。

use std::net::Ipv4Addr;

use khaen_host::aes67_input::{Aes67Input, Aes67InputConfig, BlockStatus, FeedOutcome};

const PT: u8 = 98;
const SSRC: u32 = 0x0bad_cafe;
/// ptime 2 ms @48k = 96 帧/包（与真机一致）。
const PTIME_FRAMES: usize = 96;
const BLOCK: usize = 128;
const PAYLOAD_BYTES: usize = PTIME_FRAMES * 2 * 3;

fn config() -> Aes67InputConfig {
    Aes67InputConfig {
        multicast_addr: Ipv4Addr::new(239, 69, 0, 1),
        port: 5004,
        payload_type: PT,
        sample_rate: 48_000,
        channels: 2,
        channels_map: vec![0, 1],
        output_channels: 2,
        block_frames: BLOCK,
        jitter_target_frames: 384,
        expected_ssrc: None,
        adaptive: false,
        adaptive_min_frames: 0,
    }
}

fn l24(value: i32) -> [u8; 3] {
    let raw = (value as u32) & 0x00ff_ffff;
    [(raw >> 16) as u8, (raw >> 8) as u8, raw as u8]
}

/// 指定序号/时间戳的包；样本值 = 帧号（便于人读，不参与断言）。
fn packet_at(sequence: u16, timestamp: u32) -> Vec<u8> {
    let mut bytes = vec![0u8; 12 + PAYLOAD_BYTES];
    bytes[0] = 0x80;
    bytes[1] = PT;
    bytes[2..4].copy_from_slice(&sequence.to_be_bytes());
    bytes[4..8].copy_from_slice(&timestamp.to_be_bytes());
    bytes[8..12].copy_from_slice(&SSRC.to_be_bytes());
    for frame in 0..PTIME_FRAMES {
        for channel in 0..2 {
            let offset = 12 + (frame * 2 + channel) * 3;
            let value = timestamp as i32 + frame as i32;
            bytes[offset..offset + 3].copy_from_slice(&l24(value));
        }
    }
    bytes
}

fn feed_at(input: &mut Aes67Input, sequence: u16, timestamp: u32, now_ns: u64) -> FeedOutcome {
    input
        .feed_packet_at(&packet_at(sequence, timestamp), now_ns)
        .expect("feed")
}

fn fill_at(input: &mut Aes67Input, block: &mut [f32], now_ns: u64) -> BlockStatus {
    input.fill_block_at(block, now_ns, 0).status
}

/// 8 包 = 768 帧：越过预填门 384，且留出排空次数。
fn prime(input: &mut Aes67Input, base: u64) {
    for n in 0..8u16 {
        let outcome = feed_at(
            input,
            n,
            u32::from(n) * PTIME_FRAMES as u32,
            base + u64::from(n) * 2_000_000,
        );
        assert_eq!(
            outcome,
            FeedOutcome::Accepted {
                frames: PTIME_FRAMES
            }
        );
    }
}

#[test]
fn arrival_gap_percentiles_are_conservative_upper_bounds() {
    let mut input = Aes67Input::new_with_asrc(config(), None).expect("input");
    let base = 1_000_000_000u64;
    // 到达间隔（ms）：2 / 4 / 4 / 2 / 6.5 / 6.5。
    // 注意采样口径与 LatencyProbe 一致：首包只锚定、第二包只立基线，之后才有间隔样本。
    let offsets = [
        0u64, 2_000_000, 6_000_000, 10_000_000, 12_000_000, 18_500_000, 25_000_000,
    ];
    for (index, offset) in offsets.iter().enumerate() {
        let outcome = feed_at(
            &mut input,
            index as u16,
            (index * PTIME_FRAMES) as u32,
            base + offset,
        );
        assert_eq!(
            outcome,
            FeedOutcome::Accepted {
                frames: PTIME_FRAMES
            }
        );
    }
    let gaps = input.rx_gap_stats();
    assert_eq!(
        gaps.arrival_gap_samples, 5,
        "首包只锚定、第二包立基线：7 包 → 5 个间隔样本"
    );
    // 样本 2/4/4/6.5/6.5 ms：p50 阈值 3 → 4 ms 桶上界；p95/p99 阈值 5 → 7 ms 桶上界。
    assert_eq!(gaps.arrival_gap_p50_ms, 4);
    assert_eq!(gaps.arrival_gap_p95_ms, 7);
    assert_eq!(gaps.arrival_gap_p99_ms, 7);
    assert_eq!(gaps.arrival_gap_max_ms, 7, "最大值向上取整到毫秒");
}

#[test]
fn ring_low_water_and_starvation_window_are_measured() {
    let mut input = Aes67Input::new_with_asrc(config(), None).expect("input");
    let mut block = vec![0.0f32; input.samples_per_block()];
    let base = 1_000_000_000u64;
    prime(&mut input, base);
    let mut now = base + 20_000_000;
    // 预填 + 排空：一直填到第一次欠载（环被读空）。
    let mut status = BlockStatus::Warmup;
    for _ in 0..12 {
        now = now.saturating_add(BLOCK as u64 * 1_000_000_000 / 48_000);
        status = fill_at(&mut input, &mut block, now);
        if status == BlockStatus::Underrun {
            break;
        }
    }
    assert_eq!(status, BlockStatus::Underrun, "768 帧喂完必须能排空到欠载");
    let gaps = input.rx_gap_stats();
    assert_eq!(gaps.ring_low_water_frames, 0, "环空过：低水位必须是 0");
    assert_eq!(gaps.starvation_windows, 1, "第一次环空 = 第 1 个星期");
    assert_eq!(
        gaps.read_advance_max_frames, BLOCK as u64,
        "原路径每次前进一块"
    );
    assert_eq!(
        gaps.gap_last_started_unix_ms, 0,
        "探针/诊断关闭时不取墙钟，给 0 不编造"
    );
    // 星期内被判 late 的包（帧号落后读游标）：连锁规模要计进来。
    //
    // T343：游标停在 768（欠载不再推游标），所以这里必须用**真的过期**的时间戳（帧 0）。
    let late = feed_at(&mut input, 20, 0, now + 1_000_000);
    assert_eq!(
        late,
        FeedOutcome::Late {
            frames: PTIME_FRAMES
        }
    );
    // 48 ms 后第一个被接受的包收尾：写游标 896 正好接上（不重锚，只补洞）。
    let closed_at = now + 48_000_000;
    let first = feed_at(&mut input, 21, 896, closed_at);
    assert_eq!(
        first,
        FeedOutcome::Accepted {
            frames: PTIME_FRAMES
        }
    );
    // 同一批到达：之后 1 ms 内再来两个包 = 收尾突发 3 个。
    assert_eq!(
        feed_at(&mut input, 22, 992, closed_at + 500_000),
        FeedOutcome::Accepted {
            frames: PTIME_FRAMES
        }
    );
    assert_eq!(
        feed_at(&mut input, 23, 1088, closed_at + 1_000_000),
        FeedOutcome::Accepted {
            frames: PTIME_FRAMES
        }
    );
    let gaps = input.rx_gap_stats();
    assert_eq!(
        gaps.starvation_last_ms, 48,
        "星期时长 = 环空 → 下一个包被接受"
    );
    assert_eq!(
        gaps.late_drops_in_gap, 1,
        "星期内的 late 属于同一次空洞的连锁"
    );
    // 再排空一次：第 2 个星期，同时把上一次的收尾突发定格。
    for _ in 0..12 {
        now = now.saturating_add(BLOCK as u64 * 1_000_000_000 / 48_000);
        if fill_at(&mut input, &mut block, now) == BlockStatus::Underrun
            && input.rx_gap_stats().starvation_windows == 2
        {
            break;
        }
    }
    let gaps = input.rx_gap_stats();
    assert_eq!(gaps.starvation_windows, 2);
    assert_eq!(gaps.packets_after_gap, 3, "空洞结束后一批 3 个包");
    assert_eq!(gaps.packets_after_gap_max, 3);
    assert_eq!(gaps.late_drops_in_gap, 1, "稳态 late 不计进连锁规模");
}

#[test]
fn reorder_depth_splits_steady_from_reanchor_shift() {
    let mut input = Aes67Input::new_with_asrc(config(), None).expect("input");
    let mut block = vec![0.0f32; input.samples_per_block()];
    let base = 1_000_000_000u64;
    prime(&mut input, base);
    // 预填完成 + 读游标前进一块（read=128, written=768, 环容量 1024）。
    let now = base + 500_000_000;
    assert_eq!(fill_at(&mut input, &mut block, now), BlockStatus::Filled);
    // 稳态后退：seq 5 晚于 seq 7 到达，但整包仍在未消费区 → 写回吸收，深度 2。
    let steady = feed_at(&mut input, 5, 480, now + 1_000_000);
    assert_eq!(
        steady,
        FeedOutcome::Accepted {
            frames: PTIME_FRAMES
        }
    );
    let gaps = input.rx_gap_stats();
    assert_eq!(gaps.reorder_depth_max_steady_pkts, 2);
    assert_eq!(gaps.reorder_depth_max_after_reanchor_pkts, 0);
    // 前向跳变触发 future reanchor：位移 = 1896 - 768 = 1128 帧（远大于 100 ms 稳定窗）。
    let jump_at = now + 1_000_000_000;
    assert_eq!(
        feed_at(&mut input, 20, 1800, jump_at),
        FeedOutcome::Overflow {
            frames: PTIME_FRAMES
        }
    );
    assert_eq!(
        feed_at(&mut input, 21, 1896, jump_at),
        FeedOutcome::Reanchored {
            frames: PTIME_FRAMES
        }
    );
    let gaps = input.rx_gap_stats();
    assert_eq!(gaps.reanchor_shift_last_frames, 1128);
    assert_eq!(gaps.reanchor_shift_max_frames, 1128);
    // 重锚本身不重写 last_seq（restart_stream 清了它，触发包的序号不再登记）：
    // 稳定窗内第一个旧包只是把 last_seq 重新立起来，真正的后退由后续旧包显形。
    let straggler = feed_at(&mut input, 18, 1608, jump_at + 5_000_000);
    assert_eq!(
        straggler,
        FeedOutcome::Late {
            frames: PTIME_FRAMES
        }
    );
    // 新时间线下的正常包（seq 22，帧 96）把 last_seq 推到 22。
    assert_eq!(
        feed_at(&mut input, 22, 1992, jump_at + 6_000_000),
        FeedOutcome::Accepted {
            frames: PTIME_FRAMES
        }
    );
    // 紧随的旧包 seq 19：深度 22-19 = 3，落在 100 ms 稳定窗内 → 归因重锚。
    assert_eq!(
        feed_at(&mut input, 19, 1704, jump_at + 7_000_000),
        FeedOutcome::Late {
            frames: PTIME_FRAMES
        }
    );
    let gaps = input.rx_gap_stats();
    assert_eq!(
        gaps.reorder_depth_max_after_reanchor_pkts, 3,
        "重锚后的旧包深度 = 重锚位移口径，不能污染稳态"
    );
    assert_eq!(gaps.reorder_depth_max_steady_pkts, 2);
}

#[test]
fn fresh_input_reports_no_samples_honestly() {
    let input = Aes67Input::new_with_asrc(config(), None).expect("input");
    let gaps = input.rx_gap_stats();
    assert_eq!(
        gaps.arrival_gap_samples, 0,
        "没有样本就是 0，别把 0 ms 当实测"
    );
    assert_eq!(gaps.starvation_windows, 0);
    assert_eq!(
        gaps.ring_low_water_frames, 1024,
        "初值 = 环容量（还没有采样，不是「一直满」）"
    );
    assert_eq!(gaps.gap_last_started_unix_ms, 0);
}
