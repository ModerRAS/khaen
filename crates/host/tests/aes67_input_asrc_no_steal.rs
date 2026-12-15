//! T347：**ASRC 路径**上的「不偷媒体 + 等长补位」语义（与 T343 原路径同口径）。
//!
//! 背景（真机 2026-12-12，0.2.9）：T343 把「欠载不偷媒体」做进 `KHAEN_ASRC=off` 的原路径，
//! 现场 fixed 10 ms、5 分钟实测 underruns 0 / late 0 / `silence_inserted = hole_concealed`
//! = 30880 帧 / `media_credit = 0` / `ring_low_water = 96`。但**生产配置是 `KHAEN_ASRC=poly`**，
//! 而 ASRC 路径仍按 `input_frames_next()` 一次取足一块并 `advance_read(need)`：把还没到达的
//! 媒体一起烧掉 ⇒ 随后正常到达的包全被判 late ⇒ 连续 late 重锚清环 ⇒ 更低水位 ⇒ 更多欠载
//! （同一二进制、同一缓冲，ASRC 打开后 underruns 回到 ~110 次/分钟，且
//! silence/concealed/media_credit 恒 0 —— 状态造假）。
//!
//! 本文件钉四件事（都在 **ASRC 开启**下）：
//!
//! 1. 连续欠载不推进媒体游标、不产生 late 连锁、不重锚（欠载之后接着媒体时间轴喂的包全部
//!    被接受）；
//! 2. 丢 1 包（96 帧空洞）⇒ `hole_concealed_frames = 96`、`media_credit_frames = 0`、0 欠载；
//! 3. **同一到达序列 + 10 ms 缓冲 ⇒ underruns = 0**（造流器与 T343 现场序列测试同一份，
//!    `tests/support/`）；
//! 4. 生产默认目标（ASRC 2 块 ≈ 5.33 ms）下即使偶发欠载也不许出现 late 连锁/重锚/溢出。

use std::net::Ipv4Addr;

use khaen_host::aes67_input::{
    Aes67Input, Aes67InputConfig, Aes67InputStats, BlockStatus, FeedOutcome, Interpolation,
    RxGapStats,
};

mod support;

use support::FieldArrival;

const PT: u8 = 98;
const SSRC: u32 = 0x0bad_cafe;
/// 现场 ptime = 2 ms @48k（与 128 帧块不是整数倍，这正是现场形态）。
const PTIME_FRAMES: usize = 96;
const BLOCK: usize = 128;
const CHANNELS: usize = 2;
const SAMPLE_RATE: u32 = 48_000;

fn config(jitter_target_frames: usize) -> Aes67InputConfig {
    Aes67InputConfig {
        multicast_addr: Ipv4Addr::new(239, 69, 0, 1),
        port: 5004,
        payload_type: PT,
        sample_rate: SAMPLE_RATE,
        channels: CHANNELS,
        channels_map: (0..CHANNELS as u16).collect(),
        output_channels: CHANNELS,
        block_frames: BLOCK,
        jitter_target_frames,
        expected_ssrc: None,
        adaptive: false,
        adaptive_min_frames: 0,
    }
}

/// ASRC 开启（生产配置是 poly）的输入。
fn asrc_input(jitter_target_frames: usize) -> Aes67Input {
    Aes67Input::new_with_asrc(config(jitter_target_frames), Some(Interpolation::Poly))
        .expect("input")
}

fn l24(value: i32) -> [u8; 3] {
    let raw = (value as u32) & 0x00ff_ffff;
    [(raw >> 16) as u8, (raw >> 8) as u8, raw as u8]
}

/// 组一包 RTP/L24：媒体帧 k 的样本值 = k + 1（解码后非 0，因此「静音 vs 媒体」可区分）。
fn packet_at(sequence: u16, timestamp: u32) -> Vec<u8> {
    let mut bytes = vec![0u8; 12 + PTIME_FRAMES * CHANNELS * 3];
    bytes[0] = 0x80;
    bytes[1] = PT;
    bytes[2..4].copy_from_slice(&sequence.to_be_bytes());
    bytes[4..8].copy_from_slice(&timestamp.to_be_bytes());
    bytes[8..12].copy_from_slice(&SSRC.to_be_bytes());
    for frame in 0..PTIME_FRAMES {
        let value = i32::try_from(timestamp + frame as u32 + 1).expect("frame value");
        for channel in 0..CHANNELS {
            let offset = 12 + (frame * CHANNELS + channel) * 3;
            bytes[offset..offset + 3].copy_from_slice(&l24(value));
        }
    }
    bytes
}

