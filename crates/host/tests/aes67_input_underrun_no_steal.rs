//! T343：欠载不再偷媒体 —— 媒体时间轴与输出时间轴解耦。
//!
//! 背景（现场线级取证 + 发送端算术）：到达间隔 p50 2.001 / p95 3.111 / p99 3.451 / max 6.538 ms，
//! 没有任何 >8 ms 的洞；固定缓冲 10.67 ms ⇒ **只要消费者不消费还没到达的媒体，环在任何时刻都
//! 不该被读空**。旧实现欠载时 advance_read(block) 把读游标（连同连续水位）推过一整块：每次
//! 欠载永久烧掉最多一块媒体、把媒体时间轴推前，随后正常包被判 late → 连续 late → 重锚清环 →
//! 水位更低 → 更多欠载（自持回路）。
//!
//! 本文件钉六件事：
//!
//! 1. 欠载块 = 实际可用媒体 + 静音补齐；媒体游标只前进实际可用帧（不偷未到达的媒体）；
//! 2. 连续 N 次欠载之后恢复：媒体一帧不丢、游标不越界（没有永久损失）；
//! 3. 欠载之后不再出现「正常包被判 late → 连续 late → 重锚」的连锁；
//! 4. 每个块的输出帧数恒等于块长（frames + silence_frames = block_frames；跳过的丢包帧不占输出帧）；
//! 5. 丢包空洞按**等长静音**补位（丢多少补多少：不产生欠载、不偷延迟、水位不往下掉）；
//! 6. **现场到达形态 + 10 ms 固定缓冲：5 分钟 0 underrun / 0 starvation / 低水位 > 0 / 0 late**
//!    ——即把发送端那条算术钉成回归判据。

use std::net::Ipv4Addr;

use khaen_host::aes67_input::{Aes67Input, Aes67InputConfig, BlockStatus, FeedOutcome};

const PT: u8 = 98;
const SSRC: u32 = 0x0bad_cafe;
/// 现场 ptime = 2 ms @48k（与 128 帧块不是整数倍，这正是现场形态）。
const PTIME_FRAMES: usize = 96;
const BLOCK: usize = 128;
const CHANNELS: usize = 2;
const SAMPLE_RATE: u32 = 48_000;
/// 满量程 24-bit 比例（与实现/aoip crate 的 L24 归一化一致）。
const L24_SCALE: f32 = 8_388_608.0;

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
    }
}

fn l24(value: i32) -> [u8; 3] {
    let raw = (value as u32) & 0x00ff_ffff;
    [(raw >> 16) as u8, (raw >> 8) as u8, raw as u8]
}

/// 该媒体帧在输出里的期望样本值（编码时样本值 = 帧号 + 1，解码 = (帧号 + 1) / 2^23）。
///
/// 用「帧号 + 1」而不是帧号：媒体帧 0 的样本值不能是 0，否则「静音补位的 0」与
/// 「帧 0 的媒体」无法区分。
fn expected_sample(frame: u64) -> f32 {
    ((frame + 1) as f32) / L24_SCALE
}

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

/// 输出块里「真实媒体帧数」= 左声道非 0 的帧数（样本值 = 帧号 + 1 ≥ 1，静音补位恰为 0）。
fn media_frames(block: &[f32]) -> usize {
    (0..block.len() / CHANNELS)
        .filter(|frame| block[frame * CHANNELS].to_bits() != 0)
        .count()
}

