//! 收包到达时刻 → 探针 → 自适应控制的接线测试（T312）。
//!
//! 覆盖：
//! - `feed_packet_at` 带到达时刻时探针真的采样，`peek_probe_window` 不消费窗口；
//! - 控制器从预热（Starting）进入 Running（Steady），产出 Startup/Raise 调整记录；
//! - 抖动方向：迟到 → 上调（一次到位）；连续平静窗口 + 冷却过后 → 下调一块；
//! - fixed 模式：带时刻与不带时刻的块输出逐位相同，且永不产生调整；
//! - 快照里的 before/after/reason/at_ns 与 stats().adaptive.adjustments 一致。
//!
//! 全部合成数据，Windows 本机可跑，不碰真实 socket/组播。

use khaen_aoip_aes67::latency::Reason;
use khaen_host::aes67_input::{Aes67Input, Aes67InputConfig, BlockStatus, FeedOutcome};

const PT: u8 = 98;
const SSRC: u32 = 0x0bad_cafe;
const RATE: u32 = 48_000;
const BLOCK: usize = 128;
/// 一个块的理想时长（ns）：128 帧 @48 kHz（整数截断，与 feed_packet_at 的理想时长同式）。
const BLOCK_NS: u64 = 2_666_666;
/// 到达时刻基准（任意原点：偏差只用差值与 RTP 时间戳推算，绝对原点无关）。
const ARRIVAL_BASE_NS: u64 = 1_000_000;

/// 自适应配置：2 声道、128 帧块、4 ms 目标（192 帧）、控制器开关打开。
fn config(adaptive: bool) -> Aes67InputConfig {
    Aes67InputConfig {
        channels: 2,
        channels_map: vec![0, 1],
        output_channels: 2,
        block_frames: BLOCK,
        sample_rate: RATE,
        payload_type: PT,
        jitter_target_frames: 192,
        adaptive,
        ..Aes67InputConfig::default()
    }
}

/// 合成一个 RTP/L24 包（12 字节基础头 + 全声道 AC 交替的非零样本）。
fn packet(sequence: u16, timestamp: u32) -> Vec<u8> {
    let samples = BLOCK * 2;
    let mut out = vec![0u8; 12 + samples * 3];
    out[0] = 0x80; // v=2
    out[1] = PT;
    out[2..4].copy_from_slice(&sequence.to_be_bytes());
    out[4..8].copy_from_slice(&timestamp.to_be_bytes());
    out[8..12].copy_from_slice(&SSRC.to_be_bytes());
    for index in 0..samples {
        let raw = (index as u32).wrapping_mul(7).wrapping_add(1) & 0x00ff_ffff;
        let bytes = raw.to_be_bytes();
        let offset = 12 + index * 3;
        out[offset..offset + 3].copy_from_slice(&bytes[1..4]);
    }
    out
}

/// 一包的 RTP 时间戳（首包锚点 1000，之后的包按 128 帧递增）。
fn timestamp(index: u32) -> u32 {
    1000u32.wrapping_add(index.wrapping_mul(BLOCK as u32))
}

/// 交错的到达抖动（ns）：正 = 迟到、负 = 早到。周期 6，峰值 ±800 µs。
fn jitter(index: u32) -> i64 {
    match index % 6 {
        0 => 0,
        1 => -300_000,
        2 => 500_000,
        3 => 0,
        4 => -200_000,
        _ => 300_000,
    }
}

/// 无抖动到达时刻：每包恰好一个块时长。
fn nominal_arrival(index: u32) -> u64 {
    ARRIVAL_BASE_NS + u64::from(index) * BLOCK_NS
}

/// 喂一个包并立刻取一块，保持抖动环水位稳定（不会因为只喂不取而溢出重锚）。
fn feed_one(input: &mut Aes67Input, index: u32, arrival_ns: u64) -> FeedOutcome {
    let pkt = packet(index as u16, timestamp(index));
    let outcome = input
        .feed_packet_at(&pkt, arrival_ns)
        .expect("feed_packet_at 不应返回 Err（合成包合法）");
    let mut block = vec![0.0f32; BLOCK * 2];
    let _ = input.fill_block(&mut block);
    outcome
}

/// 喂 [from, from + count) 这一段包（每包后取一块）。
fn feed_range(input: &mut Aes67Input, from: u32, count: u32, arrival: impl Fn(u32) -> u64) {
    for index in from..from + count {
        let _ = feed_one(input, index, arrival(index));
    }
}