fn feed(input: &mut Aes67Input, sequence: u16, timestamp: u32) -> FeedOutcome {
    input
        .feed_packet(&packet_at(sequence, timestamp))
        .expect("feed")
}

fn feed_ok(input: &mut Aes67Input, sequence: u16, timestamp: u32) {
    assert_eq!(
        feed(input, sequence, timestamp),
        FeedOutcome::Accepted {
            frames: PTIME_FRAMES
        },
        "seq={sequence} ts={timestamp}"
    );
}

/// 输出块里「真实媒体帧数」= 左声道非 0 的帧数（样本值 = 帧号 + 1 ≥ 1，静音恰为 0）。
///
/// 只能用在**整块都是媒体**或**整块都是静音**的断言上；ASRC 路径的块是重采样输出，
/// 媒体/静音交界被插值器平滑过，这里只用来做「全 0 块」这种粗判据。
fn nonzero_frames(block: &[f32]) -> usize {
    (0..block.len() / CHANNELS)
        .filter(|frame| block[frame * CHANNELS].to_bits() != 0)
        .count()
}

// ---------------------------------------------------------------------------
// (a) 连续欠载：媒体游标不动、不产生 late 连锁
// ---------------------------------------------------------------------------

/// ASRC 开启下连续欠载：媒体游标一帧都不许前进（旧实现每块 `advance_read(need)`），
/// 于是欠载之后**接着媒体时间轴**喂的包不会被判 late、也不会触发重锚清环。
///
/// 这条是「自持回路」的直接否证：现场的 late/min 与 ~1 次重锚/2 s 都源于此。
#[test]
fn asrc_underruns_keep_the_media_cursor_and_cause_no_late_chain() {
    let mut input = asrc_input(0);
    let target = input.asrc_target_fill_frames().expect("asrc target");
    let mut out = vec![0.0f32; input.samples_per_block()];
    // 预填到 ASRC 自己的目标水位（2 块 = 256 帧）：3 包 = 288 帧。
    let mut sequence = 0u16;
    while input.jitter_fill() < target {
        feed_ok(
            &mut input,
            sequence,
            u32::from(sequence) * PTIME_FRAMES as u32,
        );
        sequence += 1;
    }
    let fed_frames = u64::from(sequence) * PTIME_FRAMES as u64;

    // 把已到的媒体播完：一块块取，第一次真欠载就停。
    let mut drained = 0u64;
    loop {
        let outcome = input.fill_block(&mut out);
        if outcome.status == BlockStatus::Underrun {
            break;
        }
        assert_eq!(outcome.status, BlockStatus::Filled, "{outcome:?}");
        drained += 1;
        assert!(drained < 16, "预填的 {} 帧应该在几块内播完", fed_frames);
    }
    assert_eq!(
        input.cursor_state().0,
        fed_frames,
        "媒体一帧不丢：游标停在收到的媒体末尾"
    );
    let (read_before, written_before, _) = input.cursor_state();
    let underruns_before = input.stats().underruns;

    // 不再喂包：再欠载 6 次，游标一帧都不许动。
    for underrun in 0..6 {
        let outcome = input.fill_block(&mut out);
        assert_eq!(outcome.status, BlockStatus::Underrun, "underrun {underrun}");
        assert_eq!(
            outcome.frames, 0,
            "环里没有媒体：本块一帧真实媒体都没喂进去"
        );
        assert!(
            outcome.silence_frames > 0,
            "ASRC 块的静音帧按喂进重采样器的帧报：{outcome:?}"
        );
    }
    let (read_after, written_after, _) = input.cursor_state();
    assert_eq!(
        (read_after, written_after),
        (read_before, written_before),
        "T347：欠载不推进媒体游标（旧实现 = 每块 +input_frames_next()，游标会跑到 {} 之后）",
        fed_frames
    );
    let stats = input.stats();
    assert_eq!(stats.underruns, underruns_before + 6, "欠载仍按块计数");
    // 记账必须真实：欠载补齐静音 = 净欠账，且这里没有任何丢包空洞。
    let starved = stats
        .silence_inserted_frames
        .saturating_sub(stats.hole_concealed_frames);
    assert!(starved > 0, "欠载补齐静音必须记进 silence_inserted_frames");
    assert_eq!(
        stats.media_credit_frames,
        i64::try_from(starved).unwrap_or(i64::MAX),
        "净欠账 = 欠载补齐静音（ASRC 路径不许恒 0）"
    );
    assert_eq!(stats.hole_concealed_frames, 0, "这里没有丢包空洞");
    assert_eq!(stats.hole_skipped_frames, 0);
    assert_eq!(stats.late, 0, "欠载本身不产生 late");
    assert_eq!(stats.reanchors, 0, "没有 late 连击就不该重锚");
    assert_eq!(stats.session_index, 0, "会话一次都不该重建");
    assert_eq!(stats.overruns, 0);
    assert!(input.asrc_enabled(), "ASRC 不许因为欠载被 bypass");

    // 恢复：接着**媒体时间轴**喂 4 包（旧实现这里全被判 late）。
    for _ in 0..4 {
        feed_ok(
            &mut input,
            sequence,
            u32::from(sequence) * PTIME_FRAMES as u32,
        );
        sequence += 1;
    }
    assert_eq!(
        input.stats().late,
        0,
        "T347：欠载后恢复包不许因为游标被推前而判 late"
    );
    assert_eq!(input.stats().reanchors, 0);
    // 媒体回来了：下一块必须重新是 Filled（欠载没有改变时间线）。
    assert_eq!(input.fill_block(&mut out).status, BlockStatus::Filled);
    // 恢复的第一块必须是**连续媒体**：样本值接着游标处的帧号（ASRC 会把它们重采样，
    // 所以只断言能量非 0、且不是整块静音）。
    assert!(nonzero_frames(&out) > 0, "恢复块不许整块静音");
}