#[test]
fn underrun_outputs_available_media_plus_silence_and_keeps_media_cursor() {
    let mut input = Aes67Input::new(config(0)).expect("input");
    let mut out = vec![0.0f32; input.samples_per_block()];
    // 首包 96 帧 < 预填门（一块 128）：暖机不计欠载。
    feed_ok(&mut input, 0, 0);
    assert_eq!(input.fill_block(&mut out).status, BlockStatus::Warmup);
    // 第二包到 192 帧：预填达标，第一块正常播 128 帧。
    feed_ok(&mut input, 1, 96);
    let first = input.fill_block(&mut out);
    assert_eq!(first.status, BlockStatus::Filled);
    assert_eq!(first.frames, BLOCK);
    assert_eq!(first.silence_frames, 0);
    assert_eq!(input.cursor_state().0, 128, "游标 = 已播媒体帧数");

    // 环里只剩 64 帧 < 一块：欠载块 = 64 帧媒体 + 64 帧静音。
    let second = input.fill_block(&mut out);
    assert_eq!(second.status, BlockStatus::Underrun);
    assert_eq!(second.frames, 64, "实际可用媒体必须真的输出");
    assert_eq!(second.silence_frames, BLOCK - 64);
    assert_eq!(
        second.frames + second.silence_frames,
        BLOCK,
        "输出帧数恒等于块长"
    );
    assert_eq!(
        input.cursor_state().0,
        192,
        "T343：媒体游标只前进实际可用帧，不跨过还没到达的媒体"
    );
    assert_eq!(
        input.cursor_state().1,
        192,
        "连续水位不被拖到游标（旧实现 advance_read(block) 会推到 256）"
    );
    // 块首 64 帧是媒体帧 128..192 的真实样本，其余位置是静音（样本值 0）。
    for frame in 0..64usize {
        for channel in 0..CHANNELS {
            assert_eq!(
                out[frame * CHANNELS + channel].to_bits(),
                expected_sample(128 + frame as u64).to_bits(),
                "frame {frame} channel {channel}"
            );
        }
    }
    for frame in 64..BLOCK {
        for channel in 0..CHANNELS {
            assert_eq!(out[frame * CHANNELS + channel].to_bits(), 0.0f32.to_bits());
        }
    }
    assert_eq!(media_frames(&out), 64);

    let stats = input.stats();
    assert_eq!(stats.underruns, 1, "欠载仍按块计数");
    assert_eq!(stats.silence_inserted_frames, (BLOCK - 64) as u64);
    assert_eq!(
        stats.media_credit_frames,
        (BLOCK - 64) as i64,
        "输出时间轴领先媒体时间轴 = 静音代偿帧数"
    );
    assert_eq!(stats.frames_filled, (BLOCK + 64) as u64);
    assert_eq!(stats.hole_concealed_frames, 0, "这里没有丢包空洞");
    assert_eq!(stats.hole_skipped_frames, 0);
}

#[test]
fn consecutive_underruns_do_not_lose_media_and_recover_to_the_pre_underrun_cursor() {
    // 预填 4 块（512 帧）：留出「排空 → 连续欠载 → 恢复」的空间，容量 1024。
    let mut input = Aes67Input::new(config(4 * BLOCK)).expect("input");
    let mut out = vec![0.0f32; input.samples_per_block()];
    // 8 包 = 768 帧；预填门 512。
    for index in 0..8u16 {
        feed_ok(&mut input, index, u32::from(index) * PTIME_FRAMES as u32);
    }
    // 真的播完这 768 帧（6 块）。
    for block in 0..6u64 {
        let outcome = input.fill_block(&mut out);
        assert_eq!(outcome.status, BlockStatus::Filled, "block {block}");
        for frame in 0..BLOCK as u64 {
            assert_eq!(
                out[frame as usize * CHANNELS].to_bits(),
                expected_sample(block * BLOCK as u64 + frame).to_bits(),
                "排空阶段媒体必须逐帧连续"
            );
        }
    }
    let (read_after_drain, written_after_drain, _) = input.cursor_state();
    assert_eq!((read_after_drain, written_after_drain), (768, 768));

    // 连续 3 次欠载：媒体游标不前移（旧实现每次 +128，3 次后 = 1152）。
    for underrun in 0..3 {
        let outcome = input.fill_block(&mut out);
        assert_eq!(outcome.status, BlockStatus::Underrun, "underrun {underrun}");
        assert_eq!(outcome.frames, 0);
        assert_eq!(outcome.silence_frames, BLOCK);
        assert_eq!(media_frames(&out), 0);
    }
    assert_eq!(
        input.cursor_state(),
        (768, 768, true),
        "T343：欠载不推进媒体游标（旧实现 = 1152）"
    );
    assert_eq!(input.stats().underruns, 3);
    assert_eq!(input.stats().late, 0, "欠载本身不产生 late");

    // 恢复：接着媒体时间轴灌 4 包（768..1152）。它们必须被接受（旧实现全被判 late）。
    for index in 8..12u16 {
        feed_ok(&mut input, index, u32::from(index) * PTIME_FRAMES as u32);
    }
    assert_eq!(
        input.stats().late,
        0,
        "T343：恢复包不许因为游标被推前而判 late"
    );
    // 播掉这 384 帧：占用先回到 384，再被播空；媒体一帧不丢。
    assert_eq!(input.jitter_fill(), 384);
    for block in 0..3u64 {
        let outcome = input.fill_block(&mut out);
        assert_eq!(outcome.status, BlockStatus::Filled, "recover block {block}");
        for frame in 0..BLOCK as u64 {
            assert_eq!(
                out[frame as usize * CHANNELS].to_bits(),
                expected_sample(768 + block * BLOCK as u64 + frame).to_bits(),
                "恢复后的媒体必须接着 768 逐帧连续（没有永久损失）"
            );
        }
    }
    let stats = input.stats();
    assert_eq!(input.jitter_fill(), 0, "环占用回到欠载前水平（0）");
    assert_eq!(input.cursor_state(), (1152, 1152, true));
    assert_eq!(
        stats.frames_received, 1152,
        "收到的每一帧都被播过：没有永久损失"
    );
    assert_eq!(stats.frames_filled, 1152);
    assert_eq!(stats.hole_concealed_frames, 0);
    assert_eq!(stats.hole_skipped_frames, 0);
    assert_eq!(
        stats.media_credit_frames,
        (3 * BLOCK) as i64,
        "净欠账 = 纯欠载补齐的静音（媒体时间轴落后 3 块）"
    );
    assert_eq!(stats.reanchors, 0, "欠载恢复不重锚");
    assert_eq!(stats.session_index, 0);
    assert_eq!(stats.overruns, 0);
}