#[test]
fn arrival_timestamps_drive_probe_and_startup_raise() {
    let mut input = Aes67Input::new_with_asrc(config(true), None).expect("input");
    // 预热 20 包（第一包触发换流重置：probe_restarted 会把第一个窗口作废）。
    feed_range(&mut input, 0, 20, |index| {
        nominal_arrival(index).saturating_add_signed(jitter(index))
    });
    assert!(
        !input.poll_adaptive_at(BLOCK as u64, BLOCK_NS, 1_000_000_000),
        "换流后的第一个窗口必须被作废，不能产出调整"
    );
    let snapshot = input.adaptive_snapshot();
    assert_eq!(snapshot.mode, "adaptive");
    assert_eq!(snapshot.adjustments, 0);
    assert!(snapshot.starting, "3 s 预热窗口内仍在 Starting");

    // 继续喂 20 包（探针样本进入控制器窗口）。
    feed_range(&mut input, 20, 20, |index| {
        nominal_arrival(index).saturating_add_signed(jitter(index))
    });
    let peek = input.peek_probe_window().expect("探针必须有样本");
    assert_eq!(peek.samples, 38, "首包不采样、第二包没有参照点");
    assert!(
        peek.max_ms > 0.0 || peek.min_ms < 0.0,
        "抖动序列必须产生非零偏差，实际 min={} max={}",
        peek.min_ms,
        peek.max_ms
    );
    // peek 不消费窗口：再读一次必须完全相同。
    let again = input.peek_probe_window().expect("peek 不消费");
    assert_eq!(peek, again);

    // 预热结束（now >= 3 s）后第一个有效窗口：迟到 0.8 ms ⇒ 上调 2 块 = 256 帧。
    assert!(
        input.poll_adaptive_at(BLOCK as u64, BLOCK_NS, 4_000_000_000),
        "有效窗口 + 预热结束后必须产出一次调整"
    );
    let snapshot = input.adaptive_snapshot();
    assert!(!snapshot.starting, "产出调整后控制器已进入 Running");
    assert_eq!(snapshot.adjustments, 1);
    assert_eq!(snapshot.target_frames, 256);
    assert_eq!(input.stats().adaptive.adjustments, 1);
    assert_eq!(input.stats().adaptive.target_frames, 256);
    let recent = input.recent_adjustments();
    assert_eq!(recent.len(), 1);
    let record = recent.as_slice()[0];
    assert_eq!(record.before_frames, 192);
    assert_eq!(record.after_frames, 256);
    assert_eq!(
        record.reason,
        Reason::Startup,
        "预热结束后的第一次决策是 Startup（按观测定初值）"
    );
    assert_eq!(record.at_ns, 4_000_000_000);
    assert_eq!(input.underruns_after_decrease(), 0, "上调不进入下调归因");

    // 进入稳态后再遇到一次 3.5 ms 的**单包**迟到尖峰（T320a 起口径是 p2p）：
    // 逐包偏差里这次尖峰表现为「本包 +3.000 ms、下一包 −2.667 ms」——下一包的到达时刻
    // 早于尖峰包，host 的逐包探针用 saturating_sub 把负间隔截成 0，于是偏差 = −1 块，
    // 所以窗口（20 个样本）p2p = 3.000 − (−2.667) = 5.667 ms
    // ⇒ ceil(5.667 / 2.6667) = 3 块 + 1 块死区 = 4 块 = **512 帧**（256 → 512，一次到位）。
    // 旧口径「只用窗口 max」只看到 3.000 ms ⇒ 2 块 + 1 = 3 块 = 384 帧；T320a 换成
    // p2p（对首包锚点平移不变、把「先早后晚」的摆动也算进抖动跨度）后一致地偏保守一块。
    feed_range(&mut input, 40, 20, |index| {
        let spike = if index == 45 { 3_500_000u64 } else { 0 };
        nominal_arrival(index)
            .saturating_add_signed(jitter(index))
            .saturating_add(spike)
    });
    assert!(input.poll_adaptive_at(BLOCK as u64, BLOCK_NS, 5_100_000_000));
    let snapshot = input.adaptive_snapshot();
    assert_eq!(snapshot.adjustments, 2);
    assert_eq!(snapshot.target_frames, 512);
    let recent = input.recent_adjustments();
    assert_eq!(recent.len(), 2);
    let raise = recent.as_slice()[1];
    assert_eq!(raise.before_frames, 256);
    assert_eq!(raise.after_frames, 512);
    assert_eq!(raise.reason, Reason::Raise);
    assert_eq!(raise.at_ns, 5_100_000_000);
}