// ---------------------------------------------------------------------------
// (b) 丢 1 包 = 96 帧空洞 ⇒ 等长静音补位，净欠账 0
// ---------------------------------------------------------------------------

/// ASRC 开启下丢 1 包：96 帧空洞按**等长静音**补位（与 legacy 同口径），
/// `hole_concealed_frames = 96`、`media_credit_frames = 0`、0 欠载、0 late。
///
/// 为什么必须是 96 而不是「跳过去」：跳过会让媒体时间轴白跑 96 帧（白送 2 ms 延迟），
/// 丢包一多缓冲就被抽干 —— T343 的 5 分钟现场形态仿真里正是这条把 underruns 从 0 推到 ~100/min。
#[test]
fn lost_packet_hole_is_concealed_with_equal_silence_on_the_asrc_path() {
    let mut input = asrc_input(BLOCK);
    let mut out = vec![0.0f32; input.samples_per_block()];
    // 喂 0..5（帧 0..576），先取一块；再喂 7..11（帧 672..1056），丢掉第 6 包
    // （帧 576..672 = 96 帧空洞）—— 与 T343 原路径测试的造流顺序完全一致。
    for index in 0..6u16 {
        feed_ok(&mut input, index, u32::from(index) * PTIME_FRAMES as u32);
    }
    assert_eq!(input.fill_block(&mut out).status, BlockStatus::Filled);
    for index in 7..12u16 {
        feed_ok(&mut input, index, u32::from(index) * PTIME_FRAMES as u32);
    }
    // 继续取块：游标经过空洞时必须按等长静音补位，整段不许出现欠载/late/重锚。
    let mut concealed = 0u64;
    let mut silence = 0u64;
    let mut filled = 0u64;
    for _ in 0..7 {
        let underruns_before = input.stats().underruns;
        let outcome = input.fill_block(&mut out);
        assert_eq!(outcome.status, BlockStatus::Filled, "{outcome:?}");
        assert_eq!(
            input.stats().underruns,
            underruns_before,
            "丢包补位不是欠载（{outcome:?}）"
        );
        assert!(
            outcome.concealed_frames <= outcome.silence_frames,
            "{outcome:?}"
        );
        concealed += outcome.concealed_frames as u64;
        silence += outcome.silence_frames as u64;
        filled += outcome.frames as u64;
    }
    assert_eq!(concealed, PTIME_FRAMES as u64, "丢 96 帧 → 补 96 帧静音");
    assert_eq!(silence, PTIME_FRAMES as u64, "整段只有这 96 帧静音");
    let stats = input.stats();
    assert_eq!(stats.hole_concealed_frames, PTIME_FRAMES as u64);
    assert_eq!(stats.silence_inserted_frames, PTIME_FRAMES as u64);
    assert_eq!(stats.hole_skipped_frames, 0, "出声之后不再跳过空洞");
    assert_eq!(stats.underruns, 0, "整段没有欠载");
    assert_eq!(stats.late, 0, "空洞之后的包不是 late");
    assert_eq!(stats.reanchors, 0);
    assert_eq!(
        stats.media_credit_frames, 0,
        "等长补位不改变两条时间轴的相对位置（不偷延迟）"
    );
    // 帧守恒：收到的媒体 = 已经喂进重采样器的媒体 + 仍在环里的媒体（补位的静音不来自收到的帧）。
    assert!(filled > 0, "本段必须真的消费过媒体");
    assert_eq!(
        stats.frames_filled + input.jitter_fill() as u64,
        stats.frames_received,
        "帧守恒：收到 = 消费 + 仍在环里（={} + {}）",
        stats.frames_filled,
        input.jitter_fill()
    );
}