#[test]
fn underruns_do_not_cause_a_late_chain() {
    // 现场放大回路：一次 underrun → 之后 2–4 ms 内正常包被判 late → 连续 4 个 late → 重锚。
    // 这里欠载 4 次后按媒体时间轴继续喂包（每 3 块 4 包 = 严格 48 kHz），断言 late/重锚全为 0。
    let mut input = Aes67Input::new(config(0)).expect("input");
    let mut out = vec![0.0f32; input.samples_per_block()];
    // 4 包 = 384 帧，先真的播完（3 块），再连续欠载 4 次。
    for index in 0..4u16 {
        feed_ok(&mut input, index, u32::from(index) * PTIME_FRAMES as u32);
    }
    for _ in 0..3 {
        assert_eq!(input.fill_block(&mut out).status, BlockStatus::Filled);
    }
    for _ in 0..4 {
        assert_eq!(input.fill_block(&mut out).status, BlockStatus::Underrun);
    }
    assert_eq!(
        input.cursor_state().0,
        384,
        "欠载期间游标停在已到位媒体末尾（旧实现 = 896）"
    );
    // 恢复：媒体时间轴从 384 继续；每 3 块喂 4 包（384 帧 / 8 ms = 48 kHz）。
    let mut sequence = 4u16;
    for _group in 0..6 {
        for _ in 0..4 {
            feed_ok(
                &mut input,
                sequence,
                u32::from(sequence) * PTIME_FRAMES as u32,
            );
            sequence += 1;
        }
        for _ in 0..3 {
            assert_eq!(input.fill_block(&mut out).status, BlockStatus::Filled);
        }
    }
    let stats = input.stats();
    assert_eq!(stats.late, 0, "欠载不再把媒体时间轴推前，正常包不许判 late");
    assert_eq!(stats.reanchors, 0, "没有 late 连击就不该重锚");
    assert_eq!(stats.session_index, 0, "会话不重建");
    assert_eq!(
        input.rx_gap_stats().late_drops_in_gap,
        0,
        "空洞里的 late 连锁为 0"
    );
    assert_eq!(stats.underruns, 4);
    assert_eq!(stats.silence_inserted_frames, 4 * BLOCK as u64);
}