#[test]
fn calm_windows_with_cooldown_lower_one_block() {
    let mut input = Aes67Input::new_with_asrc(config(true), None).expect("input");
    feed_range(&mut input, 0, 20, nominal_arrival);
    assert!(!input.poll_adaptive_at(BLOCK as u64, BLOCK_NS, 1_000_000_000));
    feed_range(&mut input, 20, 20, nominal_arrival);
    // 预热结束：needed = 死区 1 块 = 128 < 192 ⇒ 目标不变（没有事件），但状态切到 Steady。
    assert!(!input.poll_adaptive_at(BLOCK as u64, BLOCK_NS, 3_100_000_000));
    let snapshot = input.adaptive_snapshot();
    assert!(!snapshot.starting, "Startup 之后控制器已在 Running");
    assert_eq!(snapshot.adjustments, 0, "目标没变就不是一次调整");
    assert_eq!(snapshot.target_frames, 192);
    assert_eq!(input.underruns_after_decrease(), 0);

    // 连续 8 个平静窗口 + 冷却（Startup 在 3.1 s 结束，冷却到 4.1 s）后下调一块。
    for step in 0..8u32 {
        feed_range(&mut input, 40 + step * 10, 10, nominal_arrival);
        let now_ns = 4_200_000_000 + u64::from(step) * 100_000_000;
        let adjusted = input.poll_adaptive_at(BLOCK as u64, BLOCK_NS, now_ns);
        if step < 7 {
            assert!(!adjusted, "平静窗口不足 calm_windows=8 时不允许下调");
        }
    }
    let snapshot = input.adaptive_snapshot();
    assert_eq!(snapshot.adjustments, 1);
    assert_eq!(snapshot.target_frames, 128, "下调一次只降一块");
    let recent = input.recent_adjustments();
    assert_eq!(recent.len(), 1);
    let record = recent.as_slice()[0];
    assert_eq!(record.before_frames, 192);
    assert_eq!(record.after_frames, 128);
    assert_eq!(record.reason, Reason::Lower);
    assert_eq!(record.at_ns, 4_900_000_000);

    // 下调之后的欠载块必须可归因（本环真实数据来源：BlockStatus::Underrun）。
    let mut block = vec![0.0f32; BLOCK * 2];
    let mut underruns = 0u32;
    for _ in 0..16 {
        if input.fill_block(&mut block).status == BlockStatus::Underrun {
            underruns += 1;
        }
    }
    assert!(underruns > 0, "水位耗尽后必须出现欠载块");
    assert_eq!(input.underruns_after_decrease(), u64::from(underruns));
}

#[test]
fn fixed_mode_is_bit_identical_with_and_without_arrival_timestamps() {
    let mut without = Aes67Input::new_with_asrc(config(false), None).expect("input");
    let mut with = Aes67Input::new_with_asrc(config(false), None).expect("input");
    let mut block_without = vec![0.0f32; BLOCK * 2];
    let mut block_with = vec![0.0f32; BLOCK * 2];
    for index in 0..40u32 {
        let pkt = packet(index as u16, timestamp(index));
        let plain = without.feed_packet(&pkt).expect("feed");
        let stamped = with
            .feed_packet_at(
                &pkt,
                nominal_arrival(index).saturating_add_signed(jitter(index)),
            )
            .expect("feed_at");
        assert_eq!(plain, stamped, "到达时刻不得改变喂入语义");
        let plain_outcome = without.fill_block(&mut block_without);
        let stamped_outcome = with.fill_block(&mut block_with);
        assert_eq!(plain_outcome.status, stamped_outcome.status);
        assert_eq!(plain_outcome.frames, stamped_outcome.frames);
        for (a, b) in block_without.iter().zip(block_with.iter()) {
            assert_eq!(a.to_bits(), b.to_bits(), "fixed 模式块输出必须逐位相同");
        }
    }
    // 不带时刻的路径不采样；带时刻的路径采样，但两种情况下决策都不发生。
    assert_eq!(without.peek_probe_window(), None);
    assert_eq!(with.peek_probe_window().map(|peek| peek.samples), Some(38));
    for step in 0..10u64 {
        let now_ns = 1_000_000_000 + step * 1_000_000_000;
        assert!(!without.poll_adaptive_at(BLOCK as u64, BLOCK_NS, now_ns));
        assert!(!with.poll_adaptive_at(BLOCK as u64, BLOCK_NS, now_ns));
    }
    let snapshot = with.adaptive_snapshot();
    assert_eq!(snapshot.mode, "fixed");
    assert_eq!(snapshot.mode_source, "default");
    assert_eq!(snapshot.target_frames, 192);
    assert!(!snapshot.starting);
    assert_eq!(snapshot.adjustments, 0);
    assert!(snapshot.recent_adjustments.is_empty());
    assert_eq!(without.stats(), with.stats(), "累计统计也必须一致");
}

#[test]
fn peek_does_not_consume_the_controller_window() {
    let mut input = Aes67Input::new_with_asrc(config(true), None).expect("input");
    feed_range(&mut input, 0, 20, |index| {
        nominal_arrival(index).saturating_add_signed(jitter(index))
    });
    assert!(!input.poll_adaptive_at(BLOCK as u64, BLOCK_NS, 1_000_000_000));
    feed_range(&mut input, 20, 10, |index| {
        nominal_arrival(index).saturating_add_signed(jitter(index))
    });
    let first = input.peek_probe_window().expect("样本");
    let second = input.peek_probe_window().expect("样本");
    assert_eq!(first, second, "peek 不得清空/消费窗口");
    assert_eq!(first.samples, 28);
    // 若 peek 消费了窗口，这次 poll 就拿不到样本、不会产出调整。
    assert!(input.poll_adaptive_at(BLOCK as u64, BLOCK_NS, 4_000_000_000));
    assert_eq!(input.adaptive_snapshot().adjustments, 1);
    assert_eq!(
        input.recent_adjustments().as_slice()[0].reason,
        Reason::Startup
    );
}