// ---------------------------------------------------------------------------
// (c) 现场到达形态 + 10 ms 缓冲：ASRC 开启下也必须 0 underrun
// ---------------------------------------------------------------------------

/// 一次「现场到达形态」ASRC 仿真的结果。
struct FieldRun {
    stats: Aes67InputStats,
    rx: RxGapStats,
    min_timeline_fill: u64,
    /// 每次 fill 之前环里**连续可用媒体**的最小值（ASRC 需要 >= input_frames_next()）。
    /// 注意它允许瞬时为 0：丢包空洞会让连续水位冻在洞前，而洞由等长静音补上（不是饥饿）。
    min_available: u64,
    /// 观测到的 `frames + silence_frames` 范围（= input_frames_next()，随比率在 127..129 抖）。
    min_split: usize,
    max_split: usize,
}

/// 用现场到达形态跑 5 分钟（500 pps、0.12% 丢包，造流器与 T343 现场序列测试同一份）。
///
/// 每块先把到达时刻 <= 块时刻的包喂进抖动环，再 fill_block —— 模拟真实块线程
///（先抽干收包队列、再取一块），因此块粒度的收包排队（最多一块 = 2.667 ms）也在模型里。
///
/// `target_fill`：ASRC 路径的缓冲深度由 `target_fill_frames` 决定（配置里的
/// `jitter_target_frames` 只影响原路径的预填门，T41 起 ASRC 固定 2 块）；10 ms 缓冲 = 480 帧。
fn run_field_shape(interp: Interpolation, target_fill: usize) -> FieldRun {
    // 5 分钟 × 500 pps。
    const PACKETS: u64 = 150_000;
    // 每块 128 帧 @48k = 1/375 s。
    let tick_ns = |tick: u64| tick * 8_000_000 / 3;
    let ticks = PACKETS * PTIME_FRAMES as u64 / BLOCK as u64; // 112_500 块

    let mut input = Aes67Input::new_with_asrc(config(BLOCK), Some(interp)).expect("input");
    input.set_target_fill_frames(target_fill);
    assert_eq!(
        input.current_target_fill_frames(),
        Some(target_fill),
        "目标水位必须真的设进去（夹具错会导致整条判据失真）"
    );
    let mut out = vec![0.0f32; input.samples_per_block()];
    let mut arrival = FieldArrival::new();
    let mut gaps: Vec<u64> = Vec::with_capacity(PACKETS as usize);
    // 包到达时刻（ns，相对起点）与是否被网络丢掉（0.12% 丢槽）。
    let mut arrival_ns: Vec<u64> = Vec::with_capacity(PACKETS as usize);
    let mut lost: Vec<bool> = Vec::with_capacity(PACKETS as usize);
    {
        let mut now = 0u64;
        let mut rng = 0xdead_beef_1234_5678u64;
        for index in 0..PACKETS {
            now = now.saturating_add(arrival.next_gap_ns());
            arrival_ns.push(now);
            if index >= 64 {
                gaps.push(now - arrival_ns[index as usize - 1]);
            }
            rng ^= rng >> 12;
            rng ^= rng << 25;
            rng ^= rng >> 27;
            let roll = rng.wrapping_mul(0x2545_f491_4f6c_dd1d) % 10_000;
            // 前 64 包不丢：让预填正常完成。
            lost.push(index >= 64 && roll < 12);
        }
    }
    // 到达序列必须真的复现现场形态（否则这个测试就没在测现场）。
    gaps.sort_unstable();
    let percentile = |p: f64| gaps[((gaps.len() as f64 * p) as usize).min(gaps.len() - 1)];
    let p50_ns = percentile(0.50);
    let p95_ns = percentile(0.95);
    let max_gap_ns = *gaps.last().expect("gaps");
    let mean_gap_ns = gaps.iter().sum::<u64>() as f64 / gaps.len() as f64;
    assert!(
        (6_200_000..=6_540_000).contains(&max_gap_ns),
        "模型必须覆盖与现场同量级的最大到达间隔（6.538 ms），实际 {:.3} ms",
        max_gap_ns as f64 / 1e6
    );
    assert!(
        (1_995_000.0..=2_005_000.0).contains(&mean_gap_ns),
        "平均到达间隔必须 ~2 ms（500 pps），实际 {:.4} ms",
        mean_gap_ns / 1e6
    );
    assert!(
        p50_ns <= 2_200_000 && (2_900_000..=3_400_000).contains(&p95_ns),
        "p50 {:.3} ms / p95 {:.3} ms 与现场（2.001 / 3.111）同量级",
        p50_ns as f64 / 1e6,
        p95_ns as f64 / 1e6
    );

    let lost_packets = lost.iter().filter(|&&drop| drop).count() as u64;
    assert!(lost_packets > 0, "模型必须包含丢包");
    let mut fed_packets = 0u64;
    let mut next_packet = 0usize;
    let mut prefill_done = false;
    let mut min_timeline_fill = u64::MAX;
    let mut min_available = u64::MAX;
    let mut min_split = usize::MAX;
    let mut max_split = 0usize;
    // 跑到**最后一个包到达之后**再停（+2 ms）：否则流被截断，最后几个块会因为「后面没包了」
    // 而欠载，那是仿真截断伪影，不是现场形态。
    let end_ns = arrival_ns[PACKETS as usize - 1] + 2_000_000;
    for tick in 0..ticks + 64 {
        let now = tick_ns(tick);
        if now > end_ns && next_packet == PACKETS as usize {
            break;
        }
        while next_packet < PACKETS as usize && arrival_ns[next_packet] <= now {
            if !lost[next_packet] {
                let sequence = (next_packet & 0xffff) as u16;
                let timestamp = (next_packet as u32).wrapping_mul(PTIME_FRAMES as u32);
                assert_eq!(
                    feed(&mut input, sequence, timestamp),
                    FeedOutcome::Accepted {
                        frames: PTIME_FRAMES
                    },
                    "packet {next_packet}"
                );
                fed_packets += 1;
            }
            next_packet += 1;
        }
        let available = input.jitter_fill() as u64;
        let outcome = input.fill_block_at(&mut out, now, 0);
        assert!(
            matches!(
                outcome.status,
                BlockStatus::Filled | BlockStatus::Warmup | BlockStatus::Underrun
            ),
            "{:?}",
            outcome.status
        );
        // ASRC 块：frames + silence_frames = input_frames_next()（与 block_frames 差比率 ppm）。
        let split = outcome.frames + outcome.silence_frames;
        assert!(
            (BLOCK - 2..=BLOCK + 2).contains(&split),
            "split={split} 与 block_frames={BLOCK} 差得太多：{outcome:?}"
        );
        assert!(outcome.concealed_frames <= outcome.silence_frames);
        min_split = min_split.min(split);
        max_split = max_split.max(split);
        if input.cursor_state().2 {
            prefill_done = true;
            min_timeline_fill = min_timeline_fill.min(input.timeline_fill());
            min_available = min_available.min(available);
        }
    }
    assert!(prefill_done, "预填必须完成");
    assert!(
        next_packet >= PACKETS as usize - 4,
        "只允许最后几个（到达时刻超过 5 分钟窗口的）包没喂：{next_packet}/{PACKETS}"
    );
    let stats = input.stats();
    let rx = input.rx_gap_stats();
    // ---- 与缓冲深度无关的硬判据 ----
    assert_eq!(stats.late, 0, "不许有 late（旧放大回路的入口）");
    assert_eq!(rx.late_drops_in_gap, 0, "gap 里的 late 连锁必须为 0");
    assert_eq!(stats.reanchors, 0, "不许重锚");
    assert_eq!(stats.future_reanchors, 0);
    assert_eq!(stats.session_index, 0, "会话一次都不该重建");
    assert_eq!(stats.overruns, 0, "不许环满溢出");
    assert_eq!(stats.hole_skipped_frames, 0, "出声阶段不再跨过空洞");
    // 净欠账必须**恰好等于**真的没到的静音：等长补位不计入，环满滑动会把欠账扣下去。
    let starvation_silence = stats
        .silence_inserted_frames
        .saturating_sub(stats.hole_concealed_frames);
    assert_eq!(
        stats.media_credit_frames,
        i64::try_from(starvation_silence).unwrap_or(i64::MAX),
        "净欠账必须 = 欠载补齐静音（={} 帧）",
        starvation_silence
    );
    // 丢包：丢多少补多少等长静音（不是 late、不是欠载补齐）。
    let lost_frames = lost_packets * PTIME_FRAMES as u64;
    assert!(
        stats.hole_concealed_frames >= lost_frames.saturating_sub(2 * PTIME_FRAMES as u64)
            && stats.hole_concealed_frames <= lost_frames,
        "等长补位帧数 {}(丢 {} 包) 与丢包帧数 {} 对不上",
        stats.hole_concealed_frames,
        lost_packets,
        lost_frames
    );
    // 帧守恒：收到 = 已喂进重采样器的媒体 + 仍在环里（补位静音不来自收到的帧）。
    assert_eq!(stats.frames_received, fed_packets * PTIME_FRAMES as u64);
    assert_eq!(
        stats.frames_filled + input.jitter_fill() as u64,
        stats.frames_received,
        "帧守恒：收到 = 消费 + 仍在环里"
    );
    println!(
        "asrc field shape(target={}): packets={} lost={} mean_gap={:.4}ms p50={:.3}ms p95={:.3}ms max={:.3}ms underruns={} starvation={} ring_low_water={} min_timeline_fill={} min_available={} split={}..{} late={} concealed={} starve_silence={} credit={} asrc={:?}",
        target_fill,
        PACKETS,
        lost_packets,
        mean_gap_ns / 1e6,
        p50_ns as f64 / 1e6,
        p95_ns as f64 / 1e6,
        max_gap_ns as f64 / 1e6,
        stats.underruns,
        rx.starvation_windows,
        rx.ring_low_water_frames,
        min_timeline_fill,
        min_available,
        min_split,
        max_split,
        stats.late,
        stats.hole_concealed_frames,
        starvation_silence,
        stats.media_credit_frames,
        stats.asrc.map(|asrc| (asrc.enabled, asrc.ratio_ppm, asrc.ppm_estimate))
    );
    FieldRun {
        stats,
        rx,
        min_timeline_fill,
        min_available,
        min_split,
        max_split,
    }
}