#[test]
fn every_block_is_block_frames_and_the_split_adds_up() {
    // 混合序列：正常块 + 丢包空洞块 + 欠载块。每个块都断言输出帧数 = 块长、拆分自洽。
    let mut input = Aes67Input::new(config(BLOCK)).expect("input");
    let mut out = vec![0.0f32; input.samples_per_block()];
    // 8 包 = 768 帧（丢第 4 包：媒体帧 288..384 是空洞）。
    for index in [0u16, 1, 2, 3, 5, 6, 7, 8] {
        feed_ok(&mut input, index, u32::from(index) * PTIME_FRAMES as u32);
    }
    let mut underruns = 0u64;
    let mut concealed = 0u64;
    let mut silence = 0u64;
    let mut media = 0u64;
    for _ in 0..12 {
        let outcome = input.fill_block(&mut out);
        let block = outcome.frames + outcome.silence_frames;
        assert_eq!(block, BLOCK, "{outcome:?}");
        assert_eq!(
            media_frames(&out),
            outcome.frames,
            "块内实际媒体帧数必须等于 outcome.frames（{outcome:?}）"
        );
        assert!(
            outcome.concealed_frames <= outcome.silence_frames,
            "{outcome:?}"
        );
        match outcome.status {
            BlockStatus::Underrun => underruns += 1,
            BlockStatus::Filled | BlockStatus::Warmup => {}
            BlockStatus::WrongOutputLength { .. } => panic!("wrong length"),
        }
        media += outcome.frames as u64;
        silence += outcome.silence_frames as u64;
        concealed += outcome.concealed_frames as u64;
    }
    let stats = input.stats();
    assert_eq!(stats.underruns, underruns);
    assert_eq!(stats.silence_inserted_frames, silence);
    assert_eq!(stats.frames_filled, media);
    assert_eq!(
        stats.hole_concealed_frames, concealed,
        "丢包空洞必须按等长静音补位（否则水位冻结、后面全是静音）"
    );
    assert_eq!(stats.hole_concealed_frames, PTIME_FRAMES as u64);
    assert_eq!(stats.hole_skipped_frames, 0, "出声之后不再跳过空洞");
    assert_eq!(
        media + input.jitter_fill() as u64,
        stats.frames_received,
        "帧守恒：收到 = 输出 + 仍在环里（补位的静音不来自收到的帧）"
    );
}

/// 丢包空洞按**等长静音**补位：丢 96 帧就补 96 帧静音，时间轴照常走。
///
/// 为什么不是「跳过洞口」：跳过会让媒体时间轴白跑 96 帧（= 白送 2 ms 延迟），丢包一多缓冲
/// 就被一点点抽干（5 分钟现场形态仿真里正是这条把 underruns 从 0 推到 ~100/min）。
/// 等长补位保证：媒体时间轴与输出时间轴一起走、缓冲水位不变、不产生 late。
#[test]
fn lost_packet_hole_is_concealed_with_equal_silence() {
    let mut input = Aes67Input::new(config(BLOCK)).expect("input");
    let mut out = vec![0.0f32; input.samples_per_block()];
    // 喂 0..5（帧 0..576），取一块（游标 128）；再喂 7..11（帧 672..1056），
    // 丢掉第 6 包（帧 576..672 = 96 帧空洞）。
    for index in 0..6u16 {
        feed_ok(&mut input, index, u32::from(index) * PTIME_FRAMES as u32);
    }
    assert_eq!(input.fill_block(&mut out).status, BlockStatus::Filled);
    assert_eq!(input.cursor_state().0, 128);
    for index in 7..12u16 {
        feed_ok(&mut input, index, u32::from(index) * PTIME_FRAMES as u32);
    }
    // 继续取块：读到空洞所在位置时按等长静音补位；整段不许出现欠载、late、重锚。
    let mut concealed = 0u64;
    let mut silence = 0u64;
    // 第一块（上面已取）是 128 帧媒体。
    let mut media = BLOCK as u64;
    let mut saw_conceal = false;
    for _ in 0..7 {
        let before = input.stats().underruns;
        let outcome = input.fill_block(&mut out);
        assert_eq!(outcome.status, BlockStatus::Filled, "{outcome:?}");
        assert_eq!(outcome.frames + outcome.silence_frames, BLOCK);
        assert_eq!(media_frames(&out), outcome.frames);
        let zero_frames = (0..out.len() / CHANNELS)
            .filter(|frame| out[frame * CHANNELS].to_bits() == 0)
            .count();
        assert_eq!(zero_frames, outcome.silence_frames, "补位帧必须真的是静音");
        assert_eq!(input.stats().underruns, before, "丢包补位不是欠载");
        if outcome.concealed_frames > 0 {
            saw_conceal = true;
        }
        concealed += outcome.concealed_frames as u64;
        silence += outcome.silence_frames as u64;
        media += outcome.frames as u64;
    }
    assert!(saw_conceal, "读游标经过丢包空洞时必须补上等长静音");
    assert_eq!(concealed, PTIME_FRAMES as u64, "丢 96 帧 → 补 96 帧");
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
    assert_eq!(
        media + input.jitter_fill() as u64,
        stats.frames_received,
        "帧守恒：收到 = 输出 + 仍在环里"
    );
}