/// 现场 fixed 10 ms 的**实际配置**（10 ms 缓冲 = ASRC 目标水位 480 帧）：5 分钟 / 500 pps /
/// max gap 6.538 ms / 0.12% 丢包 ⇒ **ASRC 开启下同样 0 underrun / 0 starvation /
/// 低水位 > 0 / late 与 gap 连锁全 0**。
///
/// 这就是 T343 那条发送端算术判据在**生产配置（`KHAEN_ASRC=poly`）**下的版本：
/// max 到达空洞 6.54 ms < 缓冲 ≈ 10 ms ⇒ 只要消费者不偷媒体，环在任何时刻都不该被读空。
#[test]
fn field_arrival_shape_never_starves_a_fixed_10ms_buffer_with_asrc() {
    let run = run_field_shape(Interpolation::Poly, 480);
    assert_eq!(
        run.stats.underruns, 0,
        "ASRC 开启 + 10 ms 缓冲下一次都不许欠载（实测 {} 次）",
        run.stats.underruns
    );
    assert_eq!(run.rx.starvation_windows, 0, "不许出现环空星期");
    assert!(
        run.rx.ring_low_water_frames > 0,
        "环低水位不许为 0，实测 {}",
        run.rx.ring_low_water_frames
    );
    assert!(
        run.min_timeline_fill > 0,
        "预填之后环里（媒体时间轴）必须一直有内容，最低 {} 帧",
        run.min_timeline_fill
    );
    // 连续可用帧（jitter_fill）允许瞬时为 0：丢包空洞会让连续水位冻在洞前，而洞会被
    // 等长静音补上（不是饥饿）。真正的判据是「没有任何欠载补齐静音」——见下面的等式。
    assert!(
        run.min_available < BLOCK as u64,
        "模型必须真的压到「不足一块可用」的边界（否则这条测试没在测欠载）；实测最低 {}",
        run.min_available
    );
    assert_eq!(run.stats.media_credit_frames, 0, "没有欠载补齐，净欠账为 0");
    assert_eq!(
        run.stats.silence_inserted_frames, run.stats.hole_concealed_frames,
        "唯一的静音只能来自丢包等长补位（不许有欠载补齐）"
    );
    // ASRC 的输入块长随比率在 127..129 之间抖，但必须始终贴着 block_frames。
    assert!(run.min_split >= BLOCK - 2 && run.max_split <= BLOCK + 2);
}