// ---------------------------------------------------------------------------
// 现场到达形态 + 10 ms 固定缓冲：发送端算术的回归判据
// ---------------------------------------------------------------------------

/// 现场到达形态模型（可复现、无外部依赖）。
///
/// 标称发送间隔严格 2 ms（500 pps）；到达延迟 = 一个有界的「尖峰 + 衰减」过程（网络/收包
/// 路径的排队延迟），因此：
/// - 平均到达间隔严格 2.000 ms（延迟过程有界 ⇒ 长期 Δdelay = 0）；
/// - 单次到达间隔最大 2 ms + 4.538 ms = **6.538 ms**（现场实测最大值，且没有 >8 ms 的洞）；
/// - 6% 的包带 0.4–1.45 ms 小尖峰（对应现场 p95 3.111 / p99 3.451 ms）；
/// - 每 25000 个包左右一个 2.538–4.538 ms 大尖峰（对应现场 29661 包里只出现一次的
///   max 6.538 ms —— 极值必须罕见，否则模型就不是现场了）；
/// - 尖峰之后按 7/8 衰减：接下来几个包间隔 < 2 ms（接收侧成串到达），这正是现场
///   「平均 500 pps」与「p50 略高于 2 ms」并存的形态。
///
/// 媒体速率 +0.2 ppm（发送端没有快慢）在 5 分钟里只累积约 3 帧（<1% 缓冲），这里不建模。
struct FieldArrival {
    state: u64,
    rng: u64,
}

impl FieldArrival {
    fn new() -> Self {
        Self {
            state: 0,
            rng: 0x9e37_79b9_7f4a_7c15,
        }
    }