/// 生产**默认**目标（ASRC 2 块 = 256 帧 ≈ 5.33 ms；注意配置里的 fixed 10 ms 不影响 ASRC 的
/// 目标水位，见 `Aes67Input::asrc_target_fill_frames`）：仿真里这条到达序列也是 0 欠载
///（到达延迟过程有界 ⇒ 累计迟到 ≤ 4.538 ms，asrc 的 fill 环把水位稳在目标上），但**不把
/// 「0 欠载」写成判据**：那取决于到达模型与缓冲深度，不是本任务改的东西。
///
/// 这里钉的是「T347 到底修了什么」的边界：修的是「欠载不再偷媒体」（不许 late 连锁 / 重锚 /
/// 溢出 / 净欠账与静音对不上），**不是**缓冲深度。
#[test]
fn asrc_default_target_keeps_the_field_shape_from_any_late_chain() {
    let run = run_field_shape(Interpolation::Poly, 2 * BLOCK);
    assert_eq!(run.stats.late, 0, "欠载不许引出 late 连锁");
    assert_eq!(run.stats.reanchors, 0, "不许重锚清环");
    assert_eq!(run.stats.session_index, 0);
    assert_eq!(run.stats.overruns, 0);
    let starvation_silence = run
        .stats
        .silence_inserted_frames
        .saturating_sub(run.stats.hole_concealed_frames);
    assert_eq!(
        run.stats.media_credit_frames,
        i64::try_from(starvation_silence).unwrap_or(i64::MAX),
        "净欠账必须 = 欠载补齐静音"
    );
    assert_eq!(run.stats.hole_skipped_frames, 0);
    assert_eq!(run.stats.asrc_bypasses, 0, "ASRC 不许在欠载后 bypass");
    assert!(
        run.stats.asrc.is_some_and(|asrc| asrc.enabled),
        "ASRC 必须一直有效启用"
    );
}