    fn next_u64(&mut self) -> u64 {
        // xorshift64*：确定性、无依赖。
        let mut x = self.rng;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// 下一个到达间隔（ns）：2 ms + Δdelay，Δ ∈ [-2 ms, +4.538 ms]，且延迟有界。
    fn next_gap_ns(&mut self) -> u64 {
        const NOMINAL_NS: i64 = 2_000_000;
        const MAX_EXTRA_NS: u64 = 4_538_000;
        let roll = self.next_f64();
        let spike = if roll < 0.00004 {
            // 每 25000 包一次的大尖峰：对应现场 max 6.538 ms（29661 包出现 1 次）。
            2_538_000 + (self.next_f64() * 2_000_000.0) as u64
        } else if roll < 0.06004 {
            // 6% 小尖峰：对应现场 p95 3.111 / p99 3.451 ms。
            900_000 + (self.next_f64() * 550_000.0) as u64
        } else {
            0
        };
        let decayed = self.state * 7 / 8;
        let target = (decayed + spike).min(MAX_EXTRA_NS);
        let delta = target as i64 - self.state as i64;
        self.state = target;
        let gap = NOMINAL_NS + delta;
        u64::try_from(gap.max(200_000)).expect("gap")
    }
}

/// 一次「现场到达形态」仿真的结果（5 分钟、500 pps、0.12% 丢包）。
struct FieldRun {
    stats: khaen_host::aes67_input::Aes67InputStats,
    rx: khaen_host::aes67_input::RxGapStats,
    min_timeline_fill: u64,
}

/// 用现场到达形态跑 5 分钟：每块先把到达时刻 <= 块时刻的包喂进抖动环，再 fill_block。
///
/// 这一步模拟的是真实块线程（先抽干收包队列、再取一块），因此**块粒度的收包排队**
/// （最多一块 = 2.667 ms 的额外等效迟到）也在模型里。
fn run_field_shape(prefill_frames: usize) -> FieldRun {
    // 5 分钟 × 500 pps。
    const PACKETS: u64 = 150_000;
    // 每块 128 帧 @48k = 1/375 s。
    let tick_ns = |tick: u64| tick * 8_000_000 / 3;
    let ticks = PACKETS * PTIME_FRAMES as u64 / BLOCK as u64; // 112_500 块

    let mut input = Aes67Input::new(config(prefill_frames)).expect("input");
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
    let p99_ns = percentile(0.99);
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
    assert!(p99_ns <= 5_000_000, "p99 {:.3} ms", p99_ns as f64 / 1e6);

    let lost_packets = lost.iter().filter(|&&drop| drop).count() as u64;
    assert!(lost_packets > 0, "模型必须包含丢包");
    let mut fed_packets = 0u64;
    let mut next_packet = 0usize;
    let mut prefill_done = false;
    let mut min_timeline_fill = u64::MAX;
    // 跑到**最后一个包到达之后**再停（+2 ms）：否则流被截断，最后几个块会因为"后面没包了"
    // 而欠载，那是仿真截断伪影，不是现场形态。
    let end_ns = arrival_ns[PACKETS as usize - 1] + 2_000_000;
    for tick in 0..ticks + 64 {
        let now = tick_ns(tick);
        if now > end_ns && next_packet == PACKETS as usize {
            break;
        }
        // 块线程每块把收包队列抽干：到达时刻 <= 本块时刻的包全部喂进去。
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
        let timeline_before = input.timeline_fill();
        let outcome = input.fill_block_at(&mut out, now, 0);
        if outcome.status == BlockStatus::Underrun {
            println!("DBG underrun prefill={prefill_frames} tick={tick} t={:.4}s frames={} silence={} concealed={} timeline_before={} timeline_after={} read={} next_packet={next_packet} fed={fed_packets}", now as f64 / 1e9, outcome.frames, outcome.silence_frames, outcome.concealed_frames, timeline_before, input.timeline_fill(), input.cursor_state().0);
        }
        assert!(
            matches!(
                outcome.status,
                BlockStatus::Filled | BlockStatus::Warmup | BlockStatus::Underrun
            ),
            "{:?}",
            outcome.status
        );
        // 输出帧数恒等于块长（媒体 + 静音 = 一块；等长补位的静音也占输出帧）。
        assert_eq!(outcome.frames + outcome.silence_frames, BLOCK);
        assert!(outcome.concealed_frames <= outcome.silence_frames);
        if input.cursor_state().2 {
            prefill_done = true;
            min_timeline_fill = min_timeline_fill.min(input.timeline_fill());
        }
    }
    assert!(prefill_done, "预填必须完成");
    assert!(
        next_packet >= PACKETS as usize - 4,
        "只允许最后几个（到达时刻超过 5 分钟窗口的）包没喂：{next_packet}/{PACKETS}"
    );
    let stats = input.stats();
    let rx = input.rx_gap_stats();
    // ---- 与缓冲深度无关的硬判据（也是「不偷媒体」的直接证据）----
    assert_eq!(stats.late, 0, "不许有 late（旧放大回路的入口）");
    assert_eq!(rx.late_drops_in_gap, 0, "gap 里的 late 连锁必须为 0");
    assert_eq!(stats.reanchors, 0, "不许重锚");
    assert_eq!(stats.future_reanchors, 0);
    assert_eq!(stats.session_index, 0, "会话一次都不该重建");
    assert_eq!(stats.overruns, 0, "不许环满溢出");
    assert_eq!(stats.hole_skipped_frames, 0, "出声阶段不再跨过空洞");
    // 净欠账必须**恰好等于**欠载补齐的静音：没有环满滑动造成的负欠账（那才是偷媒体）。
    let starvation_silence = stats
        .silence_inserted_frames
        .saturating_sub(stats.hole_concealed_frames);
    assert_eq!(
        stats.media_credit_frames,
        i64::try_from(starvation_silence).unwrap_or(i64::MAX),
        "净欠账必须 = 欠载补齐静音（={} 帧）；更小说明丢包把缓冲抽干了",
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
    // 帧守恒：收到 = 输出 + 仍在环里（等长补位的静音不来自收到的帧）。
    assert_eq!(stats.frames_received, fed_packets * PTIME_FRAMES as u64);
    assert_eq!(
        stats.frames_filled + input.jitter_fill() as u64,
        stats.frames_received,
        "帧守恒：收到 = 输出 + 仍在环里"
    );
    println!(
        "field shape(prefill={}): packets={} lost={} mean_gap={:.4}ms p50={:.3}ms p95={:.3}ms p99={:.3}ms max={:.3}ms underruns={} starvation={} ring_low_water={} min_timeline_fill={} late={} concealed={} starve_silence={} credit={}",
        prefill_frames,
        PACKETS,
        lost_packets,
        mean_gap_ns / 1e6,
        p50_ns as f64 / 1e6,
        p95_ns as f64 / 1e6,
        p99_ns as f64 / 1e6,
        max_gap_ns as f64 / 1e6,
        stats.underruns,
        rx.starvation_windows,
        rx.ring_low_water_frames,
        min_timeline_fill,
        stats.late,
        stats.hole_concealed_frames,
        starvation_silence,
        stats.media_credit_frames
    );
    FieldRun {
        stats,
        rx,
        min_timeline_fill,
    }
}

/// 现场 fixed 10 ms 的**实际配置**（latency_ms = 10 → jitter_target_frames = 480 帧预填）：
/// 5 分钟 / 500 pps / max gap 6.538 ms / 0.12% 丢包 ⇒ **0 underrun / 0 starvation /
/// 低水位 > 0 / late 与 gap 连锁全 0**。这就是发送端算术那条判据：
/// max 到达空洞 6.54 ms < 缓冲 ≈ 10 ms ⇒ 只要消费者不偷媒体，环不该被读空。
///
/// 稳态环深 = 预填 480 − 一块 128 = 352 帧 = 7.33 ms（预填水位是**开始出声前**的水位，
/// 第一块输出会立刻消费一块）；实测最低时间轴水位 96 帧（2 ms），
/// 余量不大但确实是正的 —— 想加余量就配 12 ms 或让预填水位 = 目标 + 一块（改用户可见延迟，
/// 需要用户点头；本任务不动）。
#[test]
fn field_arrival_shape_never_starves_a_fixed_10ms_buffer() {
    let run = run_field_shape(480);
    assert_eq!(
        run.stats.underruns, 0,
        "fixed 10 ms 现场形态下一次都不许欠载（实测 {} 次）",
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
    assert_eq!(run.stats.media_credit_frames, 0, "没有欠载补齐，净欠账为 0");
}

/// 同样的现场形态，但把预填水位配成「稳态 10 ms 环深」（480 + 一块 = 608 帧）：
/// 0 underrun、最低时间轴水位 352 帧（7.3 ms）。这条用来把「配置值 = 预填水位 ≠ 稳态深度」
/// 这件事钉成可观测事实（想加缓冲余量时知道该动哪个数）。
#[test]
fn field_arrival_shape_never_starves_a_10ms_ring_depth() {
    let run = run_field_shape(480 + BLOCK);
    assert_eq!(run.stats.underruns, 0, "真正的 10 ms 环深下一次都不该欠载");
    assert_eq!(run.rx.starvation_windows, 0, "不许出现环空星期");
    assert!(
        run.rx.ring_low_water_frames > 0,
        "环低水位不许为 0（实到 max gap 6.538 ms < 10 ms）"
    );
    assert!(
        run.min_timeline_fill >= 352,
        "预填之后媒体时间轴最低水位应 >= 352 帧（实测 {}）",
        run.min_timeline_fill
    );
    assert_eq!(run.stats.media_credit_frames, 0, "没有欠载补齐，净欠账为 0");
}
